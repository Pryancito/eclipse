use super::cursor_blit::{cursor_read_columns, cursor_read_rows};

/// The byte range a CLFLUSH loop over `[start, start + len)` actually
/// evicts: whole 64-byte lines, so it reaches down to the line containing
/// `start` and up to the one containing the last byte.
fn flushed_lines(start: usize, len: usize) -> (usize, usize) {
    assert!(len > 0);
    (start - start % 64, (start + len).div_ceil(64) * 64)
}

/// Bytes `blit_cursor_patch` / `restore_rect` read on row `r`, given the
/// rect they were handed: the window `cursor_read_columns` gives, which is
/// what the patch's own read loop walks.
fn read_span(row: usize, stride_px: usize, x: i32, w: u32, pitch_px: u32) -> (usize, usize) {
    let (ex, ew) = cursor_read_columns(x, w, pitch_px);
    let start = (row * stride_px + ex as usize) * 4;
    (start, start + ew as usize * 4)
}

/// Bytes the invalidate covers on row `r` for the rect it was handed.
fn sync_span(row: usize, stride_px: usize, x: u32, w: u32) -> (usize, usize) {
    let start = (row * stride_px + x as usize) * 4;
    (start, start + w as usize * 4)
}

/// Strides that are NOT a multiple of 16 pixels are the interesting ones:
/// there the row base is not 64-byte aligned, so widening x to the
/// write-combining boundary walks into cache lines the unexpanded rect
/// never touched. 1366 is the classic panel width (5464 bytes = 8 mod 16).
const STRIDES: [usize; 4] = [1366, 1367, 1376, 1920];
const CURSOR_W: u32 = 64;

/// What the production invalidate in front of a cursor patch flushes --
/// `cursor_read_rows`, the walk `dma_sync_cursor_read` hands the cache op --
/// covers every byte the patch reads, row by row, including a pointer
/// hanging off the left edge and one reaching the pitch. This used to
/// compute the "fixed" invalidate with `expand_x_for_wc` inside the test,
/// so it could not fail whatever production flushed.
#[test]
fn the_invalidate_covers_every_column_the_cursor_blit_reads() {
    for stride in STRIDES {
        let pitch_px = stride as u32;
        let fb_h = 40u32;
        let fb_size = stride * fb_h as usize * 4;
        let xs = (-20..48i32).chain([pitch_px as i32 - 70, pitch_px as i32 - 40]);
        for x in xs {
            let y = 1i32;
            let rows = [1usize, 2, 7, 33];
            let mut flushed = alloc::vec::Vec::new();
            cursor_read_rows(
                fb_size,
                stride,
                (x, y, CURSOR_W, 33),
                pitch_px,
                fb_h,
                |off, len| flushed.push(flushed_lines(off, len)),
            );
            for row in rows {
                let (rd0, rd1) = read_span(row, stride, x, CURSOR_W, pitch_px);
                let (f0, f1) = flushed[row - y as usize];
                assert!(
                    f0 <= rd0 && f1 >= rd1,
                    "stride={} x={} row={}: flushed [{},{}) does not cover read [{},{})",
                    stride,
                    x,
                    row,
                    f0,
                    f1,
                    rd0,
                    rd1
                );
            }
        }
    }
}

/// The bug this replaced: invalidating the rect as asked for, while the
/// blit reads the widened one. On a stride that is not a multiple of 16
/// pixels there are rows where the flushed lines fall short -- those are
/// the columns that came back as stale cache and got painted to screen.
#[test]
fn the_unexpanded_invalidate_left_columns_unflushed() {
    let mut short = 0;
    for stride in STRIDES {
        let pitch_px = stride as u32;
        for x in 0..48u32 {
            for row in 0..64usize {
                let (rd0, rd1) = read_span(row, stride, x as i32, CURSOR_W, pitch_px);
                // What the old code invalidated: the rect as handed in.
                let (sy0, sy1) = sync_span(row, stride, x, CURSOR_W);
                let (f0, f1) = flushed_lines(sy0, sy1 - sy0);
                if f0 > rd0 || f1 < rd1 {
                    short += 1;
                }
            }
        }
    }
    assert!(
        short > 0,
        "expected the unexpanded invalidate to fall short somewhere; \
         if this fires, the widening is no longer load-bearing"
    );
}
