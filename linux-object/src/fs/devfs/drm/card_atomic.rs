//! Atomic KMS on a card other than the panel's.
//!
//! In Linux every `drm_device` is a DRIVER_ATOMIC device with its own CRTCs,
//! planes and connectors: an atomic commit on `card1` checks `card1`'s
//! objects and changes `card1`'s state. Here [`atomic_commit`] knew ONE pipe,
//! the panel's synthetic CRTC, whatever node the commit arrived on:
//!
//! - a commit on the second card naming that card's own CRTC (what wlroots
//!   sends to light an output there) was ENOENT, "not the synthetic CRTC";
//! - a commit naming no CRTC at all, as the disable wlroots sends for an
//!   unused output does, passed and was applied to the PANEL's state: the
//!   panel's mode, ACTIVE and frame went off from a commit on another card;
//! - the CRTC, plane and connector properties read back on the second card
//!   were the panel's.
//!
//! So on a box with two GPUs labwc could not run on the atomic path, and on
//! legacy KMS wlroots does not offer linux-drm-syncobj (it needs every DRM
//! backend to be atomic). Without that protocol Xwayland cannot pass an X11
//! client's explicit sync to the compositor and copies its frames instead of
//! flipping them, one refresh of latency per present.
//!
//! A card other than the panel's gets its state here, per card, and its
//! commits go to its own driver the way the legacy `SETCRTC` and
//! `PAGE_FLIP` of that card already do ([`set_mode_on`],
//! [`present_on_checked`]). The panel's card keeps [`atomic_commit`].

use super::*;

/// One card's committed atomic state: what its CRTC, primary plane and
/// connector read back. `crtc_id` is the CRTC the state is routed to (0
/// until a commit or a legacy modeset named one).
#[derive(Clone, Copy, Default)]
struct CardState {
    card: u32,
    st: AtomicKmsState,
    crtc_id: u32,
    /// The kernel-owned blob `MODE_ID` reads back, reused across modesets.
    blob_id: u32,
}

static CARDS: Mutex<Vec<CardState>> = Mutex::new(Vec::new());

fn state_of(card: u32) -> CardState {
    CARDS
        .lock()
        .iter()
        .find(|s| s.card == card)
        .copied()
        .unwrap_or(CardState {
            card,
            ..CardState::default()
        })
}

fn store(s: CardState) {
    let mut cards = CARDS.lock();
    cards.retain(|c| c.card != s.card);
    cards.push(s);
}

/// Whether node `minor` keeps its atomic state here: its card is not the
/// panel's.
pub fn own_atomic_pipe(minor: u32) -> bool {
    card_of_minor(minor) != PANEL_CARD
}

/// `(atomic state, CRTC fb, CRTC id)` as node `minor` reads them back: the
/// card's own for a card other than the panel's, the panel's otherwise (its
/// CRTC is the synthetic one).
pub fn atomic_snapshot_on(minor: u32) -> (AtomicKmsState, u32, u32) {
    let card = card_of_minor(minor);
    if card == PANEL_CARD {
        let (st, fb) = atomic_snapshot();
        return (st, fb, SYNTH_CRTC_ID);
    }
    let s = state_of(card);
    let crtc = if s.crtc_id != 0 {
        s.crtc_id
    } else {
        topology::resources_for_node(minor)
            .0
            .first()
            .copied()
            .unwrap_or(0)
    };
    (s.st, crtc_fb_on(card), crtc)
}

/// Put `mode` (or no mode) in the card's kernel-owned `MODE_ID` blob.
fn set_mode_blob(s: &mut CardState, mode: Option<&[u8]>) {
    let Some(data) = mode else {
        s.st.mode_blob_id = 0;
        return;
    };
    let mut state = DRM_STATE.lock();
    if let Some(b) = state
        .blobs
        .iter_mut()
        .find(|b| b.id == s.blob_id && s.blob_id != 0)
    {
        b.data = data.to_vec();
    } else {
        let id = state.next_object_id;
        state.next_object_id += 1;
        state.blobs.push(DrmBlob {
            id,
            user_created: false,
            owner: 0,
            data: data.to_vec(),
            _charge: crate::kmem::Charge::none(),
        });
        s.blob_id = id;
    }
    s.st.mode_blob_id = s.blob_id;
}

/// A legacy `SETCRTC` on such a card, as `__drm_atomic_helper_set_config`
/// commits it: one state for both uAPIs, so an atomic client started after
/// a legacy one reads the mode, ACTIVE and the plane back.
pub fn note_legacy_config(card: u32, mode: Option<[u8; 68]>) {
    if card == PANEL_CARD {
        return;
    }
    let mut s = state_of(card);
    match mode {
        Some(m) => {
            let info = &m[..];
            let w = u16::from_ne_bytes([info[4], info[5]]) as u32;
            let h = u16::from_ne_bytes([info[14], info[15]]) as u32;
            set_mode_blob(&mut s, Some(info));
            s.st.active = true;
            (s.st.crtc_x, s.st.crtc_y, s.st.crtc_w, s.st.crtc_h) = (0, 0, w, h);
            (s.st.src_x, s.st.src_y, s.st.src_w, s.st.src_h) = (0, 0, w << 16, h << 16);
        }
        None => {
            set_mode_blob(&mut s, None);
            s.st.active = false;
        }
    }
    store(s);
}

fn reject(test_only: bool, why: &str, e: AtomicError) -> AtomicError {
    log::error!(
        "[drm] ATOMIC reject (card, test_only={}): {} -> {:?}",
        test_only,
        why,
        e
    );
    e
}

/// [`atomic_commit`] for a commit that arrived on node `minor`: the panel's
/// card commits as before, any other card here, against its own objects and
/// state.
#[allow(clippy::too_many_arguments)]
pub fn atomic_commit_on(
    minor: u32,
    upd: &AtomicUpdate,
    test_only: bool,
    allow_modeset: bool,
    want_event: bool,
    user_data: u64,
    file: &Arc<DrmFileState>,
    out_fence: Option<u32>,
) -> Result<(), AtomicError> {
    let card = card_of_minor(minor);
    if card == PANEL_CARD {
        return atomic_commit(
            upd,
            test_only,
            allow_modeset,
            want_event,
            user_data,
            file,
            out_fence,
        );
    }
    let cur = state_of(card);
    let cur_fb = crtc_fb_on(card);
    let completion = want_event || out_fence.is_some();

    // --- Check phase (no state touched) ---
    // A CRTC reference names one of THIS card's CRTCs (`drm_crtc_find` in
    // the device of the fd), or 0.
    let mut named_crtc = 0;
    for r in [upd.plane_crtc_id, upd.connector_crtc_id].iter().flatten() {
        if *r == 0 {
            continue;
        }
        // The synthetic CRTC answers on every node, but it is the panel's.
        if *r == SYNTH_CRTC_ID || get_crtc_on(minor, *r).is_none() {
            return Err(reject(
                test_only,
                &format!("CRTC {:#x} is not this card's", r),
                AtomicError::NotFound,
            ));
        }
        named_crtc = *r;
    }

    let mut mode_change = false;
    let mut new_mode: Option<Option<Vec<u8>>> = None;
    let mut modeset = None;
    if let Some(blob_id) = upd.mode_blob {
        if blob_id == 0 {
            mode_change = cur.st.mode_blob_id != 0;
            new_mode = Some(None);
        } else {
            let Some(data) = get_blob(blob_id) else {
                return Err(reject(
                    test_only,
                    &format!("MODE_ID blob {:#x} not found", blob_id),
                    AtomicError::NotFound,
                ));
            };
            if data.len() != 68 {
                return Err(reject(
                    test_only,
                    &format!("MODE_ID blob is {} bytes, not 68", data.len()),
                    AtomicError::Invalid,
                ));
            }
            mode_change = get_blob(cur.st.mode_blob_id)
                .filter(|_| cur.st.mode_blob_id != 0)
                .is_none_or(|old| !modeinfo_timings_equal(&old, &data));
            let w = u16::from_ne_bytes([data[4], data[5]]) as u32;
            let h = u16::from_ne_bytes([data[14], data[15]]) as u32;
            let hz = u32::from_ne_bytes([data[24], data[25], data[26], data[27]]);
            if mode_change && allow_modeset {
                modeset = Some((w, h, hz));
            }
            new_mode = Some(Some(data));
        }
    }

    let new_fb = upd.plane_fb_id.unwrap_or(cur_fb);
    // Only whether a CRTC is named matters below, and a legacy modeset
    // routed one without naming it: 1 stands for "some CRTC".
    let cur_plane_crtc = if cur_fb != 0 { 1 } else { 0 };
    let new_plane_crtc = upd.plane_crtc_id.unwrap_or(cur_plane_crtc);
    if new_plane_crtc != 0 && new_fb == 0 {
        return Err(reject(
            test_only,
            "plane CRTC set but no FB",
            AtomicError::Invalid,
        ));
    }
    if new_fb != 0 && new_plane_crtc == 0 {
        return Err(reject(
            test_only,
            &format!("plane FB {:#x} set but no CRTC", new_fb),
            AtomicError::Invalid,
        ));
    }
    if new_plane_crtc != 0 {
        let Some(fb) = get_fb(new_fb) else {
            return Err(reject(
                test_only,
                &format!("plane FB {:#x} not found", new_fb),
                AtomicError::NotFound,
            ));
        };
        let crtc_rect = (
            upd.crtc_x.unwrap_or(cur.st.crtc_x),
            upd.crtc_y.unwrap_or(cur.st.crtc_y),
            upd.crtc_w.unwrap_or(cur.st.crtc_w),
            upd.crtc_h.unwrap_or(cur.st.crtc_h),
        );
        if !crtc_coords_in_range(crtc_rect) {
            return Err(reject(
                test_only,
                "CRTC rect overflows int",
                AtomicError::Range,
            ));
        }
        let src = (
            upd.src_x.unwrap_or(cur.st.src_x),
            upd.src_y.unwrap_or(cur.st.src_y),
            upd.src_w.unwrap_or(cur.st.src_w),
            upd.src_h.unwrap_or(cur.st.src_h),
        );
        if !src_coords_fit(fb.width, fb.height, src) {
            return Err(reject(
                test_only,
                &format!("source rect outside FB {:#x}", new_fb),
                AtomicError::NoSpace,
            ));
        }
        if let Some(blob_id) = upd.damage_clips {
            if blob_id != 0
                && !get_blob(blob_id).is_some_and(|d| damage_clips_valid(&d, fb.width, fb.height))
            {
                return Err(reject(
                    test_only,
                    &format!("FB_DAMAGE_CLIPS blob {:#x} holds an invalid clip", blob_id),
                    AtomicError::Invalid,
                ));
            }
        }
    }

    let ends_with_mode = match upd.mode_blob {
        Some(b) => b != 0,
        None => cur.st.mode_blob_id != 0,
    };
    let ends_active = upd.active.unwrap_or(cur.st.active);
    if ends_active && !ends_with_mode {
        return Err(reject(
            test_only,
            "active without enabled",
            AtomicError::Invalid,
        ));
    }
    let cur_conn_crtc = if cur.st.mode_blob_id != 0 { 1 } else { 0 };
    let new_conn_crtc = upd.connector_crtc_id.unwrap_or(cur_conn_crtc);
    if ends_with_mode != (new_conn_crtc != 0) {
        return Err(reject(
            test_only,
            "enabled/connectors mismatch",
            AtomicError::Invalid,
        ));
    }
    let active_change = upd.active.is_some_and(|a| a != cur.st.active);
    if completion && !ends_active && !cur.st.active {
        return Err(reject(
            test_only,
            "PAGE_FLIP_EVENT or OUT_FENCE_PTR on a CRTC that is off",
            AtomicError::Invalid,
        ));
    }
    if (mode_change || active_change) && !allow_modeset {
        return Err(reject(
            test_only,
            &format!(
                "mode/active change needs ALLOW_MODESET (mode_change={} active_change={})",
                mode_change, active_change
            ),
            AtomicError::Invalid,
        ));
    }
    // The card's own driver says whether it can set the mode: a test, so
    // TEST_ONLY and the real commit are refused alike.
    if let Some((w, h, hz)) = modeset {
        if let Err(ModeRefused::Driver(why)) = test_mode_on(minor, w, h, hz, new_fb) {
            return Err(reject(
                test_only,
                &format!("mode {}x{}@{}: {}", w, h, hz, why),
                AtomicError::Invalid,
            ));
        }
    }
    if test_only {
        return Ok(());
    }

    // --- Commit phase ---
    let crtc_id = if named_crtc != 0 {
        named_crtc
    } else {
        cur.crtc_id
    };
    if completion && !settle_outstanding_flip_on(crtc_id) {
        return Err(AtomicError::Busy);
    }
    let old_mode = get_blob(cur.st.mode_blob_id).filter(|_| cur.st.mode_blob_id != 0);
    if let Some((w, h, hz)) = modeset {
        if let Err(ModeRefused::Driver(why)) = set_mode_on(minor, w, h, hz, new_fb) {
            log::error!(
                "[drm] ATOMIC card modeset {}x{}@{} failed: {}",
                w,
                h,
                hz,
                why
            );
            return Err(AtomicError::Device);
        }
    }
    let mut next = cur;
    next.crtc_id = crtc_id;
    next.st.active = ends_active;
    let a = &mut next.st;
    a.crtc_x = upd.crtc_x.unwrap_or(a.crtc_x);
    a.crtc_y = upd.crtc_y.unwrap_or(a.crtc_y);
    a.crtc_w = upd.crtc_w.unwrap_or(a.crtc_w);
    a.crtc_h = upd.crtc_h.unwrap_or(a.crtc_h);
    a.src_x = upd.src_x.unwrap_or(a.src_x);
    a.src_y = upd.src_y.unwrap_or(a.src_y);
    a.src_w = upd.src_w.unwrap_or(a.src_w);
    a.src_h = upd.src_h.unwrap_or(a.src_h);

    // The frame: a new fb on an active CRTC is flipped to; an active CRTC
    // coming back on shows the fb its plane holds; a plane turned off or a
    // CRTC that ends inactive keeps no frame on the card.
    let shown = if !ends_active || new_fb == 0 {
        set_crtc_fb_on(card, if ends_active { 0 } else { new_fb });
        Ok(())
    } else if upd.plane_fb_id.is_some() || active_change || modeset.is_some() {
        present_on_checked(minor, new_fb, crtc_id, None)
    } else {
        Ok(())
    };
    if let Err(e) = shown {
        if !e.flip_still_completes() {
            // Nothing of the commit stands: the state stays as it was, and
            // the monitors go back to the mode they had.
            if let (Some(_), Some(old)) = (modeset, old_mode.as_ref()) {
                let w = u16::from_ne_bytes([old[4], old[5]]) as u32;
                let h = u16::from_ne_bytes([old[14], old[15]]) as u32;
                let hz = u32::from_ne_bytes([old[24], old[25], old[26], old[27]]);
                let _ = set_mode_on(minor, w, h, hz, cur_fb);
            }
            log::error!("[drm] ATOMIC card present of fb {} failed: {:?}", new_fb, e);
            return Err(AtomicError::Device);
        }
    }
    // The blob is reused across modesets, so it takes the new mode only
    // once the commit stands.
    if let Some(m) = &new_mode {
        set_mode_blob(&mut next, m.as_deref());
    }
    store(next);
    // Once per boot: the line that says a compositor runs atomic on a card
    // other than the panel's (so it can offer linux-drm-syncobj).
    static FIRST_LOGGED: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);
    if !FIRST_LOGGED.swap(true, Ordering::Relaxed) {
        kernel_hal::klog_info!(
            "[drm] card{}: primer commit atomico en su propia CRTC {:#x} (pid {})",
            card,
            crtc_id,
            current_pid()
        );
    }
    // GETCRTC and the DPMS readback of this card agree with the commit.
    if let Some(m) = &new_mode {
        let mode = m.as_ref().and_then(|d| <[u8; 68]>::try_from(&d[..]).ok());
        card_pipe::note_card_crtc_mode_only(card, mode);
    }
    if upd.active.is_some() {
        connector_commit_dpms_on(minor, ends_active);
    }
    if completion {
        schedule_flip_completion(crtc_id, user_data, file, want_event, out_fence);
    }
    Ok(())
}

/// Forget every card's atomic state: a test's node table goes with it.
#[cfg(test)]
pub fn clear_card_atomic() {
    CARDS.lock().clear();
}
