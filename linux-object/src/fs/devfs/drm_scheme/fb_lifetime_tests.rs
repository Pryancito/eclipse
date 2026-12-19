//! `CLOSEFB` and the DRM file's close drop only the file's reference on a
//! framebuffer; the CRTC keeps its own, and the scanout pins keep the memory
//! (`drm::fb_refs`, `drm::scanout_pin`). `RMFB` still turns the CRTC off.

use super::gl_client_sequence_tests::Client;
use super::*;
use crate::fs::devfs::kms_emu;
use alloc::vec::Vec;

fn getcrtc_fb(c: &Client) -> u32 {
    let mut crtc = DrmModeGetCrtc {
        set_connectors_ptr: 0,
        count_connectors: 0,
        crtc_id: drm::SYNTH_CRTC_ID,
        fb_id: 0,
        x: 0,
        y: 0,
        gamma_size: 0,
        mode_valid: 0,
        mode: [0; 68],
    };
    c.ioctl(DRM_IOCTL_MODE_GETCRTC, &mut crtc).expect("GETCRTC");
    crtc.fb_id
}

fn addfb2_fmt(c: &Client, buf: &DrmModeCreateDumb, pixel_format: u32) -> u32 {
    let mut cmd = DrmModeFbCmd2 {
        fb_id: 0,
        width: buf.width,
        height: buf.height,
        pixel_format,
        flags: 0,
        handles: [buf.handle, 0, 0, 0],
        pitches: [buf.pitch, 0, 0, 0],
        offsets: [0; 4],
        modifier: [0; 4],
    };
    c.ioctl(DRM_IOCTL_MODE_ADDFB2, &mut cmd).expect("ADDFB2");
    cmd.fb_id
}

/// The dumb buffer's memory object, as `mmap` of it would hand out.
fn vmo_of(c: &Client, buf: &DrmModeCreateDumb) -> Arc<VmObject> {
    let off = c.map_dumb(buf.handle).expect("MAP_DUMB");
    c.mmap(off, buf.size as usize).expect("mmap")
}

/// CLOSEFB tests 1-4: the framebuffer on the CRTC stays an object, GETCRTC
/// keeps naming it, its memory stays, and PAGE_FLIP still checks the new
/// fb's format against it.
#[test]
fn closefb_keeps_the_crtcs_framebuffer_for_getcrtc_and_flip_checks() {
    let _screen = kms_emu::attach(64, 16);
    let c = Client::open(0);
    let buf = c.create_dumb(64, 16);
    let vmo = vmo_of(&c, &buf);
    let fb = c.addfb2(&buf);
    c.page_flip(drm::SYNTH_CRTC_ID, fb, 1).expect("flip");

    assert_eq!(c.closefb(fb, 0), Ok(0));
    assert_eq!(
        getcrtc_fb(&c),
        fb,
        "GETCRTC must keep naming the fb on screen"
    );
    assert!(
        drm::get_fb(fb).is_some(),
        "the object stays while the CRTC holds it"
    );
    assert!(!drm::crtc_blanked(), "CLOSEFB turned the CRTC off");
    assert!(
        !drm::framebuffer_ids_for(drm::current_pid()).contains(&fb),
        "but it is on no file's list any more"
    );
    assert_eq!(c.closefb(fb, 0), Err(FsError::EntryNotFound), "closed once");
    assert_eq!(c.rmfb(fb), Err(FsError::EntryNotFound), "and not RMFB-able");

    // Memory: the buffer's handle goes, the CRTC's fb still holds the VMO.
    assert_eq!(c.destroy_dumb(buf.handle), Ok(0));
    assert!(
        Arc::strong_count(&vmo) >= 2,
        "the fb on screen keeps its memory"
    );

    // A flip of another format onto the CRTC is refused against the old fb.
    let other = c.create_dumb(64, 16);
    let argb = addfb2_fmt(&c, &other, drm::DRM_FORMAT_ARGB8888);
    assert_eq!(
        c.page_flip(drm::SYNTH_CRTC_ID, argb, 2),
        Err(FsError::InvalidParam),
        "PAGE_FLIP may not change the format, checked against the closed fb"
    );
    assert_eq!(c.rmfb(argb), Ok(0));
    assert_eq!(c.destroy_dumb(other.handle), Ok(0));
}

/// CLOSEFB test 5: once another fb is on the CRTC, the closed one goes and
/// so does the memory it was the last holder of.
#[test]
fn a_closed_framebuffer_goes_when_the_crtc_moves_on() {
    let _screen = kms_emu::attach(64, 16);
    let c = Client::open(0);
    let a_buf = c.create_dumb(64, 16);
    let a_vmo = vmo_of(&c, &a_buf);
    let a = c.addfb2(&a_buf);
    let b_buf = c.create_dumb(64, 16);
    let b = c.addfb2(&b_buf);
    c.page_flip(drm::SYNTH_CRTC_ID, a, 1).expect("flip a");
    assert_eq!(c.closefb(a, 0), Ok(0));
    assert_eq!(c.destroy_dumb(a_buf.handle), Ok(0));
    let held = Arc::strong_count(&a_vmo);

    c.page_flip(drm::SYNTH_CRTC_ID, b, 2).expect("flip b");
    assert!(
        drm::get_fb(a).is_none(),
        "nothing holds A's object any more"
    );
    assert_eq!(getcrtc_fb(&c), b);
    assert!(
        Arc::strong_count(&a_vmo) < held,
        "A's memory was given back with its last fb reference"
    );
    assert_eq!(c.rmfb(b), Ok(0));
    assert_eq!(c.destroy_dumb(b_buf.handle), Ok(0));
}

/// CLOSEFB test 6: RMFB keeps its own meaning, it turns the CRTC off.
#[test]
fn rmfb_still_turns_the_crtc_off_and_closefb_does_not() {
    let _screen = kms_emu::attach(64, 16);
    let c = Client::open(0);
    let a_buf = c.create_dumb(64, 16);
    let a = c.addfb2(&a_buf);
    c.page_flip(drm::SYNTH_CRTC_ID, a, 1).expect("flip");
    assert_eq!(c.rmfb(a), Ok(0));
    assert!(drm::crtc_blanked());
    assert_eq!(getcrtc_fb(&c), 0);

    let b_buf = c.create_dumb(64, 16);
    let b = c.addfb2(&b_buf);
    c.page_flip(drm::SYNTH_CRTC_ID, b, 2).expect("flip");
    assert_eq!(c.closefb(b, 0), Ok(0));
    assert!(!drm::crtc_blanked());
    assert_eq!(getcrtc_fb(&c), b);
    drm::set_crtc_fb(drm::SYNTH_CRTC_ID, 0);
    assert!(drm::get_fb(b).is_none(), "CRTC off: the closed fb goes");
    let _ = (c.destroy_dumb(a_buf.handle), c.destroy_dumb(b_buf.handle));
}

/// fd tests 1-4: closing the DRM file drops its reference; the fb a CRTC
/// shows (and its dumb buffer) survive until the CRTC moves on.
#[test]
fn closing_the_file_drops_its_framebuffers_but_not_the_one_on_screen() {
    let _screen = kms_emu::attach(64, 16);
    let c = Client::open(0);
    let shown_buf = c.create_dumb(64, 16);
    let shown_vmo = vmo_of(&c, &shown_buf);
    let shown = c.addfb2(&shown_buf);
    let idle_buf = c.create_dumb(64, 16);
    let idle_vmo = vmo_of(&c, &idle_buf);
    let idle = c.addfb2(&idle_buf);
    c.page_flip(drm::SYNTH_CRTC_ID, shown, 1).expect("flip");
    assert_eq!(c.destroy_dumb(shown_buf.handle), Ok(0));
    assert_eq!(c.destroy_dumb(idle_buf.handle), Ok(0));
    let idle_before = Arc::strong_count(&idle_vmo);

    drop(c); // close(fd), the process lives on

    assert!(
        drm::get_fb(idle).is_none(),
        "its idle fb went with the file"
    );
    assert!(
        Arc::strong_count(&idle_vmo) < idle_before,
        "and its dumb buffer's VMO is no longer retained"
    );
    assert!(
        drm::get_fb(shown).is_some(),
        "the fb on screen stays for the CRTC"
    );
    assert_eq!(drm::crtc_fb(), shown);
    assert!(Arc::strong_count(&shown_vmo) >= 2, "with its memory");

    // fd test 5: the CRTC moves on, and the last reference goes.
    let held = Arc::strong_count(&shown_vmo);
    drm::set_crtc_fb(drm::SYNTH_CRTC_ID, 0);
    assert!(drm::get_fb(shown).is_none());
    assert!(Arc::strong_count(&shown_vmo) < held);
}

/// fd test 6: open, ADDFB2, close, many times: nothing piles up.
#[test]
fn reopening_and_closing_files_accumulates_no_framebuffers() {
    let _screen = kms_emu::attach(64, 16);
    let before = drm::framebuffer_ids_for(0).len();
    let mut vmos = Vec::new();
    for _ in 0..8 {
        let c = Client::open(0);
        let buf = c.create_dumb(64, 16);
        vmos.push(vmo_of(&c, &buf));
        let _fb = c.addfb2(&buf);
        assert_eq!(c.destroy_dumb(buf.handle), Ok(0));
    }
    assert_eq!(drm::framebuffer_ids_for(0).len(), before);
    for v in &vmos {
        assert_eq!(Arc::strong_count(v), 1, "no VMO kept by a closed file's fb");
    }
}

/// fd test 7: one file's close leaves another file's framebuffers alone.
#[test]
fn closing_one_file_leaves_another_files_framebuffers() {
    let _screen = kms_emu::attach(64, 16);
    let a = Client::open(0);
    let b = Client::open(0);
    let a_buf = a.create_dumb(64, 16);
    let a_fb = a.addfb2(&a_buf);
    let b_buf = b.create_dumb(64, 16);
    let b_fb = b.addfb2(&b_buf);
    drop(a);
    assert!(drm::get_fb(a_fb).is_none());
    assert!(drm::get_fb(b_fb).is_some(), "B's fb is B's file's");
    assert_eq!(b.rmfb(b_fb), Ok(0));
    let _ = (b.destroy_dumb(a_buf.handle), b.destroy_dumb(b_buf.handle));
}
