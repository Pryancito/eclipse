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

/// What the hint holds right now: the invariant the whole file keeps.
fn hint_of(vmar: &Arc<VmAddressRegion>) -> FreeHint {
    vmar.inner.lock().as_ref().unwrap().free_hint.get()
}

/// The fast path goes above the highest child as well as the highest mapping,
/// takes the last byte under the ceiling, and a child that ends exactly where
/// the candidate begins does not overlap it. Getting any of that wrong does
/// not overlap anything: it falls back to first-fit and lands in the packed
/// low space, which is what the fast path exists to stay out of.
#[test]
fn the_fast_path_goes_above_the_highest_child_and_may_end_on_the_ceiling() {
    let root = VmAddressRegion::new_root();
    // A mapping low down, a hole above it, and two sub-regions, the higher of
    // which ends where the candidate begins.
    map(&root, Some(0), PAGE_SIZE);
    for at in [3, 7] {
        root.allocate_at(
            at * PAGE_SIZE,
            2 * PAGE_SIZE,
            VmarFlags::CAN_MAP_RXW,
            PAGE_SIZE,
        )
        .expect("child");
    }
    let at = root
        .map_ext_within(
            None,
            VmObject::new_paged(1),
            0,
            PAGE_SIZE,
            MMUFlags::RXW | MMUFlags::USER,
            MMUFlags::READ | MMUFlags::USER,
            false,
            false,
            false,
            0,
            // Room for the candidate and not a byte more.
            10 * PAGE_SIZE,
        )
        .expect("mapped");
    assert_eq!(
        at,
        root.addr() + 9 * PAGE_SIZE,
        "not above the highest child, or the ceiling turned it away"
    );
}

/// Where a search may start, hint by hint. The invariant is the only reason
/// starting above a floor is sound, so each of its three conditions answers
/// for itself.
#[test]
fn a_search_starts_at_the_hint_only_when_the_hint_rules_out_everything_below() {
    let hint = FreeHint {
        floor: 0x1000,
        from: 0x9000,
        hole_below: 2 * PAGE_SIZE,
    };
    // The invariant covers this floor and no hole below `from` fits.
    assert_eq!(
        hint.start(0x1000, 3 * PAGE_SIZE),
        0x9000,
        "the hint was not used"
    );
    // A floor below the one the invariant was measured from says nothing
    // about the space between the two.
    assert_eq!(
        hint.start(0, 3 * PAGE_SIZE),
        0,
        "a floor the hint does not cover"
    );
    // A hole walked past is large enough for this one.
    assert_eq!(
        hint.start(0x1000, 2 * PAGE_SIZE),
        0x1000,
        "a hole that fits was skipped"
    );
    // A floor above where the last search ended: a search never begins below
    // the floor it was given.
    assert_eq!(
        hint.start(0x20000, 3 * PAGE_SIZE),
        0x20000,
        "started below the floor"
    );
    // An empty hint holds nothing at all.
    assert_eq!(FreeHint::default().start(0x1000, PAGE_SIZE), 0x1000);
}

/// A first-fit search leaves the hint where it ended and remembers the largest
/// hole it walked past: without both, the next search either walks the packed
/// space again or skips a hole that fits.
#[test]
fn a_search_that_walks_past_a_hole_records_it_and_where_it_ended() {
    let root = space();
    let first = one(&root);
    for _ in 1..8 {
        one(&root);
    }
    // A two-page hole in the middle of the packed run.
    root.unmap(first + 2 * PAGE_SIZE, 2 * PAGE_SIZE).unwrap();
    let at = root
        .map_ext_within(
            None,
            VmObject::new_paged(3),
            0,
            3 * PAGE_SIZE,
            MMUFlags::RXW | MMUFlags::USER,
            MMUFlags::READ | MMUFlags::USER,
            false,
            false,
            false,
            FLOOR,
            usize::MAX,
        )
        .expect("mapped");
    assert_eq!(
        at,
        first + 8 * PAGE_SIZE,
        "the hole was taken by a search too big for it"
    );
    assert_eq!(
        hint_of(&root),
        FreeHint {
            floor: root.addr() + FLOOR,
            from: first + 11 * PAGE_SIZE,
            hole_below: 2 * PAGE_SIZE,
        },
        "the search did not leave the hint where it ended"
    );
}

/// A hole opens where a mapping ended, with a sub-region further down: the
/// start goes to the end of the nearest occupied range below the hole, not to
/// the farthest one. Going further down than the hole needs is the walk of
/// the packed low space this file exists to avoid.
#[test]
fn an_unmap_moves_the_start_to_the_nearest_occupied_end_below_the_hole() {
    let root = space();
    let floor = root.addr() + FLOOR;
    root.allocate_at(FLOOR, 2 * PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
        .expect("child");
    map(&root, Some(FLOOR + 3 * PAGE_SIZE), PAGE_SIZE);
    map(&root, Some(FLOOR + 6 * PAGE_SIZE), PAGE_SIZE);
    let at = root
        .map_ext_within(
            None,
            VmObject::new_paged(4),
            0,
            4 * PAGE_SIZE,
            MMUFlags::RXW | MMUFlags::USER,
            MMUFlags::READ | MMUFlags::USER,
            false,
            false,
            false,
            FLOOR,
            usize::MAX,
        )
        .expect("mapped");
    assert_eq!(
        at,
        floor + 7 * PAGE_SIZE,
        "not the first hole that fits four pages"
    );
    root.unmap(at, 4 * PAGE_SIZE).unwrap();
    assert_eq!(
        hint_of(&root),
        FreeHint {
            floor,
            // The mapping just below the hole ends here; the sub-region ends
            // five pages lower, and nothing asks a search to start there.
            from: floor + 7 * PAGE_SIZE,
            hole_below: 2 * PAGE_SIZE,
        },
        "the hole did not move the start to its own beginning"
    );
}

/// A floor inside a sub-region (Linux passes the caller's hint address as
/// one): the search begins there, the sub-region it begins inside blocks it,
/// and the hole that jump walks past is no hole at all — the space between
/// the floor and the sub-region's start is BELOW the floor. Measuring it as
/// if it were above leaves the hint claiming a hole no search can use.
#[test]
fn a_search_whose_floor_is_inside_a_sub_region_walks_past_no_hole() {
    let root = space();
    let floor = root.addr() + FLOOR;
    root.allocate_at(FLOOR, 3 * PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
        .expect("child");
    let at = root
        .map_ext_within(
            None,
            VmObject::new_paged(1),
            0,
            PAGE_SIZE,
            MMUFlags::RXW | MMUFlags::USER,
            MMUFlags::READ | MMUFlags::USER,
            false,
            false,
            false,
            FLOOR + PAGE_SIZE,
            usize::MAX,
        )
        .expect("mapped");
    assert_eq!(at, floor + 3 * PAGE_SIZE, "not just above the sub-region");
    assert_eq!(
        hint_of(&root),
        FreeHint {
            floor: floor + PAGE_SIZE,
            from: floor + 4 * PAGE_SIZE,
            hole_below: 0,
        },
        "the hint claims a hole below the floor it was measured from"
    );
}
