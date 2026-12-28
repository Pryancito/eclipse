//! **La captura de Moebius, convertida en test.**

use super::*;

/// La calculadora que compuso con `hjklsblhsjkbhjbsjhsshvsjh`: teclas «hj»,
/// «kl», «sb», «sj», «kb», «bs»... todas trozos de la palabra.
fn la_de_la_captura() -> Escena {
    let mut e = Escena {
        titulo: "Calculadora Averronchante".into(),
        fondo: "#101010".into(),
        frente: "#e8e8e8".into(),
        elementos: Vec::new(),
        ancho: 400,
        alto: 600,
    };
    for (i, t) in [
        "hj", "kl", "sb", "sj", "kb", "bs", "jh", "ss", "hs", "sh", "hv",
    ]
    .iter()
    .enumerate()
    {
        e.elementos.push(
            serde_json::from_value(serde_json::json!({
                "tipo": "boton", "x": (i % 4) * 70, "y": 300 + (i / 4) * 50,
                "ancho": 60, "alto": 40, "texto": t
            }))
            .expect("un boton se lee"),
        );
    }
    e
}

/// **Una escena hecha con las silabas de la peticion no es una escena.** Era lo
/// que fallaba: la puerta del «no se» existe, pero un modelo con una gramatica
/// que le deja dibujar, dibuja, y lo unico que tenia a mano eran las letras de
/// la palabra.
#[test]
fn una_escena_hecha_con_trozos_de_la_palabra_es_un_no_se() {
    let r = parece_relleno(&la_de_la_captura(), "hjklsblhsjkbhjbsjhsshvsjh", "")
        .expect("la calculadora de la captura paso por una escena");
    assert_eq!(r.porque, Porque::NoEntiendoLaPalabra);
    assert!(r.no_se.contains("pieces of the word"), "{}", r.no_se);
    // Y dice lo que haria falta, que es lo que el puede hacer al respecto.
    assert!(r.necesito.contains("sentence"), "{}", r.necesito);
}

/// **Y una calculadora de verdad NO salta.** Esto convierte una ventana en un
/// «no se», asi que un falso positivo es peor que el fallo que arregla.
#[test]
fn una_escena_compuesta_de_verdad_no_salta() {
    let mut e = la_de_la_captura();
    e.elementos.clear();
    for (i, t) in [
        "7", "8", "9", "/", "C", "CE", "sin(", "cos(", "log(", "tan(",
    ]
    .iter()
    .enumerate()
    {
        e.elementos.push(
            serde_json::from_value(serde_json::json!({
                "tipo": "boton", "x": (i % 4) * 70, "y": 300 + (i / 4) * 50,
                "ancho": 60, "alto": 40, "texto": t
            }))
            .expect("un boton se lee"),
        );
    }
    assert!(parece_relleno(&e, "calculadora cientifica", "").is_none());

    // Ni una ventana cuyos rotulos SON palabras de lo que se pidio: pedir un
    // panel de control de red y que salga un boton «red» es lo que tiene que
    // pasar.
    let mut p = la_de_la_captura();
    p.elementos.clear();
    for (i, t) in ["red", "panel", "control", "red", "panel"]
        .iter()
        .enumerate()
    {
        p.elementos.push(
            serde_json::from_value(serde_json::json!({
                "tipo": "boton", "x": i * 70, "y": 10,
                "ancho": 60, "alto": 40, "texto": t
            }))
            .expect("un boton se lee"),
        );
    }
    assert!(parece_relleno(&p, "panel de control de red", "").is_none());

    // Y con una palabra corta no se mira siquiera: ahi las coincidencias son
    // casualidad.
    assert!(parece_relleno(&la_de_la_captura(), "hjk", "").is_none());
}

/// **Componer la ventana que ya estaba delante tampoco es componer.** El foco
/// va en la instruccion como contexto, y con una palabra que no dice nada es el
/// unico asidero que le queda: en la captura, el titulo de la escena era el de
/// la ventana enfocada.
#[test]
fn copiar_el_titulo_de_la_ventana_enfocada_es_un_no_se() {
    let mut e = la_de_la_captura();
    // Con rotulos que no delatan nada, para que lo que salte sea el titulo.
    e.elementos.clear();
    e.elementos.push(
        serde_json::from_value(serde_json::json!({
            "tipo": "boton", "x": 0, "y": 0, "ancho": 60, "alto": 40, "texto": "7"
        }))
        .expect("un boton se lee"),
    );
    let r = parece_relleno(&e, "hjklsblhsjkbhjbsjhsshvsjh", "Calculadora Averronchante")
        .expect("copio la ventana de delante y paso");
    assert_eq!(r.porque, Porque::NoEntiendoLaPalabra);
    assert!(r.no_se.contains("already had the focus"), "{}", r.no_se);

    // **Pero afinar lo que tienes delante SI debe dar lo mismo**: si lo que se
    // pidio esta en ese titulo, componerlo era lo razonable.
    assert!(parece_relleno(
        &e,
        "calculadora con mas teclas",
        "Calculadora Averronchante"
    )
    .is_none());
    // Y sin foco no hay nada que copiar.
    assert!(parece_relleno(&e, "hjklsblhsjkbhjbsjhsshvsjh", "").is_none());
}
