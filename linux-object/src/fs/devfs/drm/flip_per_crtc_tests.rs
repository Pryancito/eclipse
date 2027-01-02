//! One page-flip completion outstanding PER CRTC, as in Linux.
//!
//! With one latch for every CRTC, a flip on the second card's monitor
//! delivered the panel's pending completion at once (and the reverse), so
//! each output's frame loop was released by the OTHER output's flip and
//! neither was paced by its own vblank.
extern crate std;

use super::*;

const OTHER_CRTC: u32 = 0x7711;

fn reset() {
    PENDING_DRM_TIMERS.lock().clear();
    FLIPS_IN_FLIGHT.store(0, Ordering::Release);
    FLIP_EVENT_PENDING.store(false, Ordering::Release);
    DRM_TIMER_ARMED.store(false, Ordering::Release);
    DRM_STATE.lock().next_vblank = kernel_hal::timer::timer_now();
}

/// Queue a flip of `crtc` the way `schedule_flip_completion` does, with no
/// real timer armed.
fn queue_on(file: &Arc<DrmFileState>, crtc: u32) {
    let mut q = PENDING_DRM_TIMERS.lock();
    FLIPS_IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
    FLIP_EVENT_PENDING.store(true, Ordering::Release);
    q.push_back(PendingDrmTimer::Flip {
        crtc_id: crtc,
        user_data: crtc as u64,
        file: Arc::downgrade(file),
        event: true,
        out_fence: None,
        pid: 0,
    });
}

fn queued_flip_of(crtc: u32) -> bool {
    PENDING_DRM_TIMERS
        .lock()
        .iter()
        .any(|j| matches!(j, PendingDrmTimer::Flip { crtc_id, .. } if *crtc_id == crtc))
}

#[test]
fn settling_one_crtc_leaves_the_other_crtcs_completion_queued() {
    let _serialised = super::test_globals::lock();
    reset();
    let panel = DrmFileState::new();
    let other = DrmFileState::new();
    queue_on(&panel, SYNTH_CRTC_ID);
    queue_on(&other, OTHER_CRTC);

    assert!(settle_outstanding_flip_on(OTHER_CRTC));
    assert!(other.has_events(), "its own completion went out");
    assert!(!panel.has_events(), "the panel's was not released early");
    assert!(
        queued_flip_of(SYNTH_CRTC_ID),
        "and still waits for its vblank"
    );
    assert!(
        FLIP_EVENT_PENDING.load(Ordering::Acquire),
        "the panel's flip is still in flight"
    );

    assert!(settle_outstanding_flip_on(SYNTH_CRTC_ID));
    assert!(panel.has_events());
    assert!(!FLIP_EVENT_PENDING.load(Ordering::Acquire));
    assert_eq!(FLIPS_IN_FLIGHT.load(Ordering::Acquire), 0);
    reset();
}

/// A CRTC with nothing outstanding settles at once, whatever the other
/// CRTCs have queued.
#[test]
fn a_crtc_with_nothing_queued_settles_without_touching_the_others() {
    let _serialised = super::test_globals::lock();
    reset();
    let panel = DrmFileState::new();
    queue_on(&panel, SYNTH_CRTC_ID);
    assert!(settle_outstanding_flip_on(OTHER_CRTC));
    assert!(!panel.has_events());
    assert!(queued_flip_of(SYNTH_CRTC_ID));
    reset();
}

/// A completion of the CRTC off the queue and not yet posted still counts:
/// the claim is what says so.
#[test]
fn a_completion_in_delivery_still_counts_for_its_crtc_only() {
    let _serialised = super::test_globals::lock();
    reset();
    let panel = DrmFileState::new();
    queue_on(&panel, SYNTH_CRTC_ID);
    let claimed = {
        let mut q = PENDING_DRM_TIMERS.lock();
        let jobs: Vec<PendingDrmTimer> = q.drain(..).collect();
        delivery_claim::claim_all(&q, jobs)
    };
    assert!(
        flip_outstanding_on(SYNTH_CRTC_ID),
        "in delivery is outstanding"
    );
    assert!(!flip_outstanding_on(OTHER_CRTC));
    deliver_claimed(claimed, None);
    assert!(!flip_outstanding_on(SYNTH_CRTC_ID));
    assert!(panel.has_events());
    reset();
}
