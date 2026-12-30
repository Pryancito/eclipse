//! `mremap` over what Linux sees as one VMA but this kernel keeps as several
//! mappings: the tail an in-place grow attaches, and two adjacent anonymous
//! `mmap`s. Found by re-asking Eclipse the bugs Redox fixed in its `mremap`
//! (5ccd2414, af36ae12): grow a buffer in place, then shrink it or grow it
//! again, and the second call was `EFAULT`.
use super::*;

const RW: MMUFlags = MMUFlags::from_bits_truncate(
    MMUFlags::READ.bits() | MMUFlags::WRITE.bits() | MMUFlags::USER.bits(),
);

/// `pages` pages of private anonymous memory, as `mmap(MAP_PRIVATE |
/// MAP_ANONYMOUS)` makes them, at offset `at` of `vmar`.
fn anon(vmar: &Arc<VmAddressRegion>, at: usize, pages: usize) -> VirtAddr {
    let vmo = VmObject::new_paged(pages);
    vmo.set_anon_private();
    vmar.map_at(at, vmo, 0, pages * PAGE_SIZE, RW).unwrap()
}

/// The root region, as `tests.rs` uses it: on the host its user addresses
/// are backed for real, so a test may read through them.
fn region() -> Arc<VmAddressRegion> {
    VmAddressRegion::new_root()
}

fn mappings(vmar: &Arc<VmAddressRegion>) -> usize {
    vmar.mappings_dump().len()
}

/// The sequence `rx.c` ran in QEMU: 4 pages grown in place to 16, then cut
/// back to 2 without `MREMAP_MAYMOVE`. Linux keeps the grown range one VMA and
/// answers the shrink; here it was two mappings and the shrink was `EFAULT`.
#[test]
fn a_buffer_grown_in_place_can_be_shrunk_again() {
    let vmar = region();
    let at = anon(&vmar, 0, 4);
    assert_eq!(
        vmar.remap_within(at, 4 * PAGE_SIZE, 16 * PAGE_SIZE, true, None, 0, usize::MAX),
        Ok(at)
    );
    assert_eq!(
        vmar.remap_within(
            at,
            16 * PAGE_SIZE,
            2 * PAGE_SIZE,
            false,
            None,
            0,
            usize::MAX
        ),
        Ok(at)
    );
    assert_eq!(vmar.used_size(), 2 * PAGE_SIZE);
}

/// `realloc` growing the same buffer twice: the second grow spans the first
/// one's tail.
#[test]
fn a_buffer_grown_in_place_can_be_grown_again_in_place() {
    let vmar = region();
    let at = anon(&vmar, 0, 2);
    assert_eq!(
        vmar.remap_within(at, 2 * PAGE_SIZE, 4 * PAGE_SIZE, false, None, 0, usize::MAX),
        Ok(at)
    );
    assert_eq!(
        vmar.remap_within(at, 4 * PAGE_SIZE, 8 * PAGE_SIZE, false, None, 0, usize::MAX),
        Ok(at)
    );
    assert_eq!(vmar.used_size(), 8 * PAGE_SIZE);
}

/// And moved, when something sits behind it: every piece travels, in order,
/// with its bytes, and nothing is left at the old address.
#[test]
#[allow(unsafe_code)]
fn a_buffer_grown_in_place_moves_whole() {
    let vmar = region();
    let a = VmObject::new_paged(1);
    a.set_anon_private();
    a.test_write(0, 11);
    let at = vmar.map_at(0, a, 0, PAGE_SIZE, RW).unwrap();
    let b = VmObject::new_paged(1);
    b.set_anon_private();
    b.test_write(0, 22);
    vmar.map_at(PAGE_SIZE, b, 0, PAGE_SIZE, RW).unwrap();
    // The third page is the tail an in-place grow attaches.
    assert_eq!(
        vmar.remap_within(at, 2 * PAGE_SIZE, 3 * PAGE_SIZE, false, None, 0, usize::MAX),
        Ok(at)
    );
    anon(&vmar, 3 * PAGE_SIZE, 1);
    let to = vmar
        .remap_within(at, 3 * PAGE_SIZE, 4 * PAGE_SIZE, true, None, 0, usize::MAX)
        .expect("the grown buffer moves as one");
    assert_ne!(to, at);
    unsafe {
        assert_eq!((to as *const u8).read(), 11);
        assert_eq!(((to + PAGE_SIZE) as *const u8).read(), 22);
    }
    assert!(
        vmar.find_mapping(to + 3 * PAGE_SIZE).is_some(),
        "the growth is mapped"
    );
    assert!(vmar.find_mapping(at).is_none(), "the old range is gone");
    assert_eq!(vmar.used_size(), 5 * PAGE_SIZE);
}

/// Two `mmap`s side by side are one VMA to Linux as well.
#[test]
fn two_adjacent_anonymous_mmaps_remap_as_one() {
    let vmar = region();
    let at = anon(&vmar, 0, 2);
    anon(&vmar, 2 * PAGE_SIZE, 2);
    let to = vmar
        .remap_within(
            at,
            4 * PAGE_SIZE,
            4 * PAGE_SIZE,
            true,
            Some(at + 0x10_0000),
            0,
            usize::MAX,
        )
        .unwrap();
    assert_eq!(to, at + 0x10_0000);
    assert_eq!(mappings(&vmar), 2, "each piece moved as its own mapping");
    assert_eq!(vmar.used_size(), 4 * PAGE_SIZE);
}

/// What Linux does NOT merge stays `EFAULT`: a different protection, a
/// shared object, a hole.
#[test]
fn what_linux_would_not_merge_is_still_not_found() {
    let vmar = region();
    let at = anon(&vmar, 0, 2);
    let ro = VmObject::new_paged(2);
    ro.set_anon_private();
    vmar.map_at(
        2 * PAGE_SIZE,
        ro,
        0,
        2 * PAGE_SIZE,
        MMUFlags::READ | MMUFlags::USER,
    )
    .unwrap();
    assert_eq!(
        vmar.remap_within(at, 4 * PAGE_SIZE, 8 * PAGE_SIZE, true, None, 0, usize::MAX),
        Err(ZxError::NOT_FOUND),
        "a different protection is another VMA"
    );
    let b = anon(&vmar, 0x10_0000, 2);
    let shared = VmObject::new_paged(2);
    shared.set_share_on_fork();
    vmar.map_at(0x10_0000 + 2 * PAGE_SIZE, shared, 0, 2 * PAGE_SIZE, RW)
        .unwrap();
    assert_eq!(
        vmar.remap_within(b, 4 * PAGE_SIZE, 8 * PAGE_SIZE, true, None, 0, usize::MAX),
        Err(ZxError::NOT_FOUND),
        "a shared object is another VMA"
    );
    let c = anon(&vmar, 0x20_0000, 2);
    anon(&vmar, 0x20_0000 + 3 * PAGE_SIZE, 2);
    assert_eq!(
        vmar.remap_within(c, 5 * PAGE_SIZE, 8 * PAGE_SIZE, true, None, 0, usize::MAX),
        Err(ZxError::NOT_FOUND),
        "a hole ends the VMA"
    );
}

/// A shrink asks only that what it keeps be one VMA: the dropped part is
/// unmapped whatever it crosses, holes and other mappings included, as
/// Linux's `shrink_vma` does.
#[test]
fn a_shrink_unmaps_across_what_it_drops() {
    let vmar = region();
    let at = anon(&vmar, 0, 2);
    let other = VmObject::new_paged(2);
    vmar.map_at(
        3 * PAGE_SIZE,
        other,
        0,
        2 * PAGE_SIZE,
        MMUFlags::READ | MMUFlags::USER,
    )
    .unwrap();
    assert_eq!(
        vmar.remap_within(at, 5 * PAGE_SIZE, PAGE_SIZE, false, None, 0, usize::MAX),
        Ok(at)
    );
    assert_eq!(vmar.used_size(), PAGE_SIZE);
    assert_eq!(
        vmar.remap_within(at, 2 * PAGE_SIZE, 2 * PAGE_SIZE, false, None, 0, usize::MAX),
        Err(ZxError::NOT_FOUND),
        "a same-size call over the unmapped page is EFAULT, as on Linux"
    );
}

/// A FIXED move that also shrinks takes only the kept part of the run.
#[test]
fn a_fixed_shrinking_move_takes_only_what_it_keeps() {
    let vmar = region();
    let at = anon(&vmar, 0, 2);
    anon(&vmar, 2 * PAGE_SIZE, 2);
    let to = vmar
        .remap_within(
            at,
            4 * PAGE_SIZE,
            3 * PAGE_SIZE,
            true,
            Some(at + 0x10_0000),
            0,
            usize::MAX,
        )
        .unwrap();
    assert_eq!(to, at + 0x10_0000);
    assert_eq!(vmar.used_size(), 3 * PAGE_SIZE);
    assert!(vmar.find_mapping(to + 3 * PAGE_SIZE).is_none());
}

/// A `MAP_PRIVATE` file mapping grown by `mremap` goes on showing the
/// file: Linux's VMA reaches over the next page of the file, and the
/// grown part reads it. It read zeros here, an anonymous tail.
#[test]
fn a_private_file_mapping_grown_shows_the_file_past_its_old_end() {
    let vmar = region();
    let cache = VmObject::new_paged(3);
    cache.test_write(0, 0xa);
    cache.test_write(1, 0xb);
    cache.test_write(2, 0xc);
    let borrower = VmObject::new_paged_borrowing(2, cache.clone(), 0);
    let at = vmar.map_at(0, borrower, 0, 2 * PAGE_SIZE, RW).unwrap();
    let to = vmar
        .remap_within(at, 2 * PAGE_SIZE, 3 * PAGE_SIZE, true, None, 0, usize::MAX)
        .unwrap();
    let tail = vmar.find_mapping(to + 2 * PAGE_SIZE).unwrap();
    assert!(tail.vmo.is_borrower(), "the grown page is anonymous memory");
    let (addr, vmo_offset) = {
        let m = tail.inner.lock();
        (m.addr, m.vmo_offset)
    };
    let page = (vmo_offset + to + 2 * PAGE_SIZE - addr) / PAGE_SIZE;
    assert_eq!(tail.vmo.test_read(page), 0xc);
    // Past what the file has, it is zeros again.
    let short = VmObject::new_paged(2);
    let borrower = VmObject::new_paged_borrowing(2, short, 0);
    let at = vmar
        .map_at(8 * PAGE_SIZE, borrower, 0, 2 * PAGE_SIZE, RW)
        .unwrap();
    let to = vmar
        .remap_within(at, 2 * PAGE_SIZE, 3 * PAGE_SIZE, true, None, 0, usize::MAX)
        .unwrap();
    let last = vmar.find_mapping(to + 2 * PAGE_SIZE).unwrap();
    assert!(!last.vmo.is_borrower());
}

/// Linux splits a VMA where `mprotect` changed part of it, and a moving
/// `mremap` of a range across that split is `EFAULT`. Here the two halves
/// stay one mapping with flags per page, and the move went through.
#[test]
fn a_move_across_an_mprotect_boundary_is_not_found() {
    let vmar = region();
    let at = anon(&vmar, 0, 3);
    vmar.protect(at, PAGE_SIZE, MMUFlags::USER).unwrap();
    let dst = anon(&vmar, 8 * PAGE_SIZE, 2);
    assert_eq!(
        vmar.remap_within(
            at,
            3 * PAGE_SIZE,
            2 * PAGE_SIZE,
            true,
            Some(dst),
            0,
            usize::MAX
        ),
        Err(ZxError::NOT_FOUND)
    );
    // As the kernels before 6.17 leave it: the target and the dropped
    // third page are gone, the two kept pages are not.
    assert!(vmar.find_mapping(dst).is_none());
    assert!(vmar.find_mapping(at + 2 * PAGE_SIZE).is_none());
    assert!(vmar.find_mapping(at + PAGE_SIZE).is_some());
    // One protection all through is still moved.
    assert_eq!(
        vmar.remap_within(
            at + PAGE_SIZE,
            PAGE_SIZE,
            PAGE_SIZE,
            true,
            Some(dst),
            0,
            usize::MAX
        ),
        Ok(dst)
    );
}

/// Shared anonymous memory keeps its size through `mremap`: what a grown
/// mapping shows past the object is no page (`SIGBUS`, gVisor
/// `MremapDeathTest.SharedAnon`), and the pages it had keep their data.
#[test]
fn shared_anonymous_memory_grown_past_its_object_faults_out_of_range() {
    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = VmObject::new_paged(2);
    vmo.set_share_on_fork();
    let addr = vmar
        .map(
            None,
            vmo.clone(),
            0,
            2 * PAGE_SIZE,
            MMUFlags::READ | MMUFlags::WRITE,
        )
        .unwrap();
    vmo.write(PAGE_SIZE, b"b").unwrap();
    let moved = vmar
        .remap(addr, 2 * PAGE_SIZE, 3 * PAGE_SIZE, true, None)
        .unwrap();
    assert_eq!(
        vmar.handle_page_fault(moved + 2 * PAGE_SIZE, MMUFlags::READ),
        Err(ZxError::OUT_OF_RANGE)
    );
    assert!(vmar
        .handle_page_fault(moved + PAGE_SIZE, MMUFlags::READ)
        .is_ok());
}
