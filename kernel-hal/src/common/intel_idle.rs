//! Which `cpuidle` driver an x86 CPU gets and the states it registers:
//! Linux's `intel_idle` (`intel_idle_init`, `intel_idle_init_cstates_icpu`)
//! and, where it does not load, `acpi_idle` without `_CST` (`POLL` and an
//! ACPI HLT C1, `acpi_processor_get_power_info_default`).
//!
//! Pure: the architecture reads CPUID and the few MSRs into [`CpuFacts`],
//! this decides, and the architecture writes back the MSR bits
//! [`Probe::cpu_setup`] names on every CPU.
//!
//! Two departures from Linux, both because this kernel has no way around
//! what Linux works around:
//! - A state whose C-state stops the local APIC timer (deeper than C1 on a
//!   part without ARAT) is not registered: Linux keeps it and switches the
//!   CPU to a broadcast timer (HPET) while it sleeps there; this kernel has
//!   none, and a CPU whose only timer stopped would sleep through its next
//!   deadline. That is how MWAIT once hung a real machine at boot.
//! - A state deeper than C2 on a part whose TSC is not invariant is not
//!   registered: Linux marks the TSC unstable and changes clocksource; this
//!   kernel's clock is the TSC.
//!
//! Models with no table in Linux (Comet, Tiger, Rocket, Raptor Lake, AMD...)
//! use ACPI `_CST` there, which needs an AML interpreter this kernel does not
//! have yet: they get `acpi_idle`'s HLT, exactly what they idled in before.

use super::cpuidle::{flag, BootOptions, Driver, Entry, IdleOverride, State, STATE_MAX};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

mod tables;

/// One row of a Linux table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableState {
    pub name: &'static str,
    pub desc: &'static str,
    pub hint: u8,
    pub flags: u32,
    pub exit_latency_us: u32,
    pub target_residency_us: u32,
}

/// `auto_demotion_disable_flags`: bits cleared in `MSR_PKG_CST_CONFIG_CONTROL`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoDemote(pub u64);

#[allow(non_upper_case_globals)]
impl AutoDemote {
    pub const NONE: AutoDemote = AutoDemote(0);
    /// `NHM_C1_AUTO_DEMOTE | NHM_C3_AUTO_DEMOTE`.
    pub const NHM_C1_C3: AutoDemote = AutoDemote((1 << 26) | (1 << 25));
    /// `ATM_LNC_C6_AUTO_DEMOTE`.
    pub const ATM_LNC_C6: AutoDemote = AutoDemote(1 << 25);
}

/// `struct idle_cpu`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntelIdleCpu {
    pub table: Option<&'static [TableState]>,
    pub auto_demotion: AutoDemote,
    pub disable_promotion_to_c1e: bool,
    pub use_acpi: bool,
}

/// `MSR_PKG_CST_CONFIG_CONTROL`.
pub const MSR_PKG_CST_CONFIG_CONTROL: u32 = 0xe2;
/// `MSR_IA32_POWER_CTL`; bit 1 is C1E promotion.
pub const MSR_IA32_POWER_CTL: u32 = 0x1fc;
/// `MSR_IA32_FEAT_CTL`; bit 18 is SGX enabled.
pub const MSR_IA32_FEAT_CTL: u32 = 0x3a;

/// What the architecture read from the CPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuFacts {
    pub intel: bool,
    pub hypervisor: bool,
    pub family: u32,
    pub model: u32,
    /// CPUID.01H:ECX[3] MONITOR/MWAIT.
    pub mwait: bool,
    /// CPUID.05H:ECX.
    pub leaf5_ecx: u32,
    /// CPUID.05H:EDX: sub-states per C-state, a nibble each.
    pub mwait_substates: u32,
    /// CPUID.06H:EAX[2]: the APIC timer runs in every C-state.
    pub arat: bool,
    /// CPUID.80000007H:EDX[8]: the TSC runs in every C-state.
    pub nonstop_tsc: bool,
    /// `MSR_PKG_CST_CONFIG_CONTROL`, read where a model needs it.
    pub pkg_cst_config: Option<u64>,
    /// SGX present and enabled (CPUID.07H:EBX[2] and `IA32_FEAT_CTL[18]`).
    pub sgx_enabled: bool,
}

/// The models whose table depends on `MSR_PKG_CST_CONFIG_CONTROL`: read it
/// only for these.
pub fn needs_pkg_cst_config(family: u32, model: u32) -> bool {
    family == 6 && matches!(model, 0x5e | 0x55 | 0x8f | 0xcf | 0xad | 0xae | 0xaf | 0xdd)
}

/// `X86_BUG_CLFLUSH_MONITOR`: these need a CLFLUSH of the monitored line
/// before MONITOR (Intel errata AAI65 and its kin).
pub fn clflush_before_monitor(family: u32, model: u32) -> bool {
    family == 6 && matches!(model, 29 | 46 | 47)
}

/// `intel_idle_ids`.
pub fn lookup(family: u32, model: u32) -> Option<(&'static str, IntelIdleCpu)> {
    tables::IDS
        .iter()
        .find(|(f, m, _, _)| *f as u32 == family && *m as u32 == model)
        .map(|(_, _, n, c)| (*n, *c))
}

/// What the probe decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probe {
    /// The driver to register, `None` for no `cpuidle` at all (`cpuidle.off`,
    /// `idle=poll`, `idle=halt`).
    pub driver: Option<Driver>,
    /// Lines for the boot log: why this driver, which states were left out.
    pub notes: Vec<String>,
    /// MSR bits every CPU clears in `MSR_PKG_CST_CONFIG_CONTROL`.
    pub auto_demotion: u64,
    /// Every CPU clears C1E promotion (`c1e_promotion_disable`).
    pub disable_c1e_promotion: bool,
}

impl Probe {
    /// Whether the per-CPU MSR setup has anything to write.
    pub fn cpu_setup(&self) -> (u64, bool) {
        (self.auto_demotion, self.disable_c1e_promotion)
    }
}

/// `acpi_idle` with no `_CST`: `POLL` and C1 by HLT.
pub fn acpi_idle_states() -> Vec<State> {
    alloc::vec![
        State::poll(),
        State {
            name: "C1",
            desc: "ACPI HLT",
            entry: Entry::Halt,
            flags: 0,
            exit_latency_ns: 0,
            target_residency_ns: 0,
        },
    ]
}

/// `skx_is_pc6_disabled`.
fn pc6_disabled(f: &CpuFacts) -> bool {
    f.pkg_cst_config.map_or(false, |m| (m & 0x7) < 2)
}

/// The per-model table updates of `intel_idle_init_cstates_icpu`, on a copy.
fn model_update(f: &CpuFacts, max_cstate: u32, t: &mut [TableState]) {
    match f.model {
        // `sklh_idle_state_table_update`: no C8/C9 when PC10 is on but SGX
        // is not (they would block PC10).
        0x5e => {
            if max_cstate > 7
                && f.mwait_substates & (0xf << 28) != 0
                && f.pkg_cst_config.map_or(false, |m| m & 0xf == 8)
                && !f.sgx_enabled
                && t.len() > 6
            {
                t[5].flags |= flag::UNUSABLE;
                t[6].flags |= flag::UNUSABLE;
            }
        }
        // `skx_idle_state_table_update`.
        0x55 if pc6_disabled(f) && t.len() > 2 => {
            t[2].exit_latency_us = 92;
            t[2].target_residency_us = 276;
        }
        // `spr_idle_state_table_update`.
        0x8f | 0xcf if pc6_disabled(f) && t.len() > 2 => {
            t[2].exit_latency_us = 190;
            t[2].target_residency_us = 600;
        }
        // `drop_pc6_redundant_cstates`.
        0xad | 0xae | 0xaf | 0xdd if pc6_disabled(f) && t.len() >= 2 => {
            let last = t.len() - 1;
            if t[last].flags & flag::PARTIAL_HINT_MATCH != 0 {
                t[last].flags |= flag::UNUSABLE;
            }
        }
        _ => {}
    }
}

/// `intel_idle_init` + `intel_idle_cpuidle_driver_init`, falling back to
/// `acpi_idle` where Linux would.
pub fn probe(f: &CpuFacts, o: &BootOptions) -> Probe {
    let mut notes = Vec::new();
    let none = |notes: Vec<String>| Probe {
        driver: None,
        notes,
        auto_demotion: 0,
        disable_c1e_promotion: false,
    };
    if o.off {
        notes.push("cpuidle: off (cpuidle.off=1), idle by HLT".into());
        return none(notes);
    }
    match o.idle {
        IdleOverride::Poll => {
            notes.push("cpuidle: idle=poll, CPUs never halt".into());
            return none(notes);
        }
        IdleOverride::Halt => {
            notes.push("cpuidle: idle=halt, idle by HLT".into());
            return none(notes);
        }
        _ => {}
    }
    let acpi = |mut notes: Vec<String>, why: &str| {
        notes.push(format!("cpuidle: acpi_idle (C1 by HLT): {}", why));
        Probe {
            driver: Some(Driver {
                name: "acpi_idle",
                states: acpi_idle_states(),
            }),
            notes,
            auto_demotion: 0,
            disable_c1e_promotion: false,
        }
    };
    if !f.intel {
        return acpi(notes, "not Intel; AMD needs ACPI _CST (not read yet)");
    }
    if f.hypervisor {
        return acpi(notes, "under a hypervisor");
    }
    if o.idle == IdleOverride::NoMwait {
        return acpi(notes, "idle=nomwait");
    }
    if o.intel_max_cstate == Some(0) {
        return acpi(notes, "intel_idle.max_cstate=0");
    }
    let Some((model_name, icpu)) = lookup(f.family, f.model) else {
        return acpi(
            notes,
            &format!(
                "intel_idle has no table for family {} model {:#x}; Linux reads ACPI _CST there (not read yet)",
                f.family, f.model
            ),
        );
    };
    if !f.mwait {
        return acpi(notes, "MWAIT off (enable it in the firmware setup)");
    }
    // CPUID5_ECX_EXTENSIONS_SUPPORTED | CPUID5_ECX_INTERRUPT_BREAK.
    if f.leaf5_ecx & 0x3 != 0x3 || f.mwait_substates == 0 {
        return acpi(notes, "MWAIT without interrupt break or sub-states");
    }
    let Some(table) = icpu.table else {
        return acpi(
            notes,
            &format!(
                "intel_idle on {} reads ACPI _CST (not read yet)",
                model_name
            ),
        );
    };
    let max_cstate = o.intel_max_cstate.unwrap_or(STATE_MAX as u32 - 1);
    let mut t: Vec<TableState> = table.to_vec();
    model_update(f, max_cstate, &mut t);

    let mut states = alloc::vec![State::poll()];
    if o.intel_states_off & 1 != 0 {
        states[0].flags |= flag::OFF;
    }
    for (cstate, ts) in t.iter().enumerate() {
        if cstate as u32 + 1 > max_cstate {
            notes.push(format!("intel_idle: max_cstate {} reached", max_cstate));
            break;
        }
        if states.len() >= STATE_MAX {
            break;
        }
        if ts.flags & flag::UNUSABLE != 0 {
            continue;
        }
        // `intel_idle_verify_cstate`.
        let mwait_cstate = ((ts.hint as u32 >> 4) + 1) & 0xf;
        if (f.mwait_substates >> (mwait_cstate * 4)) & 0xf == 0 {
            continue;
        }
        if mwait_cstate > 2 && !f.nonstop_tsc {
            notes.push(format!(
                "intel_idle: {} left out: the TSC stops in it",
                ts.name
            ));
            continue;
        }
        // `intel_idle_state_needs_timer_stop`.
        if !f.arat && (ts.hint >> 4) & 0xf != 0 {
            notes.push(format!(
                "intel_idle: {} left out: no ARAT, the APIC timer stops in it and there is no broadcast timer",
                ts.name
            ));
            continue;
        }
        let mut flags = ts.flags;
        if o.intel_states_off & (1 << states.len()) != 0 {
            flags |= flag::OFF;
        }
        states.push(State {
            name: ts.name,
            desc: ts.desc,
            entry: Entry::Mwait { hint: ts.hint },
            flags,
            exit_latency_ns: ts.exit_latency_us as u64 * 1000,
            target_residency_ns: ts.target_residency_us as u64 * 1000,
        });
    }
    if states.len() < 2 {
        return acpi(notes, "intel_idle found no usable state");
    }
    notes.push(format!(
        "intel_idle: {} (family {} model {:#x}), MWAIT substates {:#x}, {} states",
        model_name,
        f.family,
        f.model,
        f.mwait_substates,
        states.len()
    ));
    Probe {
        driver: Some(Driver {
            name: "intel_idle",
            states,
        }),
        notes,
        auto_demotion: icpu.auto_demotion.0,
        disable_c1e_promotion: icpu.disable_promotion_to_c1e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An Alder Lake desktop part as CPUID shows it: sub-states per
    /// MWAIT C-state nibble (C1 2, C3 1, C6 2, C8 1, C10 1), ARAT, invariant TSC.
    fn adl() -> CpuFacts {
        CpuFacts {
            intel: true,
            hypervisor: false,
            family: 6,
            model: 0x97,
            mwait: true,
            leaf5_ecx: 3,
            mwait_substates: 0x1010_2120,
            arat: true,
            nonstop_tsc: true,
            pkg_cst_config: None,
            sgx_enabled: false,
        }
    }

    fn opts() -> BootOptions {
        BootOptions::parse("")
    }

    fn names(p: &Probe) -> Vec<&'static str> {
        p.driver
            .as_ref()
            .unwrap()
            .states
            .iter()
            .map(|s| s.name)
            .collect()
    }

    #[test]
    fn alder_lake_gets_linuxs_table_without_c1() {
        let p = probe(&adl(), &opts());
        assert_eq!(p.driver.as_ref().unwrap().name, "intel_idle");
        assert_eq!(names(&p), ["POLL", "C1E", "C6", "C8", "C10"]);
        let c6 = p.driver.as_ref().unwrap().states[2];
        assert_eq!(
            (c6.exit_latency_ns, c6.target_residency_ns),
            (220_000, 600_000)
        );
        assert_eq!(c6.entry, Entry::Mwait { hint: 0x20 });
        // ADL keeps the firmware's C1E promotion.
        assert!(!p.disable_c1e_promotion);
    }

    #[test]
    fn without_arat_only_c1_states_remain() {
        let mut f = adl();
        f.arat = false;
        let p = probe(&f, &opts());
        assert_eq!(names(&p), ["POLL", "C1E"]);
        assert!(p.notes.iter().any(|n| n.contains("ARAT")));
    }

    #[test]
    fn a_stopping_tsc_drops_the_states_deeper_than_c2() {
        let mut f = adl();
        f.nonstop_tsc = false;
        assert_eq!(names(&probe(&f, &opts())), ["POLL", "C1E"]);
    }

    #[test]
    fn states_without_sub_states_in_cpuid_are_skipped() {
        let mut f = adl();
        // No C8 (0x40 -> nibble 5) and no C10 (0x60 -> nibble 7).
        f.mwait_substates = 0x0000_2120;
        assert_eq!(names(&probe(&f, &opts())), ["POLL", "C1E", "C6"]);
    }

    #[test]
    fn max_cstate_and_states_off_like_linux() {
        let o = BootOptions::parse("intel_idle.max_cstate=3");
        // Table index 0 (C1, unusable) .. 2 (C6): C8 is cstate 3.
        assert_eq!(names(&probe(&adl(), &o)), ["POLL", "C1E", "C6"]);
        let o = BootOptions::parse("intel_idle.states_off=4");
        let p = probe(&adl(), &o);
        let st = &p.driver.as_ref().unwrap().states;
        assert_ne!(
            st[2].flags & flag::OFF,
            0,
            "bit 2 = the third registered state, C6"
        );
        assert_eq!(st[1].flags & flag::OFF, 0);
    }

    #[test]
    fn unknown_models_amd_and_vms_fall_back_to_acpi_hlt() {
        let mut f = adl();
        f.model = 0xb7; // Raptor Lake: Linux reads _CST.
        let p = probe(&f, &opts());
        assert_eq!(p.driver.as_ref().unwrap().name, "acpi_idle");
        assert_eq!(names(&p), ["POLL", "C1"]);
        assert_eq!(p.driver.as_ref().unwrap().states[1].entry, Entry::Halt);
        let mut f = adl();
        f.intel = false;
        assert_eq!(probe(&f, &opts()).driver.unwrap().name, "acpi_idle");
        let mut f = adl();
        f.hypervisor = true;
        assert_eq!(probe(&f, &opts()).driver.unwrap().name, "acpi_idle");
        assert_eq!(
            probe(&adl(), &BootOptions::parse("intel_idle.max_cstate=0"))
                .driver
                .unwrap()
                .name,
            "acpi_idle"
        );
    }

    #[test]
    fn off_poll_and_halt_register_nothing() {
        for c in ["cpuidle.off=1", "idle=poll", "idle=halt"] {
            assert!(
                probe(&adl(), &BootOptions::parse(c)).driver.is_none(),
                "{}",
                c
            );
        }
    }

    #[test]
    fn skylake_tables_and_c1e_promotion() {
        let mut f = adl();
        f.model = 0x9e; // Kaby/Coffee Lake desktop.
        f.mwait_substates = 0x1111_1220;
        let p = probe(&f, &opts());
        assert_eq!(
            names(&p),
            ["POLL", "C1", "C1E", "C3", "C6", "C7s", "C8", "C9", "C10"]
        );
        assert!(p.disable_c1e_promotion);
    }

    #[test]
    fn skylake_h_drops_c8_c9_when_pc10_is_on_without_sgx() {
        let mut f = adl();
        f.model = 0x5e;
        f.mwait_substates = 0x1111_1220;
        f.pkg_cst_config = Some(8);
        assert_eq!(
            names(&probe(&f, &opts())),
            ["POLL", "C1", "C1E", "C3", "C6", "C7s", "C10"]
        );
        f.sgx_enabled = true;
        assert_eq!(probe(&f, &opts()).driver.unwrap().states.len(), 9);
    }

    #[test]
    fn every_table_is_shallowest_first_and_named() {
        for (_, _, n, c) in tables::IDS {
            let Some(t) = c.table else { continue };
            assert!(!t.is_empty(), "{}", n);
            for w in t.windows(2) {
                assert!(
                    w[0].hint <= w[1].hint || n.starts_with("ATOM"),
                    "{}: {} {}",
                    n,
                    w[0].name,
                    w[1].name
                );
            }
        }
        assert_eq!(lookup(6, 0x97).unwrap().0, "ALDERLAKE");
        assert!(lookup(6, 0xb7).is_none());
    }
}
