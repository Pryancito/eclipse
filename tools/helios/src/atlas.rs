//! The glyph atlas: where a letter lives on the card.
//!
//! Text on a GPU is the one shape that is not arithmetic. Helios solves it
//! the usual way and the cheap way at once: **the very same font code that
//! draws text on the CPU rasterises each character once**, into a coverage
//! mask, and the mask is parked in a texture. The card then draws a quad per
//! character. The letters on screen are therefore the letters tiny-skia would
//! have drawn, not a second rendering of the same font that would drift from
//! it the first time either side changed.
//!
//! Two parts on purpose: [`Estanteria`] is where things go and has no GPU in
//! it at all, so the packing can be tested on a machine with no card -- which
//! is every machine this is written on.

use std::collections::HashMap;

/// Where one glyph sits in the atlas, in texels.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Celda {
    pub x: u32,
    pub y: u32,
    pub ancho: u32,
    pub alto: u32,
}

/// A shelf packer: glyphs go left to right in rows, each row as tall as its
/// tallest glyph.
///
/// Shelves and not a tree because a row of text is a run of glyphs of ONE
/// size asked for one after another, which is the case a shelf packs almost
/// perfectly, and because the whole thing is thrown away and rebuilt when it
/// fills -- a scene has tens of distinct characters, not thousands.
pub struct Estanteria {
    lado: u32,
    x: u32,
    y: u32,
    alto_fila: u32,
    celdas: HashMap<(u32, char), Celda>,
}

impl Estanteria {
    pub fn nueva(lado: u32) -> Self {
        Self {
            lado: lado.max(1),
            x: 0,
            y: 0,
            alto_fila: 0,
            celdas: HashMap::new(),
        }
    }

    /// The side of the square texture this packs into.
    pub fn lado(&self) -> u32 {
        self.lado
    }

    /// How many glyphs are in it.
    pub fn cuantas(&self) -> usize {
        self.celdas.len()
    }

    /// Where `ch` at `px` pixels already is, if it is.
    pub fn busca(&self, px: u32, ch: char) -> Option<Celda> {
        self.celdas.get(&(px, ch)).copied()
    }

    /// Reserve room for a glyph. `None` when it will not fit at all, which
    /// for a full atlas is the caller's cue to empty it and start again.
    pub fn mete(&mut self, px: u32, ch: char, ancho: u32, alto: u32) -> Option<Celda> {
        if let Some(c) = self.busca(px, ch) {
            return Some(c);
        }
        let (ancho, alto) = (ancho.max(1), alto.max(1));
        if ancho > self.lado || alto > self.lado {
            return None;
        }
        if self.x + ancho > self.lado {
            // Next shelf.
            self.x = 0;
            self.y += self.alto_fila;
            self.alto_fila = 0;
        }
        if self.y + alto > self.lado {
            return None;
        }
        let c = Celda {
            x: self.x,
            y: self.y,
            ancho,
            alto,
        };
        self.x += ancho;
        self.alto_fila = self.alto_fila.max(alto);
        self.celdas.insert((px, ch), c);
        Some(c)
    }

    /// Forget everything. The texture's old content is never read again
    /// because nothing points into it any more.
    pub fn vacia(&mut self) {
        self.x = 0;
        self.y = 0;
        self.alto_fila = 0;
        self.celdas.clear();
    }
}

/// The cell a glyph of `px` pixels is rasterised into, and how tall its mask
/// is.
///
/// The width is `Canvas::px_advance`'s, the baseline is `text_px`'s, and the
/// height is a quarter more than the size so that a descender -- the tail of
/// a «p», a «j» -- is inside the mask instead of cut off at the line's foot,
/// which is where the CPU painter happily draws it.
pub fn celda_de(px: u32) -> (lunartext::Cell, u32) {
    let px = px.max(1) as f32;
    (
        lunartext::Cell {
            width: (px * lunarbar::draw::TEXT_ADVANCE).round().max(1.0),
            em: px,
            baseline: px * lunarbar::draw::TEXT_BASELINE,
        },
        (px * 1.25).ceil() as u32,
    )
}

#[cfg(test)]
#[path = "atlas_tests.rs"]
mod tests;
