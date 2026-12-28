//! The "Identidad" page: a group whose block is of type `identidad` draws
//! this machine's QR, fingerprint and signature bars, whether it announces
//! itself on the network, its three keys with the buttons that copy,
//! bring back and put away the root and renew the other two, and the
//! Eclipse machines the beacon has proven there, instead of rows of
//! settings. What is drawn comes from `lunarbar::identidad`,
//! `lunarbar::llaves` and `lunarbar::faro`; the sizes are computed here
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
use lunarbar::llaves::{self, Aval, Llavero, Uso};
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
/// A key's row: its line, and the line under it.
const LLAVE_H: i32 = 2 * GLYPH_H + 12;
/// How long the bar of a key's days left is, and how tall.
const VIDA_W: i32 = 88;
const VIDA_H: i32 = 4;
/// A nearby machine's row.
const CERCA_ROW_H: i32 = 24;
/// A section's title: the keys', the nearby machines'.
const TITULO_H: i32 = 24;
/// The buttons' gap.
const BOTON_HUECO: i32 = 8;
/// The longest copy code typed: 55 letters and some to spare.
const MAX_TECLEO: usize = 72;

/// Where the page reads and writes: the panel's, or a test's.
pub(super) struct Rutas {
    pub conf: PathBuf,
    pub cerca: PathBuf,
    pub conocidas: PathBuf,
    /// The known machines that may come in by eshell.
    pub entran: PathBuf,
}

impl Default for Rutas {
    fn default() -> Self {
        Rutas {
            conf: faro::CONF.into(),
            cerca: faro::CERCA.into(),
            conocidas: faro::CONOCIDAS.into(),
            entran: lunarbar::eshell::sesion::ENTRAN.into(),
        }
    }
}

/// The page's buttons, in focus order, and what a second press confirms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pide {
    Exportar,
    Importar,
    Apartar,
    Renovar,
    Rotar,
}

const PIDES: [Pide; 5] = [
    Pide::Exportar,
    Pide::Importar,
    Pide::Apartar,
    Pide::Renovar,
    Pide::Rotar,
];

impl Pide {
    fn etiqueta(self) -> Key {
        match self {
            Pide::Exportar => Key::panel_id_export_caps,
            Pide::Importar => Key::panel_id_import_caps,
            Pide::Apartar => Key::panel_id_away_caps,
            Pide::Renovar => Key::panel_id_renew_caps,
            Pide::Rotar => Key::panel_id_rotate_caps,
        }
    }

    /// The key a button renews.
    fn uso(self) -> Option<Uso> {
        match self {
            Pide::Renovar => Some(Uso::Firma),
            Pide::Rotar => Some(Uso::Cifrado),
            _ => None,
        }
    }

    /// Its key's row: 0 the root, 1 signing, 2 encryption.
    fn fila(self) -> usize {
        match self {
            Pide::Renovar => 1,
            Pide::Rotar => 2,
            _ => 0,
        }
    }
}

/// The page's state.
#[derive(Default)]
pub(super) struct Ident {
    /// The keys, or why they could not be read or made. `None` until the
    /// page is first shown.
    pub llavero: Option<Result<Llavero, String>>,
    pub nombre: String,
    /// A button pressed once: the next press does it.
    pub confirma: Option<Pide>,
    /// The copy of the root's seed, while it is shown.
    pub copia: Option<String>,
    /// The copy was shown on this visit: the root may be put away.
    pub exportada: bool,
    /// A copy being typed in, while IMPORTAR waits for it.
    pub tecleo: Option<String>,
    /// This machine announces itself, and in which network.
    pub visible: bool,
    pub red: Option<faro::Red>,
    /// The root was made on another machine (a copied disk).
    pub otra: bool,
    /// The machines the beacon proved, and which of them are known.
    pub cerca: Vec<Visto>,
    pub conocidas: Vec<(Huella, String)>,
    /// The known machines marked "puede entrar" (eshell).
    pub entran: Vec<Huella>,
    /// 0 the switch, 1..=5 the buttons ([`PIDES`]), [`PRIMERA`].. the
    /// nearby machines.
    pub foco: usize,
    /// The first nearby machine in view.
    pub top: usize,
    pub rutas: Rutas,
    /// What the dates are measured against: the clock, or a test's.
    pub hoy: Option<u64>,
}

/// The focus of the first nearby machine.
pub(super) const PRIMERA: usize = 1 + PIDES.len();

impl Ident {
    fn conocida(&self, v: &Visto) -> bool {
        self.conocidas.iter().any(|(h, _)| *h == v.huella)
    }

    fn entra(&self, v: &Visto) -> bool {
        self.conocida(v) && self.entran.contains(&v.huella)
    }

    fn ahora(&self) -> u64 {
        self.hoy.unwrap_or_else(faro::ahora)
    }

    /// Reads what the beacon and the files say now.
    pub fn refresca(&mut self) {
        let c = faro::conf(&self.rutas.conf);
        self.visible = c.visible;
        self.red = c.red;
        self.cerca = faro::cerca(&self.rutas.cerca, faro::ahora());
        self.conocidas = faro::conocidas(&self.rutas.conocidas);
        self.entran = lunarbar::eshell::sesion::entran(&self.rutas.entran);
        self.foco = self.foco.min(self.cerca.len() + PRIMERA - 1);
    }

    /// Forgets a first press, a copy shown and a copy being typed.
    pub fn suelta(&mut self) {
        self.confirma = None;
        self.copia = None;
        self.tecleo = None;
    }

    fn llaves(&self) -> Option<&Llavero> {
        self.llavero.as_ref().and_then(|l| l.as_ref().ok())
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
    pub y_huella: i32,
    pub y_firma: i32,
    /// The signature's bar pitch and gap: full or half size.
    pub barra: (i32, i32),
    pub interruptor: Rect,
    /// The keys: their title, the top of each row, and where in a row the
    /// algorithm, fingerprint and state start.
    pub y_llaves: i32,
    pub llaves: [i32; 3],
    pub c_algo: i32,
    pub c_huella: i32,
    pub c_estado: i32,
    pub con_algo: bool,
    /// The buttons, in [`PIDES`] order, each on its key's row.
    pub botones: [Rect; 5],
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

const NOMBRES: [Key; 3] = [Key::panel_id_root, Key::panel_id_sign, Key::panel_id_enc];

fn layout_con(l: &Layout, p: &Panel, n: i32, ayudas: bool) -> IL {
    let (bx, by, bw, bh) = l.body;
    let rx = bx + PAD + 4;
    let rw = bw - 2 * PAD - 8;
    let right = bx + bw - PAD;
    let top = by + PAD / 2 + NAV_ROW_H + 8;
    let lang = p.lang;
    // A row with a help line under it is taller when the help is drawn.
    let ayuda = if ayudas { GLYPH_H + 6 } else { 0 };
    let alto = identidad::alto_barra(255);
    // The column beside the QR, top to bottom: name, fingerprint, bars,
    // switch. The QR is as tall as it, within half the height under the
    // title and two fifths of the width.
    let alto_col = FILA + FILA + ayuda + alto + PAD + SWITCH_H + ayuda;
    let lado = alto_col.min((bh - (top - by)) / 2).min(rw * 2 / 5);
    let paso = (lado / (n + 2 * MARGEN_QR).max(1)).clamp(PASO_MIN, PASO_MAX);
    let w = (n + 2 * MARGEN_QR) * paso;
    let col = up4(rx + w + SEPARA);
    let lw = [
        Key::file_col_name,
        Key::panel_id_identity,
        Key::panel_id_signature,
        Key::panel_id_visible,
    ]
    .iter()
    .map(|k| Canvas::text_width(lang.s(*k)))
    .max()
    .unwrap_or(0);
    let val = up4(col + lw + PAD);
    let room = right - val;
    // The widest bars that fit: 6 px cells, 4 px ones, or half size.
    let barra = [
        (BARRA_PASO, BARRA_HUECO),
        (BARRA_PASO - 2, BARRA_HUECO),
        (MINI_PASO, MINI_HUECO),
    ]
    .into_iter()
    .find(|(paso, _)| identidad::BARRAS as i32 * paso <= room)
    .unwrap_or((MINI_PASO, MINI_HUECO));

    let y_nombre = top + 4;
    let y_huella = y_nombre + FILA;
    let y_firma = y_huella + FILA + ayuda;
    let y_interruptor = y_firma + alto + PAD;
    let interruptor = (val, y_interruptor, SWITCH_W, SWITCH_H);

    // The keys under both, across the whole width.
    let bajo_qr = top + w + 12 + GLYPH_H;
    let y_llaves = up4(bajo_qr.max(y_interruptor + SWITCH_H + ayuda) + 4);
    let y0 = y_llaves + TITULO_H;
    let llaves = [0, 1, 2].map(|k| y0 + k * LLAVE_H);
    // Name (indented under the root), algorithm, fingerprint, state.
    let nw = NOMBRES
        .iter()
        .map(|k| Canvas::text_width(lang.s(*k)))
        .max()
        .unwrap_or(0);
    let c_algo = up4(rx + 2 * GLYPH_W + nw + PAD);
    // Each row's buttons from the right edge, on its first line.
    let mut botones = [(0, 0, 0, 0); 5];
    let mut x = [right; 3];
    for (i, pide) in PIDES.iter().enumerate().rev() {
        let bw = up4(Canvas::text_width(lang.s(pide.etiqueta())) + PAD);
        let f = pide.fila();
        x[f] -= bw;
        botones[i] = (x[f], llaves[f] - (CTRL_H - GLYPH_H) / 2, bw, CTRL_H);
        x[f] -= BOTON_HUECO;
    }
    // The algorithm's column while the root's state keeps room beside its
    // buttons; without it when not.
    let estado_min = Canvas::text_width(lang.s(Key::panel_id_here));
    let con_algo = up4(c_algo + Canvas::text_width("ML-KEM-1024") + PAD)
        + up4(Canvas::text_width("AFD7-7756") + PAD)
        + estado_min
        + PAD
        <= botones[0].0;
    let c_huella = if con_algo {
        up4(c_algo + Canvas::text_width("ML-KEM-1024") + PAD)
    } else {
        c_algo
    };
    let c_estado = up4(c_huella + Canvas::text_width("AFD7-7756") + PAD);

    let y_cerca = up4(y0 + 3 * LLAVE_H);
    let y1 = y_cerca + TITULO_H;
    let caben = ((by + bh - PAD / 2 - y1) / CERCA_ROW_H).max(0) as usize;
    let y_cerca = if caben > 0 { y_cerca } else { by + bh };
    let filas = (0..caben.min(p.ident.cerca.len().saturating_sub(p.ident.top)))
        .map(|k| (rx, y1 + k as i32 * CERCA_ROW_H, right - rx, CERCA_ROW_H))
        .collect();
    IL {
        placa: (rx, top, w, w),
        paso,
        col,
        val,
        y_nombre,
        y_huella,
        y_firma,
        barra,
        interruptor,
        y_llaves,
        llaves,
        c_algo,
        c_huella,
        c_estado,
        con_algo,
        botones,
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

    /// Where the keys are: the block's `fichero` when it has one (a
    /// test's), `~/.e-keys` when not.
    fn carpeta_ident(&self) -> Option<PathBuf> {
        let i = self.pagina_ident()?;
        Some(
            self.cat.claves[i]
                .fichero
                .clone()
                .unwrap_or_else(identidad::carpeta),
        )
    }

    /// Reads the keys once the page is shown, making and renewing them as
    /// they need, and what the beacon proved every time.
    pub(super) fn carga_ident(&mut self) {
        let Some(dir) = self.carpeta_ident() else {
            return;
        };
        self.ident.refresca();
        if self.ident.llavero.is_some() {
            return;
        }
        self.relee_llaves(&dir);
        self.ident.nombre = identidad::nombre();
    }

    /// Prepares and reads the keys in `dir` again.
    fn relee_llaves(&mut self, dir: &std::path::Path) {
        let ll =
            llaves::prepara(dir, self.ident.ahora()).map_err(|e| format!("{}: {e}", dir.display()));
        self.ident.llavero = Some(ll);
        self.ident.otra = identidad::de_otra_maquina(&dir.join(identidad::RAIZ));
    }

    /// Whether this is the second press of `b`; the first one asks.
    fn segunda(&mut self, b: Pide, pregunta: &str) -> bool {
        if self.ident.confirma == Some(b) {
            self.ident.confirma = None;
            return true;
        }
        self.ident.suelta();
        self.ident.confirma = Some(b);
        self.status = pregunta.into();
        self.tono = Tono::Mal;
        false
    }

    fn di(&mut self, texto: String, tono: Tono) {
        self.status = texto;
        self.tono = tono;
    }

    fn falla(&mut self, f: &std::path::Path, e: std::io::Error) {
        self.di(format!("{}: {e}", f.display()), Tono::Mal);
    }

    /// Whether the root is here; says so when it is not.
    fn con_raiz(&mut self) -> bool {
        let aqui = self.ident.llaves().is_some_and(|l| l.raiz_aqui);
        if !aqui {
            self.ident.suelta();
            self.di(self.lang.s(Key::panel_id_away_needs).into(), Tono::Mal);
        }
        aqui
    }

    /// EXPORTAR: the first press warns, the second shows the copy of the
    /// root's seed until Esc or the focus moves.
    pub(super) fn exporta(&mut self) {
        let Some(dir) = self.carpeta_ident() else {
            return;
        };
        if !self.con_raiz()
            || !self.segunda(Pide::Exportar, self.lang.s(Key::panel_id_export_confirm))
        {
            return;
        }
        let f = dir.join(identidad::RAIZ);
        match identidad::semilla(&f) {
            Ok(Some(s)) => {
                self.ident.copia = Some(identidad::copia(&s));
                self.ident.exportada = true;
                self.di(self.lang.s(Key::panel_id_export_shown).into(), Tono::Mal);
            }
            Ok(None) => self.falla(&f, std::io::ErrorKind::NotFound.into()),
            Err(e) => self.falla(&f, e),
        }
    }

    /// IMPORTAR: opens the line to type a copy in.
    pub(super) fn abre_importa(&mut self) {
        self.ident.suelta();
        self.ident.tecleo = Some(String::new());
        self.di(self.lang.s(Key::panel_id_import_type).into(), Tono::Plano);
    }

    /// Enter on the copy typed: a bad one says so, a good one asks once,
    /// then makes it the root, with keys of its own.
    pub(super) fn importa(&mut self) {
        let Some(dir) = self.carpeta_ident() else {
            return;
        };
        let Some(t) = self.ident.tecleo.clone() else {
            return;
        };
        if identidad::de_copia(&t).is_none() {
            self.ident.confirma = None;
            self.di(self.lang.s(Key::panel_id_import_bad).into(), Tono::Mal);
            return;
        }
        if self.ident.confirma != Some(Pide::Importar) {
            self.ident.confirma = Some(Pide::Importar);
            self.di(self.lang.s(Key::panel_id_import_confirm).into(), Tono::Mal);
            return;
        }
        self.ident.suelta();
        let f = dir.join(identidad::RAIZ);
        match identidad::importa(&f, &t) {
            Ok(id) => {
                self.relee_llaves(&dir);
                let t = self
                    .lang
                    .s(Key::panel_id_imported)
                    .replace("{}", &id.huella().larga());
                self.di(t, Tono::Bien);
            }
            Err(e) => self.falla(&f, e),
        }
    }

    /// APARTAR: only once the copy was shown; the first press warns, the
    /// second takes the root's seed off this machine.
    pub(super) fn aparta(&mut self) {
        let Some(dir) = self.carpeta_ident() else {
            return;
        };
        if !self.con_raiz() {
            return;
        }
        if !self.ident.exportada {
            self.ident.suelta();
            self.di(self.lang.s(Key::panel_id_away_first).into(), Tono::Mal);
            return;
        }
        if !self.segunda(Pide::Apartar, self.lang.s(Key::panel_id_away_confirm)) {
            return;
        }
        match llaves::aparta(&dir) {
            Ok(()) => {
                self.relee_llaves(&dir);
                self.di(self.lang.s(Key::panel_id_away_done).into(), Tono::Bien);
            }
            Err(e) => self.falla(&dir, e),
        }
    }

    /// RENOVAR or ROTAR: the first press says what happens, the second
    /// makes the key's next serial.
    pub(super) fn renueva(&mut self, b: Pide) {
        let (Some(dir), Some(uso)) = (self.carpeta_ident(), b.uso()) else {
            return;
        };
        if !self.con_raiz() {
            return;
        }
        let pregunta = self
            .lang
            .s(Key::panel_id_renew_confirm)
            .replace("{}", self.lang.s(b.etiqueta()));
        if !self.segunda(b, &pregunta) {
            return;
        }
        match llaves::renueva(&dir, uso, self.ident.ahora()) {
            Ok(a) => {
                self.relee_llaves(&dir);
                let nombre = self.lang.s(NOMBRES[b.fila()]);
                let t = self
                    .lang
                    .s(Key::panel_id_renewed)
                    .replacen("{}", nombre, 1)
                    .replacen("{}", &a.serie.to_string(), 1);
                self.di(t, Tono::Bien);
            }
            Err(e) => self.falla(&dir, e),
        }
    }

    /// The switch: written at once, the beacon reads it within a second.
    pub(super) fn alterna_visible(&mut self) {
        let si = !self.ident.visible;
        // Visible in the network it is turned on in, and nowhere else.
        let red = faro::redes().first().copied();
        if si && red.is_none() {
            self.di(self.lang.s(Key::panel_id_no_network).into(), Tono::Mal);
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
                self.di(self.lang.s(k).into(), Tono::Bien);
            }
            Err(e) => {
                let t = format!("{}: {e}", self.ident.rutas.conf.display());
                self.di(t, Tono::Mal);
            }
        }
    }

    /// Marks the nearby machine `k` as known, or takes the mark off.
    pub(super) fn alterna_conocida(&mut self, k: usize) {
        let Some(v) = self.ident.cerca.get(k).cloned() else {
            return;
        };
        match faro::alterna_conocida(&self.ident.rutas.conocidas, &v) {
            Ok(es) => {
                let key = if es {
                    Key::panel_id_marked
                } else {
                    Key::panel_id_unmarked
                };
                self.di(self.lang.s(key).replace("{}", &v.nombre), Tono::Bien);
                self.ident.conocidas = faro::conocidas(&self.ident.rutas.conocidas);
                // Forgotten as known, it may not come in either: a mark left
                // behind would let it in again the day it is known again.
                if !es && self.ident.entran.contains(&v.huella) {
                    if let Err(e) = lunarbar::eshell::sesion::alterna_entra(
                        &self.ident.rutas.entran,
                        &v.huella,
                        &v.nombre,
                    ) {
                        let t = format!("{}: {e}", self.ident.rutas.entran.display());
                        self.di(t, Tono::Mal);
                    }
                    self.ident.entran = lunarbar::eshell::sesion::entran(&self.ident.rutas.entran);
                }
            }
            Err(e) => {
                let t = format!("{}: {e}", self.ident.rutas.conocidas.display());
                self.di(t, Tono::Mal);
            }
        }
    }

    /// Lets the known nearby machine `k` come in by eshell, or takes the
    /// mark off: an open session of it is cut at once (the server watches
    /// the list).
    pub(super) fn alterna_entra(&mut self, k: usize) {
        let Some(v) = self.ident.cerca.get(k).cloned() else {
            return;
        };
        // Taking the mark off is always allowed; putting it on, only on a
        // known machine whose key holds.
        if !self.ident.entran.contains(&v.huella) {
            if !self.ident.conocida(&v) {
                self.di(
                    self.lang
                        .s(Key::panel_id_enter_known_first)
                        .replace("{}", &v.nombre),
                    Tono::Mal,
                );
                return;
            }
            if v.revocada {
                self.di(
                    self.lang
                        .s(Key::panel_id_enter_revoked)
                        .replace("{}", &v.nombre),
                    Tono::Mal,
                );
                return;
            }
        }
        match lunarbar::eshell::sesion::alterna_entra(
            &self.ident.rutas.entran,
            &v.huella,
            &v.nombre,
        ) {
            Ok(es) => {
                let key = if es {
                    Key::panel_id_enter_on
                } else {
                    Key::panel_id_enter_off
                };
                self.di(self.lang.s(key).replace("{}", &v.nombre), Tono::Bien);
                self.ident.entran = lunarbar::eshell::sesion::entran(&self.ident.rutas.entran);
            }
            Err(e) => {
                let t = format!("{}: {e}", self.ident.rutas.entran.display());
                self.di(t, Tono::Mal);
            }
        }
    }

    /// Enter on what has the focus.
    fn ident_accion(&mut self) {
        match self.ident.foco {
            0 => self.alterna_visible(),
            k if k < PRIMERA => match PIDES[k - 1] {
                Pide::Exportar => self.exporta(),
                Pide::Importar if self.ident.tecleo.is_some() => self.importa(),
                Pide::Importar => self.abre_importa(),
                Pide::Apartar => self.aparta(),
                b => self.renueva(b),
            },
            k => self.alterna_conocida(k - PRIMERA),
        }
    }
}

/// The bars of `h`, `paso` apart, `escala` of the full height, the first
/// `oro` gold.
#[allow(clippy::too_many_arguments)]
fn barras(
    cv: &mut Canvas,
    h: &[u8],
    x: i32,
    y: i32,
    (paso, hueco): (i32, i32),
    escala: i32,
    oro: usize,
    alfa: f32,
) {
    let alto = identidad::alto_barra(255) / escala;
    for (k, &b) in h.iter().enumerate() {
        let bh = identidad::alto_barra(b) / escala;
        let col = if k < oro { ink().gold } else { ink().cyan };
        cv.fill_rect_a(
            x + k as i32 * paso,
            y + alto - bh,
            paso - hueco,
            bh,
            col,
            alfa,
        );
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

/// A key's state: its serial and days left, coloured by how soon it runs
/// out, and how full its bar is (`None`: no bar, the clock is not set).
fn estado(lang: Lang, a: Option<&Aval>, ahora: u64) -> (String, Rgb, Option<f32>) {
    let Some(a) = a else {
        return (lang.s(Key::panel_id_no_key).into(), ink().warn, None);
    };
    let serie = lang
        .s(Key::panel_id_serial)
        .replace("{}", &a.serie.to_string());
    match a.queda(ahora) {
        None => (serie, ink().text, None),
        Some(0) => (
            format!("{serie} · {}", lang.s(Key::panel_id_expired)),
            ink().warn,
            Some(0.0),
        ),
        Some(q) => {
            let dias = q.div_ceil(86_400);
            let t = format!(
                "{serie} · {}",
                lang.s(Key::panel_id_days).replace("{}", &dias.to_string())
            );
            let c = if q < llaves::AVISO {
                ink().gold
            } else {
                ink().text
            };
            (t, c, Some(q as f32 / llaves::VIDA as f32))
        }
    }
}

pub(super) fn draw(cv: &mut Canvas, l: &Layout, p: &Panel) {
    let lang = p.lang;
    let ll = match &p.ident.llavero {
        Some(Ok(ll)) => ll,
        Some(Err(e)) => {
            let (bx, by, bw, _) = l.body;
            let t = fit(e, bw - 2 * PAD - 8);
            cv.text(&t, bx + PAD + 4, by + PAD / 2 + NAV_ROW_H + 8, ink().warn);
            return;
        }
        None => return,
    };
    let huella = ll.raiz.huella();
    let qr = huella.qr();
    let n = qr.len() as i32;
    let il = layout_ident(l, p, n);
    let (qx, qy, qw, _) = il.placa;
    let right = l.body.0 + l.body.2 - PAD;
    let ahora = p.ident.ahora();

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
        let nw = cv.text(
            &fit(&p.ident.nombre, room - aw - PAD),
            il.val,
            il.y_nombre,
            ink().cyan,
        );
        cv.text(&fit(aviso, aw), il.val + nw + PAD, il.y_nombre, ink().warn);
    } else {
        cv.text(&fit(&p.ident.nombre, room), il.val, il.y_nombre, ink().cyan);
    }

    etiqueta(cv, Key::panel_id_identity, il.y_huella);
    cv.text_bold(&fit(&huella.larga(), room), il.val, il.y_huella, ink().gold);
    if il.ayudas {
        let t = fit(lang.s(Key::panel_id_identity_help), room);
        cv.text(&t, il.val, il.y_huella + GLYPH_H + 8, ink().dim);
    }

    let alto = identidad::alto_barra(255);
    etiqueta(
        cv,
        Key::panel_id_signature,
        il.y_firma + (alto - GLYPH_H) / 2,
    );
    barras(cv, &huella.0, il.val, il.y_firma, il.barra, 1, ORO, 1.0);

    let r = il.interruptor;
    cv.hline(il.col, r.1 - PAD / 2, right - il.col, ink().hairline, 1.0);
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

    // The keys.
    let rx = qx;
    titulo(
        cv,
        lang.s(Key::panel_id_keys),
        &format!("~/{}/", identidad::CARPETA),
        rx,
        il.y_llaves,
        right,
        ink().cyan,
    );
    for (k, &y) in il.llaves.iter().enumerate() {
        let aval = match k {
            0 => None,
            1 => ll.firma.as_ref(),
            _ => ll.cifrado.as_ref(),
        };
        let y2 = y + GLYPH_H + 6;
        // The name, the two under the root hung off it.
        let nx = if k == 0 {
            rx
        } else {
            let tx = rx + GLYPH_W / 2;
            cv.fill_rect_a(tx, y - 6, 1, GLYPH_H / 2 + 6, ink().hairline, 1.0);
            cv.hline(tx, y + GLYPH_H / 2, GLYPH_W, ink().hairline, 1.0);
            rx + 2 * GLYPH_W
        };
        let nc = if k == 0 { ink().gold } else { ink().text };
        cv.text_bold(lang.s(NOMBRES[k]), nx, y, nc);
        let algo = if k == 0 {
            "ML-DSA-87"
        } else {
            [Uso::Firma, Uso::Cifrado][k - 1].algoritmo()
        };
        if il.con_algo {
            cv.text(algo, il.c_algo, y, ink().text);
        }
        let (h, hc) = match (k, aval) {
            (0, _) => (Some(huella), ink().gold),
            (_, a) => (a.map(|a| a.huella()), ink().cyan),
        };
        if let Some(h) = h {
            cv.text(&h.corta(), il.c_huella, y, hc);
        }
        // The state, up to the row's first button.
        let hasta = il
            .botones
            .iter()
            .zip(PIDES)
            .filter(|(_, b)| b.fila() == k)
            .map(|(r, _)| r.0)
            .min()
            .unwrap_or(right)
            - PAD;
        let ew = hasta - il.c_estado;
        let (texto, color, lleno) = if k == 0 {
            let (key, c) = if ll.raiz_aqui {
                (Key::panel_id_here, ink().ok)
            } else {
                (Key::panel_id_away, ink().gold)
            };
            (lang.s(key).to_string(), c, None)
        } else {
            estado(lang, aval, ahora)
        };
        if ew > 0 {
            cv.text(&fit(&texto, ew), il.c_estado, y, color);
        }
        // The line under it: for the root a copy shown or typed, or help;
        // for the others the days left and help, or a warning.
        let sub_w = right - il.c_algo;
        let mut sx = il.c_algo;
        if k == 0 {
            if let Some(c) = &p.ident.copia {
                cv.text_bold(&fit(&en_grupos(c), sub_w), sx, y2, ink().warn);
                continue;
            }
            if let Some(t) = &p.ident.tecleo {
                let w = cv.text(&fit(&en_grupos(t), sub_w - GLYPH_W), sx, y2, ink().text);
                cv.fill_rect_a(sx + w + 2, y2, 2, GLYPH_H, ink().gold, 1.0);
                continue;
            }
        } else if let Some(f) = lleno {
            let by = y2 + (GLYPH_H - VIDA_H) / 2;
            cv.fill_rect_a(sx, by, VIDA_W, VIDA_H, ink().well, 1.0);
            let bc = if color == ink().text {
                ink().cyan
            } else {
                color
            };
            cv.fill_rect_a(
                sx,
                by,
                (VIDA_W as f32 * f.clamp(0.0, 1.0)).round() as i32,
                VIDA_H,
                bc,
                1.0,
            );
            sx += VIDA_W + PAD;
        }
        let poco = aval
            .and_then(|a| a.queda(ahora))
            .is_some_and(|q| q < llaves::AVISO);
        let (ayuda, c) = if k > 0 && poco && !ll.raiz_aqui {
            (lang.s(Key::panel_id_renew_soon).to_string(), ink().warn)
        } else {
            (
                lang.s([
                    Key::panel_id_root_help,
                    Key::panel_id_sign_help,
                    Key::panel_id_enc_help,
                ][k])
                    .to_string(),
                ink().dim,
            )
        };
        cv.text(&fit(&ayuda, right - sx), sx, y2, c);
        if k < 2 {
            cv.hline(rx, y + LLAVE_H - 5, right - rx, ink().hairline, 0.5);
        }
    }
    for (i, (r, b)) in il.botones.iter().zip(PIDES).enumerate() {
        let encendido = p.ident.confirma == Some(b)
            || (b == Pide::Exportar && p.ident.copia.is_some())
            || (b == Pide::Importar && p.ident.tecleo.is_some());
        if r.0 >= il.c_estado {
            button(cv, *r, lang.s(b.etiqueta()), encendido);
        }
        if p.ident.foco == i + 1 {
            foco(cv, *r);
        }
    }
    if p.ident.foco == 0 {
        foco(cv, il.interruptor);
    }

    // The machines the beacon proved, when a row of them fits.
    if il.caben == 0 {
        return;
    }
    let cuantas = format!("{:02}", p.ident.cerca.len());
    titulo(
        cv,
        lang.s(Key::panel_id_near),
        &cuantas,
        rx,
        il.y_cerca,
        right,
        ink().muted,
    );
    if p.ident.cerca.is_empty() {
        cv.text(
            lang.s(Key::panel_id_none),
            rx,
            il.y_cerca + TITULO_H + 4,
            ink().dim,
        );
        return;
    }
    let mini = identidad::BARRAS as i32 * MINI_PASO / 3;
    let c_nombre = rx + mini + PAD;
    let c_huella = up4(c_nombre + 16 * GLYPH_W);
    let c_ip = up4(c_huella + 12 * GLYPH_W);
    let c_estado = up4(c_ip + 16 * GLYPH_W);
    for (k, f) in il.filas.iter().enumerate() {
        let i = p.ident.top + k;
        let v = &p.ident.cerca[i];
        let y = f.1 + (CERCA_ROW_H - GLYPH_H) / 2;
        barras(
            cv,
            &v.huella.0[..16],
            rx,
            f.1 + 4,
            (MINI_PASO, MINI_HUECO),
            2,
            ORO_MINI,
            0.85,
        );
        cv.text(
            &fit(&v.nombre, c_huella - c_nombre - PAD),
            c_nombre,
            y,
            ink().text,
        );
        cv.text(&v.huella.corta(), c_huella, y, ink().gold);
        cv.text(&v.ip.to_string(), c_ip, y, ink().dim);
        let serie = lang
            .s(Key::panel_id_serial)
            .replace("{}", &v.serie.to_string());
        let (w, c) = if v.revocada {
            (
                lang.s(Key::panel_id_revoked).replace("{}", &serie),
                ink().warn,
            )
        } else if p.ident.conocida(v) {
            (
                format!("{} · {serie}", lang.s(Key::panel_id_known)),
                ink().cyan,
            )
        } else if faro::suplanta(v, &p.ident.conocidas) {
            (lang.s(Key::panel_id_impostor).to_string(), ink().warn)
        } else {
            (
                format!("{} · {serie}", lang.s(Key::panel_id_new)),
                ink().gold,
            )
        };
        // A known machine's row ends in its ENTRA cell.
        let fin = if con_celda(p, v) {
            let r = celda_entra(*f, lang);
            let on = p.ident.entra(v);
            let col = if on { ink().ok } else { ink().muted };
            glass::cell(
                cv,
                r.0,
                r.1,
                r.2,
                r.3,
                if on { col } else { ink().well },
                if on { 0.14 } else { 1.0 },
            );
            glass::outline(
                cv,
                r.0,
                r.1,
                r.2,
                r.3,
                if on { col } else { ink().hairline },
            );
            let t = lang.s(Key::panel_id_enter_caps);
            cv.text(
                t,
                r.0 + (r.2 - Canvas::text_width(t)) / 2,
                r.1 + (r.3 - GLYPH_H) / 2,
                col,
            );
            r.0 - PAD
        } else {
            right
        };
        if c_estado < fin {
            cv.text(&fit(&w, fin - c_estado), c_estado, y, c);
        }
        if p.ident.foco == i + PRIMERA {
            foco(cv, (f.0, f.1 + 2, f.2, f.3 - 4));
        }
    }
    let mas = p
        .ident
        .cerca
        .len()
        .saturating_sub(p.ident.top + il.filas.len());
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

/// Whether a nearby machine's row has the ENTRA cell: a known one whose key
/// holds, or one still marked (so the mark can be taken off).
fn con_celda(p: &Panel, v: &Visto) -> bool {
    p.ident.conocida(v) && (!v.revocada || p.ident.entran.contains(&v.huella))
}

/// The focus moved to where the machine `h` is now in the beacon's list,
/// which may have changed since it was drawn.
fn sigue(id: &mut Ident, h: Option<Huella>) {
    if let Some(i) = h.and_then(|h| id.cerca.iter().position(|v| v.huella == h)) {
        id.foco = i + PRIMERA;
    }
}

/// The ENTRA cell at the right end of a nearby machine's row `f`.
pub(super) fn celda_entra(f: Rect, lang: Lang) -> Rect {
    let w = up4(Canvas::text_width(lang.s(Key::panel_id_enter_caps)) + 2 * PAD);
    (f.0 + f.2 - w, f.1 + 2, w, f.3 - 4)
}

/// A section's title: bold on the left, a hairline, `der` on the right.
#[allow(clippy::too_many_arguments)]
fn titulo(cv: &mut Canvas, texto: &str, der: &str, x: i32, y: i32, right: i32, c: Rgb) {
    let ty = y + (TITULO_H - GLYPH_H) / 2 - 2;
    let tw = cv.text_bold(texto, x, ty, ink().text);
    let dw = Canvas::text_width(der);
    cv.hline(
        x + tw + 12,
        ty + GLYPH_H / 2,
        right - x - tw - dw - 24,
        ink().hairline,
        1.0,
    );
    cv.text(der, right - dw, ty, c);
}

impl State {
    /// The page's own keys: ↑↓ move between the switch, the rows of keys
    /// and the nearby machines, ←→ flip the switch or move along the
    /// root's buttons, Enter or Space acts on the one in focus, Esc takes
    /// back a first press or hides a copy shown. While a copy is typed
    /// every key is the page's. Everything else is the panel's. Any key
    /// reads the beacon's list again.
    pub(super) fn ident_key(&mut self, key: u32) -> bool {
        // The machine in focus, by its key: the list may change under it.
        let antes = self
            .panel
            .ident
            .foco
            .checked_sub(PRIMERA)
            .and_then(|k| self.panel.ident.cerca.get(k))
            .map(|v| v.huella);
        self.panel.ident.refresca();
        sigue(&mut self.panel.ident, antes);
        if self.panel.ident.tecleo.is_some() {
            return self.ident_tecleo(key);
        }
        let n = self.panel.ident.cerca.len() + PRIMERA;
        let caben = match self.panel.ident.llaves() {
            Some(ll) => {
                let q = ll.raiz.huella().qr().len() as i32;
                layout_ident(&self.layout(), &self.panel, q).caben.max(1)
            }
            None => 1,
        };
        // 1..=3 the root's buttons, 4 RENOVAR, 5 ROTAR.
        let foco = self.panel.ident.foco;
        match key {
            KEY_UP_WL => {
                self.panel.ident.foco = match foco {
                    1..=3 => 0,
                    4 => 1,
                    f => f.saturating_sub(1),
                }
            }
            KEY_DOWN_WL => {
                self.panel.ident.foco = match foco {
                    0 => 1,
                    1..=3 => 4,
                    f => (f + 1).min(n - 1),
                }
            }
            KEY_LEFT_WL | KEY_RIGHT_WL if foco == 0 => self.panel.alterna_visible(),
            KEY_LEFT_WL if (2..=3).contains(&foco) => self.panel.ident.foco -= 1,
            KEY_RIGHT_WL if (1..=2).contains(&foco) => self.panel.ident.foco += 1,
            KEY_ENTER_WL | KEY_KPENTER_WL => self.panel.ident_accion(),
            k if foco >= PRIMERA && key_char(k) == Some('e') && self.panel.busca.is_empty() => {
                self.panel.alterna_entra(foco - PRIMERA)
            }
            KEY_SPACE if self.panel.busca.is_empty() => self.panel.ident_accion(),
            KEY_ESC_WL
                if self.panel.ident.confirma.is_some() || self.panel.ident.copia.is_some() =>
            {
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
        // The rows as drawn, before the beacon's list is read again.
        let dibujadas: Vec<Huella> = self.panel.ident.cerca.iter().map(|v| v.huella).collect();
        let antes_top = self.panel.ident.top;
        let foco_h = self
            .panel
            .ident
            .foco
            .checked_sub(PRIMERA)
            .and_then(|k| dibujadas.get(k))
            .copied();
        self.panel.ident.refresca();
        sigue(&mut self.panel.ident, foco_h);
        let Some(ll) = self.panel.ident.llaves() else {
            return false;
        };
        let n = ll.raiz.huella().qr().len() as i32;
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
            // The machine that was drawn there, wherever it is now.
            let Some(i) = dibujadas
                .get(antes_top + k)
                .and_then(|h| self.panel.ident.cerca.iter().position(|v| v.huella == *h))
            else {
                return true;
            };
            self.panel.ident.suelta();
            let en_celda = hit(celda_entra(il.filas[k], self.panel.lang), x, y);
            if en_celda
                && self
                    .panel
                    .ident
                    .cerca
                    .get(i)
                    .is_some_and(|v| con_celda(&self.panel, v))
            {
                self.panel.alterna_entra(i);
            } else if antes == i + PRIMERA {
                self.panel.alterna_conocida(i);
            }
            self.panel.ident.foco = i + PRIMERA;
        } else {
            return false;
        }
        true
    }
}

/// What `--dump` draws: keys from fixed seeds and two made-up neighbours,
/// nothing read or written.
pub(super) fn muestra(p: &mut Panel) {
    let hoy = faro::ahora();
    let dia = 86_400;
    let raiz = [0x5e; 32];
    let firma = Aval::firmado(
        &raiz,
        Uso::Firma,
        3,
        hoy - 19 * dia,
        llaves::publica_firma(&[0x6f; 32]),
    );
    let cifrado = Aval::firmado(
        &raiz,
        Uso::Cifrado,
        1,
        hoy - 2 * dia,
        llaves::publica_cifrado(&[0x70; 64]),
    );
    p.ident.llavero = Some(Ok(Llavero {
        raiz: Identidad::de_semilla(&raiz),
        raiz_aqui: true,
        firma: Some(firma),
        cifrado: Some(cifrado),
    }));
    p.ident.hoy = Some(hoy);
    p.ident.nombre = "eclipse".into();
    p.ident.visible = true;
    let h = |s: u8| Identidad::de_semilla(&[s; 32]).huella();
    p.ident.cerca = [
        ("taller-rtx", 0x31, [192, 168, 1, 23], 2, false),
        ("portatil-lab", 0x42, [192, 168, 1, 41], 1, true),
    ]
    .iter()
    .map(|&(n, s, ip, serie, revocada)| Visto {
        huella: h(s),
        nombre: n.into(),
        ip: ip.into(),
        visto: hoy,
        serie,
        revocada,
    })
    .collect();
    p.ident.red = faro::Red::de_texto("192.168.1.0/24");
    p.ident.conocidas = vec![(p.ident.cerca[0].huella, "taller-rtx".into())];
    p.ident.entran = vec![p.ident.cerca[0].huella];
}
