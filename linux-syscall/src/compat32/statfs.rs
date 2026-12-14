//! `statfs` (99), `fstatfs` (100), `statfs64` (268) and `fstatfs64` (269)
//! for i386: Linux's `compat_sys_*statfs*` in `fs/statfs.c`.
//!
//! None of the four was mapped, so a 32-bit `statvfs64(".")` was `ENOSYS`.
//! The Steam client is a 32-bit program and asks exactly that before an
//! update: with the answer missing it decided there were not 250 MB free and
//! quit.
//!
//! Two structures, neither the native one halved:
//!
//! - `struct compat_statfs` (64 bytes): every count 32 bits. Linux answers
//!   `EOVERFLOW` when a block count or size does not fit, and when the inode
//!   counts do not, unless they are `-1` ("unknown"), which it narrows to
//!   `-1` (`put_compat_statfs`).
//! - `struct compat_statfs64` (84 bytes, packed at 4): the counts 64 bits at
//!   4-byte alignment, the sizes 32. The caller passes the size it expects,
//!   and anything but 84 is `EINVAL` (`kcompat_sys_statfs64`). Only a size
//!   that does not fit is `EOVERFLOW` (`put_compat_statfs64`).
//!
//! Both are written as arrays of 32-bit words, each 64-bit count as its two
//! halves, low first, which is the i386 layout without relying on Rust's
//! alignment of a `u64`.

use super::*;
use crate::file::StatFs;
use linux_object::error::LxError;

pub(super) const I386_STATFS: u32 = 99;
pub(super) const I386_FSTATFS: u32 = 100;
pub(super) const I386_STATFS64: u32 = 268;
pub(super) const I386_FSTATFS64: u32 = 269;

/// `sizeof(struct compat_statfs64)` on i386.
const STATFS64_SIZE: usize = 84;

const HIGH: u64 = 0xffff_ffff_0000_0000;

/// `struct compat_statfs`, as 16 words, or `EOVERFLOW`.
pub(super) fn statfs32_words(s: &StatFs) -> LxResult<[u32; 16]> {
    if (s.f_blocks | s.f_bfree | s.f_bavail | s.f_bsize as u64 | s.f_frsize as u64) & HIGH != 0 {
        return Err(LxError::EOVERFLOW);
    }
    // "Unknown" (-1) narrows to -1; any other count that does not fit is
    // an overflow.
    let count = |n: u64| -> LxResult<u32> {
        if n == u64::MAX {
            Ok(u32::MAX)
        } else if n & HIGH != 0 {
            Err(LxError::EOVERFLOW)
        } else {
            Ok(n as u32)
        }
    };
    Ok([
        s.f_type as u32,
        s.f_bsize as u32,
        s.f_blocks as u32,
        s.f_bfree as u32,
        s.f_bavail as u32,
        count(s.f_files)?,
        count(s.f_ffree)?,
        s.f_fsid.0 as u32,
        s.f_fsid.1 as u32,
        s.f_namelen as u32,
        s.f_frsize as u32,
        s.f_flags as u32,
        0,
        0,
        0,
        0,
    ])
}

/// `struct compat_statfs64`, as 21 words, or `EOVERFLOW`.
pub(super) fn statfs64_words(s: &StatFs) -> LxResult<[u32; 21]> {
    if (s.f_bsize as u64 | s.f_frsize as u64) & HIGH != 0 {
        return Err(LxError::EOVERFLOW);
    }
    let lo = |n: u64| n as u32;
    let hi = |n: u64| (n >> 32) as u32;
    Ok([
        s.f_type as u32,
        s.f_bsize as u32,
        lo(s.f_blocks),
        hi(s.f_blocks),
        lo(s.f_bfree),
        hi(s.f_bfree),
        lo(s.f_bavail),
        hi(s.f_bavail),
        lo(s.f_files),
        hi(s.f_files),
        lo(s.f_ffree),
        hi(s.f_ffree),
        s.f_fsid.0 as u32,
        s.f_fsid.1 as u32,
        s.f_namelen as u32,
        s.f_frsize as u32,
        s.f_flags as u32,
        0,
        0,
        0,
        0,
    ])
}

fn put_words(buf: usize, words: &[u32]) -> SysResult {
    if buf == 0 {
        return Err(LxError::EFAULT);
    }
    let bytes: alloc::vec::Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let mut out: UserOutPtr<u8> = buf.into();
    out.write_array(&bytes)?;
    Ok(0)
}

impl Syscall<'_> {
    /// `statfs(2)`, i386 99.
    pub(super) fn sys_statfs32(&self, path: usize, buf: usize) -> SysResult {
        let path = UserInPtr::<u8>::from(path);
        let s = self.statfs_of_path(&path.as_c_path()?)?;
        put_words(buf, &statfs32_words(&s)?)
    }

    /// `fstatfs(2)`, i386 100.
    pub(super) fn sys_fstatfs32(&self, fd: usize, buf: usize) -> SysResult {
        let s = self.statfs_of_fd(FileDesc::from(fd as i32))?;
        put_words(buf, &statfs32_words(&s)?)
    }

    /// `statfs64(2)`, i386 268: `(path, size, buf)`.
    pub(super) fn sys_statfs64_32(&self, path: usize, size: usize, buf: usize) -> SysResult {
        if size != STATFS64_SIZE {
            return Err(LxError::EINVAL);
        }
        let path = UserInPtr::<u8>::from(path);
        let s = self.statfs_of_path(&path.as_c_path()?)?;
        put_words(buf, &statfs64_words(&s)?)
    }

    /// `fstatfs64(2)`, i386 269: `(fd, size, buf)`.
    pub(super) fn sys_fstatfs64_32(&self, fd: usize, size: usize, buf: usize) -> SysResult {
        if size != STATFS64_SIZE {
            return Err(LxError::EINVAL);
        }
        let s = self.statfs_of_fd(FileDesc::from(fd as i32))?;
        put_words(buf, &statfs64_words(&s)?)
    }
}

#[cfg(test)]
mod tests;
