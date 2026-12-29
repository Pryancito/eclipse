//! El aspecto `tecno` de Eclipse, puesto encima del tema WinUI 3.
//!
//! Moebius eligio «formas de WinUI con nuestro estilo tecno», y eso es
//! exactamente lo que hace este fichero: **no forkea el tema**. WinUI 3 pone
//! las formas -- los margenes, los tamaños, las plantillas de cada control, el
//! sitio del foco -- y aqui solo se reescriben los **recursos de color** que
//! esas plantillas nombran. Un `Button` de LunUI es el `Button` de WinUI con
//! otra paleta, no un boton nuestro que se le parece.
//!
//! La paleta es la del PR #2429, la que ya pintan `lunarbar` y el tema
//! `Tecno-Dark` de labwc (`xtask/src/linux/desktop/tecno.rs`), al byte: si
//! aqui se desviara un tono, la barra y las ventanas dejarian de ser el mismo
//! escritorio, que es justo el problema que LunUI viene a resolver.
//!
//! | papel | color |
//! |---|---|
//! | fondo | `#060b14` |
//! | placa, titulo | `#0a1423` |
//! | borde, separadores | `#1d3550` |
//! | acento (foco, seleccion) | `#38e1ff` |
//! | texto | `#e6f1ff` |
//! | texto tenue | `#8aa4c2` |
//! | apagado | `#3a5878` |
//! | aviso | `#f2c14e` |
//! | peligro | `#ff8a5c` |
//! | seleccion de menu | `#0c2a3a` |

use crate::tema::Paleta;
use ferroui_base::media::Color;

/// El fondo de una ventana.
pub const FONDO: Color = Color::from_rgb(0x06, 0x0b, 0x14);
/// La placa: barras de titulo, tarjetas, el fondo de un control.
pub const PLACA: Color = Color::from_rgb(0x0a, 0x14, 0x23);
/// Bordes y reglas de 1 px, que es de lo que vive este aspecto.
pub const BORDE: Color = Color::from_rgb(0x1d, 0x35, 0x50);
/// El acento: foco, seleccion, la aguja de un medidor.
pub const ACENTO: Color = Color::from_rgb(0x38, 0xe1, 0xff);
/// El texto.
pub const TEXTO: Color = Color::from_rgb(0xe6, 0xf1, 0xff);
/// El texto secundario.
pub const TEXTO_TENUE: Color = Color::from_rgb(0x8a, 0xa4, 0xc2);
/// Lo deshabilitado.
pub const APAGADO: Color = Color::from_rgb(0x3a, 0x58, 0x78);
/// Aviso (el boton pulsado de labwc es este amarillo).
pub const AVISO: Color = Color::from_rgb(0xf2, 0xc1, 0x4e);
/// Peligro (el boton de cerrar).
pub const PELIGRO: Color = Color::from_rgb(0xff, 0x8a, 0x5c);
/// El fondo de lo seleccionado en un menu.
pub const SELECCION: Color = Color::from_rgb(0x0c, 0x2a, 0x3a);

/// El aspecto tecno, como tabla.
///
/// Un tema de LunUI **es** una de estas: diez papeles y un color para cada
/// uno. Lo que los reparte entre los ochenta y pico recursos que nombran las
/// plantillas de WinUI es [`crate::tema::diccionario`], una sola vez, para que
/// un tema nuevo sea otra tabla y no otra libreria.
pub const PALETA: Paleta = Paleta {
    fondo: FONDO,
    placa: PLACA,
    borde: BORDE,
    acento: ACENTO,
    texto: TEXTO,
    texto_tenue: TEXTO_TENUE,
    apagado: APAGADO,
    aviso: AVISO,
    peligro: PELIGRO,
    seleccion: SELECCION,
    // `tecno` es de reglas de 1 px y biseles, no de pildoras: `chamfer_rect`
    // de `lunarbar` corta la esquina, no la redondea. Un radio de 4 px de
    // WinUI delata la ventana como ajena antes que cualquier color.
    radio: 0.0,
};
