use super::{rects_overlap, union_i32};

#[test]
fn touching_rectangles_do_not_overlap() {
    // Adjacent, sharing an edge: repainting one cannot disturb the other.
    assert!(!rects_overlap(0, 0, 10, 10, 10, 0, 10, 10));
    assert!(!rects_overlap(0, 0, 10, 10, 0, 10, 10, 10));
    // One pixel of genuine intersection does.
    assert!(rects_overlap(0, 0, 10, 10, 9, 9, 10, 10));
    // Fully contained.
    assert!(rects_overlap(0, 0, 100, 100, 40, 40, 10, 10));
    // An empty rectangle overlaps nothing, including itself.
    assert!(!rects_overlap(0, 0, 0, 10, 0, 0, 10, 10));
    assert!(!rects_overlap(0, 0, 10, 0, 0, 0, 10, 10));
}

/// A cursor can be partly off the left or top edge, so these coordinates
/// are genuinely negative and the union has to keep them.
#[test]
fn a_union_covers_both_rectangles_including_negative_origins() {
    assert_eq!(union_i32(0, 0, 10, 10, 20, 20, 10, 10), (0, 0, 30, 30));
    assert_eq!(union_i32(-5, -5, 10, 10, 0, 0, 10, 10), (-5, -5, 15, 15));
    // Identical rectangles union to themselves.
    assert_eq!(union_i32(7, 9, 3, 4, 7, 9, 3, 4), (7, 9, 3, 4));
    // The union is symmetric.
    assert_eq!(
        union_i32(-3, 12, 8, 2, 40, -1, 5, 60),
        union_i32(40, -1, 5, 60, -3, 12, 8, 2)
    );
}

/// The property that matters: whatever the union returns must contain both
/// inputs, or the repaint misses pixels the cursor moved over.
#[test]
fn the_union_contains_both_inputs() {
    let cases = [
        (0i32, 0i32, 64u32, 64u32),
        (-32, -32, 64, 64),
        (1900, 1050, 64, 64),
        (10, 10, 1, 1),
    ];
    for a in cases {
        for b in cases {
            let (ux, uy, uw, uh) = union_i32(a.0, a.1, a.2, a.3, b.0, b.1, b.2, b.3);
            for r in [a, b] {
                assert!(ux <= r.0, "union left {} > {}", ux, r.0);
                assert!(uy <= r.1, "union top {} > {}", uy, r.1);
                assert!(
                    ux + uw as i32 >= r.0 + r.2 as i32,
                    "union right {} < {}",
                    ux + uw as i32,
                    r.0 + r.2 as i32
                );
                assert!(
                    uy + uh as i32 >= r.1 + r.3 as i32,
                    "union bottom {} < {}",
                    uy + uh as i32,
                    r.1 + r.3 as i32
                );
            }
        }
    }
}

use super::cursor_blit::{
    blend_cursor_into, clamp_cursor_coord, cursor_read_columns, gem_rect_rows, span_end,
    CURSOR_COORD_LIMIT,
};

/// The MODE_CURSOR ioctls take any i32, so these are the coordinates the
/// rect arithmetic has to survive.
const EXTREMES: [i32; 8] = [
    i32::MIN,
    i32::MIN + 1,
    -CURSOR_COORD_LIMIT - 1,
    -64,
    0,
    CURSOR_COORD_LIMIT,
    i32::MAX - 1,
    i32::MAX,
];

#[test]
fn span_end_saturates_instead_of_overflowing() {
    assert_eq!(span_end(10, 64), 74);
    assert_eq!(span_end(-64, 64), 0);
    assert_eq!(span_end(i32::MAX, 64), i32::MAX);
    assert_eq!(span_end(i32::MAX - 10, 64), i32::MAX);
    assert_eq!(span_end(i32::MIN, 64), i32::MIN + 64);
    // A length past i32::MAX must not wrap negative.
    assert_eq!(span_end(0, u32::MAX), i32::MAX);
    assert_eq!(span_end(i32::MIN, u32::MAX), i32::MAX);
}

#[test]
fn cursor_coordinates_a_panel_can_show_are_not_clamped() {
    for v in [-64, -1, 0, 1, 1365, 1919, 3839, 7679, 16383] {
        assert_eq!(clamp_cursor_coord(v), v);
    }
    assert_eq!(clamp_cursor_coord(i32::MIN), -CURSOR_COORD_LIMIT);
    assert_eq!(clamp_cursor_coord(i32::MAX), CURSOR_COORD_LIMIT - 1);
    // Off-screen stays off-screen: no wrap back into view.
    assert!(clamp_cursor_coord(i32::MAX) > 16384);
    assert!(clamp_cursor_coord(i32::MIN) < -64);
}

/// The old-rect expansion (one pixel each side), the union and the overlap
/// test at every pair of extreme origins: no panic, and the union still
/// holds both rects.
#[test]
fn union_and_overlap_survive_extreme_origins() {
    for &ax in &EXTREMES {
        for &bx in &EXTREMES {
            for &y in &[i32::MIN, 0, i32::MAX] {
                let a = (ax.saturating_sub(1), y.saturating_sub(1), 66u32, 66u32);
                let b = (bx, y, 64u32, 64u32);
                let _ = rects_overlap(a.0, a.1, a.2, a.3, b.0, b.1, b.2, b.3);
                let (ux, uy, uw, uh) = union_i32(a.0, a.1, a.2, a.3, b.0, b.1, b.2, b.3);
                for r in [a, b] {
                    assert!(ux <= r.0 && uy <= r.1);
                    assert!(ux as i64 + uw as i64 >= span_end(r.0, r.2) as i64);
                    assert!(uy as i64 + uh as i64 >= span_end(r.1, r.3) as i64);
                }
            }
        }
    }
}

/// Whatever the origin, the read window and the cache-invalidate runs never
/// leave the framebuffer.
#[test]
fn cursor_windows_never_leave_the_framebuffer() {
    let (fb_w, fb_h, stride) = (1366u32, 768u32, 1376usize);
    let fb_size = stride * fb_h as usize * 4;
    for &x in &EXTREMES {
        for &y in &EXTREMES {
            for &(w, h) in &[(64u32, 64u32), (1, 1), (u32::MAX, u32::MAX)] {
                let (cx, cw) = cursor_read_columns(x, w, stride as u32);
                // An empty window may start anywhere: nothing is read from it.
                assert!(
                    cw == 0 || cx as u64 + cw as u64 <= stride as u64,
                    "columns at x={}",
                    x
                );
                gem_rect_rows(fb_size, stride, (x, y, w, h), fb_w, fb_h, |off, len| {
                    assert!(off + len <= fb_size, "run at ({}, {})", x, y);
                });
            }
        }
    }
}

/// The blend computes the cursor row and column as window minus cursor
/// origin; with the cursor far off the window that difference is what used
/// to overflow. Nothing of the cursor lands in the window either.
#[test]
fn blending_a_far_away_cursor_touches_nothing() {
    let bmp = [0xFF00_00FFu32; 64 * 64];
    for &cx in &EXTREMES {
        for &cy in &EXTREMES {
            let mut patch = [0x1111_1111u32; 16 * 4];
            blend_cursor_into(&mut patch, (0, 0, 16, 4), (cx, cy, 64, 64), &bmp);
            let inside = (cx..span_end(cx, 64)).contains(&0) && (cy..span_end(cy, 64)).contains(&0);
            if !inside {
                assert!(
                    patch.iter().all(|&p| p == 0x1111_1111),
                    "cursor at ({}, {})",
                    cx,
                    cy
                );
            }
        }
    }
}
