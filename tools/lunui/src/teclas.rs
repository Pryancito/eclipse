//! El **teclado**: de un codigo de tecla de Linux a una letra, sin nada de C.
//!
//! Este es el sitio donde LunUI se separa de lo que hace todo el mundo. Un
//! cliente de Wayland recibe del compositor un **mapa de teclado XKB** por un
//! descriptor de fichero, y lo normal es dárselo a `libxkbcommon`, que es C: con
//! ella se acaban el musl estatico y el «ninguna biblioteca del sistema» que son
//! media razon de ser de los `lunar*`. Helios puede permitírsela porque su
//! binario es gnu dinamico; `lunarbar` no, y por eso hasta hoy adivinaba las
//! teclas por su codigo (`tools/lunarbar/src/keys.rs`), lo que deja fuera **la
//! ñ, los acentos y toda la puntuacion** de un teclado español.
//!
//! Aqui el mapa se lee con **kbvm** (MIT/Apache-2.0,
//! <https://github.com/mahkoh/kbvm>), que es la especificacion XKB implementada
//! en Rust puro, del autor del compositor Jay. Medido: entra con tres
//! dependencias mas, ninguna `-sys`, y **cruza a musl**.
//!
//! Lo que hace falta de XKB para un cliente son cuatro cosas, y estan todas:
//! leer el mapa, guardar los modificadores que el compositor va diciendo,
//! preguntar que simbolos da una tecla con esos modificadores, y convertir el
//! simbolo en texto.

use ferroui_base::input::{Key, PhysicalKey, RawInputModifiers};
use kbvm::lookup::LookupTable;
use kbvm::xkb::compose::{ComposeTable, FeedResult, State as ComposeState};
use kbvm::xkb::diagnostic::Diagnostic;
use kbvm::xkb::rmlvo::Group;
use kbvm::xkb::Context;
use kbvm::{Components, GroupIndex, Keycode, Keysym, ModifierMask};
use std::sync::Arc;

/// El teclado de un asiento: su mapa y el estado de sus modificadores.
pub struct Teclado {
    tabla: LookupTable,
    estado: Components,
    /// La tabla de composicion (teclas muertas y `Compose`) y por donde va la
    /// secuencia de ahora. `None` si no hay ninguna tabla, y entonces una
    /// tecla muerta no escribe nada.
    composicion: Option<(Arc<ComposeTable>, ComposeState)>,
}

impl Teclado {
    /// Lee el mapa de teclado que mando el compositor (el contenido del
    /// descriptor de `wl_keyboard.keymap`, en formato `XKB_V1`).
    ///
    /// `None` si el mapa no se puede leer; el que llama se queda sin teclado,
    /// que es mejor que escribir letras equivocadas.
    pub fn del_mapa(bytes: &[u8]) -> Option<Teclado> {
        let contexto = Context::default();
        // Los avisos del compilador de mapas se recogen y se tiran: un mapa con
        // avisos funciona, y aqui no hay a quien enseñarselos.
        let mut avisos: Vec<Diagnostic> = Vec::new();
        let mapa = contexto.keymap_from_bytes(&mut avisos, None, bytes).ok()?;
        let composicion = tabla_de_composicion(&contexto).map(|tabla| {
            let estado = tabla.create_state();
            (tabla, estado)
        });
        Some(Teclado {
            tabla: mapa.to_builder().build_lookup_table(),
            estado: Components::default(),
            composicion,
        })
    }

    /// Pasa una tecla pulsada por la tabla de composicion y dice que escribe
    /// **de verdad**: `texto` es lo que escribiria ella sola
    /// ([`Teclado::texto`]).
    ///
    /// Es lo que hace que `´` y luego `a` escriban `á`: la tecla muerta no
    /// escribe nada y deja la secuencia abierta, y la siguiente la cierra con
    /// la letra compuesta. Una secuencia que no lleva a nada (`´` y luego `q`)
    /// se tira entera, que es lo que hace cualquier escritorio.
    pub fn componer(&mut self, simbolo: Option<Keysym>, texto: Option<String>) -> Option<String> {
        let (Some((tabla, estado)), Some(simbolo)) = (self.composicion.as_mut(), simbolo) else {
            return texto;
        };
        match tabla.feed(estado, simbolo) {
            None => texto,
            Some(FeedResult::Pending) | Some(FeedResult::Aborted) => None,
            Some(FeedResult::Composed { string, keysym }) => string
                .map(str::to_string)
                .or_else(|| keysym.and_then(|k| k.char()).map(|c| c.to_string())),
        }
    }

    /// Si hay una secuencia de composicion a medias (una tecla muerta pulsada
    /// y esperando la letra).
    pub fn componiendo(&self) -> bool {
        self.composicion
            .as_ref()
            .is_some_and(|(tabla, estado)| *estado != tabla.create_state())
    }

    /// Un mapa construido a partir de los nombres de XKB (`es`, `us`...), que es
    /// lo que hace un compositor.
    ///
    /// Un `lunar*` no usa esto, porque su mapa se lo da el compositor; esta para
    /// los tests y para un programa que tenga que teclear por su cuenta.
    pub fn de_nombres(disposicion: &str) -> Option<Teclado> {
        // Pasando por el texto, que es el camino que recorre un mapa de verdad:
        // el compositor lo formatea y el cliente lo lee.
        Teclado::del_mapa(mapa_de_nombres(disposicion).as_bytes())
    }

    /// Guarda los modificadores que acaba de decir `wl_keyboard.modifiers`.
    ///
    /// El compositor manda el estado entero cada vez, no los cambios, asi que
    /// esto se limita a copiarlo y recalcular lo efectivo.
    pub fn modificadores(&mut self, pulsados: u32, enganchados: u32, fijos: u32, grupo: u32) {
        self.estado.mods_pressed = ModifierMask(pulsados);
        self.estado.mods_latched = ModifierMask(enganchados);
        self.estado.mods_locked = ModifierMask(fijos);
        self.estado.group_locked = GroupIndex(grupo);
        self.estado.update_effective();
    }

    /// La mascara de modificadores de XKB tal como esta ahora, que es lo que
    /// hay que guardar con un evento para saber luego con que se pulso.
    pub fn mascara(&self) -> u32 {
        self.estado.mods.0
    }

    /// Los modificadores de ahora, en la forma de FerroUI.
    pub fn modificadores_ferroui(&self) -> RawInputModifiers {
        modificadores_de(self.estado.mods.0)
    }

    /// El simbolo que da una tecla con los modificadores de ahora.
    ///
    /// `codigo` es el de `wl_keyboard.key`, o sea el de evdev
    /// (`linux/input-event-codes.h`), **sin el desplazamiento de 8** que es
    /// convencion de X11: el que lo aplica es el cliente al hablar con XKB, y
    /// `Keycode::from_evdev` lo hace por nosotros.
    pub fn simbolo(&self, codigo: u32) -> Option<kbvm::Keysym> {
        let busqueda = self.tabla.lookup(
            self.estado.group,
            self.estado.mods,
            Keycode::from_evdev(codigo),
        );
        busqueda.into_iter().next().map(|s| s.keysym())
    }

    /// El texto que escribe una tecla, si escribe alguno.
    ///
    /// Las teclas que no son letras (las flechas, el tabulador, las de funcion)
    /// no dan texto y devuelven `None`; una tecla muerta tampoco, porque lo que
    /// escribe depende de la siguiente.
    pub fn texto(&self, codigo: u32) -> Option<String> {
        let simbolo = self.simbolo(codigo)?;
        let letra = simbolo.char()?;
        // Los controles (retroceso, escape, intro) tienen caracter asignado en
        // XKB, y meterlos en un campo de texto escribiria basura.
        if letra.is_control() {
            return None;
        }
        Some(letra.to_string())
    }
}

ferroui_base::ferro_thread_local! {
    /// La tabla de composicion se lee una vez por hilo: son miles de reglas, y
    /// un mapa de teclado nuevo (al cambiar de disposicion) no la cambia.
    static COMPOSICION: std::cell::OnceCell<Option<Arc<ComposeTable>>> = const { std::cell::OnceCell::new() };
}

/// El respaldo de las teclas muertas, para un sistema sin `libx11-data`.
const COMPOSICION_DE_RESPALDO: &str = include_str!("composicion-de-respaldo.txt");

/// La tabla de composicion del sistema, la misma que usan GTK y Qt.
///
/// Por orden: la del idioma del entorno (que respeta `~/.XCompose` y
/// `XCOMPOSEFILE`), la de `en_US.UTF-8` si el idioma es `C` o no tiene tabla,
/// y por ultimo la de respaldo que va dentro del binario. Sin la ultima, en un
/// sistema sin `/usr/share/X11/locale` las teclas muertas no escribirian nada.
fn tabla_de_composicion(contexto: &Context) -> Option<Arc<ComposeTable>> {
    COMPOSICION.with(|celda| {
        celda
            .get_or_init(|| {
                let del_entorno = contexto.compose_table_builder();
                if let Some(tabla) = del_entorno.build(&mut Vec::<Diagnostic>::new()) {
                    return Some(Arc::new(tabla));
                }
                let mut en_utf8 = contexto.compose_table_builder();
                en_utf8.locale("en_US.UTF-8");
                if let Some(tabla) = en_utf8.build(&mut Vec::<Diagnostic>::new()) {
                    return Some(Arc::new(tabla));
                }
                let mut respaldo = contexto.compose_table_builder();
                respaldo.buffer(COMPOSICION_DE_RESPALDO);
                respaldo.build(&mut Vec::<Diagnostic>::new()).map(Arc::new)
            })
            .clone()
    })
}

/// El texto de un mapa de teclado XKB, construido a partir de los nombres de
/// XKB (`es`, `us`...).
///
/// Es lo que un **compositor** manda a sus clientes por `wl_keyboard.keymap`,
/// asi que esto le sirve a Helios, y a los tests para teclear de verdad. Un
/// cliente normal no lo necesita: su mapa se lo dan hecho.
pub fn mapa_de_nombres(disposicion: &str) -> String {
    let contexto = Context::default();
    let mut avisos: Vec<Diagnostic> = Vec::new();
    let grupos: Vec<Group<'_>> = Group::from_layouts_and_variants(disposicion, "").collect();
    let mapa = contexto.keymap_from_names(&mut avisos, None, None, Some(&grupos), None);
    mapa.format().to_string()
}

/// Los modificadores tal como los quiere FerroUI.
///
/// Los bits que manda `wl_keyboard.modifiers` son los de XKB, y su orden lo
/// fija el mapa; en los mapas de `xkeyboard-config`, que son los que usa todo
/// el mundo, son siempre estos cuatro primeros y `Mod1` es Alt.
pub fn modificadores_de(mascara: u32) -> RawInputModifiers {
    const SHIFT: u32 = 1 << 0;
    const CONTROL: u32 = 1 << 2;
    const ALT: u32 = 1 << 3;
    const LOGO: u32 = 1 << 6;

    let mut mods = RawInputModifiers::NONE;
    if mascara & SHIFT != 0 {
        mods |= RawInputModifiers::SHIFT;
    }
    if mascara & CONTROL != 0 {
        mods |= RawInputModifiers::CONTROL;
    }
    if mascara & ALT != 0 {
        mods |= RawInputModifiers::ALT;
    }
    if mascara & LOGO != 0 {
        // La de Windows. FerroUI la llama META, como macOS.
        mods |= RawInputModifiers::META;
    }
    mods
}

/// La tecla **logica** que FerroUI entiende, sacada del simbolo de XKB.
///
/// Es la tecla por la que pregunta un atajo (`Ctrl+C` es `Key::C` aunque la
/// letra venga de un teclado Dvorak), no la posicion fisica. Lo que no esta en
/// la lista es `Key::None`, que es lo correcto: FerroUI mira entonces el texto,
/// y una tecla sin nombre no debe hacerse pasar por otra.
pub fn tecla_logica(simbolo: Keysym) -> Key {
    use kbvm::syms;

    match simbolo {
        syms::Return | syms::KP_Enter => Key::Return,
        syms::BackSpace => Key::Back,
        syms::Tab | syms::ISO_Left_Tab => Key::Tab,
        syms::Escape => Key::Escape,
        syms::space => Key::Space,
        syms::Delete | syms::KP_Delete => Key::Delete,
        syms::Insert | syms::KP_Insert => Key::Insert,
        syms::Home | syms::KP_Home => Key::Home,
        syms::End | syms::KP_End => Key::End,
        syms::Prior | syms::KP_Prior => Key::PageUp,
        syms::Next | syms::KP_Next => Key::PageDown,
        syms::Left | syms::KP_Left => Key::Left,
        syms::Right | syms::KP_Right => Key::Right,
        syms::Up | syms::KP_Up => Key::Up,
        syms::Down | syms::KP_Down => Key::Down,
        syms::Caps_Lock => Key::CapsLock,
        syms::Print => Key::Print,
        syms::Pause => Key::Pause,
        syms::F1 => Key::F1,
        syms::F2 => Key::F2,
        syms::F3 => Key::F3,
        syms::F4 => Key::F4,
        syms::F5 => Key::F5,
        syms::F6 => Key::F6,
        syms::F7 => Key::F7,
        syms::F8 => Key::F8,
        syms::F9 => Key::F9,
        syms::F10 => Key::F10,
        syms::F11 => Key::F11,
        syms::F12 => Key::F12,
        _ => por_la_letra(simbolo),
    }
}

/// Las letras y los numeros salen de la letra del simbolo, no de una lista de
/// cien entradas: `Key::A` es la A en cualquier disposicion.
fn por_la_letra(simbolo: Keysym) -> Key {
    let Some(letra) = simbolo.char() else {
        return Key::None;
    };
    match letra.to_ascii_lowercase() {
        'a'..='z' => {
            let paso = letra.to_ascii_lowercase() as u8 - b'a';
            // Las veintiseis van seguidas en el enum, igual que en WPF.
            Key::from_value(Key::A as i32 + i32::from(paso)).unwrap_or(Key::None)
        }
        '0'..='9' => {
            let paso = letra as u8 - b'0';
            Key::from_value(Key::D0 as i32 + i32::from(paso)).unwrap_or(Key::None)
        }
        _ => Key::None,
    }
}

/// La tecla **fisica**: la posicion en el teclado, sin mirar la disposicion.
///
/// Es la otra mitad de [`tecla_logica`], y hace falta para lo que pregunta por
/// la POSICION y no por la letra: las WASD de un juego siguen siendo el rombo
/// de la izquierda en AZERTY, y un atajo que se eligio por donde cae la tecla
/// no debe moverse al cambiar de mapa.
///
/// El codigo es el de evdev, el mismo que manda `wl_keyboard.key`, y los
/// nombres de FerroUI son **los codigos del W3C**
/// (<https://www.w3.org/TR/uievents-code/>). La tabla se genero de
/// `/usr/include/linux/input-event-codes.h`, asi que cada numero lleva al lado
/// el `KEY_*` del que salio: si alguno baila, se ve leyendo.
///
/// **Una tecla que no este en la tabla es [`PhysicalKey::None`]**, igual que en
/// `tecla_logica`: hacer pasar una posicion por otra es peor que no saberla,
/// porque un atajo acabaria disparando con la tecla de al lado.
///
/// `KEY_KPCOMMA` y `KEY_KPJPCOMMA` dan los dos `NumPadComma`, y `KEY_WWW` y
/// `KEY_HOMEPAGE` los dos `BrowserHome`: en el W3C esas parejas son una sola
/// tecla, y los teclados que las traen no traen las dos.
pub fn tecla_fisica(codigo: u32) -> PhysicalKey {
    match codigo {
        1 => PhysicalKey::Escape,               // KEY_ESC
        2 => PhysicalKey::Digit1,               // KEY_1
        3 => PhysicalKey::Digit2,               // KEY_2
        4 => PhysicalKey::Digit3,               // KEY_3
        5 => PhysicalKey::Digit4,               // KEY_4
        6 => PhysicalKey::Digit5,               // KEY_5
        7 => PhysicalKey::Digit6,               // KEY_6
        8 => PhysicalKey::Digit7,               // KEY_7
        9 => PhysicalKey::Digit8,               // KEY_8
        10 => PhysicalKey::Digit9,              // KEY_9
        11 => PhysicalKey::Digit0,              // KEY_0
        12 => PhysicalKey::Minus,               // KEY_MINUS
        13 => PhysicalKey::Equal,               // KEY_EQUAL
        14 => PhysicalKey::Backspace,           // KEY_BACKSPACE
        15 => PhysicalKey::Tab,                 // KEY_TAB
        16 => PhysicalKey::Q,                   // KEY_Q
        17 => PhysicalKey::W,                   // KEY_W
        18 => PhysicalKey::E,                   // KEY_E
        19 => PhysicalKey::R,                   // KEY_R
        20 => PhysicalKey::T,                   // KEY_T
        21 => PhysicalKey::Y,                   // KEY_Y
        22 => PhysicalKey::U,                   // KEY_U
        23 => PhysicalKey::I,                   // KEY_I
        24 => PhysicalKey::O,                   // KEY_O
        25 => PhysicalKey::P,                   // KEY_P
        26 => PhysicalKey::BracketLeft,         // KEY_LEFTBRACE
        27 => PhysicalKey::BracketRight,        // KEY_RIGHTBRACE
        28 => PhysicalKey::Enter,               // KEY_ENTER
        29 => PhysicalKey::ControlLeft,         // KEY_LEFTCTRL
        30 => PhysicalKey::A,                   // KEY_A
        31 => PhysicalKey::S,                   // KEY_S
        32 => PhysicalKey::D,                   // KEY_D
        33 => PhysicalKey::F,                   // KEY_F
        34 => PhysicalKey::G,                   // KEY_G
        35 => PhysicalKey::H,                   // KEY_H
        36 => PhysicalKey::J,                   // KEY_J
        37 => PhysicalKey::K,                   // KEY_K
        38 => PhysicalKey::L,                   // KEY_L
        39 => PhysicalKey::Semicolon,           // KEY_SEMICOLON
        40 => PhysicalKey::Quote,               // KEY_APOSTROPHE
        41 => PhysicalKey::Backquote,           // KEY_GRAVE
        42 => PhysicalKey::ShiftLeft,           // KEY_LEFTSHIFT
        43 => PhysicalKey::Backslash,           // KEY_BACKSLASH
        44 => PhysicalKey::Z,                   // KEY_Z
        45 => PhysicalKey::X,                   // KEY_X
        46 => PhysicalKey::C,                   // KEY_C
        47 => PhysicalKey::V,                   // KEY_V
        48 => PhysicalKey::B,                   // KEY_B
        49 => PhysicalKey::N,                   // KEY_N
        50 => PhysicalKey::M,                   // KEY_M
        51 => PhysicalKey::Comma,               // KEY_COMMA
        52 => PhysicalKey::Period,              // KEY_DOT
        53 => PhysicalKey::Slash,               // KEY_SLASH
        54 => PhysicalKey::ShiftRight,          // KEY_RIGHTSHIFT
        55 => PhysicalKey::NumPadMultiply,      // KEY_KPASTERISK
        56 => PhysicalKey::AltLeft,             // KEY_LEFTALT
        57 => PhysicalKey::Space,               // KEY_SPACE
        58 => PhysicalKey::CapsLock,            // KEY_CAPSLOCK
        59 => PhysicalKey::F1,                  // KEY_F1
        60 => PhysicalKey::F2,                  // KEY_F2
        61 => PhysicalKey::F3,                  // KEY_F3
        62 => PhysicalKey::F4,                  // KEY_F4
        63 => PhysicalKey::F5,                  // KEY_F5
        64 => PhysicalKey::F6,                  // KEY_F6
        65 => PhysicalKey::F7,                  // KEY_F7
        66 => PhysicalKey::F8,                  // KEY_F8
        67 => PhysicalKey::F9,                  // KEY_F9
        68 => PhysicalKey::F10,                 // KEY_F10
        69 => PhysicalKey::NumLock,             // KEY_NUMLOCK
        70 => PhysicalKey::ScrollLock,          // KEY_SCROLLLOCK
        71 => PhysicalKey::NumPad7,             // KEY_KP7
        72 => PhysicalKey::NumPad8,             // KEY_KP8
        73 => PhysicalKey::NumPad9,             // KEY_KP9
        74 => PhysicalKey::NumPadSubtract,      // KEY_KPMINUS
        75 => PhysicalKey::NumPad4,             // KEY_KP4
        76 => PhysicalKey::NumPad5,             // KEY_KP5
        77 => PhysicalKey::NumPad6,             // KEY_KP6
        78 => PhysicalKey::NumPadAdd,           // KEY_KPPLUS
        79 => PhysicalKey::NumPad1,             // KEY_KP1
        80 => PhysicalKey::NumPad2,             // KEY_KP2
        81 => PhysicalKey::NumPad3,             // KEY_KP3
        82 => PhysicalKey::NumPad0,             // KEY_KP0
        83 => PhysicalKey::NumPadDecimal,       // KEY_KPDOT
        85 => PhysicalKey::Lang5,               // KEY_ZENKAKUHANKAKU
        86 => PhysicalKey::IntlBackslash,       // KEY_102ND
        87 => PhysicalKey::F11,                 // KEY_F11
        88 => PhysicalKey::F12,                 // KEY_F12
        89 => PhysicalKey::IntlRo,              // KEY_RO
        90 => PhysicalKey::Lang3,               // KEY_KATAKANA
        91 => PhysicalKey::Lang4,               // KEY_HIRAGANA
        92 => PhysicalKey::Convert,             // KEY_HENKAN
        93 => PhysicalKey::KanaMode,            // KEY_KATAKANAHIRAGANA
        94 => PhysicalKey::NonConvert,          // KEY_MUHENKAN
        95 => PhysicalKey::NumPadComma,         // KEY_KPJPCOMMA
        96 => PhysicalKey::NumPadEnter,         // KEY_KPENTER
        97 => PhysicalKey::ControlRight,        // KEY_RIGHTCTRL
        98 => PhysicalKey::NumPadDivide,        // KEY_KPSLASH
        99 => PhysicalKey::PrintScreen,         // KEY_SYSRQ
        100 => PhysicalKey::AltRight,           // KEY_RIGHTALT
        102 => PhysicalKey::Home,               // KEY_HOME
        103 => PhysicalKey::ArrowUp,            // KEY_UP
        104 => PhysicalKey::PageUp,             // KEY_PAGEUP
        105 => PhysicalKey::ArrowLeft,          // KEY_LEFT
        106 => PhysicalKey::ArrowRight,         // KEY_RIGHT
        107 => PhysicalKey::End,                // KEY_END
        108 => PhysicalKey::ArrowDown,          // KEY_DOWN
        109 => PhysicalKey::PageDown,           // KEY_PAGEDOWN
        110 => PhysicalKey::Insert,             // KEY_INSERT
        111 => PhysicalKey::Delete,             // KEY_DELETE
        113 => PhysicalKey::AudioVolumeMute,    // KEY_MUTE
        114 => PhysicalKey::AudioVolumeDown,    // KEY_VOLUMEDOWN
        115 => PhysicalKey::AudioVolumeUp,      // KEY_VOLUMEUP
        116 => PhysicalKey::Power,              // KEY_POWER
        117 => PhysicalKey::NumPadEqual,        // KEY_KPEQUAL
        119 => PhysicalKey::Pause,              // KEY_PAUSE
        121 => PhysicalKey::NumPadComma,        // KEY_KPCOMMA
        122 => PhysicalKey::Lang1,              // KEY_HANGEUL
        123 => PhysicalKey::Lang2,              // KEY_HANJA
        124 => PhysicalKey::IntlYen,            // KEY_YEN
        125 => PhysicalKey::MetaLeft,           // KEY_LEFTMETA
        126 => PhysicalKey::MetaRight,          // KEY_RIGHTMETA
        127 => PhysicalKey::ContextMenu,        // KEY_COMPOSE
        128 => PhysicalKey::BrowserStop,        // KEY_STOP
        129 => PhysicalKey::Again,              // KEY_AGAIN
        130 => PhysicalKey::Props,              // KEY_PROPS
        131 => PhysicalKey::Undo,               // KEY_UNDO
        132 => PhysicalKey::Select,             // KEY_FRONT
        133 => PhysicalKey::Copy,               // KEY_COPY
        134 => PhysicalKey::Open,               // KEY_OPEN
        135 => PhysicalKey::Paste,              // KEY_PASTE
        136 => PhysicalKey::Find,               // KEY_FIND
        137 => PhysicalKey::Cut,                // KEY_CUT
        138 => PhysicalKey::Help,               // KEY_HELP
        140 => PhysicalKey::LaunchApp2,         // KEY_CALC
        142 => PhysicalKey::Sleep,              // KEY_SLEEP
        143 => PhysicalKey::WakeUp,             // KEY_WAKEUP
        150 => PhysicalKey::BrowserHome,        // KEY_WWW
        155 => PhysicalKey::LaunchMail,         // KEY_MAIL
        156 => PhysicalKey::BrowserFavorites,   // KEY_BOOKMARKS
        157 => PhysicalKey::LaunchApp1,         // KEY_COMPUTER
        158 => PhysicalKey::BrowserBack,        // KEY_BACK
        159 => PhysicalKey::BrowserForward,     // KEY_FORWARD
        161 => PhysicalKey::Eject,              // KEY_EJECTCD
        163 => PhysicalKey::MediaTrackNext,     // KEY_NEXTSONG
        164 => PhysicalKey::MediaPlayPause,     // KEY_PLAYPAUSE
        165 => PhysicalKey::MediaTrackPrevious, // KEY_PREVIOUSSONG
        166 => PhysicalKey::MediaStop,          // KEY_STOPCD
        172 => PhysicalKey::BrowserHome,        // KEY_HOMEPAGE
        173 => PhysicalKey::BrowserRefresh,     // KEY_REFRESH
        179 => PhysicalKey::NumPadParenLeft,    // KEY_KPLEFTPAREN
        180 => PhysicalKey::NumPadParenRight,   // KEY_KPRIGHTPAREN
        183 => PhysicalKey::F13,                // KEY_F13
        184 => PhysicalKey::F14,                // KEY_F14
        185 => PhysicalKey::F15,                // KEY_F15
        186 => PhysicalKey::F16,                // KEY_F16
        187 => PhysicalKey::F17,                // KEY_F17
        188 => PhysicalKey::F18,                // KEY_F18
        189 => PhysicalKey::F19,                // KEY_F19
        190 => PhysicalKey::F20,                // KEY_F20
        191 => PhysicalKey::F21,                // KEY_F21
        192 => PhysicalKey::F22,                // KEY_F22
        193 => PhysicalKey::F23,                // KEY_F23
        194 => PhysicalKey::F24,                // KEY_F24
        217 => PhysicalKey::BrowserSearch,      // KEY_SEARCH
        226 => PhysicalKey::MediaSelect,        // KEY_MEDIA
        _ => PhysicalKey::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_tecla_fisica_es_la_posicion_y_no_la_letra() {
        // Las WASD: en un teclado español y en uno AZERTY son los mismos
        // codigos de evdev, y por eso un juego las pregunta asi.
        assert_eq!(tecla_fisica(17), PhysicalKey::W);
        assert_eq!(tecla_fisica(30), PhysicalKey::A);
        assert_eq!(tecla_fisica(31), PhysicalKey::S);
        assert_eq!(tecla_fisica(32), PhysicalKey::D);
        // La tecla de la ñ es la de `;` de un teclado americano: la POSICION es
        // Semicolon aunque escriba otra cosa, que es justo la diferencia con
        // `tecla_logica`, que para esa misma tecla da `Key::None`.
        assert_eq!(tecla_fisica(39), PhysicalKey::Semicolon);
        // Y las dos de cada par se distinguen, que es lo que no puede hacer la
        // tecla logica.
        assert_eq!(tecla_fisica(29), PhysicalKey::ControlLeft);
        assert_eq!(tecla_fisica(97), PhysicalKey::ControlRight);
        assert_eq!(tecla_fisica(42), PhysicalKey::ShiftLeft);
        assert_eq!(tecla_fisica(54), PhysicalKey::ShiftRight);
        // El 1 de arriba no es el 1 del teclado numerico.
        assert_eq!(tecla_fisica(2), PhysicalKey::Digit1);
        assert_eq!(tecla_fisica(79), PhysicalKey::NumPad1);
    }

    #[test]
    fn una_tecla_que_no_esta_en_la_tabla_no_se_hace_pasar_por_otra() {
        // El 0 no es ninguna tecla (`KEY_RESERVED`), y los codigos de los
        // botones del raton y de los mandos (0x100 en adelante) no son teclas
        // del teclado: ninguno puede salir como una.
        assert_eq!(tecla_fisica(0), PhysicalKey::None);
        assert_eq!(tecla_fisica(0x110), PhysicalKey::None); // BTN_LEFT
        assert_eq!(tecla_fisica(0x130), PhysicalKey::None); // BTN_SOUTH
        assert_eq!(tecla_fisica(u32::MAX), PhysicalKey::None);
    }

    #[test]
    fn ninguna_posicion_se_repite_salvo_las_dos_parejas_del_w3c() {
        // Dos codigos distintos con la misma posicion serian dos teclas que un
        // atajo no puede distinguir. Las unicas parejas que el W3C hace una
        // sola tecla son las comas del numerico y las dos de inicio.
        let mut vistas: std::collections::HashMap<PhysicalKey, Vec<u32>> =
            std::collections::HashMap::new();
        for codigo in 0..=0x2ff {
            let p = tecla_fisica(codigo);
            if p != PhysicalKey::None {
                vistas.entry(p).or_default().push(codigo);
            }
        }
        assert!(
            vistas.len() >= 160,
            "la tabla tiene {} posiciones",
            vistas.len()
        );
        let mut repetidas: Vec<_> = vistas
            .iter()
            .filter(|(_, c)| c.len() > 1)
            .map(|(p, c)| (*p, c.clone()))
            .collect();
        repetidas.sort();
        let mut esperadas = vec![
            (PhysicalKey::NumPadComma, vec![95, 121]),
            (PhysicalKey::BrowserHome, vec![150, 172]),
        ];
        esperadas.sort();
        assert_eq!(repetidas, esperadas);
    }

    /// Pulsa una tecla como lo hace la plataforma: lo que escribe sola, y
    /// despues por la tabla de composicion.
    fn pulsar(teclado: &mut Teclado, codigo: u32) -> Option<String> {
        let simbolo = teclado.simbolo(codigo);
        let texto = teclado.texto(codigo);
        teclado.componer(simbolo, texto)
    }

    /// La tecla muerta del acento de un teclado español: sola no escribe, y
    /// con la `a` detras escribe `á`. 40 es `KEY_APOSTROPHE`, que en el mapa
    /// `es` es la del acento agudo; con mayusculas, la de la dieresis.
    #[test]
    fn la_tecla_muerta_y_la_letra_escriben_la_letra_acentuada() {
        let mut teclado = Teclado::de_nombres("es").expect("el mapa es");
        assert_eq!(
            pulsar(&mut teclado, 40),
            None,
            "la tecla muerta sola no escribe"
        );
        assert!(teclado.componiendo());
        assert_eq!(pulsar(&mut teclado, 30).as_deref(), Some("á"));
        assert!(!teclado.componiendo());

        teclado.modificadores(1, 0, 0, 0);
        assert_eq!(pulsar(&mut teclado, 40), None);
        teclado.modificadores(0, 0, 0, 0);
        assert_eq!(pulsar(&mut teclado, 22).as_deref(), Some("ü"));

        // Una letra sin tecla muerta delante escribe lo de siempre.
        assert_eq!(pulsar(&mut teclado, 30).as_deref(), Some("a"));
    }

    /// La tabla de respaldo, la que va dentro del binario, se lee y compone:
    /// es la que queda en un sistema sin `libx11-data`.
    #[test]
    fn la_tabla_de_respaldo_compone_los_acentos() {
        let contexto = Context::default();
        let mut constructor = contexto.compose_table_builder();
        constructor.buffer(COMPOSICION_DE_RESPALDO);
        let tabla = constructor
            .build(&mut Vec::<Diagnostic>::new())
            .expect("la tabla de respaldo se lee");
        let mut estado = tabla.create_state();
        let muerta = Keysym::from_str("dead_tilde").expect("dead_tilde");
        let n = Keysym::from_str("n").expect("n");
        assert!(matches!(
            tabla.feed(&mut estado, muerta),
            Some(FeedResult::Pending)
        ));
        match tabla.feed(&mut estado, n) {
            Some(FeedResult::Composed { string, .. }) => assert_eq!(string, Some("ñ")),
            otro => panic!("dead_tilde n deberia dar ñ, y dio {otro:?}"),
        }
    }

    /// La ñ de un teclado español, que es justo lo que adivinar por el codigo de
    /// tecla no puede dar.
    ///
    /// 39 es `KEY_SEMICOLON`, la tecla que en un teclado de EE.UU. lleva el `;`
    /// y en uno español la `ñ`. El mapa se construye con los nombres de XKB,
    /// igual que lo hace un compositor.
    #[test]
    fn la_tecla_de_la_ene_da_ene_en_espanol_y_punto_y_coma_en_ingles() {
        let espanol = Teclado::de_nombres("es").expect("el mapa es");
        assert_eq!(espanol.texto(39).as_deref(), Some("ñ"));

        let ingles = Teclado::de_nombres("us").expect("el mapa us");
        assert_eq!(ingles.texto(39).as_deref(), Some(";"));
    }

    /// Con mayusculas puestas, la misma tecla da la Ñ.
    ///
    /// El 1 es la mascara de `Shift`, que es el primer modificador de XKB y el
    /// numero que manda el compositor en `wl_keyboard.modifiers`.
    #[test]
    fn con_mayusculas_la_misma_tecla_da_la_ene_grande() {
        let mut teclado = Teclado::de_nombres("es").expect("el mapa es");
        teclado.modificadores(1, 0, 0, 0);
        assert_eq!(teclado.texto(39).as_deref(), Some("Ñ"));
    }

    /// La tecla logica de una letra es la misma en cualquier disposicion, que
    /// es de lo que va un atajo: `Ctrl+C` tiene que ser `Ctrl+C` con la ñ en
    /// medio o sin ella.
    #[test]
    fn las_letras_y_los_numeros_dan_su_tecla_logica() {
        let teclado = Teclado::de_nombres("es").expect("el mapa es");
        // 46 es la tecla de la `c`, 3 la del `2`, 28 la de intro.
        assert_eq!(tecla_logica(teclado.simbolo(46).unwrap()), Key::C);
        assert_eq!(tecla_logica(teclado.simbolo(3).unwrap()), Key::D2);
        assert_eq!(tecla_logica(teclado.simbolo(28).unwrap()), Key::Return);
        // La ñ no tiene tecla logica en el enum de FerroUI, y eso es lo
        // correcto: lo que la escribe es su texto, no su nombre.
        assert_eq!(tecla_logica(teclado.simbolo(39).unwrap()), Key::None);
    }

    /// Los bits de XKB se traducen a los cuatro modificadores de FerroUI.
    #[test]
    fn los_modificadores_se_traducen() {
        assert_eq!(modificadores_de(0), RawInputModifiers::NONE);
        assert_eq!(modificadores_de(1), RawInputModifiers::SHIFT);
        assert_eq!(modificadores_de(4), RawInputModifiers::CONTROL);
        assert_eq!(
            modificadores_de(1 | 4),
            RawInputModifiers::SHIFT | RawInputModifiers::CONTROL
        );
    }

    /// Las teclas que no escriben no dan texto: ni las flechas ni el retroceso,
    /// que en XKB tiene caracter asignado y escribiria basura en un campo.
    #[test]
    fn las_teclas_que_no_escriben_no_dan_texto() {
        let teclado = Teclado::de_nombres("es").expect("el mapa es");
        // 103 es la flecha arriba, 14 el retroceso, 28 el intro.
        assert_eq!(teclado.texto(103), None);
        assert_eq!(teclado.texto(14), None);
        assert_eq!(teclado.texto(28), None);
        // Y si dan simbolo, que es lo que distingue una tecla muda de una tecla
        // que no esta en el mapa.
        assert!(teclado.simbolo(103).is_some());
    }
}
