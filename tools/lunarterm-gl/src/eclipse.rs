//! **Lo que este terminal tiene de Eclipse y Alacritty no.**
//!
//! Todo junto en un fichero a proposito: este crate es un fork de la
//! aplicacion de Alacritty, y cuanto mas pequeño y mas localizado sea lo
//! nuestro, mas facil es leer el diff contra el suyo y traerse lo que ellos
//! arreglen. Lo de aqui son constantes y una tabla de colores; los sitios de
//! Alacritty que las usan las nombran y nada mas.
//!
//! Lo que hay:
//!
//! - **El nombre y el identificador**, que son lo que ve el compositor: el titulo de la ventana y
//!   el `app_id` por el que labwc empareja la ventana con su `.desktop` y con su icono.
//! - **La paleta**, que es la del escritorio (`lunacolor`, la crate sin dependencias), con las
//!   mismas decisiones que ya tomo `lunarterm::pintura`, para que los dos terminales se vean igual
//!   mientras los dos existan. Sale del **aspecto del escritorio** (`/etc/eclipse/look`, o
//!   `$ECLIPSE_LOOK`): Corona tiene la suya y cualquier otro aspecto se queda en `tecno`.
//! - **La fuente**, que es la misma que usa LunUI en todo el escritorio.

use std::sync::OnceLock;

use lunacolor::{Paleta, corona, mezclar, tecno};
use lunarbar::look::Look;

use crate::display::color::Rgb;

/// El nombre que se ve: titulo de la ventana por defecto.
pub const NOMBRE: &str = "LunarTerm";

/// El identificador con el que se presenta al compositor (`app_id` en Wayland,
/// la clase en X11) y el prefijo de sus ficheros de configuracion y de su
/// socket. **Tiene que ser el nombre del `.desktop` sin la extension**, que es
/// por donde labwc empareja la ventana con su icono y con su entrada de menu.
pub const ID: &str = "lunarterm";

/// La familia de letra por defecto.
///
/// La misma que LunUI pone en el resto del escritorio, y es monoespaciada de
/// verdad: `monospace` a secas, que es lo que trae Alacritty, deja la eleccion
/// a fontconfig y en una imagen minima puede caer en cualquier cosa.
pub const FUENTE: &str = "DejaVu Sans Mono";

/// De un color de la paleta de Eclipse al `Rgb` de Alacritty.
pub const fn de(color: lunacolor::Rgb) -> Rgb {
    Rgb(alacritty_terminal::vte::ansi::Rgb { r: color.r, g: color.g, b: color.b })
}

/// La paleta del escritorio que viste este terminal.
///
/// Se lee el aspecto **una vez** por proceso y se guarda, como pide
/// `Look::current`: si Moebius cambia de aspecto con el terminal abierto, la
/// ventana sigue entera en el que tenia, y no con medio panel en cada uno. La
/// siguiente que se abra ya sale en el nuevo.
pub fn paleta() -> &'static Paleta {
    static PALETA: OnceLock<&'static Paleta> = OnceLock::new();
    PALETA.get_or_init(|| paleta_de(Look::current()))
}

/// La paleta de `lunacolor` que lleva cada aspecto: la misma regla que
/// `lunarpagina`, para que el terminal y el panel vistan igual.
pub fn paleta_de(look: Look) -> &'static Paleta {
    match look {
        Look::Corona => &corona::PALETA,
        _ => &tecno::PALETA,
    }
}

/// El fondo de la ventana y el color del texto.
pub fn primarios() -> (Rgb, Rgb) {
    primarios_de(paleta())
}

fn primarios_de(p: &Paleta) -> (Rgb, Rgb) {
    (de(p.fondo), de(p.texto))
}

/// El rojo normal de ANSI, elegido a mano y el mismo en todos los aspectos.
const ROJO: lunacolor::Rgb = lunacolor::Rgb::new(0xe0, 0x52, 0x52);

/// El rojo claro: el PELIGRO del tema, que es lo que un programa quiere decir
/// cuando pinta en rojo con negrita.
///
/// Con una condicion: tiene que ser **mas claro** que el rojo normal, o la
/// negrita oscureceria. En `tecno` ya lo es. En Corona no: su peligro esta en
/// el borde del croma que da la pantalla (`#ff3500`) y casi todo su peso es el
/// canal rojo, asi que a la vista pesa menos que `#e05252`. Entonces se acerca
/// al texto del tema 1/phi^2 (0,382, el mismo numero de oro que reparte el
/// resto de Corona), que lo aclara sin quitarle el matiz.
fn rojo_claro(p: &Paleta) -> lunacolor::Rgb {
    if brillo_de(p.peligro) > brillo_de(ROJO) {
        p.peligro
    } else {
        mezclar(p.peligro, p.texto, 0.381_966)
    }
}

/// Cuanto pesa un color sobre el negro, con los pesos de ITU-R BT.601.
fn brillo_de(c: lunacolor::Rgb) -> u32 {
    u32::from(c.r) * 299 + u32::from(c.g) * 587 + u32::from(c.b) * 114
}

/// Los ocho colores normales de ANSI, del negro al blanco.
///
/// **El negro es la PLACA y no el FONDO**, igual que en `lunarterm::pintura`:
/// un fondo negro sobre el fondo de la ventana no se veria, y quien pinta un
/// bloque negro lo que quiere es que se note.
pub fn normales() -> [Rgb; 8] {
    normales_de(paleta())
}

fn normales_de(p: &Paleta) -> [Rgb; 8] {
    [
        de(p.placa),
        de(ROJO),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0x3f, g: 0xb9, b: 0x50 }),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0xc8, g: 0xa1, b: 0x3a }),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0x4a, g: 0x8c, b: 0xff }),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0xb3, g: 0x6a, b: 0xe2 }),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0x2b, g: 0xb8, b: 0xd6 }),
        de(p.texto_tenue),
    ]
}

/// Y los ocho claros, que son los que salen con la negrita.
pub fn claros() -> [Rgb; 8] {
    claros_de(paleta())
}

fn claros_de(p: &Paleta) -> [Rgb; 8] {
    [
        de(p.apagado),
        de(rojo_claro(p)),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0x56, g: 0xe0, b: 0x8a }),
        de(p.aviso),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0x79, g: 0xb8, b: 0xff }),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0xd7, g: 0x9c, b: 0xff }),
        de(p.acento),
        de(p.texto),
    ]
}

// El CURSOR no se toca, y es una diferencia con el terminal de LunUI, donde era
// el acento del escritorio: el de Alacritty invierte la celda (el texto de
// debajo se pinta del color del fondo), que es lo que hace que lo que hay bajo
// el cursor se siga leyendo. Un acento solido encima taparia la letra.

#[cfg(test)]
mod tests {
    use super::*;

    /// Lo que decide si un color se lee: cuanto pesa sobre el negro.
    fn brillo(c: Rgb) -> u32 {
        // Los pesos de siempre (ITU-R BT.601), que es lo que usa todo el mundo
        // para decir si un color es claro u oscuro.
        u32::from(c.r) * 299 + u32::from(c.g) * 587 + u32::from(c.b) * 114
    }

    /// Las dos paletas que puede vestir el terminal: lo que se comprueba
    /// aqui tiene que valer en las dos.
    const PALETAS: [(&str, &Paleta); 2] = [("tecno", &tecno::PALETA), ("corona", &corona::PALETA)];

    #[test]
    fn el_negro_no_es_el_fondo_de_la_ventana() {
        // Si lo fuera, un bloque negro sobre el fondo seria invisible: es la
        // misma decision que tomo `lunarterm::pintura` al pintar la rejilla.
        for (nombre, p) in PALETAS {
            let (fondo, _) = primarios_de(p);
            assert_ne!(normales_de(p)[0], fondo, "{nombre}");
            assert_eq!(normales_de(p)[0], de(p.placa), "{nombre}");
        }
    }

    #[test]
    fn los_claros_son_mas_claros_que_los_normales() {
        // La negrita aclara los ocho colores bajos, como xterm, y para que eso
        // signifique algo el claro tiene que serlo de verdad.
        for (nombre, p) in PALETAS {
            for (i, (normal, claro)) in normales_de(p).iter().zip(claros_de(p).iter()).enumerate()
            {
                assert!(
                    brillo(*claro) > brillo(*normal),
                    "{nombre}: el color {i} claro no es mas claro: {claro:?} contra {normal:?}"
                );
            }
        }
    }

    #[test]
    fn el_texto_se_lee_sobre_el_fondo() {
        for (nombre, p) in PALETAS {
            let (fondo, frente) = primarios_de(p);
            assert!(
                brillo(frente) > brillo(fondo) * 3,
                "{nombre}: el texto no destaca del fondo: {frente:?} sobre {fondo:?}"
            );
        }
    }

    #[test]
    fn cada_aspecto_viste_su_paleta() {
        // Corona tiene la suya; el resto, la de siempre. Hasta este cambio el
        // terminal salia en `tecno` con cualquier aspecto.
        assert_eq!(*paleta_de(Look::Corona), corona::PALETA);
        assert_eq!(*paleta_de(Look::Tecno), tecno::PALETA);
        assert_eq!(*paleta_de(Look::Eclipse), tecno::PALETA);
        assert_eq!(*paleta_de(Look::Kde), tecno::PALETA);
    }

    #[test]
    fn el_rojo_claro_es_el_peligro_cuando_ya_es_claro() {
        // En `tecno` no se toca: es el mismo color que pintaba antes.
        assert_eq!(rojo_claro(&tecno::PALETA), tecno::PELIGRO);
        // En Corona se aclara, pero sigue siendo rojo: el canal rojo manda.
        let r = rojo_claro(&corona::PALETA);
        assert!(r.r > r.g && r.r > r.b, "{r:?}");
    }

    #[test]
    fn el_identificador_es_el_del_desktop() {
        // Minusculas y sin espacios: es un `app_id` de Wayland y un nombre de
        // fichero, no un rotulo.
        assert!(ID.chars().all(|c| c.is_ascii_lowercase() || c == '-'), "{ID}");
    }
}
