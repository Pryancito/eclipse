//! Write-back buffer between EclipseFS and its disk.
//!
//! Every `write(2)` on EclipseFS used to reach the disk before it returned:
//! the library writes a file's data to freshly allocated blocks at once,
//! and the block cache below ([`super::block_mount::CachedDevice`]) writes
//! through. One small file was one synchronous device command, taken with
//! the filesystem's lock held, so unpacking a tree of thousands of files
//! waited for the disk thousands of times.
//!
//! This layer keeps what EclipseFS writes in memory, block by block, and
//! writes it out at the next [`sync`](eclipsefs::BlockDevice::sync), sorted
//! and joined into runs, or earlier once [`DIRTY_LIMIT`] bytes are waiting.
//! EclipseFS calls `sync` wherever an order on disk matters: before a
//! commit's superblock points at new tree nodes, around its journal, and at
//! the end of every `fsync`. Everything written before a `sync` is on the
//! disk when it returns, so a crash finds what it found before: the last
//! commit, plus the files `fsync` logged. A write that the disk refuses now
//! fails at that `sync` (the commit or the `fsync`), as on Linux, instead of
//! at the `write` itself.
//!
//! Reads see the buffered blocks. Memory stays bounded: at most
//! [`DIRTY_LIMIT`] bytes in 4 KiB blocks, and a block that cannot be
//! allocated sends the write straight to the disk as before.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cmp::{max, min};

use eclipsefs::{BlockDevice, Result};
use lock::MutexGuard;

use super::yielding::YieldingMutex;

/// Bytes per buffered block: EclipseFS's block size.
const BLOCK: usize = 4096;

/// Most bytes kept waiting before they are written out without a `sync`:
/// 16 MiB, 4096 blocks, twice the block cache of a mount.
pub(crate) const DIRTY_LIMIT: usize = 16 * 1024 * 1024;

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

/// A device whose writes wait in memory until the next `sync`.
pub(crate) struct WriteBack {
    inner: Arc<dyn BlockDevice>,
    /// Buffered blocks by block number (byte offset / [`BLOCK`]). Each holds
    /// the whole block as it will be on the disk.
    dirty: YieldingMutex<BTreeMap<u64, Block>>,
    /// Blocks past this one are not whole on the device: written through.
    whole_blocks: u64,
}

impl WriteBack {
    pub(crate) fn new(inner: Arc<dyn BlockDevice>) -> Self {
        let whole_blocks = inner.size() / BLOCK as u64;
        Self {
            inner,
            dirty: YieldingMutex::new(BTreeMap::new()),
            whole_blocks,
        }
    }

    /// Bytes waiting to be written.
    #[cfg(test)]
    pub(crate) fn dirty_bytes(&self) -> usize {
        self.dirty.lock().len() * BLOCK
    }

    /// Write every buffered block out, in order, joined into runs of up to
    /// [`RUN_MAX`] bytes. A run the disk refuses stays buffered with all
    /// after it, so reads still see it and the next `sync` tries again.
    fn flush(&self, dirty: &mut BTreeMap<u64, Block>) -> Result<()> {
        let mut run: Vec<u8> = Vec::new();
        let mut start = 0u64;
        let mut written: Vec<u64> = Vec::new();
        let mut result = Ok(());
        let mut blocks = dirty.iter().peekable();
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
        if result.is_ok() {
            dirty.clear();
        } else {
            for b in written {
                dirty.remove(&b);
            }
        }
        result
    }

    /// Write `buf` at `offset` straight to the disk, after whatever is
    /// buffered (which may overlap it).
    fn write_through(
        &self,
        dirty: &mut MutexGuard<'_, BTreeMap<u64, Block>>,
        offset: u64,
        buf: &[u8],
    ) -> Result<()> {
        self.flush(dirty)?;
        self.inner.write_at(offset, buf)
    }
}

impl BlockDevice for WriteBack {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let end = offset + buf.len() as u64;
        let (first, last) = (offset / BLOCK as u64, (end - 1) / BLOCK as u64);
        let dirty = self.dirty.lock();
        let mut hits = dirty.range(first..=last).peekable();
        if hits.peek().is_none() {
            // Nothing of it is buffered: the lock is not held across the
            // read, so shared readers do not queue behind each other here.
            drop(dirty);
            return self.inner.read_at(offset, buf);
        }
        let whole = dirty.range(first..=last).count() as u64 == last - first + 1;
        if !whole {
            self.inner.read_at(offset, buf)?;
        }
        for (&b, data) in dirty.range(first..=last) {
            let base = b * BLOCK as u64;
            let lo = max(offset, base);
            let hi = min(end, base + BLOCK as u64);
            buf[(lo - offset) as usize..(hi - offset) as usize]
                .copy_from_slice(&data[(lo - base) as usize..(hi - base) as usize]);
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let end = offset + buf.len() as u64;
        let (first, last) = (offset / BLOCK as u64, (end - 1) / BLOCK as u64);
        let mut dirty = self.dirty.lock();
        if last >= self.whole_blocks {
            return self.write_through(&mut dirty, offset, buf);
        }
        if buf.len() >= RUN_MAX
            && offset.is_multiple_of(BLOCK as u64)
            && buf.len().is_multiple_of(BLOCK)
        {
            // A run this long is already one large command: copying it
            // into blocks first only costs time. What is buffered inside it
            // is replaced whole, so it is dropped rather than written.
            let inside: Vec<u64> = dirty.range(first..=last).map(|(&b, _)| b).collect();
            for b in inside {
                dirty.remove(&b);
            }
            return self.inner.write_at(offset, buf);
        }
        // Room for every new block first, so the write is buffered whole or
        // not at all.
        let new = (first..=last).filter(|b| !dirty.contains_key(b)).count();
        if (dirty.len() + new) * BLOCK > DIRTY_LIMIT {
            self.flush(&mut dirty)?;
        }
        let mut fresh: Vec<(u64, Block)> = Vec::new();
        if fresh.try_reserve(new).is_err() {
            return self.write_through(&mut dirty, offset, buf);
        }
        for b in (first..=last).filter(|b| !dirty.contains_key(b)) {
            let Some(mut block) = try_block() else {
                return self.write_through(&mut dirty, offset, buf);
            };
            let base = b * BLOCK as u64;
            if offset > base || end < base + BLOCK as u64 {
                // Part of the block is not written: the rest from the disk.
                self.inner.read_at(base, &mut block[..])?;
            }
            fresh.push((b, block));
        }
        dirty.extend(fresh);
        for (&b, data) in dirty.range_mut(first..=last) {
            let base = b * BLOCK as u64;
            let lo = max(offset, base);
            let hi = min(end, base + BLOCK as u64);
            data[(lo - base) as usize..(hi - base) as usize]
                .copy_from_slice(&buf[(lo - offset) as usize..(hi - offset) as usize]);
        }
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        let mut dirty = self.dirty.lock();
        self.flush(&mut dirty)?;
        drop(dirty);
        self.inner.sync()
    }

    fn size(&self) -> u64 {
        self.inner.size()
    }
}

impl Drop for WriteBack {
    /// Whatever is still buffered goes to the disk. EclipseFS syncs at
    /// unmount, so this only finds the writes of an open transaction that
    /// was never committed, which a crash would have lost too; they are
    /// written all the same, as the write-through device used to.
    fn drop(&mut self) {
        let mut dirty = self.dirty.lock();
        if let Err(e) = self.flush(&mut dirty) {
            warn!(
                "eclipsefs: {} buffered blocks were lost: {:?}",
                dirty.len(),
                e
            );
        }
    }
}

#[cfg(test)]
mod tests;
