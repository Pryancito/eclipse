//! B-tree engine: search, range iteration and copy-on-write editing.
//!
//! A block is edited only once it belongs to the running transaction
//! (`Volume::transid`). One of an older generation is what the superblock
//! on the device may point at, so the first edit of it in a transaction
//! copies it to a new block and points its parent at the copy, all the way
//! up to the root (Linux's `btrfs_cow_block`); the old block is freed but
//! stays pinned until a superblock that no longer uses it is on the device
//! (see [`crate::alloc_ext::FreeSpace::release`]). A power cut at any point
//! then finds either the old trees or the new ones whole. Structural
//! changes (splits, new/freed blocks) go through the in-memory allocator,
//! which records the extent-tree bookkeeping to be applied by the caller
//! afterwards (see [`crate::alloc_ext`]).

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::alloc_ext::FreeSpace;
use crate::structs::*;
use crate::volume::Volume;
use crate::{Error, Result};

/// Cached root pointers: tree id → (bytenr, level).
pub type RootCache = BTreeMap<u64, (u64, u8)>;

/// Borrowed editing context over a mounted volume.
pub struct Tree<'a> {
    pub vol: &'a mut Volume,
    pub roots: &'a mut RootCache,
    pub alloc: &'a mut FreeSpace,
}

/// One step of a root→leaf path.
#[derive(Debug, Clone, Copy)]
pub struct PathElem {
    pub bytenr: u64,
    pub slot: usize,
    pub level: u8,
}

enum DeleteOutcome {
    Done,
    /// The child block ended up empty and has been freed; remove its pointer.
    Empty,
}

impl<'a> Tree<'a> {
    // -- roots --------------------------------------------------------------

    /// Resolve the root (bytenr, level) of `tree`.
    pub fn root(&mut self, tree: u64) -> Result<(u64, u8)> {
        if let Some(&r) = self.roots.get(&tree) {
            return Ok(r);
        }
        let r = match tree {
            ROOT_TREE => (self.vol.sb.root(), self.vol.sb.root_level()),
            CHUNK_TREE => (self.vol.sb.chunk_root(), self.vol.sb.chunk_root_level()),
            _ => {
                let (key, data) = self
                    .find_first_in_range(
                        ROOT_TREE,
                        Key::new(tree, ROOT_ITEM_KEY, 0),
                        Key::new(tree, ROOT_ITEM_KEY, u64::MAX),
                    )?
                    .ok_or(Error::NotFound)?;
                let _ = key;
                let item = RootItem::parse(&data).ok_or(Error::Corrupt("root item"))?;
                (item.bytenr, item.level)
            }
        };
        self.roots.insert(tree, r);
        Ok(r)
    }

    /// Persist a new root pointer for `tree`.
    ///
    /// Whatever points at a root also records the generation the root block
    /// carries, and readers (Linux, `btrfs check`) refuse a root whose header
    /// says otherwise ("parent transid verify failed"). A new root (the tree
    /// grew a level) is stamped with the current generation and a collapsed
    /// one keeps its own, so the pointer's copy follows the block: the root
    /// item's `generation`/`generation_v2` and the superblock's chunk root
    /// generation. The root tree's root is checked against the superblock
    /// generation itself, so there the block is restamped instead.
    pub(crate) fn set_tree_root(&mut self, tree: u64, bytenr: u64, level: u8) -> Result<()> {
        // The root tree's root is checked against the generation of the
        // superblock that commits it, so it is always a block of the running
        // transaction: a collapsed root (a child of an older one) is copied.
        let bytenr = if tree == ROOT_TREE {
            self.cow(tree, bytenr, level)?
        } else {
            bytenr
        };
        self.roots.insert(tree, (bytenr, level));
        let block_gen = {
            let b = self.vol.read_block(bytenr)?;
            header::generation(&b)
        };
        match tree {
            ROOT_TREE => {
                self.vol.sb.set_root(bytenr);
                self.vol.sb.set_root_level(level);
            }
            CHUNK_TREE => {
                self.vol.sb.set_chunk_root(bytenr);
                self.vol.sb.set_chunk_root_level(level);
                self.vol.sb.set_chunk_root_generation(block_gen);
            }
            _ => {
                let key = self
                    .find_first_in_range(
                        ROOT_TREE,
                        Key::new(tree, ROOT_ITEM_KEY, 0),
                        Key::new(tree, ROOT_ITEM_KEY, u64::MAX),
                    )?
                    .ok_or(Error::Corrupt("missing root item"))?
                    .0;
                self.update_in_place(ROOT_TREE, key, |data| {
                    put_u64(data, 160, block_gen);
                    put_u64(data, 176, bytenr);
                    data[238] = level;
                    // generation_v2 (only in the full-size item).
                    if data.len() >= 247 {
                        put_u64(data, 239, block_gen);
                    }
                })?;
            }
        }
        Ok(())
    }

    // -- copy-on-write --------------------------------------------------------

    /// The block at `bytenr` made writable in the running transaction: the
    /// block itself when it already belongs to it, otherwise a copy at a
    /// new address (the old one freed, pinned until the commit). The caller
    /// points whatever pointed at `bytenr` at the result.
    pub(crate) fn cow(&mut self, tree: u64, bytenr: u64, level: u8) -> Result<u64> {
        let block = self.read_at_level(bytenr, level)?;
        let transid = self.vol.transid;
        if header::generation(&block) == transid {
            return Ok(bytenr);
        }
        let owner = header::owner(&block);
        let new = self
            .alloc
            .alloc_tree_block(owner, level, self.meta_flags(tree))?;
        let mut b = (*block).clone();
        drop(block);
        header::set_bytenr(&mut b, new);
        header::set_generation(&mut b, transid);
        header::set_flags(&mut b, HEADER_FLAG_WRITTEN | BACKREF_REV_MIXED);
        self.vol.write_block(new, b)?;
        self.alloc
            .free_tree_block(bytenr, owner, level, self.meta_flags(tree))?;
        self.vol.forget_block(bytenr);
        Ok(new)
    }

    /// The root of `tree` made writable (see [`Self::cow`]), recorded where
    /// the root is kept when it moved.
    pub(crate) fn cow_root(&mut self, tree: u64) -> Result<(u64, u8)> {
        let (root, level) = self.root(tree)?;
        let new = self.cow(tree, root, level)?;
        if new != root {
            self.set_tree_root(tree, new, level)?;
        }
        Ok((new, level))
    }

    /// Child `slot` of the writable node `parent` made writable, the node
    /// pointing at the copy before anything else happens: an edit that
    /// then fails leaves a tree whose pointers and extent items agree.
    fn cow_child(&mut self, tree: u64, parent: u64, slot: usize, level: u8) -> Result<u64> {
        let child = {
            let b = self.vol.read_block(parent)?;
            node::blockptr(&b, slot)
        };
        let new = self.cow(tree, child, level)?;
        let transid = self.vol.transid;
        let pb = self.vol.read_block(parent)?;
        if new != child || node::generation(&pb, slot) != transid {
            let mut b = (*pb).clone();
            drop(pb);
            node::set_blockptr(&mut b, slot, new);
            node::set_generation(&mut b, slot, transid);
            self.vol.write_block(parent, b)?;
        }
        Ok(new)
    }

    /// [`Self::search`], with every block of the path made writable: the
    /// path's addresses are the copies.
    pub(crate) fn search_cow(&mut self, tree: u64, key: Key) -> Result<(Vec<PathElem>, bool)> {
        let (mut path, exact) = self.search(tree, key)?;
        let transid = self.vol.transid;
        let mut all_new = true;
        for e in &path {
            let b = self.vol.read_block(e.bytenr)?;
            if header::generation(&b) != transid {
                all_new = false;
                break;
            }
        }
        if all_new {
            return Ok((path, exact));
        }
        let (root, _) = self.cow_root(tree)?;
        path[0].bytenr = root;
        for i in 1..path.len() {
            let parent = path[i - 1];
            path[i].bytenr = self.cow_child(tree, parent.bytenr, parent.slot, path[i].level)?;
        }
        Ok((path, exact))
    }

    // -- search -------------------------------------------------------------

    /// Read the block a descent reached, refusing it unless it is at the
    /// `level` the descent expects there.
    ///
    /// A block's level is what decides whether its slots are read as node
    /// pointers or as leaf items, and both come off the disk. Taking the
    /// block's own word for it lets a crafted node point at itself (a walk
    /// that never reaches a leaf) or at another node where a leaf belongs (a
    /// node's bytes read as item extents, and a slice past the block). The
    /// expected level drops by exactly one per step down from the root's,
    /// so every descent that checks it ends within `root level + 1` reads.
    fn read_at_level(&mut self, bytenr: u64, level: u8) -> Result<Arc<Vec<u8>>> {
        let block = self.vol.read_block(bytenr)?;
        if header::level(&block) != level {
            return Err(Error::Corrupt("tree level mismatch"));
        }
        Ok(block)
    }

    /// Descend from the root towards `key`. Returns the path (root..leaf) and
    /// whether the leaf contains `key` exactly; the leaf slot is the position
    /// of the match or the insertion point (possibly == nritems).
    pub fn search(&mut self, tree: u64, key: Key) -> Result<(Vec<PathElem>, bool)> {
        let (mut bytenr, mut level) = self.root(tree)?;
        let mut path = Vec::new();
        loop {
            let block = self.read_at_level(bytenr, level)?;
            let n = header::nritems(&block) as usize;
            if level == 0 {
                // First slot with leaf_key >= key.
                let mut lo = 0usize;
                let mut hi = n;
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    if leaf::key(&block, mid) < key {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                let exact = lo < n && leaf::key(&block, lo) == key;
                path.push(PathElem {
                    bytenr,
                    slot: lo,
                    level,
                });
                return Ok((path, exact));
            }
            // Last slot with node_key <= key (or 0).
            let mut lo = 0usize;
            let mut hi = n;
            while lo < hi {
                let mid = (lo + hi) / 2;
                if node::key(&block, mid) <= key {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            let slot = lo.saturating_sub(1);
            path.push(PathElem {
                bytenr,
                slot,
                level,
            });
            bytenr = node::blockptr(&block, slot);
            level -= 1;
        }
    }

    /// Exact lookup; returns the item data.
    pub fn get(&mut self, tree: u64, key: Key) -> Result<Option<Vec<u8>>> {
        let (path, exact) = self.search(tree, key)?;
        if !exact {
            return Ok(None);
        }
        let last = path.last().unwrap();
        let block = self.vol.read_block(last.bytenr)?;
        Ok(Some(leaf::data(&block, last.slot).to_vec()))
    }

    /// First item with `lo <= key <= hi`, if any.
    pub fn find_first_in_range(
        &mut self,
        tree: u64,
        lo: Key,
        hi: Key,
    ) -> Result<Option<(Key, Vec<u8>)>> {
        let mut out = None;
        self.iter_from(tree, lo, |k, data| {
            if *k <= hi {
                out = Some((*k, data.to_vec()));
            }
            Ok(false)
        })?;
        Ok(out)
    }

    /// Iterate items with key >= `from` in order, until the callback returns
    /// `false` or the tree is exhausted. The tree must not be modified from
    /// inside the callback.
    pub fn iter_from<F>(&mut self, tree: u64, from: Key, mut f: F) -> Result<()>
    where
        F: FnMut(&Key, &[u8]) -> Result<bool>,
    {
        let (mut path, _) = self.search(tree, from)?;
        loop {
            let last = *path.last().unwrap();
            let block = self.vol.read_block(last.bytenr)?;
            let n = header::nritems(&block) as usize;
            for slot in last.slot..n {
                let key = leaf::key(&block, slot);
                if !f(&key, leaf::data(&block, slot))? {
                    return Ok(());
                }
            }
            drop(block);
            match self.next_leaf(path)? {
                Some(p) => path = p,
                None => return Ok(()),
            }
        }
    }

    /// Advance a search path to the first slot of the next leaf, or `None`
    /// when the current leaf is the rightmost one.
    fn next_leaf(&mut self, mut path: Vec<PathElem>) -> Result<Option<Vec<PathElem>>> {
        path.pop(); // leaf
        while let Some(mut elem) = path.pop() {
            let block = self.vol.read_block(elem.bytenr)?;
            let n = header::nritems(&block) as usize;
            if elem.slot + 1 >= n {
                continue;
            }
            elem.slot += 1;
            let mut bytenr = node::blockptr(&block, elem.slot);
            let mut level = elem.level - 1;
            drop(block);
            path.push(elem);
            loop {
                // Every block on the way down, the leaf included: the caller
                // reads the last one as a leaf.
                let b = self.read_at_level(bytenr, level)?;
                if level == 0 {
                    path.push(PathElem {
                        bytenr,
                        slot: 0,
                        level: 0,
                    });
                    return Ok(Some(path));
                }
                path.push(PathElem {
                    bytenr,
                    slot: 0,
                    level,
                });
                bytenr = node::blockptr(&b, 0);
                level -= 1;
            }
        }
        Ok(None)
    }

    /// Greatest item with key <= `key`, if any.
    pub fn prev_item(&mut self, tree: u64, key: Key) -> Result<Option<(Key, Vec<u8>)>> {
        let (path, exact) = self.search(tree, key)?;
        let last = path.last().unwrap();
        let block = self.vol.read_block(last.bytenr)?;
        if exact {
            return Ok(Some((key, leaf::data(&block, last.slot).to_vec())));
        }
        if last.slot > 0 {
            let k = leaf::key(&block, last.slot - 1);
            return Ok(Some((k, leaf::data(&block, last.slot - 1).to_vec())));
        }
        // Walk to the rightmost item of the left sibling subtree. The level
        // is the one the path says each block is at, not the block's own
        // word: a node whose last pointer names itself would otherwise be
        // walked for ever (and `read_block` caches, so not even slowly).
        for elem in path.iter().rev().skip(1) {
            if elem.slot > 0 {
                let block = self.read_at_level(elem.bytenr, elem.level)?;
                let mut bytenr = node::blockptr(&block, elem.slot - 1);
                // A path element above the leaf is a node, so level >= 1.
                let mut level = elem.level - 1;
                loop {
                    let b = self.read_at_level(bytenr, level)?;
                    let n = header::nritems(&b) as usize;
                    if n == 0 {
                        return Ok(None);
                    }
                    if level == 0 {
                        let k = leaf::key(&b, n - 1);
                        return Ok(Some((k, leaf::data(&b, n - 1).to_vec())));
                    }
                    bytenr = node::blockptr(&b, n - 1);
                    level -= 1;
                }
            }
        }
        Ok(None)
    }

    // -- block (re)construction ----------------------------------------------

    fn leaf_items(&mut self, bytenr: u64) -> Result<Vec<(Key, Vec<u8>)>> {
        let block = self.vol.read_block(bytenr)?;
        let n = header::nritems(&block) as usize;
        let mut items = Vec::with_capacity(n + 1);
        for slot in 0..n {
            items.push((leaf::key(&block, slot), leaf::data(&block, slot).to_vec()));
        }
        Ok(items)
    }

    fn node_ptrs(&mut self, bytenr: u64) -> Result<Vec<(Key, u64, u64)>> {
        let block = self.vol.read_block(bytenr)?;
        let n = header::nritems(&block) as usize;
        let mut ptrs = Vec::with_capacity(n + 1);
        for slot in 0..n {
            ptrs.push((
                node::key(&block, slot),
                node::blockptr(&block, slot),
                node::generation(&block, slot),
            ));
        }
        Ok(ptrs)
    }

    fn header_template(&self, tree: u64, bytenr: u64, generation: u64, level: u8) -> Vec<u8> {
        let mut b = alloc::vec![0u8; self.vol.nodesize];
        self.set_header(&mut b, tree, bytenr, generation, level);
        b
    }

    /// The header every block this code writes gets, all but `nritems`;
    /// the checksum is left zero, for the flush to fill.
    fn set_header(&self, b: &mut [u8], tree: u64, bytenr: u64, generation: u64, level: u8) {
        b[header::OFF_CSUM..header::OFF_FSID].fill(0);
        let fsid = self.vol.sb.fsid();
        b[header::OFF_FSID..header::OFF_FSID + 16].copy_from_slice(&fsid);
        b[header::OFF_CHUNK_TREE_UUID..header::OFF_CHUNK_TREE_UUID + 16]
            .copy_from_slice(&self.vol.chunk_tree_uuid);
        header::set_bytenr(b, bytenr);
        header::set_flags(b, HEADER_FLAG_WRITTEN | BACKREF_REV_MIXED);
        header::set_generation(b, generation);
        header::set_owner(b, tree);
        header::set_level(b, level);
    }

    fn write_leaf(
        &mut self,
        tree: u64,
        bytenr: u64,
        generation: u64,
        items: &[(Key, Vec<u8>)],
    ) -> Result<()> {
        let nodesize = self.vol.nodesize;
        let mut b = self.header_template(tree, bytenr, generation, 0);
        header::set_nritems(&mut b, items.len() as u32);
        let mut data_off = nodesize - HEADER_SIZE;
        for (slot, (key, data)) in items.iter().enumerate() {
            data_off = data_off
                .checked_sub(data.len())
                .ok_or(Error::Corrupt("leaf overflow"))?;
            leaf::set_key(&mut b, slot, key);
            leaf::set_data_off(&mut b, slot, data_off);
            leaf::set_data_size(&mut b, slot, data.len());
            b[HEADER_SIZE + data_off..HEADER_SIZE + data_off + data.len()].copy_from_slice(data);
        }
        if HEADER_SIZE + items.len() * ITEM_SIZE > HEADER_SIZE + data_off {
            return Err(Error::Corrupt("leaf overflow"));
        }
        self.vol.write_block(bytenr, b)
    }

    /// Write leaf `bytenr` again as its current items with one `edit`, read
    /// straight from the block: no list of copied items, which was most of
    /// the cost of an insert or delete into a full leaf. `Ok(false)` when
    /// the edited items do not fit in one leaf (nothing written).
    fn edit_leaf(&mut self, tree: u64, bytenr: u64, edit: LeafEdit<'_>) -> Result<bool> {
        let old = self.vol.read_block(bytenr)?;
        let mut b = self.header_template(tree, bytenr, self.vol.transid, 0);
        if !edit_leaf_into(&old, &mut b, edit) {
            return Ok(false);
        }
        drop(old);
        self.vol.write_block(bytenr, b)?;
        Ok(true)
    }

    /// A new tree of one empty leaf, owned by `tree`: its root block. The
    /// caller records it in the root tree.
    pub fn new_empty_tree(&mut self, tree: u64, generation: u64) -> Result<u64> {
        let bytenr = self
            .alloc
            .alloc_tree_block(tree, 0, self.meta_flags(tree))?;
        self.write_leaf(tree, bytenr, generation, &[])?;
        Ok(bytenr)
    }

    fn write_node(
        &mut self,
        tree: u64,
        bytenr: u64,
        generation: u64,
        level: u8,
        ptrs: &[(Key, u64, u64)],
    ) -> Result<()> {
        let mut b = self.header_template(tree, bytenr, generation, level);
        header::set_nritems(&mut b, ptrs.len() as u32);
        for (slot, (key, ptr, gen)) in ptrs.iter().enumerate() {
            node::set_key(&mut b, slot, key);
            node::set_blockptr(&mut b, slot, *ptr);
            node::set_generation(&mut b, slot, *gen);
        }
        self.vol.write_block(bytenr, b)
    }

    /// Make `edit` to node `bytenr` in its block as it stands, with the
    /// header [`Self::write_node`] gives: `false`, and nothing written,
    /// when it is an insert into a full node, which has to split.
    ///
    /// The rebuild this replaces read every pointer of the node into a
    /// list and wrote them all back, at every level of every insert and
    /// delete: with a few hundred pointers a node, that was most of what a
    /// small insert cost (generic/531, 20000 `O_TMPFILE` files).
    fn edit_node(
        &mut self,
        tree: u64,
        bytenr: u64,
        generation: u64,
        level: u8,
        edit: NodeEdit,
    ) -> Result<bool> {
        let block = self.vol.read_block(bytenr)?;
        let mut b = (*block).clone();
        drop(block);
        if !edit_node_into(&mut b, self.vol.nodesize, edit) {
            return Ok(false);
        }
        self.set_header(&mut b, tree, bytenr, generation, level);
        self.vol.write_block(bytenr, b)?;
        Ok(true)
    }

    fn items_size(items: &[(Key, Vec<u8>)]) -> usize {
        items.iter().map(|(_, d)| ITEM_SIZE + d.len()).sum()
    }

    pub(crate) fn leaf_capacity(&self) -> usize {
        self.vol.nodesize - HEADER_SIZE
    }

    /// Owner-appropriate block-group flags for a tree's blocks.
    fn meta_flags(&self, tree: u64) -> u64 {
        if tree == CHUNK_TREE {
            BLOCK_GROUP_SYSTEM
        } else {
            BLOCK_GROUP_METADATA
        }
    }

    // -- insertion ------------------------------------------------------------

    /// Insert a new item; fails with `Exists` if the key is present.
    pub fn insert(&mut self, tree: u64, key: Key, data: &[u8]) -> Result<()> {
        if ITEM_SIZE + data.len() > self.leaf_capacity() {
            return Err(Error::Invalid);
        }
        // A leaf with no room on either side of the new item is split
        // where it goes, without it, and the insert made again: the item
        // then starts or ends a leaf, alone if it must.
        for _ in 0..3 {
            if self.insert_once(tree, key, data)? {
                return Ok(());
            }
        }
        Err(Error::Corrupt("unsplittable leaf"))
    }

    /// One descent of [`Self::insert`]: `false` when the leaf was only split.
    fn insert_once(&mut self, tree: u64, key: Key, data: &[u8]) -> Result<bool> {
        let (root_bytenr, root_level) = self.cow_root(tree)?;
        let (split, inserted) = self.insert_rec(tree, root_bytenr, root_level, key, data)?;
        if let Some((split_key, split_ptr)) = split {
            // Grow the tree: new root with the old root and the new sibling.
            let old = self.vol.read_block(root_bytenr)?;
            let old_key0 = if root_level == 0 {
                leaf::key(&old, 0)
            } else {
                node::key(&old, 0)
            };
            let old_gen = header::generation(&old);
            drop(old);
            let gen = self.vol.transid;
            let new_root =
                self.alloc
                    .alloc_tree_block(tree, root_level + 1, self.meta_flags(tree))?;
            self.write_node(
                tree,
                new_root,
                gen,
                root_level + 1,
                &[
                    (old_key0, root_bytenr, old_gen),
                    (split_key, split_ptr, gen),
                ],
            )?;
            self.set_tree_root(tree, new_root, root_level + 1)?;
        }
        Ok(inserted)
    }

    /// Recursive insert; returns `Some((first_key, bytenr))` when the block at
    /// this level split and the new right sibling must be linked by the caller.
    fn insert_rec(
        &mut self,
        tree: u64,
        bytenr: u64,
        level: u8,
        key: Key,
        data: &[u8],
    ) -> Result<(Option<(Key, u64)>, bool)> {
        // The level this descent expects, checked before the block is read
        // as a leaf or as a node: see `read_at_level`.
        let block = self.read_at_level(bytenr, level)?;
        if level == 0 {
            drop(block);
            return self.leaf_insert(tree, bytenr, key, data);
        }
        let n = header::nritems(&block) as usize;
        let mut lo = 0usize;
        let mut hi = n;
        while lo < hi {
            let mid = (lo + hi) / 2;
            if node::key(&block, mid) <= key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let slot = lo.saturating_sub(1);
        drop(block);
        let child = self.cow_child(tree, bytenr, slot, level - 1)?;

        let (split, inserted) = self.insert_rec(tree, child, level - 1, key, data)?;

        // Refresh the separator key for the child (covers inserts at slot 0).
        let child_block = self.vol.read_block(child)?;
        let child_key0 = if level == 1 {
            leaf::key(&child_block, 0)
        } else {
            node::key(&child_block, 0)
        };
        drop(child_block);
        let generation = self.vol.transid;
        let edit = match split {
            None => NodeEdit::Key(slot, child_key0),
            Some((key, ptr)) => NodeEdit::Insert {
                slot,
                key0: child_key0,
                key,
                ptr,
                generation,
            },
        };
        if self.edit_node(tree, bytenr, generation, level, edit)? {
            return Ok((None, inserted));
        }
        // A full node: split, from its pointers.
        let mut ptrs = self.node_ptrs(bytenr)?;
        ptrs[slot].0 = child_key0;

        let result = if let Some((new_key, new_ptr)) = split {
            ptrs.insert(slot + 1, (new_key, new_ptr, generation));
            if ptrs.len() <= node::max_items(self.vol.nodesize) {
                None
            } else {
                let mid = ptrs.len() / 2;
                let right: Vec<_> = ptrs.split_off(mid);
                let right_key0 = right[0].0;
                let gen = generation;
                let right_bytenr =
                    self.alloc
                        .alloc_tree_block(tree, level, self.meta_flags(tree))?;
                self.write_node(tree, right_bytenr, gen, level, &right)?;
                Some((right_key0, right_bytenr))
            }
        } else {
            None
        };
        self.write_node(tree, bytenr, generation, level, &ptrs)?;
        Ok((result, inserted))
    }

    fn leaf_insert(
        &mut self,
        tree: u64,
        bytenr: u64,
        key: Key,
        data: &[u8],
    ) -> Result<(Option<(Key, u64)>, bool)> {
        let slot = {
            let block = self.vol.read_block(bytenr)?;
            match leaf_slot(&block, &key) {
                Ok(_) => return Err(Error::Exists),
                Err(s) => s,
            }
        };
        if self.edit_leaf(tree, bytenr, LeafEdit::Insert(slot, key, data))? {
            return Ok((None, true));
        }
        let mut items = self.leaf_items(bytenr)?;
        let generation = self.vol.transid;
        items.insert(slot, (key, data.to_vec()));
        let capacity = self.leaf_capacity();
        // Split. Sequential append (slot at the end) keeps the left leaf full;
        // otherwise split around half of the byte usage.
        let split_at = if slot == items.len() - 1 {
            items.len() - 1
        } else {
            let total = Self::items_size(&items);
            let mut acc = 0usize;
            let mut at = items.len() - 1;
            for (i, (_, d)) in items.iter().enumerate() {
                acc += ITEM_SIZE + d.len();
                if acc > total / 2 {
                    at = (i + 1).min(items.len() - 1);
                    break;
                }
            }
            at.max(1)
        };
        let mut right: Vec<_> = items.split_off(split_at);
        let mut inserted = true;
        if Self::items_size(&items) > capacity || Self::items_size(&right) > capacity {
            // No cut fits with the new item in: cut where it goes, leave it
            // out, and let the caller insert it again.
            items.append(&mut right);
            if slot == 0 || slot == items.len() - 1 {
                // First or last: alone in a leaf of its own, the old
                // items (which fitted) in the other.
                let at = if slot == 0 { 1 } else { slot };
                right = items.split_off(at);
            } else {
                items.remove(slot);
                right = items.split_off(slot);
                inserted = false;
            }
            if Self::items_size(&items) > capacity || Self::items_size(&right) > capacity {
                return Err(Error::Corrupt("unsplittable leaf"));
            }
        }
        let right_key0 = right[0].0;
        let gen = generation;
        let right_bytenr = self
            .alloc
            .alloc_tree_block(tree, 0, self.meta_flags(tree))?;
        self.write_leaf(tree, right_bytenr, gen, &right)?;
        self.write_leaf(tree, bytenr, generation, &items)?;
        Ok((Some((right_key0, right_bytenr)), inserted))
    }

    // -- deletion -------------------------------------------------------------

    /// Delete the item with `key`; `NotFound` if absent.
    pub fn delete(&mut self, tree: u64, key: Key) -> Result<()> {
        let (root_bytenr, root_level) = self.cow_root(tree)?;
        match self.delete_rec(tree, root_bytenr, root_level, key)? {
            DeleteOutcome::Empty if root_level > 0 => {
                // The root node lost all its children. Replace it with an
                // empty leaf so the tree stays valid.
                let gen = self.vol.transid;
                self.write_leaf(tree, root_bytenr, gen, &[])?;
                self.set_tree_root(tree, root_bytenr, 0)?;
            }
            _ => {}
        }
        // Collapse a chain of single-child root nodes.
        loop {
            let (root_bytenr, root_level) = self.root(tree)?;
            if root_level == 0 {
                break;
            }
            let block = self.vol.read_block(root_bytenr)?;
            if header::nritems(&block) != 1 {
                break;
            }
            let child = node::blockptr(&block, 0);
            let child_level = root_level - 1;
            drop(block);
            self.set_tree_root(tree, child, child_level)?;
            self.alloc
                .free_tree_block(root_bytenr, tree, root_level, self.meta_flags(tree))?;
            self.vol.forget_block(root_bytenr);
        }
        Ok(())
    }

    fn delete_rec(&mut self, tree: u64, bytenr: u64, level: u8, key: Key) -> Result<DeleteOutcome> {
        // As in `insert_rec`: the expected level, before the block is read.
        let block = self.read_at_level(bytenr, level)?;
        if level == 0 {
            let slot = leaf_slot(&block, &key).map_err(|_| Error::NotFound)?;
            let left = header::nritems(&block) as usize - 1;
            drop(block);
            self.edit_leaf(tree, bytenr, LeafEdit::Remove(slot))?;
            return Ok(if left == 0 {
                DeleteOutcome::Empty
            } else {
                DeleteOutcome::Done
            });
        }
        let n = header::nritems(&block) as usize;
        let mut lo = 0usize;
        let mut hi = n;
        while lo < hi {
            let mid = (lo + hi) / 2;
            if node::key(&block, mid) <= key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let slot = lo.saturating_sub(1);
        drop(block);
        let child = self.cow_child(tree, bytenr, slot, level - 1)?;

        let outcome = self.delete_rec(tree, child, level - 1, key)?;
        let generation = self.vol.transid;
        let edit = match outcome {
            DeleteOutcome::Empty => {
                self.alloc
                    .free_tree_block(child, tree, level - 1, self.meta_flags(tree))?;
                self.vol.forget_block(child);
                NodeEdit::Remove(slot)
            }
            DeleteOutcome::Done => {
                let child_block = self.vol.read_block(child)?;
                let child_key0 = if level == 1 {
                    leaf::key(&child_block, 0)
                } else {
                    node::key(&child_block, 0)
                };
                drop(child_block);
                NodeEdit::Key(slot, child_key0)
            }
        };
        // A removal never needs room, so the edit is always made.
        self.edit_node(tree, bytenr, generation, level, edit)?;
        let left = header::nritems(&*self.vol.read_block(bytenr)?);
        Ok(if left == 0 {
            DeleteOutcome::Empty
        } else {
            DeleteOutcome::Done
        })
    }

    // -- updates --------------------------------------------------------------

    /// Modify an existing item's data in place (same size).
    pub fn update_in_place<F>(&mut self, tree: u64, key: Key, f: F) -> Result<()>
    where
        F: FnOnce(&mut [u8]),
    {
        let (path, exact) = self.search_cow(tree, key)?;
        if !exact {
            return Err(Error::NotFound);
        }
        let last = path.last().unwrap();
        let block = self.vol.read_block(last.bytenr)?;
        let mut b = (*block).clone();
        drop(block);
        f(leaf::data_mut(&mut b, last.slot));
        self.vol.write_block(last.bytenr, b)
    }

    /// Replace an item's data, resizing as needed (delete+insert fallback when
    /// the leaf is full).
    pub fn set_item(&mut self, tree: u64, key: Key, data: &[u8]) -> Result<()> {
        if !self.search(tree, key)?.1 {
            return self.insert(tree, key, data);
        }
        let (path, _) = self.search_cow(tree, key)?;
        let last = path.last().unwrap();
        let block = self.vol.read_block(last.bytenr)?;
        let old_size = leaf::data_size(&block, last.slot);
        if old_size == data.len() {
            let mut b = (*block).clone();
            drop(block);
            leaf::data_mut(&mut b, last.slot).copy_from_slice(data);
            return self.vol.write_block(last.bytenr, b);
        }
        let free = leaf::free_space(&block, self.vol.nodesize);
        drop(block);
        if data.len() <= old_size || data.len() - old_size <= free {
            // Rebuild this leaf with the new data.
            if self.edit_leaf(tree, last.bytenr, LeafEdit::Replace(last.slot, data))? {
                return Ok(());
            }
            return Err(Error::Corrupt("leaf overflow"));
        }
        self.delete(tree, key)?;
        self.insert(tree, key, data)
    }
}

/// `edit` applied to the leaf `old`, written into `b`: a zeroed block that
/// carries the new header but its item count. `false`, with `b` left as it
/// was, when the edited items do not fit.
///
/// A leaf whose data sit packed at the end in slot order -- every leaf this
/// code or Linux writes -- is edited by moving the runs of item headers and
/// data on either side of the slot in one copy each, and rewriting the
/// offsets of the items after it. Rebuilding it item by item (any other
/// leaf) parsed and wrote every key of the leaf for every edit: a sixth of
/// the kernel's instructions under four fsstress writers (generic/476), all
/// of it under the filesystem's one lock.
fn edit_leaf_into(old: &[u8], b: &mut [u8], edit: LeafEdit<'_>) -> bool {
    let cap = b.len() - HEADER_SIZE;
    let n = header::nritems(old) as usize;
    // Packed, and where the data start: one pass over the offsets.
    let mut low = cap;
    let mut packed = true;
    for slot in 0..n {
        let (off, size) = (leaf::data_off(old, slot), leaf::data_size(old, slot));
        if off + size != low {
            packed = false;
            break;
        }
        low = off;
    }
    if !packed {
        return rebuild_leaf_into(old, b, edit);
    }
    let used = n * ITEM_SIZE + (cap - low);
    let (new_n, new_used) = match edit {
        LeafEdit::Insert(_, _, d) => (n + 1, used + ITEM_SIZE + d.len()),
        LeafEdit::Remove(s) => (n - 1, used - ITEM_SIZE - leaf::data_size(old, s)),
        LeafEdit::Replace(s, d) => (n, used - leaf::data_size(old, s) + d.len()),
    };
    if new_used > cap {
        return false;
    }
    header::set_nritems(b, new_n as u32);
    let item = |slot: usize| HEADER_SIZE + slot * ITEM_SIZE;
    let data = |off: usize| HEADER_SIZE + off;
    // The end of the data of the items before `slot`.
    let end_before = |slot: usize| {
        if slot == 0 {
            cap
        } else {
            leaf::data_off(old, slot - 1)
        }
    };
    // Item headers `from..to` of `old` into slots starting at `at`, their
    // data `shift` bytes lower.
    let move_items = |b: &mut [u8], from: usize, to: usize, at: usize, shift: isize| {
        b[item(at)..item(at + to - from)].copy_from_slice(&old[item(from)..item(to)]);
        if shift != 0 {
            for slot in at..at + to - from {
                let off = leaf::data_off(b, slot) as isize - shift;
                leaf::set_data_off(b, slot, off as usize);
            }
        }
    };
    match edit {
        LeafEdit::Insert(at, key, d) => {
            let l = d.len();
            let end = end_before(at);
            move_items(b, 0, at, 0, 0);
            leaf::set_key(b, at, &key);
            leaf::set_data_off(b, at, end - l);
            leaf::set_data_size(b, at, l);
            move_items(b, at, n, at + 1, l as isize);
            b[data(end)..data(cap)].copy_from_slice(&old[data(end)..data(cap)]);
            b[data(end - l)..data(end)].copy_from_slice(d);
            b[data(low - l)..data(end - l)].copy_from_slice(&old[data(low)..data(end)]);
        }
        LeafEdit::Remove(s) => {
            let (off, size) = (leaf::data_off(old, s), leaf::data_size(old, s));
            let end = off + size;
            move_items(b, 0, s, 0, 0);
            move_items(b, s + 1, n, s, -(size as isize));
            b[data(end)..data(cap)].copy_from_slice(&old[data(end)..data(cap)]);
            b[data(low + size)..data(end)].copy_from_slice(&old[data(low)..data(off)]);
        }
        LeafEdit::Replace(s, d) => {
            let (off, size) = (leaf::data_off(old, s), leaf::data_size(old, s));
            let (end, l) = (off + size, d.len());
            move_items(b, 0, s + 1, 0, 0);
            leaf::set_data_off(b, s, end - l);
            leaf::set_data_size(b, s, l);
            move_items(b, s + 1, n, s + 1, l as isize - size as isize);
            b[data(end)..data(cap)].copy_from_slice(&old[data(end)..data(cap)]);
            b[data(end - l)..data(end)].copy_from_slice(d);
            let moved = low + size - l;
            b[data(moved)..data(end - l)].copy_from_slice(&old[data(low)..data(off)]);
        }
    }
    true
}

/// [`edit_leaf_into`] item by item, packing the data anew: for a leaf
/// whose data are not packed in slot order.
fn rebuild_leaf_into(old: &[u8], b: &mut [u8], edit: LeafEdit<'_>) -> bool {
    let cap = b.len() - HEADER_SIZE;
    let n = header::nritems(old) as usize;
    let mut used = 0usize;
    for slot in 0..n {
        used += ITEM_SIZE + leaf::data_size(old, slot);
    }
    let (new_n, used) = match edit {
        LeafEdit::Insert(_, _, d) => (n + 1, used + ITEM_SIZE + d.len()),
        LeafEdit::Remove(s) => (n - 1, used - ITEM_SIZE - leaf::data_size(old, s)),
        LeafEdit::Replace(s, d) => (n, used - leaf::data_size(old, s) + d.len()),
    };
    if used > cap {
        return false;
    }
    header::set_nritems(b, new_n as u32);
    let mut data_off = cap;
    let mut put = |b: &mut [u8], slot: usize, key: &Key, data: &[u8]| {
        data_off -= data.len();
        leaf::set_key(b, slot, key);
        leaf::set_data_off(b, slot, data_off);
        leaf::set_data_size(b, slot, data.len());
        b[HEADER_SIZE + data_off..HEADER_SIZE + data_off + data.len()].copy_from_slice(data);
    };
    let mut out = 0usize;
    for slot in 0..=n {
        if let LeafEdit::Insert(at, key, d) = edit {
            if at == slot {
                put(b, out, &key, d);
                out += 1;
            }
        }
        if slot == n {
            break;
        }
        match edit {
            LeafEdit::Remove(s) if s == slot => continue,
            LeafEdit::Replace(s, d) if s == slot => {
                put(b, out, &leaf::key(old, slot), d);
            }
            _ => put(b, out, &leaf::key(old, slot), leaf::data(old, slot)),
        }
        out += 1;
    }
    true
}

/// One change [`Tree::edit_leaf`] makes to a leaf's items.
#[derive(Clone, Copy)]
enum LeafEdit<'a> {
    /// A new item at this slot.
    Insert(usize, Key, &'a [u8]),
    /// The item at this slot goes.
    Remove(usize),
    /// The item at this slot gets this data.
    Replace(usize, &'a [u8]),
}

/// The slot of `key` in a leaf (`Ok`), or where it would go (`Err`).
fn leaf_slot(block: &[u8], key: &Key) -> core::result::Result<usize, usize> {
    let (mut lo, mut hi) = (0usize, header::nritems(block) as usize);
    while lo < hi {
        let mid = (lo + hi) / 2;
        match leaf::key(block, mid).cmp(key) {
            core::cmp::Ordering::Less => lo = mid + 1,
            core::cmp::Ordering::Greater => hi = mid,
            core::cmp::Ordering::Equal => return Ok(mid),
        }
    }
    Err(lo)
}

/// What a descent changes in a node on its way back up.
#[derive(Clone, Copy, Debug)]
pub(crate) enum NodeEdit {
    /// The child at the slot starts at this key now.
    Key(usize, Key),
    /// The child at `slot` starts at `key0` now, and split: its new right
    /// sibling, which starts at `key`, goes right after it.
    Insert {
        slot: usize,
        key0: Key,
        key: Key,
        ptr: u64,
        generation: u64,
    },
    /// The child at the slot went.
    Remove(usize),
}

/// Make `edit` to the pointers of node block `b`, as a rebuild from the
/// list of them would write them, the slots past the last left zero:
/// `false`, and `b` unchanged, for an insert into a full node.
pub(crate) fn edit_node_into(b: &mut [u8], nodesize: usize, edit: NodeEdit) -> bool {
    let n = header::nritems(b) as usize;
    let at = |slot: usize| HEADER_SIZE + slot * KEY_PTR_SIZE;
    match edit {
        NodeEdit::Key(slot, key) => node::set_key(b, slot, &key),
        NodeEdit::Insert {
            slot,
            key0,
            key,
            ptr,
            generation,
        } => {
            if n >= node::max_items(nodesize) {
                return false;
            }
            node::set_key(b, slot, &key0);
            b.copy_within(at(slot + 1)..at(n), at(slot + 2));
            node::set_key(b, slot + 1, &key);
            node::set_blockptr(b, slot + 1, ptr);
            node::set_generation(b, slot + 1, generation);
            header::set_nritems(b, n as u32 + 1);
        }
        NodeEdit::Remove(slot) => {
            b.copy_within(at(slot + 1)..at(n), at(slot));
            b[at(n - 1)..at(n)].fill(0);
            header::set_nritems(b, n as u32 - 1);
        }
    }
    true
}

#[cfg(test)]
mod leaf_edit_tests;
#[cfg(test)]
mod node_edit_tests;
