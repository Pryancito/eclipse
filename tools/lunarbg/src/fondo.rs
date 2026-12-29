//! De dónde sale el fondo: el tema de siempre, un color, o una imagen.
//!
//! Hasta ahora el fondo de Eclipse no era un ajuste: lo dibujaba esta misma
//! crate por procedimiento, y cuál salía lo decidía el tema (`tecno` pinta la
//! cara de instrumentos, los demás el fondo cósmico). **Lo pidió Moebius el
//! 29-dic**, al pedir LunarAI: «podría cambiar el fondo de escritorio y demás».
//!
//! ## Una sola clave, acordada con el hilo de LunUI
//!
//! `/etc/eclipse/wallpaper`, con una clave `origen=` y estas formas:
//!
//! - `tema` — lo de hoy: el dibujo procedimental que elige el tema. **Es el
//!   valor por defecto, y lo es a propósito**: una máquina sin ese fichero se
//!   comporta exactamente como antes de que esto existiera.
//! - `color:#rrggbb` — un color liso.
//! - `imagen:/ruta/a/foto.png` — una imagen, escalada para cubrir la pantalla.
//!
//! - `corona` — **Corona**, el fondo vivo: el mismo eclipse con una corona que
//!   crece y se agita con la carga de verdad del equipo (ver
//!   `scene::corona`). Es otro valor de esta misma clave, como se acordó
//!   cuando sólo había tres: LunarAI sólo tiene que saber poner `origen=`.
//!
//! ## El logo se queda
//!
//! Con un color o con una imagen, lo que cambia es el FONDO; el logo animado
//! se sigue pintando encima, porque es lo que identifica a Eclipse y porque es
//! lo único que se redibuja por tic (ver `scene::render_frame`). Un fondo nuevo
//! no cambia el modelo de animación: sigue siendo una base que se pinta una vez
//! por tamaño.

use std::path::{Path, PathBuf};

/// Dónde se guarda el ajuste.
pub const FICHERO: &str = "/etc/eclipse/wallpaper";

/// La clave, tal como la escribe `eclipse-fondo`.
pub const CLAVE: &str = "origen";

/// De dónde sale el fondo.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Fondo {
    /// El dibujo procedimental de siempre, el que elige el tema.
    #[default]
    Tema,
    /// Un color liso, en RGB.
    Color(u8, u8, u8),
    /// Una imagen del disco.
    Imagen(PathBuf),
    /// Corona: el eclipse vivo, que crece con la carga de la máquina.
    Corona,
}

/// El ajuste que hay ahora.
///
/// `LUNARBG_FONDO` lo pisa, que es como se prueba un fondo sin tocar el fichero
/// que leen los demás clientes — la misma precedencia que `ECLIPSE_LOOK` sobre
/// `/etc/eclipse/look`.
pub fn actual() -> Fondo {
    if let Ok(v) = std::env::var("LUNARBG_FONDO") {
        if let Some(f) = de_valor(&v) {
            return f;
        }
    }
    de_fichero(Path::new(FICHERO))
}

/// El ajuste guardado en `p`, o el de siempre si no hay fichero.
pub fn de_fichero(p: &Path) -> Fondo {
    std::fs::read_to_string(p)
        .ok()
        .and_then(|t| de_texto(&t))
        .unwrap_or_default()
}

/// El valor de la clave `origen=` de un fichero de ajustes.
///
/// El PRIMERO gana, aunque no valga, igual que en `look_from_text`: dos líneas
/// de la misma clave ya son un error que alguien tiene que ver, y saltar a la
/// segunda lo esconde.
pub fn de_texto(texto: &str) -> Option<Fondo> {
    let valor = texto.lines().find_map(|l| {
        let l = l.trim();
        if l.starts_with('#') {
            return None;
        }
        let (k, v) = l.split_once('=')?;
        (k.trim() == CLAVE).then(|| v.trim().to_string())
    })?;
    de_valor(&valor)
}

/// Un valor suelto: `tema`, `color:#rrggbb` o `imagen:/ruta`.
///
/// Lo que no se entiende devuelve `None`, y quien llama se queda con el tema:
/// un fondo mal escrito tiene que dejar el escritorio como estaba, no en negro.
pub fn de_valor(v: &str) -> Option<Fondo> {
    let v = v.trim();
    if v.eq_ignore_ascii_case("tema") {
        return Some(Fondo::Tema);
    }
    if v.eq_ignore_ascii_case("corona") {
        return Some(Fondo::Corona);
    }
    if let Some(c) = v.strip_prefix("color:") {
        let (r, g, b) = rgb(c)?;
        return Some(Fondo::Color(r, g, b));
    }
    if let Some(ruta) = v.strip_prefix("imagen:") {
        let ruta = ruta.trim();
        // Una ruta relativa dependería de desde dónde se lanzó el fondo, que en
        // un servicio del arranque no es ningún sitio en particular.
        if ruta.is_empty() || !ruta.starts_with('/') {
            return None;
        }
        return Some(Fondo::Imagen(PathBuf::from(ruta)));
    }
    None
}

/// `#rrggbb` (y `rrggbb`, que es como lo escribe quien lo teclea deprisa).
pub fn rgb(s: &str) -> Option<(u8, u8, u8)> {
    let h = s.trim().trim_start_matches('#');
    if h.len() != 6 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let p = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
    Some((p(0)?, p(2)?, p(4)?))
}

/// Cómo se escribe un fondo en el fichero. Lo contrario de [`de_valor`].
pub fn como_valor(f: &Fondo) -> String {
    match f {
        Fondo::Tema => "tema".into(),
        Fondo::Color(r, g, b) => format!("color:#{r:02x}{g:02x}{b:02x}"),
        Fondo::Imagen(p) => format!("imagen:{}", p.display()),
        Fondo::Corona => "corona".into(),
    }
}

/// Un color liso del tamaño de la pantalla, en el formato de la base
/// (XRGB8888, que en memoria es B, G, R, 0xff).
pub fn liso(w: usize, h: usize, (r, g, b): (u8, u8, u8)) -> Option<Vec<u8>> {
    let n = w.checked_mul(h)?.checked_mul(4)?;
    let mut out = Vec::new();
    out.try_reserve_exact(n).ok()?;
    for _ in 0..(w * h) {
        out.extend_from_slice(&[b, g, r, 0xff]);
    }
    Some(out)
}

/// Cómo se coloca una imagen de `iw`×`ih` en una pantalla de `w`×`h`:
/// la escala y de dónde se empieza a leer.
///
/// **Cubre, no encaja**: se escala por el lado que más falta y lo que sobra del
/// otro se recorta por igual a los dos lados. Un fondo con franjas negras
/// arriba y abajo parece una imagen que no cargó bien, y una imagen estirada
/// hasta deformarse se nota en cualquier cara.
///
/// Función pura para poder probar la cuenta sin una imagen ni una pantalla.
pub fn encaje(iw: u32, ih: u32, w: usize, h: usize) -> Option<(f32, f32, f32)> {
    if iw == 0 || ih == 0 || w == 0 || h == 0 {
        return None;
    }
    let (iw, ih) = (iw as f32, ih as f32);
    let (w, h) = (w as f32, h as f32);
    let escala = (w / iw).max(h / ih);
    // Lo que sobra, a la mitad por cada lado: la parte que interesa de una foto
    // está casi siempre en el centro.
    let dx = (w - iw * escala) / 2.0;
    let dy = (h - ih * escala) / 2.0;
    Some((escala, dx, dy))
}

/// La base pintada con una imagen del disco.
///
/// Devuelve el porqué cuando no se puede, para decirlo: un fondo que no sale
/// sin explicación es un viaje de ida y vuelta a la máquina donde pasó.
pub fn de_imagen(ruta: &Path, w: usize, h: usize) -> Result<Vec<u8>, String> {
    let bytes =
        std::fs::read(ruta).map_err(|e| format!("no se pudo leer {}: {e}", ruta.display()))?;
    // **Sólo PNG**, y se dice: aquí no hay con qué descomprimir un JPEG, y
    // «no se pudo leer la imagen» a secas no distingue un fichero roto de un
    // formato que no se entiende.
    let img = tiny_skia::Pixmap::decode_png(&bytes).map_err(|e| {
        let pista = if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            " (es un JPEG, y de momento sólo se entiende PNG)"
        } else {
            ""
        };
        format!("{} no se pudo leer como PNG{pista}: {e}", ruta.display())
    })?;
    let (escala, dx, dy) = encaje(img.width(), img.height(), w, h)
        .ok_or_else(|| format!("{} no tiene tamaño", ruta.display()))?;
    let mut lienzo = tiny_skia::Pixmap::new(w as u32, h as u32)
        .ok_or_else(|| format!("no cabe un lienzo de {w}x{h}"))?;
    lienzo.draw_pixmap(
        0,
        0,
        img.as_ref(),
        &tiny_skia::PixmapPaint {
            quality: tiny_skia::FilterQuality::Bilinear,
            ..Default::default()
        },
        tiny_skia::Transform::from_translate(dx, dy).pre_scale(escala, escala),
        None,
    );
    // tiny-skia da RGBA premultiplicado y la base es XRGB8888 (B, G, R, 0xff).
    // Premultiplicado da igual aquí porque un fondo es opaco; lo que no da
    // igual es el orden, y un rojo y un azul cambiados se ven desde la puerta.
    let mut out = Vec::new();
    out.try_reserve_exact(w * h * 4)
        .map_err(|_| format!("no cabe un fondo de {w}x{h}"))?;
    for px in lienzo.pixels() {
        out.extend_from_slice(&[px.blue(), px.green(), px.red(), 0xff]);
    }
    Ok(out)
}

/// La base que toca pintar, sea cual sea el origen.
///
/// **Si el fondo pedido falla, se pinta el de siempre y se dice por qué.** Una
/// foto que se borró o que es un JPEG no puede dejar la pantalla en negro: el
/// escritorio arranca con esto, y un fondo es lo primero que se ve.
///
/// Lee el ajuste en cada llamada, que es una por tamaño de pantalla y no una
/// por cuadro: así un fondo cambiado entra al reconectar una pantalla sin
/// reiniciar nada, y el coste es leer un fichero de dos líneas.
pub fn base(
    w: usize,
    h: usize,
    monitor_aspect: Option<f32>,
    scale: u32,
    style: crate::scene::Style,
) -> Option<Vec<u8>> {
    let de_siempre = || crate::scene::render_base_styled(w, h, monitor_aspect, scale, style);
    match actual() {
        Fondo::Tema => de_siempre(),
        // El cielo de Corona lo pinta la misma función, con su estilo: `style`
        // ya viene siendo `Corona` porque `main::look_style` lo fuerza al ver
        // esta clave, y pasar aquí otro estilo pintaría un cielo y una cara de
        // dos temas distintos.
        Fondo::Corona => crate::scene::render_base_styled(
            w,
            h,
            monitor_aspect,
            scale,
            crate::scene::Style::Corona,
        ),
        Fondo::Color(r, g, b) => liso(w, h, (r, g, b)),
        Fondo::Imagen(ruta) => match de_imagen(&ruta, w, h) {
            Ok(v) => Some(v),
            Err(e) => {
                eprintln!("lunarbg: {e}; se pinta el fondo del tema");
                de_siempre()
            }
        },
    }
}

#[cfg(test)]
#[path = "fondo_tests.rs"]
mod tests;
