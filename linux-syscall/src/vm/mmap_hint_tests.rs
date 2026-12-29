//! An `mmap` without `MAP_FIXED` names the address its caller would like,
//! and Linux gives it that address whenever the range is free. libcuda
//! reserves its address space that way and keeps the reservation only if
//! it landed exactly where it asked: anywhere else, it unmaps it and
//! `cuInit` fails with CUDA_ERROR_OUT_OF_MEMORY.

use super::{mmap_hint, mmap_offset, Placement, MMAP_MIN_ADDR, PAGE_SIZE};
use alloc::sync::Arc;
use zircon_object::vm::{MMUFlags, VmAddressRegion, VmObject};

/// Maps `pages` pages of `vmar` at `base`, an offset into it, and returns
/// where they went.
fn map(vmar: &VmAddressRegion, base: Option<usize>, pages: usize) -> usize {
    vmar.map_ext_min(
        base,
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
    .unwrap()
}

/// A root VMAR with `pages` pages mapped at `base`, and their address.
/// Every caller passes a `base` of its own, for the reason
/// `mm_walk_tests::mapped` gives.
fn mapped(base: usize, pages: usize) -> (Arc<VmAddressRegion>, usize) {
    assert!(base >= 0x100_0000 && base.is_multiple_of(PAGE_SIZE));
    let vmar = VmAddressRegion::new_root();
    let addr = map(&vmar, Some(base), pages);
    assert_eq!(addr, vmar.addr() + base);
    (vmar, addr)
}

#[test]
fn zero_is_no_hint_and_so_is_anything_in_the_first_page() {
    assert_eq!(mmap_hint(0), None);
    assert_eq!(mmap_hint(PAGE_SIZE - 1), None);
}

#[test]
fn a_hint_is_rounded_down_to_its_page() {
    assert_eq!(mmap_hint(0x2000_0000), Some(0x2000_0000));
    assert_eq!(mmap_hint(0x2000_0123), Some(0x2000_0000));
}

/// `round_hint_to_min`: a low hint is not dropped, it is moved up to the
/// lowest address a mapping may have.
#[test]
fn a_hint_below_mmap_min_addr_is_raised_to_it() {
    assert_eq!(mmap_hint(PAGE_SIZE), Some(MMAP_MIN_ADDR));
    assert_eq!(mmap_hint(MMAP_MIN_ADDR - 1), Some(MMAP_MIN_ADDR));
    assert_eq!(mmap_hint(MMAP_MIN_ADDR), Some(MMAP_MIN_ADDR));
}

#[test]
fn a_free_hint_is_where_the_mapping_goes() {
    let (vmar, addr) = mapped(0x2000_0000, 1);
    let hint = addr + 4 * PAGE_SIZE;
    let at = mmap_offset(Placement::Hint, hint, 2 * PAGE_SIZE, &vmar, usize::MAX);
    assert_eq!(at, Some(hint - vmar.addr()));
    assert_eq!(
        mmap_offset(
            Placement::Hint,
            hint + 0x123,
            2 * PAGE_SIZE,
            &vmar,
            usize::MAX
        ),
        at,
        "an unaligned hint names the page it falls in"
    );
    assert_eq!(map(&vmar, at, 2), hint, "and the mapping lands there");
}

/// The VMAR, left to choose, puts a mapping just above the highest one,
/// which is not where libcuda asked: this is the behaviour that failed
/// `cuInit`.
#[test]
fn a_free_hint_is_not_where_the_vmar_would_have_put_it() {
    let (vmar, addr) = mapped(0x2100_0000, 1);
    let hint = addr + 0x10_0000;
    assert_ne!(map(&vmar, None, 1), hint);
    let at = mmap_offset(Placement::Hint, hint, PAGE_SIZE, &vmar, usize::MAX);
    assert_eq!(map(&vmar, at, 1), hint);
}

#[test]
fn a_taken_hint_leaves_the_choice_to_the_vmar() {
    let (vmar, addr) = mapped(0x2200_0000, 4);
    let hint = |at: usize, pages: usize| {
        mmap_offset(Placement::Hint, at, pages * PAGE_SIZE, &vmar, usize::MAX)
    };
    assert_eq!(hint(addr, 1), None, "on the mapping");
    assert_eq!(hint(addr + 3 * PAGE_SIZE, 2), None, "running off its end");
    assert_eq!(hint(addr - PAGE_SIZE, 2), None, "running into its start");
    assert_eq!(
        hint(addr - PAGE_SIZE, 1),
        Some(addr - PAGE_SIZE - vmar.addr()),
        "the page just below it is free"
    );
    assert_eq!(
        hint(addr + 4 * PAGE_SIZE, 1),
        Some(addr + 4 * PAGE_SIZE - vmar.addr()),
        "and so is the page just above it"
    );
}

/// A hint the caller's own address space cannot hold is dropped, exactly
/// like one that is outside the VMAR or already taken: the VMAR chooses.
/// The ceiling is what a 32-bit process gets (`Syscall::task_max`), and
/// the point of the test is that it drops the hint rather than refusing
/// the call -- a hint is a suggestion, and the free-range test below it
/// would have said yes.
#[test]
fn a_hint_above_the_callers_own_ceiling_is_dropped_too() {
    let (vmar, _) = mapped(0x2300_0000, 1);
    let ceiling = 0x4000_0000;
    assert_eq!(
        mmap_offset(Placement::Hint, ceiling, PAGE_SIZE, &vmar, ceiling),
        None,
        "a hint at the ceiling was taken"
    );
    assert_eq!(
        mmap_offset(
            Placement::Hint,
            ceiling - PAGE_SIZE,
            2 * PAGE_SIZE,
            &vmar,
            ceiling
        ),
        None,
        "a hint straddling the ceiling was taken"
    );
    assert_eq!(
        mmap_offset(
            Placement::Hint,
            ceiling - PAGE_SIZE,
            PAGE_SIZE,
            &vmar,
            ceiling
        ),
        Some(ceiling - PAGE_SIZE - vmar.addr()),
        "the hint ending exactly at the ceiling was dropped"
    );
    // And a FIXED placement is not a suggestion: it keeps its address,
    // and `map_ext_within` is what refuses it with ENOMEM.
    assert_eq!(
        mmap_offset(Placement::Fixed, ceiling, PAGE_SIZE, &vmar, ceiling),
        Some(ceiling - vmar.addr())
    );
}

/// libcuda probes for a 57-bit address space with a hint at 2^48, and on a
/// 4-level machine takes whatever it is given instead.
#[test]
fn a_hint_outside_the_address_space_leaves_the_choice_to_the_vmar() {
    let (vmar, _) = mapped(0x2300_0000, 1);
    let end = vmar.end_addr();
    assert_eq!(
        mmap_offset(Placement::Hint, end, PAGE_SIZE, &vmar, usize::MAX),
        None
    );
    assert_eq!(
        mmap_offset(
            Placement::Hint,
            end - PAGE_SIZE,
            2 * PAGE_SIZE,
            &vmar,
            usize::MAX
        ),
        None,
        "a range that starts inside and ends past the end"
    );
    assert_eq!(
        mmap_offset(Placement::Hint, 1 << 48, PAGE_SIZE, &vmar, usize::MAX),
        None
    );
}

/// The answer is an offset into the VMAR, not an address. The two are the
/// same number in a Linux address space, which starts at zero, and not in
/// a Zircon one.
#[test]
fn the_answer_is_an_offset_into_the_vmar() {
    let vmar = VmAddressRegion::new_root_zircon();
    assert_ne!(vmar.addr(), 0);
    let hint = vmar.addr() + 0x2500_0000;
    let at = mmap_offset(Placement::Hint, hint, PAGE_SIZE, &vmar, usize::MAX);
    assert_eq!(at, Some(0x2500_0000));
    assert_eq!(map(&vmar, at, 1), hint);
    assert_eq!(
        mmap_offset(Placement::Fixed, hint, PAGE_SIZE, &vmar, usize::MAX),
        at
    );
}

/// `MAP_FIXED` replaces what is there, and `MAP_FIXED_NOREPLACE` has
/// already been refused with `EEXIST` by the time the offset is asked
/// for, so neither looks at whether the range is free.
#[test]
fn a_fixed_placement_is_taken_even_over_a_mapping() {
    let (vmar, addr) = mapped(0x2400_0000, 2);
    for placement in [Placement::Fixed, Placement::FixedNoReplace] {
        assert_eq!(
            mmap_offset(placement, addr, PAGE_SIZE, &vmar, usize::MAX),
            Some(addr - vmar.addr()),
            "{placement:?}"
        );
    }
}
