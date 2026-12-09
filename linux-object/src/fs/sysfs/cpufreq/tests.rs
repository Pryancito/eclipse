use super::*;
use kernel_hal::cpu_power::PerfCaps;
use kernel_hal::cpufreq::{pss_table, PState, PerfScale};

fn caps() -> PerfCaps {
    PerfCaps {
        highest: 50,
        base: 36,
        lowest: 8,
    }
}

fn policy_of(d: Driver) -> Policy {
    Policy::new(d, caps(), PerfScale::per_unit(100_000), false, 0x80, true)
}

fn policy() -> Policy {
    policy_of(Driver::IntelPstate)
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

fn amd() -> (Policy, Global) {
    let p = Policy::new(
        Driver::AmdPstateEpp,
        PerfCaps {
            highest: 200,
            base: 150,
            lowest: 30,
        },
        PerfScale::nominal(3_000_000, 150),
        false,
        0x80,
        true,
    )
    .with_amd_nonlinear(60);
    let mut g = Global::new(Family::Amd);
    g.status = Status::Active;
    g.boost_supported = true;
    (p, g)
}

fn acpi() -> Policy {
    let t: &'static [PState] =
        pss_table(&[(3601, 0x2a00, 10), (3600, 0x2400, 10), (800, 0x800, 10)]).leak();
    Policy::new(
        Driver::AcpiCpufreq,
        caps(),
        PerfScale::per_unit(100_000),
        false,
        0,
        false,
    )
    .with_table(t)
}

fn read(a: Attr, cur: Option<u32>) -> String {
    attr_text(
        a,
        3,
        &policy(),
        Now {
            cur_khz: cur,
            ..Now::default()
        },
    )
}

fn names(p: &Policy, g: &Global) -> Vec<&'static str> {
    ATTRS
        .iter()
        .filter(|(a, _)| a.present(p, g))
        .map(|(_, n)| *n)
        .collect()
}

#[test]
fn the_files_read_like_intel_pstates() {
    assert_eq!(read(Attr::AffectedCpus, None), "3\n");
    assert_eq!(read(Attr::RelatedCpus, None), "3\n");
    assert_eq!(read(Attr::CpuinfoMaxFreq, None), "5000000\n");
    assert_eq!(read(Attr::CpuinfoMinFreq, None), "800000\n");
    assert_eq!(read(Attr::CpuinfoTransitionLatency, None), "0\n");
    assert_eq!(read(Attr::BaseFrequency, None), "3600000\n");
    assert_eq!(read(Attr::ScalingMaxFreq, None), "5000000\n");
    assert_eq!(read(Attr::ScalingMinFreq, None), "800000\n");
    assert_eq!(read(Attr::ScalingGovernor, None), "powersave\n");
    assert_eq!(read(Attr::ScalingDriver, None), "intel_pstate\n");
    assert_eq!(
        read(Attr::ScalingAvailableGovernors, None),
        "performance powersave\n"
    );
    assert_eq!(read(Attr::Epp, None), "balance_performance\n");
    assert_eq!(
        read(Attr::EppAvailable, None),
        "default performance balance_performance balance_power power\n"
    );
    assert_eq!(read(Attr::ScalingSetspeed, None), "<unsupported>\n");
    assert_eq!(read(Attr::ScalingCurFreq, Some(4_312_000)), "4312000\n");
    assert_eq!(read(Attr::ScalingCurFreq, None), "800000\n");
}

#[test]
fn intel_cpufreq_reads_like_the_passive_driver() {
    let mut p = policy_of(Driver::IntelCpufreq);
    let now = Now::default();
    assert_eq!(
        attr_text(Attr::ScalingDriver, 0, &p, now),
        "intel_cpufreq\n"
    );
    assert_eq!(attr_text(Attr::ScalingGovernor, 0, &p, now), "schedutil\n");
    assert_eq!(
        attr_text(Attr::ScalingAvailableGovernors, 0, &p, now),
        "userspace powersave performance schedutil\n"
    );
    assert_eq!(
        attr_text(Attr::CpuinfoTransitionLatency, 0, &p, now),
        "20000\n"
    );
    p.apply(Setting::Governor(Governor::Userspace)).unwrap();
    p.apply(Setting::Setspeed(2_000_000)).unwrap();
    assert_eq!(attr_text(Attr::ScalingSetspeed, 0, &p, now), "2000000\n");
    p.max_pct = 50;
    assert_eq!(attr_text(Attr::ScalingMaxFreq, 0, &p, now), "2500000\n");
    let g = intel_global();
    assert_eq!(
        names(&p, &g),
        [
            "affected_cpus",
            "base_frequency",
            "cpuinfo_max_freq",
            "cpuinfo_min_freq",
            "cpuinfo_transition_latency",
            "energy_performance_available_preferences",
            "energy_performance_preference",
            "related_cpus",
            "scaling_available_governors",
            "scaling_cur_freq",
            "scaling_driver",
            "scaling_governor",
            "scaling_max_freq",
            "scaling_min_freq",
            "scaling_setspeed",
        ]
    );
}

#[test]
fn amd_pstate_has_its_own_files() {
    let (p, g) = amd();
    let now = Now {
        hw_prefcore: true,
        ..Now::default()
    };
    assert_eq!(
        attr_text(Attr::ScalingDriver, 0, &p, now),
        "amd-pstate-epp\n"
    );
    assert_eq!(attr_text(Attr::AmdHighestPerf, 0, &p, now), "200\n");
    assert_eq!(attr_text(Attr::AmdPrefcoreRanking, 0, &p, now), "200\n");
    assert_eq!(attr_text(Attr::AmdMaxFreq, 0, &p, now), "4000000\n");
    assert_eq!(
        attr_text(Attr::AmdLowestNonlinearFreq, 0, &p, now),
        "1200000\n"
    );
    assert_eq!(attr_text(Attr::AmdHwPrefcore, 0, &p, now), "enabled\n");
    assert_eq!(attr_text(Attr::ScalingMinFreq, 0, &p, now), "1200000\n");
    assert_eq!(attr_text(Attr::CpuinfoMinFreq, 0, &p, now), "600000\n");
    assert_eq!(attr_text(Attr::Boost, 0, &p, now), "1\n");
    let mut q = p;
    q.apply(Setting::Epp(0xbf)).unwrap();
    assert_eq!(attr_text(Attr::Epp, 0, &q, now), "balance_power\n");
    assert_eq!(
        names(&p, &g),
        [
            "affected_cpus",
            "amd_pstate_highest_perf",
            "amd_pstate_hw_prefcore",
            "amd_pstate_lowest_nonlinear_freq",
            "amd_pstate_max_freq",
            "amd_pstate_prefcore_ranking",
            "boost",
            "cpuinfo_max_freq",
            "cpuinfo_min_freq",
            "cpuinfo_transition_latency",
            "energy_performance_available_preferences",
            "energy_performance_preference",
            "related_cpus",
            "scaling_available_governors",
            "scaling_cur_freq",
            "scaling_driver",
            "scaling_governor",
            "scaling_max_freq",
            "scaling_min_freq",
            "scaling_setspeed",
        ]
    );
    // amd-pstate takes names only.
    assert_eq!(parse_write(Attr::Epp, "77", &p), Err(FsError::InvalidParam));
}

#[test]
fn acpi_cpufreq_shows_its_table() {
    let p = acpi();
    let now = Now {
        cur_khz: Some(3_000_000),
        table_khz: Some(3_601_000),
        hw_prefcore: false,
    };
    assert_eq!(
        attr_text(Attr::ScalingAvailableFrequencies, 0, &p, now),
        "3601000 3600000 800000 \n"
    );
    assert_eq!(attr_text(Attr::CpuinfoCurFreq, 0, &p, now), "3601000\n");
    assert_eq!(attr_text(Attr::ScalingCurFreq, 0, &p, now), "3000000\n");
    assert_eq!(
        attr_text(Attr::CpuinfoTransitionLatency, 0, &p, now),
        "10000\n"
    );
    assert_eq!(attr_text(Attr::FreqdomainCpus, 2, &p, now), "2\n");
    let mut g = Global::new(Family::Acpi);
    g.status = Status::Active;
    g.boost_supported = true;
    assert_eq!(
        names(&p, &g),
        [
            "affected_cpus",
            "boost",
            "cpuinfo_cur_freq",
            "cpuinfo_max_freq",
            "cpuinfo_min_freq",
            "cpuinfo_transition_latency",
            "freqdomain_cpus",
            "related_cpus",
            "scaling_available_frequencies",
            "scaling_available_governors",
            "scaling_cur_freq",
            "scaling_driver",
            "scaling_governor",
            "scaling_max_freq",
            "scaling_min_freq",
            "scaling_setspeed",
        ]
    );
    g.boost_supported = false;
    assert!(!names(&p, &g).contains(&"boost"));
}

#[test]
fn the_listing_is_sorted_and_per_driver() {
    let names_: Vec<&str> = ATTRS.iter().map(|(_, n)| *n).collect();
    let mut sorted = names_.clone();
    sorted.sort();
    assert_eq!(names_, sorted, "ls order");
    let g = intel_global();
    let p = policy();
    assert!(Attr::BaseFrequency.present(&p, &g));
    assert!(!Attr::Boost.present(&p, &g));
    let mut no_hwp = g;
    no_hwp.hwp = false;
    let mut legacy = p;
    legacy.has_epp = false;
    assert!(!Attr::BaseFrequency.present(&legacy, &no_hwp));
    assert!(!Attr::Epp.present(&legacy, &no_hwp));
    assert!(!Attr::EppAvailable.present(&legacy, &no_hwp));
    let i: Vec<&str> = INTEL_ATTRS.iter().map(|(_, n)| *n).collect();
    let mut s = i.clone();
    s.sort();
    assert_eq!(i, s);
}

#[test]
fn writes_parse_like_the_store_functions() {
    let p = policy();
    assert_eq!(
        parse_write(Attr::ScalingGovernor, "performance\n", &p),
        Ok(Setting::Governor(Governor::Performance))
    );
    assert_eq!(
        parse_write(Attr::ScalingGovernor, "schedutil", &p),
        Err(FsError::InvalidParam)
    );
    assert_eq!(
        parse_write(Attr::ScalingGovernor, "userspace", &p),
        Err(FsError::InvalidParam)
    );
    assert_eq!(
        parse_write(
            Attr::ScalingGovernor,
            "userspace\n",
            &policy_of(Driver::IntelCpufreq)
        ),
        Ok(Setting::Governor(Governor::Userspace))
    );
    assert_eq!(
        parse_write(Attr::ScalingMaxFreq, "3000000\n", &p),
        Ok(Setting::MaxKhz(3_000_000))
    );
    assert_eq!(
        parse_write(Attr::ScalingMinFreq, "3GHz", &p),
        Err(FsError::InvalidParam)
    );
    assert_eq!(
        parse_write(Attr::Epp, "default", &p),
        Ok(Setting::Epp(0x80))
    );
    assert_eq!(
        parse_write(Attr::Epp, "power\n", &p),
        Ok(Setting::Epp(0xff))
    );
    assert_eq!(
        parse_write(Attr::ScalingSetspeed, "1000000", &p),
        Ok(Setting::Setspeed(1_000_000))
    );
    assert_eq!(
        parse_write(Attr::Boost, "1\n", &p),
        Ok(Setting::Boost(true))
    );
    assert_eq!(
        parse_write(Attr::Boost, "2", &p),
        Err(FsError::InvalidParam)
    );
    assert_eq!(
        parse_write(Attr::CpuinfoMaxFreq, "1", &p),
        Err(FsError::NotPermitted)
    );
}

#[test]
fn modes_match_linux() {
    for (a, n) in ATTRS {
        let want = match *n {
            "boost"
            | "energy_performance_preference"
            | "scaling_governor"
            | "scaling_max_freq"
            | "scaling_min_freq"
            | "scaling_setspeed" => 0o644,
            "cpuinfo_cur_freq" => 0o400,
            _ => 0o444,
        };
        assert_eq!(a.mode(), want, "{}", n);
    }
    for (a, n) in INTEL_ATTRS.iter().chain(AMD_ATTRS) {
        let ro = matches!(*n, "num_pstates" | "turbo_pct" | "prefcore");
        assert_eq!(a.mode(), if ro { 0o444 } else { 0o644 }, "{}", n);
    }
}

#[test]
fn errors_map_to_linuxs_errno() {
    assert_eq!(set_error(SetError::Busy), FsError::Busy);
    assert_eq!(set_error(SetError::NotSupported), FsError::OpNotSupported);
    assert_eq!(set_error(SetError::Invalid), FsError::InvalidParam);
    assert_eq!(set_error(SetError::Perm), FsError::NotPermitted);
    assert_eq!(set_error(SetError::Again), FsError::Again);
}

#[test]
fn intel_pstate_global_files() {
    let mut g = intel_global();
    assert_eq!(global_text(GAttr::Status, &g).unwrap(), "active\n");
    assert_eq!(global_text(GAttr::NoTurbo, &g).unwrap(), "0\n");
    assert_eq!(global_text(GAttr::MaxPerfPct, &g).unwrap(), "100\n");
    assert_eq!(global_text(GAttr::MinPerfPct, &g).unwrap(), "0\n");
    assert_eq!(global_text(GAttr::TurboPct, &g).unwrap(), "33\n");
    assert_eq!(global_text(GAttr::NumPstates, &g).unwrap(), "43\n");
    assert_eq!(global_text(GAttr::HwpDynamicBoost, &g).unwrap(), "0\n");
    assert!(GAttr::HwpDynamicBoost.present(&g));
    assert!(GAttr::TurboPct.present(&g));
    let mut hybrid = g;
    hybrid.hybrid = true;
    assert!(!GAttr::TurboPct.present(&hybrid));
    assert!(!GAttr::NumPstates.present(&hybrid));
    g.status = Status::Passive;
    assert!(!GAttr::HwpDynamicBoost.present(&g));
    g.status = Status::Off;
    assert_eq!(global_text(GAttr::Status, &g).unwrap(), "off\n");
    assert_eq!(global_text(GAttr::NoTurbo, &g), Err(FsError::Again));
    assert_eq!(global_text(GAttr::TurboPct, &g), Err(FsError::Again));
    assert_eq!(global_text(GAttr::MaxPerfPct, &g).unwrap(), "100\n");

    let g = intel_global();
    assert_eq!(
        parse_global(GAttr::Status, "passive\n", &g),
        Ok(GlobalSetting::Status(Status::Passive))
    );
    assert_eq!(
        parse_global(GAttr::Status, "disable", &g),
        Err(FsError::InvalidParam)
    );
    assert_eq!(
        parse_global(GAttr::NoTurbo, "1\n", &g),
        Ok(GlobalSetting::NoTurbo(1))
    );
    assert_eq!(
        parse_global(GAttr::MaxPerfPct, "80", &g),
        Ok(GlobalSetting::MaxPct(80))
    );
    assert_eq!(
        parse_global(GAttr::MinPerfPct, "x", &g),
        Err(FsError::InvalidParam)
    );
    assert_eq!(
        parse_global(GAttr::TurboPct, "1", &g),
        Err(FsError::NotPermitted)
    );
}

#[test]
fn amd_pstate_global_files() {
    let (_, mut g) = amd();
    assert_eq!(global_text(GAttr::Status, &g).unwrap(), "active\n");
    assert_eq!(global_text(GAttr::Prefcore, &g).unwrap(), "enabled\n");
    assert_eq!(global_text(GAttr::Boost, &g).unwrap(), "1\n");
    g.status = Status::Off;
    assert_eq!(global_text(GAttr::Status, &g).unwrap(), "disable\n");
    assert_eq!(
        parse_global(GAttr::Status, "guided\n", &g),
        Ok(GlobalSetting::Status(Status::Guided))
    );
    assert_eq!(
        parse_global(GAttr::Boost, "0\n", &g),
        Ok(GlobalSetting::Boost(false))
    );
    assert_eq!(
        parse_global(GAttr::Boost, "on", &g),
        Err(FsError::InvalidParam)
    );
}

#[test]
fn a_shell_redirect_truncates_writable_files_only() {
    let w = PolicyAttrINode {
        cpu: 0,
        attr: Attr::ScalingGovernor,
    };
    assert_eq!(w.resize(0), Ok(()));
    let r = PolicyAttrINode {
        cpu: 0,
        attr: Attr::CpuinfoMaxFreq,
    };
    assert_eq!(r.resize(0), Err(FsError::NotPermitted));
    assert_eq!(
        GlobalAttrINode {
            attr: GAttr::Status
        }
        .resize(0),
        Ok(())
    );
    assert_eq!(
        GlobalAttrINode {
            attr: GAttr::TurboPct
        }
        .resize(0),
        Err(FsError::NotPermitted)
    );
}

#[test]
fn schedutil_rate_limit_parses_like_kstrtouint() {
    assert_eq!(parse_rate_limit("2000\n"), Ok(2000));
    assert_eq!(parse_rate_limit("0"), Ok(0));
    assert_eq!(parse_rate_limit("-1\n"), Err(FsError::InvalidParam));
    assert_eq!(parse_rate_limit("1 \n"), Err(FsError::InvalidParam));
    assert_eq!(parse_rate_limit(""), Err(FsError::InvalidParam));
}
