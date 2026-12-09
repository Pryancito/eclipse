//! PELT against the numbers Linux's series gives.

use super::*;

const MS: u64 = 1_000_000;

/// An always-busy or always-idle stretch of `ms`, updated every `step_ms`
/// as the tick would.
fn run(rq: &mut RqPelt, now: &mut u64, ms: u64, busy: bool, freq: u32) {
    if rq.idle == busy {
        rq.update_clock(*now, 1024, freq);
        rq.update_avg(0);
        if busy {
            rq.exit_idle();
        } else {
            rq.enter_idle();
        }
    }
    for _ in 0..ms {
        *now += MS;
        rq.update_clock(*now, 1024, freq);
        rq.update_avg(0);
    }
}

fn fresh() -> (RqPelt, u64) {
    let mut rq = RqPelt::new();
    let now = 1_000 * MS;
    rq.update_clock(now, 1024, 1024);
    rq.enter_idle();
    (rq, now)
}

#[test]
fn decay_halves_every_32_periods() {
    assert_eq!(
        decay_load(1024, 0),
        1023,
        "y^0 rounds down by the table's 0xffffffff"
    );
    assert_eq!(decay_load(1 << 20, 32), (1 << 19) - 1, "halved, then y^0");
    assert_eq!(decay_load(1 << 20, 64), (1 << 18) - 1);
    assert_eq!(decay_load(u32::MAX as u64, 32 * 63 + 1), 0);
    // y = 0.5^(1/32) ~ 0.97857.
    assert_eq!(decay_load(100_000, 1), 97_857);
}

#[test]
fn the_series_sums_to_load_avg_max() {
    // A whole period, every period, forever: 1024 * sum(y^n).
    let c = accumulate_pelt_segments(1, 0, 1024);
    assert_eq!(c, 1024);
    let c = accumulate_pelt_segments(1000, 0, 0);
    assert!(
        (LOAD_AVG_MAX - 1024 - 2..=LOAD_AVG_MAX - 1024).contains(&c),
        "{}",
        c
    );
}

#[test]
fn a_cpu_always_busy_reaches_full_utilization() {
    let (mut rq, mut now) = fresh();
    run(&mut rq, &mut now, 1000, true, 1024);
    assert!(rq.avg.util_avg >= 1000, "{}", rq.avg.util_avg);
    assert!(rq.avg.util_avg <= 1024);
    assert!(
        rq.avg.runnable_avg >= 1000,
        "kernel work counts as one runnable"
    );
}

#[test]
fn idle_halves_utilization_in_32_ms() {
    let (mut rq, mut now) = fresh();
    run(&mut rq, &mut now, 1000, true, 1024);
    let full = rq.avg.util_avg;
    run(&mut rq, &mut now, 32, false, 1024);
    let half = rq.avg.util_avg;
    assert!(half.abs_diff(full / 2) <= full / 50, "{} -> {}", full, half);
    run(&mut rq, &mut now, 32, false, 1024);
    assert!(rq.avg.util_avg.abs_diff(full / 4) <= full / 50);
}

#[test]
fn half_busy_is_half_utilization() {
    let (mut rq, mut now) = fresh();
    for _ in 0..200 {
        run(&mut rq, &mut now, 2, true, 1024);
        run(&mut rq, &mut now, 2, false, 1024);
    }
    let u = rq.avg.util_avg;
    assert!((440..=600).contains(&u), "{}", u);
}

#[test]
fn half_busy_at_half_the_clock_is_a_quarter_of_the_cpu() {
    // `clock_pelt`: the same busy time at half the frequency is half the
    // work, so half as much utilization.
    let (mut rq, mut now) = fresh();
    for _ in 0..200 {
        run(&mut rq, &mut now, 2, true, 512);
        run(&mut rq, &mut now, 2, false, 512);
    }
    let u = rq.avg.util_avg;
    assert!((200..=320).contains(&u), "{}", u);
    assert_eq!(rq.lost_idle_time, 0, "never saturated");
}

#[test]
fn always_busy_at_half_the_clock_still_saturates() {
    // A CPU with no idle time has no spare capacity at any frequency: its
    // signal must reach the top so the governor raises the clock.
    let (mut rq, mut now) = fresh();
    run(&mut rq, &mut now, 3000, true, 512);
    assert!(rq.avg.util_avg >= 1000, "{}", rq.avg.util_avg);
    // Going idle then loses the time the clock lagged, rather than counting
    // it as the idle it never was.
    let lag = rq.clock_task - rq.clock_pelt;
    run(&mut rq, &mut now, 1, false, 512);
    assert_eq!(rq.lost_idle_time, lag);
}

#[test]
fn removing_a_signal_never_underflows() {
    let mut a = SchedAvg::new();
    a.attach(300, 300);
    a.remove(500, 500);
    assert_eq!(a.util_avg, 0);
    assert_eq!(a.util_sum, 0);
    assert_eq!(a.runnable_sum, 0);
    let mut a = SchedAvg::new();
    a.attach(600, 400);
    a.remove(200, 100);
    assert_eq!(a.util_avg, 400);
    assert_eq!(a.runnable_avg, 300);
    a.update_load_avg();
    assert_eq!(a.util_avg, 400, "sums and averages agree");
    assert_eq!(a.runnable_avg, 300);
}

#[test]
fn a_new_thread_gets_half_of_what_is_spare() {
    let mut t = TaskPelt::new();
    let mut rq = SchedAvg::new();
    t.post_init(0, &rq, 1024);
    assert_eq!(t.avg.util_avg, 512, "idle CPU: half of it");
    rq.util_avg = 600;
    rq.runnable_avg = 2048;
    t.post_init(0, &rq, 1024);
    // 600 * 1024 / 2049 = 299, under the cap of (1024 - 600) / 2 = 212.
    assert_eq!(t.avg.util_avg, 212);
    rq.runnable_avg = 6000;
    t.post_init(0, &rq, 1024);
    assert_eq!(t.avg.util_avg, 102);
    rq.util_avg = 1024;
    t.post_init(0, &rq, 1024);
    assert_eq!(t.avg.util_avg, 0, "nothing spare");
    assert_eq!(t.avg.runnable_avg, t.avg.util_avg);
}

/// A thread that runs `on` ms and sleeps `off` ms, `n` times.
fn duty(t: &mut TaskPelt, now: &mut u64, on: u64, off: u64, n: u32, freq: u32) {
    for _ in 0..n {
        t.on_rq = true;
        t.advance(*now, false, 1024, freq);
        *now += on * MS;
        t.advance(*now, true, 1024, freq);
        t.on_rq = false;
        t.util_est_update(true, 1024);
        *now += off * MS;
    }
}

#[test]
fn a_thread_signal_follows_its_duty_cycle() {
    let mut t = TaskPelt::new();
    t.post_init(0, &SchedAvg::new(), 1024);
    let mut now = 0;
    duty(&mut t, &mut now, 3, 1, 300, 1024);
    assert!(t.avg.util_avg >= 700, "{}", t.avg.util_avg);
    let mut t = TaskPelt::new();
    t.post_init(0, &SchedAvg::new(), 1024);
    let mut now = 0;
    duty(&mut t, &mut now, 1, 9, 100, 1024);
    assert!((60..=160).contains(&t.avg.util_avg), "{}", t.avg.util_avg);
}

#[test]
fn util_est_remembers_the_size_of_a_thread_across_a_long_sleep() {
    let mut t = TaskPelt::new();
    t.post_init(0, &SchedAvg::new(), 1024);
    let mut now = 0;
    // Busy 8 ms of every 10: the estimate tracks the peak at each sleep.
    duty(&mut t, &mut now, 8, 2, 100, 1024);
    let est = t.util_est_raw();
    assert!(est >= 700, "{}", est);
    // A 320 ms sleep decays util_avg to nothing...
    now += 320 * MS;
    t.on_rq = true;
    t.advance(now, false, 1024, 1024);
    assert!(t.avg.util_avg < 10);
    // ...but the estimate is what it slept with.
    assert_eq!(t.util_est_raw(), est);
    assert_eq!(t.task_util_est(), est);
}

#[test]
fn util_est_rises_at_once_and_falls_by_quarters() {
    let mut t = TaskPelt::new();
    t.avg.util_avg = 800;
    t.avg.runnable_avg = 800;
    t.util_est_update(true, 1024);
    assert_eq!(t.util_est_raw(), 800);
    // No new running since: a second dequeue changes nothing.
    t.avg.util_avg = 100;
    t.avg.runnable_avg = 100;
    t.util_est_update(true, 1024);
    assert_eq!(t.util_est_raw(), 800);
    t.util_est &= !UTIL_AVG_UNCHANGED;
    t.util_est_update(true, 1024);
    // 800 - (800 - 100) / 4 = 625.
    assert_eq!(t.util_est_raw(), 625);
    // Not a sleep: untouched.
    t.util_est &= !UTIL_AVG_UNCHANGED;
    t.util_est_update(false, 1024);
    assert_eq!(t.util_est_raw(), 625);
    // It waited for the CPU (runnable well above util): not trusted.
    t.avg.runnable_avg = 400;
    t.util_est_update(true, 1024);
    assert_eq!(t.util_est_raw(), 625);
    // Within 1 %: kept.
    t.util_est &= !UTIL_AVG_UNCHANGED;
    t.avg.util_avg = 620;
    t.avg.runnable_avg = 620;
    t.util_est_update(true, 1024);
    assert_eq!(t.util_est_raw(), 625);
}

#[test]
fn cpu_util_takes_the_highest_signal_under_capacity() {
    let mut l = CpuLoad {
        util_avg: 300,
        runnable_avg: 500,
        util_est: 400,
        nr_running: 2,
        freq_scale: 1024,
        cpu_scale: 1024,
    };
    assert_eq!(cpu_util(&l, false), 400);
    assert_eq!(cpu_util(&l, true), 500);
    l.runnable_avg = 3000;
    assert_eq!(cpu_util(&l, true), 1024);
}

#[test]
fn time_running_backwards_is_ignored() {
    let mut a = SchedAvg::new();
    a.last_update_time = 10 * MS;
    assert!(!a.update(5 * MS, true, 1, true));
    assert_eq!(a.last_update_time, 5 * MS);
    assert!(
        !a.update(5 * MS + 1000, true, 1, true),
        "under 1024 ns: nothing"
    );
}

#[test]
fn many_small_stretches_sum_like_one() {
    // Inside a period the inline path and `accumulate_sum` must agree, and
    // across periods the result must not depend on how often it is updated
    // within a period.
    let mut a = SchedAvg::new();
    let mut b = SchedAvg::new();
    let mut now = 0u64;
    for _ in 0..5000 {
        now += 3 * 1024 + 512;
        a.update(now, true, 1, true);
    }
    b.update(now, true, 1, true);
    // 17.5 ms of running from nothing, in 5000 stretches or in one: the
    // same 1 - y^17 of a CPU, give or take rounding.
    assert!(
        a.util_avg.abs_diff(b.util_avg) <= 2,
        "{} {}",
        a.util_avg,
        b.util_avg
    );
    assert!((300..=330).contains(&b.util_avg), "{}", b.util_avg);
    assert_eq!(a.last_update_time, b.last_update_time);
    // Within one period: identical state.
    let mut c = SchedAvg::new();
    let mut d = SchedAvg::new();
    for i in 1..=9u64 {
        c.update_load_sum(i * 100 * 1024, true, 2, true);
    }
    d.update_load_sum(900 * 1024, true, 2, true);
    assert_eq!(c, d);
}
