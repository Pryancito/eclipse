//! lunarfile in **Corona**: the palette, the radius and the readouts that the
//! theme's claves give, and the measures only this look draws.
//!
//! No colour here is picked by hand. The ten roles come from
//! `lunacolor::corona` (computed in OKLCH from `corona.claves`), the corner is
//! its `radio`, and a disk's fullness is painted with `color_de_carga`, the
//! same scale the wallpaper's corona and the bar's meters use: a disk at 95 %
//! is the same red as a CPU thread at 95 %, because both mean "no room left".
//!
//! What each action does to the file decides its colour, not a table of hues:
//! opening is the accent, the trash is the danger, and the rest are neutral.
//! The amber is kept for real warnings (an armed overwrite, a cancel), as the
//! common Corona rule says: focus, selection and highlight go in the accent.
//!
//! A child of `lunarfile.rs` to keep that file under its size ceiling (see
//! `xtask/src/tamano.rs`).

use super::*;
use lunarbar::corona as tema;

/// Corona's palette in lunarfile's roles.
pub fn paleta() -> Palette {
    let k = &tema::PALETA;
    let c = tema::rgb;
    Palette {
        scrim: c(k.fondo),
        // 1/phi^2: the desktop shows through, the panel is still what reads.
        scrim_a: 0.38,
        panel: c(k.placa),
        // A well is the ground showing through the plate.
        field: c(k.fondo),
        text: c(k.texto),
        dim: c(k.texto_tenue),
        accent: c(k.acento),
        sel: c(k.seleccion),
        sel_text: c(k.texto),
        on_accent: c(k.fondo),
        border: c(k.borde),
    }
}

/// The corner of every plate: one step of the 4 px grid, from the claves.
pub fn radio() -> i32 {
    tema::PALETA.radio as i32
}

/// The warning (an armed overwrite, a cancel in progress). Only warnings.
pub fn aviso() -> Rgb {
    tema::rgb(tema::PALETA.aviso)
}

/// The danger: what cannot be taken back from here (the trash).
pub fn peligro() -> Rgb {
    tema::rgb(tema::PALETA.peligro)
}

/// The colour of what is switched off or empty: unlit ticks.
pub fn apagado() -> Rgb {
    tema::rgb(tema::PALETA.apagado)
}

/// An action's mark, by what it does to the file.
pub fn op_colour(op: Op, p: &Palette) -> Rgb {
    match op {
        Op::Open => p.accent,
        Op::Trash => peligro(),
        Op::Rename | Op::Copy | Op::Cut | Op::Paste | Op::NewDir => p.dim,
    }
}

/// The groups of the action menu, by consequence: look at it, copy it about,
/// make something, throw it away. A separator goes before each index here.
pub const SEPARA: [usize; 3] = [2, 5, 6];

/// The label size: the em of a spaced capital, as the wallpaper's column and
/// the panel's section titles write it.
const ROTULO_PX: i32 = 11;
/// The extra space after each capital.
const ROTULO_AIRE: i32 = 2;

/// How wide [`rotulo`] draws `s`.
pub fn rotulo_w(s: &str) -> i32 {
    s.chars().count() as i32 * (Canvas::px_advance(ROTULO_PX) + ROTULO_AIRE)
}

/// A section label in spaced capitals (`L U G A R E S`), vertically centred
/// on a text cell at `y`. Returns its width.
pub fn rotulo(cv: &mut Canvas, s: &str, x: i32, y: i32, c: Rgb) -> i32 {
    let adv = Canvas::px_advance(ROTULO_PX) + ROTULO_AIRE;
    let y = y + (GLYPH_H - ROTULO_PX) / 2;
    let up = s.to_uppercase();
    for (n, ch) in up.chars().enumerate() {
        let mut b = [0u8; 4];
        cv.text_px(ch.encode_utf8(&mut b), x + n as i32 * adv, y, ROTULO_PX, c);
    }
    rotulo_w(&up)
}

/// A tick meter, as Corona draws a reading: `n` ticks 2 px wide with 1 px
/// between, lit as far as `frac` in `lit`, the rest in `apagado`.
pub fn tics(cv: &mut Canvas, x: i32, y: i32, n: i32, h: i32, frac: f64, lit: Rgb) -> i32 {
    let on = (frac.clamp(0.0, 1.0) * n as f64).round() as i32;
    let off = apagado();
    for i in 0..n {
        cv.fill_rect_a(x + i * 3, y, 2, h, if i < on { lit } else { off }, 1.0);
    }
    tics_w(n)
}

pub fn tics_w(n: i32) -> i32 {
    n * 3 - 1
}

/// How full the disk under `path` is: (used, total) in bytes.
///
/// Cached for five seconds per path: the rail is drawn on every frame, and a
/// `statvfs` on a network mount that stopped answering can take as long as the
/// server wants. Five seconds is as stale as a reading the user is not
/// watching needs to be, and the cache is per path, so a mount that went away
/// is asked again on its own.
pub fn uso(path: &str) -> Option<(u64, u64)> {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::time::{Duration, Instant};
    thread_local! {
        static CACHE: RefCell<HashMap<String, (Instant, Option<(u64, u64)>)>> = RefCell::new(HashMap::new());
    }
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if let Some((t, v)) = c.get(path) {
            if t.elapsed() < Duration::from_secs(5) {
                return *v;
            }
        }
        let v = statvfs(path);
        c.insert(path.to_string(), (Instant::now(), v));
        v
    })
}

fn statvfs(path: &str) -> Option<(u64, u64)> {
    let cpath = std::ffi::CString::new(path).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a NUL-terminated path and a zeroed struct the call fills in.
    if unsafe { libc::statvfs(cpath.as_ptr(), &mut s) } != 0 {
        return None;
    }
    let frag = s.f_frsize as u64;
    let total = s.f_blocks as u64 * frag;
    // `f_bavail`, not `f_bfree`: what the USER can still write, which is what
    // "full" means to them (the root reserve is not theirs).
    let free = s.f_bavail as u64 * frag;
    if total == 0 {
        return None;
    }
    Some((total.saturating_sub(free), total))
}

/// The fullness of a disk as Corona reads it: used over what the user could
/// ever have (used + still free to them), so a disk the user has filled reads
/// 100 % even with the root reserve left.
pub fn llenado(path: &str) -> Option<f64> {
    let (used, total) = uso(path)?;
    Some(used as f64 / total as f64)
}

/// `libre 112 G de 480 G`, for the footer.
pub fn libre(path: &str, lang: Lang) -> Option<String> {
    let (used, total) = uso(path)?;
    Some(format!(
        "{} {} {} {}",
        lang.s(Key::mon_free),
        files::human_size(total - used, lang),
        lang.s(Key::word_of),
        files::human_size(total, lang)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let l = |c: Rgb| {
            let f = |v: u8| {
                let v = v as f64 / 255.0;
                if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * f(c.0) + 0.7152 * f(c.1) + 0.0722 * f(c.2)
        };
        let (x, y) = (l(a), l(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    #[test]
    fn the_palette_is_the_themes_and_reads() {
        let p = paleta();
        let k = &tema::PALETA;
        assert_eq!(p.accent, tema::rgb(k.acento));
        assert_eq!(p.panel, tema::rgb(k.placa));
        // The text on every plate it is drawn on, AAA.
        for bg in [p.panel, p.field, p.sel] {
            assert!(contrast(p.text, bg) >= 7.0, "{bg:?}");
        }
        assert!(contrast(p.on_accent, p.accent) >= 4.5);
        assert!(contrast(p.dim, p.panel) >= 4.5);
        assert_eq!(radio(), 4);
    }

    #[test]
    fn an_actions_colour_is_what_it_does_to_the_file() {
        let p = paleta();
        assert_eq!(op_colour(Op::Trash, &p), peligro());
        // The amber is only for warnings, and cutting is not one.
        assert_ne!(op_colour(Op::Cut, &p), aviso());
        assert_eq!(op_colour(Op::Open, &p), p.accent);
        assert_eq!(op_colour(Op::Copy, &p), op_colour(Op::Rename, &p));
        assert_ne!(peligro(), aviso());
    }

    #[test]
    fn a_tick_meter_lights_as_far_as_the_reading() {
        let mut cv = Canvas::new(64, 4);
        let w = tics(&mut cv, 0, 0, 10, 4, 0.3, (255, 0, 0));
        assert_eq!(w, 29);
        let mut px = vec![0u8; 64 * 4 * 4];
        assert!(cv.blit_xrgb(&mut px));
        let lit = |i: usize| {
            let o = (i * 3) * 4;
            px[o + 2] == 255 && px[o + 1] == 0
        };
        assert!(lit(0) && lit(2) && !lit(3));
    }

    #[test]
    fn the_root_disk_has_a_fullness() {
        let f = llenado("/").expect("statvfs /");
        assert!((0.0..=1.0).contains(&f));
        assert!(libre("/", Lang::Es).unwrap().starts_with("libre "));
        assert_eq!(llenado("/no/existe/de/verdad"), None);
    }
}
