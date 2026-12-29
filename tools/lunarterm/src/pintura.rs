//! De una celda de la rejilla al color con el que se pinta.
//!
//! Esta es la mitad **pura** de los colores de la salida: entra una celda de
//! `alacritty_terminal` (caracter, color de frente, color de fondo y banderas)
//! y sale un [`Trozo`] con su [`Aspecto`], listo para que `src/ventana.rs` lo
//! convierta en un control de LunUI. Aqui no hay ventana, ni FerroUI, ni
//! Wayland: **todo lo de este fichero se prueba sin compositor**, que es por lo
//! que esta aparte, igual que [`crate::teclado`].
//!
//! Los colores son los de Eclipse, de `lunacolor`, no una paleta nueva: el
//! terminal tiene que ser el mismo escritorio que la barra y el fondo. Los
//! dieciseis de ANSI se eligen **dentro** de esa paleta, con sus tres tonos
//! propios (`ACENTO` de cian claro, `AVISO` de amarillo claro, `PELIGRO` de
//! rojo claro) en el sitio que les toca.
//!
//! Lo que hace un terminal de verdad y no es evidente, cada cosa con su test:
//!
//! 1. **`INVERSE` intercambia frente y fondo**, y hay que resolver los dos
//!    colores por defecto **antes** de intercambiarlos: si no, lo invertido
//!    sobre el fondo de siempre se queda sin fondo que pintar y la seleccion
//!    de `ls`, los menus de `htop` y la barra de `vim` se vuelven invisibles.
//! 2. **`HIDDEN` no se pinta**: es lo que usa una contraseña. El caracter
//!    sigue ahi (se puede copiar, como en cualquier terminal), pero se pinta
//!    del color del fondo.
//! 3. **`DIM` se mezcla con el fondo**, no se cambia por otro color: es lo que
//!    hacen `ls`, `git` y `systemctl` para lo secundario.
//! 4. **`BOLD` sobre uno de los ocho colores bajos lo aclara** al de arriba,
//!    como xterm: sin eso, el azul 4 de `ls -l` sobre un fondo casi negro no
//!    se lee. La negrita se queda **ademas** puesta, porque la fuente tambien
//!    la pinta.
//! 5. **La celda que sigue a una ancha no se pinta**: lleva un espacio de
//!    relleno (`WIDE_CHAR_SPACER`) y pintarlo mete un hueco detras de cada
//!    emoji y de cada ideograma.
//! 6. **Los espacios del final de la fila se tiran, pero solo si no pintan
//!    nada**: ochenta espacios con el fondo de siempre son ochenta controles
//!    por fila; ochenta espacios con fondo azul son la barra de estado.

use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};
use lunacolor::{mezclar, tecno, Rgb as Tinte};

use crate::vista::Resumen;

/// Los dieciseis colores de ANSI, en la paleta de Eclipse.
///
/// Del 0 al 7 los normales y del 8 al 15 los claros, que es el orden en el que
/// los numera todo el mundo desde el VT100. El negro es `PLACA` y no `FONDO`
/// a proposito: un fondo negro sobre el fondo de la ventana no se veria, y lo
/// que quiere quien pinta un bloque negro es que **se note**.
pub const PALETA: [Tinte; 16] = [
    tecno::PLACA,                 // 0 negro
    Tinte::new(0xe0, 0x52, 0x52), // 1 rojo
    Tinte::new(0x3f, 0xb9, 0x50), // 2 verde
    Tinte::new(0xc8, 0xa1, 0x3a), // 3 amarillo
    Tinte::new(0x4a, 0x8c, 0xff), // 4 azul
    Tinte::new(0xb3, 0x6a, 0xe2), // 5 magenta
    Tinte::new(0x2b, 0xb8, 0xd6), // 6 cian
    tecno::TEXTO_TENUE,           // 7 blanco
    tecno::APAGADO,               // 8 negro claro
    tecno::PELIGRO,               // 9 rojo claro
    Tinte::new(0x56, 0xe0, 0x8a), // 10 verde claro
    tecno::AVISO,                 // 11 amarillo claro
    Tinte::new(0x79, 0xb8, 0xff), // 12 azul claro
    Tinte::new(0xd7, 0x9c, 0xff), // 13 magenta claro
    tecno::ACENTO,                // 14 cian claro
    tecno::TEXTO,                 // 15 blanco claro
];

/// El color del texto cuando nadie ha dicho otra cosa.
pub const FRENTE: Tinte = tecno::TEXTO;
/// El color del fondo de la ventana del terminal.
pub const FONDO: Tinte = tecno::FONDO;
/// El cursor, que es el acento del escritorio.
pub const CURSOR: Tinte = tecno::ACENTO;

/// Cuanto fondo lleva un color atenuado por `DIM`.
const ATENUADO: f64 = 0.45;

/// Como se pinta un trozo de fila.
///
/// `fondo` es `None` cuando es el de la ventana: asi quien pinta no tiene que
/// poner un rectangulo del color que ya hay debajo, que en una pantalla de 24
/// filas por 80 columnas es lo normal y es casi todo el trabajo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Aspecto {
    /// El color de las letras.
    pub frente: Tinte,
    /// El del rectangulo de detras, si hay que pintarlo.
    pub fondo: Option<Tinte>,
    /// Negrita.
    pub negrita: bool,
    /// Cursiva.
    pub cursiva: bool,
    /// Subrayado, de cualquiera de las cinco clases que distingue el VTE.
    pub subrayado: bool,
    /// Tachado.
    pub tachado: bool,
}

impl Default for Aspecto {
    fn default() -> Self {
        Self {
            frente: FRENTE,
            fondo: None,
            negrita: false,
            cursiva: false,
            subrayado: false,
            tachado: false,
        }
    }
}

impl Aspecto {
    /// Si este aspecto no pinta nada mas que letras del color de siempre.
    ///
    /// Lo mira [`trozos`] para tirar el relleno del final de la fila: un
    /// espacio con subrayado o con fondo **si** pinta algo.
    pub fn es_el_de_siempre(&self) -> bool {
        self.fondo.is_none() && !self.subrayado && !self.tachado
    }
}

/// Un trozo de fila que se pinta de una vez: el texto seguido que comparte
/// aspecto.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trozo {
    /// Las letras.
    pub texto: String,
    /// Con que se pintan.
    pub aspecto: Aspecto,
}

/// El color de los 256: los dieciseis de la paleta, el cubo y la escala de
/// grises.
///
/// El cubo es de 6x6x6 **con los pasos desiguales** (0, 95, 135, 175, 215,
/// 255) y la escala de grises va de 8 a 238 de diez en diez: son los numeros
/// del xterm, y cambiarlos por una regla de tres deja los grises de `htop` y
/// las tablas de `git diff` de otro tono que en cualquier otro terminal.
pub fn color_indexado(indice: u8) -> Tinte {
    match indice {
        0..=15 => PALETA[indice as usize],
        16..=231 => {
            let i = indice - 16;
            let paso = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            Tinte::new(paso(i / 36), paso((i / 6) % 6), paso(i % 6))
        }
        232..=255 => {
            let g = 8 + (indice - 232) * 10;
            Tinte::new(g, g, g)
        }
    }
}

/// El color de un nombre, con el frente y el fondo de la ventana ya puestos.
fn color_nombrado(nombre: NamedColor) -> Tinte {
    use NamedColor::*;
    match nombre {
        Foreground => FRENTE,
        Background => FONDO,
        Cursor => CURSOR,
        BrightForeground => tecno::TEXTO,
        DimForeground => mezclar(FRENTE, FONDO, ATENUADO),
        // Los `Dim*` salen de `to_dim`, que el VTE aplica cuando un programa
        // pide `DIM` sobre un color nombrado: se atenuan con el fondo, igual
        // que la bandera.
        DimBlack => mezclar(PALETA[0], FONDO, ATENUADO),
        DimRed => mezclar(PALETA[1], FONDO, ATENUADO),
        DimGreen => mezclar(PALETA[2], FONDO, ATENUADO),
        DimYellow => mezclar(PALETA[3], FONDO, ATENUADO),
        DimBlue => mezclar(PALETA[4], FONDO, ATENUADO),
        DimMagenta => mezclar(PALETA[5], FONDO, ATENUADO),
        DimCyan => mezclar(PALETA[6], FONDO, ATENUADO),
        DimWhite => mezclar(PALETA[7], FONDO, ATENUADO),
        otro => PALETA[(otro as usize).min(15)],
    }
}

/// El color de una celda, sea del nombre que sea.
fn color_de(color: Color) -> Tinte {
    match color {
        Color::Named(n) => color_nombrado(n),
        Color::Indexed(i) => color_indexado(i),
        Color::Spec(Rgb { r, g, b }) => Tinte::new(r, g, b),
    }
}

/// Si un color es el de fondo por defecto, que es el que no hace falta pintar.
fn es_el_fondo(color: Color) -> bool {
    matches!(color, Color::Named(NamedColor::Background))
}

/// Como se pinta una celda: el paso que decide **todo** el color.
///
/// El orden importa y es el de las cuatro trampas de la cabecera: primero se
/// aclara por la negrita (que es una propiedad del color de frente), luego se
/// atenua, luego se intercambia por `INVERSE` -- con los dos colores ya
/// resueltos -- y al final se tapa por `HIDDEN`, que gana a todo.
pub fn aspecto_de(frente: Color, fondo: Color, banderas: Flags) -> Aspecto {
    let negrita = banderas.contains(Flags::BOLD);

    // 4: la negrita aclara los ocho colores bajos, como xterm.
    let frente_claro = match frente {
        Color::Named(n) if negrita => Color::Named(n.to_bright()),
        Color::Indexed(i) if negrita && i < 8 => Color::Indexed(i + 8),
        otro => otro,
    };

    let mut tinta = color_de(frente_claro);
    let mut caja = color_de(fondo);
    let mut hay_caja = !es_el_fondo(fondo);

    // 3: lo atenuado se mezcla con el fondo.
    if banderas.contains(Flags::DIM) {
        tinta = mezclar(tinta, caja, ATENUADO);
    }

    // 1: y el intercambio va con los dos colores ya resueltos, asi que lo
    // invertido sobre el fondo de siempre **si** pinta un rectangulo.
    if banderas.contains(Flags::INVERSE) {
        core::mem::swap(&mut tinta, &mut caja);
        hay_caja = true;
    }

    // 2: lo escondido se pinta del color de su fondo.
    if banderas.contains(Flags::HIDDEN) {
        tinta = caja;
    }

    Aspecto {
        frente: tinta,
        fondo: if hay_caja { Some(caja) } else { None },
        negrita,
        cursiva: banderas.contains(Flags::ITALIC),
        subrayado: banderas.intersects(Flags::ALL_UNDERLINES),
        tachado: banderas.contains(Flags::STRIKEOUT),
    }
}

/// Las celdas de una fila, juntadas en trozos del mismo aspecto.
///
/// Es lo que de verdad abarata pintar en color: una fila de `cargo build` son
/// ochenta celdas y tres o cuatro trozos.
pub fn trozos<I>(celdas: I) -> Vec<Trozo>
where
    I: IntoIterator<Item = (char, Color, Color, Flags)>,
{
    let mut salida: Vec<Trozo> = Vec::new();

    for (c, frente, fondo, banderas) in celdas {
        // 5: el relleno de una celda ancha no se pinta.
        if banderas.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            continue;
        }
        let aspecto = aspecto_de(frente, fondo, banderas);
        match salida.last_mut() {
            Some(ultimo) if ultimo.aspecto == aspecto => ultimo.texto.push(c),
            _ => salida.push(Trozo {
                texto: String::from(c),
                aspecto,
            }),
        }
    }

    // 6: fuera el relleno del final, si no pinta nada.
    while let Some(ultimo) = salida.last() {
        if !ultimo.aspecto.es_el_de_siempre() {
            break;
        }
        let sin_relleno = ultimo.texto.trim_end_matches(' ');
        if sin_relleno.is_empty() {
            salida.pop();
        } else if sin_relleno.len() != ultimo.texto.len() {
            let recortado = sin_relleno.to_string();
            salida.last_mut().expect("acabamos de mirarlo").texto = recortado;
            break;
        } else {
            break;
        }
    }

    salida
}

/// Los trozos de la linea de un bloque plegado, cada parte de su color.
///
/// Lo que ya decia [`crate::vista::Resumen::linea`]: quien pinta con LunUI
/// tiene los campos sueltos y **puede poner la orden de un color y el codigo
/// de otro**. Es lo que mas se nota de un vistazo en una pantalla llena de
/// bloques plegados: la orden se lee, el estado salta y lo de medir (cuantas
/// lineas, cuanto tardo) se queda atras.
pub fn trozos_de_resumen(resumen: &Resumen) -> Vec<Trozo> {
    let tinta_del_estado = match resumen.codigo {
        Some(0) => PALETA[10],
        Some(_) => tecno::PELIGRO,
        None => tecno::APAGADO,
    };
    let estado = match resumen.codigo {
        Some(0) => "ok".to_string(),
        Some(c) => format!("FALLO {c}"),
        None => "sin codigo".to_string(),
    };
    let mut cola = format!(" · {} lineas", resumen.ocultas);
    if let Some(ms) = resumen.duracion_ms {
        cola.push_str(&format!(" · {ms} ms"));
    }

    vec![
        Trozo {
            texto: format!("▸ {}", resumen.orden),
            aspecto: Aspecto {
                negrita: true,
                ..Aspecto::default()
            },
        },
        Trozo {
            texto: format!(" · {estado}"),
            aspecto: Aspecto {
                frente: tinta_del_estado,
                ..Aspecto::default()
            },
        },
        Trozo {
            texto: cola,
            aspecto: Aspecto {
                frente: tecno::TEXTO_TENUE,
                ..Aspecto::default()
            },
        },
    ]
}

/// El texto llano de unos trozos, que es lo que ya enseñaba la ventana.
///
/// Sirve de lupa en los tests y de respaldo para quien no pinte en color.
pub fn texto_de(trozos: &[Trozo]) -> String {
    trozos.iter().map(|t| t.texto.as_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn celda(c: char) -> (char, Color, Color, Flags) {
        (
            c,
            Color::Named(NamedColor::Foreground),
            Color::Named(NamedColor::Background),
            Flags::empty(),
        )
    }

    fn con(c: char, frente: Color, banderas: Flags) -> (char, Color, Color, Flags) {
        (c, frente, Color::Named(NamedColor::Background), banderas)
    }

    #[test]
    fn una_fila_sin_colores_es_un_solo_trozo() {
        let t = trozos("hola".chars().map(celda));
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].texto, "hola");
        assert_eq!(t[0].aspecto, Aspecto::default());
    }

    #[test]
    fn el_relleno_del_final_no_se_pinta() {
        let t = trozos(
            "hola"
                .chars()
                .chain(std::iter::repeat_n(' ', 76))
                .map(celda),
        );
        assert_eq!(t.len(), 1, "los espacios de siempre son el mismo trozo");
        assert_eq!(t[0].texto, "hola");
    }

    #[test]
    fn un_espacio_con_fondo_si_se_pinta() {
        // La barra de estado de `vim`: espacios con fondo azul hasta el final.
        let azul = Color::Indexed(4);
        let t = trozos((0..4).map(|_| (' ', Color::Indexed(7), azul, Flags::empty())));
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].texto, "    ", "un fondo de color no es relleno");
        assert_eq!(t[0].aspecto.fondo, Some(PALETA[4]));
    }

    #[test]
    fn un_color_parte_la_fila_en_trozos() {
        let mut celdas: Vec<_> = "ok ".chars().map(celda).collect();
        celdas.extend(
            "FALLO"
                .chars()
                .map(|c| con(c, Color::Indexed(1), Flags::empty())),
        );
        let t = trozos(celdas);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].texto, "ok ");
        assert_eq!(t[1].texto, "FALLO");
        assert_eq!(t[1].aspecto.frente, PALETA[1]);
        assert_eq!(texto_de(&t), "ok FALLO");
    }

    #[test]
    fn lo_invertido_lleva_fondo_aunque_el_fondo_sea_el_de_siempre() {
        // La trampa 1: sin resolver los dos colores antes de intercambiar,
        // esto se quedaria sin fondo y no se veria la seleccion.
        let a = aspecto_de(
            Color::Named(NamedColor::Foreground),
            Color::Named(NamedColor::Background),
            Flags::INVERSE,
        );
        assert_eq!(a.fondo, Some(FRENTE));
        assert_eq!(a.frente, FONDO);
    }

    #[test]
    fn lo_escondido_se_pinta_del_color_del_fondo() {
        let a = aspecto_de(
            Color::Indexed(2),
            Color::Named(NamedColor::Background),
            Flags::HIDDEN,
        );
        assert_eq!(a.frente, FONDO, "una contraseña no se lee");
    }

    #[test]
    fn lo_atenuado_se_mezcla_con_el_fondo() {
        let a = aspecto_de(
            Color::Indexed(2),
            Color::Named(NamedColor::Background),
            Flags::DIM,
        );
        assert_eq!(a.frente, mezclar(PALETA[2], FONDO, ATENUADO));
        assert_ne!(a.frente, PALETA[2]);
    }

    #[test]
    fn la_negrita_aclara_los_ocho_de_abajo() {
        let a = aspecto_de(
            Color::Indexed(4),
            Color::Named(NamedColor::Background),
            Flags::BOLD,
        );
        assert_eq!(a.frente, PALETA[12], "el azul de `ls -l` tiene que leerse");
        assert!(a.negrita, "y la fuente tambien la pinta");

        // Un color de los de arriba no se aclara otra vez.
        let b = aspecto_de(
            Color::Indexed(12),
            Color::Named(NamedColor::Background),
            Flags::BOLD,
        );
        assert_eq!(b.frente, PALETA[12]);

        // Ni uno del cubo de 256.
        let c = aspecto_de(
            Color::Indexed(200),
            Color::Named(NamedColor::Background),
            Flags::BOLD,
        );
        assert_eq!(c.frente, color_indexado(200));
    }

    #[test]
    fn el_relleno_de_una_celda_ancha_no_se_pinta() {
        let celdas = vec![
            con('あ', Color::Indexed(2), Flags::WIDE_CHAR),
            con(' ', Color::Indexed(2), Flags::WIDE_CHAR_SPACER),
            con('!', Color::Indexed(2), Flags::empty()),
        ];
        let t = trozos(celdas);
        assert_eq!(texto_de(&t), "あ!", "sin hueco detras del ideograma");
    }

    #[test]
    fn el_cubo_y_los_grises_son_los_del_xterm() {
        assert_eq!(color_indexado(16), Tinte::new(0, 0, 0));
        assert_eq!(color_indexado(231), Tinte::new(255, 255, 255));
        assert_eq!(color_indexado(196), Tinte::new(255, 0, 0));
        assert_eq!(color_indexado(46), Tinte::new(0, 255, 0));
        assert_eq!(color_indexado(21), Tinte::new(0, 0, 255));
        assert_eq!(color_indexado(232), Tinte::new(8, 8, 8));
        assert_eq!(color_indexado(255), Tinte::new(238, 238, 238));
        assert_eq!(color_indexado(9), PALETA[9]);
    }

    #[test]
    fn un_color_de_24_bits_pasa_tal_cual() {
        let a = aspecto_de(
            Color::Spec(Rgb { r: 1, g: 2, b: 3 }),
            Color::Named(NamedColor::Background),
            Flags::empty(),
        );
        assert_eq!(a.frente, Tinte::new(1, 2, 3));
    }

    #[test]
    fn las_cinco_clases_de_subrayado_cuentan_como_subrayado() {
        for bandera in [
            Flags::UNDERLINE,
            Flags::DOUBLE_UNDERLINE,
            Flags::UNDERCURL,
            Flags::DOTTED_UNDERLINE,
            Flags::DASHED_UNDERLINE,
        ] {
            let a = aspecto_de(
                Color::Named(NamedColor::Foreground),
                Color::Named(NamedColor::Background),
                bandera,
            );
            assert!(a.subrayado, "{bandera:?}");
            assert!(!a.es_el_de_siempre(), "un espacio subrayado pinta algo");
        }
    }

    #[test]
    fn un_espacio_subrayado_del_final_no_se_tira() {
        let mut celdas: Vec<_> = "ok".chars().map(celda).collect();
        celdas.push(con(
            ' ',
            Color::Named(NamedColor::Foreground),
            Flags::UNDERLINE,
        ));
        let t = trozos(celdas);
        assert_eq!(t.len(), 2);
        assert_eq!(t[1].texto, " ");
    }

    #[test]
    fn el_resumen_de_un_bloque_lleva_el_estado_de_su_color() {
        let bien = Resumen {
            bloque: 3,
            orden: "seq 1 5".to_string(),
            codigo: Some(0),
            ocultas: 7,
            duracion_ms: Some(0),
        };
        let t = trozos_de_resumen(&bien);
        assert_eq!(
            texto_de(&t),
            bien.linea(),
            "lo mismo que el modo sin ventana"
        );
        assert_eq!(t[1].aspecto.frente, PALETA[10], "el ok, en verde");

        let mal = Resumen {
            codigo: Some(2),
            ..bien.clone()
        };
        let t = trozos_de_resumen(&mal);
        assert!(t[1].texto.contains("FALLO 2"));
        assert_eq!(t[1].aspecto.frente, tecno::PELIGRO, "el fallo, en rojo");
        assert_eq!(texto_de(&t), mal.linea());

        let sin = Resumen {
            codigo: None,
            duracion_ms: None,
            ..bien
        };
        let t = trozos_de_resumen(&sin);
        assert_eq!(t[1].aspecto.frente, tecno::APAGADO);
        assert_eq!(texto_de(&t), sin.linea());
    }
}
