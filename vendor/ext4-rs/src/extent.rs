//! Where a file's blocks are: its extent tree, kept in memory as a sorted
//! list and written out as a packed tree when the volume is synced. A
//! file Linux mapped with indirect blocks (ext2/ext3 style) is read as
//! the same list, and written as extents.

use alloc::vec;
use alloc::vec::Vec;

use crate::crc::crc32c;
use crate::fs::Ext4;
use crate::layout::*;
use crate::{le, Error, Result};

pub(crate) const EXT_MAGIC: u16 = 0xF30A;
/// The longest extent of written blocks, and of unwritten ones.
pub(crate) const MAX_LEN: u32 = 32768;
pub(crate) const MAX_UNWRITTEN: u32 = 32767;
const MAX_DEPTH: u16 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Extent {
    pub lblk: u32,
    pub len: u32,
    pub pblk: u64,
    pub unwritten: bool,
}

impl Extent {
    pub fn end(&self) -> u64 {
        self.lblk as u64 + self.len as u64
    }
    fn max(&self) -> u32 {
        if self.unwritten {
            MAX_UNWRITTEN
        } else {
            MAX_LEN
        }
    }
}

/// What is at a logical block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mapping {
    /// Blocks from `pblk`, `len` of them in a row from here.
    Mapped {
        pblk: u64,
        len: u32,
        unwritten: bool,
    },
    /// No blocks for `len` blocks from here (to the next extent).
    Hole { len: u64 },
}

pub(crate) struct ExtMap {
    pub list: Vec<Extent>,
    /// The blocks of the tree on the disk below the root in the inode.
    pub tree: Vec<u64>,
    /// The tree's blocks counted in the inode's `i_blocks`.
    pub accounted: u64,
    pub dirty: bool,
    /// Mapped by indirect blocks, these: given back once written as
    /// extents.
    pub indirect: Option<Vec<u64>>,
}

/// The pointer blocks an indirect map of `list` takes: the single tree's
/// block, and the nodes of the double and triple trees its blocks fall in.
/// `list` is sorted, so the nodes come in order and each is counted once.
fn indirect_nodes(list: &[Extent], per: u64) -> u64 {
    let d0 = 12 + per;
    let t0 = d0 + per * per;
    // The last node counted, by kind: single, double top, double leaf,
    // triple top, triple middle, triple leaf.
    let mut last = [u64::MAX; 6];
    let mut n = 0u64;
    let mut count = |slot: usize, lo: u64, hi: u64, n: &mut u64| {
        let lo = if last[slot] != u64::MAX && lo <= last[slot] {
            last[slot] + 1
        } else {
            lo
        };
        if lo <= hi {
            *n += hi - lo + 1;
            last[slot] = hi;
        }
    };
    for e in list {
        let (s, end) = (e.lblk as u64, e.end());
        if s < d0 && end > 12 {
            count(0, 0, 0, &mut n);
        }
        if s < t0 && end > d0 {
            let (a, b) = (s.max(d0) - d0, end.min(t0) - 1 - d0);
            count(1, 0, 0, &mut n);
            count(2, a / per, b / per, &mut n);
        }
        if end > t0 {
            let (a, b) = (s.max(t0) - t0, end - 1 - t0);
            count(3, 0, 0, &mut n);
            count(4, a / (per * per), b / (per * per), &mut n);
            count(5, a / per, b / per, &mut n);
        }
    }
    n
}

impl ExtMap {
    pub fn empty() -> Self {
        ExtMap {
            list: Vec::new(),
            tree: Vec::new(),
            accounted: 0,
            dirty: false,
            indirect: None,
        }
    }

    pub fn lookup(&self, lblk: u64) -> Mapping {
        let i = self.list.partition_point(|e| e.end() <= lblk);
        match self.list.get(i) {
            Some(e) if (e.lblk as u64) <= lblk => {
                let off = (lblk - e.lblk as u64) as u32;
                Mapping::Mapped {
                    pblk: e.pblk + off as u64,
                    len: e.len - off,
                    unwritten: e.unwritten,
                }
            }
            Some(e) => Mapping::Hole {
                len: e.lblk as u64 - lblk,
            },
            None => Mapping::Hole {
                len: (1u64 << 32).saturating_sub(lblk),
            },
        }
    }

    /// The last block mapped, plus one.
    #[allow(dead_code)]
    pub fn end(&self) -> u64 {
        self.list.last().map_or(0, |e| e.end())
    }

    /// The physical block after the extent before `lblk`, where a write
    /// there would best go.
    pub fn goal(&self, lblk: u64) -> Option<u64> {
        let i = self.list.partition_point(|e| e.end() <= lblk);
        let e = if i < self.list.len() && self.list[i].lblk as u64 <= lblk {
            self.list[i]
        } else if i > 0 {
            self.list[i - 1]
        } else {
            return None;
        };
        Some((e.pblk as i64 + (lblk as i64 - e.lblk as i64)).max(0) as u64)
    }

    /// Make an extent start at `lblk`, splitting the one across it.
    fn split_at(&mut self, lblk: u64) {
        let i = self.list.partition_point(|e| e.end() <= lblk);
        if let Some(e) = self.list.get(i).copied() {
            if (e.lblk as u64) < lblk && lblk < e.end() {
                let k = (lblk - e.lblk as u64) as u32;
                self.list[i].len = k;
                self.list.insert(
                    i + 1,
                    Extent {
                        lblk: lblk as u32,
                        len: e.len - k,
                        pblk: e.pblk + k as u64,
                        unwritten: e.unwritten,
                    },
                );
            }
        }
    }

    /// Join extents that follow one another on the disk too, around
    /// index `i`.
    fn merge_around(&mut self, i: usize) {
        let lo = i.saturating_sub(1);
        let mut j = lo;
        while j + 1 < self.list.len() && j <= i + 1 {
            let (a, b) = (self.list[j], self.list[j + 1]);
            if a.end() == b.lblk as u64
                && a.pblk + a.len as u64 == b.pblk
                && a.unwritten == b.unwritten
                && a.len + b.len <= a.max()
            {
                self.list[j].len += b.len;
                self.list.remove(j + 1);
            } else {
                j += 1;
            }
        }
    }

    /// Map `len` blocks from `lblk` at `pblk` (where nothing is mapped).
    pub fn insert(&mut self, lblk: u64, pblk: u64, mut len: u32, unwritten: bool) {
        let (mut lblk, mut pblk) = (lblk, pblk);
        while len > 0 {
            let max = if unwritten { MAX_UNWRITTEN } else { MAX_LEN };
            let n = len.min(max);
            let i = self.list.partition_point(|e| e.end() <= lblk);
            self.list.insert(
                i,
                Extent {
                    lblk: lblk as u32,
                    len: n,
                    pblk,
                    unwritten,
                },
            );
            self.merge_around(i);
            lblk += n as u64;
            pblk += n as u64;
            len -= n;
        }
        self.dirty = true;
    }

    /// Unmap `[from, to)`: the physical runs that were there.
    pub fn remove(&mut self, from: u64, to: u64) -> Vec<(u64, u64)> {
        let mut freed = Vec::new();
        if from >= to {
            return freed;
        }
        self.split_at(from);
        self.split_at(to);
        let a = self.list.partition_point(|e| (e.lblk as u64) < from);
        let b = self.list.partition_point(|e| (e.lblk as u64) < to);
        for e in self.list.drain(a..b) {
            freed.push((e.pblk, e.len as u64));
        }
        if a > 0 {
            self.merge_around(a - 1);
        }
        if !freed.is_empty() {
            self.dirty = true;
        }
        freed
    }

    /// Mark `[from, to)` written (or unwritten).
    pub fn set_written(&mut self, from: u64, to: u64, written: bool) {
        self.split_at(from);
        self.split_at(to);
        let a = self.list.partition_point(|e| (e.lblk as u64) < from);
        let b = self.list.partition_point(|e| (e.lblk as u64) < to);
        for e in &mut self.list[a..b] {
            if e.unwritten == written {
                e.unwritten = !written;
                self.dirty = true;
            }
        }
        // An unwritten extent may be one block shorter than a written.
        let mut i = a;
        while i < self.list.len().min(b + 1) {
            let e = self.list[i];
            if e.len > e.max() {
                let k = e.max();
                self.list[i].len = k;
                self.list.insert(
                    i + 1,
                    Extent {
                        lblk: e.lblk + k,
                        len: e.len - k,
                        pblk: e.pblk + k as u64,
                        unwritten: e.unwritten,
                    },
                );
            }
            i += 1;
        }
        let mut i = b.min(self.list.len());
        loop {
            self.merge_around(i);
            if i <= a {
                break;
            }
            i -= 1;
        }
    }

    /// The blocks a packed tree of this list takes below the inode.
    pub fn tree_blocks_needed(&self, bs: usize) -> u64 {
        let per = ((bs - 12) / 12) as u64;
        let mut n = self.list.len() as u64;
        if n <= 4 {
            return 0;
        }
        let mut total = 0;
        loop {
            let nodes = n.div_ceil(per);
            total += nodes;
            if nodes <= 4 {
                return total;
            }
            n = nodes;
        }
    }
}

impl Ext4 {
    /// `ext4_extent_block_csum_verify`: a tree block read from the disk
    /// carries, past its `eh_max` entries, the checksum of what precedes it
    /// (seeded by its inode); one that does not match is corrupt, and the
    /// file is not changed through it (ext4/015).
    fn check_extent_block(&mut self, b: u64, blk: &[u8], seed: u32) -> Result<()> {
        if !self.csum || self.csum_ok.contains(&b) {
            return Ok(());
        }
        let (_, max, _) = parse_header(blk)?;
        let tail = 12 + max as usize * 12;
        if tail + 4 > blk.len() || crc32c(seed, &blk[..tail]) != le::u32(blk, tail) {
            return Err(Error::Corrupt("extent block checksum"));
        }
        self.csum_ok.insert(b);
        Ok(())
    }
}

fn parse_header(b: &[u8]) -> Result<(u16, u16, u16)> {
    if le::u16(b, 0) != EXT_MAGIC {
        return Err(Error::Corrupt("extent header"));
    }
    Ok((le::u16(b, 2), le::u16(b, 4), le::u16(b, 6)))
}

impl Ext4 {
    /// Inode `ino`'s block map, read once.
    pub(crate) fn map(&mut self, ino: u32) -> Result<&mut ExtMap> {
        if self.node(ino)?.map.is_none() {
            let m = self.load_map(ino)?;
            self.node(ino)?.map = Some(m);
        }
        Ok(self.nodes.get_mut(&ino).unwrap().map.as_mut().unwrap())
    }

    fn load_map(&mut self, ino: u32) -> Result<ExtMap> {
        let raw = self.node(ino)?.raw.clone();
        let flags = le::u32(&raw, I_FLAGS);
        let mode = le::u16(&raw, I_MODE) as u32;
        let mut m = ExtMap::empty();
        let iblock = &raw[I_BLOCK..I_BLOCK + I_BLOCK_LEN];
        if flags & FL_INLINE_DATA != 0 {
            return Err(Error::Unsupported("inline data"));
        }
        if flags & FL_EXTENTS != 0 {
            let (_, _, depth) = parse_header(iblock)?;
            if depth > MAX_DEPTH {
                return Err(Error::Corrupt("extent depth"));
            }
            let gen = le::u32(&raw, I_GENERATION);
            let seed = self.inode_csum_seed(ino, gen);
            self.load_node(iblock, depth, &mut m, seed)?;
        } else {
            let kind = mode & S_IFMT;
            let fast_symlink = kind == S_IFLNK && crate::ops::is_fast_symlink(&raw, self.bs);
            let special = matches!(kind, S_IFCHR | S_IFBLK | S_IFIFO | S_IFSOCK);
            if !fast_symlink && !special {
                let size = crate::ops::inode_size(&raw);
                let blocks = size.div_ceil(self.bs as u64);
                let mut meta = Vec::new();
                self.load_indirect(iblock, blocks, &mut m, &mut meta)?;
                m.indirect = Some(meta);
            }
        }
        m.accounted = m.tree.len() as u64;
        Ok(m)
    }

    fn load_node(&mut self, node: &[u8], depth: u16, m: &mut ExtMap, seed: u32) -> Result<()> {
        let (entries, _, d) = parse_header(node)?;
        if d != depth {
            return Err(Error::Corrupt("extent depth"));
        }
        if 12 + entries as usize * 12 > node.len() {
            return Err(Error::Corrupt("extent entries"));
        }
        for k in 0..entries as usize {
            let e = &node[12 + k * 12..24 + k * 12];
            if depth == 0 {
                let lblk = le::u32(e, 0);
                let raw_len = le::u16(e, 4) as u32;
                let pblk = (le::u16(e, 6) as u64) << 32 | le::u32(e, 8) as u64;
                let (len, unwritten) = if raw_len > MAX_LEN {
                    (raw_len - MAX_LEN, true)
                } else {
                    (raw_len, false)
                };
                if len == 0 || pblk + len as u64 > self.blocks_count {
                    return Err(Error::Corrupt("extent"));
                }
                m.list.push(Extent {
                    lblk,
                    len,
                    pblk,
                    unwritten,
                });
            } else {
                let child = (le::u16(e, 8) as u64) << 32 | le::u32(e, 4) as u64;
                if child < self.first_data_block || child >= self.blocks_count {
                    return Err(Error::Corrupt("extent index"));
                }
                m.tree.push(child);
                let blk = self.block(child)?.to_vec();
                self.check_extent_block(child, &blk, seed)?;
                self.load_node(&blk, depth - 1, m, seed)?;
            }
        }
        Ok(())
    }

    fn load_indirect(
        &mut self,
        iblock: &[u8],
        blocks: u64,
        m: &mut ExtMap,
        meta: &mut Vec<u64>,
    ) -> Result<()> {
        let per = (self.bs / 4) as u64;
        let mut lblk = 0u64;
        let mut push = |m: &mut ExtMap, lblk: u64, p: u64| {
            if p == 0 {
                return;
            }
            if let Some(last) = m.list.last_mut() {
                if last.end() == lblk && last.pblk + last.len as u64 == p && last.len < MAX_LEN {
                    last.len += 1;
                    return;
                }
            }
            m.list.push(Extent {
                lblk: lblk as u32,
                len: 1,
                pblk: p,
                unwritten: false,
            });
        };
        for k in 0..12 {
            if lblk >= blocks {
                return Ok(());
            }
            push(m, lblk, le::u32(iblock, k * 4) as u64);
            lblk += 1;
        }
        for level in 1..=3u32 {
            let top = le::u32(iblock, (11 + level as usize) * 4) as u64;
            let span = per.pow(level);
            if lblk >= blocks {
                return Ok(());
            }
            if top == 0 {
                lblk += span;
                continue;
            }
            self.walk_indirect(top, level, &mut lblk, blocks, m, meta, &mut push)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_indirect(
        &mut self,
        blk: u64,
        level: u32,
        lblk: &mut u64,
        blocks: u64,
        m: &mut ExtMap,
        meta: &mut Vec<u64>,
        push: &mut impl FnMut(&mut ExtMap, u64, u64),
    ) -> Result<()> {
        let per = (self.bs / 4) as u64;
        meta.push(blk);
        let data = self.block(blk)?.to_vec();
        for k in 0..per as usize {
            if *lblk >= blocks {
                return Ok(());
            }
            let p = le::u32(&data, k * 4) as u64;
            if level == 1 {
                push(m, *lblk, p);
                *lblk += 1;
            } else if p == 0 {
                *lblk += per.pow(level - 1);
            } else {
                self.walk_indirect(p, level - 1, lblk, blocks, m, meta, push)?;
            }
        }
        Ok(())
    }

    /// Whether inode `ino`'s blocks are written by indirect blocks: a
    /// file without the extent flag on a volume without extents.
    pub(crate) fn maps_indirect(&mut self, ino: u32) -> Result<bool> {
        if self.has_extents {
            return Ok(false);
        }
        Ok(le::u32(&self.node(ino)?.raw, I_FLAGS) & FL_EXTENTS == 0)
    }

    /// Whether file `ino` keeps its blocks in indirect blocks: there,
    /// preallocation writes zeros and cannot go past the end of the file.
    pub fn is_indirect(&mut self, ino: u64) -> Result<bool> {
        let i = self.ino32(ino)?;
        self.maps_indirect(i)
    }

    /// Map `n` new blocks from `p` at `lblk` of `ino`. A file mapped by
    /// indirect blocks takes the pointer blocks they need now, as ext2
    /// does, so a volume the data filled still has them when the map is
    /// written; without room the blocks are not mapped but given back, and
    /// the error returned.
    pub(crate) fn map_insert(
        &mut self,
        ino: u32,
        lblk: u64,
        p: u64,
        n: u32,
        unwritten: bool,
    ) -> Result<()> {
        self.map(ino)?.insert(lblk, p, n, unwritten);
        if !self.maps_indirect(ino)? {
            return Ok(());
        }
        let per = (self.bs / 4) as u64;
        let (need, have) = {
            let m = self.map(ino)?;
            let have = m.indirect.as_ref().map_or(0, |v| v.len()) + m.tree.len();
            (indirect_nodes(&m.list, per), have as u64)
        };
        let mut taken = Vec::new();
        while have + (taken.len() as u64) < need {
            let want = (need - have - taken.len() as u64) as u32;
            match self.alloc_blocks(p, want) {
                Ok((b, k)) => taken.extend(b..b + k as u64),
                Err(e) => {
                    for b in taken {
                        self.free_blocks(b, 1)?;
                    }
                    for (q, k) in self.map(ino)?.remove(lblk, lblk + n as u64) {
                        self.free_blocks(q, k)?;
                    }
                    return Err(e);
                }
            }
        }
        let k = taken.len() as i64;
        self.map(ino)?
            .indirect
            .get_or_insert_with(Vec::new)
            .extend(taken);
        self.add_blocks(ino, k)
    }

    /// The blocks a file mapped by indirect blocks can reach.
    pub(crate) fn indirect_span(&self) -> u64 {
        let p = (self.bs / 4) as u64;
        12 + p + p * p + p * p * p
    }

    /// Write inode `ino`'s block map as ext2/ext3 keep it: twelve direct
    /// blocks, then a single, a double and a triple indirect tree. The
    /// tree's blocks are those it had where enough, else new ones by the
    /// data they point at.
    fn flush_indirect(&mut self, ino: u32) -> Result<()> {
        let bs = self.bs;
        let per = (bs / 4) as u64;
        let (list, old_tree, indirect, accounted) = {
            let m = self.map(ino)?;
            (
                m.list.clone(),
                core::mem::take(&mut m.tree),
                m.indirect.take().unwrap_or_default(),
                m.accounted,
            )
        };
        if list
            .iter()
            .any(|e| e.unwritten || e.pblk + e.len as u64 > 1 << 32)
            || list.last().is_some_and(|e| e.end() > self.indirect_span())
        {
            // Never made here: fallocate is refused, the volume is 32-bit.
            return Err(Error::Corrupt("block map past indirect reach"));
        }
        // Every pointer block, as (level, first logical block it covers),
        // in the order the tree is walked, and what each holds.
        let mut ptrs: Vec<((u32, u64), Vec<u32>)> = Vec::new();
        let mut root = [0u32; 15];
        let span = |level: u32| per.pow(level);
        let starts = [12u64, 12 + per, 12 + per + per * per];
        let mut index: alloc::collections::BTreeMap<(u32, u64), usize> = Default::default();
        for e in &list {
            for k in 0..e.len as u64 {
                let (l, p) = (e.lblk as u64 + k, (e.pblk + k) as u32);
                if l < 12 {
                    root[l as usize] = p;
                    continue;
                }
                let top = (1..=3u32)
                    .rev()
                    .find(|&t| l >= starts[t as usize - 1])
                    .unwrap();
                // From the top node down to the one that holds `p`.
                let mut base = starts[top as usize - 1];
                for level in (1..=top).rev() {
                    let first = base + (l - base) / span(level) * span(level);
                    let key = (level, first);
                    if let alloc::collections::btree_map::Entry::Vacant(v) = index.entry(key) {
                        v.insert(ptrs.len());
                        ptrs.push((key, vec![0u32; per as usize]));
                    }
                    base = first;
                }
                let leaf = index[&(1, base)];
                ptrs[leaf].1[(l - base) as usize] = p;
            }
        }
        // Blocks for them: the old ones first.
        let need = ptrs.len();
        // Counted in i_blocks now: the pointer blocks read and the tree's.
        let counted = indirect.len() as i64 + accounted as i64;
        let mut blocks: Vec<u64> = indirect.into_iter().chain(old_tree).collect();
        let goal = list
            .first()
            .map_or(self.inode_table_of((ino - 1) / self.ipg), |e| e.pblk);
        while blocks.len() < need {
            let (b, n) = self.alloc_blocks(goal, (need - blocks.len()) as u32)?;
            for k in 0..n as u64 {
                blocks.push(b + k);
            }
        }
        for &b in &blocks[need..] {
            self.free_blocks(b, 1)?;
        }
        blocks.truncate(need);
        // Each node's place in its parent, or in the inode for a top one.
        for (k, &((level, first), _)) in ptrs.clone().iter().enumerate() {
            let b = blocks[k] as u32;
            let top = (1..=3u32)
                .find(|&t| {
                    first >= starts[t as usize - 1] && (t == 3 || first < starts[t as usize])
                })
                .unwrap();
            if level == top {
                root[11 + top as usize] = b;
            } else {
                let pfirst = starts[top as usize - 1]
                    + (first - starts[top as usize - 1]) / span(level + 1) * span(level + 1);
                let parent = index[&(level + 1, pfirst)];
                ptrs[parent].1[((first - pfirst) / span(level)) as usize] = b;
            }
        }
        for (k, (_, ents)) in ptrs.iter().enumerate() {
            let data = self.block_new(blocks[k])?;
            for (j, &v) in ents.iter().enumerate() {
                le::put32(data, j * 4, v);
            }
        }
        self.add_blocks(ino, need as i64 - counted)?;
        {
            let m = self.map(ino)?;
            m.indirect = Some(blocks);
            m.accounted = 0;
            m.dirty = false;
        }
        let n = self.node(ino)?;
        for (k, v) in root.iter().enumerate() {
            le::put32(&mut n.raw, I_BLOCK + k * 4, *v);
        }
        n.dirty = true;
        Ok(())
    }

    /// Write inode `ino`'s block map as a packed extent tree.
    pub(crate) fn flush_map(&mut self, ino: u32) -> Result<()> {
        if self.maps_indirect(ino)? {
            return self.flush_indirect(ino);
        }
        let bs = self.bs;
        let per = (bs - 12) / 12;
        let (list, old_tree, indirect) = {
            let m = self.map(ino)?;
            (
                m.list.clone(),
                core::mem::take(&mut m.tree),
                m.indirect.take(),
            )
        };
        // The levels below the root, leaves first: each a list of nodes,
        // each node the entries it holds as (first block, entry bytes).
        let mut levels: Vec<Vec<Vec<[u8; 12]>>> = Vec::new();
        let mut entries: Vec<(u32, [u8; 12])> = list
            .iter()
            .map(|e| {
                let mut b = [0u8; 12];
                le::put32(&mut b, 0, e.lblk);
                le::put16(
                    &mut b,
                    4,
                    if e.unwritten { e.len + MAX_LEN } else { e.len } as u16,
                );
                le::put16(&mut b, 6, (e.pblk >> 32) as u16);
                le::put32(&mut b, 8, e.pblk as u32);
                (e.lblk, b)
            })
            .collect();
        let mut counts = Vec::new();
        while entries.len() > 4 {
            let nodes: Vec<Vec<(u32, [u8; 12])>> =
                entries.chunks(per).map(|c| c.to_vec()).collect();
            counts.push(nodes.len());
            levels.push(
                nodes
                    .iter()
                    .map(|n| n.iter().map(|e| e.1).collect())
                    .collect(),
            );
            // The entries of the level above, pointing at these nodes:
            // their blocks are filled in below.
            entries = nodes
                .iter()
                .map(|n| {
                    let mut b = [0u8; 12];
                    le::put32(&mut b, 0, n[0].0);
                    (n[0].0, b)
                })
                .collect();
        }
        let need: usize = counts.iter().sum();
        // The blocks: those the tree had, then new ones near the inode.
        let mut blocks = old_tree;
        let goal = self.inode_table_of((ino - 1) / self.ipg);
        while blocks.len() < need {
            let (b, n) = self.alloc_blocks(goal, (need - blocks.len()) as u32)?;
            for k in 0..n as u64 {
                blocks.push(b + k);
            }
        }
        for &b in &blocks[need..] {
            self.free_blocks(b, 1)?;
        }
        blocks.truncate(need);
        let gen = le::u32(&self.node(ino)?.raw, I_GENERATION);
        let seed = self.inode_csum_seed(ino, gen);
        let mut next = 0usize;
        let mut below: Vec<u64> = Vec::new();
        for (depth, nodes) in levels.iter_mut().enumerate() {
            let mut here = Vec::new();
            let mut child = 0usize;
            for node in nodes.iter_mut() {
                let b = blocks[next];
                next += 1;
                here.push(b);
                let mut data = vec![0u8; bs];
                le::put16(&mut data, 0, EXT_MAGIC);
                le::put16(&mut data, 2, node.len() as u16);
                le::put16(&mut data, 4, per as u16);
                le::put16(&mut data, 6, depth as u16);
                for (k, e) in node.iter_mut().enumerate() {
                    if depth > 0 {
                        let c = below[child];
                        child += 1;
                        le::put32(e, 4, c as u32);
                        le::put16(e, 8, (c >> 32) as u16);
                    }
                    data[12 + k * 12..24 + k * 12].copy_from_slice(e);
                }
                if self.csum {
                    let tail = 12 + per * 12;
                    let c = crc32c(seed, &data[..tail]);
                    le::put32(&mut data, tail, c);
                }
                self.block_new(b)?.copy_from_slice(&data);
            }
            below = here;
        }
        // The root, in the inode.
        let depth = levels.len();
        let mut root = [0u8; I_BLOCK_LEN];
        le::put16(&mut root, 0, EXT_MAGIC);
        le::put16(&mut root, 2, entries.len() as u16);
        le::put16(&mut root, 4, 4);
        le::put16(&mut root, 6, depth as u16);
        for (k, (_, mut e)) in entries.into_iter().enumerate() {
            if depth > 0 {
                let c = below[k];
                le::put32(&mut e, 4, c as u32);
                le::put16(&mut e, 8, (c >> 32) as u16);
            }
            root[12 + k * 12..24 + k * 12].copy_from_slice(&e);
        }
        if let Some(meta) = indirect {
            for b in meta {
                self.free_blocks(b, 1)?;
                self.add_blocks(ino, -1)?;
            }
        }
        let accounted = self.map(ino)?.accounted;
        self.add_blocks(ino, need as i64 - accounted as i64)?;
        {
            let m = self.map(ino)?;
            m.tree = blocks;
            m.accounted = need as u64;
            m.dirty = false;
        }
        let n = self.node(ino)?;
        n.raw[I_BLOCK..I_BLOCK + I_BLOCK_LEN].copy_from_slice(&root);
        let f = le::u32(&n.raw, I_FLAGS) | FL_EXTENTS;
        le::put32(&mut n.raw, I_FLAGS, f);
        n.dirty = true;
        Ok(())
    }

    /// Count `n` more (or fewer) of the volume's blocks in `ino`'s
    /// `i_blocks`.
    pub(crate) fn add_blocks(&mut self, ino: u32, n: i64) -> Result<()> {
        let sectors = n * (self.bs as i64 / 512);
        let huge = self.ro_compat() & RO_COMPAT_HUGE_FILE != 0;
        let node = self.node(ino)?;
        let raw = &mut node.raw;
        let mut v = le::u32(raw, I_BLOCKS_LO) as u64;
        if huge {
            v |= (le::u16(raw, I_BLOCKS_HIGH) as u64) << 32;
        }
        let v = (v as i64 + sectors).max(0) as u64;
        le::put32(raw, I_BLOCKS_LO, v as u32);
        if huge {
            le::put16(raw, I_BLOCKS_HIGH, (v >> 32) as u16);
        }
        node.dirty = true;
        self.quota_space(ino, sectors * 512)
    }

    /// After a change to `ino`'s list: the tree's blocks it will take
    /// counted in `i_blocks` now, as `stat` says them.
    pub(crate) fn account_tree(&mut self, ino: u32) -> Result<()> {
        let bs = self.bs;
        let m = self.map(ino)?;
        let need = m.tree_blocks_needed(bs);
        let delta = need as i64 - m.accounted as i64;
        if delta != 0 {
            m.accounted = need;
            self.add_blocks(ino, delta)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(list: &[(u32, u32, u64, bool)]) -> ExtMap {
        let mut x = ExtMap::empty();
        for &(l, n, p, u) in list {
            x.list.push(Extent {
                lblk: l,
                len: n,
                pblk: p,
                unwritten: u,
            });
        }
        x
    }

    #[test]
    fn insert_merges() {
        let mut x = m(&[]);
        x.insert(0, 100, 4, false);
        x.insert(4, 104, 4, false);
        assert_eq!(x.list.len(), 1);
        x.insert(10, 200, 2, false);
        x.insert(8, 108, 2, false);
        assert_eq!(x.list.len(), 2);
        assert_eq!(x.list[0].len, 10);
        assert_eq!(
            x.lookup(9),
            Mapping::Mapped {
                pblk: 109,
                len: 1,
                unwritten: false
            }
        );
        assert_eq!(
            x.lookup(12),
            Mapping::Hole {
                len: (1 << 32) - 12
            }
        );
    }

    #[test]
    fn remove_splits() {
        let mut x = m(&[(0, 10, 100, false)]);
        let f = x.remove(3, 5);
        assert_eq!(f, vec![(103, 2)]);
        assert_eq!(x.list.len(), 2);
        assert_eq!(x.lookup(3), Mapping::Hole { len: 2 });
        assert_eq!(
            x.lookup(5),
            Mapping::Mapped {
                pblk: 105,
                len: 5,
                unwritten: false
            }
        );
        let f = x.remove(0, 100);
        assert_eq!(f, vec![(100, 3), (105, 5)]);
        assert!(x.list.is_empty());
    }

    #[test]
    fn written_splits_and_merges() {
        let mut x = m(&[(0, 10, 100, true)]);
        x.set_written(2, 4, true);
        assert_eq!(x.list.len(), 3);
        x.set_written(0, 10, true);
        assert_eq!(x.list.len(), 1);
        assert!(!x.list[0].unwritten);
    }

    #[test]
    fn tree_sizes() {
        let mut x = ExtMap::empty();
        for i in 0..1000u32 {
            x.list.push(Extent {
                lblk: i * 2,
                len: 1,
                pblk: 1000 + i as u64 * 2,
                unwritten: false,
            });
        }
        // 340 a leaf at 4 KiB: 3 leaves under the root.
        assert_eq!(x.tree_blocks_needed(4096), 3);
        // 84 a leaf at 1 KiB: 12 leaves, 1 index node.
        assert_eq!(x.tree_blocks_needed(1024), 13);
    }
}
