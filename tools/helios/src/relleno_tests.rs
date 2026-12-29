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

fn con(elementos: serde_json::Value) -> Escena {
    let j = serde_json::json!({
        "titulo": "x", "fondo": "#060b14", "frente": "#d6e6f5",
        "elementos": elementos, "ancho": 350, "alto": 500
    });
    Escena::leer_tolerante(&j.to_string()).expect("se lee").0
}

/// Lo que compuso gemma4 el 29-dic con «calculadora»: la pantalla, y se acabo.
#[test]
fn una_pantalla_sin_nada_que_la_llene_se_pide_otra_vez() {
    let sola = con(serde_json::json!([{ "tipo": "columna", "hijos": [
        { "tipo": "campo", "nombre": "pantalla", "texto": "0" }
    ]}]));
    let que = se_quedo_corta(&sola, None).expect("paso por entera");
    assert!(que.contains("pantalla") && que.contains("keys"), "{que}");

    let con_tecla = con(serde_json::json!([{ "tipo": "columna", "hijos": [
        { "tipo": "campo", "nombre": "cuenta", "texto": "0" },
        { "tipo": "boton", "texto": "+1", "radio": 4, "color": "#38e1ff",
          "accion": "suma", "destino": "cuenta", "valor": "1" }
    ]}]));
    assert_eq!(se_quedo_corta(&con_tecla, Some(4)), None);

    // La que habla con otra ventana se llena desde fuera.
    let de_fuera = con(serde_json::json!([{ "tipo": "columna", "hijos": [
        { "tipo": "campo", "nombre": "total", "texto": "0", "canal": "cuenta" }
    ]}]));
    assert_eq!(se_quedo_corta(&de_fuera, None), None);
}

/// Un reloj son pocas formas y esta entero: solo cuenta lo que dijo el plano.
#[test]
fn una_escena_que_no_llega_a_la_cuarta_parte_de_su_plano_se_quedo_corta() {
    let una = con(serde_json::json!([
        { "tipo": "disco", "x": 10, "y": 10, "diametro": 100, "color": "#38e1ff" }
    ]));
    assert_eq!(se_quedo_corta(&una, None), None);
    assert_eq!(se_quedo_corta(&una, Some(3)), None);
    assert!(se_quedo_corta(&una, Some(11)).is_some_and(|q| q.contains("11")));
}

/// La graficadora del 29-dic: cajas de escribir, botones muertos y sin grafica.
#[test]
fn una_ventana_en_la_que_nada_hace_nada_se_pide_otra_vez() {
    let boton = |t: &str| serde_json::json!({ "tipo": "boton", "texto": t, "color": "#38e1ff" });
    let entrada = serde_json::json!({ "tipo": "entrada", "nombre": "f", "texto": "sin(x)" });
    let muerta = con(serde_json::json!([
        { "tipo": "columna", "hijos": [entrada.clone(), boton("Graficar"), boton("Borrar")] }
    ]));
    let que = no_hace_nada(&muerta).expect("paso por buena");
    assert!(
        que.contains("Graficar") && que.contains("typed in «f»"),
        "{que}"
    );

    let sin_botones = con(serde_json::json!([{ "tipo": "columna", "hijos": [entrada.clone()] }]));
    let que = no_hace_nada(&sin_botones).expect("paso por buena");
    assert!(que.starts_with("nothing in it shows"), "{que}");

    // Con uno que funcione ya vale, y sin botones no hay nada que reprochar.
    let mut viva = boton("Borrar");
    (viva["accion"], viva["destino"]) = ("borra".into(), "f".into());
    let grafica = serde_json::json!({ "tipo": "formula", "formula": "{f}", "desde": -5,
        "hasta": 5, "abajo": -2, "arriba": 2 });
    for hijos in [
        serde_json::json!([entrada.clone(), boton("Graficar"), viva]),
        serde_json::json!([entrada, grafica]),
    ] {
        let es = con(serde_json::json!([{ "tipo": "columna", "hijos": hijos }]));
        assert_eq!(no_hace_nada(&es), None);
    }
}
