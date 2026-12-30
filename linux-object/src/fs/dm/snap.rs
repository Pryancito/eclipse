//! `snapshot-origin` and `snapshot`: the old-style snapshots LVM makes
//! with `lvcreate -s`, as Linux's `dm-snap.c` reads their table lines and
//! answers `dmsetup status`.
//!
//! A snapshot keeps an origin disk as it was when the snapshot went live.
//! Before the origin (through its `snapshot-origin` device) or the snapshot
//! changes a chunk for the first time, the chunk is copied to the
//! snapshot's COW disk and noted there as an exception; the snapshot reads
//! an excepted chunk from the COW disk and every other chunk from the
//! origin. A full COW disk makes the snapshot invalid: it answers EIO from
//! then on, and the origin goes on without it.
//!
//! The persistent store (`P`, `PO`) is Linux's on-disk format
//! (`dm-snap-persistent.c`): a header chunk, then areas of one metadata
//! chunk of `{old, new}` pairs followed by the data chunks it describes.
//! The transient store (`N`) keeps the exceptions in memory only.
//!
//! Differences from Linux: no merging (`snapshot-merge`), and the copies
//! are made in the writer's own call, one snapshot after the other.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::convert::TryInto;

use lazy_static::lazy_static;
use spin::Mutex;
use zcore_drivers::{DeviceError, DeviceResult};

use super::target::{Opener, Target, Under, SECTOR};
use crate::error::{LxError, LxResult};

/// `SNAP_MAGIC`, "SnAp".
const SNAP_MAGIC: u32 = 0x7041_6e53;
/// `SNAPSHOT_DISK_VERSION`.
const DISK_VERSION: u32 = 1;
/// `NUM_SNAPSHOT_HDR_CHUNKS`.
const HDR_CHUNKS: u64 = 1;
/// One `struct disk_exception`: two little-endian u64.
const EXCEPTION: usize = 16;

/// Where the exceptions are kept.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Store {
    /// `N`: in memory.
    Transient,
    /// `P`, or `PO` (`userspace_supports_overflow`).
    Persistent { overflow: bool },
}

struct State {
    /// Origin chunk to COW chunk.
    map: BTreeMap<u64, u64>,
    /// The next COW chunk to hand out.
    next_free: u64,
    /// Persistent: the metadata area being filled, and what is in it.
    current_area: u64,
    area: Vec<(u64, u64)>,
    valid: bool,
    /// `PO`: full, but not invalid.
    overflowed: bool,
}

/// One snapshot: what its table and the origin's writes share.
pub struct Snap {
    origin: Under,
    cow: Under,
    /// Sectors in a chunk.
    chunk: u64,
    store: Store,
    st: Mutex<State>,
}

lazy_static! {
    /// The live snapshots, by the device number of their origin.
    static ref SNAPSHOTS: Mutex<Vec<(usize, Weak<Snap>)>> = Mutex::new(Vec::new());
    /// Copy-on-write and the I/O that must not race it: one at a time.
    static ref COW: Mutex<()> = Mutex::new(());
}

/// The live snapshots of the origin disk `rdev`.
fn snapshots_of(rdev: usize) -> Vec<Arc<Snap>> {
    let mut list = SNAPSHOTS.lock();
    list.retain(|(_, w)| w.strong_count() > 0);
    list.iter()
        .filter(|(r, _)| *r == rdev)
        .filter_map(|(_, w)| w.upgrade())
        .collect()
}

fn rd32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn rd64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

impl Snap {
    fn chunk_bytes(&self) -> usize {
        self.chunk as usize * SECTOR
    }
    /// `exceptions_per_area`.
    fn per_area(&self) -> u64 {
        (self.chunk_bytes() / EXCEPTION) as u64
    }
    /// `area_location`.
    fn area_location(&self, area: u64) -> u64 {
        HDR_CHUNKS + (self.per_area() + 1) * area
    }
    fn cow_chunks(&self) -> u64 {
        self.cow.block.block_count() as u64 / self.chunk
    }
    fn read_chunk(&self, disk: &Under, chunk: u64, buf: &mut [u8]) -> DeviceResult {
        disk.block.read_block((chunk * self.chunk) as usize, buf)
    }
    fn write_chunk(&self, disk: &Under, chunk: u64, buf: &[u8]) -> DeviceResult {
        disk.block.write_block((chunk * self.chunk) as usize, buf)
    }

    fn write_header(&self, valid: bool) -> DeviceResult {
        let mut h = vec![0u8; self.chunk_bytes()];
        h[0..4].copy_from_slice(&SNAP_MAGIC.to_le_bytes());
        h[4..8].copy_from_slice(&(valid as u32).to_le_bytes());
        h[8..12].copy_from_slice(&DISK_VERSION.to_le_bytes());
        h[12..16].copy_from_slice(&(self.chunk as u32).to_le_bytes());
        self.write_chunk(&self.cow, 0, &h)
    }

    fn write_area(&self, st: &State) -> DeviceResult {
        let mut a = vec![0u8; self.chunk_bytes()];
        for (i, (old, new)) in st.area.iter().enumerate() {
            a[i * EXCEPTION..i * EXCEPTION + 8].copy_from_slice(&old.to_le_bytes());
            a[i * EXCEPTION + 8..(i + 1) * EXCEPTION].copy_from_slice(&new.to_le_bytes());
        }
        self.write_chunk(&self.cow, self.area_location(st.current_area), &a)
    }

    /// `persistent_read_metadata`: a COW disk that starts with zeros is a
    /// new snapshot, one with the magic is read back.
    fn load(&self) -> LxResult<State> {
        let mut st = State {
            map: BTreeMap::new(),
            next_free: 0,
            current_area: 0,
            area: Vec::new(),
            valid: true,
            overflowed: false,
        };
        if self.store == Store::Transient {
            return Ok(st);
        }
        st.next_free = HDR_CHUNKS + 1;
        if self.cow_chunks() < HDR_CHUNKS + 1 {
            return Err(LxError::EINVAL);
        }
        let mut h = vec![0u8; self.chunk_bytes()];
        self.read_chunk(&self.cow, 0, &mut h)
            .map_err(|_| LxError::EIO)?;
        match rd32(&h, 0) {
            0 => {
                // New: the header, and an empty first area.
                self.write_area(&st).map_err(|_| LxError::EIO)?;
                self.write_header(true).map_err(|_| LxError::EIO)?;
                return Ok(st);
            }
            SNAP_MAGIC => {}
            // "Invalid or corrupt snapshot".
            _ => return Err(LxError::ENXIO),
        }
        if rd32(&h, 8) != DISK_VERSION || rd32(&h, 12) as u64 != self.chunk {
            return Err(LxError::EINVAL);
        }
        st.valid = rd32(&h, 4) != 0;
        if !st.valid {
            return Ok(st);
        }
        let mut a = vec![0u8; self.chunk_bytes()];
        let mut area = 0;
        'areas: loop {
            if self.area_location(area) >= self.cow_chunks() {
                break;
            }
            self.read_chunk(&self.cow, self.area_location(area), &mut a)
                .map_err(|_| LxError::EIO)?;
            st.current_area = area;
            st.area.clear();
            for i in 0..self.per_area() as usize {
                let (old, new) = (rd64(&a, i * EXCEPTION), rd64(&a, i * EXCEPTION + 8));
                if new == 0 {
                    break 'areas;
                }
                st.map.insert(old, new);
                st.area.push((old, new));
                st.next_free = st.next_free.max(new + 1);
            }
            area += 1;
        }
        self.skip_metadata(&mut st);
        Ok(st)
    }

    /// `skip_metadata`: the next free chunk is never a metadata chunk.
    fn skip_metadata(&self, st: &mut State) {
        if self.store != Store::Transient && st.next_free % (self.per_area() + 1) == HDR_CHUNKS {
            st.next_free += 1;
        }
    }

    /// A COW chunk for origin chunk `old`, with `data` (a whole chunk) in
    /// it, noted as an exception. A full COW disk invalidates the snapshot.
    fn except(&self, st: &mut State, old: u64, data: &[u8]) -> DeviceResult<u64> {
        if !st.valid || st.overflowed {
            return Err(DeviceError::IoError);
        }
        let new = st.next_free;
        if new >= self.cow_chunks() {
            match self.store {
                Store::Persistent { overflow: true } => st.overflowed = true,
                Store::Persistent { overflow: false } => {
                    st.valid = false;
                    let _ = self.write_header(false);
                }
                Store::Transient => st.valid = false,
            }
            return Err(DeviceError::IoError);
        }
        self.write_chunk(&self.cow, new, data)?;
        st.next_free += 1;
        if let Store::Persistent { .. } = self.store {
            st.area.push((old, new));
            self.write_area(st)?;
            if st.area.len() as u64 == self.per_area() {
                // The area is full: the next one starts out zeroed.
                st.current_area += 1;
                st.area.clear();
                if self.area_location(st.current_area) < self.cow_chunks() {
                    self.write_area(st)?;
                }
            }
            self.skip_metadata(st);
        }
        st.map.insert(old, new);
        Ok(new)
    }

    /// Before the origin's chunks in `sector..sector+len` change: those not
    /// yet copied go to the COW disk.
    fn before_origin_write(&self, sector: u64, len: usize) -> DeviceResult {
        let mut st = self.st.lock();
        if !st.valid || st.overflowed {
            return Ok(());
        }
        let chunks = self.origin.block.block_count() as u64 / self.chunk;
        let last = (sector + (len / SECTOR) as u64).div_ceil(self.chunk);
        let mut buf = vec![0u8; self.chunk_bytes()];
        for c in sector / self.chunk..last.min(chunks) {
            if st.map.contains_key(&c) {
                continue;
            }
            self.read_chunk(&self.origin, c, &mut buf)?;
            if let Err(e) = self.except(&mut st, c, &buf) {
                // Full: the snapshot is gone, the origin write goes on.
                if !st.valid || st.overflowed {
                    return Ok(());
                }
                return Err(e);
            }
        }
        Ok(())
    }
}

fn parse_store(s: &str) -> LxResult<Store> {
    match s.to_ascii_uppercase().as_str() {
        "P" => Ok(Store::Persistent { overflow: false }),
        "PO" => Ok(Store::Persistent { overflow: true }),
        "N" => Ok(Store::Transient),
        _ => Err(LxError::EINVAL),
    }
}

/// `snapshot <origin> <COW device> <P|PO|N> <chunk size> [<#features>
/// <feature>*]`.
pub struct Snapshot {
    snap: Arc<Snap>,
}

impl Snapshot {
    pub fn new(args: &[&str], open: &dyn Opener) -> LxResult<Self> {
        if args.len() < 4 {
            return Err(LxError::EINVAL);
        }
        if let Some(n) = args.get(4) {
            let n = n.parse::<usize>().map_err(|_| LxError::EINVAL)?;
            if args.len() != 5 + n {
                return Err(LxError::EINVAL);
            }
            for f in &args[5..] {
                match f.to_ascii_lowercase().as_str() {
                    "discard_zeroes_cow" | "discard_passdown_origin" => {}
                    _ => return Err(LxError::EINVAL),
                }
            }
        }
        let store = parse_store(args[2])?;
        let chunk = args[3].parse::<u64>().map_err(|_| LxError::EINVAL)?;
        if chunk == 0 || !chunk.is_power_of_two() {
            return Err(LxError::EINVAL);
        }
        let origin = open.open(args[0])?;
        let cow = open.open(args[1])?;
        if origin.rdev == cow.rdev {
            return Err(LxError::EINVAL);
        }
        let snap = Snap {
            origin,
            cow,
            chunk,
            store,
            st: Mutex::new(State {
                map: BTreeMap::new(),
                next_free: 0,
                current_area: 0,
                area: Vec::new(),
                valid: true,
                overflowed: false,
            }),
        };
        let st = snap.load()?;
        *snap.st.lock() = st;
        Ok(Self {
            snap: Arc::new(snap),
        })
    }

    /// `f(chunk, offset in the chunk, offset in buf, length)` for each
    /// piece of a request that lies in one chunk.
    fn pieces<F>(&self, sector: u64, len: usize, mut f: F) -> DeviceResult
    where
        F: FnMut(u64, usize, usize, usize) -> DeviceResult,
    {
        let cb = self.snap.chunk_bytes();
        let mut done = 0;
        while done < len {
            let s = sector + (done / SECTOR) as u64;
            let off = (s % self.snap.chunk) as usize * SECTOR;
            let n = (cb - off).min(len - done);
            f(s / self.snap.chunk, off, done, n)?;
            done += n;
        }
        Ok(())
    }
}

impl Target for Snapshot {
    fn type_name(&self) -> &'static str {
        "snapshot"
    }
    fn read(&self, sector: u64, buf: &mut [u8]) -> DeviceResult {
        let s = &self.snap;
        let _cow = COW.lock();
        let st = s.st.lock();
        if !st.valid {
            return Err(DeviceError::IoError);
        }
        self.pieces(sector, buf.len(), |c, off, at, n| {
            let piece = &mut buf[at..at + n];
            match st.map.get(&c) {
                Some(new) => s
                    .cow
                    .block
                    .read_block((new * s.chunk) as usize + off / SECTOR, piece),
                None => s
                    .origin
                    .block
                    .read_block((c * s.chunk) as usize + off / SECTOR, piece),
            }
        })
    }
    fn write(&self, sector: u64, buf: &[u8]) -> DeviceResult {
        let s = &self.snap;
        let _cow = COW.lock();
        let mut st = s.st.lock();
        if !st.valid {
            return Err(DeviceError::IoError);
        }
        let cb = s.chunk_bytes();
        self.pieces(sector, buf.len(), |c, off, at, n| {
            let piece = &buf[at..at + n];
            let new = match st.map.get(&c) {
                Some(new) => *new,
                None => {
                    let mut whole = vec![0u8; cb];
                    if n < cb {
                        s.read_chunk(&s.origin, c, &mut whole)?;
                    }
                    whole[off..off + n].copy_from_slice(piece);
                    return s.except(&mut st, c, &whole).map(|_| ());
                }
            };
            s.cow
                .block
                .write_block((new * s.chunk) as usize + off / SECTOR, piece)
        })
    }
    fn flush(&self) -> DeviceResult {
        self.snap.cow.block.flush()
    }
    fn status(&self, table: bool) -> String {
        let s = &self.snap;
        if table {
            let kind = match s.store {
                Store::Transient => "N",
                Store::Persistent { overflow: false } => "P",
                Store::Persistent { overflow: true } => "PO",
            };
            return format!("{} {} {} {}", s.origin.name(), s.cow.name(), kind, s.chunk);
        }
        let st = s.st.lock();
        if !st.valid {
            return String::from("Invalid");
        }
        if st.overflowed {
            return String::from("Overflow");
        }
        let total = s.cow.block.block_count() as u64;
        match s.store {
            Store::Transient => format!("{}/{} 0", st.next_free * s.chunk, total),
            Store::Persistent { .. } => format!(
                "{}/{} {}",
                st.next_free * s.chunk,
                total,
                (st.current_area + 1 + HDR_CHUNKS) * s.chunk
            ),
        }
    }
    fn devices(&self) -> Vec<usize> {
        vec![self.snap.origin.rdev, self.snap.cow.rdev]
    }
    fn logical_block_size(&self) -> usize {
        self.snap.origin.block.logical_block_size()
    }
    /// From here on the origin's writes are copied for this snapshot.
    fn preresume(&self, _this: usize) -> LxResult {
        let mut list = SNAPSHOTS.lock();
        let me = Arc::downgrade(&self.snap);
        if !list.iter().any(|(_, w)| w.ptr_eq(&me)) {
            list.push((self.snap.origin.rdev, me));
        }
        Ok(())
    }
}

/// `snapshot-origin <origin>`: the origin disk, its writes copied first to
/// each of its live snapshots.
pub struct Origin {
    under: Under,
}

impl Origin {
    pub fn new(args: &[&str], len: u64, open: &dyn Opener) -> LxResult<Self> {
        if args.len() != 1 {
            return Err(LxError::EINVAL);
        }
        let under = open.open(args[0])?;
        super::target::check_area(&under, 0, len)?;
        Ok(Self { under })
    }
}

impl Target for Origin {
    fn areas(&self, len: u64) -> Vec<(&Under, u64, u64)> {
        vec![(&self.under, 0, len)]
    }
    fn type_name(&self) -> &'static str {
        "snapshot-origin"
    }
    fn read(&self, sector: u64, buf: &mut [u8]) -> DeviceResult {
        self.under.block.read_block(sector as usize, buf)
    }
    fn write(&self, sector: u64, buf: &[u8]) -> DeviceResult {
        let snaps = snapshots_of(self.under.rdev);
        if snaps.is_empty() {
            return self.under.block.write_block(sector as usize, buf);
        }
        let _cow = COW.lock();
        for s in &snaps {
            s.before_origin_write(sector, buf.len())?;
        }
        self.under.block.write_block(sector as usize, buf)
    }
    fn flush(&self) -> DeviceResult {
        self.under.block.flush()
    }
    fn status(&self, table: bool) -> String {
        match table {
            true => self.under.name(),
            false => String::new(),
        }
    }
    fn devices(&self) -> Vec<usize> {
        vec![self.under.rdev]
    }
    fn logical_block_size(&self) -> usize {
        self.under.block.logical_block_size()
    }
}
