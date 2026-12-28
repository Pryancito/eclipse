//! El reparto en zonas y la vuelta: juntarlas.

use super::*;

fn zona(nombre: &str, x: f32, y: f32, ancho: f32, alto: f32) -> Zona {
    Zona {
        nombre: nombre.into(),
        x,
        y,
        ancho,
        alto,
        que: "lo que sea".into(),
        formas: 1,
    }
}

/// Una zona se compone **en coordenadas propias, desde (0, 0)**, y es Helios
/// quien la lleva a su esquina: un modelo que dibuja un teclado no tiene que
/// acordarse de que empieza en (520, 360).
#[test]
fn lo_de_cada_zona_se_mueve_a_la_esquina_de_su_zona() {
    let plano = Plano {
        titulo: "calc".into(),
        fondo: "#101010".into(),
        frente: "#eeeeee".into(),
        zonas: vec![
            zona("pantalla", 0.0, 0.0, 200.0, 60.0),
            zona("teclas", 20.0, 80.0, 200.0, 200.0),
        ],
        ancho: 240,
        alto: 300,
    };
    let una = r##"{"titulo":"x","fondo":"#000000","frente":"#ffffff","ancho":200,"alto":60,
      "elementos":[{"tipo":"campo","x":4,"y":4,"ancho":190,"alto":50,"nombre":"p","texto":""}]}"##;
    let otra = r##"{"titulo":"y","fondo":"#000000","frente":"#ffffff","ancho":200,"alto":200,
      "elementos":[{"tipo":"boton","x":0,"y":0,"ancho":40,"alto":40,"texto":"7","accion":"escribe","destino":"p","valor":"7"},
                   {"tipo":"linea","x":0,"y":50,"x2":100,"y2":50,"grosor":2}]}"##;
    let (a, _) = Escena::leer_tolerante(una).expect("zona 1");
    let (b, _) = Escena::leer_tolerante(otra).expect("zona 2");
    let (es, dicho) = junta(&plano, &[Some(a), Some(b)]);
    assert!(dicho.is_empty(), "{dicho:?}");
    assert_eq!(es.elementos.len(), 3);
    // La primera zona esta en el origen: su campo no se mueve.
    assert_eq!((es.elementos[0].x, es.elementos[0].y), (4.0, 4.0));
    // La segunda se va entera a (20, 80).
    assert_eq!((es.elementos[1].x, es.elementos[1].y), (20.0, 80.0));
    // Y la linea mueve SUS DOS PUNTAS, o se estiraria en vez de moverse.
    let l = &es.elementos[2];
    assert_eq!((l.x, l.y), (20.0, 130.0));
    assert_eq!((l.x2, l.y2), (120.0, 130.0));
    // El grosor es una medida, no un sitio.
    assert_eq!(l.grosor, 2.0);
    // Y la tecla sigue apuntando al campo de la otra zona: juntar no rompe lo
    // que hace funcionar la escena.
    assert_eq!(es.elementos[1].destino, "p");
    assert_eq!(es.titulo, "calc");
}

/// Una zona que no se pudo componer deja su hueco y se dice: **media escena es
/// mejor que ninguna**, y lo que falta se ve.
#[test]
fn una_zona_que_fallo_deja_su_hueco_y_se_dice() {
    let plano = Plano {
        titulo: "x".into(),
        zonas: vec![
            zona("arriba", 0.0, 0.0, 100.0, 100.0),
            zona("abajo", 0.0, 100.0, 100.0, 100.0),
        ],
        ancho: 100,
        alto: 200,
        ..Plano::default()
    };
    let buena = r##"{"titulo":"x","fondo":"#000000","frente":"#ffffff","ancho":100,"alto":100,
      "elementos":[{"tipo":"rect","x":0,"y":0,"ancho":50,"alto":50}]}"##;
    let (b, _) = Escena::leer_tolerante(buena).expect("zona buena");
    let (es, dicho) = junta(&plano, &[Some(b), None]);
    assert_eq!(es.elementos.len(), 1);
    assert_eq!(dicho.len(), 1);
    assert!(dicho[0].contains("abajo"), "{dicho:?}");
}

/// El plano se sanea antes de usarse: una zona que no mide nada no es una zona,
/// y un lienzo que no cubre lo que hay esconderia parte del diseño.
#[test]
fn un_plano_se_sanea_antes_de_repartir_el_trabajo() {
    let json = r##"{"titulo":"","fondo":"#101010","frente":"#eeeeee",
      "zonas":[{"nombre":"","x":0,"y":0,"ancho":300,"alto":100,"que":"la pantalla"},
               {"nombre":"nada","x":0,"y":0,"ancho":2,"alto":2,"que":"nada"},
               {"nombre":"teclas","x":-50,"y":120,"ancho":300,"alto":400,"que":"las teclas"}],
      "ancho":64,"alto":64}"##;
    let (p, dicho) = Plano::leer_tolerante(json).expect("no se lee");
    // La zona de 2x2 se va, y se dice.
    assert_eq!(p.zonas.len(), 2);
    assert!(dicho.iter().any(|d| d.contains("too small")), "{dicho:?}");
    // Una zona sin nombre recibe uno: el avance dice en cual va.
    assert!(!p.zonas[0].nombre.trim().is_empty());
    // Nada empieza en negativo, que seria fuera del lienzo por arriba.
    assert_eq!(p.zonas[1].x, 0.0);
    // Y el lienzo cubre lo que hay: el plano decia 64x64 con zonas de 520 de
    // alto, que habria escondido las teclas.
    assert!(p.ancho >= 300 && p.alto >= 520, "{}x{}", p.ancho, p.alto);

    // Un plano sin zonas no es un plano.
    assert!(Plano::leer_tolerante(r#"{"titulo":"x","zonas":[],"ancho":100,"alto":100}"#).is_err());
}

/// El esquema del plano es su gramatica, con las mismas reglas que el de la
/// escena: el tamaño del lienzo va DETRAS de las zonas, porque es lo que
/// ocupan.
#[test]
fn el_esquema_del_plano_pide_el_tamaño_detras_de_las_zonas() {
    let e = esquema(8);
    let claves: Vec<&str> = e["properties"]
        .as_object()
        .expect("sin properties")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        claves,
        vec!["titulo", "fondo", "frente", "zonas", "ancho", "alto"]
    );
    assert_eq!(e["properties"]["zonas"]["maxItems"], 8);
    assert_eq!(esquema(100)["properties"]["zonas"]["maxItems"], MAX_ZONAS);
    // Y lo que sale del esquema se lee como un plano: si no, el modelo
    // compondria algo que Helios no entiende.
    let json = r##"{"titulo":"t","fondo":"#101010","frente":"#eeeeee",
      "zonas":[{"nombre":"a","x":0,"y":0,"ancho":100,"alto":100,"que":"algo"}],
      "ancho":100,"alto":100}"##;
    let (p, _) = Plano::leer_tolerante(json).expect("lo que el esquema permite no se lee");
    assert_eq!(p.zonas[0].que, "algo");
}

/// **El techo de la escena tiene que dar para la SUMA de las zonas.** Doce
/// zonas de noventa y cinco elementos son mil ciento cuarenta, y con el tope
/// de 256 que valia para una generacion suelta, `sanear` se habria quedado con
/// el primer cuarto del diseño diciendolo en una linea del log: justo lo
/// contrario de lo que se pedia al partirlo en zonas.
#[test]
fn una_escena_juntada_de_muchas_zonas_cabe_entera() {
    let lleno = |n: usize| crate::escena::Escena {
        titulo: "z".into(),
        fondo: "#101010".into(),
        frente: "#e8e8e8".into(),
        elementos: (0..n)
            .map(|i| {
                serde_json::from_value(serde_json::json!({
                    "tipo": "rect", "x": 0, "y": i as f32, "ancho": 10, "alto": 1
                }))
                .expect("un rect se lee")
            })
            .collect(),
        ancho: 100,
        alto: 100,
    };
    let zonas: Vec<Zona> = (0..8)
        .map(|i| Zona {
            nombre: format!("z{i}"),
            x: 0.0,
            y: i as f32 * 100.0,
            ancho: 100.0,
            alto: 100.0,
            que: "algo".into(),
            formas: 100,
        })
        .collect();
    let plano = Plano {
        titulo: "muchas partes".into(),
        fondo: "#101010".into(),
        frente: "#e8e8e8".into(),
        zonas,
        ancho: 100,
        alto: 800,
    };
    let partes: Vec<Option<crate::escena::Escena>> = (0..8).map(|_| Some(lleno(95))).collect();
    let (mut es, _) = junta(&plano, &partes);
    assert_eq!(es.elementos.len(), 760);
    let arreglos = es.sanear();
    assert!(
        es.elementos.len() == 760,
        "se perdieron {} elementos: {arreglos:?}",
        760 - es.elementos.len()
    );
    es.revisar().expect("una escena de ocho zonas no se admite");
}

/// **Lo que se manda mientras crece se puede pintar.**
///
/// Cada zona que entra viaja con la escena de hasta ahora (`Respuesta::
/// Creciendo`), que es este mismo `junta` con las que faltan todavia a `None`.
/// Si una escena a medias no fuera dibujable, verla crecer seria ver fallos.
#[test]
fn la_escena_de_hasta_ahora_es_dibujable_desde_la_primera_zona() {
    let plano = Plano {
        titulo: "panel".into(),
        fondo: "#101010".into(),
        frente: "#e0e0e0".into(),
        zonas: vec![
            zona("arriba", 0.0, 0.0, 300.0, 100.0),
            zona("medio", 0.0, 110.0, 300.0, 100.0),
            zona("abajo", 0.0, 220.0, 300.0, 100.0),
        ],
        ancho: 300,
        alto: 320,
    };
    let una = |texto: &str| Escena {
        titulo: "z".into(),
        ancho: 300,
        alto: 100,
        fondo: "#101010".into(),
        frente: "#e0e0e0".into(),
        elementos: vec![Elemento {
            tipo: "texto".into(),
            x: 10.0,
            y: 40.0,
            tam: 20.0,
            texto: texto.into(),
            alfa: 1.0,
            ..Default::default()
        }],
    };
    // Una sola zona hecha y las otras dos por venir: eso es lo que sale por el
    // socket en cuanto la primera entra.
    for hechas in 1..=3 {
        let partes: Vec<Option<Escena>> = (0..3)
            .map(|i| (i < hechas).then(|| una(&format!("zona {i}"))))
            .collect();
        let (mut es, _) = junta(&plano, &partes);
        es.sanear();
        es.revisar()
            .unwrap_or_else(|e| panic!("con {hechas} zona(s) no se puede pintar: {e}"));
        assert_eq!(es.elementos.len(), hechas, "una por zona hecha");
    }
}

/// **La calculadora partida en pantalla y teclado, que es el caso de siempre.**
///
/// Las teclas apuntan a un campo que esta en la zona de al lado. Saneando cada
/// zona por su cuenta perdian la accion antes de juntarse, y la escena que se
/// veia, y se cacheaba, estaba muerta.
#[test]
fn las_teclas_de_una_zona_alcanzan_la_pantalla_de_otra() {
    let plano = Plano {
        titulo: "calc".into(),
        fondo: "#101010".into(),
        frente: "#e0e0e0".into(),
        zonas: vec![
            zona("pantalla", 0.0, 0.0, 300.0, 100.0),
            zona("teclas", 0.0, 100.0, 300.0, 100.0),
            zona("otra", 0.0, 200.0, 300.0, 100.0),
        ],
        ancho: 300,
        alto: 300,
    };
    let cruda = |els: &str| -> Option<Escena> {
        serde_json::from_str(&format!(
            r##"{{"titulo":"z","fondo":"#101010","frente":"#e0e0e0","elementos":[{els}],"ancho":300,"alto":100}}"##
        ))
        .ok()
    };
    let campo =
        r##"{"tipo":"campo","x":0,"y":0,"ancho":300,"alto":40,"nombre":"display","texto":"0"}"##;
    let tecla = r##"{"tipo":"boton","x":0,"y":50,"ancho":40,"alto":40,"texto":"7","accion":"escribe","destino":"display","valor":"7"}"##;
    let partes = vec![
        cruda(campo),
        cruda(tecla),
        // Y una tercera que ha llamado igual a otra cosa suya.
        cruda(&format!("{campo},{tecla}")),
    ];
    let (mut es, _) = junta(&plano, &partes);
    es.sanear();
    es.revisar().unwrap();
    assert_eq!(es.elementos.len(), 4);
    assert_eq!(es.elementos[1].accion, "escribe");
    assert_eq!(es.elementos[1].destino, "display");
    assert_eq!(es.elementos[2].nombre, "display-2");
    assert_eq!(es.elementos[3].destino, "display-2");
}

/// **Se reparte lo que no cabe, no lo que tiene partes.** Una calculadora
/// partida en pantalla y teclado sale con las dos sin alinear, porque cada una
/// se dibuja sin ver la otra.
#[test]
fn solo_se_reparte_lo_que_no_cabe_de_una_vez() {
    let mut p = Plano {
        zonas: vec![
            zona("pantalla", 0.0, 0.0, 300.0, 100.0),
            zona("teclado", 0.0, 100.0, 300.0, 400.0),
        ],
        ..Default::default()
    };
    (p.zonas[0].formas, p.zonas[1].formas) = (2, 60);
    assert_eq!(p.formas(), 62);
    assert!(!p.se_reparte(90), "pantalla y teclas se componen juntas");
    // El editor de fotos que planeo gemma4: 1, 10, 1 y 15 formas.
    p.zonas = [1, 10, 1, 15]
        .map(|formas| Zona {
            formas,
            ..zona("z", 0.0, 0.0, 100.0, 100.0)
        })
        .into();
    assert!(p.se_reparte(90), "cuatro partes con lo suyo, si");
    // Y cuatro partes de nada, no: son cuatro rotulos.
    p.zonas.iter_mut().for_each(|z| z.formas = 1);
    assert!(!p.se_reparte(90));
}

/// La cuenta sale de lo que va dentro, asi que se escribe detras de decirlo.
#[test]
fn las_formas_de_una_zona_se_cuentan_despues_de_decir_que_lleva() {
    let e = esquema(8);
    let z = &e["properties"]["zonas"]["items"];
    let orden: Vec<&String> = z["properties"].as_object().unwrap().keys().collect();
    assert_eq!(orden.last().unwrap().as_str(), "formas");
    assert!(z["required"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "formas"));
}
