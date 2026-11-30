use super::*;

/// The latch. There is no display backend in a host test, so what is
/// observable here is the state every consumer reads: whether the CRTC
/// counts as off, and whether the kernel's own repaints are suppressed.
#[test]
fn the_crtc_stays_off_until_something_presents() {
    let _serialised = super::test_globals::lock();
    set_crtc_blanked(false);
    assert!(!crtc_blanked());

    set_crtc_blanked(true);
    assert!(crtc_blanked(), "DPMS off / SETCRTC(fb=0) turns it off");
    // Idempotent: a compositor that writes DPMS off twice must not repaint.
    set_crtc_blanked(true);
    assert!(crtc_blanked());

    set_crtc_blanked(false);
    assert!(!crtc_blanked(), "and DPMS on turns it back on");
}

/// A commit that fails at the present must leave nothing behind. Applying
/// first and failing afterwards left `ACTIVE` and `MODE_ID` describing a
/// modeset that never reached the screen, so wlroots' next commit saw an
/// empty diff and never retried.
///
/// Through `atomic_commit` itself, with a framebuffer whose present fails
/// (no backing), so the snapshot and the restore are the commit's own. This
/// used to mutate the state by hand and call `restore_atomic_state` from
/// the test, which stays green with either restore taken out of the commit.
#[test]
fn a_failed_commit_leaves_the_state_exactly_as_it_was() {
    let _screen = crate::fs::devfs::kms_emu::attach(32, 8);
    const FB: u32 = 4_243;
    {
        let mut state = DRM_STATE.lock();
        state.framebuffers.retain(|fb| fb.id != FB);
        state.framebuffers.push(DrmFramebuffer {
            pixel_format: DRM_FORMAT_XRGB8888,
            id: FB,
            driver_fb_id: None,
            gem_handle_id: 0,
            width: 32,
            height: 8,
            pitch: 128,
            phys_addr: 0,
            size: 32 * 8 * 4,
            layout: ScanoutLayout::Linear,
            owner: 0,
        });
        state.atomic = AtomicKmsState::default();
        state.atomic.crtc_w = 16;
        state.crtc_fb.set(PANEL_CARD, 0);
    }
    let before = {
        let state = DRM_STATE.lock();
        let a = &state.atomic;
        (a.active, a.mode_blob_id, a.crtc_w, state.crtc_fb.panel())
    };
    let enabled_before = crtc_enabled();
    // The panel's own mode, so the check needs no modeset of the panel.
    let mut mode = alloc::vec![0u8; 68];
    mode[0..4].copy_from_slice(&1000u32.to_ne_bytes());
    mode[4..6].copy_from_slice(&32u16.to_ne_bytes());
    mode[14..16].copy_from_slice(&8u16.to_ne_bytes());
    mode[24..28].copy_from_slice(&60u32.to_ne_bytes());
    let blob = create_blob(mode, true);
    let upd = AtomicUpdate {
        plane_fb_id: Some(FB),
        plane_crtc_id: Some(SYNTH_CRTC_ID),
        connector_crtc_id: Some(SYNTH_CRTC_ID),
        mode_blob: Some(blob),
        active: Some(true),
        crtc_w: Some(32),
        crtc_h: Some(8),
        src_w: Some(32 << 16),
        src_h: Some(8 << 16),
        ..AtomicUpdate::default()
    };
    let file = DrmFileState::new();
    let r = atomic_commit(&upd, false, true, false, 0, &file, None);
    let after = {
        let state = DRM_STATE.lock();
        let a = &state.atomic;
        (a.active, a.mode_blob_id, a.crtc_w, state.crtc_fb.panel())
    };
    let enabled_after = crtc_enabled();
    let mut state = DRM_STATE.lock();
    state.framebuffers.retain(|fb| fb.id != FB);
    state.crtc_fb.set(PANEL_CARD, 0);
    state.atomic = AtomicKmsState::default();
    drop(state);
    assert_eq!(
        r,
        Err(AtomicError::Device),
        "the present had nothing to show"
    );
    assert_eq!(
        after, before,
        "ACTIVE, MODE_ID, the plane geometry and the CRTC's fb"
    );
    assert_eq!(enabled_after, enabled_before, "and the CRTC's enable");
}
