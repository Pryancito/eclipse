//! Disk quota of a kernel-mounted ext4: its mount options and what
//! `quotactl` asks of it (`ext4_qctl_operations`, or
//! `dquot_quotactl_sysfile_ops` on a volume with hidden quota files). The
//! files and the counting are the volume code's (`vendor/ext4-rs`,
//! `quota.rs`).

use alloc::sync::Arc;
use core::sync::atomic::Ordering;

use ext4::quota::{Dqblk, MAXQUOTAS};
use rcore_fs::vfs::{FileSystem, INode};

use super::{Ext4MountFs, Ext4MountINode};
use crate::error::{LxError, LxResult};
use crate::fs::quota::{
    QcDqblk, QuotaOps, TypeState, FS_QUOTA_GDQ_ACCT, FS_QUOTA_PDQ_ACCT, FS_QUOTA_UDQ_ACCT,
};
use crate::process::ProcessExt;

/// The mount's quota options (`EXT4_MOUNT_QUOTA` and the per-type ones).
pub(super) const OPT_QUOTA: u8 = 1;
const OPT_TYPE: [u8; MAXQUOTAS] = [2, 4, 8];

/// Whether the caller may pass quota limits (`capable(CAP_SYS_RESOURCE)`):
/// asked by the volume code at each check.
pub(super) fn may_pass_limits() -> bool {
    let Some(arc) = kernel_hal::thread::get_current_thread() else {
        return true;
    };
    let Ok(thread) = arc.downcast::<zircon_object::task::Thread>() else {
        return true;
    };
    let proc = thread.proc();
    match proc.try_linux() {
        Some(lp) => lp.capable(crate::process::CAP_SYS_RESOURCE),
        None => true,
    }
}

/// Whether the caller may take the blocks the volume keeps back
/// (`ext4_has_free_clusters`): it is `resuid`, acts as group `resgid`, or
/// has `CAP_SYS_RESOURCE`.
pub(super) fn may_use_reserve(resuid: u32, resgid: u32) -> bool {
    let Some(arc) = kernel_hal::thread::get_current_thread() else {
        return true;
    };
    let Ok(thread) = arc.downcast::<zircon_object::task::Thread>() else {
        return true;
    };
    let proc = thread.proc();
    match proc.try_linux() {
        Some(lp) => {
            lp.fsuid() == resuid
                || lp.in_group(resgid)
                || lp.capable(crate::process::CAP_SYS_RESOURCE)
        }
        None => true,
    }
}

fn err(e: ext4::Error) -> LxError {
    LxError::from_errno(e.errno())
}

/// `usrquota`, `grpquota`, `prjquota`, `quota`, `noquota` and the
/// journaled-quota names of `mount(2)`'s `data`. On a volume with hidden
/// quota files a type's option turns its limits on (`ext4_enable_quotas`).
pub(crate) fn apply_mount_options(fs: &Arc<dyn FileSystem>, data: &str) -> LxResult<()> {
    let Some(e) = fs
        .as_any_ref()
        .and_then(|a| a.downcast_ref::<Ext4MountFs>())
    else {
        return Ok(());
    };
    let mut opts = 0u8;
    let mut df = None;
    for w in data.split(',').map(str::trim) {
        let key = w.split('=').next().unwrap_or("");
        match key {
            // What `statfs` counts: every block, or less the metadata.
            "minixdf" => df = Some(true),
            "bsddf" => df = Some(false),
            "usrquota" | "quota" => opts |= OPT_QUOTA | OPT_TYPE[0],
            "grpquota" => opts |= OPT_QUOTA | OPT_TYPE[1],
            "prjquota" => opts |= OPT_QUOTA | OPT_TYPE[2],
            "usrjquota" | "grpjquota" | "jqfmt" => opts |= OPT_QUOTA,
            "noquota" => opts = 0,
            _ => {}
        }
    }
    if let Some(minix) = df {
        e.locked().set_minixdf(minix);
    }
    if opts == 0 {
        return Ok(());
    }
    let mut v = e.locked();
    if opts & OPT_TYPE[2] != 0 && !v.has_project_feature() {
        // "Project quota feature not enabled. Cannot enable project quota
        // enforcement."
        return Err(LxError::EINVAL);
    }
    e.quota_opts.fetch_or(opts, Ordering::Relaxed);
    if v.has_quota_feature() {
        for (t, bit) in OPT_TYPE.iter().enumerate() {
            if opts & bit != 0 && v.quota_state(t).is_some_and(|s| !s.limits) {
                v.quota_enforce(t, true).map_err(err)?;
            }
        }
    }
    Ok(())
}

/// The quota words of a mount line, kept by a remount that names none (a
/// remount keeps the volume's options: `ext4_reconfigure`).
pub(crate) fn kept_quota_words(old_line: &str, data: &str) -> Option<alloc::string::String> {
    let is_quota = |w: &str| {
        matches!(
            w.split('=').next().unwrap_or(""),
            "usrquota"
                | "grpquota"
                | "prjquota"
                | "quota"
                | "noquota"
                | "usrjquota"
                | "grpjquota"
                | "jqfmt"
        )
    };
    if data.split(',').any(|w| is_quota(w.trim())) {
        return None;
    }
    let kept: alloc::vec::Vec<&str> = old_line.split(',').filter(|w| is_quota(w)).collect();
    if kept.is_empty() {
        return None;
    }
    let mut out = alloc::string::String::from(data);
    for w in kept {
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(w);
    }
    Some(out)
}

/// The quota of `fs`, if it is a kernel-mounted ext4.
pub(crate) fn ext4_quota_ops(fs: &Arc<dyn FileSystem>) -> Option<Arc<dyn QuotaOps>> {
    let e = fs.as_any_ref()?.downcast_ref::<Ext4MountFs>()?;
    Some(Arc::new(Ext4Quota(e.arc())))
}

struct Ext4Quota(Arc<Ext4MountFs>);

const ACCT: u32 = FS_QUOTA_UDQ_ACCT | FS_QUOTA_GDQ_ACCT | FS_QUOTA_PDQ_ACCT;

fn enforce_bit(t: usize) -> u32 {
    (FS_QUOTA_UDQ_ACCT << 1) << (2 * t)
}

impl QuotaOps for Ext4Quota {
    fn sysfile(&self) -> bool {
        self.0.locked().has_quota_feature()
    }

    /// `ext4_quota_on`.
    fn quota_on(&self, t: usize, format: u32, file: &Arc<dyn INode>) -> LxResult<()> {
        if self.0.quota_opts.load(Ordering::Relaxed) & OPT_QUOTA == 0 {
            return Err(LxError::EINVAL);
        }
        let node = file
            .downcast_ref::<Ext4MountINode>()
            .filter(|n| Arc::ptr_eq(&n.fs, &self.0))
            .ok_or(LxError::EXDEV)?;
        let mut v = self.0.locked();
        v.quota_on(t, node.ino, format).map_err(err)
    }

    fn quota_off(&self, t: usize) -> LxResult<()> {
        self.0.locked().quota_off(t).map_err(err)
    }

    /// `dquot_quota_enable`.
    fn quota_enable(&self, flags: u32) -> LxResult<()> {
        let flags = flags & !ACCT;
        if flags == 0 {
            return Err(LxError::EINVAL);
        }
        let mut v = self.0.locked();
        for t in 0..MAXQUOTAS {
            if flags & enforce_bit(t) == 0 {
                continue;
            }
            match v.quota_state(t) {
                None => return Err(LxError::EINVAL),
                Some(s) if s.limits => return Err(LxError::EEXIST),
                Some(_) => v.quota_enforce(t, true).map_err(err)?,
            }
        }
        Ok(())
    }

    /// `dquot_quota_disable`.
    fn quota_disable(&self, flags: u32) -> LxResult<()> {
        if flags & ACCT != 0 {
            return Err(LxError::EOPNOTSUPP);
        }
        let mut v = self.0.locked();
        let on: alloc::vec::Vec<usize> = (0..MAXQUOTAS)
            .filter(|&t| flags & enforce_bit(t) != 0)
            .filter(|&t| v.quota_state(t).is_some_and(|s| s.limits))
            .collect();
        if on.is_empty() {
            return Err(LxError::EEXIST);
        }
        for t in on {
            v.quota_enforce(t, false).map_err(err)?;
        }
        Ok(())
    }

    fn quota_sync(&self) -> LxResult<()> {
        self.0.locked().sync().map_err(err)
    }

    fn state(&self) -> [Option<TypeState>; MAXQUOTAS] {
        let mut v = self.0.locked();
        core::array::from_fn(|t| {
            v.quota_state(t).map(|s| TypeState {
                limits: s.limits,
                sysfile: s.sysfile,
                format: s.format,
                ino: s.ino,
                blocks: s.blocks,
                bgrace: s.bgrace,
                igrace: s.igrace,
            })
        })
    }

    fn set_info(&self, t: usize, bgrace: Option<u64>, igrace: Option<u64>) -> LxResult<()> {
        self.0
            .locked()
            .quota_set_grace(t, bgrace, igrace)
            .map_err(err)
    }

    fn get(&self, t: usize, id: u32) -> LxResult<QcDqblk> {
        let d = self.0.locked().quota_get(t, id).map_err(err)?;
        Ok(QcDqblk {
            fieldmask: 0,
            spc_hardlimit: d.bhardlimit,
            spc_softlimit: d.bsoftlimit,
            ino_hardlimit: d.ihardlimit,
            ino_softlimit: d.isoftlimit,
            space: d.curspace,
            ino_count: d.curinodes,
            spc_timer: d.btime,
            ino_timer: d.itime,
        })
    }

    fn next_id(&self, t: usize, id: u32) -> LxResult<u32> {
        self.0
            .locked()
            .quota_next_id(t, id)
            .map_err(err)?
            .ok_or(LxError::ENOENT)
    }

    fn set(&self, t: usize, id: u32, d: &QcDqblk) -> LxResult<()> {
        let new = Dqblk {
            bhardlimit: d.spc_hardlimit,
            bsoftlimit: d.spc_softlimit,
            curspace: d.space,
            ihardlimit: d.ino_hardlimit,
            isoftlimit: d.ino_softlimit,
            curinodes: d.ino_count,
            btime: d.spc_timer,
            itime: d.ino_timer,
        };
        // The QC_* bits are the volume code's.
        self.0
            .locked()
            .quota_set(t, id, d.fieldmask, &new)
            .map_err(err)
    }
}

/// `fallocate(2)` of `[offset, offset + len)` on an ext4 file mapped by
/// indirect blocks (a volume without extents): its blocks are zeroed
/// instead of unwritten, so none may be kept past the end
/// (`FALLOC_FL_KEEP_SIZE`): `EOPNOTSUPP`, as Linux answers any fallocate
/// there. Other files, any filesystem's: `Ok`.
pub fn ext4_fallocate_check(
    inode: &Arc<dyn INode>,
    offset: u64,
    len: u64,
    keep_size: bool,
) -> LxResult<()> {
    let Some(node) = inode.downcast_ref::<Ext4MountINode>() else {
        return Ok(());
    };
    let mut fs = node.lock()?;
    if keep_size && fs.is_indirect(node.ino).map_err(err)? {
        let size = fs.stat(node.ino).map_err(err)?.size;
        if offset.saturating_add(len) > size {
            return Err(LxError::EOPNOTSUPP);
        }
    }
    Ok(())
}

/// Whether `inode` is a file of a mounted ext4.
pub fn is_ext4_inode(inode: &Arc<dyn INode>) -> bool {
    inode.downcast_ref::<Ext4MountINode>().is_some()
}

/// `FALLOC_FL_ZERO_RANGE` on an ext4 file: whole blocks of the range
/// become unwritten (FIEMAP says so, ext4/001), the ends are zeroed. The
/// file was already grown by the caller where it grows. `None` when
/// `file` is not ext4's.
pub fn ext4_zero_range(file: &crate::fs::File, offset: u64, len: u64) -> Option<LxResult<()>> {
    let inode = file.inode();
    let node = inode.downcast_ref::<Ext4MountINode>()?;
    use crate::fs::file::{cache_flush, cache_reload};
    Some((|| {
        cache_flush(&inode, offset as usize, len as usize);
        node.lock()?
            .zero_range(node.ino, offset, len, true)
            .map_err(err)?;
        cache_reload(&inode, offset as usize, len as usize);
        Ok(())
    })())
}

/// `EXT4_IOC_RESIZE_FS`: the volume of `inode` grows to `new_blocks`
/// blocks while mounted (`resize2fs` of a mounted ext4). `None` when
/// `inode` is not ext4's.
pub fn ext4_resize_fs(inode: &Arc<dyn INode>, new_blocks: u64) -> Option<LxResult<()>> {
    let node = inode.downcast_ref::<Ext4MountINode>()?;
    let mut fs = match node.lock() {
        Ok(fs) => fs,
        Err(e) => return Some(Err(e.into())),
    };
    Some(fs.grow(new_blocks).map_err(|e| match e {
        ext4::Error::Unsupported(m) => {
            warn!("ext4: online resize: {}", m);
            LxError::EOPNOTSUPP
        }
        e => err(e),
    }))
}

/// The project of `inode` when it is ext4's (`fsx_projid` of
/// `FS_IOC_FSGETXATTR`); `None` for any other filesystem's.
pub fn ext4_projid(inode: &Arc<dyn INode>) -> Option<u32> {
    let node = inode.downcast_ref::<Ext4MountINode>()?;
    node.fs.locked().stat(node.ino).ok().map(|st| st.projid)
}

/// `FS_IOC_FSSETXATTR`'s new project for `inode` (`ext4_ioctl_setproject`):
/// its usage moves to the new project's quota. `None` when `inode` is not
/// ext4's.
pub fn ext4_set_projid(inode: &Arc<dyn INode>, projid: u32) -> Option<LxResult<()>> {
    let node = inode.downcast_ref::<Ext4MountINode>()?;
    let mut fs = match node.lock() {
        Ok(fs) => fs,
        Err(e) => return Some(Err(e.into())),
    };
    Some(fs.set_projid(node.ino, projid).map_err(|e| match e {
        ext4::Error::Unsupported(_) => LxError::EOPNOTSUPP,
        e => err(e),
    }))
}

/// `ext4_statfs_project`: `statfs` of a path under a directory that hands
/// its project down (`FS_XFLAG_PROJINHERIT`), with project limits on, says
/// that project's limits and what is left of them, as `df` of a project
/// directory shows (generic/762). `info` as it was elsewhere.
pub fn ext4_statfs_project(inode: &Arc<dyn INode>, info: &mut rcore_fs::vfs::FsInfo) {
    use ext4::quota::PRJQUOTA;
    const FL_PROJINHERIT: u32 = 0x2000_0000;
    let Some(node) = inode.downcast_ref::<Ext4MountINode>() else {
        return;
    };
    let mut fs = node.fs.locked();
    if fs
        .inode_flags(node.ino)
        .map_or(true, |f| f & FL_PROJINHERIT == 0)
        || !fs.quota_state(PRJQUOTA).is_some_and(|s| s.limits)
    {
        return;
    }
    let Ok(st) = fs.stat(node.ino) else { return };
    let Ok(d) = fs.quota_get(PRJQUOTA, st.projid) else {
        return;
    };
    let least = |soft: u64, hard: u64| match (soft, hard) {
        (0, h) => h,
        (s, h) if h != 0 && s > h => h,
        (s, _) => s,
    };
    let bs = info.frsize.max(1) as u64;
    let limit = least(d.bsoftlimit, d.bhardlimit) / bs;
    if limit != 0 && (info.blocks as u64) > limit {
        let used = d.curspace / bs;
        // What is left of the limit, and never more than the volume has.
        let left = limit.saturating_sub(used) as usize;
        info.blocks = limit as usize;
        info.bfree = info.bfree.min(left);
        info.bavail = info.bavail.min(left);
    }
    let limit = least(d.isoftlimit, d.ihardlimit);
    if limit != 0 && (info.files as u64) > limit {
        info.files = limit as usize;
        info.ffree = info.ffree.min(limit.saturating_sub(d.curinodes) as usize);
    }
}
