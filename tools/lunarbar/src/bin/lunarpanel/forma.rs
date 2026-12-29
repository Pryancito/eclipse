//! The panel's shapes, by look: what makes it `tecno` or Corona beyond its
//! colours.
//!
//! The colours come from [`glass::ink`], which already follows the look. What
//! does not follow on its own is the *drawing*: `tecno` is square cells and
//! gold focus brackets; Corona, the look Moebius approved on 29-Dec-2026 over
//! the "Ajustes · Corona" mockup, rounds every control by one step of the 4 px
//! grid, marks focus with a ring (LunUI's "focus 2 + 1": two pixels, one pixel
//! out), fills the button that acts with the accent and puts the eclipse in
//! the title instead of the crescent. Every shape the panel draws goes through
//! here, so a page cannot come out half in one look and half in the other.

use lunarbar::draw::{Canvas, Rgb};
use lunarbar::glass::{self, ink};
use lunarbar::look::Look;

/// How one look draws the panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Forma {
    /// Corner radius of every cell, chip, button and plate. 0 is square.
    pub radio: i32,
    /// Focus is gold corner brackets (`tecno`) rather than a ring.
    pub corchetes: bool,
    /// The button that acts is filled with the accent, text in the ground.
    pub boton_lleno: bool,
    /// An ON switch, the selected chip's plate, and the like: `true` takes
    /// the accent, `false` keeps `tecno`'s own (green switch, tinted chip).
    pub acento_en_todo: bool,
}

/// `tecno`, as the panel was drawn until Corona.
pub const TECNO: Forma = Forma {
    radio: 0,
    corchetes: true,
    boton_lleno: false,
    acento_en_todo: false,
};

/// Corona. The radius is the theme's own (`corona.claves`: `radio = 4`), not
/// a number of this file's.
pub const CORONA: Forma = Forma {
    radio: lunarbar::corona::PALETA.radio as i32,
    corchetes: false,
    boton_lleno: true,
    acento_en_todo: true,
};

/// The shapes of a look. Every look that is not Corona draws as `tecno`: the
/// panel is an instrument-only client, as it always was.
pub fn de(look: Look) -> Forma {
    match look {
        Look::Corona => CORONA,
        _ => TECNO,
    }
}

/// This process's shapes, resolved once with the look (see
/// [`Look::current`]: two reads can disagree).
pub fn forma() -> &'static Forma {
    static F: std::sync::OnceLock<Forma> = std::sync::OnceLock::new();
    F.get_or_init(|| de(Look::current()))
}

/// A filled cell.
pub fn celda(cv: &mut Canvas, x: i32, y: i32, w: i32, h: i32, c: Rgb, a: f32) {
    let rad = radio_para(forma().radio, w, h);
    if rad == 0 {
        glass::cell(cv, x, y, w, h, c, a);
    } else {
        cv.round_rect_a(x, y, w, h, rad, c, a);
    }
}

/// The one-pixel edge round a [`celda`].
pub fn marco(cv: &mut Canvas, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
    let rad = radio_para(forma().radio, w, h);
    if rad == 0 {
        glass::outline(cv, x, y, w, h, c);
    } else {
        cv.round_frame(x, y, w, h, rad, c);
    }
}

/// The panel's own plate.
pub fn placa(cv: &mut Canvas, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
    celda(cv, x, y, w, h, c, 1.0);
}

/// Focus round `x, y, w, h`, the box of what has the keyboard, standing
/// `m` px off it: `tecno`'s gold brackets with arms of `len`, or Corona's
/// ring.
#[allow(clippy::too_many_arguments)]
pub fn foco(cv: &mut Canvas, x: i32, y: i32, w: i32, h: i32, m: i32, len: i32) {
    if forma().corchetes {
        cv.brackets(x - m, y - m, w + 2 * m, h + 2 * m, len, 2, ink().gold);
        return;
    }
    // Two pixels in the text colour, one pixel clear of the control: it has
    // to read on the accent fill of a lit button as well as on the plate,
    // which the accent itself would not.
    let (x, y, w, h) = (x - 3, y - 3, w + 6, h + 6);
    let rad = forma().radio + 3;
    cv.round_frame(x, y, w, h, rad, ink().text);
    cv.round_frame(x + 1, y + 1, w - 2, h - 2, rad - 1, ink().text);
}

/// The mark before the title: the crescent in `tecno`, the eclipse in Corona
/// (the dark disc with its lit limb that the wallpaper draws big).
pub fn marca(cv: &mut Canvas, x: i32, y: i32, d: i32) {
    if forma().corchetes {
        cv.crescent(x, y, d, ink().gold);
    } else {
        let r = d as f32;
        cv.ring(x as f32, y as f32, r, 1.5, ink().gold, 1.0);
    }
}

/// The colour of a switch that is ON.
pub fn encendido() -> Rgb {
    if forma().acento_en_todo {
        ink().cyan
    } else {
        ink().ok
    }
}

/// A radius never bigger than half the short side: a 4 px radius on an 8 px
/// mark is a disc, not a rounded square.
fn radio_para(rad: i32, w: i32, h: i32) -> i32 {
    if rad <= 0 {
        return 0;
    }
    let lado = w.min(h);
    if lado < 4 * rad {
        // Small marks and one-pixel rules stay square: rounding them blurs
        // them into dots.
        0
    } else {
        rad
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corona_rounds_and_tecno_does_not() {
        assert_eq!(de(Look::Tecno), TECNO);
        assert_eq!(de(Look::Corona), CORONA);
        assert_eq!(TECNO.radio, 0);
        // One step of the 4 px grid, from the theme's claves.
        assert_eq!(CORONA.radio, 4);
        assert!(TECNO.corchetes && !CORONA.corchetes);
        // The other looks never reach this client's drawing in their own
        // way: it is an instrument client.
        for l in [Look::Eclipse, Look::Kde, Look::Win11] {
            assert_eq!(de(l), TECNO);
        }
    }

    #[test]
    fn small_marks_stay_square() {
        assert_eq!(radio_para(4, 8, 8), 0);
        assert_eq!(radio_para(4, 200, 1), 0);
        assert_eq!(radio_para(4, 120, 28), 4);
        assert_eq!(radio_para(0, 120, 28), 0);
    }
}
