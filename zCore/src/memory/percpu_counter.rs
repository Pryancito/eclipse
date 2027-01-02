//! Counters split per CPU, so the allocators' hot paths stop sharing a line.
//!
//! The heap's front cache and the frame allocator's per-CPU lists took the
//! global locks off their hot paths, and the statistics beside them put a
//! shared cache line right back: every heap `alloc`/`dealloc` did a
//! `fetch_add` on four of them (they are in `heap_ledger` now), and every
//! frame on `FRAMES_USED` and `FRAMES_CACHED`. An atomic RMW
//! on a line another CPU just wrote has to fetch it from that CPU first, so
//! with several CPUs allocating each of those adds costs as much as -- or more
//! than -- the whole cached allocation it is counting. That is the same reason
//! Linux keeps `vm_stat` and `percpu_counter` per CPU.
//!
//! Each CPU gets its own row, aligned to a cache line, and adds into it; a
//! reader sums the rows. An interrupt that allocates in the middle of an add
//! loses nothing (see `kernel_hal::local_count`); only the sum is meaningful, and
//! the sum is exact. A row can go negative (a block
//! allocated on one CPU and freed on another), which is why the cells are
//! signed and only the sum is clamped.

use core::sync::atomic::{AtomicIsize, Ordering};
use kernel_hal::cpu_topology::{percpu_slot, PERCPU_SLOTS};

/// One CPU's row: `N` cells on lines no other CPU writes to.
#[repr(align(64))]
struct Row<const N: usize>([AtomicIsize; N]);

/// `N` counters, each split across every CPU slot.
pub struct PerCpuCounters<const N: usize> {
    rows: [Row<N>; PERCPU_SLOTS],
}

/// This CPU's row index.
#[inline]
pub fn this_slot() -> usize {
    percpu_slot(kernel_hal::cpu::cpu_id() as usize)
}

impl<const N: usize> PerCpuCounters<N> {
    pub const fn new() -> Self {
        PerCpuCounters {
            rows: [const { Row([const { AtomicIsize::new(0) }; N]) }; PERCPU_SLOTS],
        }
    }

    /// Add `delta` to counter `i` on this CPU's row, and answer the row's new
    /// value -- a local figure, not the counter's.
    #[inline]
    pub fn add(&self, i: usize, delta: isize) -> isize {
        self.add_on(this_slot(), i, delta)
    }

    /// [`add`](Self::add) on an explicit row. For the tests, which have no
    /// CPUs to stand on.
    #[inline]
    pub fn add_on(&self, slot: usize, i: usize, delta: isize) -> isize {
        kernel_hal::local_count::add(&self.rows[slot].0[i], delta)
    }

    /// Counter `i`: every row added up. Never below zero -- a read racing a
    /// free that lands before its alloc's add is not a negative count.
    pub fn sum(&self, i: usize) -> usize {
        let total = self.rows.iter().fold(0isize, |acc, r| {
            acc.wrapping_add(r.0[i].load(Ordering::Relaxed))
        });
        total.max(0) as usize
    }
}

/// One counter split per CPU.
pub struct PerCpuCounter(PerCpuCounters<1>);

impl PerCpuCounter {
    pub const fn new() -> Self {
        PerCpuCounter(PerCpuCounters::new())
    }

    #[inline]
    pub fn add(&self, delta: usize) {
        self.0.add(0, delta as isize);
    }

    #[inline]
    pub fn sub(&self, delta: usize) {
        self.0.add(0, (delta as isize).wrapping_neg());
    }

    pub fn get(&self) -> usize {
        self.0.sum(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sum_is_every_row_added_up_even_when_a_row_is_negative() {
        let c: PerCpuCounters<2> = PerCpuCounters::new();
        // Allocated on CPU 0, freed on CPU 3: CPU 3's row goes negative, and
        // the counter still says nothing is live.
        c.add_on(0, 1, 5);
        c.add_on(3, 1, -5);
        assert_eq!(c.sum(1), 0);
        c.add_on(PERCPU_SLOTS - 1, 1, 7);
        assert_eq!(c.sum(1), 7);
        assert_eq!(c.sum(0), 0, "counters do not bleed into each other");
    }

    #[test]
    fn a_sum_that_would_be_negative_reads_zero() {
        let c: PerCpuCounters<1> = PerCpuCounters::new();
        c.add_on(1, 0, -3);
        assert_eq!(c.sum(0), 0);
    }

    #[test]
    fn add_answers_the_rows_value_not_the_counters() {
        let c: PerCpuCounters<1> = PerCpuCounters::new();
        c.add_on(0, 0, 10);
        assert_eq!(c.add_on(1, 0, 1), 1);
        assert_eq!(c.add_on(0, 0, 1), 11);
    }

    #[test]
    fn rows_do_not_share_a_cache_line() {
        assert_eq!(core::mem::align_of::<Row<1>>(), 64);
        assert_eq!(core::mem::size_of::<Row<1>>(), 64);
        assert_eq!(core::mem::size_of::<Row<32>>(), 256);
    }
}
