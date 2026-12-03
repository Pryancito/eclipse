//! The binary model of `drm_syncobj.c`: a syncobj holds one fence, and a
//! timeline is a `dma_fence_chain` in that slot ([`Syncobj::chain`]).
//!
//! Here every syncobj is a counter and binary is point 1 of it, which gave
//! three answers Linux does not: a binary wait (point 0) on a timeline
//! passed once the counter reached 1, however much later work was still in
//! flight -- the unsafe one, a wait that passes early; `QUERY` of a binary
//! syncobj read 1 once signaled (Linux: 0, the point of a fence that is not
//! a chain); and `TIMELINE_WAIT` at point 1 of a signaled binary passed
//! (Linux: EINVAL, `dma_fence_chain_find_seqno` on a fence that is not a
//! chain). `drm.syncobj_binary=off` gives all three back.

use super::*;

/// Turns the model back on when a test that turned it off is done, panic
/// or not, so the next test sees the default.
struct ModelOn;

impl Drop for ModelOn {
    fn drop(&mut self) {
        set_binary_shape_enabled(true);
    }
}

/// `timeline_signal(h, 3)`, then a timeline fence for point 5 in flight:
/// a binary wait on it is a wait on the chain head, point 5, as Linux's
/// `drm_syncobj_find_fence` at point 0 hands back the whole chain. It
/// passed at once, because 3 >= 1.
#[test]
fn a_binary_wait_on_a_timeline_waits_for_its_newest_submitted_point() {
    let _g = test_lock();
    arm_hooks();
    let h = create(false);
    assert!(timeline_signal(h, 3));
    let mut zone = Landing::new();
    assert!(attach_hw_fence(h, 5, zone.va(), 0, 1, 0, false));
    assert!(
        wait_ready(&[h], None, true, u64::MAX).is_none(),
        "a binary wait passed with point 5 still in flight"
    );
    assert!(
        wait_ready(&[h], Some(&[0]), true, u64::MAX).is_none(),
        "TIMELINE_WAIT at 0 is the same wait"
    );
    assert_eq!(wait_targets(&[h], None), [5]);
    // The CPU wait, with a deadline: it runs out rather than passing. The
    // test clock moves 1 us a look, so the deadline does come.
    test_clock::set_auto_advance(1);
    let now = now_us();
    let cpu = wait(&[h], None, true, now + 1_000);
    test_clock::set_auto_advance(0);
    assert!(matches!(cpu, WaitOutcome::Timeout));
    zone.land(1);
    assert!(matches!(
        wait_ready(&[h], None, true, u64::MAX),
        Some(Ok(0))
    ));
    assert!(destroy(h));
}

/// The head is taken when the wait begins: a point submitted after it does
/// not move the CPU wait's target, as Linux takes the fence once.
#[test]
fn the_cpu_wait_takes_the_chain_head_once() {
    let _g = test_lock();
    arm_hooks();
    let h = create(false);
    let mut first = Landing::new();
    assert!(attach_hw_fence(h, 2, first.va(), 0, 1, 0, false));
    let targets = wait_targets(&[h], None);
    assert_eq!(targets, [2]);
    let later = Landing::new();
    assert!(attach_hw_fence(h, 4, later.va(), 0, 1, 0, false));
    first.land(1);
    assert!(matches!(
        wait_ready(&[h], Some(&targets), true, u64::MAX),
        Some(Ok(0))
    ));
    assert!(destroy(h));
}

/// A binary syncobj's own binary wait is what it was: point 1.
#[test]
fn a_binary_wait_on_a_binary_still_waits_for_its_fence() {
    let _g = test_lock();
    arm_hooks();
    let h = create(false);
    let mut zone = Landing::new();
    assert!(attach_hw_fence(h, 1, zone.va(), 0, 1, 0, true));
    assert!(wait_ready(&[h], None, true, u64::MAX).is_none());
    assert_eq!(wait_targets(&[h], None), [1]);
    zone.land(1);
    assert!(matches!(
        wait_ready(&[h], None, true, u64::MAX),
        Some(Ok(0))
    ));
    assert!(destroy(h));
}

/// `drm_syncobj_query_ioctl` answers 0 for a fence that is not a chain,
/// signaled or not.
#[test]
fn query_of_a_signaled_binary_is_0() {
    let _g = test_lock();
    let signaled = create(true);
    assert_eq!(query_point(signaled, false), Some(0));
    let h = create(false);
    assert!(signal(h));
    assert_eq!(query_point(h, false), Some(0));
    assert_eq!(query_point(h, true), Some(0));
    // The tree's own question -- has point 1 been reached -- is unchanged.
    assert_eq!(query(h), Some(1));
    assert!(destroy(signaled));
    assert!(destroy(h));
}

/// A binary `SIGNAL` over timeline points replaces the slot: no chain.
#[test]
fn query_after_a_binary_signal_over_timeline_points_is_0() {
    let _g = test_lock();
    let h = create(false);
    assert!(timeline_signal(h, 3));
    assert_eq!(query_point(h, false), Some(3));
    assert!(signal(h));
    assert_eq!(query_point(h, false), Some(0));
    assert!(destroy(h));
}

/// The mistake this must never make: a Vulkan timeline semaphore signaled
/// to 1 is a chain, and reads 1. Read as 0, Mesa's
/// `vkGetSemaphoreCounterValue` would never see it advance.
#[test]
fn a_timeline_at_point_1_is_still_a_timeline() {
    let _g = test_lock();
    let tl = create(false);
    assert!(timeline_signal(tl, 1));
    assert_eq!(query_point(tl, false), Some(1));
    assert_eq!(chain_refuses(&[tl], &[1]), None);
    let mut zone = Landing::new();
    let gpu = create(false);
    assert!(attach_hw_fence(gpu, 1, zone.va(), 0, 1, 0, false));
    assert_eq!(query_point(gpu, true), Some(1), "submitted");
    zone.land(1);
    assert_eq!(query_point(gpu, false), Some(1));
    // A transfer to point 1 is a chain node too.
    let moved = create(false);
    assert!(transfer(moved, 1, tl, 1));
    assert_eq!(query_point(moved, false), Some(1));
    // RESET empties it: Linux reads 0 off an empty slot.
    assert!(reset(tl));
    assert_eq!(query_point(tl, false), Some(0));
    for h in [tl, gpu, moved] {
        assert!(destroy(h));
    }
}

/// `TIMELINE_WAIT` at a point above 0 on a binary syncobj is EINVAL in
/// Linux, signaled or not; at 0 it is the binary wait.
#[test]
fn a_timeline_wait_above_0_on_a_binary_is_refused() {
    let _g = test_lock();
    let bin = create(true);
    let tl = create(false);
    assert!(timeline_signal(tl, 2));
    assert_eq!(chain_refuses(&[tl, bin], &[1, 1]), Some(1));
    assert_eq!(chain_refuses(&[tl, bin], &[1, 0]), None);
    // A sync_file import and a transfer to point 0 replace the slot.
    let imported = create(false);
    assert!(import_snapshot(imported, tl, 2));
    let moved = create(false);
    assert!(transfer(moved, 0, tl, 2));
    assert_eq!(chain_refuses(&[imported], &[1]), Some(0));
    assert_eq!(chain_refuses(&[moved], &[1]), Some(0));
    for h in [bin, tl, imported, moved] {
        assert!(destroy(h));
    }
}

/// `drm.syncobj_binary=off`: every answer as before the model.
#[test]
fn without_the_model_every_answer_is_the_old_one() {
    let _g = test_lock();
    arm_hooks();
    let _on = ModelOn;
    set_binary_shape_enabled(false);
    let bin = create(true);
    assert_eq!(query_point(bin, false), Some(1));
    assert_eq!(chain_refuses(&[bin], &[1]), None);
    let h = create(false);
    assert!(timeline_signal(h, 3));
    let zone = Landing::new();
    assert!(attach_hw_fence(h, 5, zone.va(), 0, 1, 0, false));
    assert_eq!(wait_targets(&[h], None), [1]);
    assert!(matches!(
        wait_ready(&[h], None, true, u64::MAX),
        Some(Ok(0))
    ));
    assert!(reset(h));
    for h in [bin, h] {
        assert!(destroy(h));
    }
}
