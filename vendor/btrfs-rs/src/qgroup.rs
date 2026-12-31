//! Quota groups (`btrfs quota enable`, `btrfs qgroup ...`).
//!
//! btrfs counts space per subvolume, not per user: every subvolume `R` has
//! the level-0 qgroup `0/R`, and higher-level qgroups (`1/N`, ...) gather
//! others. For each qgroup the quota tree (tree 8) keeps two numbers:
//!
//! - `referenced` (rfer): bytes of every extent that one of its subvolumes
//!   reaches, counted once however many times it is reached;
//! - `exclusive` (excl): bytes of the extents that ONLY its subvolumes reach.
//!
//! An extent's size is its size on disk (a data extent's key offset, a tree
//! block's nodesize), and the extents counted are the data extents and the
//! tree blocks of the subvolumes' own trees. `btrfs check --qgroup-report`
//! recomputes both numbers from the extent tree after every xfstests run, so
//! they must be exact.
//!
//! How they are kept exact, as Linux does (`btrfs_qgroup_account_extent`):
//! the first change to an extent since the last accounting notes which
//! roots referenced it then ([`Btrfs::note_extent_touched`]); at commit the
//! roots that reference it now are read again, and the difference between
//! the two sets moves the counters of the qgroups involved. Roots are read
//! from the extent tree's back references the way btrfs-progs reads them:
//! inline and keyed, an `EXTENT_DATA_REF`/`TREE_BLOCK_REF` names a root, a
//! `SHARED_*` ref names a parent tree block whose roots count instead.
//!
//! With quotas off none of this runs: the hook is one `Option` test.
//!
//! A rescan (enabling quotas, `btrfs quota rescan`, a relation change)
//! recounts every qgroup from the whole extent tree, synchronously: there is
//! never a rescan "in progress" to report.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use crate::fs::Btrfs;
use crate::structs::*;
use crate::{Error, Result};

pub const QUOTA_TREE: u64 = 8;
pub const QGROUP_STATUS_KEY: u8 = 240;
pub const QGROUP_INFO_KEY: u8 = 242;
pub const QGROUP_LIMIT_KEY: u8 = 244;
pub const QGROUP_RELATION_KEY: u8 = 246;
/// The simple-quota owner ref (`btrfs quota enable --simple`): not a
/// reference, skipped when roots are gathered.
pub(crate) const EXTENT_OWNER_REF_KEY: u8 = 172;

pub const STATUS_FLAG_ON: u64 = 1 << 0;
pub const STATUS_FLAG_RESCAN: u64 = 1 << 1;
pub const STATUS_FLAG_INCONSISTENT: u64 = 1 << 2;
pub const STATUS_FLAG_SIMPLE_MODE: u64 = 1 << 3;
const STATUS_VERSION: u64 = 1;
/// `btrfs_qgroup_status_item` with `enable_gen` (what btrfs-progs 6.x and
/// Linux 6.7+ write; older readers take the first 32 bytes).
const STATUS_ITEM_LEN: usize = 40;
const INFO_ITEM_LEN: usize = 40;
const LIMIT_ITEM_LEN: usize = 40;

pub const LIMIT_MAX_RFER: u64 = 1 << 0;
pub const LIMIT_MAX_EXCL: u64 = 1 << 1;
pub const LIMIT_RSV_RFER: u64 = 1 << 2;
pub const LIMIT_RSV_EXCL: u64 = 1 << 3;
pub const LIMIT_RFER_CMPR: u64 = 1 << 4;
pub const LIMIT_EXCL_CMPR: u64 = 1 << 5;
const LIMIT_KNOWN: u64 = LIMIT_MAX_RFER
    | LIMIT_MAX_EXCL
    | LIMIT_RSV_RFER
    | LIMIT_RSV_EXCL
    | LIMIT_RFER_CMPR
    | LIMIT_EXCL_CMPR;

/// Deepest chain of shared tree-block parents followed for one extent: a
/// tree is never deeper than `BTRFS_MAX_LEVEL` (8), and a crafted volume
/// whose parent refs loop must not recurse forever.
const MAX_PARENT_DEPTH: u32 = 8;

/// Extents read per round of a rescan's walk of the extent tree.
const RESCAN_BATCH: usize = 4096;

/// `level/id` as one number, as the ioctls and the item keys carry it.
pub const fn qgroupid(level: u16, id: u64) -> u64 {
    ((level as u64) << 48) | (id & ((1 << 48) - 1))
}

pub const fn qgroup_level(qgid: u64) -> u16 {
    (qgid >> 48) as u16
}

/// A tree whose blocks and data qgroups count: the top fs tree and every
/// subvolume or snapshot (`is_fstree`).
pub const fn is_fstree(root: u64) -> bool {
    root == FS_TREE || (root >= FIRST_FREE_OBJECTID && root <= LAST_FREE_OBJECTID)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QgroupLimit {
    pub flags: u64,
    pub max_rfer: u64,
    pub max_excl: u64,
    pub rsv_rfer: u64,
    pub rsv_excl: u64,
}

/// One qgroup as `btrfs qgroup show` sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QgroupState {
    pub id: u64,
    pub rfer: u64,
    pub excl: u64,
    pub limit: QgroupLimit,
    pub parents: Vec<u64>,
    pub members: Vec<u64>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Qgroup {
    pub(crate) rfer: u64,
    pub(crate) excl: u64,
    limit: QgroupLimit,
    parents: BTreeSet<u64>,
    members: BTreeSet<u64>,
    /// The info item differs from the counters.
    pub(crate) dirty: bool,
}

/// What a mount keeps while quotas are on.
#[derive(Debug, Default)]
pub(crate) struct Quota {
    pub(crate) flags: u64,
    pub(crate) enable_gen: u64,
    pub(crate) groups: BTreeMap<u64, Qgroup>,
    /// Extents changed since the last accounting, with the fs-tree roots
    /// that referenced them before the first change (and their size, when
    /// they existed then).
    touched: BTreeMap<u64, (Option<u64>, Vec<u64>)>,
    status_dirty: bool,
}

/// The roots of one extent and its size on disk.
struct ExtentRefs {
    len: u64,
    roots: Vec<u64>,
    parents: Vec<u64>,
}

impl Btrfs {
    // ------------------------------------------------------------------
    // State
    // ------------------------------------------------------------------

    /// Whether quota accounting is on for this volume.
    pub fn quota_enabled(&self) -> bool {
        self.quota.is_some()
    }

    /// The quota status flags (`STATUS_FLAG_*`), 0 when quotas are off.
    pub fn quota_flags(&self) -> u64 {
        self.quota.as_ref().map_or(0, |q| q.flags)
    }

    /// Every qgroup, in id order.
    pub fn qgroups(&self) -> Vec<QgroupState> {
        let Some(q) = self.quota.as_ref() else {
            return Vec::new();
        };
        q.groups
            .iter()
            .map(|(&id, g)| QgroupState {
                id,
                rfer: g.rfer,
                excl: g.excl,
                limit: g.limit,
                parents: g.parents.iter().copied().collect(),
                members: g.members.iter().copied().collect(),
            })
            .collect()
    }

    /// Read the quota tree at mount, if the volume has one with quotas on.
    pub(crate) fn load_quota(&mut self) -> Result<()> {
        self.quota = None;
        if self.tree().root(QUOTA_TREE).is_err() {
            return Ok(());
        }
        let mut q = Quota::default();
        let mut on = false;
        let mut relations = Vec::new();
        self.tree().iter_from(QUOTA_TREE, Key::MIN, |k, d| {
            match k.item_type {
                QGROUP_STATUS_KEY if d.len() >= 32 => {
                    q.flags = get_u64(d, 16);
                    if d.len() >= STATUS_ITEM_LEN {
                        q.enable_gen = get_u64(d, 32);
                    }
                    on = q.flags & STATUS_FLAG_ON != 0;
                }
                QGROUP_INFO_KEY if d.len() >= INFO_ITEM_LEN => {
                    let g = q.groups.entry(k.offset).or_default();
                    g.rfer = get_u64(d, 8);
                    g.excl = get_u64(d, 24);
                }
                QGROUP_LIMIT_KEY if d.len() >= LIMIT_ITEM_LEN => {
                    let g = q.groups.entry(k.offset).or_default();
                    g.limit = QgroupLimit {
                        flags: get_u64(d, 0),
                        max_rfer: get_u64(d, 8),
                        max_excl: get_u64(d, 16),
                        rsv_rfer: get_u64(d, 24),
                        rsv_excl: get_u64(d, 32),
                    };
                }
                // Both directions are on disk; the child -> parent one is
                // the key whose objectid is the lower level.
                QGROUP_RELATION_KEY if qgroup_level(k.objectid) < qgroup_level(k.offset) => {
                    relations.push((k.objectid, k.offset));
                }
                _ => {}
            }
            Ok(true)
        })?;
        if !on {
            return Ok(());
        }
        for (child, parent) in relations {
            if q.groups.contains_key(&child) && q.groups.contains_key(&parent) {
                q.groups.get_mut(&child).unwrap().parents.insert(parent);
                q.groups.get_mut(&parent).unwrap().members.insert(child);
            }
        }
        let simple = q.flags & STATUS_FLAG_SIMPLE_MODE != 0;
        self.quota = Some(Box::new(q));
        // A volume Linux left mid-rescan, or marked inconsistent, is
        // recounted now: the counters are exact again from here on. Simple
        // quotas are never rescanned: what they count is in the extents.
        if !self.read_only
            && !simple
            && self.quota_flags() & (STATUS_FLAG_RESCAN | STATUS_FLAG_INCONSISTENT) != 0
        {
            self.quota_rescan()?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Enable / disable
    // ------------------------------------------------------------------

    /// `btrfs quota enable`: create the quota tree, a level-0 qgroup for
    /// every subvolume, and count them.
    pub fn quota_enable(&mut self) -> Result<()> {
        self.quota_enable_mode(false)
    }

    /// `btrfs quota enable --simple`: quotas that count each extent to the
    /// subvolume that wrote it (its owner) from now on, as Linux's squota:
    /// a data extent made from here carries an owner ref, a tree block
    /// counts to the tree it is in, and extents older than the enabling
    /// generation count to no one.
    pub fn quota_enable_simple(&mut self) -> Result<()> {
        self.quota_enable_mode(true)
    }

    fn quota_enable_mode(&mut self, simple: bool) -> Result<()> {
        self.prepare_mutation()?;
        if self.quota.is_some() {
            // Linux refuses to switch an enabled volume between the modes.
            let on_simple = self.quota_flags() & STATUS_FLAG_SIMPLE_MODE != 0;
            return if on_simple == simple {
                Ok(())
            } else {
                Err(Error::Invalid)
            };
        }
        let generation = self.vol.transid;
        if self.tree().root(QUOTA_TREE).is_err() {
            let bytenr = self.tree().new_empty_tree(QUOTA_TREE, generation)?;
            let mut item = alloc::vec![0u8; ROOT_ITEM_LEN];
            put_u64(&mut item, 160, generation);
            put_u64(&mut item, 176, bytenr);
            put_u32(&mut item, 216, 1); // refs
            item[238] = 0; // level
            put_u64(&mut item, 239, generation); // generation_v2
            self.tree()
                .insert(ROOT_TREE, Key::new(QUOTA_TREE, ROOT_ITEM_KEY, 0), &item)?;
            self.apply_pending()?;
        } else {
            // A tree Linux left with quotas off: start from nothing.
            self.clear_quota_tree()?;
        }
        let mut q = Quota {
            flags: STATUS_FLAG_ON | if simple { STATUS_FLAG_SIMPLE_MODE } else { 0 },
            enable_gen: generation,
            status_dirty: true,
            ..Default::default()
        };
        for root in self.subvolume_ids()? {
            q.groups.insert(qgroupid(0, root), Qgroup::default());
        }
        self.quota = Some(Box::new(q));
        self.write_limit_items_all()?;
        if simple {
            let flags = self.vol.sb.incompat_flags();
            self.vol
                .sb
                .set_incompat_flags(flags | INCOMPAT_SIMPLE_QUOTA);
            self.squota_count()?;
        } else {
            self.quota_rescan()?;
        }
        self.commit(true)
    }

    /// `btrfs quota disable`: drop the quota tree whole, as Linux does.
    pub fn quota_disable(&mut self) -> Result<()> {
        self.prepare_mutation()?;
        if self.quota.take().is_none() && self.tree().root(QUOTA_TREE).is_err() {
            return Ok(());
        }
        if self.tree().root(QUOTA_TREE).is_ok() {
            self.clear_quota_tree()?;
            let (bytenr, level) = self.tree().root(QUOTA_TREE)?;
            self.alloc
                .free_tree_block(bytenr, QUOTA_TREE, level, BLOCK_GROUP_METADATA)?;
            self.vol.forget_block(bytenr);
            self.tree()
                .delete(ROOT_TREE, Key::new(QUOTA_TREE, ROOT_ITEM_KEY, 0))?;
            self.roots.remove(&QUOTA_TREE);
        }
        let flags = self.vol.sb.incompat_flags();
        if flags & INCOMPAT_SIMPLE_QUOTA != 0 {
            self.vol
                .sb
                .set_incompat_flags(flags & !INCOMPAT_SIMPLE_QUOTA);
        }
        self.apply_pending()?;
        self.commit(true)
    }

    /// Delete every item of the quota tree (its root stays, as an empty leaf).
    fn clear_quota_tree(&mut self) -> Result<()> {
        loop {
            let first = self
                .tree()
                .find_first_in_range(QUOTA_TREE, Key::MIN, Key::MAX)?;
            let Some((k, _)) = first else { break };
            self.tree().delete(QUOTA_TREE, k)?;
            self.apply_pending()?;
        }
        Ok(())
    }

    /// The fs trees of the volume: the top one and every subvolume root.
    pub(crate) fn subvolume_ids(&mut self) -> Result<Vec<u64>> {
        let mut ids = Vec::new();
        self.tree().iter_from(ROOT_TREE, Key::MIN, |k, _| {
            if k.item_type == ROOT_ITEM_KEY
                && is_fstree(k.objectid)
                && ids.last() != Some(&k.objectid)
            {
                ids.push(k.objectid);
            }
            Ok(true)
        })?;
        if !ids.contains(&FS_TREE) {
            ids.insert(0, FS_TREE);
        }
        Ok(ids)
    }

    /// A new subvolume `id` (or snapshot) got its tree: give it its level-0
    /// qgroup, as Linux does when quotas are on. Call it after the root
    /// item is in place and before the subvolume's first change is
    /// committed.
    pub fn on_subvol_create(&mut self, id: u64) -> Result<()> {
        let Some(q) = self.quota.as_mut() else {
            return Ok(());
        };
        let g = q.groups.entry(qgroupid(0, id)).or_default();
        g.dirty = true;
        self.write_limit_item(qgroupid(0, id))
    }

    // ------------------------------------------------------------------
    // Qgroups, relations, limits
    // ------------------------------------------------------------------

    /// `btrfs qgroup create`.
    pub fn qgroup_create(&mut self, qgid: u64) -> Result<()> {
        self.prepare_mutation()?;
        let q = self.quota.as_mut().ok_or(Error::NotConfigured)?;
        if q.groups.contains_key(&qgid) {
            return Err(Error::Exists);
        }
        q.groups.insert(
            qgid,
            Qgroup {
                dirty: true,
                ..Default::default()
            },
        );
        self.write_limit_item(qgid)?;
        self.commit(true)
    }

    /// `btrfs qgroup destroy`: only a qgroup no other qgroup is in, and,
    /// for a level-0 one, whose subvolume is gone (Linux's `EBUSY`).
    pub fn qgroup_destroy(&mut self, qgid: u64) -> Result<()> {
        self.prepare_mutation()?;
        let (has_members, parents) = {
            let q = self.quota.as_ref().ok_or(Error::NotConfigured)?;
            let g = q.groups.get(&qgid).ok_or(Error::NotFound)?;
            (
                !g.members.is_empty(),
                g.parents.iter().copied().collect::<Vec<u64>>(),
            )
        };
        if has_members {
            return Err(Error::Busy);
        }
        if qgroup_level(qgid) == 0 && self.subvolume_ids()?.contains(&qgid) {
            return Err(Error::Busy);
        }
        // A simple-quota qgroup still counting extents its subvolume left
        // behind (shared into another one) would get them back on a free.
        if self.squota_enable_gen().is_some() && qgroup_level(qgid) == 0 {
            let g = &self.quota.as_ref().unwrap().groups[&qgid];
            if g.rfer != 0 || g.excl != 0 {
                return Err(Error::Busy);
            }
        }
        for p in parents {
            self.qgroup_relation(qgid, p, false)?;
        }
        self.quota.as_mut().unwrap().groups.remove(&qgid);
        for t in [QGROUP_INFO_KEY, QGROUP_LIMIT_KEY] {
            match self.tree().delete(QUOTA_TREE, Key::new(0, t, qgid)) {
                Ok(()) | Err(Error::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        self.apply_pending()?;
        self.commit(true)
    }

    /// `btrfs qgroup assign` / `remove`: put `child` in `parent` or take
    /// it out. The counters of every qgroup above are recounted.
    pub fn qgroup_relation(&mut self, child: u64, parent: u64, assign: bool) -> Result<()> {
        self.prepare_mutation()?;
        let both = {
            let q = self.quota.as_ref().ok_or(Error::NotConfigured)?;
            q.groups.contains_key(&child) && q.groups.contains_key(&parent)
        };
        if qgroup_level(child) >= qgroup_level(parent) {
            return Err(Error::Invalid);
        }
        if !both {
            // Linux removes a relation whose ends are gone without a word.
            if !assign {
                for (a, b) in [(child, parent), (parent, child)] {
                    match self
                        .tree()
                        .delete(QUOTA_TREE, Key::new(a, QGROUP_RELATION_KEY, b))
                    {
                        Ok(()) | Err(Error::NotFound) => {}
                        Err(e) => return Err(e),
                    }
                }
                self.apply_pending()?;
                return self.commit(true);
            }
            return Err(Error::NotFound);
        }
        let q = self.quota.as_mut().ok_or(Error::NotConfigured)?;
        let has = q.groups[&child].parents.contains(&parent);
        if assign == has {
            return Err(if assign {
                Error::Exists
            } else {
                Error::NotFound
            });
        }
        if assign {
            q.groups.get_mut(&child).unwrap().parents.insert(parent);
            q.groups.get_mut(&parent).unwrap().members.insert(child);
        } else {
            q.groups.get_mut(&child).unwrap().parents.remove(&parent);
            q.groups.get_mut(&parent).unwrap().members.remove(&child);
        }
        for (a, b) in [(child, parent), (parent, child)] {
            let k = Key::new(a, QGROUP_RELATION_KEY, b);
            let r = if assign {
                self.tree().insert(QUOTA_TREE, k, &[])
            } else {
                self.tree().delete(QUOTA_TREE, k)
            };
            match r {
                Ok(()) | Err(Error::Exists) | Err(Error::NotFound) => {}
                Err(e) => return Err(e),
            }
            self.apply_pending()?;
        }
        self.quota_rescan()?;
        self.commit(true)
    }

    /// `btrfs qgroup limit`: set the limits whose flags `lim.flags` names,
    /// keep the others.
    pub fn qgroup_limit(&mut self, qgid: u64, lim: QgroupLimit) -> Result<()> {
        self.prepare_mutation()?;
        if lim.flags & !LIMIT_KNOWN != 0 {
            return Err(Error::Invalid);
        }
        let q = self.quota.as_mut().ok_or(Error::NotConfigured)?;
        let g = q.groups.get_mut(&qgid).ok_or(Error::NotFound)?;
        // As Linux's `btrfs_limit_qgroup`: a flag set with the value
        // `(u64)-1` clears that limit.
        let mut l = g.limit;
        let mut set = |bit: u64, have: &mut u64, want: u64| {
            if lim.flags & bit != 0 {
                if want == u64::MAX {
                    l.flags &= !bit;
                    *have = 0;
                } else {
                    l.flags |= bit;
                    *have = want;
                }
            }
        };
        let (mut a, mut b, mut c, mut d) = (l.max_rfer, l.max_excl, l.rsv_rfer, l.rsv_excl);
        set(LIMIT_MAX_RFER, &mut a, lim.max_rfer);
        set(LIMIT_MAX_EXCL, &mut b, lim.max_excl);
        set(LIMIT_RSV_RFER, &mut c, lim.rsv_rfer);
        set(LIMIT_RSV_EXCL, &mut d, lim.rsv_excl);
        l.max_rfer = a;
        l.max_excl = b;
        l.rsv_rfer = c;
        l.rsv_excl = d;
        l.flags |= lim.flags & (LIMIT_RFER_CMPR | LIMIT_EXCL_CMPR);
        g.limit = l;
        self.write_limit_item(qgid)?;
        self.commit(true)
    }

    /// Whether `bytes` more for subvolume `root` would go past a limit of
    /// its qgroup or of one above it (`EDQUOT` on Linux).
    pub fn qgroup_would_exceed(&self, root: u64, bytes: u64) -> bool {
        let Some(q) = self.quota.as_ref() else {
            return false;
        };
        let mut todo = alloc::vec![qgroupid(0, root)];
        let mut seen = BTreeSet::new();
        while let Some(id) = todo.pop() {
            if !seen.insert(id) {
                continue;
            }
            let Some(g) = q.groups.get(&id) else { continue };
            let l = &g.limit;
            if l.flags & LIMIT_MAX_RFER != 0 && g.rfer.saturating_add(bytes) > l.max_rfer {
                return true;
            }
            if l.flags & LIMIT_MAX_EXCL != 0 && g.excl.saturating_add(bytes) > l.max_excl {
                return true;
            }
            todo.extend(g.parents.iter().copied());
        }
        false
    }

    /// The metadata a change to inode `ino` takes first, as Linux reserves
    /// it for a transaction (`btrfs_calc_insert_metadata_size` of one
    /// item: two copies of a path of the deepest tree): `EDQUOT` when that
    /// goes past a limit of the subvolume's qgroups. Removals are spared,
    /// as Linux's run on the global reserve.
    pub(crate) fn qgroup_reserve_meta(&self, ino: u64) -> Result<()> {
        if self.quota.is_none() {
            return Ok(());
        }
        let bytes = 2 * 8 * self.vol.nodesize as u64;
        if self.qgroup_would_exceed(crate::fs::ino_root(ino), bytes) {
            return Err(Error::QuotaExceeded);
        }
        Ok(())
    }

    /// The bytes subvolume `root` may still add before a limit of its
    /// qgroups stops it: `None` with no limit (or quotas off).
    pub fn qgroup_room(&self, root: u64) -> Option<u64> {
        let q = self.quota.as_ref()?;
        let mut room: Option<u64> = None;
        let mut fit = |r: u64| room = Some(room.map_or(r, |x| x.min(r)));
        for id in Self::qgroups_of(q, root) {
            let g = &q.groups[&id];
            let l = &g.limit;
            if l.flags & LIMIT_MAX_RFER != 0 {
                fit(l.max_rfer.saturating_sub(g.rfer));
            }
            if l.flags & LIMIT_MAX_EXCL != 0 {
                fit(l.max_excl.saturating_sub(g.excl));
            }
        }
        room
    }

    fn write_limit_items_all(&mut self) -> Result<()> {
        let ids: Vec<u64> = match self.quota.as_ref() {
            Some(q) => q.groups.keys().copied().collect(),
            None => return Ok(()),
        };
        for id in ids {
            self.write_limit_item(id)?;
        }
        Ok(())
    }

    fn write_limit_item(&mut self, qgid: u64) -> Result<()> {
        let Some(l) = self
            .quota
            .as_ref()
            .and_then(|q| q.groups.get(&qgid))
            .map(|g| g.limit)
        else {
            return Ok(());
        };
        let mut d = [0u8; LIMIT_ITEM_LEN];
        put_u64(&mut d, 0, l.flags);
        put_u64(&mut d, 8, l.max_rfer);
        put_u64(&mut d, 16, l.max_excl);
        put_u64(&mut d, 24, l.rsv_rfer);
        put_u64(&mut d, 32, l.rsv_excl);
        self.tree()
            .set_item(QUOTA_TREE, Key::new(0, QGROUP_LIMIT_KEY, qgid), &d)?;
        self.apply_pending()
    }

    // ------------------------------------------------------------------
    // Accounting
    // ------------------------------------------------------------------

    /// Hook for every change to an extent's references: note, the first
    /// time since the last accounting, which roots reference it now. Call it
    /// BEFORE the change. Nothing with quotas off.
    pub(crate) fn note_extent_touched(&mut self, bytenr: u64) -> Result<()> {
        match self.quota.as_ref() {
            Some(q) if q.flags & STATUS_FLAG_SIMPLE_MODE != 0 => return Ok(()),
            Some(q) if !q.touched.contains_key(&bytenr) => {}
            _ => return Ok(()),
        }
        let old = match self.extent_refs(bytenr)? {
            Some(e) => {
                let roots = self.resolve_roots(e, 0)?;
                (Some(roots.0), roots.1)
            }
            None => (None, Vec::new()),
        };
        if let Some(q) = self.quota.as_mut() {
            q.touched.insert(bytenr, old);
        }
        Ok(())
    }

    /// Move the counters by every extent change since the last call and
    /// write what changed to the quota tree. Runs in every commit.
    pub(crate) fn qgroup_commit(&mut self) -> Result<()> {
        // Writing the items allocates and frees quota-tree blocks, which
        // are notes of their own (of no fs tree): a few rounds settle it.
        for _ in 0..16 {
            let Some(q) = self.quota.as_mut() else {
                return Ok(());
            };
            let touched = core::mem::take(&mut q.touched);
            let nothing_dirty = !q.status_dirty && !q.groups.values().any(|g| g.dirty);
            if touched.is_empty() && nothing_dirty {
                return Ok(());
            }
            for (bytenr, (old_len, old_roots)) in touched {
                let (new_len, new_roots) = match self.extent_refs(bytenr)? {
                    Some(e) => {
                        let (l, r) = self.resolve_roots(e, 0)?;
                        (Some(l), r)
                    }
                    None => (None, Vec::new()),
                };
                match (old_len, new_len) {
                    // Freed and the place reused by an extent of another
                    // size: the old one goes, the new one comes.
                    (Some(a), Some(b)) if a != b => {
                        self.account_extent(a, &old_roots, &[]);
                        self.account_extent(b, &[], &new_roots);
                    }
                    _ if old_roots == new_roots => {}
                    _ => {
                        let len = new_len.or(old_len).unwrap_or(0);
                        self.account_extent(len, &old_roots, &new_roots);
                    }
                }
            }
            self.write_dirty_qgroups()?;
        }
        warn!("btrfs: qgroup accounting did not settle; marking it inconsistent");
        if let Some(q) = self.quota.as_mut() {
            q.flags |= STATUS_FLAG_INCONSISTENT;
            q.status_dirty = true;
            q.touched.clear();
        }
        self.write_dirty_qgroups()
    }

    fn write_dirty_qgroups(&mut self) -> Result<()> {
        let generation = self.vol.transid;
        let Some(q) = self.quota.as_mut() else {
            return Ok(());
        };
        let status = if q.status_dirty {
            q.status_dirty = false;
            let mut d = [0u8; STATUS_ITEM_LEN];
            put_u64(&mut d, 0, STATUS_VERSION);
            put_u64(&mut d, 8, generation);
            put_u64(&mut d, 16, q.flags);
            put_u64(&mut d, 24, 0); // rescan progress
            put_u64(&mut d, 32, q.enable_gen);
            Some(d)
        } else {
            None
        };
        let mut infos = Vec::new();
        for (&id, g) in q.groups.iter_mut() {
            if g.dirty {
                g.dirty = false;
                let mut d = [0u8; INFO_ITEM_LEN];
                put_u64(&mut d, 0, generation);
                put_u64(&mut d, 8, g.rfer);
                put_u64(&mut d, 16, g.rfer);
                put_u64(&mut d, 24, g.excl);
                put_u64(&mut d, 32, g.excl);
                infos.push((id, d));
            }
        }
        if let Some(d) = status {
            self.tree()
                .set_item(QUOTA_TREE, Key::new(0, QGROUP_STATUS_KEY, 0), &d)?;
            self.apply_pending()?;
        }
        for (id, d) in infos {
            self.tree()
                .set_item(QUOTA_TREE, Key::new(0, QGROUP_INFO_KEY, id), &d)?;
            self.apply_pending()?;
        }
        Ok(())
    }

    /// The qgroups `root` counts in: its level-0 qgroup and every one
    /// above it.
    pub(crate) fn qgroups_of(q: &Quota, root: u64) -> BTreeSet<u64> {
        let mut out = BTreeSet::new();
        let mut todo = alloc::vec![qgroupid(0, root)];
        while let Some(id) = todo.pop() {
            if let Some(g) = q.groups.get(&id) {
                if out.insert(id) {
                    todo.extend(g.parents.iter().copied());
                }
            }
        }
        out
    }

    /// One extent of `len` bytes went from being referenced by `old` to
    /// being referenced by `new` (fs-tree roots, sorted, no repeats).
    fn account_extent(&mut self, len: u64, old: &[u64], new: &[u64]) {
        let Some(q) = self.quota.as_mut() else {
            return;
        };
        let mut counts: BTreeMap<u64, (usize, usize)> = BTreeMap::new();
        for &r in old {
            for g in Self::qgroups_of(q, r) {
                counts.entry(g).or_default().0 += 1;
            }
        }
        for &r in new {
            for g in Self::qgroups_of(q, r) {
                counts.entry(g).or_default().1 += 1;
            }
        }
        for (id, (o, n)) in counts {
            let Some(g) = q.groups.get_mut(&id) else {
                continue;
            };
            let (rfer, excl) = (g.rfer, g.excl);
            if o == 0 && n > 0 {
                g.rfer = g.rfer.saturating_add(len);
            } else if o > 0 && n == 0 {
                g.rfer = g.rfer.saturating_sub(len);
            }
            let ex_old = o > 0 && o == old.len();
            let ex_new = n > 0 && n == new.len();
            if ex_old && !ex_new {
                g.excl = g.excl.saturating_sub(len);
            } else if !ex_old && ex_new {
                g.excl = g.excl.saturating_add(len);
            }
            if g.rfer != rfer || g.excl != excl {
                g.dirty = true;
            }
        }
    }

    /// `btrfs quota rescan`: recount every qgroup from the extent tree.
    pub fn quota_rescan(&mut self) -> Result<()> {
        let Some(q) = self.quota.as_mut() else {
            return Err(Error::NotConfigured);
        };
        // Linux's `EINVAL`: simple quotas have nothing to rescan from.
        if q.flags & STATUS_FLAG_SIMPLE_MODE != 0 {
            return Err(Error::Invalid);
        }
        for g in q.groups.values_mut() {
            g.rfer = 0;
            g.excl = 0;
            g.dirty = true;
        }
        q.touched.clear();
        q.flags &= !(STATUS_FLAG_RESCAN | STATUS_FLAG_INCONSISTENT);
        q.status_dirty = true;
        // Changes made while the counters were reset must not be counted
        // twice: the walk below sees the extent tree as it is now, so
        // pending bookkeeping goes in first.
        self.apply_pending()?;
        if let Some(q) = self.quota.as_mut() {
            q.touched.clear();
        }
        let mut from = Key::MIN;
        loop {
            let mut batch: Vec<u64> = Vec::new();
            let mut next = None;
            self.tree().iter_from(EXTENT_TREE, from, |k, _| {
                if k.item_type == EXTENT_ITEM_KEY || k.item_type == METADATA_ITEM_KEY {
                    if batch.len() == RESCAN_BATCH {
                        next = Some(*k);
                        return Ok(false);
                    }
                    batch.push(k.objectid);
                }
                Ok(true)
            })?;
            for bytenr in batch {
                if let Some(e) = self.extent_refs(bytenr)? {
                    let (len, roots) = self.resolve_roots(e, 0)?;
                    if !roots.is_empty() {
                        self.account_extent(len, &[], &roots);
                    }
                }
            }
            match next {
                Some(k) => from = k,
                None => break,
            }
        }
        // The accounting above touched nothing: the extent tree is what was
        // counted. Only the items are left to write.
        self.write_dirty_qgroups()
    }

    /// The back references of the extent at `bytenr`, `None` if there is
    /// no extent item there.
    fn extent_refs(&mut self, bytenr: u64) -> Result<Option<ExtentRefs>> {
        let nodesize = self.vol.nodesize as u64;
        let mut found: Option<ExtentRefs> = None;
        let mut bad = false;
        self.tree()
            .iter_from(EXTENT_TREE, Key::new(bytenr, EXTENT_ITEM_KEY, 0), |k, d| {
                if k.objectid != bytenr || k.item_type > SHARED_DATA_REF_KEY {
                    return Ok(false);
                }
                match k.item_type {
                    EXTENT_ITEM_KEY | METADATA_ITEM_KEY => {
                        if found.is_some() {
                            return Ok(false);
                        }
                        let meta = k.item_type == METADATA_ITEM_KEY;
                        let len = if meta { nodesize } else { k.offset };
                        let mut e = ExtentRefs {
                            len,
                            roots: Vec::new(),
                            parents: Vec::new(),
                        };
                        if d.len() < EXTENT_ITEM_LEN {
                            bad = true;
                            return Ok(false);
                        }
                        let flags = get_u64(d, 16);
                        let mut off = EXTENT_ITEM_LEN;
                        if flags & EXTENT_FLAG_TREE_BLOCK != 0 && !meta {
                            off += 18; // btrfs_tree_block_info
                        }
                        while off < d.len() {
                            let t = d[off];
                            let need = match t {
                                TREE_BLOCK_REF_KEY | SHARED_BLOCK_REF_KEY => 9,
                                EXTENT_OWNER_REF_KEY => 9,
                                EXTENT_DATA_REF_KEY => 29,
                                SHARED_DATA_REF_KEY => 13,
                                _ => {
                                    bad = true;
                                    break;
                                }
                            };
                            if off + need > d.len() {
                                bad = true;
                                break;
                            }
                            let v = get_u64(d, off + 1);
                            match t {
                                TREE_BLOCK_REF_KEY | EXTENT_DATA_REF_KEY => e.roots.push(v),
                                SHARED_BLOCK_REF_KEY | SHARED_DATA_REF_KEY => e.parents.push(v),
                                _ => {}
                            }
                            off += need;
                        }
                        found = Some(e);
                    }
                    TREE_BLOCK_REF_KEY => {
                        if let Some(e) = found.as_mut() {
                            e.roots.push(k.offset);
                        }
                    }
                    EXTENT_DATA_REF_KEY => {
                        if let Some(e) = found.as_mut() {
                            if d.len() >= 8 {
                                e.roots.push(get_u64(d, 0));
                            }
                        }
                    }
                    SHARED_BLOCK_REF_KEY | SHARED_DATA_REF_KEY => {
                        if let Some(e) = found.as_mut() {
                            e.parents.push(k.offset);
                        }
                    }
                    _ => {}
                }
                Ok(true)
            })?;
        if bad {
            warn!("btrfs: unreadable back references of extent {}", bytenr);
            if let Some(q) = self.quota.as_mut() {
                q.flags |= STATUS_FLAG_INCONSISTENT;
                q.status_dirty = true;
            }
        }
        Ok(found)
    }

    /// The fs-tree roots an extent's references lead to, through shared
    /// parents, sorted and without repeats; and its size.
    fn resolve_roots(&mut self, e: ExtentRefs, depth: u32) -> Result<(u64, Vec<u64>)> {
        let mut roots: BTreeSet<u64> = e.roots.into_iter().filter(|&r| is_fstree(r)).collect();
        if depth < MAX_PARENT_DEPTH {
            for p in e.parents {
                if let Some(pe) = self.extent_refs(p)? {
                    let (_, pr) = self.resolve_roots(pe, depth + 1)?;
                    roots.extend(pr);
                }
            }
        }
        Ok((e.len, roots.into_iter().collect()))
    }
}
