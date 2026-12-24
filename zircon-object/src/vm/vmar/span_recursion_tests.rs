//! What `mprotect` and `madvise(MADV_DONTNEED)` do to a range that is NOT one
//! mapping of this VMAR: a range with a hole in it, and a range that reaches
//! into a child VMAR.
//!
//! Every assertion here answers a mutant that the suite let live: the cover
//! check of [`VmAddressRegion::protect`], the clamp that cuts the requested
//! range down to each child's own span, and the alignment guard of
//! [`VmAddressRegion::madv_dontneed`]. The old tests protected and discarded
//! whole mappings of the root, where clamping to the child and not clamping
//! at all give the same answer.
//!
//! In a file of its own because `vmar.rs` sits at its size ceiling.
use super::*;

fn rw() -> MMUFlags {
    MMUFlags::READ | MMUFlags::WRITE
}

/// A private anonymous object of `n` pages with page `i` written `i + 1`, the
/// shape `discard_tests` uses: `test_read` then says, per page, whether that
/// page was discarded (0) or left alone.
fn anon_vmo(n: usize) -> Arc<VmObject> {
    let vmo = VmObject::new_paged(n);
    vmo.set_anon_private();
    for page in 0..n {
        vmo.test_write(page, page as u8 + 1);
    }
    vmo
}

/// A root with a child VMAR of `child_pages` pages placed `at_page` pages in,
/// the child filled with one mapping of its own object:
/// `(root, child, root_base, child_vmo)`.
fn root_with_child(
    at_page: usize,
    child_pages: usize,
) -> (
    Arc<VmAddressRegion>,
    Arc<VmAddressRegion>,
    VirtAddr,
    Arc<VmObject>,
) {
    let root = VmAddressRegion::new_root();
    let child = root
        .allocate_at(
            at_page * PAGE_SIZE,
            child_pages * PAGE_SIZE,
            VmarFlags::CAN_MAP_RXW,
            PAGE_SIZE,
        )
        .expect("child VMAR");
    let vmo = anon_vmo(child_pages);
    child
        .map_at(0, vmo.clone(), 0, child_pages * PAGE_SIZE, rw())
        .expect("mapping inside the child");
    let base = root.addr();
    (root, child, base, vmo)
}

/// `protect` answers for the WHOLE range or for none of it: a range that is
/// only partly mapped is `NOT_FOUND`, and nothing it did find changes. Linux
/// `mprotect` is the same -- it is what keeps a loader that mis-measures a
/// segment from quietly getting half a permission change, which later reads
/// as a wild write into the hole.
#[test]
fn protect_refuses_a_range_with_a_hole_instead_of_protecting_what_it_finds() {
    let root = VmAddressRegion::new_root();
    let vmo = anon_vmo(4);
    // Two pages, a one-page hole, one page: the hole is what the cover check
    // is for.
    root.map_at(0, vmo.clone(), 0, 2 * PAGE_SIZE, MMUFlags::READ)
        .unwrap();
    root.map_at(
        3 * PAGE_SIZE,
        vmo.clone(),
        3 * PAGE_SIZE,
        PAGE_SIZE,
        MMUFlags::READ,
    )
    .unwrap();
    let base = root.addr();
    let page = |n: usize| base + n * PAGE_SIZE;
    let flags_of = |n: usize| {
        root.find_mapping(page(n))
            .unwrap()
            .get_flags(page(n))
            .unwrap()
    };

    assert_eq!(
        root.protect(base, 4 * PAGE_SIZE, rw()).err(),
        Some(ZxError::NOT_FOUND),
        "a range with a hole in it is not a range this VMAR can protect",
    );
    assert!(
        !flags_of(0).contains(MMUFlags::WRITE),
        "the refused protect changed page 0 anyway",
    );
    assert!(
        !flags_of(1).contains(MMUFlags::WRITE),
        "the refused protect changed page 1 anyway",
    );
    assert!(
        !flags_of(3).contains(MMUFlags::WRITE),
        "the refused protect changed page 3 anyway",
    );
    // And the same range without the hole does go through, so the error above
    // is the hole and not some other objection to the call.
    root.protect(base, 2 * PAGE_SIZE, rw()).unwrap();
    assert!(flags_of(0).contains(MMUFlags::WRITE));
    assert!(flags_of(1).contains(MMUFlags::WRITE));
}

/// A `protect` that reaches into a child VMAR is cut down to the part of the
/// child the caller asked for. Both ends matter and they are cut by different
/// expressions: the start by `addr.max(child.addr())` and the end by
/// `end_addr.min(child.end_addr())`. A clamp that takes the other extreme
/// makes the call protect the child's pages OUTSIDE the range -- the vDSO and
/// the main binary live in sibling sub-VMARs, so that is a permission change
/// in a segment the process never named.
#[test]
fn protect_that_overlaps_a_child_vmar_changes_only_the_pages_in_range() {
    // Root: one page of its own, then a four-page child.
    let root = VmAddressRegion::new_root();
    let own = anon_vmo(1);
    root.map_at(0, own, 0, PAGE_SIZE, MMUFlags::READ).unwrap();
    let base = root.addr();
    let child = root
        .allocate_at(PAGE_SIZE, 4 * PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
        .unwrap();
    let vmo = anon_vmo(4);
    child
        .map_at(0, vmo, 0, 4 * PAGE_SIZE, MMUFlags::READ)
        .unwrap();

    let page = |n: usize| base + n * PAGE_SIZE;
    let writable = |n: usize| {
        root.find_mapping(page(n))
            .unwrap()
            .get_flags(page(n))
            .unwrap()
            .contains(MMUFlags::WRITE)
    };
    for n in 0..5 {
        assert!(!writable(n), "page {} starts read-only", n);
    }

    // Pages 2 and 3: the root's own page 0 and the child's first page (1) stay
    // out, and so does the child's last page (4).
    root.protect(page(2), 2 * PAGE_SIZE, rw()).unwrap();
    assert!(!writable(0), "the root's own page was not in the range");
    assert!(
        !writable(1),
        "the child's first page is BEFORE the range: the start was not clamped to it",
    );
    assert!(writable(2), "page 2 was in the range");
    assert!(writable(3), "page 3 was in the range");
    assert!(
        !writable(4),
        "the child's last page is AFTER the range: the end was not clamped to it",
    );
}

/// `madv_dontneed` takes an address, not a page: an unaligned address is
/// refused outright rather than rounded, because rounding either way discards
/// a page the caller did not name. musl's `free` passes the pointer it was
/// given, so a round-down here loses the bytes that live before it.
#[test]
fn dontneed_with_an_unaligned_address_discards_nothing() {
    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = anon_vmo(3);
    vmar.map_at(0, vmo.clone(), 0, 3 * PAGE_SIZE, rw()).unwrap();
    let base = vmar.addr();

    vmar.madv_dontneed(base + 1, PAGE_SIZE);
    for page in 0..3 {
        assert_eq!(
            vmo.test_read(page),
            page as u8 + 1,
            "an unaligned DONTNEED discarded page {}",
            page,
        );
    }
    // The aligned call at the same page does discard, so the pages above were
    // kept by the alignment check and not because DONTNEED does nothing here.
    vmar.madv_dontneed(base, PAGE_SIZE);
    assert_eq!(vmo.test_read(0), 0, "the aligned DONTNEED did nothing");
}

/// A zero-length `madv_dontneed` is a no-op, the way `madvise(p, 0, …)` is.
#[test]
fn dontneed_of_no_bytes_discards_nothing() {
    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = anon_vmo(2);
    vmar.map_at(0, vmo.clone(), 0, 2 * PAGE_SIZE, rw()).unwrap();
    let base = vmar.addr();

    vmar.madv_dontneed(base, 0);
    assert_eq!(
        vmo.test_read(0),
        1,
        "a zero-length DONTNEED discarded a page"
    );
    assert_eq!(vmo.test_read(1), 2);
}

/// DONTNEED reaches the mappings of a child VMAR, and only the pages of the
/// child that the range covers. The clamp has the same two ends as
/// `protect`'s, and here the wrong extreme gives the page back to the
/// allocator while the process still has it mapped: the next read is somebody
/// else's data.
#[test]
fn dontneed_in_a_child_vmar_discards_the_pages_in_range_and_no_others() {
    let (root, _child, base, vmo) = root_with_child(1, 4);
    let page = |n: usize| base + n * PAGE_SIZE;

    // The child covers root pages 1..5, its own pages 0..4. Ask for root
    // pages 2 and 3, which are the child's pages 1 and 2.
    root.madv_dontneed(page(2), 2 * PAGE_SIZE);
    assert_eq!(
        vmo.test_read(0),
        1,
        "the child's first page is before the range",
    );
    assert_eq!(vmo.test_read(1), 0, "the child's page 1 was in the range");
    assert_eq!(vmo.test_read(2), 0, "the child's page 2 was in the range");
    assert_eq!(
        vmo.test_read(3),
        4,
        "the child's last page is after the range",
    );
    assert!(vmo.committed_paddr(1).is_none(), "page 1 kept its frame");
    assert!(vmo.committed_paddr(2).is_none(), "page 2 kept its frame");
    assert!(
        vmo.committed_paddr(0).is_some(),
        "the page before the range lost its frame",
    );
}

/// And a range that stops exactly where a child begins -- or starts exactly
/// where it ends -- does not reach it, nor does one that stops short of a
/// child further up the space.
///
/// Only the `&&` of that filter is measurable, and this test measures it: a
/// child the range does not reach gets a span whose end is below its start.
/// Loosening either comparison alone (`end_addr() > addr` to `>=`,
/// `addr() < end` to `<=`) is an EQUIVALENT mutant and no test can kill it,
/// because the clamp below the filter absorbs it: a child that touches the
/// range at exactly one address is clamped to `cb == ce`, and
/// `madv_dontneed(cb, 0)` returns on its own zero-length guard. The
/// comparisons are strict because the filter is what says which children the
/// range overlaps, not because a looser one would be observable here.
#[test]
fn dontneed_adjacent_to_a_child_vmar_does_not_reach_it() {
    // Root page 0 of its own, child over pages 1..3, root page 3 of its own.
    let root = VmAddressRegion::new_root_zircon();
    let before = anon_vmo(1);
    let after = anon_vmo(1);
    root.map_at(0, before.clone(), 0, PAGE_SIZE, rw()).unwrap();
    let base = root.addr();
    let child = root
        .allocate_at(PAGE_SIZE, 2 * PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
        .unwrap();
    let inside = anon_vmo(2);
    child
        .map_at(0, inside.clone(), 0, 2 * PAGE_SIZE, rw())
        .unwrap();
    root.map_at(3 * PAGE_SIZE, after.clone(), 0, PAGE_SIZE, rw())
        .unwrap();
    // And a second child with a whole page of gap before it, which no range
    // below ever touches: a filter that keeps a child the range ends before
    // would hand it a backwards span.
    let far = root
        .allocate_at(
            5 * PAGE_SIZE,
            2 * PAGE_SIZE,
            VmarFlags::CAN_MAP_RXW,
            PAGE_SIZE,
        )
        .unwrap();
    let far_vmo = anon_vmo(2);
    far.map_at(0, far_vmo.clone(), 0, 2 * PAGE_SIZE, rw())
        .unwrap();
    let page = |n: usize| base + n * PAGE_SIZE;

    // Up to the child's first byte, and from its last byte on.
    root.madv_dontneed(page(0), PAGE_SIZE);
    root.madv_dontneed(page(3), PAGE_SIZE);
    assert_eq!(before.test_read(0), 0, "the page before was not discarded");
    assert_eq!(after.test_read(0), 0, "the page after was not discarded");
    assert_eq!(
        inside.test_read(0),
        1,
        "a range ending where the child begins reached into it",
    );
    assert_eq!(
        inside.test_read(1),
        2,
        "a range starting where the child ends reached into it",
    );
    assert_eq!(far_vmo.test_read(0), 1, "the far child was reached");
    assert_eq!(far_vmo.test_read(1), 2, "the far child was reached");
}

/// A child VMAR of `pages` pages at `at_page`, with one mapping of its own
/// filling it.
fn child_at(root: &Arc<VmAddressRegion>, at_page: usize, pages: usize) -> Arc<VmAddressRegion> {
    let child = root
        .allocate_at(
            at_page * PAGE_SIZE,
            pages * PAGE_SIZE,
            VmarFlags::CAN_MAP_RXW,
            PAGE_SIZE,
        )
        .expect("child VMAR");
    child
        .map_at(0, anon_vmo(pages), 0, pages * PAGE_SIZE, rw())
        .expect("mapping inside the child");
    child
}

/// An `mprotect` that begins inside one sub-region and ends inside the next
/// (a PIE's segments and the vDSO land exactly like this) is covered by the
/// two of them: each one covers the part of the range it reaches, and a
/// sub-region the range does not touch covers nothing at all.
///
/// Counting a whole sub-region for a range that only dips into it says the
/// range is covered twice over, and the call that would have changed the
/// permissions answers `NOT_FOUND` instead. Counting a sub-region the range
/// never reaches subtracts an address below the range from one above it.
#[test]
fn a_protect_counts_each_sub_region_for_the_part_of_the_range_it_reaches() {
    let root = VmAddressRegion::new_root();
    let base = root.addr();
    // One that ends where the range begins, the two the range dips into, and
    // one well above it.
    child_at(&root, 0, 2);
    child_at(&root, 2, 2);
    child_at(&root, 4, 2);
    child_at(&root, 7, 2);
    // From the middle of the second sub-region to the middle of the third.
    root.protect(base + 3 * PAGE_SIZE, 2 * PAGE_SIZE, rw())
        .expect("the range is covered by the two sub-regions it reaches");
    // And the range that reaches past every sub-region is not covered: the
    // sum is the whole check, so it answers for itself.
    assert_eq!(
        root.protect(base + 5 * PAGE_SIZE, 3 * PAGE_SIZE, rw())
            .err(),
        Some(ZxError::NOT_FOUND),
        "the page between the sub-regions was counted as covered"
    );
}
