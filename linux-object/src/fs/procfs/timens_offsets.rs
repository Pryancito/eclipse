//! `/proc/<pid>/timens_offsets`: the clock offsets of the time namespace
//! `pid`'s children are made in (`time_for_children`), which a container
//! runtime sets between `unshare(CLONE_NEWTIME)` and the first `fork`
//! ([`crate::process::time_ns`]).

use alloc::sync::Arc;
use core::any::Any;

use rcore_fs::vfs::{FileSystem, FileType, FsError, INode, Metadata, PollStatus, Result};

use super::{current_process, link_metadata, owner, pid_inode};
use crate::error::LxError;
use crate::process::time_ns::{parse_offsets, TimeNamespace};
use crate::process::{ProcessExt, CAP_SYS_TIME};

/// Its inode slot: free, after the time links of the namespace directory.
pub(super) const PID_TIMENS_OFFSETS_SLOT: usize = 39;

/// The file of process `pid`.
pub(super) struct TimensOffsetsFile {
    pid: u64,
}

impl TimensOffsetsFile {
    pub(super) fn new(pid: u64) -> Self {
        Self { pid }
    }

    /// `pid`'s namespace for its children, or `ESRCH` for one that is gone.
    fn ns(&self) -> Result<Arc<TimeNamespace>> {
        let proc = crate::process::find_task(self.pid as _).ok_or(FsError::NoSuchProcess)?;
        let lp = proc.try_linux().ok_or(FsError::NoSuchProcess)?;
        Ok(lp.nsproxy().time_for_children)
    }
}

fn fs_error(e: LxError) -> FsError {
    match e {
        LxError::EPERM => FsError::NotPermitted,
        LxError::EACCES => FsError::NoPermission,
        LxError::ERANGE => FsError::OutOfRange,
        LxError::ESRCH => FsError::NoSuchProcess,
        _ => FsError::InvalidParam,
    }
}

impl INode for TimensOffsetsFile {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let text = self.ns()?.offsets_text();
        let bytes = text.as_bytes();
        let start = offset.min(bytes.len());
        let n = (bytes.len() - start).min(buf.len());
        buf[..n].copy_from_slice(&bytes[start..start + n]);
        Ok(n)
    }

    /// Only from the start, and less than a page (`proc_timens_offsets_write`).
    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        if offset != 0 {
            return Err(FsError::InvalidParam);
        }
        let (requests, count) = parse_offsets(buf).map_err(fs_error)?;
        let ns = self.ns()?;
        // `file_ns_capable(file, ns->user_ns, CAP_SYS_TIME)`.
        let may_set = current_process()
            .and_then(|p| p.try_linux().map(|lp| lp.credentials()))
            .is_some_and(|creds| creds.ns_capable(ns.user_ns(), CAP_SYS_TIME));
        ns.set_offsets(&requests, kernel_hal::timer::timer_now(), may_set)
            .map_err(fs_error)?;
        Ok(count)
    }

    /// The `O_TRUNC` of an `fopen(.., "w")`, which is how most writers open
    /// it: nothing to cut, as on Linux.
    fn resize(&self, _len: usize) -> Result<()> {
        Ok(())
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: true,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        let metadata = Metadata {
            type_: FileType::File,
            mode: 0o644,
            ..link_metadata(pid_inode(self.pid, PID_TIMENS_OFFSETS_SLOT), 0)
        };
        Ok(owner::of_pid(self.pid, metadata))
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::procfs::proc_fs()
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn its_slot_is_free_and_inside_the_pids_range() {
        assert!(PID_TIMENS_OFFSETS_SLOT < super::super::PID_INODE_SLOTS);
        // The time links of the namespace directory end just before it.
        assert!(super::super::PID_NS_DIR_SLOT + 12 < PID_TIMENS_OFFSETS_SLOT);
        assert!(PID_TIMENS_OFFSETS_SLOT < super::super::io::PID_IO_SLOT);
    }
}
