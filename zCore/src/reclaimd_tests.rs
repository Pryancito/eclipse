//! The worker's policy, which is the part that can be wrong without anything
//! crashing: a watermark that is always met reclaims nothing, and one that is
//! never met walks every cache on every pass.

use super::*;
use core::sync::atomic::Ordering;

const MIB: usize = 1024 * 1024;

/// Above the watermark there is nothing to do. This is the normal state of the
/// machine, so it is the one that must not walk a cache.
#[test]
fn a_machine_with_memory_to_spare_asks_for_nothing() {
    assert_eq!(target(0, 4096 * MIB), 0);
    assert_eq!(target(1024 * MIB, 4096 * MIB), 0);
    // Exactly at the watermark is still not under it.
    let total = 4096 * MIB;
    assert_eq!(target(total - low_line(total), total), 0);
}

/// Under the watermark, the target is the shortfall and nothing more: asking
/// for the whole watermark would evict memory that is already free.
#[test]
fn the_target_is_the_shortfall_and_not_the_whole_watermark() {
    let total = 4096 * MIB;
    let wm = low_line(total);
    let free = wm / 4;
    assert_eq!(target(total - free, total), wm - free);
}

/// A machine with nothing left asks for the whole watermark, not for more.
#[test]
fn a_machine_with_nothing_free_asks_for_the_watermark() {
    let total = 1024 * MIB;
    assert_eq!(target(total, total), low_line(total));
    // And `used` past `total` (the heap and the frames are counted together,
    // and both move) is the same case, not an underflow.
    assert_eq!(target(total + MIB, total), low_line(total));
}

/// Before the allocator has any memory, every figure derived from the total is
/// meaningless -- and a watermark of zero is what keeps this task quiet during
/// the part of boot where the registry is still empty.
#[test]
fn an_allocator_with_no_memory_yet_asks_for_nothing() {
    assert_eq!(watermark(0), 0);
    assert_eq!(target(0, 0), 0);
}

/// The floor applies on a small machine...
#[test]
fn the_watermark_has_a_floor_a_small_machine_cannot_sink_below() {
    // 5 % of 512 MiB is 25 MiB, which is over the floor; 5 % of 64 MiB is
    // 3 MiB, which is under it and is raised.
    assert_eq!(
        watermark(512 * MIB),
        26_843_545,
        "not 5 % of a 512 MiB machine"
    );
    assert_eq!(watermark(64 * MIB), WATERMARK_FLOOR);
}

/// ... and `total / 4` applies under the floor, so that a machine smaller than
/// the floor does not report a shortage it can never satisfy. Without it a
/// 16 MiB machine would be permanently 8 MiB short and walk every cache on
/// every pass, for ever.
#[test]
fn a_machine_smaller_than_the_floor_is_not_permanently_short() {
    let total = 16 * MIB;
    assert_eq!(watermark(total), total / 4);
    assert!(
        target(0, total) == 0,
        "an empty machine was declared short of memory"
    );
    assert!(
        watermark(total) < total,
        "the watermark asks for more than the machine has"
    );
}

/// The ceiling applies on a large one: 5 % of 32 GiB is 1.6 GiB of page cache
/// thrown away to protect memory nothing is asking for.
#[test]
fn the_watermark_has_a_ceiling_a_large_machine_does_not_pass() {
    assert_eq!(watermark(32 * 1024 * MIB), WATERMARK_CEILING);
}

/// A cache that gives back whatever it is asked for, to prove a pass reaches
/// one at all. Statics, because a `Shrinker` holds `fn` pointers.
macro_rules! fake_cache {
    ($name:ident, $label:literal) => {
        mod $name {
            use core::sync::atomic::{AtomicUsize, Ordering};

            pub static HELD: AtomicUsize = AtomicUsize::new(0);
            pub static ASKED: AtomicUsize = AtomicUsize::new(0);

            fn count() -> usize {
                HELD.load(Ordering::Relaxed)
            }

            fn scan(want: usize) -> usize {
                ASKED.store(want, Ordering::Relaxed);
                let held = HELD.load(Ordering::Relaxed);
                let give = want.min(held);
                HELD.store(held - give, Ordering::Relaxed);
                give
            }

            pub static SHRINKER: kernel_hal::shrinker::Shrinker = kernel_hal::shrinker::Shrinker {
                name: $label,
                count,
                scan,
            };
        }
    };
}

fake_cache!(fake_cache, "reclaimd-test");
fake_cache!(fake_direct, "reclaimd-test-direct");

/// A pass under the watermark turns the shortfall into a demand and serves it
/// from the deferred caches. This is the whole of what the worker does, minus
/// the sleep.
///
/// Registration is irreversible and the demand is one figure for the machine,
/// so this test drives the kernel's own statics; it is the only one here that
/// does, which is why nothing has to serialize it.
#[test]
fn a_pass_under_the_watermark_asks_the_deferred_caches_for_the_shortfall() {
    assert!(
        kernel_hal::shrinker::register_deferred(&fake_cache::SHRINKER),
        "the deferred registry refused the fake"
    );
    let total = 1024 * MIB;
    let wm = low_line(total);
    fake_cache::HELD.store(wm, Ordering::Relaxed);

    // Nothing free at all: the shortfall is the whole watermark.
    assert_eq!(pass(total, total), wm, "the pass did not serve the demand");
    assert_eq!(
        fake_cache::ASKED.load(Ordering::Relaxed),
        wm,
        "the cache was asked for something other than the shortfall"
    );

    // ... and a pass above the watermark asks for nothing, so it walks nobody.
    fake_cache::ASKED.store(0, Ordering::Relaxed);
    fake_cache::HELD.store(wm, Ordering::Relaxed);
    assert_eq!(pass(0, total), 0, "a pass with memory to spare reclaimed");
    assert_eq!(
        fake_cache::ASKED.load(Ordering::Relaxed),
        0,
        "a cache was walked with memory to spare"
    );

    // A cache registered only for direct reclaim (EclipseFS's kept blocks) is
    // asked too, and first: the pass used to walk the deferred caches alone,
    // found nothing and killed with the direct one still full.
    assert!(
        kernel_hal::shrinker::register(&fake_direct::SHRINKER),
        "the direct registry refused the fake"
    );
    fake_direct::HELD.store(wm, Ordering::Relaxed);
    assert_eq!(
        pass(total, total),
        wm,
        "the pass did not reach a direct cache"
    );
    assert_eq!(fake_direct::HELD.load(Ordering::Relaxed), 0);
    assert_eq!(
        fake_cache::ASKED.load(Ordering::Relaxed),
        0,
        "the deferred cache was asked for what the direct one gave"
    );

    // What a failed allocation left as a demand is served even with memory
    // to spare by the frame figures, before any kill is decided.
    fake_cache::HELD.store(wm, Ordering::Relaxed);
    kernel_hal::shrinker::request(MIB);
    assert_eq!(pass(0, total), MIB, "the standing demand was not served");
    fake_cache::HELD.store(0, Ordering::Relaxed);
}

/// The OOM test is two halves, and both have to hold. A pass that freed
/// something has made progress, so nobody is killed for it: reclaiming a cache
/// costs nobody their process, and the next pass asks again 200 ms later.
#[test]
fn a_pass_that_freed_something_never_kills() {
    let total = 1024 * MIB;
    assert!(
        !out_of_memory(total, total, 1),
        "a single byte of progress still killed a process"
    );
}

/// Under the OOM watermark with nothing freed is the one case that kills.
#[test]
fn nothing_left_to_reclaim_and_nothing_to_allocate_from_is_an_oom() {
    let total = 1024 * MIB;
    assert!(
        out_of_memory(total, total, 0),
        "an empty machine was not an OOM"
    );
}

/// At the low watermark there is still a watermark's worth of memory to
/// allocate from: killing there would cost a process the machine did not need
/// to lose, which is why the OOM floor is a fifth of it.
#[test]
fn being_under_the_low_watermark_is_not_yet_an_oom() {
    let total = 1024 * MIB;
    let wm = low_line(total);
    assert!(
        target(total - wm / 2, total) > 0,
        "this test needs reclaim to be due"
    );
    assert!(
        !out_of_memory(total - wm / 2, total, 0),
        "a machine merely under the low watermark was killed for"
    );
    // Just under the OOM floor, it is.
    let floor = oom_line(total);
    assert!(
        out_of_memory(total - floor / 2, total, 0),
        "a machine under the OOM floor was not an OOM"
    );
}

/// Before the allocator has any memory there is no shortage to speak of: a
/// total of zero makes every figure derived from it meaningless, and killing
/// `init` during boot is not a recovery.
#[test]
fn an_allocator_with_no_memory_yet_is_not_an_oom() {
    assert!(!out_of_memory(0, 0, 0), "boot was declared out of memory");
}

/// The reserve the kernel keeps from userspace sits UNDER both lines: user
/// allocations stop at it, so reclaim and the OOM killer have to act while
/// free RAM is still above it, or they never would.
#[test]
fn both_lines_sit_above_the_frames_userspace_may_not_take() {
    let total = 2048 * MIB;
    let reserve = crate::memory::reserve_for(total);
    assert!(reserve > 0, "x86_64 keeps a reserve");
    assert!(oom_line(total) > reserve);
    assert!(low_line(total) > oom_line(total));
    // A machine whose processes have stopped at the reserve is an OOM.
    assert!(out_of_memory(total - reserve, total, 0));
}

/// A heap far from what it can reach is not short, and a hosted build (reach
/// unknown, zero) never is.
#[test]
fn a_heap_with_room_is_not_short() {
    assert!(!heap_short(100 * MIB, 8192 * MIB));
    assert!(!heap_short(8192 * MIB, 0));
}

/// Within its headroom of the most it can reach, the heap is short: the kill
/// must come while the kill itself can still allocate.
#[test]
fn a_heap_near_what_it_can_reach_is_short() {
    let reach = 8192 * MIB;
    assert_eq!(heap_headroom(reach), 256 * MIB);
    assert!(heap_short(reach - 255 * MIB, reach));
    assert!(!heap_short(reach - 257 * MIB, reach));
    // `used` past `reach` (both move) is the same case, not an underflow.
    assert!(heap_short(reach + MIB, reach));
}

/// The headroom scales with the heap, within its bounds, and never eats more
/// than a quarter of a small fixed heap (aarch64, riscv64).
#[test]
fn the_headroom_is_bounded() {
    assert_eq!(heap_headroom(2048 * MIB), 64 * MIB);
    assert_eq!(heap_headroom(4096 * MIB), 128 * MIB);
    assert_eq!(heap_headroom(64 * 1024 * MIB), 256 * MIB);
    assert_eq!(heap_headroom(128 * MIB), 32 * MIB);
}

#[test]
fn the_caches_are_counted_only_once_half_of_ram_is_taken() {
    const GIB: usize = 1 << 30;
    // A 64 GiB desktop at a third used: the heap grows freely, nothing to count.
    assert!(!reclaimable_needed(20 * GIB, 64 * GIB));
    // At 35 % free the heap has already stopped growing ahead of demand
    // (it keeps a quarter free): the caches' share must be known by then.
    assert!(reclaimable_needed(42 * GIB, 64 * GIB));
    assert!(!reclaimable_needed(0, 0), "an allocator with no memory yet");
}
