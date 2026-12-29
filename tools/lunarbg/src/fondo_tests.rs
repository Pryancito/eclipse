use super::*;

/// Las cuatro formas del ajuste se leen, y lo que no se entiende deja el tema.
///
/// Lo último es lo que importa: un fondo mal escrito tiene que dejar el
/// escritorio como estaba, no en negro.
#[test]
fn las_cuatro_formas_se_leen_y_lo_demas_deja_el_tema() {
    assert_eq!(de_valor("tema"), Some(Fondo::Tema));
    assert_eq!(de_valor("TEMA"), Some(Fondo::Tema), "como se escriba");
    assert_eq!(
        de_valor("color:#102030"),
        Some(Fondo::Color(0x10, 0x20, 0x30))
    );
    assert_eq!(
        de_valor("imagen:/root/foto.png"),
        Some(Fondo::Imagen(PathBuf::from("/root/foto.png")))
    );
    for malo in [
        "",
        "azul",
        "color:",
        "color:#12345",
        "color:#12345g",
        "color:rojo",
        // Una ruta relativa dependería de desde dónde se lanzó el fondo, y en
        // un servicio del arranque eso no es ningún sitio en particular.
        "imagen:foto.png",
        "imagen:",
    ] {
        assert_eq!(de_valor(malo), None, "«{malo}» no se entiende");
    }
    // Y lo que no se entiende, leído de un fichero, es el tema.
    assert_eq!(de_texto("origen=azul\n"), None);
}

/// Corona es **otro valor de ESTA clave**, que es como se acordó con el hilo
/// de LunarAI cuando todavía no existía: no un mecanismo aparte ni un fichero
/// nuevo, para que el agente sólo tenga que saber poner `origen=`.
#[test]
fn corona_es_otro_valor_de_esta_misma_clave() {
    assert_eq!(de_valor("corona"), Some(Fondo::Corona));
    assert_eq!(de_valor("CORONA"), Some(Fondo::Corona), "como se escriba");
    assert_eq!(de_texto("origen=corona\n"), Some(Fondo::Corona));
    assert_eq!(CLAVE, "origen");
    assert_eq!(FICHERO, "/etc/eclipse/wallpaper");
}

/// El primer valor gana y lo comentado no cuenta, como en `/etc/eclipse/look`.
#[test]
fn el_primer_valor_gana_y_los_comentarios_no_cuentan() {
    let t = "# origen=color:#ff0000\n\norigen = color:#001122\norigen=tema\n";
    assert_eq!(de_texto(t), Some(Fondo::Color(0x00, 0x11, 0x22)));
    // Otra clave del mismo fichero (las de Corona, cuando lleguen) no estorba.
    let t = "corona_gasto=bajo\norigen=tema\n";
    assert_eq!(de_texto(t), Some(Fondo::Tema));
    // Sin la clave no hay ajuste, que es «el de siempre».
    assert_eq!(de_texto("otra=cosa\n"), None);
}

/// **Sin fichero, el fondo es el de siempre.**
///
/// Es la condición que pidió el hilo de LunUI, y la que hace que esto no cambie
/// ninguna máquina que ya existe.
#[test]
fn sin_fichero_el_fondo_es_el_de_siempre() {
    assert_eq!(de_fichero(Path::new("/no/existe/wallpaper")), Fondo::Tema);
    assert_eq!(Fondo::default(), Fondo::Tema);
}

/// Lo escrito se vuelve a leer igual: `eclipse-fondo` escribe lo que esto lee.
#[test]
fn lo_escrito_se_vuelve_a_leer() {
    for f in [
        Fondo::Tema,
        Fondo::Color(0, 0, 0),
        Fondo::Color(0xff, 0x7f, 0x01),
        Fondo::Imagen(PathBuf::from("/root/Imagenes/foto.png")),
        Fondo::Corona,
    ] {
        let v = como_valor(&f);
        assert_eq!(de_valor(&v), Some(f.clone()), "ida y vuelta de {v}");
        // Y también a través del fichero entero.
        assert_eq!(de_texto(&format!("origen={v}\n")), Some(f));
    }
    // El color se escribe en minúsculas y con seis dígitos siempre: un `#f0a`
    // no lo lee nadie.
    assert_eq!(como_valor(&Fondo::Color(0xf0, 0x0a, 0x00)), "color:#f00a00");
}

/// Un color liso sale del tamaño pedido y **en el orden de la base**: B, G, R,
/// 0xff.
///
/// Un rojo y un azul cambiados se ven desde la puerta, pero sólo en una
/// pantalla; aquí lo que lo dice es este test.
#[test]
fn un_color_liso_sale_en_el_orden_de_la_base() {
    let v = liso(3, 2, (0x11, 0x22, 0x33)).unwrap();
    assert_eq!(v.len(), 3 * 2 * 4);
    for px in v.chunks_exact(4) {
        assert_eq!(px, [0x33, 0x22, 0x11, 0xff], "B, G, R, opaco");
    }
    // Una pantalla de cero no es un fondo, y no se reserva memoria por ella.
    assert_eq!(liso(0, 0, (1, 2, 3)).map(|v| v.len()), Some(0));
}

/// El color se escribe con y sin almohadilla, que es como lo teclea una
/// persona.
#[test]
fn un_color_se_escribe_con_y_sin_almohadilla() {
    assert_eq!(rgb("#001122"), Some((0, 0x11, 0x22)));
    assert_eq!(rgb("001122"), Some((0, 0x11, 0x22)));
    assert_eq!(
        rgb("  #AABBCC  "),
        Some((0xaa, 0xbb, 0xcc)),
        "y en mayúsculas"
    );
    assert_eq!(rgb("#123"), None, "tres dígitos no");
    assert_eq!(rgb("#0011223"), None);
    assert_eq!(rgb(""), None);
}

/// **Una imagen CUBRE la pantalla**: se escala por el lado que más falta y lo
/// que sobra se recorta por igual a los dos lados.
///
/// Un fondo con franjas negras parece una imagen que no cargó, y una estirada
/// hasta deformarse se nota en cualquier cara.
#[test]
fn una_imagen_cubre_la_pantalla_sin_deformarse() {
    // Una foto 4:3 en una pantalla 16:9: manda el ancho, y sobra alto.
    let (e, dx, dy) = encaje(1024, 768, 1920, 1080).unwrap();
    assert!((e - 1920.0 / 1024.0).abs() < 1e-6, "escala {e}");
    assert_eq!(dx, 0.0, "el ancho cuadra justo");
    assert!(dy < 0.0, "sobra alto y se recorta: {dy}");
    // Y lo que sobra, la mitad por cada lado.
    assert!((dy * 2.0 + (768.0 * e - 1080.0)).abs() < 1e-3);

    // Una panorámica en una pantalla 16:9: manda el alto.
    let (e, dx, dy) = encaje(3840, 1080, 1920, 1080).unwrap();
    assert!((e - 1.0).abs() < 1e-6, "escala {e}");
    assert!(dx < 0.0, "sobra ancho: {dx}");
    assert_eq!(dy, 0.0);

    // Del tamaño exacto, ni escala ni recorte.
    assert_eq!(encaje(1920, 1080, 1920, 1080), Some((1.0, 0.0, 0.0)));
    // Y una imagen o una pantalla sin tamaño no se coloca en ninguna parte.
    assert_eq!(encaje(0, 768, 1920, 1080), None);
    assert_eq!(encaje(1024, 0, 1920, 1080), None);
    assert_eq!(encaje(1024, 768, 0, 1080), None);
    assert_eq!(encaje(1024, 768, 1920, 0), None);
}

/// Una imagen que no se puede leer dice POR QUÉ, y un JPEG lo dice por su
/// nombre.
///
/// Sin eso, «no se pudo leer la imagen» no distingue un fichero roto de un
/// formato que no se entiende, y la cura de cada uno es distinta.
#[test]
fn una_imagen_que_falla_dice_por_que() {
    let dir = std::env::temp_dir().join(format!("lunarbg-fondo-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    let e = de_imagen(&dir.join("no-esta.png"), 8, 8).unwrap_err();
    assert!(e.contains("no se pudo leer"), "{e}");
    assert!(e.contains("no-esta.png"), "{e}");

    // Un JPEG de verdad empieza por estos tres bytes, y es el caso que se va a
    // dar: la gente tiene fotos, no PNGs.
    let jpeg = dir.join("foto.jpg");
    std::fs::write(&jpeg, [0xff, 0xd8, 0xff, 0xe0, 0, 0]).unwrap();
    let e = de_imagen(&jpeg, 8, 8).unwrap_err();
    assert!(e.contains("JPEG"), "{e}");
    assert!(e.contains("sólo se entiende PNG"), "{e}");

    // Y un fichero que no es ninguna de las dos cosas no se llama JPEG.
    let roto = dir.join("roto.png");
    std::fs::write(&roto, b"esto no es un png").unwrap();
    let e = de_imagen(&roto, 8, 8).unwrap_err();
    assert!(!e.contains("JPEG"), "{e}");
    assert!(e.contains("PNG"), "{e}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Una imagen de verdad se pinta, del tamaño de la pantalla y con sus colores
/// en el orden de la base.
#[test]
fn una_imagen_se_pinta_del_tamano_de_la_pantalla() {
    let dir = std::env::temp_dir().join(format!("lunarbg-fondo-pinta-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // Un PNG de un solo píxel rojo, escrito con tiny-skia, que es quien lo va a
    // leer: así lo que se prueba es el camino entero y no un fichero pegado
    // aquí a mano.
    let mut p = tiny_skia::Pixmap::new(2, 2).unwrap();
    for px in p.pixels_mut() {
        *px = tiny_skia::PremultipliedColorU8::from_rgba(0xcc, 0x22, 0x11, 0xff).unwrap();
    }
    let ruta = dir.join("rojo.png");
    std::fs::write(&ruta, p.encode_png().unwrap()).unwrap();

    let v = de_imagen(&ruta, 4, 4).unwrap();
    assert_eq!(v.len(), 4 * 4 * 4);
    for px in v.chunks_exact(4) {
        assert_eq!(px, [0x11, 0x22, 0xcc, 0xff], "B, G, R, opaco");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
