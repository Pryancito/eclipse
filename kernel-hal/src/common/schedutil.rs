//! The `schedutil` cpufreq governor: Linux's
//! `kernel/sched/cpufreq_schedutil.c` for policies of one CPU each (what
//! `intel_cpufreq`, `amd-pstate` and `acpi-cpufreq` make on x86), driven from
//! the scheduler's own utilization signal ([`super::pelt`]).
//!
//! Every time a CPU's utilization moves, [`update_util`] runs on that CPU
//! (`cpufreq_update_util`): no more often than the policy's rate limit, it
//! takes the CPU's utilization (`cpu_util_cfs_boost`), adds 25 % headroom
//! (`map_util_perf`), takes the I/O-wait boost if higher, and asks the driver
//! for that much performance -- in performance units with `adjust_perf` when
//! the driver has it and the signal is frequency-invariant, else as a
//! frequency, `max_freq * util / capacity` (`get_next_freq`), through
//! `fast_switch`. It never lowers the target while the CPU has not been idle
//! since the last update (`sugov_hold_freq`).
//!
//! The driver is the frequency driver in passive mode; it starts the governor
//! on a policy with [`start`] when its `scaling_governor` becomes
//! `schedutil` and stops it with [`stop`], and tells it of new limits with
//! [`limits_changed`] (`sugov_limits`).
//!
//! What is not here, because nothing feeds it yet: RT and deadline classes
//! (Linux runs a CPU with a runnable RT task at the maximum), IRQ time, and
//! uclamp. With none of them `effective_cpu_util` is the CFS utilization
//! capped at the capacity, with no minimum.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering::*};

use super::pelt::{self, SCHED_CAPACITY_SCALE, SCHED_CAPACITY_SHIFT, SCHED_CPUFREQ_IOWAIT};
use crate::config::MAX_CORE_NUM;

/// `IOWAIT_BOOST_MIN`: an eighth of the capacity.
pub const IOWAIT_BOOST_MIN: u32 = SCHED_CAPACITY_SCALE / 8;

/// `TICK_NSEC` at HZ=250, the period of the tick here.
pub const TICK_NSEC: u64 = 4_000_000;

/// A policy's frequencies, in kHz, as schedutil reads them from the policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SugovLimits {
    /// `policy->cur`.
    pub cur_khz: u32,
    /// `policy->min` / `policy->max`: the limits in force.
    pub min_khz: u32,
    pub max_khz: u32,
    /// `policy->cpuinfo.max_freq`.
    pub cpuinfo_max_khz: u32,
}

/// What the frequency driver in passive mode gives the governor.
pub trait SchedutilDriver: Sync {
    /// `cpufreq_driver_adjust_perf`: run `cpu` at `target_perf` out of
    /// `capacity`, never under `min_perf`. False when the driver has no such
    /// entry, and the frequency path is taken instead.
    fn adjust_perf(&self, cpu: usize, min_perf: u32, target_perf: u32, capacity: u32) -> bool;
    /// `cpufreq_driver_fast_switch`: the frequency it set, or 0.
    fn fast_switch(&self, cpu: usize, target_khz: u32) -> u32;
    /// The policy's frequencies, `None` when `cpu` has none.
    fn limits(&self, cpu: usize) -> Option<SugovLimits>;
    /// `cpufreq_policy_transition_delay_us`: the default `rate_limit_us`.
    fn transition_delay_us(&self, cpu: usize) -> u32;
}

/// `struct sugov_cpu` and `struct sugov_policy` of a one-CPU policy: the
/// pure state machine, with no hardware behind it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sugov {
    // sugov_cpu
    pub last_update: u64,
    pub iowait_boost: u32,
    pub iowait_boost_pending: bool,
    pub util: u32,
    pub bw_min: u32,
    pub saved_idle_calls: u64,
    // sugov_policy
    pub last_freq_update_time: u64,
    pub freq_update_delay_ns: u64,
    pub next_freq: u32,
    pub cached_raw_freq: u32,
    pub limits_changed: bool,
    pub need_freq_update: bool,
}

/// What one update decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// `cpufreq_driver_adjust_perf(cpu, min, target, capacity)`.
    Perf {
        min: u32,
        target: u32,
        capacity: u32,
    },
    /// `cpufreq_driver_fast_switch(policy, khz)`.
    Freq(u32),
}

/// `map_util_perf`: 25 % headroom.
#[inline]
pub fn map_util_perf(util: u32) -> u32 {
    util + (util >> 2)
}

/// `map_util_freq`: `freq * util / cap`.
#[inline]
pub fn map_util_freq(util: u32, freq: u32, cap: u32) -> u32 {
    if cap == 0 {
        return freq;
    }
    (freq as u64 * util as u64 / cap as u64) as u32
}

/// `sugov_effective_cpu_perf`: headroom on the actual utilization, no more
/// than the maximum the CPU may be asked for, no less than the minimum.
pub fn effective_cpu_perf(actual: u32, min: u32, max: u32) -> u32 {
    let actual = map_util_perf(actual);
    let max = if actual < max { actual } else { max };
    min.max(max)
}

/// `effective_cpu_util` with no RT, deadline, IRQ or uclamp: `(util, min,
/// max)`.
pub fn effective_cpu_util(util_cfs: u32, scale: u32) -> (u32, u32, u32) {
    (util_cfs.min(scale), 0, scale)
}

/// `get_capacity_ref_freq`: what full utilization means in kHz. With an
/// invariant signal the maximum; without, the current frequency plus 25 %,
/// so a CPU busy at its current clock is moved up before it saturates.
pub fn capacity_ref_freq(l: &SugovLimits, invariant: bool) -> u32 {
    if invariant {
        l.cpuinfo_max_khz
    } else {
        l.cur_khz + (l.cur_khz >> 2)
    }
}

impl Sugov {
    /// `sugov_start`'s reset, with the rate limit in ns.
    pub fn new(rate_limit_us: u32) -> Self {
        Sugov {
            freq_update_delay_ns: rate_limit_us as u64 * 1000,
            need_freq_update: true,
            ..Default::default()
        }
    }

    /// `sugov_should_update_freq`.
    pub fn should_update_freq(&mut self, time: u64) -> bool {
        if self.limits_changed {
            self.limits_changed = false;
            // `CPUFREQ_NEED_UPDATE_LIMITS`: every passive driver here has it.
            self.need_freq_update = true;
            return true;
        }
        time.wrapping_sub(self.last_freq_update_time) as i64 >= self.freq_update_delay_ns as i64
    }

    /// `sugov_update_next_freq`.
    pub fn update_next_freq(&mut self, time: u64, next_freq: u32) -> bool {
        if self.need_freq_update {
            self.need_freq_update = false;
        } else if self.next_freq == next_freq {
            return false;
        }
        self.next_freq = next_freq;
        self.last_freq_update_time = time;
        true
    }

    /// `sugov_iowait_reset`.
    fn iowait_reset(&mut self, time: u64, set_iowait_boost: bool) -> bool {
        let delta_ns = time.wrapping_sub(self.last_update) as i64;
        if delta_ns <= TICK_NSEC as i64 {
            return false;
        }
        self.iowait_boost = if set_iowait_boost {
            IOWAIT_BOOST_MIN
        } else {
            0
        };
        self.iowait_boost_pending = set_iowait_boost;
        true
    }

    /// `sugov_iowait_boost`: double the boost at each wake from I/O, from an
    /// eighth up to the whole capacity.
    pub fn iowait_boost(&mut self, time: u64, flags: u32) {
        let set_iowait_boost = flags & SCHED_CPUFREQ_IOWAIT != 0;
        if self.iowait_boost != 0 && self.iowait_reset(time, set_iowait_boost) {
            return;
        }
        if !set_iowait_boost {
            return;
        }
        if self.iowait_boost_pending {
            return;
        }
        self.iowait_boost_pending = true;
        if self.iowait_boost != 0 {
            self.iowait_boost = (self.iowait_boost << 1).min(SCHED_CAPACITY_SCALE);
            return;
        }
        self.iowait_boost = IOWAIT_BOOST_MIN;
    }

    /// `sugov_iowait_apply`: the boost to use now, halved at each update
    /// with no new wake from I/O.
    pub fn iowait_apply(&mut self, time: u64, max_cap: u32) -> u32 {
        if self.iowait_boost == 0 {
            return 0;
        }
        if self.iowait_reset(time, false) {
            return 0;
        }
        if !self.iowait_boost_pending {
            self.iowait_boost >>= 1;
            if self.iowait_boost < IOWAIT_BOOST_MIN {
                self.iowait_boost = 0;
                return 0;
            }
        }
        self.iowait_boost_pending = false;
        (self.iowait_boost * max_cap) >> SCHED_CAPACITY_SHIFT
    }

    /// `sugov_get_util`.
    pub fn get_util(&mut self, util_cfs: u32, max_cap: u32, boost: u32) {
        let (util, min, max) = effective_cpu_util(util_cfs, max_cap);
        let util = util.max(boost);
        self.bw_min = min;
        self.util = effective_cpu_perf(util, min, max);
    }

    /// `sugov_hold_freq`: true when the CPU has not been idle since the last
    /// time this was asked, and a lower target would be premature.
    pub fn hold_freq(&mut self, idle_calls: u64) -> bool {
        let ret = idle_calls == self.saved_idle_calls;
        self.saved_idle_calls = idle_calls;
        ret
    }

    /// `sugov_update_single_common`: false when the rate limit says wait.
    pub fn update_common(&mut self, time: u64, max_cap: u32, flags: u32, util_cfs: u32) -> bool {
        self.iowait_boost(time, flags);
        self.last_update = time;
        if !self.should_update_freq(time) {
            return false;
        }
        let boost = self.iowait_apply(time, max_cap);
        self.get_util(util_cfs, max_cap, boost);
        true
    }

    /// `get_next_freq` + `cpufreq_driver_resolve_freq` (clamped to the
    /// policy's limits; there is no table to round to).
    pub fn get_next_freq(
        &mut self,
        util: u32,
        max_cap: u32,
        l: &SugovLimits,
        invariant: bool,
    ) -> u32 {
        let freq = map_util_freq(util, capacity_ref_freq(l, invariant), max_cap);
        if freq == self.cached_raw_freq && !self.need_freq_update {
            return self.next_freq;
        }
        self.cached_raw_freq = freq;
        let lo = l.min_khz.min(l.max_khz);
        freq.clamp(lo, l.max_khz)
    }

    /// `sugov_update_single_perf`: the decision for a driver with
    /// `adjust_perf` and an invariant signal, or `None` (rate limit).
    pub fn update_single_perf(
        &mut self,
        time: u64,
        flags: u32,
        util_cfs: u32,
        max_cap: u32,
        idle_calls: u64,
    ) -> Option<Request> {
        let prev_util = self.util;
        if !self.update_common(time, max_cap, flags, util_cfs) {
            return None;
        }
        if self.hold_freq(idle_calls) && self.util < prev_util {
            self.util = prev_util;
        }
        self.last_freq_update_time = time;
        Some(Request::Perf {
            min: self.bw_min,
            target: self.util,
            capacity: max_cap,
        })
    }

    /// `sugov_update_single_freq`: the decision as a frequency, or `None`
    /// (rate limit, or nothing to change).
    #[allow(clippy::too_many_arguments)]
    pub fn update_single_freq(
        &mut self,
        time: u64,
        flags: u32,
        util_cfs: u32,
        max_cap: u32,
        idle_calls: u64,
        l: &SugovLimits,
        invariant: bool,
    ) -> Option<Request> {
        let cached_freq = self.cached_raw_freq;
        if !self.update_common(time, max_cap, flags, util_cfs) {
            return None;
        }
        let mut next_f = self.get_next_freq(self.util, max_cap, l, invariant);
        if self.hold_freq(idle_calls) && next_f < self.next_freq && !self.need_freq_update {
            next_f = self.next_freq;
            self.cached_raw_freq = cached_freq;
        }
        if !self.update_next_freq(time, next_f) {
            return None;
        }
        Some(Request::Freq(next_f))
    }
}

// ── per-CPU governor instances ───────────────────────────────────────────────

static DRIVER: spin::Once<&'static dyn SchedutilDriver> = spin::Once::new();
/// `cpufreq_update_util_data`: whether `cpu`'s hook is installed.
static ACTIVE: [AtomicBool; MAX_CORE_NUM] = [const { AtomicBool::new(false) }; MAX_CORE_NUM];
static STATE: [lock::Mutex<Sugov>; MAX_CORE_NUM] = [const {
    lock::Mutex::new(Sugov {
        last_update: 0,
        iowait_boost: 0,
        iowait_boost_pending: false,
        util: 0,
        bw_min: 0,
        saved_idle_calls: 0,
        last_freq_update_time: 0,
        freq_update_delay_ns: 0,
        next_freq: 0,
        cached_raw_freq: 0,
        limits_changed: false,
        need_freq_update: false,
    })
}; MAX_CORE_NUM];
/// `/sys/devices/system/cpu/cpufreq/schedutil/rate_limit_us`, 0 until the
/// first policy starts (then the driver's transition delay).
static RATE_LIMIT_US: AtomicU32 = AtomicU32::new(0);
/// Whether `rate_limit_us` was written (then it stays what was written).
static RATE_LIMIT_SET: AtomicBool = AtomicBool::new(false);

/// `sugov_start` on `cpu`'s policy: reset the state and install the hook.
pub fn start(cpu: usize, driver: &'static dyn SchedutilDriver) {
    if cpu >= MAX_CORE_NUM {
        return;
    }
    let drv = *DRIVER.call_once(|| driver);
    if !RATE_LIMIT_SET.load(Relaxed) {
        RATE_LIMIT_US.store(drv.transition_delay_us(cpu), Relaxed);
    }
    *STATE[cpu].lock() = Sugov::new(RATE_LIMIT_US.load(Relaxed));
    ACTIVE[cpu].store(true, Release);
}

/// `sugov_stop`: remove the hook.
pub fn stop(cpu: usize) {
    if cpu < MAX_CORE_NUM {
        ACTIVE[cpu].store(false, Release);
    }
}

/// `sugov_limits`: the policy's limits changed; the next update applies
/// them whatever the rate limit.
pub fn limits_changed(cpu: usize) {
    if cpu < MAX_CORE_NUM && ACTIVE[cpu].load(Acquire) {
        STATE[cpu].lock().limits_changed = true;
    }
}

/// Whether `cpu` runs under schedutil.
pub fn active(cpu: usize) -> bool {
    cpu < MAX_CORE_NUM && ACTIVE[cpu].load(Acquire)
}

/// `rate_limit_us`.
pub fn rate_limit_us() -> u32 {
    RATE_LIMIT_US.load(Relaxed)
}

/// `rate_limit_us_store`: every policy under the governor takes it.
pub fn set_rate_limit_us(us: u32) {
    RATE_LIMIT_SET.store(true, Relaxed);
    RATE_LIMIT_US.store(us, Relaxed);
    for cpu in 0..MAX_CORE_NUM {
        if ACTIVE[cpu].load(Acquire) {
            STATE[cpu].lock().freq_update_delay_ns = us as u64 * 1000;
        }
    }
}

/// A copy of `cpu`'s governor state, for readers.
pub fn snapshot(cpu: usize) -> Option<Sugov> {
    active(cpu).then(|| *STATE[cpu].lock())
}

/// The hook `cpufreq_update_util` calls on `cpu` (always the CPU itself).
pub fn update_util(cpu: usize, now: u64, flags: u32) {
    if cpu >= MAX_CORE_NUM || !ACTIVE[cpu].load(Acquire) {
        return;
    }
    let Some(drv) = DRIVER.get().copied() else {
        return;
    };
    let max_cap = pelt::cpu_scale(cpu);
    let util_cfs = pelt::cpu_util_cfs_boost(cpu);
    let idle_calls = pelt::idle_calls(cpu);
    let invariant = pelt::freq_invariant();
    let mut s = STATE[cpu].lock();
    if invariant {
        // `sugov_update_single_perf`, falling back to the frequency path
        // for a driver without `adjust_perf`.
        let before = *s;
        if let Some(Request::Perf {
            min,
            target,
            capacity,
        }) = s.update_single_perf(now, flags, util_cfs, max_cap, idle_calls)
        {
            if drv.adjust_perf(cpu, min, target, capacity) {
                return;
            }
        } else {
            return;
        }
        *s = before;
    }
    let Some(l) = drv.limits(cpu) else {
        return;
    };
    if let Some(Request::Freq(khz)) =
        s.update_single_freq(now, flags, util_cfs, max_cap, idle_calls, &l, invariant)
    {
        drv.fast_switch(cpu, khz);
    }
}

#[cfg(test)]
#[path = "schedutil_tests.rs"]
mod tests;
