//! A point signaled from the CPU is a node of the chain, and a binary
//! signal replaces a fence that others may still hold.
//!
//! `drm_syncobj_add_point` puts a new `dma_fence_chain` node on top of the
//! ones already there, and a chain node is signaled only once every node
//! below it is (`dma_fence_chain_signaled` walks them all). So a
//! `TIMELINE_SIGNAL` -- or a driver's CPU signal after its own wait, or a
//! hardware fence that had landed before it was attached -- at point 5
//! while point 3 is still in flight on another channel leaves 3 AND 5
//! waiting for that GPU work. Here the counter was set to 5 and the fence
//! at 3 thrown away: whoever waited on 3 or 5 (an EXEC, a compositor
//! through a transfer or a sync_file) went on while the GPU was still
//! writing.
//!
//! `drm_syncobj_signal_ioctl` replaces the fence of a binary syncobj, and
//! the dependents of the fence replaced keep it, as they keep it through a
//! reset or a re-arm ([`keep_fence_for_dependents`]).

use super::kept_fence::table_len_of;
use super::*;

/// A CPU signal above a point still in flight waits for it, and so does
/// the point in flight.
#[test]
fn a_cpu_signal_above_a_point_in_flight_queues_behind_it() {
    let _g = test_lock();
    arm_hooks();
    let tl = create(false);
    let mut gpu = Landing::new();
    assert!(attach_hw_fence(tl, 3, gpu.va(), 0, 7, 1, false));
    assert!(timeline_signal(tl, 5));
    assert_eq!(query(tl), Some(0), "point 3 is still on the GPU");
    assert!(
        matches!(
            wait(&[tl], Some(&[3]), true, now_us()),
            WaitOutcome::Timeout
        ),
        "a waiter on 3 went on before the GPU wrote 3"
    );
    assert_eq!(
        query_submitted(tl),
        Some(5),
        "5 is submitted, as a chain node"
    );
    assert!(without_fence(&[tl], Some(&[5])).is_none(), "5 has a fence");
    gpu.land(7);
    assert_eq!(query(tl), Some(5), "both once the GPU is done");
    destroy(tl);
    assert_eq!(table_len_of(&[tl]), 0);
}

/// The same through a sync_file exported from the timeline: what the file
/// holds is the chain as it was, and a later CPU signal cannot complete it.
#[test]
fn a_file_exported_from_a_chain_is_not_completed_by_a_later_cpu_signal() {
    let _g = test_lock();
    arm_hooks();
    let tl = create(false);
    let (mut a, mut b) = (Landing::new(), Landing::new());
    assert!(attach_hw_fence(tl, 3, a.va(), 0, 3, 1, false));
    assert!(attach_hw_fence(tl, 4, b.va(), 0, 4, 2, false));
    let fd = export_fence(tl).expect("a live timeline");
    assert!(timeline_signal(tl, 6));
    assert_eq!(query(fd), Some(0), "the exported chain has not landed");
    b.land(4);
    assert_eq!(query(fd), Some(0), "point 3 is still in flight");
    a.land(3);
    assert_eq!(query(fd), Some(1));
    assert_eq!(query(tl), Some(6));
    destroy(fd);
    destroy(tl);
}

/// A CPU signal AT a point a fence is still in flight for adds nothing:
/// the new node waits for the old one (`dma_fence_chain_init` of an
/// unordered point), and the point is reached when the GPU writes it.
#[test]
fn a_cpu_signal_at_a_point_in_flight_waits_for_the_gpu() {
    let _g = test_lock();
    arm_hooks();
    let tl = create(false);
    let mut gpu = Landing::new();
    assert!(attach_hw_fence(tl, 4, gpu.va(), 0, 9, 1, false));
    assert!(timeline_signal(tl, 4));
    assert_eq!(query(tl), Some(0));
    gpu.land(9);
    assert_eq!(query(tl), Some(4));
    destroy(tl);
}

/// A link below the point (a transfer still waiting for its source) holds
/// a CPU signal above it the same way.
#[test]
fn a_cpu_signal_above_a_pending_transfer_waits_for_its_source() {
    let _g = test_lock();
    arm_hooks();
    let src = create(false);
    let tl = create(false);
    assert!(transfer(tl, 2, src, 1));
    assert!(timeline_signal(tl, 3));
    assert_eq!(query(tl), Some(0), "point 2 waits for its source");
    assert!(signal(src));
    assert_eq!(query(tl), Some(3));
    destroy(tl);
    destroy(src);
}

/// A failed submission at a point above one in flight is released behind
/// it, and marked failed from the node below it.
#[test]
fn a_failed_point_above_one_in_flight_is_released_behind_it_as_failed() {
    let _g = test_lock();
    arm_hooks();
    let tl = create(false);
    let mut gpu = Landing::new();
    assert!(attach_hw_fence(tl, 2, gpu.va(), 0, 5, 1, false));
    assert!(fail_point(tl, 4, false));
    assert_eq!(query(tl), Some(0));
    gpu.land(5);
    assert_eq!(query(tl), Some(4));
    assert!(!reached_by_timeout(&[tl], Some(&[2])), "2 was real work");
    assert!(reached_by_timeout(&[tl], Some(&[4])), "4 never ran");
    destroy(tl);
}

/// `drm.syncobj_chain_order=off`: the CPU's word stands, as before.
#[test]
fn chain_order_off_lets_a_cpu_signal_overtake_the_chain() {
    let _g = test_lock();
    arm_hooks();
    set_chain_order_enabled(false);
    let tl = create(false);
    let gpu = Landing::new();
    assert!(attach_hw_fence(tl, 3, gpu.va(), 0, 7, 1, false));
    assert!(timeline_signal(tl, 5));
    let reached = query(tl);
    set_chain_order_enabled(true);
    assert_eq!(reached, Some(5));
    destroy(tl);
}

/// `SYNCOBJ_SIGNAL` on a binary syncobj whose fence is a link (an import
/// still waiting for its own source): a transfer made from it, and a file
/// exported from it, keep that fence.
#[test]
fn a_binary_signal_leaves_the_dependents_of_the_replaced_fence_their_fence() {
    let _g = test_lock();
    arm_hooks();
    let up = create(false);
    let src = create(false);
    assert!(import_snapshot(src, up, 1));
    let dst = create(false);
    assert!(transfer(dst, 0, src, 0));
    let fd = export_fence(src).expect("a live source");
    assert!(signal(src));
    assert_eq!(query(src), Some(1), "the source itself is signaled");
    assert_eq!(query(dst), Some(0), "the transfer still holds the import");
    assert_eq!(query(fd), Some(0), "so does the file");
    assert!(signal(up));
    assert_eq!(query(dst), Some(1));
    assert_eq!(query(fd), Some(1));
    destroy(fd);
    destroy(dst);
    destroy(src);
    destroy(up);
    assert_eq!(table_len_of(&[fd, dst, src, up]), 0);
}

/// The same for a refused submission that replaces a binary slot
/// ([`fail_point`]) and for a driver's CPU signal of a binary sync, which
/// goes through [`timeline_signal`] at point 1.
#[test]
fn a_binary_replace_by_a_failed_or_cpu_signal_leaves_dependents_their_fence() {
    let _g = test_lock();
    arm_hooks();
    for how in 0..2 {
        let up = create(false);
        let src = create(false);
        assert!(import_snapshot(src, up, 1));
        let dst = create(false);
        assert!(transfer(dst, 0, src, 0));
        if how == 0 {
            assert!(fail_point(src, 1, true));
        } else {
            assert!(timeline_signal(src, 1));
        }
        assert_eq!(
            query(dst),
            Some(0),
            "case {}: the transfer kept its fence",
            how
        );
        assert!(signal(up));
        assert_eq!(query(dst), Some(1), "case {}", how);
        assert!(!reached_by_timeout(&[dst], None), "case {}: real work", how);
        destroy(dst);
        destroy(src);
        destroy(up);
    }
}

/// Two links promising the SAME point: the walk stops at the first one still
/// waiting, and the point is not reached because a later one is ready.
///
/// `push_link` keeps the links sorted by their destination point and puts a
/// new one with an equal point AFTER the ones already there, so a timeline
/// can hold two links that both promise point 10 -- two transfers of two
/// different fences onto the same point, which is what a compositor does when
/// it moves both halves of a frame onto one release point. Neither is below
/// the other, so `node_below_waiting` has nothing to say about them and each
/// stands on its own sources: this is the one shape in which the walk's
/// `break` is not the same as skipping. If the ready one were allowed to
/// carry the point, the ioctl would answer "reached" for work the first
/// source has not even started, and the client would read a buffer the GPU is
/// still writing.
#[test]
fn a_ready_link_does_not_carry_a_point_another_link_is_still_waiting_for() {
    let _g = test_lock();
    arm_hooks();
    let waiting = create(false);
    let ready = create(false);
    let tl = create(false);

    // Both onto point 10 of the same timeline, the waiting one first.
    assert!(transfer(tl, 10, waiting, 5));
    assert!(transfer(tl, 10, ready, 7));
    // The second source arrives; the first has not.
    assert!(timeline_signal(ready, 7));

    assert_eq!(
        query(tl),
        Some(0),
        "point 10 was handed out with one of its two fences still waiting"
    );

    // And once the first one arrives too, the point is reached.
    assert!(timeline_signal(waiting, 5));
    assert_eq!(
        query(tl),
        Some(10),
        "both sources are in: the point is reached"
    );
}
