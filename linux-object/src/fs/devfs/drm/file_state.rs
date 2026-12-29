//! The per-open DRM file state (`DrmFileState`, Linux `struct drm_file`) and
//! what one `read()` on it finds (`EventRead`). Out of `drm.rs` for its size
//! ceiling; `drm.rs` re-exports both, so nothing else moved.

use super::*;

/// Per-open DRM file state (Linux `struct drm_file`).
///
/// `ATOMIC_CLIENT` and the readable event queue belong to the fd that
/// negotiated / queued them. GEM handles stay global for now (full F-M7
/// isolation is a larger change). Each `open(/dev/dri/card*)` gets a fresh
/// [`DrmFileState`] via [`super::super::drm_scheme::DrmDev::open_client`].
pub struct DrmFileState {
    atomic_client: AtomicBool,
    /// `drm_file.universal_planes`: set by `DRM_CLIENT_CAP_UNIVERSAL_PLANES`,
    /// and by `DRM_CLIENT_CAP_ATOMIC` together with `atomic_client`. Until a
    /// client sets it, `GETPLANERESOURCES` lists only overlay planes, as
    /// `drm_mode_getplane_res` does: a legacy client was written when the
    /// primary and the cursor were not planes, and would drive them as
    /// overlays.
    universal_planes: AtomicBool,
    /// `drm_file.aspect_ratio_allowed`: set by `DRM_CLIENT_CAP_ASPECT_RATIO`.
    /// Without it `GETCRTC` masks the aspect-ratio bits out of the mode.
    aspect_ratio: AtomicBool,
    /// `GETCRTC` told this file the kernel console was on a CRTC: a mode
    /// with fb 0, which Linux never reports (fbcon has an fb of its own).
    /// Only such a file may hand that config back to `SETCRTC` to give the
    /// screen to the console again; to anyone else fb 0 is ENOENT.
    saw_console_crtc: AtomicBool,
    events: Mutex<VecDeque<Vec<u8>>>,
    /// The bytes of the events in `events`, kept beside it under its lock.
    event_bytes: AtomicUsize,
    /// The vblank and sequence events still waiting for their vblank: one
    /// [`EventSlot`] each. Shared with the slots, so a slot that outlives
    /// its file (a timer job dropped late) gives back to a counter nobody
    /// reads, not to freed memory, and its drop takes no lock.
    event_jobs: Arc<AtomicUsize>,
    eventbus: Arc<Mutex<EventBus>>,
    /// The nouveau GEM handle references this open holds, one entry each:
    /// Linux's `object_idr` and `drm_prime_file_private.lookup` in one
    /// table. See [`super::file_handles`].
    pub(super) gem_handles: Mutex<Vec<super::file_handles::FileHandle>>,
    /// The syncobj references this open holds, `(handle, pid counted for)`:
    /// Linux's `syncobj_idr`. See [`super::file_syncobjs`].
    pub(super) syncobjs: Mutex<Vec<(u32, u64)>>,
    /// The node this file was opened on: what its DRM master and its auth
    /// magic are scoped to. [`NO_MINOR`] for a registry placeholder that
    /// never issues an ioctl.
    minor: u32,
    /// `drm_file.magic`: minted by the first `GET_MAGIC`, 0 until then.
    magic: AtomicU32,
    /// The address of the blocking `WAIT_VBLANK` request whose sleep the
    /// 3 s cap stopped (`DrmDev::wait_vblank_sleep_capped`), or 0. The sync
    /// arm that runs next takes it and answers EBUSY with the count there
    /// is, as `drm_wait_vblank_ioctl` does when `DRM_WAIT_ON` runs out; it
    /// used to answer 0 as if the vblank asked for had come. Tied to the
    /// request, not just the file: a query another thread of the same open
    /// makes in between is not the wait that was stopped and must not take
    /// the mark.
    vblank_wait_timed_out: AtomicUsize,
    /// The address of the blocking `WAIT_VBLANK` request whose sleep ended
    /// because the CRTC went off under it, or 0. `drm_crtc_vblank_off`
    /// wakes the waiters and `wait_event_interruptible_timeout` ends on
    /// `!vblank->enabled`: that wait answers 0 with the count there is,
    /// where a request that arrives with the CRTC already off is EINVAL --
    /// so the sync arm takes this mark BEFORE it looks at the CRTC.
    vblank_wait_cut_short: AtomicUsize,
    /// This open is a lessee's (`drm_file.master->lessor != NULL`), made by
    /// `CREATE_LEASE` with [`Self::for_lessee`]: what it may name is its
    /// lease's ([`super::lease_objects_of`]), it never takes the device's
    /// master, and it cannot lease further.
    lessee: bool,
}

impl DrmFileState {
    pub fn new() -> Arc<Self> {
        Self::for_minor(NO_MINOR)
    }

    /// `drm_open_helper`: a fresh `drm_file` on `minor`, and, as
    /// `drm_master_open` does, the device's master when no open holds it.
    pub fn for_minor(minor: u32) -> Arc<Self> {
        let file = Self::blank(minor, false);
        if minor != NO_MINOR {
            let owner = Arc::as_ptr(&file) as usize;
            master_open(minor, owner);
            if current_is_root() {
                authenticate(minor, owner);
            }
        }
        file
    }

    /// `drm_mode_create_lease_ioctl`'s `file_clone_open` +
    /// `lessee_priv->master = lessee`: a fresh `drm_file` on `minor` for a
    /// lessee, its own open and not a second descriptor of the lessor's.
    /// It is authenticated (`lessee_priv->authenticated = 1`) and never
    /// takes the device's master on open. The lease itself is recorded by
    /// [`super::lease_create`] against this open's address, and goes with
    /// its last close.
    pub fn for_lessee(minor: u32) -> Arc<Self> {
        let file = Self::blank(minor, true);
        authenticate(minor, Arc::as_ptr(&file) as usize);
        file
    }

    fn blank(minor: u32, lessee: bool) -> Arc<Self> {
        LIVE_FILES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        Arc::new(Self {
            atomic_client: AtomicBool::new(false),
            universal_planes: AtomicBool::new(false),
            aspect_ratio: AtomicBool::new(false),
            saw_console_crtc: AtomicBool::new(false),
            events: Mutex::new(VecDeque::new()),
            event_bytes: AtomicUsize::new(0),
            event_jobs: Arc::new(AtomicUsize::new(0)),
            eventbus: EventBus::new(),
            gem_handles: Mutex::new(Vec::new()),
            syncobjs: Mutex::new(Vec::new()),
            minor,
            magic: AtomicU32::new(0),
            vblank_wait_timed_out: AtomicUsize::new(0),
            vblank_wait_cut_short: AtomicUsize::new(0),
            lessee,
        })
    }

    /// Whether this open is a lessee's; see [`Self::for_lessee`].
    pub fn is_lessee(&self) -> bool {
        self.lessee
    }

    /// The node this file was opened on ([`NO_MINOR`] for a placeholder):
    /// which card's objects a handle of this file names.
    pub fn minor(&self) -> u32 {
        self.minor
    }

    /// `wait_vblank_sleep_capped` ran out of its cap on the request at `req`
    /// before the vblank it asked for came: the sync arm is to answer EBUSY.
    pub fn note_vblank_wait_timed_out(&self, req: usize) {
        self.vblank_wait_timed_out.store(req, Ordering::Release);
    }

    /// Whether the sleep for the request at `req` was the one the cap
    /// stopped. Taken once, so the same struct asked again is a fresh wait.
    pub fn take_vblank_wait_timed_out(&self, req: usize) -> bool {
        Self::take_vblank_wait_latch(&self.vblank_wait_timed_out, req)
    }

    /// `wait_vblank_sleep_capped` ended the sleep for the request at `req`
    /// because the CRTC went off under it: the sync arm is to answer 0
    /// with the count there is, not the EINVAL a CRTC that is off gets.
    pub fn note_vblank_wait_cut_short(&self, req: usize) {
        self.vblank_wait_cut_short.store(req, Ordering::Release);
    }

    /// Whether the sleep for the request at `req` was the one the CRTC
    /// going off ended. Taken once, like the cap's mark.
    pub fn take_vblank_wait_cut_short(&self, req: usize) -> bool {
        Self::take_vblank_wait_latch(&self.vblank_wait_cut_short, req)
    }

    /// A mark left for one request: only that request takes it, and once,
    /// so a query another thread of the same open makes in between is
    /// not the wait that was stopped, and the same struct asked again is
    /// a fresh wait.
    fn take_vblank_wait_latch(latch: &AtomicUsize, req: usize) -> bool {
        req != 0
            && latch
                .compare_exchange(req, 0, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
    }

    /// `drm_getmagic`: this file's magic, minted on first use and registered
    /// with its device so the master can `AUTH_MAGIC` it.
    pub fn magic(&self) -> u32 {
        let current = self.magic.load(Ordering::Acquire);
        if current != 0 {
            return current;
        }
        let mut state = DRM_STATE.lock();
        // Two GET_MAGIC on the same file can both see 0 before either stores.
        // Re-check under the lock so we mint once; the second caller must
        // return the same value Linux's `file_priv->magic` would.
        let current = self.magic.load(Ordering::Acquire);
        if current != 0 {
            return current;
        }
        let magic = state.next_magic;
        state.next_magic = state.next_magic.saturating_add(1);
        if state.next_magic == 0 {
            // 0 is libdrm's `drmIsMaster()` probe, never a minted magic.
            state.next_magic = 1;
        }
        state.magics.push((
            magic_device(self.minor),
            magic,
            self as *const DrmFileState as usize,
        ));
        self.magic.store(magic, Ordering::Release);
        magic
    }

    pub fn set_atomic_client(&self, on: bool) {
        self.atomic_client.store(on, Ordering::Relaxed);
    }

    pub fn atomic_client(&self) -> bool {
        self.atomic_client.load(Ordering::Relaxed)
    }

    pub fn set_universal_planes(&self, on: bool) {
        self.universal_planes.store(on, Ordering::Relaxed);
    }

    pub fn universal_planes(&self) -> bool {
        self.universal_planes.load(Ordering::Relaxed)
    }

    pub fn set_aspect_ratio(&self, on: bool) {
        self.aspect_ratio.store(on, Ordering::Relaxed);
    }

    pub fn aspect_ratio(&self) -> bool {
        self.aspect_ratio.load(Ordering::Relaxed)
    }

    /// Note that `GETCRTC` reported the console's config (a mode, fb 0).
    pub fn note_console_crtc(&self) {
        self.saw_console_crtc.store(true, Ordering::Relaxed);
    }

    /// Whether [`Self::note_console_crtc`] ran for this file.
    pub fn saw_console_crtc(&self) -> bool {
        self.saw_console_crtc.load(Ordering::Relaxed)
    }

    pub fn eventbus(&self) -> Arc<Mutex<EventBus>> {
        self.eventbus.clone()
    }

    pub fn has_events(&self) -> bool {
        !self.events.lock().is_empty()
    }

    /// Fill `buf` with as many whole pending DRM events as fit, like
    /// `drm_read()`.
    ///
    /// The three outcomes are distinct on purpose. Collapsing "the buffer is
    /// too small for the first event" into "nothing to read" livelocked the
    /// kernel: the caller saw EAGAIN, but the queue was NOT empty so
    /// `Event::READABLE` stayed set, so a blocking reader's wait resolved
    /// instantly, re-read, got EAGAIN again, and spun with no yield point.
    /// Linux puts the event back and returns what it has read so far (0 when
    /// nothing), and never blocks in that case.
    pub fn read_events(&self, buf: &mut [u8]) -> EventRead {
        let mut events = self.events.lock();
        let mut total = 0usize;
        while let Some(len) = events.front().map(|e| e.len()) {
            if total + len > buf.len() {
                // A buffer that cannot hold even one whole event is the
                // caller's error, not an empty queue.
                if total == 0 {
                    return EventRead::TooSmall;
                }
                break;
            }
            let ev = events.pop_front().expect("front() just returned it");
            buf[total..total + len].copy_from_slice(&ev[..len]);
            total += len;
        }
        self.event_bytes.fetch_sub(total, Ordering::Relaxed);
        if events.is_empty() {
            self.eventbus.lock().clear(Event::READABLE);
        }
        if total == 0 {
            EventRead::Empty
        } else {
            EventRead::Read(total)
        }
    }

    pub(super) fn push_event(&self, bytes: Vec<u8>) {
        let mut events = self.events.lock();
        self.event_bytes.fetch_add(bytes.len(), Ordering::Relaxed);
        events.push_back(bytes);
        self.eventbus.lock().set(Event::READABLE);
    }

    /// `drm_event_reserve_init`: room for one more event that waits for its
    /// vblank, or `None` (ENOMEM) when the events this file has not read
    /// and the ones it still waits for fill [`EVENT_SPACE`]. Without it a
    /// client that queued `WAIT_VBLANK` events far ahead, or never read
    /// its fd, grew the timer queue and its own event queue for ever.
    pub(super) fn reserve_event(&self) -> Option<EventSlot> {
        let waiting = self.event_jobs.fetch_add(1, Ordering::AcqRel) + 1;
        let unread = self.event_bytes.load(Ordering::Relaxed);
        if unread + waiting * DRM_EVENT_SIZE > EVENT_SPACE {
            self.event_jobs.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(EventSlot(self.event_jobs.clone()))
    }
}

/// `drm_file.event_space`: what one open file may hold in events not yet
/// read plus events reserved and not yet sent, as Linux starts it (4096).
pub(super) const EVENT_SPACE: usize = 4096;

/// Every event this kernel sends is a 32-byte `drm_event_vblank` or
/// `drm_event_crtc_sequence`.
pub(super) const DRM_EVENT_SIZE: usize = 32;

/// One reserved event of [`DrmFileState::reserve_event`], given back when
/// its timer job goes: sent (its bytes are then in the queue), cancelled,
/// or dropped with the file.
pub struct EventSlot(Arc<AtomicUsize>);

impl Drop for EventSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// What one `read()` on a DRM fd found. See [`DrmFileState::read_events`].
#[derive(Debug, PartialEq, Eq)]
pub enum EventRead {
    /// Nothing queued: EAGAIN, or block until one arrives.
    Empty,
    /// The buffer cannot hold even the first queued event: a read of 0
    /// bytes, as `drm_read()` answers when it has read nothing yet.
    TooSmall,
    /// This many bytes of whole events were copied.
    Read(usize),
}

/// How many [`DrmFileState`]s exist: DRM files open somewhere, or kept by
/// something that still names them. With none, no exiting process can have
/// left one behind in another, and the exit hook's search of every live
/// process for one (`file_inherit`) is skipped. That search ran on every
/// exit of every process: a chain of 5600 vfork children took 35 s to unwind
/// (stress-ng `vforkmany` hung).
pub(super) static LIVE_FILES: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

impl Drop for DrmFileState {
    fn drop(&mut self) {
        LIVE_FILES.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
        // Linux destroys pending events when the drm_file closes. Timer jobs
        // hold only a Weak to us; drain any that still name this file so a
        // later tick does not clear FLIP_EVENT_PENDING for a stranger's flip.
        cancel_pending_timers_for_file(self as *const DrmFileState);
        // And frees the property blobs the file created
        // (`drm_property_destroy_user_blobs`); they were kept for ever.
        destroy_blobs_of(self as *const DrmFileState as usize);
        // `drm_master_release` + `drm_master_put`: the leases this open
        // made are revoked, and the lease it was given goes, at the last
        // close of the open file description (every `dup` and inherited
        // copy gone), never at the exit of one process using it.
        super::lease_file_closed(self as *const DrmFileState as usize);
        // `drm_master_release`: the master goes with the file that held it,
        // and so does the magic it minted.
        if master_release(self.minor, self as *const DrmFileState as usize) {
            restore_console_after_master(self.minor);
        }
        super::super::drm_scheme::master_check::forget(self as *const DrmFileState as usize);
        // `drm_fb_release`: the framebuffers this file made lose its
        // reference, with CLOSEFB's semantics -- one a CRTC still shows stays
        // until the CRTC moves on, and its memory until the hardware does.
        let fbs = super::fb_refs::file_closed(self as *const DrmFileState as usize);
        if fbs > 0 {
            log::info!(
                "[drm] DRM file closed: dropped its reference on {} framebuffer(s)",
                fbs
            );
        }
        // `drm_syncobj_release`: the syncobjs it still holds.
        let syncobjs = self.release_syncobjs();
        if syncobjs > 0 {
            log::info!(
                "[drm] DRM file closed: gave back {} syncobj reference(s)",
                syncobjs
            );
        }
        // `drm_gem_release`: the GEM handles it still holds. Queued, closed
        // at the next DRM ioctl or process exit (see `file_handles`).
        let handles = core::mem::take(self.gem_handles.get_mut());
        super::file_handles::file_closed(self.minor, handles);
        // And its nouveau VM (`nouveau_cli`), for a driver that keeps one per
        // file. Only marked here: the teardown runs on the next ioctl.
        if self.minor != NO_MINOR {
            if let Some(driver) = driver_for_minor(self.minor) {
                driver.nouveau_file_closed(self as *const DrmFileState as usize);
            }
        }
    }
}
