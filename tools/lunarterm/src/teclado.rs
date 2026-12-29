//! De una tecla a los **bytes que van por la pty**.
//!
//! Un terminal no recibe teclas: recibe bytes. Lo que la ventana sabe de una
//! tecla es su simbolo de XKB, lo que escribe (si escribe algo) y que
//! modificadores habia; lo que el interprete espera por el otro lado es un
//! `\r`, un `\x03` o un `ESC [ A`. Esta es esa traduccion, y esta aparte de la
//! ventana **a proposito**: es lo unico del teclado que se puede probar sin
//! levantar un compositor, y es donde estan todas las trampas.
//!
//! Las trampas, que son las que hacen que un terminal escrito a ojo casi
//! funcione:
//!
//! * **Enter manda `\r`, no `\n`.** Es la linea de disciplina de la pty la que
//!   convierte el retorno en salto (`ICRNL`), asi que mandar `\n` directamente
//!   hace que bash reciba un salto donde esperaba un retorno, y en modo crudo
//!   (un editor) la diferencia es visible.
//! * **Retroceso manda `0x7f` (DEL), no `0x08`.** Es lo que trae `stty erase`
//!   en Linux, y lo que readline tiene atado a «borra el caracter de atras».
//! * **Con Control, la letra NO se manda.** `Ctrl+C` es el byte 3, y si se
//!   mandara ademas el texto de la tecla el interprete veria una `c` suelta
//!   detras de la interrupcion.
//! * **Las flechas cambian de forma segun el modo del terminal.** Con
//!   `DECCKM` encendido (lo encienden readline, vim y casi todo) son
//!   `ESC O A`; apagado, `ESC [ A`. Mandar siempre la segunda hace que las
//!   flechas escriban letras dentro de un editor.
//! * **Alt es la tecla «meta», y meta es un `ESC` delante.** Es como
//!   `Alt+Retroceso` borra una palabra.

/// Como pide el terminal las teclas de movimiento.
///
/// Lo decide el programa que esta corriendo dentro, con `DECCKM`
/// (`ESC [ ? 1 h`), y el motor lo sabe: `Term::mode()` lleva
/// `TermMode::APP_CURSOR`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Modo {
    /// Flechas como `ESC [ A`. Es como arranca un terminal.
    #[default]
    Normal,
    /// Flechas como `ESC O A`, que es lo que pide `DECCKM`.
    Aplicacion,
}

/// La mascara de modificadores de XKB, que es la que manda el compositor en
/// `wl_keyboard.modifiers` y la que guarda `lunui::teclas`.
mod mascara {
    pub const MAYUSCULAS: u32 = 1 << 0;
    pub const CONTROL: u32 = 1 << 2;
    pub const ALT: u32 = 1 << 3;
}

/// Los simbolos de XKB que nos importan. Son los numeros del protocolo, los
/// mismos que `kbvm::syms`; se nombran aqui para que este modulo **no dependa
/// de nadie** y se pueda probar con un numero.
///
/// Publico porque el cajetin de la IA mira las mismas teclas (Enter, Esc,
/// retroceso) y nombrar dos veces los mismos numeros es tener dos.
pub mod simbolos {
    pub const RETROCESO: u32 = 0xff08;
    pub const TABULADOR: u32 = 0xff09;
    pub const RETORNO: u32 = 0xff0d;
    pub const ESCAPE: u32 = 0xff1b;
    pub const INICIO: u32 = 0xff50;
    pub const IZQUIERDA: u32 = 0xff51;
    pub const ARRIBA: u32 = 0xff52;
    pub const DERECHA: u32 = 0xff53;
    pub const ABAJO: u32 = 0xff54;
    pub const PAGINA_ARRIBA: u32 = 0xff55;
    pub const PAGINA_ABAJO: u32 = 0xff56;
    pub const FIN: u32 = 0xff57;
    pub const INSERTAR: u32 = 0xff63;
    pub const SUPRIMIR: u32 = 0xffff;
    /// `KP_Enter`, el Enter del teclado numerico: manda lo mismo que el otro.
    pub const RETORNO_NUMERICO: u32 = 0xff8d;
    pub const F1: u32 = 0xffbe;
    pub const F12: u32 = 0xffc9;
}

/// Un atajo del terminal, de los que **no se mandan a la pty**.
///
/// Son `Ctrl+Shift+<letra>` a proposito: `Ctrl+<letra>` a secas ya significa
/// algo dentro del terminal desde siempre (`Ctrl+C` corta, `Ctrl+E` va al final
/// de la linea en readline, `Ctrl+P` sube por el historial), y quitarselo a un
/// programa que corre dentro seria romperlo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Atajo {
    /// `Ctrl+Shift+E`: que gemma4 explique el ultimo bloque que fallo.
    Explicar,
    /// `Ctrl+Shift+P`: pedirle una orden.
    Proponer,
}

/// El atajo de una tecla, si lo es.
///
/// Se pregunta **antes** que [`bytes_de_tecla`]: lo que es un atajo no llega a
/// la pty. Los simbolos de las letras en XKB son su ASCII, y con mayusculas
/// llega la mayuscula, asi que se miran las dos.
pub fn atajo(simbolo: Option<u32>, modificadores: u32) -> Option<Atajo> {
    let control = modificadores & mascara::CONTROL != 0;
    let mayusculas = modificadores & mascara::MAYUSCULAS != 0;
    if !control || !mayusculas {
        return None;
    }
    match simbolo? {
        0x45 | 0x65 => Some(Atajo::Explicar), // E, e
        0x50 | 0x70 => Some(Atajo::Proponer), // P, p
        _ => None,
    }
}

/// Los bytes que una tecla pulsada manda por la pty, o `None` si esa tecla no
/// manda nada (un modificador, una tecla muerta, una que el mapa no nombra).
///
/// `simbolo` es el de XKB (`kbvm::Keysym` es un `u32` por dentro), `texto` es
/// lo que la tecla escribe con los modificadores de ese momento y
/// `modificadores` es la mascara de XKB.
pub fn bytes_de_tecla(
    simbolo: Option<u32>,
    texto: Option<&str>,
    modificadores: u32,
    modo: Modo,
) -> Option<Vec<u8>> {
    let control = modificadores & mascara::CONTROL != 0;
    let alt = modificadores & mascara::ALT != 0;

    // Primero las teclas con nombre: una tecla de movimiento tambien escribe
    // texto en algunos mapas, y lo que manda un terminal es su secuencia.
    if let Some(simbolo) = simbolo {
        if let Some(mut bytes) = secuencia(simbolo, modo) {
            if alt {
                bytes.insert(0, 0x1b);
            }
            return Some(bytes);
        }
    }

    // Con Control, la letra se vuelve su codigo de control y **no se manda
    // ademas la letra**: `Ctrl+C` es el byte 3 y nada mas.
    if control {
        let letra = texto
            .and_then(|t| t.chars().next())
            .or_else(|| simbolo.and_then(char::from_u32));
        if let Some(byte) = control_de(letra?) {
            let mut bytes = vec![byte];
            if alt {
                bytes.insert(0, 0x1b);
            }
            return Some(bytes);
        }
        // Un `Ctrl` con algo que no tiene codigo de control (`Ctrl+F5`) no
        // manda la letra suelta: no mandar nada es lo correcto.
        return None;
    }

    // Y lo que queda es lo que la tecla escribe, tal cual, en UTF-8: es lo que
    // deja que una `ñ` o un emoji lleguen al interprete sin tabla ninguna.
    let texto = texto?;
    if texto.is_empty() {
        return None;
    }
    let mut bytes = texto.as_bytes().to_vec();
    if alt {
        bytes.insert(0, 0x1b);
    }
    Some(bytes)
}

/// La secuencia de una tecla con nombre, o `None` si no es una de ellas.
fn secuencia(simbolo: u32, modo: Modo) -> Option<Vec<u8>> {
    use simbolos as s;

    // `ESC O` con DECCKM, `ESC [` sin el. Es la unica diferencia entre los dos
    // modos, y afecta solo a las flechas y a inicio/fin.
    let introductor: &[u8] = match modo {
        Modo::Normal => b"\x1b[",
        Modo::Aplicacion => b"\x1bO",
    };
    let con_introductor = |letra: u8| {
        let mut bytes = introductor.to_vec();
        bytes.push(letra);
        Some(bytes)
    };

    match simbolo {
        // Enter manda RETORNO, que es lo que la pty convierte en salto.
        s::RETORNO | s::RETORNO_NUMERICO => Some(vec![b'\r']),
        // DEL, que es lo que `stty erase` trae en Linux.
        s::RETROCESO => Some(vec![0x7f]),
        s::TABULADOR => Some(vec![b'\t']),
        s::ESCAPE => Some(vec![0x1b]),
        s::ARRIBA => con_introductor(b'A'),
        s::ABAJO => con_introductor(b'B'),
        s::DERECHA => con_introductor(b'C'),
        s::IZQUIERDA => con_introductor(b'D'),
        s::INICIO => con_introductor(b'H'),
        s::FIN => con_introductor(b'F'),
        // Las de la fila de edicion son siempre `ESC [ n ~`, con modo o sin el.
        s::INSERTAR => Some(b"\x1b[2~".to_vec()),
        s::SUPRIMIR => Some(b"\x1b[3~".to_vec()),
        s::PAGINA_ARRIBA => Some(b"\x1b[5~".to_vec()),
        s::PAGINA_ABAJO => Some(b"\x1b[6~".to_vec()),
        f if (s::F1..=s::F12).contains(&f) => funcion(f - s::F1 + 1),
        _ => None,
    }
}

/// La secuencia de una tecla de funcion, de la 1 a la 12.
///
/// No siguen ningun patron: las cuatro primeras son `ESC O P..S` (vienen del
/// VT100, donde eran las del teclado auxiliar) y las demas son `ESC [ n ~` con
/// numeros que **se saltan el 16, el 22, el 27, el 30 y el 35**. Es asi en
/// xterm y por tanto en `terminfo`, y copiarlo mal significa que `F5` abre otra
/// cosa dentro de un editor.
fn funcion(numero: u32) -> Option<Vec<u8>> {
    let secuencia: &[u8] = match numero {
        1 => b"\x1bOP",
        2 => b"\x1bOQ",
        3 => b"\x1bOR",
        4 => b"\x1bOS",
        5 => b"\x1b[15~",
        6 => b"\x1b[17~",
        7 => b"\x1b[18~",
        8 => b"\x1b[19~",
        9 => b"\x1b[20~",
        10 => b"\x1b[21~",
        11 => b"\x1b[23~",
        12 => b"\x1b[24~",
        _ => return None,
    };
    Some(secuencia.to_vec())
}

/// El codigo de control de una letra con `Ctrl`, o `None` si esa tecla no
/// tiene.
///
/// `Ctrl+A` es 1 y `Ctrl+Z` es 26, o sea la letra menos 64, que es lo que hace
/// un terminal desde el teletipo. Los cinco de despues de la `Z` son los de la
/// tabla de ASCII y hay que escribirlos: `Ctrl+[` es el escape, y por eso
/// `Ctrl+[` y `Esc` son la misma tecla para un editor.
fn control_de(letra: char) -> Option<u8> {
    let letra = letra.to_ascii_lowercase();
    match letra {
        'a'..='z' => Some(letra as u8 - b'a' + 1),
        // `Ctrl+Space` es el byte nulo, que es como se marca el principio de la
        // seleccion en emacs y en readline.
        ' ' | '@' => Some(0),
        '[' => Some(0x1b),
        '\\' => Some(0x1c),
        ']' => Some(0x1d),
        '^' => Some(0x1e),
        '_' | '?' => Some(0x1f),
        _ => None,
    }
}

/// Si una mascara de XKB lleva mayusculas. Esta aqui porque el resto del
/// modulo no la necesita: el texto ya viene con la letra grande.
pub fn hay_mayusculas(modificadores: u32) -> bool {
    modificadores & mascara::MAYUSCULAS != 0
}

#[cfg(test)]
mod pruebas {
    use super::*;

    const CONTROL: u32 = 1 << 2;
    const ALT: u32 = 1 << 3;

    /// Lo que escribe una tecla normal son sus bytes en UTF-8, con la ñ
    /// incluida: sin tabla y sin caso especial.
    #[test]
    fn una_letra_manda_su_texto() {
        assert_eq!(
            bytes_de_tecla(Some(0x61), Some("a"), 0, Modo::Normal),
            Some(b"a".to_vec())
        );
        assert_eq!(
            bytes_de_tecla(Some(0xf1), Some("ñ"), 0, Modo::Normal),
            Some("ñ".as_bytes().to_vec())
        );
    }

    /// **Enter manda retorno, no salto de linea.** Lo convierte la pty; mandar
    /// el salto deja a bash con lo que no espera.
    #[test]
    fn enter_manda_retorno_y_no_salto() {
        let bytes = bytes_de_tecla(Some(simbolos::RETORNO), Some("\r"), 0, Modo::Normal);
        assert_eq!(bytes, Some(vec![b'\r']));
        assert_ne!(bytes, Some(vec![b'\n']));
        // El del teclado numerico, lo mismo.
        assert_eq!(
            bytes_de_tecla(Some(simbolos::RETORNO_NUMERICO), None, 0, Modo::Normal),
            Some(vec![b'\r'])
        );
    }

    /// Y el retroceso manda DEL, que es lo que `stty erase` trae en Linux.
    #[test]
    fn el_retroceso_manda_del() {
        assert_eq!(
            bytes_de_tecla(Some(simbolos::RETROCESO), None, 0, Modo::Normal),
            Some(vec![0x7f])
        );
    }

    /// `Ctrl+C` es el byte 3, **y nada mas**: si ademas fuera la letra, el
    /// interprete veria una `c` suelta detras de la interrupcion.
    #[test]
    fn con_control_la_letra_se_vuelve_su_codigo_y_no_se_manda_ademas() {
        assert_eq!(
            bytes_de_tecla(Some(0x63), Some("c"), CONTROL, Modo::Normal),
            Some(vec![0x03])
        );
        assert_eq!(
            bytes_de_tecla(Some(0x64), Some("d"), CONTROL, Modo::Normal),
            Some(vec![0x04])
        );
        // Y la mayuscula da lo mismo: `Ctrl+Shift+C` sigue siendo el 3.
        assert_eq!(
            bytes_de_tecla(Some(0x43), Some("C"), CONTROL | 1, Modo::Normal),
            Some(vec![0x03])
        );
    }

    /// `Ctrl+Space` es el byte nulo, y `Ctrl+[` es el escape: por eso `Ctrl+[`
    /// y `Esc` son la misma tecla para un editor.
    #[test]
    fn los_controles_que_no_son_letras() {
        assert_eq!(
            bytes_de_tecla(Some(0x20), Some(" "), CONTROL, Modo::Normal),
            Some(vec![0x00])
        );
        assert_eq!(
            bytes_de_tecla(Some(0x5b), Some("["), CONTROL, Modo::Normal),
            Some(vec![0x1b])
        );
    }

    /// Un `Ctrl` sobre algo sin codigo de control no manda la letra suelta.
    ///
    /// `0xff7e` es `Mode_switch`, que no escribe y no es ninguna de las teclas
    /// con secuencia. Ojo al elegir el simbolo de este test: `0xffc0` parece
    /// igual de inocente y es **F3**, que si manda lo suyo.
    #[test]
    fn un_control_sin_codigo_no_manda_nada() {
        assert_eq!(
            bytes_de_tecla(Some(0xff7e), None, CONTROL, Modo::Normal),
            None
        );
    }

    /// **Las flechas cambian con el modo**, que es lo que encienden readline y
    /// vim: mandar siempre `ESC [` hace que la flecha escriba una letra.
    #[test]
    fn las_flechas_cambian_con_el_modo_del_terminal() {
        assert_eq!(
            bytes_de_tecla(Some(simbolos::ARRIBA), None, 0, Modo::Normal),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            bytes_de_tecla(Some(simbolos::ARRIBA), None, 0, Modo::Aplicacion),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            bytes_de_tecla(Some(simbolos::IZQUIERDA), None, 0, Modo::Normal),
            Some(b"\x1b[D".to_vec())
        );
    }

    /// Las de la fila de edicion son iguales en los dos modos.
    #[test]
    fn suprimir_y_las_paginas_no_miran_el_modo() {
        for modo in [Modo::Normal, Modo::Aplicacion] {
            assert_eq!(
                bytes_de_tecla(Some(simbolos::SUPRIMIR), None, 0, modo),
                Some(b"\x1b[3~".to_vec())
            );
            assert_eq!(
                bytes_de_tecla(Some(simbolos::PAGINA_ABAJO), None, 0, modo),
                Some(b"\x1b[6~".to_vec())
            );
        }
    }

    /// Las teclas de funcion no siguen un patron, y copiarlas mal se nota
    /// dentro de un editor.
    #[test]
    fn las_teclas_de_funcion_son_las_de_xterm() {
        assert_eq!(
            bytes_de_tecla(Some(simbolos::F1), None, 0, Modo::Normal),
            Some(b"\x1bOP".to_vec())
        );
        // La quinta ya no es `ESC O`, y la cuenta se salta numeros: F5 es 15.
        assert_eq!(
            bytes_de_tecla(Some(simbolos::F1 + 4), None, 0, Modo::Normal),
            Some(b"\x1b[15~".to_vec())
        );
        assert_eq!(
            bytes_de_tecla(Some(simbolos::F12), None, 0, Modo::Normal),
            Some(b"\x1b[24~".to_vec())
        );
    }

    /// **Alt es meta, y meta es un `ESC` delante.** Es como `Alt+Retroceso`
    /// borra una palabra.
    #[test]
    fn alt_pone_un_escape_delante() {
        assert_eq!(
            bytes_de_tecla(Some(0x66), Some("f"), ALT, Modo::Normal),
            Some(vec![0x1b, b'f'])
        );
        assert_eq!(
            bytes_de_tecla(Some(simbolos::RETROCESO), None, ALT, Modo::Normal),
            Some(vec![0x1b, 0x7f])
        );
    }

    /// Una tecla que no escribe y no tiene nombre no manda nada: un
    /// modificador, una tecla muerta, una que el mapa no nombra.
    #[test]
    fn lo_que_no_escribe_no_manda_nada() {
        // `Shift_L`.
        assert_eq!(bytes_de_tecla(Some(0xffe1), None, 0, Modo::Normal), None);
        assert_eq!(bytes_de_tecla(None, None, 0, Modo::Normal), None);
        assert_eq!(bytes_de_tecla(None, Some(""), 0, Modo::Normal), None);
    }

    /// Las mayusculas no se miran aqui: el texto ya viene con la letra grande,
    /// y mirarlas seria escribirla dos veces.
    #[test]
    fn las_mayusculas_vienen_ya_en_el_texto() {
        assert_eq!(
            bytes_de_tecla(Some(0x41), Some("A"), 1, Modo::Normal),
            Some(b"A".to_vec())
        );
        assert!(hay_mayusculas(1));
        assert!(!hay_mayusculas(0));
    }
}
