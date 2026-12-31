//! What ext4 keeps for fscrypt: the encryption context of an inode (the
//! attribute `c` of index 9, `EXT4_XATTR_INDEX_ENCRYPTION`), the
//! `ENCRYPT` inode flag and feature, and the contents of an encrypted file,
//! which go to the disk a whole block at a time, encrypted.
//!
//! The ciphers are the caller's ([`Crypt`]): this crate knows which blocks
//! a file maps, not keys. Names and symlink targets are given to it
//! already encrypted; they are bytes like any other.

use alloc::vec;
use alloc::vec::Vec;

use crate::extent::Mapping;
use crate::fs::{Ext4, FileKind};
use crate::layout::*;
use crate::ops::{inode_size, set_inode_size, set_time};
use crate::{le, Error, Result};

/// `EXT4_XATTR_INDEX_ENCRYPTION` and the one name under it.
pub const XATTR_INDEX_ENCRYPTION: u8 = 9;
pub const CONTEXT_NAME: &[u8] = b"c";

/// How the blocks of one file are encrypted: `enc(lblk, block)` and
/// `dec(lblk, block)` change one whole block in place (all the data units
/// in it), and say false if they cannot.
pub struct Crypt<'a> {
    pub enc: &'a dyn Fn(u64, &mut [u8]) -> bool,
    pub dec: &'a dyn Fn(u64, &mut [u8]) -> bool,
}

impl Ext4 {
    /// Whether `ino` carries the `ENCRYPT` flag.
    pub fn is_encrypted(&mut self, ino: u64) -> Result<bool> {
        Ok(self.inode_flags(ino)? & FL_ENCRYPT != 0)
    }

    pub(crate) fn encrypted32(&mut self, ino: u32) -> Result<bool> {
        Ok(le::u32(&self.node(ino)?.raw, I_FLAGS) & FL_ENCRYPT != 0)
    }

    /// The encryption context of `ino`, None if it has none.
    pub fn get_context(&mut self, ino: u64) -> Result<Option<Vec<u8>>> {
        match self.xattr_get(ino, XATTR_INDEX_ENCRYPTION, CONTEXT_NAME) {
            Ok(v) => Ok(Some(v)),
            Err(Error::NoData) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Give `ino` its context and the `ENCRYPT` flag (and the volume the
    /// `encrypt` feature, as `ext4_set_context` does).
    pub fn set_context(&mut self, ino: u64, ctx: &[u8]) -> Result<()> {
        self.write_check()?;
        self.xattr_set(ino, XATTR_INDEX_ENCRYPTION, CONTEXT_NAME, Some(ctx), 0)?;
        let f = self.inode_flags(ino)?;
        self.set_inode_flags(ino, f | FL_ENCRYPT)?;
        if self.incompat() & INCOMPAT_ENCRYPT == 0 {
            self.set_incompat(INCOMPAT_ENCRYPT)?;
        }
        Ok(())
    }

    /// The physical block of logical `lblk` of `ino` if it maps a written
    /// one (what holds ciphertext).
    fn written_block(&mut self, ino: u32, lblk: u64) -> Result<Option<u64>> {
        Ok(match self.map(ino)?.lookup(lblk) {
            Mapping::Mapped {
                pblk,
                unwritten: false,
                ..
            } => Some(pblk),
            _ => None,
        })
    }

    /// Plaintext of whole blocks from `first`: decrypted where written,
    /// zeros in holes and unwritten blocks.
    fn read_plain(&mut self, ino: u32, first: u64, buf: &mut [u8], c: &Crypt) -> Result<()> {
        let bs = self.bs as u64;
        self.read_blocks(ino, first * bs, buf)?;
        for (k, b) in buf.chunks_exact_mut(bs as usize).enumerate() {
            let lblk = first + k as u64;
            if self.written_block(ino, lblk)?.is_some() {
                if !(c.dec)(lblk, b) {
                    return Err(Error::Io);
                }
            } else {
                b.fill(0);
            }
        }
        Ok(())
    }

    /// `read` of an encrypted file.
    pub fn read_crypt(
        &mut self,
        ino: u64,
        offset: u64,
        buf: &mut [u8],
        c: &Crypt,
    ) -> Result<usize> {
        let i = self.ino32(ino)?;
        if self.kind_of(i)? != FileKind::Regular {
            return Err(Error::Invalid);
        }
        let size = inode_size(&self.node(i)?.raw);
        if offset >= size || buf.is_empty() {
            return Ok(0);
        }
        let n = buf.len().min((size - offset) as usize);
        let bs = self.bs as u64;
        let first = offset / bs;
        let last = (offset + n as u64).div_ceil(bs);
        let mut plain = vec![0u8; ((last - first) * bs) as usize];
        self.read_plain(i, first, &mut plain, c)?;
        let at = (offset - first * bs) as usize;
        buf[..n].copy_from_slice(&plain[at..at + n]);
        Ok(n)
    }

    /// `write` of an encrypted file: the blocks it touches are read (and
    /// decrypted) where it covers them in part, then all encrypted and
    /// written whole.
    pub fn write_crypt(&mut self, ino: u64, offset: u64, data: &[u8], c: &Crypt) -> Result<usize> {
        let i = self.ino32(ino)?;
        self.write_check()?;
        if self.kind_of(i)? != FileKind::Regular {
            return Err(Error::Invalid);
        }
        if data.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(Error::FileTooBig)?;
        if end > self.max_file_size() {
            return Err(Error::FileTooBig);
        }
        let fit = self.quota_fit(i, offset, data.len() as u64)? as usize;
        let data = &data[..fit];
        let end = offset + fit as u64;
        self.fill_crypt(i, offset, end, Some(data), c)?;
        let (s, n) = self.now();
        let node = self.node(i)?;
        if end > inode_size(&node.raw) {
            set_inode_size(&mut node.raw, end);
        }
        set_time(&mut node.raw, I_MTIME, I_MTIME_EXTRA, s, n);
        set_time(&mut node.raw, I_CTIME, I_CTIME_EXTRA, s, n);
        node.dirty = true;
        Ok(data.len())
    }

    /// Put `data` (zeros if None) over `[from, to)` of an encrypted file.
    fn fill_crypt(
        &mut self,
        i: u32,
        from: u64,
        to: u64,
        data: Option<&[u8]>,
        c: &Crypt,
    ) -> Result<()> {
        let bs = self.bs as u64;
        let first = from / bs;
        let last = to.div_ceil(bs);
        let mut plain = vec![0u8; ((last - first) * bs) as usize];
        // Only the partly covered first and last blocks need what is there.
        let size = inode_size(&self.node(i)?.raw);
        if !from.is_multiple_of(bs) && first * bs < size {
            self.read_plain(i, first, &mut plain[..bs as usize], c)?;
        }
        if !to.is_multiple_of(bs)
            && (last - 1) * bs < size
            && (last - 1 > first || from.is_multiple_of(bs))
        {
            let at = ((last - 1 - first) * bs) as usize;
            self.read_plain(i, last - 1, &mut plain[at..at + bs as usize], c)?;
        }
        let at = (from - first * bs) as usize;
        let span = &mut plain[at..at + (to - from) as usize];
        match data {
            Some(d) => span.copy_from_slice(d),
            None => span.fill(0),
        }
        for (k, b) in plain.chunks_exact_mut(bs as usize).enumerate() {
            if !(c.enc)(first + k as u64, b) {
                return Err(Error::Io);
            }
        }
        self.write_blocks(i, first * bs, &plain)
    }

    /// Zeros over `[from, to)` of an encrypted file, inside the blocks it
    /// maps written (where a punched or truncated range ends in a block).
    pub fn zero_crypt(&mut self, ino: u64, from: u64, to: u64, c: &Crypt) -> Result<()> {
        let i = self.ino32(ino)?;
        self.write_check()?;
        let bs = self.bs as u64;
        let mut pos = from;
        while pos < to {
            let stop = ((pos / bs + 1) * bs).min(to);
            if self.written_block(i, pos / bs)?.is_some() {
                self.fill_crypt(i, pos, stop, None, c)?;
            }
            pos = stop;
        }
        Ok(())
    }

    /// `truncate` of an encrypted file: the block it now ends in gets its
    /// plaintext tail zeroed (encrypted again) before the rest goes.
    pub fn truncate_crypt(&mut self, ino: u64, new_size: u64, c: &Crypt) -> Result<()> {
        let i = self.ino32(ino)?;
        let bs = self.bs as u64;
        let old = inode_size(&self.node(i)?.raw);
        if new_size < old && !new_size.is_multiple_of(bs) {
            let to = ((new_size / bs + 1) * bs).min(old.div_ceil(bs) * bs);
            self.zero_crypt(ino, new_size, to, c)?;
        }
        self.truncate(ino, new_size)
    }
}
