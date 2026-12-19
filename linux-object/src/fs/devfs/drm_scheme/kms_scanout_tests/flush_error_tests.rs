//! What a present answers when the display refuses its flush
//! (`DisplayScheme::flush` returns an error, as a VirtIO GPU does when
//! `TRANSFER_TO_HOST_2D` or `RESOURCE_FLUSH` fails). The result used to be
//! dropped, so every ioctl reported the frame as shown and `PAGE_FLIP` sent a
//! completion for a frame that never reached the screen. A child of
//! `kms_scanout_tests` for its helpers.

use super::super::gl_client_sequence_tests::FlipEvent;
use super::*;
use zcore_drivers::DeviceError;

/// `DRM_IOCTL_MODE_GETCRTC`'s `fb_id` for the synthetic CRTC.
fn crtc_fb(c: &Client) -> u32 {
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

/// Every completion the fd has queued, after the pending ones are delivered.
fn completions(c: &Client) -> alloc::vec::Vec<FlipEvent> {
    drm::flush_pending_flip_completions();
    let mut out = alloc::vec::Vec::new();
    let mut b = [0u8; 256];
    for _ in 0..64 {
        match c.read_events(&mut b) {
            Ok(n) if n > 0 => out.extend(parse_events(&b[..n])),
            _ => return out,
        }
    }
    panic!("the event queue never drained");
}

/// The display takes the flush: the flip is done, the flush was asked for,
/// and the client gets its completion.
#[test]
fn a_flip_the_display_takes_completes() {
    let screen = kms_emu::attach(64, 16);
    let c = Client::open(0);
    let buf = c.create_dumb(64, 16);
    paint(&buf, |x, y| tag(0x0021_0000, x, y));
    let fb = c.addfb2(&buf);

    let before = screen.flushes();
    c.page_flip(drm::SYNTH_CRTC_ID, fb, 0xA1).expect("flip");
    assert!(screen.flushes() > before, "the present never flushed");
    assert_eq!(screen.pixel(5, 5), tag(0x0021_0000, 5, 5));
    let ev = completions(&c);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].ev_type, FLIP_COMPLETE);
    assert_eq!(ev[0].user_data, 0xA1);
    assert_eq!(crtc_fb(&c), fb);

    c.rmfb(fb).expect("RMFB");
    c.destroy_dumb(buf.handle).expect("DESTROY_DUMB");
}

/// The display refuses the flush: `PAGE_FLIP` is `EIO`, NO completion is
/// queued (the ioctl failed, so the client is not waiting for one, and a
/// completion would claim a frame that is not on the screen), and `GETCRTC`
/// still names the frame that is.
#[test]
fn a_flip_the_display_refuses_is_eio_and_owes_no_completion() {
    let screen = kms_emu::attach(64, 16);
    let c = Client::open(0);
    let shown = c.create_dumb(64, 16);
    paint(&shown, |x, y| tag(0x0031_0000, x, y));
    let shown_fb = c.addfb2(&shown);
    set_crtc(&c, drm::SYNTH_CRTC_ID, shown_fb, 64, 16);
    let _ = completions(&c);

    let next = c.create_dumb(64, 16);
    paint(&next, |x, y| tag(0x0032_0000, x, y));
    let next_fb = c.addfb2(&next);
    screen.refuse_flush(Some(DeviceError::IoError));
    let fails = drm::FLUSH_FAILS.load(core::sync::atomic::Ordering::Relaxed);

    assert_eq!(
        c.page_flip(drm::SYNTH_CRTC_ID, next_fb, 0xB2),
        Err(FsError::DeviceError),
        "a frame the display refused was reported as flipped"
    );
    assert!(drm::FLUSH_FAILS.load(core::sync::atomic::Ordering::Relaxed) > fails);
    assert!(
        completions(&c).is_empty(),
        "a refused flip queued a completion for a frame nobody can see"
    );
    assert_eq!(
        crtc_fb(&c),
        shown_fb,
        "the CRTC was bound to the refused frame"
    );

    // The display recovers: the very next flip goes through and completes,
    // so the failure did not leave a completion latched or the CRTC stuck.
    screen.refuse_flush(None);
    c.page_flip(drm::SYNTH_CRTC_ID, next_fb, 0xB3)
        .expect("flip after recovery");
    let ev = completions(&c);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].user_data, 0xB3);
    assert_eq!(crtc_fb(&c), next_fb);

    for (fb, buf) in [(shown_fb, &shown), (next_fb, &next)] {
        c.rmfb(fb).expect("RMFB");
        c.destroy_dumb(buf.handle).expect("DESTROY_DUMB");
    }
}

/// `SETCRTC` onto a display that refuses the flush is `EIO`, and the CRTC is
/// not bound to the frame. Every other present failure keeps answering 0
/// (the modeset stands); this one is the device saying the update did not
/// happen.
#[test]
fn a_modeset_the_display_refuses_is_eio() {
    let screen = kms_emu::attach(64, 16);
    let c = Client::open(0);
    let buf = c.create_dumb(64, 16);
    paint(&buf, |x, y| tag(0x0041_0000, x, y));
    let fb = c.addfb2(&buf);
    screen.refuse_flush(Some(DeviceError::IoError));

    let (_, crtcs, conns) = drm::get_resources();
    let conn = [crtcs
        .iter()
        .position(|&id| id == drm::SYNTH_CRTC_ID)
        .map_or(drm::SYNTH_CONNECTOR_ID, |at| conns[at])];
    let mut req = DrmModeGetCrtc {
        set_connectors_ptr: conn.as_ptr() as u64,
        count_connectors: 1,
        crtc_id: drm::SYNTH_CRTC_ID,
        fb_id: fb,
        x: 0,
        y: 0,
        gamma_size: 0,
        mode_valid: 1,
        mode: make_modeinfo(64, 16),
    };
    assert_eq!(
        c.ioctl(DRM_IOCTL_MODE_SETCRTC, &mut req),
        Err(FsError::DeviceError)
    );
    assert_ne!(crtc_fb(&c), fb);

    screen.refuse_flush(None);
    c.ioctl(DRM_IOCTL_MODE_SETCRTC, &mut req)
        .expect("SETCRTC after recovery");
    assert_eq!(crtc_fb(&c), fb);

    c.rmfb(fb).expect("RMFB");
    c.destroy_dumb(buf.handle).expect("DESTROY_DUMB");
}

/// `DIRTYFB` onto a display that refuses the flush is `EIO` too, and the
/// panel forgets what it thought it carried: the next damage box on the same
/// framebuffer is promoted to a whole frame, because the screen never got the
/// pixels the refused present wrote into the display's memory.
#[test]
fn a_damage_flush_the_display_refuses_is_eio_and_the_next_one_repaints_all() {
    let screen = kms_emu::attach(64, 16);
    let c = Client::open(0);
    let buf = c.create_dumb(64, 16);
    paint(&buf, |x, y| tag(0x0051_0000, x, y));
    let fb = c.addfb2(&buf);
    set_crtc(&c, drm::SYNTH_CRTC_ID, fb, 64, 16);

    screen.refuse_flush(Some(DeviceError::IoError));
    let clips = [clip(0, 0, 16, 4)];
    let mut cmd = DrmModeFbDirtyCmd {
        fb_id: fb,
        flags: 0,
        color: 0,
        num_clips: 1,
        clips_ptr: clips.as_ptr() as u64,
    };
    assert_eq!(
        c.ioctl(DRM_IOCTL_MODE_DIRTYFB, &mut cmd),
        Err(FsError::DeviceError)
    );

    // What the screen shows is not what the display memory holds; stand in
    // for that by wiping it, then recover and send the same small box.
    screen.repaint(UNTOUCHED);
    screen.refuse_flush(None);
    dirtyfb(&c, fb, &clips);
    assert_eq!(
        screen.pixel(60, 15),
        tag(0x0051_0000, 60, 15),
        "the box after a refused flush was trusted against a frame the screen never got"
    );

    c.rmfb(fb).expect("RMFB");
    c.destroy_dumb(buf.handle).expect("DESTROY_DUMB");
}

/// A `LentDisplay` (the memory `udrv-virtio-gpu` scans out) registered as
/// the panel, for one test. Its flush only tells the driver and answers Ok,
/// so presents through it must keep completing exactly as before.
struct Lent {
    _serialised: drm::test_globals::Held,
    dev: zcore_drivers::Device,
    display: Arc<zcore_drivers::display::LentDisplay>,
}

impl Lent {
    fn attach(width: u32, height: u32) -> Lent {
        use kernel_hal::drivers::prelude::{ColorFormat, DisplayInfo};
        let serialised = drm::test_globals::lock();
        let bytes = (width * height * 4) as usize;
        // Leaked: the display hands out `&mut [u8]` over it, and the device
        // list may still hold it while a neighbour test runs.
        let mem: &'static mut [u8] = alloc::vec![0u8; bytes].leak();
        let info = DisplayInfo {
            width,
            height,
            pitch: width * 4,
            format: ColorFormat::ARGB8888,
            fb_base_vaddr: mem.as_mut_ptr() as usize,
            fb_size: bytes,
        };
        // SAFETY: `mem` is leaked, so it lives for good and is the display's.
        let display = Arc::new(unsafe { zcore_drivers::display::LentDisplay::new(info) });
        let dev = zcore_drivers::Device::Display(display.clone());
        kernel_hal::drivers::add_device_hosted(dev.clone());
        Lent {
            _serialised: serialised,
            dev,
            display,
        }
    }
}

impl Drop for Lent {
    fn drop(&mut self) {
        kernel_hal::drivers::remove_device_hosted(&self.dev);
        drm::reset_output_state_for_test();
    }
}

/// `LentDisplay` with no driver connected: the flush tells nobody and
/// answers Ok, so the flip completes as it always did.
#[test]
fn a_lent_display_with_no_driver_still_completes_flips() {
    let _lent = Lent::attach(64, 16);
    let c = Client::open(0);
    let buf = c.create_dumb(64, 16);
    paint(&buf, |x, y| tag(0x0061_0000, x, y));
    let fb = c.addfb2(&buf);

    c.page_flip(drm::SYNTH_CRTC_ID, fb, 0xC1).expect("flip");
    let ev = completions(&c);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].user_data, 0xC1);

    c.rmfb(fb).expect("RMFB");
    c.destroy_dumb(buf.handle).expect("DESTROY_DUMB");
}

/// `LentDisplay` with a driver connected: every present tells it, and the
/// flip still completes.
#[test]
fn a_lent_display_with_a_driver_is_told_and_completes_flips() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    let lent = Lent::attach(64, 16);
    let told = Arc::new(AtomicUsize::new(0));
    let t = told.clone();
    lent.display.set_flush(Some(Arc::new(move || {
        t.fetch_add(1, Ordering::SeqCst);
    })));
    let c = Client::open(0);
    let buf = c.create_dumb(64, 16);
    paint(&buf, |x, y| tag(0x0071_0000, x, y));
    let fb = c.addfb2(&buf);

    c.page_flip(drm::SYNTH_CRTC_ID, fb, 0xD1).expect("flip");
    assert!(
        told.load(Ordering::SeqCst) >= 1,
        "the driver was never told"
    );
    let ev = completions(&c);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].user_data, 0xD1);

    lent.display.set_flush(None);
    c.rmfb(fb).expect("RMFB");
    c.destroy_dumb(buf.handle).expect("DESTROY_DUMB");
}
