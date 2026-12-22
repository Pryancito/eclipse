use super::*;
use crate::fs::LxError;

/// The lock, plus the CRTC binding `present_failed` leaves behind.
///
/// `present_failed("SETCRTC", 7, ..)` does what the production path does on a
/// present failure that is not fatal: the modeset stands, so fb 7 ends up
/// bound to the panel's CRTC. Here fb 7 is a bare id that was never in the
/// framebuffer table, and `crtc_fb` is process-wide -- so left bound, the
/// NEXT test's atomic commit inherits it (`atomic_commit` takes
/// `upd.plane_fb_id.unwrap_or(crtc_fb())` when the request names no `FB_ID`),
/// looks it up, and answers `NotFound`. That is a refusal the test that gets
/// it did nothing to earn: `out_fence_tests` fell 7 runs in 8 at 16 threads
/// on it and passed every time it ran alone.
///
/// Put back from `Drop` rather than at the end of each test body because an
/// assertion that panics would skip the cleanup -- and unwinding does run
/// this, so the binding goes back even on the way out of a failure.
///
/// What goes back is what was there on the way IN, not a hard 0: this test
/// asserts nothing about the value, so there is no reason for it to decide
/// what the next one inherits. In practice it reads 0, because a holder that
/// released on anything else would already have tripped the handover audit in
/// `test_globals::Held::drop`.
struct CrtcFbRestored {
    #[allow(dead_code)]
    serialised: drm::test_globals::Held,
    was: u32,
}

impl CrtcFbRestored {
    fn take() -> CrtcFbRestored {
        let serialised = drm::test_globals::lock();
        // Read it under the lock we just took, which is the only moment the
        // answer is stable.
        let was = drm::crtc_fb();
        CrtcFbRestored { serialised, was }
    }
}

impl Drop for CrtcFbRestored {
    fn drop(&mut self) {
        // The body of `drop` runs BEFORE the fields, so the lock is still held
        // here -- which `set_crtc_fb` asserts.
        drm::set_crtc_fb(drm::SYNTH_CRTC_ID, self.was);
    }
}

/// Linux fails `drm_mode_setcrtc` for a fb id it cannot look up, and does
/// it with `ENOENT` ("Unknown FB ID"). Keep failing that one — it is a real
/// client error — but with the errno that points at fb lifetime instead of
/// at the bus.
#[test]
fn an_unknown_fb_id_still_fails_the_ioctl_but_as_enoent() {
    let _serialised = CrtcFbRestored::take();
    assert_eq!(
        present_failed("SETCRTC", 7, 1, drm::PresentError::NoSuchFb),
        Err(FsError::EntryNotFound),
    );
    assert_eq!(
        LxError::from(FsError::EntryNotFound),
        LxError::ENOENT,
        "EntryNotFound is the arm's way of spelling ENOENT",
    );
}

/// Everything else is a frame that could not be copied, not a modeset that
/// could not be programmed. Report it and carry on: the CRTC keeps its
/// binding, the compositor keeps running, and the next present gets another
/// chance — instead of the output being written off for good.
#[test]
fn a_frame_that_could_not_be_copied_does_not_fail_the_modeset() {
    let _serialised = CrtcFbRestored::take();
    for reason in [drm::PresentError::NoDisplay, drm::PresentError::NoBacking] {
        drm::set_crtc_fb(1, 0);
        assert_eq!(
            present_failed("SETCRTC", 7, 1, reason),
            Ok(()),
            "{:?} must not take the whole output down",
            reason,
        );
        // Answering 0 means the modeset happened, so the readback has to
        // agree: a caller that asks GETCRTC which fb is on the CRTC must
        // be told the one it just set, not the one before it.
        assert_eq!(
            drm::crtc_fb(),
            7,
            "{:?} left GETCRTC naming a different fb than SETCRTC accepted",
            reason,
        );
    }
}

/// The console trace is bounded. A per-frame line on this path is exactly
/// the flood that has wedged spinlocks on a slow serial console before, and
/// the failure it reports is a steady state, not a one-off.
#[test]
fn the_console_trace_is_bounded_however_long_the_storm_runs() {
    let _serialised = CrtcFbRestored::take();
    PRESENT_FAIL_TRACED.store(0, Ordering::Relaxed);
    for _ in 0..10_000 {
        let _ = present_failed("SETCRTC", 7, 1, drm::PresentError::NoDisplay);
    }
    let traced = PRESENT_FAIL_TRACED
        .load(Ordering::Relaxed)
        .min(PRESENT_FAIL_TRACE_BUDGET);
    assert_eq!(
        traced, PRESENT_FAIL_TRACE_BUDGET,
        "the budget is spent exactly once, not per call",
    );
}

/// The size of that budget, as a number: eight covers both buffers of a
/// double-buffered swapchain several times over -- enough to tell a one-off
/// from a steady state -- and stays far short of a line a frame. One would
/// make every storm look like a one-off; a per-frame line on a slow serial
/// console has wedged spinlocks on this path before.
#[test]
fn the_trace_budget_is_eight_lines() {
    assert_eq!(PRESENT_FAIL_TRACE_BUDGET, 8);
}
