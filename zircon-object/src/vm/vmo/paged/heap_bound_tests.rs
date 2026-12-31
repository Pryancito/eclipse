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
use std::alloc::{GlobalAlloc, Layout, System};

/// The system allocator, with the bytes each thread holds and its peak.
struct Counting;

std::thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn note(delta: isize) {
    // `try_with`: an allocation made while the thread's locals are being torn
    // down is simply not counted.
    let _ = LIVE.try_with(|live| {
        let now = live.get() + delta;
        live.set(now);
        let _ = PEAK.try_with(|peak| {
            if now > peak.get() {
                peak.set(now)
            }
        });
    });
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = System.alloc(layout);
        if !p.is_null() {
            note(layout.size() as isize);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = System.alloc_zeroed(layout);
        if !p.is_null() {
            note(layout.size() as isize);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        System.dealloc(p, layout);
        note(-(layout.size() as isize));
    }
    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        let q = System.realloc(p, layout, new);
        if !q.is_null() {
            note(new as isize - layout.size() as isize);
        }
        q
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

fn live() -> isize {
    LIVE.with(|l| l.get())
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
    let (kept, _) = heap_of(|| {
        for _ in 0..1000 {
            round();
        }
    });
    let listed = paged(&vmo).get_inner().mappings.len();
    assert!(
        listed <= 16,
        "1016 mappings come and gone, none live, and the object still lists {} of them",
        listed
    );
    assert!(
        kept < 16 * 1024,
        "a thousand map/unmap rounds left {} B of heap behind ({} B a round)",
        kept,
        kept / 1000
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
