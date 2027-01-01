//! Buffer cache between EclipseFS and its disk: writes wait in memory until
//! the filesystem syncs, and what it reads is kept for the next read.
//!
//! **Writes.** Every `write(2)` on EclipseFS used to reach the disk before
//! it returned: the library writes a file's data to freshly allocated
//! blocks at once, and the block cache below
//! ([`super::block_mount::CachedDevice`]) writes through. One small file was
//! one synchronous device command, taken with the filesystem's lock held.
//! This layer keeps what EclipseFS writes in memory, block by block, and
//! writes it out at the next [`sync`](eclipsefs::BlockDevice::sync), sorted
//! and joined into runs, or earlier once [`DIRTY_LIMIT`] bytes are waiting.
//! EclipseFS calls `sync` wherever an order on disk matters: before a
//! commit's superblock points at new tree nodes, around its journal, and at
//! the end of every `fsync`. Everything written before a `sync` is on the
//! disk when it returns, so a crash finds what it found before: the last
//! commit, plus the files `fsync` logged. A write that the disk refuses
//! fails at that `sync` (the commit or the `fsync`), as on Linux.
//!
//! **Reads.** The block cache below holds 8 MiB a mount, so a file larger
//! than that was read from the disk again on every pass. The blocks
//! EclipseFS reads (and the ones it wrote, once they are on the disk) stay
//! here, up to half the machine's memory a mount ([`clean_limit`]), as encrypted files' blocks
//! are on the disk: the cache never holds plaintext. EclipseFS is the only
//! writer of its disk, so nothing else can make a kept block stale.
//!
//! The kept blocks are a segmented LRU, as Linux's inactive and active
//! lists: a block read once waits in *probation*, and only a second read
//! moves it to *protected* (at most three quarters of them). Eviction
//! takes probation's oldest first, so one long read of a big file passes
//! through probation without pushing out what is read again and again.
//! Under memory pressure the kernel's reclaim takes kept blocks back
//! ([`SHRINKER`]): giving one back is dropping it, it is always on the disk.

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::cmp::{max, min};
use core::sync::atomic::{AtomicUsize, Ordering};

use eclipsefs::{BlockDevice, Result};
use lock::Mutex;

use super::yielding::YieldingMutex;

/// Bytes per block: EclipseFS's block size.
const BLOCK: usize = 4096;

/// Most bytes of writes kept waiting before they are written out without a
/// `sync`: 16 MiB, 4096 blocks.
pub(crate) const DIRTY_LIMIT: usize = 16 * 1024 * 1024;

/// Fewest bytes of read blocks a mount may keep: 128 MiB, 32768 blocks.
/// What it keeps on a machine whose memory size the kernel does not know.
pub(crate) const CLEAN_LIMIT: usize = 128 * 1024 * 1024;

/// Most bytes of read blocks a mount keeps: half the machine's memory, at
/// least [`CLEAN_LIMIT`]. Linux's page cache keeps a file's pages as long
/// as memory is not needed elsewhere; with 128 MiB, a file larger than that
/// was read from the disk again on every pass (1.2 GB/s from a RAM disk,
/// where ext4 rereads at 6). The blocks are frames of the page allocator,
/// not the kernel heap (a fixed arena): new ones are taken only while free
/// RAM is above the reclaim worker's low watermark (below it the cache
/// recycles its oldest block instead, see [`State::room`]), and they are
/// given back by [`SHRINKER`], which both an allocation that finds memory
/// short and the reclaim worker's passes ask.
fn clean_limit() -> usize {
    let (_, total) = kernel_hal::mem::memory_usage();
    max(CLEAN_LIMIT, total / 2)
}
/// Shortest run of buffered blocks that a write-back writes ahead of the
/// commit: 64 KiB.
const EARLY_RUN: u64 = 16;

/// Longest run written out in one device command.
const RUN_MAX: usize = 1024 * 1024;

/// One block of memory: a frame of the page allocator, its own until
/// dropped.
struct Block(kernel_hal::mem::PhysFrame);

const _: () = assert!(BLOCK == kernel_hal::PAGE_SIZE);

impl core::ops::Deref for Block {
    type Target = [u8; BLOCK];
    fn deref(&self) -> &[u8; BLOCK] {
        // SAFETY: the frame is BLOCK bytes, mapped at `as_ptr`, and owned by
        // this value alone, so nothing writes it while it is borrowed.
        unsafe { &*(self.0.as_ptr() as *const [u8; BLOCK]) }
    }
}

impl core::ops::DerefMut for Block {
    fn deref_mut(&mut self) -> &mut [u8; BLOCK] {
        // SAFETY: as in `deref`; `&mut self` makes the borrow unique.
        unsafe { &mut *(self.0.as_mut_ptr() as *mut [u8; BLOCK]) }
    }
}

/// A frame for a block, or `None` when free memory is under the reclaim
/// worker's low watermark: the caller then reads or writes through without
/// it. Every caller fills the whole block before reading any of it.
///
/// Not only at the kernel's own reserve, where `new_user` stops: a cache
/// that kept growing down to it took every frame the worker freed for the
/// processes, and left them to the OOM killer while it held gigabytes.
fn try_block() -> Option<Block> {
    if kernel_hal::shrinker::memory_low() {
        return None;
    }
    kernel_hal::mem::PhysFrame::new_user().map(Block)
}

/// A block as it is on the disk, kept for reads.
struct Kept {
    data: Block,
    /// Its key in its segment's LRU index.
    tick: u64,
    protected: bool,
    /// EclipseFS checked these bytes against their checksums
    /// ([`BlockDevice::mark_verified`]): reads of it need no check again.
    verified: bool,
}

/// What a [`BufferCache`] holds, behind its lock.
#[derive(Default)]
struct State {
    /// Written blocks not on the disk yet, by block number. Each holds the
    /// whole block as it will be on the disk.
    dirty: BTreeMap<u64, Block>,
    /// Blocks a write-back ([`BufferCache::write_back`]) is writing to the
    /// disk with this lock let go: newer than the disk, older than `dirty`.
    flushing: Option<Arc<BTreeMap<u64, Block>>>,
    /// Blocks as they are on the disk, by block number. Never one that is
    /// also in `dirty` or `flushing`.
    kept: BTreeMap<u64, Kept>,
    /// LRU indexes of the two segments: tick -> block. The first entry is
    /// the oldest.
    probation: BTreeMap<u64, u64>,
    protected: BTreeMap<u64, u64>,
    clock: u64,
    /// Bumped by every write, and when a write-back lands: a read that let
    /// go of the lock for the disk reads again if the disk may have changed
    /// under it.
    gen: u64,
    /// Most blocks kept for reads ([`clean_limit`]).
    limit: usize,
}

/// Bytes kept for reads by every mount, for the shrinker's count.
static KEPT_BYTES: AtomicUsize = AtomicUsize::new(0);

impl State {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// Copy kept block `b`'s bytes `lo..hi` out, as a hit: a second hit in
    /// probation moves it to protected.
    fn hit(&mut self, b: u64, lo: usize, out: &mut [u8]) {
        let t = self.tick();
        let Some(k) = self.kept.get_mut(&b) else {
            return;
        };
        out.copy_from_slice(&k.data[lo..lo + out.len()]);
        let (old, was) = (core::mem::replace(&mut k.tick, t), k.protected);
        k.protected = true;
        if was {
            self.protected.remove(&old);
        } else {
            self.probation.remove(&old);
        }
        self.protected.insert(t, b);
        if self.protected.len() > self.limit / 4 * 3 {
            // The oldest protected block goes back to probation, newest.
            if let Some((_, d)) = self.protected.pop_first() {
                let t = self.tick();
                if let Some(k) = self.kept.get_mut(&d) {
                    k.tick = t;
                    k.protected = false;
                }
                self.probation.insert(t, d);
            }
        }
    }

    /// Forget kept block `b` and give its buffer back.
    fn drop_kept(&mut self, b: u64) -> Option<Block> {
        let k = self.kept.remove(&b)?;
        if k.protected {
            self.protected.remove(&k.tick);
        } else {
            self.probation.remove(&k.tick);
        }
        KEPT_BYTES.fetch_sub(BLOCK, Ordering::Relaxed);
        Some(k.data)
    }

    /// The oldest kept block, probation first, out of the cache.
    fn evict(&mut self) -> Option<Block> {
        let (_, b) = self
            .probation
            .first_key_value()
            .or_else(|| self.protected.first_key_value())
            .map(|(&t, &b)| (t, b))?;
        self.drop_kept(b)
    }

    /// A buffer for a block to keep: the oldest kept one when the cache is
    /// full, a new one otherwise, `None` when memory has none.
    fn room(&mut self) -> Option<Block> {
        self.room_with(kernel_hal::shrinker::memory_low())
    }

    /// [`room`](Self::room), told whether free memory is `low`: then the
    /// cache does not grow, it recycles its oldest block in probation, so a
    /// long read under pressure still keeps its newest blocks at no cost in
    /// frames, and never pushes out a block that was read twice.
    fn room_with(&mut self, low: bool) -> Option<Block> {
        if self.kept.len() >= self.limit {
            if let Some(old) = self.evict() {
                return Some(old);
            }
        }
        if low {
            let (_, &b) = self.probation.first_key_value()?;
            return self.drop_kept(b);
        }
        try_block()
    }

    /// Keep `data`, which is block `b` as the disk has it, in probation.
    fn keep(&mut self, b: u64, data: Block) {
        self.drop_kept(b);
        let tick = self.tick();
        self.probation.insert(tick, b);
        self.kept.insert(
            b,
            Kept {
                data,
                tick,
                protected: false,
                verified: false,
            },
        );
        KEPT_BYTES.fetch_add(BLOCK, Ordering::Relaxed);
    }

    /// Forget the kept copies of blocks `first..=last`: they are being
    /// written.
    fn written(&mut self, first: u64, last: u64) {
        self.gen += 1;
        let gone: Vec<u64> = self.kept.range(first..=last).map(|(&b, _)| b).collect();
        for b in gone {
            self.drop_kept(b);
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        KEPT_BYTES.fetch_sub(self.kept.len() * BLOCK, Ordering::Relaxed);
    }
}

/// Every mount's cache, for the shrinker.
static CACHES: Mutex<Vec<Weak<YieldingMutex<State>>>> = Mutex::new(Vec::new());

/// Gives kept blocks back to the kernel when memory is short. A direct
/// shrinker: it takes no lock it would have to wait for (a busy cache is
/// passed over) and frees by dropping buffers, writing nothing. The reclaim
/// worker asks it as well (`shrinker::reclaim_all`), ahead of any kill.
pub(crate) static SHRINKER: kernel_hal::shrinker::Shrinker = kernel_hal::shrinker::Shrinker {
    name: "eclipsefs",
    count: || KEPT_BYTES.load(Ordering::Relaxed),
    scan: shrink,
};

fn shrink(want: usize) -> usize {
    let mut freed = 0;
    let Some(caches) = CACHES.try_lock() else {
        return 0;
    };
    for cache in caches.iter().filter_map(Weak::upgrade) {
        freed += shrink_one(&cache, want - freed);
        if freed >= want {
            break;
        }
    }
    freed
}

/// Up to `want` bytes of one cache's kept blocks back, oldest first;
/// nothing if the cache is busy.
fn shrink_one(cache: &YieldingMutex<State>, want: usize) -> usize {
    let Some(mut st) = cache.try_lock() else {
        return 0;
    };
    let mut freed = 0;
    while freed < want {
        let Some(block) = st.evict() else {
            break;
        };
        drop(block);
        freed += BLOCK;
    }
    freed
}

/// A device whose writes wait in memory until the next `sync`, and whose
/// reads are kept for the next read.
pub(crate) struct BufferCache {
    inner: Arc<dyn BlockDevice>,
    state: Arc<YieldingMutex<State>>,
    /// Held by whoever writes to the disk: one at a time, so that a newer
    /// copy of a block never lands before an older one still in flight.
    /// Taken before `state`, never the other way round.
    disk_writes: YieldingMutex<()>,
    /// Blocks from this one on are not whole on the device: passed through.
    whole_blocks: u64,
}

/// What [`BufferCache::try_write`] needs to go on.
enum Write {
    Done,
    /// It has to write to the disk: again, holding `disk_writes`.
    NeedsDisk,
}

/// Write `blocks` (in order) to `dev`, joined into runs of up to
/// [`RUN_MAX`] bytes. Answers the blocks written, and the error that
/// stopped it.
fn write_runs<'a>(
    dev: &dyn BlockDevice,
    blocks: impl Iterator<Item = (&'a u64, &'a Block)>,
) -> (Vec<u64>, Result<()>) {
    let mut run: Vec<u8> = Vec::new();
    let mut start = 0u64;
    let mut written: Vec<u64> = Vec::new();
    let mut blocks = blocks.peekable();
    while let Some((&b, data)) = blocks.next() {
        if run.is_empty() {
            start = b;
        }
        if run.try_reserve(BLOCK).is_err() {
            // No memory for the run: this block on its own.
            if !run.is_empty() {
                if let Err(e) = dev.write_at(start * BLOCK as u64, &run) {
                    return (written, Err(e));
                }
                written.extend(start..b);
                run.clear();
            }
            if let Err(e) = dev.write_at(b * BLOCK as u64, &data[..]) {
                return (written, Err(e));
            }
            written.push(b);
            continue;
        }
        run.extend_from_slice(&data[..]);
        let next = blocks.peek().map(|(&n, _)| n);
        if next != Some(b + 1) || run.len() >= RUN_MAX {
            if let Err(e) = dev.write_at(start * BLOCK as u64, &run) {
                return (written, Err(e));
            }
            written.extend(start..=b);
            run.clear();
        }
    }
    (written, Ok(()))
}

impl BufferCache {
    pub(crate) fn new(inner: Arc<dyn BlockDevice>) -> Self {
        Self::with_limit(inner, clean_limit())
    }

    /// With room for `limit` bytes of read blocks.
    pub(crate) fn with_limit(inner: Arc<dyn BlockDevice>, limit: usize) -> Self {
        let whole_blocks = inner.size() / BLOCK as u64;
        let mut state = State::default();
        state.limit = limit / BLOCK;
        let state = Arc::new(YieldingMutex::new(state));
        let mut caches = CACHES.lock();
        caches.retain(|c| c.strong_count() > 0);
        caches.push(Arc::downgrade(&state));
        drop(caches);
        Self {
            inner,
            state,
            disk_writes: YieldingMutex::new(()),
            whole_blocks,
        }
    }

    /// Bytes waiting to be written.
    #[cfg(test)]
    pub(crate) fn dirty_bytes(&self) -> usize {
        self.state.lock().dirty.len() * BLOCK
    }

    /// Bytes kept for reads.
    #[cfg(test)]
    pub(crate) fn kept_bytes(&self) -> usize {
        self.state.lock().kept.len() * BLOCK
    }

    /// Write the buffered blocks that lie in long runs ([`Self::long_runs`]) out
    /// if more than `above` bytes are buffered, **without** the cache's lock
    /// held across the disk: reads and
    /// new writes go on meanwhile. For the filesystem's callers once they
    /// have let go of the filesystem's lock, so that a writer pays for its
    /// own writes and nobody waits for the disk behind it. Nothing happens
    /// if another write-back is under way. A block the disk refuses is
    /// buffered again (unless written anew meanwhile), for the next `sync`
    /// to try; the error is answered, but nothing depends on it.
    pub(crate) fn write_back(&self, above: usize) -> Result<()> {
        let Some(_disk) = self.disk_writes.try_lock() else {
            return Ok(());
        };
        let batch = {
            let mut st = self.state.lock();
            if st.dirty.is_empty() || st.dirty.len() * BLOCK <= above {
                return Ok(());
            }
            debug_assert!(st.flushing.is_none());
            let batch = Arc::new(Self::long_runs(&mut st.dirty));
            if batch.is_empty() {
                return Ok(());
            }
            st.flushing = Some(batch.clone());
            batch
        };
        let (written, result) = write_runs(&*self.inner, batch.iter());
        drop(batch);
        let mut st = self.state.lock();
        let Some(batch) = st.flushing.take() else {
            return result;
        };
        // Readers only look at it with `state` held, and never keep it.
        let batch = Arc::try_unwrap(batch).unwrap_or_else(|a| {
            a.iter()
                .filter_map(|(&b, d)| {
                    let mut c = try_block()?;
                    c.copy_from_slice(&d[..]);
                    Some((b, c))
                })
                .collect()
        });
        st.gen += 1;
        let landed: alloc::collections::BTreeSet<u64> = written.into_iter().collect();
        for (b, data) in batch {
            if st.dirty.contains_key(&b) {
                continue; // written anew meanwhile: that copy goes later
            }
            if landed.contains(&b) {
                Self::keep_written(&mut st, b, data);
            } else {
                st.dirty.insert(b, data);
            }
        }
        result
    }

    /// The buffered blocks in runs of at least [`EARLY_RUN`] blocks, taken
    /// out of `dirty`. Only these are worth writing ahead of the commit: a
    /// commit writes a file's data together with the tree nodes allocated
    /// between its blocks, in one command, where writing the data alone
    /// first leaves both in pieces (2000 small files: 76 commands with
    /// everything at the commit, 610 with the data written ahead).
    fn long_runs(dirty: &mut BTreeMap<u64, Block>) -> BTreeMap<u64, Block> {
        let mut take: Vec<(u64, u64)> = Vec::new();
        let mut run: Option<(u64, u64)> = None;
        for &b in dirty.keys() {
            run = match run {
                Some((s, e)) if e + 1 == b => Some((s, b)),
                Some((s, e)) => {
                    if e + 1 - s >= EARLY_RUN {
                        take.push((s, e));
                    }
                    Some((b, b))
                }
                None => Some((b, b)),
            };
        }
        if let Some((s, e)) = run {
            if e + 1 - s >= EARLY_RUN {
                take.push((s, e));
            }
        }
        let mut out = BTreeMap::new();
        for (s, e) in take {
            for b in s..=e {
                if let Some(d) = dirty.remove(&b) {
                    out.insert(b, d);
                }
            }
        }
        out
    }

    /// Keep block `b`, now on the disk, as the newest in probation, unless
    /// that means giving up a block read twice.
    fn keep_written(st: &mut State, b: u64, data: Block) {
        if st.kept.len() < st.limit || !st.probation.is_empty() {
            if st.kept.len() >= st.limit {
                st.evict();
            }
            st.keep(b, data);
        }
    }

    /// Write every buffered block out, with `disk_writes` and the cache's
    /// lock held, and keep them for reads. A run the disk refuses stays
    /// buffered with all after it, so reads still see it and the next
    /// `sync` tries again.
    fn flush(&self, st: &mut State) -> Result<()> {
        debug_assert!(st.flushing.is_none(), "disk_writes is held");
        let (written, result) = write_runs(&*self.inner, st.dirty.iter());
        for b in written {
            if let Some(data) = st.dirty.remove(&b) {
                Self::keep_written(st, b, data);
            }
        }
        result
    }

    /// Write `buf` at `offset` straight to the disk, after whatever is
    /// buffered (which may overlap it). `disk_writes` is held.
    fn write_through(&self, st: &mut State, offset: u64, buf: &[u8]) -> Result<()> {
        self.flush(st)?;
        let end = offset + buf.len() as u64;
        st.written(offset / BLOCK as u64, (end - 1) / BLOCK as u64);
        self.inner.write_at(offset, buf)
    }

    /// Block `b` as it will be on the disk, if it is in memory.
    fn in_memory(st: &State, b: u64) -> Option<&[u8; BLOCK]> {
        if let Some(d) = st.dirty.get(&b) {
            return Some(d);
        }
        if let Some(d) = st.flushing.as_ref().and_then(|f| f.get(&b)) {
            return Some(d);
        }
        st.kept.get(&b).map(|k| &*k.data)
    }

    /// Whether every block of `first..=last` is in memory.
    fn all_in_memory(st: &State, first: u64, last: u64) -> bool {
        (first..=last).all(|b| Self::in_memory(st, b).is_some())
    }

    /// Copy `[offset, offset + buf.len())` out of memory, every block of it
    /// being there.
    fn copy_out(st: &mut State, offset: u64, buf: &mut [u8]) {
        let end = offset + buf.len() as u64;
        let mut pos = offset;
        while pos < end {
            let b = pos / BLOCK as u64;
            let base = b * BLOCK as u64;
            let hi = min(end, base + BLOCK as u64);
            let out = &mut buf[(pos - offset) as usize..(hi - offset) as usize];
            let (lo, up) = ((pos - base) as usize, (hi - base) as usize);
            if st.kept.contains_key(&b) && !st.dirty.contains_key(&b) {
                st.hit(b, lo, out);
            } else if let Some(d) = Self::in_memory(st, b) {
                out.copy_from_slice(&d[lo..up]);
            }
            pos = hi;
        }
    }

    /// Lay what memory holds newer than the disk of the blocks of `buf`,
    /// just read from the disk at `offset`, over it: the newest copy of each.
    ///
    /// Only the written blocks (`dirty`, `flushing`). A kept block is the
    /// block as the disk has it, and the disk under it cannot have changed
    /// since the read: a write or a landed write-back bumps `gen`, and then
    /// the read is done again holding the lock. Laying kept blocks over too
    /// copied every byte of a read once more for nothing: the blocks
    /// `keep_read` had just copied out of this very buffer.
    fn overlay(st: &State, offset: u64, buf: &mut [u8]) {
        let end = offset + buf.len() as u64;
        let (first, last) = (offset / BLOCK as u64, (end - 1) / BLOCK as u64);
        if st.dirty.range(first..=last).next().is_none()
            && st
                .flushing
                .as_ref()
                .is_none_or(|f| f.range(first..=last).next().is_none())
        {
            return;
        }
        for b in first..=last {
            let Some(data) = st
                .dirty
                .get(&b)
                .or_else(|| st.flushing.as_ref().and_then(|f| f.get(&b)))
            else {
                continue;
            };
            let base = b * BLOCK as u64;
            let lo = max(offset, base);
            let hi = min(end, base + BLOCK as u64);
            buf[(lo - offset) as usize..(hi - offset) as usize]
                .copy_from_slice(&data[(lo - base) as usize..(hi - base) as usize]);
        }
    }

    /// Keep the whole blocks of `buf`, read from the disk at `offset`, that
    /// memory does not hold yet.
    fn keep_read(st: &mut State, offset: u64, buf: &[u8]) {
        let end = offset + buf.len() as u64;
        let first = offset.div_ceil(BLOCK as u64);
        let stop = end / BLOCK as u64;
        for b in first..stop {
            if Self::in_memory(st, b).is_some() {
                continue;
            }
            let Some(mut data) = st.room() else {
                return;
            };
            let at = (b * BLOCK as u64 - offset) as usize;
            data.copy_from_slice(&buf[at..at + BLOCK]);
            st.keep(b, data);
        }
    }

    /// The write, if it can be done without writing to the disk or `disk`
    /// (holding `disk_writes`) is set.
    fn try_write(&self, st: &mut State, offset: u64, buf: &[u8], disk: bool) -> Result<Write> {
        let end = offset + buf.len() as u64;
        let (first, last) = (offset / BLOCK as u64, (end - 1) / BLOCK as u64);
        let direct = buf.len() >= RUN_MAX
            && offset.is_multiple_of(BLOCK as u64)
            && buf.len().is_multiple_of(BLOCK);
        let new = (first..=last).filter(|b| !st.dirty.contains_key(b)).count();
        let full = (st.dirty.len() + new) * BLOCK > DIRTY_LIMIT;
        if (last >= self.whole_blocks || direct || full) && !disk {
            return Ok(Write::NeedsDisk);
        }
        if last >= self.whole_blocks {
            self.write_through(st, offset, buf)?;
            return Ok(Write::Done);
        }
        if direct {
            // A run this long is already one large command: copying it
            // into blocks first only costs time. What is buffered inside it
            // is replaced whole, so it is dropped rather than written.
            let inside: Vec<u64> = st.dirty.range(first..=last).map(|(&b, _)| b).collect();
            for b in inside {
                st.dirty.remove(&b);
            }
            st.written(first, last);
            self.inner.write_at(offset, buf)?;
            // Kept for the reads that follow, as Linux's page cache keeps
            // what a program wrote: a file written and then read back (a
            // build, an unpacked archive, a downloaded model) was read from
            // the disk again. Kept unchecked, like any block once written.
            for (i, src) in buf.as_chunks::<BLOCK>().0.iter().enumerate() {
                if st.kept.len() >= st.limit && st.probation.is_empty() {
                    break; // only what is read twice is left: leave it
                }
                let Some(mut data) = st.room() else {
                    break;
                };
                data.copy_from_slice(src);
                st.keep(first + i as u64, data);
            }
            return Ok(Write::Done);
        }
        if full {
            self.flush(st)?;
        }
        // Room for every new block first, so the write is buffered whole or
        // not at all.
        let mut fresh: Vec<(u64, Block)> = Vec::new();
        let missing: Vec<u64> = (first..=last)
            .filter(|b| !st.dirty.contains_key(b))
            .collect();
        if fresh.try_reserve(missing.len()).is_err() {
            if !disk {
                return Ok(Write::NeedsDisk);
            }
            self.write_through(st, offset, buf)?;
            return Ok(Write::Done);
        }
        for b in missing {
            let base = b * BLOCK as u64;
            let partial = offset > base || end < base + BLOCK as u64;
            // A kept copy becomes the buffered one: it is the block as the
            // disk has it, which a partial write needs.
            let block = match st.drop_kept(b) {
                Some(k) => k,
                None => {
                    let Some(mut block) = try_block() else {
                        // Back to the kept ones taken so far: they are still
                        // what the disk holds.
                        for (b, data) in fresh {
                            st.keep(b, data);
                        }
                        if !disk {
                            return Ok(Write::NeedsDisk);
                        }
                        self.write_through(st, offset, buf)?;
                        return Ok(Write::Done);
                    };
                    if partial {
                        // In flight, or (nowhere in memory) settled on disk.
                        match st.flushing.as_ref().and_then(|f| f.get(&b)) {
                            Some(d) => block.copy_from_slice(&d[..]),
                            None => self.inner.read_at(base, &mut block[..])?,
                        }
                    }
                    block
                }
            };
            fresh.push((b, block));
        }
        st.gen += 1;
        st.dirty.extend(fresh);
        for (&b, data) in st.dirty.range_mut(first..=last) {
            let base = b * BLOCK as u64;
            let lo = max(offset, base);
            let hi = min(end, base + BLOCK as u64);
            data[(lo - base) as usize..(hi - base) as usize]
                .copy_from_slice(&buf[(lo - offset) as usize..(hi - offset) as usize]);
        }
        Ok(Write::Done)
    }
}

impl BlockDevice for BufferCache {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let end = offset + buf.len() as u64;
        let (first, last) = (offset / BLOCK as u64, (end - 1) / BLOCK as u64);
        let mut st = self.state.lock();
        if last < self.whole_blocks && Self::all_in_memory(&st, first, last) {
            Self::copy_out(&mut st, offset, buf);
            return Ok(());
        }
        let gen = st.gen;
        // The lock is not held across the disk, so shared readers do not
        // queue behind each other here.
        drop(st);
        self.inner.read_at(offset, buf)?;
        let mut st = self.state.lock();
        if st.gen != gen {
            // Written meanwhile: read again, holding the lock this time. A
            // write-back may still be in flight, but what it writes is in
            // `flushing`, laid over below.
            self.inner.read_at(offset, buf)?;
        } else {
            Self::keep_read(&mut st, offset, buf);
        }
        Self::overlay(&st, offset, buf);
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        {
            let mut st = self.state.lock();
            if let Write::Done = self.try_write(&mut st, offset, buf, false)? {
                return Ok(());
            }
        }
        // It writes to the disk: after any write-back in flight.
        let _disk = self.disk_writes.lock();
        let mut st = self.state.lock();
        self.try_write(&mut st, offset, buf, true).map(|_| ())
    }

    /// Out of memory, without a check, when every block was checked since
    /// it was kept. A block written since is no longer kept (`written`),
    /// and the copy kept once it is on the disk starts unchecked: only
    /// EclipseFS's own check, never a write, makes a block verified, so a
    /// block written wrong is still caught at its first read.
    fn read_verified(&self, offset: u64, buf: &mut [u8]) -> Result<bool> {
        let b = BLOCK as u64;
        if !buf.is_empty() && offset.is_multiple_of(b) && buf.len().is_multiple_of(BLOCK) {
            let first = offset / b;
            let n = (buf.len() / BLOCK) as u64;
            let mut st = self.state.lock();
            if first + n <= self.whole_blocks
                && (first..first + n).all(|x| st.kept.get(&x).is_some_and(|k| k.verified))
            {
                // Kept blocks are never also written ones (see `State`).
                debug_assert!(st.dirty.range(first..first + n).next().is_none());
                for (i, out) in buf.as_chunks_mut::<BLOCK>().0.iter_mut().enumerate() {
                    st.hit(first + i as u64, 0, out);
                }
                return Ok(true);
            }
        }
        self.read_at(offset, buf)?;
        Ok(false)
    }

    /// Only a kept block that still holds exactly the bytes checked: one
    /// dropped and read again meanwhile starts unchecked once more.
    fn mark_verified(&self, offset: u64, data: &[u8]) {
        let b = BLOCK as u64;
        let first = offset.div_ceil(b);
        let stop = (offset + data.len() as u64) / b;
        if first >= stop {
            return;
        }
        let mut st = self.state.lock();
        for x in first..stop {
            if let Some(k) = st.kept.get_mut(&x) {
                let at = (x * b - offset) as usize;
                if !k.verified && k.data[..] == data[at..at + BLOCK] {
                    k.verified = true;
                }
            }
        }
    }

    fn sync(&self) -> Result<()> {
        let disk = self.disk_writes.lock();
        let mut st = self.state.lock();
        self.flush(&mut st)?;
        drop(st);
        drop(disk);
        self.inner.sync()
    }

    fn size(&self) -> u64 {
        self.inner.size()
    }

    /// A flush that fails keeps every block the disk did not take, dirty,
    /// for the next one (see `flush`).
    fn keeps_unwritten(&self) -> bool {
        true
    }
}

impl Drop for BufferCache {
    /// Whatever is still buffered goes to the disk. EclipseFS syncs at
    /// unmount, so this only finds the writes of an open transaction that
    /// was never committed, which a crash would have lost too; they are
    /// written all the same, as the write-through device used to.
    fn drop(&mut self) {
        let _disk = self.disk_writes.lock();
        let mut st = self.state.lock();
        if let Err(e) = self.flush(&mut st) {
            warn!(
                "eclipsefs: {} buffered blocks were lost: {:?}",
                st.dirty.len(),
                e
            );
        }
    }
}

#[cfg(test)]
mod tests;
