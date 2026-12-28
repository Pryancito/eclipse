//! Que el modelo **mire su propio dibujo** y lo corrija.
//!
//! Lo pidió Moebius el 27-dic, en la misma tarjeta que las zonas: «cómo
//! podríamos conseguir un diseño muy complejo gastando tiempo de cómputo».
//! Partirlo en zonas le da sitio para dibujar más; esto le da **la vuelta que
//! un humano da siempre**: mirar lo que salió y arreglar lo que se ve mal.
//!
//! El modelo compone a ciegas: escribe números y colores sin ver ni un píxel.
//! Dos etiquetas superpuestas, un botón que se sale del lienzo o un texto que
//! no se lee sobre su fondo son cosas que **saltan a la vista y no se deducen
//! del JSON**. Helios pinta la escena, le manda el PNG y le pide que la
//! arregle; si lo que contesta no se lee, **se queda la de antes**.
//!
//! Vale para lo compuesto de una vez y para lo compuesto por zonas: lo que se
//! revisa es la escena acabada.

use crate::escena::Escena;
use crate::imagen::Mirada;
use crate::medidas::Medidas;
use crate::pintor;

use lunarbar::draw::Canvas;

/// Si se revisa lo dibujado. `HELIOS_REVISA=0` lo apaga.
pub fn se_revisa() -> bool {
    std::env::var("HELIOS_REVISA")
        .map(|v| v != "0")
        .unwrap_or(true)
}

/// El PNG de la escena, pintado por CPU como lo vería quien la mira.
///
/// **En el instante cero**, que es el cuadro con el que la ventana se abre: un
/// reloj a mitad de giro no es lo que hay que revisar.
///
/// Y **sin fuentes no se revisa nada**: el pintor dejaría cada rótulo en
/// blanco, y el modelo se pondría a «arreglar» unas letras que están bien y
/// que simplemente no se pudieron dibujar aquí.
pub fn png_de(es: &Escena) -> Result<Vec<u8>, String> {
    if !lunartext::available() {
        return Err("no fonts here, so the drawing would have no words in it".into());
    }
    let (w, h) = (es.ancho.max(1) as usize, es.alto.max(1) as usize);
    let mut cv = Canvas::try_new(w, h).ok_or_else(|| format!("cannot allocate {w}x{h}"))?;
    let m = Medidas::new(600);
    pintor::pintar(&mut cv, es, &m, &crate::estado::Estado::nueva(es));
    let mut buf = vec![0u8; w * h * 4];
    if !cv.blit_argb(&mut buf) {
        return Err("the frame did not fit its buffer".into());
    }
    // `blit_argb` deja BGRA (que es lo que quiere Wayland); un PNG se escribe
    // desde RGBA, así que hay que devolver el canal rojo a su sitio. Los dos
    // son PREMULTIPLICADOS, que es como tiny-skia guarda un Pixmap, así que no
    // hay nada más que tocar.
    for p in buf.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    let pm = tiny_skia::Pixmap::from_vec(
        buf,
        tiny_skia::IntSize::from_wh(w as u32, h as u32).ok_or("absurd size")?,
    )
    .ok_or("the frame is not a pixmap")?;
    pm.encode_png()
        .map_err(|e| format!("the drawing could not be written as a PNG: {e}"))
}

/// Lo que se le pide al mirar su dibujo.
///
/// **Se le dice que lo normal es que esté bien.** Un modelo al que se le pide
/// que arregle algo encuentra algo que arreglar, y una escena buena volvería
/// peor: por eso la salida honesta es devolverla igual.
pub fn que_mire(palabra: &str) -> String {
    format!(
        "This is a PNG of the window you just composed for «{palabra}», drawn exactly as the \
         user will see it. Look at it and answer with the scene again, fixing ONLY what the \
         picture shows is wrong: text that runs off its box or off the window, labels drawn on \
         top of each other, a control covering another one, something outside the canvas, or \
         text whose colour is too close to what is behind it. Keep everything else exactly as \
         it is: the same shapes, in the same places, with the same names, actions and targets. \
         **If the picture looks right, answer with the same scene unchanged.** Do not add \
         anything that is not already there, and do not redesign it."
    )
}

/// Lo que se le pide, con la escena delante, cuando mira su propio dibujo.
///
/// La escena va ENTERA, como al afinar: el PNG dice donde cae cada cosa, pero
/// lo que hay que devolver son los numeros, y esos estan en el JSON.
pub fn mirando_esto(sobre: &str, palabra: &str) -> String {
    format!(
        "\n\nThis scene already exists and is what the picture shows:\n\n{sobre}\n\n{}",
        que_mire(palabra)
    )
}

/// Lo que hay que mirar: el dibujo de esta escena.
pub fn mirada_de(es: &Escena) -> Result<Mirada, String> {
    let bytes = png_de(es)?;
    // Al lado que mira el modelo, como cualquier otra imagen: una escena de
    // 4096 px entera son miles de fichas de vision que no enseñan nada mas.
    let (bytes, reescalada) = match crate::imagen::encoge(&bytes) {
        Some((b, w, h)) => (b, Some((w, h))),
        None => (bytes, None),
    };
    Ok(Mirada {
        bytes,
        clase: "png",
        reescalada,
    })
}

#[cfg(test)]
#[path = "revision_tests.rs"]
mod tests;
