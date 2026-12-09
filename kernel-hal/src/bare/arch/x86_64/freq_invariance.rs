//! Frequency invariance for the scheduler on x86: Linux's
//! `arch/x86/kernel/cpu/aperfmperf.c` (`init_freq_invariance`,
//! `intel_set_max_freq_ratio`, `amd_set_max_freq_ratio`, `scale_freq_tick`).
//!
//! Each tick, the clock the CPU ran at over that tick (APERF/MPERF, measured
//! by [`super::cpufreq::tick`]) over the clock it can sustain at its top,
//! times 1024, is the `freq_scale` PELT scales running time by. The top is
//! not the single-core turbo, which is rarely what a busy machine gets, but
//! what Linux takes: the four-core turbo ratio over the base ratio on Intel,
//! the midpoint between the boost and nominal performance on AMD. With turbo
//! off it is the base. A CPU without the counters, or a VM, has no frequency
//! invariance, and the scale stays 1024, as on Linux.
//!
//! Not here: the server parts whose turbo limits are per core-count group
//! (`skx_set_max_freq_ratio`), Atom (`slv`/`knl`), and the per-core-type
//! capacity of hybrid parts (`arch_enable_hybrid_capacity_scale`, 6.12):
//! those take the generic four-core ratio here.

use x86_64::registers::model_specific::Msr;

use crate::common::freq_invariance::{amd_ratio, freq_scale, intel_ratios, turbo_ratio};
use crate::common::pelt::{self, SCHED_CAPACITY_SCALE};

const MSR_PLATFORM_INFO: u32 = 0xCE;
const MSR_TURBO_RATIO_LIMIT: u32 = 0x1AD;
const MSR_AMD_CPPC_CAP1: u32 = 0xC001_02B0;

/// `arch_max_freq_ratio`: the top over the base, times 1024; `None` when
/// the scale is not invariant on this machine.
static MAX_FREQ_RATIO: spin::Once<Option<u64>> = spin::Once::new();

fn init() -> Option<u64> {
    let driver = super::cpufreq::driver_name()?;
    let cpu = lock::current_cpu_id() as usize;
    let no_turbo = super::cpufreq::policy(cpu).is_some_and(|p| p.no_turbo);
    let ratio = if driver.starts_with("intel") {
        // SAFETY: every part `intel_pstate` drives (HWP, Skylake on) has
        // both registers.
        let (pi, trl) = unsafe {
            (
                Msr::new(MSR_PLATFORM_INFO).read(),
                Msr::new(MSR_TURBO_RATIO_LIMIT).read(),
            )
        };
        let (base, turbo) = intel_ratios(pi, trl);
        turbo_ratio(base, turbo)?
    } else {
        // SAFETY: `amd-pstate` runs only where the CPPC MSRs are.
        let cap1 = unsafe { Msr::new(MSR_AMD_CPPC_CAP1).read() };
        amd_ratio((cap1 >> 24) & 0xff, (cap1 >> 16) & 0xff)?
    };
    let ratio = if no_turbo {
        SCHED_CAPACITY_SCALE as u64
    } else {
        ratio
    };
    info!(
        "sched: estimated ratio of average max frequency by base frequency (times 1024): {}",
        ratio
    );
    pelt::set_freq_invariant(true);
    Some(ratio)
}

/// From every tick, after [`super::cpufreq::tick`]: set this CPU's
/// `freq_scale` from the clock of the tick that ended.
pub(crate) fn tick() {
    let cpu = lock::current_cpu_id() as usize;
    let Some(cur) = super::cpufreq::cur_khz(cpu) else {
        return;
    };
    let Some(ratio) = *MAX_FREQ_RATIO.call_once(init) else {
        return;
    };
    if !pelt::freq_invariant() {
        return;
    }
    let tsc_khz = super::cpu::tsc_hz() / 1000;
    match freq_scale(cur as u64, tsc_khz, ratio) {
        Some(s) => pelt::set_freq_scale(cpu, s),
        None => {
            warn!("sched: frequency invariance went wobbly, disabling");
            pelt::set_freq_invariant(false);
        }
    }
}
