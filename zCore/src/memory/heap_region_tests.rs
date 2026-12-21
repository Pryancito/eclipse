//! A wild `dealloc` is not a failed free: the buddy's lists are intrusive,
//! so it is a wild WRITE into the allocator's own bookkeeping, and what
//! surfaces afterwards is unrelated code faulting on pointers that make no
//! sense. These tests are about never being wrong in the direction that
//! would make the allocator refuse a sound block.

use super::heap_regions::{self, BlockFault};

/// The registry is one `static`; serialise.
#[must_use = "bind it to `_alone`: a bare `_` releases the turnstile at once"]
fn alone() -> spin::MutexGuard<'static, ()> {
    static GUARD: spin::Mutex<()> = spin::Mutex::new(());
    GUARD.lock()
}

const ARENA: usize = 0xffff_ff00_1000_0000;
const ARENA_LEN: usize = 512 * 1024 * 1024;

fn with_arena() {
    heap_regions::reset();
    heap_regions::register(ARENA, ARENA + ARENA_LEN);
}

/// The whole point: a pointer the heap never handed out is named, instead
/// of being spliced into a free list.
#[test]
fn a_pointer_from_outside_the_heap_is_refused() {
    let _alone = alone();
    with_arena();
    assert_eq!(
        heap_regions::check(0xffff_8000_0000_0000, 64, 8),
        Some(BlockFault::Outside)
    );
}

/// ... and every ordinary block inside it is not. A check that cried wolf
/// would leak the whole heap one block at a time.
#[test]
fn every_block_inside_the_arena_passes() {
    let _alone = alone();
    with_arena();
    for off in [0usize, 8, 4096, ARENA_LEN / 2, ARENA_LEN - 64] {
        assert_eq!(
            heap_regions::check(ARENA + off, 64, 8),
            None,
            "off={off:#x}"
        );
    }
}

/// A block that starts inside and ends past the end is outside: it is the
/// shape a size that no longer matches its allocation takes.
#[test]
fn a_block_running_past_the_end_of_its_region_is_refused() {
    let _alone = alone();
    with_arena();
    assert_eq!(
        heap_regions::check(ARENA + ARENA_LEN - 32, 64, 8),
        Some(BlockFault::Outside)
    );
}

/// A grown region is as much the heap as the static arena.
#[test]
fn a_block_in_a_grown_region_passes() {
    let _alone = alone();
    with_arena();
    const GROWN: usize = 0xffff_8002_0000_0000;
    assert_eq!(
        heap_regions::check(GROWN + 128, 64, 8),
        Some(BlockFault::Outside),
        "not registered yet"
    );
    heap_regions::register(GROWN, GROWN + 32 * 1024 * 1024);
    assert_eq!(heap_regions::check(GROWN + 128, 64, 8), None);
}

/// The hint is a fast path, never an answer. Blocks arriving from two
/// regions in turn must all pass: a hint that shortcut the walk without
/// re-checking would refuse every other free.
#[test]
fn alternating_between_two_regions_passes_every_time() {
    let _alone = alone();
    heap_regions::reset();
    const A: usize = 0x1000_0000;
    const B: usize = 0x9000_0000;
    heap_regions::register(A, A + 0x10_0000);
    heap_regions::register(B, B + 0x10_0000);
    for i in 0..8usize {
        assert_eq!(heap_regions::check(A + i * 64, 64, 8), None, "A round {i}");
        assert_eq!(heap_regions::check(B + i * 64, 64, 8), None, "B round {i}");
    }
    assert_eq!(
        heap_regions::check(A + 0x20_0000, 64, 8),
        Some(heap_regions::BlockFault::Outside),
        "the gap between the two regions is not the heap"
    );
}

/// Two regions that touch are one stretch of the linear map, and the buddy
/// merges free blocks across them (its buddy is `ptr ^ size`). A block of the
/// merged size, freed, is sound: refusing it leaked it for good, counted live.
#[test]
fn a_block_across_two_touching_regions_is_freed() {
    let _alone = alone();
    heap_regions::reset();
    heap_regions::register(0x1_0000, 0x2_0000);
    heap_regions::register(0x2_0000, 0x3_0000);
    assert_eq!(heap_regions::check(0x1_fff0, 0x40, 8), None);
    assert_eq!(heap_regions::check(0x1_0000, 0x2_0000, 0x1_0000), None);
    assert_eq!(heap_regions::registered(), 1, "folded into one slot");
    // Past the end of the pair is still outside.
    assert_eq!(
        heap_regions::check(0x2_fff0, 0x40, 8),
        Some(BlockFault::Outside)
    );
}

/// A growth that lands between two regions bridges them into one.
#[test]
fn a_growth_between_two_regions_joins_them() {
    let _alone = alone();
    heap_regions::reset();
    heap_regions::register(0x1_0000, 0x2_0000);
    heap_regions::register(0x3_0000, 0x4_0000);
    assert_eq!(
        heap_regions::check(0x1_fff0, 0x40, 8),
        Some(BlockFault::Outside)
    );
    heap_regions::register(0x2_0000, 0x3_0000);
    assert_eq!(heap_regions::check(0x1_0000, 0x3_0000, 8), None);
    assert_eq!(heap_regions::snapshot()[0], (0x1_0000, 0x4_0000));
    // Given back whole, piece by piece, it is forgotten once, at the end.
    assert_eq!(heap_regions::note_released(0x1_0000, 0x2_0000), 0);
    assert_eq!(heap_regions::note_released(0x3_0000, 0x4_0000), 0);
    assert_eq!(heap_regions::note_released(0x2_0000, 0x3_0000), 1);
    assert_eq!(
        heap_regions::check(0x2_0000, 0x40, 8),
        Some(BlockFault::Outside)
    );
}

/// A refusal that says only "outside every region" reads the same for a
/// pointer the heap never owned and for a sound block whose `Layout` has
/// stopped matching it. These two are what the report uses to tell them
/// apart, and they are the whole reason a second photograph was needed.
#[test]
fn a_block_that_runs_past_its_region_is_still_inside_it_by_its_pointer() {
    let _alone = alone();
    with_arena();
    // The block starts in the arena; only `ptr + size` leaves it.
    assert_eq!(
        heap_regions::check(ARENA + ARENA_LEN - 0x1000, 0x4000, 1),
        Some(BlockFault::Outside),
        "the free itself is still refused"
    );
    assert_eq!(
        heap_regions::region_of(ARENA + ARENA_LEN - 0x1000),
        Some((0, ARENA, ARENA + ARENA_LEN)),
        "but the pointer is the heap's, which is a different bug"
    );
}

#[test]
fn a_pointer_nowhere_near_the_heap_is_in_no_region() {
    let _alone = alone();
    with_arena();
    assert_eq!(heap_regions::region_of(0xffff_8001_3dd4_0000), None);
    assert_eq!(heap_regions::region_of(ARENA - 1), None);
    assert_eq!(
        heap_regions::region_of(ARENA + ARENA_LEN),
        None,
        "one past the end is past the end"
    );
}

/// The yardstick: how far the nearest region is on each side. A refusal
/// whose neighbours are a page away is a registry that lost a growth; one
/// whose neighbours are gigabytes away is memory the heap never owned.
#[test]
fn the_neighbours_of_a_refused_pointer_are_the_nearest_region_each_side() {
    let _alone = alone();
    heap_regions::reset();
    heap_regions::register(0x2000_0000, 0x3000_0000);
    heap_regions::register(0x1000_0000, 0x1100_0000);
    heap_regions::register(0x5000_0000, 0x5100_0000);
    let (below, above) = heap_regions::neighbours(0x1800_0000);
    assert_eq!(below, Some((0x1000_0000, 0x1100_0000)));
    assert_eq!(above, Some((0x2000_0000, 0x3000_0000)));
}

#[test]
fn a_pointer_below_every_region_has_no_neighbour_below_it() {
    let _alone = alone();
    with_arena();
    let (below, above) = heap_regions::neighbours(ARENA - 0x1000);
    assert_eq!(below, None);
    assert_eq!(above, Some((ARENA, ARENA + ARENA_LEN)));
    let (below, above) = heap_regions::neighbours(ARENA + ARENA_LEN + 0x1000);
    assert_eq!(below, Some((ARENA, ARENA + ARENA_LEN)));
    assert_eq!(above, None);
}

/// `/proc/kheap` prints this, and a reader counts regions in it. An empty
/// slot must look empty rather than like a region at address zero.
#[test]
fn the_snapshot_carries_the_regions_in_the_order_they_were_taken() {
    let _alone = alone();
    heap_regions::reset();
    heap_regions::register(ARENA, ARENA + ARENA_LEN);
    heap_regions::register(0x4000_0000, 0x4200_0000);
    let snap = heap_regions::snapshot();
    assert_eq!(snap[0], (ARENA, ARENA + ARENA_LEN));
    assert_eq!(snap[1], (0x4000_0000, 0x4200_0000));
    assert!(
        snap[2..].iter().all(|r| *r == (0, 0)),
        "unused slots must be empty, not a region at 0"
    );
}

/// Null, misalignment and a wrapping end need no map of the heap, so they
/// are answered even before `init` has registered anything.
#[test]
fn the_cheap_faults_are_answered_with_no_regions_on_record() {
    let _alone = alone();
    heap_regions::reset();
    assert_eq!(heap_regions::check(0, 64, 8), Some(BlockFault::Null));
    assert_eq!(
        heap_regions::check(0x1004, 64, 8),
        Some(BlockFault::Unaligned)
    );
    assert_eq!(
        heap_regions::check(usize::MAX - 8, 64, 1),
        Some(BlockFault::Wraps)
    );
}

/// With nothing registered there is no basis for `Outside`, and guessing
/// would make the allocator refuse every block the kernel frees before
/// `memory::init` runs.
#[test]
fn before_init_nothing_is_called_outside_the_heap() {
    let _alone = alone();
    heap_regions::reset();
    assert_eq!(heap_regions::check(0xdead_0000, 64, 8), None);
}

/// Once a region has not fitted, the registry no longer knows the whole
/// heap -- so it stops claiming a block is outside it. Getting this wrong
/// turns a machine that merely grew its heap a lot into one that leaks
/// every free.
#[test]
fn a_registry_that_overflowed_stops_claiming_blocks_are_outside() {
    let _alone = alone();
    heap_regions::reset();
    for i in 0..heap_regions::MAX_REGIONS + 1 {
        let base = 0x10_0000 + i * 0x10_0000;
        heap_regions::register(base, base + 0x1000);
    }
    assert_eq!(heap_regions::unregistered(), 1);
    assert_eq!(heap_regions::registered(), heap_regions::MAX_REGIONS);
    assert_eq!(heap_regions::check(0xffff_8000_0000_0000, 64, 8), None);
    // ... and the cheap ones still hold.
    assert_eq!(heap_regions::check(0, 64, 8), Some(BlockFault::Null));
}

/// An empty or inverted region is not recorded: it would otherwise take a
/// slot and push a real region into the overflow count.
/// The capacity is not a round number picked by feel: a 512 MiB arena
/// (`KERNEL_HEAP_SIZE`) growing to the heap's highest ceiling,
/// `HEAP_MAX_CAP` = 8 GiB (an eighth of RAM, capped there), in 2 MiB
/// fallback steps (the last of `HEAP_GROW_CHUNKS`) is 3840 growths, and if
/// the registry cannot hold them it silently stops answering `Outside` on
/// the machine that is short of memory. The `const` assertion beside the
/// growth policy enforces this for the real constants; this pins the
/// arithmetic so the number cannot be lowered here without a test saying
/// why. It used to work it out for the old flat 2 GiB ceiling (769), which
/// would have kept passing with `MAX_REGIONS` anywhere from 769 to 3840:
/// the very regression it is here for. The policy and its constants are
/// in the bare-metal half of `memory_x86_64.rs`, which the host build of
/// these tests does not compile, so they are written out here.
#[test]
fn the_registry_holds_every_region_the_growth_policy_can_create() {
    const HEAP_MAX_CAP: usize = 8 * 1024 * 1024 * 1024;
    let worst_case = 1 + (HEAP_MAX_CAP - 512 * 1024 * 1024) / (2 * 1024 * 1024);
    assert_eq!(worst_case, 3841);
    assert!(
        heap_regions::MAX_REGIONS >= worst_case,
        "{} slots cannot hold {} regions",
        heap_regions::MAX_REGIONS,
        worst_case
    );
}

/// And filling it to the brim keeps the verdicts sound: the last region
/// registered is still recognised, and nothing has been declared wild.
#[test]
fn a_full_registry_still_answers_for_its_last_region() {
    let _alone = alone();
    heap_regions::reset();
    for i in 0..heap_regions::MAX_REGIONS {
        let base = ARENA + i * 0x10_0000;
        heap_regions::register(base, base + 0x1000);
    }
    assert_eq!(heap_regions::registered(), heap_regions::MAX_REGIONS);
    assert_eq!(heap_regions::unregistered(), 0);
    let last = ARENA + (heap_regions::MAX_REGIONS - 1) * 0x10_0000;
    assert_eq!(heap_regions::check(last, 64, 8), None);
    assert_eq!(
        heap_regions::check(last + 0x8000, 64, 8),
        Some(BlockFault::Outside)
    );
}

#[test]
fn an_empty_region_is_not_recorded() {
    let _alone = alone();
    heap_regions::reset();
    heap_regions::register(0x1000, 0x1000);
    heap_regions::register(0x2000, 0x1000);
    assert_eq!(heap_regions::registered(), 0);
}

const GROWTH: usize = 0xffff_8002_0000_0000;
const CHUNK: usize = 32 * 1024 * 1024;

/// A growth given back in part stays on record: a block still in use in the
/// rest of it must keep passing.
#[test]
fn a_region_given_back_in_part_is_still_the_heaps() {
    let _alone = alone();
    with_arena();
    heap_regions::register(GROWTH, GROWTH + CHUNK);
    assert_eq!(heap_regions::note_released(GROWTH, GROWTH + CHUNK / 2), 0);
    assert_eq!(heap_regions::check(GROWTH + CHUNK - 64, 64, 8), None);
    assert_eq!(heap_regions::registered(), 2);
}

/// Given back whole, piece by piece, it is forgotten: a free into it now is
/// a free into memory the frame allocator owns, and must be called wild.
#[test]
fn a_region_given_back_whole_is_forgotten() {
    let _alone = alone();
    with_arena();
    heap_regions::register(GROWTH, GROWTH + CHUNK);
    let quarter = CHUNK / 4;
    for i in 0..3 {
        let at = GROWTH + i * quarter;
        assert_eq!(heap_regions::note_released(at, at + quarter), 0);
    }
    let last = GROWTH + 3 * quarter;
    assert_eq!(heap_regions::note_released(last, last + quarter), 1);
    assert_eq!(
        heap_regions::check(GROWTH + 64, 64, 8),
        Some(BlockFault::Outside)
    );
    assert_eq!(
        heap_regions::check(ARENA + 64, 64, 8),
        None,
        "the arena stays"
    );
}

/// The slot a forgotten region leaves is the next growth's, so a heap that
/// grows and gives back for as long as the machine runs never fills the
/// registry and never turns the guard off.
#[test]
fn growing_and_giving_back_forever_does_not_fill_the_registry() {
    let _alone = alone();
    with_arena();
    for round in 0..(heap_regions::MAX_REGIONS * 3) {
        let base = GROWTH + (round % 7) * CHUNK;
        heap_regions::register(base, base + CHUNK);
        assert_eq!(heap_regions::check(base + 64, 64, 8), None);
        assert_eq!(heap_regions::note_released(base, base + CHUNK), 1);
    }
    assert_eq!(heap_regions::registered(), 2);
    assert_eq!(heap_regions::unregistered(), 0);
}

/// Two growths that are neighbours in physical memory: the buddy merges free
/// blocks across them, so one block given back covers part of each. They are
/// one region now, forgotten once all of it is back.
#[test]
fn a_block_across_two_adjacent_growths_counts_once() {
    let _alone = alone();
    with_arena();
    heap_regions::register(GROWTH, GROWTH + CHUNK);
    heap_regions::register(GROWTH + CHUNK, GROWTH + 2 * CHUNK);
    assert_eq!(
        heap_regions::note_released(GROWTH + CHUNK / 2, GROWTH + CHUNK + CHUNK / 2),
        0
    );
    assert_eq!(heap_regions::note_released(GROWTH, GROWTH + CHUNK / 2), 0);
    assert_eq!(
        heap_regions::check(GROWTH + 2 * CHUNK - 64, 64, 8),
        None,
        "the last quarter is still the heap's"
    );
    assert_eq!(
        heap_regions::note_released(GROWTH + CHUNK + CHUNK / 2, GROWTH + 2 * CHUNK),
        1
    );
    assert_eq!(
        heap_regions::check(GROWTH + 2 * CHUNK - 64, 64, 8),
        Some(BlockFault::Outside)
    );
}

/// A growth can take back the very frames of a hole a partial release left.
/// Recorded as a second region, its own release was counted against the
/// first region too, which was then forgotten with live blocks in it, and
/// every later free there was refused and leaked.
#[test]
fn a_growth_into_a_hole_does_not_forget_the_region_around_it() {
    let _alone = alone();
    with_arena();
    const HOLE: usize = 4 * 1024 * 1024;
    heap_regions::register(GROWTH, GROWTH + CHUNK);
    // Round after round: give a hole back, grow into it, give it back again.
    for _ in 0..(CHUNK / HOLE) * 2 {
        assert_eq!(heap_regions::note_released(GROWTH, GROWTH + HOLE), 0);
        heap_regions::register(GROWTH, GROWTH + HOLE);
    }
    assert_eq!(heap_regions::registered(), 2, "arena + one growth");
    // The rest of the growth still holds live blocks; their frees are sound.
    assert_eq!(heap_regions::check(GROWTH + CHUNK - 64, 64, 8), None);
    assert_eq!(heap_regions::check(GROWTH + 64, 64, 8), None);
    // And it is forgotten exactly when all of it has gone back.
    assert_eq!(
        heap_regions::note_released(GROWTH + HOLE, GROWTH + CHUNK),
        0,
        "the hole was grown into again: not all of it is back"
    );
    assert_eq!(heap_regions::note_released(GROWTH, GROWTH + HOLE), 1);
}

#[test]
fn the_heap_keeps_half_of_itself_free_after_a_release() {
    use super::heap_release_room as room;
    const MIB: usize = 1024 * 1024;
    // 600 MiB of a 1 GiB heap in use: nothing to give.
    assert_eq!(room(1024 * MIB, 600 * MIB), 0);
    // A client exited and 100 MiB is in use: down to 200 MiB, no lower.
    assert_eq!(room(1024 * MIB, 100 * MIB), 824 * MIB);
    // Right at the line, and an empty heap.
    assert_eq!(room(512 * MIB, 256 * MIB), 0);
    assert_eq!(room(0, 0), 0);
}

/// The pressure report is the only thing that arms the table of holders
/// (`ALLOC_SITES`), and on the hardware capture of 2026-12-21 that table was
/// empty with 1.1 GiB of kernel heap live: 3.7 M small blocks and no name on
/// any of them. The reason is arithmetic, not luck.
#[test]
fn an_elastic_heap_can_still_reach_its_first_watermark() {
    use super::{heap_pressure_pct as pct, HEAP_GROW_AT_PCT, HEAP_PRESSURE_LEVELS};
    const MIB: usize = 1024 * 1024;

    // Growth takes more frames the moment the buddy's blocks pass 70 % of
    // the total, so a heap that can still grow sits just about there. The
    // first watermark has to be at or under that line or it is unreachable.
    assert!(HEAP_PRESSURE_LEVELS[0] <= HEAP_GROW_AT_PCT);
    assert!(pct(1720 * MIB, 2456 * MIB) >= HEAP_PRESSURE_LEVELS[0]);

    // The figures off that capture. Judged on the bytes ASKED FOR (1.1 GiB)
    // the same heap reads 45 %: under every watermark, for ever, because the
    // 32 % the buddy's rounding adds is exactly what growth already counted
    // when it raised the total to 2.4 GiB.
    assert_eq!(pct(1126 * MIB, 2456 * MIB), 45);
    assert!(pct(1126 * MIB, 2456 * MIB) < HEAP_PRESSURE_LEVELS[0]);

    // The levels still mean something above the growth line: that is where
    // growth has stopped keeping up (refused, or at the ceiling).
    assert!(pct(2340 * MIB, 2456 * MIB) >= HEAP_PRESSURE_LEVELS[3]);
    // A heap of zero does not divide by zero.
    assert_eq!(pct(0, 0), 0);
}
