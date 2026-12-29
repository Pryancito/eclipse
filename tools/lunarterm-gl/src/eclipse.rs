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
//!   mientras los dos existan.
//! - **La fuente**, que es la misma que usa LunUI en todo el escritorio.

use lunacolor::tecno;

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

/// El fondo de la ventana y el color del texto.
pub fn primarios() -> (Rgb, Rgb) {
    (de(tecno::FONDO), de(tecno::TEXTO))
}

/// Los ocho colores normales de ANSI, del negro al blanco.
///
/// **El negro es la PLACA y no el FONDO**, igual que en `lunarterm::pintura`:
/// un fondo negro sobre el fondo de la ventana no se veria, y quien pinta un
/// bloque negro lo que quiere es que se note.
pub fn normales() -> [Rgb; 8] {
    [
        de(tecno::PLACA),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0xe0, g: 0x52, b: 0x52 }),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0x3f, g: 0xb9, b: 0x50 }),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0xc8, g: 0xa1, b: 0x3a }),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0x4a, g: 0x8c, b: 0xff }),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0xb3, g: 0x6a, b: 0xe2 }),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0x2b, g: 0xb8, b: 0xd6 }),
        de(tecno::TEXTO_TENUE),
    ]
}

/// Y los ocho claros, que son los que salen con la negrita.
pub fn claros() -> [Rgb; 8] {
    [
        de(tecno::APAGADO),
        de(tecno::PELIGRO),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0x56, g: 0xe0, b: 0x8a }),
        de(tecno::AVISO),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0x79, g: 0xb8, b: 0xff }),
        Rgb(alacritty_terminal::vte::ansi::Rgb { r: 0xd7, g: 0x9c, b: 0xff }),
        de(tecno::ACENTO),
        de(tecno::TEXTO),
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

    #[test]
    fn el_negro_no_es_el_fondo_de_la_ventana() {
        // Si lo fuera, un bloque negro sobre el fondo seria invisible: es la
        // misma decision que tomo `lunarterm::pintura` al pintar la rejilla.
        let (fondo, _) = primarios();
        assert_ne!(normales()[0], fondo);
        assert_eq!(normales()[0], de(tecno::PLACA));
    }

    #[test]
    fn los_claros_son_mas_claros_que_los_normales() {
        // La negrita aclara los ocho colores bajos, como xterm, y para que eso
        // signifique algo el claro tiene que serlo de verdad.
        for (i, (normal, claro)) in normales().iter().zip(claros().iter()).enumerate() {
            assert!(
                brillo(*claro) > brillo(*normal),
                "el color {i} claro no es mas claro: {claro:?} contra {normal:?}"
            );
        }
    }

    #[test]
    fn el_texto_se_lee_sobre_el_fondo() {
        let (fondo, frente) = primarios();
        assert!(
            brillo(frente) > brillo(fondo) * 3,
            "el texto no destaca del fondo: {frente:?} sobre {fondo:?}"
        );
    }

    #[test]
    fn el_identificador_es_el_del_desktop() {
        // Minusculas y sin espacios: es un `app_id` de Wayland y un nombre de
        // fichero, no un rotulo.
        assert!(ID.chars().all(|c| c.is_ascii_lowercase() || c == '-'), "{ID}");
    }
}
