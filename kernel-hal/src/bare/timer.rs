//! Time and clock functions.

use alloc::boxed::Box;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use lock::Mutex;

use crate::deadline::{
    duration_to_ns, is_due, wall_clock_at, wall_clock_offset_for, TimerHeap, TimerId, NO_DEADLINE,
};

/// Timer interrupt frequency in Hz.
/// 250 Hz gives a 4 ms tick granularity — a good balance between
/// scheduler responsiveness and interrupt overhead for a desktop/interactive
/// workload. (Previous value was 100 Hz / 10 ms which caused noticeable lag.)
pub(super) const TICKS_PER_SEC: u64 = 250;

/// Master switch for tickless idle, lowered by `tickless=off` on the kernel
/// command line. Only consumed on arches with a re-armable per-CPU timer
/// (x86_64 today).
///
/// **It was a `const false` for a while, and the history is the design.** The
/// first attempt stretched the LAPIC count on EVERY idle CPU, and what people
/// saw was that "the timer stopped firing once a CPU actually halts": pending
/// timers never expired, the shell's `poll(stdin)` re-poll loop froze, and with
/// it the xHCI HID poll — the keyboard and mouse went dead. Three separate
/// things were wrong, and only the first was ever written down:
///
/// 1. **Nothing was left on watch.** Two jobs ride on whichever CPU happens to
///    be ticking, not on the CPU that owns them: the xHCI HID poll (rate-limited
///    to ~125 Hz across all cores) and the text cursor blink. Stretch every
///    CPU to 20 Hz and input is sampled at 20 Hz — on a machine where the shell
///    is also waiting on a timer that nobody is taking. Hence
///    [`crate::deadline::TIMEKEEPER_CPU`]: one CPU never stretches, so the full-rate path that
///    died is exactly the path that keeps running.
/// 2. **The tick undid the stretch, and then the stretch undid the tick.**
///    `rearm_after_tick` reprogrammed `fast_tick_count()` unconditionally at
///    the end of every tick, so a stretched CPU came back to 4 ms one tick
///    later; meanwhile `timer_idle_enter` wrote the LAPIC count by hand,
///    bypassing [`ARMED_NS`] and `TICK_DUE_NS`, so the two mechanisms
///    disagreed about what this CPU was armed for. Now there is one answer:
///    [`tick_bound_ns`], the bound this CPU's tick is allowed to reach, which
///    the idle flag widens — and every arm goes through the same
///    `arm_span`/`rearm_span` arithmetic as before, floor and hysteresis
///    included.
/// 3. **Almost nothing cleared the flag.** `timer_idle_exit` was reached only
///    from `ThreadSwitchFuture::poll`, i.e. only when a USER thread ran. A CPU
///    woken for kernel work — a driver future, a deferred job — kept the
///    stretched bound while it worked. It is now cleared on the idle callback's
///    own entry, and the tick clears a stale one itself the moment it sees a
///    live executor on this CPU.
///
/// What it buys: an idle CPU wakes at 20 Hz instead of 250. On a 20-thread
/// machine that is 630 wakes a second instead of 5.000, and under an emulator
/// every one of those is a host thread leaving `hlt`.
static TICKLESS_IDLE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

/// Turn tickless idle off (or back on) for this boot. `tickless=off`.
pub fn set_tickless_idle(on: bool) {
    TICKLESS_IDLE.store(on, Ordering::Relaxed);
}

/// Whether idle CPUs may stretch their tick this boot.
#[inline]
pub fn tickless_idle() -> bool {
    TICKLESS_IDLE.load(Ordering::Relaxed)
}

/// Whether `cpu` is allowed to stretch its tick when it runs out of work.
///
/// The rule itself — and why `crate::deadline::TIMEKEEPER_CPU` never stretches,
/// which is the whole fix — lives with the arithmetic in
/// [`crate::deadline::may_stretch_tick`], where it is testable on the host. The
/// cost of keeping the boot CPU at full rate is what every CPU paid before, so
/// a single-CPU boot behaves exactly as it always has.
/// Only x86_64 has the re-armable per-CPU timer this reads
/// ([`DEADLINE_TIMER`] is itself x86_64-only), and the one call site is
/// inside `timer_idle_enter`'s own x86_64 block, so the guard goes here
/// rather than leaving a function that names a static that does not exist on
/// the other two arches.
#[cfg(target_arch = "x86_64")]
#[inline]
fn may_go_tickless(cpu: usize) -> bool {
    let deadline_on = DEADLINE_TIMER.load(Ordering::Relaxed);
    crate::deadline::may_stretch_tick(cpu, tickless_idle(), deadline_on)
        || (cpu == crate::deadline::TIMEKEEPER_CPU
            && crate::nohz::part(crate::nohz::TIMEKEEPER)
            && tickless_idle()
            && deadline_on
            && !machine_tick_work())
}

/// Whether the per-tick work that belongs to the machine and not to a CPU
/// (see [`crate::deadline::TIMEKEEPER_CPU`]) has anything to do now: a
/// kernel-driven xHCI controller to poll, or a text cursor on screen. With
/// `NOHZ=1` the timekeeper stretches its tick like any other CPU when it has
/// not; it looks again every time it goes idle, and a stretched one is back
/// within [`crate::nohz::IDLE_CAP_NS`] at worst.
#[cfg(target_arch = "x86_64")]
fn machine_tick_work() -> bool {
    #[cfg(not(feature = "no-pci"))]
    if zcore_drivers::usb::xhci_hid::poll_wanted() {
        return true;
    }
    crate::console::blink_wanted()
}

/// How far ahead this CPU's tick may be programmed right now.
///
/// The single answer both arm paths and the gap accounting take, so they cannot
/// disagree about what this CPU is armed for — which is what went wrong the
/// first time (see [`TICKLESS_IDLE`]). A nearer pending deadline still wins:
/// this is the ceiling, not the span.
#[cfg(target_arch = "x86_64")]
#[inline]
fn tick_bound_ns() -> u64 {
    if super::percpu::timer_idle_armed() {
        if crate::nohz::part(crate::nohz::IDLE_CAP) {
            crate::nohz::IDLE_CAP_NS
        } else {
            IDLE_TICK_CAP_NS
        }
    } else {
        super::arch::timer::fast_tick_ns()
    }
}

/// End this CPU's tickless stretch and put its tick back at the full rate.
///
/// Idempotent and cheap (one per-CPU flag read) when there is no stretch to
/// end, which is what lets every path that resumes work on a CPU call it
/// unconditionally — and every path that resumes work on a CPU has to, or the
/// stretched preemption ceiling outlives the idleness that earned it.
///
/// Not gated on [`tickless_idle`]: a CPU stretched before the switch was
/// lowered still has to be able to come back.
#[cfg(target_arch = "x86_64")]
fn clear_idle_stretch() {
    if !super::percpu::timer_idle_armed() {
        return;
    }
    super::percpu::set_timer_idle_armed(false);
    // `rearm_after_tick` republishes `TICK_DUE_NS` and `ARMED_NS` and programs
    // the count itself, so the narrower bound lands without any hysteresis to
    // argue with. Except when the deadline timer is off: then it returns having
    // done nothing, and a CPU would keep its stretched 50 ms count for ever.
    if DEADLINE_TIMER.load(Ordering::Relaxed) {
        rearm_after_tick(duration_to_ns(super::arch::timer::timer_now()));
    } else {
        super::arch::timer::set_tick_count(super::arch::timer::fast_tick_count());
    }
}

/// Upper bound on how long an idle CPU may sleep between scheduler ticks, in
/// nanoseconds (50 ms ≈ 20 Hz). Nearer pending timers are always honoured; this
/// only bounds the "nothing pending" case, and so a timer *set* after a CPU has
/// already halted is serviced within this bound. Lowering it trades idle CPU
/// for responsiveness.
///
/// USB-HID polling and the cursor blink do NOT depend on this bound: they are
/// the machine's work, not a CPU's, and they stay on the timekeeper CPU at full
/// rate. Believing they rode on this cap is what made the first attempt at
/// tickless kill the keyboard.
const IDLE_TICK_CAP_NS: u64 = 50_000_000;

/// How close to its due time a fire still counts as "the tick" in
/// `timer why`: the LAPIC count and the TSC clock drift apart by a little.
#[cfg(target_arch = "x86_64")]
const WHY_TICK_SLACK_NS: u64 = 50_000;

lazy_static::lazy_static! {
    /// One timer heap **per CPU**, indexed by dense logical id. The heap type
    /// itself lives in `crate::deadline`, where every build compiles it — this
    /// file only ever compiled on bare metal.
    ///
    /// It used to be a single global heap, and that is what made a desktop
    /// run hot. Every CPU's tick armed its own LAPIC for the *globally*
    /// earliest deadline (`rearm_after_tick` below), so **every** pending
    /// timer in the machine woke **every** core: with a few programs open,
    /// each with threads parked in `poll`/`epoll` re-arming a 4 ms backstop,
    /// the aggregate deadline rate is thousands per second and each core was
    /// taking all of them — up to the `MIN_ARM_NS` floor of ~5 kHz per core,
    /// twenty times the 250 Hz tick, on every core at once. Interrupts a core
    /// takes are the one thing that stops it from being halted, and the heat
    /// followed the number of programs exactly as reported.
    ///
    /// Per-CPU heaps are what Linux does (`timer_base` per CPU): the CPU that
    /// arms a timer owns it, programs its own LAPIC for it and runs its
    /// callback, so a core's interrupt rate follows *its own* timers instead
    /// of the whole machine's. The global mutex that all CPUs took 250 times
    /// a second goes away with it.
    ///
    /// A heap whose owner stops ticking is covered by the stray-adoption
    /// sweep in `timer_tick` (`crate::deadline::stray_deadline_cpu`).
    static ref TIMER_HEAPS: alloc::vec::Vec<Mutex<TimerHeap>> =
        (0..crate::config::MAX_CORE_NUM)
            .map(|_| Mutex::new(TimerHeap::default()))
            .collect();
}

/// The timer heap this CPU owns.
///
/// A CPU whose id is outside the table (it should not happen: every guard in
/// this crate is written `< MAX_CORE_NUM`) falls back to heap 0 rather than
/// dropping the timer, which the stray sweep then serves.
///
/// Kernel code here is not preemptible — the executor only switches at a poll
/// boundary — so the id a caller reads stays its id until it takes the heap
/// lock. The same assumption `arm_deadline` already documents for its own
/// `cpu_id`-then-write-that-LAPIC pair.
fn timer_cpu() -> usize {
    let cpu = crate::cpu::cpu_id() as usize;
    if cpu < crate::config::MAX_CORE_NUM {
        cpu
    } else {
        0
    }
}

/// The owned callback [`crate::hal_fn::timer::timer_set`] takes, as the heap
/// hands it back on expiry.
type DueCallbacks = alloc::vec::Vec<Box<dyn FnOnce(Duration) + Send + Sync>>;

/// Pop `cpu`'s due callbacks and republish its earliest remaining deadline.
///
/// The lock is dropped before the caller runs anything: a callback that
/// re-arms a periodic timer calls `timer_set`, which re-locks this very heap.
///
/// Only ever called for the caller's **own** heap, which is why the blocking
/// lock is fine here: the only other CPU that can hold it is an adopter, and
/// that one holds it for a drain and nothing else (see
/// [`try_drain_cpu_heap`]).
fn drain_cpu_heap(cpu: usize, now: Duration) -> DueCallbacks {
    let mut t = TIMER_HEAPS[cpu].lock();
    let expired = t.drain_expired(now);
    publish_deadline(cpu, t.next_ns());
    expired
}

/// Adopt `cpu`'s due callbacks, or `None` when its heap is busy right now.
///
/// **Never a blocking lock**, and that is the whole point: this runs on
/// another CPU's behalf, from interrupt context, with interrupts off. The
/// owner can publish its deadline and then stop running while still holding
/// this mutex -- a vCPU the host descheduled, a long interrupts-off stretch:
/// exactly the state the sweep exists to recover from. Every ticking CPU
/// picks the same most-overdue heap, so a `lock()` here would put all of them
/// in a spin that only the stalled owner can end, turning the recovery path
/// into a machine-wide stall. A busy heap is simply left for a later tick,
/// which costs one more tick of latency on a callback that is already late by
/// at least `STRAY_LAG_NS`. `steal_task_from_other_cpu` avoids the same
/// lock storm in the executor the same way.
fn try_drain_cpu_heap(cpu: usize, now: Duration) -> Option<DueCallbacks> {
    let mut t = TIMER_HEAPS[cpu].try_lock()?;
    let expired = t.drain_expired(now);
    publish_deadline(cpu, t.next_ns());
    Some(expired)
}

/// How overdue another CPU's earliest deadline has to be before a ticking CPU
/// adopts it. More than one scheduler tick, so an owner that is simply about
/// to serve its own timer is never raced for it.
const STRAY_LAG_NS: u64 = 8_000_000;

/// Timers adopted from another CPU's heap by the stray sweep. Stays 0 on a
/// healthy machine; a climbing count means some core is not taking its ticks.
static TIMER_STRAYS: AtomicU64 = AtomicU64::new(0);

/// How many timers have been adopted from a CPU that stopped taking ticks.
pub fn timer_stray_count() -> u64 {
    TIMER_STRAYS.load(Ordering::Relaxed)
}

/// Total timers pending across every CPU's heap. Diagnostic only, and it takes
/// every heap lock, so not for a hot path.
pub fn timer_pending_count() -> usize {
    (0..crate::config::MAX_CORE_NUM)
        .map(|cpu| TIMER_HEAPS[cpu].lock().len())
        .sum()
}

/// Which CPUs have a deadline pending right now, one bit per dense logical
/// id — the same thing [`NEXT_DEADLINE_NS`] says, in a shape the stray sweep
/// can read in one load instead of 64.
///
/// Kept in step with `NEXT_DEADLINE_NS` by [`publish_deadline`], which is the
/// only writer of either. It is not updated atomically WITH the deadline it
/// describes and does not need to be: see `deadline::stray_deadline_cpu_armed`
/// for why both kinds of lag are harmless.
static ARMED_CPUS: AtomicU64 = AtomicU64::new(0);

/// Publish `cpu`'s earliest pending deadline, keeping [`ARMED_CPUS`] in step.
///
/// Called under the owning heap's lock, which is what orders two publishes for
/// the same CPU against each other. The mask is a separate RMW, so a reader
/// can see the new mask with the old deadline or the reverse; both readings
/// are safe (again, see `stray_deadline_cpu_armed`).
fn publish_deadline(cpu: usize, next: u64) {
    NEXT_DEADLINE_NS[cpu].store(next, Ordering::Release);
    if cpu >= 64 {
        return;
    }
    let bit = 1u64 << cpu;
    if next == NO_DEADLINE {
        ARMED_CPUS.fetch_and(!bit, Ordering::Release);
    } else {
        ARMED_CPUS.fetch_or(bit, Ordering::Release);
    }
}

/// Which CPU, if any, has `word` published as its next deadline right now.
///
/// A fault report that finds a nanosecond-looking word where a return address
/// belongs has a hypothesis to test, and this is the test. The tick used to
/// build a `[u64; MAX_CORE_NUM]` of absolute nanosecond deadlines **on its own
/// stack**, every tick, for the stray sweep -- so a deadline-shaped word in a
/// stack slot on the timer path could be nothing but that array's residue from
/// an earlier frame, and chasing it as a smashed code pointer was chasing the
/// kernel's own bookkeeping. The sweep no longer builds that array (see
/// [`ARMED_CPUS`]), so residue of that exact shape stops accumulating from
/// here on -- but a frame below an older one can still hold it, and the
/// published deadlines are still live words a smash could copy.
///
/// Answering it turns a guess into a measurement: a hit says the word is a
/// live deadline this kernel published, which is residue; a miss says it is
/// not, which leaves the writer worth hunting. Neither takes a lock -- the
/// table is readable lock-free precisely so the tick can consult it -- so this
/// is safe from the fault path.
pub fn deadline_cpu_matching(word: u64) -> Option<usize> {
    if word == 0 || word == NO_DEADLINE {
        return None;
    }
    (0..crate::config::MAX_CORE_NUM)
        .find(|&cpu| NEXT_DEADLINE_NS[cpu].load(Ordering::Acquire) == word)
}

/// Offset (in nanoseconds) added to monotonic boot time for
/// `CLOCK_REALTIME` / `gettimeofday`. Stored as a raw `u64` so the read path
/// (`clock_gettime` is on libc's critical path for almost every interactive
/// program) hits a single relaxed load instead of acquiring a spinlock.
///
/// The number is a two's-complement `i64` kept in a `u64`: the wall clock may
/// be set to an instant nearer the epoch than this boot's uptime (a machine
/// with no RTC, or `date -s` to an old date), and then the offset is negative.
/// Adding it with wrapping arithmetic is the same addition either way, which
/// is also what the vDSO does (`mono + wall_off_ns` on `uint64_t`).
static WALL_CLOCK_OFFSET_NS: AtomicU64 = AtomicU64::new(0);

/// Earliest pending deadline (in monotonic nanoseconds) of **each CPU's own**
/// heap, or [`NO_DEADLINE`] when that heap is empty. Maintained inside the
/// owning heap's lock but readable lock-free, so a CPU's tick decides whether
/// it has anything to expire without taking any lock at all — and so the
/// stray sweep can see another CPU's state without touching its heap.
static NEXT_DEADLINE_NS: [AtomicU64; crate::config::MAX_CORE_NUM] =
    [const { AtomicU64::new(NO_DEADLINE) }; crate::config::MAX_CORE_NUM];

/// How many corrupt timer callbacks were skipped after a null-range EXECUTE
/// #PF during dispatch (see `try_skip_timer_callback_fault` in the x86_64
/// trap path). Diagnostic only.
static TIMER_CALLBACKS_SKIPPED: AtomicUsize = AtomicUsize::new(0);

/// Whether this CPU is inside `timer_tick` (housekeeping or Box callbacks).
#[inline]
pub fn in_timer_callback() -> bool {
    super::percpu::in_timer_callback()
}

/// Clear timer state only when discarding the complete interrupted call chain.
///
/// # Safety
/// Interrupts must be disabled and the abandoned callbacks must never return.
pub unsafe fn abandon_timer_callbacks() {
    if super::percpu::abandon_timer_callbacks() > 0 {
        TICK_FRAMES_ABANDONED.fetch_add(1, Ordering::Relaxed);
    }
    crate::kstats::clear_timer_cb_after_abandon();
}

/// How many `timer_tick` frames containment has cut short without unwinding.
///
/// Every contained fault abandons a call chain, but only some of those chains
/// were inside the tick. The ones that were leave that CPU having skipped the
/// rest of its housekeeping for that tick -- the deferred drain, the deadline
/// re-arm -- and nothing else in the report says so, since the nesting depth is
/// handed back by the same call that makes it unobservable.
static TICK_FRAMES_ABANDONED: AtomicUsize = AtomicUsize::new(0);

/// See [`TICK_FRAMES_ABANDONED`].
#[inline]
pub fn tick_frames_abandoned() -> usize {
    TICK_FRAMES_ABANDONED.load(Ordering::Relaxed)
}

/// Note that a timer-path indirect call was skipped after a contained
/// null-range #PF. Does **not** adjust nesting depth: recovery resumes at the
/// return site of the bad `call`, so the normal `end_timer_callback` in
/// `timer_tick` still runs.
#[inline]
pub fn note_timer_callback_skipped() {
    TIMER_CALLBACKS_SKIPPED.fetch_add(1, Ordering::Relaxed);
}

/// Number of timer callbacks skipped due to contained null-range #PF.
#[inline]
pub fn timer_callbacks_skipped() -> usize {
    TIMER_CALLBACKS_SKIPPED.load(Ordering::Relaxed)
}

// ── Deadline-programmed timer ───────────────────────────────────────────────
//
// Timers used to expire *only* on the 250 Hz periodic tick: `timer_set` pushed
// onto the heap and `timer_tick` drained whatever was due. That made 4 ms the
// floor on every sleep, poll/select timeout, socket retransmit and scheduled
// wakeup in the system — measured as a mean 2.8 ms overshoot on
// `nanosleep(1 ms)` against Linux's 0.6 ms in the same emulator, because Linux
// programs its LAPIC for the actual deadline instead of rounding up to the next
// tick.
//
// So do we now. The direction is deliberately one-way: this only ever makes a
// CPU's timer fire *sooner* than its scheduler tick would have, never later.
// That matters — the previous attempt at re-arming (`TICKLESS_IDLE`, still
// disabled below) stretched the period to skip ticks on an idle CPU and left
// halted CPUs with timers that never expired, killing input. Shortening cannot
// reproduce that failure: in the worst case a CPU simply takes more ticks than
// it needs, and `timer_tick` re-establishes the 4 ms bound on every fire.

/// Master switch for deadline programming, settable from the kernel command
/// line (`TIMERDEADLINE=0`). Off, timers expire only on the 250 Hz periodic
/// tick exactly as before — so the two behaviours can be compared on one build,
/// on one machine, by rebooting.
#[cfg(target_arch = "x86_64")]
static DEADLINE_TIMER: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

/// Enable/disable deadline programming of the LAPIC timer.
pub fn set_deadline_timer(enabled: bool) {
    #[cfg(target_arch = "x86_64")]
    DEADLINE_TIMER.store(enabled, Ordering::Relaxed);
    #[cfg(not(target_arch = "x86_64"))]
    let _ = enabled;
}

/// Whether deadline programming is enabled.
pub fn deadline_timer_enabled() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        DEADLINE_TIMER.load(Ordering::Relaxed)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Floor on how short the LAPIC period may be set, bounding the worst-case
/// timer interrupt rate to ~5 kHz per CPU. A deadline nearer than this is
/// served on the next fire instead of chasing it, which is also what Linux's
/// `min_delta_ns` does for the same reason.
#[cfg(target_arch = "x86_64")]
const MIN_ARM_NS: u64 = 200_000;

/// Absolute monotonic time (ns) each CPU's LAPIC timer is currently expected to
/// fire at. `0` means "not yet armed by this mechanism" and is treated as
/// infinitely far away so the first arm always takes effect.
#[cfg(target_arch = "x86_64")]
static ARMED_NS: [AtomicU64; crate::config::MAX_CORE_NUM] =
    [const { AtomicU64::new(0) }; crate::config::MAX_CORE_NUM];

/// Absolute monotonic time (ns) by which each CPU's *scheduler* tick is due.
/// Arming never pushes a CPU's next fire past this, so no amount of timer
/// churn can starve preemption or the per-tick housekeeping.
#[cfg(target_arch = "x86_64")]
static TICK_DUE_NS: [AtomicU64; crate::config::MAX_CORE_NUM] =
    [const { AtomicU64::new(0) }; crate::config::MAX_CORE_NUM];

/// Program this CPU's LAPIC timer to fire at `target_ns` (absolute monotonic),
/// but no later than its scheduler tick is already due and no sooner than
/// [`MIN_ARM_NS`] from now. No-op if it is already set to fire at least that
/// soon.
///
/// Callers must not be preemptible across this: it reads `cpu_id` and then
/// writes *that* CPU's local APIC. Both call sites hold an IRQ-disabling lock
/// or run in interrupt context.
#[cfg(target_arch = "x86_64")]
fn arm_deadline(now_ns: u64, target_ns: u64) {
    if !DEADLINE_TIMER.load(Ordering::Relaxed) {
        return;
    }
    let cpu = crate::cpu::cpu_id() as usize;
    if cpu >= crate::config::MAX_CORE_NUM {
        return;
    }
    let Some(span) = crate::deadline::arm_span(
        now_ns,
        target_ns,
        TICK_DUE_NS[cpu].load(Ordering::Relaxed),
        ARMED_NS[cpu].load(Ordering::Relaxed),
        // The stretched bound while this CPU is idle-armed, so a timer set on a
        // halted CPU is not clamped back to 4 ms and does not silently cancel
        // the stretch either.
        tick_bound_ns(),
        MIN_ARM_NS,
    ) else {
        return; // already firing at least this soon
    };
    super::arch::timer::set_tick_count(super::arch::timer::ns_to_tick_count(span));
    ARMED_NS[cpu].store(now_ns.saturating_add(span), Ordering::Relaxed);
    crate::kstats::note_timer_rearm();
}

/// Called from `timer_tick` after the due callbacks have been drained: record
/// when this CPU's next scheduler tick is due and re-arm for the earliest
/// pending deadline within that window.
#[cfg(target_arch = "x86_64")]
fn rearm_after_tick(now_ns: u64) {
    if !DEADLINE_TIMER.load(Ordering::Relaxed) {
        return;
    }
    let cpu = crate::cpu::cpu_id() as usize;
    if cpu >= crate::config::MAX_CORE_NUM {
        return;
    }
    // The bound, not the fast period: an idle-armed CPU re-establishes its
    // stretched ceiling here. Writing `fast_tick_count()` unconditionally is
    // what undid every stretch one tick after it was taken.
    let tick_ns = tick_bound_ns();
    let tick_due = now_ns.saturating_add(tick_ns);
    TICK_DUE_NS[cpu].store(tick_due, Ordering::Relaxed);
    // This CPU's own earliest deadline, not the machine's: arming every core
    // for every timer anywhere is what used to pull the whole machine up to
    // the `MIN_ARM_NS` interrupt floor (see `TIMER_HEAPS`).
    let next = NEXT_DEADLINE_NS[cpu].load(Ordering::Acquire);
    let shortened = crate::deadline::rearm_span(now_ns, next, tick_due, tick_ns, MIN_ARM_NS);
    // ONE write to the count register, not two. Programming `tick_ns` and then
    // immediately overwriting it with the shortened span cost every tick on
    // every CPU a second LAPIC write that nothing ever read: the count is
    // reloaded from whatever was written last, so only the last value matters.
    let span = shortened.unwrap_or(tick_ns);
    // And none at all when it is the count the periodic timer has just
    // reloaded by itself -- every plain tick.
    super::arch::timer::set_tick_count_after_fire(super::arch::timer::ns_to_tick_count(span));
    ARMED_NS[cpu].store(now_ns.saturating_add(span), Ordering::Relaxed);
    if shortened.is_some() {
        crate::kstats::note_timer_rearm();
    }
}

/// Most recent monotonic time (ns) at which the shared xHCI controller was
/// polled from a timer tick. Used to rate-limit the background HID poll across
/// all CPUs (see `timer_tick`). Only meaningful on x86_64 with PCI/USB.
#[cfg(all(target_arch = "x86_64", not(feature = "no-pci")))]
static XHCI_LAST_POLL_NS: AtomicU64 = AtomicU64::new(0);

/// Minimum spacing between background xHCI HID polls (~125 Hz). `timer_tick`
/// runs on every CPU at up to 250 Hz, but the single shared controller only
/// needs HID-rate sampling, so this bounds the aggregate poll rate regardless
/// of CPU count. Active stdin reads still poll at full rate via the io_wait
/// path, so this does not add key latency.
#[cfg(all(target_arch = "x86_64", not(feature = "no-pci")))]
const XHCI_POLL_INTERVAL_NS: u64 = 8_000_000;

/// Wall-clock time (Unix epoch): monotonic since boot + adjustable offset.
pub fn wall_clock_now() -> Duration {
    wall_clock_at(
        duration_to_ns(timer_now()),
        WALL_CLOCK_OFFSET_NS.load(Ordering::Relaxed),
    )
}

/// Set the wall clock from the device tree's real-time clock, if it has one
/// this kernel reads (`Devicetree::rtc`). `map` makes the clock's register
/// window reachable and says where. The riscv64 and aarch64 counterpart of
/// the x86_64 CMOS read.
#[cfg(not(target_arch = "x86_64"))]
pub(crate) fn wall_clock_from_dt_rtc(
    rtc: Option<(zcore_drivers::utils::devicetree::RtcKind, u64)>,
    map: impl FnOnce(crate::PhysAddr, usize) -> Option<crate::VirtAddr>,
) {
    let Some((kind, paddr)) = rtc else {
        warn!("no RTC in the device tree; wall clock stays at boot epoch (1970)");
        return;
    };
    let Some(vaddr) = map(paddr as crate::PhysAddr, crate::PAGE_SIZE) else {
        warn!("RTC {kind:?} at {paddr:#x}: could not map it; wall clock stays at 1970");
        return;
    };
    // SAFETY: `map` made a page of device memory at `vaddr` that holds the
    // clock's 32-bit registers; the offsets read are inside it.
    let read32 = |off: usize| unsafe { core::ptr::read_volatile((vaddr + off) as *const u32) };
    match crate::common::rtc::read_dt_rtc(kind, read32) {
        Some(t) => {
            wall_clock_set(t);
            info!(
                "wall clock initialized from RTC {kind:?}: {} s since epoch",
                t.as_secs()
            );
        }
        None => warn!("RTC {kind:?} at {paddr:#x} reads zero; wall clock stays at 1970"),
    }
}

/// Set wall-clock instant (`CLOCK_REALTIME` / `settimeofday`).
pub fn wall_clock_set(target: Duration) {
    // The offset may be negative: a target nearer the epoch than this boot's
    // uptime is a clock set behind the monotonic one, which Linux allows
    // (only a negative *time* is refused, and the caller has judged that).
    // It used to saturate to zero, so the call returned 0 and changed nothing.
    let offset = wall_clock_offset_for(target, duration_to_ns(timer_now()));
    WALL_CLOCK_OFFSET_NS.store(offset, Ordering::Relaxed);
    notify_clock_changed();
}

/// The offset `wall_clock_now` adds to monotonic time, in nanoseconds.
///
/// Exposed so the Linux personality can hand the same number to userspace
/// through the vDSO instead of having it recomputed from a `Duration` — the two
/// clocks must agree exactly, and the cheapest way to guarantee that is for
/// there to be one number. Two's complement: see `WALL_CLOCK_OFFSET_NS`.
pub fn wall_clock_offset_ns() -> u64 {
    WALL_CLOCK_OFFSET_NS.load(Ordering::Relaxed)
}

/// The TSC→ns multiplier when the TSC is fit for userspace to read directly.
///
/// `None` on every architecture but x86_64, and on x86_64 whenever the counter
/// is not invariant — see the x86_64 implementation for what that costs.
pub fn vdso_tsc_mult() -> Option<u64> {
    #[cfg(target_arch = "x86_64")]
    {
        super::arch::timer::vdso_tsc_mult()
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        None
    }
}

/// The same scale as [`vdso_tsc_mult`], respelt as the numerator/denominator
/// pair the Zircon vDSO divides by, plus the counter's frequency in Hz, which
/// is what that vDSO's `zx_ticks_per_second` hands back verbatim.
///
/// Answers `None` exactly when `vdso_tsc_mult` does, so a caller cannot
/// publish one clock's rate under the other's rules.
pub fn vdso_tsc_ratio() -> Option<(u32, u32, u64)> {
    #[cfg(target_arch = "x86_64")]
    {
        super::arch::timer::vdso_tsc_ratio()
    }
    #[cfg(target_arch = "riscv64")]
    {
        super::arch::timer::vdso_time_ratio()
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "riscv64")))]
    {
        None
    }
}

/// The raw counter reading this boot calls time zero, which userspace must
/// subtract before scaling by [`vdso_tsc_mult`] to get the same monotonic
/// nanoseconds the kernel reports.
///
/// Meaningless when `vdso_tsc_ratio` answers `None`. Zero on riscv64, where
/// the kernel scales the raw `time` CSR with no base of its own.
pub fn vdso_tsc_base() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        super::arch::timer::vdso_tsc_base()
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        0
    }
}

/// Treat the TSC as usable by userspace regardless of what CPUID reports.
///
/// Set from the kernel command line (`VDSOFORCE=1`); a no-op off x86_64. See
/// the x86_64 implementation for when this is sound.
pub fn set_force_tsc_invariant(force: bool) {
    #[cfg(target_arch = "x86_64")]
    super::arch::timer::set_force_tsc_invariant(force);
    #[cfg(not(target_arch = "x86_64"))]
    let _ = force;
}

/// Notified whenever the parameters userspace reads the clock through may have
/// changed: the wall-clock offset, or the TSC's fitness to be read at all.
///
/// A callback rather than a direct call because the clock lives here and the
/// vDSO — a Linux ABI object — lives in the personality above, which this crate
/// must not depend on. Registered once, when the vDSO image is first built.
static CLOCK_OBSERVER: AtomicUsize = AtomicUsize::new(0);

/// Register the clock-parameter observer. Later registrations replace earlier
/// ones; in practice there is exactly one, installed before any process runs.
pub fn set_clock_observer(observer: fn()) {
    CLOCK_OBSERVER.store(observer as usize, Ordering::Release);
    // Publish the current values immediately: the observer exists to keep a
    // copy in step, and it starts out with no copy at all.
    observer();
}

/// Invoke the observer, if one is registered.
pub(crate) fn notify_clock_changed() {
    let observer = CLOCK_OBSERVER.load(Ordering::Acquire);
    // Soft-smash can leave a truncated .text low32 in this AtomicUsize, and
    // this is about to `transmute` it and *call* it. The high-bits test this
    // used to be caught the truncation and nothing else: every stack and
    // physmap address in the kernel half shares those bits, so a slot
    // scribbled with a stack pointer -- the commonest residue of all, and the
    // one the whole soft-smash hunt is about -- passed the guard and was
    // jumped to. A function pointer belongs in `.text`; ask that.
    //
    // Asked through `lock::fn_slot`, which is where the kernel's other six hook
    // slots ask it too, and no longer only on x86_64: the window is published
    // from the x86_64 boot path alone, so the other two get `Unchecked` and the
    // same behaviour they had, but the day either publishes one they are
    // covered without a second guard being written.
    //
    // `classify` and not `live_fn` because the two refusals are not the same
    // news: an unregistered observer is every boot before the vDSO is built,
    // and a foreign word is a smash to note.
    use lock::fn_slot::Slot;
    let (text_lo, text_hi) = lock::fn_slot::text_range();
    match lock::fn_slot::classify(observer, text_lo, text_hi) {
        Slot::Empty => return,
        Slot::Foreign => {
            zcore_drivers::utils::note_heap_smash_suspected();
            return;
        }
        Slot::Text | Slot::Unchecked => {}
    }
    // Safe: the only value ever stored is a `fn()` cast from a live
    // function pointer, and it is never unregistered (unless smashed).
    let observer: fn() = unsafe { core::mem::transmute(observer) };
    observer();
}

hal_fn_impl! {
    impl mod crate::hal_fn::timer {
        fn timer_enable() {
            super::arch::timer_init();
        }

        fn timer_now() -> Duration {
            super::arch::timer::timer_now()
        }

        fn timer_set(deadline: Duration, callback: Box<dyn FnOnce(Duration) + Send + Sync>) {
            let _ = Self::timer_set_cancellable(deadline, callback);
        }

        fn timer_cancel(timer: TimerId) {
            // The callback is dropped after the heap's lock: it may own the
            // last reference to anything.
            let _callback = {
                // Its own heap, or another CPU's if that one is free right
                // now. Never a wait for another CPU's heap: see
                // `try_drain_cpu_heap`. A timer left behind is what every
                // timer was before this function existed.
                let heap = if timer.cpu == timer_cpu() {
                    Some(TIMER_HEAPS[timer.cpu].lock())
                } else {
                    TIMER_HEAPS[timer.cpu].try_lock()
                };
                let Some(mut heap) = heap else {
                    return;
                };
                let led = heap.next_ns();
                let callback = heap.cancel(timer.key);
                // The count stays programmed for whatever it was: at worst
                // one interrupt that finds nothing due, and the next timer
                // set within that span costs no write to the count at all.
                let leads = heap.next_ns();
                if leads != led {
                    publish_deadline(timer.cpu, leads);
                }
                callback
            };
        }

        fn timer_set_cancellable(
            deadline: Duration,
            callback: Box<dyn FnOnce(Duration) + Send + Sync>,
        ) -> Option<TimerId> {
            debug!("Set timer at: {:?}", deadline);
            // Mutex::lock() uses push_off/pop_off which already handles interrupt
            // disabling. Manual intr_off/on here would bypass the noff accounting
            // and cause "RefCell already borrowed" panics under SMP.
            // This CPU's own heap: it is the one whose LAPIC is armed below
            // and the one whose tick will run the callback, so no other core
            // is woken for it.
            let cpu = timer_cpu();
            let mut t = TIMER_HEAPS[cpu].lock();
            let key = t.add(deadline, callback);
            // Republish this CPU's earliest deadline so its own fast-path tick
            // (and the stray sweep) observe it. Done under the lock so
            // concurrent updates can't race with `timer_tick`'s post-expire
            // publish.
            let next = t.next_ns();
            publish_deadline(cpu, next);
            // Bring this CPU's timer forward to the new deadline if it is
            // nearer than the pending fire. Without this the timer would only
            // be noticed on the next 4 ms tick, which is the whole of the
            // sleep/poll/select latency gap against Linux. Done while still
            // holding the (IRQ-disabling) heap lock so we cannot migrate
            // between reading `cpu_id` and writing that CPU's local APIC.
            #[cfg(target_arch = "x86_64")]
            if next != NO_DEADLINE {
                arm_deadline(duration_to_ns(timer_now()), next);
            }
            drop(t);
            Some(TimerId { cpu, key })
        }

        fn timer_tick() {
            crate::kstats::note_timer_tick();
            // A shootdown whose IPI could not be sent to this CPU waits for
            // this drain (`common::ipi::reach`): one queue peek when idle.
            crate::common::ipi::tlb_shootdown_pump();
            // Mark the *entire* tick — not only Box callbacks. Pre-loop work
            // (cursor blink → DisplayScheme vtable, xHCI poll → EventListener
            // handlers, mono_floor → CLOCK_OBSERVER) also does indirect calls
            // from IRQ context with no current thread. A null-range EXECUTE
            // #PF there used to report `in_timer_callback=false` and halt;
            // with the flag raised the x86_64 trap path can skip a bad call
            // when `[rsp]` still holds a valid `.text` return.
            super::percpu::begin_timer_callback();

            // Program this CPU's debug registers from the globally-published
            // watchpoint request, if one changed since the last tick. A pure
            // generation compare (one relaxed load) when nothing is armed —
            // WP_GEN stays 0 on a normal boot, so this never touches DR. It goes
            // live only after the null-execute path auto-arms a write-watch on
            // the zeroed stack run (see `dump_null_execute_stack_once`), which is
            // what finally lets the #DB trap name the zero-writer's rip. Without
            // this call the whole watchpoint facility was dead code: the request
            // was published but no CPU ever loaded it into DR0.
            //
            // (Generation 2 of the null-exec hunt: the same sync now also keeps
            // DR0-DR3 loaded with the live executors' write-once spine slots,
            // so the corruptor traps with its rip — see `watchpoint.rs`.)
            crate::watchpoint::sync_this_cpu();

            // Spine-slot sweep (null-exec hunt): verify this CPU's live executors'
            // write-once `[stack_top-0x508]` return slot each tick. This names
            // the smash within ~one tick of the write — usually while the
            // victim coroutine is still deep, BEFORE its fatal `ret`-to-0 —
            // even if the debug registers missed the store. ≤16 relaxed loads
            // when healthy. Printing uses the IRQ-safe spin serial writer.
            #[cfg(target_arch = "x86_64")]
            if let Some(s) = ::executor::spine_verify() {
                ::executor::note_heap_smash_suspected();
                // Detection self-heals per slot (see `spine_verify`), so each
                // report is a distinct write; cap the total anyway so a
                // pathological repeat writer cannot own the console.
                if s.ordinal < 12 {
                crate::console::serial_write_fmt_spin(format_args!(
                    "\n[spine-smash] #{}: executor id={} spine slot {:#x} \
                     (stack {:#x}..{:#x}) expected {:#x} found {:#x}\n",
                    s.ordinal + 1,
                    s.exec_id,
                    s.slot,
                    s.stack_base,
                    s.stack_top,
                    s.expected,
                    s.found,
                ));
                if s.ordinal == 0 {
                    crate::console::serial_write_fmt_spin(format_args!(
                        "[spine-smash] blob [{:#x}..{:#x}) = {} bytes \
                         (top-relative [-{:#x}..-{:#x}))\n",
                        s.blob_lo,
                        s.blob_hi,
                        s.blob_hi - s.blob_lo,
                        s.stack_top.saturating_sub(s.blob_lo),
                        s.stack_top.saturating_sub(s.blob_hi),
                    ));
                    // Cross-CPU context: what every core was doing at its last
                    // tick — the writer is at most one tick away on one of
                    // them.
                    crate::kstats::dump_last_tick_rips();
                }
                }
            }

            // Soft-smash sticky AND hard guards installed: the heap/stack is
            // corrupt but growth-overflow is ruled out. This USED to halt the
            // CPU here. Isolation-first: do NOT halt — force-skip every dangerous
            // dyn dispatch (below) so the timer path cannot call through a
            // smashed fat-ptr, while the CPU keeps running so `oops` can isolate
            // the guilty task and the rest of the system carries on. Warn once,
            // not at 250 Hz.
            let smash_force_skip = {
                let (hard, _) = ::executor::hard_guard_executor_counts();
                hard > 0
                    && (::executor::heap_smash_suspected()
                        || zcore_drivers::utils::heap_smash_suspected())
            };
            if smash_force_skip {
                note_timer_callback_skipped();
                static WARNED: core::sync::atomic::AtomicBool =
                    core::sync::atomic::AtomicBool::new(false);
                if !WARNED.swap(true, core::sync::atomic::Ordering::Relaxed) {
                    crate::console::serial_write_str(
                        "\n[soft-smash] timer_tick: smash sticky + hard guards — skipping \
                         ALL timer dyn dispatch from here on (kernel stays up; \
                         isolation-first, no halt)\n",
                    );
                }
            }

            // Idle IRQ + smash sticky / null stack top / near-overflow: skip
            // ALL dyn dispatch this tick (cursor, HID poll, Box callbacks).
            // Calling through a half-smashed fat-ptr with no current thread is
            // the `rip=0` / `[rsp0]=0` desktop bring-up halt.
            let skip_dyn = smash_force_skip
                || ::executor::irq_should_skip_dyn_dispatch()
                || (::executor::irq_on_idle_executor()
                    && zcore_drivers::utils::heap_smash_suspected());

            // Blink the framebuffer text cursor. Cheap (one atomic load) on most
            // ticks; must run before the lock-free deadline fast-path below so it
            // keeps blinking while the system is idle with no pending timers.
            if !skip_dyn {
                crate::console::cursor_blink_tick();
            }

            let now = timer_now();

            // `/proc/perf/kernel` "timer why": what this fire was for, read
            // before anything below re-arms the CPU. Measurement only.
            #[cfg(target_arch = "x86_64")]
            let (why_tick_due, why_idle_armed) = {
                let due = TICK_DUE_NS[timer_cpu()].load(Ordering::Relaxed);
                (
                    due == 0 || duration_to_ns(now).saturating_add(WHY_TICK_SLACK_NS) >= due,
                    super::percpu::timer_idle_armed(),
                )
            };
            #[cfg(not(target_arch = "x86_64"))]
            let (why_tick_due, why_idle_armed) = (true, false);
            let why_in_halt = crate::kstats::current_cpu_in_idle();
            let why = |ran: usize| {
                crate::timer_why::note_fire(
                    timer_cpu(),
                    crate::timer_why::classify(ran, why_tick_due, why_idle_armed),
                    ran,
                    why_in_halt,
                );
            };

            // Gap since this CPU's previous tick: a CPU that did not run for
            // tens of ms shows up here (see `kstats::note_tick_gap`). The
            // nominal period is the bound this tick was PROGRAMMED for, not
            // the fast one: an idle CPU that slept its stretched 50 ms on
            // purpose is not a late tick, and counting it as one would bury
            // the busy gaps that are the real signal.
            #[cfg(target_arch = "x86_64")]
            let programmed_ns = tick_bound_ns();
            #[cfg(target_arch = "x86_64")]
            crate::kstats::note_tick_gap(duration_to_ns(now), programmed_ns);

            // A stretch this CPU no longer deserves. `timer_idle_exit` is the
            // ordinary way out, but it is reached from the thread-switch poll
            // and the idle callback, and neither runs if this CPU was woken
            // straight into kernel work. Left standing, the flag would keep a
            // 50 ms preemption ceiling on a CPU that is running a task.
            //
            // `irq_on_idle_executor` answers `false` both for "an executor is
            // current" and for "its runtime lock is held, so unknown", and
            // both are the safe direction here: the only thing lost is idle
            // savings on this one CPU until its next halt.
            #[cfg(target_arch = "x86_64")]
            if super::percpu::timer_idle_armed() && !::executor::irq_on_idle_executor() {
                clear_idle_stretch();
            }

            // Maintain the cross-CPU monotonic floor (and watch for TSC skew)
            // at tick rate, so `timer_now()`'s invariant-TSC fast path can skip
            // the globally-contended RMW on every clock read.
            #[cfg(target_arch = "x86_64")]
            super::arch::timer::mono_floor_tick(duration_to_ns(now));

            // Background USB-HID poll. `timer_tick` fires on *every* CPU at up to
            // 250 Hz, but the single shared xHCI controller only needs HID-rate
            // sampling, so rate-limit the poll to ~125 Hz across all CPUs: the
            // first CPU to see the interval elapse claims the slot via CAS and
            // polls; the others skip it. This collapses ~250 Hz × N_CPU MMIO
            // polls — plus contention on the two global xHCI spinlocks — into
            // ~125 Hz total. Active stdin reads still poll input at full rate
            // through the io_wait path, so key latency is unaffected.
            #[cfg(all(target_arch = "x86_64", not(feature = "no-pci")))]
            {
                // IRQs nest on the coroutine stack. Near overflow / smash
                // suspect: skip HID poll (`EventListener::trigger` walking
                // `Box<dyn Fn>`). MSI + io_wait still deliver input.
                if !skip_dyn {
                    let now_ns = duration_to_ns(now);
                    let last = XHCI_LAST_POLL_NS.load(Ordering::Relaxed);
                    if now_ns.saturating_sub(last) >= XHCI_POLL_INTERVAL_NS
                        && XHCI_LAST_POLL_NS
                            .compare_exchange(last, now_ns, Ordering::AcqRel, Ordering::Relaxed)
                            .is_ok()
                    {
                        crate::kstats::note_hid_poll_timer(); // [diag]
                        zcore_drivers::usb::xhci_hid::poll();
                    }
                }
            }
            // Adaptive thermal P-state governor: each CPU samples its own
            // temperature and nudges its HWP/CPPC ceiling to stay cool. Self
            // rate-limited to ~1 Hz per core, so cheap to call every tick; runs
            // before the deadline fast-path so it ticks under load too (when the
            // package is hot but there are no expiring timers).
            #[cfg(target_arch = "x86_64")]
            super::arch::power::thermal_governor_tick();
            // `/proc/perf/cpu`: once a second, a row of how this CPU really
            // ran (clock, naps, heat, run queue). Reads only; ~1 Hz per CPU.
            {
                let cpu = crate::cpu::cpu_id() as usize;
                #[cfg(target_arch = "x86_64")]
                let hw = super::arch::power::trace_hw_sample;
                #[cfg(not(target_arch = "x86_64"))]
                let hw = crate::cpu_trace::HwSample::default;
                crate::cpu_trace::tick(cpu, duration_to_ns(now), hw, || {
                    ::executor::cpu_runnable(cpu).map_or(u8::MAX, |n| n.min(254) as u8)
                });
            }

            // Re-establish this CPU's 4 ms scheduler-tick bound and re-arm for
            // the earliest pending deadline inside it. Done before the fast
            // path below so a tick that expires nothing still restores the
            // period after a short deadline arm shortened it.
            #[cfg(target_arch = "x86_64")]
            rearm_after_tick(duration_to_ns(now));

            // Lock-free fast path: if the earliest pending deadline hasn't
            // arrived yet, skip the mutex entirely. Saves a spinlock acquire
            // per CPU per tick (250 Hz × N CPUs), which is the dominant
            // contention on the timer mutex under SMP.
            let now_ns = duration_to_ns(now);
            let me = timer_cpu();
            let mine_due = is_due(now_ns, NEXT_DEADLINE_NS[me].load(Ordering::Acquire));
            // Stray adoption: a heap whose owner stopped taking ticks would
            // hold its callbacks for ever, so any ticking CPU serves one that
            // has fallen more than `STRAY_LAG_NS` behind. One relaxed load per
            // tick when no other CPU has a timer armed, and one deadline read
            // per CPU that has -- never `MAX_CORE_NUM` of them, which is what
            // this cost before `ARMED_CPUS` existed. No other heap is ever
            // locked unless something is genuinely late.
            let stray = if skip_dyn {
                None
            } else {
                crate::deadline::stray_deadline_cpu_armed(
                    now_ns,
                    me,
                    ARMED_CPUS.load(Ordering::Acquire),
                    STRAY_LAG_NS,
                    |cpu| NEXT_DEADLINE_NS[cpu].load(Ordering::Acquire),
                )
            };
            if skip_dyn || (!mine_due && stray.is_none()) {
                // On skip_dyn leave the heap untouched so live one-shots
                // (DRM flip, poll wakers) still fire on a later safer tick.
                why(0);
                super::percpu::end_timer_callback();
                return;
            }
            // Drain the due callbacks and republish the next deadline while
            // holding the heap lock, then RELEASE it before invoking them.
            // Running a callback under the lock would deadlock: periodic
            // timers (POSIX timers, timerfd) re-arm themselves by calling
            // `timer_set`, which re-locks this same heap on this same CPU.
            // `drain_cpu_heap` drops the guard before returning, which is what
            // makes that re-entrancy safe.
            let mut expired = if mine_due {
                drain_cpu_heap(me, now)
            } else {
                DueCallbacks::new()
            };
            // `try_drain_cpu_heap`, never a blocking lock: see its comment.
            if let Some(adopted) = stray.and_then(|other| try_drain_cpu_heap(other, now)) {
                TIMER_STRAYS.fetch_add(adopted.len() as u64, Ordering::Relaxed);
                expired.extend(adopted);
            }
            // Fat-ptr gate (null / non-kernel vtable e.g. `0x13446`): same as
            // EventListener / x86_apic. High-bits rejects smash residue without
            // the PR #759 false-positive null-only sniff. Also abort the rest
            // of this tick if soft-smash was sticky-noted mid-pass.
            why(expired.len());
            let mut smash_abort = false;
            for callback in expired {
                if smash_abort
                    || ::executor::heap_smash_suspected()
                    || zcore_drivers::utils::heap_smash_suspected()
                {
                    if !smash_abort {
                        note_timer_callback_skipped();
                        smash_abort = true;
                    }
                    core::mem::forget(callback);
                    continue;
                }
                if !zcore_drivers::utils::dyn_fat_ptr_live(&callback) {
                    core::mem::forget(callback);
                    continue;
                }
                // [diag] Publish which callback is about to run, so a fault
                // inside it can name the exact closure instead of "somewhere
                // in the tick". Read back by the trap path's zero-chain dump;
                // symbolize the vtable with llvm-addr2line to identify the
                // arming call site's closure type. Two relaxed stores per
                // callback — noise-level next to the dyn dispatch itself.
                {
                    let words = &callback as *const _ as *const usize;
                    // SAFETY: a Box<dyn FnOnce> is exactly {data, vtable}.
                    let (data, vtable) = unsafe { (*words, *words.add(1)) };
                    crate::kstats::note_timer_cb(data as u64, vtable as u64);
                    crate::timer_why::note_callback_vtable(vtable as u64);
                }
                callback(now);
                crate::kstats::note_timer_cb(0, 0);
            }
            // Callbacks routinely re-arm periodic timers (POSIX timers,
            // timerfd, socket retransmits) via `timer_set`, which arms against
            // the clock as it was *before* they ran. Re-arm once more from the
            // republished deadline so a re-armed short timer is honoured on
            // this tick rather than waiting for the next one.
            #[cfg(target_arch = "x86_64")]
            {
                let next = NEXT_DEADLINE_NS[timer_cpu()].load(Ordering::Acquire);
                if next != NO_DEADLINE {
                    arm_deadline(duration_to_ns(timer_now()), next);
                }
            }
            super::percpu::end_timer_callback();
        }

        fn timer_idle_enter() {
            #[cfg(target_arch = "x86_64")]
            {
                let cpu = timer_cpu();
                if !may_go_tickless(cpu) {
                    // A CPU that never stretches has nothing to clear; one that
                    // stretched before `tickless=off` was lowered does, and
                    // this is where it comes back.
                    clear_idle_stretch();
                    return;
                }
                // Raise the flag and then re-arm through the ORDINARY path: the
                // flag widens `tick_bound_ns`, and `rearm_after_tick` still
                // shortens the span for this CPU's own earliest deadline, with
                // the same `MIN_ARM_NS` floor and the same hysteresis as every
                // other arm. The first attempt wrote the LAPIC count by hand
                // here, which is how the flag and `ARMED_NS` came to disagree.
                let now_ns = duration_to_ns(timer_now());
                if !crate::deadline::stretch_is_worth_it(
                    now_ns,
                    NEXT_DEADLINE_NS[cpu].load(Ordering::Acquire),
                    super::arch::timer::fast_tick_ns(),
                ) {
                    // Its own timer fires inside the fast tick anyway, so the
                    // stretch would arm the very same count. Leave the flag
                    // down and write nothing: with the flag down there is also
                    // nothing for `timer_idle_exit` to undo.
                    return;
                }
                super::percpu::set_timer_idle_armed(true);
                rearm_after_tick(now_ns);
            }
        }

        fn timer_idle_exit() {
            // Resuming real work: back to the full-rate scheduler tick so
            // preemption runs at its normal cadence.
            #[cfg(target_arch = "x86_64")]
            clear_idle_stretch();
        }
    }
}
