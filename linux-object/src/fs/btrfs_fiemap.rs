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
const FIEMAP_EXTENT_UNKNOWN: u32 = 0x2;
const FIEMAP_EXTENT_DELALLOC: u32 = 0x4;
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
    let node = btrfs_inode_of(&inode);
    if node.is_none() && super::ext4_mount::ext4_extents(&inode, 0, 0).is_none() {
        return None;
    }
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
        let Some(node) = node else {
            // ext4: the volume's byte addresses, unwritten extents flagged.
            let found = super::ext4_mount::ext4_extents(&inode, start, end)
                .unwrap_or(Ok(Vec::new()))
                .map_err(LxError::from)?;
            let extents: Vec<(u64, u64, u64, u32)> = found
                .into_iter()
                .map(|(l, p, n, u)| (l, p, n, if u { FIEMAP_EXTENT_UNWRITTEN } else { 0 }))
                .collect();
            return reply(&mut head, arg, &inode, extents, count, end);
        };
        let (on_disk, delalloc) = node.mapped_extents(start, end, flags & FIEMAP_FLAG_SYNC != 0)?;
        // (logical, physical, length, flags) of each extent of the map.
        let mut extents: Vec<(u64, u64, u64, u32)> = on_disk
            .iter()
            .map(|e| {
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
                (e.logical, e.physical, e.length, f)
            })
            .collect();
        // Written, not yet given a place on the disk: Linux shows it with no
        // address, `DELALLOC | UNKNOWN`, until writeback (`filefrag -v`).
        if let Some((from, to)) = delalloc {
            let at = extents.partition_point(|e| e.0 < from);
            let f = FIEMAP_EXTENT_DELALLOC | FIEMAP_EXTENT_UNKNOWN;
            extents.insert(at, (from, 0, to - from, f));
        }
        reply(&mut head, arg, &inode, extents, count, end)
    })())
}

/// Write the extents found back to the caller's `struct fiemap`.
fn reply(
    head: &mut [u8],
    arg: usize,
    inode: &alloc::sync::Arc<dyn rcore_fs::vfs::INode>,
    extents: Vec<(u64, u64, u64, u32)>,
    count: usize,
    end: u64,
) -> LxResult<usize> {
    let size = inode.metadata()?.size as u64;
    if count == 0 {
        put32(head, 20, extents.len() as u32);
        UserOutPtr::<u8>::from(arg).write_array(head)?;
        return Ok(0);
    }
    let n = extents.len().min(count);
    let mut out = Vec::new();
    out.try_reserve_exact(HEADER + n * EXTENT)
        .map_err(|_| LxError::ENOMEM)?;
    out.extend_from_slice(head);
    out.resize(HEADER + n * EXTENT, 0);
    for (i, &(logical, physical, length, mut f)) in extents.iter().take(n).enumerate() {
        let o = HEADER + i * EXTENT;
        // The file's last extent, which may be preallocated room past its
        // end (`fallocate -k`): one that only reaches the end is not the
        // last while room follows it (generic/677).
        if i + 1 == extents.len() && (end >= size || logical + length >= size) {
            f |= FIEMAP_EXTENT_LAST;
        }
        put64(&mut out, o, logical);
        put64(&mut out, o + 8, physical);
        put64(&mut out, o + 16, length);
        put32(&mut out, o + 40, f);
    }
    put32(&mut out, 20, n as u32);
    UserOutPtr::<u8>::from(arg).write_array(&out)?;
    Ok(0)
}

/// `FITRIM` on `file`'s filesystem when it is btrfs, else `None`:
/// `(start, len, minlen)` in, the bytes trimmed out (`btrfs_ioctl_fitrim`).
pub fn btrfs_trim(file: &File, start: u64, len: u64, minlen: u64) -> Option<LxResult<u64>> {
    let inode = file.inode();
    let node = btrfs_inode_of(&inode)?;
    // Shorter than a sector is EINVAL, before anything is looked at.
    if len < 4096 {
        return Some(Err(LxError::EINVAL));
    }
    Some(node.trim(start, len, minlen).map_err(LxError::from))
}
