//! An `EXEC`'s signals are installed all or none ([`transfer_all`]).
//!
//! The DRM core's queue links every signal of a job to the job's own fence
//! ([`create_scheduled`]). It did that one [`transfer`] at a time, and a
//! later one failing (its syncobj destroyed by another thread since the
//! check) made the queue destroy the fence with the earlier signals still
//! linked to it -- and a link whose source is destroyed resolves: those
//! signals read as reached, of a job that never ran.

use super::*;

const OWNER: u64 = 4242;

/// The handle of a syncobj that existed and is gone: what a concurrent
/// `SYNCOBJ_DESTROY` leaves between the queue's check and its transfers.
fn destroyed() -> u32 {
    let h = create(false);
    assert!(destroy(h));
    h
}

/// The queue's error path: refused, the fence goes. No signal moves.
fn refuse(dsts: &[(u32, u64)]) {
    let fence = create_scheduled(OWNER);
    assert!(!transfer_all(dsts, fence, 1), "a destination is gone");
    assert!(destroy(fence));
    let _ = poll_pending();
}

#[test]
fn two_signals_the_second_gone_touch_neither() {
    let _g = test_lock();
    let links = links_now();
    let objects = table_len();
    let first = create(false);
    let gone = destroyed();
    refuse(&[(first, 0), (gone, 0)]);
    assert_eq!(query(first), Some(0), "not reached: no job ran");
    assert!(
        without_fence(&[first], None).is_some(),
        "and no fence installed either"
    );
    assert!(!reached_by_timeout(&[first], Some(&[1])));
    assert_eq!(links_now(), links, "no link left behind");
    destroy(first);
    assert_eq!(table_len(), objects, "no fence left behind");
}

#[test]
fn three_signals_the_last_gone_touch_none() {
    let _g = test_lock();
    let links = links_now();
    let binary = create(false);
    let timeline = create(false);
    assert!(timeline_signal(timeline, 3));
    let gone = destroyed();
    refuse(&[(binary, 0), (timeline, 9), (gone, 5)]);
    assert_eq!(query(binary), Some(0));
    assert_eq!(query(timeline), Some(3), "the timeline did not move to 9");
    assert_eq!(query_point(timeline, true), Some(3), "nor was 9 submitted");
    assert_eq!(links_now(), links);
    destroy(binary);
    destroy(timeline);
}

/// The gone destination first, or in the middle: the same.
#[test]
fn wherever_the_gone_one_is() {
    let _g = test_lock();
    let a = create(false);
    let b = create(false);
    let gone = destroyed();
    refuse(&[(gone, 0), (a, 0), (b, 0)]);
    refuse(&[(a, 0), (gone, 0), (b, 0)]);
    assert_eq!((query(a), query(b)), (Some(0), Some(0)));
    destroy(a);
    destroy(b);
}

/// A source that is gone refuses the whole call too.
#[test]
fn a_gone_source_touches_nothing() {
    let _g = test_lock();
    let a = create(false);
    assert!(!transfer_all(&[(a, 0)], destroyed(), 1));
    assert_eq!(query(a), Some(0));
    destroy(a);
}

/// The normal path: every signal linked, each reached once the job's
/// hardware fence lands, and an error of the job reaches them as an error.
#[test]
fn every_signal_follows_the_job() {
    let _g = test_lock();
    let binary = create(false);
    let timeline = create(false);
    let fence = create_scheduled(OWNER);
    assert!(transfer_all(&[(binary, 0), (timeline, 7)], fence, 1));
    assert_eq!(query(binary), Some(0));
    assert_eq!(query_point(timeline, true), Some(7), "submitted at once");
    let mut zone = Landing::new();
    assert!(attach_hw_fence(fence, 1, zone.va(), 0, 2, 0, true));
    assert!(destroy(fence), "the queue lets it go once sent");
    assert_eq!(query(timeline), Some(0), "not before the GPU");
    zone.land(2);
    poll_pending();
    assert_eq!(query(binary), Some(1));
    assert_eq!(query(timeline), Some(7));
    destroy(binary);
    destroy(timeline);

    // A job that fails: reached, with its error, never as a success.
    let sig = create(false);
    let fence = create_scheduled(OWNER);
    assert!(transfer_all(&[(sig, 0)], fence, 1));
    assert!(fail_point(fence, 1, true));
    let _ = query(fence);
    assert!(destroy(fence));
    assert_eq!(query(sig), Some(1));
    assert!(reached_by_timeout(&[sig], Some(&[1])), "with the error");
    destroy(sig);
}

/// No signals: nothing to install, and nothing refused.
#[test]
fn no_signals_is_no_change() {
    let _g = test_lock();
    let fence = create_scheduled(OWNER);
    assert!(transfer_all(&[], fence, 1));
    assert!(destroy(fence));
}
