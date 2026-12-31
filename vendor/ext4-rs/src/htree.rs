//! Indexed directories (`dir_index`): a tree of name hashes over the
//! blocks of a directory, as Linux writes it.
//!
//! Block 0 is the root: `.` and `..` (whose entry takes the rest of the
//! block), then the root info, then `(hash, block)` pairs. A deeper index
//! block is one empty entry over the whole block, then pairs. The first
//! pair of a block holds its count and limit in place of a hash. Leaves
//! are ordinary directory blocks, each holding the names whose hash falls
//! between its pair's hash and the next one's. With `metadata_csum` an
//! index block ends its pairs' room with 8 bytes: zero, then a checksum.

use alloc::vec::Vec;

use crate::crc::crc32c;
use crate::dir::{entry_len, rec_len_from_disk, rec_len_to_disk, write_entry, TAIL};
use crate::fs::Ext4;
use crate::layout::*;
use crate::{le, Error, Result};

pub const HASH_LEGACY: u8 = 0;
pub const HASH_HALF_MD4: u8 = 1;
pub const HASH_TEA: u8 = 2;

const FLAG_SIGNED_HASH: u32 = 0x1;
const FLAG_UNSIGNED_HASH: u32 = 0x2;
/// Where the root's pairs start: after `.`, `..` and the root info.
const ROOT_PAIRS: usize = 0x20;
const NODE_PAIRS: usize = 8;

/// The name's bytes as words, padded the way ext4 pads them.
fn words(msg: &[u8], num: usize, signed: bool, out: &mut [u32; 8]) {
    let len = msg.len() as u32;
    let mut pad = len | (len << 8);
    pad |= pad << 16;
    let mut val = pad;
    let take = msg.len().min(num * 4);
    let mut n = 0;
    for (i, &c) in msg[..take].iter().enumerate() {
        let c = if signed {
            c as i8 as i32 as u32
        } else {
            c as u32
        };
        val = c.wrapping_add(val << 8);
        if i % 4 == 3 {
            out[n] = val;
            n += 1;
            val = pad;
        }
    }
    if n < num {
        out[n] = val;
        n += 1;
    }
    while n < num {
        out[n] = pad;
        n += 1;
    }
}

fn half_md4(buf: &mut [u32; 4], x: &[u32; 8]) {
    let f = |x: u32, y: u32, z: u32| z ^ (x & (y ^ z));
    let g = |x: u32, y: u32, z: u32| (x & y).wrapping_add((x ^ y) & z);
    let h = |x: u32, y: u32, z: u32| x ^ y ^ z;
    let [mut a, mut b, mut c, mut d] = *buf;
    macro_rules! r {
        ($f:ident, $a:ident, $b:ident, $c:ident, $d:ident, $x:expr, $s:expr) => {
            $a = $a
                .wrapping_add($f($b, $c, $d))
                .wrapping_add($x)
                .rotate_left($s);
        };
    }
    const K2: u32 = 0x5A82_7999;
    const K3: u32 = 0x6ED9_EBA1;
    r!(f, a, b, c, d, x[0], 3);
    r!(f, d, a, b, c, x[1], 7);
    r!(f, c, d, a, b, x[2], 11);
    r!(f, b, c, d, a, x[3], 19);
    r!(f, a, b, c, d, x[4], 3);
    r!(f, d, a, b, c, x[5], 7);
    r!(f, c, d, a, b, x[6], 11);
    r!(f, b, c, d, a, x[7], 19);
    r!(g, a, b, c, d, x[1].wrapping_add(K2), 3);
    r!(g, d, a, b, c, x[3].wrapping_add(K2), 5);
    r!(g, c, d, a, b, x[5].wrapping_add(K2), 9);
    r!(g, b, c, d, a, x[7].wrapping_add(K2), 13);
    r!(g, a, b, c, d, x[0].wrapping_add(K2), 3);
    r!(g, d, a, b, c, x[2].wrapping_add(K2), 5);
    r!(g, c, d, a, b, x[4].wrapping_add(K2), 9);
    r!(g, b, c, d, a, x[6].wrapping_add(K2), 13);
    r!(h, a, b, c, d, x[3].wrapping_add(K3), 3);
    r!(h, d, a, b, c, x[7].wrapping_add(K3), 9);
    r!(h, c, d, a, b, x[2].wrapping_add(K3), 11);
    r!(h, b, c, d, a, x[6].wrapping_add(K3), 15);
    r!(h, a, b, c, d, x[1].wrapping_add(K3), 3);
    r!(h, d, a, b, c, x[5].wrapping_add(K3), 9);
    r!(h, c, d, a, b, x[0].wrapping_add(K3), 11);
    r!(h, b, c, d, a, x[4].wrapping_add(K3), 15);
    buf[0] = buf[0].wrapping_add(a);
    buf[1] = buf[1].wrapping_add(b);
    buf[2] = buf[2].wrapping_add(c);
    buf[3] = buf[3].wrapping_add(d);
}

fn tea(buf: &mut [u32; 4], x: &[u32; 8]) {
    let (mut b0, mut b1) = (buf[0], buf[1]);
    let mut sum = 0u32;
    for _ in 0..16 {
        sum = sum.wrapping_add(0x9E37_79B9);
        b0 = b0.wrapping_add(
            ((b1 << 4).wrapping_add(x[0])) ^ b1.wrapping_add(sum) ^ ((b1 >> 5).wrapping_add(x[1])),
        );
        b1 = b1.wrapping_add(
            ((b0 << 4).wrapping_add(x[2])) ^ b0.wrapping_add(sum) ^ ((b0 >> 5).wrapping_add(x[3])),
        );
    }
    buf[0] = buf[0].wrapping_add(b0);
    buf[1] = buf[1].wrapping_add(b1);
}

fn legacy(name: &[u8], signed: bool) -> u32 {
    let (mut h0, mut h1) = (0x12a3_fe2du32, 0x37ab_e8f9u32);
    for &c in name {
        let c = if signed {
            c as i8 as i32 as u32
        } else {
            c as u32
        };
        let mut h = h1.wrapping_add(h0 ^ c.wrapping_mul(7_152_373));
        if h & 0x8000_0000 != 0 {
            h = h.wrapping_sub(0x7fff_ffff);
        }
        h1 = h0;
        h0 = h;
    }
    h0 << 1
}

/// The hash of `name` and its minor hash, as ext4 sorts a directory by:
/// `version` is the hash kind, `seed` the volume's hash seed (all zero:
/// the default one).
pub fn dir_hash(version: u8, signed: bool, seed: [u32; 4], name: &[u8]) -> Option<(u32, u32)> {
    let mut buf = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    if seed.iter().any(|&w| w != 0) {
        buf = seed;
    }
    let mut x = [0u32; 8];
    let (hash, minor) = match version {
        HASH_LEGACY => (legacy(name, signed), 0),
        HASH_HALF_MD4 => {
            let mut p = name;
            loop {
                words(p, 8, signed, &mut x);
                half_md4(&mut buf, &x);
                if p.len() <= 32 {
                    break;
                }
                p = &p[32..];
            }
            (buf[1], buf[2])
        }
        HASH_TEA => {
            let mut p = name;
            loop {
                words(p, 4, signed, &mut x);
                tea(&mut buf, &x);
                if p.len() <= 16 {
                    break;
                }
                p = &p[16..];
            }
            (buf[0], buf[1])
        }
        _ => return None,
    };
    let mut hash = hash & !1;
    if hash == 0x7fff_ffff << 1 {
        hash = (0x7fff_ffff - 1) << 1;
    }
    Some((hash, minor))
}

/// An index block on the way from the root to a leaf.
#[derive(Clone, Copy)]
struct Frame {
    pblk: u64,
    /// Where its pairs start.
    at: usize,
    /// The pair followed.
    idx: usize,
}

fn count(b: &[u8], at: usize) -> usize {
    le::u16(b, at + 2) as usize
}

fn limit(b: &[u8], at: usize) -> usize {
    le::u16(b, at) as usize
}

fn pair_hash(b: &[u8], at: usize, i: usize) -> u32 {
    if i == 0 {
        0
    } else {
        le::u32(b, at + i * 8)
    }
}

fn pair_block(b: &[u8], at: usize, i: usize) -> u32 {
    le::u32(b, at + i * 8 + 4)
}

impl Ext4 {
    fn dx_tail(&self) -> usize {
        if self.csum {
            8
        } else {
            0
        }
    }

    fn dx_limit(&self, at: usize) -> usize {
        (self.bs - at - self.dx_tail()) / 8
    }

    fn dx_max_levels(&self) -> usize {
        if self.incompat() & INCOMPAT_LARGEDIR != 0 {
            3
        } else {
            2
        }
    }

    /// The hash kind and signedness names in `dir` are sorted by, from its
    /// root's kind.
    fn dx_hash_of(&self, version: u8, name: &[u8]) -> Option<u32> {
        let sb = self.superblock();
        let flags = le::u32(sb, S_FLAGS);
        let signed = flags & FLAG_UNSIGNED_HASH == 0 || flags & FLAG_SIGNED_HASH != 0;
        let mut seed = [0u32; 4];
        for (i, w) in seed.iter_mut().enumerate() {
            *w = le::u32(sb, S_HASH_SEED + i * 4);
        }
        dir_hash(version, signed, seed, name).map(|(h, _)| h)
    }

    /// Whether `dir` can be kept indexed by this code: the feature is on,
    /// the names are not folded and the root is one it understands.
    pub(crate) fn dx_usable(&mut self, dir: u32) -> Result<bool> {
        if self.compat() & COMPAT_DIR_INDEX == 0 {
            return Ok(false);
        }
        let flags = le::u32(&self.node(dir)?.raw, I_FLAGS);
        if flags & (FL_CASEFOLD | FL_INLINE_DATA) != 0 {
            return Ok(false);
        }
        if flags & FL_INDEX == 0 {
            return Ok(true);
        }
        let p = self.dir_pblk(dir, 0)?;
        let max = self.dx_max_levels();
        let want = (self.bs - ROOT_PAIRS - self.dx_tail()) / 8;
        let root = self.block(p)?;
        Ok(le::u32(root, 0x18) == 0
            && root[0x1C] <= HASH_TEA
            && root[0x1D] == 8
            && (root[0x1E] as usize) < max
            && limit(root, ROOT_PAIRS) == want)
    }

    /// The checksum of an index block whose pairs start at `at`.
    pub(crate) fn dx_seal(&mut self, dir: u32, pblk: u64, at: usize) -> Result<()> {
        if !self.csum {
            return Ok(());
        }
        let gen = le::u32(&self.node(dir)?.raw, I_GENERATION);
        let seed = self.inode_csum_seed(dir, gen);
        let bs = self.bs;
        let b = self.block_mut(pblk)?;
        let t = at + limit(b, at) * 8;
        if t + 8 > bs {
            return Err(Error::Corrupt("directory index limit"));
        }
        le::put32(b, t, 0);
        let c = crc32c(seed, &b[..at + count(b, at) * 8]);
        // The tail as if its checksum were zero.
        let c = crc32c(c, &b[t..t + 4]);
        let c = crc32c(c, &[0; 4]);
        le::put32(b, t + 4, c);
        Ok(())
    }
}

/// Where the pairs of an index block of an indexed directory start, if
/// the block is one.
pub(crate) fn pairs_at(blk: &[u8], bs: usize) -> Option<usize> {
    let rec0 = rec_len_from_disk(le::u16(blk, 4), bs);
    if le::u32(blk, 0) == 0 && rec0 == bs && blk[6] == 0 {
        return Some(NODE_PAIRS);
    }
    if rec0 == 12
        && blk[6] == 1
        && blk[8] == b'.'
        && blk[18] == 2
        && &blk[20..22] == b".."
        && rec_len_from_disk(le::u16(blk, 16), bs) == bs - 12
    {
        return Some(0x18 + blk[0x1D] as usize);
    }
    None
}

impl Ext4 {
    /// A new block at the end of `dir`, zeroed: its logical and physical
    /// numbers.
    pub(crate) fn dir_grow(&mut self, dir: u32) -> Result<(u64, u64)> {
        let n = self.dir_nblocks(dir)?;
        let goal = match self.map(dir)?.goal(n) {
            Some(g) => g,
            None => self.inode_table_of((dir - 1) / self.ipg),
        };
        if self.quota_room(dir, 1)? < 1 {
            return Err(Error::QuotaExceeded);
        }
        let (p, _) = self.alloc_blocks(goal, 1)?;
        self.block_new(p)?.fill(0);
        self.map_insert(dir, n, p, 1, false)?;
        self.add_blocks(dir, 1)?;
        self.account_tree(dir)?;
        let size = (n + 1) * self.bs as u64;
        crate::ops::set_inode_size(&mut self.node(dir)?.raw, size);
        self.node(dir)?.dirty = true;
        Ok((n, p))
    }

    /// Room for `n` new blocks of `dir`, asked before the index changes so
    /// that it is never left half split.
    fn dx_room(&mut self, dir: u32, n: u64) -> Result<()> {
        if self.quota_room(dir, n)? < n {
            return Err(Error::QuotaExceeded);
        }
        // The blocks and what the extent tree may need for them.
        if self.free_blocks_total() < n + 4 {
            return Err(Error::NoSpace);
        }
        Ok(())
    }

    /// Write `entries` into leaf block `pblk` of `dir`, packed in order:
    /// where each went.
    fn write_leaf(
        &mut self,
        dir: u32,
        pblk: u64,
        entries: &[(Vec<u8>, u32, u8)],
    ) -> Result<Vec<usize>> {
        let bs = self.bs;
        let area = if self.csum { bs - TAIL } else { bs };
        let b = self.block_mut(pblk)?;
        b.fill(0);
        let mut offs = Vec::with_capacity(entries.len());
        let mut at = 0;
        for (i, (name, ino, ft)) in entries.iter().enumerate() {
            let rec = if i + 1 == entries.len() {
                area - at
            } else {
                entry_len(name.len())
            };
            write_entry(b, at, *ino, rec_len_to_disk(rec, bs), name, *ft);
            offs.push(at);
            at += rec;
        }
        if entries.is_empty() {
            le::put16(b, 4, rec_len_to_disk(area, bs));
        }
        self.seal_dir_block(dir, pblk)?;
        Ok(offs)
    }

    /// Make one-block `dir` indexed, its names moved to a leaf: false
    /// when its first block is not laid out as Linux needs it.
    pub(crate) fn dx_make(&mut self, dir: u32) -> Result<bool> {
        let bs = self.bs;
        let root_p = self.dir_pblk(dir, 0)?;
        let blk = self.block(root_p)?.to_vec();
        let ents = self.parse_block(&blk)?;
        if ents.len() < 2
            || ents[0].off != 0
            || ents[0].rec != 12
            || &blk[8..9] != b"."
            || ents[1].off != 12
            || blk[18] != 2
            || &blk[20..22] != b".."
        {
            return Ok(false);
        }
        self.dx_room(dir, 2)?;
        let names: Vec<(Vec<u8>, u32, u8)> = ents[2..]
            .iter()
            .filter(|r| r.ino != 0)
            .map(|r| {
                (
                    blk[r.off + 8..r.off + 8 + r.name_len].to_vec(),
                    r.ino,
                    r.ftype,
                )
            })
            .collect();
        let (leaf, leaf_p) = self.dir_grow(dir)?;
        self.write_leaf(dir, leaf_p, &names)?;
        let def = self.superblock()[S_DEF_HASH_VERSION];
        let version = if def <= HASH_TEA { def } else { HASH_HALF_MD4 };
        let lim = self.dx_limit(ROOT_PAIRS);
        {
            let b = self.block_mut(root_p)?;
            for x in &mut b[24..] {
                *x = 0;
            }
            le::put16(b, 16, rec_len_to_disk(bs - 12, bs));
            b[0x1C] = version;
            b[0x1D] = 8;
            le::put16(b, ROOT_PAIRS, lim as u16);
            le::put16(b, ROOT_PAIRS + 2, 1);
            le::put32(b, ROOT_PAIRS + 4, leaf as u32);
        }
        let n = self.node(dir)?;
        let flags = le::u32(&n.raw, I_FLAGS);
        le::put32(&mut n.raw, I_FLAGS, flags | FL_INDEX);
        n.dirty = true;
        n.names = None;
        self.dx_seal(dir, root_p, ROOT_PAIRS)?;
        Ok(true)
    }

    /// Put `(hash, block)` after the pair `f` follows.
    fn dx_insert(&mut self, dir: u32, f: Frame, hash: u32, block: u32) -> Result<()> {
        let b = self.block_mut(f.pblk)?;
        let c = count(b, f.at);
        if c >= limit(b, f.at) {
            return Err(Error::Corrupt("directory index full"));
        }
        let from = f.at + (f.idx + 1) * 8;
        let end = f.at + c * 8;
        b.copy_within(from..end, from + 8);
        le::put32(b, from, hash);
        le::put32(b, from + 4, block);
        le::put16(b, f.at + 2, (c + 1) as u16);
        self.dx_seal(dir, f.pblk, f.at)
    }

    /// Add `name` to indexed `dir`, splitting the leaf it hashes to (and
    /// the index blocks above it) when full.
    pub(crate) fn dx_add(&mut self, dir: u32, name: &[u8], ino: u32, ftype: u8) -> Result<()> {
        let nblocks = self.dir_nblocks(dir)?;
        let root_p = self.dir_pblk(dir, 0)?;
        let root = self.block(root_p)?;
        let version = root[0x1C];
        let levels = root[0x1E] as usize;
        let hash = self
            .dx_hash_of(version, name)
            .ok_or(Error::Corrupt("directory hash"))?;
        // Down to the leaf.
        let mut path: Vec<Frame> = Vec::with_capacity(levels + 2);
        let (mut pblk, mut at) = (root_p, ROOT_PAIRS);
        let leaf = loop {
            let want = self.dx_limit(at);
            let b = self.block(pblk)?;
            let c = count(b, at);
            if c == 0 || c > limit(b, at) || limit(b, at) != want {
                return Err(Error::Corrupt("directory index"));
            }
            let (mut lo, mut hi) = (1, c);
            while lo < hi {
                let m = (lo + hi) / 2;
                if pair_hash(b, at, m) > hash {
                    hi = m;
                } else {
                    lo = m + 1;
                }
            }
            let idx = lo - 1;
            let child = pair_block(b, at, idx) as u64;
            path.push(Frame { pblk, at, idx });
            if child == 0 || child >= nblocks {
                return Err(Error::Corrupt("directory index block"));
            }
            let cp = self.dir_pblk(dir, child)?;
            if path.len() > levels {
                break (child, cp);
            }
            pblk = cp;
            at = NODE_PAIRS;
        };
        if self.block_insert(dir, leaf.0, leaf.1, name, ino, ftype)? {
            return Ok(());
        }
        // Full index blocks above the leaf, from the bottom up.
        let mut j = path.len();
        while j > 0 {
            let b = self.block(path[j - 1].pblk)?;
            if count(b, path[j - 1].at) < limit(b, path[j - 1].at) {
                break;
            }
            j -= 1;
        }
        let grow_root = j == 0;
        if grow_root && levels + 1 >= self.dx_max_levels() {
            return Err(Error::NoSpace);
        }
        self.dx_room(dir, (path.len() - j + 1 + grow_root as usize) as u64)?;
        if grow_root {
            // The root's pairs go to a new index block under it.
            let (nl, np) = self.dir_grow(dir)?;
            let r = self.block(root_p)?.to_vec();
            let c = count(&r, ROOT_PAIRS);
            let lim = self.dx_limit(NODE_PAIRS);
            {
                let bs = self.bs;
                let b = self.block_mut(np)?;
                le::put16(b, 4, rec_len_to_disk(bs, bs));
                b[NODE_PAIRS..NODE_PAIRS + c * 8]
                    .copy_from_slice(&r[ROOT_PAIRS..ROOT_PAIRS + c * 8]);
                le::put16(b, NODE_PAIRS, lim as u16);
            }
            self.dx_seal(dir, np, NODE_PAIRS)?;
            {
                let b = self.block_mut(root_p)?;
                le::put16(b, ROOT_PAIRS + 2, 1);
                le::put32(b, ROOT_PAIRS + 4, nl as u32);
                b[0x1E] += 1;
            }
            self.dx_seal(dir, root_p, ROOT_PAIRS)?;
            let idx = path[0].idx;
            path[0].idx = 0;
            path.insert(
                1,
                Frame {
                    pblk: np,
                    at: NODE_PAIRS,
                    idx,
                },
            );
            j = 2;
        }
        // Split each full index block, top down: its upper half goes to a
        // new block named in its parent, which has room by now.
        for l in j..path.len() {
            let f = path[l];
            let (nl, np) = self.dir_grow(dir)?;
            let b = self.block(f.pblk)?.to_vec();
            let c = count(&b, f.at);
            let half = c / 2;
            let lim = self.dx_limit(NODE_PAIRS);
            {
                let bs = self.bs;
                let nb = self.block_mut(np)?;
                le::put16(nb, 4, rec_len_to_disk(bs, bs));
                nb[NODE_PAIRS..NODE_PAIRS + (c - half) * 8]
                    .copy_from_slice(&b[f.at + half * 8..f.at + c * 8]);
                le::put16(nb, NODE_PAIRS, lim as u16);
                le::put16(nb, NODE_PAIRS + 2, (c - half) as u16);
            }
            self.dx_seal(dir, np, NODE_PAIRS)?;
            le::put16(self.block_mut(f.pblk)?, f.at + 2, half as u16);
            self.dx_seal(dir, f.pblk, f.at)?;
            self.dx_insert(dir, path[l - 1], pair_hash(&b, f.at, half), nl as u32)?;
            if f.idx >= half {
                path[l] = Frame {
                    pblk: np,
                    at: NODE_PAIRS,
                    idx: f.idx - half,
                };
                path[l - 1].idx += 1;
            }
        }
        // Split the leaf, the new name with its names, by hash.
        let blk = self.block(leaf.1)?.to_vec();
        let mut all: Vec<(u32, Vec<u8>, u32, u8)> = Vec::new();
        for r in self.parse_block(&blk)? {
            if r.ino != 0 {
                let n = blk[r.off + 8..r.off + 8 + r.name_len].to_vec();
                let h = self
                    .dx_hash_of(version, &n)
                    .ok_or(Error::Corrupt("directory hash"))?;
                all.push((h, n, r.ino, r.ftype));
            }
        }
        all.push((hash, name.to_vec(), ino, ftype));
        all.sort_by_key(|e| e.0);
        let total: usize = all.iter().map(|e| entry_len(e.1.len())).sum();
        // The split that leaves both halves closest to equal.
        let (mut best, mut best_diff, mut low) = (1, usize::MAX, 0);
        for s in 1..all.len() {
            low += entry_len(all[s - 1].1.len());
            let diff = low.abs_diff(total - low);
            if diff < best_diff {
                best = s;
                best_diff = diff;
            }
        }
        let split_hash = all[best].0 | (all[best].0 == all[best - 1].0) as u32;
        let (nl, np) = self.dir_grow(dir)?;
        let lower: Vec<_> = all[..best]
            .iter()
            .map(|e| (e.1.clone(), e.2, e.3))
            .collect();
        let upper: Vec<_> = all[best..]
            .iter()
            .map(|e| (e.1.clone(), e.2, e.3))
            .collect();
        let lo_offs = self.write_leaf(dir, leaf.1, &lower)?;
        let hi_offs = self.write_leaf(dir, np, &upper)?;
        let parent = *path.last().unwrap();
        self.dx_insert(dir, parent, split_hash, nl as u32)?;
        if self.node(dir)?.names.is_some() {
            for (e, off) in lower.iter().zip(lo_offs) {
                self.note_name(dir, &e.0, Some((leaf.0, off)))?;
            }
            for (e, off) in upper.iter().zip(hi_offs) {
                self.note_name(dir, &e.0, Some((nl, off)))?;
            }
        }
        Ok(())
    }
}
