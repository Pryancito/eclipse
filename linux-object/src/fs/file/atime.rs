//! Which access-time rule a `read(2)` through an open file goes by.
//!
//! Linux decides it in `touch_atime()`, called from `file_accessed()` after
//! a read: nothing when the descriptor has `O_NOATIME` (`file_accessed`:
//! `if (!(file->f_flags & O_NOATIME))`), nothing on a `noatime` or read-only
//! mount (`atime_needs_update()`), and relatime or strictatime from the
//! mount's flags. The inode cannot know any of it, so the reader asks and
//! passes the answer down with the read (`INode::read_at_atime`).

use alloc::sync::Arc;
use rcore_fs::vfs::{AtimeMode, INode};

use super::OpenFlags;

/// The rule for a read of `inode`, at `path`, through a descriptor with
/// `flags`.
///
/// The mount table is only asked for a filesystem that moves access times
/// at all (a ramfs), so a read of a device or a disk costs one virtual call
/// more and no lock.
pub(super) fn read_atime(inode: &Arc<dyn INode>, path: &str, flags: OpenFlags) -> AtimeMode {
    if flags.contains(OpenFlags::NOATIME) {
        return AtimeMode::Never;
    }
    if !inode.fs().updates_atime() {
        return AtimeMode::Relatime;
    }
    crate::fs::atime_mode_at(path)
}
