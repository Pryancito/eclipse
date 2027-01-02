//! DRM (Direct Rendering Manager) Subsystem for zCore
//!
//! Provides a unified interface for graphics drivers (NVIDIA, VirtIO, etc.)
//! and handles buffer management (GEM) and mode setting (KMS).

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::convert::TryFrom;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;
use lock::Mutex;

use crate::sync::{Event, EventBus};
use kernel_hal::drivers;
use kernel_hal::mem::phys_to_virt;
pub use zcore_drivers::scheme::drm::{
    DrmCaps, DrmConnector, DrmCrtc, DrmPlane, GemAperture, GemHandle,
};
use zcore_drivers::scheme::{DisplayScheme, DrmScheme};
use zircon_object::vm::{pages, MMUFlags, VmObject};

/// Synthetic KMS object IDs used when there is no real DRM/KMS driver — only a
/// dumb framebuffer (`DisplayScheme`, e.g. the UEFI GOP display on bare metal).
/// wlroots' legacy modeset path needs at least one CRTC, connector and encoder
/// to drive an output; we synthesize them around the framebuffer and scan dumb
/// buffers out via [`DisplayScheme::blit_from`].
///
/// The ids must be **distinct across object types**: libdrm identifies objects
/// (for OBJ_GETPROPERTIES etc.) by id alone, often passing obj_type=ANY, so
/// reusing one id for CRTC/connector/plane makes them indistinguishable.
/// Synthetic CRTC id exposed to userspace for the synthetic output.
pub const SYNTH_CRTC_ID: u32 = 1;
pub const SYNTH_CONNECTOR_ID: u32 = 2;
/// Encoder id exposed to userspace for the synthetic output.
pub const SYNTH_ENCODER_ID: u32 = 3;
/// Primary plane id exposed to userspace for the synthetic output.
pub const SYNTH_PLANE_ID: u32 = 4;

/// First id handed to a framebuffer or a KMS property blob (`ADDFB*`,
/// `CREATEPROPBLOB`, and the kernel-owned current-mode blob), from one
/// counter: Linux numbers every mode object out of a single idr, so no fb
/// shares a number with a CRTC, a plane, a property or a blob. libdrm
/// identifies a blob by id alone, and so does this tree's `GETPROPBLOB`,
/// which consults the blob store and then the reserved EDID range; the two
/// must not overlap. `drm_scheme` asserts that against its own
/// `EDID_BLOB_BASE` at compile time.
pub const BLOB_ID_BASE: u32 = 30_000;

/// One-shot guard so the first scanout logs (every-frame logging would spam).
static SCANOUT_LOGGED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// One-shot latch for the "framebuffer has no backing" scanout warning.
/// One line per boot for a declined tiled present; the compositor retries,
/// and a line per retry would be a console storm.
static SCANOUT_TILED_LOGGED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

static SCANOUT_NULL_LOGGED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
/// One-shot latch for "CE present enabled but every GPU declined the copy".
static CE_NO_TAKER_LOGGED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
/// One-shot latch for the CE staging-buffer allocation failure warning.
/// One-shot: hardware KMS took over the scanout while the pointer was still
/// software-composited, so nothing can draw it. See `repaint_for_cursor`.
static SURFACEFLIP_NO_CURSOR_LOGGED: AtomicBool = AtomicBool::new(false);

static CE_STAGING_ALLOC_FAILED_LOGGED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
/// Staging buffer for the pitch-mismatch CE present: `(vaddr, paddr, size,
/// keepalive VMO)`. The compositor's rows (client pitch) are CPU-repacked into
/// this sysmem buffer at the scanout pitch — cheap cached WB→WB copies — so
/// the flat CE copy's equal-stride requirement is met and the slow CPU→BAR1
/// store path (measured 42 MB/s on real hardware even with a verified-WC
/// mapping) is bypassed entirely. Allocated once at first use.
#[allow(clippy::type_complexity)]
static CE_STAGING: Mutex<Option<(usize, u64, usize, Arc<VmObject>)>> = Mutex::new(None);
/// Full-frame presents completed, for the rate-limited phase-timing klog.
static PRESENT_FRAME_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// The two present counters, so a test can assert that a damage-clipped present
/// is counted at all -- which is the whole of this change, and which no test can
/// see from the klog.
#[cfg(test)]
pub(crate) fn present_report_counts_for_test() -> (u64, u64) {
    (
        PRESENT_FRAME_COUNT.load(Ordering::Relaxed),
        PRESENT_RECT_COUNT.load(Ordering::Relaxed),
    )
}

/// A byte count and its unit for the present's cost line: bytes below a KiB,
/// whole KiB above it.
///
/// Truncating dividing by 1024 unconditionally was worse than imprecise, it was
/// blind exactly where the line is needed: a caret box or a cursor patch reads a
/// few hundred bytes, so the report read `0KiB flushed for 0KiB read` -- two
/// zeros, for the small high-frequency updates the damage path exists to serve.
/// The ratio between the two numbers IS the finding, and a ratio of zeros has
/// none. Rounding up instead would have kept both numbers at `1KiB` and lost the
/// ratio the other way.
fn cost_scaled(bytes: usize) -> (usize, &'static str) {
    if bytes < 1024 {
        (bytes, "B")
    } else {
        (bytes / 1024, "KiB")
    }
}

/// How often each kind of present gets a line. A full frame is rare enough to
/// report often; a damage box is not.
///
/// The full-frame rhythm is `pub(crate)` because the fence report next door
/// shares it on purpose (`drm_scheme`'s `FENCE_REPORT_EVERY`): the two lines
/// describe the same present, so on the same rhythm they land next to each other
/// in the klog and a reader can pair "waited 0us for 0 fences" with "cpu blit
/// 12000us" without counting frames.
pub(crate) const FULL_FRAME_REPORT_EVERY: u64 = 64;
const RECT_REPORT_EVERY: u64 = 512;

/// Damage-clipped presents completed, counted separately from the full frames
/// and reported far less often.
///
/// Two counters because the two rates are nothing alike. A compositor with
/// damage tracking issues several of these per frame and full frames almost
/// never, so one counter with one divisor either drowns the log or hides the
/// clipped path entirely -- and hiding it is what the old `if rect.is_none()`
/// did. `klog` writes synchronously to the UART, where a line of this length is
/// milliseconds, so the clipped divisor is large enough that the log costs less
/// than the frame it describes.
static PRESENT_RECT_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// CE staging repacks completed, for the rate-limited repack-timing klog.
static CE_REPACK_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Master switch for the per-frame GPU copy-engine present (`ce_present`).
/// Enabled automatically when a GPU finishes bring-up -- a compute GPU at boot
/// (dual RTX: P2P copy into the console GOP FB), or the console GPU itself
/// after the deferred `nvidia.console_gpu` bring-up -- or explicitly via
/// `nvidia.cepresent`. Opt out with `nvidia.nocepresent`. On failure the path
/// auto-wedges and falls back to the CPU blit for the rest of the boot.
static CE_PRESENT_ENABLED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// When set, `present_now_region` / CE present no-op so the console GPU's
/// BAR1 stays quiet during a deferred GSP-RM bring-up (hwcursor path).
static SCANOUT_PAUSED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Whether the CRTC has been turned off by the client: DPMS off, a `SETCRTC`
/// with `fb_id = 0`, or an atomic commit staging `ACTIVE = 0`.
///
/// All three were accepted and ignored, so the panel kept showing the last
/// frame forever while the compositor's own state said the output was off.
/// That is idle blanking, `wlr-output-power-management` and closing a laptop
/// lid, none of which could turn a screen off. Linux disables the pipe:
/// `drm_mode_setcrtc` with a null fb calls `set_config` with `.fb = NULL`, and
/// DPMS off goes through `drm_atomic_helper_connector_dpms`.
static CRTC_BLANKED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Whether the CRTC has a mode set: Linux's `crtc_state->enable`, as opposed
/// to `crtc_state->active`, which is what [`CRTC_BLANKED`] tracks the
/// inverse of. A `SETCRTC` without a mode and an `RMFB` of the scanout
/// framebuffer clear it (`__drm_atomic_helper_set_config` and
/// `atomic_remove_fb` set the mode to NULL and detach the connectors); DPMS
/// off does not (`drm_atomic_helper_connector_dpms` only clears `active`).
/// `GETCRTC`'s `mode_valid`, `GETENCODER`'s `crtc_id` and `GETCONNECTOR`'s
/// `encoder_id` read it. The console's own mode is set at boot, so it starts
/// on.
static CRTC_ENABLED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

/// Nanoseconds-since-boot after which a pause set by [`set_scanout_paused_for`]
/// expires by itself. `0` means "no watchdog" (a plain [`set_scanout_paused`]).
static SCANOUT_PAUSE_DEADLINE_NS: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Set when a present was acknowledged and thrown away because scanout was
/// paused, i.e. when the screen stopped being what `crtc_fb` says it is.
///
/// The drop still records `crtc_fb`, so `GETCRTC` keeps telling the client the
/// truth about what it bound -- but those pixels never reached the panel, and
/// the client was told the flip completed, so it will not draw them again. Two
/// things go wrong from there, and this latch is what both of them read:
///
/// - Nothing puts the newest frame up when the pause lifts, so an idle desktop
///   stays frozen on a frame from before the pause even though scanout is back.
/// - [`repaint_for_cursor`] restores its two ~64x64 windows *from* `crtc_fb`.
///   With the screen a frame behind, a pointer move pastes pieces of a frame
///   nobody has seen onto the one that is still up: garbage in a ring around
///   the cursor, which a flat wallpaper hides and a window shadow does not.
///
/// Cleared by the next present that puts a WHOLE frame up -- a partial one
/// leaves the disagreement everywhere it did not touch.
static SCANOUT_STALE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// How long a deferred console-GPU bring-up may hold scanout paused before the
/// watchdog resumes it anyway. Generous, because a real GSP boot + state-load
/// on cold hardware is tens of seconds and cutting one short would put
/// labwc's BAR1 traffic right back into the SEC2 window this exists to keep
/// quiet. Bounded, because the alternative is a permanently frozen desktop.
pub const SCANOUT_PAUSE_MAX: core::time::Duration = core::time::Duration::from_secs(90);

/// Nanoseconds since boot, saturating rather than wrapping.
///
/// `Duration::as_nanos` is a `u128` and `as u64` on it truncates silently; a
/// truncated deadline is a deadline in the past. Nothing reaches 2^64 ns (584
/// years) on a real boot, but the arithmetic below is the watchdog's, and the
/// watchdog exists for the case where the rest of the bring-up did not hold.
fn timer_now_ns() -> u64 {
    kernel_hal::timer::timer_now()
        .as_nanos()
        .min(u64::MAX as u128) as u64
}

/// Whether a pause is in force, given the two latches and the clock.
///
/// Pure, so each branch is testable without the process-global statics and
/// without a clock: whether a frozen desktop ever recovers is this one line.
///
/// `deadline_ns == 0` is the "no watchdog" sentinel -- a pause that holds until
/// someone lifts it. Which is exactly why [`pause_deadline_ns`] never returns 0.
fn pause_in_force(paused: bool, deadline_ns: u64, now_ns: u64) -> bool {
    paused && (deadline_ns == 0 || now_ns < deadline_ns)
}

/// The deadline [`set_scanout_paused_for`] stores for `max` from `now_ns`.
///
/// Never 0, because 0 means "no watchdog": a deadline that landed there -- a
/// truncated `now + max`, or a genuine zero on a clock that starts at zero --
/// would turn the one call whose entire purpose is to make a permanent freeze
/// impossible into the permanent freeze itself. 1 ns is in the past for every
/// reader, so the pause would lift on its first read instead: cutting a
/// bring-up window short is recoverable, a desktop frozen for good is not.
fn pause_deadline_ns(now_ns: u64, max: core::time::Duration) -> u64 {
    let max_ns = max.as_nanos().min(u64::MAX as u128) as u64;
    now_ns.saturating_add(max_ns).max(1)
}

/// The region a present may actually restrict itself to: the damage box when the
/// panel already carries this framebuffer, and the whole frame otherwise.
///
/// Pure, because which of the two it is decides whether the panel ends up
/// holding one frame or two -- see [`panel_state`] for what the second one looks
/// like on screen.
///
/// `fb_id == 0` is never "the framebuffer the panel carries", even when
/// [`panel_state`] also reads 0: 0 is the absence of one on both sides, and letting
/// the two absences match would honour a damage box against a panel nobody has
/// presented to.
fn rect_for_present(
    rect: Option<(u32, u32, u32, u32)>,
    panel_fb: u32,
    fb_id: u32,
) -> Option<(u32, u32, u32, u32)> {
    match rect {
        None => None,
        Some(_) if fb_id != 0 && panel_fb == fb_id => rect,
        Some(_) => None,
    }
}

/// How many times the promotion above is reported before it goes quiet. Small:
/// a compositor that presents a fresh buffer every frame promotes every frame,
/// and the line is worth having once to say which way round the swapchain is,
/// not sixty times a second.
const MAX_DAMAGE_PROMOTIONS_LOGGED: u32 = 4;
static DAMAGE_PROMOTIONS_LOGGED: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// Whether a present left the WHOLE scanout carrying its framebuffer, so
/// [`SCANOUT_STALE`] may be cleared.
///
/// `None` is a full-frame present by the shape of the call. A damage rect is
/// accepted only when it starts at the origin and reaches the display's last row
/// and column -- a `DIRTYFB` clip covering the whole framebuffer does catch the
/// panel up, and leaving the latch set there costs a redundant full repaint on
/// the next pointer move.
///
/// Deliberately conservative, because the two ways of being wrong do not cost
/// the same: clearing the latch while the panel is NOT caught up brings back the
/// garbage it exists to prevent, and failing to clear it costs one repaint. With
/// no display there is nothing to be caught up with, so the answer is no.
fn present_caught_the_panel_up(
    rect: Option<(u32, u32, u32, u32)>,
    screen: Option<(u32, u32)>,
) -> bool {
    match (rect, screen) {
        (None, _) => true,
        (Some((x, y, w, h)), Some((sw, sh))) => x == 0 && y == 0 && w >= sw && h >= sh,
        (Some(_), None) => false,
    }
}

/// The deadline a plain [`set_scanout_paused`]`(true)` leaves behind: a watchdog
/// still in force is kept, one that has already run out is dropped.
///
/// Keeping it matters because that variant latches until someone lifts it and
/// nobody else will, so silently discarding a live watchdog is the difference
/// between a desktop frozen for 90 seconds and one frozen for good. Dropping an
/// expired one matters for the mirror-image reason: inheriting a deadline in the
/// past would make the call not pause at all.
fn deadline_kept_by_plain_pause(deadline_ns: u64, now_ns: u64) -> u64 {
    if pause_in_force(true, deadline_ns, now_ns) {
        deadline_ns
    } else {
        0
    }
}

/// Turn the CRTC off (paint the panel black and stop repainting it) or back on.
///
/// There is no hardware pipe to disable on the software-KMS path, so "off" is
/// black pixels plus a latch that keeps the kernel's own repaints -- cursor
/// compositing, damage re-scans -- from lighting it back up.
///
/// **Divergence from Linux, on purpose.** With the CRTC off, Linux fails a
/// page flip with EINVAL until the client turns it back on. Here any explicit
/// present un-blanks instead, because this panel is also the only console: a
/// stray or mis-ordered DPMS write must cost one black frame, not a machine
/// with no way to show anything again. Everything that really turns an output
/// off -- wlroots, Xorg's DPMS -- stops presenting when it does, so the blank
/// holds exactly as long as it should.
pub fn set_crtc_blanked(on: bool) {
    #[cfg(test)]
    test_globals::assert_held("drm::CRTC_BLANKED");
    if CRTC_BLANKED.swap(on, Ordering::SeqCst) == on {
        return;
    }
    if on {
        // `drm_crtc_vblank_off` wakes `vblank->queue`: every blocking
        // `WAIT_VBLANK` parked on this pipe ends now, with the count there
        // is, instead of sleeping on to its cap on a pipe that is off.
        wake_crtc_off_queue();
        // And it sends every event still waiting for a vblank of this
        // pipe, now, with the count there is: a pipe that is off has no
        // vblank to wait for.
        send_pending_vblank_events_on_off();
        quiet_window::crtc_went_off();
        // Black pixels are not a framebuffer's pixels. Without this the present
        // that un-blanks honours its damage box and leaves a black screen with
        // one rectangle of desktop in it. See [`panel_state`].
        set_panel_fb(0);
        // Nor is the pointer covering anything any more: this just painted over
        // whatever it was. Un-blanking normally puts a whole frame up before the
        // pointer moves again, but it does not have to -- a DPMS write on its own
        // un-blanks -- and restoring the save then would put one rectangle of the
        // old desktop on a black screen. See [`CursorUnder`].
        forget_cursor_under();
        kernel_hal::klog_info!("[drm] CRTC off: panel blanked");
    } else {
        quiet_window::crtc_came_on();
        kernel_hal::klog_info!("[drm] CRTC on");
    }
}

/// Whether the CRTC is currently off. Drives `GETCRTC`'s readback and the
/// DPMS property, and gates the kernel's own repaints.
pub fn crtc_blanked() -> bool {
    CRTC_BLANKED.load(Ordering::SeqCst)
}

/// `vblank->queue`: the wakers of the blocking `WAIT_VBLANK` sleeps parked
/// on this pipe (`DrmDev::wait_vblank_sleep_capped`), which the CRTC going
/// off wakes, as `drm_crtc_vblank_off` does.
static CRTC_OFF_QUEUE: Mutex<Vec<core::task::Waker>> = Mutex::new(Vec::new());

/// Park `waker` until the CRTC goes off. One entry per task: a sleep that
/// is polled again does not queue twice.
pub fn crtc_off_queue_add(waker: &core::task::Waker) {
    let mut queue = CRTC_OFF_QUEUE.lock();
    if !queue.iter().any(|w| w.will_wake(waker)) {
        queue.push(waker.clone());
    }
}

/// A sleep that ended on its own (its vblank came, or its cap) leaves the
/// queue, or the queue would grow by one waker per wait between two blanks.
pub fn crtc_off_queue_remove(waker: &core::task::Waker) {
    CRTC_OFF_QUEUE.lock().retain(|w| !w.will_wake(waker));
}

fn wake_crtc_off_queue() {
    // Taken out before waking: a woken sleep may queue itself again.
    let woken = core::mem::take(&mut *CRTC_OFF_QUEUE.lock());
    for waker in woken {
        waker.wake();
    }
}

/// Set or clear the CRTC's mode (see [`CRTC_ENABLED`]). A present turns it
/// on along with the un-blank, for the same reason: the frame is on the
/// panel, so the pipe is what shows it.
pub fn set_crtc_enabled(on: bool) {
    #[cfg(test)]
    test_globals::assert_held("drm::CRTC_ENABLED");
    CRTC_ENABLED.store(on, Ordering::SeqCst);
}

/// Whether the CRTC has a mode set: `GETCRTC` answers `mode_valid = 0`, and
/// the encoder and connector report no CRTC and no encoder, while it has
/// none, the way `drm_mode_getcrtc`, `drm_mode_getencoder` and
/// `drm_mode_getconnector` read the state of a pipe that was disabled.
pub fn crtc_enabled() -> bool {
    CRTC_ENABLED.load(Ordering::SeqCst)
}

/// Enable/disable the per-frame CE-offloaded present. Set at boot from the
/// cmdline flags, and again after a deferred console-GPU bring-up, which can
/// make a GPU able to present that was not able to when boot decided.
pub fn set_ce_present_enabled(on: bool) {
    #[cfg(test)]
    test_globals::assert_held("drm::CE_PRESENT_ENABLED");
    CE_PRESENT_ENABLED.store(on, Ordering::Relaxed);
}

/// Whether the CE present path is currently on, so the deferred bring-up can
/// tell "boot already enabled this" from "boot found nothing ready".
pub fn ce_present_enabled() -> bool {
    CE_PRESENT_ENABLED.load(Ordering::Relaxed)
}

/// Set once at boot: is a deferred console-GPU bring-up actually going to run?
///
/// `/proc/gpuready` answers for the card that scans out the console, and that
/// card only ever becomes usable because the deferred task brings it up. When
/// the task is not scheduled -- a single-GPU box without `nvidia.console_gpu`,
/// or any box booted with `nvidia.noconsole_gpu` -- the honest answer is
/// `none` ("nothing to wait for"), not `waiting` forever. Saying `waiting`
/// there cost every such boot the init-side timeout before the session
/// started, waiting on something nobody had scheduled.
static CONSOLE_BRINGUP_EXPECTED: AtomicBool = AtomicBool::new(false);

/// Someone has read `/proc/gpuready`. See [`gpu_ready_was_read`].
static GPU_READY_WAS_READ: AtomicBool = AtomicBool::new(false);

/// Declare that the deferred console-GPU bring-up is scheduled for this boot.
///
/// This has to run BEFORE init(1) is spawned, and the warning below is how a
/// boot says it did not. `/proc/gpuready` answers `none` -- which a waiter
/// must read as "start now", never as "not yet" -- until this has been called,
/// so a kernel that decides its GPU policy after spawning userspace hands
/// init(1) the wrong answer to the one question it asks. On real hardware that
/// cost a whole session: init read `none` 0.2 s before the kernel got here,
/// started the compositor, NVK asked a card whose RM was still cold, got
/// ENODEV, and wlroots fell back to pixman for good -- 3 s before that same
/// card finished coming up. The order is not visible from either side alone,
/// which is why it is checked here rather than left to a comment.
pub fn set_console_bringup_expected(on: bool) {
    #[cfg(test)]
    test_globals::assert_held("drm::CONSOLE_BRINGUP_EXPECTED");
    if bringup_declared_too_late(on, gpu_ready_was_read()) {
        kernel_hal::klog_warn!(
            "[drm] /proc/gpuready was read BEFORE the console-GPU bring-up was declared: \
             userspace has already been told `none` (\"start now\") and a GPU session \
             started without waiting. Declare the bring-up before init(1) is spawned."
        );
    }
    CONSOLE_BRINGUP_EXPECTED.store(on, Ordering::Relaxed);
}

/// Is this declaration arriving after userspace already asked?
///
/// Its own function because the answer is the whole of the check and the
/// caller only turns it into a klog line, which no test can read. `on` is
/// false on a box that schedules no bring-up: there `/proc/gpuready` answers
/// `none` for the whole boot, which is the truth whenever it is read, so a
/// read before the declaration is not late.
pub(crate) fn bringup_declared_too_late(on: bool, already_read: bool) -> bool {
    on && already_read
}

/// Whether anything is going to bring the console GPU up this boot.
pub fn console_bringup_expected() -> bool {
    CONSOLE_BRINGUP_EXPECTED.load(Ordering::Relaxed)
}

/// Record that userspace asked whether the console GPU is usable yet.
pub fn note_gpu_ready_read() {
    GPU_READY_WAS_READ.store(true, Ordering::Relaxed);
}

/// Has userspace asked whether the console GPU is usable yet?
///
/// The deferred bring-up waits for the compositor to claim the VT
/// (`KD_GRAPHICS`) before it parks scanout, so it never runs while the boot is
/// still painting progress. Once init holds the compositor back until
/// `/proc/gpuready` says the card is usable, those two waits point at each
/// other: the compositor cannot present until the card is up, and the card is
/// not brought up until the compositor presents. Both only ended on their
/// timeouts -- 25 s of black screen, and then pixman anyway.
///
/// A read of `/proc/gpuready` breaks it, and is the better signal of the two:
/// it means init has got as far as starting a GPU session, which is exactly
/// the "boot progress is over" that the `KD_GRAPHICS` wait was approximating.
pub fn gpu_ready_was_read() -> bool {
    GPU_READY_WAS_READ.load(Ordering::Relaxed)
}

/// A GPU client is parked inside an ioctl waiting for the console GPU.
/// See [`cold_client_waiting`].
static COLD_CLIENT_WAITING: AtomicBool = AtomicBool::new(false);

/// The deferred console-GPU bring-up has finished, whatever it achieved.
static CONSOLE_BRINGUP_DONE: AtomicBool = AtomicBool::new(false);

/// Record that a GPU client is blocked waiting for the console GPU to attach.
pub fn note_cold_client_waiting() {
    COLD_CLIENT_WAITING.store(true, Ordering::Relaxed);
}

/// Is a GPU client blocked waiting for the console GPU?
///
/// The third and strongest of the deferred bring-up's "boot progress is over"
/// signals, after `KD_GRAPHICS` and [`gpu_ready_was_read`], and the only one
/// that cannot be wrong: a client asking this card for memory is not a guess
/// about whether the session has started, it is the session stopped dead
/// waiting for us. It also cancels the courtesy sleep that follows
/// `KD_GRAPHICS` -- that sleep exists to let the compositor finish its first
/// frames before scanout is parked, and a compositor blocked in `GEM_NEW` has
/// no frames to finish.
pub fn cold_client_waiting() -> bool {
    COLD_CLIENT_WAITING.load(Ordering::Relaxed)
}

/// The deferred bring-up is over (attached or not): nothing is coming, so
/// stop holding ioctls for it.
pub fn note_console_bringup_done() {
    CONSOLE_BRINGUP_DONE.store(true, Ordering::Relaxed);
}

/// Is a console-GPU bring-up still ahead of us? Scheduled this boot and not
/// yet finished. Separate from [`console_bringup_expected`], which is latched
/// once at boot and never cleared: a client must wait for a bring-up that is
/// still coming, and must NOT wait for one that has already run and failed --
/// there the card answers `rm=no` for the rest of the boot and every ioctl
/// would pay the whole timeout.
pub fn console_bringup_unfinished() -> bool {
    bringup_still_coming(
        console_bringup_expected(),
        CONSOLE_BRINGUP_DONE.load(Ordering::Relaxed),
    )
}

/// [`console_bringup_unfinished`]'s decision, split out so it can be tested
/// without the two boot-wide latches it reads -- a test that drove those
/// would race every other test in this crate for them.
pub(crate) fn bringup_still_coming(expected: bool, done: bool) -> bool {
    expected && !done
}

/// Put the console bring-up latches back as a boot that has not run it yet
/// has them: not done, no client parked. Under [`test_globals::lock`], like
/// [`set_console_bringup_expected`]: the latches are boot-wide, and a test
/// that drives them owns them only while it holds the lock.
#[cfg(test)]
pub(crate) fn reset_console_bringup_for_test() {
    test_globals::assert_held("drm::CONSOLE_BRINGUP_DONE");
    CONSOLE_BRINGUP_DONE.store(false, Ordering::Relaxed);
    COLD_CLIENT_WAITING.store(false, Ordering::Relaxed);
}

/// Pause/resume software+CE scanout. Used by deferred console-GPU GSP bring-up
/// so labwc's frame loop does not write BAR1 during SEC2 STARTCPU.
///
/// Prefer [`set_scanout_paused_for`] when what follows the pause is a call into
/// the hardware that can fail to return: this variant latches until someone
/// calls it again with `false`, and nobody else will. For the same reason a
/// watchdog already running is NOT cancelled here -- see
/// [`deadline_kept_by_plain_pause`].
///
/// Resuming re-presents the framebuffer the CRTC is bound to, because every
/// present taken during the pause was acknowledged and dropped: see
/// [`SCANOUT_STALE`].
pub fn set_scanout_paused(on: bool) {
    #[cfg(test)]
    test_globals::assert_held("drm::SCANOUT_PAUSED");
    if !on {
        SCANOUT_PAUSED.store(false, Ordering::SeqCst);
        SCANOUT_PAUSE_DEADLINE_NS.store(0, Ordering::SeqCst);
        kernel_hal::klog_info!("[drm] scanout RESUMED");
        quiet_window::pause_lifted();
        repaint_if_scanout_stale();
        return;
    }
    // Deadline first: a reader that saw `paused` alongside the previous,
    // already-expired deadline would expire this pause on its first read.
    let deadline = SCANOUT_PAUSE_DEADLINE_NS.load(Ordering::SeqCst);
    SCANOUT_PAUSE_DEADLINE_NS.store(
        deadline_kept_by_plain_pause(deadline, timer_now_ns()),
        Ordering::SeqCst,
    );
    SCANOUT_PAUSED.store(true, Ordering::SeqCst);
    quiet_window::pause_began();
    kernel_hal::klog_info!("[drm] scanout PAUSED (console GSP bring-up window)");
}

/// Pause scanout with a watchdog: the pause lifts by itself after `max`, even
/// if the code that set it never runs again.
///
/// The caller of the deferred console bring-up parks scanout around
/// `bringup_step14`, which drives the SEC2 STARTCPU path -- the one known way
/// this hardware wedges. A wedge (or a panic) there never reaches the matching
/// `set_scanout_paused(false)`, and a latched pause is not a quiet
/// degradation: `present_now_region` keeps *acknowledging* every flip while
/// touching nothing, so the compositor runs happily and the screen is frozen
/// forever. Expiring on a clock read, rather than from a second task, is what
/// makes the recovery independent of any thread surviving.
pub fn set_scanout_paused_for(max: core::time::Duration) {
    SCANOUT_PAUSE_DEADLINE_NS.store(pause_deadline_ns(timer_now_ns(), max), Ordering::SeqCst);
    SCANOUT_PAUSED.store(true, Ordering::SeqCst);
    quiet_window::pause_began();
    kernel_hal::klog_info!(
        "[drm] scanout PAUSED (console GSP bring-up window, watchdog {}s)",
        max.as_secs()
    );
}

/// Whether scanout is currently paused, expiring a watchdogged pause whose
/// deadline has passed. Every reader goes through here so the expiry happens
/// on the frame that needs the answer.
///
/// The expiry does not repaint: everything that asks is itself in a draw path
/// (a present about to run, a driver flip that just ran, or a cursor move), and
/// [`SCANOUT_STALE`] is what makes the first of those put a whole frame up.
pub fn scanout_paused() -> bool {
    let paused = SCANOUT_PAUSED.load(Ordering::SeqCst);
    let deadline = SCANOUT_PAUSE_DEADLINE_NS.load(Ordering::SeqCst);
    if pause_in_force(paused, deadline, timer_now_ns()) {
        return true;
    }
    if !paused {
        return false;
    }
    // Deadline passed: resume, once. Cancel only the deadline we just judged
    // expired -- a `set_scanout_paused_for` that landed between the load above
    // and here has opened a fresh window, and cancelling *that* one would put
    // back the permanent freeze this whole path exists to prevent.
    //
    // No sequential test can tell this from a blind `store(0)`: the difference
    // needs two CPUs, one expiring while the other arms. It is left as a
    // compare-exchange because the cost is one instruction and the failure it
    // rules out is the one this function exists to prevent.
    if SCANOUT_PAUSE_DEADLINE_NS
        .compare_exchange(deadline, 0, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return SCANOUT_PAUSED.load(Ordering::SeqCst);
    }
    if SCANOUT_PAUSED.swap(false, Ordering::SeqCst) {
        kernel_hal::klog_warn!(
            "[drm] scanout watchdog: la ventana de bring-up de la GPU de consola expiro sin \
             reanudar (bring-up colgado o abortado) -- se reanuda el scanout para no dejar \
             el escritorio congelado"
        );
        // The same debt the explicit resume pays: a CRTC turned off inside
        // the window is owed its black. Without it the wedge this watchdog
        // exists for -- a bring-up that never reaches
        // `set_scanout_paused(false)` -- left the last frame lit for good on
        // a CRTC the client had turned off (DPMS off, a screen lock). Only
        // the black: a frame owed back is still put up by the next draw path
        // through [`SCANOUT_STALE`], as the doc above says.
        quiet_window::pause_lifted();
    }
    false
}

/// Whether a pause has left the panel behind `crtc_fb`, for the tests in
/// `drm_scheme` that drive this through the ioctls rather than the latch.
/// Pretend the compositor claimed a VT other than the foreground one, so the
/// VT-gated present drop is reachable from a host test.
///
/// It is not reachable otherwise: `kernel_hal`'s `graphic` feature is off in the
/// host build, so `active_vt()` is the constant 0 and `switch_vt` does nothing --
/// the one branch that decides whether a desktop can be suppressed would have no
/// test at all.
#[cfg(test)]
pub(crate) fn set_graphics_vt_for_test(vt: Option<usize>) {
    #[cfg(test)]
    test_globals::assert_held("drm::GRAPHICS_VT");
    DRM_STATE.lock().graphics_vt = vt;
}

#[cfg(test)]
pub(crate) fn scanout_is_stale_for_test() -> bool {
    SCANOUT_STALE.load(Ordering::SeqCst)
}

/// Put the framebuffer the CRTC is bound to back on the panel, if a pause
/// dropped a present and nothing has put a whole frame up since.
///
/// The compositor will not do it: it was told every one of those flips
/// completed. Without this an idle desktop stays on a pre-pause frame after the
/// bring-up window closes, and the next pointer move paints patches of the
/// unseen frame into it.
fn repaint_if_scanout_stale() {
    if !SCANOUT_STALE.load(Ordering::SeqCst) {
        return;
    }
    // A client that turned the CRTC off during the pause meant it: presenting
    // here would light the panel behind its back. Leave the latch set so the
    // present that un-blanks is the one that also fixes the frame.
    if crtc_blanked() {
        return;
    }
    let fb_id = DRM_STATE.lock().crtc_fb.panel();
    if fb_id == 0 {
        // Nothing was ever bound, so there is no stale frame to replace.
        SCANOUT_STALE.store(false, Ordering::SeqCst);
        return;
    }
    // Clears the latch itself, on the whole-frame present below succeeding.
    let _ = present_now_region(fb_id, SYNTH_CRTC_ID, None);
}

/// Master switch for the atomic-modesetting uAPI (`DRM_CLIENT_CAP_ATOMIC` +
/// `DRM_IOCTL_MODE_ATOMIC`). OFF by default: the legacy-KMS path is the one
/// proven on real hardware, so — like nouveau, which shipped its atomic
/// support behind `nouveau.atomic=1` — the atomic path is strictly opt-in via
/// the `drm.atomic` kernel cmdline flag (see zCore/src/main.rs) until it has
/// equivalent mileage. With the flag off, `SET_CLIENT_CAP(ATOMIC)` is refused
/// with `EOPNOTSUPP` exactly like a Linux driver without `DRIVER_ATOMIC`, and
/// compositors fall back to legacy KMS.
static ATOMIC_ENABLED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Enable the atomic uAPI (set once at boot from the `drm.atomic` flag).
pub fn set_atomic_enabled(on: bool) {
    #[cfg(test)]
    test_globals::assert_held("drm::ATOMIC_ENABLED");
    ATOMIC_ENABLED.store(on, Ordering::Relaxed);
}

/// Whether the atomic uAPI is enabled for this boot.
pub fn atomic_enabled() -> bool {
    ATOMIC_ENABLED.load(Ordering::Relaxed)
}

/// Whether a legacy present waits for the GPU to finish writing the buffer it
/// is about to scan out. ON by default; the `drm.flip_fence=off` cmdline turns
/// it off (see zCore/src/main.rs).
///
/// A default of ON is the whole point: the atomic path has waited on
/// `IN_FENCE_FD` since it was written, and the legacy path -- the one this
/// kernel actually runs, because `drm.atomic` is opt-in -- waited for nothing
/// at all, so a frame could be scanned out while the GPU was still drawing it.
/// The hatch is there because the wait is bounded by a clock and reads a fence
/// the driver supplies: if it ever misbehaves on real hardware, a boot without
/// it goes straight back to the old behaviour with no rebuild.
static FLIP_FENCE_ENABLED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(true);

/// Turn the pre-present fence wait off (or back on) for this boot.
pub fn set_flip_fence_enabled(on: bool) {
    #[cfg(test)]
    test_globals::assert_held("drm::FLIP_FENCE_ENABLED");
    FLIP_FENCE_ENABLED.store(on, Ordering::Relaxed);
}

/// Whether a legacy present should wait for the scanout buffer's render fence.
pub fn flip_fence_enabled() -> bool {
    FLIP_FENCE_ENABLED.load(Ordering::Relaxed)
}

/// Whether every present reads the pixels it just put on screen a second time
/// and reports the ones that changed under it (`drm.present_probe` on the
/// cmdline). OFF by default, and not something to leave on: it re-reads a
/// quarter of the damage box per frame.
///
/// It answers one question and nothing else: **were the pixels already wrong
/// when the kernel got them?** Everything between the client's buffer and the
/// panel has been walked and tested -- the damage-box blit on both store paths,
/// the cursor patch's geometry, the cache invalidate, the scanout pause -- and
/// none of it can invent a pixel. What no test here can see is a compositor
/// that is still writing the buffer while the kernel reads it: llvmpipe and
/// pixman rasterise on worker threads, and a present that arrives before they
/// have drained scans out a frame that is complete in some tiles and not in
/// others. On screen that is a band or a comb of stale pixels, visible only
/// where the frame actually changed -- so a flat wallpaper hides it and a
/// freshly blended window shadow does not.
///
/// The probe catches exactly that: checksum the window, blit it, invalidate and
/// checksum it again. The two reads bracket the blit, so a mismatch means
/// somebody else wrote those pixels while the kernel was copying them, and a
/// run of frames with no mismatch means the buffer was settled and the defect
/// is somewhere the kernel can be held responsible for.
static PRESENT_PROBE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Whether the software pointer takes the scene it is drawn over from the
/// CLIENT's framebuffer instead of from the panel (`drm.cursor_from_client` on
/// the cmdline). OFF by default, and the black rectangles come back with it on.
///
/// This is an escape hatch for a cost that cannot be measured from here, and not
/// a choice worth making. Reading the panel is the fix -- see [`CursorUnder`] --
/// and it puts one read of a ~64x64 window of the display aperture on the pointer
/// path, where there was none before. Writes to that aperture run at about
/// 42 MB/s on Moebius's RTX 2060 Supers; reads of it have never been measured,
/// there is no aperture in QEMU to measure them in, and an aperture read can be
/// several times slower than a write. If that shows up as a pointer that drags,
/// this puts the old path back so the machine is usable while a better source for
/// the scene is found.
static CURSOR_FROM_CLIENT: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Make the software pointer read the client's framebuffer again, black
/// rectangles and all. See [`CURSOR_FROM_CLIENT`].
pub fn set_cursor_from_client(on: bool) {
    #[cfg(test)]
    test_globals::assert_held("drm::CURSOR_FROM_CLIENT");
    CURSOR_FROM_CLIENT.store(on, Ordering::Relaxed);
}

/// Whether the pointer is reading the client's framebuffer for this boot.
pub fn cursor_from_client() -> bool {
    CURSOR_FROM_CLIENT.load(Ordering::Relaxed)
}

/// Turn the present probe on (or back off) for this boot.
pub fn set_present_probe_enabled(on: bool) {
    #[cfg(test)]
    test_globals::assert_held("drm::PRESENT_PROBE_ENABLED");
    PRESENT_PROBE.store(on, Ordering::Relaxed);
}

/// Whether the present probe is armed for this boot.
pub fn present_probe_enabled() -> bool {
    PRESENT_PROBE.load(Ordering::Relaxed)
}

/// Whether a present that finds the source still moving under it **repairs**
/// the bands that moved, instead of only reporting them. ON by default; the
/// `drm.present_repair=off` cmdline turns it off.
///
/// The defect it answers is measured, not guessed: with the compositor on
/// wlroots' GLES2 renderer over Mesa's software rasteriser, the probe fires on
/// essentially every frame, and with the pixman renderer -- same kernel, same
/// present, same flip -- it never fires once and the screen is clean.
/// `glFlush` hands llvmpipe's scene to its worker threads and returns without
/// waiting, and there is nothing for the compositor to wait on either: this
/// kernel answers `DRM_CAP_SYNCOBJ_TIMELINE` with 0, and a software renderer
/// has no GPU fence to export. So the buffer the kernel is handed is a frame
/// whose tiles are still arriving. On screen that is the "basura" in freshly
/// opened menus (noise over the surface, smears at the edges).
///
/// What the kernel can do about it is narrow but real. It cannot make the frame
/// whole -- a present that raced is a mix of two frames whatever we do, and only
/// explicit synchronisation upstream fixes that. What it can do is not *leave*
/// the stale tiles on the panel: the bands that moved under the copy are exactly
/// the bands whose pixels on screen are older than the buffer they came from, and
/// copying those again picks up what has since arrived. Bounded by
/// [`MAX_REPAIR_ROUNDS`], because a compositor that never stops writing must not
/// turn one present into an unbounded loop.
///
/// Default ON because `renderer=auto` still lands non-NVIDIA boxes (QEMU
/// virtio-gpu, VirtualBox SVGA) on the GLES2/llvmpipe stack, and there is no
/// fence path that can wait those workers out. Pixman sessions pay only the
/// two settled checksums (the repair loop never runs). Opt out with
/// `drm.present_repair=off` if the checksum cost shows up on a tight frame budget.
static PRESENT_REPAIR: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

/// Whether this scanout advertises DRM format modifiers
/// (`DRM_CAP_ADDFB2_MODIFIERS`, the plane's `IN_FORMATS`) and accepts an
/// `ADDFB2` that carries `DRM_MODE_FB_MODIFIERS`.
///
/// **OFF by default, and deliberately so.** Advertising modifiers is a
/// promise about what the present path can put on the panel, and the present
/// here is a LINEAR copy: the moment the cap reads 1, wlroots negotiates a
/// block-linear swapchain with NVK, and a block-linear surface copied as if
/// it were pitched is the desktop full of garbage this tree has already spent
/// a month closing. The copy engine can do the swizzle in hardware
/// (`LAUNCH_DMA SRC_MEMORY_LAYOUT=_BLOCKLINEAR` with `SET_SRC_BLOCK_SIZE`),
/// but until that path exists a block-linear framebuffer is declined at the
/// flip, which is how a DRM driver says "not scanout-able" and what makes a
/// compositor fall back to linear by itself.
///
/// Turn it on for a boot with `drm.scanout_modifiers` to exercise the
/// negotiation. A driver that scans block-linear out as it is (nvkms, with
/// `nvidia.nvkms` and `nvidia.gem_vram`) turns it on by itself.
static SCANOUT_MODIFIERS: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Turn modifier advertising on (or back off) for this boot.
pub fn set_scanout_modifiers_enabled(on: bool) {
    #[cfg(test)]
    test_globals::assert_held("drm::SCANOUT_MODIFIERS_ENABLED");
    SCANOUT_MODIFIERS.store(on, Ordering::Relaxed);
}

/// Whether modifier advertising is armed for this boot.
pub fn scanout_modifiers_enabled() -> bool {
    SCANOUT_MODIFIERS.load(Ordering::Relaxed)
        || get_display_driver().is_some_and(|d| d.scans_out_block_linear())
}

/// The memory layout of a framebuffer's pixels, as its `ADDFB2` modifier
/// asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanoutLayout {
    /// `DRM_FORMAT_MOD_LINEAR`: `pitch` bytes per row, which is what the
    /// present blit reads. Also what every framebuffer created without
    /// `DRM_MODE_FB_MODIFIERS` is.
    Linear,
    /// `DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D`: 64-byte by 8-row GOBs stacked
    /// `1 << log2_gobs_per_block_y` high into blocks, blocks laid out left to
    /// right then top to bottom.
    ///
    /// Two things differ from `Linear`: the pitch, in bytes as for every DRM
    /// framebuffer, is a whole number of 64-byte GOBs (nvkms turns it into
    /// GOBs itself, `nvkms-kapi.c` `pitch >> 6`), and the allocation is
    /// padded up to a whole number of blocks vertically. [`block_linear_size`] is the one place that arithmetic
    /// lives.
    BlockLinear {
        /// `h`, bits 3:0 of the modifier; `SET_SRC_BLOCK_SIZE_HEIGHT` takes
        /// it verbatim.
        log2_gobs_per_block_y: u8,
        /// `k`, bits 19:12, canonicalized.
        page_kind: u8,
    },
}

/// A GOB is 64 bytes wide and 8 rows tall on every GPU this driver claims
/// (`NVKMS_BLOCK_LINEAR_GOB_WIDTH` / `_GOB_HEIGHT`).
pub const GOB_WIDTH_BYTES: u64 = 64;
/// ditto.
pub const GOB_HEIGHT_ROWS: u64 = 8;

/// The bytes a block-linear surface of this pitch and height occupies.
///
/// `pitch` is the `ADDFB2` pitch, in BYTES as for any DRM framebuffer, and a
/// whole number of 64-byte GOBs (`nvkms-kapi.c`'s `GetSurfaceParams` refuses
/// any other: "Invalid block-linear pitch alignment"). The height is rounded
/// UP to a whole block, because the hardware addresses the padding rows and a
/// size computed from the unpadded height would let a present read past the
/// buffer on the last block row.
pub fn block_linear_size(pitch: u32, height: u32, log2_gobs_per_block_y: u8) -> Option<usize> {
    if u64::from(pitch) % GOB_WIDTH_BYTES != 0 {
        return None;
    }
    let block_rows = GOB_HEIGHT_ROWS.checked_shl(log2_gobs_per_block_y as u32)?;
    let padded = (height as u64)
        .checked_add(block_rows - 1)?
        .checked_div(block_rows)?
        .checked_mul(block_rows)?;
    usize::try_from((pitch as u64).checked_mul(padded)?).ok()
}

/// Turn the present repair pass on (or back off) for this boot.
pub fn set_present_repair_enabled(on: bool) {
    #[cfg(test)]
    test_globals::assert_held("drm::PRESENT_REPAIR_ENABLED");
    PRESENT_REPAIR.store(on, Ordering::Relaxed);
}

/// Whether the present repair pass is armed for this boot.
pub fn present_repair_enabled() -> bool {
    PRESENT_REPAIR.load(Ordering::Relaxed)
}

/// Whether a present may leave a band of rows alone because the panel already
/// holds exactly those pixels (`drm.present_skip` on the cmdline). OFF by
/// default.
///
/// The cost this answers is measured: on real NVIDIA hardware CPU stores into
/// the console GPU's BAR1 serve at about 42 MB/s even through a verified
/// write-combining mapping, so a 1920x1080 frame costs ~99 ms and the desktop
/// runs at 7-11 FPS -- and labwc never sends a damage box (1600 presents, not
/// one `DIRTYFB`), so every frame pays for the whole screen. Under QEMU the same
/// full frame costs 2.6-15 ms.
///
/// What almost never changes between two of those frames is most of the screen.
/// A compositor re-renders its whole scene into an alternating buffer, but the
/// PIXELS are the previous frame's nearly everywhere: a blinking terminal cursor
/// or a clock changes a few rows. So the present hashes each band of
/// [`SKIP_BAND_ROWS`] rows, compares it with the hash of what it last put on the
/// panel for that band, and copies only the bands that differ. The read is from
/// cached RAM, which the same measurement puts orders of magnitude above the
/// write it avoids.
///
/// Correctness rests on one invariant: a band's stored hash means "the panel
/// holds these pixels in these rows". Everything that writes the panel WITHOUT
/// going through this path has to forget what it wrote over --
/// [`panel_bands_reset`] for a blank, a console VT or a present that took
/// another route, and [`panel_bands_dirty_rows`] for the cursor, which is
/// composited on top of the frame and would otherwise leave its previous
/// position behind in a band nobody re-copies.
static PRESENT_SKIP: AtomicBool = AtomicBool::new(false);

/// Turn the unchanged-band skip on (or back off) for this boot.
pub fn set_present_skip_enabled(on: bool) {
    #[cfg(test)]
    test_globals::assert_held("drm::PRESENT_SKIP_ENABLED");
    PRESENT_SKIP.store(on, Ordering::Relaxed);
    // The state describes what the panel holds, and nothing was tracking it
    // while the switch was off, so an arming boot starts from "nothing known".
    panel_bands_reset();
}

/// Whether the unchanged-band skip is armed for this boot.
pub fn present_skip_enabled() -> bool {
    PRESENT_SKIP.load(Ordering::Relaxed)
}

/// Rows in one band of the skip decision.
///
/// 16 rows is ~128 KiB at 1920 pixels: small enough that re-reading a band after
/// deciding to copy it is served from cache rather than from RAM, and small
/// enough that the cursor -- which dirties every band it covers -- costs 16 rows
/// instead of the 128 a blit band would. Not smaller, because each run of dirty
/// bands becomes one `blit_from`, and a short run wastes the non-temporal store
/// path's stride.
const SKIP_BAND_ROWS: u32 = 16;

/// Bands the panel state can describe: 4352 rows, which covers every mode this
/// kernel drives. A frame taller than that simply does not take the skip.
const MAX_SKIP_BANDS: usize = 272;

/// What the panel holds, one band hash per band of [`SKIP_BAND_ROWS`] rows,
/// encoded by [`known_hash`] so that `0` means "unknown" and nothing else does.
///
/// Unknown is the state after a reset, and after anything that is not this path
/// wrote over the band. It has to be a value no real hash can take, or a band
/// whose pixels happened to hash to the sentinel would be skipped on the very
/// first present after a reset -- when the panel does NOT hold them.
///
/// Lock-free on purpose. The alternative was a `Mutex` held across the hashing
/// of a whole frame -- milliseconds -- which any CPU invalidating a cursor band
/// would spin on.
static PANEL_BAND_HASH: [AtomicU64; MAX_SKIP_BANDS] = [const { AtomicU64::new(0) }; MAX_SKIP_BANDS];

/// The geometry the hashes describe, packed as four `u16`s (`x`, `y`, `w`, `h`),
/// or `0` for "none". A present whose geometry differs starts over: the bands
/// would otherwise be compared against hashes of different pixels.
static PANEL_BAND_GEOM: AtomicU64 = AtomicU64::new(0);

/// The source stride the hashes were taken at, or `0` for none. Separate from
/// the geometry because a stride is not bounded by the panel's 16 bits.
static PANEL_BAND_STRIDE: AtomicU64 = AtomicU64::new(0);

/// A band hash as it is stored: the top bit set, so no stored value is ever the
/// `0` that [`PANEL_BAND_HASH`] uses for "unknown".
///
/// The cost is one bit of the hash -- two bands whose hashes differ only in bit
/// 63 compare equal, which doubles a collision probability of 2^-64 -- and the
/// gain is that "nothing is known about this band" is not a number the hash can
/// produce. A sentinel that a real hash can hit is a stale band on screen.
fn known_hash(h: u64) -> u64 {
    h | 1 << 63
}

/// `(x, y, w, h)` packed into one `u64`, or `None` when any of them does not fit
/// in 16 bits -- in which case the skip is simply not taken.
///
/// `w` and `h` are never 0 on a present that reaches here, so a packed value is
/// never 0 and the `0` sentinel of [`PANEL_BAND_GEOM`] cannot collide with a
/// real geometry.
fn pack_panel_geom(x: u32, y: u32, w: u32, h: u32) -> Option<u64> {
    let (x, y, w, h) = (
        u16::try_from(x).ok()?,
        u16::try_from(y).ok()?,
        u16::try_from(w).ok()?,
        u16::try_from(h).ok()?,
    );
    if w == 0 || h == 0 {
        return None;
    }
    Some((x as u64) << 48 | (y as u64) << 32 | (w as u64) << 16 | h as u64)
}

/// Forget everything about what the panel holds.
fn panel_bands_reset() {
    PANEL_BAND_GEOM.store(0, Ordering::Relaxed);
    PANEL_BAND_STRIDE.store(0, Ordering::Relaxed);
    for h in PANEL_BAND_HASH.iter() {
        h.store(0, Ordering::Relaxed);
    }
}

/// The half-open range of bands covering panel rows `y .. y + h`, clamped to the
/// bands that exist. `None` when the range covers no row, or lies past them all.
fn bands_covering_rows(y: u32, h: u32) -> Option<(usize, usize)> {
    if h == 0 {
        return None;
    }
    let first = (y / SKIP_BAND_ROWS) as usize;
    if first >= MAX_SKIP_BANDS {
        return None;
    }
    let last_row = y.saturating_add(h - 1);
    let last = ((last_row / SKIP_BAND_ROWS) as usize).min(MAX_SKIP_BANDS - 1);
    Some((first, last + 1))
}

/// Forget the bands covering panel rows `y .. y + h`, so the next present copies
/// them whatever their pixels hash to.
///
/// This is what the cursor calls. A cursor is composited on top of the frame
/// after the blit, so the panel's pixels in those rows are NOT the ones the
/// present copied, and a band left claiming otherwise keeps the pointer's last
/// position on screen until something in those rows happens to change.
fn panel_bands_dirty_rows(y: u32, h: u32) {
    if let Some((first, end)) = bands_covering_rows(y, h) {
        for band in PANEL_BAND_HASH.iter().take(end).skip(first) {
            band.store(0, Ordering::Relaxed);
        }
    }
}

/// Bands the last present left alone, so a test can assert that a settled frame
/// costs no copy at all and a changed band costs exactly one.
#[cfg(test)]
static SKIP_BANDS_SKIPPED: AtomicUsize = AtomicUsize::new(0);

/// Presents the band skip has driven, so a test can assert which presents take
/// it at all -- a damage box must not, and the visible pixels alone cannot say
/// so, because a box copied through the skip looks the same on the panel.
#[cfg(test)]
static SKIP_PRESENTS: AtomicUsize = AtomicUsize::new(0);

/// Presents the band skip has driven since the last reset.
#[cfg(test)]
pub(crate) fn skip_presents_for_test() -> usize {
    SKIP_PRESENTS.load(Ordering::Relaxed)
}

/// Bands the most recent present skipped.
#[cfg(test)]
pub(crate) fn skipped_bands_for_test() -> usize {
    SKIP_BANDS_SKIPPED.load(Ordering::Relaxed)
}

/// Rows of band `b` within a window `height` rows tall: `(row, rows)`, or `None`
/// when the band lies past the window.
fn skip_band_span(b: usize, height: u32) -> Option<(u32, u32)> {
    let row = u32::try_from(b).ok()?.checked_mul(SKIP_BAND_ROWS)?;
    if row >= height {
        return None;
    }
    Some((row, SKIP_BAND_ROWS.min(height - row)))
}

/// FNV-1a over every pixel of `rows` rows starting at `row`, `w` wide, taken
/// from a buffer whose rows are `stride` pixels apart.
///
/// Every pixel, and every row: a sampled hash would answer "unchanged" for a
/// band whose unsampled rows moved, and this answer is what decides whether the
/// panel keeps the pixels it has. `None` when the band does not lie wholly
/// inside the buffer, which reads as "copy it".
fn skip_band_hash(pixels: &[u32], stride: usize, row: u32, rows: u32, w: u32) -> Option<u64> {
    if stride == 0 || w == 0 || rows == 0 || (w as usize) > stride {
        return None;
    }
    let mut acc = PROBE_FNV_BASIS;
    for r in 0..rows as usize {
        let start = (row as usize).checked_add(r)?.checked_mul(stride)?;
        let end = start.checked_add(w as usize)?;
        let line = pixels.get(start..end)?;
        for px in line {
            acc ^= *px as u64;
            acc = acc.wrapping_mul(PROBE_FNV_PRIME);
        }
    }
    Some(acc)
}

/// Blit only the bands whose pixels are not already on the panel, and return
/// `(bands, skipped)`.
///
/// `pixels` starts at the window's top-left, exactly as [`blit_chunked`] takes
/// it. Runs of adjacent dirty bands go out in ONE `blit_from`, because a run of
/// rows is what the non-temporal store path is fast at.
///
/// Falls back to copying everything -- and forgetting the state -- for a window
/// this cannot describe: too tall for [`MAX_SKIP_BANDS`], or a geometry that does
/// not pack. "Copy everything" is always correct; skipping is the part that has
/// to be earned.
fn blit_chunked_skipping(
    display: &Arc<dyn DisplayScheme>,
    dst_x: u32,
    dst_y: u32,
    pixels: &[u32],
    src_stride: usize,
    width: u32,
    height: u32,
) -> (usize, usize) {
    let bands = match skip_band_count(height) {
        Some(n) => n,
        None => {
            panel_bands_reset();
            blit_chunked(display, dst_x, dst_y, pixels, src_stride, width, height);
            return (0, 0);
        }
    };
    let geom = match pack_panel_geom(dst_x, dst_y, width, height) {
        Some(g) => g,
        None => {
            panel_bands_reset();
            blit_chunked(display, dst_x, dst_y, pixels, src_stride, width, height);
            return (0, 0);
        }
    };
    let stride = src_stride as u64;
    // A geometry or stride that is not the one the hashes were taken at makes
    // every comparison meaningless, so it starts over rather than reading the
    // old numbers as if they described this window.
    // Both swaps, every time, and NOT folded into one `||`: the short-circuit
    // skipped the second store whenever the first answered "changed", so the
    // stride stayed 0, the NEXT present saw it change, and the state was thrown
    // away on every single frame -- a skip that never skipped. Its test caught it.
    //
    // Neither key can be killed by a test in this tree, and both stay. A window's
    // own width and row count are already inside the hash it produces, so a
    // window that changes shape almost always produces different hashes and is
    // copied anyway -- which is why no test can tell these two lines from
    // `false`. What they are for is the case the hash cannot see: a MODESET, which
    // leaves the panel's geometry -- and its contents -- something else entirely
    // under the same framebuffer, and which `kms_emu` cannot stage without
    // dropping the screen (whose `Drop` resets this state for its own reasons).
    // And a hash collision between two different windows, which is the same
    // wager as [`known_hash`]'s: cheap here, a stale band on screen if lost.
    let geom_changed = PANEL_BAND_GEOM.swap(geom, Ordering::Relaxed) != geom;
    let stride_changed = PANEL_BAND_STRIDE.swap(stride, Ordering::Relaxed) != stride;
    if geom_changed || stride_changed {
        for h in PANEL_BAND_HASH.iter() {
            h.store(0, Ordering::Relaxed);
        }
    }
    let window = SkipWindow {
        dst_x,
        dst_y,
        pixels,
        src_stride,
        width,
    };
    let mut skipped = 0usize;
    // The open run of dirty bands, as `(first row, rows)`.
    let mut run: Option<(u32, u32)> = None;
    for (b, band) in PANEL_BAND_HASH.iter().enumerate().take(bands) {
        let Some((row, rows)) = skip_band_span(b, height) else {
            break;
        };
        let fresh = skip_band_hash(pixels, src_stride, row, rows, width);
        let known = band.load(Ordering::Relaxed);
        // A band with no hash at all (`None`) is copied. No test in this tree can
        // reach that -- a present's window always lies inside its own framebuffer
        // -- and the branch stays because the alternative reading of "I could not
        // look" is "nothing changed", which puts stale pixels on the panel.
        let same = matches!(fresh, Some(f) if known_hash(f) == known);
        if same {
            skipped += 1;
            if let Some((start, len)) = run.take() {
                blit_run(display, &window, start, len);
            }
            continue;
        }
        // Stored BEFORE the copy, because what the panel is about to hold is what
        // was read here. A band whose hash could not be taken stays unknown.
        band.store(fresh.map_or(0, known_hash), Ordering::Relaxed);
        run = Some(match run {
            Some((start, len)) => (start, len.saturating_add(rows)),
            None => (row, rows),
        });
    }
    if let Some((start, len)) = run.take() {
        blit_run(display, &window, start, len);
    }
    #[cfg(test)]
    {
        SKIP_BANDS_SKIPPED.store(skipped, Ordering::Relaxed);
        SKIP_PRESENTS.fetch_add(1, Ordering::Relaxed);
    }
    (bands, skipped)
}

/// Everything a run of rows needs except which rows: where the window sits on
/// the panel and where its pixels come from.
struct SkipWindow<'a> {
    dst_x: u32,
    dst_y: u32,
    pixels: &'a [u32],
    src_stride: usize,
    width: u32,
}

/// One run of rows of the window, from `pixels` at the window's own `start` row.
fn blit_run(display: &Arc<dyn DisplayScheme>, w: &SkipWindow<'_>, start: u32, rows: u32) {
    let off = (start as usize).saturating_mul(w.src_stride);
    if off >= w.pixels.len() {
        return;
    }
    blit_chunked(
        display,
        w.dst_x,
        w.dst_y.saturating_add(start),
        &w.pixels[off..],
        w.src_stride,
        w.width,
        rows,
    );
}

/// Bands a window `height` rows tall needs, or `None` when it needs more than
/// [`MAX_SKIP_BANDS`].
fn skip_band_count(height: u32) -> Option<usize> {
    if height == 0 {
        return None;
    }
    let n = (height as usize).div_ceil(SKIP_BAND_ROWS as usize);
    (n <= MAX_SKIP_BANDS).then_some(n)
}

/// How many times one present may re-copy the bands that moved under it.
///
/// Two, and the number is a budget rather than a convergence criterion: the
/// source may still be moving when the last round ends, and that is accepted.
/// Each round costs the bands that actually moved, not the frame, so a round
/// that repairs three bands of a 1920-wide panel copies 10% of what the present
/// already copied. An unbounded loop against a compositor that never stops
/// writing would hold the flip ioctl for as long as the desktop is busy, which
/// is a worse failure than a stale tile.
const MAX_REPAIR_ROUNDS: u32 = 2;

/// The horizontal span of the window covered by the set bands of `mask`, as
/// `(x_offset, width)` in pixels **relative to the window's own left edge**.
///
/// `None` when there is nothing to repair: no band set, an empty window, or a
/// mask whose only bits sit past the bands the window actually covered (which
/// describes no pixels, and must not be turned into a copy of the whole row).
///
/// One span from the first set band to the last, not a copy per band: a repair
/// round is a blit, and two blits of adjacent bands cost more than one blit of
/// both. The span is clamped to the window because the last band is the folded
/// one -- for a window wider than the mask's reach it stands for every column
/// from its own left edge to the right edge of the window.
fn repair_span_px(mask: u32, n: usize, window_w: u32) -> Option<(u32, u32)> {
    if n == 0 || window_w == 0 {
        return None;
    }
    // `first >= n` is the only emptiness test needed, and it covers two cases
    // that look separate. An empty mask gives `trailing_zeros() == 32`, which is
    // never below `n` (clamped to `PROBE_MAX_BANDS`), so "no band set" needs no
    // test of its own -- and neither does `x >= window_w`, because a `first`
    // inside the window's bands puts `x` inside the window by construction.
    // Both of those guards were mutants that could not be killed, and the honest
    // resolution was to take them out rather than pin a second spelling of this
    // line.
    let first = mask.trailing_zeros() as usize;
    if first >= n {
        return None;
    }
    let last = (u32::BITS - 1 - mask.leading_zeros()) as usize;
    let last = last.min(n - 1);
    let x = u32::try_from(first.saturating_mul(PROBE_BAND_PX)).unwrap_or(u32::MAX);
    // The LAST band owns everything to the window's right edge, not just its own
    // 64 columns: for a window wider than the mask's reach it is the folded band,
    // and `(last + 1) * 64` would stop short and leave those columns unrepaired
    // for good. For a window the mask covers exactly, the two agree.
    let end = if last.saturating_add(1) >= n {
        window_w
    } else {
        u32::try_from(last.saturating_add(1).saturating_mul(PROBE_BAND_PX))
            .unwrap_or(u32::MAX)
            .min(window_w)
    };
    (end > x).then(|| (x, end - x))
}

/// How many repair rounds the last present ran, so a test can assert that a
/// settled buffer runs none and a moving one runs a bounded number.
#[cfg(test)]
static REPAIR_ROUNDS_RUN: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Repair rounds run by the most recent present.
#[cfg(test)]
pub(crate) fn repair_rounds_for_test() -> u32 {
    REPAIR_ROUNDS_RUN.load(Ordering::Relaxed)
}

/// The present probe (band checksums, the black extent); own file for the
/// size ceiling, no logic change.
mod present_probe;
use present_probe::{
    probe_bands, probe_says_changed, ProbeBands, PROBE_BAND_PX, PROBE_FNV_BASIS, PROBE_FNV_PRIME,
    PROBE_MAX_BANDS, PROBE_ROW_STEP,
};
// Only `present_probe_tests` names this, through `use super::*`
// (`PROBE_MAX_BANDS` stays above: `present_counters` sizes its statics by it).
#[cfg(test)]
use present_probe::probe_band_count;

/// How many probe mismatches have OCCURRED, which is not the same as how many
/// got a line: [`probe_report_decision`] stops writing after
/// [`MAX_PROBE_REPORTS`] of them while this keeps counting. Counting
/// occurrences is what makes the budget work -- a compositor that tears every
/// frame must not turn the klog into the bottleneck. `klog` writes
/// synchronously to the UART, which at 115200 baud is slower than the frame it
/// is describing.
static PROBE_REPORTS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
const MAX_PROBE_REPORTS: u32 = 12;

/// How many source-is-black reads have OCCURRED -- every present, not only the
/// ones that got a line, the same convention as [`PROBE_REPORTS`] and for the
/// same reason. Its own counter, and not the mismatch one, because the two answer different
/// questions and the interesting case for this one is the frame where NOTHING
/// changed: a black rectangle that just sits there is black in both reads, so it
/// never sets a band bit and the mismatch line never fires. Sharing a budget
/// would let a torn boot spend it before the static case was ever described.
static ZERO_REPORTS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Source reads split by their answer, because the two answers are worth very
/// different amounts and one shared budget spent it all on the cheap one.
///
/// Measured on Moebius's boot: of the ten source lines the budget paid for,
/// eight said "not one sampled pixel is 0x00000000" and the budget was gone
/// 27.2 s in -- long before the menu whose black rectangle the flag exists to
/// explain was ever opened. The tenth "no black in the source" says nothing the
/// first did not; a frame that DOES carry black is a new fact every time,
/// because its box is where to look on screen.
///
/// So: the clean answer gets [`MAX_CLEAN_SOURCE_REPORTS`] as a baseline, and the
/// frames that carry black keep the full [`MAX_PROBE_REPORTS`]. Both still count
/// every read, the same convention as [`PROBE_REPORTS`].
static ZERO_FOUND_REPORTS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static ZERO_CLEAN_REPORTS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// One baseline line for "the source carried no black at all". See
/// [`ZERO_CLEAN_REPORTS`] for why it is not twelve.
const MAX_CLEAN_SOURCE_REPORTS: u32 = 1;

/// Black that was NOT there when the source was sampled and IS there when the
/// same window is read again after the copy. Its own counter and the full
/// [`MAX_PROBE_REPORTS`], because it is the third distinct answer and a new fact
/// every time: its box says where on screen to look.
///
/// This is the hole Moebius's QEMU boot of 27-sep opened. The source line said
/// "not one of 518400 sampled pixels is 0x00000000" on every frame of a 65-second
/// run, and the mismatch line said, on nearly every one of those same frames,
/// that the client was still writing the buffer. Both can be true at once,
/// because the source is sampled BEFORE the copy: a clear-to-black that lands
/// while the kernel is copying gets blitted to the screen and the source check
/// never sees it. "Not handed over black" only ever meant "not black when we
/// looked", and this is the counter that can tell the two apart.
static ZERO_GREW_REPORTS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Source lines actually WRITTEN, per kind. The occurrence counters above keep
/// counting long after the budget stops the lines, so they cannot tell a test
/// whether the split budget is really doing its job -- and the whole point of
/// the split is which lines get written once the cheap answer has had its turn.
#[cfg(test)]
static CLEAN_SOURCE_LINES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
#[cfg(test)]
static BLACK_SOURCE_LINES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
#[cfg(test)]
static GREW_SOURCE_LINES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// How many probe mismatches this process has seen, so an end-to-end test can
/// assert that a settled buffer produced none.
#[cfg(test)]
pub(crate) fn probe_reports_for_test() -> u32 {
    PROBE_REPORTS.load(Ordering::Relaxed)
}

/// How many source-is-black reads this process has done, so an end-to-end test
/// can assert the thing that distinguishes this line from the mismatch one:
/// that it fires on a present where nothing changed at all.
///
/// A count on its own does not say a line was written, because the budget cuts
/// the lines off and not the counting. A count that is at least one and no more
/// than [`probe_report_budget_for_test`] does: the budget cannot have been spent
/// yet, so every one of those reads wrote its line. Assert the range, not just
/// the floor.
#[cfg(test)]
pub(crate) fn zero_reports_for_test() -> u32 {
    ZERO_REPORTS.load(Ordering::Relaxed)
}

/// How many source lines of each kind were actually written. These are what say
/// whether the split budget works, because the occurrence counters keep counting
/// after the lines stop.
#[cfg(test)]
pub(crate) fn clean_source_lines_for_test() -> u32 {
    CLEAN_SOURCE_LINES.load(Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) fn black_source_lines_for_test() -> u32 {
    BLACK_SOURCE_LINES.load(Ordering::Relaxed)
}

/// Lines written for "the source went black while we were copying it". See
/// [`ZERO_GREW_REPORTS`].
#[cfg(test)]
pub(crate) fn grew_source_lines_for_test() -> u32 {
    GREW_SOURCE_LINES.load(Ordering::Relaxed)
}

/// The baseline budget for "no black in the source". One; see
/// [`ZERO_CLEAN_REPORTS`].
#[cfg(test)]
pub(crate) fn clean_source_report_budget_for_test() -> u32 {
    MAX_CLEAN_SOURCE_REPORTS
}

/// How many lines a kind of probe gets before its budget cuts them off. For the
/// range assertion above.
#[cfg(test)]
pub(crate) fn probe_report_budget_for_test() -> u32 {
    MAX_PROBE_REPORTS
}

/// Whether this mismatch gets a line in the klog, and whether it is the last
/// one. `(report, say_it_is_the_last)`.
///
/// `saturating_add`, because `already` is a counter this function does not own:
/// [`PROBE_REPORTS`] is bumped with `fetch_add` on every mismatch and nothing
/// stops it, so a boot that tears for long enough hands this `u32::MAX` and a
/// plain `+ 1` panics the kernel from inside a diagnostic. A probe that brings
/// the machine down is worse than no probe.
fn probe_report_decision(already: u32) -> (bool, bool) {
    report_decision(already, MAX_PROBE_REPORTS)
}

/// [`probe_report_decision`] against any budget, so the two source answers can
/// have their own without duplicating the saturating arithmetic that keeps a
/// diagnostic from panicking the kernel.
fn report_decision(already: u32, budget: u32) -> (bool, bool) {
    (already < budget, already.saturating_add(1) == budget)
}

/// What a scanout, `EXPORT_SYNC_FILE` and `CPU_PREP` wait for (the
/// buffer's reservation as Linux reads it); own file for the size ceiling.
mod scanout_sync;
pub use scanout_sync::*;

/// The per-open file state and what a `read()` on it finds; own file for
/// the size ceiling, no logic change.
mod file_state;
pub use file_state::{DrmFileState, EventRead};

/// The minor of a `DrmFileState` that is not an open: the devfs registry
/// entry. It never takes the master.
pub const NO_MINOR: u32 = u32::MAX;

/// Why `SET_MASTER` was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MasterError {
    /// Another open holds the device's master (`drm_setmaster_ioctl`: EBUSY).
    Busy,
    /// The open is a lessee, whose master is its lease's (`drm_setmaster_ioctl`:
    /// EINVAL).
    Lessee,
}

/// `drm_master_open`: an open of `minor` while no open holds its master
/// becomes the master.
///
/// There was no master state at all: `SET_MASTER` registered nothing, so
/// two compositors on one card both believed they owned it, `drm-probe
/// --scanout` and `eclipse-bench`, which stand down on EBUSY from a live
/// compositor, stole the display instead, and `DROP_MASTER` from a client
/// that never was master (Xwayland probing its backend) ran the console
/// restore of the compositor that was.
pub fn master_open(minor: u32, file: usize) {
    let mut state = DRM_STATE.lock();
    if !state.masters.iter().any(|(m, _)| *m == minor) {
        state.masters.push((minor, file));
        authenticate_locked(&mut state, minor, file);
    }
}

/// `drm_file.authenticated`: whether `file` may issue the `DRM_AUTH`
/// ioctls, and what `GET_CLIENT` answers in `auth`. See
/// [`DrmState::authenticated`] for who gets it.
pub fn is_authenticated(minor: u32, file: usize) -> bool {
    DRM_STATE
        .lock()
        .authenticated
        .iter()
        .any(|&(m, f)| m == minor && f == file)
}

fn authenticate(minor: u32, file: usize) {
    authenticate_locked(&mut DRM_STATE.lock(), minor, file);
}

fn authenticate_locked(state: &mut DrmState, minor: u32, file: usize) {
    if !state
        .authenticated
        .iter()
        .any(|&(m, f)| m == minor && f == file)
    {
        state.authenticated.push((minor, file));
    }
}

/// `capable(CAP_SYS_ADMIN)` of the thread opening the node: `false` when
/// there is no Linux process behind it (a kernel-internal open has no
/// credentials to be root with).
pub(super) fn current_is_root() -> bool {
    #[cfg(test)]
    if TEST_ROOT.load(Ordering::Relaxed) {
        return true;
    }
    use crate::process::ProcessExt;
    kernel_hal::thread::get_current_thread()
        .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
        .and_then(|t| t.proc().try_linux().map(|p| p.euid() == 0))
        .unwrap_or(false)
}

/// Tests have no current thread, so they are never root: this makes the
/// next opens root's (`drm_file_alloc` authenticates them) and the
/// `DRM_ROOT_ONLY` ioctls answer. Take [`test_globals::lock`] around it.
#[cfg(test)]
static TEST_ROOT: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
pub(super) fn set_test_root(root: bool) {
    TEST_ROOT.store(root, Ordering::Relaxed);
}

/// Whether `file` is the current master of `minor`
/// (`drm_is_current_master`).
///
/// A lessee is the current master while its lessor is: it may issue the
/// `DRM_MASTER` ioctls, on the objects its lease holds.
pub fn is_master(minor: u32, file: usize) -> bool {
    let state = DRM_STATE.lock();
    state.masters.iter().any(|&(m, f)| m == minor && f == file)
        || lessee_of_current_master(&state, minor, file)
}

/// `drm_setmaster_ioctl`: already the master is a no-op, someone else's
/// master is EBUSY, and a free device is taken.
///
/// In `drm_setmaster_ioctl`'s order: the current master (a lessee of it
/// too) is a no-op, someone else's master is EBUSY, and a lessee, which can
/// never hold the device's master itself, is EINVAL.
pub fn set_master(minor: u32, file: usize) -> Result<(), MasterError> {
    let mut state = DRM_STATE.lock();
    if lessee_of_current_master(&state, minor, file) {
        return Ok(());
    }
    match state.masters.iter().find(|(m, _)| *m == minor) {
        Some(&(_, holder)) if holder == file => Ok(()),
        Some(_) => Err(MasterError::Busy),
        None if lease::is_lessee(&state, file) => Err(MasterError::Lessee),
        None => {
            state.masters.push((minor, file));
            authenticate_locked(&mut state, minor, file);
            Ok(())
        }
    }
}

/// `drm_dropmaster_ioctl`: `true` if `file` was the master of `minor` and
/// gave it up; a file that is not the master has nothing to drop (EINVAL).
pub fn drop_master(minor: u32, file: usize) -> bool {
    let mut state = DRM_STATE.lock();
    let before = state.masters.len();
    state.masters.retain(|&(m, f)| !(m == minor && f == file));
    let dropped = state.masters.len() != before;
    if dropped {
        state.busid.retain(|&m| m != minor);
    }
    dropped
}

/// `drm_set_busid`: `SET_VERSION` asking for interface 1.1 or later gives
/// the master its bus id (`drm_pci_set_busid`), which [`busid_set`] then
/// reports to `GET_UNIQUE`.
pub fn set_busid(minor: u32) {
    #[cfg(test)]
    test_globals::assert_held("drm::BUSID");
    let mut state = DRM_STATE.lock();
    if !state.busid.contains(&minor) {
        state.busid.push(minor);
    }
}

/// Whether `minor`'s master has a bus id for `GET_UNIQUE` to report; see
/// [`DrmState::busid`].
pub fn busid_set(minor: u32) -> bool {
    DRM_STATE.lock().busid.contains(&minor)
}

/// Linux's `drm_device` identity for a `/dev/dri` minor: `card{n}` and
/// `renderD{128+n}` share one device, and magics live on that device's
/// `drm_master`, not on the node. A GET_MAGIC on the render node (or a
/// mint from its `drm_file`) must be spendable by AUTH_MAGIC on `card{n}`.
fn magic_device(minor: u32) -> u32 {
    if minor >= RENDER_MINOR_BASE {
        minor - RENDER_MINOR_BASE
    } else {
        minor
    }
}

/// `drm_authmagic`: the master authenticates a magic minted on its device;
/// `true` if one was, and it is spent (a second `AUTH_MAGIC` of the same
/// magic is EINVAL, as `idr_replace(.., NULL, ..)` makes it).
pub fn auth_magic(minor: u32, magic: u32) -> bool {
    let mut state = DRM_STATE.lock();
    let device = magic_device(minor);
    let Some(&(_, _, owner)) = state
        .magics
        .iter()
        .find(|&&(d, g, _)| d == device && g == magic)
    else {
        return false;
    };
    // `file->authenticated = 1` on the magic's owner, then the magic is
    // spent (`idr_replace(.., NULL, ..)`).
    authenticate_locked(&mut state, minor, owner);
    state
        .magics
        .retain(|&(d, g, _)| !(d == device && g == magic));
    true
}

mod lease;
pub(crate) use lease::lease_file_closed;
pub use lease::{lease_create, lease_holds, lease_objects_of, lease_revoke, lessees};
use lease::{lessee_of_current_master, DrmLease};

mod master_close;
#[cfg(test)]
pub(crate) use master_close::console_restore_on_master_close;
pub(crate) use master_close::{
    hand_screen_to_console, master_release, restore_console_after_master,
};

/// Return the primary framebuffer display, if any.
fn primary_display() -> Option<Arc<dyn DisplayScheme>> {
    drivers::all_display().first()
}

/// Whether the software KMS path should drive the output.
///
/// True when a framebuffer display exists but the card that drives it declares
/// no hardware-KMS scanout support. In that case we keep the software fallback:
/// dumb-buffer blits to the primary framebuffer display (`blit_from`).
///
/// The card asked is [`get_display_driver`], not [`get_primary_driver`]. On a
/// box with a console card and a compute card, `drivers.first()` is the
/// COMPUTE one -- `register_driver` does `insert(0, ..)`, so the first entry is
/// the last card probed -- and asking it whether it can scan out answers a
/// question about a card with no monitor on it. Both directions of that are
/// wrong and visible to userspace, since this gates the CRTCs and encoders the
/// compositor is shown and the atomic path: a compute card that claims
/// hardware KMS (`hwflip_ready()` was one global for the whole box before
/// each GPU got its own display-engine ladder) hides a panel that the CPU blit is really painting, and a
/// compute card that claims none hides real hardware scanout on the console
/// card.
pub fn software_kms_active() -> bool {
    let have_display = primary_display().is_some();
    let driver_can_scanout = get_display_driver()
        .map(|d| d.has_hardware_kms())
        .unwrap_or(false);
    have_display && !driver_can_scanout
}

/// A DRM Framebuffer object
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct DrmFramebuffer {
    pub id: u32,
    /// The DRM fourcc `ADDFB2` named (one of [`SCANOUT_FORMATS`]); `ADDFB`
    /// and the kernel's own framebuffers are [`DRM_FORMAT_XRGB8888`]. What
    /// `GETFB2` reports back, and `GETFB` derives its depth from.
    pub pixel_format: u32,
    /// Optional driver-private framebuffer id returned by `DrmScheme::create_fb`.
    pub driver_fb_id: Option<u32>,
    /// GEM handle that backs this framebuffer
    pub gem_handle_id: u32,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub phys_addr: u64,
    pub size: usize,
    /// What the `ADDFB2` modifier asked for; [`ScanoutLayout::Linear`] for
    /// every framebuffer created without `DRM_MODE_FB_MODIFIERS` and for
    /// every one the kernel makes itself.
    ///
    /// The present path reads this: a layout it cannot put on the panel is
    /// declined at the flip, which is how a DRM driver says "not
    /// scanout-able" and what makes a compositor fall back by itself.
    pub layout: ScanoutLayout,
    /// The pid that created this framebuffer, or 0 for one the kernel made.
    ///
    /// Linux keeps framebuffers on a per-`drm_file` list and `drm_mode_rmfb`
    /// walks it, answering ENOENT for an id that is not the caller's; the same
    /// list is what `drm_fb_release` cleans up on close. Here they were one
    /// global set with no owner at all, so any process could `RMFB` the
    /// compositor's scanout framebuffer -- after which every `SETCRTC` and
    /// `PAGE_FLIP` on it fails and wlroots retries the modeset forever.
    pub owner: u64,
}

struct DrmState {
    drivers: Vec<Arc<dyn DrmScheme>>,
    next_handle_id: u32,
    /// Live GEM objects: `(handle, backing VMO, owning pid)`.
    ///
    /// The pid is what makes these releasable. Linux frees a file's GEM
    /// objects from the DRM fd's release handler; this list had no owner at
    /// all and was only ever shrunk by an explicit DESTROY_DUMB/GEM_CLOSE
    /// ioctl, so anything that died without issuing one -- a crashed Xorg, a
    /// session torn down by its manager, an fd swept away by execve's CLOEXEC
    /// pass -- leaked its buffers forever. Each is a physically CONTIGUOUS
    /// VMO of up to 64 MiB (`MAX_DUMB_SIZE`), and it belongs to no process's
    /// address space, so per-process accounting cannot see it either.
    handles: Vec<(GemHandle, Arc<VmObject>, u64)>,
    /// `GEM_FLINK` names, `(name, object)`; see [`gem_names`].
    names: Vec<(u32, gem_names::GemNamed)>,
    next_name: u32,
    framebuffers: Vec<DrmFramebuffer>,
    /// The backing VMO of every framebuffer built on a dumb buffer, keyed by
    /// fb id. This is the framebuffer's *reference* on the GEM object: Linux
    /// keeps a `drm_gem_object` alive while any framebuffer (or mapping, or
    /// dma-buf) still refers to it, so `GEM_CLOSE`/`DESTROY_DUMB` on a handle
    /// that an fb was built on does not free the pixels. Before this existed
    /// the fb stored only `phys_addr`, and the sequence
    /// CREATE_DUMB -> ADDFB -> SETCRTC -> DESTROY_DUMB left `scanout()` and
    /// every cursor move reading frames that had gone back to the allocator.
    fb_backing: Vec<(u32, Arc<VmObject>)>,
    /// Framebuffer bound to each card's CRTC, reported by GETCRTC. See
    /// [`CardFbs`].
    crtc_fb: CardFbs,
    /// The last few framebuffer ids that went away, and what took them —
    /// newest last, capped at [`FB_RETIRE_HISTORY`].
    ///
    /// Purely diagnostic, and it answers the one question a
    /// `PresentError::NoSuchFb` on the console cannot answer by itself: did
    /// the client scan out an id it never had, or one the kernel took from it?
    /// Those two have opposite fixes, and only the second is our bug.
    /// `retire_framebuffers_for_handle` and the process-exit sweep both drop a
    /// framebuffer while its owner may still hold the id -- Linux never does,
    /// because there a `drm_framebuffer` holds its own reference on the GEM
    /// object, and a nouveau-backed fb here holds nothing. `RMFB` is recorded
    /// too: "the client removed it itself and then presented it" is a real
    /// answer, and a different one.
    fb_retirements: VecDeque<(u32, FbRetired)>,
    /// Framebuffers being read with the lock dropped (a present in flight)
    /// or by the display engine (the last flip, and the one it replaced
    /// until that flip landed). A framebuffer removed while pinned keeps its
    /// memory until the last pin goes; see [`scanout_pin`].
    scanout_pins: scanout_pin::ScanoutPins,
    /// Which DRM file made each framebuffer, and which ones only a CRTC still
    /// holds (`CLOSEFB`, or the file closed, while it was on screen). See
    /// [`fb_refs`].
    fb_refs: fb_refs::FbRefs,
    /// The VT the compositor owns the display on, established on its first
    /// present. While the active VT differs (the user switched to a text
    /// console with Ctrl+Alt+Fn), the compositor's blits are suppressed so the
    /// text console stays visible, and its input is paused. The kernel does
    /// emit the Linux `VT_PROCESS` relsig/acqsig handshake (see
    /// `stdio::request_vt_switch`), but this suppression is the safety net that
    /// keeps VT switching working even when a compositor ignores the handshake
    /// or hangs. Cleared on DROP_MASTER (compositor exit) so a later text-only
    /// session is never gated.
    graphics_vt: Option<usize>,
    /// Monotonic time the next synthetic vblank / page-flip completion is
    /// allowed to fire. A software framebuffer has no real vblank, so a
    /// `DRM_IOCTL_MODE_PAGE_FLIP` used to complete *instantly*: the compositor's
    /// `flip -> poll -> read event -> render -> flip` loop then never blocked
    /// and re-rendered (and full-screen-blitted) as fast as the CPU allowed —
    /// pegging a host core under QEMU. Deferring the flip-complete event to this
    /// deadline paces the loop to ~60 Hz, which is what a real vblank would do.
    ///
    /// Pending readable DRM events live on [`DrmFileState`] (per open), not here.
    next_vblank: Duration,
    /// Kernel-composited hardware cursor (legacy `DRM_IOCTL_MODE_CURSOR`). The
    /// bitmap is a copy of the client's cursor BO (premultiplied ARGB8888,
    /// `w`x`h`), drawn on top of every scanned-out frame at `(x, y)`.
    cursor: CursorState,
    /// KMS property blobs (`CREATEPROPBLOB`/`GETPROPBLOB`), both user-created
    /// (e.g. the `MODE_ID` blob an atomic compositor uploads) and
    /// kernel-created (the current-mode blob echoed via OBJ_GETPROPERTIES).
    blobs: Vec<DrmBlob>,
    /// Next framebuffer or blob id, one counter for both (Linux's single
    /// idr). Starts at [`BLOB_ID_BASE`], above the synthetic KMS ids and the
    /// EDID blob ids, so the object-id namespaces never collide — libdrm
    /// identifies blobs purely by id.
    next_object_id: u32,
    /// `drm_device.master` per node: `(minor, file)`. One holder per minor.
    masters: Vec<(u32, usize)>,
    /// `drm_master.magic_map`: `(device, magic, file)`, keyed by
    /// [`magic_device`] so `card{n}` and `renderD{128+n}` share the map.
    /// Each entry is spent by the one `AUTH_MAGIC` that names it or dropped
    /// with its file.
    magics: Vec<(u32, u32, usize)>,
    /// `drm_getmagic`'s idr: magics start at 1.
    next_magic: u32,
    /// `drm_file.authenticated` of every open, as `(minor, file)`: set for
    /// the open that takes the master (`drm_new_set_master`), for the
    /// owner of a magic the master `AUTH_MAGIC`s (`drm_authmagic`) and for
    /// an open made by root (`drm_file_alloc`: "for compatibility root is
    /// always authenticated"); gone with the file. What `GET_CLIENT`
    /// reports and the `DRM_AUTH` ioctls require.
    authenticated: Vec<(u32, usize)>,
    /// `drm_master.unique` as a flag: the minors whose master has its bus
    /// id. Only `drm_set_busid` sets it, from `SET_VERSION` with interface
    /// 1.1 or later, so `GET_UNIQUE` is empty (`unique_len` 0) until then;
    /// the string itself is the node's sysfs PCI identity, read when asked.
    /// Gone with the master: Linux frees `unique` with the `drm_master`,
    /// which an open that still holds it keeps past `DROP_MASTER`; the
    /// device has one master here, so its bus id goes when the master does.
    busid: Vec<u32>,
    /// `drm_master.lessee_idr` of every node's master: the leases
    /// `CREATE_LEASE` made, each with the object ids it holds. See
    /// [`lease_create`].
    leases: Vec<DrmLease>,
    /// Software-KMS state mirrored back to atomic clients (see
    /// [`AtomicKmsState`]).
    atomic: AtomicKmsState,
}

/// A KMS property blob (`struct drm_property_blob`).
struct DrmBlob {
    id: u32,
    /// Whether userspace created it (`CREATEPROPBLOB`). Kernel-created blobs
    /// (current mode, EDID) refuse `DESTROYPROPBLOB` with EPERM like Linux.
    user_created: bool,
    /// The open file that created it (its [`DrmFileState`] address; 0 for
    /// the kernel's own): Linux's `file_priv->blobs`, the list
    /// `drm_mode_destroyblob_ioctl` checks before freeing ("ensure the
    /// property was actually created by this user", EPERM otherwise) and
    /// `drm_release` frees. Without it any client could free any other's:
    /// the compositor's `MODE_ID` blob going away under it makes its next
    /// commit fail with ENOENT.
    owner: usize,
    data: Vec<u8>,
    _charge: crate::kmem::Charge,
}

/// Last-committed atomic state of the synthetic pipeline, echoed back through
/// `OBJ_GETPROPERTIES` so an atomic compositor's state readback matches what
/// it committed. The software scanout itself only consumes the framebuffer id
/// (full-screen blit); the rects are bookkeeping for the uAPI contract.
#[derive(Default, Clone, Copy)]
pub struct AtomicKmsState {
    /// CRTC "ACTIVE" property.
    pub active: bool,
    /// Kernel-owned blob id holding the current mode (0 = none committed).
    pub mode_blob_id: u32,
    /// Plane "CRTC_X"/"CRTC_Y" (output position).
    pub crtc_x: i32,
    /// See [`Self::crtc_x`].
    pub crtc_y: i32,
    /// Plane "CRTC_W"/"CRTC_H" (output size).
    pub crtc_w: u32,
    /// See [`Self::crtc_w`].
    pub crtc_h: u32,
    /// Plane "SRC_X".."SRC_H" in 16.16 fixed point.
    pub src_x: u32,
    /// See [`Self::src_x`].
    pub src_y: u32,
    /// See [`Self::src_x`].
    pub src_w: u32,
    /// See [`Self::src_x`].
    pub src_h: u32,
}

/// State for the kernel-composited cursor. wlroots (forced to legacy KMS) sets
/// the pointer image with `DRM_MODE_CURSOR_BO` and moves it with
/// `DRM_MODE_CURSOR_MOVE`; `scanout()` composites it over the frame.
#[derive(Default)]
struct CursorState {
    visible: bool,
    /// Top-left position of the cursor bitmap in output pixels (already
    /// hotspot-adjusted by the compositor for the legacy path).
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    /// Client cursor pixels (premultiplied ARGB8888, tightly packed). Held in
    /// an `Arc` so every `scanout()` / cursor move can share the pixels without
    /// cloning the Vec — a resize/redraw storm was cloning this on every flip
    /// and amplifying heap churn for ~30–50 min until a null fn-ptr #PF.
    bitmap: Option<Arc<[u32]>>,
    /// The rectangle `(x, y, w, h)` currently composited on the display, or
    /// `None` if nothing is drawn. A cursor move restores exactly this rect from
    /// the CRTC framebuffer before compositing the new one — so a move touches
    /// two ~64x64 windows instead of re-blitting the whole ~16 MB frame. This is
    /// what makes the pointer cheap enough to feel like a hardware cursor.
    drawn: Option<(i32, i32, u32, u32)>,
    /// The REAL display-engine cursor plane owns the pointer (the driver's
    /// `hw_cursor_set` accepted the image). While set, the kernel's software
    /// compositing stands down completely: `scanout()` does not blend the
    /// bitmap and `repaint_for_cursor()` is a no-op — the display hardware
    /// composites the plane during scanout and a move is one PIO write in the
    /// driver. Opt-in via the `nvidia.hwcursor` kernel cmdline flag; any
    /// driver failure falls back to the software path with `hw == false`.
    hw: bool,
}

/// What the software pointer is covering on the panel, kept so it can be put
/// back without asking the client's framebuffer what used to be there.
///
/// That question is where the black rectangles came from. Our software-KMS
/// present COPIES the client's buffer into the panel and completes the flip, so
/// the compositor is free to start the next frame in that same buffer -- and a
/// renderer opens a frame by clearing to transparent black. `repaint_for_cursor`
/// then went back and read that buffer to erase and redraw its two ~64x64
/// windows, and pasted a piece of a half-drawn frame into the frame that was on
/// the screen: a black rectangle, right where the pointer was, appearing exactly
/// when something new was being drawn. Which is why it showed up on menus and
/// popups and why labwc and lunarbar were never at fault -- they were drawing
/// into a buffer that is theirs to draw into.
///
/// The panel, by contrast, is the kernel's own. Whatever is on it is what the
/// user is looking at, so reading it back can never produce a frame nobody
/// asked for. Reproduced with no GPU by
/// `a_pointer_move_must_not_paste_the_frame_the_compositor_is_still_drawing`.
struct CursorUnder {
    /// The window on the panel these pixels came from, and the one they go back
    /// to: already clipped and widened exactly as the blit that drew the pointer
    /// was. Restoring a narrower window would leave the pointer's widened
    /// margins on the screen for good.
    rect: Option<(u32, u32, u32, u32)>,
    /// `rect`'s pixels, `rect.2` of them per row.
    px: Vec<u32>,
    /// The cursor rect this was saved for, as `CursorState::drawn` records it.
    ///
    /// The save describes the panel only while nothing else has repainted it, and
    /// most of the things that do -- a driver flip, the display engine's plane
    /// taking the pointer over, a full present with no pointer to draw -- reset
    /// `drawn` as part of doing it. Comparing against it costs those places no new
    /// bookkeeping and stops a future one from forgetting: a `drawn` that has
    /// moved on says the save is stale, whoever moved it.
    ///
    /// It is a second line of defence and not the whole of it. Blanking repaints
    /// the panel and leaves `drawn` alone, so `set_crtc_blanked` says so itself --
    /// which is what the test named after it holds in place.
    for_cursor: Option<(i32, i32, u32, u32)>,
}

lazy_static::lazy_static! {
    /// Reused compose buffer for software-cursor patches (avoids a heap alloc
    /// on every pointer motion).
    static ref CURSOR_PATCH: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    /// See [`CursorUnder`]. Locked AFTER [`CURSOR_PATCH`] wherever both are
    /// held, which is the compose path in both directions.
    static ref CURSOR_UNDER: Mutex<CursorUnder> = Mutex::new(CursorUnder {
        rect: None,
        px: Vec::new(),
        for_cursor: None,
    });
    static ref DRM_STATE: Mutex<DrmState> = Mutex::new(DrmState {
        drivers: Vec::new(),
        next_handle_id: 1,
        handles: Vec::new(),
        names: Vec::new(),
        next_name: 1,
        framebuffers: Vec::new(),
        fb_backing: Vec::new(),
        crtc_fb: CardFbs::new(),
        fb_retirements: VecDeque::new(),
        scanout_pins: scanout_pin::ScanoutPins::default(),
        fb_refs: fb_refs::FbRefs::default(),
        graphics_vt: None,
        next_vblank: Duration::ZERO,
        cursor: CursorState {
            visible: false,
            x: 0,
            y: 0,
            w: 0,
            h: 0,
            bitmap: None,
            drawn: None,
            hw: false,
        },
        blobs: Vec::new(),
        next_object_id: BLOB_ID_BASE,
        masters: Vec::new(),
        magics: Vec::new(),
        next_magic: 1,
        authenticated: Vec::new(),
        busid: Vec::new(),
        leases: Vec::new(),
        atomic: AtomicKmsState::default(),
    });
    /// Shared CPU-mmap VMOs for nouveau-uAPI GEM handles. Without this,
    /// every `get_vmo`/`export_handle` built a fresh `new_physical` over the
    /// same frames — GEM_CLOSE could free while an older Arc still mapped
    /// them. One Arc per handle, cloned to every mmap, matches dumb-buffer
    /// semantics (`handle_vmo`).
    static ref NOUVEAU_CPU_VMOS: Mutex<alloc::collections::BTreeMap<u32, Arc<VmObject>>> =
        Mutex::new(alloc::collections::BTreeMap::new());
}

/// `nvidia.gem_uc` on the cmdline: keep the old uncached mapping for nouveau
/// GEM objects. Escape hatch for [`nouveau_cpu_vmo`] -- see the note there on
/// why WB is the coherent choice on x86 and what would falsify it.
static GEM_MAP_UNCACHED: AtomicBool = AtomicBool::new(false);

/// Read the `nvidia.gem_uc` cmdline token once and latch it.
pub fn init_gem_cache_policy() {
    let uc = kernel_hal::boot::cmdline()
        .split([':', ' ', '\t', '\n'])
        .any(|t| t == "nvidia.gem_uc");
    GEM_MAP_UNCACHED.store(uc, Ordering::Relaxed);
    if uc {
        kernel_hal::klog_info!(
            "[drm] nvidia.gem_uc -- nouveau GEM CPU mappings forced UNCACHED (slow; diagnostic only)"
        );
    }
}

/// Shared physical VMO for a nouveau GEM handle's CPU mmap / PRIME export.
///
/// The mapping is **cached (WB)**, not uncached. `VmObject::new_physical`
/// starts every physical VMO at `CachePolicy::Uncached`
/// (`zircon-object/src/vm/vmo/physical.rs`), and this path never overrode it,
/// so every CPU touch of an NVK/zink staging buffer, pushbuffer or swapchain
/// image was a serialized UC transaction -- roughly eight bytes per round
/// trip to RAM, with no combining and no caching.
///
/// Uncached was never right here, because **only sysmem reaches this
/// function**: `GEM_NEW` publishes a `phys_addr` exclusively when
/// `gem_map_cpu` reports `ADDR_SYSMEM`, and refuses to publish one for an
/// `ADDR_FBMEM` (VRAM) object at all, since a VRAM offset is not a host
/// physical address. So every handle that gets here is ordinary host RAM
/// behind GART -- the same class of memory the dumb-buffer path already
/// maps `Cached` for exactly this reason (see `handle_vmo` below: "the
/// compositor no longer renders into UC memory on real hardware").
///
/// WB also *removes* an aliasing hazard rather than adding one: the kernel
/// already reaches these same frames through the WB physmap alias (that is
/// what `dma_sync_scanout_src_from_device`'s clflush is maintaining), so a UC
/// user mapping and a WB kernel mapping of one page were conflicting memory
/// types. Now both ends agree.
///
/// Coherence against GPU DMA rests on x86 PCIe reads being snooped, which is
/// the architectural default and what Linux's nouveau relies on for GART
/// objects. The one thing that would falsify it is the GPU issuing No-Snoop
/// TLPs for these reads; the symptom would be the GPU consuming stale bytes
/// (garbage or a frame behind) rather than anything crashing. `nvidia.gem_uc`
/// restores the old behaviour in place for a boot, so that hypothesis can be
/// tested on hardware without a rebuild.
///
/// `NO_MEMORY` when the kernel heap has no room for the pin that keeps the
/// frames out of the pool while the VMO lives (see `VmObject::new_physical`).
pub fn nouveau_cpu_vmo(
    handle: u32,
    phys_addr: u64,
    size: usize,
) -> zircon_object::ZxResult<Arc<VmObject>> {
    let mut map = NOUVEAU_CPU_VMOS.lock();
    if let Some(v) = map.get(&handle) {
        return Ok(v.clone());
    }
    let vmo = VmObject::new_physical(phys_addr as usize, pages(size))?;
    if zcore_drivers::scheme::gem_mmap::is_device_memory(handle) {
        // VRAM behind the card's BAR1 (`nvidia.gem_vram`): device memory,
        // which x86 must not map write-back. Write-combining, as nouveau and
        // nvidia-drm map a buffer in VRAM. Before the VMO is published, for
        // the same reason as below.
        let _ = vmo.set_cache_policy(kernel_hal::CachePolicy::WriteCombining);
    } else if !GEM_MAP_UNCACHED.load(Ordering::Relaxed) {
        // Must happen before the VMO is handed out: `set_cache_policy`
        // refuses once a mapping exists. Nothing can have mapped it yet --
        // it was constructed on the line above and is still unpublished.
        if let Err(e) = vmo.set_cache_policy(kernel_hal::CachePolicy::Cached) {
            static CACHE_POLICY_FAILED: AtomicBool = AtomicBool::new(false);
            if !CACHE_POLICY_FAILED.swap(true, Ordering::Relaxed) {
                kernel_hal::klog_warn!(
                    "[drm] nouveau GEM mmap: set_cache_policy(Cached) failed ({:?}) -- \
                     falling back to UNCACHED; CPU access to GEM objects will be slow",
                    e
                );
            }
        }
    }
    map.insert(handle, vmo.clone());
    Ok(vmo)
}

/// Drop the cached CPU VMO for a handle. A mapping or dma-buf that still
/// holds a clone keeps its frames: every `new_physical` pins its range
/// (`kernel_hal::dma_pin`), and the driver's free of those frames is held
/// until the last pin goes (`drivers_dma_dealloc`, and `PhysFrame`'s drop for
/// a driver process's contiguous VMO). Let go outside the lock (last pin).
pub fn nouveau_cpu_vmo_forget(handle: u32) {
    let gone = NOUVEAU_CPU_VMOS.lock().remove(&handle);
    drop(gone);
}

/// Drop the cached CPU VMO of every handle whose object is gone from
/// `gem_mmap`. A cached VMO pins its frames for as long as it lives, so an
/// entry left behind by a free that did not come through `GEM_CLOSE` (a
/// process exit, the last framebuffer or dma-buf reference) held its memory
/// out of the pool for the rest of the boot. A handle is never handed out
/// twice, so one gone from the table is never mapped again.
pub fn nouveau_cpu_vmos_sweep() -> usize {
    let cached: Vec<u32> = NOUVEAU_CPU_VMOS.lock().keys().copied().collect();
    let gone: Vec<u32> = cached
        .into_iter()
        .filter(|&h| zcore_drivers::scheme::gem_mmap::lookup(h).is_none())
        .collect();
    let dropped: Vec<Arc<VmObject>> = {
        let mut map = NOUVEAU_CPU_VMOS.lock();
        gone.iter().filter_map(|h| map.remove(h)).collect()
    };
    dropped.len()
}

/// [`nouveau_cpu_vmo_forget`] for an object that a release just freed, and
/// only then: a handle still in `gem_mmap` keeps its shared VMO.
fn nouveau_cpu_vmo_forget_if_gone(handle: u32) {
    if zcore_drivers::scheme::gem_mmap::lookup(handle).is_none() {
        nouveau_cpu_vmo_forget(handle);
    }
}

mod driver_registry;
pub use driver_registry::*;

pub mod file_handles;
mod gem_names;
pub use gem_names::{forget_gem_name_of_driver_handle, gem_flink, gem_open, GemOpenRefusal};

mod prime_import;
pub use prime_import::{
    card_index_holding_gem, card_index_of_minor, prime_import_for, PrimeImport,
};

mod topology;
pub use topology::{resources_for_node, topology_for, NodeFacts, NodeTopology};

mod node_lookup;
pub use node_lookup::{
    card_of_minor, crtc_count_on, get_connector_edid_on, get_connector_on, get_crtc_on,
    get_plane_on, get_planes_typed_on,
};

mod card_fbs;
use card_fbs::CardFbs;
pub use card_fbs::PANEL_CARD;

mod atomic_rollback;
use atomic_rollback::Rollback;
mod hw_vblank;
use hw_vblank::complete_flip;
mod delivery_claim;
use delivery_claim::Claimed;
mod card_display;
mod card_pipe;
pub use card_pipe::{card_crtc_mode, crtc_enabled_on, note_card_crtc_mode};
mod card_atomic;
pub use card_atomic::{atomic_commit_on, atomic_snapshot_on, own_atomic_pipe};
pub use card_pipe::{connector_commit_dpms_on, crtc_blanked_on};
mod fb_refs;
mod file_inherit;
mod file_syncobjs;
pub use file_inherit::hand_over_inherited_files;
pub use file_syncobjs::syncobjs_usable;
mod panel_mode;
mod scanout_pin;
pub use card_display::{
    driver_modes_on, poll_hotplug, present_on_checked, present_on_region, set_mode_on,
    spawn_hotplug_poll, test_mode_on,
};
pub use fb_refs::{closefb_for, note_dumb_file, note_fb_file};
pub use panel_mode::{driver_modes, needs_modeset, panel_mode, set_mode, ModeRefused};
mod panel_state;
#[cfg(test)]
pub(crate) use panel_state::panel_fb_for_test;
pub use panel_state::{claim_panel_for, forget_panel_crtc, panel_crtc, PanelState};
use panel_state::{forget_panel_fb, panel_fb, set_panel_fb};
#[cfg(test)]
pub(crate) use panel_state::{note_panel_bands_for_test, panel_bands_known_for_test};

/// Base minor of the render-node range, as Linux allocates them: primary
/// nodes are `card0..card63`, render nodes `renderD128..renderD191`.
pub const RENDER_MINOR_BASE: u32 = 128;
/// How many GPUs get a node pair. This is Linux's primary-minor range
/// (`card0..card63`), which is stricter than the point where the two ranges
/// would actually collide (`card128` would be `renderD128`'s minor). Staying
/// inside the convention keeps `/dev/dri` names meaning to userspace what they
/// mean on Linux, and leaves the render range untouched with 64 to spare.
pub const MAX_GPU_NODES: u32 = 64;

/// The node name Linux would give this minor: `card{n}` below the render base,
/// `renderD{n}` at or above it.
///
/// Derived, not a lookup table. The four names this used to `match` on were
/// the whole vocabulary — a third GPU's node came out as the literal `card?`.
pub fn node_name(minor: u32) -> alloc::string::String {
    if minor >= RENDER_MINOR_BASE {
        alloc::format!("renderD{}", minor)
    } else {
        alloc::format!("card{}", minor)
    }
}

/// Which pair of `/dev/dri` minors belongs to the GPU at a given index.
///
/// Separate from [`GpuNode`] because the layout is a property of the index
/// alone: sysfs asks "what minor would GPU 2 have" without holding a driver,
/// and the arithmetic is testable on its own.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct NodeMinors {
    index: u32,
}

impl NodeMinors {
    /// The node pair for the GPU at `index` (0 = the primary GPU).
    pub const fn new(index: u32) -> Self {
        Self { index }
    }
    /// Minor of the primary node (`card{index}`).
    pub const fn card(&self) -> u32 {
        self.index
    }
    /// Minor of the render node (`renderD{128 + index}`).
    pub const fn render(&self) -> u32 {
        RENDER_MINOR_BASE + self.index
    }
    /// True when `minor` is either of this pair.
    pub const fn owns(&self, minor: u32) -> bool {
        minor == self.card() || minor == self.render()
    }
}

/// One GPU and the pair of `/dev/dri` nodes that belong to it.
///
/// Index 0 is the GPU behind `card0` / `renderD128`: the one that scans out
/// the console, which is what every KMS client must land on. Index 1 and up
/// are the compute GPUs, in a **stable** order (see [`build_gpu_nodes`]), so
/// `card1` names the same physical card across reboots.
#[derive(Clone)]
pub struct GpuNode {
    /// 0 for the console/primary GPU, 1.. for each compute GPU.
    pub index: u32,
    /// The driver that serves both of this GPU's nodes.
    pub driver: Arc<dyn DrmScheme>,
}

impl GpuNode {
    /// The minors this GPU's two nodes use.
    pub fn minors(&self) -> NodeMinors {
        NodeMinors::new(self.index)
    }
    /// Minor of this GPU's primary node (`card{n}`).
    pub fn card_minor(&self) -> u32 {
        self.minors().card()
    }
    /// Minor of this GPU's render node (`renderD{128 + n}`).
    pub fn render_minor(&self) -> u32 {
        self.minors().render()
    }
    /// True when `minor` is either of this GPU's two nodes.
    pub fn owns_minor(&self, minor: u32) -> bool {
        self.minors().owns(minor)
    }
}

static GPU_NODES: Mutex<Vec<GpuNode>> = Mutex::new(Vec::new());

/// Work out which GPU owns which `/dev/dri` node, once, at filesystem setup.
///
/// The order is deliberate, because it is what userspace sees, and the first
/// two entries are deliberately **exactly what this box already had** before
/// the table existed:
///
/// * Index 0 is [`get_display_driver`] -- the card the panel goes through, and
///   the node every KMS client opens. It used to be [`get_primary_driver`],
///   which is **not** the card with the monitor on it, and that cost the
///   desktop; [`get_display_driver`] has the whole story.
///
///   The one thing it does cost: `VERSION` on index 0 answers from the index
///   and not from the card ([`node_driver_id`]), so with
///   `nvidia.nouveau_uapi` on, `card0` claims `nouveau` whether or not that
///   card's RM is up yet. That is not a new hazard -- a one-card box has
///   always had the console card at index 0, and it is the only box NVK runs
///   on at all (the GR ladder is per file and single-card) -- but moving that
///   answer to the card is a change of its own and is deliberately not here.
/// * Index 1 is [`get_compute_driver`], honouring an explicit
///   `nvidia.compute=BB.DD.F` pin -- **but only when that is a card index 0
///   did not already name.** It used to be added unconditionally, and on a
///   two-card box it was the same driver as index 0: `card1` was a second,
///   headless view of `card0`'s card, with a fake BDF in `/sys/class/drm` so
///   libdrm would not merge the pairs. That is the shape Moebius asked to
///   retire -- in Linux **one card is one `card`+`renderD` pair** -- and it
///   was actively misleading: the card driving the monitor landed on `card2`,
///   so `WLR_DRM_DEVICES=/dev/dri/card0:/dev/dri/card1` named one card twice
///   and never reached the second monitor.
/// * The remaining indices are **every remaining card**, whatever its role,
///   **sorted by PCI BDF**. Sorting rather than taking registration order is
///   the point: that list is the reverse of the PCI probe order, so which card
///   became `card2` would be an accident that could differ between boots. A
///   BDF sort is stable, so a node names the same card every time.
///
/// Nothing needed the duplicate. The `GETRESOURCES` answer is per node and
/// comes from what the node's card can do ([`topology::topology_for`]), not
/// from its index; `ECLIPSE_COMPUTE` routes by the node's OWN card
/// (`driver_for_minor`), not by which minor is "the" compute one; and
/// [`node_driver_id`] already decides by driver identity
/// (`first_node_of_this_card`), which is why a second view answered
/// `Compute` rather than `Nouveau` and why removing it changes no answer.
///
/// Every registered card ends up named. It used to be only the ones with
/// [`DrmScheme::is_compute_gpu`], and on a two-card box that is not the
/// console GPU, nor the primary (which was the compute card), nor
/// [`get_compute_driver`]'s pick (which refuses the console GPU) -- so the card
/// driving the screen got no `/dev/dri` node, and the two pairs that did exist
/// were both the same GPU.
///
/// Only the first [`MAX_GPU_NODES`] GPUs get nodes: past that, `card{n}` would
/// collide with the render range and two GPUs would answer to one minor.
pub fn build_gpu_nodes() {
    #[cfg(test)]
    test_globals::assert_held("drm::GPU_NODES");
    // `card0` is the card the display goes through, not whichever card happens
    // to be first in the registry. [`get_display_driver`] carries the why --
    // in short, there is no udevd here, so `card0` is a name the session is
    // hardcoded to open rather than one node among several it enumerates.
    //
    // Asking the same function the software blit asks is the point: node 0 and
    // the panel agree by construction rather than by coincidence, which is
    // what `no_node_outranks_card0` holds down. `get_display_driver` already
    // falls back to the first driver, so the `or_else` only ever fires on an
    // empty registry.
    let Some(head) = get_display_driver().or_else(get_primary_driver) else {
        *GPU_NODES.lock() = Vec::new();
        return;
    };
    let mut nodes = vec![GpuNode {
        index: 0,
        driver: head,
    }];

    // One card, one node pair. The pin still gets to put its card at the
    // lowest index after the primary, but a card already named is not named
    // twice -- see this function's doc for what the second view cost.
    if let Some(compute) = get_compute_driver() {
        if !nodes.iter().any(|n| Arc::ptr_eq(&n.driver, &compute)) {
            nodes.push(GpuNode {
                index: 1,
                driver: compute,
            });
        }
    }

    // Every OTHER card, whatever its role. Not just the ones that can compute:
    // on a two-card box the console GPU is `is_compute_gpu() == false`, the
    // head used to be the last-probed card (see `register_driver`'s
    // `insert(0)`, so not the console one) and `get_compute_driver`
    // deliberately refuses the console GPU. So filtering this list on
    // `is_compute_gpu` left the card that drives the screen with NO `/dev/dri`
    // node at all, while `card1` was a second view of the card `card0` already
    // named: two node pairs, one GPU, and `vulkaninfo` could only ever report
    // one card on a two-card box. A role is a reason to label a node (index 1
    // and up answer `eclipse-compute`, see `node_driver_id`), never a reason to
    // leave a card unnameable.
    let list = every_card();
    let mut rest: Vec<Arc<dyn DrmScheme>> = list
        .iter()
        .filter(|d| !nodes.iter().any(|n| Arc::ptr_eq(&n.driver, d)))
        .cloned()
        .collect();
    rest.sort_by_key(|d| d.pci_bdf());

    for driver in rest {
        let index = nodes.len() as u32;
        if index >= MAX_GPU_NODES {
            kernel_hal::klog_warn!(
                "[drm] more than {} GPUs registered -- the extra ones get no /dev/dri node \
                 (card{} would collide with the renderD range)",
                MAX_GPU_NODES,
                index
            );
            break;
        }
        nodes.push(GpuNode { index, driver });
    }

    // Said here and not in `get_display_driver`, which runs per ioctl: this
    // runs once and already prints the node table the value is read off of
    // (`dmesg | grep /dev/dri`).
    log_monitor_pin();

    for n in &nodes {
        kernel_hal::klog_info!(
            "[drm] /dev/dri/{} + /dev/dri/{} -> {:?} pci_bdf={:x?} console={}",
            node_name(n.card_minor()),
            node_name(n.render_minor()),
            n.driver.name(),
            n.driver.pci_bdf(),
            n.driver.is_console_gpu(),
        );
    }
    *GPU_NODES.lock() = nodes;
}

/// Every GPU that has a `/dev/dri` node pair, index order.
pub fn gpu_nodes() -> Vec<GpuNode> {
    GPU_NODES.lock().clone()
}

/// The driver that owns `minor`, or `None` when no node has that minor.
///
/// This is what makes a node mean a GPU. Before the table existed every ioctl
/// on every node went to `get_primary_driver()` regardless of which node it
/// arrived on, so `card1` was the compute GPU only in its sysfs identity and
/// in `ECLIPSE_COMPUTE` -- every nouveau ioctl on it was served by a different
/// card than the one userspace had identified.
pub fn driver_for_minor(minor: u32) -> Option<Arc<dyn DrmScheme>> {
    GPU_NODES
        .lock()
        .iter()
        .find(|n| n.owns_minor(minor))
        .map(|n| n.driver.clone())
}

/// How many framebuffer objects and GEM handles the kernel is holding.
///
/// For tests that run a frame loop and then check it came back into balance:
/// both tables are process-wide here, not per `drm_file` as in Linux, so a
/// leaked entry is visible globally and only globally.
#[cfg(test)]
pub(crate) fn table_sizes_for_test() -> (usize, usize) {
    let state = DRM_STATE.lock();
    (state.framebuffers.len(), state.handles.len())
}

/// Forget the node table a test built with [`build_gpu_nodes`], so the next
/// test starts from the pre-table rule (every minor is the primary's) rather
/// than from drivers this test has already dropped.
#[cfg(test)]
pub(crate) fn clear_gpu_nodes_for_test() {
    #[cfg(test)]
    test_globals::assert_held("drm::GPU_NODES");
    *GPU_NODES.lock() = Vec::new();
    card_pipe::clear_card_pipes();
}

/// Which driver a node says it is, which is what Mesa selects its userspace
/// driver from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NodeDriverId {
    /// `nouveau` 1.4.0: a real NVIDIA card serving the VM_BIND/EXEC uAPI. Mesa
    /// loads `nouveau_dri.so` and NVK takes the card as a Vulkan device.
    Nouveau,
    /// `eclipse-compute` 0.1.0: an extra node that Mesa and NVK must skip,
    /// opened only by `ecl-compute`.
    Compute,
    /// `zcore` 1.0.0: the software-KMS card, with no nouveau uAPI behind it.
    Software,
}

/// What `VERSION` and `SET_VERSION` report for a node.
///
/// `nouveau_requested` is the `nvidia.nouveau_uapi` cmdline flag.
///
/// Index 0 keeps its answer unconditionally: it is the node the desktop's
/// GBM/EGL path already opened, and its identity must not move under a running
/// compositor.
///
/// Past index 0 a node is nouveau only when all three hold:
///
/// * it is the FIRST node of its card. The node at index 1 is deliberately a
///   second view of the card index 0 already named (see [`build_gpu_nodes`]),
///   and two nouveau nodes for one card is exactly what the fake-BDF alias
///   exists to stop libdrm from doing;
/// * its driver serves the nouveau uAPI at all
///   ([`DrmScheme::nouveau_uapi_capable`]); and
/// * that card is up ([`DrmScheme::nouveau_uapi_ready`]). The console GPU
///   boots cold, so offering it to NVK before `nvidia.console_gpu` has brought
///   it up would enumerate a Vulkan device whose first `EXEC` answers `ENODEV`.
///
/// The answer can therefore change once, when a deferred bring-up attaches the
/// RM: a client that probed before sees the old identity, which is the same
/// thing a hot-plug does and strictly better than handing out a dead card.
pub fn node_driver_id(minor: u32, nouveau_requested: bool) -> NodeDriverId {
    let nodes = GPU_NODES.lock();
    let Some(node) = nodes.iter().find(|n| n.owns_minor(minor)) else {
        // No table entry: the pre-table rule, where only index 0 exists.
        return if nouveau_requested {
            NodeDriverId::Nouveau
        } else {
            NodeDriverId::Software
        };
    };
    if node.index == 0 {
        return if nouveau_requested {
            NodeDriverId::Nouveau
        } else {
            NodeDriverId::Software
        };
    }
    let first_node_of_this_card = nodes
        .iter()
        .find(|n| Arc::ptr_eq(&n.driver, &node.driver))
        .is_some_and(|n| n.index == node.index);
    if nouveau_requested
        && first_node_of_this_card
        && node.driver.nouveau_uapi_capable()
        && node.driver.nouveau_uapi_ready()
    {
        NodeDriverId::Nouveau
    } else {
        NodeDriverId::Compute
    }
}

/// Hard ceiling on live GEM objects. Contiguous dumb buffers are expensive
/// (up to `MAX_DUMB_SIZE` each) and sit outside process VMAs. Under a QEMU
/// window-resize / redraw storm the compositor can CREATE_DUMB faster than
/// it DESTROYs; without a cap, frame-allocator pressure eventually smashes
/// heap metadata and shows up as a null fn-ptr #PF after tens of minutes.
/// 64 was too tight for a multi-output compositor (a few buffers per plane
/// per output plus PRIME imports); 256 still bounds the storm.
const MAX_LIVE_GEMS: usize = 256;

/// Allocate a buffer (GEM object).
///
/// Backed by contiguous physical memory so it can both be mmap'd by userspace
/// (the dumb-buffer mapping) and scanned out by a software framebuffer display.
/// When a hardware DRM driver is present it is told about the new buffer; with
/// no driver (plain framebuffer) the buffer is purely software.
pub fn alloc_buffer(size: usize) -> Option<GemHandle> {
    if size == 0 {
        return None;
    }

    // Reserve an id and snapshot the driver under the lock, then RELEASE it.
    // `DRM_STATE`'s `lock::Mutex` is an IRQ-disabling spinlock, so the heavy
    // work below must run with it dropped: zeroing a full-screen dumb buffer
    // (1080p ≈ 8 MiB = 2048 pages) under the lock keeps interrupts off for the
    // whole memset — starving the timer, scheduler and input — and serializes
    // every other DRM ioctl behind it. Calling into the driver under the lock
    // is also a latent deadlock if `import_buffer` ever waits on the GPU.
    // (Reserving the id unconditionally can leave a gap on failure; handle ids
    // only need to be unique, so a skipped id is harmless.)
    let (id, driver) = {
        let mut state = DRM_STATE.lock();
        let live = state.handles.len();
        if live >= MAX_LIVE_GEMS {
            log::error!(
                "[drm] alloc_buffer: {} live GEMs (>= {}), refusing CREATE_DUMB (size={})",
                live,
                MAX_LIVE_GEMS,
                size
            );
            return None;
        }
        if live >= MAX_LIVE_GEMS / 2 {
            log::warn!(
                "[drm] alloc_buffer: elevated GEM pressure ({} live, cap {})",
                live,
                MAX_LIVE_GEMS
            );
        }
        let id = state.next_handle_id;
        state.next_handle_id += 1;
        (id, state.drivers.first().cloned())
    };

    // Allocate contiguous physical memory via VMO (lock released).
    let vmo = VmObject::new_contiguous(pages(size), 12).ok()?;
    let phys_addr = vmo.commit_page(0, MMUFlags::READ).ok()? as u64;

    let handle = GemHandle {
        id,
        size,
        phys_addr,
    };

    // Tell the driver about the new buffer (if any). Without a driver the dumb
    // buffer is software-only and always succeeds.
    let accepted = match driver {
        Some(driver) => driver.import_buffer(handle),
        None => true,
    };
    if accepted {
        // Re-acquire only for the bookkeeping push.
        DRM_STATE.lock().handles.push((handle, vmo, current_pid()));
        Some(handle)
    } else {
        None
    }
}

/// Why a PRIME export was refused, with the errno Linux gives each:
/// `drm_gem_prime_handle_to_dmabuf` looks the handle up in the file first
/// (`drm_gem_object_lookup`: ENOENT), then asks the driver to export it, and
/// nouveau refuses a `NO_SHARE` object there (`nouveau_gem_prime_export`:
/// EPERM). The third refusal is this kernel's own: a dma-buf here is built
/// over a host physical address, and a VRAM-only object has none (Linux
/// would export it), so it keeps the EINVAL every export used to get rather
/// than claim the handle does not exist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportRefusal {
    /// Not a handle of this file: nobody created it, or another process did.
    NotFound,
    /// Created `NOUVEAU_GEM_DOMAIN_NO_SHARE`.
    NotShareable,
    /// A GEM object of the file with no host physical address (device
    /// memory): nothing here can build a dma-buf over it.
    NoHostAddress,
    /// No kernel heap to pin the object's frames for the dma-buf's VMO.
    NoMemory,
}

impl From<ExportRefusal> for crate::error::LxError {
    fn from(r: ExportRefusal) -> Self {
        match r {
            ExportRefusal::NotFound => crate::error::LxError::ENOENT,
            ExportRefusal::NotShareable => crate::error::LxError::EPERM,
            ExportRefusal::NoHostAddress => crate::error::LxError::EINVAL,
            ExportRefusal::NoMemory => crate::error::LxError::ENOMEM,
        }
    }
}

/// Export a GEM handle for PRIME: return its `(phys_addr, size, backing VMO)`
/// so it can be wrapped in a dma-buf and shared with another DRM node.
pub fn export_handle(
    handle_id: u32,
    minor: u32,
) -> core::result::Result<(u64, usize, Arc<VmObject>), ExportRefusal> {
    export_handle_for(handle_id, minor, current_pid())
}

/// [`export_handle`] on behalf of `pid`: the caller of the ioctl, or 0 for
/// the kernel, which may touch every object. `minor` is the node the file
/// was opened on, whose card is the one asked about a driver-private handle.
pub fn export_handle_for(
    handle_id: u32,
    minor: u32,
    pid: u64,
) -> core::result::Result<(u64, usize, Arc<VmObject>), ExportRefusal> {
    // PRIME export is a uAPI entry point, so it resolves the handle the way
    // Linux's `drm_gem_object_lookup(file_priv, handle)` does -- against what
    // the CALLER may touch. Without this any process could hand
    // `PRIME_HANDLE_TO_FD` a small integer, get a dma-buf fd over someone
    // else's buffer and mmap it: handle ids are sequential from 1, so reading
    // the compositor's scanout took no guessing at all.
    {
        let state = DRM_STATE.lock();
        if let Some(v) = state
            .handles
            .iter()
            .find(|(h, _, owner)| h.id == handle_id && owned_by(*owner, pid))
            .map(|(h, vmo, _)| (h.phys_addr, h.size, vmo.clone()))
        {
            return Ok(v);
        }
    }
    // Driver-private GEM object (nouveau-uAPI GEM_NEW): same fallback the
    // mmap path (`DrmDev::get_vmo`) already uses. Without it, NVK's
    // `vkGetMemoryFdKHR` -> `drmPrimeHandleToFD` failed EINVAL for every
    // handle it ever allocated, wlroots' GBM allocator could not export a
    // single swapchain buffer (`gbm_bo_get_fd_for_plane failed`), and the
    // compositor died at "Swapchain for output ... failed test" -- AFTER
    // rendering itself already worked. The physical range registered at
    // GEM_NEW time is exactly what a dma-buf needs.
    // Same ownership rule on the driver-private side: `lookup_for` is
    // `lookup` plus `holds(handle, pid)`, which is the nouveau table's own
    // record of who took a reference.
    // The object is the file's; now the driver's say
    // (`nouveau_gem_prime_export`). Asked before the mapping, because the
    // NO_SHARE record is kept apart from it: a VRAM-only object has no
    // mapping entry, and its export said ENOENT where Linux says EPERM.
    if zcore_drivers::scheme::gem_mmap::no_share(handle_id, pid) {
        // The record is the object's, and the object is ONE card's: through
        // another card's node the handle is not the file's at all
        // (`drm_gem_object_lookup(file_priv, handle)` runs before
        // `nouveau_gem_prime_export` gets to refuse), so ENOENT comes before
        // EPERM. Without a node table there is no node to be wrong about,
        // and the record alone decides.
        let known_here = driver_for_minor(minor)
            .is_none_or(|d| !matches!(d.gem_aperture(handle_id, pid), GemAperture::Unknown));
        return Err(if known_here {
            ExportRefusal::NotShareable
        } else {
            ExportRefusal::NotFound
        });
    }
    let Some((phys_addr, size)) = zcore_drivers::scheme::gem_mmap::lookup_for(handle_id, pid)
    else {
        // No mapping is not "no object": `lookup_for` only knows the objects
        // with a host address. The driver tells a VRAM object (exists, no
        // host address: a refusal of its own) from no object at all
        // (ENOENT). Asked of the card behind the file's node and on behalf
        // of the caller, as `drm_gem_object_lookup(file_priv, handle)` is: a
        // VRAM object of another process, or of another card, is ENOENT
        // here, not EINVAL (the primary card used to be asked, by handle
        // alone, so it said EINVAL for the first and ENOENT for a VRAM
        // object that only the file's own card has).
        return Err(match unresolved_backing_reason(handle_id, pid, minor) {
            UnresolvedBacking::Vram => ExportRefusal::NoHostAddress,
            UnresolvedBacking::Unknown => ExportRefusal::NotFound,
        });
    };
    // The dma-buf hands this range out through its own VMO, which never
    // reaches `DrmDev::get_vmo`, so the export is where this object's host
    // address is given away. See `gem_mmap::note_host_pa_handed_out`.
    zcore_drivers::scheme::gem_mmap::note_host_pa_handed_out(handle_id);
    let vmo = nouveau_cpu_vmo(handle_id, phys_addr, size as usize)
        .map_err(|_| ExportRefusal::NoMemory)?;
    Ok((phys_addr, size as usize, vmo))
}

// The reverse lookup a PRIME import does (`gem_mmap::lookup_by_phys`) is in
// [`prime_import`], which asks the importing node's card about the object it
// finds: by physical address alone it answered another card's handle. See
// that module's doc.

/// Take a PRIME reference on a driver-private GEM handle resolved by a
/// self-import (see `sys_drm_prime`). Thin re-export of `gem_mmap::add_ref` so
/// `linux-syscall` can keep the shared buffer alive: the importer (NVK/EGL) will
/// `GEM_CLOSE` this same handle when it is done, and without this bump that
/// close would free the buffer while the exporter (wlroots) still owns it.
/// Returns the new share count, or `None` if the handle is not tracked.
pub fn nouveau_gem_add_ref(handle: u32) -> Option<u32> {
    zcore_drivers::scheme::gem_mmap::add_ref(handle, current_pid())
}

/// The importer's reference on a nouveau GEM object at `PRIME_FD_TO_HANDLE`
/// time: one per drm_file that imports it, not one per import. Linux keeps a
/// per-file table of imported dma-bufs (`drm_prime_lookup_buf_handle`) and a
/// second import of the same buffer by the same file gets the handle it
/// already has, with no new reference; Mesa's `nouveau_ws_bo_from_dma_buf`
/// relies on that -- it de-duplicates by handle and issues ONE `GEM_CLOSE`
/// for however many imports it made. This took a reference per import
/// (`nouveau_gem_add_ref`), so every re-import of a live buffer by one
/// device was a reference nothing released: the buffer stayed in the RM
/// until the process exited. Another file of the same process (wlroots'
/// render node next to its KMS node) is another holder, as before. Returns
/// the reference count, or `None` for a handle not tracked as a nouveau
/// object.
pub fn nouveau_gem_import_ref(handle: u32, file: &DrmFileState) -> Option<u32> {
    if !file.note_prime_import(handle) {
        return zcore_drivers::scheme::gem_mmap::ref_count(handle);
    }
    let n = zcore_drivers::scheme::gem_mmap::add_ref(handle, current_pid());
    if n.is_none() {
        // Not a tracked object: no reference was taken, so nothing to
        // remember either.
        file.forget_prime_import(handle);
    }
    n
}

/// Holder id a live dma-buf fd records against a nouveau GEM object. Re-export
/// of [`zcore_drivers::scheme::gem_mmap::DMABUF_HOLDER`] so the syscall layer
/// and `DmaBuf` do not need a direct drivers dependency for the sentinel.
pub const DMABUF_HOLDER: u64 = zcore_drivers::scheme::gem_mmap::DMABUF_HOLDER;

/// Take the dma-buf's reference on a nouveau GEM object at `PRIME_HANDLE_TO_FD`
/// time. No-op for low-range (dumb/generic) handles — those stay alive via the
/// `Arc<VmObject>` the dma-buf already holds. See `DMABUF_HOLDER`.
pub fn dmabuf_take_gem_ref(handle_id: u32) {
    if handle_id < zcore_drivers::scheme::gem_mmap::DRIVER_HANDLE_BASE {
        return;
    }
    let n = zcore_drivers::scheme::gem_mmap::add_ref(handle_id, DMABUF_HOLDER);
    if n.is_none() {
        // Export of a handle that is not in gem_mmap: either it was never a
        // nouveau object, or it was already freed under us. The export path
        // itself will have failed `lookup_for` before reaching here for the
        // latter; this is a belt-and-braces log for the former.
        log::debug!(
            "[drm] dmabuf_take_gem_ref handle={:#x}: not tracked in gem_mmap",
            handle_id
        );
    }
}

/// Release the reference [`dmabuf_take_gem_ref`] took, freeing the GEM object
/// when it was the last one. Routed through the driver's `GEM_CLOSE` so the
/// last close also drains VM_BIND mappings and returns memory to the RM —
/// same contract as [`fb_drop_gem_ref`].
pub fn dmabuf_drop_gem_ref(handle_id: u32) {
    if handle_id < zcore_drivers::scheme::gem_mmap::DRIVER_HANDLE_BASE {
        return;
    }
    if zcore_drivers::scheme::gem_mmap::lookup(handle_id).is_none() {
        return;
    }
    // The card that holds it, which with a driver per GPU is not always
    // the primary (see `driver_holding_gem`).
    match prime_import::driver_holding_gem(handle_id).or_else(get_primary_driver) {
        Some(driver) => {
            driver.nouveau_gem_close(handle_id, DMABUF_HOLDER);
        }
        None => {
            zcore_drivers::scheme::gem_mmap::dec_ref(handle_id, DMABUF_HOLDER);
        }
    }
    nouveau_cpu_vmo_forget_if_gone(handle_id);
}

/// The holder id a KMS framebuffer's own reference on a nouveau GEM object is
/// recorded under.
///
/// `gem_mmap` attributes every reference to a pid, so that a process exit can
/// drop exactly what that process held and nothing else. A framebuffer is not
/// a process: it outlives the `GEM_CLOSE` that drops the client's handle, and
/// it must survive the owner's exit sweep for as long as the fb object itself
/// exists. `u64::MAX` is never a real pid, so this entry belongs to no
/// process, is never taken by `release_pid`, and is dropped only when the
/// framebuffer is.
const KMS_FB_HOLDER: u64 = u64::MAX;

/// Release the reference a KMS framebuffer took atomically with resolving
/// its nouveau GEM backing. Dropping the last reference must go through the
/// driver's GEM_CLOSE path so VM_BIND mappings are drained before RM memory is
/// returned.
fn fb_drop_gem_ref_for(handle_id: u32, holder: u64) {
    if handle_id < zcore_drivers::scheme::gem_mmap::DRIVER_HANDLE_BASE {
        return;
    }
    if zcore_drivers::scheme::gem_mmap::lookup(handle_id).is_none() {
        // Already gone (the object was freed under us and the fb is being
        // retired in the same breath -- see retire_framebuffers_for_handle).
        return;
    }
    match prime_import::driver_holding_gem(handle_id).or_else(get_primary_driver) {
        Some(driver) => {
            driver.nouveau_gem_close(handle_id, holder);
        }
        None => {
            zcore_drivers::scheme::gem_mmap::dec_ref(handle_id, holder);
        }
    }
    nouveau_cpu_vmo_forget_if_gone(handle_id);
}

fn fb_drop_gem_ref(handle_id: u32) {
    fb_drop_gem_ref_for(handle_id, KMS_FB_HOLDER);
}

/// A present operation can outlive the framebuffer-table entry it copied.
/// Keep a distinct GEM holder while software/CE scanout and cursor compositing
/// read the source address. The framebuffer holder and PRIME holder use the
/// two preceding sentinel values.
const KMS_SCANOUT_HOLDER: u64 = u64::MAX - 2;

struct ScanoutGemRef {
    handle_id: u32,
}

impl Drop for ScanoutGemRef {
    fn drop(&mut self) {
        fb_drop_gem_ref_for(self.handle_id, KMS_SCANOUT_HOLDER);
    }
}

/// A GEM reference acquired while ADDFB2 is still being constructed. Every
/// early return releases it; once the framebuffer is published, disarm
/// transfers ownership to RMFB/framebuffer retirement.
struct PendingGemFbRef {
    handle_id: u32,
    active: bool,
}

impl PendingGemFbRef {
    fn new(handle_id: u32) -> Self {
        Self {
            handle_id,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for PendingGemFbRef {
    fn drop(&mut self) {
        if self.active {
            fb_drop_gem_ref(self.handle_id);
        }
    }
}

/// Import a dma-buf (PRIME): the GEM handle the calling process already
/// holds on the same backing, or a new one over it. `drm_gem_prime_fd_to_handle`
/// asks the file's prime table before it imports (`drm_prime_lookup_buf_handle`),
/// and that table is filled by the export as well as by the import
/// (`drm_gem_prime_handle_to_fd`: "if we've exported this buffer then cheat
/// and add it to the import list so we get the correct handle back"), so
/// re-importing what one exported gives the original handle and importing
/// the same buffer twice gives the same handle, with nothing new in the
/// table either time. This minted a new handle on every import, so a client
/// that de-duplicates by handle (Mesa does, for every dma-buf it imports)
/// saw one buffer as many and its one `GEM_CLOSE` left the rest behind.
/// Linux's table is per file; handles are per process here, so a second
/// open of the same process gets the same handle too. The identity of a
/// dma-buf is its backing: the `Arc` the export cloned out of the handle,
/// which an earlier import stored again. The `VmObject` keeps the memory
/// alive.
pub fn import_dmabuf(phys_addr: u64, size: usize, vmo: Arc<VmObject>) -> u32 {
    import_dmabuf_for(phys_addr, size, vmo, current_pid())
}

fn import_dmabuf_for(phys_addr: u64, size: usize, vmo: Arc<VmObject>, pid: u64) -> u32 {
    let mut state = DRM_STATE.lock();
    if let Some(id) = state
        .handles
        .iter()
        .find(|(_, held, owner)| owned_by(*owner, pid) && Arc::ptr_eq(held, &vmo))
        .map(|(h, _, _)| h.id)
    {
        return id;
    }
    let id = state.next_handle_id;
    state.next_handle_id += 1;
    let handle = GemHandle {
        id,
        size,
        phys_addr,
    };
    state.handles.push((handle, vmo, pid));
    id
}

pub fn get_handle(handle_id: u32) -> Option<GemHandle> {
    DRM_STATE
        .lock()
        .handles
        .iter()
        .find(|(h, _, _)| h.id == handle_id)
        .map(|(h, _, _)| *h)
}

/// The owning VMO of a dumb buffer, for `mmap` of its `MAP_DUMB` offset.
///
/// The mapping must share THIS object, not a fresh `VmObject::new_physical`
/// over the same frames: a physical VMO owns nothing, so a client that
/// `DESTROY_DUMB`ed a buffer it still had mapped kept writing through a
/// mapping whose frames had already been handed to the next allocation. With
/// the mapping holding the `Arc`, the frames live until the last mapping goes
/// -- exactly `drm_gem_object`'s refcount in Linux. The contiguous VMO is
/// also `Cached`, where the physical one defaulted to `Uncached`, so the
/// compositor no longer renders into UC memory on real hardware.
pub fn handle_vmo(handle_id: u32) -> Option<Arc<VmObject>> {
    let pid = current_pid();
    DRM_STATE
        .lock()
        .handles
        .iter()
        .find(|(h, _, owner)| h.id == handle_id && owned_by(*owner, pid))
        .map(|(_, vmo, _)| vmo.clone())
}

/// Whether the calling process holds `handle` as a GEM object it may map:
/// its own dumb buffer, or a driver-private (nouveau) object it has a
/// reference to. What `MAP_DUMB` asks before minting an mmap offset, as
/// `drm_gem_dumb_map_offset` asks `drm_gem_object_lookup`.
pub fn gem_handle_mappable(handle: u32) -> bool {
    handle_vmo(handle).is_some()
        || zcore_drivers::scheme::gem_mmap::lookup_for(handle, current_pid()).is_some()
}

/// Whether a process may act on a GEM object owned by `owner`: its own, an
/// unowned (boot-time) one, or when there is no current thread. Handles are
/// per-file in Linux; this global table cannot do better than per-pid, but
/// without it any process could `mmap` or `GEM_CLOSE` another's buffers by
/// guessing a (small, sequential) handle.
fn owned_by(owner: u64, pid: u64) -> bool {
    pid == 0 || owner == 0 || owner == pid
}

/// The framebuffer ids `GETRESOURCES` lists for `pid`: the ones it may
/// touch, by the same rule `RMFB` uses ([`owned_by`]). (`GETFB` answers the
/// geometry of any of them to anyone and hands the backing handle to the
/// master or root only, its own rule: `drm_scheme/getfb.rs`.)
///
/// Linux walks `file_priv->fbs`, the framebuffers THIS file created, and
/// nothing else: a client never learns another client's fb ids from the
/// card. Here the whole table was listed to everyone, so any process could
/// read the compositor's scanout fb id (and then `SETCRTC` its own frame
/// over it, or `GETFB` its geometry). The kernel's own framebuffers (owner
/// 0) stay listed, as they stay removable, for every caller.
pub fn framebuffer_ids_for(pid: u64) -> Vec<u32> {
    let state = DRM_STATE.lock();
    state
        .framebuffers
        .iter()
        .filter(|f| owned_by(f.owner, pid))
        // A closed framebuffer is on no file's list (`drm_mode_closefb_ioctl`
        // took it off); only the CRTC still holds it.
        .filter(|f| !state.fb_refs.is_closed(f.id))
        .map(|f| f.id)
        .collect()
}

/// Look up a framebuffer object by id (`DRM_IOCTL_MODE_GETFB`/`GETFB2`).
pub fn get_fb(fb_id: u32) -> Option<DrmFramebuffer> {
    DRM_STATE
        .lock()
        .framebuffers
        .iter()
        .find(|f| f.id == fb_id)
        .copied()
}

/// Resolve a GEM handle to its backing `(phys_addr, size)`, from EITHER
/// buffer table — the one canonical place that knows both:
///   * `state.handles` — generic DRM dumb buffers (`CREATE_DUMB`, the
///     pixman/software path), and
///   * `gem_mmap` — nouveau-uAPI `GEM_NEW` objects (high-range handles), what
///     the GL/nouveau renderer scans out.
///
/// The present-path consumers of a buffer's physical backing go through here —
/// `create_fb`/ADDFB2, `scanout` (via the fb it stamped), and the cursor
/// upload. `get_vmo` (mmap) and `export_handle` (PRIME) do the same two-table
/// lookup, but `export_handle` must keep the generic path's ORIGINAL `VmObject`
/// alive (not a fresh `new_physical`), so it can't fold into a `(phys, size)`
/// return — left as its own thing. Before this existed the lookup was
/// copy-pasted at each site with subtly different guards, and several swallowed
/// a miss silently (`?` / a bare `return false`) — so a buffer the present path
/// could not read left no trace. One resolver, one set of guards, one place to
/// log a miss. Must be called WITHOUT `DRM_STATE` held.
pub fn resolve_gem_backing(handle_id: u32) -> Option<(u64, usize)> {
    if let Some(h) = get_handle(handle_id) {
        return Some((h.phys_addr, h.size));
    }
    zcore_drivers::scheme::gem_mmap::lookup(handle_id).map(|(pa, sz)| (pa, sz as usize))
}

/// [`resolve_gem_backing`] restricted to what `pid` may touch.
///
/// The unchecked resolver is right for the kernel's own present path, which
/// already holds the framebuffer; it is wrong for `ADDFB`/`ADDFB2`, which take
/// a handle straight from userspace. Linux resolves those through
/// `drm_gem_object_lookup(file, handle)` and answers ENOENT for a handle that
/// is not the caller's. Here it meant process B could build its own
/// framebuffer over process A's buffer -- and then `SETCRTC` or `PAGE_FLIP`
/// it onto the panel, or have A's pixels blitted somewhere B could read.
pub fn resolve_gem_backing_for(handle_id: u32, pid: u64) -> Option<(u64, usize)> {
    if let Some((h, _, owner)) = DRM_STATE
        .lock()
        .handles
        .iter()
        .find(|(h, _, _)| h.id == handle_id)
        .map(|(h, vmo, owner)| (*h, vmo.clone(), *owner))
    {
        return owned_by(owner, pid).then_some((h.phys_addr, h.size));
    }
    zcore_drivers::scheme::gem_mmap::lookup_for(handle_id, pid).map(|(pa, sz)| (pa, sz as usize))
}

/// Why [`resolve_gem_backing_for`] came back empty, for the line that says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnresolvedBacking {
    /// The GEM exists and is device memory. No host address by design.
    Vram,
    /// No such handle, or none this process holds.
    Unknown,
}

/// Ask the driver which it was.
///
/// Asked of the card behind `minor` (the primary when no node has it, the
/// pre-table rule) and on behalf of `pid` (0: the kernel), because a GEM
/// handle names an object of one file on one card: a nouveau object only
/// the other card has, or only another process may touch, is `Unknown`.
fn unresolved_backing_reason(handle_id: u32, pid: u64, minor: u32) -> UnresolvedBacking {
    let driver = driver_for_minor(minor).or_else(get_primary_driver);
    unresolved_backing_from(driver.map(|d| d.gem_aperture(handle_id, pid)))
}

/// [`unresolved_backing_reason`] for the frame path: the card that
/// `create_fb` builds the framebuffer on is the display driver's
/// ([`get_display_driver`]), not `card0`'s (the primary is the last probed,
/// the compute card on a two-card box, which knows none of the swapchain's
/// objects). Asked as the kernel, like the frame path itself.
fn unresolved_scanout_backing_reason(handle_id: u32) -> UnresolvedBacking {
    unresolved_backing_from(get_display_driver().map(|d| d.gem_aperture(handle_id, 0)))
}

/// The judgement itself, under the driver lookup so a test can make one.
///
/// `Sysmem` lands on the generic line on purpose: the driver saying there IS
/// a host address while the resolver found none is not an aperture problem at
/// all, it is the ownership check in [`resolve_gem_backing_for`] refusing a
/// handle this process does not hold -- which is exactly the lifetime bug the
/// old wording describes.
fn unresolved_backing_from(aperture: Option<GemAperture>) -> UnresolvedBacking {
    match aperture {
        Some(GemAperture::Vram) => UnresolvedBacking::Vram,
        _ => UnresolvedBacking::Unknown,
    }
}

/// Create a framebuffer from a GEM handle
/// `DRM_FORMAT_XRGB8888` ("XR24"): the format every GL and Vulkan swapchain
/// on this tree presents, and the one the software scanout consumes.
pub const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;
/// `DRM_FORMAT_ARGB8888` ("AR24"): the same 4 bytes per pixel, alpha ignored
/// by the scanout.
pub const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
/// The formats the primary plane advertises (`GETPLANE`) and `ADDFB2`
/// accepts, both 32 bits per pixel: the CPU present path and the copy
/// engine take every framebuffer as 4-byte pixels, so a format with another
/// layout would scan out as garbage, and Linux answers such an `ADDFB2`
/// EINVAL (`drm_any_plane_has_format`).
pub const SCANOUT_FORMATS: [u32; 2] = [DRM_FORMAT_XRGB8888, DRM_FORMAT_ARGB8888];

/// [`create_fb_with_format`] for an XR24 framebuffer: `ADDFB` and every
/// framebuffer the kernel makes for itself.
pub fn create_fb(handle_id: u32, width: u32, height: u32, pitch: u32) -> Option<u32> {
    create_fb_with_format(handle_id, width, height, pitch, DRM_FORMAT_XRGB8888)
}

/// Wrap `handle_id` in a framebuffer of `pixel_format` (one of
/// [`SCANOUT_FORMATS`], which the `ADDFB2` arm has checked).
pub fn create_fb_with_format(
    handle_id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    pixel_format: u32,
) -> Option<u32> {
    create_fb_with_layout(
        handle_id,
        width,
        height,
        pitch,
        pixel_format,
        ScanoutLayout::Linear,
    )
}

/// [`create_fb_with_format`] for a framebuffer whose `ADDFB2` carried an
/// explicit modifier.
///
/// `layout` changes how big the surface is, so every bound check below has
/// to read it: a block-linear surface is padded up to a whole block
/// vertically, and the linear arithmetic would let a present read past the
/// buffer on the last block row.
pub fn create_fb_with_layout(
    handle_id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    pixel_format: u32,
    layout: ScanoutLayout,
) -> Option<u32> {
    create_fb_on(
        PANEL_CARD,
        handle_id,
        width,
        height,
        pitch,
        pixel_format,
        layout,
    )
}

/// [`create_fb_with_layout`] on `card`, whose own driver makes the driver fb
/// when it lights its own monitors (see [`card_display::fb_driver`]).
pub fn create_fb_on(
    card: u32,
    handle_id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    pixel_format: u32,
    layout: ScanoutLayout,
) -> Option<u32> {
    // Resolve dumb buffers while holding an Arc to their VMO, or resolve
    // nouveau GEMs while taking the KMS holder under gem_mmap's lock. In the
    // latter case the lookup and reference acquisition MUST be one operation:
    // a separate lookup followed by add_ref lets a concurrent last GEM_CLOSE
    // free the backing between the two.
    let pid = current_pid();
    let dumb_backing = {
        let state = DRM_STATE.lock();
        state
            .handles
            .iter()
            .find(|(h, _, _)| h.id == handle_id)
            .map(|(h, vmo, owner)| (h.phys_addr, h.size, vmo.clone(), *owner))
    };

    let (phys_addr, buf_size, fb_vmo, mut pending_gem_ref) = match dumb_backing {
        Some((pa, size, vmo, owner)) => {
            if !owned_by(owner, pid) {
                return None;
            }
            (pa, size, Some(vmo), None)
        }
        None => {
            match zcore_drivers::scheme::gem_mmap::lookup_for_and_add_ref(
                handle_id,
                pid,
                KMS_FB_HOLDER,
            ) {
                Some((pa, size)) => {
                    let guard = PendingGemFbRef::new(handle_id);
                    let Ok(size) = usize::try_from(size) else {
                        drop(guard);
                        return None;
                    };
                    (pa, size, None, Some(guard))
                }
                None => {
                    // Distinguish a valid VRAM-only GEM from an unknown or
                    // inaccessible handle, as the ordinary resolver does.
                    match unresolved_scanout_backing_reason(handle_id) {
                        UnresolvedBacking::Vram => warn!(
                            "[drm] create_fb (ADDFB2): handle={:#x} is a VRAM-only GEM -- it exists, but \
                             it has no host physical address (the RM refuses gem_map_cpu for ADDR_FBMEM: \
                             memdescGetPhysAddr(AT_CPU) of such an object is a VRAM offset, not BAR1), \
                             so no CPU present can read it. Only the display engine can scan it out, \
                             which is nvidia.surfaceflip",
                            handle_id
                        ),
                        UnresolvedBacking::Unknown => warn!(
                            "[drm] create_fb (ADDFB2): handle={:#x} not in dumb table nor nouveau GEM \
                             -- cannot back a framebuffer (the output's present will fail)",
                            handle_id
                        ),
                    }
                    return None;
                }
            }
        }
    };

    // The framebuffer must fit within the backing buffer: `scanout()` maps
    // `size` bytes from the buffer's contiguous phys range and blits them, so a
    // fb larger than its buffer would read past the VMO into adjacent physical
    // RAM (info leak / fault). Compute in usize with a checked multiply and
    // reject ADDFB whose dimensions overflow or exceed the buffer.
    let (size, pitch_bytes) = match layout {
        ScanoutLayout::Linear => (
            (pitch as usize).checked_mul(height as usize)?,
            pitch as usize,
        ),
        ScanoutLayout::BlockLinear {
            log2_gobs_per_block_y,
            ..
        } => (
            block_linear_size(pitch, height, log2_gobs_per_block_y)?,
            pitch as usize,
        ),
    };
    if size == 0 || size > buf_size || pitch_bytes < (width as usize).saturating_mul(4) {
        return None;
    }

    // The pitch must be a whole number of XRGB8888 pixels. Every consumer of
    // `fb.pitch` on the CPU present path divides it by 4 to get a row stride in
    // pixels (`src_stride` in `scanout_region` and in `repaint_for_cursor`), so
    // a pitch of, say, `width * 4 + 2` makes each successive row start two
    // bytes early -- a diagonal shear that grows down the screen. The copy
    // engine does NOT truncate (`ce_present_2d_pitched` takes the raw pitch),
    // so the two present paths would also disagree about the same image.
    // Linux rejects this in `drm_mode_addfb2` through the format's cpp
    // alignment; here the format is always 4 bytes per pixel.
    // (A block-linear pitch is a whole number of 64-byte GOBs, so it is a
    // whole number of pixels by construction; `block_linear_size` checks it.)
    if layout == ScanoutLayout::Linear && !pitch.is_multiple_of(4) {
        warn!(
            "[drm] create_fb (ADDFB2): pitch={} is not a multiple of 4 bytes              (XRGB8888) -- rejecting rather than scanning out a sheared image",
            pitch
        );
        return None;
    }

    // Create a driver-private fb when hardware/CE/surface flip may need it.
    // Under pure software KMS (no surfaceflip) skip it to avoid leaking
    // driver fbs with no destroy path.
    // A tiled one always: only the driver can put it on the panel.
    let tiled = match layout {
        ScanoutLayout::Linear => None,
        ScanoutLayout::BlockLinear {
            log2_gobs_per_block_y,
            ..
        } => Some(log2_gobs_per_block_y),
    };
    let driver = card_display::fb_driver(card);
    let own_card = driver.as_ref().is_some_and(|d| d.drives_own_display()) && card != PANEL_CARD;
    let want_driver_fb = tiled.is_some()
        || own_card
        || !software_kms_active()
        || zcore_drivers::display::surfaceflip_enabled()
        || zcore_drivers::display::hwflip_enabled();
    // `get_display_driver`, not the first entry: a driver fb exists to be
    // scanned out, and only the card with the monitor can scan one out. It has
    // to be the same card `page_flip` below is offered, or the flip would
    // carry an id from another card's namespace.
    let driver_fb_id = if want_driver_fb {
        driver
            .as_ref()
            .and_then(|d| d.create_fb_tiled(handle_id, width, height, pitch, tiled))
    } else {
        None
    };
    // A driver that scans tiled fbs out refused this one, and nothing here
    // untiles it: `ADDFB2`'s EINVAL sends the compositor back to linear.
    // (Under `drm.scanout_modifiers` alone it is declined at the flip.)
    if tiled.is_some()
        && driver_fb_id.is_none()
        && driver.is_some_and(|d| d.scans_out_block_linear())
    {
        return None;
    }

    let mut state = DRM_STATE.lock();
    let fb_id = state.next_object_id;
    state.next_object_id += 1;

    let fb = DrmFramebuffer {
        id: fb_id,
        pixel_format,
        driver_fb_id,
        gem_handle_id: handle_id,
        width,
        height,
        pitch,
        phys_addr,
        size,
        layout,
        owner: current_pid(),
    };

    // A dumb buffer's VMO Arc was cloned during the initial lookup; a nouveau
    // GEM's holder was acquired atomically with resolving its physical range.
    // Either way the framebuffer now owns a backing reference, as Linux does.
    if let Some(vmo) = fb_vmo {
        state.fb_backing.push((fb_id, vmo));
    }
    state.framebuffers.push(fb);
    // Transfer the reference before publishing the framebuffer by releasing
    // DRM_STATE: RMFB cannot observe the new id until this lock is dropped.
    if let Some(guard) = pending_gem_ref.as_mut() {
        guard.disarm();
    }
    drop(state);
    if own_card && driver_fb_id.is_some() {
        card_display::note_fb_card(fb_id, card);
    }
    Some(fb_id)
}

/// Remove a framebuffer (DRM_IOCTL_MODE_RMFB / DRM_IOCTL_MODE_CLOSEFB).
///
/// Drops the fb object and the reference it held on its dumb buffer (see
/// `fb_backing`). If the fb was the one bound to the CRTC, the CRTC simply
/// stops naming it: the software scanout keeps showing the last blitted
/// frame until the next present, which is CLOSEFB's "close without
/// disabling" contract and harmless for RMFB.
///
/// This used to defer the removal while a page-flip completion was pending
/// and, for the CRTC fb, push a hand-made `DRM_EVENT_FLIP_COMPLETE` with
/// `user_data = 0` -- while the real completion stayed queued. Two events for
/// one flip, and wlroots dereferences `user_data` as its `wlr_drm_page_flip`,
/// so the zero one was a NULL deref in the compositor. Linux never emits an
/// event for RMFB; the buffer-lifetime worry it was papering over is now
/// handled by the fb's own VMO reference.
/// Retire every framebuffer built on a *driver-private* GEM handle
/// (`>= gem_mmap::DRIVER_HANDLE_BASE`, i.e. a nouveau `GEM_NEW` object),
/// returning how many were dropped.
///
/// Why this exists, and why it does NOT apply to dumb buffers. A dumb-buffer
/// framebuffer holds an `Arc<VmObject>` in `fb_backing`, so Linux's rule
/// applies literally: `GEM_CLOSE` drops the *handle*, the object lives on, and
/// the framebuffer stays scannable until RMFB
/// (`gem_close_keeps_a_framebuffer_and_its_memory_alive` asserts exactly
/// that). A nouveau GEM object has no such reference to hold: `create_fb`
/// resolves it through `gem_mmap` and stores a bare `phys_addr`/`size`, and
/// `nouveau_gem_close` hands the memory straight back to the RM. Once that
/// happens the framebuffer describes memory that belongs to somebody else, and
/// nothing here used to notice -- `gem_close` only looks at `state.handles`,
/// and `release_process` builds its `doomed` list from the same table, so a
/// nouveau-backed fb survived both. A compositor crash therefore left
/// `crtc_fb` pointing at freed VRAM, and the next `repaint_for_cursor` or
/// re-present blitted whatever had been allocated there since -- persistent
/// garbage on the panel, not a single bad frame.
///
/// This is now a SAFETY NET, not the normal path. It used to fire on every
/// `ADDFB2` -> `GEM_CLOSE` a GL/Vulkan compositor performs -- which is the
/// normal dance, not a teardown: wlroots closes the buffer handle immediately
/// after `ADDFB2` because on Linux the framebuffer holds its own reference and
/// the buffer lives until `RMFB`. Retiring the fb there destroyed the
/// compositor's scanout buffer seconds after it was created, and every
/// `SETCRTC` on it answered `ENOENT` for the rest of the session. The fb now
/// takes that reference itself (`fb_take_gem_ref`), so a client's close is
/// never the last one while an fb exists and this cannot be reached from it.
/// What remains is the case it was written for: the object really was freed
/// (by a path that did not go through [`rmfb`]), and an fb left pointing into
/// freed VRAM would be scanned out.
pub fn retire_framebuffers_for_handle(handle_id: u32) -> usize {
    if handle_id < zcore_drivers::scheme::gem_mmap::DRIVER_HANDLE_BASE {
        return 0;
    }
    // Only when the GEM object is REALLY gone. `nouveau_gem_close` answers
    // `true` for "this close was handled", which includes the ordinary case of
    // one holder letting go of a buffer others still reference -- so the
    // GEM_CLOSE arm calls this on every close, not only on the last one.
    // Retiring there destroyed live framebuffers: a compositor closing its
    // buffer handle right after `ADDFB2` (the normal dance -- the fb holds the
    // reference, see `fb_take_gem_ref`) lost the framebuffer it had just made.
    // `gem_mmap`'s entry is removed by `dec_ref` the moment the last reference
    // goes and before the RM free, so "still tracked" means "still alive" and
    // the fb over it is still valid.
    if zcore_drivers::scheme::gem_mmap::lookup(handle_id).is_some() {
        return 0;
    }
    let mut state = DRM_STATE.lock();
    let before = state.framebuffers.len();
    let taken: Vec<u32> = state
        .framebuffers
        .iter()
        .filter(|fb| fb.gem_handle_id == handle_id)
        .map(|fb| fb.id)
        .collect();
    state
        .framebuffers
        .retain(|fb| fb.gem_handle_id != handle_id);
    let dropped = before - state.framebuffers.len();
    if dropped == 0 {
        return 0;
    }
    for fb_id in taken {
        note_fb_retired(&mut state, fb_id, FbRetired::HandleClosed);
        state.fb_refs.forget(fb_id);
        // The object is already freed: a pin keeps nothing to drop.
        let _ = state.scanout_pins.retire(fb_id, false);
    }
    let live: Vec<u32> = state.framebuffers.iter().map(|fb| fb.id).collect();
    state.fb_backing.retain(|(id, _)| live.contains(id));
    let DrmState {
        framebuffers,
        crtc_fb,
        ..
    } = &mut *state;
    crtc_fb.retain_live(|id| framebuffers.iter().any(|fb| fb.id == id));
    drop(state);
    warn!(
        "[drm] handle {:#x} closed with {} framebuffer(s) still on it -- retired \
         them rather than scanning out freed GEM memory",
        handle_id, dropped
    );
    dropped
}

/// Remove a framebuffer on behalf of `pid`, without touching the CRTC: the
/// kernel's teardown paths. (`CLOSEFB` is [`closefb_for`], which only drops
/// the file's reference; `RMFB` is [`rmfb_disabling_for`].)
///
/// `false` covers both "no such id" and "not yours", which the caller reports
/// as ENOENT either way -- the same answer `drm_mode_rmfb` gives for an id
/// that is not on the calling file's list, and it does not tell a prober
/// whether someone else's framebuffer exists.
pub fn rmfb_for(fb_id: u32, pid: u64) -> bool {
    remove_fb(fb_id, pid, false).is_some()
}

/// `drm_mode_rmfb`: the framebuffer goes, and when it was the one on the
/// CRTC the CRTC goes off with it -- `drm_framebuffer_remove` runs
/// `atomic_remove_fb`, which disables every plane and CRTC still showing
/// the framebuffer, which is why a VT switch under Xorg blanks and why
/// `CLOSEFB` (see [`closefb_for`]) was added. This
/// tree's RMFB only dropped the object: the panel kept showing a frame
/// the client had just freed, and `GETCRTC` said the CRTC was on.
pub fn rmfb_disabling_for(fb_id: u32, pid: u64) -> bool {
    match remove_fb(fb_id, pid, true) {
        Some(on_crtc) => {
            if on_crtc {
                set_crtc_blanked(true);
                set_crtc_enabled(false);
                // `atomic_remove_fb` on the primary plane's fb: the CRTC's
                // mode is set to NULL and `active` to false, which is what
                // `MODE_ID`, `ACTIVE` and the connector's `CRTC_ID` read back
                // from now on. Only the legacy flags went off here, so the
                // atomic readback still described a lit pipe.
                legacy_pipe_off();
            }
            true
        }
        None => false,
    }
}

/// The removal itself: `None` when `fb_id` is not a framebuffer of `pid`,
/// else whether it was the panel CRTC's framebuffer at the time.
///
/// `from_file`: the `RMFB` ioctl. A closed framebuffer (`CLOSEFB`, or its
/// file closed, while a CRTC showed it) is on no file's list, so that answers
/// ENOENT, as `drm_mode_rmfb` does; the kernel's own paths still remove it.
fn remove_fb(fb_id: u32, pid: u64, from_file: bool) -> Option<bool> {
    let (handle_to_drop, on_crtc) = {
        let mut state = DRM_STATE.lock();
        state
            .framebuffers
            .iter()
            .find(|f| f.id == fb_id && owned_by(f.owner, pid))?;
        if from_file && state.fb_refs.is_closed(fb_id) {
            return None;
        }
        // Off every card's CRTC; only the panel's has a pipe to turn off
        // here, the way `atomic_remove_fb` turns off only the CRTCs of the
        // device the framebuffer belongs to.
        let on_crtc = state.crtc_fb.unbind(fb_id);
        // Same critical section as the removal: a flip pins under this lock
        // too, so either it pinned first and the reference is handed to it
        // (`take_out` answers `None`), or it finds no fb at all.
        let handle = fb_refs::take_out(&mut state, fb_id, FbRetired::Removed);
        (handle, on_crtc)
    };
    // Outside the lock, and only once the fb is really gone: this is the fb's
    // half of the GEM object's lifetime. For a dumb buffer the `fb_backing`
    // `Arc` was it; for a nouveau object it is this, and if the client has
    // already closed its own handle then dropping it here is what finally
    // returns the memory to the RM -- the `RMFB` that Linux frees on too.
    // Unless the display engine still reads it: then the reference is the
    // scanout pin's, and the last unpin drops it, Linux's plane state holding
    // its own reference until `cleanup_planes`.
    if let Some(handle_id) = handle_to_drop {
        fb_drop_gem_ref(handle_id);
    }
    Some(on_crtc)
}

/// [`rmfb_for`] for the kernel's own teardown paths, which own everything.
pub fn rmfb(fb_id: u32) -> bool {
    rmfb_for(fb_id, 0)
}

/// Native mode of the primary framebuffer display: `(width, height, pitch)`.
pub fn display_mode() -> Option<(u32, u32, u32)> {
    let info = primary_display()?.info();
    Some((info.width, info.height, info.pitch()))
}

/// Bind a framebuffer to the panel's CRTC (the value reported back by GETCRTC).
pub fn set_crtc_fb(_crtc_id: u32, fb_id: u32) {
    #[cfg(test)]
    test_globals::assert_held("drm::CRTC_FB");
    set_crtc_fb_on(PANEL_CARD, fb_id);
}

/// The framebuffer [`set_crtc_fb`] last bound — what `GETCRTC` reports.
pub fn crtc_fb() -> u32 {
    crtc_fb_on(PANEL_CARD)
}

/// [`set_crtc_fb`] on `card`'s CRTC.
pub fn set_crtc_fb_on(card: u32, fb_id: u32) {
    #[cfg(test)]
    test_globals::assert_held("drm::CRTC_FB");
    let drops = {
        let mut state = DRM_STATE.lock();
        state.crtc_fb.set(card, fb_id);
        // The CRTC let go of what it showed: a framebuffer kept only for it
        // (closed by its file meanwhile) goes now.
        fb_refs::reap_closed(&mut state)
    };
    fb_refs::drop_refs(drops);
}

/// [`crtc_fb`] of `card`'s CRTC.
pub fn crtc_fb_on(card: u32) -> u32 {
    DRM_STATE.lock().crtc_fb.get(card)
}

/// Rows per [`blit_chunked`] band. 128 rows is ~2 MiB at 1920-wide ARGB —
/// large enough to amortize the intr_off/intr_on overhead on real hardware
/// (where WC framebuffer writes are fast) while still keeping each band well
/// under a timer tick.
const BLIT_CHUNK_ROWS: u32 = 128;

/// Rows per blit band, for a test that has to put a write INSIDE a copy: the
/// band boundary is the only place a test can get between two chunks, so a test
/// that hardcoded 128 would quietly stop testing anything the day this constant
/// moves.
#[cfg(test)]
pub(crate) fn blit_chunk_rows_for_test() -> u32 {
    BLIT_CHUNK_ROWS
}

mod ce_repack;
use ce_repack::ce_repack_to_staging;

/// Blit `pixels` (row-major, `src_stride` u32s per row, already offset so
/// `pixels[0]` is the rectangle's top-left) into `display` at
/// `(dst_x, dst_y)`, `width`x`height`, in horizontal bands with interrupts
/// re-enabled between bands.
///
/// IRQs nest on the coroutine stack, so any single blit must run with
/// interrupts fully off end-to-end — that's what stopped the nested-IRQ
/// coroutine-stack overflow (`rip=0x3` / `[rsp0]=0x13486`) seen at labwc
/// bring-up (APIC timer -> xHCI EventListener / DRM timer re-entering
/// mid-scanout). But holding IF clear for an entire full-frame copy means
/// every timer tick, keyboard IRQ and xHCI completion queues up behind it,
/// which was a visible chunk of the "labwc feels slow" gap versus Linux.
/// Chunking bounds the continuous interrupts-off window to one band — pending
/// IRQs are serviced promptly between bands — while each individual blit
/// still runs fully protected, preserving the original crash fix.
fn blit_chunked(
    display: &Arc<dyn DisplayScheme>,
    dst_x: u32,
    dst_y: u32,
    pixels: &[u32],
    src_stride: usize,
    width: u32,
    height: u32,
) {
    let mut row = 0u32;
    while row < height {
        let band_h = BLIT_CHUNK_ROWS.min(height - row);
        let src_off = (row as usize) * src_stride;
        if src_off >= pixels.len() {
            break;
        }
        let irq_on = kernel_hal::interrupt::intr_get();
        if irq_on {
            kernel_hal::interrupt::intr_off();
        }
        display.blit_from(
            dst_x,
            dst_y + row,
            &pixels[src_off..],
            src_stride,
            width,
            band_h,
        );
        if irq_on {
            kernel_hal::interrupt::intr_on();
        }
        row += band_h;
    }
}

/// Offers the frame to each registered DRM driver until one takes it, best CE
/// presenter first: the console GPU, then everyone else. Returns whether any
/// driver took it.
///
/// The order matters because the two copies are not equivalent. A console GPU
/// writes its OWN framebuffer, so the copy stays inside the card. A compute
/// GPU writes the console card's BAR1 across PCIe peer-to-peer, which is
/// slower and only works while ACS/IOMMU let P2P through. Registration order
/// picked neither on purpose: `register_driver` does `insert(0)`, so the list
/// is simply the reverse of the PCI probe order and whichever card happened to
/// be probed last won.
///
/// This changes nothing unless a console GPU is actually state-loaded, which
/// only happens with `nvidia.console_gpu` or a manual `/proc/gpustep14` -- a
/// cold console GPU declines every CE call regardless of where it sits in the
/// list. It is also written for any number of cards: N compute GPUs keep their
/// relative order behind the console one.
///
/// Two filtered passes over the device list rather than a sorted copy, because
/// this runs on the per-frame present path and must not allocate. The read
/// guard is held across the calls, exactly as the plain
/// `for d in all_drm().as_vec().iter()` loops it replaced did.
fn ce_try_in_order(
    in_vram: bool,
    mut try_one: impl FnMut(&Arc<dyn zcore_drivers::scheme::DrmScheme>) -> bool,
) -> bool {
    // The cards a process drives (`udrv-nvidia`'s) are not in the kernel's
    // device list; each takes its place by the same rule, after its own.
    // Behind an IOMMU, only for a frame in VRAM (`in_vram`).
    let served = crate::fs::devfs::served::card::ce_snapshot(in_vram);
    let served = served.iter().flatten();
    let all = kernel_hal::drivers::all_drm();
    let all = all.as_vec();
    let con = |d: &&Arc<dyn zcore_drivers::scheme::DrmScheme>| d.is_console_gpu();
    all.iter().filter(con).any(&mut try_one)
        || served.clone().filter(con).any(&mut try_one)
        || all.iter().filter(|d| !d.is_console_gpu()).any(&mut try_one)
        || served.filter(|d| !d.is_console_gpu()).any(&mut try_one)
}

/// FromDevice clflush of the CPU-mapped GEM span covering a scanout damage
/// rect (including pitch padding between the first and last pixel). Needed
/// only when the CPU will *read* the buffer (CPU blit / CE staging repack).
fn dma_sync_scanout_src_from_device(
    vaddr: usize,
    fb_size: usize,
    src_stride: usize,
    blit_x: u32,
    blit_y: u32,
    blit_w: u32,
    blit_h: u32,
) {
    let sync_start_px = (blit_y as usize)
        .saturating_mul(src_stride)
        .saturating_add(blit_x as usize);
    let sync_end_px = (blit_y as usize)
        .saturating_add((blit_h as usize).saturating_sub(1))
        .saturating_mul(src_stride)
        .saturating_add(blit_x as usize)
        .saturating_add(blit_w as usize);
    if sync_end_px <= sync_start_px {
        return;
    }
    let byte_off = sync_start_px.saturating_mul(4).min(fb_size);
    let byte_len = sync_end_px
        .saturating_sub(sync_start_px)
        .saturating_mul(4)
        .min(fb_size.saturating_sub(byte_off));
    zcore_drivers::utils::dma_sync::dma_sync_wb_from_device(vaddr + byte_off, byte_len);
}

/// The half-open run of pixels [`dma_sync_scanout_src_from_device`] invalidates
/// for `(x, y, w, h)`, so a caller can ask whether a read it is about to do is
/// already covered.
///
/// It is ONE contiguous run — the first row's left edge to the last row's right
/// edge — not a set of rows, because that is what that function flushes: every
/// byte in between, pitch padding and all. So a rectangle is covered exactly
/// when its own first and last byte both fall inside the run.
fn sync_run_px(stride_px: usize, x: u32, y: u32, w: u32, h: u32) -> Option<(usize, usize)> {
    if stride_px == 0 || w == 0 || h == 0 {
        return None;
    }
    let start = (y as usize)
        .saturating_mul(stride_px)
        .saturating_add(x as usize);
    let end = (y as usize)
        .saturating_add(h as usize - 1)
        .saturating_mul(stride_px)
        .saturating_add(x as usize)
        .saturating_add(w as usize);
    (end > start).then_some((start, end))
}

/// Bytes [`dma_sync_scanout_src_from_device`] invalidates for `(x, y, w, h)` --
/// the whole contiguous run, pitch padding and all -- so the klog can say what
/// the flush cost next to what the blit needed.
fn sync_span_bytes(stride_px: usize, x: u32, y: u32, w: u32, h: u32) -> usize {
    sync_run_px(stride_px, x, y, w, h).map_or(0, |(s, e)| e.saturating_sub(s).saturating_mul(4))
}

/// Bytes the blit actually READS out of that run: the rectangle, and nothing
/// between its rows.
///
/// The two numbers are equal for a full frame and diverge sharply for a damage
/// box, because the run spans every byte from the first row's left edge to the
/// last row's right edge. A 200x180 popup in a 1920-pitch framebuffer reads
/// 144 KiB and flushes 1.38 MiB -- and until now nothing said so, because the
/// present's own timing line was behind `if rect.is_none()` and a
/// damage-clipped present never printed at all. Whether that ratio is worth
/// paying for is a question about a real machine, so the numbers go in the log
/// rather than into a rewrite nothing here can measure.
fn blit_read_bytes(w: u32, h: u32) -> usize {
    (w as usize).saturating_mul(h as usize).saturating_mul(4)
}

/// `(x, y, w, h)` clipped the way [`cursor_blit::gem_rect_rows`] clips
/// before it touches a line, so "what would be invalidated" and "what is
/// already invalidated" are compared in the same coordinates. `None` means the
/// rectangle falls entirely outside the buffer and nothing would be read.
fn clip_rect_for_read(
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    clip_w: u32,
    clip_h: u32,
) -> Option<(u32, u32, u32, u32)> {
    // Widened to i64 before anything is added. `w`/`h` are `u32`, and casting
    // one to `i32` wraps it negative past `i32::MAX` -- which `clamp` then
    // turns into an empty rect, i.e. "nothing will be read", the answer that
    // SKIPS the flush. Wrong direction for a value that decides whether a read
    // is safe, so the cast that could produce it is gone. Every input fits i64
    // (`x`/`y` are i32, the rest u32), so nothing here can overflow.
    let x0 = (x as i64).max(0);
    let y0 = (y as i64).max(0);
    let x1 = (x as i64 + w as i64).clamp(0, clip_w as i64);
    let y1 = (y as i64 + h as i64).clamp(0, clip_h as i64);
    (x1 > x0 && y1 > y0).then(|| (x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32))
}

/// Has this present already invalidated every byte the cursor blend is about
/// to read?
///
/// `blit` is the region the present copied, `cpu_src_synced` says whether it
/// ran [`dma_sync_scanout_src_from_device`] over it at all, and `read` is the
/// window [`blit_cursor_patch`] will read — x already widened by
/// [`expand_x_for_wc`], because that is what it reads, not what it was asked
/// for.
///
/// A full-frame present covers the pointer wherever it is. A damage-clipped
/// one covers only its own box's rows, which is why this has to be asked
/// rather than assumed.
fn cursor_read_is_synced(
    src_stride: usize,
    blit: (u32, u32, u32, u32),
    cpu_src_synced: bool,
    read: (i32, i32, u32, u32),
    clip_w: u32,
    clip_h: u32,
) -> bool {
    let read = match clip_rect_for_read(read.0, read.1, read.2, read.3, clip_w, clip_h) {
        // None of the pointer lands in the buffer, so nothing will be read.
        None => return true,
        Some(r) => r,
    };
    if !cpu_src_synced {
        return false;
    }
    let Some((s0, s1)) = sync_run_px(src_stride, blit.0, blit.1, blit.2, blit.3) else {
        return false;
    };
    // `is_some_and`, not `is_none_or`: `read` is already known non-empty, so
    // the `None` arm is only reachable if the run cannot be computed at all,
    // and the answer to "I cannot tell" is "flush", never "covered". Every
    // unknown in this function has to fall the same way -- a needless flush of
    // a 64x64 window costs microseconds, a skipped one puts stale pixels on
    // the screen.
    sync_run_px(src_stride, read.0, read.1, read.2, read.3)
        .is_some_and(|(c0, c1)| c0 >= s0 && c1 <= s1)
}

/// Take a framebuffer's geometry AND a reference that keeps its memory alive for
/// as long as the returned guard lives.
///
/// The present path copies `DrmFramebuffer` out of `DRM_STATE` (it is `Copy`),
/// drops the lock, and then blits from `phys_addr` for anything between a
/// millisecond and ~100 ms, re-enabling interrupts between bands. It held no
/// reference at all while doing that, so a concurrent `rmfb` -- or a process
/// exit -- could drop the last `Arc<VmObject>`, hand the frames back to the
/// allocator, and let the in-flight blit read memory that now belongs to
/// somebody else. `release_process`'s comment argued the process's mappings are
/// already gone by then, which covers userspace writers but says nothing about a
/// kernel blit in flight on another CPU.
///
/// The second element is that reference. It is `None` when the backing is a
/// nouveau GEM object, which has no `VmObject` to take a reference on -- that
/// case is covered instead by retiring the framebuffer when the GEM object is
/// freed (see [`retire_framebuffers_for_handle`]), which closes the window from
/// the other end.
fn snapshot_fb_for_present(
    fb_id: u32,
) -> Option<(DrmFramebuffer, Option<Arc<VmObject>>, Option<ScanoutGemRef>)> {
    let state = DRM_STATE.lock();
    let fb = *state.framebuffers.iter().find(|f| f.id == fb_id)?;
    let backing = state
        .fb_backing
        .iter()
        .find(|(id, _)| *id == fb_id)
        .map(|(_, vmo)| vmo.clone());

    let gem_ref = if fb.gem_handle_id >= zcore_drivers::scheme::gem_mmap::DRIVER_HANDLE_BASE {
        // Acquire while DRM_STATE still protects the framebuffer lookup:
        // removal cannot drop the framebuffer's holder between the snapshot
        // and this independent reference. If a Nouveau GEM is no longer
        // tracked, refuse the snapshot rather than read its stale PA.
        zcore_drivers::scheme::gem_mmap::add_ref(fb.gem_handle_id, KMS_SCANOUT_HOLDER)?;
        Some(ScanoutGemRef {
            handle_id: fb.gem_handle_id,
        })
    } else {
        None
    };

    Some((fb, backing, gem_ref))
}

/// How many retired framebuffer ids [`DrmState::fb_retirements`] remembers.
/// A double-buffered swapchain retires two per recreate, so sixteen covers
/// several recreates -- far enough back to still cover the id a stuck
/// compositor keeps re-presenting, and small enough to stay a fixed cost.
const FB_RETIRE_HISTORY: usize = 16;

/// What took a framebuffer away. See `DrmState::fb_retirements`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FbRetired {
    /// The client asked, with `RMFB`/`CLOSEFB`. Its own doing.
    Removed,
    /// `GEM_CLOSE` on the nouveau handle underneath it took it with the
    /// memory (see [`retire_framebuffers_for_handle`]). The client was never
    /// told, and on Linux this would not have happened at all.
    HandleClosed,
    /// The owning process exited and the sweep in [`release_process`] took it.
    ProcessExited,
}

impl FbRetired {
    /// Short text for the console line.
    pub fn as_str(self) -> &'static str {
        match self {
            FbRetired::Removed => "RMFB/CLOSEFB by the client",
            FbRetired::HandleClosed => "GEM_CLOSE of the nouveau handle under it",
            FbRetired::ProcessExited => "the owning process exited",
        }
    }
}

/// Remember that `fb_id` is gone, and why. Caller holds the `DRM_STATE` lock.
fn note_fb_retired(state: &mut DrmState, fb_id: u32, why: FbRetired) {
    if state.fb_retirements.len() >= FB_RETIRE_HISTORY {
        state.fb_retirements.pop_front();
    }
    state.fb_retirements.push_back((fb_id, why));
    // Every one of the three ways a framebuffer goes away comes through here --
    // `RMFB`, a GEM handle closing under a live fb, and a process exiting -- so
    // this is where "the panel carries this id" stops being true. Ids are handed
    // out again, and a new buffer landing on a retired number must not inherit
    // it. See [`panel_state`].
    forget_panel_fb(fb_id);
}

/// What took `fb_id` away, if it is one of the last `FB_RETIRE_HISTORY` to
/// go. `None` means it was never a framebuffer of ours (or went long ago).
pub fn fb_retired_reason(fb_id: u32) -> Option<FbRetired> {
    DRM_STATE
        .lock()
        .fb_retirements
        .iter()
        .rev()
        .find(|(id, _)| *id == fb_id)
        .map(|(_, why)| *why)
}

// `PresentError` and the display flush that can produce one, in a file of
// their own for this one's size ceiling (`xtask tamano`).
mod present_error;
use present_error::flush_display;
pub use present_error::{PresentError, FLUSH_FAILS};

/// Copy a framebuffer's pixels to the hardware display ("scan out").
///
/// Used by the software KMS path (no GPU driver): the dumb buffer is contiguous
/// physical memory, which we map and blit into the display framebuffer.
pub fn scanout(fb_id: u32) -> bool {
    scanout_region(fb_id, None)
}

/// Write-combining GOP/BAR1 combines stores into 64-byte PCIe bursts (16 XRGB
/// pixels). A blit whose left/right edge sits mid-line flushes a stale combine
/// buffer into neighbouring pixels — leftover squares and stripes. Expand `x`/`w`
/// to those 16-pixel boundaries; `limit` is the largest X that is safe to write
/// (visible width, or the pitch in pixels so the right-edge tail can land in
/// off-screen padding).
/// How far right a blit of the CRTC framebuffer may go, in pixels: the limit
/// every read of it is bounded by, and the one [`expand_x_for_wc`] widens up to.
///
/// One function because four places asked it and they did not all agree. Three
/// spelled it `min(src_stride, display_pitch_px).max(fw)` and one added a
/// `.min(src_stride)` with a paragraph explaining why -- and none of them asked
/// the question that decides it, which is whether the image covers the screen.
///
/// When it does, widening past the visible width lands in the DISPLAY's
/// off-screen scanline padding. That is legitimate and deliberate: it completes
/// the last write-combining buffer instead of flushing it half-full, and nobody
/// can see those columns. The only bound is the row itself -- past `src_stride`
/// is the next row's leftmost pixel, and a pointer whose tail appears on the far
/// left of the line below is the visible form of that off-by-one.
///
/// When it does NOT -- a client framebuffer narrower than the mode -- the
/// columns past its right edge are on the screen and the image has nothing to
/// put in them. Widening to the stride there read the framebuffer's own row
/// padding, and past that the next row's pixels, and painted both onto the
/// visible screen: a shifted square trailing the pointer, which is exactly what
/// the cursor patch's comment says it clips to `fb_width` to prevent. It clipped
/// `y` and never clipped `x`.
///
/// `image_width >= display_width` is how "the image covers the screen" is asked,
/// and callers pass whichever width they hold: the framebuffer's own, or the
/// `min` of it and the display's. Both answer the same question, because the min
/// equals the display width exactly when the framebuffer is at least as wide.
///
/// It must be ONE value per present, too, not recomputed per caller:
/// [`cursor_read_is_synced`] is told the window the blend will read and compares
/// it against what the present invalidated. Two callers deriving that limit
/// differently makes it answer about a window nobody reads -- and the way it
/// falls is "covered", which skips the flush.
fn image_pitch_px(
    src_stride: usize,
    display_pitch_px: u32,
    display_width: u32,
    image_width: u32,
) -> u32 {
    if image_width >= display_width {
        (src_stride as u32).min(display_pitch_px)
    } else {
        image_width
    }
}

fn expand_x_for_wc(x: u32, w: u32, limit: u32) -> (u32, u32) {
    const WC_PX: u32 = 16;
    if w == 0 || limit == 0 {
        return (x.min(limit), 0);
    }
    let x0 = x - (x % WC_PX);
    let x1 = x.saturating_add(w).min(limit);
    let x1 = ((x1.saturating_add(WC_PX - 1) / WC_PX) * WC_PX).min(limit);
    (x0, x1.saturating_sub(x0))
}

/// Like [`scanout`], but when `rect` (`x, y, width, height`, in the
/// framebuffer's own coordinates) is given, blits only that region instead of
/// the whole frame.
///
/// `DRM_IOCTL_MODE_DIRTYFB` uses this so the GOP keeps pixels the client did
/// not repaint — a software-KMS swapchain often has only the damage boxes
/// drawn, and copying the rest smears stale tiles onto the screen. `None`
/// (page-flip / modeset) always repaints everything. A `rect` that lies wholly
/// outside the framebuffer draws NOTHING and reports success -- the same answer
/// `drm_atomic_helper_damage_iter_next` gives for a clip whose intersection with
/// the plane's source is empty; it is not a request to repaint the frame. The
/// promotion of a box onto a framebuffer the panel does not carry happens before
/// this, in [`present_now_checked`] -- see [`panel_state`]. Horizontal edges are
/// expanded to 64-byte WC lines.
pub fn scanout_region(fb_id: u32, rect: Option<(u32, u32, u32, u32)>) -> bool {
    scanout_region_checked(fb_id, rect).is_ok()
}

/// [`scanout_region`], but naming the reason it could not put pixels on the
/// screen instead of collapsing every one of them to `false`. See
/// [`PresentError`] for why the ioctl arms need the distinction.
pub fn scanout_region_checked(
    fb_id: u32,
    rect: Option<(u32, u32, u32, u32)>,
) -> Result<(), PresentError> {
    // `_backing` is held for the whole function on purpose: it is what stops a
    // concurrent RMFB or process exit from freeing the frames under the blit.
    let (fb, _backing, _gem_ref) = match snapshot_fb_for_present(fb_id) {
        Some(v) => v,
        None => {
            warn!("[drm] scanout: fb_id={} not found", fb_id);
            return Err(PresentError::NoSuchFb);
        }
    };
    // Before the display, because this one is the framebuffer's OWN defect and
    // holds whether or not anything is plugged in: a fb with no backing can
    // never present, on any display. Checking the display first reported the
    // environment when the buffer was the problem.
    if fb.phys_addr == 0 || fb.size == 0 {
        // Once: a framebuffer that ADDFB2 registered with no backing (phys 0 /
        // size 0) can never present. Silent before, so "nothing on screen"
        // named nothing; now it points straight at the unresolved buffer.
        if !SCANOUT_NULL_LOGGED.swap(true, Ordering::Relaxed) {
            warn!(
                "[drm] scanout: fb={} has no backing (phys={:#x} size={}) -- nothing to present",
                fb_id, fb.phys_addr, fb.size
            );
        }
        return Err(PresentError::NoBacking);
    }
    // A tiled framebuffer, with nothing here that can untile it. Refusing is
    // the whole point: `ADDFB2` accepted it (the modifier names a layout this
    // GPU really produces), but the copy below walks rows of `pitch` bytes,
    // and walking a block-linear surface that way paints the desktop with
    // garbage rather than failing. See `scanout_modifiers_enabled`.
    if fb.layout != ScanoutLayout::Linear {
        if !SCANOUT_TILED_LOGGED.swap(true, Ordering::Relaxed) {
            kernel_hal::klog_warn!(
                "[drm] scanout: fb={} is {:?} -- declining the present so the client \
                 falls back to linear (no block-linear copy path yet)",
                fb_id,
                fb.layout
            );
        }
        return Err(PresentError::UnsupportedLayout);
    }
    let display = match primary_display() {
        Some(d) => d,
        None => {
            warn!("[drm] scanout: no display -- software_kms inactive, nothing to blit to");
            return Err(PresentError::NoDisplay);
        }
    };
    // Log the first scanout so a console photo confirms pixels are flowing.
    if !SCANOUT_LOGGED.swap(true, Ordering::Relaxed) {
        warn!(
            "[drm] scanout: fb={} {}x{} pitch={} phys={:#x} -> display {}x{}",
            fb_id,
            fb.width,
            fb.height,
            fb.pitch,
            fb.phys_addr,
            display.info().width,
            display.info().height
        );
    }
    let info = display.info();
    let vaddr = phys_to_virt(fb.phys_addr as usize);
    // SAFETY: the buffer is contiguous physical memory of `fb.size` bytes,
    // identity-mapped into the kernel's physmap window at `vaddr`.
    let pixels = unsafe { core::slice::from_raw_parts(vaddr as *const u32, fb.size / 4) };
    let src_stride = (fb.pitch / 4) as usize;
    let fb_width = fb.width.min(info.width);
    let fb_height = fb.height.min(info.height);
    // Pitch in pixels is the WC-safe right limit: writing the padding after
    // `fb_width` is off-screen but completes the last combine buffer.
    let pitch_px = src_stride.min((info.pitch() / 4) as usize) as u32;
    let (blit_x, blit_y, blit_w, blit_h) = match rect {
        Some((x, y, w, h)) => {
            let x = x.min(fb_width);
            let y = y.min(fb_height);
            let w = w.min(fb_width.saturating_sub(x));
            let h = h.min(fb_height.saturating_sub(y));
            let (x, w) = expand_x_for_wc(x, w, pitch_px);
            (x, y, w, h)
        }
        None => {
            let (x, w) = expand_x_for_wc(0, fb_width, pitch_px);
            (x, 0, w, fb_height)
        }
    };
    if blit_w == 0 || blit_h == 0 {
        return Ok(());
    }
    let src_off = (blit_y as usize)
        .saturating_mul(src_stride)
        .saturating_add(blit_x as usize);
    let t0 = kernel_hal::timer::timer_now();
    let mut sync_elapsed = Duration::ZERO;
    let mut cpu_src_synced = false;
    let gem_cpu_mapped = zcore_drivers::scheme::gem_mmap::lookup(fb.gem_handle_id).is_some();
    // A buffer in VRAM behind BAR1 (`nvidia.gem_vram`). Only the pitched
    // copy below knows to read it as VRAM; the flat one would read the card's
    // own BAR1 back over PCIe.
    let in_vram = zcore_drivers::scheme::gem_mmap::is_device_memory(fb.gem_handle_id);

    // CE-offloaded present: copy the frame (sysmem) into the scanout FB (the
    // console GPU's VRAM) with a GPU copy engine instead of CPU stores over
    // PCIe — on real hardware the console GPU's BAR1 serves CPU stores at a
    // measured 42 MB/s even through a verified write-combining mapping
    // (~99 ms/frame, the 7-11 FPS desktop), while GPU-initiated writes burst
    // at PCIe speed.
    //
    // A damage rect takes the pitched 2D path, which walks rows at a stride
    // and now also takes a destination offset, so the engine can write just
    // the damaged region. This used to be full-frame only (`rect.is_none()`),
    // which inverted the economics of the whole present path: the cheap case
    // — a small damage box — was handed to the CPU, and the expensive one to
    // the GPU. The flat copy still needs a full frame, because it copies from
    // the buffer's start with no stride at all.
    //
    // OPT-IN: gated on `nvidia.cepresent` (see CE_PRESENT_ENABLED) — the CE
    // DMA per present destabilized the desktop on real hardware once, so the
    // default present is still the CPU blit (ce_present wedges itself off on
    // the first confirmed failure).
    //
    // Cache sync vs. CE-direct: `dma_sync_wb_from_device` is a clflush of the
    // whole GEM (~4.2 MB, milliseconds). That exists so a CPU *read* of the
    // WB physmap alias sees GPU-rendered pixels (CPU blit / CE staging
    // repack). CE-direct (`ce_present_2d_pitched` or flat `ce_present` from
    // `fb.phys_addr`) DMAs from physical sysmem itself and does not consult
    // the CPU cache, so the full FromDevice is wasted. NVK writes the GEM via
    // the GPU, not CPU-mapped WB stores, so a ToDevice clflush is not needed
    // either (that would be the same 4.2 MB cost). Skip both; if CE frames
    // look stale, restore a sync here — the present klog's `sync Xus` is the
    // tell (should be ~0 on CE-direct).
    let mut blitted_by_ce = false;
    // `(bands, skipped)` when the unchanged-band skip drove this present's copy.
    let mut skip_report: Option<(usize, usize)> = None;
    if CE_PRESENT_ENABLED.load(Ordering::Relaxed) {
        // Byte offsets of the damaged region in each buffer. Both are zero for
        // a full-frame present, which is exactly the old behaviour.
        let src_byte_off = (blit_y as u64)
            .saturating_mul(fb.pitch as u64)
            .saturating_add((blit_x as u64).saturating_mul(4));
        let dst_byte_off = (blit_y as u64)
            .saturating_mul(info.pitch as u64)
            .saturating_add((blit_x as u64).saturating_mul(4));
        // The flat path has no stride and no destination offset, so it can
        // only serve a full frame with matching pitches.
        let flat_ok = rect.is_none() && fb.pitch == info.pitch && !in_vram;
        if !flat_ok {
            // Pitched 2D CE path: the GPU copy engine reads directly from the
            // source buffer at fb.pitch and writes into the scanout FB at
            // info.pitch — no CPU staging repack.  On the common dual-RTX case
            // (client pitch 5504 → GOP scanout pitch 8192) this eliminates the
            // slow CPU reads from the uncached BAR1-backed source buffer.
            //
            // Fallback chain: 2D fails (CE_PRESENT_WEDGED latched) →
            // FromDevice + repack+flat CE → CPU blit.
            let row_bytes = (blit_w as usize).saturating_mul(4) as u32;
            let src_pa = fb.phys_addr.saturating_add(src_byte_off);
            blitted_by_ce = ce_try_in_order(in_vram, |d| {
                d.ce_present_2d_pitched(
                    src_pa,
                    fb.pitch,
                    dst_byte_off,
                    info.pitch,
                    row_bytes,
                    blit_h,
                )
            });
            // Fallback: CPU reads the GEM, so FromDevice first, then repack
            // into staging at scanout pitch and flat CE.
            //
            // Full frames only. The repack lands the rows at the start of the
            // staging buffer and the flat CE copies them to the start of the
            // scanout FB, so with a damage rect it would paint the damaged
            // region in the top-left corner of the screen. A rect that cannot
            // take the 2D path falls through to the CPU blit, which does
            // honour it.
            if !blitted_by_ce && rect.is_none() {
                if gem_cpu_mapped {
                    let ts = kernel_hal::timer::timer_now();
                    dma_sync_scanout_src_from_device(
                        vaddr, fb.size, src_stride, blit_x, blit_y, blit_w, blit_h,
                    );
                    sync_elapsed = kernel_hal::timer::timer_now().saturating_sub(ts);
                    cpu_src_synced = true;
                }
                let (ce_src_pa, ce_size) = ce_repack_to_staging(
                    pixels,
                    fb.phys_addr,
                    src_stride,
                    info.pitch as usize,
                    (info.width as usize).saturating_mul(4),
                    blit_w,
                    blit_h,
                )
                .unwrap_or((0, 0));
                if ce_src_pa != 0 && ce_size != 0 {
                    blitted_by_ce = ce_try_in_order(false, |d| d.ce_present(ce_src_pa, ce_size));
                }
            }
        } else {
            // Flat CE path: pitches match, a single flat copy covers the frame.
            let ce_src_pa = fb.phys_addr;
            let ce_size = (info.pitch as u64) * (blit_h as u64);
            blitted_by_ce = ce_try_in_order(false, |d| d.ce_present(ce_src_pa, ce_size));
        }
        if !blitted_by_ce && !CE_NO_TAKER_LOGGED.swap(true, Ordering::Relaxed) {
            // Every GPU declined (wedged, not state-loaded, or no boot FB):
            // cepresent is set but the CPU is still doing the copy, and
            // until now that degradation was completely silent. The
            // per-GPU reason is one-shot-logged by `ce_present` itself.
            kernel_hal::klog_warn!(
                "[drm] CE-offload present enabled but NO GPU took the copy -- CPU blit \
                 (see [NVIDIA] ce_present lines for the reason)"
            );
        }
    }
    if blitted_by_ce {
        // A copy engine wrote the panel, not the band skip, so what the skip
        // remembers about those rows is no longer what the panel holds. No test
        // covers this one: taking the CE path needs a state-loaded GPU, so it is
        // the same untestable half as the fence wait's -- and the rule it follows
        // is the one every other writer of the panel follows.
        panel_bands_reset();
    }
    if !blitted_by_ce {
        // CPU reads the GEM through the WB physmap alias. Without FromDevice,
        // stale lines from the previous frame stay resident and the screen
        // stops repainting. (MOVNTDQA does not lift this: non-temporal loads
        // only bypass the cache on WC memory, not on this WB alias.)
        if gem_cpu_mapped && !cpu_src_synced {
            let ts = kernel_hal::timer::timer_now();
            dma_sync_scanout_src_from_device(
                vaddr, fb.size, src_stride, blit_x, blit_y, blit_w, blit_h,
            );
            sync_elapsed = kernel_hal::timer::timer_now().saturating_sub(ts);
            cpu_src_synced = true;
        }
        // Armed by `drm.present_probe` only: what the pixels looked like going
        // in, so the read after the blit can say whether anybody else was
        // writing them at the same time. See [`PRESENT_PROBE`].
        let probe_before = if present_probe_enabled() || present_repair_enabled() {
            probe_bands(
                pixels,
                src_stride,
                blit_x,
                blit_y,
                blit_w,
                blit_h,
                PROBE_ROW_STEP,
            )
        } else {
            None
        };
        // Banded blit with IRQs briefly re-enabled between bands — see
        // [`blit_chunked`]. Honours a DIRTYFB damage rect when present.
        //
        // Armed by `drm.present_skip`, and only for a whole frame: the bands the
        // panel already holds are left alone. A damage box is already the
        // client's own answer to the same question, and mixing the two would have
        // the skip's state describe rows a box never touched. See
        // [`PRESENT_SKIP`].
        if src_off < pixels.len() {
            if present_skip_enabled() && rect.is_none() {
                skip_report = Some(blit_chunked_skipping(
                    &display,
                    blit_x,
                    blit_y,
                    &pixels[src_off..],
                    src_stride,
                    blit_w,
                    blit_h,
                ));
            } else {
                // Anything the skip did not drive wrote rows it does not know
                // about, so what it remembers about the panel stops being true.
                panel_bands_reset();
                blit_chunked(
                    &display,
                    blit_x,
                    blit_y,
                    &pixels[src_off..],
                    src_stride,
                    blit_w,
                    blit_h,
                );
            }
        }
        if let Some(before) = probe_before {
            // Invalidate before reading again, or the second read is served
            // from the very lines the first one pulled in and the answer is
            // always "unchanged" -- which is the answer that hides the defect.
            if gem_cpu_mapped {
                dma_sync_scanout_src_from_device(
                    vaddr, fb.size, src_stride, blit_x, blit_y, blit_w, blit_h,
                );
            }
            let after = probe_bands(
                pixels,
                src_stride,
                blit_x,
                blit_y,
                blit_w,
                blit_h,
                PROBE_ROW_STEP,
            );
            // Where the SOURCE was already black, reported whether or not
            // anything changed. See [`ZeroExtent`]: this is the line that says
            // which side of the handover a black rectangle came from, and the
            // band mask cannot say it because black in both reads differs in
            // neither.
            {
                let z = before.zero;
                // Every read counts here, both answers, so this stays the
                // "how many reads happened" number it always was.
                ZERO_REPORTS.fetch_add(1, Ordering::Relaxed);
                match z.bbox() {
                    // The frame carries black: a new fact every time, because
                    // its box says where on screen to look. Full budget.
                    Some((zx, zy, zw, zh)) => {
                        let n = ZERO_FOUND_REPORTS.fetch_add(1, Ordering::Relaxed);
                        let (report, last) = report_decision(n, MAX_PROBE_REPORTS);
                        if report {
                            #[cfg(test)]
                            BLACK_SOURCE_LINES.fetch_add(1, Ordering::Relaxed);
                            kernel_hal::klog_info!(
                                "[drm] present source: fb {} window {}x{}+{}+{} -- {} of {} \
                                 sampled pixels are already 0x00000000 in the buffer the client \
                                 handed over, inside {}x{}+{}+{} of the window{}",
                                fb_id,
                                blit_w,
                                blit_h,
                                blit_x,
                                blit_y,
                                z.zeros,
                                z.sampled,
                                zw,
                                zh,
                                zx,
                                zy,
                                // Same lie as the one below, on this side:
                                // what runs out here is the budget for frames
                                // that carry black, and the black-free baseline
                                // may still have its line to write.
                                if last {
                                    " (further frames carrying black will not be \
                                     reported; a black-free frame still gets its \
                                     baseline line if it has not had it yet)"
                                } else {
                                    ""
                                }
                            );
                        }
                    }
                    // No black anywhere in the source. Worth saying once, and
                    // then it is the same sentence about a different frame.
                    None => {
                        let n = ZERO_CLEAN_REPORTS.fetch_add(1, Ordering::Relaxed);
                        let (report, last) = report_decision(n, MAX_CLEAN_SOURCE_REPORTS);
                        if report {
                            #[cfg(test)]
                            CLEAN_SOURCE_LINES.fetch_add(1, Ordering::Relaxed);
                            kernel_hal::klog_info!(
                                "[drm] present source: fb {} window {}x{}+{}+{} -- not one of {} \
                                 sampled pixels is 0x00000000, so any black on screen was NOT \
                                 handed over black{}",
                                fb_id,
                                blit_w,
                                blit_h,
                                blit_x,
                                blit_y,
                                z.sampled,
                                // NOT "no further source reports": the frames
                                // that carry black keep their own budget, and a
                                // reader who is told the reporting stopped here
                                // stops waiting for the line that matters.
                                if last {
                                    " (further black-free frames will not be reported; frames \
                                     that DO carry black still will)"
                                } else {
                                    ""
                                }
                            );
                        }
                    }
                }
            }
            // And the one the source line above cannot answer: black that was
            // NOT in the first read and IS in the second. The copy ran between
            // them, so this black was handed over -- just after we had already
            // looked. See [`ZERO_GREW_REPORTS`].
            if let Some(a) = after.as_ref() {
                // The box is every zero pixel of the SECOND read, not only the
                // new ones: the reads are summarised per band, so which
                // individual pixel turned black is not recoverable. The line
                // says so rather than let the box be read as the new black
                // alone.
                //
                // Matched on rather than unwrapped with a fallback: `bbox` is
                // `Some` exactly when `zeros > 0`, which this comparison already
                // guarantees, so a fallback box could never print -- and if it
                // somehow did, `0x0+0+0` reads as a real zero-sized region and
                // would be a lie in a diagnostic. No branch, no lie.
                if let Some((zx, zy, zw, zh)) =
                    a.zero.bbox().filter(|_| a.zero.zeros > before.zero.zeros)
                {
                    let n = ZERO_GREW_REPORTS.fetch_add(1, Ordering::Relaxed);
                    let (report, last) = report_decision(n, MAX_PROBE_REPORTS);
                    if report {
                        #[cfg(test)]
                        GREW_SOURCE_LINES.fetch_add(1, Ordering::Relaxed);
                        // Fits the 512-byte `klog_emit` line buffer with room to
                        // spare (392 with the longest numbers and the suffix),
                        // but that buffer DROPS the tail of a longer message, so
                        // anything added here has to be measured, not guessed.
                        kernel_hal::klog_info!(
                            "[drm] present source: fb {} window {}x{}+{}+{} -- the source WENT \
                             BLACK while it was being copied: {} of {} sampled pixels were \
                             0x00000000 before the copy and {} after, so that black WAS handed \
                             over, just later than the sample; {}x{}+{}+{} of the window bounds \
                             all black in the second read{}",
                            fb_id,
                            blit_w,
                            blit_h,
                            blit_x,
                            blit_y,
                            before.zero.zeros,
                            before.zero.sampled,
                            a.zero.zeros,
                            zw,
                            zh,
                            zx,
                            zy,
                            if last {
                                " (further frames whose source went black mid-copy will not be \
                                 reported)"
                            } else {
                                ""
                            }
                        );
                    }
                }
            }
            if probe_says_changed(before.fold(), after.as_ref().map(ProbeBands::fold)) {
                // Which bands moved is the whole point of reporting at all: a
                // scattered subset says a rasteriser handed over tiles it had
                // not finished, a contiguous run says the compositor is drawing
                // the next frame straight into the buffer it just presented.
                // `0` with a second read that produced nothing is the third
                // case, and the line says so rather than implying "no bands".
                let mask = after.as_ref().map_or(0, |a| before.diff_mask(a));
                // Counted before the budgeted line below, and whether or not one
                // is written: the lines stop at twelve and the fault does not.
                note_probe_mismatch(fb_id, blit_x, blit_w, mask);
                let n = PROBE_REPORTS.fetch_add(1, Ordering::Relaxed);
                let (report, last) = probe_report_decision(n);
                if report {
                    kernel_hal::klog_info!(
                        "[drm] present probe: fb {} window {}x{}+{}+{} changed while it was \
                         being scanned out -- the client is still writing the buffer it \
                         presented; {} of {} {}px bands differ, mask 0x{:08x}{}{}",
                        fb_id,
                        blit_w,
                        blit_h,
                        blit_x,
                        blit_y,
                        mask.count_ones(),
                        before.n,
                        PROBE_BAND_PX,
                        mask,
                        if after.is_none() {
                            " (the second read produced no answer at all)"
                        } else {
                            ""
                        },
                        if last {
                            " (further mismatches will not be reported)"
                        } else {
                            ""
                        }
                    );
                }
                // The bands that moved under the copy are the bands whose pixels
                // on the panel are older than the buffer they came from. Copy
                // them again and the panel picks up what has arrived since. See
                // [`PRESENT_REPAIR`] for why this is all the kernel can do, and
                // [`MAX_REPAIR_ROUNDS`] for why it is bounded.
                if present_repair_enabled() {
                    let mut mask = mask;
                    let mut round = 0u32;
                    while round < MAX_REPAIR_ROUNDS {
                        let Some((dx, dw)) = repair_span_px(mask, before.n, blit_w) else {
                            break;
                        };
                        let span_off = src_off.saturating_add(dx as usize);
                        if span_off >= pixels.len() {
                            break;
                        }
                        // Re-read before re-copying: the span is being written
                        // by another CPU, so the lines this CPU pulled in for
                        // the checksum are the ones we must NOT copy from.
                        if gem_cpu_mapped {
                            dma_sync_scanout_src_from_device(
                                vaddr,
                                fb.size,
                                src_stride,
                                blit_x.saturating_add(dx),
                                blit_y,
                                dw,
                                blit_h,
                            );
                        }
                        let redo = probe_bands(
                            pixels,
                            src_stride,
                            blit_x,
                            blit_y,
                            blit_w,
                            blit_h,
                            PROBE_ROW_STEP,
                        );
                        blit_chunked(
                            &display,
                            blit_x.saturating_add(dx),
                            blit_y,
                            &pixels[span_off..],
                            src_stride,
                            dw,
                            blit_h,
                        );
                        round = round.saturating_add(1);
                        // What still moved DURING this round is what the next
                        // one owes. A round that copied a settled span leaves
                        // nothing set and the loop ends on its own.
                        let Some(redo) = redo else { break };
                        if gem_cpu_mapped {
                            dma_sync_scanout_src_from_device(
                                vaddr,
                                fb.size,
                                src_stride,
                                blit_x.saturating_add(dx),
                                blit_y,
                                dw,
                                blit_h,
                            );
                        }
                        let now = probe_bands(
                            pixels,
                            src_stride,
                            blit_x,
                            blit_y,
                            blit_w,
                            blit_h,
                            PROBE_ROW_STEP,
                        );
                        mask = now.as_ref().map_or(0, |n| redo.diff_mask(n));
                    }
                    // The repair wrote the panel with a plain `blit_chunked`,
                    // so it is one more writer that went around the band skip --
                    // the same rule the cursor, a damage box, a blank, a VT and
                    // the copy engine all follow. Without this the skip's
                    // remembered hash still describes what the FIRST copy put
                    // there, while the panel now holds what the repair copied,
                    // and a later frame whose pixels match that stale hash would
                    // be skipped over a panel that does not hold them. The rows
                    // are the whole window's -- the repair narrows its span in x
                    // only -- so this is deliberately the coarse answer: with
                    // both flags on, a present that repairs gives up the next
                    // present's skip. Correctness first; the two flags are
                    // independent knobs and nothing needs them together.
                    //
                    // Unconditional, with no `round > 0` in front of it: getting
                    // here at all means the loop ran, and the loop increments
                    // before its only `break`, so `round` is always at least 1.
                    // A guard on it was a mutant nothing could kill, because it
                    // cannot change the answer for any input.
                    //
                    // `panel_bands_reset()` would be equivalent TODAY and that
                    // mutation survives on purpose: the skip only ever drives a
                    // whole frame, so these rows are always the whole window and
                    // dirtying them clears every band. `dirty_rows` is written
                    // anyway because it states the rule that is actually true --
                    // forget the rows you wrote -- and stays right if the skip
                    // ever learns to take a damage box, where the two diverge.
                    panel_bands_dirty_rows(blit_y, blit_h);
                    note_repair(round);
                    #[cfg(test)]
                    REPAIR_ROUNDS_RUN.store(round, Ordering::Relaxed);
                }
            }
        }
    }
    let t_blit = kernel_hal::timer::timer_now();
    // Composite the kernel cursor on top of the just-blitted frame, so a
    // page-flip never erases the pointer. Snapshot under the lock, then
    // compose in cached sysmem and write-only blit to GOP — same pattern as
    // [`repaint_for_cursor`] / [`blit_cursor_patch`]. Never RMW BAR1 here:
    // `blit_argb_over` reads the slow PCIe framebuffer for alpha blend
    // (~64×64 RMW every frame) and that hitch is what this avoids.
    // Hardware cursor (`c.hw`) still skips software compositing entirely.
    let cursor = {
        let mut state = DRM_STATE.lock();
        let c = &state.cursor;
        // `!c.hw`: when the display-engine plane owns the pointer, the
        // hardware composites it over scanout -- blending it here too would
        // draw the cursor twice (and bake a stale copy into the frame).
        let snap = if !c.hw && c.visible && c.w > 0 && c.h > 0 {
            c.bitmap
                .as_ref()
                .filter(|b| !b.is_empty())
                .map(|b| (c.x, c.y, c.w, c.h, Arc::clone(b)))
        } else {
            None
        };
        // A full scanout repaints the whole frame and composites the cursor at
        // its current position, so that — not whatever the last partial move
        // left — is now what's drawn. Keeping `drawn` in step here stops the
        // next `repaint_for_cursor` from leaving a ghost of the pre-flip cursor.
        state.cursor.drawn = snap.as_ref().map(|(x, y, w, h, _)| (*x, *y, *w, *h));
        snap
    };
    if let Some((cx, cy, cw, ch, bmp)) = cursor {
        // The one limit for this present, and it has to be the SAME one
        // `blit_cursor_patch` uses below: `cursor_read_is_synced` is told the
        // window the blend will read and compares it against what the present
        // invalidated, so two derivations of it make that comparison answer about
        // a window nobody reads -- and it falls towards "covered", which skips
        // the flush. See [`image_pitch_px`] for why the answer is the image's
        // own width and not the row stride.
        let cursor_pitch_px = image_pitch_px(src_stride, info.pitch() / 4, info.width, fb_width);
        // `blit_cursor_patch` below READS the framebuffer under the pointer --
        // through the WB physmap alias of a GEM the GPU writes -- to blend the
        // cursor over it. Those lines have to be invalidated first or the blend
        // composites the pointer over whatever the cache still holds and writes
        // that to the screen.
        //
        // Widened for the same reason as the invalidate in
        // `repaint_for_cursor`: the patch reads out to the write-combining
        // boundary and to the row pitch, so invalidating only `cw` columns
        // clipped to `fb_width` leaves the margins it reads stale.
        let (ex, ew) = cursor_blit::cursor_read_columns(cx, cw, cursor_pitch_px);
        // What this present has already invalidated. `dma_sync_scanout_src_from_device`
        // flushes ONE contiguous run, so a full-frame present covers the
        // pointer wherever it is -- and that is the only case the old
        // `blitted_by_ce && !cpu_src_synced` guard was written for.
        //
        // A DAMAGE-CLIPPED present does not: its run spans the damage box's
        // rows only. A pointer outside those rows had nothing invalidate the
        // lines the blend reads -- the CE branch does not run (`cpu_src_synced`
        // is true on the CPU path) and the rect sync stopped at the box -- so
        // the blend composited it over whatever the cache still held and wrote
        // that to the screen. A menu or a calendar opening is precisely the
        // small damage box that does not reach the pointer's rows. It only
        // shows where the GPU recently rewrote those pixels, so a flat
        // wallpaper hides it and a freshly composited shadow does not.
        let covered = cursor_read_is_synced(
            src_stride,
            (blit_x, blit_y, blit_w, blit_h),
            cpu_src_synced,
            (ex as i32, cy, ew, ch),
            cursor_pitch_px,
            fb_height,
        );
        if gem_cpu_mapped && !covered {
            // Counted in cursor time, not `sync`, so the klog keeps showing
            // ~0us sync on CE-direct.
            let rect = (cx, cy, cw, ch);
            cursor_blit::dma_sync_cursor_read(
                vaddr,
                fb.size,
                src_stride,
                rect,
                cursor_pitch_px,
                fb_height,
            );
        }
        // Clip to what the framebuffer covers (`fb_width`/`fb_height`), not to
        // the screen: a client fb narrower or shorter than the display would
        // otherwise have the patch read past the end of a row -- the next
        // row's pixels -- and paint that onto the scanout as a shifted square
        // trailing the pointer. `repaint_for_cursor` has always clipped this
        // way (see its `(fw, fh)`); this call site did not, even though the
        // cache invalidate right above it already used the clipped pair.
        blit_cursor_patch(
            &*display,
            pixels,
            src_stride,
            fb_width,
            fb_height,
            cx,
            cy,
            cw,
            ch,
            cx,
            cy,
            cw,
            ch,
            &bmp,
            // Only what this present copied is the buffer's; a damage box leaves
            // the rest of the panel on an older frame.
            Some((blit_x, blit_y, blit_w, blit_h)),
        );
        // The pointer is now ON the panel in those rows, which is not what the
        // frame's pixels say, so the bands it covers must be copied again next
        // time rather than recognised as already there. Without this the
        // pointer's previous position stays on screen until something else
        // happens to change those rows -- exactly the stale-pixel defect the
        // skip exists to avoid causing. See [`panel_bands_dirty_rows`].
        if skip_report.is_some() {
            panel_bands_dirty_rows(cy.max(0) as u32, ch);
        }
    }
    let t_cursor = kernel_hal::timer::timer_now();
    // Both kinds of present, not just the full frames. This was behind
    // `if rect.is_none()`, so the path a compositor with damage tracking
    // actually drives -- every frame labwc puts up -- printed nothing at all,
    // and the one number that would say whether the source flush is oversized
    // was the one number never reported. `flush` vs `read` is that number: they
    // are equal for a full frame and diverge by the pitch padding between a
    // damage box's rows (see [`blit_read_bytes`]).
    {
        let (n, every, kind) = if rect.is_none() {
            (
                PRESENT_FRAME_COUNT.fetch_add(1, Ordering::Relaxed) + 1,
                FULL_FRAME_REPORT_EVERY,
                "frame",
            )
        } else {
            (
                PRESENT_RECT_COUNT.fetch_add(1, Ordering::Relaxed) + 1,
                RECT_REPORT_EVERY,
                "rect",
            )
        };
        if n <= 2 || n.is_multiple_of(every) {
            let flushed = cost_scaled(sync_span_bytes(src_stride, blit_x, blit_y, blit_w, blit_h));
            let read = cost_scaled(blit_read_bytes(blit_w, blit_h));
            kernel_hal::klog_info!(
                "[drm] present {} #{}: sync {}us ({}{} flushed for {}{} read) + {} blit \
                 {}us + cursor {}us ({}x{} at +{}+{}){}",
                kind,
                n,
                sync_elapsed.as_micros(),
                flushed.0,
                flushed.1,
                read.0,
                read.1,
                if blitted_by_ce { "CE" } else { "cpu" },
                t_blit
                    .saturating_sub(t0)
                    .saturating_sub(sync_elapsed)
                    .as_micros(),
                t_cursor.saturating_sub(t_blit).as_micros(),
                blit_w,
                blit_h,
                blit_x,
                blit_y,
                // Only when the skip drove the copy, and it says what it bought:
                // the bands it did NOT have to write are the whole point, and a
                // boot where that number stays 0 is a boot where the desktop
                // changes everywhere every frame.
                match skip_report {
                    Some((bands, skipped)) => alloc::format!(
                        " -- skipped {} of {} {}-row bands",
                        skipped,
                        bands,
                        SKIP_BAND_ROWS
                    ),
                    None => alloc::string::String::new(),
                }
            );
        }
    }
    // The display decides whether the frame is up. Its answer used to be
    // dropped here, so a VirtIO GPU that failed TRANSFER_TO_HOST_2D or
    // RESOURCE_FLUSH still reported the present as done and the compositor
    // got a flip completion for a frame that never reached the screen.
    flush_display(display.as_ref(), fb_id)?;
    // A DRM client owns the framebuffer now: stop the kernel text console from
    // drawing over it (like fbcon yielding to KMS). Restored on DROP_MASTER.
    claim_graphics_vt();
    Ok(())
}

/// Put the compositor's OWN VT into `KD_GRAPHICS` after a present.
///
/// This used to be `set_kd_mode(KD_GRAPHICS)` = "whatever VT is active now".
/// The VT gate in [`present_now_region`] runs before the blit, but
/// [`blit_chunked`] re-enables interrupts between bands, so a Ctrl+Alt+Fn
/// during a 16-100 ms present could complete the switch mid-frame: the
/// trailing bands landed on the text console, and then THAT VT was stamped
/// KD_GRAPHICS -- no keyboard echo, no repaint, a dead console until a
/// userspace KDSETMODE. Now the mode goes to the owner VT only while it is
/// still the active one; if the display moved away under us, the text VT
/// keeps its mode and is repainted over the stray bands.
fn claim_graphics_vt() {
    use kernel_hal::console::{active_vt, kd_mode_vt, set_kd_mode_vt, KD_GRAPHICS, KD_TEXT};
    let owner = DRM_STATE.lock().graphics_vt;
    let active = active_vt();
    match owner {
        Some(vt) if vt == active => set_kd_mode_vt(vt, KD_GRAPHICS),
        Some(_) => {
            if kd_mode_vt(active) == KD_TEXT {
                kernel_hal::console::redraw_active_console();
            }
        }
        None => set_kd_mode_vt(active, KD_GRAPHICS),
    }
}

/// Set (or hide) the cursor bitmap from a GEM handle (`DRM_MODE_CURSOR_BO`).
///
/// `handle_id == 0` (or a zero-sized image) hides the cursor. Otherwise the
/// client's cursor BO is a tightly-packed premultiplied-ARGB8888 dumb buffer of
/// `w`x`h` pixels; copy it out so a later GEM_CLOSE / reuse can't tear the image
/// mid-scanout. Returns true if the cursor state changed enough to warrant a
/// repaint.
pub const MAX_CURSOR_DIM: u32 = 64;

pub fn set_cursor_bo(handle_id: u32, w: u32, h: u32) -> bool {
    let mut state = DRM_STATE.lock();
    if handle_id == 0 || w == 0 || h == 0 {
        let was_visible = state.cursor.visible;
        let was_hw = state.cursor.hw;
        state.cursor.visible = false;
        state.cursor.hw = false;
        drop(state);
        // The display-engine plane (if it owned the pointer) must actually
        // switch off, or the last image stays composited by hardware forever.
        if was_hw {
            cursor_plane(|d| d.hw_cursor_hide());
        }
        return was_visible;
    }
    // Resolve the cursor BO's backing physical range. wlroots allocates it two
    // ways depending on the output's renderer: a generic CREATE_DUMB buffer
    // (tracked in `state.handles`) on the pixman/software path, OR a
    // nouveau-uAPI GEM_NEW object (high-range handle tracked in `gem_mmap`, NOT
    // in `state.handles`) once the compositor runs on the GL/nouveau renderer
    // (`renderer=gl:nvidia`). Resolving only `state.handles` -- as this did --
    // meant the moment the output went GL, the cursor BO handle missed here,
    // `visible` dropped to false, and the pointer vanished / froze in place
    // (its MOVE ioctls still updated x/y, but nothing was ever drawn). Fall
    // back to the same nouveau lookup create_fb (ADDFB2) and the mmap path use.
    // `resolve_gem_backing` takes DRM_STATE itself, so drop our guard first.
    drop(state);
    let (phys_addr, size) = match resolve_gem_backing(handle_id) {
        Some(v) => v,
        None => {
            DRM_STATE.lock().cursor.visible = false;
            return true;
        }
    };
    // The advertised DRM_CAP_CURSOR_WIDTH/HEIGHT is 64; the ioctl arm rejects
    // anything larger with EINVAL like Linux, so `px * 4` cannot overflow and
    // the bitmap is at most 16 KiB. Copy it BEFORE taking `DRM_STATE`: the
    // lock is an IRQ-disabling spinlock and this used to run a user-sized
    // memcpy (bounded only by the GEM's 64 MiB) with interrupts off.
    let px = (w as usize).saturating_mul(h as usize);
    let bytes = px.saturating_mul(4);
    if px == 0 || w > MAX_CURSOR_DIM || h > MAX_CURSOR_DIM || size < bytes || phys_addr == 0 {
        DRM_STATE.lock().cursor.visible = false;
        return true;
    }
    let vaddr = phys_to_virt(phys_addr as usize);
    // The image was written by someone else — the GPU into a nouveau GEM on
    // the `renderer=gl:nvidia` path, or userspace through a write-combining
    // mapping of a dumb buffer — and we are about to read it through the
    // kernel's cached WB alias. Without a FromDevice invalidate the snapshot
    // below can be lines of a PREVIOUS cursor image, and since it is cached in
    // `state.cursor.bitmap` the garbled pointer then persists until the next
    // CURSOR_BO. One clflush of at most 64x64x4 bytes, on image change only —
    // never on a move.
    zcore_drivers::utils::dma_sync::dma_sync_wb_from_device(vaddr, px * 4);
    // SAFETY: contiguous physical buffer of `size` bytes, identity-mapped at
    // `vaddr`; we read exactly `px` u32 pixels (<= size/4).
    let src = unsafe { core::slice::from_raw_parts(vaddr as *const u32, px) };
    // Fresh Arc shared by subsequent scanouts (no per-flip Vec clone).
    let bitmap: Arc<[u32]> = Arc::from(src);
    let mut state = DRM_STATE.lock();
    state.cursor.bitmap = Some(bitmap);
    state.cursor.w = w;
    state.cursor.h = h;
    state.cursor.visible = true;
    // REAL display-engine cursor (opt-in via `nvidia.hwcursor`): offer the
    // image to the driver's cursor plane. Done OUTSIDE the DRM lock -- the
    // upload goes through the RM gate and can take a few ms, and nothing in
    // the driver ever takes DRM_STATE. On success the hardware composites the
    // pointer during scanout (scanout()/repaint_for_cursor stand down); on
    // any failure the software path set up above simply stays in charge.
    if hw_cursor_wanted() {
        let (cx, cy, bmp) = (state.cursor.x, state.cursor.y, state.cursor.bitmap.clone());
        drop(state);
        let hw_ok = bmp.is_some_and(|bmp| {
            cursor_plane(|d| {
                let took = d.hw_cursor_set(&bmp, w, h);
                if took {
                    // Land the plane on the pointer's current position.
                    let _ = d.hw_cursor_move(cx, cy);
                }
                took
            })
        });
        let mut state = DRM_STATE.lock();
        state.cursor.hw = hw_ok;
        if hw_ok {
            // Whatever the software compositor last drew is erased by the
            // next full scanout (which no longer blends); nothing to restore.
            state.cursor.drawn = None;
        }
    }
    true
}

/// Whether the display-engine cursor plane may take the pointer
/// (`nvidia.hwcursor`): 0 = nobody has said, 1 = yes, 2 = no. Read on every
/// pointer-motion path, so it is an atomic and never re-parses anything.
static HW_CURSOR: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// Opt into (or out of) the display-engine hardware cursor.
///
/// Called from boot where every other `nvidia.*` flag is parsed. It used to be
/// the only one of them read straight from the cmdline down here, which meant
/// nothing could ever exercise the hardware-cursor path except a real boot with
/// the flag on -- and that path decides whether the pointer is drawn by the CPU
/// or by the display engine, so "the pointer vanished" had no test either way.
pub fn set_hw_cursor_enabled(v: bool) {
    #[cfg(test)]
    test_globals::assert_held("drm::HW_CURSOR");
    HW_CURSOR.store(if v { 1 } else { 2 }, Ordering::Relaxed);
}

/// `true` when the display-engine hardware cursor is opted into. Also what
/// `/sys/module/nvidia/parameters/hwcursor` reads.
pub fn hw_cursor_wanted() -> bool {
    match HW_CURSOR.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        // Nobody called `set_hw_cursor_enabled`: fall back to the cmdline, so
        // the flag still works in a build whose boot path does not set it.
        _ => {
            // A token, not `contains`: `nvidia.hwcursor=0` is off.
            let yes = kernel_hal::cmdline::NvidiaParams::boot().hwcursor;
            HW_CURSOR.store(if yes { 1 } else { 2 }, Ordering::Relaxed);
            yes
        }
    }
}

/// Move the cursor's top-left to `(x, y)` in output pixels
/// (`DRM_MODE_CURSOR_MOVE`). The compositor has already applied the hotspot.
pub fn move_cursor(x: i32, y: i32) {
    // Any i32 comes in from MODE_CURSOR/CURSOR2. Clamp once here, the one
    // place that stores the position, so the software compositor and the
    // hardware plane never see a coordinate whose rect sums overflow.
    let x = cursor_blit::clamp_cursor_coord(x);
    let y = cursor_blit::clamp_cursor_coord(y);
    let hw = {
        let mut state = DRM_STATE.lock();
        state.cursor.x = x;
        state.cursor.y = y;
        state.cursor.hw
    };
    // Hardware plane: one PIO write in the driver, outside the DRM lock.
    if hw {
        cursor_plane(|d| d.hw_cursor_move(x, y));
    }
}

/// Composite the software cursor on top of a frame the DRIVER just flipped.
///
/// A successful `DrmScheme::page_flip` short-circuits `scanout_region`, and
/// `scanout_region` is the only place that composites the software pointer and
/// records `cursor.drawn`. So with `nvidia.hwflip` every accepted flip landed a
/// frame with no pointer in it, and left `cursor.drawn` describing a rectangle
/// the flip had already overwritten -- so the next `repaint_for_cursor` "erased"
/// a cursor that was not there, painting a stale patch of an older frame.
///
/// No erase is needed here, unlike `repaint_for_cursor`: the flip has just
/// rewritten the whole scanout from the compositor's scene, which never has a
/// cursor baked in. Draw the pointer at its current position and record it.
///
/// Returns whether anything was drawn.
fn composite_cursor_after_driver_flip(fb_id: u32) -> bool {
    if scanout_paused() {
        return false;
    }
    let new = {
        let mut st = DRM_STATE.lock();
        if st.graphics_vt != Some(kernel_hal::console::active_vt()) {
            return false;
        }
        // The display engine composites its own plane during scanout.
        if st.cursor.hw {
            return false;
        }
        let c = &st.cursor;
        let new = if c.visible && c.w > 0 && c.h > 0 {
            c.bitmap
                .as_ref()
                .filter(|b| !b.is_empty())
                .map(|b| (c.x, c.y, c.w, c.h, Arc::clone(b)))
        } else {
            None
        };
        // The flip wiped whatever was on screen, so this is the whole truth
        // about what is drawn -- including `None`, which correctly tells the
        // next move there is nothing to erase.
        st.cursor.drawn = new.as_ref().map(|(x, y, w, h, _)| (*x, *y, *w, *h));
        new
    };
    let Some((nx, ny, nw, nh, bmp)) = new else {
        return false;
    };
    let Some((fb, _backing, _gem_ref)) = snapshot_fb_for_present(fb_id) else {
        return false;
    };
    let Some(display) = primary_display() else {
        return false;
    };
    if fb.phys_addr == 0 || fb.size == 0 || fb.pitch < 4 {
        return false;
    }
    let info = display.info();
    let (fw, fh) = (info.width.min(fb.width), info.height.min(fb.height));
    let vaddr = phys_to_virt(fb.phys_addr as usize);
    // SAFETY: contiguous physical framebuffer of `fb.size` bytes, identity
    // mapped at `vaddr`; read as `fb.size / 4` u32 pixels. `_backing` keeps it
    // alive for the duration.
    let pixels = unsafe { core::slice::from_raw_parts(vaddr as *const u32, fb.size / 4) };
    let src_stride = (fb.pitch / 4) as usize;
    if zcore_drivers::scheme::gem_mmap::lookup(fb.gem_handle_id).is_some() {
        // The window the patch below reads, not the pointer's own rect.
        let pitch_px = image_pitch_px(src_stride, info.pitch() / 4, info.width, fw);
        let rect = (nx, ny, nw, nh);
        cursor_blit::dma_sync_cursor_read(vaddr, fb.size, src_stride, rect, pitch_px, fh);
    }
    blit_cursor_patch(
        &*display, pixels, src_stride, fw, fh, nx, ny, nw, nh, nx, ny, nw, nh, &bmp,
        // The driver is scanning out the client's own surface, so the buffer IS
        // the panel everywhere and there is nothing the save could improve on.
        None,
    );
    true
}

pub(crate) mod cursor_blit;
pub(crate) mod fb_handle;
mod quiet_window;
use cursor_blit::{blit_cursor_patch, cursor_plane, repaint_cursor_from_panel};
pub use quiet_window::represent_if_owner_active;

/// Make a cursor set/move take effect immediately (the legacy cursor ioctls
/// carry no page-flip of their own) WITHOUT re-blitting the whole frame.
///
/// The pointer moves far more often than the scene changes — wlroots issues a
/// `DRM_MODE_CURSOR_MOVE` per input event — so a full `scanout()` per move was
/// blitting ~16 MB every time the mouse twitched, which is precisely why the
/// "software cursor" pegged the CPU on real hardware. Instead, restore just the
/// rectangle the old cursor occupied from the CRTC framebuffer (the composited
/// scene, which has no cursor baked in) and composite the new cursor on top.
/// Only two ~64x64 windows are touched per move.
pub fn repaint_for_cursor() {
    // `crtc_blanked`: a pointer move is the kernel's own repaint, not a client
    // present, so it must not light a panel the client turned off. This is the
    // latch half of `set_crtc_blanked` -- without it a mouse twitch redrew the
    // whole frame and undid the blank.
    if scanout_paused() || crtc_blanked() {
        return;
    }
    // The rect restore below reads FROM `crtc_fb`. If a pause dropped a present
    // the panel is a frame behind it, and those two ~64x64 windows would paste
    // pieces of a frame nobody has seen into the one still on screen. Put the
    // whole frame up instead -- which also composites the pointer, so there is
    // nothing left for the rect path to do.
    if SCANOUT_STALE.load(Ordering::SeqCst) {
        repaint_if_scanout_stale();
        if !SCANOUT_STALE.load(Ordering::SeqCst) {
            return;
        }
    }
    if !software_kms_active() {
        // Hardware KMS has taken over the scanout. `has_hardware_kms()` is
        // recomputed on every call and flips to true the first time the NVC57E
        // ladder reports ready, so this guard starts firing mid-session -- at
        // which point the last software cursor image simply stopped being
        // repainted and nothing replaced it. A CPU composite into the GOP is
        // genuinely useless here (the display engine is scanning out the
        // client's own surface, not the GOP framebuffer), so the honest answer
        // is to say so once rather than leave the user wondering where the
        // pointer went.
        let needs_hw_plane = {
            let st = DRM_STATE.lock();
            st.cursor.visible && !st.cursor.hw
        };
        if needs_hw_plane && !SURFACEFLIP_NO_CURSOR_LOGGED.swap(true, Ordering::Relaxed) {
            kernel_hal::klog_info!(
                "[drm] hardware KMS is presenting (nvidia.surfaceflip) but the pointer is \
                 software-composited, so it can no longer be drawn -- add nvidia.hwcursor \
                 to the cmdline for a hardware cursor plane"
            );
        }
        return;
    }
    // Snapshot everything needed under the lock, and record the rect we are
    // about to draw so the *next* move knows what to erase.
    let (fb_id, old_rect, new) = {
        let mut st = DRM_STATE.lock();
        // While a text VT is foreground the compositor's pixels are suppressed;
        // don't scribble a cursor over the console.
        if st.graphics_vt != Some(kernel_hal::console::active_vt()) {
            return;
        }
        // Display-engine plane owns the pointer: the hardware composites it
        // during scanout and the move already went to the driver as one PIO
        // write -- there is nothing to erase or blend here.
        if st.cursor.hw {
            return;
        }
        let fb_id = st.crtc_fb.panel();
        let old_rect = st.cursor.drawn;
        let c = &st.cursor;
        let new = if c.visible && c.w > 0 && c.h > 0 {
            c.bitmap
                .as_ref()
                .filter(|b| !b.is_empty())
                .map(|b| (c.x, c.y, c.w, c.h, Arc::clone(b)))
        } else {
            None
        };
        st.cursor.drawn = new.as_ref().map(|(x, y, w, h, _)| (*x, *y, *w, *h));
        (fb_id, old_rect, new)
    };
    let display = match primary_display() {
        Some(d) => d,
        None => return,
    };
    // The panel is the source, not the client's framebuffer. Everything below
    // this point is the older path, kept only for a panel whose pixels cannot be
    // read back -- see [`repaint_cursor_from_panel`], and [`CursorUnder`] for the
    // black rectangles that reading the client's buffer here put on the screen.
    //
    // Asked BEFORE `crtc_fb` is looked at, because this path does not read the
    // client's framebuffer and so does not care whether one is bound. `RMFB` of
    // the framebuffer on the CRTC sets `crtc_fb` to 0 (see `rmfb_for`), which a
    // client does on every surface resize and wlroots does whenever a buffer
    // leaves its pool -- and bailing out there left the pointer undrawn on a
    // panel holding a perfectly good frame, with `cursor.drawn` already moved to
    // the new place, so the image sitting at the OLD place was never erased
    // either. A pointer-shaped ghost, until the next full present.
    if repaint_cursor_from_panel(
        &*display,
        old_rect,
        new.as_ref().map(|(x, y, w, h, b)| (*x, *y, *w, *h, &**b)),
    ) {
        return;
    }
    if fb_id == 0 {
        // Nothing has been drawn and nothing can be from here: the fallback below
        // reads the client's framebuffer and there is none. The snapshot above
        // already advanced `cursor.drawn` to where the pointer was GOING, so the
        // state on the way out says the pointer was painted there when it was
        // not, and the next move would erase that window instead of the one the
        // old image is really in -- which is how an image becomes permanent.
        //
        // Undone only if it is still OUR write: `drawn` is taken and put back with
        // the lock dropped in between, so a cursor event on another thread may
        // have moved it again, and that newer state is the true one. Reached with
        // a panel that cannot be read back and no framebuffer bound, which no
        // test can set up so as to observe the difference -- the only thing that
        // binds a framebuffer again is a present, and that repaints the whole
        // frame.
        let mut st = DRM_STATE.lock();
        if st.cursor.drawn == new.as_ref().map(|(x, y, w, h, _)| (*x, *y, *w, *h)) {
            st.cursor.drawn = old_rect;
        }
        return;
    }
    // Same lifetime guard as `scanout_region`: this blits with the lock dropped.
    let (fb, _backing, _gem_ref) = match snapshot_fb_for_present(fb_id) {
        Some(v) => v,
        None => return,
    };
    if fb.phys_addr == 0 || fb.size == 0 {
        return;
    }
    let info = display.info();
    // Clip to what the framebuffer actually covers, not merely to the screen.
    // A client fb narrower or shorter than the display would otherwise have
    // the patch read past the end of a row -- i.e. the next row's pixels -- and
    // paint that garbage onto the scanout.
    let (fw, fh) = (info.width.min(fb.width), info.height.min(fb.height));
    let vaddr = phys_to_virt(fb.phys_addr as usize);
    // SAFETY: contiguous physical framebuffer of `fb.size` bytes, identity
    // mapped at `vaddr`; read as `fb.size / 4` u32 pixels.
    let pixels = unsafe { core::slice::from_raw_parts(vaddr as *const u32, fb.size / 4) };
    let src_stride = (fb.pitch / 4) as usize;
    // Every rectangle below is a CPU *read* of the compositor's scene through
    // the WB physmap alias of the GEM. On the nouveau/NVK path the GPU writes
    // that GEM, so the read needs the same FromDevice invalidate `scanout()`
    // does before its CPU blit: without it the erase paints whichever lines
    // the cache still holds and the pointer drags stale squares of an older
    // frame across the screen. Row-by-row over one ~64x64 window, so this is
    // not the full-frame clflush -- it is the cost `scanout()` already pays per
    // present, restricted to the two windows a move touches.
    let gem_cpu_mapped = zcore_drivers::scheme::gem_mmap::lookup(fb.gem_handle_id).is_some();
    // Invalidate exactly what the blit will READ, which is wider than the rect
    // asked for. `restore_rect` and `blit_cursor_patch` both widen x to the
    // 16-pixel write-combining boundary and cap it at the row pitch, not at
    // the visible width -- so up to 15 columns on each side, plus any pitch
    // padding, were being read without ever being invalidated.
    //
    // CLFLUSH covers whole 64-byte lines, which is 16 pixels, so on a
    // framebuffer whose stride is a multiple of 16 pixels the widened columns
    // happen to fall inside the lines the unexpanded rect already flushed and
    // nothing goes wrong. At any other stride the row base is not line-aligned
    // and they do not: each row reads a different slice of stale cache. That is
    // the failure the comment above describes -- the pointer dragging stale
    // squares of an older frame -- and it only shows where the GPU recently
    // rewrote those pixels, so a flat wallpaper hides it and a window shadow
    // (a gradient, freshly composited) does not.
    let sync_pitch_px = image_pitch_px(src_stride, info.pitch() / 4, info.width, fw);
    let sync_rect = |x: i32, y: i32, w: u32, h: u32| {
        if !gem_cpu_mapped {
            return;
        }
        let rect = (x, y, w, h);
        cursor_blit::dma_sync_cursor_read(vaddr, fb.size, src_stride, rect, sync_pitch_px, fh);
    };
    // Compose in cached sysmem (the CRTC dumb buffer), then one write-only
    // blit to GOP. Never read the display aperture: that RMW is why the
    // pointer felt sticky compared to eclipse-old's sw_cursor (tiny dirty
    // writes). When old and new rects overlap, one union blit covers erase
    // + draw; otherwise restore then paint.
    let old_expanded = old_rect.map(|(ox, oy, ow, oh)| {
        (
            ox.saturating_sub(1),
            oy.saturating_sub(1),
            ow.saturating_add(2),
            oh.saturating_add(2),
        )
    });
    match (old_expanded, new.as_ref()) {
        (Some((ox, oy, ow, oh)), Some((nx, ny, nw, nh, bmp))) => {
            let (ux, uy, uw, uh) = union_i32(ox, oy, ow, oh, *nx, *ny, *nw, *nh);
            if rects_overlap(ox, oy, ow, oh, *nx, *ny, *nw, *nh) {
                sync_rect(ux, uy, uw, uh);
                // `None`: this is the fallback for a panel that cannot be read
                // back, or the `drm.cursor_from_client` hatch. The client's
                // buffer is all there is to compose over -- which is the defect
                // [`repaint_cursor_from_panel`] exists to avoid.
                blit_cursor_patch(
                    &*display, pixels, src_stride, fw, fh, ux, uy, uw, uh, *nx, *ny, *nw, *nh, bmp,
                    None,
                );
            } else {
                sync_rect(ox, oy, ow, oh);
                restore_rect(&*display, pixels, src_stride, fw, fh, ox, oy, ow, oh);
                sync_rect(*nx, *ny, *nw, *nh);
                blit_cursor_patch(
                    &*display, pixels, src_stride, fw, fh, *nx, *ny, *nw, *nh, *nx, *ny, *nw, *nh,
                    bmp, None,
                );
            }
        }
        (Some((ox, oy, ow, oh)), None) => {
            sync_rect(ox, oy, ow, oh);
            restore_rect(&*display, pixels, src_stride, fw, fh, ox, oy, ow, oh);
        }
        (None, Some((nx, ny, nw, nh, bmp))) => {
            sync_rect(*nx, *ny, *nw, *nh);
            blit_cursor_patch(
                &*display, pixels, src_stride, fw, fh, *nx, *ny, *nw, *nh, *nx, *ny, *nw, *nh, bmp,
                None,
            );
        }
        (None, None) => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn rects_overlap(ax: i32, ay: i32, aw: u32, ah: u32, bx: i32, by: i32, bw: u32, bh: u32) -> bool {
    let ax1 = cursor_blit::span_end(ax, aw);
    let ay1 = cursor_blit::span_end(ay, ah);
    let bx1 = cursor_blit::span_end(bx, bw);
    let by1 = cursor_blit::span_end(by, bh);
    ax < bx1 && bx < ax1 && ay < by1 && by < ay1
}

#[allow(clippy::too_many_arguments)]
fn union_i32(
    ax: i32,
    ay: i32,
    aw: u32,
    ah: u32,
    bx: i32,
    by: i32,
    bw: u32,
    bh: u32,
) -> (i32, i32, u32, u32) {
    let x0 = ax.min(bx);
    let y0 = ay.min(by);
    let x1 = cursor_blit::span_end(ax, aw).max(cursor_blit::span_end(bx, bw));
    let y1 = cursor_blit::span_end(ay, ah).max(cursor_blit::span_end(by, bh));
    // In i64: from i32::MIN to i32::MAX is a width a u32 holds but an i32
    // difference does not.
    (
        x0,
        y0,
        (x1 as i64 - x0 as i64).clamp(0, u32::MAX as i64) as u32,
        (y1 as i64 - y0 as i64).clamp(0, u32::MAX as i64) as u32,
    )
}

/// Remember `px` as the panel pixels the pointer at `cursor` is covering. See
/// [`CursorUnder`].
/// Widen the window a present is about to compose the pointer over, so it covers
/// everything the pointer was actually DRAWN into.
///
/// A present clips the window to what the CLIENT'S FRAMEBUFFER covers (`fw`/`fh`),
/// because reading past the end of a source row would paint the next row's pixels
/// onto the screen. A pointer move clips to the PANEL instead, which is wider
/// whenever the client's framebuffer is smaller than the mode. So a pointer
/// straddling that edge was drawn wide by the move and then composed narrow by the
/// next present: the part outside the narrow window stayed on the panel, and
/// `save_cursor_under` then recorded only the narrow window, so the next erase put
/// back the narrow part and **left the rest of the pointer on the screen for
/// good**.
///
/// The save's own window is the answer, and refusing anything else is what makes it
/// safe:
/// - it has to be for **this very cursor rect**, so the part of it this present
///   copied is exactly the part the composite is about to write again;
/// - it has to **contain** the narrow window, or widening would drop rows the
///   composite needs;
/// - it has to fit inside the panel's scanline and height, so the widened window
///   is one this display can be written and read at.
///
/// Whatever it adds lies outside what the present copied, so
/// [`patch_outside_copy_from_save`] fills exactly that part from the save -- which
/// is why the two functions insist on the same window.
///
/// Found by the smaller-than-the-mode steps of
/// `three_hundred_steps_of_desktop_never_leave_anything_but_the_frame_and_the_pointer`,
/// and the named case is
/// `a_pointer_past_the_edge_of_a_narrow_framebuffer_must_still_come_off`.
///
/// Three of the four refusals survive every mutation, and stay anyway. A cursor
/// position is only ever saved by the WIDEST window drawn at it -- the position
/// changes only through a cursor ioctl, and that ioctl repaints against the panel
/// -- so today a save for this cursor can be neither narrower than the window nor
/// outside the panel, and the move path can never reach a wider save. They are the
/// bounds check on the slice indexing that follows, so the day one of those
/// invariants moves they are the difference between a refusal and reading past the
/// end of a row.
fn widen_window_to_what_was_drawn(
    window: (u32, u32, usize, usize),
    cursor: (i32, i32, u32, u32),
    copied: Option<(u32, u32, u32, u32)>,
    panel_pitch_px: u32,
    panel_h: u32,
) -> Option<(u32, u32, usize, usize)> {
    let (wx, wy, tw, th) = window;
    // Only a present can widen: what it adds lies outside the rectangle it
    // copied, so it is the save that fills it. With no such rectangle (a pointer
    // move, or a driver flip where the buffer IS the panel) there is nothing to
    // fill the extra columns with, and a wider window would just read past the
    // end of a source row.
    copied?;
    let u = CURSOR_UNDER.lock();
    if u.for_cursor != Some(cursor) {
        return None;
    }
    let (sx, sy, sw, sh) = u.rect?;
    if sx > wx || sy > wy || sx + sw < wx + tw as u32 || sy + sh < wy + th as u32 {
        return None;
    }
    // The panel's own scanline and height, not the image's: the widened window is
    // written to and read from the PANEL, and the whole point is that it reaches
    // past what the client's framebuffer covers.
    if sx + sw > panel_pitch_px || sy + sh > panel_h {
        return None;
    }
    if (sx, sy, sw as usize, sh as usize) == window {
        // Every present on a client whose framebuffer is as big as the mode --
        // said as "nothing to do" rather than returning the same window, so the
        // caller's counter means "this really widened".
        return None;
    }
    if u.px.len() < (sw as usize).saturating_mul(sh as usize) {
        return None;
    }
    Some((sx, sy, sw as usize, sh as usize))
}

/// Composites whose window had to be widened to cover what the pointer was drawn
/// into, so a test can tell the fix ran from the panel happening to be right.
#[cfg(test)]
static CURSOR_WINDOWS_WIDENED: AtomicUsize = AtomicUsize::new(0);

/// How many composites have widened their window since the last reset.
#[cfg(test)]
pub(crate) fn cursor_windows_widened_for_test() -> usize {
    CURSOR_WINDOWS_WIDENED.load(Ordering::Relaxed)
}

/// Put back, from what the pointer was saved over, the part of `patch` that
/// lies OUTSIDE the rectangle a present has just copied to the panel.
///
/// The pointer is composited on top of a present, and it composites over a
/// window widened to whole write-combining lines -- so its window routinely
/// reaches past a damage box. Inside the box, the client's buffer and the panel
/// hold the same pixels and reading the buffer is free and right. OUTSIDE it
/// they do not: the panel holds the frame that was there before, and the buffer
/// holds whatever the client has in it now, which for a compositor that redraws
/// only its damage is an OLDER frame and for one that has begun the next frame
/// is transparent black. Taking the buffer's pixels there writes onto the screen
/// a rectangle of a frame the client never declared -- the same defect
/// [`CursorUnder`] documents on the pointer-move side, reached through the
/// present instead.
///
/// The save is the right source because it is the panel's own pixels from before
/// the pointer went on top of them, taken by the blit that drew it, and outside
/// the box nothing has touched them since. No aperture read: both sources are
/// sysmem.
///
/// Refuses unless the save describes EXACTLY this window and this cursor, and
/// then the caller keeps the pixels it already has -- no worse than before this
/// existed. Returns how many pixels it replaced, so a test can tell "the save
/// was used" from "the save happened to agree".
///
/// Found by the damage-box steps of
/// `three_hundred_steps_of_desktop_never_leave_anything_but_the_frame_and_the_pointer`.
fn patch_outside_copy_from_save(
    patch: &mut [u32],
    window: (u32, u32, usize, usize),
    cursor: (i32, i32, u32, u32),
    copied: (u32, u32, u32, u32),
) -> usize {
    let (wx, wy, tw, rows) = window;
    if tw == 0 || rows == 0 || patch.len() < tw * rows {
        return 0;
    }
    let u = CURSOR_UNDER.lock();
    // `u.rect` is what decides: it is the window the save was taken over, and
    // the save's pixels are that window's background from before any pointer
    // went on top of it, so a save whose window is this one is the right source
    // wherever this present did not copy.
    //
    // The `for_cursor` half is a second line of defence, and dropping it is a
    // mutation nothing here can kill -- said out loud so the next person does
    // not go hunting for the test. Two pointer positions inside the same
    // write-combining line share a window, and the background of that window is
    // the same pixels for both, so the two checks agree on every case these
    // tests can build. It stays because `u.rect` alone would also accept a save
    // whose window still matches after something else repainted the panel, and
    // the price of keeping it is one comparison.
    if u.rect != Some((wx, wy, tw as u32, rows as u32)) || u.for_cursor != Some(cursor) {
        return 0;
    }
    if u.px.len() < tw * rows {
        return 0;
    }
    let (cx0, cy0, cw0, ch0) = copied;
    let (cx1, cy1) = (cx0.saturating_add(cw0), cy0.saturating_add(ch0));
    let mut n = 0;
    for r in 0..rows {
        let y = wy + r as u32;
        let row_outside = y < cy0 || y >= cy1;
        for i in 0..tw {
            let x = wx + i as u32;
            if row_outside || x < cx0 || x >= cx1 {
                patch[r * tw + i] = u.px[r * tw + i];
                n += 1;
            }
        }
    }
    n
}

/// Pixels the most recent cursor composite took from the save instead of from
/// the client's framebuffer, so a test can assert the source and not just the
/// result.
#[cfg(test)]
static CURSOR_PX_FROM_SAVE: AtomicUsize = AtomicUsize::new(0);

/// Pixels the last cursor composite took from the save rather than the client's
/// buffer.
#[cfg(test)]
pub(crate) fn cursor_px_from_save_for_test() -> usize {
    CURSOR_PX_FROM_SAVE.load(Ordering::Relaxed)
}

fn save_cursor_under(window: (u32, u32, usize, usize), px: &[u32], cursor: (i32, i32, u32, u32)) {
    let (x, y, tw, rows) = window;
    let mut u = CURSOR_UNDER.lock();
    u.px.clear();
    u.px.extend_from_slice(px);
    u.rect = Some((x, y, tw as u32, rows as u32));
    u.for_cursor = Some(cursor);
}

/// Forget the save, because the pointer is not on the panel where it described.
fn forget_cursor_under() {
    let mut u = CURSOR_UNDER.lock();
    u.rect = None;
    u.for_cursor = None;
}

/// Restore the `(x, y, w, h)` window of the display from the CRTC framebuffer
/// `pixels` (row-major, `src_stride` pixels/row), clipped to the visible
/// `fw`x`fh` area. Used to erase the old cursor before drawing the new one.
#[allow(clippy::too_many_arguments)]
fn restore_rect(
    display: &dyn DisplayScheme,
    pixels: &[u32],
    src_stride: usize,
    fw: u32,
    fh: u32,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
) {
    if src_stride == 0 {
        return;
    }
    let dinfo = display.info();
    let pitch_px = image_pitch_px(src_stride, dinfo.pitch() / 4, dinfo.width, fw);
    let y0 = y.max(0);
    let y1 = cursor_blit::span_end(y, h).min(fh as i32);
    if y1 <= y0 {
        return;
    }
    let x0 = x.max(0) as u32;
    let x1 = cursor_blit::span_end(x, w).max(0) as u32;
    let width = x1.saturating_sub(x0);
    if width == 0 {
        return;
    }
    let (x0u, cw) = expand_x_for_wc(x0, width, pitch_px);
    if cw == 0 {
        return;
    }
    let x0 = x0u as i32;
    let ch = (y1 - y0) as u32;
    let off = y0 as usize * src_stride + x0 as usize;
    if off >= pixels.len() {
        return;
    }
    display.blit_from(x0 as u32, y0 as u32, &pixels[off..], src_stride, cw, ch);
}

/// Page-flip to `fb_id` and queue a completion event for the card fd.
///
/// `crtc_id`/`user_data` come from the page-flip request and are echoed back in
/// the `drm_event_vblank` so libdrm's event loop can match the flip.
/// Fallback synthetic vblank rate when no CRTC mode is active. Pacing flip
/// completions to the active mode's refresh (or this fallback) keeps an
/// unthrottled compositor loop from spinning.
///
/// Period and [`vblank_seq_now`] must always use the same divisor: the old
/// pair (period 16_666_667 ns vs sequence `now_ns * 60 / 1e9`) drifted and
/// compositors that derive nsec/MSC from both clocks reported ~55 Hz.
const FALLBACK_VBLANK_HZ: u64 = 60;

/// The monotonic clock in nanoseconds. A `u64` of nanoseconds spans 584 years,
/// so the conversion cannot actually fail.
#[inline]
fn monotonic_ns() -> u64 {
    u64::try_from(kernel_hal::timer::timer_now().as_nanos()).unwrap_or(u64::MAX)
}

/// The lattice the synthetic vblank is counted on: the counter is `base_seq`
/// plus the whole `period_ns` elapsed since `base_ns`, and the vblank
/// boundaries are `base_ns + k * period_ns`.
///
/// The anchor is the whole point. The counter used to be the plain
/// `now_ns / period_ns`, which stops being a counter at all the moment the
/// period moves: it is then a different scale of the same clock. One hour into
/// a session at 144 Hz it reads 518400; the instant wlroots commits
/// `MODE_ID = 0` to turn the output off, `reset_vblank_period` drops the period
/// back to the 60 Hz fallback and the very same clock reads 216000. **The
/// vblank counter went backwards by three hundred thousand**, and it is not a
/// 144 Hz panel that is needed to see it: any refresh change at all rescales
/// it, the 60 -> 59.94 of an ordinary monitor included, and every drop to a
/// lower refresh goes backwards.
///
/// What that costs is not cosmetic. A `WAIT_VBLANK` already waiting on an
/// absolute target just past the old counter is suddenly three hundred thousand
/// vblanks short of it: the blocking form sits until its 3 s cap and then
/// reports a sequence the caller never asked about, and the `_DRM_VBLANK_EVENT`
/// form -- which has no cap, and is re-queued one vblank at a time until the
/// counter reaches `due_seq` -- never fires again for that open, so a
/// compositor pacing on vblank events stops dead. Page-flip completions are
/// stamped with the same counter, so wlroots' presentation feedback and Xorg
/// Present's MSC see time run backwards across the modeset too.
///
/// Linux has no such step. `drm_crtc_vblank_off`/`_on` keep the accumulated
/// `vblank->count` and only re-anchor the time base underneath it, which is
/// exactly what [`VblankLattice::set_period`] does: the last boundary reached
/// keeps the sequence it already had and the new period starts from it. The
/// counter is continuous across the change and still a pure function of the
/// clock, so [`vblank_deadline_for_seq`] stays exact rather than a poll.
struct VblankLattice {
    /// Instant of the vblank numbered [`Self::base_seq`].
    base_ns: u64,
    /// Sequence of the vblank at [`Self::base_ns`].
    base_seq: u64,
    /// Nanoseconds per vblank since the anchor. Never 0 -- a zero period is an
    /// immediately-and-forever-due timer, and [`Self::ticks_since_base`]
    /// divides by it; [`set_vblank_hz`] is the only way in and clamps there, so
    /// the guarantee has exactly one place to hold.
    period_ns: u64,
}

impl VblankLattice {
    /// Whole vblanks elapsed since the anchor.
    fn ticks_since_base(&self, now_ns: u64) -> u64 {
        now_ns.saturating_sub(self.base_ns) / self.period_ns
    }

    /// The counter at `now_ns`, before the 32-bit truncation the uAPI imposes.
    fn seq_full(&self, now_ns: u64) -> u64 {
        self.base_seq.saturating_add(self.ticks_since_base(now_ns))
    }

    /// The instant the counter reaches `seq` (the anchor, if `seq` is behind it).
    fn boundary_ns(&self, seq: u64) -> u64 {
        self.base_ns.saturating_add(
            seq.saturating_sub(self.base_seq)
                .saturating_mul(self.period_ns),
        )
    }

    /// The most recent boundary at or before `now_ns`.
    fn last_boundary_ns(&self, now_ns: u64) -> u64 {
        self.boundary_ns(self.seq_full(now_ns))
    }

    /// Switch to `period_ns` without moving the counter: re-anchor on the last
    /// boundary reached, which keeps the sequence it already had.
    fn set_period(&mut self, now_ns: u64, period_ns: u64) {
        let ticks = self.ticks_since_base(now_ns);
        self.base_ns = self
            .base_ns
            .saturating_add(ticks.saturating_mul(self.period_ns));
        self.base_seq = self.base_seq.saturating_add(ticks);
        self.period_ns = period_ns;
    }
}

lazy_static::lazy_static! {
    /// Anchored on the boot epoch at the 60 Hz fallback, so a session that
    /// never sets a mode counts exactly what `now_ns / period` used to.
    static ref VBLANK_LATTICE: Mutex<VblankLattice> = Mutex::new(VblankLattice {
        base_ns: 0,
        base_seq: 0,
        period_ns: 1_000_000_000 / FALLBACK_VBLANK_HZ,
    });
}

/// Current synthetic vblank period in nanoseconds (at least 1).
///
/// Only the tests ask for the period on its own. Every production reader wants
/// the period AND something else off the lattice -- the counter, a boundary --
/// and takes them under one lock, because two reads could straddle a modeset
/// and disagree about which refresh they were describing.
#[cfg(test)]
#[inline]
fn vblank_period_ns() -> u64 {
    VBLANK_LATTICE.lock().period_ns
}

/// Pace the synthetic vblank at `hz`, keeping the counter continuous.
fn set_vblank_hz(hz: u64) {
    let now_ns = monotonic_ns();
    let period_ns = (1_000_000_000 / hz.max(1)).max(1);
    VBLANK_LATTICE.lock().set_period(now_ns, period_ns);
}

/// Refresh rate (Hz) from a `drm_mode_modeinfo` blob: prefer `vrefresh`, else
/// derive it from the timings the way Linux's `drm_mode_vrefresh` does.
///
/// The derivation ROUNDS TO NEAREST (`DIV_ROUND_CLOSEST`), and that is not
/// cosmetic. A pixel clock is stored in whole kHz, so it cannot express an
/// exact 60 Hz for most timings: the 1920x1080 mode this driver itself
/// advertises comes to 139900 kHz over a 2080x1121 total, which is 59.9995 Hz.
/// Truncating division called that **59**, and `set_vblank_period_from_modeinfo`
/// turned it into a 16.95 ms synthetic vblank instead of 16.67 ms -- every
/// frame paced 1.7% slow. Nine of the thirteen common modes `make_modeinfo`
/// builds were affected. This path is reached whenever a client leaves
/// `vrefresh` at 0 and lets the kernel compute it, which is legal and what
/// Linux expects (SETCRTC and the atomic MODE_ID blob both land here).
///
/// `None` if the blob is unusable.
pub fn refresh_hz_from_modeinfo(data: &[u8]) -> Option<u64> {
    if data.len() < 28 {
        return None;
    }
    let vrefresh = u32::from_ne_bytes([data[24], data[25], data[26], data[27]]) as u64;
    if vrefresh > 0 {
        return Some(vrefresh);
    }
    let clock_khz = u32::from_ne_bytes([data[0], data[1], data[2], data[3]]) as u64;
    let htotal = u16::from_ne_bytes([data[10], data[11]]) as u64;
    let vtotal = u16::from_ne_bytes([data[20], data[21]]) as u64;
    if clock_khz == 0 || htotal == 0 || vtotal == 0 {
        return None;
    }
    let num = clock_khz * 1000;
    let den = htotal * vtotal;
    Some((num + den / 2) / den)
}

/// Set the synthetic vblank period from a `drm_mode_modeinfo` (68 bytes).
/// Falls back to [`FALLBACK_VBLANK_HZ`] when the mode has no usable refresh.
pub fn set_vblank_period_from_modeinfo(data: &[u8]) {
    set_vblank_hz(refresh_hz_from_modeinfo(data).unwrap_or(FALLBACK_VBLANK_HZ));
}

/// Reset synthetic vblank pacing to the 60 Hz fallback (no active mode).
pub fn reset_vblank_period() {
    set_vblank_hz(FALLBACK_VBLANK_HZ);
}

/// Outcome of a legacy/`PAGE_FLIP` or atomic flip-with-event request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlipError {
    /// A previous flip's completion event has not been posted yet (Linux EBUSY).
    Busy,
    /// The frame could not be put on the screen, and why.
    ///
    /// Carries the reason so the ioctl arm can apply the same policy `SETCRTC`
    /// does (see `present_failed` there): a missing framebuffer is the client's
    /// own error and fails the ioctl with `ENOENT`, while a frame that merely
    /// could not be copied is reported and accepted. Collapsing all three to
    /// one `Failed` answered `EIO` for every one of them, and wlroots escalates
    /// an unexpected page-flip failure into an output teardown -- it drops DRM
    /// master and the desktop falls back to the text console. `SETCRTC` was
    /// given this distinction and the flip path was left without it, so the
    /// identical condition was survivable on one and fatal on the other.
    Present(PresentError),
}

/// `want_event`: the request carried `DRM_MODE_PAGE_FLIP_EVENT`. Without it
/// Linux queues nothing; this used to queue a completion regardless, so a
/// client flipping without events (and therefore never reading the fd) grew
/// the event queue without bound and left the fd permanently readable.
pub fn page_flip(
    fb_id: u32,
    crtc_id: u32,
    user_data: u64,
    want_event: bool,
    file: &Arc<DrmFileState>,
) -> Result<(), FlipError> {
    flip_presenting(crtc_id, user_data, want_event, file, || {
        present_now_checked(fb_id, crtc_id, None)
    })
}

/// [`page_flip`] for a request that arrived on node `minor`: the frame goes to
/// that node's card (see [`present_on_checked`]).
pub fn page_flip_on(
    minor: u32,
    fb_id: u32,
    crtc_id: u32,
    user_data: u64,
    want_event: bool,
    file: &Arc<DrmFileState>,
) -> Result<(), FlipError> {
    flip_presenting(crtc_id, user_data, want_event, file, || {
        present_on_checked(minor, fb_id, crtc_id, None)
    })
}

fn flip_presenting(
    crtc_id: u32,
    user_data: u64,
    want_event: bool,
    file: &Arc<DrmFileState>,
    present: impl FnOnce() -> Result<(), PresentError>,
) -> Result<(), FlipError> {
    // One outstanding flip-complete per CRTC — same rule as Linux. The
    // coalesced timer keeps a *queue* (never an overwritten `Option`), so a
    // second flip / WAIT_VBLANK never silently drops the first completion — that
    // drop once left wlroots handling a stale event and `wl_list_remove`ing an
    // already-cleared listener (SIGSEGV @ 0x8 in labwc).
    //
    // If a completion is still outstanding, do NOT refuse the flip with EBUSY:
    // this is a software framebuffer with no hardware flip FIFO, and wlroots
    // escalates an unexpected page-flip EBUSY into an output teardown — it drops
    // DRM master and the desktop falls back to the text console ("se dibuja y
    // desaparece"). Deliver the outstanding completion NOW and accept the flip;
    // one event per flip is still preserved, only this frame is un-paced.
    if !settle_outstanding_flip_on(crtc_id) {
        // Only a delivery that never finished gets here (see
        // `settle_outstanding_flip`). EBUSY is the last resort; proceeding
        // with FLIP_EVENT_PENDING still set risks a double-delivery.
        return Err(FlipError::Busy);
    }
    let present = present();
    // A framebuffer that is not there, and a display that refused the frame,
    // fail the flip, and they owe no completion: the ioctl answers an error,
    // so the client does not wait for one (Linux: a driver's failed
    // `page_flip` returns its error and queues no event). For the others the
    // flip stands: the event MUST still be queued, because a client that
    // asked for one and does not get it blocks in `poll()` on the card fd for
    // a frame that will never be reported -- the frame loop stops dead, which
    // is worse than a frame that was not copied.
    if let Err(e) = present {
        if !e.flip_still_completes() {
            return Err(FlipError::Present(e));
        }
    }
    if want_event {
        schedule_flip_event(crtc_id, user_data, file);
    }
    match present {
        Ok(()) => Ok(()),
        Err(e) => Err(FlipError::Present(e)),
    }
}

/// Deliver a page-flip completion at the next synthetic vblank boundary rather
/// than immediately. This is the throttle that keeps a Wayland compositor's
/// frame loop from spinning: it renders a frame, page-flips, then blocks in
/// `poll()`/`read()` on the card fd until we post the flip event here — so the
/// loop runs at most once per [`vblank_period_ns`]. If that slot is already in
/// the past (present took ≥ one period, or the compositor was idle) the event
/// is delivered immediately: waiting *another* full period on top of a missed
/// slot locked the desktop at half rate. Catch-up still never exceeds the
/// active refresh, because a frame that finished on time keeps its remaining
/// wait.
///
/// Pending DRM completions share one `timer_set` arm (labwc/lunarbar used to
/// enqueue a fresh Box per flip/vblank), but the jobs themselves live in a
/// queue — never overwrite — so every successful flip still gets its event.
enum PendingDrmTimer {
    Flip {
        crtc_id: u32,
        user_data: u64,
        /// Deliver onto this open's event queue (Weak so close can Drop).
        file: Weak<DrmFileState>,
        /// The request carried `DRM_MODE_PAGE_FLIP_EVENT`: the completion
        /// goes on the fd. A commit with only an `OUT_FENCE_PTR` owes the
        /// CRTC the same completion (`prepare_signaling` creates the
        /// `drm_pending_vblank_event` for either) but no event: its
        /// `file_priv` stays NULL.
        event: bool,
        /// The syncobj behind the commit's `OUT_FENCE_PTR` sync_file, if
        /// any: signaled when the completion is delivered, whether or not
        /// the fd is still open (`drm_send_event_helper` signals `e->fence`
        /// before it looks at `file_priv`).
        out_fence: Option<u32>,
        /// The process that queued it ([`cancel_events_for_exit`]).
        pid: u64,
    },
    // `seq` is intentionally not stored: we recompute it from `vblank_seq_now()`
    // at delivery time so the event carries the sequence that actually just
    // completed (the timer fires at the next vblank boundary), rather than a
    // sequence that was stale by the time the timer fires. `due_seq` is the
    // vblank the caller asked for (`drm_wait_vblank.request.sequence`,
    // absolute): the job stays queued, one vblank tick at a time, until the
    // counter reaches it.
    Vblank {
        signal: u64,
        due_seq: u32,
        file: Weak<DrmFileState>,
        _slot: file_state::EventSlot,
        pid: u64,
    },
    /// A `CRTC_QUEUE_SEQUENCE` event: paced exactly like a vblank wait,
    /// delivered as a `DRM_EVENT_CRTC_SEQUENCE` (`user_data`, `time_ns`
    /// and a 64-bit `sequence`; not the vblank event's layout).
    Sequence {
        user_data: u64,
        due_seq: u32,
        file: Weak<DrmFileState>,
        _slot: file_state::EventSlot,
        pid: u64,
    },
}

impl PendingDrmTimer {
    fn file_ptr(&self) -> *const DrmFileState {
        match self {
            Self::Flip { file, .. } | Self::Vblank { file, .. } | Self::Sequence { file, .. } => {
                file.as_ptr()
            }
        }
    }

    fn pid(&self) -> u64 {
        match self {
            Self::Flip { pid, .. } | Self::Vblank { pid, .. } | Self::Sequence { pid, .. } => *pid,
        }
    }
}

lazy_static::lazy_static! {
    static ref PENDING_DRM_TIMERS: Mutex<VecDeque<PendingDrmTimer>> =
        Mutex::new(VecDeque::new());
}
static DRM_TIMER_ARMED: AtomicBool = AtomicBool::new(false);
/// True between [`schedule_flip_event`] and the matching [`queue_flip_event`].
static FLIP_EVENT_PENDING: AtomicBool = AtomicBool::new(false);

/// How many page-flip completions are queued OR mid-delivery.
///
/// `FLIP_EVENT_PENDING` alone could not express "mid-delivery", and two things
/// broke on that. `deliver_pending_drm_timer` drains the whole queue into a
/// local `Vec` and only clears the latch later, inside `queue_flip_event`; in
/// that window `clear_stale_flip_pending` sees a queue with no `Flip` in it,
/// concludes the latch is stale and clears it -- so the "one flip outstanding"
/// invariant is gone and two frames can reach the scanout inside one vblank
/// period. And `queue_flip_event` cleared the latch unconditionally, so
/// delivering the first of two queued flips marked the second as not pending,
/// after which a further flip skipped the flush entirely and the queue held two.
///
/// This counts both states, so the latch is cleared exactly when the last flip
/// has been delivered or cancelled and not a moment sooner.
static FLIPS_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Account for one flip leaving the queued-or-delivering population, clearing
/// the latch only when it was the last one.
fn flip_in_flight_done() {
    // `fetch_update` rather than a bare decrement: a cancel path may already
    // have taken the count to zero, and wrapping below zero would latch
    // `FLIP_EVENT_PENDING` on forever (a permanent EBUSY, which wlroots turns
    // into an output teardown).
    let prev = FLIPS_IN_FLIGHT
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            Some(n.saturating_sub(1))
        })
        .unwrap_or(0);
    if prev <= 1 {
        FLIP_EVENT_PENDING.store(false, Ordering::Release);
    }
}

fn deliver_pending_drm_timer() {
    DRM_TIMER_ARMED.store(false, Ordering::Release);
    deliver_due_drm_timers();
}

/// The delivery itself, for [`hw_vblank::poll_soon`] too, which is not the
/// armed timer and so leaves `DRM_TIMER_ARMED` alone.
fn deliver_due_drm_timers() {
    // Everything scheduled for this vblank boundary completes together — the
    // queue holds at most one Flip (flush_pending_flip_completions drains any
    // outstanding one before accepting a new flip) plus any vblank waits.
    //
    // Only the jobs whose vblank has come leave the queue; the rest stay in
    // it, in order and keeping it, under one acquisition of its lock -- the
    // shape `send_pending_vblank_events_on_off` already uses. This used to
    // `drain(..)` the whole queue into a local and push the not-due ones back
    // after, and in that window the queue said it held no waits at all: a
    // reader on another thread sees a job it is still owed simply gone, with
    // nothing to tell it from the truth. In the suite that reader is whichever
    // test asserts about its own job while a timer armed by an earlier test
    // fires on an async-std pool thread, so the test that failed was never
    // the one at fault.
    // One sample for the whole delivery: counter and time together.
    let (now_seq, now_time_ns) = vblank_seq_and_time_now();
    let held = hw_vblank::flip_held();
    let jobs = take_due_jobs(now_seq, held);
    deliver_claimed(jobs, Some((now_seq, now_time_ns)));
    if held {
        hw_vblank::poll_soon();
    }
    // Something scheduled while we delivered: arm one more shot.
    if !PENDING_DRM_TIMERS.lock().is_empty() {
        arm_coalesced_drm_timer_locked();
    }
}

/// Take the jobs whose vblank has come off the queue, claimed for delivery
/// in the same acquisition of its lock ([`delivery_claim`]).
fn take_due_jobs(now_seq: u32, held: bool) -> Vec<Claimed> {
    let mut queue = PENDING_DRM_TIMERS.lock();
    // Its vblank has come, wrap-safe; a flip's has unless the hardware
    // counter says the real one has not ([`hw_vblank`]).
    let due_now = |job: &PendingDrmTimer| match job {
        PendingDrmTimer::Flip { .. } => !held,
        PendingDrmTimer::Vblank { due_seq, .. } | PendingDrmTimer::Sequence { due_seq, .. } => {
            (due_seq.wrapping_sub(now_seq) as i32) <= 0
        }
    };
    let mut due = Vec::new();
    let mut waiting = VecDeque::with_capacity(queue.len());
    while let Some(job) = queue.pop_front() {
        if due_now(&job) {
            due.push(job);
        } else {
            waiting.push_back(job);
        }
    }
    *queue = waiting;
    delivery_claim::claim_all(&queue, due)
}

/// Post jobs taken off the queue, each only if its delivery wins the claim
/// over a cancellation ([`delivery_claim`]): a job cancelled after it left
/// the queue is dropped unsent, its out-fence and flip count already
/// settled by the canceller. `now` is the vblank sample the events carry;
/// `None` takes one if a vblank or sequence event needs it.
fn deliver_claimed(jobs: Vec<Claimed>, mut now: Option<(u32, u64)>) {
    for Claimed { job, guard } in jobs {
        if !guard.win_delivery() {
            continue;
        }
        match job {
            PendingDrmTimer::Flip {
                crtc_id,
                user_data,
                file,
                event,
                out_fence,
                ..
            } => complete_flip(crtc_id, user_data, file, event, out_fence),
            PendingDrmTimer::Vblank { signal, file, .. } => {
                if let Some(file) = file.upgrade() {
                    let (seq, _) = *now.get_or_insert_with(vblank_seq_and_time_now);
                    queue_vblank_event(&file, seq, signal);
                }
            }
            PendingDrmTimer::Sequence {
                user_data, file, ..
            } => {
                if let Some(file) = file.upgrade() {
                    let (seq, time_ns) = *now.get_or_insert_with(vblank_seq_and_time_now);
                    queue_crtc_sequence_event(&file, seq, time_ns, user_data);
                }
            }
        }
        drop(guard);
    }
}

fn arm_coalesced_drm_timer_locked() {
    // `swap(true)` returns the previous value: if it was already armed, done.
    if DRM_TIMER_ARMED.swap(true, Ordering::AcqRel) {
        return;
    }
    let deadline = next_vblank_deadline();
    let now = kernel_hal::timer::timer_now();
    if deadline <= now {
        // Missed the 60 Hz slot: post the completion on this thread so the
        // compositor does not sit idle for another 16.7 ms (see
        // [`next_vblank_deadline`]). `deliver_pending_drm_timer` clears
        // `DRM_TIMER_ARMED`.
        deliver_pending_drm_timer();
        return;
    }
    // The acquisition of the test lock this arming belongs to, read before the
    // timer is set so the callback can tell whether it still does. In a release
    // build there is no test lock and no guard: this is `#[cfg(test)]` only.
    #[cfg(test)]
    let armed_in = test_globals::acquisition_now();
    kernel_hal::timer::timer_set(
        deadline,
        Box::new(move |_| {
            // A timer armed by a test that has since finished still fires, on
            // an async-std pool thread holding no test lock, up to a vblank
            // period later -- by which time another test is running with jobs
            // of its own. The callback then delivered THAT test's flip, and
            // the test that failed was the one that queued it, not the one
            // that left the timer behind. A callback whose acquisition is no
            // longer the one in force has nothing left to deliver for anybody,
            // so it returns. `DRM_TIMER_ARMED` cannot stand in: one bit, it
            // says only that SOME arming is outstanding, and the tests clear
            // it themselves. This is what `join_as_helper` asks of a helper
            // thread, same counter, same reason: the work has to belong to
            // the section it lands in.
            #[cfg(test)]
            if test_globals::acquisition_now() != armed_in {
                // Still release the armed bit, which is what the delivery
                // below would have done. Left set it would latch:
                // `arm_coalesced_drm_timer_locked` returns early on it, so
                // every later arming in the process would be a no-op and the
                // next test would wait for a timer nobody set.
                DRM_TIMER_ARMED.store(false, Ordering::Release);
                return;
            }
            deliver_pending_drm_timer()
        }),
    );
}

fn arm_coalesced_drm_timer(pending: PendingDrmTimer) {
    PENDING_DRM_TIMERS.lock().push_back(pending);
    arm_coalesced_drm_timer_locked();
}

fn schedule_flip_event(crtc_id: u32, user_data: u64, file: &Arc<DrmFileState>) {
    schedule_flip_completion(crtc_id, user_data, file, true, None);
}

/// [`schedule_flip_event`] for a commit that may owe its completion to an
/// out-fence as well as, or instead of, an event on the fd: `event` is
/// whether the request carried `DRM_MODE_PAGE_FLIP_EVENT`, `out_fence` the
/// syncobj its `OUT_FENCE_PTR` sync_file wraps.
fn schedule_flip_completion(
    crtc_id: u32,
    user_data: u64,
    file: &Arc<DrmFileState>,
    event: bool,
    out_fence: Option<u32>,
) {
    // Set FLIP_EVENT_PENDING and push the job INSIDE the same lock acquisition
    // as arm_coalesced_drm_timer, so that flush_pending_flip_completions can
    // never observe FLIP_EVENT_PENDING = true with an empty queue on SMP. Without
    // this, a timer-interrupt on one CPU could drain the queue between the store
    // and the push on another CPU, leaving a second CPU's concurrent page_flip
    // flush seeing an empty queue yet FLIP_EVENT_PENDING = true -> EBUSY ->
    // wlroots tears down the output on the very first few frames (real hardware,
    // where multi-core interleaving makes the race non-negligible).
    hw_vblank::note_flip();
    {
        let mut q = PENDING_DRM_TIMERS.lock();
        // Inside the queue lock, for the same reason the latch store is: the
        // count and the queue must never be seen disagreeing.
        FLIPS_IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
        FLIP_EVENT_PENDING.store(true, Ordering::Release);
        q.push_back(PendingDrmTimer::Flip {
            crtc_id,
            user_data,
            file: Arc::downgrade(file),
            event,
            out_fence,
            pid: current_pid(),
        });
    }
    arm_coalesced_drm_timer_locked();
}

/// Deliver every queued page-flip completion to the card fd *now* instead of
/// waiting for the synthetic vblank. Called when a new flip arrives while one
/// is still outstanding: a software framebuffer has no hardware flip FIFO, so
/// refusing the new flip with EBUSY is wrong — wlroots escalates an unexpected
/// page-flip / atomic-commit EBUSY into an output teardown, which drops DRM
/// master and drops the desktop back to the text console. Flushing preserves
/// the "one completion outstanding" invariant (we return to zero pending before
/// accepting the new flip) and still delivers exactly one event per flip — no
/// dropped or overwritten completion, so no stale `wl_listener` free in labwc.
/// Pending vblank-wait jobs keep their own pacing and stay queued.
pub(crate) fn flush_pending_flip_completions() {
    // complete_flip locks the file's event queue and clears FLIP_EVENT_PENDING;
    // the PENDING_DRM_TIMERS guard is already dropped, so no nested lock.
    deliver_claimed(take_queued_flips(), None);
}

/// Take every queued flip completion off the queue, claimed for delivery;
/// vblank waits stay, in order.
fn take_queued_flips() -> Vec<Claimed> {
    let mut q = PENDING_DRM_TIMERS.lock();
    let mut kept = VecDeque::with_capacity(q.len());
    let mut flips = Vec::new();
    while let Some(job) = q.pop_front() {
        match job {
            flip @ PendingDrmTimer::Flip { .. } => flips.push(flip),
            other => kept.push_back(other),
        }
    }
    *q = kept;
    delivery_claim::claim_all(&q, flips)
}

/// [`take_queued_flips`] for the flips of one CRTC: the completions of the
/// other CRTCs keep their place and their vblank.
fn take_queued_flips_on(crtc: u32) -> Vec<Claimed> {
    let mut q = PENDING_DRM_TIMERS.lock();
    let mut kept = VecDeque::with_capacity(q.len());
    let mut flips = Vec::new();
    while let Some(job) = q.pop_front() {
        match job {
            PendingDrmTimer::Flip { crtc_id, .. } if crtc_id == crtc => flips.push(job),
            other => kept.push_back(other),
        }
    }
    *q = kept;
    delivery_claim::claim_all(&q, flips)
}

/// Whether CRTC `crtc` has a flip completion outstanding: queued for its
/// vblank, or off the queue and being posted.
fn flip_outstanding_on(crtc: u32) -> bool {
    let q = PENDING_DRM_TIMERS.lock();
    let is_flip = |j: &&PendingDrmTimer| matches!(j, PendingDrmTimer::Flip { .. });
    if q.iter()
        .any(|j| matches!(j, PendingDrmTimer::Flip { crtc_id, .. } if *crtc_id == crtc))
        || delivery_claim::flip_in_delivery_on(&q, crtc)
    {
        return true;
    }
    // A flip counted in flight that is in neither place -- taken off the
    // queue by a path that registers no claim, or a count that lost its
    // deliverer -- cannot be told apart by CRTC, so it holds every CRTC, as
    // the one latch did.
    let accounted = q.iter().filter(is_flip).count() + delivery_claim::flips_in_delivery(&q);
    FLIPS_IN_FLIGHT.load(Ordering::Acquire) > accounted
}

/// Self-heal a stale "flip pending" latch.
///
/// A true pending flag with no queued flip is inconsistent and can make
/// userspace see a persistent EBUSY, which wlroots escalates into output
/// teardown. If no queued flip exists, clear the latch and continue.
fn clear_stale_flip_pending() {
    // The QUEUE is not the population: `deliver_pending_drm_timer` drains it
    // into a local before delivering, so a flip that is mid-delivery appears in
    // neither place. Ask the counter, which covers both, or this "self-heal"
    // becomes the bug -- clearing the latch for a flip that has not been
    // delivered yet and letting a second frame through inside one vblank.
    if FLIPS_IN_FLIGHT.load(Ordering::Acquire) == 0 {
        FLIP_EVENT_PENDING.store(false, Ordering::Release);
    }
}

/// How long [`settle_outstanding_flip`] waits for a completion that the timer
/// has taken off the queue but not yet posted, counted in spins. The window is
/// microseconds (build a 32-byte event, take the fd's queue lock, push); the
/// limit only exists so that a counter which has somehow lost its deliverer
/// cannot hold a syscall forever.
const FLIP_DELIVERY_SPIN_LIMIT: u32 = 1 << 22;

/// Bring the CRTC to "no completion outstanding" before a new flip or atomic
/// commit is accepted. `true` when it is; `false` only when a completion stayed
/// mid-delivery for the whole of [`FLIP_DELIVERY_SPIN_LIMIT`].
///
/// Three things can hold the latch: a flip still queued for the synthetic
/// vblank (delivered now, see [`flush_pending_flip_completions`]); a latch
/// left set with nothing behind it (cleared, see [`clear_stale_flip_pending`]);
/// and a completion the timer is delivering at this very moment.
/// `deliver_pending_drm_timer` drains the queue into a local before it posts
/// anything, so for those few microseconds the job is in neither place while
/// the counter still says one in flight -- and it must, or a second frame
/// gets through inside one vblank. On one CPU that window never overlaps a
/// syscall: the timer IRQ runs to completion first. With two, the compositor's
/// next PAGE_FLIP can land exactly there, and this used to answer EBUSY -- the
/// "safety net that should not trigger" -- which wlroots escalates into an
/// output teardown (DROP_MASTER, and the desktop drops to the text console).
/// The deliverer is on another CPU (another thread, under libos) and holds
/// nothing this path needs, so wait for it.
///
/// Per CRTC, as in Linux, where the one outstanding completion is
/// `crtc->state->event` of that CRTC. This was one latch for every CRTC:
/// with a monitor on each of two cards, a flip on one delivered the other's
/// completion at once, so each output was told its frame was up as soon as
/// the OTHER one flipped, and both frame loops ran unpaced, feeding each
/// other. Only this CRTC's completions are flushed now; the others keep
/// their vblank.
fn settle_outstanding_flip_on(crtc: u32) -> bool {
    let mut spins = 0u32;
    loop {
        if !flip_outstanding_on(crtc) {
            return true;
        }
        deliver_claimed(take_queued_flips_on(crtc), None);
        if !flip_outstanding_on(crtc) {
            return true;
        }
        if spins >= FLIP_DELIVERY_SPIN_LIMIT {
            return false;
        }
        for _ in 0..64 {
            core::hint::spin_loop();
        }
        spins += 64;
    }
}

/// [`settle_outstanding_flip_on`] for every CRTC at once: the latch as it
/// was before completions were per CRTC.
#[allow(dead_code)]
fn settle_outstanding_flip() -> bool {
    let mut spins = 0u32;
    loop {
        if !FLIP_EVENT_PENDING.load(Ordering::Acquire) {
            return true;
        }
        flush_pending_flip_completions();
        if !FLIP_EVENT_PENDING.load(Ordering::Acquire) {
            return true;
        }
        clear_stale_flip_pending();
        if !FLIP_EVENT_PENDING.load(Ordering::Acquire) {
            return true;
        }
        if spins >= FLIP_DELIVERY_SPIN_LIMIT {
            return false;
        }
        // Mid-delivery. Give the deliverer a moment before looking again --
        // re-flushing on every pass would only hammer the queue lock it may be
        // about to take for a follow-up arm -- and flush again on the next
        // pass in case another client queued a flip of its own meanwhile.
        for _ in 0..64 {
            core::hint::spin_loop();
        }
        spins += 64;
    }
}

/// Deliver a `DRM_EVENT_VBLANK` (from a `WAIT_VBLANK` that asked for an event)
/// once the synthetic vblank counter reaches `due_seq` -- and never before the
/// next vblank boundary even if `due_seq` has already passed, for the same
/// anti-spin reason as [`schedule_flip_event`]. `signal` is the caller's
/// opaque token echoed back in the event's `user_data`.
pub fn schedule_vblank_event(signal: u64, due_seq: u32, file: &Arc<DrmFileState>) -> Option<()> {
    let _slot = file.reserve_event()?;
    arm_coalesced_drm_timer(PendingDrmTimer::Vblank {
        signal,
        due_seq,
        file: Arc::downgrade(file),
        _slot,
        pid: current_pid(),
    });
    Some(())
}

/// Deliver a `DRM_EVENT_CRTC_SEQUENCE` (from `CRTC_QUEUE_SEQUENCE`) once the
/// counter reaches `due_seq`, paced like [`schedule_vblank_event`]: Linux
/// sends a passed target's event at once (`drm_crtc_queue_sequence_ioctl`),
/// which here would turn Xorg's sequence-paced loop into a spin.
pub fn schedule_crtc_sequence_event(data: u64, due: u32, f: &Arc<DrmFileState>) -> Option<()> {
    let _slot = f.reserve_event()?;
    arm_coalesced_drm_timer(PendingDrmTimer::Sequence {
        user_data: data,
        due_seq: due,
        file: Arc::downgrade(f),
        _slot,
        pid: current_pid(),
    });
    Some(())
}

/// Drop not-yet-posted flip/vblank timer jobs (device-wide).
///
/// Readable event bytes live on each [`DrmFileState`] and are cleared when that
/// file drops. NOT called from `DROP_MASTER` any more -- that was Linux-divergent
/// and broke real-hardware boots: pending DRM events belong to the drm_file that
/// queued them and SURVIVE a master drop (Linux only destroys them when the
/// file closes). Eclipse's single global event stream meant a TRANSIENT
/// DROP_MASTER from a probing client (Xwayland during session bring-up)
/// landed inside the ~one-vblank window between labwc's page-flip and its
/// completion, swallowed the flip event, and wlroots then waited on it
/// forever: the desktop froze on its very first frame until a VT
/// switch-away/back forced seatd to re-enable the session (fresh modeset +
/// flip). Cancellation now happens on file close ([`DrmFileState`]'s Drop) and
/// on the flip owner's EXIT (see `cancel_events_for_exit`).
pub fn cancel_pending_events() {
    PENDING_DRM_TIMERS.lock().clear();
    DRM_TIMER_ARMED.store(false, Ordering::Release);
    FLIPS_IN_FLIGHT.store(0, Ordering::Release);
    FLIP_EVENT_PENDING.store(false, Ordering::Release);
}

/// The CRTC going off sends the vblank and sequence events still waiting
/// for their vblank, now and with the count there is, as
/// `drm_crtc_vblank_off` does ("Sending premature vblank event on
/// disable"): a pipe that is off has no vblank coming, and a client that
/// paced itself on the event would wait on it for as long as the pipe
/// stayed off. Flip completions stay: `drm_crtc_vblank_off` walks only
/// `vblank_event_list`, and the flip's own completion is the CRTC's.
/// The jobs leave the queue under its lock and are delivered outside it,
/// since delivery takes the file's event lock and wakes its pollers.
fn send_pending_vblank_events_on_off() {
    let taken = take_vblank_waits();
    if taken.is_empty() {
        return;
    }
    deliver_claimed(taken, Some(vblank_seq_and_time_now()));
}

/// Take the vblank and sequence events off the queue, claimed for
/// delivery; flip completions stay.
fn take_vblank_waits() -> Vec<Claimed> {
    let mut q = PENDING_DRM_TIMERS.lock();
    let (taken, kept): (Vec<_>, Vec<_>) = q
        .drain(..)
        .partition(|job| !matches!(job, PendingDrmTimer::Flip { .. }));
    q.extend(kept);
    delivery_claim::claim_all(&q, taken)
}

/// Drain timer jobs that target a closing drm_file (by raw pointer identity).
fn cancel_pending_timers_for_file(file_ptr: *const DrmFileState) {
    cancel_pending_timers_where(|_, file| core::ptr::eq(file, file_ptr));
}

/// Drain the timer jobs `doomed` picks by owner (pid, file), and only those:
/// every other file's and process's stay queued, with their place. Jobs a
/// delivery has already taken off the queue but not yet posted are
/// cancelled too, unless that delivery won them first ([`delivery_claim`]).
/// Returns how many jobs it cancelled.
fn cancel_pending_timers_where(doomed: impl Fn(u64, *const DrmFileState) -> bool) -> usize {
    let mut cancelled = 0usize;
    let mut cleared_flip = 0usize;
    // The out-fences of the completions dropped here. Linux keeps the event
    // (`drm_events_release` only forgets its `file_priv`) and signals its
    // fence when the CRTC completes; this drops the completion with the
    // file, so the fence signals now rather than never: its sync_file may
    // be in another process's hands (a release fence handed to a client).
    let mut orphaned_fences = Vec::new();
    {
        let mut q = PENDING_DRM_TIMERS.lock();
        q.retain(|job| {
            if doomed(job.pid(), job.file_ptr()) {
                cancelled += 1;
                if let PendingDrmTimer::Flip { out_fence, .. } = job {
                    cleared_flip += 1;
                    orphaned_fences.extend(*out_fence);
                }
                false
            } else {
                true
            }
        });
        // Under the same guard: a job is either still queued or claimed,
        // never neither while this looks.
        let (taken, flips) = delivery_claim::cancel_in_delivery(&q, &doomed, &mut orphaned_fences);
        cancelled += taken;
        cleared_flip += flips;
    }
    for handle in orphaned_fences {
        let _ = zcore_drivers::scheme::syncobj::signal(handle);
    }
    for _ in 0..cleared_flip {
        flip_in_flight_done();
    }
    cancelled
}

/// Cancel every pending flip, vblank and sequence completion `pid` queued.
/// Called from `release_process` (process exit): a dead client must not
/// leave a timer that later feeds a reader a stale `user_data` (its fd may
/// live on in another process through a shared reference).
///
/// The selection is per job ([`PendingDrmTimer::pid`]), never a single
/// global "last flipper" pid: that used to gate the whole cancellation, so
/// a process whose `WAIT_VBLANK` / `CRTC_QUEUE_SEQUENCE` was queued while
/// another process flipped left its events behind when it exited. Jobs a
/// delivery took off the queue and has not posted yet are cancelled as
/// well ([`delivery_claim`]).
///
/// Only the jobs `pid` queued go, through the path a file's close takes
/// (out-fences signaled, the flip count given back one by one): every
/// other process's events, flips and out-fences stay queued.
pub fn cancel_events_for_exit(pid: u64) {
    if pid == 0 {
        return;
    }
    let owned = cancel_pending_timers_where(|job_pid, _| job_pid == pid);
    if owned > 0 {
        kernel_hal::klog_info!(
            "[drm] pid={} exited with {} DRM completion(s) pending -- cancelled",
            pid,
            owned
        );
    }
}

/// Advance the synthetic vblank clock and return the monotonic instant the next
/// completion event may fire at: one [`vblank_period_ns`] past the previous vblank.
///
/// Cap at the active refresh when the compositor is on time. When the slot is
/// already in the past, return `now` (catch-up) instead of waiting until the
/// *next* grid boundary: that extra wait was the half-rate lock. Catch-up still
/// never exceeds the active refresh, because a frame that finished inside the
/// period keeps the remaining wait. The completed slot is snapped to the
/// lattice shared with [`vblank_seq_now`], so a catch-up does not leave the
/// phase sitting off-grid.
fn next_vblank_deadline() -> Duration {
    let now = kernel_hal::timer::timer_now();
    let now_ns = u64::try_from(now.as_nanos()).unwrap_or(u64::MAX);
    // One look at the lattice, for both the period and the boundary, at the
    // `now_ns` already read: two reads could straddle a modeset and disagree,
    // and a second clock sample could put the "completed" boundary AFTER
    // `now_ns` and so make the next frame wait a period and a bit. Taken
    // before `DRM_STATE` so the two locks never nest either.
    let (period, last_boundary) = {
        let lattice = VBLANK_LATTICE.lock();
        (lattice.period_ns, lattice.last_boundary_ns(now_ns))
    };
    let mut st = DRM_STATE.lock();
    let last_ns = u64::try_from(st.next_vblank.as_nanos()).unwrap_or(0);
    // There has been no vblank at all yet: `next_vblank` starts at zero and
    // only a completion (or a test) ever seeds it, so the FIRST frame of a
    // boot measured its "time since the last vblank" from the epoch. On
    // hardware that printed `missed refresh slot (12430386us since last
    // vblank)` at the very first present -- twelve seconds, which is the
    // uptime, not a missed frame. Worse than cosmetic: that message is
    // deliberately one-shot, so the first frame spent it and a REAL catch-up
    // later in the session could never be reported. Seed the lattice and
    // deliver immediately, silently, which is what the catch-up arm below
    // would do anyway.
    if last_ns == 0 {
        st.next_vblank = Duration::from_nanos(last_boundary);
        return now;
    }
    let next_from_last = last_ns.saturating_add(period);
    if next_from_last <= now_ns {
        static CATCHUP_LOGGED: AtomicBool = AtomicBool::new(false);
        if !CATCHUP_LOGGED.swap(true, Ordering::Relaxed) {
            kernel_hal::klog_info!(
                "[drm] vblank catch-up: missed refresh slot ({}us since last vblank) -- \
                 delivering immediately; waiting another full period here was locking half rate",
                now.saturating_sub(st.next_vblank).as_micros()
            );
        }
        // Record the period cell we just completed, not `now`, so the next
        // frame waits only the remainder of the current period.
        st.next_vblank = Duration::from_nanos(last_boundary);
        now
    } else {
        st.next_vblank = Duration::from_nanos(next_from_last);
        Duration::from_nanos(next_from_last)
    }
}

/// Forget the compositor's VT ownership (on DROP_MASTER / compositor exit) so a
/// subsequent text-only session is never gated off the display or input.
pub fn clear_graphics_owner() {
    #[cfg(test)]
    test_globals::assert_held("drm::GRAPHICS_OWNER");
    DRM_STATE.lock().graphics_vt = None;
}

/// One-shot: log the first present so a black-screen bring-up shows whether the
/// compositor is presenting at all, and via which path.
static PRESENT_LOGGED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// One-shot: log the first VT-gated drop so we can tell "compositor never
/// presented" (no present log) from "presents are being suppressed because a
/// text VT is foreground" (this log).
static PRESENT_VT_DROP_LOGGED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

pub fn present_now(fb_id: u32, crtc_id: u32) -> bool {
    present_now_region(fb_id, crtc_id, None)
}

/// Like [`present_now`], but `rect` (`x, y, width, height`) restricts the
/// software-KMS blit to that region instead of the whole frame — see
/// [`scanout_region`]. `DRM_IOCTL_MODE_DIRTYFB`'s clip rects flow through
/// here. Ignored on the hardware-KMS path: a real driver's `page_flip` scans
/// out via its own GPU DMA, not the CPU blit this exists to shrink.
pub fn present_now_region(fb_id: u32, crtc_id: u32, rect: Option<(u32, u32, u32, u32)>) -> bool {
    present_now_checked(fb_id, crtc_id, rect).is_ok()
}

/// [`present_now_region`], but naming the reason on failure — see
/// [`PresentError`]. `SETCRTC`/`SETPLANE` use this so a modeset is not failed
/// with `EIO` over a frame that merely could not be copied.
pub fn present_now_checked(
    fb_id: u32,
    crtc_id: u32,
    rect: Option<(u32, u32, u32, u32)>,
) -> Result<(), PresentError> {
    let asked_for_a_rect = rect.is_some();
    // An explicit present is a client putting pixels on this CRTC, so it is on
    // again. See `set_crtc_blanked` for why this un-blanks rather than failing
    // the flip the way Linux does for a disabled CRTC; and a pipe showing a
    // frame has a mode, so a `SETCRTC` that disabled it is undone too.
    // Before the pause is looked at: one the pause drops turns the CRTC on
    // like any other, or the resume, which leaves a CRTC that is off alone,
    // kept the panel black under a compositor that had been told its frame
    // was up.
    set_crtc_blanked(false);
    set_crtc_enabled(true);
    // Deferred console GSP bring-up: acknowledge the flip to keep the
    // compositor alive, but do not touch the GOP framebuffer / CE path.
    if scanout_paused() {
        set_crtc_fb(crtc_id, fb_id);
        // Acknowledged and not drawn: from here on the panel and `crtc_fb`
        // describe different frames. See [`SCANOUT_STALE`].
        SCANOUT_STALE.store(true, Ordering::SeqCst);
        return Ok(());
    }
    if !PRESENT_LOGGED.swap(true, Ordering::Relaxed) {
        // Read `graphics_vt` into a local FIRST: `DRM_STATE.lock()` as a direct
        // argument to `warn!` keeps the MutexGuard temporary alive for the
        // WHOLE macro statement (Rust extends a temporary's lifetime to the end
        // of its enclosing statement) -- i.e. across the log line's formatting
        // and serial write, not just the field read. The VT-gating block right
        // below takes the SAME lock again a few lines later; on a slow serial
        // console that window was wide enough to strand another CPU on it for
        // >8s, tripping the deadlock detector (see `drm.rs` HOLDER traces).
        let graphics_vt = DRM_STATE.lock().graphics_vt;
        // klog (not warn!) so this survives the default LOG=error boot level --
        // this is THE black-screen bring-up line and it was invisible under it.
        kernel_hal::klog_info!(
            "[drm] first present: fb_id={} crtc={} active_vt={} graphics_vt={:?} software_kms={}",
            fb_id,
            crtc_id,
            kernel_hal::console::active_vt(),
            graphics_vt,
            software_kms_active(),
        );
        // One-shot ground truth for the blit's memory type: how THIS context
        // (the compositor's page-table tree, on the CPU actually blitting)
        // maps the boot framebuffer — then retype it to WC in this tree in
        // case the boot-time passes edited a different one (idempotent when
        // the trees share PTEs). A UC mapping here is a 42 MB/s blit and a
        // 7-11 FPS desktop; the two lines say whether the retype ever
        // reached the mapping the present really writes through.
        #[cfg(all(target_arch = "x86_64", target_os = "none"))]
        {
            kernel_hal::klog_info!(
                "[drm] fb map at first present: {}",
                kernel_hal::x86_64::fb_mapping_diag()
            );
            kernel_hal::x86_64::ensure_framebuffer_wc();
            kernel_hal::klog_info!(
                "[drm] fb map after WC ensure: {}",
                kernel_hal::x86_64::fb_mapping_diag()
            );
            // Quantify the raw store throughput through that mapping: with the
            // PTE verified WC, a UC-like number here pins the 42 MB/s blit on
            // the device side of the BAR, not on the MMU.
            kernel_hal::x86_64::fb_store_bench_klog("first-present ctx");
        }
    }
    // Establish / enforce compositor VT ownership. The first present claims the
    // active VT; later presents while a *different* VT is foreground (the user
    // switched to a text console) are dropped — reported as complete so the
    // compositor's frame loop keeps running, but not blitted over the console.
    {
        let active = kernel_hal::console::active_vt();
        let mut st = DRM_STATE.lock();
        match st.graphics_vt {
            None => st.graphics_vt = Some(active),
            Some(owner) if owner != active => {
                if !PRESENT_VT_DROP_LOGGED.swap(true, Ordering::Relaxed) {
                    // klog so it survives LOG=error: this line means the
                    // compositor IS presenting, but onto a VT that is not the
                    // foreground -- the desktop is being suppressed on purpose.
                    kernel_hal::klog_info!(
                        "[drm] present DROPPED (VT-gated): owner_vt={} active_vt={} -- compositor frames are suppressed because a different VT is foreground",
                        owner, active
                    );
                }
                // The console has the panel: whatever it printed is over the
                // last frame, so the panel no longer carries a framebuffer.
                // Without this the first present after switching back honours
                // its damage box and paints one rectangle of desktop into a
                // screen full of console text.
                set_panel_fb(0);
                return Ok(());
            }
            _ => {}
        }
    }
    // The panel state is one panel's worth, and since 26-oct-2026 there can be
    // more than one CRTC to present to (each node answers `GETRESOURCES` for
    // its own card, and each card advertises its own CRTC id). Claim it for
    // this pipe first: a present to a pipe the state does not describe starts
    // over instead of reading another monitor's frame out of it. See
    // [`panel_owner`].
    let _ = claim_panel_for(crtc_id);
    // A damage box is only meaningful against the framebuffer the panel already
    // carries; against any other one the pixels it leaves alone belong to a
    // different frame. See [`panel_state`], and `drm_atomic_helper_damage_iter_init`
    // upstream, which does exactly this.
    let panel_before = panel_fb();
    let rect = rect_for_present(rect, panel_before, fb_id);
    if rect.is_none() && asked_for_a_rect {
        let n = DAMAGE_PROMOTIONS_LOGGED.fetch_add(1, Ordering::Relaxed);
        if n < MAX_DAMAGE_PROMOTIONS_LOGGED {
            kernel_hal::klog_info!(
                "[drm] present: damage box on fb {} promoted to a whole frame -- the panel \
                 carries fb {} (a swapchain buffer's untouched pixels are another frame's){}",
                fb_id,
                panel_before,
                if n + 1 == MAX_DAMAGE_PROMOTIONS_LOGGED {
                    " [last report]"
                } else {
                    ""
                }
            );
        }
    }
    // Prefer a driver page_flip (NVC57E surfaceflip / CE hwflip) when the
    // driver accepted the fb; fall back to GOP blit so a failed HW flip
    // never blacks the panel.
    // The card that has the monitor, not `drivers.first()`: on a two-card box
    // that first entry is the compute card (`register_driver` inserts at 0, so
    // it is the LAST card probed), and flipping it cannot put a pixel on the
    // panel -- the GOP framebuffer is not even inside its BAR1. The CE branch
    // of the NVIDIA driver's `page_flip` has no `drives_boot_display()` guard
    // of its own, so this is the only thing standing between `nvidia.hwflip`
    // and a copy-engine blit submitted on the wrong card.
    // And not a card a process drives before nvidia-modeset has taken it.
    let offered = get_display_driver().filter(crate::fs::devfs::served::card::flip_offered);
    // Pinned across the driver call and, once accepted, for as long as the
    // display engine reads it: `page_flip` returns once the flip is
    // submitted, not once the hardware moved on. See [`scanout_pin`].
    let hw = offered.and_then(|driver| {
        scanout_pin::flip_pinned(PANEL_CARD, fb_id, Some(&driver), |fb| {
            fb.driver_fb_id
                .is_some_and(|driver_fb_id| driver.page_flip(driver_fb_id))
        })
        .filter(|&ok| ok)
    });
    if hw.unwrap_or(false) {
        // The driver flip replaced the whole scanout and skipped
        // `scanout_region`, which is the only place the software pointer gets
        // composited. Put it back on top of this frame.
        composite_cursor_after_driver_flip(fb_id);
    } else {
        scanout_region_checked(fb_id, rect)?;
    }
    // The panel carries this framebuffer in full now -- the driver replaced the
    // whole scanout, or the blit covered every row and column -- so whatever a
    // pause dropped earlier, the two agree again. A damage rect that covers less
    // does NOT catch up: it leaves the disagreement everywhere it did not touch.
    // See [`SCANOUT_STALE`] and [`present_caught_the_panel_up`]. Read the latch
    // first so the common present pays neither the display lookup nor the store.
    if SCANOUT_STALE.load(Ordering::SeqCst) {
        let screen = primary_display().map(|d| {
            let info = d.info();
            (info.width, info.height)
        });
        if hw.unwrap_or(false) || present_caught_the_panel_up(rect, screen) {
            SCANOUT_STALE.store(false, Ordering::SeqCst);
        }
    }
    // The panel carries this framebuffer now. Unconditional, and provably so: a
    // damage box that survived the promotion above is one the panel ALREADY
    // carried, so the store is idempotent there, and every other present covered
    // the whole frame -- the CPU blit over every row, or a driver flip that
    // replaced the scanout outright. Guarding it on `rect.is_none()` was the same
    // function written twice; the promotion is where the distinction lives.
    set_panel_fb(fb_id);
    set_crtc_fb(crtc_id, fb_id);
    // A DRM client owns the framebuffer now: stop text console drawing.
    claim_graphics_vt();
    Ok(())
}

/// Whether node `minor` is the panel's card, i.e. whether a modeset on it
/// writes the panel's pipe state (mode, ACTIVE, blanking, plane rectangles).
pub fn is_panel_node(minor: u32) -> bool {
    card_of_minor(minor) == PANEL_CARD
}

/// Encode and enqueue a `struct drm_event_vblank` for the given card fd.
///
/// Shared by page-flip completions (`DRM_EVENT_FLIP_COMPLETE`) and vblank waits
/// (`DRM_EVENT_VBLANK`), which use the identical 32-byte wire layout — only the
/// `type` field distinguishes them for libdrm's event dispatcher.
fn push_drm_event(file: &DrmFileState, ev_type: u32, crtc_id: u32, seq: u32, user_data: u64) {
    let now = kernel_hal::timer::timer_now();
    // struct drm_event_vblank { u32 type; u32 length; u64 user_data;
    //   u32 tv_sec; u32 tv_usec; u32 sequence; u32 crtc_id; }  (32 bytes)
    // Fixed stack buffer — no heap alloc from the timer IRQ path.
    let mut buf = [0u8; 32];
    buf[0..4].copy_from_slice(&ev_type.to_ne_bytes());
    buf[4..8].copy_from_slice(&32u32.to_ne_bytes());
    buf[8..16].copy_from_slice(&user_data.to_ne_bytes());
    buf[16..20].copy_from_slice(&(now.as_secs() as u32).to_ne_bytes());
    buf[20..24].copy_from_slice(&now.subsec_micros().to_ne_bytes());
    buf[24..28].copy_from_slice(&seq.to_ne_bytes());
    buf[28..32].copy_from_slice(&crtc_id.to_ne_bytes());
    file.push_event(buf.to_vec());
}

/// Enqueue a `DRM_EVENT_FLIP_COMPLETE` for a completed page flip.
fn queue_flip_event(file: &DrmFileState, crtc_id: u32, user_data: u64) {
    const DRM_EVENT_FLIP_COMPLETE: u32 = 2;
    // Linux stamps a flip completion with the CRTC's vblank counter -- the
    // same counter WAIT_VBLANK reports. This used to be a private per-flip
    // count from 0, so a client that read the MSC via WAIT_VBLANK (millions,
    // time-based) and then got completions in the hundreds saw the MSC run
    // backwards (Xorg Present's target-MSC scheduling).
    let seq = vblank_seq_now();
    push_drm_event(file, DRM_EVENT_FLIP_COMPLETE, crtc_id, seq, user_data);
    // Flip is complete from the KMS POV once the event is on the card fd —
    // a new PAGE_FLIP may be accepted even before userspace reads it. Only the
    // LAST outstanding flip clears the latch; see `FLIPS_IN_FLIGHT`.
    flip_in_flight_done();
}

/// Enqueue a `DRM_EVENT_VBLANK` for a `WAIT_VBLANK` request that asked for an
/// event (`_DRM_VBLANK_EVENT`) instead of blocking.
pub fn queue_vblank_event(file: &DrmFileState, seq: u32, user_data: u64) {
    const DRM_EVENT_VBLANK: u32 = 1;
    push_drm_event(file, DRM_EVENT_VBLANK, SYNTH_CRTC_ID, seq, user_data);
}

/// Enqueue a `DRM_EVENT_CRTC_SEQUENCE` for a `CRTC_QUEUE_SEQUENCE` request:
/// `struct drm_event_crtc_sequence { base; u64 user_data; s64 time_ns;
/// u64 sequence }`, 32 bytes like the vblank event but stamped in
/// nanoseconds with the time of the vblank it names (`send_vblank_event`
/// fills `e->event.seq` from `drm_vblank_count_and_time`).
///
/// `seq` and `time_ns` are the ONE pair [`vblank_seq_and_time_now`] returns,
/// sampled once by the caller for every event it sends. This used to take only
/// `seq` and sample the clock again here, throwing that sample's own sequence
/// away -- so when a vblank boundary fell between the two readings, the event
/// named one vblank and carried the timestamp of the next, exactly one period
/// out. That is the pair `drm_vblank_count_and_time` keeps together, and a
/// compositor deriving its next deadline from `time_ns` lands a frame off.
fn queue_crtc_sequence_event(file: &DrmFileState, seq: u32, time_ns: u64, user_data: u64) {
    const DRM_EVENT_CRTC_SEQUENCE: u32 = 3;
    let mut buf = [0u8; 32];
    buf[0..4].copy_from_slice(&DRM_EVENT_CRTC_SEQUENCE.to_ne_bytes());
    buf[4..8].copy_from_slice(&32u32.to_ne_bytes());
    buf[8..16].copy_from_slice(&user_data.to_ne_bytes());
    buf[16..24].copy_from_slice(&(time_ns as i64).to_ne_bytes());
    buf[24..32].copy_from_slice(&(seq as u64).to_ne_bytes());
    file.push_event(buf.to_vec());
}

/// Synthetic vertical-blank counter derived from the monotonic clock and the
/// active CRTC mode's refresh ([`vblank_period_ns`]).
///
/// A software framebuffer has no real vblank interrupt, but `WAIT_VBLANK`
/// callers expect a monotonically increasing sequence; deriving one from time
/// keeps both absolute and relative queries sane. Uses the same period as
/// flip pacing so MSC and flip completions cannot disagree.
pub fn vblank_seq_now() -> u32 {
    vblank_seq_full() as u32
}

/// [`vblank_seq_now`] without the 32-bit truncation the uAPI imposes.
fn vblank_seq_full() -> u64 {
    let now_ns = monotonic_ns();
    VBLANK_LATTICE.lock().seq_full(now_ns)
}

/// The counter and the time of the vblank it counts, from one clock sample
/// (`drm_vblank_count_and_time`): the counter is the lattice's at `now` and
/// the stamp is that boundary, both read under the one lock so a modeset
/// cannot slip between them, and a client deriving the refresh period from
/// two readings (`ms_get_crtc_ust_msc`) gets exactly the period.
pub fn vblank_seq_and_time_now() -> (u32, u64) {
    let now_ns = monotonic_ns();
    let lattice = VBLANK_LATTICE.lock();
    let seq = lattice.seq_full(now_ns);
    (seq as u32, lattice.boundary_ns(seq))
}

/// Monotonic deadline at which the synthetic vblank counter reaches `target`,
/// or `None` if that sequence is already in the past.
///
/// The counter is a pure function of the clock ([`vblank_seq_now`]), so the
/// deadline is exact rather than a poll interval — a caller can sleep straight
/// to it instead of waking up to re-check. `target` is the 32-bit sequence the
/// uAPI carries, so the comparison is wrap-safe: a request made across a
/// wrap-around still resolves to "soon", not "two years from now".
pub fn vblank_deadline_for_seq(target: u32) -> Option<Duration> {
    let now_ns = monotonic_ns();
    let lattice = VBLANK_LATTICE.lock();
    let now_seq_full = lattice.seq_full(now_ns);
    let ahead = target.wrapping_sub(now_seq_full as u32) as i32;
    if ahead <= 0 {
        return None;
    }
    let full = now_seq_full.saturating_add(ahead as u64);
    Some(Duration::from_nanos(lattice.boundary_ns(full)))
}

/// KMS property blobs: the table, and who may destroy an entry in it.
mod blob;
pub use blob::{
    create_blob, create_blob_owned, destroy_blob, destroy_blobs_of, get_blob, BlobDestroy,
};

/// Snapshot `(atomic KMS state, current CRTC fb id)` for property readback.
pub fn atomic_snapshot() -> (AtomicKmsState, u32) {
    let state = DRM_STATE.lock();
    (state.atomic, state.crtc_fb.panel())
}

/// Make `data` the CRTC's current mode, in the kernel-owned blob `MODE_ID`
/// reads back (`drm_atomic_set_mode_for_crtc` creates one of its own from the
/// mode it is handed). Reuses the blob already there so the id is stable
/// across modesets; creates it the first time.
fn set_mode_blob_locked(state: &mut DrmState, data: Vec<u8>) {
    let cur_id = state.atomic.mode_blob_id;
    if let Some(existing) = state.blobs.iter_mut().find(|b| b.id == cur_id) {
        existing.data = data;
    } else {
        let id = state.next_object_id;
        state.next_object_id += 1;
        state.blobs.push(DrmBlob {
            id,
            user_created: false,
            owner: 0,
            data,
            _charge: crate::kmem::Charge::none(),
        });
        state.atomic.mode_blob_id = id;
    }
}

/// A legacy `SETCRTC` with a mode, as `__drm_atomic_helper_set_config` commits
/// it: on an atomic driver there is one state, and the legacy ioctls write
/// the same `crtc_state`/`plane_state` the atomic uAPI reads back. The CRTC
/// ends enabled (this mode) and active, and the primary plane covers it from
/// `(x, y)` of the fb: `crtc_x/y = 0`, `crtc_w/h = hdisplay/vdisplay`,
/// `src_x/y = x << 16 / y << 16`, `src_w/h = hdisplay << 16 / vdisplay << 16`
/// (no rotation on this pipeline). None of it was written: a legacy
/// compositor's pipe read back as `ACTIVE = 0`, `MODE_ID = 0`, no connector
/// routed and a plane at (0, 0) of size 0, and `GETCRTC` answered `x = y = 0`
/// whatever `SETCRTC` had scrolled to -- Xorg's modesetting seeds each CRTC's
/// position from exactly that readback.
pub fn legacy_set_config(mode: &[u8; 68], (w, h): (u32, u32), (x, y): (u32, u32)) {
    let mut state = DRM_STATE.lock();
    set_mode_blob_locked(&mut state, mode.to_vec());
    let a = &mut state.atomic;
    a.active = true;
    a.crtc_x = 0;
    a.crtc_y = 0;
    a.crtc_w = w;
    a.crtc_h = h;
    a.src_x = x << 16;
    a.src_y = y << 16;
    a.src_w = w << 16;
    a.src_h = h << 16;
}

/// The CRTC half of a legacy `SETCRTC` without a mode, and of removing the
/// framebuffer a primary plane shows (`atomic_remove_fb`): the mode goes
/// (`drm_atomic_set_mode_for_crtc(NULL)`) and `active` with it. The plane's
/// rectangles stay as they were, as Linux leaves `plane_state` when only its
/// crtc and fb are cleared.
pub fn legacy_pipe_off() {
    let mut state = DRM_STATE.lock();
    state.atomic.mode_blob_id = 0;
    state.atomic.active = false;
}

/// `drm_framebuffer_check_src_coords`: whether the 16.16 source rectangle
/// `(x, y, w, h)` lies inside an fb of `fb_width` x `fb_height` pixels, the
/// way SETPLANE, PAGE_FLIP and the atomic plane check measure it (a
/// fractional edge counts, and the arithmetic cannot wrap in u64).
pub fn src_coords_fit(fb_width: u32, fb_height: u32, (x, y, w, h): (u32, u32, u32, u32)) -> bool {
    let (fb_w, fb_h) = ((fb_width as u64) << 16, (fb_height as u64) << 16);
    let (x, y, w, h) = (x as u64, y as u64, w as u64, h as u64);
    w <= fb_w && x <= fb_w - w && h <= fb_h && y <= fb_h - h
}

/// `__setplane_check` and `drm_atomic_plane_check`, "give drivers some help
/// against integer overflows": the CRTC rectangle `(x, y, w, h)` has `w` and
/// `h` at most `INT_MAX`, and `x + w` and `y + h` too (`crtc_x > INT_MAX -
/// crtc_w`), else ERANGE. Measured after the CRTC mask and before the source
/// rectangle, so a request wrong on both counts is ERANGE, not ENOSPC.
pub fn crtc_coords_in_range((x, y, w, h): (i32, i32, u32, u32)) -> bool {
    const MAX: i64 = i32::MAX as i64;
    let (x, y, w, h) = (x as i64, y as i64, w as i64, h as i64);
    w <= MAX && x + w <= MAX && h <= MAX && y + h <= MAX
}

/// A legacy `SETPLANE` with an fb, as `drm_atomic_helper_update_plane` commits
/// it: all eight rectangles from the request, `src_*` in 16.16 as given.
pub fn legacy_update_plane(crtc: (i32, i32, u32, u32), src: (u32, u32, u32, u32)) {
    let mut state = DRM_STATE.lock();
    let a = &mut state.atomic;
    (a.crtc_x, a.crtc_y, a.crtc_w, a.crtc_h) = crtc;
    (a.src_x, a.src_y, a.src_w, a.src_h) = src;
}

/// A DPMS write on the connector, as `drm_atomic_connector_commit_dpms`
/// commits it on an atomic driver: anything but ON is OFF; with the connector
/// routed to a CRTC (a mode set, the atomic `enable`) the CRTC's `active`
/// becomes "a connector on it is ON" -- the one connector here -- and the
/// state is committed, so DPMS off is `ACTIVE = 0` and DPMS on `ACTIVE = 1`
/// with the plane's fb shown again; with no CRTC only the connector's own
/// value changes. Only the blank moved here: `ACTIVE` read back 1 on a pipe
/// DPMS had turned off, an atomic `ACTIVE = 1` after it was "no change" (no
/// ALLOW_MODESET needed) and `ACTIVE = 0` a change, the reverse of Linux;
/// and DPMS on left the panel black until the compositor's next frame.
///
/// The panel obeys the write whether or not a CRTC is routed: a DPMS off
/// must be able to blank whatever the atomic state says (see
/// [`set_crtc_blanked`]), and the console's boot mode is not in the atomic
/// state, so "no CRTC" is also the plain legacy desktop before its first
/// SETCRTC.
pub fn connector_commit_dpms(on: bool) {
    {
        let mut state = DRM_STATE.lock();
        if state.atomic.mode_blob_id != 0 {
            state.atomic.active = on;
        }
    }
    if on {
        crtc_relight();
    } else {
        set_crtc_blanked(true);
    }
}

/// A CRTC going active again shows its primary plane's fb: the commit tail
/// (`drm_atomic_helper_commit_modeset_enables`) enables the CRTC and updates
/// its planes from their state, so the frame the pipe had comes back
/// without the client presenting it again. Un-blanking alone left the
/// panel black (see [`set_crtc_blanked`]) until the next present, which a
/// compositor with no damage to draw never sends. `false` when the plane's
/// fb could not be presented; `true` with no fb to show.
fn crtc_relight() -> bool {
    let fb_id = crtc_fb();
    if fb_id == 0 {
        set_crtc_blanked(false);
        return true;
    }
    present_now_checked(fb_id, SYNTH_CRTC_ID, None).is_ok()
}

/// Staged property updates parsed from one `DRM_IOCTL_MODE_ATOMIC` request
/// against the synthetic (software-KMS) pipeline. `None` = property not in
/// the request; object state not touched persists across commits, as the
/// atomic uAPI requires.
#[derive(Default, Clone, Copy)]
pub struct AtomicUpdate {
    /// Plane "FB_ID" (`Some(0)` disables the plane).
    pub plane_fb_id: Option<u32>,
    /// Plane "CRTC_ID" (`Some(0)` detaches the plane).
    pub plane_crtc_id: Option<u32>,
    /// Plane "CRTC_X".
    pub crtc_x: Option<i32>,
    /// Plane "CRTC_Y".
    pub crtc_y: Option<i32>,
    /// Plane "CRTC_W".
    pub crtc_w: Option<u32>,
    /// Plane "CRTC_H".
    pub crtc_h: Option<u32>,
    /// Plane "SRC_X" (16.16 fixed point).
    pub src_x: Option<u32>,
    /// Plane "SRC_Y" (16.16).
    pub src_y: Option<u32>,
    /// Plane "SRC_W" (16.16).
    pub src_w: Option<u32>,
    /// Plane "SRC_H" (16.16).
    pub src_h: Option<u32>,
    /// Plane "IN_FENCE_FD" (`-1` = none). The wait happens before the commit
    /// reaches here, in `DrmDev::atomic_in_fence_sleep`: `atomic_commit` is
    /// synchronous and has no process context to resolve the fd against, so
    /// the async syscall path resolves and waits, and this field records that
    /// the property was accepted.
    pub in_fence_fd: Option<i32>,
    /// CRTC "ACTIVE".
    pub active: Option<bool>,
    /// CRTC "MODE_ID" blob id (`Some(0)` clears the mode).
    pub mode_blob: Option<u32>,
    /// CRTC "OUT_FENCE_PTR": userspace `*mut i32` to receive a sync_file fd.
    /// Real out-fences need HW flip completion; we write a signaled stub fd
    /// (or `-1`) so clients do not SIGBUS on an uninitialized pointer.
    pub out_fence_ptr: Option<u64>,
    /// Connector "CRTC_ID" (`Some(0)` detaches the connector).
    pub connector_crtc_id: Option<u32>,
    /// Plane "FB_DAMAGE_CLIPS": blob id holding an array of `drm_mode_rect`,
    /// the region the client actually repainted. `Some(0)` or absent means
    /// the whole plane is damaged, as in Linux.
    pub damage_clips: Option<u32>,
}

/// One `struct drm_mode_rect` (`drm_mode.h`): an inclusive-exclusive damage
/// rectangle in framebuffer pixels. Signed, because the uAPI is.
pub const DRM_MODE_RECT_SIZE: usize = 16;

/// Resolve an `FB_DAMAGE_CLIPS` blob into one bounding rectangle clamped to
/// the framebuffer, or `None` for "present the whole frame".
///
/// `None` is returned for every case Linux also treats as full damage: no
/// property in the commit, a zero blob id, a blob that is not a whole number
/// of `drm_mode_rect`s, and an empty or degenerate clip list. A damage hint
/// that cannot be trusted must widen to the full frame, never narrow -- the
/// failure mode of guessing small is stale tiles left on screen.
fn damage_rect_from_blob(blob_id: u32, fb_w: u32, fb_h: u32) -> Option<(u32, u32, u32, u32)> {
    if blob_id == 0 {
        return None;
    }
    damage_rect_from_clips(&get_blob(blob_id)?, fb_w, fb_h)
}

/// `drm_atomic_plane_check`'s walk over the clips of a `FB_DAMAGE_CLIPS`
/// blob: every one must have `x1 < x2`, `y1 < y2`, `x1, y1 >= 0` and
/// `x2, y2` no further than the fb's width and height **shifted by 16** --
/// Linux compares the pixel coordinates of a clip to `fb_width`, which it
/// had already put in 16.16 for the source rectangle, so a clip past the
/// fb's edge is not refused unless it is past `width << 16`; the present
/// trims it ([`damage_rect_from_clips`]). A blob whose length is not a
/// whole number of rectangles never gets here: the staging refuses it.
pub fn damage_clips_valid(data: &[u8], fb_w: u32, fb_h: u32) -> bool {
    let fb_w = (fb_w as i64) << 16;
    let fb_h = (fb_h as i64) << 16;
    data.as_chunks::<DRM_MODE_RECT_SIZE>()
        .0
        .iter()
        .all(|chunk| {
            let rd = |o: usize| {
                i32::from_ne_bytes([chunk[o], chunk[o + 1], chunk[o + 2], chunk[o + 3]]) as i64
            };
            let (x1, y1, x2, y2) = (rd(0), rd(4), rd(8), rd(12));
            x1 < x2 && y1 < y2 && x1 >= 0 && y1 >= 0 && x2 <= fb_w && y2 <= fb_h
        })
}

/// The parsing half of [`damage_rect_from_blob`], split out so it can be
/// tested without a live blob table.
fn damage_rect_from_clips(data: &[u8], fb_w: u32, fb_h: u32) -> Option<(u32, u32, u32, u32)> {
    if fb_w == 0 || fb_h == 0 {
        return None;
    }
    if data.is_empty() || !data.len().is_multiple_of(DRM_MODE_RECT_SIZE) {
        return None;
    }
    let mut union: Option<(u32, u32, u32, u32)> = None;
    for chunk in data.as_chunks::<DRM_MODE_RECT_SIZE>().0 {
        let rd =
            |o: usize| i32::from_ne_bytes([chunk[o], chunk[o + 1], chunk[o + 2], chunk[o + 3]]);
        let (x1, y1, x2, y2) = (rd(0), rd(4), rd(8), rd(12));
        if x2 <= x1 || y2 <= y1 {
            continue;
        }
        // Clamp into the framebuffer. A clip reaching outside it is not a
        // reason to refuse the commit (Linux does not), just to trim.
        let x1 = x1.max(0) as u32;
        let y1 = y1.max(0) as u32;
        let x2 = (x2.max(0) as u32).min(fb_w);
        let y2 = (y2.max(0) as u32).min(fb_h);
        if x2 <= x1 || y2 <= y1 {
            continue;
        }
        union = Some(match union {
            Some((ux, uy, uw, uh)) => {
                let nx = ux.min(x1);
                let ny = uy.min(y1);
                let fx = (ux + uw).max(x2);
                let fy = (uy + uh).max(y2);
                (nx, ny, fx - nx, fy - ny)
            }
            None => (x1, y1, x2 - x1, y2 - y1),
        });
    }
    union
}

/// Why an atomic check/commit was refused. Mapped to errno by the ioctl
/// dispatcher (`Invalid` → EINVAL, `NotFound` → ENOENT, `Device` → EIO,
/// `Busy` → EBUSY).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomicError {
    /// Malformed value, rect out of bounds, or a modeset without
    /// `DRM_MODE_ATOMIC_ALLOW_MODESET`.
    Invalid,
    /// A referenced object (framebuffer, blob, CRTC) does not exist.
    NotFound,
    /// The present itself failed.
    Device,
    /// A previous flip-complete event is still outstanding.
    Busy,
    /// The plane's source rectangle does not fit its framebuffer
    /// (`drm_atomic_plane_check`: ENOSPC, not EINVAL).
    NoSpace,
    /// The plane's CRTC rectangle does not fit in `int`
    /// (`drm_atomic_plane_check`: ERANGE).
    Range,
}

/// Validate and (unless `test_only`) apply an atomic update, queueing one
/// page-flip event when `want_event` — the `DRM_MODE_ATOMIC_TEST_ONLY` /
/// `ALLOW_MODESET` / `PAGE_FLIP_EVENT` semantics of `DRM_IOCTL_MODE_ATOMIC`.
///
/// The pipeline is fixed (one CRTC/connector/plane, one mode), so "check"
/// means: referenced objects exist, the mode blob is a well-formed
/// `drm_mode_modeinfo` of the panel's mode or one its driver can set
/// ([`panel_mode`]), source rects fit the
/// framebuffer, and mode/active changes carry `ALLOW_MODESET`.
/// `drm_mode_equal` on two `drm_mode_modeinfo` blobs: the clock, every
/// horizontal and vertical timing (skew and vscan included) and the flags.
/// `vrefresh`, `type` and `name` are not compared, as in Linux. A blob that
/// is not one modeinfo is never equal.
fn modeinfo_timings_equal(a: &[u8], b: &[u8]) -> bool {
    const MODEINFO_LEN: usize = 68;
    if a.len() != MODEINFO_LEN || b.len() != MODEINFO_LEN {
        return false;
    }
    // clock(4) h*(5 x u16) v*(5 x u16) = bytes 0..24; vrefresh 24..28;
    // flags 28..32.
    a[0..24] == b[0..24] && a[28..32] == b[28..32]
}

pub fn atomic_commit(
    upd: &AtomicUpdate,
    test_only: bool,
    allow_modeset: bool,
    want_event: bool,
    user_data: u64,
    file: &Arc<DrmFileState>,
    out_fence: Option<u32>,
) -> Result<(), AtomicError> {
    let (cur, _) = atomic_snapshot();
    // `prepare_signaling` creates the CRTC's completion for an event and for
    // an out-fence alike: a commit with either owes one, and the check
    // below and the settle before the commit go by that, not by the event.
    let completion = want_event || out_fence.is_some();

    // --- Check phase (no state touched) ---
    // [swapchain-diag] Every rejection below is logged at error! so it is
    // visible at LOG=error (the default cmdline): a wlroots "Swapchain for
    // output failed test" is exactly one of these Err returns on a TEST_ONLY
    // commit, and the reason was previously only a debug! line.
    // CRTC references must name the synthetic CRTC (or 0 = detach).
    for crtc_ref in [upd.plane_crtc_id, upd.connector_crtc_id].iter().flatten() {
        if *crtc_ref != 0 && *crtc_ref != SYNTH_CRTC_ID {
            log::error!(
                "[drm] ATOMIC reject (test_only={}): CRTC ref {:#x} is not the synthetic CRTC {:#x}",
                test_only, *crtc_ref, SYNTH_CRTC_ID
            );
            return Err(AtomicError::NotFound);
        }
    }

    // MODE_ID blob: must exist, be exactly one drm_mode_modeinfo (68 bytes),
    // and name the panel's fixed mode — there is nothing else to program.
    let (mut mode_change, mut modeset) = (false, None);
    if let Some(blob_id) = upd.mode_blob {
        if blob_id != 0 {
            let Some(data) = get_blob(blob_id) else {
                log::error!(
                    "[drm] ATOMIC reject (test_only={}): MODE_ID blob {:#x} not found",
                    test_only,
                    blob_id
                );
                return Err(AtomicError::NotFound);
            };
            if data.len() != 68 {
                log::error!(
                    "[drm] ATOMIC reject (test_only={}): MODE_ID blob {:#x} is {} bytes, expected 68",
                    test_only, blob_id, data.len()
                );
                return Err(AtomicError::Invalid);
            }
            let hdisplay = u16::from_ne_bytes([data[4], data[5]]) as u32;
            let vdisplay = u16::from_ne_bytes([data[14], data[15]]) as u32;
            let hz = u32::from_ne_bytes([data[24], data[25], data[26], data[27]]);
            let (w, h) = panel_mode().ok_or(AtomicError::Device)?;
            // `mode_changed` (`drm_atomic_helper_check_modeset`): the new
            // mode is not `drm_mode_equal` to the one committed, or there
            // was none. Only "no mode -> a mode" counted here, so a commit
            // that went from one mode to another (another size, another
            // refresh rate) without ALLOW_MODESET passed the check below
            // and the driver was told to change the mode anyway.
            mode_change =
                get_blob(cur.mode_blob_id).is_none_or(|old| !modeinfo_timings_equal(&old, &data));
            // A modeset the flag check below refuses is not tried on the
            // driver either, not even as a test.
            if needs_modeset(hdisplay, vdisplay) && (allow_modeset || !mode_change) {
                // Only a driver that does real modesets (nvkms) can take it.
                let fb = upd.plane_fb_id.unwrap_or_else(crtc_fb);
                if let Err(why) = set_mode(hdisplay, vdisplay, hz, fb, true) {
                    let m = (hdisplay, vdisplay, hz);
                    log::error!("[drm] ATOMIC reject: mode {m:?} != panel {w}x{h}: {why:?}");
                    return Err(AtomicError::Invalid);
                }
                modeset = Some((hdisplay, vdisplay, hz, fb));
            }
        } else {
            mode_change = cur.mode_blob_id != 0;
        }
    }
    // `drm_atomic_plane_check` judges the plane's *resulting* state, not the
    // properties the commit names. The current state is the scanout fb, on
    // the one CRTC when there is one (the pair `get_plane` reports). This
    // only looked at what was staged: a FB_ID alone on a plane with no CRTC
    // presented, FB_ID = 0 alone stopped the scanout, CRTC_ID = 0 alone
    // "succeeded" with the plane still on, and a SRC_W alone was never held
    // against the fb the plane keeps.
    let cur_fb = crtc_fb();
    let new_fb = upd.plane_fb_id.unwrap_or(cur_fb);
    let new_crtc = upd
        .plane_crtc_id
        .unwrap_or(if cur_fb != 0 { SYNTH_CRTC_ID } else { 0 });
    // "either *both* CRTC and FB must be set, or neither".
    if new_crtc != 0 && new_fb == 0 {
        log::error!(
            "[drm] ATOMIC reject (test_only={}): plane CRTC set but no FB",
            test_only
        );
        return Err(AtomicError::Invalid);
    }
    if new_fb != 0 && new_crtc == 0 {
        log::error!(
            "[drm] ATOMIC reject (test_only={}): plane FB {:#x} set but no CRTC",
            test_only,
            new_fb
        );
        return Err(AtomicError::Invalid);
    }
    // "if disabled, we don't care about the rest of the state".
    if new_crtc != 0 {
        let Some(fb) = get_fb(new_fb) else {
            log::error!(
                "[drm] ATOMIC reject (test_only={}): plane FB {:#x} not found (ADDFB2 never registered it?)",
                test_only, new_fb
            );
            return Err(AtomicError::NotFound);
        };
        // "Give drivers some help against integer overflows": the CRTC
        // rectangle the commit ends with has to fit in `int`, `x + w` and
        // `y + h` included (`drm_atomic_plane_check`, ERANGE), before the
        // source rectangle is measured. CRTC_W and CRTC_H past INT_MAX
        // already fail at the property; CRTC_X = INT_MAX with any width
        // passed through here and was committed.
        let crtc_rect = (
            upd.crtc_x.unwrap_or(cur.crtc_x),
            upd.crtc_y.unwrap_or(cur.crtc_y),
            upd.crtc_w.unwrap_or(cur.crtc_w),
            upd.crtc_h.unwrap_or(cur.crtc_h),
        );
        if !crtc_coords_in_range(crtc_rect) {
            log::error!(
                "[drm] ATOMIC reject (test_only={}): CRTC rect {}x{}+{}+{} overflows int",
                test_only,
                crtc_rect.2,
                crtc_rect.3,
                crtc_rect.0,
                crtc_rect.1
            );
            return Err(AtomicError::Range);
        }
        // The source rectangle, in 16.16, inside the fb: `src_w > fb_width
        // || src_x > fb_width - src_w`, so a fractional edge counts (31.5
        // wide from x = 0.75 is past 32), and the answer is ENOSPC. This
        // truncated both to whole pixels and said EINVAL.
        let fb_w = (fb.width as u64) << 16;
        let fb_h = (fb.height as u64) << 16;
        let src_x = upd.src_x.unwrap_or(cur.src_x) as u64;
        let src_y = upd.src_y.unwrap_or(cur.src_y) as u64;
        let src_w = upd.src_w.unwrap_or(cur.src_w) as u64;
        let src_h = upd.src_h.unwrap_or(cur.src_h) as u64;
        if src_w > fb_w || src_x > fb_w - src_w || src_h > fb_h || src_y > fb_h - src_h {
            log::error!(
                "[drm] ATOMIC reject (test_only={}): source rect {}.{:04x}x{}.{:04x}+{}.{:04x}+{}.{:04x} outside FB {:#x} ({}x{})",
                test_only,
                src_w >> 16, src_w & 0xffff, src_h >> 16, src_h & 0xffff,
                src_x >> 16, src_x & 0xffff, src_y >> 16, src_y & 0xffff,
                new_fb, fb.width, fb.height
            );
            return Err(AtomicError::NoSpace);
        }
        // Damage clips: each one a real rectangle at or past the origin
        // (`drm_atomic_plane_check`: "invalid damage clip", EINVAL). Being
        // silently skipped at present time hid a compositor's bug.
        if let Some(blob_id) = upd.damage_clips {
            if blob_id != 0
                && !get_blob(blob_id).is_some_and(|d| damage_clips_valid(&d, fb.width, fb.height))
            {
                log::error!(
                    "[drm] ATOMIC reject (test_only={}): FB_DAMAGE_CLIPS blob {:#x} holds an invalid clip",
                    test_only, blob_id
                );
                return Err(AtomicError::Invalid);
            }
        }
    }

    // `drm_atomic_crtc_check` and `drm_atomic_helper_check_modeset` judge the
    // CRTC's resulting state too. ACTIVE without a mode ("active without
    // enabled") is EINVAL whichever of the two this commit names: MODE_ID = 0
    // alone on an active CRTC was accepted here and left it active with no
    // mode. And `crtc_state->enable` must agree with the connectors routed
    // to the CRTC ("enabled/connectors mismatch"): a mode is set with the
    // connector's CRTC_ID in the same commit and unset with it, which every
    // compositor does and this never asked for -- the connector's CRTC_ID
    // was only checked to name the CRTC and then dropped.
    let ends_with_mode = match upd.mode_blob {
        Some(b) => b != 0,
        None => cur.mode_blob_id != 0,
    };
    let ends_active = upd.active.unwrap_or(cur.active);
    if ends_active && !ends_with_mode {
        log::error!(
            "[drm] ATOMIC reject (test_only={}): active without enabled (upd.active={:?} upd.mode_blob={:?} cur.mode_blob_id={:#x})",
            test_only, upd.active, upd.mode_blob, cur.mode_blob_id
        );
        return Err(AtomicError::Invalid);
    }
    // The routing follows the mode the atomic state holds (a screen with no
    // atomic mode committed yet has none routed, whatever the legacy CRTC
    // state says), the same reading `connector_props` gives back.
    let cur_conn_crtc = if cur.mode_blob_id != 0 {
        SYNTH_CRTC_ID
    } else {
        0
    };
    let new_conn_crtc = upd.connector_crtc_id.unwrap_or(cur_conn_crtc);
    if ends_with_mode != (new_conn_crtc != 0) {
        log::error!(
            "[drm] ATOMIC reject (test_only={}): enabled/connectors mismatch (mode {} connector CRTC_ID {:#x})",
            test_only,
            if ends_with_mode { "set" } else { "unset" },
            new_conn_crtc
        );
        return Err(AtomicError::Invalid);
    }

    let active_change = upd.active.map(|a| a != cur.active).unwrap_or(false);
    // "requesting event but off" (`drm_atomic_crtc_check`): an event on a
    // CRTC that is off and stays off is refused, on purpose -- Linux's
    // comment says userspace "has a track record of happily burning through
    // 100% cpu (or worse, crash) when the display pipe is suspended", so a
    // request for an event there is taken as a bug in the compositor's
    // frame loop and answered EINVAL, like WAIT_VBLANK and the legacy page
    // flip on a disabled pipe. This scheduled the flip event anyway, so the
    // loop of a client that kept flipping a dark output ran on at vblank
    // rate. Turning the pipe on or off in the same commit is fine (one of
    // the two states is active). A TEST_ONLY commit carries no event on
    // Linux, and the ioctl arm refuses the TEST_ONLY|EVENT pair before it
    // gets here, so `completion` alone is the whole condition -- and an
    // `OUT_FENCE_PTR` on such a CRTC is refused the same way, since the
    // event it hangs off is what the check sees.
    if completion && !ends_active && !cur.active {
        log::error!(
            "[drm] ATOMIC reject: PAGE_FLIP_EVENT or OUT_FENCE_PTR on a CRTC that is off and stays off"
        );
        return Err(AtomicError::Invalid);
    }
    if (mode_change || active_change) && !allow_modeset {
        // Linux: "[CRTC] requires full modeset" -> EINVAL without the flag.
        log::error!(
            "[drm] ATOMIC reject (test_only={}): mode/active change needs ALLOW_MODESET \
             (mode_change={} active_change={})",
            test_only,
            mode_change,
            active_change
        );
        return Err(AtomicError::Invalid);
    }
    if test_only {
        return Ok(());
    }

    // A prior flip's completion is still outstanding. Flush it now — *before*
    // mutating scanout state — rather than refusing the commit with EBUSY:
    // wlroots turns an unexpected atomic-commit EBUSY into an output teardown
    // (DROP_MASTER -> the desktop drops to the text console). See [`page_flip`]
    // and [`settle_outstanding_flip`], which also waits out a completion the
    // timer is delivering on another CPU at this very moment; EBUSY is left
    // for a delivery that never finishes.
    if completion && !settle_outstanding_flip_on(SYNTH_CRTC_ID) {
        return Err(AtomicError::Busy);
    }
    // Saved before anything changes, the panel's mode included, and put back
    // whole if the present at the end fails.
    let rollback = Rollback::capture(modeset.is_some());
    // The modeset goes first, before any state: a refusal leaves it all.
    if let Some((w, h, hz, fb)) = modeset {
        set_mode(w, h, hz, fb, false).map_err(|_| AtomicError::Device)?;
    }

    // --- Commit phase ---
    //
    // Everything below, and the modeset above, is undone if the present at
    // the end fails: the driver is told to go back to the mode it scanned out
    // before, and `SET_MODE` with it (`Rollback::restore`). Linux builds
    // a duplicated `drm_atomic_state` and only swaps it in once the check AND
    // the commit tail have succeeded (`drm_atomic_helper_swap_state`), so a
    // failed commit leaves every object exactly as it was. Applying first and
    // failing afterwards left `ACTIVE` and `MODE_ID` reporting a modeset that
    // never reached the screen: wlroots' own connector state then agreed with
    // the readback, so its next commit computed an empty diff and never
    // retried -- a black output the compositor believes is on.
    {
        let mut state = DRM_STATE.lock();
        if let Some(blob_id) = upd.mode_blob {
            if blob_id == 0 {
                state.atomic.mode_blob_id = 0;
                reset_vblank_period();
            } else if let Some(data) = state
                .blobs
                .iter()
                .find(|b| b.id == blob_id)
                .map(|b| b.data.clone())
            {
                // Copy the client's mode into a kernel-owned blob: the client
                // may DESTROYPROPBLOB its own right after the commit (wlroots
                // does), and MODE_ID readback must survive that.
                set_vblank_period_from_modeinfo(&data);
                set_mode_blob_locked(&mut state, data);
            }
        }
        if let Some(a) = upd.active {
            state.atomic.active = a;
        }
        let a = &mut state.atomic;
        if let Some(v) = upd.crtc_x {
            a.crtc_x = v;
        }
        if let Some(v) = upd.crtc_y {
            a.crtc_y = v;
        }
        if let Some(v) = upd.crtc_w {
            a.crtc_w = v;
        }
        if let Some(v) = upd.crtc_h {
            a.crtc_h = v;
        }
        if let Some(v) = upd.src_x {
            a.src_x = v;
        }
        if let Some(v) = upd.src_y {
            a.src_y = v;
        }
        if let Some(v) = upd.src_w {
            a.src_w = v;
        }
        if let Some(v) = upd.src_h {
            a.src_h = v;
        }
    }

    // ACTIVE=0 turns the pipe off, as `drm_atomic_helper_commit` does for a
    // CRTC whose new state is inactive. Staging it and never acting on it was
    // the atomic half of "a screen that cannot be blanked".
    if upd.active == Some(false) {
        set_crtc_blanked(true);
    }
    // MODE_ID is `crtc_state->enable`: a blob sets the mode, 0 unsets it
    // (`drm_atomic_set_mode_prop_for_crtc`). Put back with the rest if the
    // present below fails.
    if let Some(blob_id) = upd.mode_blob {
        set_crtc_enabled(blob_id != 0);
    }

    match upd.plane_fb_id {
        Some(0) => set_crtc_fb(SYNTH_CRTC_ID, 0),
        Some(fb_id) => {
            // Honour FB_DAMAGE_CLIPS. Without it every commit presented the
            // whole framebuffer no matter how little changed -- 8.3 MB of CPU
            // stores at 1080p for a moved cursor or a blinking caret.
            let rect = upd.damage_clips.and_then(|blob_id| {
                let fb = get_fb(fb_id)?;
                damage_rect_from_blob(blob_id, fb.width, fb.height)
            });
            if !present_now_region(fb_id, SYNTH_CRTC_ID, rect) {
                rollback.restore();
                return Err(AtomicError::Device);
            }
        }
        // ACTIVE 0 -> 1 with no new fb: the CRTC comes back on with the fb
        // its plane still holds (`drm_atomic_helper_commit_modeset_enables`).
        // This un-blanked nothing, so a DPMS-style `ACTIVE = 1` left the
        // panel black until the next frame.
        _ => {
            if upd.active == Some(true) && !rollback.atomic.active && !crtc_relight() {
                rollback.restore();
                return Err(AtomicError::Device);
            }
        }
    }

    if completion {
        // One completion per CRTC in the commit; the pipeline has exactly
        // one. Paced to the synthetic vblank (not delivered now) for the
        // same anti-spin reason as the legacy page-flip path, and that is
        // when the out-fence signals: the new frame is being scanned out
        // and the previous buffer is free. Busy was checked above before
        // present.
        schedule_flip_completion(SYNTH_CRTC_ID, user_data, file, want_event, out_fence);
    }
    Ok(())
}

pub fn get_caps() -> Option<DrmCaps> {
    if !software_kms_active() {
        // The panel's capabilities come from the card that drives it. A compute
        // card reports its own display engine's limits, which userspace would
        // then apply to a monitor that card is not connected to.
        if let Some(d) = get_display_driver() {
            return Some(d.get_caps());
        }
    }
    // Software framebuffer fallback.
    let (w, h, _) = display_mode()?;
    Some(DrmCaps {
        has_3d: false,
        has_cursor: false,
        max_width: w,
        max_height: h,
    })
}

/// The pid to charge a new GEM object to, or 0 when there is no current thread
/// (a buffer allocated during boot, which no process exit should ever reclaim).
///
/// `pub(super)`: also called from `drm_scheme.rs`'s ioctl dispatch, to push
/// the caller's pid down into `DrmScheme::ioctl_owned` for drivers with
/// their own per-process resources (see `NvidiaGpu::nouveau_release_process`).
pub(super) fn current_pid() -> u64 {
    use zircon_object::object::KernelObject;
    kernel_hal::thread::get_current_thread()
        .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
        .map(|t| t.proc().id())
        .unwrap_or(0)
}

/// The thread id of the caller, or 0 when there is no current thread.
///
/// Only the crash-time ioctl trail wants this: a compositor drives the GPU
/// from more than one thread, and which one issued the last call before a
/// fault is half of telling a render thread's crash from the main loop's.
pub(super) fn current_tid() -> u64 {
    use zircon_object::object::KernelObject;
    kernel_hal::thread::get_current_thread()
        .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
        .map(|t| t.id())
        .unwrap_or(0)
}

/// Release every GEM object owned by `pid`, plus any framebuffer that was built
/// on one. Called once per process teardown.
///
/// This is the counterpart Linux gets for free from `drm_gem_release()` on the
/// DRM fd's last close. Without it a dumb buffer outlived its creator forever:
/// Xorg's modesetting driver allocates full-screen dumb buffers, the XFCE
/// session dies and respawns, and each generation's buffers stayed committed --
/// physically contiguous, up to 64 MiB each, owned by no address space.
///
/// Safe to do at process teardown specifically: the process's mappings are gone
/// by then, so nothing can still be writing through the `VmObject::new_physical`
/// view that `DrmDev::get_vmo` handed out over the same frames.
///
/// The driver's `free_buffer` runs with `DRM_STATE` RELEASED, for the reason
/// `snapshot_drivers` documents: the lock is an IRQ-disabling spinlock and a
/// driver call is not guaranteed to be cheap.
pub fn release_process(pid: u64) -> usize {
    if pid == 0 {
        return 0;
    }
    // A DRM file this process shared by `fork()` and that is still open in
    // another process keeps what the pid holds through it: handed to that
    // process before anything below releases by pid. See `file_inherit`.
    file_inherit::hand_over_inherited_files(pid);
    // Its EXECs the DRM core's queue still holds never reach the driver:
    // their fences fail now, before `nouveau_release_process` tears down
    // the context they were built for (`exec_sched::release_pid`). Lost once
    // in a merge (#3244); `exit_tests::the_exit_hook_cancels_them` checks it.
    super::drm_scheme::exec_sched::release_pid(pid);
    // The closes of files that went before their process did, ahead of the
    // driver's `release_pid` (see `file_handles`).
    file_handles::drain_closed_files();
    // If this process died with its page-flip completion still pending, drop
    // those events NOW: a later timer must not feed a reader a dead process's
    // user_data. (This is the fd-lifetime cancellation Linux does at file
    // close; DROP_MASTER deliberately no longer cancels events -- see
    // cancel_pending_events.)
    cancel_events_for_exit(pid);
    // Its syncobjs too (Linux: `drm_syncobj_release` when the file closes):
    // a crashed client's stayed in the table for the rest of the boot.
    let syncobjs = zcore_drivers::scheme::syncobj::release_owner(pid);
    if syncobjs > 0 {
        log::info!(
            "[drm] pid={} exit: gave back {} syncobj reference(s)",
            pid,
            syncobjs
        );
    }
    // Driver-private (nouveau `GEM_NEW`) framebuffers first, and BEFORE the
    // early return below: `nouveau_release_process`, which runs right after
    // this hook, drops everything the pid held, so a framebuffer of its own
    // left behind here means `crtc_fb` aimed at a buffer nobody owns and the
    // next repaint blitting whatever took its place. This has to happen while
    // `gem_mmap` still records who held what.
    //
    // It cannot live inside the block below, because that returns early when
    // the pid owns no entry in `state.handles` -- and a compositor using the
    // GL/Vulkan renderer owns NOTHING there: its buffers are all nouveau GEM
    // objects tracked in `gem_mmap`. That early return is precisely why a
    // crashed wlroots left its scanout framebuffer in place.
    //
    // What decides is `fb.owner`, the pid that issued the `ADDFB` -- NOT
    // whether the dying pid happens to be one of the GEM object's holders.
    // Those two are the same thing only while a buffer has a single holder,
    // and the X11 path is exactly where it has three: a GL client hands its
    // buffer to Xwayland, which hands it on to the compositor, so one object
    // is held by all three (`xwayland_chain_tests`). Keyed on `holds`, the
    // client exiting retired the COMPOSITOR's framebuffer and zeroed
    // `crtc_fb` with it -- after which every `PAGE_FLIP` and `SETCRTC` on that
    // id answers "no such fb" and wlroots has no output left to drive.
    //
    // Retiring by owner is also what makes the memory safe: since
    // `fb_take_gem_ref` the framebuffer holds a reference of its own
    // (`KMS_FB_HOLDER`), so a holder dying is never the last one while an fb
    // stands over the object -- the same invariant
    // `retire_framebuffers_for_handle` already relies on.
    //
    // Dumb buffers are deliberately not touched here; see
    // `retire_framebuffers_for_handle` for why their fb outlives its handle.
    {
        let mut state = DRM_STATE.lock();
        let before = state.framebuffers.len();
        let taken: Vec<(u32, u32)> = state
            .framebuffers
            .iter()
            .filter(|fb| {
                fb.gem_handle_id >= zcore_drivers::scheme::gem_mmap::DRIVER_HANDLE_BASE
                    && fb.owner == pid
            })
            .map(|fb| (fb.id, fb.gem_handle_id))
            .collect();
        state.framebuffers.retain(|fb| {
            fb.gem_handle_id < zcore_drivers::scheme::gem_mmap::DRIVER_HANDLE_BASE
                || fb.owner != pid
        });
        // A framebuffer the hardware (or a present) still reads keeps its
        // reference in the pin: dropped here, the exit would free the buffer
        // still on screen -- the case of a compositor that dies while another
        // process keeps the display. See `remove_fb`.
        let mut taken_unpinned = Vec::with_capacity(taken.len());
        for (fb_id, handle_id) in &taken {
            note_fb_retired(&mut state, *fb_id, FbRetired::ProcessExited);
            state.fb_refs.forget(*fb_id);
            if !state.scanout_pins.retire(*fb_id, true) {
                taken_unpinned.push((*fb_id, *handle_id));
            }
        }
        let taken = taken_unpinned;
        if state.framebuffers.len() != before {
            let live: Vec<u32> = state.framebuffers.iter().map(|fb| fb.id).collect();
            state.fb_backing.retain(|(id, _)| live.contains(id));
            let DrmState {
                framebuffers,
                crtc_fb,
                ..
            } = &mut *state;
            crtc_fb.retain_live(|id| framebuffers.iter().any(|fb| fb.id == id));
        }
        drop(state);
        // Outside the lock: these framebuffers are gone, so the references they
        // held go with them. Otherwise a compositor that crashed would leak
        // every scanout buffer it ever had -- `release_pid`, which runs next in
        // `nouveau_release_process`, drops only what the PID itself held, and
        // the fb's reference belongs to no pid at all.
        for (_, handle_id) in taken {
            fb_drop_gem_ref(handle_id);
        }
    }
    let (doomed, driver) = {
        let mut state = DRM_STATE.lock();
        if !state.handles.iter().any(|(_, _, owner)| *owner == pid) {
            return 0;
        }
        let mut doomed = Vec::new();
        state.handles.retain(|(handle, vmo, owner)| {
            if *owner == pid {
                doomed.push((*handle, vmo.clone()));
                false
            } else {
                true
            }
        });
        for (h, _) in &doomed {
            state.fb_refs.forget_dumb(h.id);
        }
        // A framebuffer backed by a handle we just dropped must go too, or
        // scanout would keep presenting freed physical memory.
        let doomed_fbs: Vec<u32> = state
            .framebuffers
            .iter()
            .filter(|fb| doomed.iter().any(|(h, _)| h.id == fb.gem_handle_id))
            .map(|fb| fb.id)
            .collect();
        for fb_id in doomed_fbs {
            // A dumb buffer: the pin's `Arc` clone is the reference.
            let _ = state.scanout_pins.retire(fb_id, false);
            state.fb_refs.forget(fb_id);
        }
        state
            .framebuffers
            .retain(|fb| !doomed.iter().any(|(h, _)| h.id == fb.gem_handle_id));
        let live_fbs: Vec<u32> = state.framebuffers.iter().map(|fb| fb.id).collect();
        state.fb_backing.retain(|(id, _)| live_fbs.contains(id));
        let DrmState {
            framebuffers,
            crtc_fb,
            ..
        } = &mut *state;
        crtc_fb.retain_live(|id| framebuffers.iter().any(|fb| fb.id == id));
        // Its flink names go with its last handles (`drm_gem_release`).
        gem_names::prune_gem_names(&mut state);
        let freed = gem_names::objects_to_free(&state, &doomed);
        (doomed, state.drivers.first().cloned().map(|d| (d, freed)))
    };
    if let Some((d, freed)) = driver {
        for handle in freed {
            d.free_buffer(handle);
        }
    }
    let freed: usize = doomed.iter().map(|(h, _)| h.size).sum();
    log::info!(
        "[drm] pid={} exited: released {} GEM object(s), {} KiB",
        pid,
        doomed.len(),
        freed / 1024
    );
    doomed.len()
}

pub fn gem_close(handle_id: u32) -> bool {
    let pid = current_pid();
    let mut state = DRM_STATE.lock();
    if let Some(pos) = state
        .handles
        .iter()
        .position(|(h, _, owner)| h.id == handle_id && owned_by(*owner, pid))
    {
        let (handle, vmo, _) = state.handles.remove(pos);
        state.fb_refs.forget_dumb(handle.id);
        // The object goes with its LAST handle (`gem_names::object_still_held`).
        let held = gem_names::object_still_held(&state, &vmo);
        let driver = state.drivers.first().cloned().filter(|_| !held);
        gem_names::prune_gem_names(&mut state);
        drop(state);

        if let Some(d) = driver {
            d.free_buffer(handle);
        }
        true
    } else {
        false
    }
}

/// Snapshot the registered drivers so they can be called with `DRM_STATE`
/// RELEASED. `DRM_STATE`'s `lock::Mutex` is an IRQ-disabling spinlock, and a
/// driver query is NOT guaranteed to be cheap: the NVIDIA RM one runs GSP RPCs
/// and a DDC/EDID probe on its first use (labwc's initial GETRESOURCES /
/// GETCONNECTOR), which can take hundreds of milliseconds — or wedge outright
/// on flaky hardware. Holding the spinlock across that stalls this CPU with
/// interrupts off and piles every other DRM caller (scanout, page flips,
/// events) up behind it, each also spinning with interrupts off: the whole
/// machine freezes. Same rule `alloc_buffer` already documents.
/// Tell EVERY registered card that `pid` is gone, so each frees the GPU
/// context, channels and VM it holds for it (`nouveau_release_process`).
///
/// A context lives on the card the process opened, and on a two-card box a
/// Vulkan/zink client opens both: NVK enumerates every node, and a client can
/// end up with a context on the card that is not the primary. The exit hook
/// used to ask only [`get_primary_driver`], so every context on the other card
/// outlived its process. They share one pool of `MAX_CTX` slots, and on a
/// dual-2060 box after a day of use all 31 were taken by dead pids on the
/// second card; the next client got a channel without a ring, its first EXEC
/// `ENODEV`, and NVK `VK_ERROR_DEVICE_LOST` (Steam's Chromium GPU process:
/// zink `vkCreateDevice` failed and its UI fell back to software).
pub fn release_process_on_all_drivers(pid: u64) {
    for driver in snapshot_drivers() {
        driver.nouveau_release_process(pid);
    }
}

fn snapshot_drivers() -> Vec<Arc<dyn DrmScheme>> {
    #[cfg(test)]
    DRIVER_SNAPSHOTS.fetch_add(1, Ordering::Relaxed);
    DRM_STATE.lock().drivers.clone()
}

/// Trips through `DRM_STATE` for the driver list, for the tests that hold
/// a query to one pass (`get_resources` clones under its own lock: not one).
#[cfg(test)]
pub(crate) static DRIVER_SNAPSHOTS: AtomicUsize = AtomicUsize::new(0);

pub fn get_resources() -> (Vec<u32>, Vec<u32>, Vec<u32>) {
    let (fbs, drivers) = {
        let state = DRM_STATE.lock();
        let fbs: Vec<u32> = state.framebuffers.iter().map(|fb| fb.id).collect();
        (fbs, state.drivers.clone())
    };

    // Software KMS path: synthesize one CRTC + connector so `drmIsKMS()`
    // passes and wlroots drives output through software scanout. Checked
    // FIRST, before touching any driver: `driver.get_resources()` on the
    // NVIDIA driver runs a live NV0073 display-control + DDC/EDID probe over
    // GSP (see nvidia.rs `rm_display_state`), and both GPU instances — the
    // console GPU AND the compute GPU — are registered as DRM drivers. Calling
    // it here would drive display RPCs through the compute GPU on every
    // GETRESOURCES and then throw the result away for the synthetic topology.
    if software_kms_active() {
        debug!(
            "[drm] GETRESOURCES: software KMS -> 1 crtc, 1 connector ({:?})",
            display_mode(),
        );
        return (fbs, vec![SYNTH_CRTC_ID], vec![SYNTH_CONNECTOR_ID]);
    }

    // No framebuffer display: fall back to driver-provided resources. When a
    // hardware-KMS driver is present, only include resources from hardware-KMS
    // drivers. Mixing non-KMS drivers (e.g. VirtIO) alongside them produces a
    // broken DRM topology (multiple CRTCs sharing one synthetic encoder), which
    // makes wlroots fail with "Failed to create DRM backend". If no driver has
    // hardware KMS, include all drivers (e.g. VirtIO-only with no display).
    let has_hardware_kms = drivers.iter().any(|d| d.has_hardware_kms());
    let mut crtcs: Vec<u32> = Vec::new();
    let mut connectors: Vec<u32> = Vec::new();
    for driver in &drivers {
        if !has_hardware_kms || driver.has_hardware_kms() {
            let (_, d_crtcs, d_conns) = driver.get_resources();
            // De-duplicate IDs that can appear across multiple drivers sharing
            // the same global DRM_STATE (e.g. two NVIDIA GPUs that both return
            // the same synthetic CRTC/connector IDs). Duplicate IDs confuse
            // wlroots into creating multiple outputs with identical resource
            // IDs, which leads to 0×0 dumb-buffer allocations and EINVAL.
            for id in d_crtcs {
                if !crtcs.contains(&id) {
                    crtcs.push(id);
                }
            }
            for id in d_conns {
                if !connectors.contains(&id) {
                    connectors.push(id);
                }
            }
        }
    }

    warn!(
        "[drm] GETRESOURCES: crtcs={} connectors={} fbs={} (driver-provided, NO framebuffer display -> scanout will NOT blit)",
        crtcs.len(),
        connectors.len(),
        fbs.len()
    );
    (fbs, crtcs, connectors)
}

pub fn get_connector(id: u32) -> Option<DrmConnector> {
    get_connector_among(snapshot_drivers, id)
}

/// [`get_connector`], asking only the drivers `drivers` hands back. Called
/// lazily so the synthetic id is still answered without a snapshot.
fn get_connector_among(
    drivers: impl FnOnce() -> Vec<Arc<dyn DrmScheme>>,
    id: u32,
) -> Option<DrmConnector> {
    // Keyed on the ID, never on which scanout path happens to be active right
    // now. The synthetic id is still served without touching a driver -- that
    // is what this gate was for: `nvidia.get_connector` runs a live GSP/DDC
    // EDID probe (rm_display_state) before it even range-checks the id, so a
    // GETCONNECTOR for the synthetic id would otherwise drive an RPC on both
    // GPUs (incl. the compute GPU) and stall wlroots' bind.
    //
    // What it must NOT do is decide, from `software_kms_active()`, whether a
    // DRIVER id is answerable at all. `software_kms_active()` is live state:
    // the NVIDIA driver's `has_hardware_kms()` is
    // `surfaceflip_enabled() && hwflip_ready()`, and `hwflip_ready()` latches
    // during bring-up. So the answer to this question could change BETWEEN a
    // client's GETRESOURCES and its GETCONNECTOR -- and when it flipped to
    // "software KMS", every driver id GETRESOURCES had just advertised started
    // coming back EINVAL. Mesa's `wsi_get_connectors` (VK_KHR_display) treats
    // a miss on any advertised id as fatal and reports the whole query as
    // VK_ERROR_OUT_OF_HOST_MEMORY, which is what `vulkaninfo` died with. The
    // id spaces do not overlap (synthetic 1..4, VirtIO 1000/2000, NVIDIA
    // 1001+), so an id is enough to decide who owns it.
    if id != SYNTH_CONNECTOR_ID {
        // Driver calls run with DRM_STATE released — see `snapshot_drivers`.
        for driver in drivers() {
            if let Some(conn) = driver.get_connector(id) {
                return Some(conn);
            }
        }
        return None;
    }
    let (w, h, _) = display_mode()?;
    // The real panel size from the UEFI-captured EDID, falling back to a
    // ~96 DPI estimate. This used to read only the coarse centimetre bytes,
    // and to accept either one of them alone — so a display that states its
    // size to the millimetre in a detailed timing (a TV: 885x497 mm) was
    // reported rounded to whole centimetres, and one that fills in only the
    // width was reported as `600x0` mm, which is an infinite DPI to every
    // client that divides by it.
    let (mm_width, mm_height) = get_connector_edid(SYNTH_CONNECTOR_ID)
        .and_then(|e| zcore_drivers::display::edid::physical_size_mm(&e))
        .unwrap_or_else(|| zcore_drivers::display::edid::estimated_size_mm(w, h));
    Some(DrmConnector {
        id: SYNTH_CONNECTOR_ID,
        connected: true,
        mm_width,
        mm_height,
        connector_type: 11,
    })
}

/// The bootloader-captured EDID, but only if it is a whole, self-consistent
/// block -- the one answer to "is this EDID usable", in the one place, for every
/// reader.
///
/// There were four spellings of this question, each with its own hardcoded 128,
/// and only the diagnostic in procfs looked at the header. For the BOOT EDID the
/// difference was cosmetic: `set_boot_edid` refuses an invalid block at the one
/// point it enters the kernel, so `boot_edid()` can only hand back one that
/// passed, and every decoder in `zcore_drivers::display::edid` re-checks anyway.
/// The `block_valid` call here is that brace's belt, and it is stated once so the
/// rule is findable.
///
/// The hole was on the other side. A DRIVER's block never goes through
/// `set_boot_edid`, and [`get_connector_edid`] served whatever a driver reported
/// straight to userspace on a length check alone -- including the 32 real bytes
/// zero-padded to 128 that `NvidiaGpu` used to synthesise, which cannot pass a
/// checksum and which every client that checks one throws away whole.
pub fn boot_edid_block() -> Option<[u8; zcore_drivers::display::edid::BLOCK_LEN]> {
    let (block, len) = zcore_drivers::display::boot_edid()?;
    if (len as usize) < zcore_drivers::display::edid::BLOCK_LEN {
        return None;
    }
    // No sequential test can tell this line from a bare `Some(block)`, and that
    // is not a gap in the tests: `set_boot_edid` refuses an invalid block at the
    // single point one enters the kernel, so `boot_edid()` cannot hand one back.
    // It stays because the rule belongs where it is read, not only where it is
    // enforced -- if that setter ever loosens, every reader is already covered.
    zcore_drivers::display::edid::block_valid(&block).then_some(block)
}

/// How many refused EDIDs have been named in the klog. Budgeted like every other
/// per-frame report here: a connector is probed on every `GETCONNECTOR`, and a
/// compositor that re-enumerates in a loop would otherwise pin the UART.
static EDID_REFUSALS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
const MAX_EDID_REFUSALS: u32 = 4;

/// Why a 128-byte block is not an EDID, in the words the klog uses. `None` when
/// it is one.
///
/// Split out from the refusal so the reason can be tested without a UART: the
/// two failures are told apart on purpose, because a wrong header means the
/// firmware handed over a bad pointer and a wrong checksum means it handed over
/// a real-but-corrupt read, and those are different things to go and look at.
fn edid_refusal_reason(block: &[u8]) -> Option<&'static str> {
    use zcore_drivers::display::edid;
    if block.len() < edid::BLOCK_LEN {
        return Some("short");
    }
    if edid::block_valid(block) {
        return None;
    }
    // `block_valid` checks the header first and then the checksum, so this
    // reproduces its order rather than guessing which one it tripped on.
    if block[..8] != [0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00] {
        Some("header")
    } else {
        Some("checksum")
    }
}

pub fn get_connector_edid(id: u32) -> Option<[u8; 128]> {
    get_connector_edid_among(snapshot_drivers(), id)
}

/// [`get_connector_edid`], asking only `drivers`.
fn get_connector_edid_among(drivers: Vec<Arc<dyn DrmScheme>>, id: u32) -> Option<[u8; 128]> {
    // Driver calls run with DRM_STATE released — see `snapshot_drivers`.
    for driver in drivers {
        if let Some(edid) = driver.get_connector_edid(id) {
            // Validated here, not in the driver, and for the same reason Linux
            // validates in `drm_connector_update_edid_property` rather than in
            // each driver: this is the one door the bytes leave through. A
            // driver reports what it read off the DDC line; whether that is fit
            // to be a monitor's identity is the core's call.
            if let Some(why) = edid_refusal_reason(&edid) {
                let n = EDID_REFUSALS.fetch_add(1, Ordering::Relaxed);
                if n < MAX_EDID_REFUSALS {
                    kernel_hal::klog_info!(
                        "[drm] connector {}: refusing the EDID a driver reported ({} is \
                         wrong), so the connector reports none and clients fall back to \
                         the mode{}",
                        id,
                        why,
                        if n + 1 == MAX_EDID_REFUSALS {
                            " (further refusals will not be reported)"
                        } else {
                            ""
                        }
                    );
                }
                continue;
            }
            return Some(edid);
        }
    }
    if id == SYNTH_CONNECTOR_ID {
        return boot_edid_block();
    }
    None
}

pub fn get_crtc(id: u32) -> Option<DrmCrtc> {
    get_crtc_among(snapshot_drivers, PANEL_CARD, id)
}

/// [`get_crtc`], asking only the drivers `drivers` hands back.
fn get_crtc_among(
    drivers: impl FnOnce() -> Vec<Arc<dyn DrmScheme>>,
    card: u32,
    id: u32,
) -> Option<DrmCrtc> {
    // Keyed on the ID, not on the live scanout path -- see `get_connector`
    // for why asking `software_kms_active()` here made advertised ids come
    // back EINVAL mid-probe. The synthetic id is still served without
    // touching a driver.
    if id != SYNTH_CRTC_ID {
        // Driver calls run with DRM_STATE released — see `snapshot_drivers`.
        for driver in drivers() {
            if let Some(mut crtc) = driver.get_crtc(id) {
                // Keep userspace-facing fb ids in the DRM core namespace,
                // nothing bound included: the driver's own id for what it
                // scans out (the firmware console, say) is an id no `GETFB`
                // on this fd can resolve, the same rule as
                // `with_core_scanout_state` for the primary plane.
                crtc.fb_id = DRM_STATE.lock().crtc_fb.get(card);
                return Some(crtc);
            }
        }
        return None;
    }
    display_mode()?;
    // `drm_mode_getcrtc` on an atomic driver: `x`/`y` are the primary plane's
    // `src_x >> 16`/`src_y >> 16`, which is where the last SETCRTC (or
    // SETPLANE, or atomic commit) put the plane in its fb. These were 0
    // whatever had been set.
    let state = DRM_STATE.lock();
    Some(DrmCrtc {
        id: SYNTH_CRTC_ID,
        fb_id: state.crtc_fb.panel(),
        x: state.atomic.src_x >> 16,
        y: state.atomic.src_y >> 16,
    })
}

/// How many CRTCs the card has, for the pipe index a `WAIT_VBLANK` names
/// (`_DRM_VBLANK_HIGH_CRTC_MASK` or `_DRM_VBLANK_SECONDARY`). One on the
/// software path; the drivers' own count otherwise. Only consulted for a
/// pipe index above 0, which nothing on a one-output desktop sends, so the
/// driver probe behind `get_resources` is not on the per-frame path.
pub fn crtc_count() -> usize {
    if software_kms_active() {
        return 1;
    }
    get_resources().1.len()
}

/// The planes the drivers list, each with the driver that listed it, from
/// ONE snapshot of the driver list: the walk `get_planes` and
/// `get_planes_typed` share.
///
/// Driver calls run with DRM_STATE released — see `snapshot_drivers`.
/// Mirrors the `get_resources` filter: when a hardware-KMS driver exists,
/// only its planes are exposed, to avoid a mixed 2-plane topology.
fn listed_planes() -> Vec<(Arc<dyn DrmScheme>, u32)> {
    let drivers = snapshot_drivers();
    let has_hardware_kms = drivers.iter().any(|d| d.has_hardware_kms());
    let mut planes: Vec<(Arc<dyn DrmScheme>, u32)> = Vec::new();
    for driver in drivers {
        if !has_hardware_kms || driver.has_hardware_kms() {
            // De-duplicate, for the same reason `get_resources` does it with
            // CRTCs and connectors: two cards of the same model return the
            // same synthetic ids (both NVIDIA GPUs say plane 3001), and a
            // plane list with the same id twice is a topology no client can
            // make sense of -- `drmModeGetPlane` on either entry answers with
            // the one plane, so index 1 contradicts index 0.
            for id in driver.get_planes() {
                if !planes.iter().any(|(_, listed)| *listed == id) {
                    planes.push((driver.clone(), id));
                }
            }
        }
    }
    planes
}

pub fn get_planes() -> Vec<u32> {
    if software_kms_active() {
        // One synthetic primary plane bound to the synthetic CRTC.
        return vec![SYNTH_PLANE_ID];
    }
    listed_planes().into_iter().map(|(_, id)| id).collect()
}

/// Every listed plane with its state, as `get_planes` then `get_plane` on
/// each id would give it, in ONE pass: one snapshot of the driver list and
/// each plane asked of the driver that listed it. `GETPLANERESOURCES` (the
/// type, to filter overlays for a legacy client) and `CREATE_LEASE` (a
/// CRTC's primary and cursor) used `get_plane` per id, each a snapshot and
/// a lookup across every driver; `drm_mode_getplane_res` walks once.
pub fn get_planes_typed() -> Vec<DrmPlane> {
    if software_kms_active() {
        return get_plane(SYNTH_PLANE_ID).into_iter().collect();
    }
    listed_planes()
        .into_iter()
        .filter_map(|(driver, id)| driver.get_plane(id))
        .map(|plane| with_core_scanout_state(PANEL_CARD, plane))
        .collect()
}

pub fn get_plane(id: u32) -> Option<DrmPlane> {
    get_plane_among(snapshot_drivers, PANEL_CARD, id)
}

/// [`get_plane`], asking only the drivers `drivers` hands back.
fn get_plane_among(
    drivers: impl FnOnce() -> Vec<Arc<dyn DrmScheme>>,
    card: u32,
    id: u32,
) -> Option<DrmPlane> {
    // Keyed on the ID, not on the live scanout path -- see `get_connector`
    // for why asking `software_kms_active()` here made advertised ids come
    // back EINVAL mid-probe. The synthetic id is still served without
    // touching a driver.
    let plane = if id != SYNTH_PLANE_ID {
        // Driver calls run with DRM_STATE released — see `snapshot_drivers`.
        drivers()
            .into_iter()
            .find_map(|driver| driver.get_plane(id))?
    } else {
        // No framebuffer display, no synthetic plane -- `get_connector` and
        // `get_crtc` gate their synthetic objects on `display_mode()` for the
        // same reason. Without it a headless primary node would report zero
        // planes from GETPLANERESOURCES and still answer GETPLANE(4), which
        // is a topology no client can reconcile.
        display_mode()?;
        DrmPlane {
            id: SYNTH_PLANE_ID,
            crtc_id: SYNTH_CRTC_ID,
            fb_id: 0,
            possible_crtcs: 1, // bitmask: CRTC index 0
            plane_type: 1,     // DRM_PLANE_TYPE_PRIMARY
        }
    };
    Some(with_core_scanout_state(card, plane))
}

/// `drm_mode_getplane` reports `plane->state->crtc` and `->fb`, both NULL
/// once the pipe is disabled (a `SETCRTC` without a mode, an `RMFB` of the
/// scanout) and both kept under DPMS off. The core's `crtc_fb` is the
/// framebuffer on the one primary plane, in the DRM id namespace: the
/// driver's own fb id (its own namespace) must not reach userspace, and
/// the synthetic plane used to report no framebuffer at all and a CRTC
/// even with nothing on it.
fn with_core_scanout_state(card: u32, mut plane: DrmPlane) -> DrmPlane {
    if plane.plane_type == 1 {
        let crtc_fb = DRM_STATE.lock().crtc_fb.get(card);
        plane.fb_id = crtc_fb;
        if crtc_fb == 0 {
            plane.crtc_id = 0;
        }
    }
    plane
}

/// Put the process-wide output state a present depends on back to its defaults.
///
/// Called when an emulated output detaches, INCLUDING while a panic unwinds. A
/// test that fails half way through would otherwise leave a visible software
/// cursor, or a blanked CRTC, behind, and the next test then fails for a reason
/// that is not its own -- exactly the noise [`test_globals`] exists to remove.
/// Call it with no display registered, so unblanking cannot clear one.
/// What [`reset_output_state_for_test`] puts back, read back: the flags a test
/// must hand over at their boot values when it releases the DRM test lock.
///
/// The lock stops two tests from interleaving, but it does not stop one from
/// leaving a flag flipped for the NEXT holder, which is the same defect with
/// a different clock: the victim is whoever takes the lock next, and the
/// suite reports the victim. `test_globals::Held` checks this on release so
/// the panic names the test that left it.
///
/// Only the flags, not the counters below them: a stale counter is a
/// diagnostic, and the tests that read one reset it themselves.
#[cfg(test)]
pub(crate) fn output_state_left_dirty() -> Option<alloc::string::String> {
    use alloc::format;
    let mut out = alloc::vec::Vec::new();
    for (name, is, should) in [
        ("crtc_blanked", crtc_blanked(), false),
        ("crtc_enabled", crtc_enabled(), true),
        // The latch itself, NOT `scanout_paused()`: that reader expires a
        // watchdogged pause whose deadline has passed, so it would repair the
        // very state it is asked to diagnose -- and a test that leaves the
        // pause set would be reported dirty or clean depending on how long the
        // audit took to run. An audit must not have a clock in it.
        (
            "scanout_paused",
            SCANOUT_PAUSED.load(Ordering::SeqCst),
            false,
        ),
        ("atomic_enabled", atomic_enabled(), false),
        ("present_probe_enabled", present_probe_enabled(), false),
        ("cursor_from_client", cursor_from_client(), false),
        ("present_repair_enabled", present_repair_enabled(), true),
        ("present_skip_enabled", present_skip_enabled(), false),
    ] {
        if is != should {
            out.push(format!("{name}={is} (should be {should})"));
        }
    }
    // The framebuffer the CRTC has bound, which is the one global
    // `atomic_commit` INHERITS: `new_fb = upd.plane_fb_id.unwrap_or(crtc_fb())`,
    // so a request that names no `FB_ID` scans out whatever the last test left
    // bound. Left naming a framebuffer that is not in the table any more -- or
    // never was -- the next atomic commit on the panel answers `NotFound` and
    // the test that gets it did nothing wrong. Which is exactly how
    // `out_fence_tests` fell 7 runs in 8 at 16 threads while passing alone.
    let cur = crtc_fb();
    if cur != 0 {
        out.push(format!(
            "crtc_fb={cur:#x} (should be 0{})",
            if get_fb(cur).is_some() {
                ""
            } else {
                ", and that framebuffer does not even exist"
            }
        ));
    }
    // The watchdog deadline goes with it: armed with the latch already clear,
    // it expires nothing and nobody reads it, but the next
    // `set_scanout_paused_for` of the next test compare-exchanges against a
    // deadline it did not write.
    let deadline = SCANOUT_PAUSE_DEADLINE_NS.load(Ordering::SeqCst);
    if deadline != 0 {
        out.push(format!(
            "scanout pause deadline still armed at {deadline} ns"
        ));
    }
    // And the machine itself. In a test build the boot-time bring-up is a
    // no-op (see `fs::drm_bring_up`), so a card or a `/dev/dri` node still
    // there on release is one this test registered and did not take down --
    // which is how `software_kms_active()` comes out false under the NEXT
    // test and its synthetic CRTC starts answering `EntryNotFound`.
    let cards = DRM_STATE.lock().drivers.len();
    if cards != 0 {
        out.push(format!("{cards} DRM driver(s) still registered"));
    }
    let nodes = gpu_nodes().len();
    if nodes != 0 {
        out.push(format!("{nodes} /dev/dri node(s) still in the table"));
    }
    if out.is_empty() {
        None
    } else {
        Some(out.join(", "))
    }
}

#[cfg(test)]
pub(crate) fn reset_output_state_for_test() {
    set_crtc_blanked(false);
    set_crtc_enabled(true);
    // A pause is the one latch that makes a present SUCCEED while touching
    // nothing: `present_now_checked` acknowledges the flip and returns Ok. One
    // leaked by an earlier test would make every later present test pass for no
    // reason at all, which is worse than failing. Cleared straight on the
    // atomics rather than through `set_scanout_paused(false)`, which would
    // present -- and this runs with no display registered, on purpose.
    SCANOUT_PAUSED.store(false, Ordering::SeqCst);
    SCANOUT_PAUSE_DEADLINE_NS.store(0, Ordering::SeqCst);
    SCANOUT_STALE.store(false, Ordering::SeqCst);
    // Nothing bound to any CRTC, which is what a fresh boot looks like and
    // what the next test's atomic commit inherits when it names no `FB_ID`.
    DRM_STATE.lock().crtc_fb = CardFbs::new();
    // Back to "nobody has said", which is what a fresh process looks like.
    HW_CURSOR.store(0, Ordering::Relaxed);
    // And back to the default boot, where the atomic uAPI is off.
    set_atomic_enabled(false);
    // The probe is a diagnostic armed from the cmdline, so a test that armed it
    // must not leave it armed: it makes every later present read its window
    // twice and can put a line in the klog for a frame nobody was looking at.
    // Its report budget goes back too, or the last test to run finds it spent.
    set_present_probe_enabled(false);
    set_cursor_from_client(false);
    // Back to the boot default (ON). A test that disarmed repair must not leave
    // every later present skipping the settle-and-recopy pass.
    set_present_repair_enabled(true);
    // `set_present_skip_enabled` resets the band state itself, which is what a
    // fresh boot looks like: nothing known about what the panel holds. A leaked
    // hash would make a later test's present skip a band for a reason that has
    // nothing to do with what it is testing.
    set_present_skip_enabled(false);
    CURSOR_WINDOWS_WIDENED.store(0, Ordering::Relaxed);
    SKIP_BANDS_SKIPPED.store(0, Ordering::Relaxed);
    SKIP_PRESENTS.store(0, Ordering::Relaxed);
    REPAIR_ROUNDS_RUN.store(0, Ordering::Relaxed);
    PROBE_REPORTS.store(0, Ordering::Relaxed);
    ZERO_REPORTS.store(0, Ordering::Relaxed);
    // The split source budgets leak across tests exactly like the shared one
    // did: a test that spends the one clean line would leave the next test
    // asserting about a line the budget had already refused.
    ZERO_FOUND_REPORTS.store(0, Ordering::Relaxed);
    ZERO_CLEAN_REPORTS.store(0, Ordering::Relaxed);
    ZERO_GREW_REPORTS.store(0, Ordering::Relaxed);
    // A save left behind describes a panel the next test does not have, and the
    // erase would put those pixels onto it.
    forget_cursor_under();
    CLEAN_SOURCE_LINES.store(0, Ordering::Relaxed);
    BLACK_SOURCE_LINES.store(0, Ordering::Relaxed);
    GREW_SOURCE_LINES.store(0, Ordering::Relaxed);
    // A leaked `PANEL_FB` makes a later test's damage box either honoured or
    // promoted for a reason that has nothing to do with what it is testing --
    // and the ids the tests pick collide freely, so it would sometimes match.
    set_panel_fb(0);
    DAMAGE_PROMOTIONS_LOGGED.store(0, Ordering::Relaxed);
    // And "nobody has claimed a VT", which is what lets the next test's first
    // present claim the foreground one instead of being suppressed by a
    // neighbour's leftover owner.
    DRM_STATE.lock().graphics_vt = None;
    let mut st = DRM_STATE.lock();
    st.cursor = CursorState::default();
    st.crtc_fb.clear();
    st.fb_refs.clear();
    // A committed atomic state outlives the test that committed it: the next
    // one's ACTIVE=0 then reads as a modeset (the CRTC is on) and is refused
    // for a reason that has nothing to do with what it was testing.
    st.atomic = AtomicKmsState::default();
}

#[cfg(test)]
pub(crate) mod test_globals;

#[cfg(test)]
mod release_tests;

#[cfg(test)]
mod prime_import_ref_tests;

#[cfg(test)]
mod damage_tests;

/// The node naming and minor arithmetic, which is what `/dev/dri`,
/// `/sys/class/drm` and `/sys/dev/char` all derive their entries from.
/// Covers the minor arithmetic that used to be four hand-written names, and
/// the table [`build_gpu_nodes`] builds over real registered drivers -- the
/// emulated GPU can declare a role and a PCI address, which is all the node
/// order reads.
#[cfg(test)]
mod node_tests;

/// Tests for the write-combining edge arithmetic of the present path.
///
/// Nothing here touches a display: [`expand_x_for_wc`] is pure arithmetic, and
/// it is the whole of the mitigation for a hardware behaviour the module
/// documents -- a blit whose left or right edge sits mid-line makes the GOP/BAR1
/// aperture flush a half-full combine buffer over the neighbouring pixels,
/// which is seen as leftover squares and stripes.
#[cfg(test)]
mod wc_edge_tests;

/// Tests for ADDFB2 validation and for the refresh rate the synthetic vblank
/// is paced from. Both are pure functions of their arguments (`create_fb` needs
/// only a GEM entry in `DRM_STATE`, planted the way `release_tests` does).
#[cfg(test)]
mod fb_validation_tests;

/// Tests for the refresh rate the synthetic vblank is paced from.
#[cfg(test)]
mod refresh_tests;

/// Tests for the rectangle algebra the software cursor uses to decide what to
/// repaint. Both helpers are pure, and both feed blits into the scanout
/// aperture, so an over-small union leaves cursor debris and an over-large one
/// costs a full-screen copy per mouse move.
#[cfg(test)]
mod cursor_rect_tests;

/// Tests for the copy-engine staging repack: the buffer the CPU packs a frame
/// into when the GPU's pitched 2D path is unavailable, before the copy engine
/// DMAs it flat into the scanout framebuffer.
///
/// This runs for real under libos -- `VmObject::new_contiguous` and
/// `phys_to_virt` both work on the host -- so the test can read the staging
/// buffer back byte for byte and see exactly what the copy engine would have
/// carried to the screen.
#[cfg(test)]
mod ce_staging_tests;

/// Tests for the lifetime of a framebuffer built on a *nouveau* GEM object, as
/// opposed to a dumb buffer. The two are deliberately different, and getting
/// them the same way round is what keeps a crashed compositor from leaving the
/// panel scanning out memory that now belongs to somebody else.
#[cfg(test)]
mod nouveau_fb_lifetime_tests;

/// What a present that puts no pixels on the screen reports back.
///
/// The compositor log that prompted these was a wall of
/// `[backend/drm/legacy.c:123] connector HDMI-A-1: Failed to set CRTC: I/O
/// error` at ~8 Hz — wlroots' legacy backend retrying a modeset that the
/// kernel kept answering `EIO`, never advancing to page-flips, while the
/// kernel side printed nothing at all (every reason in here is a `warn!`,
/// and the rig boots at `LOG=error`). `EIO` also named none of the causes,
/// so the photo of the screen could not be turned into a diagnosis.
///
/// These pin the distinction the ioctl arms now depend on: which reason it
/// was, and — for the arms — whether it is the caller's fault.
#[cfg(test)]
mod present_error_tests;

/// The lifetime contract a KMS framebuffer keeps over a nouveau GEM object,
/// and the bug that made the GL/Vulkan desktop impossible.
///
/// A compositor using the GL/Vulkan renderer allocates its scanout buffer with
/// `GEM_NEW`, calls `ADDFB2` on the handle, and then CLOSES the handle right
/// away. That is not teardown -- it is the normal, required dance, because on
/// Linux a `drm_framebuffer` holds its own reference on the GEM object and the
/// buffer lives until `RMFB`. Closing the handle is how a client avoids
/// leaking handles for every buffer it ever scans out.
///
/// The reference used to be acquired only after backing lookup and optional
/// driver framebuffer creation. A concurrent last `GEM_CLOSE` could win in
/// that gap, free the object, and leave the newly registered framebuffer with
/// a stale physical address. The lookup and KMS reference are now one atomic
/// operation in `gem_mmap`.
///
/// The dumb-buffer half of this contract is
/// `gem_close_keeps_a_framebuffer_and_its_memory_alive`, which has always
/// passed because an `Arc<VmObject>` in `fb_backing` was the reference. These
/// are its nouveau counterpart.
#[cfg(test)]
mod nouveau_fb_gem_reference_tests;

/// `drm_read()` semantics for the DRM event queue: as many whole events as
/// fit, and a buffer too small for the first one is the caller's error, not an
/// empty queue.
#[cfg(test)]
mod drm_event_read_tests;

/// Handles and framebuffers are one process-wide table here, not the per-`drm_file`
/// idr and fb list Linux keeps. The owner pid is what stands in for that, and
/// these are the uAPI entry points where Linux resolves an id against the
/// calling file: `drm_gem_object_lookup` for PRIME export and ADDFB, and
/// `file_priv->fbs` for RMFB. Without the checks, handle ids are sequential
/// from 1 and fb ids from 1, so reading the compositor's screen from an
/// unprivileged process took no guessing.
#[cfg(test)]
mod gem_ownership_tests;

/// The same rule seen from the other side: the hops an X11 GL client's buffer
/// legitimately makes must all be allowed.
///
/// `gem_ownership_tests` above pins that process B cannot touch process A's
/// handle. That is only half a rule — the half a hardening change gets right
/// by construction. The other half is that a buffer handed **on** stays
/// reachable by whoever it was handed to, and under Xwayland it is handed on
/// twice: the client allocates it, Xwayland imports and re-exports it, and the
/// compositor imports it. `zcore_drivers::scheme::gem_mmap`'s
/// `xwayland_chain_tests` cover that chain for a driver-private (nouveau) GEM
/// object; these cover it for a generic one, which takes a different route —
/// a fresh handle per importer out of `import_dmabuf` rather than a shared
/// reference on the original.
#[cfg(test)]
mod prime_import_chain_tests;

/// Which card a `PRIME_FD_TO_HANDLE` resolves against: the reverse lookup
/// knows the memory, and the importing node's card decides whose handle that
/// is. The hole under one desktop across two cards.
#[cfg(test)]
mod prime_import_card_tests;

#[cfg(test)]
mod atomic_transaction_tests;
/// Turning a screen off, and a commit that fails leaving nothing behind.
#[cfg(test)]
mod blanking_and_atomic_rollback_tests;

#[cfg(test)]
mod cursor_invalidate_tests;

/// The other half of "invalidate what you READ": whether the present
/// invalidated the pointer's window *at all*.
///
/// [`cursor_invalidate_tests`] above is about the columns within that window.
/// This one is about a present that never reaches the window: a damage-clipped
/// commit. `dma_sync_scanout_src_from_device` flushes one contiguous run from
/// the damage box's first row to its last, so a pointer sitting outside those
/// rows is blended from lines nothing invalidated.
///
/// The screen cannot show this in a host test — there is no stale cache to
/// read — so what is checked is the decision itself, through the same
/// [`cursor_read_is_synced`] the present calls.
#[cfg(test)]
mod partial_present_cursor_sync_tests;

/// Tests for the "one page flip outstanding" invariant, driven single-threaded
/// with no timers: the queue and the pending latch are private statics in this
/// module, so a test can put them into exactly the state the race produced.
#[cfg(test)]
mod vblank_phase_tests;

/// Tests for the lattice the synthetic vblank counter is anchored on, across a
/// change of refresh. See [`VblankLattice`].
#[cfg(test)]
mod vblank_lattice_tests;

#[cfg(test)]
mod flip_latch_tests;
#[cfg(test)]
mod flip_per_crtc_tests;

#[cfg(test)]
mod delivery_claim_tests;

/// Tests for the reference the present path holds on a framebuffer's backing
/// while it blits with `DRM_STATE` released.
#[cfg(test)]
mod present_lifetime_tests;

/// RMFB/CLOSEFB/process exit racing a present or a hardware flip: the
/// memory stays until nothing reads it (`scanout_pin`).
#[cfg(test)]
mod scanout_pin_tests;

/// A DRM file inherited by fork() outlives its creator's exit.
#[cfg(test)]
mod file_inherit_tests;

/// The two latches that can leave a desktop frozen: the scanout pause (and its
/// watchdog) and the mark that says the panel is a frame behind `crtc_fb`.
///
/// None of this had a test. It is also the only path in the file where a
/// present SUCCEEDS while touching no pixels, which is what makes it worth
/// pinning twice over: a pause leaked out of one test would make every later
/// present test pass for a reason that has nothing to do with what it checks.
#[cfg(test)]
mod scanout_pause_tests;

/// Tests for the present probe: the thing that answers whether the pixels were
/// already wrong when the kernel got them.
///
/// The probe is a diagnostic, and a diagnostic that lies is worse than none: if
/// it can miss a change inside the window it is asked about, a clean log
/// wrongly clears the compositor; if it can fire on a change outside that
/// window, every frame reports and the log says nothing. Both directions are
/// pinned here, as is the blind spot it does have -- the rows it steps over --
/// because that one is a deliberate trade and not an accident.
#[cfg(test)]
mod present_skip_tests;

/// The boot-long counters behind `/proc/present`: how often the source moved
/// under the copy, where on screen, and what the repair did about it. Its own
/// file because `drm.rs` sits on the size ratchet; it is a child of `drm`, so
/// `use super::*` still sees the probe's own private statics.
mod present_counters;
use present_counters::{note_probe_mismatch, note_repair};
pub use present_counters::{
    present_probe_counters, probe_band_hits, probe_band_px, PresentProbeCounters,
};

#[cfg(test)]
mod present_probe_tests;

/// Tests for the one rule about whether an EDID is fit to be served.
///
/// The bytes that leave through the connector's EDID property are a monitor's
/// identity: its make, its model, its stated physical size and its native
/// timing. A client scales its whole UI by that size and picks its mode from
/// that timing, so serving a block that is not an EDID is not a cosmetic
/// problem -- and the one path that could only ever produce such a block was
/// the one nothing checked.
#[cfg(test)]
mod edid_gate_tests;

/// Tests for how far right a blit of the CRTC framebuffer may go.
///
/// One number, asked by four places, and the two regimes it has to tell apart
/// look identical from inside any one of them: past the visible width is the
/// display's own off-screen padding when the image covers the screen, and it is
/// the screen itself when the image does not. Getting that backwards is either a
/// write-combining buffer flushed half-full (a fraction of one blit) or the
/// framebuffer's row padding painted onto the desktop (pixels a person sees).
/// An `ADDFB2` that cannot be backed has to say which of the two it is.
///
/// `resolve_gem_backing_for` answers `None` for a handle nobody has heard of
/// and for a VRAM-only GEM alike, and the person reading dmesg needs opposite
/// things from the two. A Vulkan swapchain gets the second, because NVK
/// renders into device memory, and the old line told them to go looking for a
/// handle that was there all along.
#[cfg(test)]
mod unresolved_backing_tests;

#[cfg(test)]
mod image_pitch_tests;

/// Tests for the two numbers the present's timing line reports: what the source
/// flush costs, and what the blit needed out of it.
///
/// They exist because the line they go in was behind `if rect.is_none()`, so a
/// damage-clipped present -- every frame a compositor with damage tracking puts
/// up, which is every frame labwc puts up -- printed nothing at all. The one
/// number that says whether the flush is oversized was the one number never
/// reported.
#[cfg(test)]
mod present_cost_tests;

#[cfg(test)]
mod crtc_sequence_event_tests;

#[cfg(test)]
mod damage_against_the_panel_tests;

/// Tests for which card the display questions are asked of.
///
/// They exist because `software_kms_active()` asked `drivers.first()`, which on
/// a two-card box is the compute card -- the one with no monitor on it.
#[cfg(test)]
mod display_driver_tests;

/// Tests for the signals around the deferred console-GPU bring-up.
#[cfg(test)]
mod console_bringup_signal_tests;
