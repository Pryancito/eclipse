//! Del fichero a los bytes que mira el modelo.

use super::*;

/// Un PNG de `w` x `h` de un solo color, como el que escribe el escritorio.
fn png(w: u32, h: u32) -> Vec<u8> {
    let mut p = tiny_skia::Pixmap::new(w, h).expect("sin pixmap");
    for px in p.pixels_mut() {
        *px = tiny_skia::PremultipliedColorU8::from_rgba(10, 120, 200, 255).unwrap();
    }
    p.encode_png().expect("sin png")
}

fn en_disco(nombre: &str, datos: &[u8]) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("helios-img-{}-{nombre}", std::process::id()));
    std::fs::write(&d, datos).expect("no se pudo escribir");
    d
}

/// **La extension la pone quien guarda el fichero.** Un `.png` que es un JPEG
/// pasa de verdad (lo hacen navegadores y capturadores), y al modelo le llegan
/// los bytes, asi que lo que decide es la firma.
#[test]
fn lo_que_dice_que_es_una_imagen_es_su_firma_y_no_su_nombre() {
    assert_eq!(clase_de(&png(4, 4)), Some("png"));
    assert_eq!(clase_de(&[0xff, 0xd8, 0xff, 0xe0, 0, 0]), Some("jpeg"));
    assert_eq!(clase_de(b"GIF89a"), None);
    assert_eq!(clase_de(b"<html>"), None);
    assert_eq!(clase_de(&[]), None);

    let f = en_disco("texto.png", b"esto no es una imagen");
    let e = lee(&f).unwrap_err();
    assert!(e.contains("not a PNG or a JPEG"), "{e}");
    let _ = std::fs::remove_file(&f);
}

/// Una captura de pantalla grande no le dice mas al modelo que la misma a 896:
/// le dice lo mismo gastando fichas de la ventana y memoria de la tarjeta que
/// tiene el modelo cargado.
#[test]
fn una_imagen_grande_se_encoge_y_una_pequena_va_tal_cual() {
    let grande = en_disco("grande.png", &png(1920, 1080));
    let m = lee(&grande).expect("no se leyo");
    let (w, h) = m.reescalada.expect("no se reescalo");
    assert!(w <= LADO && h <= LADO, "{w}x{h} sigue siendo grande");
    // Guardando la proporcion: una captura estirada seria otra pantalla.
    assert!(
        ((w as f32 / h as f32) - 1920.0 / 1080.0).abs() < 0.01,
        "{w}x{h} no guarda la proporcion"
    );
    assert_eq!(
        clase_de(&m.bytes),
        Some("png"),
        "lo reescalado no es un PNG"
    );
    assert_eq!(lunarbar::clip::png_size(&m.bytes), Some((w, h)));
    let _ = std::fs::remove_file(&grande);

    // Lo que ya cabe se manda TAL CUAL: reescribirlo seria perder detalle por
    // nada, y el detalle de un boceto pequeño es justo lo que se mira.
    let bytes = png(320, 240);
    let chico = en_disco("chico.png", &bytes);
    let m = lee(&chico).expect("no se leyo");
    assert_eq!(m.reescalada, None);
    assert_eq!(m.bytes, bytes);
    let _ = std::fs::remove_file(&chico);
}

/// Un JPEG va entero porque aqui no hay con que descomprimirlo, y eso es mejor
/// que rechazarlo: el modelo puede mirarlo igual.
#[test]
fn un_jpeg_va_entero_y_se_dice_que_es_un_jpeg() {
    let mut datos = vec![0xff, 0xd8, 0xff, 0xe0];
    datos.extend(std::iter::repeat_n(0x20u8, 4096));
    let f = en_disco("foto.jpg", &datos);
    let m = lee(&f).expect("no se leyo");
    assert_eq!(m.clase, "jpeg");
    assert_eq!(m.reescalada, None);
    assert_eq!(m.bytes.len(), datos.len());
    let _ = std::fs::remove_file(&f);
}

/// **Sin huella, la misma palabra con dos imagenes distintas seria la misma
/// entrada de cache**: se pide «esto» con una captura y la segunda vez sale la
/// escena de la primera.
#[test]
fn dos_imagenes_distintas_no_tienen_la_misma_huella() {
    let a = Mirada {
        bytes: png(8, 8),
        clase: "png",
        reescalada: None,
    };
    let b = Mirada {
        bytes: png(9, 9),
        clase: "png",
        reescalada: None,
    };
    assert_ne!(
        huella(std::slice::from_ref(&a)),
        huella(std::slice::from_ref(&b))
    );
    // Sin imagenes no hay huella, o la clave de siempre cambiaria y se
    // perderia toda la cache que ya esta en disco.
    assert_eq!(huella(&[]), "");
    // Y el orden cuenta: dos capturas en otro orden son otra peticion.
    assert_ne!(huella(&[a.clone(), b.clone()]), huella(&[b, a]));
}

/// Una ruta la escribe quien sea, y un fichero que no esta no es un fallo del
/// servidor: es algo que hay que decir.
#[test]
fn un_fichero_que_no_esta_se_dice_con_su_nombre() {
    let e = lee(std::path::Path::new(
        "/tmp/helios-no-existe-de-ningun-modo.png",
    ))
    .unwrap_err();
    assert!(e.contains("cannot read"), "{e}");
    assert!(e.contains("helios-no-existe-de-ningun-modo.png"), "{e}");
}
