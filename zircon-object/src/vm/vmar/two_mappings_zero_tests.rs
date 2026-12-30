//! One private object shown by two mappings (KVM: QEMU's RAM and the guest's
//! memory slot over the same object). A read through one of them is handed
//! the shared zero frame without recording anything; a first write through
//! the other commits a real page, and the reader must then see that page,
//! not the zero frame its PTE still pointed at (`intel_iommu` under KVM:
//! QEMU's emulated IOMMU read zeros where the guest had just written its
//! page table).
use super::*;

/// The object mapped twice, side by side in one address space (the libos
/// HAL keeps one table of host addresses, so two roots would collide): the
/// two views start at the returned addresses.
fn two_views() -> (Arc<VmObject>, Arc<VmAddressRegion>, VirtAddr, VirtAddr) {
    let vmo = VmObject::new_paged(2);
    vmo.set_anon_private();
    let rw = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
    let root = VmAddressRegion::new_root();
    // Lazily, as `mmap` and a KVM slot map: `map_at` commits every page.
    for at in [0, 4 * PAGE_SIZE] {
        root.map_ext(
            Some(at),
            vmo.clone(),
            0,
            2 * PAGE_SIZE,
            rw,
            rw,
            false,
            false,
            true,
        )
        .unwrap();
    }
    // The libos HAL maps (and so commits) every page at `map` time: give
    // them back, so the faults below find untouched memory.
    vmo.decommit(0, 2 * PAGE_SIZE).unwrap();
    let a = root.addr();
    (vmo, root, a, a + 4 * PAGE_SIZE)
}

/// The PTE behind `addr` in `root`.
fn pte(
    root: &Arc<VmAddressRegion>,
    addr: VirtAddr,
) -> PagingResult<(PhysAddr, MMUFlags, PageSize)> {
    root.find_mapping(addr).unwrap().query_vaddr(addr)
}

/// What `a` shows at `addr` now: its PTE's frame, or (no PTE) what a read
/// fault there would map.
fn seen(a: &Arc<VmAddressRegion>, addr: VirtAddr) -> PhysAddr {
    if let Ok((paddr, _, _)) = pte(a, addr) {
        return paddr;
    }
    a.handle_page_fault(addr, MMUFlags::READ | MMUFlags::USER)
        .unwrap();
    pte(a, addr).unwrap().0
}

#[test]
fn a_write_through_one_mapping_reaches_a_reader_of_the_zero_frame() {
    let (_vmo, a, pa, pb) = two_views();
    let b = &a;
    a.handle_page_fault(pa, MMUFlags::READ | MMUFlags::USER)
        .unwrap();
    assert_eq!(
        pte(&a, pa).unwrap().0,
        kernel_hal::mem::ZERO_FRAME.paddr(),
        "a read of an untouched private page maps the zero frame"
    );
    b.handle_page_fault(pb, MMUFlags::WRITE | MMUFlags::USER)
        .unwrap();
    let written = pte(b, pb).unwrap().0;
    assert_ne!(written, kernel_hal::mem::ZERO_FRAME.paddr());
    assert_eq!(seen(&a, pa), written, "the reader kept the zero frame");
}

/// The other way round (the guest read first, QEMU writes).
#[test]
fn either_side_may_read_first() {
    let (_vmo, a, pa, pb) = two_views();
    let (pa, pb, b) = (pa + PAGE_SIZE, pb + PAGE_SIZE, &a);
    b.handle_page_fault(pb, MMUFlags::READ | MMUFlags::USER)
        .unwrap();
    a.handle_page_fault(pa, MMUFlags::WRITE | MMUFlags::USER)
        .unwrap();
    assert_eq!(seen(b, pb), pte(&a, pa).unwrap().0);
}

/// One mapping alone (every ordinary process): the first write unmaps
/// nothing else, and the page stays where it was written.
#[test]
fn one_mapping_reads_then_writes_its_own_page() {
    let vmo = VmObject::new_paged(1);
    let rw = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
    let a = VmAddressRegion::new_root();
    a.map_ext(
        Some(0),
        vmo.clone(),
        0,
        PAGE_SIZE,
        rw,
        rw,
        false,
        false,
        true,
    )
    .unwrap();
    vmo.decommit(0, PAGE_SIZE).unwrap();
    let pa = a.addr();
    a.handle_page_fault(pa, MMUFlags::READ | MMUFlags::USER)
        .unwrap();
    a.handle_page_fault(pa, MMUFlags::WRITE | MMUFlags::USER)
        .unwrap();
    let (frame, flags, _) = pte(&a, pa).unwrap();
    assert_ne!(frame, kernel_hal::mem::ZERO_FRAME.paddr());
    assert!(flags.contains(MMUFlags::WRITE));
}
