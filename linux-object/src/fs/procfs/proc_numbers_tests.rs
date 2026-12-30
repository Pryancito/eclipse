use super::*;

/// The kilobytes on a `/proc/meminfo` line, checking the unit as it goes.
fn mem_kb(text: &str, key: &str) -> u64 {
    let line = text
        .lines()
        .find(|l| l.starts_with(key))
        .unwrap_or_else(|| panic!("{} en {:?}", key, text));
    let rest = line[key.len()..].trim();
    let (n, unit) = rest.split_once(' ').unwrap_or((rest, ""));
    assert_eq!(unit, "kB", "{:?} no esta en kB", line);
    n.parse().unwrap()
}

fn column(line: &str, n: usize) -> &str {
    line.split_whitespace()
        .nth(n)
        .unwrap_or_else(|| panic!("columna {} en {:?}", n, line))
}

fn route_fields(row: &str) -> Vec<&str> {
    assert!(row.ends_with('\n'), "una fila es una linea: {:?}", row);
    row.trim_end().split('\t').collect()
}

// ---------------- el paginador de todo /proc ----------------

/// The second `read(2)` has to carry on from where the first stopped.
///
/// This is the whole of `cat /proc/meminfo` on a file bigger than the
/// buffer, and of a shell's `read` line by line: ignoring the offset
/// repeats the first chunk for ever, and nothing noticed because a test
/// reads a `/proc` file in one call.
#[test]
fn a_reader_that_comes_back_for_more_gets_the_rest_not_the_start() {
    let whole = b"MemTotal:     16384 kB\nMemFree:      12288 kB\n";
    let mut got = Vec::new();
    let mut offset = 0;
    loop {
        let mut buf = [0u8; 7];
        let n = slice_read_at(whole, offset, &mut buf).unwrap();
        if n == 0 {
            break;
        }
        got.extend_from_slice(&buf[..n]);
        offset += n;
    }
    assert_eq!(got, whole);
}

#[test]
fn a_read_takes_what_is_left_and_not_what_the_buffer_would_hold() {
    let whole = b"0.00 0.00\n";
    let mut buf = [0u8; 64];
    assert_eq!(slice_read_at(whole, 6, &mut buf).unwrap(), 4);
    assert_eq!(&buf[..4], b".00\n");
}

#[test]
fn the_end_of_a_proc_file_is_the_end_however_far_past_it_you_ask() {
    let whole = b"1\n";
    let mut buf = [0u8; 8];
    assert_eq!(slice_read_at(whole, 2, &mut buf).unwrap(), 0);
    assert_eq!(slice_read_at(whole, 3, &mut buf).unwrap(), 0);
    assert_eq!(slice_read_at(whole, usize::MAX, &mut buf).unwrap(), 0);
    // A file with nothing in it is at its end from the first read.
    assert_eq!(slice_read_at(&[], 0, &mut buf).unwrap(), 0);
}

/// And the same through a real `/proc/<pid>/stat`, which is the caller
/// that had its own copy of the rule.
#[test]
fn a_pid_file_read_from_the_middle_carries_on_from_there() {
    use crate::process::LinuxProcess;
    use rcore_fs_ramfs::RamFS;

    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        9_000_019,
        "pager",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let inode = ProcPidFileINode {
        pid: 9_000_019,
        kind: ProcPidFileKind::Stat,
    };
    // "9000019 (pager) ..." -- the head of the line is the pid and the
    // name, which do not move between two reads; the counters further
    // along do.
    let line = proc_pid_stat(&proc);
    let head = line.as_bytes();
    let mut buf = [0u8; 7];
    assert_eq!(inode.read_at(8, &mut buf).unwrap(), 7);
    assert_eq!(&buf, &head[8..15]);
    assert_eq!(&buf, b"(pager)");
    // Past the end there is nothing to read, not the start again.
    let mut end = [0u8; 8];
    assert_eq!(inode.read_at(100_000, &mut end).unwrap(), 0);
}

/// `/proc/self` is a symlink whose target is read like a file, so the
/// same rule holds there: a reader that already has the pid asks past the
/// end and has to be told there is nothing more, or `readlink` never
/// stops.
#[test]
fn proc_self_read_past_its_target_is_the_end() {
    let inode = ProcSelfSymINode { thread: false };
    let mut buf = [0u8; 16];
    let n = inode.read_at(0, &mut buf).unwrap();
    let text = core::str::from_utf8(&buf[..n]).unwrap();
    assert!(text.parse::<u64>().is_ok(), "{:?} no es un pid", text);
    assert_eq!(inode.read_at(n, &mut buf).unwrap(), 0);
}

// ---------------- /proc/meminfo ----------------

#[test]
fn meminfo_counts_in_kilobytes_and_says_so_on_every_line() {
    let text = meminfo_text(4 * 1024 * 1024, 16 * 1024 * 1024, 0, 0, 0, 0);
    assert_eq!(mem_kb(&text, "MemTotal:"), 16 * 1024);
    assert_eq!(mem_kb(&text, "MemFree:"), 12 * 1024);
    assert_eq!(mem_kb(&text, "MemAvailable:"), 12 * 1024);
    // No swap device: the keys are there, and zero.
    for key in ["SwapCached:", "SwapTotal:", "SwapFree:"] {
        assert_eq!(mem_kb(&text, key), 0, "{}", key);
    }
    // `free` divides by 1024 again to show MiB: bytes printed here are a
    // machine claiming a thousand times the memory it has.
    for line in text.lines() {
        assert!(line.ends_with(" kB"), "{:?}", line);
    }
}

#[test]
fn free_memory_is_what_is_left_of_the_total_not_the_other_way_round() {
    let text = meminfo_text(1024 * 1024, 4 * 1024 * 1024, 0, 0, 0, 0);
    assert_eq!(mem_kb(&text, "MemFree:"), 3 * 1024);
}

#[test]
fn more_used_than_there_is_means_nothing_free_and_not_a_wrap() {
    let text = meminfo_text(8 * 1024 * 1024, 1024 * 1024, 0, 0, 0, 0);
    assert_eq!(mem_kb(&text, "MemFree:"), 0);
    assert_eq!(mem_kb(&text, "MemAvailable:"), 0);
}

/// Cache a closed program left behind is used memory that is available:
/// `Cached:` says how much, and `MemAvailable:` counts it, as on Linux.
#[test]
fn a_cache_is_used_but_available() {
    const MIB: usize = 1024 * 1024;
    let text = meminfo_text(6 * MIB, 16 * MIB, 0, 0, 4 * MIB, 0);
    assert_eq!(mem_kb(&text, "MemFree:"), 10 * 1024);
    assert_eq!(mem_kb(&text, "Cached:"), 4 * 1024);
    assert_eq!(mem_kb(&text, "MemAvailable:"), 14 * 1024);
    // A cache that claims more than is in use is clamped to what is used.
    let over = meminfo_text(2 * MIB, 16 * MIB, 0, 0, 9 * MIB, 0);
    assert_eq!(mem_kb(&over, "Cached:"), 2 * 1024);
    assert_eq!(mem_kb(&over, "MemAvailable:"), 16 * 1024);
}

/// The kernel's frame reserve is free RAM but not available RAM: user
/// allocations are refused once free RAM is down to it.
#[test]
fn the_kernels_reserve_is_free_but_not_available() {
    const MIB: usize = 1024 * 1024;
    let text = meminfo_text(6 * MIB, 16 * MIB, 0, 0, 4 * MIB, 3 * MIB);
    assert_eq!(mem_kb(&text, "MemFree:"), 10 * 1024);
    assert_eq!(mem_kb(&text, "MemAvailable:"), 11 * 1024);
    // A machine already inside its reserve has only its caches to offer.
    let low = meminfo_text(15 * MIB, 16 * MIB, 0, 0, 2 * MIB, 3 * MIB);
    assert_eq!(mem_kb(&low, "MemFree:"), 1024);
    assert_eq!(mem_kb(&low, "MemAvailable:"), 2 * 1024);
}

/// The kernel heap is a separate arena and its lines only make sense when
/// there is one, so the test is `> 0`: a heap of any size at all is a heap.
#[test]
fn the_kernel_heap_lines_are_there_when_there_is_a_heap_and_not_when_there_is_none() {
    let none = meminfo_text(0, 1024 * 1024, 0, 0, 0, 0);
    assert!(!none.contains("KernelHeap"), "{}", none);
    assert!(meminfo_text(0, 0, 0, 1, 0, 0).contains("KernelHeapTotal:"));

    let some = meminfo_text(0, 1024 * 1024, 3 * 1024 * 1024, 8 * 1024 * 1024, 0, 0);
    assert_eq!(mem_kb(&some, "KernelHeapTotal:"), 8 * 1024);
    assert_eq!(mem_kb(&some, "KernelHeapUsed:"), 3 * 1024);
    assert_eq!(mem_kb(&some, "KernelHeapFree:"), 5 * 1024);
}

// ---------------- /proc/uptime ----------------

/// Four CPUs halted for two seconds each is eight seconds idle, as
/// Linux sums it, even ten seconds after boot.
#[test]
fn the_idle_seconds_of_uptime_are_the_sum_over_the_cpus() {
    assert_eq!(uptime_text(10_000_000_000, 8_000_000_000), "10.00 8.00\n");
    assert_eq!(uptime_text(1_000_000_000, 3_000_000_000), "1.00 3.00\n");
}

/// `%lu.%02lu`: hundredths are cut, not rounded, in both numbers.
#[test]
fn uptime_is_two_numbers_two_truncated_decimals_and_a_newline() {
    assert_eq!(uptime_text(1_234_567_800_000, 0), "1234.56 0.00\n");
    assert_eq!(uptime_text(999_999_999, 5_009_999_999), "0.99 5.00\n");
}

// ---------------- /proc/loadavg ----------------

/// The fourth field is `runnable/total` in that order: `uptime` and every
/// monitoring agent read the half before the slash as the run queue, so
/// swapped it turns an idle machine with many threads into a run queue of
/// hundreds, which is what a pager fires on.
#[test]
fn the_run_queue_of_loadavg_comes_before_the_total() {
    let text = loadavg_text([0.5, 1.25, 2.0], 3, 41, 1234);
    assert_eq!(text, "0.50 1.25 2.00 3/41 1234\n");
}

/// KoIDs are handed out in increasing order, so the last field is the
/// biggest live one. The smallest is whatever has been up longest, which
/// would date every new shell to boot time.
#[test]
fn the_last_pid_of_loadavg_is_the_newest_process_not_the_oldest() {
    use crate::process::LinuxProcess;
    use rcore_fs_ramfs::RamFS;

    let _newest = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        9_000_017,
        "loadavg",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let text = proc_loadavg_content();
    let last: u64 = column(text.trim_end(), 4).parse().unwrap();
    assert!(last >= 9_000_017, "{:?}", text);
}

// ---------------- las lineas de cpu de /proc/stat ----------------

#[test]
fn the_cpu_summary_adds_the_columns_up_one_by_one() {
    let text = cpu_times_text(&[(0, (10, 20, 30)), (1, (1, 2, 3))]);
    let summary = text.lines().next().unwrap();
    assert_eq!(column(summary, 0), "cpu");
    assert_eq!(column(summary, 1), "11"); // user
    assert_eq!(column(summary, 3), "22"); // system
    assert_eq!(column(summary, 4), "33"); // idle
}

/// `top`, `vmstat` and `mpstat` index into the line by position, so a
/// column out of place is a busy machine reading as an idle one.
#[test]
fn each_cpu_line_puts_its_time_in_the_column_its_readers_index() {
    let text = cpu_times_text(&[(0, (7, 0, 0)), (1, (0, 9, 0)), (2, (0, 0, 11))]);
    let lines: Vec<&str> = text.lines().skip(1).collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(column(lines[0], 0), "cpu0");
    assert_eq!(column(lines[0], 1), "7"); // user
    assert_eq!(column(lines[1], 3), "9"); // system
    assert_eq!(column(lines[2], 4), "11"); // idle
                                           // Name plus the ten counters `top` expects, on every line.
    for line in text.lines() {
        assert_eq!(line.split_whitespace().count(), 11, "{:?}", line);
    }
}

/// The row names are the cpus' own logical ids, so a partial SMP bring-up
/// does not rename the cores it did bring up. With `(0..popcount)` the
/// online set {0, 1, 3} printed `cpu0 cpu1 cpu2`: CPU 3's time was lost and
/// CPU 2 — a core that never came online — was reported as a live, idle one.
#[test]
fn a_partial_bring_up_names_each_row_after_the_cpu_whose_time_it_carries() {
    let text = cpu_times_text(&[(0, (5, 0, 0)), (1, (6, 0, 0)), (3, (7, 0, 0))]);
    let lines: Vec<&str> = text.lines().skip(1).collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(column(lines[2], 0), "cpu3");
    assert_eq!(column(lines[2], 1), "7");
    // And the summary still adds up every row it printed.
    assert_eq!(column(text.lines().next().unwrap(), 1), "18");
}

#[test]
fn a_machine_that_counted_no_cpus_still_has_its_summary_line() {
    assert_eq!(cpu_times_text(&[]), "cpu  0 0 0 0 0 0 0 0 0 0\n");
}

// ---------------- /proc/net/route ----------------

#[test]
fn a_route_with_a_gateway_is_the_one_flagged_as_one() {
    let with = route_row("eth0", 0, u32::from_ne_bytes([192, 168, 1, 1]), 0);
    assert_eq!(route_fields(&with)[3], "0003"); // RTF_UP | RTF_GATEWAY
    let without = route_row("eth0", u32::from_ne_bytes([10, 0, 0, 0]), 0, 8);
    assert_eq!(route_fields(&without)[3], "0001"); // RTF_UP
}

#[test]
fn the_mask_of_a_row_is_its_prefix_length_written_out() {
    let slash24 = route_row("eth0", u32::from_ne_bytes([10, 1, 2, 0]), 0, 24);
    assert_eq!(
        route_fields(&slash24)[7],
        alloc::format!("{:08X}", u32::from_ne_bytes([255, 255, 255, 0]))
    );
    let host = route_row("eth0", 0, 0, 32);
    assert_eq!(
        route_fields(&host)[7],
        alloc::format!("{:08X}", u32::from_ne_bytes([255, 255, 255, 255]))
    );
}

/// `route -n` reads the table by column, so the default route's `0` has to
/// be written as eight digits like every other address.
#[test]
fn every_address_in_the_table_is_eight_hex_digits() {
    let row = route_row("eth0", 0, 0, 0);
    let fields = route_fields(&row);
    assert_eq!(fields.len(), 11);
    assert_eq!(fields[0], "eth0");
    assert_eq!(fields[1].len(), 8); // destination
    assert_eq!(fields[2].len(), 8); // gateway
    assert_eq!(fields[7].len(), 8); // mask
}

/// The `cpu` lines with no `iowait`: what the tests above give.
fn cpu_times_text(times: &[(usize, (u64, u64, u64))]) -> String {
    let t: Vec<(usize, (u64, u64, u64, u64))> = times
        .iter()
        .map(|&(c, (u, s, i))| (c, (u, s, i, 0)))
        .collect();
    cpu_times_text_iowait(&t)
}
