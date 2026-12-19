//! A job taken off `PENDING_DRM_TIMERS` for delivery, and not yet posted,
//! is still cancellable ([`super::delivery_claim`]); and a job whose
//! delivery won is not settled a second time by the cancellation.

extern crate std;

use super::*;
use std::vec;
use zcore_drivers::scheme::syncobj;

fn reset() {
    PENDING_DRM_TIMERS.lock().clear();
    FLIPS_IN_FLIGHT.store(0, Ordering::Release);
    FLIP_EVENT_PENDING.store(false, Ordering::Release);
    DRM_TIMER_ARMED.store(false, Ordering::Release);
    DRM_STATE.lock().next_vblank = kernel_hal::timer::timer_now();
}

fn queue_flip(file: &Arc<DrmFileState>, pid: u64, out_fence: Option<u32>) {
    let mut q = PENDING_DRM_TIMERS.lock();
    FLIPS_IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
    FLIP_EVENT_PENDING.store(true, Ordering::Release);
    q.push_back(PendingDrmTimer::Flip {
        crtc_id: SYNTH_CRTC_ID,
        user_data: pid,
        file: Arc::downgrade(file),
        event: true,
        out_fence,
        pid,
    });
}

/// A vblank wait (`sequence == false`) or a sequence event, due `due_seq`.
fn queue_wait(file: &Arc<DrmFileState>, pid: u64, due_seq: u32, sequence: bool) {
    let _slot = file.reserve_event().unwrap();
    let file = Arc::downgrade(file);
    PENDING_DRM_TIMERS.lock().push_back(if sequence {
        PendingDrmTimer::Sequence {
            user_data: pid,
            due_seq,
            file,
            _slot,
            pid,
        }
    } else {
        PendingDrmTimer::Vblank {
            signal: pid,
            due_seq,
            file,
            _slot,
            pid,
        }
    });
}

fn owners(jobs: &[Claimed]) -> std::vec::Vec<u64> {
    jobs.iter().map(|c| c.job.pid()).collect()
}

/// PAGE_FLIP through `flush_pending_flip_completions`: taken off the queue,
/// A exits before it is posted. It never reaches the fd (which another
/// process may still hold), its out-fence signals, the count and latch are
/// given back once, and B's flip taken in the same batch still completes.
#[test]
fn a_flip_taken_for_delivery_is_cancelled_when_its_process_exits() {
    let _serialised = super::test_globals::lock();
    reset();
    const A: u64 = 0x7e58_0a01;
    const B: u64 = 0x7e58_0b01;
    let (a, b) = (DrmFileState::new(), DrmFileState::new());
    let (fa, fb) = (syncobj::create(false), syncobj::create(false));
    queue_flip(&a, A, Some(fa));
    queue_flip(&b, B, Some(fb));

    let taken = take_queued_flips();
    assert_eq!(owners(&taken), vec![A, B]);
    assert!(PENDING_DRM_TIMERS.lock().is_empty());
    cancel_events_for_exit(A);
    assert_eq!(
        syncobj::query(fa),
        Some(1),
        "A's out-fence signaled by the cancel"
    );
    assert_eq!(syncobj::query(fb), Some(0), "B's still owed");
    assert_eq!(FLIPS_IN_FLIGHT.load(Ordering::Acquire), 1);
    assert!(FLIP_EVENT_PENDING.load(Ordering::Acquire));

    deliver_claimed(taken, None);
    assert!(!a.has_events(), "the cancelled flip was not posted");
    assert!(b.has_events(), "B's flip completed");
    assert_eq!(syncobj::query(fb), Some(1));
    assert_eq!(FLIPS_IN_FLIGHT.load(Ordering::Acquire), 0);
    assert!(!FLIP_EVENT_PENDING.load(Ordering::Acquire));
    assert_eq!(delivery_claim::in_delivery_len(), 0);
    syncobj::destroy(fa);
    syncobj::destroy(fb);
    reset();
}

/// VBLANK through `deliver_due_drm_timers`: due, taken, A exits, not sent.
/// B's due wait in the same batch and its not-yet-due one are untouched.
#[test]
fn a_due_vblank_wait_taken_for_delivery_is_cancelled_when_its_process_exits() {
    let _serialised = super::test_globals::lock();
    reset();
    const A: u64 = 0x7e58_0a02;
    const B: u64 = 0x7e58_0b02;
    let (a, b) = (DrmFileState::new(), DrmFileState::new());
    let now = vblank_seq_now();
    queue_wait(&a, A, now, false);
    queue_wait(&b, B, now, false);
    queue_wait(&b, B, now.wrapping_add(1_000), false);

    let taken = take_due_jobs(now, false);
    assert_eq!(owners(&taken), vec![A, B]);
    cancel_events_for_exit(A);
    deliver_claimed(taken, None);
    assert!(!a.has_events(), "A's vblank event was not sent");
    assert!(b.has_events(), "B's due vblank event was");
    assert_eq!(
        PENDING_DRM_TIMERS.lock().len(),
        1,
        "B's later wait stays queued"
    );
    assert_eq!(delivery_claim::in_delivery_len(), 0);
    reset();
}

/// CRTC_SEQUENCE through `send_pending_vblank_events_on_off` (CRTC off):
/// the dead process's `user_data` is not sent.
#[test]
fn a_sequence_event_taken_on_crtc_off_is_cancelled_when_its_process_exits() {
    let _serialised = super::test_globals::lock();
    reset();
    const A: u64 = 0x7e58_0a03;
    const B: u64 = 0x7e58_0b03;
    let (a, b) = (DrmFileState::new(), DrmFileState::new());
    let far = vblank_seq_now().wrapping_add(1_000);
    queue_wait(&a, A, far, true);
    queue_wait(&b, B, far, true);

    let taken = take_vblank_waits();
    assert_eq!(owners(&taken), vec![A, B]);
    cancel_events_for_exit(A);
    deliver_claimed(taken, None);
    assert!(!a.has_events(), "A's sequence event was not sent");
    assert!(b.has_events(), "B's was");
    assert_eq!(delivery_claim::in_delivery_len(), 0);
    reset();
}

/// The other order: the delivery wins the flip, then A exits mid-delivery.
/// The cancellation leaves it alone, so the count drops once (by the
/// delivery) and not twice; B's flip still counts.
#[test]
fn a_flip_whose_delivery_won_is_not_settled_again_by_the_cancel() {
    let _serialised = super::test_globals::lock();
    reset();
    const A: u64 = 0x7e58_0a04;
    const B: u64 = 0x7e58_0b04;
    let (a, b) = (DrmFileState::new(), DrmFileState::new());
    let fa = syncobj::create(false);
    queue_flip(&a, A, Some(fa));
    let mut taken = take_queued_flips();
    queue_flip(&b, B, None);
    assert_eq!(FLIPS_IN_FLIGHT.load(Ordering::Acquire), 2);

    let Claimed { job, guard } = taken.remove(0);
    assert!(guard.win_delivery());
    cancel_events_for_exit(A);
    assert_eq!(syncobj::query(fa), Some(0), "the cancel did not settle it");
    assert_eq!(FLIPS_IN_FLIGHT.load(Ordering::Acquire), 2);
    assert_eq!(PENDING_DRM_TIMERS.lock().len(), 1, "B's flip untouched");
    if let PendingDrmTimer::Flip {
        crtc_id,
        user_data,
        file,
        event,
        out_fence,
        ..
    } = job
    {
        complete_flip(crtc_id, user_data, file, event, out_fence);
    }
    drop(guard);
    assert_eq!(syncobj::query(fa), Some(1), "signaled by the delivery");
    assert!(a.has_events());
    assert_eq!(
        FLIPS_IN_FLIGHT.load(Ordering::Acquire),
        1,
        "dropped once, B's left"
    );
    assert!(FLIP_EVENT_PENDING.load(Ordering::Acquire));
    assert_eq!(delivery_claim::in_delivery_len(), 0);
    syncobj::destroy(fa);
    reset();
}

/// A file closing while its flip is taken for delivery cancels it the same
/// way (`cancel_pending_timers_for_file`).
#[test]
fn a_file_closing_cancels_its_flip_taken_for_delivery() {
    let _serialised = super::test_globals::lock();
    reset();
    let a = DrmFileState::new();
    let fa = syncobj::create(false);
    queue_flip(&a, 0x7e58_0a05, Some(fa));
    let taken = take_queued_flips();
    cancel_pending_timers_for_file(Arc::as_ptr(&a));
    assert_eq!(syncobj::query(fa), Some(1));
    assert_eq!(FLIPS_IN_FLIGHT.load(Ordering::Acquire), 0);
    deliver_claimed(taken, None);
    assert!(!a.has_events());
    assert_eq!(FLIPS_IN_FLIGHT.load(Ordering::Acquire), 0);
    syncobj::destroy(fa);
    reset();
}
