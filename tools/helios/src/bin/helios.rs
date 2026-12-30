//! helios — Helios' Wayland client: the box you type a word into, and the
//! window the scene is drawn in.
//!
//! Bound to a key in labwc. It opens a box over the desktop, takes the
//! keyboard, and sends what is typed to `heliosd`, which composes a scene for
//! it. The scene then opens as a window of its own — a separate process, so a
//! scene can be closed or killed without touching the box, the server or any
//! other scene.
//!
//! Which window had the focus goes along with the word, as context for the
//! model. Nothing is read out of that window: only its title and its app id,
//! which is what wlr-foreign-toplevel-management already tells every panel on
//! the desktop.
//!
//! Usage:
//!   helios                     the box (what the key is bound to)
//!   helios --palabra PALABRA   compose that word and open its window
//!   helios --ventana FICHERO   draw a scene that is already in a file
//!   helios --dump SALIDA:WxH   render one frame to an ARGB8888 file and exit,
//!                              with --ventana or --palabra. No compositor
//!                              needed, which is how a scene is checked on a
//!                              machine with no screen.
//!   helios --instante SEGUNDOS which frame of the animation --dump renders
//!   helios --clic X,Y, --raton X,Y, --teclea TEXTO  use it before --dump
//!   helios --estado            what the server says
//!   helios --cache             the words the cache holds
//!   helios --olvidar PALABRA   forget one word, so the next ask composes anew
//!
//! Env: HELIOS_SOCKET, and the box also reads ECLIPSE_LOOK for its colours.

use std::io::Write;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use helios::escena::{color as color_de, Escena};
use helios::estado::Estado;
use helios::medidas::Medidas;
use helios::pintor;
use helios::protocolo::{escribir, leer_linea, ruta_socket, Peticion, Respuesta};
use helios::{cache, escena};
use lunarbar::draw::{Canvas, Rgb};
use lunarbar::fill_guard;
use lunarbar::i18n::{Key, Lang};
use lunarbar::keys::{
    key_char, BTN_LEFT, KEY_BACKSPACE_WL, KEY_ENTER_WL, KEY_ESC_WL, KEY_KPENTER_WL, KEY_TAB_WL,
};
use lunarbar::look::Look;
use lunarbar::proc::{map_shm_pool, pool_geometry};
use wayland_client::{
    protocol::{
        wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_region, wl_registry,
        wl_seat, wl_shm, wl_shm_pool, wl_surface,
    },
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
    zxdg_toplevel_decoration_v1::{self, ZxdgToplevelDecorationV1},
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

/// wlr-foreign-toplevel's `activated`: the window that has the focus.
const TOPLEVEL_STATE_ACTIVATED: u32 = 2;

/// The box: wide enough for a sentence, two rows tall.
const CAJA_W: u32 = 760;
const CAJA_H: u32 = 150;
/// The message under the field, in pixels of cap height, and how far apart its
/// lines sit.
const PISTA_PX: i32 = 12;
const PISTA_SALTO: i32 = 16;
/// Lines the message may take. Past this it is cut with an ellipsis: a box
/// that grew to half the screen for one failure would hide the desktop it is
/// telling you about.
const PISTA_LINEAS: usize = 5;
/// What a scene's window opens at when the scene asks for something absurd.
const VENTANA_MIN_W: i32 = 160;
const VENTANA_MIN_H: i32 = 120;
/// Floors for `--dump`, so a tiny ask still renders something to look at.
const MIN_DUMP_W: usize = 160;
const MIN_DUMP_H: usize = 120;

// ── colours ──────────────────────────────────────────────────────────────────

struct Paleta {
    scrim: Rgb,
    scrim_a: f32,
    panel: Rgb,
    campo: Rgb,
    texto: Rgb,
    tenue: Rgb,
    acento: Rgb,
    borde: Rgb,
}

/// Eclipse's own violet, the same the panel's menu uses.
const PAL_ECLIPSE: Paleta = Paleta {
    scrim: (0x04, 0x07, 0x0e),
    scrim_a: 0.45,
    panel: (0x0b, 0x12, 0x20),
    campo: (0x12, 0x21, 0x38),
    texto: (0xff, 0xff, 0xff),
    tenue: (0x6d, 0x7f, 0xa3),
    acento: (0x6e, 0xa8, 0xff),
    borde: (0x27, 0x5a, 0x9e),
};

/// `tecno`, the instrument-panel look: nearly black, signal cyan.
const PAL_TECNO: Paleta = Paleta {
    scrim: (0x03, 0x06, 0x0a),
    scrim_a: 0.45,
    panel: (0x08, 0x0e, 0x1a),
    campo: (0x0a, 0x14, 0x23),
    texto: (0xe6, 0xed, 0xf7),
    tenue: (0x5a, 0x74, 0x92),
    acento: (0x35, 0xd6, 0xe0),
    borde: (0x1d, 0x4a, 0x5e),
};

/// KDE Breeze Dark.
const PAL_KDE: Paleta = Paleta {
    scrim: (0x0d, 0x0f, 0x11),
    scrim_a: 0.45,
    panel: (0x2a, 0x2e, 0x32),
    campo: (0x1b, 0x1e, 0x20),
    texto: (0xfc, 0xfc, 0xfc),
    tenue: (0x7f, 0x8c, 0x8d),
    acento: (0x3d, 0xae, 0xe9),
    borde: (0x4d, 0x4d, 0x4d),
};

fn paleta() -> &'static Paleta {
    match Look::current() {
        Look::Kde => &PAL_KDE,
        Look::Tecno | Look::Corona => &PAL_TECNO,
        _ => &PAL_ECLIPSE,
    }
}

// ── talking to the server ────────────────────────────────────────────────────

/// Ask `heliosd` for a scene. Blocking: it is seconds the first time a word is
/// asked for, and nothing on the ones after.
///
/// `avance` is called for every piece of news the server sends before its
/// answer, which is how the box knows what percentage to show.
/// Lo que el servidor cuenta MIENTRAS compone, que no es la respuesta.
///
/// Dos cosas por el mismo sitio porque llegan por el mismo socket y en orden:
/// cuanto lleva, y **la escena de hasta ahora** cuando acaba de entrar una zona
/// (ver `Respuesta::Creciendo`).
pub enum Nueva<'a> {
    /// Porcentaje, fichas hechas y fichas que se esperan.
    Mide(u8, u32, u32),
    /// La escena de hasta ahora, la zona que acaba de entrar y cuantas hay.
    Crece(&'a str, u32, u32),
}

fn pedir(pet: &Peticion, cuenta: &mut dyn FnMut(Nueva)) -> Result<Respuesta, String> {
    let ruta = ruta_socket();
    let mut c = UnixStream::connect(&ruta).map_err(|e| {
        format!(
            "no Helios server on {} ({e}). Start it with «heliosd».",
            ruta.display()
        )
    })?;
    escribir(&mut c, pet).map_err(|e| format!("could not ask the server: {e}"))?;
    loop {
        let linea = leer_linea(&mut c).map_err(|e| format!("the server went quiet: {e}"))?;
        if linea.trim().is_empty() {
            return Err("the server closed without answering".into());
        }
        let r: Respuesta = serde_json::from_str(&linea)
            .map_err(|e| format!("the server answered something odd: {e}"))?;
        match &r {
            Respuesta::Avance {
                por_ciento,
                fichas,
                de,
                ..
            } => {
                cuenta(Nueva::Mide(*por_ciento, *fichas, *de));
                continue;
            }
            Respuesta::Creciendo { escena, parte, de } => {
                cuenta(Nueva::Crece(escena, *parte, *de));
                continue;
            }
            _ => {}
        }
        return Ok(r);
    }
}

/// Las banderas con las que una imagen viaja a otro proceso de Helios.
///
/// **Afinar una escena que salio de una foto sin la foto delante es afinar a
/// ciegas**: el modelo ve la escena y la frase, pero ya no aquello de lo que la
/// compuso, y lo mas facil entonces es devolver casi lo mismo. Lo conto Moebius
/// el 28-dic: «no se mejora con SUPER+'+', aparece siempre igual». Asi que la
/// ventana se acuerda de ellas y el cajetin del afinado las recibe otra vez.
pub fn banderas_de_imagenes(imagenes: &[String]) -> Vec<String> {
    imagenes
        .iter()
        .flat_map(|i| ["--imagen".to_string(), i.clone()])
        .collect()
}

/// Un «no se», dicho en el idioma de la sesion.
///
/// **Lleva el porque delante**, que es lo que pidio Moebius el 28-dic: cada uno
/// de los cuatro motivos se arregla de otra manera, asi que saber cual es, es
/// saber que hacer. La frase del modelo va detras, y lo que necesita al final,
/// que es lo mas concreto de las tres.
pub fn dicho_del_no_se(razon: &str, porque: &str, necesito: &str) -> String {
    let lang = Lang::current();
    let cual = match porque {
        "demasiado_grande" => Some(Key::helios_dont_know_big),
        "falta_una_pieza_en_helios" => Some(Key::helios_dont_know_piece),
        "no_doy_mas" => Some(Key::helios_dont_know_model),
        "no_entiendo_la_palabra" => Some(Key::helios_dont_know_word),
        // Un motivo que este Helios no conoce no se inventa: se calla y deja
        // hablar al modelo, que para eso manda su frase.
        _ => None,
    };
    let mut t = lang.s(Key::helios_dont_know).to_string();
    if let Some(k) = cual {
        t.push_str(" · ");
        t.push_str(lang.s(k));
    }
    if !razon.trim().is_empty() {
        t.push_str(": ");
        t.push_str(razon.trim());
    }
    if !necesito.trim().is_empty() {
        t.push_str(&format!(
            " · {}: {}",
            lang.s(Key::helios_dont_know_needs),
            necesito.trim()
        ));
    }
    t
}

/// Decir en pantalla que la ventana quedo guardada, o que no.
///
/// Por el **buzon de avisos** de Eclipse, que es un fichero por aviso en un
/// directorio (`lunarbar::hunter_notify`) y lo lee la barra: ni demonio, ni
/// protocolo, ni biblioteca de cliente. La ventana no tiene donde escribir un
/// mensaje —es la escena y nada mas—, y un atajo que no contesta nada es un
/// atajo del que nadie sabe si funciono.
pub fn aviso_de_guardado(nombre: &str, bien: bool) -> lunarbar::hunter_notify::Alert {
    let lang = Lang::current();
    lunarbar::hunter_notify::Alert {
        severity: if bien {
            lunarbar::hunter_notify::Severity::Info
        } else {
            lunarbar::hunter_notify::Severity::Warn
        },
        app: "Helios".into(),
        title: lang
            .s(if bien {
                Key::helios_saved
            } else {
                Key::helios_saved_failed
            })
            .to_string(),
        body: if bien {
            format!("{nombre} · {}", lang.s(Key::helios_saved_body))
        } else {
            nombre.to_string()
        },
        ..Default::default()
    }
}

/// La pregunta de pisar un fichero que ya esta, con sus dos botones.
///
/// **Con `reply`**, que es lo que hace que la barra escriba cual se pulso: sin
/// eso la pregunta se enseña y la respuesta no vuelve, y lo que Helios estaria
/// esperando no llegaria nunca.
pub fn aviso_de_permiso(de: &str) -> lunarbar::hunter_notify::Alert {
    let lang = Lang::current();
    lunarbar::hunter_notify::Alert {
        severity: lunarbar::hunter_notify::Severity::Warn,
        app: "Helios".into(),
        title: lang.s(Key::helios_overwrite).to_string(),
        body: de.to_string(),
        reply: true,
        timeout: Some(PERMISO_SEGUNDOS),
        actions: vec![
            lunarbar::hunter_notify::Action {
                id: "si".into(),
                label: lang.s(Key::helios_overwrite_yes).to_string(),
                run: None,
            },
            lunarbar::hunter_notify::Action {
                id: "no".into(),
                label: lang.s(Key::helios_overwrite_no).to_string(),
                run: None,
            },
        ],
        ..Default::default()
    }
}

/// Lo que se dice al guardar un fichero, o al no poder.
pub fn aviso_de_archivo(de: &str, bien: bool) -> lunarbar::hunter_notify::Alert {
    let lang = Lang::current();
    lunarbar::hunter_notify::Alert {
        severity: if bien {
            lunarbar::hunter_notify::Severity::Info
        } else {
            lunarbar::hunter_notify::Severity::Warn
        },
        app: "Helios".into(),
        title: lang
            .s(if bien {
                Key::helios_file_saved
            } else {
                Key::helios_file_failed
            })
            .to_string(),
        body: de.to_string(),
        ..Default::default()
    }
}

/// Lo que se dice al anclar una escena al escritorio, o al no poder.
///
/// **Y como se quita**, que es lo unico que lo dice: un widget no tiene teclado
/// ni barra de titulo, asi que no hay donde poner un «ciérrame».
pub fn aviso_del_widget(titulo: &str, bien: bool) -> lunarbar::hunter_notify::Alert {
    let lang = Lang::current();
    lunarbar::hunter_notify::Alert {
        severity: if bien {
            lunarbar::hunter_notify::Severity::Info
        } else {
            lunarbar::hunter_notify::Severity::Warn
        },
        app: "Helios".into(),
        title: lang
            .s(if bien {
                Key::helios_anchored
            } else {
                Key::helios_anchored_failed
            })
            .to_string(),
        body: if bien {
            format!("{titulo} — {}", lang.s(Key::helios_anchored_body))
        } else {
            titulo.to_string()
        },
        ..Default::default()
    }
}

fn avisa_del_widget(titulo: &str, bien: bool) {
    let _ = lunarbar::hunter_notify::post(
        std::path::Path::new(lunarbar::hunter_notify::SPOOL),
        &aviso_del_widget(titulo, bien),
    );
}

fn avisa_de_archivo(de: &str, bien: bool) {
    let _ = lunarbar::hunter_notify::post(
        std::path::Path::new(lunarbar::hunter_notify::SPOOL),
        &aviso_de_archivo(de, bien),
    );
}

fn avisa(nombre: &str, bien: bool) {
    let _ = lunarbar::hunter_notify::post(
        std::path::Path::new(lunarbar::hunter_notify::SPOOL),
        &aviso_de_guardado(nombre, bien),
    );
}

/// The scene for a word, from the server.
/// Lo que el cliente le pide al servidor, en una pieza.
///
/// Un struct y no siete parametros sueltos, por lo mismo que
/// [`helios::ollama::Encargo`]: la lista crecio con el foco, con la escena que
/// se afina, con las imagenes y con el elemento señalado, y siete valores
/// seguidos en una llamada son siete sitios donde poner uno en el hueco de
/// otro sin que el compilador diga nada.
#[derive(Clone, Debug, Default)]
struct Pide {
    /// La cadena entera de pasos, que es lo que el servidor cachea.
    palabra: String,
    /// La ventana que tenia el foco: su titulo y su app id.
    titulo: String,
    app: String,
    /// Saltarse la cache y componer otra vez.
    de_nuevo: bool,
    /// La escena que hay que cambiar, o vacio para componer de cero.
    sobre: String,
    /// **El elemento señalado**, cuando lo que se pide es cambiar solo ese.
    retoca: Option<u32>,
    /// Las imagenes que el modelo tiene que mirar, por su ruta.
    imagenes: Vec<String>,
}

fn escena_de_palabra(p: &Pide, cuenta: &mut dyn FnMut(Nueva)) -> Result<String, String> {
    let pet = Peticion::Escena {
        palabra: p.palabra.clone(),
        foco_titulo: p.titulo.clone(),
        foco_app: p.app.clone(),
        de_nuevo: p.de_nuevo,
        sobre: p.sobre.clone(),
        retoca: p.retoca,
        imagenes: p.imagenes.clone(),
    };
    match pedir(&pet, cuenta)? {
        Respuesta::Escena { escena, .. } => Ok(escena),
        Respuesta::Error { error } => Err(error),
        // **No ha fallado nada: el modelo ha dicho que no sabe.** Se enseña en
        // el idioma de la sesion, con lo que dijo detras, porque lo que hay que
        // hacer con un «no se» es otra cosa que con un fallo.
        Respuesta::NoSabe {
            razon,
            porque,
            necesito,
        } => Err(dicho_del_no_se(&razon, &porque, &necesito)),
        Respuesta::Estado { .. } => Err("the server answered a status to a scene request".into()),
        Respuesta::Avance { .. } | Respuesta::Creciendo { .. } => {
            unreachable!("news is not an answer")
        }
    }
}

// ── the command line ─────────────────────────────────────────────────────────

fn ayuda() {
    eprintln!(
        "usage: helios [--palabra PALABRA | --ventana FICHERO]\n\
                       [--dump SALIDA[:WxH]] [--instante SEGUNDOS]\n\
                       [--clic X,Y] [--raton X,Y] [--teclea TEXTO]\n\
                       [--widget RINCON] [--para PROGRAMA]\n\
                       [--estado | --cache | --olvidar PALABRA | --gpu]\n\
         \n\
         With no argument it opens the box: type a word and its window appears."
    );
}

/// `--gpu`: what wgpu can see on this machine, and what Helios would do with
/// it.
///
/// It is a question only the machine with the card can answer, and asking for
/// a photograph of `vulkaninfo` is a round trip. This is one command on the
/// machine that matters.
#[cfg(feature = "gpu")]
fn gpu() {
    print!("{}", helios::gpu::informe());
}

/// The same, in a build without the GPU painter.
#[cfg(not(feature = "gpu"))]
fn gpu() {
    println!(
        "This helios was built without the GPU painter, so it draws with\n\
         tiny-skia on the CPU and asks nothing of Vulkan.\n\
         The image builds the one it installs with it; a hand build gets it\n\
         with «cargo build --release --bin helios --features gpu», and WITHOUT\n\
         «--target x86_64-unknown-linux-musl», because a static musl binary\n\
         cannot load Vulkan at all."
    );
}

/// With the GPU painter in, Helios' Wayland stack is libwayland, loaded at
/// run time. Say so plainly if it is not there.
///
/// `wayland-sys` loads it on first use and PANICS if it cannot, and
/// `panic = "abort"` turns that into a dead window with a one-line message
/// nobody can act on. One `dlopen` here turns it into a sentence that says
/// what to install -- and it costs nothing, because the library is about to
/// be loaded anyway.
#[cfg(feature = "gpu")]
fn hay_libwayland() -> bool {
    // SAFETY: a literal, NUL-terminated name and a flag dlopen defines.
    let h = unsafe { libc::dlopen(c"libwayland-client.so.0".as_ptr(), libc::RTLD_LAZY) };
    !h.is_null()
}

/// Si esta tecla es el «+» o el «−» de afinar la escena.
///
/// **La distribucion decide donde esta el `+`**, y aqui no hay keymap: el
/// cliente recibe codigos de evdev crudos. En US el `+` es shift sobre
/// `KEY_EQUAL` (13) y en ES es `KEY_RIGHTBRACE` (27), a la derecha de la `P`;
/// el `-` es `KEY_MINUS` (12) en US y `KEY_SLASH` (53) en ES. **Los del
/// teclado numerico (78 y 74) son los mismos en todas**, asi que son el camino
/// seguro y los otros, la comodidad.
///
/// Se aceptan todos a la vez: en la distribucion en la que un codigo no es el
/// `+`, la tecla que lo lleva es un corchete o una comilla, y Super con ella no
/// significa nada en Helios.
pub fn afina_o_deshace(code: u32) -> Option<i8> {
    match code {
        78 | 13 | 27 => Some(1),
        74 | 12 | 53 => Some(-1),
        _ => None,
    }
}

/// Los pasos de una escena, como viajan: «calculadora | con teclas grandes».
///
/// Es la clave de la cache, asi que **deshacer el ultimo paso es leer la
/// entrada de la cadena de antes**, no volver a componer.
pub const SEPARADOR: &str = " | ";

/// El bit del Super en `mods_depressed`, que es la mascara de xkb: Shift 1,
/// Caps 2, Control 4, Alt 8, **Mod4 (el logo) 64**.
pub const MOD_LOGO: u32 = 64;

/// El bit del Control en esa misma mascara.
pub const MOD_CTRL: u32 = 4;

/// La `V`, que en US y en ES esta en la misma tecla fisica, asi que Ctrl+V es
/// Ctrl+V en las dos. (Lo que cambia de una distribucion a otra son los signos
/// y los acentos, no las letras de la fila de abajo.)
pub const KEY_V_WL: u32 = 47;

/// La `S` de guardar, en la misma tecla fisica en US y en ES, como la `V`.
/// **Super+S guarda la ventana como programa del menu**, que es lo segundo que
/// pidio Moebius el 28-dic.
pub const KEY_S_WL: u32 = 31;

/// La `A` de **anclar**: `Super+A` clava esta escena en el escritorio como
/// widget. En US y en ES esta en la misma tecla fisica, como la `S` y la `V`.
pub const KEY_A_WL: u32 = 30;

/// Segundos que la pregunta de pisar un fichero se queda en pantalla.
pub const PERMISO_SEGUNDOS: u32 = 30;

/// Los pasos dados mas lo que se acaba de escribir, como UNA palabra.
///
/// Es lo que viaja al servidor y lo que da la clave de la cache, asi que el
/// mismo diseño pedido en los mismos pasos cae siempre en la misma entrada.
pub fn cadena_de(pasos: &[String], ahora: &str) -> String {
    let mut todo: Vec<String> = pasos
        .iter()
        .filter(|p| !p.trim().is_empty())
        .cloned()
        .collect();
    let ahora = ahora.trim();
    if !ahora.is_empty() {
        todo.push(ahora.to_string());
    }
    todo.join(SEPARADOR)
}

/// Los pasos que hay en una cadena: lo contrario de [`cadena_de`].
pub fn pasos_de(cadena: &str) -> Vec<String> {
    cadena
        .split('|')
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// Donde deja el cajetin la cadena de una escena afinada, al lado de ella.
///
/// **La frase la sabe el cajetin y la necesita la ventana**: es el paso que se
/// acaba de dar, y sin el no hay nada que deshacer, lo que se guarda como
/// programa es la escena de antes, y la afinada siguiente se cachea con el
/// nombre de otra.
pub fn fichero_de_pasos(salida: &std::path::Path) -> std::path::PathBuf {
    salida.with_extension("pasos")
}

/// Una escena que esta creciendo mide lo que diga su plano, no lo que ocupe la
/// zona que ha llegado.
///
/// Leer una escena ajusta el lienzo a lo dibujado, que es lo que se quiere con
/// una entera; con la primera zona de ocho, la ventana nacia del tamaño de esa
/// zona y las otras siete se pintaban encogidas dentro.
pub fn con_el_lienzo_del_plano(es: &mut Escena, json: &str) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return;
    };
    let lado = |k: &str| {
        v.get(k)
            .and_then(|n| n.as_u64())
            .map(|n| n.min(u64::from(helios::escena::MAX_LADO)) as u32)
            .unwrap_or(0)
    };
    es.ancho = es.ancho.max(lado("ancho"));
    es.alto = es.alto.max(lado("alto"));
}

/// Lo que queda al deshacer el ultimo paso, si queda algo.
///
/// Con un solo paso no hay nada que deshacer: lo de antes era ninguna escena,
/// y una ventana vacia no es volver atras.
pub fn un_paso_menos(pasos: &[String]) -> Option<String> {
    if pasos.len() < 2 {
        return None;
    }
    Some(pasos[..pasos.len() - 1].join(SEPARADOR))
}

fn main() {
    #[cfg(feature = "gpu")]
    if !hay_libwayland() {
        eprintln!(
            "helios: libwayland-client.so.0 is not on this machine, and the build with the\n\
             GPU painter needs it (Vulkan wants the real wl_display that only libwayland\n\
             hands out). Install it, or use a helios built without «--features gpu»,\n\
             which talks Wayland in pure Rust and paints on the CPU."
        );
        std::process::exit(1);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut palabra: Option<String> = None;
    let mut fichero: Option<String> = None;
    let mut volcado: Option<String> = None;
    let mut instante = 0.0f32;
    let mut gestos: Vec<(String, String)> = Vec::new();
    let mut creciendo = false;
    let mut de_paso = false;
    let mut de_nuevo = false;
    let mut sobre: Option<String> = None;
    let mut salida: Option<String> = None;
    let mut retoca: Option<u32> = None;
    let mut widget: Option<helios::widget::Rincon> = None;
    let mut pasos: Vec<String> = Vec::new();
    let mut imagenes: Vec<String> = Vec::new();
    let mut para: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let mut valor = || {
            i += 1;
            args.get(i).cloned().unwrap_or_default()
        };
        match a {
            "--palabra" => palabra = Some(valor()),
            "--ventana" => fichero = Some(valor()),
            "--dump" => volcado = Some(valor()),
            "--instante" => instante = valor().parse().unwrap_or(0.0),
            "--clic" | "--raton" | "--teclea" => gestos.push((a.to_string(), valor())),
            // La ventana nace con la primera zona y sigue mirando su fichero:
            // ver `Caja::crece`.
            "--creciendo" => creciendo = true,
            // Un fichero que otro Helios dejo solo para pasar la escena: se
            // borra en cuanto se lee, o `/tmp` guarda uno por ventana abierta.
            "--de-paso" => de_paso = true,
            "--de-nuevo" => de_nuevo = true,
            // Afinar: la escena de partida, donde dejar la nueva, y los pasos
            // que ya se dieron (que son la clave de la cache).
            // Imagenes que el modelo tiene que mirar, una por bandera.
            "--imagen" => imagenes.push(valor()),
            // **Anclar la escena al escritorio** en vez de abrirla como
            // ventana, en el rincon que se diga: ver `helios::widget`.
            "--widget" => widget = Some(helios::widget::Rincon::de(&valor())),
            // **El cajetin para hablarle a otro programa**: `helios::encargo`.
            "--para" => para = Some(valor()),
            "--sobre" => sobre = Some(valor()),
            // **El elemento señalado**: solo ese cambia. Lo pone la ventana
            // cuando se ha pinchado uno con Ctrl.
            "--retoca" => retoca = valor().parse().ok(),
            "--salida" => salida = Some(valor()),
            "--pasos" => pasos = pasos_de(&valor()),
            // **Quitar los widgets anclados.** Es lo unico que puede: un
            // widget no tiene teclado ni barra de titulo.
            "--quitar-widgets" => return quitar_widgets(),
            "--widgets" => return listar_widgets(),
            "--estado" => return estado(),
            "--cache" => return listar_cache(),
            "--gpu" => return gpu(),
            "--olvidar" => {
                let p = valor();
                let ok = cache::olvidar(&p);
                println!("{}", if ok { "forgotten" } else { "it was not cached" });
                return;
            }
            "--help" | "-h" => return ayuda(),
            otro => {
                eprintln!("helios: I do not know «{otro}»");
                ayuda();
                std::process::exit(2);
            }
        }
        i += 1;
    }

    // Where the scene comes from: a file, a word, or the box.
    let json = match (&fichero, &palabra) {
        (Some(f), _) => match std::fs::read_to_string(f) {
            Ok(s) => {
                if de_paso {
                    let _ = std::fs::remove_file(f);
                }
                Some(s)
            }
            Err(e) => {
                eprintln!("helios: cannot read {f}: {e}");
                std::process::exit(1);
            }
        },
        (None, Some(p)) => {
            // **La palabra SON los pasos** de la ventana que se va a abrir. Sin
            // esto, una ventana pedida por su palabra no recordaba nada, y
            // afinarla empezaba una cadena nueva en vez de seguir la suya.
            if pasos.is_empty() {
                pasos = pasos_de(p);
            }
            let pide = Pide {
                palabra: p.clone(),
                de_nuevo,
                imagenes: imagenes.clone(),
                ..Pide::default()
            };
            match escena_de_palabra(&pide, &mut |n| match n {
                // On the command line there is no box to draw in, so the
                // percentage goes where everything else does.
                Nueva::Mide(pc, f, de) => {
                    eprintln!("helios: composing {pc}% ({f} of about {de} tokens)")
                }
                Nueva::Crece(_, parte, de) => {
                    eprintln!("helios: zone {parte} of {de} is in")
                }
            }) {
                Ok(s) => Some(s),
                Err(e) => {
                    eprintln!("helios: {e}");
                    std::process::exit(1);
                }
            }
        }
        (None, None) => None,
    };

    if let Some(j) = json {
        // Tolerant here too: the client reads scenes straight from a file
        // (`--ventana`, and what the box writes), and a scene the server
        // salvaged must draw the same in the window as it did in a dump.
        let es = match Escena::leer_tolerante(&j) {
            Ok((mut e, arreglos)) => {
                for a in &arreglos {
                    eprintln!("helios: {a}");
                }
                if creciendo {
                    con_el_lienzo_del_plano(&mut e, &j);
                }
                e
            }
            Err(e) => {
                eprintln!("helios: that is not a scene Helios can draw: {e}");
                std::process::exit(1);
            }
        };
        if let Some(v) = volcado {
            return volcar(&es, Escena::arbol(&j).as_ref(), &v, instante, &gestos);
        }
        // `--salida` es «dame la escena y no abras nada»: es como una ventana
        // pide la suya afinada, sin que aparezca una segunda ventana.
        if let Some(f) = salida {
            if let Err(e) = std::fs::write(&f, &j) {
                eprintln!("helios: cannot write {f}: {e}");
                std::process::exit(1);
            }
            return;
        }
        return ventana(
            es,
            pasos,
            j,
            imagenes,
            creciendo.then(|| fichero.clone()).flatten(),
            widget,
        );
    }
    if volcado.is_some() {
        eprintln!("helios: --dump needs --ventana or --palabra");
        std::process::exit(2);
    }
    let base = match sobre {
        Some(f) => match std::fs::read_to_string(&f) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("helios: cannot read {f}: {e}");
                std::process::exit(1);
            }
        },
        None => String::new(),
    };
    // Un retoque sin escena de partida no apunta a nada.
    let retoca = retoca.filter(|_| !base.trim().is_empty());
    caja(base, pasos, salida, imagenes, retoca, para);
}

/// `--widgets`: lo que hay anclado al escritorio ahora mismo.
fn listar_widgets() {
    let puestos = helios::widget::puestos();
    if puestos.is_empty() {
        println!("nothing is anchored to the desktop");
        return;
    }
    for (pid, rincon, titulo) in puestos {
        println!("{pid}\t{rincon}\t{titulo}");
    }
}

/// `--quitar-widgets`: quitarlos todos.
///
/// **Un `SIGTERM`, no un `SIGKILL`**: el widget borra su marca al salir, y uno
/// matado a lo bruto deja la suya, que luego hay que limpiar de otra manera.
fn quitar_widgets() {
    let puestos = helios::widget::puestos();
    if puestos.is_empty() {
        println!("nothing is anchored to the desktop");
        return;
    }
    let mut n = 0;
    for (pid, _, titulo) in &puestos {
        if unsafe { libc::kill(*pid as libc::pid_t, libc::SIGTERM) } == 0 {
            println!("removed: {titulo}");
            n += 1;
        } else {
            eprintln!("helios: widget {pid} would not go away");
        }
    }
    println!("{n} of {} removed", puestos.len());
}

fn estado() {
    match pedir(&Peticion::Estado, &mut |_| {}) {
        Ok(Respuesta::Estado {
            modelo,
            modelo_listo,
            cola,
            en_cache,
        }) => {
            println!("model: {modelo}");
            println!("loaded: {}", if modelo_listo { "yes" } else { "not yet" });
            println!("queue: {cola}");
            println!("words cached: {en_cache}");
        }
        Ok(Respuesta::Error { error }) => {
            eprintln!("helios: {error}");
            std::process::exit(1);
        }
        Ok(_) => eprintln!("helios: the server answered something unexpected"),
        Err(e) => {
            eprintln!("helios: {e}");
            std::process::exit(1);
        }
    }
}

fn listar_cache() {
    let p = cache::palabras();
    if p.is_empty() {
        println!("nothing cached yet");
    }
    for w in p {
        println!("{w}");
    }
}

/// `--dump SALIDA[:WxH]`: one frame, to a raw ARGB8888 file.
///
/// The scene's own size by default, because a scene checked at another size is
/// not the scene that was composed.
fn volcar(
    es: &Escena,
    arbol: Option<&Escena>,
    arg: &str,
    instante: f32,
    gestos: &[(String, String)],
) {
    let (ruta, w, h) = partir_volcado(arg, es.ancho as usize, es.alto as usize);
    // Como la ventana a ese tamaño, no la escena en la esquina de un lienzo.
    let es = &a_medida(es, arbol, w as u32, h as u32);
    if fill_guard::check_buffer(w, h).is_err() {
        eprintln!("helios: {w}x{h} is more than one frame may be");
        std::process::exit(1);
    }
    let Some(mut cv) = Canvas::try_new(w, h) else {
        eprintln!("helios: cannot allocate {w}x{h}");
        std::process::exit(1);
    };
    let mut m = Medidas::new(600);
    // `--instante` is which frame of the animation to look at. The scene is
    // run forward to there at 60 Hz, so the clock every animation is a
    // function of is where it was asked for and a graph has the history the
    // window would have had — rather than a flat line at frame zero.
    m.simular(instante, 60.0);
    let mut est = Estado::nueva(es);
    est.lee_los_archivos();
    // Usar la ventana antes de mirarla: es como se ve un control pulsado, o una
    // lista con cosas, en una maquina sin escritorio.
    #[cfg(feature = "lunui")]
    let mandos = ventana_mandos::capa_de_un_volcado(es, &mut est, &m, gestos);
    let gestos = if est.son_de_lunui() { &[] } else { gestos };
    for (que, valor) in gestos {
        if que == "--teclea" {
            est.teclea(es, helios::estado::Tecleo::Letras(valor));
            continue;
        }
        let punto = ventana_mandos::punto_de(valor);
        est.apunta(es, punto);
        let (Some((x, y)), "--clic") = (punto, que.as_str()) else {
            continue;
        };
        if let Some(el) = helios::estado::pulsado(es, &est, x, y) {
            if el.accion().is_some() {
                est.pulsa(el);
            } else {
                est.toca(el, x, y);
            }
        }
    }
    est.anima(es, 0.0);
    while est.en_marcha() {
        est.anima(es, 1.0);
    }
    pintor::pintar(&mut cv, es, &m, &est);
    let mut buf = vec![0u8; w * h * 4];
    if !cv.blit_argb(&mut buf) {
        eprintln!("helios: the frame did not fit its buffer");
        std::process::exit(1);
    }
    #[cfg(feature = "lunui")]
    if let Some(c) = &mandos {
        c.pega(&mut buf, w);
    }
    match std::fs::File::create(&ruta).and_then(|mut f| f.write_all(&buf)) {
        Ok(()) => eprintln!("helios: {w}x{h} ARGB8888 written to {ruta}"),
        Err(e) => {
            eprintln!("helios: cannot write {ruta}: {e}");
            std::process::exit(1);
        }
    }
}

/// Split `--dump PATH[:WxH]`, defaulting to the scene's own size.
///
/// The size is the last `:` segment ONLY when it is digits, `x`, digits — so a
/// path with a colon in it is still a path.
pub fn partir_volcado(arg: &str, w0: usize, h0: usize) -> (String, usize, usize) {
    if let Some((ruta, tam)) = arg.rsplit_once(':') {
        if let Some((a, b)) = tam.split_once('x') {
            if !a.is_empty()
                && !b.is_empty()
                && a.bytes().all(|c| c.is_ascii_digit())
                && b.bytes().all(|c| c.is_ascii_digit())
            {
                let w = a.parse::<usize>().unwrap_or(w0).max(MIN_DUMP_W);
                let h = b.parse::<usize>().unwrap_or(h0).max(MIN_DUMP_H);
                return (ruta.to_string(), w, h);
            }
        }
    }
    (arg.to_string(), w0.max(MIN_DUMP_W), h0.max(MIN_DUMP_H))
}

// ── the box ──────────────────────────────────────────────────────────────────

/// `texto` cut into lines of at most `celdas` characters, at most `max` of
/// them.
///
/// The face is monospaced, so a line fits if it has few enough characters and
/// there is no measuring to do. Breaking is on whitespace where there is any
/// and mid-word where there is not: what this wraps are failures from ollama,
/// which carry paths, JSON and model names with no spaces in them at all, and
/// a word longer than the box has to break somewhere or it is not shown.
///
/// It exists because the first version drew the failure as ONE line and the
/// box clipped it at its right edge -- so the part that says what went wrong
/// ran off the screen, which is the part worth reading.
/// Donde va el cursor del cajetin.
///
/// **`text_px` devuelve el ANCHO de lo pintado, no la x del final.** Usarlo
/// como x dejaba el cursor metido dentro del texto, corrido hacia atras
/// justo el margen del campo: en su foto del 27-dic, «palab|ra».
///
/// Y con el campo vacio lo pintado es el texto de AYUDA, que no es lo
/// escrito: ahi el cursor va al principio, que es donde va a caer la primera
/// letra.
pub fn caret_x(texto_x: i32, ancho: i32, vacio: bool) -> i32 {
    if vacio {
        texto_x
    } else {
        texto_x + ancho
    }
}

pub fn en_lineas(texto: &str, celdas: usize, max: usize) -> Vec<String> {
    let celdas = celdas.max(1);
    let mut lineas: Vec<String> = Vec::new();
    let mut actual = String::new();
    for palabra in texto.split_whitespace() {
        let mut palabra = palabra;
        loop {
            let libre = celdas - actual.chars().count();
            let hueco = usize::from(!actual.is_empty());
            if palabra.chars().count() + hueco <= libre {
                if hueco == 1 {
                    actual.push(' ');
                }
                actual.push_str(palabra);
                break;
            }
            if !actual.is_empty() {
                lineas.push(std::mem::take(&mut actual));
                continue;
            }
            // A single word longer than the line: cut it where the line ends.
            let corte = palabra
                .char_indices()
                .nth(celdas)
                .map(|(i, _)| i)
                .unwrap_or(palabra.len());
            lineas.push(palabra[..corte].to_string());
            palabra = &palabra[corte..];
            if palabra.is_empty() {
                break;
            }
        }
    }
    if !actual.is_empty() {
        lineas.push(actual);
    }
    if lineas.len() > max {
        lineas.truncate(max);
        if let Some(ultima) = lineas.last_mut() {
            // The ellipsis replaces the end of the line rather than being
            // added to it, which would be three characters past the box.
            while ultima.chars().count() + 3 > celdas {
                ultima.pop();
            }
            ultima.push_str("...");
        }
    }
    lineas
}

/// What the thread that asks the server sends back: how it is going, and then
/// how it ended.
enum Noticia {
    /// The percentage to show.
    Avance(u8),
    /// **Una zona mas, con la escena de hasta ahora**: la ventana se abre con
    /// la primera y se repinta con cada una de las siguientes.
    Crece(String, u32, u32),
    Fin(Result<String, String>),
}

/// Si la lectura del socket deja seguir.
///
/// **«Todavia no hay nada» no es un compositor que se fue**: `poll` puede
/// despertar con un mensaje a medias o que ya se llevo otro, y tomar eso por el
/// final cerraba la ventana sola.
fn leido(r: Result<usize, wayland_client::backend::WaylandError>) -> bool {
    match r {
        Ok(_) => true,
        Err(wayland_client::backend::WaylandError::Io(e)) => matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
        ),
        Err(_) => false,
    }
}

/// Escribir una escena que otro proceso esta mirando: al lado y renombrada, o
/// la ventana puede leer media.
fn de_una_vez(f: &std::path::Path, json: &str) -> std::io::Result<()> {
    let nuevo = f.with_extension("nuevo");
    std::fs::write(&nuevo, json)?;
    std::fs::rename(&nuevo, f)
}

/// What the box is doing.
#[derive(PartialEq)]
enum Fase {
    /// Waiting for a word.
    Escribiendo,
    /// Sent, and waiting for the server.
    /// Composing: when it started, and the last percentage the server sent
    /// (`None` until the first one arrives, which is a moment of its own --
    /// the model may still be loading).
    Componiendo(Instant, Option<u8>),
    /// It came back with this, and the box says so until Esc.
    Fallo(String),
    /// Otro programa pregunta algo, y espera un si o un no.
    Pregunta(String),
    /// Otro programa ha acabado bien. Se puede leer hasta esa hora.
    Dicho(Instant),
}

#[path = "../caja_encargo.rs"]
mod caja_encargo;

struct Caja {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    capa: Option<ZwlrLayerShellV1>,
    seat: Option<wl_seat::WlSeat>,
    teclado: Option<wl_keyboard::WlKeyboard>,
    gestor_top: Option<ZwlrForeignToplevelManagerV1>,
    superficie: Option<wl_surface::WlSurface>,
    capa_sup: Option<ZwlrLayerSurfaceV1>,
    buffer: Option<wl_buffer::WlBuffer>,
    map: *mut u8,
    len: usize,
    w: u32,
    h: u32,
    escala: u32,
    /// The windows the compositor knows about: handle, title, app id, focused.
    tops: Vec<(ZwlrForeignToplevelHandleV1, String, String, bool)>,
    texto: String,
    /// La escena que hay que cambiar, cuando se esta AFINANDO una que ya hay.
    sobre: String,
    /// **El elemento señalado en esa escena**, cuando lo que se pide es cambiar
    /// solo ese. Lo pidio Moebius el 28-dic: arreglar señalando.
    retoca: Option<u32>,
    /// Las palabras que ya se le dijeron, en orden.
    pasos: Vec<String>,
    /// Las imagenes que el modelo va a mirar, por su ruta. **Lo pidio Moebius
    /// el 27-dic**: «que se puedan enviar imagenes a helios».
    imagenes: Vec<String>,
    /// Si el Control esta pulsado, que es lo que hace de Ctrl+V una pegada y
    /// no una «v» escrita.
    control: bool,
    /// Donde dejar la escena en vez de abrir una ventana: asi la ventana que
    /// pidio afinarse recoge la suya y no aparece una segunda.
    salida: Option<String>,
    fase: Fase,
    /// El fichero por el que la ventana de esta composicion va creciendo, una
    /// vez abierta con su primera zona.
    creciendo: Option<(std::path::PathBuf, std::process::Child)>,
    /// Cuantas ventanas ha abierto este cajetin, para que cada una tenga su
    /// fichero: tras un «no se» a medias se puede pedir otra cosa.
    abiertas: u32,
    /// Where the answer arrives, while the box keeps drawing.
    respuesta: Option<std::sync::mpsc::Receiver<Noticia>>,
    /// Para quien es lo escrito, cuando no es para Helios.
    para: Option<caja_encargo::Para>,
    /// Lo que escribe cada tecla con el teclado que tenga puesto.
    letras: Option<helios::teclado::Teclado>,
    lang: Lang,
    hecho: bool,
}

impl Caja {
    /// The title and app id of the window that had the focus. Empty when
    /// nothing is focused or the compositor does not offer the protocol, which
    /// is a word asked for with no context and not an error.
    fn foco(&self) -> (String, String) {
        self.tops
            .iter()
            .find(|(_, _, _, act)| *act)
            .map(|(_, t, a, _)| (t.clone(), a.clone()))
            .unwrap_or_default()
    }

    fn trabajando(&self) -> Key {
        match self.para {
            Some(_) => Key::helios_ask_working,
            None => Key::helios_composing,
        }
    }

    /// The line under the field: what to do, how long it is taking, or why
    /// nothing was drawn.
    fn pista(&self) -> String {
        match &self.fase {
            Fase::Escribiendo => {
                let que = if self.para.is_some() {
                    Key::helios_ask_hint
                } else if self.afinando() {
                    Key::helios_tune_hint
                } else {
                    Key::helios_hint
                };
                match self.dice_las_imagenes() {
                    Some(i) => format!("{i} · {}", self.lang.s(que)),
                    None => self.lang.s(que).to_string(),
                }
            }
            Fase::Componiendo(t, pc) => match pc {
                // The percentage is what Moebius asked for; the seconds stay
                // beside it, because a percentage alone does not say whether
                // anything is moving.
                Some(pc) => format!(
                    "{} {pc} % · {:.0} s",
                    self.lang.s(self.trabajando()),
                    t.elapsed().as_secs_f32()
                ),
                None => format!(
                    "{} {:.0} s",
                    self.lang.s(self.trabajando()),
                    t.elapsed().as_secs_f32()
                ),
            },
            Fase::Fallo(e) => e.clone(),
            Fase::Pregunta(p) => format!("{p}\n{}", self.lang.s(Key::helios_ask_yes_no)),
            Fase::Dicho(_) => String::new(),
        }
    }

    /// **Ctrl+V: la ultima imagen copiada se adjunta.**
    ///
    /// Lo que se pega es el FICHERO, no los pixeles: la ruta viaja al servidor
    /// y es el quien la lee. Si no hay ninguna copiada se dice, porque una
    /// tecla que no hace nada visible parece una tecla rota.
    fn pega(&mut self) {
        self.adjunta(helios::imagen::del_portapapeles());
    }

    /// Adjuntar esa imagen, o decir que no hay ninguna.
    ///
    /// Aparte de `pega` para que se pueda comprobar sin un portapapeles: lo que
    /// hay copiado es del escritorio, y un test que lo cambiara estaria
    /// tocando el entorno de los demas.
    fn adjunta(&mut self, cual: Option<std::path::PathBuf>) {
        if self.imagenes.len() >= helios::protocolo::MAX_IMAGENES {
            return;
        }
        match cual {
            Some(p) => {
                self.imagenes.push(p.display().to_string());
                self.fase = Fase::Escribiendo;
            }
            None => self.fase = Fase::Fallo(self.lang.s(Key::helios_no_pic).to_string()),
        }
    }

    /// Lo que el cajetin dice de las imagenes que lleva, delante de la pista.
    fn dice_las_imagenes(&self) -> Option<String> {
        match self.imagenes.len() {
            0 => None,
            1 => Some(self.lang.s(Key::helios_one_pic).to_string()),
            n => Some(self.lang.s(Key::helios_pics).replace("{}", &n.to_string())),
        }
    }

    /// Si este cajetin esta cambiando una escena que ya hay, no haciendo una.
    fn afinando(&self) -> bool {
        !self.sobre.trim().is_empty()
    }

    /// Todo lo que este cajetin enseña, en una cadena: si no cambia, el cuadro
    /// que hay en pantalla sigue siendo el bueno.
    fn firma(&self) -> String {
        format!(
            "{}x{}@{} {} {}\n{}",
            self.w,
            self.h,
            self.escala,
            self.fase == Fase::Escribiendo,
            self.texto,
            self.renglones().join("\n")
        )
    }

    /// Characters of the message that fit across the box, at `PISTA_PX`.
    fn celdas(&self) -> usize {
        let util = (self.w as i32 - 24).max(1);
        (util / Canvas::px_advance(PISTA_PX).max(1)).max(8) as usize
    }

    /// How tall the box has to be for the message it is showing.
    ///
    /// A failure from ollama is a paragraph, not a word: the box grows to fit
    /// it and shrinks back when the next word is typed, rather than clipping
    /// it at one line.
    fn alto_que_quiere(&self) -> u32 {
        let lineas = self.renglones().len().max(1);
        CAJA_H + (lineas.saturating_sub(1) as u32) * PISTA_SALTO as u32
    }

    /// Ask the compositor for the height the message needs, if it changed.
    fn ajusta_alto(&mut self) {
        let quiere = self.alto_que_quiere();
        if quiere == self.h {
            return;
        }
        let (Some(cs), Some(sup)) = (self.capa_sup.clone(), self.superficie.clone()) else {
            return;
        };
        cs.set_size(self.w, quiere);
        sup.commit();
    }

    fn pintar(&mut self) {
        let (Some(sup), Some(buf)) = (self.superficie.clone(), self.buffer.clone()) else {
            return;
        };
        if self.map.is_null() {
            return;
        }
        let (w, h) = (
            (self.w * self.escala) as usize,
            (self.h * self.escala) as usize,
        );
        let Some(mut cv) = Canvas::try_new(w, h) else {
            return;
        };
        let p = paleta();
        cv.set_square(matches!(Look::current(), Look::Tecno));
        self.dibujar(&mut cv, p);
        // SAFETY: `map` is the `len` bytes mapped for this surface's buffer.
        let datos = unsafe { std::slice::from_raw_parts_mut(self.map, self.len) };
        if cv.blit_argb(datos) {
            sup.attach(Some(&buf), 0, 0);
            sup.damage_buffer(0, 0, w as i32, h as i32);
            sup.commit();
        }
    }

    fn dibujar(&self, cv: &mut Canvas, p: &Paleta) {
        let s = self.escala as i32;
        let (w, h) = ((self.w as i32) * s, (self.h as i32) * s);
        cv.clear(p.scrim);
        cv.fill_rect_a(0, 0, w, h, p.scrim, p.scrim_a);
        let pad = 12 * s;
        cv.round_rect(0, 0, w, h, 10 * s, p.panel);
        cv.round_frame(0, 0, w, h, 10 * s, p.borde);
        // The title names the program, not a word: Helios composes whatever is
        // typed and promises nothing about what.
        cv.text_px(&self.titulo(), pad, pad, 13 * s, p.acento);
        let leer = matches!(
            self.fase,
            Fase::Fallo(_) | Fase::Pregunta(_) | Fase::Dicho(_)
        );
        let tinte = if leer { p.texto } else { p.tenue };
        let lineas = self.renglones();
        let y0 = h - pad - lineas.len().max(1) as i32 * PISTA_SALTO * s;
        for (i, l) in lineas.iter().enumerate() {
            cv.text_px(l, pad, y0 + i as i32 * PISTA_SALTO * s, PISTA_PX * s, tinte);
        }
        // The field.
        let campo_y = pad + 26 * s;
        let campo_h = 40 * s;
        cv.round_rect(pad, campo_y, w - 2 * pad, campo_h, 6 * s, p.campo);
        let linea = if self.texto.is_empty() {
            let k = if self.para.is_some() {
                Key::helios_ask_prompt
            } else if self.afinando() {
                Key::helios_tune_prompt
            } else {
                Key::helios_prompt
            };
            self.lang.s(k).to_string()
        } else {
            self.texto.clone()
        };
        let col = if self.texto.is_empty() {
            p.tenue
        } else {
            p.texto
        };
        let texto_x = pad + 10 * s;
        let ancho = cv.text_px(&linea, texto_x, campo_y + 12 * s, 17 * s, col);
        if self.fase == Fase::Escribiendo {
            // A caret that does not blink: a box that is open for four seconds
            // does not need one more thing moving on it.
            let x = caret_x(texto_x, ancho, self.texto.is_empty());
            cv.fill_rect_a(x + 2 * s, campo_y + 10 * s, 2 * s, 20 * s, p.acento, 1.0);
        }
    }

    fn configurar(&mut self, qh: &QueueHandle<Caja>) {
        let Some(shm) = self.shm.clone() else { return };
        let (w, h) = (self.w * self.escala, self.h * self.escala);
        if fill_guard::check_buffer(w as usize, h as usize).is_err() {
            return;
        }
        let Some(geom) = pool_geometry(w, h) else {
            return;
        };
        let Some((map, fd)) = map_shm_pool(geom.frame_size, "helios") else {
            return;
        };
        if let Some(b) = self.buffer.take() {
            b.destroy();
        }
        if !self.map.is_null() {
            unsafe { libc::munmap(self.map as *mut libc::c_void, self.len) };
        }
        let pool = shm.create_pool(fd.as_fd(), geom.frame_size as i32, qh, ());
        self.buffer = Some(pool.create_buffer(
            0,
            w as i32,
            h as i32,
            geom.stride as i32,
            wl_shm::Format::Argb8888,
            qh,
            (),
        ));
        pool.destroy();
        self.map = map;
        self.len = geom.frame_size;
        self.pintar();
    }

    /// Enter: hand the word to the server, on a thread, so the box can go on
    /// drawing how long it is taking.
    fn enviar(&mut self) {
        if self.texto.trim().is_empty() {
            return;
        }
        if self.para.is_some() {
            return self.manda_el_encargo();
        }
        // **Lo que viaja es la cadena entera**, no la ultima palabra: es la
        // clave de la cache, y por eso deshacer un paso es leer la de antes.
        let palabra = self.cadena();
        let sobre = self.sobre.clone();
        let retoca = self.retoca;
        let imagenes = self.imagenes.clone();
        let (titulo, app) = self.foco();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let avisa = tx.clone();
            let r = escena_de_palabra(
                &Pide {
                    palabra,
                    titulo,
                    app,
                    de_nuevo: false,
                    sobre,
                    retoca,
                    imagenes,
                },
                &mut |n| match n {
                    Nueva::Mide(pc, _, _) => {
                        let _ = avisa.send(Noticia::Avance(pc));
                    }
                    Nueva::Crece(es, parte, de) => {
                        let _ = avisa.send(Noticia::Crece(es.to_string(), parte, de));
                    }
                },
            );
            let _ = tx.send(Noticia::Fin(r));
        });
        self.respuesta = Some(rx);
        self.fase = Fase::Componiendo(Instant::now(), None);
    }

    /// Los pasos dados mas lo que hay escrito ahora, como una sola palabra.
    fn cadena(&self) -> String {
        cadena_de(&self.pasos, &self.texto)
    }

    /// **Una zona mas: abrir la ventana con lo que hay, o ponerle lo nuevo.**
    ///
    /// Lo pidio Moebius el 28-dic: verla crecer en vez de mirar un porcentaje.
    /// Un diseño por zonas tarda una generacion entera por parte, asi que la
    /// primera que entra ya se puede estar mirando mientras se compone el
    /// resto. La ventana es la MISMA todo el rato: lo que cambia es el fichero
    /// que esta leyendo.
    fn crece(&mut self, json: &str, parte: u32, de: u32) {
        // Afinando no se crece: ahi la escena va a la ventana que la pidio, y
        // de todas formas afinar no vuelve a planear por zonas.
        if self.salida.is_some() {
            return;
        }
        if let Some((f, ventana)) = self.creciendo.as_mut() {
            // Si la cerraron, ya no hay quien lea ese fichero ni quien lo borre.
            if !matches!(ventana.try_wait(), Ok(Some(_))) && de_una_vez(f, json).is_ok() {
                eprintln!("helios: zone {parte} of {de} is in");
            }
            return;
        }
        let destino = self.fichero_nuevo();
        if std::fs::write(&destino, json).is_err() {
            return;
        }
        let propio = std::env::current_exe().unwrap_or_else(|_| "/usr/local/bin/helios".into());
        match std::process::Command::new(propio)
            .arg("--ventana")
            .arg(&destino)
            // **Que siga mirando ese fichero**: las zonas que faltan se
            // escriben ahi mismo y la ventana se repinta con cada una.
            .arg("--creciendo")
            .arg("--pasos")
            .arg(self.cadena())
            .args(banderas_de_imagenes(&self.imagenes))
            .spawn()
        {
            Ok(c) => {
                eprintln!("helios: the window is open with zone {parte} of {de}");
                self.creciendo = Some((destino, c));
            }
            // Que no se pueda abrir ahora no es el fin: la escena entera
            // llegara detras y se abrira entonces, que es lo que hacia antes.
            Err(e) => eprintln!("helios: the window could not be opened yet: {e}"),
        }
    }

    /// Un fichero para la escena de la siguiente ventana que abra este cajetin.
    fn fichero_nuevo(&mut self) -> std::path::PathBuf {
        self.abiertas += 1;
        std::env::temp_dir().join(format!(
            "helios-{}-{}.json",
            std::process::id(),
            self.abiertas
        ))
    }

    /// **Decirle a la ventana que crecia que ya no hay mas**, con la escena
    /// entera o, si no llego, con lo que tenga.
    ///
    /// Se llama por todos los caminos por los que una composicion se acaba:
    /// llego, fallo, el modelo dijo que no sabe, o alguien pulso Esc. Solo el
    /// primero lo decia, y con los otros la ventana se quedaba mirando un
    /// fichero que no iba a cambiar nunca.
    fn deja_de_crecer(&mut self, json: Option<&str>) -> std::io::Result<()> {
        let Some((f, mut ventana)) = self.creciendo.take() else {
            return Ok(());
        };
        // La cerraron antes de acabar: era suya y sabran por que. La escena
        // esta en la cache, y los ficheros se tiran aqui porque nadie mas va a.
        if matches!(ventana.try_wait(), Ok(Some(_))) {
            let _ = std::fs::remove_file(&f);
            return Ok(());
        }
        if let Some(j) = json {
            de_una_vez(&f, j)?;
        }
        std::fs::write(f.with_extension("fin"), "")
    }

    /// The scene arrived: write it where the window can read it and start the
    /// window as a process of its own.
    fn abrir(&mut self, json: &str) {
        // La ventana ya esta abierta y creciendo: esto es la ultima zona, asi
        // que va a su mismo fichero, y la MARCA de al lado le dice que ya no
        // hay mas. Sin marca, la ventana se quedaria mirando un fichero que no
        // va a cambiar nunca.
        if self.creciendo.is_some() {
            match self.deja_de_crecer(Some(json)) {
                Ok(()) => self.hecho = true,
                Err(e) => self.fase = Fase::Fallo(format!("cannot write the scene: {e}")),
            }
            return;
        }
        // Afinando: la escena va al fichero que la ventana esta esperando, y
        // aqui no se abre nada. Una ventana afinada es la MISMA ventana.
        if let Some(f) = self.salida.clone() {
            // Los pasos primero: la escena es lo que la ventana mira para saber
            // que esto acabo bien.
            let suyos = fichero_de_pasos(std::path::Path::new(&f));
            match std::fs::write(suyos, self.cadena()).and_then(|()| std::fs::write(&f, json)) {
                Ok(()) => self.hecho = true,
                Err(e) => self.fase = Fase::Fallo(format!("cannot write the scene: {e}")),
            }
            return;
        }
        let destino = self.fichero_nuevo();
        if let Err(e) = std::fs::write(&destino, json) {
            self.fase = Fase::Fallo(format!("cannot write the scene: {e}"));
            return;
        }
        // `Command` and not a shell: the word is the person's and goes nowhere
        // near `/bin/sh`. The scene is handed over as a path, by argument.
        let propio = std::env::current_exe().unwrap_or_else(|_| "/usr/local/bin/helios".into());
        match std::process::Command::new(propio)
            .arg("--ventana")
            .arg(&destino)
            .arg("--de-paso")
            // La ventana se lleva los pasos: son los que afinarla volvera a
            // mandar, y la clave con la que deshacer encuentra la de antes.
            .arg("--pasos")
            .arg(self.cadena())
            // **Y las imagenes con las que nacio.** Afinar una escena que
            // salio de una foto sin la foto delante es afinar a ciegas: el
            // modelo ve la escena y la frase, pero ya no aquello de lo que
            // salio, y lo mas facil entonces es devolver casi lo mismo. Lo
            // conto Moebius el 28-dic: «no se mejora con SUPER+'+',
            // aparece siempre igual».
            .args(banderas_de_imagenes(&self.imagenes))
            .spawn()
        {
            Ok(_) => self.hecho = true,
            Err(e) => {
                let _ = std::fs::remove_file(&destino);
                self.fase = Fase::Fallo(format!("cannot open the window: {e}"));
            }
        }
    }

    fn tecla(&mut self, code: u32) {
        if self.tecla_del_encargo(code) {
            return;
        }
        match &self.fase {
            // While it is composing, only Esc does anything: the word has gone
            // and editing it would change nothing.
            Fase::Componiendo(..) => {
                if code == KEY_ESC_WL {
                    self.hecho = true;
                }
                return;
            }
            Fase::Fallo(_) => {
                if code == KEY_ESC_WL {
                    self.hecho = true;
                    return;
                }
                // Any other key goes back to editing the word that failed.
                self.fase = Fase::Escribiendo;
            }
            Fase::Escribiendo | Fase::Pregunta(_) | Fase::Dicho(_) => {}
        }
        // Ctrl+V trae la ultima imagen copiada. Sin el Control, la «v» es una
        // letra de la palabra como cualquier otra.
        if self.control && code == KEY_V_WL && self.para.is_none() {
            self.pega();
            return;
        }
        match code {
            KEY_ESC_WL => self.hecho = true,
            KEY_ENTER_WL | KEY_KPENTER_WL => self.enviar(),
            KEY_BACKSPACE_WL => {
                self.texto.pop();
            }
            c => {
                let letras = match self.letras.as_mut() {
                    Some(t) => t.escribe(c),
                    None => key_char(c).map(String::from),
                };
                for ch in letras.iter().flat_map(|s| s.chars()) {
                    if self.texto.chars().count() < helios::protocolo::MAX_PALABRA {
                        self.texto.push(ch);
                    }
                }
            }
        }
    }
}

fn caja(
    base: String,
    pasos: Vec<String>,
    salida: Option<String>,
    imagenes: Vec<String>,
    retoca: Option<u32>,
    para: Option<String>,
) {
    let Ok(conn) = lunarbar::wl::connect() else {
        eprintln!("helios: no Wayland compositor found");
        std::process::exit(1);
    };
    let mut st = Caja {
        compositor: None,
        shm: None,
        capa: None,
        seat: None,
        teclado: None,
        gestor_top: None,
        superficie: None,
        capa_sup: None,
        buffer: None,
        map: std::ptr::null_mut(),
        len: 0,
        w: CAJA_W,
        h: CAJA_H,
        escala: 1,
        tops: Vec::new(),
        texto: String::new(),
        sobre: base,
        retoca,
        pasos,
        salida,
        imagenes,
        control: false,
        fase: Fase::Escribiendo,
        creciendo: None,
        abiertas: 0,
        respuesta: None,
        para: para.map(caja_encargo::Para::nuevo),
        letras: None,
        lang: Lang::current(),
        hecho: false,
    };
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let _reg = conn.display().get_registry(&qh, ());
    if queue.roundtrip(&mut st).is_err() {
        std::process::exit(1);
    }
    // A second roundtrip: the toplevel list arrives in answer to binding the
    // manager, so the focused window is only known after it.
    let _ = queue.roundtrip(&mut st);
    let (Some(comp), Some(capa)) = (st.compositor.clone(), st.capa.clone()) else {
        eprintln!("helios: the compositor has no wlr-layer-shell");
        std::process::exit(1);
    };
    let sup = comp.create_surface(&qh, ());
    let cs = capa.get_layer_surface(
        &sup,
        None,
        zwlr_layer_shell_v1::Layer::Overlay,
        "helios".into(),
        &qh,
        (),
    );
    cs.set_size(st.w, st.h);
    cs.set_anchor(Anchor::empty());
    cs.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    sup.commit();
    st.superficie = Some(sup);
    st.capa_sup = Some(cs);
    if queue.roundtrip(&mut st).is_err() {
        std::process::exit(1);
    }

    let mut pintado = st.firma();
    while !st.hecho {
        let _ = conn.flush();
        if let Some(guard) = queue.prepare_read() {
            let mut pfd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // 100 ms, so the «composing, 3 s» line keeps counting while
            // nothing at all arrives from the compositor.
            let n = unsafe { libc::poll(&mut pfd, 1, 100) };
            if n > 0 && pfd.revents & libc::POLLIN != 0 {
                // A compositor that went away reads as «there is something»
                // for ever. Without this, Helios spins on a dead socket
                // printing one line per turn: measured here, a seven gigabyte
                // log from one closed window.
                if !leido(guard.read()) {
                    break;
                }
            } else {
                drop(guard);
            }
        }
        if queue.dispatch_pending(&mut st).is_err() {
            break;
        }
        // Every piece of news that is waiting, not just the first: the model
        // produces tokens faster than this loop repaints, and the percentage
        // to show is the newest one. The receiver is taken out while it is
        // read and put back if the answer has not come, because reading it
        // can be what ends it.
        if let Some(rx) = st.respuesta.take() {
            let mut sigue = true;
            while sigue {
                match rx.try_recv() {
                    Ok(Noticia::Avance(pc)) => {
                        if let Fase::Componiendo(t, _) = st.fase {
                            st.fase = Fase::Componiendo(t, Some(pc));
                        }
                    }
                    Ok(Noticia::Crece(json, parte, de)) => {
                        st.crece(&json, parte, de);
                    }
                    Ok(Noticia::Fin(Ok(json))) => {
                        sigue = false;
                        st.abrir(&json);
                    }
                    Ok(Noticia::Fin(Err(e))) => {
                        sigue = false;
                        let _ = st.deja_de_crecer(None);
                        st.fase = Fase::Fallo(e);
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        st.respuesta = Some(rx);
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        sigue = false;
                        let _ = st.deja_de_crecer(None);
                        st.fase = Fase::Fallo("the request was lost".into());
                    }
                }
            }
        }
        st.escucha_el_encargo();
        st.ajusta_alto();
        // **Solo si cambia algo.** Cada cuadro hace que el compositor suelte el
        // buffer, y eso despierta este bucle: pintando siempre, un cajetin
        // abierto sin que nadie escriba gastaba medio nucleo.
        let ahora = st.firma();
        if ahora != pintado {
            pintado = ahora;
            st.pintar();
        }
    }
    let _ = st.deja_de_crecer(None);
    if let Some(c) = st.capa_sup.take() {
        c.destroy();
    }
    if let Some(s) = st.superficie.take() {
        s.destroy();
    }
    let _ = conn.flush();
    st.acaba_el_encargo();
}

// ── the box's wayland plumbing ───────────────────────────────────────────────

impl Dispatch<wl_registry::WlRegistry, ()> for Caja {
    fn event(
        st: &mut Self,
        reg: &wl_registry::WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Caja>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = ev
        {
            match interface.as_str() {
                "wl_compositor" => st.compositor = Some(reg.bind(name, version.min(4), qh, ())),
                "wl_shm" => st.shm = Some(reg.bind(name, 1, qh, ())),
                "zwlr_layer_shell_v1" => st.capa = Some(reg.bind(name, version.min(4), qh, ())),
                "zwlr_foreign_toplevel_manager_v1" => {
                    st.gestor_top = Some(reg.bind(name, version.min(3), qh, ()))
                }
                "wl_seat" if st.seat.is_none() => {
                    st.seat = Some(reg.bind(name, version.min(5), qh, ()))
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for Caja {
    fn event(
        st: &mut Self,
        cs: &ZwlrLayerSurfaceV1,
        ev: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Caja>,
    ) {
        match ev {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                cs.ack_configure(serial);
                if width > 0 {
                    st.w = width;
                }
                if height > 0 {
                    st.h = height;
                }
                st.configurar(qh);
            }
            zwlr_layer_surface_v1::Event::Closed => st.hecho = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Caja {
    fn event(
        st: &mut Self,
        seat: &wl_seat::WlSeat,
        ev: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Caja>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = ev
        {
            if caps.contains(wl_seat::Capability::Keyboard) && st.teclado.is_none() {
                st.teclado = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Caja {
    fn event(
        st: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        ev: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Caja>,
    ) {
        // El Control llega aparte de las teclas, y sin el una «v» es una letra
        // de la palabra: el cajetin tiene que saber si esta pulsado.
        if let wl_keyboard::Event::Modifiers {
            mods_depressed,
            mods_latched,
            mods_locked,
            group,
            ..
        } = ev
        {
            st.control = mods_depressed & MOD_CTRL != 0;
            if let Some(t) = st.letras.as_mut() {
                t.modificadores(mods_depressed, mods_latched, mods_locked, group);
            }
            return;
        }
        if let wl_keyboard::Event::Keymap {
            format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
            fd,
            size,
        } = &ev
        {
            st.letras = mapa_de(fd, *size).and_then(|m| helios::teclado::Teclado::nuevo(&m));
            return;
        }
        if let wl_keyboard::Event::Key {
            key,
            state: WEnum::Value(s),
            ..
        } = ev
        {
            if s == wl_keyboard::KeyState::Pressed {
                st.tecla(key);
            }
        }
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for Caja {
    fn event(
        st: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        ev: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Caja>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } = ev {
            fill_guard::try_push_bounded(
                &mut st.tops,
                (toplevel, String::new(), String::new(), false),
                fill_guard::MAX_TRACKED_TOPLEVELS,
            );
        }
    }

    wayland_client::event_created_child!(Caja, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for Caja {
    fn event(
        st: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        ev: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Caja>,
    ) {
        let id = handle.id().protocol_id();
        let slot = st
            .tops
            .iter_mut()
            .find(|(h, ..)| h.id().protocol_id() == id);
        match ev {
            zwlr_foreign_toplevel_handle_v1::Event::Title { title } => {
                if let Some(s) = slot {
                    s.1 = title;
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                if let Some(s) = slot {
                    s.2 = app_id;
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::State { state } => {
                if let Some(s) = slot {
                    s.3 = estado_tiene(&state, TOPLEVEL_STATE_ACTIVATED);
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::Closed => {
                st.tops.retain(|(h, ..)| h.id().protocol_id() != id);
            }
            _ => {}
        }
    }
}

/// Is `want` in a wlr-foreign-toplevel `state` array?
///
/// The array is a packed list of u32 in the host's byte order (the Wayland
/// wire format is native-endian, same machine both sides). A trailing partial
/// value is ignored rather than read past.
pub fn estado_tiene(bytes: &[u8], want: u32) -> bool {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .any(|c| u32::from_ne_bytes(*c) == want)
}

wayland_client::delegate_noop!(Caja: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(Caja: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(Caja: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(Caja: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(Caja: ignore wl_output::WlOutput);
wayland_client::delegate_noop!(Caja: ignore wl_buffer::WlBuffer);
wayland_client::delegate_noop!(Caja: ignore ZwlrLayerShellV1);

// ── the scene's window ───────────────────────────────────────────────────────

#[path = "../ventana_mandos.rs"]
mod ventana_mandos;

struct Ventana {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    teclado: Option<wl_keyboard::WlKeyboard>,
    superficie: Option<wl_surface::WlSurface>,
    xdg: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    buffer: Option<wl_buffer::WlBuffer>,
    map: *mut u8,
    len: usize,
    pendiente: (i32, i32),
    w: u32,
    h: u32,
    es: Escena,
    /// Las cajas de las que salio `es`, si salio de cajas: con ellas se vuelve
    /// a colocar todo cuando la ventana cambia de tamaño.
    arbol: Option<Escena>,
    /// La escena al tamaño de la ventana, que es la que se pinta y en la que se
    /// pulsa.
    puesta: Escena,
    /// Si el tamaño lo manda el compositor (maximizada, a pantalla completa o
    /// en media): una escena nueva se acomoda a el en vez de cambiarlo.
    fija: bool,
    /// Quien pone la barra de titulo, y lo que se le pidio.
    marcos: Option<ZxdgDecorationManagerV1>,
    marco: Option<ZxdgToplevelDecorationV1>,
    m: Medidas,
    /// What the scene's fields hold now: empty for a scene with none, which is
    /// every scene Helios drew before today.
    estado: Estado,
    /// The pointer.
    raton: Option<wl_pointer::WlPointer>,
    /// Where the pointer is, in this window's pixels.
    donde: (f32, f32),
    /// Lo que escribe cada tecla, cuando el compositor ha mandado su mapa.
    letras: Option<helios::teclado::Teclado>,
    /// La tecla que se mantiene pulsada en una caja de escribir, y cuando le
    /// toca repetirse.
    repite: Option<(u32, Instant)>,
    /// La hora de la ultima vuelta, para que las animaciones midan tiempo y no
    /// cuadros.
    hora: f32,
    /// Set by a press that changed something. A still scene is drawn once and
    /// then only when the window changes, so without this the calculator
    /// would work perfectly and show nothing.
    repinta: bool,
    /// La pantalla, una sola: con dos monitores la ventana sale en uno.
    salida: Option<wl_output::WlOutput>,
    /// Las palabras que han hecho esta escena, en orden. **Afinar añade una y
    /// deshacer quita la ultima**, y la cadena entera es la clave de la cache,
    /// asi que volver atras no vuelve a componer nada.
    pasos: Vec<String>,
    /// La escena tal cual la escribio el modelo, que es lo que se le da de
    /// partida cuando se le pide cambiarla.
    json: String,
    /// **Las imagenes de las que salio esta escena**, por su ruta, para que
    /// afinarla no se haga a ciegas: el modelo tiene que seguir viendo aquello
    /// de lo que la compuso.
    imagenes: Vec<String>,
    /// Si el Super esta pulsado: sin el, un «+» es un «+» para la escena.
    logo: bool,
    /// **El fichero por el que esta escena va creciendo**, y cuando se leyo por
    /// ultima vez. Mientras exista, cada zona nueva se escribe ahi y la ventana
    /// la recoge; la marca `.fin` de al lado dice que ya no hay mas.
    creciendo: Option<(std::path::PathBuf, std::time::SystemTime)>,
    /// Un «guarda» esperando TU permiso para pisar un fichero que ya esta: el
    /// aviso que se puso, que escribir y desde cuando se espera. **La ventana
    /// sigue viva mientras tanto**, que para eso se pregunta por el buzon y no
    /// con una espera.
    permiso: Option<(String, String, String, Instant)>,
    /// El `helios` que esta componiendo la escena siguiente, y el fichero
    /// donde la va a dejar. **Es un proceso aparte a proposito**: asi la
    /// ventana sigue viva y dibujando mientras el modelo trabaja, y lo que el
    /// usuario ve entretanto es el cajetin de siempre.
    ///
    /// Los pasos van detras cuando ya se saben, que es al deshacer; al afinar
    /// los deja el cajetin en su fichero: ver [`fichero_de_pasos`].
    hijo: Option<(std::process::Child, std::path::PathBuf, Option<Vec<String>>)>,
    /// Si algo de la escena se mueve solo. Se mira al ponerse cada escena y no
    /// una vez al abrir: lo que gira puede llegar en la tercera zona, o al
    /// afinar.
    animada: bool,
    /// Si los campos han cambiado desde la ultima vez que se guardaron. Una
    /// ventana que nadie toco no escribe nada al cerrarse, o pisaria lo que
    /// otra con la misma palabra guardo mientras tanto.
    sucio: bool,
    /// **El rincon donde esta anclada, cuando es un WIDGET** y no una ventana.
    ///
    /// Lo pidio Moebius el 28-dic: anclar un reloj o un medidor al escritorio.
    /// Un widget es la misma escena en una capa del escritorio en vez de en una
    /// ventana: ver [`helios::widget`].
    rincon: Option<helios::widget::Rincon>,
    /// La capa del escritorio y su superficie, cuando es un widget.
    capa: Option<ZwlrLayerShellV1>,
    capa_sup: Option<ZwlrLayerSurfaceV1>,
    /// Los controles, hechos con LunUI: ver [`helios::mandos`].
    #[cfg(feature = "lunui")]
    mandos: Option<helios::mandos::Mandos>,
    /// Cuando se miraron por ultima vez sus rotulos.
    #[cfg(feature = "lunui")]
    rotulos: Instant,
    /// Si las mayusculas estan pulsadas.
    mayus: bool,
    /// Si el Control esta pulsado: **con el, un clic SEÑALA en vez de pulsar**.
    ctrl: bool,
    /// **El elemento señalado**, por su sitio en la lista, cuando hay uno.
    /// Se le dibuja un marco alrededor y es el unico que Super++ cambia.
    senalado: Option<usize>,
    /// El tamaño de la pantalla, cuando el compositor lo dice. Una escena
    /// puede pedir hasta 4096 px de lado y un monitor no los tiene.
    pantalla: Option<(i32, i32)>,
    /// When the machine's CPU and memory were last read.
    maquina: Instant,
    hecho: bool,
    /// The card, when there is one and it took the window.
    ///
    /// `None` is not a failure: it is the CPU painter, which is what Helios
    /// did before wgpu and still does on a machine with no card. The shm
    /// buffer is made either way, so losing the card mid-run is one frame
    /// and then tiny-skia, not a window that stops.
    #[cfg(feature = "gpu")]
    gpu: Option<helios::tarjeta::Grafico>,
    /// Whether this compositor offers `zwp_linux_dmabuf_v1`. A card presents
    /// on a Wayland surface by handing the compositor a buffer that lives in
    /// the card's own memory, and that is what dmabuf is for. Nested Helios
    /// does not offer it yet, and the honest answer there is the CPU painter.
    dmabuf: bool,
}

impl Ventana {
    /// Una ventana con su escena y su estado puestos, y nada de Wayland todavia.
    fn nueva(
        es: Escena,
        pasos: Vec<String>,
        json: String,
        imagenes: Vec<String>,
        creciendo: Option<String>,
        rincon: Option<helios::widget::Rincon>,
    ) -> Ventana {
        // The history a graph keeps is the longest any element asked for, so one
        // ring serves them all.
        let muestras = es
            .elementos
            .iter()
            .filter(|e| e.clase() == Some(escena::Tipo::Grafica))
            .map(|e| if e.muestras == 0 { 120 } else { e.muestras })
            .max()
            .unwrap_or(120) as usize;
        let mut st = Ventana {
            compositor: None,
            shm: None,
            wm: None,
            salida: None,
            pasos,
            imagenes,
            rincon,
            capa: None,
            capa_sup: None,
            logo: false,
            ctrl: false,
            mayus: false,
            #[cfg(feature = "lunui")]
            mandos: None,
            #[cfg(feature = "lunui")]
            rotulos: Instant::now(),
            senalado: None,
            permiso: None,
            creciendo: creciendo.map(|f| {
                (
                    std::path::PathBuf::from(f),
                    std::time::SystemTime::UNIX_EPOCH,
                )
            }),
            hijo: None,
            animada: es.animada_con(&Estado::nueva(&es)),
            arbol: Escena::arbol(&json),
            json,
            puesta: es.clone(),
            fija: false,
            marcos: None,
            marco: None,
            sucio: false,
            pantalla: None,
            seat: None,
            teclado: None,
            superficie: None,
            xdg: None,
            toplevel: None,
            buffer: None,
            map: std::ptr::null_mut(),
            len: 0,
            pendiente: (0, 0),
            w: 0,
            h: 0,
            estado: Estado::nueva(&es),
            es,
            m: Medidas::new(muestras),
            raton: None,
            letras: None,
            repite: None,
            hora: 0.0,
            donde: (-1.0, -1.0),
            repinta: false,
            maquina: Instant::now() - Duration::from_secs(2),
            hecho: false,
            #[cfg(feature = "gpu")]
            gpu: None,
            dmabuf: false,
        };
        st.recupera();
        st
    }

    /// Lo que esta ventana ya sabia antes de pintar nada.
    fn recupera(&mut self) {
        // **Lo que esta ventana guardo la ultima vez**, antes de pintar nada: una
        // cuenta que volvia a cero cada vez, o una lista cuyas marcas se perdian
        // de un dia para otro, no es algo que nadie siga usando.
        let clave = self.clave_de_memoria();
        if !clave.is_empty() {
            let n = helios::memoria::cargar(&clave, &mut self.estado);
            if n > 0 {
                eprintln!("helios: {n} field(s) came back from last time");
            }
        }
        // Y lo que las listas de esta escena enseñan, que lo dice el DISCO y no la
        // escena: leer no es cosa de `Estado::nueva`, porque hacer un estado no
        // puede tocar ficheros.
        self.estado.lee_los_archivos();
        self.escucha();
    }

    /// **Una vuelta del bucle, sin el compositor**: recoger lo que haya llegado
    /// de fuera y decir si hay que pintar.
    ///
    /// Aparte del bucle para que se pueda probar: el 28-dic la escucha de los
    /// canales tenia sus tests y su imagen, y lo que faltaba era que el bucle
    /// la llamara.
    fn vuelta(&mut self, t: f32) -> bool {
        self.recoge_lo_afinado();
        self.recoge_el_permiso();
        self.recoge_lo_que_crece();
        self.escucha();
        if let Some((tecla, cuando)) = self.repite {
            if Instant::now() >= cuando {
                self.repite = Some((tecla, Instant::now() + Duration::from_millis(35)));
                self.pulsa_tecla(tecla);
            }
        }
        // The clocks move on whatever the frame is for, so that the time a
        // stopwatch counts is the time that passed and not the frames drawn.
        self.avanza(t);
        let pinta = std::mem::take(&mut self.repinta);
        // Lo que hay escrito en un campo puede ser una formula, y con ella
        // empezar o dejar de moverse la ventana.
        if pinta {
            self.animada = self.es.animada_con(&self.estado);
        }
        let capa = self.vuelta_de_los_mandos(pinta);
        pinta || capa || self.animada
    }

    /// Llevar los relojes de la escena hasta la hora `t`.
    fn avanza(&mut self, t: f32) {
        let dt = (t - self.hora).max(0.0);
        self.hora = t;
        if self.estado.anima(&self.puesta, dt) {
            self.repinta = true;
        }
        if self.estado.avanza(t) {
            self.repinta = true;
            self.sucio = true;
        }
    }

    fn pintar(&mut self) {
        #[cfg(feature = "gpu")]
        if self.gpu.is_some() {
            let lee = self.maquina.elapsed() >= Duration::from_secs(1);
            if lee {
                self.maquina = Instant::now();
            }
            self.m.cuadro(lee);
            let es = self.lo_que_se_pinta();
            let vivo = match self.gpu.as_mut() {
                Some(g) => g.pinta(&es, &self.m, &self.estado),
                None => false,
            };
            if vivo {
                return;
            }
            // The surface is gone for good. Everything the CPU painter needs
            // is already here, so the next frame is simply drawn by it.
            self.gpu = None;
        }
        let (Some(sup), Some(buf)) = (self.superficie.clone(), self.buffer.clone()) else {
            return;
        };
        if self.map.is_null() {
            return;
        }
        let lee = self.maquina.elapsed() >= Duration::from_secs(1);
        if lee {
            self.maquina = Instant::now();
        }
        self.m.cuadro(lee);
        let Some(mut cv) = Canvas::try_new(self.w as usize, self.h as usize) else {
            return;
        };
        // The scene is composed for its own size and drawn at the window's, so
        // a resized window shows the whole scene rather than a corner of it.
        // Done by drawing a scene whose coordinates are scaled, not by
        // scaling pixels: the text stays sharp.
        let es = self.lo_que_se_pinta();
        pintor::pintar(&mut cv, &es, &self.m, &self.estado);
        // SAFETY: `map` is the `len` bytes mapped for this surface's buffer.
        let datos = unsafe { std::slice::from_raw_parts_mut(self.map, self.len) };
        if cv.blit_argb(datos) {
            self.pega_los_mandos(datos);
            sup.attach(Some(&buf), 0, 0);
            sup.damage_buffer(0, 0, self.w as i32, self.h as i32);
            sup.commit();
        }
    }

    /// **Donde un widget acepta clics**, dicho al compositor.
    ///
    /// Solo donde la escena puso un control: ver [`helios::widget::donde_se_pulsa`].
    /// Lo demas lo atraviesan, porque un widget ocupa un rincon del escritorio
    /// para siempre y un trozo de pantalla que se traga los clics es un trozo
    /// de pantalla muerto.
    ///
    /// Una ventana normal NO lleva region: ahi la de por defecto, que es toda
    /// la superficie, es la que se quiere.
    fn region_de_clics(&self, qh: &QueueHandle<Ventana>) {
        if self.rincon.is_none() {
            return;
        }
        let (Some(comp), Some(sup)) = (self.compositor.as_ref(), self.superficie.as_ref()) else {
            return;
        };
        let es = &self.puesta;
        let region = comp.create_region(qh, ());
        for (x, y, w, h) in helios::widget::donde_se_pulsa(es, &self.estado) {
            region.add(x, y, w, h);
        }
        sup.set_input_region(Some(&region));
        region.destroy();
    }

    /// La escena tal como va a la pantalla: al tamaño de la ventana y, si hay
    /// algo señalado, con su marco. **El marco se pone despues de escalar**, o
    /// se escalaria tambien su grosor y en una ventana pequeña no se veria.
    fn lo_que_se_pinta(&self) -> Escena {
        match self.senalado {
            Some(c) => con_el_marco(&self.puesta, &self.estado, c),
            None => self.puesta.clone(),
        }
    }

    /// **Señalar lo que hay en `(x, y)`: Ctrl y un clic.**
    ///
    /// Lo pidio Moebius el 28-dic: arreglar señalando. Es el Control y no el
    /// Super porque **dentro de Helios como compositor el Super con el raton es
    /// suyo** (mueve y estira las ventanas), asi que un Super+clic no llegaria
    /// nunca hasta aqui.
    ///
    /// Señalar donde no hay nada **quita la señal**: es como se deshace, sin
    /// otra tecla que recordar.
    fn senala_en(&mut self, x: f32, y: f32) {
        let cual = helios::estado::senalado(&self.puesta, &self.estado, x, y);
        if cual != self.senalado {
            self.senalado = cual;
            self.repinta = true;
        }
        match cual {
            Some(c) => eprintln!("helios: element {c} is the one to change"),
            None => eprintln!("helios: nothing is pointed at now"),
        }
    }

    /// Press whatever is under `(x, y)`, in this window's pixels.
    ///
    /// Hit-tested against the SCALED scene, which is the one on screen: the
    /// scene is composed for its own size and drawn at the window's, so a
    /// press has to be matched where the shape was actually painted.
    fn pulsa_en(&mut self, x: f32, y: f32) {
        let Some(el) = helios::estado::pulsado(&self.puesta, &self.estado, x, y).cloned() else {
            return;
        };
        // **Un tablero es lo unico en lo que importa DONDE se pulso dentro de
        // el**, y no solo que se pulso: una tecla hace lo mismo se le de en una
        // esquina o en el centro, y una casilla no. Por eso la pulsacion de un
        // juego lleva el punto y la de todo lo demas sigue siendo el elemento a
        // secas.
        if el.clase() == Some(helios::escena::Tipo::Juego) {
            if let Some((cx, cy, w, h)) = helios::estado::caja(&el, &self.estado) {
                if self.estado.juega_en(&el.nombre, w, h, x - cx, y - cy) {
                    self.repinta = true;
                    self.recuerda();
                }
            }
            return;
        }
        // Un control, o una lista que se llena: lo que hacen es suyo.
        if el.accion().is_none() {
            if self.estado.toca(&el, x, y) {
                self.repinta = true;
                self.recuerda();
            }
            return;
        }
        self.pulsa_el_boton(&el);
    }

    fn pulsa_el_boton(&mut self, el: &helios::escena::Elemento) {
        if self.estado.pulsa(el) {
            self.repinta = true;
            self.recuerda();
            self.habla_por_los_canales();
        }
        // Escribir en el disco lo hace la VENTANA, no el estado: es la que
        // puede pedir permiso para pisar un fichero y seguir dibujando.
        if el.accion() == Some(helios::escena::Accion::Guarda) {
            self.guarda_en_archivo(el);
        }
    }

    /// El raton se ha movido, o se ha ido de la ventana.
    fn mueve_el_raton(&mut self, donde: Option<(f32, f32)>) {
        self.donde = donde.unwrap_or(self.donde);
        self.raton_a_los_mandos(donde);
        if let Some((x, y)) = donde {
            // La bola de un deslizador sigue al raton aunque se salga del rail.
            let arrastrado = self.estado.arrastrado();
            if let Some(el) = arrastrado.and_then(|n| self.puesta.elementos.get(n)) {
                if el.clase() == Some(helios::escena::Tipo::Deslizador) {
                    let el = el.clone();
                    self.repinta |= self.estado.toca(&el, x, y);
                    return;
                }
            }
        }
        self.repinta |= self.estado.apunta(&self.puesta, donde);
    }

    /// Se solto el boton del raton.
    fn suelta(&mut self) {
        self.boton_a_los_mandos(false);
        if self.estado.arrastrado().is_some() {
            self.estado.aprieta(false);
            self.repinta = true;
            self.recuerda();
        }
        let donde = Some(self.donde);
        self.repinta |= self.estado.apunta(&self.puesta, donde);
    }

    /// Work the control a key stands for, if the scene drew one.
    /// **Afinar la escena: Super++.** Lo pidio Moebius el 27-dic, «para asi
    /// hacer diseños mas completos».
    ///
    /// Se lanza el cajetin de siempre como proceso aparte, con la escena de
    /// ahora como punto de partida y un fichero donde dejar la nueva. La
    /// ventana no se bloquea ni se cierra: el cajetin enseña su porcentaje, y
    /// cuando acaba, esta MISMA ventana se repinta con lo que compuso.
    fn afina(&mut self) {
        if self.hijo.is_some() || self.a_medias() {
            return;
        }
        let pid = std::process::id();
        let base = std::env::temp_dir().join(format!("helios-base-{pid}.json"));
        let nueva = std::env::temp_dir().join(format!("helios-afin-{pid}.json"));
        let _ = std::fs::remove_file(&nueva);
        let _ = std::fs::remove_file(fichero_de_pasos(&nueva));
        if std::fs::write(&base, &self.json).is_err() {
            return;
        }
        let propio = std::env::current_exe().unwrap_or_else(|_| "/usr/local/bin/helios".into());
        let mut orden = std::process::Command::new(propio);
        orden
            .arg("--sobre")
            .arg(&base)
            .arg("--salida")
            .arg(&nueva)
            .arg("--pasos")
            .arg(self.pasos.join(SEPARADOR))
            // **Lo señalado, si hay algo señalado**: entonces lo que se le pide
            // al modelo es cambiar ESE elemento y nada mas. Ver
            // `Ventana::senala_en`.
            .args(match self.senalado_en_la_escena() {
                Some(c) => vec!["--retoca".to_string(), c.to_string()],
                None => Vec::new(),
            })
            // Las mismas imagenes, otra vez: ver [`Ventana::imagenes`].
            .args(banderas_de_imagenes(&self.imagenes));
        if let Ok(c) = orden.spawn() {
            self.hijo = Some((c, nueva, None));
        }
    }

    /// Si todavia faltan zonas por llegar, diciendolo.
    ///
    /// Lo que hay en pantalla entonces no es la escena: afinarla, guardarla o
    /// anclarla seria quedarse con un trozo.
    fn a_medias(&self) -> bool {
        if self.creciendo.is_some() {
            eprintln!("helios: the scene is still being composed; wait for its last zone");
        }
        self.creciendo.is_some()
    }

    /// **Guardar esta ventana como programa del menu: Super+S.**
    ///
    /// Lo pidio Moebius el 28-dic: le das nombre y se abre al momento, sin
    /// volver a usar la IA. Lo que se guarda es la escena y un `.desktop` que
    /// la abre: ver [`helios::programa`].
    ///
    /// **El nombre es el titulo de la escena**, que es el que la ventana ya
    /// lleva en su barra: preguntarselo seria otro cajetin, y el titulo de una
    /// ventana es con lo que una persona la nombra.
    fn guarda_como_programa(&self) {
        let pasos = self.clave_de_memoria();
        if pasos.is_empty() || self.a_medias() {
            return;
        }
        let propio = std::env::current_exe().unwrap_or_else(|_| "/usr/local/bin/helios".into());
        let nombre = helios::programa::nombre_de(&pasos, &self.es.titulo);
        match helios::programa::guardar(
            &pasos,
            &self.es.titulo,
            &propio,
            &self.json,
            &self.imagenes,
        ) {
            Ok(p) => {
                eprintln!("helios: saved as a program: {}", p.display());
                avisa(&nombre, true);
            }
            Err(e) => {
                eprintln!("helios: it could not be saved as a program: {e}");
                avisa(&nombre, false);
            }
        }
    }

    /// **Anclar esta escena al escritorio: Super+A.**
    ///
    /// Lo pidio Moebius el 28-dic: «anclar un reloj o un medidor de CPU al
    /// fondo». Abre la MISMA escena como widget -- otro proceso, con
    /// `--widget` -- y cierra esta ventana: lo que se queria era tenerla en el
    /// escritorio, no tenerla dos veces.
    ///
    /// **Se le pasa la escena que se esta viendo**, no la palabra: pedirsela
    /// otra vez al servidor exigia que siguiera en pie y que la tuviera en la
    /// cache, y si no, la ventana ya se habia cerrado y no quedaba nada.
    fn ancla_en_el_escritorio(&mut self) {
        // Un widget no tiene teclado, asi que esto solo pasa en una ventana.
        if self.a_medias() {
            return;
        }
        // **Saberlo antes de cerrar esta**: sin capas el widget no puede salir.
        if self.capa.is_none() {
            eprintln!("helios: this compositor has no wlr-layer-shell, so nothing can be anchored");
            avisa_del_widget(&self.es.titulo, false);
            return;
        }
        let copia = std::env::temp_dir().join(format!("helios-widget-{}.json", std::process::id()));
        if let Err(e) = std::fs::write(&copia, &self.json) {
            eprintln!("helios: it could not be anchored: {e}");
            avisa_del_widget(&self.es.titulo, false);
            return;
        }
        // Lo que guarda se escribe YA: el widget lo lee al abrirse.
        self.recuerda();
        let propio = std::env::current_exe().unwrap_or_else(|_| "/usr/local/bin/helios".into());
        let rincon = helios::widget::Rincon::default();
        match std::process::Command::new(propio)
            .arg("--ventana")
            .arg(&copia)
            .arg("--de-paso")
            .arg("--pasos")
            .arg(self.clave_de_memoria())
            .arg("--widget")
            .arg(rincon.nombre())
            .args(banderas_de_imagenes(&self.imagenes))
            .spawn()
        {
            Ok(_) => {
                eprintln!("helios: anchored to the desktop ({})", rincon.nombre());
                avisa_del_widget(&self.es.titulo, true);
                // La ventana se va: la escena ya esta en el escritorio.
                self.hecho = true;
            }
            Err(e) => {
                let _ = std::fs::remove_file(&copia);
                eprintln!("helios: it could not be anchored: {e}");
                avisa_del_widget(&self.es.titulo, false);
            }
        }
    }

    /// **Deshacer el ultimo paso: Super+−.**
    ///
    /// No es componer al reves: la escena de la cadena de antes **esta en la
    /// cache**, porque se compuso al pasar por ella, asi que esto es una
    /// lectura. Con un solo paso no hay nada que deshacer: lo que quedaria es
    /// ninguna escena, y una ventana vacia no es volver atras.
    fn deshace(&mut self) {
        if self.hijo.is_some() || self.a_medias() {
            return;
        }
        let Some(antes) = un_paso_menos(&self.pasos) else {
            return;
        };
        let pid = std::process::id();
        let nueva = std::env::temp_dir().join(format!("helios-afin-{pid}.json"));
        let _ = std::fs::remove_file(&nueva);
        let propio = std::env::current_exe().unwrap_or_else(|_| "/usr/local/bin/helios".into());
        if let Ok(c) = std::process::Command::new(propio)
            .arg("--palabra")
            .arg(&antes)
            .arg("--salida")
            .arg(&nueva)
            // Una escena compuesta mirando algo esta en la cache con ello.
            .args(banderas_de_imagenes(&self.imagenes))
            .spawn()
        {
            self.hijo = Some((c, nueva, Some(pasos_de(&antes))));
        }
    }

    /// Si el proceso de afinar ya acabo, quedarse con su escena.
    fn recoge_lo_afinado(&mut self) {
        let Some((c, _, _)) = self.hijo.as_mut() else {
            return;
        };
        match c.try_wait() {
            Ok(Some(_)) => {}
            // Sigue trabajando, o no se puede saber: lo segundo tambien es
            // «ahora no», porque la escena solo se lee cuando el fichero esta
            // entero.
            _ => return,
        }
        let Some((_, fichero, pasos)) = self.hijo.take() else {
            return;
        };
        let _ = std::fs::remove_file(
            std::env::temp_dir().join(format!("helios-base-{}.json", std::process::id())),
        );
        let deshecho = pasos.is_some();
        let suyos = fichero_de_pasos(&fichero);
        let pasos = pasos.or_else(|| Some(pasos_de(&std::fs::read_to_string(&suyos).ok()?)));
        let _ = std::fs::remove_file(&suyos);
        let Ok(j) = std::fs::read_to_string(&fichero) else {
            // El cajetin se cerro con Esc, o fallo y lo dijo el: la ventana se
            // queda como estaba, que es lo que habia antes de pedir nada.
            return;
        };
        let _ = std::fs::remove_file(&fichero);
        let Ok((es, arreglos)) = Escena::leer_tolerante(&j) else {
            return;
        };
        for a in &arreglos {
            eprintln!("helios: {a}");
        }
        if let Some(p) = pasos {
            self.pasos = p;
        }
        // El señalado es un sitio en la lista: tras un retoque sigue siendo el
        // mismo elemento, y al deshacer puede ser otro.
        self.senalado = self
            .senalado
            .filter(|c| !deshecho && *c < es.elementos.len());
        self.cambia_de_escena(es, j);
        self.sucio = true;
    }

    /// Ponerse otra escena: la de afinar, la de deshacer, o la que ha crecido.
    fn cambia_de_escena(&mut self, es: Escena, json: String) {
        if let Some(t) = self.toplevel.as_ref() {
            t.set_title(es.titulo.clone());
        }
        let antes = std::mem::replace(&mut self.estado, Estado::nueva(&es));
        self.animada = es.animada_con(&self.estado);
        // Lo que guardaba con estas palabras vuelve, por el nombre del campo, y
        // encima lo que hay AHORA en pantalla: la ventana es la misma y quien
        // la esta usando no ha perdido la cuenta.
        let clave = self.clave_de_memoria();
        if !clave.is_empty() {
            helios::memoria::cargar(&clave, &mut self.estado);
        }
        self.estado.hereda(&antes);
        self.estado.lee_los_archivos();
        self.pendiente = if self.fija {
            (self.w as i32, self.h as i32)
        } else {
            (es.ancho as i32, es.alto as i32)
        };
        self.es = es;
        self.arbol = Escena::arbol(&json);
        self.json = json;
        self.acomoda();
        self.repinta = true;
    }

    /// Pone la escena al tamaño que tiene ahora la ventana.
    ///
    /// Lo señalado se vuelve a buscar por lo que es: a otro ancho un texto
    /// tiene otras lineas, y los sitios de la lista se corren.
    fn acomoda(&mut self) {
        let hoja = self
            .senalado
            .and_then(|c| self.puesta.elementos.get(c)?.hoja);
        self.puesta = a_medida(&self.es, self.arbol.as_ref(), self.w, self.h);
        self.estado.olvida_el_raton();
        let donde = self.estado.raton();
        self.estado.apunta(&self.puesta, donde);
        if hoja.is_some() {
            self.senalado = sitio_de_la_hoja(&self.puesta, hoja);
        }
        self.pon_los_mandos();
    }

    /// El señalado, contado en la escena tal como la ve el servidor, que la
    /// coloca a su tamaño y no al de esta ventana.
    fn senalado_en_la_escena(&self) -> Option<usize> {
        let c = self.senalado?;
        match self.puesta.elementos.get(c)?.hoja {
            None => Some(c),
            hoja => sitio_de_la_hoja(&self.es, hoja),
        }
    }

    fn pulsa_tecla(&mut self, code: u32) {
        if self.tecla_a_los_mandos(code) {
            return;
        }
        if self.estado.escribiendo() {
            self.escribe(code);
            return;
        }
        let Some(el) = helios::estado::tecla_a_control(&self.es, code).cloned() else {
            return;
        };
        self.pulsa_el_boton(&el);
    }

    /// Una tecla con una caja de escribir abierta.
    fn escribe(&mut self, code: u32) {
        use helios::estado::Tecleo;
        let letras = match code {
            KEY_ENTER_WL | KEY_KPENTER_WL => {
                let es = &self.puesta;
                if let Some(el) = self.estado.boton_de_intro(es).cloned() {
                    self.pulsa_el_boton(&el);
                }
                return;
            }
            KEY_BACKSPACE_WL | KEY_TAB_WL => None,
            _ => {
                let suyas = match self.letras.as_mut() {
                    Some(t) => t.escribe(code),
                    None => helios::estado::tecla(code).map(String::from),
                };
                match suyas {
                    Some(s) => Some(s),
                    None => return,
                }
            }
        };
        let tecleo = match &letras {
            Some(s) => Tecleo::Letras(s),
            None if code == KEY_TAB_WL => Tecleo::Tabulador,
            None => Tecleo::Atras,
        };
        if self.estado.teclea(&self.puesta, tecleo) {
            self.repinta = true;
            self.sucio = true;
        }
    }

    /// **Guardar lo que un campo tiene en un fichero.**
    ///
    /// Lo pidio Moebius el 28-dic, y el 28-dic a las 02:16 quito el limite de
    /// carpeta: «puede tocar lo que quiera del sistema operativo». Lo que
    /// queda en pie es que **pisar un fichero que ya esta le pregunta
    /// primero**; crear uno nuevo no se lleva nada por delante y va derecho.
    fn guarda_en_archivo(&mut self, el: &helios::escena::Elemento) {
        let Some(contenido) = self.estado.valor(&el.destino).map(str::to_string) else {
            return;
        };
        let de = el.de.trim().to_string();
        if de.is_empty() {
            return;
        }
        if !helios::archivos::existe(&de) {
            self.escribe_ya(&de, &contenido);
            return;
        }
        // Ya hay uno con ese nombre: la pregunta va al buzon de avisos, con
        // sus dos botones, y la ventana sigue dibujando mientras tanto. Si
        // nadie contesta, no se escribe: el silencio no es un si.
        if self.permiso.is_some() {
            return;
        }
        let aviso = aviso_de_permiso(&de);
        match lunarbar::hunter_notify::post(
            std::path::Path::new(lunarbar::hunter_notify::SPOOL),
            &aviso,
        ) {
            Ok(id) => self.permiso = Some((id, de, contenido, Instant::now())),
            // Sin buzon no hay forma de preguntar, y lo que no se puede
            // preguntar no se hace: pisar un fichero suyo sin decirselo seria
            // justo lo contrario de lo que se le prometio.
            Err(e) => eprintln!("helios: nobody could be asked about {de}: {e}"),
        }
    }

    fn escribe_ya(&mut self, de: &str, contenido: &str) {
        match helios::archivos::guarda(de, contenido) {
            Ok(p) => {
                eprintln!("helios: saved {}", p.display());
                avisa_de_archivo(de, true);
                // Una lista que enseña ese mismo fichero tiene que verlo.
                if self.estado.lee_los_archivos() {
                    self.repinta = true;
                }
            }
            Err(e) => {
                eprintln!("helios: it could not be saved: {e}");
                avisa_de_archivo(de, false);
            }
        }
    }

    /// **Recoger la zona siguiente**, mientras la escena crece.
    ///
    /// Se mira el fichero, no se espera por el: la ventana tiene que seguir
    /// dibujando y respondiendo mientras el modelo compone el resto. Cuando
    /// aparece la marca `.fin` de al lado, esta es la ultima vez que se lee y
    /// los dos ficheros se tiran: lo que queda en pantalla es la escena
    /// entera, la misma que se guardo en la cache.
    fn recoge_lo_que_crece(&mut self) {
        let Some((f, visto)) = self.creciendo.clone() else {
            return;
        };
        let fin = f.with_extension("fin").exists();
        let cambio = std::fs::metadata(&f)
            .and_then(|m| m.modified())
            .map(|t| t > visto)
            .unwrap_or(false);
        if cambio {
            if let Ok(j) = std::fs::read_to_string(&f) {
                if let Ok((mut es, arreglos)) = Escena::leer_tolerante(&j) {
                    for a in &arreglos {
                        eprintln!("helios: {a}");
                    }
                    con_el_lienzo_del_plano(&mut es, &j);
                    // **El tamaño de la ventana NO se toca al crecer**: la
                    // escena final mide lo suyo, y una ventana que da un salto
                    // por cada zona que entra es un escritorio bailando.
                    self.cambia_de_escena(es, j);
                    self.pendiente = (self.w as i32, self.h as i32);
                }
            }
            if let Ok(t) = std::fs::metadata(&f).and_then(|m| m.modified()) {
                if let Some(c) = self.creciendo.as_mut() {
                    c.1 = t;
                }
            }
        }
        if fin {
            self.creciendo = None;
            let _ = std::fs::remove_file(f.with_extension("fin"));
            let _ = std::fs::remove_file(&f);
        }
    }

    /// Mirar si ya contestaste a la pregunta de pisar un fichero.
    ///
    /// Se mira en el bucle, como el proceso de afinar: una espera aqui dejaria
    /// la ventana congelada justo mientras pide permiso, y una ventana
    /// congelada parece Helios colgado.
    fn recoge_el_permiso(&mut self) {
        let Some((id, de, contenido, desde)) = self.permiso.clone() else {
            return;
        };
        let dir = std::path::Path::new(lunarbar::hunter_notify::SPOOL);
        if let Some(r) = lunarbar::hunter_notify::take_answer(dir, &id) {
            self.permiso = None;
            if r == "si" {
                self.escribe_ya(&de, &contenido);
            } else {
                eprintln!("helios: {de} was left as it was");
            }
            return;
        }
        // **El silencio NO es un si**: pasado el plazo, el fichero se queda
        // como estaba y se dice, en vez de quedarse esperando para siempre a
        // una barra que a lo mejor no esta.
        if desde.elapsed() >= Duration::from_secs(u64::from(PERMISO_SEGUNDOS) + 5) {
            self.permiso = None;
            eprintln!("helios: nobody answered, so {de} was left as it was");
        }
    }

    /// La clave con la que esta ventana se acuerda de lo suyo: **la cadena
    /// entera de pasos**, la misma con la que la escena esta en la cache.
    fn clave_de_memoria(&self) -> String {
        cadena_de(&self.pasos, "")
    }

    /// **Decir por los canales lo que esta escena tenga que decir.**
    ///
    /// Publicar lo hace la VENTANA y no el estado, como escribir un fichero:
    /// el estado es puro, y lo que puede fallar (una carpeta que no se deja
    /// crear, un disco lleno) se dice en el log y no rompe la ventana.
    fn habla_por_los_canales(&mut self) {
        for (canal, texto) in self.estado.por_publicar() {
            match helios::canal::publica(&canal, &texto) {
                Ok(()) => {
                    eprintln!("helios: said {} characters on «{canal}»", texto.len());
                    self.estado.publicado(&canal, &texto);
                    // Otro campo de esta misma escena puede estar en el canal.
                    self.repinta = true;
                }
                Err(e) => eprintln!("helios: could not speak on «{canal}»: {e}"),
            }
        }
    }

    /// **Oir lo que otras ventanas dicen** por los canales de esta escena.
    ///
    /// Se mira en cada vuelta del bucle, y al abrir antes de pintar nada: lo
    /// ultimo que se dijo espera en el canal a quien llegue despues.
    fn escucha(&mut self) {
        if self.estado.escucha_los_canales() {
            self.repinta = true;
            self.sucio = true;
        }
    }

    /// Guardar lo que los campos tienen ahora.
    ///
    /// Se llama en cada pulsacion que cambia algo, que es un fichero de unos
    /// cientos de bytes: lo que no se guarda por cuadro es el reloj, que
    /// avanza solo y escribiria veinte veces por segundo. El suyo se guarda al
    /// cerrar la ventana.
    fn recuerda(&mut self) {
        // Con media escena solo hay media lista de campos, y guardarla se
        // llevaria por delante los que aun no han llegado.
        if self.creciendo.is_some() {
            self.sucio = true;
            return;
        }
        self.sucio = false;
        let clave = self.clave_de_memoria();
        if !clave.is_empty() {
            helios::memoria::guardar(&clave, &self.estado);
        }
    }

    fn configurar(&mut self, qh: &QueueHandle<Ventana>) {
        let Some(shm) = self.shm.clone() else { return };
        let (pw, ph) = self.pendiente;
        let (iw, ih) = cabe_en_la_pantalla(self.es.ancho, self.es.alto, self.pantalla);
        let w = if pw > 0 { pw as u32 } else { iw };
        let h = if ph > 0 { ph as u32 } else { ih };
        if fill_guard::check_buffer(w as usize, h as usize).is_err() {
            return;
        }
        if self.w != w || self.h != h || self.buffer.is_none() {
            let Some(geom) = pool_geometry(w, h) else {
                return;
            };
            let Some((map, fd)) = map_shm_pool(geom.frame_size, "helios") else {
                return;
            };
            if let Some(b) = self.buffer.take() {
                b.destroy();
            }
            if !self.map.is_null() {
                unsafe { libc::munmap(self.map as *mut libc::c_void, self.len) };
            }
            let pool = shm.create_pool(fd.as_fd(), geom.frame_size as i32, qh, ());
            self.buffer = Some(pool.create_buffer(
                0,
                w as i32,
                h as i32,
                geom.stride as i32,
                wl_shm::Format::Argb8888,
                qh,
                (),
            ));
            pool.destroy();
            self.map = map;
            self.len = geom.frame_size;
            self.w = w;
            self.h = h;
            self.acomoda();
            #[cfg(feature = "gpu")]
            if let Some(g) = self.gpu.as_mut() {
                g.redimensiona(w, h);
            }
        }
        // La region de clics de un widget, **con el tamaño ya puesto**: antes
        // se calculaba con el de antes, que la primera vez es cero, y ningun
        // boton de un widget se podia pulsar.
        self.region_de_clics(qh);
        self.vuelta_de_los_mandos(false);
        self.pintar();
    }
}

/// El tamaño con el que abrir la ventana de una escena de `ancho` x `alto`.
///
/// Si no cabe en la pantalla se encoge **guardando la proporcion**, que es la
/// misma cuenta que hace [`escalada`] despues: encogerla en un solo eje
/// dejaria la escena centrada entre dos bandas de fondo.
///
/// Se deja un margen: una ventana del tamaño exacto de la pantalla queda
/// debajo de las barras del escritorio.
pub fn cabe_en_la_pantalla(ancho: u32, alto: u32, pantalla: Option<(i32, i32)>) -> (u32, u32) {
    let Some((pw, ph)) = pantalla else {
        return (ancho, alto);
    };
    if pw <= 0 || ph <= 0 {
        return (ancho, alto);
    }
    let (cw, ch) = ((pw as f32 * 0.9), (ph as f32 * 0.9));
    let k = (cw / ancho as f32).min(ch / alto as f32).min(1.0);
    if k >= 1.0 {
        return (ancho, alto);
    }
    (
        ((ancho as f32 * k).round() as u32).max(helios::escena::MIN_LADO),
        ((alto as f32 * k).round() as u32).max(helios::escena::MIN_LADO),
    )
}

/// The same scene in a window of another size.
///
/// Every coordinate is multiplied by the smaller of the two ratios and the
/// result centred, so a scene composed for 640x360 in a window of 1280x400
/// keeps its proportions instead of being stretched into a smear.
/// **Lo gordo del marco con el que se enseña lo que esta señalado.** Dos
/// pixeles se pierden en una escena llena de rayas y seis tapan la de al lado.
pub const GROSOR_DEL_MARCO: f32 = 3.0;

/// Esta escena **con un marco alrededor del elemento señalado**.
///
/// Lo pidio Moebius el 28-dic: arreglar señalando. Lo que se señala hay que
/// VERLO, o no se sabe que se va a cambiar.
///
/// Es un elemento mas, de la forma `marco`, que ya existe (un rectangulo sin
/// relleno), **añadido al final y solo al pintar**. Asi:
///
/// - lo dibujan igual el pintor de la tarjeta y el de la CPU, sin tocar
///   ninguno de los dos;
/// - no entra en la escena que se guarda, ni en la que se le manda al modelo,
///   ni en la que se mira al pulsar: no tiene ni nombre ni accion, asi que no
///   se traga un clic ni se empareja con nada.
///
/// Va **por fuera** de la caja del elemento, no encima, para no taparlo.
pub fn con_el_marco(es: &Escena, est: &helios::estado::Estado, cual: usize) -> Escena {
    let mut out = es.clone();
    let Some(el) = es.elementos.get(cual) else {
        return out;
    };
    let Some((x, y, w, h)) = helios::estado::caja(el, est) else {
        return out;
    };
    let g = GROSOR_DEL_MARCO;
    out.elementos.push(helios::escena::Elemento {
        tipo: "marco".into(),
        x: x - g,
        y: y - g,
        ancho: w + g * 2.0,
        alto: h + g * 2.0,
        grosor: g,
        // El color del texto de la escena, que es el que se ve sobre su fondo:
        // el del elemento señalado no sirve, que es justo el que se confunde
        // con el.
        color: es.frente.clone(),
        ..Default::default()
    });
    out
}

/// La escena al tamaño `w` x `h`: **si son cajas se recolocan**, que es lo que
/// se espera al maximizar un programa, y si es un dibujo se escala.
///
/// En una ventana mas pequeña de lo que hace falta las cajas se colocan a su
/// tamaño minimo y se encogen: antes pequeñas que unas encima de otras.
pub fn a_medida(es: &Escena, arbol: Option<&Escena>, w: u32, h: u32) -> Escena {
    let Some(arbol) = arbol else {
        return escalada(es, w, h);
    };
    if (es.ancho, es.alto) == (w, h) {
        return es.clone();
    }
    let suya = helios::cajas::coloca(arbol, helios::cajas::Medida::Esta(w, h));
    escalada(&suya, w, h)
}

/// Donde esta en la lista lo que salio de esta hoja.
fn sitio_de_la_hoja(es: &Escena, hoja: Option<usize>) -> Option<usize> {
    es.elementos.iter().position(|el| el.hoja == hoja)
}

pub fn escalada(es: &Escena, w: u32, h: u32) -> Escena {
    if es.ancho == w && es.alto == h {
        return es.clone();
    }
    let k = (w as f32 / es.ancho as f32).min(h as f32 / es.alto as f32);
    let ox = (w as f32 - es.ancho as f32 * k) / 2.0;
    let oy = (h as f32 - es.alto as f32 * k) / 2.0;
    let mut out = es.clone();
    out.ancho = w;
    out.alto = h;
    for el in out.elementos.iter_mut() {
        el.x = el.x * k + ox;
        el.y = el.y * k + oy;
        el.x2 = el.x2 * k + ox;
        el.y2 = el.y2 * k + oy;
        el.ancho *= k;
        el.alto *= k;
        el.diametro *= k;
        el.grosor *= k;
        el.radio *= k;
        el.tam *= k;
        el.amplitud *= k;
        for p in el.puntos.iter_mut() {
            p[0] = p[0] * k + ox;
            p[1] = p[1] * k + oy;
        }
        if let Some(c) = el.centro.as_mut() {
            c[0] = c[0] * k + ox;
            c[1] = c[1] * k + oy;
        }
    }
    out
}

/// The line Helios says when a window opens about the card it is drawing on.
///
/// Moebius asked to be told which card was chosen, and this is the moment and
/// the only one: one line, where the scene is. It carries the card's NUMBER,
/// because his two answer with the same name and one of the two computes
/// wrong in the SM 26.
#[cfg(feature = "gpu")]
fn dice_la_tarjeta(nombre: Option<&str>, habia_dmabuf: bool) {
    match nombre {
        Some(n) => eprintln!("helios: drawing on {n}"),
        // `--gpu` enumerates cards and asks each one for a device. It knows
        // NOTHING about the compositor, so sending him there when the reason
        // is a compositor without dmabuf sends him to a command that will
        // say every card is fine -- which is true, and not the reason. The
        // reason was already printed, one line above, by the painter.
        None if !habia_dmabuf => eprintln!(
            "helios: tiny-skia draws it on the CPU, for the reason above; it is \
             the compositor, not the card («helios --gpu» would say the cards \
             are fine, and they are)"
        ),
        None => eprintln!(
            "helios: no card took this window, so tiny-skia draws it on the CPU \
             («helios --gpu» says why)"
        ),
    }
}

/// Nothing to say in a build without the GPU painter: there was never a card
/// in it to choose.
#[cfg(not(feature = "gpu"))]
fn dice_la_tarjeta(_: Option<&str>, _: bool) {}

/// Si llego un `SIGTERM`. Lo unico que un manejador de señal puede tocar sin
/// riesgo es esto, asi que el trabajo lo hace el bucle al mirarlo.
static SE_VA: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn manejar_sigterm(_: libc::c_int) {
    SE_VA.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn ventana(
    es: Escena,
    pasos: Vec<String>,
    json: String,
    imagenes: Vec<String>,
    creciendo: Option<String>,
    rincon: Option<helios::widget::Rincon>,
) {
    let Ok(conn) = lunarbar::wl::connect() else {
        eprintln!("helios: no Wayland compositor found");
        std::process::exit(1);
    };
    let titulo = es.titulo.clone();
    let (w0, h0) = (es.ancho, es.alto);
    let mut st = Ventana::nueva(es, pasos, json, imagenes, creciendo, rincon);
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let _reg = conn.display().get_registry(&qh, ());
    if queue.roundtrip(&mut st).is_err() {
        std::process::exit(1);
    }
    let Some(comp) = st.compositor.clone() else {
        eprintln!("helios: the compositor has no wl_compositor");
        std::process::exit(1);
    };
    let sup = comp.create_surface(&qh, ());
    // **Un widget nace en una CAPA del escritorio, no en una ventana.** Lo
    // pidio Moebius el 28-dic. La escena, el pintor y el estado son los mismos:
    // lo que cambia es el envoltorio de Wayland.
    let mut xdg = None;
    if let Some(r) = st.rincon {
        let Some(capa) = st.capa.clone() else {
            eprintln!(
                "helios: the compositor has no wlr-layer-shell, so a scene cannot be \
                 anchored to the desktop. It still opens as a window without «--widget»."
            );
            std::process::exit(1);
        };
        let cs = capa.get_layer_surface(
            &sup,
            None,
            // **Bottom y no Overlay**: un widget vive en el escritorio, por
            // encima del fondo y por DEBAJO de las ventanas. En Overlay taparia
            // lo que se esta usando, que es justo lo contrario de un widget.
            zwlr_layer_shell_v1::Layer::Bottom,
            "helios-widget".into(),
            &qh,
            (),
        );
        cs.set_size(w0, h0);
        let (arriba, abajo, izq, der) = r.lados();
        let mut anclas = Anchor::empty();
        for (si, cual) in [
            (arriba, Anchor::Top),
            (abajo, Anchor::Bottom),
            (izq, Anchor::Left),
            (der, Anchor::Right),
        ] {
            if si {
                anclas |= cual;
            }
        }
        cs.set_anchor(anclas);
        let (ma, md, mb, mi) = r.margenes();
        cs.set_margin(ma, md, mb, mi);
        // **Cero, no -1**: cero es «no reservo sitio para mi, pero respeto el
        // que han reservado otros», asi que el widget se coloca dentro de lo
        // que dejan las barras en vez de debajo de ellas.
        cs.set_exclusive_zone(0);
        // Un widget no roba el teclado: lo que se escribe es para la ventana
        // que tenga el foco, no para el reloj del rincon.
        cs.set_keyboard_interactivity(KeyboardInteractivity::None);
        st.capa_sup = Some(cs);
    } else {
        let Some(wm) = st.wm.clone() else {
            eprintln!("helios: the compositor has no xdg-shell");
            std::process::exit(1);
        };
        let xs = wm.get_xdg_surface(&sup, &qh, ());
        let top = xs.get_toplevel(&qh, ());
        top.set_title(titulo);
        top.set_app_id("helios".into());
        top.set_min_size(VENTANA_MIN_W, VENTANA_MIN_H);
        // **Que la barra de titulo la ponga el compositor.** Lo pidio Moebius
        // el 29-dic: una ventana como la de cualquier programa, que se mueva,
        // se maximice y se cierre. A quien no lo pide, labwc le supone un marco
        // propio y no le dibuja ninguno.
        if let Some(m) = &st.marcos {
            let d = m.get_toplevel_decoration(&top, &qh, ());
            d.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
            st.marco = Some(d);
        }
        st.toplevel = Some(top);
        xdg = Some(xs);
    }
    sup.commit();
    // The card takes the window here, before the first configure, so that the
    // very first frame is already drawn on it. Everything this can fail at
    // leaves `None`, which is the CPU painter.
    #[cfg(feature = "gpu")]
    {
        st.gpu = helios::tarjeta::Grafico::nuevo(&conn, &sup, w0, h0, st.dmabuf);
        dice_la_tarjeta(st.gpu.as_ref().map(|g| g.nombre.as_str()), st.dmabuf);
    }
    #[cfg(not(feature = "gpu"))]
    dice_la_tarjeta(None, st.dmabuf);
    st.superficie = Some(sup);
    st.xdg = xdg;
    st.pendiente = (w0 as i32, h0 as i32);
    // **La marca de que este widget esta puesto.** Es la lista que lee
    // `--quitar-widgets`, que es lo unico que lo puede quitar: ver
    // `helios::widget`.
    let marca = st
        .rincon
        .and_then(|r| helios::widget::apuntate(std::process::id(), r, &st.es.titulo));
    if queue.roundtrip(&mut st).is_err() {
        std::process::exit(1);
    }

    // A still scene is drawn once and then only when the window changes: a
    // dial that does not move must not cost a core to show.
    //
    // An animated one is drawn as fast as it can be, with no frame callback
    // and no waiting for the monitor: **Moebius asked for it that way**
    // (27-dic). A meter that showed the refresh rate would be measuring the
    // monitor, and what he wants to see is what the machine can do.
    // A running «reloj» is the third case: the scene is still, but what it
    // shows changes with nobody touching it. Twenty frames a second is enough
    // for a stopwatch written in tenths, and the repaint only happens on the
    // frames where the tenth actually changed.
    const ANDANDO: i32 = 50;
    // The stopwatch's own clock. NOT `Medidas::t`, which only moves when a
    // frame is drawn: a window that repaints because the time changed, and
    // whose time changes because it repainted, is a window whose stopwatch
    // never starts.
    let abierta = Instant::now();
    // **Un `SIGTERM` tiene que SALIR del bucle, no matar el proceso**, o la
    // marca de este widget se queda en la carpeta y `--widgets` enseña uno que
    // ya no esta. Es lo que manda `--quitar-widgets`.
    if st.rincon.is_some() {
        unsafe {
            libc::signal(
                libc::SIGTERM,
                manejar_sigterm as *const () as libc::sighandler_t,
            );
            libc::signal(
                libc::SIGINT,
                manejar_sigterm as *const () as libc::sighandler_t,
            );
        }
    }
    while !st.hecho && !SE_VA.load(std::sync::atomic::Ordering::Relaxed) {
        let espera = if st.animada {
            16
        } else if st.estado.en_marcha() || st.mandos_en_marcha() {
            // Un control encendiendose: 83 ms, que a este paso son diez pasos.
            8
        } else if st.repite.is_some() {
            10
        } else if st.estado.andando()
            || st.estado.escribiendo()
            || st.creciendo.is_some()
            || st.estado.escucha_algo()
            || st.hijo.is_some()
            || st.permiso.is_some()
        {
            // Lo que llega de fuera sin pasar por el compositor: una zona, lo
            // que dice otra ventana, la escena afinada, un permiso.
            ANDANDO
        } else {
            1000
        };
        let _ = conn.flush();
        if let Some(guard) = queue.prepare_read() {
            let mut pfd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let n = unsafe { libc::poll(&mut pfd, 1, espera) };
            if n > 0 && pfd.revents & libc::POLLIN != 0 {
                // A compositor that went away reads as «there is something»
                // for ever. Without this, Helios spins on a dead socket
                // printing one line per turn: measured here, a seven gigabyte
                // log from one closed window.
                if !leido(guard.read()) {
                    break;
                }
            } else {
                drop(guard);
            }
        }
        // **La hora antes que las teclas**: si no, al cronometro que se pone en
        // marcha en esta vuelta se le cuenta lo que se llevaba esperando.
        st.avanza(abierta.elapsed().as_secs_f32());
        if queue.dispatch_pending(&mut st).is_err() {
            break;
        }
        if st.vuelta(abierta.elapsed().as_secs_f32()) {
            st.pintar();
        }
    }
    // Y al cerrar, otra vez: es lo que guarda los segundos de un «reloj»,
    // que avanza sin que nadie pulse nada.
    if st.sucio {
        st.recuerda();
    }
    // Cerrada a medio crecer: nadie va a volver a leer estos dos.
    if let Some((f, _)) = st.creciendo.take() {
        let _ = std::fs::remove_file(f.with_extension("fin"));
        let _ = std::fs::remove_file(f);
    }
    // La marca se va con el widget: una lista de widgets con uno que ya no esta
    // es peor que no tener lista.
    if let Some(m) = marca {
        let _ = std::fs::remove_file(m);
    }
    if let Some(c) = st.capa_sup.take() {
        c.destroy();
    }
    if let Some(t) = st.toplevel.take() {
        t.destroy();
    }
    if let Some(x) = st.xdg.take() {
        x.destroy();
    }
    if let Some(s) = st.superficie.take() {
        s.destroy();
    }
    let _ = conn.flush();
}

impl Dispatch<wl_registry::WlRegistry, ()> for Ventana {
    fn event(
        st: &mut Self,
        reg: &wl_registry::WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Ventana>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = ev
        {
            match interface.as_str() {
                "wl_compositor" => st.compositor = Some(reg.bind(name, version.min(4), qh, ())),
                "wl_shm" => st.shm = Some(reg.bind(name, 1, qh, ())),
                "xdg_wm_base" => st.wm = Some(reg.bind(name, version.min(2), qh, ())),
                "zxdg_decoration_manager_v1" => st.marcos = Some(reg.bind(name, 1, qh, ())),
                // Solo hace falta para anclarse: una ventana normal no la usa,
                // y un compositor sin ella sigue abriendo ventanas.
                "zwlr_layer_shell_v1" => st.capa = Some(reg.bind(name, version.min(4), qh, ())),
                "wl_seat" if st.seat.is_none() => {
                    st.seat = Some(reg.bind(name, version.min(5), qh, ()))
                }
                // La pantalla, para no pedir una ventana que no cabe en ella.
                // Solo la PRIMERA: con dos monitores, la ventana sale en uno,
                // y el compositor manda de todas formas con su `configure`.
                "wl_output" if st.salida.is_none() => {
                    st.salida = Some(reg.bind(name, version.min(2), qh, ()));
                }
                // Not bound, only noted: Vulkan is the one that uses it, and
                // it does so through libwayland on its own. What Helios needs
                // to know is whether it is there at all.
                "zwp_linux_dmabuf_v1" => st.dmabuf = true,
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Ventana {
    fn event(
        _: &mut Self,
        wm: &xdg_wm_base::XdgWmBase,
        ev: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Ventana>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = ev {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Ventana {
    fn event(
        st: &mut Self,
        xs: &xdg_surface::XdgSurface,
        ev: xdg_surface::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Ventana>,
    ) {
        if let xdg_surface::Event::Configure { serial } = ev {
            xs.ack_configure(serial);
            st.configurar(qh);
        }
    }
}

/// Si entre estos estados de una ventana hay uno que le fija el tamaño.
///
/// Vienen como enteros de 32 bits en el orden de bytes de la maquina.
pub fn la_manda_el_compositor(estados: &[u8]) -> bool {
    use xdg_toplevel::State;
    let fijan = [
        State::Maximized,
        State::Fullscreen,
        State::TiledLeft,
        State::TiledRight,
        State::TiledTop,
        State::TiledBottom,
    ];
    estados
        .as_chunks::<4>()
        .0
        .iter()
        .filter_map(|b| State::try_from(u32::from_ne_bytes(*b)).ok())
        .any(|s| fijan.contains(&s))
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Ventana {
    fn event(
        st: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        ev: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Ventana>,
    ) {
        match ev {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                st.fija = la_manda_el_compositor(&states);
                st.pendiente = (
                    if width > 0 {
                        width.max(VENTANA_MIN_W)
                    } else {
                        0
                    },
                    if height > 0 {
                        height.max(VENTANA_MIN_H)
                    } else {
                        0
                    },
                );
            }
            xdg_toplevel::Event::Close => st.hecho = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Ventana {
    fn event(
        st: &mut Self,
        seat: &wl_seat::WlSeat,
        ev: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Ventana>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = ev
        {
            // **Un raton que se desenchufa se lleva el suyo**: el de antes no
            // vuelve a decir nada aunque se enchufe otro, y una ventana que
            // guardara el viejo se quedaria sorda hasta cerrarla.
            if !caps.contains(wl_seat::Capability::Keyboard) {
                if let Some(t) = st.teclado.take() {
                    t.release();
                }
                st.repite = None;
            }
            if !caps.contains(wl_seat::Capability::Pointer) {
                if let Some(r) = st.raton.take() {
                    r.release();
                    st.mueve_el_raton(None);
                }
            }
            if caps.contains(wl_seat::Capability::Keyboard) && st.teclado.is_none() {
                st.teclado = Some(seat.get_keyboard(qh, ()));
            }
            // Always, and not only when the scene opened with something to
            // press: Ctrl+click points at any shape, and the buttons may come
            // with a later zone or with a change to the scene.
            if caps.contains(wl_seat::Capability::Pointer) && st.raton.is_none() {
                st.raton = Some(seat.get_pointer(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Ventana {
    fn event(
        st: &mut Self,
        _: &wl_pointer::WlPointer,
        ev: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Ventana>,
    ) {
        match ev {
            // Enter carries the position too, so a click on a window that was
            // not under the pointer a moment ago still lands where it was
            // aimed.
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            }
            | wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => st.mueve_el_raton(Some((surface_x as f32, surface_y as f32))),
            wl_pointer::Event::Leave { .. } => st.mueve_el_raton(None),
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(wl_pointer::ButtonState::Released),
                ..
            } if button == BTN_LEFT => st.suelta(),
            wl_pointer::Event::Axis {
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value,
                ..
            } => {
                if st.rueda_a_los_mandos(value as f32 / 15.0) {
                    return;
                }
                let (x, y) = st.donde;
                let el = helios::estado::pulsado(&st.puesta, &st.estado, x, y).cloned();
                let lineas = (value / 5.0).round() as i32;
                if let Some(el) = el {
                    st.repinta |= st.estado.rueda(&el, lineas);
                }
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } if button == BTN_LEFT => {
                let (x, y) = st.donde;
                // **Con Control se señala, y entonces no se pulsa**: pulsar y
                // señalar a la vez con el mismo clic es pulsar una tecla que
                // solo se queria enseñar.
                if st.ctrl {
                    st.senala_en(x, y);
                } else {
                    if st.boton_a_los_mandos(true) {
                        return;
                    }
                    st.estado.aprieta(true);
                    st.repinta = true;
                    st.pulsa_en(x, y);
                }
            }
            _ => {}
        }
    }
}

/// El mapa de teclas que manda el compositor, que llega como un fichero.
fn mapa_de(fd: &std::os::fd::OwnedFd, tam: u32) -> Option<String> {
    // Mas que esto no es un mapa de teclas.
    let tam = (tam as usize).min(4 << 20);
    let mut b = vec![0u8; tam];
    // SAFETY: `b` mide `tam`. Se lee por sitio, sin mover el cursor de un
    // descriptor que comparten todos los clientes.
    let n = unsafe { libc::pread(fd.as_raw_fd(), b.as_mut_ptr().cast(), tam, 0) };
    b.truncate(usize::try_from(n).ok()?);
    String::from_utf8(b).ok()
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Ventana {
    fn event(
        st: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        ev: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Ventana>,
    ) {
        // El Super no es una tecla mas: la ventana tiene que SABER si esta
        // pulsado, y eso lo dice `modifiers`, que llega aparte de las teclas.
        if let wl_keyboard::Event::Modifiers {
            mods_depressed,
            mods_latched,
            mods_locked,
            group,
            ..
        } = ev
        {
            st.logo = mods_depressed & MOD_LOGO != 0;
            st.ctrl = mods_depressed & MOD_CTRL != 0;
            st.mayus = mods_depressed & ventana_mandos::MOD_MAYUS != 0;
            if let Some(t) = st.letras.as_mut() {
                t.modificadores(mods_depressed, mods_latched, mods_locked, group);
            }
            return;
        }
        if let wl_keyboard::Event::Keymap {
            format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
            fd,
            size,
        } = &ev
        {
            st.letras = mapa_de(fd, *size).and_then(|m| helios::teclado::Teclado::nuevo(&m));
            return;
        }
        if let wl_keyboard::Event::Leave { .. } = ev {
            st.repite = None;
            return;
        }
        if let wl_keyboard::Event::Key {
            key,
            state: WEnum::Value(s),
            ..
        } = ev
        {
            if s == wl_keyboard::KeyState::Released {
                if st.repite.is_some_and(|(k, _)| k == key) {
                    st.repite = None;
                }
                return;
            }
            // Con el Control o el Super puestos una tecla no se escribe.
            if st.estado.escribiendo() && !st.logo && st.ctrl {
                st.tecla_a_los_mandos(key);
                return;
            }
            if st.estado.escribiendo() && !st.logo && ![KEY_ENTER_WL, KEY_TAB_WL].contains(&key) {
                st.repite = Some((key, Instant::now() + Duration::from_millis(450)));
            }
            if s == wl_keyboard::KeyState::Pressed {
                match (st.logo, afina_o_deshace(key)) {
                    (true, Some(1)) => st.afina(),
                    (true, Some(_)) => st.deshace(),
                    (true, None) if key == KEY_S_WL => st.guarda_como_programa(),
                    (true, None) if key == KEY_A_WL => st.ancla_en_el_escritorio(),
                    _ if key == KEY_ESC_WL => st.hecho = true,
                    _ => st.pulsa_tecla(key),
                }
            }
        }
    }
}

wayland_client::delegate_noop!(Ventana: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(Ventana: ignore wl_region::WlRegion);
wayland_client::delegate_noop!(Ventana: ignore ZxdgDecorationManagerV1);
// Si contesta que el marco es nuestro se queda sin el, como hasta ahora: no hay
// otro que ponerle.
wayland_client::delegate_noop!(Ventana: ignore ZxdgToplevelDecorationV1);
wayland_client::delegate_noop!(Ventana: ignore ZwlrLayerShellV1);
wayland_client::delegate_noop!(Ventana: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(Ventana: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(Ventana: ignore wl_surface::WlSurface);
/// **La ventana no puede ser mas grande que la pantalla.** Desde que el modelo
/// mide la escena, su tamaño es el de lo que dibujo, y una escena grande
/// pedia una ventana que no cabe en el monitor: el compositor la recorta y lo
/// que se pierde es justo el borde de abajo.
/// **La capa de un widget.** El `configure` dice el tamaño que el compositor le
/// da, igual que el de una ventana, y `closed` es que el escritorio se lo
/// lleva: un widget que siguiera dibujando contra una capa cerrada es un
/// proceso que no se entera de que ya no esta en pantalla.
impl Dispatch<ZwlrLayerSurfaceV1, ()> for Ventana {
    fn event(
        st: &mut Self,
        cs: &ZwlrLayerSurfaceV1,
        ev: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Ventana>,
    ) {
        match ev {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                cs.ack_configure(serial);
                // **Un cero es «el que pediste»**, no «ninguno»: la capa
                // contesta cero en el lado que no fija, y tomarlo al pie de la
                // letra deja el widget sin superficie.
                if width > 0 {
                    st.pendiente.0 = width as i32;
                }
                if height > 0 {
                    st.pendiente.1 = height as i32;
                }
                st.configurar(qh);
            }
            zwlr_layer_surface_v1::Event::Closed => st.hecho = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for Ventana {
    fn event(
        st: &mut Self,
        _: &wl_output::WlOutput,
        ev: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Ventana>,
    ) {
        if let wl_output::Event::Mode {
            flags,
            width,
            height,
            ..
        } = ev
        {
            if flags == wayland_client::WEnum::Value(wl_output::Mode::Current) {
                st.pantalla = Some((width, height));
            }
        }
    }
}
wayland_client::delegate_noop!(Ventana: ignore wl_buffer::WlBuffer);

/// Keeps `color_de` reachable: the box uses the scene's own colour parser for
/// nothing yet, and the tests below check they agree.
#[allow(unused_imports)]
use color_de as _color_de;

#[cfg(test)]
#[path = "../cliente_tests.rs"]
mod tests;
