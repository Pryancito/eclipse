//! Atomic KMS on a card other than the panel's: wlroots' whole sequence on
//! the second card, through the ioctl.
//!
//! In Linux every `drm_device` is atomic with its own CRTCs, planes and
//! connectors, and a commit on `card1` touches `card1` only. Here the atomic
//! arm knew the panel's synthetic CRTC alone: a commit on the second card
//! naming that card's own CRTC was ENOENT ("not the synthetic CRTC"), and
//! one that named no CRTC (the disable wlroots sends for an unused output)
//! was applied to the PANEL's state, turning the panel's pipe off. The
//! CRTC properties wlroots reads back on the second card were the panel's
//! too. So on a two-GPU box labwc could not run atomic, fell back to legacy
//! KMS and offered no linux-drm-syncobj, which is what makes Xwayland copy
//! (one frame of latency per present) instead of flipping.
use super::gl_client_sequence_tests::Client;
use super::modeinfo::make_modeinfo;
use super::out_fence_tests::{commit, Request};
use super::*;
use crate::fs::devfs::kms_emu::{self, EmuGpu};
use alloc::vec::Vec;
use zcore_drivers::scheme::drm::DisplayMode;

const CRTC: u32 = 0x7711;
const CONN: u32 = 0x7712;
const PLANE: u32 = 0x7713;
const EVENT: u32 = 0x01; // DRM_MODE_PAGE_FLIP_EVENT
const NONBLOCK: u32 = 0x0200; // DRM_MODE_ATOMIC_NONBLOCK

/// Drops the node table however the test ends, before the `Screen`.
struct NodeTable;
impl Drop for NodeTable {
    fn drop(&mut self) {
        drm::clear_gpu_nodes_for_test();
    }
}

struct TwoCards {
    _table: NodeTable,
    console: kms_emu::Gpu,
    other: kms_emu::Gpu,
    other_minor: u32,
    _screen: kms_emu::Screen,
}

fn two_cards() -> TwoCards {
    let screen = kms_emu::attach(32, 8);
    drm::set_atomic_enabled(true);
    let table = NodeTable;
    let console = screen.attach_gpu(EmuGpu::new("emu-panel").console_at(0x01, 0x00));
    let other = screen.attach_gpu(
        EmuGpu::new("emu-second")
            .compute_at(0x65, 0x00)
            .with_ids(CRTC, CONN, PLANE)
            .with_modes(&[DisplayMode {
                width: 64,
                height: 16,
                refresh_hz: 60,
                pixel_clock_khz: 148_500,
                preferred: true,
            }]),
    );
    other.set_own_display(true);
    drm::build_gpu_nodes();
    let other_minor = drm::gpu_nodes()
        .iter()
        .find(|n| other.is_driver(&n.driver))
        .map(|n| n.card_minor())
        .expect("the second card has a node");
    TwoCards {
        _table: table,
        console,
        other,
        other_minor,
        _screen: screen,
    }
}

fn atomic_on(minor: u32) -> Client {
    let c = Client::open(minor);
    let mut cap: [u64; 2] = [DRM_CLIENT_CAP_ATOMIC, 1];
    c.ioctl(DRM_IOCTL_SET_CLIENT_CAP, &mut cap)
        .expect("SET_CLIENT_CAP ATOMIC");
    c
}

fn mode_blob(c: &Client, w: u32, h: u32) -> u32 {
    let m = make_modeinfo(w, h);
    let mut blob = DrmModeCreateBlob {
        data: m.as_ptr() as u64,
        length: m.len() as u32,
        blob_id: 0,
    };
    c.ioctl(DRM_IOCTL_MODE_CREATEPROPBLOB, &mut blob)
        .expect("CREATEPROPBLOB");
    blob.blob_id
}

/// wlroots' commit for a lit output: connector routed, mode and ACTIVE on
/// the CRTC, the primary plane covering the mode.
fn lit(crtc: u32, conn: u32, plane: u32, blob: u32, fb: u32, w: u32, h: u32) -> Request {
    Request::new(
        &[conn, crtc, plane],
        &[1, 2, 10],
        &[
            PROP_CRTC_ID,
            PROP_MODE_ID,
            PROP_ACTIVE,
            PROP_FB_ID,
            PROP_CRTC_ID,
            PROP_SRC_X,
            PROP_SRC_Y,
            PROP_SRC_W,
            PROP_SRC_H,
            PROP_CRTC_X,
            PROP_CRTC_Y,
            PROP_CRTC_W,
            PROP_CRTC_H,
        ],
        &[
            crtc as u64,
            blob as u64,
            1,
            fb as u64,
            crtc as u64,
            0,
            0,
            (w as u64) << 16,
            (h as u64) << 16,
            0,
            0,
            w as u64,
            h as u64,
        ],
    )
}

/// wlroots' `dealloc_crtc` commit.
fn disable(crtc: u32, conn: u32, plane: u32) -> Request {
    Request::new(
        &[conn, crtc, plane],
        &[1, 2, 2],
        &[
            PROP_CRTC_ID,
            PROP_MODE_ID,
            PROP_ACTIVE,
            PROP_FB_ID,
            PROP_CRTC_ID,
        ],
        &[0, 0, 0, 0, 0],
    )
}

fn props_of(c: &Client, obj: u32, obj_type: u32) -> Vec<(u32, u64)> {
    let mut ids = [0u32; 32];
    let mut vals = [0u64; 32];
    let mut req = DrmModeObjGetProperties {
        props_ptr: ids.as_mut_ptr() as u64,
        prop_values_ptr: vals.as_mut_ptr() as u64,
        count_props: 32,
        obj_id: obj,
        obj_type,
    };
    c.ioctl(DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &mut req)
        .expect("OBJ_GETPROPERTIES");
    (0..req.count_props as usize)
        .map(|i| (ids[i], vals[i]))
        .collect()
}

fn prop(props: &[(u32, u64)], id: u32) -> Option<u64> {
    props.iter().find(|&&(p, _)| p == id).map(|&(_, v)| v)
}

/// The second card's modeset, flips and teardown go to the second card's
/// driver with its own CRTC id, and its properties read its own state.
#[test]
fn wlroots_on_the_second_card_modesets_flips_and_disables_its_own_crtc() {
    let cards = two_cards();
    let c = atomic_on(cards.other_minor);
    let blob = mode_blob(&c, 64, 16);
    let bufs = [c.create_dumb(64, 16), c.create_dumb(64, 16)];
    let fbs = [c.addfb2(&bufs[0]), c.addfb2(&bufs[1])];

    assert_eq!(
        commit(
            &c,
            &lit(CRTC, CONN, PLANE, blob, fbs[0], 64, 16),
            DRM_MODE_ATOMIC_TEST_ONLY | DRM_MODE_ATOMIC_ALLOW_MODESET
        ),
        Ok(0),
        "test-only modeset on the card's own CRTC"
    );
    assert!(cards.other.modesets().is_empty(), "a test changes nothing");
    assert_eq!(
        commit(
            &c,
            &lit(CRTC, CONN, PLANE, blob, fbs[0], 64, 16),
            DRM_MODE_ATOMIC_ALLOW_MODESET | EVENT
        ),
        Ok(0),
        "modeset"
    );
    assert_eq!(cards.other.modesets().len(), 1, "its own driver did it");
    assert!(cards.console.modesets().is_empty());
    drm::flush_pending_flip_completions();

    let crtc = props_of(&c, CRTC, DRM_MODE_OBJECT_CRTC);
    assert_eq!(prop(&crtc, PROP_ACTIVE), Some(1));
    let mode_id = prop(&crtc, PROP_MODE_ID).expect("MODE_ID");
    assert_ne!(mode_id, 0, "a mode is committed");
    let conn = props_of(&c, CONN, DRM_MODE_OBJECT_CONNECTOR);
    assert_eq!(
        prop(&conn, PROP_CRTC_ID),
        Some(CRTC as u64),
        "routed to its own CRTC"
    );
    let plane = props_of(&c, PLANE, DRM_MODE_OBJECT_PLANE);
    assert_eq!(prop(&plane, PROP_FB_ID), Some(fbs[0] as u64));
    assert_eq!(prop(&plane, PROP_CRTC_ID), Some(CRTC as u64));
    assert_eq!(prop(&plane, PROP_SRC_W), Some(64 << 16));

    let panel_before = drm::atomic_snapshot();
    for i in 1..5 {
        assert_eq!(
            commit(
                &c,
                &lit(CRTC, CONN, PLANE, blob, fbs[i % 2], 64, 16),
                EVENT | NONBLOCK
            ),
            Ok(0),
            "flip {}",
            i
        );
        drm::flush_pending_flip_completions();
    }
    assert_eq!(cards.other.modesets().len(), 1, "a flip is no modeset");
    assert!(
        cards.other.flips().len() >= 5,
        "every frame went to its driver"
    );
    assert!(cards.console.flips().is_empty(), "the panel is untouched");

    assert_eq!(
        commit(
            &c,
            &disable(CRTC, CONN, PLANE),
            DRM_MODE_ATOMIC_ALLOW_MODESET
        ),
        Ok(0),
        "disable"
    );
    let crtc = props_of(&c, CRTC, DRM_MODE_OBJECT_CRTC);
    assert_eq!(prop(&crtc, PROP_ACTIVE), Some(0));
    assert_eq!(prop(&crtc, PROP_MODE_ID), Some(0));
    let conn = props_of(&c, CONN, DRM_MODE_OBJECT_CONNECTOR);
    assert_eq!(prop(&conn, PROP_CRTC_ID), Some(0));
    let after = drm::atomic_snapshot();
    assert_eq!(
        (after.0.active, after.0.mode_blob_id, after.1),
        (
            panel_before.0.active,
            panel_before.0.mode_blob_id,
            panel_before.1
        ),
        "the panel's pipe is not the second card's"
    );
    for fb in fbs {
        let _ = c.rmfb(fb);
    }
    for b in bufs {
        let _ = c.destroy_dumb(b.handle);
    }
}

/// The disable wlroots sends at start for an output it does not use names
/// no CRTC at all. On the second card it is the second card's: the panel,
/// lit by a client on the panel's node, stays lit.
#[test]
fn a_disable_on_the_second_card_leaves_the_panel_lit() {
    let cards = two_cards();
    let panel = atomic_on(0);
    let blob = mode_blob(&panel, 32, 8);
    let buf = panel.create_dumb(32, 8);
    let fb = panel.addfb2(&buf);
    assert_eq!(
        commit(
            &panel,
            &lit(
                drm::SYNTH_CRTC_ID,
                drm::SYNTH_CONNECTOR_ID,
                drm::SYNTH_PLANE_ID,
                blob,
                fb,
                32,
                8
            ),
            DRM_MODE_ATOMIC_ALLOW_MODESET
        ),
        Ok(0),
        "the panel lit"
    );
    let other = atomic_on(cards.other_minor);
    assert_eq!(
        commit(
            &other,
            &disable(CRTC, CONN, PLANE),
            DRM_MODE_ATOMIC_ALLOW_MODESET
        ),
        Ok(0)
    );
    let (st, crtc_fb) = drm::atomic_snapshot();
    assert!(st.active, "the panel is still active");
    assert_ne!(st.mode_blob_id, 0, "and keeps its mode");
    assert_eq!(crtc_fb, fb, "and its frame");
    let _ = panel.rmfb(fb);
    let _ = panel.destroy_dumb(buf.handle);
}

/// A CRTC id the node does not have is ENOENT on either card: the panel's
/// synthetic CRTC is not the second card's, and the reverse.
#[test]
fn a_crtc_of_another_card_is_not_found() {
    let cards = two_cards();
    let other = atomic_on(cards.other_minor);
    let blob = mode_blob(&other, 64, 16);
    let buf = other.create_dumb(64, 16);
    let fb = other.addfb2(&buf);
    let wrong = Request::new(
        &[CONN, CRTC],
        &[1, 2],
        &[PROP_CRTC_ID, PROP_MODE_ID, PROP_ACTIVE],
        &[drm::SYNTH_CRTC_ID as u64, blob as u64, 1],
    );
    assert_eq!(
        commit(&other, &wrong, DRM_MODE_ATOMIC_ALLOW_MODESET),
        Err(FsError::EntryNotFound)
    );
    assert!(cards.other.modesets().is_empty());
    let _ = other.rmfb(fb);
    let _ = other.destroy_dumb(buf.handle);
}

/// A mode change on the second card without ALLOW_MODESET is EINVAL, as on
/// the panel, and a mode its driver cannot set is EINVAL too.
#[test]
fn the_second_card_checks_its_modeset_like_the_panel() {
    let cards = two_cards();
    let c = atomic_on(cards.other_minor);
    let blob = mode_blob(&c, 64, 16);
    let bad = mode_blob(&c, 640, 480);
    let buf = c.create_dumb(640, 480);
    let fb = c.addfb2(&buf);
    assert_eq!(
        commit(&c, &lit(CRTC, CONN, PLANE, blob, fb, 64, 16), 0),
        Err(FsError::InvalidParam),
        "no ALLOW_MODESET"
    );
    assert_eq!(
        commit(
            &c,
            &lit(CRTC, CONN, PLANE, bad, fb, 640, 480),
            DRM_MODE_ATOMIC_ALLOW_MODESET
        ),
        Err(FsError::InvalidParam),
        "a mode the driver refuses"
    );
    assert!(cards.other.modesets().is_empty());
    let _ = c.rmfb(fb);
    let _ = c.destroy_dumb(buf.handle);
}
