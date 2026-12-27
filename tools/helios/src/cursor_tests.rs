use super::{escala, pinta, FORMA};

fn lienzo(w: u32, h: u32) -> Vec<u8> {
    vec![0u8; (w * h * 4) as usize]
}

fn pixel(b: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
    let p = ((y * w + x) * 4) as usize;
    [b[p], b[p + 1], b[p + 2], b[p + 3]]
}

#[test]
fn la_forma_es_rectangular_y_su_punta_es_la_esquina() {
    let w = FORMA[0].len();
    for (n, l) in FORMA.iter().enumerate() {
        assert_eq!(l.len(), w, "la fila {n} mide distinto");
    }
    assert!(
        FORMA[0].starts_with('X'),
        "la punta de la flecha es su esquina de arriba a la izquierda"
    );
}

#[test]
fn el_relleno_va_rodeado_de_contorno() {
    // Un cursor blanco sobre una escena clara seria invisible, y el color de
    // la escena lo elige el modelo.
    for (f, l) in FORMA.iter().enumerate() {
        for (c, ch) in l.chars().enumerate() {
            if ch != 'O' {
                continue;
            }
            let izq = l.as_bytes()[c - 1] as char;
            assert!(izq == 'X' || izq == 'O', "fila {f}, columna {c}: sin borde");
        }
    }
}

#[test]
fn la_punta_queda_en_el_punto_que_se_pide() {
    let (w, h) = (64u32, 64u32);
    let mut b = lienzo(w, h);
    pinta(&mut b, w, h, 10.0, 20.0);
    assert_eq!(pixel(&b, w, 10, 20), [0, 0, 0, 255], "la punta, negra");
    assert_eq!(pixel(&b, w, 9, 20), [0, 0, 0, 0], "y nada a su izquierda");
    assert_eq!(pixel(&b, w, 10, 19), [0, 0, 0, 0], "ni encima");
}

#[test]
fn en_el_borde_se_recorta_y_no_se_sale_por_el_otro_lado() {
    let (w, h) = (32u32, 32u32);
    let mut b = lienzo(w, h);
    // El raton llega hasta la ultima columna; ahi la flecha entera no cabe.
    pinta(&mut b, w, h, (w - 1) as f64, (h - 1) as f64);
    assert_eq!(pixel(&b, w, w - 1, h - 1), [0, 0, 0, 255], "la punta cabe");
    for y in 0..h {
        assert_eq!(
            pixel(&b, w, 0, y),
            [0, 0, 0, 0],
            "nada en la primera columna: eso seria la flecha dando la vuelta"
        );
    }
}

#[test]
fn fuera_de_la_pantalla_no_pinta_ni_entra_en_panico() {
    let (w, h) = (32u32, 32u32);
    let mut b = lienzo(w, h);
    pinta(&mut b, w, h, -40.0, -40.0);
    pinta(&mut b, w, h, 1000.0, 1000.0);
    assert!(b.iter().all(|&v| v == 0), "no deberia haber pintado nada");
}

#[test]
fn el_cursor_crece_con_la_pantalla_pero_no_sin_fin() {
    assert_eq!(escala(480), 1, "una pantalla pequeña, un cursor de 12x17");
    assert_eq!(escala(1080), 2, "la suya: 24x34, que se ve");
    assert_eq!(escala(4320), 4, "y de ahi no pasa");
}
