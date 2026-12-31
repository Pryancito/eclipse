//! Balance: empty block groups by moving what they hold elsewhere, then
//! drop them (`BTRFS_IOC_BALANCE_V2`, `btrfs balance start`).
//!
//! A block group is made read-only (nothing new is allocated in it) and
//! everything in it moves out:
//!
//! - A data extent is copied to a new address. Every file extent item that
//!   points at it (found by walking the subvolume trees, and checked against
//!   the extent's reference count) is pointed at the copy, and its extent
//!   item, keyed backrefs and checksums are moved over unchanged. The
//!   extent keeps its generation and its owner, so qgroups and simple
//!   quotas count what they counted before.
//! - A tree block is copied to a new address with its header saying so, and
//!   whatever pointed at it (its parent node, or the root item, or the
//!   superblock for the root and chunk trees) points at the copy. Every
//!   tree is walked from its root to find them. Its extent item and
//!   backrefs move over unchanged, as for data.
//!
//! Then the empty block group goes: its block group item, chunk item, device
//! extents, free space tree entries and, for a system chunk, its copy in the
//! superblock; the device space is free again.
//!
//! This driver never writes shared (parent-keyed) backrefs; a volume that
//! has them in the way is refused rather than left with stale ones.

use super::*;
use alloc::collections::BTreeMap;

/// `btrfs_ioctl_balance_args.flags`.
pub const BALANCE_DATA: u64 = 1 << 0;
pub const BALANCE_SYSTEM: u64 = 1 << 1;
pub const BALANCE_METADATA: u64 = 1 << 2;
pub const BALANCE_TYPE_MASK: u64 = BALANCE_DATA | BALANCE_SYSTEM | BALANCE_METADATA;
pub const BALANCE_FORCE: u64 = 1 << 3;
pub const BALANCE_RESUME: u64 = 1 << 4;

/// `btrfs_balance_args.flags`.
pub const ARGS_PROFILES: u64 = 1 << 0;
pub const ARGS_USAGE: u64 = 1 << 1;
pub const ARGS_DEVID: u64 = 1 << 2;
pub const ARGS_DRANGE: u64 = 1 << 3;
pub const ARGS_VRANGE: u64 = 1 << 4;
pub const ARGS_LIMIT: u64 = 1 << 5;
pub const ARGS_LIMIT_RANGE: u64 = 1 << 6;
pub const ARGS_STRIPES_RANGE: u64 = 1 << 7;
pub const ARGS_CONVERT: u64 = 1 << 8;
pub const ARGS_SOFT: u64 = 1 << 9;
pub const ARGS_USAGE_RANGE: u64 = 1 << 10;

/// `BTRFS_AVAIL_ALLOC_BIT_SINGLE`: the "single" profile in a profile mask.
pub const PROFILE_SINGLE: u64 = 1 << 48;

/// `BTRFS_BLOCK_GROUP_FLAG_FULL_BACKREF` in an extent item's flags.
const EXTENT_FLAG_FULL_BACKREF: u64 = 1 << 8;

/// Size of `btrfs_balance_args`.
pub const BALANCE_ARGS_LEN: usize = 136;

/// One `btrfs_balance_args`: which chunks of one type to move.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BalanceArgs {
    pub profiles: u64,
    /// `usage`, or `usage_min` / `usage_max` in its two halves.
    pub usage: u64,
    pub devid: u64,
    pub pstart: u64,
    pub pend: u64,
    pub vstart: u64,
    pub vend: u64,
    pub target: u64,
    pub flags: u64,
    /// `limit`, or `limit_min` / `limit_max` in its two halves.
    pub limit: u64,
    pub stripes_min: u32,
    pub stripes_max: u32,
}

impl BalanceArgs {
    pub fn parse(b: &[u8]) -> Self {
        Self {
            profiles: get_u64(b, 0),
            usage: get_u64(b, 8),
            devid: get_u64(b, 16),
            pstart: get_u64(b, 24),
            pend: get_u64(b, 32),
            vstart: get_u64(b, 40),
            vend: get_u64(b, 48),
            target: get_u64(b, 56),
            flags: get_u64(b, 64),
            limit: get_u64(b, 72),
            stripes_min: get_u32(b, 80),
            stripes_max: get_u32(b, 84),
        }
    }
}

/// What a balance did (`btrfs_balance_progress`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BalanceStat {
    pub expected: u64,
    pub considered: u64,
    pub completed: u64,
}

/// A balance request: `flags` (`BALANCE_*`) and the filters of each type.
#[derive(Debug, Default, Clone, Copy)]
pub struct Balance {
    pub flags: u64,
    pub data: BalanceArgs,
    pub meta: BalanceArgs,
    pub sys: BalanceArgs,
}

impl Balance {
    /// Everything: what `btrfs balance start --full-balance` asks.
    pub fn full() -> Self {
        Self {
            flags: BALANCE_TYPE_MASK,
            ..Default::default()
        }
    }
}

/// The profile bit of a chunk type, `PROFILE_SINGLE` for none.
fn profile_of(flags: u64) -> u64 {
    match flags & BLOCK_GROUP_RAID_MASK {
        0 => PROFILE_SINGLE,
        p => p,
    }
}

/// The block-group type bits a tree's blocks live in.
fn tree_block_type(owner: u64) -> u64 {
    if owner == CHUNK_TREE {
        BLOCK_GROUP_SYSTEM
    } else {
        BLOCK_GROUP_METADATA
    }
}

/// The parents named by the shared backrefs inline in extent item `d`.
fn inline_parents(d: &[u8], meta: bool) -> Option<Vec<u64>> {
    if d.len() < EXTENT_ITEM_LEN {
        return None;
    }
    let mut out = Vec::new();
    let mut off = EXTENT_ITEM_LEN;
    if get_u64(d, 16) & EXTENT_FLAG_TREE_BLOCK != 0 && !meta {
        off += 18;
    }
    while off < d.len() {
        let need = match d[off] {
            TREE_BLOCK_REF_KEY | SHARED_BLOCK_REF_KEY => 9,
            crate::qgroup::EXTENT_OWNER_REF_KEY => 9,
            EXTENT_DATA_REF_KEY => 29,
            SHARED_DATA_REF_KEY => 13,
            _ => return None,
        };
        if off + need > d.len() {
            return None;
        }
        if matches!(d[off], SHARED_BLOCK_REF_KEY | SHARED_DATA_REF_KEY) {
            out.push(get_u64(d, off + 1));
        }
        off += need;
    }
    Some(out)
}

impl Btrfs {
    /// Run a balance: move the chunks `req` picks, and drop them.
    pub fn balance(&mut self, req: &Balance) -> Result<BalanceStat> {
        if req.flags & BALANCE_RESUME != 0 {
            // Nothing is ever left paused.
            return Err(Error::NotConfigured);
        }
        if req.flags & BALANCE_TYPE_MASK == 0 {
            return Err(Error::Invalid);
        }
        self.begin_write()?;
        let mixed = self.vol.sb.incompat_flags() & INCOMPAT_MIXED_GROUPS != 0;
        if mixed
            && req.flags & (BALANCE_DATA | BALANCE_METADATA) != 0
            && (req.flags & (BALANCE_DATA | BALANCE_METADATA) != (BALANCE_DATA | BALANCE_METADATA)
                || req.data != req.meta)
        {
            return Err(Error::Invalid);
        }
        for (bit, a) in [
            (BALANCE_DATA, &req.data),
            (BALANCE_METADATA, &req.meta),
            (BALANCE_SYSTEM, &req.sys),
        ] {
            if req.flags & bit == 0 || a.flags & ARGS_CONVERT == 0 {
                continue;
            }
            // New chunks are single or DUP, on the one device.
            let t = a.target & !PROFILE_SINGLE;
            if t & !BLOCK_GROUP_DUP != 0 || a.target == 0 {
                return Err(Error::Unsupported("balance convert profile"));
            }
            if bit == BALANCE_DATA && t == BLOCK_GROUP_DUP && !mixed {
                // Linux allows it; this driver keeps data single.
                return Err(Error::Unsupported("balance convert profile"));
            }
        }
        // Linux refuses to lower metadata redundancy without --force.
        let lowers =
            |a: &BalanceArgs| a.flags & ARGS_CONVERT != 0 && a.target & BLOCK_GROUP_DUP == 0;
        if req.flags & BALANCE_FORCE == 0
            && ((req.flags & BALANCE_METADATA != 0 && lowers(&req.meta))
                || (req.flags & BALANCE_SYSTEM != 0 && lowers(&req.sys)))
            && self
                .alloc
                .bgs
                .values()
                .any(|bg| bg.flags & BLOCK_GROUP_METADATA != 0 && bg.flags & BLOCK_GROUP_DUP != 0)
        {
            return Err(Error::Invalid);
        }
        self.commit(true)?;

        let groups: Vec<crate::alloc_ext::BlockGroup> = self.alloc.bgs.values().cloned().collect();
        let mut stat = BalanceStat::default();
        let mut picked: Vec<(u64, u64)> = Vec::new();
        let mut taken: BTreeMap<u64, u64> = BTreeMap::new();
        for bg in &groups {
            let (bit, a) = if bg.flags & BLOCK_GROUP_DATA != 0 {
                (BALANCE_DATA, &req.data)
            } else if bg.flags & BLOCK_GROUP_SYSTEM != 0 {
                (BALANCE_SYSTEM, &req.sys)
            } else {
                (BALANCE_METADATA, &req.meta)
            };
            if req.flags & bit == 0 {
                continue;
            }
            stat.considered += 1;
            if !self.balance_picks(bg, a) {
                continue;
            }
            let n = taken.entry(bit).or_default();
            if a.flags & ARGS_LIMIT != 0 && *n >= a.limit {
                continue;
            }
            if a.flags & ARGS_LIMIT_RANGE != 0 && *n >= (a.limit >> 32) {
                continue;
            }
            *n += 1;
            let profile = if a.flags & ARGS_CONVERT != 0 {
                a.target & BLOCK_GROUP_DUP
            } else {
                bg.flags & BLOCK_GROUP_RAID_MASK
            };
            picked.push((bg.start, profile));
        }
        // `limit_min`: fewer than that many and nothing moves.
        for (bit, a) in [
            (BALANCE_DATA, &req.data),
            (BALANCE_METADATA, &req.meta),
            (BALANCE_SYSTEM, &req.sys),
        ] {
            if req.flags & bit != 0
                && a.flags & ARGS_LIMIT_RANGE != 0
                && taken.get(&bit).copied().unwrap_or(0) < (a.limit & 0xffff_ffff)
            {
                picked.retain(|&(s, _)| {
                    let f = self.alloc.bgs.get(&s).map(|b| b.flags).unwrap_or(0);
                    let b = if f & BLOCK_GROUP_DATA != 0 {
                        BALANCE_DATA
                    } else if f & BLOCK_GROUP_SYSTEM != 0 {
                        BALANCE_SYSTEM
                    } else {
                        BALANCE_METADATA
                    };
                    b != bit
                });
            }
        }
        stat.expected = picked.len() as u64;
        for (start, profile) in picked {
            if self.interrupted() {
                return Err(Error::Interrupted);
            }
            self.relocate_block_group(start, profile)?;
            stat.completed += 1;
        }
        Ok(stat)
    }

    /// Whether block group `bg` passes the filters `a`.
    fn balance_picks(&self, bg: &crate::alloc_ext::BlockGroup, a: &BalanceArgs) -> bool {
        let chunk = self.vol.chunks().iter().find(|c| c.logical == bg.start);
        if a.flags & ARGS_PROFILES != 0 && a.profiles & profile_of(bg.flags) == 0 {
            return false;
        }
        let pct = if bg.len == 0 {
            0
        } else {
            bg.used * 100 / bg.len
        };
        if a.flags & ARGS_USAGE != 0 && pct >= a.usage.min(100) && a.usage < 100 {
            return false;
        }
        if a.flags & ARGS_USAGE_RANGE != 0 {
            let (lo, hi) = (a.usage & 0xffff_ffff, a.usage >> 32);
            if pct < lo || pct > hi {
                return false;
            }
        }
        if a.flags & ARGS_DEVID != 0 {
            if !chunk.is_some_and(|c| c.stripes.iter().any(|s| s.devid == a.devid)) {
                return false;
            }
        }
        if a.flags & ARGS_DRANGE != 0 {
            let hit = chunk.is_some_and(|c| {
                c.stripes.iter().any(|s| {
                    (a.flags & ARGS_DEVID == 0 || s.devid == a.devid)
                        && s.offset < a.pend
                        && s.offset + c.length > a.pstart
                })
            });
            if !hit {
                return false;
            }
        }
        if a.flags & ARGS_VRANGE != 0 && !(bg.start < a.vend && bg.start + bg.len > a.vstart) {
            return false;
        }
        if a.flags & ARGS_STRIPES_RANGE != 0 {
            let n = chunk.map(|c| c.stripes.len() as u32).unwrap_or(0);
            if n < a.stripes_min || n > a.stripes_max {
                return false;
            }
        }
        if a.flags & ARGS_CONVERT != 0
            && a.flags & ARGS_SOFT != 0
            && profile_of(bg.flags) == a.target
        {
            return false;
        }
        true
    }

    /// Move everything out of block group `start` into chunks of profile
    /// `profile` (`BLOCK_GROUP_DUP` or 0), then drop it.
    pub(crate) fn relocate_block_group(&mut self, start: u64, profile: u64) -> Result<()> {
        self.commit(true)?;
        let bg = self.alloc.bgs.get(&start).cloned().ok_or(Error::NotFound)?;
        self.check_relocatable(&bg)?;
        self.alloc.read_only.insert(start);
        let r = self.relocate_contents(&bg, profile);
        if let Err(e) = r {
            self.alloc.read_only.remove(&start);
            let _ = self.commit(true);
            return Err(e);
        }
        self.drop_block_group(start)
    }

    /// Refuse a block group whose contents have parent-keyed backrefs, or
    /// whose blocks are named by one: moving them would leave those stale.
    fn check_relocatable(&mut self, bg: &crate::alloc_ext::BlockGroup) -> Result<()> {
        let (lo, hi) = (bg.start, bg.start + bg.len);
        let inside = |v: u64| v >= lo && v < hi;
        let mut bad = false;
        self.tree().iter_from(EXTENT_TREE, Key::MIN, |k, d| {
            match k.item_type {
                EXTENT_ITEM_KEY | METADATA_ITEM_KEY => {
                    let meta = k.item_type == METADATA_ITEM_KEY;
                    if inside(k.objectid) {
                        if d.len() >= EXTENT_ITEM_LEN
                            && get_u64(d, 16) & EXTENT_FLAG_FULL_BACKREF != 0
                        {
                            bad = true;
                        }
                    }
                    match inline_parents(d, meta) {
                        Some(p) if p.iter().any(|&v| inside(v)) => bad = true,
                        Some(_) => {}
                        None => bad = true,
                    }
                }
                SHARED_BLOCK_REF_KEY | SHARED_DATA_REF_KEY => {
                    if inside(k.offset) {
                        bad = true;
                    }
                }
                _ => {}
            }
            Ok(!bad)
        })?;
        if bad {
            return Err(Error::Unsupported("balance of shared backrefs"));
        }
        Ok(())
    }

    /// Room elsewhere for what block group `bg` holds: another block group
    /// of its type always (as Linux keeps one), and a new chunk if what is
    /// free outside it would not take it.
    fn balance_room(&mut self, bg: &crate::alloc_ext::BlockGroup, profile: u64) -> Result<()> {
        let ty = bg.flags & (BLOCK_GROUP_DATA | BLOCK_GROUP_METADATA | BLOCK_GROUP_SYSTEM);
        let nodesize = self.vol.nodesize as u64;
        let others = self.alloc.bgs.values().any(|b| {
            b.start != bg.start && b.flags & ty == ty && !self.alloc.read_only.contains(&b.start)
        });
        let free = self.alloc.free_in_groups(ty);
        let margin = if ty & BLOCK_GROUP_DATA != 0 && ty & BLOCK_GROUP_METADATA == 0 {
            0
        } else {
            META_RESERVE_BLOCKS * nodesize
        };
        if others && free >= bg.used + margin {
            return Ok(());
        }
        let base = if ty & BLOCK_GROUP_DATA != 0 {
            DATA_CHUNK_SIZE
        } else if ty & BLOCK_GROUP_SYSTEM != 0 {
            SYS_CHUNK_SIZE
        } else {
            META_CHUNK_SIZE
        };
        let want = base.max(bg.used + margin).max(bg.len.min(base));
        match self.new_chunk(ty | profile, want) {
            Ok(_) => Ok(()),
            Err(Error::NoSpace) if others && free >= bg.used + margin / 2 => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn relocate_contents(&mut self, bg: &crate::alloc_ext::BlockGroup, profile: u64) -> Result<()> {
        self.balance_room(bg, profile)?;
        if bg.flags & BLOCK_GROUP_DATA != 0 {
            self.relocate_data(bg, profile)?;
        }
        if bg.flags & (BLOCK_GROUP_METADATA | BLOCK_GROUP_SYSTEM) != 0 {
            self.relocate_tree_blocks(bg)?;
        }
        self.apply_pending()?;
        self.commit(true)?;
        // What still has an extent item here was not found from any tree.
        let (lo, hi) = (bg.start, bg.start + bg.len);
        let mut left = Vec::new();
        self.tree()
            .iter_from(EXTENT_TREE, Key::new(lo, 0, 0), |k, _| {
                if k.objectid >= hi {
                    return Ok(false);
                }
                if matches!(k.item_type, EXTENT_ITEM_KEY | METADATA_ITEM_KEY) {
                    left.push(*k);
                }
                Ok(left.len() < 8)
            })?;
        if !left.is_empty() {
            warn!(
                "btrfs: balance left extents in block group {:#x}: {:?}",
                lo, left
            );
            return Err(Error::NoSpace);
        }
        Ok(())
    }

    /// Every tree with a root: the root and chunk trees, and each one the
    /// root tree has an item for.
    fn all_trees(&mut self) -> Result<Vec<u64>> {
        let mut ids = alloc::vec![CHUNK_TREE];
        self.tree().iter_from(ROOT_TREE, Key::MIN, |k, _| {
            if k.item_type == ROOT_ITEM_KEY && ids.last() != Some(&k.objectid) {
                ids.push(k.objectid);
            }
            Ok(true)
        })?;
        ids.retain(|&t| t != ROOT_TREE);
        ids.push(ROOT_TREE);
        Ok(ids)
    }

    /// Move a data extent's items: `(old, ..)` keyed ones become `(new, ..)`.
    fn move_extent_items(&mut self, old: u64, new: u64) -> Result<()> {
        let mut items: Vec<(Key, Vec<u8>)> = Vec::new();
        self.tree()
            .iter_from(EXTENT_TREE, Key::new(old, 0, 0), |k, d| {
                if k.objectid != old {
                    return Ok(false);
                }
                if matches!(
                    k.item_type,
                    EXTENT_ITEM_KEY
                        | METADATA_ITEM_KEY
                        | TREE_BLOCK_REF_KEY
                        | EXTENT_DATA_REF_KEY
                        | SHARED_BLOCK_REF_KEY
                        | SHARED_DATA_REF_KEY
                ) {
                    items.push((*k, d.to_vec()));
                }
                Ok(true)
            })?;
        let mut t = self.tree();
        for (k, _) in &items {
            t.delete(EXTENT_TREE, *k)?;
        }
        for (k, d) in &items {
            t.insert(EXTENT_TREE, Key::new(new, k.item_type, k.offset), d)?;
        }
        Ok(())
    }

    fn relocate_data(&mut self, bg: &crate::alloc_ext::BlockGroup, profile: u64) -> Result<()> {
        let (lo, hi) = (bg.start, bg.start + bg.len);
        // The data extents here and their reference counts.
        let mut exts: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
        self.tree()
            .iter_from(EXTENT_TREE, Key::new(lo, 0, 0), |k, d| {
                if k.objectid >= hi {
                    return Ok(false);
                }
                if k.item_type == EXTENT_ITEM_KEY
                    && d.len() >= EXTENT_ITEM_LEN
                    && get_u64(d, 16) & EXTENT_FLAG_DATA != 0
                {
                    exts.insert(k.objectid, (k.offset, get_u64(d, 0)));
                }
                Ok(true)
            })?;
        if exts.is_empty() {
            return Ok(());
        }
        // The file extent items pointing at them, in every tree that can
        // hold one.
        let mut users: Vec<(u64, Key, u64)> = Vec::new();
        let mut count: BTreeMap<u64, u64> = BTreeMap::new();
        let mut trees = self.subvolume_ids()?;
        trees.push(ROOT_TREE);
        if self.tree().root(DATA_RELOC_TREE).is_ok() {
            trees.push(DATA_RELOC_TREE);
        }
        for tree in trees {
            self.tree().iter_from(tree, Key::MIN, |k, d| {
                if k.item_type != EXTENT_DATA_KEY || d.len() < FILE_EXTENT_REG_LEN {
                    return Ok(true);
                }
                if d[20] != FILE_EXTENT_REG && d[20] != FILE_EXTENT_PREALLOC {
                    return Ok(true);
                }
                let disk = get_u64(d, 21);
                if disk >= lo && disk < hi && exts.contains_key(&disk) {
                    users.push((tree, *k, disk));
                    *count.entry(disk).or_default() += 1;
                }
                Ok(true)
            })?;
        }
        for (&b, &(_, refs)) in &exts {
            let n = count.get(&b).copied().unwrap_or(0);
            if n != refs {
                warn!(
                    "btrfs: balance: extent {:#x} has {} refs, {} found",
                    b, refs, n
                );
                return Err(Error::Unsupported("balance: data references not all found"));
            }
        }
        // Copy each one.
        let sector = self.vol.sectorsize as u64;
        let mut moved: BTreeMap<u64, u64> = BTreeMap::new();
        let mut buf = alloc::vec![0u8; 1 << 20];
        for (&old, &(len, _)) in &exts {
            let new = match self.alloc.alloc_range(BLOCK_GROUP_DATA, len, sector) {
                Some(n) => n,
                None => {
                    self.new_chunk(BLOCK_GROUP_DATA | profile, DATA_CHUNK_SIZE.max(len))?;
                    self.alloc
                        .alloc_range(BLOCK_GROUP_DATA, len, sector)
                        .ok_or(Error::NoSpace)?
                }
            };
            self.alloc.account(new, len, 1)?;
            let mut done = 0u64;
            while done < len {
                let n = (len - done).min(buf.len() as u64) as usize;
                self.vol.read_logical(old + done, &mut buf[..n])?;
                self.vol.write_logical(new + done, &buf[..n])?;
                done += n as u64;
            }
            moved.insert(old, new);
        }
        // Point the files at the copies.
        for (tree, key, old) in users {
            let new = moved[&old];
            self.tree()
                .update_in_place(tree, key, |d| put_u64(d, 21, new))?;
        }
        for (&old, &new) in &moved {
            self.move_extent_items(old, new)?;
        }
        for (&old, &new) in &moved {
            let len = exts[&old].0;
            self.move_csums(old, new, len)?;
            // The committed trees still point at the old copy: pinned.
            self.alloc.release(old, len)?;
            if self.shared.remove(&old) {
                self.shared.insert(new);
            }
        }
        self.apply_pending()
    }

    /// Move the data checksums of `[old, old + len)` to `[new, new + len)`.
    fn move_csums(&mut self, old: u64, new: u64, len: u64) -> Result<()> {
        let sector = self.vol.sectorsize as u64;
        let end = old + len;
        let mut runs: Vec<(u64, Vec<u8>)> = Vec::new();
        let first = self
            .tree()
            .prev_item(
                CSUM_TREE,
                Key::new(EXTENT_CSUM_OBJECTID, EXTENT_CSUM_KEY, old),
            )?
            .filter(|(k, _)| k.objectid == EXTENT_CSUM_OBJECTID && k.item_type == EXTENT_CSUM_KEY)
            .map(|(k, _)| k.offset)
            .unwrap_or(old);
        let from = Key::new(EXTENT_CSUM_OBJECTID, EXTENT_CSUM_KEY, first.min(old));
        self.tree().iter_from(CSUM_TREE, from, |k, d| {
            if k.objectid != EXTENT_CSUM_OBJECTID || k.item_type != EXTENT_CSUM_KEY {
                return Ok(k.objectid <= EXTENT_CSUM_OBJECTID && k.item_type <= EXTENT_CSUM_KEY);
            }
            if k.offset >= end {
                return Ok(false);
            }
            let item_end = k.offset + (d.len() as u64 / 4) * sector;
            let a = k.offset.max(old);
            let b = item_end.min(end);
            if b > a {
                let s = ((a - k.offset) / sector * 4) as usize;
                let e = ((b - k.offset) / sector * 4) as usize;
                runs.push((a, d[s..e].to_vec()));
            }
            Ok(true)
        })?;
        if runs.is_empty() {
            return Ok(());
        }
        self.remove_csum_range(old, end)?;
        // Items small enough to sit in a leaf with others.
        let per_item = ((self.vol.nodesize / 4) / 4).max(1) * 4;
        for (at, sums) in runs {
            for (i, piece) in sums.chunks(per_item).enumerate() {
                let off = at - old + (i * per_item / 4) as u64 * sector;
                self.tree().insert(
                    CSUM_TREE,
                    Key::new(EXTENT_CSUM_OBJECTID, EXTENT_CSUM_KEY, new + off),
                    piece,
                )?;
            }
            self.apply_pending()?;
        }
        Ok(())
    }

    fn relocate_tree_blocks(&mut self, bg: &crate::alloc_ext::BlockGroup) -> Result<()> {
        let range = (bg.start, bg.start + bg.len);
        let mut memo: BTreeMap<u64, u64> = BTreeMap::new();
        let mut moved: Vec<(u64, u64)> = Vec::new();
        for tree in self.all_trees()? {
            let (root, level) = match self.tree().root(tree) {
                Ok(r) => r,
                Err(Error::NotFound) => continue,
                Err(e) => return Err(e),
            };
            let new = self.relocate_subtree(root, level, range, &mut memo, &mut moved)?;
            if new != root {
                self.tree().set_tree_root(tree, new, level)?;
            }
        }
        // The extent items, after every block moved: editing the extent
        // tree may free and allocate blocks, whose items have to be found
        // where they now are when the queued bookkeeping runs.
        for &(old, new) in &moved {
            self.move_extent_items(old, new)?;
        }
        Ok(())
    }

    /// Walk the subtree at `bytenr` (a block at `level`), copying every
    /// block in `range` out of it; the block's address afterwards.
    fn relocate_subtree(
        &mut self,
        bytenr: u64,
        level: u8,
        range: (u64, u64),
        memo: &mut BTreeMap<u64, u64>,
        moved: &mut Vec<(u64, u64)>,
    ) -> Result<u64> {
        if let Some(&n) = memo.get(&bytenr) {
            return Ok(n);
        }
        let block = self.vol.read_block(bytenr)?;
        if header::level(&block) != level {
            return Err(Error::Corrupt("tree level mismatch"));
        }
        let mut buf: Option<Vec<u8>> = None;
        let transid = self.vol.transid;
        if level > 0 {
            let n = header::nritems(&block) as usize;
            for slot in 0..n {
                let child = node::blockptr(&block, slot);
                let nc = self.relocate_subtree(child, level - 1, range, memo, moved)?;
                if nc != child {
                    let b = buf.get_or_insert_with(|| (*block).clone());
                    node::set_blockptr(b, slot, nc);
                    // Every block moved is one of this transaction.
                    node::set_generation(b, slot, transid);
                }
            }
        }
        let nodesize = self.vol.nodesize as u64;
        // A block that moves, or that changed and belongs to a committed
        // transaction, goes to a new address: the old one is what the
        // superblock on the device may point at.
        let committed = header::generation(&block) != transid;
        let out = if (bytenr >= range.0 && bytenr < range.1) || (buf.is_some() && committed) {
            let ty = tree_block_type(header::owner(&block));
            let new = self
                .alloc
                .alloc_range(ty, nodesize, nodesize)
                .ok_or(Error::NoSpace)?;
            self.alloc.account(new, nodesize, 1)?;
            let mut b = buf.unwrap_or_else(|| (*block).clone());
            header::set_bytenr(&mut b, new);
            header::set_generation(&mut b, transid);
            drop(block);
            self.vol.write_block(new, b)?;
            self.vol.forget_block(bytenr);
            self.alloc.release(bytenr, nodesize)?;
            moved.push((bytenr, new));
            new
        } else {
            drop(block);
            if let Some(b) = buf {
                self.vol.write_block(bytenr, b)?;
            }
            bytenr
        };
        memo.insert(bytenr, out);
        Ok(out)
    }

    /// Drop block group `start`, empty by now, and its chunk.
    fn drop_block_group(&mut self, start: u64) -> Result<()> {
        let bg = self.alloc.bgs.get(&start).cloned().ok_or(Error::NotFound)?;
        if bg.used != 0 {
            warn!(
                "btrfs: balance: block group {:#x} still has {} bytes used",
                start, bg.used
            );
            self.alloc.read_only.remove(&start);
            return Err(Error::NoSpace);
        }
        let chunk = self
            .vol
            .chunks()
            .iter()
            .find(|c| c.logical == start)
            .cloned()
            .ok_or(Error::Corrupt("block group without chunk"))?;
        let end = start + bg.len;
        self.alloc.bgs.remove(&start);
        self.alloc.read_only.remove(&start);
        self.alloc.free.remove_overlap(start, bg.len);
        self.alloc.fst_touched.remove_overlap(start, bg.len);
        let devid = self
            .vol
            .sb
            .dev_item()
            .ok_or(Error::Corrupt("dev item"))?
            .devid;
        let fst = self.has_free_space_tree();
        {
            let mut t = self.tree();
            t.delete(EXTENT_TREE, Key::new(start, BLOCK_GROUP_ITEM_KEY, bg.len))?;
            t.delete(
                CHUNK_TREE,
                Key::new(FIRST_CHUNK_TREE_OBJECTID, CHUNK_ITEM_KEY, start),
            )?;
            for s in &chunk.stripes {
                match t.delete(
                    DEV_TREE,
                    Key::new(s.devid.max(devid), DEV_EXTENT_KEY, s.offset),
                ) {
                    Ok(()) | Err(Error::NotFound) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        if fst {
            let mut old = Vec::new();
            self.tree().iter_from(
                crate::fst::FREE_SPACE_TREE,
                Key::new(start, 0, 0),
                |k, _| {
                    if k.objectid >= end {
                        return Ok(false);
                    }
                    if matches!(
                        k.item_type,
                        crate::fst::FREE_SPACE_INFO_KEY
                            | crate::fst::FREE_SPACE_EXTENT_KEY
                            | crate::fst::FREE_SPACE_BITMAP_KEY
                    ) {
                        old.push(*k);
                    }
                    Ok(true)
                },
            )?;
            for k in old {
                self.tree().delete(crate::fst::FREE_SPACE_TREE, k)?;
            }
        }
        if chunk.type_ & BLOCK_GROUP_SYSTEM != 0 {
            self.remove_sys_chunk(start)?;
        }
        for s in &chunk.stripes {
            self.alloc.dev_free.insert(s.offset, chunk.length);
        }
        for &off in SUPERBLOCK_OFFSETS.iter() {
            self.alloc
                .dev_free
                .remove_overlap(off, SUPERBLOCK_SIZE as u64);
        }
        self.alloc.dev_used_delta -= (chunk.length * chunk.stripes.len() as u64) as i64;
        self.sb_dirty = true;
        self.apply_pending()?;
        self.commit(true)?;
        self.vol.unregister_chunk(start);
        Ok(())
    }

    /// Take the system chunk at `logical` out of the superblock's array.
    fn remove_sys_chunk(&mut self, logical: u64) -> Result<()> {
        let size = get_u32(&self.vol.sb.raw, sb::OFF_SYS_CHUNK_ARRAY_SIZE) as usize;
        let base = sb::OFF_SYS_CHUNK_ARRAY;
        let arr = self.vol.sb.raw[base..base + size].to_vec();
        let mut out = Vec::with_capacity(size);
        let mut off = 0;
        while off + KEY_SIZE + CHUNK_ITEM_HDR_LEN <= arr.len() {
            let key = Key::read(&arr, off);
            let n = get_u16(&arr, off + KEY_SIZE + 44) as usize;
            let len = KEY_SIZE + CHUNK_ITEM_HDR_LEN + n * STRIPE_LEN;
            if off + len > arr.len() {
                return Err(Error::Corrupt("sys chunk array"));
            }
            if key.offset != logical {
                out.extend_from_slice(&arr[off..off + len]);
            }
            off += len;
        }
        self.vol.sb.raw[base..base + sb::SYS_CHUNK_ARRAY_LEN].fill(0);
        self.vol.sb.raw[base..base + out.len()].copy_from_slice(&out);
        put_u32(
            &mut self.vol.sb.raw,
            sb::OFF_SYS_CHUNK_ARRAY_SIZE,
            out.len() as u32,
        );
        Ok(())
    }
}
