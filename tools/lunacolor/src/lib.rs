//! Los colores de los temas de Eclipse, **en un solo sitio**.
//!
//! ## Por que una crate para diez colores
//!
//! Porque los lee gente que no puede verse entre si. `lunui` es la libreria de
//! interfaz y arrastra las 119 crates de FerroUI; `lunarbg` es el fondo de
//! escritorio, un binario estatico que se pinta a mano y no puede pagar nada de
//! eso; `lunarbar` es la barra. Si cada uno se copiara la tabla, el dia que un
//! color cambie habria tres verdades, y la que ve el usuario seria la de quien
//! pinte mas pixeles.
//!
//! Con **Corona** eso deja de ser una molestia y pasa a ser un fallo visible:
//! su escala de color -- cian en reposo, ambar a media carga, rojo al maximo --
//! la usan el anillo del fondo, la barra de un medidor y el aviso de un panel
//! **a la vez y en la misma pantalla**. Si dos de ellos no dan el mismo color
//! para la misma carga, el escritorio deja de contar una sola historia, que es
//! justo lo que Corona viene a hacer.
//!
//! Aqui no hay dependencias ni `std` que haga falta: solo numeros y la cuenta
//! que los mezcla. Quien quiera su tipo de color propio -- el `Color` de
//! FerroUI, el de tiny-skia, los bytes BGRX de un framebuffer -- lo construye
//! con estos tres bytes.

#![no_std]
#![forbid(unsafe_code)]
// Los tests comprueban contrastes, que piden potencias de `std`.
#[cfg(test)]
extern crate std;

/// Un color, en los tres bytes que todo el mundo entiende.
///
/// Sin canal alfa: un tema dice de que color es algo, y la transparencia la
/// pone quien dibuja (una placa translucida sobre el cielo es una decision de
/// dibujo, no del tema).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Los tres bytes sueltos, que es lo que piden casi todos los dibujantes.
    pub const fn tupla(self) -> (u8, u8, u8) {
        (self.r, self.g, self.b)
    }
}

/// Los diez papeles de un tema de Eclipse, mas el radio de esquina.
///
/// Es la misma forma que `lunui::tema::Paleta`, que se construye de esta; vive
/// aqui para que quien no pueda enlazar `lunui` -- el fondo, la barra -- tenga
/// la tabla entera y no solo los colores que le hicieron falta ese dia.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Paleta {
    /// El fondo de una ventana.
    pub fondo: Rgb,
    /// La placa: barras de titulo, tarjetas, el fondo de un control.
    pub placa: Rgb,
    /// Bordes y reglas de 1 px.
    pub borde: Rgb,
    /// El acento: foco, seleccion, la aguja de un medidor.
    pub acento: Rgb,
    /// El texto.
    pub texto: Rgb,
    /// El texto secundario.
    pub texto_tenue: Rgb,
    /// Lo deshabilitado.
    pub apagado: Rgb,
    /// Aviso.
    pub aviso: Rgb,
    /// Peligro.
    pub peligro: Rgb,
    /// El fondo de lo seleccionado en un menu.
    pub seleccion: Rgb,
    /// El radio de esquina de los controles, en pixeles logicos.
    pub radio: f64,
}

/// El aspecto **tecno**, el de hoy: reglas rectas y colores quietos.
pub mod tecno {
    use super::{Paleta, Rgb};

    pub const FONDO: Rgb = Rgb::new(0x06, 0x0b, 0x14);
    pub const PLACA: Rgb = Rgb::new(0x0a, 0x14, 0x23);
    pub const BORDE: Rgb = Rgb::new(0x1d, 0x35, 0x50);
    pub const ACENTO: Rgb = Rgb::new(0x38, 0xe1, 0xff);
    pub const TEXTO: Rgb = Rgb::new(0xe6, 0xf1, 0xff);
    pub const TEXTO_TENUE: Rgb = Rgb::new(0x8a, 0xa4, 0xc2);
    pub const APAGADO: Rgb = Rgb::new(0x3a, 0x58, 0x78);
    pub const AVISO: Rgb = Rgb::new(0xf2, 0xc1, 0x4e);
    pub const PELIGRO: Rgb = Rgb::new(0xff, 0x8a, 0x5c);
    pub const SELECCION: Rgb = Rgb::new(0x0c, 0x2a, 0x3a);

    /// Radio **0**: en `tecno` una esquina redonda delata la ventana como
    /// ajena.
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
        radio: 0.0,
    };
}

/// El aspecto **Corona**: el computo del equipo a la vista.
///
/// Lo aprobo Moebius el 29-dic-2026 sobre un boceto. El nombre es literal: el
/// fondo es un eclipse cuya corona crece con la carga de la maquina, y la
/// escala de [`color_de_carga`] es su firma.
///
/// **Ningun color de aqui esta escrito a mano.** Las claves estan en
/// `corona.claves` (el acento, la claridad de los planos oscuros, el contraste
/// que tiene que dar cada gris) y `build.rs` calcula la paleta en OKLCH: todo
/// lleva el matiz del acento, los grises salen del contraste pedido sobre la
/// placa, el peligro es el matiz opuesto con todo el croma que da la pantalla y
/// el aviso esta a 180/phi^3 grados de el, a la claridad del acento. Moebius
/// lo pidio asi el 29-dic-2026: «diseñar LunUI y Corona mediante computo».
pub mod corona {
    use super::{Paleta, Rgb};

    include!(concat!(env!("OUT_DIR"), "/corona.rs"));

    /// Corona, como tabla. Radio de un paso de la rejilla.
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
        radio: RADIO,
    };
}

/// Mezcla dos colores: `cantidad` es el tanto por uno de `b`.
///
/// En el espacio del sRGB tal cual, sin pasar por luz lineal, porque es lo que
/// hacen el tema de WinUI y el resto del dibujo de Eclipse: mezclar en lineal
/// aqui y en sRGB en el resto daria dos degradados distintos para la misma
/// pareja de colores, que es peor que un degradado imperfecto.
pub fn mezclar(a: Rgb, b: Rgb, cantidad: f64) -> Rgb {
    let t = if cantidad.is_nan() {
        0.0
    } else {
        cantidad.clamp(0.0, 1.0)
    };
    // Redondeo a mano porque esto es `no_std` y `f64::round` vive en `std`.
    // `+ 0.5` y truncar es redondear al alza el medio, y el valor nunca es
    // negativo, asi que no hace falta el caso del signo.
    let c = |x: u8, y: u8| (x as f64 + (y as f64 - x as f64) * t + 0.5) as u8;
    Rgb::new(c(a.r, b.r), c(a.g, b.g), c(a.b, b.b))
}

/// Donde se dobla la escala de Corona: en 1/phi, no en el medio.
///
/// A mitad de carga una maquina esta **trabajando**, no en apuros, y el rojo
/// tiene que quedarse para cuando de verdad no queda sitio. Con el codo en
/// 0,618 el tramo frio cubre el trabajo normal y lo que queda es lo que avisa.
pub const CODO: f64 = corona::CODO;

/// El color de una carga de 0 a 1, la firma de Corona.
///
/// Cian en reposo, ambar en el [`CODO`], rojo al maximo, **en linea recta en
/// OKLab**: los pasos de claridad son iguales a la vista, y no hay el gris
/// sucio que sale de mezclar en sRGB. La recta la calcula `build.rs` (aqui no
/// hay `std` para las raices cubicas) en dos tablas, una por tramo, y esto solo
/// elige la muestra. **Vive en el tema y no en quien pinta**: el anillo del
/// fondo, la barra de un medidor y el aviso de un panel tienen que dar el mismo
/// color para la misma carga.
///
/// Fuera de 0..1 se recorta, y un `NaN` -- una division por cero al medir, que
/// pasa -- cuenta como reposo: una lectura que no es un numero significa «no
/// se», y lo que se pinta al no saber es la calma, no un agujero negro en
/// mitad del escritorio (`clamp` deja pasar el NaN, de ahi la comprobacion).
pub fn color_de_carga(carga: f64) -> Rgb {
    let carga = if carga.is_nan() {
        0.0
    } else {
        carga.clamp(0.0, 1.0)
    };
    let (tabla, u) = if carga < CODO {
        (&corona::ESCALA_BAJA, carga / CODO)
    } else {
        (&corona::ESCALA_ALTA, (carga - CODO) / (1.0 - CODO))
    };
    // Redondeo a mano: `f64::round` vive en `std`. El valor nunca es negativo.
    let i = (u * (tabla.len() - 1) as f64 + 0.5) as usize;
    tabla[i.min(tabla.len() - 1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn los_extremos_de_la_escala_son_exactos() {
        assert_eq!(color_de_carga(0.0), corona::ACENTO);
        assert_eq!(color_de_carga(CODO), corona::AVISO);
        assert_eq!(color_de_carga(1.0), corona::PELIGRO);
    }

    #[test]
    fn una_lectura_imposible_se_pinta_como_la_calma() {
        // Fuera de rango se recorta, y lo que no es un numero es «no se».
        assert_eq!(color_de_carga(-3.0), corona::ACENTO);
        assert_eq!(color_de_carga(12.0), corona::PELIGRO);
        assert_eq!(color_de_carga(f64::NAN), corona::ACENTO);
        assert_eq!(color_de_carga(f64::INFINITY), corona::PELIGRO);
        assert_eq!(color_de_carga(f64::NEG_INFINITY), corona::ACENTO);
    }

    #[test]
    fn a_mas_carga_mas_rojo_y_menos_azul() {
        // La propiedad que hace legible la escala: no hace falta saber los
        // colores para leerla, solo que el calor sube.
        let mut rojo = 0u8;
        let mut azul = 255u8;
        for paso in 0..=20 {
            let c = color_de_carga(paso as f64 / 20.0);
            assert!(c.r >= rojo, "el rojo bajo en {paso}");
            assert!(c.b <= azul, "el azul subio en {paso}");
            rojo = c.r;
            azul = c.b;
        }
    }

    #[test]
    fn las_dos_paletas_comparten_el_acento_de_eclipse() {
        // El cian es la identidad de Eclipse y es lo unico que no cambia al
        // cambiar de tema.
        assert_eq!(tecno::ACENTO, corona::ACENTO);
        // Y Corona tiene el cielo mas oscuro, que es lo que la distingue.
        // Por canales y en tiempo de compilacion, que es cuando se sabe.
        const _: () = assert!(corona::FONDO.r < tecno::FONDO.r);
        const _: () = assert!(corona::FONDO.g < tecno::FONDO.g);
        const _: () = assert!(corona::FONDO.b < tecno::FONDO.b);
    }

    #[test]
    fn mezclar_respeta_los_extremos() {
        let (a, b) = (Rgb::new(0, 0, 0), Rgb::new(255, 255, 255));
        assert_eq!(mezclar(a, b, 0.0), a);
        assert_eq!(mezclar(a, b, 1.0), b);
        assert_eq!(mezclar(a, b, 0.5), Rgb::new(128, 128, 128));
        assert_eq!(mezclar(a, b, f64::NAN), a);
    }

    /// La luminancia relativa de WCAG 2.
    fn luminancia(c: Rgb) -> f64 {
        let l = |v: u8| {
            let v = v as f64 / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                f64::powf((v + 0.055) / 1.055, 2.4)
            }
        };
        0.2126 * l(c.r) + 0.7152 * l(c.g) + 0.0722 * l(c.b)
    }

    fn contraste(a: Rgb, b: Rgb) -> f64 {
        let (x, y) = (luminancia(a), luminancia(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    /// Lo que dicen las claves se cumple en lo calculado, y por poco: cada
    /// gris es el mas oscuro que llega, no uno cualquiera que pase.
    #[test]
    fn cada_gris_da_el_contraste_que_piden_las_claves() {
        use corona::*;
        for (nombre, color, objetivo) in [
            ("borde", BORDE, 1.5),
            ("apagado", APAGADO, 3.0),
            ("tenue", TEXTO_TENUE, 7.0),
            ("texto", TEXTO, 15.0),
        ] {
            let c = contraste(color, PLACA);
            assert!(c >= objetivo, "{nombre}: {c:.2} < {objetivo}");
            assert!(
                c < objetivo * 1.08,
                "{nombre}: {c:.2} se pasa de {objetivo}"
            );
        }
    }

    /// Los papeles se leen en orden sobre la placa, que es lo que hace que un
    /// panel se entienda: el borde casi no se ve y el texto es lo que mas.
    #[test]
    fn los_papeles_suben_de_contraste_en_orden() {
        use corona::*;
        let orden = [FONDO, SELECCION, BORDE, APAGADO, TEXTO_TENUE, TEXTO];
        for par in orden.windows(2) {
            assert!(
                luminancia(par[0]) < luminancia(par[1]),
                "{:?} no queda por debajo de {:?}",
                par[0],
                par[1]
            );
        }
        // La alarma tiene que leerse como alarma: el peligro, en la punta de
        // croma, con el rojo a tope y nada de azul.
        assert_eq!(PELIGRO.r, 255);
        assert_eq!(PELIGRO.b, 0);
        // Y el codo es el de las cuentas, 1/phi.
        assert!((CODO - 0.618_033_988_749_894_8).abs() < 1e-12);
    }
}
