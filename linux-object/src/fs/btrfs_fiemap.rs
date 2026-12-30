//! `FS_IOC_FIEMAP` on a btrfs file: its extents, as `btrfs_fiemap` reports
//! them (the volume's logical addresses, inline data flagged). xfstests
//! skipped 23 tests on btrfs for want of it.

use alloc::vec::Vec;
use core::convert::TryInto;
use kernel_hal::user::{UserInPtr, UserOutPtr};

use super::btrfs_mount::btrfs_inode_of;
use super::file::cache_flush;
use super::File;
use crate::error::{LxError, LxResult};

const FS_IOC_FIEMAP: u32 = 0xc020_660b;
const HEADER: usize = 32;
const EXTENT: usize = 56;
const MAX_EXTENTS: usize = (u32::MAX as usize) / EXTENT;
const FIEMAP_FLAG_SYNC: u32 = 1;
const FIEMAP_EXTENT_LAST: u32 = 0x1;
const FIEMAP_EXTENT_ENCODED: u32 = 0x8;
const FIEMAP_EXTENT_NOT_ALIGNED: u32 = 0x100;
const FIEMAP_EXTENT_DATA_INLINE: u32 = 0x200;
const FIEMAP_EXTENT_UNWRITTEN: u32 = 0x800;
const FIEMAP_EXTENT_SHARED: u32 = 0x2000;

fn get64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn get32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

/// `ioctl(FS_IOC_FIEMAP)` on `file` when it is on btrfs, else `None`.
pub fn btrfs_fiemap_ioctl(file: &File, cmd: u32, arg: usize) -> Option<LxResult<usize>> {
    if cmd != FS_IOC_FIEMAP {
        return None;
    }
    let inode = file.inode();
    let node = btrfs_inode_of(&inode)?;
    Some((|| {
        let mut head = UserInPtr::<u8>::from(arg).read_array(HEADER)?;
        let start = get64(&head, 0);
        let len = get64(&head, 8);
        let flags = get32(&head, 16);
        let count = get32(&head, 24) as usize;
        if flags & !FIEMAP_FLAG_SYNC != 0 {
            // `fiemap_prep`: the flags it does not know go back, EBADR.
            put32(&mut head, 16, flags & !FIEMAP_FLAG_SYNC);
            UserOutPtr::<u8>::from(arg).write_array(&head)?;
            return Err(LxError::EBADR);
        }
        if len == 0 {
            return Err(LxError::EINVAL);
        }
        if count > MAX_EXTENTS {
            return Err(LxError::EINVAL);
        }
        // Stores through a mapping, and the page cache, are the file's data.
        if let Ok(m) = inode.metadata() {
            cache_flush(&inode, 0, m.size);
        }
        let end = start.saturating_add(len);
        let extents = node.mapped_extents(start, end)?;
        let size = inode.metadata()?.size as u64;
        let last_of_file = |e: &btrfs::fs::MappedExtent| e.logical + e.length >= size;
        if count == 0 {
            put32(&mut head, 20, extents.len() as u32);
            UserOutPtr::<u8>::from(arg).write_array(&head)?;
            return Ok(0);
        }
        let n = extents.len().min(count);
        let mut out = Vec::new();
        out.try_reserve_exact(HEADER + n * EXTENT)
            .map_err(|_| LxError::ENOMEM)?;
        out.extend_from_slice(&head);
        out.resize(HEADER + n * EXTENT, 0);
        for (i, e) in extents.iter().take(n).enumerate() {
            let o = HEADER + i * EXTENT;
            let mut f = 0;
            if e.inline {
                f |= FIEMAP_EXTENT_DATA_INLINE | FIEMAP_EXTENT_NOT_ALIGNED;
            }
            if e.compressed {
                f |= FIEMAP_EXTENT_ENCODED;
            }
            if e.shared {
                f |= FIEMAP_EXTENT_SHARED;
            }
            if e.unwritten {
                f |= FIEMAP_EXTENT_UNWRITTEN;
            }
            if last_of_file(e) || (i + 1 == extents.len() && end >= size) {
                f |= FIEMAP_EXTENT_LAST;
            }
            put64(&mut out, o, e.logical);
            put64(&mut out, o + 8, e.physical);
            put64(&mut out, o + 16, e.length);
            put32(&mut out, o + 40, f);
        }
        put32(&mut out, 20, n as u32);
        UserOutPtr::<u8>::from(arg).write_array(&out)?;
        Ok(0)
    })())
}
