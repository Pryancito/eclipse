//! Kernel heap a paged object costs, bounded by what is live rather than by
//! how often it was used or how big a request was.
//!
//! Both bugs here were found by running memory test suites in QEMU with
//! `/proc/kheap` read between tests: the heap grew ~180 B per `execve` for as
//! long as programs were run, and LTP's `mallocstress` took 384 MiB of a 512
//! MiB kernel heap in two blocks, after which every `fork` on the machine
//! failed with ENOMEM. The counting allocator below measures the heap of the
//! calling thread, so the numbers are this test's own and not its
//! neighbours'.

use super::*;
use crate::vm::VmAddressRegion;
use core::cell::Cell;
use core::sync::atomic::{AtomicIsize, Ordering};
use std::alloc::{GlobalAlloc, Layout, System};

/// The system allocator, with the bytes each thread's allocations still hold
/// and that thread's peak.
///
/// Every block carries, just before it, the counter of the thread that
/// allocated it, and its free is taken off THAT counter, whichever thread
/// frees it: a block this thread made and another thread freed is not held
/// here any more.
///
/// What is still counted here and is not this test's: a node of a structure
/// every test goes through (the test frame arena's map, with each page-table
/// frame in it) that this thread allocated and that other tests' entries keep
/// alive. That is tens of KiB while tests run alongside, the same however
/// many rounds this one makes, which is why the bounds below are per round
/// over a long run. A total over a thousand rounds failed about one run in
/// four with ~17 KiB "left behind" by nothing this test did.
struct Counting;

/// The counter for blocks allocated before a thread has its own: the one
/// allocation that makes the thread's counter, chiefly.
static NOBODY: AtomicIsize = AtomicIsize::new(0);

std::thread_local! {
    static OWN: Cell<*const AtomicIsize> = const { Cell::new(core::ptr::null()) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

/// This thread's counter, made on first use. Leaked: a block can be freed
/// after the thread that allocated it has gone.
fn owner() -> &'static AtomicIsize {
    let Ok(own) = OWN.try_with(|own| {
        if own.get().is_null() {
            own.set(&NOBODY);
            let made: &'static AtomicIsize =
                std::boxed::Box::leak(std::boxed::Box::new(AtomicIsize::new(0)));
            own.set(made);
        }
        own.get()
    }) else {
        return &NOBODY;
    };
    // SAFETY: either `NOBODY` or a leaked counter: both live for ever.
    unsafe { &*own }
}

/// Room in front of a block for its owner, keeping the block's alignment.
fn front(layout: Layout) -> usize {
    layout.align().max(core::mem::size_of::<usize>())
}

fn padded(layout: Layout) -> Option<Layout> {
    Layout::from_size_align(layout.size().checked_add(front(layout))?, layout.align()).ok()
}

unsafe fn counted(base: *mut u8, layout: Layout) -> *mut u8 {
    if base.is_null() {
        return base;
    }
    let block = base.add(front(layout));
    let own = owner();
    (block as *mut *const AtomicIsize).sub(1).write(own);
    let now = own.fetch_add(layout.size() as isize, Ordering::Relaxed) + layout.size() as isize;
    if !core::ptr::eq(own, &NOBODY) {
        let _ = PEAK.try_with(|peak| {
            if now > peak.get() {
                peak.set(now)
            }
        });
    }
    block
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        match padded(layout) {
            Some(full) => counted(System.alloc(full), layout),
            None => core::ptr::null_mut(),
        }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        match padded(layout) {
            Some(full) => counted(System.alloc_zeroed(full), layout),
            None => core::ptr::null_mut(),
        }
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        let own = (p as *const *const AtomicIsize).sub(1).read();
        (*own).fetch_sub(layout.size() as isize, Ordering::Relaxed);
        // `padded` answered for this layout when the block was made.
        System.dealloc(p.sub(front(layout)), padded(layout).unwrap());
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

fn live() -> isize {
    owner().load(Ordering::Relaxed)
}

/// Run `f`; give back what it left allocated and the most it held at once
/// beyond that, both in bytes.
fn heap_of(f: impl FnOnce()) -> (isize, isize) {
    let before = live();
    PEAK.with(|p| p.set(before));
    f();
    let after = live();
    let peak = PEAK.with(|p| p.get());
    (after - before, peak - after)
}

/// The paged object behind `vmo`, whose mapping list is what is measured.
fn paged(vmo: &VmObject) -> &VMObjectPaged {
    // SAFETY: every `VmObject` built by `new_paged` holds a `VMObjectPaged`.
    unsafe { &*(Arc::as_ptr(&vmo.trait_) as *const () as *const VMObjectPaged) }
}

const RW: MMUFlags = MMUFlags::READ.union(MMUFlags::WRITE).union(MMUFlags::USER);

/// What `exec` does to a cached binary: a long-lived object mapped, used and
/// unmapped again, over and over. Every round must give its mapping back,
/// the record of it included: the heap after a thousand rounds is what it
/// was after the first, and the object's list of mappings stays short.
#[test]
fn mapping_and_unmapping_a_lasting_object_holds_no_heap_per_round() {
    let vmar = VmAddressRegion::new_root();
    let vmo = VmObject::new_paged(2);
    let round = || {
        let addr = vmar.map(None, vmo.clone(), 0, 2 * PAGE_SIZE, RW).unwrap();
        vmar.unmap(addr, 2 * PAGE_SIZE).unwrap();
    };
    // The first rounds fill whatever the region keeps for reuse.
    for _ in 0..16 {
        round();
    }
    const ROUNDS: isize = 4000;
    let (kept, _) = heap_of(|| {
        for _ in 0..ROUNDS {
            round();
        }
    });
    let listed = paged(&vmo).get_inner().mappings.len();
    assert!(
        listed <= 16,
        "{} mappings come and gone, none live, and the object still lists {} of them",
        ROUNDS + 16,
        listed
    );
    // A leaked mapping record is ~170 B a round; what other tests running
    // alongside leave counted here does not grow with the rounds (see
    // `Counting`).
    assert!(
        kept / ROUNDS < 48,
        "{} map/unmap rounds left {} B of heap behind ({} B a round)",
        ROUNDS,
        kept,
        kept / ROUNDS
    );
}

/// Live mappings are never pruned: the list keeps every one of them, however
/// many dead ones went before.
#[test]
fn pruning_the_mapping_list_keeps_every_live_mapping() {
    let vmar = VmAddressRegion::new_root();
    let vmo = VmObject::new_paged(1);
    let mut live = Vec::new();
    for i in 0..300 {
        let addr = vmar.map(None, vmo.clone(), 0, PAGE_SIZE, RW).unwrap();
        if i % 3 == 0 {
            live.push(addr);
        } else {
            vmar.unmap(addr, PAGE_SIZE).unwrap();
        }
    }
    let inner = paged(&vmo).get_inner();
    let alive = inner
        .mappings
        .iter()
        .filter(|m| m.strong_count() > 0)
        .count();
    assert_eq!(alive, live.len(), "a live mapping fell out of the list");
    assert!(
        inner.mappings.len() <= 2 * live.len() + 16,
        "{} entries for {} live mappings",
        inner.mappings.len(),
        live.len()
    );
}

/// Committing a mapping's pages all at once (`MAP_POPULATE`, `mlock`, and
/// every mapping on libos) may cost heap for the pages it commits, which the
/// object keeps, but not a passing record per page on top: that record was
/// what took 384 MiB of kernel heap when a program grew its heap by gigabytes.
#[test]
fn committing_a_whole_mapping_costs_no_passing_heap_per_page() {
    const PAGES: usize = 8192;
    let vmar = VmAddressRegion::new_root();
    let vmo = VmObject::new_paged(PAGES);
    let mut addr = 0;
    let (kept, passing) = heap_of(|| {
        addr = vmar
            .map_ext(
                None,
                vmo.clone(),
                0,
                PAGES * PAGE_SIZE,
                RW,
                RW,
                false,
                true,
                true,
            )
            .unwrap();
    });
    assert!(
        vmo.committed_pages_in_range(0, PAGES) == PAGES,
        "the populate did not commit every page"
    );
    assert!(
        passing < (PAGES * 8) as isize,
        "committing {} pages held {} B more at its peak than it kept ({} B a page; kept {} B)",
        PAGES,
        passing,
        passing / PAGES as isize,
        kept
    );
    vmar.unmap(addr, PAGES * PAGE_SIZE).unwrap();
}
