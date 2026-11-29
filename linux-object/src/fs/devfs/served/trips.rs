//! What the requests to served nodes cost: how many of each kind went, how
//! long each took from the call to its answer, and how many turns its
//! caller gave the CPU away waiting. `/proc/gpulink`, which says what went
//! since it was last read.
//!
//! A GPU in a process makes every ioctl of its card a trip to the process
//! and back. When frames got slower than with the driver in the kernel
//! (es2gears 6000 FPS to 1000 on real hardware), nothing said whether the
//! time was in the trips, in how many of them a frame takes, or in the
//! driver: this does, from one `cat`.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering};

/// One kind of request: an op of the link, and for a card's ioctl
/// ([`IOCTL`]) or an RM escape ([`RM_ESCAPE`]) its number besides; and
/// the calls a driver in a process makes of the kernel's syncobj table
/// ([`note_sync`]), which in the kernel were plain calls.
const KINDS: usize = 1024 + DRV_PHASES;
/// Where [`note_sync`] counts.
const SYNC: usize = 768;
/// Where [`note_driver`] counts: a driver's phases inside its answers.
const DRV: usize = 1024;
const DRV_PHASES: usize = 64;
/// The syncobj gateway's ops (`syncobj::wire`), by number.
const SYNC_NAMES: [&str; 16] = [
    "poll_pending",
    "has_pending",
    "attach",
    "abandon",
    "signal",
    "pending_hw",
    "without_fence",
    "first_unusable",
    "by_timeout",
    "describe",
    "wait_ready",
    "timeouts",
    "stats",
    "resv_fences",
    "resv_forget",
    "times",
];
/// A served card's ioctl (`drm_remote::op::IOCTL`): counted by its number.
const IOCTL: u32 = 83;
/// An escape of `/dev/nvidiactl` and the GPUs' nodes, plain and lending
/// (`nvctl::remote::op::RM_ESCAPE`, `RM_ESCAPE_LENDING`): by its number.
const RM_ESCAPE: u32 = 128;
const RM_ESCAPE_LENDING: u32 = 132;

struct Kind {
    count: AtomicU64,
    us: AtomicU64,
    max_us: AtomicU64,
    turns: AtomicU64,
    /// Of `us`: what the server said it spent, and from the answer heard
    /// to the caller on its way again.
    served_us: AtomicU64,
    late_us: AtomicU64,
}

static KINDS_SEEN: [Kind; KINDS] = [const {
    Kind {
        count: AtomicU64::new(0),
        us: AtomicU64::new(0),
        max_us: AtomicU64::new(0),
        turns: AtomicU64::new(0),
        served_us: AtomicU64::new(0),
        late_us: AtomicU64::new(0),
    }
}; KINDS];
/// count, us, turns, served_us, late_us.
const COLS: usize = 5;

/// What each kind had at the last read, and when that was (µs).
static LAST: lock::Mutex<Option<(u64, Vec<[u64; COLS]>)>> = lock::Mutex::new(None);

/// Where `op` (with `a`, its first word) is counted: ops below 256 as
/// themselves, a card's ioctl at 256 and its number, an RM escape at 512
/// and its.
fn kind_of(op: u32, a: u64) -> Option<usize> {
    if op == IOCTL {
        Some(256 + (a & 0xff) as usize)
    } else if op == RM_ESCAPE || op == RM_ESCAPE_LENDING {
        Some(512 + (a & 0xff) as usize)
    } else if op < 256 {
        Some(op as usize)
    } else {
        None
    }
}

/// A request of `op` (first word `a`) took `us` and `turns` turns; the
/// server said it spent `served_us` of it, and the caller went on `late_us`
/// after its answer was heard.
pub fn note(op: u32, a: u64, us: u64, turns: u64, served_us: u64, late_us: u64) {
    let Some(k) = kind_of(op, a) else {
        return;
    };
    let kind = &KINDS_SEEN[k];
    kind.count.fetch_add(1, Ordering::Relaxed);
    kind.us.fetch_add(us, Ordering::Relaxed);
    kind.max_us.fetch_max(us, Ordering::Relaxed);
    kind.turns.fetch_add(turns, Ordering::Relaxed);
    kind.served_us.fetch_add(served_us, Ordering::Relaxed);
    kind.late_us.fetch_add(late_us, Ordering::Relaxed);
}

/// A call of op `op` of the syncobj gateway (`ECLIPSE_SYNCOBJ`) took
/// `us`: a driver in a process, asking the kernel's table.
pub fn note_sync(op: u32, us: u64) {
    let kind = &KINDS_SEEN[SYNC + (op & 0xff) as usize];
    kind.count.fetch_add(1, Ordering::Relaxed);
    kind.us.fetch_add(us, Ordering::Relaxed);
    kind.max_us.fetch_max(us, Ordering::Relaxed);
}

/// A driver's phase `phase` ran `count` times in all `us`, inside its
/// answers ([`zcore_drivers::scheme::times`]): said, and no trip.
pub fn note_driver(phase: u64, count: u64, us: u64) {
    if phase >= DRV_PHASES as u64 {
        return;
    }
    let kind = &KINDS_SEEN[DRV + phase as usize];
    kind.count.fetch_add(count, Ordering::Relaxed);
    kind.us.fetch_add(us, Ordering::Relaxed);
}

fn name(k: usize) -> String {
    if k >= DRV {
        match zcore_drivers::scheme::times::PHASES.get(k - DRV) {
            Some(n) => alloc::format!("drv {n}"),
            None => alloc::format!("drv {}", k - DRV),
        }
    } else if k >= SYNC {
        match SYNC_NAMES.get(k - SYNC) {
            Some(n) => alloc::format!("sync {n}"),
            None => alloc::format!("sync {}", k - SYNC),
        }
    } else if k >= 512 {
        alloc::format!("rm {:#04x}", k - 512)
    } else if k >= 256 {
        alloc::format!("ioctl {:#04x}", k - 256)
    } else {
        alloc::format!("op {k}")
    }
}

/// Where the way there and back of a card's ioctls went, apart for the
/// trips whose server read the request on the caller's CPU (`[1]`) and on
/// another (`[0]`): trips, µs from the request written to the server's
/// read (`wake`), µs from that read to the answer heard less what the
/// server said it spent (`back`), µs from the answer heard to the caller
/// out of its wait (`exit`), and the trips whose `exit` passed
/// [`SLOW_EXIT_US`].
static HOP: [[AtomicU64; HOP_COLS]; 2] = [const { [const { AtomicU64::new(0) }; HOP_COLS] }; 2];
static HOP_LAST: lock::Mutex<[[u64; HOP_COLS]; 2]> = lock::Mutex::new([[0; HOP_COLS]; 2]);
const HOP_COLS: usize = 5;

/// An answer heard and not taken up for this long: the caller's CPU was
/// not given back to it.
pub const SLOW_EXIT_US: u64 = 100;

/// Where the hop of the trip `op` (with `a`, its first word) went; only a
/// card's ioctls are counted.
pub fn note_hop(op: u32, a: u64, wake: u64, back: u64, exit: u64, same_cpu: bool) {
    if !matches!(kind_of(op, a), Some(k) if (256..512).contains(&k)) {
        return;
    }
    let row = &HOP[same_cpu as usize];
    for (col, v) in [1, wake, back, exit, (exit > SLOW_EXIT_US) as u64]
        .iter()
        .enumerate()
    {
        row[col].fetch_add(*v, Ordering::Relaxed);
    }
}

/// The hop since the last read, a line for each placement.
fn hop_report() -> String {
    let now: [[u64; HOP_COLS]; 2] =
        core::array::from_fn(|c| core::array::from_fn(|i| HOP[c][i].load(Ordering::Relaxed)));
    let before = core::mem::replace(&mut *HOP_LAST.lock(), now);
    hop_report_of(&before, &now)
}

fn hop_report_of(before: &[[u64; HOP_COLS]; 2], now: &[[u64; HOP_COLS]; 2]) -> String {
    let mut s = String::new();
    for (c, cpu) in ["other", "same"].iter().enumerate() {
        let d: [u64; HOP_COLS] = core::array::from_fn(|i| now[c][i] - before[c][i]);
        if d[0] == 0 {
            continue;
        }
        let _ = writeln!(
            s,
            "hop {} cpu: {} ioctls, wake_us {} back_us {} exit_us {} slow_exits {}",
            cpu,
            d[0],
            d[1] / d[0],
            d[2] / d[0],
            d[3] / d[0],
            d[4]
        );
    }
    s
}

/// What went since the last read (since boot, the first time), the kinds
/// that took longest in all first; the longest single trip since boot.
pub fn report(now_us: u64) -> String {
    let now: Vec<[u64; COLS]> = KINDS_SEEN
        .iter()
        .map(|k| {
            [
                k.count.load(Ordering::Relaxed),
                k.us.load(Ordering::Relaxed),
                k.turns.load(Ordering::Relaxed),
                k.served_us.load(Ordering::Relaxed),
                k.late_us.load(Ordering::Relaxed),
            ]
        })
        .collect();
    let (since, before) = LAST
        .lock()
        .replace((now_us, now.clone()))
        .unwrap_or((0, alloc::vec![[0; COLS]; KINDS]));
    report_of(now_us.saturating_sub(since), &before, &now) + &hop_report()
}

fn report_of(window_us: u64, before: &[[u64; COLS]], now: &[[u64; COLS]]) -> String {
    let mut rows: Vec<(usize, [u64; COLS])> = now
        .iter()
        .zip(before)
        .enumerate()
        .map(|(k, (n, b))| (k, core::array::from_fn(|i| n[i] - b[i])))
        .filter(|r: &(usize, [u64; COLS])| r.1[0] > 0)
        .collect();
    rows.sort_by_key(|r| core::cmp::Reverse(r.1[1]));
    // The syncobj calls are the driver's of the kernel, not trips to it.
    let trips: u64 = rows.iter().filter(|r| r.0 < SYNC).map(|r| r.1[0]).sum();
    let spent: u64 = rows.iter().filter(|r| r.0 < SYNC).map(|r| r.1[1]).sum();
    let mut s = String::new();
    let _ = writeln!(
        s,
        "{} trips in {} ms, {} us waiting in all",
        trips,
        window_us / 1000,
        spent
    );
    // srv: what the server said it spent; late: from its answer heard to
    // the caller going on. The rest of avg is the way there and back.
    let _ = writeln!(
        s,
        "kind          count  avg_us  max_us  srv_us late_us turns"
    );
    for (k, [count, us, turns, served, late]) in rows.iter().take(32) {
        let _ = writeln!(
            s,
            "{:<12} {:>6} {:>7} {:>7} {:>7} {:>7} {:>5}",
            name(*k),
            count,
            us / count,
            KINDS_SEEN[*k].max_us.load(Ordering::Relaxed),
            served / count,
            late / count,
            turns / count
        );
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hop_says_each_placement_apart_and_leaves_out_one_with_no_trips() {
        let before = [[0u64; HOP_COLS]; 2];
        let mut now = before;
        now[0] = [4, 80, 400, 1200, 1];
        let s = hop_report_of(&before, &now);
        assert_eq!(
            s,
            "hop other cpu: 4 ioctls, wake_us 20 back_us 100 exit_us 300 slow_exits 1\n"
        );
    }

    #[test]
    fn a_card_s_ioctl_is_counted_by_its_number_and_other_ops_by_themselves() {
        assert_eq!(kind_of(IOCTL, 0xc020_6452), Some(256 + 0x52));
        assert_eq!(kind_of(96, 7), Some(96));
        assert_eq!(kind_of(RM_ESCAPE, 0x2a), Some(512 + 0x2a));
        assert_eq!(kind_of(RM_ESCAPE_LENDING, 0x2a), Some(512 + 0x2a));
        assert_eq!(name(512 + 0x2a), "rm 0x2a");
        assert_eq!(name(256 + 0x52), "ioctl 0x52");
        assert_eq!(name(SYNC + 10), "sync wait_ready");
        assert_eq!(name(SYNC + 99), "sync 99");
        assert_eq!(name(DRV + 4), "drv exec implicit");
        assert_eq!(name(DRV + 40), "drv 40");
        assert_eq!(kind_of(300, 0), None);
    }

    #[test]
    fn the_report_says_what_went_in_its_window_longest_first() {
        let mut before = alloc::vec![[0u64; COLS]; KINDS];
        let mut now = before.clone();
        before[83] = [5, 500, 5, 0, 0];
        now[83] = [15, 1500, 25, 0, 0];
        now[256 + 0x52] = [4, 4000, 40, 3000, 200];
        let s = report_of(5_000_000, &before, &now);
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines[0], "14 trips in 5000 ms, 5000 us waiting in all");
        assert!(lines[2].starts_with("ioctl 0x52"), "{}", s);
        assert!(lines[2].contains(" 1000 "), "{}", s);
        // What the server spent, and how late its caller went on.
        assert!(lines[2].contains("    750      50 "), "{}", s);
        assert!(lines[3].starts_with("op 83"), "{}", s);
        assert_eq!(
            lines.len(),
            4,
            "a kind with nothing in the window is not said"
        );
    }

    #[test]
    fn a_driver_s_calls_of_the_syncobj_table_are_said_but_are_no_trips() {
        let before = alloc::vec![[0u64; COLS]; KINDS];
        let mut now = before.clone();
        now[256 + 0x52] = [2, 600, 10, 0, 0];
        now[SYNC + 10] = [8, 4000, 0, 0, 0];
        now[DRV + 3] = [4, 400, 0, 0, 0];
        let s = report_of(1_000_000, &before, &now);
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines[0], "2 trips in 1000 ms, 600 us waiting in all");
        assert!(lines[2].starts_with("sync wait_ready"), "{}", s);
        assert!(lines[2].contains(" 500 "), "{}", s);
        assert!(s.contains("drv exec waits"), "{}", s);
    }
}
