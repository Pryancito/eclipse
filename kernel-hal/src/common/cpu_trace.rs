//! A record of how each CPU really ran, for designing a clock/idle policy
//! from data taken on the machine itself: `/proc/perf/cpu`.
//!
//! Measurement only. Nothing here chooses a clock, a C-state or a run queue;
//! it reads what the hardware and the scheduler did and keeps it. Two kinds
//! of data:
//!
//! - **Since boot**, per CPU, lock-free counters: how long each idle nap
//!   lasted and how long each stretch of work between two naps lasted (log2
//!   histograms), and how much awake time each CPU spent in each 200 MHz band
//!   of its real clock.
//! - **The last [`ROWS_PER_CPU`] seconds**, per CPU, one row a second, taken
//!   by that CPU from its own timer tick: real clock (APERF/MPERF on x86_64),
//!   share awake, share busy, naps, temperature, the HWP ratio and request the
//!   hardware holds, throttling seen in the window, and its run-queue length.
//!
//! A CPU that sleeps through whole seconds without a tick writes no row for
//! them: the next row's time says how long it was away, and its nap counters
//! cover the gap.
//!
//! Off with `CPUTRACE=0`.

use crate::config::MAX_CORE_NUM;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering::Relaxed};
use spin::{Mutex, Once};

/// Length of one row's window.
pub const WINDOW_NS: u64 = 1_000_000_000;
/// Rows each CPU keeps: twenty minutes of one-second windows.
pub const ROWS_PER_CPU: usize = 1200;
/// Log2 buckets of the nap and work histograms: index 0 is under 1 us, index
/// `i` is `[2^(i-1), 2^i)` us, the last one everything from about 0.5 s up.
pub const HIST_BUCKETS: usize = 21;
/// 200 MHz bands of the clock histogram; the last one is 6.2 GHz and up.
pub const MHZ_BANDS: usize = 32;
/// Width of one clock band.
pub const MHZ_BAND: u32 = 200;

/// `throttle` bits of a [`HwSample`] / [`Row`].
pub mod thr {
    /// The core's thermal circuit (or PROCHOT#) holds it down at the sample.
    pub const CORE_THERMAL_NOW: u8 = 1 << 0;
    /// A power limit holds the core down at the sample.
    pub const CORE_POWER_NOW: u8 = 1 << 1;
    /// The core was held for heat at some time in the window (sticky log).
    pub const CORE_THERMAL_LOG: u8 = 1 << 2;
    /// The core was held by a power limit at some time in the window.
    pub const CORE_POWER_LOG: u8 = 1 << 3;
    /// Package-wide, the same four (read by CPU 0 only).
    pub const PKG_THERMAL_NOW: u8 = 1 << 4;
    pub const PKG_POWER_NOW: u8 = 1 << 5;
    pub const PKG_THERMAL_LOG: u8 = 1 << 6;
    pub const PKG_POWER_LOG: u8 = 1 << 7;
}

/// What the architecture read from the hardware when a window closed. Every
/// field has an "unknown" spelling, for a VM or an architecture without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HwSample {
    /// Average clock while awake over the window, MHz; 0 = unknown.
    pub mhz: u16,
    /// Share of the window awake (C0) by the hardware's count, thousandths;
    /// `u16::MAX` = unknown.
    pub awake_pm: u16,
    /// Temperature in degrees C; `i8::MIN` = unknown.
    pub temp_c: i8,
    /// Ratio the core was at when the window closed (x 100 MHz); 0 = unknown.
    pub ratio: u8,
    /// HWP/CPPC request read back: desired, maximum, EPP; 0 = none.
    pub req_des: u8,
    pub req_max: u8,
    pub epp: u8,
    /// [`thr`] bits.
    pub throttle: u8,
}

impl Default for HwSample {
    fn default() -> Self {
        HwSample {
            mhz: 0,
            awake_pm: u16::MAX,
            temp_c: i8::MIN,
            ratio: 0,
            req_des: 0,
            req_max: 0,
            epp: 0,
            throttle: 0,
        }
    }
}

/// One second of one CPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Row {
    /// Boot-clock time the window closed, ms.
    pub t_ms: u32,
    /// Share of the window not halted, by the kernel's own nap clock.
    pub busy_pm: u16,
    /// Naps the CPU took in the window (saturates).
    pub naps: u16,
    /// Tasks runnable on this CPU when the window closed; 255 = unknown.
    pub runnable: u8,
    /// L2 and L3 hit shares over the window, thousandths (`cache_stat`);
    /// `u16::MAX` = unknown.
    pub l2_pm: u16,
    pub l3_pm: u16,
    pub hw: HwSampleRow,
}

/// [`HwSample`] as stored (the same fields, `Default` all zero so a `Row` can
/// be zero-filled).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HwSampleRow {
    pub mhz: u16,
    pub awake_pm: u16,
    pub temp_c: i8,
    pub ratio: u8,
    pub req_des: u8,
    pub req_max: u8,
    pub epp: u8,
    pub throttle: u8,
}

impl From<HwSample> for HwSampleRow {
    fn from(h: HwSample) -> Self {
        HwSampleRow {
            mhz: h.mhz,
            awake_pm: h.awake_pm,
            temp_c: h.temp_c,
            ratio: h.ratio,
            req_des: h.req_des,
            req_max: h.req_max,
            epp: h.epp,
            throttle: h.throttle,
        }
    }
}

// ── since boot, lock-free ───────────────────────────────────────────────────

static NAP_HIST: [[AtomicU64; HIST_BUCKETS]; MAX_CORE_NUM] =
    [const { [const { AtomicU64::new(0) }; HIST_BUCKETS] }; MAX_CORE_NUM];
static WORK_HIST: [[AtomicU64; HIST_BUCKETS]; MAX_CORE_NUM] =
    [const { [const { AtomicU64::new(0) }; HIST_BUCKETS] }; MAX_CORE_NUM];
/// Awake ms per 200 MHz band.
static MHZ_HIST: [[AtomicU64; MHZ_BANDS]; MAX_CORE_NUM] =
    [const { [const { AtomicU64::new(0) }; MHZ_BANDS] }; MAX_CORE_NUM];
static NAP_NS: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];
static NAPS: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];
static LAST_NAP_END: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];

/// Window bookkeeping, touched only by the CPU itself.
static WIN_START: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];
static WIN_NAP_NS: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];
static WIN_NAPS: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];

/// What does not change on a CPU: its core type and its HWP/CPPC bounds,
/// packed by [`pack_info`]; 0 = not known.
static INFO: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];
/// Whether this CPU's ring could be allocated (and so whether it records).
static HAS_RING: [AtomicBool; MAX_CORE_NUM] = [const { AtomicBool::new(false) }; MAX_CORE_NUM];
/// 0 = not decided yet, 1 = on, 2 = off (`CPUTRACE=0`).
static STATE: AtomicU8 = AtomicU8::new(0);

struct Ring {
    rows: Vec<Row>,
    /// Next slot to write.
    head: usize,
    /// Rows written so far (saturates at capacity).
    len: usize,
}

static RINGS: [Once<Mutex<Ring>>; MAX_CORE_NUM] = [const { Once::new() }; MAX_CORE_NUM];

/// Latch the boot switch. Called once from the primary's init, before any
/// timer tick can ask.
pub fn configure(cmdline: &str) {
    let off = crate::cmdline::is_off(cmdline, "CPUTRACE");
    STATE.store(if off { 2 } else { 1 }, Relaxed);
}

fn on() -> bool {
    STATE.load(Relaxed) == 1
}

/// Allocate the calling CPU's ring. Run once per CPU at bring-up, in thread
/// context (the timer tick never allocates). A failed allocation leaves that
/// CPU without rows; its histograms still count.
pub fn init_cpu(cpu: usize) {
    if !on() || cpu >= MAX_CORE_NUM {
        return;
    }
    let mut rows = Vec::new();
    if rows.try_reserve_exact(ROWS_PER_CPU).is_err() {
        return;
    }
    rows.resize(ROWS_PER_CPU, Row::default());
    RINGS[cpu].call_once(|| {
        Mutex::new(Ring {
            rows,
            head: 0,
            len: 0,
        })
    });
    HAS_RING[cpu].store(true, Relaxed);
}

/// The bucket of [`HIST_BUCKETS`] a duration falls in.
pub fn bucket(ns: u64) -> usize {
    let us = ns / 1000;
    if us == 0 {
        0
    } else {
        ((64 - us.leading_zeros()) as usize).min(HIST_BUCKETS - 1)
    }
}

/// Account one nap of `cpu`, from `start_ns` to `end_ns` on the boot clock.
/// Called by each architecture's idle routine right after the halt.
pub fn note_nap(cpu: usize, start_ns: u64, end_ns: u64) {
    if !on() || cpu >= MAX_CORE_NUM {
        return;
    }
    let ns = end_ns.saturating_sub(start_ns);
    NAP_NS[cpu].fetch_add(ns, Relaxed);
    NAPS[cpu].fetch_add(1, Relaxed);
    NAP_HIST[cpu][bucket(ns)].fetch_add(1, Relaxed);
    let last = LAST_NAP_END[cpu].swap(end_ns, Relaxed);
    if last != 0 && start_ns > last {
        WORK_HIST[cpu][bucket(start_ns - last)].fetch_add(1, Relaxed);
    }
}

/// Pack a CPU's fixed facts for [`set_info`]: core type (CPUID.1AH: 0x20
/// Atom/E-core, 0x40 Core/P-core, 0 = not hybrid) and the HWP/CPPC lowest,
/// most efficient, guaranteed and highest performance levels.
pub fn pack_info(core_type: u8, lowest: u8, efficient: u8, guaranteed: u8, highest: u8) -> u64 {
    1 << 63
        | (core_type as u64) << 32
        | (lowest as u64) << 24
        | (efficient as u64) << 16
        | (guaranteed as u64) << 8
        | highest as u64
}

pub fn set_info(cpu: usize, packed: u64) {
    if cpu < MAX_CORE_NUM {
        INFO[cpu].store(packed, Relaxed);
    }
}

/// From the calling CPU's timer tick: when its window is a second old, take
/// the hardware sample (`hw` is only called then) and keep one row.
pub fn tick(cpu: usize, now_ns: u64, hw: impl FnOnce() -> HwSample, runnable: impl FnOnce() -> u8) {
    if !on() || cpu >= MAX_CORE_NUM {
        return;
    }
    let start = WIN_START[cpu].load(Relaxed);
    if start != 0 && now_ns.wrapping_sub(start) < WINDOW_NS {
        return;
    }
    let nap_ns = NAP_NS[cpu].load(Relaxed);
    let naps = NAPS[cpu].load(Relaxed);
    let p_nap_ns = WIN_NAP_NS[cpu].swap(nap_ns, Relaxed);
    let p_naps = WIN_NAPS[cpu].swap(naps, Relaxed);
    WIN_START[cpu].store(now_ns, Relaxed);
    let sample = hw();
    if start == 0 {
        return; // first look: nothing to subtract from yet
    }
    let dt = now_ns.saturating_sub(start).max(1);
    let (l2_pm, l3_pm) = crate::cache_stat::window(cpu);
    let row = Row {
        t_ms: (now_ns / 1_000_000) as u32,
        busy_pm: busy_permille(nap_ns.saturating_sub(p_nap_ns), dt),
        naps: naps.saturating_sub(p_naps).min(u16::MAX as u64) as u16,
        runnable: runnable(),
        l2_pm,
        l3_pm,
        hw: sample.into(),
    };
    if sample.mhz != 0 && sample.awake_pm != u16::MAX {
        let awake_ms = dt / 1_000_000 * sample.awake_pm as u64 / 1000;
        let band = ((sample.mhz as u32 / MHZ_BAND) as usize).min(MHZ_BANDS - 1);
        MHZ_HIST[cpu][band].fetch_add(awake_ms, Relaxed);
    }
    if !HAS_RING[cpu].load(Relaxed) {
        return;
    }
    // `try_lock`: a reader on this same CPU may hold it under the tick; that
    // second's row is then lost, which is better than a deadlock.
    if let Some(ring) = RINGS[cpu].get() {
        if let Some(mut r) = ring.try_lock() {
            let cap = r.rows.len();
            let head = r.head;
            r.rows[head] = row;
            r.head = (head + 1) % cap;
            r.len = (r.len + 1).min(cap);
        }
    }
}

/// The share of `dt` not spent halted, in thousandths.
pub fn busy_permille(nap_ns: u64, dt_ns: u64) -> u16 {
    if dt_ns == 0 {
        return 0;
    }
    let idle = (nap_ns as u128 * 1000 / dt_ns as u128).min(1000) as u16;
    1000 - idle
}

/// Everything recorded, for `/proc/perf/cpu`.
pub struct Snapshot {
    pub on: bool,
    pub cpus: Vec<CpuSnapshot>,
}

pub struct CpuSnapshot {
    pub info: u64,
    pub naps: [u64; HIST_BUCKETS],
    pub work: [u64; HIST_BUCKETS],
    pub mhz_ms: [u64; MHZ_BANDS],
    /// Oldest first.
    pub rows: Vec<Row>,
}

/// Copy out what `cpus` CPUs recorded. Rows are copied under each ring's lock
/// with nothing else done there.
pub fn snapshot(cpus: usize) -> Snapshot {
    let cpus = cpus.min(MAX_CORE_NUM);
    let mut out = Vec::with_capacity(cpus);
    for cpu in 0..cpus {
        let mut rows = Vec::new();
        if let Some(ring) = RINGS[cpu].get() {
            let r = ring.lock();
            let cap = r.rows.len();
            if rows.try_reserve_exact(r.len).is_ok() {
                let first = (r.head + cap - r.len) % cap;
                for i in 0..r.len {
                    rows.push(r.rows[(first + i) % cap]);
                }
            }
        }
        out.push(CpuSnapshot {
            info: INFO[cpu].load(Relaxed),
            naps: core::array::from_fn(|i| NAP_HIST[cpu][i].load(Relaxed)),
            work: core::array::from_fn(|i| WORK_HIST[cpu][i].load(Relaxed)),
            mhz_ms: core::array::from_fn(|i| MHZ_HIST[cpu][i].load(Relaxed)),
            rows,
        });
    }
    Snapshot {
        on: on(),
        cpus: out,
    }
}

fn bucket_label(i: usize) -> String {
    match i {
        0 => String::from("<1us"),
        _ if i == HIST_BUCKETS - 1 => alloc::format!(">={}", dur_label(1u64 << (i - 1))),
        _ => alloc::format!("<{}", dur_label(1u64 << i)),
    }
}

fn dur_label(us: u64) -> String {
    if us >= 1000 {
        alloc::format!("{}ms", us / 1000)
    } else {
        alloc::format!("{}us", us)
    }
}

/// Render a snapshot as `/proc/perf/cpu`: a header, the since-boot
/// histograms one line per CPU, then every row as space-separated columns,
/// in time order across CPUs, so the file can be read as a table.
pub fn render(s: &Snapshot, policy: Option<&str>, uptime_ns: u64) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# eclipse cpu trace v2 -- measurement only (CPUTRACE=0 turns it off)"
    );
    let _ = writeln!(
        out,
        "# uptime {:.1} s, window {} ms, up to {} rows per cpu",
        uptime_ns as f64 / 1e9,
        WINDOW_NS / 1_000_000,
        ROWS_PER_CPU
    );
    if !s.on {
        let _ = writeln!(out, "# off on this boot (CPUTRACE=0)");
        return out;
    }
    let _ = writeln!(
        out,
        "policy {}",
        policy.unwrap_or("n/a (a VM, or no OS P-state control)")
    );
    for (cpu, c) in s.cpus.iter().enumerate() {
        if c.info >> 63 == 0 {
            continue;
        }
        let kind = match (c.info >> 32) as u8 {
            0x20 => "E-core",
            0x40 => "P-core",
            0 => "core",
            _ => "other",
        };
        let _ = writeln!(
            out,
            "info cpu{} {} perf lowest {} efficient {} guaranteed {} highest {}",
            cpu,
            kind,
            (c.info >> 24) as u8,
            (c.info >> 16) as u8,
            (c.info >> 8) as u8,
            c.info as u8
        );
    }
    let _ = write!(out, "# nap/work buckets:");
    for i in 0..HIST_BUCKETS {
        let _ = write!(out, " {}", bucket_label(i));
    }
    let _ = writeln!(out);
    for (cpu, c) in s.cpus.iter().enumerate() {
        let _ = write!(out, "naps cpu{}", cpu);
        for v in c.naps {
            let _ = write!(out, " {}", v);
        }
        let _ = writeln!(out);
    }
    for (cpu, c) in s.cpus.iter().enumerate() {
        let _ = write!(out, "work cpu{}", cpu);
        for v in c.work {
            let _ = write!(out, " {}", v);
        }
        let _ = writeln!(out);
    }
    let _ = writeln!(
        out,
        "# clock: awake ms per {} MHz band, from 0 MHz up ({} bands)",
        MHZ_BAND, MHZ_BANDS
    );
    for (cpu, c) in s.cpus.iter().enumerate() {
        if c.mhz_ms.iter().all(|&v| v == 0) {
            continue;
        }
        let _ = write!(out, "mhz cpu{}", cpu);
        for v in c.mhz_ms {
            let _ = write!(out, " {}", v);
        }
        let _ = writeln!(out);
    }
    let _ = writeln!(
        out,
        "# rows: t_ms cpu mhz awake_pm busy_pm naps temp_c ratio req_des req_max epp throttle runnable l2_hit_pm l3_hit_pm"
    );
    let _ = writeln!(
        out,
        "# (-) = unknown; throttle bits: 1 core-heat-now 2 core-power-now 4 core-heat-in-window \
         8 core-power-in-window 16/32/64/128 the same for the package"
    );
    // Merge the per-CPU rings (each already in time order) by time.
    let mut idx: Vec<usize> = alloc::vec![0; s.cpus.len()];
    loop {
        let mut best: Option<(usize, u32)> = None;
        for (cpu, c) in s.cpus.iter().enumerate() {
            if let Some(r) = c.rows.get(idx[cpu]) {
                if best.is_none_or(|(_, t)| r.t_ms < t) {
                    best = Some((cpu, r.t_ms));
                }
            }
        }
        let Some((cpu, _)) = best else { break };
        let r = &s.cpus[cpu].rows[idx[cpu]];
        idx[cpu] += 1;
        row_line(&mut out, cpu, r);
    }
    out
}

fn row_line(out: &mut String, cpu: usize, r: &Row) {
    let h = &r.hw;
    let _ = write!(out, "{} {} ", r.t_ms, cpu);
    if h.mhz == 0 {
        out.push('-');
    } else {
        let _ = write!(out, "{}", h.mhz);
    }
    if h.awake_pm == u16::MAX {
        out.push_str(" -");
    } else {
        let _ = write!(out, " {}", h.awake_pm);
    }
    let _ = write!(out, " {} {}", r.busy_pm, r.naps);
    if h.temp_c == i8::MIN {
        out.push_str(" -");
    } else {
        let _ = write!(out, " {}", h.temp_c);
    }
    let _ = write!(
        out,
        " {} {} {} {} {}",
        h.ratio, h.req_des, h.req_max, h.epp, h.throttle
    );
    if r.runnable == u8::MAX {
        out.push_str(" -");
    } else {
        let _ = write!(out, " {}", r.runnable);
    }
    for pm in [r.l2_pm, r.l3_pm] {
        if pm == u16::MAX {
            out.push_str(" -");
        } else {
            let _ = write!(out, " {}", pm);
        }
    }
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_are_log2_microseconds() {
        assert_eq!(bucket(0), 0);
        assert_eq!(bucket(999), 0);
        assert_eq!(bucket(1_000), 1); // [1, 2) us
        assert_eq!(bucket(1_999), 1);
        assert_eq!(bucket(2_000), 2); // [2, 4) us
        assert_eq!(bucket(100_000), 7); // 100 us is in [64, 128)
        assert_eq!(bucket(4_000_000), 12); // the 4 ms tick: [2048, 4096) us
        assert_eq!(bucket(u64::MAX), HIST_BUCKETS - 1);
        assert_eq!(bucket_label(0), "<1us");
        assert_eq!(bucket_label(7), "<128us");
        assert_eq!(bucket_label(12), "<4ms");
        assert_eq!(bucket_label(HIST_BUCKETS - 1), ">=524ms");
    }

    #[test]
    fn busy_is_what_was_not_halted() {
        assert_eq!(busy_permille(0, 1000), 1000);
        assert_eq!(busy_permille(250, 1000), 750);
        assert_eq!(busy_permille(1000, 1000), 0);
        // A nap counted a hair past the window edge is still "all idle".
        assert_eq!(busy_permille(1001, 1000), 0);
        assert_eq!(busy_permille(5, 0), 0);
    }

    #[test]
    fn info_packs_and_reads_back() {
        let p = pack_info(0x40, 8, 12, 36, 52);
        assert_eq!(p >> 63, 1);
        assert_eq!((p >> 32) as u8, 0x40);
        assert_eq!((p >> 24) as u8, 8);
        assert_eq!((p >> 16) as u8, 12);
        assert_eq!((p >> 8) as u8, 36);
        assert_eq!(p as u8, 52);
    }

    fn row(t_ms: u32, mhz: u16) -> Row {
        Row {
            t_ms,
            busy_pm: 500,
            naps: 9,
            runnable: 2,
            l2_pm: 912,
            l3_pm: 400,
            hw: HwSampleRow {
                mhz,
                awake_pm: 600,
                temp_c: 71,
                ratio: 45,
                req_des: 0,
                req_max: 49,
                epp: 0,
                throttle: thr::CORE_POWER_LOG,
            },
        }
    }

    #[test]
    fn rows_merge_in_time_order_with_unknowns_as_dashes() {
        let mut unknown = Row {
            t_ms: 1500,
            busy_pm: 10,
            naps: 3,
            runnable: u8::MAX,
            l2_pm: u16::MAX,
            l3_pm: u16::MAX,
            hw: HwSample::default().into(),
        };
        unknown.hw.awake_pm = u16::MAX;
        let cpu = |rows: Vec<Row>| CpuSnapshot {
            info: 0,
            naps: [0; HIST_BUCKETS],
            work: [0; HIST_BUCKETS],
            mhz_ms: [0; MHZ_BANDS],
            rows,
        };
        let mut c0 = cpu(alloc::vec![row(1000, 4500), row(2000, 800)]);
        c0.info = pack_info(0x40, 8, 12, 36, 52);
        c0.naps[3] = 7;
        c0.mhz_ms[22] = 640;
        let s = Snapshot {
            on: true,
            cpus: alloc::vec![c0, cpu(alloc::vec![unknown])],
        };
        let out = render(&s, Some("Intel HWP EPP=0"), 2_500_000_000);
        let rows: Vec<&str> = out
            .lines()
            .filter(|l| !l.starts_with(char::is_alphabetic) && !l.starts_with('#'))
            .collect();
        assert_eq!(
            rows,
            [
                "1000 0 4500 600 500 9 71 45 0 49 0 8 2 912 400",
                "1500 1 - - 10 3 - 0 0 0 0 0 - - -",
                "2000 0 800 600 500 9 71 45 0 49 0 8 2 912 400",
            ]
        );
        assert!(out.contains("\npolicy Intel HWP EPP=0\n"), "{}", out);
        assert!(
            out.contains(
                "\ninfo cpu0 P-core perf lowest 8 efficient 12 guaranteed 36 highest 52\n"
            ),
            "{}",
            out
        );
        assert!(!out.contains("info cpu1"), "{}", out);
        assert!(out.contains("\nnaps cpu0 0 0 0 7 "), "{}", out);
        assert!(out.contains("\nmhz cpu0 "), "{}", out);
        assert!(!out.contains("\nmhz cpu1 "), "{}", out);
    }

    #[test]
    fn an_off_boot_says_so_and_nothing_else() {
        let s = Snapshot {
            on: false,
            cpus: Vec::new(),
        };
        let out = render(&s, None, 0);
        assert!(out.contains("off on this boot"), "{}", out);
        assert!(!out.contains("rows:"), "{}", out);
    }
}
