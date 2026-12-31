//! The btrfs ioctls this driver answers, on argument bytes already copied
//! in from the caller: quotas (`QUOTA_CTL`, `QGROUP_*`, `QUOTA_RESCAN*`)
//! and what btrfs-progs reads around them (`TREE_SEARCH`, `INO_LOOKUP`,
//! `FS_INFO`, `SYNC`).
//!
//! Whoever mounts the volume (the kernel's mount, or a process serving it)
//! copies the argument in, holds the volume, calls [`ioctl`] and copies the
//! argument back out. The numbers and layouts are Linux's
//! (`include/uapi/linux/btrfs.h`).

use alloc::vec::Vec;

use crate::fs::{ino_objectid, ino_root, Btrfs};
use crate::qgroup::{self, QgroupLimit};
use crate::structs::*;
use crate::Error;

const fn ioc(dir: u32, nr: u32, size: u32) -> u32 {
    (dir << 30) | (size << 16) | (0x94 << 8) | nr
}
const W: u32 = 1;
const R: u32 = 2;

pub const BTRFS_IOC_SYNC: u32 = ioc(0, 8, 0);
pub const BTRFS_IOC_TREE_SEARCH: u32 = ioc(W | R, 17, 4096);
pub const BTRFS_IOC_INO_LOOKUP: u32 = ioc(W | R, 18, 4096);
pub const BTRFS_IOC_FS_INFO: u32 = ioc(R, 31, 1024);
pub const BTRFS_IOC_DEV_INFO: u32 = ioc(W | R, 30, 4096);
pub const BTRFS_IOC_SPACE_INFO: u32 = ioc(W | R, 20, 16);
pub const BTRFS_IOC_GET_FSLABEL: u32 = ioc(R, 49, 256);
pub const BTRFS_IOC_SET_FSLABEL: u32 = ioc(W, 50, 256);
pub const BTRFS_IOC_QUOTA_CTL: u32 = ioc(W | R, 40, 16);
pub const BTRFS_IOC_QGROUP_ASSIGN: u32 = ioc(W, 41, 24);
pub const BTRFS_IOC_QGROUP_CREATE: u32 = ioc(W, 42, 16);
pub const BTRFS_IOC_QGROUP_LIMIT: u32 = ioc(R, 43, 48);
pub const BTRFS_IOC_QUOTA_RESCAN: u32 = ioc(W, 44, 64);
pub const BTRFS_IOC_QUOTA_RESCAN_STATUS: u32 = ioc(R, 45, 64);
pub const BTRFS_IOC_QUOTA_RESCAN_WAIT: u32 = ioc(0, 46, 0);
pub const BTRFS_IOC_TREE_SEARCH_V2: u32 = ioc(W | R, 17, 112);
pub const BTRFS_IOC_SNAP_CREATE: u32 = ioc(W, 1, 4096);
pub const BTRFS_IOC_SUBVOL_CREATE: u32 = ioc(W, 14, 4096);
pub const BTRFS_IOC_SNAP_DESTROY: u32 = ioc(W, 15, 4096);
pub const BTRFS_IOC_SNAP_CREATE_V2: u32 = ioc(W, 23, 4096);
pub const BTRFS_IOC_SUBVOL_CREATE_V2: u32 = ioc(W, 24, 4096);
pub const BTRFS_IOC_SUBVOL_GETFLAGS: u32 = ioc(R, 25, 8);
pub const BTRFS_IOC_SUBVOL_SETFLAGS: u32 = ioc(W, 26, 8);
pub const BTRFS_IOC_GET_SUBVOL_INFO: u32 = ioc(R, 60, 504);
pub const BTRFS_IOC_GET_SUBVOL_ROOTREF: u32 = ioc(W | R, 61, 4096);
pub const BTRFS_IOC_INO_LOOKUP_USER: u32 = ioc(W | R, 62, 4096);
pub const BTRFS_IOC_SNAP_DESTROY_V2: u32 = ioc(W, 63, 4096);
pub const BTRFS_IOC_DEFAULT_SUBVOL: u32 = ioc(W, 19, 8);
pub const BTRFS_IOC_BALANCE: u32 = ioc(W, 12, 4096);
pub const BTRFS_IOC_SET_RECEIVED_SUBVOL: u32 = ioc(W | R, 37, 200);
/// Answered by the mount itself (the stream goes to a descriptor of the
/// caller's): see [`crate::Btrfs::send_begin`].
pub const BTRFS_IOC_SEND: u32 = ioc(W, 38, 72);
pub const BTRFS_IOC_BALANCE_V2: u32 = ioc(W | R, 32, 1024);
pub const BTRFS_IOC_BALANCE_CTL: u32 = ioc(W, 33, 4);
pub const BTRFS_IOC_BALANCE_PROGRESS: u32 = ioc(R, 34, 1024);

/// `btrfs_ioctl_vol_args_v2` flags.
pub const BTRFS_SUBVOL_RDONLY: u64 = 1 << 1;
pub const BTRFS_SUBVOL_QGROUP_INHERIT: u64 = 1 << 2;
pub const BTRFS_SUBVOL_SPEC_BY_ID: u64 = 1 << 4;
/// Where `btrfs_ioctl_vol_args_v2` keeps the name (or the subvolume id).
pub const VOL_ARGS_V2_NAME: usize = 56;
/// `BTRFS_SUBVOL_NAME_MAX` + 1 and `BTRFS_PATH_NAME_MAX` + 1.
const VOL_ARGS_V2_NAME_LEN: usize = 4040;
const VOL_ARGS_NAME_LEN: usize = 4088;

pub const QUOTA_CTL_ENABLE: u64 = 1;
pub const QUOTA_CTL_DISABLE: u64 = 2;
pub const QUOTA_CTL_ENABLE_SIMPLE_QUOTA: u64 = 4;

const SEARCH_KEY_LEN: usize = 104;
const SEARCH_HEADER_LEN: usize = 32;
/// `BTRFS_SEARCH_ARGS_BUFSIZE`: what follows the key in `TREE_SEARCH`.
const SEARCH_V1_BUF: usize = 4096 - SEARCH_KEY_LEN;
/// Linux caps `TREE_SEARCH_V2`'s buffer at 16 MiB.
pub const SEARCH_V2_MAX_BUF: usize = 16 << 20;
const INO_LOOKUP_PATH_MAX: usize = 4080;

const FS_INFO_FLAG_CSUM_INFO: u64 = 1 << 0;
const FS_INFO_FLAG_GENERATION: u64 = 1 << 1;
const FS_INFO_FLAG_METADATA_UUID: u64 = 1 << 2;

// Linux errno values.
pub const EPERM: i32 = 1;
pub const ENOENT: i32 = 2;
pub const EIO: i32 = 5;
pub const EFAULT: i32 = 14;
pub const ENODEV: i32 = 19;
pub const EBUSY: i32 = 16;
pub const EEXIST: i32 = 17;
pub const EINVAL: i32 = 22;
pub const ENOSPC: i32 = 28;
pub const EROFS: i32 = 30;
pub const EDQUOT: i32 = 122;
pub const EXDEV: i32 = 18;
pub const EINTR: i32 = 4;
pub const ENAMETOOLONG: i32 = 36;
pub const ENOTEMPTY: i32 = 39;
pub const ENOTDIR: i32 = 20;
pub const EOVERFLOW: i32 = 75;
pub const EOPNOTSUPP: i32 = 95;
pub const ENOTCONN: i32 = 107;
pub const EUCLEAN: i32 = 117;

/// Who calls, as the mount knows it.
#[derive(Debug, Clone, Copy)]
pub struct Caller<'a> {
    /// `CAP_SYS_ADMIN` in the volume's user namespace.
    pub admin: bool,
    /// The subvolume of the file the ioctl came on.
    pub root: u64,
    /// The path of the volume's device, as it was mounted (`DEV_INFO`).
    pub dev_path: &'a [u8],
    /// The inode (handle) of the file the ioctl came on.
    pub ino: u64,
    /// `SNAP_CREATE`: the inode of the argument's descriptor, the root of
    /// the subvolume to snapshot (`None` when it is on another volume).
    pub src: Option<u64>,
    /// `*_CREATE_V2` with `BTRFS_SUBVOL_QGROUP_INHERIT`: the qgroups of the
    /// `btrfs_qgroup_inherit` the caller passed, which the new subvolume's
    /// qgroup joins.
    pub inherit: &'a [u64],
}

/// Whether `cmd` is one of the ioctls [`ioctl`] answers.
pub fn is_btrfs_ioctl(cmd: u32) -> bool {
    matches!(
        cmd,
        BTRFS_IOC_SYNC
            | BTRFS_IOC_TREE_SEARCH
            | BTRFS_IOC_TREE_SEARCH_V2
            | BTRFS_IOC_INO_LOOKUP
            | BTRFS_IOC_FS_INFO
            | BTRFS_IOC_DEV_INFO
            | BTRFS_IOC_SPACE_INFO
            | BTRFS_IOC_GET_FSLABEL
            | BTRFS_IOC_SET_FSLABEL
            | BTRFS_IOC_QUOTA_CTL
            | BTRFS_IOC_QGROUP_ASSIGN
            | BTRFS_IOC_QGROUP_CREATE
            | BTRFS_IOC_QGROUP_LIMIT
            | BTRFS_IOC_QUOTA_RESCAN
            | BTRFS_IOC_QUOTA_RESCAN_STATUS
            | BTRFS_IOC_QUOTA_RESCAN_WAIT
            | BTRFS_IOC_SNAP_CREATE
            | BTRFS_IOC_SUBVOL_CREATE
            | BTRFS_IOC_SNAP_DESTROY
            | BTRFS_IOC_SNAP_CREATE_V2
            | BTRFS_IOC_SUBVOL_CREATE_V2
            | BTRFS_IOC_SUBVOL_GETFLAGS
            | BTRFS_IOC_SUBVOL_SETFLAGS
            | BTRFS_IOC_GET_SUBVOL_INFO
            | BTRFS_IOC_GET_SUBVOL_ROOTREF
            | BTRFS_IOC_INO_LOOKUP_USER
            | BTRFS_IOC_SNAP_DESTROY_V2
            | BTRFS_IOC_DEFAULT_SUBVOL
            | BTRFS_IOC_SET_RECEIVED_SUBVOL
            | BTRFS_IOC_BALANCE
            | BTRFS_IOC_BALANCE_V2
            | BTRFS_IOC_BALANCE_CTL
            | BTRFS_IOC_BALANCE_PROGRESS
    )
}

/// Whether `cmd` (one of [`is_btrfs_ioctl`]) changes the volume: all but
/// the ones that only read it.
pub fn changes_volume(cmd: u32) -> bool {
    !matches!(
        cmd,
        BTRFS_IOC_SYNC
            | BTRFS_IOC_TREE_SEARCH
            | BTRFS_IOC_TREE_SEARCH_V2
            | BTRFS_IOC_INO_LOOKUP
            | BTRFS_IOC_INO_LOOKUP_USER
            | BTRFS_IOC_FS_INFO
            | BTRFS_IOC_DEV_INFO
            | BTRFS_IOC_SPACE_INFO
            | BTRFS_IOC_GET_FSLABEL
            | BTRFS_IOC_SUBVOL_GETFLAGS
            | BTRFS_IOC_GET_SUBVOL_INFO
            | BTRFS_IOC_GET_SUBVOL_ROOTREF
            | BTRFS_IOC_QUOTA_RESCAN_STATUS
            | BTRFS_IOC_QUOTA_RESCAN_WAIT
            | BTRFS_IOC_BALANCE_CTL
            | BTRFS_IOC_BALANCE_PROGRESS
    )
}

/// `BALANCE_V2` (`btrfs_ioctl_balance_args`), or the old `BALANCE`, which
/// moves everything.
fn balance(fs: &mut Btrfs, cmd: u32, arg: &mut [u8]) -> Result<usize, i32> {
    use crate::fs::balance::{Balance, BalanceArgs, BALANCE_ARGS_LEN};
    const DATA: usize = 16;
    const META: usize = DATA + BALANCE_ARGS_LEN;
    const SYS: usize = META + BALANCE_ARGS_LEN;
    const STAT: usize = SYS + BALANCE_ARGS_LEN;
    let req = if cmd == BTRFS_IOC_BALANCE {
        Balance::full()
    } else {
        Balance {
            flags: get_u64(arg, 0),
            data: BalanceArgs::parse(&arg[DATA..META]),
            meta: BalanceArgs::parse(&arg[META..SYS]),
            sys: BalanceArgs::parse(&arg[SYS..STAT]),
        }
    };
    let stat = fs.balance(&req).map_err(errno)?;
    if cmd == BTRFS_IOC_BALANCE_V2 {
        put_u64(arg, 8, 0);
        put_u64(arg, STAT, stat.expected);
        put_u64(arg, STAT + 8, stat.considered);
        put_u64(arg, STAT + 16, stat.completed);
    }
    Ok(0)
}

/// Whether `cmd` adds or removes a name in the directory it came on (the
/// mount then forgets what it cached of that directory).
pub fn changes_dir(cmd: u32) -> bool {
    matches!(
        cmd,
        BTRFS_IOC_SNAP_CREATE
            | BTRFS_IOC_SUBVOL_CREATE
            | BTRFS_IOC_SNAP_DESTROY
            | BTRFS_IOC_SNAP_CREATE_V2
            | BTRFS_IOC_SUBVOL_CREATE_V2
            | BTRFS_IOC_SNAP_DESTROY_V2
    )
}

/// The name in a `vol_args` (`v2`: a `vol_args_v2`): up to its NUL.
fn vol_name(arg: &[u8], v2: bool) -> &[u8] {
    let (at, len) = if v2 {
        (VOL_ARGS_V2_NAME, VOL_ARGS_V2_NAME_LEN)
    } else {
        (8, VOL_ARGS_NAME_LEN)
    };
    let field = &arg[at..at + len];
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    &field[..end]
}

/// The bytes of `cmd`'s argument, from its number. `TREE_SEARCH_V2` carries
/// more: its header's `buf_size` ([`search_v2_len`]).
pub const fn arg_size(cmd: u32) -> usize {
    ((cmd >> 16) & 0x3fff) as usize
}

/// Linux's `SZ_64K / sizeof(struct btrfs_ioctl_space_info)` cap on slots.
const SPACE_INFO_MAX_SLOTS: usize = 65536 / 24;
const SPACE_INFO_GLOBAL_RSV: u64 = 1 << 49;

/// The whole argument of a `SPACE_INFO` whose 16-byte header is `head`.
pub fn space_info_len(head: &[u8]) -> usize {
    16 + 24 * (get_u64(head, 0) as usize).min(SPACE_INFO_MAX_SLOTS)
}

/// The whole argument of a `TREE_SEARCH_V2` whose 112-byte header is `head`.
pub fn search_v2_len(head: &[u8]) -> usize {
    let room = (get_u64(head, SEARCH_KEY_LEN) as usize).min(SEARCH_V2_MAX_BUF);
    SEARCH_KEY_LEN + 8 + room
}

/// Whether the argument goes back to the caller after the call.
pub const fn copies_out(cmd: u32) -> bool {
    (cmd >> 30) & R != 0
}

pub fn errno(e: Error) -> i32 {
    match e {
        Error::Io => EIO,
        Error::BadSuperblock | Error::Corrupt(_) => EUCLEAN,
        Error::Unsupported(_) => EOPNOTSUPP,
        Error::NotFound => ENOENT,
        Error::Exists => EEXIST,
        Error::NoSpace => ENOSPC,
        Error::ReadOnly => EROFS,
        Error::NotConfigured => ENOTCONN,
        Error::Busy => EBUSY,
        Error::QuotaExceeded => EDQUOT,
        Error::CrossDevice => EXDEV,
        Error::NotPermitted => EPERM,
        Error::Interrupted => EINTR,
        Error::NotEmpty => ENOTEMPTY,
        Error::NotDir => ENOTDIR,
        Error::IsDir | Error::Invalid => EINVAL,
    }
}

/// Answer `cmd` with `arg` (as many bytes as [`arg_size`] says, the whole
/// `TREE_SEARCH_V2` buffer for that one), rewritten in place for the ioctls
/// that return something. `Ok` is the ioctl's return value.
pub fn ioctl(fs: &mut Btrfs, cmd: u32, arg: &mut [u8], who: Caller<'_>) -> Result<usize, i32> {
    let need = if cmd == BTRFS_IOC_TREE_SEARCH_V2 {
        SEARCH_KEY_LEN + 8
    } else {
        arg_size(cmd)
    };
    if arg.len() < need {
        return Err(EFAULT);
    }
    let admin = || if who.admin { Ok(()) } else { Err(EPERM) };
    let e = errno;
    match cmd {
        BTRFS_IOC_SYNC => fs.sync().map(|_| 0).map_err(e),
        BTRFS_IOC_FS_INFO => {
            fs_info(fs, arg);
            Ok(0)
        }
        BTRFS_IOC_DEV_INFO => dev_info(fs, arg, who),
        BTRFS_IOC_SPACE_INFO => {
            space_info(fs, arg);
            Ok(0)
        }
        BTRFS_IOC_GET_FSLABEL => {
            let label = fs.label();
            let b = label.as_bytes();
            let n = b.len().min(255);
            arg[..256].fill(0);
            arg[..n].copy_from_slice(&b[..n]);
            Ok(0)
        }
        BTRFS_IOC_SET_FSLABEL => {
            // Linux's `btrfs_ioctl_set_fslabel`: admin only, at most 255
            // bytes and a NUL, written with the next superblock.
            admin()?;
            let n = arg[..256].iter().position(|&b| b == 0).ok_or(EINVAL)?;
            fs.set_label(&arg[..n]).map_err(errno)?;
            Ok(0)
        }
        BTRFS_IOC_TREE_SEARCH => {
            admin()?;
            tree_search(fs, arg, who.root, false)
        }
        BTRFS_IOC_TREE_SEARCH_V2 => {
            admin()?;
            tree_search(fs, arg, who.root, true)
        }
        BTRFS_IOC_INO_LOOKUP => ino_lookup(fs, arg, who),
        BTRFS_IOC_DEFAULT_SUBVOL => {
            admin()?;
            fs.set_default_subvol(get_u64(arg, 0)).map_err(e)?;
            Ok(0)
        }
        BTRFS_IOC_SUBVOL_CREATE | BTRFS_IOC_SUBVOL_CREATE_V2 => {
            let v2 = cmd == BTRFS_IOC_SUBVOL_CREATE_V2;
            let flags = if v2 { get_u64(arg, 16) } else { 0 };
            if flags & !(BTRFS_SUBVOL_RDONLY | BTRFS_SUBVOL_QGROUP_INHERIT) != 0 {
                return Err(EOPNOTSUPP);
            }
            let name = vol_name(arg, v2).to_vec();
            check_new_name(&name)?;
            let id = fs.subvol_create(who.ino, &name[..]).map_err(e)?;
            inherit(fs, id, flags, who)?;
            Ok(0)
        }
        BTRFS_IOC_SNAP_CREATE | BTRFS_IOC_SNAP_CREATE_V2 => {
            let v2 = cmd == BTRFS_IOC_SNAP_CREATE_V2;
            let flags = if v2 { get_u64(arg, 16) } else { 0 };
            if flags & !(BTRFS_SUBVOL_RDONLY | BTRFS_SUBVOL_QGROUP_INHERIT) != 0 {
                return Err(EOPNOTSUPP);
            }
            let src = who.src.ok_or(EXDEV)?;
            if ino_objectid(src) != FIRST_FREE_OBJECTID {
                return Err(EINVAL);
            }
            let name = vol_name(arg, v2).to_vec();
            check_new_name(&name)?;
            let ro = flags & BTRFS_SUBVOL_RDONLY != 0;
            let id = fs
                .subvol_snapshot(ino_root(src), who.ino, &name[..], ro)
                .map_err(e)?;
            inherit(fs, id, flags, who)?;
            Ok(0)
        }
        BTRFS_IOC_SET_RECEIVED_SUBVOL => {
            admin()?;
            if ino_objectid(who.ino) != FIRST_FREE_OBJECTID {
                return Err(EINVAL);
            }
            if get_u64(arg, 64) != 0 {
                return Err(EINVAL);
            }
            let mut uuid = [0u8; 16];
            uuid.copy_from_slice(&arg[..16]);
            let stime = (get_u64(arg, 32), get_u32(arg, 40));
            let (rtransid, rtime) = fs
                .set_received_subvol(ino_root(who.ino), uuid, get_u64(arg, 16), stime)
                .map_err(e)?;
            put_u64(arg, 24, rtransid);
            put_u64(arg, 48, rtime.0);
            put_u32(arg, 56, rtime.1);
            Ok(0)
        }
        BTRFS_IOC_BALANCE | BTRFS_IOC_BALANCE_V2 => {
            admin()?;
            balance(fs, cmd, arg)
        }
        // A balance runs whole within one call: none is ever running or
        // paused when another call comes.
        BTRFS_IOC_BALANCE_CTL | BTRFS_IOC_BALANCE_PROGRESS => {
            admin()?;
            Err(ENOTCONN)
        }
        BTRFS_IOC_SNAP_DESTROY | BTRFS_IOC_SNAP_DESTROY_V2 => {
            let v2 = cmd == BTRFS_IOC_SNAP_DESTROY_V2;
            let flags = if v2 { get_u64(arg, 16) } else { 0 };
            if flags & !BTRFS_SUBVOL_SPEC_BY_ID != 0 {
                return Err(EOPNOTSUPP);
            }
            if flags & BTRFS_SUBVOL_SPEC_BY_ID != 0 {
                admin()?;
                let id = get_u64(arg, VOL_ARGS_V2_NAME);
                let info = fs.subvol_info(id).map_err(e)?;
                if info.parent_id == 0 {
                    return Err(EPERM);
                }
                let dir = crate::fs::ino_handle(info.parent_id, info.dirid);
                return fs.subvol_destroy(dir, &info.name[..]).map(|_| 0).map_err(e);
            }
            let name = vol_name(arg, v2).to_vec();
            if name.is_empty() || name.contains(&b'/') || name == b"." || name == b".." {
                return Err(EINVAL);
            }
            fs.subvol_destroy(who.ino, &name[..]).map(|_| 0).map_err(e)
        }
        BTRFS_IOC_SUBVOL_GETFLAGS => {
            if ino_objectid(who.ino) != FIRST_FREE_OBJECTID {
                return Err(EINVAL);
            }
            let ro = fs.subvol_read_only(ino_root(who.ino)).map_err(e)?;
            put_u64(arg, 0, if ro { BTRFS_SUBVOL_RDONLY } else { 0 });
            Ok(0)
        }
        BTRFS_IOC_SUBVOL_SETFLAGS => {
            admin()?;
            if ino_objectid(who.ino) != FIRST_FREE_OBJECTID {
                return Err(EINVAL);
            }
            let flags = get_u64(arg, 0);
            if flags & !BTRFS_SUBVOL_RDONLY != 0 {
                return Err(EOPNOTSUPP);
            }
            fs.subvol_set_read_only(ino_root(who.ino), flags & BTRFS_SUBVOL_RDONLY != 0)
                .map(|_| 0)
                .map_err(e)
        }
        BTRFS_IOC_GET_SUBVOL_INFO => get_subvol_info(fs, arg, who),
        BTRFS_IOC_GET_SUBVOL_ROOTREF => get_subvol_rootref(fs, arg, who),
        BTRFS_IOC_INO_LOOKUP_USER => ino_lookup_user(fs, arg, who),
        BTRFS_IOC_QUOTA_CTL => {
            admin()?;
            match get_u64(arg, 0) {
                QUOTA_CTL_ENABLE => fs.quota_enable().map_err(e)?,
                QUOTA_CTL_DISABLE => fs.quota_disable().map_err(e)?,
                QUOTA_CTL_ENABLE_SIMPLE_QUOTA => fs.quota_enable_simple().map_err(e)?,
                _ => return Err(EINVAL),
            }
            put_u64(arg, 8, fs.quota_flags());
            Ok(0)
        }
        BTRFS_IOC_QGROUP_ASSIGN => {
            admin()?;
            let assign = get_u64(arg, 0) != 0;
            fs.qgroup_relation(get_u64(arg, 8), get_u64(arg, 16), assign)
                .map(|_| 0)
                .map_err(e)
        }
        BTRFS_IOC_QGROUP_CREATE => {
            admin()?;
            let id = get_u64(arg, 8);
            if id == 0 {
                return Err(EINVAL);
            }
            if get_u64(arg, 0) != 0 {
                // A subvolume's own qgroup is made with it (Linux forbids
                // making one by hand: `EINVAL`).
                if qgroup::qgroup_level(id) == 0 && qgroup::is_fstree(id) {
                    return Err(EINVAL);
                }
                fs.qgroup_create(id)
            } else {
                fs.qgroup_destroy(id)
            }
            .map(|_| 0)
            .map_err(e)
        }
        BTRFS_IOC_QGROUP_LIMIT => {
            admin()?;
            let mut id = get_u64(arg, 0);
            if id == 0 {
                id = qgroup::qgroupid(0, who.root);
            }
            let lim = QgroupLimit {
                flags: get_u64(arg, 8),
                max_rfer: get_u64(arg, 16),
                max_excl: get_u64(arg, 24),
                rsv_rfer: get_u64(arg, 32),
                rsv_excl: get_u64(arg, 40),
            };
            fs.qgroup_limit(id, lim).map(|_| 0).map_err(e)
        }
        BTRFS_IOC_QUOTA_RESCAN => {
            admin()?;
            if get_u64(arg, 0) != 0 {
                return Err(EINVAL);
            }
            if !fs.quota_enabled() {
                return Err(ENOTCONN);
            }
            fs.quota_rescan()
                .and_then(|_| fs.sync())
                .map(|_| 0)
                .map_err(e)
        }
        BTRFS_IOC_QUOTA_RESCAN_STATUS => {
            admin()?;
            // A rescan here runs to its end inside the ioctl that asked for
            // it: never one in progress.
            arg[..64].fill(0);
            Ok(0)
        }
        BTRFS_IOC_QUOTA_RESCAN_WAIT => {
            admin()?;
            Ok(0)
        }
        _ => Err(EINVAL),
    }
}

fn fs_info(fs: &mut Btrfs, arg: &mut [u8]) {
    let want = get_u64(arg, 48);
    let sb = &fs.vol.sb;
    let devid = sb.dev_item().map_or(1, |d| d.devid);
    let fsid = sb.fsid();
    let csum = sb.csum_type();
    let generation = fs.vol.transid;
    let (nodesize, sectorsize) = (fs.vol.nodesize as u32, fs.vol.sectorsize as u32);
    arg[..1024].fill(0);
    put_u64(arg, 0, devid);
    put_u64(arg, 8, 1);
    arg[16..32].copy_from_slice(&fsid);
    put_u32(arg, 32, nodesize);
    put_u32(arg, 36, sectorsize);
    put_u32(arg, 40, sectorsize); // clone_alignment
    let mut flags = 0;
    if want & FS_INFO_FLAG_CSUM_INFO != 0 {
        arg[44..46].copy_from_slice(&csum.to_le_bytes());
        let size: u16 = match csum {
            0 => 4,  // crc32c
            1 => 8,  // xxhash64
            _ => 32, // sha256, blake2b
        };
        arg[46..48].copy_from_slice(&size.to_le_bytes());
        flags |= FS_INFO_FLAG_CSUM_INFO;
    }
    if want & FS_INFO_FLAG_GENERATION != 0 {
        put_u64(arg, 56, generation);
        flags |= FS_INFO_FLAG_GENERATION;
    }
    if want & FS_INFO_FLAG_METADATA_UUID != 0 {
        arg[64..80].copy_from_slice(&fsid);
        flags |= FS_INFO_FLAG_METADATA_UUID;
    }
    put_u64(arg, 48, flags);
}

/// `TREE_SEARCH(_V2)`: the items of a tree between two keys (compared
/// whole, as Linux's `key_in_sk`), each behind a 32-byte header.
fn tree_search(fs: &mut Btrfs, arg: &mut [u8], fd_root: u64, v2: bool) -> Result<usize, i32> {
    let mut tree = get_u64(arg, 0);
    if tree == 0 {
        tree = fd_root;
    }
    let lo = Key::new(get_u64(arg, 8), get_u32(arg, 56) as u8, get_u64(arg, 24));
    let hi = Key::new(
        get_u64(arg, 16),
        get_u32(arg, 60).min(255) as u8,
        get_u64(arg, 32),
    );
    let (min_trans, max_trans) = (get_u64(arg, 40), get_u64(arg, 48));
    let want = get_u32(arg, 64) as usize;
    let (base, room) = if v2 {
        let room = (get_u64(arg, SEARCH_KEY_LEN) as usize)
            .min(SEARCH_V2_MAX_BUF)
            .min(arg.len() - SEARCH_KEY_LEN - 8);
        (SEARCH_KEY_LEN + 8, room)
    } else {
        (SEARCH_KEY_LEN, SEARCH_V1_BUF)
    };
    if fs.tree().root(tree).is_err() {
        return Err(ENOENT);
    }
    // Blocks are edited in place here: every leaf carries the mount's
    // generation.
    let transid = fs.vol.transid;
    let mut out: Vec<u8> = Vec::new();
    let mut found = 0usize;
    let mut overflow_need = None;
    if transid >= min_trans && transid <= max_trans && want > 0 {
        fs.tree()
            .iter_from(tree, lo, |k, d| {
                if *k > hi {
                    return Ok(false);
                }
                let need = SEARCH_HEADER_LEN + d.len();
                if out.len() + need > room {
                    if found == 0 {
                        overflow_need = Some(need);
                    }
                    return Ok(false);
                }
                let mut h = [0u8; SEARCH_HEADER_LEN];
                put_u64(&mut h, 0, transid);
                put_u64(&mut h, 8, k.objectid);
                put_u64(&mut h, 16, k.offset);
                put_u32(&mut h, 24, k.item_type as u32);
                put_u32(&mut h, 28, d.len() as u32);
                out.extend_from_slice(&h);
                out.extend_from_slice(d);
                found += 1;
                Ok(found < want)
            })
            .map_err(errno)?;
    }
    if let Some(need) = overflow_need {
        if v2 {
            put_u64(arg, SEARCH_KEY_LEN, need as u64);
            return Err(EOVERFLOW);
        }
    }
    put_u32(arg, 64, found as u32);
    arg[base..base + out.len()].copy_from_slice(&out);
    Ok(0)
}

/// `INO_LOOKUP`: the subvolume of the file, and the path from that
/// subvolume's top to directory `objectid` (with a trailing `/`).
/// `SPACE_INFO`: space per kind of block group (data, metadata, system),
/// and the global reserve. With no slots, only how many there are.
fn space_info(fs: &mut Btrfs, arg: &mut [u8]) {
    let slots = (get_u64(arg, 0) as usize).min(SPACE_INFO_MAX_SLOTS);
    let mut kinds: Vec<(u64, u64, u64)> = Vec::new();
    for bg in fs.alloc.bgs.values() {
        match kinds.iter_mut().find(|k| k.0 == bg.flags) {
            Some(k) => {
                k.1 += bg.len;
                k.2 += bg.used;
            }
            None => kinds.push((bg.flags, bg.len, bg.used)),
        }
    }
    // Linux reports the reserve from the metadata space it is carved of;
    // this driver keeps none: a fixed small one, all free.
    let rsv = (fs.vol.nodesize as u64) * 64;
    kinds.push((SPACE_INFO_GLOBAL_RSV, rsv, 0));
    put_u64(arg, 8, kinds.len() as u64);
    if slots == 0 {
        return;
    }
    let n = kinds.len().min(slots).min((arg.len() - 16) / 24);
    for (i, &(flags, total, used)) in kinds.iter().take(n).enumerate() {
        let o = 16 + 24 * i;
        put_u64(arg, o, flags);
        put_u64(arg, o + 8, total);
        put_u64(arg, o + 16, used);
    }
    put_u64(arg, 8, n as u64);
}

/// `DEV_INFO`: the one device of the volume (devid 0 is a replace target,
/// which there never is).
fn dev_info(fs: &mut Btrfs, arg: &mut [u8], who: Caller<'_>) -> Result<usize, i32> {
    let want = get_u64(arg, 0);
    let dev = fs.vol.sb.dev_item().ok_or(EIO)?;
    if want != dev.devid {
        return Err(ENODEV);
    }
    let fsid = fs.vol.sb.fsid();
    arg[..4096].fill(0);
    put_u64(arg, 0, dev.devid);
    arg[8..24].copy_from_slice(&dev.uuid);
    put_u64(arg, 24, dev.bytes_used);
    put_u64(arg, 32, dev.total_bytes);
    arg[40..56].copy_from_slice(&fsid);
    let path = &who.dev_path[..who.dev_path.len().min(1023)];
    arg[3072..3072 + path.len()].copy_from_slice(path);
    Ok(0)
}

fn ino_lookup(fs: &mut Btrfs, arg: &mut [u8], who: Caller<'_>) -> Result<usize, i32> {
    let mut tree = get_u64(arg, 0);
    let objectid = get_u64(arg, 8);
    if tree == 0 {
        tree = who.root;
    }
    put_u64(arg, 0, tree);
    arg[16..16 + INO_LOOKUP_PATH_MAX].fill(0);
    if objectid == FIRST_FREE_OBJECTID {
        return Ok(0);
    }
    if !who.admin {
        return Err(EPERM);
    }
    let mut parts: Vec<Vec<u8>> = Vec::new();
    let mut ino = objectid;
    for _ in 0..4096 {
        if ino == FIRST_FREE_OBJECTID {
            break;
        }
        let r = fs
            .tree()
            .find_first_in_range(
                tree,
                Key::new(ino, INODE_REF_KEY, 0),
                Key::new(ino, INODE_REF_KEY, u64::MAX),
            )
            .map_err(errno)?;
        let Some((k, d)) = r else {
            return Err(ENOENT);
        };
        if d.len() < 10 {
            return Err(EUCLEAN);
        }
        let len = u16::from_le_bytes([d[8], d[9]]) as usize;
        if d.len() < 10 + len {
            return Err(EUCLEAN);
        }
        parts.push(d[10..10 + len].to_vec());
        ino = k.offset;
    }
    let mut path = Vec::new();
    for p in parts.iter().rev() {
        path.extend_from_slice(p);
        path.push(b'/');
    }
    if path.len() >= INO_LOOKUP_PATH_MAX {
        return Err(EOVERFLOW);
    }
    arg[16..16 + path.len()].copy_from_slice(&path);
    Ok(0)
}

/// A new subvolume's name: one path component, as `btrfs_mksubvol` wants.
fn check_new_name(name: &[u8]) -> Result<(), i32> {
    if name.is_empty() || name.contains(&b'/') || name == b"." || name == b".." {
        return Err(EINVAL);
    }
    Ok(())
}

/// `BTRFS_SUBVOL_QGROUP_INHERIT`: the new subvolume's qgroup joins each
/// qgroup the caller named.
fn inherit(fs: &mut Btrfs, id: u64, flags: u64, who: Caller<'_>) -> Result<(), i32> {
    if flags & BTRFS_SUBVOL_QGROUP_INHERIT == 0 || who.inherit.is_empty() {
        return Ok(());
    }
    if !fs.quota_enabled() {
        return Ok(());
    }
    for &parent in who.inherit {
        fs.qgroup_relation(qgroup::qgroupid(0, id), parent, true)
            .map_err(errno)?;
    }
    Ok(())
}

fn put_time(arg: &mut [u8], at: usize, t: (u64, u32)) {
    put_u64(arg, at, t.0);
    put_u32(arg, at + 8, t.1);
}

/// `BTRFS_IOC_GET_SUBVOL_INFO`: the subvolume of the file it came on.
fn get_subvol_info(fs: &mut Btrfs, arg: &mut [u8], who: Caller<'_>) -> Result<usize, i32> {
    let id = ino_root(who.ino);
    let info = fs.subvol_info(id).map_err(errno)?;
    arg[..504].fill(0);
    put_u64(arg, 0, id);
    let n = info.name.len().min(255);
    arg[8..8 + n].copy_from_slice(&info.name[..n]);
    put_u64(arg, 264, info.parent_id);
    put_u64(arg, 272, info.dirid);
    put_u64(arg, 280, info.generation);
    put_u64(arg, 288, info.flags);
    arg[296..312].copy_from_slice(&info.uuid);
    arg[312..328].copy_from_slice(&info.parent_uuid);
    arg[328..344].copy_from_slice(&info.received_uuid);
    put_u64(arg, 344, info.ctransid);
    put_u64(arg, 352, info.otransid);
    put_u64(arg, 360, info.stransid);
    put_u64(arg, 368, info.rtransid);
    put_time(arg, 376, info.ctime);
    put_time(arg, 392, info.otime);
    put_time(arg, 408, info.stime);
    put_time(arg, 424, info.rtime);
    Ok(0)
}

/// `BTRFS_IOC_GET_SUBVOL_ROOTREF`: the subvolumes hanging in the file's
/// subvolume, from `min_treeid` on, 255 at a time (`EOVERFLOW` when more
/// are left; `min_treeid` then says where to go on).
fn get_subvol_rootref(fs: &mut Btrfs, arg: &mut [u8], who: Caller<'_>) -> Result<usize, i32> {
    const MAX: usize = 255;
    let root = ino_root(who.ino);
    let min = get_u64(arg, 0);
    let mut refs: Vec<(u64, u64)> = Vec::new();
    let mut more = None;
    fs.tree()
        .iter_from(ROOT_TREE, Key::new(root, ROOT_REF_KEY, min), |k, d| {
            if k.objectid != root || k.item_type != ROOT_REF_KEY {
                return Ok(false);
            }
            if refs.len() == MAX {
                more = Some(k.offset);
                return Ok(false);
            }
            refs.push((k.offset, if d.len() >= 8 { get_u64(d, 0) } else { 0 }));
            Ok(true)
        })
        .map_err(errno)?;
    arg[8..4096].fill(0);
    for (i, (tree, dirid)) in refs.iter().enumerate() {
        put_u64(arg, 8 + 16 * i, *tree);
        put_u64(arg, 16 + 16 * i, *dirid);
    }
    arg[8 + 16 * MAX] = refs.len() as u8;
    match more {
        Some(next) => {
            put_u64(arg, 0, next);
            Err(EOVERFLOW)
        }
        None => Ok(0),
    }
}

/// `BTRFS_IOC_INO_LOOKUP_USER`: the name of subvolume `treeid`, which
/// hangs in directory `dirid` of the file's subvolume, and that
/// directory's path from the file's subvolume root.
fn ino_lookup_user(fs: &mut Btrfs, arg: &mut [u8], who: Caller<'_>) -> Result<usize, i32> {
    const NAME_AT: usize = 16;
    const PATH_AT: usize = 16 + 256;
    let dirid = get_u64(arg, 0);
    let treeid = get_u64(arg, 8);
    let root = ino_root(who.ino);
    let info = fs.subvol_info(treeid).map_err(errno)?;
    if info.parent_id != root || info.dirid != dirid {
        return Err(ENOENT);
    }
    let path = fs
        .path_in_subvol(crate::fs::ino_handle(root, dirid))
        .map_err(errno)?;
    arg[NAME_AT..4096].fill(0);
    let n = info.name.len().min(255);
    arg[NAME_AT..NAME_AT + n].copy_from_slice(&info.name[..n]);
    let p = path.as_bytes();
    if p.len() >= 4096 - PATH_AT {
        return Err(ENAMETOOLONG);
    }
    arg[PATH_AT..PATH_AT + p.len()].copy_from_slice(p);
    Ok(0)
}
