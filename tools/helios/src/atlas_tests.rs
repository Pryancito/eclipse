//! The packing, checked on a machine with no card.

use super::*;

#[test]
fn a_glyph_asked_for_twice_is_stored_once() {
    let mut e = Estanteria::nueva(64);
    let a = e.mete(16, 'a', 10, 20).unwrap();
    let b = e.mete(16, 'a', 10, 20).unwrap();
    assert_eq!(a, b);
    assert_eq!(e.cuantas(), 1);
    assert_eq!(e.busca(16, 'a'), Some(a));
    // The SAME letter at another size is another glyph, because it is
    // rasterised at that size and not scaled.
    assert_ne!(e.mete(32, 'a', 20, 40).unwrap(), a);
    assert!(e.busca(32, 'a').is_some());
    assert_eq!(e.busca(8, 'a'), None);
}

#[test]
fn glyphs_fill_a_row_and_then_start_the_next_one() {
    let mut e = Estanteria::nueva(100);
    let a = e.mete(10, 'a', 40, 12).unwrap();
    let b = e.mete(10, 'b', 40, 12).unwrap();
    assert_eq!((a.x, a.y), (0, 0));
    assert_eq!((b.x, b.y), (40, 0));
    // 40 + 40 + 40 > 100: the third starts a shelf under the tallest of the
    // row above.
    let c = e.mete(10, 'c', 40, 12).unwrap();
    assert_eq!((c.x, c.y), (0, 12));
}

#[test]
fn a_tall_glyph_raises_the_shelf_for_the_whole_row() {
    let mut e = Estanteria::nueva(100);
    e.mete(10, 'a', 40, 12).unwrap();
    e.mete(10, 'b', 40, 30).unwrap();
    let c = e.mete(10, 'c', 40, 12).unwrap();
    assert_eq!(c.y, 30, "under the tallest of the row, not the first");
}

#[test]
fn what_cannot_fit_says_so_instead_of_overlapping_something() {
    let mut e = Estanteria::nueva(64);
    assert_eq!(e.mete(10, 'a', 65, 10), None, "wider than the texture");
    assert_eq!(e.mete(10, 'b', 10, 65), None, "taller than the texture");
    // Fill it to the brim and the next one is refused rather than written
    // over a glyph somebody is still drawing with.
    for (i, ch) in ('a'..='z').enumerate() {
        let _ = e.mete(10, ch, 64, 10);
        let _ = i;
    }
    assert_eq!(e.mete(10, '!', 64, 10), None);
    e.vacia();
    assert_eq!(e.cuantas(), 0);
    assert!(e.mete(10, '!', 64, 10).is_some(), "emptying makes room");
    assert_eq!(e.busca(10, 'a'), None, "and forgets what was there");
}

#[test]
fn the_cell_a_glyph_is_drawn_in_is_the_one_the_cpu_painter_uses() {
    for px in [8u32, 16, 24, 100] {
        let (c, alto) = celda_de(px);
        // Same advance as `Canvas::px_advance`, which is what every layout in
        // `pintor.rs` and in the instruction given to the model assumes.
        assert_eq!(
            c.width,
            (px as f32 * lunarbar::draw::TEXT_ADVANCE).round().max(1.0)
        );
        assert_eq!(c.em, px as f32);
        assert_eq!(c.baseline, px as f32 * lunarbar::draw::TEXT_BASELINE);
        // Room under the baseline for a descender.
        assert!(alto > px, "{px}: {alto}");
        assert!(alto as f32 >= c.baseline, "{px}");
    }
    // Zero never reaches here, and if it did it would not ask for a zero-wide
    // texture.
    let (c, alto) = celda_de(0);
    assert!(c.width >= 1.0 && alto >= 1);
}
