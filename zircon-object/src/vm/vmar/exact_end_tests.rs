//! The last byte of a region belongs to it. Three bounds say so, in three
//! different calls, and a mutant of each lived: a request that ends exactly
//! on the region's end is inside it ([`range_is_free`]), a request exactly as
//! long as the region fits in it, and such a request that is also above the
//! caller's ceiling is `NO_MEMORY` -- the ceiling's own errno -- and not the
//! `INVALID_ARGS` of a request that does not fit at all.
//!
//! The existing tests all measure the side PAST the end, where every one of
//! these answers the same whether the comparison is strict or not.
//!
//! [`range_is_free`]: VmAddressRegion::range_is_free
//!
//! In a file of its own because `vmar.rs` sits at its size ceiling.
use super::*;

const RW: MMUFlags = MMUFlags::from_bits_truncate(
    MMUFlags::READ.bits() | MMUFlags::WRITE.bits() | MMUFlags::USER.bits(),
);

const LEN: usize = 0x10000;

/// A child region of [`LEN`] bytes with nothing in it, which gives these
/// tests a region whose END is a number they can name.
fn a_region() -> Arc<VmAddressRegion> {
    let root = VmAddressRegion::new_root();
    root.allocate_at(0x1_0000, LEN, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
        .expect("child region")
}

/// The range that ends on the region's last byte is free, and a mapping may
/// be put there. One `>=` and the top page of every address space stops being
/// allocatable, which is where a `MAP_FIXED` stack guard goes.
#[test]
fn the_range_that_ends_on_the_regions_last_byte_is_free() {
    let vmar = a_region();
    let base = vmar.addr();
    let last = base + LEN - PAGE_SIZE;

    assert!(
        vmar.range_is_free(last, PAGE_SIZE),
        "the region's last page is not free",
    );
    assert!(
        !vmar.range_is_free(last, 2 * PAGE_SIZE),
        "a range that leaves the region was called free",
    );
    assert!(
        !vmar.range_is_free(base + LEN, PAGE_SIZE),
        "a range that starts past the region was called free",
    );
    // And it really can be had, so "free" is not a word with nothing behind
    // it.
    assert_eq!(
        vmar.map_at(LEN - PAGE_SIZE, VmObject::new_paged(1), 0, PAGE_SIZE, RW),
        Ok(last),
    );
    assert!(!vmar.range_is_free(last, PAGE_SIZE), "and then it is taken");
}

/// A kernel-chosen placement exactly as long as the region fits in it: the
/// region is what it is, and a mapping of all of it is a mapping of all of
/// it. A process whose whole address space is one mapping is what a static
/// binary's sub-VMAR looks like.
#[test]
fn a_placement_exactly_as_long_as_the_region_fits() {
    let vmar = a_region();
    assert_eq!(
        vmar.map(None, VmObject::new_paged(pages(LEN)), 0, LEN, RW),
        Ok(vmar.addr()),
    );
    // One page more than the region does not fit, so the fit above is the
    // length and not the absence of a check.
    let other = a_region();
    assert_eq!(
        other.map(
            None,
            VmObject::new_paged(pages(LEN) + 1),
            0,
            LEN + PAGE_SIZE,
            RW
        ),
        Err(ZxError::INVALID_ARGS),
    );
}

/// And a FIXED placement that fits in the region but not under the caller's
/// ceiling answers `NO_MEMORY`, which is Linux's `ENOMEM`, even when it ends
/// exactly on the region's last byte. The two errors are told apart by
/// whether the request would fit in the region at all, so the bound that
/// decides it is inclusive too: with a strict one the top page of a 32-bit
/// process's region answers `EINVAL` where Linux answers `ENOMEM`.
#[test]
fn a_fixed_placement_above_the_ceiling_but_inside_the_region_is_no_memory() {
    let ceiling = 0x8000;
    let vmar = a_region();

    for (what, offset, len) in [
        ("the region's last page", LEN - PAGE_SIZE, PAGE_SIZE),
        ("the page just above the ceiling", ceiling, PAGE_SIZE),
    ] {
        assert_eq!(
            vmar.map_ext_within(
                Some(offset),
                VmObject::new_paged(pages(len)),
                0,
                len,
                RW,
                RW,
                false,
                false,
                false,
                0,
                ceiling,
            ),
            Err(ZxError::NO_MEMORY),
            "{} answered something other than NO_MEMORY",
            what,
        );
    }

    // Ending exactly ON the ceiling is allowed, and a placement that does not
    // fit in the region at all is the other error.
    assert!(vmar
        .map_ext_within(
            Some(ceiling - PAGE_SIZE),
            VmObject::new_paged(1),
            0,
            PAGE_SIZE,
            RW,
            RW,
            false,
            false,
            false,
            0,
            ceiling,
        )
        .is_ok());
    assert_eq!(
        vmar.map_ext_within(
            Some(LEN),
            VmObject::new_paged(1),
            0,
            PAGE_SIZE,
            RW,
            RW,
            false,
            false,
            false,
            0,
            ceiling,
        ),
        Err(ZxError::INVALID_ARGS),
    );
}
