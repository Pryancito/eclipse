//! A failed `ATOMIC_COMMIT` is all-or-nothing for the panel too: the mode
//! the driver scans out (and `SET_MODE` with it) and the CRTC's blank go
//! back with the atomic state, as in Linux, where nothing reaches the
//! hardware unless the whole commit does.

extern crate std;
use super::*;
use crate::fs::devfs::kms_emu::{self, EmuGpu};
use zcore_drivers::scheme::drm::DisplayMode;

fn mode(width: u32, height: u32, refresh_hz: u32, preferred: bool) -> DisplayMode {
    DisplayMode {
        width,
        height,
        refresh_hz,
        pixel_clock_khz: 1,
        preferred,
    }
}

fn mode_blob(w: u16, h: u16, hz: u32) -> u32 {
    let mut m = alloc::vec![0u8; 68];
    m[0..4].copy_from_slice(&1000u32.to_ne_bytes());
    m[4..6].copy_from_slice(&w.to_ne_bytes());
    m[14..16].copy_from_slice(&h.to_ne_bytes());
    m[24..28].copy_from_slice(&hz.to_ne_bytes());
    create_blob(m, true)
}

/// A framebuffer of `w`x`h`; `driver_fb` is the driver's own id (a flip
/// the emulated GPU takes), `None` for one with no backing at all, whose
/// present fails.
fn plant_fb(id: u32, w: u32, h: u32, driver_fb: Option<u32>) {
    let mut state = DRM_STATE.lock();
    state.framebuffers.retain(|fb| fb.id != id);
    state.framebuffers.push(DrmFramebuffer {
        pixel_format: DRM_FORMAT_XRGB8888,
        id,
        driver_fb_id: driver_fb,
        gem_handle_id: 0,
        width: w,
        height: h,
        pitch: w * 4,
        phys_addr: 0,
        size: (w * h * 4) as usize,
        layout: ScanoutLayout::Linear,
        owner: 0,
    });
}

/// Back to a boot-like state, whatever the test left.
fn clean(fbs: &[u32]) {
    let mut state = DRM_STATE.lock();
    state.framebuffers.retain(|fb| !fbs.contains(&fb.id));
    state.crtc_fb.set(PANEL_CARD, 0);
    state.atomic = AtomicKmsState::default();
    drop(state);
    super::panel_mode::reset_for_test();
}

/// A full modeset commit of `w`x`h`@`hz` scanning out `fb`.
fn modeset(w: u16, h: u16, hz: u32, fb: u32) -> AtomicUpdate {
    AtomicUpdate {
        plane_fb_id: Some(fb),
        plane_crtc_id: Some(SYNTH_CRTC_ID),
        connector_crtc_id: Some(SYNTH_CRTC_ID),
        mode_blob: Some(mode_blob(w, h, hz)),
        active: Some(true),
        crtc_w: Some(w as u32),
        crtc_h: Some(h as u32),
        src_w: Some((w as u32) << 16),
        src_h: Some((h as u32) << 16),
        ..AtomicUpdate::default()
    }
}

/// The panel is at A (32x8@75, a mode a client set, not the firmware's),
/// a commit sets B (48x12) and its present fails: the driver is told to go
/// back to A, at A's refresh rate, `panel_mode()` says A again, the atomic
/// state is the one from before, and B still needs a modeset.
#[test]
fn a_failed_commit_puts_the_panel_back_in_its_mode() {
    let screen = kms_emu::attach(64, 16);
    super::panel_mode::reset_for_test();
    let gpu = screen.attach_gpu(
        EmuGpu::hardware_kms("emu-nvkms")
            .console_at(0x17, 0x00)
            .with_modes(&[
                mode(64, 16, 60, true),
                mode(32, 8, 75, false),
                mode(48, 12, 50, false),
            ]),
    );
    const BAD: u32 = 4_301;
    plant_fb(BAD, 48, 12, None);

    // Mode A, as an earlier commit left it.
    assert_eq!(set_mode(32, 8, 75, 0, false), Ok(()));
    let a = mode_blob(32, 8, 75);
    {
        let mut state = DRM_STATE.lock();
        state.atomic = AtomicKmsState::default();
        state.atomic.mode_blob_id = a;
        state.atomic.active = true;
    }
    let before = atomic_snapshot();
    let (blanked, enabled) = (crtc_blanked(), crtc_enabled());

    let file = DrmFileState::new();
    let r = atomic_commit(
        &modeset(48, 12, 50, BAD),
        false,
        true,
        false,
        0,
        &file,
        None,
    );

    let modesets = gpu.modesets();
    let after = atomic_snapshot();
    let panel = panel_mode();
    let b_needs_modeset = needs_modeset(48, 12);
    let state = (crtc_blanked(), crtc_enabled());
    clean(&[BAD]);

    assert_eq!(
        r,
        Err(AtomicError::Device),
        "the present had nothing to show"
    );
    assert_eq!(
        modesets,
        [(32, 8, 75, 0), (48, 12, 50, 0), (32, 8, 75, 0)],
        "B was set, then A put back at A's refresh rate"
    );
    assert_eq!(panel, Some((32, 8)), "SET_MODE is A again");
    assert!(
        b_needs_modeset,
        "so the next commit of B is a modeset again"
    );
    assert_eq!(after.0.mode_blob_id, before.0.mode_blob_id);
    assert_eq!(after.0.active, before.0.active);
    assert_eq!(after.1, before.1, "the CRTC's fb");
    assert_eq!(state, (blanked, enabled), "the blank and the enable");
}

/// From the firmware's mode, the revert clears `SET_MODE` again rather
/// than recording the firmware's size as a client's mode.
#[test]
fn a_failed_commit_from_the_firmware_mode_clears_set_mode() {
    let screen = kms_emu::attach(64, 16);
    super::panel_mode::reset_for_test();
    let gpu = screen.attach_gpu(
        EmuGpu::hardware_kms("emu-nvkms")
            .console_at(0x17, 0x00)
            .with_modes(&[mode(64, 16, 60, true), mode(32, 8, 75, false)]),
    );
    const BAD: u32 = 4_302;
    plant_fb(BAD, 32, 8, None);
    let file = DrmFileState::new();
    let r = atomic_commit(&modeset(32, 8, 75, BAD), false, true, false, 0, &file, None);
    let modesets = gpu.modesets();
    let panel = panel_mode();
    clean(&[BAD]);
    assert_eq!(r, Err(AtomicError::Device));
    assert_eq!(
        modesets,
        [(32, 8, 75, 0), (64, 16, 60, 0)],
        "no blob: the driver's own refresh rate for the firmware's size"
    );
    assert_eq!(panel, Some((64, 16)));
}

/// And a commit that goes through leaves the hardware, `SET_MODE` and the
/// atomic properties all describing B, with no revert.
#[test]
fn a_good_commit_leaves_everything_in_the_new_mode() {
    let screen = kms_emu::attach(64, 16);
    super::panel_mode::reset_for_test();
    let gpu = screen.attach_gpu(
        EmuGpu::hardware_kms("emu-nvkms")
            .console_at(0x17, 0x00)
            .with_modes(&[mode(64, 16, 60, true), mode(32, 8, 75, false)]),
    );
    const GOOD: u32 = 4_303;
    plant_fb(GOOD, 32, 8, Some(77));
    let file = DrmFileState::new();
    let r = atomic_commit(
        &modeset(32, 8, 75, GOOD),
        false,
        true,
        false,
        0,
        &file,
        None,
    );
    let modesets = gpu.modesets();
    let panel = panel_mode();
    let (state, fb) = atomic_snapshot();
    let mode = get_blob(state.mode_blob_id);
    let still_needs = needs_modeset(32, 8);
    let blanked = crtc_blanked();
    clean(&[GOOD]);
    assert_eq!(r, Ok(()));
    assert_eq!(modesets, [(32, 8, 75, 77)], "B only, never reverted");
    assert_eq!(panel, Some((32, 8)));
    assert!(!still_needs);
    assert!(state.active);
    assert_eq!(fb, GOOD);
    let mode = mode.expect("MODE_ID holds B");
    assert_eq!(u16::from_ne_bytes([mode[4], mode[5]]), 32);
    assert_eq!(u16::from_ne_bytes([mode[14], mode[15]]), 8);
    assert!(!blanked);
}

/// The panel's own mode, for the blank tests: no modeset involved.
fn panel_blob() -> u32 {
    mode_blob(32, 8, 60)
}

/// Off, a commit turns it on with an fb that cannot be shown: still off.
/// The present un-blanks before it fails, and the rollback put that back.
#[test]
fn a_failed_commit_leaves_an_off_crtc_off() {
    let _screen = kms_emu::attach(32, 8);
    const BAD: u32 = 4_304;
    plant_fb(BAD, 32, 8, None);
    let blob = panel_blob();
    {
        let mut state = DRM_STATE.lock();
        state.atomic = AtomicKmsState::default();
        state.atomic.mode_blob_id = blob;
    }
    set_crtc_blanked(true);
    let file = DrmFileState::new();
    let upd = AtomicUpdate {
        plane_fb_id: Some(BAD),
        plane_crtc_id: Some(SYNTH_CRTC_ID),
        active: Some(true),
        crtc_w: Some(32),
        crtc_h: Some(8),
        src_w: Some(32 << 16),
        src_h: Some(8 << 16),
        ..AtomicUpdate::default()
    };
    let r = atomic_commit(&upd, false, true, false, 0, &file, None);
    let blanked = crtc_blanked();
    let (state, fb) = atomic_snapshot();
    clean(&[BAD]);
    assert_eq!(r, Err(AtomicError::Device));
    assert!(blanked, "the CRTC was off and the commit failed");
    assert!(!state.active);
    assert_eq!(fb, 0);
}

/// On, a commit with ACTIVE = 0 and an fb that cannot be shown: still on.
#[test]
fn a_failed_commit_leaves_an_on_crtc_on() {
    let _screen = kms_emu::attach(32, 8);
    const BAD: u32 = 4_305;
    plant_fb(BAD, 32, 8, None);
    let blob = panel_blob();
    {
        let mut state = DRM_STATE.lock();
        state.atomic = AtomicKmsState::default();
        state.atomic.mode_blob_id = blob;
        state.atomic.active = true;
    }
    assert!(!crtc_blanked());
    let file = DrmFileState::new();
    let upd = AtomicUpdate {
        plane_fb_id: Some(BAD),
        plane_crtc_id: Some(SYNTH_CRTC_ID),
        active: Some(false),
        crtc_w: Some(32),
        crtc_h: Some(8),
        src_w: Some(32 << 16),
        src_h: Some(8 << 16),
        ..AtomicUpdate::default()
    };
    let r = atomic_commit(&upd, false, true, false, 0, &file, None);
    let blanked = crtc_blanked();
    let (state, _) = atomic_snapshot();
    let enabled = crtc_enabled();
    clean(&[BAD]);
    assert_eq!(r, Err(AtomicError::Device));
    assert!(!blanked, "the CRTC was on and the commit failed");
    assert!(state.active);
    assert!(enabled);
}

/// Off, a relight of an fb that cannot be shown (ACTIVE 0 -> 1, no new
/// fb): `crtc_relight` fails and the CRTC stays off.
#[test]
fn a_failed_relight_leaves_the_crtc_off() {
    let _screen = kms_emu::attach(32, 8);
    const BAD: u32 = 4_306;
    plant_fb(BAD, 32, 8, None);
    let blob = panel_blob();
    {
        let mut state = DRM_STATE.lock();
        state.atomic = AtomicKmsState::default();
        state.atomic.mode_blob_id = blob;
        state.crtc_fb.set(PANEL_CARD, BAD);
    }
    set_crtc_blanked(true);
    let file = DrmFileState::new();
    let upd = AtomicUpdate {
        active: Some(true),
        ..AtomicUpdate::default()
    };
    let r = atomic_commit(&upd, false, true, false, 0, &file, None);
    let blanked = crtc_blanked();
    let (state, fb) = atomic_snapshot();
    clean(&[BAD]);
    assert_eq!(r, Err(AtomicError::Device));
    assert!(blanked);
    assert!(!state.active);
    assert_eq!(fb, BAD);
}

/// Good commits: ACTIVE = 1 ends on, ACTIVE = 0 ends off, and the blank,
/// the enable, the atomic state and the fb agree after each.
#[test]
fn good_commits_turn_the_crtc_on_and_off() {
    let _screen = kms_emu::attach(32, 8);
    let blob = panel_blob();
    {
        let mut state = DRM_STATE.lock();
        state.atomic = AtomicKmsState::default();
        state.atomic.mode_blob_id = blob;
    }
    set_crtc_blanked(true);
    let file = DrmFileState::new();
    let on = AtomicUpdate {
        active: Some(true),
        ..AtomicUpdate::default()
    };
    let r_on = atomic_commit(&on, false, true, false, 0, &file, None);
    let after_on = (crtc_blanked(), crtc_enabled(), atomic_snapshot());
    let off = AtomicUpdate {
        active: Some(false),
        ..AtomicUpdate::default()
    };
    let r_off = atomic_commit(&off, false, true, false, 0, &file, None);
    let after_off = (crtc_blanked(), crtc_enabled(), atomic_snapshot());
    clean(&[]);
    set_crtc_blanked(false);
    assert_eq!(r_on, Ok(()));
    assert!(!after_on.0, "on");
    assert!(after_on.1);
    assert!(after_on.2 .0.active);
    assert_eq!(after_on.2 .1, 0);
    assert_eq!(r_off, Ok(()));
    assert!(after_off.0, "off");
    assert!(after_off.1, "MODE_ID stays: still enabled, just inactive");
    assert!(!after_off.2 .0.active);
    assert_eq!(after_off.2 .1, 0);
}

/// The panel is at A (32x8@75) with A's blob committed, and a commit names a
/// MODE_ID for B (48x12) without `DRM_MODE_ATOMIC_ALLOW_MODESET`. In Linux
/// a mode that differs from the one committed is `mode_changed`, a full
/// modeset, and without the flag `drm_atomic_check_only` answers EINVAL
/// ("requires full modeset"). The driver must not be asked for B, neither
/// to try it nor to set it.
#[test]
fn a_mode_change_between_two_modes_needs_allow_modeset() {
    let screen = kms_emu::attach(64, 16);
    super::panel_mode::reset_for_test();
    let gpu = screen.attach_gpu(
        EmuGpu::hardware_kms("emu-nvkms")
            .console_at(0x17, 0x00)
            .with_modes(&[
                mode(64, 16, 60, true),
                mode(32, 8, 75, false),
                mode(48, 12, 50, false),
            ]),
    );
    const FB: u32 = 4_310;
    plant_fb(FB, 48, 12, Some(78));
    assert_eq!(set_mode(32, 8, 75, 0, false), Ok(()));
    let a = mode_blob(32, 8, 75);
    {
        let mut state = DRM_STATE.lock();
        state.atomic = AtomicKmsState::default();
        state.atomic.mode_blob_id = a;
        state.atomic.active = true;
    }
    let file = DrmFileState::new();
    let upd = AtomicUpdate {
        mode_blob: Some(mode_blob(48, 12, 50)),
        ..modeset(48, 12, 50, FB)
    };
    let tested = atomic_commit(&upd, true, false, false, 0, &file, None);
    let r = atomic_commit(&upd, false, false, false, 0, &file, None);
    let modesets = gpu.modesets();
    let panel = panel_mode();
    let after = atomic_snapshot();
    clean(&[FB]);

    assert_eq!(tested, Err(AtomicError::Invalid), "TEST_ONLY says no too");
    assert_eq!(r, Err(AtomicError::Invalid), "a modeset without the flag");
    assert_eq!(modesets, [(32, 8, 75, 0)], "B never reached the driver");
    assert_eq!(panel, Some((32, 8)));
    assert_eq!(after.0.mode_blob_id, a, "MODE_ID still A");
}

/// Same size, another refresh rate: `drm_mode_equal` compares the clock and
/// every timing, so this is a modeset too and wants the flag.
#[test]
fn a_refresh_only_mode_change_needs_allow_modeset() {
    let _screen = kms_emu::attach(32, 8);
    super::panel_mode::reset_for_test();
    const FB: u32 = 4_311;
    plant_fb(FB, 32, 8, Some(79));
    let a = mode_blob(32, 8, 60);
    {
        let mut state = DRM_STATE.lock();
        state.atomic = AtomicKmsState::default();
        state.atomic.mode_blob_id = a;
        state.atomic.active = true;
    }
    let file = DrmFileState::new();
    let mut b = alloc::vec![0u8; 68];
    b[0..4].copy_from_slice(&2000u32.to_ne_bytes());
    b[4..6].copy_from_slice(&32u16.to_ne_bytes());
    b[14..16].copy_from_slice(&8u16.to_ne_bytes());
    b[24..28].copy_from_slice(&120u32.to_ne_bytes());
    let b = create_blob(b, true);
    let upd = AtomicUpdate {
        mode_blob: Some(b),
        ..modeset(32, 8, 120, FB)
    };
    let r = atomic_commit(&upd, true, false, false, 0, &file, None);
    let with_flag = atomic_commit(&upd, true, true, false, 0, &file, None);
    clean(&[FB]);
    assert_eq!(r, Err(AtomicError::Invalid));
    assert_eq!(with_flag, Ok(()));
}

/// And a new blob holding the very mode already committed is no modeset
/// (`drm_mode_equal` ignores the name and the blob id): wlroots makes a
/// fresh MODE_ID blob for every commit and only sets the flag when the mode
/// really changes.
#[test]
fn the_same_mode_in_a_new_blob_needs_no_allow_modeset() {
    let _screen = kms_emu::attach(32, 8);
    super::panel_mode::reset_for_test();
    const FB: u32 = 4_312;
    plant_fb(FB, 32, 8, Some(80));
    let a = mode_blob(32, 8, 60);
    {
        let mut state = DRM_STATE.lock();
        state.atomic = AtomicKmsState::default();
        state.atomic.mode_blob_id = a;
        state.atomic.active = true;
    }
    let file = DrmFileState::new();
    let upd = modeset(32, 8, 60, FB);
    let r = atomic_commit(&upd, true, false, false, 0, &file, None);
    clean(&[FB]);
    assert_eq!(r, Ok(()));
}
