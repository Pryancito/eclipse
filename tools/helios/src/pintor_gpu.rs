//! The scene, painted on the card.
//!
//! This is the other half of [`crate::pintor::Lienzo`]: the same interpreter
//! that draws on the CPU hands its seven calls to a [`Cuadro`], which turns
//! them into instances, and [`Grafico`] draws them. The scene logic -- where
//! a label's baseline is, how a bar fills, what rotates -- lives in exactly
//! one place and neither painter has an opinion about it.
//!
//! Three things to know about the shape of this file:
//!
//! **Order is kept.** Shapes, meshes and letters are three pipelines, and a
//! scene mixes them in any order with transparency on top. So the frame is a
//! LIST OF PASSAGES, each a run of one kind, drawn in the order the painter
//! asked. Batching by pipeline would be fewer draw calls and the wrong
//! picture: a translucent plate would land under the thing it was written
//! over.
//!
//! **Nothing waits for the monitor.** The surface asks for `Immediate` and
//! settles for what it gets. Moebius decided that on 27-dic for the CPU
//! painter -- «prefiero que no vaya al ritmo del monitor» -- and a meter
//! paced by the screen would be measuring the screen.
//!
//! **It is the same picture, not the same pixels.** Where tiny-skia strokes a
//! line with butt caps and mitred joins, this draws a capsule per segment and
//! a disc at each bend, so a line reaches half a thickness past its ends and a
//! sharp corner is round. On a scene of plates, dials and traces that is
//! invisible; it is written down here because the two painters are supposed
//! to agree, and this is where they do not.
//!
//! **Everything here can fail into the CPU painter.** No card, no surface, no
//! device, a lost surface mid-run: each one answers `None` or drops the frame
//! and Helios goes on drawing the way it did before wgpu. A scene that fails
//! to appear is worse than a scene drawn slowly.

use crate::atlas::{celda_de, Estanteria};
use crate::pintor::Lienzo;
use lunarbar::draw::Rgb;

/// What a shape instance says. Mirrors `EntradaForma` in `escena.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct Forma {
    caja: [f32; 4],
    a: [f32; 4],
    b: [f32; 4],
    color: [f32; 4],
    tipo: u32,
    _relleno: [u32; 3],
}

/// One triangle corner of a polygon. Mirrors `EntradaMalla`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct Vertice {
    p: [f32; 2],
    color: [f32; 4],
}

/// One character. Mirrors `EntradaLetra`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct Letra {
    caja: [f32; 4],
    uv: [f32; 4],
    color: [f32; 4],
}

/// The size of the window, for the shader. Mirrors `Vista`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Vista {
    tam: [f32; 4],
}

/// A run of one kind of instance, in the order the painter asked for it.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Paso {
    Formas(u32, u32),
    Malla(u32, u32),
    Letras(u32, u32),
}

/// Colour and alpha the way the shader wants them.
fn tinta(c: Rgb, a: f32) -> [f32; 4] {
    [
        c.0 as f32 / 255.0,
        c.1 as f32 / 255.0,
        c.2 as f32 / 255.0,
        a.clamp(0.0, 1.0),
    ]
}

/// One frame's worth of instances, recorded in order.
///
/// It is a plain struct with no GPU in it, which is the point: everything
/// about WHERE a shape ends up can be checked on a machine with no card.
#[derive(Default)]
pub struct Cuadro {
    formas: Vec<Forma>,
    vertices: Vec<Vertice>,
    letras: Vec<Letra>,
    pasos: Vec<Paso>,
    /// What the frame is cleared to, from `Lienzo::clear`.
    fondo: [f32; 4],
    /// Glyphs the atlas was asked for while recording: (size, char).
    pedidas: Vec<(u32, char)>,
}

impl Cuadro {
    fn forma(&mut self, f: Forma) {
        let n = self.formas.len() as u32;
        self.formas.push(f);
        match self.pasos.last_mut() {
            Some(Paso::Formas(_, fin)) if *fin == n => *fin = n + 1,
            _ => self.pasos.push(Paso::Formas(n, n + 1)),
        }
    }

    fn triangulos(&mut self, vs: &[Vertice]) {
        if vs.is_empty() {
            return;
        }
        let n = self.vertices.len() as u32;
        self.vertices.extend_from_slice(vs);
        let fin = self.vertices.len() as u32;
        match self.pasos.last_mut() {
            Some(Paso::Malla(_, f)) if *f == n => *f = fin,
            _ => self.pasos.push(Paso::Malla(n, fin)),
        }
    }

    fn letra(&mut self, l: Letra) {
        let n = self.letras.len() as u32;
        self.letras.push(l);
        match self.pasos.last_mut() {
            Some(Paso::Letras(_, fin)) if *fin == n => *fin = n + 1,
            _ => self.pasos.push(Paso::Letras(n, n + 1)),
        }
    }

    /// The bytes of each kind, for the card.
    pub(crate) fn formas(&self) -> &[u8] {
        bytemuck::cast_slice(&self.formas)
    }
    pub(crate) fn vertices(&self) -> &[u8] {
        bytemuck::cast_slice(&self.vertices)
    }
    pub(crate) fn letras(&self) -> &[u8] {
        bytemuck::cast_slice(&self.letras)
    }

    /// The runs to draw, in the order the painter asked for them.
    pub(crate) fn pasos(&self) -> &[Paso] {
        &self.pasos
    }

    /// What the frame is cleared to.
    pub(crate) fn fondo(&self) -> [f32; 4] {
        self.fondo
    }

    /// Every (size, character) this frame needs in the atlas.
    pub(crate) fn pedidas(&self) -> &[(u32, char)] {
        &self.pedidas
    }

    /// Point each character at where its glyph ended up.
    ///
    /// The letters and the glyphs asked for are recorded in step, one of each
    /// per character, so this walks them together. A character the face does
    /// not have is pointed at the blank texel the atlas keeps in its corner,
    /// and the fragment shader drops it: nothing is drawn, and no quad is
    /// left sampling whatever happens to be at texel zero.
    pub(crate) fn coloca_letras(&mut self, e: &Estanteria, blanco: (u32, char)) {
        let lado = e.lado() as f32;
        let hueco = e.busca(blanco.0, blanco.1);
        for (l, (px, ch)) in self.letras.iter_mut().zip(self.pedidas.iter()) {
            let c = match e.busca(*px, *ch).or(hueco) {
                Some(c) => c,
                None => continue,
            };
            l.uv = [
                c.x as f32 / lado,
                c.y as f32 / lado,
                (c.x + c.ancho) as f32 / lado,
                (c.y + c.alto) as f32 / lado,
            ];
            // A glyph is drawn at the size it was rasterised, so the quad is
            // the cell: if the two ever disagreed the text would stretch, and
            // this is where it would show.
            l.caja[2] = l.caja[0] + c.ancho as f32;
            l.caja[3] = l.caja[1] + c.alto as f32;
        }
    }

    /// A shape's quad: its bounding box with a pixel of air for the
    /// antialiased edge to land in.
    fn caja(x0: f32, y0: f32, x1: f32, y1: f32) -> [f32; 4] {
        [
            x0.min(x1) - 1.5,
            y0.min(y1) - 1.5,
            x0.max(x1) + 1.5,
            y0.max(y1) + 1.5,
        ]
    }
}

impl Lienzo for Cuadro {
    fn clear(&mut self, c: Rgb) {
        self.fondo = tinta(c, 1.0);
        self.formas.clear();
        self.vertices.clear();
        self.letras.clear();
        self.pasos.clear();
        self.pedidas.clear();
    }

    fn text_px(&mut self, s: &str, x: i32, y: i32, px: i32, c: Rgb) {
        if px <= 0 {
            return;
        }
        let px = px as u32;
        let (celda, alto) = celda_de(px);
        let avance = celda.width;
        let color = tinta(c, 1.0);
        for (n, ch) in s.chars().enumerate() {
            if ch == ' ' {
                continue;
            }
            let bx = x as f32 + n as f32 * avance;
            self.pedidas.push((px, ch));
            // The uv is filled in by `Grafico` once the glyph is in the
            // atlas: here only the size and the place on screen are known.
            self.letra(Letra {
                caja: [bx, y as f32, bx + avance, y as f32 + alto as f32],
                uv: [0.0, 0.0, 0.0, 0.0],
                color,
            });
        }
    }

    fn round_rect_a(&mut self, x: i32, y: i32, w: i32, h: i32, rad: i32, c: Rgb, a: f32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let (x, y, w, h) = (x as f32, y as f32, w as f32, h as f32);
        self.forma(Forma {
            caja: Self::caja(x, y, x + w, y + h),
            a: [x + w / 2.0, y + h / 2.0, w / 2.0, h / 2.0],
            b: [(rad.max(0) as f32).min(w / 2.0).min(h / 2.0), 0.0, 0.0, 0.0],
            color: tinta(c, a),
            tipo: 0,
            _relleno: [0; 3],
        });
    }

    fn poly(&mut self, pts: &[(f32, f32)], c: Rgb, a: f32) {
        if pts.len() < 3 {
            return;
        }
        let color = tinta(c, a);
        let mut vs = Vec::new();
        for (p, q, r) in triangula(pts) {
            for (px, py) in [p, q, r] {
                vs.push(Vertice { p: [px, py], color });
            }
        }
        self.triangulos(&vs);
    }

    fn polyline(&mut self, pts: &[(f32, f32)], t: f32, c: Rgb, a: f32) {
        if pts.len() < 2 || t <= 0.0 {
            return;
        }
        let color = tinta(c, a);
        for par in pts.windows(2) {
            let (a0, b0) = (par[0], par[1]);
            self.forma(Forma {
                caja: Self::caja(
                    a0.0.min(b0.0) - t,
                    a0.1.min(b0.1) - t,
                    a0.0.max(b0.0) + t,
                    a0.1.max(b0.1) + t,
                ),
                a: [a0.0, a0.1, b0.0, b0.1],
                b: [t, 0.0, 0.0, 0.0],
                color,
                tipo: 3,
                _relleno: [0; 3],
            });
        }
        // Round joins, so a graph's trace does not come apart at every
        // sample: tiny-skia's default stroke joins its segments, and a
        // string of capsules without this shows a notch on the outside of
        // each bend.
        if t > 2.0 {
            for p in &pts[1..pts.len() - 1] {
                self.forma(Forma {
                    caja: Self::caja(p.0 - t, p.1 - t, p.0 + t, p.1 + t),
                    a: [p.0, p.1, t / 2.0, 0.0],
                    b: [0.0; 4],
                    color,
                    tipo: 1,
                    _relleno: [0; 3],
                });
            }
        }
    }

    fn disc(&mut self, x: f32, y: f32, d: f32, c: Rgb, a: f32) {
        if d <= 0.0 {
            return;
        }
        let r = d / 2.0;
        self.forma(Forma {
            caja: Self::caja(x, y, x + d, y + d),
            a: [x + r, y + r, r, 0.0],
            b: [0.0; 4],
            color: tinta(c, a),
            tipo: 1,
            _relleno: [0; 3],
        });
    }

    fn anillo(&mut self, x: f32, y: f32, d: f32, t: f32, c: Rgb, a: f32) {
        if d <= 0.0 || t <= 0.0 {
            return;
        }
        let r = d / 2.0;
        self.forma(Forma {
            caja: Self::caja(x, y, x + d, y + d),
            a: [x + r, y + r, r, 0.0],
            b: [t.min(d), 0.0, 0.0, 0.0],
            color: tinta(c, a),
            tipo: 2,
            _relleno: [0; 3],
        });
    }
}

/// Three corners of one triangle, in pixels.
pub(crate) type Triangulo = ((f32, f32), (f32, f32), (f32, f32));

/// Cut a polygon into triangles by clipping ears.
///
/// A polygon a model wrote can be concave, can be wound either way and can
/// have points on top of each other, so a fan from the first vertex is not
/// enough and a crash is not an option (`panic = "abort"`). This is bounded:
/// at most `n` passes over at most `n` points, and whatever is left when no
/// ear can be found is fanned so that SOMETHING of the shape appears.
fn triangula(pts: &[(f32, f32)]) -> Vec<Triangulo> {
    let mut salida: Vec<Triangulo> = Vec::new();
    if pts.len() < 3 {
        return salida;
    }
    let area: f32 = pts
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let q = pts[(i + 1) % pts.len()];
            p.0 * q.1 - q.0 * p.1
        })
        .sum::<f32>()
        / 2.0;
    let mut v: Vec<(f32, f32)> = pts.to_vec();
    if area < 0.0 {
        v.reverse();
    }
    let mut vueltas = 0;
    while v.len() > 3 {
        let n = v.len();
        let mut cortada = false;
        for i in 0..n {
            let (a, b, c) = (v[(i + n - 1) % n], v[i], v[(i + 1) % n]);
            if cruz(a, b, c) <= 0.0 {
                continue; // reflex corner: not an ear
            }
            if (0..n)
                .filter(|&j| j != i && j != (i + n - 1) % n && j != (i + 1) % n)
                // Un punto que coincide con una esquina no estorba: el puente a
                // un agujero pasa dos veces por los mismos (`trazo::relleno`),
                // y contandolos no habia oreja que cortar.
                .any(|j| ![a, b, c].contains(&v[j]) && dentro(v[j], a, b, c))
            {
                continue;
            }
            salida.push((a, b, c));
            v.remove(i);
            cortada = true;
            break;
        }
        vueltas += 1;
        if !cortada || vueltas > pts.len() + 2 {
            break;
        }
    }
    // The last ear, or a fan over what could not be cut.
    for i in 1..v.len().saturating_sub(1) {
        salida.push((v[0], v[i], v[i + 1]));
    }
    salida
}

/// Twice the signed area of the corner A-B-C.
fn cruz(a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> f32 {
    (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
}

/// Whether `p` is inside the triangle A-B-C.
fn dentro(p: (f32, f32), a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> bool {
    cruz(a, b, p) >= 0.0 && cruz(b, c, p) >= 0.0 && cruz(c, a, p) >= 0.0
}

#[cfg(test)]
#[path = "pintor_gpu_tests.rs"]
mod tests;
