//! **De lo que mide la ventana a filas y columnas.**
//!
//! Un terminal tiene que decirle al programa de dentro cuantas filas y cuantas
//! columnas tiene, porque es con eso con lo que `vim`, `htop` o `less` deciden
//! donde ponen cada cosa. Si la rejilla no sigue a la ventana, lo que se ve es
//! un dibujo hecho para otra pantalla: lineas cortadas por la mitad, barras de
//! estado donde no toca, y `clear` que no limpia lo de abajo.
//!
//! Aqui esta la mitad **pura** de eso, que es la que se puede probar sin
//! compositor: dadas unas muestras de texto ya medido (cuantas letras tiene y
//! cuanto ocupa), sale lo que mide **una** celda; y dada una celda y lo que mide
//! la ventana, salen las filas y las columnas que caben.
//!
//! Lo que no esta aqui, porque pide una ventana de verdad, es de donde salen
//! esas muestras: las mide FerroUI al poner los controles, y las recoge
//! [`crate::ventana::Terminal`].
//!
//! ## Por que se MIDE la letra en vez de saberla
//!
//! El alto de una linea no es el tamaño de la fuente: lleva el interlineado que
//! ponga el tema, y la familia por defecto la elige LunUI. La version anterior
//! de esto daba por hecho que una letra de DejaVu Sans Mono a 14 puntos mide
//! 9x18 y con eso pedia el tamaño de la ventana; para **pedir** vale, porque es
//! una peticion y el compositor hace lo que quiere, pero para repartir la
//! ventana en celdas no: un pixel de diferencia por columna son diez columnas de
//! mas en una ventana ancha, y entonces la rejilla no cuadra con lo que se ve.

use crate::motor::Tamano;

/// Lo que mide una celda de la rejilla, en pixeles logicos.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Celda {
    pub ancho: f64,
    pub alto: f64,
}

/// Una pieza de texto ya puesta por FerroUI: cuantas letras tiene y cuanto
/// ocupa su caja, en pixeles logicos.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Muestra {
    pub letras: usize,
    pub ancho: f64,
    pub alto: f64,
}

/// Lo mas pequeño que se considera una medida de verdad. Por debajo de esto es
/// una caja que todavia no se ha medido, no una letra diminuta.
const MINIMO: f64 = 0.5;

/// Cuantas columnas y cuantas filas se dan por buenas como mucho. No es un
/// gusto: `alacritty_terminal` reserva la rejilla entera, asi que una medida
/// absurda (una ventana de un millon de pixeles de ancho por un fallo de
/// cuentas) seria memoria de verdad.
const TOPE: usize = 10_000;

impl Celda {
    /// Lo que mide una celda, sacado de las muestras.
    ///
    /// **Se queda con la muestra mas larga**, no con la media ni con la
    /// primera: el ancho de una caja se redondea una vez, asi que ese error
    /// repartido entre veinte letras pesa veinte veces menos que repartido
    /// entre una. Las muestras sin letras, sin medida o con letras que no son
    /// de un solo ancho no entran, que es lo que hace que un emoji en la
    /// pantalla no ensanche la rejilla entera.
    pub fn de(muestras: &[Muestra]) -> Option<Celda> {
        let mejor = muestras
            .iter()
            .filter(|m| m.letras > 0 && m.ancho >= MINIMO && m.alto >= MINIMO)
            .max_by_key(|m| m.letras)?;
        Some(Celda {
            ancho: mejor.ancho / mejor.letras as f64,
            alto: mejor.alto,
        })
    }

    /// La rejilla que cabe en una ventana de esta medida, en pixeles logicos.
    ///
    /// Hacia abajo siempre: media columna no es una columna, y una fila a
    /// medias es una linea cortada por el borde. Y nunca menos de 1x1, porque
    /// una rejilla de cero no la acepta ni `alacritty_terminal` ni la pty.
    pub fn rejilla(&self, ancho: f64, alto: f64) -> Tamano {
        let cuantas = |hueco: f64, celda: f64| {
            if celda < MINIMO || hueco < celda {
                1
            } else {
                ((hueco / celda).floor() as usize).clamp(1, TOPE)
            }
        };
        Tamano {
            filas: cuantas(alto, self.alto),
            columnas: cuantas(ancho, self.ancho),
            // Lo que va en el `TIOCSWINSZ` es la celda en pixeles, de donde lo
            // leen los programas que dibujan imagenes. Redondeado, que ahi no
            // hay decimales.
            ancho_celda: self.ancho.round().clamp(1.0, f64::from(u16::MAX)) as u16,
            alto_celda: self.alto.round().clamp(1.0, f64::from(u16::MAX)) as u16,
        }
    }
}

/// Lo que mide la ventana en pixeles **logicos**, que es en los que estan las
/// cajas de los controles.
///
/// La medida de la ventana viene en pixeles del buffer, y en una pantalla de
/// mucha densidad eso es el doble o el triple: repartirla en celdas medidas en
/// logicos daria el doble de columnas de las que caben.
pub fn en_logicos(medida: (u32, u32), escala: i32) -> (f64, f64) {
    let escala = f64::from(escala.max(1));
    (f64::from(medida.0) / escala, f64::from(medida.1) / escala)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn muestra(letras: usize, ancho: f64, alto: f64) -> Muestra {
        Muestra {
            letras,
            ancho,
            alto,
        }
    }

    #[test]
    fn la_celda_sale_de_dividir_la_caja_entre_sus_letras() {
        let celda = Celda::de(&[muestra(10, 90.0, 18.0)]).expect("hay muestra");
        assert_eq!(celda.ancho, 9.0);
        assert_eq!(celda.alto, 18.0);
    }

    #[test]
    fn se_queda_con_la_muestra_mas_larga() {
        // La corta miente (una caja se redondea una vez, y repartido entre una
        // letra ese error es entero); la larga reparte el mismo error entre
        // veinte. Si se quedara con la primera, la celda mediria 10.
        let celda =
            Celda::de(&[muestra(1, 10.0, 18.0), muestra(20, 180.0, 18.0)]).expect("hay muestras");
        assert_eq!(celda.ancho, 9.0);
    }

    #[test]
    fn una_caja_sin_medir_no_es_una_medida() {
        // FerroUI da cajas de cero mientras no ha medido, y una celda de cero
        // haria una rejilla de miles de columnas.
        assert_eq!(Celda::de(&[muestra(5, 0.0, 0.0)]), None);
        assert_eq!(Celda::de(&[muestra(0, 90.0, 18.0)]), None);
        assert_eq!(Celda::de(&[]), None);
    }

    #[test]
    fn la_rejilla_cabe_entera_en_la_ventana() {
        let celda = Celda {
            ancho: 9.0,
            alto: 18.0,
        };
        let t = celda.rejilla(800.0, 600.0);
        assert_eq!(t.columnas, 88); // 800/9 = 88,8
        assert_eq!(t.filas, 33); // 600/18 = 33,3
                                 // Y lo que cabe justo cabe, sin pasarse ni quedarse corto.
        assert_eq!(celda.rejilla(900.0, 540.0).columnas, 100);
        assert_eq!(celda.rejilla(900.0, 540.0).filas, 30);
    }

    #[test]
    fn la_celda_en_pixeles_viaja_a_la_pty() {
        let celda = Celda {
            ancho: 9.4,
            alto: 18.6,
        };
        let t = celda.rejilla(800.0, 600.0);
        assert_eq!(t.ancho_celda, 9);
        assert_eq!(t.alto_celda, 19);
    }

    #[test]
    fn una_ventana_diminuta_deja_una_rejilla_de_uno_por_uno() {
        // Al abrir, y mientras el compositor no ha dicho nada, la ventana puede
        // medir casi nada. Una rejilla de cero no la acepta ni la pty.
        let celda = Celda {
            ancho: 9.0,
            alto: 18.0,
        };
        let t = celda.rejilla(3.0, 2.0);
        assert_eq!((t.filas, t.columnas), (1, 1));
    }

    #[test]
    fn la_escala_de_la_pantalla_no_duplica_las_columnas() {
        assert_eq!(en_logicos((1920, 1080), 2), (960.0, 540.0));
        // Una escala de cero o negativa es un dato roto, no una division por
        // cero.
        assert_eq!(en_logicos((800, 600), 0), (800.0, 600.0));
    }
}
