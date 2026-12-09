//! x86_64 CPU power management: P-state scaling (Intel HWP / EPB, AMD CPPC) and
//! the idle entry the `cpuidle` governor picks (see `super::intel_idle`).
//!
//! ## Why this module exists
//!
//! On real hardware an otherwise-idle Eclipse OS ran hot (~80 °C). The
//! scheduler already halts the CPU correctly when it runs out of work (see
//! [`super::interrupt`]'s `wait_for_interrupt`), which is exactly why **under
//! QEMU the host CPU use stays low** — the guest really does execute a halt and
//! the vCPU thread sleeps. The heat is bare-metal-only.
//!
//! It comes from two things the kernel never did:
//!
//! 1. **No P-state control.** With no OS-directed power management the firmware
//!    leaves each core at a high fixed performance point (often the maximum
//!    non-turbo ratio, sometimes turbo). High core voltage/frequency burns
//!    power — and therefore generates heat — even at 0 % load.
//! 2. **Shallow idle.** A plain `hlt` only reaches C1, which gates the core
//!    clock but keeps the voltage up.
//!
//! QEMU exposes neither HWP/CPPC nor real C-states to the guest and does not
//! model the silicon's voltage/frequency/thermals (the host OS governs the
//! physical CPU), so neither problem is observable there — both bite only on
//! physical silicon. This module addresses both, once per logical CPU at
//! bring-up:
//!
//! * **Hardware-autonomous P-states.** On Intel via HWP ("Speed Shift"), on AMD
//!   via CPPC. Enable the feature and let the CPU scale on its own between its
//!   lowest P-state and a ceiling, biased toward *performance* (EPP) so it ramps
//!   promptly to the ceiling under load. The ceiling defaults to the highest
//!   (turbo/boost) clock — an idle core still settles at its lowest
//!   voltage/frequency, and sustained-heat control is the adaptive thermal
//!   governor further down, which walks the ceiling down only when the package
//!   actually gets hot; the steady state takes no per-tick MSR pokes. `noturbo`
//!   on the cmdline caps the ceiling at the base (guaranteed/nominal) clock
//!   instead, the old open-loop heat lever for poorly cooled machines, and
//!   `EPP=N` (0 = all speed, the default … 255 = all saving; 128 is Linux's
//!   balanced) sets how eagerly a loaded core climbs to that ceiling.
//! * **Energy-Performance Bias.** The legacy pre-HWP Intel hint (Sandy Bridge …
//!   Broadwell, and HWP parts that lack the EPP field) nudges the package's
//!   internal P-state and turbo decisions; kept in step with the EPP preference.
//! * **C-states.** `cpuidle` (`super::intel_idle`, the `menu`/`teo`
//!   governors) parks an idle core in the MWAIT C-state its expected sleep
//!   pays for, as Linux's `intel_idle` does; states that would stop the LAPIC
//!   timer are only used where ARAT says it keeps running.
//!
//! Everything is gated on CPUID and the CPU vendor, and is **bare-metal only**:
//! under any hypervisor the host owns the physical power state, so the whole
//! module no-ops. That keeps the already-correct QEMU idle behaviour untouched
//! and avoids a #GP on a VMM that advertises a feature in CPUID but does not
//! implement the backing MSR.

use core::arch::x86_64::__cpuid;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use lock::Mutex;
use x86_64::registers::model_specific::Msr;

use crate::common::cpu_power;

// ── Intel HWP / EPB MSRs ────────────────────────────────────────────────────
/// IA32_PM_ENABLE — bit 0 turns HWP on (a write-once latch, sticky to reset).
const IA32_PM_ENABLE: u32 = 0x770;
/// IA32_HWP_CAPABILITIES — read-only performance bounds of this part.
const IA32_HWP_CAPABILITIES: u32 = 0x771;
/// IA32_HWP_REQUEST — the OS's per-logical-CPU P-state request to the hardware.
const IA32_HWP_REQUEST: u32 = 0x774;
/// IA32_ENERGY_PERF_BIAS — legacy 4-bit efficiency hint (pre-HWP).
const IA32_ENERGY_PERF_BIAS: u32 = 0x1B0;
/// IA32_PM_ENABLE.HWP_ENABLE.
const HWP_ENABLE: u64 = 1 << 0;

// ── AMD CPPC MSRs (modelled on Linux's `amd_pstate` EPP driver) ──────────────
/// MSR_AMD_CPPC_CAP1 — read-only performance bounds (Highest[31:24] … Lowest[7:0]).
const MSR_AMD_CPPC_CAP1: u32 = 0xC001_02B0;
/// MSR_AMD_CPPC_ENABLE — bit 0 turns CPPC on.
const MSR_AMD_CPPC_ENABLE: u32 = 0xC001_02B1;
/// MSR_AMD_CPPC_REQUEST — Max[7:0] | Min[15:8] | Desired[23:16] | EPP[31:24].
const MSR_AMD_CPPC_REQUEST: u32 = 0xC001_02B2;
/// MSR_K7_HWCR — bit 25 turns Core Performance Boost off.
const MSR_K7_HWCR: u32 = 0xC001_0015;
const HWCR_CPB_DIS: u64 = 1 << 25;
/// IA32_MISC_ENABLE — bit 38 turns turbo (IDA) off.
const IA32_MISC_ENABLE: u32 = 0x1A0;

// ── Tunables ────────────────────────────────────────────────────────────────
//
// This kernel lets the CPU scale autonomously up to its turbo ceiling under
// load (base clock only with `noturbo`) and drop to the lowest P-state at
// idle, with the adaptive thermal governor (below) as the closed-loop cooling
// mechanism. Earlier this
// preference was biased to *maximum power saving* (EPP 0xFF), which pins a
// bursty, mostly-idle workload near the *lowest* P-state — ~3-4x slower than
// base on a modern part — so boot and every program launch crawled on real
// hardware. (This module is skipped under a hypervisor, so QEMU stayed fast and
// hid it — matching the "fast in QEMU, very slow on USB" report.) Bias to
// performance instead: ramp promptly to the ceiling under load, and let the
// thermal governor — not a permanently throttled clock — handle heat.
//
// Energy-Performance Preference: since the `cpufreq` policies
// (`super::cpufreq`), each CPU starts with the one firmware left in its
// request register, as Linux's `intel_pstate` does (usually
// `balance_performance`, 0x80), under the `powersave` governor; the
// `performance` governor forces 0. `EPP=N` on the command line still sets
// the starting value of every policy, and sysfs changes it at run time.

/// `EPP=N` from the kernel command line, if it says. Parsed once by `init`.
fn epp_cmdline() -> Option<u8> {
    static PREF: spin::Once<Option<u8>> = spin::Once::new();
    *PREF.call_once(|| cpu_power::epp_wanted(&super::cmdline()).map(|v| v as u8))
}

/// The policy's preference on this CPU for the boot log (0 without one).
fn epp_now() -> u8 {
    super::cpufreq::policy(lock::current_cpu_id() as usize)
        .map(|p| p.request_epp())
        .unwrap_or(0)
}

// Whether to cap the maximum P-state at the CPU's *guaranteed* (base) clock
// instead of its *highest* (turbo) clock. Turbo/boost bins run at the highest
// voltage and frequency and are the largest heat source — capping at base was
// the original open-loop heat lever, from before the adaptive thermal governor
// below existed. With the governor closing the loop (it walks the ceiling down
// as the package nears TjMax and back up as it cools), leaving turbo on is safe
// and is worth 20-30% single-thread throughput on a typical desktop part, so
// turbo is now the default. `noturbo` (or `turbo=off`) on the kernel cmdline
// restores the old base-clock cap for machines with inadequate cooling.
/// Turbo off for this boot: `noturbo` on the command line, or firmware's
/// "turbo disabled" in `MSR_MISC_ENABLE[38]`, which `intel_pstate` reads the
/// same way (`no_turbo` then reads 1).
fn no_turbo() -> bool {
    const TURBO_DISABLE: u64 = 1 << 38;
    // SAFETY: IA32_MISC_ENABLE exists on every Intel 64 part; only read there.
    cap_at_base_clock()
        || (is_intel() && unsafe { Msr::new(IA32_MISC_ENABLE).read() } & TURBO_DISABLE != 0)
}

fn cap_at_base_clock() -> bool {
    // Parsed once; every logical CPU (BSP + APs) asks during its power init.
    static CAP: spin::Once<bool> = spin::Once::new();
    *CAP.call_once(|| {
        // Two spellings of one switch. Read as keys rather than as text: the
        // substring test that used to be here said yes to `noturbo=0`, so the
        // one way to ask for turbo *back* was the one way to lose it -- and
        // yes to `turbo=off` written inside somebody else's value.
        let c = super::cmdline();
        crate::cmdline::flag(&c, "noturbo")
            || crate::cmdline::value(&c, "turbo").and_then(crate::cmdline::parse_bool)
                == Some(false)
    })
}

/// Which P-state interface was enabled, for the boot log.
#[derive(Clone, Copy)]
enum PStateMech {
    IntelHwp,
    AmdCppc,
}

impl PStateMech {
    fn label(self) -> &'static str {
        match self {
            PStateMech::IntelHwp => "Intel HWP",
            PStateMech::AmdCppc => "AMD CPPC",
        }
    }
}

/// Latches after the first CPU logs the power-management summary, so the APs
/// (which all run identical hardware) don't repeat it N times.
static SUMMARY_LOGGED: AtomicBool = AtomicBool::new(false);

// ── CPUID helpers ───────────────────────────────────────────────────────────
/// `true` when running under a hypervisor (CPUID.01H:ECX[31]). Reliably set by
/// QEMU/KVM and clear on bare metal, so it cleanly scopes this module to the
/// physical-hardware case it is meant for.
fn hypervisor_present() -> bool {
    __cpuid(1).ecx & (1 << 31) != 0
}

/// `true` on a "GenuineIntel" part.
fn is_intel() -> bool {
    let r = __cpuid(0);
    // "Genu" / "ineI" / "ntel" packed little-endian into EBX / EDX / ECX.
    r.ebx == 0x756e_6547 && r.edx == 0x4965_6e69 && r.ecx == 0x6c65_746e
}

/// `true` on an "AuthenticAMD" part.
fn is_amd() -> bool {
    let r = __cpuid(0);
    // "Auth" / "enti" / "cAMD" packed little-endian into EBX / EDX / ECX.
    r.ebx == 0x6874_7541 && r.edx == 0x6974_6e65 && r.ecx == 0x444d_4163
}

/// MSR: IA32_THERM_STATUS — per-core digital thermal sensor (DTS).
const IA32_THERM_STATUS: u32 = 0x19C;
/// MSR: IA32_TEMPERATURE_TARGET — TjMax (throttle temperature) in bits [23:16].
const MSR_TEMPERATURE_TARGET: u32 = 0x1A2;

/// This CPU's temperature in milli-degrees Celsius, or `None` when the hardware
/// doesn't expose it. Dispatches to the Intel (DTS via MSR) or AMD (SMN via the
/// Data Fabric) sensor. Skipped under a hypervisor: a VM may advertise the
/// sensor without implementing the backing MSR (which would #GP → panic), and
/// it never reports a real temperature anyway.
pub(crate) fn cpu_temperature_mc() -> Option<i32> {
    if hypervisor_present() {
        return None;
    }
    if is_intel() {
        intel_temperature_mc()
    } else if is_amd() {
        amd_temperature_mc()
    } else {
        None
    }
}

/// Intel digital thermal sensor (same source as the `coretemp` driver). The
/// sensor reports degrees *below* TjMax; the absolute temperature is
/// `TjMax - readout`. Gated on CPUID.06H:EAX[0] so the MSR read never #GPs.
fn intel_temperature_mc() -> Option<i32> {
    unsafe {
        if __cpuid(6).eax & 1 == 0 {
            return None; // no Digital Thermal Sensor
        }
        let status = Msr::new(IA32_THERM_STATUS).read();
        cpu_power::intel_temp_mc(status, intel_tjmax_c())
    }
}

/// TjMax (throttle/junction temperature) in whole °C for an Intel part, falling
/// back to a sane 100 °C when `MSR_TEMPERATURE_TARGET` reads back zero.
///
/// SAFETY: reads `MSR_TEMPERATURE_TARGET`; only valid on a part with the DTS
/// (CPUID.06H:EAX[0]) — gated by the callers.
unsafe fn intel_tjmax_c() -> i32 {
    cpu_power::intel_tjmax_c(Msr::new(MSR_TEMPERATURE_TARGET).read())
}

// ── AMD temperature (k10temp-style SMN read) ────────────────────────────────
/// SMN address of the reported-temperature control register on Family 17h+.
const ZEN_REPORTED_TEMP_CTRL: u32 = 0x0005_9800;

/// Read a 32-bit PCI config dword via the legacy 0xCF8/0xCFC mechanism, with
/// interrupts masked so the address→data pair can't be torn by a local IRQ that
/// touches PCI config space.
unsafe fn pci_cfg_read32(bus: u8, dev: u8, func: u8, off: u8) -> u32 {
    use x86_64::instructions::interrupts;
    use zcore_drivers::io::{Io, Pmio};
    let addr = 0x8000_0000u32
        | ((bus as u32) << 16)
        | ((dev as u32) << 11)
        | ((func as u32) << 8)
        | ((off as u32) & 0xFC);
    interrupts::without_interrupts(|| {
        Pmio::<u32>::new(0xCF8).write(addr);
        Pmio::<u32>::new(0xCFC).read()
    })
}

/// Write `addr` to the Data Fabric SMN index register then read the data
/// register (D18F0, offsets 0x60/0x64) — the standard AMD SMN indirect access.
unsafe fn amd_smn_read(smn_addr: u32) -> u32 {
    use x86_64::instructions::interrupts;
    use zcore_drivers::io::{Io, Pmio};
    // Bus 0, device 0x18, function 0 (the `0 << 8` function field is elided).
    let index = 0x8000_0000u32 | (0x18 << 11) | 0x60;
    let data = 0x8000_0000u32 | (0x18 << 11) | 0x64;
    interrupts::without_interrupts(|| {
        // index register (0x60)
        Pmio::<u32>::new(0xCF8).write(index);
        Pmio::<u32>::new(0xCFC).write(smn_addr);
        // data register (0x64)
        Pmio::<u32>::new(0xCF8).write(data);
        Pmio::<u32>::new(0xCFC).read()
    })
}

/// Serializes the legacy 0xCF8/0xCFC PCI-config address→data pair used for the
/// AMD SMN temperature read. A single shared register pair means two CPUs
/// reading the package `Tctl` concurrently (e.g. the per-core thermal governor
/// firing on several cores at once, or a `/sys/class/thermal` read racing it)
/// could interleave one core's index write with another's data read and return
/// garbage. `without_interrupts` inside the read only stops *local* reentrancy,
/// so a cross-core lock is required.
static AMD_SMN_LOCK: Mutex<()> = Mutex::new(());

/// Inner AMD `Tctl` read, in milli-°C. Caller must hold [`AMD_SMN_LOCK`].
unsafe fn amd_temperature_raw() -> Option<i32> {
    if cpu_power::cpu_family(__cpuid(1).eax) < 0x17 {
        return None; // pre-Zen uses a different (older) path; not supported
    }
    // Confirm the Data Fabric function 0 really is an AMD device before
    // trusting the SMN window (vendor id 0x1022 in the low 16 bits).
    if pci_cfg_read32(0, 0x18, 0, 0x00) & 0xFFFF != 0x1022 {
        return None;
    }
    Some(cpu_power::amd_tctl_mc(amd_smn_read(ZEN_REPORTED_TEMP_CTRL)))
}

/// AMD core temperature (`Tctl`), Family 17h (Zen) and later, read from the SMU
/// over the Data Fabric SMN — the mechanism the Linux `k10temp` driver uses.
/// Returns `Tctl` in milli-degrees C (the per-model `Tdie` offset some Ryzen /
/// Threadripper parts apply is not subtracted). Blocks on [`AMD_SMN_LOCK`].
fn amd_temperature_mc() -> Option<i32> {
    let _guard = AMD_SMN_LOCK.lock();
    unsafe { amd_temperature_raw() }
}

/// Like [`amd_temperature_mc`] but never blocks: returns `None` if the SMN lock
/// is contended. Used by the governor, which runs in timer-IRQ context where it
/// must not spin waiting on a `/sys` reader (and can simply skip this sample).
fn amd_temperature_mc_try() -> Option<i32> {
    let _guard = AMD_SMN_LOCK.try_lock()?;
    unsafe { amd_temperature_raw() }
}

/// `true` if AMD Collaborative Processor Performance Control is present
/// (CPUID Fn8000_0008_EBX[27]). Guards access to the MSR_AMD_CPPC_* registers.
fn amd_has_cppc() -> bool {
    if __cpuid(0x8000_0000).eax < 0x8000_0008 {
        return false;
    }
    __cpuid(0x8000_0008).ebx & (1 << 27) != 0
}

// ── P-state programming (per logical CPU) ───────────────────────────────────
/// Enable Intel HWP on this CPU and hand it to `intel_pstate`. Returns
/// `(lowest, ceiling, capped)` for the thermal governor and the log.
///
/// SAFETY: writes IA32_PM_ENABLE / IA32_HWP_REQUEST, valid only when HWP is
/// supported (checked by the caller).
unsafe fn enable_hwp(has_epp: bool) -> (u8, u8, bool) {
    // Turn HWP on (idempotent / sticky); IA32_HWP_REQUEST is only meaningful
    // once this bit is set.
    Msr::new(IA32_PM_ENABLE).write(HWP_ENABLE);

    let caps = cpu_power::hwp_caps(Msr::new(IA32_HWP_CAPABILITIES).read());
    let (max, cap) = cpu_power::ceiling(no_turbo(), caps);
    // What firmware left in the preference field, before anything of ours is
    // written: the policy's `default` (`intel_pstate_hwp_enable`).
    let firmware_epp = (Msr::new(IA32_HWP_REQUEST).read() >> 24) as u8;
    let (min_ratio, _) = super::cpufreq::platform_info();
    super::cpufreq::online(
        super::cpufreq::Online::IntelHwp {
            caps,
            min_ratio,
            firmware_epp,
            has_epp,
            turbo_disabled: no_turbo(),
        },
        epp_cmdline(),
    );
    (caps.lowest, max, cap)
}

/// `intel_pstate` without HWP: `IA32_PERF_CTL` ratios chosen by Linux's
/// `powersave` algorithm. Returns `(min, max)` ratios for the log.
///
/// SAFETY: Intel family 6 `core_funcs` model with EIST (checked by the
/// caller).
unsafe fn enable_perf_ctl() -> (u8, u8) {
    let pstates = super::cpufreq::intel_pstates();
    super::cpufreq::online(
        super::cpufreq::Online::IntelPerfCtl {
            pstates,
            turbo_disabled: no_turbo(),
        },
        epp_cmdline(),
    );
    let top = if no_turbo() {
        pstates.max
    } else {
        pstates.turbo
    };
    (pstates.min, top)
}

/// Enable AMD CPPC on this CPU and hand it to `amd-pstate`. Returns
/// `(lowest, ceiling, capped)` for the thermal governor and the log.
///
/// SAFETY: writes the MSR_AMD_CPPC_* registers, valid only when CPPC is present
/// (checked by the caller). Note the field order differs from Intel HWP.
unsafe fn enable_amd_cppc() -> (u8, u8, bool) {
    Msr::new(MSR_AMD_CPPC_ENABLE).write(1);

    let cap1 = Msr::new(MSR_AMD_CPPC_CAP1).read();
    let caps = cpu_power::cppc_caps(cap1);
    let (max, cap) = cpu_power::ceiling(no_turbo(), caps);
    let firmware_epp = (Msr::new(MSR_AMD_CPPC_REQUEST).read() >> 24) as u8;
    // `amd_pstate_init_boost_support`: CPB in CPUID and not turned off in
    // HWCR by firmware -- nor by this kernel's `noturbo`, which caps the
    // thermal governor's ceiling at the nominal point for the whole boot.
    let cpb_in_cpuid =
        __cpuid(0x8000_0000).eax >= 0x8000_0007 && __cpuid(0x8000_0007).edx & (1 << 9) != 0;
    let cpb_off = Msr::new(MSR_K7_HWCR).read() & HWCR_CPB_DIS != 0;
    let cpb = cpb_in_cpuid && !cpb_off && !no_turbo();
    super::cpufreq::online(
        super::cpufreq::Online::AmdCppc {
            caps,
            nonlinear: ((cap1 >> 8) & 0xff) as u8,
            firmware_epp,
            cpb,
            // Without boost the top is the nominal point.
            no_boost: no_turbo() || !cpb_in_cpuid || cpb_off,
        },
        epp_cmdline(),
    );
    (caps.lowest, max, cap)
}

/// `acpi-cpufreq` on this CPU, if the firmware's `_PSS` can be read.
/// Returns the table's (lowest, highest) MHz for the log.
///
/// SAFETY: Intel with EIST or AMD with hardware P-states (checked by the
/// caller), so the control MSR and the boost bit exist.
unsafe fn enable_acpi(intel: bool) -> Option<(u32, u32)> {
    let table = super::cpufreq::read_pss()?;
    let (boost_supported, boost) = if intel {
        (
            __cpuid(6).eax & (1 << 1) != 0,
            Msr::new(IA32_MISC_ENABLE).read() & (1 << 38) == 0,
        )
    } else {
        (
            __cpuid(0x8000_0000).eax >= 0x8000_0007 && __cpuid(0x8000_0007).edx & (1 << 9) != 0,
            Msr::new(MSR_K7_HWCR).read() & HWCR_CPB_DIS == 0,
        )
    };
    super::cpufreq::online(
        super::cpufreq::Online::Acpi {
            table,
            boost_supported,
            boost,
        },
        None,
    );
    let lo = table.iter().map(|s| s.khz).min()? / 1000;
    let hi = table.iter().map(|s| s.khz).max()? / 1000;
    Some((lo, hi))
}

/// The legacy Intel Energy-Performance Bias hint, as Linux's `intel_epb`
/// sets it at boot: `EPP=N` asks for the hint that matches it; otherwise a
/// firmware value of 0 (performance) becomes 6 (`ENERGY_PERF_BIAS_NORMAL`)
/// and any other is left alone. Reserved bits are kept.
///
/// SAFETY: writes IA32_ENERGY_PERF_BIAS, valid only when CPUID.06H:ECX[3] is
/// set (checked by the caller).
unsafe fn set_energy_perf_bias() {
    const ENERGY_PERF_BIAS_NORMAL: u64 = 6;
    let mut msr = Msr::new(IA32_ENERGY_PERF_BIAS);
    let old = msr.read();
    let hint = match epp_cmdline() {
        Some(e) => cpu_power::epb_for(e as u64),
        None if old & 0xf == 0 => ENERGY_PERF_BIAS_NORMAL,
        None => return,
    };
    msr.write((old & !0xf) | hint);
}

// ── Public entry points ─────────────────────────────────────────────────────
/// Configure CPU power management for the calling logical CPU. Safe to call on
/// the BSP and on every AP — the HWP/CPPC/EPB MSRs are per-logical-CPU, so each
/// core must run it. No-ops on
/// a hypervisor or where CPUID reports the features absent.
pub(super) fn init() {
    if hypervisor_present() {
        log_summary_once(|| {
            info!("power: under hypervisor — leaving CPU power management to the host");
        });
        return;
    }

    // Latched here, before any policy is made from it.
    let _ = epp_cmdline();

    let intel = is_intel();
    let amd = !intel && is_amd();
    let leaf1 = __cpuid(1);
    let leaf6 = __cpuid(6);

    // --- Hardware-autonomous P-states ---
    // Intel exposes HWP; AMD exposes the equivalent via CPPC. Both, once enabled,
    // scale the core autonomously across [lowest, highest], so an idle core drops
    // to its lowest voltage/frequency. EPB is an Intel-only legacy hint for parts
    // predating (or lacking the EPP field of) HWP.
    let has_hwp = intel && (leaf6.eax & (1 << 7)) != 0;
    let has_hwp_epp = (leaf6.eax & (1 << 10)) != 0;
    let has_epb = intel && (leaf6.ecx & (1 << 3)) != 0;

    // Which `cpufreq` driver takes the CPU, as Linux decides it: HWP goes to
    // `intel_pstate` unless `intel_pstate=disable`, or `=no_hwp` on a part
    // whose firmware did not already turn HWP on (it cannot be turned off);
    // a pre-HWP part Linux drives with `core_funcs` goes to `intel_pstate`
    // through IA32_PERF_CTL (not with `hwp_only`); CPPC goes to `amd-pstate`
    // unless `amd_pstate=disable`; anything else with EIST or hardware
    // P-states to `acpi-cpufreq`, when the firmware's `_PSS` can be read.
    let sw = super::cpufreq::switches();
    let hwp_by_bios = has_hwp && unsafe { Msr::new(IA32_PM_ENABLE).read() } & HWP_ENABLE != 0;
    let use_hwp = has_hwp && !sw.intel_disable && (!sw.no_hwp || hwp_by_bios);
    let family = cpu_power::cpu_family(leaf1.eax);
    let model = ((leaf1.eax >> 4) & 0xf) | (((leaf1.eax >> 16) & 0xf) << 4);
    let eist = leaf1.ecx & (1 << 7) != 0;
    let use_perf_ctl = intel
        && !use_hwp
        && !sw.intel_disable
        && !sw.hwp_only
        && eist
        && leaf6.ecx & 1 != 0
        && crate::common::cpufreq::intel_core_funcs_model(family, model);
    let use_cppc = amd && amd_has_cppc() && sw.amd != Some(crate::common::cpufreq::Status::Off);
    let hw_pstate =
        amd && __cpuid(0x8000_0000).eax >= 0x8000_0007 && __cpuid(0x8000_0007).edx & (1 << 7) != 0;

    let mut other: Option<(&'static str, u32, u32)> = None;
    let pstate = if use_hwp {
        Some((PStateMech::IntelHwp, unsafe { enable_hwp(has_hwp_epp) }))
    } else if use_cppc {
        Some((PStateMech::AmdCppc, unsafe { enable_amd_cppc() }))
    } else {
        if use_perf_ctl {
            let (lo, hi) = unsafe { enable_perf_ctl() };
            other = Some((
                "intel_pstate (IA32_PERF_CTL)",
                lo as u32 * 100,
                hi as u32 * 100,
            ));
        } else if (intel && eist) || hw_pstate {
            if let Some((lo, hi)) = unsafe { enable_acpi(intel) } {
                other = Some(("acpi-cpufreq (_PSS)", lo, hi));
            }
        }
        None
    };
    if has_epb {
        unsafe { set_energy_perf_bias() };
    }

    // Record this CPU's P-state bounds so the adaptive thermal governor can
    // walk its ceiling down/up at runtime (see `thermal_governor_tick`).
    governor_init_cpu(pstate, has_hwp_epp);

    log_summary_once(|| match pstate {
        Some((mech, (lo, hi, capped))) => info!(
            "power: {} enabled — autonomous P-state {}..={}{}, EPP={:#04x}{}",
            mech.label(),
            lo,
            hi,
            if capped {
                " (noturbo: turbo/boost disabled)"
            } else {
                " (turbo/boost allowed)"
            },
            epp_now(),
            if has_epb { " +EPB" } else { "" },
        ),
        None if other.is_some() => {
            let (name, lo, hi) = other.unwrap();
            info!(
                "power: cpufreq {} — {}..={} MHz{}",
                name,
                lo,
                hi,
                if has_epb { " +EPB" } else { "" },
            )
        }
        None => info!(
            "power: no OS P-state control ({}); left to firmware{}",
            if intel {
                "Intel without HWP"
            } else if amd {
                "AMD without CPPC"
            } else {
                "unknown CPU vendor"
            },
            if has_epb { ", EPB set" } else { "" },
        ),
    });
}

/// One idle period of the calling CPU, with interrupts off on entry: ask the
/// `cpuidle` governor for a state (Linux's `cpuidle_idle_call`), stop the
/// tick if it says so, enter the state, and tell the governor how long the
/// CPU really slept. Without a driver (`cpuidle.off`, `idle=halt`) this is
/// the plain `sti; hlt` it always was; `idle=poll` never halts.
///
/// `seal` arms the idle stack seal around the halt (see `hal_cpu_idle`).
#[inline(never)]
fn idle_period(seal: Option<usize>) {
    use super::intel_idle;
    use x86_64::instructions::interrupts;

    if intel_idle::idle_poll() {
        // `cpu_idle_poll`: interrupts on, spin, back to the caller's loop.
        interrupts::enable();
        core::hint::spin_loop();
        interrupts::disable();
        return;
    }
    let cpu = super::cpu::cpu_id() as usize;
    let no_driver = || {
        // The idle callback already stretched the tick (`timer_idle_enter`).
        intel_idle::halt_sealed(seal);
    };
    if crate::cpuidle::driver().is_none() {
        no_driver();
        return;
    }
    let (timing, armed_before, next_before) = crate::timer::idle_timing();
    let Some(sel) = crate::cpuidle::select(cpu, timing) else {
        no_driver();
        return;
    };
    // `tick_nohz_idle_stop_tick` / `tick_nohz_idle_retain_tick`.
    let armed = if sel.stop_tick && !timing.tick_stopped {
        crate::timer::idle_stop_tick();
        crate::timer::armed_ns()
    } else {
        armed_before
    };
    let start = crate::hal_fn::timer::timer_now().as_nanos() as u64;
    let exit = intel_idle::enter(cpu, &sel, seal);
    let residency = exit.end_ns.saturating_sub(start);
    // `tick_nohz_idle_got_tick`: the wake came when the timer was armed to
    // fire, and what it was armed for was the tick, not a deadline.
    let tick_wakeup = armed != 0 && exit.end_ns >= armed && armed < next_before;
    crate::cpuidle::reflect(cpu, sel.index, residency, exit.poll_time_limit, tick_wakeup);
}

/// Idle the calling CPU until the next interrupt (`wait_for_interrupt`).
/// Restores the caller's interrupt-enable state.
pub(super) fn cpu_idle() {
    use x86_64::instructions::interrupts;

    let was_enabled = interrupts::are_enabled();
    let idle_start = crate::hal_fn::timer::timer_now();
    interrupts::disable();
    crate::kstats::set_cpu_idle(true);
    idle_period(None);
    super::cpufreq::apply_pending();
    crate::kstats::set_cpu_idle(false);
    if was_enabled {
        interrupts::enable();
    }
    let idle_ns = crate::hal_fn::timer::timer_now()
        .checked_sub(idle_start)
        .unwrap_or_default()
        .as_nanos() as u64;
    crate::kstats::note_idle(idle_ns);
}

/// FFI entry used by the scheduler (`PreemptiveScheduler`) to idle the CPU. The
/// scheduler can't depend on `kernel-hal` (that would be circular), so it calls
/// this symbol — the same pattern as the `drivers_*` shims.
///
/// The state comes from `cpuidle` ([`idle_period`]): C1 by HLT where there is
/// no `intel_idle` table, the deeper MWAIT C-states where there is one. A
/// state that would stop the LAPIC timer (deeper than C1 without ARAT) is
/// never registered, because the tickless wake of this kernel rides on that
/// timer: with it stopped the machine hung at boot right after the splash
/// logo, the one time MWAIT was turned on unconditionally. Idle time is
/// still accounted for `/proc/perf/kernel`.
#[no_mangle]
extern "C" fn hal_cpu_idle() {
    use x86_64::instructions::interrupts;

    let was_enabled = interrupts::are_enabled();
    interrupts::disable();
    let start = crate::hal_fn::timer::timer_now();
    crate::kstats::set_cpu_idle(true);
    // Seal the stack window above this frame for the duration of the halt: the
    // wake IRQ verifies it qword-for-qword before anything else runs. Catches
    // the recurring "ret pops 0 after idle" corruption at the moment of wake,
    // with an exact diff of what changed. See trap.rs `IdleSeal`.
    //
    // The anchor local is the seal's base address. A local is at or above this
    // frame's RSP by the SysV ABI, while the return-address pushes of the
    // `call`s below go below it — which is exactly the line between "constant
    // during the halt" and "legitimately rewritten between two wakes". Sealing
    // from the callee's RSP instead captured the outgoing-call slot and a
    // second wake IPI arriving mid-`call idle_stack_unseal` reported that
    // slot's legitimate re-push as corruption (see `idle_stack_seal`'s doc).
    // `idle_period` and the state entry are calls, so their frames and
    // locals are all below the anchor; the seal goes on and off around the
    // halt instruction itself, inside them.
    let seal_anchor: u64 = 0;
    idle_period(Some(&seal_anchor as *const u64 as usize));
    // A policy written from another CPU kicked this one awake to apply it.
    super::cpufreq::apply_pending();
    // Keep the anchor's stack slot alive (and thus stable) across the sealed
    // window — without this the compiler may reuse it for a spill, putting a
    // legitimate write inside the sealed region.
    core::hint::black_box(&seal_anchor);
    crate::kstats::set_cpu_idle(false);
    if was_enabled {
        interrupts::enable();
    }
    let ns = crate::hal_fn::timer::timer_now()
        .checked_sub(start)
        .unwrap_or_default()
        .as_nanos() as u64;
    crate::kstats::note_idle(ns);
}

// ── Thermal-adaptive P-state governor ───────────────────────────────────────
//
// The init-time P-state policy is static: ceiling = base clock, floor = lowest.
// That keeps an idle core cool, but under sustained load the package can still
// climb. This governor closes the loop: each logical CPU samples its own
// temperature ~1 Hz from the timer tick and walks its HWP/CPPC *ceiling* down
// (below base, toward lowest) as it nears TjMax, then back up to base as it
// cools — proactive, gradual throttling that engages before the hardware's hard
// PROCHOT wall and smooths thermal cycling. It never touches C-states or the
// LAPIC (so it can't reintroduce the deep-idle boot hang), and only writes the
// per-CPU request MSR when the chosen ceiling actually changes; the steady-state
// cost is one cheap temperature read per second per core.

/// Master switch. With it off, the static init-time P-state policy stands.
const GOVERNOR_ENABLED: bool = true;
/// Minimum spacing between governor evaluations on a given logical CPU.
const GOV_INTERVAL_NS: u64 = 1_000_000_000; // 1 s
/// Logical CPUs the per-core governor tracks. Cores past this keep their
/// init-time ceiling (no adaptive throttling); the array index just bails.
const GOV_MAX_CPUS: usize = 256;
// The band itself, and how far below the throttle point it sits on Intel,
// live with the arithmetic in `crate::common::cpu_power`.

/// P-state mechanism in use: 0 = none, 1 = Intel HWP, 2 = AMD CPPC.
static GOV_MECH: AtomicU8 = AtomicU8::new(0);
/// Whether the HWP request carries an EPP field (mirrors `enable_hwp`).
static GOV_HAS_EPP: AtomicBool = AtomicBool::new(false);

// Per-logical-CPU state. Separate atomic arrays avoid a non-`Copy` struct-array
// initializer in a `static`.
static GOV_VALID: [AtomicBool; GOV_MAX_CPUS] = [const { AtomicBool::new(false) }; GOV_MAX_CPUS];
static GOV_LOWEST: [AtomicU8; GOV_MAX_CPUS] = [const { AtomicU8::new(0) }; GOV_MAX_CPUS];
/// The normal (init-time) ceiling — base clock when turbo is capped.
static GOV_CEIL_MAX: [AtomicU8; GOV_MAX_CPUS] = [const { AtomicU8::new(0) }; GOV_MAX_CPUS];
/// The currently programmed ceiling (GOV_LOWEST ..= GOV_CEIL_MAX).
static GOV_CEILING: [AtomicU8; GOV_MAX_CPUS] = [const { AtomicU8::new(0) }; GOV_MAX_CPUS];
static GOV_LAST_NS: [AtomicU64; GOV_MAX_CPUS] = [const { AtomicU64::new(0) }; GOV_MAX_CPUS];
static GOV_THROTTLED: [AtomicBool; GOV_MAX_CPUS] = [const { AtomicBool::new(false) }; GOV_MAX_CPUS];

/// Record the calling CPU's P-state bounds so the governor can scale its
/// ceiling. Called once per logical CPU from `init`, after HWP/CPPC is set.
fn governor_init_cpu(pstate: Option<(PStateMech, (u8, u8, bool))>, has_epp: bool) {
    let (mech, (lowest, max, _capped)) = match pstate {
        Some(p) => p,
        None => return, // no OS P-state control → governor inert
    };
    let cpu = lock::current_cpu_id() as usize;
    if cpu < GOV_MAX_CPUS {
        GOV_LOWEST[cpu].store(lowest, Ordering::Relaxed);
        GOV_CEIL_MAX[cpu].store(max, Ordering::Relaxed);
        GOV_CEILING[cpu].store(max, Ordering::Relaxed);
        GOV_LAST_NS[cpu].store(0, Ordering::Relaxed);
        GOV_THROTTLED[cpu].store(false, Ordering::Relaxed);
        GOV_VALID[cpu].store(true, Ordering::Release);
    }
    GOV_HAS_EPP.store(has_epp, Ordering::Relaxed);
    GOV_MECH.store(
        match mech {
            PStateMech::IntelHwp => 1,
            PStateMech::AmdCppc => 2,
        },
        Ordering::Release,
    );
}

/// `(cool_mc, hot_mc)` governor hysteresis band for the running vendor.
fn governor_band_mc() -> (i32, i32) {
    if is_intel() {
        // Reached only after `governor_temperature_mc` returned a reading,
        // which is what gates `MSR_TEMPERATURE_TARGET` on the digital sensor
        // being there at all.
        cpu_power::intel_band_mc(unsafe { intel_tjmax_c() })
    } else {
        (cpu_power::AMD_COOL_MC, cpu_power::AMD_HOT_MC)
    }
}

/// Non-blocking temperature read for the governor (timer-IRQ context).
fn governor_temperature_mc() -> Option<i32> {
    // The same reason `cpu_temperature_mc` skips it: a VM can advertise the
    // sensor without implementing the MSR behind it, and reading it would #GP.
    // `init` already refuses to arm anything under a hypervisor, so today this
    // cannot be reached there -- it is written here too because the two are
    // one question with one answer, and the guard belongs beside the read.
    if hypervisor_present() {
        return None;
    }
    if is_intel() {
        intel_temperature_mc()
    } else if is_amd() {
        amd_temperature_mc_try()
    } else {
        None
    }
}

/// The thermal governor's ceiling on `cpu`, for the `cpufreq` policy to
/// hold its maximum under; 255 (none) before the governor knows the CPU.
pub(super) fn thermal_ceiling(cpu: usize) -> u8 {
    if cpu < GOV_MAX_CPUS && GOV_VALID[cpu].load(Ordering::Acquire) {
        GOV_CEILING[cpu].load(Ordering::Relaxed)
    } else {
        u8::MAX
    }
}

/// One adaptive-governor step for the calling CPU. Cheap and self-rate-limited
/// to `GOV_INTERVAL_NS`, so it is safe to call from every timer tick. No-ops
/// under a hypervisor or where no OS P-state control was enabled.
pub(crate) fn thermal_governor_tick() {
    if !GOVERNOR_ENABLED {
        return;
    }
    let mech = GOV_MECH.load(Ordering::Acquire);
    if mech == 0 {
        return; // no P-state control (or pre-init / hypervisor)
    }
    let cpu = lock::current_cpu_id() as usize;
    if cpu >= GOV_MAX_CPUS || !GOV_VALID[cpu].load(Ordering::Acquire) {
        return;
    }

    // Self-rate-limit. This slot is only ever touched by its own CPU, and a
    // timer tick can't re-enter itself, so a plain load/store is race-free.
    let now = crate::hal_fn::timer::timer_now().as_nanos() as u64;
    if now.wrapping_sub(GOV_LAST_NS[cpu].load(Ordering::Relaxed)) < GOV_INTERVAL_NS {
        return;
    }
    GOV_LAST_NS[cpu].store(now, Ordering::Relaxed);

    let lowest = GOV_LOWEST[cpu].load(Ordering::Relaxed);
    let ceil_max = GOV_CEIL_MAX[cpu].load(Ordering::Relaxed);
    if ceil_max <= lowest {
        return; // no room to scale
    }
    let temp = match governor_temperature_mc() {
        Some(t) => t,
        None => return,
    };
    let ceiling = GOV_CEILING[cpu].load(Ordering::Relaxed);
    let new_ceiling =
        match cpu_power::next_ceiling(temp, governor_band_mc(), ceiling, lowest, ceil_max) {
            Some(c) => c,
            None => return, // inside the band, or already at the end
        };

    // The policy writes the request: its own limits and preference, held
    // under the new ceiling.
    GOV_CEILING[cpu].store(new_ceiling, Ordering::Relaxed);
    super::cpufreq::program(cpu);
    super::cpufreq::sugov_sync(cpu);

    let now_throttled = new_ceiling < ceil_max;
    let was_throttled = GOV_THROTTLED[cpu].swap(now_throttled, Ordering::Relaxed);
    if now_throttled != was_throttled {
        info!(
            "power: cpu{} thermal governor {} — ceiling {}/{} (~{}.{} C)",
            cpu,
            if now_throttled {
                "throttling"
            } else {
                "released"
            },
            new_ceiling,
            ceil_max,
            temp / 1000,
            (temp % 1000).abs() / 100,
        );
    }
}

/// Adaptive-governor summary for `/proc/perf`: `(throttled core count, cpu0's
/// current ceiling, cpu0's base ceiling)`, or `None` when the governor is inert.
pub(crate) fn governor_summary() -> Option<(u32, u8, u8)> {
    if GOV_MECH.load(Ordering::Acquire) == 0 || !GOV_VALID[0].load(Ordering::Acquire) {
        return None;
    }
    let throttled = (0..GOV_MAX_CPUS)
        .filter(|&c| {
            GOV_VALID[c].load(Ordering::Relaxed) && GOV_THROTTLED[c].load(Ordering::Relaxed)
        })
        .count() as u32;
    Some((
        throttled,
        GOV_CEILING[0].load(Ordering::Relaxed),
        GOV_CEIL_MAX[0].load(Ordering::Relaxed),
    ))
}

/// Run `f` only on the first CPU to reach it; the APs run identical hardware, so
/// the summary need only be logged once.
fn log_summary_once(f: impl FnOnce()) {
    if SUMMARY_LOGGED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        f();
    }
}
