//! What a scene remembers between one press and the next.
//!
//! The scene the model writes is still only data. This is the other half of
//! Moebius' «luego que el programa funcione»: the scene says what each control
//! *does*, out of the closed list in [`Accion`], and this module is the whole
//! of what doing it means. Nothing here compiles, interprets or executes
//! anything the model wrote -- pressing a key appends a character to a string,
//! and the one sum it can ever work out is worked out by `lunarbar::calc`,
//! the same evaluator lunarrun answers with while you type.
//!
//! A scene's state is a handful of named fields, each a short string with the
//! value the scene gave it as its starting point. A `texto` with a `nombre`
//! shows what its field holds; everything else in the scene is drawn exactly
//! as before.

use crate::escena::{paso_de, Accion, Elemento, Escena, Tipo, MAX_CAMPO, NO, SI};

/// One named field of a scene.
#[derive(Clone, Debug, PartialEq)]
pub struct Campo {
    pub nombre: String,
    /// What the scene gave it, which `borra` goes back to.
    pub inicio: String,
    /// What it holds now.
    pub ahora: String,
    /// Whether what it holds was put there by the scene, by `borra` or by
    /// `calcula`, rather than typed into it.
    ///
    /// This is the difference between a calculator and a text box. A display
    /// reading `0`, or reading the result of the last sum, is showing an
    /// ANSWER: the next digit replaces it. A display reading `12+` is being
    /// written: the next digit goes on the end. Without this, every
    /// calculation after the first would start with the previous result glued
    /// to the front of it.
    pub fresco: bool,
    /// Whether this field is a clock: a `reloj`, whose value is TIME and not
    /// something typed.
    pub reloj: bool,
    /// Whether that clock is running now.
    pub marcha: bool,
    /// The seconds it has counted, running time included.
    pub segundos: f64,
    /// El canal por el que este campo habla con otras ventanas, saneado, o
    /// vacio si no habla con nadie.
    pub canal: String,
    /// Si alguien lo cambio AQUI y todavia no se ha dicho por su canal.
    ///
    /// Comparar lo que guarda con lo ultimo que se vio en el canal no basta:
    /// un campo que vuelve de la memoria con su valor de ayer tambien es
    /// distinto, y publicarlo pisaria lo que otra ventana dijo hoy.
    pub por_decir: bool,
    /// El control que lo guarda, si es uno: es lo que dice que valores puede
    /// tener.
    control: Option<Elemento>,
}

impl Campo {
    /// Si este valor es uno que el control puede tener. Un campo sin control
    /// guarda lo que sea.
    fn admite(&self, v: &str) -> bool {
        let Some(el) = &self.control else {
            return true;
        };
        match el.clase() {
            Some(Tipo::Interruptor | Tipo::Casilla) => v == SI || v == NO,
            Some(Tipo::Deslizador) => {
                paso_de(v).is_some_and(|n| n >= f64::from(el.minimo) && n <= f64::from(el.maximo))
            }
            Some(Tipo::Tira) => el.titulos().any(|t| t == v),
            _ => true,
        }
    }

    fn pon(&mut self, v: String) -> bool {
        let cambio = self.ahora != v;
        self.ahora = v;
        self.fresco = false;
        cambio
    }
}

/// The seconds a clock has counted, written the way a stopwatch writes them.
///
/// Tenths, because a stopwatch with no tenths looks stopped between seconds,
/// and the hour only once there is one: `0:07.4`, `12:03.0`, `1:02:00.0`.
pub fn reloj_escrito(seg: f64) -> String {
    let seg = seg.max(0.0);
    let total = seg as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    let d = ((seg - total as f64) * 10.0) as u64;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}.{d}")
    } else {
        format!("{m}:{s:02}.{d}")
    }
}

/// One `lista` of a scene: a box that shows what is in a file or a folder.
///
/// What it shows is NOT state the way a field is: nobody types into it, it is
/// what the disk said when it was last read. So it is kept apart from the
/// fields, and `memoria` does not save it -- what a window remembers is what
/// somebody put there, and this is the file's to remember.
#[derive(Clone, Debug, PartialEq)]
pub struct Lista {
    pub nombre: String,
    /// The file or folder, as the scene wrote it.
    pub de: String,
    /// Its lines, or the names in it. Empty until it is read.
    pub lineas: Vec<String>,
    /// Why it could not be read, which the box shows in its place. **A file
    /// that is not there is not a broken window**: it is a window that says
    /// what is missing.
    pub queja: Option<String>,
    /// Whether it has been read at all. An empty file and an unread one look
    /// the same otherwise, and only one of the two is worth reading again.
    pub leida: bool,
    /// Which lines are ticked, on a list that is filled in the window (one with
    /// no «de»).
    pub hechas: Vec<bool>,
    /// The first line in view.
    pub desde: usize,
}

impl Lista {
    /// Whether it is filled in the window and not read from the disk.
    pub fn propia(&self) -> bool {
        self.de.trim().is_empty()
    }
}

/// How many lines a list filled in the window may hold.
pub const MAX_LINEAS: usize = 200;

/// Donde esta el raton y por donde van las animaciones.
///
/// Los sitios son los de la escena TAL COMO SE VE: al recolocarla cambian, y
/// quien la recoloca lo dice con [`Estado::olvida_el_raton`].
#[derive(Clone, Debug, Default, PartialEq)]
struct Vivo {
    raton: Option<(f32, f32)>,
    encima: Option<usize>,
    apretado: Option<usize>,
    /// La `entrada` en la que se escribe.
    foco: Option<String>,
    /// De 0 a 1 por elemento: raton encima, pulsado, encendido.
    tintes: Vec<[f32; 3]>,
    /// Si alguno va todavia de camino.
    en_marcha: bool,
    /// Segundos desde la ultima tecla, que es lo que hace parpadear el cursor.
    parpadeo: f32,
    /// Los controles los hace LunUI, que los pinta en una capa aparte: ver
    /// `crate::mandos`.
    de_lunui: bool,
}

/// Lo que tarda un control en encenderse: el `ControlFasterAnimationDuration`
/// de WinUI, 83 ms.
const ENCENDERSE: f32 = 0.083;
/// Lo que el cursor esta a la vista y lo que no.
const PARPADEO: f32 = 0.53;

/// Una tecla en una `entrada`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tecleo<'a> {
    Letras(&'a str),
    Atras,
    /// Pasar a la siguiente caja de escribir.
    Tabulador,
}

/// Un canal que esta escena escucha, y lo ultimo que se vio en el.
///
/// **Uno por nombre**, aunque lo usen tres elementos: lo que llega por un
/// canal es lo mismo para todos, y leer el fichero una vez por elemento seria
/// leerlo tres.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Canal {
    pub nombre: String,
    /// Lo ultimo que se vio en el canal, que es tambien lo ultimo que esta
    /// escena publico: por eso **lo que llega no se vuelve a publicar**, y dos
    /// ventanas con el mismo canal se quedan quietas en vez de rebotarse el
    /// mismo texto para siempre.
    pub texto: String,
    /// Cuando se publico lo que se leyo, para no leer el fichero en cada
    /// cuadro.
    visto: Option<std::time::SystemTime>,
}

/// The fields of one scene.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Estado {
    campos: Vec<Campo>,
    listas: Vec<Lista>,
    /// Una partida por cada `juego` de la escena. **Vive en el estado, como un
    /// campo**, asi que se guarda y vuelve con la memoria de la ventana igual
    /// que lo demas.
    partidas: Vec<crate::juego::Partida>,
    /// Los canales por los que esta escena habla con otras ventanas.
    canales: Vec<Canal>,
    /// The scene's clock as it read last time [`Estado::avanza`] was called,
    /// so that what a running `reloj` counts is the time that passed BETWEEN
    /// two frames. Taking the scene's own clock as the stopwatch's would make
    /// every clock read the same thing: how long the window has been open.
    ultimo: Option<f32>,
    vivo: Vivo,
}

impl Estado {
    /// The state a scene starts in: one field per named `texto`, holding that
    /// element's own text.
    pub fn nueva(es: &Escena) -> Estado {
        let relojes: Vec<&str> = es
            .elementos
            .iter()
            .filter(|el| el.clase() == Some(Tipo::Reloj))
            .map(|el| el.nombre.as_str())
            .collect();
        Estado {
            campos: es
                .campos()
                .into_iter()
                .map(|(nombre, inicio)| {
                    let reloj = relojes.contains(&nombre.as_str());
                    Campo {
                        // A clock shows the time it has counted, which starts
                        // at zero: its own «texto» is never what it reads.
                        ahora: if reloj {
                            reloj_escrito(0.0)
                        } else {
                            inicio.clone()
                        },
                        inicio,
                        fresco: true,
                        reloj,
                        marcha: false,
                        segundos: 0.0,
                        canal: canal_del_campo(es, &nombre),
                        por_decir: false,
                        control: es
                            .elementos
                            .iter()
                            .find(|el| el.es_control() && el.nombre == nombre)
                            .cloned(),
                        nombre,
                    }
                })
                .collect(),
            listas: es
                .elementos
                .iter()
                .filter(|el| el.clase() == Some(Tipo::Lista))
                .map(|el| Lista {
                    nombre: el.nombre.clone(),
                    de: el.de.clone(),
                    lineas: Vec::new(),
                    queja: None,
                    leida: false,
                    hechas: Vec::new(),
                    desde: 0,
                })
                .collect(),
            partidas: es
                .elementos
                .iter()
                .filter(|el| el.clase() == Some(Tipo::Juego))
                .filter_map(|el| {
                    // Un nombre de juego que este cliente no conozca no se
                    // inventa: sin partida, el tablero se pinta vacio y lo
                    // dice, como una lista que no se pudo leer. Es un
                    // `helios` viejo contra un `heliosd` nuevo.
                    Some(crate::juego::Partida::nueva(
                        &el.nombre,
                        crate::juego::Cual::de(&el.juego)?,
                    ))
                })
                .collect(),
            canales: canales_de(es),
            ultimo: None,
            vivo: Vivo {
                // Una ventana con donde escribir se abre lista para escribir.
                foco: es
                    .elementos
                    .iter()
                    .find(|el| el.clase() == Some(Tipo::Entrada))
                    .map(|el| el.nombre.clone()),
                ..Vivo::default()
            },
        }
    }

    /// Lo que se le puede hacer a un elemento con el raton, sea cual sea.
    fn responde(&self, el: &Elemento) -> bool {
        self.se_ve(el)
            && (el.accion().is_some()
                || el.clase() == Some(Tipo::Juego)
                || el.es_control()
                || (el.clase() == Some(Tipo::Lista) && el.de.trim().is_empty()))
    }

    /// Si este elemento esta a la vista: el de una pestaña cerrada no.
    pub fn se_ve(&self, el: &Elemento) -> bool {
        match el.pagina.as_slice() {
            [tira, titulo] => self.valor(tira).is_none_or(|v| v == titulo),
            _ => true,
        }
    }

    /// El raton esta en `donde`, o se ha ido. Dice si hay que repintar.
    pub fn apunta(&mut self, es: &Escena, donde: Option<(f32, f32)>) -> bool {
        self.vivo.raton = donde;
        let ahora = donde.and_then(|(x, y)| cual_se_pulsa(es, self, x, y));
        let cambio = ahora != self.vivo.encima;
        self.vivo.encima = ahora;
        self.vivo.en_marcha |= cambio;
        // Dentro de una lista o de una tira importa en que linea se esta.
        let por_partes = ahora
            .and_then(|n| es.elementos.get(n))
            .is_some_and(|el| matches!(el.clase(), Some(Tipo::Lista | Tipo::Tira)));
        cambio || por_partes
    }

    pub fn raton(&self) -> Option<(f32, f32)> {
        self.vivo.raton
    }

    /// Se acaba de pulsar, o de soltar, lo que hay bajo el raton.
    pub fn aprieta(&mut self, si: bool) {
        self.vivo.apretado = self.vivo.encima.filter(|_| si);
        self.vivo.en_marcha = true;
    }

    /// El control que se esta arrastrando.
    pub fn arrastrado(&self) -> Option<usize> {
        self.vivo.apretado
    }

    /// La escena se ha recolocado: los sitios de antes ya no son los de ahora.
    pub fn olvida_el_raton(&mut self) {
        self.vivo.encima = None;
        self.vivo.apretado = None;
        self.vivo.tintes.clear();
    }

    /// Mueve las animaciones `dt` segundos y dice si algo cambio de aspecto.
    pub fn anima(&mut self, es: &Escena, dt: f32) -> bool {
        let mut cambio = false;
        if self.vivo.foco.is_some() {
            let antes = self.cursor_a_la_vista();
            self.vivo.parpadeo = (self.vivo.parpadeo + dt) % (2.0 * PARPADEO);
            cambio |= antes != self.cursor_a_la_vista();
        }
        let encendido = |est: &Estado, el: &Elemento| -> f32 {
            let suyo = matches!(el.clase(), Some(Tipo::Interruptor | Tipo::Casilla));
            f32::from(suyo && est.valor(&el.nombre) == Some(SI))
        };
        if self.vivo.tintes.len() != es.elementos.len() {
            // La primera vez se empieza donde se acaba: abrir una ventana no
            // enciende sus interruptores uno a uno.
            self.vivo.tintes = es
                .elementos
                .iter()
                .map(|el| [0.0, 0.0, encendido(self, el)])
                .collect();
            self.vivo.en_marcha = true;
        }
        if !self.vivo.en_marcha {
            return cambio;
        }
        self.vivo.en_marcha = false;
        // Lo que se llevaba parado no es tiempo de animacion.
        let paso = (dt / ENCENDERSE).clamp(0.0, 0.5);
        for (n, el) in es.elementos.iter().enumerate() {
            let quiere = [
                f32::from(self.vivo.encima == Some(n)),
                f32::from(self.vivo.apretado == Some(n)),
                encendido(self, el),
            ];
            for (k, q) in quiere.into_iter().enumerate() {
                let t = &mut self.vivo.tintes[n][k];
                if *t == q {
                    continue;
                }
                *t = if q > *t {
                    (*t + paso).min(q)
                } else {
                    (*t - paso).max(q)
                };
                cambio = true;
                self.vivo.en_marcha |= *t != q;
            }
        }
        cambio
    }

    /// Si hay algo moviendose por si solo: la ventana no puede esperar.
    pub fn en_marcha(&self) -> bool {
        self.vivo.en_marcha
    }

    /// Si hay un cursor parpadeando.
    pub fn escribiendo(&self) -> bool {
        self.vivo.foco.is_some()
    }

    pub fn encima(&self, n: usize) -> f32 {
        self.vivo.tintes.get(n).map_or(0.0, |t| t[0])
    }

    pub fn apretado(&self, n: usize) -> f32 {
        self.vivo.tintes.get(n).map_or(0.0, |t| t[1])
    }

    /// Cuanto lleva encendido, o `si` cuando nadie anima (un volcado).
    pub fn puesto(&self, n: usize, si: bool) -> f32 {
        self.vivo.tintes.get(n).map_or(f32::from(si), |t| t[2])
    }

    pub fn con_foco(&self, nombre: &str) -> bool {
        self.vivo.foco.as_deref() == Some(nombre)
    }

    /// Los controles los hace, o los deja de hacer, LunUI.
    pub fn los_hace_lunui(&mut self, si: bool) {
        self.vivo.de_lunui = si;
    }

    pub fn son_de_lunui(&self) -> bool {
        self.vivo.de_lunui
    }

    /// Se escribe en la caja de este nombre, o en ninguna.
    pub fn enfoca(&mut self, nombre: Option<&str>) {
        self.vivo.foco = nombre.map(str::to_string);
        self.vivo.parpadeo = 0.0;
    }

    /// Un control dice que ahora vale `v`. Dice si cambio algo.
    pub fn dice(&mut self, nombre: &str, v: String) -> bool {
        let suyo = |c: &&mut Campo| c.nombre == nombre && c.admite(&v);
        self.campos.iter_mut().find(suyo).is_some_and(|c| c.pon(v))
    }

    /// La linea `i` de una lista queda marcada o sin marcar.
    pub fn marca(&mut self, nombre: &str, i: usize, si: bool) -> bool {
        let l = self.listas.iter_mut().find(|l| l.nombre == nombre);
        let Some(h) = l.and_then(|l| l.hechas.get_mut(i)) else {
            return false;
        };
        std::mem::replace(h, si) != si
    }

    pub fn cursor_a_la_vista(&self) -> bool {
        self.vivo.parpadeo < PARPADEO
    }

    /// Una pulsacion en `(x, y)` sobre un control que se toca solo, o el
    /// arrastre que la sigue. Dice si cambio algo.
    pub fn toca(&mut self, el: &Elemento, x: f32, y: f32) -> bool {
        // Marcar una linea o mover un deslizador no quita de donde se estaba
        // escribiendo: lo siguiente suele ser seguir escribiendo.
        let mut cambio = false;
        if el.clase() == Some(Tipo::Entrada) && !self.con_foco(&el.nombre) {
            self.vivo.foco = Some(el.nombre.clone());
            cambio = true;
        }
        self.vivo.parpadeo = 0.0;
        let nuevo = match el.clase() {
            Some(Tipo::Interruptor | Tipo::Casilla) => {
                let si = self.valor(&el.nombre) == Some(SI);
                Some(if si { NO } else { SI }.to_string())
            }
            Some(Tipo::Deslizador) => Some(crate::controles::valor_en(el, x)),
            Some(Tipo::Tira) => crate::controles::titulo_en(el, x).map(str::to_string),
            Some(Tipo::Lista) => {
                let l = self.listas.iter_mut().find(|l| l.nombre == el.nombre);
                if let (Some(l), Some(n)) = (l, crate::controles::linea_en(el, y)) {
                    if let Some(h) = l.hechas.get_mut(l.desde + n) {
                        *h = !*h;
                        cambio = true;
                    }
                }
                None
            }
            _ => None,
        };
        if let (Some(v), Some(c)) = (
            nuevo,
            self.campos.iter_mut().find(|c| c.nombre == el.nombre),
        ) {
            cambio |= c.pon(v);
        }
        self.vivo.en_marcha |= cambio;
        cambio
    }

    /// Una tecla en la caja donde se escribe. `false` si no hay ninguna o no
    /// cambia nada.
    pub fn teclea(&mut self, es: &Escena, t: Tecleo<'_>) -> bool {
        let Some(foco) = self.vivo.foco.clone() else {
            return false;
        };
        self.vivo.parpadeo = 0.0;
        if t == Tecleo::Tabulador {
            let cajas: Vec<&str> = es
                .elementos
                .iter()
                .filter(|el| el.clase() == Some(Tipo::Entrada) && self.se_ve(el))
                .map(|el| el.nombre.as_str())
                .collect();
            let n = cajas.iter().position(|c| *c == foco).map_or(0, |n| n + 1);
            let sig = cajas.get(n % cajas.len().max(1)).map(|s| s.to_string());
            let cambio = sig.as_deref() != Some(foco.as_str());
            self.vivo.foco = sig;
            return cambio;
        }
        let Some(c) = self.campos.iter_mut().find(|c| c.nombre == foco) else {
            return false;
        };
        match t {
            Tecleo::Letras(s) => {
                let s: String = s.chars().filter(|c| !c.is_control()).collect();
                if s.is_empty() || c.ahora.chars().count() + s.chars().count() > MAX_CAMPO {
                    return false;
                }
                c.ahora.push_str(&s);
            }
            _ => {
                if c.ahora.pop().is_none() {
                    return false;
                }
            }
        }
        c.fresco = false;
        true
    }

    /// El boton que aprieta Intro mientras se escribe: el que usa esta caja.
    pub fn boton_de_intro<'a>(&self, es: &'a Escena) -> Option<&'a Elemento> {
        let foco = self.vivo.foco.as_deref()?;
        let suyo = |el: &&Elemento| {
            el.accion() == Some(Accion::Anade)
                && self.se_ve(el)
                && self.de_donde(&el.valor) == Some(foco)
        };
        es.elementos.iter().find(suyo).or_else(|| {
            es.elementos.iter().find(|el| {
                matches!(el.accion(), Some(Accion::Guarda | Accion::Calcula))
                    && el.destino == foco
                    && self.se_ve(el)
            })
        })
    }

    /// La caja de escribir de la que toma un «anade»: la que dice, o la que
    /// haya.
    fn de_donde(&self, valor: &str) -> Option<&str> {
        let caja = |c: &&Campo| {
            let el = c.control.as_ref();
            el.is_some_and(|el| el.clase() == Some(Tipo::Entrada))
        };
        let de = valor.trim().trim_matches(|c| c == '{' || c == '}');
        self.campos
            .iter()
            .find(|c| c.nombre == de)
            .or_else(|| self.campos.iter().find(caja))
            .map(|c| c.nombre.as_str())
    }

    /// La rueda sobre una lista que se llena.
    pub fn rueda(&mut self, el: &Elemento, lineas: i32) -> bool {
        let caben = crate::controles::lineas_que_caben(el);
        let Some(l) = self.listas.iter_mut().find(|l| l.nombre == el.nombre) else {
            return false;
        };
        let tope = l.lineas.len().saturating_sub(caben) as i32;
        let desde = (l.desde as i32 + lineas).clamp(0, tope) as usize;
        let cambio = desde != l.desde;
        l.desde = desde;
        cambio
    }

    pub fn lista(&self, nombre: &str) -> Option<&Lista> {
        self.listas.iter().find(|l| l.nombre == nombre)
    }

    /// Las lineas de una lista de la ventana, tal como se guardaron.
    pub fn restaura_lista(&mut self, nombre: &str, lineas: Vec<(String, bool)>) -> bool {
        let suya = |l: &&mut Lista| l.nombre == nombre && l.propia();
        let Some(l) = self.listas.iter_mut().find(suya) else {
            return false;
        };
        (l.lineas, l.hechas) = lineas.into_iter().take(MAX_LINEAS).unzip();
        true
    }

    /// Lo que un boton le hace a una lista de la ventana.
    fn a_la_lista(&mut self, i: usize, a: Accion, valor: &str) -> bool {
        match a {
            Accion::Anade => {
                let de = self.de_donde(valor).map(str::to_string);
                let caja = self
                    .campos
                    .iter_mut()
                    .find(|c| Some(&c.nombre) == de.as_ref());
                let texto = match &caja {
                    Some(c) => c.ahora.trim().to_string(),
                    None => valor.trim().to_string(),
                };
                let l = &mut self.listas[i];
                if texto.is_empty() || !l.propia() || l.lineas.len() >= MAX_LINEAS {
                    return false;
                }
                l.lineas.push(texto);
                l.hechas.push(false);
                if let Some(c) = caja {
                    c.ahora.clone_from(&c.inicio);
                    c.fresco = true;
                }
                true
            }
            Accion::Quita | Accion::Borra => {
                let l = &mut self.listas[i];
                if !l.propia() {
                    return false;
                }
                let antes = l.lineas.len();
                let quedan: Vec<(String, bool)> = l
                    .lineas
                    .drain(..)
                    .zip(l.hechas.drain(..))
                    .filter(|(_, hecha)| a == Accion::Quita && !hecha)
                    .collect();
                (l.lineas, l.hechas) = quedan.into_iter().unzip();
                l.desde = l.desde.min(l.lineas.len().saturating_sub(1));
                antes != l.lineas.len()
            }
            _ => false,
        }
    }

    /// Si esta escena habla con otras ventanas por algun canal.
    ///
    /// La ventana lo pregunta para saber si tiene que mirar: una escena sin
    /// canales no se despierta nunca por esto.
    pub fn escucha_algo(&self) -> bool {
        !self.canales.is_empty()
    }

    /// Lo que se ve ahora en un canal.
    pub fn canal(&self, nombre: &str) -> Option<&str> {
        let n = crate::canal::nombre_de(nombre)?;
        self.canales
            .iter()
            .find(|c| c.nombre == n)
            .map(|c| c.texto.as_str())
    }

    /// **Leer los canales que esta escena escucha**, y decir si algo cambio.
    ///
    /// Como `lee_los_archivos`: **leer SI es cosa del estado** (un `relee` ya
    /// lo era), **publicar no**, porque escribir es lo que puede fallar y
    /// hacerlo desde aqui dejaria un estado que toca el disco cada vez que se
    /// pulsa una tecla.
    ///
    /// Se mira primero CUANDO se publico, que es un `stat`: en un cuadro en el
    /// que nadie dijo nada, esto no lee ni un byte.
    pub fn escucha_los_canales(&mut self) -> bool {
        let mut cambio = false;
        for i in 0..self.canales.len() {
            let n = self.canales[i].nombre.clone();
            let cuando = crate::canal::cuando(&n);
            if cuando.is_none() || cuando == self.canales[i].visto {
                continue;
            }
            self.canales[i].visto = cuando;
            let Some(t) = crate::canal::lee(&n) else {
                continue;
            };
            if t != self.canales[i].texto {
                self.canales[i].texto.clone_from(&t);
                cambio = true;
            }
            // Lo que llega entra en los campos que escuchan ese canal. Un
            // campo que recibe queda «fresco», como un resultado: el siguiente
            // digito lo sustituye en vez de pegarse detras.
            // Aunque el canal diga lo mismo que decia la escena: el campo puede
            // haber vuelto de la memoria con lo de ayer.
            cambio |= self.recibe(&n, &t);
        }
        cambio
    }

    /// Lo que llega por un canal, puesto en los campos que lo escuchan.
    ///
    /// Hasta [`MAX_CAMPO`]: por un canal puede venir un texto mas largo que lo
    /// que un campo guarda (la `traza` lo quiere entero), y un campo pasado de
    /// largo no se podria ni ampliar ni recordar.
    fn recibe(&mut self, canal: &str, texto: &str) -> bool {
        let t: String = texto.chars().take(MAX_CAMPO).collect();
        let mut cambio = false;
        for c in self.campos.iter_mut().filter(|c| c.canal == canal) {
            c.por_decir = false;
            if c.ahora != t {
                c.ahora.clone_from(&t);
                c.fresco = true;
                cambio = true;
            }
        }
        cambio
    }

    /// **Lo que esta escena tiene que decir por sus canales**: el nombre del
    /// canal y el texto, para que lo publique la ventana.
    ///
    /// Vacio es el caso de siempre, que es lo que hace que esto no cueste
    /// nada: solo hay algo que publicar justo despues de que una pulsacion
    /// cambie un campo que habla.
    pub fn por_publicar(&self) -> Vec<(String, String)> {
        // **El campo que se toco, y no el primero que use ese canal**: con dos
        // en el mismo, lo que se escribia en el segundo no salia nunca.
        self.campos
            .iter()
            .filter(|c| c.por_decir && !c.canal.is_empty())
            .map(|c| (c.canal.clone(), c.ahora.clone()))
            .collect()
    }

    /// Meter a mano lo que llega por un canal: para los tests, que prueban lo
    /// que hace el estado con lo que llega sin tener que tocar el disco.
    #[cfg(test)]
    pub fn recibe_de_prueba(&mut self, canal: &str, texto: &str) {
        let Some(n) = crate::canal::nombre_de(canal) else {
            return;
        };
        if let Some(c) = self.canales.iter_mut().find(|c| c.nombre == n) {
            c.texto = texto.to_string();
        }
        self.recibe(&n, texto);
    }

    /// Apuntar que ya se publico esto, para no publicarlo otra vez ni tomarlo
    /// por algo que llega de fuera cuando vuelva por el canal.
    pub fn publicado(&mut self, canal: &str, texto: &str) {
        if let Some(c) = self.canales.iter_mut().find(|c| c.nombre == canal) {
            c.texto = texto.to_string();
            c.visto = crate::canal::cuando(canal);
        }
        // Y los demas campos de ESTA escena en el mismo canal, que lo oyen
        // aqui: lo que uno mismo publica no vuelve a entrar por el fichero.
        self.recibe(canal, texto);
    }

    /// **Quedarse con lo que habia en pantalla** al ponerse otra escena: la
    /// afinada, la de deshacer o la que acaba de crecer una zona.
    ///
    /// Solo lo que alguien cambio: un campo que seguia como la escena lo trajo
    /// empieza como diga la escena nueva, que a lo mejor es lo que se le pidio
    /// cambiar. Un reloj sigue contando y una partida a medias sigue a medias.
    pub fn hereda(&mut self, antes: &Estado) {
        for c in &mut self.campos {
            let Some(a) = antes
                .campos
                .iter()
                .find(|a| a.nombre == c.nombre && a.reloj == c.reloj)
            else {
                continue;
            };
            let tocado = if a.reloj {
                a.marcha || a.segundos > 0.0
            } else {
                a.ahora != a.inicio || !a.fresco
            };
            if tocado && c.admite(&a.ahora) {
                c.ahora.clone_from(&a.ahora);
                c.fresco = a.fresco;
                c.marcha = a.marcha;
                c.segundos = a.segundos;
                c.por_decir = a.por_decir;
            }
        }
        for l in self.listas.iter_mut().filter(|l| l.propia()) {
            if let Some(a) = antes
                .listas
                .iter()
                .find(|a| a.nombre == l.nombre && a.propia())
            {
                l.clone_from(a);
            }
        }
        if let Some(f) = &antes.vivo.foco {
            if self
                .campos
                .iter()
                .any(|c| c.nombre == *f && c.control.is_some())
            {
                self.vivo.foco = Some(f.clone());
            }
        }
        self.vivo.raton = antes.vivo.raton;
        for p in &mut self.partidas {
            if let Some(a) = antes
                .partidas
                .iter()
                .find(|a| a.nombre == p.nombre && a.cual == p.cual)
            {
                p.clone_from(a);
            }
        }
        self.ultimo = antes.ultimo;
    }

    pub fn listas(&self) -> &[Lista] {
        &self.listas
    }

    /// La partida de este `juego`, para quien la dibuja.
    pub fn partida(&self, nombre: &str) -> Option<&crate::juego::Partida> {
        self.partidas.iter().find(|p| p.nombre == nombre)
    }

    /// **Jugar en un tablero, por donde se pulso DENTRO de el** (`fx`, `fy` de
    /// 0 a 1), y decir si algo cambio.
    ///
    /// Un tablero es la primera cosa de una escena en la que importa **donde**
    /// se pulsa y no solo **que** se pulsa: una tecla hace lo mismo se le de
    /// en una esquina o en el centro, y una casilla no. Por eso esto no es una
    /// `Accion` mas: ninguna de la lista podria decir «juega en la casilla de
    /// abajo a la derecha», y una que lo dijera habria que escribirla por
    /// casilla.
    pub fn juega_en(&mut self, nombre: &str, ancho: f32, alto: f32, x: f32, y: f32) -> bool {
        let Some(p) = self.partidas.iter_mut().find(|p| p.nombre == nombre) else {
            return false;
        };
        let Some((c, f)) = p.casilla_en(ancho, alto, x, y) else {
            return false;
        };
        p.juega(c, f)
    }

    /// What this `lista` shows now: its lines, or why they could not be read.
    pub fn ensena<'a>(&'a self, nombre: &str) -> Option<(&'a [String], Option<&'a str>)> {
        self.listas
            .iter()
            .find(|l| l.nombre == nombre)
            .map(|l| (l.lineas.as_slice(), l.queja.as_deref()))
    }

    /// Las lineas de una lista, puestas a mano: para los tests del pintor, que
    /// tienen que pintar una lista sin tocar el disco.
    #[cfg(test)]
    pub fn pon_lista_de_prueba(&mut self, nombre: &str, lineas: &[String]) {
        if let Some(l) = self.listas.iter_mut().find(|l| l.nombre == nombre) {
            l.lineas = lineas.to_vec();
            l.leida = true;
        }
    }

    /// Read every list of this scene from the disk, and say whether what any
    /// of them shows changed.
    ///
    /// **Kept out of [`Estado::nueva`] on purpose**: making a state must not
    /// touch the disk. It is the window that reads, when it opens and when a
    /// `relee` key is pressed, so a test, a `--dump` and the painter all work
    /// on whatever was read and never on a file of their own.
    pub fn lee_los_archivos(&mut self) -> bool {
        let mut cambio = false;
        for i in 0..self.listas.len() {
            cambio |= self.relee(i);
        }
        cambio
    }

    /// Read one list again, and say whether what it shows changed.
    fn relee(&mut self, i: usize) -> bool {
        let Some(l) = self.listas.get(i) else {
            return false;
        };
        if l.propia() {
            return false;
        }
        let (lineas, queja) = match crate::archivos::lineas(&l.de) {
            Ok(v) => (v, None),
            Err(e) => (Vec::new(), Some(e)),
        };
        let l = &mut self.listas[i];
        let cambio = !l.leida || l.lineas != lineas || l.queja != queja;
        l.lineas = lineas;
        l.queja = queja;
        l.leida = true;
        cambio
    }

    /// Put a field back to a value this window held before, and say whether
    /// this scene still has a field by that name.
    ///
    /// The value arrives as text, exactly as it was left, and a clock arrives
    /// with its seconds and **stopped** -- see `memoria`. Anything longer than
    /// a field may hold is refused rather than truncated: half of what was
    /// saved is not what was saved.
    pub fn restaura(&mut self, nombre: &str, valor: &str, segundos: f64) -> bool {
        let Some(c) = self.campos.iter_mut().find(|c| c.nombre == nombre) else {
            return false;
        };
        if c.reloj {
            if !segundos.is_finite() || segundos < 0.0 {
                return false;
            }
            c.segundos = segundos;
            c.marcha = false;
            c.ahora = reloj_escrito(segundos);
            return true;
        }
        if valor.chars().count() > MAX_CAMPO || !c.admite(valor) {
            return false;
        }
        c.ahora = valor.to_string();
        // What came back is an answer, not something half typed: the next
        // digit replaces it, as it does after `calcula`.
        c.fresco = true;
        true
    }

    /// Whether any clock of this scene is running.
    ///
    /// The window draws a still scene once; a running stopwatch is a scene
    /// that changes with nobody touching it, so it has to say so.
    pub fn andando(&self) -> bool {
        self.campos.iter().any(|c| c.reloj && c.marcha)
    }

    /// Move the running clocks on to the scene's time `t`, and say whether
    /// what any of them SHOWS changed.
    ///
    /// `false` is the common answer even while a clock runs -- between two
    /// frames of a fast machine the tenth is still the same one -- and it is
    /// what keeps a stopwatch from costing a repaint per frame.
    pub fn avanza(&mut self, t: f32) -> bool {
        let dt = match self.ultimo {
            // A window that was configured again, or a scene that was tuned,
            // must not hand a clock the whole gap as counted time.
            Some(antes) if t >= antes => f64::from(t - antes),
            _ => 0.0,
        };
        self.ultimo = Some(t);
        let mut cambio = false;
        for c in self.campos.iter_mut().filter(|c| c.reloj && c.marcha) {
            c.segundos += dt;
            let s = reloj_escrito(c.segundos);
            if s != c.ahora {
                c.ahora = s;
                cambio = true;
            }
        }
        cambio
    }

    pub fn campos(&self) -> &[Campo] {
        &self.campos
    }

    /// Whether this scene has any field at all.
    pub fn hay(&self) -> bool {
        !self.campos.is_empty() || self.listas.iter().any(Lista::propia)
    }

    /// What the field called `nombre` holds.
    pub fn valor(&self, nombre: &str) -> Option<&str> {
        self.campos
            .iter()
            .find(|c| c.nombre == nombre)
            .map(|c| c.ahora.as_str())
    }

    /// What it started out as.
    pub fn inicio(&self, nombre: &str) -> Option<&str> {
        self.campos
            .iter()
            .find(|c| c.nombre == nombre)
            .map(|c| c.inicio.as_str())
    }

    /// What this element shows, when the element is a field: its field's
    /// value, which has taken the place of its own text.
    pub fn muestra<'a>(&'a self, el: &Elemento) -> Option<&'a str> {
        el.es_campo().then(|| self.valor(&el.nombre)).flatten()
    }

    /// `s` with every `{campo}` replaced by what that field holds.
    ///
    /// A field's name is a hole, like a measurement's: that is what the model
    /// plainly expected on 27-dic, when it wrote the display as `{destino}`
    /// and Helios dropped it. A hole that names no field of this scene is
    /// left exactly as it is, for `Medidas::rellena` to answer or to leave.
    pub fn rellena(&self, s: &str) -> String {
        if (self.campos.is_empty() && self.partidas.is_empty()) || !s.contains('{') {
            return s.to_string();
        }
        let mut out = s.to_string();
        for c in &self.campos {
            let hueco = format!("{{{}}}", c.nombre);
            if out.contains(&hueco) {
                out = out.replace(&hueco, &c.ahora);
            }
        }
        // **El nombre de un tablero tambien es un hueco**, y lo que pone es
        // como va la partida: de quien es el turno, las minas que quedan, o
        // quien gano. El marcador es texto, asi que su sitio es un texto de al
        // lado y no una forma mas.
        for p in &self.partidas {
            let hueco = format!("{{{}}}", p.nombre);
            if out.contains(&hueco) {
                out = out.replace(&hueco, &p.dicho());
            }
        }
        out
    }

    /// Press this element, and say whether anything changed.
    ///
    /// `false` means the frame on screen is still the right one, which is what
    /// keeps a still scene still: a press on nothing, a sum that is not a sum
    /// or a field already at its limit does not cost a repaint.
    pub fn pulsa(&mut self, el: &Elemento) -> bool {
        let Some(a) = el.accion() else {
            return false;
        };
        // A «relee» aims at a list, not at a field: it is the one action
        // whose answer comes from the disk and not from the state.
        if a == Accion::Relee {
            let Some(i) = self.listas.iter().position(|l| l.nombre == el.destino) else {
                return false;
            };
            return self.relee(i);
        }
        if let Some(i) = self.listas.iter().position(|l| l.nombre == el.destino) {
            return self.a_la_lista(i, a, &el.valor);
        }
        // **Un `borra` apuntado a un tablero empieza otra partida**, que es lo
        // que esa palabra quiere decir de un juego: no hay nada que vaciar en
        // el, y «otra» es el unico boton que un juego acabado necesita.
        if let Some(p) = self.partidas.iter_mut().find(|p| p.nombre == el.destino) {
            if a == Accion::Borra {
                p.otra();
                return true;
            }
            return false;
        }
        let Some(c) = self.campos.iter_mut().find(|c| c.nombre == el.destino) else {
            return false;
        };
        // A clock is counted, not typed into: writing a character into one, or
        // adding to it, would put something on screen that the next frame
        // overwrites with the time -- a key that looks broken rather than one
        // that plainly does nothing.
        if c.reloj && !matches!(a, Accion::Cuenta | Accion::Borra) {
            return false;
        }
        // Un control solo puede quedar en algo que el sepa enseñar.
        if let Some(suyo) = &c.control {
            let v = match (suyo.clase(), a) {
                (Some(Tipo::Entrada), _) => None,
                (_, Accion::Borra) => Some(c.inicio.clone()),
                (Some(Tipo::Interruptor | Tipo::Casilla), Accion::Alterna) => {
                    Some(if c.ahora == SI { NO } else { SI }.to_string())
                }
                (Some(Tipo::Deslizador), Accion::Suma) => paso_de(&el.valor)
                    .zip(paso_de(&c.ahora))
                    .map(|(p, n)| suyo.en_su_paso((n + p) as f32)),
                (Some(Tipo::Tira), Accion::Escribe) if c.admite(&el.valor) => {
                    Some(el.valor.clone())
                }
                _ => return false,
            };
            if let Some(v) = v {
                self.vivo.en_marcha = true;
                return c.pon(v);
            }
        }
        let cambio = aplica(c, a, &el.valor);
        c.por_decir |= cambio && !c.canal.is_empty();
        cambio
    }
}

/// What one action does to the field it aims at, and whether it changed it.
fn aplica(c: &mut Campo, a: Accion, valor: &str) -> bool {
    match a {
        Accion::Escribe => {
            // A fresh field is showing an answer, not a sum in progress:
            // a digit replaces it, an operator carries on from it.
            let empieza_numero = valor
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_digit() || ch == '.' || ch == ',');
            if c.fresco && empieza_numero {
                c.ahora = valor.to_string();
            } else {
                if c.ahora.chars().count() + valor.chars().count() > MAX_CAMPO {
                    return false;
                }
                c.ahora.push_str(valor);
            }
            c.fresco = false;
            true
        }
        Accion::Borra => {
            let antes = c.ahora.clone();
            if c.reloj {
                // Zero AND stopped: a stopwatch put back to zero while it
                // is still running is one that cannot be read.
                c.segundos = 0.0;
                c.marcha = false;
                c.ahora = reloj_escrito(0.0);
            } else {
                c.ahora = c.inicio.clone();
            }
            c.fresco = true;
            antes != c.ahora || c.reloj
        }
        Accion::Retrocede => {
            if c.ahora.is_empty() {
                return false;
            }
            c.ahora.pop();
            if c.ahora.is_empty() {
                c.ahora = c.inicio.clone();
                c.fresco = true;
            } else {
                c.fresco = false;
            }
            true
        }
        Accion::Suma => {
            // A tally is read as a number, not as a sum: a field holding
            // «12+» is half-written arithmetic and `calcula` is what
            // finishes it. A field that is not a number at all is left
            // alone, for the same reason `calcula` leaves one alone --
            // blanking what somebody typed is worse than doing nothing.
            let (Some(paso), Some(n)) = (paso_de(valor), paso_de(&c.ahora)) else {
                return false;
            };
            let r = lunarbar::calc::format(n + paso, false);
            if r.chars().count() > MAX_CAMPO {
                return false;
            }
            let cambio = r != c.ahora;
            c.ahora = r;
            c.fresco = true;
            cambio
        }
        Accion::Alterna => {
            // Off is what the scene started it as, so a list that opens
            // with one task already ticked can be unticked back to it;
            // when the scene started it ON, off is empty, or the two
            // states would be the same one and pressing would do nothing.
            let apagado = if c.inicio == valor {
                String::new()
            } else {
                c.inicio.clone()
            };
            c.ahora = if c.ahora == valor {
                apagado
            } else {
                if valor.chars().count() > MAX_CAMPO {
                    return false;
                }
                valor.to_string()
            };
            c.fresco = true;
            true
        }
        Accion::Cuenta => {
            // Only a clock can be started. A key aimed at an ordinary
            // field does nothing rather than inventing a second meaning
            // for it: the only behaviour there is, is the one declared.
            if !c.reloj {
                return false;
            }
            c.marcha = !c.marcha;
            true
        }
        // Ya atendido arriba, antes de buscar el campo: su destino es una
        // lista.
        Accion::Relee => false,
        // **Escribir en el disco no es cosa del estado**, que es puro y se
        // prueba sin tocar nada: es la ventana la que escribe, porque es
        // la que puede pedir permiso para pisar un fichero y esperar la
        // respuesta sin dejar de dibujar. Aqui no cambia nada.
        Accion::Guarda => false,
        // Tambien arriba: son de una lista.
        Accion::Anade | Accion::Quita => false,
        Accion::Calcula => {
            // The one sum a scene can ask for, worked out by lunarrun's
            // own evaluator. A field that is not an expression is left
            // exactly as it is: a calculator that blanks itself when you
            // mistype has eaten what you typed.
            let Some(v) = lunarbar::calc::eval(&c.ahora) else {
                return false;
            };
            let r = lunarbar::calc::format(v, false);
            if r.chars().count() > MAX_CAMPO {
                return false;
            }
            let cambio = r != c.ahora;
            c.ahora = r;
            c.fresco = true;
            cambio
        }
    }
}

/// The box this element covers, in the scene's own pixels: `(x, y, ancho,
/// alto)`.
///
/// `None` for a shape with nothing to hit. The box is where the shape RESTS:
/// `giro` and `vaiven` are not followed, which is why a control is not allowed
/// to carry either (see `Escena::sanear`) -- aiming at a button that is not
/// where it is drawn is worse than a button that stands still.
pub fn caja(el: &Elemento, est: &Estado) -> Option<(f32, f32, f32, f32)> {
    let t = el.clase()?;
    Some(match t {
        Tipo::Boton | Tipo::Rect | Tipo::Marco | Tipo::Barra | Tipo::Grafica => {
            (el.x, el.y, el.ancho, el.alto)
        }
        // Una traza es una lectura, como una grafica: no se pulsa.
        Tipo::Traza | Tipo::Formula | Tipo::Curva | Tipo::Trazo => return None,
        Tipo::Disco | Tipo::Anillo => (el.x, el.y, el.diametro, el.diametro),
        Tipo::Linea => return None,
        Tipo::Poligono => {
            if el.puntos.is_empty() {
                return None;
            }
            let xs = el.puntos.iter().map(|p| p[0]);
            let ys = el.puntos.iter().map(|p| p[1]);
            let x0 = xs.clone().fold(f32::INFINITY, f32::min);
            let x1 = xs.fold(f32::NEG_INFINITY, f32::max);
            let y0 = ys.clone().fold(f32::INFINITY, f32::min);
            let y1 = ys.fold(f32::NEG_INFINITY, f32::max);
            (x0, y0, x1 - x0, y1 - y0)
        }
        Tipo::Campo
        | Tipo::Reloj
        | Tipo::Lista
        | Tipo::Juego
        | Tipo::Entrada
        | Tipo::Interruptor
        | Tipo::Casilla
        | Tipo::Deslizador
        | Tipo::Tira => (el.x, el.y, el.ancho, el.alto),
        Tipo::Texto => {
            // «y» is the baseline, as in SVG, so the letters stand above it;
            // a quarter of the cap height below is where the tails go.
            let s = est.muestra(el).unwrap_or(&el.texto);
            let tam = el.letra();
            let ancho = lunarbar::draw::TEXT_ADVANCE * tam * s.chars().count() as f32;
            (el.x, el.y - tam, ancho, tam * 1.25)
        }
    })
}

/// The element a press at `(x, y)` lands on: the topmost one that covers the
/// point AND answers a press.
///
/// Topmost first, because that is the order they are drawn in and so the order
/// a person sees them stacked. Elements with no action are passed through
/// rather than blocking: a model labels a key by drawing a `texto` on top of
/// the `rect` that carries the action, and a label that swallowed the press
/// would make every key on screen dead.
pub fn pulsado<'a>(es: &'a Escena, est: &Estado, x: f32, y: f32) -> Option<&'a Elemento> {
    cual_se_pulsa(es, est, x, y).and_then(|n| es.elementos.get(n))
}

/// Lo mismo, diciendo cual es.
fn cual_se_pulsa(es: &Escena, est: &Estado, x: f32, y: f32) -> Option<usize> {
    // Un tablero responde a una pulsacion aunque no lleve «accion»: lo que hace
    // una casilla no cabe en la lista cerrada de acciones. Y los controles
    // tampoco la llevan: lo que hacen es suyo.
    es.elementos.iter().rposition(|el| {
        est.responde(el)
            && caja(el, est)
                .is_some_and(|(cx, cy, w, h)| x >= cx && y >= cy && x <= cx + w && y <= cy + h)
    })
}

/// Los elementos que responden al raton, con su caja.
pub fn los_que_responden<'a>(
    es: &'a Escena,
    est: &'a Estado,
) -> impl Iterator<Item = (f32, f32, f32, f32)> + 'a {
    let vivos = es.elementos.iter().filter(|el| est.responde(el));
    vivos.filter_map(|el| caja(el, est))
}

/// **El elemento que se SEÑALO al pinchar en `(x, y)`**, por su sitio en la
/// lista.
///
/// Lo pidio Moebius el 28-dic: arreglar señalando, «pinchas un boton y dices
/// "este, mas grande"».
///
/// Dos diferencias con [`pulsado`], y las dos a proposito:
///
/// - **Vale cualquier elemento, tenga accion o no.** Señalar un rotulo o una
///   raya para cambiarlo es justo lo que se quiere poder hacer; lo que no se
///   puede es pulsarlos.
/// - **Lo que devuelve es el INDICE**, no el elemento: es lo que viaja al
///   servidor y lo que dice cual cambiar, y dos elementos iguales en sitios
///   distintos son dos.
///
/// De arriba abajo, como `pulsado`, que es el orden en que se ven apilados.
pub fn senalado(es: &Escena, est: &Estado, x: f32, y: f32) -> Option<usize> {
    es.elementos.iter().enumerate().rev().find_map(|(i, el)| {
        (est.se_ve(el)
            && caja(el, est)
                .is_some_and(|(cx, cy, w, h)| x >= cx && y >= cy && x <= cx + w && y <= cy + h))
        .then_some(i)
    })
}

/// The character an evdev code stands for in a scene that can be pressed.
///
/// `lunarbar::keys::key_char` has the letters, the digits and the space, which
/// is what a search field needs. A scene full of keys needs the rest of what a
/// sum is written with: the keypad, and the operators that are not on it.
///
/// Layout-blind on purpose, like the one it extends: resolving a key properly
/// means libxkbcommon and a keymap fd. The keypad is layout-independent
/// anyway, and the top-row operators are the ones that are the same on the two
/// layouts this image ships with.
pub fn tecla(code: u32) -> Option<char> {
    Some(match code {
        // The keypad, which is where anyone works a calculator from.
        71..=73 => (b'7' + (code - 71) as u8) as char, // KEY_KP7..KEY_KP9
        75..=77 => (b'4' + (code - 75) as u8) as char, // KEY_KP4..KEY_KP6
        79..=81 => (b'1' + (code - 79) as u8) as char, // KEY_KP1..KEY_KP3
        82 => '0',                                     // KEY_KP0
        83 => '.',                                     // KEY_KPDOT
        78 => '+',                                     // KEY_KPPLUS
        74 => '-',                                     // KEY_KPMINUS
        55 => '*',                                     // KEY_KPASTERISK
        98 => '/',                                     // KEY_KPSLASH
        _ => return lunarbar::keys::key_char(code),
    })
}

/// Which control a key press works, if any.
///
/// **The keyboard presses the buttons the scene drew.** Nothing else: a key
/// that matches no control of this scene does nothing. That is deliberate, and
/// it is the same rule as everywhere else in Helios -- the only behaviour
/// there is, is the behaviour the scene declared. A field whose scene has no
/// `calcula` key does not quietly work sums out when Enter is pressed, and a
/// scene that is not a calculator cannot be turned into one from the keyboard.
///
/// - A character key works the `escribe` whose `valor` is that character.
/// - Backspace works a `retrocede`.
/// - Enter, either of them, works a `calcula`.
pub fn tecla_a_control(es: &Escena, code: u32) -> Option<&Elemento> {
    let quiere = |a: Accion| es.elementos.iter().find(|el| el.accion() == Some(a));
    match code {
        lunarbar::keys::KEY_BACKSPACE_WL => quiere(Accion::Retrocede),
        lunarbar::keys::KEY_ENTER_WL | lunarbar::keys::KEY_KPENTER_WL => quiere(Accion::Calcula),
        _ => {
            let ch = tecla(code)?;
            let mut buf = [0u8; 4];
            let s: &str = ch.encode_utf8(&mut buf);
            es.elementos
                .iter()
                .find(|el| el.accion() == Some(Accion::Escribe) && el.valor.eq_ignore_ascii_case(s))
        }
    }
}

#[cfg(test)]
#[path = "estado_tests.rs"]
mod tests;

/// Los canales de una escena: los de los campos que hablan y los de las trazas
/// que escuchan, **uno por nombre**.
fn canales_de(es: &Escena) -> Vec<Canal> {
    let mut v: Vec<Canal> = Vec::new();
    for el in &es.elementos {
        if !matches!(el.clase(), Some(Tipo::Campo) | Some(Tipo::Traza)) {
            continue;
        }
        let Some(n) = crate::canal::nombre_de(&el.canal) else {
            continue;
        };
        if v.iter().any(|c| c.nombre == n) {
            continue;
        }
        // **El canal empieza valiendo lo que el campo trae de la escena**, no
        // vacio: si no, una ventana recien abierta anunciaria su «0» y
        // PISARIA lo que otra hubiera dicho antes de que nadie la tocara. Una
        // ventana no dice nada hasta que alguien la usa, y lo que ya hay en el
        // canal le llega en la primera vuelta del bucle.
        let texto = es
            .elementos
            .iter()
            .find(|o| {
                o.clase() == Some(Tipo::Campo)
                    && crate::canal::nombre_de(&o.canal) == Some(n.clone())
            })
            .map(|o| o.texto.clone())
            .unwrap_or_default();
        v.push(Canal {
            nombre: n,
            texto,
            visto: None,
        });
    }
    v
}

/// El canal del campo que se llama asi, si lo tiene.
///
/// Un `texto` con nombre tambien es un campo, pero **solo un `campo` habla**:
/// un rotulo con nombre es de las escenas de antes de que `campo` existiera, y
/// no tiene donde llevar un canal.
fn canal_del_campo(es: &Escena, nombre: &str) -> String {
    es.elementos
        .iter()
        .find(|el| el.clase() == Some(Tipo::Campo) && el.nombre == nombre)
        .and_then(|el| crate::canal::nombre_de(&el.canal))
        .unwrap_or_default()
}
