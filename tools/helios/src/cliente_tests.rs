//! The client's own arithmetic: `--dump`'s argument, the toplevel state array,
//! and fitting a scene to a window of another size.

use super::*;

#[test]
fn a_dump_path_with_a_size_on_it_is_split_and_one_without_keeps_the_scenes_own() {
    assert_eq!(
        partir_volcado("/tmp/a.raw:640x360", 320, 240),
        ("/tmp/a.raw".into(), 640, 360)
    );
    assert_eq!(
        partir_volcado("/tmp/a.raw", 320, 240),
        ("/tmp/a.raw".into(), 320, 240)
    );
    // A colon that is not a size is part of the path.
    assert_eq!(
        partir_volcado("/tmp/a:b.raw", 320, 240),
        ("/tmp/a:b.raw".into(), 320, 240)
    );
    assert_eq!(
        partir_volcado("/tmp/a.raw:big", 320, 240),
        ("/tmp/a.raw:big".into(), 320, 240)
    );
    // Tiny asks still render something a person can look at.
    let (_, w, h) = partir_volcado("/tmp/a.raw:1x1", 320, 240);
    assert_eq!((w, h), (MIN_DUMP_W, MIN_DUMP_H));
}

#[test]
fn the_focused_window_is_found_in_a_packed_state_array() {
    let act = TOPLEVEL_STATE_ACTIVATED.to_ne_bytes();
    assert!(estado_tiene(&act, TOPLEVEL_STATE_ACTIVATED));
    let mut dos = Vec::new();
    dos.extend_from_slice(&1u32.to_ne_bytes());
    dos.extend_from_slice(&act);
    assert!(estado_tiene(&dos, TOPLEVEL_STATE_ACTIVATED));
    assert!(!estado_tiene(&1u32.to_ne_bytes(), TOPLEVEL_STATE_ACTIVATED));
    assert!(!estado_tiene(&[], TOPLEVEL_STATE_ACTIVATED));
    // A trailing partial value is ignored and not read past.
    assert!(!estado_tiene(&[2, 0, 0], TOPLEVEL_STATE_ACTIVATED));
}

fn escena_de(ancho: u32, alto: u32) -> Escena {
    Escena {
        titulo: "t".into(),
        ancho,
        alto,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos: vec![escena::Elemento {
            tipo: "rect".into(),
            x: 10.0,
            y: 10.0,
            ancho: 100.0,
            alto: 50.0,
            alfa: 1.0,
            puntos: vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0]],
            centro: Some([5.0, 5.0]),
            tam: 12.0,
            ..Default::default()
        }],
    }
}

#[test]
fn a_window_the_size_of_the_scene_leaves_the_scene_alone() {
    let es = escena_de(320, 240);
    assert_eq!(escalada(&es, 320, 240), es);
}

/// A scene stretched to fit would be a smear; it is scaled by the smaller
/// ratio and centred, so it keeps its proportions.
#[test]
fn a_scene_in_a_wider_window_keeps_its_proportions_and_is_centred() {
    let es = escena_de(100, 100);
    let out = escalada(&es, 400, 200);
    // The smaller ratio is 2, and the spare 200 px of width are split in two.
    let el = &out.elementos[0];
    assert_eq!(el.ancho, 200.0);
    assert_eq!(el.alto, 100.0);
    assert_eq!(el.x, 10.0 * 2.0 + 100.0);
    assert_eq!(el.y, 10.0 * 2.0);
    assert_eq!(out.ancho, 400);
    assert_eq!(out.alto, 200);
}

/// Everything with a length in it has to be scaled, or a scene at twice the
/// size draws hairlines and six-pixel text.
#[test]
fn every_length_in_an_element_is_scaled_and_not_just_its_position() {
    let es = escena_de(100, 100);
    let out = escalada(&es, 200, 200);
    let el = &out.elementos[0];
    assert_eq!(el.tam, 24.0);
    assert_eq!(el.puntos[2], [20.0, 20.0]);
    assert_eq!(el.centro, Some([10.0, 10.0]));
}

/// A scaled scene is still a scene Helios will draw.
#[test]
fn a_scaled_scene_is_still_within_the_bounds() {
    let es = escena_de(640, 360);
    for (w, h) in [(160, 120), (1920, 1080), (640, 1080)] {
        let out = escalada(&es, w, h);
        assert_eq!(out.revisar(), Ok(()), "{w}x{h} came out invalid");
    }
}

// ── the message under the field ─────────────────────────────────────────────

/// The box drew the failure as ONE line and clipped it at its right edge, so
/// the part that says what went wrong ran off the screen. Moebius' photos are
/// that: «...expected struct Generada at line 1» and nothing after it.
#[test]
fn a_message_too_long_for_the_box_is_cut_into_lines_and_not_off_the_edge() {
    let largo = "ollama answered something that is not JSON: invalid type: integer `165`, \
                 expected struct Generada at line 1 column 2";
    let lineas = en_lineas(largo, 40, 5);
    assert!(lineas.len() > 1, "{lineas:?}");
    for l in &lineas {
        assert!(
            l.chars().count() <= 40,
            "«{l}» is {} wide",
            l.chars().count()
        );
    }
    // Nothing is lost: every word is still there, in order.
    let rearmado = lineas.join(" ");
    let palabras: Vec<&str> = largo.split_whitespace().collect();
    assert_eq!(rearmado.split_whitespace().collect::<Vec<_>>(), palabras);
}

#[test]
fn a_message_that_fits_is_left_as_one_line() {
    assert_eq!(
        en_lineas("escribe una palabra", 40, 5),
        vec!["escribe una palabra"]
    );
    assert!(en_lineas("", 40, 5).is_empty());
}

/// Failures from ollama carry paths, JSON and model names with no spaces in
/// them at all; a word longer than the box has to break somewhere or it is
/// simply not shown.
#[test]
fn a_word_longer_than_the_box_is_broken_rather_than_dropped() {
    let lineas = en_lineas(&"a".repeat(25), 10, 5);
    assert_eq!(lineas, vec!["aaaaaaaaaa", "aaaaaaaaaa", "aaaaa"]);
    // And it still breaks when there is already something on the line.
    let lineas = en_lineas("hola aaaaaaaaaaaaaaa", 10, 5);
    assert_eq!(lineas, vec!["hola", "aaaaaaaaaa", "aaaaa"]);
}

/// A box that grew to half the screen for one failure would hide the desktop
/// it is telling you about.
#[test]
fn past_its_last_line_the_message_is_cut_with_an_ellipsis() {
    let lineas = en_lineas(&"palabra ".repeat(100), 20, 3);
    assert_eq!(lineas.len(), 3);
    assert!(lineas[2].ends_with("..."), "«{}»", lineas[2]);
    assert!(lineas[2].chars().count() <= 20);
}

/// A box one character wide is not a box, but it must not divide by zero or
/// loop for ever either.
#[test]
fn an_absurdly_narrow_box_still_terminates() {
    assert_eq!(en_lineas("ab", 1, 9), vec!["a", "b"]);
    assert_eq!(en_lineas("ab", 0, 9), vec!["a", "b"]);
}

/// A press is matched against the SCALED scene, so a key found at one window
/// size is found at every other.
///
/// This is the one piece of what-can-be-pressed that lives in the client, and
/// getting it wrong is a calculator whose keys all answer one key to the left
/// as soon as the window is resized.
#[test]
fn una_tecla_se_pulsa_donde_se_dibuja_sea_cual_sea_el_tamaño_de_la_ventana() {
    let es = escena::Escena::leer(
        r##"{"titulo":"c","ancho":200,"alto":200,"fondo":"#000000","frente":"#ffffff",
        "elementos":[
          {"tipo":"texto","x":10,"y":40,"texto":"0","tam":20,"nombre":"p"},
          {"tipo":"rect","x":100,"y":100,"ancho":40,"alto":40,
           "accion":"escribe","destino":"p","valor":"7"}
        ]}"##,
    )
    .unwrap();
    let est = Estado::nueva(&es);
    // At its own size: the middle of the key.
    let aqui = escalada(&es, 200, 200);
    assert_eq!(
        helios::estado::pulsado(&aqui, &est, 120.0, 120.0).map(|el| el.valor.clone()),
        Some("7".into())
    );
    // Twice as big: the same key, at twice the distance.
    let doble = escalada(&es, 400, 400);
    assert_eq!(
        helios::estado::pulsado(&doble, &est, 240.0, 240.0).map(|el| el.valor.clone()),
        Some("7".into())
    );
    // And where the key USED to be there is now nothing.
    assert!(helios::estado::pulsado(&doble, &est, 120.0, 120.0).is_none());
    // Scaling keeps what makes it a control.
    assert_eq!(doble.elementos[1].destino, "p");
    assert_eq!(doble.elementos[0].nombre, "p");
}

/// A box with nothing connected: enough to ask it what it would say.
fn caja_de_prueba(fase: Fase) -> Caja {
    Caja {
        compositor: None,
        shm: None,
        capa: None,
        seat: None,
        teclado: None,
        gestor_top: None,
        superficie: None,
        capa_sup: None,
        buffer: None,
        map: std::ptr::null_mut(),
        len: 0,
        w: 420,
        h: 0,
        escala: 1,
        tops: Vec::new(),
        texto: String::new(),
        sobre: String::new(),
        retoca: None,
        pasos: Vec::new(),
        salida: None,
        imagenes: Vec::new(),
        control: false,
        fase,
        creciendo: None,
        respuesta: None,
        lang: Lang::current(),
        hecho: false,
    }
}

#[test]
fn el_cajetin_dice_el_porcentaje_mientras_compone() {
    // What Moebius asked for on the 27th: a percentage while the model builds
    // the composition.
    let con = caja_de_prueba(Fase::Componiendo(Instant::now(), Some(42)));
    let dice = con.pista();
    assert!(dice.contains("42 %"), "«{dice}» says no percentage");

    // And before the first one arrives there is nothing to claim -- the model
    // may still be loading -- so the box says how long it has been and no
    // more, rather than a 0 % that looks stuck.
    let sin = caja_de_prueba(Fase::Componiendo(Instant::now(), None));
    assert!(!sin.pista().contains('%'), "«{}»", sin.pista());

    // The seconds stay in both: a percentage alone does not say whether
    // anything is moving.
    assert!(dice.contains(" s"), "«{dice}»");
    assert!(sin.pista().contains(" s"), "«{}»", sin.pista());

    // 100 % is only ever the end, and the end opens the window, so the box
    // never shows it: the hint is the same sentence either way.
    let cien = caja_de_prueba(Fase::Componiendo(Instant::now(), Some(100)));
    assert!(cien.pista().contains("100 %"), "«{}»", cien.pista());
}

/// El cursor del cajetin, de su foto del 27-dic: salia DENTRO del texto de
/// ayuda («palab|ra») en vez de al principio del campo vacio.
#[test]
fn el_cursor_del_cajetin_no_se_mete_en_el_texto() {
    // Con el campo vacio lo pintado es la ayuda, no lo escrito: el cursor va
    // donde caera la primera letra, no detras de una palabra que nadie
    // escribio.
    assert_eq!(super::caret_x(36, 190, true), 36);
    // Y con texto, detras de el: `text_px` da el ANCHO, asi que hay que
    // sumarle donde empieza el texto. Sin eso el cursor se corria hacia atras
    // justo el margen del campo.
    assert_eq!(super::caret_x(36, 190, false), 226);
}

/// Desde que el modelo mide la escena, su tamaño es el de lo que dibujo, y eso
/// puede ser mas grande que el monitor: 4096 px de lado es un tamaño valido y
/// no hay pantalla que los tenga. Una ventana asi la recorta el compositor, y
/// lo que se pierde es el borde de abajo, que es justo donde acaba la escena.
#[test]
fn una_ventana_nunca_es_mas_grande_que_la_pantalla() {
    // Sin pantalla conocida, el tamaño es el que pidio la escena.
    assert_eq!(cabe_en_la_pantalla(2000, 1500, None), (2000, 1500));
    assert_eq!(cabe_en_la_pantalla(2000, 1500, Some((0, 0))), (2000, 1500));

    // Lo que cabe, se queda como esta: nada de encoger una ventana pequeña.
    assert_eq!(
        cabe_en_la_pantalla(640, 360, Some((1920, 1080))),
        (640, 360)
    );

    // Y lo que no cabe se encoge GUARDANDO LA PROPORCION, que es la misma
    // cuenta que hace luego el escalado: encogerla en un solo eje dejaria la
    // escena entre dos bandas de fondo.
    let (w, h) = cabe_en_la_pantalla(4096, 2048, Some((1920, 1080)));
    assert!(w <= 1920 && h <= 1080, "{w}x{h} no cabe");
    assert!(
        ((w as f32 / h as f32) - 2.0).abs() < 0.01,
        "{w}x{h} no guarda la proporcion"
    );
    // Con margen, para que no quede debajo de las barras del escritorio.
    assert!(w < 1920, "{w} es toda la pantalla de ancho");

    // Un monitor vertical acota por el otro lado.
    let (w, h) = cabe_en_la_pantalla(2000, 2000, Some((1080, 1920)));
    assert!(w <= 972 && h <= 972, "{w}x{h} no cabe de ancho");

    // Y nunca por debajo de lo que la escena puede medir.
    let (w, h) = cabe_en_la_pantalla(4096, 4096, Some((100, 100)));
    assert!(w >= helios::escena::MIN_LADO && h >= helios::escena::MIN_LADO);
}

/// **Super++ y Super+− los pidio Moebius el 27-dic**, y donde esta el `+` lo
/// decide la distribucion: aqui no hay keymap, solo codigos de evdev. Los del
/// teclado numerico valen en todas; los otros son la comodidad de cada una.
#[test]
fn el_mas_y_el_menos_se_reconocen_en_las_dos_distribuciones() {
    // Teclado numerico: iguales en US y en ES.
    assert_eq!(afina_o_deshace(78), Some(1));
    assert_eq!(afina_o_deshace(74), Some(-1));
    // US: `+` es shift sobre KEY_EQUAL, `-` es KEY_MINUS.
    assert_eq!(afina_o_deshace(13), Some(1));
    assert_eq!(afina_o_deshace(12), Some(-1));
    // ES: `+` a la derecha de la P, `-` donde US tiene la barra.
    assert_eq!(afina_o_deshace(27), Some(1));
    assert_eq!(afina_o_deshace(53), Some(-1));
    // Y una tecla cualquiera no es ninguna de las dos: lo que no se reconoce
    // sigue su camino al control de la escena.
    for t in [1, 28, 57, 30, 2] {
        assert_eq!(afina_o_deshace(t), None, "la tecla {t} no es mas ni menos");
    }
}

/// Lo que viaja al servidor es la CADENA ENTERA, no la ultima palabra: es la
/// clave de la cache, y por eso deshacer un paso es una lectura y no otra
/// composicion.
#[test]
fn los_pasos_viajan_como_una_sola_palabra() {
    let pasos = vec!["calculadora".to_string()];
    assert_eq!(
        cadena_de(&pasos, " con teclas grandes "),
        format!("calculadora{SEPARADOR}con teclas grandes")
    );
    // Sin nada escrito, la cadena es la de los pasos dados.
    assert_eq!(cadena_de(&pasos, "   "), "calculadora");
    // Y un paso vacio no abre un hueco en la clave, que daria una entrada de
    // cache distinta para el mismo diseño.
    assert_eq!(
        cadena_de(&["".to_string(), "a".into()], "b"),
        format!("a{SEPARADOR}b")
    );
    assert_eq!(cadena_de(&[], ""), "");
}

/// Deshacer vuelve a la cadena de antes; con un solo paso no hay nada atras.
#[test]
fn deshacer_devuelve_la_cadena_del_paso_anterior() {
    let pasos: Vec<String> = vec!["a".into(), "b".into(), "c".into()];
    assert_eq!(un_paso_menos(&pasos), Some(format!("a{SEPARADOR}b")));
    assert_eq!(un_paso_menos(&pasos[..2]), Some("a".to_string()));
    // Un solo paso: lo de antes era ninguna escena, y eso no es volver atras.
    assert_eq!(un_paso_menos(&pasos[..1]), None);
    assert_eq!(un_paso_menos(&[]), None);
}

/// Afinando, el cajetin NO dice «escribe una palabra»: la escena ya esta
/// hecha y lo que se le pide es un cambio. Si dijera lo mismo que al
/// componer, lo escrito parecería que empieza de cero.
#[test]
fn el_cajetin_que_afina_pide_un_cambio_y_no_una_palabra() {
    let nueva = caja_de_prueba(Fase::Escribiendo);
    let mut afina = caja_de_prueba(Fase::Escribiendo);
    afina.sobre = "{\"titulo\":\"x\"}".into();
    assert!(!nueva.afinando());
    assert!(afina.afinando());
    assert_ne!(nueva.pista(), afina.pista());
    // Y un fallo se dice igual en los dos: es el mismo fallo.
    let mut a = caja_de_prueba(Fase::Fallo("vaya".into()));
    a.sobre = "{}".into();
    assert_eq!(a.pista(), "vaya");
}

/// El cajetin dice cuantas imagenes lleva, porque una imagen adjunta que no se
/// ve en ninguna parte es una imagen que se manda por sorpresa.
#[test]
fn el_cajetin_dice_las_imagenes_que_lleva() {
    let mut c = caja_de_prueba(Fase::Escribiendo);
    assert_eq!(c.dice_las_imagenes(), None);
    let sin = c.pista();

    c.imagenes.push("/tmp/una.png".into());
    let una = c.dice_las_imagenes().expect("no dijo la imagen");
    assert!(c.pista().contains(&una), "la pista no la nombra");
    assert_ne!(c.pista(), sin);

    // Con dos, el texto es otro: «1 imagenes» no se dice.
    c.imagenes.push("/tmp/otra.png".into());
    let dos = c.dice_las_imagenes().expect("no dijo las imagenes");
    assert_ne!(dos, una);
    assert!(dos.contains('2'), "{dos}");
}

/// Ctrl+V con nada copiado lo dice: una tecla que no hace nada visible parece
/// una tecla rota. Y sin Control, la «v» es una letra de la palabra.
#[test]
fn pegar_sin_nada_copiado_lo_dice_y_la_v_sola_escribe() {
    let mut c = caja_de_prueba(Fase::Escribiendo);
    // Sin Control: la tecla escribe su letra, no pega.
    c.tecla(KEY_V_WL);
    assert_eq!(c.texto, "v");
    assert!(c.imagenes.is_empty());

    // Nada copiado: se dice, y no se adjunta nada.
    c.adjunta(None);
    assert!(c.imagenes.is_empty(), "adjunto algo que no hay");
    assert!(
        matches!(c.fase, Fase::Fallo(_)),
        "no dijo que no hay ninguna"
    );

    // Una copiada: se adjunta y el cajetin vuelve a estar escribiendo, porque
    // pegar no es un fallo del que haya que salir.
    c.adjunta(Some("/tmp/una.png".into()));
    assert_eq!(c.imagenes, vec!["/tmp/una.png".to_string()]);
    assert!(matches!(c.fase, Fase::Escribiendo));

    // Y no se pasa del tope: cada imagen ocupa su parte de la ventana del
    // modelo, y la quinta no deja sitio para la escena.
    for i in 0..10 {
        c.adjunta(Some(format!("/tmp/{i}.png").into()));
    }
    assert_eq!(c.imagenes.len(), helios::protocolo::MAX_IMAGENES);
}

/// **Un «no se» dice POR QUE**, que es lo que pidio Moebius el 28-dic: «ante un
/// "no se" quiero saber porque». Cada uno de los cuatro motivos se arregla de
/// otra manera, asi que saber cual es, es saber que hacer; sin el, un «no se»
/// es una pared.
#[test]
fn un_no_se_enseña_el_motivo_y_lo_que_haria_falta() {
    let t = dicho_del_no_se(
        "no se que es un condensador de fluzo",
        "no_entiendo_la_palabra",
        "una frase diciendo que es",
    );
    // Lo que dijo el modelo, y lo que le haria falta.
    assert!(t.contains("condensador de fluzo"), "{t}");
    assert!(t.contains("una frase diciendo que es"), "{t}");
    // Y el motivo, en palabras de Helios: es lo que dice que hacer.
    assert!(t.contains("explicasela") || t.contains("explain it"), "{t}");

    // Los otros tres motivos dicen cada uno lo suyo, y ninguno dice lo del
    // otro: son cuatro curas distintas.
    let grande = dicho_del_no_se("es una suite entera", "demasiado_grande", "partirlo");
    assert!(
        grande.contains("una vez") || grande.contains("one answer"),
        "{grande}"
    );
    let pieza = dicho_del_no_se("necesita sonar", "falta_una_pieza_en_helios", "sonido");
    assert!(
        pieza.contains("no puede hacer") || pieza.contains("cannot do"),
        "{pieza}"
    );
    let modelo = dicho_del_no_se("no puedo", "no_doy_mas", "otro modelo");
    assert!(
        modelo.contains("mas capaz") || modelo.contains("more capable"),
        "{modelo}"
    );

    // **Un motivo que este Helios no conoce no se inventa**: se calla y deja
    // hablar al modelo, que para eso manda su frase. Un Helios viejo contra un
    // heliosd nuevo no puede enseñar una categoria en blanco.
    let raro = dicho_del_no_se("lo que sea", "algo_que_no_existe", "");
    assert!(raro.contains("lo que sea"), "{raro}");
    assert!(!raro.contains("algo_que_no_existe"), "{raro}");
    // Y sin «necesito» no se enseña la etiqueta vacia.
    assert!(!raro.trim_end().ends_with(':'), "{raro}");
}

/// **Afinar una escena que salio de una foto no se hace a ciegas.** Lo conto
/// Moebius el 28-dic: «la calculadora hecha con imagen no se mejora con
/// SUPER+'+', aparece siempre igual». El cajetin del afinado nacia sin
/// imagenes, asi que el modelo recibia la escena y la frase **pero ya no
/// aquello de lo que la compuso**, y lo mas facil entonces es devolver casi lo
/// mismo.
#[test]
fn la_ventana_se_acuerda_de_las_imagenes_para_afinar() {
    let dos = vec!["/tmp/una.png".to_string(), "/tmp/otra.png".to_string()];
    assert_eq!(
        banderas_de_imagenes(&dos),
        vec!["--imagen", "/tmp/una.png", "--imagen", "/tmp/otra.png"]
    );
    // Y sin fotos no se añade ninguna bandera: una peticion sin ellas tiene que
    // seguir siendo exactamente la de siempre.
    assert!(banderas_de_imagenes(&[]).is_empty());
}

/// **Super+S es la S y nada mas**, y lo que se guarda se avisa en pantalla.
#[test]
fn guardar_la_ventana_se_dice_en_la_barra() {
    // La misma tecla fisica en las dos distribuciones de la imagen, como la
    // `V` de pegar: lo que cambia de una a otra son los signos, no las letras.
    assert_eq!(KEY_S_WL, 31);
    // Y no es ninguna de las de afinar o deshacer, que son las otras dos de
    // Super: una tecla con dos significados es una de las dos sin funcionar.
    assert!(afina_o_deshace(KEY_S_WL).is_none());

    let bien = aviso_de_guardado("Calculadora", true);
    assert!(bien.body.contains("Calculadora"), "{:?}", bien.body);
    assert_eq!(bien.severity, lunarbar::hunter_notify::Severity::Info);
    // Y que algo no se pueda guardar no es un aviso cualquiera: si no se dice,
    // la persona se queda creyendo que tiene el programa en el menu.
    let mal = aviso_de_guardado("Calculadora", false);
    assert_eq!(mal.severity, lunarbar::hunter_notify::Severity::Warn);
    assert_ne!(mal.title, bien.title);
}

/// **Pisar un fichero que ya esta se pregunta**, y la pregunta lleva sus dos
/// botones: el silencio no es un si.
#[test]
fn sobrescribir_un_fichero_se_pregunta_con_dos_botones() {
    let bien = aviso_de_archivo("notas.txt", true);
    assert!(bien.body.contains("notas.txt"));
    assert_eq!(bien.severity, lunarbar::hunter_notify::Severity::Info);
    // Que algo no se pueda guardar tiene que verse: si no, la persona se queda
    // creyendo que su lista esta en el disco.
    let mal = aviso_de_archivo("notas.txt", false);
    assert_eq!(mal.severity, lunarbar::hunter_notify::Severity::Warn);
    assert_ne!(mal.title, bien.title);
    // Y la pregunta: dos botones, y **`reply`**, que es lo que hace que la
    // barra escriba cual se pulso. Sin eso la pregunta se enseña, la respuesta
    // no vuelve, y Helios estaria esperando algo que no llega nunca.
    let p = aviso_de_permiso("notas.txt");
    assert!(p.reply, "sin «reply» la respuesta no vuelve");
    let ids: Vec<&str> = p.actions.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(ids, vec!["si", "no"]);
    assert!(p.actions.iter().all(|a| !a.label.is_empty()));
    assert_eq!(p.timeout, Some(PERMISO_SEGUNDOS));
}

/// **Afinando no se crece**: ahi la escena va a la ventana que pidió el
/// cambio, y una ventana nueva a medio componer seria una segunda ventana.
#[test]
fn afinar_no_abre_una_ventana_que_crece() {
    let dir = std::env::temp_dir().join(format!("helios-crece-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let salida = dir.join("afinada.json");
    let mut c = caja_de_prueba(Fase::Componiendo(Instant::now(), None));
    c.salida = Some(salida.to_string_lossy().to_string());
    c.crece(r#"{"titulo":"a medias"}"#, 1, 4);
    assert!(c.creciendo.is_none(), "no hay ventana que crezca");
    assert!(!salida.exists(), "y la escena a medias no se le manda");
    let _ = std::fs::remove_dir_all(&dir);
}

/// **El marco de lo señalado se añade solo al pintar.**
///
/// Lo pidio Moebius el 28-dic: arreglar señalando. Lo que se señala hay que
/// verlo. Va como un elemento mas, de la forma `marco`, **al final y por
/// fuera** de la caja del elemento: asi lo dibujan igual el pintor de la
/// tarjeta y el de la CPU, y no tapa lo que enseña.
#[test]
fn el_marco_rodea_lo_senalado_sin_taparlo() {
    let (es, _) = Escena::leer_tolerante(
        r##"{"titulo":"t","fondo":"#101010","frente":"#e8e8e8","elementos":[
            {"tipo":"rect","x":0,"y":0,"ancho":200,"alto":120},
            {"tipo":"boton","x":20,"y":30,"ancho":40,"alto":20,"texto":"7"}],
            "ancho":200,"alto":120}"##,
    )
    .expect("no se leyo");
    let est = helios::estado::Estado::nueva(&es);
    let con = con_el_marco(&es, &est, 1);
    assert_eq!(con.elementos.len(), es.elementos.len() + 1);
    let m = con.elementos.last().unwrap();
    assert_eq!(m.tipo, "marco");
    // Por fuera: empieza antes y mide mas que lo que rodea.
    assert!(m.x < 20.0 && m.y < 30.0);
    assert!(m.ancho > 40.0 && m.alto > 20.0);
    // En el color del texto de la escena, que es el que se ve sobre su fondo.
    assert_eq!(m.color, "#e8e8e8");
    // Y no es un control: no se traga un clic ni se empareja con nada.
    assert!(m.nombre.is_empty() && m.accion().is_none());
    // Señalar lo que no existe no añade nada, en vez de dibujar un marco
    // suelto en una esquina.
    assert_eq!(
        con_el_marco(&es, &est, 9).elementos.len(),
        es.elementos.len()
    );
}
