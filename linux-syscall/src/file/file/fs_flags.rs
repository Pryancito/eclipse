//! `chattr` and `xfs_io -c chattr` on a tmpfs.

use alloc::sync::Arc;
use kernel_hal::user::{UserInPtr, UserOutPtr};
use linux_object::error::{LxError, LxResult};
use linux_object::fs::File;
use linux_object::process::LinuxProcess;
use rcore_fs::vfs::INode;

/// `FS_IOC_GETFLAGS`/`SETFLAGS` (`chattr`) and `FS_IOC_FSGETXATTR`/
/// `FSSETXATTR` (`xfs_io -c chattr`) on a filesystem that keeps the flags
/// itself (a tmpfs, `shmem_fileattr_get/set`). `None` for any other file
/// or ioctl.
pub(super) fn fs_flags_ioctl(
    proc: &LinuxProcess,
    file: &File,
    cmd: u32,
    arg: usize,
) -> Option<LxResult<usize>> {
    const FS_IOC_GETFLAGS: u32 = 0x8008_6601;
    const FS_IOC_SETFLAGS: u32 = 0x4008_6602;
    const FS_IOC32_GETFLAGS: u32 = 0x8004_6601;
    const FS_IOC32_SETFLAGS: u32 = 0x4004_6602;
    const FS_IOC_FSGETXATTR: u32 = 0x801c_581f;
    const FS_IOC_FSSETXATTR: u32 = 0x401c_5820;
    const FS_IMMUTABLE_FL: u32 = 0x10;
    const FS_APPEND_FL: u32 = 0x20;
    const FS_NODUMP_FL: u32 = 0x40;
    const FS_NOATIME_FL: u32 = 0x80;
    const FS_SYNC_FL: u32 = 0x8;
    // `struct fsxattr` flags and the `FS_*_FL` each stands for.
    const XFLAGS: [(u32, u32); 5] = [
        (0x8, FS_IMMUTABLE_FL),
        // `FS_XFLAG_SYNC` (`xfs_io -c "chattr +s"`, generic/629).
        (0x20, FS_SYNC_FL),
        (0x10, FS_APPEND_FL),
        (0x40, FS_NOATIME_FL),
        (0x80, FS_NODUMP_FL),
    ];
    if let Some(r) = linux_object::fs::btrfs_fiemap_ioctl(file, cmd, arg) {
        return Some(r);
    }
    // fscrypt's policy and key ioctls, on ext4.
    if linux_object::fs::fscrypt::is_fscrypt_ioctl(cmd) {
        let who = linux_object::fs::FscryptCaller {
            fsuid: proc.credentials().fsuid,
            sys_admin: proc.capable(linux_object::process::CAP_SYS_ADMIN),
            fowner: proc.capable(linux_object::process::CAP_FOWNER),
            read_only: linux_object::fs::path_is_read_only(file.path()),
        };
        if let Some(r) = linux_object::fs::ext4_fscrypt_ioctl(file, cmd, arg, &who) {
            return Some(r);
        }
    }
    // `EXT4_IOC_RESIZE_FS` (`_IOW('f', 16, __u64)`): a mounted ext4 grows,
    // for `CAP_SYS_RESOURCE` on a writable mount.
    if cmd == 0x4008_6610 {
        let inode = file.inode();
        if !linux_object::fs::is_ext4_inode(&inode) {
            return None;
        }
        if !proc.capable(linux_object::process::CAP_SYS_RESOURCE) {
            return Some(Err(LxError::EPERM));
        }
        if linux_object::fs::path_is_read_only(file.path()) {
            return Some(Err(LxError::EROFS));
        }
        let blocks = match UserInPtr::<u64>::from(arg).read() {
            Ok(b) => b,
            Err(e) => return Some(Err(e.into())),
        };
        return linux_object::fs::ext4_resize_fs(&inode, blocks).map(|r| r.map(|()| 0));
    }
    // `EXT4_IOC_MOVE_EXT` (`_IOWR('f', 15, struct move_extent)`, e4defrag).
    if cmd == 0xc028_660f {
        if !linux_object::fs::is_ext4_inode(&file.inode()) {
            return None;
        }
        return Some(move_ext(proc, file, arg));
    }
    // `FS_IOC_SHUTDOWN` (`XFS_IOC_GOINGDOWN`, xfstests `godown`).
    if cmd == 0x8004_587d {
        return Some(shutdown(proc, file, arg));
    }
    // FITRIM (`_IOWR('X', 121, struct fstrim_range)`): `CAP_SYS_ADMIN`.
    if cmd == 0xc018_5879 {
        return trim(proc, file, arg);
    }
    // FIFREEZE and FITHAW (`_IOWR('X', 119/120, int)`): `CAP_SYS_ADMIN`.
    if cmd == 0xc004_5877 || cmd == 0xc004_5878 {
        if !proc.capable(linux_object::process::CAP_SYS_ADMIN) {
            return Some(Err(LxError::EPERM));
        }
        let fs = file.inode().fs();
        return Some(match cmd {
            0xc004_5877 => linux_object::fs::freeze::freeze(&fs).map(|()| 0),
            _ => linux_object::fs::freeze::thaw(&fs).map(|()| 0),
        });
    }
    if ![
        FS_IOC_GETFLAGS,
        FS_IOC_SETFLAGS,
        FS_IOC32_GETFLAGS,
        FS_IOC32_SETFLAGS,
        FS_IOC_FSGETXATTR,
        FS_IOC_FSSETXATTR,
    ]
    .contains(&cmd)
    {
        return None;
    }
    let inode = file.inode();
    let old = inode.fs_flags()?;
    // ext4 keeps a project per inode and `FS_XFLAG_PROJINHERIT` for its
    // directories (`ext4_fileattr_get/set`); tmpfs has neither.
    let projid = linux_object::fs::ext4_projid(&inode);
    const FS_PROJINHERIT_FL: u32 = 0x2000_0000;
    const FS_XFLAG_PROJINHERIT: u32 = 0x200;
    Some((|| {
        let to_x = |f: u32| {
            XFLAGS
                .iter()
                .filter(|(_, fl)| f & fl != 0)
                .fold(0, |a, (x, _)| a | x)
        };
        match cmd {
            FS_IOC_GETFLAGS | FS_IOC32_GETFLAGS => {
                UserOutPtr::<u32>::from(arg).write(old)?;
                return Ok(0);
            }
            FS_IOC_FSGETXATTR => {
                let mut out = [0u8; 28];
                let mut x = to_x(old);
                if old & FS_PROJINHERIT_FL != 0 {
                    x |= FS_XFLAG_PROJINHERIT;
                }
                out[..4].copy_from_slice(&x.to_ne_bytes());
                out[12..16].copy_from_slice(&projid.unwrap_or(0).to_ne_bytes());
                UserOutPtr::<u8>::from(arg).write_array(&out)?;
                return Ok(0);
            }
            _ => {}
        }
        let mut new_projid = None;
        let new = if cmd == FS_IOC_FSSETXATTR {
            let raw = UserInPtr::<u8>::from(arg).read_array(28)?;
            let mut x = u32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]]);
            let extsize = u32::from_ne_bytes([raw[4], raw[5], raw[6], raw[7]]);
            let want = u32::from_ne_bytes([raw[12], raw[13], raw[14], raw[15]]);
            let cowext = u32::from_ne_bytes([raw[16], raw[17], raw[18], raw[19]]);
            let known = XFLAGS.iter().fold(0, |a, (xf, _)| a | xf);
            let mut inherit = 0;
            if let Some(now) = projid {
                // ext4 takes the inheritance flag, on directories only
                // (`ext4_mask_flags`), and any project the volume can keep.
                if x & FS_XFLAG_PROJINHERIT != 0 {
                    x &= !FS_XFLAG_PROJINHERIT;
                    if inode.metadata()?.type_ == rcore_fs::vfs::FileType::Dir {
                        inherit = FS_PROJINHERIT_FL;
                    }
                }
                if want != now {
                    new_projid = Some(want);
                }
            } else if want != 0 {
                return Err(LxError::EOPNOTSUPP);
            }
            if x & !known != 0 || extsize != 0 || cowext != 0 {
                return Err(LxError::EOPNOTSUPP);
            }
            // The flags of the other interface that this one does not
            // name stay as they are.
            let mut named =
                FS_IMMUTABLE_FL | FS_APPEND_FL | FS_NODUMP_FL | FS_NOATIME_FL | FS_SYNC_FL;
            if projid.is_some() {
                named |= FS_PROJINHERIT_FL;
            }
            XFLAGS
                .iter()
                .filter(|(xf, _)| x & xf != 0)
                .fold((old & !named) | inherit, |a, (_, fl)| a | fl)
        } else {
            UserInPtr::<u32>::from(arg).read()?
        };
        // `vfs_fileattr_set`: the owner or `CAP_FOWNER`, a writable mount,
        // and `CAP_LINUX_IMMUTABLE` to touch either of the two strong flags.
        let meta = inode.metadata()?;
        if proc.credentials().fsuid != meta.uid as u32
            && !proc.capable(linux_object::process::CAP_FOWNER)
        {
            return Err(LxError::EPERM);
        }
        if linux_object::fs::path_is_read_only(file.path()) {
            return Err(LxError::EROFS);
        }
        if (old ^ new) & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0
            && !proc.capable(linux_object::process::CAP_LINUX_IMMUTABLE)
        {
            return Err(LxError::EPERM);
        }
        // `shmem_fileattr_set`: any other flag is `EOPNOTSUPP`.
        match inode.set_fs_flags(new) {
            Some(Ok(())) => {}
            Some(Err(e)) => return Err(e.into()),
            None => return Err(LxError::ENOTTY),
        }
        // `ext4_ioctl_setproject`, after the flags: the usage moves to the
        // new project's quota (`EDQUOT` when it does not fit).
        if let Some(p) = new_projid {
            linux_object::fs::ext4_set_projid(&inode, p).unwrap_or(Err(LxError::EOPNOTSUPP))?;
        }
        Ok(0)
    })())
}

/// `vfs_fallocate`: nothing on an immutable inode, and only a plain
/// allocation (`FALLOC_FL_KEEP_SIZE` at most) on an append-only one.
pub(super) fn fallocate_allowed(inode: &Arc<dyn INode>, mode: usize) -> LxResult<()> {
    match inode.fs_flags() {
        Some(fl) if fl & 0x10 != 0 || (fl & 0x20 != 0 && mode & !0x01 != 0) => Err(LxError::EPERM),
        _ => Ok(()),
    }
}

/// `notify_change`: times set by hand on an immutable or append-only
/// inode, and a touch of an immutable one (`inode_permission(MAY_WRITE)`),
/// are `EPERM`.
pub(super) fn utimes_allowed(inode: &Arc<dyn INode>, explicit: bool) -> LxResult<()> {
    match inode.fs_flags() {
        Some(fl) if fl & 0x10 != 0 || (fl & 0x20 != 0 && explicit) => Err(LxError::EPERM),
        _ => Ok(()),
    }
}

/// `FITRIM` (`fstrim`), on a filesystem that has it; `None` elsewhere.
fn trim(proc: &LinuxProcess, file: &File, arg: usize) -> Option<LxResult<usize>> {
    let range = match UserInPtr::<[u64; 3]>::from(arg).read() {
        Ok(r) => r,
        Err(e) => return Some(Err(e.into())),
    };
    let [start, len, minlen] = range;
    if !proc.capable(linux_object::process::CAP_SYS_ADMIN) {
        return Some(Err(LxError::EPERM));
    }
    // btrfs without its log replayed (`norecovery`, `nologreplay`) refuses:
    // what it would trim may be what the log still names (generic/537).
    let opts = linux_object::fs::mount_options_at(file.path()).unwrap_or_default();
    let no_replay = opts.split(',').any(|o| {
        matches!(
            o,
            "norecovery" | "nologreplay" | "rescue=nologreplay" | "rescue=all"
        )
    });
    if no_replay {
        return Some(Err(LxError::EROFS));
    }
    let trimmed = match linux_object::fs::btrfs_trim(file, start, len, minlen)? {
        Ok(n) => n,
        Err(e) => return Some(Err(e)),
    };
    let out = UserOutPtr::<[u64; 3]>::from(arg).write([start, trimmed, minlen]);
    Some(out.map(|()| 0).map_err(Into::into))
}

/// `FS_IOC_SHUTDOWN`: take the file's filesystem down (`CAP_SYS_ADMIN`).
fn shutdown(proc: &LinuxProcess, file: &File, arg: usize) -> LxResult<usize> {
    if !proc.capable(linux_object::process::CAP_SYS_ADMIN) {
        return Err(LxError::EPERM);
    }
    let flags = UserInPtr::<u32>::from(arg).read()?;
    if flags > 2 {
        return Err(LxError::EINVAL);
    }
    match file.inode().fs().shutdown(flags) {
        Ok(()) => Ok(0),
        Err(rcore_fs::vfs::FsError::NotSupported) => Err(LxError::ENOTTY),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod trim_tests;

/// `struct move_extent`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MoveExtent {
    reserved: u32,
    donor_fd: u32,
    orig_start: u64,
    donor_start: u64,
    len: u64,
    moved_len: u64,
}

/// `EXT4_IOC_MOVE_EXT`: `file` must be open to read and write, the donor
/// to write, on a writable mount; the blocks moved go back to the caller
/// even when the move stops on an error.
fn move_ext(proc: &LinuxProcess, file: &File, arg: usize) -> LxResult<usize> {
    use linux_object::fs::FileLike;
    if !file.flags().readable() || !file.flags().writable() {
        return Err(LxError::EBADF);
    }
    let mut me = UserInPtr::<MoveExtent>::from(arg).read()?;
    me.moved_len = 0;
    let donor = proc
        .get_file(linux_object::fs::FileDesc::from(me.donor_fd as i32))
        .map_err(|_| LxError::EBADF)?;
    if !donor.flags().writable() {
        return Err(LxError::EBADF);
    }
    if linux_object::fs::path_is_read_only(file.path()) {
        return Err(LxError::EROFS);
    }
    let (moved, r) = linux_object::fs::ext4_move_extents(
        &file.inode(),
        &donor.inode(),
        me.orig_start,
        me.donor_start,
        me.len,
    )
    .unwrap_or((0, Err(LxError::ENOTTY)));
    me.moved_len = moved;
    UserOutPtr::<MoveExtent>::from(arg).write(me)?;
    r.map(|()| 0)
}
