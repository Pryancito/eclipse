//! The timer heap, and the arithmetic that decides when a CPU's timer fires
//! next.
//!
//! Every sleep, `poll`/`select` timeout, socket retransmit and scheduled
//! wakeup in the system goes through here. Timers used to expire only on the
//! 250 Hz scheduler tick, which put a 4 ms floor under all of them; now the
//! deadline is programmed into the CPU's own timer, so a 1 ms sleep takes
//! about 1 ms. The direction is deliberately one-way — this only ever makes a
//! timer fire *sooner* than the scheduler tick would have, never later —
//! because the previous attempt at the opposite (stretching the period on an
//! idle CPU) left halted CPUs with timers that never expired, which killed
//! keyboard and mouse input.
//!
//! All of it lived in `bare/timer.rs`, which only a bare build compiles, and
//! the arithmetic half of it behind a further `cfg(target_arch = "x86_64")`.
//! Nothing that could report a mistake in it ever compiled a line, and its
//! failures are the quiet kind: a timer that fires late, or a CPU that
//! reprograms its timer four thousand times a second.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::convert::TryFrom;
use core::time::Duration;

/// What [`TimerHeap::next`] reports when no timer is registered, and what the
/// per-CPU fast path compares against to skip the heap lock entirely.
pub const NO_DEADLINE: u64 = u64::MAX;

/// The time a counter running at `hz` needs to advance `ticks`.
///
/// Seconds first and the remainder second, because the obvious spelling
/// (`ticks * 1_000_000_000 / hz`) overflows a `u64` after about 18 seconds of
/// a 1 GHz counter. `ticks % hz` is smaller than `hz`, so the remainder's
/// multiply is safe for any rate a real counter has.
///
/// The spelling this replaces dodged the overflow by rounding the rate down to
/// whole megahertz first, and that is where the precision went: a K210's
/// 7.8 MHz became 7, so every timestamp the kernel took ran **10% fast**, and
/// a board with a timebase under 1 MHz — a 32768 Hz one, say — rounded to zero
/// and divided by it inside the clock read.
///
/// A rate of zero still has no answer here, and a zero-length duration is the
/// one that does least damage: it reads as "no time has passed", where the
/// division would take the machine down inside the timer path.
pub fn ticks_to_duration(ticks: u64, hz: u64) -> Duration {
    if hz == 0 {
        return Duration::ZERO;
    }
    let rem = ticks % hz;
    // `rem < hz`, so the exact sub-second part is `rem * 1e9 / hz` and it is
    // always below 1e9 — but only if the multiply is done wide enough to hold
    // it. In a `u64` it overflows the moment `hz` passes `u64::MAX / 1e9`,
    // about 18.4 GHz, so this used to scale the *rate* down instead
    // (`rem / (hz / 1e9)`) and divide by a truncated one.
    //
    // That is not a rounding error. The truncated divisor is smaller than the
    // real one by up to 1e9 in `hz`, so the answer runs high by up to 5.6%,
    // and a sub-second part that runs high crosses 1e9: at `rem = hz - 1`,
    // `Duration` carries the excess into the seconds. The very next count —
    // `rem = 0`, a whole second further on — then reads about 55 ms *earlier*.
    // A monotonic clock that steps backwards once a second is worse than the
    // overflow this branch was written to avoid.
    //
    // 128 bits hold the product for every `hz`: `rem * 1e9 < 2^64 * 2^30`.
    // x86_64's `TSC_NS_MULT` reached the same conclusion, for the same reason,
    // and there is no rate left that needs a second case.
    let nanos = (rem as u128 * 1_000_000_000 / hz as u128) as u32;
    Duration::new(ticks / hz, nanos)
}

/// [`ticks_to_duration`] for one fixed rate, with the division by `hz` in
/// the sub-second part replaced by a multiply by a precomputed reciprocal.
///
/// `ticks_to_duration` divides a `u128` by `hz` on every call, and a `u128`
/// division is a software routine (`__udivti3`) on every architecture this
/// kernel runs on: aarch64's `timer_now` paid it, plus a read of `CNTFRQ_EL0`,
/// on every clock read -- and the scheduler reads the clock on every tick,
/// every poll and every deadline it arms.
///
/// The reciprocal is `m = floor(2^64 * 1e9 / hz) + 1`, and for a remainder
/// `rem < hz` the answer is `floor(rem * m / 2^64)`. That is **exact**, not an
/// approximation, whenever `hz <= 2^32`: the error `rem * (m - 2^64*1e9/hz) /
/// 2^64` is below `hz / 2^64 <= 1 / hz`, and the fractional part of the exact
/// quotient `rem * 1e9 / hz` is a multiple of `1/hz` below one, so the error
/// can never carry it over the next integer. Rates above `2^32` (no generic
/// timer has one: `CNTFRQ_EL0` is a 32-bit field) keep the exact division.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TickScale {
    hz: u64,
    /// The low and high 64 bits of `m`, which is above `2^64` for any rate
    /// below 1 GHz.
    m_lo: u64,
    m_hi: u64,
}

impl TickScale {
    /// The rate above which [`Self::to_duration`] falls back to the division.
    const EXACT_MAX_HZ: u64 = 1 << 32;

    pub fn new(hz: u64) -> Self {
        let (m_lo, m_hi) = if hz == 0 || hz > Self::EXACT_MAX_HZ {
            (0, 0)
        } else {
            let m = ((1u128 << 64) * 1_000_000_000) / hz as u128 + 1;
            (m as u64, (m >> 64) as u64)
        };
        Self { hz, m_lo, m_hi }
    }

    pub fn hz(&self) -> u64 {
        self.hz
    }

    /// Exactly `ticks_to_duration(ticks, self.hz())`.
    #[inline]
    pub fn to_duration(&self, ticks: u64) -> Duration {
        let hz = self.hz;
        if hz == 0 || hz > Self::EXACT_MAX_HZ {
            return ticks_to_duration(ticks, hz);
        }
        let secs = ticks / hz;
        let rem = ticks - secs * hz;
        // `rem * m / 2^64`, with `m` split at bit 64: the high half's product
        // is already in units of 2^64 and below 1e9, so it cannot overflow.
        let nanos = ((rem as u128 * self.m_lo as u128) >> 64) as u64 + rem * self.m_hi;
        Duration::new(secs, nanos as u32)
    }
}

/// How many ticks of a counter running at `hz` make one period of a `per_sec`
/// hertz tick.
///
/// Never zero. A period of zero ticks does not mean "no tick", it means the
/// timer is already due the instant it is armed — an interrupt that re-arms
/// itself as fast as the CPU can take it, with no cycles left over for the
/// thing the tick was supposed to schedule. That is what a timebase rounded
/// down to zero megahertz used to produce.
pub fn ticks_per_period(hz: u64, per_sec: u64) -> u64 {
    if per_sec == 0 {
        return hz.max(1);
    }
    (hz / per_sec).max(1)
}

/// A `Duration` as whole nanoseconds, saturating.
///
/// The saturation lands on [`NO_DEADLINE`], so a deadline further out than a
/// `u64` of nanoseconds can hold — about 584 years — reads as "no timer
/// registered". That is the right answer for the only thing it can be: a
/// wait that will not end within the life of the machine.
pub fn duration_to_ns(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(NO_DEADLINE)
}

/// The wall clock for monotonic time `mono_ns` and a stored wall-clock
/// `offset`, a two's-complement `i64` kept in a `u64` (the vDSO adds the same
/// number with wrapping `uint64_t` arithmetic). Never earlier than the epoch.
pub fn wall_clock_at(mono_ns: u64, offset: u64) -> Duration {
    let wall = mono_ns as i128 + offset as i64 as i128;
    Duration::from_nanos(wall.clamp(0, u64::MAX as i128) as u64)
}

/// The offset that makes monotonic time `mono_ns` read as `target`, in the
/// encoding [`wall_clock_at`] reads. Negative when `target` is nearer the
/// epoch than `mono_ns`: a clock set behind the uptime, which Linux allows.
pub fn wall_clock_offset_for(target: Duration, mono_ns: u64) -> u64 {
    let delta = target.as_nanos() as i128 - mono_ns as i128;
    delta.clamp(i64::MIN as i128, i64::MAX as i128) as i64 as u64
}

/// Whether the earliest pending deadline has arrived.
///
/// The per-CPU tick asks this before taking the heap lock at all, which is
/// what keeps 250 Hz times however many CPUs off a single mutex.
pub fn is_due(now_ns: u64, next_ns: u64) -> bool {
    now_ns >= next_ns
}

/// The shortest span a CPU's timer is programmed for, and the least an
/// earlier deadline has to gain for it to be programmed again: a timer fires
/// at most this late, and a CPU takes at most 20,000 timer interrupts a
/// second.
///
/// It is the timer slack Linux gives every ordinary thread
/// (`init_task.timer_slack_ns`, 50 us), for the same reason: timers that
/// close together share an interrupt. It was 200 us, and a sleep of 1 us
/// came back 219 us late where Linux's came back 55.
pub const MIN_ARM_NS: u64 = 50_000;

/// How long to program a CPU's timer for, to serve a deadline at `target_ns`.
///
/// `None` means leave it alone: it is already set to fire at least this soon.
/// The answer is bounded below by `min_arm_ns`, which bounds the worst-case
/// interrupt rate the way Linux's `min_delta_ns` does, and above by the
/// scheduler tick, because preemption and the per-tick housekeeping have to
/// keep running whatever the timer heap wants.
///
/// `armed_ns` of `0` means this CPU has not been armed by this mechanism yet
/// and is treated as infinitely far away, so the first arm always takes.
pub fn arm_span(
    now_ns: u64,
    target_ns: u64,
    tick_due_ns: u64,
    armed_ns: u64,
    tick_ns: u64,
    min_arm_ns: u64,
) -> Option<u64> {
    // Before this CPU's first tick there is no recorded due time; a full
    // period from now still bounds the clamp below.
    let tick_due = if tick_due_ns == 0 {
        now_ns.saturating_add(tick_ns)
    } else {
        tick_due_ns
    };
    let target = target_ns.min(tick_due);
    // Hysteresis: reprogram only when it buys a whole `min_arm_ns`. Without
    // it a stream of timers with slightly-decreasing deadlines — a busy
    // poll/select loop, socket retransmits — reprograms on every `timer_set`,
    // and each reprogram restarts the countdown.
    if armed_ns != 0 && target.saturating_add(min_arm_ns) >= armed_ns {
        return None;
    }
    // `max` on the upper bound, not a bare `clamp`: `clamp` panics when its
    // bounds cross, and these two are separate constants — one a property of
    // the interrupt controller, the other of the scheduler — with nothing
    // tying them together. A tick rate above 5 kHz would have made every arm
    // panic, inside the timer interrupt.
    Some(
        target
            .saturating_sub(now_ns)
            .clamp(min_arm_ns, tick_ns.max(min_arm_ns)),
    )
}

/// How long to program a CPU's timer for, at the end of a scheduler tick.
///
/// `None` means there is nothing to bring the timer forward for, and the
/// freshly restored full-rate period stands.
///
/// A deadline already at or behind `now_ns` gets `None` too, and that is the
/// point: it is about to be drained by this very tick, so arming for it buys
/// nothing — and when the tick *cannot* drain it, which is what happens once
/// the smash detector makes a tick skip every indirect call, arming for a
/// deadline that stays in the past re-arms at the floor on every tick
/// forever. That is a twenty-kilohertz interrupt storm on a CPU that is
/// supposed to be limping along so the fault can be reported.
pub fn rearm_span(
    now_ns: u64,
    next_ns: u64,
    tick_due_ns: u64,
    tick_ns: u64,
    min_arm_ns: u64,
) -> Option<u64> {
    if next_ns == NO_DEADLINE || next_ns <= now_ns {
        return None;
    }
    arm_span(
        now_ns,
        next_ns,
        tick_due_ns,
        tick_due_ns,
        tick_ns,
        min_arm_ns,
    )
}

/// A now-relative nanosecond span in timer counts, at `hz` counts a second.
///
/// Never zero — a count of zero stops the timer outright — and never past
/// what the count register can hold.
pub fn counts_for(hz: u64, ns: u64) -> u32 {
    // A plain product: two `u64`s cannot overflow a `u128`, so the saturation
    // that used to be written here was a branch nothing could take.
    let counts = (hz as u128) * (ns as u128) / 1_000_000_000;
    counts.clamp(1, u32::MAX as u128) as u32
}

/// Whether the tick has to write the timer's initial count, given the count
/// this CPU last wrote (`0`: unknown) and the one it wants now.
///
/// In periodic mode the timer reloads the count it was last given at every
/// fire, so writing the same value again right after a fire changes nothing
/// that matters (the next fire comes a handler's length sooner, never later).
/// It cost every tick on every CPU a WRMSR or an uncached MMIO write. A value
/// nobody recorded is always written.
pub fn tick_count_write_needed(last: u32, count: u32) -> bool {
    last == 0 || last != count
}

/// The counts in one scheduler tick, at `hz` counts a second.
pub fn counts_per_tick(hz: u64, ticks_per_sec: u64) -> u32 {
    if ticks_per_sec == 0 {
        return u32::MAX;
    }
    (hz / ticks_per_sec).clamp(1, u32::MAX as u64) as u32
}

/// The one CPU that keeps the full-rate tick however idle it is.
///
/// Linux calls it the timekeeper and keeps one for the same reason: some
/// per-tick work belongs to the machine, not to a CPU. On this kernel that is
/// the xHCI HID poll and the text cursor blink, both claimed by whichever core
/// ticks first and neither of which has an owner.
///
/// The boot CPU, because it is the only id guaranteed to exist and be online:
/// an AP can be absent (`smp=1`), capped out (`smp=<N>`) or simply fail to
/// start, and a timekeeper that was never brought up is no timekeeper.
pub const TIMEKEEPER_CPU: usize = 0;

/// Whether `cpu` may stretch its tick past the scheduler period when it runs
/// out of work.
///
/// **This is the rule the first attempt at tickless idle did not have, and the
/// reason it killed the keyboard.** It stretched every idle CPU, so on an idle
/// machine the HID poll — which any ticking core may claim, rate-limited to
/// ~125 Hz between them — was reached at the stretched rate by all of them,
/// and input went with it. Keeping [`TIMEKEEPER_CPU`] at full rate means the
/// path that died is the path that cannot stop running.
///
/// The deadline timer is the other condition and not a detail: the stretch is
/// expressed by re-arming this CPU's timer for a wider bound, and with the
/// deadline timer off there is no re-arm — only a fixed periodic count that
/// nothing would ever bring back.
pub fn may_stretch_tick(cpu: usize, tickless_on: bool, deadline_timer_on: bool) -> bool {
    tickless_on && deadline_timer_on && cpu != TIMEKEEPER_CPU
}

/// Whether taking the stretch would actually widen anything for this CPU.
///
/// Expressing a stretch costs LAPIC writes: the flag widens the bound, but
/// the re-arm that follows still shortens the span back to this CPU's own
/// earliest deadline. So a CPU whose next deadline is already inside the fast
/// tick arms the very same count it had — the writes buy nothing, and on a
/// machine that idles and wakes thousands of times a second (boot is exactly
/// that) they are pure cost. A CPU that owns no deadline at all is the case
/// the stretch exists for, so it always qualifies.
pub fn stretch_is_worth_it(now_ns: u64, next_ns: u64, fast_tick_ns: u64) -> bool {
    if next_ns == NO_DEADLINE {
        return true;
    }
    next_ns.saturating_sub(now_ns) > fast_tick_ns
}

/// Which *other* CPU's timer heap, if any, has fallen so far behind that the
/// CPU taking its own tick should drain it on the owner's behalf.
///
/// Timer heaps are per-CPU — the CPU that armed a timer is the one whose
/// LAPIC is programmed for it and the one that runs its callback, which is
/// what keeps one program's timers from waking every core (Linux keeps a
/// `timer_base` per CPU for the same reason). The cost of that split is that
/// a heap whose owner stops taking ticks would hold its callbacks for ever:
/// an AP that never came online but whose id was briefly current, a core
/// parked in a long interrupts-off stretch, an architecture that only arms
/// the boot CPU's timer.
///
/// So every ticking CPU adopts a deadline that is overdue by more than
/// `lag_ns`. `next` is the published earliest deadline per CPU, indexed by
/// dense logical id, with [`NO_DEADLINE`] where nothing is pending; `me` is
/// the caller, which drains its own heap through the normal path and is
/// skipped here. The answer is the *most* overdue one, so a run of late heaps
/// is cleared oldest-first, one per tick.
///
/// `lag_ns` has to be more than one scheduler tick or a CPU would steal
/// timers its owner was about to serve itself, turning the per-CPU split back
/// into the all-CPUs-wake-for-every-timer it exists to undo.
pub fn stray_deadline_cpu(now_ns: u64, me: usize, next: &[u64], lag_ns: u64) -> Option<usize> {
    // The slice form answers the same question through the masked one, so the
    // tests written against this signature also pin the version the tick runs.
    let armed = armed_mask(next);
    stray_deadline_cpu_armed(now_ns, me, armed, lag_ns, |cpu| next[cpu])
}

/// Which CPUs in `next` have anything pending at all, as a bitmask.
///
/// Only a test builds the mask this way; the kernel maintains it as deadlines
/// are published (see `timer::ARMED_CPUS`), which is the whole point.
pub fn armed_mask(next: &[u64]) -> u64 {
    let mut armed = 0u64;
    for (cpu, &next_ns) in next.iter().enumerate().take(64) {
        if next_ns != NO_DEADLINE {
            armed |= 1u64 << cpu;
        }
    }
    armed
}

/// [`stray_deadline_cpu`] driven by a bitmask of the CPUs that have anything
/// pending, asking for a deadline only where the mask says there is one.
///
/// **Why the mask.** The slice form reads every slot, which on this kernel
/// means `MAX_CORE_NUM` — 64 — `Acquire` loads, from every CPU, on every
/// timer tick: the caller even built the snapshot as a 512-byte array on the
/// tick's own stack. Those loads are not free the way a local array's would
/// be. Each slot is another CPU's published deadline, written by that CPU
/// whenever it arms or expires a timer, so reading all 64 pulls other cores'
/// cachelines to this one at 250 Hz per CPU, and the lines bounce straight
/// back when their owners next write them. At `-smp 20` that is 5.000 sweeps
/// a second over 64 shared slots to answer a question that is "no" on every
/// healthy tick — the stray sweep exists for a core that has STOPPED ticking,
/// which is not the normal case.
///
/// With the mask the normal answer costs one load: a machine where nobody
/// else has a timer armed (and an idle one where nobody has) returns before
/// reading any deadline at all, and a two-CPU machine reads at most one. The
/// loop then visits only armed CPUs instead of all 64, so what it costs
/// follows how many timers are actually pending rather than how many CPU
/// slots the kernel was compiled for.
///
/// The mask may lag the deadlines it describes — it is published alongside
/// them, not atomically with them — and both directions are harmless: a bit
/// set for a CPU that has since emptied its heap costs one `NO_DEADLINE` load
/// and is skipped, and a bit missing for a CPU that has just armed one costs
/// at most one tick of extra latency on a callback the sweep only looks at
/// once it is already `lag_ns` late.
pub fn stray_deadline_cpu_armed(
    now_ns: u64,
    me: usize,
    armed: u64,
    lag_ns: u64,
    mut next_of: impl FnMut(usize) -> u64,
) -> Option<usize> {
    let mut bits = if me < 64 {
        armed & !(1u64 << me)
    } else {
        armed
    };
    if bits == 0 {
        return None;
    }
    let cutoff = now_ns.checked_sub(lag_ns)?;
    let mut worst: Option<(usize, u64)> = None;
    while bits != 0 {
        let cpu = bits.trailing_zeros() as usize;
        bits &= bits - 1;
        let next_ns = next_of(cpu);
        if next_ns == NO_DEADLINE || !is_due(cutoff, next_ns) {
            continue;
        }
        if worst.is_none_or(|(_, w)| next_ns < w) {
            worst = Some((cpu, next_ns));
        }
    }
    worst.map(|(cpu, _)| cpu)
}

/// What names one timer in a [`TimerHeap`], so it can be taken back out.
///
/// `index` is the timer's place in the heap's table and `turn` says which of
/// the timers that have had that place it is: a key outlives its timer, and
/// must not take out the next one to be given the same place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimerKey {
    index: u32,
    turn: u32,
}

/// A timer's place in line: its deadline, and where its callback is kept.
struct TimerEvent {
    deadline: Duration,
    index: u32,
}

/// The callback of the timer that has a place in the table, and where in
/// the heap its event is.
#[derive(Default)]
struct TimerPlace {
    turn: u32,
    at: u32,
    callback: Option<TimerCallbackBox>,
}

/// A timer set with `timer_set_cancellable`: the CPU whose heap holds it and
/// its key there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimerId {
    pub(crate) cpu: usize,
    pub(crate) key: TimerKey,
}

/// A minimal timer heap.
///
/// Unlike `naive_timer::Timer`, whose `expire()` runs every due callback
/// *inline while the heap is borrowed*, this type separates draining from
/// invoking: [`Self::drain_expired`] pops the due events and returns their
/// callbacks so the caller can drop the heap lock BEFORE running them. That
/// is essential — timer callbacks re-arm periodic timers by calling
/// `timer_set`, which re-locks the heap; running them under the lock is a
/// same-CPU re-entrant self-deadlock.
///
/// A timer its owner no longer wants comes out with [`Self::cancel`]. It used
/// to stay until its deadline: the owner only told the callback to do
/// nothing, and the CPU was still armed for it and interrupted to find out.
/// A wait with a timeout that ends early, which is nearly every one, left
/// one such interrupt behind; a small TCP echo through the stack process
/// took more timer interrupts for the dead than it took for anything else.
///
/// The heap is kept by hand, each timer knowing where in it its event is,
/// so that cancelling takes that one event out: no search, nothing left
/// behind for the deadline to clear (a program that reads with a timeout of
/// a minute, thousands of times a second, would leave a minute's worth), and
/// no memory asked for or given back per timer, which a tree of timers did
/// every time the only timer of a CPU came or went.
#[derive(Default)]
pub struct TimerHeap {
    /// A binary min-heap on the deadline.
    events: Vec<TimerEvent>,
    places: Vec<TimerPlace>,
    /// Places of the table that hold no timer.
    free: Vec<u32>,
}

/// The callback a timer owns.
type TimerCallbackBox = Box<dyn FnOnce(Duration) + Send + Sync + 'static>;

impl TimerHeap {
    /// Add a timer, and say what to [`Self::cancel`] it by.
    pub fn add(&mut self, deadline: Duration, callback: TimerCallbackBox) -> TimerKey {
        let index = match self.free.pop() {
            Some(index) => index,
            None => {
                self.places.push(TimerPlace::default());
                (self.places.len() - 1) as u32
            }
        };
        let at = self.events.len();
        self.events.push(TimerEvent { deadline, index });
        let place = &mut self.places[index as usize];
        place.callback = Some(callback);
        place.at = at as u32;
        let turn = place.turn;
        self.rise(at);
        TimerKey { index, turn }
    }

    /// Take a timer back out before it is due. `None` when it already ran,
    /// or was already cancelled. The callback comes back so that the caller
    /// drops it outside the heap's lock.
    pub fn cancel(&mut self, key: TimerKey) -> Option<TimerCallbackBox> {
        let place = self.places.get(key.index as usize)?;
        if place.turn != key.turn || place.callback.is_none() {
            return None;
        }
        let at = place.at as usize;
        Some(self.take_out(at))
    }

    /// Take the event at `at` out of the heap, and its timer out of the
    /// table: the place can be given to another timer, which no key of this
    /// one may take out.
    fn take_out(&mut self, at: usize) -> TimerCallbackBox {
        let event = self.events.swap_remove(at);
        if at < self.events.len() {
            // The last event took the hole: put it where it belongs.
            self.places[self.events[at].index as usize].at = at as u32;
            let at = self.rise(at);
            self.sink(at);
        }
        let place = &mut self.places[event.index as usize];
        place.turn = place.turn.wrapping_add(1);
        self.free.push(event.index);
        place
            .callback
            .take()
            .expect("an event in the heap has its callback in the table")
    }

    /// Swap two events and tell their timers where they are now.
    fn swap(&mut self, a: usize, b: usize) {
        self.events.swap(a, b);
        self.places[self.events[a].index as usize].at = a as u32;
        self.places[self.events[b].index as usize].at = b as u32;
    }

    /// Move the event at `at` towards the front while it is due before its
    /// parent. Says where it ended.
    fn rise(&mut self, mut at: usize) -> usize {
        while at > 0 {
            let parent = (at - 1) / 2;
            if self.events[parent].deadline <= self.events[at].deadline {
                break;
            }
            self.swap(at, parent);
            at = parent;
        }
        at
    }

    /// Move the event at `at` away from the front while a child is due
    /// before it.
    fn sink(&mut self, mut at: usize) {
        loop {
            let left = 2 * at + 1;
            if left >= self.events.len() {
                break;
            }
            let right = left + 1;
            let first = if right < self.events.len()
                && self.events[right].deadline < self.events[left].deadline
            {
                right
            } else {
                left
            };
            if self.events[at].deadline <= self.events[first].deadline {
                break;
            }
            self.swap(at, first);
            at = first;
        }
    }

    /// Deadline of the earliest pending timer, if any.
    pub fn next(&self) -> Option<Duration> {
        self.events.first().map(|e| e.deadline)
    }

    /// The earliest pending deadline in nanoseconds, or [`NO_DEADLINE`].
    ///
    /// This is what gets republished for the other CPUs' fast paths, so the
    /// "nothing pending" case has to be the same number they compare against.
    pub fn next_ns(&self) -> u64 {
        self.next().map(duration_to_ns).unwrap_or(NO_DEADLINE)
    }

    /// How many timers are pending.
    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Pop every event whose deadline is `<= now`, returning their callbacks.
    ///
    /// Nothing due is the usual answer of a tick, and it allocates nothing.
    pub fn drain_expired(&mut self, now: Duration) -> Vec<TimerCallbackBox> {
        let mut ready = Vec::new();
        while let Some(front) = self.events.first() {
            if front.deadline > now {
                break;
            }
            ready.push(self.take_out(0));
        }
        ready
    }
}

/// The counter-to-clock conversion was written once per architecture and only
/// x86_64's had been fixed, in a comment that lists what the other two still
/// did: a `count * 1_000_000_000` that overflows, and a rate rounded down to
/// whole megahertz. These pin the rates real boards actually report.
#[cfg(test)]
mod tick_rate_tests {
    use super::*;

    /// QEMU `virt`, riscv64.
    const QEMU_RISCV: u64 = 10_000_000;
    /// QEMU `virt`, aarch64 — the generic timer's CNTFRQ.
    const QEMU_ARM: u64 = 62_500_000;
    /// Kendryte K210: 7.8 MHz, which is not a whole number of megahertz.
    const K210: u64 = 7_800_000;
    /// A timebase below one megahertz, which is what rounding to megahertz
    /// turned into zero.
    const RTC_32K: u64 = 32_768;

    #[test]
    fn a_counter_is_read_exactly_at_the_rates_boards_report() {
        assert_eq!(
            ticks_to_duration(QEMU_RISCV, QEMU_RISCV),
            Duration::from_secs(1)
        );
        assert_eq!(
            ticks_to_duration(QEMU_ARM, QEMU_ARM),
            Duration::from_secs(1)
        );
        assert_eq!(ticks_to_duration(K210, K210), Duration::from_secs(1));
        assert_eq!(ticks_to_duration(RTC_32K, RTC_32K), Duration::from_secs(1));
        assert_eq!(
            ticks_to_duration(QEMU_RISCV / 1000, QEMU_RISCV),
            Duration::from_millis(1)
        );
    }

    #[test]
    fn a_rate_that_is_not_a_whole_number_of_megahertz_keeps_its_precision() {
        // Rounding 7.8 MHz down to 7 is how the previous spelling read the
        // K210's counter, and 7.8/7 is 11% — every timestamp the kernel took
        // on that board ran fast by a ninth.
        let one_second = ticks_to_duration(K210, K210);
        let as_if_rounded = ticks_to_duration(K210, 7_000_000);
        assert_eq!(one_second, Duration::from_secs(1));
        assert!(
            as_if_rounded > Duration::from_millis(1100),
            "the rounded rate is meant to be visibly wrong here: {:?}",
            as_if_rounded
        );
    }

    #[test]
    fn a_rate_below_a_megahertz_still_tells_the_time() {
        // Rounded to megahertz this rate is zero, and zero is what the clock
        // read divided by.
        assert_eq!(
            ticks_to_duration(RTC_32K * 5, RTC_32K),
            Duration::from_secs(5)
        );
        assert_eq!(
            ticks_to_duration(RTC_32K / 2, RTC_32K),
            Duration::from_millis(500)
        );
    }

    #[test]
    fn the_clock_does_not_wrap_five_minutes_into_the_boot() {
        // `count * 1_000_000_000` overflows a u64 at 18_446_744_073 counts.
        // At QEMU's 62.5 MHz that is 295 seconds, and the old spelling turned
        // the next count after it into a reading in the past.
        let overflows_at = u64::MAX / 1_000_000_000;
        let before = ticks_to_duration(overflows_at, QEMU_ARM);
        let after = ticks_to_duration(overflows_at + 1, QEMU_ARM);
        assert!(
            after > before,
            "the monotonic clock went backwards at {} counts: {:?} then {:?}",
            overflows_at,
            before,
            after
        );
        assert_eq!(before.as_secs(), 295);
    }

    #[test]
    fn the_clock_still_counts_after_a_century() {
        // A day, a year and a century at QEMU's aarch64 rate, to say the
        // arithmetic has no second cliff further out.
        for secs in [86_400u64, 31_536_000, 3_153_600_000] {
            assert_eq!(
                ticks_to_duration(secs * QEMU_ARM, QEMU_ARM),
                Duration::from_secs(secs)
            );
        }
    }

    #[test]
    fn a_counter_that_reports_no_rate_does_not_divide_by_it() {
        // Firmware that leaves CNTFRQ_EL0 at zero, or a device tree with no
        // `timebase-frequency`: the answer is wrong either way, and the one
        // that does not panic inside the clock read is the one to give.
        assert_eq!(ticks_to_duration(12_345, 0), Duration::ZERO);
    }

    #[test]
    fn a_tick_period_is_never_zero_counts() {
        assert_eq!(ticks_per_period(QEMU_RISCV, 250), 40_000);
        assert_eq!(ticks_per_period(QEMU_ARM, 250), 250_000);
        assert_eq!(
            ticks_per_period(0, 250),
            1,
            "a period of zero counts is a timer already due when it is armed, \
             which re-arms itself as fast as the CPU can take it"
        );
        assert_eq!(ticks_per_period(100, 250), 1, "a rate slower than the tick");
        assert_eq!(ticks_per_period(QEMU_ARM, 0), QEMU_ARM);
        // Both at once: a board that reports no rate, asked for no tick. The
        // answer still cannot be zero counts, and this branch has a floor of
        // its own -- the one above it does not run here.
        assert_eq!(
            ticks_per_period(0, 0),
            1,
            "sin tasa y sin tic, sigue sin ser cero"
        );
    }

    #[test]
    fn a_rate_too_high_to_express_in_nanoseconds_is_still_monotone() {
        // Above ~18 GHz the remainder's multiply would overflow a u64. No
        // counter runs that fast, but the function is the one three
        // architectures share and it must not wrap for any of them.
        let hz = 40_000_000_000u64;
        // One nanosecond is 40 counts at this rate, and the fraction still has
        // to be worth reading: a branch that gave up and answered whole
        // seconds would make every sub-second deadline fire at the second.
        assert_eq!(ticks_to_duration(hz + 40, hz), Duration::new(1, 1));
        assert_eq!(ticks_to_duration(hz + 40_000, hz), Duration::new(1, 1_000));
        assert!(ticks_to_duration(hz * 2, hz) > ticks_to_duration(hz + 40, hz));
    }

    #[test]
    fn the_sub_second_part_never_reaches_a_whole_second() {
        // The count just short of a second is where a sub-second part that
        // runs high spills over: `Duration` carries the excess into the
        // seconds, and the next count — one whole second further on — reads
        // *earlier*. The clock steps backwards, once per second, forever.
        //
        // 40 GHz exactly is the one rate where dividing by a rate truncated to
        // whole gigahertz is exact, which is why the test above did not see
        // this. Every other rate over the threshold has a remainder.
        for hz in [
            u64::MAX / 1_000_000_000 + 1, // the first rate past the threshold
            20_000_000_001,
            37_123_456_789,
            u64::MAX / 2,
            u64::MAX,
        ] {
            let last = ticks_to_duration(hz - 1, hz);
            assert!(
                last < Duration::from_secs(1),
                "at {} Hz the count before the first second reads {:?}",
                hz,
                last
            );
            assert_eq!(ticks_to_duration(hz, hz), Duration::from_secs(1));
            assert!(
                ticks_to_duration(hz, hz) > last,
                "the clock went backwards across the second at {} Hz",
                hz
            );
        }
    }

    #[test]
    fn the_sub_second_part_is_the_exact_fraction_at_any_rate() {
        // Not just below a second: the *right* value. The rate-scaling
        // shortcut answered 5.6% high at the top of the range, which is 55 ms
        // on a reading that is supposed to be a nanosecond-resolution clock.
        let hz = 20_000_000_001u64;
        // Half a second's worth of counts is half a second.
        assert_eq!(ticks_to_duration(hz / 2, hz).subsec_nanos(), 499_999_999);
        // And a tenth.
        let tenth = ticks_to_duration(hz / 10, hz).subsec_nanos();
        assert!(
            (99_999_999..=100_000_000).contains(&tenth),
            "a tenth of a second at {} Hz read as {} ns",
            hz,
            tenth
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_wall_clock_can_be_set_behind_the_uptime() {
        use super::{wall_clock_at, wall_clock_offset_for};
        let s = 1_000_000_000u64;
        // At uptime 7 s, `clock_settime(5 s)` must read 5 s, then 6 s a second
        // later: it used to saturate the offset to 0 and keep reading 7 s.
        let off = wall_clock_offset_for(Duration::from_secs(5), 7 * s);
        assert_eq!(wall_clock_at(7 * s, off), Duration::from_secs(5));
        assert_eq!(wall_clock_at(8 * s, off), Duration::from_secs(6));
        // The vDSO's `mono + wall_off_ns` on `uint64_t` agrees.
        assert_eq!((8 * s).wrapping_add(off), 6 * s);
        // Forward still works, and the epoch itself is reachable.
        let off = wall_clock_offset_for(Duration::from_secs(1_800_000_000), 7 * s);
        assert_eq!(
            wall_clock_at(7 * s, off),
            Duration::from_secs(1_800_000_000)
        );
        let off = wall_clock_offset_for(Duration::ZERO, 7 * s);
        assert_eq!(wall_clock_at(7 * s, off), Duration::ZERO);
        assert_eq!(
            wall_clock_at(0, off),
            Duration::ZERO,
            "never before the epoch"
        );
        assert_eq!(wall_clock_at(3 * s, 0), Duration::from_secs(3));
    }

    use super::*;
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn the_tick_skips_only_a_known_unchanged_count() {
        assert!(!tick_count_write_needed(1000, 1000));
        assert!(tick_count_write_needed(1000, 999));
        assert!(tick_count_write_needed(0, 1000), "unknown is written");
    }

    const MS: u64 = 1_000_000;
    /// The scheduler tick, 4 ms at 250 Hz.
    const TICK: u64 = 4 * MS;
    /// The floor on how short a span may be programmed.
    const FLOOR: u64 = MIN_ARM_NS;
    const NOW: u64 = 1_000 * MS;

    fn marker(bits: &Arc<AtomicU64>, bit: u64) -> Box<dyn FnOnce(Duration) + Send + Sync> {
        let bits = bits.clone();
        Box::new(move |_| {
            bits.fetch_or(1 << bit, Ordering::Relaxed);
        })
    }

    // ── the sentinel ────────────────────────────────────────────────────────

    #[test]
    fn a_duration_becomes_whole_nanoseconds() {
        assert_eq!(duration_to_ns(Duration::from_millis(4)), TICK);
        assert_eq!(duration_to_ns(Duration::ZERO), 0);
        assert_eq!(duration_to_ns(Duration::from_nanos(1)), 1);
    }

    #[test]
    fn a_deadline_beyond_the_counter_reads_as_no_deadline_at_all() {
        // The saturation and the "nothing pending" marker are the same
        // number, and they have to be: a wait longer than five centuries is
        // the one case where those two answers mean the same thing.
        assert_eq!(duration_to_ns(Duration::MAX), NO_DEADLINE);
        assert!(!is_due(u64::MAX - 1, NO_DEADLINE));
    }

    #[test]
    fn a_deadline_is_due_the_instant_it_arrives_and_not_before() {
        assert!(!is_due(NOW - 1, NOW));
        assert!(is_due(NOW, NOW));
        assert!(is_due(NOW + 1, NOW));
    }

    // ── arming for a deadline ───────────────────────────────────────────────

    #[test]
    fn a_deadline_inside_the_tick_is_armed_for_its_own_distance() {
        assert_eq!(
            arm_span(NOW, NOW + MS, NOW + TICK, 0, TICK, FLOOR),
            Some(MS)
        );
    }

    #[test]
    fn a_deadline_past_the_tick_is_cut_back_to_the_tick() {
        // Preemption and the per-tick housekeeping have to keep running
        // whatever the timer heap wants.
        assert_eq!(
            arm_span(NOW, NOW + 100 * MS, NOW + TICK, 0, TICK, FLOOR),
            Some(TICK)
        );
    }

    #[test]
    fn a_deadline_nearer_than_the_floor_is_armed_at_the_floor() {
        // Chasing it would push this CPU's interrupt rate past twenty
        // kilohertz for no gain.
        assert_eq!(
            arm_span(NOW, NOW + 1_000, NOW + TICK, 0, TICK, FLOOR),
            Some(FLOOR)
        );
        assert_eq!(arm_span(NOW, NOW, NOW + TICK, 0, TICK, FLOOR), Some(FLOOR));
    }

    /// Whatever a CPU's timer was set for before, a deadline inside the tick
    /// fires no later than an ordinary Linux thread's would: 50 us of slack.
    #[test]
    fn no_deadline_is_served_later_than_linuxs_timer_slack() {
        const SLACK: u64 = 50_000;
        for after in (1_000..TICK).step_by(7_000) {
            let target = NOW + after;
            for armed in (NOW + 1_000..=NOW + TICK).step_by(13_000) {
                let fires = match arm_span(NOW, target, NOW + TICK, armed, TICK, MIN_ARM_NS) {
                    Some(span) => NOW + span,
                    None => armed,
                };
                assert!(
                    fires <= target + SLACK,
                    "a wait of {} us came back {} us late",
                    after / 1_000,
                    (fires - target) / 1_000
                );
            }
        }
    }

    #[test]
    fn a_deadline_already_past_is_served_as_soon_as_the_floor_allows() {
        // From `timer_set` this is a caller asking for a callback it already
        // wanted, so the answer is "as soon as possible", not "never".
        assert_eq!(
            arm_span(NOW, NOW - 50 * MS, NOW + TICK, 0, TICK, FLOOR),
            Some(FLOOR)
        );
    }

    #[test]
    fn a_cpu_that_has_never_been_armed_always_arms() {
        // Zero is the "not yet armed by this mechanism" marker and has to
        // read as infinitely far away, or the first arm would never take.
        assert_eq!(
            arm_span(NOW, NOW + MS, NOW + TICK, 0, TICK, FLOOR),
            Some(MS)
        );
    }

    #[test]
    fn an_arm_that_buys_less_than_the_floor_is_not_worth_reprogramming() {
        // A poll/select loop sets timers whose deadlines creep down by
        // microseconds; each reprogram restarts the countdown and costs an
        // MMIO write.
        let armed = NOW + MS;
        assert_eq!(
            arm_span(NOW, NOW + MS - FLOOR / 2, NOW + TICK, armed, TICK, FLOOR),
            None
        );
        assert_eq!(
            arm_span(NOW, NOW + MS, NOW + TICK, armed, TICK, FLOOR),
            None
        );
        assert_eq!(
            arm_span(NOW, NOW + MS + MS, NOW + TICK, armed, TICK, FLOOR),
            None,
            "a later deadline never pushes the timer out"
        );
        assert_eq!(
            arm_span(NOW, NOW + MS - FLOOR, NOW + TICK, armed, TICK, FLOOR),
            None,
            "exactly the floor is not more than the floor"
        );
    }

    #[test]
    fn an_arm_that_buys_more_than_the_floor_does_reprogram() {
        let armed = NOW + MS;
        assert_eq!(
            arm_span(NOW, NOW + MS - FLOOR - 1, NOW + TICK, armed, TICK, FLOOR),
            Some(MS - FLOOR - 1)
        );
    }

    #[test]
    fn before_a_cpus_first_tick_a_whole_period_bounds_the_arm() {
        // There is no recorded due time yet, and without a bound the clamp
        // below would have nothing to cut an over-long deadline back to.
        assert_eq!(arm_span(NOW, NOW + 100 * MS, 0, 0, TICK, FLOOR), Some(TICK));
        assert_eq!(arm_span(NOW, NOW + MS, 0, 0, TICK, FLOOR), Some(MS));
    }

    #[test]
    fn a_tick_shorter_than_the_floor_does_not_panic() {
        // The two bounds are separate constants — one a property of the
        // interrupt controller, the other of the scheduler — with nothing
        // tying them together, and `clamp` panics when its bounds cross. A
        // tick rate above five kilohertz would have panicked inside the timer
        // interrupt, on every arm.
        let tiny = FLOOR / 2;
        assert_eq!(
            arm_span(NOW, NOW + MS, NOW + tiny, 0, tiny, FLOOR),
            Some(FLOOR)
        );
        assert_eq!(arm_span(NOW, NOW, 0, 0, tiny, FLOOR), Some(FLOOR));
    }

    /// The one-way invariant the whole module exists for: an arm only ever
    /// makes a timer fire *sooner* than the scheduler tick would have, never
    /// later. Programming the CPU's one-shot timer for a deadline past a tick
    /// that is already nearer pushes the tick itself out by the difference,
    /// and the previous attempt at letting timers run long left halted CPUs
    /// with timers that never expired -- no keyboard, no mouse.
    ///
    /// Partway through a period the recorded tick due time is nearer than a
    /// whole tick, so the upper bound of the clamp -- a whole tick -- is too
    /// loose to hold it, and the `min` against the tick due time is the only
    /// thing left doing it.
    #[test]
    fn an_arm_never_pushes_out_a_tick_that_is_already_nearer() {
        // A millisecond left of the period, and a deadline three past it.
        assert_eq!(
            arm_span(NOW, NOW + 3 * MS, NOW + MS, 0, TICK, FLOOR),
            Some(MS),
            "manda el tic, que es lo mas cercano"
        );
        // ...and the deadline when it is the nearer of the two, which is the
        // whole point of arming at all.
        assert_eq!(
            arm_span(NOW, NOW + MS / 2, NOW + MS, 0, TICK, FLOOR),
            Some(MS / 2),
            "manda el plazo, que es lo mas cercano"
        );
    }

    /// The upper bound is the scheduler tick, and it has to do the cutting
    /// itself when the recorded tick due time is further out than one period
    /// -- which is what a due time recorded under a longer period looks like
    /// after the tick rate is measured and shortened.
    ///
    /// Everywhere else the `min` against the tick due time gets there first,
    /// so the arm lands on the bound rather than being cut back to it, and a
    /// missing bound reads the same.
    #[test]
    fn a_stale_tick_due_time_does_not_buy_an_arm_longer_than_a_tick() {
        assert_eq!(
            arm_span(NOW, NOW + 100 * MS, NOW + 10 * TICK, 0, TICK, FLOOR),
            Some(TICK),
            "preemption has to keep running whatever the timer heap wants"
        );
        // And the deadline itself, when it is the nearer of the two and still
        // further out than a tick.
        assert_eq!(
            arm_span(NOW, NOW + 5 * TICK, NOW + 10 * TICK, 0, TICK, FLOOR),
            Some(TICK),
            "el techo es el tic, venga de donde venga el objetivo"
        );
    }

    #[test]
    fn a_deadline_at_the_far_end_of_the_counter_still_arms_within_the_tick() {
        assert_eq!(
            arm_span(NOW, NO_DEADLINE, NOW + TICK, 0, TICK, FLOOR),
            Some(TICK)
        );
        // And the fallback path, where the tick due time has to be computed.
        assert_eq!(
            arm_span(u64::MAX - 1, NO_DEADLINE, 0, 0, TICK, FLOOR),
            Some(FLOOR)
        );
        // A CPU already armed at the far end: the hysteresis adds the floor to
        // a target that is already the largest number there is.
        assert_eq!(
            arm_span(u64::MAX - 1, NO_DEADLINE, u64::MAX, u64::MAX, TICK, FLOOR),
            None
        );
    }

    // ── re-arming at the end of a tick ──────────────────────────────────────

    #[test]
    fn nothing_pending_leaves_the_restored_period_alone() {
        assert_eq!(rearm_span(NOW, NO_DEADLINE, NOW + TICK, TICK, FLOOR), None);
        // ...including on a CPU with no recorded tick due time, where the
        // hysteresis is switched off and the sentinel is the only thing left
        // saying there is nothing to bring the timer forward for.
        assert_eq!(rearm_span(NOW, NO_DEADLINE, 0, TICK, FLOOR), None);
    }

    #[test]
    fn a_deadline_already_due_is_not_re_armed_for() {
        // It is about to be drained by this very tick, so arming buys
        // nothing. And when the tick *cannot* drain it — which is what
        // happens once the smash detector makes a tick skip every indirect
        // call — a deadline that stays in the past re-armed at the floor on
        // every tick, forever: a five-kilohertz interrupt storm on a CPU that
        // is meant to be limping along so the fault can be reported.
        assert_eq!(rearm_span(NOW, NOW - MS, NOW + TICK, TICK, FLOOR), None);
        assert_eq!(rearm_span(NOW, NOW, NOW + TICK, TICK, FLOOR), None);
    }

    #[test]
    fn a_deadline_inside_the_tick_brings_the_timer_forward() {
        assert_eq!(rearm_span(NOW, NOW + MS, NOW + TICK, TICK, FLOOR), Some(MS));
    }

    #[test]
    fn a_deadline_at_or_past_the_tick_needs_no_re_arm() {
        // The tick already fires then; the period was just restored.
        assert_eq!(rearm_span(NOW, NOW + TICK, NOW + TICK, TICK, FLOOR), None);
        assert_eq!(
            rearm_span(NOW, NOW + 10 * TICK, NOW + TICK, TICK, FLOOR),
            None
        );
    }

    // ── nanoseconds into timer counts ───────────────────────────────────────

    #[test]
    fn a_span_becomes_counts_at_the_measured_rate() {
        assert_eq!(counts_for(1_000_000_000, MS), 1_000_000);
        assert_eq!(counts_for(100_000_000, TICK), 400_000);
        // A rate past what a 32-bit count can hold is ordinary — a 5 GHz TSC
        // is the fallback rate when the LAPIC has not been calibrated.
        assert_eq!(counts_for(5_000_000_000, MS), 5_000_000);
    }

    #[test]
    fn a_count_is_never_zero_because_zero_stops_the_timer() {
        assert_eq!(counts_for(1_000_000_000, 0), 1);
        assert_eq!(counts_for(0, MS), 1);
        assert_eq!(counts_per_tick(0, 250), 1);
    }

    #[test]
    fn a_count_never_overflows_the_register() {
        assert_eq!(counts_for(u64::MAX, u64::MAX), u32::MAX);
        assert_eq!(counts_per_tick(u64::MAX, 1), u32::MAX);
        assert_eq!(counts_per_tick(1_000_000_000, 0), u32::MAX);
        // `u64::MAX` cannot tell a bound from a cast: truncating it to 32 bits
        // gives `u32::MAX` too, which is the answer either way. A count that
        // is merely *past* the register says which one happened -- truncating
        // five thousand million leaves seven hundred million, a tick seven
        // times shorter than the one asked for.
        assert_eq!(
            counts_per_tick(5_000_000_000, 1),
            u32::MAX,
            "acotado, no truncado"
        );
    }

    #[test]
    fn a_whole_tick_of_nanoseconds_is_a_whole_tick_of_counts() {
        // The two are computed by different routes and programmed into the
        // same register; a machine whose scheduler tick and deadline arms
        // disagreed about how long 4 ms is would drift one against the other.
        for hz in [25_000_000u64, 100_000_000, 1_000_000_000, 3_000_000_000] {
            assert_eq!(counts_for(hz, TICK), counts_per_tick(hz, 250), "hz={hz}");
        }
    }

    // ── the heap ────────────────────────────────────────────────────────────

    #[test]
    fn the_earliest_deadline_comes_out_first_however_they_went_in() {
        let bits = Arc::new(AtomicU64::new(0));
        let mut h = TimerHeap::default();
        h.add(Duration::from_millis(30), marker(&bits, 2));
        h.add(Duration::from_millis(10), marker(&bits, 0));
        h.add(Duration::from_millis(20), marker(&bits, 1));
        assert_eq!(h.next(), Some(Duration::from_millis(10)));
        assert_eq!(h.len(), 3);
        for cb in h.drain_expired(Duration::from_millis(25)) {
            cb(Duration::ZERO);
        }
        assert_eq!(bits.load(Ordering::Relaxed), 0b011);
        assert_eq!(h.next(), Some(Duration::from_millis(30)));
    }

    #[test]
    fn a_deadline_exactly_now_is_expired_and_the_next_one_is_not() {
        let bits = Arc::new(AtomicU64::new(0));
        let mut h = TimerHeap::default();
        h.add(Duration::from_millis(10), marker(&bits, 0));
        h.add(Duration::from_nanos(10 * MS + 1), marker(&bits, 1));
        let due = h.drain_expired(Duration::from_millis(10));
        assert_eq!(due.len(), 1);
        for cb in due {
            cb(Duration::ZERO);
        }
        assert_eq!(bits.load(Ordering::Relaxed), 0b001);
    }

    #[test]
    fn two_timers_on_the_same_deadline_both_come_out() {
        let bits = Arc::new(AtomicU64::new(0));
        let mut h = TimerHeap::default();
        h.add(Duration::from_millis(10), marker(&bits, 0));
        h.add(Duration::from_millis(10), marker(&bits, 1));
        for cb in h.drain_expired(Duration::from_millis(10)) {
            cb(Duration::ZERO);
        }
        assert_eq!(bits.load(Ordering::Relaxed), 0b011);
        assert!(h.is_empty());
    }

    #[test]
    fn a_cancelled_timer_is_gone_and_is_not_what_the_cpu_is_armed_for() {
        let bits = Arc::new(AtomicU64::new(0));
        let mut h = TimerHeap::default();
        let near = h.add(Duration::from_millis(10), marker(&bits, 0));
        h.add(Duration::from_millis(40), marker(&bits, 1));
        assert_eq!(h.next_ns(), 10 * MS);
        assert!(h.cancel(near).is_some(), "it was there to take out");
        assert_eq!(h.next_ns(), 40 * MS, "the dead timer no longer leads");
        assert_eq!(h.len(), 1);
        for cb in h.drain_expired(Duration::from_secs(1)) {
            cb(Duration::ZERO);
        }
        assert_eq!(bits.load(Ordering::Relaxed), 0b10, "only the live one ran");
    }

    #[test]
    fn cancelling_takes_out_that_timer_and_not_its_twin() {
        // Two timers for the same instant: the number tells them apart.
        let bits = Arc::new(AtomicU64::new(0));
        let mut h = TimerHeap::default();
        let first = h.add(Duration::from_millis(10), marker(&bits, 0));
        let second = h.add(Duration::from_millis(10), marker(&bits, 1));
        assert_ne!(first, second);
        drop(h.cancel(first));
        for cb in h.drain_expired(Duration::from_millis(10)) {
            cb(Duration::ZERO);
        }
        assert_eq!(bits.load(Ordering::Relaxed), 0b10);
    }

    #[test]
    fn cancelling_a_timer_that_ran_or_was_cancelled_does_nothing() {
        let bits = Arc::new(AtomicU64::new(0));
        let mut h = TimerHeap::default();
        let ran = h.add(Duration::from_millis(10), marker(&bits, 0));
        let stays = h.add(Duration::from_millis(40), marker(&bits, 1));
        drop(h.drain_expired(Duration::from_millis(10)));
        assert!(h.cancel(ran).is_none(), "it already came out to run");
        assert!(h.cancel(stays).is_some());
        assert!(h.cancel(stays).is_none(), "and only once");
        // A later timer for the same instant is another timer.
        let again = h.add(Duration::from_millis(40), marker(&bits, 2));
        assert!(h.cancel(stays).is_none());
        assert_eq!(h.len(), 1);
        assert!(h.cancel(again).is_some());
    }

    #[test]
    fn a_timer_cancelled_behind_a_live_one_never_reaches_the_front() {
        let bits = Arc::new(AtomicU64::new(0));
        let mut h = TimerHeap::default();
        h.add(Duration::from_millis(10), marker(&bits, 0));
        let dead = h.add(Duration::from_millis(20), marker(&bits, 1));
        h.add(Duration::from_millis(30), marker(&bits, 2));
        drop(h.cancel(dead));
        assert_eq!(h.len(), 2);
        assert_eq!(h.next_ns(), 10 * MS);
        for cb in h.drain_expired(Duration::from_millis(10)) {
            cb(Duration::ZERO);
        }
        assert_eq!(h.next_ns(), 30 * MS, "not the cancelled one's 20 ms");
        for cb in h.drain_expired(Duration::from_millis(30)) {
            cb(Duration::ZERO);
        }
        assert_eq!(bits.load(Ordering::Relaxed), 0b101);
        assert!(h.is_empty());
        assert_eq!(h.next_ns(), NO_DEADLINE);
    }

    #[test]
    fn timers_set_and_cancelled_over_and_over_keep_to_one_place() {
        // What a wait with a timeout does on every pass.
        let bits = Arc::new(AtomicU64::new(0));
        let mut h = TimerHeap::default();
        for pass in 0..1000u64 {
            let key = h.add(Duration::from_millis(10 + pass), marker(&bits, 0));
            assert!(h.cancel(key).is_some());
        }
        assert!(h.is_empty());
        assert_eq!(h.next_ns(), NO_DEADLINE);
        assert_eq!(h.places.len(), 1);
        assert!(h.events.is_empty());
    }

    #[test]
    fn timers_cancelled_from_anywhere_leave_the_rest_in_order() {
        // Every third timer of a shuffled lot is cancelled; what is left
        // comes out earliest first, each one once.
        let mut h = TimerHeap::default();
        let order = Arc::new(lock::Mutex::new(Vec::new()));
        let mut keys = Vec::new();
        for n in 0..200u64 {
            let ms = (n * 7919) % 211;
            let order = order.clone();
            keys.push((
                ms,
                h.add(
                    Duration::from_millis(ms),
                    Box::new(move |_| order.lock().push(ms)),
                ),
            ));
        }
        let mut kept = Vec::new();
        for (n, (ms, key)) in keys.into_iter().enumerate() {
            if n % 3 == 0 {
                assert!(h.cancel(key).is_some());
                assert!(h.cancel(key).is_none());
            } else {
                kept.push(ms);
            }
        }
        assert_eq!(h.len(), kept.len());
        kept.sort_unstable();
        assert_eq!(h.next_ns(), kept[0] * MS);
        // In two bites, so that a drain that stops half way is covered.
        for now in [100, 1000] {
            for cb in h.drain_expired(Duration::from_millis(now)) {
                cb(Duration::ZERO);
            }
        }
        assert_eq!(*order.lock(), kept);
        assert!(h.is_empty());
    }

    #[test]
    fn an_empty_heap_publishes_the_no_deadline_marker() {
        let mut h = TimerHeap::default();
        assert_eq!(h.next_ns(), NO_DEADLINE);
        assert!(h.drain_expired(Duration::from_secs(1)).is_empty());
        assert_eq!(h.next_ns(), NO_DEADLINE);
    }

    #[test]
    fn draining_republishes_the_new_earliest_deadline() {
        // What the other CPUs' fast paths read, so it has to be the state
        // after the drain and not before it.
        let bits = Arc::new(AtomicU64::new(0));
        let mut h = TimerHeap::default();
        h.add(Duration::from_millis(10), marker(&bits, 0));
        h.add(Duration::from_millis(40), marker(&bits, 1));
        assert_eq!(h.next_ns(), 10 * MS);
        drop(h.drain_expired(Duration::from_millis(10)));
        assert_eq!(h.next_ns(), 40 * MS);
    }

    #[test]
    fn a_tick_that_expires_nothing_leaves_every_timer_where_it_was() {
        let bits = Arc::new(AtomicU64::new(0));
        let mut h = TimerHeap::default();
        h.add(Duration::from_millis(10), marker(&bits, 0));
        assert!(h.drain_expired(Duration::from_millis(9)).is_empty());
        assert_eq!(h.len(), 1);
        assert_eq!(bits.load(Ordering::Relaxed), 0);
    }

    // ── per-CPU heaps: who adopts a heap whose owner stopped ticking ────────

    /// Two ticks' worth of lag, the spacing the caller uses.
    const LAG: u64 = 2 * TICK;

    /// The whole point of the per-CPU split: a CPU that keeps its own timers
    /// on time never looks at anyone else's, so no core is woken for another
    /// core's deadline.
    #[test]
    fn a_machine_whose_cpus_all_keep_up_adopts_nothing() {
        // CPU 1 is a hair late and CPU 2 is early; neither is past the lag.
        let next = [NOW + TICK, NOW - TICK, NOW + 10 * MS, NO_DEADLINE];
        for me in 0..next.len() {
            assert_eq!(stray_deadline_cpu(NOW, me, &next, LAG), None, "me={me}");
        }
    }

    /// A deadline exactly `lag_ns` old is adopted and one nanosecond younger
    /// is not: the boundary is where an owner stops being given the benefit of
    /// the doubt.
    #[test]
    fn the_lag_is_the_boundary_and_not_an_approximation() {
        let next = [NO_DEADLINE, NOW - LAG];
        assert_eq!(stray_deadline_cpu(NOW, 0, &next, LAG), Some(1));
        let next = [NO_DEADLINE, NOW - LAG + 1];
        assert_eq!(stray_deadline_cpu(NOW, 0, &next, LAG), None);
    }

    /// An empty heap is not a late one, however long the machine has been up.
    #[test]
    fn a_cpu_with_no_timers_at_all_is_never_adopted() {
        let next = [NO_DEADLINE; 4];
        assert_eq!(stray_deadline_cpu(NOW, 0, &next, LAG), None);
    }

    /// The caller drains its own heap through the normal path, so claiming it
    /// here would drain it twice -- and on a single-CPU machine every overdue
    /// timer is its own.
    #[test]
    fn a_cpu_never_adopts_its_own_heap() {
        let next = [NOW - 10 * LAG];
        assert_eq!(stray_deadline_cpu(NOW, 0, &next, LAG), None);
        let next = [NOW - 10 * LAG, NOW - LAG];
        assert_eq!(stray_deadline_cpu(NOW, 0, &next, LAG), Some(1));
        assert_eq!(stray_deadline_cpu(NOW, 1, &next, LAG), Some(0));
    }

    /// One per tick, oldest first: a run of stalled heaps drains in the order
    /// their owners stopped, so the longest-waiting callback is not the last
    /// one served.
    #[test]
    fn the_most_overdue_heap_is_the_one_adopted() {
        let next = [
            NO_DEADLINE,
            NOW - LAG - MS,
            NOW - 50 * MS,
            NOW - LAG - 2 * MS,
        ];
        assert_eq!(stray_deadline_cpu(NOW, 0, &next, LAG), Some(2));
    }

    /// Early in the boot `now` is smaller than the lag, and subtracting it
    /// used to be where a `u64` wrapped into "everything is overdue".
    #[test]
    fn the_first_milliseconds_of_a_boot_adopt_nothing() {
        let next = [NO_DEADLINE, 0];
        assert_eq!(stray_deadline_cpu(MS, 0, &next, LAG), None);
    }

    // ── the armed mask, which is what the tick actually reads ───────────────

    #[test]
    fn an_empty_mask_asks_for_no_deadline_at_all() {
        // The whole point of the mask: on a healthy tick the answer is "no"
        // and it costs one load, not one per CPU slot the kernel was built
        // for. A deadline read here would be a read the tick does not need.
        let mut asked = 0usize;
        let found = stray_deadline_cpu_armed(NOW, 0, 0, LAG, |_| {
            asked += 1;
            0
        });
        assert_eq!(found, None);
        assert_eq!(asked, 0, "an empty mask must not read any deadline");
    }

    #[test]
    fn only_the_cpus_the_mask_names_are_asked() {
        // And never the caller's own, whose heap it drains through the normal
        // path -- so a two-CPU machine reads at most one deadline per tick.
        let mut asked = alloc::vec::Vec::new();
        let found = stray_deadline_cpu_armed(NOW, 0, 0b1011, LAG, |cpu| {
            asked.push(cpu);
            NO_DEADLINE
        });
        assert_eq!(found, None);
        assert_eq!(
            asked,
            alloc::vec![1, 3],
            "cpu 0 is the caller, cpu 2 is idle"
        );
    }

    #[test]
    fn a_mask_bit_left_set_on_an_emptied_heap_costs_one_load_and_nothing_else() {
        // The mask is published next to the deadline, not atomically with it,
        // so it can name a CPU that has since drained its heap.
        let mut asked = 0usize;
        let found = stray_deadline_cpu_armed(NOW, 0, 0b10, LAG, |_| {
            asked += 1;
            NO_DEADLINE
        });
        assert_eq!(found, None);
        assert_eq!(asked, 1);
    }

    #[test]
    fn the_mask_form_and_the_slice_form_give_the_same_answer() {
        // The slice form is what the tests above are written against, so this
        // is what carries them over to the version the tick runs.
        let cases: [&[u64]; 5] = [
            &[NO_DEADLINE, NO_DEADLINE],
            &[NOW, NOW - 50 * MS],
            &[NO_DEADLINE, NOW - 50 * MS, NOW - 60 * MS],
            &[NOW - 9 * MS, NO_DEADLINE, NOW - 9 * MS],
            &[NO_DEADLINE, NOW + 50 * MS],
        ];
        for next in cases {
            for me in 0..next.len() {
                let slice = stray_deadline_cpu(NOW, me, next, LAG);
                let masked =
                    stray_deadline_cpu_armed(NOW, me, armed_mask(next), LAG, |cpu| next[cpu]);
                assert_eq!(slice, masked, "next={next:?} me={me}");
            }
        }
    }

    // ── tickless idle: who may stretch, and what the wider bound arms ──────

    /// 50 ms ≈ 20 Hz: the ceiling an idle CPU sleeps to when it owns no timer.
    const IDLE_CAP: u64 = 50 * MS;

    #[test]
    fn the_timekeeper_never_stretches_whatever_else_is_true() {
        // The rule that keeps the keyboard alive. The first attempt at
        // tickless stretched every idle CPU, and the xHCI HID poll — which any
        // ticking core may claim — was then reached at 20 Hz by all of them.
        assert!(!may_stretch_tick(TIMEKEEPER_CPU, true, true));
        assert!(may_stretch_tick(TIMEKEEPER_CPU + 1, true, true));
    }

    #[test]
    fn nobody_stretches_with_the_switch_down_or_the_deadline_timer_off() {
        // `tickless=off` is the escape hatch and has to reach every CPU. And
        // with the deadline timer off there is no re-arm to express a stretch
        // with, only a fixed periodic count that nothing would bring back.
        for cpu in [TIMEKEEPER_CPU, TIMEKEEPER_CPU + 1, 19] {
            // Edition 2018 here: no inline format args in a panic message.
            assert!(!may_stretch_tick(cpu, false, true), "cpu={}", cpu);
            assert!(!may_stretch_tick(cpu, true, false), "cpu={}", cpu);
            assert!(!may_stretch_tick(cpu, false, false), "cpu={}", cpu);
        }
    }

    #[test]
    fn an_idle_cpu_that_owns_no_timer_arms_the_whole_stretched_bound() {
        // `rearm_after_tick` passes the bound as `tick_ns`; with no deadline of
        // its own there is nothing to bring the timer forward for, so the
        // freshly programmed 50 ms period stands. `None` is that answer.
        assert_eq!(
            rearm_span(NOW, NO_DEADLINE, NOW + IDLE_CAP, IDLE_CAP, FLOOR),
            None
        );
    }

    #[test]
    fn the_stretch_never_delays_a_timer_the_cpu_already_owns() {
        // The bound is a ceiling, not a span. An idle CPU holding a 3 ms
        // deadline still wakes in 3 ms — which is the half the first attempt
        // got wrong in the other direction, by arming a hand-computed count
        // that ignored the heap.
        assert_eq!(
            rearm_span(NOW, NOW + 3 * MS, NOW + IDLE_CAP, IDLE_CAP, FLOOR),
            Some(3 * MS)
        );
        // And one further out than the fast tick but inside the stretch is now
        // armed for its own distance instead of being clamped to 4 ms.
        assert_eq!(
            rearm_span(NOW, NOW + 30 * MS, NOW + IDLE_CAP, IDLE_CAP, FLOOR),
            Some(30 * MS)
        );
    }

    #[test]
    fn a_deadline_beyond_the_stretch_is_cut_back_to_it() {
        // So a timer *set* after this CPU halted is still serviced within the
        // cap, and the HID-rate work on the timekeeper is unaffected either way.
        assert_eq!(
            rearm_span(NOW, NOW + 10_000 * MS, NOW + IDLE_CAP, IDLE_CAP, FLOOR),
            None,
            "nothing inside the window to bring the timer forward for"
        );
    }

    #[test]
    fn a_timer_set_on_a_stretched_cpu_brings_its_tick_forward() {
        // `timer_set` arms through `arm_span` with the stretched bound. A CPU
        // armed 50 ms out that is handed a 2 ms timer must not wait 50 ms for
        // it: this is the shell's `poll(stdin)` re-arm, i.e. the exact symptom
        // reported as "all timers stalled".
        assert_eq!(
            arm_span(
                NOW,
                NOW + 2 * MS,
                NOW + IDLE_CAP,
                NOW + IDLE_CAP,
                IDLE_CAP,
                FLOOR
            ),
            Some(2 * MS)
        );
    }

    #[test]
    fn coming_back_to_the_fast_tick_is_not_refused_by_the_hysteresis() {
        // The way back is `rearm_after_tick` with the narrow bound, and it
        // republishes `TICK_DUE`/`ARMED` itself rather than asking `arm_span`
        // -- because narrowing the ceiling buys nothing by the hysteresis test
        // and would be declined. This pins that the asking form really would
        // decline it, which is why the code does not ask.
        assert_eq!(
            arm_span(NOW, NOW + TICK, NOW + TICK, NOW + TICK, TICK, FLOOR),
            None,
            "the hysteresis declines it, so the restore must not go through here"
        );
    }

    #[test]
    fn a_cpu_whose_timer_fires_within_the_tick_gains_nothing_by_stretching() {
        // The re-arm would shorten the span straight back to this deadline,
        // so the flag and its LAPIC writes buy nothing.
        assert!(!stretch_is_worth_it(NOW, NOW + TICK / 2, TICK));
        assert!(!stretch_is_worth_it(NOW, NOW + TICK, TICK));
        // Past-due counts as inside the tick: it fires on the next tick either
        // way.
        assert!(!stretch_is_worth_it(NOW, NOW - MS, TICK));
    }

    #[test]
    fn an_idle_cpu_with_no_deadline_of_its_own_is_the_case_the_stretch_is_for() {
        assert!(stretch_is_worth_it(NOW, NO_DEADLINE, TICK));
        assert!(stretch_is_worth_it(NOW, NOW + TICK + 1, TICK));
    }

    #[test]
    fn the_mask_is_the_cpus_with_something_pending() {
        assert_eq!(armed_mask(&[NO_DEADLINE, NO_DEADLINE]), 0);
        assert_eq!(armed_mask(&[NOW, NO_DEADLINE, NOW]), 0b101);
        // Zero is a real deadline (the instant of boot), not "nothing": the
        // "nothing" marker is `NO_DEADLINE`, and reading zero as empty is how
        // a heap armed at time zero would be dropped.
        assert_eq!(armed_mask(&[0]), 0b1);
    }

    // ── lo que la tanda 5 no medía ──────────────────────────────────────────

    #[test]
    fn a_span_past_what_a_u64_of_nanoseconds_holds_saturates_rather_than_wrapping() {
        // `Duration::MAX` is already named above, but it is not the case that
        // separates a saturation from a cast: a span one nanosecond past the
        // counter's reach casts to *zero*, which is the nearest possible
        // deadline rather than the furthest. A wait of 584 years would then
        // be served on the next tick, and a `nanosleep` of it would return at
        // once.
        let just_over = Duration::from_nanos(u64::MAX) + Duration::from_nanos(1);
        assert_eq!(just_over.as_nanos() as u64, 0, "ese es el caso, no otro");
        assert_eq!(duration_to_ns(just_over), NO_DEADLINE);
        // And a round span well past it, which a cast lands somewhere in the
        // middle of the range instead.
        assert_eq!(
            duration_to_ns(Duration::from_secs(600 * 365 * 86_400)),
            NO_DEADLINE
        );
    }

    #[test]
    fn a_wall_clock_set_past_the_counters_reach_stops_at_its_last_nanosecond() {
        // The clamp's upper bound and a bare `max(0)` only part company at the
        // top of the range, and there the difference is not a late clock but
        // an early one: the sum wraps and the wall clock reads five centuries
        // *behind* the epoch it was set past.
        let off = wall_clock_offset_for(Duration::from_nanos(u64::MAX), 0);
        assert_eq!(off, i64::MAX as u64, "el desfase se recorta a un i64");
        assert_eq!(
            wall_clock_at(u64::MAX, off),
            Duration::from_nanos(u64::MAX),
            "la suma pasa de un u64 de nanosegundos"
        );
    }

    #[test]
    fn a_count_nobody_recorded_is_written_even_when_it_is_the_count_wanted() {
        // `0` is the marker for "this CPU has not written a count", and it is
        // a count like any other: the two live in the same space, so the
        // unknown case has to be decided before the comparison. Otherwise the
        // one CPU whose wanted count is zero is the one that never writes it.
        assert!(tick_count_write_needed(0, 0), "lo desconocido se escribe");
    }

    #[test]
    fn the_timekeeper_is_the_boot_cpu_by_number_and_not_by_name() {
        // Every other test here names the constant, so a mutation that moved
        // it moved both sides of the comparison and changed no answer. The id
        // is written: the boot CPU is the only one guaranteed to exist and be
        // online, and the HID poll and the cursor blink ride on its tick.
        assert_eq!(TIMEKEEPER_CPU, 0);
        assert!(!may_stretch_tick(0, true, true), "la cpu 0 no estira");
        assert!(may_stretch_tick(1, true, true));
        assert!(may_stretch_tick(63, true, true));
    }

    #[test]
    fn the_mask_covers_every_cpu_slot_the_kernel_was_built_for() {
        // `MAX_CORE_NUM` is 64 and the mask is a `u64`, so the last slot is
        // bit 63. A sweep that stopped short of it would hold the highest
        // cores' callbacks for ever, which is the very failure the sweep is
        // there to undo -- and on a 64-core machine it is the quietest kind,
        // because every test with a handful of CPUs still passes.
        let mut next = alloc::vec![NO_DEADLINE; 64];
        next[32] = NOW;
        next[63] = NOW;
        assert_eq!(armed_mask(&next), 1u64 << 63 | 1u64 << 32);
        // And nothing past the mask's own width is read: a 65th slot has no
        // bit to be named by.
        let mut long = alloc::vec![NO_DEADLINE; 65];
        long[64] = NOW;
        assert_eq!(armed_mask(&long), 0);
    }

    #[test]
    fn the_caller_is_skipped_even_when_it_is_the_last_cpu_slot() {
        // CPU 63 drains its own heap through its own tick like every other
        // CPU; adopting it here would run its callbacks from another core
        // while it is still ticking.
        let found = stray_deadline_cpu_armed(NOW, 63, 1u64 << 63, LAG, |_| 0);
        assert_eq!(found, None, "la cpu 63 no se adopta a si misma");
        // A caller with no bit of its own clears nothing, which is the other
        // half of the bound.
        assert_eq!(
            stray_deadline_cpu_armed(NOW, 64, 1u64 << 63, LAG, |_| 0),
            Some(63)
        );
    }

    #[test]
    fn a_cpu_the_mask_names_with_nothing_pending_is_skipped_at_every_cutoff() {
        // `NO_DEADLINE` is `u64::MAX`, so for any ordinary cutoff the overdue
        // test rejects it on its own -- except at the one cutoff that is
        // itself `u64::MAX`, where "nothing pending" reads as a deadline five
        // centuries overdue. The mask is published alongside the deadlines
        // and not atomically with them, so a bit set over an emptied heap is
        // the expected case, not a corrupt one.
        let found = stray_deadline_cpu_armed(u64::MAX, 0, 0b10, 0, |_| NO_DEADLINE);
        assert_eq!(found, None);
    }

    #[test]
    fn the_first_timer_set_for_an_instant_is_the_first_one_back() {
        // A timer may not be pushed behind one set later for the same
        // instant: with a stream of timers all due together -- which is what
        // a crowd of waits sharing one timeout gives -- a heap that lets the
        // newest arrival take the front serves the newest first every time,
        // and the first waiter is the one left waiting.
        //
        // Only the head is arrival-ordered: the rest come out in heap order,
        // which is not the order they went in and does not claim to be.
        let bits = Arc::new(AtomicU64::new(0));
        let mut h = TimerHeap::default();
        for bit in 0..5 {
            h.add(Duration::from_millis(10), marker(&bits, bit));
        }
        let due = h.drain_expired(Duration::from_millis(10));
        assert_eq!(due.len(), 5);
        let mut order = alloc::vec::Vec::new();
        for cb in due {
            let before = bits.load(Ordering::Relaxed);
            cb(Duration::ZERO);
            order.push(bits.load(Ordering::Relaxed) ^ before);
        }
        assert_eq!(order[0], 1, "el primero en ponerse sale el primero");
    }
}

#[cfg(test)]
mod tick_scale_tests {
    use super::*;

    /// Rates worth naming: QEMU `virt` (62.5 MHz), Neoverse / FEAT_ECV
    /// (1 GHz), Raspberry Pi / Allwinner (24 MHz, 54 MHz), Qualcomm
    /// (19.2 MHz), the riscv `virt` timebase (10 MHz), a K210 (7.8 MHz), a
    /// 32768 Hz RTC, and the edges.
    const RATES: [u64; 14] = [
        62_500_000,
        1_000_000_000,
        24_000_000,
        54_000_000,
        19_200_000,
        10_000_000,
        7_800_000,
        32_768,
        1,
        3,
        999_999_999,
        1_000_000_001,
        (1 << 32) - 1,
        1 << 32,
    ];

    fn check(scale: &TickScale, ticks: u64) {
        assert_eq!(
            scale.to_duration(ticks),
            ticks_to_duration(ticks, scale.hz()),
            "{} ticks at {} Hz",
            ticks,
            scale.hz()
        );
    }

    #[test]
    fn the_reciprocal_agrees_with_the_division_at_every_remainder_edge() {
        for hz in RATES {
            let scale = TickScale::new(hz);
            for secs in [0u64, 1, 2, 295, 86_400, 1 << 20] {
                let base = secs.saturating_mul(hz);
                for rem in [
                    0,
                    1,
                    2,
                    hz / 3,
                    hz / 2,
                    hz.saturating_sub(2),
                    hz.saturating_sub(1),
                ] {
                    if rem < hz {
                        check(&scale, base.saturating_add(rem));
                    }
                }
            }
            check(&scale, u64::MAX);
            check(&scale, u64::MAX - 1);
        }
    }

    #[test]
    fn the_reciprocal_agrees_with_the_division_over_a_sweep() {
        // A cheap deterministic generator: every remainder class gets hit
        // without the test depending on a crate.
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for hz in RATES {
            let scale = TickScale::new(hz);
            for _ in 0..20_000 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                check(&scale, x);
                check(&scale, x >> 20);
            }
            // And a contiguous run, for rates small enough to cover several
            // whole seconds.
            for t in 0..20_000 {
                check(&scale, t);
            }
        }
    }

    #[test]
    fn a_rate_of_zero_or_beyond_the_exact_range_still_answers_like_the_division() {
        for hz in [0, (1 << 32) + 1, u64::MAX] {
            let scale = TickScale::new(hz);
            for t in [0, 1, 12_345_678_901, u64::MAX] {
                check(&scale, t);
            }
        }
    }
}
