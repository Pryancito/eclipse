//! Per-Entity Load Tracking: Linux's `kernel/sched/pelt.c` and the parts of
//! `kernel/sched/fair.c` that feed it, for every CPU and every thread.
//!
//! Each signal is a geometric series over 1024 us periods whose weight halves
//! every 32 periods (`y^32 = 0.5`): `util_avg` is how much of the recent past
//! the entity spent running, scaled to 0..=1024, `runnable_avg` how much it
//! spent wanting to (running or waiting on a run queue). A CPU's signal is the
//! one of its run queue: running whenever the CPU is not idle, runnable by
//! the number of threads queued on it, with a thread's own signal attached
//! when it arrives from another CPU and removed when it leaves, exactly as
//! `attach_entity_load_avg` / `remove_entity_load_avg` do. On top of it sits
//! `util_est`, the estimate of a thread's utilization at its last sleep, so a
//! periodic thread that wakes after a long sleep is not taken for a small one.
//!
//! Frequency and capacity invariance are Linux's `clock_pelt` (since 5.1):
//! while a CPU runs, its PELT clock advances by the elapsed time scaled by
//! `freq_scale` (APERF/MPERF over the maximum ratio, from the tick, as
//! `arch_scale_freq_tick`) and `cpu_scale`, so the same work at half the clock
//! counts as twice the time; when it goes idle the clock catches up with the
//! wall clock (`update_idle_rq_clock_pelt`, with `lost_idle_time` when the
//! CPU was saturated). With no counters (a VM) the scale is 1024 and the
//! signal is plain busy time, which is what Linux does there too.
//!
//! What a thread's PELT clock does while it is not running: it follows the
//! wall clock. Linux decays a sleeping task by the clock of the run queue it
//! slept on, which is the wall clock while that CPU idles and slower while it
//! runs something else at reduced frequency; the difference is the decay of
//! a few milliseconds of a sleep, and only at reduced frequency.
//!
//! What schedutil reads is [`cpu_util_cfs_boost`]; what it is told is
//! [`cpufreq_update_util`], called wherever Linux calls it: when a run queue's
//! signal decays or a thread is attached to it, and from every tick.
//!
//! References: Linux 6.12 `kernel/sched/pelt.c`, `pelt.h`, `fair.c`
//! (`update_load_avg`, `update_cfs_rq_load_avg`, `attach_entity_load_avg`,
//! `remove_entity_load_avg`, `post_init_entity_util_avg`, `util_est_enqueue`,
//! `util_est_dequeue`, `util_est_update`, `cpu_util`),
//! Documentation/scheduler/sched-capacity.rst.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};

use crate::config::MAX_CORE_NUM;

/// `SCHED_CAPACITY_SHIFT` / `SCHED_CAPACITY_SCALE`: 1024 is a whole CPU at
/// its highest frequency.
pub const SCHED_CAPACITY_SHIFT: u32 = 10;
pub const SCHED_CAPACITY_SCALE: u32 = 1 << SCHED_CAPACITY_SHIFT;

/// Periods after which a contribution weighs half (`y^32 = 0.5`).
pub const LOAD_AVG_PERIOD: u64 = 32;
/// The sum of an entity that always ran: `1024 * sum(y^n)`.
pub const LOAD_AVG_MAX: u32 = 47742;
/// `PELT_MIN_DIVIDER`: the divider with no partial period.
pub const PELT_MIN_DIVIDER: u32 = LOAD_AVG_MAX - 1024;

/// `runnable_avg_yN_inv[n] = y^n * 2^32`.
const RUNNABLE_AVG_YN_INV: [u32; 32] = [
    0xffffffff, 0xfa83b2da, 0xf5257d14, 0xefe4b99a, 0xeac0c6e6, 0xe5b906e6, 0xe0ccdeeb, 0xdbfbb796,
    0xd744fcc9, 0xd2a81d91, 0xce248c14, 0xc9b9bd85, 0xc5672a10, 0xc12c4cc9, 0xbd08a39e, 0xb8fbaf46,
    0xb504f333, 0xb123f581, 0xad583ee9, 0xa9a15ab4, 0xa5fed6a9, 0xa2704302, 0x9ef5325f, 0x9b8d39b9,
    0x9837f050, 0x94f4efa8, 0x91c3d373, 0x8ea4398a, 0x8b95c1e3, 0x88980e80, 0x85aac367, 0x82cd8698,
];

/// `decay_load`: `val * y^n`.
pub fn decay_load(val: u64, n: u64) -> u64 {
    if n > LOAD_AVG_PERIOD * 63 {
        return 0;
    }
    let mut val = val;
    let mut n = n;
    if n >= LOAD_AVG_PERIOD {
        val >>= n / LOAD_AVG_PERIOD;
        n %= LOAD_AVG_PERIOD;
    }
    let inv = RUNNABLE_AVG_YN_INV[n as usize] as u64;
    if val >> 32 == 0 {
        (val * inv) >> 32
    } else {
        ((val as u128 * inv as u128) >> 32) as u64
    }
}

/// `__accumulate_pelt_segments`: the contribution of `d1` (the end of the
/// period in progress, decayed `periods` times), the whole periods in
/// between, and `d3` (the start of the current one, not decayed).
fn accumulate_pelt_segments(periods: u64, d1: u32, d3: u32) -> u32 {
    let c1 = decay_load(d1 as u64, periods) as u32;
    let c2 = LOAD_AVG_MAX
        .wrapping_sub(decay_load(LOAD_AVG_MAX as u64, periods) as u32)
        .wrapping_sub(1024);
    c1.wrapping_add(c2).wrapping_add(d3)
}

/// `cap_scale(v, s)`: `v * s / 1024`.
#[inline]
pub fn cap_scale(v: u64, s: u32) -> u64 {
    (v * s as u64) >> SCHED_CAPACITY_SHIFT
}

/// `struct sched_avg` without the weighted load (nothing here balances by
/// weight yet): times in ns of the entity's PELT clock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SchedAvg {
    pub last_update_time: u64,
    pub runnable_sum: u64,
    pub util_sum: u32,
    pub period_contrib: u32,
    pub runnable_avg: u32,
    pub util_avg: u32,
}

impl SchedAvg {
    pub const fn new() -> Self {
        SchedAvg {
            last_update_time: 0,
            runnable_sum: 0,
            util_sum: 0,
            period_contrib: 0,
            runnable_avg: 0,
            util_avg: 0,
        }
    }

    /// `get_pelt_divider`.
    #[inline]
    pub fn divider(&self) -> u32 {
        PELT_MIN_DIVIDER + self.period_contrib
    }

    /// `accumulate_sum`: decay what is there by the periods crossed and add
    /// this stretch. Returns the periods crossed.
    #[inline(never)]
    fn accumulate_sum(&mut self, delta: u64, load: bool, runnable: u32, running: bool) -> u64 {
        let mut contrib = delta as u32;
        let delta = delta + self.period_contrib as u64;
        let periods = delta / 1024;
        let mut rest = delta;
        if periods != 0 {
            self.runnable_sum = decay_load(self.runnable_sum, periods);
            self.util_sum = decay_load(self.util_sum as u64, periods) as u32;
            rest %= 1024;
            if load {
                contrib =
                    accumulate_pelt_segments(periods, 1024 - self.period_contrib, rest as u32);
            }
        }
        self.period_contrib = rest as u32;
        if runnable != 0 {
            self.runnable_sum += runnable as u64 * contrib as u64;
        }
        if running {
            self.util_sum += contrib << SCHED_CAPACITY_SHIFT;
        }
        periods
    }

    /// `___update_load_sum`: bring the sums to `now` (ns of this entity's
    /// PELT clock). `load` is whether the entity is on a run queue at all
    /// (`se->on_rq`, or a run queue with weight), `runnable` how many
    /// entities wanted the CPU in 1/1024ths (Linux's `runnable << 10`, here
    /// a fraction when it is the mean over the stretch), `running` whether
    /// one had it. True when a
    /// period boundary was crossed and the averages must be recomputed.
    ///
    /// The common case, a stretch that ends inside the current period, is
    /// `accumulate_sum` with no period crossed, done inline: on a thread
    /// switch this runs twice, and the call was most of what PELT cost.
    #[inline]
    pub fn update_load_sum(&mut self, now: u64, load: bool, runnable: u32, running: bool) -> bool {
        let delta = now.wrapping_sub(self.last_update_time) as i64;
        if delta < 1024 {
            if delta < 0 {
                self.last_update_time = now;
            }
            return false;
        }
        // ns to "us" (1024 ns), as Linux does.
        let delta = (delta as u64) >> 10;
        self.last_update_time += delta << 10;
        let (runnable, running) = if load {
            (runnable, running)
        } else {
            (0, false)
        };
        if delta + (self.period_contrib as u64) < 1024 {
            // `accumulate_sum` with `periods == 0`: the stretch counts whole.
            self.period_contrib += delta as u32;
            if runnable != 0 {
                self.runnable_sum += runnable as u64 * delta;
            }
            if running {
                self.util_sum += (delta as u32) << SCHED_CAPACITY_SHIFT;
            }
            return false;
        }
        self.accumulate_sum(delta, load, runnable, running) != 0
    }

    /// `___update_load_avg`.
    pub fn update_load_avg(&mut self) {
        let divider = self.divider() as u64;
        self.runnable_avg = (self.runnable_sum / divider) as u32;
        self.util_avg = (self.util_sum as u64 / divider) as u32;
    }

    /// Both, as `__update_load_avg_*` do: true when the averages moved.
    #[inline]
    pub fn update(&mut self, now: u64, load: bool, runnable: u32, running: bool) -> bool {
        if self.update_load_sum(now, load, runnable, running) {
            self.update_load_avg();
            true
        } else {
            false
        }
    }

    /// `sub_positive` of a removed entity's averages, as
    /// `update_cfs_rq_load_avg` takes `cfs_rq->removed`, with the floor
    /// Linux puts under the sums against rounding.
    pub fn remove(&mut self, util: u32, runnable: u32) {
        let divider = self.divider();
        self.util_avg = self.util_avg.saturating_sub(util);
        self.util_sum = self.util_sum.saturating_sub(util.saturating_mul(divider));
        self.util_sum = self.util_sum.max(self.util_avg * PELT_MIN_DIVIDER);
        self.runnable_avg = self.runnable_avg.saturating_sub(runnable);
        self.runnable_sum = self
            .runnable_sum
            .saturating_sub(runnable as u64 * divider as u64);
        self.runnable_sum = self
            .runnable_sum
            .max(self.runnable_avg as u64 * PELT_MIN_DIVIDER as u64);
    }

    /// `attach_entity_load_avg`, the run queue's half: add an entity's
    /// averages, its sums rebuilt against this divider.
    pub fn attach(&mut self, util: u32, runnable: u32) {
        let divider = self.divider();
        self.util_avg += util;
        self.util_sum += util * divider;
        self.runnable_avg += runnable;
        self.runnable_sum += runnable as u64 * divider as u64;
    }
}

// ── a CPU's run queue ────────────────────────────────────────────────────────

/// What a run queue keeps for PELT: its clocks and its signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RqPelt {
    /// `rq_clock_task`: wall-clock ns at the last update.
    pub clock_task: u64,
    /// `rq->clock_pelt`.
    pub clock_pelt: u64,
    /// `rq->lost_idle_time`.
    pub lost_idle_time: u64,
    /// The CPU is in its idle loop (`is_idle_task(rq->curr)`).
    pub idle: bool,
    pub avg: SchedAvg,
    /// `h_nr_running` as last noted, the threads-times-ns it has added up
    /// since the last update, and when it was noted.
    pub nr: u32,
    pub nr_acc: u64,
    pub nr_mark: u64,
    started: bool,
}

/// The divider above which a run queue counts as saturated when it goes
/// idle (`update_idle_rq_clock_pelt`).
const SATURATED_UTIL_SUM: u32 = ((LOAD_AVG_MAX - 1024) << SCHED_CAPACITY_SHIFT) - LOAD_AVG_MAX;

impl Default for RqPelt {
    fn default() -> Self {
        Self::new()
    }
}

impl RqPelt {
    pub const fn new() -> Self {
        RqPelt {
            clock_task: 0,
            clock_pelt: 0,
            lost_idle_time: 0,
            idle: false,
            avg: SchedAvg::new(),
            nr: 0,
            nr_acc: 0,
            nr_mark: 0,
            started: false,
        }
    }

    /// The number of threads on the queue changed to `nr` at `now`.
    ///
    /// Linux brings the run queue's signal up to date at every enqueue and
    /// dequeue, because `runnable_avg` is a sum over the count. Here the
    /// count is integrated instead (a multiply and an add per change) and
    /// its mean over the stretch enters the signal at the next update --
    /// the tick, an idle edge, a migration. Within one 1024 us period the
    /// result is the same, since a period's contributions are not decayed
    /// against each other; across periods it is the same total spread
    /// evenly over the stretch, at most one tick long.
    #[inline]
    pub fn note_nr(&mut self, now: u64, nr: u32) {
        if now > self.nr_mark {
            self.nr_acc += self.nr as u64 * (now - self.nr_mark);
            self.nr_mark = now;
        }
        self.nr = nr;
    }

    /// `update_rq_clock` + `update_rq_clock_pelt`: advance the clocks to
    /// `now`, the PELT clock by scaled time while the CPU ran and onto the
    /// wall clock while it idled.
    pub fn update_clock(&mut self, now: u64, cpu_scale: u32, freq_scale: u32) {
        if !self.started {
            self.started = true;
            self.clock_task = now;
            self.clock_pelt = now;
            self.avg.last_update_time = now;
            self.nr_mark = now;
            return;
        }
        let delta = now.saturating_sub(self.clock_task);
        self.clock_task = self.clock_task.max(now);
        if self.idle {
            self.clock_pelt = self.clock_task;
        } else {
            let d = cap_scale(cap_scale(delta, cpu_scale), freq_scale);
            self.clock_pelt += d;
        }
    }

    /// `rq_clock_pelt`.
    #[inline]
    pub fn pelt_now(&self) -> u64 {
        self.clock_pelt - self.lost_idle_time
    }

    /// `update_idle_rq_clock_pelt`, on the way into idle: a CPU that ran
    /// flat out had no idle time to count, and what its clock lagged the
    /// wall clock by is lost rather than credited.
    pub fn enter_idle(&mut self) {
        if self.avg.util_sum >= SATURATED_UTIL_SUM {
            self.lost_idle_time += self.clock_task - self.clock_pelt;
        }
        self.clock_pelt = self.clock_task;
        self.idle = true;
    }

    pub fn exit_idle(&mut self) {
        self.idle = false;
    }

    /// `__update_load_avg_cfs_rq` with the CPU's own state over the stretch
    /// from `since` (wall ns of the last update) to the clock now: running
    /// while not idle, runnable by the mean number of threads queued, never
    /// less than one while it runs (the kernel work that keeps it busy with
    /// no thread queued counts as a kernel thread would).
    pub fn update_avg(&mut self, since: u64) -> bool {
        let now = self.clock_task;
        self.note_nr(now, self.nr);
        let span = now.saturating_sub(since);
        let mut runnable = match (self.nr_acc << SCHED_CAPACITY_SHIFT).checked_div(span) {
            Some(mean) => mean as u32,
            None => self.nr << SCHED_CAPACITY_SHIFT,
        };
        self.nr_acc = 0;
        let running = !self.idle;
        if running {
            runnable = runnable.max(SCHED_CAPACITY_SCALE);
        }
        let pelt_now = self.pelt_now();
        self.avg.update(pelt_now, runnable != 0, runnable, running)
    }
}

// ── a thread ─────────────────────────────────────────────────────────────────

/// `UTIL_AVG_UNCHANGED`: set in `util_est` at a sleep, cleared when
/// `util_avg` next moves, so a thread that slept again without running long
/// enough to change it does not feed the estimate twice.
pub const UTIL_AVG_UNCHANGED: u32 = 0x8000_0000;
/// `UTIL_EST_WEIGHT_SHIFT`: the estimate moves a quarter of the way.
pub const UTIL_EST_WEIGHT_SHIFT: u32 = 2;
/// `UTIL_EST_MARGIN`: 1 % of a CPU.
pub const UTIL_EST_MARGIN: u32 = SCHED_CAPACITY_SCALE / 100;

/// A thread's PELT state (`struct sched_entity`'s `avg` and where it is).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskPelt {
    pub avg: SchedAvg,
    /// `util_est`, with [`UTIL_AVG_UNCHANGED`].
    pub util_est: u32,
    /// The thread's PELT clock, ns.
    pub clock: u64,
    /// Wall-clock ns of the last update.
    pub wall: u64,
    /// On a run queue: running or waiting to (`se->on_rq`).
    pub on_rq: bool,
    /// The CPU whose run queue holds its signal (attached), if any.
    pub cpu: Option<u16>,
    /// Ever initialized (`post_init_entity_util_avg`).
    pub started: bool,
}

impl TaskPelt {
    pub const fn new() -> Self {
        TaskPelt {
            avg: SchedAvg::new(),
            util_est: 0,
            clock: 0,
            wall: 0,
            on_rq: false,
            cpu: None,
            started: false,
        }
    }

    /// `post_init_entity_util_avg`: a new thread starts with a share of its
    /// first CPU's utilization, `util * weight / (load + 1)`, never more than
    /// half of what that CPU has spare. With every thread at the default
    /// weight, the run queue's load is its runnable average.
    pub fn post_init(&mut self, now: u64, rq: &SchedAvg, cpu_scale: u32) {
        let cap = (cpu_scale as i64 - rq.util_avg as i64) / 2;
        let mut util = 0u32;
        if cap > 0 {
            util = if rq.util_avg != 0 {
                let u =
                    rq.util_avg as u64 * SCHED_CAPACITY_SCALE as u64 / (rq.runnable_avg as u64 + 1);
                u.min(cap as u64) as u32
            } else {
                cap as u32
            };
        }
        self.avg = SchedAvg::new();
        self.avg.util_avg = util;
        self.avg.runnable_avg = util;
        let divider = self.avg.divider();
        self.avg.util_sum = util * divider;
        self.avg.runnable_sum = util as u64 * divider as u64;
        self.clock = now;
        self.wall = now;
        self.avg.last_update_time = now;
        self.started = true;
    }

    /// `__update_load_avg_se` up to wall time `now`, the stretch since the
    /// last update spent running (its PELT clock scaled by the CPU's
    /// capacities) or not (following the wall clock).
    #[inline]
    pub fn advance(&mut self, now: u64, running: bool, cpu_scale: u32, freq_scale: u32) -> bool {
        let delta = now.saturating_sub(self.wall);
        self.wall = self.wall.max(now);
        self.clock += if running {
            cap_scale(cap_scale(delta, cpu_scale), freq_scale)
        } else {
            delta
        };
        let on_rq = self.on_rq;
        let moved = self.avg.update(
            self.clock,
            on_rq,
            (on_rq as u32) << SCHED_CAPACITY_SHIFT,
            running && on_rq,
        );
        if moved {
            // `cfs_se_util_change`.
            self.util_est &= !UTIL_AVG_UNCHANGED;
        }
        moved
    }

    /// `_task_util_est`: the estimate without its flag.
    #[inline]
    pub fn util_est_raw(&self) -> u32 {
        self.util_est & !UTIL_AVG_UNCHANGED
    }

    /// `task_util_est`.
    #[inline]
    pub fn task_util_est(&self) -> u32 {
        self.avg.util_avg.max(self.util_est_raw())
    }

    /// `util_est_update`, at a dequeue: on a sleep, move the estimate toward
    /// the utilization the thread slept with -- straight up when it grew, a
    /// quarter of the way down when it shrank -- unless that utilization
    /// cannot be trusted (it did not get the CPU it wanted, or it is above
    /// what the CPU can give).
    pub fn util_est_update(&mut self, task_sleep: bool, cpu_scale: u32) {
        if !task_sleep {
            return;
        }
        let mut ewma = self.util_est;
        if ewma & UTIL_AVG_UNCHANGED != 0 {
            return;
        }
        let dequeued = self.avg.util_avg;
        if ewma <= dequeued {
            self.util_est = dequeued | UTIL_AVG_UNCHANGED;
            return;
        }
        let last_ewma_diff = ewma - dequeued;
        if last_ewma_diff < UTIL_EST_MARGIN {
            self.util_est = ewma | UTIL_AVG_UNCHANGED;
            return;
        }
        if dequeued > cpu_scale {
            return;
        }
        if dequeued + UTIL_EST_MARGIN < self.avg.runnable_avg {
            self.util_est = ewma | UTIL_AVG_UNCHANGED;
            return;
        }
        ewma <<= UTIL_EST_WEIGHT_SHIFT;
        ewma -= last_ewma_diff;
        ewma >>= UTIL_EST_WEIGHT_SHIFT;
        self.util_est = ewma | UTIL_AVG_UNCHANGED;
    }
}

// ── per-CPU state ────────────────────────────────────────────────────────────

/// The `SCHED_CPUFREQ_IOWAIT` flag of `cpufreq_update_util`.
pub const SCHED_CPUFREQ_IOWAIT: u32 = 1 << 0;

/// A bare spin lock: a flag and the data, nothing else. The kernel's own
/// locks record their holders for diagnostics, which on a path taken at
/// every thread switch cost more than the load tracking they guarded. Both
/// users below are uncontended by construction (one CPU's run queue, one
/// thread's signal); the flag is for the hosted build and for readers.
pub struct RawSpin<T> {
    locked: AtomicBool,
    data: core::cell::UnsafeCell<T>,
}

// SAFETY: the data is only reached through `lock`, which excludes others.
unsafe impl<T: Send> Sync for RawSpin<T> {}
unsafe impl<T: Send> Send for RawSpin<T> {}

pub struct RawSpinGuard<'a, T> {
    lock: &'a RawSpin<T>,
}

impl<T> RawSpin<T> {
    pub const fn new(v: T) -> Self {
        RawSpin {
            locked: AtomicBool::new(false),
            data: core::cell::UnsafeCell::new(v),
        }
    }

    #[inline]
    pub fn lock(&self) -> RawSpinGuard<'_, T> {
        while self
            .locked
            .compare_exchange_weak(false, true, Acquire, Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        RawSpinGuard { lock: self }
    }
}

impl<T> core::ops::Deref for RawSpinGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: held.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> core::ops::DerefMut for RawSpinGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: held, and only once.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for RawSpinGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.locked.store(false, Release);
    }
}

/// Each CPU's run-queue signal. Only that CPU touches it, from thread
/// context and from its own tick, so the lock is never contended: it is
/// there for the hosted build, where every test thread is "CPU 0". Taken
/// with interrupts off ([`with_rq`]) so the tick cannot land inside.
static RQ: [RawSpin<RqPelt>; MAX_CORE_NUM] = [const { RawSpin::new(RqPelt::new()) }; MAX_CORE_NUM];

/// Run `f` on `cpu`'s run queue with interrupts off.
#[inline]
fn with_rq<R>(cpu: usize, f: impl FnOnce(&mut RqPelt) -> R) -> R {
    let was_on = crate::interrupt::intr_get();
    if was_on {
        crate::interrupt::intr_off();
    }
    let r = f(&mut RQ[cpu].lock());
    if was_on {
        crate::interrupt::intr_on();
    }
    r
}
/// `h_nr_running`: threads on each run queue, running or waiting.
static NR_RUNNING: [AtomicU32; MAX_CORE_NUM] = [const { AtomicU32::new(0) }; MAX_CORE_NUM];
/// `cfs_rq->avg.util_est`: the sum of the estimates of the threads queued.
static RQ_UTIL_EST: [AtomicU32; MAX_CORE_NUM] = [const { AtomicU32::new(0) }; MAX_CORE_NUM];
/// `cfs_rq->removed`: what threads that left for another CPU or died took
/// with them, for the owner to subtract at its next update.
static REMOVED_UTIL: [AtomicU32; MAX_CORE_NUM] = [const { AtomicU32::new(0) }; MAX_CORE_NUM];
static REMOVED_RUNNABLE: [AtomicU32; MAX_CORE_NUM] = [const { AtomicU32::new(0) }; MAX_CORE_NUM];
/// The averages, published after each update for readers on other CPUs.
static UTIL_AVG: [AtomicU32; MAX_CORE_NUM] = [const { AtomicU32::new(0) }; MAX_CORE_NUM];
static RUNNABLE_AVG: [AtomicU32; MAX_CORE_NUM] = [const { AtomicU32::new(0) }; MAX_CORE_NUM];
/// `arch_freq_scale` and `cpu_scale`.
static FREQ_SCALE: [AtomicU32; MAX_CORE_NUM] =
    [const { AtomicU32::new(SCHED_CAPACITY_SCALE) }; MAX_CORE_NUM];
static CPU_SCALE: [AtomicU32; MAX_CORE_NUM] =
    [const { AtomicU32::new(SCHED_CAPACITY_SCALE) }; MAX_CORE_NUM];
/// `arch_scale_freq_invariant()`.
static FREQ_INVARIANT: AtomicBool = AtomicBool::new(false);
/// Entries into the idle loop (`tick_nohz_get_idle_calls_cpu`).
static IDLE_CALLS: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];

#[inline]
fn this_cpu() -> usize {
    crate::cpu::cpu_id() as usize
}

#[inline]
fn now_ns() -> u64 {
    crate::timer::timer_now().as_nanos() as u64
}

fn sat_add(a: &AtomicU32, v: u32) {
    if v != 0 {
        a.fetch_add(v, Relaxed);
    }
}

fn sat_sub(a: &AtomicU32, v: u32) {
    if v == 0 {
        return;
    }
    let mut cur = a.load(Relaxed);
    while let Err(seen) = a.compare_exchange_weak(cur, cur.saturating_sub(v), Relaxed, Relaxed) {
        cur = seen;
    }
}

/// `arch_scale_freq_capacity`.
#[inline]
pub fn freq_scale(cpu: usize) -> u32 {
    if cpu < MAX_CORE_NUM {
        FREQ_SCALE[cpu].load(Relaxed)
    } else {
        SCHED_CAPACITY_SCALE
    }
}

/// `arch_scale_cpu_capacity`.
#[inline]
pub fn cpu_scale(cpu: usize) -> u32 {
    if cpu < MAX_CORE_NUM {
        CPU_SCALE[cpu].load(Relaxed)
    } else {
        SCHED_CAPACITY_SCALE
    }
}

/// From the architecture's tick (`scale_freq_tick`): this CPU's clock over
/// the maximum, 1..=1024.
pub fn set_freq_scale(cpu: usize, scale: u32) {
    if cpu < MAX_CORE_NUM {
        FREQ_SCALE[cpu].store(scale.clamp(1, SCHED_CAPACITY_SCALE), Relaxed);
    }
}

/// `arch_scale_freq_invariant()`: whether [`set_freq_scale`] is fed.
pub fn freq_invariant() -> bool {
    FREQ_INVARIANT.load(Relaxed)
}

pub fn set_freq_invariant(on: bool) {
    FREQ_INVARIANT.store(on, Relaxed);
    if !on {
        for s in FREQ_SCALE.iter() {
            s.store(SCHED_CAPACITY_SCALE, Relaxed);
        }
    }
}

/// Entries into the idle loop of `cpu` so far.
pub fn idle_calls(cpu: usize) -> u64 {
    if cpu < MAX_CORE_NUM {
        IDLE_CALLS[cpu].load(Relaxed)
    } else {
        0
    }
}

/// `update_cfs_rq_load_avg` on `cpu`'s run queue, its lock held: clocks to
/// `now`, removed signals out, sums decayed and added. True when the CPU's
/// utilization moved (`cfs_rq_util_change` is due).
fn rq_update(cpu: usize, rq: &mut RqPelt, now: u64) -> bool {
    let since = rq.clock_task;
    rq.update_clock(now, cpu_scale(cpu), freq_scale(cpu));
    let mut decayed = false;
    // Looked at before taken: nearly always nothing was removed.
    if REMOVED_UTIL[cpu].load(Relaxed) != 0 || REMOVED_RUNNABLE[cpu].load(Relaxed) != 0 {
        let ru = REMOVED_UTIL[cpu].swap(0, Relaxed);
        let rr = REMOVED_RUNNABLE[cpu].swap(0, Relaxed);
        rq.avg.remove(ru, rr);
        decayed = true;
    }
    decayed |= rq.update_avg(since);
    // A change made from another CPU (a queued thread taken away) counts
    // from here.
    rq.nr = NR_RUNNING[cpu].load(Relaxed);
    if decayed {
        publish(cpu, rq);
    }
    decayed
}

fn publish(cpu: usize, rq: &RqPelt) {
    UTIL_AVG[cpu].store(rq.avg.util_avg, Relaxed);
    RUNNABLE_AVG[cpu].store(rq.avg.runnable_avg, Relaxed);
}

/// Whether each CPU is in its idle loop, as its run queue last saw: the
/// cheap look that lets a repeated edge return before reading the clock.
static IN_IDLE: [AtomicBool; MAX_CORE_NUM] = [const { AtomicBool::new(false) }; MAX_CORE_NUM];

/// The calling CPU enters (`true`) or leaves its idle loop: the halt, and
/// the poll before it (as Linux's `cpuidle-haltpoll` polls inside the idle
/// task). Its run queue is brought up to now under the state it was in.
/// Saying what is already so costs one load.
pub fn cpu_set_idle(idle: bool) {
    let cpu = this_cpu();
    if cpu >= MAX_CORE_NUM || IN_IDLE[cpu].load(Relaxed) == idle {
        return;
    }
    cpu_set_idle_at(cpu, idle, now_ns());
}

fn cpu_set_idle_at(cpu: usize, idle: bool, now: u64) {
    let changed = with_rq(cpu, |rq| {
        if rq.idle == idle && rq.started {
            IN_IDLE[cpu].store(idle, Relaxed);
            return false;
        }
        let changed = rq_update(cpu, rq, now);
        if idle {
            rq.enter_idle();
            IDLE_CALLS[cpu].fetch_add(1, Relaxed);
        } else {
            rq.exit_idle();
        }
        IN_IDLE[cpu].store(idle, Relaxed);
        changed
    });
    if changed {
        cpufreq_update_util(cpu, now, 0);
    }
}

/// From every timer tick of the calling CPU (`task_tick_fair` ->
/// `update_load_avg`, and the `cpufreq_update_util` it ends in).
pub fn tick() {
    let cpu = this_cpu();
    if cpu >= MAX_CORE_NUM {
        return;
    }
    let now = now_ns();
    with_rq(cpu, |rq| rq_update(cpu, rq, now));
    cpufreq_update_util(cpu, now, 0);
}

/// `cpufreq_update_util`: tell the CPU's frequency governor, if one is
/// listening (`cpufreq_add_update_util_hook`), that its utilization moved.
#[inline]
pub fn cpufreq_update_util(cpu: usize, now: u64, flags: u32) {
    if crate::common::schedutil::active(cpu) {
        crate::common::schedutil::update_util(cpu, now, flags);
    } else if flags & SCHED_CPUFREQ_IOWAIT != 0 {
        // The active driver's own hook (`intel_pstate`'s iowait boost);
        // without the flag the tick already calls it.
        crate::hal_fn::cpu::cpufreq_update_util(true);
    }
}

/// One CPU's signal as the governor and the readers see it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuLoad {
    pub util_avg: u32,
    pub runnable_avg: u32,
    pub util_est: u32,
    pub nr_running: u32,
    pub freq_scale: u32,
    pub cpu_scale: u32,
}

/// The CPU's signal now (as last updated).
pub fn cpu_load(cpu: usize) -> CpuLoad {
    if cpu >= MAX_CORE_NUM {
        return CpuLoad::default();
    }
    CpuLoad {
        util_avg: UTIL_AVG[cpu].load(Relaxed),
        runnable_avg: RUNNABLE_AVG[cpu].load(Relaxed),
        util_est: RQ_UTIL_EST[cpu].load(Relaxed),
        nr_running: NR_RUNNING[cpu].load(Relaxed),
        freq_scale: freq_scale(cpu),
        cpu_scale: cpu_scale(cpu),
    }
}

/// `cpu_util(cpu, NULL, -1, boost)`: the CPU's utilization, raised to its
/// runnable average with `boost` (threads waiting for it are demand too)
/// and to the estimate of the threads queued, never above its capacity.
pub fn cpu_util(l: &CpuLoad, boost: bool) -> u32 {
    let mut util = l.util_avg;
    if boost {
        util = util.max(l.runnable_avg);
    }
    util = util.max(l.util_est);
    util.min(l.cpu_scale)
}

/// `cpu_util_cfs_boost`: what schedutil asks.
pub fn cpu_util_cfs_boost(cpu: usize) -> u32 {
    cpu_util(&cpu_load(cpu), true)
}

/// How a thread's turn on a CPU ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollEnd {
    /// It still wants the CPU: preempted or gave it up (`yield`).
    Preempted,
    /// It went to sleep (`DEQUEUE_SLEEP`).
    Sleep,
    /// It is gone (`task_dead_fair`).
    Exit,
}

/// A thread's PELT signal, updated around each of its turns on a CPU.
///
/// Only the poll of the thread touches it (a task is polled on one CPU at a
/// time), so the lock is uncontended but for a reader's snapshot.
pub struct ThreadLoad {
    inner: RawSpin<TaskPelt>,
}

impl Default for ThreadLoad {
    fn default() -> Self {
        Self::new()
    }
}

impl ThreadLoad {
    pub const fn new() -> Self {
        ThreadLoad {
            inner: RawSpin::new(TaskPelt::new()),
        }
    }

    /// A copy of the state, for readers.
    pub fn snapshot(&self) -> TaskPelt {
        *self.inner.lock()
    }

    /// The thread is about to run on the calling CPU at `now`: the time
    /// since its last turn decays its signal; then, as `enqueue_task_fair`
    /// does, it is put on this CPU's run queue if it was asleep, and its
    /// signal is moved here if it was last on another CPU (removed from
    /// that one, attached to this one) or is new. A thread that was
    /// preempted and resumes on the same CPU changes nothing on the run
    /// queue, which is not touched.
    /// `cpu` is the calling CPU.
    pub fn run_begin(&self, cpu: usize, now: u64) {
        if cpu >= MAX_CORE_NUM {
            return;
        }
        // A thread runs: the CPU is out of its idle loop, whatever path
        // brought it here (the idle callback can find work after the poll).
        if IN_IDLE[cpu].load(Relaxed) {
            cpu_set_idle_at(cpu, false, now);
        }
        let mut t = self.inner.lock();
        let migrated = t.cpu != Some(cpu as u16);
        if t.started {
            // Not running: the scales do not enter.
            t.advance(now, false, SCHED_CAPACITY_SCALE, SCHED_CAPACITY_SCALE);
        }
        if !migrated && t.on_rq {
            return;
        }
        let cs = cpu_scale(cpu);
        if migrated {
            if let Some(old) = t.cpu {
                let old = old as usize;
                // `migrate_task_rq_fair` -> `remove_entity_load_avg`.
                sat_add(&REMOVED_UTIL[old], t.avg.util_avg);
                sat_add(&REMOVED_RUNNABLE[old], t.avg.runnable_avg);
                if t.on_rq {
                    sat_sub(&NR_RUNNING[old], 1);
                    sat_sub(&RQ_UTIL_EST[old], t.util_est_raw());
                    t.on_rq = false;
                }
            }
        }
        // `util_est_enqueue`, then on the queue.
        sat_add(&RQ_UTIL_EST[cpu], t.util_est_raw());
        let nr = NR_RUNNING[cpu].fetch_add(1, Relaxed) + 1;
        let changed = with_rq(cpu, |rq| {
            if !migrated && t.started {
                // A wake on the CPU it slept on: only the count changes.
                rq.note_nr(now, nr);
                return false;
            }
            // New here: the signal is brought up to now, then the thread's
            // is attached (`attach_entity_load_avg`).
            rq.note_nr(now, nr - 1);
            rq_update(cpu, rq, now);
            rq.note_nr(now, nr);
            if !t.started {
                t.post_init(now, &rq.avg, cs);
            }
            rq.avg.attach(t.avg.util_avg, t.avg.runnable_avg);
            publish(cpu, rq);
            true
        });
        t.cpu = Some(cpu as u16);
        t.on_rq = true;
        drop(t);
        if changed {
            cpufreq_update_util(cpu, now, 0);
        }
    }

    /// The thread's turn ended at `now` after `run_ns` of it on the CPU
    /// (the rest it spent waiting inside the turn): its signal takes the
    /// running time, and the end decides whether it leaves the run queue.
    /// `this` is the calling CPU.
    pub fn run_end(&self, this: usize, run_ns: u64, now: u64, how: PollEnd) {
        let mut t = self.inner.lock();
        if !t.started {
            return;
        }
        let Some(cpu) = t.cpu.map(|c| c as usize) else {
            return;
        };
        let cs = cpu_scale(cpu);
        let run_until = t.wall.saturating_add(run_ns).min(now);
        t.advance(run_until, true, cs, freq_scale(cpu));
        if run_until != now {
            t.advance(now, false, cs, SCHED_CAPACITY_SCALE);
        }
        if how == PollEnd::Preempted {
            // Still on the queue: nothing changes for the CPU.
            return;
        }
        let here = cpu == this;
        let mut changed = false;
        if t.on_rq {
            // `util_est_dequeue`, off the queue, `util_est_update`.
            sat_sub(&RQ_UTIL_EST[cpu], t.util_est_raw());
            sat_sub(&NR_RUNNING[cpu], 1);
            t.on_rq = false;
            t.util_est_update(how == PollEnd::Sleep, cs);
        }
        if here {
            let nr = NR_RUNNING[cpu].load(Relaxed);
            changed = with_rq(cpu, |rq| {
                rq.note_nr(now, nr);
                if how == PollEnd::Exit {
                    // Gone for good: its signal leaves with it.
                    rq.avg.remove(t.avg.util_avg, t.avg.runnable_avg);
                    publish(cpu, rq);
                    return true;
                }
                false
            });
        } else if how == PollEnd::Exit {
            sat_add(&REMOVED_UTIL[cpu], t.avg.util_avg);
            sat_add(&REMOVED_RUNNABLE[cpu], t.avg.runnable_avg);
        }
        if how == PollEnd::Exit {
            t.cpu = None;
        }
        drop(t);
        if changed {
            cpufreq_update_util(cpu, now, 0);
        }
    }
}

#[cfg(test)]
#[path = "pelt_tests.rs"]
mod tests;
