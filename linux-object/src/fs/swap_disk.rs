//! The swap store of an area on a disk (a swap partition), as zswap in
//! front of one: reclaim stores a page compressed in memory, in a zram
//! device no node shows, and a kernel task writes it to its slot of the
//! disk soon after and lets the memory go. A page still in memory comes
//! back from there; one on the disk is read with no lock of the object
//! held ([`SwapStore::may_block`]), since that waits for the disk.
//!
//! A slot is in one of three states, each a page of the area's map:
//! free; taken and in memory (queued for the writer, or being written);
//! taken and on the disk. Letting go of a slot the writer is writing
//! leaves it taken until that write ends, so it is never taken again while
//! an old write to it is still on its way.

use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;

use kernel_hal::PhysAddr;
use lock::Mutex;
use zcore_drivers::scheme::BlockScheme;
use zircon_object::{vm::swap::SwapStore, ZxError, ZxResult};

use super::zram::{heap_short, Slots, Zram};
use crate::error::LxResult;

const PAGE: usize = 4096;
const SECTORS: usize = PAGE / 512;

/// Pages the writer writes before it lets others run.
const BATCH: usize = 64;

pub struct DiskSwap {
    disk: Arc<dyn BlockScheme>,
    /// The pages not written yet, compressed.
    front: Arc<Zram>,
    state: Mutex<State>,
    /// Writes that failed: the page stays in memory.
    write_errors: AtomicUsize,
}

struct State {
    slots: Slots,
    /// Slots stored and not written yet, in the order they came.
    queue: VecDeque<usize>,
    /// The slot the writer is writing.
    writing: Option<usize>,
    /// That slot was let go of meanwhile: the writer lets it go at the end.
    cancelled: bool,
}

/// The most memory the pages not written yet may take: a sixteenth of the
/// RAM, between 4 and 64 MiB. Reclaim stores nothing more once it is full,
/// until the writer catches up. Pure.
pub fn front_limit(ram: usize) -> usize {
    (ram / 16).clamp(4 << 20, 64 << 20)
}

impl DiskSwap {
    /// The store of an area on `disk` whose header gives `last_page` and
    /// `bad` pages, of `pages` pages of the disk at most. `ENOMEM` when its
    /// maps cannot be had. The writer is not running yet: [`Self::start`].
    pub fn new(
        disk: Arc<dyn BlockScheme>,
        last_page: usize,
        bad: &[usize],
        pages: usize,
        front_bytes: usize,
    ) -> LxResult<Self> {
        let len = (last_page + 1).min(pages);
        let front = Zram::hidden(len * PAGE, front_bytes)?;
        Ok(DiskSwap {
            disk,
            front,
            state: Mutex::new(State {
                slots: Slots::new(len, bad)?,
                queue: VecDeque::new(),
                writing: None,
                cancelled: false,
            }),
            write_errors: AtomicUsize::new(0),
        })
    }

    /// Slots of the area, and how many are taken.
    pub fn usage(&self) -> (usize, usize) {
        self.state.lock().slots.usage()
    }

    /// Pages stored and not on the disk yet.
    pub fn in_memory(&self) -> usize {
        self.state.lock().queue.len()
    }

    /// Start the writer: a kernel task that lives as long as the store.
    pub fn start(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        kernel_hal::thread::spawn(writer(weak));
    }

    /// The next page to write, into `buf`: its slot, now the one being
    /// written. `None` when none is waiting.
    fn next(&self, buf: &mut [u8]) -> Option<usize> {
        let mut s = self.state.lock();
        while let Some(slot) = s.queue.pop_front() {
            // A slot let go of (and maybe taken again and queued once
            // more) holds nothing here any more, or is queued later.
            if self.front.read_held(slot, buf) {
                s.writing = Some(slot);
                s.cancelled = false;
                return Some(slot);
            }
        }
        None
    }

    /// The write of `slot` ended, `ok` when the disk has it.
    fn written(&self, slot: usize, ok: bool) {
        let mut s = self.state.lock();
        s.writing = None;
        if core::mem::take(&mut s.cancelled) {
            s.slots.put(slot);
        } else if ok {
            self.front.discard(slot);
        } else {
            self.write_errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Write up to `max` waiting pages with the disk's own wait, and say
    /// how many went.
    pub fn write_out(&self, max: usize) -> usize {
        let mut buf = alloc::vec![0u8; PAGE];
        let mut n = 0;
        while n < max {
            let Some(slot) = self.next(&mut buf) else {
                break;
            };
            let ok = self.disk.write_block(slot * SECTORS, &buf).is_ok();
            self.written(slot, ok);
            n += 1;
        }
        n
    }
}

/// The writer of `store`, until it goes: a batch of pages, then a rest that
/// is short while there are more.
async fn writer(store: Weak<DiskSwap>) {
    let mut buf = alloc::vec![0u8; PAGE];
    loop {
        let Some(me) = store.upgrade() else {
            return;
        };
        let mut n = 0;
        while n < BATCH {
            let Some(slot) = me.next(&mut buf) else {
                break;
            };
            let ok = match me.disk.write_block_async(slot * SECTORS, &buf) {
                Some(f) => f.await.is_ok(),
                None => me.disk.write_block(slot * SECTORS, &buf).is_ok(),
            };
            me.written(slot, ok);
            n += 1;
        }
        drop(me);
        let rest = if n == BATCH {
            Duration::from_millis(1)
        } else {
            Duration::from_millis(20)
        };
        kernel_hal::thread::sleep_until(kernel_hal::timer::timer_now() + rest).await;
    }
}

impl SwapStore for DiskSwap {
    fn store(&self, src: PhysAddr) -> Option<u64> {
        let (used, total) = kernel_hal::mem::kernel_heap_usage_approx();
        if heap_short(used, total, kernel_hal::mem::kernel_heap_limit()) {
            return None;
        }
        let slot = self.state.lock().slots.take()?;
        if self.front.keep_phys(slot, src) {
            let mut s = self.state.lock();
            if s.queue.try_reserve(1).is_ok() {
                s.queue.push_back(slot);
                return Some(slot as u64);
            }
            drop(s);
            self.front.discard(slot);
        }
        self.state.lock().slots.put(slot);
        None
    }

    fn load(&self, slot: u64, dst: PhysAddr) -> ZxResult {
        let slot = slot as usize;
        if let Some(r) = self.front.load_held(slot, dst) {
            return r;
        }
        // Not in memory: the writer wrote it and let it go, so the disk
        // has it.
        let mut buf = Vec::new();
        buf.try_reserve_exact(PAGE)
            .map_err(|_| ZxError::NO_MEMORY)?;
        buf.resize(PAGE, 0);
        self.disk
            .read_block(slot * SECTORS, &mut buf)
            .map_err(|_| ZxError::IO)?;
        kernel_hal::mem::pmem_write(dst, &buf);
        Ok(())
    }

    fn free(&self, slot: u64) {
        let slot = slot as usize;
        let mut s = self.state.lock();
        self.front.discard(slot);
        if s.writing == Some(slot) {
            s.cancelled = true;
        } else {
            s.slots.put(slot);
        }
    }

    fn may_block(&self, slot: u64) -> bool {
        !self.front.holds(slot as usize)
    }
}

#[cfg(test)]
mod tests;
