//! The "Identidad" page: a group whose block is of type `identidad` draws
//! this machine's QR, code, fingerprint and signature bars, whether it
//! announces itself on the network, and the Eclipse machines the beacon
//! has heard there, instead of rows of settings. What is drawn comes from
//! `lunarbar::identidad` and `lunarbar::faro`; the sizes are computed here
//! from the room the page has, like the rest of the panel.
//!
//! The QR is a plate of light modules with the dark ones drawn as cells:
//! a module is `paso` px, its cell one less, the same cell-and-gap the
//! window buttons and the bar's meters are drawn with. The quiet zone is
//! the four modules the QR standard asks for, so a phone reads it off a
//! dark screen.

use super::*;
use lunarbar::faro::{self, Visto};
use lunarbar::identidad::{self, Identidad};
use std::path::PathBuf;

/// The quiet zone round the QR, in modules (ISO/IEC 18004).
const MARGEN_QR: i32 = 4;
/// The largest and smallest module, px.
const PASO_MAX: i32 = 8;
const PASO_MIN: i32 = 3;
/// A signature bar's pitch, on the grid, and the gap that is left of it:
/// the bar is the pitch less the gap, a cell like the QR's modules.
const BARRA_PASO: i32 = 8;
const BARRA_HUECO: i32 = 2;
/// The same, half size, for a nearby machine's row.
const MINI_PASO: i32 = 4;
const MINI_HUECO: i32 = 1;
/// Room between the QR and the column beside it.
const SEPARA: i32 = 40;
const FILA: i32 = 28;
/// A nearby machine's row.
const CERCA_ROW_H: i32 = 24;

/// Where the page reads and writes: the panel's, or a test's.
pub(super) struct Rutas {
    pub conf: PathBuf,
    pub cerca: PathBuf,
    pub conocidas: PathBuf,
}

impl Default for Rutas {
    fn default() -> Self {
        Rutas {
            conf: faro::CONF.into(),
            cerca: faro::CERCA.into(),
            conocidas: faro::CONOCIDAS.into(),
        }
    }
}

/// The page's state.
#[derive(Default)]
pub(super) struct Ident {
    /// The identity, or why it could not be read or made. `None` until the
    /// page is first shown.
    pub id: Option<Result<Identidad, String>>,
    pub nombre: String,
    /// REGENERAR was pressed once: the next press makes a new key.
    pub confirma: bool,
    /// This machine announces itself, and in which network.
    pub visible: bool,
    pub red: Option<faro::Red>,
    /// The key was made on another machine (a copied disk).
    pub otra: bool,
    /// The machines the beacon heard, and which of them are known.
    pub cerca: Vec<Visto>,
    pub conocidas: Vec<(Identidad, String)>,
    /// 0 the switch, 1 REGENERAR, 2.. the nearby machines.
    pub foco: usize,
    /// The first nearby machine in view.
    pub top: usize,
    pub rutas: Rutas,
}

impl Ident {
    fn conocida(&self, v: &Visto) -> bool {
        self.conocidas.iter().any(|(id, _)| *id == v.anuncio.id)
    }

    /// Reads what the beacon and the files say now.
    pub fn refresca(&mut self) {
        let c = faro::conf(&self.rutas.conf);
        self.visible = c.visible;
        self.red = c.red;
        self.cerca = faro::cerca(&self.rutas.cerca, faro::ahora());
        self.conocidas = faro::conocidas(&self.rutas.conocidas);
        self.foco = self.foco.min(self.cerca.len() + 1);
    }
}

/// Where the page's parts are.
pub(super) struct IL {
    /// The QR's light plate, quiet zone included.
    pub placa: Rect,
    pub paso: i32,
    /// The column beside it: where labels and values start.
    pub col: i32,
    pub val: i32,
    /// The rows of the column, top to bottom.
    pub y_nombre: i32,
    pub y_clave: i32,
    pub por_linea: usize,
    pub y_huella: i32,
    pub y_firma: i32,
    pub interruptor: Rect,
    pub regenera: Rect,
    /// The nearby machines' title and rows.
    pub y_cerca: i32,
    pub filas: Vec<Rect>,
    pub caben: usize,
    /// Whether the help lines under the controls are drawn.
    pub ayudas: bool,
}

/// The page's parts with the help lines when the nearby machines still
/// get a row under them, without when they do not.
pub(super) fn layout_ident(l: &Layout, p: &Panel, n: i32) -> IL {
    let il = layout_con(l, p, n, true);
    if il.caben > 0 {
        il
    } else {
        layout_con(l, p, n, false)
    }
}

fn layout_con(l: &Layout, p: &Panel, n: i32, ayudas: bool) -> IL {
    let (bx, by, bw, bh) = l.body;
    let rx = bx + PAD + 4;
    let rw = bw - 2 * PAD - 8;
    let right = bx + bw - PAD;
    let top = by + PAD / 2 + NAV_ROW_H + 8;
    // The QR takes at most half the height under the title, so the nearby
    // machines keep the rest, and two fifths of the width, so the column
    // beside it keeps its room.
    let lado = ((bh - (top - by)) / 2).min(rw * 2 / 5);
    let paso = (lado / (n + 2 * MARGEN_QR).max(1)).clamp(PASO_MIN, PASO_MAX);
    let w = (n + 2 * MARGEN_QR) * paso;
    let col = up4(rx + w + SEPARA);
    let lang = p.lang;
    let lw = [
        Key::file_col_name,
        Key::panel_id_key,
        Key::panel_id_fingerprint,
        Key::panel_id_signature,
        Key::panel_id_visible,
        Key::panel_id_regen,
    ]
    .iter()
    .map(|k| Canvas::text_width(lang.s(*k)))
    .max()
    .unwrap_or(0);
    let val = up4(col + lw + PAD);
    let room = right - val;
    let por_linea = ((room + GLYPH_W) / (5 * GLYPH_W)).max(1) as usize;
    let lineas = 13usize.div_ceil(por_linea) as i32;

    let y_nombre = top + 4;
    let y_clave = y_nombre + FILA + 8;
    let y_huella = y_clave + lineas * (GLYPH_H + 6) + FILA - GLYPH_H;
    let y_firma = y_huella + FILA + 4;
    let alto = identidad::alto_barra(255);
    let y_interruptor = y_firma + alto + PAD + if ayudas { 8 } else { 4 };
    let interruptor = (val, y_interruptor, SWITCH_W, SWITCH_H);
    let bw_ = up4(Canvas::text_width(lang.s(Key::panel_id_regen_caps)) + 2 * PAD);
    let regenera = (val, y_interruptor + if ayudas { 2 * FILA } else { FILA + 4 }, bw_, CTRL_H);

    let bajo_qr = top + w + 12 + GLYPH_H;
    let ayuda_h = if ayudas { 8 + GLYPH_H } else { 0 };
    let y_cerca = up4(bajo_qr.max(regenera.1 + CTRL_H + ayuda_h) + PAD);
    let y0 = y_cerca + NAV_ROW_H;
    let caben = ((by + bh - PAD / 2 - y0) / CERCA_ROW_H).max(0) as usize;
    let y_cerca = if caben > 0 { y_cerca } else { by + bh };
    let filas = (0..caben.min(p.ident.cerca.len().saturating_sub(p.ident.top)))
        .map(|k| (rx, y0 + k as i32 * CERCA_ROW_H, right - rx, CERCA_ROW_H))
        .collect();
    IL {
        placa: (rx, top, w, w),
        paso,
        col,
        val,
        y_nombre,
        y_clave,
        por_linea,
        y_huella,
        y_firma,
        interruptor,
        regenera,
        y_cerca,
        filas,
        caben,
        ayudas,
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

    /// Reads the identity once the page is shown, making it the first time,
    /// and what the beacon heard every time.
    pub(super) fn carga_ident(&mut self) {
        let Some(i) = self.pagina_ident() else { return };
        self.ident.refresca();
        if self.ident.id.is_some() {
            return;
        }
        let f = self.fichero_ident(i);
        self.ident.id =
            Some(identidad::carga_o_crea(&f).map_err(|e| format!("{}: {e}", f.display())));
        self.ident.otra = identidad::de_otra_maquina(&f);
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
                self.ident.otra = false;
            }
            Err(e) => {
                self.status = format!("{}: {e}", f.display());
                self.tono = Tono::Mal;
            }
        }
    }

    /// The switch: written at once, the beacon reads it within a second.
    pub(super) fn alterna_visible(&mut self) {
        let si = !self.ident.visible;
        // Visible in the network it is turned on in, and nowhere else.
        let red = faro::redes().first().copied();
        if si && red.is_none() {
            self.status = self.lang.s(Key::panel_id_no_network).into();
            self.tono = Tono::Mal;
            return;
        }
        match faro::pon_visible(&self.ident.rutas.conf, si, red) {
            Ok(()) => {
                self.ident.visible = si;
                self.ident.red = red.filter(|_| si);
                let k = if si {
                    Key::panel_id_now_visible
                } else {
                    Key::panel_id_now_hidden
                };
                self.status = self.lang.s(k).into();
                self.tono = Tono::Bien;
            }
            Err(e) => {
                self.status = format!("{}: {e}", self.ident.rutas.conf.display());
                self.tono = Tono::Mal;
            }
        }
    }

    /// Marks the nearby machine `k` as known, or takes the mark off.
    pub(super) fn alterna_conocida(&mut self, k: usize) {
        let Some(v) = self.ident.cerca.get(k) else { return };
        let a = v.anuncio.clone();
        match faro::alterna_conocida(&self.ident.rutas.conocidas, &a) {
            Ok(es) => {
                let key = if es {
                    Key::panel_id_marked
                } else {
                    Key::panel_id_unmarked
                };
                self.status = self.lang.s(key).replace("{}", &a.nombre);
                self.tono = Tono::Bien;
                self.ident.conocidas = faro::conocidas(&self.ident.rutas.conocidas);
            }
            Err(e) => {
                self.status = format!("{}: {e}", self.ident.rutas.conocidas.display());
                self.tono = Tono::Mal;
            }
        }
    }

    /// Enter on what has the focus.
    fn ident_accion(&mut self) {
        match self.ident.foco {
            0 => self.alterna_visible(),
            1 => self.regenera(),
            k => self.alterna_conocida(k - 2),
        }
    }
}

/// 32 bars from `h`, `paso` apart, `escala` of the full height.
#[allow(clippy::too_many_arguments)]
fn barras(cv: &mut Canvas, h: &[u8; 32], x: i32, y: i32, paso: i32, hueco: i32, escala: i32, alfa: f32) {
    let alto = identidad::alto_barra(255) / escala;
    for (k, &b) in h.iter().enumerate() {
        let bh = identidad::alto_barra(b) / escala;
        let col = if k < 4 { ink().gold } else { ink().cyan };
        cv.fill_rect_a(x + k as i32 * paso, y + alto - bh, paso - hueco, bh, col, alfa);
    }
}

fn foco(cv: &mut Canvas, r: Rect) {
    cv.brackets(r.0 - 4, r.1 - 4, r.2 + 8, r.3 + 8, 8, 2, ink().gold);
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
    let right = l.body.0 + l.body.2 - PAD;

    // The plate, then a cell per dark module.
    cv.fill_rect_a(qx, qy, qw, qw, ink().text, 1.0);
    let o = MARGEN_QR * il.paso;
    // The gap between cells only where a module is big enough to keep
    // most of itself: below 5 px a phone reads whole modules better.
    let hueco = if il.paso >= 5 { 1 } else { 0 };
    for (y, fila) in qr.iter().enumerate() {
        for (x, &oscuro) in fila.iter().enumerate() {
            if oscuro {
                cv.fill_rect_a(
                    qx + o + x as i32 * il.paso,
                    qy + o + y as i32 * il.paso,
                    il.paso - hueco,
                    il.paso - hueco,
                    ink().ground,
                    1.0,
                );
            }
        }
    }
    cv.brackets(qx - 4, qy - 4, qw + 8, qw + 8, 10, 2, ink().gold);
    cv.text(&fit(&id.codigo(), qw), qx, qy + qw + 12, ink().dim);

    // The column beside it.
    let room = right - il.val;
    let etiqueta = |cv: &mut Canvas, k: Key, y: i32| cv.text(lang.s(k), il.col, y, ink().muted);
    etiqueta(cv, Key::file_col_name, il.y_nombre);
    if p.ident.otra {
        // The warning first: a long name gives way, it does not.
        let aviso = lang.s(Key::panel_id_cloned);
        let min = 8 * GLYPH_W;
        let aw = (aviso.chars().count() as i32 * GLYPH_W).min(room - min - PAD);
        let nw = cv.text(&fit(&p.ident.nombre, room - aw - PAD), il.val, il.y_nombre, ink().cyan);
        cv.text(&fit(aviso, aw), il.val + nw + PAD, il.y_nombre, ink().warn);
    } else {
        cv.text(&fit(&p.ident.nombre, room), il.val, il.y_nombre, ink().cyan);
    }

    etiqueta(cv, Key::panel_id_key, il.y_clave);
    for (k, linea) in id.grupos().chunks(il.por_linea).enumerate() {
        let y = il.y_clave + k as i32 * (GLYPH_H + 6);
        cv.text(&linea.join(" "), il.val, y, ink().muted);
    }

    etiqueta(cv, Key::panel_id_fingerprint, il.y_huella);
    let hw = cv.text_bold(&id.huella_larga(), il.val, il.y_huella, ink().gold);
    let help = fit(lang.s(Key::panel_id_fp_help), room - hw - PAD);
    cv.text(&help, il.val + hw + PAD, il.y_huella, ink().dim);

    let alto = identidad::alto_barra(255);
    etiqueta(cv, Key::panel_id_signature, il.y_firma + (alto - GLYPH_H) / 2);
    barras(cv, &id.resumen(), il.val, il.y_firma, BARRA_PASO, BARRA_HUECO, 1, 1.0);

    let r = il.interruptor;
    cv.hline(il.col, r.1 - PAD, right - il.col, ink().hairline, 1.0);
    let cy = r.1 + (r.3 - GLYPH_H) / 2;
    etiqueta(cv, Key::panel_id_visible, cy);
    let on = p.ident.visible;
    let col = if on { ink().ok } else { ink().muted };
    glass::cell(cv, r.0, r.1, r.2, r.3, ink().well, 1.0);
    frame(cv, r, if on { col } else { ink().hairline });
    let kw = (r.2 - 4) / 2;
    let kx = if on { r.0 + r.2 - 2 - kw } else { r.0 + 2 };
    cv.fill_rect_a(kx, r.1 + 3, kw, r.3 - 6, col, 1.0);
    let word = if on {
        lang.s(Key::panel_on)
    } else {
        lang.s(Key::hunt_sched_off)
    };
    cv.text(word, r.0 + r.2 + 12, cy, col);
    if il.ayudas {
        let t = match (on, p.ident.red) {
            (true, Some(red)) => lang.s(Key::panel_id_visible_in).replace("{}", &red.texto()),
            _ => lang.s(Key::panel_id_visible_help).to_string(),
        };
        let help = fit(&t, right - il.val);
        cv.text(&help, il.val, r.1 + r.3 + 8, ink().dim);
    }

    let r = il.regenera;
    let ry = r.1 + (CTRL_H - GLYPH_H) / 2;
    cv.text(lang.s(Key::panel_id_regen), il.col, ry, ink().text);
    button(cv, r, lang.s(Key::panel_id_regen_caps), p.ident.confirma);
    if il.ayudas {
        let help = fit(lang.s(Key::panel_id_regen_help), right - il.val);
        cv.text(&help, il.val, r.1 + r.3 + 8, ink().dim);
    }
    match p.ident.foco {
        0 => foco(cv, il.interruptor),
        1 => foco(cv, il.regenera),
        _ => {}
    }

    // The machines the beacon heard, when a row of them fits.
    if il.caben == 0 {
        return;
    }
    let rx = qx;
    let ty = il.y_cerca + (NAV_ROW_H - GLYPH_H) / 2;
    let tw = cv.text_bold(lang.s(Key::panel_id_near), rx, ty, ink().text);
    let cuantas = format!("{:02}", p.ident.cerca.len());
    let cw = Canvas::text_width(&cuantas);
    cv.hline(rx + tw + 12, ty + GLYPH_H / 2, right - rx - tw - cw - 24, ink().hairline, 1.0);
    cv.text(&cuantas, right - cw, ty, ink().muted);
    if p.ident.cerca.is_empty() {
        cv.text(lang.s(Key::panel_id_none), rx, il.y_cerca + NAV_ROW_H + 4, ink().dim);
        return;
    }
    let mini = 32 * MINI_PASO;
    let c_nombre = rx + mini + PAD;
    let c_huella = up4(c_nombre + 24 * GLYPH_W);
    let c_ip = up4(c_huella + 12 * GLYPH_W);
    let c_estado = up4(c_ip + 18 * GLYPH_W);
    for (k, f) in il.filas.iter().enumerate() {
        let i = p.ident.top + k;
        let v = &p.ident.cerca[i];
        let a = &v.anuncio;
        let y = f.1 + (CERCA_ROW_H - GLYPH_H) / 2;
        barras(cv, &a.id.resumen(), rx, f.1 + 4, MINI_PASO, MINI_HUECO, 2, 0.85);
        cv.text(&fit(&a.nombre, c_huella - c_nombre - PAD), c_nombre, y, ink().text);
        cv.text(&a.id.huella(), c_huella, y, ink().gold);
        cv.text(&a.ip.to_string(), c_ip, y, ink().dim);
        let (w, c) = if p.ident.conocida(v) {
            (Key::panel_id_known, ink().cyan)
        } else if faro::suplanta(a, &p.ident.conocidas) {
            (Key::panel_id_impostor, ink().warn)
        } else {
            (Key::panel_id_new, ink().gold)
        };
        if c_estado < right {
            cv.text(&fit(lang.s(w), right - c_estado), c_estado, y, c);
        }
        if p.ident.foco == i + 2 {
            foco(cv, (f.0, f.1 + 2, f.2, f.3 - 4));
        }
    }
    let mas = p.ident.cerca.len().saturating_sub(p.ident.top + il.filas.len());
    if mas > 0 || p.ident.top > 0 {
        let t = format!(
            "{}–{} / {}",
            p.ident.top + 1,
            p.ident.top + il.filas.len(),
            p.ident.cerca.len()
        );
        let w = Canvas::text_width(&t);
        cv.text(&t, right - w, l.body.1 + l.body.3 - GLYPH_H - 4, ink().dim);
    } else if p.ident.foco >= 2 {
        let y = il.filas.last().map_or(0, |f| f.1 + CERCA_ROW_H + 4);
        cv.text(lang.s(Key::panel_id_near_help), rx, y, ink().dim);
    }
}

impl State {
    /// The page's own keys: ↑↓ move between the switch, REGENERAR and the
    /// nearby machines, Enter or Space acts on the one in focus, ←→ flip
    /// the switch, Esc takes a first REGENERAR back. Everything else is
    /// the panel's. Any key reads the beacon's list again.
    pub(super) fn ident_key(&mut self, key: u32) -> bool {
        self.panel.ident.refresca();
        let n = self.panel.ident.cerca.len() + 2;
        let caben = match &self.panel.ident.id {
            Some(Ok(id)) => {
                let q = id.qr().len() as i32;
                layout_ident(&self.layout(), &self.panel, q).caben.max(1)
            }
            _ => 1,
        };
        let foco = self.panel.ident.foco;
        match key {
            KEY_UP_WL => self.panel.ident.foco = foco.saturating_sub(1),
            KEY_DOWN_WL => self.panel.ident.foco = (foco + 1).min(n - 1),
            KEY_LEFT_WL | KEY_RIGHT_WL if foco == 0 => self.panel.alterna_visible(),
            KEY_ENTER_WL | KEY_KPENTER_WL => self.panel.ident_accion(),
            KEY_SPACE if self.panel.busca.is_empty() => self.panel.ident_accion(),
            KEY_ESC_WL if self.panel.ident.confirma => {
                self.panel.ident.confirma = false;
                self.panel.status.clear();
                self.panel.tono = Tono::Plano;
            }
            _ => return false,
        }
        if self.panel.ident.foco != 1 && self.panel.ident.confirma {
            self.panel.ident.confirma = false;
            self.panel.status.clear();
            self.panel.tono = Tono::Plano;
        }
        // Keep the focused machine in view.
        if let Some(k) = self.panel.ident.foco.checked_sub(2) {
            let id = &mut self.panel.ident;
            if k < id.top {
                id.top = k;
            } else if k >= id.top + caben {
                id.top = k + 1 - caben;
            }
        }
        true
    }

    pub(super) fn ident_click(&mut self, x: i32, y: i32) -> bool {
        self.panel.ident.refresca();
        let Some(Ok(id)) = &self.panel.ident.id else {
            return false;
        };
        let n = id.qr().len() as i32;
        let il = layout_ident(&self.layout(), &self.panel, n);
        if hit(il.interruptor, x, y) {
            self.panel.ident.foco = 0;
            self.panel.alterna_visible();
        } else if hit(il.regenera, x, y) {
            self.panel.ident.foco = 1;
            self.panel.regenera();
        } else if let Some(k) = il.filas.iter().position(|r| hit(*r, x, y)) {
            let i = self.panel.ident.top + k;
            if self.panel.ident.foco == i + 2 {
                self.panel.alterna_conocida(i);
            }
            self.panel.ident.foco = i + 2;
        } else {
            return false;
        }
        true
    }
}

/// What `--dump` draws: a key from a fixed seed and three made-up
/// neighbours, nothing read or written.
pub(super) fn muestra(p: &mut Panel) {
    p.ident.id = Some(Ok(Identidad::de_semilla(&[0x5e; 32])));
    p.ident.nombre = "eclipse".into();
    p.ident.visible = true;
    let ahora = faro::ahora();
    p.ident.cerca = [
        ("taller-rtx", 0x31, [192, 168, 1, 23]),
        ("portatil-lab", 0x42, [192, 168, 1, 41]),
        ("eclipse-qemu", 0x53, [10, 0, 2, 15]),
    ]
    .iter()
    .map(|&(n, s, ip)| Visto {
        anuncio: faro::Anuncio {
            id: Identidad::de_semilla(&[s; 32]),
            nombre: n.into(),
            ip: ip.into(),
            t: ahora,
        },
        visto: ahora,
    })
    .collect();
    p.ident.red = faro::Red::de_texto("192.168.1.0/24");
    // A known machine, a new one, and a new key under a known name.
    p.ident.conocidas = vec![
        (p.ident.cerca[0].anuncio.id, "taller-rtx".into()),
        (Identidad::de_semilla(&[0x64; 32]), "eclipse-qemu".into()),
    ];
}
