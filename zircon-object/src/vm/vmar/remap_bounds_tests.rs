//! Where `mremap` stops: the lengths it refuses, the no-op, the exact top of
//! what the caller may address, and which object backs the pages it grew
//! into.
//!
//! `ceiling_tests.rs` measures what happens PAST the ceiling. Everything here
//! is the address or the length that lands exactly ON a bound, which is the
//! side no test named: a mapping that ends exactly where the caller's reach
//! ends is the common case for a program that grew its heap to the top, not
//! an edge one.
//!
//! In a file of its own because `vmar.rs` sits at its size ceiling.
use super::*;

const RW: MMUFlags = MMUFlags::from_bits_truncate(
    MMUFlags::READ.bits() | MMUFlags::WRITE.bits() | MMUFlags::USER.bits(),
);

/// A child VMAR of `len` bytes, which gives these tests an address space
/// whose END is a number they can reach: the root's is the whole user space.
fn a_region(len: usize) -> Arc<VmAddressRegion> {
    let root = VmAddressRegion::new_root();
    root.allocate_at(0x1_0000, len, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
        .expect("child region")
}

/// `pages` pages of a fresh object mapped at `at` (an offset into `vmar`).
fn mapped(vmar: &Arc<VmAddressRegion>, at: usize, pages: usize) -> VirtAddr {
    let vmo = VmObject::new_paged(pages);
    vmar.map_at(at, vmo, 0, pages * PAGE_SIZE, RW).unwrap()
}

/// Each of the five lengths and addresses `mremap` refuses outright, one at a
/// time so that each is the only thing wrong with the call. A new length that
/// is not a whole number of pages is among them: the mapping's length is
/// counted in pages everywhere below, and one that is not would leave a
/// mapping whose flag vector and whose size disagree.
#[test]
fn every_misaligned_or_empty_length_is_invalid_args() {
    let vmar = a_region(0x10000);
    let at = mapped(&vmar, 0x2000, 2);
    let call = |old_addr, old_len, new_len| {
        vmar.remap_within(old_addr, old_len, new_len, false, None, 0, usize::MAX)
    };
    for (what, r) in [
        (
            "an unaligned old address",
            call(at + 1, 2 * PAGE_SIZE, 2 * PAGE_SIZE),
        ),
        (
            "an unaligned old length",
            call(at, 2 * PAGE_SIZE + 1, 2 * PAGE_SIZE),
        ),
        (
            "an unaligned new length",
            call(at, 2 * PAGE_SIZE, 2 * PAGE_SIZE + 1),
        ),
        ("a zero old length", call(at, 0, 2 * PAGE_SIZE)),
        ("a zero new length", call(at, 2 * PAGE_SIZE, 0)),
    ] {
        assert_eq!(r, Err(ZxError::INVALID_ARGS), "{} was accepted", what);
    }
    // And the call with none of those wrong goes through, so each refusal
    // above is the one thing that test changed.
    assert_eq!(call(at, 2 * PAGE_SIZE, 2 * PAGE_SIZE), Ok(at));
}

/// A `mremap` to the length it already has moves nothing, frees nothing and
/// answers the address it was given. Linux does the same, and musl's
/// `realloc` leans on it: the shrink branch has to take the equal case, or
/// the call falls into the grow path and asks the address space for room it
/// does not need.
#[test]
fn a_remap_to_the_length_it_already_has_changes_nothing() {
    let vmar = a_region(0x10000);
    let at = mapped(&vmar, 0x2000, 2);
    let before = vmar.map_count();

    assert_eq!(
        vmar.remap_within(at, 2 * PAGE_SIZE, 2 * PAGE_SIZE, false, None, 0, usize::MAX),
        Ok(at),
    );
    assert_eq!(vmar.map_count(), before, "the mapping was split or moved");
    assert!(
        vmar.range_is_mapped(at, 2 * PAGE_SIZE),
        "a no-op mremap unmapped part of its own mapping",
    );
    assert_eq!(
        vmar.find_mapping(at).unwrap().end_addr(),
        at + 2 * PAGE_SIZE,
        "the mapping changed length",
    );

    // And the same for a no-op over only PART of a mapping, which is the case
    // that tells the shrink branch from the grow one: the grow branch can
    // only grow the tail of a mapping, so a prefix would fall through it and
    // out to the move path, and `realloc` would be handed a new address for a
    // block it asked to keep.
    let three = mapped(&vmar, 0x6000, 3);
    assert_eq!(
        vmar.remap_within(three, PAGE_SIZE, PAGE_SIZE, true, None, 0, usize::MAX),
        Ok(three),
        "a no-op mremap of a mapping's first page moved it",
    );
    assert_eq!(
        vmar.find_mapping(three).unwrap().end_addr(),
        three + 3 * PAGE_SIZE,
        "the rest of the mapping went with it",
    );
}

/// `MREMAP_FIXED` that shrinks moves fewer pages than the old range had, and
/// the per-page protection of the pages that are left moves with them. The
/// padding is counted from the window, so with a window SMALLER than the old
/// range there is nothing to pad: a subtraction that wraps there asks for a
/// flag vector of about `usize::MAX` pages.
#[test]
fn a_fixed_remap_that_shrinks_moves_only_the_pages_that_are_left() {
    let vmar = a_region(0x10000);
    let base = vmar.addr();
    let at = mapped(&vmar, 0x2000, 3);
    // The first page read-only, so the move has something to carry.
    let ro = MMUFlags::from_bits_truncate(MMUFlags::READ.bits() | MMUFlags::USER.bits());
    vmar.protect(at, PAGE_SIZE, ro).unwrap();

    let target = base + 0x8000;
    assert_eq!(
        vmar.remap_within(
            at,
            3 * PAGE_SIZE,
            PAGE_SIZE,
            true,
            Some(target),
            0,
            usize::MAX
        ),
        Ok(target),
    );
    let moved = vmar.find_mapping(target).expect("the moved page");
    assert_eq!(
        moved.end_addr(),
        target + PAGE_SIZE,
        "it kept its old length"
    );
    assert!(
        !moved.get_flags(target).unwrap().contains(MMUFlags::WRITE),
        "the page's protection did not move with it",
    );
    assert!(
        !vmar.range_is_mapped(at, PAGE_SIZE),
        "the old range is still mapped",
    );
    // The invariant `dump_near` audits: the per-page flag vector is per PAGE,
    // so it has exactly as many entries as the mapping has pages. The vector
    // is run-length encoded, so padding it by a wrapped count costs nothing
    // and shows up here rather than as an allocation that fails.
    {
        let inner = moved.inner.lock();
        assert_eq!(
            inner.flags.len(),
            pages(inner.size),
            "the flag vector no longer matches the mapping's length",
        );
    }
}

/// A fixed target is cleared of MAPPINGS first, like `MAP_FIXED`, but a child
/// region is not a mapping and is not cleared: the move is refused instead of
/// landing on top of one. The refusal comes from the clearing itself (a range
/// that overlaps a sub-region is not a range this VMAR may unmap), which is
/// why `INVALID_ARGS` and not the `NO_MEMORY` of a target that is merely
/// occupied.
#[test]
fn a_fixed_target_over_a_child_region_is_refused() {
    let root = VmAddressRegion::new_root();
    let vmar = root
        .allocate_at(0x1_0000, 0x10000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
        .unwrap();
    let base = vmar.addr();
    let at = mapped(&vmar, 0x2000, 1);
    let _grandchild = vmar
        .allocate_at(0x8000, 0x2000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
        .expect("grandchild region");

    assert_eq!(
        vmar.remap_within(
            at,
            PAGE_SIZE,
            PAGE_SIZE,
            true,
            Some(base + 0x8000),
            0,
            usize::MAX
        ),
        Err(ZxError::INVALID_ARGS),
        "a fixed mremap landed on top of a sub-region",
    );
    // The mapping is where it was, so the refusal cost nothing.
    assert!(vmar.range_is_mapped(at, PAGE_SIZE));
}

/// Growing in place up to the LAST byte the caller may address is allowed.
/// Both bounds are inclusive -- the end of the region and the caller's
/// ceiling -- and a mapping stretched to exactly either of them is still
/// inside it.
#[test]
fn a_grow_in_place_may_end_on_the_last_byte_of_the_region_and_of_the_ceiling() {
    // Against the end of the region: one page, 0x2000 short of it.
    let vmar = a_region(0x10000);
    let at = mapped(&vmar, 0x10000 - 0x2000, 1);
    assert_eq!(
        vmar.remap_within(at, PAGE_SIZE, 0x2000, false, None, 0, usize::MAX),
        Ok(at),
        "a grow that ends exactly at the end of the region was refused",
    );
    assert!(vmar.range_is_mapped(at, 0x2000));

    // Against the caller's ceiling, with room in the region above it: the
    // ceiling is an offset, so the mapping may end exactly at it.
    let ceil = 0x8000;
    let other = a_region(0x10000);
    let low = mapped(&other, ceil - 0x2000, 1);
    assert_eq!(
        other.remap_within(low, PAGE_SIZE, 0x2000, false, None, 0, ceil),
        Ok(low),
        "a grow that ends exactly at the ceiling was refused",
    );
    // And one page past it is refused, so what was allowed above is the
    // bound and not the absence of one.
    let high = mapped(&other, ceil, 1);
    assert_eq!(
        other.remap_within(high, PAGE_SIZE, 0x2000, false, None, 0, ceil),
        Err(ZxError::NO_MEMORY),
    );
}

/// `MREMAP_FIXED` may name the region's own first page, and may end on its
/// last byte: the target is checked against the region it is in, and both
/// ends of that check are inclusive.
#[test]
fn a_fixed_target_may_start_at_the_regions_first_page_and_end_at_its_last() {
    let len = 0x10000;
    let vmar = a_region(len);
    let base = vmar.addr();

    let at = mapped(&vmar, 0x8000, 1);
    assert_eq!(
        vmar.remap_within(at, PAGE_SIZE, PAGE_SIZE, true, Some(base), 0, usize::MAX),
        Ok(base),
        "a fixed target at the region's own start was refused",
    );

    let other = mapped(&vmar, 0x8000, 1);
    let last = base + len - PAGE_SIZE;
    assert_eq!(
        vmar.remap_within(other, PAGE_SIZE, PAGE_SIZE, true, Some(last), 0, usize::MAX),
        Ok(last),
        "a fixed target ending on the region's last byte was refused",
    );
    // One page further is outside the region.
    let third = mapped(&vmar, 0x8000, 1);
    assert_eq!(
        vmar.remap_within(
            third,
            PAGE_SIZE,
            PAGE_SIZE,
            true,
            Some(base + len),
            0,
            usize::MAX
        ),
        Err(ZxError::INVALID_ARGS),
    );
}

/// When the object behind a mapping already covers the pages the grow adds,
/// the mapping is STRETCHED over them, and what the program then reads there
/// is the object's own bytes -- a shared file mapping grown by one page shows
/// the file, as it does on Linux. A tail object instead would show zeros, and
/// writes to it would never reach the file.
///
/// The boundary is `vmo_window >= new_len`: the case that tells the two paths
/// apart is the object covering the new length EXACTLY.
#[test]
fn a_grow_the_object_already_covers_stretches_the_mapping_over_its_own_bytes() {
    let vmar = a_region(0x10000);
    // Three pages of object, one page of it mapped: the object covers the
    // grow to two pages exactly... and to three.
    let vmo = VmObject::new_paged(3);
    vmo.set_share_on_fork();
    for page in 0..3 {
        vmo.test_write(page, page as u8 + 1);
    }
    let at = vmar.map_at(0x2000, vmo.clone(), 0, PAGE_SIZE, RW).unwrap();

    assert_eq!(
        vmar.remap_within(at, PAGE_SIZE, 2 * PAGE_SIZE, false, None, 0, usize::MAX),
        Ok(at),
    );
    let grown = vmar.find_mapping(at + PAGE_SIZE).expect("the grown page");
    assert_eq!(
        grown.addr(),
        at,
        "the grown page went into a mapping of its own instead of stretching this one",
    );
    let (object, off, ..) = grown.vmo_span(at + PAGE_SIZE).unwrap();
    assert!(
        Arc::ptr_eq(&object, &vmo),
        "the grown page is backed by another object, so the file's bytes are not there",
    );
    assert_eq!(off, PAGE_SIZE, "and by the object's own second page");
}
