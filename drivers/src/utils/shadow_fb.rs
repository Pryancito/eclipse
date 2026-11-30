//! A double-buffered ("shadow") framebuffer for the graphic console.
//!
//! All console drawing happens into a CPU-side ARGB8888 buffer kept in normal,
//! cached RAM, which is cheap to both read and write. Dirty regions are then
//! pushed to the real display / GPU framebuffer in bulk via
//! [`DisplayScheme::blit_from`] followed by a single
//! [`DisplayScheme::flush`].
//!
//! Console dirty-rects live here (cached RAM → GOP). KMS `DIRTYFB` also
//! honours clip rects, but expands them to 64-byte write-combining lines
//! so a partial BAR1 store cannot smear neighbouring pixels.
//!
//! This avoids the two patterns that make a naive framebuffer console crawl on
//! real hardware:
//!  * per-pixel MMIO writes through the PCI BAR aperture, and
//!  * reading back VRAM during console scrolling (uncached/write-combining GPU
//!    memory is extremely slow to read).
//!
//! The same abstraction serves both backends equally: an NVIDIA GPU receives
//! the bulk blit straight into its BAR-mapped VRAM, while a virtio-gpu device
//! receives it into its host-shared framebuffer and the trailing `flush`
//! triggers the host transfer.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use lock::{HeldByCurrentCpu, Mutex};

use crate::scheme::DisplayScheme;

/// Inclusive-exclusive dirty bounding box in pixels: `[x0, y0, x1, y1)`.
type DirtyRect = (usize, usize, usize, usize);

struct ShadowInner {
    /// ARGB8888 pixels, row-major, `width` pixels per row.
    data: Vec<u32>,
    /// Smallest rectangle covering everything changed since the last present,
    /// or `None` when the shadow and the real framebuffer are in sync.
    dirty: Option<DirtyRect>,
    /// Pixel rectangle `(x, y, w, h)` where the inverted text cursor was last
    /// drawn directly to the device, so it can be erased on the next present.
    prev_cursor: Option<DirtyRect>,
}

/// `held_by_current_cpu` is a constant `false` on the host (the vendored lock
/// only tracks holders on `target_os = "none"`), so the re-entry arm of
/// [`ShadowFramebuffer::lock_inner`] needs a seam the tests can set: a
/// per-thread flag standing in for "this CPU is mid-draw and holds the lock".
#[cfg(test)]
extern crate std;
#[cfg(test)]
std::thread_local! {
    // `true` = the current thread already holds the shadow lock.
    static REENTRY_OVERRIDE: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

#[cfg(test)]
fn reentered_for_test() -> bool {
    REENTRY_OVERRIDE.with(|c| c.get())
}

#[cfg(not(test))]
#[inline(always)]
fn reentered_for_test() -> bool {
    false
}

/// A CPU-side shadow of the display framebuffer with dirty-region tracking.
///
/// Interior mutability lets the glyph renderer (which only has shared access
/// through the `DrawTarget`) and the console scroll/fill paths share one
/// buffer. Concurrency is not a concern in practice — the whole graphic console
/// is already serialized behind a single lock — but the internal [`Mutex`]
/// keeps the type `Send + Sync` and the accesses sound.
pub struct ShadowFramebuffer {
    width: usize,
    height: usize,
    inner: Mutex<ShadowInner>,
    /// One presenter at a time, so snapshots reach the device in order. A
    /// plain (non IRQ-disabling) spinlock that is only ever `try_lock`ed:
    /// held across the device blit, never spun on -- see [`Self::present`].
    ///
    /// It guards the presenter's scratch buffers as well as the ordering,
    /// because they are the same thing: only the one presenter holding this
    /// lock ever touches them. See [`PresentScratch`].
    blit_lock: spin::Mutex<PresentScratch>,
}

/// The buffers a present copies the shadow into before handing them to the
/// device, kept alive between presents and reused in place.
///
/// They used to be three fresh `Vec`s per present, and a full-screen one is
/// the whole framebuffer: a VT switch repaints everything, so
/// `present_with_cursor` asked the kernel heap for `width * height * 4` bytes
/// -- 4 MiB at 1366x768 -- in one contiguous block, ~60 times a second at
/// worst and once per VT switch at least. That request is the one that killed
/// the machine:
///
///     [PANIC] cpu=1 memory allocation of 4196352 bytes failed
///       zcore::lang::alloc_error
///       <ShadowFramebuffer>::present_with_cursor
///       <GraphicConsole>::repaint
///       kernel_hal::common::console::switch_vt_impl
///       __rustc::rust_begin_unwind      <-- a panic was ALREADY running
///
/// Note the frame below the console: the repaint was the panic handler
/// printing its report, so the allocation ran on an exhausted, fragmented
/// heap at the exact moment nothing may fail -- and the OOM replaced the
/// crash report with an OOM report about itself. Everything else on that path
/// is already allocation-free and says so (`StackBuf`, the no-alloc banner
/// formatter in `zCore/src/lang.rs`); the framebuffer present was the hole.
///
/// Reusing the buffers closes it: the capacity is taken once, early, while
/// the heap is healthy, and every later present is `clear` + `extend_from_slice`
/// into memory that is already there. It also drops a 4 MiB alloc/free pair
/// out of the console's steady state.
#[derive(Default)]
struct PresentScratch {
    /// The dirty content rectangle.
    dirty: Vec<u32>,
    /// The cell the cursor is being erased from.
    erase: Vec<u32>,
    /// The cell the cursor is being drawn into.
    draw: Vec<u32>,
}

impl ShadowFramebuffer {
    /// Create a black shadow buffer of `width` x `height` pixels.
    pub fn new(width: usize, height: usize) -> Arc<Self> {
        Arc::new(Self {
            width,
            height,
            inner: Mutex::new(ShadowInner {
                data: vec![0; width.saturating_mul(height)],
                dirty: None,
                prev_cursor: None,
            }),
            blit_lock: spin::Mutex::new(PresentScratch::default()),
        })
    }

    /// Width in pixels.
    #[inline]
    pub fn width(&self) -> usize {
        self.width
    }

    /// Height in pixels.
    #[inline]
    pub fn height(&self) -> usize {
        self.height
    }

    /// The shadow lock, or `None` when **this CPU already holds it**.
    ///
    /// Every drawing entry point goes through here instead of `inner.lock()`.
    /// The lock is an IRQ-disabling ticket mutex, so no interrupt can re-enter
    /// it — but a *fault or panic taken mid-draw* can, and does: the panic
    /// handler prints to the graphic console, and instantiating or clearing a
    /// VT comes straight back in here. A ticket mutex is not re-entrant, so
    /// that second acquire waits, with interrupts off, for a release only this
    /// CPU could perform. The detector caught it exactly:
    ///
    ///     cpu=1 at drivers/src/utils/shadow_fb.rs:161   <- clear, waiting
    ///     HOLDER cpu=1 at drivers/src/utils/shadow_fb.rs:102 <- put_pixels, holding
    ///
    /// one CPU, both ends, while three other cores were busy panicking. Two of
    /// those panics were contained and the system would have survived; this is
    /// what killed it.
    ///
    /// Declining costs some console pixels on a path that is already printing a
    /// crash. Blocking costs the machine, and the crash report with it.
    #[inline]
    fn lock_inner(&self) -> Option<lock::MutexGuard<'_, ShadowInner>> {
        if self.inner.held_by_current_cpu() || reentered_for_test() {
            return None;
        }
        Some(self.inner.lock())
    }

    #[inline]
    fn mark(inner: &mut ShadowInner, x0: usize, y0: usize, x1: usize, y1: usize) {
        inner.dirty = Some(match inner.dirty {
            Some((ax0, ay0, ax1, ay1)) => (ax0.min(x0), ay0.min(y0), ax1.max(x1), ay1.max(y1)),
            None => (x0, y0, x1, y1),
        });
    }

    /// Write a batch of `(x, y, argb)` pixels (used by the glyph renderer).
    ///
    /// Taking an iterator lets a whole glyph be rendered under a single lock.
    ///
    /// `mark` runs per pixel, and folding the box in a local and committing it
    /// once instead was tried and measured: it buys nothing (268.9 ns against
    /// 271.4 for a glyph, inside the noise of either row), so the simpler loop
    /// stays. What a glyph's 1.4 ns per pixel actually goes on is the indexed
    /// store itself -- the multiply, the bounds check and the word -- not the
    /// bounding box. See `benches::draw_one_glyph`.
    pub fn put_pixels(&self, pixels: impl Iterator<Item = (usize, usize, u32)>) {
        let (w, h) = (self.width, self.height);
        let Some(mut g) = self.lock_inner() else {
            return;
        };
        for (x, y, argb) in pixels {
            if x >= w || y >= h {
                continue;
            }
            g.data[y * w + x] = argb;
            Self::mark(&mut g, x, y, x + 1, y + 1);
        }
    }

    /// Fill a rectangle (pixel coordinates) with a single ARGB8888 color.
    pub fn fill_rect(&self, x: usize, y: usize, w: usize, h: usize, argb: u32) {
        let x1 = x.saturating_add(w).min(self.width);
        let y1 = y.saturating_add(h).min(self.height);
        if x >= x1 || y >= y1 {
            return;
        }
        let width = self.width;
        let Some(mut g) = self.lock_inner() else {
            return;
        };
        for yy in y..y1 {
            for px in &mut g.data[yy * width + x..yy * width + x1] {
                *px = argb;
            }
        }
        Self::mark(&mut g, x, y, x1, y1);
    }

    /// Copy a rectangle within the shadow buffer (`memmove` semantics), used for
    /// fast console scrolling entirely in cached RAM.
    pub fn copy_rect(&self, sx: usize, sy: usize, dx: usize, dy: usize, w: usize, h: usize) {
        let w = w
            .min(self.width.saturating_sub(sx))
            .min(self.width.saturating_sub(dx));
        let h = h
            .min(self.height.saturating_sub(sy))
            .min(self.height.saturating_sub(dy));
        if w == 0 || h == 0 {
            return;
        }
        let width = self.width;
        let Some(mut g) = self.lock_inner() else {
            return;
        };
        if dy <= sy {
            for r in 0..h {
                let s = (sy + r) * width + sx;
                let d = (dy + r) * width + dx;
                g.data.copy_within(s..s + w, d);
            }
        } else {
            for r in (0..h).rev() {
                let s = (sy + r) * width + sx;
                let d = (dy + r) * width + dx;
                g.data.copy_within(s..s + w, d);
            }
        }
        Self::mark(&mut g, dx, dy, dx + w, dy + h);
    }

    /// Clear the whole shadow buffer to `argb` and mark it fully dirty.
    pub fn clear(&self, argb: u32) {
        let Some(mut g) = self.lock_inner() else {
            return;
        };
        for px in g.data.iter_mut() {
            *px = argb;
        }
        g.dirty = Some((0, 0, self.width, self.height));
    }

    /// Push the dirty region to the real display and flush it.
    ///
    /// Does nothing when nothing changed since the last present. The dirty
    /// sub-rectangle is copied out of the shadow (cached RAM, cheap) under the
    /// shadow lock and then blitted with the lock RELEASED. The shadow lock is
    /// an IRQ-disabling spinlock, and the blit is the slow part: a full-height
    /// console scroll pushes ~8 MB through the GOP/BAR aperture, which real
    /// hardware serves at tens of MB/s -- holding interrupts off for the
    /// whole copy (as this did) stalled the timer, keyboard and xHCI for
    /// hundreds of milliseconds per scroll and made other CPUs spin IRQ-off on
    /// the same lock. A single [`DisplayScheme::flush`] follows for devices
    /// that need it (virtio-gpu).
    ///
    /// Presents are serialized by [`Self::blit_lock`] so two snapshots can
    /// never reach the device out of order; a presenter that finds it taken
    /// leaves its dirty rectangle in place for the next present instead of
    /// spinning (the timer-tick cursor blink runs in IRQ context on the CPU
    /// that may be mid-blit, so it must never wait).
    pub fn present(&self, display: &dyn DisplayScheme) {
        let Some(mut scratch) = self.blit_lock.try_lock() else {
            return;
        };
        let rect = {
            let Some(mut g) = self.lock_inner() else {
                return;
            };
            self.take_dirty(&mut g, display.fb_write_combining(), &mut scratch.dirty)
        };
        let Some((x, y, w, h)) = rect else {
            return;
        };
        display.blit_from(x as u32, y as u32, &scratch.dirty, w, w as u32, h as u32);
        if display.need_flush() {
            let _ = display.flush();
        }
    }

    /// Present the dirty region and overlay a blinking text cursor.
    ///
    /// `cursor` is the cell to highlight `(col, row)` or `None` to hide it;
    /// `cw`/`ch` are the character cell size in pixels. The cursor is drawn as
    /// an inverted block straight to the device (never stored in the shadow, so
    /// it can be erased cleanly) by reading the cell's pixels from the shadow,
    /// XOR-ing them and blitting them back. Because it is always rebuilt from
    /// the clean shadow, redrawing the same cell is idempotent. Same locking
    /// rules as [`Self::present`]: everything is snapshotted under the shadow
    /// lock, every device write happens with it released.
    pub fn present_with_cursor(
        &self,
        display: &dyn DisplayScheme,
        cursor: Option<(usize, usize)>,
        cw: usize,
        ch: usize,
    ) {
        let Some(mut scratch) = self.blit_lock.try_lock() else {
            return;
        };
        // Split the guard once so the three buffers can be filled independently
        // while the shadow lock is held.
        let PresentScratch {
            dirty: dirty_buf,
            erase: erase_buf,
            draw: draw_buf,
        } = &mut *scratch;

        // Pixel rectangle of the requested cursor cell, clamped to the screen.
        let new_rect = cursor.and_then(|(cx, cy)| {
            let x = (cx * cw).min(self.width);
            let y = (cy * ch).min(self.height);
            let w = cw.min(self.width - x);
            let h = ch.min(self.height - y);
            if w == 0 || h == 0 {
                None
            } else {
                Some((x, y, w, h))
            }
        });

        let (dirty, erase, draw) = {
            let Some(mut g) = self.lock_inner() else {
                return;
            };
            // Only a write-combining aperture gains anything from the
            // widening; on a write-back one it is pure extra bytes -- see
            // [`Self::wc_expand_x`].
            let wc = display.fb_write_combining();
            // 1. The dirty content region.
            let dirty = self.take_dirty(&mut g, wc, dirty_buf);
            // Widen a cell blit to whole write-combining lines, keeping any
            // inversion on the cell's own columns.
            let widen = |rect: DirtyRect| {
                let (x, y, w, h) = rect;
                let (x0, x1) = if wc {
                    Self::wc_expand_x(x, x + w, self.width)
                } else {
                    (x, x + w)
                };
                (x0, y, x1 - x0, h)
            };
            // 2. The previously drawn cursor, if it moved or is hidden.
            let erase = match g.prev_cursor {
                Some(prev) if Some(prev) != new_rect => Some((widen(prev), prev)),
                _ => None,
            };
            // 3. The cursor (inverted) at its new position.
            let draw = new_rect.map(|rect| (widen(rect), rect));
            if let Some((wide, _)) = erase {
                Self::cell_pixels(&g.data, self.width, wide, 0..0, erase_buf);
            }
            if let Some((wide, cell)) = draw {
                let window = cell.0..cell.0 + cell.2;
                Self::cell_pixels(&g.data, self.width, wide, window, draw_buf);
            }
            g.prev_cursor = new_rect;
            (dirty, erase.map(|(w, _)| w), draw.map(|(w, _)| w))
        };

        for (rect, pixels) in [
            (dirty, &*dirty_buf),
            (erase, &*erase_buf),
            (draw, &*draw_buf),
        ] {
            let Some((x, y, w, h)) = rect else {
                continue;
            };
            display.blit_from(x as u32, y as u32, pixels, w, w as u32, h as u32);
        }
        if display.need_flush() {
            let _ = display.flush();
        }
    }

    /// Widen `[x0, x1)` to whole write-combining lines: 16 XRGB8888 pixels are
    /// one 64-byte PCIe burst, and a blit whose left or right edge sits
    /// mid-line makes the aperture flush a half-full combine buffer over the
    /// neighbouring pixels -- leftover squares and stripes.
    ///
    /// The console needs this more than anything else on the machine and had no
    /// equivalent at all (the DRM present path has `expand_x_for_wc`). A text
    /// cell is 9 px = 36 bytes wide, so column *c* starts at byte `36 * c`,
    /// which is a multiple of 64 only every sixteenth column: virtually every
    /// console blit degenerated into scalar head and tail stores in
    /// `nt_store_row`. Rounding the left edge down fixes that.
    ///
    /// Applied only when the destination really is write-combining: on a
    /// write-back framebuffer (QEMU's virtio-gpu, and every host test that does
    /// not say otherwise) there are no combine buffers to align to, so the extra
    /// columns would be bytes spent for nothing.
    ///
    /// `limit` is the shadow's own width, since unlike the DRM path there is no
    /// off-screen padding here to park a right-edge tail in -- so the right edge
    /// only reaches a boundary when the screen width is itself a multiple of 16.
    /// Widening never loses pixels: the extra columns are read from the same
    /// clean shadow and are identical to what is already on screen.
    fn wc_expand_x(x0: usize, x1: usize, limit: usize) -> (usize, usize) {
        const WC_PX: usize = 16;
        if x0 >= x1 || limit == 0 {
            return (x0, x1);
        }
        let lo = x0 - (x0 % WC_PX);
        let hi = x1.div_ceil(WC_PX).saturating_mul(WC_PX).min(limit);
        (lo, hi.max(x1))
    }

    /// Take the dirty rectangle, clamped to the screen and -- when `wc` says the
    /// destination aperture is write-combining -- widened to whole write-combining
    /// lines. The pixels are written into `out` with the rows tightly packed
    /// (`w` pixels per row) and the rectangle is returned as `(x, y, w, h)`;
    /// `None` when nothing is dirty, in which case `out` is left alone. Must be
    /// called with the shadow lock held.
    ///
    /// `out` is the caller's reusable scratch buffer ([`PresentScratch`]), not a
    /// fresh `Vec`: a full-screen rectangle here is the whole framebuffer, and
    /// asking the kernel heap for it on every present is what turned a VT switch
    /// during a panic into an OOM.
    fn take_dirty(&self, g: &mut ShadowInner, wc: bool, out: &mut Vec<u32>) -> Option<DirtyRect> {
        let (x0, y0, x1, y1) = g.dirty.take()?;
        let x0 = x0.min(self.width);
        let y0 = y0.min(self.height);
        let x1 = x1.min(self.width);
        let y1 = y1.min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return None;
        }
        let (x0, x1) = if wc {
            Self::wc_expand_x(x0, x1, self.width)
        } else {
            (x0, x1)
        };
        let (w, h) = (x1 - x0, y1 - y0);
        out.clear();
        out.reserve(w * h);
        for r in y0..y1 {
            let start = r * self.width + x0;
            out.extend_from_slice(&g.data[start..start + w]);
        }
        Some((x0, y0, w, h))
    }

    /// Copy a strip of the shadow into `out`, inverting only the columns in
    /// `invert` (an absolute x range, empty for none). `rect` is `(x, y, w, h)`
    /// in pixels; the result is tightly packed. `out` is the caller's reusable
    /// scratch buffer and is overwritten.
    ///
    /// The invert window is separate from the rect because the blit is widened
    /// to whole write-combining lines (see [`Self::wc_expand_x`]) while the
    /// inversion must stay on the cursor's own cell -- otherwise the blink would
    /// flip up to 15 neighbouring columns with it.
    fn cell_pixels(
        data: &[u32],
        width: usize,
        rect: DirtyRect,
        invert: core::ops::Range<usize>,
        out: &mut Vec<u32>,
    ) {
        let (x, y, w, h) = rect;
        out.clear();
        out.reserve(w * h);
        for r in 0..h {
            let base = (y + r) * width + x;
            out.extend(data[base..base + w].iter().enumerate().map(|(c, px)| {
                if invert.contains(&(x + c)) {
                    px ^ 0x00FF_FFFF
                } else {
                    *px
                }
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    //! Host tests for the console's dirty-region tracking.
    //!
    //! Nothing here needs a GPU: the device side is a recorder that keeps
    //! every `(x, y, w, h)` it was handed together with the pixels. That is
    //! the contract worth pinning down, because both ways of breaking it are
    //! silent on a developer's QEMU and obvious on a real screen — a dirty
    //! rectangle that is too small leaves stale pixels behind (the "visual
    //! corruption" class), and one that is too large turns a one-cell cursor
    //! blink into a full-screen blit through the BAR aperture.

    use super::*;
    use crate::scheme::display::{ColorFormat, DisplayInfo, FrameBuffer};
    use crate::scheme::Scheme;
    use lock::Mutex as IrqMutex;

    /// A display that records what it was asked to blit instead of drawing.
    struct Recorder {
        info: DisplayInfo,
        blits: IrqMutex<Vec<(u32, u32, usize, u32, u32, Vec<u32>)>>,
        mem: IrqMutex<Vec<u8>>,
        flushes: IrqMutex<usize>,
    }

    impl Recorder {
        fn new(width: u32, height: u32) -> Arc<Self> {
            let size = (width * height * 4) as usize;
            Arc::new(Self {
                info: DisplayInfo {
                    width,
                    height,
                    pitch: width * 4,
                    format: ColorFormat::ARGB8888,
                    fb_base_vaddr: 0,
                    fb_size: size,
                },
                blits: IrqMutex::new(Vec::new()),
                mem: IrqMutex::new(alloc::vec![0u8; size]),
                flushes: IrqMutex::new(0),
            })
        }

        /// The recorded blits as `(x, y, w, h)`, oldest first.
        fn rects(&self) -> Vec<(u32, u32, u32, u32)> {
            self.blits
                .lock()
                .iter()
                .map(|(x, y, _, w, h, _)| (*x, *y, *w, *h))
                .collect()
        }

        /// The pixels of the `n`-th recorded blit.
        fn pixels(&self, n: usize) -> Vec<u32> {
            self.blits.lock()[n].5.clone()
        }

        fn clear_log(&self) {
            self.blits.lock().clear();
        }
    }

    impl Scheme for Recorder {
        fn name(&self) -> &str {
            "recorder"
        }
    }

    impl DisplayScheme for Recorder {
        fn info(&self) -> DisplayInfo {
            self.info
        }
        fn fb(&self) -> FrameBuffer<'_> {
            // SAFETY: the `Vec` is owned by `self` and outlives the view; the
            // real backends hand out a raw aperture pointer the same way.
            let mut m = self.mem.lock();
            unsafe { FrameBuffer::from_raw_parts_mut(m.as_mut_ptr(), m.len()) }
        }
        fn blit_from(
            &self,
            dst_x: u32,
            dst_y: u32,
            src: &[u32],
            src_stride: usize,
            width: u32,
            height: u32,
        ) {
            self.blits
                .lock()
                .push((dst_x, dst_y, src_stride, width, height, src.to_vec()));
        }
        fn need_flush(&self) -> bool {
            true
        }
        fn flush(&self) -> crate::DeviceResult {
            *self.flushes.lock() += 1;
            Ok(())
        }
    }

    #[test]
    fn a_clean_shadow_presents_nothing() {
        let fb = ShadowFramebuffer::new(64, 32);
        let dev = Recorder::new(64, 32);
        fb.present(dev.as_ref());
        assert!(dev.rects().is_empty());
        assert_eq!(*dev.flushes.lock(), 0);
    }

    #[test]
    fn put_pixels_marks_the_bounding_box_and_clips_offscreen_writes() {
        let fb = ShadowFramebuffer::new(64, 32);
        let dev = Recorder::new(64, 32);
        // Two far-apart pixels plus two that fall off the screen entirely.
        fb.put_pixels(
            vec![
                (2usize, 3usize, 0x11u32),
                (5, 7, 0x22),
                (64, 0, 0x33), // x == width
                (0, 32, 0x44), // y == height
            ]
            .into_iter(),
        );
        fb.present(dev.as_ref());
        // The union of (2,3) and (5,7), exclusive on the far edge. The two
        // out-of-range pixels must not have widened it.
        assert_eq!(dev.rects(), vec![(2, 3, 4, 5)]);
        let px = dev.pixels(0);
        assert_eq!(px.len(), 4 * 5);
        // Rows are tightly packed at `w` pixels, NOT at the screen width.
        assert_eq!(px[0], 0x11); // (2,3) is the rect's origin
        assert_eq!(px[4 * 4 + 3], 0x22); // (5,7) is its far corner
        assert_eq!(*dev.flushes.lock(), 1);
    }

    #[test]
    fn a_present_consumes_the_dirty_region() {
        let fb = ShadowFramebuffer::new(64, 32);
        let dev = Recorder::new(64, 32);
        fb.fill_rect(0, 0, 8, 8, 0xFF00_0000);
        fb.present(dev.as_ref());
        assert_eq!(dev.rects(), vec![(0, 0, 8, 8)]);
        dev.clear_log();
        // Nothing changed since, so the second present is a no-op.
        fb.present(dev.as_ref());
        assert!(dev.rects().is_empty());
    }

    #[test]
    fn fill_rect_clamps_to_the_screen_and_ignores_empty_rects() {
        let fb = ShadowFramebuffer::new(16, 8);
        let dev = Recorder::new(16, 8);
        // Straddles the right and bottom edges.
        fb.fill_rect(12, 6, 100, 100, 0xABCD);
        fb.present(dev.as_ref());
        assert_eq!(dev.rects(), vec![(12, 6, 4, 2)]);
        assert!(dev.pixels(0).iter().all(|p| *p == 0xABCD));

        dev.clear_log();
        // Wholly offscreen, and a zero-sized rect: neither dirties anything.
        fb.fill_rect(16, 0, 4, 4, 1);
        fb.fill_rect(0, 0, 0, 4, 1);
        fb.present(dev.as_ref());
        assert!(dev.rects().is_empty());
    }

    #[test]
    fn clear_dirties_the_whole_screen() {
        let fb = ShadowFramebuffer::new(16, 8);
        let dev = Recorder::new(16, 8);
        fb.clear(0x0000_00FF);
        fb.present(dev.as_ref());
        assert_eq!(dev.rects(), vec![(0, 0, 16, 8)]);
        assert_eq!(dev.pixels(0).len(), 16 * 8);
        assert!(dev.pixels(0).iter().all(|p| *p == 0x0000_00FF));
    }

    #[test]
    fn copy_rect_scrolls_up_and_down_with_memmove_semantics() {
        // One distinct value per row so an overlapping copy in the wrong
        // direction shows up as a smear.
        let fb = ShadowFramebuffer::new(4, 4);
        let dev = Recorder::new(4, 4);
        for y in 0..4usize {
            fb.fill_rect(0, y, 4, 1, (y as u32) + 1);
        }
        fb.present(dev.as_ref());
        dev.clear_log();

        // Scroll up by one row (dy < sy): rows 1..4 move to 0..3.
        fb.copy_rect(0, 1, 0, 0, 4, 3);
        fb.present(dev.as_ref());
        assert_eq!(dev.rects(), vec![(0, 0, 4, 3)]);
        let px = dev.pixels(0);
        assert_eq!(&px[0..4], &[2, 2, 2, 2]);
        assert_eq!(&px[4..8], &[3, 3, 3, 3]);
        assert_eq!(&px[8..12], &[4, 4, 4, 4]);

        // Scroll back down by one row (dy > sy), overlapping the other way.
        dev.clear_log();
        fb.copy_rect(0, 0, 0, 1, 4, 3);
        fb.present(dev.as_ref());
        assert_eq!(dev.rects(), vec![(0, 1, 4, 3)]);
        let px = dev.pixels(0);
        assert_eq!(&px[0..4], &[2, 2, 2, 2]);
        assert_eq!(&px[4..8], &[3, 3, 3, 3]);
        assert_eq!(&px[8..12], &[4, 4, 4, 4]);
    }

    #[test]
    fn copy_rect_clamps_a_rectangle_that_would_run_off_the_screen() {
        let fb = ShadowFramebuffer::new(8, 4);
        let dev = Recorder::new(8, 4);
        fb.clear(0);
        fb.present(dev.as_ref());
        dev.clear_log();
        // Asks for 8 columns starting at x=4: only 4 are available at either
        // end, so the copy is trimmed rather than wrapping into the next row.
        fb.copy_rect(4, 0, 0, 0, 8, 10);
        fb.present(dev.as_ref());
        assert_eq!(dev.rects(), vec![(0, 0, 4, 4)]);
        // A copy with nothing left after clamping dirties nothing at all.
        dev.clear_log();
        fb.copy_rect(8, 0, 0, 0, 4, 4);
        fb.present(dev.as_ref());
        assert!(dev.rects().is_empty());
    }

    #[test]
    fn the_cursor_is_drawn_inverted_and_erased_when_it_moves() {
        let fb = ShadowFramebuffer::new(16, 8);
        let dev = Recorder::new(16, 8);
        fb.clear(0x0000_0000);
        // First present: content, then the cursor cell at (0, 0).
        fb.present_with_cursor(dev.as_ref(), Some((0, 0)), 8, 8);
        let rects = dev.rects();
        assert_eq!(rects, vec![(0, 0, 16, 8), (0, 0, 8, 8)]);
        // The cursor cell is the shadow's pixels XOR-ed with 0x00FF_FFFF.
        assert!(dev.pixels(1).iter().all(|p| *p == 0x00FF_FFFF));

        // Redrawing the SAME cell with a clean shadow is idempotent: one blit,
        // no erase, and it must look identical (the inversion is never stored
        // in the shadow, so it cannot compound).
        dev.clear_log();
        fb.present_with_cursor(dev.as_ref(), Some((0, 0)), 8, 8);
        assert_eq!(dev.rects(), vec![(0, 0, 8, 8)]);
        assert!(dev.pixels(0).iter().all(|p| *p == 0x00FF_FFFF));

        // Moving it erases the old cell (restored from the clean shadow) and
        // draws the new one.
        dev.clear_log();
        fb.present_with_cursor(dev.as_ref(), Some((1, 0)), 8, 8);
        assert_eq!(dev.rects(), vec![(0, 0, 8, 8), (8, 0, 8, 8)]);
        assert!(dev.pixels(0).iter().all(|p| *p == 0x0000_0000)); // erase
        assert!(dev.pixels(1).iter().all(|p| *p == 0x00FF_FFFF)); // draw

        // Hiding it erases the last cell and draws nothing.
        dev.clear_log();
        fb.present_with_cursor(dev.as_ref(), None, 8, 8);
        assert_eq!(dev.rects(), vec![(8, 0, 8, 8)]);
        assert!(dev.pixels(0).iter().all(|p| *p == 0x0000_0000));
    }

    /// The present path must not ask the heap for anything once it is warm.
    ///
    /// A full-screen rectangle is the whole framebuffer, so the `Vec` this used
    /// to build per present was a 4 MiB contiguous request at 1366x768 -- taken
    /// on a VT switch, which is exactly what the panic handler does while it is
    /// printing a crash report. It failed, and the OOM ate the report. The
    /// scratch buffers are now reused, so the allocation happens once and never
    /// again: same pointer, same capacity.
    /// Makes [`ShadowFramebuffer::lock_inner`] answer as if this CPU already
    /// held the shadow lock -- a panic taken mid-draw, printing to the
    /// graphic console -- for as long as the guard lives.
    struct Reentered;

    impl Reentered {
        fn on() -> Self {
            REENTRY_OVERRIDE.with(|c| c.set(true));
            Self
        }
    }

    impl Drop for Reentered {
        fn drop(&mut self) {
            REENTRY_OVERRIDE.with(|c| c.set(false));
        }
    }

    /// The deadlock the detector caught: a panic mid-draw comes back into
    /// the shadow on the CPU that holds its lock. Every primitive declines
    /// -- no pixel, no dirty mark, nothing to the device -- instead of
    /// waiting, interrupts off, for a release only this CPU could make.
    #[test]
    fn a_draw_that_re_enters_the_shadow_lock_declines_instead_of_waiting() {
        let fb = ShadowFramebuffer::new(16, 4);
        let dev = Recorder::new(16, 4);
        assert_eq!((fb.width(), fb.height()), (16, 4));
        // What was drawn before the panic, still waiting to be presented.
        fb.fill_rect(0, 0, 4, 1, 0x11);
        {
            let _mid_draw = Reentered::on();
            fb.put_pixels(core::iter::once((1, 1, 0xff)));
            fb.fill_rect(0, 0, 2, 2, 0xff);
            fb.copy_rect(0, 0, 2, 2, 4, 2);
            fb.clear(0xff);
            fb.present(dev.as_ref());
            fb.present_with_cursor(dev.as_ref(), Some((0, 0)), 8, 4);
            assert!(
                dev.rects().is_empty(),
                "nothing reached the device mid-draw"
            );
        }
        fb.present(dev.as_ref());
        assert_eq!(
            dev.rects(),
            alloc::vec![(0, 0, 4, 1)],
            "the region from before, and nothing was added to it"
        );
        let data = fb.inner.lock().data.clone();
        assert!(data[..4].iter().all(|&p| p == 0x11) && data[4..].iter().all(|&p| p == 0));
    }

    /// A present that finds another in progress (the cursor blink from the
    /// timer tick, on the CPU that is mid-blit) leaves the dirty region in
    /// place: the next present takes it, nothing is lost and nobody spins.
    #[test]
    fn a_present_that_finds_a_blit_in_progress_leaves_the_region_for_the_next() {
        let fb = ShadowFramebuffer::new(16, 4);
        let dev = Recorder::new(16, 4);
        fb.fill_rect(2, 1, 3, 2, 0x22);
        {
            let _blitting = fb.blit_lock.lock();
            fb.present(dev.as_ref());
            fb.present_with_cursor(dev.as_ref(), Some((0, 0)), 8, 4);
            assert!(dev.rects().is_empty());
            assert_eq!(fb.inner.lock().dirty, Some((2, 1, 5, 3)), "kept");
        }
        fb.present(dev.as_ref());
        assert_eq!(dev.rects(), alloc::vec![(2, 1, 3, 2)]);
    }

    /// A dirty box with nothing in it -- empty, or entirely off the screen
    /// -- is consumed and presents nothing.
    #[test]
    fn an_empty_dirty_box_is_consumed_and_presents_nothing() {
        let fb = ShadowFramebuffer::new(16, 4);
        let dev = Recorder::new(16, 4);
        for empty in [(5, 2, 5, 2), (3, 3, 2, 4), (40, 1, 50, 2), (1, 9, 2, 10)] {
            fb.inner.lock().dirty = Some(empty);
            fb.present(dev.as_ref());
            assert!(dev.rects().is_empty(), "{:?} blitted something", empty);
            assert_eq!(fb.inner.lock().dirty, None, "{:?} was not consumed", empty);
        }
    }

    #[test]
    fn a_warm_present_reuses_its_scratch_instead_of_allocating() {
        let fb = ShadowFramebuffer::new(64, 8);
        let dev = Recorder::new(64, 8);

        // First full-screen present: this is the one that may allocate.
        fb.clear(0);
        fb.present_with_cursor(dev.as_ref(), Some((0, 0)), 8, 8);
        let (dirty_ptr, dirty_cap, draw_ptr) = {
            let s = fb.blit_lock.lock();
            (s.dirty.as_ptr(), s.dirty.capacity(), s.draw.as_ptr())
        };
        assert!(dirty_cap >= 64 * 8, "the content scratch was not sized");

        // Every later present, full-screen or not, reuses that memory.
        for _ in 0..4 {
            fb.clear(0x00AB_CDEF);
            fb.present_with_cursor(dev.as_ref(), Some((1, 0)), 8, 8);
            fb.fill_rect(0, 0, 8, 8, 0);
            fb.present_with_cursor(dev.as_ref(), Some((0, 0)), 8, 8);
        }
        let s = fb.blit_lock.lock();
        assert_eq!(s.dirty.as_ptr(), dirty_ptr, "the content scratch moved");
        assert_eq!(s.dirty.capacity(), dirty_cap, "the content scratch regrew");
        assert_eq!(s.draw.as_ptr(), draw_ptr, "the cursor scratch moved");
    }

    #[test]
    fn a_cursor_cell_past_the_right_edge_is_dropped_not_clamped() {
        let fb = ShadowFramebuffer::new(16, 8);
        let dev = Recorder::new(16, 8);
        fb.clear(0);
        dev.clear_log();
        // Column 2 of an 8px cell starts at x=16, i.e. exactly off-screen.
        fb.present_with_cursor(dev.as_ref(), Some((2, 0)), 8, 8);
        // Only the content rect, no cursor blit.
        assert_eq!(dev.rects(), vec![(0, 0, 16, 8)]);
    }

    /// Native `#[bench]` rows for the console's shadow framebuffer.
    /// `cargo +nightly bench -p zcore-drivers --features graphic,virtio,xhci-usb-hid
    /// -- --test-threads=1 shadow_fb`.
    ///
    /// This is the console's whole present path on the CPU side: the glyph
    /// renderer's pixels go in through [`put_pixels`](ShadowFramebuffer::put_pixels),
    /// the scroll through [`copy_rect`](ShadowFramebuffer::copy_rect), and
    /// [`present`](ShadowFramebuffer::present) hands the dirty rectangle to the
    /// device. Everything here happens in cached RAM, so unlike the aperture
    /// rows in `scheme::display` these figures are exact -- what they do not
    /// include is the device blit they hand off to, which the device rows price.
    ///
    /// The device here is a sink that discards. `tests::Recorder` copies every
    /// blit into a fresh `Vec`, which for a full-screen present is a 4 MiB
    /// allocation per iteration: a row measured against it measures the
    /// recorder.
    #[cfg(test)]
    mod benches {
        use super::*;
        use test::{black_box, Bencher};

        /// A display that throws every blit away, so a `present` row measures
        /// the present and not the device.
        struct Sink {
            info: DisplayInfo,
            wc: bool,
        }

        impl Sink {
            fn new(width: u32, height: u32, wc: bool) -> Arc<Self> {
                Arc::new(Self {
                    info: DisplayInfo {
                        width,
                        height,
                        pitch: width * 4,
                        format: ColorFormat::ARGB8888,
                        fb_base_vaddr: 0,
                        fb_size: (width * height * 4) as usize,
                    },
                    wc,
                })
            }
        }

        impl Scheme for Sink {
            fn name(&self) -> &str {
                "sink"
            }
        }

        impl DisplayScheme for Sink {
            fn info(&self) -> DisplayInfo {
                self.info
            }
            fn fb(&self) -> FrameBuffer<'_> {
                // SAFETY: never written through -- `blit_from` below discards
                // and nothing else here touches the aperture. A zero-length
                // view cannot be read or written out of bounds.
                unsafe {
                    FrameBuffer::from_raw_parts_mut(core::ptr::NonNull::dangling().as_ptr(), 0)
                }
            }
            fn fb_write_combining(&self) -> bool {
                self.wc
            }
            fn blit_from(
                &self,
                _dst_x: u32,
                _dst_y: u32,
                src: &[u32],
                _src_stride: usize,
                _width: u32,
                _height: u32,
            ) {
                // Touch one pixel so the whole call cannot be optimised away,
                // and copy nothing.
                black_box(src.first());
            }
            fn need_flush(&self) -> bool {
                false
            }
        }

        /// 1080p, the mode the console actually runs at here.
        const W: usize = 1920;
        const H: usize = 1080;
        /// One text cell: 9x16 pixels, which is what the built-in font is.
        const CW: usize = 9;
        const CH: usize = 16;

        fn hd() -> Arc<ShadowFramebuffer> {
            ShadowFramebuffer::new(W, H)
        }

        /// One glyph's worth of pixels, as the renderer hands them over: every
        /// cell position, in reading order.
        fn glyph(col: usize, row: usize) -> alloc::vec::Vec<(usize, usize, u32)> {
            (0..CH)
                .flat_map(|r| {
                    (0..CW).map(move |c| (col * CW + c, row * CH + r, 0x00C0_C0C0 | r as u32))
                })
                .collect()
        }

        // ---- what the glyph renderer pays ----

        /// One character drawn: 144 pixels, each one bounds-checked, stored,
        /// and folded into the dirty bounding box. `mark` runs per pixel, so
        /// this row is also what 144 bounding-box updates cost.
        #[bench]
        fn draw_one_glyph(b: &mut Bencher) {
            let fb = hd();
            let px = glyph(40, 20);
            b.iter(|| fb.put_pixels(black_box(&px).iter().copied()));
        }

        /// The same 144 pixels entirely off the screen, which is every pixel
        /// taking the `continue`: the clip and the iterator with no store and
        /// no `mark`.
        #[bench]
        fn draw_one_glyph_off_the_screen(b: &mut Bencher) {
            let fb = hd();
            let px = glyph(1000, 1000);
            b.iter(|| fb.put_pixels(black_box(&px).iter().copied()));
        }

        /// A whole line of text, 80 glyphs, which is what one `println!` of a
        /// full line costs the shadow before anything reaches the device.
        #[bench]
        fn draw_eighty_glyphs(b: &mut Bencher) {
            let fb = hd();
            let px: alloc::vec::Vec<_> = (0..80).flat_map(|c| glyph(c, 20)).collect();
            b.iter(|| fb.put_pixels(black_box(&px).iter().copied()));
        }

        // ---- the console's own fills and its scroll ----

        /// Blanking one text row, which every scroll ends with.
        #[bench]
        fn fill_one_text_row(b: &mut Bencher) {
            let fb = hd();
            b.iter(|| fb.fill_rect(0, black_box(H - CH), W, CH, 0));
        }

        /// Blanking one cell.
        #[bench]
        fn fill_one_cell(b: &mut Bencher) {
            let fb = hd();
            b.iter(|| fb.fill_rect(black_box(360), 320, CW, CH, 0));
        }

        /// The whole shadow cleared, which is what instantiating or switching a
        /// VT does. A per-pixel `*px = argb` over 2,073,600 words.
        #[bench]
        fn clear_the_whole_shadow(b: &mut Bencher) {
            let fb = hd();
            b.iter(|| fb.clear(black_box(0x0010_2030)));
        }

        /// The console scroll: every text row up by one, in cached RAM. The
        /// device never sees this; what it sees is the present that follows.
        #[bench]
        fn scroll_the_console_up_one_text_row(b: &mut Bencher) {
            let fb = hd();
            b.iter(|| fb.copy_rect(0, black_box(CH), 0, 0, W, H - CH));
        }

        // ---- taking the dirty rectangle out ----

        /// The dirty rectangle is set by hand rather than by drawing into the
        /// shadow, because `take_dirty` consumes it: a row that re-dirtied by
        /// drawing would measure the drawing. The lock and the assignment are
        /// what [`the_dirty_floor`] measures, so subtract it.
        fn timed_take(b: &mut Bencher, rect: DirtyRect, wc: bool) {
            let fb = hd();
            let mut out = alloc::vec::Vec::new();
            b.iter(|| {
                let mut g = fb.inner.lock();
                g.dirty = Some(rect);
                black_box(fb.take_dirty(&mut g, wc, &mut out))
            });
        }

        /// One cell's worth of dirt on a write-back destination.
        #[bench]
        fn take_one_dirty_cell(b: &mut Bencher) {
            timed_take(b, (360, 320, 360 + CW, 320 + CH), false);
        }

        /// The same cell on a write-combining one, where the span is widened
        /// to whole 64-byte lines: a 9-pixel cell starting at column 360
        /// becomes 16 pixels starting at 352.
        #[bench]
        fn take_one_dirty_cell_widened_for_write_combining(b: &mut Bencher) {
            timed_take(b, (360, 320, 360 + CW, 320 + CH), true);
        }

        /// A whole text row.
        #[bench]
        fn take_one_dirty_text_row(b: &mut Bencher) {
            timed_take(b, (0, H - CH, W, H), false);
        }

        /// The whole screen, which a scroll or a VT switch dirties: 8.3 MiB
        /// copied out of the shadow into the present scratch, under the shadow
        /// lock, before a single byte reaches the device.
        #[bench]
        fn take_a_whole_dirty_screen(b: &mut Bencher) {
            timed_take(b, (0, 0, W, H), false);
        }

        /// The floor for the four rows above: the lock, the assignment, and a
        /// `take_dirty` that finds nothing to do.
        #[bench]
        fn the_dirty_floor(b: &mut Bencher) {
            let fb = hd();
            let mut out = alloc::vec::Vec::new();
            b.iter(|| {
                let mut g = fb.inner.lock();
                g.dirty = None;
                black_box(fb.take_dirty(&mut g, false, &mut out))
            });
        }

        // ---- the cursor ----

        /// The cursor cell copied out of the shadow with nothing inverted,
        /// which is the erase half of a blink.
        #[bench]
        fn copy_the_cursor_cell(b: &mut Bencher) {
            let fb = hd();
            let g = fb.inner.lock();
            let mut out = alloc::vec::Vec::new();
            let data = &g.data;
            b.iter(|| {
                ShadowFramebuffer::cell_pixels(
                    data,
                    W,
                    black_box((352, 320, 16, CH)),
                    0..0,
                    &mut out,
                )
            });
        }

        /// The same cell with the cursor's own nine columns inverted, which is
        /// the draw half. The gap is what the per-pixel `invert.contains` costs
        /// over a straight copy.
        #[bench]
        fn copy_the_cursor_cell_inverted(b: &mut Bencher) {
            let fb = hd();
            let g = fb.inner.lock();
            let mut out = alloc::vec::Vec::new();
            let data = &g.data;
            b.iter(|| {
                ShadowFramebuffer::cell_pixels(
                    data,
                    W,
                    black_box((352, 320, 16, CH)),
                    360..360 + CW,
                    &mut out,
                )
            });
        }

        /// The write-combining widening, on a span that is already aligned.
        #[bench]
        fn widen_an_aligned_span(b: &mut Bencher) {
            b.iter(|| black_box(ShadowFramebuffer::wc_expand_x(black_box(352), 368, W)));
        }

        /// The same on a span that starts and ends mid-line, which is where a
        /// 9-pixel text cell lands fifteen columns out of sixteen.
        #[bench]
        fn widen_a_mid_line_span(b: &mut Bencher) {
            b.iter(|| black_box(ShadowFramebuffer::wc_expand_x(black_box(360), 369, W)));
        }

        /// The floor for the two widening rows: a call that decides nothing
        /// and hands back a pair of the same size.
        #[bench]
        fn the_widening_floor(b: &mut Bencher) {
            #[inline(never)]
            fn nothing(x0: usize, x1: usize) -> (usize, usize) {
                (x0, x1)
            }
            b.iter(|| {
                let (a, c) = nothing(black_box(360), black_box(369));
                black_box(a ^ c)
            });
        }

        // ---- the present itself ----

        /// A present with nothing dirty, which is what the timer tick finds
        /// most of the time: two locks and a `None`.
        #[bench]
        fn present_a_clean_shadow(b: &mut Bencher) {
            let fb = hd();
            let dev = Sink::new(W as u32, H as u32, true);
            b.iter(|| fb.present(black_box(dev.as_ref())));
        }

        /// One cell dirty, start to finish. The dirt is set by hand for the
        /// same reason as in [`timed_take`].
        #[bench]
        fn present_one_dirty_cell(b: &mut Bencher) {
            let fb = hd();
            let dev = Sink::new(W as u32, H as u32, true);
            b.iter(|| {
                fb.inner.lock().dirty = Some((360, 320, 360 + CW, 320 + CH));
                fb.present(black_box(dev.as_ref()));
            });
        }

        /// The whole screen dirty: the scroll's and the VT switch's present.
        #[bench]
        fn present_a_whole_dirty_screen(b: &mut Bencher) {
            let fb = hd();
            let dev = Sink::new(W as u32, H as u32, true);
            b.iter(|| {
                fb.inner.lock().dirty = Some((0, 0, W, H));
                fb.present(black_box(dev.as_ref()));
            });
        }

        /// The blink, in place: nothing dirty, the cursor in the cell it was
        /// already in, so there is a draw and no erase. This runs on the timer
        /// tick, in IRQ context, twice a second forever.
        #[bench]
        fn blink_the_cursor_in_place(b: &mut Bencher) {
            let fb = hd();
            let dev = Sink::new(W as u32, H as u32, true);
            fb.present_with_cursor(dev.as_ref(), Some((40, 20)), CW, CH);
            b.iter(|| fb.present_with_cursor(black_box(dev.as_ref()), Some((40, 20)), CW, CH));
        }

        /// The cursor moving one cell, which is every keystroke: an erase of
        /// the old cell and a draw of the new one, two device blits.
        #[bench]
        fn move_the_cursor_one_cell(b: &mut Bencher) {
            let fb = hd();
            let dev = Sink::new(W as u32, H as u32, true);
            let mut col = 40;
            b.iter(|| {
                col = if col == 40 { 41 } else { 40 };
                fb.present_with_cursor(black_box(dev.as_ref()), Some((col, 20)), CW, CH);
            });
        }

        /// The cursor hidden: the erase with no draw.
        #[bench]
        fn hide_the_cursor(b: &mut Bencher) {
            let fb = hd();
            let dev = Sink::new(W as u32, H as u32, true);
            b.iter(|| {
                fb.present_with_cursor(dev.as_ref(), Some((40, 20)), CW, CH);
                fb.present_with_cursor(black_box(dev.as_ref()), None, CW, CH);
            });
        }
    }
}

/// Tests for the shadow framebuffer's dirty-rectangle bookkeeping, and in
/// particular for the write-combining line alignment of what it hands the
/// display. The console is the heaviest user of the framebuffer aperture on a
/// text boot, and it had no alignment of any kind.
#[cfg(test)]
mod wc_dirty_tests {
    use super::*;
    use crate::scheme::display::{ColorFormat, DisplayInfo, FrameBuffer};
    use crate::scheme::Scheme;

    /// A display that records the `(dst_x, dst_y, width, height)` of every blit
    /// instead of drawing: what the console asks for IS the thing under test.
    struct RecordingDisplay {
        info: DisplayInfo,
        mem: Mutex<alloc::vec::Vec<u8>>,
        blits: Mutex<alloc::vec::Vec<(u32, u32, u32, u32)>>,
        /// The pixels each blit handed over, row by row, `width` per row:
        /// what the panel would have been given.
        sources: Mutex<alloc::vec::Vec<alloc::vec::Vec<u32>>>,
    }

    impl RecordingDisplay {
        fn new(width: u32, height: u32) -> Self {
            let size = (width * height * 4) as usize;
            Self {
                info: DisplayInfo {
                    width,
                    height,
                    pitch: width * 4,
                    format: ColorFormat::ARGB8888,
                    fb_base_vaddr: 0,
                    fb_size: size,
                },
                mem: Mutex::new(alloc::vec![0u8; size]),
                blits: Mutex::new(alloc::vec::Vec::new()),
                sources: Mutex::new(alloc::vec::Vec::new()),
            }
        }
        fn taken(&self) -> alloc::vec::Vec<(u32, u32, u32, u32)> {
            self.sources.lock().clear();
            core::mem::take(&mut *self.blits.lock())
        }
        /// Like [`Self::taken`], with the pixels of each blit beside it.
        fn taken_with_pixels(
            &self,
        ) -> alloc::vec::Vec<((u32, u32, u32, u32), alloc::vec::Vec<u32>)> {
            let srcs = core::mem::take(&mut *self.sources.lock());
            core::mem::take(&mut *self.blits.lock())
                .into_iter()
                .zip(srcs)
                .collect()
        }
    }

    impl Scheme for RecordingDisplay {
        fn name(&self) -> &str {
            "recording-display"
        }
    }

    impl DisplayScheme for RecordingDisplay {
        fn info(&self) -> DisplayInfo {
            self.info
        }
        fn fb(&self) -> FrameBuffer<'_> {
            let mut m = self.mem.lock();
            // SAFETY: the buffer is owned by `self` and outlives the view.
            unsafe { FrameBuffer::from_raw_parts_mut(m.as_mut_ptr(), m.len()) }
        }
        fn fb_write_combining(&self) -> bool {
            true
        }
        fn blit_from(
            &self,
            dst_x: u32,
            dst_y: u32,
            src: &[u32],
            src_stride: usize,
            width: u32,
            height: u32,
        ) {
            self.blits.lock().push((dst_x, dst_y, width, height));
            let mut px = alloc::vec::Vec::new();
            for row in 0..height as usize {
                let at = row * src_stride;
                px.extend_from_slice(&src[at..at + width as usize]);
            }
            self.sources.lock().push(px);
        }
    }

    /// 16 XRGB8888 pixels are one 64-byte write-combining burst, so both edges
    /// have to sit on a 16-pixel boundary or the aperture flushes a half-full
    /// combine buffer over the neighbouring pixels.
    #[test]
    fn a_span_is_widened_to_whole_write_combining_lines() {
        // A single 9-px text cell in column 4: bytes 144..180, neither end on a
        // 64-byte boundary. Becomes pixels 32..48, i.e. bytes 128..192.
        assert_eq!(ShadowFramebuffer::wc_expand_x(36, 45, 1920), (32, 48));
        // Already aligned spans are left exactly as they are.
        assert_eq!(ShadowFramebuffer::wc_expand_x(0, 16, 1920), (0, 16));
        assert_eq!(ShadowFramebuffer::wc_expand_x(64, 128, 1920), (64, 128));
        // Empty and degenerate spans are not widened into existence.
        assert_eq!(ShadowFramebuffer::wc_expand_x(10, 10, 1920), (10, 10));
        assert_eq!(ShadowFramebuffer::wc_expand_x(0, 8, 0), (0, 8));
    }

    /// Unlike the DRM present path there is no off-screen padding here to park a
    /// right-edge tail in, so the right edge stops at the shadow's own width --
    /// and must never be pulled BELOW what was asked for, which would drop
    /// pixels the console just drew.
    #[test]
    fn widening_never_drops_a_requested_pixel() {
        for limit in [64usize, 720, 1366, 1920] {
            for x0 in 0..limit {
                for len in [1usize, 5, 9, 16, 33] {
                    let x1 = (x0 + len).min(limit);
                    if x0 >= x1 {
                        continue;
                    }
                    let (lo, hi) = ShadowFramebuffer::wc_expand_x(x0, x1, limit);
                    assert!(lo <= x0, "left edge moved right: {} > {}", lo, x0);
                    assert!(hi >= x1, "right edge moved left: {} < {}", hi, x1);
                    assert!(hi <= limit, "ran past the shadow: {} > {}", hi, limit);
                    assert_eq!(lo % 16, 0, "left edge {} is not on a WC line", lo);
                }
            }
        }
    }

    /// The regression this guards, end to end: a one-cell update used to be
    /// blitted at its raw pixel offset, so `nt_store_row` degenerated into
    /// scalar head and tail stores for all but 4 of every 64 bytes. Now the
    /// console asks for a 16-pixel-aligned span.
    #[test]
    fn a_one_cell_console_update_is_blitted_on_a_wc_boundary() {
        let d = RecordingDisplay::new(1920, 64);
        let shadow = ShadowFramebuffer::new(1920, 64);
        // Column 4 of a 9x18 cell grid: x = 36..45.
        shadow.fill_rect(36, 0, 9, 18, 0x00FF_FFFF);
        shadow.present(&d);

        let blits = d.taken();
        assert_eq!(blits.len(), 1, "one dirty region, one blit");
        let (x, _y, w, _h) = blits[0];
        assert_eq!(x % 16, 0, "blit starts mid-WC-line at x={}", x);
        assert_eq!((x + w) % 16, 0, "blit ends mid-WC-line at x={}", x + w);
        // And it still covers the cell it was asked to draw.
        assert!(
            x <= 36 && x + w >= 45,
            "cell 36..45 not covered by {}..{}",
            x,
            x + w
        );
    }

    /// The blinking cursor is its own blit, at cell granularity, running at
    /// 2 Hz forever -- so it needs the same alignment. But the INVERSION must
    /// stay on the cursor's own cell: widening the blit to a WC line must not
    /// flip up to 15 neighbouring columns with it.
    #[test]
    fn the_cursor_blit_is_aligned_but_only_its_own_cell_is_inverted() {
        let d = RecordingDisplay::new(1920, 64);
        let shadow = ShadowFramebuffer::new(1920, 64);
        shadow.clear(0x0000_0000);
        shadow.present(&d);
        let _ = d.taken();

        // Cursor at column 4, row 0 of a 9x18 grid.
        shadow.present_with_cursor(&d, Some((4, 0)), 9, 18);
        let blits = d.taken_with_pixels();
        assert!(!blits.is_empty(), "the cursor must be drawn");
        for ((x, _, w, _), _) in &blits {
            assert_eq!(x % 16, 0, "cursor blit starts mid-WC-line at x={}", x);
            assert_eq!(
                (x + w) % 16,
                0,
                "cursor blit ends mid-WC-line at x={}",
                x + w
            );
        }

        // The inversion window: cells 36..45 flip, their WC-line neighbours do
        // not. Checked on the pixels `present_with_cursor` actually handed to
        // the display, not on `cell_pixels` called by hand with a window the
        // test wrote: passing the widened rect as the window would flip up to
        // 15 neighbouring columns on every blink, and only this can see it.
        let ((x, y, w, h), pixels) = blits
            .iter()
            .find(|((x, y, ..), _)| *x == 32 && *y == 0)
            .expect("no blit covers the cursor cell");
        assert_eq!((*x, *y, *w, *h), (32, 0, 16, 18));
        for row in 0..18usize {
            for i in 0..16usize {
                let abs = 32 + i;
                let px = pixels[row * 16 + i];
                if (36..45).contains(&abs) {
                    assert_eq!(px, 0x00FF_FFFF, "column {abs} row {row} should be inverted");
                } else {
                    assert_eq!(px, 0, "column {abs} row {row} must NOT be inverted");
                }
            }
        }
    }
}
