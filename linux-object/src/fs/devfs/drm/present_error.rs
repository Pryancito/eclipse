//! Why a present could not put pixels on the screen ([`PresentError`]), and
//! the display flush that decides whether a copied frame is really up.

use super::*;

/// Why a present could not put the caller's pixels on the screen.
///
/// The present path used to answer a bare `false`, and every ioctl arm turned
/// that into `EIO`. Two things went wrong with that. wlroots' legacy backend
/// treats a failed `drmModeSetCrtc` as a failure of the *output*, so it retries
/// the whole modeset on the next frame and never advances to page-flipping:
/// one unpresentable frame cost the entire desktop, at the 8 Hz storm of
/// "connector HDMI-A-1: Failed to set CRTC: I/O error" the compositor log
/// shows. And `EIO` named none of the causes below, while the kernel side of
/// each one is a `warn!` that a rig booted at `LOG=error` never prints -- so
/// the console said nothing at all about which it was.
///
/// Both halves need the reason: the arms answer with the errno Linux answers
/// with (a bad fb id is `ENOENT`, not `EIO`), and say on the console which of
/// these happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentError {
    /// No framebuffer object carries this id. Linux's `drm_mode_setcrtc` and
    /// `drm_mode_setplane` both answer `ENOENT` here ("Unknown FB ID"), and a
    /// client that lost its fb behind its back -- see
    /// [`retire_framebuffers_for_handle`] -- needs to be told *that*, not
    /// "I/O error".
    NoSuchFb,
    /// No display scheme is registered to blit into.
    NoDisplay,
    /// The fb exists but describes no memory (`phys_addr`/`size` of 0), so
    /// there is nothing to copy from.
    NoBacking,
    /// The fb's pixels are in a layout the present cannot read -- today, any
    /// [`ScanoutLayout::BlockLinear`] one, because the copy is linear and the
    /// copy engine cannot yet do the block-linear swizzle.
    ///
    /// This is the DRM-correct answer to "can you scan this out", and the
    /// reason it is an error rather than a best-effort copy: a block-linear
    /// surface read as if it were pitched is a screen of garbage, while a
    /// refusal makes a compositor's test commit fail and the compositor
    /// negotiate a linear buffer instead, by itself.
    UnsupportedLayout,
    /// The pixels were copied into the display's memory, but the display
    /// refused to show them: [`DisplayScheme::flush`] answered an error (on
    /// VirtIO GPU, `TRANSFER_TO_HOST_2D` or `RESOURCE_FLUSH` failed). The
    /// screen still carries an older frame, so this is the one reason besides
    /// [`PresentError::NoSuchFb`] that must NOT be reported as a frame that
    /// went up: a flip that answered success here sent a completion for a
    /// frame nobody can see. Linux answers a driver's failed flip/modeset
    /// with its error and no event, and so does this (`EIO`).
    FlushFailed(zcore_drivers::DeviceError),
}

impl PresentError {
    /// Short, stable text for the console line — the tag a bug report greps for.
    pub fn as_str(self) -> &'static str {
        match self {
            PresentError::NoSuchFb => "no such fb id",
            PresentError::NoDisplay => "no display to blit into",
            PresentError::NoBacking => "fb has no backing memory",
            PresentError::UnsupportedLayout => "fb layout is not scanout-able",
            PresentError::FlushFailed(_) => "display refused the flush",
        }
    }

    /// Whether the frame is owed a completion event although the present
    /// failed. Only for the failures where the frame merely was not copied
    /// and the flip itself stands (see [`flip_presenting`]); never for an fb
    /// that does not exist or for a display that refused the frame, which
    /// fail the ioctl and so owe the client nothing to wait for.
    pub fn flip_still_completes(self) -> bool {
        !matches!(self, PresentError::NoSuchFb | PresentError::FlushFailed(_))
    }
}

/// Display flush failures reported on the console so far. Bounded: a device
/// that refuses every flush would otherwise print one line per frame.
static FLUSH_FAILS_LOGGED: AtomicU32 = AtomicU32::new(0);
const FLUSH_FAIL_LOG_BUDGET: u32 = 8;

/// Total display flush failures, for tests and `/proc`-style counters.
pub static FLUSH_FAILS: AtomicU64 = AtomicU64::new(0);

/// Push what the blit wrote to the screen, and say so if the display refused.
///
/// On failure the panel no longer carries what the band hashes and
/// [`panel_fb`] say it does (the display memory has the new pixels, the
/// screen does not), so both are forgotten: the next present copies and
/// flushes the whole frame instead of trusting a damage box or a band skip
/// against a frame that never reached the screen.
pub(super) fn flush_display(display: &dyn DisplayScheme, fb_id: u32) -> Result<(), PresentError> {
    match display.flush() {
        Ok(()) => Ok(()),
        Err(e) => {
            FLUSH_FAILS.fetch_add(1, Ordering::Relaxed);
            super::panel_state::panel_state_reset();
            let n = FLUSH_FAILS_LOGGED.fetch_add(1, Ordering::Relaxed);
            if n < FLUSH_FAIL_LOG_BUDGET {
                // error!: the rig boots at LOG=error and this is the line that
                // says why the screen stopped updating.
                log::error!(
                    "[drm] present fb={}: display '{}' flush failed: {:?} -- frame not shown{}",
                    fb_id,
                    display.name(),
                    e,
                    if n + 1 == FLUSH_FAIL_LOG_BUDGET {
                        " [further flush failures not logged]"
                    } else {
                        ""
                    }
                );
            }
            Err(PresentError::FlushFailed(e))
        }
    }
}
