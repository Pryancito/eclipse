//! The CPU frequency model of Linux's `cpufreq` core and its x86 drivers,
//! without the hardware: `intel_pstate` (active, with HWP or with the old
//! `IA32_PERF_CTL` ratios), `intel_cpufreq` (its passive mode),
//! `amd-pstate-epp` / `amd-pstate` (active, passive, guided) and
//! `acpi-cpufreq` (the ACPI `_PSS` table). It holds the policy each CPU runs
//! under, the global switches of `/sys/devices/system/cpu/intel_pstate/` and
//! `amd_pstate/`, the governors, the energy-performance preference names, the
//! conversion between the hardware's performance units and kHz, the request
//! each driver writes, Linux's own `powersave` algorithm for `intel_pstate`
//! without HWP, its `hwp_dynamic_boost`, and the "current frequency" Linux
//! computes from APERF/MPERF.
//!
//! What this file decides, the architecture writes into the MSRs; what
//! userspace reads and writes under `/sys/devices/system/cpu/` is this,
//! formatted the way Linux formats it.
//!
//! References (Linux 6.12): `drivers/cpufreq/cpufreq.c`, `freq_table.c`,
//! `intel_pstate.c` (`intel_pstate_update_perf_limits`,
//! `intel_pstate_hwp_set`, `intel_cpufreq_target`, `get_target_pstate`,
//! `intel_pstate_hwp_boost_up/down`, `store_no_turbo`, `store_max_perf_pct`,
//! `store_min_perf_pct`, `show_turbo_pct`, `show_num_pstates`),
//! `amd-pstate.c` (`amd_pstate_update`, the EPP strings and values, the
//! `amd_pstate_*` attributes), `acpi-cpufreq.c` (`acpi_cpufreq_cpu_init`),
//! `arch/x86/kernel/cpu/aperfmperf.c`, and
//! Documentation/admin-guide/pm/{cpufreq,intel_pstate,amd-pstate}.rst.

use crate::common::cpu_power::PerfCaps;

// ── drivers ──────────────────────────────────────────────────────────────────

/// The driver a policy is under, as `scaling_driver` names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Driver {
    /// `intel_pstate` in active mode: HWP, or `IA32_PERF_CTL` without it.
    IntelPstate,
    /// `intel_pstate` in passive mode.
    IntelCpufreq,
    /// `amd-pstate` in active mode (CPPC autonomous, EPP).
    AmdPstateEpp,
    /// `amd-pstate` in passive or guided mode.
    AmdPstate,
    /// `acpi-cpufreq`: the `_PSS` table through `IA32_PERF_CTL` or
    /// `MSR_AMD_PERF_CTL`.
    AcpiCpufreq,
}

impl Driver {
    pub fn name(self) -> &'static str {
        match self {
            Driver::IntelPstate => "intel_pstate",
            Driver::IntelCpufreq => "intel_cpufreq",
            Driver::AmdPstateEpp => "amd-pstate-epp",
            Driver::AmdPstate => "amd-pstate",
            Driver::AcpiCpufreq => "acpi-cpufreq",
        }
    }

    /// A driver with its own `setpolicy` (active mode): it offers only the
    /// `performance` and `powersave` policies and chooses the frequency
    /// itself (or lets the hardware do it). The others take a target from a
    /// generic governor.
    pub fn setpolicy(self) -> bool {
        matches!(self, Driver::IntelPstate | Driver::AmdPstateEpp)
    }

    pub fn is_amd(self) -> bool {
        matches!(self, Driver::AmdPstateEpp | Driver::AmdPstate)
    }

    pub fn is_intel(self) -> bool {
        matches!(self, Driver::IntelPstate | Driver::IntelCpufreq)
    }

    /// `scaling_available_governors`. A `setpolicy` driver lists its two
    /// policies; the others list every registered governor, in the order
    /// Linux registers the ones built here (`schedutil` last).
    pub fn available_governors(self) -> &'static str {
        if self.setpolicy() {
            "performance powersave"
        } else {
            "userspace powersave performance schedutil"
        }
    }

    /// The governor a fresh policy starts with. `intel_pstate` and
    /// `amd-pstate-epp` start with `powersave`; a generic driver starts with
    /// `CONFIG_CPU_FREQ_DEFAULT_GOV`, which is `schedutil` where the kernel
    /// has it (`CPU_FREQ_DEFAULT_GOV_SCHEDUTIL`, the default when SMP).
    pub fn default_governor(self) -> Governor {
        if self.setpolicy() {
            Governor::Powersave
        } else {
            Governor::Schedutil
        }
    }

    /// `cpuinfo_transition_latency` in ns where it is a constant:
    /// `CPUFREQ_ETERNAL` is never shown; the active drivers leave 0,
    /// `intel_cpufreq` sets `INTEL_CPUFREQ_TRANSITION_LATENCY` and
    /// `amd-pstate` `AMD_PSTATE_TRANSITION_LATENCY`. `acpi-cpufreq` takes it
    /// from `_PSS`.
    pub fn transition_latency_ns(self) -> u32 {
        match self {
            Driver::IntelCpufreq => 20_000,
            Driver::AmdPstate => 20_000,
            _ => 0,
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            Driver::IntelPstate => 1,
            Driver::IntelCpufreq => 2,
            Driver::AmdPstateEpp => 3,
            Driver::AmdPstate => 4,
            Driver::AcpiCpufreq => 5,
        }
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Driver::IntelPstate,
            2 => Driver::IntelCpufreq,
            3 => Driver::AmdPstateEpp,
            4 => Driver::AmdPstate,
            5 => Driver::AcpiCpufreq,
            _ => return None,
        })
    }
}

// ── governors ────────────────────────────────────────────────────────────────

/// A policy's governor. Under a `setpolicy` driver only the first two
/// exist, and they are not frequency choosers: the driver or the hardware
/// chooses, and `performance` only forces the preference to 0 (HWP/CPPC) or
/// the ratio to the top (`IA32_PERF_CTL`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Governor {
    Performance,
    Powersave,
    /// The generic `userspace` governor: `scaling_setspeed` sets the target.
    Userspace,
    /// `schedutil`: the scheduler's utilization chooses the frequency
    /// (`kernel_hal::schedutil`), through the driver's fast switch or
    /// `adjust_perf`.
    Schedutil,
}

impl Governor {
    pub fn name(self) -> &'static str {
        match self {
            Governor::Performance => "performance",
            Governor::Powersave => "powersave",
            Governor::Userspace => "userspace",
            Governor::Schedutil => "schedutil",
        }
    }

    /// What a write to `scaling_governor` names under `driver`, or `None`
    /// (Linux answers `-EINVAL`). Trailing newline and spaces are what
    /// `echo` adds.
    pub fn parse(s: &str, driver: Driver) -> Option<Self> {
        let g = match s.trim() {
            "performance" => Governor::Performance,
            "powersave" => Governor::Powersave,
            "userspace" => Governor::Userspace,
            "schedutil" => Governor::Schedutil,
            _ => return None,
        };
        if driver.setpolicy() && matches!(g, Governor::Userspace | Governor::Schedutil) {
            return None;
        }
        Some(g)
    }
}

// ── energy_performance_preference ────────────────────────────────────────────

/// `HWP_EPP_PERFORMANCE`, `HWP_EPP_BALANCE_PERFORMANCE`,
/// `HWP_EPP_BALANCE_POWERSAVE`, `HWP_EPP_POWERSAVE`.
pub const EPP_PERFORMANCE: u8 = 0x00;
pub const EPP_BALANCE_PERFORMANCE: u8 = 0x80;
pub const EPP_BALANCE_POWER: u8 = 0xC0;
pub const EPP_POWER: u8 = 0xFF;
/// `AMD_CPPC_EPP_BALANCE_POWERSAVE`: AMD's `balance_power` is one lower.
pub const AMD_EPP_BALANCE_POWER: u8 = 0xBF;

/// `energy_performance_available_preferences`, in Linux's order.
pub const AVAILABLE_PREFERENCES: &str =
    "default performance balance_performance balance_power power";

fn balance_power(amd: bool) -> u8 {
    if amd {
        AMD_EPP_BALANCE_POWER
    } else {
        EPP_BALANCE_POWER
    }
}

/// What a write to `energy_performance_preference` asks for: one of the
/// names, `default` (the value the CPU came up with), or -- on Intel only,
/// since 5.13 -- a raw 0..=255. `None` is `-EINVAL`.
pub fn parse_epp(s: &str, epp_default: u8, amd: bool) -> Option<u8> {
    match s.trim() {
        "default" => Some(epp_default),
        "performance" => Some(EPP_PERFORMANCE),
        "balance_performance" => Some(EPP_BALANCE_PERFORMANCE),
        "balance_power" => Some(balance_power(amd)),
        "power" => Some(EPP_POWER),
        _ if amd => None,
        n => n.parse::<u16>().ok().filter(|&v| v <= 255).map(|v| v as u8),
    }
}

/// How `show_energy_performance_preference` prints a value: its name when
/// it is one of the four, else the number.
pub fn epp_text(epp: u8, amd: bool) -> alloc::string::String {
    match epp {
        EPP_PERFORMANCE => "performance".into(),
        EPP_BALANCE_PERFORMANCE => "balance_performance".into(),
        EPP_POWER => "power".into(),
        n if n == balance_power(amd) => "balance_power".into(),
        n => alloc::format!("{}", n),
    }
}

/// The preference a policy starts with: the one in the request register
/// once HWP is on, before the kernel writes it (`intel_pstate_hwp_enable`:
/// `cpu->epp_default = intel_pstate_get_epp(cpu, 0)`). Firmware usually
/// leaves the architectural reset value there, `balance_performance`.
pub fn initial_epp(firmware_epp: u8) -> u8 {
    firmware_epp
}

// ── performance units and kHz ────────────────────────────────────────────────

/// kHz per performance unit on a part whose units are ratios of the 100 MHz
/// bus clock: every non-hybrid Intel core, and the E-cores of hybrid ones.
pub const PERF_CTL_SCALING: u32 = 100_000;

/// The hybrid P-core factor `intel_pstate` uses for a model
/// (`hybrid_scaling_factor`): Alder Lake and Raptor Lake 78741 (the
/// default), Meteor Lake 80000, Lunar Lake 86957.
pub fn hybrid_pcore_scaling(family: u32, model: u32) -> u32 {
    if family != 6 {
        return 78_741;
    }
    match model {
        0xAA | 0xAC => 80_000, // Meteor Lake
        0xBD => 86_957,        // Lunar Lake
        _ => 78_741,
    }
}

/// How a CPU's performance units map to kHz.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PerfScale {
    /// kHz per unit (Intel).
    pub khz_per_unit: u32,
    /// `amd-pstate`'s linear map instead: `nominal_khz * perf /
    /// nominal_perf`, without the 100 MHz rounding of Intel's hybrid cores.
    /// 0 on Intel.
    pub nominal_perf: u8,
    pub nominal_khz: u32,
}

impl PerfScale {
    /// Intel's units: `khz` per unit.
    pub const fn per_unit(khz: u32) -> Self {
        PerfScale {
            khz_per_unit: khz,
            nominal_perf: 0,
            nominal_khz: 0,
        }
    }

    /// AMD's: the nominal point's frequency and units.
    pub const fn nominal(khz: u32, perf: u8) -> Self {
        PerfScale {
            khz_per_unit: 0,
            nominal_perf: perf,
            nominal_khz: khz,
        }
    }

    /// `intel_pstate`'s `hwp_perf_to_freq`-style conversion: units times the
    /// factor, rounded down to whole 100 MHz when the factor is not exactly
    /// 100 MHz (the hybrid case), so `cpuinfo_max_freq` reads 5000000 and
    /// not 5039424. AMD's is `perf_to_freq`.
    pub fn perf_to_khz(self, perf: u8) -> u32 {
        if self.nominal_perf != 0 {
            return (self.nominal_khz as u64 * perf as u64 / self.nominal_perf as u64) as u32;
        }
        let khz = perf as u32 * self.khz_per_unit;
        if self.khz_per_unit == PERF_CTL_SCALING {
            khz
        } else {
            khz - khz % PERF_CTL_SCALING
        }
    }

    /// `intel_pstate_freq_to_hwp`: the smallest unit at or above `khz`, so a
    /// limit written as a frequency is never tighter than asked
    /// (`CPUFREQ_RELATION_L`).
    pub fn khz_to_perf(self, khz: u32) -> u8 {
        if self.nominal_perf != 0 {
            if self.nominal_khz == 0 {
                return 0;
            }
            return (khz as u64 * self.nominal_perf as u64)
                .div_ceil(self.nominal_khz as u64)
                .min(255) as u8;
        }
        if self.khz_per_unit == 0 {
            return 0;
        }
        khz.div_ceil(self.khz_per_unit).min(255) as u8
    }

    /// The largest unit at or below `khz` (`CPUFREQ_RELATION_H`).
    pub fn khz_to_perf_floor(self, khz: u32) -> u8 {
        if self.nominal_perf != 0 {
            if self.nominal_khz == 0 {
                return 0;
            }
            return (khz as u64 * self.nominal_perf as u64 / self.nominal_khz as u64).min(255)
                as u8;
        }
        if self.khz_per_unit == 0 {
            return 0;
        }
        (khz / self.khz_per_unit).min(255) as u8
    }
}

// ── the ACPI _PSS table ──────────────────────────────────────────────────────

/// One valid `_PSS` state as `acpi-cpufreq` keeps it in its frequency
/// table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PState {
    pub khz: u32,
    /// `Control`: what goes in the control MSR.
    pub control: u64,
    /// `TransitionLatency` in µs.
    pub latency_us: u32,
}

/// `acpi_cpufreq_cpu_init`'s frequency table from the raw `_PSS` states
/// (`CoreFrequency` in MHz, `Control`, `TransitionLatency`): a state whose
/// frequency is not strictly below the last kept one is skipped, as are
/// zero frequencies, so the table is strictly descending.
pub fn pss_table(raw: &[(u32, u64, u32)]) -> alloc::vec::Vec<PState> {
    let mut out: alloc::vec::Vec<PState> = alloc::vec::Vec::new();
    for &(mhz, control, latency_us) in raw {
        if mhz == 0 {
            continue;
        }
        let khz = mhz.saturating_mul(1000);
        if let Some(last) = out.last() {
            if khz >= last.khz {
                continue;
            }
        }
        out.push(PState {
            khz,
            control,
            latency_us,
        });
    }
    out
}

// ── one CPU's policy ─────────────────────────────────────────────────────────

/// What the frequency QoS holds for `scaling_min_freq` when nobody asked:
/// `FREQ_QOS_MIN_DEFAULT_VALUE`.
pub const NO_MIN_REQUEST: u32 = 0;
/// `FREQ_QOS_MAX_DEFAULT_VALUE`.
pub const NO_MAX_REQUEST: u32 = u32::MAX;

/// What one CPU's `policyN` holds: the driver, the hardware's bounds, the
/// user's requests (kept as written, the way the frequency QoS keeps them,
/// so turning turbo back on gives back the whole range), the governor and
/// the preference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    pub driver: Driver,
    pub caps: PerfCaps,
    pub scale: PerfScale,
    /// AMD `lowest_nonlinear_perf` (CAP1[15:8]); 0 elsewhere.
    pub nonlinear: u8,
    /// `acpi-cpufreq`'s frequency table; empty for the other drivers.
    pub table: &'static [PState],
    /// The top of the range is the guaranteed point: `intel_pstate`'s
    /// global `no_turbo`, or `amd-pstate` with `boost` off.
    pub no_turbo: bool,
    /// The policy's `boost` (drivers with `set_boost`: `amd-pstate*`,
    /// `acpi-cpufreq`).
    pub boost: bool,
    /// `scaling_min_freq` / `scaling_max_freq` as written, in kHz.
    pub min_req_khz: u32,
    pub max_req_khz: u32,
    pub governor: Governor,
    /// The `userspace` governor's speed.
    pub setspeed_khz: u32,
    /// `energy_performance_preference` under powersave.
    pub epp: u8,
    /// What `default` means for this CPU.
    pub epp_default: u8,
    /// The request word carries a preference at all (CPUID.06H:EAX[10] on
    /// Intel; always on AMD's EPP mode).
    pub has_epp: bool,
    /// `intel_pstate`'s global `max_perf_pct` / `min_perf_pct`.
    pub max_pct: u8,
    pub min_pct: u8,
}

/// What a HWP/CPPC request word carries, in units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub min: u8,
    pub max: u8,
    /// 0: the hardware chooses inside [min, max].
    pub desired: u8,
    pub epp: u8,
}

/// The two ways a generic governor rounds a target onto a table
/// (`CPUFREQ_RELATION_L`: lowest at or above; `CPUFREQ_RELATION_H`: highest
/// at or below).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relation {
    L,
    H,
}

impl Policy {
    /// A fresh policy over the whole range, as `cpufreq_online` makes one.
    pub fn new(
        driver: Driver,
        caps: PerfCaps,
        scale: PerfScale,
        no_turbo: bool,
        firmware_epp: u8,
        has_epp: bool,
    ) -> Self {
        Policy {
            driver,
            caps,
            scale,
            nonlinear: 0,
            table: &[],
            no_turbo,
            boost: !no_turbo,
            min_req_khz: NO_MIN_REQUEST,
            max_req_khz: NO_MAX_REQUEST,
            governor: driver.default_governor(),
            setspeed_khz: 0,
            epp: initial_epp(firmware_epp),
            epp_default: initial_epp(firmware_epp),
            has_epp,
            max_pct: 100,
            min_pct: 0,
        }
    }

    /// `amd-pstate`'s starting minimum since 6.12: the lowest non-linear
    /// frequency, below which the part saves no more power per cycle.
    pub fn with_amd_nonlinear(mut self, nonlinear: u8) -> Self {
        self.nonlinear = nonlinear;
        if nonlinear > self.caps.lowest {
            self.min_req_khz = self.scale.perf_to_khz(nonlinear);
        }
        self
    }

    pub fn with_table(mut self, table: &'static [PState]) -> Self {
        self.table = table;
        self
    }

    /// `cpuinfo_min_freq`.
    pub fn cpuinfo_min_khz(&self) -> u32 {
        match self.table.iter().map(|s| s.khz).min() {
            Some(k) => k,
            None => self.scale.perf_to_khz(self.caps.lowest),
        }
    }

    /// `cpuinfo_max_freq`: the turbo top, or the guaranteed point without
    /// turbo.
    pub fn cpuinfo_max_khz(&self) -> u32 {
        match self.table.iter().map(|s| s.khz).max() {
            Some(k) => k,
            None => self.scale.perf_to_khz(self.top_perf()),
        }
    }

    /// `base_frequency`: the guaranteed point.
    pub fn base_khz(&self) -> u32 {
        self.scale.perf_to_khz(self.caps.base)
    }

    /// The highest unit the request may name: turbo, or the guaranteed
    /// point when turbo is off.
    pub fn top_perf(&self) -> u8 {
        if self.no_turbo && self.caps.base >= self.caps.lowest && self.caps.base > 0 {
            self.caps.base
        } else {
            self.caps.highest
        }
    }

    /// `intel_cpufreq` turns the global percentages into frequency QoS
    /// requests of every policy (`update_qos_requests`):
    /// `DIV_ROUND_UP(turbo_freq * pct, 100)`.
    fn pct_qos(&self) -> Option<(u32, u32)> {
        if self.driver != Driver::IntelCpufreq {
            return None;
        }
        let turbo = self.scale.perf_to_khz(self.caps.highest) as u64;
        let f = |pct: u8| (turbo * pct as u64).div_ceil(100) as u32;
        Some((f(self.min_pct), f(self.max_pct)))
    }

    /// `policy->max`: the tightest maximum request, inside the hardware's
    /// range.
    pub fn max_khz(&self) -> u32 {
        let mut req = self.max_req_khz;
        if let Some((_, pmax)) = self.pct_qos() {
            req = req.min(pmax);
        }
        let mut max = req.clamp(self.cpuinfo_min_khz(), self.cpuinfo_max_khz());
        // `cpufreq_frequency_table_verify`: at least one table frequency must
        // lie in [min, max]; if none does, the maximum moves up to the next.
        if !self.table.is_empty() {
            let min = self.raw_min_khz().min(max);
            if !self.table.iter().any(|s| s.khz >= min && s.khz <= max) {
                if let Some(next) = self.table.iter().map(|s| s.khz).filter(|&k| k > max).min() {
                    max = next;
                }
            }
        }
        max
    }

    fn raw_min_khz(&self) -> u32 {
        let mut req = self.min_req_khz;
        if let Some((pmin, _)) = self.pct_qos() {
            req = req.max(pmin);
        }
        req.clamp(self.cpuinfo_min_khz(), self.cpuinfo_max_khz())
    }

    /// `policy->min`: the highest minimum request, inside the
    /// hardware's range and never above the maximum.
    pub fn min_khz(&self) -> u32 {
        self.raw_min_khz().min(self.max_khz())
    }

    /// The policy's limits in units (`intel_pstate_update_perf_limits`):
    /// `intel_pstate` in active mode also holds them inside the global
    /// percentages of the turbo point; the others take the policy's.
    pub fn perf_limits(&self) -> (u8, u8) {
        let top = self.top_perf();
        let lo = self.caps.lowest;
        let max_policy = self.scale.khz_to_perf(self.max_khz()).clamp(lo, top);
        let min_policy = self.scale.khz_to_perf(self.min_khz()).clamp(lo, top);
        if self.driver != Driver::IntelPstate {
            return (min_policy.min(max_policy), max_policy);
        }
        let turbo = self.caps.highest as u32;
        let global_max = (turbo * self.max_pct as u32).div_ceil(100).min(255) as u8;
        let global_min =
            ((turbo * self.min_pct as u32).div_ceil(100).min(255) as u8).min(global_max);
        let mut min = min_policy.max(global_min).min(max_policy);
        let max = max_policy.min(global_max).max(min_policy);
        min = min.min(max);
        (min.clamp(lo, top), max.clamp(lo, top))
    }

    /// What a generic governor asks for, in kHz: `performance` the maximum
    /// (`CPUFREQ_RELATION_H`), `powersave` the minimum (`_L`), `userspace`
    /// its speed (`_L`), all inside the policy's limits.
    pub fn governor_target(&self) -> (u32, Relation) {
        let (min, max) = (self.min_khz(), self.max_khz());
        match self.governor {
            Governor::Performance => (max, Relation::H),
            Governor::Powersave => (min, Relation::L),
            Governor::Userspace => (self.setspeed_khz.clamp(min, max), Relation::L),
            // Before schedutil's first update (`sugov_start` sets nothing),
            // and when the policy is written again before the next one: the
            // top, so a write never leaves the CPU slow until the governor
            // runs (it runs at the next tick at the latest).
            Governor::Schedutil => (max, Relation::H),
        }
    }

    /// A target frequency in units, rounded the way `relation` says and held
    /// inside the policy's limits (`intel_cpufreq_update_pstate`).
    pub fn target_perf(&self, khz: u32, relation: Relation) -> u8 {
        let (min, max) = self.perf_limits();
        let p = match relation {
            Relation::L => self.scale.khz_to_perf(khz),
            Relation::H => self.scale.khz_to_perf_floor(khz),
        };
        p.clamp(min, max)
    }

    /// The preference the request carries. Active: 0 under performance
    /// (`intel_pstate_hwp_set`: `epp = HWP_EPP_PERFORMANCE`), the policy's
    /// own under powersave. Passive `intel_cpufreq` keeps the policy's
    /// own; passive `amd-pstate` none. Nothing when the part has no field.
    pub fn request_epp(&self) -> u8 {
        if !self.has_epp {
            return 0;
        }
        match self.driver {
            Driver::IntelPstate | Driver::AmdPstateEpp => match self.governor {
                Governor::Performance => EPP_PERFORMANCE,
                _ => self.epp,
            },
            Driver::IntelCpufreq => self.epp,
            _ => 0,
        }
    }

    /// The HWP/CPPC request: active drivers let the hardware choose inside
    /// the limits; `intel_cpufreq` raises the minimum to the target
    /// (`intel_cpufreq_hwp_update`); `amd-pstate` names it as Desired
    /// (`amd_pstate_update`). `target` is a fast-switch target in kHz
    /// (schedutil) or `None` for the governor's own. The maximum is also held
    /// under `ceiling` -- the thermal governor's, which stays the kernel's
    /// own -- and the minimum is raised to `boost_min` (`hwp_dynamic_boost`)
    /// but never past the maximum.
    pub fn request(&self, ceiling: u8, boost_min: u8, target: Option<u32>) -> Request {
        let (mut min, mut max) = self.perf_limits();
        let mut desired = 0;
        if !self.driver.setpolicy() {
            let (khz, rel) = match target {
                Some(k) => (k, Relation::L),
                None => self.governor_target(),
            };
            let t = self.target_perf(khz, rel);
            match self.driver {
                Driver::IntelCpufreq => min = t,
                _ => desired = t,
            }
        } else if self.driver == Driver::IntelPstate {
            min = min.max(boost_min);
        }
        let ceiling = ceiling.max(self.caps.lowest);
        max = max.min(ceiling);
        min = min.min(max);
        if desired != 0 {
            desired = desired.clamp(min, max);
        }
        Request {
            min,
            max,
            desired,
            epp: self.request_epp(),
        }
    }

    /// schedutil's `adjust_perf` path (`intel_cpufreq_adjust_perf` with HWP,
    /// `amd_pstate_adjust_perf`): the utilization-derived minimum and target
    /// over `capacity`, scaled onto the top unit and held inside the policy.
    /// `intel_cpufreq` names both minimum and Desired; `amd-pstate` in guided
    /// mode raises the minimum to the target and lets the hardware choose
    /// (Desired 0). `None` for a driver without the callback.
    pub fn adjust_perf(
        &self,
        min_perf: u64,
        target_perf: u64,
        capacity: u64,
        guided: bool,
        ceiling: u8,
    ) -> Option<Request> {
        let scale = |cap: u8, v: u64| -> u8 {
            if v < capacity && capacity != 0 {
                (cap as u64 * v).div_ceil(capacity).min(255) as u8
            } else {
                cap
            }
        };
        let (lim_min, lim_max) = self.perf_limits();
        let (min, max, desired) = match self.driver {
            Driver::IntelCpufreq => {
                let cap = self.top_perf();
                let mut min = scale(cap, min_perf).max(self.caps.lowest).max(lim_min);
                min = min.min(lim_max);
                let max = cap.min(lim_max).max(min);
                (min, max, scale(cap, target_perf).clamp(min, max))
            }
            Driver::AmdPstate => {
                let cap = self.caps.highest;
                let mut min = if min_perf < capacity {
                    scale(cap, min_perf)
                } else {
                    cap
                };
                min = min.max(self.caps.lowest).max(self.nonlinear);
                let max = cap.max(min);
                // `amd_pstate_update`: the policy's limits, and the nominal
                // point when boost is off.
                let max = max.clamp(lim_min, lim_max).min(self.top_perf());
                let min = min.clamp(lim_min, lim_max).min(max);
                let des = scale(cap, target_perf).clamp(min, max);
                if guided {
                    (des, max, 0)
                } else {
                    (min, max, des)
                }
            }
            _ => return None,
        };
        let ceiling = ceiling.max(self.caps.lowest);
        let max = max.min(ceiling);
        let min = min.min(max);
        let desired = if desired == 0 { 0 } else { desired.min(max) };
        Some(Request {
            min,
            max,
            desired,
            epp: self.request_epp(),
        })
    }

    /// `acpi-cpufreq`'s choice: the table entry for the governor's target
    /// (`cpufreq_frequency_table_target`), or `None` without a table.
    pub fn table_target(&self, target: Option<u32>) -> Option<PState> {
        let (khz, rel) = match target {
            Some(k) => (k, Relation::L),
            None => self.governor_target(),
        };
        let (min, max) = (self.min_khz(), self.max_khz());
        let inside = self.table.iter().filter(|s| s.khz >= min && s.khz <= max);
        let pick = match rel {
            Relation::L => inside
                .clone()
                .filter(|s| s.khz >= khz)
                .min_by_key(|s| s.khz)
                .or_else(|| inside.clone().max_by_key(|s| s.khz)),
            Relation::H => inside
                .clone()
                .filter(|s| s.khz <= khz)
                .max_by_key(|s| s.khz)
                .or_else(|| inside.clone().min_by_key(|s| s.khz)),
        };
        pick.copied()
    }

    /// `cpuinfo_transition_latency` in ns.
    pub fn transition_latency_ns(&self) -> u32 {
        match self.table.iter().map(|s| s.latency_us).max() {
            Some(us) if self.driver == Driver::AcpiCpufreq => us.saturating_mul(1000),
            _ => self.driver.transition_latency_ns(),
        }
    }
}

/// A write to one of a policy's files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    Governor(Governor),
    MinKhz(u32),
    MaxKhz(u32),
    Epp(u8),
    Setspeed(u32),
    Boost(bool),
}

/// Why a write was refused, as Linux's errno.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetError {
    /// `-EBUSY`: a preference other than `performance` under the
    /// performance governor; `status=off` once HWP is on.
    Busy,
    /// `-EOPNOTSUPP`: the part has no preference field.
    NotSupported,
    /// `-EINVAL`.
    Invalid,
    /// `-EPERM`: turbo back on when firmware turned it off.
    Perm,
    /// `-EAGAIN`: a global switch of a driver that is off.
    Again,
}

impl Policy {
    /// Apply one write the way the matching `store_*` does.
    pub fn apply(&mut self, s: Setting) -> Result<(), SetError> {
        match s {
            Setting::Governor(g) => {
                if self.driver.setpolicy() && matches!(g, Governor::Userspace | Governor::Schedutil)
                {
                    return Err(SetError::Invalid);
                }
                // `cpufreq_userspace_policy_start`: the speed starts at the
                // current frequency; the closest the model has is the target.
                if g == Governor::Userspace && self.governor != Governor::Userspace {
                    self.setspeed_khz = self.governor_target().0;
                }
                self.governor = g;
            }
            Setting::MinKhz(k) => self.min_req_khz = k,
            Setting::MaxKhz(k) => self.max_req_khz = k,
            Setting::Epp(e) => {
                if !self.has_epp
                    || !matches!(
                        self.driver,
                        Driver::IntelPstate | Driver::IntelCpufreq | Driver::AmdPstateEpp
                    )
                {
                    return Err(SetError::NotSupported);
                }
                if self.driver.setpolicy()
                    && self.governor == Governor::Performance
                    && e != EPP_PERFORMANCE
                {
                    return Err(SetError::Busy);
                }
                self.epp = e;
            }
            // `store_scaling_setspeed`: only the `userspace` governor has one.
            Setting::Setspeed(k) => {
                if self.governor != Governor::Userspace {
                    return Err(SetError::Invalid);
                }
                self.setspeed_khz = k;
            }
            Setting::Boost(b) => {
                if !matches!(
                    self.driver,
                    Driver::AmdPstateEpp | Driver::AmdPstate | Driver::AcpiCpufreq
                ) {
                    return Err(SetError::Invalid);
                }
                self.boost = b;
                // `amd_pstate_cpu_boost_update`: without boost the top is the
                // nominal point. `acpi-cpufreq` flips the MSR and keeps its
                // table.
                if self.driver.is_amd() {
                    self.no_turbo = !b;
                }
            }
        }
        Ok(())
    }

    /// What `energy_performance_preference` reads: `performance` under the
    /// performance governor of an active driver, the policy's own otherwise.
    pub fn shown_epp(&self) -> u8 {
        match self.driver {
            Driver::IntelPstate | Driver::AmdPstateEpp
                if self.governor == Governor::Performance && self.has_epp =>
            {
                EPP_PERFORMANCE
            }
            _ => self.epp,
        }
    }
}

// ── the global switches ──────────────────────────────────────────────────────

/// Which family of drivers this machine has, which decides the directory
/// of global switches (`intel_pstate/`, `amd_pstate/`, none).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Intel,
    Amd,
    Acpi,
}

/// The `status` of `intel_pstate` / `amd_pstate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Active,
    Passive,
    /// AMD only.
    Guided,
    /// `off` on Intel, `disable` on AMD.
    Off,
}

impl Status {
    pub fn text(self, family: Family) -> &'static str {
        match (self, family) {
            (Status::Active, _) => "active",
            (Status::Passive, _) => "passive",
            (Status::Guided, _) => "guided",
            (Status::Off, Family::Amd) => "disable",
            (Status::Off, _) => "off",
        }
    }

    /// `store_status`: the text up to the first newline, exactly.
    pub fn parse(s: &str, family: Family) -> Option<Self> {
        let s = s.split('\n').next().unwrap_or("");
        match (s, family) {
            ("active", _) => Some(Status::Active),
            ("passive", _) => Some(Status::Passive),
            ("guided", Family::Amd) => Some(Status::Guided),
            ("disable", Family::Amd) => Some(Status::Off),
            ("off", Family::Intel) => Some(Status::Off),
            _ => None,
        }
    }

    /// The driver this status runs, for `family`.
    pub fn driver(self, family: Family) -> Option<Driver> {
        match (family, self) {
            (_, Status::Off) => None,
            (Family::Intel, Status::Active) => Some(Driver::IntelPstate),
            (Family::Intel, _) => Some(Driver::IntelCpufreq),
            (Family::Amd, Status::Active) => Some(Driver::AmdPstateEpp),
            (Family::Amd, _) => Some(Driver::AmdPstate),
            (Family::Acpi, _) => Some(Driver::AcpiCpufreq),
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            Status::Active => 0,
            Status::Passive => 1,
            Status::Guided => 2,
            Status::Off => 3,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Status::Active,
            1 => Status::Passive,
            2 => Status::Guided,
            _ => Status::Off,
        }
    }
}

/// The machine-wide state of the frequency drivers: what
/// `/sys/devices/system/cpu/intel_pstate/*`, `amd_pstate/*` and
/// `cpufreq/boost` show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Global {
    pub family: Family,
    pub status: Status,
    /// HWP (Intel) is on: `status=off` is refused, `hwp_dynamic_boost`
    /// exists in active mode.
    pub hwp: bool,
    /// A hybrid part: no `turbo_pct` / `num_pstates`.
    pub hybrid: bool,
    /// `global.no_turbo`.
    pub no_turbo: bool,
    /// `global.turbo_disabled`: firmware's `MSR_MISC_ENABLE[38]`.
    pub turbo_disabled: bool,
    pub max_pct: u8,
    pub min_pct: u8,
    pub hwp_boost: bool,
    /// The driver can switch boost (`cpufreq/boost` exists).
    pub boost_supported: bool,
    /// `cpufreq/boost`.
    pub boost: bool,
    /// CPU 0's `pstate.min_pstate` / `max_pstate` / `turbo_pstate`, for
    /// `turbo_pct`, `num_pstates` and the floor of `min_perf_pct`.
    pub min_pstate: u8,
    pub max_pstate: u8,
    pub turbo_pstate: u8,
}

/// A write to one of the global files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlobalSetting {
    Status(Status),
    NoTurbo(u32),
    MaxPct(u32),
    MinPct(u32),
    HwpBoost(u32),
    Boost(bool),
}

/// What a global write means for the policies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlobalEffect {
    /// Nothing changed.
    None,
    /// Recompute every policy's limits and rewrite its request.
    Limits,
    /// Unregister the old driver and register the new one: every policy is
    /// made again.
    Reregister,
}

impl Global {
    pub fn new(family: Family) -> Self {
        Global {
            family,
            status: Status::Off,
            hwp: false,
            hybrid: false,
            no_turbo: false,
            turbo_disabled: false,
            max_pct: 100,
            min_pct: 0,
            hwp_boost: false,
            boost_supported: false,
            boost: true,
            min_pstate: 0,
            max_pstate: 0,
            turbo_pstate: 0,
        }
    }

    pub fn driver(&self) -> Option<Driver> {
        self.status.driver(self.family)
    }

    /// `show_turbo_pct`.
    pub fn turbo_pct(&self) -> u32 {
        let total = self.turbo_pstate as i64 - self.min_pstate as i64 + 1;
        let no_turbo = self.max_pstate as i64 - self.min_pstate as i64 + 1;
        if total <= 0 {
            return 0;
        }
        // `div_fp` / `mul_fp` with 8 fractional bits, as Linux rounds.
        let turbo_fp = (no_turbo << 8) / total;
        let pct = (turbo_fp * 100) >> 8;
        (100 - pct).max(0) as u32
    }

    /// `show_num_pstates`.
    pub fn num_pstates(&self) -> u32 {
        (self.turbo_pstate as i32 - self.min_pstate as i32 + 1).max(0) as u32
    }

    /// `min_perf_pct_min`: the floor `min_perf_pct` can be written down to.
    pub fn min_perf_pct_min(&self) -> u8 {
        if self.turbo_pstate == 0 {
            0
        } else {
            (self.min_pstate as u32 * 100 / self.turbo_pstate as u32) as u8
        }
    }

    /// One write, the way the matching `store_*` does it.
    pub fn apply(&mut self, s: GlobalSetting) -> Result<GlobalEffect, SetError> {
        let intel_driver = self.family == Family::Intel && self.status != Status::Off;
        match s {
            GlobalSetting::Status(st) => {
                if st == self.status {
                    return Ok(GlobalEffect::None);
                }
                if self.family == Family::Intel && st == Status::Off && self.hwp {
                    return Err(SetError::Busy);
                }
                if self.family == Family::Acpi
                    || (self.family == Family::Intel && st == Status::Guided)
                {
                    return Err(SetError::Invalid);
                }
                self.status = st;
                Ok(GlobalEffect::Reregister)
            }
            GlobalSetting::NoTurbo(v) => {
                if !intel_driver {
                    return Err(SetError::Again);
                }
                let mut want = v != 0;
                let mut err = None;
                if self.turbo_disabled && !want {
                    err = Some(SetError::Perm);
                    if self.no_turbo {
                        return Err(SetError::Perm);
                    }
                    want = true;
                }
                if want == self.no_turbo {
                    return err.map_or(Ok(GlobalEffect::None), Err);
                }
                self.no_turbo = want;
                if want && self.turbo_pstate != 0 {
                    // Squash the global minimum into the permitted range.
                    let pct = (self.max_pstate as u32 * 100 / self.turbo_pstate as u32) as u8;
                    if self.min_pct > pct {
                        self.min_pct = pct;
                    }
                }
                // Linux returns -EPERM after applying the forced value.
                err.map_or(Ok(GlobalEffect::Limits), Err)
            }
            GlobalSetting::MaxPct(v) => {
                if !intel_driver {
                    return Err(SetError::Again);
                }
                self.max_pct = (v.min(100) as u8).max(self.min_pct);
                Ok(GlobalEffect::Limits)
            }
            GlobalSetting::MinPct(v) => {
                if !intel_driver {
                    return Err(SetError::Again);
                }
                let floor = self.min_perf_pct_min();
                self.min_pct = (v.min(255) as u8).clamp(floor, self.max_pct.max(floor));
                Ok(GlobalEffect::Limits)
            }
            GlobalSetting::HwpBoost(v) => {
                if !(intel_driver && self.hwp && self.status == Status::Active) {
                    return Err(SetError::Again);
                }
                self.hwp_boost = v != 0;
                Ok(GlobalEffect::None)
            }
            GlobalSetting::Boost(b) => {
                if !self.boost_supported || self.status == Status::Off {
                    return Err(SetError::Invalid);
                }
                self.boost = b;
                Ok(GlobalEffect::Limits)
            }
        }
    }
}

// ── hwp_dynamic_boost ────────────────────────────────────────────────────────

/// `hwp_boost_hold_time_ns`.
pub const HWP_BOOST_HOLD_NS: u64 = 3_000_000;

/// One CPU's `hwp_dynamic_boost` state (`cpudata->hwp_boost_min`,
/// `last_update`, `last_io_update`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HwpBoost {
    pub boost_min: u8,
    pub last_update: u64,
    pub last_io_update: u64,
}

impl HwpBoost {
    /// `intel_pstate_update_util_hwp_local` at `time` (ns), with the
    /// request's own `[min, max]` and the guaranteed point. `tick_ns` is
    /// `TICK_NSEC`. Returns the minimum to write when it changes:
    /// `Some(boosted)`, or `Some(0)` to go back to the request's own.
    pub fn update(
        &mut self,
        time: u64,
        iowait: bool,
        min_limit: u8,
        max_limit: u8,
        guaranteed: u8,
        tick_ns: u64,
    ) -> Option<u8> {
        if iowait {
            // One iowait wakeup proves nothing: two in two ticks do.
            let do_io = time < self.last_io_update.saturating_add(2 * tick_ns);
            self.last_io_update = time;
            if do_io {
                return self.up(time, min_limit, max_limit, guaranteed);
            }
            None
        } else {
            self.down(time)
        }
    }

    /// `intel_pstate_hwp_boost_up`: (min + guaranteed) / 2, then the
    /// guaranteed point, then the maximum.
    fn up(&mut self, time: u64, min_limit: u8, max_limit: u8, guaranteed: u8) -> Option<u8> {
        if max_limit == min_limit || self.boost_min >= max_limit {
            return None;
        }
        if self.boost_min == 0 {
            self.boost_min = min_limit;
        }
        let level1 = ((guaranteed as u16 + min_limit as u16) >> 1) as u8;
        if self.boost_min < level1 {
            self.boost_min = level1;
        } else if self.boost_min < guaranteed {
            self.boost_min = guaranteed;
        } else if self.boost_min == guaranteed && max_limit != guaranteed {
            self.boost_min = max_limit;
        } else {
            return None;
        }
        self.last_update = time;
        Some(self.boost_min)
    }

    /// `intel_pstate_hwp_boost_down`: back to the request's own minimum
    /// once no iowait boost came for the hold time.
    fn down(&mut self, time: u64) -> Option<u8> {
        let mut out = None;
        if self.boost_min != 0 && time > self.last_update.saturating_add(HWP_BOOST_HOLD_NS) {
            self.boost_min = 0;
            out = Some(0);
        }
        self.last_update = time;
        out
    }
}

// ── intel_pstate without HWP: Linux's powersave algorithm ───────────────────

/// `INTEL_PSTATE_SAMPLING_INTERVAL`.
pub const PSTATE_SAMPLING_NS: u64 = 10_000_000;

/// `FRAC_BITS` of `intel_pstate`'s fixed point.
const FRAC_BITS: u32 = 8;
const ONE_FP: i64 = 1 << FRAC_BITS;
/// `ONE_EIGHTH_FP`.
const ONE_EIGHTH_FP: i64 = ONE_FP >> 3;

/// One sample's counter deltas (`struct sample`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub aperf: u64,
    pub mperf: u64,
    pub tsc: u64,
}

/// The ratios one CPU's `intel_pstate` works with (`struct pstate_data`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pstates {
    pub min: u8,
    pub max: u8,
    pub turbo: u8,
    /// `max_pstate_physical`.
    pub max_physical: u8,
}

/// `cpudata->iowait_boost` across util updates
/// (`intel_pstate_update_util`): an iowait wakeup starts at 1/8 and doubles
/// to 1 while they keep coming within a tick; anything else halves it, and
/// a CPU that may have been idle for over a tick starts over.
pub fn iowait_boost_step(boost: i64, iowait: bool, delta_ns: u64, tick_ns: u64) -> i64 {
    if iowait {
        if delta_ns > tick_ns {
            ONE_EIGHTH_FP
        } else if boost >= ONE_EIGHTH_FP {
            (boost << 1).min(ONE_FP)
        } else {
            ONE_EIGHTH_FP
        }
    } else if boost != 0 {
        if delta_ns > tick_ns {
            0
        } else {
            boost >> 1
        }
    } else {
        0
    }
}

/// `get_target_pstate`: the busy fraction of the sample (MPERF over TSC, or
/// the iowait boost if higher) times 1.25 of the top ratio, never below the
/// minimum, and half way back up toward the average ratio the CPU really
/// ran at when that was higher.
pub fn get_target_pstate(s: Sample, p: Pstates, no_turbo: bool, iowait_boost: i64) -> u8 {
    if s.tsc == 0 {
        return p.min;
    }
    let mut busy_frac =
        (((s.mperf as u128) << FRAC_BITS) / s.tsc as u128).min(i64::MAX as u128) as i64;
    if busy_frac < iowait_boost {
        busy_frac = iowait_boost;
    }
    let mut target: i64 = if no_turbo {
        p.max as i64
    } else {
        p.turbo as i64
    };
    target += target >> 2;
    target = (target * busy_frac) >> FRAC_BITS;
    if target < p.min as i64 {
        target = p.min as i64;
    }
    if s.mperf != 0 {
        let avg = (p.max_physical as u128 * s.aperf as u128 / s.mperf as u128) as i64;
        if avg > target {
            target += (avg - target) >> 1;
        }
    }
    target.clamp(0, 255) as u8
}

/// `IA32_PERF_CTL` for a ratio (`core_get_val`): the ratio in [15:8], and
/// the IDA-disengage bit 32 when `no_turbo` was asked for with turbo not
/// already off in firmware.
pub fn perf_ctl(ratio: u8, no_turbo: bool, turbo_disabled: bool) -> u64 {
    let mut v = (ratio as u64) << 8;
    if no_turbo && !turbo_disabled {
        v |= 1 << 32;
    }
    v
}

/// Is `(family, model)` one `intel_pstate` drives without HWP
/// (`intel_pstate_cpu_ids` entries with `core_funcs`)? Atoms with their own
/// MSRs (Silvermont, Airmont) and Xeon Phi are left to `acpi-cpufreq`, as
/// this kernel does not implement their functions.
pub fn intel_core_funcs_model(family: u32, model: u32) -> bool {
    family == 6
        && matches!(
            model,
            0x2A | 0x2D // Sandy Bridge, -X
                | 0x3A | 0x3E // Ivy Bridge, -X
                | 0x3C | 0x3F | 0x45 | 0x46 // Haswell
                | 0x3D | 0x47 | 0x4F | 0x56 // Broadwell
                | 0x4E | 0x5E | 0x55 // Skylake
                | 0x5C | 0x7A // Goldmont, Goldmont Plus
                | 0xA5 // Comet Lake
                | 0x6A // Ice Lake-X
                | 0x8D // Tiger Lake
                | 0x8F | 0xCF // Sapphire / Emerald Rapids
        )
}

// ── the frequency a CPU really runs at ───────────────────────────────────────

/// `div64_u64(cpu_khz * acnt, mcnt)`: the average clock while awake over
/// the last tick, or `None` with no awake time to divide by.
pub fn aperfmperf_khz(tsc_khz: u64, d_aperf: u64, d_mperf: u64) -> Option<u32> {
    if d_mperf == 0 {
        return None;
    }
    let khz = (tsc_khz as u128 * d_aperf as u128) / d_mperf as u128;
    Some(khz.min(u32::MAX as u128) as u32)
}

#[cfg(test)]
mod tests;
