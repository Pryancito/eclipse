//! Connector DPMS routed to the card the connector belongs to.
//!
//! In Linux each `drm_device` has its own CRTCs, and `DPMS` on a connector
//! (`drm_atomic_connector_commit_dpms`) switches the CRTC that connector is
//! routed to, on that device only. Here the pipe state behind DPMS (the
//! blank, `ACTIVE`) is the panel's alone, and `SETPROPERTY DPMS = Off` on
//! ANY node blanked it: a compositor turning off the monitor of the second
//! card turned off the first card's desktop instead, and the DPMS it read
//! back on its own connector was whatever the panel was doing.
//!
//! The panel's card keeps the path it had. Another card has no blank of its
//! own to drive yet, so its DPMS level is only remembered, per card, for the
//! readback and for the vblank queries that a pipe that is off refuses.

use super::*;

/// Cards other than the panel's whose connector DPMS is not On.
static CARDS_OFF: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// `DPMS` written on a connector of node `minor`: on = `DRM_MODE_DPMS_ON`.
pub fn connector_commit_dpms_on(minor: u32, on: bool) {
    let card = card_of_minor(minor);
    if card == PANEL_CARD {
        connector_commit_dpms(on);
        return;
    }
    let mut off = CARDS_OFF.lock();
    off.retain(|&c| c != card);
    if !on {
        off.push(card);
    }
}

/// Whether the pipe of node `minor` is off by DPMS: the panel's blank on
/// the panel's card, the remembered level on any other.
pub fn crtc_blanked_on(minor: u32) -> bool {
    let card = card_of_minor(minor);
    if card == PANEL_CARD {
        return crtc_blanked();
    }
    CARDS_OFF.lock().contains(&card)
}

#[cfg(test)]
pub fn card_dpms_reset_for_test() {
    CARDS_OFF.lock().clear();
}
