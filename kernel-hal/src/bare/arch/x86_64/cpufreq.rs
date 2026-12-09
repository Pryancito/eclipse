//! x86_64 side of the `cpufreq` model ([`crate::common::cpufreq`]): the
//! drivers Linux has on this architecture, with one policy per logical CPU.
//!
//! * `intel_pstate`: HWP (`IA32_HWP_REQUEST`) or, on the parts before HWP
//!   that Linux drives with `core_funcs`, the `IA32_PERF_CTL` ratio chosen
//!   by Linux's own `powersave` algorithm every 10 ms. `status` switches it
//!   to passive mode (`intel_cpufreq`) and, without HWP, off.
//! * `amd-pstate-epp` / `amd-pstate`: CPPC (`MSR_AMD_CPPC_REQUEST`), active,
//!   passive or guided, or disabled.
//! * `acpi-cpufreq`: the `_PSS` table read from the firmware's AML, through
//!   `IA32_PERF_CTL` (Intel EIST) or `MSR_AMD_PERF_CTL`, on a CPU none of
//!   the above takes (or with `intel_pstate=disable` / `amd_pstate=disable`
//!   on the command line).
//!
//! The kernel command line takes Linux's switches: `intel_pstate=passive`,
//! `=active`, `=disable`, `=no_hwp`, `=hwp_only`, and
//! `amd_pstate=active|passive|guided|disable`.
//!
//! The request MSRs are per logical CPU and can only be written by that CPU.
//! Linux sends an IPI (`wrmsrl_on_cpu`); here a write from another CPU marks
//! the policy dirty and kicks the target, which applies it from its next
//! timer tick or the moment it leaves its halt, whichever comes first. A
//! policy lives under a per-CPU spin lock that the tick only ever
//! `try_lock`s: a busy lock leaves the write dirty for the next tick.
//!
//! The current frequency is Linux's `arch_scale_freq_tick` /
//! `arch_freq_get_on_cpu`: every timer tick each CPU reads its own APERF and
//! MPERF, and the frequency of the last tick is
//! `tsc_khz * dAPERF / dMPERF`.

use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering};

use x86_64::registers::model_specific::Msr;

use crate::common::cpu_power::{self, PerfCaps};
use crate::common::cpufreq::{
    self, Driver, Family, Global, GlobalEffect, GlobalSetting, Governor, HwpBoost, PState,
    PerfScale, Policy, Pstates, Request, Sample, SetError, Setting, Status,
};
use crate::common::schedutil::{self, SchedutilDriver, SugovLimits};

const MAX_CPUS: usize = 256;

/// IA32_HWP_REQUEST / MSR_AMD_CPPC_REQUEST.
const IA32_HWP_REQUEST: u32 = 0x774;
const MSR_AMD_CPPC_REQUEST: u32 = 0xC001_02B2;
/// IA32_MPERF / IA32_APERF.
const IA32_MPERF: u32 = 0xE7;
const IA32_APERF: u32 = 0xE8;
/// IA32_PERF_CTL: the ratio request of the parts before HWP.
const IA32_PERF_CTL: u32 = 0x199;
/// IA32_MISC_ENABLE: bit 38 turns turbo (IDA) off.
const IA32_MISC_ENABLE: u32 = 0x1A0;
const MISC_ENABLE_TURBO_DISABLE: u64 = 1 << 38;
/// MSR_AMD_PERF_CTL: the P-state number `acpi-cpufreq` writes on AMD.
const MSR_AMD_PERF_CTL: u32 = 0xC001_0062;
/// MSR_K7_HWCR: bit 25 turns Core Performance Boost off.
const MSR_K7_HWCR: u32 = 0xC001_0015;
const HWCR_CPB_DIS: u64 = 1 << 25;

/// `TICK_NSEC` at this kernel's 250 Hz.
const TICK_NS: u64 = 4_000_000;

// ── machine-wide state ───────────────────────────────────────────────────────

/// What `intel_pstate/`, `amd_pstate/` and `cpufreq/boost` show; `None`
/// before the first CPU comes up, and on a machine no driver takes.
static GLOBAL: spin::Mutex<Option<Global>> = spin::Mutex::new(None);

/// Mirrors of what the tick needs from [`GLOBAL`], so it never takes a lock.
/// `DRIVER`: 0 none, else [`Driver::as_u8`].
static DRIVER: AtomicU8 = AtomicU8::new(0);
/// `intel_pstate` runs HWP (else `IA32_PERF_CTL`).
static INTEL_HWP: AtomicBool = AtomicBool::new(false);
static NO_TURBO: AtomicBool = AtomicBool::new(false);
static TURBO_DISABLED: AtomicBool = AtomicBool::new(false);
static MAX_PCT: AtomicU8 = AtomicU8::new(100);
static MIN_PCT: AtomicU8 = AtomicU8::new(0);
static HWP_BOOST: AtomicBool = AtomicBool::new(false);
static GUIDED: AtomicBool = AtomicBool::new(false);
/// `acpi-cpufreq` switches boost through the MSR (Intel IDA / AMD CPB).
static BOOST_MSR: AtomicBool = AtomicBool::new(false);
/// CPUID.06H:ECX[0] on bare metal: APERF/MPERF can be read.
static HAS_APERFMPERF: AtomicBool = AtomicBool::new(false);

/// The `_PSS` table `acpi-cpufreq` runs from, read once.
static PSS: spin::Once<&'static [PState]> = spin::Once::new();

/// Serializes writers (sysfs, status switches). Never taken from a tick.
static WRITE_LOCK: spin::Mutex<()> = spin::Mutex::new(());

// ── per-CPU state ────────────────────────────────────────────────────────────

/// What a CPU's hardware said at bring-up: a policy is made again from this
/// whenever the driver changes.
#[derive(Clone, Copy, Debug)]
struct Hw {
    caps: PerfCaps,
    scale: PerfScale,
    /// AMD lowest non-linear perf.
    nonlinear: u8,
    firmware_epp: u8,
    has_epp: bool,
    /// `IA32_PERF_CTL` ratios (`intel_pstate` without HWP).
    pstates: Pstates,
}

struct Slot {
    hw: Option<Hw>,
    policy: Option<Policy>,
}

static SLOTS: [spin::Mutex<Slot>; MAX_CPUS] = [const {
    spin::Mutex::new(Slot {
        hw: None,
        policy: None,
    })
}; MAX_CPUS];

/// A write from another CPU is waiting for this CPU to put it in its MSR.
static DIRTY: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// schedutil's fast-switch target in kHz (0: none, the governor's own).
static FAST_KHZ: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
/// The request word last written (HWP / CPPC), for `hwp_dynamic_boost`.
static REQ_CACHED: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// The guaranteed unit, for `hwp_dynamic_boost`.
static GUARANTEED: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(0) }; MAX_CPUS];
/// `hwp_dynamic_boost` state (`HwpBoost`), touched only by its own CPU.
static BOOST_MIN: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(0) }; MAX_CPUS];
static BOOST_LAST: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static BOOST_LAST_IO: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// `intel_pstate` without HWP: the ratio last written, the limits it is
/// held in, the governor, and the sample state.
static CUR_PSTATE: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(0) }; MAX_CPUS];
static LIM_MIN: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(0) }; MAX_CPUS];
static LIM_MAX: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(0) }; MAX_CPUS];
static PSTATES: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
static SAMPLING: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
static S_APERF: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static S_MPERF: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static S_TSC: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static S_TIME: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static IOWAIT_BOOST: [AtomicI64; MAX_CPUS] = [const { AtomicI64::new(0) }; MAX_CPUS];
static LAST_UTIL: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// `acpi-cpufreq`: the boost state last put in the MSR (0 unknown, 1 on,
/// 2 off) and the frequency last asked for.
static BOOST_APPLIED: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(0) }; MAX_CPUS];
static TABLE_KHZ: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];

/// Per-CPU tick sample (`struct aperfmperf` in Linux).
static LAST_APERF: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static LAST_MPERF: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static LAST_KHZ: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
static LAST_NS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

fn this_cpu() -> usize {
    lock::current_cpu_id() as usize
}

fn now_ns() -> u64 {
    crate::hal_fn::timer::timer_now().as_nanos() as u64
}

fn rdtsc() -> u64 {
    // SAFETY: RDTSC exists on every x86_64 CPU.
    unsafe { core::arch::x86_64::_rdtsc() }
}

// ── the command line ─────────────────────────────────────────────────────────

/// Linux's `intel_pstate=` and `amd_pstate=` switches.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Switches {
    pub intel_disable: bool,
    pub intel_passive: bool,
    pub no_hwp: bool,
    pub hwp_only: bool,
    pub amd: Option<Status>,
}

pub(super) fn switches() -> Switches {
    static S: spin::Once<Switches> = spin::Once::new();
    *S.call_once(|| {
        let c = super::cmdline();
        let mut s = Switches::default();
        for (k, v) in crate::cmdline::pairs(&c) {
            match k {
                "intel_pstate" => {
                    for w in v.split(',') {
                        match w {
                            "disable" => s.intel_disable = true,
                            "passive" => s.intel_passive = true,
                            "active" => s.intel_passive = false,
                            "no_hwp" => s.no_hwp = true,
                            "hwp_only" => s.hwp_only = true,
                            _ => {}
                        }
                    }
                }
                "amd_pstate" => {
                    s.amd = match v {
                        "disable" => Some(Status::Off),
                        "passive" => Some(Status::Passive),
                        "guided" => Some(Status::Guided),
                        "active" => Some(Status::Active),
                        _ => s.amd,
                    }
                }
                _ => {}
            }
        }
        s
    })
}

// ── scales ───────────────────────────────────────────────────────────────────

/// The kHz per performance unit `intel_pstate` would use on this CPU:
/// the hybrid P-core factor on a hybrid part's Core-type CPU, the 100 MHz
/// bus clock everywhere else.
pub(super) fn intel_scale() -> PerfScale {
    use core::arch::x86_64::__cpuid;
    let leaf1 = __cpuid(1).eax;
    let hybrid = is_hybrid();
    let core_type = if hybrid && __cpuid(0).eax >= 0x1a {
        __cpuid(0x1a).eax >> 24
    } else {
        0
    };
    let family = cpu_power::cpu_family(leaf1);
    let model = ((leaf1 >> 4) & 0xf) | (((leaf1 >> 16) & 0xf) << 4);
    PerfScale::per_unit(if core_type == 0x40 {
        cpufreq::hybrid_pcore_scaling(family, model)
    } else {
        cpufreq::PERF_CTL_SCALING
    })
}

fn is_hybrid() -> bool {
    use core::arch::x86_64::__cpuid;
    __cpuid(0).eax >= 7 && __cpuid(7).edx & (1 << 15) != 0
}

/// `amd-pstate`'s linear map: nominal frequency over nominal performance.
/// The nominal frequency is the TSC's, which on AMD runs at P0, the
/// nominal point (the ACPI `_CPC` value `amd-pstate` reads says the same).
pub(super) fn amd_scale(nominal_perf: u8) -> PerfScale {
    let tsc_khz = (super::cpu::tsc_hz() / 1000) as u32;
    if nominal_perf == 0 {
        PerfScale::per_unit(cpufreq::PERF_CTL_SCALING)
    } else {
        PerfScale::nominal(tsc_khz, nominal_perf)
    }
}

/// `MSR_PLATFORM_INFO`[47:40] (maximum efficiency ratio, `min_pstate`) and
/// [15:8] (maximum non-turbo ratio, `max_pstate_physical`).
///
/// SAFETY: Intel family 6 only.
pub(super) unsafe fn platform_info() -> (u8, u8) {
    let v = Msr::new(0xCE).read();
    (((v >> 40) & 0xff) as u8, ((v >> 8) & 0xff) as u8)
}

/// The `IA32_PERF_CTL` ratios of an Intel part without HWP (`core_funcs`):
/// min and max from `MSR_PLATFORM_INFO`, turbo from
/// `MSR_TURBO_RATIO_LIMIT`[7:0] (never below max).
///
/// SAFETY: Intel family 6 core models only.
pub(super) unsafe fn intel_pstates() -> Pstates {
    let (min, max) = platform_info();
    let turbo = (Msr::new(0x1AD).read() & 0xff) as u8;
    Pstates {
        min,
        max,
        turbo: turbo.max(max),
        max_physical: max,
    }
}

fn pack_pstates(p: Pstates) -> u32 {
    p.min as u32 | (p.max as u32) << 8 | (p.turbo as u32) << 16 | (p.max_physical as u32) << 24
}

fn unpack_pstates(v: u32) -> Pstates {
    Pstates {
        min: v as u8,
        max: (v >> 8) as u8,
        turbo: (v >> 16) as u8,
        max_physical: (v >> 24) as u8,
    }
}

// ── bring-up ─────────────────────────────────────────────────────────────────

/// How the calling CPU's frequency is driven, as `power::init` found it.
pub(super) enum Online {
    /// HWP is on.
    IntelHwp {
        caps: PerfCaps,
        /// `MSR_PLATFORM_INFO`'s maximum efficiency ratio (`min_pstate`).
        min_ratio: u8,
        firmware_epp: u8,
        has_epp: bool,
        /// Turbo off for the boot: firmware's `MSR_MISC_ENABLE[38]`, or this
        /// kernel's `noturbo` (which also caps the thermal governor's
        /// ceiling), so `no_turbo` cannot be written back to 0.
        turbo_disabled: bool,
    },
    /// `intel_pstate` with `IA32_PERF_CTL`.
    IntelPerfCtl {
        pstates: Pstates,
        turbo_disabled: bool,
    },
    /// CPPC is on.
    AmdCppc {
        caps: PerfCaps,
        nonlinear: u8,
        firmware_epp: u8,
        /// Boost can be switched.
        cpb: bool,
        /// Boost is off for the boot (`noturbo`, or firmware).
        no_boost: bool,
    },
    /// `acpi-cpufreq` over this `_PSS` table.
    Acpi {
        table: &'static [PState],
        boost_supported: bool,
        boost: bool,
    },
}

/// `cpufreq_online` for the calling CPU, from `power::init` once the
/// hardware interface is on: make its policy and write the request.
/// `epp_override` is `EPP=N`.
pub(super) fn online(how: Online, epp_override: Option<u8>) {
    let cpu = this_cpu();
    if cpu >= MAX_CPUS {
        return;
    }
    let sw = switches();
    let hw = match how {
        Online::IntelHwp {
            caps,
            min_ratio,
            firmware_epp,
            has_epp,
            ..
        } => {
            let scale = intel_scale();
            // `cpu->pstate.min_pstate` is `MSR_PLATFORM_INFO`'s, not HWP's
            // lowest: Linux never asks for less.
            let lowest = if min_ratio != 0 {
                scale
                    .khz_to_perf(min_ratio as u32 * cpufreq::PERF_CTL_SCALING)
                    .max(caps.lowest)
                    .min(caps.highest)
            } else {
                caps.lowest
            };
            Hw {
                caps: PerfCaps { lowest, ..caps },
                scale,
                nonlinear: 0,
                firmware_epp,
                has_epp,
                pstates: Pstates {
                    min: lowest,
                    max: caps.base,
                    turbo: caps.highest,
                    max_physical: caps.base,
                },
            }
        }
        Online::IntelPerfCtl { pstates, .. } => Hw {
            caps: PerfCaps {
                highest: pstates.turbo,
                base: pstates.max,
                lowest: pstates.min,
            },
            scale: PerfScale::per_unit(cpufreq::PERF_CTL_SCALING),
            nonlinear: 0,
            firmware_epp: 0,
            has_epp: false,
            pstates,
        },
        Online::AmdCppc {
            caps,
            nonlinear,
            firmware_epp,
            ..
        } => Hw {
            caps,
            scale: amd_scale(caps.base),
            nonlinear,
            firmware_epp,
            has_epp: true,
            pstates: Pstates {
                min: caps.lowest,
                max: caps.base,
                turbo: caps.highest,
                max_physical: caps.base,
            },
        },
        Online::Acpi { .. } => Hw {
            caps: PerfCaps {
                highest: 0,
                base: 0,
                lowest: 0,
            },
            scale: PerfScale::per_unit(cpufreq::PERF_CTL_SCALING),
            nonlinear: 0,
            firmware_epp: 0,
            has_epp: false,
            pstates: Pstates {
                min: 0,
                max: 0,
                turbo: 0,
                max_physical: 0,
            },
        },
    };

    let _w = WRITE_LOCK.lock();
    {
        let mut g = GLOBAL.lock();
        if g.is_none() {
            let mut n = match &how {
                Online::IntelHwp { turbo_disabled, .. } => {
                    let mut n = Global::new(Family::Intel);
                    n.hwp = true;
                    n.turbo_disabled = *turbo_disabled;
                    n.status = if sw.intel_passive {
                        Status::Passive
                    } else {
                        Status::Active
                    };
                    n
                }
                Online::IntelPerfCtl { turbo_disabled, .. } => {
                    let mut n = Global::new(Family::Intel);
                    n.turbo_disabled = *turbo_disabled;
                    n.status = if sw.intel_passive {
                        Status::Passive
                    } else {
                        Status::Active
                    };
                    n
                }
                Online::AmdCppc { cpb, no_boost, .. } => {
                    let mut n = Global::new(Family::Amd);
                    n.status = sw.amd.unwrap_or(Status::Active);
                    n.boost_supported = *cpb;
                    n.boost = !*no_boost;
                    n
                }
                Online::Acpi {
                    boost_supported,
                    boost,
                    table,
                } => {
                    let mut n = Global::new(Family::Acpi);
                    n.status = Status::Active;
                    n.boost_supported = *boost_supported;
                    n.boost = *boost;
                    BOOST_MSR.store(*boost_supported, Ordering::Relaxed);
                    PSS.call_once(|| table);
                    n
                }
            };
            if n.family == Family::Intel {
                n.no_turbo = n.turbo_disabled;
                n.hybrid = is_hybrid();
                n.min_pstate = hw.pstates.min;
                n.max_pstate = hw.pstates.max;
                n.turbo_pstate = hw.pstates.turbo;
                if n.hwp && n.min_pstate != 0 {
                    // In 100 MHz ratios, as `PLATFORM_INFO` gives them.
                    if let Online::IntelHwp { min_ratio, .. } = &how {
                        if *min_ratio != 0 {
                            n.min_pstate = *min_ratio;
                        }
                    }
                }
                INTEL_HWP.store(n.hwp, Ordering::Relaxed);
            }
            mirror(&n);
            *g = Some(n);
        }
    }
    GUARANTEED[cpu].store(hw.caps.base, Ordering::Relaxed);
    PSTATES[cpu].store(pack_pstates(hw.pstates), Ordering::Relaxed);
    if core::arch::x86_64::__cpuid(6).ecx & 1 != 0 {
        HAS_APERFMPERF.store(true, Ordering::Release);
    }
    let g = (*GLOBAL.lock()).expect("set above");
    let mut slot = SLOTS[cpu].lock();
    slot.hw = Some(hw);
    slot.policy = make_policy(&g, &hw, epp_override);
    drop(slot);
    program(cpu);
    sugov_sync(cpu);
}

/// Copy what the tick reads out of the global state.
fn mirror(g: &Global) {
    DRIVER.store(g.driver().map_or(0, Driver::as_u8), Ordering::Release);
    NO_TURBO.store(g.no_turbo, Ordering::Relaxed);
    TURBO_DISABLED.store(g.turbo_disabled, Ordering::Relaxed);
    MAX_PCT.store(g.max_pct, Ordering::Relaxed);
    MIN_PCT.store(g.min_pct, Ordering::Relaxed);
    HWP_BOOST.store(g.hwp_boost, Ordering::Relaxed);
    GUIDED.store(g.status == Status::Guided, Ordering::Relaxed);
}

/// A fresh policy for `hw` under the driver `g` runs, or `None` when it is
/// off (`cpufreq_online` after `cpufreq_register_driver`).
fn make_policy(g: &Global, hw: &Hw, epp_override: Option<u8>) -> Option<Policy> {
    let d = g.driver()?;
    let mut p = Policy::new(
        d,
        hw.caps,
        hw.scale,
        g.family == Family::Intel && g.no_turbo || d.is_amd() && !g.boost,
        hw.firmware_epp,
        hw.has_epp && (d.is_amd() || g.hwp),
    );
    p.boost = g.boost;
    if d.is_amd() {
        p.has_epp = d == Driver::AmdPstateEpp;
        p = p.with_amd_nonlinear(hw.nonlinear);
    }
    if d == Driver::AcpiCpufreq {
        p = p.with_table(PSS.get().copied().unwrap_or(&[]));
        if p.table.is_empty() {
            return None;
        }
    }
    if let Some(e) = epp_override {
        p.epp = e;
    }
    Some(p)
}

/// The policy with the global switches it reads at the time.
fn overlay(mut p: Policy) -> Policy {
    if p.driver.is_intel() {
        p.no_turbo = NO_TURBO.load(Ordering::Relaxed);
        p.max_pct = MAX_PCT.load(Ordering::Relaxed);
        p.min_pct = MIN_PCT.load(Ordering::Relaxed);
    }
    p
}

// ── reading ──────────────────────────────────────────────────────────────────

/// The policy `cpu` runs under, or `None` without a driver for it.
pub(crate) fn policy(cpu: usize) -> Option<Policy> {
    if cpu >= MAX_CPUS {
        return None;
    }
    SLOTS[cpu].lock().policy.map(overlay)
}

/// `scaling_driver`.
pub(crate) fn driver_name() -> Option<&'static str> {
    Driver::from_u8(DRIVER.load(Ordering::Acquire)).map(Driver::name)
}

/// The global switches, or `None` on a machine no driver family took.
pub(crate) fn global() -> Option<Global> {
    *GLOBAL.lock()
}

/// `acpi-cpufreq`'s `cpuinfo_cur_freq` (`get_cur_freq_on_cpu`): the table
/// frequency last put in the control MSR.
pub(crate) fn table_cur_khz(cpu: usize) -> Option<u32> {
    if cpu >= MAX_CPUS {
        return None;
    }
    match TABLE_KHZ[cpu].load(Ordering::Relaxed) {
        0 => None,
        k => Some(k),
    }
}

// ── writing ──────────────────────────────────────────────────────────────────

/// Make `cpu` put its policy in its MSR: now when it is this CPU, else at
/// its next tick or halt exit.
fn kick(cpu: usize) {
    DIRTY[cpu].store(true, Ordering::Release);
    if cpu == this_cpu() {
        apply_pending();
    } else {
        crate::hal_fn::interrupt::send_wake_ipi(cpu);
    }
}

/// One write to `cpu`'s policy, from sysfs.
pub(crate) fn update(cpu: usize, s: Setting) -> Result<(), SetError> {
    if cpu >= MAX_CPUS {
        return Err(SetError::NotSupported);
    }
    let _w = WRITE_LOCK.lock();
    {
        let mut slot = SLOTS[cpu].lock();
        let p = slot.policy.as_mut().ok_or(SetError::NotSupported)?;
        // The global switches are read through `overlay` and stay global.
        let mut v = overlay(*p);
        v.apply(s)?;
        *p = v;
        if let Setting::Governor(_) = s {
            FAST_KHZ[cpu].store(0, Ordering::Relaxed);
        }
    }
    kick(cpu);
    sugov_sync(cpu);
    Ok(())
}

/// One write to a global file.
pub(crate) fn update_global(s: GlobalSetting) -> Result<(), SetError> {
    let _w = WRITE_LOCK.lock();
    let (g, effect) = {
        let mut lock = GLOBAL.lock();
        let g = lock.as_mut().ok_or(SetError::NotSupported)?;
        let r = g.apply(s);
        mirror(g);
        (*g, r)
    };
    let effect = match effect {
        Ok(e) => e,
        // `store_no_turbo` applies the forced value and then says -EPERM.
        Err(SetError::Perm) => {
            refresh_all(&g, false);
            return Err(SetError::Perm);
        }
        Err(e) => return Err(e),
    };
    match effect {
        GlobalEffect::None => {}
        GlobalEffect::Limits => refresh_all(&g, matches!(s, GlobalSetting::Boost(_))),
        GlobalEffect::Reregister => {
            for (cpu, slot) in SLOTS.iter().enumerate() {
                let mut slot = slot.lock();
                let Some(hw) = slot.hw else { continue };
                slot.policy = make_policy(&g, &hw, None);
                drop(slot);
                FAST_KHZ[cpu].store(0, Ordering::Relaxed);
                BOOST_MIN[cpu].store(0, Ordering::Relaxed);
                kick(cpu);
                sugov_sync(cpu);
            }
        }
    }
    Ok(())
}

/// Every policy reads the new global switches; with `boost`, each policy's
/// own boost follows the global one, as `cpufreq_boost_trigger_state` does.
fn refresh_all(g: &Global, boost: bool) {
    for (cpu, slot) in SLOTS.iter().enumerate() {
        let mut slot = slot.lock();
        let Some(p) = slot.policy.as_mut() else {
            continue;
        };
        if boost {
            let _ = p.apply(Setting::Boost(g.boost));
        }
        drop(slot);
        kick(cpu);
        sugov_sync(cpu);
    }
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

fn hwp_word(r: Request) -> u64 {
    r.min as u64 | (r.max as u64) << 8 | (r.desired as u64) << 16 | (r.epp as u64) << 24
}

fn cppc_word(r: Request) -> u64 {
    r.max as u64 | (r.min as u64) << 8 | (r.desired as u64) << 16 | (r.epp as u64) << 24
}

/// Write `cpu`'s MSRs from its policy and the thermal governor's ceiling.
/// Must run on `cpu`. A policy being written elsewhere right now is left
/// dirty for the next tick.
pub(super) fn program(cpu: usize) {
    let Some(slot) = SLOTS[cpu].try_lock() else {
        DIRTY[cpu].store(true, Ordering::Release);
        return;
    };
    let Some(p) = slot.policy.map(overlay) else {
        return;
    };
    drop(slot);
    let ceiling = super::power::thermal_ceiling(cpu);
    let fast = match FAST_KHZ[cpu].load(Ordering::Relaxed) {
        0 => None,
        k => Some(k),
    };
    // SAFETY: the driver is live on this CPU (it has a policy), so the MSRs
    // its driver writes exist.
    unsafe {
        match p.driver {
            Driver::IntelPstate | Driver::IntelCpufreq if INTEL_HWP.load(Ordering::Relaxed) => {
                // The cached word is the policy's own; a dynamic boost only
                // raises the minimum of what is written.
                REQ_CACHED[cpu].store(hwp_word(p.request(ceiling, 0, fast)), Ordering::Relaxed);
                let r = p.request(ceiling, BOOST_MIN[cpu].load(Ordering::Relaxed), fast);
                Msr::new(IA32_HWP_REQUEST).write(hwp_word(r));
            }
            Driver::IntelPstate => {
                let (min, max) = p.perf_limits();
                let max = max.min(ceiling.max(min));
                LIM_MIN[cpu].store(min, Ordering::Relaxed);
                LIM_MAX[cpu].store(max, Ordering::Relaxed);
                let sampling = p.governor != Governor::Performance;
                SAMPLING[cpu].store(sampling, Ordering::Relaxed);
                // `intel_pstate_max_within_limits` under performance; under
                // powersave the last target held inside the new limits, until
                // the next sample.
                let r = if sampling {
                    CUR_PSTATE[cpu].load(Ordering::Relaxed).clamp(min, max)
                } else {
                    max
                };
                write_perf_ctl(cpu, r);
            }
            Driver::IntelCpufreq => {
                let (khz, rel) = match fast {
                    Some(k) => (k, cpufreq::Relation::L),
                    None => p.governor_target(),
                };
                let r = p.target_perf(khz, rel).min(ceiling.max(p.caps.lowest));
                SAMPLING[cpu].store(false, Ordering::Relaxed);
                write_perf_ctl(cpu, r);
            }
            Driver::AmdPstateEpp | Driver::AmdPstate => {
                let r = p.request(ceiling, 0, fast);
                let w = cppc_word(r);
                REQ_CACHED[cpu].store(w, Ordering::Relaxed);
                Msr::new(MSR_AMD_CPPC_REQUEST).write(w);
            }
            Driver::AcpiCpufreq => {
                if BOOST_MSR.load(Ordering::Relaxed) {
                    set_boost_msr(cpu, p.boost);
                }
                if let Some(s) = p.table_target(fast) {
                    let amd = !is_intel();
                    if amd {
                        Msr::new(MSR_AMD_PERF_CTL).write(s.control);
                    } else {
                        let mut m = Msr::new(IA32_PERF_CTL);
                        let old = m.read();
                        m.write((old & !0xffff) | (s.control & 0xffff));
                    }
                    TABLE_KHZ[cpu].store(s.khz, Ordering::Relaxed);
                }
            }
        }
    }
}

fn is_intel() -> bool {
    let r = core::arch::x86_64::__cpuid(0);
    r.ebx == 0x756e_6547 && r.edx == 0x4965_6e69 && r.ecx == 0x6c65_746e
}

/// `IA32_PERF_CTL` for `ratio` on this CPU, when it changes.
///
/// SAFETY: the CPU has the MSR (EIST, checked at bring-up).
unsafe fn write_perf_ctl(cpu: usize, ratio: u8) {
    if CUR_PSTATE[cpu].swap(ratio, Ordering::Relaxed) == ratio && ratio != 0 {
        return;
    }
    Msr::new(IA32_PERF_CTL).write(cpufreq::perf_ctl(
        ratio,
        NO_TURBO.load(Ordering::Relaxed),
        TURBO_DISABLED.load(Ordering::Relaxed),
    ));
}

/// `boost_set_msr`: Intel IDA in `IA32_MISC_ENABLE`[38], AMD CPB in
/// `MSR_K7_HWCR`[25], both "set = off".
///
/// SAFETY: the vendor's bit exists (checked when boost was found).
unsafe fn set_boost_msr(cpu: usize, on: bool) {
    let want = if on { 1 } else { 2 };
    if BOOST_APPLIED[cpu].swap(want, Ordering::Relaxed) == want {
        return;
    }
    let (msr, bit) = if is_intel() {
        (IA32_MISC_ENABLE, MISC_ENABLE_TURBO_DISABLE)
    } else {
        (MSR_K7_HWCR, HWCR_CPB_DIS)
    };
    let mut m = Msr::new(msr);
    let v = m.read();
    m.write(if on { v & !bit } else { v | bit });
}

// ── the scheduler's side ─────────────────────────────────────────────────────

/// `cpufreq_update_util` for the calling CPU (interrupts off): what
/// `intel_pstate` hooks there. With HWP and `hwp_dynamic_boost`, iowait
/// wakeups raise the request's minimum
/// (`intel_pstate_update_util_hwp`); without HWP, Linux's powersave
/// algorithm samples every 10 ms and sets the ratio
/// (`intel_pstate_update_util`). The tick calls it without `iowait`; the
/// scheduler may call it with.
pub(crate) fn update_util(iowait: bool) {
    let cpu = this_cpu();
    if cpu >= MAX_CPUS {
        return;
    }
    if DRIVER.load(Ordering::Relaxed) != Driver::IntelPstate.as_u8() {
        return;
    }
    let time = now_ns();
    if INTEL_HWP.load(Ordering::Relaxed) {
        if !HWP_BOOST.load(Ordering::Relaxed) {
            return;
        }
        let cached = REQ_CACHED[cpu].load(Ordering::Relaxed);
        let mut b = HwpBoost {
            boost_min: BOOST_MIN[cpu].load(Ordering::Relaxed),
            last_update: BOOST_LAST[cpu].load(Ordering::Relaxed),
            last_io_update: BOOST_LAST_IO[cpu].load(Ordering::Relaxed),
        };
        let r = b.update(
            time,
            iowait,
            cached as u8,
            (cached >> 8) as u8,
            GUARANTEED[cpu].load(Ordering::Relaxed),
            TICK_NS,
        );
        BOOST_MIN[cpu].store(b.boost_min, Ordering::Relaxed);
        BOOST_LAST[cpu].store(b.last_update, Ordering::Relaxed);
        BOOST_LAST_IO[cpu].store(b.last_io_update, Ordering::Relaxed);
        if let Some(m) = r {
            let w = if m == 0 {
                cached
            } else {
                (cached & !0xff) | m as u64
            };
            // SAFETY: HWP is on (INTEL_HWP).
            unsafe { Msr::new(IA32_HWP_REQUEST).write(w) };
        }
        return;
    }
    if !SAMPLING[cpu].load(Ordering::Relaxed) {
        return;
    }
    let last = LAST_UTIL[cpu].swap(time, Ordering::Relaxed);
    let boost = cpufreq::iowait_boost_step(
        IOWAIT_BOOST[cpu].load(Ordering::Relaxed),
        iowait,
        time.wrapping_sub(last),
        TICK_NS,
    );
    IOWAIT_BOOST[cpu].store(boost, Ordering::Relaxed);
    let st = S_TIME[cpu].load(Ordering::Relaxed);
    if time.wrapping_sub(st) < cpufreq::PSTATE_SAMPLING_NS {
        return;
    }
    S_TIME[cpu].store(time, Ordering::Relaxed);
    // SAFETY: APERF/MPERF exist on every part `intel_pstate` drives.
    let (aperf, mperf) = unsafe { (Msr::new(IA32_APERF).read(), Msr::new(IA32_MPERF).read()) };
    let tsc = rdtsc();
    let pa = S_APERF[cpu].swap(aperf, Ordering::Relaxed);
    let pm = S_MPERF[cpu].swap(mperf, Ordering::Relaxed);
    let pt = S_TSC[cpu].swap(tsc, Ordering::Relaxed);
    if pt == 0 {
        return;
    }
    let s = Sample {
        aperf: aperf.wrapping_sub(pa),
        mperf: mperf.wrapping_sub(pm),
        tsc: tsc.wrapping_sub(pt),
    };
    // `intel_pstate_sample`: a sample with no awake time says nothing.
    if s.mperf == 0 || s.tsc == 0 {
        return;
    }
    let p = unpack_pstates(PSTATES[cpu].load(Ordering::Relaxed));
    let target = cpufreq::get_target_pstate(s, p, NO_TURBO.load(Ordering::Relaxed), boost);
    let target = target.clamp(
        LIM_MIN[cpu].load(Ordering::Relaxed),
        LIM_MAX[cpu].load(Ordering::Relaxed),
    );
    // SAFETY: this driver writes IA32_PERF_CTL; EIST was checked.
    unsafe { write_perf_ctl(cpu, target) };
}

/// schedutil's `cpufreq_driver_fast_switch` for `cpu`: the target goes in
/// the policy's fast slot and the MSR is written on `cpu`. Returns the
/// frequency chosen, in kHz (0 when `cpu` has no generic-governor policy).
pub(crate) fn fast_switch(cpu: usize, target_khz: u32) -> u32 {
    let Some(p) = try_policy(cpu).filter(|p| !p.driver.setpolicy()) else {
        return 0;
    };
    FAST_KHZ[cpu].store(target_khz.max(1), Ordering::Relaxed);
    kick(cpu);
    match p.driver {
        Driver::AcpiCpufreq => p.table_target(Some(target_khz)).map_or(0, |s| s.khz),
        _ => p
            .scale
            .perf_to_khz(p.target_perf(target_khz, cpufreq::Relation::L)),
    }
}

/// schedutil's `cpufreq_driver_adjust_perf` (HWP `intel_cpufreq`,
/// `amd-pstate` passive/guided): `false` where the driver has none.
/// Must run on `cpu`.
pub(crate) fn adjust_perf(cpu: usize, min_perf: u64, target_perf: u64, capacity: u64) -> bool {
    if cpu != this_cpu() || cpu >= MAX_CPUS {
        return false;
    }
    let Some(slot) = SLOTS[cpu].try_lock() else {
        return false;
    };
    let Some(p) = slot.policy.map(overlay) else {
        return false;
    };
    drop(slot);
    if p.driver == Driver::IntelCpufreq && !INTEL_HWP.load(Ordering::Relaxed) {
        return false;
    }
    let ceiling = super::power::thermal_ceiling(cpu);
    let Some(r) = p.adjust_perf(
        min_perf,
        target_perf,
        capacity,
        GUIDED.load(Ordering::Relaxed),
        ceiling,
    ) else {
        return false;
    };
    // SAFETY: the driver's request MSR exists on this CPU.
    unsafe {
        let (msr, w) = if p.driver.is_amd() {
            (MSR_AMD_CPPC_REQUEST, cppc_word(r))
        } else {
            (IA32_HWP_REQUEST, hwp_word(r))
        };
        REQ_CACHED[cpu].store(w, Ordering::Relaxed);
        Msr::new(msr).write(w);
    }
    true
}

/// What schedutil needs to know of `cpu`'s policy:
/// `(cur, min, max, cpuinfo_max)` in kHz.
pub(crate) fn sugov_limits(cpu: usize) -> Option<(u32, u32, u32, u32)> {
    let p = try_policy(cpu).filter(|p| !p.driver.setpolicy())?;
    let cur = cur_khz(cpu).unwrap_or(p.min_khz());
    Some((cur, p.min_khz(), p.max_khz(), p.cpuinfo_max_khz()))
}

/// `policy->transition_delay_us` schedutil rate-limits itself by:
/// `intel_cpufreq` with HWP 5000 (`INTEL_CPUFREQ_TRANSITION_DELAY_HWP`),
/// without HWP 500, `amd-pstate` 1000, else the latency / 1000 (at least
/// 1 µs), as `cpufreq_policy_transition_delay_us`.
pub(crate) fn transition_delay_us(cpu: usize) -> u32 {
    let Some(p) = try_policy(cpu) else { return 0 };
    match p.driver {
        Driver::IntelCpufreq if INTEL_HWP.load(Ordering::Relaxed) => 5000,
        Driver::IntelCpufreq => 500,
        Driver::AmdPstate => 1000,
        _ => (p.transition_latency_ns() / 1000).max(1),
    }
}

/// `cpu`'s policy for the scheduler's side, which may run from the tick on
/// top of a sysfs write holding the slot: `None` then, and that write ends
/// in [`sugov_sync`], so the governor's next update applies it anyway.
fn try_policy(cpu: usize) -> Option<Policy> {
    if cpu >= MAX_CPUS {
        return None;
    }
    SLOTS[cpu].try_lock()?.policy.map(overlay)
}

/// This driver as schedutil sees it (`cpufreq_driver` with `fast_switch`
/// and `adjust_perf`).
struct X86Sugov;

impl SchedutilDriver for X86Sugov {
    fn adjust_perf(&self, cpu: usize, min_perf: u32, target_perf: u32, capacity: u32) -> bool {
        adjust_perf(cpu, min_perf as u64, target_perf as u64, capacity as u64)
    }

    fn fast_switch(&self, cpu: usize, target_khz: u32) -> u32 {
        fast_switch(cpu, target_khz)
    }

    fn limits(&self, cpu: usize) -> Option<SugovLimits> {
        sugov_limits(cpu).map(|(cur_khz, min_khz, max_khz, cpuinfo_max_khz)| SugovLimits {
            cur_khz,
            min_khz,
            max_khz,
            cpuinfo_max_khz,
        })
    }

    fn transition_delay_us(&self, cpu: usize) -> u32 {
        transition_delay_us(cpu)
    }
}

static X86_SUGOV: X86Sugov = X86Sugov;

/// After any change to `cpu`'s policy: `cpufreq_start_governor` /
/// `cpufreq_stop_governor` when the governor became or stopped being
/// `schedutil`, else `sugov_limits` (the next update applies the new limits
/// whatever the rate limit). Also after the thermal governor moves the
/// ceiling, which rewrote the request under the policy's own target.
pub(super) fn sugov_sync(cpu: usize) {
    let on = policy(cpu).is_some_and(|p| p.governor == Governor::Schedutil);
    match (on, schedutil::active(cpu)) {
        (true, false) => schedutil::start(cpu, &X86_SUGOV),
        (true, true) => schedutil::limits_changed(cpu),
        (false, true) => schedutil::stop(cpu),
        (false, false) => {}
    }
}

// ── the tick ─────────────────────────────────────────────────────────────────

/// `arch_scale_freq_tick`, pending policy writes and the driver's util
/// hook: from every timer tick.
pub(crate) fn tick() {
    apply_pending();
    if HAS_APERFMPERF.load(Ordering::Acquire) {
        sample_freq();
    }
    update_util(false);
}

fn sample_freq() {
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
        LAST_NS[cpu].store(now_ns(), Ordering::Release);
    }
}

/// `arch_freq_get_on_cpu`: the frequency of `cpu`'s last tick. An idle CPU
/// has no fresh tick; Linux then falls back to the driver's idea of the
/// current frequency, and the closest thing this driver has is the last one
/// measured, so that is what is returned -- or `None` before any.
pub(crate) fn cur_khz(cpu: usize) -> Option<u32> {
    if cpu >= MAX_CPUS || !HAS_APERFMPERF.load(Ordering::Acquire) {
        return None;
    }
    if LAST_NS[cpu].load(Ordering::Acquire) == 0 {
        return None;
    }
    Some(LAST_KHZ[cpu].load(Ordering::Relaxed))
}

// ── acpi-cpufreq's table ─────────────────────────────────────────────────────

/// The `_PSS` table from the firmware's DSDT and SSDTs, as `acpi-cpufreq`
/// keeps it, or `None` when it cannot be read.
pub(super) fn read_pss() -> Option<&'static [PState]> {
    static READ: spin::Once<Option<&'static [PState]>> = spin::Once::new();
    *READ.call_once(|| {
        let tables = super::drivers::aml_tables();
        let raw = crate::common::acpi_pss::find_pss(&tables)?;
        let t = cpufreq::pss_table(&raw);
        if t.is_empty() {
            None
        } else {
            Some(&*t.leak())
        }
    })
}
