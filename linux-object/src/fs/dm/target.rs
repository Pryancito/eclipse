//! The device-mapper targets: what one stretch of a mapped device does with
//! the sectors asked of it. `linear`, `error`, `zero`, `flakey` and
//! `log-writes`, the ones xfstests builds its tables from, each as its
//! Linux namesake (`drivers/md/dm-*.c`) reads its table line and answers
//! `dmsetup table` and `dmsetup status`.
//!
//! A target sees sectors counted from its own start; the table has already
//! cut a request at the targets' boundaries.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use spin::Mutex;
use zcore_drivers::scheme::BlockScheme;
use zcore_drivers::{DeviceError, DeviceResult};

use crate::error::{LxError, LxResult};

pub(super) const SECTOR: usize = 512;

/// A disk under a target: the device its table line named, held open.
pub struct Under {
    /// Its device number, what `dmsetup deps` lists.
    pub rdev: usize,
    /// The disk; for a loop or a mapped device, a holder of it.
    pub block: Arc<dyn BlockScheme>,
}

impl Under {
    /// `MAJ:MIN`, as Linux names a device in a table it prints back.
    pub(super) fn name(&self) -> String {
        format!(
            "{}:{}",
            super::rdev_major(self.rdev),
            super::rdev_minor(self.rdev)
        )
    }
    pub(super) fn sectors(&self) -> u64 {
        self.block.block_count() as u64
    }
}

/// What a table line needs from the caller: the disks it names.
pub trait Opener {
    /// The disk a table line names, by path or by `MAJ:MIN`.
    fn open(&self, spec: &str) -> LxResult<Under>;
    /// The pool whose table is live on the mapped device `under`, for a
    /// `thin` line.
    fn thin_pool(&self, under: &Under) -> Option<Arc<super::thin::Pool>> {
        super::thin::pool_bound_to(under.rdev)
    }
}

/// One target.
pub trait Target: Send + Sync {
    fn type_name(&self) -> &'static str;
    fn read(&self, sector: u64, buf: &mut [u8]) -> DeviceResult;
    fn write(&self, sector: u64, buf: &[u8]) -> DeviceResult;
    fn flush(&self) -> DeviceResult {
        Ok(())
    }
    /// The table line's parameters (`STATUSTYPE_TABLE`) or the status
    /// (`STATUSTYPE_INFO`).
    fn status(&self, table: bool) -> String;
    /// `dmsetup message`: `Ok(Some(text))` is an answer for the caller.
    fn message(&self, _args: &[&str]) -> LxResult<Option<String>> {
        Err(LxError::EINVAL)
    }
    /// The disks it sits on.
    fn devices(&self) -> Vec<usize> {
        Vec::new()
    }
    /// Its logical block size: that of the disk under it.
    fn logical_block_size(&self) -> usize {
        SECTOR
    }
    /// Before its table goes live on the mapped device `this` (an rdev):
    /// an error keeps the table from going live (`preresume`).
    fn preresume(&self, _this: usize) -> LxResult {
        Ok(())
    }
    /// The stretches of disks it maps onto, for a target `len` sectors
    /// long: each must be on its disk when the table goes live.
    fn areas(&self, _len: u64) -> Vec<(&Under, u64, u64)> {
        Vec::new()
    }
}

/// `dm_calculate_queue_limits` at resume: every stretch a table maps onto
/// lies on its disk. A mapped disk under it may have had no live table
/// when this one was loaded (LVM loads `-real` and its origin, then
/// resumes them), so this is where its size counts.
pub(super) fn check_table_areas(slots: &[super::Slot]) -> LxResult {
    for s in slots {
        for (under, start, len) in s.target.areas(s.len) {
            match start.checked_add(len) {
                Some(end) if end <= under.sectors() => {}
                _ => return Err(LxError::EINVAL),
            }
        }
    }
    Ok(())
}

/// The types `dmsetup targets` lists, with their versions (those of Linux
/// 6.12, which is what a test compares against if it compares at all).
pub const TYPES: &[(&str, [u32; 3])] = &[
    ("snapshot-origin", [1, 9, 0]),
    ("snapshot", [1, 16, 0]),
    ("thin", [1, 23, 0]),
    ("thin-pool", [1, 23, 0]),
    ("log-writes", [1, 1, 0]),
    ("flakey", [1, 5, 0]),
    ("zero", [1, 2, 0]),
    ("error", [1, 7, 0]),
    ("linear", [1, 5, 0]),
    ("striped", [1, 6, 0]),
];

/// The target `type_name` makes of `args`, `len` sectors long.
pub fn make(
    type_name: &str,
    args: &[&str],
    len: u64,
    open: &dyn Opener,
) -> LxResult<Box<dyn Target>> {
    Ok(match type_name {
        "linear" => Box::new(Linear::new(args, len, open)?),
        "striped" => Box::new(Striped::new(args, len, open)?),
        "error" => Box::new(ErrorTarget),
        "zero" => {
            if !args.is_empty() {
                return Err(LxError::EINVAL);
            }
            Box::new(Zero)
        }
        "flakey" => Box::new(Flakey::new(args, len, open)?),
        "log-writes" => Box::new(LogWrites::new(args, open)?),
        "thin-pool" => Box::new(super::thin::ThinPool::new(args, len, open)?),
        "thin" => Box::new(super::thin::ThinDev::new(args, open)?),
        "snapshot" => Box::new(super::snap::Snapshot::new(args, open)?),
        "snapshot-origin" => Box::new(super::snap::Origin::new(args, len, open)?),
        _ => return Err(LxError::EINVAL),
    })
}

fn parse_u64(s: &str) -> LxResult<u64> {
    s.parse::<u64>().map_err(|_| LxError::EINVAL)
}
fn parse_u32(s: &str) -> LxResult<u32> {
    s.parse::<u32>().map_err(|_| LxError::EINVAL)
}

/// `device_area_is_invalid`: the stretch `start..start+len` must be on the
/// disk. A mapped disk is checked only at resume ([`check_table_areas`]):
/// its own table may not be live yet.
pub(super) fn check_area(under: &Under, start: u64, len: u64) -> LxResult {
    if super::rdev_major(under.rdev) == super::DM_MAJOR {
        return start.checked_add(len).map(|_| ()).ok_or(LxError::EINVAL);
    }
    match start.checked_add(len) {
        Some(end) if end <= under.sectors() => Ok(()),
        _ => Err(LxError::EINVAL),
    }
}

/// `linear <dev> <offset>`: the target's sectors are the disk's, from
/// `offset` on.
pub struct Linear {
    under: Under,
    start: u64,
}

impl Linear {
    fn new(args: &[&str], len: u64, open: &dyn Opener) -> LxResult<Self> {
        if args.len() != 2 {
            return Err(LxError::EINVAL);
        }
        let start = parse_u64(args[1])?;
        let under = open.open(args[0])?;
        check_area(&under, start, len)?;
        Ok(Self { under, start })
    }
}

impl Target for Linear {
    fn areas(&self, len: u64) -> Vec<(&Under, u64, u64)> {
        vec![(&self.under, self.start, len)]
    }
    fn type_name(&self) -> &'static str {
        "linear"
    }
    fn read(&self, sector: u64, buf: &mut [u8]) -> DeviceResult {
        self.under
            .block
            .read_block((self.start + sector) as usize, buf)
    }
    fn write(&self, sector: u64, buf: &[u8]) -> DeviceResult {
        self.under
            .block
            .write_block((self.start + sector) as usize, buf)
    }
    fn flush(&self) -> DeviceResult {
        self.under.block.flush()
    }
    fn status(&self, table: bool) -> String {
        match table {
            true => format!("{} {}", self.under.name(), self.start),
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

/// `striped <#stripes> <chunk size> [<dev> <offset>]+`: chunks taken in
/// turn from each disk, as `dm-stripe.c` lays them. LVM asks for it to be
/// there before it makes any volume.
pub struct Striped {
    stripes: Vec<(Under, u64)>,
    chunk: u64,
}

impl Striped {
    fn new(args: &[&str], len: u64, open: &dyn Opener) -> LxResult<Self> {
        if args.len() < 2 {
            return Err(LxError::EINVAL);
        }
        let n = parse_u32(args[0])? as usize;
        let chunk = parse_u64(args[1])?;
        if n == 0 || chunk == 0 || args.len() != 2 + 2 * n {
            return Err(LxError::EINVAL);
        }
        // "Target length not divisible by number of stripes / chunk size".
        let width = len / n as u64;
        if !len.is_multiple_of(n as u64) || !width.is_multiple_of(chunk) {
            return Err(LxError::EINVAL);
        }
        let mut stripes = Vec::with_capacity(n);
        for pair in args[2..].chunks(2) {
            let under = open.open(pair[0])?;
            let start = parse_u64(pair[1])?;
            check_area(&under, start, width)?;
            stripes.push((under, start));
        }
        Ok(Self { stripes, chunk })
    }

    /// `f(stripe, sector on it, offset in buf, length)` for each piece of
    /// a request that lies in one chunk.
    fn pieces<F>(&self, sector: u64, len: usize, mut f: F) -> DeviceResult
    where
        F: FnMut(&(Under, u64), u64, usize, usize) -> DeviceResult,
    {
        let n = self.stripes.len() as u64;
        let mut done = 0;
        while done < len {
            let s = sector + (done / SECTOR) as u64;
            let (c, off) = (s / self.chunk, s % self.chunk);
            let k = ((self.chunk - off) as usize * SECTOR).min(len - done);
            let stripe = &self.stripes[(c % n) as usize];
            f(stripe, stripe.1 + (c / n) * self.chunk + off, done, k)?;
            done += k;
        }
        Ok(())
    }
}

impl Target for Striped {
    fn areas(&self, len: u64) -> Vec<(&Under, u64, u64)> {
        let width = len / self.stripes.len() as u64;
        self.stripes.iter().map(|(u, at)| (u, *at, width)).collect()
    }
    fn type_name(&self) -> &'static str {
        "striped"
    }
    fn read(&self, sector: u64, buf: &mut [u8]) -> DeviceResult {
        self.pieces(sector, buf.len(), |(u, _), at, i, k| {
            u.block.read_block(at as usize, &mut buf[i..i + k])
        })
    }
    fn write(&self, sector: u64, buf: &[u8]) -> DeviceResult {
        self.pieces(sector, buf.len(), |(u, _), at, i, k| {
            u.block.write_block(at as usize, &buf[i..i + k])
        })
    }
    fn flush(&self) -> DeviceResult {
        for (u, _) in &self.stripes {
            u.block.flush()?;
        }
        Ok(())
    }
    fn status(&self, table: bool) -> String {
        let mut s = String::new();
        if table {
            s.push_str(&format!("{} {}", self.stripes.len(), self.chunk));
            for (u, start) in &self.stripes {
                s.push_str(&format!(" {} {}", u.name(), start));
            }
        } else {
            s.push_str(&format!("{} ", self.stripes.len()));
            for (u, _) in &self.stripes {
                s.push_str(&format!("{} ", u.name()));
            }
            s.push_str("1 ");
            s.extend(self.stripes.iter().map(|_| 'A'));
        }
        s
    }
    fn devices(&self) -> Vec<usize> {
        self.stripes.iter().map(|(u, _)| u.rdev).collect()
    }
    fn logical_block_size(&self) -> usize {
        self.stripes
            .iter()
            .map(|(u, _)| u.block.logical_block_size())
            .max()
            .unwrap_or(SECTOR)
    }
}

/// `error`: every read and write fails. Its arguments, if any, are not
/// looked at (xfstests gives it the disk it replaces).
pub struct ErrorTarget;

impl Target for ErrorTarget {
    fn type_name(&self) -> &'static str {
        "error"
    }
    fn read(&self, _sector: u64, _buf: &mut [u8]) -> DeviceResult {
        Err(DeviceError::IoError)
    }
    fn write(&self, _sector: u64, _buf: &[u8]) -> DeviceResult {
        Err(DeviceError::IoError)
    }
    fn status(&self, _table: bool) -> String {
        String::new()
    }
}

/// `zero`: reads zeros, takes writes and keeps nothing.
pub struct Zero;

impl Target for Zero {
    fn type_name(&self) -> &'static str {
        "zero"
    }
    fn read(&self, _sector: u64, buf: &mut [u8]) -> DeviceResult {
        buf.fill(0);
        Ok(())
    }
    fn write(&self, _sector: u64, _buf: &[u8]) -> DeviceResult {
        Ok(())
    }
    fn status(&self, _table: bool) -> String {
        String::new()
    }
}

/// A random number for `flakey`'s random corruption: not for anything that
/// needs it to be hard to guess.
fn random_u64() -> u64 {
    static STATE: AtomicU64 = AtomicU64::new(0);
    let mut x = STATE.load(Ordering::Relaxed);
    if x == 0 {
        x = kernel_hal::timer::timer_now().as_nanos() as u64 | 1;
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    STATE.store(x, Ordering::Relaxed);
    x
}

/// `PROBABILITY_BASE` of `random_*_corrupt`: a probability in billionths.
const PROBABILITY_BASE: u32 = 1_000_000_000;

/// `flakey <dev> <offset> <up> <down> [<n> <features>...]`: the disk, which
/// for `up` seconds works and for the next `down` seconds fails, over and
/// over from the moment the table was made. What failing is depends on the
/// features: every read and write fails with none; `drop_writes` acks a
/// write and keeps nothing (a power cut the filesystem does not see),
/// `error_writes` fails the writes only, `error_reads` the reads, and
/// `corrupt_bio_byte` / `random_*_corrupt` change what goes by.
pub struct Flakey {
    under: Under,
    start: u64,
    up: u32,
    down: u32,
    made: core::time::Duration,
    error_reads: bool,
    drop_writes: bool,
    error_writes: bool,
    /// `corrupt_bio_byte <n> <r|w> <value> <flags>`: byte `n` (from 1) of
    /// each request in that direction is `value`.
    corrupt: Option<(u32, bool, u8, u32)>,
    random_read_corrupt: u32,
    random_write_corrupt: u32,
}

impl Flakey {
    fn new(args: &[&str], len: u64, open: &dyn Opener) -> LxResult<Self> {
        if args.len() < 4 {
            return Err(LxError::EINVAL);
        }
        let start = parse_u64(args[1])?;
        let up = parse_u32(args[2])?;
        let down = parse_u32(args[3])?;
        match up.checked_add(down) {
            None | Some(0) => return Err(LxError::EINVAL),
            _ => {}
        }
        let mut f = Self {
            under: open.open(args[0])?,
            start,
            up,
            down,
            made: kernel_hal::timer::timer_now(),
            error_reads: false,
            drop_writes: false,
            error_writes: false,
            corrupt: None,
            random_read_corrupt: 0,
            random_write_corrupt: 0,
        };
        f.parse_features(&args[4..])?;
        check_area(&f.under, start, len)?;
        Ok(f)
    }

    fn parse_features(&mut self, rest: &[&str]) -> LxResult {
        // No features: down, every read and write fails (as Linux has it
        // since 6.13; 6.12 let them through, against its documentation).
        if rest.is_empty() {
            self.error_reads = true;
            self.error_writes = true;
            return Ok(());
        }
        let n = parse_u32(rest[0])? as usize;
        if n > 11 || rest.len() != n + 1 {
            return Err(LxError::EINVAL);
        }
        let mut it = rest[1..].iter();
        while let Some(&name) = it.next() {
            let mut next = || it.next().copied().ok_or(LxError::EINVAL);
            match name.to_ascii_lowercase().as_str() {
                "error_reads" => {
                    if core::mem::replace(&mut self.error_reads, true) {
                        return Err(LxError::EINVAL);
                    }
                }
                "drop_writes" => {
                    if core::mem::replace(&mut self.drop_writes, true) || self.error_writes {
                        return Err(LxError::EINVAL);
                    }
                }
                "error_writes" => {
                    if core::mem::replace(&mut self.error_writes, true) || self.drop_writes {
                        return Err(LxError::EINVAL);
                    }
                }
                "corrupt_bio_byte" => {
                    let byte = parse_u32(next()?)?;
                    if byte == 0 {
                        return Err(LxError::EINVAL);
                    }
                    let write = match next()?.to_ascii_lowercase().as_str() {
                        "w" => true,
                        "r" => false,
                        _ => return Err(LxError::EINVAL),
                    };
                    let value = parse_u32(next()?)?;
                    if value > 255 {
                        return Err(LxError::EINVAL);
                    }
                    let flags = parse_u32(next()?)?;
                    self.corrupt = Some((byte, write, value as u8, flags));
                }
                "random_read_corrupt" | "random_write_corrupt" => {
                    let p = parse_u32(next()?)?;
                    if p > PROBABILITY_BASE {
                        return Err(LxError::EINVAL);
                    }
                    if name.eq_ignore_ascii_case("random_read_corrupt") {
                        self.random_read_corrupt = p;
                    } else {
                        self.random_write_corrupt = p;
                    }
                }
                _ => return Err(LxError::EINVAL),
            }
        }
        let corrupt_writes = self.corrupt.is_some_and(|c| c.1) || self.random_write_corrupt > 0;
        let corrupt_reads = self.corrupt.is_some_and(|c| !c.1) || self.random_read_corrupt > 0;
        if (self.drop_writes || self.error_writes) && corrupt_writes {
            return Err(LxError::EINVAL);
        }
        if self.error_reads && corrupt_reads {
            return Err(LxError::EINVAL);
        }
        // No feature at all: down means every read and write fails.
        if self.corrupt.is_none()
            && !self.error_reads
            && !self.drop_writes
            && !self.error_writes
            && self.random_read_corrupt == 0
            && self.random_write_corrupt == 0
        {
            self.error_reads = true;
            self.error_writes = true;
        }
        Ok(())
    }

    /// Whether the disk is in its down interval now.
    fn down_now(&self) -> bool {
        let elapsed = (kernel_hal::timer::timer_now().saturating_sub(self.made)).as_secs();
        let period = self.up as u64 + self.down as u64;
        elapsed % period >= self.up as u64
    }

    /// `corrupt_bio_data`: byte `n` of the request, if it is that long.
    fn corrupt_fixed(&self, buf: &mut [u8]) {
        if let Some((byte, _, value, _)) = self.corrupt {
            if let Some(b) = buf.get_mut(byte as usize - 1) {
                *b = value;
            }
        }
    }

    /// `corrupt_bio_random`: one byte anywhere in the request, changed.
    fn corrupt_random(buf: &mut [u8]) {
        if !buf.is_empty() {
            let at = (random_u64() % buf.len() as u64) as usize;
            buf[at] = buf[at].wrapping_add(1 + (random_u64() % 255) as u8);
        }
    }

    fn chance(p: u32) -> bool {
        p > 0 && ((random_u64() % PROBABILITY_BASE as u64) as u32) < p
    }
}

impl Target for Flakey {
    fn areas(&self, len: u64) -> Vec<(&Under, u64, u64)> {
        vec![(&self.under, self.start, len)]
    }
    fn type_name(&self) -> &'static str {
        "flakey"
    }
    fn read(&self, sector: u64, buf: &mut [u8]) -> DeviceResult {
        let down = self.down_now();
        if down && self.error_reads {
            return Err(DeviceError::IoError);
        }
        self.under
            .block
            .read_block((self.start + sector) as usize, buf)?;
        if down {
            if self.corrupt.is_some_and(|c| !c.1) {
                self.corrupt_fixed(buf);
            }
            if Self::chance(self.random_read_corrupt) {
                Self::corrupt_random(buf);
            }
        }
        Ok(())
    }
    fn write(&self, sector: u64, buf: &[u8]) -> DeviceResult {
        let at = (self.start + sector) as usize;
        if !self.down_now() {
            return self.under.block.write_block(at, buf);
        }
        if self.drop_writes {
            return Ok(());
        }
        if self.error_writes {
            return Err(DeviceError::IoError);
        }
        let fixed = self.corrupt.is_some_and(|c| c.1);
        let random = Self::chance(self.random_write_corrupt);
        if fixed || random {
            let mut copy = buf.to_vec();
            if fixed {
                self.corrupt_fixed(&mut copy);
            }
            if random {
                Self::corrupt_random(&mut copy);
            }
            return self.under.block.write_block(at, &copy);
        }
        self.under.block.write_block(at, buf)
    }
    fn flush(&self) -> DeviceResult {
        // A flush is a write with no data: dropped or failed like one.
        if self.down_now() {
            if self.drop_writes {
                return Ok(());
            }
            if self.error_writes {
                return Err(DeviceError::IoError);
            }
        }
        self.under.block.flush()
    }
    fn status(&self, table: bool) -> String {
        if !table {
            return String::new();
        }
        let mut s = format!(
            "{} {} {} {}",
            self.under.name(),
            self.start,
            self.up,
            self.down
        );
        let n = self.error_reads as u32
            + self.drop_writes as u32
            + self.error_writes as u32
            + self.corrupt.is_some() as u32 * 5
            + (self.random_read_corrupt > 0) as u32 * 2
            + (self.random_write_corrupt > 0) as u32 * 2;
        s += &format!(" {n}");
        if self.error_reads {
            s += " error_reads";
        }
        if self.drop_writes {
            s += " drop_writes";
        } else if self.error_writes {
            s += " error_writes";
        }
        if let Some((byte, w, value, flags)) = self.corrupt {
            s += &format!(
                " corrupt_bio_byte {byte} {} {value} {flags}",
                if w { 'w' } else { 'r' }
            );
        }
        if self.random_read_corrupt > 0 {
            s += &format!(" random_read_corrupt {}", self.random_read_corrupt);
        }
        if self.random_write_corrupt > 0 {
            s += &format!(" random_write_corrupt {}", self.random_write_corrupt);
        }
        s
    }
    fn devices(&self) -> Vec<usize> {
        vec![self.under.rdev]
    }
    fn logical_block_size(&self) -> usize {
        self.under.block.logical_block_size()
    }
}

/// `LOG_FLUSH_FLAG` and the rest of a `log_write_entry`'s flags.
pub const LOG_FLUSH_FLAG: u64 = 1 << 0;
pub const LOG_FUA_FLAG: u64 = 1 << 1;
pub const LOG_MARK_FLAG: u64 = 1 << 3;
/// `WRITE_LOG_MAGIC` and `WRITE_LOG_VERSION` of the log's superblock.
pub const WRITE_LOG_MAGIC: u64 = 0x006a_7366_7773_6872;
pub const WRITE_LOG_VERSION: u64 = 1;
/// `sizeof(struct log_write_entry)`.
const ENTRY_SIZE: usize = 32;
/// How much written data waits for the next flush before it goes to the log
/// anyway: the kernel heap is not the place for a whole filesystem's worth.
/// Past it the log holds writes the filesystem has not flushed yet, which
/// is still a state a power cut could leave.
const UNFLUSHED_CAP: usize = 64 << 20;

/// A write waiting for the flush that will put it in the log.
struct Pending {
    sector: u64,
    data: Vec<u8>,
}

struct LogState {
    /// Where the next entry goes, in 512-byte sectors of the log device.
    next_sector: u64,
    entries: u64,
    enabled: bool,
    unflushed: Vec<Pending>,
    unflushed_bytes: usize,
}

/// `log-writes <dev> <logdev>`: the disk, and on a second disk a log of
/// every write and flush made to it, in order of their flushes, with marks
/// put in by `dmsetup message <dev> 0 mark <name>`. xfstests' `replay-log`
/// plays it back to any point to see the disk as a power cut there would
/// have left it (`Documentation/admin-guide/device-mapper/log-writes.rst`).
///
/// A write goes to the disk at once and waits in memory for the next flush,
/// as in Linux: what the log shows at a mark or a flush is only what the
/// filesystem made sure of. The log is written synchronously, under one
/// lock, which keeps its entries in the order Linux's thread writes them.
pub struct LogWrites {
    dev: Under,
    log: Under,
    /// `sectorsize`: the disk's logical block size, the log's unit.
    sector_size: usize,
    state: Mutex<LogState>,
}

impl LogWrites {
    fn new(args: &[&str], open: &dyn Opener) -> LxResult<Self> {
        if args.len() < 2 {
            return Err(LxError::EINVAL);
        }
        let dev = open.open(args[0])?;
        let log = open.open(args[1])?;
        let sector_size = dev.block.logical_block_size().max(SECTOR);
        let lw = Self {
            dev,
            log,
            sector_size,
            state: Mutex::new(LogState {
                next_sector: (sector_size / SECTOR) as u64,
                entries: 0,
                enabled: true,
                unflushed: Vec::new(),
                unflushed_bytes: 0,
            }),
        };
        Ok(lw)
    }

    fn dev_sectors_per_unit(&self) -> u64 {
        (self.sector_size / SECTOR) as u64
    }

    /// One entry and its data at the log's next free place.
    fn log_entry(
        &self,
        st: &mut LogState,
        sector: u64,
        flags: u64,
        data: &[u8],
        mark: Option<&[u8]>,
    ) -> DeviceResult {
        if !st.enabled {
            return Ok(());
        }
        let unit = self.dev_sectors_per_unit();
        let nr_units = (data.len() / self.sector_size) as u64;
        let at = st.next_sector;
        let next = at + nr_units * unit + unit;
        if next >= self.log.sectors() {
            // "Ran out of space on the logdev": logging stops, the disk
            // goes on.
            st.enabled = false;
            return Ok(());
        }
        let mut head = vec![0u8; self.sector_size];
        head[0..8].copy_from_slice(&(sector / unit).to_le_bytes());
        head[8..16].copy_from_slice(&nr_units.to_le_bytes());
        head[16..24].copy_from_slice(&flags.to_le_bytes());
        // `data_len` is a mark's text only: a write's data follows in
        // `nr_sectors` units and is not counted there.
        let data_len = mark.map_or(0, |m| m.len()) as u64;
        head[24..32].copy_from_slice(&data_len.to_le_bytes());
        if let Some(m) = mark {
            head[ENTRY_SIZE..ENTRY_SIZE + m.len()].copy_from_slice(m);
        }
        self.log.block.write_block(at as usize, &head)?;
        if !data.is_empty() {
            self.log.block.write_block((at + unit) as usize, data)?;
        }
        st.next_sector = next;
        st.entries += 1;
        if flags & (LOG_FUA_FLAG | LOG_MARK_FLAG) != 0 {
            self.log_super(st)?;
        }
        Ok(())
    }

    fn log_super(&self, st: &LogState) -> DeviceResult {
        let mut sb = vec![0u8; self.sector_size];
        sb[0..8].copy_from_slice(&WRITE_LOG_MAGIC.to_le_bytes());
        sb[8..16].copy_from_slice(&WRITE_LOG_VERSION.to_le_bytes());
        sb[16..24].copy_from_slice(&st.entries.to_le_bytes());
        sb[24..28].copy_from_slice(&(self.sector_size as u32).to_le_bytes());
        self.log.block.write_block(0, &sb)
    }

    /// The writes since the last flush, into the log.
    fn drain(&self, st: &mut LogState) -> DeviceResult {
        let pending = core::mem::take(&mut st.unflushed);
        st.unflushed_bytes = 0;
        for p in pending {
            self.log_entry(st, p.sector, 0, &p.data, None)?;
        }
        Ok(())
    }

    fn mark(&self, name: &str) -> DeviceResult {
        let max = self.sector_size - ENTRY_SIZE - 1;
        let bytes = &name.as_bytes()[..name.len().min(max)];
        let mut st = self.state.lock();
        self.log_entry(&mut st, 0, LOG_MARK_FLAG, &[], Some(bytes))
    }
}

impl Target for LogWrites {
    fn type_name(&self) -> &'static str {
        "log-writes"
    }
    fn read(&self, sector: u64, buf: &mut [u8]) -> DeviceResult {
        self.dev.block.read_block(sector as usize, buf)
    }
    fn write(&self, sector: u64, buf: &[u8]) -> DeviceResult {
        self.dev.block.write_block(sector as usize, buf)?;
        let mut st = self.state.lock();
        if !st.enabled {
            return Ok(());
        }
        // A write that is not whole units of the log is logged in the
        // units it touches, read back from the disk.
        let unit = self.dev_sectors_per_unit();
        let (first, data) =
            if sector.is_multiple_of(unit) && buf.len().is_multiple_of(self.sector_size) {
                (sector, buf.to_vec())
            } else {
                let first = sector / unit * unit;
                let end = (sector + (buf.len() / SECTOR) as u64).div_ceil(unit) * unit;
                let mut whole = vec![0u8; ((end - first) as usize) * SECTOR];
                self.dev.block.read_block(first as usize, &mut whole)?;
                (first, whole)
            };
        st.unflushed_bytes += data.len();
        st.unflushed.push(Pending {
            sector: first,
            data,
        });
        if st.unflushed_bytes > UNFLUSHED_CAP {
            self.drain(&mut st)?;
        }
        Ok(())
    }
    fn flush(&self) -> DeviceResult {
        self.dev.block.flush()?;
        let mut st = self.state.lock();
        // The writes the flush covers, then the flush itself. Eclipse's
        // block layer has no FUA write: a filesystem makes what it wrote
        // durable with a flush, so the flush is where a FUA write is in a
        // Linux log, and is marked as one (`replay-log --next-fua` looks
        // for them, generic/482).
        self.drain(&mut st)?;
        self.log_entry(&mut st, 0, LOG_FLUSH_FLAG | LOG_FUA_FLAG, &[], None)?;
        // The log's own disk, so the entries are there after a power cut
        // too.
        self.log.block.flush()
    }
    fn status(&self, table: bool) -> String {
        if table {
            return format!("{} {}", self.dev.name(), self.log.name());
        }
        let st = self.state.lock();
        let mut s = format!("{} {}", st.entries, st.next_sector - 1);
        if !st.enabled {
            s += " logging_disabled";
        }
        s
    }
    fn message(&self, args: &[&str]) -> LxResult<Option<String>> {
        if args.len() != 2 || !args[0].eq_ignore_ascii_case("mark") {
            return Err(LxError::EINVAL);
        }
        self.mark(args[1]).map_err(|_| LxError::EIO)?;
        Ok(None)
    }
    fn devices(&self) -> Vec<usize> {
        vec![self.dev.rdev, self.log.rdev]
    }
    fn logical_block_size(&self) -> usize {
        self.sector_size
    }
}

impl Drop for LogWrites {
    /// `log_writes_dtr`: what is still waiting, then the end mark.
    fn drop(&mut self) {
        let mut st = self.state.lock();
        let _ = self.drain(&mut st);
        drop(st);
        let _ = self.mark("dm-log-writes-end");
        let _ = self.log.block.flush();
    }
}
