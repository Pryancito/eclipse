//! Linux's `cpuidle` core and its two governors for tickless kernels, `menu`
//! and `teo`, without the hardware.
//!
//! A *driver* (on x86_64 `intel_idle`, or `acpi_idle` where it has no table)
//! registers the idle states a CPU can enter, shallowest first, with state 0
//! always `POLL`. Every time a CPU runs out of work the *governor* picks one
//! from how long the CPU is expected to sleep, the architecture enters it,
//! and the time it really slept is fed back with [`reflect`]. What userspace
//! reads and writes under `/sys/devices/system/cpu/cpuidle/` and
//! `cpuN/cpuidle/stateK/` is this, formatted as Linux formats it.
//!
//! The governors are ports of Linux's, line for line where it matters, so the
//! comments name the Linux function each piece comes from. As in Linux the
//! governor also decides whether the idle period stops the tick
//! ([`Selection::stop_tick`]); here "stopping" is stretching the CPU's LAPIC
//! count to its next deadline, at most 50 ms, and every halt is its own idle
//! period (the executor's idle callback puts the tick back before each), so
//! [`Timing::tick_stopped`] is normally false when a governor runs.
//!
//! References: Linux `drivers/cpuidle/{cpuidle.c,sysfs.c,poll_state.c}`,
//! `drivers/cpuidle/governors/{menu.c,teo.c,gov.h}`, and
//! Documentation/admin-guide/pm/cpuidle.rst.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

/// `CPUIDLE_STATE_MAX`.
pub const STATE_MAX: usize = 10;
const NSEC_PER_USEC: u64 = 1000;
/// `RESIDENCY_THRESHOLD_NS` (gov.h).
pub const RESIDENCY_THRESHOLD_NS: u64 = 15 * NSEC_PER_USEC;
/// `CPUIDLE_POLL_MIN`.
pub const POLL_MIN_NS: u64 = 10 * NSEC_PER_USEC;
/// `KTIME_MAX` for a duration nobody bounded.
pub const NO_LIMIT_NS: u64 = i64::MAX as u64;

/// State flags, with Linux's bit numbers (`include/linux/cpuidle.h` for the
/// first ones, `intel_idle.c` for the driver's own).
pub mod flag {
    pub const POLLING: u32 = 1 << 0;
    /// The local timer stops in this state: usable only with a broadcast
    /// timer, which this kernel does not have, so such a state is never
    /// registered.
    pub const TIMER_STOP: u32 = 1 << 2;
    pub const UNUSABLE: u32 = 1 << 3;
    /// Registered, but disabled until somebody writes 0 to its `disable`.
    pub const OFF: u32 = 1 << 4;
    pub const TLB_FLUSHED: u32 = 1 << 5;
    /// `intel_idle`'s: enter with interrupts on (`sti; mwait`).
    pub const IRQ_ENABLE: u32 = 1 << 14;
    pub const ALWAYS_ENABLE: u32 = 1 << 15;
    pub const IBRS: u32 = 1 << 16;
    pub const INIT_XSTATE: u32 = 1 << 17;
    pub const PARTIAL_HINT_MATCH: u32 = 1 << 18;
}

/// How the architecture enters a state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// Spin with interrupts on until one arrives or the poll limit passes
    /// (`poll_idle`).
    Poll,
    /// `sti; hlt` (C1 of `acpi_idle` without `_CST`, `default_idle`).
    Halt,
    /// `monitor; mwait` with this hint in EAX (`mwait_idle_with_hints`).
    Mwait { hint: u8 },
}

/// One idle state (`struct cpuidle_state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    pub name: &'static str,
    pub desc: &'static str,
    pub entry: Entry,
    pub flags: u32,
    pub exit_latency_ns: u64,
    pub target_residency_ns: u64,
}

impl State {
    /// `cpuidle_poll_state_init`.
    pub const fn poll() -> State {
        State {
            name: "POLL",
            desc: "CPUIDLE CORE POLL IDLE",
            entry: Entry::Poll,
            flags: flag::POLLING,
            exit_latency_ns: 0,
            target_residency_ns: 0,
        }
    }

    pub fn is_polling(&self) -> bool {
        self.flags & flag::POLLING != 0
    }
}

/// A registered driver (`struct cpuidle_driver`): its name and states,
/// `states[0]` the polling one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Driver {
    pub name: &'static str,
    pub states: Vec<State>,
}

/// The governors, in the order `available_governors` lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Governor {
    Menu,
    Teo,
}

/// What `available_governors` reads.
pub const AVAILABLE_GOVERNORS: &str = "menu teo";

impl Governor {
    pub fn name(self) -> &'static str {
        match self {
            Governor::Menu => "menu",
            Governor::Teo => "teo",
        }
    }

    /// A write to `current_governor` or `cpuidle.governor=`: the name,
    /// trailing newline allowed; anything else is `-EINVAL`.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "menu" => Some(Governor::Menu),
            "teo" => Some(Governor::Teo),
            _ => None,
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            Governor::Menu => 0,
            Governor::Teo => 1,
        }
    }

    fn from_u8(v: u8) -> Self {
        if v == 1 {
            Governor::Teo
        } else {
            Governor::Menu
        }
    }
}

// ── Boot options ────────────────────────────────────────────────────────────

/// `idle=` (`arch/x86/kernel/process.c`, `idle_setup`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleOverride {
    /// No `idle=`: drivers load as usual.
    None,
    /// `idle=poll`: never halt; no `cpuidle`.
    Poll,
    /// `idle=halt`: `hlt` only; no `cpuidle`.
    Halt,
    /// `idle=nomwait`: no `intel_idle`, and `acpi_idle` may not use MWAIT.
    NoMwait,
}

/// The boot options of the `cpuidle` core and `intel_idle`, as Linux spells
/// them (dots in the key; the line's own separator is `:`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootOptions {
    /// `cpuidle.off=1`.
    pub off: bool,
    /// `cpuidle.governor=`.
    pub governor: Option<Governor>,
    /// `intel_idle.max_cstate=` (0 = the driver does not load).
    pub intel_max_cstate: Option<u32>,
    /// `intel_idle.states_off=` bit mask of states registered disabled.
    pub intel_states_off: u32,
    pub idle: IdleOverride,
}

impl BootOptions {
    pub fn parse(cmdline: &str) -> Self {
        use crate::common::cmdline::{parse_number, value};
        let num = |k: &str| value(cmdline, k).and_then(parse_number);
        let idle = match value(cmdline, "idle") {
            Some("poll") => IdleOverride::Poll,
            Some("halt") => IdleOverride::Halt,
            Some("nomwait") => IdleOverride::NoMwait,
            _ => IdleOverride::None,
        };
        BootOptions {
            off: num("cpuidle.off").unwrap_or(0) != 0,
            governor: value(cmdline, "cpuidle.governor").and_then(Governor::parse),
            intel_max_cstate: num("intel_idle.max_cstate").map(|v| v.min(u32::MAX as u64) as u32),
            intel_states_off: num("intel_idle.states_off").unwrap_or(0) as u32,
            idle,
        }
    }
}

// ── Governor inputs ─────────────────────────────────────────────────────────

/// What the timer code knows when a CPU goes idle: Linux's
/// `tick_nohz_get_sleep_length` and `tick_nohz_tick_stopped`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    /// Time to this CPU's next timer event as if the tick were stopped
    /// ([`NO_LIMIT_NS`] when none).
    pub sleep_length_ns: u64,
    /// Time to the next event that will really fire, the tick included
    /// (`delta_next`).
    pub delta_tick_ns: u64,
    /// The tick of this CPU is stretched for this idle period.
    pub tick_stopped: bool,
    /// `TICK_NSEC`: the period of the full-rate tick.
    pub tick_nsec: u64,
}

/// The per-CPU fields of `struct cpuidle_device` the governors read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DevState {
    /// Index of the state entered last, `-1` once the governor took it in.
    pub last_state_idx: i32,
    pub last_residency_ns: u64,
    /// The last `POLL` ended because its limit ran out, not on a wake.
    pub poll_time_limit: bool,
}

impl Default for DevState {
    fn default() -> Self {
        Self::new()
    }
}

impl DevState {
    pub const fn new() -> Self {
        DevState {
            last_state_idx: -1,
            last_residency_ns: 0,
            poll_time_limit: false,
        }
    }
}

/// One selection's view of the driver and the device.
pub struct Ctx<'a> {
    pub states: &'a [State],
    /// `states_usage[i].disable`.
    pub disabled: &'a [bool],
    /// `cpuidle_governor_latency_req`, in ns.
    pub latency_req_ns: i64,
    pub timing: Timing,
}

impl Ctx<'_> {
    fn count(&self) -> usize {
        self.states.len()
    }
    fn res(&self, i: usize) -> u64 {
        self.states[i].target_residency_ns
    }
    fn lat(&self, i: usize) -> u64 {
        self.states[i].exit_latency_ns
    }
    fn off(&self, i: usize) -> bool {
        self.disabled.get(i).copied().unwrap_or(true)
    }
}

/// No PM QoS request: Linux's `PM_QOS_CPU_LATENCY_DEFAULT_VALUE`
/// (2000 s) in ns.
pub const LATENCY_REQ_NONE_NS: i64 = 2_000_000_000 * NSEC_PER_USEC as i64;

// ── menu ────────────────────────────────────────────────────────────────────

const BUCKETS: usize = 6;
const INTERVAL_SHIFT: u32 = 3;
const INTERVALS: usize = 1 << INTERVAL_SHIFT;
const RESOLUTION: u64 = 1024;
const DECAY: u64 = 8;
const MAX_INTERESTING: u64 = 50_000 * NSEC_PER_USEC;

/// `struct menu_device`.
#[derive(Clone, Copy, Debug)]
pub struct Menu {
    needs_update: bool,
    tick_wakeup: bool,
    next_timer_ns: u64,
    bucket: usize,
    correction_factor: [u32; BUCKETS],
    intervals: [u32; INTERVALS],
    interval_ptr: usize,
}

fn which_bucket(duration_ns: u64) -> usize {
    match duration_ns {
        d if d < 10 * NSEC_PER_USEC => 0,
        d if d < 100 * NSEC_PER_USEC => 1,
        d if d < 1000 * NSEC_PER_USEC => 2,
        d if d < 10000 * NSEC_PER_USEC => 3,
        d if d < 100000 * NSEC_PER_USEC => 4,
        _ => 5,
    }
}

impl Default for Menu {
    fn default() -> Self {
        Self::new()
    }
}

impl Menu {
    /// `menu_enable_device`.
    pub const fn new() -> Self {
        Menu {
            needs_update: false,
            tick_wakeup: false,
            next_timer_ns: 0,
            bucket: 0,
            correction_factor: [(RESOLUTION * DECAY) as u32; BUCKETS],
            intervals: [0; INTERVALS],
            interval_ptr: 0,
        }
    }

    fn update_intervals(&mut self, interval_us: u32) {
        self.intervals[self.interval_ptr] = interval_us;
        self.interval_ptr += 1;
        if self.interval_ptr >= INTERVALS {
            self.interval_ptr = 0;
        }
    }

    /// `get_typical_interval`: the average of the recent idle durations
    /// when they agree, `u32::MAX` when they do not.
    fn typical_interval(&self) -> u32 {
        let (mut min_thresh, mut max_thresh): (i64, i64) = (-1, u32::MAX as i64);
        loop {
            let (mut max, mut min) = (0u32, u32::MAX);
            let (mut avg, mut variance, mut divisor) = (0u64, 0u64, 0u64);
            for &v in &self.intervals {
                let value = v as i64;
                if value <= min_thresh || value >= max_thresh {
                    continue;
                }
                divisor += 1;
                avg += v as u64;
                variance = variance.wrapping_add((v as u64) * (v as u64));
                max = max.max(v);
                min = min.min(v);
            }
            if max == 0 {
                return u32::MAX;
            }
            if divisor == INTERVALS as u64 {
                avg >>= INTERVAL_SHIFT;
                variance >>= INTERVAL_SHIFT;
            } else {
                avg /= divisor;
                variance /= divisor;
            }
            let avg_sq = avg * avg;
            let variance = variance.wrapping_sub(avg_sq);
            if variance <= u64::MAX / 36
                && ((avg_sq > variance * 36 && divisor * 4 >= INTERVALS as u64 * 3)
                    || variance <= 400)
            {
                return avg as u32;
            }
            if divisor * 4 <= INTERVALS as u64 * 3 {
                return u32::MAX;
            }
            if avg - min as u64 > max as u64 - avg {
                min_thresh = min as i64;
            } else {
                max_thresh = max as i64;
            }
        }
    }

    /// `menu_select`: the state index, and whether the tick could stop.
    pub fn select(&mut self, dev: &DevState, c: &Ctx) -> (usize, bool) {
        let latency_req = c.latency_req_ns;
        let tick = c.timing.tick_nsec;
        let stopped = c.timing.tick_stopped;
        if self.needs_update {
            self.update(dev, c);
            self.needs_update = false;
        } else if dev.last_residency_ns == 0 {
            self.update_intervals(u32::MAX);
        }

        let mut predicted_ns = self.typical_interval() as u64 * NSEC_PER_USEC;
        let delta_tick;
        if predicted_ns > RESIDENCY_THRESHOLD_NS || stopped {
            let delta = c.timing.sleep_length_ns;
            delta_tick = c.timing.delta_tick_ns;
            self.next_timer_ns = delta;
            self.bucket = which_bucket(delta);
            let factor = self.correction_factor[self.bucket] as u128;
            let scale = (RESOLUTION * DECAY * NSEC_PER_USEC) as u128;
            let timer_us = (scale / 2 + delta as u128 * factor) / scale;
            predicted_ns = predicted_ns.min((timer_us as u64).saturating_mul(NSEC_PER_USEC));
            if stopped && predicted_ns < tick && self.next_timer_ns > 2 * tick {
                predicted_ns = self.next_timer_ns;
            }
        } else {
            self.next_timer_ns = NO_LIMIT_NS;
            delta_tick = tick / 2;
            self.bucket = BUCKETS - 1;
        }

        if !c.off(0)
            && (latency_req == 0 || self.next_timer_ns < c.res(1) || latency_req < c.lat(1) as i64)
        {
            return (0, !c.states[0].is_polling());
        }

        let mut idx: i32 = -1;
        let mut i = 0;
        while i < c.count() {
            let s = &c.states[i];
            if c.off(i) {
                i += 1;
                continue;
            }
            if idx == -1 {
                idx = i as i32;
            }
            if s.exit_latency_ns as i64 > latency_req {
                break;
            }
            if s.target_residency_ns <= predicted_ns {
                idx = i as i32;
                i += 1;
                continue;
            }
            let cur = &c.states[idx as usize];
            if cur.is_polling()
                && s.target_residency_ns < RESIDENCY_THRESHOLD_NS
                && s.target_residency_ns <= self.next_timer_ns
                && s.exit_latency_ns <= predicted_ns
            {
                predicted_ns = s.target_residency_ns;
                idx = i as i32;
                break;
            }
            if predicted_ns < tick {
                break;
            }
            if !stopped {
                predicted_ns = cur.target_residency_ns;
                break;
            }
            if cur.target_residency_ns < tick && s.target_residency_ns <= delta_tick {
                idx = i as i32;
            }
            return (idx as usize, true);
        }
        if idx == -1 {
            idx = 0;
        }
        let mut idx = idx as usize;
        let mut stop_tick = true;
        if (c.states[idx].is_polling() || predicted_ns < tick) && !stopped {
            stop_tick = false;
            if idx > 0 && c.res(idx) > delta_tick {
                let mut i = idx;
                while i > 0 {
                    i -= 1;
                    if c.off(i) {
                        continue;
                    }
                    idx = i;
                    if c.res(i) <= delta_tick {
                        break;
                    }
                }
            }
        }
        (idx, stop_tick)
    }

    /// `menu_reflect`.
    pub fn reflect(&mut self, tick_wakeup: bool) {
        self.needs_update = true;
        self.tick_wakeup = tick_wakeup;
    }

    /// `menu_update`.
    fn update(&mut self, dev: &DevState, c: &Ctx) {
        let last_idx = dev.last_state_idx.max(0) as usize;
        let target = &c.states[last_idx.min(c.count() - 1)];
        let mut measured_ns = if self.tick_wakeup && self.next_timer_ns > c.timing.tick_nsec {
            9 * MAX_INTERESTING / 10
        } else if target.is_polling() && dev.poll_time_limit {
            self.next_timer_ns
        } else {
            let m = dev.last_residency_ns;
            if m > 2 * target.exit_latency_ns {
                m - target.exit_latency_ns
            } else {
                m / 2
            }
        };
        if measured_ns > self.next_timer_ns {
            measured_ns = self.next_timer_ns;
        }
        let mut new_factor = self.correction_factor[self.bucket] as u64;
        new_factor -= new_factor / DECAY;
        if self.next_timer_ns > 0 && measured_ns < MAX_INTERESTING {
            new_factor += RESOLUTION * measured_ns / self.next_timer_ns;
        } else {
            new_factor += RESOLUTION;
        }
        self.correction_factor[self.bucket] = new_factor.min(u32::MAX as u64) as u32;
        self.update_intervals((measured_ns / NSEC_PER_USEC).min(u32::MAX as u64) as u32);
    }
}

// ── teo ─────────────────────────────────────────────────────────────────────

const LATENCY_THRESHOLD_NS: i64 = (RESIDENCY_THRESHOLD_NS / 2) as i64;
const PULSE: u32 = 1024;
const DECAY_SHIFT: u32 = 3;

#[derive(Clone, Copy, Debug, Default)]
struct TeoBin {
    intercepts: u32,
    hits: u32,
}

/// `struct teo_cpu`.
#[derive(Clone, Copy, Debug)]
pub struct Teo {
    sleep_length_ns: u64,
    state_bins: [TeoBin; STATE_MAX],
    total: u32,
    total_tick: u32,
    tick_intercepts: u32,
    short_idles: u32,
    tick_wakeup: bool,
}

fn teo_decay(m: &mut u32) {
    let delta = *m >> DECAY_SHIFT;
    if delta != 0 {
        *m -= delta;
    } else {
        *m = 0;
    }
}

impl Default for Teo {
    fn default() -> Self {
        Self::new()
    }
}

impl Teo {
    /// `teo_enable_device`: everything zero.
    pub const fn new() -> Self {
        Teo {
            sleep_length_ns: 0,
            state_bins: [TeoBin {
                intercepts: 0,
                hits: 0,
            }; STATE_MAX],
            total: 0,
            total_tick: 0,
            tick_intercepts: 0,
            short_idles: 0,
            tick_wakeup: false,
        }
    }

    /// `teo_update`.
    fn update(&mut self, dev: &mut DevState, c: &Ctx) {
        let lat_ns = c.lat((dev.last_state_idx.max(0) as usize).min(c.count() - 1));
        let (mut idx_timer, mut idx_duration) = (0usize, 0usize);
        let mut total: u32 = 0;
        teo_decay(&mut self.short_idles);
        let measured_ns = if dev.poll_time_limit {
            dev.poll_time_limit = false;
            NO_LIMIT_NS
        } else {
            let m = dev.last_residency_ns;
            if m >= lat_ns {
                let m = m - lat_ns / 2;
                if m < RESIDENCY_THRESHOLD_NS {
                    self.short_idles = self.short_idles.wrapping_add(PULSE);
                }
                m
            } else {
                self.short_idles = self.short_idles.wrapping_add(PULSE);
                m / 2
            }
        };
        for i in 0..c.count() {
            let bin = &mut self.state_bins[i];
            teo_decay(&mut bin.hits);
            total = total.wrapping_add(bin.hits);
            teo_decay(&mut bin.intercepts);
            total = total.wrapping_add(bin.intercepts);
            let tr = c.res(i);
            if tr <= self.sleep_length_ns {
                idx_timer = i;
                if tr <= measured_ns {
                    idx_duration = i;
                }
            }
        }
        self.total = total.wrapping_add(PULSE);
        teo_decay(&mut self.tick_intercepts);
        teo_decay(&mut self.total_tick);
        if self.tick_wakeup {
            self.total_tick = self.total_tick.wrapping_add(PULSE);
            if 3 * self.total_tick as u64 > 2 * self.total as u64 {
                let last = c.count() - 1;
                self.state_bins[last].hits = self.state_bins[last].hits.wrapping_add(PULSE);
                return;
            }
            if 3 * (self.tick_intercepts as u64) < 2 * total as u64 {
                self.state_bins[idx_timer].hits =
                    self.state_bins[idx_timer].hits.wrapping_add(PULSE);
                return;
            }
        }
        if idx_timer == idx_duration
            && (self.sleep_length_ns as i128 - measured_ns as i128) < (lat_ns / 2) as i128
        {
            self.state_bins[idx_timer].hits = self.state_bins[idx_timer].hits.wrapping_add(PULSE);
        } else {
            self.state_bins[idx_duration].intercepts =
                self.state_bins[idx_duration].intercepts.wrapping_add(PULSE);
            if measured_ns <= c.timing.tick_nsec {
                self.tick_intercepts = self.tick_intercepts.wrapping_add(PULSE);
            }
        }
    }

    /// `teo_find_shallower_state`.
    fn find_shallower(c: &Ctx, mut state_idx: usize, duration_ns: u64) -> usize {
        let mut i = state_idx;
        while i > 0 {
            i -= 1;
            if c.off(i) {
                continue;
            }
            state_idx = i;
            if c.res(i) <= duration_ns {
                break;
            }
        }
        state_idx
    }

    /// `teo_select`.
    pub fn select(&mut self, dev: &mut DevState, c: &Ctx) -> (usize, bool) {
        let latency_req = c.latency_req_ns;
        let tick = c.timing.tick_nsec;
        let stopped = c.timing.tick_stopped;
        let mut delta_tick = tick / 2;
        let (mut idx_intercept_sum, mut intercept_sum, mut intercept_max) = (0u32, 0u32, 0u32);
        let (mut idx_hit_sum, mut hit_sum) = (0u32, 0u32);
        let mut intercept_max_idx: i32 = -1;
        let mut constraint_idx = 0usize;
        let (mut idx0, mut idx): (usize, i32) = (0, -1);

        if dev.last_state_idx >= 0 {
            self.update(dev, c);
            dev.last_state_idx = -1;
        }
        self.sleep_length_ns = NO_LIMIT_NS;
        if !c.off(0) {
            idx = 0;
        }
        for i in 1..c.count() {
            let prev = self.state_bins[i - 1];
            hit_sum = hit_sum.wrapping_add(prev.hits);
            intercept_sum = intercept_sum.wrapping_add(prev.intercepts);
            if prev.intercepts >= intercept_max {
                intercept_max = prev.intercepts;
                intercept_max_idx = i as i32 - 1;
            }
            if c.off(i) {
                continue;
            }
            if idx < 0 {
                idx0 = i;
            }
            idx = i as i32;
            if c.lat(i) as i64 <= latency_req {
                constraint_idx = i;
            }
            idx_intercept_sum = intercept_sum;
            idx_hit_sum = hit_sum;
        }

        if idx < 0 {
            return (0, false);
        }
        let mut idx = idx as usize;
        let duration_ns;
        'end: {
            if idx == idx0 {
                duration_ns = c.res(idx);
                break 'end;
            }
            if 2 * idx_intercept_sum as u64 > self.total.wrapping_sub(idx_hit_sum) as u64 {
                let mut sum = 0u32;
                let mut i = idx as i32 - 1;
                while i >= idx0 as i32 {
                    let iu = i as usize;
                    sum = sum.wrapping_add(self.state_bins[iu].intercepts);
                    if !c.off(iu) {
                        idx = iu;
                        if 2 * sum as u64 > idx_intercept_sum as u64 && i <= intercept_max_idx {
                            break;
                        }
                    }
                    i -= 1;
                }
            }
            if constraint_idx < idx0 {
                constraint_idx = idx0;
            }
            if idx > constraint_idx {
                idx = constraint_idx;
            }
            if !stopped
                && (idx == 0 || c.res(idx) < RESIDENCY_THRESHOLD_NS)
                && (2 * self.short_idles as u64 >= self.total as u64
                    || latency_req < LATENCY_THRESHOLD_NS)
            {
                return (idx, false);
            }
            let d = c.timing.sleep_length_ns;
            delta_tick = c.timing.delta_tick_ns;
            self.sleep_length_ns = d;
            if stopped && d > 2 * tick && c.res(idx) < tick {
                let mut i = constraint_idx;
                while i > idx {
                    if !c.off(i) && c.res(i) <= d {
                        idx = i;
                        break;
                    }
                    i -= 1;
                }
                return (idx, true);
            }
            if idx == 0 {
                return (idx, false);
            }
            if c.res(idx) > d {
                idx = Self::find_shallower(c, idx, d);
            }
            let mut dn = d;
            if c.res(idx) < tick && 3 * self.tick_intercepts as u64 >= 2 * self.total as u64 {
                dn = tick / 2;
            }
            duration_ns = dn;
        }
        if (!c.states[idx].is_polling() && duration_ns >= tick) || stopped {
            return (idx, true);
        }
        if idx > idx0 && c.res(idx) > delta_tick {
            idx = Self::find_shallower(c, idx, delta_tick);
        }
        (idx, false)
    }

    /// `teo_reflect`.
    pub fn reflect(&mut self, tick_wakeup: bool) {
        self.tick_wakeup = tick_wakeup;
    }
}

// ── The core: registration, per-CPU devices, statistics ────────────────────

/// `cpuidle_enter_state`'s bookkeeping of one idle period, pure: what the
/// `above` / `below` counters of the entered state get.
pub fn miss_kind(
    states: &[State],
    disabled: &[bool],
    entered: usize,
    diff_ns: u64,
) -> Option<bool> {
    let s = &states[entered];
    if diff_ns < s.target_residency_ns {
        // Too deep: a shallower enabled state existed.
        if (0..entered).rev().any(|i| !disabled[i]) {
            return Some(false);
        }
    } else if diff_ns > s.exit_latency_ns {
        // Too shallow: the next enabled state would have paid off.
        if let Some(i) = (entered + 1..states.len()).find(|&i| !disabled[i]) {
            if diff_ns - s.exit_latency_ns >= states[i].target_residency_ns {
                return Some(true);
            }
        }
    }
    None
}

/// `cpuidle_poll_time`: how long `POLL` spins before giving up.
pub fn poll_time(states: &[State], disabled: &[bool], tick_nsec: u64) -> u64 {
    let max = tick_nsec / 16;
    for i in 1..states.len() {
        if disabled[i] {
            continue;
        }
        let limit = states[i].target_residency_ns;
        if limit < POLL_MIN_NS {
            continue;
        }
        return limit.min(max);
    }
    max
}

const MAX_CPUS: usize = crate::config::MAX_CORE_NUM;

struct StateUsage {
    usage: AtomicU64,
    time_ns: AtomicU64,
    above: AtomicU64,
    below: AtomicU64,
    rejected: AtomicU64,
    disable: AtomicBool,
}

impl StateUsage {
    const fn new() -> Self {
        StateUsage {
            usage: AtomicU64::new(0),
            time_ns: AtomicU64::new(0),
            above: AtomicU64::new(0),
            below: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            disable: AtomicBool::new(false),
        }
    }
}

/// What the governors keep per CPU; touched only by the CPU itself.
struct CpuGov {
    gen: u32,
    kind: Governor,
    menu: Menu,
    teo: Teo,
    dev: DevState,
}

struct Device {
    registered: AtomicBool,
    usage: [StateUsage; STATE_MAX],
    /// `dev->poll_limit_ns`, 0 = recompute.
    poll_limit_ns: AtomicU64,
    gov: spin::Mutex<CpuGov>,
}

impl Device {
    const fn new() -> Self {
        Device {
            registered: AtomicBool::new(false),
            usage: [const { StateUsage::new() }; STATE_MAX],
            poll_limit_ns: AtomicU64::new(0),
            gov: spin::Mutex::new(CpuGov {
                gen: 0,
                kind: Governor::Menu,
                menu: Menu::new(),
                teo: Teo::new(),
                dev: DevState::new(),
            }),
        }
    }
}

static DRIVER: spin::Once<Driver> = spin::Once::new();
static DEVICES: [Device; MAX_CPUS] = [const { Device::new() }; MAX_CPUS];
static GOVERNOR: AtomicU8 = AtomicU8::new(0);
/// Bumped on every governor switch; a CPU whose data is older starts afresh
/// (`cpuidle_switch_governor` disables and re-enables every device).
static GOV_GEN: AtomicU32 = AtomicU32::new(1);
/// Selections that kept the tick running (`stop_tick == false`).
static KEEP_TICK: AtomicU64 = AtomicU64::new(0);

/// Register the driver, once per boot (`cpuidle_register_driver`). A driver
/// needs `POLL` and at least one real state, shallowest first.
pub fn register_driver(d: Driver) -> &'static Driver {
    DRIVER.call_once(|| {
        let mut d = d;
        d.states.truncate(STATE_MAX);
        d
    })
}

/// The registered driver, `None` when `cpuidle` is off on this machine.
pub fn driver() -> Option<&'static Driver> {
    DRIVER.get()
}

/// `cpuidle_register_device` for `cpu`: states flagged [`flag::OFF`] start
/// disabled.
pub fn register_cpu(cpu: usize) {
    let (Some(d), Some(dev)) = (driver(), DEVICES.get(cpu)) else {
        return;
    };
    for (i, s) in d.states.iter().enumerate() {
        dev.usage[i]
            .disable
            .store(s.flags & flag::OFF != 0, Ordering::Relaxed);
    }
    dev.poll_limit_ns.store(0, Ordering::Relaxed);
    dev.registered.store(true, Ordering::Release);
}

/// Whether `cpu` has a `cpuidle` directory.
pub fn cpu_registered(cpu: usize) -> bool {
    driver().is_some()
        && DEVICES
            .get(cpu)
            .is_some_and(|d| d.registered.load(Ordering::Acquire))
}

pub fn governor() -> Governor {
    Governor::from_u8(GOVERNOR.load(Ordering::Relaxed))
}

/// `cpuidle_switch_governor`.
pub fn set_governor(g: Governor) {
    if GOVERNOR.swap(g.as_u8(), Ordering::AcqRel) != g.as_u8() {
        GOV_GEN.fetch_add(1, Ordering::AcqRel);
    }
}

/// What the architecture is told to enter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub index: usize,
    pub state: State,
    /// For `POLL`: how long to spin.
    pub poll_limit_ns: u64,
    /// The governor's `stop_tick`: whether this idle period may stretch the
    /// tick (`tick_nohz_idle_stop_tick`) or must keep it.
    pub stop_tick: bool,
}

fn disabled_snapshot(dev: &Device, n: usize) -> [bool; STATE_MAX] {
    let mut out = [true; STATE_MAX];
    for (i, o) in out.iter_mut().enumerate().take(n) {
        *o = dev.usage[i].disable.load(Ordering::Relaxed);
    }
    out
}

/// `cpuidle_select` for the calling CPU, with interrupts off. `None` when
/// there is no driver (the caller halts as it always did).
pub fn select(cpu: usize, timing: Timing) -> Option<Selection> {
    let d = driver()?;
    let dev = DEVICES.get(cpu)?;
    if !dev.registered.load(Ordering::Acquire) {
        return None;
    }
    let n = d.states.len();
    let disabled = disabled_snapshot(dev, n);
    let c = Ctx {
        states: &d.states,
        disabled: &disabled[..n],
        latency_req_ns: LATENCY_REQ_NONE_NS,
        timing,
    };
    let mut g = dev.gov.lock();
    let gen = GOV_GEN.load(Ordering::Acquire);
    if g.gen != gen {
        // `cpuidle_enable_device` for the governor in charge now.
        g.gen = gen;
        g.kind = governor();
        g.menu = Menu::new();
        g.teo = Teo::new();
        g.dev = DevState::new();
    }
    let CpuGov {
        kind,
        menu,
        teo,
        dev: ds,
        ..
    } = &mut *g;
    let (index, stop_tick) = match kind {
        Governor::Menu => menu.select(ds, &c),
        Governor::Teo => teo.select(ds, &c),
    };
    drop(g);
    if !stop_tick {
        KEEP_TICK.fetch_add(1, Ordering::Relaxed);
    }
    let index = index.min(n - 1);
    let mut poll_limit_ns = 0;
    if d.states[index].is_polling() {
        poll_limit_ns = dev.poll_limit_ns.load(Ordering::Relaxed);
        if poll_limit_ns == 0 {
            poll_limit_ns = poll_time(&d.states, &disabled[..n], timing.tick_nsec);
            dev.poll_limit_ns.store(poll_limit_ns, Ordering::Relaxed);
        }
    }
    Some(Selection {
        index,
        state: d.states[index],
        poll_limit_ns,
        stop_tick,
    })
}

/// What happened in the state [`select`] chose: `cpuidle_enter_state`'s
/// accounting followed by `cpuidle_reflect`.
pub fn reflect(
    cpu: usize,
    index: usize,
    residency_ns: u64,
    poll_time_limit: bool,
    tick_wakeup: bool,
) {
    let (Some(d), Some(dev)) = (driver(), DEVICES.get(cpu)) else {
        return;
    };
    let n = d.states.len();
    if index >= n {
        return;
    }
    let u = &dev.usage[index];
    u.usage.fetch_add(1, Ordering::Relaxed);
    u.time_ns.fetch_add(residency_ns, Ordering::Relaxed);
    let disabled = disabled_snapshot(dev, n);
    match miss_kind(&d.states, &disabled[..n], index, residency_ns) {
        Some(false) => {
            u.above.fetch_add(1, Ordering::Relaxed);
        }
        Some(true) => {
            u.below.fetch_add(1, Ordering::Relaxed);
        }
        None => {}
    }
    let mut g = dev.gov.lock();
    g.dev.last_residency_ns = residency_ns;
    g.dev.poll_time_limit = poll_time_limit;
    g.dev.last_state_idx = index as i32;
    match g.kind {
        Governor::Menu => g.menu.reflect(tick_wakeup),
        Governor::Teo => g.teo.reflect(tick_wakeup),
    }
}

/// One state's counters, as `stateK/` shows them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub usage: u64,
    pub time_ns: u64,
    pub above: u64,
    pub below: u64,
    pub rejected: u64,
    pub disable: bool,
}

pub fn usage(cpu: usize, index: usize) -> Option<Usage> {
    let n = driver()?.states.len();
    if index >= n || !cpu_registered(cpu) {
        return None;
    }
    let u = &DEVICES[cpu].usage[index];
    Some(Usage {
        usage: u.usage.load(Ordering::Relaxed),
        time_ns: u.time_ns.load(Ordering::Relaxed),
        above: u.above.load(Ordering::Relaxed),
        below: u.below.load(Ordering::Relaxed),
        rejected: u.rejected.load(Ordering::Relaxed),
        disable: u.disable.load(Ordering::Relaxed),
    })
}

/// A write to `stateK/disable` (`store_state_disable`).
pub fn set_disable(cpu: usize, index: usize, off: bool) -> bool {
    let Some(n) = driver().map(|d| d.states.len()) else {
        return false;
    };
    if index >= n || !cpu_registered(cpu) {
        return false;
    }
    let dev = &DEVICES[cpu];
    dev.usage[index].disable.store(off, Ordering::Relaxed);
    // `cpuidle_poll_time` reads the disable bits once and caches.
    dev.poll_limit_ns.store(0, Ordering::Relaxed);
    true
}

/// Selections that kept the tick running.
pub fn keep_tick_count() -> u64 {
    KEEP_TICK.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    const TICK: u64 = 4_000_000;

    fn st(name: &'static str, lat_us: u64, res_us: u64) -> State {
        State {
            name,
            desc: name,
            entry: Entry::Mwait { hint: 0 },
            flags: 0,
            exit_latency_ns: lat_us * 1000,
            target_residency_ns: res_us * 1000,
        }
    }

    /// Linux's Alder Lake table after `intel_idle` drops C1: POLL, C1E, C6,
    /// C8, C10.
    fn adl() -> Vec<State> {
        vec![
            State::poll(),
            st("C1E", 2, 4),
            st("C6", 220, 600),
            st("C8", 280, 800),
            st("C10", 680, 2000),
        ]
    }

    fn timing(sleep_us: u64, stopped: bool) -> Timing {
        Timing {
            sleep_length_ns: sleep_us * 1000,
            delta_tick_ns: (sleep_us * 1000).min(TICK),
            tick_stopped: stopped,
            tick_nsec: TICK,
        }
    }

    fn ctx<'a>(s: &'a [State], d: &'a [bool], t: Timing) -> Ctx<'a> {
        Ctx {
            states: s,
            disabled: d,
            latency_req_ns: LATENCY_REQ_NONE_NS,
            timing: t,
        }
    }

    /// Run `rounds` idle periods of `slept_us` each with a timer `timer_us`
    /// away through `menu`, as the core would, and return the last choice.
    fn menu_run(
        m: &mut Menu,
        s: &[State],
        timer_us: u64,
        slept_us: u64,
        rounds: usize,
        stopped: bool,
    ) -> usize {
        let d = vec![false; s.len()];
        let mut dev = DevState::new();
        let mut last = 0;
        for _ in 0..rounds {
            let (i, _) = m.select(&dev, &ctx(s, &d, timing(timer_us, stopped)));
            dev.last_state_idx = i as i32;
            dev.last_residency_ns = slept_us * 1000;
            m.reflect(false);
            last = i;
        }
        last
    }

    fn teo_run(
        t: &mut Teo,
        s: &[State],
        timer_us: u64,
        slept_us: u64,
        rounds: usize,
        stopped: bool,
    ) -> usize {
        let d = vec![false; s.len()];
        let mut dev = DevState::new();
        let mut last = 0;
        for _ in 0..rounds {
            let (i, _) = t.select(&mut dev, &ctx(s, &d, timing(timer_us, stopped)));
            dev.last_state_idx = i as i32;
            dev.last_residency_ns = slept_us * 1000;
            t.reflect(false);
            last = i;
        }
        last
    }

    #[test]
    fn menu_goes_deep_when_the_cpu_sleeps_until_its_far_timer() {
        let s = adl();
        let mut m = Menu::new();
        assert_eq!(
            menu_run(&mut m, &s, 50_000, 50_000, 20, true),
            4,
            "C10 for 50 ms sleeps"
        );
    }

    #[test]
    fn menu_stays_shallow_when_wakes_come_long_before_the_timer() {
        let s = adl();
        let mut m = Menu::new();
        // Timer 50 ms away, but something wakes the CPU every 50 us: the
        // repeating interval wins over the timer.
        let i = menu_run(&mut m, &s, 50_000, 50, 20, false);
        assert_eq!(s[i].name, "C1E");
    }

    #[test]
    fn menu_never_picks_a_state_the_next_timer_cannot_pay_for() {
        let s = adl();
        let mut m = Menu::new();
        // A timer 300 us away: C6 needs 600 us to pay off.
        let i = menu_run(&mut m, &s, 300, 300, 20, true);
        assert!(s[i].target_residency_ns <= 300_000, "{}", s[i].name);
    }

    #[test]
    fn menu_polls_for_a_timer_closer_than_the_first_state_pays_off() {
        let s = adl();
        let mut m = Menu::new();
        let d = vec![false; s.len()];
        let (i, stop) = m.select(&DevState::new(), &ctx(&s, &d, timing(2, false)));
        // `last_residency_ns == 0` feeds UINT_MAX: no pattern, the timer
        // decides; 2 us < C1E's 4.
        assert_eq!((i, stop), (0, false));
    }

    #[test]
    fn menu_skips_disabled_states() {
        let s = adl();
        let mut m = Menu::new();
        let mut d = vec![false; s.len()];
        d[4] = true;
        let mut dev = DevState::new();
        let mut last = 0;
        for _ in 0..20 {
            let (i, _) = m.select(&dev, &ctx(&s, &d, timing(50_000, true)));
            dev.last_state_idx = i as i32;
            dev.last_residency_ns = 50_000_000;
            m.reflect(false);
            last = i;
        }
        assert_eq!(s[last].name, "C8");
    }

    #[test]
    fn menu_keeps_the_tick_for_short_sleeps_and_fits_under_it() {
        let s = adl();
        let mut m = Menu::new();
        // Real wakes every 1 ms, the tick 700 us away and running: the
        // prediction (1 ms) is under TICK_NSEC, so the tick stays and the
        // state must pay off before it (C6: 600 us), not C8 (800 us).
        let d = vec![false; s.len()];
        let mut dev = DevState::new();
        let mut last = (0, true);
        for _ in 0..20 {
            let t = Timing {
                sleep_length_ns: 50_000_000,
                delta_tick_ns: 700_000,
                tick_stopped: false,
                tick_nsec: TICK,
            };
            last = m.select(&dev, &ctx(&s, &d, t));
            dev.last_state_idx = last.0 as i32;
            dev.last_residency_ns = 1_000_000;
            m.reflect(false);
        }
        assert_eq!((s[last.0].name, last.1), ("C6", false));
    }

    #[test]
    fn menu_goes_deep_when_only_the_tick_wakes_it() {
        let s = adl();
        let mut m = Menu::new();
        let d = vec![false; s.len()];
        let mut dev = DevState::new();
        let mut last = (0, false);
        for _ in 0..20 {
            let t = Timing {
                sleep_length_ns: 50_000_000,
                delta_tick_ns: 4_000_000,
                tick_stopped: false,
                tick_nsec: TICK,
            };
            last = m.select(&dev, &ctx(&s, &d, t));
            dev.last_state_idx = last.0 as i32;
            dev.last_residency_ns = 4_000_000;
            m.reflect(true);
        }
        assert_eq!((s[last.0].name, last.1), ("C10", true));
    }

    #[test]
    fn typical_interval_drops_outliers_like_linux() {
        let mut m = Menu::new();
        for v in [100, 100, 100, 100, 100, 100, 100, 9000] {
            m.update_intervals(v);
        }
        assert_eq!(m.typical_interval(), 100);
        let mut m = Menu::new();
        for v in [10, 5000, 30, 7000, 2, 900, 40000, 1] {
            m.update_intervals(v);
        }
        assert_eq!(m.typical_interval(), u32::MAX);
    }

    #[test]
    fn teo_goes_deep_on_timer_wakes_and_shallow_on_intercepts() {
        let s = adl();
        let mut t = Teo::new();
        assert_eq!(teo_run(&mut t, &s, 50_000, 50_000, 40, true), 4);
        let mut t = Teo::new();
        let i = teo_run(&mut t, &s, 50_000, 30, 40, false);
        assert_eq!(s[i].name, "C1E", "early wakes are intercepts");
    }

    #[test]
    fn teo_respects_the_next_timer() {
        let s = adl();
        let mut t = Teo::new();
        let i = teo_run(&mut t, &s, 700, 700, 40, false);
        assert!(s[i].target_residency_ns <= 700_000, "{}", s[i].name);
    }

    #[test]
    fn one_enabled_state_is_used_alone() {
        let s = adl();
        let mut d = vec![true; s.len()];
        d[1] = true;
        d[2] = false;
        let mut t = Teo::new();
        let (i, _) = t.select(&mut DevState::new(), &ctx(&s, &d, timing(10, false)));
        assert_eq!(i, 2);
        let mut m = Menu::new();
        let (i, _) = m.select(&DevState::new(), &ctx(&s, &d, timing(10, false)));
        assert_eq!(i, 2, "menu: first enabled when nothing fits");
    }

    #[test]
    fn above_and_below_count_like_cpuidle_enter_state() {
        let s = adl();
        let d = vec![false; s.len()];
        // 100 us in C6 (needs 600): too deep.
        assert_eq!(miss_kind(&s, &d, 2, 100_000), Some(false));
        // 5 ms in C1E: C6 would have paid off.
        assert_eq!(miss_kind(&s, &d, 1, 5_000_000), Some(true));
        // 300 us in C1E: C6 would not.
        assert_eq!(miss_kind(&s, &d, 1, 300_000), None);
        // Too short for POLL, but nothing shallower exists.
        assert_eq!(miss_kind(&s, &d, 0, 0), None);
    }

    #[test]
    fn poll_time_is_the_first_enabled_states_residency_within_bounds() {
        let s = adl();
        let mut d = vec![false; s.len()];
        // C1E's 4 us is below POLL_MIN: skipped, C6's 600 us capped at
        // TICK/16 = 250 us.
        assert_eq!(poll_time(&s, &d, TICK), 250_000);
        d[2] = true;
        d[3] = true;
        d[4] = true;
        assert_eq!(poll_time(&s, &d, TICK), 250_000);
        let s2 = vec![State::poll(), st("C1", 2, 20)];
        assert_eq!(poll_time(&s2, &[false, false], TICK), 20_000);
    }

    #[test]
    fn boot_options_spell_like_linux() {
        let o = BootOptions::parse(
            "LOG=warn:cpuidle.governor=teo:intel_idle.max_cstate=2:idle=nomwait",
        );
        assert_eq!(o.governor, Some(Governor::Teo));
        assert_eq!(o.intel_max_cstate, Some(2));
        assert_eq!(o.idle, IdleOverride::NoMwait);
        assert!(!o.off);
        let o = BootOptions::parse("cpuidle.off=1:intel_idle.states_off=0x6");
        assert!(o.off);
        assert_eq!(o.intel_states_off, 6);
        assert_eq!(BootOptions::parse("").idle, IdleOverride::None);
        assert_eq!(BootOptions::parse("cpuidle.governor=ladder").governor, None);
    }

    #[test]
    fn governor_names_round_trip() {
        for g in [Governor::Menu, Governor::Teo] {
            assert_eq!(Governor::parse(&alloc::format!("{}\n", g.name())), Some(g));
            assert_eq!(Governor::from_u8(g.as_u8()), g);
        }
        assert_eq!(Governor::parse("haltpoll"), None);
    }
}
