//! The wire between the client and the server.

use super::*;

#[test]
fn every_request_and_answer_survives_the_round_trip() {
    let pets = [
        Peticion::Estado,
        Peticion::Escena {
            palabra: "una palabra".into(),
            foco_titulo: "t".into(),
            foco_app: "a".into(),
            de_nuevo: true,
            sobre: r#"{"titulo":"lo de antes"}"#.into(),
            retoca: Some(3),
            imagenes: vec!["/tmp/una.png".into()],
        },
    ];
    for p in pets {
        let s = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<Peticion>(&s).unwrap(), p);
    }
    let resps = [
        Respuesta::Escena {
            escena: "{}".into(),
            de_cache: true,
            ms: 7,
        },
        Respuesta::Estado {
            modelo: "m".into(),
            modelo_listo: false,
            cola: 2,
            en_cache: 9,
        },
        Respuesta::Error { error: "e".into() },
        Respuesta::NoSabe {
            razon: "no se que es eso".into(),
            porque: "no_entiendo_la_palabra".into(),
            necesito: "una frase diciendo que es".into(),
        },
        Respuesta::Avance {
            fichas: 300,
            de: 1200,
            por_ciento: 25,
            ms: 4000,
        },
    ];
    for r in resps {
        let s = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<Respuesta>(&s).unwrap(), r);
    }
}

/// The context fields are what the desktop fills in, and a client that sends
/// none still gets a scene.
#[test]
fn a_request_with_only_a_word_in_it_is_a_valid_request() {
    let p: Peticion = serde_json::from_str(r#"{"peticion":"escena","palabra":"x"}"#).unwrap();
    match p {
        Peticion::Escena {
            palabra,
            foco_titulo,
            foco_app,
            de_nuevo,
            sobre,
            retoca: _,
            imagenes,
        } => {
            assert_eq!(palabra, "x");
            assert!(foco_titulo.is_empty() && foco_app.is_empty() && !de_nuevo);
            // Un cliente viejo no manda «sobre», y eso es «haz una escena
            // nueva»: el servidor no puede quedarse sin contestarle.
            assert!(sobre.is_empty());
            // Y tampoco manda imagenes: el campo es nuevo y lo que habia
            // antes sigue siendo una peticion valida.
            assert!(imagenes.is_empty());
        }
        otra => panic!("parsed as {otra:?}"),
    }
}

#[test]
fn a_line_is_read_up_to_its_newline_and_no_further() {
    let mut datos = &b"primera\nsegunda\n"[..];
    assert_eq!(leer_linea(&mut datos).unwrap(), "primera");
    assert_eq!(leer_linea(&mut datos).unwrap(), "segunda");
    assert_eq!(leer_linea(&mut datos).unwrap(), "");
}

/// A peer that never sends a newline must not be able to make the other end
/// allocate without bound -- on the server that is any client at all.
#[test]
fn a_line_longer_than_the_protocol_allows_is_an_error_and_not_a_memory_leak() {
    let largo = vec![b'a'; MAX_LINEA + 2];
    let mut datos = &largo[..];
    let e = leer_linea(&mut datos).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn what_is_written_is_one_line_with_a_newline_at_its_end() {
    let mut out = Vec::new();
    escribir(&mut out, &Peticion::Estado).unwrap();
    let s = String::from_utf8(out).unwrap();
    assert!(s.ends_with('\n'));
    assert_eq!(s.matches('\n').count(), 1);
    assert!(s.contains("estado"));
}

#[test]
fn the_socket_is_the_sessions_own_and_can_be_moved() {
    // SAFETY: single-threaded test; nothing else reads the environment here.
    unsafe { std::env::set_var("HELIOS_SOCKET", "/tmp/helios-test.sock") };
    assert_eq!(ruta_socket(), std::path::Path::new("/tmp/helios-test.sock"));
    unsafe { std::env::remove_var("HELIOS_SOCKET") };
}

/// A client reads lines until the answer, so «which of these is the answer» is
/// not a detail: get it wrong and the box either stops at the first percentage
/// or waits for ever after the last one.
#[test]
fn solo_la_respuesta_es_final_y_el_avance_no() {
    assert!(!Respuesta::Avance {
        fichas: 1,
        de: 2,
        por_ciento: 50,
        ms: 3,
    }
    .es_final());
    assert!(Respuesta::Error { error: "e".into() }.es_final());
    assert!(Respuesta::Escena {
        escena: "{}".into(),
        de_cache: false,
        ms: 0,
    }
    .es_final());
    assert!(Respuesta::Estado {
        modelo: "m".into(),
        modelo_listo: true,
        cola: 0,
        en_cache: 0,
    }
    .es_final());
}

/// **Un «no se» es final y no es un fallo.** El cajetin lee lineas hasta que
/// llega una final; si esta no lo fuera, se quedaria esperando para siempre a
/// una escena que el modelo ya dijo que no sabe componer.
#[test]
fn un_no_se_es_una_respuesta_final_y_no_un_error() {
    let r = Respuesta::NoSabe {
        razon: "no se que es un condensador de fluzo".into(),
        porque: "no_entiendo_la_palabra".into(),
        necesito: "una frase diciendo que es".into(),
    };
    assert!(r.es_final());
    // Y no es `Error`: lo que hay que enseñar no es «algo salio mal».
    assert!(!matches!(r, Respuesta::Error { .. }));
}

/// **Una zona que entra NO es la respuesta**: detras vienen las demas.
///
/// Si lo fuera, el cajetin dejaria de leer en la primera y la ventana se
/// quedaria con un trozo del diseño para siempre.
#[test]
fn una_zona_que_entra_no_es_la_respuesta() {
    let r = Respuesta::Creciendo {
        escena: r#"{"titulo":"x"}"#.into(),
        parte: 3,
        de: 8,
    };
    assert!(!r.es_final());
    // Y viaja entera: la escena de hasta ahora es lo que la ventana pinta, y
    // «3 de 8» es lo que se puede decir mientras tanto.
    let linea = serde_json::to_string(&r).unwrap();
    let vuelta: Respuesta = serde_json::from_str(&linea).unwrap();
    match vuelta {
        Respuesta::Creciendo { escena, parte, de } => {
            assert_eq!(escena, r#"{"titulo":"x"}"#);
            assert_eq!((parte, de), (3, 8));
        }
        otra => panic!("{otra:?} no es lo que se mando"),
    }
}
