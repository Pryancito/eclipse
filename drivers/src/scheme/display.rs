use super::Scheme;
use crate::DeviceResult;
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
extern crate std;

/// When set, GOP scanout is stored left-right reversed. Opt-in (`FB_MIRROR_X`);
/// default is left-to-right. Do not use this to compensate for mirrored glyphs.
static SCANOUT_MIRROR_X: AtomicBool = AtomicBool::new(false);

/// Flip GOP writes on X. Call once at boot if the firmware presents a mirror.
pub fn set_scanout_mirror_x(on: bool) {
    SCANOUT_MIRROR_X.store(on, Ordering::SeqCst);
}

// Under test, this thread's own answer, taking precedence over the flag.
//
// The flag is a boot-time opt-in that every test in this file reads, and the
// tests run in parallel, so a test that stored into it would change what the
// others see half way through their blit. A per-thread override lets one
// test run the mirrored half of every primitive while the rest of the binary
// keeps seeing the default. The seam sits BELOW the primitives: `blit_from`,
// `read_into` and the rest run their real code, and only the answer the flag
// would have given is substituted.
#[cfg(test)]
std::thread_local! {
    static MIRROR_OVERRIDE: core::cell::Cell<Option<bool>> = const { core::cell::Cell::new(None) };
}

#[inline]
fn scanout_mirror_x() -> bool {
    #[cfg(test)]
    if let Some(forced) = MIRROR_OVERRIDE.with(|m| m.get()) {
        return forced;
    }
    SCANOUT_MIRROR_X.load(Ordering::Relaxed)
}

/// How logical X maps onto the scanout, for one operation.
///
/// Every 2D primitive below has to apply the mirror, and each one used to spell
/// it out again: `draw_pixel` and `blit_argb_over` per pixel, `fill_rect` by
/// flipping a half-open range, `copy_rect` by flipping two rectangle origins,
/// `blit_from` with its own `screen_w - 1 - x`. Five hand-written copies of one
/// decision that happened to agree, with nothing checking that they did -- and
/// the mirror is opt-in at boot, so no test and no CI run ever exercised a
/// single one of them.
///
/// Reading the flag once into this also means one operation cannot see it change
/// half way through, which is what made a per-pixel `scanout_mirror_x()` a
/// question asked `width * height` times per fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct XMap {
    mirror: bool,
    width: u32,
}

impl XMap {
    /// The mapping in force right now for a screen `width` pixels wide.
    #[inline]
    fn of(width: u32) -> Self {
        Self {
            mirror: scanout_mirror_x(),
            width,
        }
    }

    /// One pixel's column.
    #[inline]
    fn px(self, x: u32) -> u32 {
        if self.mirror {
            self.width.saturating_sub(1).saturating_sub(x)
        } else {
            x
        }
    }

    /// A half-open column range `[left, right)`, as a half-open range again.
    ///
    /// This is [`px`](Self::px) applied to a whole span, and it has to stay
    /// exactly that: the mirror of `{ px(i) : i in [left, right) }` is
    /// `[width - right, width - left)`, because reversing a half-open range
    /// moves both ends. Callers hold `left <= right <= width`, which every one
    /// of them gets from clamping against the visible width first.
    #[inline]
    fn range(self, left: u32, right: u32) -> (u32, u32) {
        if self.mirror {
            (
                self.width.saturating_sub(right),
                self.width.saturating_sub(left),
            )
        } else {
            (left, right)
        }
    }
}

/// Whether a pixel of `bytes` bytes written at `offset` fits inside an aperture
/// of `fb_size` bytes.
///
/// The bound has to cover every byte the write touches. Checking only the first
/// (`offset < fb_size`) lets a pixel whose last byte falls past the end through,
/// and that write lands outside the mapping -- a device aperture on real
/// hardware. The addition is `checked_add` because `offset` comes from
/// `y * pitch + x * bytes`: an aperture whose reported size does not cover
/// `pitch * height` is exactly the case this exists for, and a wrap there would
/// answer "fits".
#[inline]
fn pixel_fits(offset: usize, bytes: usize, fb_size: usize) -> bool {
    matches!(offset.checked_add(bytes), Some(end) if end <= fb_size)
}

#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgbColor(u32);

/// Color format for one pixel. `RGB888` means R in bits 16-23, G in bits 8-15 and B in bits 0-7.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorFormat {
    RGB332,
    RGB565,
    RGB888,
    ARGB8888,
}

#[derive(Debug)]
pub struct Rectangle {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// 2D acceleration capabilities advertised by a display / GPU driver.
///
/// All capabilities default to `false`, meaning the generic software
/// implementations in [`DisplayScheme`] are used. Drivers that can offload
/// these operations to GPU-mapped memory (NVIDIA VRAM over the PCI BAR) or to
/// a host-shared framebuffer (virtio-gpu in QEMU/VirtualBox) override the
/// corresponding methods and set the matching flag, so callers (the graphic
/// console, DRM, ...) can prefer the accelerated 2D path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AccelCaps {
    /// Bulk rectangle fill is accelerated.
    pub fill: bool,
    /// Framebuffer-to-framebuffer copy (e.g. console scroll) is accelerated.
    pub copy: bool,
    /// CPU-buffer-to-framebuffer blit (double buffering) is accelerated.
    pub blit: bool,
}

pub struct FrameBuffer<'a> {
    raw: &'a mut [u8],
}

#[derive(Debug, Clone, Copy)]
pub struct DisplayInfo {
    /// visible width
    pub width: u32,
    /// visible height
    pub height: u32,
    /// Number of bytes between each row of the frame buffer.
    pub pitch: u32,
    /// color encoding format of RGBA
    pub format: ColorFormat,
    /// frame buffer base virtual address
    pub fb_base_vaddr: usize,
    /// frame buffer size
    pub fb_size: usize,
}

impl RgbColor {
    #[inline]
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self(((r as u32) << 16) | ((g as u32) << 8) | b as u32)
    }

    #[inline]
    pub const fn r(self) -> u8 {
        (self.0 >> 16) as u8
    }

    #[inline]
    pub const fn g(self) -> u8 {
        (self.0 >> 8) as u8
    }

    #[inline]
    pub const fn b(self) -> u8 {
        self.0 as u8
    }

    #[inline]
    pub const fn raw_value(self) -> u32 {
        self.0
    }
}

impl ColorFormat {
    /// Number of bits per pixel.
    #[inline]
    pub const fn depth(self) -> u8 {
        match self {
            Self::RGB332 => 8,
            Self::RGB565 => 16,
            Self::RGB888 => 24,
            Self::ARGB8888 => 32,
        }
    }

    /// Number of bytes per pixel.
    #[inline]
    pub const fn bytes(self) -> u8 {
        self.depth() / 8
    }
}

impl<'a> FrameBuffer<'a> {
    /// # Safety
    ///
    /// This function is unsafe because it created the `FrameBuffer` structure
    /// from the raw pointer.
    pub unsafe fn from_raw_parts_mut(ptr: *mut u8, len: usize) -> Self {
        unsafe {
            Self {
                raw: core::slice::from_raw_parts_mut(ptr, len),
            }
        }
    }

    pub fn from_slice(slice: &'a mut [u8]) -> Self {
        Self { raw: slice }
    }

    /// # Safety
    ///
    /// This function is unsafe because the caller must ensure `offset` does
    /// not exceed the frame buffer size.
    pub unsafe fn write_color(&mut self, offset: usize, color: RgbColor, format: ColorFormat) {
        unsafe {
            const fn pack_channel(
                r_val: u8,
                _r_bits: u8,
                g_val: u8,
                g_bits: u8,
                b_val: u8,
                b_bits: u8,
            ) -> u32 {
                ((r_val as u32) << (g_bits + b_bits)) | ((g_val as u32) << b_bits) | b_val as u32
            }

            let (r, g, b) = (color.r(), color.g(), color.b());
            let ptr = self.raw.as_mut_ptr().add(offset);
            // As wide as the format, not a flat four. A three-byte pixel at the
            // end of an unpadded scanline has only three bytes left, so a
            // four-byte slice there reaches one past the mapping -- nothing is
            // written to it, but forming the slice at all is not allowed.
            let dst = core::slice::from_raw_parts_mut(ptr, format.bytes() as usize);
            match format {
                ColorFormat::RGB332 => {
                    *ptr = pack_channel(r >> (8 - 3), 3, g >> (8 - 3), 3, b >> (8 - 2), 2) as u8
                }
                ColorFormat::RGB565 => {
                    *(ptr as *mut u16) =
                        pack_channel(r >> (8 - 5), 5, g >> (8 - 6), 6, b >> (8 - 5), 5) as u16
                }
                ColorFormat::RGB888 => {
                    dst[2] = r;
                    dst[1] = g;
                    dst[0] = b;
                }
                ColorFormat::ARGB8888 => *(ptr as *mut u32) = color.raw_value(),
            }
        }
    }
}

impl<'a> core::ops::Deref for FrameBuffer<'a> {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        self.raw
    }
}

impl<'a> core::ops::DerefMut for FrameBuffer<'a> {
    #[allow(clippy::needless_borrow)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.raw
    }
}

impl DisplayInfo {
    /// Number of bytes between each row of the frame buffer.
    #[inline]
    pub const fn pitch(self) -> u32 {
        if self.pitch != 0 {
            self.pitch
        } else {
            self.width * self.format.bytes() as u32
        }
    }
}

pub trait DisplayScheme: Scheme {
    fn info(&self) -> DisplayInfo;

    /// Returns the framebuffer.
    fn fb(&self) -> FrameBuffer<'_>;

    /// 2D acceleration advertised by this display. Defaults to software-only.
    #[inline]
    fn accel_caps(&self) -> AccelCaps {
        AccelCaps::default()
    }

    /// True when the scanout framebuffer is write-combining (UEFI GOP / GPU
    /// BAR1). The generic [`blit_from`](Self::blit_from) then uses
    /// `MOVNTDQ` stores. Leave `false` for RAM framebuffers (virtio-gpu,
    /// QEMU software KMS on a host-shared buffer) so the scalar copy stays
    /// cache-friendly.
    #[inline]
    fn fb_write_combining(&self) -> bool {
        false
    }

    /// Write pixel color.
    #[inline]
    fn draw_pixel(&self, x: u32, y: u32, color: RgbColor) {
        let info = self.info();
        if x >= info.width || y >= info.height {
            return;
        }
        let x = XMap::of(info.width).px(x);
        let offset =
            (y as usize * info.pitch() as usize) + (x as usize * info.format.bytes() as usize);
        if pixel_fits(offset, info.format.bytes() as usize, info.fb_size) {
            unsafe { self.fb().write_color(offset, color, info.format) };
        }
    }

    /// Fill a given rectangle with `color`.
    ///
    /// The generic implementation acquires the framebuffer once and writes it
    /// row by row, instead of going through [`draw_pixel`](Self::draw_pixel) per
    /// pixel (which re-derives the framebuffer slice and re-checks bounds on
    /// every pixel). For the common ARGB8888 format this becomes a tight
    /// word-store loop, which on GPU-mapped (write-combining) memory is several
    /// times faster than the per-pixel path.
    fn fill_rect(&self, rect: &Rectangle, color: RgbColor) {
        let info = self.info();
        let left = rect.x.min(info.width);
        let right = rect.x.saturating_add(rect.width).min(info.width);
        let top = rect.y.min(info.height);
        let bottom = rect.y.saturating_add(rect.height).min(info.height);
        if left >= right || top >= bottom {
            return;
        }

        if info.format == ColorFormat::ARGB8888 {
            let (left, right) = XMap::of(info.width).range(left, right);
            let pitch = info.pitch() as usize;
            let px = color.raw_value().to_ne_bytes();
            // Sixteen pixels of the colour, so a row is laid down a whole
            // write-combining line at a time. Writing four bytes per loop trip
            // made the fill the slowest primitive here by a wide margin: a
            // full-screen clear measured FOUR TIMES the cost of `copy_rect`
            // moving the same screen plus reading it back, which is a loop
            // bound, not a memory bound (see `benches` below). On a real
            // write-combining aperture the wide store is better still, for the
            // same reason `expand_x_for_wc` exists: a 64-byte line arrives
            // complete instead of as sixteen partial combines.
            //
            // Byte for byte the same fill as the four-byte loop. `end - start`
            // is `(right - left) * 4` -- both offsets carry the same
            // `y * pitch` -- so the span is a whole number of pixels, the wide
            // trips cover sixteen of them each and the tail loop covers the
            // rest; the bound is still checked once per row, before anything
            // is written to it.
            let mut line = [0u8; 64];
            let mut i = 0;
            while i < line.len() {
                line[i..i + 4].copy_from_slice(&px);
                i += 4;
            }
            let mut fb = self.fb();
            let buf: &mut [u8] = &mut fb;
            for y in top..bottom {
                let mut off = y as usize * pitch + left as usize * 4;
                let end = y as usize * pitch + right as usize * 4;
                if end > buf.len() {
                    break;
                }
                while off + 64 <= end {
                    buf[off..off + 64].copy_from_slice(&line);
                    off += 64;
                }
                while off < end {
                    buf[off..off + 4].copy_from_slice(&px);
                    off += 4;
                }
            }
            self.drain_if_write_combining();
        } else {
            for j in top..bottom {
                for i in left..right {
                    self.draw_pixel(i, j, color);
                }
            }
            self.drain_if_write_combining();
        }
    }

    /// Copy a rectangle within the framebuffer (`memmove` semantics).
    ///
    /// This is the primitive behind console scrolling. The generic version does
    /// a per-row copy honoring the framebuffer pitch and the vertical overlap
    /// direction. Crucially it never reads back already-displayed pixels through
    /// a slow GPU aperture more than the move strictly requires. Drivers with a
    /// hardware 2D blit engine can override this.
    fn copy_rect(&self, src_x: u32, src_y: u32, dst_x: u32, dst_y: u32, width: u32, height: u32) {
        let info = self.info();
        let w = width
            .min(info.width.saturating_sub(src_x))
            .min(info.width.saturating_sub(dst_x)) as usize;
        let h = height
            .min(info.height.saturating_sub(src_y))
            .min(info.height.saturating_sub(dst_y)) as usize;
        if w == 0 || h == 0 {
            return;
        }
        // Both origins through the same mapping: a run is mirrored by flipping
        // its whole span, so the new left edge is the old right edge's mirror.
        let xm = XMap::of(info.width);
        let (src_x, _) = xm.range(src_x, src_x + w as u32);
        let (dst_x, _) = xm.range(dst_x, dst_x + w as u32);
        let pitch = info.pitch() as usize;
        let bpp = info.format.bytes() as usize;
        let row_bytes = w * bpp;
        let mut fb = self.fb();
        let buf: &mut [u8] = &mut fb;

        let mut copy_row = |r: usize| {
            let s = (src_y as usize + r) * pitch + src_x as usize * bpp;
            let d = (dst_y as usize + r) * pitch + dst_x as usize * bpp;
            if s + row_bytes <= buf.len() && d + row_bytes <= buf.len() {
                buf.copy_within(s..s + row_bytes, d);
            }
        };

        if dst_y > src_y {
            for r in (0..h).rev() {
                copy_row(r);
            }
        } else {
            for r in 0..h {
                copy_row(r);
            }
        }
        self.drain_if_write_combining();
    }

    /// Blit a CPU-side ARGB8888 buffer into the framebuffer at `(dst_x, dst_y)`.
    ///
    /// `src` is row-major with `src_stride` pixels per row; only the top-left
    /// `width` x `height` window is used. This is the workhorse of the
    /// double-buffered console: drawing happens in cached RAM and the dirty
    /// region is pushed here in bulk. On a write-combining GOP/BAR1 destination
    /// the generic path uses `MOVNTDQ` stores (see [`fb_write_combining`]);
    /// otherwise it copies whole rows with `copy_from_slice`. Drivers may
    /// override to use DMA / a copy engine.
    fn blit_from(
        &self,
        dst_x: u32,
        dst_y: u32,
        src: &[u32],
        src_stride: usize,
        width: u32,
        height: u32,
    ) {
        let info = self.info();
        let h = height.min(info.height.saturating_sub(dst_y)) as usize;
        let pitch = info.pitch() as usize;
        // Two different right limits, and picking the wrong one silently
        // disabled a mitigation. The *visible* width is the limit for anything
        // that addresses pixels individually. For the straight row copies
        // below the limit is the DESTINATION PITCH in pixels, because a
        // scanline is usually padded (a GOP reports `PixelsPerScanLine`, e.g.
        // 2048 for a 1920-wide mode) and the bytes past `width` in a row are
        // off-screen. `expand_x_for_wc` in `linux-object`'s DRM present path
        // deliberately rounds a blit's right edge UP to a 16-pixel (64-byte)
        // write-combining line and caps it at that pitch, so the tail lands in
        // that padding and the last combine buffer is completed rather than
        // flushed half-full over neighbouring pixels. Clamping here to
        // `info.width` truncated that tail back off and made the expansion
        // inert whenever the pitch was padded and `width % 16 != 0`.
        let visible_w = width.min(info.width.saturating_sub(dst_x)) as usize;
        let padded_w = width.min((pitch / 4).saturating_sub(dst_x as usize) as u32) as usize;
        if h == 0 || src_stride == 0 {
            return;
        }

        if scanout_mirror_x() && info.format == ColorFormat::ARGB8888 {
            // `visible_w`, not `padded_w`, and on purpose. The padded limit
            // exists so a ROW COPY's tail lands in the scanline's off-screen
            // padding and completes the last write-combining buffer. Mirrored,
            // this path writes pixel by pixel in decreasing address order, so
            // there is no row-copy tail to complete -- and the logical right
            // edge maps to the physical LEFT, so extending past it would walk
            // below column 0 into the previous row instead of into the padding.
            let w = visible_w;
            if w == 0 {
                return;
            }
            let mut fb = self.fb();
            let buf: &mut [u8] = &mut fb;
            for r in 0..h {
                let src_off = r * src_stride;
                if src_off + w > src.len() {
                    break;
                }
                let y = dst_y as usize + r;
                let xm = XMap::of(info.width);
                for c in 0..w {
                    let px = src[src_off + c].to_le_bytes();
                    let dx = xm.px(dst_x + c as u32) as usize;
                    let d = y * pitch + dx * 4;
                    if d + 4 > buf.len() {
                        break;
                    }
                    buf[d..d + 4].copy_from_slice(&px);
                }
            }
            self.drain_if_write_combining();
            return;
        }

        if info.format == ColorFormat::ARGB8888 {
            // Row-at-a-time copies: the padding after the visible width is a
            // legal destination (see `padded_w` above).
            let w = padded_w;
            if w == 0 {
                return;
            }
            let mut fb = self.fb();
            let buf: &mut [u8] = &mut fb;
            let width_bytes = w * 4;
            let dst_base = dst_y as usize * pitch + dst_x as usize * 4;
            let last_src = (h - 1).saturating_mul(src_stride).saturating_add(w);
            let last_dst = dst_base
                .saturating_add((h - 1).saturating_mul(pitch))
                .saturating_add(width_bytes);
            if self.fb_write_combining()
                && crate::utils::dma_sync::has_nt_store()
                && last_src <= src.len()
                && last_dst <= buf.len()
                // SAFETY: `last_src`/`last_dst` were bounds-checked against
                // `src`/`buf` just above, and the framebuffer never aliases
                // the source pixel buffer.
                && unsafe {
                    crate::utils::dma_sync::nt_store_rows(
                        buf.as_mut_ptr().add(dst_base),
                        pitch,
                        src.as_ptr() as *const u8,
                        src_stride * 4,
                        width_bytes,
                        h,
                    )
                }
            {
                return;
            }
            for r in 0..h {
                let src_off = r * src_stride;
                if src_off + w > src.len() {
                    break;
                }
                let src_bytes = unsafe {
                    core::slice::from_raw_parts(src[src_off..].as_ptr() as *const u8, width_bytes)
                };
                let d = (dst_y as usize + r) * pitch + dst_x as usize * 4;
                let d_end = d + width_bytes;
                if d_end > buf.len() {
                    break;
                }
                buf[d..d_end].copy_from_slice(src_bytes);
            }
            self.drain_if_write_combining();
        } else {
            // Per-pixel `draw_pixel`, so the visible width is the limit.
            let w = visible_w;
            for r in 0..h {
                let src_off = r * src_stride;
                if src_off + w > src.len() {
                    break;
                }
                for c in 0..w {
                    self.draw_pixel(
                        dst_x + c as u32,
                        dst_y + r as u32,
                        RgbColor(src[src_off + c] & 0x00FF_FFFF),
                    );
                }
            }
            self.drain_if_write_combining();
        }
    }

    /// Whether [`read_into`](Self::read_into) can hand back this scanout's pixels
    /// as ARGB8888.
    ///
    /// One place answers it, because the two questions "may I read this panel?"
    /// and "what does reading it return?" have to agree: a caller that checked
    /// the format itself and a `read_into` that refused on a different condition
    /// would leave the caller believing it had restored pixels it never read. A
    /// driver whose scanout can be read back some other way overrides both.
    fn fb_readable(&self) -> bool {
        self.info().format == ColorFormat::ARGB8888
    }

    /// Read the `width` x `height` window at `(src_x, src_y)` of the scanout back
    /// into `dst`, row-major with `dst_stride` pixels per row.
    ///
    /// The inverse of [`blit_from`](Self::blit_from), and deliberately its mirror
    /// image: it clamps the window the same way, takes the same two right limits
    /// -- the padded pitch for the row copies, the visible width for the
    /// pixel-at-a-time mirrored path -- and honours [`set_scanout_mirror_x`] with
    /// the same [`XMap`]. That symmetry is the point. Its caller is the software
    /// cursor, which reads the panel to know what the pointer is covering and
    /// later writes those same pixels back: a read that covered different
    /// columns than the write would leave the pointer's widened margins on the
    /// screen for good.
    ///
    /// Either it fills the whole window and returns true, or it writes NOTHING
    /// and returns false -- a partly filled buffer restored onto the panel is
    /// garbage, so "I could not read all of it" must not be indistinguishable
    /// from "here it is". False means the panel is not ARGB8888
    /// ([`fb_readable`](Self::fb_readable)), the window is empty, or `dst` or the
    /// scanout is too small for it.
    fn read_into(
        &self,
        src_x: u32,
        src_y: u32,
        dst: &mut [u32],
        dst_stride: usize,
        width: u32,
        height: u32,
    ) -> bool {
        if !self.fb_readable() || dst_stride == 0 {
            return false;
        }
        let info = self.info();
        let h = height.min(info.height.saturating_sub(src_y)) as usize;
        let pitch = info.pitch() as usize;
        let mirror = scanout_mirror_x();
        // The same pair of limits as `blit_from`, picked the same way: the row
        // copies may read the scanline's off-screen padding, the mirrored
        // per-pixel path may not, because a mirrored column past the visible
        // right edge maps below column 0 -- into the previous row.
        let w = if mirror {
            width.min(info.width.saturating_sub(src_x)) as usize
        } else {
            width.min((pitch / 4).saturating_sub(src_x as usize) as u32) as usize
        };
        if h == 0 || w == 0 {
            return false;
        }
        // Bounds first, copy after, so a refusal never leaves half a window in
        // `dst`. Every byte read lies in rows `src_y .. src_y + h` and within
        // `pitch` of a row's start -- `w` is capped at the pitch on both paths --
        // so one check per side covers every access the loops make.
        let mut fb = self.fb();
        let buf: &mut [u8] = &mut fb;
        if (h - 1).saturating_mul(dst_stride).saturating_add(w) > dst.len()
            || (src_y as usize).saturating_add(h).saturating_mul(pitch) > buf.len()
        {
            return false;
        }
        if mirror {
            let xm = XMap::of(info.width);
            for r in 0..h {
                let y = src_y as usize + r;
                for c in 0..w {
                    let s = y * pitch + xm.px(src_x + c as u32) as usize * 4;
                    dst[r * dst_stride + c] =
                        u32::from_le_bytes([buf[s], buf[s + 1], buf[s + 2], buf[s + 3]]);
                }
            }
            return true;
        }
        let row_bytes = w * 4;
        for r in 0..h {
            let s = (src_y as usize + r) * pitch + src_x as usize * 4;
            let d = r * dst_stride;
            // SAFETY: `dst[d .. d + w]` is in bounds by the check above, and
            // `u32` has no alignment requirement a `u8` view can violate.
            let dst_bytes = unsafe {
                core::slice::from_raw_parts_mut(dst[d..].as_mut_ptr() as *mut u8, row_bytes)
            };
            dst_bytes.copy_from_slice(&buf[s..s + row_bytes]);
        }
        true
    }

    /// Alpha-composite a premultiplied ARGB8888 source "over" the framebuffer at
    /// `(dst_x, dst_y)`, which may be negative (the source is clipped to the
    /// visible area). This is the kernel-composited hardware cursor: wlroots is
    /// forced onto the legacy KMS path, so it hands us the pointer bitmap via
    /// `DRM_IOCTL_MODE_CURSOR` and we draw it on top of every scanned-out frame
    /// instead of the compositor re-rendering the whole scene on each move.
    ///
    /// wlroots renders cursors with premultiplied alpha, so the "over" operator
    /// is `out = src + dst * (255 - a) / 255`. Fully transparent pixels are
    /// skipped and fully opaque pixels are copied without reading the (slow,
    /// PCIe-mapped) destination — so only the antialiased edge pays for a
    /// read-modify-write.
    fn blit_argb_over(
        &self,
        dst_x: i32,
        dst_y: i32,
        src: &[u32],
        src_stride: usize,
        width: u32,
        height: u32,
    ) {
        let info = self.info();
        if info.format != ColorFormat::ARGB8888 || src_stride == 0 {
            return;
        }
        let pitch = info.pitch() as usize;
        let (fw, fh) = (info.width as i32, info.height as i32);
        let xm = XMap::of(info.width);
        let mut fb = self.fb();
        let buf: &mut [u8] = &mut fb;
        for r in 0..height as i32 {
            let py = dst_y + r;
            if py < 0 || py >= fh {
                continue;
            }
            let src_row = r as usize * src_stride;
            for c in 0..width as i32 {
                let px = dst_x + c;
                if px < 0 || px >= fw {
                    continue;
                }
                let si = src_row + c as usize;
                if si >= src.len() {
                    break;
                }
                let s = src[si];
                let a = s >> 24;
                if a == 0 {
                    continue;
                }
                let d_off = py as usize * pitch + xm.px(px as u32) as usize * 4;
                if d_off + 4 > buf.len() {
                    continue;
                }
                let out = if a == 0xff {
                    s & 0x00FF_FFFF
                } else {
                    let inv = 255 - a;
                    let (sr, sg, sb) = ((s >> 16) & 0xff, (s >> 8) & 0xff, s & 0xff);
                    let d = u32::from_ne_bytes([buf[d_off], buf[d_off + 1], buf[d_off + 2], 0]);
                    let (dr, dg, db) = ((d >> 16) & 0xff, (d >> 8) & 0xff, d & 0xff);
                    // premultiplied over; clamp guards against a non-premultiplied
                    // source (would otherwise bleed into the next channel).
                    let or = (sr + dr * inv / 255).min(0xff);
                    let og = (sg + dg * inv / 255).min(0xff);
                    let ob = (sb + db * inv / 255).min(0xff);
                    (or << 16) | (og << 8) | ob
                };
                buf[d_off..d_off + 4].copy_from_slice(&out.to_ne_bytes());
            }
        }
        self.drain_if_write_combining();
    }

    /// Drain the CPU's write-combining store buffers when this backend's
    /// framebuffer is write-combining, so the scanout engine cannot read a
    /// half-flushed combine buffer as the last line of what we just drew.
    ///
    /// Every generic 2D primitive ends with this. The non-temporal path inside
    /// [`dma_sync::nt_store_rows`] already fences itself, and it says why: "so
    /// scanout / cursor overlay cannot observe a torn last line". The scalar
    /// paths need exactly the same guarantee and had no barrier at all --
    /// `need_flush()` is `false` for both write-combining backends (UEFI GOP and
    /// NVIDIA BAR1), so nothing above supplied one either. A no-op on a
    /// write-back or virtio destination.
    #[inline]
    fn drain_if_write_combining(&self) {
        if self.fb_write_combining() {
            crate::utils::dma_sync::wc_store_drain();
        }
    }

    /// Clear the screen with `color`.
    fn clear(&self, color: RgbColor) {
        let info = self.info();
        self.fill_rect(
            &Rectangle {
                x: 0,
                y: 0,
                width: info.width,
                height: info.height,
            },
            color,
        )
    }

    /// Whether need to flush the frambuffer to screen.
    #[inline]
    fn need_flush(&self) -> bool {
        false
    }

    /// Flush framebuffer to screen.
    #[inline]
    fn flush(&self) -> DeviceResult {
        Ok(())
    }
}

/// Tests for the generic 2D primitives every framebuffer backend inherits.
///
/// These are the last hop of the present path: whatever `linux-object`'s DRM
/// code decides to blit ends up in [`DisplayScheme::blit_from`], writing into a
/// write-combining PCIe aperture. A fake backend over a heap buffer exercises
/// them with no hardware, and the buffer is then inspected byte by byte --
/// including the off-screen padding of each scanline, which is exactly where
/// the write-combining mitigation lives and where it was being discarded.
#[cfg(test)]
mod blit_tests {
    use super::*;
    use alloc::sync::Arc;
    use lock::Mutex;

    /// A display whose "aperture" is a heap buffer. `pitch` is independent of
    /// `width` so a padded scanline -- what a real GOP reports, e.g. 2048
    /// pixels per scanline for a 1920-wide mode -- can be modelled.
    struct FakeDisplay {
        info: DisplayInfo,
        mem: Mutex<alloc::vec::Vec<u8>>,
        /// What [`fb_write_combining`](DisplayScheme::fb_write_combining)
        /// answers, and so which of `blit_from`'s two paths this backend gets.
        /// The non-temporal store path is gated on this and on
        /// `dma_sync::has_nt_store`, which is a `const fn` that is simply true
        /// on x86_64 -- so this flag, and not the `test_flag` pinning, is the
        /// only way to reach the scalar fallback at all.
        wc: bool,
    }

    impl FakeDisplay {
        fn new(width: u32, height: u32, pitch_px: u32) -> Arc<Self> {
            Self::with_wc(width, height, pitch_px, true)
        }

        /// A backend that is NOT write-combining -- a virtio-gpu host-shared
        /// framebuffer -- and therefore takes `blit_from`'s scalar row copies.
        fn write_back(width: u32, height: u32, pitch_px: u32) -> Arc<Self> {
            Self::with_wc(width, height, pitch_px, false)
        }

        fn with_wc(width: u32, height: u32, pitch_px: u32, wc: bool) -> Arc<Self> {
            let pitch = pitch_px * 4;
            let size = (pitch * height) as usize;
            Arc::new(Self {
                info: DisplayInfo {
                    width,
                    height,
                    pitch,
                    format: ColorFormat::ARGB8888,
                    fb_base_vaddr: 0,
                    fb_size: size,
                },
                mem: Mutex::new(alloc::vec![0u8; size]),
                wc,
            })
        }

        /// A 24-bit panel, unpadded. Not ARGB8888, so `blit_from` has no row
        /// copy for it and goes through `draw_pixel`, and `read_into` refuses
        /// it outright.
        fn rgb888(width: u32, height: u32) -> Arc<Self> {
            let pitch = width * 3;
            let size = (pitch * height) as usize;
            Arc::new(Self {
                info: DisplayInfo {
                    width,
                    height,
                    pitch,
                    format: ColorFormat::RGB888,
                    fb_base_vaddr: 0,
                    fb_size: size,
                },
                mem: Mutex::new(alloc::vec![0u8; size]),
                wc: false,
            })
        }

        /// The whole aperture, padding included. A blit that differs from
        /// another only in the off-screen bytes is still a blit that differs:
        /// those bytes are the next scanline's neighbours.
        fn snapshot(&self) -> alloc::vec::Vec<u8> {
            self.mem.lock().clone()
        }

        /// The pixel at `(x, y)`, addressed through the pitch, so `x` may point
        /// into the off-screen padding past the visible width.
        fn px(&self, x: u32, y: u32) -> u32 {
            let off = (y * self.info.pitch + x * 4) as usize;
            let m = self.mem.lock();
            u32::from_ne_bytes([m[off], m[off + 1], m[off + 2], m[off + 3]])
        }
    }

    impl Scheme for FakeDisplay {
        fn name(&self) -> &str {
            "fake-display"
        }
    }

    impl DisplayScheme for FakeDisplay {
        fn info(&self) -> DisplayInfo {
            self.info
        }
        fn fb(&self) -> FrameBuffer<'_> {
            // SAFETY: the `Vec` outlives the returned view (it is owned by
            // `self`), and the lock is released immediately -- the same shape
            // the real backends use, which hand out a raw aperture pointer.
            // Nothing in a single-threaded test aliases it.
            let mut m = self.mem.lock();
            unsafe { FrameBuffer::from_raw_parts_mut(m.as_mut_ptr(), m.len()) }
        }
        /// The two real backends (UEFI GOP and NVIDIA BAR1) both report true,
        /// which is what makes the edge alignment matter at all, and is the
        /// default here. [`write_back`](FakeDisplay::write_back) builds the
        /// other kind.
        fn fb_write_combining(&self) -> bool {
            self.wc
        }
    }

    /// Source pixels numbered `0x1000 + n` so every one is distinguishable
    /// from the 0 the framebuffer starts at.
    fn numbered(stride: usize, rows: usize) -> alloc::vec::Vec<u32> {
        (0..stride * rows).map(|n| 0x1000 + n as u32).collect()
    }

    /// The regression this guards. `expand_x_for_wc` (linux-object's DRM
    /// present path) rounds a blit's right edge UP to a 16-pixel / 64-byte
    /// write-combining line, capped at the destination PITCH so the tail lands
    /// in the scanline's off-screen padding: that completes the last combine
    /// buffer instead of leaving it to be flushed half-full over neighbouring
    /// pixels ("leftover squares and stripes"). `blit_from` then clamped the
    /// width back to `info.width`, silently undoing it -- so on any mode whose
    /// width is not a multiple of 16 and whose pitch is padded, the mitigation
    /// did nothing. 1366 is such a width (1366 % 16 == 6) and is a real GOP
    /// mode.
    #[test]
    fn a_blit_may_write_the_off_screen_tail_of_a_padded_scanline() {
        let d = FakeDisplay::new(1366, 4, 1536); // 1366 visible, 1536 pitch
                                                 // What `expand_x_for_wc(1360, 6, 1536)` yields: start at 1360 (a
                                                 // 16-pixel boundary) and round 1366 up to 1376.
        let w = 16u32;
        let src = numbered(w as usize, 2);
        d.blit_from(1360, 0, &src, w as usize, w, 2);

        // The visible part landed.
        assert_eq!(d.px(1360, 0), 0x1000);
        assert_eq!(d.px(1365, 0), 0x1005, "last visible pixel");
        // And so did the tail past the visible width, up to the 16-pixel
        // boundary. This is the assertion that failed before the fix: the
        // clamp stopped the copy at x = 1366.
        assert_eq!(d.px(1366, 0), 0x1006, "first off-screen pixel of the line");
        assert_eq!(d.px(1375, 0), 0x100F, "the combine buffer is completed");
        // Second row, addressed through the pitch, not through the width.
        assert_eq!(d.px(1366, 1), 0x1016);
    }

    /// Why the drain in every 2D primitive is not optional. Both real
    /// write-combining backends advertise `fb_write_combining()` and neither
    /// overrides `need_flush()`, so before this there was no barrier anywhere
    /// between an ordinary store into the aperture and the scanout engine
    /// reading it -- the last line of a blit could reach the panel torn, or a
    /// frame late. The one backend that DOES flush (virtio-gpu) is the one that
    /// is not write-combining.
    #[test]
    fn a_write_combining_backend_offers_no_flush_of_its_own() {
        let uefi = crate::display::UefiDisplay::new(DisplayInfo {
            width: 1920,
            height: 1080,
            pitch: 1920 * 4,
            format: ColorFormat::ARGB8888,
            fb_base_vaddr: 0,
            fb_size: 1920 * 1080 * 4,
        });
        assert!(
            uefi.fb_write_combining(),
            "the GOP aperture is write-combining"
        );
        assert!(
            !uefi.need_flush(),
            "...and offers no flush, so the primitives must drain themselves"
        );
    }

    /// The drain runs whenever the destination says it is write-combining, and
    /// is skipped otherwise. Asserted through the trait so a backend cannot
    /// accidentally opt out of it.
    #[test]
    fn the_drain_follows_the_backends_own_answer() {
        struct Cached(DisplayInfo, Mutex<alloc::vec::Vec<u8>>);
        impl Scheme for Cached {
            fn name(&self) -> &str {
                "cached"
            }
        }
        impl DisplayScheme for Cached {
            fn info(&self) -> DisplayInfo {
                self.0
            }
            fn fb(&self) -> FrameBuffer<'_> {
                let mut m = self.1.lock();
                // SAFETY: owned by `self`, outlives the view.
                unsafe { FrameBuffer::from_raw_parts_mut(m.as_mut_ptr(), m.len()) }
            }
            fn fb_write_combining(&self) -> bool {
                false
            }
        }
        let wc = FakeDisplay::new(16, 2, 16);
        assert!(wc.fb_write_combining());
        // Both must complete without panicking, and both must draw: the drain
        // is a barrier, never a bail-out.
        wc.fill_rect(
            &Rectangle {
                x: 0,
                y: 0,
                width: 4,
                height: 1,
            },
            RgbColor(0x00AB_CDEF),
        );
        assert_eq!(wc.px(0, 0), 0x00AB_CDEF);

        let info = DisplayInfo {
            width: 16,
            height: 2,
            pitch: 64,
            format: ColorFormat::ARGB8888,
            fb_base_vaddr: 0,
            fb_size: 128,
        };
        let cached = Cached(info, Mutex::new(alloc::vec![0u8; 128]));
        cached.fill_rect(
            &Rectangle {
                x: 0,
                y: 0,
                width: 4,
                height: 1,
            },
            RgbColor(0x0012_3456),
        );
        assert_eq!(&cached.1.lock()[0..4], &0x0012_3456u32.to_ne_bytes());
    }

    /// The pitch is a hard limit even so: the padding belongs to this row, and
    /// a copy that ran past it would write the START of the next scanline --
    /// visible garbage on the left edge one line down.
    #[test]
    fn a_blit_never_runs_past_the_pitch_into_the_next_scanline() {
        let d = FakeDisplay::new(1366, 4, 1536);
        // Ask for far more than the pitch allows from x = 1520.
        let src = numbered(256, 2);
        d.blit_from(1520, 0, &src, 256, 256, 2);

        assert_eq!(d.px(1520, 0), 0x1000);
        assert_eq!(d.px(1535, 0), 0x100F, "last pixel of the padded row");
        // Row 1 got its own copy starting at its own x = 1520, and nothing
        // spilled into its x = 0.
        assert_eq!(d.px(0, 1), 0, "the next scanline's left edge is untouched");
        assert_eq!(d.px(1520, 1), 0x1100);
    }

    /// With no padding the two limits coincide, so an unpadded mode must
    /// behave exactly as it did before: clipped at the visible width, and never
    /// one pixel into the next row.
    #[test]
    fn an_unpadded_mode_is_still_clipped_at_the_visible_width() {
        let d = FakeDisplay::new(64, 4, 64); // pitch == width
        let src = numbered(32, 2);
        d.blit_from(56, 0, &src, 32, 32, 2);

        assert_eq!(d.px(56, 0), 0x1000);
        assert_eq!(d.px(63, 0), 0x1007, "last pixel of the row");
        assert_eq!(d.px(0, 1), 0, "no spill into the next row");
        assert_eq!(d.px(56, 1), 0x1020, "row 1 starts from its own source row");
    }

    /// A blit that starts at or past the right edge writes nothing, rather
    /// than wrapping a subtraction and painting somewhere else.
    #[test]
    fn a_blit_entirely_off_the_right_edge_writes_nothing() {
        let d = FakeDisplay::new(64, 4, 64);
        let src = numbered(8, 2);
        d.blit_from(64, 0, &src, 8, 8, 2);
        d.blit_from(200, 0, &src, 8, 8, 2);
        let m = d.mem.lock();
        assert!(m.iter().all(|&b| b == 0), "nothing should have been drawn");
    }

    /// Vertical clipping is against the visible height in every case: there is
    /// no "padding" below the last row, only the next thing in the aperture.
    #[test]
    fn a_blit_is_clipped_at_the_last_visible_row() {
        let d = FakeDisplay::new(16, 2, 16);
        let src = numbered(16, 8);
        d.blit_from(0, 1, &src, 16, 16, 8);
        assert_eq!(d.px(0, 1), 0x1000, "the one row that fits");
        // Nothing beyond: the buffer is exactly 2 rows, so a 3rd would have to
        // land outside it.
        assert_eq!(d.mem.lock().len(), 16 * 4 * 2);
    }

    /// A write-combining destination has **two** implementations of the same
    /// blit: `MOVNTDQ` stores when the CPU has SSE4.1, and `copy_from_slice`
    /// rows otherwise. Only the second one ever runs here or in QEMU --
    /// `HAS_NT_BLIT` is set by `probe_cpu_features` at boot, which no test
    /// calls, and the emulator's framebuffer is not write-combining anyway --
    /// so the fast path that Moebius's GOP takes on every single present was
    /// running untested while the slow path was the one under the microscope.
    ///
    /// If the two ever disagree, they disagree about pixels on a real screen
    /// and about nothing at all in CI. So: same blit, same source, both paths,
    /// byte for byte, over the geometries where they are most likely to part
    /// company -- a padded scanline, a width that is not a multiple of 16, an
    /// odd destination x, and a source window narrower than its stride.
    #[test]
    fn the_two_write_combining_paths_agree_byte_for_byte() {
        // (screen_w, screen_h, pitch_px, dst_x, dst_y, src_stride, w, h)
        let cases: &[(u32, u32, u32, u32, u32, usize, u32, u32)] = &[
            // A 1920 mode on a 2048-pixel pitch: 512 bytes of padding a row.
            (1920, 4, 2048, 0, 0, 1920, 1920, 4),
            // 1366 * 4 = 5464 bytes, which is 8 mod 16: every row ends inside
            // a step and leans on the bytewise tail.
            (1366, 4, 1536, 0, 0, 1366, 1366, 4),
            // The `expand_x_for_wc` shape: a 16-pixel window whose tail lands
            // in the off-screen padding.
            (1366, 4, 1536, 1360, 0, 16, 16, 2),
            // An odd destination x, so every row starts mid-16-byte-line.
            (800, 6, 800, 3, 1, 101, 101, 3),
            // A window of a wider source buffer: the bytes between `w` and the
            // stride must not be read.
            (640, 8, 704, 5, 2, 512, 200, 4),
            // One row, which is the cursor overlay and a one-line damage
            // rectangle both.
            (640, 8, 704, 0, 3, 640, 640, 1),
            // Clipped at the last visible row: the clip happens before either
            // path is chosen, so both must clip the same.
            (640, 4, 704, 0, 2, 640, 640, 9),
        ];

        for &(sw, sh, pitch, dx, dy, stride, w, h) in cases {
            let src = numbered(stride, h as usize + 1);
            let label = alloc::format!(
                "{}x{} pitch {} blit {}x{} at ({},{})",
                sw,
                sh,
                pitch,
                w,
                h,
                dx,
                dy
            );

            // The slow side has to be a backend that is NOT write-combining,
            // and pinning `test_flag` is not how you get one. `blit_from`
            // gates its non-temporal path on `self.fb_write_combining() &&
            // has_nt_store()`, and `has_nt_store` is a `const fn` that is
            // simply `cfg!(target_arch = "x86_64")`: it consults no flag and
            // `pinned(false)` cannot move it. This test used to pin that flag,
            // believing it had the scalar path -- so on x86_64 BOTH sides went
            // down `nt_store_rows` and it compared the non-temporal path with
            // itself, which is the exact failure its own doc warns about. The
            // counter below is the guard that says so out loud; it counts per
            // thread, so no other test's or bench row's blit can land between
            // the two reads and turn this into a spurious failure.
            let slow = FakeDisplay::write_back(sw, sh, pitch);
            assert!(!slow.fb_write_combining());
            {
                let before = crate::utils::dma_sync::test_flag::nt_store_calls();
                slow.blit_from(dx, dy, &src, stride, w, h);
                assert_eq!(
                    crate::utils::dma_sync::test_flag::nt_store_calls(),
                    before,
                    "{} took the non-temporal path on the side that is \
                     supposed to be the scalar one, so this compares that path \
                     with itself",
                    label
                );
            }

            let fast = FakeDisplay::new(sw, sh, pitch);
            let took_fast_path = {
                let flag = crate::utils::dma_sync::test_flag::as_detected();
                let before = crate::utils::dma_sync::test_flag::nt_store_calls();
                fast.blit_from(dx, dy, &src, stride, w, h);
                let after = crate::utils::dma_sync::test_flag::nt_store_calls();
                if !flag.nt {
                    // No SSE4.1 here, so there is no second path to compare
                    // against and the case proves nothing. Say so rather than
                    // report a pass.
                    return;
                }
                after > before
            };
            assert!(
                took_fast_path,
                "{} never reached the non-temporal path, so comparing it with \
                 the scalar one compares the scalar one with itself",
                label
            );
            assert_eq!(
                fast.snapshot(),
                slow.snapshot(),
                "the non-temporal and scalar paths disagree for {}",
                label
            );
            // And not vacuously equal because neither wrote anything.
            assert_ne!(
                fast.snapshot(),
                FakeDisplay::new(sw, sh, pitch).snapshot(),
                "{} wrote nothing at all",
                label
            );
        }
    }

    // ------------------------------------------------------------------
    // The primitives `blit_from`'s tests above never reached. `fill_rect`,
    // `copy_rect`, `blit_argb_over`, `clear` and `draw_pixel` are the rest of
    // what every backend inherits: the console's own scroll and fill, and the
    // alpha composite the DRM path uses to put a cursor over a frame without
    // re-rendering it. Same fake aperture, same byte-for-byte inspection --
    // including the off-screen padding of each scanline, because a primitive
    // that spills into it is a primitive writing on the next row's neighbours.
    // ------------------------------------------------------------------

    /// Like [`FakeDisplay::new`], but the aperture is `short_by` bytes smaller
    /// than `pitch * height`, which is what a mode whose padded pitch was not
    /// accounted for in the reported size looks like. The last pixels of the
    /// last row then straddle the end of the buffer, and every primitive has to
    /// notice.
    fn truncated(width: u32, height: u32, pitch_px: u32, short_by: usize) -> Arc<FakeDisplay> {
        let pitch = pitch_px * 4;
        let size = (pitch * height) as usize - short_by;
        Arc::new(FakeDisplay {
            info: DisplayInfo {
                width,
                height,
                pitch,
                format: ColorFormat::ARGB8888,
                fb_base_vaddr: 0,
                fb_size: size,
            },
            mem: Mutex::new(alloc::vec![0u8; size]),
            wc: true,
        })
    }

    const RED: RgbColor = RgbColor(0x00FF_0000);
    const BLUE: RgbColor = RgbColor(0x0000_00FF);

    // ---- fill_rect ----

    #[test]
    fn a_fill_covers_exactly_the_rectangle_it_was_given() {
        let d = FakeDisplay::new(8, 4, 8);
        d.fill_rect(
            &Rectangle {
                x: 2,
                y: 1,
                width: 3,
                height: 2,
            },
            RED,
        );
        for y in 0..4 {
            for x in 0..8 {
                let inside = (2..5).contains(&x) && (1..3).contains(&y);
                let want = if inside { RED.raw_value() } else { 0 };
                assert_eq!(d.px(x, y), want, "pixel ({}, {})", x, y);
            }
        }
    }

    #[test]
    fn a_fill_is_clipped_at_every_edge_instead_of_wrapping_to_the_next_row() {
        // A rectangle that runs off the right edge must stop at the visible
        // width: the bytes past it are the next scanline's, and writing them is
        // how a fill turns into a diagonal stripe.
        let d = FakeDisplay::new(4, 3, 6); // 4 visible, 6 pitch
        d.fill_rect(
            &Rectangle {
                x: 2,
                y: 0,
                width: 100,
                height: 100,
            },
            RED,
        );
        for y in 0..3 {
            assert_eq!(d.px(0, y), 0);
            assert_eq!(d.px(1, y), 0);
            assert_eq!(d.px(2, y), RED.raw_value());
            assert_eq!(d.px(3, y), RED.raw_value());
            // The off-screen padding of the scanline stays untouched.
            assert_eq!(d.px(4, y), 0, "padding of row {}", y);
            assert_eq!(d.px(5, y), 0, "padding of row {}", y);
        }
    }

    #[test]
    fn a_rectangle_that_starts_past_the_edge_writes_nothing() {
        for rect in [
            Rectangle {
                x: 4,
                y: 0,
                width: 4,
                height: 4,
            },
            Rectangle {
                x: 0,
                y: 3,
                width: 4,
                height: 4,
            },
            Rectangle {
                x: 0,
                y: 0,
                width: 0,
                height: 4,
            },
            Rectangle {
                x: 0,
                y: 0,
                width: 4,
                height: 0,
            },
        ] {
            let d = FakeDisplay::new(4, 3, 4);
            let before = d.snapshot();
            d.fill_rect(&rect, RED);
            assert_eq!(d.snapshot(), before, "rect {:?} wrote something", rect);
        }
    }

    #[test]
    fn a_rectangle_whose_corner_overflows_a_u32_is_clipped_not_wrapped() {
        // `x + width` past `u32::MAX` wraps to a small number, which would turn
        // "entirely off screen" into "fills from 0". `saturating_add` is what
        // stops it, and this is the input that tells the two apart.
        let d = FakeDisplay::new(4, 2, 4);
        let before = d.snapshot();
        d.fill_rect(
            &Rectangle {
                x: u32::MAX - 1,
                y: 0,
                width: 8,
                height: 2,
            },
            RED,
        );
        assert_eq!(d.snapshot(), before);
        d.fill_rect(
            &Rectangle {
                x: 0,
                y: u32::MAX - 1,
                width: 4,
                height: 8,
            },
            RED,
        );
        assert_eq!(d.snapshot(), before);
    }

    #[test]
    fn a_fill_stops_at_the_end_of_a_truncated_aperture() {
        // The aperture is one pixel short of `pitch * height`, so the last row
        // does not fit. Writing it would run off the end of the mapping.
        let d = truncated(4, 3, 4, 4);
        d.fill_rect(
            &Rectangle {
                x: 0,
                y: 0,
                width: 4,
                height: 3,
            },
            RED,
        );
        let m = d.mem.lock();
        assert_eq!(m.len(), 4 * 4 * 3 - 4);
        // Rows 0 and 1 are filled; row 2 did not fit and was left alone.
        for i in 0..8 {
            let off = i * 4;
            assert_eq!(
                u32::from_ne_bytes([m[off], m[off + 1], m[off + 2], m[off + 3]]),
                RED.raw_value(),
                "pixel {}",
                i
            );
        }
        assert!(
            m[32..].iter().all(|&b| b == 0),
            "the row that did not fit was written anyway"
        );
    }

    #[test]
    fn the_two_fill_paths_paint_the_same_rectangle() {
        // ARGB8888 takes a word-store loop; every other format goes pixel by
        // pixel through `draw_pixel`. The same decision written twice, so the
        // set of pixels they cover has to be the same one -- each read in its
        // own units, because a 24-bit pixel is three bytes, not four.
        let painted = |format: ColorFormat| {
            let mut d = FakeDisplay::new(6, 4, 8);
            Arc::get_mut(&mut d).unwrap().info.format = format;
            d.fill_rect(
                &Rectangle {
                    x: 1,
                    y: 1,
                    width: 4,
                    height: 2,
                },
                RED,
            );
            let bytes = format.bytes() as usize;
            let pitch = d.info.pitch as usize;
            let m = d.mem.lock();
            let mut set = alloc::vec::Vec::new();
            for y in 0..4usize {
                for x in 0..8usize {
                    let off = y * pitch + x * bytes;
                    if off + bytes <= m.len() && m[off..off + bytes].iter().any(|&b| b != 0) {
                        set.push((x, y));
                    }
                }
            }
            set
        };
        let argb = painted(ColorFormat::ARGB8888);
        assert_eq!(
            argb,
            alloc::vec![
                (1, 1),
                (2, 1),
                (3, 1),
                (4, 1),
                (1, 2),
                (2, 2),
                (3, 2),
                (4, 2)
            ]
        );
        for format in [
            ColorFormat::RGB888,
            ColorFormat::RGB565,
            ColorFormat::RGB332,
        ] {
            assert_eq!(
                painted(format),
                argb,
                "{:?} covers a different rectangle than ARGB8888",
                format
            );
        }
    }

    /// The wide fill against the four-byte loop it replaced, byte for byte.
    ///
    /// `fill_rect` used to write one pixel per loop trip; it now lays a row
    /// down sixteen pixels at a time with a four-byte tail, which is four
    /// times faster on a whole console row. That is only allowed to be a
    /// speed-up: the set of bytes written, the clipping, and the one bound
    /// check per row all have to be exactly what they were. The reference
    /// implementation below IS the old loop, spelled out here so the
    /// comparison is against the code that shipped and not against a
    /// paraphrase of it.
    #[test]
    fn the_wide_fill_lays_down_exactly_what_the_four_byte_loop_did() {
        // (width, height, pitch_px, short_by, rect x, y, w, h)
        let cases: &[(u32, u32, u32, usize, u32, u32, u32, u32)] = &[
            // Spans either side of the sixteen-pixel step: under it, exactly
            // it, and one past it, so the tail loop is reached with 0, 1 and
            // 15 pixels left over.
            (64, 4, 64, 0, 0, 0, 1, 1),
            (64, 4, 64, 0, 0, 0, 15, 2),
            (64, 4, 64, 0, 0, 0, 16, 2),
            (64, 4, 64, 0, 0, 0, 17, 2),
            (64, 4, 64, 0, 0, 0, 31, 3),
            // Odd left edges, so no wide trip starts on a 64-byte boundary.
            (64, 4, 64, 0, 1, 0, 40, 2),
            (64, 4, 64, 0, 3, 1, 33, 2),
            (64, 4, 64, 0, 15, 0, 17, 4),
            // A padded scanline: the fill must stop at the visible width and
            // leave the padding to the next row.
            (60, 4, 64, 0, 0, 0, 60, 4),
            (60, 4, 64, 0, 50, 2, 40, 2),
            // Clipped at each edge, and off the edge entirely.
            (64, 4, 64, 0, 60, 0, 40, 1),
            (64, 4, 64, 0, 0, 3, 64, 9),
            (64, 4, 64, 0, 64, 0, 16, 1),
            (64, 4, 64, 0, 0, 4, 16, 1),
            (64, 4, 64, 0, 0, 0, 0, 4),
            // A whole screen, which is what `clear` asks for.
            (64, 4, 64, 0, 0, 0, 64, 4),
            // An aperture shorter than `pitch * height`: the last rows
            // straddle the end and the per-row bound has to stop the fill at
            // the same row it stopped at before.
            (64, 4, 64, 1, 0, 0, 64, 4),
            (64, 4, 64, 200, 0, 0, 64, 4),
            (60, 4, 64, 40, 50, 0, 40, 4),
        ];
        let mut wrote_something = false;
        for &(w, h, pitch_px, short_by, rx, ry, rw, rh) in cases {
            let make = || {
                if short_by == 0 {
                    FakeDisplay::new(w, h, pitch_px)
                } else {
                    truncated(w, h, pitch_px, short_by)
                }
            };
            let label = alloc::format!(
                "{}x{} pitch {} short {} fill {}x{} at ({},{})",
                w,
                h,
                pitch_px,
                short_by,
                rw,
                rh,
                rx,
                ry
            );

            let got = make();
            got.fill_rect(
                &Rectangle {
                    x: rx,
                    y: ry,
                    width: rw,
                    height: rh,
                },
                RED,
            );

            // ---- the four-byte loop, as it was written ----
            let want = make();
            {
                let info = want.info();
                let left = rx.min(info.width);
                let right = rx.saturating_add(rw).min(info.width);
                let top = ry.min(info.height);
                let bottom = ry.saturating_add(rh).min(info.height);
                if left < right && top < bottom {
                    let (left, right) = XMap::of(info.width).range(left, right);
                    let pitch = info.pitch() as usize;
                    let px = RED.raw_value().to_ne_bytes();
                    let mut m = want.mem.lock();
                    for y in top..bottom {
                        let mut off = y as usize * pitch + left as usize * 4;
                        let end = y as usize * pitch + right as usize * 4;
                        if end > m.len() {
                            break;
                        }
                        while off < end {
                            m[off..off + 4].copy_from_slice(&px);
                            off += 4;
                        }
                    }
                }
            }

            assert_eq!(
                got.snapshot(),
                want.snapshot(),
                "the wide fill and the four-byte loop disagree for {}",
                label
            );
            if got.snapshot() != make().snapshot() {
                wrote_something = true;
            }
        }
        assert!(
            wrote_something,
            "every case came out blank, so the comparison compared nothing"
        );
    }

    #[test]
    fn clearing_the_screen_leaves_the_off_screen_padding_alone() {
        let d = FakeDisplay::new(4, 3, 6);
        d.clear(BLUE);
        for y in 0..3 {
            for x in 0..4 {
                assert_eq!(d.px(x, y), BLUE.raw_value(), "({}, {})", x, y);
            }
            assert_eq!(d.px(4, y), 0, "padding of row {}", y);
            assert_eq!(d.px(5, y), 0, "padding of row {}", y);
        }
    }

    // ---- copy_rect: the console scroll ----

    /// Paint row `y` with the colour `0x00_0y_0y_0y` so a row that lands in the
    /// wrong place names itself.
    fn rows(d: &Arc<FakeDisplay>) {
        for y in 0..d.info.height {
            d.fill_rect(
                &Rectangle {
                    x: 0,
                    y,
                    width: d.info.width,
                    height: 1,
                },
                RgbColor(0x0001_0101 * (y + 1)),
            );
        }
    }

    fn row_of(d: &Arc<FakeDisplay>, y: u32) -> u32 {
        d.px(0, y)
    }

    #[test]
    fn scrolling_up_moves_every_row_once_and_does_not_smear() {
        // The console scroll: copy rows 1..h up by one. Source and destination
        // overlap, and the copy runs top to bottom so a row is read before the
        // row above it is overwritten.
        let d = FakeDisplay::new(4, 5, 4);
        rows(&d);
        d.copy_rect(0, 1, 0, 0, 4, 4);
        for y in 0..4 {
            assert_eq!(
                row_of(&d, y),
                0x0001_0101 * (y + 2),
                "row {} after the scroll",
                y
            );
        }
        // The last row is left as it was, for the caller to clear.
        assert_eq!(row_of(&d, 4), 0x0001_0101 * 5);
    }

    #[test]
    fn scrolling_down_runs_bottom_to_top_so_it_does_not_smear_either() {
        // The other overlap direction. Walking top to bottom here would copy
        // row 0 down onto row 1 and then read it back as the source for row 2,
        // painting the whole region with row 0.
        let d = FakeDisplay::new(4, 5, 4);
        rows(&d);
        d.copy_rect(0, 0, 0, 1, 4, 4);
        for y in 1..5 {
            assert_eq!(row_of(&d, y), 0x0001_0101 * y, "row {} after the scroll", y);
        }
        assert_eq!(row_of(&d, 0), 0x0001_0101);
    }

    #[test]
    fn a_copy_that_overlaps_within_one_row_moves_the_pixels_not_the_first_one() {
        // Horizontal overlap: shifting a run right by one. A plain forward
        // byte copy would replicate the leftmost pixel across the whole run.
        let d = FakeDisplay::new(6, 1, 6);
        for x in 0..6u32 {
            d.draw_pixel(x, 0, RgbColor(0x0010_0000 + x));
        }
        d.copy_rect(0, 0, 1, 0, 5, 1);
        assert_eq!(d.px(0, 0), 0x0010_0000);
        for x in 1..6u32 {
            assert_eq!(d.px(x, 0), 0x0010_0000 + (x - 1), "pixel {}", x);
        }
    }

    #[test]
    fn a_copy_is_clipped_by_both_ends_of_the_move() {
        // The width is limited by whichever of source and destination runs out
        // of screen first, and the same for the height. Taking only the source
        // into account writes past the right edge of the destination row.
        let d = FakeDisplay::new(8, 2, 8);
        for x in 0..8u32 {
            d.draw_pixel(x, 0, RgbColor(0x0020_0000 + x));
        }
        // From x=0 to x=5, six pixels asked for: only three fit.
        d.copy_rect(0, 0, 5, 1, 6, 1);
        for x in 5..8u32 {
            assert_eq!(d.px(x, 1), 0x0020_0000 + (x - 5), "pixel {}", x);
        }
        // Nothing before the destination was touched...
        for x in 0..5u32 {
            assert_eq!(d.px(x, 1), 0, "pixel {} of row 1", x);
        }
        // ...and the source row is unchanged.
        for x in 0..8u32 {
            assert_eq!(d.px(x, 0), 0x0020_0000 + x);
        }
    }

    /// Like [`FakeDisplay::new`], but the aperture is two rows LARGER than the
    /// mode -- which is the normal case on real hardware, where the mode is
    /// whatever the firmware set and the aperture is the whole BAR. It matters
    /// because the slack below the visible screen is inside the mapping, so a
    /// primitive that clips by the buffer's length instead of by the screen's
    /// height writes there and nothing stops it.
    fn oversized(width: u32, height: u32, pitch_px: u32) -> Arc<FakeDisplay> {
        let pitch = pitch_px * 4;
        let size = (pitch * (height + 2)) as usize;
        Arc::new(FakeDisplay {
            info: DisplayInfo {
                width,
                height,
                pitch,
                format: ColorFormat::ARGB8888,
                fb_base_vaddr: 0,
                fb_size: size,
            },
            mem: Mutex::new(alloc::vec![0u8; size]),
            wc: true,
        })
    }

    #[test]
    fn a_copy_does_not_scroll_rows_below_the_visible_screen() {
        // The aperture holds two rows more than the mode. A copy whose
        // destination runs off the bottom has to be clipped by the SCREEN, not
        // by the buffer: the slack below is inside the mapping, so the bound
        // check cannot catch it and the rows land off screen.
        let d = oversized(2, 4, 2);
        rows(&d);
        // Three rows from y=0 down to y=2: only two are on screen.
        d.copy_rect(0, 0, 0, 2, 2, 3);
        assert_eq!(row_of(&d, 2), 0x0001_0101);
        assert_eq!(row_of(&d, 3), 0x0002_0202);
        assert_eq!(row_of(&d, 4), 0, "scrolled a row below the visible screen");
        assert_eq!(row_of(&d, 5), 0);
    }

    #[test]
    fn a_fill_does_not_paint_rows_below_the_visible_screen() {
        let d = oversized(2, 3, 2);
        d.fill_rect(
            &Rectangle {
                x: 0,
                y: 0,
                width: 2,
                height: 100,
            },
            RED,
        );
        for y in 0..3 {
            assert_eq!(d.px(0, y), RED.raw_value(), "row {}", y);
        }
        assert_eq!(d.px(0, 3), 0, "painted a row below the visible screen");
        assert_eq!(d.px(0, 4), 0);
    }

    #[test]
    fn a_copy_is_clipped_by_the_lower_of_the_two_bottom_edges() {
        // The height, like the width, is limited by whichever end runs out of
        // screen first. Taking only the source into account writes rows past
        // the bottom of the destination -- into the next thing in the aperture.
        let d = FakeDisplay::new(2, 4, 2);
        rows(&d);
        // Three rows asked for from y=0 to y=2: only two fit below y=2.
        d.copy_rect(0, 0, 0, 2, 2, 3);
        assert_eq!(row_of(&d, 2), 0x0001_0101, "row 0 did not land at y=2");
        assert_eq!(row_of(&d, 3), 0x0002_0202, "row 1 did not land at y=3");
        // The rows above the destination are untouched.
        assert_eq!(row_of(&d, 0), 0x0001_0101);
        assert_eq!(row_of(&d, 1), 0x0002_0202);
    }

    #[test]
    fn a_copy_with_nothing_to_move_writes_nothing() {
        for (sx, sy, dx, dy, w, h) in [
            (0u32, 0u32, 0u32, 0u32, 0u32, 4u32),
            (0, 0, 0, 0, 4, 0),
            (4, 0, 0, 0, 4, 4),
            (0, 4, 0, 0, 4, 4),
            (0, 0, 4, 0, 4, 4),
        ] {
            let d = FakeDisplay::new(4, 4, 4);
            rows(&d);
            let before = d.snapshot();
            d.copy_rect(sx, sy, dx, dy, w, h);
            assert_eq!(
                d.snapshot(),
                before,
                "copy_rect({}, {}, {}, {}, {}, {}) wrote something",
                sx,
                sy,
                dx,
                dy,
                w,
                h
            );
        }
    }

    // ---- blit_argb_over: the alpha composite ----

    /// A `width` x `height` source, every pixel `argb`.
    fn solid(argb: u32, width: usize, height: usize) -> alloc::vec::Vec<u32> {
        alloc::vec![argb; width * height]
    }

    #[test]
    fn a_fully_transparent_pixel_leaves_the_destination_alone() {
        // Laid down with `blit_from`, so the destination's alpha byte is 0xFF
        // and every byte of the pixel is a witness. Blending a transparent
        // source instead of skipping it gives the same three colour channels
        // back (`inv` is 255), so without a non-zero byte to watch the two are
        // indistinguishable -- and the alpha byte is that witness.
        let d = FakeDisplay::new(4, 2, 4);
        let frame = (0..8u32)
            .map(|n| 0xFF00_0000 | (0x1000 + n))
            .collect::<alloc::vec::Vec<_>>();
        d.blit_from(0, 0, &frame, 4, 4, 2);
        let before = d.snapshot();
        d.blit_argb_over(0, 0, &solid(0x0000_0000, 4, 2), 4, 4, 2);
        assert_eq!(
            d.snapshot(),
            before,
            "a transparent pixel touched the destination"
        );
    }

    /// The opaque fast path is a *performance* shortcut, not a different answer:
    /// with `a == 0xff` the blend's `inv` is 0, so `src + dst * 0 / 255` is the
    /// source either way. What the shortcut buys is not reading back through a
    /// PCIe aperture, and a heap buffer cannot show a read. So this fixes the
    /// result, and removing the shortcut is a mutation no test can catch --
    /// proven equivalent rather than left unexplained.
    #[test]
    fn a_fully_opaque_pixel_replaces_the_destination() {
        let d = FakeDisplay::new(4, 2, 4);
        d.clear(RED);
        d.blit_argb_over(1, 0, &solid(0xFF00_00FF, 2, 1), 2, 2, 1);
        assert_eq!(d.px(0, 0), RED.raw_value());
        assert_eq!(d.px(1, 0), 0x0000_00FF);
        assert_eq!(d.px(2, 0), 0x0000_00FF);
        assert_eq!(d.px(3, 0), RED.raw_value());
        assert_eq!(d.px(0, 1), RED.raw_value());
    }

    #[test]
    fn a_half_transparent_pixel_is_the_premultiplied_over_operator() {
        // wlroots hands over premultiplied alpha, so the operator is
        // `out = src + dst * (255 - a) / 255`. A source of 0x80404040 over a
        // destination of 0x00FF0000 gives 0x40C04040... computed, not asserted
        // from memory:
        //   r = 0x40 + 0xFF * 0x7F / 0xFF = 0x40 + 0x7F = 0xBF
        //   g = 0x40 + 0x00        = 0x40
        //   b = 0x40 + 0x00        = 0x40
        let d = FakeDisplay::new(1, 1, 1);
        d.clear(RED);
        d.blit_argb_over(0, 0, &solid(0x8040_4040, 1, 1), 1, 1, 1);
        assert_eq!(d.px(0, 0) & 0x00FF_FFFF, 0x00BF_4040);
    }

    #[test]
    fn a_source_that_is_not_premultiplied_clamps_instead_of_bleeding() {
        // A non-premultiplied source can push a channel past 255, and without
        // the clamp the carry lands in the channel above -- red bleeding out of
        // an overflowing green. `0x01FFFFFF` over white is that input.
        let d = FakeDisplay::new(1, 1, 1);
        d.clear(RgbColor(0x00FF_FFFF));
        d.blit_argb_over(0, 0, &solid(0x01FF_FFFF, 1, 1), 1, 1, 1);
        assert_eq!(d.px(0, 0) & 0x00FF_FFFF, 0x00FF_FFFF);
    }

    #[test]
    fn a_composite_partly_off_the_top_left_draws_only_what_is_on_screen() {
        // The cursor hotspot puts the blit at a negative origin every time it
        // touches the top or left edge, so this is the common case, not an
        // edge one.
        let d = FakeDisplay::new(3, 3, 3);
        let src = numbered(2, 2)
            .iter()
            .map(|p| 0xFF00_0000 | p)
            .collect::<alloc::vec::Vec<_>>();
        d.blit_argb_over(-1, -1, &src, 2, 2, 2);
        // Only the source's bottom-right pixel lands, at (0, 0).
        assert_eq!(d.px(0, 0), 0x1003);
        assert_eq!(d.px(1, 0), 0);
        assert_eq!(d.px(0, 1), 0);
    }

    #[test]
    fn a_composite_partly_off_the_bottom_right_draws_only_what_is_on_screen() {
        let d = FakeDisplay::new(3, 2, 4); // 3 visible, 4 pitch
        d.blit_argb_over(2, 1, &solid(0xFF00_00FF, 2, 2), 2, 2, 2);
        assert_eq!(d.px(2, 1), 0x0000_00FF);
        // Not into the scanline padding, and not off the bottom.
        assert_eq!(d.px(3, 1), 0, "wrote into the off-screen padding");
        assert_eq!(d.px(2, 0), 0);
    }

    #[test]
    fn a_composite_stops_at_the_end_of_a_truncated_aperture() {
        // Two bytes short of `pitch * height`, so the last pixel of the last
        // row starts inside the mapping and ends outside it.
        let d = truncated(4, 3, 4, 2);
        d.blit_argb_over(0, 0, &solid(0xFF00_00FF, 4, 3), 4, 4, 3);
        let m = d.mem.lock();
        assert_eq!(m.len(), 4 * 4 * 3 - 2);
        // The eleven pixels that fit are composited...
        for i in 0..11usize {
            let off = i * 4;
            assert_eq!(&m[off..off + 4], &[0xFF, 0x00, 0x00, 0x00], "pixel {}", i);
        }
        // ...and the two bytes of the twelfth that do fit are left alone.
        assert_eq!(&m[44..], &[0u8, 0], "wrote a pixel that does not fit");
    }

    #[test]
    fn a_composite_reads_no_further_than_the_source_it_was_given() {
        // A short source must not be read past its end: the row stride says
        // where a row starts, and the slice length is the only thing that says
        // where the pixels stop.
        let d = FakeDisplay::new(4, 4, 4);
        d.blit_argb_over(0, 0, &solid(0xFF00_00FF, 4, 1), 4, 4, 4);
        for x in 0..4 {
            assert_eq!(d.px(x, 0), 0x0000_00FF);
        }
        for y in 1..4 {
            for x in 0..4 {
                assert_eq!(d.px(x, y), 0, "({}, {}) came from past the source", x, y);
            }
        }
    }

    #[test]
    fn a_composite_onto_a_format_it_cannot_blend_writes_nothing() {
        // The blend reads and writes 32-bit words, so anything else is refused
        // rather than reinterpreted.
        let mut d = FakeDisplay::new(4, 2, 4);
        Arc::get_mut(&mut d).unwrap().info.format = ColorFormat::RGB565;
        let before = d.snapshot();
        d.blit_argb_over(0, 0, &solid(0xFF00_00FF, 4, 2), 4, 4, 2);
        assert_eq!(d.snapshot(), before);
        // And a source with no stride is not a source.
        let mut d = FakeDisplay::new(4, 2, 4);
        Arc::get_mut(&mut d).unwrap().info.format = ColorFormat::ARGB8888;
        let before = d.snapshot();
        d.blit_argb_over(0, 0, &solid(0xFF00_00FF, 4, 2), 0, 4, 2);
        assert_eq!(d.snapshot(), before);
    }

    #[test]
    fn the_composite_zeroes_the_alpha_byte_the_bulk_blit_preserves() {
        // Pinned, not endorsed. `blit_from` copies the source word whole, so a
        // wlroots frame lands with its alpha byte at 0xFF; `blit_argb_over`
        // builds its output from three channels and writes a fourth byte of
        // zero, so every pixel the cursor touches ends up with alpha 0. On an
        // XRGB scanout the byte is ignored and neither matters, which is why
        // this has never been noticed -- but the two primitives write the same
        // buffer and disagree about the same byte, and if a display plane is
        // ever configured to honour per-pixel alpha the difference is a
        // cursor-shaped hole. Changing it needs a real display to check
        // against, so for now the difference is written down here.
        let d = FakeDisplay::new(2, 1, 2);
        d.blit_from(0, 0, &[0xFF11_2233, 0xFF44_5566], 2, 2, 1);
        assert_eq!(d.px(0, 0) >> 24, 0xFF, "blit_from drops the source alpha");
        d.blit_argb_over(0, 0, &solid(0xFF00_00FF, 1, 1), 1, 1, 1);
        assert_eq!(
            d.px(0, 0) >> 24,
            0x00,
            "blit_argb_over no longer zeroes the alpha byte -- if that is on \
             purpose, `blit_from` and `fill_rect` need the same answer"
        );
        // The pixel the composite did not touch keeps its own alpha.
        assert_eq!(d.px(1, 0) >> 24, 0xFF);
    }

    // ---- the mirror ----

    /// Build a mapping without touching the process-wide flag. `SCANOUT_MIRROR_X`
    /// is a boot-time opt-in that every test in this module reads, so a test
    /// that flipped it would depend on the execution order; this does not,
    /// and neither does [`Mirrored`], which answers for one thread only.
    fn xmap(mirror: bool, width: u32) -> XMap {
        XMap { mirror, width }
    }

    /// The mirror, on, for this thread's tests and nobody else's, for as long
    /// as the guard lives. This is how the mirrored half of `blit_from` and
    /// `read_into` -- which read the flag through `scanout_mirror_x`, not
    /// through a mapping handed to them -- gets run at all.
    struct Mirrored;

    impl Mirrored {
        fn on() -> Self {
            MIRROR_OVERRIDE.with(|m| m.set(Some(true)));
            Self
        }
    }

    impl Drop for Mirrored {
        fn drop(&mut self) {
            MIRROR_OVERRIDE.with(|m| m.set(None));
        }
    }

    #[test]
    fn with_the_mirror_off_nothing_is_mapped_at_all() {
        // The default, and Moebius's machines: every primitive has to come out
        // byte-identical to no mapping at all.
        let m = xmap(false, 1920);
        for x in [0u32, 1, 959, 1919, 1920, u32::MAX] {
            assert_eq!(m.px(x), x);
        }
        assert_eq!(m.range(0, 1920), (0, 1920));
        assert_eq!(m.range(7, 9), (7, 9));
    }

    #[test]
    fn a_mirrored_pixel_is_its_distance_from_the_right_edge() {
        let m = xmap(true, 8);
        assert_eq!(m.px(0), 7);
        assert_eq!(m.px(7), 0);
        assert_eq!(m.px(3), 4);
        // Off the right edge saturates rather than wrapping to a huge column:
        // `0 - 1` as a `u32` is four billion, and four billion times four bytes
        // is where a blit would write if this were not saturating.
        assert_eq!(m.px(8), 0);
        assert_eq!(m.px(u32::MAX), 0);
    }

    #[test]
    fn a_mirrored_range_is_exactly_the_mirror_of_its_own_pixels() {
        // The invariant the five primitives silently shared and nothing
        // checked: `fill_rect` mirrors a half-open span in one step, the others
        // mirror pixel by pixel, and the two have to describe the same columns.
        // Reversing a half-open range moves BOTH ends, which is the part that
        // is easy to write as `width - left .. width - right` and get backwards.
        for width in 1..=24u32 {
            let m = xmap(true, width);
            for left in 0..=width {
                for right in left..=width {
                    let (ml, mr) = m.range(left, right);
                    let by_pixel: alloc::vec::Vec<u32> = (left..right).map(|x| m.px(x)).collect();
                    let by_range: alloc::vec::Vec<u32> = (ml..mr).collect();
                    let mut sorted = by_pixel.clone();
                    sorted.sort_unstable();
                    assert_eq!(
                        sorted, by_range,
                        "width {}, range {}..{} maps to {}..{} but its pixels are {:?}",
                        width, left, right, ml, mr, by_pixel
                    );
                }
            }
        }
    }

    #[test]
    fn a_mirrored_run_keeps_its_length_wherever_it_lands() {
        // `copy_rect` mirrors two origins of the same width and then copies
        // `w` pixels from each. If the mapping did not preserve the length the
        // two would address different amounts of pixels.
        let m = xmap(true, 16);
        for left in 0..16u32 {
            for w in 1..=(16 - left) {
                let (ml, mr) = m.range(left, left + w);
                assert_eq!(mr - ml, w, "run at {} of {} changed length", left, w);
                assert!(mr <= 16, "run at {} of {} ran off the screen", left, w);
            }
        }
    }

    #[test]
    fn mirroring_twice_is_not_mirroring() {
        // An involution: a primitive that applied the mapping to a coordinate
        // another primitive had already mapped would come out unmirrored, and
        // this is what says the two never compose.
        let m = xmap(true, 33);
        for x in 0..33u32 {
            assert_eq!(m.px(m.px(x)), x, "pixel {}", x);
        }
    }

    #[test]
    fn the_mapping_reads_the_flag_once_and_carries_it() {
        // Two mappings built from the same flag agree; a per-pixel read would
        // ask `width * height` times per fill and could see it change half way
        // through a frame.
        let a = XMap::of(64);
        let b = XMap::of(64);
        assert_eq!(a, b);
        assert_eq!(a.mirror, scanout_mirror_x());
        assert_eq!(a.width, 64);
    }

    // ---- draw_pixel ----

    #[test]
    fn a_pixel_outside_the_visible_area_is_not_drawn() {
        let d = FakeDisplay::new(4, 2, 6);
        let before = d.snapshot();
        d.draw_pixel(4, 0, RED);
        d.draw_pixel(0, 2, RED);
        d.draw_pixel(u32::MAX, u32::MAX, RED);
        assert_eq!(d.snapshot(), before);
    }

    #[test]
    fn a_pixel_is_only_drawn_when_the_whole_pixel_fits() {
        // The bound has to cover all the bytes the write touches, not just the
        // first: a pixel whose last byte is past the end of the mapping is a
        // write past the end of the mapping.
        assert!(pixel_fits(0, 4, 8));
        assert!(pixel_fits(4, 4, 8));
        assert!(!pixel_fits(5, 4, 8), "a pixel straddling the end fits?");
        assert!(!pixel_fits(8, 4, 8));
        assert!(!pixel_fits(usize::MAX, 4, 8), "no overflow, no wrap");
        // And the narrower formats get the bound their own width needs.
        assert!(pixel_fits(5, 3, 8));
        assert!(!pixel_fits(6, 3, 8));
    }

    #[test]
    fn a_pixel_that_straddles_the_end_of_the_aperture_is_not_drawn() {
        let d = truncated(4, 3, 4, 2);
        let before = d.snapshot();
        // The last pixel of the last row starts inside the mapping and ends
        // two bytes past it.
        d.draw_pixel(3, 2, RED);
        assert_eq!(d.snapshot(), before, "wrote past the end of the aperture");
        // The one before it fits and is drawn.
        d.draw_pixel(2, 2, RED);
        assert_ne!(d.snapshot(), before);
    }

    #[test]
    fn a_twenty_four_bit_pixel_writes_three_bytes_and_leaves_the_fourth() {
        // `write_color` used to build a four-byte slice for every format,
        // including the three-byte one, so the last pixel of an unpadded RGB888
        // scanline covered one byte past the mapping. Nothing is written there,
        // but the slice itself must not reach it either.
        let mut mem = alloc::vec![0xAAu8; 8];
        {
            let mut fb = FrameBuffer::from_slice(&mut mem);
            unsafe { fb.write_color(4, RgbColor(0x0011_2233), ColorFormat::RGB888) };
        }
        assert_eq!(&mem[4..7], &[0x33, 0x22, 0x11]);
        assert_eq!(
            mem[7], 0xAA,
            "the fourth byte of a 24-bit pixel was written"
        );
    }

    // ---- the mirror, through the primitives ----

    #[test]
    fn the_boot_time_switch_and_the_override_are_what_the_primitives_read() {
        // Storing the default is the one store that cannot disturb the tests
        // running beside this one; it is also all the boot code ever does on
        // Moebius's machines.
        set_scanout_mirror_x(false);
        assert!(!scanout_mirror_x());
        assert_eq!(XMap::of(8), xmap(false, 8));
        {
            let _m = Mirrored::on();
            assert!(scanout_mirror_x());
            assert_eq!(XMap::of(8), xmap(true, 8));
        }
        assert!(!scanout_mirror_x(), "the override outlived its guard");
    }

    /// The last pixel of the aperture is inside it.
    ///
    /// The mirrored path checks each pixel against the end of the mapping
    /// before writing it, and that bound has to be the one `pixel_fits` uses:
    /// a pixel whose last byte is the aperture's last byte fits. Off by one
    /// the other way and the bottom-right pixel of an unpadded mode is never
    /// painted -- the one pixel a full-screen present ends on, so it holds
    /// whatever the mode set left there.
    #[test]
    fn a_mirrored_blit_fills_the_very_last_pixel_of_the_aperture() {
        let _m = Mirrored::on();
        // Unpadded, so the visible right edge IS the end of each row and the
        // last row's right edge is the end of the aperture.
        let d = FakeDisplay::new(8, 2, 8);
        let src = numbered(1, 1);

        // Logical column 0 of the last row mirrors to physical column 7: the
        // final four bytes of the buffer.
        d.blit_from(0, 1, &src, 1, 1, 1);

        assert_eq!(
            d.px(7, 1),
            0x1000,
            "the pixel that ends exactly at the end of the aperture fits in it"
        );
    }

    /// A copy whose destination runs past the aperture moves neither side.
    ///
    /// The row copy checks both ends, and it has to be both: the source of a
    /// scroll can sit inside an aperture that its destination runs off, and on
    /// an aperture shorter than `pitch * height` -- the case `pixel_fits`
    /// exists for -- `copy_within` with a destination past the end is a panic,
    /// not a clipped write. Every other copy test keeps both ends inside.
    #[test]
    fn a_copy_whose_destination_runs_past_the_aperture_moves_nothing() {
        // Four rows reported, one pixel of the last one missing.
        let d = truncated(4, 4, 4, 4);
        let src = numbered(4, 1);
        d.blit_from(0, 0, &src, 4, 4, 1);
        let before = d.snapshot();

        // Scroll row 0 down to row 3: the source is inside the aperture, the
        // destination is not.
        d.copy_rect(0, 0, 0, 3, 4, 1);

        assert_eq!(
            d.snapshot(),
            before,
            "a row that does not fit the destination is not copied at all"
        );
    }

    /// A window one pixel bigger than the buffer it is read into is refused.
    ///
    /// `read_into` checks the destination before it copies anything, so that a
    /// refusal never leaves half a window behind. The bound is the last pixel
    /// it will write, `(h - 1) * dst_stride + w`, and one too lax accepts a
    /// buffer the row copies then run off the end of -- a caller's `Vec`,
    /// which is cached RAM and gives no fault.
    #[test]
    fn a_window_one_pixel_bigger_than_its_destination_is_refused() {
        let d = FakeDisplay::new(4, 4, 4);
        let src = numbered(4, 2);
        d.blit_from(0, 0, &src, 4, 4, 2);

        // Two rows of four, read with a stride of four, needs eight pixels.
        let mut dst = alloc::vec![0u32; 7];
        assert!(
            !d.read_into(0, 0, &mut dst, 4, 4, 2),
            "seven pixels cannot hold a two-by-four window"
        );
        assert_eq!(dst, alloc::vec![0u32; 7], "and nothing was written");

        // Eight is exactly enough, so the refusal above is the size and not
        // something else about this window.
        let mut dst = alloc::vec![0u32; 8];
        assert!(d.read_into(0, 0, &mut dst, 4, 4, 2));
        assert_eq!(dst[0], 0x1000);
    }

    #[test]
    fn a_mirrored_blit_lands_each_column_at_its_distance_from_the_right_edge() {
        let _m = Mirrored::on();
        let d = FakeDisplay::new(8, 2, 16);
        let src = numbered(4, 2);
        d.blit_from(1, 0, &src, 4, 4, 2);
        for r in 0..2u32 {
            for c in 0..4u32 {
                // Logical column `1 + c` of an 8-wide screen is physical `6 - c`.
                assert_eq!(
                    d.px(6 - c, r),
                    src[(r * 4 + c) as usize],
                    "row {} logical column {}",
                    r,
                    1 + c
                );
            }
        }
        // Logical 0 (physical 7) and logical 5.. (physical 2 and below) were
        // not part of the blit.
        assert_eq!((d.px(7, 0), d.px(2, 0)), (0, 0));
        // And the padding past the visible width is never a mirrored
        // destination: the logical right edge is the physical LEFT edge.
        for x in 8..16 {
            assert_eq!((d.px(x, 0), d.px(x, 1)), (0, 0), "padding column {}", x);
        }
    }

    #[test]
    fn a_mirrored_blit_is_clipped_at_the_physical_left_edge_not_wrapped_below_it() {
        let _m = Mirrored::on();
        // A padded pitch, so the padded right limit the row copies use would
        // let logical 8 and 9 through: mirrored, those map below column 0.
        let d = FakeDisplay::new(8, 2, 16);
        let src = numbered(4, 1);
        // Logical 6..10 on row 1: only 6 and 7 are visible, and they land on
        // physical 1 and 0. Below physical 0 lies the END of row 0 in memory,
        // not more of row 1.
        d.blit_from(6, 1, &src, 4, 4, 1);
        assert_eq!((d.px(1, 1), d.px(0, 1)), (0x1000, 0x1001));
        assert_eq!(
            (d.px(15, 0), d.px(14, 0), d.px(7, 0)),
            (0, 0, 0),
            "the blit walked into the previous row"
        );
        // Entirely off the edge, below the last row, or with no stride to
        // walk the source by: nothing at all.
        let before = d.snapshot();
        d.blit_from(8, 0, &src, 4, 4, 1);
        d.blit_from(0, 2, &src, 4, 4, 1);
        d.blit_from(0, 0, &src, 0, 4, 1);
        assert_eq!(d.snapshot(), before);
    }

    #[test]
    fn a_mirrored_blit_stops_where_its_source_or_the_aperture_ends() {
        let _m = Mirrored::on();
        // One source row for a two-row blit: the second row is left alone.
        let d = FakeDisplay::new(4, 2, 4);
        d.blit_from(0, 0, &numbered(4, 1), 4, 4, 2);
        assert_eq!((d.px(3, 0), d.px(0, 0)), (0x1000, 0x1003));
        assert_eq!(
            (0..4).map(|x| d.px(x, 1)).sum::<u32>(),
            0,
            "row 1 had no source"
        );
        // An aperture 8 bytes short of `pitch * height`: physical columns 2
        // and 3 of the last row do not exist. Mirrored, a row is written right
        // to left in memory, so its FIRST logical pixel is the one that does
        // not fit, and the row is dropped whole rather than drawn from its
        // third pixel on.
        let t = truncated(4, 2, 4, 8);
        t.blit_from(0, 0, &numbered(4, 2), 4, 4, 2);
        assert_eq!((t.px(3, 0), t.px(0, 0)), (0x1000, 0x1003));
        assert_eq!((t.px(0, 1), t.px(1, 1)), (0, 0));
    }

    #[test]
    fn reading_a_mirrored_window_back_returns_what_the_blit_was_given() {
        let _m = Mirrored::on();
        let d = FakeDisplay::new(8, 3, 16);
        let src = numbered(5, 2);
        d.blit_from(2, 1, &src, 5, 5, 2);
        let mut back = alloc::vec![0u32; 10];
        assert!(d.read_into(2, 1, &mut back, 5, 5, 2));
        assert_eq!(
            back, src,
            "the software cursor would restore different pixels than it saved"
        );
        // The read clips at the visible width like the blit did, and never at
        // the pitch: logical 6..10 is two columns, physical 1 and 0.
        let mut edge = alloc::vec![0xEEu32; 8];
        assert!(d.read_into(6, 1, &mut edge, 4, 4, 2));
        assert_eq!(&edge[..2], &[d.px(1, 1), d.px(0, 1)]);
        assert_eq!(&edge[4..6], &[d.px(1, 2), d.px(0, 2)]);
        assert_eq!(
            (edge[2], edge[3], edge[6], edge[7]),
            (0xEE, 0xEE, 0xEE, 0xEE),
            "a column past the edge was filled"
        );
    }

    #[test]
    fn a_read_that_cannot_fill_the_whole_window_fills_none_of_it() {
        let d = FakeDisplay::new(8, 2, 8);
        d.blit_from(0, 0, &numbered(8, 2), 8, 8, 2);
        let mut dst = alloc::vec![0xEEu32; 16];
        assert!(!d.read_into(0, 0, &mut dst, 0, 4, 1), "a zero stride");
        assert!(
            !d.read_into(0, 2, &mut dst, 8, 4, 1),
            "a window below the last row"
        );
        assert!(
            !d.read_into(8, 0, &mut dst, 8, 4, 1),
            "a window past the right edge"
        );
        assert!(
            !d.read_into(0, 0, &mut dst[..12], 8, 8, 2),
            "a destination short of a row"
        );
        let short = truncated(8, 2, 8, 4);
        assert!(
            !short.read_into(0, 0, &mut dst, 8, 8, 2),
            "a scanout short of a row"
        );
        let rgb = FakeDisplay::rgb888(8, 2);
        assert!(!rgb.fb_readable());
        assert!(
            !rgb.read_into(0, 0, &mut dst, 8, 4, 1),
            "a panel that is not ARGB8888"
        );
        assert!(
            dst.iter().all(|&p| p == 0xEE),
            "a refused read wrote into its destination"
        );
        // The same call, satisfiable, succeeds: the refusals above were the
        // conditions, not the shape of the call.
        assert!(d.read_into(0, 0, &mut dst, 8, 8, 2));
        assert_eq!(dst, numbered(8, 2));
    }

    #[test]
    fn a_panel_that_is_not_argb_takes_the_blit_pixel_by_pixel() {
        let d = FakeDisplay::rgb888(4, 2); // 12 bytes per row, three per pixel
        let src = [
            0xAA11_2233u32,
            0x0044_5566,
            0x0077_8899, // row 0
            0x00AA_BBCC,
            0x00DD_EEFF,
            0x0012_3456, // row 1
        ];
        d.blit_from(1, 0, &src, 3, 3, 2);
        let m = d.snapshot();
        // B, G, R per pixel; the alpha byte of the first source pixel has
        // nowhere to go and is dropped.
        assert_eq!(&m[0..3], &[0, 0, 0], "column 0 was not in the blit");
        assert_eq!(
            &m[3..12],
            &[0x33, 0x22, 0x11, 0x66, 0x55, 0x44, 0x99, 0x88, 0x77]
        );
        assert_eq!(
            &m[15..24],
            &[0xCC, 0xBB, 0xAA, 0xFF, 0xEE, 0xDD, 0x56, 0x34, 0x12]
        );
        // Clipped at the visible width, and a row the source does not have is
        // left alone.
        let d = FakeDisplay::rgb888(4, 2);
        d.blit_from(2, 0, &src[..3], 3, 3, 2);
        let m = d.snapshot();
        assert_eq!(&m[6..12], &[0x33, 0x22, 0x11, 0x66, 0x55, 0x44]);
        assert_eq!(&m[12..24], &[0u8; 12], "row 1 had no source");
    }

    #[test]
    fn a_row_copy_stops_where_its_source_or_the_aperture_ends() {
        // Two source rows for a three-row blit onto a write-back panel.
        let d = FakeDisplay::write_back(4, 3, 4);
        d.blit_from(0, 0, &numbered(4, 2), 4, 4, 3);
        assert_eq!((d.px(0, 0), d.px(0, 1)), (0x1000, 0x1004));
        assert_eq!(
            (0..4).map(|x| d.px(x, 2)).sum::<u32>(),
            0,
            "row 2 had no source"
        );
        // An aperture one pixel short: the non-temporal path refuses the blit
        // outright (its bounds check is on the whole transfer) and the row
        // copies take over, stopping at the row that does not fit.
        let t = truncated(4, 3, 4, 4);
        t.blit_from(0, 0, &numbered(4, 3), 4, 4, 3);
        assert_eq!((t.px(0, 1), t.px(3, 1)), (0x1004, 0x1007));
        assert_eq!(
            (t.px(0, 2), t.px(1, 2)),
            (0, 0),
            "a row that does not fit whole was copied"
        );
    }

    #[test]
    fn what_a_backend_inherits_when_it_overrides_nothing() {
        let d = FakeDisplay::new(4, 1, 4);
        assert_eq!(d.accel_caps(), AccelCaps::default(), "software only");
        assert!(!d.need_flush());
        assert!(d.flush().is_ok());
        let c = RgbColor::new(0x12, 0x34, 0x56);
        assert_eq!(
            (c.r(), c.g(), c.b(), c.raw_value()),
            (0x12, 0x34, 0x56, 0x0012_3456)
        );
        // A zero pitch means "unpadded": the width times the bytes of a pixel.
        let unpadded = DisplayInfo {
            width: 100,
            height: 1,
            pitch: 0,
            format: ColorFormat::RGB565,
            fb_base_vaddr: 0,
            fb_size: 200,
        };
        assert_eq!(unpadded.pitch(), 200);
        // The framebuffer view is the bytes it was built over.
        let mut mem = [7u8; 8];
        let fb = FrameBuffer::from_slice(&mut mem);
        assert_eq!(&*fb, &[7u8; 8]);
        assert_eq!(fb.len(), 8);
    }

    // ------------------------------------------------------------------
    // What the generic 2D primitives cost.
    // ------------------------------------------------------------------

    /// Native `#[bench]` rows for the primitives above, through the same fake
    /// aperture their tests use. `cargo +nightly bench -p zcore-drivers --features mock`.
    ///
    /// **Every figure here is a lower bound, and by a wide margin.** The fake
    /// aperture is a heap `Vec`: write-back, cached, prefetched, and on this
    /// machine entirely in L2/L3 for the smaller rows. A real scanout is
    /// uncached write-combining memory behind a PCI BAR, where a store costs
    /// far more and a *read back* costs more still -- which is the whole
    /// reason `blit_argb_over` skips reading the destination for an opaque
    /// pixel and why the non-temporal path exists at all. So these rows price
    /// the arithmetic, the clipping and the loop shape, which is what they are
    /// for, and not the bus. Ratios between rows of the same family carry
    /// across; absolute numbers do not.
    ///
    /// The process-wide mirror flag is deliberately never touched: every test
    /// in this module reads it, and a row that flipped it would make their
    /// result depend on execution order. The mirror's own arithmetic is
    /// measured through [`xmap`], which builds a mapping without the flag.
    #[cfg(test)]
    mod benches {
        use super::*;
        use test::{black_box, Bencher};

        /// 1080p on a 2048-pixel pitch: a real GOP mode with 512 bytes of
        /// off-screen padding per scanline. 8.8 MiB of aperture.
        fn hd() -> Arc<FakeDisplay> {
            FakeDisplay::new(1920, 1080, 2048)
        }

        /// A 64x64 pointer bitmap's worth of source pixels, premultiplied with
        /// the alpha `a` in every pixel.
        fn cursor(a: u32) -> alloc::vec::Vec<u32> {
            solid((a << 24) | 0x0020_4060, 64, 64)
        }

        // ---- blit_from: the present path ----

        /// A whole frame pushed through the scalar row copies. This is what one
        /// full-screen damage rectangle costs when the CPU has no non-temporal
        /// stores, or when the destination is not write-combining (virtio).
        #[bench]
        fn blit_a_whole_1080p_frame_with_row_copies(b: &mut Bencher) {
            let d = FakeDisplay::write_back(1920, 1080, 2048);
            let src = numbered(1920, 1080);
            b.iter(|| d.blit_from(0, 0, black_box(&src), 1920, 1920, 1080));
        }

        /// The same frame onto a write-combining backend, which on x86_64
        /// always means `nt_store_rows`: the gate is `has_nt_store()`, a
        /// `const fn` that is true on this architecture and consults no CPUID
        /// bit. Remember that the fake aperture is cached, so the non-temporal
        /// path's real advantage -- not evicting pixels nobody reads back, and
        /// completing whole write-combining lines -- is invisible here, while
        /// its cost (a store that goes to DRAM) is fully visible. The pair
        /// bounds the loop shape, not the bus.
        #[bench]
        fn blit_a_whole_1080p_frame_as_this_cpu_would(b: &mut Bencher) {
            let d = hd();
            let src = numbered(1920, 1080);
            b.iter(|| d.blit_from(0, 0, black_box(&src), 1920, 1920, 1080));
        }

        /// One scanline of damage, which is a one-line text update and the
        /// cursor overlay's own row both.
        #[bench]
        fn blit_one_1080p_damage_row(b: &mut Bencher) {
            let d = hd();
            let src = numbered(1920, 2);
            b.iter(|| d.blit_from(0, 540, black_box(&src), 1920, 1920, 1));
        }

        /// A pointer-sized window: 64x64, the shape every cursor move blits.
        #[bench]
        fn blit_a_64x64_window(b: &mut Bencher) {
            let d = hd();
            let src = numbered(64, 64);
            b.iter(|| d.blit_from(400, 300, black_box(&src), 64, 64, 64));
        }

        /// The `expand_x_for_wc` shape: a 16-pixel window at the right edge
        /// whose tail lands in the scanline's off-screen padding. Two rows, so
        /// this is the per-call overhead of the primitive more than the copy.
        #[bench]
        fn blit_the_sixteen_pixel_padded_tail(b: &mut Bencher) {
            let d = FakeDisplay::new(1366, 4, 1536);
            let src = numbered(16, 2);
            b.iter(|| d.blit_from(1360, 0, black_box(&src), 16, 16, 2));
        }

        /// The same 64x64 window onto a backend that is not write-combining,
        /// so the pair prices the two paths on the shape the cursor actually
        /// blits -- the full-frame pair does it at the other extreme.
        ///
        /// **If this row comes out cheaper than the one above, that is not by
        /// itself an argument for a size threshold.** `MOVNTDQ` into
        /// write-BACK memory, which is all a heap `Vec` can be, is a
        /// known-slow combination: the line goes to DRAM instead of staying in
        /// the cache. The path exists for write-COMBINING memory, where there
        /// is no cache to keep it in and filling the combine buffer is the
        /// whole point. Which way round the two go on a real BAR1 is a
        /// question only hardware can answer.
        #[bench]
        fn blit_a_64x64_window_with_row_copies(b: &mut Bencher) {
            let d = FakeDisplay::write_back(1920, 1080, 2048);
            let src = numbered(64, 64);
            b.iter(|| d.blit_from(400, 300, black_box(&src), 64, 64, 64));
        }

        /// A blit starting past the visible width but still inside the
        /// scanline's padding, which is a legal destination (see
        /// `padded_w`): the copy happens, into bytes nobody scans out.
        #[bench]
        fn blit_into_the_off_screen_padding_only(b: &mut Bencher) {
            let d = hd();
            let src = numbered(64, 64);
            b.iter(|| d.blit_from(1920, 300, black_box(&src), 64, 64, 64));
        }

        /// A blit past the end of the pitch as well: all clipping, no copy.
        /// Not a floor -- it is what the primitive costs to decide there is
        /// nothing to do, which is what a damage rectangle outside the mode
        /// costs.
        #[bench]
        fn blit_clipped_away_entirely(b: &mut Bencher) {
            let d = hd();
            let src = numbered(64, 64);
            b.iter(|| d.blit_from(2048, 300, black_box(&src), 64, 64, 64));
        }

        // ---- fill_rect and clear ----

        /// A full-screen clear, the ARGB8888 word-store loop.
        #[bench]
        fn clear_a_whole_1080p_screen(b: &mut Bencher) {
            let d = hd();
            b.iter(|| d.clear(black_box(RED)));
        }

        /// One 16-pixel-tall console row, which is what scrolling leaves blank.
        #[bench]
        fn fill_one_console_row_of_1080p(b: &mut Bencher) {
            let d = hd();
            let rect = Rectangle {
                x: 0,
                y: 1064,
                width: 1920,
                height: 16,
            };
            b.iter(|| d.fill_rect(black_box(&rect), RED));
        }

        /// A 64x64 fill through the word-store loop, to pair with the
        /// pixel-by-pixel row below on exactly the same rectangle.
        #[bench]
        fn fill_a_64x64_rectangle_in_argb8888(b: &mut Bencher) {
            let d = hd();
            let rect = Rectangle {
                x: 100,
                y: 100,
                width: 64,
                height: 64,
            };
            b.iter(|| d.fill_rect(black_box(&rect), RED));
        }

        /// The same 64x64 rectangle on a 24-bit mode, which has no word-store
        /// loop and goes through `draw_pixel` per pixel -- re-deriving the
        /// framebuffer slice, re-reading the mirror flag and re-checking the
        /// bound 4096 times. The ratio against the row above is the whole
        /// reason the ARGB8888 special case is written out.
        #[bench]
        fn fill_a_64x64_rectangle_pixel_by_pixel(b: &mut Bencher) {
            let mut d = FakeDisplay::new(1920, 1080, 2048);
            Arc::get_mut(&mut d).unwrap().info.format = ColorFormat::RGB888;
            let rect = Rectangle {
                x: 100,
                y: 100,
                width: 64,
                height: 64,
            };
            b.iter(|| d.fill_rect(black_box(&rect), RED));
        }

        /// A rectangle that starts past the bottom edge: the clip decision
        /// alone.
        #[bench]
        fn fill_a_rectangle_clipped_away_entirely(b: &mut Bencher) {
            let d = hd();
            let rect = Rectangle {
                x: 0,
                y: 1080,
                width: 1920,
                height: 16,
            };
            b.iter(|| d.fill_rect(black_box(&rect), RED));
        }

        // ---- copy_rect: the console scroll ----

        /// The console scroll: 1079 rows moved up by one. Source and
        /// destination overlap, so this is `copy_within` per row, and on real
        /// hardware it is a *read* out of the aperture as well as a write.
        #[bench]
        fn scroll_a_1080p_console_up_one_row(b: &mut Bencher) {
            let d = hd();
            b.iter(|| d.copy_rect(0, black_box(1), 0, 0, 1920, 1079));
        }

        /// A 64x64 block moved, to price the per-row overhead against the
        /// full-screen scroll above.
        #[bench]
        fn copy_a_64x64_block(b: &mut Bencher) {
            let d = hd();
            b.iter(|| d.copy_rect(black_box(100), 100, 400, 400, 64, 64));
        }

        // ---- blit_argb_over: the kernel-composited cursor ----

        /// A fully opaque 64x64 pointer. Opaque pixels are copied without
        /// reading the destination, which is the case the operator is written
        /// to favour.
        #[bench]
        fn composite_an_opaque_64x64_cursor(b: &mut Bencher) {
            let d = hd();
            let src = cursor(0xff);
            b.iter(|| d.blit_argb_over(400, 300, black_box(&src), 64, 64, 64));
        }

        /// A half-transparent 64x64 pointer: every pixel is a
        /// read-modify-write and three divisions by 255. On a PCIe aperture the
        /// read is the expensive half and this row cannot show it; what it does
        /// show is the arithmetic against the opaque row.
        #[bench]
        fn composite_a_half_transparent_64x64_cursor(b: &mut Bencher) {
            let d = hd();
            let src = cursor(0x80);
            b.iter(|| d.blit_argb_over(400, 300, black_box(&src), 64, 64, 64));
        }

        /// A fully transparent 64x64 pointer: every pixel is skipped on the
        /// alpha test, so this is the loop and the clipping with no pixel work
        /// at all -- the floor of this family, in its own units.
        #[bench]
        fn composite_a_fully_transparent_64x64_cursor(b: &mut Bencher) {
            let d = hd();
            let src = cursor(0x00);
            b.iter(|| d.blit_argb_over(400, 300, black_box(&src), 64, 64, 64));
        }

        /// A pointer half off the left edge, which is the per-pixel `px < 0`
        /// branch taken for half the window. Clipping here is per pixel, not
        /// per row, and this row is what that costs.
        #[bench]
        fn composite_a_cursor_half_off_the_left_edge(b: &mut Bencher) {
            let d = hd();
            let src = cursor(0xff);
            b.iter(|| d.blit_argb_over(-32, 300, black_box(&src), 64, 64, 64));
        }

        // ---- read_into: what the software cursor saves ----

        /// The 64x64 window the software cursor reads back before drawing
        /// itself. On real hardware this is an uncached read out of a PCIe
        /// aperture; here it is a cached memcpy, so of every row in this module
        /// this is the one whose figure is furthest from the truth.
        #[bench]
        fn read_back_a_64x64_window(b: &mut Bencher) {
            let d = hd();
            let mut dst = alloc::vec![0u32; 64 * 64];
            b.iter(|| {
                black_box(d.read_into(400, 300, black_box(&mut dst), 64, 64, 64));
            });
        }

        /// One whole scanline read back.
        #[bench]
        fn read_back_one_1080p_row(b: &mut Bencher) {
            let d = hd();
            let mut dst = alloc::vec![0u32; 2048];
            b.iter(|| {
                black_box(d.read_into(0, 540, black_box(&mut dst), 2048, 1920, 1));
            });
        }

        /// A refusal: the window is empty. Pairs with the two above to show
        /// that the bounds work before the copy costs nothing worth hoisting.
        #[bench]
        fn refuse_a_read_of_an_empty_window(b: &mut Bencher) {
            let d = hd();
            let mut dst = alloc::vec![0u32; 64];
            b.iter(|| {
                black_box(d.read_into(0, 1080, black_box(&mut dst), 64, 64, 64));
            });
        }

        // ---- the per-pixel arithmetic, and its floors ----

        /// One pixel drawn through the public primitive: framebuffer slice,
        /// mirror flag, offset, bound check, `write_color`.
        #[bench]
        fn draw_one_pixel(b: &mut Bencher) {
            let d = hd();
            b.iter(|| d.draw_pixel(black_box(500), black_box(400), RED));
        }

        /// The same call rejected on the visible bound, which is what every
        /// off-screen pixel of a clipped glyph costs.
        #[bench]
        fn draw_one_pixel_outside_the_screen(b: &mut Bencher) {
            let d = hd();
            b.iter(|| d.draw_pixel(black_box(1920), black_box(400), RED));
        }

        /// `XMap::px` with the mirror off: the default, and Moebius's machines.
        #[bench]
        fn map_one_pixel_unmirrored(b: &mut Bencher) {
            let m = xmap(false, 1920);
            b.iter(|| black_box(m.px(black_box(1000))));
        }

        /// `XMap::px` with the mirror on: two saturating subtractions.
        #[bench]
        fn map_one_pixel_mirrored(b: &mut Bencher) {
            let m = xmap(true, 1920);
            b.iter(|| black_box(m.px(black_box(1000))));
        }

        /// A whole span mapped at once, which is what `fill_rect` and
        /// `copy_rect` do instead of asking per pixel.
        #[bench]
        fn map_a_mirrored_range(b: &mut Bencher) {
            let m = xmap(true, 1920);
            b.iter(|| {
                let (l, r) = m.range(black_box(100), black_box(500));
                black_box(l ^ r)
            });
        }

        /// `pixel_fits`: a `checked_add` and a comparison.
        #[bench]
        fn check_that_one_pixel_fits(b: &mut Bencher) {
            b.iter(|| black_box(pixel_fits(black_box(8_000_000), 4, 8_847_360)));
        }

        /// The floor for the two mapping rows: a call that decides nothing and
        /// hands back a `u32`. Three figures level with this one mean the
        /// mapping arithmetic is free and what was measured was the call.
        #[bench]
        fn the_mapping_floor(b: &mut Bencher) {
            #[inline(never)]
            fn nothing(x: u32) -> u32 {
                x
            }
            b.iter(|| black_box(nothing(black_box(1000))));
        }

        /// The floor for [`check_that_one_pixel_fits`], which returns a `bool`
        /// and not a `u32`: a family's floor has to hand back the same thing of
        /// the same size, or the comparison is between two different calls.
        #[bench]
        fn the_bound_check_floor(b: &mut Bencher) {
            #[inline(never)]
            fn nothing(x: usize) -> bool {
                x != 0
            }
            b.iter(|| black_box(nothing(black_box(8_000_000))));
        }
    }
}
