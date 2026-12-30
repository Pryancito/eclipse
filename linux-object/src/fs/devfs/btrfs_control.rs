//! `/dev/btrfs-control` (misc `10:234`): where `mkfs.btrfs`, `btrfs device
//! scan` and `mount` register the devices of a multi-device btrfs.
//!
//! The in-kernel btrfs opens one device per filesystem and needs nothing
//! registered, so the scan, forget and "devices ready" ioctls succeed with
//! nothing to do. Without the node `mkfs.btrfs` printed "failed to open
//! /dev/btrfs-control" on every run, and xfstests that compare its output
//! (generic/635, 732) failed on that line.

use alloc::sync::Arc;
use core::any::Any;
use rcore_fs::vfs::{FileType, FsError, INode, Metadata, PollStatus, Result, Timespec};
use rcore_fs_devfs::DevFS;

/// `MISC_MAJOR` and `BTRFS_MINOR` (`include/linux/miscdevice.h`).
const MISC_MAJOR: usize = 10;
const BTRFS_MINOR: usize = 234;

/// `_IOW(0x94, 4, struct btrfs_ioctl_vol_args)`.
const BTRFS_IOC_SCAN_DEV: u32 = 0x5000_9404;
/// `_IOW(0x94, 5, struct btrfs_ioctl_vol_args)`.
const BTRFS_IOC_FORGET_DEV: u32 = 0x5000_9405;
/// `_IOR(0x94, 39, struct btrfs_ioctl_vol_args)`: 0 when every device of
/// the filesystem is there, which with one device per filesystem it is.
const BTRFS_IOC_DEVICES_READY: u32 = 0x9000_9427;

pub struct BtrfsControl {
    inode_id: usize,
}

impl BtrfsControl {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inode_id: DevFS::new_inode_id(),
        })
    }
}

impl INode for BtrfsControl {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::InvalidParam)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::InvalidParam)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: false,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        let zero = Timespec { sec: 0, nsec: 0 };
        Ok(Metadata {
            dev: 1,
            inode: self.inode_id,
            size: 0,
            blk_size: 0,
            blocks: 0,
            atime: zero,
            mtime: zero,
            ctime: zero,
            type_: FileType::CharDevice,
            mode: 0o600,
            nlinks: 1,
            uid: 0,
            gid: 0,
            rdev: rcore_fs::vfs::make_rdev(MISC_MAJOR, BTRFS_MINOR),
        })
    }
    fn io_control(&self, cmd: u32, _data: usize) -> Result<usize> {
        match cmd {
            BTRFS_IOC_SCAN_DEV | BTRFS_IOC_FORGET_DEV | BTRFS_IOC_DEVICES_READY => Ok(0),
            _ => Err(FsError::NotSupported),
        }
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_succeed_and_other_ioctls_are_not_its() {
        let c = BtrfsControl::new();
        assert_eq!(c.io_control(BTRFS_IOC_SCAN_DEV, 0), Ok(0));
        assert_eq!(c.io_control(BTRFS_IOC_DEVICES_READY, 0), Ok(0));
        assert_eq!(c.io_control(0x5401, 0), Err(FsError::NotSupported));
        assert_eq!(
            c.metadata().unwrap().rdev,
            rcore_fs::vfs::make_rdev(10, 234)
        );
    }
}
