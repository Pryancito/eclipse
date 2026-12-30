//! The ioctls of `/dev/loopN` and `/dev/loop-control`, which name a backing
//! file by descriptor: the fd table is here, the device in
//! `linux_object::fs::loopdev`.

use super::*;
use linux_object::fs::devfs::BlockDev;
use linux_object::fs::loopdev::{self, BackingFile, FdLookup, LoopControl};

/// The caller's fd table, as `loopdev` asks it.
struct Fds<'a>(&'a linux_object::process::LinuxProcess);

impl FdLookup for Fds<'_> {
    fn backing(&self, fd: u32) -> LxResult<BackingFile> {
        let like = self.0.get_open_file_like(FileDesc::from(fd as i32))?;
        // A socket, a pipe, an epoll: not something to see as a disk.
        let file = like.downcast_ref::<File>().ok_or(LxError::EINVAL)?;
        Ok(BackingFile {
            inode: file.inode(),
            path: file.path().clone(),
            writable: file.flags().writable(),
        })
    }
}

impl Syscall<'_> {
    /// `Some` when `file_like` is a loop device or its control node, or
    /// `/dev/mapper/control`, and `request` one of theirs; `None` sends the
    /// ioctl down the ordinary path (the node's `BLK*` ioctls).
    pub(super) fn sys_loop_ioctl(
        &self,
        file_like: &Arc<dyn FileLike>,
        request: usize,
        arg: usize,
    ) -> Option<SysResult> {
        if let Some(ret) = self.sys_dm_ioctl(file_like, request, arg) {
            return Some(ret);
        }
        let file = file_like.downcast_ref::<File>()?;
        let inode = file.inode();
        if inode.downcast_ref::<LoopControl>().is_some() {
            return Some(loopdev::control_ioctl(request as u32, arg));
        }
        let node = inode.downcast_ref::<BlockDev>()?;
        // `BLKROSET`, `_IO(0x12, 93)`: any disk's read-only policy
        // (`blkdev_roset`), for `CAP_SYS_ADMIN` only.
        if request as u32 == 0x0000_125d {
            let proc = self.linux_process();
            if !proc.capable(linux_object::process::CAP_SYS_ADMIN) {
                return Some(Err(LxError::EACCES));
            }
            let ro = match UserInPtr::<i32>::from(arg).read() {
                Ok(v) => v,
                Err(_) => return Some(Err(LxError::EFAULT)),
            };
            node.set_policy_read_only(ro != 0);
            return Some(Ok(0));
        }
        let dev = node.loop_device()?;
        let proc = self.linux_process();
        loopdev::device_ioctl(
            &dev,
            file.flags().writable(),
            request as u32,
            arg,
            &Fds(proc),
        )
    }
}
