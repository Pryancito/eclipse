//! **Corona**, the look the image ships with since Moebius asked for every
//! `lunar*` program to wear it (2026-12-29): the palette that `lunacolor`
//! computes from `corona.claves`, in the `(r, g, b)` tuples the clients of
//! this crate draw with.
//!
//! No colour is written here. Each one comes from `lunacolor::corona`, so a
//! change to one clave moves the panel, the wallpaper and LunUI together.

use crate::draw::Rgb;

/// Corona's palette, as `lunacolor` computes it.
pub const PALETA: lunacolor::Paleta = lunacolor::corona::PALETA;

/// A `lunacolor` colour as this crate's tuple.
pub const fn rgb(c: lunacolor::Rgb) -> Rgb {
    (c.r, c.g, c.b)
}

pub const FONDO: Rgb = rgb(lunacolor::corona::FONDO);
pub const PLACA: Rgb = rgb(lunacolor::corona::PLACA);
pub const BORDE: Rgb = rgb(lunacolor::corona::BORDE);
pub const ACENTO: Rgb = rgb(lunacolor::corona::ACENTO);
pub const TEXTO: Rgb = rgb(lunacolor::corona::TEXTO);
pub const TEXTO_TENUE: Rgb = rgb(lunacolor::corona::TEXTO_TENUE);
pub const APAGADO: Rgb = rgb(lunacolor::corona::APAGADO);
pub const AVISO: Rgb = rgb(lunacolor::corona::AVISO);
pub const PELIGRO: Rgb = rgb(lunacolor::corona::PELIGRO);
pub const SELECCION: Rgb = rgb(lunacolor::corona::SELECCION);

/// The halfway colour of two, in a `const` (sRGB, like [`mezclar`]): for the
/// tiers a client needs between two of Corona's computed ones, such as the
/// panel's module text between `TEXTO` and `TEXTO_TENUE`.
pub const fn media(a: Rgb, b: Rgb) -> Rgb {
    (
        ((a.0 as u16 + b.0 as u16) / 2) as u8,
        ((a.1 as u16 + b.1 as u16) / 2) as u8,
        ((a.2 as u16 + b.2 as u16) / 2) as u8,
    )
}

/// The colour of a load (`0.0` idle .. `1.0` saturated) on Corona's scale:
/// the accent, then `AVISO` at the elbow (`1/phi`), then `PELIGRO`. It is the
/// same scale the wallpaper's corona takes its colour from, so a meter in the
/// panel and the ray of the same CPU agree.
pub fn color_de_carga(carga: f64) -> Rgb {
    rgb(lunacolor::color_de_carga(carga))
}

/// A mix of two colours, `cantidad` of the way from `a` to `b`, as
/// `lunacolor::mezclar` does it (sRGB, no linear light).
pub fn mezclar(a: Rgb, b: Rgb, cantidad: f64) -> Rgb {
    let c = lunacolor::mezclar(
        lunacolor::Rgb::new(a.0, a.1, a.2),
        lunacolor::Rgb::new(b.0, b.1, b.2),
        cantidad,
    );
    (c.r, c.g, c.b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tuples_are_lunacolors_colours() {
        assert_eq!(rgb(PALETA.acento), ACENTO);
        assert_eq!(rgb(PALETA.fondo), FONDO);
        assert_eq!(rgb(PALETA.peligro), PELIGRO);
        assert_eq!(color_de_carga(0.0), ACENTO);
        assert_eq!(color_de_carga(lunacolor::CODO), AVISO);
        assert_eq!(color_de_carga(1.0), PELIGRO);
        assert_eq!(mezclar(FONDO, PLACA, 0.0), FONDO);
        assert_eq!(mezclar(FONDO, PLACA, 1.0), PLACA);
        assert_eq!(media(FONDO, FONDO), FONDO);
        assert_eq!(media((0, 10, 255), (255, 20, 255)), (127, 15, 255));
    }
}
