//! The cursor compositor: the patch blit, the blend into the scanout and
//! the repaint from the panel copy. Out of `drm.rs` for its size ceiling.

use super::*;

/// Largest distance from the origin a pointer coordinate is kept at. The
/// MODE_CURSOR ioctls take any `i32`; a pointer that far off the panel is as
/// invisible as one at this limit (no panel is 32768 pixels wide, and the
/// image is at most 64x64), and every rect sum below then stays far from
/// `i32` overflow. It is also the signed 16-bit range the display engine's
/// cursor position registers hold, so the hardware plane is handed a value
/// that does not wrap back on screen.
pub(crate) const CURSOR_COORD_LIMIT: i32 = 1 << 15;

/// A pointer coordinate from userspace, clamped to
/// `[-CURSOR_COORD_LIMIT, CURSOR_COORD_LIMIT - 1]`. Values a panel can show
/// are returned unchanged.
pub(crate) fn clamp_cursor_coord(v: i32) -> i32 {
    v.clamp(-CURSOR_COORD_LIMIT, CURSOR_COORD_LIMIT - 1)
}

/// End of the span `[start, start + len)`, saturating at `i32::MAX`. The one
/// sum every cursor window derivation uses, so an extreme origin cannot panic
/// (overflow checks) or wrap into a window on screen (release builds).
pub(crate) fn span_end(start: i32, len: u32) -> i32 {
    let end = start as i64 + len as i64;
    end.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

/// Move the software pointer on the panel WITHOUT reading the client's
/// framebuffer: erase it by putting back what it was covering, and draw it over
/// what the panel itself holds at the new position.
///
/// This is the fix for the black rectangles. See [`CursorUnder`] for what went
/// wrong and why the panel is the only honest source for a pointer move: the
/// client's buffer stopped being the frame on screen the moment the compositor
/// started the next one in it, which our present invites it to do.
///
/// Returns false, having touched nothing, when the panel cannot be read back --
/// anything but ARGB8888, see [`DisplayScheme::read_into`] -- in which case the
/// caller's older read-from-the-client path runs. That is what such a panel has
/// today, and it is not one any machine this kernel runs on has: a UEFI GOP,
/// virtio-gpu and an NVIDIA BAR1 aperture are all 32-bit.
pub(super) fn repaint_cursor_from_panel(
    display: &dyn DisplayScheme,
    old_drawn: Option<(i32, i32, u32, u32)>,
    new: Option<(i32, i32, u32, u32, &[u32])>,
) -> bool {
    if cursor_from_client() || !display.fb_readable() {
        return false;
    }
    // Take the pointer off the panel first, and only from the save: the panel at
    // the old rect holds the pointer BLENDED over the scene, and an opaque
    // pointer pixel cannot be un-blended. Erasing before reading is also what
    // lets the draw below read the panel at all -- when the two rects overlap,
    // reading first would capture the old pointer and blend the new one over it,
    // baking a trail in.
    {
        let mut u = CURSOR_UNDER.lock();
        // Only while `drawn` still describes what the save was taken for. See
        // [`CursorUnder::for_cursor`].
        if u.for_cursor == old_drawn {
            if let Some((x, y, w, h)) = u.rect {
                // `px` holds exactly `w * h` pixels, `w` per row: `save_cursor_under`
                // wrote it from the window it is describing.
                display.blit_from(x, y, &u.px, w as usize, w, h);
            }
        }
        u.rect = None;
        u.for_cursor = None;
    }
    let Some((cx, cy, cw, ch, bmp)) = new else {
        return true;
    };
    let info = display.info();
    // The window the blit will write: clipped to the panel and widened to the
    // write-combining boundary. `read_into` clamps a window exactly as
    // `blit_from` does, so what is read back is what will be written -- which is
    // the property the restore above depends on.
    let y0 = cy.max(0);
    let y1 = span_end(cy, ch).min(info.height as i32);
    let x0 = cx.max(0) as u32;
    let x1 = span_end(cx, cw).max(0) as u32;
    let (wx, ww) = expand_x_for_wc(x0, x1.saturating_sub(x0), info.pitch() / 4);
    if y1 <= y0 || ww == 0 {
        // Wholly off screen. Nothing is drawn and nothing is covered, which the
        // erase above has already recorded.
        return true;
    }
    let rows = (y1 - y0) as usize;
    let tw = ww as usize;
    let need = tw.saturating_mul(rows);
    let mut slot = CURSOR_PATCH.lock();
    if slot.len() < need {
        slot.resize(need, 0);
    }
    let patch = &mut slot[..need];
    if !display.read_into(wx, y0 as u32, patch, tw, ww, rows as u32) {
        // The window is there but the panel would not give it up. Leave the
        // pointer undrawn rather than compose over whatever the scratch buffer
        // held from the last move, which is a stale square of an older frame --
        // the same rule the `rows` bookkeeping in `blit_cursor_patch` follows.
        return true;
    }
    save_cursor_under((wx, y0 as u32, tw, rows), patch, (cx, cy, cw, ch));
    blend_cursor_into(patch, (wx as i32, y0, tw, rows), (cx, cy, cw, ch), bmp);
    display.blit_from(wx, y0 as u32, patch, tw, ww, rows as u32);
    true
}

/// Copy `patch` of the CRTC fb, blend the cursor into it in RAM, blit once.
#[allow(clippy::too_many_arguments)]
pub(super) fn blit_cursor_patch(
    display: &dyn DisplayScheme,
    pixels: &[u32],
    src_stride: usize,
    fw: u32,
    fh: u32,
    px: i32,
    py: i32,
    pw: u32,
    ph: u32,
    cx: i32,
    cy: i32,
    cw: u32,
    ch: u32,
    bmp: &[u32],
    copied: Option<(u32, u32, u32, u32)>,
) {
    if src_stride == 0 || pw == 0 || ph == 0 {
        return;
    }
    let dinfo = display.info();
    let pitch_px = image_pitch_px(src_stride, dinfo.pitch() / 4, dinfo.width, fw);
    let x0 = px.max(0) as u32;
    let y0 = py.max(0);
    let x1 = span_end(px, pw).max(0) as u32;
    let y1 = span_end(py, ph).min(fh as i32);
    let width = x1.saturating_sub(x0);
    if y1 <= y0 || width == 0 {
        return;
    }
    let (x0, tw_u) = cursor_read_columns(px, pw, pitch_px);
    if tw_u == 0 {
        return;
    }
    // Everything the pointer was drawn into, which is wider than what this
    // framebuffer covers when the client's is smaller than the mode. Asked before
    // `CURSOR_PATCH` is taken so the two locks keep their order (PATCH then
    // UNDER): this call holds only UNDER.
    let (x0, y0, tw_u, wide_rows) = match widen_window_to_what_was_drawn(
        (x0, y0.max(0) as u32, tw_u as usize, (y1 - y0) as usize),
        (cx, cy, cw, ch),
        copied,
        dinfo.pitch() / 4,
        dinfo.height,
    ) {
        Some((sx, sy, sw, sh)) => {
            #[cfg(test)]
            CURSOR_WINDOWS_WIDENED.fetch_add(1, Ordering::Relaxed);
            (sx, sy as i32, sw as u32, Some(sh))
        }
        None => (x0, y0, tw_u, None),
    };
    let x0 = x0 as i32;
    let tw = tw_u as usize;
    let th = wide_rows.unwrap_or((y1 - y0) as usize);
    let need = tw.saturating_mul(th);
    let mut slot = CURSOR_PATCH.lock();
    if slot.len() < need {
        slot.resize(need, 0);
    }
    let patch = &mut slot[..need];
    // The background the pointer goes on top of, from two sources chosen by
    // geometry and not by trust -- [`patch_outside_copy_from_save`] says why. The
    // save goes first, for the whole window, so the buffer only has to fill the
    // part this present made the panel equal to it.
    let from_save = match copied {
        Some(rect) => patch_outside_copy_from_save(
            patch,
            (x0 as u32, y0 as u32, tw, th),
            (cx, cy, cw, ch),
            rect,
        ),
        None => 0,
    };
    #[cfg(test)]
    CURSOR_PX_FROM_SAVE.store(from_save, Ordering::Relaxed);
    // Rows actually sourced. CURSOR_PATCH is scratch REUSED across moves, so a row
    // nothing could fill still holds the previous patch's pixels -- blitting `th`
    // rows unconditionally would paint that onto the screen as a stale square.
    let mut rows = 0usize;
    if from_save > 0 {
        // The save filled every pixel outside the copied rectangle, and the
        // rectangle itself is inside what the framebuffer covers, so the whole
        // window has its background and only its copied part comes from the
        // buffer.
        rows = th;
        let (rx, ry, rw, rh) = copied.expect("from_save > 0 needs a copied rect");
        let bx0 = rx.max(x0 as u32);
        let bx1 = (rx + rw).min(x0 as u32 + tw as u32);
        let by0 = ry.max(y0 as u32);
        let by1 = (ry + rh).min(y0 as u32 + th as u32);
        for y in by0..by1 {
            let src_off = (y as usize)
                .saturating_mul(src_stride)
                .saturating_add(bx0 as usize);
            let n = (bx1.saturating_sub(bx0) as usize)
                .min(src_stride.saturating_sub(bx0 as usize))
                .min(pixels.len().saturating_sub(src_off));
            if n == 0 {
                continue;
            }
            let dst_off = (y - y0 as u32) as usize * tw + (bx0 - x0 as u32) as usize;
            patch[dst_off..dst_off + n].copy_from_slice(&pixels[src_off..src_off + n]);
        }
    } else {
        for r in 0..th {
            let src_y = y0 as usize + r;
            let src_off = src_y.saturating_mul(src_stride).saturating_add(x0 as usize);
            let dst_off = r * tw;
            let n = tw.min(pixels.len().saturating_sub(src_off));
            if n < tw {
                break;
            }
            rows = r + 1;
            patch[dst_off..dst_off + n].copy_from_slice(&pixels[src_off..src_off + n]);
        }
    }
    if rows == 0 {
        // Nothing was drawn, so nothing is covered. Said explicitly because a
        // save left over from the previous position would otherwise be restored
        // onto a panel this pointer is not on -- a stale square, which is the
        // defect the `rows` bookkeeping above exists to avoid causing.
        forget_cursor_under();
        return;
    }
    // Save what the pointer is about to cover BEFORE blending it in, so the next
    // move can put it back instead of asking the client's framebuffer what used
    // to be there. See [`CursorUnder`].
    //
    // These are the panel's own pixels whatever the client did, and not because
    // the buffer is trustworthy: the blit below writes this whole window to the
    // panel, so the panel is MADE to hold what was just saved. On a pointer move,
    // where nothing writes the window first, that guarantee is gone -- which is
    // the whole difference between this path and `repaint_cursor_from_panel`.
    save_cursor_under(
        (x0 as u32, y0 as u32, tw, rows),
        &patch[..rows * tw],
        (cx, cy, cw, ch),
    );
    blend_cursor_into(patch, (x0, y0, tw, rows), (cx, cy, cw, ch), bmp);
    display.blit_from(x0 as u32, y0 as u32, patch, tw, tw as u32, rows as u32);
}

/// Blend the pointer bitmap over `patch`, a `tw` x `rows` window of the scene
/// whose top-left corner is at `(x0, y0)` on screen.
///
/// wlroots renders cursors with premultiplied alpha, so the operator is
/// `out = src + dst * (255 - a) / 255`; fully transparent pixels are skipped and
/// fully opaque ones are written without reading what they cover. One function
/// and not two because the pointer is composited from two different sources --
/// the frame a present is putting up, and the panel itself on a move -- and a
/// blend written out twice is a blend that can disagree with itself.
pub(super) fn blend_cursor_into(
    patch: &mut [u32],
    window: (i32, i32, usize, usize),
    cursor: (i32, i32, u32, u32),
    bmp: &[u32],
) {
    let (x0, y0, tw, rows) = window;
    let (cx, cy, cw, ch) = cursor;
    // The contract, checked once rather than per pixel: both callers size the
    // patch as `tw * rows` exactly, and a smaller one would have the blend run
    // off the end of it.
    if patch.len() < tw.saturating_mul(rows) {
        return;
    }
    for r in 0..rows {
        let dst_off = r * tw;
        // In i64: the window is on the panel but `cy` can be far off it.
        let cr = (y0 as i64 + r as i64) - cy as i64;
        if cr < 0 || cr >= ch as i64 {
            continue;
        }
        let bmp_row = cr as usize * cw as usize;
        for c in 0..tw {
            let cc = (x0 as i64 + c as i64) - cx as i64;
            if cc < 0 || cc >= cw as i64 {
                continue;
            }
            let si = bmp_row + cc as usize;
            if si >= bmp.len() {
                break;
            }
            let s = bmp[si];
            let a = s >> 24;
            if a == 0 {
                continue;
            }
            let di = dst_off + c;
            patch[di] = if a == 0xff {
                s | 0xFF00_0000
            } else {
                let d = patch[di];
                let inv = 255 - a;
                let (sr, sg, sb) = ((s >> 16) & 0xff, (s >> 8) & 0xff, s & 0xff);
                let (dr, dg, db) = ((d >> 16) & 0xff, (d >> 8) & 0xff, d & 0xff);
                let or = (sr + dr * inv / 255).min(0xff);
                let og = (sg + dg * inv / 255).min(0xff);
                let ob = (sb + db * inv / 255).min(0xff);
                0xFF00_0000 | (or << 16) | (og << 8) | ob
            };
        }
    }
}

/// Ask the cards whose display engine may have the pointer's plane, until
/// one says yes: the kernel's cards, in the kernel's order, and then the
/// card with the monitor when a process drives it (`udrv-nvidia`'s console
/// GPU), which the kernel's device list does not hold. With nvidia-modeset
/// flipping that card to the compositor's own buffers, its cursor plane is
/// the only pointer there is: the software one is drawn into a console
/// nobody is looking at.
///
/// Only that one of a process's cards: the plane is the monitor's card's,
/// and each card asked is a call to its driver, on every pointer motion.
pub(super) fn cursor_plane(mut ask: impl FnMut(&dyn DrmScheme) -> bool) -> bool {
    if kernel_hal::drivers::all_drm()
        .as_vec()
        .iter()
        .any(|d| ask(&**d))
    {
        return true;
    }
    served_panel_card().is_some_and(|card| ask(&*card))
}

/// The card with the monitor, when it is one a process drives and its
/// cursor plane may be offered the pointer (`card::cursor_plane_offered`).
fn served_panel_card() -> Option<Arc<dyn DrmScheme>> {
    use crate::fs::devfs::served::card;
    let panel = get_display_driver()?;
    let served = card::served_snapshot()
        .iter()
        .flatten()
        .any(|card| Arc::ptr_eq(card, &panel));
    (served && card::cursor_plane_offered(&*panel)).then_some(panel)
}

/// The card whose cursor plane had the pointer is gone: its driver was a
/// process, and that process is (`served::card::ServedCard::gone`). The
/// kernel draws the pointer again from its next motion; left as it was, it
/// would stand down for a plane no card shows, until the compositor next
/// set an image.
pub(crate) fn pointer_plane_lost() {
    let mut state = DRM_STATE.lock();
    if state.cursor.hw {
        state.cursor.hw = false;
        state.cursor.drawn = None;
    }
}

/// For the tests of what goes with a served card: say whether a cursor
/// plane has the pointer (`Some`), and whether one has.
#[cfg(test)]
pub(crate) fn plane_has_pointer_for_test(set: Option<bool>) -> bool {
    let mut state = DRM_STATE.lock();
    if let Some(has) = set {
        state.cursor.hw = has;
    }
    state.cursor.hw
}

/// The columns [`blit_cursor_patch`] reads for a pointer window at
/// `[x, x + w)`: clipped at 0, then widened to the write-combining boundary
/// and up to `pitch_px` ([`expand_x_for_wc`]).
///
/// The one derivation of that window: the patch reads it, and every
/// FromDevice invalidate in front of a patch covers it through
/// [`dma_sync_cursor_read`], which takes the pointer's rect and widens it
/// here. Three call sites used to widen (or not) on their own: the hardware
/// flip's composite invalidated the rect as asked for, clipped to the fb's
/// width, while the patch read out to the WC boundary and the pitch -- at a
/// stride that is not a multiple of 16 pixels those are cache lines the
/// unexpanded rect never touches, and the pointer was blended over stale
/// cache.
pub(super) fn cursor_read_columns(x: i32, w: u32, pitch_px: u32) -> (u32, u32) {
    let x0 = x.max(0) as u32;
    let x1 = span_end(x, w).max(0) as u32;
    expand_x_for_wc(x0, x1.saturating_sub(x0), pitch_px)
}

/// The byte runs `(offset, len)` of a buffer of `fb_size` bytes that a
/// FromDevice sync of `rect` covers, one per row, clipped to `fb_w` x `fb_h`
/// and the buffer: what [`dma_sync_cursor_read`] hands the cache
/// invalidate, so a 64x64 pointer does not clflush a megabyte of padding.
pub(super) fn gem_rect_rows(
    fb_size: usize,
    stride_px: usize,
    (x, y, w, h): (i32, i32, u32, u32),
    fb_w: u32,
    fb_h: u32,
    mut each: impl FnMut(usize, usize),
) {
    if stride_px == 0 || w == 0 || h == 0 {
        return;
    }
    let x0 = x.max(0) as usize;
    let y0 = y.max(0) as usize;
    let x1 = span_end(x, w).min(fb_w as i32).max(0) as usize;
    let y1 = span_end(y, h).min(fb_h as i32).max(0) as usize;
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let row_bytes = (x1 - x0).saturating_mul(4);
    for row in y0..y1 {
        let byte_off = row
            .saturating_mul(stride_px)
            .saturating_add(x0)
            .saturating_mul(4);
        if byte_off >= fb_size {
            break;
        }
        each(byte_off, row_bytes.min(fb_size.saturating_sub(byte_off)));
    }
}

/// The byte runs the invalidate in front of a cursor patch over the pointer
/// rect `rect` covers: [`cursor_read_columns`] of it, row by row.
pub(super) fn cursor_read_rows(
    fb_size: usize,
    stride_px: usize,
    (x, y, w, h): (i32, i32, u32, u32),
    pitch_px: u32,
    fb_h: u32,
    each: impl FnMut(usize, usize),
) {
    let (ex, ew) = cursor_read_columns(x, w, pitch_px);
    gem_rect_rows(
        fb_size,
        stride_px,
        (ex as i32, y, ew, h),
        pitch_px,
        fb_h,
        each,
    );
}

/// FromDevice invalidate of what a cursor patch over the pointer rect
/// `rect` will read ([`cursor_read_rows`]), through the WB physmap alias at
/// `vaddr` of a GEM the GPU writes.
pub(super) fn dma_sync_cursor_read(
    vaddr: usize,
    fb_size: usize,
    stride_px: usize,
    rect: (i32, i32, u32, u32),
    pitch_px: u32,
    fb_h: u32,
) {
    cursor_read_rows(fb_size, stride_px, rect, pitch_px, fb_h, |off, len| {
        zcore_drivers::utils::dma_sync::dma_sync_wb_from_device(vaddr + off, len)
    });
}
