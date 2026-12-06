//! The "Identidad" page: a group whose block is of type `identidad` draws
//! this machine's QR, algorithm, fingerprint and signature bars, whether it
//! announces itself on the network, the buttons that copy, bring back and
//! remake its key, and the Eclipse machines the beacon has proven there,
//! instead of rows of settings. What is drawn comes from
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
use lunarbar::identidad::{self, Huella, Identidad};
use std::path::PathBuf;

/// The quiet zone round the QR, in modules (ISO/IEC 18004).
const MARGEN_QR: i32 = 4;
/// The largest and smallest module, px.
const PASO_MAX: i32 = 8;
const PASO_MIN: i32 = 3;
/// A signature bar's pitch and the gap that is left of it: the bar is the
/// pitch less the gap, a cell like the QR's modules. Narrower when the
/// column has no room for 48 of them, half size for a nearby machine's
/// row.
const BARRA_PASO: i32 = 8;
const BARRA_HUECO: i32 = 2;
const MINI_PASO: i32 = 4;
const MINI_HUECO: i32 = 1;
/// How many bars are gold: the bytes of the fingerprint read aloud, and
/// of the short one in a list.
const ORO: usize = 10;
const ORO_MINI: usize = 4;
/// Room between the QR and the column beside it.
const SEPARA: i32 = 40;
const FILA: i32 = 28;
/// A nearby machine's row.
const CERCA_ROW_H: i32 = 24;
/// The buttons' gap.
const BOTON_HUECO: i32 = 8;
/// The longest copy code typed: 55 letters and some to spare.
const MAX_TECLEO: usize = 72;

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

/// What a second press confirms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pide {
    Exportar,
    Importar,
    Regenerar,
}

/// The page's state.
#[derive(Default)]
pub(super) struct Ident {
    /// The identity, or why it could not be read or made. `None` until the
    /// page is first shown.
    pub id: Option<Result<Identidad, String>>,
    pub nombre: String,
    /// A button pressed once: the next press does it.
    pub confirma: Option<Pide>,
    /// The copy of the seed, while it is shown.
    pub copia: Option<String>,
    /// A copy being typed in, while IMPORTAR waits for it.
    pub tecleo: Option<String>,
    /// This machine announces itself, and in which network.
    pub visible: bool,
    pub red: Option<faro::Red>,
    /// The key was made on another machine (a copied disk).
    pub otra: bool,
    /// The machines the beacon proved, and which of them are known.
    pub cerca: Vec<Visto>,
    pub conocidas: Vec<(Huella, String)>,
    /// 0 the switch, 1 EXPORTAR, 2 IMPORTAR, 3 REGENERAR, 4.. the nearby
    /// machines.
    pub foco: usize,
    /// The first nearby machine in view.
    pub top: usize,
    pub rutas: Rutas,
}

/// The focus of the first nearby machine.
pub(super) const PRIMERA: usize = 4;

impl Ident {
    fn conocida(&self, v: &Visto) -> bool {
        self.conocidas.iter().any(|(h, _)| *h == v.huella)
    }

    /// Reads what the beacon and the files say now.
    pub fn refresca(&mut self) {
        let c = faro::conf(&self.rutas.conf);
        self.visible = c.visible;
        self.red = c.red;
        self.cerca = faro::cerca(&self.rutas.cerca, faro::ahora());
        self.conocidas = faro::conocidas(&self.rutas.conocidas);
        self.foco = self.foco.min(self.cerca.len() + PRIMERA - 1);
    }

    /// Forgets a first press, a copy shown and a copy being typed.
    pub fn suelta(&mut self) {
        self.confirma = None;
        self.copia = None;
        self.tecleo = None;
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
    pub y_algo: i32,
    pub y_donde: i32,
    pub y_huella: i32,
    pub y_firma: i32,
    /// The signature's bar pitch and gap: full or half size.
    pub barra: (i32, i32),
    pub interruptor: Rect,
    /// EXPORTAR, IMPORTAR, REGENERAR, and whether their label is beside
    /// them.
    pub botones: [Rect; 3],
    pub con_etiqueta: bool,
    /// The nearby machines' title and rows.
    pub y_cerca: i32,
    pub filas: Vec<Rect>,
    pub caben: usize,
    /// Whether the help lines under the rows are drawn.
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

const BOTONES: [Key; 3] = [
    Key::panel_id_export_caps,
    Key::panel_id_import_caps,
    Key::panel_id_regen_caps,
];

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
        Key::panel_id_algo,
        Key::panel_id_where,
        Key::panel_id_fingerprint,
        Key::panel_id_signature,
        Key::panel_id_visible,
        Key::panel_id_keys,
    ]
    .iter()
    .map(|k| Canvas::text_width(lang.s(*k)))
    .max()
    .unwrap_or(0);
    let val = up4(col + lw + PAD);
    let room = right - val;
    // The widest bars that fit: 6 px cells, 4 px ones, or half size.
    let barra = [(BARRA_PASO, BARRA_HUECO), (BARRA_PASO - 2, BARRA_HUECO), (MINI_PASO, MINI_HUECO)]
        .into_iter()
        .find(|(paso, _)| identidad::BARRAS as i32 * paso <= room)
        .unwrap_or((MINI_PASO, MINI_HUECO));
    // A row with a help line under it is taller when the help is drawn.
    let ayuda = if ayudas { GLYPH_H + 6 } else { 0 };

    let y_nombre = top + 4;
    let y_algo = y_nombre + FILA;
    let y_donde = y_algo + FILA + ayuda;
    let y_huella = y_donde + FILA;
    let y_firma = y_huella + FILA;
    let alto = identidad::alto_barra(255);
    let y_interruptor = y_firma + alto + PAD + if ayudas { 8 } else { 4 };
    let interruptor = (val, y_interruptor, SWITCH_W, SWITCH_H);
    let yb = y_interruptor + if ayudas { 2 * FILA } else { FILA + 4 };
    let anchos = BOTONES.map(|k| up4(Canvas::text_width(lang.s(k)) + 2 * PAD));
    let total: i32 = anchos.iter().sum::<i32>() + 2 * BOTON_HUECO;
    // The buttons beside their label when they fit there, from the label's
    // column, without it, when they do not.
    let con_etiqueta = val + total <= right;
    let mut x = if con_etiqueta { val } else { col };
    let botones = anchos.map(|w| {
        let r = (x, yb, w, CTRL_H);
        x += w + BOTON_HUECO;
        r
    });

    let bajo_qr = top + w + 12 + GLYPH_H;
    // The line under the buttons is kept even without help: it is where
    // a copy is shown and typed.
    let y_cerca = up4(bajo_qr.max(yb + CTRL_H + 8 + GLYPH_H) + PAD);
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
        y_algo,
        y_donde,
        y_huella,
        y_firma,
        barra,
        interruptor,
        botones,
        con_etiqueta,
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

    /// Where the seed is: the block's `fichero` when it has one (a test's),
    /// `~/.e-keys/ml-dsa-87` when not.
    fn fichero_ident(&self, i: usize) -> std::path::PathBuf {
        self.cat.claves[i]
            .fichero
            .clone()
            .unwrap_or_else(identidad::fichero)
    }

    /// Reads the identity once the page is shown, making it the first time,
    /// and what the beacon proved every time.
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

    /// Whether this is the second press of `b`; the first one asks.
    fn segunda(&mut self, b: Pide, pregunta: Key) -> bool {
        if self.ident.confirma == Some(b) {
            self.ident.confirma = None;
            return true;
        }
        self.ident.suelta();
        self.ident.confirma = Some(b);
        self.status = self.lang.s(pregunta).into();
        self.tono = Tono::Mal;
        false
    }

    fn ya_tiene(&mut self, id: Identidad, k: Key) {
        self.status = self.lang.s(k).replace("{}", &id.huella().larga());
        self.tono = Tono::Bien;
        self.ident.id = Some(Ok(id));
        self.ident.otra = false;
    }

    fn falla(&mut self, f: &std::path::Path, e: std::io::Error) {
        self.status = format!("{}: {e}", f.display());
        self.tono = Tono::Mal;
    }

    /// REGENERAR: the first press asks, the second makes the new key.
    pub(super) fn regenera(&mut self) {
        let Some(i) = self.pagina_ident() else { return };
        if !self.segunda(Pide::Regenerar, Key::panel_id_confirm) {
            return;
        }
        let f = self.fichero_ident(i);
        match identidad::crea(&f) {
            Ok(id) => self.ya_tiene(id, Key::panel_id_done),
            Err(e) => self.falla(&f, e),
        }
    }

    /// EXPORTAR: the first press warns, the second shows the copy of the
    /// seed until Esc or the focus moves.
    pub(super) fn exporta(&mut self) {
        let Some(i) = self.pagina_ident() else { return };
        if !self.segunda(Pide::Exportar, Key::panel_id_export_confirm) {
            return;
        }
        let f = self.fichero_ident(i);
        match identidad::semilla(&f) {
            Ok(Some(s)) => {
                self.ident.copia = Some(identidad::copia(&s));
                self.status = self.lang.s(Key::panel_id_export_shown).into();
                self.tono = Tono::Mal;
            }
            Ok(None) => self.falla(&f, std::io::ErrorKind::NotFound.into()),
            Err(e) => self.falla(&f, e),
        }
    }

    /// IMPORTAR: opens the line to type a copy in.
    pub(super) fn abre_importa(&mut self) {
        self.ident.suelta();
        self.ident.tecleo = Some(String::new());
        self.status = self.lang.s(Key::panel_id_import_type).into();
        self.tono = Tono::Plano;
    }

    /// Enter on the copy typed: a bad one says so, a good one asks once,
    /// then replaces the key with it.
    pub(super) fn importa(&mut self) {
        let Some(i) = self.pagina_ident() else { return };
        let Some(t) = self.ident.tecleo.clone() else { return };
        if identidad::de_copia(&t).is_none() {
            self.ident.confirma = None;
            self.status = self.lang.s(Key::panel_id_import_bad).into();
            self.tono = Tono::Mal;
            return;
        }
        if self.ident.confirma != Some(Pide::Importar) {
            self.ident.confirma = Some(Pide::Importar);
            self.status = self.lang.s(Key::panel_id_import_confirm).into();
            self.tono = Tono::Mal;
            return;
        }
        self.ident.suelta();
        let f = self.fichero_ident(i);
        match identidad::importa(&f, &t) {
            Ok(id) => self.ya_tiene(id, Key::panel_id_imported),
            Err(e) => self.falla(&f, e),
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
        let Some(v) = self.ident.cerca.get(k).cloned() else { return };
        match faro::alterna_conocida(&self.ident.rutas.conocidas, &v) {
            Ok(es) => {
                let key = if es {
                    Key::panel_id_marked
                } else {
                    Key::panel_id_unmarked
                };
                self.status = self.lang.s(key).replace("{}", &v.nombre);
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
            1 => self.exporta(),
            2 if self.ident.tecleo.is_some() => self.importa(),
            2 => self.abre_importa(),
            3 => self.regenera(),
            k => self.alterna_conocida(k - PRIMERA),
        }
    }
}

/// The bars of `h`, `paso` apart, `escala` of the full height, the first
/// `oro` gold.
#[allow(clippy::too_many_arguments)]
fn barras(cv: &mut Canvas, h: &[u8], x: i32, y: i32, (paso, hueco): (i32, i32), escala: i32, oro: usize, alfa: f32) {
    let alto = identidad::alto_barra(255) / escala;
    for (k, &b) in h.iter().enumerate() {
        let bh = identidad::alto_barra(b) / escala;
        let col = if k < oro { ink().gold } else { ink().cyan };
        cv.fill_rect_a(x + k as i32 * paso, y + alto - bh, paso - hueco, bh, col, alfa);
    }
}

fn foco(cv: &mut Canvas, r: Rect) {
    cv.brackets(r.0 - 4, r.1 - 4, r.2 + 8, r.3 + 8, 8, 2, ink().gold);
}

/// `texto` without spaces, upper case, in groups of five: how a copy is
/// shown and typed.
fn en_grupos(texto: &str) -> String {
    let t: Vec<char> = texto
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    t.chunks(5)
        .map(|g| g.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn draw(cv: &mut Canvas, l: &Layout, p: &Panel) {
    let lang = p.lang;
    let id = match &p.ident.id {
        Some(Ok(id)) => id,
        Some(Err(e)) => {
            let (bx, by, bw, _) = l.body;
            let t = fit(e, bw - 2 * PAD - 8);
            cv.text(&t, bx + PAD + 4, by + PAD / 2 + NAV_ROW_H + 8, ink().warn);
            return;
        }
        None => return,
    };
    let huella = id.huella();
    let qr = huella.qr();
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
    cv.text(&fit(&huella.codigo(), qw), qx, qy + qw + 12, ink().dim);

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

    etiqueta(cv, Key::panel_id_algo, il.y_algo);
    let aw = cv.text("ML-DSA-87", il.val, il.y_algo, ink().text);
    let tag = "CNSA 2.0";
    let tr = (il.val + aw + PAD, il.y_algo - 4, Canvas::text_width(tag) + 12, GLYPH_H + 8);
    if tr.0 + tr.2 <= right {
        frame(cv, tr, ink().gold);
        cv.text(tag, tr.0 + 6, il.y_algo, ink().gold);
    }
    if il.ayudas {
        let t = fit(lang.s(Key::panel_id_algo_help), room);
        cv.text(&t, il.val, il.y_algo + GLYPH_H + 8, ink().dim);
    }

    etiqueta(cv, Key::panel_id_where, il.y_donde);
    let carpeta = format!("~/{}/", identidad::CARPETA);
    let cw = cv.text(&carpeta, il.val, il.y_donde, ink().cyan);
    let t = fit(lang.s(Key::panel_id_where_help), room - cw - PAD);
    cv.text(&t, il.val + cw + PAD, il.y_donde, ink().dim);

    etiqueta(cv, Key::panel_id_fingerprint, il.y_huella);
    let hw = cv.text_bold(&huella.larga(), il.val, il.y_huella, ink().gold);
    let help = fit(lang.s(Key::panel_id_fp_help), room - hw - PAD);
    cv.text(&help, il.val + hw + PAD, il.y_huella, ink().dim);

    let alto = identidad::alto_barra(255);
    etiqueta(cv, Key::panel_id_signature, il.y_firma + (alto - GLYPH_H) / 2);
    barras(cv, &huella.0, il.val, il.y_firma, il.barra, 1, ORO, 1.0);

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
        cv.text(&fit(&t, room), il.val, r.1 + r.3 + 8, ink().dim);
    }

    let b0 = il.botones[0];
    if il.con_etiqueta {
        etiqueta(cv, Key::panel_id_keys, b0.1 + (CTRL_H - GLYPH_H) / 2);
    }
    let cual = [Pide::Exportar, Pide::Importar, Pide::Regenerar];
    for ((r, k), pide) in il.botones.iter().zip(BOTONES).zip(cual) {
        let encendido = p.ident.confirma == Some(pide)
            || (pide == Pide::Exportar && p.ident.copia.is_some())
            || (pide == Pide::Importar && p.ident.tecleo.is_some());
        if r.0 + r.2 <= right {
            button(cv, *r, lang.s(k), encendido);
        }
    }
    // Under the buttons: the copy shown, the copy being typed, or help.
    let (xl, yl) = (b0.0, b0.1 + CTRL_H + 8);
    let rl = right - xl;
    if let Some(c) = &p.ident.copia {
        cv.text_bold(&fit(&en_grupos(c), rl), xl, yl, ink().warn);
    } else if let Some(t) = &p.ident.tecleo {
        let w = cv.text(&fit(&en_grupos(t), rl - GLYPH_W), xl, yl, ink().text);
        cv.fill_rect_a(xl + w + 2, yl, 2, GLYPH_H, ink().gold, 1.0);
    } else if il.ayudas {
        cv.text(&fit(lang.s(Key::panel_id_keys_help), rl), xl, yl, ink().dim);
    }
    match p.ident.foco {
        0 => foco(cv, il.interruptor),
        k @ 1..=3 => foco(cv, il.botones[k - 1]),
        _ => {}
    }

    // The machines the beacon proved, when a row of them fits.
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
    let mini = identidad::BARRAS as i32 * MINI_PASO;
    let c_nombre = rx + mini + PAD;
    let c_huella = up4(c_nombre + 16 * GLYPH_W);
    let c_ip = up4(c_huella + 12 * GLYPH_W);
    let c_estado = up4(c_ip + 16 * GLYPH_W);
    for (k, f) in il.filas.iter().enumerate() {
        let i = p.ident.top + k;
        let v = &p.ident.cerca[i];
        let y = f.1 + (CERCA_ROW_H - GLYPH_H) / 2;
        barras(cv, &v.huella.0, rx, f.1 + 4, (MINI_PASO, MINI_HUECO), 2, ORO_MINI, 0.85);
        cv.text(&fit(&v.nombre, c_huella - c_nombre - PAD), c_nombre, y, ink().text);
        cv.text(&v.huella.corta(), c_huella, y, ink().gold);
        cv.text(&v.ip.to_string(), c_ip, y, ink().dim);
        let (w, c) = if p.ident.conocida(v) {
            (Key::panel_id_known, ink().cyan)
        } else if faro::suplanta(v, &p.ident.conocidas) {
            (Key::panel_id_impostor, ink().warn)
        } else {
            (Key::panel_id_new, ink().gold)
        };
        if c_estado < right {
            cv.text(&fit(lang.s(w), right - c_estado), c_estado, y, c);
        }
        if p.ident.foco == i + PRIMERA {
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
    } else if p.ident.foco >= PRIMERA {
        let y = il.filas.last().map_or(0, |f| f.1 + CERCA_ROW_H + 4);
        cv.text(lang.s(Key::panel_id_near_help), rx, y, ink().dim);
    }
}

impl State {
    /// The page's own keys: ↑↓ move between the switch, the buttons and
    /// the nearby machines, ←→ flip the switch or move along the buttons,
    /// Enter or Space acts on the one in focus, Esc takes back a first
    /// press or hides a copy shown. While a copy is typed every key is the
    /// page's. Everything else is the panel's. Any key reads the beacon's
    /// list again.
    pub(super) fn ident_key(&mut self, key: u32) -> bool {
        self.panel.ident.refresca();
        if self.panel.ident.tecleo.is_some() {
            return self.ident_tecleo(key);
        }
        let n = self.panel.ident.cerca.len() + PRIMERA;
        let caben = match &self.panel.ident.id {
            Some(Ok(id)) => {
                let q = id.huella().qr().len() as i32;
                layout_ident(&self.layout(), &self.panel, q).caben.max(1)
            }
            _ => 1,
        };
        let foco = self.panel.ident.foco;
        match key {
            KEY_UP_WL => {
                self.panel.ident.foco = match foco {
                    1..=3 => 0,
                    PRIMERA => 1,
                    f => f.saturating_sub(1),
                }
            }
            KEY_DOWN_WL => {
                self.panel.ident.foco = match foco {
                    0 => 1,
                    1..=3 if n > PRIMERA => PRIMERA,
                    1..=3 => foco,
                    f => (f + 1).min(n - 1),
                }
            }
            KEY_LEFT_WL | KEY_RIGHT_WL if foco == 0 => self.panel.alterna_visible(),
            KEY_LEFT_WL if (2..=3).contains(&foco) => self.panel.ident.foco -= 1,
            KEY_RIGHT_WL if (1..=2).contains(&foco) => self.panel.ident.foco += 1,
            KEY_ENTER_WL | KEY_KPENTER_WL => self.panel.ident_accion(),
            KEY_SPACE if self.panel.busca.is_empty() => self.panel.ident_accion(),
            KEY_ESC_WL if self.panel.ident.confirma.is_some() || self.panel.ident.copia.is_some() => {
                self.panel.ident.suelta();
                self.panel.status.clear();
                self.panel.tono = Tono::Plano;
            }
            _ => return false,
        }
        if self.panel.ident.foco != foco {
            // A first press, or a copy shown, does not outlive the focus.
            if self.panel.ident.confirma.is_some() || self.panel.ident.copia.is_some() {
                self.panel.status.clear();
                self.panel.tono = Tono::Plano;
            }
            self.panel.ident.suelta();
        }
        // Keep the focused machine in view.
        if let Some(k) = self.panel.ident.foco.checked_sub(PRIMERA) {
            let id = &mut self.panel.ident;
            if k < id.top {
                id.top = k;
            } else if k >= id.top + caben {
                id.top = k + 1 - caben;
            }
        }
        true
    }

    /// A key while a copy is typed in.
    fn ident_tecleo(&mut self, key: u32) -> bool {
        match key {
            KEY_ESC_WL => {
                self.panel.ident.suelta();
                self.panel.status.clear();
                self.panel.tono = Tono::Plano;
            }
            KEY_ENTER_WL | KEY_KPENTER_WL => self.panel.importa(),
            KEY_BACKSPACE_WL => {
                if let Some(t) = self.panel.ident.tecleo.as_mut() {
                    t.pop();
                }
                self.panel.ident.confirma = None;
            }
            _ => {
                let c = key_char(key).filter(|c| c.is_ascii_alphanumeric());
                if let (Some(c), Some(t)) = (c, self.panel.ident.tecleo.as_mut()) {
                    if t.len() < MAX_TECLEO {
                        t.push(c);
                        self.panel.ident.confirma = None;
                    }
                }
            }
        }
        true
    }

    pub(super) fn ident_click(&mut self, x: i32, y: i32) -> bool {
        self.panel.ident.refresca();
        let Some(Ok(id)) = &self.panel.ident.id else {
            return false;
        };
        let n = id.huella().qr().len() as i32;
        let il = layout_ident(&self.layout(), &self.panel, n);
        let antes = self.panel.ident.foco;
        if hit(il.interruptor, x, y) {
            self.panel.ident.foco = 0;
            self.panel.ident.suelta();
            self.panel.alterna_visible();
        } else if let Some(b) = il.botones.iter().position(|r| hit(*r, x, y)) {
            if antes != b + 1 {
                self.panel.ident.suelta();
            }
            self.panel.ident.foco = b + 1;
            self.panel.ident_accion();
        } else if let Some(k) = il.filas.iter().position(|r| hit(*r, x, y)) {
            let i = self.panel.ident.top + k;
            self.panel.ident.suelta();
            if antes == i + PRIMERA {
                self.panel.alterna_conocida(i);
            }
            self.panel.ident.foco = i + PRIMERA;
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
    let h = |s: u8| Identidad::de_semilla(&[s; 32]).huella();
    p.ident.cerca = [
        ("taller-rtx", 0x31, [192, 168, 1, 23]),
        ("portatil-lab", 0x42, [192, 168, 1, 41]),
        ("eclipse-qemu", 0x53, [10, 0, 2, 15]),
    ]
    .iter()
    .map(|&(n, s, ip)| Visto {
        huella: h(s),
        nombre: n.into(),
        ip: ip.into(),
        visto: ahora,
    })
    .collect();
    p.ident.red = faro::Red::de_texto("192.168.1.0/24");
    // A known machine, a new one, and a new key under a known name.
    p.ident.conocidas = vec![
        (p.ident.cerca[0].huella, "taller-rtx".into()),
        (h(0x64), "eclipse-qemu".into()),
    ];
}
