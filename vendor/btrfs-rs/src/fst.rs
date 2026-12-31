//! Free space tree (`space_cache=v2`) maintenance.
//!
//! `mkfs.btrfs` has built a free space tree by default since btrfs-progs
//! 5.15. Linux trusts it (`FREE_SPACE_TREE_VALID`) to hand out extents, and
//! `btrfs check` compares it with the extent tree, so a volume this driver
//! changed must carry a tree that matches the allocator. The allocator's
//! in-memory free map is the truth: every allocation and free also marks its
//! range "touched", and at commit each touched range is rewritten in the tree
//! from the free map, widened to the tree's own extents that overlap or
//! touch it (the tree keeps free extents coalesced, as Linux does). Edits to
//! the tree allocate and free blocks themselves, which touches more ranges:
//! the commit loops until nothing is left.
//!
//! Block groups the tree records as bitmaps are rewritten whole as extents
//! the first time they are touched; Linux reads either form and converts
//! back when it sees fit.

use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use crate::fs::Btrfs;
use crate::structs::*;
use crate::{Error, Result};

pub const FREE_SPACE_TREE: u64 = 10;
pub const FREE_SPACE_INFO_KEY: u8 = 198;
pub const FREE_SPACE_EXTENT_KEY: u8 = 199;
pub const FREE_SPACE_BITMAP_KEY: u8 = 200;
const USING_BITMAPS: u32 = 1;
/// `BTRFS_STRIPE_LEN`: the unit `exclude_super_stripes` keeps out of the
/// free space around each superblock mirror.
const STRIPE_LEN: u64 = 64 * 1024;

impl Btrfs {
    /// Whether this volume has a free space tree we keep in step.
    pub(crate) fn has_free_space_tree(&mut self) -> bool {
        self.vol.sb.compat_ro_flags() & COMPAT_RO_FREE_SPACE_TREE != 0
            && self.tree().root(FREE_SPACE_TREE).is_ok()
    }

    /// Logical ranges of every block group that hold a superblock mirror
    /// (64 KiB stripes, as `exclude_super_stripes` computes them): never
    /// free space, never allocated, and left out of the free space tree.
    pub(crate) fn super_stripes(&self) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        for c in self.vol.chunks() {
            let end = c.logical + c.length;
            if c.logical < SUPERBLOCK_OFFSETS[0] {
                out.push((c.logical, (SUPERBLOCK_OFFSETS[0] - c.logical).min(c.length)));
            }
            // The stripe length: SINGLE and DUP map the whole chunk onto
            // each stripe, so a mirror's offset into the stripe is its
            // offset into the chunk.
            for s in &c.stripes {
                for &off in SUPERBLOCK_OFFSETS.iter() {
                    if off < s.offset || off >= s.offset + c.length {
                        continue;
                    }
                    let nr = (off - s.offset) / STRIPE_LEN;
                    let logical = c.logical + nr * STRIPE_LEN;
                    out.push((logical, STRIPE_LEN.min(end - logical)));
                }
            }
        }
        out
    }

    /// Bring the free space tree in line with the free map for every range
    /// touched since the last call.
    pub(crate) fn sync_free_space_tree(&mut self) -> Result<bool> {
        if self.alloc.fst_touched.is_empty() {
            return Ok(false);
        }
        if !self.fst_enabled {
            self.alloc.fst_touched = Default::default();
            return Ok(false);
        }
        let touched: Vec<(u64, u64)> = core::mem::take(&mut self.alloc.fst_touched)
            .iter()
            .collect();
        for (i, &(start, len)) in touched.iter().enumerate() {
            let end = start + len;
            let groups: Vec<(u64, u64)> = self
                .alloc
                .bgs
                .range(..end)
                .map(|(_, bg)| (bg.start, bg.len))
                .filter(|&(s, l)| s + l > start)
                .collect();
            for (bs, bl) in groups {
                if let Err(e) = self.fst_fix(bs, bl, start.max(bs), end.min(bs + bl)) {
                    // A commit refused (no room for the tree copies on a
                    // full volume) runs again later: what was not brought
                    // up to date stays to do, or the next commit writes a
                    // tree that disagrees with the extent tree (generic/334
                    // "cache appears valid but isn't").
                    for &(s, l) in &touched[i..] {
                        self.alloc.fst_touched.insert(s, l);
                    }
                    return Err(e);
                }
            }
        }
        Ok(true)
    }

    fn fst_fix(&mut self, bg: u64, bg_len: u64, a: u64, b: u64) -> Result<()> {
        let bg_end = bg + bg_len;
        let info_key = Key::new(bg, FREE_SPACE_INFO_KEY, bg_len);
        let (mut count, flags, existed) = match self.tree().get(FREE_SPACE_TREE, info_key)? {
            Some(d) if d.len() >= 8 => (get_u32(&d, 0) as i64, get_u32(&d, 4), true),
            Some(_) => return Err(Error::Corrupt("free space info")),
            None => (0, 0, false),
        };
        let old_count = count;
        let (mut a, mut b) = (a, b);
        // The tree's extent items in the range being rewritten.
        let mut old_ext: Vec<(u64, u64)> = Vec::new();
        if flags & USING_BITMAPS != 0 || !existed {
            // Rewrite the whole group as extents.
            a = bg;
            b = bg_end;
            let mut old = Vec::new();
            self.tree().iter_from(
                FREE_SPACE_TREE,
                Key::new(bg, FREE_SPACE_EXTENT_KEY, 0),
                |k, _| {
                    if k.objectid >= bg_end {
                        return Ok(false);
                    }
                    if k.item_type == FREE_SPACE_EXTENT_KEY || k.item_type == FREE_SPACE_BITMAP_KEY
                    {
                        old.push(*k);
                    }
                    Ok(true)
                },
            )?;
            for k in old {
                self.tree().delete(FREE_SPACE_TREE, k)?;
            }
            count = 0;
        } else {
            // Widen to the tree's extents that reach into or touch [a, b).
            loop {
                let prev = self
                    .tree()
                    .prev_item(FREE_SPACE_TREE, Key::new(a, FREE_SPACE_EXTENT_KEY, 0))?;
                match prev {
                    Some((k, _))
                        if k.item_type == FREE_SPACE_EXTENT_KEY
                            && k.objectid >= bg
                            && k.objectid < a
                            && k.objectid + k.offset >= a =>
                    {
                        a = k.objectid;
                    }
                    _ => break,
                }
            }
            let mut hi = b;
            self.tree().iter_from(
                FREE_SPACE_TREE,
                Key::new(a, FREE_SPACE_EXTENT_KEY, 0),
                |k, _| {
                    if k.objectid > hi || k.objectid >= bg_end {
                        return Ok(false);
                    }
                    if k.item_type == FREE_SPACE_EXTENT_KEY {
                        hi = hi.max(k.objectid + k.offset);
                        old_ext.push((k.objectid, k.offset));
                    }
                    Ok(true)
                },
            )?;
            b = hi.min(bg_end);
        }
        // What the extent tree leaves free in [a, b): the allocator's free
        // and pinned maps plus the superblock stripes it keeps for itself (Linux's tree
        // counts them free; its cache and `btrfs check` exclude them again).
        let mut want = crate::alloc_ext::RangeMap::default();
        for (s, l) in self.alloc.free.iter_overlapping(a, b) {
            want.insert(s, l);
        }
        // Pinned space is free in the trees this commit writes: only this
        // mount waits before handing it out (Linux's tree counts it free too).
        for (s, l) in self.alloc.pinned.iter_overlapping(a, b) {
            want.insert(s, l);
        }
        for (s, l) in self.alloc.committing.iter_overlapping(a, b) {
            want.insert(s, l);
        }
        for (s, l) in self.super_stripes() {
            want.insert(s, l);
        }
        let fresh: Vec<(u64, u64)> = want
            .iter_overlapping(a, b)
            .map(|(s, l)| (s.max(a), (s + l).min(b)))
            .filter(|&(s, e)| e > s)
            .map(|(s, e)| (s, e - s))
            .collect();
        // Only what differs is edited: an unchanged range costs no tree
        // edit, so the commit's loop (edits that allocate touch ranges in
        // turn) ends.
        let old_set: BTreeSet<(u64, u64)> = old_ext.iter().copied().collect();
        let fresh_set: BTreeSet<(u64, u64)> = fresh.iter().copied().collect();
        for &(s, l) in old_set.difference(&fresh_set) {
            self.tree()
                .delete(FREE_SPACE_TREE, Key::new(s, FREE_SPACE_EXTENT_KEY, l))?;
            count -= 1;
        }
        for &(s, l) in fresh_set.difference(&old_set) {
            self.tree()
                .insert(FREE_SPACE_TREE, Key::new(s, FREE_SPACE_EXTENT_KEY, l), &[])?;
            count += 1;
        }
        let mut info = [0u8; 8];
        put_u32(&mut info, 0, count.max(0) as u32);
        put_u32(&mut info, 4, 0);
        if !existed || count != old_count || flags != 0 {
            self.tree().set_item(FREE_SPACE_TREE, info_key, &info)?;
        }
        Ok(())
    }
}

impl Btrfs {
    /// The free space tree as a mount's options ask (`open_ctree`):
    /// `space_cache=v2` makes one where there is none, `clear_cache` builds
    /// it again from nothing, `clear_cache,nospace_cache` takes it away,
    /// and `nospace_cache` alone on a volume that has one is refused
    /// (`Invalid`: Linux's "cannot disable free space tree"). A read-only
    /// mount changes nothing.
    pub fn set_space_cache(&mut self, v2: bool, off: bool, clear: bool) -> Result<()> {
        let has = self.vol.sb.compat_ro_flags() & COMPAT_RO_FREE_SPACE_TREE != 0;
        if has && off && !clear {
            return Err(Error::Invalid);
        }
        if self.read_only {
            return Ok(());
        }
        let drop = has && clear;
        let make = (has && clear && !off) || (!has && v2 && !off);
        if !drop && !make {
            return Ok(());
        }
        self.prepare_mutation()?;
        if drop {
            self.remove_free_space_tree()?;
        }
        if make {
            self.create_free_space_tree()?;
        }
        self.commit(true)
    }

    fn remove_free_space_tree(&mut self) -> Result<()> {
        self.fst_enabled = false;
        self.alloc.fst_touched = Default::default();
        if self.tree().root(FREE_SPACE_TREE).is_ok() {
            loop {
                let first = self
                    .tree()
                    .find_first_in_range(FREE_SPACE_TREE, Key::MIN, Key::MAX)?;
                let Some((k, _)) = first else { break };
                self.tree().delete(FREE_SPACE_TREE, k)?;
                self.apply_pending()?;
            }
            let (bytenr, level) = self.tree().root(FREE_SPACE_TREE)?;
            self.alloc
                .free_tree_block(bytenr, FREE_SPACE_TREE, level, BLOCK_GROUP_METADATA)?;
            self.vol.forget_block(bytenr);
            self.tree()
                .delete(ROOT_TREE, Key::new(FREE_SPACE_TREE, ROOT_ITEM_KEY, 0))?;
            self.roots.remove(&FREE_SPACE_TREE);
            self.apply_pending()?;
            // What freeing those blocks touched is no tree's business now.
            self.alloc.fst_touched = Default::default();
        }
        let flags = self.vol.sb.compat_ro_flags();
        self.vol.sb.set_compat_ro_flags(
            flags & !(COMPAT_RO_FREE_SPACE_TREE | COMPAT_RO_FREE_SPACE_TREE_VALID),
        );
        self.sb_dirty = true;
        Ok(())
    }

    fn create_free_space_tree(&mut self) -> Result<()> {
        let generation = self.vol.transid;
        let bytenr = self.tree().new_empty_tree(FREE_SPACE_TREE, generation)?;
        let mut item = alloc::vec![0u8; ROOT_ITEM_LEN];
        put_u64(&mut item, 160, generation);
        put_u64(&mut item, 176, bytenr);
        put_u32(&mut item, 216, 1); // refs
        item[238] = 0; // level
        put_u64(&mut item, 239, generation); // generation_v2
        self.tree().insert(
            ROOT_TREE,
            Key::new(FREE_SPACE_TREE, ROOT_ITEM_KEY, 0),
            &item,
        )?;
        self.apply_pending()?;
        let flags = self.vol.sb.compat_ro_flags();
        self.vol.sb.set_compat_ro_flags(
            flags | COMPAT_RO_FREE_SPACE_TREE | COMPAT_RO_FREE_SPACE_TREE_VALID,
        );
        self.sb_dirty = true;
        self.fst_enabled = true;
        // Every group is written whole by the commit (`fst_fix`: no info item
        // yet).
        let groups: Vec<(u64, u64)> = self
            .alloc
            .bgs
            .values()
            .map(|bg| (bg.start, bg.len))
            .collect();
        for (s, l) in groups {
            self.alloc.fst_touched.insert(s, l);
        }
        Ok(())
    }
}
