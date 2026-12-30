//! The `seq_file` of `/proc`: a file made again on every read.

use alloc::{string::String, sync::Arc, vec::Vec};
use core::any::Any;

use rcore_fs::vfs::{FileSystem, FsError, INode, Metadata, PollStatus, Result};

use super::{file_metadata, seq_read_at};

/// Proc file that regenerates text on each read (no snapshot in `find()`),
/// a `seq_file` on Linux: an open one reads one copy ([`INode::seq_text`]).
pub(super) struct ProcSeqINode {
    pub(super) inode: usize,
    pub(super) generate: fn() -> String,
}

impl INode for ProcSeqINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        seq_read_at(self.generate, offset, buf)
    }

    fn seq_text(&self) -> Option<Result<Vec<u8>>> {
        Some(Ok((self.generate)().into_bytes()))
    }

    /// `proc_reg_write` with no `proc_write`: `EIO`, the "write error:
    /// Input/output error" of `echo 1 > /proc/uptime` as root.
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::DeviceError)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(file_metadata(self.inode, 0o444))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::procfs::proc_fs()
    }
}
