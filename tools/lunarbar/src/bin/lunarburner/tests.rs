//! The window without a compositor: the model, the keys, the clicks and the
//! notes the writing threads send, with no disk opened and no byte written.

use super::*;

/// A machine with two sticks and an image that fits on both.
fn burner() -> Burner {
    let mut b = sample();
    b.lang = Lang::Es;
    b.image_size = 1_000_000;
    b.marked = vec![false, false];
    b.sel = 0;
    b.focus = Focus::Image;
    b
}

/// A `burner()` whose image is a real file, for the tests that start a run:
/// the run opens the image before anything else, and a path that is not
/// there is exactly what it refuses.
fn burner_con_imagen(tag: &str) -> Burner {
    let mut b = burner();
    let at = std::env::temp_dir().join(format!("lunarburner-img-{tag}-{}", std::process::id()));
    std::fs::write(&at, vec![0u8; 4096]).unwrap();
    b.image = Some(at);
    b.image_size = 4096;
    b
}

fn mid(r: Rect) -> (i32, i32) {
    (r.0 + r.2 / 2, r.1 + r.3 / 2)
}

#[test]
fn el_panel_y_sus_botones_caben_en_cualquier_pantalla() {
    for (w, h) in [
        (1920, 1080),
        (1600, 900),
        (1366, 768),
        (1024, 768),
        (800, 600),
        (640, 480),
    ] {
        for rows in [0, 1, 2, 6] {
            let l = layout(w, h, rows);
            let (px, py, pw, ph) = l.panel;
            assert!(px >= 0 && py >= 0 && px + pw <= w, "{w}x{h}/{rows}");
            assert!(ph > 0 && py + ph <= h, "{w}x{h}/{rows}: {ph}");
            for r in [l.field, l.choose, l.left, l.right] {
                assert!(r.0 >= px && r.0 + r.2 <= px + pw, "{w}x{h}/{rows}: {r:?}");
                assert!(r.1 >= py && r.1 + r.3 <= py + ph, "{w}x{h}/{rows}: {r:?}");
            }
            // The two buttons of the foot never cover each other.
            assert!(l.left.0 + l.left.2 <= l.right.0, "{w}x{h}/{rows}");
            // Nor does the chooser cover the field it belongs to.
            assert!(l.field.0 + l.field.2 <= l.choose.0, "{w}x{h}/{rows}");
        }
    }
}

#[test]
fn nada_se_graba_sin_imagen_sin_marca_y_sin_sitio() {
    let mut b = burner();
    b.image = None;
    b.image_size = 0;
    assert_eq!(b.why_not(), Some(Key::burner_no_image));

    // Named but not there: said before anything is written, not halfway.
    b.image = Some(PathBuf::from("/no/esta.iso"));
    assert_eq!(b.why_not(), Some(Key::burner_image_missing));

    b.image_size = 1_000_000;
    assert_eq!(b.why_not(), Some(Key::burner_pick_sticks));

    b.marked[1] = true;
    assert_eq!(b.why_not(), None);
    assert!(b.can_burn());

    // A stick smaller than the image is not written to: the engine would
    // stop at the end of the disk, having erased it.
    b.image_size = b.sticks[1].bytes() + 1;
    assert_eq!(b.why_not(), Some(Key::burner_too_small));
    // And the bigger one alone is fine again.
    b.marked = vec![true, false];
    assert_eq!(b.why_not(), None);
}

#[test]
fn el_tab_salta_la_lista_vacia_y_no_se_queda_en_ella() {
    let mut b = burner();
    b.sticks.clear();
    b.marked.clear();
    assert_eq!(b.focus, Focus::Image);
    b.key(KEY_TAB_WL, false);
    assert_eq!(b.focus, Focus::Rescan, "no hay lista donde posarse");
    b.key(KEY_TAB_WL, false);
    assert_eq!(b.focus, Focus::Burn);
    b.key(KEY_TAB_WL, false);
    assert_eq!(b.focus, Focus::Image);
    b.key(KEY_TAB_WL, true);
    assert_eq!(b.focus, Focus::Burn, "y hacia atrás tampoco");
    // Con lista, sí.
    let mut b = burner();
    b.key(KEY_TAB_WL, false);
    assert_eq!(b.focus, Focus::List);
}

#[test]
fn el_espacio_marca_y_las_flechas_mueven_dando_la_vuelta() {
    let mut b = burner();
    b.focus = Focus::List;
    b.key(KEY_SPACE_WL, false);
    assert_eq!(b.marked, vec![true, false]);
    b.key(KEY_DOWN_WL, false);
    assert_eq!(b.sel, 1);
    b.key(KEY_SPACE_WL, false);
    assert_eq!(b.marked, vec![true, true]);
    b.key(KEY_SPACE_WL, false);
    assert_eq!(b.marked, vec![true, false], "el espacio desmarca");
    b.key(KEY_DOWN_WL, false);
    assert_eq!(b.sel, 0, "la última baja a la primera");
    b.key(KEY_UP_WL, false);
    assert_eq!(b.sel, 1);
    // El espacio con el foco en otro sitio no marca nada.
    b.focus = Focus::Burn;
    let antes = b.marked.clone();
    b.key(KEY_SPACE_WL, false);
    assert_eq!(b.marked, antes);
}

#[test]
fn la_pregunta_se_hace_una_vez_y_esc_vuelve_atras() {
    let mut b = burner();
    b.focus = Focus::Burn;
    // Sin marcar nada no hay pregunta, hay motivo.
    b.key(KEY_ENTER_WL, false);
    assert_eq!(b.phase, Phase::Pick);
    assert_eq!(
        (b.status.as_str(), b.tone),
        (b.lang.s(Key::burner_pick_sticks), Tone::Bad)
    );

    b.marked[0] = true;
    b.key(KEY_ENTER_WL, false);
    assert_eq!(b.phase, Phase::Confirm);
    assert!(b.status.is_empty());
    // Y de la pregunta se sale sin haber escrito nada.
    b.key(KEY_ESC_WL, false);
    assert_eq!(b.phase, Phase::Pick);
    assert!(b.jobs.is_empty());
}

#[test]
fn esc_cierra_la_ventana_solo_cuando_no_se_esta_escribiendo() {
    let mut b = burner();
    assert!(!b.key(KEY_ESC_WL, false), "en reposo, Esc cierra");

    let mut b = burner();
    b.phase = Phase::Burning;
    assert!(b.key(KEY_ESC_WL, false), "escribiendo, Esc NO cierra: para");
    assert!(b.cancel.load(Ordering::SeqCst));
    assert_eq!(b.tone, Tone::Bad);
    // Y ninguna otra tecla hace nada mientras escribe.
    b.phase = Phase::Burning;
    b.focus = Focus::Burn;
    b.key(KEY_ENTER_WL, false);
    assert_eq!(b.phase, Phase::Burning);
    assert!(b.jobs.is_empty(), "una segunda tirada encima de la primera");

    // Terminado, Intro y Esc cierran.
    let mut b = burner();
    b.phase = Phase::Done;
    assert!(!b.key(KEY_ENTER_WL, false));
    b.phase = Phase::Done;
    assert!(!b.key(KEY_ESC_WL, false));
}

#[test]
fn un_clic_marca_la_fila_y_pulsa_los_botones() {
    let (w, h) = (1600, 900);
    let mut b = burner();
    let l = layout(w, h, b.rows());
    let (x, y) = mid(row_rect(&l, 1));
    assert!(b.click(w, h, x, y));
    assert_eq!((b.sel, b.focus), (1, Focus::List));
    assert_eq!(b.marked, vec![false, true]);

    let (x, y) = mid(l.right);
    b.click(w, h, x, y);
    assert_eq!(b.phase, Phase::Confirm);
    // Dentro de la pregunta, el botón de la izquierda es Cancelar.
    let (x, y) = mid(l.left);
    b.click(w, h, x, y);
    assert_eq!(b.phase, Phase::Pick);
    // Un clic fuera del panel cierra la ventana.
    assert!(!b.click(w, h, 2, 2));
}

#[test]
fn una_tirada_se_queda_con_los_pendrives_marcados_y_los_cuenta() {
    let mut b = burner_con_imagen("abre");
    b.marked = vec![true, true];
    let mut arrancado = 0;
    b.start_with(
        |s| {
            assert!(s.name == "sdb" || s.name == "sdc");
            // Un fichero cualquiera hace de disco: aquí no se abre ninguno.
            Ok(File::open("/dev/null").unwrap())
        },
        |_image, targets, _cancel, _tx| {
            arrancado = targets.len();
        },
    );
    assert_eq!(arrancado, 2);
    assert_eq!(b.phase, Phase::Burning);
    assert_eq!(b.jobs.len(), 2);
    assert!(b
        .jobs
        .iter()
        .all(|j| j.step == Step::Writing && j.done == 0));
    assert_eq!(b.jobs[0].dev, Path::new("/dev/sdb"));
}

#[test]
fn un_pendrive_que_no_se_puede_abrir_no_se_lleva_a_los_demas() {
    let mut b = burner_con_imagen("uno");
    b.marked = vec![true, true];
    let mut arrancado = 0;
    b.start_with(
        |s| {
            if s.name == "sdb" {
                return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
            }
            Ok(File::open("/dev/null").unwrap())
        },
        |_image, targets, _cancel, _tx| arrancado = targets.len(),
    );
    assert_eq!(arrancado, 1, "el bueno se graba igual");
    assert_eq!(b.jobs.len(), 2);
    assert_eq!(b.jobs[0].step, Step::Failed);
    assert!(!b.jobs[0].why.is_empty());
    assert_eq!(b.jobs[1].step, Step::Writing);
    assert_eq!(b.phase, Phase::Burning);
}

#[test]
fn si_no_se_puede_abrir_ninguno_la_ventana_lo_dice_y_no_espera() {
    let mut b = burner_con_imagen("ninguno");
    b.marked = vec![true, true];
    let mut arrancado = false;
    b.start_with(
        |_| Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
        |_image, _targets, _cancel, _tx| arrancado = true,
    );
    assert!(!arrancado, "un hilo sin nada que escribir");
    assert_eq!(b.phase, Phase::Done);
    assert_eq!(b.tone, Tone::Bad);
    assert!(
        b.rx.is_none(),
        "la ventana se quedaría esperando una nota que nadie manda"
    );
}

#[test]
fn las_notas_del_motor_mueven_la_barra_y_cambian_de_paso() {
    let mut b = burner();
    b.image_size = 1000;
    b.jobs = vec![
        Job {
            name: "sdb".into(),
            dev: "/dev/sdb".into(),
            done: 0,
            step: Step::Writing,
            why: String::new(),
        },
        Job {
            name: "sdc".into(),
            dev: "/dev/sdc".into(),
            done: 0,
            step: Step::Writing,
            why: String::new(),
        },
    ];
    b.phase = Phase::Burning;

    b.note(Note::Set(0, 250));
    assert_eq!(b.jobs[0].done, 250);
    assert_eq!(b.jobs[0].frac(b.image_size), 0.25);
    assert_eq!(
        b.jobs[1].done, 0,
        "la nota es de un pendrive, no de los dos"
    );

    // `V` es la palabra del motor para la relectura: la barra vuelve a cero.
    b.note(Note::Message(0, "V".into(), String::new()));
    assert_eq!((b.jobs[0].step, b.jobs[0].done), (Step::Checking, 0));

    b.note(Note::Message(
        1,
        "E".into(),
        "no space left on device".into(),
    ));
    assert_eq!(b.jobs[1].step, Step::Failed);
    assert_eq!(b.jobs[1].why, "no space left on device");

    // Una nota de un pendrive que no existe no revienta.
    b.note(Note::Set(9, 5));

    // Y al acabar, el que no fallo queda al 100% y el que fallo sigue fallado.
    b.note(Note::Ended(None));
    assert_eq!(b.phase, Phase::Done);
    assert_eq!((b.jobs[0].step, b.jobs[0].done), (Step::Ok, 1000));
    assert_eq!(b.jobs[0].frac(b.image_size), 1.0);
    assert_eq!(b.jobs[1].step, Step::Failed);
    assert_eq!(b.tone, Tone::Bad, "uno fallo: no se dice que todo fue bien");
    assert!(b.status.starts_with(b.lang.s(Key::burner_failed)));
}

#[test]
fn una_tirada_entera_en_verde_lo_dice_en_verde() {
    let mut b = burner();
    b.image_size = 1000;
    b.jobs = vec![Job {
        name: "sdb".into(),
        dev: "/dev/sdb".into(),
        done: 500,
        step: Step::Writing,
        why: String::new(),
    }];
    b.phase = Phase::Burning;
    b.note(Note::Ended(None));
    assert_eq!((b.phase, b.tone), (Phase::Done, Tone::Good));
    assert_eq!(b.status, b.lang.s(Key::burner_ok));
}

#[test]
fn una_tirada_parada_a_medias_no_dice_que_se_grabo() {
    let mut b = burner();
    b.image_size = 1000;
    b.jobs = vec![Job {
        name: "sdb".into(),
        dev: "/dev/sdb".into(),
        done: 500,
        step: Step::Writing,
        why: String::new(),
    }];
    b.phase = Phase::Burning;
    b.note(Note::Ended(Some("cancelled".into())));
    assert_eq!((b.phase, b.tone), (Phase::Done, Tone::Bad));
    assert!(b.status.contains("cancelled"), "{}", b.status);
}

#[test]
fn una_tabla_que_no_se_pudo_releer_se_dice_en_la_fila() {
    let mut b = burner();
    b.jobs = vec![Job {
        name: "sdb".into(),
        dev: "/dev/sdb".into(),
        done: 0,
        step: Step::Ok,
        why: String::new(),
    }];
    b.note(Note::Reread(0, true));
    assert!(b.jobs[0].why.is_empty());
    b.note(Note::Reread(0, false));
    assert_eq!(b.jobs[0].why, b.lang.s(Key::burner_reread_failed));
}

#[test]
fn volver_a_mirar_conserva_las_marcas_de_los_pendrives_que_siguen() {
    let mut b = burner();
    b.marked = vec![false, true];
    b.sel = 1;
    // Se enchufa uno que entra EL PRIMERO por orden, y el marcado baja una
    // fila: la marca va con el nombre del pendrive, no con la fila.
    b.take_sticks(vec![
        Stick {
            name: "sda".into(),
            dev: "/dev/sda".into(),
            sectors: 100,
            mounted: Vec::new(),
            ..Stick::default()
        },
        Stick {
            name: "sdb".into(),
            dev: "/dev/sdb".into(),
            sectors: 100,
            mounted: Vec::new(),
            ..Stick::default()
        },
        Stick {
            name: "sdc".into(),
            dev: "/dev/sdc".into(),
            sectors: 100,
            mounted: Vec::new(),
            ..Stick::default()
        },
    ]);
    assert_eq!(b.marked, vec![false, false, true]);

    // Y el marcado se va: su marca no se queda en el vecino.
    b.take_sticks(vec![
        Stick {
            name: "sda".into(),
            dev: "/dev/sda".into(),
            sectors: 100,
            mounted: Vec::new(),
            ..Stick::default()
        },
        Stick {
            name: "sdb".into(),
            dev: "/dev/sdb".into(),
            sectors: 100,
            mounted: Vec::new(),
            ..Stick::default()
        },
    ]);
    assert_eq!(b.marked, vec![false, false]);
    assert!(
        b.sel < b.sticks.len(),
        "la fila elegida se sale de la lista"
    );

    // Se van todos: no queda fila ninguna que elegir.
    b.take_sticks(Vec::new());
    assert_eq!(b.sel, 0);
    assert!(b.marked.is_empty());
}

#[test]
fn la_lista_larga_siempre_ensena_el_pendrive_elegido() {
    let mut b = burner();
    b.sticks = (0..9)
        .map(|k| Stick {
            name: format!("sd{}", (b'b' + k) as char),
            dev: PathBuf::from(format!("/dev/sd{}", (b'b' + k) as char)),
            sectors: 100,
            mounted: Vec::new(),
            ..Stick::default()
        })
        .collect();
    b.marked = vec![false; 9];
    assert_eq!(b.rows(), ROWS_MAX);
    for sel in 0..9 {
        b.sel = sel;
        let first = b.first_row();
        assert!(
            sel >= first && sel < first + b.rows(),
            "sel {sel} fuera de la ventana {first}"
        );
        assert!(first + b.rows() <= b.len());
    }
}

#[test]
fn cada_fase_dibuja_a_cualquier_tamano_sin_reventar() {
    let mut b = burner();
    b.marked = vec![true, true];
    for phase in [Phase::Pick, Phase::Confirm, Phase::Burning, Phase::Done] {
        b.phase = phase;
        if phase == Phase::Burning || phase == Phase::Done {
            b.jobs = vec![
                Job {
                    name: "sdb".into(),
                    dev: "/dev/sdb".into(),
                    done: 500_000,
                    step: Step::Checking,
                    why: String::new(),
                },
                Job {
                    name: "sdc".into(),
                    dev: "/dev/sdc".into(),
                    done: 0,
                    step: Step::Failed,
                    why: "no space left on device".into(),
                },
            ];
        }
        for (w, h) in [
            (1920, 1080),
            (1600, 900),
            (1024, 600),
            (640, 480),
            (320, 240),
        ] {
            b.draw(&mut Canvas::new(w, h), w as i32, h as i32);
        }
    }
    // Y sin nada: ni imagen, ni pendrives, ni tirada.
    let mut vacio = burner();
    vacio.image = None;
    vacio.image_size = 0;
    vacio.sticks.clear();
    vacio.marked.clear();
    vacio.draw(&mut Canvas::new(1280, 720), 1280, 720);
}

#[test]
fn el_corte_de_la_respuesta_del_elector_es_la_primera_linea() {
    // `lunarfile --pick` contesta con una ruta por línea; aquí se elige una.
    let out = std::env::temp_dir().join(format!("lunarburner-answer-{}", std::process::id()));
    std::fs::write(&out, "/root/a.iso\n/root/b.iso\n").unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    let _ = std::fs::remove_file(&out);
    assert_eq!(text.lines().next().unwrap().trim(), "/root/a.iso");
}

#[test]
fn lo_que_contesta_el_elector_es_la_primera_linea_y_cancelar_no_borra_nada() {
    let mut b = burner();
    let antes = b.image.clone();

    // Cancelado: no contesta nada y la imagen que habia se queda.
    b.picked(None);
    assert_eq!(b.image, antes);
    // Contesta vacio: igual.
    b.picked(Some("\n"));
    assert_eq!(b.image, antes);

    // `--pick` escribe una ruta por linea; aqui se elige una sola.
    b.picked(Some("/root/a.iso\n/root/b.iso\n"));
    assert_eq!(b.image, Some(PathBuf::from("/root/a.iso")));
    // Y la proxima vez el elector abre donde salio esta.
    assert_eq!(b.at, PathBuf::from("/root"));
    // La imagen no existe, asi que eso es lo que dice, no "marca un pendrive".
    assert_eq!(b.image_size, 0);
    assert_eq!(b.why_not(), Some(Key::burner_image_missing));
}

#[test]
fn una_imagen_elegida_de_verdad_pasa_el_foco_a_la_lista() {
    let mut b = burner();
    b.focus = Focus::Image;
    let at = std::env::temp_dir().join(format!("lunarburner-elegida-{}", std::process::id()));
    std::fs::write(&at, vec![0u8; 2048]).unwrap();
    b.picked(Some(&format!("{}\n", at.display())));
    assert_eq!(b.image_size, 2048);
    assert_eq!(
        b.focus,
        Focus::List,
        "lo que falta por decir son los pendrives"
    );
    assert_eq!(b.why_not(), Some(Key::burner_pick_sticks));
    let _ = std::fs::remove_file(&at);
}
