//! An emulated DRM/KMS output, so the present path can be tested with no GPU.
//!
//! Everything from `CREATE_DUMB` to the completion event is bookkeeping and was
//! already reachable from a host test. The copy in the middle was not: the
//! software-KMS scanout blits into `primary_display()`, which is
//! `kernel_hal::drivers::all_display().first()`, and a unit-test binary never
//! runs the hosted kernel's device bring-up. With nothing registered,
//! `software_kms_active()` is false, the synthetic CRTC/connector/plane do not
//! exist, `GETRESOURCES` reports no KMS at all, and every present stops at
//! `PresentError::NoDisplay` before touching a pixel. So the half of the path
//! that decides *which* pixels reach the screen -- the clip against the mode,
//! the damage rectangle, the write-combining line expansion, the cursor
//! composite -- had no test on any machine without a GPU, which is every
//! machine in CI.
//!
//! This registers one [`DisplayScheme`] over a heap buffer and reprograms it per
//! test, which is as close to a real output as the software-KMS path can tell:
//! it goes through `DisplayScheme::blit_from` exactly as a UEFI GOP or a GPU
//! BAR1 aperture does, honours a padded pitch, and can claim to be
//! write-combining so the `MOVNTDQ` store path runs for real.
//!
//! The buffer is filled with [`UNTOUCHED`] before each test, so "the present
//! wrote this" and "the present left this alone" are distinguishable -- which
//! is the whole point when the bug under test is writing too few columns or too
//! many.

extern crate std;

use alloc::{sync::Arc, vec::Vec};

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use kernel_hal::drivers::prelude::{ColorFormat, DisplayInfo, FrameBuffer};
use kernel_hal::drivers::scheme::{DisplayScheme, Scheme};
use spin::{Mutex, Once};
use zcore_drivers::Device;

/// Filler for every pixel of the emulated scanout before a test runs. Chosen to
/// be a value no test writes on purpose, so an assertion can say "nothing
/// touched this" instead of only "this is zero" -- a freshly committed buffer is
/// zero too, which made the two indistinguishable.
pub(crate) const UNTOUCHED: u32 = 0x5A5A_5A5A;

/// Largest scanout the emulation backs. 8 MiB is a 1024-pixel pitch at 2048
/// rows, or any realistic test mode with room for padding; allocated once and
/// never freed, because the registered display hands out `&mut [u8]` over it for
/// as long as the process lives.
const MAX_BYTES: usize = 8 * 1024 * 1024;

struct Config {
    width: u32,
    height: u32,
    /// In BYTES, like `DisplayInfo::pitch`.
    pitch: u32,
    wc: bool,
}

static CONFIG: Mutex<Config> = Mutex::new(Config {
    width: 0,
    height: 0,
    pitch: 0,
    wc: false,
});

/// The scanout bytes. 64-byte aligned because that is one write-combining line
/// and one PCIe burst: an unaligned base would make every row's expansion land
/// off by a few pixels and quietly weaken what the WC tests below check.
fn fb_ptr() -> *mut u8 {
    static BUF: Once<usize> = Once::new();
    *BUF.call_once(|| {
        let layout = core::alloc::Layout::from_size_align(MAX_BYTES, 64).unwrap();
        // SAFETY: non-zero size, valid alignment. Leaked on purpose (see above).
        let p = unsafe { alloc::alloc::alloc_zeroed(layout) };
        assert!(!p.is_null(), "kms_emu: could not allocate the scanout");
        p as usize
    }) as *mut u8
}

fn fb_bytes() -> usize {
    let c = CONFIG.lock();
    (c.pitch as usize).saturating_mul(c.height as usize)
}

/// The emulated output itself. Stateless: its geometry lives in [`CONFIG`], so
/// one registered instance can be reprogrammed by each test instead of every
/// test leaking another display into a process-wide, append-only device list.
struct EmuDisplay;

impl Scheme for EmuDisplay {
    fn name(&self) -> &str {
        "kms-emu"
    }
}

impl DisplayScheme for EmuDisplay {
    fn info(&self) -> DisplayInfo {
        let c = CONFIG.lock();
        DisplayInfo {
            width: c.width,
            height: c.height,
            pitch: c.pitch,
            format: ColorFormat::ARGB8888,
            fb_base_vaddr: fb_ptr() as usize,
            fb_size: (c.pitch as usize).saturating_mul(c.height as usize),
        }
    }

    fn fb(&self) -> FrameBuffer<'_> {
        run_mid_blit_hook();
        // SAFETY: `fb_ptr()` owns `MAX_BYTES`, and `attach` refuses a geometry
        // that needs more than that, so `fb_bytes()` is always within it.
        unsafe { FrameBuffer::from_raw_parts_mut(fb_ptr(), fb_bytes()) }
    }

    fn fb_write_combining(&self) -> bool {
        CONFIG.lock().wc
    }

    fn fb_readable(&self) -> bool {
        FB_READABLE.load(Ordering::SeqCst)
    }

    fn flush(&self) -> zcore_drivers::DeviceResult {
        FLUSHES.fetch_add(1, Ordering::SeqCst);
        match *FLUSH_REFUSAL.lock() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// What the emulated output answers to a flush: `None` takes it, `Some(e)`
/// refuses it with `e`, the way a VirtIO GPU whose `TRANSFER_TO_HOST_2D` or
/// `RESOURCE_FLUSH` failed does. Put back to `None` on the guard's drop.
static FLUSH_REFUSAL: Mutex<Option<zcore_drivers::DeviceError>> = Mutex::new(None);

/// Flushes asked of the emulated output since it was attached.
static FLUSHES: AtomicU32 = AtomicU32::new(0);

/// Whether the emulated panel hands its pixels back, i.e. whether
/// `DisplayScheme::read_into` works on it.
///
/// A real panel refuses when it is not ARGB8888, and the DRM cursor path keeps an
/// older route for that case -- the one that reads the CLIENT's framebuffer to
/// erase and redraw the pointer. Every panel this kernel actually meets is
/// 32-bit, so without a way to turn read-back off here that route would have no
/// test on any machine, which is how a fallback rots into one that does not work.
static FB_READABLE: AtomicBool = AtomicBool::new(true);

/// A closure the emulated output runs every time a blit asks it for the
/// framebuffer, with the number of times it has been asked so far (0 for the
/// first band of a present).
///
/// This is the only way a test can make the SOURCE of a present change while the
/// copy is already running. No arrangement of buffers beforehand produces it: the
/// condition is that the compositor's rasteriser is still writing the buffer it
/// already handed over, which is a race, and a race with nothing to hook is a
/// race no test can stage. `blit_from` asks for the framebuffer once per band of
/// `BLIT_CHUNK_ROWS` rows, so a hook that writes the client's buffer on band 1
/// changes rows the present has already copied -- exactly the shape the present's
/// repair pass exists for.
type MidBlitHook = alloc::boxed::Box<dyn FnMut(usize) + Send>;
static MID_BLIT: Mutex<Option<MidBlitHook>> = Mutex::new(None);
static MID_BLIT_CALLS: AtomicU32 = AtomicU32::new(0);

/// Run `f` each time the blit asks for the framebuffer, until [`clear_mid_blit`]
/// or the [`Screen`] guard drops.
pub(crate) fn on_blit_band(f: impl FnMut(usize) + Send + 'static) {
    MID_BLIT_CALLS.store(0, Ordering::SeqCst);
    *MID_BLIT.lock() = Some(alloc::boxed::Box::new(f));
}

/// Forget the hook. Called from [`Screen`]'s Drop, so a hook can never outlive
/// the test that installed it and fire inside a neighbour's present.
pub(crate) fn clear_mid_blit() {
    *MID_BLIT.lock() = None;
    MID_BLIT_CALLS.store(0, Ordering::SeqCst);
}

/// How many bands the blit has asked for since the hook was installed.
pub(crate) fn mid_blit_calls() -> u32 {
    MID_BLIT_CALLS.load(Ordering::SeqCst)
}

fn run_mid_blit_hook() {
    let n = MID_BLIT_CALLS.fetch_add(1, Ordering::SeqCst) as usize;
    // The lock is released before returning the framebuffer, and a hook that
    // asked for the framebuffer again would deadlock -- which is why the hook
    // takes a band number and writes the CLIENT's buffer, never this one.
    if let Some(f) = MID_BLIT.lock().as_mut() {
        f(n);
    }
}

/// An attached emulated output, for the duration of one test.
///
/// Holds the DRM test lock as well, because a registered display changes what
/// `software_kms_active()` answers for the whole process: a neighbouring test
/// that asserts there is no KMS card must not observe this one. Dropping it
/// unregisters the display again, including while a panic unwinds.
pub(crate) struct Screen {
    _serialised: super::drm::test_globals::Held,
    /// `None` for a [`headless`] guard, which takes the lock without attaching
    /// an output at all.
    dev: Option<Device>,
    height: u32,
    pitch_px: u32,
}

impl Drop for Screen {
    fn drop(&mut self) {
        // Detach first, THEN reset: unblanking with a display still registered
        // would clear it, and the reset has to happen with nothing to clear.
        clear_mid_blit();
        FB_READABLE.store(true, Ordering::SeqCst);
        *FLUSH_REFUSAL.lock() = None;
        if let Some(dev) = self.dev.take() {
            kernel_hal::drivers::remove_device_hosted(&dev);
        }
        super::drm::reset_output_state_for_test();
    }
}

/// Attach an output whose scanline is exactly as wide as the mode.
pub(crate) fn attach(width: u32, height: u32) -> Screen {
    attach_with(width, height, width, false)
}

/// Attach an output of `width` x `height` whose scanlines are `pitch_px` pixels
/// apart, claiming to be write-combining or not.
///
/// A padded pitch is the normal case on real hardware, not an exotic one: UEFI
/// reports `PixelsPerScanLine` (2048 for a 1920-wide mode), and the padding is
/// precisely where the write-combining expansion is allowed to write. `wc` picks
/// which store path `blit_from` takes, and on x86_64 the write-combining one is
/// the non-temporal store loop for real.
pub(crate) fn attach_with(width: u32, height: u32, pitch_px: u32, wc: bool) -> Screen {
    assert!(
        pitch_px >= width,
        "a scanline cannot be shorter than the mode"
    );
    let pitch = pitch_px.checked_mul(4).expect("pitch overflow");
    let bytes = (pitch as usize)
        .checked_mul(height as usize)
        .expect("scanout overflow");
    assert!(
        bytes <= MAX_BYTES,
        "kms_emu backs at most {} bytes, asked for {}",
        MAX_BYTES,
        bytes
    );

    let serialised = super::drm::test_globals::lock();
    let dev = Device::Display(Arc::new(EmuDisplay));
    {
        let mut c = CONFIG.lock();
        c.width = width;
        c.height = height;
        c.pitch = pitch;
        c.wc = wc;
    }
    // Fill AFTER the geometry is set (`fb_bytes` reads it) and BEFORE the
    // display is visible to the present path.
    fill(UNTOUCHED, bytes);
    *FLUSH_REFUSAL.lock() = None;
    FLUSHES.store(0, Ordering::SeqCst);
    kernel_hal::drivers::add_device_hosted(dev.clone());

    Screen {
        _serialised: serialised,
        dev: Some(dev),
        height,
        pitch_px,
    }
}

/// Take the DRM test lock with NO output attached.
///
/// The configuration where a DRM driver is the only graphics device: no boot
/// framebuffer, so `software_kms_active()` is false whatever the driver claims,
/// and the core has to fall through to the driver for everything. A VirtIO-only
/// guest with no framebuffer display is exactly this, and it is the only place
/// some of the per-driver guards are load-bearing rather than redundant.
pub(crate) fn headless() -> Screen {
    Screen {
        _serialised: super::drm::test_globals::lock(),
        dev: None,
        height: 0,
        pitch_px: 0,
    }
}

fn fill(value: u32, bytes: usize) {
    let words = bytes / 4;
    // SAFETY: `bytes` was checked against `MAX_BYTES` by the caller.
    let buf = unsafe { core::slice::from_raw_parts_mut(fb_ptr() as *mut u32, words) };
    for w in buf.iter_mut() {
        *w = value;
    }
}

impl Screen {
    /// Scanline stride in pixels -- the mode's width plus any off-screen
    /// padding.
    pub(crate) fn pitch_px(&self) -> u32 {
        self.pitch_px
    }

    /// Make the panel refuse to hand its pixels back, the way one that is not
    /// ARGB8888 does. See [`FB_READABLE`]. Put back on the guard's drop.
    pub(crate) fn refuse_read_back(&self) {
        FB_READABLE.store(false, Ordering::SeqCst);
    }

    /// Make every flush from now on fail with `e` (`None`: succeed again).
    pub(crate) fn refuse_flush(&self, e: Option<zcore_drivers::DeviceError>) {
        *FLUSH_REFUSAL.lock() = e;
    }

    /// Flushes the present path has asked of this output so far.
    pub(crate) fn flushes(&self) -> u32 {
        FLUSHES.load(Ordering::SeqCst)
    }

    /// Put every pixel, padding included, back to `value`.
    pub(crate) fn repaint(&self, value: u32) {
        fill(value, (self.pitch_px as usize) * 4 * (self.height as usize));
    }

    /// One pixel of the scanout. `x` may address the off-screen padding, which
    /// is exactly what the write-combining tests need to look at.
    pub(crate) fn pixel(&self, x: u32, y: u32) -> u32 {
        assert!(x < self.pitch_px && y < self.height, "off the scanout");
        let off = (y as usize) * (self.pitch_px as usize) + x as usize;
        // SAFETY: bounds checked above against the geometry `attach_with`
        // validated against `MAX_BYTES`.
        unsafe { core::ptr::read((fb_ptr() as *const u32).add(off)) }
    }
}

/// Write one pixel of the emulated output directly, bypassing every present.
///
/// For putting a sentinel on the panel BETWEEN two blits of the same present --
/// from a [`on_blit_band`] hook -- so a test can tell a copy that touched only
/// the span it was asked for from one that repainted the whole window. Reading
/// the destination afterwards cannot distinguish those two when the source
/// agrees; a sentinel the wider copy would erase can.
///
/// Free of the [`Screen`] guard on purpose: the hook that calls it already runs
/// inside a present, where the guard is borrowed.
pub(crate) fn poke(pitch_px: u32, x: u32, y: u32, v: u32) {
    let off = (y as usize) * (pitch_px as usize) + x as usize;
    assert!(
        off.saturating_mul(4) < MAX_BYTES,
        "poke off the emulated scanout"
    );
    // SAFETY: bounds checked above against the allocation `fb_ptr()` owns.
    unsafe { core::ptr::write((fb_ptr() as *mut u32).add(off), v) }
}

/// ---------------------------------------------------------------------------
/// The hardware-KMS half: an emulated GPU that owns scanout itself.
/// ---------------------------------------------------------------------------
///
/// A display alone puts the DRM core on the SOFTWARE KMS path: it blits dumb
/// buffers into the framebuffer itself. That is what runs under QEMU and what
/// [`Screen`] above exercises. On Moebius's machine it is not the only path:
/// with `nvidia.hwflip` (or NVC57E surface flip) the NVIDIA driver declares
/// `has_hardware_kms()` and the core hands it the frame instead, which changes
/// four things at once -- ADDFB2 asks the driver to make its OWN framebuffer
/// object, the flip goes to the driver by that private id, the software blit is
/// skipped entirely, and the pointer has to be recomposited on top afterwards
/// because the driver's flip replaced the whole scanout.
///
/// None of that ran in CI either, and it cannot: it needs a driver that claims
/// hardware KMS, and the only one is `NvidiaGpu` behind MMIO. So this is one,
/// recording what it was asked to do and answering as a real driver would --
/// including refusing a flip, which is the case the fallback exists for.
use kernel_hal::drivers::scheme::drm::{
    DisplayMode, DrmCaps, DrmConnector, DrmCrtc, DrmPlane, GemAperture, GemHandle,
};
use kernel_hal::drivers::scheme::DrmScheme;

/// First framebuffer id the emulated GPU hands out. Deliberately nowhere near
/// the DRM core's ids (which start at 1): the core and the driver keep separate
/// framebuffer namespaces, and every test that watches a flip checks the driver
/// was given ITS OWN id. Mixing the two is invisible while both count from 1.
pub(crate) const EMU_DRIVER_FB_BASE: u32 = 0x9000;

/// One `create_fb` the emulated GPU served: the core's GEM handle and the
/// geometry it was given, plus the private id it answered with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CreatedFb {
    pub(crate) gem_handle: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pitch: u32,
    pub(crate) driver_fb_id: u32,
    /// `Some(log2 GOBs per block)` for a block-linear one.
    pub(crate) block_linear: Option<u8>,
}

/// One cursor image the emulated GPU was offered, exactly as the core handed it
/// over. The pixels matter: a plane fed the wrong rows draws a garbled pointer,
/// and that is indistinguishable from "the plane took it" if only the call is
/// counted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CursorImage {
    pub(crate) argb: Vec<u32>,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

#[derive(Default)]
struct GpuCalls {
    created_fbs: Vec<CreatedFb>,
    /// Framebuffer ids `page_flip` was called with, in order.
    flips: Vec<u32>,
    vblank_waits: u32,
    /// Every image offered to `hw_cursor_set`, accepted or not.
    cursor_images: Vec<CursorImage>,
    /// Positions `hw_cursor_move` was given, in order.
    cursor_moves: Vec<(i32, i32)>,
    cursor_hides: u32,
    /// Every `set_display_mode` that was not a test: (w, h, Hz, fb).
    modesets: Vec<(u32, u32, u32, u32)>,
    /// The handle ids `free_buffer` was given, in order.
    freed: Vec<u32>,
    /// The pids `nouveau_release_process` was told have exited, in order.
    released_pids: Vec<u64>,
}

/// An emulated GPU driver. Build one with [`EmuGpu::new`], set what it claims,
/// and attach it with [`Screen::attach_gpu`].
pub(crate) struct EmuGpu {
    name: &'static str,
    /// Whether this GPU owns scanout. Live, like the real thing: the NVIDIA
    /// driver's `has_hardware_kms()` is
    /// `surfaceflip_enabled() && hwflip_ready()`, and `hwflip_ready()` latches
    /// during bring-up -- so the answer really does change under a client that
    /// is mid-probe.
    hardware_kms: AtomicBool,
    crtcs: Vec<u32>,
    connectors: Vec<u32>,
    planes: Vec<u32>,
    /// Whether `page_flip` succeeds. A driver that refuses is the whole reason
    /// the software fallback exists, so it has to be reachable.
    accepts_flips: AtomicBool,
    /// Whether the display engine has a cursor plane to give. A driver without
    /// one still gets offered the image and answers `false`, which is what puts
    /// the software pointer back in charge.
    hw_cursor_plane: AtomicBool,
    next_fb: AtomicU32,
    /// What this GPU reports when asked for its connector's EDID. A driver
    /// reports what it read off the DDC line, and that is not always an EDID:
    /// the NVIDIA driver only gets 32 bytes from the RM and had to make a block
    /// out of them. Whether such a block is fit to be served is the DRM core's
    /// decision, so the core needs a driver that can hand it a bad one.
    edid: Option<[u8; 128]>,
    /// Whether this GPU drives the boot display, and whether it can compute.
    /// The two roles `build_gpu_nodes` reads: on the NVIDIA driver they are
    /// `drives_boot_display()` and its negation, so a card is one or the other
    /// and never both.
    console: bool,
    compute: bool,
    /// The PCI address this GPU reports, which is what the node order sorts on.
    bdf: Option<(u32, u8, u8, u8)>,
    /// The panel limits this GPU reports from `get_caps`. Two cards really do
    /// report different ones -- a headless card's display engine is not the
    /// one with the monitor on it -- and without a difference there is no way
    /// to tell which card the core asked.
    caps_max: (u32, u32),
    /// Whether this GPU serves the nouveau uAPI, and whether its RM is up.
    /// Live, because a deferred console bring-up really does flip the second
    /// one under a client.
    nouveau_capable: bool,
    nouveau_ready: AtomicBool,
    /// Driver-private GEM objects this GPU keeps in device memory, the way
    /// nouveau's VRAM-only `GEM_NEW` ones never enter the core's table nor
    /// `gem_mmap` (no host address): what `gem_aperture` answers `Vram` for,
    /// `(handle, owner pid)`, owner 0 being nobody's in particular.
    vram_objects: Vec<(u32, u64)>,
    /// Driver-private GEM objects this GPU keeps in host RAM (GART), the way
    /// nouveau's sysmem `GEM_NEW` ones do: a host physical address, so
    /// `gem_mmap` has them and `gem_aperture` answers `Sysmem`. What a PRIME
    /// import resolves to, and the only kind a second card can scan out of.
    sysmem_objects: Vec<(u32, u64)>,
    /// The modes this GPU can set the panel to, as nvkms lists them; empty
    /// for a driver that does no modesets.
    modes: Vec<DisplayMode>,
    /// The hardware frame counter, `u32::MAX` for a GPU that has none.
    frame: AtomicU32,
    /// Whether it scans block-linear out (nvkms), and whether it then takes
    /// the block-linear fbs it is offered.
    block_linear: AtomicBool,
    takes_block_linear: AtomicBool,
    /// Whether it lights monitors of its own (nvkms on that card).
    own_display: AtomicBool,
    /// A connector change the next `poll_connectors` reports.
    hotplug: AtomicBool,
    calls: Mutex<GpuCalls>,
}

impl EmuGpu {
    /// A GPU that does NOT own scanout -- a VirtIO-like driver, which is what
    /// the mixed-topology filter is about.
    pub(crate) fn new(name: &'static str) -> EmuGpu {
        EmuGpu {
            name,
            hardware_kms: AtomicBool::new(false),
            crtcs: alloc::vec![40],
            connectors: alloc::vec![41],
            planes: alloc::vec![42],
            accepts_flips: AtomicBool::new(true),
            hw_cursor_plane: AtomicBool::new(false),
            next_fb: AtomicU32::new(EMU_DRIVER_FB_BASE),
            edid: None,
            console: false,
            compute: false,
            bdf: None,
            caps_max: (4096, 4096),
            nouveau_capable: false,
            nouveau_ready: AtomicBool::new(false),
            vram_objects: Vec::new(),
            sysmem_objects: Vec::new(),
            modes: Vec::new(),
            frame: AtomicU32::new(u32::MAX),
            block_linear: AtomicBool::new(false),
            takes_block_linear: AtomicBool::new(true),
            own_display: AtomicBool::new(false),
            hotplug: AtomicBool::new(false),
            calls: Mutex::new(GpuCalls::default()),
        }
    }

    /// One more GEM object of this GPU that lives in device memory: no host
    /// address, so no mapping anywhere the core looks, but an object all the
    /// same.
    pub(crate) fn with_vram_object(mut self, handle: u32) -> EmuGpu {
        self.vram_objects.push((handle, 0));
        self
    }

    /// [`with_vram_object`](Self::with_vram_object), but `pid`'s: another
    /// process asking `gem_aperture` about it is told `Unknown`, the way the
    /// NVIDIA driver answers for an object the asker may not touch.
    pub(crate) fn with_vram_object_of(mut self, handle: u32, pid: u64) -> EmuGpu {
        self.vram_objects.push((handle, pid));
        self
    }

    /// One more GEM object of this GPU that lives in host RAM: `gem_aperture`
    /// answers `Sysmem` for it, which is how a card says "that object is
    /// mine, and it has an address the CPU can read". Nobody's in particular
    /// (owner 0), so any pid asking is told the truth -- the card question
    /// and the owner question are separate ones.
    pub(crate) fn with_sysmem_object(mut self, handle: u32) -> EmuGpu {
        self.sysmem_objects.push((handle, 0));
        self
    }

    /// An NVIDIA-like GPU: it serves the nouveau uAPI, and `ready` says
    /// whether its RM is attached yet. A card that is capable but cold is the
    /// console GPU before `nvidia.console_gpu` has brought it up.
    pub(crate) fn with_nouveau_uapi(self, ready: bool) -> EmuGpu {
        let mut gpu = self;
        gpu.nouveau_capable = true;
        gpu.nouveau_ready = AtomicBool::new(ready);
        gpu
    }

    /// The card that drives the boot display at `bdf`: `is_console_gpu()`, and
    /// NOT a compute GPU, exactly as the NVIDIA driver answers for the GOP
    /// card.
    pub(crate) fn console_at(mut self, bus: u8, dev: u8) -> EmuGpu {
        self.console = true;
        self.compute = false;
        self.bdf = Some((0, bus, dev, 0));
        self
    }

    /// The headless card at `bdf`: `is_compute_gpu()` and not the console GPU,
    /// which is what the second NVIDIA card on a two-card box answers.
    pub(crate) fn compute_at(mut self, bus: u8, dev: u8) -> EmuGpu {
        self.console = false;
        self.compute = true;
        self.bdf = Some((0, bus, dev, 0));
        self
    }

    /// The block this GPU reports for its connector, whatever it is. Passing one
    /// that is not a valid EDID is the point: the core has to refuse it.
    /// A GPU that does real modesets (nvkms): it lists `modes` and sets any
    /// of them.
    pub(crate) fn with_modes(mut self, modes: &[DisplayMode]) -> EmuGpu {
        self.modes = modes.to_vec();
        self
    }

    pub(crate) fn with_edid(mut self, block: [u8; 128]) -> EmuGpu {
        self.edid = Some(block);
        self
    }

    /// The CRTC and connector ids this GPU lists, so a test with two cards can
    /// tell WHICH card's topology came back rather than only how much of it.
    /// Every `EmuGpu` lists the same pair by default, which cannot distinguish
    /// "its own card" from "some card".
    pub(crate) fn with_topology(mut self, crtcs: &[u32], connectors: &[u32]) -> EmuGpu {
        self.crtcs = crtcs.to_vec();
        self.connectors = connectors.to_vec();
        self
    }

    /// The panel limits this GPU reports, so a test can tell which card the
    /// core asked for its capabilities.
    pub(crate) fn with_caps(mut self, max_width: u32, max_height: u32) -> EmuGpu {
        self.caps_max = (max_width, max_height);
        self
    }

    /// A GPU that declares `has_hardware_kms()`, like the NVIDIA driver with
    /// `nvidia.hwflip`.
    pub(crate) fn hardware_kms(name: &'static str) -> EmuGpu {
        let gpu = EmuGpu::new(name);
        gpu.hardware_kms.store(true, Ordering::Relaxed);
        gpu
    }

    /// The CRTC, connector and plane ids this GPU reports. Two GPUs given the
    /// same ids is not a contrived case: two cards of the same model really do
    /// return the same synthetic ids, and that is what the de-duplication in
    /// `get_resources` is for.
    pub(crate) fn with_ids(mut self, crtc: u32, connector: u32, plane: u32) -> EmuGpu {
        self.crtcs = alloc::vec![crtc];
        self.connectors = alloc::vec![connector];
        self.planes = alloc::vec![plane];
        self
    }

    /// Give this GPU a working display-engine cursor plane, like the NVIDIA
    /// driver's NVC57E cursor surface with `nvidia.hwcursor` on. Without it
    /// `hw_cursor_set` refuses, which is the default everywhere else.
    pub(crate) fn with_cursor_plane(self) -> EmuGpu {
        self.hw_cursor_plane.store(true, Ordering::Relaxed);
        self
    }
}

impl Scheme for EmuGpu {
    fn name(&self) -> &str {
        self.name
    }
}

impl DrmScheme for EmuGpu {
    fn nouveau_release_process(&self, pid: u64) {
        self.calls.lock().released_pids.push(pid);
    }

    fn pci_bdf(&self) -> Option<(u32, u8, u8, u8)> {
        self.bdf
    }

    fn free_buffer(&self, handle: GemHandle) {
        self.calls.lock().freed.push(handle.id);
    }

    fn is_console_gpu(&self) -> bool {
        self.console
    }

    fn is_compute_gpu(&self) -> bool {
        self.compute
    }

    fn nouveau_uapi_capable(&self) -> bool {
        self.nouveau_capable
    }

    fn nouveau_uapi_ready(&self) -> bool {
        self.nouveau_ready.load(Ordering::Relaxed)
    }

    fn gem_aperture(&self, handle_id: u32, pid: u64) -> GemAperture {
        let mine = |list: &Vec<(u32, u64)>| {
            list.iter()
                .any(|&(h, owner)| h == handle_id && (pid == 0 || owner == 0 || owner == pid))
        };
        if mine(&self.vram_objects) {
            GemAperture::Vram
        } else if mine(&self.sysmem_objects) {
            GemAperture::Sysmem
        } else {
            GemAperture::Unknown
        }
    }

    fn get_caps(&self) -> DrmCaps {
        DrmCaps {
            has_3d: false,
            has_cursor: true,
            max_width: self.caps_max.0,
            max_height: self.caps_max.1,
        }
    }

    fn has_hardware_kms(&self) -> bool {
        self.hardware_kms.load(Ordering::Relaxed)
    }

    fn get_connector_edid(&self, id: u32) -> Option<[u8; 128]> {
        self.connectors.contains(&id).then_some(self.edid).flatten()
    }

    fn create_fb(&self, handle_id: u32, width: u32, height: u32, pitch: u32) -> Option<u32> {
        self.create_fb_tiled(handle_id, width, height, pitch, None)
    }

    fn scans_out_block_linear(&self) -> bool {
        self.block_linear.load(Ordering::Relaxed)
    }

    fn drives_own_display(&self) -> bool {
        self.own_display.load(Ordering::Relaxed)
    }

    fn poll_connectors(&self) -> bool {
        self.hotplug.swap(false, Ordering::Relaxed)
    }

    fn create_fb_tiled(
        &self,
        handle_id: u32,
        width: u32,
        height: u32,
        pitch: u32,
        block_linear: Option<u8>,
    ) -> Option<u32> {
        if block_linear.is_some()
            && !(self.block_linear.load(Ordering::Relaxed)
                && self.takes_block_linear.load(Ordering::Relaxed))
        {
            return None;
        }
        let driver_fb_id = self.next_fb.fetch_add(1, Ordering::Relaxed);
        self.calls.lock().created_fbs.push(CreatedFb {
            gem_handle: handle_id,
            width,
            height,
            pitch,
            driver_fb_id,
            block_linear,
        });
        Some(driver_fb_id)
    }

    fn display_modes(&self) -> Vec<DisplayMode> {
        self.modes.clone()
    }

    fn hw_frame_count(&self) -> Option<u32> {
        let f = self.frame.load(Ordering::Relaxed);
        (f != u32::MAX).then_some(f)
    }

    fn set_display_mode(
        &self,
        w: u32,
        h: u32,
        hz: u32,
        fb: u32,
        test_only: bool,
    ) -> Option<Result<(), alloc::string::String>> {
        if self.modes.is_empty() {
            return None;
        }
        if !self.modes.iter().any(|m| m.width == w && m.height == h) {
            return Some(Err(alloc::string::String::from("no such mode")));
        }
        if !test_only {
            self.calls.lock().modesets.push((w, h, hz, fb));
        }
        Some(Ok(()))
    }

    fn page_flip(&self, fb_id: u32) -> bool {
        self.calls.lock().flips.push(fb_id);
        self.accepts_flips.load(Ordering::Relaxed)
    }

    /// The legacy per-driver cursor ioctl, which nothing on this tree uses: the
    /// pointer goes through `hw_cursor_*` or through the software compositor.
    fn set_cursor(&self, _crtc_id: u32, _x: i32, _y: i32, _handle: u32, _flags: u32) -> bool {
        false
    }

    fn hw_cursor_set(&self, argb: &[u32], w: u32, h: u32) -> bool {
        self.calls.lock().cursor_images.push(CursorImage {
            argb: argb.to_vec(),
            width: w,
            height: h,
        });
        self.hw_cursor_plane.load(Ordering::Relaxed)
    }

    fn hw_cursor_move(&self, x: i32, y: i32) -> bool {
        self.calls.lock().cursor_moves.push((x, y));
        self.hw_cursor_plane.load(Ordering::Relaxed)
    }

    fn hw_cursor_hide(&self) -> bool {
        self.calls.lock().cursor_hides += 1;
        self.hw_cursor_plane.load(Ordering::Relaxed)
    }

    fn wait_vblank(&self, _crtc_id: u32) -> bool {
        self.calls.lock().vblank_waits += 1;
        true
    }

    fn get_resources(&self) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
        (Vec::new(), self.crtcs.clone(), self.connectors.clone())
    }

    fn get_connector(&self, id: u32) -> Option<DrmConnector> {
        self.connectors.contains(&id).then_some(DrmConnector {
            id,
            connected: true,
            mm_width: 530,
            mm_height: 300,
            connector_type: 11,
        })
    }

    fn get_crtc(&self, id: u32) -> Option<DrmCrtc> {
        self.crtcs.contains(&id).then_some(DrmCrtc {
            id,
            // The driver's own idea of what it is scanning out, in its own
            // framebuffer namespace. The core must not pass this to userspace.
            fb_id: EMU_DRIVER_FB_BASE,
            x: 0,
            y: 0,
        })
    }

    fn get_plane(&self, id: u32) -> Option<DrmPlane> {
        self.planes.contains(&id).then_some(DrmPlane {
            id,
            crtc_id: self.crtcs[0],
            fb_id: EMU_DRIVER_FB_BASE,
            possible_crtcs: 1,
            plane_type: 1,
        })
    }

    fn get_planes(&self) -> Vec<u32> {
        self.planes.clone()
    }

    #[allow(clippy::too_many_arguments)]
    fn set_plane(
        &self,
        _plane_id: u32,
        _crtc_id: u32,
        _fb_id: u32,
        _x: i32,
        _y: i32,
        _w: u32,
        _h: u32,
        _src_x: u32,
        _src_y: u32,
        _src_w: u32,
        _src_h: u32,
    ) -> bool {
        false
    }
}

/// An attached emulated GPU, for the duration of one test. Dropping it takes the
/// driver back out of both registries, including while a panic unwinds -- a
/// driver left behind would put every later test in the process on the hardware
/// path (see `drm::unregister_driver`).
pub(crate) struct Gpu {
    dev: Device,
    driver: Arc<dyn DrmScheme>,
    gpu: Arc<EmuGpu>,
}

impl Drop for Gpu {
    fn drop(&mut self) {
        kernel_hal::drivers::remove_device_hosted(&self.dev);
        super::drm::unregister_driver(&self.driver);
    }
}

impl Gpu {
    /// Whether `driver` is this GPU: what finds its node in `drm::gpu_nodes()`.
    pub(crate) fn is_driver(&self, driver: &Arc<dyn DrmScheme>) -> bool {
        Arc::ptr_eq(&self.driver, driver)
    }

    /// The framebuffer ids the driver was asked to flip, in order. These are the
    /// DRIVER's ids, not the DRM core's.
    pub(crate) fn flips(&self) -> Vec<u32> {
        self.gpu.calls.lock().flips.clone()
    }

    /// Where the hardware frame counter stands, as if `n` vblanks had come;
    /// a GPU never given one has none.
    pub(crate) fn set_frame(&self, n: u32) {
        self.gpu.frame.store(n, Ordering::Relaxed);
    }

    /// Whether the GPU lights monitors of its own (nvkms on that card).
    pub(crate) fn set_own_display(&self, on: bool) {
        self.gpu.own_display.store(on, Ordering::Relaxed);
    }

    /// A monitor came or went: the next poll of the connectors says so.
    pub(crate) fn plug(&self) {
        self.gpu.hotplug.store(true, Ordering::Relaxed);
    }

    /// Whether the GPU scans block-linear out as it is (nvkms), and whether
    /// it then takes the block-linear fbs it is offered.
    pub(crate) fn set_block_linear(&self, scans: bool, takes: bool) {
        self.gpu.block_linear.store(scans, Ordering::Relaxed);
        self.gpu.takes_block_linear.store(takes, Ordering::Relaxed);
    }

    /// Every modeset the driver committed: (w, h, Hz, fb).
    pub(crate) fn modesets(&self) -> Vec<(u32, u32, u32, u32)> {
        self.gpu.calls.lock().modesets.clone()
    }

    /// Every `create_fb` the driver served.
    pub(crate) fn created_fbs(&self) -> Vec<CreatedFb> {
        self.gpu.calls.lock().created_fbs.clone()
    }

    /// Every handle id the driver was told to free, in order.
    pub(crate) fn freed(&self) -> Vec<u32> {
        self.gpu.calls.lock().freed.clone()
    }

    /// The pids this GPU was told have exited (`nouveau_release_process`).
    pub(crate) fn released_pids(&self) -> Vec<u64> {
        self.gpu.calls.lock().released_pids.clone()
    }

    /// How many times the driver's `wait_vblank` was called.
    pub(crate) fn vblank_waits(&self) -> u32 {
        self.gpu.calls.lock().vblank_waits
    }

    /// Take scanout away from this driver, or give it back, with the GPU
    /// already registered -- which is what the NVIDIA driver does to itself
    /// when `hwflip_ready()` latches. A client that is part way through a
    /// multi-ioctl query sees the topology answer change underneath it.
    pub(crate) fn set_hardware_kms(&self, on: bool) {
        self.gpu.hardware_kms.store(on, Ordering::Relaxed);
    }

    /// Attach (or detach) this GPU's RM with the card already registered,
    /// which is what a deferred console bring-up does: the card answers "not
    /// ready" through the whole boot and then starts answering "ready".
    pub(crate) fn set_nouveau_ready(&self, on: bool) {
        self.gpu.nouveau_ready.store(on, Ordering::Relaxed);
    }

    /// Make the driver refuse every following flip, as a real one does when the
    /// display engine will not take the surface. The core then has to fall back
    /// to the software blit rather than leave the panel dark.
    pub(crate) fn refuse_flips(&self) {
        self.gpu.accepts_flips.store(false, Ordering::Relaxed);
    }

    /// Every cursor image the driver was offered, in order.
    pub(crate) fn cursor_images(&self) -> Vec<CursorImage> {
        self.gpu.calls.lock().cursor_images.clone()
    }

    /// Every position the driver's cursor plane was moved to, in order.
    pub(crate) fn cursor_moves(&self) -> Vec<(i32, i32)> {
        self.gpu.calls.lock().cursor_moves.clone()
    }

    /// How many times the driver was told to switch its cursor plane off.
    pub(crate) fn cursor_hides(&self) -> u32 {
        self.gpu.calls.lock().cursor_hides
    }
}

impl Screen {
    /// Register `gpu` as a DRM driver for as long as the returned guard lives.
    ///
    /// Taking `&self` is the point: an attached [`Screen`] is already holding
    /// the DRM test lock, and a driver registered without it would change what
    /// `software_kms_active()` answers under a test running in another thread.
    /// It is also the honest configuration -- a hardware-KMS GPU on this tree
    /// still has the boot framebuffer beside it, and that is where the pointer
    /// is composited after a driver flip.
    pub(crate) fn attach_gpu(&self, gpu: EmuGpu) -> Gpu {
        let gpu = Arc::new(gpu);
        let driver: Arc<dyn DrmScheme> = gpu.clone();
        super::drm::register_driver(driver.clone());
        let dev = Device::Drm(driver.clone());
        kernel_hal::drivers::add_device_hosted(dev.clone());
        Gpu { dev, driver, gpu }
    }
}
