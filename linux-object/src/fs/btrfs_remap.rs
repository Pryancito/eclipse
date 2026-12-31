//! `FICLONE`, `FICLONERANGE`, `FIDEDUPERANGE` and `copy_file_range(2)`
//! reflinks on the kernel's own btrfs mount (`btrfs_mount`): the files share
//! extents (see `btrfs::fs::reflink`) instead of copying bytes. Also
//! `BTRFS_IOC_DEFRAG(_RANGE)` and `fallocate`'s collapse, insert and zero
//! range, which move the same extents around.
//!
//! The checks are the VFS's (`ioctl_file_clone`, `vfs_clone_file_range`,
//! `vfs_dedupe_file_range`, `generic_remap_file_range_prep`) in their order,
//! which is what tells the errnos apart; the range rules are the
//! filesystem's (`Btrfs::clone_range`). The page cache above both files is
//! written down before and the destination's read again after.

use alloc::sync::Arc;
use core::convert::TryInto;

use kernel_hal::user::{UserInPtr, UserOutPtr};
use rcore_fs::vfs::{FileType, INode};

use super::btrfs_mount::{btrfs_of, BtrfsMountFs};
use super::eclipsefs_ioctl::FsIoctlContext;
use super::file::{cache_flush, cache_grew, cache_reload, cache_truncate};
use super::{File, FileLike, FICLONE, FICLONERANGE, FIDEDUPERANGE};
use crate::error::{LxError, LxResult};

/// `FILE_DEDUPE_RANGE_SAME` / `FILE_DEDUPE_RANGE_DIFFERS`.
const DEDUPE_SAME: i32 = 0;
const DEDUPE_DIFFERS: i32 = 1;
/// `FS_IMMUTABLE_FL` / `FS_APPEND_FL`: such a file takes no remap (`EPERM`).
const FS_IMMUTABLE_FL: u32 = 0x10;
const FS_APPEND_FL: u32 = 0x20;
/// `vfs_dedupe_file_range`'s cap on one request.
const MAX_DEDUPE: u64 = 1 << 30;
const PAGE_SIZE: usize = 4096;
const CAP_SYS_ADMIN: u32 = 21;
/// `BTRFS_IOC_DEFRAG` (a `btrfs_ioctl_vol_args`, unused) and
/// `BTRFS_IOC_DEFRAG_RANGE` (`struct btrfs_ioctl_defrag_range_args`).
const BTRFS_IOC_DEFRAG: u32 = 0x5000_9402;
const BTRFS_IOC_DEFRAG_RANGE: u32 = 0x4030_9410;
/// `BTRFS_DEFRAG_RANGE_COMPRESS` / `_START_IO` / `_COMPRESS_LEVEL` /
/// `_NOCOMPRESS`.
const DEFRAG_COMPRESS: u64 = 0x1;
const DEFRAG_COMPRESS_LEVEL: u64 = 0x4;
const DEFRAG_NOCOMPRESS: u64 = 0x8;
const DEFRAG_FLAGS: u64 = DEFRAG_COMPRESS | 0x2 | DEFRAG_NOCOMPRESS | DEFRAG_COMPRESS_LEVEL;
/// `BTRFS_NR_COMPRESS_TYPES`: zlib 1, lzo 2, zstd 3.
const NR_COMPRESS_TYPES: u32 = 4;

fn get16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}
fn get32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn get64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}
fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// One file of a remap: the btrfs mount and inode behind it.
struct Side {
    inode: Arc<dyn INode>,
    fs: Arc<BtrfsMountFs>,
    ino: u64,
}

impl Side {
    fn of(file: &File) -> Option<Self> {
        let inode = file.inode();
        let (fs, ino) = btrfs_of(&inode)?;
        Some(Self { inode, fs, ino })
    }

    /// `EISDIR` if either file is a directory, `EINVAL` if either is not
    /// a regular file.
    fn regular_with(&self, other: &Side) -> LxResult<()> {
        let (a, b) = (self.inode.metadata()?.type_, other.inode.metadata()?.type_);
        if a == FileType::Dir || b == FileType::Dir {
            return Err(LxError::EISDIR);
        }
        if a != FileType::File || b != FileType::File {
            return Err(LxError::EINVAL);
        }
        Ok(())
    }

    /// `EPERM` for an immutable or append-only file.
    fn may_change(&self) -> LxResult<()> {
        match self.inode.fs_flags() {
            Some(f) if f & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0 => Err(LxError::EPERM),
            _ => Ok(()),
        }
    }
}

/// The ioctls of this module on `file`: `None` when `file` is not on the
/// kernel's btrfs mount or `cmd` is another ioctl.
pub fn btrfs_remap_ioctl(
    file: &File,
    cmd: u32,
    arg: usize,
    ctx: &dyn FsIoctlContext,
) -> Option<LxResult<usize>> {
    if matches!(cmd, BTRFS_IOC_DEFRAG | BTRFS_IOC_DEFRAG_RANGE) {
        return Side::of(file).map(|f| defrag(ctx, file, &f, cmd, arg));
    }
    if !matches!(cmd, FICLONE | FICLONERANGE | FIDEDUPERANGE) {
        return None;
    }
    let Some(dst) = Side::of(file) else {
        return special_node(ctx, file, cmd, arg);
    };
    Some(match cmd {
        FICLONE => clone(ctx, file, &dst, arg as i32, 0, 0, 0),
        FICLONERANGE => UserInPtr::<u8>::from(arg)
            .read_array(32)
            .map_err(LxError::from)
            .and_then(|b| {
                clone(
                    ctx,
                    file,
                    &dst,
                    get64(&b, 0) as i64 as i32,
                    get64(&b, 8),
                    get64(&b, 16),
                    get64(&b, 24),
                )
            }),
        _ => dedupe(ctx, &dst, arg),
    })
}

/// Whether `file` is a device node, FIFO or socket: one that lives on the
/// filesystem of its directory (a btrfs one here) while its inode is the
/// device's, so to the VFS it is "same superblock, not a regular file".
fn is_special(file: &File) -> bool {
    file.inode().metadata().is_ok_and(|m| {
        matches!(
            m.type_,
            FileType::CharDevice | FileType::BlockDevice | FileType::NamedPipe | FileType::Socket
        )
    })
}

/// A remap ioctl on a device node, FIFO or socket: `EINVAL` as
/// `generic_file_rw_checks` / `vfs_dedupe_file_range` give it, when the
/// other file is on a btrfs mount (or for a dedupe, which checks its
/// source's kind first); `None` otherwise.
fn special_node(
    ctx: &dyn FsIoctlContext,
    file: &File,
    cmd: u32,
    arg: usize,
) -> Option<LxResult<usize>> {
    if !is_special(file) {
        return None;
    }
    if cmd == FIDEDUPERANGE {
        return Some(Err(LxError::EINVAL));
    }
    let src_fd = if cmd == FICLONE {
        arg as i32
    } else {
        let b = UserInPtr::<u8>::from(arg).read_array(8).ok()?;
        get64(&b, 0) as i64 as i32
    };
    let src = ctx.file(src_fd).ok()?;
    Side::of(&src).map(|_| Err(LxError::EINVAL))
}

/// `ioctl_file_clone`: `[src_off, src_off + len)` of descriptor `src_fd`
/// (to its end when `len` is 0) into `file` at `dst_off`.
fn clone(
    ctx: &dyn FsIoctlContext,
    file: &File,
    dst: &Side,
    src_fd: i32,
    src_off: u64,
    len: u64,
    dst_off: u64,
) -> LxResult<usize> {
    let src_file = ctx.file(src_fd)?;
    let Some(src) = Side::of(&src_file) else {
        if is_special(&src_file) {
            return Err(if super::path_is_read_only(file.path()) {
                LxError::EROFS
            } else {
                LxError::EINVAL
            });
        }
        return Err(LxError::EXDEV);
    };
    if !Arc::ptr_eq(&src.fs, &dst.fs) {
        return Err(LxError::EXDEV);
    }
    if super::path_is_read_only(file.path()) {
        return Err(LxError::EROFS);
    }
    // `generic_file_rw_checks`: kinds, then open modes.
    src.regular_with(dst)?;
    if !src_file.flags().readable() || !file.flags().writable() || file.flags().is_append() {
        return Err(LxError::EBADF);
    }
    // `remap_verify_area`: no negative offset or length, no end past
    // `loff_t`'s range.
    let fits = |off: u64| (off as i64).checked_add(len as i64).is_some_and(|e| e >= 0);
    if (src_off as i64) < 0
        || (dst_off as i64) < 0
        || (len as i64) < 0
        || !fits(src_off)
        || !fits(dst_off)
    {
        return Err(LxError::EINVAL);
    }
    dst.may_change()?;
    // `generic_remap_checks`'s `IS_SWAPFILE` on both sides.
    super::swap::deny_change(&*src.inode)?;
    super::swap::deny_change(&*dst.inode)?;
    // `generic_remap_file_range_prep`: `file_modified` first.
    super::file::setid::remove_privs(&dst.inode);
    cache_flush(&src.inode, src_off as usize, len_or_all(len));
    cache_flush(&dst.inode, dst_off as usize, len_or_all(len));
    let old = size_of(&dst.inode);
    let n = dst
        .fs
        .remap(src.ino, src_off, dst.ino, dst_off, len, false)?
        .unwrap_or(0);
    reload(&dst.inode, dst_off, n, old);
    // A destination opened `O_SYNC`/`O_DSYNC` or marked `chattr +S` has
    // the remap on the disk when the call returns (generic/628).
    let sync_inode = dst.inode.fs_flags().is_some_and(|f| f & 0x8 != 0);
    if file.flags().contains(super::OpenFlags::DSYNC) || sync_inode {
        dst.inode.sync_all()?;
    }
    Ok(0)
}

/// `ioctl_file_dedupe_range`: `struct file_dedupe_range` at `arg`, the
/// source being `file`; each destination's status and bytes go back.
fn dedupe(ctx: &dyn FsIoctlContext, src: &Side, arg: usize) -> LxResult<usize> {
    let head = UserInPtr::<u8>::from(arg).read_array(24)?;
    let count = get16(&head, 16) as usize;
    if 24 + 32 * count > PAGE_SIZE {
        return Err(LxError::ENOMEM);
    }
    let mut buf = UserInPtr::<u8>::from(arg).read_array(24 + 32 * count)?;
    let src_off = get64(&buf, 0);
    let len = get64(&buf, 8);
    if get16(&buf, 18) != 0 || get32(&buf, 20) != 0 {
        return Err(LxError::EINVAL);
    }
    if (src_off as i64) < 0 || (len as i64) < 0 {
        return Err(LxError::EINVAL);
    }
    let meta = src.inode.metadata()?;
    if meta.type_ == FileType::Dir {
        return Err(LxError::EISDIR);
    }
    if meta.type_ != FileType::File {
        return Err(LxError::EINVAL);
    }
    if src_off
        .checked_add(len)
        .is_none_or(|e| e > meta.size as u64)
    {
        return Err(LxError::EINVAL);
    }
    let len = len.min(MAX_DEDUPE);
    cache_flush(&src.inode, src_off as usize, len as usize);
    for i in 0..count {
        let at = 24 + 32 * i;
        put64(&mut buf, at + 16, 0);
        put32(&mut buf, at + 24, DEDUPE_SAME as u32);
    }
    for i in 0..count {
        let at = 24 + 32 * i;
        let (status, done) = if get32(&buf, at + 28) != 0 {
            (-(LxError::EINVAL as i32), 0)
        } else {
            let dst_fd = get64(&buf, at) as i64 as i32;
            match dedupe_one(ctx, src, src_off, dst_fd, get64(&buf, at + 8), len) {
                Ok(Some(n)) => (DEDUPE_SAME, n),
                Ok(None) => (DEDUPE_DIFFERS, 0),
                Err(e) => (-(e as i32), 0),
            }
        };
        put64(&mut buf, at + 16, done);
        put32(&mut buf, at + 24, status as u32);
    }
    UserOutPtr::<u8>::from(arg).write_array(&buf)?;
    Ok(0)
}

/// `vfs_dedupe_file_range_one` for destination descriptor `dst_fd`.
fn dedupe_one(
    ctx: &dyn FsIoctlContext,
    src: &Side,
    src_off: u64,
    dst_fd: i32,
    dst_off: u64,
    len: u64,
) -> LxResult<Option<u64>> {
    let dst_file = ctx.file(dst_fd)?;
    if super::path_is_read_only(dst_file.path()) {
        return Err(LxError::EROFS);
    }
    if (dst_off as i64) < 0 || dst_off.checked_add(len).is_none() {
        return Err(LxError::EINVAL);
    }
    // `may_dedupe_file`: open for writing, the caller's own file, one it
    // may write, or CAP_SYS_ADMIN.
    let dst_inode = dst_file.inode();
    let meta = dst_inode.metadata()?;
    let euid = ctx.euid();
    let may = dst_file.flags().writable()
        || ctx.capable(CAP_SYS_ADMIN)
        || meta.uid as u32 == euid
        || meta.mode & 0o002 != 0;
    if !may {
        return Err(LxError::EPERM);
    }
    // A device node or FIFO in the same directory tree: no
    // `remap_file_range` for it.
    if is_special(&dst_file) {
        return Err(LxError::EINVAL);
    }
    let dst = Side::of(&dst_file).ok_or(LxError::EXDEV)?;
    // `generic_remap_checks`: neither one may be a swap area, the status
    // of this destination.
    super::swap::deny_change(&*src.inode)?;
    super::swap::deny_change(&*dst.inode)?;
    if !Arc::ptr_eq(&src.fs, &dst.fs) {
        return Err(LxError::EXDEV);
    }
    if meta.type_ == FileType::Dir {
        return Err(LxError::EISDIR);
    }
    if len == 0 {
        return Ok(Some(0));
    }
    dst.may_change()?;
    cache_flush(&dst.inode, dst_off as usize, len as usize);
    let old = size_of(&dst.inode);
    let n = dst
        .fs
        .remap(src.ino, src_off, dst.ino, dst_off, len, true)?;
    if let Some(n) = n {
        reload(&dst.inode, dst_off, n, old);
    }
    Ok(n)
}

/// `copy_file_range(2)` as a reflink, when both files are on one kernel
/// btrfs mount and the offsets are sector aligned (what Linux's btrfs
/// does first): at most `len` bytes, whole sectors or up to the end of
/// `src`. `None` when a reflink does not apply, and then the caller copies
/// the bytes.
pub fn btrfs_copy_reflink(
    src: &File,
    src_off: u64,
    dst: &File,
    dst_off: u64,
    len: u64,
) -> Option<LxResult<u64>> {
    let s = Side::of(src)?;
    let d = Side::of(dst)?;
    if !Arc::ptr_eq(&s.fs, &d.fs) || len == 0 || dst.flags().is_append() {
        return None;
    }
    if d.may_change().is_err() || super::path_is_read_only(dst.path()) {
        return None;
    }
    let bs = s.fs.sector_size();
    let size = s.inode.metadata().ok()?.size as u64;
    if src_off >= size || !src_off.is_multiple_of(bs) || !dst_off.is_multiple_of(bs) {
        return None;
    }
    let mut n = len.min(size - src_off);
    if src_off + n != size {
        n -= n % bs;
    }
    if n == 0 || (s.ino == d.ino && src_off < dst_off + n && dst_off < src_off + n) {
        return None;
    }
    super::file::setid::remove_privs(&d.inode);
    cache_flush(&s.inode, src_off as usize, n as usize);
    cache_flush(&d.inode, dst_off as usize, n as usize);
    let old = size_of(&d.inode);
    let done =
        d.fs.remap(s.ino, src_off, d.ino, dst_off, n, false)
            .ok()??;
    reload(&d.inode, dst_off, done, old);
    Some(Ok(done))
}

/// `btrfs_ioctl_defrag`: a directory (its tree) has nothing to do; a
/// file needs write permission, or `CAP_SYS_ADMIN`. Compression is not
/// done (the extents are rewritten plain).
fn defrag(
    ctx: &dyn FsIoctlContext,
    file: &File,
    side: &Side,
    cmd: u32,
    arg: usize,
) -> LxResult<usize> {
    if super::path_is_read_only(file.path()) {
        return Err(LxError::EROFS);
    }
    let meta = side.inode.metadata()?;
    match meta.type_ {
        FileType::Dir => {
            return if ctx.capable(CAP_SYS_ADMIN) {
                Ok(0)
            } else {
                Err(LxError::EPERM)
            }
        }
        FileType::File => {}
        _ => return Err(LxError::EINVAL),
    }
    let euid = ctx.euid();
    let may_write = file.flags().writable()
        || ctx.capable(CAP_SYS_ADMIN)
        || (meta.uid as u32 == euid && meta.mode & 0o200 != 0)
        || meta.mode & 0o002 != 0;
    if !may_write {
        return Err(LxError::EPERM);
    }
    let (start, len, thresh, compress) = if cmd == BTRFS_IOC_DEFRAG_RANGE {
        let b = UserInPtr::<u8>::from(arg).read_array(48)?;
        let flags = get64(&b, 16);
        if flags & !DEFRAG_FLAGS != 0 {
            return Err(LxError::EOPNOTSUPP);
        }
        (
            get64(&b, 0),
            get64(&b, 8),
            get32(&b, 24) as u64,
            defrag_compress(flags, &b)?,
        )
    } else {
        (0, u64::MAX, 0, None)
    };
    // Linux's default threshold when none is given (`SZ_32M`).
    let thresh = if thresh == 0 { 32 << 20 } else { thresh };
    cache_flush(&side.inode, start as usize, len_or_all(len));
    side.fs.defrag(side.ino, start, len, thresh, compress)?;
    Ok(0)
}

/// The algorithm and level (0: its default) a defrag compresses with, from
/// its flags and `compress_type` (or, with `_COMPRESS_LEVEL`, the
/// `{ type: u8, level: s8 }` in its place): zlib when it names none
/// (`btrfs_ioctl_defrag`). `_NOCOMPRESS` is "none": every extent written
/// again uncompressed (btrfs/355).
fn defrag_compress(flags: u64, b: &[u8]) -> LxResult<Option<(u8, u8)>> {
    if flags & DEFRAG_NOCOMPRESS != 0 {
        if flags & DEFRAG_COMPRESS != 0 {
            return Err(LxError::EINVAL);
        }
        return Ok(Some((0, 0)));
    }
    if flags & DEFRAG_COMPRESS == 0 {
        return Ok(None);
    }
    let (kind, level) = if flags & DEFRAG_COMPRESS_LEVEL != 0 {
        (b[28] as u32, (b[29] as i8).max(0) as u8)
    } else {
        (get32(b, 28), 0)
    };
    if kind >= NR_COMPRESS_TYPES {
        return Err(LxError::EINVAL);
    }
    Ok(Some((if kind == 0 { 1 } else { kind as u8 }, level)))
}

/// `fallocate(FALLOC_FL_COLLAPSE_RANGE)` (`collapse`) or `(INSERT_RANGE)`
/// of `[offset, offset + len)`: `None` when `file` is not on the kernel's
/// btrfs mount. The cache's pages after `offset` are read again: they moved.
pub fn btrfs_shift(file: &File, collapse: bool, offset: u64, len: u64) -> Option<LxResult<()>> {
    let side = Side::of(file)?;
    Some((|| {
        side.may_change()?;
        cache_flush(&side.inode, 0, usize::MAX);
        side.fs.shift(side.ino, collapse, offset, len)?;
        let size = side.inode.metadata()?.size;
        cache_truncate(&side.inode, size);
        cache_reload(&side.inode, offset as usize, usize::MAX);
        Ok(())
    })())
}

/// `fallocate(FALLOC_FL_ZERO_RANGE)` of `[offset, offset + len)`:
/// preallocated room rather than zeros written. `None` when `file` is not
/// on the kernel's btrfs mount.
pub fn btrfs_zero(file: &File, offset: u64, len: u64) -> Option<LxResult<()>> {
    let side = Side::of(file)?;
    Some((|| {
        cache_flush(&side.inode, offset as usize, len as usize);
        let old = size_of(&side.inode);
        side.fs.zero(side.ino, offset, len)?;
        cache_grew(&side.inode, old);
        cache_reload(&side.inode, offset as usize, len as usize);
        Ok(())
    })())
}

fn len_or_all(len: u64) -> usize {
    if len == 0 {
        usize::MAX
    } else {
        len as usize
    }
}

/// The length of `inode` before a remap; past every size when unknown, so
/// nothing reads as grown.
fn size_of(inode: &Arc<dyn INode>) -> usize {
    inode.metadata().map_or(usize::MAX, |m| m.size)
}

/// Read the destination's cached pages of `[off, off + n)` again (to the
/// end of the sector, which the clone also replaced), and zero the cache
/// past `old`, its length before, if the clone made it longer.
fn reload(inode: &Arc<dyn INode>, off: u64, n: u64, old: usize) {
    cache_grew(inode, old);
    cache_reload(
        inode,
        off as usize,
        (n as usize).div_ceil(PAGE_SIZE) * PAGE_SIZE,
    );
}

/// `copy_file_range(2)` as a reflink on whichever filesystem holds both
/// files (EclipseFS, a served one, the kernel's btrfs); `None` to copy.
pub fn copy_reflink(
    src: &File,
    src_off: u64,
    dst: &File,
    dst_off: u64,
    len: u64,
) -> Option<LxResult<u64>> {
    super::eclipsefs_copy_reflink(src, src_off, dst, dst_off, len)
        .or_else(|| btrfs_copy_reflink(src, src_off, dst, dst_off, len))
}
