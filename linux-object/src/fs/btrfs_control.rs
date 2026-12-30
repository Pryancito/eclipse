//! `/dev/btrfs-control`: where btrfs-progs register the devices of a
//! multi-device volume. Every volume the kernel mounts here is one device,
//! so registering, forgetting and "are all devices there" all succeed with
//! nothing to do; `mkfs.btrfs` and `btrfs device scan` only warn without the
//! node (and xfstests' golden output has no room for that warning).

use alloc::sync::Arc;

use rcore_fs::vfs::{FileType, FsError, INode, Metadata, PollStatus, Result, Timespec};
use rcore_fs_devfs::{DevFS, DevINode};

/// `MISC_MAJOR` and `BTRFS_MINOR`.
const MISC_MAJOR: usize = 10;
const BTRFS_MINOR: usize = 234;

/// `BTRFS_IOC_SCAN_DEV`, `BTRFS_IOC_FORGET_DEV`, `BTRFS_IOC_DEVICES_READY`
/// (all with a 4096-byte `btrfs_ioctl_vol_args`).
const BTRFS_IOC_SCAN_DEV: u32 = 0x5000_9404;
const BTRFS_IOC_FORGET_DEV: u32 = 0x5000_9405;
const BTRFS_IOC_DEVICES_READY: u32 = 0x9000_9427;
const BTRFS_IOC_GET_SUPPORTED_FEATURES: u32 = 0x8048_9439;

/// `/dev/btrfs-control`.
pub struct BtrfsControl {
    inode_id: usize,
}

impl BtrfsControl {
    pub fn new() -> Self {
        Self {
            inode_id: DevFS::new_inode_id(),
        }
    }
}

impl Default for BtrfsControl {
    fn default() -> Self {
        Self::new()
    }
}

/// Add `/dev/btrfs-control` to devfs `root`.
pub fn init_node(root: &DevINode) {
    match root.add("btrfs-control", Arc::new(BtrfsControl::new())) {
        Ok(()) | Err(FsError::EntryExist) => {}
        Err(e) => warn!("[btrfs] /dev/btrfs-control: {:?}", e),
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
        Ok(Metadata {
            dev: 1,
            inode: self.inode_id,
            size: 0,
            blk_size: 0,
            blocks: 0,
            atime: Timespec { sec: 0, nsec: 0 },
            mtime: Timespec { sec: 0, nsec: 0 },
            ctime: Timespec { sec: 0, nsec: 0 },
            type_: FileType::CharDevice,
            mode: 0o600,
            nlinks: 1,
            uid: 0,
            gid: 0,
            rdev: rcore_fs::vfs::make_rdev(MISC_MAJOR, BTRFS_MINOR),
        })
    }
    fn io_control(&self, cmd: u32, data: usize) -> Result<usize> {
        match cmd {
            BTRFS_IOC_SCAN_DEV | BTRFS_IOC_FORGET_DEV | BTRFS_IOC_DEVICES_READY => Ok(0),
            // Three `btrfs_ioctl_feature_flags`: supported, settable,
            // clearable. Nothing is changed through this driver.
            BTRFS_IOC_GET_SUPPORTED_FEATURES => {
                kernel_hal::user::UserOutPtr::<u8>::from(data)
                    .write_array(&[0u8; 72])
                    .map_err(|_| FsError::BadAddress)?;
                Ok(0)
            }
            _ => Err(FsError::NotSupported),
        }
    }
    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }
}
