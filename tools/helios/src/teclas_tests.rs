//! Las teclas en su rejilla.

use super::*;

fn tecla(x: f32, y: f32, ancho: f32, alto: f32) -> Elemento {
    Elemento {
        tipo: "boton".into(),
        texto: "7".into(),
        x,
        y,
        ancho,
        alto,
        ..Default::default()
    }
}

fn pantalla(x: f32, y: f32, ancho: f32, alto: f32) -> Elemento {
    Elemento {
        tipo: "campo".into(),
        nombre: "pantalla".into(),
        ..tecla(x, y, ancho, alto)
    }
}

fn sitios(v: &[Elemento]) -> Vec<(f32, f32, f32, f32)> {
    v.iter().map(|e| (e.x, e.y, e.ancho, e.alto)).collect()
}

/// Lo que compuso un gemma4 de verdad el 28-dic: teclas de 80 de alto cada 70
/// pixeles, y la pantalla mas estrecha que ellas.
#[test]
fn unas_filas_que_se_pisan_se_reparten_en_su_sitio() {
    let mut v = vec![pantalla(50.0, 10.0, 300.0, 50.0)];
    for y in [70.0, 160.0, 230.0, 300.0] {
        for x in [50.0, 140.0, 230.0, 320.0] {
            v.push(tecla(x, y, 80.0, 80.0));
        }
    }
    let dicho = cuadra(&mut v);
    assert_eq!(dicho.len(), 2, "{dicho:?}");
    let ys: Vec<f32> = v[1..].iter().step_by(4).map(|e| e.y).collect();
    assert_eq!(ys, [70.0, 150.0, 230.0, 310.0]);
    assert!(v[1..].iter().all(|e| (e.ancho, e.alto) == (80.0, 70.0)));
    // Ocupan lo mismo que antes, asi que no pisan nada de lo de alrededor.
    assert_eq!(v[16].y + v[16].alto, 380.0);
    assert_eq!((v[0].x, v[0].ancho), (50.0, 350.0), "la pantalla, igual");
    // Y ya cuadrada no hay nada que hacer.
    let antes = sitios(&v);
    assert!(cuadra(&mut v).is_empty());
    assert_eq!(sitios(&v), antes);
}

/// Pegadas solo en un sentido es una cuenta mal hecha; en los dos, un estilo.
#[test]
fn unas_filas_pegadas_se_separan_si_las_columnas_lo_estan() {
    let rejilla = |paso_x: f32| -> Vec<Elemento> {
        (0..9)
            .map(|i| tecla((i % 3) as f32 * paso_x, (i / 3) as f32 * 80.0, 80.0, 80.0))
            .collect()
    };
    let mut v = rejilla(90.0);
    assert_eq!(cuadra(&mut v).len(), 1);
    assert!(v[3].y - (v[0].y + v[0].alto) > 5.0);
    let mut v = rejilla(80.0);
    assert!(cuadra(&mut v).is_empty());
    assert_eq!(v[3].y, 80.0);
}

/// Los dos pixeles de la foto de Moebius: columnas en 125 y en 127.
#[test]
fn una_columna_torcida_por_dos_pixeles_se_endereza() {
    let mut v = Vec::new();
    for (y, x0) in [(0.0, 75.0), (55.0, 77.0), (110.0, 77.0)] {
        for i in 0..3 {
            v.push(tecla(x0 + 52.0 * i as f32, y, 50.0, 50.0));
        }
    }
    cuadra(&mut v);
    assert!(v.chunks(3).all(|f| f[0].x == 77.0 && f[2].x == 181.0));
    assert!(v.iter().all(|e| (e.ancho, e.alto) == (50.0, 50.0)));
}

/// Lo que no es una rejilla clara se queda como lo dibujo el modelo.
#[test]
fn lo_que_no_es_una_rejilla_no_se_toca() {
    let casos = [
        // Una tecla de doble ancho es una decision.
        vec![
            tecla(0.0, 0.0, 50.0, 50.0),
            tecla(60.0, 0.0, 50.0, 50.0),
            tecla(0.0, 40.0, 110.0, 50.0),
            tecla(60.0, 100.0, 50.0, 50.0),
        ],
        // Una fila de botones, aunque se pisen: no se sabe que reparto era.
        (0..5)
            .map(|i| tecla(i as f32 * 40.0, 0.0, 50.0, 50.0))
            .collect(),
        // Dos en el mismo hueco.
        vec![
            tecla(0.0, 0.0, 50.0, 50.0),
            tecla(2.0, 2.0, 50.0, 50.0),
            tecla(60.0, 0.0, 50.0, 50.0),
            tecla(0.0, 60.0, 50.0, 50.0),
        ],
        // Y tres no son un teclado.
        (0..3)
            .map(|i| tecla(0.0, i as f32 * 40.0, 50.0, 50.0))
            .collect(),
    ];
    for mut v in casos {
        let antes = sitios(&v);
        assert!(cuadra(&mut v).is_empty());
        assert_eq!(sitios(&v), antes);
    }
}

/// Un hueco vacio en la rejilla no es un problema: la fila del «=» solo.
#[test]
fn una_fila_a_medias_se_queda_en_su_columna() {
    let mut v = vec![
        tecla(0.0, 0.0, 50.0, 50.0),
        tecla(60.0, 0.0, 50.0, 50.0),
        tecla(0.0, 60.0, 50.0, 50.0),
        tecla(60.0, 60.0, 50.0, 50.0),
        tecla(60.0, 120.0, 50.0, 50.0),
    ];
    let antes = sitios(&v);
    assert!(cuadra(&mut v).is_empty());
    assert_eq!(sitios(&v), antes);
}
