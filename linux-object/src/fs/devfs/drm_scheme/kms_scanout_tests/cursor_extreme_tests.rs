//! MODE_CURSOR with coordinates at the ends of i32. The ioctl hands `x` and
//! `y` straight to `drm::move_cursor`, and every window the software pointer
//! derives from them (`cx + cw`, the one-pixel expansion of the old rect, the
//! union of old and new) used to be a plain i32 sum: an overflow panic with
//! overflow checks, a wrapped window without them. A child of
//! `kms_scanout_tests` for its helpers.

use super::*;

const BG: u32 = 0x0000_1111;
const PTR: u32 = 0xFF00_00FF;

fn assert_pointer_at(screen: &kms_emu::Screen, at: Option<(u32, u32)>, what: &str) {
    for y in 0..16 {
        for x in 0..64 {
            let on =
                at.is_some_and(|(px, py)| (px..px + 8).contains(&x) && (py..py + 8).contains(&y));
            let want = if on { PTR } else { BG };
            assert_eq!(screen.pixel(x, y), want, "{}: ({}, {})", what, x, y);
        }
    }
}

#[test]
fn extreme_cursor_coordinates_do_not_panic_and_leave_the_screen_clean() {
    let screen = kms_emu::attach(64, 16);
    let c = Client::open(0);
    let buf = c.create_dumb(64, 16);
    paint(&buf, |_, _| BG);
    let fb = c.addfb2(&buf);
    set_crtc(&c, drm::SYNTH_CRTC_ID, fb, 64, 16);

    let cur = c.create_dumb(8, 8);
    {
        let px = map_dumb(&cur);
        for p in px.iter_mut().take(64) {
            *p = PTR;
        }
    }
    set_cursor(&c, drm::SYNTH_CRTC_ID, cur.handle, 8, 8, 4, 2);
    assert_pointer_at(&screen, Some((4, 2)), "start");

    let far = [i32::MIN, i32::MIN + 1, i32::MAX - 1, i32::MAX];
    for &x in &far {
        for &y in &far {
            move_cursor(&c, drm::SYNTH_CRTC_ID, x, y);
            assert_pointer_at(&screen, None, "far away");
        }
        // One axis on screen, the other at an extreme: still nothing drawn.
        move_cursor(&c, drm::SYNTH_CRTC_ID, x, 2);
        assert_pointer_at(&screen, None, "x far away");
        move_cursor(&c, drm::SYNTH_CRTC_ID, 4, x);
        assert_pointer_at(&screen, None, "y far away");
    }

    // Partly off each edge: only the visible part is drawn.
    move_cursor(&c, drm::SYNTH_CRTC_ID, -4, -4);
    for y in 0..16u32 {
        for x in 0..64u32 {
            let want = if x < 4 && y < 4 { PTR } else { BG };
            assert_eq!(screen.pixel(x, y), want, "top-left corner: ({}, {})", x, y);
        }
    }
    move_cursor(&c, drm::SYNTH_CRTC_ID, 60, 12);
    for y in 0..16u32 {
        for x in 0..64u32 {
            let want = if x >= 60 && y >= 12 { PTR } else { BG };
            assert_eq!(
                screen.pixel(x, y),
                want,
                "bottom-right corner: ({}, {})",
                x,
                y
            );
        }
    }

    // From an extreme straight back onto the panel.
    move_cursor(&c, drm::SYNTH_CRTC_ID, i32::MIN, i32::MAX);
    move_cursor(&c, drm::SYNTH_CRTC_ID, 40, 6);
    assert_pointer_at(&screen, Some((40, 6)), "back on screen");

    set_cursor(&c, drm::SYNTH_CRTC_ID, 0, 0, 0, 0, 0);
    c.rmfb(fb).expect("RMFB");
    c.destroy_dumb(cur.handle).expect("DESTROY_DUMB cursor");
    c.destroy_dumb(buf.handle).expect("DESTROY_DUMB");
}
