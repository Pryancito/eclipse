//! A refused submission releases what it was to signal ([`fail_point`]).

use super::*;

/// The point a failed EXEC was to signal is reached, so a waiter on it
/// moves on, and it reads as reached by a timeout, so an EXEC behind it
/// answers EIO rather than running on work that never happened.
#[test]
fn a_point_a_refused_submission_was_to_signal_is_released_as_failed() {
    let _g = test_lock();
    arm_hooks();
    let timeline = create(false);
    assert!(!reached_by_timeout(&[timeline], Some(&[1])));
    assert!(fail_point(timeline, 1, false));
    assert_eq!(query(timeline), Some(1), "a waiter on point 1 moves on");
    assert!(
        reached_by_timeout(&[timeline], Some(&[1])),
        "and knows it failed"
    );
    // A binary slot likewise.
    let binary = create(false);
    assert!(fail_point(binary, 0, true));
    assert_eq!(query(binary), Some(1));
    assert!(reached_by_timeout(&[binary], Some(&[1])));
    // A point already reached for real is not marked.
    let done = create(false);
    assert!(timeline_signal(done, 3));
    assert!(fail_point(done, 2, false));
    assert!(!reached_by_timeout(&[done], Some(&[2])));
    assert!(!fail_point(0xdead_0000, 1, false), "unknown handle");
}
