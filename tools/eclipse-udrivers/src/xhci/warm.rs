//! The Warm Port Reset of a USB 3 root port (xHCI 1.2 §4.19.5.1).
//!
//! A USB 3 port trains its own link, so the driver never resets one: that
//! is why [`Xhci::attach`](super::Xhci::attach) skips the reset it does
//! for USB 2. But the training can end in two places a device never comes
//! out of by itself, and the ordinary (hot) reset cannot bring it out of
//! either:
//!
//! - **Inactive** (PLS 6). The link tried, failed, and gave up. The port
//!   still reads a device on it, so nothing about it looks like an unplug;
//!   it simply never enables and never transfers again.
//! - **Cold Attach** (CAS). The device was attached while the port's link
//!   was down -- a cold boot with the cable already in, a hub that powered
//!   its port late -- and the controller cannot see it. CCS reads *zero*
//!   here, so the port looks empty and no connection change ever comes.
//!
//! Both are what a Warm Port Reset is for: it resets the link itself (a
//! hot reset only resets the device behind a trained link). Without it a
//! USB 3 port that lands in either state is dead until the machine
//! reboots, and the driver has no way even to say so.
//!
//! The reset is bounded: [`WARM_TRIES`] of them for one device, and then
//! the port is left alone. The bound is not politeness. The reset is
//! itself a change of the port, so it raises an event that brings the
//! driver back to the same port; a link that will not train (a broken
//! cable, a device half in its socket) would otherwise have the driver
//! resetting it for ever, with every keyboard and every disk on the
//! controller waiting behind that one port. Once the tries are spent the
//! driver stops resetting, so nothing raises a change, so the port goes
//! quiet -- and the count starts over for whatever is plugged in next.

use super::{wait, Xhci, HUB_CHANGE_RESET, HUB_PORT_RESET};
use super::{PORT_CCS, PORT_CHANGES, PORT_PP, PORT_PRC};
use std::time::Duration;

/// Warm Port Reset: write-1, USB 3 ports only (PORTSC bit 31).
const PORT_WPR: u32 = 1 << 31;
/// Warm Port Reset Change (PORTSC bit 19).
const PORT_WRC: u32 = 1 << 19;
/// Cold Attach Status (PORTSC bit 24): a device is there that the link
/// could not train to, and CCS does not show it.
pub(super) const PORT_CAS: u32 = 1 << 24;

/// The link state a failed USB 3 training ends in (PLS 6).
const LINK_INACTIVE: u32 = 6;

/// How many warm resets one device is given before its port is left
/// alone. Linux gives a port four tries of everything
/// ([`PORT_INIT_TRIES`](super::PORT_INIT_TRIES)); a warm reset is the
/// heavier thing, and a link that will not train on the second try is not
/// going to on the fourth.
pub const WARM_TRIES: u8 = 2;

/// The bound is what keeps the reset from being a loop, since the reset
/// is itself a change of the port that brings the driver back to it: no
/// more tries than Linux gives a port of everything, and at least one, or
/// nothing is ever reset.
const _: () = assert!(WARM_TRIES >= 1 && WARM_TRIES <= super::PORT_INIT_TRIES);

/// A SuperSpeed hub's port reset that resets the link itself, not the
/// device behind it (USB 3.2 §10.14.2.6, PORT_BH_PORT_RESET). Feature 4,
/// the hot reset, is what a hub port is normally given, and a port whose
/// link is Inactive refuses it: this is the same Warm Port Reset a root
/// port gets through PORTSC, asked of the hub instead.
pub const HUB_PORT_BH_RESET: u16 = 28;

/// C_BH_PORT_RESET, which a warm reset of a hub port raises in place of
/// (or as well as) C_PORT_RESET.
const HUB_CHANGE_BH_RESET: u16 = 1 << 5;

/// The link state of a SuperSpeed hub's port (`wPortStatus` bits 8:5).
///
/// Only a SuperSpeed hub's: on a USB 2 hub those bits are the port's
/// speed and its power, which is why nothing reads them without asking
/// first what kind of hub it is.
pub fn hub_link_state(status: u16) -> u16 {
    status >> 5 & 0xf
}

/// Which reset a hub's port is owed: the warm one when a SuperSpeed hub's
/// port has a link that gave up training, and the hot one otherwise.
///
/// Without this a USB 3 device behind a hub was in exactly the state a
/// root port's was: its link Inactive, the hub still reporting a device
/// on the port, and the only reset the driver knew how to ask for one the
/// port refuses. Four tries of it ([`hub_port_tries`](super::hub_port_tries))
/// and the port was left alone for good.
pub fn hub_port_reset_feature(status: u16, super_speed: bool) -> u16 {
    if super_speed && u32::from(hub_link_state(status)) == LINK_INACTIVE {
        HUB_PORT_BH_RESET
    } else {
        HUB_PORT_RESET
    }
}

/// Whether a hub port's reset is over, from its change bits: a hot reset
/// raises C_PORT_RESET, a warm one C_BH_PORT_RESET, and a hub is allowed
/// to raise both for a warm one.
pub fn hub_reset_over(change: u16, warm: bool) -> bool {
    change & HUB_CHANGE_RESET != 0 || (warm && change & HUB_CHANGE_BH_RESET != 0)
}

/// A port's link state (PLS, PORTSC bits 8:5).
pub fn link_state(sc: u32) -> u32 {
    sc >> 5 & 0xf
}

/// Why a port needs a warm reset, or `None` if it does not: its PORTSC
/// and whether it is a USB 3 port.
///
/// A USB 2 port has no warm reset at all, and a port with no power
/// cannot be reset, so neither is ever asked for one.
pub fn warm_reset_needed(sc: u32, usb3: bool) -> Option<&'static str> {
    if !usb3 || sc & PORT_PP == 0 {
        return None;
    }
    if sc & PORT_CAS != 0 {
        Some("a device is on it that its link never trained to (cold attach)")
    } else if link_state(sc) == LINK_INACTIVE {
        Some("its link gave up training and is Inactive")
    } else {
        None
    }
}

/// What a port that has just been warm reset is owed, from the PORTSC
/// read once the reset was over: the change bits to acknowledge, and
/// where its link ended up, for the log.
///
/// The changes the reset itself raised are acknowledged or they are read
/// as a device's doing for ever after -- and among them is the one that
/// says the reset is over, so leaving it would have the next look at that
/// port believe a reset it never asked for had just finished.
pub fn after_warm(sc: u32) -> (u32, String) {
    let said = if dead(sc, true) {
        super::port_say(sc)
    } else if sc & PORT_CCS != 0 {
        "its link is back up".into()
    } else {
        "its link is up and nothing is on it".into()
    };
    (sc & PORT_CHANGES, said)
}

/// Whether a port is one no device can be driven on until its link is
/// reset: [`warm_reset_needed`] with the reason dropped.
pub fn dead(sc: u32, usb3: bool) -> bool {
    warm_reset_needed(sc, usb3).is_some()
}

impl Xhci {
    /// Whether `port` is a USB 3 port, by the controller's Supported
    /// Protocol capability.
    pub(super) fn is_usb3(&self, port: u8) -> bool {
        self.usb3.get(port as usize).copied().unwrap_or(false)
    }

    /// Whether `port`'s link is in a state only a warm reset comes out of.
    ///
    /// What [`port_action`](super::port_action) is told, so that a device
    /// already driven on a port whose link dies is let go of and taken
    /// again (the warm reset is part of taking it again) instead of
    /// sitting there with a node that will never report anything.
    pub fn port_dead(&self, port: u8) -> bool {
        dead(self.portsc(port), self.is_usb3(port))
    }

    /// Reset `port`'s link if it is in a state nothing else comes out of,
    /// and say whether it was reset.
    ///
    /// `Ok(false)` is a port that did not need one, or one whose
    /// [`WARM_TRIES`] are spent: either way the caller goes on to read
    /// PORTSC and decide for itself what is there.
    pub(super) fn warm_reset(&mut self, port: u8) -> Result<bool, String> {
        let sc = self.portsc(port);
        let Some(why) = warm_reset_needed(sc, self.is_usb3(port)) else {
            // A port that is healthy now forgets what the last device on
            // it cost, so the next one gets its own tries.
            if let Some(n) = self.warm.get_mut(port as usize) {
                *n = 0;
            }
            return Ok(false);
        };
        let tries = self.warm.get(port as usize).copied().unwrap_or(WARM_TRIES);
        if tries >= WARM_TRIES {
            return Ok(false);
        }
        if let Some(n) = self.warm.get_mut(port as usize) {
            *n = tries + 1;
        }
        println!(
            "udrv-xhci: port {port}: {why}; warm resetting it ({} of {WARM_TRIES})",
            tries + 1
        );
        self.set_portsc(port, sc, PORT_WPR);
        // A warm reset ends in both changes: the reset itself (PRC) and
        // the warm reset (WRC). Either says it is over.
        wait("warm reset the port", || {
            self.portsc(port) & (PORT_PRC | PORT_WRC) != 0
        })?;
        let sc = self.portsc(port);
        let (ack, said) = after_warm(sc);
        self.set_portsc(port, sc, ack);
        println!("udrv-xhci: port {port}: {said}");
        // The same recovery a device gets after a hot reset (USB 2.0
        // §9.2.6.2, TRSTRCY) before it is addressed.
        std::thread::sleep(Duration::from_millis(10));
        Ok(true)
    }
}
