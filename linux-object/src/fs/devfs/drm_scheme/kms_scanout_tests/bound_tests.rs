//! Two guards of the software present that only a hook or a closed window
//! can reach: the bound on the repair rounds (a source that never settles
//! must not hold the flip ioctl) and the black a CRTC turned off during the
//! scanout pause is owed when the WATCHDOG lifts it. A child of
//! `kms_scanout_tests` for its helpers.

use super::*;

/// A source that NEVER stops moving -- a compositor redrawing the same tile on
/// every band -- costs exactly the budget and the flip returns. The test above
/// cannot see the cap: after its band 2 nothing moves, so a third round would
/// end at once on an empty mask, and a budget of 3, of 1000 or none at all gives
/// the same 2. This hook writes on every band; it stops after `GIVE_UP` bands
/// only so that a loop with no bound ends at all and fails here, instead of
/// hanging the suite. `MAX_REPAIR_ROUNDS` (2) is what stands between a busy
/// client and a flip ioctl that does not return.
#[test]
fn a_source_that_never_stops_moving_costs_the_budget_and_the_flip_returns() {
    const GIVE_UP: usize = 64;
    let screen = kms_emu::attach(192, 200);
    drm::set_present_repair_enabled(true);
    let c = Client::open(0);
    let buf = c.create_dumb(192, 200);
    paint(&buf, |x, y| tag(0x00CC_0000, x, y));
    let fb = c.addfb2(&buf);
    let stride = (buf.pitch / 4) as usize;
    let late = map_dumb(&buf).as_mut_ptr() as usize;

    kms_emu::on_blit_band(move |band| {
        if band >= GIVE_UP {
            return;
        }
        let base = 0x0010_0000u32.wrapping_mul(band as u32 + 1) & 0x00FF_0000;
        // SAFETY: the dumb buffer outlives this present.
        let p = unsafe { core::slice::from_raw_parts_mut(late as *mut u32, stride * 200) };
        for y in 0..128usize {
            for x in 64..128usize {
                p[y * stride + x] = tag(base, x as u32, y as u32) ^ band as u32;
            }
        }
    });

    c.page_flip(drm::SYNTH_CRTC_ID, fb, 0xF00D)
        .expect("a source that never settles must not fail the flip");

    assert_eq!(
        drm::repair_rounds_for_test(),
        2,
        "a source that never settles has to cost the whole budget and no more"
    );
    assert!(
        (kms_emu::mid_blit_calls() as usize) < GIVE_UP,
        "the repair ran {} bands: it only stopped because the writer did",
        kms_emu::mid_blit_calls()
    );
    drop(screen);
}

/// A CRTC turned off during the pause is owed its black when the pause lifts
/// -- and the pause lifts by the WATCHDOG exactly when the bring-up wedged,
/// which is the case the watchdog exists for. Only the explicit resume used
/// to pay the black (`quiet_window::pause_lifted`); the watchdog's expiry in
/// `scanout_paused` swapped the latch off and nothing else, so a client that
/// turned the CRTC off (DPMS off, a screen lock) had the last frame lit for
/// good while it believed the panel dark. Both lifts are checked on the
/// pixels: `black_is_owed` going false proves nothing if nothing painted.
#[test]
fn a_crtc_turned_off_during_the_pause_goes_black_when_either_lift_comes() {
    for by_watchdog in [true, false] {
        let screen = kms_emu::attach(64, 16);
        let c = Client::open(0);
        let buf = c.create_dumb(64, 16);
        paint(&buf, |x, y| tag(0x0044_0000, x, y));
        let fb = c.addfb2(&buf);
        c.page_flip(drm::SYNTH_CRTC_ID, fb, 0xF00D).expect("flip");
        assert_eq!(screen.pixel(5, 5), tag(0x0044_0000, 5, 5));

        drm::set_scanout_paused_for(drm::SCANOUT_PAUSE_MAX);
        drm::set_crtc_blanked(true);
        assert_eq!(
            screen.pixel(5, 5),
            tag(0x0044_0000, 5, 5),
            "the black went through the panel inside the pause"
        );

        if by_watchdog {
            // A window already closed: the bring-up never came back.
            drm::set_scanout_paused_for(core::time::Duration::ZERO);
            assert!(
                !drm::scanout_paused(),
                "the watchdog did not lift the pause"
            );
        } else {
            drm::set_scanout_paused(false);
        }
        for y in 0..16 {
            for x in 0..64 {
                assert_eq!(
                    screen.pixel(x, y),
                    0,
                    "pixel ({x}, {y}) still lit after the pause lifted \
                     (by the watchdog: {by_watchdog}) on a CRTC that is off"
                );
            }
        }
        assert!(drm::crtc_blanked());
        drm::set_crtc_blanked(false);
        c.rmfb(fb).expect("RMFB");
        c.destroy_dumb(buf.handle).expect("DESTROY_DUMB");
        drop(screen);
    }
}
