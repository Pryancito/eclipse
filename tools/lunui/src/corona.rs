//! El aspecto **Corona**: el computo del equipo a la vista.
//!
//! `tecno` es una paleta quieta; Corona es la misma idea llevada a lo que el
//! escritorio de Eclipse tiene y ningun otro: **la maquina sabe lo que esta
//! haciendo**, y aqui se ve. El nombre es literal: el fondo es un eclipse cuya
//! corona crece con la carga, y la escala de color va del cian en reposo al
//! ambar y al rojo cuando el equipo esta al maximo. Moebius lo pidio el 29-dic
//! («algo mas tecnologico como lo que sale en las peliculas de ciencia
//! ficcion») y aprobo esta direccion sobre un boceto.
//!
//! Lo que hay aqui es **la mitad quieta**: la tabla de colores, que es lo que
//! hace que un boton, un menu y una barra de Corona sean de Corona. La mitad
//! viva -- el fondo animado con la carga de verdad -- la pinta `lunarbg`, y va
//! en su tanda; de aqui saca su escala de color, para que el fondo y los
//! controles no se desafinen.
//!
//! Las tres condiciones que Moebius puso para la parte viva, apuntadas aqui
//! para que no se pierdan: **datos reales y ninguno inventado**, un **tope de
//! gasto** del fondo, y que **se pare con algo a pantalla completa**.
//!
//! | papel | color | de donde sale |
//! |---|---|---|
//! | fondo | `#03060b` | el cielo del eclipse, mas oscuro que el de `tecno` |
//! | placa | `#08121c` | los paneles del boceto, translucidos sobre el cielo |
//! | borde | `#1b2d38` | su filo de 1 px |
//! | acento | `#38e1ff` | **el mismo cian de Eclipse**, que no se toca |
//! | texto | `#e8f6fc` | el de los rotulos |
//! | texto tenue | `#96b4c3` | el de las etiquetas |
//! | apagado | `#3a5061` | |
//! | aviso | `#ffd68c` | el ambar de carga media |
//! | peligro | `#ff5c48` | el rojo del maximo |
//! | seleccion | `#0b2b3a` | |

use crate::tema::{de, Paleta};
use ferroui_base::media::Color;

/// El cielo del eclipse.
pub const FONDO: Color = de(lunacolor::corona::FONDO);
/// Los paneles.
pub const PLACA: Color = de(lunacolor::corona::PLACA);
/// El filo de un panel.
pub const BORDE: Color = de(lunacolor::corona::BORDE);
/// El acento, que es el de Eclipse y el mismo de `tecno`.
pub const ACENTO: Color = de(lunacolor::corona::ACENTO);
/// El texto.
pub const TEXTO: Color = de(lunacolor::corona::TEXTO);
/// El texto secundario.
pub const TEXTO_TENUE: Color = de(lunacolor::corona::TEXTO_TENUE);
/// Lo deshabilitado.
pub const APAGADO: Color = de(lunacolor::corona::APAGADO);
/// El ambar de la carga media, que es tambien el aviso.
pub const AVISO: Color = de(lunacolor::corona::AVISO);
/// El rojo del maximo, que es tambien el peligro.
pub const PELIGRO: Color = de(lunacolor::corona::PELIGRO);
/// El fondo de lo seleccionado.
pub const SELECCION: Color = de(lunacolor::corona::SELECCION);

/// Corona, como tabla.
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
    // Corona si redondea, y poco: 4 px es lo que tiene el boceto, y lo que
    // trae WinUI de serie. Aqui no delata nada, porque el escritorio entero va
    // a juego.
    radio: lunacolor::corona::PALETA.radio,
};

/// El color de una carga, de 0 a 1: **cian en reposo, ambar a media, rojo al
/// maximo**.
///
/// Es la escala que define a Corona, y por eso esta aqui y no en quien la
/// pinta: el anillo del fondo, la barra de un medidor y el aviso de un panel
/// tienen que dar el mismo color para la misma carga, o el escritorio no cuenta
/// una sola historia.
///
/// El codo esta en 0,6 -- la carga a partir de la cual el equipo ya no esta
/// tranquilo -- y los dos tramos son lineales: del acento al aviso, y del aviso
/// al peligro.
pub fn color_de_carga(carga: f64) -> Color {
    crate::tema::de(lunacolor::color_de_carga(carga))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Los extremos de la escala son los colores de la paleta, no algo
    /// parecido: lo que pinte el fondo y lo que pinte un control tienen que
    /// coincidir al byte.
    #[test]
    fn la_escala_empieza_en_el_acento_y_acaba_en_el_peligro() {
        assert_eq!(color_de_carga(0.0), ACENTO);
        assert_eq!(color_de_carga(0.6), AVISO);
        assert_eq!(color_de_carga(1.0), PELIGRO);
    }

    /// Y fuera de rango no se sale: un medidor que lee 1,4 por un pico no debe
    /// pintar un color imposible.
    #[test]
    fn la_escala_no_se_sale_de_la_paleta() {
        assert_eq!(color_de_carga(-3.0), ACENTO);
        assert_eq!(color_de_carga(17.0), PELIGRO);
        // Un NaN (una division por cero al medir) es «no se», y al no saber se
        // pinta la calma, no el negro que saldria de dejarlo pasar.
        assert_eq!(color_de_carga(f64::NAN), ACENTO);
    }

    /// Entre medias sube: a mas carga, mas rojo y menos azul. Es la unica
    /// propiedad que importa de verdad, porque es la que se lee de un vistazo.
    #[test]
    fn a_mas_carga_mas_rojo_y_menos_azul() {
        let pasos: Vec<Color> = (0..=10)
            .map(|i| color_de_carga(f64::from(i) / 10.0))
            .collect();
        for par in pasos.windows(2) {
            assert!(par[1].r >= par[0].r, "el rojo no baja: {par:?}");
            assert!(par[1].b <= par[0].b, "el azul no sube: {par:?}");
        }
    }
}
