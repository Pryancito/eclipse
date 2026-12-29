//! What a scene may and may not be.
//!
//! These are the tests that matter most in Helios, because the thing being
//! checked is the only place a model's output touches the program. Every
//! "refuses" test below is one way a scene could have reached the painter and
//! drawn nothing, hung, or taken the window down with it.

use super::*;

fn minima() -> Escena {
    Escena {
        titulo: "t".into(),
        ancho: 320,
        alto: 240,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        // Llena el lienzo: una escena bien medida es la que no hace falta
        // reencuadrar, y eso es lo que estos tests dan por hecho.
        elementos: vec![Elemento {
            tipo: "rect".into(),
            ancho: 320.0,
            alto: 240.0,
            alfa: 1.0,
            ..Default::default()
        }],
    }
}

#[test]
fn a_hex_colour_is_the_only_colour() {
    assert_eq!(color("#ff8000"), Some((0xff, 0x80, 0x00)));
    assert_eq!(color("#FF8000"), Some((0xff, 0x80, 0x00)));
    for malo in [
        "ff8000",
        "#ff80",
        "#ff80000",
        "#gg0000",
        "red",
        "",
        "#",
        "rgb(1,2,3)",
    ] {
        assert_eq!(color(malo), None, "«{malo}» parsed as a colour");
    }
}

#[test]
fn the_smallest_scene_there_is_loads() {
    let es = minima();
    assert_eq!(es.revisar(), Ok(()));
    let json = serde_json::to_string(&es).unwrap();
    assert_eq!(Escena::leer(&json).unwrap(), es);
}

/// A field Helios does not know means the model invented a shape or a
/// property, and drawing the rest would be drawing a scene it did not
/// describe.
#[test]
fn a_field_helios_does_not_know_refuses_the_whole_scene() {
    let json = r#"{"titulo":"t","ancho":320,"alto":240,"elementos":[{"tipo":"rect","ancho":1,"alto":1,"sombra":true}]}"#;
    let e = Escena::leer(json).unwrap_err();
    assert!(e.contains("sombra"), "{e}");
}

/// The defaults are what let the model write six fields instead of twenty.
#[test]
fn everything_but_the_four_required_fields_has_a_default() {
    let json =
        r#"{"titulo":"t","ancho":320,"alto":240,"elementos":[{"tipo":"disco","diametro":10}]}"#;
    let es = Escena::leer(json).unwrap();
    assert_eq!(es.fondo, fondo_por_defecto());
    assert_eq!(es.frente, frente_por_defecto());
    assert_eq!(
        es.elementos[0].alfa, 1.0,
        "alpha defaults to opaque, not to invisible"
    );
    assert_eq!(es.elementos[0].color, "");
}

#[test]
fn a_scene_with_no_elements_or_too_many_is_refused() {
    let mut es = minima();
    es.elementos.clear();
    assert!(es.revisar().unwrap_err().contains("no elements"));
    let uno = minima().elementos[0].clone();
    es.elementos = vec![uno; MAX_ELEMENTOS + 1];
    assert!(es.revisar().unwrap_err().contains("more than"));
}

#[test]
fn a_scene_larger_or_smaller_than_a_window_can_be_is_refused() {
    for (w, h) in [
        (0, 240),
        (320, 0),
        (MAX_LADO + 1, 240),
        (320, MAX_LADO + 1),
        (1, 1),
    ] {
        let mut es = minima();
        es.ancho = w;
        es.alto = h;
        assert!(es.revisar().is_err(), "{w}x{h} was accepted");
    }
}

/// The three numbers that would reach the painter as a NaN, an infinity or a
/// distance with no meaning. A NaN coordinate is the one that matters: every
/// comparison with it is false, which is exactly the shape of a loop that does
/// not end.
#[test]
fn a_number_that_is_not_a_number_is_refused() {
    for v in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1.0e9] {
        let mut es = minima();
        es.elementos[0].x = v;
        assert!(es.revisar().is_err(), "x = {v} was accepted");
    }
}

#[test]
fn alpha_outside_zero_to_one_is_refused() {
    for a in [-0.1, 1.1, 2.0] {
        let mut es = minima();
        es.elementos[0].alfa = a;
        assert!(
            es.revisar().unwrap_err().contains("alfa"),
            "alfa = {a} was accepted"
        );
    }
}

#[test]
fn an_unknown_shape_names_the_shapes_there_are() {
    let mut es = minima();
    es.elementos[0].tipo = "engranaje".into();
    let e = es.revisar().unwrap_err();
    assert!(e.contains("engranaje"), "{e}");
    // The message is what goes back to the model, so it has to carry the list.
    for t in Tipo::ALL {
        assert!(
            e.contains(t.nombre()),
            "«{}» is missing from «{e}»",
            t.nombre()
        );
    }
}

/// A polygon of fewer than three points draws nothing at all, which on screen
/// is indistinguishable from Helios having lost the element.
#[test]
fn a_polygon_needs_three_points_and_not_more_than_the_ceiling() {
    let mut es = minima();
    es.elementos[0] = Elemento {
        tipo: "poligono".into(),
        alfa: 1.0,
        puntos: vec![[0.0, 0.0], [1.0, 1.0]],
        ..Default::default()
    };
    assert!(es.revisar().unwrap_err().contains("3 or more"));
    es.elementos[0].puntos = vec![[0.0, 0.0]; MAX_PUNTOS + 1];
    assert!(es.revisar().unwrap_err().contains("more than"));
    es.elementos[0].puntos = vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]];
    assert_eq!(es.revisar(), Ok(()));
}

#[test]
fn a_line_whose_two_ends_are_one_point_is_refused() {
    let mut es = minima();
    es.elementos[0] = Elemento {
        tipo: "linea".into(),
        alfa: 1.0,
        ..Default::default()
    };
    assert!(es.revisar().unwrap_err().contains("same point"));
    es.elementos[0].x2 = 10.0;
    assert_eq!(es.revisar(), Ok(()));
}

/// The rule the whole design rests on: a meter names a series Helios takes,
/// and a series Helios does not take is a scene that is sent back rather than
/// a meter that reads zero for ever.
#[test]
fn a_meter_has_to_name_a_measurement_helios_actually_takes() {
    let mut es = minima();
    es.elementos[0] = Elemento {
        tipo: "barra".into(),
        ancho: 100.0,
        alto: 10.0,
        alfa: 1.0,
        serie: "temperatura".into(),
        ..Default::default()
    };
    let e = es.revisar().unwrap_err();
    assert!(e.contains("temperatura"), "{e}");
    for s in Serie::ALL {
        assert!(
            e.contains(s.nombre()),
            "«{}» is missing from «{e}»",
            s.nombre()
        );
    }
    es.elementos[0].serie = "fps".into();
    assert_eq!(es.revisar(), Ok(()));
}

#[test]
fn a_hole_in_a_text_has_to_be_a_measurement_too() {
    let mut es = minima();
    es.elementos[0] = Elemento {
        tipo: "texto".into(),
        texto: "{fsp} FPS".into(),
        alfa: 1.0,
        ..Default::default()
    };
    assert!(es.revisar().unwrap_err().contains("fsp"));
    es.elementos[0].texto = "{fps} FPS at {ms} ms".into();
    assert_eq!(es.revisar(), Ok(()));
    es.elementos[0].texto = "{fps".into();
    assert!(es.revisar().unwrap_err().contains("never closed"));
    // A brace with nothing a scene can bind is still not a brace to draw.
    es.elementos[0].texto = "{}".into();
    assert!(es.revisar().is_err());
}

#[test]
fn a_sway_without_a_distance_or_a_period_is_refused() {
    let mut es = minima();
    es.elementos[0].vaiven = "x".into();
    assert!(es.revisar().is_err(), "a sway of zero pixels was accepted");
    es.elementos[0].amplitud = 10.0;
    assert!(es.revisar().is_err(), "a sway with no period was accepted");
    es.elementos[0].periodo = 2.0;
    assert_eq!(es.revisar(), Ok(()));
    es.elementos[0].vaiven = "diagonal".into();
    assert!(es.revisar().unwrap_err().contains("diagonal"));
}

#[test]
fn a_spin_faster_than_the_eye_can_follow_is_refused() {
    let mut es = minima();
    es.elementos[0].giro = MAX_GIRO + 1.0;
    assert!(es.revisar().unwrap_err().contains("giro"));
    es.elementos[0].giro = -MAX_GIRO;
    assert_eq!(es.revisar(), Ok(()));
}

/// A still scene is drawn once; an animated one is drawn sixty times a second.
/// Getting this wrong in the quiet direction is a dial frozen at its first
/// reading, and in the loud direction is a core burnt to show a fixed picture.
#[test]
fn a_scene_is_animated_when_and_only_when_something_in_it_moves() {
    let quieta = minima();
    assert!(!quieta.animada());
    let mut gira = minima();
    gira.elementos[0].giro = 90.0;
    assert!(gira.animada());
    let mut mide = minima();
    mide.elementos[0] = Elemento {
        tipo: "texto".into(),
        texto: "{fps}".into(),
        alfa: 1.0,
        ..Default::default()
    };
    assert!(
        mide.animada(),
        "a scene that shows a measurement has to be redrawn"
    );
    let mut barra = minima();
    barra.elementos[0] = Elemento {
        tipo: "barra".into(),
        ancho: 10.0,
        alto: 10.0,
        alfa: 1.0,
        serie: "cpu".into(),
        ..Default::default()
    };
    assert!(barra.animada());
}

/// Every shape in the schema, by name, with its object.
fn formas_del_esquema() -> Vec<(String, serde_json::Value)> {
    let e = esquema_suelto(MAX_ELEMENTOS);
    e["properties"]["elementos"]["items"]["anyOf"]
        .as_array()
        .expect("the schema offers no shapes at all")
        .iter()
        .map(|f| {
            let n = f["properties"]["tipo"]["enum"][0].as_str().unwrap();
            (n.to_string(), f.clone())
        })
        .collect()
}

/// The schema is what the model is actually constrained by, so a shape or a
/// series the painter knows and the schema does not is a shape the model is
/// never allowed to use.
#[test]
fn the_schema_offers_every_shape_and_every_series_there_is() {
    let formas = formas_del_esquema();
    // Todas menos la «tira», que la escribe Helios.
    let suyas = || Tipo::ALL.iter().filter(|t| **t != Tipo::Tira);
    assert_eq!(formas.len(), suyas().count());
    for t in suyas() {
        assert!(
            formas.iter().any(|(n, _)| n == t.nombre()),
            "«{}» is not in the schema",
            t.nombre()
        );
    }
    // A series is only reachable through the shapes that take one.
    let (_, barra) = formas.iter().find(|(n, _)| n == "barra").unwrap();
    let series = barra["properties"]["serie"]["enum"].as_array().unwrap();
    assert_eq!(series.len(), Serie::ALL.len());
    for s in Serie::ALL {
        assert!(
            series.iter().any(|v| v == s.nombre()),
            "«{}» is not in the schema",
            s.nombre()
        );
    }
}

/// Every field of `Elemento` has to be reachable from some shape, or the
/// model can never use it; and no shape may offer a field `Elemento` does not
/// have, or `deny_unknown_fields` refuses what the schema told it to write.
///
/// This is the test that catches the mistake nobody notices: a field added to
/// the type and forgotten in the schema still deserialises, so everything
/// looks fine until you ask why the model never spins anything.
#[test]
fn the_schema_and_the_element_type_hold_exactly_the_same_fields() {
    let mut del_esquema: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for (_, f) in formas_del_esquema() {
        for k in f["properties"].as_object().unwrap().keys() {
            del_esquema.insert(k.clone());
        }
    }
    let json = serde_json::to_value(Elemento {
        tipo: "rect".into(),
        // El que no se escribe cuando es cero.
        minimo: 1.0,
        formula: "x".into(),
        desde: 1.0,
        hasta: 1.0,
        abajo: 1.0,
        arriba: 1.0,
        formula_x: "u".into(),
        formula_y: "u".into(),
        vueltas: 1.0,
        camino: "M0 0L1 1".into(),
        ..Default::default()
    })
    .unwrap();
    let del_tipo: std::collections::BTreeSet<String> =
        json.as_object().unwrap().keys().cloned().collect();
    assert_eq!(del_tipo, del_esquema);
}

/// **The bug of 27-dic, pinned.** llama.cpp turns the schema into a grammar
/// that demands the keys in the order the schema lists them, so a shape whose
/// size fields come after the ones a model writes first can never be given a
/// size: by the time it has written «x» and «y», «ancho» and «alto» are
/// behind it. Moebius got `{"tipo":"rect","x":0,"y":0,"y2":400}` and an empty
/// window.
#[test]
fn every_shape_can_still_be_given_a_size_after_its_position() {
    for (nombre, f) in formas_del_esquema() {
        let t = Tipo::de(&nombre).unwrap();
        let claves: Vec<&str> = f["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        assert_eq!(claves, t.campos(), "«{nombre}» is not in its own order");
        assert_eq!(claves[0], "tipo", "«{nombre}» does not start with «tipo»");
        let req: Vec<&str> = f["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        for c in std::iter::once("tipo").chain(t.obligatorios().iter().copied()) {
            assert!(req.contains(&c), "«{nombre}» may leave «{c}» out");
        }
        // Required keys must also come first, which is the order the grammar
        // puts them in; anything else and the two orders disagree.
        assert_eq!(&claves[..req.len()], &req[..], "«{nombre}»");
    }
}

/// A `rect` with a «y2» in it is a `rect` that was offered the field: in the
/// photo the model used it to park the height it was not allowed to write.
/// No shape may be offered a field it cannot draw with.
#[test]
fn no_shape_is_offered_a_field_it_cannot_use() {
    for (nombre, f) in formas_del_esquema() {
        let t = Tipo::de(&nombre).unwrap();
        let suyos = t.campos();
        for k in f["properties"].as_object().unwrap().keys() {
            assert!(suyos.contains(&k.as_str()), "«{nombre}» is offered «{k}»");
        }
        assert_eq!(f["additionalProperties"], serde_json::json!(false));
    }
    let (_, rect) = formas_del_esquema()
        .into_iter()
        .find(|(n, _)| n == "rect")
        .unwrap();
    for ajeno in ["y2", "x2", "diametro", "puntos", "serie", "texto"] {
        assert!(
            rect["properties"][ajeno].is_null(),
            "a «rect» is still offered «{ajeno}»"
        );
    }
}

/// The schema is written key by key into a `serde_json::Map`, and without
/// `preserve_order` that is a `BTreeMap`: the order this whole batch is about
/// would be silently sorted away again. One test is cheaper than finding out
/// from a photograph.
#[test]
fn the_json_objects_keep_the_order_they_were_written_in() {
    let mut m = serde_json::Map::new();
    for k in ["zeta", "alfa", "mu"] {
        m.insert(k.into(), serde_json::json!(1));
    }
    let claves: Vec<&str> = m.keys().map(|k| k.as_str()).collect();
    assert_eq!(claves, ["zeta", "alfa", "mu"]);
    // And through a round trip to text, which is how ollama gets it.
    let texto = serde_json::to_string(&serde_json::Value::Object(m)).unwrap();
    assert_eq!(texto, r#"{"zeta":1,"alfa":1,"mu":1}"#);
}

#[test]
fn the_scene_type_and_its_schema_agree_too() {
    let e = esquema();
    let props = e["properties"].as_object().unwrap();
    let del_esquema: std::collections::BTreeSet<&str> = props.keys().map(|k| k.as_str()).collect();
    let json = serde_json::to_value(minima()).unwrap();
    let del_tipo: std::collections::BTreeSet<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(|k| k.as_str())
        .collect();
    assert_eq!(del_tipo, del_esquema);
}

#[test]
fn a_series_is_found_by_its_own_name_and_by_nothing_else() {
    for s in Serie::ALL {
        assert_eq!(Serie::de(s.nombre()), Some(*s));
    }
    for malo in ["FPS", "fp", "", "fps "] {
        assert_eq!(Serie::de(malo), None, "«{malo}» matched a series");
    }
}

#[test]
fn every_shape_is_found_by_its_own_name() {
    for t in Tipo::ALL {
        assert_eq!(Tipo::de(t.nombre()), Some(*t));
    }
    assert_eq!(Tipo::de("rectangulo"), None);
}

/// Every error message is a sentence sent back to the model, so it has to name
/// the element it is about.
#[test]
fn a_refusal_names_which_element_it_is_about() {
    let mut es = minima();
    es.elementos.push(Elemento {
        tipo: "nada".into(),
        alfa: 1.0,
        ..Default::default()
    });
    let e = es.revisar().unwrap_err();
    assert!(e.starts_with("element 1:"), "{e}");
}

// ── keeping what can be drawn ───────────────────────────────────────────────

/// THE «CALCULADORA». The model composed a scene of a dozen shapes, got ONE
/// of them wrong -- a rectangle with no width -- and Helios refused the lot
/// and drew nothing. A window missing one rectangle is a window; no window at
/// all is a failure.
#[test]
fn one_shape_the_model_got_wrong_no_longer_costs_the_whole_window() {
    let json = r#"{"titulo":"calculadora","ancho":300,"alto":400,"elementos":[
        {"tipo":"rect","x":0,"y":0,"alto":40},
        {"tipo":"texto","x":10,"y":30,"texto":"7","tam":20},
        {"tipo":"rect","x":0,"y":50,"ancho":60,"alto":40}
    ]}"#;
    // Strictly, this is no scene at all.
    assert!(Escena::leer(json).is_err());
    // Tolerantly, it is a scene with two shapes and a note about the third.
    let (es, arreglos) = Escena::leer_tolerante(json).unwrap();
    assert_eq!(es.elementos.len(), 2);
    assert_eq!(
        arreglos
            .iter()
            .filter(|a| a.starts_with("element "))
            .count(),
        1,
        "{arreglos:?}"
    );
    assert!(
        arreglos[0].starts_with("element 0 («rect») was dropped"),
        "{:?}",
        arreglos
    );
    assert!(arreglos[0].contains("ancho"), "{:?}", arreglos);
    // And what is left really is drawable.
    assert_eq!(es.revisar(), Ok(()));
}

/// A scene nothing can be salvaged from is still refused: an empty window
/// would be worse than a sentence saying why.
#[test]
fn a_scene_with_nothing_drawable_in_it_is_still_refused() {
    let json = r#"{"titulo":"x","ancho":300,"alto":400,"elementos":[
        {"tipo":"rect"},{"tipo":"disco"}
    ]}"#;
    assert!(Escena::leer_tolerante(json).is_err());
}

/// The scene's own numbers are repaired rather than refused: a size out of
/// range is a window at the nearest size it can be, not no window.
#[test]
fn the_scenes_own_size_and_colours_are_repaired() {
    let mut es = minima();
    es.ancho = 10;
    es.alto = 99_999;
    es.fondo = "rojo".into();
    es.frente = String::new();
    let dicho = es.sanear();
    // Y un tamaño imposible acaba siendo el de lo que la escena dibuja, que
    // es mas util que el extremo del rango: lo pidio Moebius el 27-dic.
    assert_eq!(es.ancho, 320);
    assert_eq!(es.alto, 240);
    assert_eq!(es.fondo, fondo_por_defecto());
    assert_eq!(es.frente, frente_por_defecto());
    assert_eq!(es.revisar(), Ok(()));
    assert_eq!(dicho.len(), 4, "{dicho:?}");
}

#[test]
fn a_scene_with_no_title_gets_one_rather_than_being_refused() {
    let mut es = minima();
    es.titulo = "  ".into();
    let dicho = es.sanear();
    assert!(!es.titulo.trim().is_empty());
    assert_eq!(dicho.len(), 1);
    assert_eq!(es.revisar(), Ok(()));
}

/// A scene the model got right is passed through untouched and says nothing.
#[test]
fn a_scene_that_needed_nothing_doing_to_it_says_nothing() {
    let es = minima();
    let json = serde_json::to_string(&es).unwrap();
    let (salida, arreglos) = Escena::leer_tolerante(&json).unwrap();
    assert_eq!(salida, es);
    assert!(arreglos.is_empty(), "{arreglos:?}");
}

/// Too many elements is a scene cut down, not a scene refused.
#[test]
fn a_scene_with_too_many_elements_keeps_the_first_of_them() {
    let mut es = minima();
    es.elementos = vec![es.elementos[0].clone(); MAX_ELEMENTOS + 10];
    let dicho = es.sanear();
    assert_eq!(es.elementos.len(), MAX_ELEMENTOS);
    assert!(
        dicho.iter().any(|d| d.contains("keeps the first")),
        "{dicho:?}"
    );
}

/// Something that is not a scene at all is still an error: salvaging is for
/// scenes, not for prose.
#[test]
fn what_is_not_a_scene_is_not_salvaged_into_one() {
    assert!(Escena::leer_tolerante("hola").is_err());
    assert!(Escena::leer_tolerante("{}").is_err());
}

/// A hole names a series and which of its three readings it wants. Anything
/// else is a scene Helios refuses, which is what stops a misspelt series from
/// showing a flat zero for ever.
#[test]
fn a_hole_names_a_series_and_one_of_its_three_readings() {
    assert_eq!(hueco("fps"), Some((Serie::Fps, Lectura::Ahora)));
    assert_eq!(hueco("fps_max"), Some((Serie::Fps, Lectura::Maximo)));
    assert_eq!(hueco("cpu_min"), Some((Serie::Cpu, Lectura::Minimo)));
    for malo in [
        "",
        "fps_",
        "_max",
        "max",
        "fps_medio",
        "FPS",
        "fpsmax",
        "fps_max_min",
    ] {
        assert!(hueco(malo).is_none(), "«{malo}» was taken for a hole");
    }
    // Every series has its three, and the text check accepts exactly those.
    assert_eq!(huecos_todos().len(), Serie::ALL.len() * 3);
    for h in huecos_todos() {
        let el = Elemento {
            tipo: "texto".into(),
            x: 1.0,
            y: 1.0,
            texto: format!("{{{h}}}"),
            ..Default::default()
        };
        assert_eq!(revisar_elemento(&el, &[]), Ok(()), "«{h}»");
    }
}

// ── what can be pressed (tanda 8) ────────────────────────────────────────────

/// A scene with one field and one key, as JSON, because what matters is that
/// the model can write it and `serde` reads it.
fn con_control(accion: &str, destino: &str, valor: &str) -> String {
    format!(
        r##"{{"titulo":"c","ancho":200,"alto":200,"fondo":"#000000","frente":"#ffffff",
        "elementos":[
          {{"tipo":"texto","x":10,"y":40,"texto":"0","tam":20,"nombre":"pantalla"}},
          {{"tipo":"rect","x":0,"y":60,"ancho":40,"alto":40,
            "accion":"{accion}","destino":"{destino}","valor":"{valor}"}}
        ]}}"##
    )
}

#[test]
fn una_escena_con_teclas_se_lee_entera() {
    let es = Escena::leer(&con_control("escribe", "pantalla", "7")).unwrap();
    assert_eq!(es.campos(), vec![("pantalla".to_string(), "0".to_string())]);
    assert!(es.se_puede_pulsar());
    assert_eq!(es.elementos[1].accion(), Some(Accion::Escribe));
    // And the scene Helios drew before today has neither.
    let viejo = Escena::leer(
        r##"{"titulo":"c","ancho":200,"alto":200,"fondo":"#000000","frente":"#ffffff",
        "elementos":[{"tipo":"texto","x":10,"y":40,"texto":"hola","tam":20}]}"##,
    )
    .unwrap();
    assert!(viejo.campos().is_empty());
    assert!(!viejo.se_puede_pulsar());
}

#[test]
fn una_accion_que_no_existe_se_rechaza() {
    let e = Escena::leer(&con_control("explota", "pantalla", "7")).unwrap_err();
    assert!(e.contains("unknown «accion»"), "{e}");
    assert!(
        e.contains("escribe"),
        "it has to list the ones there are: {e}"
    );
}

#[test]
fn una_accion_hacia_un_campo_que_no_existe_se_rechaza() {
    let e = Escena::leer(&con_control("escribe", "otra", "7")).unwrap_err();
    assert!(e.contains("not a field of this scene"), "{e}");
}

#[test]
fn escribir_sin_valor_no_añadiria_nada() {
    let e = Escena::leer(&con_control("escribe", "pantalla", "")).unwrap_err();
    assert!(e.contains("«escribe» with no «valor»"), "{e}");
}

/// The one mistake worth repairing instead of refusing: a key aimed at a field
/// that is not there, in a scene that has exactly one field. There is nothing
/// to guess, and refusing costs the whole calculator.
#[test]
fn una_accion_mal_apuntada_se_corrige_sola_si_solo_hay_un_campo() {
    let (es, dicho) = Escena::leer_tolerante(&con_control("escribe", "display", "7")).unwrap();
    assert_eq!(es.elementos[1].destino, "pantalla");
    assert_eq!(es.elementos[1].accion(), Some(Accion::Escribe));
    assert!(
        dicho.iter().any(|d| d.contains("now aims at «pantalla»")),
        "{dicho:?}"
    );
}

#[test]
fn con_dos_campos_no_se_adivina_y_la_tecla_pierde_su_accion() {
    let mut bruto = con_control("escribe", "display", "7");
    bruto = bruto.replace(
        r#"{"tipo":"rect""#,
        r#"{"tipo":"texto","x":10,"y":140,"texto":"0","tam":20,"nombre":"otra"},
           {"tipo":"rect""#,
    );
    let (es, dicho) = Escena::leer_tolerante(&bruto).unwrap();
    // The shape stays -- a window missing a rectangle is still a window.
    assert_eq!(es.elementos.len(), 3);
    assert!(es.elementos.iter().all(|el| el.accion().is_none()));
    assert!(
        dicho.iter().any(|d| d.contains("lost its «accion»")),
        "{dicho:?}"
    );
}

#[test]
fn dos_campos_no_pueden_llamarse_igual() {
    let bruto = con_control("escribe", "pantalla", "7").replace(
        r#"{"tipo":"rect""#,
        r#"{"tipo":"texto","x":10,"y":140,"texto":"0","tam":20,"nombre":"pantalla"},
           {"tipo":"rect""#,
    );
    let e = Escena::leer(&bruto).unwrap_err();
    assert!(e.contains("two fields are called «pantalla»"), "{e}");
}

/// A press lands where the shape is drawn, and nothing follows a shape that is
/// moving: so a control does not move. Strict refuses it, tolerant stops it.
#[test]
fn un_control_no_se_mueve() {
    let bruto = con_control("escribe", "pantalla", "7")
        .replace(r#""valor":"7""#, r#""valor":"7","giro":90"#);
    let e = Escena::leer(&bruto).unwrap_err();
    assert!(e.contains("cannot carry «giro»"), "{e}");
    let (es, dicho) = Escena::leer_tolerante(&bruto).unwrap();
    assert_eq!(es.elementos[1].giro, 0.0);
    assert_eq!(es.elementos[1].accion(), Some(Accion::Escribe));
    assert!(
        dicho.iter().any(|d| d.contains("stopped moving")),
        "{dicho:?}"
    );
}

#[test]
fn una_barra_no_es_un_boton() {
    for t in Tipo::ALL {
        let puede = !t.control().is_empty();
        assert_eq!(
            puede,
            !matches!(
                t,
                // A reading, a reading, a line too thin to aim at, and the
                // boxes that are read and not pressed: a display, a clock, a
                // list, which carry their «nombre» themselves, and a board,
                // whose press is a square and not an «accion». And the
                // controls, whose press is theirs.
                Tipo::Entrada
                    | Tipo::Interruptor
                    | Tipo::Casilla
                    | Tipo::Deslizador
                    | Tipo::Tira
                    | Tipo::Formula
                    | Tipo::Curva
                    | Tipo::Trazo
                    | Tipo::Barra
                    | Tipo::Grafica
                    | Tipo::Linea
                    | Tipo::Campo
                    | Tipo::Reloj
                    | Tipo::Lista
                    | Tipo::Juego
                    | Tipo::Traza
            ),
            "«{}»",
            t.nombre()
        );
        if *t == Tipo::Tira {
            continue;
        }
        // And the schema says the same, which is what the model is held to.
        let (_, f) = formas_del_esquema()
            .into_iter()
            .find(|(n, _)| n == t.nombre())
            .unwrap();
        assert_eq!(
            !f["properties"]["accion"].is_null(),
            puede,
            "«{}»",
            t.nombre()
        );
    }
}

#[test]
fn el_esquema_solo_deja_escribir_las_acciones_que_hay() {
    let (_, rect) = formas_del_esquema()
        .into_iter()
        .find(|(n, _)| n == "rect")
        .unwrap();
    let hay: Vec<&str> = rect["properties"]["accion"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let nuestras: Vec<&str> = Accion::ALL.iter().map(|a| a.nombre()).collect();
    assert_eq!(hay, nuestras);
    // Last of all, after everything about how it looks. «de» comes after
    // «valor» because it is the file a «guarda» writes to: the last thing
    // decided about a key that saves.
    let claves = Tipo::Rect.campos();
    assert_eq!(
        &claves[claves.len() - 5..],
        &["nombre", "accion", "destino", "valor", "de"]
    );
}

/// **La escena de su foto del 27-dic, tal cual**: the display written as
/// `{destino}` and sixteen keys aimed at it.
///
/// One bad hole took the display with it, and with the display went the field,
/// so all sixteen keys then «lost their accion» and Moebius got a black
/// screen and sixteen dead squares. The whole calculator, lost to one brace.
fn la_calculadora_de_la_foto() -> String {
    let mut els = vec![
        r#"{"tipo":"texto","x":20,"y":60,"texto":"{destino}","tam":28,"nombre":"pantalla"}"#
            .to_string(),
    ];
    for i in 0..16 {
        let (x, y) = (20 + (i % 4) * 70, 100 + (i / 4) * 70);
        els.push(format!(
            r#"{{"tipo":"rect","x":{x},"y":{y},"ancho":60,"alto":60,
               "accion":"escribe","destino":"pantalla","valor":"{}"}}"#,
            i % 10
        ));
    }
    format!(
        r##"{{"titulo":"Calculadora","ancho":320,"alto":420,"fondo":"#101010",
        "frente":"#e0e0e0","elementos":[{}]}}"##,
        els.join(",")
    )
}

#[test]
fn un_hueco_que_no_lo_es_ya_no_se_lleva_la_calculadora_entera() {
    let (es, dicho) = Escena::leer_tolerante(&la_calculadora_de_la_foto()).unwrap();
    // Nothing was dropped: seventeen elements in, seventeen out.
    assert_eq!(es.elementos.len(), 17);
    // The field is still there, and the keys still aim at it.
    assert_eq!(es.campos().len(), 1);
    assert_eq!(es.campos()[0].0, "pantalla");
    assert_eq!(
        es.elementos
            .iter()
            .filter(|el| el.accion().is_some())
            .count(),
        16,
        "a key lost its «accion»: {dicho:?}"
    );
    // The hole that was not one is gone from the text, braces and all.
    assert_eq!(es.elementos[0].texto, "");
    assert!(
        dicho.iter().any(|d| d.contains("a hole that is not one")),
        "{dicho:?}"
    );
    // And it works: that is the whole point of not dropping it.
    let mut est = crate::estado::Estado::nueva(&es);
    assert!(est.pulsa(&es.elementos[1]));
    assert_eq!(est.valor("pantalla"), Some("0"));
}

#[test]
fn el_nombre_de_un_campo_es_un_hueco() {
    let bruto = con_control("escribe", "pantalla", "7").replace(
        r#""texto":"0","tam":20,"nombre":"pantalla""#,
        r#""texto":"0","tam":20,"nombre":"pantalla"},
           {"tipo":"texto","x":10,"y":100,"tam":20,"texto":"total: {pantalla}""#,
    );
    // Strict reads it: a field's name is as good a hole as a measurement.
    let es = Escena::leer(&bruto).unwrap();
    assert_eq!(es.elementos[1].texto, "total: {pantalla}");
    // And one that names nothing still says what there is.
    let malo = bruto.replace("{pantalla}", "{otra}");
    let e = Escena::leer(&malo).unwrap_err();
    assert!(e.contains("neither a field of this scene"), "{e}");
}

#[test]
fn un_boton_no_puede_salir_en_blanco() {
    // The schema will not let the model write a key with no label: that is
    // what sixteen blank squares on his desktop bought.
    let (_, boton) = formas_del_esquema()
        .into_iter()
        .find(|(n, _)| n == "boton")
        .unwrap();
    let req: Vec<&str> = boton["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(req.contains(&"texto"), "{req:?}");
    for c in ["x", "y", "ancho", "alto"] {
        assert!(req.contains(&c), "«boton» may leave «{c}» out");
    }
    // It presses, but it is not a field and it does not move.
    assert!(boton["properties"]["accion"].is_object());
    assert!(boton["properties"]["nombre"].is_null());
    assert!(boton["properties"]["giro"].is_null());
    assert!(boton["properties"]["vaiven"].is_null());
    let e = Escena::leer(
        r##"{"titulo":"c","ancho":200,"alto":200,"fondo":"#000000","frente":"#ffffff",
        "elementos":[{"tipo":"boton","x":0,"y":0,"ancho":40,"alto":40,"texto":""}]}"##,
    )
    .unwrap_err();
    assert!(e.contains("«texto» is empty"), "{e}");
}

/// **La escena de su segunda foto del 27-dic**: diecisiete «boton» con su
/// rótulo —la tanda 9 funcionó— y la pantalla escrita como un «texto» suelto
/// con un hueco y SIN «nombre».
///
/// Sin «nombre» no hay campo, así que los diecisiete botones «perdieron su
/// accion» uno detrás de otro, y el texto, vaciado al quitarle el hueco que
/// no lo era, se descartó por vacío. Misma cadena, otra puerta.
fn la_calculadora_sin_pantalla() -> String {
    let mut els =
        vec![r#"{"tipo":"texto","x":20,"y":60,"texto":"{destino}","tam":28}"#.to_string()];
    for i in 0..17u8 {
        let (x, y) = (20 + u32::from(i % 4) * 70, 100 + u32::from(i / 4) * 70);
        els.push(format!(
            r#"{{"tipo":"boton","x":{x},"y":{y},"ancho":60,"alto":60,"texto":"{}",
               "accion":"escribe","destino":"pantalla","valor":"{}"}}"#,
            // Cada una la suya: dos iguales serian una tecla repetida.
            char::from(b'0' + i),
            char::from(b'0' + i)
        ));
    }
    format!(
        r##"{{"titulo":"Calculadora","ancho":320,"alto":440,"fondo":"#101010",
        "frente":"#e0e0e0","elementos":[{}]}}"##,
        els.join(",")
    )
}

#[test]
fn el_texto_que_era_la_pantalla_se_vuelve_el_campo() {
    let (es, dicho) = Escena::leer_tolerante(&la_calculadora_sin_pantalla()).unwrap();
    assert_eq!(es.elementos.len(), 18, "no se tira nada: {dicho:?}");
    assert_eq!(es.campos(), vec![("pantalla".to_string(), String::new())]);
    assert_eq!(
        es.elementos
            .iter()
            .filter(|el| el.accion().is_some())
            .count(),
        17,
        "una tecla perdio su accion: {dicho:?}"
    );
    assert!(
        dicho
            .iter()
            .any(|d| d.contains("is the display the keys aim at")),
        "{dicho:?}"
    );
    // Y funciona.
    let mut est = crate::estado::Estado::nueva(&es);
    assert!(est.pulsa(&es.elementos[1]));
    assert_eq!(est.valor("pantalla"), Some("0"));
}

#[test]
fn una_etiqueta_con_palabras_no_se_vuelve_la_pantalla() {
    // La red de seguridad solo coge un «texto» que no dice nada por si mismo.
    // Un rotulo con palabras es un rotulo, y la tecla pierde su accion como
    // antes: adivinar ahi seria borrar lo que el modelo escribio.
    let bruto =
        la_calculadora_sin_pantalla().replace(r#""texto":"{destino}""#, r#""texto":"Calculadora""#);
    let (es, dicho) = Escena::leer_tolerante(&bruto).unwrap();
    assert_eq!(es.elementos[0].texto, "Calculadora");
    assert!(es.campos().is_empty());
    assert!(
        dicho.iter().any(|d| d.contains("lost its «accion»")),
        "{dicho:?}"
    );
}

#[test]
fn una_pantalla_es_una_forma_con_su_nombre_obligatorio() {
    let (_, campo) = formas_del_esquema()
        .into_iter()
        .find(|(n, _)| n == "campo")
        .unwrap();
    let req: Vec<&str> = campo["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for c in ["tipo", "x", "y", "ancho", "alto", "nombre", "texto"] {
        assert!(req.contains(&c), "un «campo» puede dejarse «{c}»");
    }
    // Se lee, no se pulsa, y no se mueve.
    assert!(campo["properties"]["accion"].is_null());
    assert!(campo["properties"]["giro"].is_null());
    // Y un «campo» sin nombre no es un campo.
    let e = Escena::leer(
        r##"{"titulo":"c","ancho":200,"alto":200,"fondo":"#000000","frente":"#ffffff",
        "elementos":[{"tipo":"campo","x":10,"y":10,"ancho":80,"alto":40,"nombre":" ",
        "texto":"0"}]}"##,
    )
    .unwrap_err();
    assert!(e.contains("«nombre» is only spaces"), "{e}");
    // Y vacio del todo, lo mismo por el otro camino.
    let e = Escena::leer(
        r##"{"titulo":"c","ancho":200,"alto":200,"fondo":"#000000","frente":"#ffffff",
        "elementos":[{"tipo":"campo","x":10,"y":10,"ancho":80,"alto":40,"nombre":"",
        "texto":"0"}]}"##,
    )
    .unwrap_err();
    assert!(e.contains("needs a «nombre»"), "{e}");
}

#[test]
fn una_pantalla_de_verdad_enseña_lo_que_guarda() {
    let es = Escena::leer(
        r##"{"titulo":"c","ancho":200,"alto":200,"fondo":"#000000","frente":"#ffffff",
        "elementos":[
          {"tipo":"campo","x":10,"y":10,"ancho":180,"alto":40,"nombre":"pantalla","texto":"0"},
          {"tipo":"boton","x":10,"y":60,"ancho":40,"alto":40,"texto":"7",
           "accion":"escribe","destino":"pantalla","valor":"7"}
        ]}"##,
    )
    .unwrap();
    assert_eq!(es.campos(), vec![("pantalla".to_string(), "0".to_string())]);
    let mut est = crate::estado::Estado::nueva(&es);
    assert_eq!(est.muestra(&es.elementos[0]), Some("0"));
    est.pulsa(&es.elementos[1]);
    assert_eq!(est.muestra(&es.elementos[0]), Some("7"));
}

// ── el tamaño de la ventana ─────────────────────────────────────────────────

/// **EL TAMAÑO SE ESCRIBE AL FINAL.** El esquema es la gramatica de
/// decodificacion y ordena las claves: con «ancho» y «alto» delante, el modelo
/// tenia que decir cuanto mide la ventana antes de haber escrito lo que va
/// dentro. Lo pidio Moebius el 27-dic.
#[test]
fn el_tamaño_se_pide_despues_de_los_elementos() {
    let e = esquema();
    let claves: Vec<&str> = e["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(|k| k.as_str())
        .collect();
    let sitio = |k: &str| claves.iter().position(|c| *c == k).unwrap();
    assert!(sitio("elementos") < sitio("ancho"), "{claves:?}");
    assert!(sitio("elementos") < sitio("alto"), "{claves:?}");
    // Y el titulo sigue el primero: nombrar la escena no exige haberla
    // dibujado, y es lo que va en la barra de la ventana.
    assert_eq!(claves[0], "titulo", "{claves:?}");
}

/// Lo que no cabe en la ventana hace la ventana mas grande. Es el sintoma que
/// describio: «al hacer programas mas complejos no caben dentro de la
/// ventana».
#[test]
fn una_escena_que_no_cabe_agranda_la_ventana() {
    let mut es = minima();
    es.ancho = 200;
    es.alto = 200;
    es.elementos = vec![Elemento {
        tipo: "rect".into(),
        x: 20.0,
        y: 10.0,
        ancho: 400.0,
        alto: 300.0,
        alfa: 1.0,
        ..Default::default()
    }];
    let dicho = es.sanear();
    // 20 + 400 de ancho, mas los 20 de margen que el mismo dejo a la
    // izquierda; y 10 + 300 + 10 de alto.
    assert_eq!((es.ancho, es.alto), (440, 320), "{dicho:?}");
    assert_eq!(dicho.len(), 2, "{dicho:?}");
    assert_eq!(es.revisar(), Ok(()));
}

/// Y una ventana con la escena en una esquina se encoge: «o el tamaño de la
/// misma es incorrecto».
#[test]
fn una_ventana_casi_vacia_se_encoge_a_lo_que_hay() {
    let mut es = minima();
    es.ancho = 1200;
    es.alto = 900;
    es.elementos = vec![Elemento {
        tipo: "boton".into(),
        x: 10.0,
        y: 10.0,
        ancho: 180.0,
        alto: 80.0,
        texto: "7".into(),
        tam: 20.0,
        alfa: 1.0,
        ..Default::default()
    }];
    es.sanear();
    assert_eq!((es.ancho, es.alto), (200, 100));
}

/// El ancho de un texto es el de sus LETRAS, que son mas anchas de lo que el
/// modelo cree: una etiqueta larga en el borde derecho es lo que se sale.
#[test]
fn un_texto_cuenta_lo_que_miden_sus_letras() {
    let mut es = minima();
    es.ancho = 100;
    es.alto = 100;
    es.elementos = vec![Elemento {
        tipo: "texto".into(),
        x: 0.0,
        y: 40.0,
        texto: "doce letras".into(),
        tam: 20.0,
        alfa: 1.0,
        ..Default::default()
    }];
    es.sanear();
    let ancho = (11.0 * 20.0 * lunarbar::draw::TEXT_ADVANCE).ceil() as u32;
    assert_eq!(es.ancho, ancho, "no se conto el ancho de las letras");
    // Y de alto: la «y» de un texto es su linea base, asi que sube «tam» y
    // baja lo que cuelga una «g».
    assert!(es.alto >= 45, "{} no cubre el texto", es.alto);
}

/// Lo que se mueve tiene que caber TAMBIEN cuando se ha movido: la ventana no
/// cambia de tamaño a mitad de la animacion.
#[test]
fn lo_que_se_mueve_cuenta_por_donde_pasa() {
    let mut es = minima();
    es.ancho = 64;
    es.alto = 64;
    es.elementos = vec![Elemento {
        tipo: "rect".into(),
        x: 100.0,
        y: 100.0,
        ancho: 20.0,
        alto: 20.0,
        vaiven: "x".into(),
        amplitud: 50.0,
        periodo: 2.0,
        alfa: 1.0,
        ..Default::default()
    }];
    es.sanear();
    // Llega hasta 100 + 20 + 50, y el margen de la izquierda es el suyo ya
    // movido: 100 - 50.
    assert_eq!(es.ancho, 220, "el vaiven se sale de la ventana");

    let mut es = minima();
    // Pequeña a proposito: lo que se mira es que CREZCA hasta donde barre lo
    // que gira. Un lienzo que ya fuera mayor no se tocaria, porque lo que sobra
    // es margen de quien compuso: ver `ajusta_el_lienzo`.
    es.ancho = 64;
    es.alto = 64;
    es.elementos = vec![Elemento {
        tipo: "rect".into(),
        x: 100.0,
        y: 100.0,
        ancho: 100.0,
        alto: 20.0,
        giro: 90.0,
        alfa: 1.0,
        ..Default::default()
    }];
    es.sanear();
    // Girando sobre su centro barre el circulo de su diagonal: de 150 - r a
    // 150 + r, con r la mitad de la diagonal.
    let r = (100.0f32.powi(2) + 20.0f32.powi(2)).sqrt() / 2.0;
    assert_eq!(es.ancho, (150.0 + r + (150.0 - r)).ceil() as u32);
}

/// Una escena de la que no se puede medir nada no deja de tener tamaño: lo que
/// se puede hacer con el es que sea uno posible.
#[test]
fn sin_nada_que_medir_el_tamaño_solo_se_acota() {
    let mut es = minima();
    es.elementos.clear();
    es.ancho = 99_999;
    es.alto = 1;
    let dicho = es.ajusta_el_lienzo();
    assert_eq!((es.ancho, es.alto), (MAX_LADO, MIN_LADO), "{dicho:?}");
}

/// **La foto de Moebius del 27-dic**: «calculadora» compuso una cientifica de
/// cien y pico elementos que se quedo en `{"tipo": "boton", "x": 685, "y` y no
/// se dibujo nada. Lo que llego hasta el ultimo elemento ENTERO es una escena
/// buena a la que le faltan formas, y eso se puede enseñar.
#[test]
fn una_escena_cortada_a_mitad_se_rescata_hasta_el_ultimo_elemento_entero() {
    let cortada = r##"{"titulo": "CALC", "fondo": "#282c34", "frente": "#3e4452", "elementos": [{"tipo": "campo", "x": 10, "y": 10, "ancho": 200, "alto": 40, "nombre": "pantalla", "texto": ""}, {"tipo": "boton", "x": 10, "y": 60, "ancho": 40, "alto": 40, "texto": "7", "accion": "escribe", "destino": "pantalla", "valor": "7"}, {"tipo": "boton", "x": 685, "y"##;
    let salvada = recorta_truncada(cortada).expect("no se rescato nada");
    let (es, _) = Escena::leer_tolerante(&salvada).expect("lo rescatado no se lee");
    assert_eq!(es.elementos.len(), 2, "se perdio un elemento entero");
    assert_eq!(es.titulo, "CALC");
    // El tamaño es lo PRIMERO que falta, porque va el ultimo: lo mide el
    // saneado a partir de lo que quedo dibujado.
    assert!(
        es.ancho >= MIN_LADO && es.alto >= MIN_LADO,
        "{}x{}",
        es.ancho,
        es.alto
    );
    // Y la tecla sigue siendo una tecla: lo rescatado funciona, no solo se lee.
    assert_eq!(es.elementos[1].destino, "pantalla");

    // Una llave dentro de una cadena no cuenta como elemento cerrado, o el
    // corte caeria en medio del texto de un rotulo.
    let con_llave = r##"{"titulo": "x", "fondo": "#000000", "frente": "#ffffff", "elementos": [{"tipo": "texto", "x": 1, "y": 20, "texto": "} no soy el final", "tam": 14}, {"tipo": "texto", "x"##;
    let salvada = recorta_truncada(con_llave).expect("no se rescato nada");
    let (es, _) = Escena::leer_tolerante(&salvada).expect("lo rescatado no se lee");
    assert_eq!(es.elementos.len(), 1);
    assert_eq!(es.elementos[0].texto, "} no soy el final");

    // Sin ni un elemento entero no hay escena que rescatar: eso es un
    // principio, no una escena a la que le falten formas.
    assert_eq!(
        recorta_truncada(r#"{"titulo": "x", "elementos": [{"tipo": "bot"#),
        None
    );
    assert_eq!(recorta_truncada(""), None);
}

/// **Un `boton` ya pinta su rotulo dentro**, y el modelo escribe ademas un
/// «texto» encima con la misma palabra, como se hace con un rectangulo pelado.
/// En la foto del 27-dic era casi cada tecla: el doble de elementos y el doble
/// de fichas para la misma escena, que es lo que la hizo pasarse de la
/// ventana.
#[test]
fn un_rotulo_que_repite_el_del_boton_de_debajo_se_quita() {
    let json = r##"{"titulo": "calc", "fondo": "#282c34", "frente": "#ffffff", "ancho": 200, "alto": 200,
      "elementos": [
        {"tipo": "texto", "x": 30, "y": 45, "texto": "7", "tam": 14},
        {"tipo": "boton", "x": 20, "y": 20, "ancho": 40, "alto": 40, "texto": "7", "accion": "escribe", "destino": "p", "valor": "7"},
        {"tipo": "texto", "x": 90, "y": 45, "texto": "memoria", "tam": 14},
        {"tipo": "boton", "x": 80, "y": 20, "ancho": 40, "alto": 40, "texto": "M", "accion": "escribe", "destino": "p", "valor": "M"},
        {"tipo": "campo", "x": 20, "y": 100, "ancho": 160, "alto": 30, "nombre": "p", "texto": ""}
      ]}"##;
    let (es, dicho) = Escena::leer_tolerante(json).expect("no se lee");
    // El «7» repetido se va; «memoria», que dice otra cosa, se queda.
    let textos: Vec<&str> = es
        .elementos
        .iter()
        .filter(|e| e.clase() == Some(Tipo::Texto))
        .map(|e| e.texto.as_str())
        .collect();
    assert_eq!(textos, vec!["memoria"], "se quito lo que no se repetia");
    assert_eq!(es.elementos.len(), 4);
    assert!(
        dicho.iter().any(|d| d.contains("labels repeated")),
        "no lo dijo: {dicho:?}"
    );

    // Un rotulo SUELTO, sin ningun boton debajo, no se toca: pintar de menos
    // es peor que pintar dos veces.
    let suelto = r##"{"titulo": "x", "fondo": "#000000", "frente": "#ffffff", "ancho": 200, "alto": 200,
      "elementos": [{"tipo": "texto", "x": 10, "y": 30, "texto": "7", "tam": 14}]}"##;
    let (es, _) = Escena::leer_tolerante(suelto).expect("no se lee");
    assert_eq!(es.elementos.len(), 1);
}

/// El tope de elementos del esquema es el que CABE en la ventana, y el esquema
/// es la gramatica: al llegar al tope el modelo tiene que cerrar el array y
/// escribir el tamaño, o sea **una escena completa en vez de una cortada**.
#[test]
fn el_esquema_acota_los_elementos_a_los_que_caben() {
    let e = esquema_suelto(40);
    assert_eq!(e["properties"]["elementos"]["maxItems"], 40);
    // Nunca por encima de lo que el formato admite, ni por debajo de uno.
    assert_eq!(
        esquema_suelto(100_000)["properties"]["elementos"]["maxItems"],
        MAX_ELEMENTOS
    );
    assert_eq!(esquema_suelto(0)["properties"]["elementos"]["maxItems"], 1);
    // Y lo demas del esquema no cambia por el tope: el orden de las claves es
    // la gramatica, y eso no depende de cuantas formas quepan.
    let a = esquema_suelto(10);
    let b = esquema_suelto(20);
    assert_eq!(a["required"], b["required"]);
    assert_eq!(
        a["properties"]["elementos"]["items"],
        b["properties"]["elementos"]["items"]
    );
}

// ── el «no se» ──────────────────────────────────────────────────────────────

/// **La gramatica le tiene que DEJAR decir que no sabe.** Lo pidio Moebius el
/// 28-dic: «habria alguna forma de poder saber si la IA es incapaz de generar
/// un diseño (no sabe)». Con el esquema de la escena a secas no puede: lo unico
/// que esa gramatica le permite escribir son escenas, asi que un modelo sin
/// idea rellena con un rectangulo y la palabra encima. Esto es la puerta.
#[test]
fn el_esquema_deja_contestar_una_escena_o_un_no_se() {
    let e = esquema_o_no_se(64);
    let dos = e["anyOf"].as_array().expect("no son dos alternativas");
    assert_eq!(dos.len(), 2);
    // La escena va primera, porque es lo normal.
    assert!(dos[0]["properties"]["elementos"].is_object(), "{}", dos[0]);
    // Y la otra se distingue en su PRIMERA clave, que es donde la gramatica
    // fija cual de las dos se esta escribiendo.
    assert_eq!(
        dos[1]["required"],
        serde_json::json!(["no_se", "porque", "necesito"])
    );
    // **Y el porque es de una lista CERRADA**, no prosa: la gramatica le
    // obliga a elegir uno de los cuatro, y cada uno se arregla de otra manera.
    // En prosa habria que leerlo para saber cual es.
    assert_eq!(
        dos[1]["properties"]["porque"]["enum"],
        serde_json::json!([
            "no_entiendo_la_palabra",
            "demasiado_grande",
            "falta_una_pieza_en_helios",
            "no_doy_mas"
        ])
    );
    assert_eq!(dos[1]["additionalProperties"], serde_json::json!(false));
    // El tope de elementos sigue valiendo dentro de la alternativa de escena:
    // una puerta nueva no puede soltar la que ya habia.
    for via in dos[0]["properties"]["elementos"]["anyOf"]
        .as_array()
        .unwrap()
    {
        assert_eq!(via["maxItems"], 64);
    }
}

/// Un «no se» se lee como tal, y **una escena nunca se confunde con uno**.
#[test]
fn un_no_se_se_lee_y_una_escena_no_pasa_por_uno() {
    let r = lee_no_se(
        r#"{"no_se": "I do not know what a flux capacitor looks like",
            "porque": "no_entiendo_la_palabra",
            "necesito": "a sentence saying what it is"}"#,
    )
    .expect("no se leyo la rendicion");
    assert!(r.no_se.starts_with("I do not know"));
    assert_eq!(r.porque, Porque::NoEntiendoLaPalabra);
    assert!(r.necesito.contains("sentence"));
    // Los cuatro motivos se leen, y cada uno es uno: son la unica diferencia
    // entre «explicaselo», «partelo», «falta una pieza» y «cambia de modelo».
    for p in Porque::ALL {
        let j = format!(
            r#"{{"no_se":"no se que es eso de ahi","porque":"{}","necesito":"algo"}}"#,
            p.nombre()
        );
        assert_eq!(lee_no_se(&j).expect("no se leyo").porque, p);
    }
    // Con espacios y saltos alrededor, igual: es lo que llega de un modelo.
    assert!(lee_no_se("\n  {\"no_se\":\"no tengo ni idea de que es eso\"}\n  ").is_some());

    // Una escena NO es una rendicion.
    let es = r##"{"titulo":"t","fondo":"#101010","frente":"#e8e8e8",
      "elementos":[{"tipo":"rect","x":0,"y":0,"ancho":10,"alto":10}],"ancho":64,"alto":64}"##;
    assert!(lee_no_se(es).is_none());

    // **Y un «no se» pelado no cuenta**: lo que se enseña en pantalla tiene que
    // decir QUE es lo que no sabe, o el mensaje no dice nada que se pueda
    // hacer. Se trata como que no se rindio, y entonces falla por no ser una
    // escena, que es la verdad.
    assert!(lee_no_se(r#"{"no_se": "no se"}"#).is_none());
    assert!(lee_no_se(r#"{"no_se": ""}"#).is_none());
}

/// Un «suma» cuyo «valor» no es un numero se tira DICIENDOLO, en vez de
/// quedarse como una tecla que no hace nada cuando se pulsa.
#[test]
fn una_tecla_de_contar_sin_numero_se_tira_diciendolo() {
    let json = r##"{"titulo":"c","fondo":"#000000","frente":"#ffffff","elementos":[
        {"tipo":"campo","x":10,"y":10,"ancho":100,"alto":40,"nombre":"cuenta","texto":"0"},
        {"tipo":"boton","x":10,"y":60,"ancho":40,"alto":40,"texto":"+",
         "accion":"suma","destino":"cuenta","valor":"uno"},
        {"tipo":"boton","x":60,"y":60,"ancho":40,"alto":40,"texto":"-",
         "accion":"suma","destino":"cuenta","valor":"-1"}
    ],"ancho":200,"alto":200}"##;
    let (es, arreglos) = Escena::leer_tolerante(json).unwrap();
    assert_eq!(es.elementos.len(), 2, "quedan el campo y la tecla buena");
    assert!(
        arreglos.iter().any(|a| a.contains("«uno» is not one")),
        "se dice por que: {arreglos:?}"
    );
    // Y una casilla sin marca que poner tampoco pasa.
    let json = json.replace(
        r#""accion":"suma","destino":"cuenta","valor":"uno""#,
        r#""accion":"alterna","destino":"cuenta","valor":"""#,
    );
    let (_, arreglos) = Escena::leer_tolerante(&json).unwrap();
    assert!(
        arreglos.iter().any(|a| a.contains("would turn nothing on")),
        "{arreglos:?}"
    );
}

/// Una «lista» se nombra y dice de donde sale; un «relee» que no apunta a
/// ninguna se queda sin accion, DICIENDOLO, en vez de acabar apuntando al
/// campo de texto de la escena.
#[test]
fn una_lista_se_nombra_y_el_relee_apunta_a_ella() {
    let json = r##"{"titulo":"c","fondo":"#000000","frente":"#ffffff","elementos":[
        {"tipo":"lista","x":10,"y":10,"ancho":200,"alto":100,"nombre":"compra",
         "de":"compra.txt"},
        {"tipo":"boton","x":10,"y":120,"ancho":80,"alto":30,"texto":"otra vez",
         "accion":"relee","destino":"compra"}
    ],"ancho":240,"alto":180}"##;
    let (es, arreglos) = Escena::leer_tolerante(json).unwrap();
    assert_eq!(es.elementos.len(), 2);
    assert_eq!(es.elementos[1].accion(), Some(Accion::Relee));
    // El unico arreglo es el del lienzo, que lo mide Helios.
    assert!(
        arreglos
            .iter()
            .all(|a| a.contains("«ancho»") || a.contains("«alto»")),
        "{arreglos:?}"
    );

    // Apuntado a algo que no es una lista: la tecla se queda sin accion y se
    // dice. Antes de esto, la red de `sanear` la habria apuntado al unico
    // campo de la escena, que no es una lista y no se puede releer.
    let otra = json.replace(r#""destino":"compra""#, r#""destino":"pantalla""#);
    let (es, arreglos) = Escena::leer_tolerante(&otra).unwrap();
    assert_eq!(es.elementos[1].accion(), None);
    assert!(
        arreglos.iter().any(|a| a.contains("no «lista»")),
        "{arreglos:?}"
    );

    // Y una lista sin nombre no hay tecla que la pueda releer.
    let sin = json.replace(r#""nombre":"compra","#, "");
    let e = Escena::leer(&sin).unwrap_err();
    assert!(e.contains("needs a «nombre»"), "{e}");
}

/// **La gramatica de UN elemento son las formas y nada mas.**
///
/// Es lo que hace posible arreglar señalando (lo pidio Moebius el 28-dic): con
/// un elemento por toda gramatica, el modelo **no puede** devolver una escena
/// ni tocar los demas elementos. Pedirselo en la instruccion seria un ruego.
#[test]
fn el_esquema_de_un_elemento_no_deja_escribir_una_escena() {
    let e = esquema_de_un_elemento();
    assert!(e["properties"].is_null(), "{e}");
    assert!(e["type"].is_null(), "{e}");
    let formas = e["anyOf"].as_array().expect("sin formas");
    let suyas = || Tipo::ALL.iter().filter(|t| **t != Tipo::Tira);
    assert_eq!(formas.len(), suyas().count());
    // Cada una fija su forma en la primera clave, igual que dentro de una
    // escena: es la misma tabla, no otra copia que se pueda separar de ella.
    for (f, t) in formas.iter().zip(suyas()) {
        assert_eq!(f["properties"]["tipo"]["enum"][0], t.nombre());
    }
}

/// Retocar cambia UNO y deja los demas donde estaban.
#[test]
fn retocar_cambia_un_elemento_y_no_toca_los_otros() {
    let (es, _) = Escena::leer_tolerante(
        r##"{"titulo":"t","fondo":"#000000","frente":"#ffffff","elementos":[
            {"tipo":"rect","x":0,"y":0,"ancho":10,"alto":10},
            {"tipo":"boton","x":20,"y":20,"ancho":40,"alto":20,"texto":"7"},
            {"tipo":"texto","x":5,"y":90,"texto":"hola"}],"ancho":200,"alto":120}"##,
    )
    .expect("no se leyo");
    let mut nuevo = es.elementos[1].clone();
    nuevo.ancho = 90.0;
    let (otra, _) = es.retocada(1, nuevo).expect("no se pudo retocar");
    assert_eq!(otra.elementos.len(), 3);
    assert_eq!(otra.elementos[1].ancho, 90.0);
    assert_eq!(otra.elementos[0], es.elementos[0]);
    assert_eq!(otra.elementos[2], es.elementos[2]);
    // Un sitio que no existe no retoca nada, y lo dice.
    assert!(es.retocada(9, es.elementos[0].clone()).is_err());
}

/// **Y lo que sale se revisa**: un elemento bueno puede dejar una escena que no
/// lo es, y entonces quien llama se queda con la que estaba en pantalla.
#[test]
fn un_retoque_que_rompe_la_escena_se_rechaza() {
    let (es, _) = Escena::leer_tolerante(
        r##"{"titulo":"t","fondo":"#000000","frente":"#ffffff","elementos":[
            {"tipo":"campo","x":0,"y":0,"ancho":80,"alto":20,"nombre":"p","texto":""},
            {"tipo":"boton","x":0,"y":30,"ancho":40,"alto":20,"texto":"7","accion":"escribe","destino":"p","valor":"7"}],
            "ancho":200,"alto":120}"##,
    )
    .expect("no se leyo");
    // El campo que la tecla usa, convertido en un dibujo sin nombre: la tecla
    // se queda apuntando a nada.
    let mut sin_nombre = es.elementos[0].clone();
    sin_nombre.tipo = "rect".into();
    sin_nombre.nombre = String::new();
    let r = es.retocada(0, sin_nombre);
    // O lo arregla el saneado, o se rechaza; lo que no puede es salir una
    // escena con una tecla que apunta a un campo que ya no esta.
    if let Ok((otra, _)) = r {
        for el in &otra.elementos {
            if let Some(d) = el.accion().map(|_| el.destino.clone()) {
                assert!(
                    d.is_empty() || otra.elementos.iter().any(|c| c.es_campo() && c.nombre == d),
                    "quedo una tecla apuntando a «{d}»"
                );
            }
        }
    }
}

/// **Un lienzo más grande que el dibujo es MARGEN, y no se le quita.**
///
/// Lo vio Moebius el 28-dic, dos veces en la misma foto: pidió «hazla un poco
/// más grande», el modelo subió el lienzo y Helios se lo bajó porque lo
/// dibujado medía menos; y al fallar una zona de un plano, el lienzo se encogió
/// a lo que quedaba y la revisión recompuso dentro de esa ventana diminuta.
///
/// Crecer, siempre que haga falta: una escena que no cabe se ve cortada.
/// Encoger, sólo cuando sobra tanto que es un error de medida.
#[test]
fn el_lienzo_crece_si_hace_falta_pero_no_le_quita_el_margen() {
    let con = |ancho: u32, alto: u32| {
        let mut es = minima();
        es.ancho = ancho;
        es.alto = alto;
        es.elementos = vec![Elemento {
            tipo: "rect".into(),
            x: 10.0,
            y: 10.0,
            ancho: 200.0,
            alto: 100.0,
            alfa: 1.0,
            ..Default::default()
        }];
        es.sanear();
        (es.ancho, es.alto)
    };
    // Lo dibujado llega a 210x110, y el lienzo deja al otro lado el mismo
    // margen que hay a la izquierda y arriba: 220x120. Un lienzo menor crece.
    assert_eq!(con(64, 64), (220, 120));
    // Y uno con margen se queda como está: eso lo eligió quien compuso.
    assert_eq!(con(260, 140), (260, 140));
    // Pero un lienzo que es más del doble de lo dibujado no es margen, es una
    // medida equivocada, y ésa sí se corrige.
    assert_eq!(con(900, 600), (220, 120));
}

/// **Un `juego` NOMBRA el juego y las reglas las trae Helios**, como una serie
/// nombra una medida: el `enum` del esquema es lo que impide que invente uno.
///
/// Y lo que se gana con eso: su nombre es el hueco del marcador, un «borra»
/// apuntado a el es «otra partida», y ninguna de las dos cosas se la lleva
/// `sanear` por delante.
#[test]
fn un_juego_nombra_su_juego_y_su_nombre_es_el_marcador() {
    let json = r##"{"titulo":"j","fondo":"#000000","frente":"#ffffff","elementos":[
        {"tipo":"juego","x":10,"y":40,"ancho":180,"alto":180,"nombre":"tablero",
         "juego":"tres-en-raya"},
        {"tipo":"texto","x":10,"y":30,"texto":"turno: {tablero}","tam":16},
        {"tipo":"boton","x":10,"y":230,"ancho":80,"alto":30,"texto":"otra",
         "accion":"borra","destino":"tablero"}
    ],"ancho":200,"alto":280}"##;
    let (es, arreglos) = Escena::leer_tolerante(json).unwrap();
    assert_eq!(es.elementos.len(), 3, "{arreglos:?}");
    // El marcador sigue ahi: sin los nombres de los tableros en la lista de
    // huecos, `sanear` le habria quitado el «{tablero}» al texto y revisar se
    // habria llevado el elemento entero.
    assert_eq!(es.elementos[1].texto, "turno: {tablero}");
    assert_eq!(es.elementos[2].accion(), Some(Accion::Borra));
    assert_eq!(es.elementos[2].destino, "tablero");
    assert_eq!(es.juegos(), vec!["tablero".to_string()]);

    // Un juego que Helios no sabe jugar no se dibuja a medias: se dice cual no
    // es y cuales hay.
    let otro = json.replace(r#""juego":"tres-en-raya""#, r#""juego":"ajedrez""#);
    let e = Escena::leer(&otro).unwrap_err();
    assert!(
        e.contains("knows the rules of") && e.contains("buscaminas"),
        "{e}"
    );

    // Y sin nombre no hay marcador que enseñar ni tecla que pueda reiniciarlo.
    let sin = json.replace(r#""nombre":"tablero","#, "");
    let e = Escena::leer(&sin).unwrap_err();
    assert!(e.contains("needs a «nombre»"), "{e}");
}

/// El esquema le ofrece los juegos que Helios sabe jugar **y ninguno mas**: es
/// un `enum`, o sea que la gramatica no le deja escribir otro.
#[test]
fn el_esquema_ofrece_los_juegos_como_un_enum() {
    let e = esquema_suelto(MAX_ELEMENTOS);
    let formas = e["properties"]["elementos"]["items"]["anyOf"]
        .as_array()
        .unwrap();
    let juego = formas
        .iter()
        .find(|f| f["properties"]["tipo"]["enum"][0] == "juego")
        .expect("el esquema no tiene «juego»");
    let nombres: Vec<&str> = juego["properties"]["juego"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(nombres, vec!["tres-en-raya", "buscaminas"]);
    // «juego» es el ultimo de los obligatorios, detras del nombre: primero que
    // es la caja y como se llama, luego cual es el juego.
    let req: Vec<&str> = juego["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(req.last(), Some(&"juego"));
}

/// **Una `grafica` no puede salir sin su serie ni una `traza` sin su canal**:
/// son dos formas y no una bandera en `grafica` justo para eso, porque el
/// esquema es la gramática y lo que no debe faltar hay que hacerlo imposible.
#[test]
fn una_traza_necesita_su_canal_y_una_grafica_su_serie() {
    let json = r##"{"titulo":"t","fondo":"#000000","frente":"#ffffff","elementos":[
        {"tipo":"campo","x":0,"y":0,"ancho":200,"alto":40,"nombre":"n","texto":"1 2 3",
         "canal":"numeros"},
        {"tipo":"traza","x":0,"y":50,"ancho":200,"alto":100,"canal":"numeros"}
    ],"ancho":200,"alto":160}"##;
    let (es, _) = Escena::leer_tolerante(json).unwrap();
    assert_eq!(es.elementos.len(), 2);
    assert_eq!(es.elementos[1].canal, "numeros");

    // Sin canal, una traza no escucha nada y no se dibuja: se dice y se cae.
    let sin = json.replace(
        r#","canal":"numeros"}
    ]"#,
        "}\n    ]",
    );
    let e = Escena::leer(&sin).unwrap_err();
    assert!(e.contains("needs a «canal»"), "{e}");

    // Y el canal de un campo tiene que ser un nombre, que es lo que va a ser
    // un fichero: `///` no nombra nada.
    let malo = json.replace(r#""canal":"numeros"},"#, r#""canal":"///"},"#);
    let e = Escena::leer(&malo).unwrap_err();
    assert!(e.contains("is not a name"), "{e}");

    // En el esquema, «canal» va el último de los obligatorios de una traza:
    // primero la caja, luego lo que enseña.
    let esq = esquema_suelto(MAX_ELEMENTOS);
    let formas = esq["properties"]["elementos"]["items"]["anyOf"]
        .as_array()
        .unwrap();
    let traza = formas
        .iter()
        .find(|f| f["properties"]["tipo"]["enum"][0] == "traza")
        .expect("el esquema no tiene «traza»");
    let req: Vec<&str> = traza["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(req, vec!["tipo", "x", "y", "ancho", "alto", "canal"]);
}

/// **Lo que `sanear` deja, `revisar` lo admite.** Cada una de estas era una
/// escena casi buena que se perdia entera, porque lo que una mitad daba por
/// arreglado la otra no lo aceptaba.
#[test]
fn una_escena_saneada_siempre_se_admite() {
    let campo = |n: &str| {
        format!(
            r##"{{"tipo":"campo","x":0,"y":0,"ancho":200,"alto":40,"nombre":"{n}","texto":"0"}}"##
        )
    };
    let tecla = |a: &str, d: &str, extra: &str| {
        format!(
            r##"{{"tipo":"boton","x":0,"y":60,"ancho":40,"alto":40,"texto":"k","accion":"{a}","destino":"{d}","valor":"1"{extra}}}"##
        )
    };
    let juego = r##"{"tipo":"juego","x":0,"y":100,"ancho":90,"alto":90,"nombre":"m","juego":"buscaminas"}"##;
    let escena = |els: &[String], ancho: u32| {
        format!(
            r##"{{"titulo":"t","fondo":"#000000","frente":"#ffffff","elementos":[{}],"ancho":{ancho},"alto":300}}"##,
            els.join(",")
        )
    };
    let lee = |els: &[String]| Escena::leer_tolerante(&escena(els, 300)).unwrap().0;

    // Una tecla que quiere escribir en un tablero: no se puede, y si hay un
    // campo, es a el.
    let es = lee(&[campo("p"), juego.into(), tecla("escribe", "m", "")]);
    assert_eq!(es.elementos[2].destino, "p");
    // Un «borra» sin campos en la escena es «otra partida».
    let es = lee(&[juego.into(), tecla("borra", "x", "")]);
    assert_eq!(es.elementos[1].destino, "m");
    // Una pantalla que no se puede dibujar se cae, y sus teclas con ella pero
    // no la escena: quedan apuntando al campo que si hay.
    let mala = campo("mala").replace(r#""ancho":200"#, r#""ancho":0"#);
    let es = lee(&[mala.clone(), campo("p"), tecla("escribe", "mala", "")]);
    assert_eq!(es.elementos.len(), 2);
    assert_eq!(es.elementos[1].destino, "p");
    // Y un rotulo que la enseñaba se queda sin su hueco, no fuera.
    let rotulo = r##"{"tipo":"texto","x":0,"y":20,"tam":12,"texto":"Total {mala}"}"##.to_string();
    let es = lee(&[mala, campo("p"), rotulo]);
    assert_eq!(es.elementos[1].texto, "Total ");
    // Un hueco inventado dentro de la pantalla no se la lleva.
    let hueco = campo("p").replace(r#""texto":"0""#, r#""texto":"{nada}""#);
    let es = lee(&[hueco, tecla("escribe", "p", "")]);
    assert_eq!(es.elementos.len(), 2);
    // Dos cosas con el mismo nombre: la segunda cambia, y no por uno cogido.
    let es = lee(&[campo("p"), campo("p"), campo("p-2")]);
    let nombres: Vec<_> = es.elementos.iter().map(|e| e.nombre.as_str()).collect();
    assert_eq!(nombres, ["p", "p-3", "p-2"]);
    // Espacios alrededor de un nombre.
    let es = lee(&[campo(" p "), tecla("escribe", "p", "")]);
    assert_eq!(es.elementos[1].destino, "p");
    assert_eq!(es.elementos[0].nombre, "p");
    // Un lienzo fuera de lo posible, tambien cuando no hay nada que medir mal.
    let ancha = campo("p").replace(r#""ancho":200"#, r#""ancho":4000"#);
    let (es, _) = Escena::leer_tolerante(&escena(&[ancha], 5000)).unwrap();
    assert!(es.ancho <= MAX_LADO);
}

/// Un «texto» que no dice su tamaño se dibuja a uno, y el lienzo lo cuenta.
#[test]
fn un_texto_sin_tamaño_tambien_ocupa() {
    let el = Elemento {
        tipo: "texto".into(),
        y: 20.0,
        texto: "hola".into(),
        ..Default::default()
    };
    let (_, y0, x1, _) = el.caja().unwrap();
    assert_eq!(y0, 20.0 - TAM);
    assert!(x1 > 4.0 * 0.5 * TAM);
}

/// Un hueco de maximo o de minimo tambien se mueve solo.
#[test]
fn un_medidor_que_solo_enseña_el_maximo_esta_vivo() {
    assert!(texto_con_medidas("{fps_max}"));
    assert!(texto_con_medidas("a {cpu_min} b"));
    assert!(!texto_con_medidas("{pantalla}"));
}

/// **Cambiar lo señalado no puede romper lo demas.** El modelo ve un elemento
/// suelto y le traduce el nombre; las teclas que le escribian se quedaban
/// mudas y eso se daba por bueno.
#[test]
fn un_retoque_conserva_el_nombre_y_no_rompe_a_los_demas() {
    let (es, _) = Escena::leer_tolerante(
        r##"{"titulo":"t","fondo":"#000000","frente":"#ffffff","elementos":[
        {"tipo":"campo","x":0,"y":0,"ancho":200,"alto":40,"nombre":"p","texto":"0"},
        {"tipo":"campo","x":0,"y":50,"ancho":200,"alto":40,"nombre":"q","texto":"0"},
        {"tipo":"boton","x":0,"y":100,"ancho":40,"alto":40,"texto":"1","accion":"escribe","destino":"p","valor":"1"}],
        "ancho":200,"alto":150}"##,
    )
    .unwrap();
    let mut roja = es.elementos[0].clone();
    roja.nombre = "display".into();
    roja.color = "#ff0000".into();
    let (nueva, _) = es.retocada(0, roja).unwrap();
    assert_eq!(nueva.elementos[0].nombre, "p");
    assert_eq!(nueva.elementos[0].color, "#ff0000");
    // Y si deja de ser una pantalla, las teclas se quedan sin ella: no vale.
    let mut rect = es.elementos[0].clone();
    rect.tipo = "rect".into();
    rect.nombre.clear();
    rect.texto.clear();
    assert!(es.retocada(0, rect).is_err());
}

/// Lo que salio de verdad de un gemma4 el 28-dic: teclas `#444444` sobre
/// `#222222`, bien colocadas y sin que se lea un numero.
#[test]
fn unas_teclas_del_color_del_fondo_se_aclaran_hasta_leerse() {
    let j = r##"{"titulo":"c","fondo":"#222222","frente":"#444444","ancho":300,"alto":200,
      "elementos":[{"tipo":"campo","x":10,"y":10,"ancho":280,"alto":60,"nombre":"p","texto":"0"},
        {"tipo":"boton","x":10,"y":80,"ancho":60,"alto":60,"texto":"1","accion":"escribe","destino":"p","valor":"1"},
        {"tipo":"boton","x":80,"y":80,"ancho":60,"alto":60,"texto":"C","color":"#552222","accion":"borra","destino":"p"},
        {"tipo":"boton","x":150,"y":80,"ancho":60,"alto":60,"texto":"=","color":"#2ecc71","accion":"calcula","destino":"p"}]}"##;
    let (es, dicho) = Escena::leer_tolerante(j).expect("se lee");
    let fondo = color(&es.fondo).unwrap();
    assert_eq!(es.fondo, "#222222", "el fondo lo elige el modelo");
    assert!(contraste(color(&es.frente).unwrap(), fondo) >= CONTRASTE);
    let c = color(&es.elementos[2].color).unwrap();
    assert!(
        contraste(c, fondo) >= CONTRASTE && c.0 > c.1,
        "sigue siendo rojo: {c:?}"
    );
    assert_eq!(
        es.elementos[1].color, "",
        "la que no dice color usa «frente»"
    );
    assert_eq!(es.elementos[3].color, "#2ecc71", "lo que se lee no se toca");
    assert_eq!(dicho.len(), 2, "{dicho:?}");
    // Y sobre un fondo claro se oscurece.
    let (es, _) = Escena::leer_tolerante(
        &j.replace("#222222", "#f0f0f0")
            .replace("#444444", "#dddddd"),
    )
    .expect("se lee");
    assert!(contraste(color(&es.frente).unwrap(), color(&es.fondo).unwrap()) >= CONTRASTE);
    // Saneada una vez, ya no hay nada que decir.
    let mut otra = es.clone();
    assert!(otra.sanear().is_empty());
    assert_eq!(otra, es);
}

/// Una calculadora ENTERA de gemma4, tal cual la compuso el 28-dic: con las
/// teclas de operar puestas a «suma» y tres filas pegadas.
#[test]
fn una_calculadora_de_verdad_sale_con_todas_sus_teclas() {
    let j = r##"{"titulo":"Calculadora","fondo":"#333333","frente":"#FFFFFF","elementos":[
        {"tipo": "campo", "x": 50, "y": 10, "ancho": 300, "alto": 50, "nombre": "pantalla", "texto": "0"},
        {"tipo": "boton", "x": 50, "y": 70, "ancho": 80, "alto": 80, "texto": "1", "radio": 15, "color": "#AAAAAA", "accion": "escribe", "destino": "pantalla", "valor": "1"},
        {"tipo": "boton", "x": 140, "y": 70, "ancho": 80, "alto": 80, "texto": "2", "radio": 15, "color": "#AAAAAA", "accion": "escribe", "destino": "pantalla", "valor": "2"},
        {"tipo": "boton", "x": 230, "y": 70, "ancho": 80, "alto": 80, "texto": "3", "radio": 15, "color": "#AAAAAA", "accion": "escribe", "destino": "pantalla", "valor": "3"},
        {"tipo": "boton", "x": 320, "y": 70, "ancho": 80, "alto": 80, "texto": "+", "radio": 15, "color": "#FF9900", "accion": "suma", "destino": "pantalla", "valor": "+"},
        {"tipo": "boton", "x": 50, "y": 170, "ancho": 80, "alto": 80, "texto": "4", "radio": 15, "color": "#AAAAAA", "accion": "escribe", "destino": "pantalla", "valor": "4"},
        {"tipo": "boton", "x": 140, "y": 170, "ancho": 80, "alto": 80, "texto": "5", "radio": 15, "color": "#AAAAAA", "accion": "escribe", "destino": "pantalla", "valor": "5"},
        {"tipo": "boton", "x": 230, "y": 170, "ancho": 80, "alto": 80, "texto": "6", "radio": 15, "color": "#AAAAAA", "accion": "escribe", "destino": "pantalla", "valor": "6"},
        {"tipo": "boton", "x": 320, "y": 170, "ancho": 80, "alto": 80, "texto": "-", "radio": 15, "color": "#FF9900", "accion": "suma", "destino": "pantalla", "valor": "-"},
        {"tipo": "boton", "x": 50, "y": 250, "ancho": 80, "alto": 80, "texto": "7", "radio": 15, "color": "#AAAAAA", "accion": "escribe", "destino": "pantalla", "valor": "7"},
        {"tipo": "boton", "x": 140, "y": 250, "ancho": 80, "alto": 80, "texto": "8", "radio": 15, "color": "#AAAAAA", "accion": "escribe", "destino": "pantalla", "valor": "8"},
        {"tipo": "boton", "x": 230, "y": 250, "ancho": 80, "alto": 80, "texto": "9", "radio": 15, "color": "#AAAAAA", "accion": "escribe", "destino": "pantalla", "valor": "9"},
        {"tipo": "boton", "x": 320, "y": 250, "ancho": 80, "alto": 80, "texto": "*", "radio": 15, "color": "#FF9900", "accion": "suma", "destino": "pantalla", "valor": "*"},
        {"tipo": "boton", "x": 50, "y": 330, "ancho": 80, "alto": 80, "texto": "C", "radio": 15, "color": "#CC0000", "accion": "borra", "destino": "pantalla", "valor": ""},
        {"tipo": "boton", "x": 140, "y": 330, "ancho": 80, "alto": 80, "texto": "0", "radio": 15, "color": "#AAAAAA", "accion": "escribe", "destino": "pantalla", "valor": "0"},
        {"tipo": "boton", "x": 230, "y": 330, "ancho": 80, "alto": 80, "texto": ".", "radio": 15, "color": "#AAAAAA", "accion": "escribe", "destino": "pantalla", "valor": "."},
        {"tipo": "boton", "x": 320, "y": 330, "ancho": 80, "alto": 80, "texto": "/", "radio": 15, "color": "#FF9900", "accion": "suma", "destino": "pantalla", "valor": "/"},
        {"tipo": "boton", "x": 410, "y": 170, "ancho": 80, "alto": 80, "texto": "=", "radio": 15, "color": "#00AA00", "accion": "calcula", "destino": "pantalla", "valor": ""}
      ],"ancho":480,"alto":450}"##;
    let (es, dicho) = Escena::leer_tolerante(j).expect("se lee");
    let teclas: Vec<&Elemento> = es
        .elementos
        .iter()
        .filter(|e| e.clase() == Some(Tipo::Boton))
        .collect();
    assert_eq!(teclas.len(), 17, "{dicho:?}");
    // Ninguna toca a otra.
    for (i, a) in teclas.iter().enumerate() {
        for b in &teclas[i + 1..] {
            let lejos = |p: f32, q: f32, lado: f32| (p - q).abs() >= lado + 2.0;
            assert!(
                lejos(a.x, b.x, a.ancho) || lejos(a.y, b.y, a.alto),
                "«{}» y «{}» se tocan",
                a.texto,
                b.texto
            );
        }
    }
    // Y opera.
    let mut est = crate::estado::Estado::nueva(&es);
    for t in ["7", "*", "6", "="] {
        let e = es.elementos.iter().find(|e| e.texto == t).unwrap();
        let (x, y) = (e.x + 5.0, e.y + 5.0);
        let cual = crate::estado::pulsado(&es, &est, x, y).expect("hay una tecla");
        est.pulsa(cual);
    }
    assert_eq!(est.valor("pantalla"), Some("42"));
}

/// Un contador sigue contando, y su tecla puede dejarse el «valor».
#[test]
fn una_suma_con_numero_sigue_siendo_una_suma() {
    let j = r##"{"titulo":"c","fondo":"#000000","frente":"#ffffff","ancho":300,"alto":200,
      "elementos":[{"tipo":"campo","x":10,"y":10,"ancho":280,"alto":60,"nombre":"n","texto":"0"},
        {"tipo":"boton","x":10,"y":80,"ancho":60,"alto":60,"texto":"mas","accion":"suma","destino":"n","valor":"1"},
        {"tipo":"boton","x":80,"y":80,"ancho":60,"alto":60,"texto":"-1","accion":"suma","destino":"n"}]}"##;
    let (es, _) = Escena::leer_tolerante(j).expect("se lee");
    let suyas: Vec<(&str, &str)> = es.elementos[1..]
        .iter()
        .map(|e| (e.accion.as_str(), e.valor.as_str()))
        .collect();
    assert_eq!(suyas, [("suma", "1"), ("suma", "-1")]);
}

/// Otra del mismo dia: los signos «sumaban» uno, y el titulo traia una accion
/// vacia y se iba entero. Sin «=» el «+» es de contar y no se toca.
#[test]
fn un_signo_en_una_calculadora_se_escribe_y_el_titulo_se_queda() {
    let j = |fin: &str| {
        format!(
            r##"{{"titulo":"c","fondo":"#000000","frente":"#ffffff","ancho":300,"alto":300,
      "elementos":[{{"tipo":"campo","x":10,"y":40,"ancho":280,"alto":60,"nombre":"n","texto":"0"}},
        {{"tipo":"texto","x":10,"y":10,"tam":20,"texto":"Calculadora","accion":"escribe","destino":"n","valor":""}},
        {{"tipo":"boton","x":10,"y":120,"ancho":60,"alto":60,"texto":"/","accion":"suma","destino":"n","valor":"1"}},
        {{"tipo":"boton","x":80,"y":120,"ancho":60,"alto":60,"texto":"=","accion":"{fin}","destino":"n"}}]}}"##
        )
    };
    let (es, dicho) = Escena::leer_tolerante(&j("calcula")).expect("se lee");
    assert_eq!(es.elementos.len(), 4, "{dicho:?}");
    assert_eq!(es.elementos[1].texto, "Calculadora");
    assert_eq!(es.elementos[1].accion, "");
    assert_eq!(es.elementos[1].y, 20.0, "ni sale cortado por arriba");
    let barra = &es.elementos[2];
    assert_eq!(
        (barra.accion.as_str(), barra.valor.as_str()),
        ("escribe", "/")
    );

    let (es, _) = Escena::leer_tolerante(&j("borra")).expect("se lee");
    assert_eq!(es.elementos[2].accion, "suma");
}

/// La que siguio dibujando teclas que ya estaban, y la de los dos «+».
#[test]
fn una_tecla_repetida_sobra_o_es_el_signo_que_falta() {
    let con = |rotulos: &[&str]| {
        let teclas: Vec<String> = rotulos
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let (accion, valor) = match *t {
                    "=" => ("calcula", ""),
                    "C" => ("borra", ""),
                    v => ("escribe", v),
                };
                let x = 10 + 60 * (i % 4);
                let y = 80 + 60 * (i / 4);
                format!(
                    r##"{{"tipo":"boton","x":{x},"y":{y},"ancho":50,"alto":50,"texto":"{t}","color":"#ffaa00","accion":"{accion}","destino":"n","valor":"{valor}"}}"##
                )
            })
            .collect();
        let j = format!(
            r##"{{"titulo":"c","fondo":"#000000","frente":"#ffffff","ancho":300,"alto":400,"elementos":[
            {{"tipo":"campo","x":10,"y":10,"ancho":230,"alto":60,"nombre":"n","texto":"0"}},{}]}}"##,
            teclas.join(",")
        );
        let (es, _) = Escena::leer_tolerante(&j).expect("se lee");
        es.elementos[1..]
            .iter()
            .map(|e| format!("{}{}", e.texto, e.valor))
            .collect::<Vec<_>>()
            .join(" ")
    };
    assert_eq!(
        con(&["1", "+", "-", "/", "*", "=", "C", "+", "1", "=", "×", "C"]),
        "11 ++ -- // ** = C"
    );
    assert_eq!(con(&["1", "+", "-", "+", "=", "/"]), "11 ++ -- ** = //");
    // Donde no se calcula nada, la segunda sobra y ya esta.
    assert_eq!(con(&["1", "+", "+"]), "11 ++");
}

/// La revision que cambio el «*» por un «.»: mover, pintar o rotular de otra
/// forma vale; dejar de hacer algo, no.
#[test]
fn se_nota_la_tecla_que_una_revision_ha_quitado() {
    let j = |texto: &str, valor: &str| {
        format!(
            r##"{{"titulo":"c","fondo":"#000000","frente":"#ffffff","ancho":300,"alto":300,
      "elementos":[{{"tipo":"campo","x":10,"y":10,"ancho":280,"alto":60,"nombre":"n","texto":"0"}},
        {{"tipo":"boton","x":10,"y":80,"ancho":60,"alto":60,"texto":"{texto}","color":"#ffaa00","accion":"escribe","destino":"n","valor":"{valor}"}}]}}"##
        )
    };
    let leida = |t, v| Escena::leer_tolerante(&j(t, v)).expect("se lee").0;
    let antes = leida("*", "*");
    assert!(antes.tecla_que_falta_en(&leida("×", "×")).is_none());
    let falta = antes.tecla_que_falta_en(&leida(".", ".")).expect("falta");
    assert_eq!(falta.texto, "*");
}

/// En corto es la misma escena, y mas corta.
#[test]
fn una_escena_en_corto_se_lee_igual() {
    let (es, _) = Escena::leer_tolerante(
        r##"{"titulo":"c","fondo":"#000000","frente":"#ffffff","ancho":300,"alto":300,
      "elementos":[{"tipo":"rect","x":0,"y":0,"ancho":200,"alto":200,"alfa":0.5},
        {"tipo":"boton","x":10,"y":80,"ancho":60,"alto":60,"texto":"1","color":"#ffaa00"}]}"##,
    )
    .expect("se lee");
    let corto = es.en_corto().expect("se escribe");
    assert_eq!(serde_json::from_str::<Escena>(&corto).unwrap(), es);
    assert!(!corto.contains("grosor"), "{corto}");
    assert!(corto.len() * 2 < serde_json::to_string(&es).unwrap().len());
}

/// Los tipos que se pueden escribir en esta lista de la gramatica.
fn tipos_de(lista: &serde_json::Value) -> Vec<String> {
    lista["items"]["anyOf"]
        .as_array()
        .expect("una lista de formas")
        .iter()
        .map(|f| f["properties"]["tipo"]["enum"][0].as_str().unwrap().into())
        .collect()
}

/// **Un control no se puede escribir con coordenadas**: arriba del todo hay
/// cajas o hay dibujo, y las teclas solo existen dentro de una caja, donde la
/// gramatica no tiene ni «x» ni «y» que ofrecer.
#[test]
fn la_gramatica_solo_deja_los_controles_dentro_de_una_caja() {
    let e = esquema_de(40);
    let vias = e["properties"]["elementos"]["anyOf"].as_array().unwrap();
    let arriba = [&crate::cajas::CAJAS[..], &[crate::cajas::PESTANAS]].concat();
    assert_eq!(tipos_de(&vias[0]), arriba);
    assert!(!tipos_de(&vias[1])
        .iter()
        .any(|t| t == "boton" || t == "campo"));

    let mut lista = &vias[0];
    for hondo in 0..crate::cajas::HONDO {
        let cajas = lista["items"]["anyOf"].as_array().unwrap();
        let columna = cajas
            .iter()
            .find(|f| f["properties"]["tipo"]["enum"][0] == "columna")
            .unwrap_or_else(|| panic!("nivel {hondo}"));
        let hijos = &columna["properties"]["hijos"];
        let boton = hijos["items"]["anyOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["properties"]["tipo"]["enum"][0] == "boton")
            .expect("un boton");
        let suyo = boton["properties"].as_object().unwrap();
        assert!(!suyo.contains_key("x") && suyo.contains_key("accion"));
        lista = hijos;
    }
    // Y se acaba: en la mas honda ya no caben mas cajas.
    assert!(!tipos_de(lista).iter().any(|t| t == "columna"));
}

/// Todo lo que la gramatica deja escribir se puede leer y colocar.
#[test]
fn cada_hoja_y_cada_caja_se_leen_con_todos_sus_campos() {
    let valor = |c: &str| match c {
        "texto" | "nombre" | "destino" | "valor" => serde_json::json!("n"),
        "accion" => serde_json::json!("borra"),
        "color" => serde_json::json!("#ff8800"),
        "serie" => serde_json::json!("cpu"),
        "juego" => serde_json::json!("buscaminas"),
        "de" => serde_json::json!("notas.txt"),
        "canal" => serde_json::json!("c"),
        "alfa" => serde_json::json!(1),
        "columnas" | "ocupa" => serde_json::json!(2),
        "minimo" | "desde" | "abajo" => serde_json::json!(1),
        "formula" | "formula_x" | "formula_y" => serde_json::json!("t"),
        "camino" => serde_json::json!("M0 0L9 9"),
        _ => serde_json::json!(20),
    };
    for t in crate::cajas::HOJAS {
        let (no, si) = campos_de_hoja(t);
        let mut el = serde_json::json!({ "tipo": t.nombre() });
        for c in no.iter().chain(&si) {
            el[*c] = valor(c);
        }
        // Que tenga nombre propio, y un campo al que apuntar.
        el["nombre"] = serde_json::json!(t.nombre());
        if t == Tipo::Boton {
            el.as_object_mut().unwrap().remove("nombre");
        }
        for caja in &crate::cajas::CAJAS[..3] {
            let mut c = serde_json::json!({ "tipo": caja, "hijos": [el.clone()] });
            for k in [campos_de_caja(caja).0, campos_de_caja(caja).1].concat() {
                c[k] = valor(k);
            }
            let j = serde_json::json!({
                "titulo": "t", "fondo": "#000000", "frente": "#ffffff", "ancho": 300, "alto": 300,
                "elementos": [c, {"tipo":"fila","hijos":[{"tipo":"campo","nombre":"n","texto":""}]}]
            });
            let (es, dicho) = Escena::leer_tolerante(&j.to_string())
                .unwrap_or_else(|e| panic!("{} en {caja}: {e}", t.nombre()));
            // La tarjeta de la caja con su filo, la hoja y el campo.
            assert_eq!(es.elementos.len(), 4, "{} en {caja}: {dicho:?}", t.nombre());
        }
    }
}

/// El valor de un deslizador es un numero, y el modelo lo escribe sin comillas.
#[test]
fn un_valor_se_puede_escribir_como_numero() {
    let valor = |t: &str| {
        let hoja = hojas_de_caja()
            .into_iter()
            .find(|f| f["properties"]["tipo"]["enum"][0] == t)
            .expect(t);
        hoja["properties"]["valor"].clone()
    };
    assert_eq!(valor("deslizador")["type"], "number");
    assert_eq!(
        valor("interruptor")["enum"],
        serde_json::json!(["si", "no"])
    );
    let (es, _) = Escena::leer_tolerante(
        r##"{"titulo":"t","fondo":"#000000","frente":"#ffffff","elementos":[{"tipo":"columna","hijos":[
        {"tipo":"deslizador","nombre":"a","minimo":-5,"maximo":5,"valor":2},
        {"tipo":"campo","nombre":"n","texto":"0"},
        {"tipo":"boton","texto":"7","radio":4,"color":"#38e1ff","accion":"escribe","destino":"n","valor":7}
        ]}],"ancho":300,"alto":200}"##,
    )
    .expect("se lee");
    assert_eq!(es.elementos[0].inicio(), "2");
    assert_eq!(es.elementos[2].valor, "7");
}
