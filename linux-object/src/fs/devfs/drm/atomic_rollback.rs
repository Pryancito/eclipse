//! Undoing an atomic commit whose present failed. Out of `drm.rs` for its
//! size ceiling.

use super::panel_mode::ModeBefore;
use super::*;

/// What [`atomic_commit`] saves before its commit phase, so a commit that
/// fails at the present is all-or-nothing the way Linux's is: the atomic
/// state, the plane's fb, the mode blob, the CRTC's enable, whether it was
/// off (`CRTC_BLANKED`: `ACTIVE = 0` and the present itself change it), and
/// -- when the
/// commit sets another mode -- the mode the panel scanned out before.
pub(super) struct Rollback {
    pub(super) atomic: AtomicKmsState,
    crtc_fb: u32,
    blob: Option<(u32, Vec<u8>)>,
    enabled: bool,
    blanked: bool,
    mode: Option<ModeBefore>,
}

impl Rollback {
    /// Take it before anything changes, the modeset included. `modeset`:
    /// whether this commit will set another mode on the panel.
    pub(super) fn capture(modeset: bool) -> Rollback {
        let (atomic, crtc_fb, blob) = {
            let state = DRM_STATE.lock();
            let blob_id = state.atomic.mode_blob_id;
            let blob = state
                .blobs
                .iter()
                .find(|b| b.id == blob_id)
                .map(|b| (b.id, b.data.clone()));
            (state.atomic, state.crtc_fb.panel(), blob)
        };
        // With no DRM lock held: it reads the driver's modes.
        let mode = modeset
            .then(|| ModeBefore::capture(blob.as_ref().map(|(_, d)| d.as_slice()), crtc_fb))
            .flatten();
        Rollback {
            atomic,
            crtc_fb,
            blob,
            enabled: crtc_enabled(),
            blanked: crtc_blanked(),
            mode,
        }
    }

    /// Put it all back: the panel's mode first (a driver call, no lock
    /// held), then the DRM state that describes it, and the blank last, so
    /// it goes by the fb just put back.
    pub(super) fn restore(self) {
        if let Some(mode) = self.mode {
            mode.revert();
        }
        restore_atomic_state((self.atomic, self.crtc_fb, self.blob));
        set_crtc_enabled(self.enabled);
        if !self.blanked && crtc_blanked() {
            // The commit turned the CRTC off (`ACTIVE = 0`): back on, with
            // the fb its plane holds again, as `ACTIVE = 1` does.
            let _ = crtc_relight();
        }
        // On or off as before, whatever the present or the relight left:
        // a failed present had un-blanked a CRTC that was off.
        set_crtc_blanked(self.blanked);
    }
}

/// Put back the atomic state, the plane's fb and the mode blob.
fn restore_atomic_state(saved: (AtomicKmsState, u32, Option<(u32, Vec<u8>)>)) {
    let (atomic, crtc_fb, blob) = saved;
    let mut state = DRM_STATE.lock();
    state.atomic = atomic;
    state.crtc_fb.set(PANEL_CARD, crtc_fb);
    if let Some((id, data)) = blob {
        if let Some(existing) = state.blobs.iter_mut().find(|b| b.id == id) {
            existing.data = data;
        }
    }
    drop(state);
    reset_vblank_period();
    if atomic.mode_blob_id != 0 {
        if let Some(data) = get_blob(atomic.mode_blob_id) {
            set_vblank_period_from_modeinfo(&data);
        }
    }
}
