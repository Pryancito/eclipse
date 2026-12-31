//! Disk quotas, kept as Linux keeps them.
//!
//! What each user, group and project holds (bytes and inodes) and may hold
//! (soft and hard limits, the grace times) is in a quota file of Linux's
//! "v2" format (`quota_tree.c`, `quota_v2.c`): a header, an info block, and
//! a radix tree of 1 KiB blocks four levels deep, indexed by the id's bytes,
//! down to data blocks of fixed-size entries. Version 0 (`vfsv0`) has 32-bit
//! limits, version 1 (`vfsv1`) 64-bit ones.
//!
//! The file is either hidden (the `quota` feature: inodes 3 and 4, and the
//! project one the superblock names), in use from the mount on, or one of
//! the volume's own files (`aquota.user`), which `quotaon` hands over.
//! Usage is never counted afresh: it is what the file says (`e2fsck`,
//! `tune2fs` or `quotacheck` counted it), changed by every block and inode
//! given or taken back while quota is on. A change goes into the file at
//! once, as ext4 does with journaled quota.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

use crate::fs::Ext4;
use crate::layout::*;
use crate::ops::{gid_of, has_extra, inode_size, set_inode_size, set_time, uid_of};
use crate::{le, Error, FileKind, Result};

pub const USRQUOTA: usize = 0;
pub const GRPQUOTA: usize = 1;
pub const PRJQUOTA: usize = 2;
pub const MAXQUOTAS: usize = 3;

/// `QFMT_VFS_V0`, `QFMT_VFS_V1`: the format ids `quotactl` names.
pub const QFMT_VFS_V0: u32 = 2;
pub const QFMT_VFS_V1: u32 = 4;

// `struct qc_dqblk`'s field mask (`QC_*`), what a set changes.
pub const QC_INO_SOFT: u32 = 1 << 0;
pub const QC_INO_HARD: u32 = 1 << 1;
pub const QC_SPC_SOFT: u32 = 1 << 2;
pub const QC_SPC_HARD: u32 = 1 << 3;
pub const QC_SPC_TIMER: u32 = 1 << 6;
pub const QC_INO_TIMER: u32 = 1 << 7;
pub const QC_SPACE: u32 = 1 << 12;
pub const QC_INO_COUNT: u32 = 1 << 13;
/// What the generic quota code takes (`VFS_QC_MASK`).
pub const QC_VFS_MASK: u32 = QC_SPACE
    | QC_SPC_SOFT
    | QC_SPC_HARD
    | QC_INO_COUNT
    | QC_INO_SOFT
    | QC_INO_HARD
    | QC_SPC_TIMER
    | QC_INO_TIMER;

/// `DQF_SYS_FILE`: the quota file is hidden.
pub const DQF_SYS_FILE: u32 = 0x10000;

const MAGICS: [u32; MAXQUOTAS] = [0xd9c0_1f11, 0xd9c0_1927, 0xd9c0_3f14];
/// The tree's block size (`V2_DQBLKSIZE_BITS`).
const QB: usize = 1024;
/// The tree's root block.
const TREEOFF: u32 = 1;
const DEPTH: usize = 4;
/// `struct qt_disk_dqdbheader`: next free, previous free, entries.
const DBHDR: usize = 16;
const INFO_OFF: u64 = 8;
/// Refs in a tree block.
const EPB: usize = QB / 4;

/// One id's usage and limits, space in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Dqblk {
    pub bhardlimit: u64,
    pub bsoftlimit: u64,
    pub curspace: u64,
    pub ihardlimit: u64,
    pub isoftlimit: u64,
    pub curinodes: u64,
    pub btime: i64,
    pub itime: i64,
}

impl Dqblk {
    /// No limit at all (`DQ_FAKE_B`): nothing is checked.
    fn fake(&self) -> bool {
        self.bhardlimit == 0 && self.bsoftlimit == 0 && self.ihardlimit == 0 && self.isoftlimit == 0
    }
}

/// One type's state, as `quotactl` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaState {
    pub limits: bool,
    pub sysfile: bool,
    pub format: u32,
    pub ino: u64,
    /// The quota file's `i_blocks`, in 512-byte sectors.
    pub blocks: u64,
    pub bgrace: u64,
    pub igrace: u64,
}

struct QFile {
    ino: u32,
    version: u32,
    bgrace: u32,
    igrace: u32,
    blocks: u32,
    free_blk: u32,
    free_entry: u32,
    limits: bool,
    sysfile: bool,
    /// What is known of each id, and where its entry is (0: none).
    dq: BTreeMap<u32, (Dqblk, u64)>,
    /// The file's flags before `quotaon` (not for hidden files).
    saved_flags: u32,
}

impl QFile {
    fn esize(&self) -> usize {
        if self.version == 0 {
            48
        } else {
            72
        }
    }

    fn per_blk(&self) -> usize {
        (QB - DBHDR) / self.esize()
    }

    fn max_spc(&self) -> u64 {
        if self.version == 0 {
            0xffff_ffffu64 << 10
        } else {
            i64::MAX as u64
        }
    }

    fn max_ino(&self) -> u64 {
        if self.version == 0 {
            0xffff_ffff
        } else {
            i64::MAX as u64
        }
    }

    fn encode(&self, id: u32, d: &Dqblk) -> Vec<u8> {
        let stoqb = |s: u64| s.div_ceil(1024);
        let mut e = vec![0u8; self.esize()];
        le::put32(&mut e, 0, id);
        if self.version == 0 {
            le::put32(&mut e, 4, d.ihardlimit as u32);
            le::put32(&mut e, 8, d.isoftlimit as u32);
            le::put32(&mut e, 12, d.curinodes as u32);
            le::put32(&mut e, 16, stoqb(d.bhardlimit) as u32);
            le::put32(&mut e, 20, stoqb(d.bsoftlimit) as u32);
            le::put64(&mut e, 24, d.curspace);
            le::put64(&mut e, 32, d.btime as u64);
            le::put64(&mut e, 40, d.itime as u64);
        } else {
            le::put64(&mut e, 8, d.ihardlimit);
            le::put64(&mut e, 16, d.isoftlimit);
            le::put64(&mut e, 24, d.curinodes);
            le::put64(&mut e, 32, stoqb(d.bhardlimit));
            le::put64(&mut e, 40, stoqb(d.bsoftlimit));
            le::put64(&mut e, 48, d.curspace);
            le::put64(&mut e, 56, d.btime as u64);
            le::put64(&mut e, 64, d.itime as u64);
        }
        // An all-zero entry is a free one: id 0 with nothing is told apart
        // by an `itime` of 1.
        if e.iter().all(|&b| b == 0) {
            let at = if self.version == 0 { 40 } else { 64 };
            le::put64(&mut e, at, 1);
        }
        e
    }

    fn decode(&self, e: &[u8]) -> (u32, Dqblk) {
        let id = le::u32(e, 0);
        let mut d = if self.version == 0 {
            Dqblk {
                ihardlimit: le::u32(e, 4) as u64,
                isoftlimit: le::u32(e, 8) as u64,
                curinodes: le::u32(e, 12) as u64,
                bhardlimit: (le::u32(e, 16) as u64) << 10,
                bsoftlimit: (le::u32(e, 20) as u64) << 10,
                curspace: le::u64(e, 24),
                btime: le::u64(e, 32) as i64,
                itime: le::u64(e, 40) as i64,
            }
        } else {
            Dqblk {
                ihardlimit: le::u64(e, 8),
                isoftlimit: le::u64(e, 16),
                curinodes: le::u64(e, 24),
                bhardlimit: le::u64(e, 32) << 10,
                bsoftlimit: le::u64(e, 40) << 10,
                curspace: le::u64(e, 48),
                btime: le::u64(e, 56) as i64,
                itime: le::u64(e, 64) as i64,
            }
        };
        let mut empty = vec![0u8; e.len()];
        let at = if self.version == 0 { 40 } else { 64 };
        le::put64(&mut empty, at, 1);
        if e == &empty[..] {
            d.itime = 0;
        }
        (id, d)
    }
}

fn unused(e: &[u8]) -> bool {
    e.iter().all(|&b| b == 0)
}

fn index(id: u32, depth: usize) -> usize {
    ((id >> ((DEPTH - 1 - depth) * 8)) & 0xff) as usize
}

fn no_ignore() -> bool {
    false
}

/// The quota of a mounted volume, for [`Ext4`].
pub(crate) struct Quotas {
    files: [Option<QFile>; MAXQUOTAS],
    /// Whether the caller may pass limits (`CAP_SYS_RESOURCE`).
    ignore: fn() -> bool,
}

impl Default for Quotas {
    fn default() -> Self {
        Quotas {
            files: [None, None, None],
            ignore: no_ignore,
        }
    }
}

/// The ids one inode is charged to, by type.
type Owners = [u32; MAXQUOTAS];

impl Ext4 {
    /// Whether the caller may pass the limits is `ignore()`'s answer, asked
    /// at each check (`capable(CAP_SYS_RESOURCE)` in Linux).
    pub fn set_quota_ignore(&mut self, ignore: fn() -> bool) {
        self.quota.ignore = ignore;
    }

    /// The volume keeps its quota in hidden files (`quota` feature).
    pub fn has_quota_feature(&self) -> bool {
        self.ro_compat() & RO_COMPAT_QUOTA != 0
    }

    /// The volume has project ids (`project` feature).
    pub fn has_project_feature(&self) -> bool {
        self.ro_compat() & RO_COMPAT_PROJECT != 0
    }

    fn quota_active(&self) -> bool {
        self.quota.files.iter().any(|f| f.is_some())
    }

    /// The hidden quota files the superblock names, in use: done at mount,
    /// before orphans are freed (`ext4_enable_quotas`).
    pub(crate) fn load_hidden_quota(&mut self) -> Result<()> {
        if !self.has_quota_feature() {
            return Ok(());
        }
        for (t, at) in [S_USR_QUOTA_INUM, S_GRP_QUOTA_INUM, S_PRJ_QUOTA_INUM]
            .into_iter()
            .enumerate()
        {
            let ino = le::u32(&self.sb, at);
            if ino == 0 {
                continue;
            }
            self.quota_load(t, ino, QFMT_VFS_V1, true)?;
        }
        Ok(())
    }

    /// `limits` on or off for the hidden file of type `t`
    /// (`dquot_quota_enable`/`disable`, or a mount option).
    pub fn quota_enforce(&mut self, t: usize, on: bool) -> Result<()> {
        let f = self.quota.files.get_mut(t).ok_or(Error::Invalid)?;
        match f {
            None if on => Err(Error::Invalid),
            None => Err(Error::Exists),
            Some(f) if f.limits == on => Err(Error::Exists),
            Some(f) => {
                f.limits = on;
                Ok(())
            }
        }
    }

    /// The state of type `t`, or None while it is off.
    pub fn quota_state(&mut self, t: usize) -> Option<QuotaState> {
        let f = self.quota.files.get(t)?.as_ref()?;
        let (ino, limits, sysfile, version) = (f.ino, f.limits, f.sysfile, f.version);
        let (bgrace, igrace) = (f.bgrace as u64, f.igrace as u64);
        let blocks = self
            .node(ino)
            .map(|n| crate::ops::i_blocks(&n.raw))
            .unwrap_or(0);
        Some(QuotaState {
            limits,
            sysfile,
            format: if version == 0 {
                QFMT_VFS_V0
            } else {
                QFMT_VFS_V1
            },
            ino: ino as u64,
            blocks,
            bgrace,
            igrace,
        })
    }

    /// `quotaon`: the volume's file `ino` keeps quota of type `t` in format
    /// `format` from now on (`dquot_load_quota_inode`, `ext4_quota_on`).
    pub fn quota_on(&mut self, t: usize, ino: u64, format: u32) -> Result<()> {
        let i = self.ino32(ino)?;
        self.write_check()?;
        if t >= MAXQUOTAS {
            return Err(Error::Invalid);
        }
        if self.quota.files[t].is_some() || self.is_quota_file(i) {
            return Err(Error::Busy);
        }
        if self.kind_of(i)? != FileKind::Regular {
            return Err(Error::Access);
        }
        if le::u32(&self.node(i)?.raw, I_FLAGS) & FL_ENCRYPT != 0 {
            return Err(Error::Invalid);
        }
        self.sync()?;
        self.quota_load(t, i, format, false)?;
        // `ext4_quota_on`: nothing changes the file but the quota code.
        let node = self.node(i)?;
        let flags = le::u32(&node.raw, I_FLAGS);
        le::put32(&mut node.raw, I_FLAGS, flags | FL_NOATIME | FL_IMMUTABLE);
        node.dirty = true;
        if let Some(f) = self.quota.files[t].as_mut() {
            f.saved_flags = flags;
        }
        Ok(())
    }

    /// `quotaoff` of type `t`. A hidden file stays in use: only its limits
    /// go, which [`Ext4::quota_enforce`] does.
    pub fn quota_off(&mut self, t: usize) -> Result<()> {
        let Some(f) = self.quota.files.get_mut(t).and_then(|f| f.take()) else {
            return Ok(());
        };
        let i = f.ino;
        let (s, n) = self.now();
        let node = self.node(i)?;
        let flags = le::u32(&node.raw, I_FLAGS) & !(FL_NOATIME | FL_IMMUTABLE);
        le::put32(
            &mut node.raw,
            I_FLAGS,
            flags | (f.saved_flags & (FL_NOATIME | FL_IMMUTABLE)),
        );
        set_time(&mut node.raw, I_MTIME, I_MTIME_EXTRA, s, n);
        set_time(&mut node.raw, I_CTIME, I_CTIME_EXTRA, s, n);
        node.dirty = true;
        Ok(())
    }

    fn quota_load(&mut self, t: usize, ino: u32, format: u32, sysfile: bool) -> Result<()> {
        let want = match format {
            QFMT_VFS_V0 => 0,
            QFMT_VFS_V1 => 1,
            _ => return Err(Error::NoQuota),
        };
        let size = inode_size(&self.node(ino)?.raw);
        let mut head = [0u8; 32];
        if size < head.len() as u64 {
            return Err(Error::Invalid);
        }
        self.read_blocks(ino, 0, &mut head)?;
        if le::u32(&head, 0) != MAGICS[t] || le::u32(&head, 4) > 1 {
            return Err(Error::Invalid);
        }
        if le::u32(&head, 4) != want {
            return Err(Error::Invalid);
        }
        let f = QFile {
            ino,
            version: want,
            bgrace: le::u32(&head, 8),
            igrace: le::u32(&head, 12),
            blocks: le::u32(&head, 20),
            free_blk: le::u32(&head, 24),
            free_entry: le::u32(&head, 28),
            limits: !sysfile,
            sysfile,
            dq: BTreeMap::new(),
            saved_flags: 0,
        };
        let bad = |b: u32| b != 0 && (b <= TREEOFF || b >= f.blocks);
        if (f.blocks as u64) * QB as u64 > size || bad(f.free_blk) || bad(f.free_entry) {
            return Err(Error::Corrupt("quota file info"));
        }
        self.quota.files[t] = Some(f);
        Ok(())
    }

    fn is_quota_file(&self, ino: u32) -> bool {
        self.quota.files.iter().flatten().any(|f| f.ino == ino)
    }

    // ---- the file ----

    fn qf_ino(&self, t: usize) -> Result<u32> {
        Ok(self.quota.files[t].as_ref().ok_or(Error::NoQuota)?.ino)
    }

    fn qf(&mut self, t: usize) -> &mut QFile {
        self.quota.files[t].as_mut().unwrap()
    }

    fn qread(&mut self, t: usize, off: u64, buf: &mut [u8]) -> Result<()> {
        let ino = self.qf_ino(t)?;
        let size = inode_size(&self.node(ino)?.raw);
        buf.fill(0);
        if off < size {
            let n = buf.len().min((size - off) as usize);
            self.read_blocks(ino, off, &mut buf[..n])?;
        }
        Ok(())
    }

    fn qwrite(&mut self, t: usize, off: u64, data: &[u8]) -> Result<()> {
        let ino = self.qf_ino(t)?;
        self.write_blocks(ino, off, data)?;
        let node = self.node(ino)?;
        let end = off + data.len() as u64;
        if end > inode_size(&node.raw) {
            set_inode_size(&mut node.raw, end);
        }
        node.dirty = true;
        Ok(())
    }

    fn read_blk(&mut self, t: usize, blk: u32) -> Result<Vec<u8>> {
        let mut b = vec![0u8; QB];
        self.qread(t, blk as u64 * QB as u64, &mut b)?;
        Ok(b)
    }

    fn write_blk(&mut self, t: usize, blk: u32, b: &[u8]) -> Result<()> {
        self.qwrite(t, blk as u64 * QB as u64, b)
    }

    fn write_info(&mut self, t: usize) -> Result<()> {
        let f = self.qf(t);
        let mut info = [0u8; 24];
        le::put32(&mut info, 0, f.bgrace);
        le::put32(&mut info, 4, f.igrace);
        le::put32(&mut info, 12, f.blocks);
        le::put32(&mut info, 16, f.free_blk);
        le::put32(&mut info, 20, f.free_entry);
        self.qwrite(t, INFO_OFF, &info)
    }

    fn get_free_dqblk(&mut self, t: usize) -> Result<u32> {
        let f = self.qf(t);
        let blk = if f.free_blk != 0 {
            let blk = f.free_blk;
            let b = self.read_blk(t, blk)?;
            self.qf(t).free_blk = le::u32(&b, 0);
            blk
        } else {
            let blk = f.blocks;
            self.write_blk(t, blk, &[0u8; QB])?;
            self.qf(t).blocks += 1;
            blk
        };
        Ok(blk)
    }

    fn put_free_dqblk(&mut self, t: usize, b: &mut [u8], blk: u32) -> Result<()> {
        let next = self.qf(t).free_blk;
        le::put32(b, 0, next);
        le::put32(b, 4, 0);
        le::put16(b, 8, 0);
        self.write_blk(t, blk, b)?;
        self.qf(t).free_blk = blk;
        Ok(())
    }

    fn remove_free_dqentry(&mut self, t: usize, b: &mut [u8], blk: u32) -> Result<()> {
        let (next, prev) = (le::u32(b, 0), le::u32(b, 4));
        if next != 0 {
            let mut x = self.read_blk(t, next)?;
            le::put32(&mut x, 4, prev);
            self.write_blk(t, next, &x)?;
        }
        if prev != 0 {
            let mut x = self.read_blk(t, prev)?;
            le::put32(&mut x, 0, next);
            self.write_blk(t, prev, &x)?;
        } else {
            self.qf(t).free_entry = next;
        }
        le::put32(b, 0, 0);
        le::put32(b, 4, 0);
        self.write_blk(t, blk, b)
    }

    fn insert_free_dqentry(&mut self, t: usize, b: &mut [u8], blk: u32) -> Result<()> {
        let first = self.qf(t).free_entry;
        le::put32(b, 0, first);
        le::put32(b, 4, 0);
        self.write_blk(t, blk, b)?;
        if first != 0 {
            let mut x = self.read_blk(t, first)?;
            le::put32(&mut x, 4, blk);
            self.write_blk(t, first, &x)?;
        }
        self.qf(t).free_entry = blk;
        Ok(())
    }

    /// A free entry in a data block, taken: its offset in the file.
    fn find_free_dqentry(&mut self, t: usize) -> Result<u64> {
        let first = self.qf(t).free_entry;
        let (blk, mut b) = if first != 0 {
            (first, self.read_blk(t, first)?)
        } else {
            let blk = self.get_free_dqblk(t)?;
            self.qf(t).free_entry = blk;
            (blk, vec![0u8; QB])
        };
        let (per, es) = (self.qf(t).per_blk(), self.qf(t).esize());
        let entries = le::u16(&b, 8) as usize;
        if entries + 1 >= per {
            self.remove_free_dqentry(t, &mut b, blk)?;
        }
        le::put16(&mut b, 8, (entries + 1) as u16);
        let i = (0..per)
            .find(|&i| unused(&b[DBHDR + i * es..DBHDR + (i + 1) * es]))
            .ok_or(Error::Corrupt("quota data block full"))?;
        self.write_blk(t, blk, &b)?;
        Ok(blk as u64 * QB as u64 + (DBHDR + i * es) as u64)
    }

    /// Room for `id` in the tree under `blk` (0: a new block) at `depth`:
    /// the block used, and the entry's offset.
    fn qt_insert(&mut self, t: usize, id: u32, blk: u32, depth: usize) -> Result<(u32, u64)> {
        let (blk, mut b) = if blk == 0 {
            (self.get_free_dqblk(t)?, vec![0u8; QB])
        } else {
            (blk, self.read_blk(t, blk)?)
        };
        let at = index(id, depth) * 4;
        let child = le::u32(&b, at);
        if child != 0 && child >= self.qf(t).blocks {
            return Err(Error::Corrupt("quota tree reference"));
        }
        let (got, off) = if depth == DEPTH - 1 {
            if child != 0 {
                return Err(Error::Corrupt("quota entry already referenced"));
            }
            let off = self.find_free_dqentry(t)?;
            ((off / QB as u64) as u32, off)
        } else {
            self.qt_insert(t, id, child, depth + 1)?
        };
        if child == 0 {
            le::put32(&mut b, at, got);
            self.write_blk(t, blk, &b)?;
        }
        Ok((blk, off))
    }

    /// Where `id`'s entry is (0: it has none).
    fn qt_find(&mut self, t: usize, id: u32) -> Result<u64> {
        let mut blk = TREEOFF;
        let blocks = self.qf(t).blocks;
        for depth in 0..DEPTH {
            let b = self.read_blk(t, blk)?;
            blk = le::u32(&b, index(id, depth) * 4);
            if blk == 0 {
                return Ok(0);
            }
            if blk < TREEOFF || blk >= blocks {
                return Err(Error::Corrupt("quota tree reference"));
            }
        }
        let b = self.read_blk(t, blk)?;
        let f = self.qf(t);
        let (per, es) = (f.per_blk(), f.esize());
        for i in 0..per {
            let e = &b[DBHDR + i * es..DBHDR + (i + 1) * es];
            if !unused(e) && le::u32(e, 0) == id {
                return Ok(blk as u64 * QB as u64 + (DBHDR + i * es) as u64);
            }
        }
        Err(Error::Corrupt("quota entry not in its block"))
    }

    /// `id`'s entry at `off` out of the tree under `blk`: whether `blk`
    /// went with it.
    fn qt_remove(&mut self, t: usize, id: u32, off: u64, blk: u32, depth: usize) -> Result<bool> {
        let mut b = self.read_blk(t, blk)?;
        let at = index(id, depth) * 4;
        let child = le::u32(&b, at);
        if child < TREEOFF || child >= self.qf(t).blocks {
            return Err(Error::Corrupt("quota tree reference"));
        }
        let gone = if depth == DEPTH - 1 {
            self.free_dqentry(t, off, child)?;
            true
        } else {
            self.qt_remove(t, id, off, child, depth + 1)?
        };
        if gone {
            le::put32(&mut b, at, 0);
            if blk != TREEOFF && b.iter().all(|&x| x == 0) {
                self.put_free_dqblk(t, &mut b, blk)?;
                return Ok(true);
            }
            self.write_blk(t, blk, &b)?;
        }
        Ok(false)
    }

    fn free_dqentry(&mut self, t: usize, off: u64, blk: u32) -> Result<()> {
        if off / QB as u64 != blk as u64 {
            return Err(Error::Corrupt("quota entry offset"));
        }
        let mut b = self.read_blk(t, blk)?;
        let entries = le::u16(&b, 8).saturating_sub(1);
        le::put16(&mut b, 8, entries);
        if entries == 0 {
            self.remove_free_dqentry(t, &mut b, blk)?;
            return self.put_free_dqblk(t, &mut b, blk);
        }
        let (per, es) = (self.qf(t).per_blk(), self.qf(t).esize());
        let o = (off % QB as u64) as usize;
        b[o..o + es].fill(0);
        if entries as usize == per - 1 {
            self.insert_free_dqentry(t, &mut b, blk)
        } else {
            self.write_blk(t, blk, &b)
        }
    }

    /// The first id from `*id` on with an entry under `blk`.
    fn qt_next(&mut self, t: usize, blk: u32, depth: usize, id: &mut u64) -> Result<bool> {
        let b = self.read_blk(t, blk)?;
        let shift = (DEPTH - 1 - depth) * 8;
        let blocks = self.qf(t).blocks;
        let start = ((*id >> shift) & 0xff) as usize;
        let high = (*id >> (shift + 8)) << (shift + 8);
        for i in start..EPB {
            if i > start {
                // The next subtree's first id.
                *id = high | (i as u64) << shift;
            }
            let child = le::u32(&b, i * 4);
            if child == 0 {
                continue;
            }
            if child >= blocks {
                return Err(Error::Corrupt("quota tree reference"));
            }
            if depth == DEPTH - 1 || self.qt_next(t, child, depth + 1, id)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // ---- dquots ----

    /// What the volume knows of `id` (zeros if it has no entry).
    fn dq_get(&mut self, t: usize, id: u32) -> Result<Dqblk> {
        if let Some((d, _)) = self.qf(t).dq.get(&id) {
            return Ok(*d);
        }
        let off = self.qt_find(t, id)?;
        let d = if off != 0 {
            let es = self.qf(t).esize();
            let mut e = vec![0u8; es];
            self.qread(t, off, &mut e)?;
            self.qf(t).decode(&e).1
        } else {
            Dqblk::default()
        };
        self.qf(t).dq.insert(id, (d, off));
        Ok(d)
    }

    /// `d` as `id`'s, in the file at once. One with no limits and nothing
    /// used leaves the file (`qtree_release_dquot`).
    fn dq_put(&mut self, t: usize, id: u32, d: Dqblk) -> Result<()> {
        let off = self.qf(t).dq.get(&id).map(|x| x.1).unwrap_or(0);
        let gone = d.fake() && d.curspace == 0 && d.curinodes == 0;
        let off = if gone {
            if off != 0 {
                self.qt_remove(t, id, off, TREEOFF, 0)?;
                self.write_info(t)?;
            }
            0
        } else {
            let off = if off == 0 {
                let off = self.qt_insert(t, id, TREEOFF, 0)?.1;
                self.write_info(t)?;
                off
            } else {
                off
            };
            let e = self.qf(t).encode(id, &d);
            self.qwrite(t, off, &e)?;
            off
        };
        self.qf(t).dq.insert(id, (d, off));
        Ok(())
    }

    /// The ids `ino` is charged to, or None if it is charged nothing: the
    /// volume's reserved inodes (but the root) and the quota files.
    fn owners(&mut self, ino: u32) -> Result<Option<Owners>> {
        if !self.quota_active() {
            return Ok(None);
        }
        let first = le::u32(&self.sb, S_FIRST_INO).max(11);
        if (ino != ROOT_INO && ino < first) || self.is_quota_file(ino) {
            return Ok(None);
        }
        let raw = &self.node(ino)?.raw;
        let prj = if has_extra(raw, I_PROJID + 4) {
            le::u32(raw, I_PROJID)
        } else {
            0
        };
        Ok(Some([uid_of(raw), gid_of(raw), prj]))
    }

    /// How a charge of `space` more bytes stands with `d`'s limits:
    /// refused, or allowed (`dquot_add_space`).
    fn space_ok(&self, d: &Dqblk, space: u64, now: i64) -> bool {
        if d.fake() {
            return true;
        }
        let total = d.curspace.saturating_add(space);
        if d.bhardlimit != 0 && total > d.bhardlimit {
            return false;
        }
        !(d.bsoftlimit != 0 && total > d.bsoftlimit && d.btime != 0 && now >= d.btime)
    }

    fn inodes_ok(&self, d: &Dqblk, n: u64, now: i64) -> bool {
        if d.fake() {
            return true;
        }
        let total = d.curinodes + n;
        if d.ihardlimit != 0 && total > d.ihardlimit {
            return false;
        }
        !(d.isoftlimit != 0 && total > d.isoftlimit && d.itime != 0 && now >= d.itime)
    }

    /// Of `want` more blocks for `ino`, how many its limits allow; none is
    /// `EDQUOT`.
    pub(crate) fn quota_room(&mut self, ino: u32, want: u64) -> Result<u64> {
        let Some(ids) = self.owners(ino)? else {
            return Ok(want);
        };
        if (self.quota.ignore)() {
            return Ok(want);
        }
        let (now, _) = self.now();
        let bs = self.bs as u64;
        let mut room = want;
        for (t, &id) in ids.iter().enumerate() {
            if !self.quota.files[t].as_ref().is_some_and(|f| f.limits) {
                continue;
            }
            let d = self.dq_get(t, id)?;
            if d.fake() {
                continue;
            }
            if !self.space_ok(&d, bs, now) {
                return Err(Error::QuotaExceeded);
            }
            if d.bhardlimit != 0 {
                room = room.min((d.bhardlimit - d.curspace.min(d.bhardlimit)) / bs);
            }
        }
        if room == 0 {
            return Err(Error::QuotaExceeded);
        }
        Ok(room)
    }

    /// Of `len` bytes to write at `offset` in `ino`, how many fit in its
    /// limits: up to the first block they would refuse.
    pub(crate) fn quota_fit(&mut self, ino: u32, offset: u64, len: u64) -> Result<u64> {
        if self.owners(ino)?.is_none() || (self.quota.ignore)() {
            return Ok(len);
        }
        let bs = self.bs as u64;
        let (first, last) = (offset / bs, (offset + len).div_ceil(bs));
        let mut holes = 0u64;
        let mut lblk = first;
        let mut stop = None;
        while lblk < last {
            match self.map(ino)?.lookup(lblk) {
                crate::extent::Mapping::Mapped { len, .. } => lblk += len as u64,
                crate::extent::Mapping::Hole { len } => {
                    let n = len.min(last - lblk);
                    let room = match self.quota_room(ino, holes + n) {
                        Ok(r) => r,
                        Err(Error::QuotaExceeded) => 0,
                        Err(e) => return Err(e),
                    };
                    if room < holes + n {
                        stop = Some(lblk + room.saturating_sub(holes));
                        break;
                    }
                    holes += n;
                    lblk += n;
                }
            }
        }
        match stop {
            None => Ok(len),
            Some(b) if b * bs <= offset => Err(Error::QuotaExceeded),
            Some(b) => Ok(b * bs - offset),
        }
    }

    /// `bytes` more (or fewer) held by `ino`'s owners, whatever the limits
    /// (they were asked before): the grace time starts as the soft limit
    /// is passed, and stops below it.
    pub(crate) fn quota_space(&mut self, ino: u32, bytes: i64) -> Result<()> {
        let Some(ids) = self.owners(ino)? else {
            return Ok(());
        };
        self.charge(ids, bytes, 0)
    }

    /// One inode more (or fewer) for `ino`'s owners.
    pub(crate) fn quota_inode(&mut self, ino: u32, n: i64) -> Result<()> {
        let Some(ids) = self.owners(ino)? else {
            return Ok(());
        };
        self.charge(ids, 0, n)
    }

    fn charge(&mut self, ids: Owners, bytes: i64, inodes: i64) -> Result<()> {
        for (t, &id) in ids.iter().enumerate() {
            self.charge_one(t, id, bytes, inodes)?;
        }
        Ok(())
    }

    fn charge_one(&mut self, t: usize, id: u32, bytes: i64, inodes: i64) -> Result<()> {
        let (now, _) = self.now();
        let Some(f) = self.quota.files[t].as_ref() else {
            return Ok(());
        };
        let (bgrace, igrace, limits) = (f.bgrace as i64, f.igrace as i64, f.limits);
        let mut d = self.dq_get(t, id)?;
        if bytes > 0 {
            d.curspace = d.curspace.saturating_add(bytes as u64);
            if limits && !d.fake() && d.bsoftlimit != 0 && d.curspace > d.bsoftlimit && d.btime == 0
            {
                d.btime = now + bgrace;
            }
        } else if bytes < 0 {
            d.curspace = d.curspace.saturating_sub(bytes.unsigned_abs());
            if d.curspace <= d.bsoftlimit {
                d.btime = 0;
            }
        }
        if inodes > 0 {
            d.curinodes += inodes as u64;
            if limits
                && !d.fake()
                && d.isoftlimit != 0
                && d.curinodes > d.isoftlimit
                && d.itime == 0
            {
                d.itime = now + igrace;
            }
        } else if inodes < 0 {
            d.curinodes = d.curinodes.saturating_sub(inodes.unsigned_abs());
            if d.curinodes <= d.isoftlimit {
                d.itime = 0;
            }
        }
        self.dq_put(t, id, d)
    }

    /// Before a new inode owned by `ids`: whether their limits take one
    /// more (`dquot_alloc_inode`).
    pub(crate) fn quota_may_create(&mut self, ids: Owners) -> Result<()> {
        if !self.quota_active() || (self.quota.ignore)() {
            return Ok(());
        }
        let (now, _) = self.now();
        for (t, &id) in ids.iter().enumerate() {
            if !self.quota.files[t].as_ref().is_some_and(|f| f.limits) {
                continue;
            }
            let d = self.dq_get(t, id)?;
            if !self.inodes_ok(&d, 1, now) {
                return Err(Error::QuotaExceeded);
            }
        }
        Ok(())
    }

    /// `ino` changes owners to `to` (`chown`, a new project): what it
    /// holds moves, if the new owners' limits take it (`__dquot_transfer`).
    pub(crate) fn quota_transfer(&mut self, ino: u32, to: Owners) -> Result<()> {
        let Some(from) = self.owners(ino)? else {
            return Ok(());
        };
        let space = crate::ops::i_blocks(&self.node(ino)?.raw) * 512;
        let ignore = (self.quota.ignore)();
        let (now, _) = self.now();
        let moved: Vec<usize> = (0..MAXQUOTAS)
            .filter(|&t| self.quota.files[t].is_some() && from[t] != to[t])
            .collect();
        if !ignore {
            for &t in &moved {
                if !self.quota.files[t].as_ref().unwrap().limits {
                    continue;
                }
                let d = self.dq_get(t, to[t])?;
                if !self.inodes_ok(&d, 1, now) || !self.space_ok(&d, space, now) {
                    return Err(Error::QuotaExceeded);
                }
            }
        }
        for t in moved {
            self.charge_one(t, from[t], -(space as i64), -1)?;
            self.charge_one(t, to[t], space as i64, 1)?;
        }
        Ok(())
    }

    // ---- quotactl ----

    /// `Q_GETQUOTA`: what `id` uses and may use.
    pub fn quota_get(&mut self, t: usize, id: u32) -> Result<Dqblk> {
        if self.quota.files.get(t).is_none_or(|f| f.is_none()) {
            return Err(Error::NoQuota);
        }
        self.dq_get(t, id)
    }

    /// `Q_GETNEXTQUOTA`: the first id from `id` on that the file has.
    pub fn quota_next_id(&mut self, t: usize, id: u32) -> Result<Option<u32>> {
        if self.quota.files.get(t).is_none_or(|f| f.is_none()) {
            return Err(Error::NoQuota);
        }
        let mut at = id as u64;
        if self.qt_next(t, TREEOFF, 0, &mut at)? && at <= u32::MAX as u64 {
            Ok(Some(at as u32))
        } else {
            Ok(None)
        }
    }

    /// `Q_SETQUOTA` (`do_set_dqblk`): the fields `mask` names, from `new`.
    pub fn quota_set(&mut self, t: usize, id: u32, mask: u32, new: &Dqblk) -> Result<()> {
        self.write_check()?;
        let Some(f) = self.quota.files.get(t).and_then(|f| f.as_ref()) else {
            return Err(Error::NoQuota);
        };
        if mask & !QC_VFS_MASK != 0 {
            return Err(Error::Invalid);
        }
        let (max_spc, max_ino) = (f.max_spc(), f.max_ino());
        let (bgrace, igrace) = (f.bgrace as i64, f.igrace as i64);
        if (mask & QC_SPC_SOFT != 0 && new.bsoftlimit > max_spc)
            || (mask & QC_SPC_HARD != 0 && new.bhardlimit > max_spc)
            || (mask & QC_INO_SOFT != 0 && new.isoftlimit > max_ino)
            || (mask & QC_INO_HARD != 0 && new.ihardlimit > max_ino)
        {
            return Err(Error::Range);
        }
        let mut d = self.dq_get(t, id)?;
        let (now, _) = self.now();
        let mut check_b = false;
        let mut check_i = false;
        if mask & QC_SPACE != 0 {
            d.curspace = new.curspace;
            check_b = true;
        }
        if mask & QC_SPC_SOFT != 0 {
            d.bsoftlimit = new.bsoftlimit;
        }
        if mask & QC_SPC_HARD != 0 {
            d.bhardlimit = new.bhardlimit;
        }
        if mask & (QC_SPC_SOFT | QC_SPC_HARD) != 0 {
            check_b = true;
        }
        if mask & QC_INO_COUNT != 0 {
            d.curinodes = new.curinodes;
            check_i = true;
        }
        if mask & QC_INO_SOFT != 0 {
            d.isoftlimit = new.isoftlimit;
        }
        if mask & QC_INO_HARD != 0 {
            d.ihardlimit = new.ihardlimit;
        }
        if mask & (QC_INO_SOFT | QC_INO_HARD) != 0 {
            check_i = true;
        }
        if mask & QC_SPC_TIMER != 0 {
            d.btime = new.btime;
            check_b = true;
        }
        if mask & QC_INO_TIMER != 0 {
            d.itime = new.itime;
            check_i = true;
        }
        if check_b {
            if d.bsoftlimit == 0 || d.curspace <= d.bsoftlimit {
                d.btime = 0;
            } else if mask & QC_SPC_TIMER == 0 {
                d.btime = now + bgrace;
            }
        }
        if check_i {
            if d.isoftlimit == 0 || d.curinodes <= d.isoftlimit {
                d.itime = 0;
            } else if mask & QC_INO_TIMER == 0 {
                d.itime = now + igrace;
            }
        }
        self.dq_put(t, id, d)
    }

    /// `Q_SETINFO`: the grace times of type `t`.
    pub fn quota_set_grace(
        &mut self,
        t: usize,
        bgrace: Option<u64>,
        igrace: Option<u64>,
    ) -> Result<()> {
        self.write_check()?;
        let Some(f) = self.quota.files.get_mut(t).and_then(|f| f.as_mut()) else {
            return Err(Error::NoQuota);
        };
        if let Some(b) = bgrace {
            f.bgrace = b as u32;
        }
        if let Some(i) = igrace {
            f.igrace = i as u32;
        }
        self.write_info(t)
    }
}
