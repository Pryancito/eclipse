//! The write-back error of a file (`mapping->wb_err`): a write that could
//! not reach the disk is reported by `fsync(2)` once to every open file
//! description of it that has not yet seen it (`errseq_check_and_advance`
//! against the `f_wb_err` sampled at open). generic/442 on a disk node.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use lock::Mutex;
use rcore_fs::vfs::INode;

use crate::error::{LxError, LxResult};

/// How many errors a file has had, and whether anyone was told of the last.
#[derive(Clone, Copy, Default)]
struct Seq {
    count: u32,
    seen: bool,
}

/// By the file's `(st_dev, st_ino)`.
static ERRS: Mutex<BTreeMap<(u64, u64), Seq>> = Mutex::new(BTreeMap::new());
/// How many files have had one: none, the common case, asks nothing more.
static ANY: AtomicUsize = AtomicUsize::new(0);

fn key(inode: &Arc<dyn INode>) -> Option<(u64, u64)> {
    let m = inode.metadata().ok()?;
    Some((m.dev as u64, m.inode as u64))
}

/// `errseq_sample`: where a new open file description of `inode` starts.
/// An error nobody has been told of yet is still news to it.
pub(super) fn sample(inode: &Arc<dyn INode>) -> u32 {
    if ANY.load(Ordering::Acquire) == 0 {
        return 0;
    }
    let Some(k) = key(inode) else {
        return 0;
    };
    match ERRS.lock().get(&k) {
        Some(s) if s.seen => s.count,
        Some(s) => s.count.wrapping_sub(1),
        None => 0,
    }
}

/// `mapping_set_error`: a write of `inode` did not reach its disk.
pub(super) fn set(inode: &Arc<dyn INode>) {
    let Some(k) = key(inode) else {
        return;
    };
    let mut errs = ERRS.lock();
    let s = errs.entry(k).or_insert_with(|| {
        ANY.fetch_add(1, Ordering::AcqRel);
        Seq::default()
    });
    s.count = s.count.wrapping_add(1);
    s.seen = false;
}

/// `file_check_and_advance_wb_err`: `EIO` if `inode` had an error since
/// `seen`, which then moves up to it.
pub(super) fn check_and_advance(inode: &Arc<dyn INode>, seen: &AtomicU32) -> LxResult<()> {
    if ANY.load(Ordering::Acquire) == 0 {
        return Ok(());
    }
    let Some(k) = key(inode) else {
        return Ok(());
    };
    let mut errs = ERRS.lock();
    let Some(s) = errs.get_mut(&k) else {
        return Ok(());
    };
    if seen.swap(s.count, Ordering::AcqRel) == s.count {
        return Ok(());
    }
    s.seen = true;
    Err(LxError::EIO)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcore_fs::vfs::{FileSystem, FileType};
    use rcore_fs_ramfs::RamFS;

    /// fsync-err's order: four descriptors, a write each that fails, then
    /// an `fsync` each, which all fail once and then pass; a later open
    /// starts clean.
    #[test]
    fn each_open_file_is_told_of_a_write_back_error_once() {
        let inode: Arc<dyn INode> = RamFS::new()
            .root_inode()
            .create("disk", FileType::File, 0o644)
            .unwrap();
        let fds: [AtomicU32; 4] = core::array::from_fn(|_| AtomicU32::new(sample(&inode)));
        for fd in &fds {
            assert_eq!(check_and_advance(&inode, fd), Ok(()));
        }
        for _ in &fds {
            set(&inode);
        }
        for fd in &fds {
            assert_eq!(check_and_advance(&inode, fd), Err(LxError::EIO));
        }
        for fd in &fds {
            assert_eq!(check_and_advance(&inode, fd), Ok(()));
        }
        let reopened = AtomicU32::new(sample(&inode));
        assert_eq!(check_and_advance(&inode, &reopened), Ok(()));
        // One opened after an error nobody saw is told of it.
        set(&inode);
        let late = AtomicU32::new(sample(&inode));
        assert_eq!(check_and_advance(&inode, &late), Err(LxError::EIO));
    }
}
