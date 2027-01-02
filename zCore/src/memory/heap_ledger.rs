//! What the kernel heap counts about every allocation and every free, on one
//! row per CPU.
//!
//! It was four tables (bytes asked for, bytes in blocks, live blocks by
//! class, live blocks by exact size), each with its own lookup of the row and
//! its own locked add, and the exact-size one with a hash and up to eight
//! probes: 180 instructions of an allocation and its free that no caller
//! asked for. Here a block is counted once, from the class the allocator had
//! already worked out, with plain adds on this CPU's row
//! (`kernel_hal::local_count`). Nothing the reports print is gone.

use core::sync::atomic::{AtomicIsize, AtomicU8, AtomicUsize, Ordering};
use kernel_hal::cpu_topology::PERCPU_SLOTS;
use kernel_hal::local_count;

/// Block sizes told apart: powers of two, by exponent.
pub const ORDERS: usize = 32;
/// Exact sizes tracked, first come first served.
pub const HOT_SLOTS: usize = 32;
/// Largest size [`Ledger::hot_slot`] answers with one load.
const HOT_DIRECT: usize = 4096;
/// The cell of every size that found no slot: counted, so that the add needs
/// no branch, and never read.
const UNTRACKED: usize = HOT_SLOTS;

/// One CPU's counts. Cells go negative (allocated here, freed there); only
/// the sum over the CPUs means anything.
#[repr(align(64))]
struct Row {
    /// Bytes asked for.
    used: AtomicIsize,
    /// Bytes of blocks not yet folded into [`Ledger::taken`].
    drift: AtomicIsize,
    /// Live blocks by order.
    live: [AtomicIsize; ORDERS],
    /// Live blocks by exact size.
    hot: [AtomicIsize; HOT_SLOTS + 1],
}

impl Row {
    const fn new() -> Self {
        Row {
            used: AtomicIsize::new(0),
            drift: AtomicIsize::new(0),
            live: [const { AtomicIsize::new(0) }; ORDERS],
            hot: [const { AtomicIsize::new(0) }; HOT_SLOTS + 1],
        }
    }
}

/// What the allocator has to look at after counting an allocation. Both are
/// rare: the common allocation reads neither the heap's fill nor its size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Noted {
    /// [`Ledger::taken_approx`] moved: time to judge the heap's fill.
    pub moved: bool,
    /// This CPU's count of this exact size reached a multiple of 64: time to
    /// add up the size, if it is one being hunted.
    pub tick: bool,
}

/// The counts. `BATCH`: bytes of blocks a CPU may hold back from the shared
/// figure, as Linux's `percpu_counter` does, so that a CPU allocating and
/// freeing in pairs never writes a shared line.
pub struct Ledger<const BATCH: isize> {
    rows: [Row; PERCPU_SLOTS],
    taken: AtomicIsize,
    hot_size: [AtomicUsize; HOT_SLOTS],
    /// By size up to [`HOT_DIRECT`]: 0 not asked yet, else its cell plus one.
    hot_of: [AtomicU8; HOT_DIRECT + 1],
    hunted: [AtomicUsize; HOT_SLOTS],
}

impl<const BATCH: isize> Ledger<BATCH> {
    pub const fn new() -> Self {
        Ledger {
            rows: [const { Row::new() }; PERCPU_SLOTS],
            taken: AtomicIsize::new(0),
            hot_size: [const { AtomicUsize::new(0) }; HOT_SLOTS],
            hot_of: [const { AtomicU8::new(0) }; HOT_DIRECT + 1],
            hunted: [const { AtomicUsize::new(0) }; HOT_SLOTS],
        }
    }

    /// Count a block of `1 << order` bytes handed out for `size` bytes, on
    /// this CPU's row `cpu`.
    #[inline(always)]
    pub fn alloc(&self, cpu: usize, order: usize, size: usize) -> Noted {
        let (moved, hot) = self.count(cpu, order, size, 1);
        Noted {
            moved,
            tick: hot & 63 == 0,
        }
    }

    /// Count it given back.
    #[inline(always)]
    pub fn free(&self, cpu: usize, order: usize, size: usize) {
        self.count(cpu, order, size, -1);
    }

    #[inline(always)]
    fn count(&self, cpu: usize, order: usize, size: usize, sign: isize) -> (bool, isize) {
        let row = &self.rows[cpu];
        let block = (1isize << order) * sign;
        local_count::add(&row.used, size as isize * sign);
        local_count::add(&row.live[order % ORDERS], sign);
        let hot = local_count::add(&row.hot[self.hot_slot(size)], sign);
        let drift = local_count::add(&row.drift, block);
        let moved = drift >= BATCH || drift <= -BATCH;
        if moved {
            self.fold(row, drift);
        }
        (moved, hot)
    }

    /// Move what the row held into the shared figure. Taken off the row, not
    /// zeroed: an interrupt that counted in between keeps its bytes there.
    #[cold]
    #[inline(never)]
    fn fold(&self, row: &Row, drift: isize) {
        local_count::add(&row.drift, -drift);
        self.taken.fetch_add(drift, Ordering::Relaxed);
    }

    /// The cell of `size`. One load for a size of up to a page seen before.
    #[inline(always)]
    fn hot_slot(&self, size: usize) -> usize {
        if let Some(known) = self.hot_of.get(size) {
            let k = known.load(Ordering::Relaxed) as usize;
            if k.wrapping_sub(1) <= UNTRACKED {
                return k - 1;
            }
        }
        self.find_hot_slot(size)
    }

    /// Find or claim `size`'s cell. An answer never changes once given (a
    /// cell is never let go), which is what lets `hot_of` keep it.
    #[cold]
    #[inline(never)]
    fn find_hot_slot(&self, size: usize) -> usize {
        if size == 0 {
            return UNTRACKED;
        }
        let slot = (0..HOT_SLOTS)
            .find(|&i| {
                let cell = &self.hot_size[i];
                let cur = cell.load(Ordering::Relaxed);
                cur == size
                    || (cur == 0
                        && cell
                            .compare_exchange(0, size, Ordering::Relaxed, Ordering::Relaxed)
                            .map_or_else(|racer| racer == size, |_| true))
            })
            .unwrap_or(UNTRACKED);
        if let Some(known) = self.hot_of.get(size) {
            known.store(slot as u8 + 1, Ordering::Relaxed);
        }
        slot
    }

    fn sum(&self, cell: impl Fn(&Row) -> &AtomicIsize) -> usize {
        self.rows
            .iter()
            .fold(0isize, |acc, r| {
                acc.wrapping_add(cell(r).load(Ordering::Relaxed))
            })
            .max(0) as usize
    }

    /// Bytes asked for and not given back. Exact.
    pub fn used(&self) -> usize {
        self.sum(|r| &r.used)
    }

    /// Bytes of the blocks that hold them. Exact.
    pub fn taken(&self) -> usize {
        let rows = self.rows.iter().fold(0isize, |acc, r| {
            acc.wrapping_add(r.drift.load(Ordering::Relaxed))
        });
        self.taken.load(Ordering::Relaxed).wrapping_add(rows).max(0) as usize
    }

    /// [`taken`](Self::taken) as one load, off by less than `BATCH` per CPU.
    #[inline]
    pub fn taken_approx(&self) -> usize {
        self.taken.load(Ordering::Relaxed).max(0) as usize
    }

    /// Live blocks of `1 << i` bytes, by `i`.
    pub fn by_order(&self) -> [usize; ORDERS] {
        core::array::from_fn(|i| self.sum(|r| &r.live[i]))
    }

    /// `(size, live blocks)` of every exact size tracked; size 0: unused.
    pub fn hot_sizes(&self) -> [(usize, usize); HOT_SLOTS] {
        core::array::from_fn(|i| {
            (
                self.hot_size[i].load(Ordering::Relaxed),
                self.sum(|r| &r.hot[i]),
            )
        })
    }

    /// The live count of `size` if it has just passed the next of
    /// `thresholds`; each fires once. Asked on [`Noted::tick`]: the count is
    /// a sum over the CPUs, and is not seen one step at a time.
    pub fn crossed(&self, size: usize, thresholds: &[usize]) -> Option<usize> {
        let i = self.hot_slot(size);
        if thresholds.is_empty() || i == UNTRACKED {
            return None;
        }
        let next = self.hunted[i].load(Ordering::Relaxed);
        let live = self.sum(|r| &r.hot[i]);
        (live >= *thresholds.get(next)?
            && self.hunted[i]
                .compare_exchange(next, next + 1, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok())
        .then_some(live)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type L = Ledger<1024>;

    fn live_of(l: &L, size: usize) -> Option<usize> {
        l.hot_sizes().iter().find(|h| h.0 == size).map(|h| h.1)
    }

    #[test]
    fn every_figure_comes_back_to_zero_when_another_cpu_frees() {
        let l = L::new();
        l.alloc(0, 7, 100);
        l.alloc(3, 7, 128);
        l.alloc(3, 12, 4096);
        assert_eq!((l.used(), l.taken()), (100 + 128 + 4096, 256 + 4096));
        assert_eq!((l.by_order()[7], l.by_order()[12]), (2, 1));
        assert_eq!(live_of(&l, 100), Some(1));
        l.free(PERCPU_SLOTS - 1, 7, 100);
        l.free(0, 7, 128);
        l.free(1, 12, 4096);
        assert_eq!((l.used(), l.taken()), (0, 0));
        assert_eq!(l.by_order(), [0; ORDERS]);
        assert!(l.hot_sizes().iter().all(|h| h.1 == 0));
    }

    #[test]
    fn a_racing_free_never_reads_as_a_huge_figure() {
        let l = L::new();
        l.free(1, 6, 64);
        assert_eq!((l.used(), l.taken(), l.by_order()[6]), (0, 0, 0));
    }

    #[test]
    fn the_shared_figure_moves_once_a_batch_and_says_so() {
        let l = L::new();
        let moved: Vec<bool> = (0..5).map(|_| l.alloc(0, 8, 200).moved).collect();
        assert_eq!(moved, [false, false, false, true, false]);
        assert_eq!((l.taken_approx(), l.taken()), (1024, 1280));
        // Frees on another CPU fold as well, its row running negative.
        for _ in 0..4 {
            l.free(2, 8, 200);
        }
        assert_eq!((l.taken_approx(), l.taken()), (0, 256));
    }

    #[test]
    fn a_pair_on_one_cpu_never_moves_the_shared_figure() {
        let l = L::new();
        for _ in 0..1000 {
            assert!(!l.alloc(0, 9, 512).moved);
            l.free(0, 9, 512);
        }
        assert_eq!(l.taken_approx(), 0);
    }

    #[test]
    fn sizes_past_the_table_go_uncounted_and_the_first_ones_stay() {
        let l = L::new();
        for s in 1..=HOT_SLOTS + 8 {
            for _ in 0..s {
                l.alloc(0, 6, s);
            }
        }
        for s in 1..=HOT_SLOTS {
            assert_eq!(live_of(&l, s), Some(s));
        }
        assert_eq!(live_of(&l, HOT_SLOTS + 1), None);
        assert_eq!(l.used(), (1..=HOT_SLOTS + 8).map(|s| s * s).sum());
    }

    #[test]
    fn a_size_over_a_page_is_tracked_too() {
        let l = L::new();
        for _ in 0..3 {
            l.alloc(1, 13, 5000);
        }
        l.free(1, 13, 5000);
        assert_eq!(live_of(&l, 5000), Some(2));
    }

    #[test]
    fn a_hunted_size_fires_each_threshold_once() {
        let l = L::new();
        let mut fired = Vec::new();
        for n in 1..=1000 {
            if l.alloc(n % 2, 7, 96).tick {
                fired.extend(l.crossed(96, &[200, 600]));
            }
        }
        assert_eq!(fired.len(), 2);
        assert!((200..340).contains(&fired[0]), "{fired:?}");
        assert!((600..740).contains(&fired[1]), "{fired:?}");
        assert_eq!(l.crossed(96, &[]), None);
    }

    #[test]
    fn concurrent_counts_lose_nothing() {
        let l = std::sync::Arc::new(L::new());
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let l = l.clone();
                // Two threads a row, as an interrupt on its CPU would.
                std::thread::spawn(move || {
                    for i in 0..10_000 {
                        l.alloc(t % 4, 5, 24 + i % 2);
                        if i % 2 == 0 {
                            l.free(t % 4, 5, 24);
                        }
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!((l.used(), l.taken()), (8 * 5000 * 25, 8 * 5000 * 32));
        assert_eq!(live_of(&l, 25), Some(40_000));
    }
}
