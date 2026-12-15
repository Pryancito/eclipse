//! The commit wlroots sends to turn a CRTC off (`dealloc_crtc` ->
//! `atomic_connector_add` with `active = false`): connector `CRTC_ID = 0`,
//! CRTC `MODE_ID = 0` and `ACTIVE = 0`, primary plane `FB_ID = 0` and
//! `CRTC_ID = 0`, with `ALLOW_MODESET`. labwc on real hardware logged
//! "connector HDMI-A-1: Failed to disable CRTC 1" and went back to the
//! console the first time it ran on the atomic path.
use super::dpms_commit_tests::set_crtc;
use super::gl_client_sequence_tests::Client;
use super::hw_kms_tests::paint;
use super::out_fence_tests::{atomic_client, commit, Request};
use super::*;
use crate::fs::devfs::kms_emu;
use alloc::vec::Vec;

const CRTC: u32 = drm::SYNTH_CRTC_ID;
const CONN: u32 = drm::SYNTH_CONNECTOR_ID;
const PLANE: u32 = drm::SYNTH_PLANE_ID;
const RED: u32 = 0x00ff_0000;

fn wlroots_disable() -> Request {
    Request::new(
        &[CONN, CRTC, PLANE],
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

fn disable_after(c: &Client) -> Result<usize> {
    commit(c, &wlroots_disable(), DRM_MODE_ATOMIC_ALLOW_MODESET)
}

#[test]
fn wlroots_disable_commit_on_a_lit_crtc_is_accepted() {
    let (_screen, c) = atomic_client(32, 8);
    let buf = c.create_dumb(32, 8);
    paint(&buf, RED);
    let fb = c.addfb2(&buf);
    set_crtc(&c, fb);
    assert_eq!(disable_after(&c), Ok(0));
    c.rmfb(fb).expect("RMFB");
    c.destroy_dumb(buf.handle).expect("DESTROY_DUMB");
}

#[test]
fn wlroots_disable_commit_at_first_open_is_accepted() {
    let (_screen, c) = atomic_client(32, 8);
    assert_eq!(disable_after(&c), Ok(0));
}

const EVENT: u32 = 0x01; // DRM_MODE_PAGE_FLIP_EVENT
const NONBLOCK: u32 = 0x0200; // DRM_MODE_ATOMIC_NONBLOCK

fn plane_props(fb: u32, w: u32, h: u32) -> (Vec<u32>, Vec<u64>) {
    (
        alloc::vec![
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
        alloc::vec![
            fb as u64,
            CRTC as u64,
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

/// What labwc does from start to exit on the atomic path: the modeset that
/// lights the output, a few nonblocking flips, and the disable that
/// `drm_connector_destroy_output` sends on the way out.
#[test]
fn wlroots_modeset_flips_and_teardown_disable_are_accepted() {
    let (_screen, c) = atomic_client(32, 8);
    let panel = make_modeinfo(32, 8);
    let mut blob = DrmModeCreateBlob {
        data: panel.as_ptr() as u64,
        length: panel.len() as u32,
        blob_id: 0,
    };
    c.ioctl(DRM_IOCTL_MODE_CREATEPROPBLOB, &mut blob)
        .expect("CREATEPROPBLOB");
    let bufs = [c.create_dumb(32, 8), c.create_dumb(32, 8)];
    let fbs = [c.addfb2(&bufs[0]), c.addfb2(&bufs[1])];

    let (pp, pv) = plane_props(fbs[0], 32, 8);
    let mut props = alloc::vec![PROP_CRTC_ID, PROP_MODE_ID, PROP_ACTIVE];
    props.extend_from_slice(&pp);
    let mut values = alloc::vec![CRTC as u64, blob.blob_id as u64, 1];
    values.extend_from_slice(&pv);
    let modeset = Request::new(
        &[CONN, CRTC, PLANE],
        &[1, 2, pp.len() as u32],
        &props,
        &values,
    );
    assert_eq!(
        commit(&c, &modeset, DRM_MODE_ATOMIC_ALLOW_MODESET | EVENT),
        Ok(0),
        "modeset"
    );
    drm::flush_pending_flip_completions();

    for i in 0..4 {
        let (pp, pv) = plane_props(fbs[i % 2], 32, 8);
        let flip = Request::new(
            &[CONN, CRTC, PLANE],
            &[1, 2, pp.len() as u32],
            &{
                let mut p = alloc::vec![PROP_CRTC_ID, PROP_MODE_ID, PROP_ACTIVE];
                p.extend_from_slice(&pp);
                p
            },
            &{
                let mut v = alloc::vec![CRTC as u64, blob.blob_id as u64, 1];
                v.extend_from_slice(&pv);
                v
            },
        );
        assert_eq!(commit(&c, &flip, EVENT | NONBLOCK), Ok(0), "flip {}", i);
        drm::flush_pending_flip_completions();
    }

    // The last flip's event may still be pending when labwc exits.
    let (pp, pv) = plane_props(fbs[0], 32, 8);
    let mut p = alloc::vec![PROP_CRTC_ID, PROP_MODE_ID, PROP_ACTIVE];
    p.extend_from_slice(&pp);
    let mut v = alloc::vec![CRTC as u64, blob.blob_id as u64, 1];
    v.extend_from_slice(&pv);
    let last = Request::new(&[CONN, CRTC, PLANE], &[1, 2, pp.len() as u32], &p, &v);
    assert_eq!(commit(&c, &last, EVENT | NONBLOCK), Ok(0), "last flip");

    assert_eq!(disable_after(&c), Ok(0), "teardown disable");
    for (fb, buf) in fbs.iter().zip(bufs.iter()) {
        let _ = c.rmfb(*fb);
        let _ = c.destroy_dumb(buf.handle);
    }
}

/// The real-hardware case: the console GPU's deferred bring-up finishes
/// after labwc took the atomic cap, the panel card starts claiming hardware
/// scanout and `software_kms_active()` goes false. Linux's DRIVER_ATOMIC is
/// fixed for the device's life, so the compositor's commits, and the disable
/// on its way out, must keep working.
#[test]
fn an_atomic_client_stays_atomic_when_the_panel_card_takes_over_scanout() {
    let (screen, c) = atomic_client(32, 8);
    let gpu = screen.attach_gpu(kms_emu::EmuGpu::new("emu-gpu"));
    assert!(drm::software_kms_active());
    let panel = make_modeinfo(32, 8);
    let mut blob = DrmModeCreateBlob {
        data: panel.as_ptr() as u64,
        length: panel.len() as u32,
        blob_id: 0,
    };
    c.ioctl(DRM_IOCTL_MODE_CREATEPROPBLOB, &mut blob)
        .expect("CREATEPROPBLOB");
    let buf = c.create_dumb(32, 8);
    let fb = c.addfb2(&buf);
    let (pp, pv) = plane_props(fb, 32, 8);
    let mut p = alloc::vec![PROP_CRTC_ID, PROP_MODE_ID, PROP_ACTIVE];
    p.extend_from_slice(&pp);
    let mut v = alloc::vec![CRTC as u64, blob.blob_id as u64, 1];
    v.extend_from_slice(&pv);
    let modeset = Request::new(&[CONN, CRTC, PLANE], &[1, 2, pp.len() as u32], &p, &v);
    assert_eq!(commit(&c, &modeset, DRM_MODE_ATOMIC_ALLOW_MODESET), Ok(0));

    gpu.set_hardware_kms(true);
    assert!(
        !drm::software_kms_active(),
        "the panel card owns scanout now"
    );
    assert_eq!(disable_after(&c), Ok(0), "the client is still atomic");

    // A client that never took the cap is refused as before.
    let legacy = Client::open(0);
    let mut cap: [u64; 2] = [DRM_CLIENT_CAP_ATOMIC, 1];
    assert_eq!(
        legacy.ioctl(DRM_IOCTL_SET_CLIENT_CAP, &mut cap),
        Err(FsError::OpNotSupported)
    );
    gpu.set_hardware_kms(false);
    let _ = c.rmfb(fb);
    let _ = c.destroy_dumb(buf.handle);
}
