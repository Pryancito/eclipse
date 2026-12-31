//! `/sys/fs`: `btrfs` ([`super::SysFsDirINode`]) and `fuse/connections`, the `fusectl` tree
//! ([`crate::fs::fuse::ctl`]), served here because the kernel's `/sys`
//! is reached without walking mounts.

use super::*;

/// `/sys/fs` and `/sys/fs/fuse`.
pub(super) enum SysFsDir {
    Fs,
    Fuse,
}

impl INode for SysFsDir {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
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
        Ok(dir_metadata(match self {
            SysFsDir::Fs => ino::FS,
            SysFsDir::Fuse => ino::FS_FUSE,
        }))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match (self, name) {
            (SysFsDir::Fs, "." | "") => Ok(Arc::new(SysFsDir::Fs)),
            (SysFsDir::Fs, "..") => Ok(SYS_ROOT.clone()),
            (SysFsDir::Fs, "btrfs") => Ok(Arc::new(super::SysFsDirINode::Btrfs)),
            (SysFsDir::Fs, "ext4") => Ok(Arc::new(super::SysFsDirINode::Ext4)),
            (SysFsDir::Fs, "fuse") | (SysFsDir::Fuse, "." | "") => Ok(Arc::new(SysFsDir::Fuse)),
            (SysFsDir::Fuse, "..") => Ok(Arc::new(SysFsDir::Fs)),
            (SysFsDir::Fuse, "connections") => Ok(crate::fs::fuse::ctl::root()),
            _ => Err(FsError::EntryNotFound),
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        match self {
            SysFsDir::Fs => nth_entry(id, &["btrfs", "ext4", "fuse"]),
            SysFsDir::Fuse => nth_entry(id, &["connections"]),
        }
    }
}
