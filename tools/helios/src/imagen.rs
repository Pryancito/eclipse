//! Las imagenes que el modelo MIRA.
//!
//! **Lo pidio Moebius el 27-dic: «que se puedan enviar imagenes a helios».**
//! Una imagen es la forma corta de decir lo que una palabra tarda un parrafo
//! en describir: una captura de una interfaz, una foto de un boceto, una
//! pantalla que se quiere parecida.
//!
//! Lo que viaja por el socket son RUTAS (ver `protocolo::Peticion::Escena`), y
//! quien lee el fichero es el servidor, que es quien habla con el modelo. Este
//! modulo es ese paso: del fichero a los bytes que se le mandan a ollama.
//!
//! No decide NADA sobre el contenido. Mira la firma para saber si es una
//! imagen y de que clase, acota lo que puede costar, y reescala lo que puede
//! reescalar. Que se ve en ella es cosa del modelo.

use std::path::Path;

/// Lo mas grande que se lee de disco, por imagen.
///
/// Una captura de pantalla de 4K en PNG ronda los 3 MB, asi que esto le deja
/// sitio de sobra. El tope esta porque una ruta la escribe quien sea y
/// `heliosd` no va a cargarse un fichero de video en memoria por error.
pub const MAX_BYTES: usize = 8 * 1024 * 1024;

/// El lado al que se reescala una imagen grande.
///
/// **896 es el lado con el que trabajan los modelos de vision de esta familia**
/// (gemma los trocea en cuadros de 896), asi que mandar mas pixeles no le da
/// mas informacion: le da mas fichas que gastar de la ventana y mas memoria de
/// la tarjeta que ya tiene el modelo cargado. Un boceto de 4096 px de ancho
/// cuenta lo mismo a 896.
pub const LADO: u32 = 896;

/// El tope de pixeles por lado que se intenta decodificar.
///
/// Una cabecera de PNG puede PROMETER 100.000 px de lado con cuatro kilobytes
/// de fichero: el que decodifica es quien reserva la memoria.
const MAX_LADO: u32 = 8192;

/// Una imagen lista para que la mire el modelo.
#[derive(Clone, Debug, PartialEq)]
pub struct Mirada {
    /// Los bytes del fichero, o los de la version reescalada.
    pub bytes: Vec<u8>,
    /// Que clase de imagen es: `png` o `jpeg`.
    pub clase: &'static str,
    /// Si se reescalo, y a que. `None` si va tal cual.
    pub reescalada: Option<(u32, u32)>,
}

/// Que clase de imagen es, por su FIRMA y no por su nombre.
///
/// La extension la pone quien guarda el fichero, y un `.png` que es un JPEG es
/// algo que pasa de verdad (lo hacen navegadores y capturadores). Al modelo le
/// llegan los bytes, asi que lo que importa es lo que los bytes son.
pub fn clase_de(datos: &[u8]) -> Option<&'static str> {
    if datos.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if datos.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("jpeg");
    }
    None
}

/// La imagen de `ruta`, lista para mandar, o por que no se puede mandar.
///
/// Lo que se reescala es el PNG, que es lo que el escritorio produce: una
/// captura de pantalla, el portapapeles de `lunarclip` y lo que Helios mismo
/// vuelca son PNG. **Un JPEG va tal cual** porque aqui no hay con que
/// descomprimirlo, y una foto de telefono cabe de sobra en el tope.
pub fn lee(ruta: &Path) -> Result<Mirada, String> {
    let nombre = ruta.display();
    // Lo que mide, ANTES de leerlo: la ruta la escribe quien sea.
    let md = std::fs::metadata(ruta).map_err(|e| format!("cannot read {nombre}: {e}"))?;
    if !md.is_file() {
        return Err(format!("{nombre} is not a file"));
    }
    if md.len() > MAX_BYTES as u64 {
        return Err(format!(
            "{nombre} is {} MB, more than the {} MB a picture may be",
            md.len() / (1024 * 1024),
            MAX_BYTES / (1024 * 1024)
        ));
    }
    let datos = std::fs::read(ruta).map_err(|e| format!("cannot read {nombre}: {e}"))?;
    let Some(clase) = clase_de(&datos) else {
        return Err(format!("{nombre} is not a PNG or a JPEG"));
    };
    if clase != "png" {
        return Ok(Mirada {
            bytes: datos,
            clase,
            reescalada: None,
        });
    }
    // Una que no se decodifica por grande tampoco se manda: el modelo tendria
    // que decodificarla el, en la memoria de la tarjeta.
    if let Some((w, h)) = lunarbar::clip::png_size(&datos) {
        if w > MAX_LADO || h > MAX_LADO {
            return Err(format!(
                "{nombre} is {w}x{h}, more than {MAX_LADO} pixels on a side"
            ));
        }
    }
    match encoge(&datos) {
        Some((bytes, w, h)) => Ok(Mirada {
            bytes,
            clase,
            reescalada: Some((w, h)),
        }),
        // Un PNG que no se puede reescalar se manda ENTERO: que no se pueda
        // encoger no quiere decir que el modelo no pueda mirarlo, y rechazarlo
        // seria decir que no a la imagen por un detalle nuestro.
        None => Ok(Mirada {
            bytes: datos,
            clase,
            reescalada: None,
        }),
    }
}

/// El PNG reescalado a [`LADO`], o `None` si ya cabe o no se puede.
pub fn encoge(datos: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    use tiny_skia::{FilterQuality, Pixmap, PixmapPaint, Transform};
    let (w, h) = lunarbar::clip::png_size(datos)?;
    if w == 0 || h == 0 || w > MAX_LADO || h > MAX_LADO {
        return None;
    }
    if w <= LADO && h <= LADO {
        return None;
    }
    let src = Pixmap::decode_png(datos).ok()?;
    let s = (LADO as f32 / w as f32).min(LADO as f32 / h as f32);
    let dw = ((w as f32 * s).round() as u32).max(1);
    let dh = ((h as f32 * s).round() as u32).max(1);
    let mut dst = Pixmap::new(dw, dh)?;
    dst.draw_pixmap(
        0,
        0,
        src.as_ref(),
        &PixmapPaint {
            quality: FilterQuality::Bilinear,
            ..PixmapPaint::default()
        },
        Transform::from_scale(s, s),
        None,
    );
    Some((dst.encode_png().ok()?, dw, dh))
}

/// La ultima imagen que se copio, por su ruta, o `None` si no hay ninguna.
///
/// El portapapeles de Wayland **no guarda nada**: la seleccion la sirve el
/// programa que copio, y cuando ese programa se va, se va con el. Quien se
/// acuerda en esta sesion es `lunarclip`, que escribe cada imagen copiada en su
/// carpeta y la apunta en su historial; esto lee ese historial, que es un
/// fichero, en vez de hablar otra vez el protocolo de la seleccion.
///
/// Se coge la imagen mas reciente del historial y no «lo que hay en el
/// portapapeles ahora mismo»: en el cajetin de Helios, pegar quiere decir
/// «trae la ultima captura que hice», y haber copiado un trozo de texto por
/// medio no deberia perderla. El texto del portapapeles no hace falta: el
/// cajetin se escribe.
pub fn del_portapapeles() -> Option<std::path::PathBuf> {
    let fichero = lunarbar::clip::history_path(
        std::env::var("XDG_CACHE_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    );
    let carpeta = lunarbar::clip::image_dir(&fichero);
    let historial = lunarbar::clip::load(&fichero);
    historial
        .items()
        .iter()
        .find_map(|e| lunarbar::clip::own_image(e, &carpeta))
        .map(|i| i.path)
}

/// La huella de lo que se mira, para la clave de la cache.
///
/// **Sin esto, la misma palabra con dos imagenes distintas seria la misma
/// entrada**: se pide «esto» con una captura, y la segunda vez sale la escena
/// de la primera. Se digiere lo que SE MANDA, que es lo que el modelo vio.
pub fn huella(miradas: &[Mirada]) -> String {
    use sha2::{Digest, Sha256};
    if miradas.is_empty() {
        return String::new();
    }
    let mut d = Sha256::new();
    for m in miradas {
        d.update(&m.bytes);
    }
    d.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
#[path = "imagen_tests.rs"]
mod tests;
