//! schedutil's decisions, step by step as `cpufreq_schedutil.c` takes them.

use super::*;

const MS: u64 = 1_000_000;

fn limits() -> SugovLimits {
    SugovLimits {
        cur_khz: 2_000_000,
        min_khz: 800_000,
        max_khz: 5_000_000,
        cpuinfo_max_khz: 5_000_000,
    }
}

#[test]
fn headroom_is_a_quarter() {
    assert_eq!(map_util_perf(800), 1000);
    assert_eq!(effective_cpu_perf(800, 0, 1024), 1000);
    assert_eq!(
        effective_cpu_perf(1000, 0, 1024),
        1024,
        "never above the max"
    );
    assert_eq!(
        effective_cpu_perf(10, 300, 1024),
        300,
        "never under the min"
    );
    assert_eq!(map_util_freq(512, 5_000_000, 1024), 2_500_000);
}

#[test]
fn the_reference_frequency_is_the_max_when_invariant_and_cur_plus_25_when_not() {
    let l = limits();
    assert_eq!(capacity_ref_freq(&l, true), 5_000_000);
    assert_eq!(capacity_ref_freq(&l, false), 2_500_000);
}

#[test]
fn perf_path_asks_for_util_plus_headroom() {
    let mut s = Sugov::new(5000);
    let r = s.update_single_perf(10 * MS, 0, 400, 1024, 1);
    assert_eq!(
        r,
        Some(Request::Perf {
            min: 0,
            target: 500,
            capacity: 1024
        })
    );
    // Within the rate limit (5 ms): nothing.
    assert_eq!(s.update_single_perf(12 * MS, 0, 900, 1024, 2), None);
    let r = s.update_single_perf(15 * MS, 0, 900, 1024, 3);
    assert_eq!(
        r,
        Some(Request::Perf {
            min: 0,
            target: 1024,
            capacity: 1024
        })
    );
}

#[test]
fn a_cpu_that_has_not_idled_keeps_its_target() {
    let mut s = Sugov::new(1000);
    s.update_single_perf(10 * MS, 0, 800, 1024, 5);
    // Utilization fell but the CPU never went idle (same idle-call count).
    let r = s.update_single_perf(20 * MS, 0, 200, 1024, 5);
    assert_eq!(
        r,
        Some(Request::Perf {
            min: 0,
            target: 1000,
            capacity: 1024
        })
    );
    // Once it has idled, it may come down.
    let r = s.update_single_perf(30 * MS, 0, 200, 1024, 6);
    assert_eq!(
        r,
        Some(Request::Perf {
            min: 0,
            target: 250,
            capacity: 1024
        })
    );
}

#[test]
fn freq_path_maps_util_onto_the_max_and_clamps_to_the_limits() {
    let l = limits();
    let mut s = Sugov::new(1000);
    // 400 * 1.25 = 500 of 1024 at 5 GHz.
    let r = s.update_single_freq(10 * MS, 0, 400, 1024, 1, &l, true);
    assert_eq!(r, Some(Request::Freq(2_441_406)));
    // Same answer: no new request.
    assert_eq!(
        s.update_single_freq(20 * MS, 0, 400, 1024, 2, &l, true),
        None
    );
    // Tiny utilization: the policy's minimum.
    let r = s.update_single_freq(30 * MS, 0, 1, 1024, 3, &l, true);
    assert_eq!(r, Some(Request::Freq(800_000)));
    let mut tight = l;
    tight.max_khz = 3_000_000;
    s.limits_changed = true;
    let r = s.update_single_freq(30 * MS + 1, 0, 1000, 1024, 4, &tight, true);
    assert_eq!(r, Some(Request::Freq(3_000_000)), "limits apply at once");
}

#[test]
fn without_invariance_the_reference_is_the_current_clock() {
    let l = limits();
    let mut s = Sugov::new(1000);
    // Full util at 2 GHz: 1024 (capped), times cur + 25 % = 2.5 GHz.
    let r = s.update_single_freq(10 * MS, 0, 1024, 1024, 1, &l, false);
    assert_eq!(r, Some(Request::Freq(2_500_000)));
}

#[test]
fn iowait_boost_doubles_per_wake_and_halves_per_update_without_one() {
    let mut s = Sugov::new(0);
    let t = 100 * MS;
    s.update_common(t, 1024, SCHED_CPUFREQ_IOWAIT, 0);
    assert_eq!(s.iowait_boost, IOWAIT_BOOST_MIN);
    assert_eq!(s.util, map_util_perf(128));
    s.update_common(t + MS, 1024, SCHED_CPUFREQ_IOWAIT, 0);
    assert_eq!(s.iowait_boost, 256);
    s.update_common(t + 2 * MS, 1024, SCHED_CPUFREQ_IOWAIT, 0);
    assert_eq!(s.iowait_boost, 512);
    s.update_common(t + 3 * MS, 1024, SCHED_CPUFREQ_IOWAIT, 0);
    s.update_common(t + 4 * MS, 1024, SCHED_CPUFREQ_IOWAIT, 0);
    assert_eq!(s.iowait_boost, 1024, "capped at the capacity");
    s.update_common(t + 5 * MS, 1024, 0, 0);
    assert_eq!(s.iowait_boost, 512);
    s.update_common(t + 6 * MS, 1024, 0, 0);
    s.update_common(t + 7 * MS, 1024, 0, 0);
    assert_eq!(s.iowait_boost, 128);
    s.update_common(t + 8 * MS, 1024, 0, 0);
    assert_eq!(s.iowait_boost, 0, "under the minimum: gone");
}

#[test]
fn iowait_boost_resets_after_a_tick_without_updates() {
    let mut s = Sugov::new(0);
    let t = 100 * MS;
    s.update_common(t, 1024, SCHED_CPUFREQ_IOWAIT, 0);
    s.update_common(t + MS, 1024, SCHED_CPUFREQ_IOWAIT, 0);
    assert_eq!(s.iowait_boost, 256);
    // Idle for more than a tick, then a new wake from I/O: back to the min.
    s.update_common(t + 10 * MS, 1024, SCHED_CPUFREQ_IOWAIT, 0);
    assert_eq!(s.iowait_boost, IOWAIT_BOOST_MIN);
    s.update_common(t + 20 * MS, 1024, 0, 0);
    assert_eq!(s.iowait_boost, 0);
}

#[test]
fn limits_changed_overrides_the_rate_limit() {
    let mut s = Sugov::new(10_000);
    assert!(s.should_update_freq(20 * MS));
    s.last_freq_update_time = 20 * MS;
    assert!(!s.should_update_freq(21 * MS));
    s.limits_changed = true;
    assert!(s.should_update_freq(21 * MS));
    assert!(s.need_freq_update);
    assert!(!s.limits_changed);
}
