//! `DRM_IOCTL_SYNCOBJ_EVENTFD` (`0xCF`): arrange for an eventfd to be signaled
//! when a DRM syncobj reaches a timeline point. This is how a Wayland
//! compositor waits on a client's buffer fence without a blocking thread —
//! wlroots' `linux-drm-syncobj-v1` explicit-sync path registers the acquire
//! point here and drives its event loop off the eventfd.
//!
//! The ioctl needs the eventfd from the process fd table, so it is parsed in
//! `linux-syscall` (like `SYNCOBJ_HANDLE_TO_FD`); this module owns the part
//! that must live where [`FileLike`] does: the waiter table and the delivery.
//!
//! # Model
//!
//! [`zcore_drivers::scheme::syncobj`] is synchronous (a point is signaled by an
//! explicit call, from an ioctl or this driver's own `EXEC` completion), so
//! there is no `dma_fence` to attach a callback to. Instead every point advance
//! calls [`on_syncobj_signaled`] via a registered hook, and we re-check the
//! registered waiters and deliver the ones whose target point is now reached.
//! A waiter whose target is already reached at registration time is delivered
//! immediately. Signalling an eventfd is a plain `write` of 1 (its counter
//! increments and its eventbus wakes any poller), so a viewer blocked in
//! `poll()`/`read()` on the eventfd is released exactly as under Linux.
//!
//! # `WAIT_AVAILABLE`
//!
//! As in Linux (`syncobj_eventfd_entry_func`), a waiter registered with
//! `DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE` is delivered as soon as a fence for
//! its point is *attached* -- the point is submitted
//! ([`zcore_drivers::scheme::syncobj::query_submitted`]) -- not when that fence
//! signals. wlroots arms its `linux-drm-syncobj-v1` acquire wait that way and
//! then makes the GPU wait: it moves the acquire point into a binary syncobj
//! (`SYNCOBJ_TRANSFER`), exports that as a `sync_file` and has its renderer
//! wait on it (Vulkan: a SYNC_FD semaphore, which NVK hands to the `EXEC`).
//! The fence object travels that whole way (`syncobj::transfer` /
//! `export_fence` / `import_snapshot` copy the hardware fence or link to it),
//! and the `EXEC` waits for it to signal before the push (on the CPU for
//! another context's fence, see `partition_exec_waits`).
//!
//! "Submitted" is read exactly the way `SYNCOBJ_TRANSFER` without
//! `WAIT_FOR_SUBMIT` reads it (`query_submitted >= point`), so the transfer
//! wlroots makes right after the eventfd can never be refused with EINVAL --
//! which wlroots answers by rendering WITHOUT the wait.
//!
//! `drm.eventfd_wait_signaled` brings back the old behaviour, where every
//! waiter, `WAIT_AVAILABLE` or not, is delivered only once the point is
//! signaled ([`set_wait_signaled`]).

use super::FileLike;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use lock::Mutex;

/// `drm.eventfd_wait_signaled`: deliver a `WAIT_AVAILABLE` waiter only once
/// its point is SIGNALED, as this kernel did before it followed Linux. OFF by
/// default (Linux semantics: delivered once the point is submitted).
///
/// Kept as a switch because signaled-only delivery is what made static over
/// a GPU client's window under labwc go away in September. At the time a
/// wait on another context's fence was a GPU `ACQUIRE` in the compositor's
/// ring (`ACQUIRE_SWITCH_TSG`, the path #3196 found hanging FECS); since
/// #3196 it is a CPU wait before the push (`nvidia.cross_ctx_acquire` off),
/// and the compositor's `EXEC` waits for the client's fence to land either
/// way. With `nvidia.cross_ctx_acquire=on`, consider setting this too.
static WAIT_SIGNALED: AtomicBool = AtomicBool::new(false);

/// `drm.eventfd_wait_signaled`: see [`WAIT_SIGNALED`].
pub fn set_wait_signaled(on: bool) {
    WAIT_SIGNALED.store(on, Ordering::Relaxed);
}

/// Whether `WAIT_AVAILABLE` is ignored and every waiter waits for the signal.
pub fn wait_signaled() -> bool {
    WAIT_SIGNALED.load(Ordering::Relaxed)
}

/// Whether a waiter registered with `wait_available` is delivered once its
/// point is submitted (Linux), rather than once it is signaled.
fn delivers_on_submit(wait_available: bool) -> bool {
    wait_available && !wait_signaled()
}

struct Waiter {
    handle: u32,
    /// Target timeline point (floored at 1: point 0 means the binary "signaled"
    /// state, i.e. the next signal, never "already true on an unsignaled obj").
    point: u64,
    /// `DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE` as passed by the ioctl: the
    /// waiter is delivered once the point is *submitted* (a fence attached),
    /// unless `drm.eventfd_wait_signaled` is set ([`delivers_on_submit`]).
    wait_available: bool,
    ev: Arc<dyn FileLike>,
    /// When it was registered, for `[x11-pace]` (0 while that is off).
    since: u64,
}

lazy_static::lazy_static! {
    static ref WAITERS: Mutex<Vec<Waiter>> = Mutex::new(Vec::new());
}
/// Fast-path gate: the point-advance hook fires on EVERY syncobj signal,
/// including per-frame `EXEC` completions, so skip taking the lock when nothing
/// is registered (the common case — explicit sync is off on the software path).
static WAITER_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Deliver an eventfd: a `write` of `1` bumps its counter and wakes its
/// eventbus, releasing any poller/reader. Best-effort — an overflowing eventfd
/// (never, for a u64 counter driven one at a time) is the only failure.
fn deliver(ev: &Arc<dyn FileLike>) {
    let _ = ev.write(&1u64.to_ne_bytes());
}

/// `SYNCOBJ_EVENTFD`: signal `ev` when syncobj `handle` reaches `point`
/// (fence *landed*, engines idle after `RELEASE_WFI_EN`) -- or, with
/// `wait_available`, as soon as a fence for `point` is attached (submitted),
/// as `drm_syncobj_eventfd_ioctl` does. See the module doc for why that is
/// safe for compositor acquire, and `drm.eventfd_wait_signaled`
/// ([`set_wait_signaled`]) for the switch back to signaled-only delivery.
///
/// Delivered immediately if the point is already there; otherwise recorded
/// and delivered as the syncobj advances. Point 0 means the binary fence
/// (floored to 1).
pub fn register(handle: u32, point: u64, ev: Arc<dyn FileLike>, wait_available: bool) {
    let target = point.max(1);
    // Insert FIRST, then check -- never `query` with `WAITERS` held.
    //
    // The window this closes: reading the point first and taking the lock
    // afterwards let a signal land in between and run the hook against a
    // registry that did not yet hold this waiter, which was then inserted with
    // a target already reached. Nothing re-checks it -- `arm_poller` only fires
    // while a hardware fence is pending, and an explicit SIGNAL leaves none --
    // so the eventfd was never written and the compositor's frame never
    // completed. Linux closes it by adding the callback and fetching the fence
    // under `syncobj->lock` (`drm_syncobj_add_callback_locked`).
    //
    // Registering before asking closes it the other way round, and without the
    // lock held across `query`: a signal landing between the insert and the
    // pass below finds this waiter already in the registry and delivers it,
    // and the pass then finds it gone. Holding `WAITERS` across `query` is
    // what wedged the machine -- `query` resolves the table and the
    // point-advance upcall lands back in `on_syncobj_signaled`, which takes
    // this same non-re-entrant lock (see `deliver_ready_waiters`).
    {
        let mut waiters = WAITERS.lock();
        waiters.push(Waiter {
            handle,
            point: target,
            wait_available,
            ev,
            since: super::devfs::x11_pace::stamp(),
        });
        WAITER_COUNT.store(waiters.len(), Ordering::SeqCst);
    }
    deliver_ready_waiters();
    publish_and_arm();
}

/// How often the poller re-checks pending hardware fences while eventfd
/// waiters are armed. A fence that lands is otherwise only noticed on the
/// next syncobj ioctl from SOME process, which for a compositor blocked in
/// `poll()` on the eventfd may be a whole frame away.
const POLL_INTERVAL: core::time::Duration = core::time::Duration::from_micros(250);

static POLLER_ARMED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Hardware fences (`syncobj::attach_hw_fence`, the GPU driver's direct-submit
/// path) are resolved lazily -- nobody is notified when the GPU writes the
/// landing zone. An eventfd waiter is the one client that does NOT come back
/// to ask, so while any is armed and a hardware fence is pending, a short
/// periodic timer polls the fences on their behalf; the signal hook then
/// delivers the eventfd exactly as an explicit signal would. Idle otherwise.
fn arm_poller() {
    // `POLLER_ARMED` is a CLAIM, not just a flag: whoever wins the swap owes
    // the others either an armed timer or a fresh re-read. Every caller that
    // loses the swap returns in silence, trusting the winner, so a winner
    // that stands down on a snapshot taken BEFORE those callers published
    // their waiter loses their wake-up for good.
    //
    // That is the race that left `glxgears` on one frame with no FPS. labwc
    // arms SYNCOBJ_EVENTFD on a client's acquire point before the client
    // submits, so `register` → `arm_poller` routinely runs with
    // `has_pending() == false` and takes the stand-down path. A GLX client
    // exporting its SYNC_FD on another cpu called `arm_poller` inside that
    // window, lost the swap, and returned; the eventfd side then released the
    // claim having armed nothing. Nobody was left polling the hardware
    // fences, and `sys_poll` on a sync_file parks on its EventBus with no
    // tick of its own (see `syncobj_file::subscribe_readiness`) — so the fd
    // never became readable and Mesa's `sync_wait` never returned.
    //
    // A fixed retry bound cannot carry this: on its last pass the re-read can
    // see a newly published waiter, and the loop would then exit having armed
    // nothing -- the very handoff it exists to catch, moved to the boundary.
    // The number of publish-under-claim interleavings is not bounded by the
    // cpu count either (this file has had HOLDER and waiter on cpu 8).
    //
    // So the loop turns on [`PUBLISH_GEN`] instead: every publisher bumps it
    // BEFORE calling here, so a claim holder that stands down can tell
    // "nothing to poll for, and nobody published while I held it" -- where
    // the next publisher will call us and we are done -- from "somebody
    // published, and their own call may have been swallowed by my claim" --
    // where this cpu owes them another pass. It terminates for the same
    // reason: going round again costs one more publish, and publishes are
    // finite in any real execution.
    loop {
        let seen = PUBLISH_GEN.load(Ordering::SeqCst);
        // Keep the poller alive while *either* SYNCOBJ_EVENTFD waiters *or*
        // sync_file poll waiters (GLX/DRI3) care about hardware fences.
        // Before this, only the eventfd path armed it — so a lone
        // `sync_wait` on a sync_file never saw the GPU land its fence and
        // Zink killed the swapchain (`zink: swapchain killed` →
        // `GLXBadCurrentWindow`).
        if !interested() {
            return;
        }
        if POLLER_ARMED.swap(true, Ordering::AcqRel) {
            // Already claimed. The holder re-reads before standing down, so
            // the waiter published above is either already covered by the
            // armed timer or will be seen by that re-read.
            return;
        }
        // Eventfd-only: stand down when nothing is in flight (cheap idle).
        // Sync_file waiters (GLX/DRI3) must keep ticking even before the
        // fence exists — Mesa often exports a SYNC_FD and only then
        // submits, and without a tick after that submit `sync_wait` parks
        // forever (glxgears window up, gears frozen, no FPS).
        if !should_tick() {
            if !release_and_recheck(seen) {
                return;
            }
            continue;
        }
        schedule_tick();
        return;
    }
}

/// One tick of the armed poller, `POLL_INTERVAL` from now. The claim is held
/// by whoever calls this and stays held: [`tick`] keeps it across the poll
/// and the re-arm, and only gives it back when it genuinely stands down.
fn schedule_tick() {
    kernel_hal::timer::timer_set(
        kernel_hal::timer::deadline_after(POLL_INTERVAL),
        alloc::boxed::Box::new(|_| tick()),
    );
}

/// The timer callback: poll the hardware fences, then either tick again or
/// stand down.
///
/// The claim is NOT released before polling. This used to clear
/// `POLLER_ARMED`, poll, and call [`arm_poller`] to claim again, so a ticking
/// poller looked unarmed for the length of `poll_pending` on every tick, on
/// the timer thread (async-std's pool in libos). Nobody loses a wake-up in
/// that window -- a publisher that claims it arms its own timer, and this
/// one's re-claim then loses the swap -- but a reader of the claim does see
/// a lie: `hardware_fence_tests` asserts "the poller is armed" right after a
/// submit, and with a tick left running by the test before (its fence never
/// lands, so the timer keeps going) that assertion raced the window and the
/// serial suite went red once in a while, with nothing in the test to blame.
/// Keeping the claim across the tick makes "armed" mean "a timer exists",
/// which is what every reader takes it to mean.
///
/// `seen` is read BEFORE the poll: the signal hook that `poll_pending` fires
/// for a landed fence goes through [`publish_and_arm`], loses the swap to
/// this claim and returns, counting on the holder to look again. The
/// `should_tick()` read below is that look; the generation covers a publisher
/// on another cpu in the same way, exactly as in [`arm_poller`].
fn tick() {
    let seen = PUBLISH_GEN.load(Ordering::SeqCst);
    // Resolves landed fences and fires the signal hook for every point that
    // advanced, which delivers the eventfds / wakes sync_file EventBuses.
    zcore_drivers::scheme::syncobj::poll_pending();
    if should_tick() {
        schedule_tick();
        return;
    }
    if release_and_recheck(seen) {
        arm_poller();
    }
}

/// Every publish of something the poller might have to watch, counted.
///
/// Read by [`arm_poller`] before it claims and again after it stands down:
/// the two values differing is exactly "somebody published while I held the
/// claim, so their own `arm_poller` may have been swallowed by it".
static PUBLISH_GEN: AtomicUsize = AtomicUsize::new(0);

/// Announce a publish and arm: the entry point for everyone who has just made
/// something worth watching (an eventfd waiter, a sync_file waiter, a
/// hardware fence).
///
/// **The thing published must already be visible when the bump lands.** That
/// is what makes the generation sound: a claim holder that sees the counter
/// move is then guaranteed to see the waiter too on its next read, so going
/// round once is enough. Every caller satisfies it -- `register` and
/// `register_waiter` fill their registry and store the count before calling
/// here, and `attach_hw_fence` has its fence in the pending table before the
/// signal hook runs. A caller that bumped first and published afterwards
/// would hand the holder a counter it cannot act on, and the pass would find
/// nothing.
///
/// The timer callback does NOT come through here: it publishes nothing, and
/// counting it would make every tick look like a handoff.
fn publish_and_arm() {
    PUBLISH_GEN.fetch_add(1, Ordering::SeqCst);
    arm_poller();
}

/// The stand-down half of [`arm_poller`]: give the claim back, then look
/// again.
///
/// `true` means this cpu owes another pass. Separated from the loop because
/// the ORDER is the whole fix and nothing else can test it: a waiter that
/// published while this cpu held the claim had its own `arm_poller` swallowed
/// by that claim's `swap`, so the only thing that can still notice it is a
/// read taken AFTER the release. Reading before releasing -- which is what
/// the loop would do if this were inlined the obvious way -- answers the
/// question the claim already made stale.
///
/// `seen` is [`PUBLISH_GEN`] as of before the claim. Two reasons to go round,
/// and both are needed:
///
/// - `should_tick()` is true now: work appeared and the timer must exist.
/// - the generation moved: somebody published while we held the claim. Even
///   if `should_tick()` is false at this instant, that publisher's own call
///   was swallowed, so this cpu is the one that has to look again rather than
///   leave them with nobody.
fn release_and_recheck(seen: usize) -> bool {
    POLLER_ARMED.store(false, Ordering::Release);
    should_tick() || PUBLISH_GEN.load(Ordering::SeqCst) != seen
}

/// Whether anybody at all is waiting on a hardware fence: a `SYNCOBJ_EVENTFD`
/// waiter, or a `sync_file` fd somebody is polling (GLX/DRI3).
fn interested() -> bool {
    interested_from(
        super::syncobj_file::pending_waiter_count(),
        WAITER_COUNT.load(Ordering::SeqCst),
    )
}

/// [`interested`] as a function of its inputs, which is the only way to test
/// it: both counts are process-wide registries that every other test of this
/// crate writes to.
fn interested_from(sync_files: usize, eventfds: usize) -> bool {
    sync_files > 0 || eventfds > 0
}

/// Whether the poller has work to do right now.
///
/// A `sync_file` waiter counts even with no fence in flight: Mesa exports the
/// `SYNC_FD` and only then submits the work that will signal it, and the
/// submit itself is noticed only by a tick. An eventfd waiter does not —
/// `attach_hw_fence` announces the submit through the signal hook, which arms
/// the poller again.
fn should_tick() -> bool {
    should_tick_from(
        super::syncobj_file::pending_waiter_count(),
        WAITER_COUNT.load(Ordering::SeqCst),
        zcore_drivers::scheme::syncobj::has_pending(),
    )
}

/// [`should_tick`] as a function of its inputs -- see [`interested_from`].
fn should_tick_from(sync_files: usize, eventfds: usize, pending: bool) -> bool {
    sync_files > 0 || (eventfds > 0 && pending)
}

/// Arm the hardware-fence poller from the sync_file path (a GLX client that
/// exported a fence still in flight has no SYNCOBJ_EVENTFD waiter).
pub(super) fn ensure_hw_fence_poller() {
    publish_and_arm();
}

/// Test/diag: whether the periodic HW-fence poller is currently scheduled.
#[cfg(test)]
pub(super) fn poller_is_armed() -> bool {
    POLLER_ARMED.load(Ordering::Acquire)
}

/// Registered point-advance hook (see [`init`]). Deliver every waiter whose
/// target point is now reached, and drop any whose syncobj has been destroyed.
/// Runs on every signal, so it returns on a single relaxed load when the
/// registry is empty. Deliveries happen with the lock released — an eventfd
/// `write` takes the eventbus lock, and holding two locks across a wake is how
/// this codebase has deadlocked before.
/// Deliver every registered waiter whose target point is now reached, and drop
/// any whose syncobj has been destroyed.
///
/// `query` is asked with `WAITERS` RELEASED. It resolves the syncobj table,
/// and a point that advances while it does runs the point-advance upcall,
/// which is [`on_syncobj_signaled`] -- this function again. Asking under the
/// lock re-entered it on a cpu that already held it, and a ticket mutex is not
/// re-entrant; the same shape wedged the machine on `syncobj_file`'s own
/// registry. So: snapshot, ask unlocked, take the lock again to retire what is
/// ready. A nested call that delivered a waiter first leaves it gone from the
/// second pass, so nothing is delivered twice.
fn deliver_ready_waiters() {
    if WAITER_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    let probe: Vec<(u32, u64, bool)> = {
        let waiters = WAITERS.lock();
        waiters
            .iter()
            .map(|w| (w.handle, w.point, w.wait_available))
            .collect()
    };
    // `(handle, point, wait_available, reached)`. `reached == false` is a
    // syncobj destroyed out from under the waiter: it can never be reached
    // now, so drop it (the eventfd is simply never signaled, same as a real
    // syncobj fd whose object went away).
    //
    // A `WAIT_AVAILABLE` waiter asks `query_submitted`, the very reading
    // `SYNCOBJ_TRANSFER` without `WAIT_FOR_SUBMIT` makes: wlroots transfers
    // the point right after this eventfd, and a refused transfer makes it
    // render without waiting at all. Every other waiter (and every waiter
    // under `drm.eventfd_wait_signaled`) asks `query`, the signaled point.
    let mut done: Vec<(u32, u64, bool, bool)> = Vec::new();
    for (handle, point, wait_available) in probe {
        let cur = if delivers_on_submit(wait_available) {
            zcore_drivers::scheme::syncobj::query_submitted(handle)
        } else {
            zcore_drivers::scheme::syncobj::query(handle)
        };
        match cur {
            Some(cur) if cur >= point => done.push((handle, point, wait_available, true)),
            None => done.push((handle, point, wait_available, false)),
            _ => {}
        }
    }
    if done.is_empty() {
        return;
    }
    let mut fire: Vec<(Arc<dyn FileLike>, u64)> = Vec::new();
    {
        let mut waiters = WAITERS.lock();
        let mut i = 0;
        while i < waiters.len() {
            match done.iter().find(|&&(h, p, wa, _)| {
                h == waiters[i].handle && p == waiters[i].point && wa == waiters[i].wait_available
            }) {
                Some(&(_, _, _, reached)) => {
                    let w = waiters.swap_remove(i);
                    if reached {
                        fire.push((w.ev, w.since));
                    }
                }
                None => i += 1,
            }
        }
        WAITER_COUNT.store(waiters.len(), Ordering::SeqCst);
    }
    for (ev, since) in fire {
        deliver(&ev);
        if since != 0 {
            super::devfs::x11_pace::eventfd_delivered(super::devfs::x11_pace::since(since));
        }
    }
}

fn on_syncobj_signaled(_handle: u32, _point: u64) {
    // Always wake sync_file waiters first: they are independent of the
    // eventfd registry, and returning early when WAITER_COUNT==0 used to
    // leave GLX `sync_wait` parked forever after a hardware fence landed.
    super::syncobj_file::wake_ready_waiters();

    deliver_ready_waiters();
    // Re-arm for the waiters that are still here. `register` is the only other
    // place that arms the poller, and it gives up when nothing is pending --
    // which is the normal case, because a compositor registers the acquire
    // point BEFORE the client submits the work that will reach it.
    //
    // The submit is what creates the hardware fence, and `attach_hw_fence`
    // announces it through this very hook, with the point it just *submitted*.
    // A plain waiter (no WAIT_AVAILABLE) does not accept a submitted point, so
    // it stays registered -- and without re-arming here, nothing is watching
    // when the GPU finally lands that fence. Hardware fences are resolved
    // lazily, only inside some other syncobj call, so "nothing is watching"
    // means the eventfd is never written and the frame never completes.
    //
    // Only reachable on hardware: a fence exists only when a real EXEC put one
    // there, so the software path never walks this at all.
    //
    // Through `publish_and_arm`, because this hook IS a publisher: the submit
    // `attach_hw_fence` announces here is what makes `should_tick()` true for
    // an eventfd waiter that was already registered.
    publish_and_arm();
}

/// Wire [`on_syncobj_signaled`] into the syncobj layer's point-advance upcall.
///
/// The kernel calls this once, through [`init_at_boot`]. A **test** that wants
/// the real hook calls it directly, and then has to hold
/// [`hardware_fence_tests::TEST_SERIAL`] for the whole body: the hook is one
/// word for the whole process, so installing it is writing a global, and
/// [`set_signal_hook_checked`] says so with an assertion rather than letting
/// the next test pay for it. Every test in the tree that calls this already
/// takes the serial on its first line.
pub fn init() {
    set_signal_hook_checked(on_syncobj_signaled);
}

/// `syncobj::set_signal_hook` with the lockdep on it.
///
/// The hook is ONE word for the whole process, and a test that installs its own
/// (`syncobj_file::reentrancy_tests::probe_hook`) loses it the moment anybody
/// else stores here -- then fails saying its upcall never ran, which is true
/// and is not its fault. So in a test build every write says its caller took
/// the serial, and a single pass IN SERIE names whoever does not, with no race
/// needed. Same idiom as `drm::test_globals`' own `assert_held` (#2355) and as
/// Linux's `lockdep_assert_held`.
pub(crate) fn set_signal_hook_checked(f: fn(u32, u64)) {
    #[cfg(test)]
    hardware_fence_tests::assert_held("syncobj::SIGNAL_HOOK");
    zcore_drivers::scheme::syncobj::set_signal_hook(f);
}

/// [`init`] as the boot path calls it, from [`crate::fs::create_root_fs`].
///
/// A no-op in a test build, for the reason
/// [`crate::fs::drm_bring_up::bring_up_drm_globals`] gives about its own half
/// of the same bring-up: the kernel runs `create_root_fs` **once**, for init's
/// root, but 236 call sites of the test binary make a process with
/// `LinuxProcess::new`, which does call it, and the harness runs them in
/// parallel with the syncobj tests. So this line re-registered the kernel's
/// hook over the one a running test had just installed, from another thread,
/// hundreds of times a run.
///
/// That is the whole of what made
/// `syncobj_file::reentrancy_tests::the_point_advance_upcall_never_runs_with_the_waiter_registry_held`
/// fail with `UPCALLS == 0`: its probe hook had been replaced by
/// [`on_syncobj_signaled`] between the `set_signal_hook` and the
/// `wake_ready_waiters`, so the upcall it was asserting about did run -- just
/// not into it. Victim and culprit in different modules, as every time.
///
/// Nothing is lost by skipping it: the hook only ever delivers a registered
/// `SYNCOBJ_EVENTFD`, the tests that want the real one call [`init`]
/// themselves (under the serial), and what it does at boot is what
/// [`hardware_fence_tests`] walks.
#[cfg(not(test))]
pub fn init_at_boot() {
    init();
}

/// See [`init_at_boot`].
#[cfg(test)]
pub fn init_at_boot() {}

/// The half of explicit sync that only real hardware walks.
///
/// A fence here is either explicit — some ioctl sets the point, and the signal
/// hook runs right then — or a *hardware* fence, which the GPU lands on its
/// own with nobody notified. The second kind exists only when a real `EXEC`
/// put one there, so QEMU, where there is no nouveau at all, never reaches it.
/// That is why this path could be broken for a day without a single test or
/// boot noticing.
#[cfg(test)]
pub(crate) mod hardware_fence_tests {
    use super::*;
    use crate::error::LxResult;
    use crate::fs::{OpenFlags, PollEvents, PollStatus};
    use alloc::boxed::Box;
    use core::sync::atomic::AtomicU32;
    use zcore_drivers::scheme::syncobj;
    use zircon_object::object::*;

    /// An eventfd stand-in that counts what was written to it. Delivery is a
    /// plain `write` of 1, so a non-zero count is the compositor being told
    /// its frame is ready.
    struct CountingEventfd {
        base: KObjectBase,
        writes: AtomicU32,
    }

    impl_kobject!(CountingEventfd);

    impl CountingEventfd {
        fn new() -> Arc<Self> {
            Arc::new(CountingEventfd {
                base: KObjectBase::default(),
                writes: AtomicU32::new(0),
            })
        }
        fn delivered(&self) -> u32 {
            self.writes.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl FileLike for CountingEventfd {
        fn flags(&self) -> OpenFlags {
            OpenFlags::RDWR
        }
        fn set_flags(&self, _f: OpenFlags) -> LxResult {
            Ok(())
        }
        async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
            Ok(0)
        }
        fn write(&self, buf: &[u8]) -> LxResult<usize> {
            // Counted the way an eventfd counts: by the VALUE written, not by
            // the number of writes. A delivery that writes zero adds nothing
            // to a real eventfd -- the compositor's `poll` never returns --
            // and counting calls read that as a delivery.
            assert_eq!(buf.len(), 8, "an eventfd is written a u64");
            let mut n = [0u8; 8];
            n.copy_from_slice(buf);
            self.writes
                .fetch_add(u64::from_ne_bytes(n) as u32, Ordering::SeqCst);
            Ok(buf.len())
        }
        async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
            Ok(0)
        }
        fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
            Ok(PollStatus::default())
        }
        async fn async_poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
            Ok(PollStatus::default())
        }
    }

    /// The serial itself, with its holder recorded: Linux's
    /// `lockdep_assert_held`, for the same reason the DRM test lock has one
    /// (`devfs::drm::test_globals`). The lock only works if EVERY toucher of
    /// the waiter registry takes it, and a test that registers a waiter
    /// without it fails a DIFFERENT, innocent test in another thread --
    /// `standing_down_with_nobody_waiting_leaves_the_poller_idle`, which asks
    /// `should_tick()` and gets `true` because somebody else's `sync_file`
    /// waiter is in the process-wide count. The defect is invisible where it
    /// is and loud where it is not.
    ///
    /// [`assert_held`] turns that into a panic on the offender's own thread,
    /// which libtest names after the offending test -- and a pass EN SERIE
    /// finds every one of them without needing the race to happen.
    pub(crate) struct TestSerial;

    /// Both tests below drive the same process-wide waiter table, and cargo
    /// runs them on two threads at once. Without this, one test's `reset()`
    /// lands between the other's `register` and the signal it is about to
    /// check for, wiping the waiter: the eventfd is never delivered and the
    /// assertion reads `0` where it wanted `1`. It failed 9 runs in 60 that
    /// way, and never once under `--test-threads=1`.
    ///
    /// Held for the whole body, not just around `reset`, because every step
    /// in between touches the same globals.
    ///
    /// `pub(crate)`: a test elsewhere in the crate that signals syncobjs
    /// fires `on_syncobj_signaled` too, once a test here has installed it
    /// (the hook is process-wide and never uninstalled), and that walk
    /// delivers a waiter of these tests outside the `WAITERS` lock -- so
    /// the assertion here could run between the other thread's
    /// `swap_remove` and its `deliver`. Such a test takes this lock.
    pub(crate) static TEST_SERIAL: TestSerial = TestSerial;

    extern crate std;

    static SERIAL: self::std::sync::Mutex<()> = self::std::sync::Mutex::new(());

    /// The thread inside the critical section, if any.
    static SERIAL_OWNER: self::std::sync::Mutex<Option<self::std::thread::ThreadId>> =
        self::std::sync::Mutex::new(None);

    fn owner_slot() -> self::std::sync::MutexGuard<'static, Option<self::std::thread::ThreadId>> {
        // Poison is stepped over on purpose: a test that panics while holding
        // the serial has already reported its own failure, and turning every
        // later test of the crate into a poison panic would bury it.
        SERIAL_OWNER.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What [`TestSerial::lock`] hands back. Releasing it clears the owner.
    pub(crate) struct Held(#[allow(dead_code)] self::std::sync::MutexGuard<'static, ()>);

    impl Drop for Held {
        fn drop(&mut self) {
            *owner_slot() = None;
        }
    }

    impl TestSerial {
        pub(crate) fn lock(&self) -> Held {
            let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            *owner_slot() = Some(self::std::thread::current().id());
            Held(g)
        }
    }

    /// Whether this thread is the one inside the critical section.
    pub(crate) fn held_by_me() -> bool {
        *owner_slot() == Some(self::std::thread::current().id())
    }

    /// `lockdep_assert_held`: every write to the process-wide waiter registry
    /// says its caller took the serial.
    #[track_caller]
    pub(crate) fn assert_held(what: &str) {
        assert!(
            held_by_me(),
            "`{what}` was written without \
             `syncobj_eventfd::hardware_fence_tests::TEST_SERIAL.lock()`. It is \
             process-wide, so this breaks whichever test of this crate happens \
             to be asking about it on another thread -- and the suite reports \
             that test, not this one. Take the serial for the whole body.",
            what = what
        );
    }

    fn reset() {
        WAITERS.lock().clear();
        WAITER_COUNT.store(0, Ordering::SeqCst);
        POLLER_ARMED.store(false, Ordering::Release);
        // The sentinel waiters the tests below stage, and ONLY those: see
        // `syncobj_file::tests_support`. Clearing that registry wholesale
        // drops the live waiters of the sync_file tests in the module next
        // door, which is a failure mode that module already records.
        super::super::syncobj_file::tests_support::pop_waiters_for_test();
    }

    /// An explicit signal delivers, which is the path that always worked and
    /// the baseline for the one below.
    #[test]
    fn an_explicit_signal_delivers_the_eventfd() {
        let _serial = TEST_SERIAL.lock();
        reset();
        super::set_signal_hook_checked(on_syncobj_signaled);
        let handle = syncobj::create(false);
        let ev = CountingEventfd::new();

        register(handle, 1, ev.clone(), false);
        assert_eq!(ev.delivered(), 0, "nothing has reached the point yet");

        syncobj::timeline_signal(handle, 1);
        assert_eq!(ev.delivered(), 1, "the signal releases the waiter");
    }

    /// The regression. A compositor registers the acquire point BEFORE the
    /// client submits the work that will reach it, so at registration there is
    /// no hardware fence to poll and the poller stands down. The submit then
    /// creates one and announces it through the signal hook — with the point
    /// it just *submitted*, which a plain waiter does not accept, so the
    /// waiter stays.
    ///
    /// If nothing re-arms the poller at that moment, the GPU lands the fence
    /// with nobody watching: hardware fences are only resolved inside some
    /// other syncobj call, so the eventfd is never written, the frame never
    /// completes, and the client sits in its next swap for ever — a window
    /// that is up and frozen, with no error anywhere.
    #[test]
    fn a_fence_submitted_after_the_waiter_still_gets_polled() {
        let _serial = TEST_SERIAL.lock();
        reset();
        super::set_signal_hook_checked(on_syncobj_signaled);
        let handle = syncobj::create(false);
        let ev = CountingEventfd::new();

        // Registration first, with nothing in flight — the poller has nothing
        // to watch and correctly does not arm.
        register(handle, 1, ev.clone(), false);
        assert_eq!(ev.delivered(), 0);

        // Now the client submits. The fence has NOT landed: the GPU writes the
        // payload into this word later, and it still reads zero.
        let landing_zone: u32 = 0;
        syncobj::attach_hw_fence(
            handle,
            1,
            &landing_zone as *const u32 as usize,
            0,
            1,
            0,
            false,
        );

        assert_eq!(
            ev.delivered(),
            0,
            "submitting is not landing: a plain waiter must not fire yet"
        );
        assert!(
            syncobj::has_pending(),
            "the fence is in flight, so there is something to poll"
        );
        assert!(
            POLLER_ARMED.load(Ordering::Acquire),
            "a waiter with an in-flight fence must leave the poller armed, or \
             nothing will ever notice the GPU landing it"
        );

        reset();
    }

    /// `drm.eventfd_wait_signaled` for the length of a test, put back on drop
    /// (also on a failed assertion). Only under [`TEST_SERIAL`]: the switch
    /// is one word for the whole process, like the waiter registry.
    struct WaitSignaled(bool);

    impl WaitSignaled {
        fn set(on: bool) -> Self {
            assert_held("syncobj_eventfd::WAIT_SIGNALED");
            let was = wait_signaled();
            set_wait_signaled(on);
            WaitSignaled(was)
        }
    }

    impl Drop for WaitSignaled {
        fn drop(&mut self) {
            set_wait_signaled(self.0);
        }
    }

    /// A fence landing zone the test writes by hand, standing in for the
    /// sysmem word the GPU's host-semaphore RELEASE writes. Boxed so its
    /// address outlives the test's stack frame for as long as the fence
    /// table can still read it.
    fn zone() -> &'static AtomicU32 {
        Box::leak(Box::new(AtomicU32::new(0)))
    }

    /// Linux (`syncobj_eventfd_entry_func`): with `WAIT_AVAILABLE` the
    /// eventfd is written as soon as a fence for the point is ATTACHED. A
    /// submit that has not landed is exactly that.
    #[test]
    fn wait_available_eventfd_fires_on_submit() {
        let _serial = TEST_SERIAL.lock();
        reset();
        let _mode = WaitSignaled::set(false);
        super::set_signal_hook_checked(on_syncobj_signaled);
        let handle = syncobj::create(false);
        let ev = CountingEventfd::new();

        register(handle, 1, ev.clone(), true /* WAIT_AVAILABLE */);
        assert_eq!(ev.delivered(), 0, "nothing submitted yet");

        let landing = zone();
        syncobj::attach_hw_fence(handle, 1, landing.as_ptr() as usize, 0, 1, 0, false);
        assert_eq!(
            syncobj::query(handle),
            Some(0),
            "the fence is in flight: the point is NOT signaled"
        );
        assert_eq!(
            ev.delivered(),
            1,
            "WAIT_AVAILABLE releases the eventfd once the fence is attached"
        );

        // Landing it later does not deliver a second time: the waiter is gone.
        landing.store(1, Ordering::SeqCst);
        syncobj::poll_pending();
        assert_eq!(ev.delivered(), 1);
        let _ = syncobj::destroy(handle);
        reset();
    }

    /// A plain waiter (no `WAIT_AVAILABLE`) still waits for the signal under
    /// the Linux default.
    #[test]
    fn a_plain_eventfd_waits_for_the_signal_under_the_linux_default() {
        let _serial = TEST_SERIAL.lock();
        reset();
        let _mode = WaitSignaled::set(false);
        super::set_signal_hook_checked(on_syncobj_signaled);
        let handle = syncobj::create(false);
        let ev = CountingEventfd::new();
        register(handle, 1, ev.clone(), false);

        let landing = zone();
        syncobj::attach_hw_fence(handle, 1, landing.as_ptr() as usize, 0, 1, 0, false);
        assert_eq!(ev.delivered(), 0, "submitted is not signaled");

        landing.store(1, Ordering::SeqCst);
        syncobj::poll_pending();
        assert_eq!(ev.delivered(), 1, "the landing delivers it");
        let _ = syncobj::destroy(handle);
        reset();
    }

    /// `drm.eventfd_wait_signaled`: the behaviour from before, kept behind
    /// the switch. `WAIT_AVAILABLE` is accepted and ignored, and the eventfd
    /// is written only once the fence lands.
    #[test]
    fn wait_available_eventfd_waits_for_the_signal_with_the_switch() {
        let _serial = TEST_SERIAL.lock();
        reset();
        let _mode = WaitSignaled::set(true);
        super::set_signal_hook_checked(on_syncobj_signaled);
        let handle = syncobj::create(false);
        let ev = CountingEventfd::new();

        register(handle, 1, ev.clone(), true /* WAIT_AVAILABLE */);
        assert_eq!(ev.delivered(), 0);

        let landing = zone();
        syncobj::attach_hw_fence(handle, 1, landing.as_ptr() as usize, 0, 1, 0, false);

        assert_eq!(
            ev.delivered(),
            0,
            "with drm.eventfd_wait_signaled WAIT_AVAILABLE must not release \
             the compositor's eventfd on submit"
        );
        assert!(
            POLLER_ARMED.load(Ordering::Acquire),
            "poller must stay armed until the fence lands"
        );

        landing.store(1, Ordering::SeqCst);
        syncobj::poll_pending();
        assert_eq!(ev.delivered(), 1, "the landing delivers it");
        let _ = syncobj::destroy(handle);
        reset();
    }

    /// A point that is submitted only through a deferred `TRANSFER` (its
    /// source's fence sits behind an import, so the transfer can only link
    /// to it) is attached all the same, and Linux runs the eventfd entries
    /// at `drm_syncobj_add_point`. The transfer used to say nothing, so the
    /// eventfd waited for whatever signal came by next, usually the landing.
    #[test]
    fn wait_available_eventfd_fires_on_a_deferred_transfer() {
        let _serial = TEST_SERIAL.lock();
        reset();
        let _mode = WaitSignaled::set(false);
        super::set_signal_hook_checked(on_syncobj_signaled);
        let producer = syncobj::create(false);
        let landing = zone();
        syncobj::attach_hw_fence(producer, 1, landing.as_ptr() as usize, 0, 1, 0, true);
        let imported = syncobj::create(false);
        assert!(syncobj::import_snapshot(imported, producer, 1));
        let timeline = syncobj::create(false);
        let ev = CountingEventfd::new();
        register(timeline, 5, ev.clone(), true);
        assert_eq!(ev.delivered(), 0);

        assert!(syncobj::transfer(timeline, 5, imported, 1));
        assert_eq!(syncobj::query(timeline), Some(0), "nothing has landed");
        assert_eq!(
            ev.delivered(),
            1,
            "the transfer attached point 5: WAIT_AVAILABLE is released now"
        );
        for h in [timeline, imported, producer] {
            let _ = syncobj::destroy(h);
        }
        reset();
    }

    /// The whole of compositor acquire, as wlroots + NVK walk it once the
    /// `WAIT_AVAILABLE` eventfd has fired on a SUBMITTED, unsignaled point:
    ///
    /// 1. `SYNCOBJ_TRANSFER` of the client's acquire point into a fresh
    ///    binary syncobj (`wlr_drm_syncobj_timeline_export_sync_file`), which
    ///    the ioctl only allows when `query_submitted` covers the point;
    /// 2. `HANDLE_TO_FD(EXPORT_SYNC_FILE)` of it (`export_fence`), and the
    ///    binary syncobj destroyed at once;
    /// 3. `FD_TO_HANDLE(IMPORT_SYNC_FILE)` into the renderer's semaphore
    ///    syncobj (`vk_drm_syncobj_import_sync_file`), and the sync_file
    ///    closed;
    /// 4. the compositor's `EXEC` waiting on that semaphore.
    ///
    /// At no step may the fence read as signaled before the client's GPU
    /// writes it, and the EXEC must find the client's fence to wait for
    /// (`pending_hw_fences`, on another context: a CPU wait before the push)
    /// rather than nothing. Run twice: with the client's previous frame
    /// landed (the transfer copies the hardware fence) and with it still in
    /// flight (the transfer can only link to the timeline, behind it).
    #[test]
    fn compositor_acquire_waits_for_the_fence_the_eventfd_fired_on() {
        let _serial = TEST_SERIAL.lock();
        reset();
        let _mode = WaitSignaled::set(false);
        super::set_signal_hook_checked(on_syncobj_signaled);
        const CLIENT_CTX: u32 = 7;
        const CLIENT_SEM_GPU_VA: u64 = 0x7000_0000;
        for previous_in_flight in [false, true] {
            let timeline = syncobj::create(false);
            let landing = zone();
            let payload_prev = 10;
            let payload = 11;
            if previous_in_flight {
                syncobj::attach_hw_fence(
                    timeline,
                    1,
                    landing.as_ptr() as usize,
                    CLIENT_SEM_GPU_VA,
                    payload_prev,
                    CLIENT_CTX,
                    false,
                );
            } else {
                assert!(syncobj::timeline_signal(timeline, 1));
            }
            let ev = CountingEventfd::new();
            register(timeline, 2, ev.clone(), true);
            assert_eq!(ev.delivered(), 0);

            // The client submits frame 2.
            syncobj::attach_hw_fence(
                timeline,
                2,
                landing.as_ptr() as usize,
                CLIENT_SEM_GPU_VA,
                payload,
                CLIENT_CTX,
                false,
            );
            assert_eq!(ev.delivered(), 1, "WAIT_AVAILABLE: fired on submit");
            assert!(
                syncobj::query_submitted(timeline).unwrap() >= 2,
                "so SYNCOBJ_TRANSFER without WAIT_FOR_SUBMIT accepts the point"
            );

            // 1. + 2.
            let tmp = syncobj::create(false);
            assert!(syncobj::transfer(tmp, 0, timeline, 2));
            let carrier = syncobj::export_fence(tmp).expect("live handle");
            assert!(syncobj::destroy(tmp));
            // 3.
            let sem = syncobj::create(false);
            assert!(syncobj::import_snapshot(sem, carrier, 1));
            assert!(syncobj::destroy(carrier), "the sync_file is closed");

            // 4.
            assert_eq!(
                syncobj::without_fence(&[sem], Some(&[1])),
                None,
                "the EXEC finds a fence to wait for (no EINVAL)"
            );
            assert_eq!(syncobj::query(sem), Some(0), "not signaled: nothing landed");
            assert!(
                syncobj::wait_ready(&[sem], Some(&[1]), true, u64::MAX).is_none(),
                "the EXEC's wait does not pass while the client's GPU writes"
            );
            let fences = syncobj::pending_hw_fences(sem, 1);
            assert!(
                fences.iter().any(|&(_, va, p, ctx)| va == CLIENT_SEM_GPU_VA
                    && p == payload
                    && ctx == CLIENT_CTX),
                "the EXEC sees the CLIENT's fence behind the semaphore \
                 (previous frame in flight: {}), got {:?}",
                previous_in_flight,
                fences
            );

            // The previous frame lands, then this one.
            if previous_in_flight {
                landing.store(payload_prev, Ordering::SeqCst);
                assert!(
                    syncobj::wait_ready(&[sem], Some(&[1]), true, u64::MAX).is_none(),
                    "frame 1 landing does not release a wait on frame 2"
                );
            }
            landing.store(payload, Ordering::SeqCst);
            assert!(
                matches!(
                    syncobj::wait_ready(&[sem], Some(&[1]), true, u64::MAX),
                    Some(Ok(_))
                ),
                "the landing releases the EXEC's wait"
            );
            for h in [sem, timeline] {
                let _ = syncobj::destroy(h);
            }
        }
        reset();
    }

    /// What the probe hook below saw in `POLLER_ARMED` while `tick` was
    /// inside `poll_pending`.
    static ARMED_DURING_POLL: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);

    fn probe_claim_during_poll(_handle: u32, _point: u64) {
        ARMED_DURING_POLL.store(POLLER_ARMED.load(Ordering::Acquire), Ordering::Release);
    }

    /// A tick keeps the claim while it polls. The callback used to give the
    /// claim back BEFORE polling and take it again after, so a ticking poller
    /// read as unarmed for the length of every poll, on the timer thread; the
    /// two tests above assert "armed" right after a submit and raced that
    /// window whenever a tick from an earlier test was still running. The
    /// signal hook runs inside the poll, so it is the one place that can see
    /// the order.
    #[test]
    fn a_tick_keeps_the_claim_while_it_polls() {
        let _serial = TEST_SERIAL.lock();
        reset();
        super::set_signal_hook_checked(probe_claim_during_poll);
        ARMED_DURING_POLL.store(false, Ordering::Release);
        let ev = CountingEventfd::new();
        // A timer thread armed by an earlier test can resolve the fence
        // before the tick below polls, and then the hook never runs: the
        // reading is taken again with a fence of its own until the hook
        // fires. Only the mutant never lets it fire at all.
        let landing_zone = AtomicU32::new(0);
        for _ in 0..32 {
            let handle = syncobj::create(false);
            register(handle, 1, ev.clone(), false);

            // Submitted, not landed: the poller has something to watch.
            landing_zone.store(0, Ordering::SeqCst);
            syncobj::attach_hw_fence(handle, 1, landing_zone.as_ptr() as usize, 0, 1, 0, false);
            POLLER_ARMED.store(true, Ordering::Release);

            // The GPU lands it, and the next tick resolves it: the hook
            // fires from inside the poll and reads the claim.
            landing_zone.store(1, Ordering::SeqCst);
            super::tick();
            if ARMED_DURING_POLL.load(Ordering::Acquire) {
                break;
            }
        }
        assert!(
            ARMED_DURING_POLL.load(Ordering::Acquire),
            "the claim must be held across the poll: a reader that finds it \
             released while a timer still exists is being told the poller is \
             off when it is not"
        );
        // The probe is not `on_syncobj_signaled`, so nothing delivered the
        // waiter: it is still registered. Whether the tick re-armed depends
        // on the process-wide fence table: the fences of the tests above
        // never land (their landing zones were stack slots) and stay
        // pending, but which of those tests ran before this one depends on
        // the feature set of the build, so the question is only asked the
        // way the poller asks it -- armed exactly when there is something
        // left to poll.
        assert_eq!(ev.delivered(), 0, "the probe hook delivers nothing");
        assert_eq!(
            poller_is_armed(),
            syncobj::has_pending(),
            "a waiter is registered, so the tick re-arms (claim in hand) \
             exactly when a fence is still pending, and stands down otherwise"
        );

        reset();
    }

    /// The lost wake-up that left `glxgears` on one frame with no FPS.
    ///
    /// labwc arms `SYNCOBJ_EVENTFD` on a client's acquire point before the
    /// client submits, so the eventfd side of `arm_poller` routinely reaches
    /// the stand-down path with `has_pending() == false`. A GLX client
    /// exporting its `SYNC_FD` on another cpu calls `arm_poller` inside that
    /// window: it loses the claim's `swap` and returns in silence, trusting
    /// the holder. The holder must therefore look AGAIN after giving the
    /// claim back -- a read taken before the release answers a question the
    /// claim already made stale.
    ///
    /// `release_and_recheck` is that read, and this is the only place the
    /// order can be tested: the two cpus cannot be staged from one thread,
    /// but the state they leave behind can.
    #[test]
    fn standing_down_does_not_lose_a_waiter_that_published_under_the_claim() {
        let _serial = TEST_SERIAL.lock();
        reset();

        // The eventfd side owns the claim and is on its way to the stand-down
        // path, because nothing is in flight yet. `seen` is what it read
        // before claiming.
        let seen = PUBLISH_GEN.load(Ordering::SeqCst);
        POLLER_ARMED.store(true, Ordering::Release);

        // The GLX client publishes its sync_file waiter now and calls
        // `arm_poller` itself, through the same door the real one uses. It
        // loses the swap, so it arms nothing and returns trusting the holder.
        super::super::syncobj_file::tests_support::push_waiter_for_test();
        ensure_hw_fence_poller();
        assert!(
            poller_is_armed(),
            "the claim is still the eventfd side's: the GLX client armed \
             nothing of its own"
        );

        assert!(
            release_and_recheck(seen),
            "the sync_file waiter published while the claim was held is the \
             one nobody else will arm for: standing down on the snapshot \
             taken before the release parks Mesa's sync_wait for ever"
        );
        assert!(
            !poller_is_armed(),
            "and the claim is given back BEFORE the look, which is the whole \
             order: a read taken while still holding it answers the question \
             the claim made stale"
        );

        reset();
    }

    /// The generation half, which is what makes the loop safe without a
    /// bound: even when the publish left nothing to tick for RIGHT NOW, a
    /// generation that moved under the claim means that publisher's own call
    /// was swallowed, so this cpu owes them another pass rather than exiting.
    #[test]
    fn a_publish_under_the_claim_is_owed_another_pass_even_with_nothing_to_tick() {
        let _serial = TEST_SERIAL.lock();
        reset();

        let seen = PUBLISH_GEN.load(Ordering::SeqCst);
        POLLER_ARMED.store(true, Ordering::Release);
        // A publish that does NOT make `should_tick()` true on its own.
        PUBLISH_GEN.fetch_add(1, Ordering::SeqCst);

        assert!(
            release_and_recheck(seen),
            "the generation moved while the claim was held: that publisher's \
             own arm_poller was swallowed, so exiting here leaves nobody"
        );
        assert!(!poller_is_armed(), "the claim was given back");
        reset();
    }

    /// The other half: with nothing at all waiting, the recheck agrees and the
    /// claim stays released, so an idle machine arms no 250 us timer.
    #[test]
    fn standing_down_with_nobody_waiting_leaves_the_poller_idle() {
        let _serial = TEST_SERIAL.lock();
        reset();
        let seen = PUBLISH_GEN.load(Ordering::SeqCst);
        POLLER_ARMED.store(true, Ordering::Release);
        assert!(
            !release_and_recheck(seen),
            "nothing to tick for and nobody published under the claim: \
             re-arming here would tick every 250 us for the life of the boot"
        );
        assert!(!poller_is_armed(), "and the claim was given back");
        reset();
    }

    /// The decision table `arm_poller` runs on, stated once, as a function of
    /// its inputs.
    ///
    /// Through `*_from` and not the globals on purpose: both counts and
    /// `has_pending()` are process-wide registries that every other test of
    /// this crate writes to, so asserting on them here would be asserting on
    /// whatever ran last. A `sync_file` waiter counts even with no fence in
    /// flight (Mesa exports the `SYNC_FD` and only then submits the work that
    /// signals it, and only a tick notices that submit); an eventfd waiter
    /// does not, because `attach_hw_fence` announces its submit through the
    /// signal hook, which arms the poller then.
    #[test]
    fn an_eventfd_waiter_needs_a_pending_fence_to_tick_and_a_sync_file_does_not() {
        assert!(!interested_from(0, 0), "idle");
        assert!(!should_tick_from(0, 0, false), "idle");
        assert!(!should_tick_from(0, 0, true), "a fence nobody waits on");

        assert!(interested_from(0, 1), "an eventfd waiter is interested");
        assert!(
            !should_tick_from(0, 1, false),
            "but with no fence in flight there is nothing to poll for it"
        );
        assert!(
            should_tick_from(0, 1, true),
            "with a fence in flight it is the poller that must land it"
        );

        assert!(interested_from(1, 0), "a sync_file waiter is interested");
        assert!(
            should_tick_from(1, 0, false),
            "and it ticks on its own, fence or no fence: the submit that will \
             signal it comes after the export, and only a tick sees it"
        );
    }

    /// A waiter whose point is ALREADY there is delivered at registration,
    /// without waiting for a signal that has been and gone. A compositor
    /// arming an acquire point the client reached before the ioctl got in
    /// would otherwise sit in `poll()` on an eventfd nothing will ever
    /// write, with the frame it is waiting for already complete.
    #[test]
    fn a_point_already_reached_is_delivered_at_registration() {
        let _serial = TEST_SERIAL.lock();
        reset();
        super::set_signal_hook_checked(on_syncobj_signaled);
        let handle = syncobj::create(false);
        assert!(syncobj::timeline_signal(handle, 4));
        let ev = CountingEventfd::new();

        register(handle, 4, ev.clone(), false);
        assert_eq!(
            ev.delivered(),
            1,
            "the point was there before the waiter: nothing else will ever \
             announce it"
        );
        assert_eq!(WAITER_COUNT.load(Ordering::SeqCst), 0, "and it is retired");
        let _ = syncobj::destroy(handle);
        reset();
    }

    /// Point 0 is the binary fence: the NEXT signal, never "already true on
    /// an unsignaled object". An unsignaled syncobj answers `query` with 0,
    /// so taking the point as asked would deliver 0 >= 0 at once and the
    /// compositor would render over a buffer the client has not finished.
    #[test]
    fn point_zero_is_the_next_signal_and_not_the_state_of_an_unsignaled_object() {
        let _serial = TEST_SERIAL.lock();
        reset();
        super::set_signal_hook_checked(on_syncobj_signaled);
        let handle = syncobj::create(false);
        let ev = CountingEventfd::new();

        register(handle, 0, ev.clone(), false);
        assert_eq!(
            ev.delivered(),
            0,
            "an unsignaled binary syncobj has not reached its fence"
        );
        assert!(syncobj::signal(handle));
        assert_eq!(
            ev.delivered(),
            1,
            "its next signal is what point 0 asked for"
        );
        let _ = syncobj::destroy(handle);
        reset();
    }

    /// A syncobj destroyed under a waiter can never reach its point: the
    /// waiter is retired and the eventfd is NOT written, the way a sync_file
    /// whose object went away never signals. Writing it would tell the
    /// compositor a frame completed that nothing ever rendered.
    #[test]
    fn a_syncobj_destroyed_under_a_waiter_retires_it_without_delivering() {
        let _serial = TEST_SERIAL.lock();
        reset();
        super::set_signal_hook_checked(on_syncobj_signaled);
        let handle = syncobj::create(false);
        let ev = CountingEventfd::new();
        register(handle, 5, ev.clone(), false);
        assert_eq!(WAITER_COUNT.load(Ordering::SeqCst), 1);

        assert!(syncobj::destroy(handle));
        assert_eq!(syncobj::query(handle), None, "the object is gone");
        deliver_ready_waiters();
        assert_eq!(
            ev.delivered(),
            0,
            "a point that can never be reached is not a frame that completed"
        );
        assert_eq!(
            WAITER_COUNT.load(Ordering::SeqCst),
            0,
            "and the registry no longer holds it, so the fast gate goes cold \
             and the 250 us poller stands down"
        );
        reset();
    }

    /// Two waiters on the SAME point, one `WAIT_AVAILABLE` and one plain: the
    /// submit is what the first asked for and not what the second did, so
    /// only the first is delivered and only the first is retired. Retiring
    /// both would leave the plain one's eventfd unwritten for ever, with its
    /// fence still in flight.
    #[test]
    fn a_submit_retires_only_the_waiters_that_asked_for_it() {
        let _serial = TEST_SERIAL.lock();
        reset();
        let _mode = WaitSignaled::set(false);
        super::set_signal_hook_checked(on_syncobj_signaled);
        let handle = syncobj::create(false);
        let on_submit = CountingEventfd::new();
        let on_signal = CountingEventfd::new();
        register(handle, 1, on_submit.clone(), true /* WAIT_AVAILABLE */);
        register(handle, 1, on_signal.clone(), false);
        assert_eq!(WAITER_COUNT.load(Ordering::SeqCst), 2);

        let landing = zone();
        syncobj::attach_hw_fence(handle, 1, landing.as_ptr() as usize, 0, 1, 0, false);
        assert_eq!(syncobj::query(handle), Some(0), "the fence is in flight");
        assert_eq!(on_submit.delivered(), 1, "the submit is what it waited for");
        assert_eq!(
            on_signal.delivered(),
            0,
            "a plain waiter waits for the fence to land"
        );
        assert_eq!(
            WAITER_COUNT.load(Ordering::SeqCst),
            1,
            "the plain waiter is still registered"
        );

        landing.store(1, Ordering::SeqCst);
        syncobj::poll_pending();
        assert_eq!(on_signal.delivered(), 1, "and the landing releases it");
        assert_eq!(
            on_submit.delivered(),
            1,
            "the other one is not written twice"
        );
        let _ = syncobj::destroy(handle);
        reset();
    }

    /// With nobody waiting at all, arming is a no-op: no claim is taken and
    /// no 250 us timer exists. The gate is `interested()`, and without it an
    /// idle machine would tick for the life of the boot.
    #[test]
    fn arming_with_nobody_waiting_takes_no_claim() {
        let _serial = TEST_SERIAL.lock();
        reset();
        ensure_hw_fence_poller();
        assert!(
            !poller_is_armed(),
            "nothing is waiting on a hardware fence: there is nothing to poll"
        );
        reset();
    }

    /// A publisher announces itself BEFORE it tries to arm, and the bump is
    /// what a claim holder standing down reads. If the publish were not
    /// counted, a waiter published while somebody held the claim would have
    /// its own `arm_poller` swallowed by that claim and nobody would look
    /// again -- the handoff `release_and_recheck` exists for.
    #[test]
    fn a_publish_is_counted_even_when_the_claim_swallows_its_arm() {
        let _serial = TEST_SERIAL.lock();
        reset();
        let seen = PUBLISH_GEN.load(Ordering::SeqCst);
        // Somebody else holds the claim, so the arm below returns in silence.
        POLLER_ARMED.store(true, Ordering::Release);

        ensure_hw_fence_poller();

        assert_ne!(
            PUBLISH_GEN.load(Ordering::SeqCst),
            seen,
            "the publish must be visible to the holder's own recheck"
        );
        assert!(
            release_and_recheck(seen),
            "so the holder standing down owes that publisher another pass"
        );
        assert!(!poller_is_armed());
        reset();
    }

    /// The signal hook wakes the `sync_file` waiters FIRST, before it looks
    /// at the eventfd registry at all. Returning early on an empty eventfd
    /// registry left a GLX `sync_wait` parked for ever after its hardware
    /// fence landed: a sync_file parks on its EventBus with no tick of its
    /// own, and this hook is what publishes it.
    #[test]
    fn the_signal_hook_wakes_the_sync_file_waiters_before_anything_else() {
        let _serial = TEST_SERIAL.lock();
        reset();
        super::set_signal_hook_checked(on_syncobj_signaled);
        let handle = syncobj::create(false);
        assert!(syncobj::add_ref(handle));
        // A GLX fence still in flight: nothing is registered in THIS module's
        // registry, which is exactly the case the early return got wrong.
        let fence = super::super::syncobj_file::SyncobjHandle::new_sync_file(handle, 2);
        let waiting = super::super::syncobj_file::pending_waiter_count();
        assert!(waiting > 0, "the sync_file is waiting for point 2");
        assert_eq!(WAITER_COUNT.load(Ordering::SeqCst), 0, "and no eventfd is");

        assert!(syncobj::timeline_signal(handle, 2));

        assert_eq!(
            super::super::syncobj_file::pending_waiter_count(),
            waiting - 1,
            "the hook retired the sync_file waiter: nothing else would, and \
             the fd would never become readable"
        );
        drop(fence);
        let _ = syncobj::destroy(handle);
        reset();
    }
}
