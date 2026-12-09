//! x86_64 side of the `cpufreq` model ([`crate::common::cpufreq`]): one
//! policy per logical CPU, held in atomics so the timer tick can read it
//! without a lock, and the request MSR written from that policy -- the way
//! Linux's `intel_pstate` (HWP) and `amd-pstate-epp` (CPPC) drive the
//! hardware in active mode.
//!
//! The request MSR is per logical CPU and can only be written by that CPU.
//! Linux sends an IPI (`wrmsrl_on_cpu`); here a write from another CPU marks
//! the policy dirty and kicks the target, which applies it from its next
//! timer tick or the moment it leaves its halt, whichever comes first.
//!
//! The current frequency is Linux's `arch_scale_freq_tick` /
//! `arch_freq_get_on_cpu`: every timer tick each CPU reads its own APERF and
//! MPERF, and the frequency of the last tick is
//! `tsc_khz * dAPERF / dMPERF`.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

use x86_64::registers::model_specific::Msr;

use crate::common::cpu_power::{self, PerfCaps};
use crate::common::cpufreq::{self, Governor, PerfScale, Policy, SetError, Setting};

const MAX_CPUS: usize = 256;

/// IA32_HWP_REQUEST / MSR_AMD_CPPC_REQUEST.
const IA32_HWP_REQUEST: u32 = 0x774;
const MSR_AMD_CPPC_REQUEST: u32 = 0xC001_02B2;
/// IA32_MPERF / IA32_APERF.
const IA32_MPERF: u32 = 0xE7;
const IA32_APERF: u32 = 0xE8;

/// Which driver this boot runs: 0 none, 1 `intel_pstate`, 2 `amd-pstate-epp`.
static DRIVER: AtomicU8 = AtomicU8::new(0);
/// CPUID.06H:ECX[0] on bare metal: APERF/MPERF can be read.
static HAS_APERFMPERF: AtomicBool = AtomicBool::new(false);

static VALID: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// highest | base << 8 | lowest << 16.
static CAPS: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
static SCALE: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
/// bit 0 no_turbo, bit 1 has_epp.
static FLAGS: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(0) }; MAX_CPUS];
static MIN_KHZ: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
static MAX_KHZ: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
static GOV: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(1) }; MAX_CPUS];
static EPP: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(0) }; MAX_CPUS];
static EPP_DEFAULT: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(0) }; MAX_CPUS];
/// A write from another CPU is waiting for this CPU to put it in its MSR.
static DIRTY: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

/// Per-CPU tick sample (`struct aperfmperf` in Linux).
static LAST_APERF: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static LAST_MPERF: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static LAST_KHZ: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
static LAST_NS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Serializes writers (sysfs) so two writes to one policy do not interleave
/// their read-modify-write of the atomics. Never taken from a tick.
static WRITE_LOCK: spin::Mutex<()> = spin::Mutex::new(());

fn this_cpu() -> usize {
    lock::current_cpu_id() as usize
}

/// The kHz per performance unit `intel_pstate` would use on this CPU:
/// the hybrid P-core factor on a hybrid part's Core-type CPU, the 100 MHz
/// bus clock everywhere else.
pub(super) fn intel_scale() -> PerfScale {
    use core::arch::x86_64::__cpuid;
    let leaf1 = __cpuid(1).eax;
    let max_leaf = __cpuid(0).eax;
    let hybrid = max_leaf >= 7 && __cpuid(7).edx & (1 << 15) != 0;
    let core_type = if hybrid && max_leaf >= 0x1a {
        __cpuid(0x1a).eax >> 24
    } else {
        0
    };
    let family = cpu_power::cpu_family(leaf1);
    let model = ((leaf1 >> 4) & 0xf) | (((leaf1 >> 16) & 0xf) << 4);
    PerfScale {
        khz_per_unit: if core_type == 0x40 {
            cpufreq::hybrid_pcore_scaling(family, model)
        } else {
            cpufreq::PERF_CTL_SCALING
        },
    }
}

/// `amd-pstate`'s linear map: nominal frequency over nominal performance.
/// The nominal frequency is the TSC's, which on AMD runs at P0, the
/// nominal point (the ACPI `_CPC` value `amd-pstate` reads says the same).
pub(super) fn amd_scale(nominal_perf: u8) -> PerfScale {
    let tsc_khz = (super::cpu::tsc_hz() / 1000) as u32;
    PerfScale {
        khz_per_unit: if nominal_perf == 0 {
            cpufreq::PERF_CTL_SCALING
        } else {
            tsc_khz / nominal_perf as u32
        },
    }
}

/// `cpufreq_online` for the calling CPU, from `power::init` once the
/// hardware interface is on: make its policy and write the request.
/// `amd` picks the request layout.
pub(super) fn online(
    amd: bool,
    caps: PerfCaps,
    scale: PerfScale,
    no_turbo: bool,
    firmware_epp: u8,
    has_epp: bool,
    epp_override: Option<u8>,
) {
    let cpu = this_cpu();
    if cpu >= MAX_CPUS {
        return;
    }
    let mut p = Policy::new(caps, scale, no_turbo, firmware_epp, has_epp);
    if let Some(e) = epp_override {
        p.epp = e;
    }
    store(cpu, &p);
    VALID[cpu].store(true, Ordering::Release);
    DRIVER.store(if amd { 2 } else { 1 }, Ordering::Release);
    if __cpuid_06_ecx() & 1 != 0 {
        HAS_APERFMPERF.store(true, Ordering::Release);
    }
    program(cpu);
}

fn __cpuid_06_ecx() -> u32 {
    core::arch::x86_64::__cpuid(6).ecx
}

fn store(cpu: usize, p: &Policy) {
    CAPS[cpu].store(
        p.caps.highest as u32 | (p.caps.base as u32) << 8 | (p.caps.lowest as u32) << 16,
        Ordering::Relaxed,
    );
    SCALE[cpu].store(p.scale.khz_per_unit, Ordering::Relaxed);
    FLAGS[cpu].store(p.no_turbo as u8 | (p.has_epp as u8) << 1, Ordering::Relaxed);
    MIN_KHZ[cpu].store(p.min_khz, Ordering::Relaxed);
    MAX_KHZ[cpu].store(p.max_khz, Ordering::Relaxed);
    GOV[cpu].store(p.governor.as_u8(), Ordering::Relaxed);
    EPP[cpu].store(p.epp, Ordering::Relaxed);
    EPP_DEFAULT[cpu].store(p.epp_default, Ordering::Relaxed);
}

/// The policy `cpu` runs under, or `None` without a driver for it.
pub(crate) fn policy(cpu: usize) -> Option<Policy> {
    if cpu >= MAX_CPUS || !VALID[cpu].load(Ordering::Acquire) {
        return None;
    }
    let caps = CAPS[cpu].load(Ordering::Relaxed);
    let flags = FLAGS[cpu].load(Ordering::Relaxed);
    Some(Policy {
        caps: PerfCaps {
            highest: caps as u8,
            base: (caps >> 8) as u8,
            lowest: (caps >> 16) as u8,
        },
        scale: PerfScale {
            khz_per_unit: SCALE[cpu].load(Ordering::Relaxed),
        },
        no_turbo: flags & 1 != 0,
        min_khz: MIN_KHZ[cpu].load(Ordering::Relaxed),
        max_khz: MAX_KHZ[cpu].load(Ordering::Relaxed),
        governor: Governor::from_u8(GOV[cpu].load(Ordering::Relaxed)),
        epp: EPP[cpu].load(Ordering::Relaxed),
        epp_default: EPP_DEFAULT[cpu].load(Ordering::Relaxed),
        has_epp: flags & 2 != 0,
    })
}

/// `scaling_driver`.
pub(crate) fn driver_name() -> Option<&'static str> {
    match DRIVER.load(Ordering::Acquire) {
        1 => Some("intel_pstate"),
        2 => Some("amd-pstate-epp"),
        _ => None,
    }
}

/// One write to `cpu`'s policy, from sysfs.
pub(crate) fn update(cpu: usize, s: Setting) -> Result<(), SetError> {
    let _guard = WRITE_LOCK.lock();
    let mut p = policy(cpu).ok_or(SetError::NotSupported)?;
    p.apply(s)?;
    store(cpu, &p);
    DIRTY[cpu].store(true, Ordering::Release);
    if cpu == this_cpu() {
        apply_pending();
    } else {
        crate::hal_fn::interrupt::send_wake_ipi(cpu);
    }
    Ok(())
}

/// Put a pending write of this CPU's policy into its MSR. One atomic load
/// when there is none; called from the tick and on the way out of a halt.
pub(crate) fn apply_pending() {
    let cpu = this_cpu();
    if cpu < MAX_CPUS
        && DIRTY[cpu].load(Ordering::Acquire)
        && DIRTY[cpu].swap(false, Ordering::AcqRel)
    {
        program(cpu);
    }
}

/// Write `cpu`'s request MSR from its policy and the thermal governor's
/// ceiling. Must run on `cpu`.
pub(super) fn program(cpu: usize) {
    let Some(p) = policy(cpu) else { return };
    let (min, max) = p.request_bounds(super::power::thermal_ceiling(cpu));
    let epp = p.request_epp() as u64;
    // SAFETY: the driver is live on this CPU (VALID), so its MSR exists.
    unsafe {
        match DRIVER.load(Ordering::Acquire) {
            1 => Msr::new(IA32_HWP_REQUEST).write(cpu_power::hwp_request(min, max, epp)),
            2 => Msr::new(MSR_AMD_CPPC_REQUEST).write(cpu_power::cppc_request(min, max, epp)),
            _ => {}
        }
    }
}

/// `arch_scale_freq_tick` plus pending policy writes: from every timer tick.
pub(crate) fn tick() {
    apply_pending();
    if !HAS_APERFMPERF.load(Ordering::Acquire) {
        return;
    }
    let cpu = this_cpu();
    if cpu >= MAX_CPUS {
        return;
    }
    // SAFETY: CPUID.06H:ECX[0] said the counters exist.
    let (aperf, mperf) = unsafe { (Msr::new(IA32_APERF).read(), Msr::new(IA32_MPERF).read()) };
    let pa = LAST_APERF[cpu].swap(aperf, Ordering::Relaxed);
    let pm = LAST_MPERF[cpu].swap(mperf, Ordering::Relaxed);
    if pm == 0 {
        return;
    }
    let tsc_khz = super::cpu::tsc_hz() / 1000;
    if let Some(khz) =
        cpufreq::aperfmperf_khz(tsc_khz, aperf.wrapping_sub(pa), mperf.wrapping_sub(pm))
    {
        LAST_KHZ[cpu].store(khz, Ordering::Relaxed);
        LAST_NS[cpu].store(
            crate::hal_fn::timer::timer_now().as_nanos() as u64,
            Ordering::Release,
        );
    }
}

/// `arch_freq_get_on_cpu`: the frequency of `cpu`'s last tick while it is
/// fresh (under 20 ms old). An idle CPU has no fresh tick; Linux then falls
/// back to the driver's idea of the current frequency, and the closest thing
/// this driver has is the last one measured, so that is what is returned --
/// or `None` before any.
pub(crate) fn cur_khz(cpu: usize) -> Option<u32> {
    if cpu >= MAX_CPUS || !HAS_APERFMPERF.load(Ordering::Acquire) {
        return None;
    }
    if LAST_NS[cpu].load(Ordering::Acquire) == 0 {
        return None;
    }
    Some(LAST_KHZ[cpu].load(Ordering::Relaxed))
}
