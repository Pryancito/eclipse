//! `/dev/btrfs-control`, the misc device (10:234) `btrfs-progs` opens to
//! register the devices of a multi-device filesystem (`btrfs device scan`,
//! which `mkfs.btrfs` runs too). Without it every `mkfs.btrfs` printed
//! "failed to open /dev/btrfs-control" on stderr, which is in the output
//! of the xfstests that make a filesystem without redirecting it
//! (generic/741).
//!
//! The kernel's btrfs here reads every device it is given at mount time, so
//! there is nothing to register: the scan and forget ioctls are accepted
//! and change nothing, and `DEVICES_READY` answers that the filesystem has
//! all its devices.

use alloc::sync::Arc;

use rcore_fs::vfs::{FileType, FsError, INode, Metadata, PollStatus, Result, Timespec};
use rcore_fs_devfs::{DevFS, DevINode};

/// `BTRFS_MINOR`.
pub const BTRFS_CTRL_MINOR: usize = 234;
/// `BTRFS_IOCTL_MAGIC`.
const BTRFS_IOCTL_MAGIC: u32 = 0x94;
/// `BTRFS_IOC_SCAN_DEV`, `BTRFS_IOC_FORGET_DEV`, `BTRFS_IOC_DEVICES_READY`.
const SCAN_DEV: u32 = 4;
const FORGET_DEV: u32 = 5;
const DEVICES_READY: u32 = 39;

/// The node.
pub struct BtrfsControl {
    inode_id: usize,
}

impl BtrfsControl {
    fn new() -> Self {
        Self {
            inode_id: DevFS::new_inode_id(),
        }
    }
}

/// `/dev/btrfs-control`, made with `/dev`.
pub fn init_node(root: &DevINode) {
    // A test binary's second `/dev` keeps the first one's.
    let _ = root.add("btrfs-control", Arc::new(BtrfsControl::new()));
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
            rdev: rcore_fs::vfs::make_rdev(10, BTRFS_CTRL_MINOR),
        })
    }
    fn io_control(&self, cmd: u32, _data: usize) -> Result<usize> {
        let (magic, nr) = ((cmd >> 8) & 0xff, cmd & 0xff);
        match (magic, nr) {
            (BTRFS_IOCTL_MAGIC, SCAN_DEV | FORGET_DEV | DEVICES_READY) => Ok(0),
            _ => Err(FsError::NotSupported),
        }
    }
    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `_IOW(0x94, nr, struct btrfs_ioctl_vol_args)`: 4096 bytes.
    fn iow(nr: u32) -> u32 {
        (1 << 30) | (4096 << 16) | (BTRFS_IOCTL_MAGIC << 8) | nr
    }

    #[test]
    fn scan_forget_and_ready_are_taken_and_nothing_else() {
        let c = BtrfsControl::new();
        assert_eq!(c.io_control(iow(SCAN_DEV), 0), Ok(0));
        assert_eq!(c.io_control(iow(FORGET_DEV), 0), Ok(0));
        assert_eq!(c.io_control(iow(DEVICES_READY) | (2 << 30), 0), Ok(0));
        assert_eq!(c.io_control(iow(57), 0), Err(FsError::NotSupported));
        assert_eq!(c.io_control(0x5401, 0), Err(FsError::NotSupported));
        let m = c.metadata().unwrap();
        assert_eq!(
            (m.type_, m.rdev),
            (FileType::CharDevice, rcore_fs::vfs::make_rdev(10, 234))
        );
    }
}
