//! `quotactl(2)` and `quotactl_fd(2)`: the disk quota of a mounted
//! filesystem, as Linux's `fs/quota/quota.c` hands it to the filesystem's
//! `quotactl_ops`.
//!
//! The VFS-style commands (`Q_QUOTAON` ... `Q_GETNEXTQUOTA`) and the XFS
//! ones (`Q_XGETQSTAT`, `Q_XSETQLIM`, ...) both end in one set of
//! operations, [`QuotaOps`], which a filesystem with quota implements (ext4
//! does, in `ext4_mount/quota.rs`); the XFS ones are translated here as
//! Linux translates them for every filesystem, so `xfs_quota -f` works on
//! ext4 too. Usage and limits are in bytes here, in 1 KiB blocks in
//! `struct if_dqblk`, in 512-byte blocks in `struct fs_disk_quota`.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::convert::TryInto;

use rcore_fs::vfs::{FileSystem, INode};

use crate::error::{LxError, LxResult};

pub const USRQUOTA: usize = 0;
pub const GRPQUOTA: usize = 1;
pub const PRJQUOTA: usize = 2;
pub const MAXQUOTAS: usize = 3;

pub const SUBCMDSHIFT: u32 = 8;
pub const SUBCMDMASK: u32 = 0xff;

pub const Q_SYNC: u32 = 0x80_0001;
pub const Q_QUOTAON: u32 = 0x80_0002;
pub const Q_QUOTAOFF: u32 = 0x80_0003;
pub const Q_GETFMT: u32 = 0x80_0004;
pub const Q_GETINFO: u32 = 0x80_0005;
pub const Q_SETINFO: u32 = 0x80_0006;
pub const Q_GETQUOTA: u32 = 0x80_0007;
pub const Q_SETQUOTA: u32 = 0x80_0008;
pub const Q_GETNEXTQUOTA: u32 = 0x80_0009;

const fn xqm(x: u32) -> u32 {
    ((b'X' as u32) << 8) + x
}
pub const Q_XQUOTAON: u32 = xqm(1);
pub const Q_XQUOTAOFF: u32 = xqm(2);
pub const Q_XGETQUOTA: u32 = xqm(3);
pub const Q_XSETQLIM: u32 = xqm(4);
pub const Q_XGETQSTAT: u32 = xqm(5);
pub const Q_XQUOTARM: u32 = xqm(6);
pub const Q_XQUOTASYNC: u32 = xqm(7);
pub const Q_XGETQSTATV: u32 = xqm(8);
pub const Q_XGETNEXTQUOTA: u32 = xqm(9);

// `struct qc_dqblk` field mask (`QC_*`).
pub const QC_INO_SOFT: u32 = 1 << 0;
pub const QC_INO_HARD: u32 = 1 << 1;
pub const QC_SPC_SOFT: u32 = 1 << 2;
pub const QC_SPC_HARD: u32 = 1 << 3;
pub const QC_RT_SPC_SOFT: u32 = 1 << 4;
pub const QC_RT_SPC_HARD: u32 = 1 << 5;
pub const QC_SPC_TIMER: u32 = 1 << 6;
pub const QC_INO_TIMER: u32 = 1 << 7;
pub const QC_RT_SPC_TIMER: u32 = 1 << 8;
pub const QC_SPC_WARNS: u32 = 1 << 9;
pub const QC_INO_WARNS: u32 = 1 << 10;
pub const QC_RT_SPC_WARNS: u32 = 1 << 11;
pub const QC_SPACE: u32 = 1 << 12;
pub const QC_INO_COUNT: u32 = 1 << 13;
pub const QC_RT_SPACE: u32 = 1 << 14;

// `struct if_dqblk.dqb_valid`.
const QIF_BLIMITS: u32 = 1;
const QIF_SPACE: u32 = 2;
const QIF_ILIMITS: u32 = 4;
const QIF_INODES: u32 = 8;
const QIF_BTIME: u32 = 16;
const QIF_ITIME: u32 = 32;
const QIF_ALL: u32 = 63;
// `struct if_dqinfo.dqi_valid`.
const IIF_BGRACE: u32 = 1;
const IIF_IGRACE: u32 = 2;
const IIF_FLAGS: u32 = 4;
const IIF_ALL: u32 = 7;
const DQF_ROOT_SQUASH: u32 = 1;
const DQF_SYS_FILE: u32 = 0x10000;

// XFS-style state flags (`FS_QUOTA_*`).
pub const FS_QUOTA_UDQ_ACCT: u32 = 1 << 0;
pub const FS_QUOTA_UDQ_ENFD: u32 = 1 << 1;
pub const FS_QUOTA_GDQ_ACCT: u32 = 1 << 2;
pub const FS_QUOTA_GDQ_ENFD: u32 = 1 << 3;
pub const FS_QUOTA_PDQ_ACCT: u32 = 1 << 4;
pub const FS_QUOTA_PDQ_ENFD: u32 = 1 << 5;
const FS_DQ_BIGTIME: u16 = 1 << 15;

/// The sizes of the structures each command reads or writes.
pub const IF_DQBLK_LEN: usize = 72;
pub const IF_DQINFO_LEN: usize = 24;
pub const FS_DISK_QUOTA_LEN: usize = 112;
pub const FS_QUOTA_STAT_LEN: usize = 80;
pub const FS_QUOTA_STATV_LEN: usize = 160;

/// One id's usage and limits (`struct qc_dqblk`), space in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QcDqblk {
    pub fieldmask: u32,
    pub spc_hardlimit: u64,
    pub spc_softlimit: u64,
    pub ino_hardlimit: u64,
    pub ino_softlimit: u64,
    pub space: u64,
    pub ino_count: u64,
    pub spc_timer: i64,
    pub ino_timer: i64,
}

/// One quota type while it is on (`struct qc_type_state`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TypeState {
    pub limits: bool,
    pub sysfile: bool,
    pub format: u32,
    pub ino: u64,
    pub blocks: u64,
    pub bgrace: u64,
    pub igrace: u64,
}

/// What a filesystem with quota does for `quotactl` (`struct quotactl_ops`).
pub trait QuotaOps: Send + Sync {
    /// The quota files are hidden (`dquot_quotactl_sysfile_ops`): quota is
    /// enabled and disabled, not turned on with a file.
    fn sysfile(&self) -> bool;
    /// `Q_QUOTAON` with the quota file `file`.
    fn quota_on(&self, t: usize, format: u32, file: &Arc<dyn INode>) -> LxResult<()>;
    fn quota_off(&self, t: usize) -> LxResult<()>;
    /// Limits on (`FS_QUOTA_*_ENFD` flags), for hidden files.
    fn quota_enable(&self, flags: u32) -> LxResult<()>;
    fn quota_disable(&self, flags: u32) -> LxResult<()>;
    fn quota_sync(&self) -> LxResult<()>;
    fn state(&self) -> [Option<TypeState>; MAXQUOTAS];
    fn set_info(&self, t: usize, bgrace: Option<u64>, igrace: Option<u64>) -> LxResult<()>;
    fn get(&self, t: usize, id: u32) -> LxResult<QcDqblk>;
    /// The first id from `id` on with quota: `ENOENT` if none.
    fn next_id(&self, t: usize, id: u32) -> LxResult<u32>;
    fn set(&self, t: usize, id: u32, d: &QcDqblk) -> LxResult<()>;
}

/// The quota operations of `fs`, if it has quota.
pub fn quota_ops_of(fs: &Arc<dyn FileSystem>) -> Option<Arc<dyn QuotaOps>> {
    let fs = super::flagged_fs::inner_fs(fs).unwrap_or_else(|| fs.clone());
    super::ext4_mount::ext4_quota_ops(&fs)
}

/// The filesystem mounted from the block device `dev` (`user_get_super`):
/// `ENOTBLK` for something else, `ENODEV` if nothing is.
pub fn filesystem_on_device(dev: &Arc<dyn INode>) -> LxResult<Arc<dyn FileSystem>> {
    let disk = super::block_mount::disk_name_of(dev).ok_or(LxError::ENOTBLK)?;
    super::mount_ops::mounted_from(&disk).ok_or(LxError::ENODEV)
}

/// `Q_SYNC` with no device: every filesystem with quota.
pub fn sync_all() {
    for fs in super::mount_ops::mounted_disks() {
        if let Some(ops) = quota_ops_of(&fs) {
            let _ = ops.quota_sync();
        }
    }
}

/// Who calls, for `check_quotactl_permission`.
pub struct Caller<'a> {
    pub euid: u32,
    pub in_egroup: &'a dyn Fn(u32) -> bool,
    pub sys_admin: bool,
}

/// `quotactl_cmd_write`: a command that changes something.
pub fn cmd_writes(cmd: u32) -> bool {
    !matches!(
        cmd,
        Q_GETFMT
            | Q_GETINFO
            | Q_SYNC
            | Q_XGETQSTAT
            | Q_XGETQSTATV
            | Q_XGETQUOTA
            | Q_XGETNEXTQUOTA
            | Q_XQUOTASYNC
    )
}

fn enforce_flag(t: usize) -> u32 {
    [FS_QUOTA_UDQ_ENFD, FS_QUOTA_GDQ_ENFD, FS_QUOTA_PDQ_ENFD][t]
}

fn stoqb(space: u64) -> u64 {
    space.div_ceil(1024)
}

fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn get64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn get32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn get16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}

/// `struct if_dqblk` (with `dqb_id` past it for `if_nextdqblk`).
fn to_if_dqblk(d: &QcDqblk, id: Option<u32>) -> Vec<u8> {
    let mut b = vec![0u8; IF_DQBLK_LEN];
    put64(&mut b, 0, stoqb(d.spc_hardlimit));
    put64(&mut b, 8, stoqb(d.spc_softlimit));
    put64(&mut b, 16, d.space);
    put64(&mut b, 24, d.ino_hardlimit);
    put64(&mut b, 32, d.ino_softlimit);
    put64(&mut b, 40, d.ino_count);
    put64(&mut b, 48, d.spc_timer as u64);
    put64(&mut b, 56, d.ino_timer as u64);
    put32(&mut b, 64, QIF_ALL);
    if let Some(id) = id {
        put32(&mut b, 68, id);
    }
    b
}

fn from_if_dqblk(b: &[u8]) -> QcDqblk {
    let valid = get32(b, 64);
    let mut m = 0;
    if valid & QIF_BLIMITS != 0 {
        m |= QC_SPC_SOFT | QC_SPC_HARD;
    }
    if valid & QIF_SPACE != 0 {
        m |= QC_SPACE;
    }
    if valid & QIF_ILIMITS != 0 {
        m |= QC_INO_SOFT | QC_INO_HARD;
    }
    if valid & QIF_INODES != 0 {
        m |= QC_INO_COUNT;
    }
    if valid & QIF_BTIME != 0 {
        m |= QC_SPC_TIMER;
    }
    if valid & QIF_ITIME != 0 {
        m |= QC_INO_TIMER;
    }
    QcDqblk {
        fieldmask: m,
        spc_hardlimit: get64(b, 0) << 10,
        spc_softlimit: get64(b, 8) << 10,
        space: get64(b, 16),
        ino_hardlimit: get64(b, 24),
        ino_softlimit: get64(b, 32),
        ino_count: get64(b, 40),
        spc_timer: get64(b, 48) as i64,
        ino_timer: get64(b, 56) as i64,
    }
}

/// `struct fs_disk_quota` (`copy_to_xfs_dqblk`).
fn to_xfs_dqblk(d: &QcDqblk, t: usize, id: u32) -> Vec<u8> {
    let btobb = |s: u64| s.div_ceil(512);
    let big = |x: i64| x > i32::MAX as i64 || x < i32::MIN as i64;
    let mut b = vec![0u8; FS_DISK_QUOTA_LEN];
    let bigtime = big(d.ino_timer) || big(d.spc_timer);
    b[0] = 1; // FS_DQUOT_VERSION
    b[1] = match t {
        USRQUOTA => 1,
        PRJQUOTA => 2,
        _ => 4,
    };
    if bigtime {
        put16(&mut b, 2, FS_DQ_BIGTIME);
    }
    put32(&mut b, 4, id);
    put64(&mut b, 8, btobb(d.spc_hardlimit));
    put64(&mut b, 16, btobb(d.spc_softlimit));
    put64(&mut b, 24, d.ino_hardlimit);
    put64(&mut b, 32, d.ino_softlimit);
    put64(&mut b, 40, btobb(d.space));
    put64(&mut b, 48, d.ino_count);
    put32(&mut b, 56, d.ino_timer as u32);
    put32(&mut b, 60, d.spc_timer as u32);
    if bigtime {
        b[68] = (d.ino_timer >> 32) as u8;
        b[69] = (d.spc_timer >> 32) as u8;
    }
    b
}

fn from_xfs_dqblk(b: &[u8]) -> (QcDqblk, u32) {
    let fm = get16(b, 2) as u32;
    let timer = |lo: usize, hi: usize| {
        let lo = get32(b, lo) as i32;
        if fm & FS_DQ_BIGTIME as u32 != 0 {
            (lo as u32) as i64 | ((b[hi] as i8 as i64) << 32)
        } else {
            lo as i64
        }
    };
    // The FS_DQ_* bits are the QC_* ones, the big-time flag aside.
    let mut m = 0;
    for bit in [
        QC_INO_SOFT,
        QC_INO_HARD,
        QC_SPC_SOFT,
        QC_SPC_HARD,
        QC_RT_SPC_SOFT,
        QC_RT_SPC_HARD,
        QC_SPC_TIMER,
        QC_INO_TIMER,
        QC_RT_SPC_TIMER,
        QC_SPC_WARNS,
        QC_INO_WARNS,
        QC_RT_SPC_WARNS,
        QC_SPACE,
        QC_INO_COUNT,
        QC_RT_SPACE,
    ] {
        if fm & bit != 0 {
            m |= bit;
        }
    }
    let d = QcDqblk {
        fieldmask: m,
        spc_hardlimit: get64(b, 8) << 9,
        spc_softlimit: get64(b, 16) << 9,
        ino_hardlimit: get64(b, 24),
        ino_softlimit: get64(b, 32),
        space: get64(b, 40) << 9,
        ino_count: get64(b, 48),
        ino_timer: timer(56, 68),
        spc_timer: timer(60, 69),
    };
    (d, fm)
}

fn state_flags(s: &[Option<TypeState>; MAXQUOTAS]) -> u32 {
    let mut f = 0;
    for (t, st) in s.iter().enumerate() {
        if let Some(st) = st {
            f |= enforce_flag(t) >> 1;
            if st.limits {
                f |= enforce_flag(t);
            }
        }
    }
    f
}

/// One quotactl command `cmd` of type `t` on `ops`. `input(n)` reads the
/// `n` bytes the command takes from the caller; what it gives back is what
/// goes to the caller's buffer. `file` is `Q_QUOTAON`'s quota file, as the
/// path lookup found it.
pub fn do_quotactl(
    ops: &dyn QuotaOps,
    who: &Caller<'_>,
    t: usize,
    cmd: u32,
    id: u32,
    input: &dyn Fn(usize) -> LxResult<Vec<u8>>,
    file: Option<LxResult<Arc<dyn INode>>>,
) -> LxResult<Vec<u8>> {
    if t >= MAXQUOTAS {
        return Err(LxError::EINVAL);
    }
    // `check_quotactl_permission`.
    match cmd {
        Q_GETFMT | Q_SYNC | Q_GETINFO | Q_XGETQSTAT | Q_XGETQSTATV | Q_XQUOTASYNC => {}
        Q_GETQUOTA | Q_XGETQUOTA
            if (t == USRQUOTA && who.euid == id) || (t == GRPQUOTA && (who.in_egroup)(id)) => {}
        _ if !who.sys_admin => return Err(LxError::EPERM),
        _ => {}
    }
    let state = ops.state();
    let active = |t: usize| state[t].is_some();
    match cmd {
        Q_QUOTAON => {
            if ops.sysfile() {
                return ops.quota_enable(enforce_flag(t)).map(|_| Vec::new());
            }
            let file = file.unwrap_or(Err(LxError::EFAULT))?;
            ops.quota_on(t, id, &file)?;
            Ok(Vec::new())
        }
        Q_QUOTAOFF => {
            if ops.sysfile() {
                ops.quota_disable(enforce_flag(t))?;
            } else {
                ops.quota_off(t)?;
            }
            Ok(Vec::new())
        }
        Q_GETFMT => {
            let st = state[t].ok_or(LxError::ESRCH)?;
            Ok(st.format.to_le_bytes().to_vec())
        }
        Q_GETINFO => {
            let st = state[t].ok_or(LxError::ESRCH)?;
            let mut b = vec![0u8; IF_DQINFO_LEN];
            put64(&mut b, 0, st.bgrace);
            put64(&mut b, 8, st.igrace);
            put32(&mut b, 16, if st.sysfile { DQF_SYS_FILE } else { 0 });
            put32(&mut b, 20, IIF_ALL);
            Ok(b)
        }
        Q_SETINFO => {
            let b = input(IF_DQINFO_LEN)?;
            let valid = get32(&b, 20);
            if valid & !IIF_ALL != 0 {
                return Err(LxError::EINVAL);
            }
            let flags = get32(&b, 16);
            if valid & IIF_FLAGS != 0 && flags & !DQF_ROOT_SQUASH != 0 {
                return Err(LxError::EINVAL);
            }
            if !active(t) {
                return Err(LxError::ESRCH);
            }
            // Root squash is for the old format only (`dquot_set_dqinfo`).
            if valid & IIF_FLAGS != 0 && flags & DQF_ROOT_SQUASH != 0 {
                return Err(LxError::EINVAL);
            }
            let bgrace = (valid & IIF_BGRACE != 0).then(|| get64(&b, 0));
            let igrace = (valid & IIF_IGRACE != 0).then(|| get64(&b, 8));
            ops.set_info(t, bgrace, igrace)?;
            Ok(Vec::new())
        }
        Q_GETQUOTA => {
            if !active(t) {
                return Err(LxError::ESRCH);
            }
            Ok(to_if_dqblk(&ops.get(t, id)?, None))
        }
        Q_GETNEXTQUOTA => {
            if !active(t) {
                return Err(LxError::ESRCH);
            }
            let next = ops.next_id(t, id)?;
            Ok(to_if_dqblk(&ops.get(t, next)?, Some(next)))
        }
        Q_SETQUOTA => {
            let d = from_if_dqblk(&input(IF_DQBLK_LEN)?);
            if !active(t) {
                return Err(LxError::ESRCH);
            }
            ops.set(t, id, &d)?;
            Ok(Vec::new())
        }
        Q_SYNC => {
            ops.quota_sync()?;
            Ok(Vec::new())
        }
        Q_XQUOTAON | Q_XQUOTAOFF => {
            let flags = get32(&input(4)?, 0);
            if !ops.sysfile() {
                return Err(LxError::ENOSYS);
            }
            if cmd == Q_XQUOTAON {
                ops.quota_enable(flags)?;
            } else {
                ops.quota_disable(flags)?;
            }
            Ok(Vec::new())
        }
        Q_XQUOTARM => {
            input(4)?;
            Err(LxError::ENOSYS)
        }
        Q_XGETQSTAT => {
            let flags = state_flags(&state);
            if flags == 0 {
                return Err(LxError::ENOSYS);
            }
            let mut b = vec![0u8; FS_QUOTA_STAT_LEN];
            b[0] = 1;
            put16(&mut b, 2, flags as u16);
            for (q, at) in [(USRQUOTA, 8), (GRPQUOTA, 32)] {
                if let Some(st) = state[q] {
                    put64(&mut b, at, st.ino);
                    put64(&mut b, at + 8, st.blocks);
                    put32(&mut b, at + 16, 1);
                }
            }
            // No group quota: the project file is told there.
            if state[GRPQUOTA].is_none() {
                if let Some(st) = state[PRJQUOTA] {
                    put64(&mut b, 32, st.ino);
                    put64(&mut b, 40, st.blocks);
                    put32(&mut b, 48, 1);
                }
            }
            let st = state[t].unwrap_or_default();
            put32(&mut b, 60, st.bgrace as u32);
            put32(&mut b, 64, st.igrace as u32);
            Ok(b)
        }
        Q_XGETQSTATV => {
            if input(1)?[0] != 1 {
                return Err(LxError::EINVAL);
            }
            let flags = state_flags(&state);
            if flags == 0 {
                return Err(LxError::ENOSYS);
            }
            let mut b = vec![0u8; FS_QUOTA_STATV_LEN];
            b[0] = 1;
            put16(&mut b, 2, flags as u16);
            for (q, at) in [(USRQUOTA, 8), (GRPQUOTA, 32), (PRJQUOTA, 56)] {
                if let Some(st) = state[q] {
                    put64(&mut b, at, st.ino);
                    put64(&mut b, at + 8, st.blocks);
                    put32(&mut b, at + 16, 1);
                }
            }
            let st = state[t].unwrap_or_default();
            put32(&mut b, 80, st.bgrace as u32);
            put32(&mut b, 84, st.igrace as u32);
            Ok(b)
        }
        Q_XSETQLIM => {
            let (mut d, fm) = from_xfs_dqblk(&input(FS_DISK_QUOTA_LEN)?);
            if !active(t) {
                return Err(LxError::ESRCH);
            }
            // Id 0's timers are the grace times of all (`quota_setxquota`).
            let timers = QC_SPC_TIMER | QC_INO_TIMER | QC_RT_SPC_TIMER;
            let warns = QC_SPC_WARNS | QC_INO_WARNS | QC_RT_SPC_WARNS;
            if id == 0 && d.fieldmask & (timers | warns) != 0 {
                if d.fieldmask & (warns | QC_RT_SPC_TIMER) != 0 {
                    return Err(LxError::EINVAL);
                }
                let b = (d.fieldmask & QC_SPC_TIMER != 0).then_some(d.spc_timer as u64);
                let i = (d.fieldmask & QC_INO_TIMER != 0).then_some(d.ino_timer as u64);
                ops.set_info(t, b, i)?;
                d.fieldmask &= !(timers | warns);
            }
            let _ = fm;
            ops.set(t, id, &d)?;
            Ok(Vec::new())
        }
        Q_XGETQUOTA => {
            if !active(t) {
                return Err(LxError::ESRCH);
            }
            Ok(to_xfs_dqblk(&ops.get(t, id)?, t, id))
        }
        Q_XGETNEXTQUOTA => {
            if !active(t) {
                return Err(LxError::ESRCH);
            }
            let next = ops.next_id(t, id)?;
            Ok(to_xfs_dqblk(&ops.get(t, next)?, t, next))
        }
        Q_XQUOTASYNC => Ok(Vec::new()),
        _ => Err(LxError::EINVAL),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lock::Mutex;

    /// A filesystem with quota held in memory, as the generic code sees it.
    #[derive(Default)]
    struct Mem {
        on: Mutex<[bool; MAXQUOTAS]>,
        limits: Mutex<[bool; MAXQUOTAS]>,
        set: Mutex<Vec<(usize, u32, QcDqblk)>>,
        info: Mutex<Vec<(usize, Option<u64>, Option<u64>)>>,
    }

    impl QuotaOps for Mem {
        fn sysfile(&self) -> bool {
            true
        }
        fn quota_on(&self, _: usize, _: u32, _: &Arc<dyn INode>) -> LxResult<()> {
            unreachable!()
        }
        fn quota_off(&self, _: usize) -> LxResult<()> {
            unreachable!()
        }
        fn quota_enable(&self, flags: u32) -> LxResult<()> {
            for t in 0..MAXQUOTAS {
                if flags & enforce_flag(t) != 0 {
                    self.limits.lock()[t] = true;
                }
            }
            Ok(())
        }
        fn quota_disable(&self, _: u32) -> LxResult<()> {
            Ok(())
        }
        fn quota_sync(&self) -> LxResult<()> {
            Ok(())
        }
        fn state(&self) -> [Option<TypeState>; MAXQUOTAS] {
            let on = *self.on.lock();
            let lim = *self.limits.lock();
            core::array::from_fn(|t| {
                on[t].then_some(TypeState {
                    limits: lim[t],
                    sysfile: true,
                    format: 4,
                    ino: 3 + t as u64,
                    blocks: 8,
                    bgrace: 604800,
                    igrace: 3600,
                })
            })
        }
        fn set_info(&self, t: usize, b: Option<u64>, i: Option<u64>) -> LxResult<()> {
            self.info.lock().push((t, b, i));
            Ok(())
        }
        fn get(&self, _: usize, id: u32) -> LxResult<QcDqblk> {
            Ok(QcDqblk {
                spc_hardlimit: 1025,
                space: 4096 * id as u64,
                ino_count: 2,
                spc_timer: 1 << 33,
                ..Default::default()
            })
        }
        fn next_id(&self, _: usize, id: u32) -> LxResult<u32> {
            if id <= 7 {
                Ok(7)
            } else {
                Err(LxError::ENOENT)
            }
        }
        fn set(&self, t: usize, id: u32, d: &QcDqblk) -> LxResult<()> {
            self.set.lock().push((t, id, *d));
            Ok(())
        }
    }

    fn admin() -> Caller<'static> {
        Caller {
            euid: 0,
            in_egroup: &|_| false,
            sys_admin: true,
        }
    }

    fn no_input(_: usize) -> LxResult<Vec<u8>> {
        Err(LxError::EFAULT)
    }

    #[test]
    fn a_type_that_is_off_is_esrch_and_one_that_is_on_says_its_format() {
        let m = Mem::default();
        let who = admin();
        assert_eq!(
            do_quotactl(&m, &who, USRQUOTA, Q_GETFMT, 0, &no_input, None).err(),
            Some(LxError::ESRCH)
        );
        assert_eq!(
            do_quotactl(&m, &who, GRPQUOTA, Q_GETINFO, 0, &no_input, None).err(),
            Some(LxError::ESRCH)
        );
        m.on.lock()[USRQUOTA] = true;
        let f = do_quotactl(&m, &who, USRQUOTA, Q_GETFMT, 0, &no_input, None).unwrap();
        assert_eq!(f, 4u32.to_le_bytes());
        let i = do_quotactl(&m, &who, USRQUOTA, Q_GETINFO, 0, &no_input, None).unwrap();
        assert_eq!((get64(&i, 0), get64(&i, 8)), (604800, 3600));
        assert_eq!(get32(&i, 16), DQF_SYS_FILE);
        assert_eq!(
            do_quotactl(&m, &who, 3, Q_GETFMT, 0, &no_input, None).err(),
            Some(LxError::EINVAL)
        );
    }

    #[test]
    fn only_an_admin_changes_and_anyone_reads_their_own() {
        let m = Mem::default();
        m.on.lock()[USRQUOTA] = true;
        m.on.lock()[GRPQUOTA] = true;
        let user = Caller {
            euid: 1000,
            in_egroup: &|g| g == 50,
            sys_admin: false,
        };
        assert!(do_quotactl(&m, &user, USRQUOTA, Q_GETQUOTA, 1000, &no_input, None).is_ok());
        assert!(do_quotactl(&m, &user, GRPQUOTA, Q_GETQUOTA, 50, &no_input, None).is_ok());
        assert_eq!(
            do_quotactl(&m, &user, USRQUOTA, Q_GETQUOTA, 0, &no_input, None).err(),
            Some(LxError::EPERM)
        );
        let input = |_: usize| Ok(vec![0u8; IF_DQBLK_LEN]);
        assert_eq!(
            do_quotactl(&m, &user, USRQUOTA, Q_SETQUOTA, 1000, &input, None).err(),
            Some(LxError::EPERM)
        );
        assert!(do_quotactl(&m, &user, USRQUOTA, Q_SYNC, 0, &no_input, None).is_ok());
    }

    #[test]
    fn if_dqblk_is_in_kib_blocks_and_fs_disk_quota_in_sectors() {
        let m = Mem::default();
        m.on.lock()[PRJQUOTA] = true;
        let who = admin();
        let b = do_quotactl(&m, &who, PRJQUOTA, Q_GETQUOTA, 3, &no_input, None).unwrap();
        assert_eq!(b.len(), IF_DQBLK_LEN);
        // 1025 bytes is two 1 KiB blocks; usage stays in bytes.
        assert_eq!(
            (get64(&b, 0), get64(&b, 16), get32(&b, 64)),
            (2, 3 * 4096, QIF_ALL)
        );
        let x = do_quotactl(&m, &who, PRJQUOTA, Q_XGETNEXTQUOTA, 1, &no_input, None).unwrap();
        assert_eq!(x.len(), FS_DISK_QUOTA_LEN);
        assert_eq!((x[0], x[1], get32(&x, 4)), (1, 2, 7));
        assert_eq!((get64(&x, 8), get64(&x, 40)), (3, 7 * 8));
        // A timer past 2038 is said in the big-time fields.
        assert_eq!(get16(&x, 2), FS_DQ_BIGTIME);
        assert_eq!(x[69], 2);
        assert_eq!(
            do_quotactl(&m, &who, PRJQUOTA, Q_GETNEXTQUOTA, 8, &no_input, None).err(),
            Some(LxError::ENOENT)
        );
        let n = do_quotactl(&m, &who, PRJQUOTA, Q_GETNEXTQUOTA, 0, &no_input, None).unwrap();
        assert_eq!(get32(&n, 68), 7);
    }

    #[test]
    fn setting_limits_reads_the_valid_bits() {
        let m = Mem::default();
        m.on.lock()[USRQUOTA] = true;
        let who = admin();
        let input = |_: usize| {
            let mut b = vec![0u8; IF_DQBLK_LEN];
            put64(&mut b, 0, 100);
            put64(&mut b, 24, 9);
            put32(&mut b, 64, QIF_BLIMITS);
            Ok(b)
        };
        do_quotactl(&m, &who, USRQUOTA, Q_SETQUOTA, 5, &input, None).unwrap();
        let (t, id, d) = m.set.lock()[0];
        assert_eq!((t, id), (USRQUOTA, 5));
        assert_eq!(d.fieldmask, QC_SPC_SOFT | QC_SPC_HARD);
        assert_eq!(d.spc_hardlimit, 100 << 10);
        // xfs_quota's grace times go on id 0's timers.
        let xin = |_: usize| {
            let mut b = vec![0u8; FS_DISK_QUOTA_LEN];
            put16(&mut b, 2, (QC_SPC_TIMER | QC_SPC_HARD) as u16);
            put32(&mut b, 60, 120);
            put64(&mut b, 8, 16);
            Ok(b)
        };
        do_quotactl(&m, &who, USRQUOTA, Q_XSETQLIM, 0, &xin, None).unwrap();
        assert_eq!(m.info.lock()[0], (USRQUOTA, Some(120), None));
        let (_, _, d) = m.set.lock()[1];
        assert_eq!((d.fieldmask, d.spc_hardlimit), (QC_SPC_HARD, 16 << 9));
    }

    #[test]
    fn xfs_state_says_accounting_and_enforcement() {
        let m = Mem::default();
        let who = admin();
        assert_eq!(
            do_quotactl(&m, &who, USRQUOTA, Q_XGETQSTAT, 0, &no_input, None).err(),
            Some(LxError::ENOSYS)
        );
        m.on.lock()[USRQUOTA] = true;
        m.on.lock()[PRJQUOTA] = true;
        let on = |_: usize| Ok(FS_QUOTA_UDQ_ENFD.to_le_bytes().to_vec());
        do_quotactl(&m, &who, USRQUOTA, Q_XQUOTAON, 0, &on, None).unwrap();
        let s = do_quotactl(&m, &who, USRQUOTA, Q_XGETQSTAT, 0, &no_input, None).unwrap();
        assert_eq!(s.len(), FS_QUOTA_STAT_LEN);
        let want = FS_QUOTA_UDQ_ACCT | FS_QUOTA_UDQ_ENFD | FS_QUOTA_PDQ_ACCT;
        assert_eq!(get16(&s, 2) as u32, want);
        // The project file stands in the group slot when there is no group.
        assert_eq!((get64(&s, 8), get64(&s, 32)), (3, 5));
        let v = do_quotactl(&m, &who, USRQUOTA, Q_XGETQSTATV, 0, &|_| Ok(vec![1]), None).unwrap();
        assert_eq!((v.len(), get64(&v, 56)), (FS_QUOTA_STATV_LEN, 5));
    }
}
