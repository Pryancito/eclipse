//! `swapon(2)` and `swapoff(2)`. Linux answers them in an order a program
//! can see: no `CAP_SYS_ADMIN` is `EPERM`, then a flag it does not know
//! `EINVAL`, then the path is opened for writing (`ENOENT`, `EISDIR`, `EROFS`
//! and the rest). What makes something an area, and what being one
//! forbids, is `linux_object::fs::swap`: a file or disk with a `SWAPSPACE2`
//! header that fits it, a file with no hole on a filesystem that keeps its
//! extents (btrfs `NOCOW`, ext4). A file of any other filesystem is
//! `EINVAL`, as a tmpfs one is on Linux, and so is `swapoff` of a file
//! that is not an active area.

use super::*;
use alloc::string::String;
use linux_object::fs::swap;
use rcore_fs::vfs::{FileType, INode};

impl Syscall<'_> {
    /// `swapon`: the file or disk at `path` becomes a swap area.
    pub fn sys_swapon(&self, path: UserInPtr<u8>, flags: usize) -> SysResult {
        self.may_swap()?;
        if flags & !swap::SWAP_FLAGS_VALID != 0 {
            return Err(LxError::EINVAL);
        }
        let (inode, at) = self.swap_file(path)?;
        swap::activate(inode, at, flags)?;
        Ok(0)
    }

    /// `swapoff`: the area at `path` is let go.
    pub fn sys_swapoff(&self, path: UserInPtr<u8>) -> SysResult {
        self.may_swap()?;
        let (inode, _) = self.swap_file(path)?;
        swap::deactivate(&*inode)?;
        Ok(0)
    }

    fn may_swap(&self) -> LxResult<()> {
        if self.linux_process().capable(CAP_SYS_ADMIN) {
            Ok(())
        } else {
            Err(LxError::EPERM)
        }
    }

    /// `file_open_name(.., O_RDWR | O_LARGEFILE)`: the inode at `path` and
    /// the path from the root it was reached by, what `/proc/swaps` shows. A
    /// directory does not open for writing (`EISDIR`).
    fn swap_file(&self, path: UserInPtr<u8>) -> LxResult<(Arc<dyn INode>, String)> {
        let path = path.as_c_path()?;
        let (inode, walked) =
            self.linux_process()
                .lookup_inode_walked(FileDesc::CWD, &path, true)?;
        if inode.metadata()?.type_ == FileType::Dir {
            return Err(LxError::EISDIR);
        }
        Ok((inode, walked.path()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::on_a_thread::on_a_thread;
    use alloc::boxed::Box;
    use linux_object::process::LinuxProcess;
    use rcore_fs::vfs::FileType;
    use rcore_fs_ramfs::RamFS;
    use zircon_object::task::ROOT_JOB;

    fn c(s: &str) -> alloc::vec::Vec<u8> {
        let mut v = alloc::vec::Vec::from(s.as_bytes());
        v.push(0);
        v
    }

    #[test]
    fn swapon_is_einval_for_a_tmpfs_file_eperm_for_a_user_and_enoent_for_nothing() {
        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            49_913,
            "swapon",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        proc.linux()
            .root_inode()
            .create("swapfile", FileType::File, 0o600)
            .unwrap();
        on_a_thread(&proc, move |sys| {
            Box::pin(async move {
                let file = c("/swapfile");
                let none = c("/nada");
                let at = |p: &alloc::vec::Vec<u8>| UserInPtr::<u8>::from(p.as_ptr() as usize);
                assert_eq!(sys.sys_swapon(at(&file), 0), Err(LxError::EINVAL));
                assert_eq!(sys.sys_swapoff(at(&file)), Err(LxError::EINVAL));
                assert_eq!(sys.sys_swapon(at(&none), 0), Err(LxError::ENOENT));
                assert_eq!(sys.sys_swapoff(at(&none)), Err(LxError::ENOENT));
                // A flag Linux does not have, before the path.
                assert_eq!(sys.sys_swapon(at(&none), 0x80000), Err(LxError::EINVAL));
                // The path is opened for writing: a directory is `EISDIR`.
                let root = c("/");
                assert_eq!(sys.sys_swapon(at(&root), 0), Err(LxError::EISDIR));
                assert_eq!(sys.sys_swapoff(at(&root)), Err(LxError::EISDIR));
                let lp = sys.linux_process();
                lp.set_resuid(1000, 1000, 1000).unwrap();
                assert_eq!(sys.sys_swapon(at(&file), 0), Err(LxError::EPERM));
                assert_eq!(sys.sys_swapoff(at(&none)), Err(LxError::EPERM));
            })
        });
    }
}
