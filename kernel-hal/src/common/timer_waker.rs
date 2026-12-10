//! Cancellable timer wake-ups for futures that block on I/O.
//!
//! [`timer_set`](crate::timer::timer_set) is fire-and-forget: it takes an owned
//! callback and hands back no handle, so a future that arms a fallback deadline
//! (poll/epoll/select backstops, TTY reads, socket waits) has no way to say
//! "never mind" when the I/O it was waiting for arrives first. Leaving those
//! callbacks to fire on their own is not harmless: each one owns a cloned
//! [`Waker`], so a task that completed and was freed still gets woken through a
//! stale waker minutes later — the use-after-free class of bug that
//! `docs/README-crash-repro.md` traces back to exactly this shape.
//!
//! A [`TimerWakerSlot`] is that missing handle. The armed callback and the slot
//! share one refcounted cell; cancelling flips a flag and **drops the waker**,
//! so a timer that still fires finds nothing to do. That is what makes a
//! cancel safe from `Drop` and against a fire on another CPU. The cancel then
//! also takes the timer out of the heap ([`crate::timer::timer_cancel`]),
//! which is only about cost: a dead timer left there still interrupts its CPU
//! at a deadline nobody waits for, and every timed wait that ends early left
//! one.
//!
//! Callers keep an `Option<TimerWakerSlot>` in their future and drive it with
//! [`ensure_timer_waker`] (arm, or refresh the waker if the same deadline is
//! already armed) and [`kill_timer_waker`] (cancel; idempotent). Dropping the
//! slot cancels too, so a future that forgets to cancel in its own `Drop` still
//! cannot leave a stale waker behind.

use alloc::alloc::{alloc, Layout};
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::{Context, Waker};
use core::time::Duration;

use lock::Mutex;

/// The owned callback [`crate::timer::timer_set`] takes.
type TimerCallback = Box<dyn FnOnce(Duration) + Send + Sync>;

/// Fallible `Box::new` for a timer callback. A full kernel heap used to panic
/// here on a ~96-byte `Arc`+`Box` inside `epoll_pwait` (Ollama pulling a
/// multi-GB model into tmpfs until the buddy was gone).
fn try_box_timer_callback<F: FnOnce(Duration) + Send + Sync + 'static>(
    f: F,
) -> Option<TimerCallback> {
    let layout = Layout::new::<F>();
    if layout.size() == 0 {
        return Some(Box::new(f));
    }
    // SAFETY: layout is for `F`; null means OOM.
    let raw = unsafe { alloc(layout) as *mut F };
    if raw.is_null() {
        return None;
    }
    // SAFETY: raw is allocated for one `F` and not yet initialized.
    unsafe {
        raw.write(f);
        Some(Box::from_raw(raw))
    }
}

/// State shared between the armed timer callback and the owner's slot.
struct TimerWakerInner {
    /// Deadline this cell was armed for. Lets [`ensure_timer_waker`] recognise
    /// a re-poll that wants the same wake-up and refresh the waker in place
    /// instead of arming a second timer for the same instant.
    deadline: Duration,
    /// Set by whichever side gets there first: the owner cancelling, or the
    /// callback firing. One-way, so a fire and a cancel can race and exactly
    /// one of them wins.
    done: AtomicBool,
    /// The waker to fire. Taken on fire, dropped on cancel — never left behind
    /// pointing at a task that may already be gone.
    waker: Mutex<Option<Waker>>,
}

impl TimerWakerInner {
    /// Neuter the armed callback: mark the cell done and drop the waker.
    ///
    /// Idempotent, and safe from `Drop`.
    fn cancel(&self) {
        // Mark done first: a callback firing concurrently on another CPU then
        // sees `done` already set and returns without touching the waker.
        self.done.store(true, Ordering::SeqCst);
        // Drop the waker even if the callback won the race and already took
        // it — `take` on `None` is fine, and this is what guarantees no stale
        // waker outlives the future.
        *self.waker.lock() = None;
    }
}

/// A live timer wake-up that its owner can cancel.
///
/// Dropping the slot cancels it. The armed callback keeps its own reference to
/// the shared cell, so a timer that cannot be taken out of the heap finds
/// nothing left to wake.
pub struct TimerWakerSlot {
    inner: Arc<TimerWakerInner>,
    /// The timer itself, where it can be taken out of the heap: cancelling
    /// then also spares the CPU the interrupt at a deadline nobody waits for.
    timer: Option<crate::deadline::TimerId>,
}

impl TimerWakerSlot {
    /// The deadline this slot was armed for.
    pub fn deadline(&self) -> Duration {
        self.inner.deadline
    }

    /// Whether the timer has already fired or been cancelled.
    pub fn is_done(&self) -> bool {
        self.inner.done.load(Ordering::SeqCst)
    }
}

impl Drop for TimerWakerSlot {
    /// Cancel on the way out.
    ///
    /// Every owner is *also* expected to call [`kill_timer_waker`] explicitly —
    /// it says what it means, and it empties the slot — but whether a timer
    /// still points at a task is not really the owner's decision to make, and
    /// getting it wrong is a use-after-free rather than a missed wake-up. Ten
    /// futures across four crates park a slot in a field; this makes the
    /// eleventh safe by construction.
    fn drop(&mut self) {
        // A timer that already ran is out of the heap: nothing to look for.
        let pending = !self.is_done();
        self.inner.cancel();
        if pending {
            if let Some(timer) = self.timer {
                crate::timer::timer_cancel(timer);
            }
        }
    }
}

/// Ensure `slot` holds a live wake-up for `deadline`, registering `cx`'s waker.
///
/// Returns `false` when the heap cannot hold the timer cell / callback: the
/// slot is left empty and the caller must not sleep forever waiting on it
/// (epoll/poll answer `ENOMEM`; other waits re-wake and retry).
///
/// - Slot already armed for this exact deadline and still live: the stored
///   waker is replaced with `cx`'s. A future may be polled by a different task
///   context than the one that armed the timer, so refreshing is what keeps the
///   wake-up pointed at whoever is actually waiting.
/// - Slot empty, already fired, or armed for a *different* deadline: the old
///   one is cancelled and a fresh timer is armed.
#[track_caller]
pub fn ensure_timer_waker(
    slot: &mut Option<TimerWakerSlot>,
    deadline: Duration,
    cx: &Context<'_>,
) -> bool {
    // Which line armed it, for `/proc/perf/kernel` "timer why".
    let site = core::panic::Location::caller();
    ensure_timer_waker_with(slot, deadline, cx.waker(), site, |deadline, callback| {
        crate::timer::timer_set_cancellable(deadline, callback)
    })
}

/// [`ensure_timer_waker`] for a wrapper that knows better than its own
/// caller who asked: the wait is counted under `site` in "timer why".
pub fn ensure_timer_waker_at(
    slot: &mut Option<TimerWakerSlot>,
    deadline: Duration,
    cx: &Context<'_>,
    site: &'static core::panic::Location<'static>,
) -> bool {
    ensure_timer_waker_with(slot, deadline, cx.waker(), site, |deadline, callback| {
        crate::timer::timer_set_cancellable(deadline, callback)
    })
}

/// The decision behind [`ensure_timer_waker`], with the timer handed in.
///
/// `arm` gets the deadline and the callback a real `timer_set` would own. The
/// only reason this is a parameter is that the interesting behaviour here is
/// *when the callback runs relative to the rest of this function*, and a test
/// that cannot hold the callback cannot ask that question at all.
fn ensure_timer_waker_with(
    slot: &mut Option<TimerWakerSlot>,
    deadline: Duration,
    waker: &Waker,
    site: &'static core::panic::Location<'static>,
    arm: impl FnOnce(Duration, TimerCallback) -> Option<crate::deadline::TimerId>,
) -> bool {
    if let Some(existing) = slot.as_ref() {
        if !existing.is_done() && existing.inner.deadline == deadline {
            // Clone before taking the cell's lock: cloning a waker runs the
            // task's own code, and this lock is also taken from IRQ context.
            let fresh = waker.clone();
            *existing.inner.waker.lock() = Some(fresh);
            // The armed callback may have fired between the `is_done` above
            // and that store. It runs exactly once and takes whatever waker it
            // finds, so if it took the *old* one, the waker just stored sits in
            // a cell no timer will ever visit again: nothing re-polls this
            // future, and the `poll`/`read`/`semop` waiting on it hangs for
            // good instead of timing out. Deliver the wake here instead.
            if existing.is_done() {
                let orphan = existing.inner.waker.lock().take();
                if let Some(orphan) = orphan {
                    orphan.wake();
                }
            }
            return true;
        }
        // Fired, cancelled, or armed for another instant: let it go.
        kill_timer_waker(slot);
    }

    let Ok(inner) = Arc::try_new(TimerWakerInner {
        deadline,
        done: AtomicBool::new(false),
        waker: Mutex::new(Some(waker.clone())),
    }) else {
        return false;
    };
    let fired = inner.clone();
    let Some(callback) = try_box_timer_callback(move |_now: Duration| {
        // Lost the race against a cancel (or a duplicate fire): the waker
        // is already gone and the owner is no longer interested.
        if fired.done.swap(true, Ordering::SeqCst) {
            return;
        }
        crate::timer_why::note_location(site);
        // Take the waker out from under the lock before waking: `wake`
        // runs scheduler code (and this callback runs in timer-IRQ
        // context), so holding this cell's lock across it would widen the
        // window for no reason.
        let waker = fired.waker.lock().take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }) else {
        return false;
    };
    let timer = arm(deadline, callback);
    *slot = Some(TimerWakerSlot { inner, timer });
    true
}

/// Cancel the wake-up in `slot`, if any, and empty the slot.
///
/// Idempotent and safe from `Drop`. After this returns, the armed callback (if
/// it has not run yet) is guaranteed to be a no-op and to hold no `Waker`, so
/// the task it referred to can be freed.
pub fn kill_timer_waker(slot: &mut Option<TimerWakerSlot>) {
    // The cancelling is `TimerWakerSlot`'s own `Drop`; taking the slot out of
    // the caller's field is what this function adds.
    drop(slot.take());
}

/// A [`Waker`] the tests can watch — and interrupt.
///
/// Wakers are opaque: nothing in `core` says who was woken, or when. These
/// tests need both, plus one thing more. The window this module has to get
/// right is *inside* `ensure_timer_waker_with`'s refresh, between reading
/// `done` and storing the new waker, and the only work done there is cloning
/// the waker. So the probe can run a hook from its own `clone`, which puts a
/// test exactly where a second CPU's timer IRQ used to be able to land —
/// deterministically, with no threads and no sleeping.
#[cfg(test)]
pub(crate) mod test_waker {
    use alloc::boxed::Box;
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use core::task::{RawWaker, RawWakerVTable, Waker};

    use lock::Mutex;

    pub(crate) struct Probe {
        wakes: AtomicUsize,
        clones: AtomicUsize,
        on_next_clone: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        on_next_drop: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl Probe {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                wakes: AtomicUsize::new(0),
                clones: AtomicUsize::new(0),
                on_next_clone: Mutex::new(None),
                on_next_drop: Mutex::new(None),
            })
        }

        /// How many times this probe's waker has been woken.
        pub(crate) fn wakes(&self) -> usize {
            self.wakes.load(Ordering::SeqCst)
        }

        /// How many times it has been cloned (i.e. parked somewhere).
        pub(crate) fn clones(&self) -> usize {
            self.clones.load(Ordering::SeqCst)
        }

        /// Run `f` once, from inside the next clone of this probe's waker.
        pub(crate) fn interrupt_next_clone(&self, f: Box<dyn FnOnce() + Send>) {
            *self.on_next_clone.lock() = Some(f);
        }

        /// Run `f` once, from inside the next *drop* of this probe's waker,
        /// while it is still there to be taken. Letting go of the waker is
        /// the other half of a cancel, and the order it happens in relative
        /// to the rest of the cancel is the whole of what stops a callback
        /// running on another CPU from taking it.
        pub(crate) fn interrupt_next_drop(&self, f: Box<dyn FnOnce() + Send>) {
            *self.on_next_drop.lock() = Some(f);
        }
    }

    pub(crate) fn waker_of(probe: &Arc<Probe>) -> Waker {
        let data = Arc::into_raw(probe.clone()) as *const ();
        unsafe { Waker::from_raw(RawWaker::new(data, &VTABLE)) }
    }

    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop_raw);

    unsafe fn clone(data: *const ()) -> RawWaker {
        let probe = unsafe { &*(data as *const Probe) };
        probe.clones.fetch_add(1, Ordering::SeqCst);
        unsafe { Arc::increment_strong_count(data as *const Probe) };
        // Out from under the lock before running it: the hook is free to touch
        // this probe again.
        let hook = probe.on_next_clone.lock().take();
        if let Some(hook) = hook {
            hook();
        }
        RawWaker::new(data, &VTABLE)
    }

    unsafe fn wake(data: *const ()) {
        let probe = unsafe { Arc::from_raw(data as *const Probe) };
        probe.wakes.fetch_add(1, Ordering::SeqCst);
    }

    unsafe fn wake_by_ref(data: *const ()) {
        let probe = unsafe { &*(data as *const Probe) };
        probe.wakes.fetch_add(1, Ordering::SeqCst);
    }

    unsafe fn drop_raw(data: *const ()) {
        {
            let probe = unsafe { &*(data as *const Probe) };
            // Out from under the lock, as in `clone`, and before the waker is
            // actually let go: a hook here stands where the other CPU is.
            let hook = probe.on_next_drop.lock().take();
            if let Some(hook) = hook {
                hook();
            }
        }
        unsafe { drop(Arc::from_raw(data as *const Probe)) };
    }
}

#[cfg(test)]
mod tests {
    use super::test_waker::{waker_of, Probe};
    use super::*;
    use alloc::sync::Arc;

    const DL: Duration = Duration::from_millis(50);
    const LATER: Duration = Duration::from_millis(70);

    /// A timer tick. Nothing here reads it.
    const TICK: Duration = Duration::from_millis(50);

    /// Arm `slot`, handing back the callback a real timer would have owned.
    fn arm(
        slot: &mut Option<TimerWakerSlot>,
        deadline: Duration,
        probe: &Arc<Probe>,
    ) -> TimerCallback {
        let mut armed = None;
        assert!(
            ensure_timer_waker_with(
                slot,
                deadline,
                &waker_of(probe),
                core::panic::Location::caller(),
                |asked, callback| {
                    assert_eq!(asked, deadline, "armed for an instant nobody asked for");
                    armed = Some(callback);
                    None
                }
            ),
            "arming the timer must not OOM in these tests"
        );
        armed.expect("no timer was armed")
    }

    /// Re-poll `slot` for `deadline`, asserting that no second timer is armed.
    fn refresh(slot: &mut Option<TimerWakerSlot>, deadline: Duration, probe: &Arc<Probe>) {
        assert!(
            ensure_timer_waker_with(
                slot,
                deadline,
                &waker_of(probe),
                core::panic::Location::caller(),
                |_, _| { panic!("a live slot for the same deadline must not arm a second timer") }
            ),
            "refreshing the timer must not OOM in these tests"
        );
    }

    #[test]
    fn arming_records_the_deadline_and_parks_the_waker() {
        let probe = Probe::new();
        let mut slot = None;
        let _callback = arm(&mut slot, DL, &probe);
        let slot = slot.expect("the slot was left empty");
        assert_eq!(slot.deadline(), DL);
        assert!(!slot.is_done());
        assert_eq!(
            probe.clones(),
            1,
            "the waker is parked, so it is cloned once"
        );
        assert_eq!(probe.wakes(), 0, "nothing has fired yet");
    }

    #[test]
    fn the_timer_firing_wakes_the_waker_and_marks_the_slot_done() {
        let probe = Probe::new();
        let mut slot = None;
        let callback = arm(&mut slot, DL, &probe);
        callback(TICK);
        assert_eq!(probe.wakes(), 1);
        assert!(slot.as_ref().unwrap().is_done());
    }

    #[test]
    fn the_same_deadline_refreshes_in_place_instead_of_arming_a_second_timer() {
        let probe = Probe::new();
        let mut slot = None;
        let _callback = arm(&mut slot, DL, &probe);
        // `refresh` panics if a second timer is armed.
        refresh(&mut slot, DL, &probe);
        assert_eq!(slot.as_ref().unwrap().deadline(), DL);
    }

    #[test]
    fn a_refresh_replaces_the_waker_the_timer_will_wake() {
        let armed_by = Probe::new();
        let polled_by = Probe::new();
        let mut slot = None;
        let callback = arm(&mut slot, DL, &armed_by);
        refresh(&mut slot, DL, &polled_by);
        callback(TICK);
        assert_eq!(polled_by.wakes(), 1, "the task that is actually waiting");
        assert_eq!(armed_by.wakes(), 0, "the one that armed it has moved on");
    }

    /// The reason this module's refresh re-reads `done`.
    ///
    /// The timer fires on another CPU in the instant between the `is_done`
    /// check and the store: it takes the *old* waker and wakes it, and the one
    /// being stored lands in a cell whose timer has already come and gone.
    /// Without the re-read nothing ever wakes it again, which is a `poll`,
    /// `read` or `semop` with a timeout that never returns.
    #[test]
    fn a_timer_that_fires_while_its_waker_is_refreshed_still_wakes_it() {
        let armed_by = Probe::new();
        let polled_by = Probe::new();
        let mut slot = None;
        let callback = arm(&mut slot, DL, &armed_by);

        polled_by.interrupt_next_clone(Box::new(move || callback(TICK)));
        refresh(&mut slot, DL, &polled_by);

        assert_eq!(armed_by.wakes(), 1, "the timer woke whoever it found");
        assert_eq!(polled_by.wakes(), 1, "and the waiter is not left asleep");
        assert!(slot.as_ref().unwrap().is_done());
    }

    #[test]
    fn a_slot_whose_timer_already_fired_is_armed_afresh() {
        let probe = Probe::new();
        let mut slot = None;
        let first = arm(&mut slot, DL, &probe);
        first(TICK);
        let second = arm(&mut slot, DL, &probe);
        assert!(!slot.as_ref().unwrap().is_done(), "the new cell is live");
        second(TICK);
        assert_eq!(probe.wakes(), 2, "once per timer");
    }

    #[test]
    fn a_different_deadline_arms_a_new_timer_and_silences_the_old_one() {
        let probe = Probe::new();
        let mut slot = None;
        let stale = arm(&mut slot, DL, &probe);
        let fresh = arm(&mut slot, LATER, &probe);
        assert_eq!(slot.as_ref().unwrap().deadline(), LATER);

        stale(TICK);
        assert_eq!(probe.wakes(), 0, "the timer for the old instant is a no-op");
        fresh(TICK);
        assert_eq!(probe.wakes(), 1);
    }

    #[test]
    fn a_deadline_one_nanosecond_apart_is_a_different_deadline() {
        let probe = Probe::new();
        let mut slot = None;
        let _stale = arm(&mut slot, DL, &probe);
        let _fresh = arm(&mut slot, DL + Duration::from_nanos(1), &probe);
        assert_eq!(
            slot.as_ref().unwrap().deadline(),
            DL + Duration::from_nanos(1)
        );
    }

    #[test]
    fn cancelling_drops_the_waker_so_a_late_tick_wakes_nobody() {
        let probe = Probe::new();
        let mut slot = None;
        let callback = arm(&mut slot, DL, &probe);
        kill_timer_waker(&mut slot);
        assert!(slot.is_none(), "the owner is left holding nothing");
        callback(TICK);
        assert_eq!(probe.wakes(), 0);
    }

    /// Cancelling has to *drop* the waker, not just mark the cell dead: the
    /// waker is what keeps the task alive, and the armed callback holds the
    /// cell until its deadline comes round however dead it is.
    #[test]
    fn cancelling_releases_the_task_the_waker_pointed_at() {
        let probe = Probe::new();
        let mut slot = None;
        let _callback = arm(&mut slot, DL, &probe);
        assert_eq!(Arc::strong_count(&probe), 2, "the parked waker holds one");
        kill_timer_waker(&mut slot);
        assert_eq!(
            Arc::strong_count(&probe),
            1,
            "nothing points at the task now"
        );
    }

    #[test]
    fn cancelling_an_empty_slot_does_nothing() {
        let mut slot = None;
        kill_timer_waker(&mut slot);
        assert!(slot.is_none());
    }

    #[test]
    fn cancelling_twice_does_nothing_the_second_time() {
        let probe = Probe::new();
        let mut slot = None;
        let callback = arm(&mut slot, DL, &probe);
        kill_timer_waker(&mut slot);
        kill_timer_waker(&mut slot);
        callback(TICK);
        assert_eq!(probe.wakes(), 0);
    }

    /// Cancelling is not the owner's to forget: ten futures across four crates
    /// park a slot in a field, and one that drops without cancelling leaves a
    /// timer pointing at freed task memory.
    #[test]
    fn dropping_the_slot_cancels_the_timer() {
        let probe = Probe::new();
        let mut slot = None;
        let callback = arm(&mut slot, DL, &probe);
        drop(slot);
        callback(TICK);
        assert_eq!(probe.wakes(), 0);
    }

    #[test]
    fn a_cancelled_slot_is_armed_again_by_the_next_poll() {
        let probe = Probe::new();
        let mut slot = None;
        let stale = arm(&mut slot, DL, &probe);
        kill_timer_waker(&mut slot);
        let fresh = arm(&mut slot, DL, &probe);
        stale(TICK);
        assert_eq!(probe.wakes(), 0);
        fresh(TICK);
        assert_eq!(probe.wakes(), 1);
    }

    #[test]
    fn a_cancel_that_arrives_after_the_timer_fired_wakes_nobody_twice() {
        let probe = Probe::new();
        let mut slot = None;
        let callback = arm(&mut slot, DL, &probe);
        callback(TICK);
        kill_timer_waker(&mut slot);
        assert_eq!(
            probe.wakes(),
            1,
            "the fire counts once, the cancel not at all"
        );
    }
    /// The order a cancel does its two jobs in.
    ///
    /// A callback firing on another CPU takes whatever waker it finds, so
    /// marking the cell first is what makes it return without touching the
    /// cell at all; the waker is then let go with nobody left who could have
    /// taken it. The other way round leaves a moment where the cell does not
    /// read as done and the waker is still in it -- a wake delivered through
    /// a task that is being freed, which is the shape this whole module was
    /// written to remove.
    #[test]
    fn a_cancel_marks_the_cell_done_before_it_lets_the_waker_go() {
        let probe = Probe::new();
        let cell = Arc::new(TimerWakerInner {
            deadline: DL,
            done: AtomicBool::new(false),
            waker: Mutex::new(Some(waker_of(&probe))),
        });
        let done_when_let_go = Arc::new(AtomicBool::new(false));
        probe.interrupt_next_drop(Box::new({
            let cell = cell.clone();
            let seen = done_when_let_go.clone();
            move || seen.store(cell.done.load(Ordering::SeqCst), Ordering::SeqCst)
        }));
        cell.cancel();
        assert!(cell.done.load(Ordering::SeqCst), "a cancelled cell says so");
        assert!(cell.waker.lock().is_none(), "and holds no waker");
        assert!(
            done_when_let_go.load(Ordering::SeqCst),
            "the waker was let go while the cell still read as live"
        );
        assert_eq!(probe.wakes(), 0, "a cancel is not a wake");
    }

    #[test]
    fn cancelling_a_cell_twice_is_the_same_as_cancelling_it_once() {
        // Reached from `Drop` as well as from `kill_timer_waker`, on paths
        // where a panic is a kernel panic.
        let probe = Probe::new();
        let cell = Arc::new(TimerWakerInner {
            deadline: DL,
            done: AtomicBool::new(false),
            waker: Mutex::new(Some(waker_of(&probe))),
        });
        cell.cancel();
        cell.cancel();
        assert!(cell.done.load(Ordering::SeqCst));
        assert!(cell.waker.lock().is_none());
        assert_eq!(probe.wakes(), 0);
    }

    /// A fire hands the waker out; it does not leave a copy of it behind.
    ///
    /// The cell outlives the fire -- the owner's slot holds it until the
    /// future is polled again or dropped -- so a waker still in it after the
    /// timer has come and gone is a live reference to a task that has just
    /// been woken and may already be finishing.
    #[test]
    fn a_timer_that_fired_keeps_no_waker_behind() {
        let probe = Probe::new();
        let mut slot = None;
        let callback = arm(&mut slot, DL, &probe);
        assert_eq!(Arc::strong_count(&probe), 2, "the parked waker holds one");
        callback(TICK);
        assert_eq!(probe.wakes(), 1);
        assert_eq!(
            Arc::strong_count(&probe),
            1,
            "nothing points at the task now"
        );
        assert!(slot.as_ref().unwrap().is_done());
    }

    /// ...and neither does the wake the refresh has to deliver itself.
    #[test]
    fn the_orphan_wake_takes_the_waker_rather_than_copying_it() {
        let armed_by = Probe::new();
        let polled_by = Probe::new();
        let mut slot = None;
        let callback = arm(&mut slot, DL, &armed_by);

        polled_by.interrupt_next_clone(Box::new(move || callback(TICK)));
        refresh(&mut slot, DL, &polled_by);

        assert_eq!(polled_by.wakes(), 1);
        assert_eq!(
            Arc::strong_count(&polled_by),
            1,
            "the cell's timer has already come and gone, so a waker left in it is one no timer will ever visit again"
        );
    }
}

#[cfg(test)]
mod benches {
    //! What arming and refreshing a timeout costs.
    //!
    //! This is the module every timed wait in the kernel goes through --
    //! `poll`, `epoll_wait`, `select`, `nanosleep`, `futex` with a timeout,
    //! `semop` with one -- and it is called from `poll`, not once per wait.
    //! A future that is polled ten times before its deadline runs
    //! [`ensure_timer_waker`] ten times. So the question is not what arming
    //! a timer costs, it is what the ninth poll costs when the timer is
    //! already armed for the right instant and nothing needs doing.
    //!
    //! The rows go through [`ensure_timer_waker_with`] rather than
    //! [`ensure_timer_waker`] so the timer is a closure this module owns: the
    //! real `timer_set` would hand the callback to the platform timer, which
    //! would fire on a wall clock in the middle of a measurement.
    //!
    //! The probe waker counts its clones and drops with `SeqCst` atomics, so
    //! a few nanoseconds of every row below are the probe. Both the refresh
    //! and the re-arm row pay the same clone, so the *difference* between
    //! them is clean even though neither absolute figure is.

    use super::test_waker::{waker_of, Probe};
    use super::*;
    use test::{black_box, Bencher};

    const DL: Duration = Duration::from_millis(50);
    const LATER: Duration = Duration::from_millis(70);

    /// A timer that keeps the callback instead of arming anything, so no
    /// wall clock can fire in the middle of a row.
    fn hold(_deadline: Duration, callback: TimerCallback) -> Option<crate::deadline::TimerId> {
        core::mem::forget(callback);
        None
    }

    /// The common case, and the one that matters: the slot is already armed
    /// for this exact deadline and still live, so the whole call is a waker
    /// clone and a store under a lock. This is what every poll of an
    /// already-armed timed wait pays.
    #[bench]
    fn refresh_an_armed_slot_for_the_same_deadline(b: &mut Bencher) {
        let probe = Probe::new();
        let waker = waker_of(&probe);
        let mut slot = None;
        ensure_timer_waker_with(&mut slot, DL, &waker, core::panic::Location::caller(), hold);
        b.iter(|| {
            ensure_timer_waker_with(
                black_box(&mut slot),
                black_box(DL),
                black_box(&waker),
                core::panic::Location::caller(),
                hold,
            )
        });
        // Keep the slot alive past the loop: dropping it is a cancel, and a
        // cancel inside the measurement would be measuring `kill`.
        core::mem::forget(slot);
    }

    /// Arming from empty: an `Arc` allocation, a `Box` for the callback, a
    /// waker clone. This is the first poll of a timed wait.
    #[bench]
    fn arm_an_empty_slot(b: &mut Bencher) {
        let probe = Probe::new();
        let waker = waker_of(&probe);
        b.iter(|| {
            let mut slot = None;
            ensure_timer_waker_with(
                black_box(&mut slot),
                black_box(DL),
                black_box(&waker),
                core::panic::Location::caller(),
                hold,
            );
            core::mem::forget(black_box(slot));
        });
    }

    /// Re-arming because the deadline moved: the cancel of the old timer
    /// plus a fresh arm. Against the refresh row above, this is what a
    /// caller pays for recomputing its deadline between polls instead of
    /// keeping it -- a `poll(2)` that subtracts elapsed time from its
    /// timeout each round does exactly that, and so takes this path every
    /// time rather than the cheap one.
    #[bench]
    fn re_arm_because_the_deadline_moved(b: &mut Bencher) {
        let probe = Probe::new();
        let waker = waker_of(&probe);
        b.iter(|| {
            let mut slot = None;
            ensure_timer_waker_with(
                &mut slot,
                black_box(DL),
                black_box(&waker),
                core::panic::Location::caller(),
                hold,
            );
            ensure_timer_waker_with(
                black_box(&mut slot),
                black_box(LATER),
                black_box(&waker),
                core::panic::Location::caller(),
                hold,
            );
            core::mem::forget(black_box(slot));
        });
    }

    /// The cancel on its own, which is what every timed wait that returns
    /// before its deadline runs -- so, every `poll` that had something to
    /// report, which is the case a server is in all day.
    #[bench]
    fn kill_an_armed_slot(b: &mut Bencher) {
        let probe = Probe::new();
        let waker = waker_of(&probe);
        b.iter(|| {
            let mut slot = None;
            ensure_timer_waker_with(
                &mut slot,
                black_box(DL),
                black_box(&waker),
                core::panic::Location::caller(),
                hold,
            );
            kill_timer_waker(black_box(&mut slot));
            black_box(slot.is_none())
        });
    }

    /// `kill` on a slot that was never armed: the shape of a `poll` with no
    /// timeout at all, which must not pay for the timeout machinery.
    #[bench]
    fn kill_an_empty_slot(b: &mut Bencher) {
        b.iter(|| {
            let mut slot: Option<TimerWakerSlot> = None;
            kill_timer_waker(black_box(&mut slot));
            black_box(slot.is_none())
        });
    }

    /// Reading the deadline back out, which is what a future compares
    /// against to decide whether its timer is the one it wants.
    #[bench]
    fn read_the_deadline_of_an_armed_slot(b: &mut Bencher) {
        let probe = Probe::new();
        let waker = waker_of(&probe);
        let mut slot = None;
        ensure_timer_waker_with(&mut slot, DL, &waker, core::panic::Location::caller(), hold);
        let slot = slot.expect("just armed");
        b.iter(|| black_box(black_box(&slot).deadline()));
        core::mem::forget(slot);
    }

    /// `is_done`, the atomic every refresh reads twice: once to decide
    /// whether the slot is still live, and once after storing the fresh
    /// waker to catch the callback that fired in between.
    #[bench]
    fn is_done_of_an_armed_slot(b: &mut Bencher) {
        let probe = Probe::new();
        let waker = waker_of(&probe);
        let mut slot = None;
        ensure_timer_waker_with(&mut slot, DL, &waker, core::panic::Location::caller(), hold);
        let slot = slot.expect("just armed");
        b.iter(|| black_box(black_box(&slot).is_done()));
        core::mem::forget(slot);
    }

    /// The probe's own waker clone, with no timer machinery around it: the
    /// floor under the refresh row, since cloning the waker is most of what
    /// a refresh does.
    #[bench]
    fn the_waker_clone_alone(b: &mut Bencher) {
        let probe = Probe::new();
        let waker = waker_of(&probe);
        b.iter(|| black_box(black_box(&waker).clone()));
    }
}
