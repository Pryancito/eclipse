//! The ioctls of `/dev/mapper/control`: the caller's credentials and root
//! are here, the mapper in `linux_object::fs::dm`.

use super::*;
use linux_object::fs::dm::{self, DmControl, DmHost};
use linux_object::fs::vfs::INode;

/// What the mapper asks of the caller: the disks its table names, in its
/// root, and a `sync` before a suspend that freezes.
struct Host<'a>(&'a Syscall<'a>);

impl DmHost for Host<'_> {
    fn lookup(&self, path: &str) -> LxResult<Arc<dyn INode>> {
        self.0.linux_process().lookup_inode(path)
    }
    fn sync(&self) {
        let _ = self.0.sync_all_filesystems();
    }
}

impl Syscall<'_> {
    /// `Some` when `file_like` is `/dev/mapper/control`.
    pub(super) fn sys_dm_ioctl(
        &self,
        file_like: &Arc<dyn FileLike>,
        request: usize,
        arg: usize,
    ) -> Option<SysResult> {
        let file = file_like.downcast_ref::<File>()?;
        file.inode().downcast_ref::<DmControl>()?;
        let admin = self
            .linux_process()
            .capable(linux_object::process::CAP_SYS_ADMIN);
        Some(dm::control_ioctl(request as u32, arg, admin, &Host(self)))
    }
}
