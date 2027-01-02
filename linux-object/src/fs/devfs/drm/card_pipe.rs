//! Pipe state of a card other than the panel's: its connector DPMS and the
//! mode its CRTC was set to.
//!
//! **DPMS.**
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

/// What a card other than the panel's last had set on its CRTC by
/// `SETCRTC`: `Some(mode)` (the `drm_mode_modeinfo` as the client gave it)
/// or `None` when it was turned off. Cards no client set are not here.
///
/// **Mode.** `GETCRTC`, and the encoder `GETCONNECTOR` names, read
/// `crtc_state->enable` and `crtc_state->mode` of the CRTC asked about. They
/// read the panel's for every node, so `card1`'s CRTC, just set by a client,
/// came back with no fb and no mode once the panel's compositor had turned
/// the panel off, and with the panel's mode instead of its own otherwise.
static CARD_MODES: Mutex<Vec<(u32, Option<[u8; 68]>)>> = Mutex::new(Vec::new());

/// `SETCRTC` on node `minor` left its CRTC with `mode` (`None`: off). The
/// panel's card has its own state and is not recorded here.
pub fn note_card_crtc_mode(minor: u32, mode: Option<[u8; 68]>) {
    let card = card_of_minor(minor);
    if card == PANEL_CARD {
        return;
    }
    // One state for both uAPIs: what an atomic client reads back too.
    card_atomic::note_legacy_config(card, mode);
    note_card_crtc_mode_only(card, mode);
}

/// [`note_card_crtc_mode`] for `card` without touching its atomic state:
/// an atomic commit on the card has written that itself.
pub(super) fn note_card_crtc_mode_only(card: u32, mode: Option<[u8; 68]>) {
    let mut modes = CARD_MODES.lock();
    modes.retain(|&(c, _)| c != card);
    modes.push((card, mode));
}

/// The mode a client set on node `minor`'s CRTC: `Some(None)` when it
/// turned it off, `None` for the panel's card and for a card no client set
/// (both read the panel's state, as before).
pub fn card_crtc_mode(minor: u32) -> Option<Option<[u8; 68]>> {
    let card = card_of_minor(minor);
    if card == PANEL_CARD {
        return None;
    }
    let modes = CARD_MODES.lock();
    modes.iter().find(|&&(c, _)| c == card).map(|&(_, m)| m)
}

/// Whether node `minor`'s CRTC has a mode (`crtc_state->enable`).
pub fn crtc_enabled_on(minor: u32) -> bool {
    card_crtc_mode(minor).map_or_else(crtc_enabled, |m| m.is_some())
}

/// Forget every card's state: a test's node table goes with it.
#[cfg(test)]
pub fn clear_card_pipes() {
    CARDS_OFF.lock().clear();
    CARD_MODES.lock().clear();
    card_atomic::clear_card_atomic();
}
