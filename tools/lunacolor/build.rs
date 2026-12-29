//! Los codigos de Corona: de las claves (`corona.claves`) a la paleta.
//!
//! Aqui se hace la cuenta que la crate no puede hacer en tiempo de ejecucion:
//! `lunacolor` es `no_std` y sin dependencias, y pasar de OKLCH a sRGB pide
//! raices cubicas y potencias que viven en `std`. Asi que la cuenta se hace al
//! compilar y lo que llega al binario son constantes, igual que antes, solo
//! que ahora nadie las ha escrito a mano.
//!
//! Lo que sale de aqui, y de donde:
//!
//! | papel | codigo |
//! |---|---|
//! | matiz | el del acento en OKLCH (213 grados para `#38e1ff`) |
//! | fondo, placa, seleccion | L y C de las claves, con el matiz |
//! | borde, apagado, tenue, texto | la L que da el contraste pedido sobre la placa |
//! | peligro | matiz + 180 grados, en la punta de croma del sRGB |
//! | aviso | matiz del peligro + 180/phi^3 grados, a la L del acento, croma maximo |
//! | escala de carga | recta en OKLab, acento -> aviso -> peligro, codo en 1/phi |

use std::collections::HashMap;
use std::fmt::Write as _;

const PHI: f64 = (1.0 + 2.236_067_977_499_79) / 2.0;
/// Muestras de cada tramo de la escala de carga.
const MUESTRAS: usize = 128;

fn main() {
    println!("cargo:rerun-if-changed=corona.claves");
    println!("cargo:rerun-if-changed=build.rs");
    let texto = std::fs::read_to_string("corona.claves").expect("falta corona.claves");
    let claves = leer(&texto);
    let num = |k: &str| -> f64 {
        claves
            .get(k)
            .unwrap_or_else(|| panic!("corona.claves: falta `{k}`"))
            .parse()
            .unwrap_or_else(|_| panic!("corona.claves: `{k}` no es un numero"))
    };

    let acento = hex(claves.get("acento").expect("corona.claves: falta `acento`"));
    let (l_acento, _, matiz) = oklch_de(acento);

    let plano = |n: &str| desde_oklch(num(&format!("{n}.L")), num(&format!("{n}.C")), matiz);
    let fondo = plano("fondo");
    let placa = plano("placa");
    let seleccion = plano("seleccion");
    let luna = plano("luna");
    let cielo_bajo = plano("cielo_bajo");
    let gris = |n: &str| {
        por_contraste(
            num(&format!("{n}.contraste")),
            placa,
            num(&format!("{n}.C")),
            matiz,
        )
    };
    let borde = gris("borde");
    let apagado = gris("apagado");
    let tenue = gris("tenue");
    let texto_c = gris("texto");

    let matiz_peligro = (matiz + 180.0).rem_euclid(360.0);
    let peligro = punta(matiz_peligro);
    let matiz_aviso = (matiz_peligro + 180.0 / PHI.powi(3)).rem_euclid(360.0);
    let aviso = desde_oklch(l_acento, croma_maximo(l_acento, matiz_aviso), matiz_aviso);

    let codo = 1.0 / PHI;
    let tramo = |a: [u8; 3], b: [u8; 3]| -> Vec<[u8; 3]> {
        let (pa, pb) = (oklab_de(a), oklab_de(b));
        (0..MUESTRAS)
            .map(|i| {
                // Los extremos, exactos: lo que pinte el fondo a carga 0 tiene
                // que ser el acento al byte, no algo que se le parece tras ir y
                // volver de OKLab.
                if i == 0 {
                    return a;
                }
                if i == MUESTRAS - 1 {
                    return b;
                }
                let u = i as f64 / (MUESTRAS - 1) as f64;
                let p = [0, 1, 2].map(|k| pa[k] + (pb[k] - pa[k]) * u);
                let (c, h) = (p[1].hypot(p[2]), p[2].atan2(p[1]).to_degrees());
                desde_oklch(p[0], c, h)
            })
            .collect()
    };
    let bajo = tramo(acento, aviso);
    let alto = tramo(aviso, peligro);

    let mut o = String::new();
    o.push_str("// Generado por build.rs desde corona.claves. No se edita.\n");
    let _ = writeln!(
        o,
        "/// El matiz de Corona en OKLCH, en grados: el del acento."
    );
    let _ = writeln!(o, "pub const MATIZ: f64 = {matiz:?};");
    for (n, c, doc) in [
        ("FONDO", fondo, "El cielo del eclipse."),
        ("PLACA", placa, "Los paneles."),
        (
            "BORDE",
            borde,
            "El filo de un panel: el contraste `borde.contraste` sobre la placa.",
        ),
        (
            "ACENTO",
            acento,
            "**El mismo cian de Eclipse**, que no se toca: es la clave.",
        ),
        (
            "TEXTO",
            texto_c,
            "El texto: el contraste `texto.contraste` sobre la placa.",
        ),
        (
            "TEXTO_TENUE",
            tenue,
            "Las etiquetas: el contraste `tenue.contraste` sobre la placa.",
        ),
        (
            "APAGADO",
            apagado,
            "Lo deshabilitado: el contraste `apagado.contraste` sobre la placa.",
        ),
        (
            "AVISO",
            aviso,
            "El ambar de la carga media: matiz del peligro + 180/phi^3, a la L del acento.",
        ),
        (
            "PELIGRO",
            peligro,
            "El rojo del maximo: el matiz opuesto al acento, con todo el croma del sRGB.",
        ),
        ("SELECCION", seleccion, "El fondo de lo seleccionado."),
        (
            "LUNA",
            luna,
            "La luna del fondo animado, mas oscura que el cielo.",
        ),
        ("CIELO_BAJO", cielo_bajo, "El pie del degradado del cielo."),
    ] {
        let _ = writeln!(o, "/// {doc}");
        let _ = writeln!(
            o,
            "pub const {n}: Rgb = Rgb::new(0x{:02x}, 0x{:02x}, 0x{:02x});",
            c[0], c[1], c[2]
        );
    }
    let _ = writeln!(o, "/// El radio de esquina, en pixeles logicos.");
    let _ = writeln!(o, "pub const RADIO: f64 = {:?};", num("radio"));
    let _ = writeln!(o, "/// Donde se dobla la escala de carga: 1/phi.");
    let _ = writeln!(o, "pub const CODO: f64 = {codo:?};");
    for (n, t) in [("ESCALA_BAJA", &bajo), ("ESCALA_ALTA", &alto)] {
        let _ = writeln!(o, "pub(crate) const {n}: [Rgb; {MUESTRAS}] = [");
        for c in t {
            let _ = writeln!(
                o,
                "    Rgb::new(0x{:02x}, 0x{:02x}, 0x{:02x}),",
                c[0], c[1], c[2]
            );
        }
        let _ = writeln!(o, "];");
    }
    let destino = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("corona.rs");
    std::fs::write(destino, o).unwrap();
}

/// `clave = valor`, con `#` de comentario.
fn leer(texto: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for linea in texto.lines() {
        let linea = linea.trim();
        if linea.is_empty() || linea.starts_with('#') {
            continue;
        }
        let (k, v) = linea
            .split_once('=')
            .unwrap_or_else(|| panic!("corona.claves: linea sin `=`: {linea}"));
        m.insert(k.trim().to_string(), v.trim().to_string());
    }
    m
}

fn hex(s: &str) -> [u8; 3] {
    let s = s.trim_start_matches('#');
    assert!(s.len() == 6, "corona.claves: color sin seis cifras: {s}");
    let b = |i: usize| u8::from_str_radix(&s[i..i + 2], 16).expect("color mal escrito");
    [b(0), b(2), b(4)]
}

fn a_lineal(c: u8) -> f64 {
    let c = c as f64 / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn a_srgb(c: f64) -> u8 {
    let c = c.clamp(0.0, 1.0);
    let v = if c <= 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (v * 255.0).round() as u8
}

fn oklab_de(c: [u8; 3]) -> [f64; 3] {
    let [r, g, b] = c.map(a_lineal);
    let l = (0.412_221_470_8 * r + 0.536_332_536_3 * g + 0.051_445_992_9 * b).cbrt();
    let m = (0.211_903_498_2 * r + 0.680_699_545_1 * g + 0.107_396_956_6 * b).cbrt();
    let s = (0.088_302_461_9 * r + 0.281_718_837_6 * g + 0.629_978_700_5 * b).cbrt();
    [
        0.210_454_255_3 * l + 0.793_617_785_0 * m - 0.004_072_046_8 * s,
        1.977_998_495_1 * l - 2.428_592_205_0 * m + 0.450_593_709_9 * s,
        0.025_904_037_1 * l + 0.782_771_766_2 * m - 0.808_675_766_0 * s,
    ]
}

fn oklch_de(c: [u8; 3]) -> (f64, f64, f64) {
    let [l, a, b] = oklab_de(c);
    (l, a.hypot(b), b.atan2(a).to_degrees().rem_euclid(360.0))
}

/// OKLCH a sRGB lineal, sin recortar.
fn lineal(l: f64, c: f64, h: f64) -> [f64; 3] {
    let (a, b) = (c * h.to_radians().cos(), c * h.to_radians().sin());
    let l_ = (l + 0.396_337_777_4 * a + 0.215_803_757_3 * b).powi(3);
    let m_ = (l - 0.105_561_345_8 * a - 0.063_854_172_8 * b).powi(3);
    let s_ = (l - 0.089_484_177_5 * a - 1.291_485_548_0 * b).powi(3);
    [
        4.076_741_662_1 * l_ - 3.307_711_591_3 * m_ + 0.230_969_929_2 * s_,
        -1.268_438_004_6 * l_ + 2.609_757_401_1 * m_ - 0.341_319_396_5 * s_,
        -0.004_196_086_3 * l_ - 0.703_418_614_7 * m_ + 1.707_614_701_0 * s_,
    ]
}

fn cabe(l: f64, c: f64, h: f64) -> bool {
    lineal(l, c, h)
        .iter()
        .all(|v| (-1e-9..=1.0 + 1e-9).contains(v))
}

/// El croma mas alto que cabe en el sRGB a esa claridad y ese matiz.
fn croma_maximo(l: f64, h: f64) -> f64 {
    let (mut lo, mut hi) = (0.0, 0.5);
    for _ in 0..60 {
        let mid = (lo + hi) / 2.0;
        if cabe(l, mid, h) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

/// OKLCH a sRGB, bajando el croma lo justo si el color no cabe.
fn desde_oklch(l: f64, c: f64, h: f64) -> [u8; 3] {
    let c = c.min(croma_maximo(l, h));
    lineal(l, c, h).map(a_srgb)
}

/// La punta del matiz: la claridad donde el sRGB da mas croma, y ese croma.
fn punta(h: f64) -> [u8; 3] {
    let (mut mejor_l, mut mejor_c) = (0.0, 0.0);
    for i in 1..2000 {
        let l = i as f64 / 2000.0;
        let c = croma_maximo(l, h);
        if c > mejor_c {
            (mejor_l, mejor_c) = (l, c);
        }
    }
    desde_oklch(mejor_l, mejor_c, h)
}

fn luminancia(c: [u8; 3]) -> f64 {
    let [r, g, b] = c.map(a_lineal);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

fn contraste(a: [u8; 3], b: [u8; 3]) -> f64 {
    let (x, y) = (luminancia(a), luminancia(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

/// El color mas oscuro, con ese croma y ese matiz, que da al menos `objetivo`
/// de contraste sobre `sobre` (que es oscuro: se busca hacia arriba).
fn por_contraste(objetivo: f64, sobre: [u8; 3], c: f64, h: f64) -> [u8; 3] {
    let (mut lo, mut hi) = (oklch_de(sobre).0, 1.0);
    for _ in 0..60 {
        let mid = (lo + hi) / 2.0;
        if contraste(desde_oklch(mid, c, h), sobre) < objetivo {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    // `hi` es el primero que llega; por el redondeo a bytes se comprueba otra
    // vez y se sube si hace falta.
    let mut l = hi;
    while contraste(desde_oklch(l, c, h), sobre) < objetivo {
        l += 0.0005;
    }
    desde_oklch(l, c, h)
}
