//! The shared ink of the clients drawn for the instrument looks alone
//! (`tecno` and Corona): their colours by role ([`Ink`]) and the few shapes
//! they all draw the same way.
//!
//! It held the `abyss` look's warm-black glass too, until the Abyss session
//! left the repository with the `desktop/` submodule.

use crate::draw::{Canvas, Rgb};

/// The colours of the clients that are drawn for `tecno` alone (lunarmon,
/// lunarnet, lunarnotes, lunardesk, lunarshot, lunarpanel), by role.
#[derive(Clone, Debug, PartialEq)]
pub struct Ink {
    /// The window ground.
    pub ground: Rgb,
    /// A plate or card on the ground.
    pub surface: Rgb,
    /// A well sunk into a plate: fields, tracks.
    pub well: Rgb,
    pub hairline: Rgb,
    pub text: Rgb,
    pub muted: Rgb,
    /// Decoration and disabled text.
    pub dim: Rgb,
    /// `tecno`'s signal cyan (or the accent chosen in the panel).
    pub cyan: Rgb,
    /// The crescent gold.
    pub gold: Rgb,
    pub warn: Rgb,
    pub ok: Rgb,
    /// An attention colour stronger than `warn` (lunarnotes' urgent).
    pub amber: Rgb,
    /// A selected row's plate.
    pub sel: Rgb,
    /// The alpha of a full-screen veil drawn in `ground` behind a panel.
    pub veil: f32,
}

/// `tecno`: these clients' colours.
pub const INK_TECNO: Ink = Ink {
    ground: (0x04, 0x07, 0x0d),
    surface: (0x0a, 0x14, 0x23),
    well: (0x06, 0x0d, 0x18),
    hairline: (0x1d, 0x35, 0x50),
    text: (0xe6, 0xf1, 0xff),
    muted: (0x8a, 0xa4, 0xc2),
    dim: (0x4a, 0x60, 0x7a),
    cyan: (0x38, 0xe1, 0xff),
    gold: (0xf2, 0xc1, 0x4e),
    warn: (0xff, 0x8a, 0x5c),
    ok: (0x6e, 0xe7, 0xa8),
    amber: (0xf6, 0x74, 0x00),
    sel: (0x0c, 0x2a, 0x3a),
    veil: 0.9,
};

/// Corona: the same roles, every one of them from `lunacolor::corona`
/// (see [`crate::corona`]); nothing here is picked by hand.
///
/// Corona has no green and no gold of its own, so the roles that were those
/// colours in `tecno` take the palette's meaning instead of a new colour:
/// `ok` is the bottom of the load scale (the accent: an idle machine is
/// cyan), `gold` -- focus brackets and emphasis -- is the accent too, because
/// in Corona amber is only for warnings: `amber` is `AVISO` (the scale's
/// elbow) and `warn` is `PELIGRO`. A well is halfway between the ground and the plate.
pub const INK_CORONA: Ink = {
    use crate::corona::*;
    Ink {
        ground: FONDO,
        surface: PLACA,
        well: media(FONDO, PLACA),
        hairline: BORDE,
        text: TEXTO,
        muted: TEXTO_TENUE,
        dim: APAGADO,
        cyan: ACENTO,
        gold: ACENTO,
        warn: PELIGRO,
        ok: ACENTO,
        amber: AVISO,
        sel: SELECCION,
        veil: 0.9,
    }
};

/// This process's [`Ink`]: Corona's under Corona, `tecno`'s under every other
/// look. The look is read once, like every client reads it.
pub fn ink() -> &'static Ink {
    static LOOK: std::sync::OnceLock<crate::look::Look> = std::sync::OnceLock::new();
    ink_of(*LOOK.get_or_init(crate::look::Look::current))
}

/// [`ink`] with the look handed in, so tests can walk every look.
pub fn ink_of(look: crate::look::Look) -> &'static Ink {
    // The accent chosen in the panel takes the place of the cyan.
    static TECNO: std::sync::OnceLock<Ink> = std::sync::OnceLock::new();
    static CORONA: std::sync::OnceLock<Ink> = std::sync::OnceLock::new();
    let (cell, base) = match look {
        crate::look::Look::Corona => (&CORONA, &INK_CORONA),
        _ => (&TECNO, &INK_TECNO),
    };
    crate::acento::tenida(cell, base, |i: &mut Ink| i.cyan = crate::acento::tinta(i.cyan))
}

/// A filled, square cell.
pub fn cell(cv: &mut Canvas, x: i32, y: i32, w: i32, h: i32, c: Rgb, a: f32) {
    cv.fill_rect_a(x, y, w, h, c, a);
}

/// The one-pixel outline that goes round a [`cell`].
pub fn outline(cv: &mut Canvas, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
    for (a, b, rw, rh) in [
        (x, y, w, 1),
        (x, y + h - 1, w, 1),
        (x, y, 1, h),
        (x + w - 1, y, 1, h),
    ] {
        cv.fill_rect_a(a, b, rw, rh, c, 1.0);
    }
}

/// A client's main panel: a square plate.
pub fn panel(cv: &mut Canvas, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
    cv.fill_rect_a(x, y, w, h, c, 1.0);
}

#[cfg(test)]
mod corona_tests {
    use super::*;
    use crate::look::Look;

    #[test]
    fn corona_wears_its_own_ink_and_every_other_look_tecnos() {
        assert_eq!(*ink_of(Look::Corona), INK_CORONA);
        for l in [Look::Tecno, Look::Eclipse, Look::Kde, Look::Win11] {
            assert_eq!(*ink_of(l), INK_TECNO, "{l:?}");
        }
        assert_eq!(INK_CORONA.cyan, crate::corona::ACENTO);
        assert_eq!(INK_CORONA.warn, crate::corona::PELIGRO);
        assert_eq!(INK_CORONA.ground, crate::corona::FONDO);
    }
}
