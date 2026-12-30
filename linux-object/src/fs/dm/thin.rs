//! `thin-pool` and `thin`: thin provisioning, as Linux's `dm-thin.c` reads
//! its table lines, its messages and answers `dmsetup status`.
//!
//! A pool shares one data disk among thin devices, each a map from its own
//! blocks to the data disk's, filled in by the first write of a block. A
//! snapshot (`create_snap`) starts with its origin's map, and a write to a
//! block the two still share copies it first. What a pool knows is on its
//! metadata disk after every commit (a flush of a thin device, a suspend, a
//! message), so a pool made again on the same disks finds its devices.
//!
//! The metadata is in a format of Eclipse's own, not Linux's btree one:
//! `thin_check` and `thin_dump` cannot read it. A disk whose first block is
//! zero is a new pool, as for Linux.
//!
//! Differences from Linux: a write that finds no free block fails at once,
//! also when the pool queues (`queue_if_no_space`, where Linux waits up to
//! `no_space_timeout`, 60 s, for the pool to grow and then fails it); there
//! is no discard; and the low water mark makes no event.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::convert::TryInto;
use core::sync::atomic::{AtomicUsize, Ordering};

use lazy_static::lazy_static;
use spin::{Mutex, RwLock};
use zcore_drivers::scheme::BlockScheme;
use zcore_drivers::{DeviceError, DeviceResult};

use super::target::{Opener, Target, Under, SECTOR};
use crate::error::{LxError, LxResult};

/// `DATA_DEV_BLOCK_SIZE_MIN_SECTORS`: 64 KiB.
const BLOCK_MIN: u64 = 128;
/// `DATA_DEV_BLOCK_SIZE_MAX_SECTORS`: 1 GiB.
const BLOCK_MAX: u64 = 2 * 1024 * 1024;
/// `MAX_DEV_ID`.
const MAX_DEV_ID: u64 = (1 << 24) - 1;
/// `THIN_METADATA_MAX_SECTORS`, the most of a metadata disk Linux uses.
const META_MAX_SECTORS: u64 = 255 * (1 << 14) * 8;
/// The metadata block, as `dmsetup status` counts the metadata disk.
const META_BLOCK: usize = 4096;
const MAGIC: u64 = u64::from_le_bytes(*b"ECLTHIN\0");
const VERSION: u32 = 1;
/// One record of the metadata: dev id, kind, block, data block.
const RECORD: usize = 24;
const KIND_DEVICE: u32 = 0;
const KIND_MAP: u32 = 1;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Features {
    skip_block_zeroing: bool,
    ignore_discard: bool,
    no_discard_passdown: bool,
    read_only: bool,
    error_if_no_space: bool,
}

impl Features {
    fn parse(words: &[&str]) -> LxResult<Self> {
        let mut f = Self::default();
        for w in words {
            match w.to_ascii_lowercase().as_str() {
                "skip_block_zeroing" => f.skip_block_zeroing = true,
                "ignore_discard" => f.ignore_discard = true,
                "no_discard_passdown" => f.no_discard_passdown = true,
                "read_only" => f.read_only = true,
                "error_if_no_space" => f.error_if_no_space = true,
                _ => return Err(LxError::EINVAL),
            }
        }
        Ok(f)
    }
    /// `emit_flags`.
    fn emit(&self) -> String {
        let names = [
            (self.skip_block_zeroing, "skip_block_zeroing"),
            (self.ignore_discard, "ignore_discard"),
            (self.no_discard_passdown, "no_discard_passdown"),
            (self.read_only, "read_only"),
            (self.error_if_no_space, "error_if_no_space"),
        ];
        let on: Vec<&str> = names.iter().filter(|(b, _)| *b).map(|(_, n)| *n).collect();
        let mut s = format!("{} ", on.len());
        for n in on {
            s.push_str(n);
            s.push(' ');
        }
        s
    }
}

/// One thin device of a pool.
#[derive(Default)]
struct Thin {
    /// Its blocks, to the data disk's.
    map: BTreeMap<u64, u64>,
    /// Thin targets open on it: it cannot be deleted while there are.
    open: usize,
}

struct State {
    /// How many data blocks the pool has.
    blocks: u64,
    /// How many maps hold each data block; 0 is free.
    refs: Vec<u32>,
    /// Where the search for a free block starts.
    hint: usize,
    thins: BTreeMap<u32, Thin>,
    transaction_id: u64,
    /// `reserve_metadata_snap` was asked, and not released.
    held: bool,
    out_of_space: bool,
    /// Something changed since the last commit.
    dirty: bool,
}

impl State {
    fn free_blocks(&self) -> u64 {
        self.refs.iter().filter(|r| **r == 0).count() as u64
    }
    fn alloc(&mut self) -> DeviceResult<u64> {
        let n = self.refs.len();
        for k in 0..n {
            let i = (self.hint + k) % n;
            if self.refs[i] == 0 {
                self.refs[i] = 1;
                self.hint = i + 1;
                self.dirty = true;
                return Ok(i as u64);
            }
        }
        self.out_of_space = true;
        Err(DeviceError::IoError)
    }
    fn unref(&mut self, b: u64) {
        if let Some(r) = self.refs.get_mut(b as usize) {
            *r = r.saturating_sub(1);
        }
        self.dirty = true;
    }
    fn records(&self) -> usize {
        self.thins.values().map(|t| 1 + t.map.len()).sum()
    }
}

/// A pool: what every table naming its metadata disk shares, as Linux's
/// `__pool_find` finds the pool of a metadata device again on a reload.
pub struct Pool {
    meta_rdev: usize,
    meta: Arc<dyn BlockScheme>,
    /// Sectors in a data block.
    spb: u64,
    data: RwLock<Option<Arc<dyn BlockScheme>>>,
    features: RwLock<Features>,
    /// The mapped device whose live table has this pool, once one has.
    bound: AtomicUsize,
    st: Mutex<State>,
}

lazy_static! {
    static ref POOLS: Mutex<Vec<Weak<Pool>>> = Mutex::new(Vec::new());
}

/// The pool whose table is live on the mapped device `rdev`.
pub fn pool_bound_to(rdev: usize) -> Option<Arc<Pool>> {
    POOLS
        .lock()
        .iter()
        .filter_map(Weak::upgrade)
        .find(|p| p.bound.load(Ordering::Acquire) == rdev)
}

fn rd32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn rd64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

impl Pool {
    /// The pool of metadata disk `meta`, found again or read from it.
    fn find_or_load(meta: &Under, spb: u64) -> LxResult<Arc<Pool>> {
        let mut pools = POOLS.lock();
        pools.retain(|w| w.strong_count() > 0);
        if let Some(p) = pools
            .iter()
            .filter_map(Weak::upgrade)
            .find(|p| p.meta_rdev == meta.rdev)
        {
            if p.spb != spb {
                return Err(LxError::EINVAL);
            }
            return Ok(p);
        }
        let st = Self::load(&*meta.block, spb)?;
        let p = Arc::new(Pool {
            meta_rdev: meta.rdev,
            meta: meta.block.clone(),
            spb,
            data: RwLock::new(None),
            features: RwLock::new(Features::default()),
            bound: AtomicUsize::new(usize::MAX),
            st: Mutex::new(st),
        });
        pools.push(Arc::downgrade(&p));
        Ok(p)
    }

    fn load(meta: &dyn BlockScheme, spb: u64) -> LxResult<State> {
        let mut st = State {
            blocks: 0,
            refs: Vec::new(),
            hint: 0,
            thins: BTreeMap::new(),
            transaction_id: 0,
            held: false,
            out_of_space: false,
            dirty: true,
        };
        if (meta.block_count() as u64) < (META_BLOCK / SECTOR) as u64 {
            return Err(LxError::EINVAL);
        }
        let mut head = vec![0u8; META_BLOCK];
        meta.read_block(0, &mut head).map_err(|_| LxError::EIO)?;
        if head.iter().all(|b| *b == 0) {
            return Ok(st);
        }
        if rd64(&head, 0) != MAGIC || rd32(&head, 8) != VERSION || rd64(&head, 24) != spb {
            return Err(LxError::EINVAL);
        }
        st.transaction_id = rd64(&head, 16);
        st.blocks = rd64(&head, 32);
        let n = rd64(&head, 40) as usize;
        st.held = rd32(&head, 12) != 0;
        st.refs = vec![0; st.blocks as usize];
        let bytes = (n * RECORD).div_ceil(SECTOR) * SECTOR;
        if META_BLOCK + bytes > meta.block_count() * SECTOR {
            return Err(LxError::EINVAL);
        }
        let mut recs = vec![0u8; bytes];
        if bytes > 0 {
            meta.read_block(META_BLOCK / SECTOR, &mut recs)
                .map_err(|_| LxError::EIO)?;
        }
        for i in 0..n {
            let r = &recs[i * RECORD..];
            let (id, kind, vb, pb) = (rd32(r, 0), rd32(r, 4), rd64(r, 8), rd64(r, 16));
            let t = st.thins.entry(id).or_default();
            if kind == KIND_MAP {
                if pb >= st.blocks {
                    return Err(LxError::EINVAL);
                }
                t.map.insert(vb, pb);
                st.refs[pb as usize] += 1;
            }
        }
        st.dirty = false;
        Ok(st)
    }

    /// The metadata disk's size in metadata blocks, as far as Linux uses it.
    fn meta_blocks(&self) -> u64 {
        (self.meta.block_count() as u64).min(META_MAX_SECTORS) / (META_BLOCK / SECTOR) as u64
    }

    /// What the pool knows, to its metadata disk (`commit`).
    fn commit(&self) -> DeviceResult {
        let mut st = self.st.lock();
        self.commit_locked(&mut st)
    }

    fn commit_locked(&self, st: &mut State) -> DeviceResult {
        if !st.dirty {
            return Ok(());
        }
        let n = st.records();
        let bytes = (n * RECORD).div_ceil(SECTOR) * SECTOR;
        if META_BLOCK + bytes > self.meta.block_count() * SECTOR {
            // Out of metadata space: Linux turns the pool read-only.
            return Err(DeviceError::IoError);
        }
        let mut recs = vec![0u8; bytes];
        let mut i = 0;
        let mut put = |id: u32, kind: u32, vb: u64, pb: u64| {
            let r = &mut recs[i * RECORD..(i + 1) * RECORD];
            r[0..4].copy_from_slice(&id.to_le_bytes());
            r[4..8].copy_from_slice(&kind.to_le_bytes());
            r[8..16].copy_from_slice(&vb.to_le_bytes());
            r[16..24].copy_from_slice(&pb.to_le_bytes());
            i += 1;
        };
        for (id, t) in &st.thins {
            put(*id, KIND_DEVICE, 0, 0);
            for (vb, pb) in &t.map {
                put(*id, KIND_MAP, *vb, *pb);
            }
        }
        if bytes > 0 {
            self.meta.write_block(META_BLOCK / SECTOR, &recs)?;
        }
        let mut head = vec![0u8; META_BLOCK];
        head[0..8].copy_from_slice(&MAGIC.to_le_bytes());
        head[8..12].copy_from_slice(&VERSION.to_le_bytes());
        head[12..16].copy_from_slice(&(st.held as u32).to_le_bytes());
        head[16..24].copy_from_slice(&st.transaction_id.to_le_bytes());
        head[24..32].copy_from_slice(&self.spb.to_le_bytes());
        head[32..40].copy_from_slice(&st.blocks.to_le_bytes());
        head[40..48].copy_from_slice(&(n as u64).to_le_bytes());
        // The records first, then the block that says how many there are.
        self.meta.flush()?;
        self.meta.write_block(0, &head)?;
        self.meta.flush()?;
        st.dirty = false;
        Ok(())
    }

    fn data(&self) -> DeviceResult<Arc<dyn BlockScheme>> {
        self.data.read().clone().ok_or(DeviceError::IoError)
    }

    fn block_bytes(&self) -> usize {
        self.spb as usize * SECTOR
    }

    fn message(&self, args: &[&str]) -> LxResult<Option<String>> {
        let id = |s: &str| -> LxResult<u32> {
            match s.parse::<u64>() {
                Ok(v) if v <= MAX_DEV_ID => Ok(v as u32),
                _ => Err(LxError::EINVAL),
            }
        };
        let count = |n: usize| match args.len() == n {
            true => Ok(()),
            false => Err(LxError::EINVAL),
        };
        let mut st = self.st.lock();
        match args.first().map(|s| s.to_ascii_lowercase()).as_deref() {
            Some("create_thin") => {
                count(2)?;
                let id = id(args[1])?;
                if st.thins.contains_key(&id) {
                    return Err(LxError::EEXIST);
                }
                st.thins.insert(id, Thin::default());
            }
            Some("create_snap") => {
                count(3)?;
                let (id, origin) = (id(args[1])?, id(args[2])?);
                if st.thins.contains_key(&id) {
                    return Err(LxError::EEXIST);
                }
                let map = st.thins.get(&origin).ok_or(LxError::ENODATA)?.map.clone();
                for pb in map.values() {
                    st.refs[*pb as usize] += 1;
                }
                st.thins.insert(id, Thin { map, open: 0 });
            }
            Some("delete") => {
                count(2)?;
                let id = id(args[1])?;
                match st.thins.get(&id) {
                    None => return Err(LxError::ENODATA),
                    Some(t) if t.open > 0 => return Err(LxError::EBUSY),
                    Some(_) => {}
                }
                let t = st.thins.remove(&id).unwrap();
                for pb in t.map.values() {
                    st.unref(*pb);
                }
            }
            Some("set_transaction_id") => {
                count(3)?;
                let old = args[1].parse::<u64>().map_err(|_| LxError::EINVAL)?;
                let new = args[2].parse::<u64>().map_err(|_| LxError::EINVAL)?;
                if old != st.transaction_id {
                    return Err(LxError::EINVAL);
                }
                st.transaction_id = new;
            }
            Some("reserve_metadata_snap") => {
                count(1)?;
                if st.held {
                    return Err(LxError::EBUSY);
                }
                st.held = true;
            }
            Some("release_metadata_snap") => {
                count(1)?;
                if !st.held {
                    return Err(LxError::EINVAL);
                }
                st.held = false;
            }
            _ => return Err(LxError::EINVAL),
        }
        st.dirty = true;
        self.commit_locked(&mut st).map_err(|_| LxError::EIO)?;
        Ok(None)
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        let _ = self.commit();
    }
}

/// `thin-pool <metadata dev> <data dev> <data block size> <low water mark>
/// [<#features> <feature>*]`.
pub struct ThinPool {
    pool: Arc<Pool>,
    meta: Under,
    data: Under,
    low_water: u64,
    features: Features,
    len: u64,
}

impl ThinPool {
    pub fn new(args: &[&str], len: u64, open: &dyn Opener) -> LxResult<Self> {
        if args.len() < 4 {
            return Err(LxError::EINVAL);
        }
        let words = match args.get(4) {
            None => &[][..],
            Some(n) => {
                let n = n.parse::<usize>().map_err(|_| LxError::EINVAL)?;
                if args.len() != 5 + n {
                    return Err(LxError::EINVAL);
                }
                &args[5..]
            }
        };
        let features = Features::parse(words)?;
        let spb = args[2].parse::<u64>().map_err(|_| LxError::EINVAL)?;
        if !(BLOCK_MIN..=BLOCK_MAX).contains(&spb) || spb % BLOCK_MIN != 0 {
            return Err(LxError::EINVAL);
        }
        let low_water = args[3].parse::<u64>().map_err(|_| LxError::EINVAL)?;
        let meta = open.open(args[0])?;
        let data = open.open(args[1])?;
        if meta.rdev == data.rdev {
            return Err(LxError::EINVAL);
        }
        let pool = Pool::find_or_load(&meta, spb)?;
        Ok(Self {
            pool,
            meta,
            data,
            low_water,
            features,
            len,
        })
    }

    /// The pool, for a `thin` line naming this device.
    pub fn pool(&self) -> &Arc<Pool> {
        &self.pool
    }
}

impl Target for ThinPool {
    fn type_name(&self) -> &'static str {
        "thin-pool"
    }
    // I/O to the pool device itself goes to the data disk (`pool_map`).
    fn read(&self, sector: u64, buf: &mut [u8]) -> DeviceResult {
        self.data.block.read_block(sector as usize, buf)
    }
    fn write(&self, sector: u64, buf: &[u8]) -> DeviceResult {
        self.data.block.write_block(sector as usize, buf)
    }
    fn flush(&self) -> DeviceResult {
        self.data.block.flush()?;
        self.pool.commit()
    }
    fn status(&self, table: bool) -> String {
        if table {
            return format!(
                "{} {} {} {} {}",
                self.meta.name(),
                self.data.name(),
                self.pool.spb,
                self.low_water,
                self.features.emit()
            );
        }
        let st = self.pool.st.lock();
        let meta_total = self.pool.meta_blocks();
        let meta_used = (1 + (st.records() * RECORD).div_ceil(META_BLOCK) as u64).min(meta_total);
        let mode = if st.out_of_space {
            "out_of_data_space"
        } else if self.features.read_only {
            "ro"
        } else {
            "rw"
        };
        let discard = if self.features.ignore_discard {
            "ignore_discard"
        } else if self.features.no_discard_passdown {
            "no_discard_passdown"
        } else {
            "discard_passdown"
        };
        let space = match self.features.error_if_no_space {
            true => "error_if_no_space",
            false => "queue_if_no_space",
        };
        format!(
            "{} {}/{} {}/{} {} {} {} {} - {} ",
            st.transaction_id,
            meta_used,
            meta_total,
            st.blocks - st.free_blocks(),
            st.blocks,
            if st.held { "1" } else { "-" },
            mode,
            discard,
            space,
            1024.min(meta_total / 4),
        )
    }
    fn message(&self, args: &[&str]) -> LxResult<Option<String>> {
        self.pool.message(args)
    }
    fn devices(&self) -> Vec<usize> {
        vec![self.meta.rdev, self.data.rdev]
    }
    fn logical_block_size(&self) -> usize {
        self.data.block.logical_block_size()
    }
    /// `pool_preresume`: the pool takes this table's data disk, size and
    /// features, and is bound to the device the table goes live on.
    fn preresume(&self, this: usize) -> LxResult {
        let blocks = self.len / self.pool.spb;
        let mut st = self.pool.st.lock();
        if blocks < st.blocks {
            // "pool target (%llu blocks) too small: expected %llu".
            return Err(LxError::EINVAL);
        }
        if blocks > st.blocks {
            st.refs.resize(blocks as usize, 0);
            st.blocks = blocks;
            st.out_of_space = false;
            st.dirty = true;
        }
        *self.pool.data.write() = Some(self.data.block.clone());
        *self.pool.features.write() = self.features;
        self.pool.bound.store(this, Ordering::Release);
        Ok(())
    }
}

/// `thin <pool dev> <dev id> [<external origin dev>]`.
pub struct ThinDev {
    pool: Arc<Pool>,
    pool_dev: Under,
    id: u32,
    origin: Option<Under>,
}

impl ThinDev {
    pub fn new(args: &[&str], open: &dyn Opener) -> LxResult<Self> {
        if args.len() != 2 && args.len() != 3 {
            return Err(LxError::EINVAL);
        }
        let id = match args[1].parse::<u64>() {
            Ok(v) if v <= MAX_DEV_ID => v as u32,
            _ => return Err(LxError::EINVAL),
        };
        let pool_dev = open.open(args[0])?;
        // "Couldn't get pool mapped device" / "Couldn't find pool object".
        let pool = open.thin_pool(&pool_dev).ok_or(LxError::EINVAL)?;
        let origin = match args.get(2) {
            Some(o) => Some(open.open(o)?),
            None => None,
        };
        {
            let mut st = pool.st.lock();
            let t = st.thins.get_mut(&id).ok_or(LxError::ENODATA)?;
            t.open += 1;
        }
        Ok(Self {
            pool,
            pool_dev,
            id,
            origin,
        })
    }

    /// What a block nothing was written to reads: the external origin's,
    /// or zeros.
    fn unmapped(&self, sector: u64, buf: &mut [u8]) -> DeviceResult {
        buf.fill(0);
        if let Some(o) = &self.origin {
            let size = o.block.block_count() as u64;
            if sector < size {
                let n = ((size - sector) as usize * SECTOR).min(buf.len());
                o.block.read_block(sector as usize, &mut buf[..n])?;
            }
        }
        Ok(())
    }

    /// `f(sector, offset in buf, length)` for each piece of a request that
    /// lies in one block.
    fn pieces<F: FnMut(u64, usize, usize) -> DeviceResult>(
        &self,
        sector: u64,
        len: usize,
        mut f: F,
    ) -> DeviceResult {
        let bb = self.pool.block_bytes();
        let mut done = 0;
        while done < len {
            let s = sector + (done / SECTOR) as u64;
            let in_block = (s % self.pool.spb) as usize * SECTOR;
            let n = (bb - in_block).min(len - done);
            f(s, done, n)?;
            done += n;
        }
        Ok(())
    }
}

impl Drop for ThinDev {
    fn drop(&mut self) {
        if let Some(t) = self.pool.st.lock().thins.get_mut(&self.id) {
            t.open = t.open.saturating_sub(1);
        }
    }
}

impl Target for ThinDev {
    fn type_name(&self) -> &'static str {
        "thin"
    }
    fn read(&self, sector: u64, buf: &mut [u8]) -> DeviceResult {
        let data = self.pool.data()?;
        let spb = self.pool.spb;
        self.pieces(sector, buf.len(), |s, at, n| {
            let pb = {
                let st = self.pool.st.lock();
                st.thins
                    .get(&self.id)
                    .and_then(|t| t.map.get(&(s / spb)).copied())
            };
            let piece = &mut buf[at..at + n];
            match pb {
                Some(pb) => data.read_block((pb * spb + s % spb) as usize, piece),
                None => self.unmapped(s, piece),
            }
        })
    }
    fn write(&self, sector: u64, buf: &[u8]) -> DeviceResult {
        let data = self.pool.data()?;
        let spb = self.pool.spb;
        let bb = self.pool.block_bytes();
        let zero_new = !self.pool.features.read().skip_block_zeroing;
        if self.pool.features.read().read_only {
            return Err(DeviceError::IoError);
        }
        self.pieces(sector, buf.len(), |s, at, n| {
            let vb = s / spb;
            let in_block = (s % spb) as usize * SECTOR;
            let piece = &buf[at..at + n];
            let mut st = self.pool.st.lock();
            let old = st
                .thins
                .get(&self.id)
                .ok_or(DeviceError::IoError)?
                .map
                .get(&vb)
                .copied();
            match old {
                // Its own block: written in place, outside the lock.
                Some(pb) if st.refs[pb as usize] == 1 => {
                    drop(st);
                    data.write_block((pb * spb) as usize + in_block / SECTOR, piece)
                }
                // A block shared with a snapshot, or none yet: a new one,
                // with what the rest of it reads (the shared block, the
                // origin's, or zeros) written with the piece.
                _ => {
                    let new = st.alloc()?;
                    let whole = n == bb;
                    let mut block = vec![0u8; bb];
                    if !whole {
                        match old {
                            Some(pb) => data.read_block((pb * spb) as usize, &mut block),
                            None if zero_new || self.origin.is_some() => {
                                self.unmapped(vb * spb, &mut block)
                            }
                            None => Ok(()),
                        }
                        .inspect_err(|_| st.unref(new))?;
                    }
                    block[in_block..in_block + n].copy_from_slice(piece);
                    let r = match whole || zero_new || old.is_some() || self.origin.is_some() {
                        true => data.write_block((new * spb) as usize, &block),
                        false => data.write_block((new * spb) as usize + in_block / SECTOR, piece),
                    };
                    if r.is_err() {
                        st.unref(new);
                        return r;
                    }
                    if let Some(pb) = old {
                        st.unref(pb);
                    }
                    st.thins.get_mut(&self.id).unwrap().map.insert(vb, new);
                    st.dirty = true;
                    Ok(())
                }
            }
        })
    }
    fn flush(&self) -> DeviceResult {
        self.pool.data()?.flush()?;
        self.pool.commit()
    }
    fn status(&self, table: bool) -> String {
        if table {
            let mut s = format!("{} {}", self.pool_dev.name(), self.id);
            if let Some(o) = &self.origin {
                s.push(' ');
                s.push_str(&o.name());
            }
            return s;
        }
        let st = self.pool.st.lock();
        let Some(t) = st.thins.get(&self.id) else {
            return String::from("Fail");
        };
        let spb = self.pool.spb;
        match t.map.keys().next_back() {
            Some(h) => format!("{} {}", t.map.len() as u64 * spb, (h + 1) * spb - 1),
            None => String::from("0 -"),
        }
    }
    fn devices(&self) -> Vec<usize> {
        let mut d = vec![self.pool_dev.rdev];
        if let Some(o) = &self.origin {
            d.push(o.rdev);
        }
        d
    }
    fn logical_block_size(&self) -> usize {
        self.pool_dev.block.logical_block_size()
    }
}
