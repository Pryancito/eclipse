//! The bottom-up search starts where the last one ended, and still finds
//! every hole first-fit would.

use super::*;

const FLOOR: usize = 0x1_0000;

/// A Linux-like address space: something at the very top (the stack), so a
/// mapping with no address can never go above the highest one.
fn space() -> Arc<VmAddressRegion> {
    let root = VmAddressRegion::new_root();
    let top = root.end_addr() - root.addr() - 16 * PAGE_SIZE;
    map(&root, Some(top), 16 * PAGE_SIZE);
    root
}

fn map(vmar: &Arc<VmAddressRegion>, at: Option<usize>, len: usize) -> usize {
    vmar.map_ext_within(
        at,
        VmObject::new_paged(len / PAGE_SIZE),
        0,
        len,
        MMUFlags::RXW | MMUFlags::USER,
        MMUFlags::READ | MMUFlags::USER,
        false,
        false,
        false,
        FLOOR,
        usize::MAX,
    )
    .expect("mapped")
}

fn one(vmar: &Arc<VmAddressRegion>) -> usize {
    map(vmar, None, PAGE_SIZE)
}

#[test]
fn mappings_with_no_address_still_pack_from_the_floor() {
    let root = space();
    let first = one(&root);
    assert_eq!(first, root.addr() + FLOOR);
    for k in 1..64 {
        assert_eq!(one(&root), first + k * PAGE_SIZE, "not packed");
    }
}

/// The hole a `munmap` leaves below where the last search ended is found
/// again.
#[test]
fn a_hole_left_below_the_hint_is_reused() {
    let root = space();
    let first = one(&root);
    for _ in 0..16 {
        one(&root);
    }
    root.unmap(first + 3 * PAGE_SIZE, PAGE_SIZE).unwrap();
    assert_eq!(one(&root), first + 3 * PAGE_SIZE, "the hole was skipped");
    assert_eq!(one(&root), first + 17 * PAGE_SIZE, "packing went on");
}

/// A search for more than a hole walks past it; a later search that fits
/// it starts from the floor again and takes it, as first-fit would.
#[test]
fn a_hole_too_small_for_one_search_is_found_by_a_smaller_one() {
    let root = space();
    let first = one(&root);
    for _ in 0..8 {
        one(&root);
    }
    root.unmap(first + 2 * PAGE_SIZE, PAGE_SIZE).unwrap();
    let big = map(&root, None, 4 * PAGE_SIZE);
    assert_eq!(big, first + 9 * PAGE_SIZE, "the big one fits only above");
    assert_eq!(one(&root), first + 2 * PAGE_SIZE, "the small hole was lost");
}

/// A sub-region destroyed leaves a hole the search finds again.
#[test]
fn a_destroyed_child_leaves_a_hole_that_is_found() {
    let root = space();
    let first = one(&root);
    let child = root
        .allocate_at(
            first + PAGE_SIZE - root.addr(),
            4 * PAGE_SIZE,
            VmarFlags::CAN_MAP_RXW,
            PAGE_SIZE,
        )
        .expect("child");
    for _ in 0..4 {
        one(&root);
    }
    child.destroy().unwrap();
    assert_eq!(one(&root), first + PAGE_SIZE, "the child's place was lost");
}

/// `execve` empties the address space: the search starts over at the floor.
#[test]
fn a_cleared_space_packs_from_the_floor_again() {
    let root = space();
    for _ in 0..8 {
        one(&root);
    }
    root.clear().unwrap();
    assert_eq!(one(&root), root.addr() + FLOOR);
}
