//! Timer jobs that have left [`PENDING_DRM_TIMERS`] to be delivered, and
//! are not delivered yet.
//!
//! Every path that delivers (`deliver_due_drm_timers`,
//! `flush_pending_flip_completions`, `send_pending_vblank_events_on_off`)
//! takes its jobs off the queue under the queue lock and posts them after
//! releasing it, because posting takes the file's event lock and wakes its
//! pollers. In between, a job was in neither place, so
//! [`cancel_pending_timers_where`] (a process exiting, a file closing) could
//! not see it: a dead process's flip, vblank or sequence event still went
//! out, onto the fd a process that inherited it still holds.
//!
//! Each job taken off the queue now gets a [`Claim`], registered here in the
//! same acquisition of the queue lock that took it. Cancellation looks at
//! the queue and at the claims, under that lock, so a job is always in one
//! place it can see. Delivery and cancellation then race on one atomic
//! transition of the claim: whichever moves it out of `TAKEN` owns the
//! job's ending. A cancelled flip's out-fence is signaled and its in-flight
//! count given back by the canceller and never by the deliverer; a
//! delivered one's by the delivery and never by the canceller. Exactly once
//! either way.

use super::*;
use core::sync::atomic::AtomicU8;

/// Off the queue, owned by nobody yet.
const TAKEN: u8 = 0;
/// The canceller won: the job must not be delivered.
const CANCELLED: u8 = 1;
/// The deliverer won: the job is being or has been delivered.
const DELIVERED: u8 = 2;

/// What cancellation needs to know about a job it can no longer reach.
pub(super) struct Claim {
    pid: u64,
    file: *const DrmFileState,
    /// `Some(out_fence)` for a flip: the canceller owes the fence and the
    /// in-flight count. `None` for a vblank or sequence event.
    flip: Option<Option<u32>>,
    /// The CRTC a flip completes ([`flip_in_delivery_on`]); 0 otherwise.
    crtc: u32,
    state: AtomicU8,
}

// SAFETY: `file` is only ever compared by address, never dereferenced.
unsafe impl Send for Claim {}
unsafe impl Sync for Claim {}

impl Claim {
    fn of(job: &PendingDrmTimer) -> Self {
        let (flip, crtc) = match job {
            PendingDrmTimer::Flip {
                out_fence, crtc_id, ..
            } => (Some(*out_fence), *crtc_id),
            _ => (None, 0),
        };
        Self {
            pid: job.pid(),
            file: job.file_ptr(),
            flip,
            crtc,
            state: AtomicU8::new(TAKEN),
        }
    }

    fn win(&self, to: u8) -> bool {
        self.state
            .compare_exchange(TAKEN, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

lazy_static::lazy_static! {
    /// Lock order: [`PENDING_DRM_TIMERS`] first, then this.
    static ref IN_DELIVERY: Mutex<Vec<Arc<Claim>>> = Mutex::new(Vec::new());
}

/// Takes the claim out of [`IN_DELIVERY`] when its job's delivery is over,
/// delivered or skipped.
pub(super) struct ClaimGuard(Arc<Claim>);

impl ClaimGuard {
    /// `true` when this delivery won the job and must post it; `false`
    /// when a cancellation got there first and the job is to be dropped
    /// unsent (the canceller already settled its fence and count).
    pub(super) fn win_delivery(&self) -> bool {
        self.0.win(DELIVERED)
    }
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        IN_DELIVERY.lock().retain(|c| !Arc::ptr_eq(c, &self.0));
    }
}

/// A job off the queue, with the claim delivery has to win before posting.
pub(super) struct Claimed {
    pub(super) job: PendingDrmTimer,
    pub(super) guard: ClaimGuard,
}

/// Register `jobs` as in delivery. Call it while still holding the
/// [`PENDING_DRM_TIMERS`] guard they came out of (`_held` is that guard's
/// queue), so no cancellation can run between the two.
pub(super) fn claim_all(
    _held: &VecDeque<PendingDrmTimer>,
    jobs: Vec<PendingDrmTimer>,
) -> Vec<Claimed> {
    if jobs.is_empty() {
        return Vec::new();
    }
    let mut registry = IN_DELIVERY.lock();
    jobs.into_iter()
        .map(|job| {
            let claim = Arc::new(Claim::of(&job));
            registry.push(claim.clone());
            Claimed {
                job,
                guard: ClaimGuard(claim),
            }
        })
        .collect()
}

/// Cancel the in-delivery jobs `doomed` picks (by owner pid and file) that
/// no delivery has won yet. Call it with the [`PENDING_DRM_TIMERS`] guard
/// held. Pushes each cancelled flip's out-fence onto `fences` and returns
/// how many flips it cancelled, for the caller to settle as it does the
/// queued ones.
pub(super) fn cancel_in_delivery(
    _held: &VecDeque<PendingDrmTimer>,
    doomed: impl Fn(u64, *const DrmFileState) -> bool,
    fences: &mut Vec<u32>,
) -> (usize, usize) {
    let mut cancelled = 0;
    let mut flips = 0;
    for claim in IN_DELIVERY.lock().iter() {
        if doomed(claim.pid, claim.file) && claim.win(CANCELLED) {
            cancelled += 1;
            if let Some(out_fence) = claim.flip {
                flips += 1;
                fences.extend(out_fence);
            }
        }
    }
    (cancelled, flips)
}

/// Whether a flip completion of `crtc` is off the queue and not finished:
/// being posted, or about to be. A cancelled one is not: its ending is the
/// canceller's and owes the CRTC nothing. Call it with the
/// [`PENDING_DRM_TIMERS`] guard held (`_held`).
pub(super) fn flip_in_delivery_on(_held: &VecDeque<PendingDrmTimer>, crtc: u32) -> bool {
    IN_DELIVERY
        .lock()
        .iter()
        .any(|c| c.flip.is_some() && c.crtc == crtc && c.state.load(Ordering::Acquire) != CANCELLED)
}

/// How many flip completions are off the queue and not cancelled (see
/// [`flip_in_delivery_on`]). Call it with the [`PENDING_DRM_TIMERS`] guard
/// held (`_held`).
pub(super) fn flips_in_delivery(_held: &VecDeque<PendingDrmTimer>) -> usize {
    IN_DELIVERY
        .lock()
        .iter()
        .filter(|c| c.flip.is_some() && c.state.load(Ordering::Acquire) != CANCELLED)
        .count()
}

/// Jobs taken off the queue and not yet finished; tests only.
#[cfg(test)]
pub(super) fn in_delivery_len() -> usize {
    IN_DELIVERY.lock().len()
}
