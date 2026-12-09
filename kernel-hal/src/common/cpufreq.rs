//! The CPU frequency model of Linux's `cpufreq` core and its `intel_pstate`
//! / `amd-pstate-epp` drivers in active mode, without the hardware: the
//! policy each CPU runs under, the two governors active mode offers, the
//! energy-performance preference names, the conversion between the
//! hardware's abstract performance units and kHz, and the "current
//! frequency" Linux computes from APERF/MPERF.
//!
//! What this file decides, the architecture writes into the request MSR;
//! what userspace reads and writes under `/sys/devices/system/cpu/cpufreq/`
//! is this, formatted the way Linux formats it.
//!
//! References: Linux `drivers/cpufreq/cpufreq.c`, `intel_pstate.c`
//! (`intel_pstate_hwp_set`, `hybrid_get_cpu_scaling`, the EPP strings),
//! `amd-pstate.c`, `arch/x86/kernel/cpu/aperfmperf.c`
//! (`arch_scale_freq_tick`, `arch_freq_get_on_cpu`), and
//! Documentation/admin-guide/pm/{cpufreq,intel_pstate}.rst.

use crate::common::cpu_power::PerfCaps;

/// The two governors a driver with its own `setpolicy` offers (Linux
/// `CPUFREQ_POLICY_PERFORMANCE` / `CPUFREQ_POLICY_POWERSAVE`). In active
/// mode they are not frequency choosers: the hardware chooses, and the
/// governor only decides the preference it is given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Governor {
    /// Preference forced to 0 (all performance), whatever was set.
    Performance,
    /// The preference in `energy_performance_preference` is used.
    Powersave,
}

impl Governor {
    pub fn name(self) -> &'static str {
        match self {
            Governor::Performance => "performance",
            Governor::Powersave => "powersave",
        }
    }

    /// What a write to `scaling_governor` names, or `None` (Linux answers
    /// `-EINVAL`). Trailing newline and spaces are what `echo` adds.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "performance" => Some(Governor::Performance),
            "powersave" => Some(Governor::Powersave),
            _ => None,
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            Governor::Performance => 0,
            Governor::Powersave => 1,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        if v == 0 {
            Governor::Performance
        } else {
            Governor::Powersave
        }
    }
}

/// `scaling_available_governors` of an active-mode driver.
pub const AVAILABLE_GOVERNORS: &str = "performance powersave";

/// The governor Linux starts an active-mode policy with
/// (`CONFIG_CPU_FREQ_DEFAULT_GOV_*` is ignored by `intel_pstate`, which
/// picks `powersave` unless that option is `PERFORMANCE`; distributions
/// build with the default).
pub const DEFAULT_GOVERNOR: Governor = Governor::Powersave;

// ── energy_performance_preference ────────────────────────────────────────────

/// `HWP_EPP_PERFORMANCE`, `HWP_EPP_BALANCE_PERFORMANCE`,
/// `HWP_EPP_BALANCE_POWERSAVE`, `HWP_EPP_POWERSAVE`.
pub const EPP_PERFORMANCE: u8 = 0x00;
pub const EPP_BALANCE_PERFORMANCE: u8 = 0x80;
pub const EPP_BALANCE_POWER: u8 = 0xC0;
pub const EPP_POWER: u8 = 0xFF;

/// `energy_performance_available_preferences`, in Linux's order.
pub const AVAILABLE_PREFERENCES: &str =
    "default performance balance_performance balance_power power";

/// What a write to `energy_performance_preference` asks for: one of the
/// names, `default` (the value the CPU came up with), or a raw 0..=255 that
/// Linux has accepted since 5.13. `None` is `-EINVAL`.
pub fn parse_epp(s: &str, epp_default: u8) -> Option<u8> {
    match s.trim() {
        "default" => Some(epp_default),
        "performance" => Some(EPP_PERFORMANCE),
        "balance_performance" => Some(EPP_BALANCE_PERFORMANCE),
        "balance_power" => Some(EPP_BALANCE_POWER),
        "power" => Some(EPP_POWER),
        n => n.parse::<u16>().ok().filter(|&v| v <= 255).map(|v| v as u8),
    }
}

/// How `show_energy_performance_preference` prints a value: its name when
/// it is one of the four, else the number.
pub fn epp_text(epp: u8) -> alloc::string::String {
    match epp {
        EPP_PERFORMANCE => "performance".into(),
        EPP_BALANCE_PERFORMANCE => "balance_performance".into(),
        EPP_BALANCE_POWER => "balance_power".into(),
        EPP_POWER => "power".into(),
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
    /// kHz per unit.
    pub khz_per_unit: u32,
}

impl PerfScale {
    /// `intel_pstate`'s `hwp_perf_to_freq`-style conversion: units times the
    /// factor, rounded down to whole 100 MHz when the factor is not exactly
    /// 100 MHz (the hybrid case), so `cpuinfo_max_freq` reads 5000000 and
    /// not 5039424.
    pub fn perf_to_khz(self, perf: u8) -> u32 {
        let khz = perf as u32 * self.khz_per_unit;
        if self.khz_per_unit == PERF_CTL_SCALING {
            khz
        } else {
            khz - khz % PERF_CTL_SCALING
        }
    }

    /// `intel_pstate_freq_to_hwp`: the smallest unit at or above `khz`, so a
    /// limit written as a frequency is never tighter than asked.
    pub fn khz_to_perf(self, khz: u32) -> u8 {
        if self.khz_per_unit == 0 {
            return 0;
        }
        khz.div_ceil(self.khz_per_unit).min(255) as u8
    }
}

// ── one CPU's policy ─────────────────────────────────────────────────────────

/// What one CPU's `policyN` holds: the hardware's bounds, the user's limits,
/// the governor and the preference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    pub caps: PerfCaps,
    pub scale: PerfScale,
    /// Turbo off (firmware's `MSR_MISC_ENABLE[38]` or `noturbo`): the top of
    /// the range is the guaranteed point, as `intel_pstate` with `no_turbo`.
    pub no_turbo: bool,
    /// `scaling_min_freq` / `scaling_max_freq` as written, in kHz.
    pub min_khz: u32,
    pub max_khz: u32,
    pub governor: Governor,
    /// `energy_performance_preference` under powersave.
    pub epp: u8,
    /// What `default` means for this CPU.
    pub epp_default: u8,
    /// The request word carries a preference at all (CPUID.06H:EAX[10] on
    /// Intel; always on AMD's EPP mode).
    pub has_epp: bool,
}

impl Policy {
    /// A fresh policy over the whole range, as `cpufreq_online` makes one.
    pub fn new(
        caps: PerfCaps,
        scale: PerfScale,
        no_turbo: bool,
        firmware_epp: u8,
        has_epp: bool,
    ) -> Self {
        let mut p = Policy {
            caps,
            scale,
            no_turbo,
            min_khz: 0,
            max_khz: 0,
            governor: DEFAULT_GOVERNOR,
            epp: initial_epp(firmware_epp),
            epp_default: initial_epp(firmware_epp),
            has_epp,
        };
        p.min_khz = p.cpuinfo_min_khz();
        p.max_khz = p.cpuinfo_max_khz();
        p
    }

    /// `cpuinfo_min_freq`.
    pub fn cpuinfo_min_khz(&self) -> u32 {
        self.scale.perf_to_khz(self.caps.lowest)
    }

    /// `cpuinfo_max_freq`: the turbo top, or the guaranteed point without
    /// turbo.
    pub fn cpuinfo_max_khz(&self) -> u32 {
        self.scale.perf_to_khz(self.top_perf())
    }

    /// `base_frequency`: the guaranteed point.
    pub fn base_khz(&self) -> u32 {
        self.scale.perf_to_khz(self.caps.base)
    }

    fn top_perf(&self) -> u8 {
        if self.no_turbo && self.caps.base >= self.caps.lowest && self.caps.base > 0 {
            self.caps.base
        } else {
            self.caps.highest
        }
    }

    /// `store_scaling_min_freq`: clamped into the hardware's range; above
    /// the current maximum it is held at the maximum when applied (the
    /// frequency QoS takes the tighter of the two), as Linux does.
    pub fn set_min_khz(&mut self, khz: u32) {
        self.min_khz = khz.clamp(self.cpuinfo_min_khz(), self.cpuinfo_max_khz());
    }

    /// `store_scaling_max_freq`, clamped the same way.
    pub fn set_max_khz(&mut self, khz: u32) {
        self.max_khz = khz.clamp(self.cpuinfo_min_khz(), self.cpuinfo_max_khz());
    }

    /// What `scaling_min_freq` reads: the limit in force, never above the
    /// maximum.
    pub fn eff_min_khz(&self) -> u32 {
        self.min_khz.min(self.max_khz)
    }

    /// The preference the request carries: 0 under performance
    /// (`intel_pstate_hwp_set`: `epp = HWP_EPP_PERFORMANCE`), the policy's
    /// own under powersave, nothing when the part has no field for it.
    pub fn request_epp(&self) -> u8 {
        if !self.has_epp {
            return 0;
        }
        match self.governor {
            Governor::Performance => EPP_PERFORMANCE,
            Governor::Powersave => self.epp,
        }
    }

    /// The request's (minimum, maximum) in units, with the maximum also held
    /// under `ceiling` -- the thermal governor's, which stays the kernel's
    /// own. The minimum never exceeds the maximum.
    pub fn request_bounds(&self, ceiling: u8) -> (u8, u8) {
        let top = self.top_perf();
        let max = self
            .scale
            .khz_to_perf(self.max_khz)
            .clamp(self.caps.lowest, top)
            .min(ceiling.max(self.caps.lowest));
        let min = self
            .scale
            .khz_to_perf(self.eff_min_khz())
            .clamp(self.caps.lowest, top)
            .min(max);
        (min, max)
    }
}

/// A write to one of a policy's files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    Governor(Governor),
    MinKhz(u32),
    MaxKhz(u32),
    Epp(u8),
}

/// Why a write was refused, as Linux's errno.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetError {
    /// `-EBUSY`: a preference other than `performance` under the
    /// performance governor (`store_energy_performance_preference`).
    Busy,
    /// `-EOPNOTSUPP`: the part has no preference field.
    NotSupported,
}

impl Policy {
    /// Apply one write the way the matching `store_*` does.
    pub fn apply(&mut self, s: Setting) -> Result<(), SetError> {
        match s {
            Setting::Governor(g) => self.governor = g,
            Setting::MinKhz(k) => self.set_min_khz(k),
            Setting::MaxKhz(k) => self.set_max_khz(k),
            Setting::Epp(e) => {
                if !self.has_epp {
                    return Err(SetError::NotSupported);
                }
                if self.governor == Governor::Performance && e != EPP_PERFORMANCE {
                    return Err(SetError::Busy);
                }
                self.epp = e;
            }
        }
        Ok(())
    }

    /// What `energy_performance_preference` reads: `performance` under the
    /// performance governor, the policy's own otherwise.
    pub fn shown_epp(&self) -> u8 {
        self.request_epp()
    }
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
mod tests {
    use super::*;

    /// An Intel desktop part: floor 8, base 36, turbo 50; 100 MHz units.
    fn caps() -> PerfCaps {
        PerfCaps {
            highest: 50,
            base: 36,
            lowest: 8,
        }
    }

    const BUS: PerfScale = PerfScale {
        khz_per_unit: PERF_CTL_SCALING,
    };

    fn policy() -> Policy {
        Policy::new(caps(), BUS, false, 0x80, true)
    }

    #[test]
    fn governor_names_are_linuxs() {
        assert_eq!(
            Governor::parse("performance\n"),
            Some(Governor::Performance)
        );
        assert_eq!(Governor::parse("powersave"), Some(Governor::Powersave));
        assert_eq!(Governor::parse("schedutil"), None);
        assert_eq!(Governor::parse("ondemand"), None);
        for g in [Governor::Performance, Governor::Powersave] {
            assert_eq!(Governor::parse(g.name()), Some(g));
            assert_eq!(Governor::from_u8(g.as_u8()), g);
        }
        assert_eq!(DEFAULT_GOVERNOR, Governor::Powersave);
    }

    #[test]
    fn epp_names_and_numbers() {
        assert_eq!(parse_epp("balance_performance\n", 0x40), Some(0x80));
        assert_eq!(parse_epp("default", 0x40), Some(0x40));
        assert_eq!(parse_epp("power", 0), Some(0xff));
        assert_eq!(parse_epp("77", 0), Some(77));
        assert_eq!(parse_epp("256", 0), None);
        assert_eq!(parse_epp("fast", 0), None);
        assert_eq!(epp_text(0x80), "balance_performance");
        assert_eq!(epp_text(0xc0), "balance_power");
        assert_eq!(epp_text(77), "77");
    }

    #[test]
    fn the_policy_starts_with_what_firmware_left() {
        assert_eq!(initial_epp(0x80), 0x80);
        assert_eq!(initial_epp(0x40), 0x40);
        assert_eq!(policy().epp, 0x80);
        assert_eq!(policy().epp_default, 0x80);
    }

    #[test]
    fn units_to_khz_on_the_bus_clock_and_on_a_hybrid_p_core() {
        assert_eq!(BUS.perf_to_khz(50), 5_000_000);
        assert_eq!(BUS.khz_to_perf(5_000_000), 50);
        assert_eq!(BUS.khz_to_perf(4_950_000), 50, "rounds up, never tighter");
        let p = PerfScale {
            khz_per_unit: hybrid_pcore_scaling(6, 0x97),
        };
        // 64 units on Alder Lake: 5039424 kHz, shown as 5.0 GHz.
        assert_eq!(p.perf_to_khz(64), 5_000_000);
        assert_eq!(p.khz_to_perf(5_000_000), 64);
        assert_eq!(hybrid_pcore_scaling(6, 0xAA), 80_000);
        assert_eq!(hybrid_pcore_scaling(6, 0xBD), 86_957);
    }

    #[test]
    fn a_new_policy_spans_the_whole_range() {
        let p = policy();
        assert_eq!(p.cpuinfo_min_khz(), 800_000);
        assert_eq!(p.cpuinfo_max_khz(), 5_000_000);
        assert_eq!(p.base_khz(), 3_600_000);
        assert_eq!((p.min_khz, p.max_khz), (800_000, 5_000_000));
        assert_eq!(p.request_bounds(255), (8, 50));
        assert_eq!(p.request_epp(), 0x80);
    }

    #[test]
    fn no_turbo_tops_out_at_base() {
        let p = Policy::new(caps(), BUS, true, 0x80, true);
        assert_eq!(p.cpuinfo_max_khz(), 3_600_000);
        assert_eq!(p.request_bounds(255), (8, 36));
    }

    #[test]
    fn performance_forces_epp_zero_and_keeps_the_limits() {
        let mut p = policy();
        p.governor = Governor::Performance;
        assert_eq!(p.request_epp(), 0);
        assert_eq!(p.request_bounds(255), (8, 50));
        p.has_epp = false;
        p.governor = Governor::Powersave;
        assert_eq!(p.request_epp(), 0, "no field, no preference");
    }

    #[test]
    fn limits_are_clamped_and_min_never_passes_max() {
        let mut p = policy();
        p.set_max_khz(9_000_000);
        assert_eq!(p.max_khz, 5_000_000);
        p.set_min_khz(100);
        assert_eq!(p.min_khz, 800_000);
        p.set_max_khz(2_000_000);
        p.set_min_khz(3_000_000);
        assert_eq!(p.eff_min_khz(), 2_000_000);
        assert_eq!(p.request_bounds(255), (20, 20));
    }

    #[test]
    fn the_thermal_ceiling_holds_the_maximum_and_drags_the_minimum() {
        let mut p = policy();
        p.set_min_khz(3_000_000);
        assert_eq!(p.request_bounds(40), (30, 40));
        assert_eq!(p.request_bounds(20), (20, 20));
        // A ceiling under the floor is the floor.
        assert_eq!(p.request_bounds(2), (8, 8));
    }

    #[test]
    fn writes_behave_like_the_store_functions() {
        let mut p = policy();
        assert_eq!(p.apply(Setting::Epp(0xc0)), Ok(()));
        assert_eq!(p.shown_epp(), 0xc0);
        assert_eq!(p.apply(Setting::Governor(Governor::Performance)), Ok(()));
        assert_eq!(p.shown_epp(), 0);
        assert_eq!(p.apply(Setting::Epp(0x80)), Err(SetError::Busy));
        assert_eq!(p.apply(Setting::Epp(0)), Ok(()));
        assert_eq!(p.apply(Setting::Governor(Governor::Powersave)), Ok(()));
        assert_eq!(p.shown_epp(), 0, "the last preference written");
        assert_eq!(p.apply(Setting::MaxKhz(3_000_000)), Ok(()));
        assert_eq!(p.request_bounds(255), (8, 30));
        p.has_epp = false;
        assert_eq!(p.apply(Setting::Epp(0)), Err(SetError::NotSupported));
    }

    #[test]
    fn aperf_over_mperf_scales_the_tsc_clock() {
        assert_eq!(aperfmperf_khz(3_600_000, 500, 360), Some(5_000_000));
        assert_eq!(aperfmperf_khz(3_600_000, 80, 360), Some(800_000));
        assert_eq!(aperfmperf_khz(3_600_000, 0, 0), None);
        assert_eq!(
            aperfmperf_khz(3_600_000, u64::MAX / 2, u64::MAX / 2),
            Some(3_600_000)
        );
    }
}
