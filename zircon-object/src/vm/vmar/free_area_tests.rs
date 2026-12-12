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

/// Pages in the region the randomized test plays in: small, so a brute-force
/// first-fit over every page is cheap.
const ARENA_PAGES: usize = 192;

/// A tiny deterministic PRNG (xorshift), so a failure replays.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// The first `len`-byte hole of `arena` at or above its start, page by page:
/// what first-fit answers with no hint at all.
fn first_fit(arena: &Arc<VmAddressRegion>, len: usize) -> Option<usize> {
    (0..ARENA_PAGES)
        .map(|p| arena.addr() + p * PAGE_SIZE)
        .find(|&a| arena.range_is_free(a, len))
}

fn arena_map(arena: &Arc<VmAddressRegion>, len: usize) -> Option<usize> {
    arena
        .map_ext_within(
            None,
            VmObject::new_paged(len / PAGE_SIZE),
            0,
            len,
            MMUFlags::RXW | MMUFlags::USER,
            MMUFlags::READ | MMUFlags::USER,
            false,
            false,
            false,
            0,
            usize::MAX,
        )
        .ok()
}

/// Random maps, partial and whole unmaps, sub-regions made and destroyed and
/// mremaps, against a brute-force model: every mapping with no address must
/// land where first-fit from the floor puts it. A hint that rules out a hole
/// that is there places it higher (or fails with room to spare); one that
/// claims room that is not there would overlap, which `test_map` catches.
#[test]
fn the_hint_agrees_with_first_fit_under_random_churn() {
    for seed in 1..=24u64 {
        let root = VmAddressRegion::new_root();
        let arena = root
            .allocate(
                None,
                ARENA_PAGES * PAGE_SIZE,
                VmarFlags::CAN_MAP_RXW | VmarFlags::CAN_MAP_SPECIFIC,
                PAGE_SIZE,
            )
            .expect("arena");
        // Something at the very top, as a Linux stack: no search can take the
        // fast path above the highest mapping, every one is first-fit.
        let top = (ARENA_PAGES - 1) * PAGE_SIZE;
        arena
            .map_ext_within(
                Some(top),
                VmObject::new_paged(1),
                0,
                PAGE_SIZE,
                MMUFlags::RXW | MMUFlags::USER,
                MMUFlags::READ | MMUFlags::USER,
                false,
                false,
                false,
                0,
                usize::MAX,
            )
            .expect("top");
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut children: Vec<Arc<VmAddressRegion>> = Vec::new();
        for step in 0..1500 {
            let usable = (ARENA_PAGES - 1) * PAGE_SIZE;
            match rng.below(10) {
                0..=3 => {
                    let len = (1 + rng.below(6)) * PAGE_SIZE;
                    let want = first_fit(&arena, len);
                    let got = arena_map(&arena, len);
                    assert_eq!(got, want, "seed {seed} step {step}: map of {len:#x}");
                }
                4..=6 => {
                    let at = rng.below(ARENA_PAGES - 1) * PAGE_SIZE;
                    let len = (1 + rng.below(4)) * PAGE_SIZE;
                    if at + len <= usable {
                        let _ = arena.unmap(arena.addr() + at, len);
                    }
                }
                7 => {
                    let len = (1 + rng.below(4)) * PAGE_SIZE;
                    if let Ok(ch) = arena.allocate(None, len, VmarFlags::CAN_MAP_RXW, PAGE_SIZE) {
                        children.push(ch);
                    }
                }
                8 => {
                    if !children.is_empty() {
                        let ch = children.swap_remove(rng.below(children.len()));
                        let _ = ch.destroy();
                    }
                }
                _ => {
                    let rows = arena.mappings_dump();
                    let rows: Vec<_> = rows
                        .iter()
                        .filter(|r| r.end <= arena.addr() + usable)
                        .collect();
                    if !rows.is_empty() {
                        let r = rows[rng.below(rows.len())];
                        let old = r.end - r.start;
                        let new_len = (1 + rng.below(6)) * PAGE_SIZE;
                        let _ = arena.remap(r.start, old, new_len, true, None);
                    }
                }
            }
        }
    }
}

/// A search that jumps two sub-regions at once walks past the hole between
/// them, and the hint must count it: a later search that fits only that
/// hole has to start below it.
#[test]
fn a_hole_between_two_children_jumped_at_once_is_found() {
    let root = VmAddressRegion::new_root();
    let arena = root
        .allocate(
            None,
            32 * PAGE_SIZE,
            VmarFlags::CAN_MAP_RXW | VmarFlags::CAN_MAP_SPECIFIC,
            PAGE_SIZE,
        )
        .expect("arena");
    let at = |page: usize, pages: usize| {
        arena
            .map_ext_within(
                Some(page * PAGE_SIZE),
                VmObject::new_paged(pages),
                0,
                pages * PAGE_SIZE,
                MMUFlags::RXW | MMUFlags::USER,
                MMUFlags::READ | MMUFlags::USER,
                false,
                false,
                false,
                0,
                usize::MAX,
            )
            .expect("placed")
    };
    // [0] mapped, [1] child, [2] free, [3] child, [4, 20) mapped, [31] top.
    at(0, 1);
    let _a = arena.allocate_at(PAGE_SIZE, PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE);
    let _b = arena.allocate_at(3 * PAGE_SIZE, PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE);
    at(4, 16);
    at(31, 1);
    let big = arena_map(&arena, 3 * PAGE_SIZE).expect("big");
    assert_eq!(big, arena.addr() + 20 * PAGE_SIZE);
    let small = arena_map(&arena, PAGE_SIZE).expect("small");
    assert_eq!(
        small,
        arena.addr() + 2 * PAGE_SIZE,
        "the hole between the children was lost"
    );
}

/// A `munmap` that frees the range just above a hole joins the two: the
/// search after it must see the whole joined hole, not only its upper part.
#[test]
fn a_hole_joined_to_one_below_it_is_found_whole() {
    let root = space();
    let first = one(&root);
    for _ in 0..9 {
        one(&root);
    }
    root.unmap(first + 2 * PAGE_SIZE, PAGE_SIZE).unwrap();
    // Walks past the one-page hole and remembers it.
    assert_eq!(map(&root, None, 4 * PAGE_SIZE), first + 10 * PAGE_SIZE);
    // Joins page 3 to the hole at page 2: two pages free from page 2.
    root.unmap(first + 3 * PAGE_SIZE, PAGE_SIZE).unwrap();
    assert_eq!(
        map(&root, None, 2 * PAGE_SIZE),
        first + 2 * PAGE_SIZE,
        "the joined hole was measured from its middle"
    );
}
