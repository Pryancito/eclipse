//! `swapon(2)` and `swapoff(2)`. This kernel has no swap, and they were
//! `ENOSYS`. Linux answers them in an order a program can see: no
//! `CAP_SYS_ADMIN` is `EPERM`, then a flag it does not know `EINVAL`, then
//! the path is looked up (`ENOENT` and the rest); and a file it cannot swap
//! on -- every file here, as a tmpfs one on Linux, which has no
//! `swap_activate` -- is `EINVAL`, as is `swapoff` of a file that is not an
//! active swap area. stress-ng `swap` skips on that `EINVAL`, and counted
//! the `ENOSYS` as a failure.

use super::*;

/// `SWAP_FLAGS_VALID`: `SWAP_FLAG_PRIO_MASK | SWAP_FLAG_PREFER |
/// SWAP_FLAG_DISCARD | SWAP_FLAG_DISCARD_ONCE | SWAP_FLAG_DISCARD_PAGES`.
const SWAP_FLAGS_VALID: usize = 0x7fff | 0x8000 | 0x10000 | 0x20000 | 0x40000;

impl Syscall<'_> {
    /// `swapon`: nothing can be swapped on, so `EINVAL` once the caller and
    /// the path pass.
    pub fn sys_swapon(&self, path: UserInPtr<u8>, flags: usize) -> SysResult {
        self.may_swap()?;
        if flags & !SWAP_FLAGS_VALID != 0 {
            return Err(LxError::EINVAL);
        }
        self.swap_file(path)?;
        Err(LxError::EINVAL)
    }

    /// `swapoff`: no swap area is active, so none is the one named.
    pub fn sys_swapoff(&self, path: UserInPtr<u8>) -> SysResult {
        self.may_swap()?;
        self.swap_file(path)?;
        Err(LxError::EINVAL)
    }

    fn may_swap(&self) -> LxResult<()> {
        if self.linux_process().capable(CAP_SYS_ADMIN) {
            Ok(())
        } else {
            Err(LxError::EPERM)
        }
    }

    fn swap_file(&self, path: UserInPtr<u8>) -> LxResult<()> {
        let path = path.as_c_path()?;
        self.linux_process()
            .lookup_inode_at(FileDesc::CWD, &path, true)
            .map(|_| ())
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
    fn swapon_is_einval_for_a_file_eperm_for_a_user_and_enoent_for_nothing() {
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
                let lp = sys.linux_process();
                lp.set_resuid(1000, 1000, 1000).unwrap();
                assert_eq!(sys.sys_swapon(at(&file), 0), Err(LxError::EPERM));
                assert_eq!(sys.sys_swapoff(at(&none)), Err(LxError::EPERM));
            })
        });
    }
}
