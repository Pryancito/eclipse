//! Drawing a scene: that it is total, and that motion is a function of time.
//!
//! A frame is checked by looking at the pixels, because what a drawing routine
//! does is leave marks on a buffer and there is nothing else to assert on.

use super::*;
use crate::escena::Elemento;

fn escena(elementos: Vec<Elemento>) -> Escena {
    Escena {
        titulo: "t".into(),
        ancho: 200,
        alto: 100,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos,
    }
}

/// How many pixels are not the background.
fn marcados(cv: &Canvas) -> usize {
    let (w, h) = (cv.width() as usize, cv.height() as usize);
    let mut buf = vec![0u8; w * h * 4];
    assert!(cv.blit_argb(&mut buf));
    buf.as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[0] != 0 || p[1] != 0 || p[2] != 0)
        .count()
}

fn pintada(es: &Escena) -> Canvas {
    let mut cv = Canvas::try_new(es.ancho as usize, es.alto as usize).unwrap();
    let m = Medidas::new(16);
    pintar(&mut cv, es, &m, &Estado::default());
    cv
}

#[test]
fn every_shape_there_is_leaves_marks_on_the_frame() {
    let casos: Vec<(&str, Elemento)> = vec![
        (
            "texto",
            Elemento {
                tipo: "texto".into(),
                x: 10.0,
                y: 10.0,
                tam: 20.0,
                texto: "A".into(),
                alfa: 1.0,
                ..Default::default()
            },
        ),
        (
            "rect",
            Elemento {
                tipo: "rect".into(),
                x: 10.0,
                y: 10.0,
                ancho: 50.0,
                alto: 20.0,
                alfa: 1.0,
                ..Default::default()
            },
        ),
        (
            "rect redondeado",
            Elemento {
                tipo: "rect".into(),
                x: 10.0,
                y: 10.0,
                ancho: 50.0,
                alto: 20.0,
                radio: 4.0,
                alfa: 1.0,
                ..Default::default()
            },
        ),
        (
            "marco",
            Elemento {
                tipo: "marco".into(),
                x: 10.0,
                y: 10.0,
                ancho: 50.0,
                alto: 20.0,
                grosor: 2.0,
                alfa: 1.0,
                ..Default::default()
            },
        ),
        (
            "disco",
            Elemento {
                tipo: "disco".into(),
                x: 10.0,
                y: 10.0,
                diametro: 30.0,
                alfa: 1.0,
                ..Default::default()
            },
        ),
        (
            "anillo",
            Elemento {
                tipo: "anillo".into(),
                x: 10.0,
                y: 10.0,
                diametro: 30.0,
                grosor: 3.0,
                alfa: 1.0,
                ..Default::default()
            },
        ),
        (
            "linea",
            Elemento {
                tipo: "linea".into(),
                x: 5.0,
                y: 5.0,
                x2: 90.0,
                y2: 80.0,
                grosor: 2.0,
                alfa: 1.0,
                ..Default::default()
            },
        ),
        (
            "poligono",
            Elemento {
                tipo: "poligono".into(),
                puntos: vec![[10.0, 10.0], [60.0, 10.0], [35.0, 50.0]],
                alfa: 1.0,
                ..Default::default()
            },
        ),
        (
            "barra",
            Elemento {
                tipo: "barra".into(),
                x: 10.0,
                y: 10.0,
                ancho: 100.0,
                alto: 12.0,
                serie: "cpu".into(),
                alfa: 1.0,
                ..Default::default()
            },
        ),
    ];
    for (nombre, el) in casos {
        let es = escena(vec![el]);
        assert_eq!(es.revisar(), Ok(()), "{nombre} is not even a valid scene");
        assert!(marcados(&pintada(&es)) > 0, "«{nombre}» drew nothing");
    }
}

/// A graph with one sample has no line to draw, and must not try: the step
/// between samples is a division by the gaps between them.
#[test]
fn a_graph_with_not_enough_history_draws_nothing_and_does_not_divide_by_zero() {
    let es = escena(vec![Elemento {
        tipo: "grafica".into(),
        x: 0.0,
        y: 0.0,
        ancho: 100.0,
        alto: 50.0,
        serie: "t".into(),
        muestras: 60,
        alfa: 1.0,
        ..Default::default()
    }]);
    let mut cv = Canvas::try_new(200, 100).unwrap();
    let m = Medidas::new(60);
    pintar(&mut cv, &es, &m, &Estado::default());
    assert_eq!(marcados(&cv), 0);
    // With history, it draws.
    let mut m = Medidas::new(60);
    for _ in 0..10 {
        m.cuadro(false);
    }
    let mut cv = Canvas::try_new(200, 100).unwrap();
    pintar(&mut cv, &es, &m, &Estado::default());
    assert!(marcados(&cv) > 0, "a graph with ten samples drew nothing");
}

/// The painter must survive every scene `revisar` lets through, and the
/// extremes are where it would not: zero sizes, points far off the canvas,
/// alpha at both ends.
#[test]
fn the_painter_survives_the_worst_scene_the_bounds_allow() {
    let es = escena(vec![
        Elemento {
            tipo: "rect".into(),
            x: -5000.0,
            y: -5000.0,
            ancho: 1.0,
            alto: 1.0,
            alfa: 0.0,
            ..Default::default()
        },
        Elemento {
            tipo: "disco".into(),
            x: 1.0e5,
            y: 1.0e5,
            diametro: 0.001,
            alfa: 1.0,
            ..Default::default()
        },
        Elemento {
            tipo: "poligono".into(),
            puntos: vec![[0.0, 0.0], [0.0, 0.0], [0.0, 0.0]],
            alfa: 1.0,
            ..Default::default()
        },
        Elemento {
            tipo: "linea".into(),
            x: 0.0,
            y: 0.0,
            x2: 1.0e6,
            y2: -1.0e6,
            grosor: 0.001,
            alfa: 1.0,
            ..Default::default()
        },
        Elemento {
            tipo: "texto".into(),
            texto: "{fps}{ms}{t}{cpu}{mem}".into(),
            tam: 6.0,
            alfa: 1.0,
            ..Default::default()
        },
    ]);
    assert_eq!(es.revisar(), Ok(()));
    let _ = pintada(&es);
}

/// Motion is a function of `t` alone. This is what lets `--dump` show frame 37
/// of an animation on a machine with no compositor and get the screen's frame.
#[test]
fn a_shape_sways_to_the_same_place_at_the_same_time() {
    let el = Elemento {
        tipo: "rect".into(),
        x: 50.0,
        y: 50.0,
        ancho: 10.0,
        alto: 10.0,
        vaiven: "x".into(),
        amplitud: 20.0,
        periodo: 4.0,
        alfa: 1.0,
        ..Default::default()
    };
    // A quarter of the way through the period is the far end of the sway.
    let (dx, dy) = desplazamiento(&el, 1.0);
    assert!((dx - 20.0).abs() < 0.01, "dx was {dx}");
    assert_eq!(dy, 0.0);
    // Half way is back at the middle, and the same time gives the same place.
    let (dx2, _) = desplazamiento(&el, 2.0);
    assert!(dx2.abs() < 0.01, "dx was {dx2}");
    assert_eq!(desplazamiento(&el, 1.0), (dx, dy));
    // The other axis.
    let mut ely = el.clone();
    ely.vaiven = "y".into();
    let (dx3, dy3) = desplazamiento(&ely, 1.0);
    assert_eq!(dx3, 0.0);
    assert!((dy3 - 20.0).abs() < 0.01);
}

#[test]
fn a_shape_with_no_sway_or_no_period_does_not_move() {
    let quieto = Elemento {
        tipo: "rect".into(),
        alfa: 1.0,
        ..Default::default()
    };
    assert_eq!(desplazamiento(&quieto, 3.7), (0.0, 0.0));
    let sin_periodo = Elemento {
        vaiven: "x".into(),
        amplitud: 10.0,
        ..quieto.clone()
    };
    assert_eq!(desplazamiento(&sin_periodo, 3.7), (0.0, 0.0));
}

/// Turning by a whole number of turns is the identity, and turning by nothing
/// touches nothing.
#[test]
fn a_full_turn_puts_every_point_back_where_it_was() {
    let base = [(0.0f32, 0.0f32), (10.0, 0.0), (10.0, 10.0)];
    let mut p = base;
    girar(&mut p, 5.0, 5.0, 360.0);
    for (a, b) in p.iter().zip(base.iter()) {
        assert!(
            (a.0 - b.0).abs() < 0.01 && (a.1 - b.1).abs() < 0.01,
            "{a:?} != {b:?}"
        );
    }
    let mut q = base;
    girar(&mut q, 5.0, 5.0, 0.0);
    assert_eq!(q, base);
}

#[test]
fn a_quarter_turn_moves_a_point_a_quarter_of_the_way_round() {
    let mut p = [(10.0f32, 0.0f32)];
    girar(&mut p, 0.0, 0.0, 90.0);
    assert!(
        p[0].0.abs() < 0.01 && (p[0].1 - 10.0).abs() < 0.01,
        "{:?}",
        p[0]
    );
}

/// A bar reads the series over its full scale, and never outside the bar.
#[test]
fn a_bar_is_never_more_than_full_or_less_than_empty() {
    let mut m = Medidas::new(8);
    for _ in 0..4 {
        m.cuadro(false);
    }
    let el = Elemento {
        tipo: "barra".into(),
        ancho: 100.0,
        alto: 10.0,
        serie: "t".into(),
        maximo: 1.0e-9,
        alfa: 1.0,
        ..Default::default()
    };
    // The clock is already past a nanosecond, so this is over full scale.
    assert_eq!(fraccion(&el, &m, Serie::T), 1.0);
    let vacia = Elemento {
        maximo: 1.0e6,
        ..el.clone()
    };
    assert!(fraccion(&vacia, &m, Serie::T) < 0.001);
}

/// A bar with no `maximo` takes the series' own full scale, which is why a
/// scene need not know that frames per second top out around 240.
#[test]
fn a_bar_without_a_full_scale_takes_the_series_own() {
    let m = Medidas::new(4);
    let el = Elemento {
        tipo: "barra".into(),
        ancho: 10.0,
        alto: 10.0,
        serie: "cpu".into(),
        alfa: 1.0,
        ..Default::default()
    };
    // CPU is a percentage, so an idle machine is near empty and not near full.
    assert!(fraccion(&el, &m, Serie::Cpu) < 1.0);
    assert_eq!(Serie::Cpu.escala(), 100.0);
}

/// Which way a bar fills is its shape's business, not a field the model has to
/// get right.
#[test]
fn a_bar_wider_than_it_is_tall_fills_sideways_and_a_tall_one_fills_up() {
    let ancha = escena(vec![Elemento {
        tipo: "barra".into(),
        x: 0.0,
        y: 0.0,
        ancho: 100.0,
        alto: 10.0,
        serie: "cpu".into(),
        maximo: 100.0,
        alfa: 1.0,
        ..Default::default()
    }]);
    let alta = escena(vec![Elemento {
        tipo: "barra".into(),
        x: 0.0,
        y: 0.0,
        ancho: 10.0,
        alto: 80.0,
        serie: "cpu".into(),
        maximo: 100.0,
        alfa: 1.0,
        ..Default::default()
    }]);
    // Both draw their well whatever the reading, which is the point: an empty
    // bar is still a bar and not a hole in the scene.
    assert!(marcados(&pintada(&ancha)) > 0);
    assert!(marcados(&pintada(&alta)) > 0);
}

/// The centre a shape turns about, when the scene does not say.
#[test]
fn a_shape_turns_about_its_own_middle_unless_the_scene_says_otherwise() {
    let r = Elemento {
        tipo: "rect".into(),
        x: 10.0,
        y: 20.0,
        ancho: 40.0,
        alto: 20.0,
        ..Default::default()
    };
    assert_eq!(centro(&r, Tipo::Rect), (30.0, 30.0));
    let d = Elemento {
        tipo: "disco".into(),
        x: 0.0,
        y: 0.0,
        diametro: 10.0,
        ..Default::default()
    };
    assert_eq!(centro(&d, Tipo::Disco), (5.0, 5.0));
    let l = Elemento {
        tipo: "linea".into(),
        x: 0.0,
        y: 0.0,
        x2: 10.0,
        y2: 20.0,
        ..Default::default()
    };
    assert_eq!(centro(&l, Tipo::Linea), (5.0, 10.0));
    let p = Elemento {
        tipo: "poligono".into(),
        puntos: vec![[0.0, 0.0], [6.0, 0.0], [0.0, 6.0]],
        ..Default::default()
    };
    assert_eq!(centro(&p, Tipo::Poligono), (2.0, 2.0));
    let dicho = Elemento {
        centro: Some([1.0, 2.0]),
        ..r
    };
    assert_eq!(centro(&dicho, Tipo::Rect), (1.0, 2.0));
}

/// An element whose colour the scene left out takes the scene's foreground,
/// not black on black.
#[test]
fn an_element_with_no_colour_of_its_own_is_still_visible() {
    let es = escena(vec![Elemento {
        tipo: "rect".into(),
        x: 0.0,
        y: 0.0,
        ancho: 50.0,
        alto: 50.0,
        alfa: 1.0,
        ..Default::default()
    }]);
    assert!(es.elementos[0].color.is_empty());
    assert!(marcados(&pintada(&es)) > 0);
}

/// An element the painter cannot classify is skipped, not drawn as something
/// else. It cannot arrive through `Escena::leer`, but `pintar` is public and
/// the frame must survive one.
#[test]
fn an_element_the_painter_does_not_know_is_skipped() {
    let es = escena(vec![Elemento {
        tipo: "nada".into(),
        alfa: 1.0,
        ..Default::default()
    }]);
    assert_eq!(marcados(&pintada(&es)), 0);
}

// ── where the letters sit ───────────────────────────────────────────────────

/// The rows a shape left marks on, top and bottom, or None for a blank frame.
fn filas_marcadas(cv: &Canvas) -> Option<(usize, usize)> {
    let (w, h) = (cv.width() as usize, cv.height() as usize);
    let mut buf = vec![0u8; w * h * 4];
    assert!(cv.blit_argb(&mut buf));
    let pix = buf.as_chunks::<4>().0;
    let marcada = |y: usize| {
        (0..w).any(|x| pix[y * w + x][0] != 0 || pix[y * w + x][1] != 0 || pix[y * w + x][2] != 0)
    };
    let arriba = (0..h).find(|&y| marcada(y))?;
    let abajo = (0..h).rev().find(|&y| marcada(y))?;
    Some((arriba, abajo))
}

/// **The calculator of 27-dic.** The model wrote a key from y=330 to y=380 and
/// its label at y=360, which is the baseline that centres it -- the way SVG
/// means «y» in a `<text>`. Helios took it as the top of the letters and drew
/// the label a whole «tam» too low, on the bottom edge of every key.
#[test]
fn the_y_of_a_text_is_the_baseline_the_letters_sit_on() {
    let es = escena(vec![Elemento {
        tipo: "texto".into(),
        x: 10.0,
        y: 60.0,
        texto: "8".into(),
        tam: 24.0,
        color: "#ffffff".into(),
        alfa: 1.0,
        ..Default::default()
    }]);
    let (arriba, abajo) = filas_marcadas(&pintada(&es)).expect("nothing was drawn");
    // A digit stands on the baseline and rises from it, so every mark is above
    // «y», and not much more than one «tam» above it.
    assert!(abajo <= 60, "the letters hang below the baseline: {abajo}");
    assert!(arriba >= 60 - 24, "the letters start too high: {arriba}");
}

/// What the scene is actually for: a label written to sit inside its key does
/// sit inside it.
#[test]
fn a_label_centred_on_its_key_lands_inside_the_key() {
    // The key, and the baseline that centres a 24px label in it.
    let (alto_tecla, arriba_tecla) = (50.0f32, 20.0f32);
    let linea = arriba_tecla + alto_tecla / 2.0 + 24.0 / 3.0;
    let es = escena(vec![Elemento {
        tipo: "texto".into(),
        x: 10.0,
        y: linea,
        texto: "8".into(),
        tam: 24.0,
        color: "#ffffff".into(),
        alfa: 1.0,
        ..Default::default()
    }]);
    let (arriba, abajo) = filas_marcadas(&pintada(&es)).expect("nothing was drawn");
    assert!(
        arriba as f32 >= arriba_tecla && (abajo as f32) < arriba_tecla + alto_tecla,
        "the label is at rows {arriba}..{abajo}, outside the key at {arriba_tecla}..{}",
        arriba_tecla + alto_tecla
    );
}

/// Helios draws as fast as it can, so on his machine the meter reads over a
/// thousand frames a second where the natural scale is 240. A bar pinned at
/// full is not a measurement, so the scale grows to the highest reading.
#[test]
fn a_bar_with_no_scale_of_its_own_grows_to_what_it_has_measured() {
    let el = Elemento {
        tipo: "barra".into(),
        x: 0.0,
        y: 0.0,
        ancho: 100.0,
        alto: 10.0,
        serie: "fps".into(),
        alfa: 1.0,
        ..Default::default()
    };
    let mut m = Medidas::new(16);
    m.muestrear(0.0, 1.0, Some(1120.0), false);
    // Not pinned at full: the scale is the reading itself, so the bar is full
    // of a scale that means something, and a slower frame is visibly shorter.
    assert_eq!(tope(&el, &m, Serie::Fps), 1120.0);
    m.muestrear(1.0, 2.0, Some(560.0), false);
    assert_eq!(tope(&el, &m, Serie::Fps), 1120.0);
    assert!((fraccion(&el, &m, Serie::Fps) - 0.5).abs() < 0.01);

    // Below the natural scale it does NOT shrink: a meter that redrew its own
    // axis every frame would make a steady machine look like a wild one.
    let mut lenta = Medidas::new(16);
    lenta.muestrear(0.0, 16.0, Some(60.0), false);
    assert_eq!(tope(&el, &lenta, Serie::Fps), Serie::Fps.escala());

    // And a scene that asked for a scale gets exactly that one.
    let suyo = Elemento {
        maximo: 90.0,
        ..el.clone()
    };
    assert_eq!(tope(&suyo, &m, Serie::Fps), 90.0);
}

/// A field shows what it HOLDS, not what the scene wrote in it: the whole of
/// what the painter has to know about a scene that can be pressed.
#[test]
fn un_campo_pinta_su_valor_y_no_su_texto() {
    let es = Escena {
        titulo: "c".into(),
        ancho: 200,
        alto: 60,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos: vec![Elemento {
            tipo: "texto".into(),
            x: 10.0,
            y: 40.0,
            tam: 24.0,
            texto: "0".into(),
            nombre: "pantalla".into(),
            alfa: 1.0,
            ..Default::default()
        }],
    };
    let m = Medidas::new(16);
    // As the scene wrote it.
    let mut quieto = Canvas::try_new(200, 60).unwrap();
    pintar(&mut quieto, &es, &m, &Estado::nueva(&es));
    let uno = marcados(&quieto);
    // With something typed into it: more ink, because it is more characters.
    let mut est = Estado::nueva(&es);
    est.pulsa(&Elemento {
        tipo: "rect".into(),
        accion: "escribe".into(),
        valor: "12+30".into(),
        destino: "pantalla".into(),
        ..Default::default()
    });
    let mut escrito = Canvas::try_new(200, 60).unwrap();
    pintar(&mut escrito, &es, &m, &est);
    assert!(marcados(&escrito) > uno, "the field is still showing «0»");
    // And an element with no name is drawn from its own text, whatever the
    // state holds: every scene composed before today still paints the same.
    let mut suelto = es.clone();
    suelto.elementos[0].nombre.clear();
    let mut cv = Canvas::try_new(200, 60).unwrap();
    pintar(&mut cv, &suelto, &m, &est);
    assert_eq!(marcados(&cv), uno);
}

/// A key is one shape with its label inside it, so it cannot be drawn blank.
#[test]
fn un_boton_pinta_su_rotulo_dentro() {
    let tecla = |texto: &str| Escena {
        titulo: "c".into(),
        ancho: 120,
        alto: 80,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos: vec![Elemento {
            tipo: "boton".into(),
            x: 10.0,
            y: 10.0,
            ancho: 100.0,
            alto: 60.0,
            texto: texto.into(),
            alfa: 1.0,
            ..Default::default()
        }],
    };
    let con = pintada(&tecla("7"));
    let marcas = marcados(&con);
    // The key is filled: at least its own area, minus the label, which is
    // drawn in the BACKGROUND colour and so takes pixels AWAY from the count.
    assert!(marcas > 4000, "{marcas} pixels is not a filled key");
    assert!(marcas < 6000, "{marcas} pixels: the label left no mark");
    // A longer label eats more of the key.
    let largo = marcados(&pintada(&tecla("888")));
    assert!(largo < marcas, "{largo} vs {marcas}");
}

/// The label is centred on the key, which is the one thing a person sees at
/// once if it is wrong.
#[test]
fn el_rotulo_de_un_boton_va_centrado() {
    let es = Escena {
        titulo: "c".into(),
        ancho: 100,
        alto: 100,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos: vec![Elemento {
            tipo: "boton".into(),
            x: 0.0,
            y: 0.0,
            ancho: 100.0,
            alto: 100.0,
            texto: "8".into(),
            alfa: 1.0,
            ..Default::default()
        }],
    };
    let cv = pintada(&es);
    let mut buf = vec![0u8; 100 * 100 * 4];
    assert!(cv.blit_argb(&mut buf));
    // The label's pixels are the dark ones inside the key.
    let oscuros: Vec<(usize, usize)> = (0..100)
        .flat_map(|y| (0..100).map(move |x| (x, y)))
        .filter(|(x, y)| {
            let p = &buf[(y * 100 + x) * 4..][..4];
            p[0] < 64 && p[1] < 64 && p[2] < 64
        })
        .collect();
    assert!(!oscuros.is_empty(), "there is no label on the key");
    let cx = oscuros.iter().map(|(x, _)| *x).sum::<usize>() as f32 / oscuros.len() as f32;
    let cy = oscuros.iter().map(|(_, y)| *y).sum::<usize>() as f32 / oscuros.len() as f32;
    assert!((cx - 50.0).abs() < 6.0, "x centre is {cx}");
    assert!((cy - 50.0).abs() < 6.0, "y centre is {cy}");
}

/// A field's name is a hole: a label can show what the field holds.
#[test]
fn un_hueco_con_nombre_de_campo_se_rellena() {
    let es = Escena {
        titulo: "c".into(),
        ancho: 200,
        alto: 80,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos: vec![
            Elemento {
                tipo: "texto".into(),
                x: 10.0,
                y: 30.0,
                tam: 20.0,
                texto: "12".into(),
                nombre: "p".into(),
                alfa: 1.0,
                ..Default::default()
            },
            Elemento {
                tipo: "texto".into(),
                x: 10.0,
                y: 70.0,
                tam: 20.0,
                texto: "{p}".into(),
                alfa: 1.0,
                ..Default::default()
            },
        ],
    };
    let est = Estado::nueva(&es);
    let mut cv = Canvas::try_new(200, 80).unwrap();
    let m = Medidas::new(16);
    pintar(&mut cv, &es, &m, &est);
    let con = marcados(&cv);
    // The same scene with the hole naming nothing leaves it written, which is
    // three characters instead of two: more ink, not less.
    let mut otra = es.clone();
    otra.elementos[1].texto = "{q}".into();
    let mut cv2 = Canvas::try_new(200, 80).unwrap();
    pintar(&mut cv2, &otra, &m, &est);
    assert_ne!(marcados(&cv2), con);
}

/// A display fills its box: the value is drawn as large as fits, against the
/// right edge.
///
/// What it is for is Moebius' photo of 27-dic: the model wrote a display with
/// no «tam» and Helios drew the value sixteen pixels high in the top-left
/// corner of a window four hundred wide. A box cannot be forgotten -- the
/// schema requires it -- and the size now comes from the box.
#[test]
fn un_campo_llena_su_caja_y_va_a_la_derecha() {
    let es = Escena {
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
            alto: 100.0,
            nombre: "p".into(),
            texto: "7".into(),
            alfa: 1.0,
            ..Default::default()
        }],
    };
    let m = Medidas::new(16);
    let mut cv = Canvas::try_new(200, 100).unwrap();
    pintar(&mut cv, &es, &m, &Estado::nueva(&es));
    let mut buf = vec![0u8; 200 * 100 * 4];
    assert!(cv.blit_argb(&mut buf));
    let tinta: Vec<(usize, usize)> = (0..100)
        .flat_map(|y| (0..200).map(move |x| (x, y)))
        .filter(|(x, y)| buf[(y * 200 + x) * 4] > 64)
        .collect();
    assert!(!tinta.is_empty(), "the display drew nothing");
    // Tall: a value with no «tam» used to come out at the default size, which
    // is what made it a speck in the corner.
    let alto =
        tinta.iter().map(|(_, y)| *y).max().unwrap() - tinta.iter().map(|(_, y)| *y).min().unwrap();
    assert!(alto > 25, "the value is {alto} pixels tall in a box of 100");
    // And against the right edge, not the left.
    let x0 = tinta.iter().map(|(x, _)| *x).min().unwrap();
    assert!(
        x0 > 100,
        "the value starts at {x0} of 200: it is not right-aligned"
    );
    // A longer value is drawn smaller rather than running off the box.
    let mut est = Estado::nueva(&es);
    est.pulsa(&Elemento {
        tipo: "boton".into(),
        accion: "escribe".into(),
        valor: "123456789012".into(),
        destino: "p".into(),
        ..Default::default()
    });
    let mut cv2 = Canvas::try_new(200, 100).unwrap();
    pintar(&mut cv2, &es, &m, &est);
    let mut buf2 = vec![0u8; 200 * 100 * 4];
    assert!(cv2.blit_argb(&mut buf2));
    let fuera = (0..100).any(|y| buf2[(y * 200 + 199) * 4] > 64);
    assert!(!fuera, "the value runs to the very edge of its box");
}

/// Una `lista` pinta una linea por linea, de arriba abajo, y **lo que no cabe
/// en la caja no se pinta**: media linea cortada por el borde de abajo se lee
/// como un fallo de dibujo.
#[test]
fn una_lista_pinta_lo_que_cabe_y_nada_mas() {
    let caja = |alto: f32| Elemento {
        tipo: "lista".into(),
        x: 0.0,
        y: 0.0,
        ancho: 200.0,
        alto,
        tam: 10.0,
        nombre: "l".into(),
        de: "x.txt".into(),
        alfa: 1.0,
        ..Default::default()
    };
    let escena = |alto: f32| Escena {
        titulo: "l".into(),
        ancho: 200,
        alto: alto as u32,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos: vec![caja(alto)],
    };
    // El estado trae las lineas ya leidas: pintar no toca el disco.
    let con = |alto: f32, n: usize| -> usize {
        let es = escena(alto);
        let mut cv = Canvas::try_new(es.ancho as usize, es.alto as usize).unwrap();
        let mut est = Estado::nueva(&es);
        let lineas: Vec<String> = (0..n).map(|i| format!("linea {i}")).collect();
        est.pon_lista_de_prueba("l", &lineas);
        pintar(&mut cv, &es, &Medidas::new(16), &est);
        marcados(&cv)
    };
    // Tres lineas marcan mas que una.
    let una = con(100.0, 1);
    let tres = con(100.0, 3);
    assert!(una > 0, "una linea pinta algo");
    assert!(tres > una, "{tres} contra {una}");
    // Y en una caja de una linea de alto, tres lineas pintan lo mismo que una:
    // las otras dos no caben y no se dibujan.
    assert_eq!(con(16.0, 3), con(16.0, 1));
}
