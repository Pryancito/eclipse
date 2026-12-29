use super::*;
use crate::escena::Escena;

const CORAZON: &str =
    "M 100 180 C 20 120 20 40 70 40 C 90 40 100 60 100 60 C 100 60 110 40 130 40 C 180 40 180 120 100 180 Z";

fn escena(elementos: serde_json::Value) -> Escena {
    let j = serde_json::json!({
        "titulo": "t", "fondo": "#060b14", "frente": "#d6e6f5",
        "elementos": elementos, "ancho": 300, "alto": 300
    });
    Escena::leer_tolerante(&j.to_string()).expect("se lee").0
}

/// En un dibujo, las coordenadas del camino son las de la escena, como en SVG.
#[test]
fn un_trazo_suelto_se_queda_donde_dice_su_camino() {
    let es = escena(serde_json::json!([
        { "tipo": "trazo", "camino": CORAZON, "grosor": 0, "color": "#ff3355" }
    ]));
    let el = &es.elementos[0];
    assert!((el.y - 40.0).abs() < 0.5 && (el.y + el.alto - 180.0).abs() < 0.5);
    let v = puntos(&el.camino, (el.x, el.y, el.x + el.ancho, el.y + el.alto));
    assert_eq!(v.len(), 1);
    assert!(v[0].1, "se cierra");
    assert!((v[0].0[0].0 - 100.0).abs() < 0.1 && (v[0].0[0].1 - 180.0).abs() < 0.1);
}

/// Y entre las cosas de una ventana llena su hueco, venga en 24x24 o en 1000.
#[test]
fn un_trazo_en_una_caja_llena_la_suya() {
    let es = escena(serde_json::json!([{ "tipo": "columna", "hijos": [
        { "tipo": "trazo", "camino": "M0 0L24 0L24 24L0 24Z", "grosor": 2, "color": "#38e1ff" }
    ]}]));
    let el = &es.elementos[0];
    assert!(
        el.ancho >= 120.0 && el.alto >= 120.0,
        "{} {}",
        el.ancho,
        el.alto
    );
    let v = puntos(&el.camino, (0.0, 0.0, 240.0, 120.0));
    assert_eq!(v[0].0[0], (60.0, 0.0), "con su proporcion y centrado");
}

/// Mover una zona mueve lo que lleva, tambien antes de medirlo.
#[test]
fn un_trazo_sin_medir_se_mueve_con_su_camino() {
    let mut el = Elemento {
        tipo: "trazo".into(),
        camino: "M 10 10 L 20 30".into(),
        ..Default::default()
    };
    el.mueve(100.0, 5.0);
    let c = lee(&el.camino).unwrap().bounding_box();
    assert_eq!((c.x0, c.y0, c.x1, c.y1), (110.0, 15.0, 120.0, 35.0));
}

#[test]
fn un_camino_roto_se_quita_y_se_dice() {
    let j = serde_json::json!({
        "titulo": "t", "fondo": "#060b14", "frente": "#d6e6f5",
        "elementos": [
            { "tipo": "trazo", "camino": "un corazon", "grosor": 0, "color": "#ff3355" },
            { "tipo": "disco", "x": 0, "y": 0, "diametro": 10 }
        ], "ancho": 300, "alto": 300
    });
    let (es, dicho) = Escena::leer_tolerante(&j.to_string()).expect("se lee");
    assert_eq!(es.elementos.len(), 1);
    assert!(dicho.iter().any(|d| d.contains("camino")), "{dicho:?}");
}

/// Un aro son dos circulos: el de dentro es el agujero, y lo que haya en el
/// agujero vuelve a estar relleno.
#[test]
fn lo_que_esta_dentro_de_un_trazo_es_su_agujero() {
    let cuadro = |de: f32, a: f32| vec![(de, de), (a, de), (a, a), (de, a)];
    let v = relleno(vec![
        cuadro(0.0, 100.0),
        cuadro(20.0, 80.0),
        cuadro(40.0, 60.0),
    ]);
    assert_eq!(v.len(), 2);
    let suma: f32 = v.iter().map(|p| area(p).abs() / 2.0).sum();
    assert_eq!(suma, 100.0 * 100.0 - 60.0 * 60.0 + 20.0 * 20.0);
}
