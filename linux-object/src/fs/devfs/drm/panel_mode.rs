//! The panel's mode, when a driver can change it.
//!
//! For most of this DRM core the panel has exactly one mode: the one the
//! firmware set, which [`super::display_mode`] reads off the boot framebuffer.
//! A driver that does real modesets -- nvidia-modeset on the card it scans
//! out, as `nvidia-drm.modeset=1` in Linux -- lists the monitor's own modes
//! ([`driver_modes`]), and a client's `SETCRTC` or atomic `MODE_ID` to another
//! one goes to that driver ([`set_mode`]). From then on [`panel_mode`] is the
//! mode the client set, so the connector, the CRTC readback and the checks
//! against the active area agree with what the monitor shows.
//!
//! The boot framebuffer keeps its size: [`super::display_mode`] still answers
//! the console's geometry, which is what the CPU and copy-engine presents
//! write into.

use super::get_display_driver;
use lock::Mutex;
use zcore_drivers::scheme::drm::DisplayMode;

/// The mode a client set through the driver, `None` while it is the
/// firmware's.
static SET_MODE: Mutex<Option<(u32, u32)>> = Mutex::new(None);

/// What the panel scans out now: the mode a client set, else the
/// firmware's (`display_mode`'s width and height).
pub fn panel_mode() -> Option<(u32, u32)> {
    if let Some(m) = *SET_MODE.lock() {
        return Some(m);
    }
    super::display_mode().map(|(w, h, _)| (w, h))
}

/// The modes the panel's driver can set, preferred first. Empty when it
/// cannot set any: the connector then lists the firmware's one mode.
///
/// With `resolution=WxH` in rboot.conf, the driver's mode of that size is the
/// preferred one, so the compositor enables the output at it instead of at
/// the monitor's native mode (`zcore_drivers::display::prefer_requested`).
pub fn driver_modes() -> alloc::vec::Vec<DisplayMode> {
    let modes = get_display_driver()
        .map(|d| d.display_modes())
        .unwrap_or_default();
    zcore_drivers::display::prefer_requested(modes, zcore_drivers::display::requested_mode())
}

/// Why [`set_mode`] did not set a mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModeRefused {
    /// The driver does no modesets: the panel has only the firmware's mode.
    Fixed,
    /// The driver tried, and says why not.
    Driver(alloc::string::String),
}

/// Ask the panel's driver for `width`x`height` at about `refresh_hz`,
/// scanning out `fb_id`. `test_only` only validates it (atomic `TEST_ONLY`
/// and `atomic_check`). Call it with no DRM lock held.
pub fn set_mode(
    width: u32,
    height: u32,
    refresh_hz: u32,
    fb_id: u32,
    test_only: bool,
) -> Result<(), ModeRefused> {
    let driver = get_display_driver().ok_or(ModeRefused::Fixed)?;
    // The driver knows its own fb ids, not the DRM core's.
    let own = super::get_fb(fb_id)
        .and_then(|fb| fb.driver_fb_id)
        .unwrap_or(0);
    // A real modeset scans `fb_id` out from then on, like a flip: pinned
    // across the call, and the hardware's once accepted (`scanout_pin`).
    let mut answer = None;
    if own != 0 && !test_only {
        let _ = super::scanout_pin::flip_pinned(super::PANEL_CARD, fb_id, Some(&driver), |_| {
            let r = driver.set_display_mode(width, height, refresh_hz, own, false);
            let ok = matches!(r, Some(Ok(())));
            answer = Some(r);
            ok
        });
    }
    let answer = match answer {
        Some(r) => r,
        None => driver.set_display_mode(width, height, refresh_hz, own, test_only),
    };
    match answer {
        None => Err(ModeRefused::Fixed),
        Some(Err(why)) => Err(ModeRefused::Driver(why)),
        Some(Ok(())) => {
            if !test_only {
                record(width, height);
            }
            Ok(())
        }
    }
}

/// The mode the driver now scans out. The firmware's own size clears the
/// override, so [`panel_mode`] answers as before.
fn record(width: u32, height: u32) {
    let firmware = super::display_mode().map(|(w, h, _)| (w, h));
    *SET_MODE.lock() = (firmware != Some((width, height))).then_some((width, height));
}

/// Whether a client's mode needs a modeset: it is not what the panel shows.
pub fn needs_modeset(width: u32, height: u32) -> bool {
    panel_mode() != Some((width, height))
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    *SET_MODE.lock() = None;
}
