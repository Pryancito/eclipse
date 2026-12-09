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
//! here, up to [`CLEAN_LIMIT`] bytes a mount, as encrypted files' blocks
//! are on the disk: the cache never holds plaintext. EclipseFS is the only
//! writer of its disk, so nothing else can make a kept block stale.
//!
//! The kept blocks are a segmented LRU, as Linux's inactive and active
//! lists: a block read once waits in *probation*, and only a second read
//! moves it to *protected* (at most [`PROTECTED_MAX`] blocks). Eviction
//! takes probation's oldest first, so one long read of a big file passes
//! through probation without pushing out what is read again and again.
//! Under memory pressure the kernel's reclaim takes kept blocks back
//! ([`SHRINKER`]): giving one back is dropping it, it is always on the disk.

use alloc::boxed::Box;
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

/// Most bytes of read blocks kept a mount: 128 MiB, 32768 blocks.
pub(crate) const CLEAN_LIMIT: usize = 128 * 1024 * 1024;

/// Most blocks in the protected segment: three quarters of the kept ones.
const PROTECTED_MAX: usize = CLEAN_LIMIT / BLOCK / 4 * 3;

/// Longest run written out in one device command.
const RUN_MAX: usize = 1024 * 1024;

type Block = Box<[u8; BLOCK]>;

/// Fallible `Box::new([0; BLOCK])`: the kernel heap may be full, and an
/// allocation failure with the filesystem's lock held stops the machine.
fn try_block() -> Option<Block> {
    use core::alloc::Layout;
    let layout = Layout::new::<[u8; BLOCK]>();
    // SAFETY: the layout is for one block; null means out of memory.
    let raw = unsafe { alloc::alloc::alloc(layout) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` is an allocation of exactly `[u8; BLOCK]`, and every
    // caller fills the whole block before reading any of it.
    Some(unsafe { Box::from_raw(raw as *mut [u8; BLOCK]) })
}

/// A block as it is on the disk, kept for reads.
struct Kept {
    data: Block,
    /// Its key in its segment's LRU index.
    tick: u64,
    protected: bool,
}

/// What a [`BufferCache`] holds, behind its lock.
#[derive(Default)]
struct State {
    /// Written blocks not on the disk yet, by block number. Each holds the
    /// whole block as it will be on the disk.
    dirty: BTreeMap<u64, Block>,
    /// Blocks as they are on the disk, by block number. Never one that is
    /// also in `dirty`.
    kept: BTreeMap<u64, Kept>,
    /// LRU indexes of the two segments: tick -> block. The first entry is
    /// the oldest.
    probation: BTreeMap<u64, u64>,
    protected: BTreeMap<u64, u64>,
    clock: u64,
    /// Bumped by every write: a read that let go of the lock for the disk
    /// keeps nothing if the blocks may have changed meanwhile.
    gen: u64,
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
        if self.protected.len() > PROTECTED_MAX {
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
    /// full, a new one otherwise, `None` when the heap has none.
    fn room(&mut self) -> Option<Block> {
        if self.kept.len() * BLOCK >= CLEAN_LIMIT {
            if let Some(old) = self.evict() {
                return Some(old);
            }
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
/// passed over) and frees by dropping buffers, writing nothing.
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
    /// Blocks from this one on are not whole on the device: passed through.
    whole_blocks: u64,
}

impl BufferCache {
    pub(crate) fn new(inner: Arc<dyn BlockDevice>) -> Self {
        let whole_blocks = inner.size() / BLOCK as u64;
        let state = Arc::new(YieldingMutex::new(State::default()));
        let mut caches = CACHES.lock();
        caches.retain(|c| c.strong_count() > 0);
        caches.push(Arc::downgrade(&state));
        drop(caches);
        Self {
            inner,
            state,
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

    /// Write every buffered block out, in order, joined into runs of up to
    /// [`RUN_MAX`] bytes, and keep them for reads. A run the disk refuses
    /// stays buffered with all after it, so reads still see it and the next
    /// `sync` tries again.
    fn flush(&self, st: &mut State) -> Result<()> {
        let mut run: Vec<u8> = Vec::new();
        let mut start = 0u64;
        let mut written: Vec<u64> = Vec::new();
        let mut result = Ok(());
        let mut blocks = st.dirty.iter().peekable();
        while let Some((&b, data)) = blocks.next() {
            if run.is_empty() {
                start = b;
            }
            if run.try_reserve(BLOCK).is_err() {
                // No memory for the run: this block on its own.
                if !run.is_empty() {
                    result = self.inner.write_at(start * BLOCK as u64, &run);
                    if result.is_err() {
                        break;
                    }
                    written.extend(start..b);
                    run.clear();
                }
                result = self.inner.write_at(b * BLOCK as u64, &data[..]);
                if result.is_err() {
                    break;
                }
                written.push(b);
                continue;
            }
            run.extend_from_slice(&data[..]);
            let next = blocks.peek().map(|(&n, _)| n);
            if next != Some(b + 1) || run.len() >= RUN_MAX {
                result = self.inner.write_at(start * BLOCK as u64, &run);
                if result.is_err() {
                    break;
                }
                written.extend(start..=b);
                run.clear();
            }
        }
        for b in written {
            if let Some(data) = st.dirty.remove(&b) {
                // On the disk now: kept, as the newest in probation, unless
                // that means giving up a block read twice.
                if st.kept.len() * BLOCK < CLEAN_LIMIT || !st.probation.is_empty() {
                    if st.kept.len() * BLOCK >= CLEAN_LIMIT {
                        st.evict();
                    }
                    st.keep(b, data);
                }
            }
        }
        result
    }

    /// Write `buf` at `offset` straight to the disk, after whatever is
    /// buffered (which may overlap it).
    fn write_through(&self, st: &mut State, offset: u64, buf: &[u8]) -> Result<()> {
        self.flush(st)?;
        let end = offset + buf.len() as u64;
        st.written(offset / BLOCK as u64, (end - 1) / BLOCK as u64);
        self.inner.write_at(offset, buf)
    }

    /// Whether every block of `first..=last` is in memory.
    fn all_in_memory(st: &State, first: u64, last: u64) -> bool {
        (first..=last).all(|b| st.dirty.contains_key(&b) || st.kept.contains_key(&b))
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
            match st.dirty.get(&b) {
                Some(d) => out.copy_from_slice(&d[(pos - base) as usize..(hi - base) as usize]),
                None => st.hit(b, (pos - base) as usize, out),
            }
            pos = hi;
        }
    }

    /// Lay the buffered writes over `buf`, just read from the disk at
    /// `offset`.
    fn overlay(st: &State, offset: u64, buf: &mut [u8]) {
        let end = offset + buf.len() as u64;
        let (first, last) = (offset / BLOCK as u64, (end - 1) / BLOCK as u64);
        for (&b, data) in st.dirty.range(first..=last) {
            let base = b * BLOCK as u64;
            let lo = max(offset, base);
            let hi = min(end, base + BLOCK as u64);
            buf[(lo - offset) as usize..(hi - offset) as usize]
                .copy_from_slice(&data[(lo - base) as usize..(hi - base) as usize]);
        }
    }

    /// Keep the whole blocks of `buf`, read from the disk at `offset`, that
    /// the cache has neither buffered nor kept.
    fn keep_read(st: &mut State, offset: u64, buf: &[u8]) {
        let end = offset + buf.len() as u64;
        let first = offset.div_ceil(BLOCK as u64);
        let stop = end / BLOCK as u64;
        for b in first..stop {
            if st.dirty.contains_key(&b) || st.kept.contains_key(&b) {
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
            // Written meanwhile: read again, holding the lock this time.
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
        let end = offset + buf.len() as u64;
        let (first, last) = (offset / BLOCK as u64, (end - 1) / BLOCK as u64);
        let mut guard = self.state.lock();
        let st = &mut *guard;
        if last >= self.whole_blocks {
            return self.write_through(st, offset, buf);
        }
        if buf.len() >= RUN_MAX
            && offset.is_multiple_of(BLOCK as u64)
            && buf.len().is_multiple_of(BLOCK)
        {
            // A run this long is already one large command: copying it
            // into blocks first only costs time. What is buffered inside it
            // is replaced whole, so it is dropped rather than written.
            let inside: Vec<u64> = st.dirty.range(first..=last).map(|(&b, _)| b).collect();
            for b in inside {
                st.dirty.remove(&b);
            }
            st.written(first, last);
            return self.inner.write_at(offset, buf);
        }
        // Room for every new block first, so the write is buffered whole or
        // not at all.
        let new = (first..=last).filter(|b| !st.dirty.contains_key(b)).count();
        if (st.dirty.len() + new) * BLOCK > DIRTY_LIMIT {
            self.flush(st)?;
        }
        let mut fresh: Vec<(u64, Block)> = Vec::new();
        if fresh.try_reserve(new).is_err() {
            return self.write_through(st, offset, buf);
        }
        let missing: Vec<u64> = (first..=last)
            .filter(|b| !st.dirty.contains_key(b))
            .collect();
        for b in missing {
            let base = b * BLOCK as u64;
            let partial = offset > base || end < base + BLOCK as u64;
            // A kept copy becomes the buffered one: it is the block as the
            // disk has it, which a partial write needs.
            let block = match st.drop_kept(b) {
                Some(k) => k,
                None => {
                    let Some(mut block) = try_block() else {
                        return self.write_through(st, offset, buf);
                    };
                    if partial {
                        self.inner.read_at(base, &mut block[..])?;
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
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        let mut st = self.state.lock();
        self.flush(&mut st)?;
        drop(st);
        self.inner.sync()
    }

    fn size(&self) -> u64 {
        self.inner.size()
    }
}

impl Drop for BufferCache {
    /// Whatever is still buffered goes to the disk. EclipseFS syncs at
    /// unmount, so this only finds the writes of an open transaction that
    /// was never committed, which a crash would have lost too; they are
    /// written all the same, as the write-through device used to.
    fn drop(&mut self) {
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
