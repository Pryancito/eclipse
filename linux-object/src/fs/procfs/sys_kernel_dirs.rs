//! `/proc/sys/kernel/random` and `/proc/sys/kernel/seccomp`, the two
//! directories under `/proc/sys/kernel`. Split out of `procfs.rs` for the
//! size ratchet.

use super::*;

/// `/proc/sys/kernel/random` — `boot_id` (stable for this boot; D-Bus and
/// systemd-alikes use it to tell boots apart) and `uuid` (fresh per read).
pub(super) struct ProcSysKernelRandomDirINode;

impl INode for ProcSysKernelRandomDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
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
        Ok(dir_metadata(59, 0))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::procfs::proc_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(PROC_SYS_KERNEL_RANDOM_DIR.clone()),
            ".." => Ok(PROC_SYS_KERNEL_DIR.clone()),
            "boot_id" => Ok(PROC_SYS_BOOT_ID.clone()),
            "uuid" => Ok(PROC_SYS_UUID.clone()),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            2 => Ok("boot_id".into()),
            3 => Ok("uuid".into()),
            _ => Err(FsError::EntryNotFound),
        }
    }
}

/// `/proc/sys/kernel/seccomp` — `actions_avail`, what a filter may answer.
/// No `actions_logged`: nothing chooses here what is written down.
pub(super) struct ProcSysKernelSeccompDirINode;

impl INode for ProcSysKernelSeccompDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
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
        Ok(dir_metadata(114, 0))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::procfs::proc_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(PROC_SYS_KERNEL_SECCOMP_DIR.clone()),
            ".." => Ok(PROC_SYS_KERNEL_DIR.clone()),
            "actions_avail" => Ok(PROC_SYS_SECCOMP_ACTIONS.clone()),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            2 => Ok("actions_avail".into()),
            _ => Err(FsError::EntryNotFound),
        }
    }
}
