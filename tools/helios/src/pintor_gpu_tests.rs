//! What can be checked about the GPU painter on a machine with no GPU.
//!
//! Which is: everything but the pixels. A frame here is a list of instances,
//! and an instance is arithmetic over the scene's numbers -- where a shape's
//! quad is, what the shader will be told it is, which glyph a letter points
//! at, and above all **in what order the runs are drawn**, because that is
//! the one thing a faster batching would have quietly broken.

use super::*;
use crate::escena::Escena;
use crate::medidas::Medidas;

const BLANCO: (u32, char) = (0, '\0');

fn cuadro() -> Cuadro {
    let mut c = Cuadro::default();
    c.clear((1, 2, 3));
    c
}

#[test]
fn clearing_says_what_the_frame_is_cleared_to_and_throws_the_last_one_away() {
    let mut c = cuadro();
    c.disc(0.0, 0.0, 10.0, (255, 255, 255), 1.0);
    assert_eq!(c.formas.len(), 1);
    c.clear((8, 14, 26));
    assert!(c.formas.is_empty() && c.pasos.is_empty() && c.pedidas.is_empty());
    assert_eq!(c.fondo()[0], 8.0 / 255.0);
    assert_eq!(c.fondo()[3], 1.0, "the background is never see-through");
}

#[test]
fn a_rounded_rectangle_is_one_instance_the_shader_can_measure() {
    let mut c = cuadro();
    c.round_rect_a(10, 20, 100, 40, 6, (255, 0, 0), 0.5);
    assert_eq!(c.formas.len(), 1);
    let f = c.formas[0];
    assert_eq!(f.tipo, 0);
    // Centre and half size, which is what `sd_caja` takes.
    assert_eq!(f.a, [60.0, 40.0, 50.0, 20.0]);
    assert_eq!(f.b[0], 6.0);
    assert_eq!(f.color, [1.0, 0.0, 0.0, 0.5]);
    // The quad covers the shape with room for the antialiased edge.
    assert!(f.caja[0] < 10.0 && f.caja[1] < 20.0);
    assert!(f.caja[2] > 110.0 && f.caja[3] > 60.0);
}

#[test]
fn a_corner_radius_never_grows_past_the_rectangle_it_rounds() {
    let mut c = cuadro();
    // A model can write a radius bigger than the box; tiny-skia clamps it and
    // so must this, or `sd_caja` is handed a negative half-size.
    c.round_rect_a(0, 0, 10, 4, 99, (1, 1, 1), 1.0);
    assert_eq!(c.formas[0].b[0], 2.0);
    // Nothing at all for an empty rectangle.
    let antes = c.formas.len();
    c.round_rect_a(0, 0, 0, 10, 0, (1, 1, 1), 1.0);
    c.round_rect_a(0, 0, 10, -3, 0, (1, 1, 1), 1.0);
    assert_eq!(c.formas.len(), antes);
}

#[test]
fn a_disc_and_a_ring_carry_their_centre_and_their_thickness() {
    let mut c = cuadro();
    // `x`,`y` is the top-left of the box, as in `Canvas::disc`.
    c.disc(10.0, 10.0, 20.0, (255, 255, 255), 1.0);
    c.anillo(10.0, 10.0, 20.0, 4.0, (255, 255, 255), 1.0);
    assert_eq!(c.formas[0].tipo, 1);
    assert_eq!(c.formas[0].a, [20.0, 20.0, 10.0, 0.0]);
    assert_eq!(c.formas[1].tipo, 2);
    assert_eq!(c.formas[1].a, [20.0, 20.0, 10.0, 0.0]);
    assert_eq!(c.formas[1].b[0], 4.0, "the ring's width");
    // A ring thicker than the circle is the whole disc, not a negative one.
    c.anillo(0.0, 0.0, 10.0, 99.0, (1, 1, 1), 1.0);
    assert_eq!(c.formas[2].b[0], 10.0);
    let antes = c.formas.len();
    c.disc(0.0, 0.0, 0.0, (1, 1, 1), 1.0);
    c.anillo(0.0, 0.0, 10.0, 0.0, (1, 1, 1), 1.0);
    assert_eq!(c.formas.len(), antes, "nothing to draw, nothing drawn");
}

#[test]
fn a_polyline_is_a_capsule_per_segment() {
    let mut c = cuadro();
    c.polyline(
        &[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0)],
        2.0,
        (1, 1, 1),
        1.0,
    );
    assert_eq!(c.formas.len(), 2);
    assert!(c.formas.iter().all(|f| f.tipo == 3));
    assert_eq!(c.formas[0].a, [0.0, 0.0, 10.0, 0.0]);
    assert_eq!(c.formas[1].a, [10.0, 0.0, 10.0, 10.0]);
    assert_eq!(c.formas[0].b[0], 2.0);
    // A thick trace also gets a disc at each bend, so the joint does not
    // show a notch the way a bare string of capsules does.
    c.clear((0, 0, 0));
    c.polyline(
        &[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0)],
        6.0,
        (1, 1, 1),
        1.0,
    );
    assert_eq!(c.formas.len(), 3);
    assert_eq!(c.formas[2].tipo, 1);
    assert_eq!(c.formas[2].a[0], 10.0, "the join is at the bend");
}

#[test]
fn the_runs_are_drawn_in_the_order_the_painter_asked_for_them() {
    let mut c = cuadro();
    c.round_rect_a(0, 0, 10, 10, 0, (1, 1, 1), 1.0);
    c.round_rect_a(0, 0, 10, 10, 0, (1, 1, 1), 1.0);
    c.poly(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0)], (1, 1, 1), 1.0);
    c.disc(0.0, 0.0, 4.0, (1, 1, 1), 1.0);
    assert_eq!(
        c.pasos(),
        &[Paso::Formas(0, 2), Paso::Malla(0, 3), Paso::Formas(2, 3)],
        "a shape after a polygon must NOT be folded back into the first run: \
         it is drawn over it"
    );
}

#[test]
fn text_is_one_quad_per_character_and_spaces_are_not_drawn() {
    let mut c = cuadro();
    let (celda, alto) = celda_de(20);
    c.text_px("ab c", 100, 50, 20, (255, 255, 255));
    assert_eq!(c.letras.len(), 3, "the space draws nothing");
    assert_eq!(c.pedidas, vec![(20, 'a'), (20, 'b'), (20, 'c')]);
    assert_eq!(c.letras[0].caja[0], 100.0);
    assert_eq!(c.letras[1].caja[0], 100.0 + celda.width);
    // The fourth cell, not the third: the space holds its place.
    assert_eq!(c.letras[2].caja[0], 100.0 + 3.0 * celda.width);
    // `y` is the top of the line here; the painter has already turned the
    // scene's baseline into it.
    assert_eq!(c.letras[0].caja[1], 50.0);
    assert_eq!(c.letras[0].caja[3], 50.0 + alto as f32);
    assert_eq!(c.letras[0].color[3], 1.0);
    let antes = c.letras.len();
    c.text_px("x", 0, 0, 0, (1, 1, 1));
    assert_eq!(c.letras.len(), antes, "no text of no size");
}

#[test]
fn each_letter_ends_up_pointing_at_its_own_glyph() {
    let mut c = cuadro();
    c.text_px("ab", 0, 0, 10, (255, 255, 255));
    let mut e = Estanteria::nueva(100);
    e.mete(BLANCO.0, BLANCO.1, 1, 1);
    e.mete(10, 'a', 6, 12);
    e.mete(10, 'b', 6, 12);
    c.coloca_letras(&e, BLANCO);
    let a = e.busca(10, 'a').unwrap();
    assert_eq!(
        c.letras[0].uv,
        [
            a.x as f32 / 100.0,
            a.y as f32 / 100.0,
            (a.x + a.ancho) as f32 / 100.0,
            (a.y + a.alto) as f32 / 100.0
        ]
    );
    assert_ne!(c.letras[1].uv, c.letras[0].uv, "two letters, two glyphs");
    // The quad is the glyph's cell: a mismatch here is text that stretches.
    assert_eq!(c.letras[0].caja[2] - c.letras[0].caja[0], 6.0);
    assert_eq!(c.letras[0].caja[3] - c.letras[0].caja[1], 12.0);
}

#[test]
fn a_character_the_face_does_not_have_points_at_the_blank_corner() {
    let mut c = cuadro();
    c.text_px("z", 0, 0, 10, (255, 255, 255));
    let mut e = Estanteria::nueva(64);
    e.mete(BLANCO.0, BLANCO.1, 1, 1);
    c.coloca_letras(&e, BLANCO);
    // One texel at the origin, which is kept empty: the shader drops it.
    assert_eq!(c.letras[0].uv, [0.0, 0.0, 1.0 / 64.0, 1.0 / 64.0]);
}

#[test]
fn a_square_comes_out_as_two_triangles_that_cover_it() {
    let t = triangula(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)]);
    assert_eq!(t.len(), 2);
    assert_eq!(area(&t), 100.0);
    // Wound the other way round, the same square.
    let t = triangula(&[(0.0, 10.0), (10.0, 10.0), (10.0, 0.0), (0.0, 0.0)]);
    assert_eq!(area(&t), 100.0);
}

#[test]
fn a_concave_polygon_keeps_its_dent() {
    // An arrow: the notch at the back must not be filled in, which is what a
    // fan from the first vertex would have done.
    let p = [(0.0, 0.0), (10.0, 5.0), (0.0, 10.0), (3.0, 5.0)];
    let t = triangula(&p);
    assert_eq!(t.len(), 2);
    // Area of the arrow, not of its hull (which would be 50).
    assert!((area(&t) - 35.0).abs() < 0.01, "{}", area(&t));
}

#[test]
fn a_polygon_that_cannot_be_cut_still_draws_something_and_does_not_hang() {
    // Every point on one line: no ear anywhere. The loop has to end, and
    // `panic = "abort"` means ending badly is the window disappearing.
    let t = triangula(&[(0.0, 0.0), (1.0, 0.0), (2.0, 0.0), (3.0, 0.0)]);
    assert!(area(&t).abs() < 0.01, "no area, and no hang");
    // The same point four times over.
    let t = triangula(&[(5.0, 5.0); 4]);
    assert!(area(&t).abs() < 0.01);
    // Fewer than three points is not a polygon.
    assert!(triangula(&[(0.0, 0.0), (1.0, 1.0)]).is_empty());
}

#[test]
fn a_whole_scene_becomes_a_frame_with_something_of_every_kind_in_it() {
    let j = r##"{"titulo":"t","ancho":200,"alto":100,"fondo":"#000000",
        "frente":"#ffffff","elementos":[
        {"tipo":"rect","x":0,"y":0,"ancho":50,"alto":20},
        {"tipo":"texto","x":10,"y":60,"texto":"hola"},
        {"tipo":"poligono","puntos":[[0,0],[10,0],[10,10]]},
        {"tipo":"disco","x":100,"y":10,"diametro":20},
        {"tipo":"grafica","x":0,"y":50,"ancho":100,"alto":20,"serie":"fps"}]}"##;
    let es: Escena = serde_json::from_str(j).unwrap();
    let mut m = Medidas::new(16);
    m.simular(2.0, 60.0);
    let mut c = cuadro();
    crate::pintor::pintar(&mut c, &es, &m, &crate::estado::Estado::default());
    assert!(!c.formas.is_empty(), "the rect, the disc and the graph");
    assert!(!c.vertices.is_empty(), "the polygon");
    assert_eq!(c.letras.len(), 4, "h o l a");
    // And the frame is cleared to the scene's own background.
    assert_eq!(c.fondo(), [0.0, 0.0, 0.0, 1.0]);
    // Every quad is somewhere a window could show it.
    for f in &c.formas {
        assert!(f.caja[2] > f.caja[0] && f.caja[3] > f.caja[1]);
        assert!(f.caja[0].is_finite() && f.caja[3].is_finite());
    }
}

/// Total area of a triangulation.
fn area(t: &[Triangulo]) -> f32 {
    t.iter()
        .map(|(a, b, c)| ((b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)).abs() / 2.0)
        .sum()
}

#[test]
fn the_shader_is_valid_and_has_the_six_entry_points_the_pipelines_name() {
    // The one thing about the card that CAN be checked here: wgpu's own
    // shader compiler, run on `escena.wgsl`. A typo in it would otherwise
    // show up as a blank window on the machine with the card.
    let fuente = include_str!("escena.wgsl");
    let modulo = wgpu::naga::front::wgsl::parse_str(fuente).expect("escena.wgsl does not parse");
    let mut validador = wgpu::naga::valid::Validator::new(
        wgpu::naga::valid::ValidationFlags::all(),
        wgpu::naga::valid::Capabilities::empty(),
    );
    validador
        .validate(&modulo)
        .expect("escena.wgsl is not valid");
    let nombres: Vec<&str> = modulo
        .entry_points
        .iter()
        .map(|e| e.name.as_str())
        .collect();
    for e in [
        "vs_forma", "fs_forma", "vs_malla", "fs_malla", "vs_letra", "fs_letra",
    ] {
        assert!(
            nombres.contains(&e),
            "{e} is not in the shader: {nombres:?}"
        );
    }
}

#[test]
fn every_instance_struct_holds_the_attributes_the_pipeline_reads_from_it() {
    // The vertex layout and the Rust struct are written in two places and
    // nothing links them: if one grows a field, the card reads the next
    // instance's bytes as this one's. Here they are compared.
    for (nombre, zancada, atributos) in [
        (
            "forma",
            std::mem::size_of::<Forma>(),
            &crate::tarjeta::ATRIBUTOS_FORMA[..],
        ),
        (
            "malla",
            std::mem::size_of::<Vertice>(),
            &crate::tarjeta::ATRIBUTOS_MALLA[..],
        ),
        (
            "letra",
            std::mem::size_of::<Letra>(),
            &crate::tarjeta::ATRIBUTOS_LETRA[..],
        ),
    ] {
        let fin = atributos
            .iter()
            .map(|a| a.offset + a.format.size())
            .max()
            .unwrap_or(0);
        assert!(
            fin <= zancada as u64,
            "{nombre}: the layout reads {fin} bytes out of a {zancada}-byte struct"
        );
        // And the locations are 0, 1, 2... as the shader declares them.
        for (i, a) in atributos.iter().enumerate() {
            assert_eq!(a.shader_location, i as u32, "{nombre}");
        }
    }
}

/// Un contorno con su agujero abierto pasa dos veces por el mismo puente, que
/// es lo que un cortador de orejas puede no digerir: aqui se cuenta el area.
#[test]
fn un_trazo_con_agujero_se_corta_en_triangulos_que_suman_lo_suyo() {
    let area = |t: &Triangulo| (cruz(t.0, t.1, t.2) / 2.0).abs();
    let aro = "M 50 0 A 50 50 0 1 1 49.9 0 Z M 50 25 A 25 25 0 1 0 50.1 25 Z";
    let trozos = crate::trazo::puntos(aro, (0.0, 0.0, 200.0, 200.0));
    let v = crate::trazo::relleno(trozos.into_iter().map(|(p, _)| p).collect());
    assert_eq!(v.len(), 1);
    let suma: f32 = v.iter().flat_map(|p| triangula(p)).map(|t| area(&t)).sum();
    let justa = std::f32::consts::PI * (100.0f32.powi(2) - 50.0f32.powi(2));
    assert!((suma / justa - 1.0).abs() < 0.02, "{suma} y no {justa}");
}
