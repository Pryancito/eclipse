//! [`FsIoctlCtx`]: the calling process, as a filesystem ioctl sees it.

use super::*;

/// What an EclipseFS ioctl needs from the calling process: its descriptors,
/// its view of the tree and its credentials.
pub(super) struct FsIoctlCtx<'a> {
    pub(super) proc: &'a LinuxProcess,
}

impl linux_object::fs::FsIoctlContext for FsIoctlCtx<'_> {
    fn file(&self, fd: i32) -> LxResult<Arc<File>> {
        self.proc.get_file(FileDesc::from(fd))
    }

    fn lookup(&self, path: &str) -> LxResult<Arc<dyn INode>> {
        self.proc.lookup_inode(path)
    }

    fn capable(&self, cap: u32) -> bool {
        self.proc.capable(cap)
    }

    fn euid(&self) -> u32 {
        self.proc.euid()
    }
}
