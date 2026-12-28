//! Lo que hay que sujetar de la revisión: que lo que se le enseña al modelo es
//! **el mismo dibujo que verá el usuario**, y que una revisión mala no se
//! queda con la escena.

use super::*;

fn escena(json: &str) -> Escena {
    Escena::leer_tolerante(json)
        .expect("la escena de prueba no se lee")
        .0
}

/// El PNG es la escena pintada, de su tamaño, y se lee como PNG: si Helios le
/// mandara otra cosa, ollama la rechazaría o el modelo miraría un cuadro que no
/// es el suyo.
#[test]
fn el_dibujo_que_se_le_enseña_es_la_escena_a_su_tamaño() {
    if !lunartext::available() {
        // Sin fuentes la respuesta honesta es negarse, y eso es lo que se
        // comprueba aquí: nada de mandarle un dibujo mudo.
        let es = escena(
            r##"{"titulo":"t","fondo":"#101010","frente":"#e8e8e8",
              "elementos":[{"tipo":"rect","x":10,"y":10,"ancho":100,"alto":40}],
              "ancho":320,"alto":240}"##,
        );
        let e = png_de(&es).expect_err("sin fuentes no se puede revisar");
        assert!(e.contains("no fonts"), "{e}");
        return;
    }
    let es = escena(
        r##"{"titulo":"t","fondo":"#2040a0","frente":"#e8e8e8",
          "elementos":[{"tipo":"boton","x":10,"y":10,"ancho":100,"alto":40,"texto":"OK"}],
          "ancho":320,"alto":240}"##,
    );
    let png = png_de(&es).expect("sin dibujo");
    assert_eq!(crate::imagen::clase_de(&png), Some("png"), "no es un PNG");
    // Y es del tamaño de la escena: revisar un dibujo de otro tamaño sería
    // revisar otra cosa, porque lo que se mira es si algo se sale.
    let leido = tiny_skia::Pixmap::decode_png(&png).expect("el PNG no se lee");
    // Del tamaño DE LA ESCENA, que es el que `ajusta_el_lienzo` dejó al leerla:
    // un dibujo de otro tamaño sería otra cosa, porque lo que se mira es dónde
    // cae cada pieza.
    assert_eq!((leido.width(), leido.height()), (es.ancho, es.alto));
    // Y el fondo es el de la escena, no negro: el color es la mitad de lo que
    // se revisa (un texto que no se lee sobre lo que tiene detrás).
    let p = leido.pixel(5, 5).expect("sin pixel");
    // **Con el rojo distinto del azul a proposito**: `blit_argb` deja BGRA y un
    // PNG se escribe desde RGBA, asi que un fondo gris habria dejado pasar los
    // canales cambiados sin que nadie se enterara, y el modelo habria revisado
    // un dibujo de otros colores que los que vera el usuario.
    assert_eq!((p.red(), p.green(), p.blue()), (0x20, 0x40, 0xa0));
    // Y el botón está donde dijo la escena: ahí hay algo pintado y no el
    // fondo. Sin esto, un PNG de un lienzo vacío pasaría por una revisión.
    let b = leido.pixel(60, 25).expect("sin pixel");
    assert_ne!(
        (b.red(), b.green(), b.blue()),
        (0x20, 0x40, 0xa0),
        "el boton no se pinto"
    );
}

/// Lo que se le pide al mirar **dice que lo normal es que esté bien**. Un
/// modelo al que se le manda arreglar algo encuentra algo que arreglar, y una
/// escena buena volvería peor.
#[test]
fn al_mirar_se_le_dice_que_lo_normal_es_dejarla_igual() {
    let q = que_mire("calculadora");
    assert!(q.contains("calculadora"));
    assert!(q.to_lowercase().contains("unchanged"), "{q}");
    assert!(q.contains("ONLY"), "{q}");
    // Y nada de rediseñar: lo que se revisa es lo que se ve mal.
    assert!(q.to_lowercase().contains("do not redesign"), "{q}");
}

/// Una escena grande se mira al lado con el que trabaja el modelo, como
/// cualquier otra imagen que se le manda.
#[test]
fn el_dibujo_de_una_escena_grande_se_manda_encogido() {
    if !lunartext::available() {
        return;
    }
    let (es, _) = Escena::leer_tolerante(
        r##"{"titulo":"t","fondo":"#204060","frente":"#ffffff","elementos":[
        {"tipo":"rect","x":0,"y":0,"ancho":1800,"alto":900}],"ancho":1800,"alto":900}"##,
    )
    .unwrap();
    let m = mirada_de(&es).unwrap();
    assert_eq!(m.reescalada, Some((896, 448)));
    assert_eq!(lunarbar::clip::png_size(&m.bytes), Some((896, 448)));
}
