//! What the client and the server say to each other.
//!
//! Helios is two programs. `heliosd` holds the one thing that is expensive and
//! must be shared — the connection to the model, the cache of scenes and the
//! queue in front of a GPU that can only generate one answer at a time. The
//! `helios` client is a Wayland client: a box to type a word into and a window
//! per scene. They talk over a Unix socket in `$XDG_RUNTIME_DIR`, one request
//! per connection.
//!
//! Why a socket and not a library call inside one process:
//!
//! - **The model must not be loaded per window.** The model is gigabytes of
//!   video memory and seconds of load; a window that pays that on open is a
//!   window nobody opens twice. The server loads it once, in the background,
//!   and the desktop never waits for it.
//! - **A scene must be killable.** One process per window means a scene that
//!   hangs the compositor's client side is one `kill` away, and the server and
//!   every other scene live through it.
//! - **One queue, visibly.** Two windows asking at once on one GPU is a queue
//!   whatever the shape of the code; having it in a server makes it a queue
//!   with a length the client can be told about instead of two requests
//!   quietly fighting over the card.
//!
//! The format is one JSON object per line, in each direction. Line-delimited
//! so a half-written answer is detectable from the client without framing of
//! its own, and JSON because both ends already link serde for the scene.

use serde::{Deserialize, Serialize};

/// Nobody's word is a novel. Also the ceiling on what a client can make the
/// server generate from.
pub const MAX_PALABRA: usize = 200;

/// Lo mas larga que puede ser la cadena entera de pasos.
///
/// Lo que viaja es la cadena, no la ultima frase, asi que con el tope de una
/// sola frase afinar dejaba de funcionar a la tercera o cuarta vez.
pub const MAX_CADENA: usize = 20 * MAX_PALABRA;
/// A whole answer, including the scene. A scene of 256 elements is around
/// 40 KB; this leaves room and still bounds what one connection can cost.
pub const MAX_LINEA: usize = 1 << 20;
/// Cuantas imagenes se miran de una vez.
///
/// No es una limitacion del formato sino del modelo: cada imagen ocupa su
/// parte de la ventana de contexto, y cuatro capturas de pantalla no dejan
/// sitio para la escena. Un modelo de una sola imagen (los `mllama`) rechaza
/// la segunda, y eso lo dice el servidor.
pub const MAX_IMAGENES: usize = 4;

/// What the client asks for.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "peticion", rename_all = "lowercase")]
pub enum Peticion {
    /// A scene for this word.
    Escena {
        /// What was typed. The server does not interpret it; it is the model's
        /// subject and the cache's key.
        palabra: String,
        /// The window that had the focus when the box opened, as context for
        /// the model: its title and its app id. The desktop supplies this, not
        /// the person, so it is advisory — a scene is still asked for when it
        /// is empty.
        #[serde(default)]
        foco_titulo: String,
        #[serde(default)]
        foco_app: String,
        /// Skip the cache and generate again. What the client sends when the
        /// person asks for another try at the same word.
        #[serde(default)]
        de_nuevo: bool,
        /// **La escena que hay que MODIFICAR**, tal cual el modelo la
        /// escribio, o vacio para componer una de cero.
        ///
        /// Lo pidio Moebius el 27-dic: afinar lo que ya hay con otra palabra,
        /// «para asi hacer diseños mas completos». La `palabra` de una escena
        /// afinada es **toda la cadena** («calculadora | con teclas grandes»),
        /// asi que cada paso tiene su propia entrada en la cache y deshacer el
        /// ultimo es leerla, no volver a componer.
        #[serde(default)]
        sobre: String,
        /// **Cual de los elementos de `sobre` hay que cambiar, y solo ese.**
        ///
        /// Lo pidio Moebius el 28-dic: arreglar señalando, «pinchas un boton y
        /// dices "este, mas grande"». Es su sitio en `elementos`, contando
        /// desde 0, tal como lo ve el cliente, que es quien sabe donde se
        /// pincho. Con esto puesto, **la gramatica que el servidor le da al
        /// modelo es la de UN elemento**, asi que los demas no pueden moverse;
        /// la escena entera la junta Helios y es la que vuelve, como siempre.
        /// Sin `sobre` no significa nada y se pasa por alto.
        #[serde(default)]
        retoca: Option<u32>,
        /// **Imagenes que el modelo tiene que MIRAR**, por su ruta en disco.
        ///
        /// Lo pidio Moebius el 27-dic: «que se puedan enviar imagenes a
        /// helios». Viajan como RUTAS y no como bytes porque el cliente y el
        /// servidor son dos procesos de la misma maquina y una captura de
        /// pantalla en base64 son megabytes: no caben en [`MAX_LINEA`], y
        /// ensancharlo convertiria cada peticion en una copia de la pantalla.
        /// Quien las lee es el servidor, que es tambien quien habla con el
        /// modelo. Como mucho [`MAX_IMAGENES`].
        #[serde(default)]
        imagenes: Vec<String>,
    },
    /// Is the server up, and is the model loaded yet?
    Estado,
}

/// What the server answers.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "respuesta", rename_all = "lowercase")]
pub enum Respuesta {
    /// A scene, as the JSON the client parses into `Escena`.
    ///
    /// Sent as a string and not as a nested object on purpose: the client
    /// stores exactly what the model produced, byte for byte, which is what
    /// makes a cached scene and a fresh one the same thing.
    Escena {
        escena: String,
        /// Where it came from, which is the difference between an instant
        /// window and a four-second one, and is worth saying on screen.
        de_cache: bool,
        /// How long the model took, in milliseconds. 0 from the cache.
        ms: u64,
    },
    /// The server is there. `modelo_listo` is false while it is still loading.
    Estado {
        modelo: String,
        modelo_listo: bool,
        /// Requests waiting, this one included.
        cola: u32,
        /// Words the cache holds.
        en_cache: u32,
    },
    /// How the composition is going, sent while it is going.
    ///
    /// Non-terminal: a client reads lines until one of the others arrives.
    /// It exists because Moebius asked for a percentage, and the only way to
    /// have one is for the server to say something before it is finished.
    /// There is no honest total in what ollama reports, so the figure is the
    /// tokens so far against what the last composition on this machine cost
    /// (`ollama::estimacion`) -- which is why `fichas` and `de` travel too,
    /// and not only the percentage: a client that wants to say «1200 of about
    /// 1400» can, and the number nobody shows costs nothing to send.
    Avance {
        /// Tokens the model has produced.
        fichas: u32,
        /// What it is expected to take.
        de: u32,
        /// The percentage to show, 0 to 100.
        por_ciento: u8,
        /// Milliseconds since the request reached the model.
        ms: u64,
    },
    /// **Una zona recien compuesta, con todo lo que hay hasta ahora.**
    ///
    /// Lo pidio Moebius el 28-dic: verla crecer en vez de mirar un
    /// porcentaje. Un diseño complejo se compone por partes (ver
    /// `crate::plano`), y cada parte tarda su generacion entera, asi que hasta
    /// ahora la pantalla no enseñaba NADA hasta la ultima. Esto es la escena
    /// juntada con las zonas que ya estan: se puede pintar, y la siguiente
    /// trae una mas.
    ///
    /// **No es la respuesta** (`es_final` dice que no): detras viene otra, y
    /// al final la escena entera, que es la que se guarda en la cache.
    Creciendo {
        /// La escena de hasta ahora, como JSON.
        escena: String,
        /// Zonas hechas y zonas que tendra: «3 de 8», para decirlo.
        parte: u32,
        de: u32,
    },
    /// Nothing was drawn, and this is why — in a sentence meant for the
    /// person, since it is what the box shows.
    Error { error: String },
    /// **El modelo dijo que NO SABE componer esto**, y `razon` es lo que dijo.
    ///
    /// Va aparte de `Error` a proposito: no ha fallado nada, y lo que el
    /// cajetin tiene que enseñar no es «algo salio mal» sino «no se»,
    /// **en el idioma de la sesion**, con la razon detras. Lo pidio Moebius el
    /// 28-dic: «habria alguna forma de poder saber si la IA es incapaz de
    /// generar un diseño (no sabe)».
    NoSabe {
        /// Que no sabe, en sus palabras.
        razon: String,
        /// De cual de los cuatro sitios viene, tal como se escribe en el JSON
        /// (`no_entiendo_la_palabra`, `demasiado_grande`,
        /// `falta_una_pieza_en_helios`, `no_doy_mas`). Cadena y no enumerado
        /// para que un cliente viejo no se rompa si algun dia hay otro.
        porque: String,
        /// Que le haria falta para saber, en sus palabras.
        necesito: String,
    },
}

/// Where the socket lives: `$XDG_RUNTIME_DIR/helios.sock`, or `/tmp` when
/// there is no runtime directory (a session started by hand, which is how
/// Helios gets tried before it is a service).
pub fn ruta_socket() -> std::path::PathBuf {
    if let Ok(d) = std::env::var("HELIOS_SOCKET") {
        return d.into();
    }
    let base = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    std::path::Path::new(&base).join("helios.sock")
}

/// Read one line, bounded.
///
/// `BufRead::read_line` would grow without limit on a peer that never sends a
/// newline, which on the server side is a client that can exhaust its memory
/// by connecting. This stops at [`MAX_LINEA`].
pub fn leer_linea(r: &mut impl std::io::Read) -> std::io::Result<String> {
    let mut buf = Vec::new();
    let mut b = [0u8; 1];
    loop {
        match r.read(&mut b)? {
            0 => break,
            _ => {
                if b[0] == b'\n' {
                    break;
                }
                buf.push(b[0]);
                if buf.len() > MAX_LINEA {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "line longer than the protocol allows",
                    ));
                }
            }
        }
    }
    String::from_utf8(buf).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Write one object as a line.
pub fn escribir<T: Serialize>(w: &mut impl std::io::Write, v: &T) -> std::io::Result<()> {
    let s = serde_json::to_string(v)?;
    w.write_all(s.as_bytes())?;
    w.write_all(b"\n")?;
    w.flush()
}

#[cfg(test)]
#[path = "protocolo_tests.rs"]
mod tests;

impl Respuesta {
    /// Whether this is the answer, as opposed to news about it. A client reads
    /// lines until one of these, and only then stops.
    pub fn es_final(&self) -> bool {
        !matches!(self, Respuesta::Avance { .. } | Respuesta::Creciendo { .. })
    }
}
