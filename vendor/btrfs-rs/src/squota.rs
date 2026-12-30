//! Simple quotas (Linux's squota, `btrfs quota enable --simple`): each
//! extent counts, whole, to the one subvolume that owns it, in its level-0
//! qgroup and every qgroup above, `rfer` and `excl` alike. A data extent
//! names its owner in an inline `EXTENT_OWNER_REF` before its backrefs; a
//! tree block's owner is the tree it is in. Only extents of the enabling
//! generation or later count, exactly as `btrfs check --qgroup-report`
//! recounts them: data with an owner ref, skinny metadata items by header
//! owner, of fs trees only.

use alloc::vec::Vec;

use crate::fs::Btrfs;
use crate::qgroup::{is_fstree, qgroupid, EXTENT_OWNER_REF_KEY, STATUS_FLAG_SIMPLE_MODE};
use crate::structs::*;
use crate::Result;

/// Size of the inline owner ref (type byte included).
pub(crate) const OWNER_REF_LEN: usize = 1 + 8;

/// The owner a data extent item names, when it carries an owner ref.
pub(crate) fn data_owner(item: &[u8]) -> Option<u64> {
    let p = EXTENT_ITEM_LEN;
    (item.len() >= p + OWNER_REF_LEN && item[p] == EXTENT_OWNER_REF_KEY)
        .then(|| get_u64(item, p + 1))
}

/// Where a data extent item's backrefs start: after its owner ref, if any.
pub(crate) fn data_refs_start(item: &[u8]) -> usize {
    EXTENT_ITEM_LEN
        + if data_owner(item).is_some() {
            OWNER_REF_LEN
        } else {
            0
        }
}

impl Btrfs {
    /// The generation simple quotas were enabled at, `None` unless they are on.
    pub(crate) fn squota_enable_gen(&self) -> Option<u64> {
        self.quota
            .as_ref()
            .filter(|q| q.flags & STATUS_FLAG_SIMPLE_MODE != 0)
            .map(|q| q.enable_gen)
    }

    /// `len` bytes of an extent of generation `generation` owned by `root`
    /// came (`add`) or went. Nothing unless simple quotas are on and the
    /// extent is theirs to count.
    pub(crate) fn squota_delta(&mut self, root: u64, generation: u64, len: u64, add: bool) {
        let Some(enable_gen) = self.squota_enable_gen() else {
            return;
        };
        if generation < enable_gen || !is_fstree(root) {
            return;
        }
        let q = self.quota.as_mut().unwrap();
        if add && !q.groups.contains_key(&qgroupid(0, root)) {
            // A new subvolume's first block, allocated before its qgroup
            // is made: the qgroup comes with it.
            q.groups.entry(qgroupid(0, root)).or_default().dirty = true;
        }
        for id in Self::qgroups_of(q, root) {
            let g = q.groups.get_mut(&id).unwrap();
            if add {
                g.rfer = g.rfer.saturating_add(len);
                g.excl = g.excl.saturating_add(len);
            } else {
                g.rfer = g.rfer.saturating_sub(len);
                g.excl = g.excl.saturating_sub(len);
            }
            g.dirty = true;
        }
    }

    /// The data extent of item `item`, `len` bytes, is gone.
    pub(crate) fn squota_data_freed(&mut self, item: &[u8], len: u64) {
        if let Some(owner) = data_owner(item) {
            self.squota_delta(owner, get_u64(item, 8), len, false);
        }
    }

    /// The new data extent item for one backref `(root, objectid, offset)`
    /// of a fresh extent: with an owner ref first when simple quotas are on.
    pub(crate) fn new_data_extent_item(
        &self,
        generation: u64,
        root: u64,
        objectid: u64,
        offset: u64,
    ) -> Vec<u8> {
        let owner = self.squota_enable_gen().is_some();
        let lead = EXTENT_ITEM_LEN + if owner { OWNER_REF_LEN } else { 0 };
        let mut d = alloc::vec![0u8; lead + 1 + 28];
        put_u64(&mut d, 0, 1); // refs
        put_u64(&mut d, 8, generation);
        put_u64(&mut d, 16, EXTENT_FLAG_DATA);
        if owner {
            d[EXTENT_ITEM_LEN] = EXTENT_OWNER_REF_KEY;
            put_u64(&mut d, EXTENT_ITEM_LEN + 1, root);
        }
        d[lead] = EXTENT_DATA_REF_KEY;
        put_u64(&mut d, lead + 1, root);
        put_u64(&mut d, lead + 9, objectid);
        put_u64(&mut d, lead + 17, offset);
        put_u32(&mut d, lead + 25, 1); // count
        d
    }

    /// Count, from nothing, every extent simple quotas count: run when they
    /// are enabled, so that tree blocks made earlier in this generation
    /// count as `btrfs check` will count them.
    pub(crate) fn squota_count(&mut self) -> Result<()> {
        self.apply_pending()?;
        let Some(enable_gen) = self.squota_enable_gen() else {
            return Ok(());
        };
        let nodesize = self.vol.nodesize as u64;
        let mut found: Vec<(u64, u64, Option<u64>)> = Vec::new();
        self.tree().iter_from(EXTENT_TREE, Key::MIN, |k, d| {
            if d.len() >= EXTENT_ITEM_LEN && get_u64(d, 8) >= enable_gen {
                match k.item_type {
                    METADATA_ITEM_KEY => found.push((k.objectid, nodesize, None)),
                    EXTENT_ITEM_KEY if get_u64(d, 16) & EXTENT_FLAG_DATA != 0 => {
                        if let Some(o) = data_owner(d) {
                            found.push((k.objectid, k.offset, Some(o)));
                        }
                    }
                    _ => {}
                }
            }
            Ok(true)
        })?;
        for (bytenr, len, owner) in found {
            let owner = match owner {
                Some(o) => o,
                None => header::owner(&self.vol.read_block(bytenr)?),
            };
            self.squota_delta(owner, enable_gen, len, true);
        }
        Ok(())
    }
}
