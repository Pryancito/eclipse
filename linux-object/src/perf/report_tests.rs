//! The reports `/proc/perf`, `/proc/<pid>/perf`, `/proc/perf/kernel` and
//! `/proc/perf/top` render, as a reader reads them: the figures a recorded
//! syscall adds show up in its process's table, and the kernel report says
//! whether its figures are of the last window or of the whole uptime.
//!
//! These files are Eclipse's own (Linux has no `/proc/perf`), so the shape
//! asserted is the one `lunarmon` and the docs rely on.

use super::*;
use crate::process::ProcessExt;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::Process;

fn a_process(pid: u64) -> alloc::sync::Arc<Process> {
    Process::create_linux(&zircon_object::task::ROOT_JOB, RamFS::new(), 0, None, pid).unwrap()
}

/// One table row: the syscall's name, then its calls, total ms and avg us.
fn row<'a>(report: &'a str, name: &str) -> Option<Vec<&'a str>> {
    report
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .find(|w| w.first() == Some(&name))
}

/// A process's table lists what it called, busiest first, with the time
/// columns in ms and us of what it took, and the totals line adds it up.
#[test]
fn a_process_report_counts_what_the_process_called() {
    with_interval(1, || {
        let proc = a_process(910_801);
        let p = proc.linux();
        // getpid three times, at 2 us each; write once, at 1 ms.
        for _ in 0..3 {
            record(p, 39, 2_000, true);
        }
        record(p, 1, 1_000_000, true);
        let report = proc_report(p, 910_801);
        assert!(
            report.starts_with("eclipse perf — pid 910801 (?)\n"),
            "{}",
            report
        );
        assert!(
            report.contains("syscalls total: 4   time in syscalls: 1.006 ms"),
            "{}",
            report
        );
        let getpid = row(&report, &name_of(39)).expect("a getpid row");
        assert_eq!(&getpid[1..], ["3", "0.006", "2.00"], "{}", report);
        let write = row(&report, &name_of(1)).expect("a write row");
        assert_eq!(&write[1..], ["1", "1.000", "1000.00"], "{}", report);
        // Busiest first: three calls before one.
        let at = |n: &str| report.find(&alloc::format!("\n  {} ", n)).unwrap();
        assert!(at(&name_of(39)) < at(&name_of(1)), "{}", report);
        // Nothing it did not call.
        assert!(row(&report, &name_of(0)).is_none(), "{}", report);
        // At interval 1 nothing is estimated, and the table does not say so.
        assert!(!report.contains("estimated"), "{}", report);
    });
}

/// With one call in `n` timed, the table says its times are estimates.
#[test]
fn a_sampled_table_says_its_times_are_estimated() {
    with_interval(8, || {
        let proc = a_process(910_802);
        record(proc.linux(), 39, 1_000, true);
        let report = proc_report(proc.linux(), 910_802);
        assert!(
            report.contains("estimated from 1 call in 8 -- PERFSAMPLE=1"),
            "{}",
            report
        );
    });
    // Two is the smallest interval that is not exact mode, and it is the
    // one that says whether the note is about sampling at all or only
    // about sampling hard: at two, every other reading is missing and the
    // time columns are already twice what was measured.
    with_interval(2, || {
        let proc = a_process(910_813);
        record(proc.linux(), 39, 1_000, true);
        let report = proc_report(proc.linux(), 910_813);
        assert!(
            report.contains("estimated from 1 call in 2 -- PERFSAMPLE=1"),
            "{}",
            report
        );
    });
    // And exact mode says nothing, which is what makes the note mean
    // something when it is there.
    with_interval(1, || {
        let proc = a_process(910_814);
        record(proc.linux(), 39, 1_000, true);
        assert!(
            !proc_report(proc.linux(), 910_814).contains("estimated"),
            "exact mode called its own figures estimates"
        );
    });
}

/// `/proc/perf` is the whole machine's: a call any process records is in
/// its count, and its header gives the uptime and the rate.
#[test]
fn the_global_report_counts_every_process() {
    with_interval(1, || {
        // A syscall number past the stats table is counted here alone, so
        // no other test's calls move it.
        let num = (crate::syscall_stats::MAX_SYSCALL as u32).min(PERF_NR as u32 - 1);
        let before = sys_calls_of(num as usize);
        let proc = a_process(910_803);
        record(proc.linux(), num, 5_000, true);
        record(proc.linux(), num, 5_000, true);
        let report = global_report();
        assert!(
            report.starts_with("eclipse perf — system-wide syscall accounting\n"),
            "{}",
            report
        );
        assert!(report.contains("\nuptime:         "), "{}", report);
        assert!(report.contains("\nsyscalls total: "), "{}", report);
        let r = row(&report, &name_of(num)).expect("the syscall's row");
        let calls: u64 = r[1].parse().unwrap();
        assert!(calls >= before + 2, "{} < {} + 2", calls, before);
    });
}

/// The first read of `/proc/perf/kernel` can only give the lifetime
/// average and says to read again; the next one is of the window between
/// the two and gives the lifetime one beside it.
#[test]
fn the_kernel_report_is_of_the_last_window_from_the_second_read() {
    static ALONE: spin::Mutex<()> = spin::Mutex::new(());
    let _alone = ALONE.lock();
    let first = kernel_report();
    let second = kernel_report();
    for report in [&first, &second] {
        assert!(
            report.starts_with("eclipse perf — kernel runtime stats\n"),
            "{}",
            report
        );
        for line in [
            "cpu temp:     ",
            "uptime:       ",
            "idle naps:    ",
            "cores idle now: ",
            "busy attribution: ",
        ] {
            assert!(report.contains(line), "{}: {}", line, report);
        }
    }
    // Whether the first was the lifetime one depends on whether anything
    // read it before; the second always has a window to report on.
    assert!(second.contains("window over"), "{}", second);
    assert!(second.contains("  lifetime:   idle "), "{}", second);
    assert!(!second.contains("run `cat` again"), "{}", second);
}

/// A tick adds to the histogram `/proc/perf/top` renders, and the report
/// counts it.
#[test]
fn a_tick_is_a_sample_in_the_top_report() {
    let before = SAMPLES.lock().total;
    tick(910_804, 910_804, 0, 0x40_1234);
    let after = SAMPLES.lock().total;
    // `try_lock` on the tick path may drop one under contention; a test
    // ticking alone never contends.
    assert!(after > before, "{} -> {}", before, after);
    let report = top_report();
    assert!(
        report.starts_with("eclipse perf — sampled CPU profile (user space)\n"),
        "{}",
        report
    );
    assert!(!report.contains("no samples yet"), "{}", report);
}

/// The data rows of a rendered syscall table: the lines whose second column
/// is a number, so the column header and the sampling note are left out.
fn syscall_rows(report: &str) -> Vec<Vec<&str>> {
    report
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .filter(|w| w.len() == 4 && w[1].parse::<u64>().is_ok())
        .collect()
}

/// The tuning knobs these reports are built around, at the values their
/// own documentation promises.
///
/// Every test here is written in terms of the constant rather than of its
/// value -- `with_interval` takes the interval as an argument, the bucket
/// tests fill `TOP_MAX` entries, the ktop tables are read with
/// `KTOP_ROWS` -- so halving any one of them changes nothing anybody
/// notices. They are all a contract with a reader: the default interval is
/// what `/proc/perf`'s own note promises a reader who did not set
/// `PERFSAMPLE`, and the two caps are what the WARNING line quotes back.
#[test]
fn the_knobs_are_the_ones_the_reports_promise() {
    assert_eq!(DEFAULT_SAMPLE_INTERVAL, 16);
    assert_eq!(PC_BUCKET, 64);
    assert_eq!(TOP_MAX, 4096);
    // Twice the entries, so the probe stops at a load factor of one half.
    assert_eq!(TOP_SLOTS, 2 * TOP_MAX);
    assert_eq!(KTOP_ROWS, 30);
}

/// A process's table counts only the syscall numbers it has room for, and
/// a number past the end is nobody's call rather than everybody's.
///
/// `calls` is asked for every number from 0 to `PERF_NR` by `proc_report`,
/// which never reaches past the end -- so what a number past the end
/// answers is measured nowhere, and a shard that answered "one" for it
/// would put a phantom row in every process's table the day the table
/// shrank.
#[test]
fn a_syscall_number_past_the_table_is_no_calls_at_all() {
    with_interval(1, || {
        let proc = a_process(910_811);
        let p = proc.linux();
        record(p, 39, 1_000, true);
        let perf = p.perf();
        assert_eq!(perf.calls(39), 1);
        assert_eq!(perf.calls(PERF_NR), 0);
        assert_eq!(perf.calls(PERF_NR + 1_000), 0);
        assert_eq!(perf.calls(usize::MAX), 0);
    });
}

/// `/proc/perf`'s header adds up to its own table: the total is the sum of
/// the CALLS column, and the rate is that total per second of uptime.
///
/// Both figures are read off a console by somebody judging whether a box
/// is making syscalls at a sane rate, and the global tables are shared by
/// the whole test binary, so no test can assert an absolute number for
/// them. What a test can assert is that the three figures in the header
/// and the table agree with each other, which is a property of one render
/// and holds whatever else is recording meanwhile.
#[test]
fn the_global_header_adds_up_to_its_own_table() {
    with_interval(1, || {
        let num = (crate::syscall_stats::MAX_SYSCALL as u32).min(PERF_NR as u32 - 1);
        let proc = a_process(910_812);
        for _ in 0..7 {
            record(proc.linux(), num, 1_000, true);
        }
        let report = global_report();
        let header = report
            .lines()
            .find(|l| l.starts_with("syscalls total: "))
            .expect("the totals line");
        let mut w = header.split_whitespace();
        let total: u64 = w.nth(2).unwrap().parse().unwrap();
        let rate: f64 = w
            .next()
            .unwrap()
            .trim_start_matches('(')
            .trim_end_matches("/s")
            .parse()
            .unwrap();
        let uptime: f64 = report
            .lines()
            .find(|l| l.starts_with("uptime:"))
            .and_then(|l| l.split_whitespace().nth(1).map(String::from))
            .unwrap()
            .parse()
            .unwrap();
        let rows = syscall_rows(&report);
        // One row of seven calls is enough to tell a sum from a count of
        // rows, and alone in the binary that is all there is.
        assert!(
            rows.iter().any(|r| r[1].parse::<u64>().unwrap() > 1),
            "{}",
            report
        );
        let summed: u64 = rows.iter().map(|r| r[1].parse::<u64>().unwrap()).sum();
        assert_eq!(
            total, summed,
            "the total is not the sum of its rows: {}",
            report
        );
        // The rate is rounded to whole calls per second by the format, so
        // it is compared within one of them.
        assert!(
            (rate - total as f64 / uptime).abs() <= 1.0,
            "rate {} is not {} over {} s: {}",
            rate,
            total,
            uptime,
            report
        );
    });
}

/// One sample dropped is already a profile with a hole in it, and the
/// WARNING says so.
///
/// The table is never evicted from, so the first dropped sample is the
/// moment the profile stops being of the machine and starts being of the
/// addresses it saw first. There is no "a few are fine" threshold to
/// cross: the test that fills the table drops thousands, and a guard that
/// waited for the second one would read exactly the same.
#[test]
fn a_single_dropped_sample_is_already_warned_about() {
    let out = render_top(10, 1, alloc::vec![(0x1000, 9)]);
    assert!(out.contains("WARNING: the bucket table filled"), "{}", out);
    assert!(out.contains("1 of 10 samples landed"), "{}", out);
    // Shares are of the nine it holds, not of the ten offered.
    assert!(out.contains("100.00%"), "{}", out);
    // And with nothing dropped there is no warning at all.
    let clean = render_top(10, 0, alloc::vec![(0x1000, 10)]);
    assert!(!clean.contains("WARNING"), "{}", clean);
}

/// The profile prints its forty hottest buckets and stops.
///
/// It is read with `cat` on a console: the cap is what keeps a profile of
/// four thousand buckets from scrolling the hot ones off the top of the
/// screen. Nothing else measures it -- the test that fills the table
/// looks the table up by key rather than reading the rendered rows.
#[test]
fn the_profile_prints_its_forty_hottest_buckets_and_stops() {
    let rows: Vec<(u64, u64)> = (0..60)
        .map(|i| ((i as u64 + 1) * PC_BUCKET, 100 - i as u64))
        .collect();
    let out = render_top(rows.iter().map(|r| r.1).sum(), 0, rows);
    let printed: Vec<&str> = out
        .lines()
        .filter(|l| l.trim_start().starts_with(char::is_numeric) && l.contains('%'))
        .collect();
    assert_eq!(printed.len(), 40, "{}", out);
    // Hottest first, so the forty printed are the forty hottest.
    assert!(printed[0].contains(" 100  "), "{}", printed[0]);
    assert!(printed[39].contains(" 61  "), "{}", printed[39]);
}
