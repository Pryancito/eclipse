//! The references that keep a framebuffer object alive, as in Linux.
//!
//! A `drm_framebuffer` is refcounted. Three kinds of holder matter here:
//!
//! 1. **The file that made it** (`file_priv->fbs`). `RMFB`, `CLOSEFB` and
//!    closing the file drop it.
//! 2. **The CRTC that shows it** (`plane->state->fb`). A new framebuffer on
//!    that CRTC, or turning the CRTC off, drops it.
//! 3. **The hardware and presents in flight.** These hold the *memory*, not
//!    the object, and are [`super::scanout_pin`]'s.
//!
//! Before this, the object had one holder, its slot in `framebuffers`.
//! `CLOSEFB` removed it while the CRTC still showed it, so `GETCRTC` read
//! fb 0 and a `PAGE_FLIP` had no previous framebuffer to check against. The
//! file's close dropped nothing at all, so a process that closes
//! `/dev/dri/card*` and keeps running kept its framebuffers, and their dumb
//! buffers' `VmObject`s, until it exited.
//!
//! The model now:
//!
//! * `RMFB` removes the object and turns off the CRTC that shows it
//!   (`drm_framebuffer_remove`), as before.
//! * `CLOSEFB` and the file's close drop only the file's reference
//!   ([`close_fb`]). A framebuffer no CRTC shows goes at once. One a CRTC
//!   still shows becomes *closed*: it leaves the file's list (`RMFB`,
//!   `CLOSEFB` and `GETRESOURCES` no longer see it, as in Linux), but
//!   `GETCRTC`, `GETFB` and the flip checks still find it.
//! * When a closed framebuffer is no longer bound to any CRTC, it is removed
//!   ([`reap_closed`]) through the same retirement `RMFB` uses. Its memory
//!   then waits for the hardware if a scanout pin still holds it.

use super::*;

/// The framebuffer references a file holds, and the framebuffers kept only
/// for a CRTC. Lives in `DrmState`.
#[derive(Debug, Default)]
pub struct FbRefs {
    /// `(fb_id, file)`: the framebuffers each DRM file made, keyed by the
    /// file's address (the key `DrmFileState` already uses for its blobs and
    /// its master). A framebuffer with no entry was made by the kernel, or by
    /// a path with no file. Only process exit or the kernel removes it.
    files: Vec<(u32, usize)>,
    /// Framebuffers whose file reference is gone and that a CRTC still shows.
    closed: Vec<u32>,
    /// `(dumb handle, file)`: which file each `CREATE_DUMB` came through.
    /// Dumb handles are counted by pid in `DrmState::handles`; this is what
    /// lets a file inherited by `fork()` keep them when the creator exits.
    dumb: Vec<(u32, usize)>,
}

impl FbRefs {
    /// `fb_id` was made through `file`.
    pub fn note_file(&mut self, fb_id: u32, file: usize) {
        self.files.retain(|(id, _)| *id != fb_id);
        self.files.push((fb_id, file));
    }

    /// Whether `fb_id`'s file reference is gone (kept for a CRTC only).
    pub fn is_closed(&self, fb_id: u32) -> bool {
        self.closed.contains(&fb_id)
    }

    /// The framebuffers `file` made and still holds.
    fn of_file(&self, file: usize) -> Vec<u32> {
        self.files
            .iter()
            .filter(|(_, f)| *f == file)
            .map(|(id, _)| *id)
            .collect()
    }

    /// `fb_id` left `framebuffers`: forget every reference to it.
    pub fn forget(&mut self, fb_id: u32) {
        self.files.retain(|(id, _)| *id != fb_id);
        self.closed.retain(|id| *id != fb_id);
    }

    /// `CREATE_DUMB` of `handle` through `file`.
    pub fn note_dumb(&mut self, handle: u32, file: usize) {
        self.dumb.retain(|(h, _)| *h != handle);
        self.dumb.push((handle, file));
    }

    /// Dumb handle `handle` is gone.
    pub fn forget_dumb(&mut self, handle: u32) {
        self.dumb.retain(|(h, _)| *h != handle);
    }

    /// The dumb handles made through `file`.
    pub fn dumb_of_file(&self, file: usize) -> Vec<u32> {
        self.dumb
            .iter()
            .filter(|(_, f)| *f == file)
            .map(|(h, _)| *h)
            .collect()
    }

    /// The framebuffers made through `file` (closed ones included).
    pub fn fbs_of_file(&self, file: usize) -> Vec<u32> {
        let mut v = self.of_file(file);
        v.retain(|id| !self.closed.contains(id));
        v
    }

    #[cfg(test)]
    pub fn clear(&mut self) {
        self.files.clear();
        self.closed.clear();
        self.dumb.clear();
    }
}

/// Take framebuffer `fb_id` out of every table, under the lock, the way
/// `RMFB` does. Returns its GEM handle when its `KMS_FB_HOLDER` reference
/// must be dropped once the lock is released, and `None` when a scanout pin
/// took that reference over (or there is no such fb).
pub(super) fn take_out(state: &mut DrmState, fb_id: u32, why: FbRetired) -> Option<u32> {
    let pos = state.framebuffers.iter().position(|f| f.id == fb_id)?;
    let fb = state.framebuffers.remove(pos);
    state.fb_backing.retain(|(id, _)| *id != fb_id);
    state.fb_refs.forget(fb_id);
    note_fb_retired(state, fb_id, why);
    if state.scanout_pins.retire(fb_id, true) {
        kernel_hal::klog_info!(
            "[drm] fb={} handle={:#x}: removed while still scanned out; its memory goes \
             once the hardware is done with it",
            fb_id,
            fb.gem_handle_id
        );
        None
    } else {
        Some(fb.gem_handle_id)
    }
}

/// Whether some card's CRTC shows `fb_id`.
fn bound(state: &DrmState, fb_id: u32) -> bool {
    fb_id != 0 && state.crtc_fb.shows(fb_id)
}

/// Drop the file reference on `fb_id` (`CLOSEFB`, or the file closing).
/// Under the lock; the handles returned are dropped by the caller after it.
/// `false` when `fb_id` is not a live, unclosed framebuffer.
pub(super) fn close_fb(state: &mut DrmState, fb_id: u32, drops: &mut Vec<u32>) -> bool {
    if !state.framebuffers.iter().any(|f| f.id == fb_id) || state.fb_refs.is_closed(fb_id) {
        return false;
    }
    state.fb_refs.files.retain(|(id, _)| *id != fb_id);
    if bound(state, fb_id) {
        // The CRTC still holds it: the object stays for GETCRTC and the flip
        // checks, off the file's list.
        state.fb_refs.closed.push(fb_id);
    } else if let Some(h) = take_out(state, fb_id, FbRetired::Removed) {
        drops.push(h);
    }
    true
}

/// Remove every closed framebuffer that no CRTC shows any more. Run under
/// the lock after any change of `crtc_fb`.
pub(super) fn reap_closed(state: &mut DrmState) -> Vec<u32> {
    let gone: Vec<u32> = state
        .fb_refs
        .closed
        .iter()
        .copied()
        .filter(|&id| !bound(state, id))
        .collect();
    let mut drops = Vec::new();
    for fb_id in gone {
        if let Some(h) = take_out(state, fb_id, FbRetired::Removed) {
            drops.push(h);
        }
    }
    drops
}

/// Drop each handle's framebuffer reference. Never with `DRM_STATE` held.
pub(super) fn drop_refs(handles: Vec<u32>) {
    for h in handles {
        fb_drop_gem_ref(h);
    }
}

/// [`close_fb`] for `CLOSEFB` by `pid`. ENOENT (`false`) for an fb that is
/// not the caller's, or one already closed: it is on no file's list any more.
pub fn closefb_for(fb_id: u32, pid: u64) -> bool {
    let mut drops = Vec::new();
    let done = {
        let mut state = DRM_STATE.lock();
        let mine = state
            .framebuffers
            .iter()
            .any(|f| f.id == fb_id && owned_by(f.owner, pid));
        mine && close_fb(&mut state, fb_id, &mut drops)
    };
    drop_refs(drops);
    done
}

/// The DRM file `file` closed (`drm_fb_release`, with `CLOSEFB`'s
/// semantics): it drops its reference on every framebuffer it made. One a
/// CRTC still shows stays until the CRTC moves on, and its memory stays
/// until the hardware does. Framebuffers of other files are untouched.
pub fn file_closed(file: usize) -> usize {
    let mut drops = Vec::new();
    let n = {
        let mut state = DRM_STATE.lock();
        let mine = state.fb_refs.of_file(file);
        mine.into_iter()
            .filter(|&id| close_fb(&mut state, id, &mut drops))
            .count()
    };
    drop_refs(drops);
    n
}

/// `fb_id` was made through the DRM file `file` (`ADDFB`/`ADDFB2`).
pub fn note_fb_file(fb_id: u32, file: usize) {
    DRM_STATE.lock().fb_refs.note_file(fb_id, file);
}

/// Dumb buffer `handle` was made through the DRM file `file` (`CREATE_DUMB`).
pub fn note_dumb_file(handle: u32, file: usize) {
    DRM_STATE.lock().fb_refs.note_dumb(handle, file);
}
