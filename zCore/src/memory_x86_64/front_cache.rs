//! The heap's per-CPU front cache (`slab` in `memory_x86_64.rs`): freed
//! blocks of up to 4 KiB kept per CPU and handed out again in O(1).

use super::{
    free_lists::{self, SlabCache},
    free_ring, heap_regions, Mutex,
};
use core::alloc::Layout;
use kernel_hal::cpu_topology::PERCPU_SLOTS;

/// One cache per CPU, and the reason this module exists at all.
///
/// It used to be a single `Mutex<SlabCache>` for the whole machine,
/// and that is the shape that stops being a cache exactly when it
/// is needed. Both the alloc and the free path take it with
/// `try_lock` (see below), so under contention the loser does not
/// wait -- it takes a *cache miss* and falls through to the buddy,
/// which is the one global lock the cache exists to keep away from.
/// Measured on the host against `buddy_system_allocator 0.8` with a
/// fork-shaped mix (400 000 ops/thread, 16 B..4 KiB):
///
/// ```text
/// design      1 thread   8 threads   buddy touches @8
/// buddy only      50 ns     1554 ns         6 400 000
/// one cache       20 ns      558 ns         2 054 884   <- was
/// per-CPU         20 ns       21 ns            31 945   <- is
/// ```
///
/// At 8 threads two thirds of the traffic was reaching the buddy
/// anyway. Per-CPU it is 1 %: 27x the throughput and 64x less
/// traffic to the global lock. SMP is on by default, so the
/// 8-thread column is the one that describes a boot.
///
/// Per-CPU *with a lock*, not a lock-free per-CPU slot, because
/// the lock is doing a second job: `Mutex` here is the IRQ-off
/// ticket mutex, so holding it is what keeps an interrupt -- and
/// therefore a migration -- out of the middle of a list splice.
/// That is Linux's `local_lock` in SLUB, for the same reason. The
/// cost is an uncontended acquire, which is what the single cache
/// already paid on its best day.
///
/// Indexed by [`percpu_slot`], the dense slot the rest of the
/// kernel indexes per-CPU tables with (`ipi.rs` does the same), so
/// a `cpu_id()` that names no CPU lands in the quarantine slot
/// rather than out of bounds or in CPU 0's cache.
///
/// A block freed on one CPU and never reallocated there stays in
/// that CPU's list; the CPU that wants it takes a miss and goes to
/// the buddy, as it would have anyway. What is NOT allowed is a
/// block in two lists, and nothing can put it there: a block is in
/// a list only between its free and its next alloc, and only the
/// CPU that freed it put it in one.
static SLAB: [Mutex<SlabCache>; PERCPU_SLOTS] =
    [const { Mutex::new(SlabCache::new()) }; PERCPU_SLOTS];

/// Who freed each cached block, newest last, one ring per CPU. See
/// [`free_ring`].
///
/// Per CPU for the same reason as the cache: one machine-wide ring
/// put a `fetch_add` on its shared cursor, and seven stores into a
/// slot another CPU had just written, on every cached free. A ring
/// per CPU is also the one that holds the answer: a block is
/// cached, and so popped and checked, on the CPU that freed it.
pub static FREES: [free_ring::FreeRing<FREES_PER_CPU>; PERCPU_SLOTS] =
    [const { free_ring::FreeRing::new() }; PERCPU_SLOTS];

/// Frees each CPU's ring remembers. The old shared ring held 4096,
/// about 512 per CPU on an eight-core machine; 256 keeps the 65
/// rings under 1 MiB of BSS (56 bytes a slot).
pub const FREES_PER_CPU: usize = 256;

/// Whether a link may be followed: a block of `size` bytes, aligned
/// to it, inside the heap. Before `init`, or once the registry has
/// lost track of a growth, [`heap_regions::check`] has no opinion
/// and only the alignment is left: an aligned wild link is then
/// followed, as every link used to be.
fn owns(addr: usize, size: usize) -> bool {
    if super::page_slab_glue::owns(addr) {
        return super::page_slab_glue::is_object_pow2(addr, size);
    }
    heap_regions::check(addr, size, size).is_none()
}

/// What [`try_free`] did with a block.
pub enum Freed {
    /// In the cache.
    Cached,
    /// The caller must hand it to the buddy.
    ToBuddy,
    /// Already free: reported and not freed again. The caller must
    /// not count it either -- its first free already did.
    Refused,
}

/// Serve `layout` from the front cache, or null on a miss. A pure
/// block-provider — the caller owns the live-heap accounting.
///
/// Uses `try_lock` instead of `lock` so that re-entrant callers
/// (e.g. an interrupt that fires while the same CPU already holds
/// SLAB) get a cache miss and fall through to the buddy allocator
/// rather than spinning forever on a lock they already own.
#[inline]
pub fn try_alloc(slot: usize, layout: Layout) -> *mut u8 {
    let Some(i) = free_lists::cache_slot(layout) else {
        return core::ptr::null_mut();
    };
    let Some(mut c) = SLAB[slot].try_lock() else {
        return core::ptr::null_mut();
    };
    match unsafe { c.pop(i, owns) } {
        Ok(Some(block)) => block as *mut u8,
        Ok(None) => core::ptr::null_mut(),
        Err(broken) => {
            // Off the lock first: the report formats, and whatever
            // it allocates must find the cache usable.
            drop(c);
            super::report_broken_free_block(broken, free_lists::class_size(i));
            core::ptr::null_mut()
        }
    }
}

/// Return a freed block to the front cache, leaving `rets` in
/// [`FREES`] when it is cached. `ToBuddy` means the class is out of
/// range, the cache is full, or the lock is already held -- in all
/// cases the caller must hand the block to the buddy.
///
/// Uses `try_lock` instead of `lock` for the same re-entrancy safety
/// reason as `try_alloc`.
#[inline]
/// Empty every CPU's cache, handing each block to `give` with its
/// class size. A cache whose lock is held right now (its CPU is in
/// the middle of an alloc or a free) is skipped rather than waited
/// on; the next drain gets it.
///
/// `give` runs under that cache's lock. Taking the buddy's lock
/// there is safe: nothing holds the buddy's lock and then asks for
/// a cache's, since both paths use the cache with `try_lock` and
/// let go of it before they touch the buddy.
pub fn drain(mut give: impl FnMut(usize, usize)) {
    for cache in SLAB.iter() {
        let mut broken = None;
        if let Some(mut c) = cache.try_lock() {
            'classes: for i in 0..free_lists::NUM_CLASSES {
                loop {
                    match unsafe { c.pop(i, owns) } {
                        Ok(Some(block)) => give(block, free_lists::class_size(i)),
                        Ok(None) => break,
                        Err(b) => {
                            broken = Some((b, free_lists::class_size(i)));
                            break 'classes;
                        }
                    }
                }
            }
        }
        // Off the lock, as in `try_alloc`: the report formats.
        if let Some((b, size)) = broken {
            super::report_broken_free_block(b, size);
        }
    }
}

/// Bytes every CPU's cache holds, the caches busy right now left
/// out. Counted as free by the heap's figures, and as in use by
/// the buddy, which cannot merge them.
pub fn cached_bytes() -> usize {
    SLAB.iter()
        .filter_map(|c| c.try_lock())
        .map(|c| {
            (0..free_lists::NUM_CLASSES)
                .map(|i| c.count(i) as usize * free_lists::class_size(i))
                .sum::<usize>()
        })
        .sum()
}

pub fn try_free(
    slot: usize,
    ptr: *mut u8,
    layout: Layout,
    rets: [usize; free_ring::DEPTH],
) -> Freed {
    let Some(i) = free_lists::cache_slot(layout) else {
        return Freed::ToBuddy;
    };
    let Some(mut c) = SLAB[slot].try_lock() else {
        return Freed::ToBuddy;
    };
    match unsafe { c.push(i, ptr as usize) } {
        Ok(true) => {
            // Under the lock: nothing can pop the block, write into
            // it and be caught before its freer is on record.
            FREES[slot].note(ptr as usize, rets);
            Freed::Cached
        }
        Ok(false) => Freed::ToBuddy,
        Err(broken) => {
            drop(c);
            super::report_broken_free_block(broken, free_lists::class_size(i));
            Freed::Refused
        }
    }
}
