//! The fence of a job the DRM core's `EXEC` queue holds is no process's
//! handle.
//!
//! In Linux it is the job's `drm_sched_fence`, a `dma_fence` with no
//! syncobj handle. Here [`create_scheduled`] puts it in the one global,
//! consecutive handle space, and it was made with no holder and not
//! kernel-only, so [`first_unusable_by`] let ANY process name it: SIGNAL it
//! (the job's output syncobjs, linked to it, read as done before the GPU
//! had finished), RESET it, TRANSFER into it, wait on it or name it in an
//! `EXEC` of its own.

use super::*;

const OWNER: u64 = 4242;
const OTHER: u64 = 7;

#[test]
fn a_queued_jobs_fence_is_the_kernels_alone() {
    let _g = test_lock();
    let fence = create_scheduled(OWNER);
    assert!(!usable_by(OWNER, fence), "not even the job's own process");
    assert!(!usable_by(OTHER, fence), "nor another process");
    assert!(!all_usable_by(OTHER, &[fence]));
    assert_eq!(first_unusable_by(OTHER, [fence]), Some(fence));
    assert_eq!(first_unusable_by(OWNER, [fence]), Some(fence));
    assert!(usable_by(0, fence), "the kernel still names it");
    assert_eq!(first_unusable_by(0, [fence]), None);
    destroy(fence);
}

#[test]
fn a_plain_syncobj_stays_its_creators() {
    let _g = test_lock();
    let mine = try_create_for(OWNER, false).expect("under the cap");
    assert!(usable_by(OWNER, mine), "the creator uses its own");
    assert!(!usable_by(OTHER, mine), "another process does not");
    assert_eq!(first_unusable_by(OTHER, [mine]), Some(mine));
    assert!(destroy_for(OWNER, mine));
}

/// The driver meets the fence in the signal list of the job the queue
/// rewrote, and must take it there for the job's process -- and only there,
/// and only for that process.
#[test]
fn only_the_jobs_process_has_its_fence_as_a_signal() {
    let _g = test_lock();
    let fence = create_scheduled(OWNER);
    let sig = try_create_for(OWNER, false).expect("under the cap");
    assert_eq!(first_unusable_sig_by(OWNER, [fence]), None);
    assert_eq!(first_unusable_sig_by(0, [fence]), None);
    assert_eq!(first_unusable_sig_by(OTHER, [fence]), Some(fence));
    // Holders still decide for every other handle.
    assert_eq!(first_unusable_sig_by(OWNER, [sig, fence]), None);
    assert_eq!(first_unusable_sig_by(OTHER, [fence, sig]), Some(fence));
    assert_eq!(first_unusable_sig_by(OTHER, [sig]), Some(sig));
    destroy(fence);
    assert!(destroy_for(OWNER, sig));
}

/// The deferred `EXEC` path, as `exec_sched` runs it: the caller's signals
/// are linked to the job's fence and the ioctl answers. Another process
/// that guesses the fence's number cannot get it past the gate every
/// syncobj ioctl and `EXEC` asks first, so the job's outputs stay pending
/// until the job's own hardware fence lands.
#[test]
fn another_process_cannot_complete_a_queued_jobs_outputs() {
    let _g = test_lock();
    let out = try_create_for(OWNER, false).expect("under the cap");
    let fence = create_scheduled(OWNER);
    assert!(transfer(out, 0, fence, 1));
    // SIGNAL / RESET / TRANSFER / WAIT / QUERY: `all_usable_by` first.
    assert!(!all_usable_by(OTHER, &[fence]));
    // TRANSFER names both ends.
    assert!(!usable_by(OTHER, fence));
    // An EXEC of the other process naming it, as a wait or a signal: the
    // queue's own check and the driver's.
    assert_eq!(first_unusable_by(OTHER, [fence]), Some(fence));
    assert_eq!(first_unusable_sig_by(OTHER, [fence]), Some(fence));
    assert_eq!(query(out), Some(0), "the job's output is still pending");

    // The job reaches the driver, which attaches the ring's fence.
    let mut zone = Landing::new();
    assert!(attach_hw_fence(fence, 1, zone.va(), 0, 5, 0, true));
    assert!(
        destroy(fence),
        "the queue lets its fence go once it is sent"
    );
    poll_pending();
    assert_eq!(query(out), Some(0), "not before the GPU");
    zone.land(5);
    poll_pending();
    assert_eq!(query(out), Some(1), "after the GPU");
    assert!(destroy_for(OWNER, out));
}
