//! Where btrfs keeps a file's fs-verity metadata, in Linux's on-disk format
//! (`fs/btrfs/verity.c`). The Merkle tree and the descriptor are opaque here:
//! what they hold is the caller's (the kernel's `fsverity`).
//!
//! - `(ino, VERITY_DESC_ITEM_KEY, 0)`: a `btrfs_verity_descriptor_item`, the
//!   size of the descriptor (a `__le64`), sixteen reserved bytes and an
//!   `encryption` byte, 25 bytes in all.
//! - `(ino, VERITY_DESC_ITEM_KEY, 1..)`: the descriptor itself, from byte 0,
//!   the key offset of each item being one past its first byte.
//! - `(ino, VERITY_MERKLE_ITEM_KEY, off)`: the Merkle tree, `off` its byte
//!   offset in the tree.
//!
//! Every item holds at most 2048 bytes, as Linux writes them. A file whose
//! descriptor is in place gets `BTRFS_INODE_RO_VERITY` in its inode's
//! `ro_flags`, and the volume `BTRFS_FEATURE_COMPAT_RO_VERITY`.

use alloc::vec;
use alloc::vec::Vec;

use crate::fs::Btrfs;
use crate::structs::*;
use crate::{Error, Result};

/// The most bytes one verity item holds (`write_key_bytes`).
pub const VERITY_ITEM_MAX: usize = 2048;
/// `sizeof(struct btrfs_verity_descriptor_item)`.
pub const VERITY_DESC_ITEM_LEN: usize = 25;
/// The descriptor sizes `get_verity_descriptor` answers (Linux's INT_MAX
/// bound, and fs/verity's `FS_VERITY_MAX_DESCRIPTOR_SIZE` of 16 KiB well
/// below it): a size off the disk is what a buffer is allocated to.
pub const VERITY_DESC_MAX: u64 = 16384;

/// Which of the two kinds of item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerityItems {
    Descriptor,
    MerkleTree,
}

impl VerityItems {
    fn key_type(self) -> u8 {
        match self {
            VerityItems::Descriptor => VERITY_DESC_ITEM_KEY,
            VerityItems::MerkleTree => VERITY_MERKLE_ITEM_KEY,
        }
    }
}

/// One mapping of a file range onto the volume, as `FIEMAP` reports it:
/// `physical` is the btrfs logical address of the bytes, which is what Linux
/// btrfs gives as `fe_physical`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappedExtent {
    pub logical: u64,
    pub physical: u64,
    pub len: u64,
    /// Not plain bytes on the disk (compressed, or preallocated).
    pub encoded: bool,
    pub unwritten: bool,
}

impl Btrfs {
    /// The whole `btrfs_inode_item::flags`, `ro_flags` in its top half.
    pub fn inode_flags(&mut self, ino: u64) -> Result<u64> {
        Ok(self.read_inode(ino)?.flags)
    }

    /// Replace the bottom half of the inode's flags (`flags`, what chattr
    /// changes), keeping `ro_flags` as they are.
    pub fn set_inode_flags(&mut self, ino: u64, flags: u32) -> Result<()> {
        self.begin_write()?;
        let mut inode = self.read_inode(ino)?;
        inode.flags = (inode.flags & !0xffff_ffff) | flags as u64;
        inode.ctime = self.now();
        self.write_inode(ino, &inode)?;
        self.commit(false)
    }

    /// Whether the file has fs-verity.
    pub fn is_verity(&mut self, ino: u64) -> Result<bool> {
        Ok(self.inode_flags(ino)? & INODE_RO_VERITY != 0)
    }

    /// Drop every item of `kind` of `ino` (`drop_verity_items`): what an
    /// enable starts with and what a failed one rolls back.
    pub fn verity_drop(&mut self, ino: u64, kind: VerityItems) -> Result<usize> {
        let ty = kind.key_type();
        let mut keys = Vec::new();
        {
            let mut t = self.tree();
            t.iter_from(FS_TREE, Key::new(ino, ty, 0), |key, _| {
                if key.objectid != ino || key.item_type != ty {
                    return Ok(false);
                }
                keys.push(*key);
                Ok(true)
            })?;
        }
        if keys.is_empty() {
            return Ok(0);
        }
        self.prepare_mutation()?;
        for key in &keys {
            self.tree().delete(FS_TREE, *key)?;
        }
        self.commit(false)?;
        Ok(keys.len())
    }

    /// `write_key_bytes`: `data` as items of `kind` from byte `offset`.
    pub fn verity_write(&mut self, ino: u64, kind: VerityItems, offset: u64, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        offset
            .checked_add(data.len() as u64)
            .ok_or(Error::Invalid)?;
        self.prepare_mutation()?;
        let ty = kind.key_type();
        let mut done = 0usize;
        while done < data.len() {
            let n = (data.len() - done).min(VERITY_ITEM_MAX);
            let key = Key::new(ino, ty, offset + done as u64);
            self.tree().insert(FS_TREE, key, &data[done..done + n])?;
            done += n;
        }
        self.commit(false)
    }

    /// `read_key_bytes`: as many bytes of `kind` from byte `offset` as there
    /// are without a gap, up to `buf.len()`. Returns how many it copied.
    pub fn verity_read(&mut self, ino: u64, kind: VerityItems, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let ty = kind.key_type();
        // The item holding `offset` starts at or before it.
        let start = {
            let mut t = self.tree();
            match t.prev_item(FS_TREE, Key::new(ino, ty, offset))? {
                Some((key, _)) if key.objectid == ino && key.item_type == ty => key.offset,
                _ => return Ok(0),
            }
        };
        let mut pos = offset;
        let mut copied = 0usize;
        let mut t = self.tree();
        t.iter_from(FS_TREE, Key::new(ino, ty, start), |key, data| {
            if key.objectid != ino || key.item_type != ty {
                return Ok(false);
            }
            let end = key.offset.saturating_add(data.len() as u64);
            if copied > 0 {
                // The next item must start where the last one ended.
                if key.offset != pos {
                    return Ok(false);
                }
            } else if key.offset > pos || end <= pos {
                return Ok(false);
            }
            let from = (pos - key.offset) as usize;
            let n = (data.len() - from).min(buf.len() - copied);
            buf[copied..copied + n].copy_from_slice(&data[from..from + n]);
            copied += n;
            pos += n as u64;
            Ok(copied < buf.len())
        })?;
        Ok(copied)
    }

    /// `finish_verity`: the descriptor item and the descriptor, then the
    /// inode's `RO_VERITY` flag and the volume's `COMPAT_RO_VERITY`.
    pub fn verity_finish(&mut self, ino: u64, desc: &[u8]) -> Result<()> {
        let mut item = [0u8; VERITY_DESC_ITEM_LEN];
        item[..8].copy_from_slice(&(desc.len() as u64).to_le_bytes());
        self.verity_write(ino, VerityItems::Descriptor, 0, &item)?;
        self.verity_write(ino, VerityItems::Descriptor, 1, desc)?;
        self.begin_write()?;
        let mut inode = self.read_inode(ino)?;
        inode.flags |= INODE_RO_VERITY;
        inode.ctime = self.now();
        self.write_inode(ino, &inode)?;
        let ro = self.vol.sb.compat_ro_flags();
        if ro & COMPAT_RO_VERITY == 0 {
            self.vol.sb.set_compat_ro_flags(ro | COMPAT_RO_VERITY);
            self.sb_dirty = true;
        }
        self.commit(false)
    }

    /// `btrfs_get_verity_descriptor`: the descriptor of a verity file.
    pub fn verity_descriptor(&mut self, ino: u64) -> Result<Vec<u8>> {
        let mut item = [0u8; VERITY_DESC_ITEM_LEN];
        let got = self.verity_read(ino, VerityItems::Descriptor, 0, &mut item)?;
        if got < 8 {
            return Err(Error::Corrupt("verity descriptor item"));
        }
        if item[8..24].iter().any(|&b| b != 0) {
            return Err(Error::Corrupt("verity descriptor item reserved bytes"));
        }
        let size = u64::from_le_bytes(item[..8].try_into().unwrap());
        if size > VERITY_DESC_MAX {
            return Err(Error::Corrupt("verity descriptor size"));
        }
        let mut desc = vec![0u8; size as usize];
        let got = self.verity_read(ino, VerityItems::Descriptor, 1, &mut desc)?;
        if got != desc.len() {
            return Err(Error::Io);
        }
        Ok(desc)
    }

    /// The file's extents overlapping `[start, start + len)`, in order,
    /// holes left out (`FIEMAP`).
    pub fn extent_map(&mut self, ino: u64, start: u64, len: u64) -> Result<Vec<MappedExtent>> {
        let end = start.saturating_add(len);
        let mut out = Vec::new();
        for (off, ext, raw) in self.extents_in_range(ino, start, end)? {
            match ext {
                FileExtent::Regular {
                    disk_bytenr,
                    offset,
                    num_bytes,
                    compression,
                    ..
                } => {
                    if disk_bytenr == 0 || num_bytes == 0 {
                        continue; // a hole
                    }
                    if off + num_bytes <= start || off >= end {
                        continue;
                    }
                    let compressed = compression != COMPRESS_NONE;
                    out.push(MappedExtent {
                        logical: off,
                        physical: if compressed { disk_bytenr } else { disk_bytenr + offset },
                        len: num_bytes,
                        encoded: compressed,
                        unwritten: raw.get(20) == Some(&FILE_EXTENT_PREALLOC),
                    });
                }
                FileExtent::Inline { ram_bytes, .. } => {
                    out.push(MappedExtent {
                        logical: off,
                        physical: 0,
                        len: ram_bytes,
                        encoded: true,
                        unwritten: false,
                    });
                }
            }
        }
        Ok(out)
    }
}
