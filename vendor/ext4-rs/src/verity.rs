//! What ext4 keeps for fs-verity, as Linux lays it out (`fs/ext4/verity.c`):
//! the Merkle tree in the file's own blocks past its end, from the first
//! 64 KiB boundary after `i_size`; the descriptor after the tree, in the
//! next block, and its length as a `__le32` in the last four bytes of the
//! block it ends in. The inode has the `VERITY` flag and the volume the
//! `verity` feature. An encrypted file's metadata is encrypted as its
//! data is, by the block it is in.

use alloc::vec;
use alloc::vec::Vec;

use crate::crypt::Crypt;
use crate::extent::Mapping;
use crate::fs::{Ext4, FileKind};
use crate::layout::*;
use crate::ops::inode_size;
use crate::{le, Error, Result};

/// `ext4_verity_metadata_pos`: where the tree starts, past the data.
pub fn metadata_pos(size: u64) -> u64 {
    size.next_multiple_of(65536)
}

impl Ext4 {
    /// Whether `ino` has the `VERITY` flag.
    pub fn is_verity(&mut self, ino: u64) -> Result<bool> {
        Ok(self.inode_flags(ino)? & FL_VERITY != 0)
    }

    /// Whether the volume has the `verity` feature.
    pub fn has_feature_verity(&self) -> bool {
        self.ro_compat() & RO_COMPAT_VERITY != 0
    }

    fn regular(&mut self, ino: u64) -> Result<u32> {
        let i = self.ino32(ino)?;
        if self.kind_of(i)? != FileKind::Regular {
            return Err(Error::Invalid);
        }
        Ok(i)
    }

    /// Whole blocks from `first`, as written: decrypted with `c` where the
    /// file is encrypted, zeros where nothing is written.
    fn meta_blocks(&mut self, i: u32, first: u64, buf: &mut [u8], c: Option<&Crypt>) -> Result<()> {
        let bs = self.bs as u64;
        self.read_blocks(i, first * bs, buf)?;
        for (k, b) in buf.chunks_exact_mut(bs as usize).enumerate() {
            let lblk = first + k as u64;
            let written = matches!(
                self.map(i)?.lookup(lblk),
                Mapping::Mapped {
                    unwritten: false,
                    ..
                }
            );
            if !written {
                b.fill(0);
            } else if let Some(c) = c {
                if !(c.dec)(lblk, b) {
                    return Err(Error::Io);
                }
            }
        }
        Ok(())
    }

    /// The bytes at `pos` (past the data), read back.
    pub fn verity_read(
        &mut self,
        ino: u64,
        pos: u64,
        buf: &mut [u8],
        c: Option<&Crypt>,
    ) -> Result<()> {
        let i = self.regular(ino)?;
        if buf.is_empty() {
            return Ok(());
        }
        let bs = self.bs as u64;
        let first = pos / bs;
        let last = (pos + buf.len() as u64).div_ceil(bs);
        let mut all = vec![0u8; ((last - first) * bs) as usize];
        self.meta_blocks(i, first, &mut all, c)?;
        let at = (pos - first * bs) as usize;
        buf.copy_from_slice(&all[at..at + buf.len()]);
        Ok(())
    }

    /// Write `data` at `pos`, past the file's end: its size and times stay.
    pub fn verity_write(
        &mut self,
        ino: u64,
        pos: u64,
        data: &[u8],
        c: Option<&Crypt>,
    ) -> Result<()> {
        let i = self.regular(ino)?;
        self.write_check()?;
        if data.is_empty() {
            return Ok(());
        }
        let end = pos
            .checked_add(data.len() as u64)
            .ok_or(Error::FileTooBig)?;
        if end > self.max_file_size() {
            return Err(Error::FileTooBig);
        }
        let Some(c) = c else {
            return self.write_blocks(i, pos, data);
        };
        let bs = self.bs as u64;
        let first = pos / bs;
        let last = end.div_ceil(bs);
        let mut all = vec![0u8; ((last - first) * bs) as usize];
        if !pos.is_multiple_of(bs) {
            self.meta_blocks(i, first, &mut all[..bs as usize], Some(c))?;
        }
        if end % bs != 0 && (last - 1 > first || pos.is_multiple_of(bs)) {
            let at = ((last - 1 - first) * bs) as usize;
            self.meta_blocks(i, last - 1, &mut all[at..at + bs as usize], Some(c))?;
        }
        let at = (pos - first * bs) as usize;
        all[at..at + data.len()].copy_from_slice(data);
        for (k, b) in all.chunks_exact_mut(bs as usize).enumerate() {
            if !(c.enc)(first + k as u64, b) {
                return Err(Error::Io);
            }
        }
        self.write_blocks(i, first * bs, &all)
    }

    /// Give back every block past the file's end: what an earlier enable
    /// left, or room `fallocate` kept (`ext4_begin_enable_verity`).
    pub fn verity_drop(&mut self, ino: u64) -> Result<()> {
        let i = self.regular(ino)?;
        self.write_check()?;
        let bs = self.bs as u64;
        let size = inode_size(&self.node(i)?.raw);
        let keep = size.div_ceil(bs);
        let freed = self.map(i)?.remove(keep, 1 << 32);
        let mut total = 0;
        for (p, n) in freed {
            self.free_blocks(p, n)?;
            total += n;
        }
        self.add_blocks(i, -(total as i64))?;
        self.account_tree(i)
    }

    /// `ext4_end_enable_verity`: the descriptor after a tree of
    /// `tree_size` bytes, its length at the end of its last block, and the
    /// file verity from now on.
    pub fn verity_finish(
        &mut self,
        ino: u64,
        tree_size: u64,
        desc: &[u8],
        c: Option<&Crypt>,
    ) -> Result<()> {
        let i = self.regular(ino)?;
        self.write_check()?;
        let bs = self.bs as u64;
        let size = inode_size(&self.node(i)?.raw);
        let desc_pos = (metadata_pos(size) + tree_size).next_multiple_of(bs);
        let size_pos = (desc_pos + desc.len() as u64 + 4).next_multiple_of(bs) - 4;
        let mut tail = vec![0u8; (size_pos + 4 - desc_pos) as usize];
        tail[..desc.len()].copy_from_slice(desc);
        let n = tail.len();
        le::put32(&mut tail, n - 4, desc.len() as u32);
        self.verity_write(ino, desc_pos, &tail, c)?;
        let f = self.inode_flags(ino)?;
        self.set_inode_flags(ino, f | FL_VERITY)?;
        if !self.has_feature_verity() {
            let v = self.ro_compat() | RO_COMPAT_VERITY;
            le::put32(&mut self.sb, S_FEATURE_RO_COMPAT, v);
        }
        Ok(())
    }

    /// `ext4_get_verity_descriptor`: the descriptor of a verity file.
    pub fn verity_descriptor(&mut self, ino: u64, c: Option<&Crypt>) -> Result<Vec<u8>> {
        let i = self.regular(ino)?;
        let bs = self.bs as u64;
        let end = self
            .map(i)?
            .list
            .iter()
            .map(|e| e.end() * bs)
            .max()
            .ok_or(Error::Corrupt("verity file without metadata"))?;
        let size = inode_size(&self.node(i)?.raw);
        let mut n = [0u8; 4];
        self.verity_read(ino, end - 4, &mut n, c)?;
        let len = u32::from_le_bytes(n) as u64;
        let desc_pos = (end - 4).checked_sub(len).map(|p| p / bs * bs);
        match desc_pos {
            Some(p) if len <= 16384 && p >= metadata_pos(size) => {
                let mut d = vec![0u8; len as usize];
                self.verity_read(ino, p, &mut d, c)?;
                Ok(d)
            }
            _ => Err(Error::Corrupt("verity descriptor")),
        }
    }
}
