//! The "Identidad" page: a group whose block is of type `identidad` draws
//! this machine's QR, code, fingerprint and signature bars instead of rows
//! of settings. All of it comes from `lunarbar::identidad`; the sizes are
//! computed here from the room the page has, like the rest of the panel.
//!
//! The QR is a plate of light modules with the dark ones drawn as cells:
//! a module is `paso` px, its cell one less, the same cell-and-gap the
//! window buttons and the bar's meters are drawn with. The quiet zone is
//! the four modules the QR standard asks for, so a phone reads it off a
//! dark screen.

use super::*;
use lunarbar::identidad::{self, Identidad};

/// The quiet zone round the QR, in modules (ISO/IEC 18004).
const MARGEN_QR: i32 = 4;
/// The largest and smallest module, px.
const PASO_MAX: i32 = 8;
const PASO_MIN: i32 = 3;
/// A signature bar's pitch, on the grid, and the gap that is left of it:
/// the bar is the pitch less the gap, a cell like the QR's modules.
const BARRA_PASO: i32 = 8;
const BARRA_HUECO: i32 = 2;
/// Room between the QR and the column beside it.
const SEPARA: i32 = 40;
const FILA: i32 = 28;

/// The page's state.
#[derive(Default)]
pub(super) struct Ident {
    /// The identity, or why it could not be read or made. `None` until the
    /// page is first shown.
    pub id: Option<Result<Identidad, String>>,
    pub nombre: String,
    /// REGENERAR was pressed once: the next press makes a new key.
    pub confirma: bool,
}

/// Where the page's parts are.
pub(super) struct IL {
    /// The QR's light plate, quiet zone included.
    pub placa: Rect,
    pub paso: i32,
    /// The column beside it: where labels and values start.
    pub col: i32,
    pub val: i32,
    pub top: i32,
    pub regenera: Rect,
}

pub(super) fn layout_ident(l: &Layout, p: &Panel, n: i32) -> IL {
    let (bx, by, bw, bh) = l.body;
    let rx = bx + PAD + 4;
    let rw = bw - 2 * PAD - 8;
    let top = by + PAD / 2 + NAV_ROW_H + 8;
    // The QR takes what is left of the height under the title, and at most
    // two fifths of the width, so the column beside it keeps its room.
    let lado = (bh - (top - by) - PAD - GLYPH_H - 8).min(rw * 2 / 5);
    let paso = (lado / (n + 2 * MARGEN_QR).max(1)).clamp(PASO_MIN, PASO_MAX);
    let w = (n + 2 * MARGEN_QR) * paso;
    let col = up4(rx + w + SEPARA);
    let lang = p.lang;
    let lw = [
        lang.s(Key::file_col_name),
        lang.s(Key::panel_id_key),
        lang.s(Key::panel_id_fingerprint),
        lang.s(Key::panel_id_signature),
        lang.s(Key::panel_id_regen),
    ]
    .iter()
    .map(|s| Canvas::text_width(s))
    .max()
    .unwrap_or(0);
    let val = up4(col + lw + 2 * PAD);
    let bw_ = up4(Canvas::text_width(lang.s(Key::panel_id_regen_caps)) + 2 * PAD);
    IL {
        placa: (rx, top, w, w),
        paso,
        col,
        val,
        top,
        regenera: (val, top + 7 * FILA + 2 * PAD, bw_, CTRL_H),
    }
}

impl Panel {
    pub(super) fn pagina_ident(&self) -> Option<usize> {
        if !self.busca.trim().is_empty() {
            return None;
        }
        self.cat
            .del_grupo(self.grupo)
            .into_iter()
            .find(|&i| self.cat.claves[i].tipo == Tipo::Identidad)
    }

    fn fichero_ident(&self, i: usize) -> std::path::PathBuf {
        self.cat.claves[i]
            .fichero
            .clone()
            .unwrap_or_else(|| identidad::FICHERO.into())
    }

    /// Reads the identity once the page is shown, making it the first time.
    pub(super) fn carga_ident(&mut self) {
        let Some(i) = self.pagina_ident() else { return };
        if self.ident.id.is_some() {
            return;
        }
        let f = self.fichero_ident(i);
        self.ident.id =
            Some(identidad::carga_o_crea(&f).map_err(|e| format!("{}: {e}", f.display())));
        self.ident.nombre = identidad::nombre();
    }

    /// REGENERAR: the first press asks, the second makes the new key.
    pub(super) fn regenera(&mut self) {
        let Some(i) = self.pagina_ident() else { return };
        if !self.ident.confirma {
            self.ident.confirma = true;
            self.status = self.lang.s(Key::panel_id_confirm).into();
            self.tono = Tono::Mal;
            return;
        }
        self.ident.confirma = false;
        let f = self.fichero_ident(i);
        match identidad::crea(&f) {
            Ok(id) => {
                self.status = self.lang.s(Key::panel_id_done).replace("{}", &id.huella());
                self.tono = Tono::Bien;
                self.ident.id = Some(Ok(id));
            }
            Err(e) => {
                self.status = format!("{}: {e}", f.display());
                self.tono = Tono::Mal;
            }
        }
    }
}

pub(super) fn draw(cv: &mut Canvas, l: &Layout, p: &Panel) {
    let lang = p.lang;
    let id = match &p.ident.id {
        Some(Ok(id)) => *id,
        Some(Err(e)) => {
            let (bx, by, bw, _) = l.body;
            let t = fit(e, bw - 2 * PAD - 8);
            cv.text(&t, bx + PAD + 4, by + PAD / 2 + NAV_ROW_H + 8, ink().warn);
            return;
        }
        None => return,
    };
    let qr = id.qr();
    let n = qr.len() as i32;
    let il = layout_ident(l, p, n);
    let (qx, qy, qw, _) = il.placa;

    // The plate, then a cell per dark module.
    cv.fill_rect_a(qx, qy, qw, qw, ink().text, 1.0);
    let o = MARGEN_QR * il.paso;
    for (y, fila) in qr.iter().enumerate() {
        for (x, &oscuro) in fila.iter().enumerate() {
            if oscuro {
                cv.fill_rect_a(
                    qx + o + x as i32 * il.paso,
                    qy + o + y as i32 * il.paso,
                    il.paso - 1,
                    il.paso - 1,
                    ink().ground,
                    1.0,
                );
            }
        }
    }
    cv.brackets(qx - 4, qy - 4, qw + 8, qw + 8, 10, 2, ink().gold);
    let codigo = id.codigo();
    cv.text(&fit(&codigo, qw), qx, qy + qw + 12, ink().dim);

    // The column beside it.
    let room = l.body.0 + l.body.2 - PAD - il.val;
    let mut y = il.top + 4;
    let etiqueta = |cv: &mut Canvas, k: Key, y: i32| cv.text(lang.s(k), il.col, y, ink().muted);
    etiqueta(cv, Key::file_col_name, y);
    cv.text(&fit(&p.ident.nombre, room), il.val, y, ink().cyan);
    y += FILA + 8;

    etiqueta(cv, Key::panel_id_key, y);
    let por_linea = ((room + GLYPH_W) / (5 * GLYPH_W)).max(1) as usize;
    for (k, linea) in id.grupos().chunks(por_linea).enumerate() {
        cv.text(
            &linea.join(" "),
            il.val,
            y + k as i32 * (GLYPH_H + 6),
            ink().muted,
        );
    }
    let lineas = id.grupos().len().div_ceil(por_linea) as i32;
    y += lineas * (GLYPH_H + 6) + FILA - GLYPH_H;

    etiqueta(cv, Key::panel_id_fingerprint, y);
    cv.text_bold(&id.huella(), il.val, y, ink().gold);
    cv.text(
        &fit(lang.s(Key::panel_id_fp_help), room + il.val - il.col),
        il.col,
        y + GLYPH_H + 8,
        ink().dim,
    );
    y += 2 * FILA + 8;

    etiqueta(cv, Key::panel_id_signature, y + 12);
    let alto = identidad::alto_barra(255);
    for (k, &b) in id.resumen().iter().enumerate() {
        let h = identidad::alto_barra(b);
        let col = if k < 4 { ink().gold } else { ink().cyan };
        cv.fill_rect_a(
            il.val + k as i32 * BARRA_PASO,
            y + alto - h,
            BARRA_PASO - BARRA_HUECO,
            h,
            col,
            1.0,
        );
    }

    let r = il.regenera;
    let fw = l.body.0 + l.body.2 - PAD - il.col;
    cv.hline(il.col, r.1 - PAD, fw, ink().hairline, 1.0);
    cv.text(
        lang.s(Key::panel_id_regen),
        il.col,
        r.1 + (CTRL_H - GLYPH_H) / 2,
        ink().text,
    );
    button(cv, r, lang.s(Key::panel_id_regen_caps), p.ident.confirma);
    cv.brackets(r.0 - 4, r.1 - 4, r.2 + 8, r.3 + 8, 8, 2, ink().gold);
    cv.text(
        &fit(lang.s(Key::panel_id_regen_help), fw),
        il.col,
        r.1 + CTRL_H + 12,
        ink().dim,
    );
}

impl State {
    /// The page's own keys: Enter and Space press REGENERAR, Esc takes a
    /// first press back. Everything else is the panel's.
    pub(super) fn ident_key(&mut self, key: u32) -> bool {
        match key {
            KEY_ENTER_WL | KEY_KPENTER_WL => self.panel.regenera(),
            KEY_SPACE if self.panel.busca.is_empty() => self.panel.regenera(),
            KEY_ESC_WL if self.panel.ident.confirma => {
                self.panel.ident.confirma = false;
                self.panel.status.clear();
                self.panel.tono = Tono::Plano;
            }
            _ => return false,
        }
        true
    }

    pub(super) fn ident_click(&mut self, x: i32, y: i32) -> bool {
        let Some(Ok(id)) = &self.panel.ident.id else {
            return false;
        };
        let n = id.qr().len() as i32;
        let il = layout_ident(&self.layout(), &self.panel, n);
        if hit(il.regenera, x, y) {
            self.panel.regenera();
            return true;
        }
        false
    }
}

/// What `--dump` draws: a key from a fixed seed, nothing written.
pub(super) fn muestra(p: &mut Panel) {
    p.ident.id = Some(Ok(Identidad::de_semilla(&[0x5e; 32])));
    p.ident.nombre = "eclipse".into();
}
