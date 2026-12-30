//! The btrfs ioctls of a file on the kernel's btrfs mount (`btrfs_mount`):
//! quotas and the tree search btrfs-progs reads them with.
//!
//! What each ioctl does is `btrfs::ioctl`'s, on the argument's bytes; here
//! is what is the kernel's: the copy in from user memory and back out, the
//! caller's `CAP_SYS_ADMIN`, and the mount's write buffer, flushed first so
//! that a count or a search sees every write made before the call.

use alloc::sync::Arc;
use alloc::vec::Vec;

use btrfs::ioctl::{self as shared, Caller};
use kernel_hal::user::{UserInPtr, UserOutPtr};
use rcore_fs::vfs::{FileType, FsError, INode, Metadata, PollStatus, Result, Timespec};
use rcore_fs_devfs::DevFS;

use super::eclipsefs_ioctl::FsIoctlContext;
use super::File;
use crate::error::{LxError, LxResult};

const CAP_SYS_ADMIN: u32 = 21;

/// `ioctl(2)` on `file`: `None` unless the file is on the kernel's btrfs
/// mount and `cmd` is one of the btrfs ioctls it answers.
pub fn btrfs_ioctl(
    file: &File,
    cmd: u32,
    arg: usize,
    ctx: &dyn FsIoctlContext,
) -> Option<LxResult<usize>> {
    if !shared::is_btrfs_ioctl(cmd) {
        return None;
    }
    let inode = file.inode();
    if !super::btrfs_mount::owns(&*inode) {
        return None;
    }
    Some((|| {
        let mut buf = copy_in(cmd, arg)?;
        let who = Caller {
            admin: ctx.capable(CAP_SYS_ADMIN),
            root: btrfs::structs::FS_TREE,
            dev_path: b"",
        };
        let r =
            super::btrfs_mount::with_volume(&*inode, |fs| shared::ioctl(fs, cmd, &mut buf, who))
                .ok_or(LxError::ENOTTY)?;
        // `TREE_SEARCH_V2` says how much room it needed even when it fails.
        if r.is_ok() || (cmd == shared::BTRFS_IOC_TREE_SEARCH_V2 && r == Err(shared::EOVERFLOW)) {
            if shared::copies_out(cmd) && !buf.is_empty() {
                UserOutPtr::<u8>::from(arg).write_array(&buf)?;
            }
        }
        r.map_err(LxError::from_errno)
    })())
}

fn copy_in(cmd: u32, arg: usize) -> LxResult<Vec<u8>> {
    let len = if cmd == shared::BTRFS_IOC_TREE_SEARCH_V2 {
        let head = UserInPtr::<u8>::from(arg).read_array(shared::arg_size(cmd))?;
        shared::search_v2_len(&head)
    } else if cmd == shared::BTRFS_IOC_SPACE_INFO {
        let head = UserInPtr::<u8>::from(arg).read_array(shared::arg_size(cmd))?;
        shared::space_info_len(&head)
    } else {
        shared::arg_size(cmd)
    };
    if len == 0 {
        return Ok(Vec::new());
    }
    Ok(UserInPtr::<u8>::from(arg).read_array(len)?)
}

/// `MISC_MAJOR` and `BTRFS_MINOR`: `/dev/btrfs-control`'s numbers.
const MISC_MAJOR: usize = 10;
const BTRFS_MINOR: usize = 234;

const fn ioc(dir: u32, nr: u32, size: u32) -> u32 {
    (dir << 30) | (size << 16) | (0x94 << 8) | nr
}
const BTRFS_IOC_SCAN_DEV: u32 = ioc(1, 4, 4096);
const BTRFS_IOC_FORGET_DEV: u32 = ioc(1, 5, 4096);
const BTRFS_IOC_DEVICES_READY: u32 = ioc(2, 39, 4096);
const BTRFS_IOC_GET_SUPPORTED_FEATURES: u32 = ioc(2, 57, 72);

/// `/dev/btrfs-control`, which btrfs-progs opens to tell the kernel about
/// the devices of a volume (`btrfs device scan`, and every `btrfs
/// filesystem show`). A volume here is always one device, found when it is
/// mounted: there is nothing to register, and each answer is "done".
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

/// Add `/dev/btrfs-control` to the boot's `/dev`.
pub fn init_control_node(root: &rcore_fs_devfs::DevINode) {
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
                UserOutPtr::<u8>::from(data)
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
