//! A thin pool's metadata in Linux's on-disk format (`dm-thin-metadata.c`
//! and `persistent-data/`), so that `thin_check`, `thin_dump` and LVM,
//! which runs `thin_check` before it activates a pool, read what Eclipse
//! wrote, and Eclipse reads what they or Linux wrote.
//!
//! The pool keeps everything in memory, so a commit writes the whole
//! metadata out again rather than shadowing what changed: every tree, the
//! two space maps, then the superblock. None of the new blocks is one the
//! last commit uses, so until the superblock is written the disk still
//! holds that commit whole, as Linux's transaction manager guarantees.
//! Nothing is shared between two devices' trees (Linux shares a
//! snapshot's nodes with its origin's until either changes), so every
//! metadata block has one reference.
//!
//! Not kept: a metadata snapshot (`held_root` is written as none, and a
//! pool read back has none held) and the times of mappings, all 0.
#![allow(clippy::type_complexity)]

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;
use core::convert::TryInto;

pub const BLOCK: usize = 4096;
/// `THIN_SUPERBLOCK_MAGIC`.
const MAGIC: u64 = 27022010;
const VERSION: u32 = 2;
const SUPERBLOCK_CSUM_XOR: u32 = 160774;
const BTREE_CSUM_XOR: u32 = 121107;
const BITMAP_CSUM_XOR: u32 = 240779;
const INDEX_CSUM_XOR: u32 = 160478;
const INTERNAL_NODE: u32 = 1;
const LEAF_NODE: u32 = 2;
const NODE_HEADER: usize = 32;
/// Space-map entries a bitmap block holds, 2 bits each.
const ENTRIES_PER_BITMAP: u64 = ((BLOCK - 16) * 4) as u64;
/// `MAX_METADATA_BITMAPS`.
const MAX_METADATA_BITMAPS: u64 = 255;
/// `struct disk_device_details`.
const DETAILS_SIZE: usize = 24;
/// `struct disk_index_entry`.
const INDEX_ENTRY: usize = 16;
/// Deepest tree read back: far more than 2^64 keys need.
const MAX_DEPTH: usize = 16;

/// A thin device as the metadata keeps it.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Device {
    /// Its blocks, to the data disk's.
    pub map: BTreeMap<u64, u64>,
    /// The pool's transaction id when it was made.
    pub transaction_id: u64,
}

/// What a commit writes and a load finds.
pub struct Contents<'a> {
    pub transaction_id: u64,
    /// Sectors in a data block.
    pub spb: u64,
    pub data_blocks: u64,
    /// References to each data block.
    pub refs: &'a [u32],
    /// Each device: its id, its map and its transaction id.
    pub devices: Vec<(u32, &'a BTreeMap<u64, u64>, u64)>,
}

/// A metadata disk read back.
pub struct Loaded {
    pub transaction_id: u64,
    pub spb: u64,
    pub data_blocks: u64,
    pub devices: BTreeMap<u32, Device>,
    /// Which metadata blocks the commit read uses.
    pub used: Vec<bool>,
}

/// Why metadata could not be written or read.
#[derive(Debug, PartialEq, Eq)]
pub enum MetaError {
    /// No room on the metadata disk.
    NoSpace,
    /// Not metadata, or damaged.
    Invalid,
    /// The disk failed.
    Io,
}

fn rd32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn rd64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}
fn wr32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn wr64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// `dm_bm_checksum` of a block past its checksum field.
fn checksum(block: &[u8], xor: u32) -> u32 {
    btrfs::crc::crc32c_update(!0, &block[4..]) ^ xor
}
fn seal(block: &mut [u8], xor: u32) {
    let c = checksum(block, xor);
    wr32(block, 0, c);
}
fn sealed(block: &[u8], xor: u32) -> bool {
    rd32(block, 0) == checksum(block, xor)
}

/// `calc_max_entries`: the entries a node holds, a multiple of 3.
fn max_entries(value_size: usize) -> usize {
    (BLOCK - NODE_HEADER) / (8 + value_size) / 3 * 3
}

/// Metadata blocks for a commit, none of them one `avoid` marks.
struct Alloc<'a> {
    avoid: &'a [bool],
    used: Vec<bool>,
    next: usize,
}

impl Alloc<'_> {
    fn take(&mut self) -> Result<u64, MetaError> {
        while self.next < self.used.len() {
            let b = self.next;
            self.next += 1;
            if !self.avoid.get(b).copied().unwrap_or(false) {
                self.used[b] = true;
                return Ok(b as u64);
            }
        }
        Err(MetaError::NoSpace)
    }
}

/// A btree of `keys` (ascending) and their values, `value_size` bytes
/// each, end to end in `values`: its blocks into `out`, its root back.
/// Leaves are filled evenly, so every node but the root is at least a
/// third full, as Linux's btree keeps them.
fn build_tree(
    al: &mut Alloc,
    out: &mut Vec<(u64, Vec<u8>)>,
    keys: &[u64],
    values: &[u8],
    value_size: usize,
) -> Result<u64, MetaError> {
    let mut level: Vec<(u64, u64)> = Vec::new();
    let put = |al: &mut Alloc,
               out: &mut Vec<(u64, Vec<u8>)>,
               flags: u32,
               keys: &[u64],
               vals: &[u8],
               vsize: usize|
     -> Result<u64, MetaError> {
        let b = al.take()?;
        let max = max_entries(vsize);
        let mut n = vec![0u8; BLOCK];
        wr32(&mut n, 4, flags);
        wr64(&mut n, 8, b);
        wr32(&mut n, 16, keys.len() as u32);
        wr32(&mut n, 20, max as u32);
        wr32(&mut n, 24, vsize as u32);
        for (i, k) in keys.iter().enumerate() {
            wr64(&mut n, NODE_HEADER + 8 * i, *k);
        }
        let vbase = NODE_HEADER + 8 * max;
        n[vbase..vbase + vals.len()].copy_from_slice(vals);
        seal(&mut n, BTREE_CSUM_XOR);
        out.push((b, n));
        Ok(b)
    };
    let spread = |len: usize, max: usize| -> Vec<(usize, usize)> {
        let nodes = len.div_ceil(max).max(1);
        (0..nodes)
            .map(|i| (i * len / nodes, (i + 1) * len / nodes))
            .collect()
    };
    for (lo, hi) in spread(keys.len(), max_entries(value_size)) {
        let b = put(
            al,
            out,
            LEAF_NODE,
            &keys[lo..hi],
            &values[lo * value_size..hi * value_size],
            value_size,
        )?;
        level.push((keys.get(lo).copied().unwrap_or(0), b));
    }
    while level.len() > 1 {
        let mut up = Vec::new();
        for (lo, hi) in spread(level.len(), max_entries(8)) {
            let ks: Vec<u64> = level[lo..hi].iter().map(|(k, _)| *k).collect();
            let mut vs = Vec::with_capacity((hi - lo) * 8);
            for (_, b) in &level[lo..hi] {
                vs.extend_from_slice(&b.to_le_bytes());
            }
            let b = put(al, out, INTERNAL_NODE, &ks, &vs, 8)?;
            up.push((ks[0], b));
        }
        level = up;
    }
    Ok(level[0].1)
}

/// A space map's bitmaps, index entries and its tree of counts above 2,
/// for `counts` (one per block, `nr_blocks` of them).
struct SpaceMap {
    bitmaps: Vec<Vec<u8>>,
    index: Vec<[u8; INDEX_ENTRY]>,
    overflow: Vec<(u64, u32)>,
    allocated: u64,
}

fn space_map(nr_blocks: u64, count: impl Fn(u64) -> u32, homes: &[u64]) -> SpaceMap {
    let n = nr_blocks.div_ceil(ENTRIES_PER_BITMAP) as usize;
    let mut sm = SpaceMap {
        bitmaps: Vec::with_capacity(n),
        index: Vec::with_capacity(n),
        overflow: Vec::new(),
        allocated: 0,
    };
    for (i, home) in homes.iter().enumerate().take(n) {
        let mut bm = vec![0u8; BLOCK];
        wr64(&mut bm, 8, *home);
        let first = i as u64 * ENTRIES_PER_BITMAP;
        let mut free = ENTRIES_PER_BITMAP as u32;
        let mut first_free = None;
        for e in 0..ENTRIES_PER_BITMAP {
            let b = first + e;
            let c = if b < nr_blocks { count(b) } else { 0 };
            if c == 0 {
                first_free.get_or_insert(e);
                continue;
            }
            free -= 1;
            sm.allocated += 1;
            let v = c.min(3);
            if v == 3 {
                sm.overflow.push((b, c));
            }
            // `sm_set_bitmap`: entry `e` of a little-endian 64-bit word
            // is bit 2e (high) and bit 2e+1 (low).
            let bit = 2 * (e % 32);
            let word = 16 + (e / 32) as usize * 8;
            let mut w = rd64(&bm, word);
            if v & 2 != 0 {
                w |= 1 << bit;
            }
            if v & 1 != 0 {
                w |= 1 << (bit + 1);
            }
            wr64(&mut bm, word, w);
        }
        seal(&mut bm, BITMAP_CSUM_XOR);
        sm.bitmaps.push(bm);
        let mut ie = [0u8; INDEX_ENTRY];
        wr64(&mut ie, 0, *home);
        wr32(&mut ie, 8, free);
        wr32(&mut ie, 12, first_free.unwrap_or(ENTRIES_PER_BITMAP) as u32);
        sm.index.push(ie);
    }
    sm
}

fn sm_root(nr_blocks: u64, allocated: u64, bitmap_root: u64, ref_root: u64) -> [u8; 32] {
    let mut r = [0u8; 32];
    wr64(&mut r, 0, nr_blocks);
    wr64(&mut r, 8, allocated);
    wr64(&mut r, 16, bitmap_root);
    wr64(&mut r, 24, ref_root);
    r
}

fn overflow_tree(
    al: &mut Alloc,
    out: &mut Vec<(u64, Vec<u8>)>,
    over: &[(u64, u32)],
) -> Result<u64, MetaError> {
    let keys: Vec<u64> = over.iter().map(|(b, _)| *b).collect();
    let mut vals = Vec::with_capacity(over.len() * 4);
    for (_, c) in over {
        vals.extend_from_slice(&c.to_le_bytes());
    }
    build_tree(al, out, &keys, &vals, 4)
}

/// The blocks of a commit of `c` on a metadata disk of `meta_blocks`
/// blocks, none of them one in `avoid` (the last commit's), superblock
/// (block 0) last; and which blocks it uses.
pub fn encode(
    c: &Contents,
    meta_blocks: u64,
    avoid: &[bool],
) -> Result<(Vec<(u64, Vec<u8>)>, Vec<bool>), MetaError> {
    let mut al = Alloc {
        avoid,
        used: vec![false; meta_blocks as usize],
        next: 1,
    };
    if meta_blocks == 0 {
        return Err(MetaError::NoSpace);
    }
    al.used[0] = true;
    let mut out = Vec::new();
    // The metadata space map's own blocks, before anything it counts.
    let meta_bitmaps = meta_blocks.div_ceil(ENTRIES_PER_BITMAP);
    if meta_bitmaps > MAX_METADATA_BITMAPS {
        return Err(MetaError::Invalid);
    }
    let mut meta_homes = Vec::new();
    for _ in 0..meta_bitmaps {
        meta_homes.push(al.take()?);
    }
    let meta_index = al.take()?;
    let meta_refs = build_tree(&mut al, &mut out, &[], &[], 4)?;

    // The mappings: device -> (block -> data block << 24 | time).
    let mut dev_keys = Vec::new();
    let mut dev_roots = Vec::new();
    let mut det_vals = Vec::new();
    for (id, map, txid) in &c.devices {
        let keys: Vec<u64> = map.keys().copied().collect();
        let mut vals = Vec::with_capacity(keys.len() * 8);
        for pb in map.values() {
            vals.extend_from_slice(&(pb << 24).to_le_bytes());
        }
        let root = build_tree(&mut al, &mut out, &keys, &vals, 8)?;
        dev_keys.push(*id as u64);
        dev_roots.extend_from_slice(&root.to_le_bytes());
        let mut det = [0u8; DETAILS_SIZE];
        wr64(&mut det, 0, map.len() as u64);
        wr64(&mut det, 8, *txid);
        det_vals.extend_from_slice(&det);
    }
    let mapping_root = build_tree(&mut al, &mut out, &dev_keys, &dev_roots, 8)?;
    let details_root = build_tree(&mut al, &mut out, &dev_keys, &det_vals, DETAILS_SIZE)?;

    // The data space map: its bitmaps, a btree of their index entries.
    let data_bitmaps = c.data_blocks.div_ceil(ENTRIES_PER_BITMAP);
    let mut data_homes = Vec::new();
    for _ in 0..data_bitmaps {
        data_homes.push(al.take()?);
    }
    let refs = c.refs;
    let dsm = space_map(
        c.data_blocks,
        |b| refs.get(b as usize).copied().unwrap_or(0),
        &data_homes,
    );
    for (home, bm) in data_homes.iter().zip(dsm.bitmaps.iter()) {
        out.push((*home, bm.clone()));
    }
    let idx_keys: Vec<u64> = (0..dsm.index.len() as u64).collect();
    let idx_vals: Vec<u8> = dsm.index.iter().flatten().copied().collect();
    let data_index = build_tree(&mut al, &mut out, &idx_keys, &idx_vals, INDEX_ENTRY)?;
    let data_refs = overflow_tree(&mut al, &mut out, &dsm.overflow)?;

    // Every metadata block this commit uses is now taken: count them.
    let used = al.used.clone();
    let msm = space_map(meta_blocks, |b| used[b as usize] as u32, &meta_homes);
    for (home, bm) in meta_homes.iter().zip(msm.bitmaps.iter()) {
        out.push((*home, bm.clone()));
    }
    let mut mi = vec![0u8; BLOCK];
    wr64(&mut mi, 8, meta_index);
    for (i, ie) in msm.index.iter().enumerate() {
        mi[16 + i * INDEX_ENTRY..16 + (i + 1) * INDEX_ENTRY].copy_from_slice(ie);
    }
    seal(&mut mi, INDEX_CSUM_XOR);
    out.push((meta_index, mi));

    let mut sb = vec![0u8; BLOCK];
    wr64(&mut sb, 32, MAGIC);
    wr32(&mut sb, 40, VERSION);
    wr64(&mut sb, 48, c.transaction_id);
    sb[64..96].copy_from_slice(&sm_root(
        c.data_blocks,
        dsm.allocated,
        data_index,
        data_refs,
    ));
    sb[192..224].copy_from_slice(&sm_root(meta_blocks, msm.allocated, meta_index, meta_refs));
    wr64(&mut sb, 320, mapping_root);
    wr64(&mut sb, 328, details_root);
    wr32(&mut sb, 336, c.spb as u32);
    wr32(&mut sb, 340, (BLOCK / 512) as u32);
    wr64(&mut sb, 344, meta_blocks);
    seal(&mut sb, SUPERBLOCK_CSUM_XOR);
    out.push((0, sb));
    Ok((out, al.used))
}

/// Reads metadata blocks, checking each is a whole one on the disk.
struct Reader<'a> {
    read: &'a dyn Fn(u64, &mut [u8]) -> Result<(), MetaError>,
    nr_blocks: u64,
}

impl Reader<'_> {
    fn block(&self, b: u64, xor: u32) -> Result<Vec<u8>, MetaError> {
        if b >= self.nr_blocks {
            return Err(MetaError::Invalid);
        }
        let mut buf = vec![0u8; BLOCK];
        (self.read)(b, &mut buf)?;
        if !sealed(&buf, xor) || rd64(&buf, 8) != b {
            return Err(MetaError::Invalid);
        }
        Ok(buf)
    }

    /// Every (key, value) of the btree at `root`, in order.
    fn walk(
        &self,
        root: u64,
        value_size: usize,
        f: &mut dyn FnMut(u64, &[u8]) -> Result<(), MetaError>,
    ) -> Result<(), MetaError> {
        self.walk_at(root, value_size, 0, f)
    }

    fn walk_at(
        &self,
        b: u64,
        value_size: usize,
        depth: usize,
        f: &mut dyn FnMut(u64, &[u8]) -> Result<(), MetaError>,
    ) -> Result<(), MetaError> {
        if depth > MAX_DEPTH {
            return Err(MetaError::Invalid);
        }
        let n = self.block(b, BTREE_CSUM_XOR)?;
        let (flags, nr, max, vsize) = (
            rd32(&n, 4),
            rd32(&n, 16) as usize,
            rd32(&n, 20) as usize,
            rd32(&n, 24) as usize,
        );
        if nr > max || NODE_HEADER + max * (8 + vsize) > BLOCK {
            return Err(MetaError::Invalid);
        }
        let vbase = NODE_HEADER + 8 * max;
        for i in 0..nr {
            let key = rd64(&n, NODE_HEADER + 8 * i);
            let v = &n[vbase + i * vsize..vbase + (i + 1) * vsize];
            if flags & INTERNAL_NODE != 0 {
                if vsize != 8 {
                    return Err(MetaError::Invalid);
                }
                self.walk_at(rd64(v, 0), value_size, depth + 1, f)?;
            } else {
                if vsize != value_size {
                    return Err(MetaError::Invalid);
                }
                f(key, v)?;
            }
        }
        Ok(())
    }
}

/// The metadata on a disk of `disk_blocks` metadata blocks, through
/// `read`; `None` if it holds none (a first block of zeros, a new pool).
pub fn decode(
    read: &dyn Fn(u64, &mut [u8]) -> Result<(), MetaError>,
    disk_blocks: u64,
) -> Result<Option<Loaded>, MetaError> {
    if disk_blocks == 0 {
        return Err(MetaError::Invalid);
    }
    let mut sb = vec![0u8; BLOCK];
    read(0, &mut sb)?;
    if sb.iter().all(|b| *b == 0) {
        return Ok(None);
    }
    if rd64(&sb, 32) != MAGIC || !sealed(&sb, SUPERBLOCK_CSUM_XOR) || rd64(&sb, 8) != 0 {
        return Err(MetaError::Invalid);
    }
    if !(1..=2).contains(&rd32(&sb, 40)) || rd32(&sb, 340) as usize != BLOCK / 512 {
        return Err(MetaError::Invalid);
    }
    // Incompatible features this reader does not know.
    if rd32(&sb, 360) != 0 {
        return Err(MetaError::Invalid);
    }
    let nr_blocks = rd64(&sb, 344).min(disk_blocks);
    let r = Reader { read, nr_blocks };
    let data_blocks = rd64(&sb, 64);
    let mut details: BTreeMap<u32, u64> = BTreeMap::new();
    r.walk(rd64(&sb, 328), DETAILS_SIZE, &mut |k, v| {
        details.insert(k as u32, rd64(v, 8));
        Ok(())
    })?;
    let mut roots = Vec::new();
    r.walk(rd64(&sb, 320), 8, &mut |k, v| {
        roots.push((k as u32, rd64(v, 0)));
        Ok(())
    })?;
    let mut devices = BTreeMap::new();
    for (id, root) in roots {
        let mut d = Device {
            map: BTreeMap::new(),
            transaction_id: details.get(&id).copied().unwrap_or(0),
        };
        r.walk(root, 8, &mut |k, v| {
            let pb = rd64(v, 0) >> 24;
            if pb >= data_blocks {
                return Err(MetaError::Invalid);
            }
            d.map.insert(k, pb);
            Ok(())
        })?;
        devices.insert(id, d);
    }
    // Which blocks it uses: its metadata space map says.
    let mut used = vec![false; disk_blocks as usize];
    let mi = r.block(rd64(&sb, 208), INDEX_CSUM_XOR)?;
    let bitmaps = rd64(&sb, 192)
        .div_ceil(ENTRIES_PER_BITMAP)
        .min(MAX_METADATA_BITMAPS);
    for i in 0..bitmaps as usize {
        let bm = r.block(rd64(&mi, 16 + i * INDEX_ENTRY), BITMAP_CSUM_XOR)?;
        for e in 0..ENTRIES_PER_BITMAP {
            let b = i as u64 * ENTRIES_PER_BITMAP + e;
            if b >= disk_blocks {
                break;
            }
            let w = rd64(&bm, 16 + (e / 32) as usize * 8);
            if (w >> (2 * (e % 32))) & 3 != 0 {
                used[b as usize] = true;
            }
        }
    }
    used[0] = true;
    Ok(Some(Loaded {
        transaction_id: rd64(&sb, 48),
        spb: rd32(&sb, 336) as u64,
        data_blocks,
        devices,
        used,
    }))
}
