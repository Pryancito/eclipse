//! The btrfs ioctls of a file on the kernel's btrfs mount (`btrfs_mount`):
//! quotas and the tree search btrfs-progs reads them with.
//!
//! What each ioctl does is `btrfs::ioctl`'s, on the argument's bytes; here
//! is what is the kernel's: the copy in from user memory and back out, the
//! caller's `CAP_SYS_ADMIN`, and the mount's write buffer, flushed first so
//! that a count or a search sees every write made before the call.

use alloc::vec::Vec;

use btrfs::ioctl::{self as shared, Caller};
use kernel_hal::user::{UserInPtr, UserOutPtr};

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
