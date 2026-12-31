//! `fallocate(2)`'s mode word, and the modes that shift a file's bytes
//! (`FALLOC_FL_COLLAPSE_RANGE`, `FALLOC_FL_INSERT_RANGE`).

use linux_object::error::{LxError, LxResult};
use linux_object::fs::File;

/// How many zero bytes `fallocate` hands the file per write.
pub(super) const FALLOCATE_ZERO_CHUNK: usize = 64 * 1024;

/// `fallocate(2)` modes (`include/uapi/linux/falloc.h`).
pub(super) const FALLOC_FL_KEEP_SIZE: usize = 0x01;
pub(super) const FALLOC_FL_PUNCH_HOLE: usize = 0x02;
pub(super) const FALLOC_FL_COLLAPSE_RANGE: usize = 0x08;
pub(super) const FALLOC_FL_ZERO_RANGE: usize = 0x10;
pub(super) const FALLOC_FL_INSERT_RANGE: usize = 0x20;
pub(super) const FALLOC_FL_UNSHARE_RANGE: usize = 0x40;

/// `FALLOC_FL_SUPPORTED_MASK` (`fs/open.c`). `FALLOC_FL_NO_HIDE_STALE` (0x04)
/// is deliberately NOT in it: no upstream filesystem implements it, so Linux
/// turns it away like any bit it does not know.
pub(super) const FALLOC_FL_SUPPORTED_MASK: usize = FALLOC_FL_KEEP_SIZE
    | FALLOC_FL_PUNCH_HOLE
    | FALLOC_FL_COLLAPSE_RANGE
    | FALLOC_FL_ZERO_RANGE
    | FALLOC_FL_INSERT_RANGE
    | FALLOC_FL_UNSHARE_RANGE;

/// What a `fallocate(2)` `mode` word is asking for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FallocateOp {
    /// Make sure `[offset, offset + len)` is backed, growing the file to reach
    /// it unless `keep_size`.
    Allocate {
        /// `FALLOC_FL_KEEP_SIZE`: the file's length must not change.
        keep_size: bool,
    },
    /// The range must read back as zeros afterwards. `FALLOC_FL_PUNCH_HOLE`
    /// (which Linux requires to carry `KEEP_SIZE`) and `FALLOC_FL_ZERO_RANGE`
    /// both land here; only the second may grow the file.
    ZeroRange {
        /// `FALLOC_FL_KEEP_SIZE`: the file's length must not change.
        keep_size: bool,
    },
    /// `FALLOC_FL_COLLAPSE_RANGE` (`collapse`) or `FALLOC_FL_INSERT_RANGE`:
    /// the bytes after the range come down over it, or move up past a hole.
    Shift {
        /// Collapse rather than insert.
        collapse: bool,
    },
}

/// Read a `fallocate(2)` `mode` word, as `vfs_fallocate` does.
///
/// The three refusals that carry `EOPNOTSUPP` rather than `EINVAL` are not a
/// slip of the pen upstream: they say "this kernel could define that
/// combination and does not", which is what a caller probing for a feature
/// needs to hear, while `EINVAL` says "that combination will never mean
/// anything".
pub(crate) fn fallocate_op(mode: usize) -> Result<FallocateOp, LxError> {
    if mode & !FALLOC_FL_SUPPORTED_MASK != 0 {
        return Err(LxError::EOPNOTSUPP);
    }
    let keep_size = mode & FALLOC_FL_KEEP_SIZE != 0;
    if mode & FALLOC_FL_PUNCH_HOLE != 0 {
        // Punching and zeroing the same range are two different orders, and a
        // punch that is allowed to change the size is not a punch.
        if mode & FALLOC_FL_ZERO_RANGE != 0 || !keep_size {
            return Err(LxError::EOPNOTSUPP);
        }
    }
    // Collapse and insert must each be the only flag in the word; unshare
    // admits `KEEP_SIZE` beside it and nothing else.
    if mode & FALLOC_FL_COLLAPSE_RANGE != 0 && mode & !FALLOC_FL_COLLAPSE_RANGE != 0 {
        return Err(LxError::EINVAL);
    }
    if mode & FALLOC_FL_INSERT_RANGE != 0 && mode & !FALLOC_FL_INSERT_RANGE != 0 {
        return Err(LxError::EINVAL);
    }
    if mode & FALLOC_FL_UNSHARE_RANGE != 0
        && mode & !(FALLOC_FL_UNSHARE_RANGE | FALLOC_FL_KEEP_SIZE) != 0
    {
        return Err(LxError::EINVAL);
    }
    // Whether the filesystem can shift the bytes after `offset` is its own
    // answer (`EOPNOTSUPP` from most): see [`shift`].
    if mode & (FALLOC_FL_COLLAPSE_RANGE | FALLOC_FL_INSERT_RANGE) != 0 {
        let collapse = mode & FALLOC_FL_COLLAPSE_RANGE != 0;
        return Ok(FallocateOp::Shift { collapse });
    }
    if mode & (FALLOC_FL_PUNCH_HOLE | FALLOC_FL_ZERO_RANGE) != 0 {
        return Ok(FallocateOp::ZeroRange { keep_size });
    }
    // `UNSHARE_RANGE` asks for the range to stop being shared with a snapshot.
    // Nothing here shares extents, so plain allocation is the whole of it.
    Ok(FallocateOp::Allocate { keep_size })
}

/// Collapse or insert `[offset, offset + len)` of `file`, after the checks
/// `sys_fallocate` shares with the other modes: what `xfs_falloc_*` and
/// `ext4_collapse_range`/`ext4_insert_range` check next, then the
/// filesystem. Only the kernel's btrfs mount can do it; anything else is
/// `EOPNOTSUPP`, as from a Linux filesystem without it.
pub(super) fn shift(
    file: &File,
    collapse: bool,
    offset: usize,
    len: usize,
    size: usize,
) -> LxResult<usize> {
    // `vfs_fallocate`: past the largest file there can be is `EFBIG`.
    let end = offset
        .checked_add(len)
        .filter(|e| *e <= i64::MAX as usize)
        .ok_or(LxError::EFBIG)?;
    if !collapse && size.checked_add(len).is_none_or(|s| s > i64::MAX as usize) {
        return Err(LxError::EFBIG);
    }
    linux_object::fs::btrfs_shift(file, collapse, offset as u64, (end - offset) as u64)
        .unwrap_or(Err(LxError::EOPNOTSUPP))?;
    Ok(0)
}

/// A zeroing the filesystem does itself, as preallocated room (the
/// kernel's btrfs mount): `None` to write zeros.
pub(super) fn zero_on_fs(file: &File, offset: usize, len: usize) -> Option<LxResult<usize>> {
    let res = linux_object::fs::btrfs_zero(file, offset as u64, len as u64)
        .or_else(|| linux_object::fs::ext4_zero_range(file, offset as u64, len as u64))?;
    Some(res.map(|()| 0))
}
