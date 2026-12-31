//! **La fuente `identidad`**: la identidad de esta maquina como datos de
//! pagina, para `paginas/identidad.xaml`.
//!
//! La logica es la de `lunarbar::identidad`, `lunarbar::llaves`,
//! `lunarbar::faro` y `lunarbar::eshell::sesion`, la misma que usa el panel
//! de control. Lo que no se puede deshacer (enseñar la copia de la raiz,
//! apartarla, importar otra, renovar una llave) pide dos pulsaciones: la
//! primera dice lo que va a pasar y la segunda lo hace.
//!
//! Campos: `Codigo` (lo que lleva el QR), `Nombre`, `SobreNombre`, `Huella`,
//! `SobreHuella`, `Bytes` (la huella en hexadecimal: la firma), `Visible`
//! (`si`/`no`, se escribe al cambiarlo), `SobreRed`, `Carpeta`, `Llaves`
//! (tres filas: `Nombre`, `Para`, `Algoritmo`, `Huella`, `Estado`, `Tono`,
//! `Vida`, `Raiz`, `Renovable`, `Renovar`), `Llave` (la elegida), `Copia`
//! (el codigo que se escribe al importar), `Importando`, `Cerca` (las
//! maquinas que el faro probo: `Nombre`, `Bytes`, `Huella`, `Direccion`,
//! `Estado`, `Tono`, `Conocer`, `Entrar`), `Maquina` (la elegida) y
//! `Cuantas`.
//!
//! Ordenes: `exportar`, `importar`, `apartar`, `renovar` (la llave elegida),
//! `conocida` y `entra` (la maquina elegida).

use crate::fuentes::Fuente;
use lunarbar::faro::{self, Visto};
use lunarbar::i18n::{Key, Lang};
use lunarbar::identidad::{self, Huella};
use lunarbar::llaves::{self, Aval, Llavero, Uso};
use lunui::pagina::{Datos, PaginaViva, Valor};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

/// Cada cuanto se mira lo que el faro ha probado: un fichero pequeño.
const CADA: Duration = Duration::from_secs(2);
/// Las barras de una maquina cercana: los primeros bytes de su huella.
const BYTES_MINI: usize = 16;

/// Donde lee y escribe: las del sistema, o las de una prueba.
pub struct Rutas {
    /// La carpeta de las llaves (`~/.e-keys`).
    pub carpeta: PathBuf,
    pub conf: PathBuf,
    pub cerca: PathBuf,
    pub conocidas: PathBuf,
    /// Las maquinas conocidas que pueden entrar por eshell.
    pub entran: PathBuf,
}

impl Default for Rutas {
    fn default() -> Self {
        Rutas {
            carpeta: identidad::carpeta(),
            conf: faro::CONF.into(),
            cerca: faro::CERCA.into(),
            conocidas: faro::CONOCIDAS.into(),
            entran: lunarbar::eshell::sesion::ENTRAN.into(),
        }
    }
}

/// Lo que comparten la fuente y los vigias.
struct Compartido {
    datos: Datos,
    viva: Weak<PaginaViva>,
    lang: Lang,
    rutas: Rutas,
    llavero: Option<Result<Llavero, String>>,
    otra: bool,
    visible: bool,
    red: Option<faro::Red>,
    cerca: Vec<Visto>,
    conocidas: Vec<(Huella, String)>,
    entran: Vec<Huella>,
    /// La orden pulsada una vez: la siguiente igual la hace.
    confirma: Option<String>,
    /// La copia de la raiz, mientras se enseña; y si se enseño en esta
    /// visita (antes no se deja apartar).
    copia: Option<String>,
    exportada: bool,
    /// Las tres filas de llaves, y una por maquina cercana (por huella).
    llaves: [Datos; 3],
    maquinas: HashMap<Huella, Datos>,
    /// Con que se miden las fechas: el reloj, o el de una prueba.
    hoy: Option<u64>,
}

pub struct Identidad {
    c: Rc<RefCell<Compartido>>,
    _vigias: Vec<Rc<dyn Fn()>>,
    leido: Instant,
}

impl Identidad {
    pub fn nueva(datos: Datos, viva: Weak<PaginaViva>) -> Self {
        // La carpeta del bloque (la de una prueba) si la dice, la de casa si
        // no.
        let dirs: Vec<&std::path::Path> = lunarbar::claves::DIRS
            .iter()
            .map(std::path::Path::new)
            .collect();
        let cat = lunarbar::claves::Catalogo::carga(&dirs);
        let mut rutas = Rutas::default();
        if let Some(f) = cat
            .claves
            .iter()
            .find(|c| c.tipo == lunarbar::claves::Tipo::Identidad)
            .and_then(|c| c.fichero.clone())
        {
            rutas.carpeta = f;
        }
        Self::con_rutas(datos, viva, rutas, Lang::current(), None)
    }

    pub fn con_rutas(
        datos: Datos,
        viva: Weak<PaginaViva>,
        rutas: Rutas,
        lang: Lang,
        hoy: Option<u64>,
    ) -> Self {
        datos.poner("Si", "Sí");
        datos.poner("No", "No");
        datos.poner("Importando", "no");
        datos.poner("Copia", "");
        datos.poner("SobreHuella", lang.s(Key::panel_id_identity_help));
        datos.poner("Carpeta", format!("~/{}/", identidad::CARPETA));
        let llaves = [Datos::nuevo(), Datos::nuevo(), Datos::nuevo()];
        datos.poner("Llaves", llaves.to_vec());
        datos.poner("Llave", llaves[0].clone());
        let c = Rc::new(RefCell::new(Compartido {
            datos: datos.clone(),
            viva,
            lang,
            rutas,
            llavero: None,
            otra: false,
            visible: false,
            red: None,
            cerca: Vec::new(),
            conocidas: Vec::new(),
            entran: Vec::new(),
            confirma: None,
            copia: None,
            exportada: false,
            llaves,
            maquinas: HashMap::new(),
            hoy,
        }));
        {
            let mut c = c.borrow_mut();
            c.relee_llaves();
            c.refresca();
            let nombre = identidad::nombre();
            c.datos.poner("Nombre", nombre);
        }
        // La llave de «Visible en la red» se escribe en cuanto se cambia,
        // como en el panel: el faro la lee en un segundo.
        let vigia_visible = {
            let c = Rc::downgrade(&c);
            datos.vigilar("Visible", move || {
                let Some(c) = c.upgrade() else { return };
                if let Ok(mut c) = c.try_borrow_mut() {
                    let quiere = c.datos.texto("Visible").as_deref() == Some("si");
                    if quiere != c.visible {
                        c.alterna_visible();
                    }
                };
            })
        };
        // Elegir otra llave olvida una primera pulsacion y la copia
        // enseñada.
        let vigia_llave = {
            let c = Rc::downgrade(&c);
            datos.vigilar("Llave", move || {
                let Some(c) = c.upgrade() else { return };
                if let Ok(mut c) = c.try_borrow_mut() {
                    c.suelta();
                    c.pintar_llaves();
                };
            })
        };
        let vigia_maquina = {
            let c = Rc::downgrade(&c);
            datos.vigilar("Maquina", move || {
                let Some(c) = c.upgrade() else { return };
                if let Ok(mut c) = c.try_borrow_mut() {
                    c.confirma = None;
                };
            })
        };
        Identidad {
            c,
            _vigias: vec![vigia_visible, vigia_llave, vigia_maquina],
            leido: Instant::now(),
        }
    }
}

impl Compartido {
    fn ahora(&self) -> u64 {
        self.hoy.unwrap_or_else(faro::ahora)
    }

    fn avisar(&self, texto: &str, tono: &str) {
        if let Some(viva) = self.viva.upgrade() {
            viva.avisar(texto, tono);
        }
    }

    fn falla(&self, f: &std::path::Path, e: std::io::Error) {
        self.avisar(&format!("{}: {e}", f.display()), "peligro");
    }

    fn llaves_ok(&self) -> Option<&Llavero> {
        self.llavero.as_ref().and_then(|l| l.as_ref().ok())
    }

    /// Prepara y lee las llaves (las crea la primera vez y renueva las que
    /// caducan pronto, como el panel).
    fn relee_llaves(&mut self) {
        let dir = self.rutas.carpeta.clone();
        let ll = llaves::prepara(&dir, self.ahora()).map_err(|e| format!("{}: {e}", dir.display()));
        if let Err(e) = &ll {
            self.avisar(e, "peligro");
        }
        self.llavero = Some(ll);
        self.otra = identidad::de_otra_maquina(&dir.join(identidad::RAIZ));
        self.pintar_raiz();
        self.pintar_llaves();
    }

    /// Lo que dicen el faro y sus ficheros ahora.
    fn refresca(&mut self) {
        let conf = faro::conf(&self.rutas.conf);
        self.visible = conf.visible;
        self.red = conf.red;
        self.cerca = faro::cerca(&self.rutas.cerca, faro::ahora());
        self.conocidas = faro::conocidas(&self.rutas.conocidas);
        self.entran = lunarbar::eshell::sesion::entran(&self.rutas.entran);
        self.pintar_red();
        self.pintar_cerca();
    }

    fn pintar_raiz(&self) {
        let d = &self.datos;
        let Some(ll) = self.llaves_ok() else {
            return;
        };
        let h = ll.raiz.huella();
        d.poner("Codigo", h.codigo());
        d.poner("Huella", h.larga());
        d.poner("Bytes", hex(&h.0));
        d.poner(
            "SobreNombre",
            if self.otra {
                self.lang.s(Key::panel_id_cloned)
            } else {
                ""
            },
        );
    }

    fn pintar_red(&self) {
        let d = &self.datos;
        d.poner("Visible", if self.visible { "si" } else { "no" });
        let t = match (self.visible, self.red) {
            (true, Some(red)) => self
                .lang
                .s(Key::panel_id_visible_in)
                .replace("{}", &red.texto()),
            _ => self.lang.s(Key::panel_id_visible_help).to_string(),
        };
        d.poner("SobreRed", t);
    }

    /// Las tres filas de llaves, y lo que la elegida deja hacer.
    fn pintar_llaves(&self) {
        let lang = self.lang;
        let ahora = self.ahora();
        let Some(ll) = self.llaves_ok() else {
            return;
        };
        let nombres = [Key::panel_id_root, Key::panel_id_sign, Key::panel_id_enc];
        let ayudas = [
            Key::panel_id_root_help,
            Key::panel_id_sign_help,
            Key::panel_id_enc_help,
        ];
        for (k, nodo) in self.llaves.iter().enumerate() {
            let aval = match k {
                0 => None,
                1 => ll.firma.as_ref(),
                _ => ll.cifrado.as_ref(),
            };
            nodo.poner("Nombre", lang.s(nombres[k]));
            let algoritmo = match k {
                0 => "ML-DSA-87",
                1 => Uso::Firma.algoritmo(),
                _ => Uso::Cifrado.algoritmo(),
            };
            nodo.poner("Algoritmo", algoritmo);
            let huella = match k {
                0 => Some(ll.raiz.huella()),
                _ => aval.map(|a| a.huella()),
            };
            nodo.poner("Huella", huella.map(|h| h.corta()).unwrap_or_default());
            let (estado, tono, vida) = if k == 0 {
                let (key, tono) = if ll.raiz_aqui {
                    (Key::panel_id_here, "bien")
                } else {
                    (Key::panel_id_away, "tenue")
                };
                (lang.s(key).to_string(), tono, None)
            } else {
                estado(lang, aval, ahora)
            };
            nodo.poner("Estado", estado);
            nodo.poner("Tono", tono);
            nodo.poner("Vida", vida.map(|v| format!("{v:.3}")).unwrap_or_default());
            let poco = aval
                .and_then(|a| a.queda(ahora))
                .is_some_and(|q| q < llaves::AVISO);
            let para = match (&self.copia, k) {
                (Some(c), 0) => en_grupos(c),
                _ if k > 0 && poco && !ll.raiz_aqui => lang.s(Key::panel_id_renew_soon).to_string(),
                _ => lang.s(ayudas[k]).to_string(),
            };
            nodo.poner("Para", para);
            nodo.poner("Raiz", if k == 0 { "si" } else { "no" });
            nodo.poner("Renovable", if k == 0 { "no" } else { "si" });
            let renovar = if k == 2 {
                Key::panel_id_rotate_caps
            } else {
                Key::panel_id_renew_caps
            };
            nodo.poner("Renovar", capitalizar(lang.s(renovar)));
        }
    }

    fn conocida(&self, v: &Visto) -> bool {
        self.conocidas.iter().any(|(h, _)| *h == v.huella)
    }

    fn entra(&self, v: &Visto) -> bool {
        self.conocida(v) && self.entran.contains(&v.huella)
    }

    /// Una fila por maquina que el faro probo; la elegida sigue siendo la
    /// misma maquina aunque cambie de sitio en la lista.
    fn pintar_cerca(&mut self) {
        let lang = self.lang;
        let vistas: Vec<Huella> = self.cerca.iter().map(|v| v.huella).collect();
        self.maquinas.retain(|h, _| vistas.contains(h));
        let mut lista = Vec::new();
        for v in self.cerca.clone() {
            let nodo = self.maquinas.entry(v.huella).or_default().clone();
            let serie = lang
                .s(Key::panel_id_serial)
                .replace("{}", &v.serie.to_string());
            let (estado, tono) = if v.revocada {
                (
                    lang.s(Key::panel_id_revoked).replace("{}", &serie),
                    "peligro",
                )
            } else if self.conocida(&v) {
                (
                    format!("{} · {serie}", lang.s(Key::panel_id_known)),
                    "acento",
                )
            } else if faro::suplanta(&v, &self.conocidas) {
                (lang.s(Key::panel_id_impostor).to_string(), "peligro")
            } else {
                (format!("{} · {serie}", lang.s(Key::panel_id_new)), "")
            };
            nodo.poner("Nombre", v.nombre.clone());
            nodo.poner("Bytes", hex(&v.huella.0[..BYTES_MINI]));
            nodo.poner("Huella", v.huella.corta());
            nodo.poner("Direccion", v.ip.to_string());
            nodo.poner("Estado", estado);
            nodo.poner("Tono", tono);
            nodo.poner(
                "Conocer",
                if self.conocida(&v) {
                    "Olvidar"
                } else {
                    "Conocida"
                },
            );
            nodo.poner("Entrar", if self.entra(&v) { "No entra" } else { "Entra" });
            lista.push(nodo);
        }
        self.datos.poner("Cuantas", format!("{:02}", lista.len()));
        let elegida = match self.datos.leer("Maquina") {
            Some(Valor::Nodo(n)) if lista.contains(&n) => Some(n),
            _ => lista.first().cloned(),
        };
        self.datos.poner("Cerca", lista);
        if let Some(n) = elegida {
            self.datos.poner("Maquina", n);
        }
    }

    /// La llave elegida: 0 la raiz, 1 la de firma, 2 la de cifrado.
    fn llave_elegida(&self) -> usize {
        match self.datos.leer("Llave") {
            Some(Valor::Nodo(n)) => self.llaves.iter().position(|l| *l == n).unwrap_or(0),
            _ => 0,
        }
    }

    fn maquina_elegida(&self) -> Option<Visto> {
        let Some(Valor::Nodo(n)) = self.datos.leer("Maquina") else {
            return None;
        };
        let h = self.maquinas.iter().find(|(_, m)| **m == n)?.0;
        self.cerca.iter().find(|v| v.huella == *h).cloned()
    }

    /// Olvida una primera pulsacion, una copia enseñada y un codigo a medio
    /// escribir.
    fn suelta(&mut self) {
        self.confirma = None;
        self.copia = None;
        self.datos.poner("Importando", "no");
    }

    /// Si es la segunda pulsacion de `orden`; la primera pregunta.
    fn segunda(&mut self, orden: &str, pregunta: &str) -> bool {
        if self.confirma.as_deref() == Some(orden) {
            self.confirma = None;
            return true;
        }
        self.suelta();
        self.pintar_llaves();
        self.confirma = Some(orden.to_string());
        self.avisar(pregunta, "aviso");
        false
    }

    /// Si la raiz esta aqui; si no, lo dice.
    fn con_raiz(&mut self) -> bool {
        let aqui = self.llaves_ok().is_some_and(|l| l.raiz_aqui);
        if !aqui {
            self.suelta();
            self.avisar(self.lang.s(Key::panel_id_away_needs), "aviso");
        }
        aqui
    }

    fn exporta(&mut self) {
        if !self.con_raiz() {
            return;
        }
        let pregunta = sin_teclas(self.lang.s(Key::panel_id_export_confirm));
        if !self.segunda("exportar", &pregunta) {
            return;
        }
        let f = self.rutas.carpeta.join(identidad::RAIZ);
        match identidad::semilla(&f) {
            Ok(Some(s)) => {
                self.copia = Some(identidad::copia(&s));
                self.exportada = true;
                self.pintar_llaves();
                self.avisar("Apúntalo y guárdalo; elegir otra llave lo oculta.", "aviso");
            }
            Ok(None) => self.falla(&f, std::io::ErrorKind::NotFound.into()),
            Err(e) => self.falla(&f, e),
        }
    }

    fn importa(&mut self) {
        if self.datos.texto("Importando").as_deref() != Some("si") {
            self.suelta();
            self.pintar_llaves();
            self.datos.poner("Copia", "");
            self.datos.poner("Importando", "si");
            self.avisar(
                "Escribe el código de 55 letras y pulsa IMPORTAR otra vez.",
                "tenue",
            );
            return;
        }
        let t = self.datos.texto("Copia").unwrap_or_default();
        if identidad::de_copia(&t).is_none() {
            self.confirma = None;
            self.avisar(self.lang.s(Key::panel_id_import_bad), "aviso");
            return;
        }
        if self.confirma.as_deref() != Some("importar") {
            self.confirma = Some("importar".into());
            self.avisar(
                "Pulsa IMPORTAR otra vez: tu raíz actual se sustituye.",
                "aviso",
            );
            return;
        }
        self.suelta();
        self.datos.poner("Copia", "");
        let f = self.rutas.carpeta.join(identidad::RAIZ);
        match identidad::importa(&f, &t) {
            Ok(id) => {
                self.relee_llaves();
                let t = self
                    .lang
                    .s(Key::panel_id_imported)
                    .replace("{}", &id.huella().larga());
                self.avisar(&t, "bien");
            }
            Err(e) => self.falla(&f, e),
        }
    }

    fn aparta(&mut self) {
        if !self.con_raiz() {
            return;
        }
        if !self.exportada {
            self.suelta();
            self.avisar(self.lang.s(Key::panel_id_away_first), "aviso");
            return;
        }
        let pregunta = sin_teclas(self.lang.s(Key::panel_id_away_confirm));
        if !self.segunda("apartar", &pregunta) {
            return;
        }
        let dir = self.rutas.carpeta.clone();
        match llaves::aparta(&dir) {
            Ok(()) => {
                self.relee_llaves();
                self.avisar(self.lang.s(Key::panel_id_away_done), "bien");
            }
            Err(e) => self.falla(&dir, e),
        }
    }

    fn renueva(&mut self) {
        let k = self.llave_elegida();
        let (uso, boton) = match k {
            1 => (Uso::Firma, Key::panel_id_renew_caps),
            2 => (Uso::Cifrado, Key::panel_id_rotate_caps),
            _ => {
                self.avisar("Elige la llave de firma o la de cifrado.", "aviso");
                return;
            }
        };
        if !self.con_raiz() {
            return;
        }
        let pregunta = sin_teclas(
            &self
                .lang
                .s(Key::panel_id_renew_confirm)
                .replace("{}", self.lang.s(boton)),
        );
        if !self.segunda("renovar", &pregunta) {
            return;
        }
        let dir = self.rutas.carpeta.clone();
        match llaves::renueva(&dir, uso, self.ahora()) {
            Ok(a) => {
                self.relee_llaves();
                let nombre = self.lang.s([Key::panel_id_sign, Key::panel_id_enc][k - 1]);
                let t = self
                    .lang
                    .s(Key::panel_id_renewed)
                    .replacen("{}", nombre, 1)
                    .replacen("{}", &a.serie.to_string(), 1);
                self.avisar(&t, "bien");
            }
            Err(e) => self.falla(&dir, e),
        }
    }

    fn alterna_visible(&mut self) {
        let si = !self.visible;
        // Visible en la red en la que se enciende, y en ninguna otra.
        let red = faro::redes().first().copied();
        if si && red.is_none() {
            self.avisar(self.lang.s(Key::panel_id_no_network), "aviso");
            self.pintar_red();
            return;
        }
        match faro::pon_visible(&self.rutas.conf, si, red) {
            Ok(()) => {
                self.visible = si;
                self.red = red.filter(|_| si);
                let k = if si {
                    Key::panel_id_now_visible
                } else {
                    Key::panel_id_now_hidden
                };
                self.avisar(self.lang.s(k), "bien");
            }
            Err(e) => {
                let t = format!("{}: {e}", self.rutas.conf.display());
                self.avisar(&t, "peligro");
            }
        }
        self.pintar_red();
    }

    fn alterna_conocida(&mut self) {
        let Some(v) = self.maquina_elegida() else {
            self.avisar(self.lang.s(Key::panel_id_none), "tenue");
            return;
        };
        match faro::alterna_conocida(&self.rutas.conocidas, &v) {
            Ok(es) => {
                let key = if es {
                    Key::panel_id_marked
                } else {
                    Key::panel_id_unmarked
                };
                self.avisar(&self.lang.s(key).replace("{}", &v.nombre), "bien");
                self.conocidas = faro::conocidas(&self.rutas.conocidas);
                // Olvidada como conocida, tampoco entra: una marca que se
                // quedara la dejaria entrar el dia que se conozca otra vez.
                if !es && self.entran.contains(&v.huella) {
                    let r = lunarbar::eshell::sesion::alterna_entra(
                        &self.rutas.entran,
                        &v.huella,
                        &v.nombre,
                    );
                    if let Err(e) = r {
                        let t = format!("{}: {e}", self.rutas.entran.display());
                        self.avisar(&t, "peligro");
                    }
                    self.entran = lunarbar::eshell::sesion::entran(&self.rutas.entran);
                }
            }
            Err(e) => {
                let t = format!("{}: {e}", self.rutas.conocidas.display());
                self.avisar(&t, "peligro");
            }
        }
        self.pintar_cerca();
    }

    fn alterna_entra(&mut self) {
        let Some(v) = self.maquina_elegida() else {
            self.avisar(self.lang.s(Key::panel_id_none), "tenue");
            return;
        };
        // Quitar la marca se puede siempre; ponerla, solo a una conocida
        // cuya llave vale.
        if !self.entran.contains(&v.huella) {
            if !self.conocida(&v) {
                let t = self
                    .lang
                    .s(Key::panel_id_enter_known_first)
                    .replace("{}", &v.nombre);
                self.avisar(&t, "aviso");
                return;
            }
            if v.revocada {
                let t = self
                    .lang
                    .s(Key::panel_id_enter_revoked)
                    .replace("{}", &v.nombre);
                self.avisar(&t, "aviso");
                return;
            }
        }
        match lunarbar::eshell::sesion::alterna_entra(&self.rutas.entran, &v.huella, &v.nombre) {
            Ok(es) => {
                let key = if es {
                    Key::panel_id_enter_on
                } else {
                    Key::panel_id_enter_off
                };
                self.avisar(&self.lang.s(key).replace("{}", &v.nombre), "bien");
                self.entran = lunarbar::eshell::sesion::entran(&self.rutas.entran);
            }
            Err(e) => {
                let t = format!("{}: {e}", self.rutas.entran.display());
                self.avisar(&t, "peligro");
            }
        }
        self.pintar_cerca();
    }
}

impl Fuente for Identidad {
    fn refrescar(&mut self) {
        if self.leido.elapsed() >= CADA {
            self.leido = Instant::now();
            self.c.borrow_mut().refresca();
        }
    }

    fn ordenar(&mut self, orden: &str) {
        let mut c = self.c.borrow_mut();
        // Otra orden olvida la primera pulsacion de la anterior.
        if c.confirma.as_deref().is_some_and(|o| o != orden) {
            c.confirma = None;
        }
        match orden {
            "exportar" => c.exporta(),
            "importar" => c.importa(),
            "apartar" => c.aparta(),
            "renovar" => c.renueva(),
            "conocida" => c.alterna_conocida(),
            "entra" => c.alterna_entra(),
            otra => c.avisar(
                &format!("La orden «{otra}» no la conoce esta página."),
                "aviso",
            ),
        }
    }
}

/// El estado de una llave: su serie y los dias que le quedan, su tono, y lo
/// llena que va su barra (nada si el reloj no es de fiar).
fn estado(lang: Lang, a: Option<&Aval>, ahora: u64) -> (String, &'static str, Option<f64>) {
    let Some(a) = a else {
        return (lang.s(Key::panel_id_no_key).into(), "peligro", None);
    };
    let serie = lang
        .s(Key::panel_id_serial)
        .replace("{}", &a.serie.to_string());
    match a.queda(ahora) {
        None => (serie, "", None),
        Some(0) => (
            format!("{serie} · {}", lang.s(Key::panel_id_expired)),
            "peligro",
            Some(0.0),
        ),
        Some(q) => {
            let dias = q.div_ceil(86_400);
            let t = format!(
                "{serie} · {}",
                lang.s(Key::panel_id_days).replace("{}", &dias.to_string())
            );
            let tono = if q < llaves::AVISO { "aviso" } else { "" };
            (t, tono, Some(q as f64 / llaves::VIDA as f64))
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `texto` sin espacios, en mayusculas y en grupos de cinco: como se
/// enseña y se escribe una copia.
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

/// Los avisos del panel nombran sus teclas (`· Esc cancela`); en una
/// pagina se cancela eligiendo otra cosa.
fn sin_teclas(t: &str) -> String {
    t.split(" · Esc").next().unwrap_or(t).to_string()
}

/// `RENOVAR` como lo escribe un boton de pagina: `Renovar`.
fn capitalizar(t: &str) -> String {
    let minus = t.to_lowercase();
    let mut c = minus.chars();
    match c.next() {
        Some(p) => p.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn carpeta(nombre: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("lunarpagina-id-{nombre}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn fuente(d: &std::path::Path) -> (Datos, Identidad) {
        let rutas = Rutas {
            carpeta: d.join("llaves"),
            conf: d.join("faro"),
            cerca: d.join("cerca"),
            conocidas: d.join("conocidas"),
            entran: d.join("entran"),
        };
        let datos = Datos::nuevo();
        let hoy = llaves::FIABLE + 86_400;
        let f = Identidad::con_rutas(datos.clone(), Weak::new(), rutas, Lang::Es, Some(hoy));
        (datos, f)
    }

    fn llaves_de(datos: &Datos) -> Vec<Datos> {
        match datos.leer("Llaves") {
            Some(Valor::Lista(l)) => l.0.as_ref().clone(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn la_primera_vez_hace_las_llaves_y_las_enseña() {
        let d = carpeta("primera");
        let (datos, _f) = fuente(&d);
        assert!(datos.texto("Codigo").unwrap().starts_with("ECLIPSE2:"));
        assert_eq!(datos.texto("Bytes").unwrap().len(), 96);
        let ll = llaves_de(&datos);
        assert_eq!(ll.len(), 3);
        assert_eq!(ll[0].texto("Raiz").as_deref(), Some("si"));
        assert_eq!(ll[0].texto("Estado").as_deref(), Some("en este equipo"));
        assert_eq!(ll[1].texto("Renovar").as_deref(), Some("Renovar"));
        assert_eq!(ll[2].texto("Renovar").as_deref(), Some("Rotar"));
        let e = ll[1].texto("Estado").unwrap();
        assert!(e.starts_with("serie ") && e.ends_with("90 días"), "{e}");
        let vida: f64 = ll[1].texto("Vida").unwrap().parse().unwrap();
        assert!(vida > 0.9 && vida <= 1.0, "{vida}");
        assert_eq!(datos.texto("Cuantas").as_deref(), Some("00"));
    }

    #[test]
    fn exportar_pide_dos_pulsaciones_y_otra_llave_lo_oculta() {
        let d = carpeta("exportar");
        let (datos, mut f) = fuente(&d);
        let ll = llaves_de(&datos);
        let ayuda = ll[0].texto("Para").unwrap();
        f.ordenar("exportar");
        assert_eq!(
            ll[0].texto("Para").unwrap(),
            ayuda,
            "la primera solo pregunta"
        );
        f.ordenar("exportar");
        let copia = ll[0].texto("Para").unwrap();
        assert_ne!(copia, ayuda);
        assert!(identidad::de_copia(&copia).is_some(), "{copia}");
        datos.poner("Llave", ll[1].clone());
        assert_eq!(ll[0].texto("Para").unwrap(), ayuda);
    }

    #[test]
    fn renovar_la_de_firma_sube_su_serie() {
        let d = carpeta("renovar");
        let (datos, mut f) = fuente(&d);
        let ll = llaves_de(&datos);
        let serie = |n: &Datos| -> u32 {
            let e = n.texto("Estado").unwrap();
            e.split_whitespace().nth(1).unwrap().parse().unwrap()
        };
        datos.poner("Llave", ll[1].clone());
        let antes = serie(&ll[1]);
        f.ordenar("renovar");
        assert_eq!(serie(&ll[1]), antes, "la primera solo pregunta");
        f.ordenar("renovar");
        assert_eq!(serie(&ll[1]), antes + 1);
        // Otra orden en medio olvida la primera pulsacion.
        f.ordenar("renovar");
        f.ordenar("conocida");
        f.ordenar("renovar");
        assert_eq!(serie(&ll[1]), antes + 1);
    }

    #[test]
    fn importar_abre_el_campo_y_un_codigo_malo_no_vale() {
        let d = carpeta("importar");
        let (datos, mut f) = fuente(&d);
        f.ordenar("importar");
        assert_eq!(datos.texto("Importando").as_deref(), Some("si"));
        datos.poner("Copia", "ABCDE");
        f.ordenar("importar");
        f.ordenar("importar");
        assert_eq!(datos.texto("Importando").as_deref(), Some("si"));
        let antes = datos.texto("Huella");
        // Una copia buena, dos veces, cambia la raiz.
        let otra = identidad::copia(&[7u8; 32]);
        datos.poner("Copia", otra);
        f.ordenar("importar");
        assert_eq!(datos.texto("Huella"), antes);
        f.ordenar("importar");
        assert_ne!(datos.texto("Huella"), antes);
        assert_eq!(datos.texto("Importando").as_deref(), Some("no"));
    }

    #[test]
    fn los_avisos_del_panel_pierden_sus_teclas() {
        assert_eq!(
            sin_teclas("pulsa X otra vez · Esc cancela"),
            "pulsa X otra vez"
        );
        assert_eq!(capitalizar("ROTAR"), "Rotar");
        assert_eq!(en_grupos("abcdefg"), "ABCDE FG");
    }
}
