//! What a press does, checked here and not on his desktop.
//!
//! All of it is pure: a scene in, a press, and the fields afterwards. The one
//! thing these cannot see is the pointer arriving, which is Wayland's half and
//! lives in the client's own tests.

use super::*;
use crate::escena::Tipo;

/// A field: a named `texto` holding `inicio`.
fn campo(nombre: &str, inicio: &str) -> Elemento {
    Elemento {
        tipo: Tipo::Texto.nombre().into(),
        x: 10.0,
        y: 40.0,
        tam: 20.0,
        texto: inicio.into(),
        nombre: nombre.into(),
        alfa: 1.0,
        ..Default::default()
    }
}

/// A key: a rect that does `accion` to `destino`.
fn tecla_rect(x: f32, y: f32, accion: Accion, valor: &str, destino: &str) -> Elemento {
    Elemento {
        tipo: Tipo::Rect.nombre().into(),
        x,
        y,
        ancho: 40.0,
        alto: 40.0,
        accion: accion.nombre().into(),
        valor: valor.into(),
        destino: destino.into(),
        alfa: 1.0,
        ..Default::default()
    }
}

/// The calculator the model composes, in miniature: a display and the keys for
/// `12+30=`.
fn calculadora() -> Escena {
    Escena {
        titulo: "c".into(),
        ancho: 200,
        alto: 200,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos: vec![
            campo("pantalla", "0"),
            tecla_rect(0.0, 60.0, Accion::Escribe, "1", "pantalla"),
            tecla_rect(50.0, 60.0, Accion::Escribe, "2", "pantalla"),
            tecla_rect(100.0, 60.0, Accion::Escribe, "3", "pantalla"),
            tecla_rect(0.0, 110.0, Accion::Escribe, "0", "pantalla"),
            tecla_rect(50.0, 110.0, Accion::Escribe, "+", "pantalla"),
            tecla_rect(100.0, 110.0, Accion::Calcula, "", "pantalla"),
            tecla_rect(0.0, 160.0, Accion::Borra, "", "pantalla"),
            tecla_rect(50.0, 160.0, Accion::Retrocede, "", "pantalla"),
        ],
    }
}

/// Press the key whose action and value are these, as a person would.
fn pulsa(es: &Escena, est: &mut Estado, a: Accion, valor: &str) -> bool {
    let el = es
        .elementos
        .iter()
        .find(|el| el.accion() == Some(a) && el.valor == valor)
        .expect("the scene has that key");
    est.pulsa(el)
}

#[test]
fn una_escena_sin_campos_no_tiene_estado() {
    let mut es = calculadora();
    es.elementos.retain(|el| !el.es_campo());
    let est = Estado::nueva(&es);
    assert!(!est.hay());
    assert_eq!(est.valor("pantalla"), None);
}

#[test]
fn el_campo_empieza_con_lo_que_dice_la_escena() {
    let es = calculadora();
    let est = Estado::nueva(&es);
    assert_eq!(est.valor("pantalla"), Some("0"));
    // And the element shows it, in place of its own text.
    assert_eq!(est.muestra(&es.elementos[0]), Some("0"));
    // A key is not a field, however it is named.
    assert_eq!(est.muestra(&es.elementos[1]), None);
}

/// The whole of what Moebius asked for: «que la calculadora calcule».
#[test]
fn la_calculadora_calcula() {
    let es = calculadora();
    let mut est = Estado::nueva(&es);
    for (a, v) in [
        (Accion::Escribe, "1"),
        (Accion::Escribe, "2"),
        (Accion::Escribe, "+"),
        (Accion::Escribe, "3"),
        (Accion::Escribe, "0"),
    ] {
        assert!(pulsa(&es, &mut est, a, v));
    }
    assert_eq!(est.valor("pantalla"), Some("12+30"));
    assert!(pulsa(&es, &mut est, Accion::Calcula, ""));
    assert_eq!(est.valor("pantalla"), Some("42"));
}

/// The reason [`Campo::fresco`] exists: a digit after a result starts a new
/// sum, an operator carries on from it.
#[test]
fn un_resultado_es_una_respuesta_no_un_texto_a_medias() {
    let es = calculadora();
    let mut est = Estado::nueva(&es);
    pulsa(&es, &mut est, Accion::Escribe, "1");
    pulsa(&es, &mut est, Accion::Escribe, "+");
    pulsa(&es, &mut est, Accion::Escribe, "1");
    pulsa(&es, &mut est, Accion::Calcula, "");
    assert_eq!(est.valor("pantalla"), Some("2"));
    // A digit replaces the answer...
    pulsa(&es, &mut est, Accion::Escribe, "3");
    assert_eq!(est.valor("pantalla"), Some("3"));
    pulsa(&es, &mut est, Accion::Calcula, "");
    // ...and an operator goes on from it.
    pulsa(&es, &mut est, Accion::Escribe, "+");
    pulsa(&es, &mut est, Accion::Escribe, "1");
    assert_eq!(est.valor("pantalla"), Some("3+1"));
}

#[test]
fn el_primer_digito_no_se_pega_al_cero_de_la_pantalla() {
    let es = calculadora();
    let mut est = Estado::nueva(&es);
    pulsa(&es, &mut est, Accion::Escribe, "3");
    assert_eq!(
        est.valor("pantalla"),
        Some("3"),
        "«03» is not what anyone means"
    );
    pulsa(&es, &mut est, Accion::Escribe, "0");
    assert_eq!(est.valor("pantalla"), Some("30"));
}

#[test]
fn borrar_devuelve_el_campo_a_lo_que_era() {
    let es = calculadora();
    let mut est = Estado::nueva(&es);
    pulsa(&es, &mut est, Accion::Escribe, "1");
    pulsa(&es, &mut est, Accion::Escribe, "2");
    assert!(pulsa(&es, &mut est, Accion::Borra, ""));
    assert_eq!(est.valor("pantalla"), Some("0"));
    // Already there: nothing changed, so nothing is repainted.
    assert!(!pulsa(&es, &mut est, Accion::Borra, ""));
}

#[test]
fn retroceder_quita_una_y_vaciarlo_lo_devuelve_a_su_inicio() {
    let es = calculadora();
    let mut est = Estado::nueva(&es);
    pulsa(&es, &mut est, Accion::Escribe, "1");
    pulsa(&es, &mut est, Accion::Escribe, "2");
    assert!(pulsa(&es, &mut est, Accion::Retrocede, ""));
    assert_eq!(est.valor("pantalla"), Some("1"));
    assert!(pulsa(&es, &mut est, Accion::Retrocede, ""));
    assert_eq!(est.valor("pantalla"), Some("0"), "emptied, it starts over");
}

#[test]
fn una_suma_que_no_es_una_suma_se_queda_como_esta() {
    let es = calculadora();
    let mut est = Estado::nueva(&es);
    pulsa(&es, &mut est, Accion::Escribe, "1");
    pulsa(&es, &mut est, Accion::Escribe, "+");
    // `1+` is half a sum: a calculator that blanked itself here would have
    // eaten what was typed.
    assert!(!pulsa(&es, &mut est, Accion::Calcula, ""));
    assert_eq!(est.valor("pantalla"), Some("1+"));
}

#[test]
fn un_campo_no_crece_sin_fin() {
    let es = calculadora();
    let mut est = Estado::nueva(&es);
    for _ in 0..MAX_CAMPO * 2 {
        pulsa(&es, &mut est, Accion::Escribe, "1");
    }
    let n = est.valor("pantalla").unwrap().chars().count();
    assert!(n <= MAX_CAMPO, "{n} characters is past the limit");
}

#[test]
fn una_accion_hacia_un_campo_que_no_existe_no_hace_nada() {
    let es = calculadora();
    let mut est = Estado::nueva(&es);
    let mut el = tecla_rect(0.0, 0.0, Accion::Escribe, "9", "otra");
    assert!(!est.pulsa(&el));
    // And a shape with no action at all.
    el.accion.clear();
    assert!(!est.pulsa(&el));
    assert_eq!(est.valor("pantalla"), Some("0"));
}

// ── where the press lands ────────────────────────────────────────────────────

#[test]
fn el_clic_da_en_la_tecla_que_se_ve() {
    let es = calculadora();
    let est = Estado::nueva(&es);
    // The middle of the «2» key.
    let el = pulsado(&es, &est, 70.0, 80.0).expect("a key is there");
    assert_eq!(el.valor, "2");
    // Its top-left corner is inside it, and one pixel further out is not.
    assert!(pulsado(&es, &est, 50.0, 60.0).is_some());
    assert!(pulsado(&es, &est, 49.0, 59.0).is_none());
    // The display is not a control, so pressing it does nothing.
    assert!(pulsado(&es, &est, 12.0, 30.0).is_none());
}

#[test]
fn una_etiqueta_encima_de_una_tecla_no_se_traga_el_clic() {
    // This is how a model draws a key: a rect, and a «texto» on top of it. The
    // label is drawn last, so it is topmost, and if it swallowed the press
    // every key on screen would be dead.
    let mut es = calculadora();
    let mut etiqueta = campo("", "2");
    etiqueta.nombre.clear();
    etiqueta.x = 60.0;
    etiqueta.y = 90.0;
    es.elementos.push(etiqueta);
    let est = Estado::nueva(&es);
    let el = pulsado(&es, &est, 65.0, 80.0).expect("the key under the label");
    assert_eq!(el.valor, "2");
}

#[test]
fn la_caja_de_un_texto_cuelga_de_su_linea_base() {
    let es = calculadora();
    let est = Estado::nueva(&es);
    let (x, y, w, h) = caja(&es.elementos[0], &est).unwrap();
    assert_eq!(
        (x, y),
        (10.0, 20.0),
        "«y» is the baseline, so the box is above it"
    );
    assert!(h > 20.0);
    // One character of 20 px, as wide as the painter makes it.
    assert!(
        (w - lunarbar::draw::TEXT_ADVANCE * 20.0).abs() < 0.01,
        "{w}"
    );
}

#[test]
fn un_disco_y_un_poligono_tambien_se_pueden_pulsar() {
    let est = Estado::default();
    let mut d = tecla_rect(0.0, 0.0, Accion::Borra, "", "p");
    d.tipo = Tipo::Disco.nombre().into();
    d.diametro = 30.0;
    assert_eq!(caja(&d, &est), Some((0.0, 0.0, 30.0, 30.0)));
    let mut p = tecla_rect(0.0, 0.0, Accion::Borra, "", "p");
    p.tipo = Tipo::Poligono.nombre().into();
    p.puntos = vec![[5.0, 7.0], [25.0, 7.0], [15.0, 27.0]];
    assert_eq!(caja(&p, &est), Some((5.0, 7.0, 20.0, 20.0)));
    // A line is too thin to aim at, and carries no action for that reason.
    let mut l = tecla_rect(0.0, 0.0, Accion::Borra, "", "p");
    l.tipo = Tipo::Linea.nombre().into();
    assert_eq!(caja(&l, &est), None);
}

// ── the keyboard works the buttons the scene drew ────────────────────────────

#[test]
fn el_teclado_pulsa_las_teclas_de_la_escena() {
    let es = calculadora();
    // KEY_3 is evdev 4, KEY_0 is 11, KEY_KP1 is 79.
    assert_eq!(
        tecla_a_control(&es, 4).map(|el| el.valor.clone()),
        Some("3".into())
    );
    assert_eq!(
        tecla_a_control(&es, 11).map(|el| el.valor.clone()),
        Some("0".into())
    );
    assert_eq!(
        tecla_a_control(&es, 79).map(|el| el.valor.clone()),
        Some("1".into())
    );
    // Enter works the «=», Backspace the «retrocede».
    assert_eq!(
        tecla_a_control(&es, lunarbar::keys::KEY_ENTER_WL).and_then(|el| el.accion()),
        Some(Accion::Calcula)
    );
    assert_eq!(
        tecla_a_control(&es, lunarbar::keys::KEY_KPENTER_WL).and_then(|el| el.accion()),
        Some(Accion::Calcula)
    );
    assert_eq!(
        tecla_a_control(&es, lunarbar::keys::KEY_BACKSPACE_WL).and_then(|el| el.accion()),
        Some(Accion::Retrocede)
    );
    // A key this scene drew no button for does nothing at all: the only
    // behaviour there is, is the behaviour the scene declared.
    assert!(
        tecla_a_control(&es, 16).is_none(),
        "«q» is not a key of this scene"
    );
}

#[test]
fn el_teclado_numerico_escribe_lo_que_lleva_impreso() {
    // KEY_KP7..KP9, KP4..KP6, KP1..KP3, KP0, KPDOT and the four operators.
    let esperado = [
        (71, '7'),
        (72, '8'),
        (73, '9'),
        (75, '4'),
        (76, '5'),
        (77, '6'),
        (79, '1'),
        (80, '2'),
        (81, '3'),
        (82, '0'),
        (83, '.'),
        (78, '+'),
        (74, '-'),
        (55, '*'),
        (98, '/'),
    ];
    for (code, ch) in esperado {
        assert_eq!(tecla(code), Some(ch), "evdev {code}");
    }
    // And it still answers everything `lunarbar::keys` already mapped.
    assert_eq!(tecla(2), Some('1'));
    assert_eq!(tecla(16), Some('q'));
    assert_eq!(tecla(lunarbar::keys::KEY_ESC_WL), None);
}

/// A tally: one field at `0` and the two keys that move it.
fn contador(empieza: &str) -> Escena {
    Escena {
        titulo: "c".into(),
        ancho: 200,
        alto: 200,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos: vec![
            campo("cuenta", empieza),
            tecla_rect(0.0, 60.0, Accion::Suma, "1", "cuenta"),
            tecla_rect(50.0, 60.0, Accion::Suma, "-1", "cuenta"),
            tecla_rect(100.0, 60.0, Accion::Borra, "", "cuenta"),
        ],
    }
}

#[test]
fn un_contador_cuenta_en_vez_de_escribir() {
    let es = contador("9");
    let mut est = Estado::nueva(&es);
    // The whole point: «+1» on nine is ten, not «91», which is what `escribe`
    // would have made of it.
    assert!(pulsa(&es, &mut est, Accion::Suma, "1"));
    assert_eq!(est.valor("cuenta"), Some("10"));
    for _ in 0..3 {
        pulsa(&es, &mut est, Accion::Suma, "-1");
    }
    assert_eq!(est.valor("cuenta"), Some("7"));
    // And it goes back to what the scene gave it.
    assert!(pulsa(&es, &mut est, Accion::Borra, ""));
    assert_eq!(est.valor("cuenta"), Some("9"));
}

#[test]
fn un_contador_sobre_algo_que_no_es_un_numero_no_toca_nada() {
    let es = contador("hola");
    let mut est = Estado::nueva(&es);
    // Doing nothing is the honest answer: blanking what is written there, or
    // calling it zero, would both throw away what somebody put in.
    assert!(!pulsa(&es, &mut est, Accion::Suma, "1"));
    assert_eq!(est.valor("cuenta"), Some("hola"));
}

#[test]
fn una_casilla_se_marca_y_se_desmarca() {
    let es = Escena {
        titulo: "l".into(),
        ancho: 200,
        alto: 200,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos: vec![
            campo("tarea1", ""),
            campo("tarea2", "X"),
            tecla_rect(0.0, 60.0, Accion::Alterna, "X", "tarea1"),
            tecla_rect(50.0, 60.0, Accion::Alterna, "X", "tarea2"),
        ],
    };
    let mut est = Estado::nueva(&es);
    let marca = |est: &mut Estado, destino: &str| {
        let el = es
            .elementos
            .iter()
            .find(|el| el.accion() == Some(Accion::Alterna) && el.destino == destino)
            .expect("that line has a box");
        est.pulsa(el)
    };
    assert!(marca(&mut est, "tarea1"));
    assert_eq!(est.valor("tarea1"), Some("X"));
    assert!(marca(&mut est, "tarea1"));
    assert_eq!(est.valor("tarea1"), Some(""));
    // A line the scene opened already ticked unticks to EMPTY, not back to
    // the tick: otherwise its two states would be the same one and the key
    // beside it would be dead.
    assert!(marca(&mut est, "tarea2"));
    assert_eq!(est.valor("tarea2"), Some(""));
    assert!(marca(&mut est, "tarea2"));
    assert_eq!(est.valor("tarea2"), Some("X"));
}

/// Un cronometro: el reloj y las dos teclas que lo llevan.
fn crono() -> Escena {
    let reloj = Elemento {
        tipo: Tipo::Reloj.nombre().into(),
        x: 10.0,
        y: 10.0,
        ancho: 120.0,
        alto: 40.0,
        tam: 24.0,
        nombre: "crono".into(),
        alfa: 1.0,
        ..Default::default()
    };
    Escena {
        titulo: "t".into(),
        ancho: 200,
        alto: 200,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos: vec![
            reloj,
            tecla_rect(0.0, 60.0, Accion::Cuenta, "", "crono"),
            tecla_rect(50.0, 60.0, Accion::Borra, "", "crono"),
            tecla_rect(100.0, 60.0, Accion::Escribe, "9", "crono"),
        ],
    }
}

#[test]
fn un_cronometro_anda_se_para_y_vuelve_a_cero() {
    let es = crono();
    let mut est = Estado::nueva(&es);
    assert_eq!(est.valor("crono"), Some("0:00.0"));
    // Parado no cuenta nada, por mucho que pase el tiempo.
    est.avanza(0.0);
    est.avanza(5.0);
    assert!(!est.andando());
    assert_eq!(est.valor("crono"), Some("0:00.0"));

    assert!(pulsa(&es, &mut est, Accion::Cuenta, ""));
    assert!(est.andando());
    // Solo cuenta lo que paso DESDE que se puso en marcha: el reloj de la
    // escena llevaba ya cinco segundos corriendo y esos no son suyos.
    est.avanza(6.5);
    assert_eq!(est.valor("crono"), Some("0:01.5"));
    est.avanza(70.0);
    assert_eq!(est.valor("crono"), Some("1:05.0"));

    // Parado se queda donde estaba.
    assert!(pulsa(&es, &mut est, Accion::Cuenta, ""));
    assert!(!est.andando());
    est.avanza(200.0);
    assert_eq!(est.valor("crono"), Some("1:05.0"));

    // Y a cero, parado.
    assert!(pulsa(&es, &mut est, Accion::Borra, ""));
    assert_eq!(est.valor("crono"), Some("0:00.0"));
    assert!(!est.andando());
}

#[test]
fn en_un_reloj_no_se_escribe() {
    let es = crono();
    let mut est = Estado::nueva(&es);
    // Un «9» metido ahi lo borraria el cuadro siguiente al escribir la hora:
    // una tecla que parece rota es peor que una que claramente no hace nada.
    assert!(!pulsa(&es, &mut est, Accion::Escribe, "9"));
    assert_eq!(est.valor("crono"), Some("0:00.0"));
}

#[test]
fn un_cuadro_que_no_cambia_la_decima_no_pide_repintar() {
    let es = crono();
    let mut est = Estado::nueva(&es);
    pulsa(&es, &mut est, Accion::Cuenta, "");
    est.avanza(0.0);
    assert!(est.avanza(0.1), "la decima cambio");
    // Lo que sostiene un cronometro a veinte cuadros por segundo: entre dos
    // cuadros seguidos la decima suele ser la misma, y repintar entonces es
    // repintar por cuadro.
    assert!(!est.avanza(0.14));
    assert!(!est.avanza(0.19));
    assert!(est.avanza(0.21));
}

#[test]
fn una_cuenta_que_solo_puede_ir_hacia_delante() {
    let es = crono();
    let mut est = Estado::nueva(&es);
    pulsa(&es, &mut est, Accion::Cuenta, "");
    est.avanza(10.0);
    est.avanza(14.0);
    assert_eq!(est.valor("crono"), Some("0:04.0"));
    // Un reloj que va para atras es una ventana que se volvio a configurar o
    // una escena que se afino: el hueco no es tiempo contado, y restarlo
    // dejaria el cronometro marcando menos de lo que lleva.
    est.avanza(2.0);
    assert_eq!(est.valor("crono"), Some("0:04.0"));
    est.avanza(3.0);
    assert_eq!(est.valor("crono"), Some("0:05.0"));
}

/// Una escena con una lista: la caja y la tecla que la relee.
fn con_lista(de: &str) -> Escena {
    let lista = Elemento {
        tipo: Tipo::Lista.nombre().into(),
        x: 10.0,
        y: 10.0,
        ancho: 200.0,
        alto: 120.0,
        tam: 14.0,
        nombre: "compra".into(),
        de: de.into(),
        alfa: 1.0,
        ..Default::default()
    };
    Escena {
        titulo: "l".into(),
        ancho: 240,
        alto: 200,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos: vec![lista, tecla_rect(10.0, 150.0, Accion::Relee, "", "compra")],
    }
}

#[test]
fn una_lista_enseña_el_fichero_y_la_tecla_lo_vuelve_a_leer() {
    let guard = crate::cache::de_una_en_una();
    let dir = std::env::temp_dir().join(format!("helios-est-lista-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // SAFETY: the lock above is what makes this the only thread touching the
    // environment, and it is held until the end of this test.
    unsafe { std::env::set_var("HELIOS_ARCHIVOS", &dir) };
    std::fs::write(dir.join("compra.txt"), "pan\nleche\n").unwrap();

    let es = con_lista("compra.txt");
    let mut est = Estado::nueva(&es);
    // **Hacer un estado no toca el disco**: hasta que no se lee, la caja no
    // enseña nada, y eso es lo que deja probar una escena sin ficheros.
    assert_eq!(est.ensena("compra").map(|(l, _)| l.len()), Some(0));
    assert!(est.lee_los_archivos());
    assert_eq!(
        est.ensena("compra").map(|(l, _)| l.to_vec()),
        Some(vec!["pan".to_string(), "leche".to_string()])
    );

    // Un fichero cambia sin que nadie toque la ventana, y la tecla es la que
    // dice cuando mirar otra vez.
    std::fs::write(dir.join("compra.txt"), "pan\nleche\nhuevos\n").unwrap();
    assert_eq!(est.ensena("compra").map(|(l, _)| l.len()), Some(2));
    assert!(pulsa(&es, &mut est, Accion::Relee, ""));
    assert_eq!(est.ensena("compra").map(|(l, _)| l.len()), Some(3));
    // Y releer lo mismo no cuesta un repintado.
    assert!(!pulsa(&es, &mut est, Accion::Relee, ""));

    // Lo que no se puede leer se enseña como queja, no como una caja vacia.
    let es = con_lista("no-esta.txt");
    let mut est = Estado::nueva(&es);
    est.lee_los_archivos();
    let (lineas, queja) = est.ensena("compra").unwrap();
    assert!(lineas.is_empty());
    assert!(
        queja.is_some_and(|q| q.contains("no-esta.txt")),
        "{queja:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
    // SAFETY: as above; the lock is still held.
    unsafe { std::env::remove_var("HELIOS_ARCHIVOS") };
    drop(guard);
}

/// **Señalar vale para CUALQUIER elemento, tenga accion o no.**
///
/// Lo pidio Moebius el 28-dic: arreglar señalando. Un rotulo o una raya se
/// pueden querer cambiar igual que una tecla; lo que no se puede es pulsarlos,
/// y por eso esto no es `pulsado`.
#[test]
fn senalar_coge_el_de_arriba_aunque_no_sea_un_boton() {
    let (es, _) = Escena::leer_tolerante(
        r##"{"titulo":"t","fondo":"#000000","frente":"#ffffff","elementos":[
            {"tipo":"rect","x":0,"y":0,"ancho":100,"alto":100,"accion":"borra","destino":"p"},
            {"tipo":"texto","x":10,"y":40,"texto":"siete","tam":20}],
            "ancho":200,"alto":120}"##,
    )
    .expect("no se leyo");
    let est = Estado::nueva(&es);
    // Sobre la etiqueta: la etiqueta, que es la de arriba, aunque no haga nada
    // al pulsarla.
    assert_eq!(senalado(&es, &est, 14.0, 30.0), Some(1));
    // Donde solo esta el rectangulo: el rectangulo.
    assert_eq!(senalado(&es, &est, 90.0, 90.0), Some(0));
    // Y fuera de todo no se señala nada, que es como se quita la señal.
    assert_eq!(senalado(&es, &est, 150.0, 110.0), None);
}

/// **Donde se pulsa dentro del tablero es lo que decide la casilla**, y es lo
/// único de una escena en lo que el sitio importa: una tecla hace lo mismo se
/// le dé en una esquina o en el centro.
#[test]
fn una_pulsacion_en_un_tablero_juega_la_casilla_en_la_que_cae() {
    let es = con_tablero("tres-en-raya", 180.0, 180.0);
    let mut est = Estado::nueva(&es);
    // Arriba a la izquierda, y el turno pasa a las O.
    assert!(est.juega_en("tablero", 180.0, 180.0, 10.0, 10.0));
    assert_eq!(est.rellena("{tablero}"), "O");
    // La misma casilla otra vez no cambia nada, así que no cuesta un repintado.
    assert!(!est.juega_en("tablero", 180.0, 180.0, 50.0, 50.0));
    // Abajo a la derecha: el borde justo cae en la última casilla.
    assert!(est.juega_en("tablero", 180.0, 180.0, 179.0, 179.0));
    assert_eq!(est.rellena("{tablero}"), "X");
    // Fuera de la caja no se juega.
    assert!(!est.juega_en("tablero", 180.0, 180.0, -1.0, 90.0));
    assert!(!est.juega_en("tablero", 180.0, 180.0, 90.0, 400.0));
    // Y un tablero que la escena no tiene, tampoco.
    assert!(!est.juega_en("otro", 180.0, 180.0, 10.0, 10.0));
}

/// En una caja que no es cuadrada **el tablero se centra dentro en vez de
/// estirarse**, y el clic cae donde el dibujo: la cuenta es una sola.
#[test]
fn el_tablero_se_centra_en_una_caja_que_no_es_cuadrada() {
    let es = con_tablero("tres-en-raya", 300.0, 150.0);
    let mut est = Estado::nueva(&es);
    // La rejilla mide 150 de lado y queda centrada, así que los 75 primeros
    // píxeles de ancho son margen: una pulsación ahí no es ninguna casilla.
    assert!(!est.juega_en("tablero", 300.0, 150.0, 10.0, 75.0));
    assert!(est.juega_en("tablero", 300.0, 150.0, 80.0, 75.0));
}

/// **Un «borra» apuntado a un tablero empieza otra partida**: es lo que esa
/// palabra quiere decir de un juego, y el único botón que un juego acabado
/// necesita. Lo demás no le hace nada.
#[test]
fn un_borra_sobre_un_tablero_empieza_otra_partida() {
    let es = con_tablero("tres-en-raya", 180.0, 180.0);
    let mut est = Estado::nueva(&es);
    est.juega_en("tablero", 180.0, 180.0, 10.0, 10.0);
    assert_eq!(est.rellena("{tablero}"), "O");
    let otra = Elemento {
        tipo: "boton".into(),
        accion: "borra".into(),
        destino: "tablero".into(),
        ..Default::default()
    };
    assert!(est.pulsa(&otra));
    assert_eq!(est.rellena("{tablero}"), "X");
    // Y escribir en un tablero no es nada: no hay donde.
    let escribe = Elemento {
        accion: "escribe".into(),
        valor: "7".into(),
        ..otra.clone()
    };
    assert!(!est.pulsa(&escribe));
}

/// El marcador de un buscaminas es **lo que falta por destapar**, y baja según
/// se juega. No son «las minas que quedan»: ese contador de toda la vida baja
/// al poner una bandera, y aquí no hay banderas, así que marcaría diez durante
/// casi toda la partida.
#[test]
fn el_marcador_de_un_buscaminas_dice_lo_que_falta() {
    let es = con_tablero("buscaminas", 180.0, 180.0);
    let mut est = Estado::nueva(&es);
    // 81 casillas menos las 10 minas.
    assert_eq!(est.rellena("faltan: {tablero}"), "faltan: 71");
    // La primera pulsación abre un hueco de nueve casillas por lo menos.
    assert!(est.juega_en("tablero", 180.0, 180.0, 90.0, 90.0));
    let falta: usize = est.rellena("{tablero}").parse().unwrap();
    assert!(falta <= 71 - 9, "quedan {falta} y se abrió un hueco");
}

/// Una escena de un tablero y su marcador.
fn con_tablero(juego: &str, ancho: f32, alto: f32) -> Escena {
    Escena {
        titulo: "j".into(),
        ancho: ancho as u32,
        alto: alto as u32 + 40,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos: vec![
            Elemento {
                tipo: "juego".into(),
                x: 0.0,
                y: 40.0,
                ancho,
                alto,
                nombre: "tablero".into(),
                juego: juego.into(),
                alfa: 1.0,
                ..Default::default()
            },
            Elemento {
                tipo: "texto".into(),
                x: 0.0,
                y: 30.0,
                texto: "{tablero}".into(),
                tam: 16.0,
                alfa: 1.0,
                ..Default::default()
            },
        ],
    }
}

/// **Lo que un campo con canal guarda sale por él, y lo que llega entra**: es
/// lo que hace que dos ventanas digan lo mismo. Y lo que llega NO se vuelve a
/// publicar, o las dos se estarían rebotando el mismo texto para siempre.
#[test]
fn un_campo_con_canal_dice_lo_que_guarda_y_recoge_lo_que_llega() {
    let es = con_canal();
    let mut est = Estado::nueva(&es);
    assert!(est.escucha_algo());
    // Recién abierta no tiene nada que decir: su campo está como lo dejó la
    // escena, así que nadie se entera de nada.
    assert!(est.por_publicar().is_empty());

    // Se escribe un 7 y eso hay que decirlo.
    let tecla = Elemento {
        tipo: "boton".into(),
        accion: "escribe".into(),
        destino: "cuenta".into(),
        valor: "7".into(),
        ..Default::default()
    };
    assert!(est.pulsa(&tecla));
    assert_eq!(est.por_publicar(), vec![("cuenta".into(), "7".into())]);
    // Publicado: ya no hay nada que decir, aunque se pregunte otra vez.
    est.publicado("cuenta", "7");
    assert!(est.por_publicar().is_empty());

    // Y lo que llega del canal entra en el campo sin volver a salir. (Aquí se
    // mete a mano en el canal: `escucha_los_canales` lee el disco y eso lo
    // prueba `canal_tests`.)
    est.recibe_de_prueba("cuenta", "42");
    assert_eq!(est.rellena("{cuenta}"), "42");
    assert!(
        est.por_publicar().is_empty(),
        "lo que llega se estaba volviendo a publicar"
    );
}

/// Un canal **se nombra igual se escriba como se escriba**: dos ventanas
/// tienen que acertar el mismo nombre, y «La Cuenta» y «la-cuenta» son el
/// mismo canal. Lo que no es un nombre no es un canal.
#[test]
fn el_canal_de_un_campo_se_sanea_como_el_del_fichero() {
    let mut es = con_canal();
    es.elementos[0].canal = "La Cuenta".into();
    let est = Estado::nueva(&es);
    // El canal empieza valiendo lo que el campo trae de la escena, para que una
    // ventana recién abierta no pise lo que otra dijo antes.
    assert_eq!(est.canal("la-cuenta"), Some("0"));
    assert_eq!(est.canal("LA CUENTA"), Some("0"));
    // Y un campo sin canal no habla con nadie.
    let mut es = con_canal();
    es.elementos[0].canal.clear();
    let est = Estado::nueva(&es);
    assert!(!est.escucha_algo());
    assert!(est.por_publicar().is_empty());
}

/// Una escena con un campo que habla por el canal «cuenta».
fn con_canal() -> Escena {
    Escena {
        titulo: "c".into(),
        ancho: 200,
        alto: 100,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos: vec![Elemento {
            tipo: "campo".into(),
            x: 0.0,
            y: 0.0,
            ancho: 200.0,
            alto: 60.0,
            nombre: "cuenta".into(),
            texto: "0".into(),
            canal: "cuenta".into(),
            alfa: 1.0,
            ..Default::default()
        }],
    }
}

/// **Lo que vuelve de la memoria no es algo que decir**, y lo que se dice es
/// el campo que se toco, aunque no sea el primero de su canal.
#[test]
fn por_el_canal_sale_lo_que_se_toca_y_no_lo_que_se_recuerda() {
    let mut es = con_canal();
    let mut otro = es.elementos[0].clone();
    otro.nombre = "otro".into();
    es.elementos.push(otro);
    let mut est = Estado::nueva(&es);
    assert!(est.restaura("cuenta", "ayer", 0.0));
    assert!(est.por_publicar().is_empty());
    let tecla = Elemento {
        tipo: "boton".into(),
        accion: "escribe".into(),
        destino: "otro".into(),
        valor: "7".into(),
        ..Default::default()
    };
    assert!(est.pulsa(&tecla));
    assert_eq!(est.por_publicar(), vec![("cuenta".into(), "7".into())]);
    // Y al decirlo, el primero de esta escena lo oye tambien.
    est.publicado("cuenta", "7");
    assert_eq!(est.valor("cuenta"), Some("7"));
    // Un texto largo se queda en lo que cabe en un campo, y asi se recuerda.
    est.recibe_de_prueba("cuenta", &"a".repeat(MAX_CAMPO * 3));
    let largo = est.valor("cuenta").unwrap().to_string();
    assert_eq!(largo.chars().count(), MAX_CAMPO);
    assert!(est.restaura("cuenta", &largo, 0.0));
}
