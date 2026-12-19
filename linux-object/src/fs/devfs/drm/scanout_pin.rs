//! Scanout references: the framebuffer userspace registered and the one the
//! hardware is reading are two lifetimes, as in Linux.
//!
//! On Linux a framebuffer is refcounted (`drm_framebuffer_get`/`put`). The
//! file's list holds one reference (dropped by `RMFB`/`CLOSEFB`/close), and
//! every plane state that scans it out holds another, dropped only in
//! `drm_atomic_helper_cleanup_planes` -- after `wait_for_vblanks`/
//! `wait_for_flip_done` proved the hardware moved on. The GEM object under it
//! cannot be freed while either is held.
//!
//! Here a framebuffer had one reference only: its slot in `DRM_STATE`. A
//! nouveau GEM fb holds `KMS_FB_HOLDER` in `gem_mmap`, and `remove_fb`
//! dropped it the moment the slot went. Three readers were not covered:
//!
//! * a CPU/CE present in flight (`scanout_region_checked` held an `Arc` only
//!   for dumb buffers; a nouveau GEM has no `VmObject`);
//! * a driver flip in flight (`page_flip` was handed a driver fb id read under
//!   the lock, then called with the lock dropped);
//! * the display engine itself. NVC57E `hwflip_surface` returns once the
//!   methods are kicked, and the surface it names stays latched until the
//!   NEXT flip has been fetched AND a vblank has passed. nvkms flips the same
//!   way. So the buffer last flipped is read by the hardware for as long as
//!   nothing else is flipped, and the one before it until the new flip lands.
//!
//! [`ScanoutPins`] gives each of those a pin. A pinned framebuffer that
//! userspace removes (`RMFB`, `CLOSEFB`, process exit) is *retired*: it is
//! gone from `framebuffers` -- the id answers `ENOENT`, as on Linux -- but its
//! memory reference moves to the pin, and the last unpin is what drops it.
//!
//! The hardware's pins live per card ([`CardLatch`]): the framebuffer flipped
//! last (`current`) stays pinned until another one is flipped; it then
//! becomes *leaving*, and is unpinned only once [`SCANOUT_RETIRE_GRACE_US`]
//! has passed since its successor was submitted AND the driver says no flip
//! is still being fetched ([`DrmScheme::scanout_flip_pending`]). That is
//! Linux's "release the old fb after the flip completed", built from what
//! this driver can observe without waiting: no RM call, no wait for the
//! hardware, and nothing at all while `DRM_STATE` is held. Everything in
//! this file runs under that lock and is pure bookkeeping; what it gives back
//! ([`Released`]) is acted on after the lock is dropped.
//!
//! What is deliberately not done: the buffer on screen when its owner goes
//! away stays pinned until something else is flipped on that card. Nothing
//! here can turn the plane off without waiting for the hardware, and keeping
//! one buffer's memory a while longer is the safe side of that trade.

use super::*;

/// How long after the flip that replaced it a buffer may still be read by
/// the display engine. A flip's methods are fetched within
/// `SURFACEFLIP_DRAIN_TIMEOUT_US` (50 ms) or the flip is reported stuck, and
/// it latches on the first vblank after that: one frame, 42 ms at 24 Hz.
/// 100 ms covers both with slack; the pending check covers a display that
/// stopped fetching altogether.
pub const SCANOUT_RETIRE_GRACE_US: u64 = 100_000;

/// One pinned framebuffer.
#[derive(Debug)]
struct PinEntry {
    fb_id: u32,
    handle_id: u32,
    /// A dumb buffer's memory: the clone keeps it alive after `fb_backing`
    /// lets go. `None` for a nouveau GEM, whose reference is
    /// `gem_ref_owned` below.
    backing: Option<Arc<VmObject>>,
    /// Present-in-flight pins plus hardware latches (`current` and every
    /// `leaving` slot count one each).
    users: u32,
    /// The framebuffer left `framebuffers` while pinned.
    retired: bool,
    /// Retired by userspace with its `KMS_FB_HOLDER` reference still standing:
    /// the last unpin drops it. `false` when it was retired because the GEM
    /// object was already freed (nothing left to drop).
    gem_ref_owned: bool,
}

/// The display engine's view of one card.
#[derive(Debug)]
struct CardLatch {
    card: u32,
    /// The framebuffer flipped last: on screen until another one is.
    current: u32,
    /// Replaced framebuffers and when their successor was submitted (us).
    leaving: Vec<(u32, u64)>,
}

/// See the module documentation.
#[derive(Debug, Default)]
pub struct ScanoutPins {
    pins: Vec<PinEntry>,
    latched: Vec<CardLatch>,
}

/// What an unpin left to do once `DRM_STATE` is unlocked.
#[must_use = "Released::finish must run after DRM_STATE is unlocked"]
#[derive(Debug, Default)]
pub struct Released {
    gem_refs: Vec<u32>,
    backings: Vec<Arc<VmObject>>,
}

impl Released {
    fn absorb(&mut self, other: Released) {
        self.gem_refs.extend(other.gem_refs);
        self.backings.extend(other.backings);
    }

    /// The framebuffers' own references dropped now. Never with `DRM_STATE`
    /// held: the last GEM reference goes through the driver's `GEM_CLOSE`
    /// (VM_BIND drain, RM free).
    pub fn finish(self) {
        drop(self.backings);
        for handle_id in self.gem_refs {
            kernel_hal::klog_info!(
                "[drm] scanout: handle {:#x} no longer scanned out; its retired framebuffer's \
                 reference goes now",
                handle_id
            );
            fb_drop_gem_ref(handle_id);
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.gem_refs.is_empty() && self.backings.is_empty()
    }
}

impl ScanoutPins {
    /// Pin framebuffer `fb` (taken from `framebuffers` under the same lock).
    pub fn pin(&mut self, fb: &DrmFramebuffer, backing: Option<Arc<VmObject>>) {
        if let Some(e) = self.pins.iter_mut().find(|e| e.fb_id == fb.id) {
            e.users += 1;
            return;
        }
        self.pins.push(PinEntry {
            fb_id: fb.id,
            handle_id: fb.gem_handle_id,
            backing,
            users: 1,
            retired: false,
            gem_ref_owned: false,
        });
    }

    /// One pin of `fb_id` let go.
    pub fn unpin(&mut self, fb_id: u32) -> Released {
        let mut out = Released::default();
        let Some(pos) = self.pins.iter().position(|e| e.fb_id == fb_id) else {
            return out;
        };
        let e = &mut self.pins[pos];
        e.users = e.users.saturating_sub(1);
        if e.users > 0 {
            return out;
        }
        let e = self.pins.swap_remove(pos);
        if let Some(b) = e.backing {
            out.backings.push(b);
        }
        if e.retired && e.gem_ref_owned {
            out.gem_refs.push(e.handle_id);
        }
        out
    }

    /// `fb_id` is leaving `framebuffers`. `true` when it is pinned: its
    /// memory reference is the pin's now and the caller must NOT drop it.
    /// `gem_ref_standing`: the fb's `KMS_FB_HOLDER` reference still exists
    /// (false when the GEM object under it is already gone).
    pub fn retire(&mut self, fb_id: u32, gem_ref_standing: bool) -> bool {
        match self.pins.iter_mut().find(|e| e.fb_id == fb_id) {
            Some(e) if !e.retired => {
                e.retired = true;
                e.gem_ref_owned = gem_ref_standing;
                true
            }
            Some(_) => true,
            None => false,
        }
    }

    /// Whether `fb_id` is pinned (by a present or by the hardware).
    #[cfg(test)]
    pub fn is_pinned(&self, fb_id: u32) -> bool {
        self.pins.iter().any(|e| e.fb_id == fb_id)
    }

    /// A driver accepted a flip (or a modeset) of `fb_id` on `card`. The
    /// caller's pin, taken before the driver call, becomes the hardware's.
    /// The framebuffer on screen before it starts leaving at `now_us`.
    pub fn latch(&mut self, card: u32, fb_id: u32, now_us: u64) -> Released {
        let Some(l) = self.latched.iter_mut().find(|l| l.card == card) else {
            self.latched.push(CardLatch {
                card,
                current: fb_id,
                leaving: Vec::new(),
            });
            return Released::default();
        };
        if l.current == fb_id {
            // Already the hardware's: the caller's pin is one too many.
            return self.unpin(fb_id);
        }
        let old = l.current;
        l.current = fb_id;
        if old != 0 {
            l.leaving.push((old, now_us));
        }
        // Flipped back to a buffer still leaving (A -> B -> A): it is on
        // screen again, so it stops leaving, and that pin goes.
        let back = l.leaving.iter().position(|&(id, _)| id == fb_id);
        if let Some(i) = back {
            l.leaving.swap_remove(i);
            return self.unpin(fb_id);
        }
        Released::default()
    }

    /// Let go of `card`'s leaving framebuffers the hardware is done with:
    /// replaced at least [`SCANOUT_RETIRE_GRACE_US`] ago, and the driver
    /// reports no flip still being fetched (`flip_pending`, read before the
    /// lock was taken).
    pub fn reap(&mut self, card: u32, now_us: u64, flip_pending: bool) -> Released {
        let mut out = Released::default();
        if flip_pending {
            return out;
        }
        let Some(l) = self.latched.iter_mut().find(|l| l.card == card) else {
            return out;
        };
        let mut done = Vec::new();
        l.leaving.retain(|&(id, since)| {
            if now_us.saturating_sub(since) >= SCANOUT_RETIRE_GRACE_US {
                done.push(id);
                false
            } else {
                true
            }
        });
        for id in done {
            out.absorb(self.unpin(id));
        }
        out
    }

    /// The framebuffer `card`'s hardware was last given, 0 for none.
    #[cfg(test)]
    pub fn current_on(&self, card: u32) -> u32 {
        self.latched
            .iter()
            .find(|l| l.card == card)
            .map_or(0, |l| l.current)
    }
}

/// Microseconds since boot, the clock the latches are stamped with.
pub fn now_us() -> u64 {
    kernel_hal::timer::timer_now().as_micros() as u64
}

/// A pin held while the framebuffer is read with `DRM_STATE` dropped (a CPU
/// or CE present, or a driver flip being submitted). Dropping it unpins.
/// Never drop one with `DRM_STATE` held.
#[derive(Debug)]
pub struct ScanoutPin {
    fb_id: u32,
    armed: bool,
}

impl ScanoutPin {
    /// Pin `fb_id` if it is a live framebuffer, and copy it out, in one
    /// critical section: either `RMFB` ran first and there is nothing to
    /// pin, or the pin is in place before `RMFB` can look.
    pub fn take(fb_id: u32) -> Option<(DrmFramebuffer, ScanoutPin)> {
        let mut state = DRM_STATE.lock();
        let fb = *state.framebuffers.iter().find(|f| f.id == fb_id)?;
        let backing = state
            .fb_backing
            .iter()
            .find(|(id, _)| *id == fb_id)
            .map(|(_, vmo)| vmo.clone());
        state.scanout_pins.pin(&fb, backing);
        Some((fb, ScanoutPin { fb_id, armed: true }))
    }

    /// The driver now scans this framebuffer out on `card`: the pin becomes
    /// the hardware's ([`ScanoutPins::latch`]).
    pub fn latch_on(mut self, card: u32) {
        self.armed = false;
        let released = DRM_STATE
            .lock()
            .scanout_pins
            .latch(card, self.fb_id, now_us());
        released.finish();
    }

    /// The memory the pin keeps alive, for a dumb buffer (tests).
    #[cfg(test)]
    pub fn backing(&self) -> Option<Arc<VmObject>> {
        DRM_STATE
            .lock()
            .scanout_pins
            .pins
            .iter()
            .find(|e| e.fb_id == self.fb_id)
            .and_then(|e| e.backing.clone())
    }
}

impl Drop for ScanoutPin {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let released = DRM_STATE.lock().scanout_pins.unpin(self.fb_id);
        released.finish();
    }
}

/// Before a flip on `card`: unpin what that card's hardware is done with.
/// `driver` is asked whether a flip is still being fetched with no DRM lock
/// held.
pub fn reap_card(card: u32, driver: Option<&Arc<dyn DrmScheme>>) {
    let pending = driver.is_some_and(|d| d.scanout_flip_pending());
    let released = DRM_STATE.lock().scanout_pins.reap(card, now_us(), pending);
    released.finish();
}

/// Run a driver call that, when it answers `true`, leaves `card`'s hardware
/// scanning out `fb_id` (a page flip or a modeset). The framebuffer is
/// pinned across the call -- so an `RMFB` racing it cannot free the memory
/// the driver is being pointed at -- and on success the pin is the
/// hardware's. `None` when `fb_id` is not a framebuffer (any more).
pub fn flip_pinned(
    card: u32,
    fb_id: u32,
    driver: Option<&Arc<dyn DrmScheme>>,
    call: impl FnOnce(&DrmFramebuffer) -> bool,
) -> Option<bool> {
    reap_card(card, driver);
    let (fb, pin) = ScanoutPin::take(fb_id)?;
    let ok = call(&fb);
    if ok {
        pin.latch_on(card);
    }
    Some(ok)
}
