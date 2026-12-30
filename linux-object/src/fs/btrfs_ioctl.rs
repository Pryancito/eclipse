//! The btrfs ioctls of a file on the kernel's btrfs mount (`btrfs_mount`):
//! quotas and the tree search btrfs-progs reads them with.
//!
//! What each ioctl does is `btrfs::ioctl`'s, on the argument's bytes; here
//! is what is the kernel's: the copy in from user memory and back out, the
//! caller's `CAP_SYS_ADMIN`, and the mount's write buffer, flushed first so
//! that a count or a search sees every write made before the call.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::convert::TryInto;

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
    let (mount, ino) = super::btrfs_mount::btrfs_of(&inode)?;
    Some((|| {
        let mut buf = copy_in(cmd, arg)?;
        // `SNAP_CREATE`: the subvolume to copy is the argument's descriptor,
        // which has to be on this same volume.
        let src = if matches!(
            cmd,
            shared::BTRFS_IOC_SNAP_CREATE | shared::BTRFS_IOC_SNAP_CREATE_V2
        ) {
            let fd = i64::from_le_bytes(buf[..8].try_into().unwrap()) as i32;
            let src_file = ctx.file(fd)?;
            match super::btrfs_mount::btrfs_of(&src_file.inode()) {
                Some((fs, src)) if Arc::ptr_eq(&fs, &mount) => Some(src),
                _ => None,
            }
        } else {
            None
        };
        let inherit = qgroup_inherit(cmd, &buf)?;
        // A snapshot holds what was written before it, `MAP_SHARED` stores
        // in the page cache too, as Linux's `btrfs_start_delalloc_snapshot`
        // writes them out first (btrfs/320: fsstress `mwrite`s).
        if src.is_some() {
            super::sync_page_cache(Some(&inode.fs()))?;
        }
        let who = Caller {
            admin: ctx.capable(CAP_SYS_ADMIN),
            root: btrfs::ino_root(ino),
            dev_path: b"",
            ino,
            src,
            inherit: &inherit,
        };
        let r =
            super::btrfs_mount::with_volume(&*inode, |fs| shared::ioctl(fs, cmd, &mut buf, who))
                .ok_or(LxError::ENOTTY)?;
        if shared::changes_dir(cmd) {
            mount.forget_dirs();
            // A name came or went: the path cache may hold it as missing
            // (btrfs-progs looks before it creates) or as there. Rare
            // enough to drop the whole cache, which also covers a
            // `SNAP_DESTROY_V2` by id, whose directory is somewhere else.
            super::dcache_invalidate();
        }
        // `TREE_SEARCH_V2` says how much room it needed even when it fails.
        if (r.is_ok() || (cmd == shared::BTRFS_IOC_TREE_SEARCH_V2 && r == Err(shared::EOVERFLOW)))
            && shared::copies_out(cmd)
            && !buf.is_empty()
        {
            UserOutPtr::<u8>::from(arg).write_array(&buf)?;
        }
        r.map_err(LxError::from_errno)
    })())
}

/// The qgroups of the `btrfs_qgroup_inherit` a `*_CREATE_V2` points at
/// with `BTRFS_SUBVOL_QGROUP_INHERIT` (`size` bytes at `qgroup_inherit`).
fn qgroup_inherit(cmd: u32, buf: &[u8]) -> LxResult<Vec<u64>> {
    const HEADER: usize = 72;
    if !matches!(
        cmd,
        shared::BTRFS_IOC_SNAP_CREATE_V2 | shared::BTRFS_IOC_SUBVOL_CREATE_V2
    ) {
        return Ok(Vec::new());
    }
    let get = |at: usize| u64::from_le_bytes(buf[at..at + 8].try_into().unwrap());
    if get(16) & shared::BTRFS_SUBVOL_QGROUP_INHERIT == 0 {
        return Ok(Vec::new());
    }
    let size = get(24) as usize;
    let ptr = get(32) as usize;
    if !(HEADER..=4096).contains(&size) {
        return Err(LxError::EINVAL);
    }
    let raw = UserInPtr::<u8>::from(ptr).read_array(size)?;
    let n = u64::from_le_bytes(raw[8..16].try_into().unwrap()) as usize;
    if HEADER + 8 * n > size {
        return Err(LxError::EINVAL);
    }
    Ok((0..n)
        .map(|i| u64::from_le_bytes(raw[HEADER + 8 * i..HEADER + 8 * i + 8].try_into().unwrap()))
        .collect())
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
