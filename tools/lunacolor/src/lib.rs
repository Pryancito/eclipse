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
pub mod corona {
    use super::{Paleta, Rgb};

    /// El cielo del eclipse, mas oscuro que el de `tecno`.
    pub const FONDO: Rgb = Rgb::new(0x03, 0x06, 0x0b);
    pub const PLACA: Rgb = Rgb::new(0x08, 0x12, 0x1c);
    pub const BORDE: Rgb = Rgb::new(0x1b, 0x2d, 0x38);
    /// **El mismo cian de Eclipse**, que no se toca.
    pub const ACENTO: Rgb = Rgb::new(0x38, 0xe1, 0xff);
    pub const TEXTO: Rgb = Rgb::new(0xe8, 0xf6, 0xfc);
    pub const TEXTO_TENUE: Rgb = Rgb::new(0x96, 0xb4, 0xc3);
    pub const APAGADO: Rgb = Rgb::new(0x3a, 0x50, 0x61);
    /// El ambar de la carga media, que es tambien el aviso.
    pub const AVISO: Rgb = Rgb::new(0xff, 0xd6, 0x8c);
    /// El rojo del maximo, que es tambien el peligro.
    pub const PELIGRO: Rgb = Rgb::new(0xff, 0x5c, 0x48);
    pub const SELECCION: Rgb = Rgb::new(0x0b, 0x2b, 0x3a);

    /// Radio **4.0**, que es lo que tiene el boceto.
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
        radio: 4.0,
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

/// Donde se dobla la escala de Corona: el ambar no esta en el medio.
///
/// A mitad de carga una maquina esta **trabajando**, no en apuros, y el rojo
/// tiene que quedarse para cuando de verdad no queda sitio. Con el codo en
/// 0.6 el tramo azul cubre el trabajo normal y los dos ultimos quintos son los
/// que avisan.
pub const CODO: f64 = 0.6;

/// El color de una carga de 0 a 1, la firma de Corona.
///
/// Cian en reposo, ambar en el [`CODO`], rojo al maximo. **Vive en el tema y
/// no en quien pinta**: el anillo del fondo, la barra de un medidor y el aviso
/// de un panel tienen que dar el mismo color para la misma carga.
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
    if carga < CODO {
        mezclar(corona::ACENTO, corona::AVISO, carga / CODO)
    } else {
        mezclar(
            corona::AVISO,
            corona::PELIGRO,
            (carga - CODO) / (1.0 - CODO),
        )
    }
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
}
