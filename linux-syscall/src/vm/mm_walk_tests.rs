//! `msync`, `mlock`/`munlock` and `mincore` all answer the same question --
//! "is every page of this range mapped?" -- and all three walked it
//! themselves. A real root VMAR fits in a unit test in this crate, so the
//! walk can be asked rather than reasoned about.

use super::{
    distinct_vmos, mincore_residency, mlock_args, walk_mapped, walk_mapped_msync, PAGE_SIZE,
};
use alloc::sync::Arc;
use linux_object::error::LxError;
use zircon_object::vm::{MMUFlags, VmAddressRegion, VmObject};

/// A root VMAR with `pages` pages mapped at `base`, and nothing after
/// them.
///
/// Every caller passes a `base` of its own. Under libos a root VMAR is
/// backed by the *host* process's address space, so two of these tests
/// running at once at the same base fight over the same host mapping --
/// and `cargo test` runs them at once while the CI job pins
/// `--test-threads=1`, which is the one arrangement where that never
/// shows. A base is also well clear of `vm.mmap_min_addr`, which is what a
/// low test mapping runs into on a CI runner and not here.
fn mapped(base: usize, pages: usize) -> (Arc<VmAddressRegion>, usize) {
    assert!(base >= 0x100_0000 && base.is_multiple_of(PAGE_SIZE));
    let vmar = VmAddressRegion::new_root();
    let addr = vmar.addr() + base;
    // `map_range: false` is what makes this an anonymous `mmap` and not
    // something else: `VmAddressRegion::map`/`map_at` pass `true` and
    // install a PTE for every page up front, so `mincore` over one of
    // those answers "resident" for pages nobody has ever touched and the
    // distinction it exists to draw never appears.
    vmar.map_ext_min(
        Some(base),
        VmObject::new_paged(pages),
        0,
        pages * PAGE_SIZE,
        MMUFlags::RXW,
        MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
        false,
        false,
        false,
        0,
    )
    .unwrap();
    assert!(
        vmar.find_mapping(addr + pages * PAGE_SIZE).is_none(),
        "the page after the mapping is mapped, so the hole tests below \
         would pass for the wrong reason"
    );
    (vmar, addr)
}

#[test]
fn a_range_that_is_mapped_end_to_end_is_accepted() {
    let (vmar, addr) = mapped(0x100_0000, 3);
    assert_eq!(walk_mapped(&vmar, addr, addr + 3 * PAGE_SIZE), Ok(0));
}

#[test]
fn the_walk_stops_at_the_first_page_that_is_not_mapped() {
    let (vmar, addr) = mapped(0x200_0000, 2);
    assert_eq!(
        walk_mapped(&vmar, addr, addr + 3 * PAGE_SIZE),
        Err(LxError::ENOMEM)
    );
    // And a range that starts in the hole, not just one that ends there.
    assert_eq!(
        walk_mapped(&vmar, addr + 2 * PAGE_SIZE, addr + 3 * PAGE_SIZE),
        Err(LxError::ENOMEM)
    );
}

#[test]
fn an_empty_walk_is_vacuously_true() {
    let (vmar, addr) = mapped(0x300_0000, 1);
    assert_eq!(walk_mapped(&vmar, addr, addr), Ok(0));
    // Including one whose end is below its start, which is what the
    // wrapped `addr + roundup_pages(len)` used to hand it.
    assert_eq!(walk_mapped(&vmar, addr, 0), Ok(0));
}

#[test]
fn mlock_validates_the_page_its_own_rounding_added() {
    // One page mapped. `mlock(addr + 1, PAGE_SIZE)` names bytes in two
    // pages, and mlock(2) rounds to cover both -- so the second one, which
    // is a hole, has to make this ENOMEM. Bounding `roundup_pages(len)`
    // instead of the sum would have let it through.
    let (vmar, addr) = mapped(0x400_0000, 1);
    let (start, end) = mlock_args(addr + 1, PAGE_SIZE).unwrap().unwrap();
    assert_eq!((start, end), (addr, addr + 2 * PAGE_SIZE));
    assert_eq!(walk_mapped(&vmar, start, end), Err(LxError::ENOMEM));

    // The same call one byte shorter stays inside the page it started in.
    let (start, end) = mlock_args(addr + 1, PAGE_SIZE - 1).unwrap().unwrap();
    assert_eq!((start, end), (addr, addr + PAGE_SIZE));
    assert_eq!(walk_mapped(&vmar, start, end), Ok(0));
}

#[test]
fn mincore_calls_a_touched_page_resident_and_an_untouched_one_not() {
    // Nothing has been touched yet: the mapping exists, the pages are
    // demand-paged, and `mincore` draws exactly that distinction -- which
    // is what allocators use it for.
    let (vmar, addr) = mapped(0x500_0000, 2);
    assert_eq!(mincore_residency(&vmar, addr, 2), Ok(vec![0, 0]));
    vmar.handle_page_fault(addr, MMUFlags::READ).unwrap();
    assert_eq!(mincore_residency(&vmar, addr, 1), Ok(vec![1]));
    // Its neighbour reads resident too, and that is not a bug: a fault
    // here maps the pages around it (`fault_around`), so one touch really
    // does leave both present, and `mincore` is reporting what the page
    // tables say. The half that matters is the one above -- a mapping
    // nobody has touched reads as absent -- because that is the
    // distinction `mincore` exists to draw and the one allocators probe
    // for.
    assert_eq!(mincore_residency(&vmar, addr, 2), Ok(vec![1, 1]));
}

#[test]
fn mincore_gives_up_at_the_first_page_that_is_not_mapped() {
    let (vmar, addr) = mapped(0x700_0000, 2);
    assert_eq!(mincore_residency(&vmar, addr, 2).map(|v| v.len()), Ok(2));
    assert_eq!(mincore_residency(&vmar, addr, 3), Err(LxError::ENOMEM));
}

#[test]
fn mincore_says_enomem_at_the_first_hole_instead_of_reserving_for_the_rest() {
    // The page count here is what `mincore(0, TASK_SIZE, v)` produces after
    // the range check: 2^35 pages. Reserving one byte per page for it asks
    // the kernel heap for 32 GiB, from an allocation that cannot fail --
    // only abort the machine. The walk gives up on the first page.
    let (vmar, addr) = mapped(0x600_0000, 1);
    assert_eq!(
        mincore_residency(&vmar, addr, 1 << 35),
        Err(LxError::ENOMEM)
    );
}

/// A second object mapped straight behind the first, so a range can span
/// two of them.
fn map_another(vmar: &Arc<VmAddressRegion>, base: usize, pages: usize) {
    vmar.map_ext_min(
        Some(base),
        VmObject::new_paged(pages),
        0,
        pages * PAGE_SIZE,
        MMUFlags::RXW,
        MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
        false,
        false,
        false,
        0,
    )
    .unwrap();
}

#[test]
fn every_object_the_range_touches_is_written_back_once() {
    // `msync(MS_SYNC)` over a span has to reach every object in it, and
    // reach each one once. Both halves are invisible from the value the
    // syscall returns: an object skipped is a file whose stores never
    // land -- Firefox's and SQLite's reason for calling this at all -- and
    // a repeat is the whole object written again for every page of it.
    let (vmar, addr) = mapped(0x700_0000, 2);
    map_another(&vmar, 0x700_0000 + 2 * PAGE_SIZE, 1);

    assert_eq!(
        distinct_vmos(&vmar, addr, addr + PAGE_SIZE).unwrap().len(),
        1
    );
    assert_eq!(
        distinct_vmos(&vmar, addr, addr + 2 * PAGE_SIZE)
            .unwrap()
            .len(),
        1,
        "two pages of one object are one writeback, not two"
    );
    let end = addr + 3 * PAGE_SIZE;
    assert_eq!(
        distinct_vmos(&vmar, addr, end).unwrap().len(),
        2,
        "the second object in the range was not reached"
    );
    assert!(
        distinct_vmos(&vmar, addr, addr).unwrap().is_empty(),
        "an empty range touches nothing"
    );
    assert_eq!(walk_mapped_msync(&vmar, addr, end, false), Ok(0));
}

#[test]
fn the_writeback_walk_stops_at_a_hole_like_the_plain_one() {
    // `msync(2)` owes its caller the same ENOMEM as `mlock`: a range with
    // a hole is not a range this syscall succeeded over.
    let (vmar, addr) = mapped(0x800_0000, 2);
    assert_eq!(
        walk_mapped_msync(&vmar, addr, addr + 3 * PAGE_SIZE, false),
        Err(LxError::ENOMEM)
    );
    assert_eq!(
        distinct_vmos(&vmar, addr + 2 * PAGE_SIZE, addr + 3 * PAGE_SIZE).err(),
        Some(LxError::ENOMEM),
        "a range that starts in the hole"
    );
}
