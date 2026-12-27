//! The client's own arithmetic: `--dump`'s argument, the toplevel state array,
//! and fitting a scene to a window of another size.

use super::*;

#[test]
fn a_dump_path_with_a_size_on_it_is_split_and_one_without_keeps_the_scenes_own() {
    assert_eq!(
        partir_volcado("/tmp/a.raw:640x360", 320, 240),
        ("/tmp/a.raw".into(), 640, 360)
    );
    assert_eq!(
        partir_volcado("/tmp/a.raw", 320, 240),
        ("/tmp/a.raw".into(), 320, 240)
    );
    // A colon that is not a size is part of the path.
    assert_eq!(
        partir_volcado("/tmp/a:b.raw", 320, 240),
        ("/tmp/a:b.raw".into(), 320, 240)
    );
    assert_eq!(
        partir_volcado("/tmp/a.raw:big", 320, 240),
        ("/tmp/a.raw:big".into(), 320, 240)
    );
    // Tiny asks still render something a person can look at.
    let (_, w, h) = partir_volcado("/tmp/a.raw:1x1", 320, 240);
    assert_eq!((w, h), (MIN_DUMP_W, MIN_DUMP_H));
}

#[test]
fn the_focused_window_is_found_in_a_packed_state_array() {
    let act = TOPLEVEL_STATE_ACTIVATED.to_ne_bytes();
    assert!(estado_tiene(&act, TOPLEVEL_STATE_ACTIVATED));
    let mut dos = Vec::new();
    dos.extend_from_slice(&1u32.to_ne_bytes());
    dos.extend_from_slice(&act);
    assert!(estado_tiene(&dos, TOPLEVEL_STATE_ACTIVATED));
    assert!(!estado_tiene(&1u32.to_ne_bytes(), TOPLEVEL_STATE_ACTIVATED));
    assert!(!estado_tiene(&[], TOPLEVEL_STATE_ACTIVATED));
    // A trailing partial value is ignored and not read past.
    assert!(!estado_tiene(&[2, 0, 0], TOPLEVEL_STATE_ACTIVATED));
}

fn escena_de(ancho: u32, alto: u32) -> Escena {
    Escena {
        titulo: "t".into(),
        ancho,
        alto,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos: vec![escena::Elemento {
            tipo: "rect".into(),
            x: 10.0,
            y: 10.0,
            ancho: 100.0,
            alto: 50.0,
            alfa: 1.0,
            puntos: vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0]],
            centro: Some([5.0, 5.0]),
            tam: 12.0,
            ..Default::default()
        }],
    }
}

#[test]
fn a_window_the_size_of_the_scene_leaves_the_scene_alone() {
    let es = escena_de(320, 240);
    assert_eq!(escalada(&es, 320, 240), es);
}

/// A scene stretched to fit would be a smear; it is scaled by the smaller
/// ratio and centred, so it keeps its proportions.
#[test]
fn a_scene_in_a_wider_window_keeps_its_proportions_and_is_centred() {
    let es = escena_de(100, 100);
    let out = escalada(&es, 400, 200);
    // The smaller ratio is 2, and the spare 200 px of width are split in two.
    let el = &out.elementos[0];
    assert_eq!(el.ancho, 200.0);
    assert_eq!(el.alto, 100.0);
    assert_eq!(el.x, 10.0 * 2.0 + 100.0);
    assert_eq!(el.y, 10.0 * 2.0);
    assert_eq!(out.ancho, 400);
    assert_eq!(out.alto, 200);
}

/// Everything with a length in it has to be scaled, or a scene at twice the
/// size draws hairlines and six-pixel text.
#[test]
fn every_length_in_an_element_is_scaled_and_not_just_its_position() {
    let es = escena_de(100, 100);
    let out = escalada(&es, 200, 200);
    let el = &out.elementos[0];
    assert_eq!(el.tam, 24.0);
    assert_eq!(el.puntos[2], [20.0, 20.0]);
    assert_eq!(el.centro, Some([10.0, 10.0]));
}

/// A scaled scene is still a scene Helios will draw.
#[test]
fn a_scaled_scene_is_still_within_the_bounds() {
    let es = escena_de(640, 360);
    for (w, h) in [(160, 120), (1920, 1080), (640, 1080)] {
        let out = escalada(&es, w, h);
        assert_eq!(out.revisar(), Ok(()), "{w}x{h} came out invalid");
    }
}
