use super::*;
use alloc::vec::Vec;

/// An Intel desktop part: floor 8, base 36, turbo 50; 100 MHz units.
fn caps() -> PerfCaps {
    PerfCaps {
        highest: 50,
        base: 36,
        lowest: 8,
    }
}

const BUS: PerfScale = PerfScale::per_unit(PERF_CTL_SCALING);

fn policy() -> Policy {
    Policy::new(Driver::IntelPstate, caps(), BUS, false, 0x80, true)
}

fn passive() -> Policy {
    Policy::new(Driver::IntelCpufreq, caps(), BUS, false, 0x80, true)
}

/// An AMD part: lowest 30, nonlinear 60, nominal 150 at 3 GHz, highest 200.
fn amd(driver: Driver) -> Policy {
    Policy::new(
        driver,
        PerfCaps {
            highest: 200,
            base: 150,
            lowest: 30,
        },
        PerfScale::nominal(3_000_000, 150),
        false,
        0x80,
        driver == Driver::AmdPstateEpp,
    )
    .with_amd_nonlinear(60)
}

fn req(min: u8, max: u8, desired: u8, epp: u8) -> Request {
    Request {
        min,
        max,
        desired,
        epp,
    }
}

#[test]
fn driver_names_and_governors_are_linuxs() {
    assert_eq!(Driver::IntelPstate.name(), "intel_pstate");
    assert_eq!(Driver::IntelCpufreq.name(), "intel_cpufreq");
    assert_eq!(Driver::AmdPstateEpp.name(), "amd-pstate-epp");
    assert_eq!(Driver::AmdPstate.name(), "amd-pstate");
    assert_eq!(Driver::AcpiCpufreq.name(), "acpi-cpufreq");
    for d in [
        Driver::IntelPstate,
        Driver::IntelCpufreq,
        Driver::AmdPstateEpp,
        Driver::AmdPstate,
        Driver::AcpiCpufreq,
    ] {
        assert_eq!(Driver::from_u8(d.as_u8()), Some(d));
    }
    assert_eq!(Driver::from_u8(0), None);
    assert_eq!(
        Driver::IntelPstate.available_governors(),
        "performance powersave"
    );
    assert_eq!(
        Driver::AcpiCpufreq.available_governors(),
        "userspace powersave performance schedutil"
    );
    assert_eq!(
        Governor::parse("performance\n", Driver::IntelPstate),
        Some(Governor::Performance)
    );
    assert_eq!(Governor::parse("userspace", Driver::IntelPstate), None);
    assert_eq!(
        Governor::parse("userspace", Driver::IntelCpufreq),
        Some(Governor::Userspace)
    );
    assert_eq!(Governor::parse("ondemand", Driver::AcpiCpufreq), None);
    assert_eq!(Driver::IntelPstate.default_governor(), Governor::Powersave);
    assert_eq!(Driver::AmdPstateEpp.default_governor(), Governor::Powersave);
    assert_eq!(Driver::IntelCpufreq.default_governor(), Governor::Schedutil);
    assert_eq!(Driver::AmdPstate.default_governor(), Governor::Schedutil);
    assert_eq!(Driver::AcpiCpufreq.default_governor(), Governor::Schedutil);
    assert_eq!(
        Governor::parse("schedutil\n", Driver::IntelCpufreq),
        Some(Governor::Schedutil)
    );
    // An active driver chooses itself: no generic governor (`-EINVAL`).
    assert_eq!(Governor::parse("schedutil", Driver::IntelPstate), None);
    assert_eq!(Governor::parse("schedutil", Driver::AmdPstateEpp), None);
    assert_eq!(Governor::Schedutil.name(), "schedutil");
}

#[test]
fn epp_names_and_numbers_per_vendor() {
    assert_eq!(parse_epp("balance_performance\n", 0x40, false), Some(0x80));
    assert_eq!(parse_epp("default", 0x40, false), Some(0x40));
    assert_eq!(parse_epp("power", 0, false), Some(0xff));
    assert_eq!(parse_epp("balance_power", 0, false), Some(0xc0));
    assert_eq!(parse_epp("balance_power", 0, true), Some(0xbf));
    assert_eq!(parse_epp("77", 0, false), Some(77));
    assert_eq!(
        parse_epp("77", 0, true),
        None,
        "amd-pstate takes names only"
    );
    assert_eq!(parse_epp("256", 0, false), None);
    assert_eq!(parse_epp("fast", 0, false), None);
    assert_eq!(epp_text(0x80, false), "balance_performance");
    assert_eq!(epp_text(0xc0, false), "balance_power");
    assert_eq!(epp_text(0xbf, true), "balance_power");
    assert_eq!(epp_text(0xbf, false), "191");
    assert_eq!(epp_text(77, false), "77");
    assert_eq!(initial_epp(0x40), 0x40);
}

#[test]
fn units_to_khz_on_the_bus_clock_a_hybrid_p_core_and_amd() {
    assert_eq!(BUS.perf_to_khz(50), 5_000_000);
    assert_eq!(BUS.khz_to_perf(5_000_000), 50);
    assert_eq!(BUS.khz_to_perf(4_950_000), 50, "rounds up, never tighter");
    assert_eq!(BUS.khz_to_perf_floor(4_950_000), 49);
    let p = PerfScale::per_unit(hybrid_pcore_scaling(6, 0x97));
    // 64 units on Alder Lake: 5039424 kHz, shown as 5.0 GHz.
    assert_eq!(p.perf_to_khz(64), 5_000_000);
    assert_eq!(p.khz_to_perf(5_000_000), 64);
    assert_eq!(hybrid_pcore_scaling(6, 0xAA), 80_000);
    assert_eq!(hybrid_pcore_scaling(6, 0xBD), 86_957);
    let a = PerfScale::nominal(3_000_000, 150);
    assert_eq!(a.perf_to_khz(200), 4_000_000);
    assert_eq!(a.perf_to_khz(151), 3_020_000, "no 100 MHz rounding");
    assert_eq!(a.khz_to_perf(1_000_000), 50);
    assert_eq!(a.khz_to_perf(1_000_001), 51);
    assert_eq!(a.khz_to_perf_floor(1_000_001), 50);
}

#[test]
fn a_new_policy_spans_the_whole_range() {
    let p = policy();
    assert_eq!(p.cpuinfo_min_khz(), 800_000);
    assert_eq!(p.cpuinfo_max_khz(), 5_000_000);
    assert_eq!(p.base_khz(), 3_600_000);
    assert_eq!((p.min_khz(), p.max_khz()), (800_000, 5_000_000));
    assert_eq!(p.perf_limits(), (8, 50));
    assert_eq!(p.request(255, 0, None), req(8, 50, 0, 0x80));
    assert_eq!(p.governor, Governor::Powersave);
}

#[test]
fn requests_are_kept_as_written_like_the_frequency_qos() {
    let mut p = policy();
    p.apply(Setting::MaxKhz(9_000_000)).unwrap();
    assert_eq!(p.max_khz(), 5_000_000);
    p.no_turbo = true;
    assert_eq!(p.cpuinfo_max_khz(), 3_600_000);
    assert_eq!(p.max_khz(), 3_600_000);
    assert_eq!(p.perf_limits(), (8, 36));
    // Turbo back on: the request was never clamped, so the range comes back.
    p.no_turbo = false;
    assert_eq!(p.max_khz(), 5_000_000);
    p.apply(Setting::MaxKhz(3_000_000)).unwrap();
    p.no_turbo = true;
    p.no_turbo = false;
    assert_eq!(p.max_khz(), 3_000_000);
    p.apply(Setting::MinKhz(100)).unwrap();
    assert_eq!(p.min_khz(), 800_000);
}

#[test]
fn min_never_passes_max() {
    let mut p = policy();
    p.apply(Setting::MaxKhz(2_000_000)).unwrap();
    p.apply(Setting::MinKhz(3_000_000)).unwrap();
    assert_eq!(p.min_khz(), 2_000_000);
    assert_eq!(p.perf_limits(), (20, 20));
}

#[test]
fn the_global_percentages_hold_the_active_ratios_and_the_passive_qos() {
    let mut p = policy();
    p.max_pct = 50;
    // ceil(50 * 50 / 100) = 25; scaling_max_freq is not touched in active mode.
    assert_eq!(p.perf_limits(), (8, 25));
    assert_eq!(p.max_khz(), 5_000_000);
    p.min_pct = 40;
    assert_eq!(p.perf_limits(), (20, 25));
    // A policy limit under the global minimum wins over it.
    p.apply(Setting::MaxKhz(1_500_000)).unwrap();
    assert_eq!(p.perf_limits(), (15, 15));

    let mut q = passive();
    q.max_pct = 50;
    q.min_pct = 20;
    assert_eq!(q.max_khz(), 2_500_000, "a QoS request in passive mode");
    assert_eq!(q.min_khz(), 1_000_000);
}

#[test]
fn performance_forces_epp_zero_in_active_mode_only() {
    let mut p = policy();
    p.governor = Governor::Performance;
    assert_eq!(p.request(255, 0, None), req(8, 50, 0, 0));
    assert_eq!(p.shown_epp(), 0);
    let mut q = passive();
    q.governor = Governor::Performance;
    assert_eq!(q.request_epp(), 0x80);
    p.has_epp = false;
    p.governor = Governor::Powersave;
    assert_eq!(p.request_epp(), 0, "no field, no preference");
}

#[test]
fn intel_cpufreq_raises_the_hwp_minimum_to_the_target() {
    let mut q = passive();
    assert_eq!(q.governor, Governor::Schedutil);
    // schedutil before its first update holds the top, as performance does.
    assert_eq!(q.request(255, 0, None), req(50, 50, 0, 0x80));
    q.apply(Setting::Governor(Governor::Performance)).unwrap();
    assert_eq!(q.request(255, 0, None), req(50, 50, 0, 0x80));
    q.apply(Setting::Governor(Governor::Powersave)).unwrap();
    assert_eq!(q.request(255, 0, None), req(8, 50, 0, 0x80));
    q.apply(Setting::Governor(Governor::Userspace)).unwrap();
    assert_eq!(q.setspeed_khz, 800_000, "starts where it was");
    q.apply(Setting::Setspeed(2_450_000)).unwrap();
    assert_eq!(q.request(255, 0, None), req(25, 50, 0, 0x80));
    // A fast-switch target (schedutil), and the thermal ceiling over it.
    assert_eq!(q.request(255, 0, Some(3_000_000)), req(30, 50, 0, 0x80));
    assert_eq!(q.request(20, 0, Some(3_000_000)), req(20, 20, 0, 0x80));
    // hwp_dynamic_boost is an active-mode thing.
    assert_eq!(q.request(255, 40, Some(3_000_000)).min, 30);
}

#[test]
fn amd_pstate_names_desired_and_starts_at_the_nonlinear_point() {
    let p = amd(Driver::AmdPstateEpp);
    assert_eq!(p.cpuinfo_min_khz(), 600_000);
    assert_eq!(p.cpuinfo_max_khz(), 4_000_000);
    assert_eq!(p.min_khz(), 1_200_000);
    assert_eq!(p.perf_limits(), (60, 200));
    assert_eq!(p.request(255, 0, None), req(60, 200, 0, 0x80));
    // `scaling_min_freq` can still go down to the lowest point.
    let mut low = p;
    low.apply(Setting::MinKhz(0)).unwrap();
    assert_eq!(low.min_khz(), 600_000);

    let mut b = p;
    b.apply(Setting::Boost(false)).unwrap();
    assert_eq!(b.cpuinfo_max_khz(), 3_000_000);
    assert_eq!(b.perf_limits(), (60, 150));

    let mut q = amd(Driver::AmdPstate);
    assert_eq!(q.request(255, 0, None), req(60, 200, 200, 0));
    q.apply(Setting::Governor(Governor::Powersave)).unwrap();
    assert_eq!(q.request(255, 0, None), req(60, 200, 60, 0));
    assert_eq!(q.request(255, 0, Some(2_000_000)), req(60, 200, 100, 0));
    // The ceiling holds Desired too.
    assert_eq!(q.request(80, 0, Some(2_000_000)), req(60, 80, 80, 0));
    assert_eq!(q.apply(Setting::Epp(0)), Err(SetError::NotSupported));
}

#[test]
fn the_thermal_ceiling_holds_the_maximum_and_drags_the_minimum() {
    let mut p = policy();
    p.apply(Setting::MinKhz(3_000_000)).unwrap();
    assert_eq!(p.request(40, 0, None), req(30, 40, 0, 0x80));
    assert_eq!(p.request(20, 0, None), req(20, 20, 0, 0x80));
    // A ceiling under the floor is the floor.
    assert_eq!(p.request(2, 0, None), req(8, 8, 0, 0x80));
}

#[test]
fn hwp_dynamic_boost_raises_only_the_active_minimum() {
    let p = policy();
    assert_eq!(p.request(255, 22, None), req(22, 50, 0, 0x80));
    assert_eq!(p.request(30, 40, None), req(30, 30, 0, 0x80));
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
    assert_eq!(p.request(255, 0, None).max, 30);
    assert_eq!(
        p.apply(Setting::Governor(Governor::Userspace)),
        Err(SetError::Invalid)
    );
    assert_eq!(p.apply(Setting::Setspeed(1)), Err(SetError::Invalid));
    assert_eq!(p.apply(Setting::Boost(false)), Err(SetError::Invalid));
    p.has_epp = false;
    assert_eq!(p.apply(Setting::Epp(0)), Err(SetError::NotSupported));
    // Passive: no -EBUSY under performance.
    let mut q = passive();
    assert_eq!(q.apply(Setting::Epp(0xc0)), Ok(()));
    assert_eq!(q.shown_epp(), 0xc0);
}

fn leak(t: Vec<PState>) -> &'static [PState] {
    t.leak()
}

#[test]
fn acpi_cpufreq_keeps_a_strictly_descending_table() {
    let t = pss_table(&[
        (3601, 0x2a00, 10),
        (3600, 0x2400, 10),
        (3600, 0x2300, 10),
        (2800, 0x1c00, 10),
        (0, 0, 10),
        (3000, 0x1e00, 10),
        (800, 0x0800, 10),
    ]);
    let khz: Vec<u32> = t.iter().map(|s| s.khz).collect();
    assert_eq!(khz, [3_601_000, 3_600_000, 2_800_000, 800_000]);
    assert_eq!(t[1].control, 0x2400);
}

#[test]
fn acpi_cpufreq_picks_table_entries_like_the_generic_governors() {
    let t = leak(pss_table(&[
        (3601, 0x2a00, 10),
        (3600, 0x2400, 10),
        (2800, 0x1c00, 10),
        (800, 0x0800, 10),
    ]));
    let mut p = Policy::new(Driver::AcpiCpufreq, caps(), BUS, false, 0, false).with_table(t);
    assert_eq!(p.cpuinfo_min_khz(), 800_000);
    assert_eq!(p.cpuinfo_max_khz(), 3_601_000);
    assert_eq!(p.transition_latency_ns(), 10_000);
    assert_eq!(p.table_target(None).unwrap().khz, 3_601_000);
    p.apply(Setting::Governor(Governor::Powersave)).unwrap();
    assert_eq!(p.table_target(None).unwrap().khz, 800_000);
    p.apply(Setting::Governor(Governor::Userspace)).unwrap();
    p.apply(Setting::Setspeed(3_000_000)).unwrap();
    assert_eq!(p.table_target(None).unwrap().khz, 3_600_000);
    p.apply(Setting::Governor(Governor::Performance)).unwrap();
    p.apply(Setting::MaxKhz(3_000_000)).unwrap();
    assert_eq!(p.max_khz(), 3_000_000);
    assert_eq!(p.table_target(None).unwrap().khz, 2_800_000);
    // No table frequency in [850000, 900000]: the maximum moves up to one.
    p.apply(Setting::MaxKhz(900_000)).unwrap();
    p.apply(Setting::MinKhz(850_000)).unwrap();
    assert_eq!(p.max_khz(), 2_800_000);
    assert_eq!(p.min_khz(), 850_000);
    assert_eq!(p.table_target(None).unwrap().khz, 2_800_000);
    // Boost flips the MSR and leaves the table alone.
    p.apply(Setting::Boost(false)).unwrap();
    assert_eq!(p.cpuinfo_max_khz(), 3_601_000);
    assert_eq!(p.apply(Setting::Epp(0)), Err(SetError::NotSupported));
}

fn intel_global() -> Global {
    let mut g = Global::new(Family::Intel);
    g.status = Status::Active;
    g.hwp = true;
    g.min_pstate = 8;
    g.max_pstate = 36;
    g.turbo_pstate = 50;
    g
}

#[test]
fn turbo_pct_and_num_pstates_round_like_linux() {
    let g = intel_global();
    // total 43, non-turbo 29: 29/43 in 8-bit fixed point is 172, 67 %.
    assert_eq!(g.turbo_pct(), 33);
    assert_eq!(g.num_pstates(), 43);
    assert_eq!(g.min_perf_pct_min(), 16);
    let none = Global::new(Family::Intel);
    assert_eq!(none.turbo_pct(), 0);
    assert_eq!(none.min_perf_pct_min(), 0);
}

#[test]
fn the_percentages_clamp_against_each_other() {
    let mut g = intel_global();
    assert_eq!(g.apply(GlobalSetting::MaxPct(50)), Ok(GlobalEffect::Limits));
    assert_eq!(g.max_pct, 50);
    g.apply(GlobalSetting::MinPct(60)).unwrap();
    assert_eq!(g.min_pct, 50);
    g.apply(GlobalSetting::MinPct(5)).unwrap();
    assert_eq!(g.min_pct, 16);
    g.apply(GlobalSetting::MaxPct(10)).unwrap();
    assert_eq!(g.max_pct, 16);
    g.apply(GlobalSetting::MaxPct(500)).unwrap();
    assert_eq!(g.max_pct, 100);
}

#[test]
fn no_turbo_squashes_the_minimum_and_respects_firmware() {
    let mut g = intel_global();
    g.apply(GlobalSetting::MinPct(90)).unwrap();
    assert_eq!(g.apply(GlobalSetting::NoTurbo(1)), Ok(GlobalEffect::Limits));
    assert!(g.no_turbo);
    assert_eq!(g.min_pct, 72, "36 * 100 / 50");
    assert_eq!(g.apply(GlobalSetting::NoTurbo(1)), Ok(GlobalEffect::None));
    assert_eq!(g.apply(GlobalSetting::NoTurbo(0)), Ok(GlobalEffect::Limits));
    // Firmware turned turbo off: it cannot come back.
    g.turbo_disabled = true;
    assert_eq!(g.apply(GlobalSetting::NoTurbo(0)), Err(SetError::Perm));
    assert!(g.no_turbo, "Linux forces no_turbo on and still says EPERM");
    assert_eq!(g.apply(GlobalSetting::NoTurbo(0)), Err(SetError::Perm));
}

#[test]
fn status_switches_like_store_status() {
    assert_eq!(
        Status::parse("passive\n", Family::Intel),
        Some(Status::Passive)
    );
    assert_eq!(Status::parse("passive ", Family::Intel), None);
    assert_eq!(Status::parse("disable", Family::Intel), None);
    assert_eq!(Status::parse("off", Family::Amd), None);
    assert_eq!(Status::parse("disable\n", Family::Amd), Some(Status::Off));
    assert_eq!(Status::parse("guided", Family::Amd), Some(Status::Guided));
    assert_eq!(Status::Off.text(Family::Amd), "disable");
    assert_eq!(Status::Off.text(Family::Intel), "off");
    for s in [Status::Active, Status::Passive, Status::Guided, Status::Off] {
        assert_eq!(Status::from_u8(s.as_u8()), s);
    }

    let mut g = intel_global();
    assert_eq!(
        g.apply(GlobalSetting::Status(Status::Active)),
        Ok(GlobalEffect::None)
    );
    assert_eq!(
        g.apply(GlobalSetting::Status(Status::Off)),
        Err(SetError::Busy)
    );
    assert_eq!(
        g.apply(GlobalSetting::Status(Status::Passive)),
        Ok(GlobalEffect::Reregister)
    );
    assert_eq!(g.driver(), Some(Driver::IntelCpufreq));
    assert_eq!(g.apply(GlobalSetting::HwpBoost(1)), Err(SetError::Again));
    g.hwp = false;
    assert_eq!(
        g.apply(GlobalSetting::Status(Status::Off)),
        Ok(GlobalEffect::Reregister)
    );
    assert_eq!(g.driver(), None);
    assert_eq!(g.apply(GlobalSetting::MaxPct(50)), Err(SetError::Again));
    assert_eq!(g.apply(GlobalSetting::NoTurbo(1)), Err(SetError::Again));

    let mut a = Global::new(Family::Amd);
    a.status = Status::Active;
    assert_eq!(a.driver(), Some(Driver::AmdPstateEpp));
    a.apply(GlobalSetting::Status(Status::Guided)).unwrap();
    assert_eq!(a.driver(), Some(Driver::AmdPstate));
    a.apply(GlobalSetting::Status(Status::Off)).unwrap();
    assert_eq!(a.driver(), None);
    assert_eq!(a.apply(GlobalSetting::Boost(false)), Err(SetError::Invalid));
    a.status = Status::Active;
    a.boost_supported = true;
    assert_eq!(
        a.apply(GlobalSetting::Boost(false)),
        Ok(GlobalEffect::Limits)
    );
    assert!(!a.boost);
}

#[test]
fn hwp_boost_climbs_three_levels_and_holds_three_ms() {
    let tick = 4_000_000;
    let t0 = 1_000_000_000u64;
    let mut b = HwpBoost::default();
    // One iowait wakeup is not enough.
    assert_eq!(b.update(t0, true, 8, 50, 36, tick), None);
    assert_eq!(b.update(t0 + 2_000_000, true, 8, 50, 36, tick), Some(22));
    assert_eq!(b.update(t0 + 4_000_000, true, 8, 50, 36, tick), Some(36));
    assert_eq!(b.update(t0 + 6_000_000, true, 8, 50, 36, tick), Some(50));
    assert_eq!(b.update(t0 + 8_000_000, true, 8, 50, 36, tick), None);
    // Quiet for less than the hold time: kept.
    assert_eq!(b.update(t0 + 9_000_000, false, 8, 50, 36, tick), None);
    assert_eq!(b.update(t0 + 13_000_000, false, 8, 50, 36, tick), Some(0));
    assert_eq!(b.boost_min, 0);
    // iowait wakeups further apart than two ticks never boost.
    let mut c = HwpBoost::default();
    assert_eq!(c.update(t0, true, 8, 50, 36, tick), None);
    assert_eq!(c.update(t0 + 9_000_000, true, 8, 50, 36, tick), None);
    // Nothing to boost when min == max.
    let mut d = HwpBoost::default();
    d.update(t0, true, 30, 30, 36, tick);
    assert_eq!(d.update(t0 + 1, true, 30, 30, 36, tick), None);
}

#[test]
fn the_iowait_boost_doubles_and_halves() {
    let tick = 4_000_000;
    let mut b = 0;
    for want in [32, 64, 128, 256, 256] {
        b = iowait_boost_step(b, true, 1_000_000, tick);
        assert_eq!(b, want);
    }
    b = iowait_boost_step(b, false, 1_000_000, tick);
    assert_eq!(b, 128);
    assert_eq!(iowait_boost_step(b, false, 5_000_000, tick), 0);
    assert_eq!(iowait_boost_step(256, true, 5_000_000, tick), 32);
}

#[test]
fn linuxs_powersave_target_without_hwp() {
    let p = Pstates {
        min: 8,
        max: 36,
        turbo: 50,
        max_physical: 36,
    };
    let busy = Sample {
        aperf: 1389,
        mperf: 1000,
        tsc: 1000,
    };
    // Fully busy: 1.25 * 50.
    assert_eq!(get_target_pstate(busy, p, false, 0), 62);
    let idle = Sample {
        aperf: 0,
        mperf: 0,
        tsc: 1000,
    };
    assert_eq!(get_target_pstate(idle, p, false, 0), 8);
    // Half busy at an average ratio of 40: 31, plus half of the 9 below 40.
    let half = Sample {
        aperf: 556,
        mperf: 500,
        tsc: 1000,
    };
    assert_eq!(get_target_pstate(half, p, false, 0), 35);
    assert_eq!(get_target_pstate(half, p, true, 0), 31);
    // An iowait boost of 1 counts as fully busy.
    assert_eq!(get_target_pstate(idle, p, false, 256), 62);
    assert_eq!(
        get_target_pstate(
            Sample {
                aperf: 0,
                mperf: 0,
                tsc: 0
            },
            p,
            false,
            0
        ),
        8
    );
}

#[test]
fn perf_ctl_and_the_models_with_core_funcs() {
    assert_eq!(perf_ctl(30, false, false), 0x1e00);
    assert_eq!(perf_ctl(30, true, false), 0x1_0000_1e00);
    assert_eq!(perf_ctl(30, true, true), 0x1e00);
    assert!(intel_core_funcs_model(6, 0x3C));
    assert!(intel_core_funcs_model(6, 0x2A));
    assert!(!intel_core_funcs_model(6, 0x97), "Alder Lake has HWP");
    assert!(
        !intel_core_funcs_model(6, 0x37),
        "Silvermont has its own MSRs"
    );
    assert!(!intel_core_funcs_model(0xf, 0x3C));
}

#[test]
fn transition_latencies() {
    assert_eq!(policy().transition_latency_ns(), 0);
    assert_eq!(passive().transition_latency_ns(), 20_000);
    assert_eq!(amd(Driver::AmdPstate).transition_latency_ns(), 20_000);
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

#[test]
fn schedutil_adjust_perf_scales_utilization_onto_the_top_unit() {
    let q = passive();
    // Half the capacity as target, a quarter as minimum: ceil(50/2), ceil(50/4).
    assert_eq!(
        q.adjust_perf(256, 512, 1024, false, 255),
        Some(req(13, 50, 25, 0x80))
    );
    // Over capacity is the top; a tiny minimum stops at the floor.
    assert_eq!(
        q.adjust_perf(1, 2048, 1024, false, 255),
        Some(req(8, 50, 50, 0x80))
    );
    // The thermal ceiling holds both.
    assert_eq!(
        q.adjust_perf(256, 512, 1024, false, 20),
        Some(req(13, 20, 20, 0x80))
    );
    let a = amd(Driver::AmdPstate);
    // ceil(200/2) = 100; the minimum is at least the nonlinear point.
    assert_eq!(
        a.adjust_perf(10, 512, 1024, false, 255),
        Some(req(60, 200, 100, 0))
    );
    assert_eq!(
        a.adjust_perf(10, 512, 1024, true, 255),
        Some(req(100, 200, 0, 0))
    );
    assert_eq!(policy().adjust_perf(1, 1, 1024, false, 255), None);
}
