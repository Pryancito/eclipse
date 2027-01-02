//! Eclipse's own lightweight kernel observability ("our own perf").
//!
//! Rather than emulating the Linux `perf` tool's ring-buffer ABI, this is a
//! homegrown, always-on accounting layer surfaced as plain text:
//!
//! - **`/proc/perf`** — system-wide syscall accounting (calls + time per
//!   syscall, busiest first).
//! - **`/proc/<pid>/perf`** — the same broken down for one process.
//!
//! The syscall dispatcher calls [`record`] once per syscall with the elapsed
//! time; everything here is lock-free atomics on the hot path. Report rendering
//! (rare) resolves syscall numbers to names through a resolver registered by
//! `linux-syscall` (which owns the `Sys` enum), so this crate needs no
//! arch-specific name table.

use crate::process::LinuxProcess;
use alloc::{boxed::Box, string::String, vec::Vec};
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use lock::Mutex;

/// Size of the per-syscall tables. Must exceed the largest syscall number in
/// use (Eclipse's custom syscalls go up to ~601).
pub const PERF_NR: usize = 640;

/// System-wide call counts for the syscall numbers `syscall_stats` cannot
/// hold (`>= syscall_stats::MAX_SYSCALL`, Eclipse's own calls). Every other
/// number is counted there already, per CPU, and read from there: this table
/// counted the same calls a second time into one row the whole machine
/// shared, so twenty threads making the same syscall all wrote one cacheline.
static SYS_COUNT: [AtomicU64; PERF_NR] = [const { AtomicU64::new(0) }; PERF_NR];
/// System-wide cumulative time spent in each syscall, in nanoseconds.
static SYS_NS: [AtomicU64; PERF_NR] = [const { AtomicU64::new(0) }; PERF_NR];

/// Resolver from syscall number to a human name, registered by `linux-syscall`.
type NameResolver = fn(u32) -> Option<String>;
static NAME_RESOLVER: Mutex<Option<NameResolver>> = Mutex::new(None);

/// Register the syscall-name resolver. Called once by `linux-syscall`.
pub fn set_name_resolver(f: fn(u32) -> Option<String>) {
    *NAME_RESOLVER.lock() = Some(f);
}

/// Resolve a syscall number to a human name via the resolver registered by
/// `linux-syscall`, falling back to `sys_<n>`. Public so other observability
/// surfaces (e.g. `boot_trace`) can label syscalls too.
pub fn name_of(num: u32) -> String {
    if let Some(f) = *NAME_RESOLVER.lock() {
        if let Some(n) = f(num) {
            return n;
        }
    }
    alloc::format!("sys_{}", num)
}

/// How many syscalls share one clock reading, so the latency columns can be
/// filled without timing every call. 1 times every one.
///
/// **Why there is a sampler at all.** The dispatch brackets every syscall
/// with `kernel_hal::timer::timer_now()`, and on x86_64 that is `rdtsc`,
/// which benches at **10.91 ns** -- twice per syscall, about 22 ns, paid by
/// every call whether or not anyone ever reads `/proc/perf`. For comparison,
/// the whole of hunter's per-syscall security gate is 5.95 ns. The *counts*
/// are what name a process spinning in a syscall and they cost a relaxed
/// increment, so they stay exact; it is only the nanoseconds that need the
/// clock, and a profile does not need every call measured to say which
/// syscall is slow.
///
/// A sampled call's reading is multiplied by this interval as it is recorded,
/// so `TOTAL ms` and `AVG us` stay on the same scale they always were -- an
/// **estimate** now, which the reports say. Changing the interval at runtime
/// mixes two scales in the running totals; it is a boot knob (`PERFSAMPLE=`)
/// for that reason.
static SAMPLE_INTERVAL: AtomicU32 = AtomicU32::new(DEFAULT_SAMPLE_INTERVAL);

/// One call in sixteen. Enough samples that a syscall called at all is timed
/// within a few hundred calls, and 15/16 of the clock reads gone.
const DEFAULT_SAMPLE_INTERVAL: u32 = 16;

/// Set how many syscalls share one clock reading; 1 times every syscall and
/// makes the latency columns exact. Called once at boot from `PERFSAMPLE=`.
pub fn set_sample_interval(n: u32) {
    SAMPLE_INTERVAL.store(n.max(1), Relaxed);
}

/// How many syscalls share one clock reading. Never zero.
#[inline]
pub fn sample_interval() -> u32 {
    SAMPLE_INTERVAL.load(Relaxed).max(1)
}

/// Whether the dispatch should bracket this process's next syscall with the
/// clock.
///
/// Two reasons to time a call, and they live here together rather than as an
/// `||` in the dispatcher so the composition is testable: the sampler says so
/// ([`ProcPerf::should_time`]), or the boot tracer is armed. The tracer puts a
/// duration against every syscall it records, so one call in sixteen would
/// leave fifteen of its rows reading zero; it overrides the sampler for as
/// long as it is armed, which is a boot-time window.
///
/// Read at syscall *entry*. Arming the tracer between a call's entry and its
/// exit leaves that one call untimed and so recorded at 0 ns -- one row, in
/// the window where somebody is arming a boot tracer by hand.
#[inline]
pub fn should_time_syscall(perf: &ProcPerf) -> bool {
    should_time_syscall_on(perf, kernel_hal::cpu::cpu_id())
}

/// [`should_time_syscall`] for a dispatcher that knows its CPU: it asks once
/// per call, for this, the count and the record.
#[inline]
pub fn should_time_syscall_on(perf: &ProcPerf, cpu: u8) -> bool {
    crate::boot_trace::enabled() || perf.should_time_on(cpu)
}

/// Record one completed syscall: bump the global tables and the calling
/// process's own counters.
///
/// `ns` is the wall-clock time the syscall took when `timed` is set, and
/// meaningless otherwise -- an untimed call is counted and contributes no
/// time, which is the whole point of [`SAMPLE_INTERVAL`]. The reading is
/// scaled here rather than at render time so the stored totals keep their
/// units and no second counter is needed to divide by.
pub fn record(proc: &LinuxProcess, num: u32, ns: u64, timed: bool) {
    record_on(proc, kernel_hal::cpu::cpu_id(), num, ns, timed)
}

/// [`record`] into the counters of `cpu`, the one the call began on. It may
/// have slept and come back on another: the counters are atomic, and which
/// CPU's they are only matters for who shares the cache line.
#[inline]
pub fn record_on(proc: &LinuxProcess, cpu: u8, num: u32, ns: u64, timed: bool) {
    let scaled = if timed {
        ns.saturating_mul(sample_interval() as u64)
    } else {
        0
    };
    if (num as usize) < PERF_NR {
        if num as usize >= crate::syscall_stats::MAX_SYSCALL {
            SYS_COUNT[num as usize].fetch_add(1, Relaxed);
        }
        // Skipped when untimed: adding zero still dirties a cacheline that
        // every CPU making this syscall shares.
        if timed {
            SYS_NS[num as usize].fetch_add(scaled, Relaxed);
        }
    }
    proc.perf().record_on(cpu, num, scaled, timed);
}

/// Per-process syscall accounting, stored inline on [`LinuxProcess`] so it is
/// freed with the process.
///
/// The call counts are kept per CPU ([`CallShard`]), allocated on the first
/// call a CPU makes for this process. They were one table for the process,
/// and every syscall of every thread did two atomic adds on it, the total and
/// the call's own row: lines that twenty threads calling `getpid` pulled from
/// one another on every call. eclipse-bench on hardware gave `syscall
/// scaling` 24.7 % (Linux 64.5 %). The times stay shared: only one call in
/// [`sample_interval`] writes them.
pub struct ProcPerf {
    shards: Box<[spin::Once<CallShard>]>,
    ns: AtomicU64,
    /// Per-syscall cumulative time (ns), so `/proc/<pid>/perf` shows latency.
    per_ns: Box<[AtomicU64]>,
}

/// One CPU's share of a process's call counts.
struct CallShard {
    count: AtomicU64,
    /// Per-syscall call count.
    per: Box<[AtomicU32]>,
}

impl CallShard {
    fn new() -> Self {
        let mut per = Vec::with_capacity(PERF_NR);
        for _ in 0..PERF_NR {
            per.push(AtomicU32::new(0));
        }
        CallShard {
            count: AtomicU64::new(0),
            per: per.into_boxed_slice(),
        }
    }
}

/// How many CPUs keep a shard of their own; past that they share by modulo.
const CALL_SHARDS: usize = kernel_hal::config::MAX_CORE_NUM;

impl Default for ProcPerf {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcPerf {
    /// Create a zeroed per-process accounting table.
    pub fn new() -> Self {
        let mut per_ns = Vec::with_capacity(PERF_NR);
        for _ in 0..PERF_NR {
            per_ns.push(AtomicU64::new(0));
        }
        let mut shards = Vec::with_capacity(CALL_SHARDS);
        for _ in 0..CALL_SHARDS {
            shards.push(spin::Once::new());
        }
        ProcPerf {
            shards: shards.into_boxed_slice(),
            ns: AtomicU64::new(0),
            per_ns: per_ns.into_boxed_slice(),
        }
    }

    /// The shard of `cpu`, made on its first call there.
    fn shard(&self, cpu: u8) -> &CallShard {
        self.shards[cpu as usize % CALL_SHARDS].call_once(CallShard::new)
    }

    #[cfg(test)]
    fn record(&self, num: u32, ns: u64, timed: bool) {
        self.record_on(kernel_hal::cpu::cpu_id(), num, ns, timed)
    }

    fn record_on(&self, cpu: u8, num: u32, ns: u64, timed: bool) {
        let shard = self.shard(cpu);
        shard.count.fetch_add(1, Relaxed);
        // `ns` is already zero when untimed, so dropping this guard changes
        // no reading: it is an *equivalent* mutant, and no unit test can
        // fall for it. It stays because the two totals are a cacheline the
        // threads of this process share, and an add of zero dirties it just
        // the same.
        if timed {
            self.ns.fetch_add(ns, Relaxed);
        }
        if (num as usize) < shard.per.len() {
            shard.per[num as usize].fetch_add(1, Relaxed);
            if timed {
                self.per_ns[num as usize].fetch_add(ns, Relaxed);
            }
        }
    }

    /// Calls to syscall `num`, on every CPU.
    pub fn calls(&self, num: usize) -> u64 {
        self.shards
            .iter()
            .filter_map(|shard| shard.get())
            .map(|shard| shard.per.get(num).map_or(0, |c| c.load(Relaxed) as u64))
            .sum()
    }

    /// Whether the dispatch should read the clock around this process's next
    /// syscall.
    ///
    /// Asked at syscall entry, and it has to be cheap or it defeats itself:
    /// one relaxed load of this CPU's shard `count`, a counter the exit path
    /// of this same syscall is about to increment anyway, so the line is one
    /// this CPU already wants. Each shard samples one call in `n` of its own,
    /// so the process as a whole does too. **Per process on purpose** -- a
    /// global sampling counter
    /// would be exactly the machine-wide atomic increment that
    /// `syscall_stats` just had removed from this path, and sampling a
    /// process's own calls is also the right denominator for
    /// `/proc/<pid>/perf`.
    ///
    /// The threads of one process share the counter, so a racing pair can
    /// both see the same value and both time their call, or neither. Either
    /// way the estimate stays within the sampler's own error: no count is
    /// lost, and a double sample is one extra reading scaled by the same
    /// interval.
    #[inline]
    pub fn should_time(&self) -> bool {
        self.should_time_on(kernel_hal::cpu::cpu_id())
    }

    /// [`Self::should_time`] by the shard of `cpu`.
    #[inline]
    fn should_time_on(&self, cpu: u8) -> bool {
        let n = sample_interval();
        // `n == 1` first only to skip the divide in exact mode; the
        // remainder would answer the same.
        n == 1
            || self.shards[cpu as usize % CALL_SHARDS]
                .get()
                .map_or(0, |shard| shard.count.load(Relaxed))
                .is_multiple_of(n as u64)
    }

    /// `(total calls, total nanoseconds)`.
    pub fn totals(&self) -> (u64, u64) {
        let calls = self
            .shards
            .iter()
            .filter_map(|shard| shard.get())
            .map(|shard| shard.count.load(Relaxed))
            .sum();
        (calls, self.ns.load(Relaxed))
    }
}

fn fmt_table(out: &mut String, mut rows: Vec<(u32, u64, u64)>) {
    // Busiest syscall first.
    rows.sort_by_key(|r| core::cmp::Reverse(r.1));
    let _ = writeln!(
        out,
        "  {:<20} {:>12} {:>12} {:>10}",
        "SYSCALL", "CALLS", "TOTAL ms", "AVG us"
    );
    let n = sample_interval();
    if n > 1 {
        // Said once per table rather than per row: CALLS is exact, the two
        // time columns are extrapolated from one call in `n`, and a reader
        // who does not know that would read a sampling artefact as a stall.
        let _ = writeln!(
            out,
            "  (CALLS exact; TOTAL ms and AVG us estimated from 1 call in {} -- PERFSAMPLE=1 to time every one)",
            n
        );
    }
    for (num, calls, ns) in rows {
        if calls == 0 {
            continue;
        }
        let total_ms = ns as f64 / 1_000_000.0;
        let avg_us = if calls > 0 {
            (ns as f64 / calls as f64) / 1000.0
        } else {
            0.0
        };
        let _ = writeln!(
            out,
            "  {:<20} {:>12} {:>12.3} {:>10.2}",
            name_of(num),
            calls,
            total_ms,
            avg_us
        );
    }
}

/// How many times syscall `i` has been made, machine-wide.
fn sys_calls_of(i: usize) -> u64 {
    if i < crate::syscall_stats::MAX_SYSCALL {
        crate::syscall_stats::calls_of(i as u32)
    } else {
        SYS_COUNT[i].load(Relaxed)
    }
}

/// Render `/proc/perf`: system-wide syscall accounting.
pub fn global_report() -> String {
    let uptime = kernel_hal::timer::timer_now().as_secs_f64();
    let mut total_calls = 0u64;
    let mut rows: Vec<(u32, u64, u64)> = Vec::new();
    for (i, sys_ns) in SYS_NS.iter().enumerate() {
        let calls = sys_calls_of(i);
        if calls != 0 {
            let ns = sys_ns.load(Relaxed);
            total_calls += calls;
            rows.push((i as u32, calls, ns));
        }
    }
    let mut out = String::new();
    let _ = writeln!(out, "eclipse perf — system-wide syscall accounting");
    let _ = writeln!(out);
    let rate = if uptime > 0.0 {
        total_calls as f64 / uptime
    } else {
        0.0
    };
    let _ = writeln!(out, "uptime:         {:.2} s", uptime);
    let _ = writeln!(out, "syscalls total: {} ({:.0}/s avg)", total_calls, rate);
    let _ = writeln!(out);
    fmt_table(&mut out, rows);
    out
}

// ---------------------------------------------------------------------------
// Kernel runtime stats, surfaced at `/proc/perf/kernel` (heat / busy-spin
// debugging). Counters live in `kernel_hal::kstats`.
// ---------------------------------------------------------------------------

fn irq_note(vector: u16) -> &'static str {
    // LAPIC vectors use base 0xf0 on x86_64 (see kernel-hal x86_64 trap.rs).
    match vector {
        0xf0 => "LAPIC spurious",
        0xf1 => "LAPIC timer",
        0xf2 => "LAPIC error",
        _ => "",
    }
}
/// The `cpu temp` line's value, in whole degrees and one decimal.
///
/// The sensor reads *below* TjMax and the absolute figure is `TjMax - readout`,
/// so a cold part — or one whose `MSR_TEMPERATURE_TARGET` reads back low — can
/// hand us a negative milli-degree value. Splitting that with `/` and `%`, as
/// this used to, gives a signed remainder: -27500 printed as `-27.-5`, and
/// anything between 0 and -1000 lost its sign entirely and printed `0.-5`.
/// Take the magnitude apart and carry the sign once.
fn fmt_temp_c(mc: i32) -> String {
    let neg = mc < 0;
    let mag = mc.unsigned_abs();
    alloc::format!(
        "{}{}.{} C",
        if neg { "-" } else { "" },
        mag / 1000,
        (mag % 1000) / 100
    )
}

/// The `file reads` line: page faults on file mappings that had to read the
/// file (not the page cache), from [`zircon_object::vm::file_read_stats`]'s
/// `(reads, bytes, waited_ns, longest_ns)`. All cumulative since boot, so a
/// reading before and after opening one program gives what that open waited
/// on its file.
fn file_reads_line(stats: (u64, u64, u64, u64)) -> String {
    let (n, bytes, ns, max_ns) = stats;
    let avg_us = if n > 0 {
        ns as f64 / 1000.0 / n as f64
    } else {
        0.0
    };
    alloc::format!(
        "file reads:   {} reads, {} KiB, {:.1} ms waited (avg {:.1} us, longest {:.1} ms)",
        n,
        bytes / 1024,
        ns as f64 / 1e6,
        avg_us,
        max_ns as f64 / 1e6,
    )
}

/// The `fork phases` line, or `None` when no fork has been measured yet.
///
/// Takes [`zircon_object::vm::fork_phase_stats`]'s tuple whole: `(mappings,
/// total, create_child, protect_for_cow, map_committed, allocations)`, all
/// cumulative nanoseconds over `mappings` cloned.
///
/// `rest` is what the three named phases do not account for. It used to
/// subtract only `create_child` and `protect_for_cow`, leaving the whole of
/// `map_committed` inside it — and `map_committed` is normally the largest
/// phase of the three, so the line printed it twice: once under its own name
/// and again as "rest", which is the column a reader scans precisely to find
/// fork time that *is not* in a named phase.
fn fork_phase_line(stats: (u64, u64, u64, u64, u64, u64)) -> Option<String> {
    let (n, total, create, protect, committed, allocs) = stats;
    if n == 0 {
        return None;
    }
    let us = |v: u64| v as f64 / 1000.0 / n as f64;
    let rest = total
        .saturating_sub(create)
        .saturating_sub(protect)
        .saturating_sub(committed);
    Some(alloc::format!(
        "fork phases:  {} mappings cloned, {:.1} us each (create_child {:.1}, \
         protect {:.1}, map_committed {:.1}, rest {:.1}), {:.1} allocs each",
        n,
        us(total),
        us(create),
        us(protect),
        us(committed),
        us(rest),
        allocs as f64 / n as f64,
    ))
}

/// `part` as a percentage of `whole`, or zero when there is no whole. The
/// counters behind these are all monotonic, so a difference between two
/// snapshots can be zero — and a zero denominator is "nothing happened in
/// this window", not a division to go through with.
fn pct_of(part: u64, whole: u64) -> f64 {
    if whole > 0 {
        part as f64 * 100.0 / whole as f64
    } else {
        0.0
    }
}

/// Idle share of one span: `idle_ns` against the `span_ns × cpus` of capacity
/// those cores had. Clamped at 100%, because the idle counters are per-CPU
/// and a core that came online mid-span can report more idle time than the
/// span is long.
fn pct_idle(idle_ns: u64, span_ns: u64, cpus: u64) -> f64 {
    let cap = span_ns.saturating_mul(cpus);
    if cap > 0 {
        (idle_ns as f64 * 100.0 / cap as f64).min(100.0)
    } else {
        0.0
    }
}

/// One reading of every counter the busy verdict is derived from, taken at
/// `uptime_ns`. Kept whole so the *next* read can be measured against it:
/// every one of these is monotonic since boot, so a figure for "now" is the
/// difference between two of these and never a counter on its own.
#[derive(Clone, Copy, Debug, Default)]
struct Sample {
    uptime_ns: u64,
    idle_ns: u64,
    idle_cb_total: u64,
    idle_cb_busy: u64,
    polled: u64,
    weak: u64,
    timer_ticks: u64,
    /// Scheduler ticks that interrupted ring 3, summed over the cores.
    tick_user: u64,
    /// Scheduler ticks taken, summed over the cores.
    tick_total: u64,
}

/// The state at boot: all counters zero at uptime zero. Measuring `cur`
/// against this gives the lifetime averages, which is what the first read of
/// the file after boot has to fall back to.
const BOOT: Sample = Sample {
    uptime_ns: 0,
    idle_ns: 0,
    idle_cb_total: 0,
    idle_cb_busy: 0,
    polled: 0,
    weak: 0,
    timer_ticks: 0,
    tick_user: 0,
    tick_total: 0,
};

/// The figures the busy attribution is read from, all measured over the same
/// span so the verdict describes one moment rather than several.
#[derive(Clone, Copy, Debug, Default)]
struct Busy {
    /// Length of the span these were measured over, in seconds.
    window_s: f64,
    idle_pct: f64,
    busy_pct: f64,
    cb_work_pct: f64,
    polls_per_s: f64,
    weak_per_s: f64,
    timer_per_s: f64,
    /// Share of scheduler ticks that interrupted ring 3.
    user_pct: f64,
    /// Whether these came from a real window, or are the lifetime averages
    /// of the first read after boot.
    windowed: bool,
    /// Whether every core but the one rendering this is parked in `hlt`.
    all_halted: bool,
}

impl Busy {
    /// Every figure of the span between `prev` and `cur`, over `cpus` online
    /// cores.
    ///
    /// `prev` is the state at the previous read of this file. `None` — the
    /// first read after boot — measures against [`BOOT`] instead, which is the
    /// same arithmetic and yields the lifetime averages; `windowed` records
    /// which of the two happened, because the verdict is only allowed to speak
    /// for a real window.
    ///
    /// A `prev` that is not strictly older than `cur` is *not* a window: two
    /// reads inside one timer granule, or a clock that stepped back, leave a
    /// span of zero, and a span of zero has no capacity to be idle in — the
    /// idle share would come out 0% and the busy share a flat 100%, with
    /// `windowed` claiming it was measured. That falls back to lifetime too.
    fn over(prev: Option<Sample>, cur: Sample, cpus: u64) -> Busy {
        let windowed = prev.is_some_and(|p| cur.uptime_ns > p.uptime_ns);
        let base = if windowed { prev.unwrap() } else { BOOT };
        let d_ns = cur.uptime_ns.saturating_sub(base.uptime_ns);
        let d_s = d_ns as f64 / 1e9;
        let per_s = |now: u64, then: u64| {
            if d_s > 0.0 {
                now.saturating_sub(then) as f64 / d_s
            } else {
                0.0
            }
        };
        // `pct_idle` is where the clamp lives, so the busy share needs no
        // second one: a duplicated guard is a guard nothing can test.
        let idle_pct = pct_idle(cur.idle_ns.saturating_sub(base.idle_ns), d_ns, cpus);
        Busy {
            window_s: d_s,
            idle_pct,
            busy_pct: 100.0 - idle_pct,
            cb_work_pct: pct_of(
                cur.idle_cb_busy.saturating_sub(base.idle_cb_busy),
                cur.idle_cb_total.saturating_sub(base.idle_cb_total),
            ),
            polls_per_s: per_s(cur.polled, base.polled),
            weak_per_s: per_s(cur.weak, base.weak),
            timer_per_s: per_s(cur.timer_ticks, base.timer_ticks),
            user_pct: pct_of(
                cur.tick_user.saturating_sub(base.tick_user),
                cur.tick_total.saturating_sub(base.tick_total),
            ),
            windowed,
            all_halted: false,
        }
    }

    /// Pegged, with every run-loop counter at zero and the timer barely
    /// ticking: the busy time is being spent outside the run loop entirely,
    /// which is a spin with interrupts disabled. Only the NMI probe can see
    /// it, so the report captures the spin RIPs when this holds.
    fn off_scheduler_wedge(&self) -> bool {
        self.windowed
            && self.busy_pct > 50.0
            && self.cb_work_pct < 1.0
            && self.weak_per_s < 1.0
            && self.polls_per_s < 1.0
            && self.timer_per_s < 50.0
    }

    /// Name the dominant non-halting path, for the one line of the report
    /// that survives a `head -30` or a photo of the console.
    ///
    /// Nothing is decided without a window: on the first read every figure
    /// is a lifetime average, and on a long-uptime box that is a busy% near
    /// 100 with the poll, weak and timer rates rounding to zero — which is
    /// exactly the shape of a kernel livelock, on a perfectly idle machine.
    fn attribution(&self) -> &'static str {
        if !self.windowed {
            "unknown — first read has only the lifetime average; \
             run `cat` again for a live (windowed) verdict"
        } else if self.busy_pct < 50.0 {
            "none — cores mostly reach halt"
        } else if self.all_halted {
            // Reached only with a real window (the `!windowed` arm is first),
            // so the busy time above was genuinely spent inside it — it has
            // simply stopped since. Saying "lifetime-average artifact" here,
            // as this used to, sent the reader to re-read a figure they were
            // already looking at.
            "NONE NOW — every core is parked in hlt this instant; the busy time above \
             happened during the window and has already stopped"
        } else if self.cb_work_pct > 50.0 {
            "deferred-job drain — idle callback keeps finding work, cores never halt"
        } else if self.weak_per_s > 100.0 {
            "weak-executor yields — long futures preempted, scheduler re-spins (kernel)"
        } else if self.user_pct > 60.0 {
            "user thread busy-spin — a process is pegging the cpu (see tick ctx below)"
        } else if self.polls_per_s > 5000.0 {
            "task busy-poll — a coroutine re-polled without ever sleeping (kernel)"
        } else if self.off_scheduler_wedge() {
            "OFF-SCHEDULER spin — pegged with no run-loop activity and timers stalled: \
             interrupts-disabled kernel livelock (see wedge rips)"
        } else {
            "unclear — read tick ctx (%user) and nmi probe rip below"
        }
    }
}

/// Render `/proc/perf/cpu`: how each CPU really ran, since boot and one row
/// a second for the last twenty minutes (see `kernel_hal::cpu_trace`).
/// Measurement only.
pub fn cpu_trace_report() -> String {
    let cpus = kernel_hal::cpu::cpu_count() as usize;
    let snap = kernel_hal::cpu_trace::snapshot(cpus);
    let uptime_ns = kernel_hal::timer::timer_now().as_nanos() as u64;
    let mut out = kernel_hal::cpu_trace::render(
        &snap,
        kernel_hal::cpu::cpu_trace_policy().as_deref(),
        uptime_ns,
    );
    // The cache counters (`kernel_hal::cache_stat`) and the per-program
    // profile of `SCHED.learn` go before the one-second rows, so the rows
    // stay the file's tail.
    let mut cache = String::new();
    kernel_hal::cache_stat::render_into(&mut cache, &kernel_hal::cache_stat::snapshot(cpus));
    if let Some(progs) = kernel_hal::kstats::prog_report() {
        cache.push_str(&progs);
    }
    match out.find("# rows:") {
        Some(at) => out.insert_str(at, &cache),
        None => out.push_str(&cache),
    }
    out
}

/// Render `/proc/perf/kernel`: idle vs busy, timer ticks and per-vector IRQs.
pub fn kernel_report() -> String {
    let ks = kernel_hal::kstats::snapshot();
    let (sched_polled, sched_weak, sched_weak_turns) = kernel_hal::kstats::sched_stats();
    let uptime_ns = kernel_hal::timer::timer_now().as_nanos() as u64;
    let uptime_s = uptime_ns as f64 / 1e9;
    let total_cpus = kernel_hal::cpu::cpu_count().max(1) as u64;
    // Average busy% over the cores that actually came online, NOT the configured
    // CPU count: an AP that failed SMP bring-up never runs the idle loop, so
    // counting it in the denominator would charge its idle time as "busy" and
    // inflate the figure (a partial bring-up under QEMU/TCG is common). On a
    // healthy boot online == total and this is identical to before.
    let online_cpus = (kernel_hal::online_cpu_count() as u64).clamp(1, total_cpus);

    // ── Lifetime (since boot) figures ──
    // Kept alongside the windowed ones: a window says what the box is doing
    // now, the lifetime average says whether it has ever done anything else.
    let rate = |n: u64| {
        if uptime_s > 0.0 {
            n as f64 / uptime_s
        } else {
            0.0
        }
    };

    // ── Windowed figures (delta since the previous read of this file) ──
    // A lifetime average is useless for "is the box busy *now*": on a long uptime
    // an early busy spell (boot, or a since-fixed busy-spin) keeps it pegged near
    // 100% even when every core is currently halted in `hlt`. The NMI probe sees
    // the truth (all cores caught at the post-`hlt` RIP) but the headline didn't.
    // Diff against the last snapshot so a second `cat` a moment later reports the
    // live figure. First read after boot has no previous sample and falls back to
    // the lifetime numbers.
    //
    // `tick_user`/`tick_total` are the aggregate ring-3 share of scheduler ticks
    // across all cores: a high figure on a pegged box means a *user* thread is
    // busy-spinning (a runaway process); a low figure points the spin at kernel
    // code (a poll/lock loop). They go into the snapshot with everything else so
    // they get differenced too — this pair used to reach the verdict raw, as a
    // share of every tick since boot, which is a lifetime figure inside a verdict
    // that announces itself as "now": an early user-space burner kept saying
    // "user thread busy-spin" long after the process was gone, over whatever the
    // box was really doing.
    let (tick_user, tick_total) = ks
        .tick_percpu
        .iter()
        .fold((0u64, 0u64), |(u, t), (_, total, user, _)| {
            (u + *user, t + *total)
        });
    static LAST: Mutex<Option<Sample>> = Mutex::new(None);
    let cur = Sample {
        uptime_ns,
        idle_ns: ks.idle_ns,
        idle_cb_total: ks.idle_cb_total,
        idle_cb_busy: ks.idle_cb_busy,
        polled: sched_polled,
        weak: sched_weak,
        timer_ticks: ks.timer_ticks,
        tick_user,
        tick_total,
    };
    let prev = LAST.lock().replace(cur);
    // "Current" view drives the busy/attribution logic and the per-second rates;
    // falls back to lifetime on the first read after boot.
    let mut busy = Busy::over(prev, cur, online_cpus);
    let life = Busy::over(None, cur, online_cpus);
    // Local names for the report lines below, which show the same figures the
    // verdict was read from.
    let (
        win_s,
        idle_pct,
        busy_pct,
        cb_work_pct,
        polls_per_s,
        weak_per_s,
        timer_per_s,
        user_pct,
        have_window,
    ) = (
        busy.window_s,
        busy.idle_pct,
        busy.busy_pct,
        busy.cb_work_pct,
        busy.polls_per_s,
        busy.weak_per_s,
        busy.timer_per_s,
        busy.user_pct,
        busy.windowed,
    );
    let (life_idle_pct, life_busy_pct) = (life.idle_pct, life.busy_pct);

    let mut out = String::new();
    let _ = writeln!(out, "eclipse perf — kernel runtime stats");
    let _ = writeln!(out);
    match kernel_hal::cpu::cpu_temperature_mc() {
        Some(mc) => {
            let _ = writeln!(out, "cpu temp:     {}", fmt_temp_c(mc));
        }
        None => {
            let _ = writeln!(out, "cpu temp:     n/a (no sensor or running in a VM)");
        }
    }
    // Adaptive P-state governor (bare metal only): shows whether any core is
    // currently throttled for heat, and cpu0's live ceiling vs its base.
    if let Some((throttled, ceiling, base)) = kernel_hal::cpu::pstate_governor_summary() {
        if throttled > 0 {
            let _ = writeln!(
                out,
                "pstate gov:   {} core(s) throttling — cpu0 ceiling {}/{}",
                throttled, ceiling, base
            );
        } else {
            let _ = writeln!(
                out,
                "pstate gov:   nominal — cpu0 ceiling {}/{}",
                ceiling, base
            );
        }
    }
    let _ = writeln!(
        out,
        "uptime:       {:.2} s   cpus: {} online ({} configured)",
        uptime_s, online_cpus, total_cpus
    );
    if have_window {
        let _ = writeln!(
            out,
            "cpu idle:     {:.1}%   busy: {:.1}%   (last {:.2}s window over {} online cpu(s))",
            idle_pct, busy_pct, win_s, online_cpus
        );
        let _ = writeln!(
            out,
            "  lifetime:   idle {:.1}%   busy {:.1}%   (since boot — skewed by past load)",
            life_idle_pct, life_busy_pct
        );
    } else {
        let _ = writeln!(
            out,
            "cpu idle:     {:.1}%   busy: {:.1}%   (lifetime since boot — run `cat` again for a recent-window figure)",
            idle_pct, busy_pct
        );
    }
    let avg_nap_us = if ks.idle_entries > 0 {
        ks.idle_ns as f64 / ks.idle_entries as f64 / 1000.0
    } else {
        0.0
    };
    let _ = writeln!(
        out,
        "idle naps:    {}  (avg {:.1} us/nap, lifetime)",
        ks.idle_entries, avg_nap_us
    );
    // [diag] Busy attribution — kept HIGH in the report, *before* the per-CPU
    // breakdowns. With many cores those lists are 20+ lines each and push the
    // attribution counters (idle-callback %, sched polls, tick ctx, NMI rip) past
    // the first screenful, so a `head -30` or a phone photo of the console shows
    // 100% busy with no hint of *why*. This single line names the dominant
    // non-halting path so even a truncated capture localises the spin; the
    // per-CPU tick ctx (%user) and NMI rip lines below pin it exactly. All the
    // figures here are the windowed ones (or lifetime on the first read), so the
    // verdict matches what the box is doing *now*, not its lifetime average.
    kernel_hal::kstats::capture_cpu_rips();
    let nmi = kernel_hal::kstats::nmi_rips();
    // How many cores are parked in idle `hlt` *right now* (robust per-CPU flag set
    // around enable_and_hlt — not a build-dependent RIP match). The core rendering
    // this report is itself busy, so a fully-idle box shows online-1 here. If
    // essentially every other core is halted, a high busy% is a lifetime-average
    // artifact, not a live spin.
    let idle_now = kernel_hal::kstats::cpus_idle_now() as u64;
    busy.all_halted = online_cpus > 1 && idle_now >= online_cpus - 1;
    let all_halted = busy.all_halted;
    let off_sched_wedge = busy.off_scheduler_wedge();
    let _ = writeln!(
        out,
        "cores idle now: {}/{} parked in hlt this instant",
        idle_now, online_cpus
    );
    let suspect = busy.attribution();
    let _ = writeln!(out, "busy attribution: {}", suspect);
    let _ = writeln!(
        out,
        "  (idle-cb work {:.0}%, weak-yield {:.0}/s, task-polls {:.0}/s, tick {:.0}% user, timer {:.0}/s{})",
        cb_work_pct, weak_per_s, polls_per_s, user_pct, timer_per_s,
        if have_window { "" } else { " — lifetime" }
    );
    // [diag] How `epoll_wait(2)` is being used, system-wide. Sits beside the
    // busy attribution because an `epoll_pwait` that dominates the syscall
    // table is ambiguous on its own: a huge `nonblock` count is userspace
    // spinning with a zero timeout (nothing here can fix that), while a huge
    // `events` count against few `read`s is this kernel reporting a readiness
    // the caller cannot consume. The two look identical in `/proc/perf`.
    let (ep_nb, ep_timed, ep_inf, ep_empty_nb, ep_empty_timed, ep_events) =
        crate::fs::epoll_stats::snapshot();
    if ep_nb | ep_timed | ep_inf != 0 {
        let _ = writeln!(
            out,
            "epoll waits:  nonblock {} ({:.0}/s), timed {}, forever {}",
            ep_nb,
            rate(ep_nb),
            ep_timed,
            ep_inf
        );
        let _ = writeln!(
            out,
            "  (empty returns: {} of nonblock, {} of timed; {} events delivered)",
            ep_empty_nb, ep_empty_timed, ep_events
        );
        // The third reading of the same table: ready bits an EPOLLET entry
        // held back because nothing had moved since it last reported them.
        // Each one is an `epoll_pwait` return -- and the syscall after it --
        // that did not happen. A big number here against a modest `events`
        // count is an event loop that would otherwise be spinning.
        let _ = writeln!(
            out,
            "  (edge-suppressed: {} level reports held back)",
            crate::fs::epoll_stats::edge_suppressed_total()
        );
        // The fourth reading, and the one that is a bug report on its own: a
        // return that carried an error instead of events. Userspace retries
        // at once, so a figure anywhere near the call count is a livelock --
        // the program is not spinning by choice, the kernel is bouncing it.
        let _ = writeln!(
            out,
            "  (error returns: {} — EINTR or a watched file whose poll failed)",
            crate::fs::epoll_stats::error_returns_total()
        );
    }
    if off_sched_wedge && !all_halted && !nmi.is_empty() {
        // Distinct current RIPs across cores. A single shared value means every
        // wedged core is stuck at the same spin site (one lock / one loop);
        // resolve it with addr2line against the kernel image.
        let mut rips: Vec<u64> = nmi.iter().map(|(_, r)| *r).collect();
        rips.sort_unstable();
        rips.dedup();
        let _ = write!(out, "  wedge rips ({} core(s),", nmi.len());
        let _ = write!(out, " {} distinct):", rips.len());
        for r in rips.iter().take(6) {
            let _ = write!(out, " {:#x}", r);
        }
        if rips.len() > 6 {
            let _ = write!(out, " (+{} more)", rips.len() - 6);
        }
        let _ = writeln!(out);
    }
    // [diag] Per-CPU nap breakdown: a core driving the HID poll should show many
    // short naps (low avg us); a deeply-idle core shows few long naps.
    for (cpu, naps, ns) in &ks.idle_percpu {
        let avg_us = if *naps > 0 {
            *ns as f64 / *naps as f64 / 1000.0
        } else {
            0.0
        };
        let _ = writeln!(
            out,
            "  cpu{}: {} naps ({:.0}/s), avg {:.0} us/nap",
            cpu,
            naps,
            rate(*naps),
            avg_us
        );
    }
    // [diag] Per-CPU tick context: of the scheduler ticks that hit each core, how
    // many interrupted user mode (a ring-3 thread burning CPU) vs kernel mode. A
    // pegged core with a high user% is running a CPU-bound user thread; a high
    // kernel% on a pegged core points at a kernel-side spin (lock / poll loop).
    if !ks.tick_percpu.is_empty() {
        let _ = writeln!(out, "tick ctx (user/total, last rip):");
        for (cpu, total, user, rip) in &ks.tick_percpu {
            let pct = if *total > 0 {
                *user as f64 * 100.0 / *total as f64
            } else {
                0.0
            };
            let _ = writeln!(
                out,
                "  cpu{}: {}/{} ({:.0}% user) rip={:#x}",
                cpu, user, total, pct, rip
            );
        }
    }
    // [diag] NMI probe: interrupt every other CPU (delivered even with IRQs off)
    // and report its *current* RIP. For a core wedged in an interrupts-disabled
    // spin this is the actual spin site — resolve with addr2line. `nmi` was
    // captured once up in the busy-attribution block; reuse it here.
    if !nmi.is_empty() {
        let _ = writeln!(out, "nmi probe (current rip per cpu):");
        for (cpu, rip) in &nmi {
            let _ = writeln!(out, "  cpu{}: {:#x}", cpu, rip);
        }
    }
    // [diag] xHCI HID poll rate by path. Input is delivered from these polls;
    // when idle, `iowait` falls to ~0 and `timer` alone must keep input alive.
    let _ = writeln!(
        out,
        "hid polls:    timer {} ({:.0}/s), iowait {} ({:.0}/s)",
        ks.hid_poll_timer,
        rate(ks.hid_poll_timer),
        ks.hid_poll_iowait,
        rate(ks.hid_poll_iowait)
    );
    let _ = writeln!(
        out,
        "timer ticks:  {}  ({:.0}/s)",
        ks.timer_ticks,
        rate(ks.timer_ticks)
    );
    let _ = writeln!(
        out,
        "interrupts:   {}  ({:.0}/s)",
        ks.irq_total,
        rate(ks.irq_total)
    );
    // Idle-callback hit rate: the scheduler only halts when this finds no
    // deferred work, so a high "had work" share means the CPUs busy-spin
    // draining jobs (the heat signature) rather than sleeping. `cb_work_pct` is
    // computed above for the busy-attribution summary.
    let _ = writeln!(
        out,
        "idle callback: {} calls ({:.0}/s), {:.1}% found deferred work",
        ks.idle_cb_total,
        rate(ks.idle_cb_total),
        cb_work_pct
    );
    // The eviction count belongs next to the pending count: the queue is capped
    // at 256 and reads "full" whether it is merely busy or has been discarding
    // NIC bottom-halves, and a non-zero total here is the difference between a
    // slow NIC and one that lost a poll.
    let _ = writeln!(
        out,
        "deferred jobs pending now: {} ({} evicted unrun since boot)",
        kernel_hal::deferred_job::pending_deferred_jobs(),
        kernel_hal::deferred_job::evicted_deferred_jobs()
    );
    // `sched_polled`/`sched_weak` were sampled above for the attribution summary.
    let _ = writeln!(
        out,
        "sched: {} task polls ({:.0}/s), {} weak-exec yields ({:.0}/s), \
         {} weak turns with work still queued, {} polls opened that would have run masked",
        sched_polled,
        polls_per_s,
        sched_weak,
        weak_per_s,
        sched_weak_turns,
        kernel_hal::kstats::masked_polls_opened()
    );
    {
        let ((wake, spread, weak, steal), (empty, deferred, skipped, kept, late, control, dropped)) =
            kernel_hal::kstats::eclipse_rule_stats();
        let on = |b: bool| if b { "on" } else { "off" };
        if wake || spread || weak || steal {
            let _ = writeln!(
                out,
                "sched eclipse: wake-on-waker {} ({} kept, {} sent late, {} control, \
                 {} habits dropped by the self-check), spread by core {}, \
                 weak-turn halts {} \
                 ({} empty turns, {} put off for a halt), steal budget {} ({} scans let go by)",
                on(wake),
                kept,
                late,
                control,
                dropped,
                on(spread),
                on(weak),
                empty,
                deferred,
                on(steal),
                skipped
            );
        }
        if weak {
            let (given, skipped, control) = kernel_hal::kstats::eclipse_owed_turn_stats();
            let _ = writeln!(
                out,
                "sched eclipse owed turns: {} turns owed by a halt given, {} skipped by what \
                 was learned, {} given as a control",
                given, skipped, control
            );
        }
        if let Some((halted, polled, control)) = kernel_hal::kstats::eclipse_idle_stats() {
            let _ = writeln!(
                out,
                "sched eclipse idle: learned per CPU, {} idle passes halted at once, {} spun \
                 the poll window because it pays, {} spun it as a control",
                halted, polled, control
            );
        }
        if spread {
            let (spread_n, together, control) = kernel_hal::kstats::eclipse_spread_stats();
            let _ = writeln!(
                out,
                "sched eclipse spread: {} spawns spread over cores, {} left by a hand-over \
                 spawner, {} placed as before (control)",
                spread_n, together, control
            );
            let (due, joined, join_control) = kernel_hal::kstats::eclipse_join_stats();
            let _ = writeln!(
                out,
                "sched eclipse join: {} tasks moved to the CPU of the partner that keeps waking \
                 them ({} due, {} left as a control)",
                joined, due, join_control
            );
        }
    }
    {
        let (scans, probed, ok, aff_empty, rebalance, skipped, rescue) =
            kernel_hal::kstats::sched_steal_stats();
        let _ = writeln!(
            out,
            "sched steal:  {} scans, {} probed, {} ok, {} affinity-empty, \
             {} rebalance, {} skipped (no peer stealable), {} rescued (pinned \
             away from its owner)",
            scans, probed, ok, aff_empty, rebalance, skipped, rescue
        );
        let (kicks, taken, empty) = kernel_hal::kstats::sched_rescue_kick_stats();
        let _ = writeln!(
            out,
            "sched rescue: {} kicks sent, {} taken by a pass, {} taken with nothing rescued, \
             {} idle backlog kicks, {} tasks moved to a CPU they may run on",
            kicks,
            taken,
            empty,
            kernel_hal::kstats::sched_idle_backlog_kicks(),
            kernel_hal::kstats::sched_tasks_moved()
        );
        let (sync_taken, sync_missed, handoffs) = kernel_hal::kstats::sched_sync_wake_stats();
        let _ = writeln!(
            out,
            "sync wake:    {} taken on the waker's CPU, {} missed, {} same-CPU hand-offs",
            sync_taken, sync_missed, handoffs
        );
        let (denied, armed) = kernel_hal::thread::wake_floor_stats();
        let _ = writeln!(
            out,
            "wake floor:   {} wake preemptions denied, {} floor timers armed",
            denied, armed
        );
        let (fx_ops, fx_probes, fx_hits, fx_walks) = kernel_hal::kstats::futex_stats();
        let _ = writeln!(
            out,
            "futex:        {} ops, {} shared-word searches ({} really shared),              {} VMAR walks ({} per op)",
            fx_ops,
            fx_probes,
            fx_hits,
            fx_walks,
            fx_walks.checked_div(fx_ops).unwrap_or(0),
        );
        let (created, peak, cap_hits) = kernel_hal::kstats::sched_weak_stats();
        let (pool, overflow) = kernel_hal::kstats::stack_pool_stats();
        let _ = writeln!(
            out,
            "sched weak:   {} created, peak live {}, soft-cap hits {}; stack-pool {}/overflow {}",
            created, peak, cap_hits, pool, overflow
        );
        let (parked, refused_cap, refused_no_stack) = kernel_hal::kstats::sched_weak_parked();
        let _ = writeln!(
            out,
            "sched parked: {} frames parked mid-poll now; parks refused: {} at the ceiling, \
             {} for want of a stack",
            parked, refused_cap, refused_no_stack
        );
        let (ranked, throttles, wake_preempts, budgets) =
            kernel_hal::kstats::sched_rt_stats(kernel_hal::cpu::cpu_count() as usize);
        let now = kernel_hal::timer::timer_now().as_nanos() as u64;
        let _ = write!(
            out,
            "sched rt:     {} threads outside the fair class, {} budgets run out, \
             {} wake preemptions of real-time threads;",
            ranked, throttles, wake_preempts
        );
        for (cpu, (used, window, until)) in budgets.iter().enumerate() {
            let _ = write!(
                out,
                " cpu{} {} ms in a period {} ms old{}",
                cpu,
                used / 1_000_000,
                now.saturating_sub(*window) / 1_000_000,
                if *until > now { " (throttled)" } else { "" }
            );
        }
        let _ = writeln!(out);
        let (installed, refused, reserved, spent, starved, hardened, leaked, trimmed) =
            kernel_hal::kstats::stack_guard_stats();
        let _ = writeln!(
            out,
            "stack guard:  {} bands installed, {} refused; split frames {} spent of {} \
             ({} starved); soft stacks {} hardened at retire, {} leaked; \
             {} idle stacks given back",
            installed, refused, spent, reserved, starved, hardened, leaked, trimmed
        );
        let (vmapped, vfailed) = kernel_hal::kstats::vmap_stack_stats();
        let _ = writeln!(
            out,
            "stack vmap:   {} stacks mapped from scattered frames, {} fell back to the heap",
            vmapped, vfailed
        );
        let l = kernel_hal::kstats::stack_blocks();
        let _ = writeln!(
            out,
            "stack blocks: {} in the kernel heap ({} MiB of it), {} pooled, {} waiting a grace \
             period; leaked: {} table full, {} soft, {} claimed at drop; {} soft freed to vmap; \
             {} waited past a full table (at most {} at once, for CPUs {:#x})",
            l.heap_blocks,
            l.heap_blocks * 4,
            l.pooled,
            l.retired_waiting,
            l.table_full,
            l.soft,
            l.claimed_at_drop,
            l.soft_freed,
            l.spilled,
            l.spill_peak,
            l.full_waited_on
        );
        // What the bounded stack poison is actually doing. `whole` climbing
        // with `bounded` at zero is the hook answering `None` (a huge leaf
        // over the kernel heap, or an architecture with no dirty bit): the
        // poison then costs what it always did, 2 MiB of stores per stack.
        let (bounded, whole, saved) = kernel_hal::kstats::poison_bound_stats();
        if bounded + whole > 0 {
            let _ = writeln!(
                out,
                "stack poison: {} bounded, {} whole, {} MiB of stores skipped \
                 ({:.0}% of stacks bounded)",
                bounded,
                whole,
                saved * 4 / 1024,
                bounded as f64 * 100.0 / (bounded + whole) as f64
            );
        }
        let (hw, size) = kernel_hal::kstats::stack_high_water();
        if size > 0 {
            let _ = writeln!(
                out,
                "sched stack:  high-water {} KiB of {} KiB ({:.0}%)",
                hw / 1024,
                size / 1024,
                hw as f64 * 100.0 / size as f64
            );
        }
    }
    // Which scheduler/timer mode this boot is running in, so a captured report
    // is self-describing when compared against another.
    {
        let (deadline, wakeup) = kernel_hal::kstats::sched_switches();
        let behind = kernel_hal::thread::preempt_behind_stats();
        let _ = writeln!(
            out,
            "sched mode:   deadline-timer={} wakeup-preempt={} preempt-behind={} ({} behind, {} quota turns, {} ended) cow-fork={} fork-gather={}",
            if deadline { "on" } else { "OFF" },
            if wakeup { "on" } else { "OFF" },
            if kernel_hal::thread::preempt_behind_enabled() {
                "on"
            } else {
                "OFF"
            },
            behind.0,
            behind.1,
            behind.2,
            if zircon_object::vm::cow_fork_enabled() {
                "on"
            } else {
                "OFF"
            },
            if zircon_object::vm::fork_gather_enabled() {
                "on"
            } else {
                "OFF"
            },
        );
    }
    // Copy-on-write tree census. A fork inserts a hidden node above every
    // mapping's VMO and the child's exit should collapse it again; `hidden`
    // failing to return to its pre-fork value is a tree that did not, and that
    // is measurable from userspace by reading this around a `fork`.
    {
        let (paged, hidden, snapshots) = zircon_object::vm::cow_tree_stats();
        let _ = writeln!(
            out,
            "cow tree:     {} paged vmos live, {} hidden live, {} snapshots taken",
            paged, hidden, snapshots
        );
    }
    // Pages of file mappings read from their file with no VMO lock held
    // (all of them), and reads thrown away because the file was written
    // meanwhile.
    {
        let (read, stale) = zircon_object::vm::unlocked_fill_stats();
        let _ = writeln!(
            out,
            "file pages:   {} read outside the vmo lock, {} read again after a write",
            read, stale
        );
        let _ = writeln!(
            out,
            "{}",
            file_reads_line(zircon_object::vm::file_read_stats())
        );
    }
    // Where an `execve` spends its time, by stage (`loader::exec_stats`).
    if let Some(lines) = crate::loader::exec_stats::lines() {
        let _ = writeln!(out, "{}", lines);
    }
    // Where a fork's time actually goes, per mapping cloned.
    {
        let stats = zircon_object::vm::fork_phase_stats();
        if let Some(line) = fork_phase_line(stats) {
            let _ = writeln!(out, "{}", line);
        }
    }
    // Kernel heap profile (only populated with `HEAPPROF=1`). A `dealloc`
    // average far above `alloc`, and one that climbs with the number of live
    // same-sized objects, is the buddy allocator's linear free-list scan.
    {
        let (ac, acy, dc, dcy) = kernel_hal::kstats::heap_prof_stats();
        if ac > 0 || dc > 0 {
            let _ = writeln!(
                out,
                "heap prof:    alloc {} calls, {} cyc avg; dealloc {} calls, {} cyc avg",
                ac,
                acy.checked_div(ac).unwrap_or(0),
                dc,
                dcy.checked_div(dc).unwrap_or(0),
            );
        }
    }
    // The per-VMO mapping list a fork walks once per mapping.
    {
        let (scans, entries, dead, max) = zircon_object::vm::mapping_list_stats();
        if scans > 0 {
            let _ = writeln!(
                out,
                "vmo maplist:  {} scans, {:.1} entries avg, {} dead, {} longest",
                scans,
                entries as f64 / scans as f64,
                dead,
                max
            );
        }
    }
    // The eager-copy fallback: mappings a fork could not share.
    {
        let (n, bytes, ns) = zircon_object::vm::fork_eager_stats();
        let _ = writeln!(
            out,
            "fork eager:   {} mappings copied ({} KiB, {:.1} ms total)",
            n,
            bytes / 1024,
            ns as f64 / 1e6,
        );
    }
    // vDSO state. Three things can independently stop `clock_gettime` from
    // being answered in userspace — the build had no C compiler, the image
    // could not be placed in physical memory, or the TSC is not fit to be read
    // directly — and all three degrade silently into "the syscall is still
    // taken". This is where a boot says which, without needing a bisect.
    {
        let _ = writeln!(out, "vdso:         {}", crate::vdso::status());
    }
    // Deadline timer: re-arms against ticks. The timer is programmed for the
    // nearest pending deadline instead of rounding every sleep/poll timeout up
    // to the 4 ms scheduler tick; this is the sanity check that it is buying
    // precision rather than degenerating into an interrupt storm.
    {
        let per_tick = if ks.timer_ticks > 0 {
            ks.timer_rearms as f64 / ks.timer_ticks as f64
        } else {
            0.0
        };
        let _ = writeln!(
            out,
            "timer rearms: {} ({:.0}/s, {:.2} per tick)",
            ks.timer_rearms,
            rate(ks.timer_rearms),
            per_tick
        );
    }
    // Timer heaps are per-CPU, so a core's interrupt rate follows its own
    // timers instead of the whole machine's -- which is what the `per tick`
    // figure above says. `adopted` is the safety net for that split and stays
    // 0 on a healthy machine; anything else names a CPU that stopped ticking.
    {
        let (pending, strays) = kernel_hal::kstats::timer_heap_stats();
        let _ = writeln!(
            out,
            "timer heaps:  {} pending across all CPUs, {} adopted",
            pending, strays
        );
    }
    // Why each timer interrupt fired, per CPU, and which callbacks ran.
    kernel_hal::timer_why::render(&mut out, uptime_s);
    // Tick gaps: the time between consecutive ticks on one busy CPU, which
    // should never exceed the 4 ms period by much. A gap of tens of ms is a
    // CPU that did not run -- under KVM a vCPU the host descheduled, on
    // hardware an interrupts-off section -- and every wait parked on that
    // CPU's re-scan (audio feeders among them) was served that late. Ticks
    // that interrupted the idle halt are counted apart: a halted vCPU the
    // host wakes late harms nobody.
    let _ = writeln!(
        out,
        "timer tick gaps: max {:.1} ms, {} over 12 ms on a busy CPU{}, {} on an idle one",
        ks.tick_gap_max_ns as f64 / 1e6,
        ks.tick_gaps_late,
        if ks.tick_gaps_late > 0 {
            alloc::format!(
                " (last {:.1} ms at uptime {:.3} s)",
                ks.tick_gap_last_late_ns as f64 / 1e6,
                ks.tick_gap_last_late_at_ns as f64 / 1e9
            )
        } else {
            String::new()
        },
        ks.tick_gaps_late_idle
    );
    // Where the longest of those gaps ended. The lock that protects almost
    // everything in this kernel disables interrupts for its whole critical
    // section, so a multi-second gap on a busy CPU IS a multi-second critical
    // section; the address is the only thing missing to name it. A high address
    // is kernel code, a low one a user thread that was running with the tick
    // simply late.
    {
        let (gap, rip) = kernel_hal::kstats::tick_gap_max_rip();
        if rip != 0 {
            // `ksyms::Addr` resolves it here, in the kernel, against the symbol
            // table baked into the image: whoever is reading this is at the slow
            // machine, not at a build tree with the matching ELF, and a bare
            // address makes them go and find one.
            //
            // The symbol table is also what answers kernel-vs-user, instead of a
            // canonical-half threshold: that constant is x86_64's, and this line
            // is printed on four architectures. A RIP the table resolves is
            // kernel code on any of them; one it does not is a user thread that
            // was simply running when the tick came late, which is a different
            // answer and an equally useful one.
            let _ = writeln!(
                out,
                "  worst gap ({:.1} ms) ended in {}{}",
                gap as f64 / 1e6,
                kernel_hal::ksyms::Addr(rip),
                if kernel_hal::ksyms::lookup(rip).is_some() {
                    " -- kernel, so that is the interrupts-off section"
                } else {
                    " -- no kernel symbol: a user thread was running"
                }
            );
        }
    }
    // Wake-up preemption: how often a task became runnable on a CPU that was
    // busy with someone else, and how often that actually cut the running
    // thread's timeslice short. Without this the woken task waits out the full
    // slice (up to 20 ms) — invisible to single-threaded benchmarks, very
    // visible when using the machine.
    {
        let (req, taken, suppressed) = kernel_hal::kstats::wakeup_preempt_stats();
        let pct = if req > 0 {
            taken as f64 * 100.0 / req as f64
        } else {
            0.0
        };
        let _ = writeln!(
            out,
            "wakeup preempt: {} requests ({:.0}/s), {} honoured ({:.1}%), \
             {} kicks coalesced onto a request already pending",
            req,
            rate(req),
            taken,
            pct,
            suppressed
        );
        // A request is not a kick: `request_resched` sends an IPI only for a
        // sleeping target or on the 0->1 transition for a busy one, and never
        // to itself. Without this number a low honoured ratio cannot be told
        // apart from a low kick rate, and the two call for opposite fixes.
        let _ = writeln!(
            out,
            "  resched IPIs sent: {} ({:.0}/s)",
            kernel_hal::kstats::resched_ipis_sent(),
            rate(kernel_hal::kstats::resched_ipis_sent())
        );
        // How often the idle poll caught a wake before the halt: each hit is
        // an IPI not sent and a halt not taken. And what it cost where it
        // caught none: the time spun before halting anyway, which is what
        // fitting the window to the machine is there to cut.
        let (window, hits, misses) = kernel_hal::kstats::halt_poll_stats();
        let (fitted, in_use, wake_cost, spun_ns) = kernel_hal::kstats::halt_poll_fit_stats();
        let _ = write!(
            out,
            "  idle poll before halt: {} us window, {} caught a wake, {} halted after it ({} ms spun for nothing)",
            window / 1000,
            hits,
            misses,
            spun_ns / 1_000_000
        );
        let _ = if !fitted {
            writeln!(out, "; the whole window whatever a wake costs (HALTFIT=0)")
        } else if wake_cost == 0 {
            writeln!(
                out,
                "; what a wake from another CPU costs a halted one is not measured yet"
            )
        } else {
            writeln!(
                out,
                "; {} us of the window in use, a wake from another CPU costing a halted one up to {} us here",
                in_use / 1000,
                wake_cost / 1000
            )
        };
    }
    // A CPU that has a process's page table loaded and no thread running
    // through it is not interrupted for a flush of it: each one left is an
    // interrupt not sent and a wait the flusher did not make, and the
    // second number is how many times a CPU found one to make when it took
    // a thread up.
    let (left, made) = kernel_hal::lazy_tlb_stats();
    let _ = writeln!(
        out,
        "tlb flushes:  {} left to a CPU with no thread instead of interrupting it, {} made on taking one up",
        left, made
    );
    // A shootdown that could not interrupt a CPU waits for that CPU's tick
    // (unsent), or, where no IPI could ask at all, holds freed frames until
    // the CPU has flushed (owed/held/released/lost). All zero on a healthy
    // machine.
    let (unsent, owed, held, released, lost) = kernel_hal::shootdown_debt_stats();
    let _ = writeln!(
        out,
        "tlb unreached: {} sends failed, {} flushes owed, {} frames held now, {} released, {} kept out",
        unsent, owed, held, released, lost
    );
    // A thread that waits for a driver or a file system in another process
    // gives its CPU away in the middle of a system call: that wait is in the
    // span its poll measures and is not counted as CPU time of the thread
    // nor of the CPU. How much of it there has been.
    let (waits, away_ns) = kernel_hal::kstats::away_waits();
    let _ = writeln!(
        out,
        "sync waits:   {} of a thread for another process inside a system call, {} ms in all, {} of {} ms or more, not counted as CPU time",
        waits,
        away_ns / 1_000_000,
        kernel_hal::kstats::away_long_waits(),
        kernel_hal::kstats::AWAY_LONG_NS / 1_000_000
    );
    // And what the CPU of such a thread does meanwhile, with nothing else
    // to run: it halts, and the answer brings it out with an interrupt when
    // it comes after the idle poll gave up. Many waits and no halts would
    // be a CPU turning in the scheduler for as long as its server takes.
    let (halts, kicks) = kernel_hal::kstats::weak_halt_stats();
    let _ = writeln!(
        out,
        "sync sleeps:  {} halts of a CPU with a thread parked in such a wait, {} answers that had to interrupt one",
        halts, kicks
    );
    // How long a task that became runnable waited for a CPU. The one interval
    // no other line here can see: both ends of it are in the scheduler, on
    // (usually) different CPUs, and every mechanism between them has already
    // been measured in isolation at tens of nanoseconds. So if a pipe round
    // trip costs 186 us, this is where it is, and the SHAPE says what it is
    // waiting for -- under a microsecond means the wait is elsewhere, the
    // 32-256 us bands mean a timer is servicing the wake (the LAPIC is armed
    // for 50 us at the least), the millisecond bands mean it is waiting out a timeslice.
    {
        let (samples, total_ns, worst_ns, same_cpu, cross_cpu, hist) =
            kernel_hal::kstats::wake_latency_stats();
        if samples == 0 {
            let _ = writeln!(
                out,
                "wake latency:   no samples (probe off with WAKELAT=0, or no clock installed)"
            );
        } else {
            let mean_us = total_ns as f64 / samples as f64 / 1000.0;
            let _ = writeln!(
                out,
                "wake latency: {} samples, {} ns total, mean {:.1} us, \
                 worst {:.1} us, {} same-CPU, {} cross-CPU \
                 (one wake in {} sampled)",
                samples,
                total_ns,
                mean_us,
                worst_ns as f64 / 1000.0,
                same_cpu,
                cross_cpu,
                kernel_hal::kstats::WAKE_SAMPLE_PERIOD
            );
            // The three bands that answer the question directly, so the shape
            // is readable without counting buckets by eye: a wake serviced at
            // once, a wake serviced by the LAPIC timer (armed for 50 us at the
            // least, so the wait lands in 32-256 us), and a wake that waited
            // out a timeslice. Bands, not buckets, because these three are the
            // three candidate explanations and nothing in between tells them
            // apart. Fixed indices: bucket i is [2^(i-1), 2^i) us.
            let band = |range: core::ops::Range<usize>| -> f64 {
                let n: u64 = hist[range].iter().sum();
                n as f64 * 100.0 / samples as f64
            };
            let _ = writeln!(
                out,
                "  wake latency bands: {:.1}% under 1 us, {:.1}% in 32-256 us \
                 (timer-serviced), {:.1}% over 1 ms (waiting out a slice)",
                band(0..1),
                band(6..9),
                band(11..kernel_hal::kstats::WAKE_LATENCY_BUCKETS)
            );
            // Then the buckets that have anything in them, labelled by their
            // lower bound. A histogram printed in full is sixteen columns of
            // zeros around the two that matter.
            let _ = write!(out, "  wake latency histogram:");
            let mut shown = 0;
            for (i, n) in hist.iter().enumerate() {
                if *n == 0 {
                    continue;
                }
                shown += 1;
                if i == 0 {
                    let _ = write!(out, " <1us={}", n);
                } else if i == hist.len() - 1 {
                    let _ = write!(out, " >=16ms={}", n);
                } else {
                    let _ = write!(out, " {}us={}", 1u64 << (i - 1), n);
                }
            }
            if shown == 0 {
                let _ = write!(out, " (none)");
            }
            let _ = writeln!(out);
            // What delivered the CPU to each serviced wake. The histogram says
            // how long wakes wait; this says what they were waiting FOR, and
            // the two answers want opposite fixes: "out of halt" points at the
            // timer's arming floor and the IPI path, "after a poll" at
            // preemption (`RUN_TO_PARITY`, `BASE_SLICE_NS`).
            //
            // Each entry carries its own mean, because "most wakes come out of
            // a halt" and "the wakes out of a halt are the slow ones" are
            // different findings and a share alone cannot separate them.
            let (entry_counts, entry_ns, entry_hist) = kernel_hal::kstats::wake_entry_stats();
            let entry_total: u64 = entry_counts.iter().sum();
            if entry_total > 0 {
                for (i, name) in [
                    "unknown",
                    "after a poll",
                    "halt skipped",
                    "out of halt, kicked",
                    "resumed",
                    "out of halt, not kicked",
                    "idle poll",
                ]
                .iter()
                .enumerate()
                {
                    if entry_counts[i] == 0 {
                        continue;
                    }
                    let n = entry_counts[i];
                    let row = &entry_hist[i];
                    // The median by bucket, which is what the mean next to it
                    // cannot say: five samples in the top bucket out of a few
                    // hundred move a mean by hundreds of microseconds, so an
                    // entry whose typical wake costs tens of microseconds and
                    // whose worst costs tens of milliseconds reads as
                    // uniformly slow. Quoted as the band it is, never as a
                    // number the buckets cannot support.
                    let mut seen = 0u64;
                    let mut median = 0usize;
                    for (b, c) in row.iter().enumerate() {
                        seen += *c;
                        if seen * 2 >= n {
                            median = b;
                            break;
                        }
                    }
                    let over_ms: u64 = row[11..].iter().sum();
                    let _ = write!(
                        out,
                        "  wake latency, {}: {} samples ({:.1}%), median ",
                        name,
                        n,
                        n as f64 * 100.0 / entry_total as f64,
                    );
                    // The band written straight out rather than built as a
                    // string: this runs on a kernel path and the three shapes
                    // are the three the buckets have.
                    if median == 0 {
                        let _ = write!(out, "<1us");
                    } else if median == kernel_hal::kstats::WAKE_LATENCY_BUCKETS - 1 {
                        let _ = write!(out, ">=16ms");
                    } else {
                        let _ = write!(out, "{}-{}us", 1u64 << (median - 1), 1u64 << median);
                    }
                    let _ = writeln!(
                        out,
                        ", mean {:.1} us, {:.1}% over 1 ms",
                        entry_ns[i] as f64 / n as f64 / 1000.0,
                        over_ms as f64 * 100.0 / n as f64
                    );
                }
            }
        }
    }
    // The slice credit: time threads spent frozen off the CPU as a weak-executor
    // frame, which the absolute slice deadline used to charge against their
    // timeslice. A thread that comes back with its deadline already spent is
    // preempted at its first tick after running for a fraction of its slice,
    // and leaves another frozen frame behind doing it. Zero credits means
    // frames are not staying frozen here and this path is not the cost.
    {
        let (ticks, credits, ns, max) = zircon_object::task::slice_credit_stats();
        if ticks > 0 {
            let pct = credits as f64 * 100.0 / ticks as f64;
            let _ = writeln!(
                out,
                "slice credit: {} ticks, {} credited ({:.1}%), {} ms given back, \
                 worst freeze {} us",
                ticks,
                credits,
                pct,
                ns / 1_000_000,
                max / 1_000
            );
        }
    }
    // Coroutine-stack hand-out guard health. Non-zero means the live-stack
    // registry filled and dropped an insert, so the buddy allocator can hand a
    // live executor stack to a Vec/Box/VMO frame — the [double-alloc] that
    // zeroes a live stack and (shared buddy arena) a userspace page, i.e. the
    // lunarbar/lunarbg/labwc wl_list NULL-deref crash. Zero rules that path out.
    {
        let (alloc_drops, live_drops) = kernel_hal::kstats::coroutine_stack_registry_drops();
        if alloc_drops > 0 || live_drops > 0 {
            let _ = writeln!(
                out,
                "coroutine-stack registry OVERFLOWED: {} alloc-guard drops, {} live drops                  — the buddy can hand out a LIVE stack (double-alloc / userspace corruption risk)",
                alloc_drops, live_drops
            );
        } else {
            let _ = writeln!(
                out,
                "coroutine-stack registry: no overflow (hand-out guard complete)"
            );
        }
    }
    let _ = writeln!(out);
    if busy_pct > 50.0 {
        let _ = writeln!(
            out,
            "note: CPUs are busy >50% while you read this — if the system looks idle,",
        );
        let _ = writeln!(
            out,
            "      something is busy-spinning (a likely source of heat). The busiest",
        );
        let _ = writeln!(
            out,
            "      IRQ vectors below hint at runaway interrupt sources."
        );
        let _ = writeln!(out);
    }
    let _ = writeln!(
        out,
        "  {:>8}  {:>12}  {:>10}  NOTE",
        "VECTOR", "COUNT", "PER SEC"
    );
    let mut irqs = ks.irqs;
    irqs.sort_by_key(|r| core::cmp::Reverse(r.1));
    for (v, c) in irqs {
        let _ = writeln!(
            out,
            "  {:>#8x}  {:>12}  {:>10.0}  {}",
            v,
            c,
            rate(c),
            irq_note(v)
        );
    }
    // Linux syscalls answered by a userspace server: where each round trip's
    // time goes (nothing until the first one).
    let _ = write!(
        out,
        "{}",
        crate::process::syscall_redirect::phases::report(
            &crate::process::syscall_redirect::phases::snapshot()
        )
    );
    // The kernel's boot timeline, last: it does not change after boot, so it is
    // reference material at the bottom of a live report rather than something
    // to read first. It is also printed to the console at the end of the boot,
    // but a console scrolls and a machine that is already up is where one
    // usually wonders where the boot went.
    let _ = writeln!(out);
    let _ = write!(out, "{}", kernel_hal::boot_marks::render());
    out
}

// ---------------------------------------------------------------------------
// Sampling profiler ("our own perf top"), surfaced at `/proc/perf/top`.
// ---------------------------------------------------------------------------

/// Cluster sampled instruction pointers into 64-byte buckets so a hot function
/// aggregates instead of scattering across every instruction.
const PC_BUCKET: u64 = 64;
/// Cap on distinct buckets tracked. Once full, new addresses are counted as
/// "dropped" rather than inserted.
const TOP_MAX: usize = 4096;
/// Open-addressed slots. Twice `TOP_MAX` so the table stops at a load factor
/// of one half: a miss ends at the first empty slot instead of scanning a
/// packed array, and the critical section stays a handful of loads.
const TOP_SLOTS: usize = TOP_MAX * 2;

const _: () = assert!(TOP_SLOTS.is_power_of_two() && TOP_SLOTS > TOP_MAX);

/// One histogram bucket. `count == 0` means empty. The key cannot be the empty
/// mark: a PC in `1..PC_BUCKET` lands in bucket 0, which is a real address.
#[derive(Clone, Copy)]
struct Slot {
    key: u64,
    count: u64,
}

struct SampleState {
    total: u64,
    dropped: u64,
    len: usize,
    slots: [Slot; TOP_SLOTS],
}

impl SampleState {
    const fn new() -> Self {
        Self {
            total: 0,
            dropped: 0,
            len: 0,
            slots: [Slot { key: 0, count: 0 }; TOP_SLOTS],
        }
    }

    /// Add one instruction-pointer sample. A `pc` of zero is not an address,
    /// it is "the context had no saved PC", and counting it would put a
    /// phantom bucket at the top of the profile.
    ///
    /// This used to be a `BTreeMap`. `tick` calls it on the timer return path
    /// while `SAMPLES` is held, and that mutex is a spinlock that keeps
    /// interrupts off. A full internal node splits by allocating and then
    /// storing the new node into each child's parent field; a null child edge
    /// is a kernel write to address 0 (`KV::split+0x15c`) taken with the lock
    /// still held. The fault is not contained, that CPU halts, and every other
    /// CPU's next tick spins forever on the same lock. The table below does
    /// not allocate and does not follow a pointer.
    fn add(&mut self, pc: u64) {
        if pc == 0 {
            return;
        }
        let key = pc & !(PC_BUCKET - 1);
        self.total += 1;
        match self.locate(key) {
            Place::Hit(i) => self.slots[i].count += 1,
            Place::Empty(i) if self.len < TOP_MAX => {
                self.slots[i].key = key;
                self.slots[i].count = 1;
                self.len += 1;
            }
            Place::Empty(_) | Place::Full => self.dropped += 1,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.len
    }

    #[cfg(test)]
    fn get(&self, key: u64) -> Option<u64> {
        match self.locate(key) {
            Place::Hit(i) => Some(self.slots[i].count),
            Place::Empty(_) | Place::Full => None,
        }
    }

    /// `Hit` is an occupied slot with this key. `Empty` is the first free slot
    /// in the probe, which is also where a missing key would be inserted.
    /// `Full` means every slot was occupied and none matched — unreachable
    /// while `len` stays at or below `TOP_MAX`, kept so a probe cannot spin.
    fn locate(&self, key: u64) -> Place {
        let mut i = bucket_index(key);
        for _ in 0..TOP_SLOTS {
            let slot = &self.slots[i];
            if slot.count == 0 {
                return Place::Empty(i);
            }
            if slot.key == key {
                return Place::Hit(i);
            }
            i = (i + 1) & (TOP_SLOTS - 1);
        }
        Place::Full
    }
}

enum Place {
    Hit(usize),
    Empty(usize),
    Full,
}

/// Mix the bucket so neighbouring code does not land in neighbouring slots.
/// The low bits of `key` are always zero (`PC_BUCKET`), so the high half of
/// the product is the part that actually varies.
fn bucket_index(key: u64) -> usize {
    let h = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    ((h >> 32) as usize) & (TOP_SLOTS - 1)
}

static SAMPLES: Mutex<SampleState> = Mutex::new(SampleState::new());

/// Per-timer-tick hook: record one user-space sample and forward it to any
/// active Linux-`perf` ring buffer. Cheap; called from the timer-interrupt
/// return path while a user thread was running.
pub fn tick(pid: i32, tid: i32, cpu: u32, pc: u64) {
    sample_pc(pc);
    crate::fs::perf_sample_user(pid, tid, cpu, pc);
}

/// Add one instruction-pointer sample to the global histogram.
///
/// `try_lock`, not `lock`. This runs on the timer return path. Waiting is an
/// interrupts-off spin on every CPU that took a tick, which is how one holder
/// stuck in this section froze the rest of the machine. A missed sample is a
/// gap in the profile.
fn sample_pc(pc: u64) {
    if let Some(mut samples) = SAMPLES.try_lock() {
        samples.add(pc);
    }
}

/// Render `/proc/perf/top`: hottest sampled instruction-pointer buckets.
pub fn top_report() -> String {
    // Reserve before taking the lock. The push loop then cannot allocate,
    // and a page fault in the allocator cannot run while `SAMPLES` is held.
    let mut rows = Vec::with_capacity(TOP_MAX);
    let (total, dropped) = {
        let s = SAMPLES.lock();
        for slot in s.slots.iter() {
            if slot.count != 0 {
                rows.push((slot.key, slot.count));
            }
        }
        (s.total, s.dropped)
    };
    render_top(total, dropped, rows)
}

/// Render the `/proc/perf/top` table from a histogram snapshot: `total`
/// samples offered, `dropped` of them for want of a free bucket, and the
/// `(bucket, count)` pairs the table does hold.
///
/// OVERHEAD is a share of the samples this table actually *represents*
/// (`total - dropped`), not of every sample ever taken. The two are the same
/// number until the table fills, and after that only the first is a profile:
/// the table is never evicted from, so once `TOP_MAX` distinct buckets have
/// been seen, every later address is counted only in `dropped`. Dividing by
/// `total` then shrank every surviving row towards zero as the box ran, and a
/// hot loop that started after the table filled did not appear at all — a
/// profile that says "nothing is hot" while a core is pegged. The warning line
/// below says so outright, because a correct relative profile of the wrong
/// addresses still is not the answer.
fn render_top(total: u64, dropped: u64, mut rows: Vec<(u64, u64)>) -> String {
    rows.sort_by_key(|r| core::cmp::Reverse(r.1));

    let mut out = String::new();
    let _ = writeln!(out, "eclipse perf — sampled CPU profile (user space)");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "samples: {}   tracked buckets: {}   dropped (table full): {}",
        total,
        rows.len(),
        dropped
    );
    let _ = writeln!(out, "bucket granularity: {} bytes", PC_BUCKET);
    let _ = writeln!(out);
    if total == 0 {
        let _ = writeln!(
            out,
            "(no samples yet — a user process must be running on a timer tick)"
        );
        return out;
    }
    let kept = total.saturating_sub(dropped);
    if dropped > 0 {
        let _ = writeln!(
            out,
            "WARNING: the bucket table filled at {} entries and is never evicted from, so",
            TOP_MAX
        );
        let _ = writeln!(
            out,
            "         {} of {} samples landed on addresses it has no room for. The",
            dropped, total
        );
        let _ = writeln!(
            out,
            "         percentages below are shares of the {} it does hold, and the",
            kept
        );
        let _ = writeln!(out, "         hottest code may not be in this list at all.");
        let _ = writeln!(out);
    }
    if kept == 0 {
        let _ = writeln!(
            out,
            "(every sample was dropped — the table holds nothing to report)"
        );
        return out;
    }
    let _ = writeln!(
        out,
        "  {:>7}  {:>10}  {:<18}",
        "OVERHEAD", "SAMPLES", "IP (bucket)"
    );
    for (addr, count) in rows.into_iter().take(40) {
        let pct = count as f64 * 100.0 / kept as f64;
        let _ = writeln!(out, "  {:>6.2}%  {:>10}  {:#018x}", pct, count, addr);
    }
    out
}

/// Render `/proc/perf/ktop`: the kernel CPU profile since the previous read.
///
/// Reading empties it (see `kernel_hal::ktop`), so the useful pattern is a
/// read to start the window, the workload, and a second read: `cat
/// /proc/perf/ktop >/dev/null; sleep 10; cat /proc/perf/ktop`.
pub fn ktop_report() -> String {
    let t = kernel_hal::ktop::take();
    let name = |a: u64| match kernel_hal::ksyms::lookup(a) {
        Some((n, 0)) => String::from(n),
        Some((n, off)) => alloc::format!("{}+{:#x}", n, off),
        None => alloc::format!("{:#x}", a),
    };
    let mut out = render_ktop(&t, name);
    if !kernel_hal::ksyms::available() {
        let _ = writeln!(
            out,
            "\n(this kernel carries no symbol table: addresses are bare; symbolize \
             them with `make sym ADDRS=\"...\"` where it was built)"
        );
    }
    out
}

/// Rows each table shows.
const KTOP_ROWS: usize = 30;

fn ktop_pct(n: u64, of: u64) -> f64 {
    if of == 0 {
        0.0
    } else {
        n as f64 * 100.0 / of as f64
    }
}

/// The body of [`ktop_report`], with the symbolizer passed in so the tests can
/// name their own addresses.
///
/// Three views of the same samples:
/// - SELF: the function the tick interrupted. Where the instructions are.
/// - TOTAL: every function on the sampled paths, each counted once per sample
///   however often it recurs. Where the time is *spent on behalf of*: a lock
///   released by `pop_off` shows up under whoever took it.
/// - PATHS: the whole call paths, hottest first, leaf on the left.
fn render_ktop(t: &kernel_hal::ktop::Taken, name: impl Fn(u64) -> String) -> String {
    use alloc::collections::BTreeMap;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "eclipse perf — kernel CPU profile (ring 0, since the previous read)"
    );
    let _ = writeln!(out);
    let ticks = t.samples + t.idle_ticks + t.poll_ticks + t.lock_misses;
    let _ = writeln!(
        out,
        "kernel ticks: {} busy ({:.1}%), {} idle, {} polling for work before halting; \
         lost: {} (table locked) + {} (table full)",
        t.samples + t.lock_misses,
        ktop_pct(t.samples + t.lock_misses, ticks),
        t.idle_ticks,
        t.poll_ticks,
        t.lock_misses,
        t.full
    );
    let kept = t.samples - t.full;
    if kept == 0 {
        let _ = writeln!(
            out,
            "(no busy kernel tick in this window: read once, run the workload, read again)"
        );
        return out;
    }
    let mut leaf: BTreeMap<u64, u64> = BTreeMap::new();
    let mut total: BTreeMap<u64, u64> = BTreeMap::new();
    for (path, n) in t.rows.iter() {
        let n = *n as u64;
        *leaf.entry(path[0]).or_default() += n;
        let frames = path.iter().take_while(|a| **a != 0);
        for (i, a) in frames.clone().enumerate() {
            // Once per sample: a recursive path names a function twice.
            if !frames.clone().take(i).any(|b| b == a) {
                *total.entry(*a).or_default() += n;
            }
        }
    }
    let sorted = |m: BTreeMap<u64, u64>| {
        let mut v: Vec<(u64, u64)> = m.into_iter().collect();
        v.sort_by_key(|r| (core::cmp::Reverse(r.1), r.0));
        v
    };
    for (title, rows) in [("SELF", sorted(leaf)), ("TOTAL", sorted(total))] {
        let _ = writeln!(out);
        let _ = writeln!(out, "  {:>7}  {:>8}  FUNCTION", title, "SAMPLES");
        for (a, n) in rows.into_iter().take(KTOP_ROWS) {
            let _ = writeln!(out, "  {:>6.2}%  {:>8}  {}", ktop_pct(n, kept), n, name(a));
        }
    }
    let mut paths: Vec<&(kernel_hal::ktop::Path, u32)> = t.rows.iter().collect();
    paths.sort_by_key(|r| (core::cmp::Reverse(r.1), r.0));
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "  {:>7}  {:>8}  CALL PATH (leaf <- callers)",
        "PATHS", "SAMPLES"
    );
    for (path, n) in paths.into_iter().take(KTOP_ROWS) {
        let names: Vec<String> = path
            .iter()
            .take_while(|a| **a != 0)
            .map(|a| name(*a))
            .collect();
        let _ = writeln!(
            out,
            "  {:>6.2}%  {:>8}  {}",
            ktop_pct(*n as u64, kept),
            n,
            names.join(" <- ")
        );
    }
    out
}

/// Render `/proc/<pid>/perf`: one process's syscall accounting.
pub fn proc_report(proc: &LinuxProcess, pid: u64) -> String {
    let perf = proc.perf();
    let (total, ns) = perf.totals();
    let mut rows: Vec<(u32, u64, u64)> = Vec::new();
    for i in 0..PERF_NR {
        let calls = perf.calls(i);
        if calls != 0 {
            rows.push((i as u32, calls, perf.per_ns[i].load(Relaxed)));
        }
    }
    let mut out = String::new();
    let path = proc.execute_path();
    let name = if path.is_empty() { "?" } else { path.as_str() };
    let _ = writeln!(out, "eclipse perf — pid {} ({})", pid, name);
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "syscalls total: {}   time in syscalls: {:.3} ms",
        total,
        ns as f64 / 1_000_000.0
    );
    let _ = writeln!(out);
    fmt_table(&mut out, rows);
    out
}

/// Run `f` with the sampling interval at `n`, and alone: nothing else in the
/// test binary may be looking at the interval meanwhile.
///
/// [`SAMPLE_INTERVAL`] is one process-global static -- it is a boot knob, and
/// production sets it once -- so without this turnstile two tests that want
/// different intervals read each other's, which showed up as three failures
/// at `--test-threads=16` and none at 1. The per-process counters needed no
/// such thing: each test already uses a pid of its own.
///
/// Lock order, for anything that also needs the boot recorder's turnstile
/// ([`crate::boot_trace::alone_with_the_recorder`]): **this one first**.
#[cfg(test)]
pub(crate) fn with_interval(n: u32, f: impl FnOnce()) {
    static GUARD: spin::Mutex<()> = spin::Mutex::new(());
    let _guard = GUARD.lock();
    let was = sample_interval();
    set_sample_interval(n);
    f();
    set_sample_interval(was);
}

#[cfg(test)]
mod report_tests;

#[cfg(test)]
mod sampling_tests {
    //! The latency sampler: which syscalls get a clock reading, and what the
    //! stored totals mean once only one call in `n` is timed.
    //!
    //! Every test runs inside [`with_interval`], because the interval is one
    //! static the whole crate's test binary shares.

    use super::*;
    use crate::process::ProcessExt;
    use rcore_fs_ramfs::RamFS;
    use zircon_object::object::KoID;
    use zircon_object::task::Process;

    /// A real process, so the tests go through the **production** [`record`]
    /// and not a copy of its arithmetic.
    ///
    /// The first version of these tests had a `record_scaled` helper in the
    /// test module that repeated the scaling, and it cost four surviving
    /// mutants: removing the scaling from `record`, making it wrap instead of
    /// saturate, and two more all passed, because nothing in the suite ever
    /// called the function being mutated. **A test that reimplements what it
    /// is testing tests the reimplementation.**
    ///
    /// Each test uses a pid of its own: the per-process counters are the
    /// subject here, and `cargo test` runs in parallel.
    fn a_process(pid: KoID) -> alloc::sync::Arc<Process> {
        Process::create_linux(&zircon_object::task::ROOT_JOB, RamFS::new(), 0, None, pid).unwrap()
    }

    /// The interval can never be zero, whatever it is set to: `should_time`
    /// takes `count % n`, and a zero would be a division by zero in the
    /// syscall entry path of every process -- a boot knob typo taking the
    /// machine down.
    #[test]
    fn a_zero_interval_is_refused_and_reads_as_one() {
        with_interval(16, || {
            set_sample_interval(0);
            assert_eq!(sample_interval(), 1);
            // The two guards cover each other, so asserting the reading
            // alone measures neither: the store clamps, and so does the
            // load. What is STORED says which of them did it.
            assert_eq!(
                SAMPLE_INTERVAL.load(Relaxed),
                1,
                "a zero was stored and only the reading hid it"
            );
            // And the other way round: a zero that reached the static --
            // production never puts one there, which is exactly why the
            // reading has to survive one -- still reads as one.
            SAMPLE_INTERVAL.store(0, Relaxed);
            assert_eq!(sample_interval(), 1);
            // And the arithmetic it feeds does not trap: `should_time` takes
            // `count % n`, which with a zero would be a division by zero in
            // the syscall entry path of every process.
            let proc = a_process(910_001);
            assert!(proc.linux().perf().should_time());
            record(proc.linux(), 0, 100, true);
        });
    }

    /// `PERFSAMPLE=1` is the exact mode: every syscall is timed, and a
    /// reading is stored at face value rather than multiplied.
    #[test]
    fn an_interval_of_one_times_every_syscall_and_scales_nothing() {
        with_interval(1, || {
            let proc = a_process(910_002);
            let p = proc.linux();
            for _ in 0..8 {
                assert!(p.perf().should_time(), "every call is timed at interval 1");
                record(p, 0, 100, true);
            }
            assert_eq!(p.perf().totals(), (8, 800));
        });
    }

    /// At interval `n`, one call in `n` is timed -- the first, then every
    /// `n`th after it.
    #[test]
    fn one_call_in_n_is_timed() {
        with_interval(4, || {
            let proc = a_process(910_003);
            let p = proc.linux();
            let mut timed = 0;
            for _ in 0..16 {
                let t = p.perf().should_time();
                if t {
                    timed += 1;
                }
                record(p, 0, 100, t);
            }
            assert_eq!(timed, 4, "16 calls at interval 4");
            // Counts exact, time extrapolated: four readings of 100 ns, each
            // standing for four calls.
            assert_eq!(p.perf().totals(), (16, 16 * 100));
        });
        // Sixteen calls at interval 4 are also four at interval 5, so that
        // count alone does not say which interval the sampler used. Twenty
        // tells them apart, and it is the only thing that does: nothing else
        // here notices a sampler that times one call in `n + 1`.
        with_interval(4, || {
            let proc = a_process(910_013);
            let p = proc.linux();
            let mut timed = 0;
            for _ in 0..20 {
                let t = p.perf().should_time();
                timed += t as u32;
                record(p, 0, 100, t);
            }
            assert_eq!(timed, 5, "20 calls at interval 4");
        });
        // And at interval 2, where the fast path for exact mode must NOT
        // fire: every other call, not every one.
        with_interval(2, || {
            let proc = a_process(910_014);
            let p = proc.linux();
            let mut timed = 0;
            for _ in 0..16 {
                let t = p.perf().should_time();
                timed += t as u32;
                record(p, 0, 100, t);
            }
            assert_eq!(timed, 8, "16 calls at interval 2");
        });
    }

    /// **The property that makes the estimate usable.** The scaled total is
    /// what timing every call would have produced, for a syscall whose cost
    /// does not depend on where it falls in the sequence.
    #[test]
    fn the_scaled_total_matches_what_timing_every_call_would_give() {
        let exact = {
            let proc = a_process(910_004);
            let p = proc.linux();
            with_interval(1, || {
                for _ in 0..64 {
                    record(p, 0, 250, true);
                }
            });
            p.perf().totals()
        };
        let sampled = {
            let proc = a_process(910_005);
            let p = proc.linux();
            with_interval(8, || {
                for _ in 0..64 {
                    let t = p.perf().should_time();
                    record(p, 0, 250, t);
                }
            });
            p.perf().totals()
        };
        assert_eq!(exact, sampled);
    }

    /// An untimed call is counted and contributes no time.
    #[test]
    fn an_untimed_call_is_counted_and_adds_no_time() {
        with_interval(1_000_000, || {
            let proc = a_process(910_006);
            let p = proc.linux();
            // Past the first call nothing is sampled at this interval.
            record(p, 0, 999, p.perf().should_time());
            for _ in 0..32 {
                assert!(!p.perf().should_time());
                record(p, 0, 999, false);
            }
            let (calls, ns) = p.perf().totals();
            assert_eq!(calls, 33, "every call is counted");
            // Only the first was timed, scaled by the interval. The 32
            // untimed calls contribute nothing -- which is the *visible*
            // half; that they also skip the two `fetch_add`s is a cost, not
            // a value, and `sampling_benches` is where that is held.
            assert_eq!(ns, 999 * 1_000_000);
        });
    }

    /// A reading so large that scaling it would wrap saturates instead. The
    /// clock can read a huge span across a migration between unsynchronised
    /// TSCs, and a wrapped total is a negative-looking figure in a report
    /// rather than a big one.
    #[test]
    fn a_reading_too_large_to_scale_saturates() {
        with_interval(16, || {
            let proc = a_process(910_007);
            let p = proc.linux();
            record(p, 0, u64::MAX / 2, true);
            let (_, ns) = p.perf().totals();
            assert_eq!(ns, u64::MAX, "scaling saturates rather than wrapping");
        });
    }

    /// The table says the time columns are an estimate, and says it only when
    /// they are.
    ///
    /// A reader who takes an extrapolated `AVG us` for a measured one reads a
    /// sampling artefact as a stall, and that is the kind of figure this
    /// kernel's debugging actually turns on.
    #[test]
    fn the_report_says_when_the_time_columns_are_estimated() {
        with_interval(16, || {
            let mut out = String::new();
            fmt_table(&mut out, alloc::vec![(0, 100, 1_000)]);
            assert!(out.contains("estimated from 1 call in 16"), "{}", out);
            assert!(out.contains("PERFSAMPLE=1"), "{}", out);
        });
        with_interval(1, || {
            let mut out = String::new();
            fmt_table(&mut out, alloc::vec![(0, 100, 1_000)]);
            assert!(
                !out.contains("estimated"),
                "exact mode must not claim an estimate: {}",
                out
            );
        });
    }
}

#[cfg(test)]
mod tracer_override_tests {
    //! The one thing that must not be sampled: the boot tracer's own rows.
    //!
    //! `/proc/bootprofile` exists to say which syscall ate 350 ms of the
    //! desktop's startup, and it puts a duration against every call it
    //! records. With one call in sixteen timed, fifteen of its rows would
    //! read `0 ns` -- not "unknown", *zero*, which reads as a fast syscall
    //! and is the opposite of what the file is for.
    //!
    //! Every test here takes the recorder's turnstile, because arming it is
    //! process-global state shared with `boot_trace`'s own tests.

    use super::*;
    use crate::process::ProcessExt;
    use rcore_fs_ramfs::RamFS;
    use zircon_object::object::KoID;
    use zircon_object::task::Process;

    fn a_process(pid: KoID) -> alloc::sync::Arc<Process> {
        Process::create_linux(&zircon_object::task::ROOT_JOB, RamFS::new(), 0, None, pid).unwrap()
    }

    /// With the tracer off, the sampler decides: a process that has just made
    /// a call is inside the interval and must *not* be timed.
    #[test]
    fn with_the_tracer_off_the_sampler_decides() {
        with_interval(16, || {
            let _alone = crate::boot_trace::alone_with_the_recorder();
            let proc = a_process(920_001);
            let p = proc.linux();
            assert!(
                should_time_syscall(p.perf()),
                "the first call of a process is the sampled one"
            );
            record(p, 0, 100, true);
            assert!(
                !should_time_syscall(p.perf()),
                "the second call of sixteen was timed anyway: nothing is being saved"
            );
        });
    }

    /// Armed, and every call is timed whatever the interval says.
    #[test]
    fn an_armed_tracer_times_every_syscall() {
        with_interval(16, || {
            let _alone = crate::boot_trace::alone_with_the_recorder();
            let proc = a_process(920_002);
            let p = proc.linux();
            crate::boot_trace::set_target("bootprofile-test");
            assert!(crate::boot_trace::enabled());
            for n in 0..40u64 {
                assert!(
                    should_time_syscall(p.perf()),
                    "call {} went untimed with the boot tracer armed: its row would read 0 ns",
                    n
                );
                record(p, 0, 100, true);
            }
        });
    }

    /// And the override is the tracer's, not a blanket "always true": with
    /// the interval at 1 both reasons agree, so the test above could pass on
    /// a mutant that ignores the sampler entirely. This is the other side.
    #[test]
    fn the_override_is_the_tracers_and_not_unconditional() {
        with_interval(4, || {
            let _alone = crate::boot_trace::alone_with_the_recorder();
            let proc = a_process(920_003);
            let p = proc.linux();
            // Off: one in four.
            let mut timed_off = 0;
            for _ in 0..16 {
                if should_time_syscall(p.perf()) {
                    timed_off += 1;
                }
                record(p, 0, 100, true);
            }
            assert_eq!(
                timed_off, 4,
                "the sampler is not sampling with the tracer off"
            );

            crate::boot_trace::set_target("bootprofile-test");
            let mut timed_on = 0;
            for _ in 0..16 {
                if should_time_syscall(p.perf()) {
                    timed_on += 1;
                }
                record(p, 0, 100, true);
            }
            assert_eq!(
                timed_on, 16,
                "the armed tracer did not override the sampler"
            );
        });
    }
}

#[cfg(test)]
mod sampling_benches {
    //! What the sampler costs, against what it saves.
    //!
    //! The saving is in `kernel-hal`: `rdtsc_alone` there benches at **10.91
    //! ns**, and the dispatch read the clock twice on every syscall. At the
    //! default interval of 16, fifteen syscalls in sixteen now read it
    //! neither time, so the saving is about `2 * 10.91 * 15/16` -- call it
    //! 20 ns -- against whatever [`ProcPerf::should_time`] costs, which is
    //! the row below.
    //!
    //! `should_time` is one relaxed load and a modulo of a counter the exit
    //! path of the same syscall increments anyway, so the line is already
    //! wanted by this CPU. If this row were not far under a nanosecond the
    //! sampler would not be worth having, which is why it is here.
    //!
    //! Measured here (host, three runs):
    //!
    //! ```text
    //! should_time_at_the_default_interval    1.85 ns
    //! should_time_in_exact_mode              0.61 ns   (the b.iter floor)
    //! proc_perf_record_timed                24.4  ns
    //! proc_perf_record_untimed              12.9  ns
    //! ```
    //!
    //! So the decision costs 1.85 ns and replaces ~21.8 ns of clock on
    //! fifteen calls in sixteen. The accounting pair is the other half and
    //! was not expected: timed is four relaxed increments and untimed two,
    //! and the figure halves with the count -- 6 ns per `lock xadd` even
    //! uncontended, which is what makes that halving the evidence and not
    //! noise. Untimed also leaves two shared lines clean, which no
    //! single-threaded row can show.

    use super::*;
    use test::{black_box, Bencher};

    #[bench]
    fn should_time_at_the_default_interval(b: &mut Bencher) {
        with_interval(DEFAULT_SAMPLE_INTERVAL, || {
            let p = ProcPerf::new();
            b.iter(|| black_box(black_box(&p).should_time()));
        });
    }

    /// Exact mode, which short-circuits before the load and the modulo: the
    /// floor of the decision.
    #[bench]
    fn should_time_in_exact_mode(b: &mut Bencher) {
        with_interval(1, || {
            let p = ProcPerf::new();
            b.iter(|| black_box(black_box(&p).should_time()));
        });
    }

    /// The per-process accounting of a timed call: four relaxed increments.
    #[bench]
    fn proc_perf_record_timed(b: &mut Bencher) {
        let p = ProcPerf::new();
        b.iter(|| black_box(&p).record(black_box(0), black_box(1_000), black_box(true)));
    }

    /// The same untimed: two increments instead of four, which is the other
    /// half of what the sampler buys -- the two it skips are on lines shared
    /// by every thread of the process.
    #[bench]
    fn proc_perf_record_untimed(b: &mut Bencher) {
        let p = ProcPerf::new();
        b.iter(|| black_box(&p).record(black_box(0), black_box(0), black_box(false)));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn file_reads_line_reports_totals_and_the_average_wait() {
        let l = super::file_reads_line((4, 4 * 65536, 2_000_000, 1_500_000));
        assert_eq!(
            l,
            "file reads:   4 reads, 256 KiB, 2.0 ms waited (avg 500.0 us, longest 1.5 ms)"
        );
        assert!(super::file_reads_line((0, 0, 0, 0)).contains("0 reads"));
    }

    use super::*;

    /// Two figures are the same to within a rounding error of the last decimal
    /// the report prints.
    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 0.05, "{} != {}", a, b);
    }

    /// A snapshot `ns` nanoseconds into the boot, with every counter at zero.
    /// Tests set only the fields they are about.
    fn at(ns: u64) -> Sample {
        Sample {
            uptime_ns: ns,
            ..Default::default()
        }
    }

    /// A windowed reading of a pegged box with the timer ticking normally, so
    /// no arm of the ladder fires on its own. Tests set the one field they
    /// are about and read the verdict back.
    fn pegged() -> Busy {
        Busy {
            window_s: 1.0,
            idle_pct: 1.0,
            busy_pct: 99.0,
            timer_per_s: 250.0,
            windowed: true,
            ..Default::default()
        }
    }

    // ── The arithmetic the figures are built from ──────────────────────────

    #[test]
    fn a_share_of_nothing_is_zero_rather_than_a_division() {
        // Every counter behind these is monotonic, so a window in which
        // nothing happened gives a zero denominator. That is "no data", not a
        // division to go through with.
        assert_eq!(pct_of(0, 0), 0.0);
        assert_eq!(pct_of(7, 0), 0.0);
        // No span, and no cores to have been idle on it.
        assert_eq!(pct_idle(5, 0, 4), 0.0);
        assert_eq!(pct_idle(5, 1_000, 0), 0.0);
        close(pct_of(1, 4), 25.0);
    }

    #[test]
    fn an_idle_share_is_capped_at_a_hundred_per_cent() {
        // Four cores over a one-second span have four core-seconds to be idle
        // in.
        close(pct_idle(2_000_000_000, 1_000_000_000, 4), 50.0);
        close(pct_idle(4_000_000_000, 1_000_000_000, 4), 100.0);
        // A core that came online mid-window reports nap time from before the
        // window's start, so the sum can exceed the capacity. Past 100% the
        // busy share would go negative and the verdict would read as idle.
        assert_eq!(pct_idle(9_000_000_000, 1_000_000_000, 4), 100.0);
    }

    // ── What a window is, and is not ───────────────────────────────────────

    #[test]
    fn the_first_read_after_boot_reports_the_lifetime_average_and_says_so() {
        let cur = Sample {
            uptime_ns: 10_000_000_000,
            idle_ns: 20_000_000_000,
            idle_cb_total: 400,
            idle_cb_busy: 100,
            polled: 5_000,
            weak: 30,
            timer_ticks: 2_500,
            tick_user: 90,
            tick_total: 100,
        };
        let b = Busy::over(None, cur, 4);
        assert!(
            !b.windowed,
            "nothing to measure against is not a measurement"
        );
        close(b.window_s, 10.0);
        close(b.idle_pct, 50.0); // 20s of nap over 4 cores x 10s
        close(b.busy_pct, 50.0);
        close(b.cb_work_pct, 25.0);
        close(b.polls_per_s, 500.0);
        close(b.weak_per_s, 3.0);
        close(b.timer_per_s, 250.0);
        close(b.user_pct, 90.0);
    }

    #[test]
    fn a_window_charges_only_what_happened_inside_it() {
        // An early user-space burner: 990 of the first 1000 ticks were ring 3.
        let prev = Sample {
            uptime_ns: 1_000_000_000,
            tick_user: 990,
            tick_total: 1_000,
            ..Default::default()
        };
        // A second later the process is gone and every new tick is kernel.
        let cur = Sample {
            uptime_ns: 2_000_000_000,
            tick_user: 990,
            tick_total: 1_100,
            ..Default::default()
        };
        let win = Busy::over(Some(prev), cur, 1);
        assert!(win.windowed);
        close(win.user_pct, 0.0);
        // The lifetime average still reads as if it were burning, which is the
        // figure the verdict used to be handed.
        close(Busy::over(None, cur, 1).user_pct, 90.0);
    }

    #[test]
    fn a_window_of_no_length_is_not_a_window() {
        // Two reads inside one timer granule. The span has no capacity to be
        // idle in, so the idle share comes out zero and the busy share a flat
        // 100% -- which must not be handed to the verdict as measured.
        let prev = at(5_000_000_000);
        let cur = Sample {
            idle_ns: 4_000_000_000,
            ..at(5_000_000_000)
        };
        let b = Busy::over(Some(prev), cur, 1);
        assert!(!b.windowed);
        close(b.busy_pct, 20.0); // the lifetime figure, not 100
        assert!(b.attribution().starts_with("unknown"));
    }

    #[test]
    fn a_clock_that_stepped_back_is_not_a_window() {
        let prev = at(9_000_000_000);
        let cur = Sample {
            idle_ns: 8_000_000_000,
            ..at(5_000_000_000)
        };
        let b = Busy::over(Some(prev), cur, 2);
        assert!(!b.windowed);
        close(b.busy_pct, 20.0);
    }

    #[test]
    fn the_window_subtracts_the_state_at_its_start_from_every_figure() {
        // A box that was hammered for its first minute and has been quiet
        // since: every cumulative counter carries that minute, and a figure
        // that forgets to subtract it reports the old load forever.
        let prev = Sample {
            uptime_ns: 60_000_000_000,
            idle_ns: 6_000_000_000,
            idle_cb_total: 10_000,
            idle_cb_busy: 9_000,
            polled: 600_000,
            weak: 60_000,
            timer_ticks: 15_000,
            tick_user: 14_000,
            tick_total: 15_000,
        };
        // One further second, on two cores, spent almost entirely halted.
        let cur = Sample {
            uptime_ns: 61_000_000_000,
            idle_ns: 7_800_000_000,
            idle_cb_total: 10_100,
            idle_cb_busy: 9_001,
            polled: 600_010,
            weak: 60_001,
            timer_ticks: 15_250,
            tick_user: 14_002,
            tick_total: 15_250,
        };
        let b = Busy::over(Some(prev), cur, 2);
        close(b.idle_pct, 90.0);
        close(b.busy_pct, 10.0);
        close(b.cb_work_pct, 1.0);
        close(b.polls_per_s, 10.0);
        close(b.weak_per_s, 1.0);
        close(b.timer_per_s, 250.0);
        close(b.user_pct, 0.8);
        assert!(b.attribution().starts_with("none — cores"));

        // The same counters read as the lifetime average still describe the
        // first minute, which is the reading this window exists to replace.
        let life = Busy::over(None, cur, 2);
        close(life.idle_pct, 6.4);
        close(life.cb_work_pct, 89.1);
        close(life.user_pct, 91.8);
        assert!(life.attribution().starts_with("unknown"));
    }

    #[test]
    fn the_rates_are_per_second_of_the_window_not_of_the_uptime() {
        // Ten seconds up, the last half-second measured.
        let prev = Sample {
            uptime_ns: 9_500_000_000,
            polled: 1_000,
            weak: 100,
            timer_ticks: 2_000,
            ..Default::default()
        };
        let cur = Sample {
            uptime_ns: 10_000_000_000,
            polled: 1_500,
            weak: 150,
            timer_ticks: 2_125,
            ..Default::default()
        };
        let b = Busy::over(Some(prev), cur, 1);
        close(b.window_s, 0.5);
        close(b.polls_per_s, 1_000.0);
        close(b.weak_per_s, 100.0);
        close(b.timer_per_s, 250.0);
        // Over the whole uptime the same counters are a quarter of that.
        close(Busy::over(None, cur, 1).polls_per_s, 150.0);
    }

    #[test]
    fn a_counter_that_went_backwards_does_not_wrap_the_window() {
        // Nothing here should ever go down, but a counter reset (a CPU that
        // came back, a snapshot that raced a write) would come out as a
        // near-u64::MAX delta and peg every rate.
        let prev = Sample {
            uptime_ns: 1_000_000_000,
            idle_ns: 5_000_000_000,
            idle_cb_total: 500,
            idle_cb_busy: 200,
            polled: 900,
            weak: 90,
            timer_ticks: 250,
            tick_user: 80,
            tick_total: 100,
        };
        let cur = at(2_000_000_000);
        let b = Busy::over(Some(prev), cur, 1);
        close(b.idle_pct, 0.0);
        close(b.cb_work_pct, 0.0);
        close(b.polls_per_s, 0.0);
        close(b.weak_per_s, 0.0);
        close(b.timer_per_s, 0.0);
        close(b.user_pct, 0.0);
    }

    #[test]
    fn the_idle_share_is_spread_over_the_cores_that_came_online() {
        // An AP that failed SMP bring-up never runs the idle loop: counting it
        // in the denominator charges its absence as busy time.
        let prev = at(1_000_000_000);
        let cur = Sample {
            idle_ns: 2_000_000_000,
            ..at(2_000_000_000)
        };
        close(Busy::over(Some(prev), cur, 2).idle_pct, 100.0);
        close(Busy::over(Some(prev), cur, 4).idle_pct, 50.0);
    }

    // ── The verdict ladder ─────────────────────────────────────────────────

    #[test]
    fn nothing_is_attributed_without_a_window() {
        // A long-uptime box that was busy once reads as 100% busy with every
        // rate rounding to zero, which is the exact shape of a kernel
        // livelock. Refusing to judge is the whole point of the first arm.
        let b = Busy {
            windowed: false,
            ..pegged()
        };
        assert!(b.attribution().starts_with("unknown"));
        assert!(!b.off_scheduler_wedge());
    }

    #[test]
    fn a_box_that_reaches_halt_is_not_attributed() {
        let b = Busy {
            busy_pct: 49.0,
            cb_work_pct: 99.0,
            ..pegged()
        };
        assert!(b.attribution().starts_with("none — cores"));
    }

    #[test]
    fn every_core_parked_in_hlt_says_the_busy_time_has_already_stopped() {
        let b = Busy {
            all_halted: true,
            cb_work_pct: 99.0,
            ..pegged()
        };
        let verdict = b.attribution();
        assert!(verdict.starts_with("NONE NOW"), "{}", verdict);
        // This arm is only reachable with a real window (the no-window arm is
        // first), so the busy% above was measured, not averaged. Blaming a
        // lifetime average here sent the reader back to a figure they were
        // already looking at.
        assert!(!verdict.contains("lifetime"), "{}", verdict);
    }

    #[test]
    fn the_ladder_names_the_first_path_that_fits() {
        let drain = Busy {
            cb_work_pct: 51.0,
            weak_per_s: 1_000.0,
            user_pct: 99.0,
            polls_per_s: 1e6,
            ..pegged()
        };
        assert!(drain.attribution().starts_with("deferred-job drain"));

        let weak = Busy {
            weak_per_s: 101.0,
            user_pct: 99.0,
            polls_per_s: 1e6,
            ..pegged()
        };
        assert!(weak.attribution().starts_with("weak-executor yields"));

        let user = Busy {
            user_pct: 61.0,
            polls_per_s: 1e6,
            ..pegged()
        };
        assert!(user.attribution().starts_with("user thread busy-spin"));

        let poll = Busy {
            polls_per_s: 5_001.0,
            ..pegged()
        };
        assert!(poll.attribution().starts_with("task busy-poll"));

        assert!(pegged().attribution().starts_with("unclear"));
    }

    /// And a figure that stops just short of its threshold names nothing.
    ///
    /// The ladder above is built from figures just PAST each threshold, so
    /// every one of the four could be read at a tenth of its value and the
    /// test would still pass -- and a threshold read too low names a healthy
    /// box as a livelock, which is the one answer of this line nobody can
    /// check against anything else.
    #[test]
    fn a_figure_short_of_its_threshold_names_nothing() {
        for b in [
            Busy {
                cb_work_pct: 50.0,
                ..pegged()
            },
            Busy {
                weak_per_s: 100.0,
                ..pegged()
            },
            Busy {
                user_pct: 60.0,
                ..pegged()
            },
            Busy {
                polls_per_s: 5_000.0,
                ..pegged()
            },
        ] {
            assert!(
                b.attribution().starts_with("unclear"),
                "named a path at {:?}: {}",
                b,
                b.attribution()
            );
        }
    }

    #[test]
    fn an_off_scheduler_wedge_needs_every_run_loop_counter_quiet() {
        let wedged = Busy {
            timer_per_s: 49.0,
            ..pegged()
        };
        assert!(wedged.off_scheduler_wedge());
        assert!(wedged.attribution().starts_with("OFF-SCHEDULER spin"));

        // Any one of the conjuncts alone rules it out: the run loop is running,
        // so whatever the cores are doing they are still reaching it.
        for other in [
            Busy {
                busy_pct: 50.0,
                ..wedged
            },
            Busy {
                cb_work_pct: 1.0,
                ..wedged
            },
            Busy {
                weak_per_s: 1.0,
                ..wedged
            },
            Busy {
                polls_per_s: 1.0,
                ..wedged
            },
            Busy {
                timer_per_s: 50.0,
                ..wedged
            },
            Busy {
                windowed: false,
                ..wedged
            },
        ] {
            assert!(!other.off_scheduler_wedge(), "wedge claimed at {:?}", other);
        }
    }

    #[test]
    fn a_user_space_burner_is_named_only_while_it_is_burning() {
        // The whole chain, from two snapshots to the one line of the report
        // that survives a photo of the console.
        let prev = Sample {
            uptime_ns: 60_000_000_000,
            tick_user: 14_000,
            tick_total: 15_000,
            timer_ticks: 15_000,
            ..Default::default()
        };
        let mut burning = Busy::over(
            Some(prev),
            Sample {
                uptime_ns: 61_000_000_000,
                tick_user: 14_240,
                tick_total: 15_250,
                timer_ticks: 15_250,
                ..Default::default()
            },
            1,
        );
        burning.all_halted = false;
        assert!(burning.attribution().starts_with("user thread busy-spin"));

        // Same box a second later with the process gone: the cores are still
        // pegged (something else now), but the ring-3 share of the window has
        // collapsed and the verdict must stop pointing at user space.
        let mut gone = Busy::over(
            Some(prev),
            Sample {
                uptime_ns: 61_000_000_000,
                tick_user: 14_000,
                tick_total: 15_250,
                timer_ticks: 15_250,
                ..Default::default()
            },
            1,
        );
        gone.all_halted = false;
        assert!(!gone.attribution().contains("user thread"));
    }

    // ── The lines of the report ────────────────────────────────────────────

    #[test]
    fn a_sub_zero_temperature_keeps_its_sign_on_both_halves() {
        assert_eq!(fmt_temp_c(42_500), "42.5 C");
        assert_eq!(fmt_temp_c(0), "0.0 C");
        // The sensor reads below TjMax, so a cold part -- or one with a low
        // MSR_TEMPERATURE_TARGET -- goes negative. A signed remainder printed
        // the fraction with its own minus sign.
        assert_eq!(fmt_temp_c(-27_500), "-27.5 C");
        // And between zero and minus one degree the integer half rounds to a
        // bare "0", so the sign has to be carried separately or it is lost.
        assert_eq!(fmt_temp_c(-500), "-0.5 C");
    }

    #[test]
    fn the_fork_phases_add_up_to_the_total() {
        // Two mappings, 100 us of fork each: 10 create_child, 20 protect,
        // 60 map_committed, so 10 is unaccounted.
        let line = fork_phase_line((2, 200_000, 20_000, 40_000, 120_000, 8)).unwrap();
        assert!(
            line.contains("2 mappings cloned, 100.0 us each"),
            "{}",
            line
        );
        assert!(line.contains("create_child 10.0"), "{}", line);
        assert!(line.contains("protect 20.0"), "{}", line);
        assert!(line.contains("map_committed 60.0"), "{}", line);
        // Leaving map_committed inside "rest" printed the largest phase twice,
        // under its own name and again as the unaccounted remainder -- which
        // is the column read precisely to find time that is in no phase.
        assert!(line.contains("rest 10.0"), "{}", line);
        assert!(line.contains("4.0 allocs each"), "{}", line);
    }

    #[test]
    fn fork_phases_that_overrun_their_total_do_not_wrap_the_rest() {
        // The phases are summed by separate atomics and read one at a time, so
        // a fork in flight can be counted in a phase but not yet in the total.
        let line = fork_phase_line((1, 1_000, 900, 900, 900, 0)).unwrap();
        assert!(line.contains("rest 0.0"), "{}", line);
        // Each of the three subtractions has to hold on its own, and the
        // first is the only one a total larger than the phase behind it
        // never reaches: with 900 taken off 1000 there is nothing to wrap,
        // whichever subtraction it is.
        for stats in [
            (1u64, 1_000u64, 1_500u64, 0u64, 0u64, 0u64),
            (1, 1_000, 0, 1_500, 0, 0),
            (1, 1_000, 0, 0, 1_500, 0),
        ] {
            let line = fork_phase_line(stats).unwrap();
            assert!(line.contains("rest 0.0"), "{:?}: {}", stats, line);
        }
    }

    #[test]
    fn no_fork_measured_prints_no_line() {
        assert!(fork_phase_line((0, 0, 0, 0, 0, 0)).is_none());
    }

    /// The data rows of a rendered table, by their shape.
    ///
    /// This used to be `lines().skip(1)`, which assumed the table's preamble
    /// was exactly the column header -- and the moment a second preamble line
    /// appeared (the note saying the time columns are sampled) the test read
    /// it as the busiest syscall. Selecting rows by what a row looks like
    /// says what the test means and survives the next line added above them.
    fn table_rows(out: &str) -> Vec<&str> {
        out.lines()
            .map(str::trim)
            .filter(|l| l.starts_with("sys_"))
            .collect()
    }

    #[test]
    fn the_syscall_table_is_busiest_first_and_skips_what_was_never_called() {
        let mut out = String::new();
        fmt_table(
            &mut out,
            alloc::vec![(1, 5, 5_000_000), (2, 50, 1_000_000), (3, 0, 0)],
        );
        let rows = table_rows(&out);
        let names: Vec<&str> = rows
            .iter()
            .map(|l| l.split_whitespace().next().unwrap())
            .collect();
        assert_eq!(names, alloc::vec!["sys_2", "sys_1"]);
        // A row that was never called is not a row; its average would be a
        // division by zero.
        assert!(!out.contains("sys_3"), "{}", out);
        // 5 calls over 5 ms total is 1000 us each; the total column is ms.
        assert!(rows[0].contains("1.000"), "{}", rows[0]);
        assert!(
            rows[1].contains("5.000") && rows[1].contains("1000.00"),
            "{}",
            rows[1]
        );
    }

    #[test]
    fn an_unknown_syscall_number_is_named_after_its_number() {
        // No resolver is registered in a unit-test binary -- `linux-syscall`
        // installs it -- so this is the fallback path, and it must never be
        // empty or the table loses its first column.
        assert_eq!(name_of(4_242), "sys_4242");
    }

    #[test]
    fn only_the_lapic_vectors_carry_a_note() {
        assert_eq!(irq_note(0xf0), "LAPIC spurious");
        assert_eq!(irq_note(0xf1), "LAPIC timer");
        assert_eq!(irq_note(0xf2), "LAPIC error");
        assert_eq!(irq_note(0xf3), "");
        assert_eq!(irq_note(0x21), "");
    }

    #[test]
    fn a_syscall_past_the_table_still_counts_in_the_process_total() {
        let p = ProcPerf::new();
        p.record(3, 1_000, true);
        p.record(3, 3_000, true);
        p.record(PERF_NR as u32, 500, true); // out of range, must not index
        p.record(u32::MAX, 500, true);
        assert_eq!(p.totals(), (4, 5_000));
        assert_eq!(p.calls(3), 2);
        assert_eq!(p.per_ns[3].load(Relaxed), 4_000);
    }

    // ── The sampling profiler ──────────────────────────────────────────────

    fn empty_samples() -> SampleState {
        SampleState::new()
    }

    #[test]
    fn samples_cluster_into_buckets_so_one_function_adds_up() {
        let mut s = empty_samples();
        s.add(0x1000);
        s.add(0x1004);
        s.add(0x103f);
        s.add(0x1040); // the next bucket along
        assert_eq!(s.total, 4);
        assert_eq!(s.get(0x1000), Some(3));
        assert_eq!(s.get(0x1040), Some(1));
    }

    #[test]
    fn a_context_with_no_saved_pc_is_not_a_sample() {
        let mut s = empty_samples();
        s.add(0);
        assert_eq!(s.total, 0);
        assert_eq!(s.len(), 0);
    }

    #[test]
    fn a_low_address_is_a_real_bucket_not_an_empty_slot() {
        // `count == 0` is the empty mark, so bucket 0 (PCs in `1..PC_BUCKET`)
        // has to be stored as a key of zero with a non-zero count. Treating
        // key 0 as empty would drop every sample in the first bucket.
        let mut s = empty_samples();
        s.add(32);
        assert_eq!(s.len(), 1);
        assert_eq!(s.get(0), Some(1));
        s.add(33);
        assert_eq!(s.get(0), Some(2));
    }

    #[test]
    fn a_full_table_drops_new_addresses_and_keeps_counting_the_old() {
        let mut s = empty_samples();
        // From one, not zero: a zero pc is not an address and `add` drops it,
        // so starting there would leave the table one bucket short.
        // Past eleven distinct keys the old `BTreeMap` split an internal node
        // on the timer path; this many also fills the table to its cap.
        for i in 1..=TOP_MAX as u64 {
            s.add(i * PC_BUCKET);
        }
        assert_eq!(s.len(), TOP_MAX);
        assert_eq!(s.dropped, 0);
        s.add(0x9999_0000);
        assert_eq!(s.dropped, 1);
        assert_eq!(s.len(), TOP_MAX);
        // An address already in the table is still counted, full or not.
        s.add(0);
        s.add(PC_BUCKET);
        assert_eq!(s.get(PC_BUCKET), Some(2));
        assert_eq!(s.total, TOP_MAX as u64 + 2);
    }

    #[test]
    fn an_empty_profile_says_there_is_nothing_yet() {
        let out = render_top(0, 0, Vec::new());
        assert!(out.contains("no samples yet"), "{}", out);
        assert!(!out.contains("OVERHEAD"), "{}", out);
    }

    #[test]
    fn overheads_are_shares_of_the_samples_the_table_holds() {
        let out = render_top(100, 0, alloc::vec![(0x2000, 25), (0x1000, 75)]);
        let rows: Vec<&str> = out
            .lines()
            .skip_while(|l| !l.contains("OVERHEAD"))
            .collect();
        assert!(
            rows[1].contains("75.00%") && rows[1].contains("0x0000000000001000"),
            "{}",
            out
        );
        assert!(rows[2].contains("25.00%"), "{}", out);
        assert!(!out.contains("WARNING"), "{}", out);
    }

    #[test]
    fn a_full_bucket_table_says_so_and_scales_to_what_it_holds() {
        // 1000 samples taken, 900 of them on addresses the table had no room
        // for. Dividing the survivors by 1000 shows a flat profile with no row
        // over 8%, on a box where one address has every sample the table saw.
        let out = render_top(1_000, 900, alloc::vec![(0x1000, 80), (0x2000, 20)]);
        assert!(out.contains("WARNING"), "{}", out);
        assert!(out.contains("900 of 1000 samples"), "{}", out);
        assert!(
            out.contains("hottest code may not be in this list"),
            "{}",
            out
        );
        let rows: Vec<&str> = out
            .lines()
            .skip_while(|l| !l.contains("OVERHEAD"))
            .collect();
        assert!(rows[1].contains("80.00%"), "{}", out);
        assert!(rows[2].contains("20.00%"), "{}", out);
    }

    #[test]
    fn a_profile_whose_every_sample_was_dropped_reports_no_table() {
        let out = render_top(50, 50, Vec::new());
        assert!(out.contains("every sample was dropped"), "{}", out);
        assert!(!out.contains("OVERHEAD"), "{}", out);
    }

    fn ktop_taken(rows: &[([u64; kernel_hal::ktop::DEPTH], u32)]) -> kernel_hal::ktop::Taken {
        kernel_hal::ktop::Taken {
            rows: rows.to_vec(),
            samples: rows.iter().map(|r| r.1 as u64).sum(),
            full: 0,
            lock_misses: 0,
            idle_ticks: 0,
            poll_ticks: 0,
        }
    }

    fn ktop_name(a: u64) -> String {
        match a {
            0x10 => "pop_off".into(),
            0x20 => "MutexGuard::drop".into(),
            0x30 => "VmAddressRegion::fork".into(),
            0x40 => "sys_clone".into(),
            0x50 => "pmem_copy".into(),
            0x60 => "sys_futex".into(),
            _ => alloc::format!("{:#x}", a),
        }
    }

    /// The table that starts with `title` in a ktop report, as
    /// `(percent, function)` rows.
    fn ktop_table(out: &str, title: &str) -> Vec<(String, String)> {
        out.lines()
            .skip_while(|l| l.split_whitespace().next() != Some(title))
            .skip(1)
            .take_while(|l| !l.trim().is_empty())
            .map(|l| {
                let mut w = l.split_whitespace();
                let pct = String::from(w.next().unwrap());
                let _samples = w.next();
                (pct, w.collect::<Vec<_>>().join(" "))
            })
            .collect()
    }

    #[test]
    fn ktop_charges_a_released_lock_to_the_function_that_held_it() {
        // 60 ticks were delivered at the `pop_off` of a lock taken by `fork`,
        // 30 in `pmem_copy` under `fork`, 10 in `sys_futex`. Where the
        // instructions are is `pop_off`; where the time goes is `fork`.
        let t = ktop_taken(&[
            ([0x10, 0x20, 0x30, 0x40, 0, 0], 60),
            ([0x50, 0x30, 0x40, 0, 0, 0], 30),
            ([0x60, 0, 0, 0, 0, 0], 10),
        ]);
        let out = render_ktop(&t, ktop_name);
        let own = ktop_table(&out, "SELF");
        assert_eq!(own[0], ("60.00%".into(), "pop_off".into()), "{}", out);
        assert_eq!(own[1], ("30.00%".into(), "pmem_copy".into()), "{}", out);
        assert_eq!(own[2], ("10.00%".into(), "sys_futex".into()), "{}", out);
        let total = ktop_table(&out, "TOTAL");
        assert_eq!(
            total[0],
            ("90.00%".into(), "VmAddressRegion::fork".into()),
            "{}",
            out
        );
        assert_eq!(total[1], ("90.00%".into(), "sys_clone".into()), "{}", out);
        let paths = ktop_table(&out, "PATHS");
        assert_eq!(
            paths[0],
            (
                "60.00%".into(),
                "pop_off <- MutexGuard::drop <- VmAddressRegion::fork <- sys_clone".into()
            ),
            "{}",
            out
        );
        assert_eq!(paths.len(), 3, "{}", out);
    }

    #[test]
    fn ktop_counts_a_recursive_function_once_per_sample() {
        // `fork` twice on one path is still one sample spent in `fork`, and
        // the total column cannot pass 100%.
        let t = ktop_taken(&[([0x50, 0x30, 0x30, 0x40, 0, 0], 4)]);
        let out = render_ktop(&t, ktop_name);
        let total = ktop_table(&out, "TOTAL");
        assert!(
            total.contains(&("100.00%".into(), "VmAddressRegion::fork".into())),
            "{}",
            out
        );
        assert!(total.iter().all(|r| r.0 == "100.00%"), "{}", out);
        // Twice on ONE path is once; once on each of two paths is twice,
        // which is what keeps the guard from being "count the leaf only".
        let t = ktop_taken(&[
            ([0x50, 0x30, 0x40, 0, 0, 0], 3),
            ([0x60, 0x30, 0x40, 0, 0, 0], 1),
        ]);
        let out = render_ktop(&t, ktop_name);
        assert!(
            ktop_table(&out, "TOTAL").contains(&("100.00%".into(), "VmAddressRegion::fork".into())),
            "{}",
            out
        );
    }

    #[test]
    fn ktop_shares_are_of_the_samples_kept_and_the_header_says_what_was_lost() {
        let mut t = ktop_taken(&[([0x60, 0, 0, 0, 0, 0], 50)]);
        // 10 more were offered but had no room; they are in `samples`.
        t.samples += 10;
        t.full = 10;
        t.lock_misses = 5;
        t.idle_ticks = 35;
        let out = render_ktop(&t, ktop_name);
        assert!(
            out.contains(
                "kernel ticks: 65 busy (65.0%), 35 idle, 0 polling for work before halting; \
                 lost: 5 (table locked) + 10 (table full)"
            ),
            "{}",
            out
        );
        assert_eq!(
            ktop_table(&out, "SELF")[0],
            ("100.00%".into(), "sys_futex".into()),
            "{}",
            out
        );
    }

    /// The idle poll's spinning is not work: it is counted on its own and
    /// left out of the busy share, which is what the profile is a share of.
    #[test]
    fn ktop_counts_the_idle_poll_apart_from_the_busy_ticks() {
        let mut t = ktop_taken(&[([0x1000, 0, 0, 0, 0, 0], 50)]);
        t.idle_ticks = 25;
        t.poll_ticks = 25;
        let out = render_ktop(&t, ktop_name);
        assert!(
            out.contains("50 busy (50.0%), 25 idle, 25 polling for work before halting"),
            "{}",
            out
        );
    }

    #[test]
    fn ktop_with_no_busy_tick_says_how_to_take_a_window() {
        let mut t = ktop_taken(&[]);
        t.idle_ticks = 100;
        let out = render_ktop(&t, ktop_name);
        assert!(out.contains("0 busy (0.0%), 100 idle"), "{}", out);
        assert!(
            out.contains("read once, run the workload, read again"),
            "{}",
            out
        );
        assert!(!out.contains("SELF"), "{}", out);
    }
}
