use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
// use core::task::{RawWaker, RawWakerVTable};
use woke::Woke;

#[derive(Debug)]
pub struct AtomicU64SC(AtomicU64);
pub const WAKER_PAGE_SIZE: usize = 64;

impl AtomicU64SC {
    #[inline(always)]
    #[allow(unused)]
    pub fn new(val: u64) -> Self {
        AtomicU64SC(AtomicU64::new(val))
    }

    #[inline(always)]
    #[allow(unused)]
    pub fn fetch_or(&self, val: u64) {
        self.0.fetch_or(val, Ordering::SeqCst);
    }

    #[inline(always)]
    #[allow(unused)]
    pub fn fetch_and(&self, val: u64) {
        self.0.fetch_and(val, Ordering::SeqCst);
    }

    /// `fetch_and`, but handing back what was there. The plain one above
    /// throws the previous value away, and taking a masked set of bits *out*
    /// of a lane means knowing which of them were actually set.
    #[inline(always)]
    #[allow(unused)]
    pub fn fetch_and_prev(&self, val: u64) -> u64 {
        self.0.fetch_and(val, Ordering::SeqCst)
    }

    #[inline(always)]
    #[allow(unused)]
    pub fn fetch_add(&self, val: u64) -> u64 {
        self.0.fetch_add(val, Ordering::SeqCst)
    }

    #[inline(always)]
    #[allow(unused)]
    pub fn fetch_sub(&self, val: u64) -> u64 {
        self.0.fetch_sub(val, Ordering::SeqCst)
    }

    #[inline(always)]
    #[allow(unused)]
    pub fn load(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }

    #[inline(always)]
    #[allow(unused)]
    pub fn swap(&self, val: u64) -> u64 {
        self.0.swap(val, Ordering::SeqCst)
    }

    #[inline(always)]
    #[allow(unused)]
    pub fn as_mut_ptr(&mut self) -> *mut u64 {
        // `AtomicU64::as_mut_ptr` ya no existe en Rust moderno; usamos `as_ptr`.
        self.0.as_ptr()
    }
}

/// A page is used by the scheduler to hold the current status of 64 different futures in the
/// scheduler. So we use 64bit integers where the ith bit represents the ith future. Pages are
/// arranged by the scheduler in a `pages` vector of pages which grows as needed allocating space
/// for 64 more futures at a time.
#[derive(Debug)]
#[repr(align(64))]
pub struct WakerPage {
    /// Futures notified by an external wake — highest priority runnable lane.
    notified: AtomicU64SC,
    /// Voluntary yields (`YieldFuture` self-wake). Lower priority than [`notified`]:
    /// a CPU-bound hog that yields for wake-up preemption must not race an
    /// externally woken task for the next poll slot, or the woken task waits a
    /// full timeslice again (the interactivity failure `eclipse-bench` sees as
    /// `sleep 1ms late, load` jumping from ~µs to tens of ms).
    yielded: AtomicU64SC,
    // completed: AtomicU64SC,
    dropped: AtomicU64SC,
    borrowed: AtomicU64SC,
    /// Which of these 64 slots hold a task that carries a CPU affinity mask.
    ///
    /// This lane is not scheduler state: nothing is published or consumed
    /// through it and no wake reads it. It exists so that the two scans that
    /// have to ask "may *this* CPU run that task" can answer for most slots
    /// without touching the task at all. A task with no mask is allowed on
    /// every CPU unconditionally (`Task::allowed_on` returns `true` for
    /// `None`), which is the fact
    /// [`FutureCollection::affine`](crate::task_collection::FutureCollection::affine)
    /// already exploits for a whole queue; this is the same fact per slot.
    ///
    /// The difference that makes it worth a lane: `affine` counts tasks *with
    /// a mask*, not tasks pinned away from the asker, so one
    /// `sched_setaffinity` anywhere on a CPU's queue switched both scans to
    /// their per-bit form for every task on it -- a `PinSlab` lookup and an
    /// `allowed_on` per runnable bit, on the way into `hlt` and on every
    /// victim of every idle steal pass. Measured at a thousand runnable
    /// tasks: 10 ns -> 3.3 us for the pre-halt recheck and 30 ns -> 3.7 us
    /// for a thief's probe. With this lane the scans popcount
    /// `runnable & !affine` and walk only the remainder.
    ///
    /// The invariant is that a slot's bit is set exactly while its current
    /// occupant carries a mask, and it is kept by the two calls that bracket
    /// a slot's life: [`initialize`](Self::initialize) clears it as it hands
    /// the slot out (so a reused slot never inherits the last occupant's
    /// answer) and [`mark_affine`](Self::mark_affine) sets it for the one
    /// insert that needs it. `Task::affinity` is an `Option` fixed when the
    /// task is built -- `sched_setaffinity` changes the mask *inside* it, not
    /// whether there is one -- so nothing can change a slot's answer while it
    /// is occupied.
    affine: AtomicU64SC,
    /// When an external wake was published for each slot, for the wake-to-run
    /// latency probe: the clock at publish time packed with the publishing
    /// CPU (see [`crate::runtime::pack_wake_stamp`]), or `0` for "nothing to
    /// measure here".
    ///
    /// Why a slot needs its own word. The question the probe exists to answer
    /// is how long a task that became runnable waited before anybody polled
    /// it, and the two ends of that interval are in different modules on
    /// (usually) different CPUs: the publish is [`WakerRef::wake_by_ref`] and
    /// the service is `TaskCollection::schedule` claiming the bit. Nothing
    /// else is carried between them -- the lanes are bitmaps, and the `Task`
    /// is not in hand at publish time -- so the timestamp travels in the one
    /// place both ends can name, which is the slot.
    ///
    /// Only the FIRST wake of a run is stamped ([`stamp_wake`] stores into a
    /// zero word only): a burst of wakes for one slot is one wait, and
    /// overwriting would report the last wake's age instead of the first's,
    /// which is the age the waiter actually experienced. Sampling keeps the
    /// cost off most wakes -- an external wake is ~15 ns and a clock read is
    /// ~10 -- so the decision not to stamp is taken by the caller, before the
    /// clock is read at all.
    ///
    /// [`stamp_wake`]: Self::stamp_wake
    wake_stamp: [AtomicU64; WAKER_PAGE_SIZE],
    /// Logical CPU whose [`TaskCollection`](crate::task_collection::TaskCollection)
    /// owns this page. A cross-CPU wake targets this CPU's run queue; if it is
    /// halted, `wake_by_ref` sends it a reschedule IPI so the wake is honoured
    /// immediately instead of at the next periodic tick (up to 4 ms away).
    pub(crate) owner_cpu: u8,
}

/// Test-only: make the next `reclaim_notified`/`reclaim_yielded` on any page
/// report that the bit was already gone.
///
/// Both reclaims report 0 when the lane bit is no longer theirs to take: a
/// peer claimed it, or the slot was retired, between the lane read that chose
/// the slot and the claim itself. `TaskCollection::schedule` makes both of
/// those calls under the collection lock, but `notify`, `mark_dropped` and a
/// peer's own claim all write the lanes *without* it, so there is a real
/// window and no instant a single-threaded test can wedge itself into. This
/// is the page telling the one truth it would tell in that race, which leaves
/// `schedule`'s reaction to it as the thing under test rather than a replica
/// of it.
///
/// It is a one-shot and disarms itself on the next reclaim, so nothing has to
/// be put back. In a build that is not the test build `reclaim_stolen` is
/// `false` and the branch folds away.
#[cfg(test)]
pub(crate) fn steal_next_reclaim() {
    STEAL_NEXT_RECLAIM.with(|f| f.set(true));
}

// Por HILO, y no un `static` del proceso: `cargo test` corre las suites en
// paralelo, y esta bandera la arma un test y la consume la primera llamada a
// `reclaim_*` que pase por aqui, sea del test que la armo o no. Como `static`
// compartido el que la armaba podia verla consumida por otra suite -- y la
// otra suite veia un reclamo robado que nadie le habia pedido. Los dos usos
// del arbol arman y consumen en el mismo hilo.
#[cfg(test)]
std::thread_local! {
    static STEAL_NEXT_RECLAIM: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

// Una sola funcion con el cuerpo bajo `cfg` y no dos funciones: dos cuerpos
// `#[cfg]` son dos juegos de lineas de los que la cobertura solo puede
// ejecutar uno, y el del build que no es de test no lo alcanza nada publico
// (`mod waker_page` es privado). Asi la unica linea que no se puede cubrir es
// el `false`. En ese build sigue doblandose la rama entera.
#[inline(always)]
fn reclaim_stolen() -> bool {
    #[cfg(test)]
    return STEAL_NEXT_RECLAIM.with(|f| f.replace(false));
    #[cfg(not(test))]
    false
}

impl WakerPage {
    pub fn new_inner(owner_cpu: u8) -> Self {
        WakerPage {
            notified: AtomicU64SC::new(0),
            yielded: AtomicU64SC::new(0),
            // completed: AtomicU64SC::new(0),
            dropped: AtomicU64SC::new(0),
            borrowed: AtomicU64SC::new(0),
            affine: AtomicU64SC::new(0),
            wake_stamp: [const { AtomicU64::new(0) }; WAKER_PAGE_SIZE],
            owner_cpu,
        }
    }

    pub fn new(owner_cpu: u8) -> Arc<Self> {
        Arc::new(WakerPage::new_inner(owner_cpu))
    }

    /// Hand slot `idx` out: published as runnable, and every other lane
    /// cleared so the new occupant inherits nothing from the last one.
    ///
    /// `affine` is cleared here rather than only in [`clear`](Self::clear)
    /// deliberately. Clearing it on retirement alone would be enough today --
    /// `FutureCollection::remove` is the only caller of `PinSlab::remove` and
    /// it retires the slot first -- but that makes a scan's correctness rest
    /// on the slab's reuse discipline, one call away in another module. The
    /// extra `lock`-prefixed instruction costs ~4 ns on a ~234 ns spawn and
    /// buys an invariant that holds whatever the slab does.
    pub fn initialize(&self, idx: usize) {
        debug_assert!(idx < 64);
        self.notified.fetch_or(1 << idx);
        self.yielded.fetch_and(!(1 << idx));
        // self.completed.fetch_and(!(1 << idx));
        self.dropped.fetch_and(!(1 << idx));
        self.borrowed.fetch_and(!(1 << idx));
        self.affine.fetch_and(!(1 << idx));
        // Same reasoning as `affine` above: a reused slot must inherit nothing
        // from its last occupant. A stale stamp here would be reported as one
        // enormous wake latency belonging to a task that no longer exists.
        self.wake_stamp[idx].store(0, Ordering::Relaxed);
    }

    /// Record that the task now in slot `idx` carries an affinity mask.
    ///
    /// Called by `FutureCollection::insert` right after
    /// [`initialize`](Self::initialize), for the one task in a thousand that
    /// has one. See the [`affine`](Self::affine) lane.
    pub fn mark_affine(&self, idx: usize) {
        debug_assert!(idx < 64);
        self.affine.fetch_or(1 << idx);
    }

    /// The slots on this page whose task carries an affinity mask.
    ///
    /// Everything *not* in this set and runnable is work for whoever owns the
    /// page, with no question to ask and no task to fetch.
    #[inline]
    pub fn affine_bits(&self) -> u64 {
        self.affine.load()
    }

    /// Stamp slot `idx` with `packed` for the wake-to-run latency probe, but
    /// only if it is not already stamped.
    ///
    /// "Only if" is the whole contract: see the [`wake_stamp`] lane. `packed`
    /// must be non-zero, which [`crate::runtime::pack_wake_stamp`] guarantees,
    /// or the stamp would read as "no measurement" and the slot would be
    /// stamped again by the next wake of the same run.
    ///
    /// [`wake_stamp`]: Self::wake_stamp
    #[inline]
    pub(crate) fn stamp_wake(&self, idx: usize, packed: u64) {
        debug_assert!(idx < WAKER_PAGE_SIZE);
        debug_assert_ne!(packed, 0, "a zero stamp reads as no measurement");
        let _ =
            self.wake_stamp[idx].compare_exchange(0, packed, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// Take slot `idx`'s wake stamp, leaving it unstamped. `0` when there was
    /// nothing to measure.
    #[inline]
    pub(crate) fn take_wake_stamp(&self, idx: usize) -> u64 {
        debug_assert!(idx < WAKER_PAGE_SIZE);
        self.wake_stamp[idx].swap(0, Ordering::Relaxed)
    }

    pub fn mark_dropped(&self, idx: usize) {
        debug_assert!(idx < 64);
        self.dropped.fetch_or(1 << idx);
    }

    // pub fn mark_complete(&self, idx: usize) {
    //     debug_assert!(idx < 64);
    //     self.completed.fetch_or(1 << idx);
    // }

    pub fn notify(&self, offset: usize) {
        debug_assert!(offset < 64);
        self.notified.fetch_or(1 << offset);
        // An external wake promotes out of the voluntary-yield lane.
        self.yielded.fetch_and(!(1 << offset));
    }

    /// Park a self-wake from `YieldFuture` behind every urgent notify.
    ///
    /// Unlike [`notify`], this does not raise wake-up preemption: the task is
    /// already on the CPU and is voluntarily giving it up.
    pub fn mark_yielded(&self, offset: usize) {
        debug_assert!(offset < 64);
        self.yielded.fetch_or(1 << offset);
    }

    pub fn mark_borrowed(&self, offset: usize, borrowed: bool) {
        debug_assert!(offset < 64);
        if borrowed {
            self.borrowed.fetch_or(1 << offset);
        } else {
            self.borrowed.fetch_and(!(1 << offset));
        }
    }

    /// Whether the task at `offset` is currently checked out to an executor.
    ///
    /// A wake for a borrowed task is *deferred* by `take_notified` until the
    /// in-flight poll releases the borrow, so it must not raise a reschedule
    /// request — the task already owns a CPU. This also filters the
    /// self-wake that `YieldFuture` performs (`wake_by_ref` from inside its own
    /// poll), which would otherwise request a preemption on every yield.
    #[inline]
    pub fn is_borrowed(&self, offset: usize) -> bool {
        debug_assert!(offset < 64);
        self.borrowed.load() & (1 << offset) != 0
    }

    // pub fn mark_completed(&self, offset: usize) {
    //     debug_assert!(offset < 64);
    //     self.completed.fetch_or(1 << offset);
    // }

    /// Return urgent (externally woken) futures ready to poll. Does **not**
    /// promote voluntary yields — see [`take_yielded`].
    pub fn take_notified(&self) -> u64 {
        // Unset all ready bits, since spurious notifications for completed futures would lead
        // us to poll them after completion.
        let raw = self.notified.swap(0);
        let dropped = self.dropped.load();
        let borrowed = self.borrowed.load();
        // A wake that races with an in-flight poll (bit borrowed by an executor,
        // possibly on another CPU via work stealing) must not be discarded with
        // the swap above: re-publish it so the task is polled again once the
        // borrow is released. Discarding it left the task asleep forever.
        let deferred = raw & borrowed & !dropped;
        if deferred != 0 {
            self.notified.fetch_or(deferred);
        }
        raw & !dropped & !borrowed
    }

    /// Drain the voluntary lane. Collection scheduling instead claims one bit
    /// at a time, preferring urgent work with a bounded voluntary-service quota.
    pub fn take_yielded(&self) -> u64 {
        let raw = self.yielded.swap(0);
        let dropped = self.dropped.load();
        let borrowed = self.borrowed.load();
        let deferred = raw & borrowed & !dropped;
        if deferred != 0 {
            self.yielded.fetch_or(deferred);
        }
        raw & !dropped & !borrowed
    }

    /// Put back wakes this CPU has taken out of the lane but not handed to an
    /// executor yet.
    ///
    /// Compatibility helper for callers that drain a whole lane with
    /// [`take_notified`]. Detached snapshots must be republished before polling
    /// so load accounting and thieves can still observe the backlog. The
    /// collection cursor does not detach snapshots: it uses `peek_lanes` and
    /// [`reclaim_notified`] to claim only the selected task.
    ///
    /// [`take_notified`]: Self::take_notified
    /// [`reclaim_notified`]: Self::reclaim_notified
    pub fn park_notified(&self, mask: u64) {
        if mask != 0 {
            self.notified.fetch_or(mask);
        }
    }

    /// The voluntary-yield twin of [`park_notified`](Self::park_notified).
    pub fn park_yielded(&self, mask: u64) {
        if mask != 0 {
            self.yielded.fetch_or(mask);
        }
    }

    /// Take back exactly the wakes [`park_notified`] parked, leaving anything
    /// that arrived meanwhile in the lane for the next pass.
    ///
    /// Collection scheduling passes just one freshly selected bit, leaving all
    /// other work published. Legacy parked snapshots can pass their mask without
    /// consuming later unrelated wakes. A slot that was dropped
    /// while we were away is gone, and one that was borrowed stays published
    /// so the wake survives the poll in flight.
    ///
    /// [`park_notified`]: Self::park_notified
    /// [`take_notified`]: Self::take_notified
    pub fn reclaim_notified(&self, mask: u64) -> u64 {
        if mask == 0 {
            return 0;
        }
        if reclaim_stolen() {
            self.notified.fetch_and(!mask);
            return 0;
        }
        let raw = self.notified.fetch_and_prev(!mask) & mask;
        let dropped = self.dropped.load();
        let borrowed = self.borrowed.load();
        let deferred = raw & borrowed & !dropped;
        if deferred != 0 {
            self.notified.fetch_or(deferred);
        }
        raw & !dropped & !borrowed
    }

    /// The voluntary-yield twin of [`reclaim_notified`](Self::reclaim_notified).
    pub fn reclaim_yielded(&self, mask: u64) -> u64 {
        if mask == 0 {
            return 0;
        }
        if reclaim_stolen() {
            self.yielded.fetch_and(!mask);
            return 0;
        }
        let raw = self.yielded.fetch_and_prev(!mask) & mask;
        let dropped = self.dropped.load();
        let borrowed = self.borrowed.load();
        let deferred = raw & borrowed & !dropped;
        if deferred != 0 {
            self.yielded.fetch_or(deferred);
        }
        raw & !dropped & !borrowed
    }

    pub fn take_dropped(&self) -> u64 {
        self.dropped.swap(0)
    }

    /// Whether any future on this page has a wake **this CPU could act on**.
    ///
    /// The same question [`TaskCollection::has_ready`] asks, and it has to be
    /// asked the same way: a published bit is not work unless the task is
    /// neither finished nor already checked out to an executor. This read the
    /// raw lanes, so a page whose only wake belonged to a task being polled on
    /// another CPU reported work — and the caller this doc named is a pre-halt
    /// recheck, so that CPU would skip the halt, drain nothing (both
    /// `take_*`s defer a borrowed slot), and go round again until the other
    /// CPU released the borrow.
    ///
    /// It has no caller today: the executor asks `TaskCollection::has_ready`,
    /// which was written with the mask and answers per CPU (it also honours
    /// affinity). This is the page-local form of it, correct now if anything
    /// reaches for it.
    ///
    /// SeqCst loads pair with the SeqCst `notified.fetch_or` in [`notify`].
    ///
    /// [`TaskCollection::has_ready`]: crate::task_collection::TaskCollection::has_ready
    #[inline]
    pub fn has_notified(&self) -> bool {
        let published = self.notified.load() | self.yielded.load();
        let blocked = self.dropped.load() | self.borrowed.load();
        published & !blocked != 0
    }

    /// Whether the task at `offset` has a wake published and nothing blocking
    /// it — the state that makes it work for whoever owns this page.
    ///
    /// Same mask as [`has_notified`], narrowed to one slot, minus `borrowed`:
    /// the one caller is [`WakerRef::mark_borrowed`] releasing that very
    /// borrow, so it asks about the slot it is about to unblock.
    #[inline]
    pub fn has_pending_wake(&self, offset: usize) -> bool {
        debug_assert!(offset < 64);
        let bit = 1u64 << offset;
        (self.notified.load() | self.yielded.load()) & !self.dropped.load() & bit != 0
    }

    /// Non-destructive snapshot of `(notified | yielded, dropped, borrowed)` for diagnostics.
    pub fn peek(&self) -> (u64, u64, u64) {
        (
            self.notified.load() | self.yielded.load(),
            self.dropped.load(),
            self.borrowed.load(),
        )
    }

    pub(crate) fn peek_lanes(&self) -> (u64, u64, u64, u64) {
        (
            self.notified.load(),
            self.yielded.load(),
            self.dropped.load(),
            self.borrowed.load(),
        )
    }

    pub fn clear(&self, idx: usize) {
        debug_assert!(idx < 64);
        let mask = !(1 << idx);
        self.notified.fetch_and(mask);
        self.yielded.fetch_and(mask);
        // self.completed.fetch_and(mask);
        self.dropped.fetch_and(mask);
        self.borrowed.fetch_and(mask);
        self.affine.fetch_and(mask);
        self.wake_stamp[idx].store(0, Ordering::Relaxed)
    }

    pub fn make_waker(self: &Arc<Self>, idx: usize, dropped: &Arc<AtomicBool>) -> WakerRef {
        self.make_waker_on(idx, dropped, &Arc::new(Route::new()))
    }

    /// [`make_waker`](Self::make_waker) for a task that already has a
    /// [`Route`]: one that moved here from another CPU's queue. The waker is
    /// the route's next generation; it becomes the current one when the old
    /// waker forwards to it.
    pub(crate) fn make_waker_on(
        self: &Arc<Self>,
        idx: usize,
        dropped: &Arc<AtomicBool>,
        route: &Arc<Route>,
    ) -> WakerRef {
        WakerRef {
            page: self.clone(),
            idx,
            dropped: dropped.clone(),
            lifecycle: Arc::new(spin::Mutex::new(())),
            affinity: None,
            rank: None,
            hop: route.issued.fetch_add(1, Ordering::Relaxed),
            route: route.clone(),
        }
    }
}

pub type DroperRef = WakerRef;

/// Direct hand-off hint, one per CPU: the task last woken on this CPU by
/// code running on it (its page and slot), which the scheduler polls next
/// instead of scanning the bitmaps -- the client of a channel call gives its
/// CPU straight to the server it just woke, and the reply comes back the
/// same way. Only a hint: [`TaskCollection::schedule`] checks the slot is
/// still runnable here before taking it, and caps consecutive hand-offs so a
/// busy pair cannot keep the rest of the CPU's tasks waiting.
///
/// Written and read only on the CPU it belongs to; `0` = no hint.
///
/// [`TaskCollection::schedule`]: crate::task_collection::TaskCollection
pub(crate) static HANDOFF_PAGE: [AtomicUsize; lock::MAX_CORE_NUM] =
    [const { AtomicUsize::new(0) }; lock::MAX_CORE_NUM];
/// The slot within [`HANDOFF_PAGE`]'s page.
pub(crate) static HANDOFF_IDX: [AtomicUsize; lock::MAX_CORE_NUM] =
    [const { AtomicUsize::new(0) }; lock::MAX_CORE_NUM];

/// Take this CPU's hand-off hint, leaving none: `(page address, slot)` --
/// but only a hint for one of `is_mine`'s pages. A hint for a page of another
/// collection is left where it is, for that collection: taking it would only
/// throw it away. (This crate's tests run many collections on "CPU 0" at once,
/// and each one's `take_task` used to eat the hint another had just set.)
pub(crate) fn take_handoff(cpu: usize, is_mine: impl Fn(usize) -> bool) -> Option<(usize, usize)> {
    let slot = HANDOFF_PAGE.get(cpu)?;
    let page = slot.load(Ordering::Relaxed);
    if page == 0 || !is_mine(page) {
        return None;
    }
    // Lost to a newer hint stored in between: that one is for whoever looks
    // next, and this look takes none.
    slot.compare_exchange(page, 0, Ordering::Relaxed, Ordering::Relaxed)
        .ok()?;
    Some((page, HANDOFF_IDX[cpu].load(Ordering::Relaxed)))
}

pub struct WakerRef {
    page: Arc<WakerPage>,
    idx: usize,
    dropped: Arc<AtomicBool>,
    lifecycle: Arc<spin::Mutex<()>>,
    /// The task's affinity mask, shared with the task (so a later
    /// `sched_setaffinity` is seen here too). `None`: runs anywhere.
    affinity: Option<Arc<core::sync::atomic::AtomicU64>>,
    /// The task's scheduling class, shared with the task (see
    /// [`crate::rt_rank`]). `None`: fair.
    rank: Option<Arc<core::sync::atomic::AtomicU8>>,
    /// This waker's generation in its task's [`Route`]: 0 for the waker the
    /// task was born with, one more for each queue it moved to since.
    hop: usize,
    /// Where the task is now, shared by every waker the task ever had (see
    /// [`Route`]). A waker whose `hop` is older than the route's current one
    /// belongs to a slot the task left, and wakes it there in one step.
    route: Arc<Route>,
}

/// Where a task that moves between CPU queues lives now: one per task,
/// shared by every waker it has had.
///
/// Each move (`TaskCollection::move_task`) gives the task a new waker on its
/// new queue. The old waker used to keep a strong reference to the new one
/// (`moved: Once<Arc<WakerRef>>`), so a task that moved N times left a chain
/// `A -> B -> C -> ...` of N wakers, every one alive for as long as any copy
/// of the first was kept by a wait queue, and `wake_by_ref`, `drop_by_ref`
/// and `waiting_for_cpu` on that copy walked it **recursively**: kernel stack
/// and time both grew with the number of migrations, with no bound
/// (`adopt_stranded` and `adopt_partner` can move a task any number of
/// times), and dropping the first waker dropped the chain recursively too.
///
/// Now every waker points at this one shared place, which names the current
/// waker directly: an old waker is one step from the task however many times
/// it moved, and the wakers in between are freed with the queues' tasks that
/// held them. The current waker is held weakly, because the task owns it and
/// it owns the route: once the task is gone, so is anything to wake.
pub struct Route {
    /// Generation of the waker the task lives behind now.
    current_gen: AtomicUsize,
    /// Generations handed out (the next waker made for this task gets this).
    issued: AtomicUsize,
    /// That waker. A lock with interrupts off (`lock::Mutex`), not `spin`:
    /// an old waker is woken from interrupt handlers too, and may interrupt
    /// a move on its own CPU. Only taken on the slow path (an old waker) and
    /// by a move; nothing is called while it is held.
    current: lock::Mutex<alloc::sync::Weak<WakerRef>>,
}

impl Route {
    pub(crate) fn new() -> Self {
        Route {
            current_gen: AtomicUsize::new(0),
            issued: AtomicUsize::new(0),
            current: lock::Mutex::new(alloc::sync::Weak::new()),
        }
    }
}

#[cfg(test)]
std::thread_local! {
    /// Steps taken through [`Route`]s on this thread, so a test can prove
    /// that the cost of an old waker does not grow with how often its task
    /// moved.
    pub(crate) static ROUTE_STEPS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

impl WakerRef {
    /// The same waker, knowing the task's affinity mask.
    pub(crate) fn with_affinity(
        mut self,
        affinity: Option<Arc<core::sync::atomic::AtomicU64>>,
    ) -> Self {
        self.affinity = affinity;
        self
    }

    /// The same waker, knowing the task's scheduling class.
    pub(crate) fn with_rank(mut self, rank: Option<Arc<core::sync::atomic::AtomicU8>>) -> Self {
        self.rank = rank;
        self
    }

    /// The task's rank now (see [`crate::rt_rank`]).
    #[inline]
    fn rank(&self) -> u8 {
        match &self.rank {
            Some(r) => r.load(Ordering::Relaxed),
            None => crate::rt_rank::RANK_NORMAL,
        }
    }

    /// Runnable and checked out to nobody: a wake (or yield) is pending and no
    /// executor is polling it.
    pub(crate) fn waiting_for_cpu(&self) -> bool {
        if self.has_moved() {
            return match self.current() {
                Some(to) => to.waiting_for_cpu_here(),
                None => false,
            };
        }
        self.waiting_for_cpu_here()
    }

    fn waiting_for_cpu_here(&self) -> bool {
        !self.dropped.load(Ordering::SeqCst)
            && self.page.has_pending_wake(self.idx)
            && !self.page.is_borrowed(self.idx)
    }

    /// The CPU whose queue holds this task.
    pub(crate) fn owner_cpu(&self) -> usize {
        self.page.owner_cpu as usize
    }

    /// The CPUs this task may run on.
    pub(crate) fn allowed_mask(&self) -> u64 {
        match self.affinity.as_ref() {
            Some(a) => match a.load(Ordering::Relaxed) {
                0 => u64::MAX,
                m => m,
            },
            None => u64::MAX,
        }
    }

    /// The task's mask when it forbids the CPU that owns this page.
    ///
    /// A task never leaves the page it was inserted on, so a thread born on
    /// one CPU and pinned to another is woken on a CPU that must refuse it,
    /// every time: the owner had to make a pass, refuse it, and only then
    /// forward it with `kick_for_affinity` -- a pass that a halted owner or
    /// one running a userspace spinner makes at its next tick. That hop is
    /// the ~20 ms `pipe RT pinned cross-CPU` row (0.9 ms same-CPU).
    #[inline]
    pub(crate) fn forbidding_owner(&self) -> Option<u64> {
        let mask = self.affinity.as_ref()?.load(Ordering::Relaxed);
        let owner = self.page.owner_cpu as usize;
        if owner < 64 && mask != 0 && (mask >> owner) & 1 == 0 {
            Some(mask)
        } else {
            None
        }
    }

    // pub fn mark_complete(&self) {
    //     self.page.mark_completed(self.idx);
    // }

    /// Check this task out to an executor, or hand it back.
    ///
    /// Releasing the borrow is a wake in its own right, and until now it was
    /// the one state change on this page that published nothing and kicked
    /// nobody. `take_notified` and `take_yielded` both *defer* a wake that
    /// lands on a borrowed slot — they re-publish it and report nothing — and
    /// `has_ready`, the owner's pre-halt recheck, masks `borrowed` out for the
    /// same reason. So while a task is checked out, every reader agrees there
    /// is no work, correctly. What makes it work again is this call.
    ///
    /// On the CPU that owns the queue that costs nothing: it goes straight
    /// back to `take_task` and finds the task itself. Under work stealing it
    /// is a lost wake. The borrow is held by the *thief*, the wake was
    /// published on the *owner's* page, and the owner — having seen the bit
    /// masked by `borrowed` on its own last look — is halted. The thief then
    /// releases the borrow and returns to its own run queue. Nothing tells the
    /// owner, so a task that is runnable right now waits for that CPU's next
    /// periodic tick: up to 4 ms at 250 Hz, on every wake that races a steal.
    ///
    /// So ask, and kick a sleeping owner. The two halves close over each
    /// other: the waker samples `borrowed` before publishing, we publish
    /// `borrowed = false` before reading its lanes, and both pairs are SeqCst.
    /// In the one interleaving where the waker still saw us borrowed and we
    /// still miss its notify, its own `maybe_send_resched_ipi` ran after the
    /// notify — and if the owner was not sleeping yet, the owner's halt
    /// protocol (publish sleeping, then recheck) is ordered after both and
    /// sees the task runnable. No interleaving leaves everyone silent.
    ///
    /// `maybe_send_resched_ipi` and not `request_resched`: the task is already
    /// on the owner's queue and there is nothing to preempt for, only a halted
    /// CPU to wake. It also makes the owner's own release free — a CPU that is
    /// executing is never in the sleeping mask.
    pub fn mark_borrowed(&self, borrowed: bool) {
        let _lifecycle = self.lifecycle.lock();
        // A slot the task left may be another task's by now.
        if self.dropped.load(Ordering::SeqCst) || self.has_moved() {
            return;
        }
        self.page.mark_borrowed(self.idx, borrowed);
        if !borrowed && self.page.has_pending_wake(self.idx) {
            crate::runtime::maybe_send_resched_ipi(self.page.owner_cpu);
        }
    }

    pub fn wake_by_ref(&self) {
        // A loop, not recursion: each turn is a newer generation of the
        // task's waker (the route only moves forward), and it takes more than
        // one turn only when the task moves again while this wake is landing.
        let mut held: Option<Arc<WakerRef>> = None;
        loop {
            let here: &WakerRef = held.as_deref().unwrap_or(self);
            if here.has_moved() {
                match here.current() {
                    Some(to) => {
                        held = Some(to);
                        continue;
                    }
                    // The task is over: nothing to wake.
                    None => return,
                }
            }
            here.wake_here();
            // The task moved while this wake was landing on the slot it left,
            // which is nobody's now or another task's: it is woken where it
            // is. The fence pairs with the one in `forward_to`: either this
            // sees the move, or the move came after the notify and the task,
            // put on its new queue runnable, is polled after it.
            core::sync::atomic::fence(Ordering::SeqCst);
            if !here.has_moved() {
                return;
            }
        }
    }

    fn wake_here(&self) {
        if !self.dropped.load(Ordering::SeqCst) {
            // Sampled BEFORE the notify: a task already checked out to an
            // executor is running (or about to run) on a CPU of its own, so its
            // wake is deferred by `take_notified`/`take_yielded` and there is
            // nothing to preempt for. Sampling after would race with the poll
            // releasing the borrow and turn every `yield_now` into a reschedule
            // request.
            let in_flight = self.page.is_borrowed(self.idx);
            // Keyed by this waker's own address — the number
            // `YieldFuture` publishes through `begin_voluntary_yield` — so a
            // wake raised on this CPU for a *different* task cannot borrow the
            // yield marker and be filed in the low-priority lane.
            let voluntary =
                crate::runtime::is_voluntary_yield_wake(self as *const WakerRef as usize);
            if in_flight && voluntary {
                // `YieldFuture` self-wake: park in the yielded lane so an
                // externally woken peer is preferred on the next take_task.
                // Still deliver the IPI so a stolen task's owner is not left
                // halted with a deferred bit.
                self.page.mark_yielded(self.idx);
                crate::runtime::maybe_send_resched_ipi(self.page.owner_cpu);
                return;
            }
            // External wake (possibly while borrowed — deferred by take_*).
            // If that CPU is halted it would not look again until its next
            // periodic tick (up to 4 ms); if it is *busy* running another task
            // it would not look again until that task's timeslice expires.
            // `request_resched` covers both. Ordering: `notify` is a SeqCst
            // RMW and the sleeping-mask load inside is SeqCst, which pairs with
            // the executor's publish-sleeping-then-recheck sequence so a wake
            // can never fall between its final queue check and the halt.
            self.page.notify(self.idx);
            // A real-time task woken onto its CPU: the trap path there lets
            // it take the CPU from anything ranked lower, and from nothing
            // ranked as high (see `crate::rt_rank`). Before any request below,
            // so the request is never seen without the rank it is for.
            let rt_wake = crate::rt_rank::ranked_live() && {
                let rank = self.rank();
                crate::rt_rank::note_woken(self.page.owner_cpu as usize, rank);
                crate::rt_rank::is_rt(rank)
            };
            // After the notify, so the stamp can never be older than the
            // publish it dates, and only for a wake that is NOT deferred: a
            // borrowed task already owns a CPU, so the interval this probe
            // measures (runnable but nobody polling) does not start here.
            if let Some(packed) = crate::runtime::sample_wake_stamp() {
                self.page.stamp_wake(self.idx, packed);
            }
            if in_flight {
                crate::runtime::maybe_send_resched_ipi(self.page.owner_cpu);
            } else if let Some(mask) = self.forbidding_owner() {
                // Skip the owner's refuse-and-forward pass: mark it as
                // holding a stranded task and kick an allowed CPU now, the
                // two things that pass would have done. Its rescue scan takes
                // the notified slot straight off the owner's page.
                let owner = self.page.owner_cpu as usize;
                crate::runtime::note_stranded(owner);
                crate::runtime::kick_for_affinity(mask, owner);
            } else {
                // Woken by code running on its own CPU: the scheduler there
                // may hand that CPU straight to it (see `HANDOFF_PAGE`).
                let owner = self.page.owner_cpu as usize;
                // With sync wakes on, the hint is also kept for the poll
                // that blocks right after the wake (`crate::sync_wake`).
                if (crate::runtime::handoff_enabled() || crate::sync_wake::sync_wake_enabled())
                    && owner < lock::MAX_CORE_NUM
                    && crate::arch::cpu_id() as usize == owner
                {
                    HANDOFF_IDX[owner].store(self.idx, Ordering::Relaxed);
                    HANDOFF_PAGE[owner].store(Arc::as_ptr(&self.page) as usize, Ordering::Relaxed);
                }
                // Woken from another CPU: if the code that woke it is about to
                // block, that CPU polls it next (see `crate::sync_wake`).
                crate::sync_wake::note(Arc::as_ptr(&self.page) as usize, self.idx, owner);
                // `SCHED=eclipse` rule 1: a waker whose habit is to block
                // right after waking keeps the wake of a halted CPU; its own
                // CPU polls the task next (see `crate::eclipse_rules`).
                let here = if crate::eclipse_rules::learn_on() {
                    crate::arch::cpu_id() as usize
                } else {
                    owner
                };
                if !rt_wake
                    && here != owner
                    && crate::eclipse_rules::learn_on()
                    && crate::eclipse_rules::keep_cross_wake(
                        here,
                        owner,
                        crate::runtime::cpu_is_sleeping(owner),
                    )
                {
                    crate::runtime::note_stealable(owner);
                } else {
                    crate::runtime::request_resched(self.page.owner_cpu);
                }
            }
        }
    }

    pub fn drop_by_ref(&self) {
        if self.has_moved() {
            if let Some(to) = self.current() {
                to.drop_here();
            }
            return;
        }
        self.drop_here();
    }

    fn drop_here(&self) {
        let _lifecycle = self.lifecycle.lock();
        if !self.dropped.swap(true, Ordering::SeqCst) {
            self.page.mark_dropped(self.idx);
        }
    }

    /// The task now lives at `to`: every copy of this waker wakes it there.
    /// Its slot here is let go after this, by `FutureCollection::release`.
    ///
    /// `to` must be a waker of the same task, made on its route
    /// ([`WakerPage::make_waker_on`]); it becomes the route's current waker,
    /// for this waker and for every older one alike.
    pub(crate) fn forward_to(&self, to: Arc<WakerRef>) {
        debug_assert!(
            Arc::ptr_eq(&self.route, &to.route),
            "forward to another task"
        );
        debug_assert!(to.hop > self.hop, "forward to an older waker");
        let old = {
            let mut current = self.route.current.lock();
            let old = core::mem::replace(&mut *current, Arc::downgrade(&to));
            self.route.current_gen.fetch_max(to.hop, Ordering::SeqCst);
            old
        };
        // Freed (if it is the last reference) outside the lock.
        drop(old);
        core::sync::atomic::fence(Ordering::SeqCst);
    }

    /// Whether the task left this slot for another CPU's queue.
    pub(crate) fn has_moved(&self) -> bool {
        self.route.current_gen.load(Ordering::SeqCst) > self.hop
    }

    /// The task's current waker, for one that moved; `None` once the task is
    /// over (its last waker went with it). One step, however many moves.
    fn current(&self) -> Option<Arc<WakerRef>> {
        #[cfg(test)]
        ROUTE_STEPS.with(|c| c.set(c.get() + 1));
        let weak = self.route.current.lock().clone();
        weak.upgrade()
    }

    /// Let the slot go without finishing the task: it moved (see
    /// [`forward_to`](Self::forward_to)), and `dropped` is its `finish`,
    /// which its new waker shares.
    pub(crate) fn clear_slot(&self) {
        let _lifecycle = self.lifecycle.lock();
        self.page.clear(self.idx);
    }

    /// Serializes final page cleanup against old checkout handles. A late
    /// release/drop must not modify the bitmap after the slot has been reused.
    pub(crate) fn retire_slot(&self) {
        let _lifecycle = self.lifecycle.lock();
        self.dropped.store(true, Ordering::SeqCst);
        self.page.clear(self.idx);
    }
}

impl Woke for WakerRef {
    fn wake_by_ref(waker: &Arc<Self>) {
        waker.wake_by_ref();
    }
}

impl Clone for WakerRef {
    fn clone(&self) -> Self {
        WakerRef {
            page: self.page.clone(),
            idx: self.idx,
            dropped: self.dropped.clone(),
            lifecycle: self.lifecycle.clone(),
            affinity: self.affinity.clone(),
            rank: self.rank.clone(),
            hop: self.hop,
            route: self.route.clone(),
        }
    }
}

/// The scheduler's cross-CPU wake bitmap, which had no tests.
///
/// Every wake in the kernel arrives here: a page holds 64 tasks' worth of
/// state in four `u64`s, and the decisions it makes — which lane a wake goes
/// in, whether it is deferred, whether it is discarded — are what the
/// generator hands the executor. Its own comments record what the mistakes
/// cost: a discarded wake left a task asleep forever, and a completed task
/// republished as runnable let two executors poll one future (the 8-second
/// deadlock banner).
///
/// These tests share no global state, so they do not need serializing; the
/// two that go through `WakerRef::wake_by_ref` do touch the runtime's
/// reschedule globals, and say so.
#[cfg(test)]
mod waker_page_tests {
    use super::*;

    /// La pagina recien hecha: todos los carriles a cero y el dueño apuntado.
    ///
    /// `new_inner` es la que escribe cada campo a mano, y un carril que
    /// naciera a uno es un hueco que se reparte sin ocupante: en `notified`
    /// seria una tarea que no existe repartida en la primera vuelta, y en
    /// `borrowed` un hueco que nadie puede volver a pedir nunca.
    #[test]
    fn a_fresh_page_has_every_lane_clear_and_knows_its_owner() {
        for owner in [0u8, 1, 63, 255] {
            let page = WakerPage::new_inner(owner);
            assert_eq!(page.owner_cpu, owner);
            assert_eq!(page.peek_lanes(), (0, 0, 0, 0));
            assert_eq!(page.affine_bits(), 0);
        }
        // Y la version en `Arc`, que es la que usa la coleccion, es la misma.
        let shared = WakerPage::new(7);
        assert_eq!(shared.owner_cpu, 7);
        assert_eq!(shared.peek_lanes(), (0, 0, 0, 0));
    }

    /// `peek_lanes` es la lectura que usa el reparto por bitmap
    /// (`bitmap_candidate`), y lo que la separa de `peek` es que NO une
    /// `notified` con `yielded`: el carril voluntario se sirve detras del
    /// urgente, asi que verlos sumados es servir una cesion como si fuera una
    /// urgencia.
    #[test]
    fn the_lanes_are_read_apart_where_peek_reads_them_summed() {
        let page = WakerPage::new(0);
        page.initialize(1);
        page.notify(5);
        page.mark_borrowed(2, true);
        page.mark_dropped(3);
        page.mark_yielded(4);

        let (notified, yielded, dropped, borrowed) = page.peek_lanes();
        assert_eq!(notified, (1 << 1) | (1 << 5));
        assert_eq!(yielded, 1 << 4, "la cesion no se mezcla con lo urgente");
        assert_eq!(dropped, 1 << 3);
        assert_eq!(borrowed, 1 << 2);

        let (ready, peek_dropped, peek_borrowed) = page.peek();
        assert_eq!(
            ready,
            notified | yielded,
            "`peek` es el resumen para diagnostico: ahi si van sumados"
        );
        assert_eq!((peek_dropped, peek_borrowed), (dropped, borrowed));
    }

    /// El carril de afinidad lo pone `FutureCollection::insert` para la tarea
    /// de cada mil que lleva mascara, y `initialize` lo limpia al repartir el
    /// hueco: lo que no puede pasar es que un hueco reusado herede la
    /// respuesta del ocupante anterior.
    #[test]
    fn the_affinity_lane_is_set_per_slot_and_not_inherited() {
        let page = WakerPage::new(0);
        page.initialize(0);
        page.initialize(9);
        page.mark_affine(9);
        assert_eq!(page.affine_bits(), 1 << 9);

        page.mark_affine(9);
        assert_eq!(page.affine_bits(), 1 << 9, "marcarlo dos veces es lo mismo");

        // El hueco se retira y se vuelve a repartir, ahora a una tarea sin
        // mascara.
        page.clear(9);
        assert_eq!(page.affine_bits(), 0);
        page.initialize(9);
        assert_eq!(
            page.affine_bits(),
            0,
            "un hueco reusado heredo la afinidad del ocupante anterior: el \
             barrido le preguntaria a otra CPU por una tarea que corre aqui"
        );

        page.mark_affine(63);
        page.mark_affine(0);
        assert_eq!(page.affine_bits(), (1 << 63) | 1);
    }

    /// `fetch_and_prev` existe porque sacar un conjunto de bits de un carril
    /// es saber cuales estaban puestos: el `fetch_and` de al lado tira el
    /// valor anterior, y quien reclama un hueco tiene que distinguir «lo
    /// reclame yo» de «ya no estaba».
    /// `has_notified` es la forma de pagina de `TaskCollection::has_ready`, y
    /// hoy no la llama nadie: lo que fija esto es que la respuesta que daria
    /// el dia que alguien la use sea la misma que da el reparto. Y el reparto
    /// sirve las DOS vias --- `schedule` elige entre `notified` y
    /// `voluntary` ---, asi que una pagina cuyo unico bit esta en la via de
    /// cesion si tiene trabajo. Contestar «aqui no hay nada» en ese estado es
    /// dejar que la CPU se duerma encima de un hilo que acaba de ceder, y
    /// hasta el siguiente tic periodico (250 Hz, o sea 4 ms) no vuelve a
    /// mirarlo nadie.
    #[test]
    fn la_cesion_voluntaria_tambien_cuenta_en_la_pregunta_de_la_pagina() {
        let page = WakerPage::new_inner(0);
        page.initialize(7);
        assert!(page.has_notified(), "un hueco recien repartido es trabajo");
        assert_eq!(page.take_notified(), 1 << 7);
        assert!(!page.has_notified(), "y drenado no queda nada");

        page.mark_yielded(7);
        assert!(
            page.has_notified(),
            "una cesion voluntaria es trabajo igual: `schedule` la reparte"
        );

        // Y lo que la tapa la tapa en las dos vias por igual, que es la otra
        // mitad de la pregunta: un bit publicado no es trabajo si la tarea
        // esta en manos de un ejecutor o ya no existe.
        page.mark_borrowed(7, true);
        assert!(!page.has_notified(), "la tiene un ejecutor");
        page.mark_borrowed(7, false);
        page.mark_dropped(7);
        assert!(!page.has_notified(), "la tarea ya no existe");
    }

    #[test]
    fn el_carril_tambien_suma_resta_y_se_deja_ver_por_puntero() {
        // `fetch_add`, `fetch_sub` y `as_mut_ptr` son los tres accesos de
        // `AtomicU64SC` que ninguna linea de produccion usa hoy: estan para
        // que un carril pueda ser un contador y no solo un mapa de bits, y
        // para que una lectura sin atomico pueda alcanzarlo. Sin test, un
        // `as_ptr` que devolviera otra celda -- la firma cambio de nombre una
        // vez ya -- mentiria en silencio hasta el dia que alguien los use.
        let mut lane = AtomicU64SC::new(7);
        assert_eq!(lane.fetch_add(3), 7, "devuelve el valor de antes");
        assert_eq!(lane.load(), 10);
        assert_eq!(lane.fetch_sub(4), 10);
        assert_eq!(lane.load(), 6);
        let ptr = lane.as_mut_ptr();
        assert_eq!(unsafe { *ptr }, 6, "el puntero no apunta a la celda");
        unsafe { *ptr = 0b1010 };
        assert_eq!(lane.load(), 0b1010, "y la escritura por el no se ve");
    }

    #[test]
    fn taking_bits_out_of_a_lane_reports_which_were_there() {
        let lane = AtomicU64SC::new(0b1010);
        assert_eq!(lane.fetch_and_prev(!0b0010), 0b1010);
        assert_eq!(lane.load(), 0b1000);
        assert_eq!(
            lane.fetch_and_prev(!0b0010),
            0b1000,
            "el bit ya no estaba, y eso es lo que hay que poder leer"
        );
        assert_eq!(lane.load(), 0b1000);
        assert_eq!(lane.fetch_and_prev(0), 0b1000);
        assert_eq!(lane.load(), 0);
    }

    /// `retire_slot` takes the slot's lifecycle lock, so a release still in
    /// flight on an old checkout handle finishes its write before the slot is
    /// cleared for reuse.
    ///
    /// The order is recorded, not timed. This used to check `!retired` right
    /// after the barrier that also let the retiring thread go, so the load ran
    /// before `retire_slot` was even entered and passed whether or not it
    /// waited for the lock. Now each side takes a ticket from one counter --
    /// the release just before it unlocks, the retire just after it returns --
    /// and the retire's must be the later one. The window the main thread
    /// watches is also held open long enough (50 ms) that a retire which did
    /// not wait has finished inside it.
    #[test]
    fn retirement_waits_for_old_checkout_writes_before_a_slot_is_reused() {
        let page = WakerPage::new(0);
        page.initialize(3);
        page.mark_borrowed(3, true);
        let finished = Arc::new(AtomicBool::new(false));
        let old = Arc::new(page.make_waker(3, &finished));
        let tickets = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        let release_old = old.clone();
        let release_entered = entered.clone();
        let release_resume = resume.clone();
        let release_tickets = tickets.clone();
        let release = std::thread::spawn(move || {
            let lifecycle = release_old.lifecycle.lock();
            release_entered.wait();
            release_resume.wait();
            release_old.page.mark_borrowed(3, false);
            let ticket = release_tickets.fetch_add(1, Ordering::SeqCst);
            drop(lifecycle);
            ticket
        });
        entered.wait();
        let retire_entered = Arc::new(std::sync::Barrier::new(2));
        let retired = Arc::new(AtomicBool::new(false));
        let retire_old = old.clone();
        let retire_barrier = retire_entered.clone();
        let retire_done = retired.clone();
        let retire_tickets = tickets.clone();
        let retire = std::thread::spawn(move || {
            retire_barrier.wait();
            retire_old.retire_slot();
            let ticket = retire_tickets.fetch_add(1, Ordering::SeqCst);
            retire_done.store(true, Ordering::Release);
            ticket
        });
        retire_entered.wait();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(50);
        while std::time::Instant::now() < deadline {
            assert!(
                !retired.load(Ordering::Acquire),
                "the slot was retired while an old handle still held its lifecycle"
            );
            std::thread::yield_now();
        }
        resume.wait();
        let released_at = release.join().unwrap();
        let retired_at = retire.join().unwrap();
        assert!(
            retired_at > released_at,
            "the retire finished (ticket {}) before the release it must wait for (ticket {})",
            retired_at,
            released_at
        );
        page.initialize(3);
        page.mark_borrowed(3, true);
        old.mark_borrowed(false);
        old.drop_by_ref();
        assert_eq!(page.peek(), (1 << 3, 0, 1 << 3));
    }

    fn page() -> Arc<WakerPage> {
        WakerPage::new(0)
    }

    // ── the four lanes ─────────────────────────────────────────────────────

    #[test]
    fn a_fresh_slot_is_published_as_runnable_and_nothing_else() {
        let p = page();
        // A task nobody has woken yet still has to be polled once, or its
        // future never starts. `initialize` is also reached on a slab index
        // that a *previous* task used, so every other lane has to be wiped.
        p.mark_dropped(7);
        p.mark_borrowed(7, true);
        p.mark_yielded(7);
        p.initialize(7);
        assert_eq!(p.peek(), (1 << 7, 0, 0));
        assert_eq!(p.take_notified(), 1 << 7);
        // And nothing in the other lane: `peek` sums the two, so a leftover
        // yielded bit hides there and would hand the slot out a second time
        // when the scheduler next considers the voluntary lane.
        assert_eq!(p.take_yielded(), 0);
        assert!(!p.is_borrowed(7));
    }

    #[test]
    fn an_external_wake_promotes_a_task_out_of_the_yielded_lane() {
        let p = page();
        p.mark_yielded(3);
        p.notify(3);
        // Not in both: the yielded lane is drained only after the notified
        // one, so a task left in it would be handed out twice.
        assert_eq!(p.take_notified(), 1 << 3);
        assert_eq!(p.take_yielded(), 0);
    }

    #[test]
    fn a_voluntary_yield_does_not_demote_a_wake_that_already_arrived() {
        let p = page();
        p.notify(3);
        p.mark_yielded(3);
        // `mark_yielded` deliberately does not touch the notified lane: the
        // urgent wake still wins, and the extra yielded bit is consumed
        // harmlessly on the pass after it.
        assert_eq!(p.take_notified(), 1 << 3);
    }

    // ── deferral: a wake that races an in-flight poll ──────────────────────

    #[test]
    fn a_wake_that_races_an_in_flight_poll_is_held_not_lost() {
        let p = page();
        p.initialize(1);
        assert_eq!(p.take_notified(), 1 << 1);
        p.mark_borrowed(1, true);
        // The task is checked out to an executor (possibly on another CPU, via
        // work stealing). The wake cannot be handed out now — that is two
        // executors on one future — and it must not be dropped either.
        p.notify(1);
        assert_eq!(p.take_notified(), 0, "a borrowed task was handed out");
        assert_eq!(p.peek().0, 1 << 1, "the deferred wake was swallowed");
        p.mark_borrowed(1, false);
        assert_eq!(
            p.take_notified(),
            1 << 1,
            "the deferred wake never came back"
        );
    }

    #[test]
    fn the_yielded_lane_defers_a_borrowed_task_the_same_way() {
        let p = page();
        p.mark_borrowed(2, true);
        p.mark_yielded(2);
        assert_eq!(p.take_yielded(), 0);
        p.mark_borrowed(2, false);
        assert_eq!(p.take_yielded(), 1 << 2);
    }

    /// The deferral must cover ONLY the borrowed bits.
    ///
    /// Every test above has one bit in the lane, and with one bit the mask
    /// that defers it and the mask of everything in the lane are the same
    /// word -- so a deferral written as "put the whole drain back" passes
    /// all of them. What it does with two bits is hand one out AND leave it
    /// published, so the task is polled again, and again: the drain never
    /// empties and the suite stops making progress instead of failing. A
    /// hang is the one verdict a mutation run cannot read, which is why the
    /// two-bit case is written down.
    #[test]
    fn a_deferral_does_not_republish_the_wake_it_just_handed_out() {
        let p = page();
        p.notify(1);
        p.notify(2);
        p.mark_borrowed(2, true);
        assert_eq!(
            p.take_notified(),
            1 << 1,
            "the free wake was not handed out"
        );
        assert_eq!(
            p.peek_lanes().0,
            1 << 2,
            "the wake it handed out stayed published, so that task is polled for ever"
        );
    }

    /// The voluntary lane's half of the same rule.
    #[test]
    fn the_yielded_lane_defers_only_the_borrowed_bit_either() {
        let p = page();
        p.mark_yielded(5);
        p.mark_yielded(6);
        p.mark_borrowed(6, true);
        assert_eq!(p.take_yielded(), 1 << 5);
        assert_eq!(
            p.peek_lanes().1,
            1 << 6,
            "the yield it handed out stayed published"
        );
    }

    #[test]
    fn a_wake_for_a_completed_task_is_discarded_by_both_lanes() {
        let p = page();
        p.mark_borrowed(4, true);
        p.mark_dropped(4);
        // A stale waker clone (a net-RX slot, an epoll timer) firing after the
        // poll returned Ready. Republishing it would get the slab slot handed
        // out and the finished future polled again over its own teardown.
        p.notify(4);
        p.mark_yielded(4);
        assert_eq!(p.take_notified(), 0);
        assert_eq!(p.take_yielded(), 0);
        assert_eq!(
            p.peek().0,
            0,
            "a dropped task's wake was republished for the next drain"
        );
    }

    #[test]
    fn taking_the_dropped_bits_reports_them_once() {
        let p = page();
        p.mark_dropped(5);
        p.mark_dropped(9);
        assert_eq!(p.take_dropped(), (1 << 5) | (1 << 9));
        assert_eq!(p.take_dropped(), 0);
    }

    #[test]
    fn clearing_a_slot_wipes_every_lane_so_the_index_can_be_reused() {
        let p = page();
        p.notify(11);
        p.mark_yielded(11);
        p.mark_dropped(11);
        p.mark_borrowed(11, true);
        p.notify(12);
        p.clear(11);
        // Only slot 11: `remove` frees one slab index, and wiping a neighbour
        // would lose a live task's wake.
        assert_eq!(p.peek(), (1 << 12, 0, 0));
        assert!(!p.is_borrowed(11));
    }

    #[test]
    fn peeking_consumes_nothing() {
        let p = page();
        p.notify(0);
        p.mark_yielded(1);
        p.mark_dropped(2);
        p.mark_borrowed(3, true);
        let before = p.peek();
        assert_eq!(before, ((1 << 0) | (1 << 1), 1 << 2, 1 << 3));
        assert_eq!(p.peek(), before);
        assert_eq!(p.take_notified(), 1 << 0);
    }

    #[test]
    fn a_pending_wake_is_only_pending_while_something_can_act_on_it() {
        let p = page();
        // `has_notified` is the cheap "is there anything to do here" question,
        // and it must answer the same one `TaskCollection::has_ready` asks
        // with `notified & !dropped & !borrowed`. Answering on the raw bits
        // instead made a page whose only wake belonged to a task checked out
        // to another CPU report work this CPU could not take — and the caller
        // of that question is a pre-halt recheck, so the CPU would skip the
        // halt, find nothing, and spin until the other CPU released the
        // borrow.
        p.mark_borrowed(6, true);
        p.notify(6);
        assert!(!p.has_notified(), "a deferred wake is not work for us");
        p.mark_borrowed(6, false);
        assert!(p.has_notified());

        let q = page();
        q.mark_dropped(6);
        q.notify(6);
        assert!(!q.has_notified(), "a completed task is not work for anyone");
    }

    #[test]
    fn a_page_remembers_which_cpu_owns_it() {
        // The wake kick is addressed with this: a page stamped with the wrong
        // CPU sends the reschedule IPI to a core that owns none of its tasks.
        assert_eq!(WakerPage::new(0).owner_cpu, 0);
        assert_eq!(WakerPage::new(5).owner_cpu, 5);
    }

    // ── WakerRef: which lane a wake is filed in ────────────────────────────
    //
    // These reach `crate::runtime`'s reschedule globals, which the resched
    // tests also own, so they take the same kind of lock.

    fn wake_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::runtime::resched_test_lock()
    }

    fn waker_for(p: &Arc<WakerPage>, idx: usize) -> Arc<WakerRef> {
        let flag = Arc::new(AtomicBool::new(false));
        p.initialize(idx);
        Arc::new(p.make_waker(idx, &flag))
    }

    #[test]
    fn a_tasks_own_yield_is_filed_behind_every_urgent_wake() {
        let _g = wake_lock();
        let p = page();
        let w = waker_for(&p, 20);
        p.take_notified();
        p.mark_borrowed(20, true);

        crate::runtime::begin_voluntary_yield(Arc::as_ptr(&w) as usize);
        w.wake_by_ref();
        crate::runtime::end_voluntary_yield();

        p.mark_borrowed(20, false);
        assert_eq!(p.take_notified(), 0, "a yield jumped the urgent lane");
        assert_eq!(p.take_yielded(), 1 << 20);
    }

    #[test]
    fn a_thread_the_scheduler_preempted_keeps_its_place_in_the_urgent_lane() {
        let _g = wake_lock();
        let p = page();
        let w = waker_for(&p, 30);
        p.take_notified();
        p.mark_borrowed(30, true);

        // The trap path's end-of-slice preemption self-wakes exactly like
        // `sched_yield(2)` does -- same future, same `wake_by_ref` from inside
        // its own poll -- and the ONLY thing that told the two apart was the
        // voluntary marker. Without it (`preempt_now`), the wake must take the
        // urgent lane: the thread asked for nothing, so it must not wait behind
        // every notify. Filed in the yielded lane it did not run again for as
        // long as any peer on the CPU kept waking, which made the slice length
        // irrelevant -- a spinner sharing a CPU with a thread waking every
        // 200 us kept a few percent of its throughput.
        w.wake_by_ref();

        p.mark_borrowed(30, false);
        assert_eq!(
            p.take_notified(),
            1 << 30,
            "an involuntary preemption was filed as a voluntary yield"
        );
        assert_eq!(p.take_yielded(), 0);
    }

    #[test]
    fn only_the_volunteer_waits_behind_the_other_when_both_give_up_the_cpu() {
        let _g = wake_lock();
        let p = page();
        let volunteer = waker_for(&p, 31);
        let preempted = waker_for(&p, 32);
        p.take_notified();
        p.mark_borrowed(31, true);
        p.mark_borrowed(32, true);

        crate::runtime::begin_voluntary_yield(Arc::as_ptr(&volunteer) as usize);
        volunteer.wake_by_ref();
        crate::runtime::end_voluntary_yield();
        preempted.wake_by_ref();

        p.mark_borrowed(31, false);
        p.mark_borrowed(32, false);
        // The lanes distinguish voluntary and involuntary wakes. Collection
        // scheduling normally prefers the urgent one, but also bounds service
        // of voluntary tasks when urgent work remains continuously runnable.
        assert_eq!(p.take_notified(), 1 << 32);
        assert_eq!(p.take_yielded(), 1 << 31);
    }

    #[test]
    fn an_interrupt_inside_the_yield_window_does_not_demote_someone_elses_wake() {
        let _g = wake_lock();
        let p = page();
        let mine = waker_for(&p, 21);
        let theirs = waker_for(&p, 22);
        p.take_notified();
        p.mark_borrowed(21, true);
        p.mark_borrowed(22, true);

        // We are inside our own `yield_now`, which is three instructions long
        // and runs with interrupts ON. An IRQ lands there and wakes another
        // task — net RX, a timer, a futex release. That is an external wake
        // and belongs in the urgent lane, whatever this CPU happens to be
        // doing at the time.
        crate::runtime::begin_voluntary_yield(Arc::as_ptr(&mine) as usize);
        theirs.wake_by_ref();
        crate::runtime::end_voluntary_yield();

        p.mark_borrowed(22, false);
        assert_eq!(
            p.take_notified(),
            1 << 22,
            "an external wake was parked in the low-priority lane"
        );
    }

    #[test]
    fn a_yield_marker_left_behind_cannot_demote_a_later_wake() {
        let _g = wake_lock();
        let p = page();
        let stale = waker_for(&p, 23);
        let live = waker_for(&p, 24);
        p.take_notified();
        p.mark_borrowed(24, true);

        // `end_voluntary_yield` never ran: the poll was abandoned between the
        // two calls (oops containment). Unkeyed, this CPU would answer
        // "voluntary" to every external wake it raised from here on.
        crate::runtime::begin_voluntary_yield(Arc::as_ptr(&stale) as usize);
        live.wake_by_ref();

        p.mark_borrowed(24, false);
        assert_eq!(p.take_notified(), 1 << 24);
        crate::runtime::end_voluntary_yield();
    }

    #[test]
    fn a_wake_for_a_finished_task_never_reaches_its_page() {
        let _g = wake_lock();
        let p = page();
        let flag = Arc::new(AtomicBool::new(false));
        p.initialize(25);
        let w = Arc::new(p.make_waker(25, &flag));
        p.take_notified();

        w.drop_by_ref();
        assert_eq!(p.peek().1, 1 << 25);
        // The `dropped` flag is shared with `Task::poll`, which returns Ready
        // without entering the future once it is set; a second retire must not
        // look like a second completion.
        w.drop_by_ref();

        w.wake_by_ref();
        assert_eq!(p.take_notified(), 0);
        assert_eq!(p.take_yielded(), 0);
    }

    // ── parking a snapshot the generator is still working through ─────────

    #[test]
    fn parking_a_wake_puts_it_back_where_everyone_can_read_it() {
        let p = page();
        for i in [3, 9, 40] {
            p.initialize(i);
        }
        let taken = p.take_notified();
        assert_eq!(taken, (1 << 3) | (1 << 9) | (1 << 40));
        // The generator hands out the lowest and keeps the rest in a local of
        // a coroutine nobody else can read. Everything that answers "is there
        // work on this CPU" reads the page, so the rest has to go back there.
        p.mark_borrowed(3, true);
        assert!(
            !p.has_notified(),
            "the backlog was still visible by accident"
        );
        p.park_notified(taken & !(1 << 3));
        assert!(p.has_notified());
        assert_eq!(p.peek().0, (1 << 9) | (1 << 40));
    }

    #[test]
    fn reclaiming_takes_back_only_what_was_parked() {
        let p = page();
        let parked = (1 << 9) | (1 << 40);
        p.park_notified(parked);
        // A wake published by another CPU while we were away belongs to the
        // next pass, not to the snapshot we are working through: reclaiming
        // the whole lane would take it out of the page on a decision that
        // predates it.
        p.notify(12);
        assert_eq!(p.reclaim_notified(parked), parked);
        assert_eq!(p.peek().0, 1 << 12, "a newer wake was swallowed");
    }

    /// The voluntary twin of the test above, which had no test of its own.
    ///
    /// `reclaim_yielded` is the claim, not a scan: what it returns is handed
    /// to an executor. Asking for a bit the lane does not hold has to come
    /// back empty-handed, or the cursor polls a task nobody woke -- and the
    /// slot it polls is whichever one the cursor happened to name, so the
    /// damage is not even confined to a task that is sleeping on purpose.
    #[test]
    fn reclaiming_a_yield_takes_back_only_what_the_lane_still_holds() {
        let p = page();
        p.mark_yielded(9);
        let asked = (1 << 9) | (1 << 40);
        assert_eq!(
            p.reclaim_yielded(asked),
            1 << 9,
            "it claimed slot 40, whose yield was never published"
        );
        // And the same rule the urgent lane follows about a newer arrival.
        p.mark_yielded(12);
        p.mark_yielded(40);
        assert_eq!(p.reclaim_yielded(1 << 40), 1 << 40);
        assert_eq!(p.peek_lanes().1, 1 << 12, "a newer yield was swallowed");
    }

    #[test]
    fn a_slot_retired_while_its_wake_was_parked_does_not_come_back() {
        let p = page();
        let parked = (1 << 9) | (1 << 40);
        p.park_notified(parked);
        p.mark_dropped(40);
        // Same rule `take_notified` applies: a completed future is never
        // handed to an executor, whichever lane its wake was sitting in.
        assert_eq!(p.reclaim_notified(parked), 1 << 9);
        assert_eq!(p.peek().0, 0);
    }

    /// The urgent twin of the test below it, which had no test of its own.
    ///
    /// The asymmetry mattered: the lane an external wake lands in is
    /// `notified`, so this is the reclaim on the path a sleeper's timer takes,
    /// and dropping the bit here is the "left the task asleep forever" the
    /// comment in `take_notified` is about. A voluntary yield that goes
    /// missing costs a timeslice; an external wake that goes missing is a task
    /// nothing will ever wake again.
    #[test]
    fn an_urgent_wake_for_a_borrowed_slot_is_deferred_and_not_dropped() {
        let p = page();
        let parked = (1 << 9) | (1 << 40);
        p.park_notified(parked);
        p.mark_borrowed(40, true);
        assert_eq!(p.reclaim_notified(parked), 1 << 9);
        assert_eq!(p.peek().0, 1 << 40, "the deferred wake was thrown away");
        // And it survives to the pass after the borrow goes away, which is the
        // whole point of re-publishing it.
        p.mark_borrowed(40, false);
        assert_eq!(p.reclaim_notified(1 << 40), 1 << 40);
    }

    #[test]
    fn a_slot_borrowed_while_its_wake_was_parked_keeps_it_published() {
        let p = page();
        let parked = (1 << 9) | (1 << 40);
        p.park_yielded(parked);
        // Another CPU stole it and is polling it. The wake is deferred, not
        // dropped — discarding it here left the task asleep forever.
        p.mark_borrowed(40, true);
        assert_eq!(p.reclaim_yielded(parked), 1 << 9);
        assert_eq!(p.peek().0, 1 << 40, "the deferred wake was thrown away");
    }

    /// El gemelo de `a_slot_whose_bit_a_peer_took_first_is_not_handed_out`
    /// (en `task_collection`) para el carril de cesion voluntaria: `schedule`
    /// elige un hueco sin el cerrojo de la pagina, asi que entre elegirlo y
    /// reclamar su bit el bit puede haber volado. Reportar 0 es la unica
    /// respuesta segura, y el bit se consume: dejarlo publicado lo repartiria
    /// otra vez a una tarea que el par ya esta sondeando.
    #[test]
    fn a_yield_whose_bit_a_peer_took_first_is_reported_as_nothing() {
        let p = page();
        p.park_yielded(1 << 11);
        steal_next_reclaim();
        assert_eq!(p.reclaim_yielded(1 << 11), 0);
        assert_eq!(p.peek().1, 0, "el bit se quedo publicado");
        // Y la inyeccion es de un solo uso, que es lo que la hace util: el
        // reclamo siguiente es el normal y devuelve el bit.
        p.park_yielded(1 << 11);
        assert_eq!(p.reclaim_yielded(1 << 11), 1 << 11);
    }

    #[test]
    fn parking_nothing_is_not_a_wake() {
        let p = page();
        p.park_notified(0);
        p.park_yielded(0);
        assert_eq!(p.peek(), (0, 0, 0));
        assert_eq!(p.reclaim_notified(0), 0);
        assert_eq!(p.reclaim_yielded(0), 0);
    }

    // ── handing a task back: the wake that was deferred while it ran ───────
    //
    // `take_notified`/`take_yielded` defer a wake that lands on a borrowed
    // slot, and `has_ready` masks `borrowed` out, so while a task is checked
    // out every reader agrees there is nothing to do. Releasing the borrow is
    // what makes it work again — and under work stealing the CPU doing the
    // releasing is not the CPU that owns the queue.

    /// Install the recording sender and put `owner` in (or out of) the
    /// sleeping mask. Returns the shared lock, so the sender cannot be swapped
    /// out from under the test by `runtime`'s own resched tests.
    fn owner_asleep(owner: u8, asleep: bool) -> std::sync::MutexGuard<'static, ()> {
        let guard = wake_lock();
        KICKED.store(0, Ordering::SeqCst);
        for cpu in 0..8 {
            crate::runtime::set_cpu_sleeping(cpu, false);
        }
        crate::runtime::set_cpu_sleeping(owner as usize, asleep);
        crate::runtime::set_resched_ipi_sender(record_kick);
        guard
    }

    static KICKED: AtomicU64 = AtomicU64::new(0);

    fn record_kick(cpu: usize) {
        if cpu < 64 {
            KICKED.fetch_or(1u64 << cpu, Ordering::SeqCst);
        }
    }

    fn kicked() -> u64 {
        KICKED.load(Ordering::SeqCst)
    }

    /// El `Woke` es por donde pasan TODOS los despertares de verdad: el
    /// ejecutor no llama a `WakerRef::wake_by_ref`, construye un
    /// `core::task::Waker` con `woke::waker_ref` y se lo da al futuro. Si ese
    /// puente no acabara en el mismo sitio que la llamada directa, todo lo que
    /// miden los tests de esta pagina seria un camino que nadie recorre.
    #[test]
    fn the_woke_bridge_lands_on_the_same_wake_as_the_direct_call() {
        let _g = wake_lock();
        let p = page();
        let w = waker_for(&p, 5);
        p.take_notified();
        let waker = woke::waker_ref(&w);
        waker.wake_by_ref();
        assert_eq!(p.peek().0, 1 << 5, "el puente no publico el despertar");
        assert_eq!(p.take_notified(), 1 << 5);
    }

    /// El registro de patadas de estos tests es un `u64`, y `1u64 << 64` es un
    /// panico en debug: una CPU fuera de su alcance se descarta, de modo que
    /// un `owner_cpu` alto (el campo es un `u8`) no tumba el test en vez de
    /// fallarlo.
    #[test]
    fn a_kick_for_a_cpu_outside_the_record_is_dropped_and_not_shifted() {
        let _g = wake_lock();
        KICKED.store(0, Ordering::SeqCst);
        record_kick(64);
        record_kick(255);
        assert_eq!(kicked(), 0);
        record_kick(63);
        assert_eq!(kicked(), 1 << 63);
        KICKED.store(0, Ordering::SeqCst);
    }

    /// A thread born on CPU 3 and pinned to CPU 5: its wake goes straight to
    /// CPU 5 (and marks CPU 3 as holding a stranded task for 5's rescue
    /// scan) instead of waking CPU 3 only for it to refuse and forward.
    #[test]
    fn a_wake_the_owner_must_refuse_goes_straight_to_an_allowed_cpu() {
        let _g = owner_asleep(3, true);
        crate::runtime::set_cpu_sleeping(5, true);
        let ready = crate::runtime::set_executor_ready_mask_for_test(0xff);
        crate::runtime::clear_stranded_for_test();
        let p = WakerPage::new(3);
        let mask = Arc::new(core::sync::atomic::AtomicU64::new(1 << 5));
        let w = Arc::new(
            waker_for(&p, 7)
                .as_ref()
                .clone()
                .with_affinity(Some(mask.clone())),
        );
        p.take_notified();
        w.wake_by_ref();
        assert_eq!(p.peek().0, 1 << 7, "the wake was not published on the page");
        assert_eq!(
            kicked(),
            1 << 5,
            "the allowed CPU was not kicked, or the owner was"
        );
        assert_eq!(crate::runtime::stranded_mask_for_test() & (1 << 3), 1 << 3);

        // Widen the mask to include the owner: back to the ordinary wake.
        mask.store((1 << 3) | (1 << 5), Ordering::SeqCst);
        KICKED.store(0, Ordering::SeqCst);
        p.take_notified();
        w.wake_by_ref();
        assert_eq!(kicked(), 1 << 3, "an owner the mask allows was not woken");

        crate::runtime::set_cpu_sleeping(5, false);
        crate::runtime::clear_stranded_for_test();
        crate::runtime::set_executor_ready_mask_for_test(ready);
    }

    #[test]
    fn giving_back_a_stolen_task_wakes_the_halted_owner() {
        let _g = owner_asleep(3, true);
        let p = WakerPage::new(3);
        let w = waker_for(&p, 9);
        p.take_notified();
        // CPU 3's task is being polled somewhere else; a wake lands and is
        // deferred, so CPU 3's own look found nothing and it halted.
        p.mark_borrowed(9, true);
        p.notify(9);
        assert_eq!(p.take_notified(), 0, "a borrowed slot was handed out");

        // The thief finishes the poll and hands the task back. Nothing else
        // will tell CPU 3, and the task is runnable right now.
        w.mark_borrowed(false);
        assert_eq!(kicked(), 1 << 3, "the owner was left halted");
    }

    #[test]
    fn a_voluntary_yield_deferred_by_the_steal_wakes_the_owner_too() {
        let _g = owner_asleep(2, true);
        let p = WakerPage::new(2);
        let w = waker_for(&p, 4);
        p.take_notified();
        p.mark_borrowed(4, true);
        // The other lane is deferred by exactly the same rule, and a stolen
        // task that yields is how a CPU-bound thread gives its slice back.
        p.mark_yielded(4);

        w.mark_borrowed(false);
        assert_eq!(kicked(), 1 << 2);
    }

    #[test]
    fn handing_back_a_task_nobody_woke_interrupts_nobody() {
        let _g = owner_asleep(3, true);
        let p = WakerPage::new(3);
        let w = waker_for(&p, 9);
        p.take_notified();
        p.mark_borrowed(9, true);

        // A poll that returned Pending with no wake pending is the common
        // case by far. Kicking here would put an IPI on every single one.
        w.mark_borrowed(false);
        assert_eq!(kicked(), 0);
    }

    #[test]
    fn a_finished_task_does_not_get_its_owner_woken() {
        let _g = owner_asleep(3, true);
        let p = WakerPage::new(3);
        let w = waker_for(&p, 9);
        p.take_notified();
        p.mark_borrowed(9, true);
        // A stale waker re-notifying a completed task is the race `Task::poll`
        // guards with `finish`; the bit is set but there is nothing to run.
        p.notify(9);
        p.mark_dropped(9);

        w.mark_borrowed(false);
        assert_eq!(kicked(), 0, "a dead task woke a CPU");
    }

    #[test]
    fn an_owner_that_is_not_halted_is_not_interrupted() {
        let _g = owner_asleep(3, false);
        let p = WakerPage::new(3);
        let w = waker_for(&p, 9);
        p.take_notified();
        p.mark_borrowed(9, true);
        p.notify(9);

        // A CPU that is executing reaches its own `take_task` without an
        // interrupt. This is also what makes the un-stolen case free: the
        // releasing CPU is the owner, and it is never in the sleeping mask.
        w.mark_borrowed(false);
        assert_eq!(kicked(), 0);
    }

    #[test]
    fn taking_a_task_out_never_kicks() {
        let _g = owner_asleep(3, true);
        let p = WakerPage::new(3);
        let w = waker_for(&p, 9);
        // The slot is notified from `initialize` and never taken, so the
        // pending-wake test would say yes — checking out a task must not ask.
        w.mark_borrowed(true);
        assert_eq!(kicked(), 0);
        assert!(p.is_borrowed(9));
    }

    #[test]
    fn the_pending_wake_test_answers_for_one_slot_and_not_its_neighbours() {
        let p = page();
        p.notify(30);
        assert!(p.has_pending_wake(30));
        assert!(!p.has_pending_wake(29));
        assert!(!p.has_pending_wake(31));
        // Both lanes count, and `dropped` blocks either.
        let q = page();
        q.mark_yielded(30);
        assert!(q.has_pending_wake(30));
        q.mark_dropped(30);
        assert!(!q.has_pending_wake(30));
        // A borrow does not: the one caller is releasing that very borrow, so
        // it would answer no to every question it asks.
        let r = page();
        r.notify(30);
        r.mark_borrowed(30, true);
        assert!(r.has_pending_wake(30));
    }

    /// Rows for the bitmap above, and for the wake path that drives it.
    ///
    /// Every lane is a `u64` behind SeqCst atomics, so each row is one or a
    /// handful of uncontended `lock`-prefixed RMWs on one cacheline: these are
    /// the figures to compare a *number of wakes* against, not a lock cost.
    /// Four things they do not model, all of them listed because each one would
    /// otherwise make a kernel figure look cheaper than it is:
    ///
    ///  * **Uncontended.** One host thread owns the line for the whole run. On
    ///    hardware a cross-CPU wake takes the line off its owner, and that
    ///    transfer, not the RMW, is what a wake costs.
    ///  * **No IPI.** `cpu_id()` is 0 on the host and these pages are owned by
    ///    CPU 0, so `request_resched`'s self-IPI is skipped by the code itself,
    ///    and no sender is registered anyway. The rows carry the bookkeeping
    ///    around the kick, never the kick.
    ///  * **Coalesced.** `request_resched` only counts and kicks on the 0 -> 1
    ///    transition of this CPU's `NEED_RESCHED` bit. After the first
    ///    iteration of a wake row the bit is up and stays up, so the figure is
    ///    the *coalesced* wake. `a_wake_and_the_trap_that_consumes_it` is the
    ///    paired row that pays the transition every time.
    ///  * **Test profile.** `debug_assert!(offset < 64)` is in every figure
    ///    here and in none of the kernel's.
    /// El sello de despertar se CONSUME al servirlo, y solo lo pone el primer
    /// despertar de una tanda.
    ///
    /// Las dos mitades son la misma propiedad vista desde cada punta. Si
    /// `take_wake_stamp` leyera sin limpiar, el siguiente reparto del mismo
    /// hueco volveria a cobrar el sello viejo: una espera contada dos veces, y
    /// la segunda con el reloj de otro momento, o sea una latencia inventada.
    /// Si `stamp_wake` pisara el sello existente, el que se mediria seria el
    /// ULTIMO despertar y no la espera entera, que es lo que se busca.
    #[test]
    fn el_sello_de_despertar_se_consume_al_servirlo() {
        let page = WakerPage::new(0);
        let primero = crate::runtime::pack_wake_stamp(0, 4_000);
        let segundo = crate::runtime::pack_wake_stamp(0, 9_000);

        page.stamp_wake(3, primero);
        // Segundo despertar de la misma tanda: no pisa al primero.
        page.stamp_wake(3, segundo);
        assert_eq!(
            page.take_wake_stamp(3),
            primero,
            "lo que se mide es la espera entera, desde el primer despertar"
        );
        // Y una vez servido no queda nada que volver a cobrar.
        assert_eq!(
            page.take_wake_stamp(3),
            0,
            "un sello servido dos veces es una latencia inventada"
        );

        // Un hueco reutilizado no hereda el sello del anterior ocupante, por
        // ninguno de los dos caminos que lo reciclan.
        page.stamp_wake(3, primero);
        page.initialize(3);
        assert_eq!(page.take_wake_stamp(3), 0, "initialize limpia el sello");
        page.stamp_wake(3, primero);
        page.clear(3);
        assert_eq!(page.take_wake_stamp(3), 0, "clear limpia el sello");
    }

    #[cfg(test)]
    mod benches {
        use super::*;
        use test::{black_box, Bencher};

        // There is no `#[inline(never)]` control row in this module, and the
        // one that was here has been deleted rather than kept as a bound.
        // It measured 0.49 ns and three of the rows below it came out
        // *cheaper* -- `claim_nothing` at 0.37 ns, `ask_whether_one_slot_is_
        // checked_out` at 0.44 -- because a control that must not be inlined
        // pays a `call` and a `ret` that these functions, which the compiler
        // does inline, never pay. A floor that reads above the rows it is
        // supposed to bound is not evidence of anything. What bounds this
        // family is its own ordering: a SeqCst *load* on x86-64 is a plain
        // `mov`, which is the sub-nanosecond end, and a SeqCst *read-modify-
        // write* is a `lock`-prefixed instruction, which is the ~8 ns end.
        // Every figure here is one or the other, times how many.

        // ── publishing one slot ────────────────────────────────────────────

        #[bench]
        fn publish_an_urgent_wake(b: &mut Bencher) {
            let p = page();
            b.iter(|| p.notify(black_box(17)));
        }

        #[bench]
        fn publish_a_voluntary_yield(b: &mut Bencher) {
            let p = page();
            b.iter(|| p.mark_yielded(black_box(17)));
        }

        #[bench]
        fn check_a_slot_out(b: &mut Bencher) {
            let p = page();
            b.iter(|| p.mark_borrowed(black_box(17), black_box(true)));
        }

        #[bench]
        fn hand_a_slot_back(b: &mut Bencher) {
            let p = page();
            b.iter(|| p.mark_borrowed(black_box(17), black_box(false)));
        }

        #[bench]
        fn mark_a_slot_dropped(b: &mut Bencher) {
            let p = page();
            b.iter(|| p.mark_dropped(black_box(17)));
        }

        /// Four lanes written, which is what a slot costs to hand out.
        #[bench]
        fn initialise_a_slot(b: &mut Bencher) {
            let p = page();
            b.iter(|| p.initialize(black_box(17)));
        }

        /// Four lanes written, which is what retiring one costs.
        #[bench]
        fn clear_a_slot(b: &mut Bencher) {
            let p = page();
            b.iter(|| p.clear(black_box(17)));
        }

        // ── reading ────────────────────────────────────────────────────────

        #[bench]
        fn ask_whether_one_slot_is_checked_out(b: &mut Bencher) {
            let p = page();
            p.mark_borrowed(17, true);
            b.iter(|| p.is_borrowed(black_box(17)));
        }

        #[bench]
        fn ask_whether_the_page_has_work(b: &mut Bencher) {
            let p = page();
            p.notify(17);
            b.iter(|| p.has_notified());
        }

        #[bench]
        fn ask_whether_one_slot_has_a_wake(b: &mut Bencher) {
            let p = page();
            p.notify(17);
            b.iter(|| p.has_pending_wake(black_box(17)));
        }

        #[bench]
        fn snapshot_the_page_for_diagnostics(b: &mut Bencher) {
            let p = page();
            p.notify(17);
            b.iter(|| p.peek());
        }

        // ── draining a lane ────────────────────────────────────────────────

        /// The common case by a wide margin: the generator asks and the lane
        /// is empty. Three loads and a swap, whatever the page holds.
        #[bench]
        fn drain_an_empty_urgent_lane(b: &mut Bencher) {
            let p = page();
            b.iter(|| p.take_notified());
        }

        /// One wake in the lane, republished each round so the row measures
        /// the same thing every iteration.
        #[bench]
        fn drain_one_urgent_wake(b: &mut Bencher) {
            let p = page();
            b.iter(|| {
                p.notify(black_box(17));
                p.take_notified()
            });
        }

        /// A full page: 64 wakes come out in one swap, which is the whole
        /// point of the bitmap. Read this against
        /// `drain_one_urgent_wake` — the difference is what 63 extra tasks
        /// cost to *collect* (the per-task work is the poll, elsewhere).
        #[bench]
        fn drain_a_full_page_of_urgent_wakes(b: &mut Bencher) {
            let p = page();
            b.iter(|| {
                for i in 0..64 {
                    p.notify(black_box(i));
                }
                p.take_notified()
            });
        }

        /// The deferral path: the wake lands on a slot an executor holds, so
        /// `take_notified` has to publish it again instead of reporting it.
        /// This is the extra RMW that stopped wakes being lost under stealing.
        #[bench]
        fn drain_a_wake_that_has_to_be_deferred(b: &mut Bencher) {
            let p = page();
            p.mark_borrowed(17, true);
            b.iter(|| {
                p.notify(black_box(17));
                p.take_notified()
            });
        }

        #[bench]
        fn drain_an_empty_voluntary_lane(b: &mut Bencher) {
            let p = page();
            b.iter(|| p.take_yielded());
        }

        #[bench]
        fn drain_the_dropped_lane(b: &mut Bencher) {
            let p = page();
            b.iter(|| p.take_dropped());
        }

        /// What the collection cursor actually does per handout: claim exactly
        /// the one bit it chose and leave the rest of the lane published.
        #[bench]
        fn claim_exactly_one_published_wake(b: &mut Bencher) {
            let p = page();
            let bit = 1u64 << 17;
            b.iter(|| {
                p.notify(black_box(17));
                p.reclaim_notified(black_box(bit))
            });
        }

        /// The same call with nothing to claim, which is the early return the
        /// cursor takes whenever its chosen lane came up empty.
        #[bench]
        fn claim_nothing(b: &mut Bencher) {
            let p = page();
            b.iter(|| p.reclaim_notified(black_box(0)));
        }

        #[bench]
        fn park_a_snapshot_back_in_the_lane(b: &mut Bencher) {
            let p = page();
            let mask = 1u64 << 17;
            b.iter(|| p.park_notified(black_box(mask)));
        }

        // ── the wake path ──────────────────────────────────────────────────
        //
        // These go through `WakerRef`, which is what the kernel's `Waker`
        // actually calls, so they also pay the runtime's reschedule
        // bookkeeping. They touch that runtime's globals, hence the lock the
        // tests in this crate use.

        fn waker() -> (Arc<WakerPage>, Arc<AtomicBool>, WakerRef) {
            let p = page();
            let dropped = Arc::new(AtomicBool::new(false));
            let w = p.make_waker(17, &dropped);
            p.initialize(17);
            (p, dropped, w)
        }

        /// A wake from outside for a task nobody is polling: the one the
        /// kernel raises from a timer, a futex release or net RX.
        #[bench]
        fn an_external_wake(b: &mut Bencher) {
            let _g = crate::runtime::resched_test_lock();
            let (_p, _d, w) = waker();
            b.iter(|| w.wake_by_ref());
        }

        /// The same wake for a task already checked out to an executor: the
        /// cheap kick, with no preemption request attached.
        #[bench]
        fn an_external_wake_for_a_task_being_polled(b: &mut Bencher) {
            let _g = crate::runtime::resched_test_lock();
            let (p, _d, w) = waker();
            p.mark_borrowed(17, true);
            b.iter(|| w.wake_by_ref());
        }

        /// `sched_yield(2)`: a self-wake from inside the task's own poll, with
        /// the voluntary marker up, which files it in the low-priority lane.
        /// The marker is published once outside the loop because that is where
        /// `YieldFuture` publishes it too — per poll, not per wake.
        #[bench]
        fn a_voluntary_yield_self_wake(b: &mut Bencher) {
            let _g = crate::runtime::resched_test_lock();
            let (p, _d, w) = waker();
            p.mark_borrowed(17, true);
            crate::runtime::begin_voluntary_yield(&w as *const WakerRef as usize);
            b.iter(|| w.wake_by_ref());
            crate::runtime::end_voluntary_yield();
        }

        /// Releasing a borrow with nothing waiting: the lifecycle lock, a
        /// dropped-flag load, one RMW and the pending-wake question.
        #[bench]
        fn release_a_borrow_with_no_wake_waiting(b: &mut Bencher) {
            let _g = crate::runtime::resched_test_lock();
            let (p, _d, w) = waker();
            p.take_notified();
            b.iter(|| w.mark_borrowed(black_box(false)));
        }

        /// Releasing a borrow that a wake landed on while it was held — the
        /// case that goes on to kick a halted owner.
        #[bench]
        fn release_a_borrow_a_wake_is_waiting_on(b: &mut Bencher) {
            let _g = crate::runtime::resched_test_lock();
            let (p, _d, w) = waker();
            p.notify(17);
            b.iter(|| w.mark_borrowed(black_box(false)));
        }

        /// What a `Waker` clone costs: three `Arc` bumps, which is what the
        /// kernel pays every time a future stores the waker it was polled
        /// with.
        #[bench]
        fn clone_a_waker(b: &mut Bencher) {
            let (_p, _d, w) = waker();
            b.iter(|| black_box(w.clone()));
        }

        /// Retiring a task. One-shot by construction (`dropped` latches), so
        /// the first iteration does the work and the rest measure the early
        /// return — which is the honest figure for every repeat drop, and is
        /// why the row is named for the check rather than the drop.
        #[bench]
        fn the_dropped_latch_turning_a_second_drop_away(b: &mut Bencher) {
            let (_p, _d, w) = waker();
            b.iter(|| w.drop_by_ref());
        }

        /// A wake and the trap that consumes it, which is the only way to pay
        /// `request_resched`'s 0 -> 1 transition on every iteration. The pair
        /// is what one wake-up preemption really costs; the single-sided rows
        /// above are its coalesced steady state.
        #[bench]
        fn a_wake_and_the_trap_that_consumes_it(b: &mut Bencher) {
            let _g = crate::runtime::resched_test_lock();
            let (_p, _d, w) = waker();
            b.iter(|| {
                w.wake_by_ref();
                crate::runtime::take_need_resched()
            });
        }
    }
}
