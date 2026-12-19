//! How well the CPU caches serve each CPU and each program: L2 and L3 hit
//! shares, read from the CPU's own performance counters (the PMU, the same
//! counters `perf stat` reads on Linux), for `/proc/perf/cpu`.
//!
//! Measurement only: the counters are programmed once per CPU at bring-up to
//! count, never to interrupt, and nothing here changes how anything runs.
//!
//! What is counted is **demand loads that missed L1**: of those, how many the
//! L2 served (`l2_hit`) and how many it did not (`l2_miss`); of the ones that
//! got past L2, how many the L3 served (`l3_hit`) and how many went further
//! (`l3_miss`: DRAM, or another socket's cache). Plus instructions retired and
//! core cycles, for misses per thousand instructions and IPC. Where the
//! hardware counts accesses rather than hits (Arm's `L2D_CACHE`, Intel's
//! architectural LLC events), hits are accesses minus misses.
//!
//! **Per CPU**, since boot and per one-second row ([`window`]).
//!
//! **Per program**: each process carries a slot named after its executable
//! (set at `execve`, inherited by `fork`). When a CPU starts running a thread
//! of a different program than the one it ran last ([`switch_to`]), what its
//! counters moved since the last switch is added to the program it is
//! leaving. So a program is charged with its user code, its syscalls, and
//! whatever kernel work ran on that CPU until the next program came in. The
//! same program polled again costs one load and a compare.
//!
//! Where there is no usable PMU (a VM without a virtual PMU, QEMU's TCG, a
//! CPU whose events are not known here, riscv64 for now) every count reads as
//! unknown and the file says why. Off with `CACHESTAT=0`.

use crate::config::MAX_CORE_NUM;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicU8, Ordering::Relaxed};
use spin::{Mutex, Once};

/// Demand loads that missed L1 and hit L2 (or, with [`Source::access`],
/// that looked up L2).
pub const L2_HIT: usize = 0;
pub const L2_MISS: usize = 1;
/// Loads that got past L2 and hit L3 (or looked it up, see [`L2_HIT`]).
pub const L3_HIT: usize = 2;
pub const L3_MISS: usize = 3;
pub const INSTR: usize = 4;
pub const CYCLES: usize = 5;
/// Counts kept per CPU and per program.
pub const EV: usize = 6;

const EV_NAMES: [&str; EV] = ["l2_hit", "l2_miss", "l3_hit", "l3_miss", "instr", "cycles"];

/// What one CPU's architecture code programmed.
#[derive(Debug)]
pub struct Source {
    /// One line on what is counted, for the file's header.
    pub name: &'static str,
    /// Bit `k` set: count `k` is real.
    pub valid: u8,
    /// Bit [`L2_HIT`] / [`L3_HIT`] set: that counter counts lookups, and the
    /// hits are it minus the matching miss counter.
    pub access: u8,
    /// Width of each counter in bits (it wraps there).
    pub width: [u8; EV],
}

/// Program slots: 0 is "no program yet" (kernel-only work, or a process that
/// has not exec'd), the last one takes every program past the table.
pub const PROG_SLOTS: usize = 256;
/// Bytes of a program's name kept (Linux's `TASK_COMM_LEN` - 1).
pub const NAME_LEN: usize = 15;

/// 0 = not decided yet, 1 = on, 2 = off (`CACHESTAT=0`).
static STATE: AtomicU8 = AtomicU8::new(0);

/// One CPU's state, on cache lines of its own: every CPU writes its own on
/// each switch of program, and sharing a line would make them fight over it.
#[repr(align(64))]
struct PerCpu {
    source: Once<&'static Source>,
    /// Whether `source` is set: the one thing [`switch_to`] reads first, so a
    /// CPU without a PMU does nothing else.
    has: AtomicBool,
    /// The program this CPU is charging now.
    cur: AtomicU16,
    /// Raw counter values at this CPU's last [`account`]. Touched only by the
    /// CPU itself, with interrupts off.
    last: [AtomicU64; EV],
    /// Since boot (hits, not accesses).
    total: [AtomicU64; EV],
    /// `total` when this CPU's last one-second window closed.
    win: [AtomicU64; EV],
}

static CPUS: [PerCpu; MAX_CORE_NUM] = [const {
    PerCpu {
        source: Once::new(),
        has: AtomicBool::new(false),
        cur: AtomicU16::new(0),
        last: [const { AtomicU64::new(0) }; EV],
        total: [const { AtomicU64::new(0) }; EV],
        win: [const { AtomicU64::new(0) }; EV],
    }
}; MAX_CORE_NUM];
/// Since boot, per program slot.
static PROG: [[AtomicU64; EV]; PROG_SLOTS] =
    [const { [const { AtomicU64::new(0) }; EV] }; PROG_SLOTS];

struct Names {
    used: usize,
    names: [[u8; NAME_LEN]; PROG_SLOTS],
}

static NAMES: Mutex<Names> = Mutex::new(Names {
    used: 1,
    names: [[0; NAME_LEN]; PROG_SLOTS],
});

/// Latch the boot switch. Called once from the primary's init, before any CPU
/// programs its counters.
pub fn configure(cmdline: &str) {
    let off = crate::cmdline::is_off(cmdline, "CACHESTAT");
    STATE.store(if off { 2 } else { 1 }, Relaxed);
}

fn on() -> bool {
    STATE.load(Relaxed) == 1
}

/// Whether the boot switch left this on (whatever the hardware has).
pub fn enabled() -> bool {
    on()
}

/// Record what the calling CPU's architecture code programmed, and take its
/// first reading. Called once per CPU at bring-up, after the counters run.
pub fn set_source(cpu: usize, src: &'static Source, raw: &[u64; EV]) {
    if cpu >= MAX_CORE_NUM || !on() {
        return;
    }
    let c = &CPUS[cpu];
    for (l, v) in c.last.iter().zip(raw) {
        l.store(*v, Relaxed);
    }
    c.source.call_once(|| src);
    c.has.store(true, Relaxed);
}

/// The source the calling CPU programmed, if any.
pub fn source(cpu: usize) -> Option<&'static Source> {
    CPUS.get(cpu).and_then(|c| c.source.get().copied())
}

/// Turn raw counter moves into hit/miss counts: wrap at each counter's width,
/// and where a counter counts lookups, take the misses away.
pub fn deltas(src: &Source, last: &[u64; EV], now: &[u64; EV]) -> [u64; EV] {
    let mut d = [0u64; EV];
    for k in 0..EV {
        if src.valid & (1 << k) == 0 {
            continue;
        }
        let w = src.width[k];
        let mask = if w == 0 || w >= 64 {
            u64::MAX
        } else {
            (1u64 << w) - 1
        };
        d[k] = now[k].wrapping_sub(last[k]) & mask;
    }
    for (hit, miss) in [(L2_HIT, L2_MISS), (L3_HIT, L3_MISS)] {
        if src.access & (1 << hit) != 0 {
            d[hit] = d[hit].saturating_sub(d[miss]);
        }
    }
    d
}

/// Charge what this CPU's counters moved since its last reading to the CPU
/// and to the program it is running. Interrupts must be off (the timer tick
/// and a thread switch on the same CPU both come here).
fn account(cpu: usize, src: &Source) {
    let mut now = [0u64; EV];
    read_raw(&mut now);
    let c = &CPUS[cpu];
    let last: [u64; EV] = core::array::from_fn(|k| c.last[k].load(Relaxed));
    let d = deltas(src, &last, &now);
    let prog = (c.cur.load(Relaxed) as usize).min(PROG_SLOTS - 1);
    for k in 0..EV {
        c.last[k].store(now[k], Relaxed);
    }
    for (k, &dk) in d.iter().enumerate() {
        if dk != 0 {
            c.total[k].fetch_add(dk, Relaxed);
            PROG[prog][k].fetch_add(dk, Relaxed);
        }
    }
}

#[cfg(target_os = "none")]
fn read_raw(out: &mut [u64; EV]) {
    crate::imp::pmu::read(out);
}

#[cfg(not(target_os = "none"))]
fn read_raw(_out: &mut [u64; EV]) {}

/// A thread of program `slot` is about to run on this CPU. Cheap when the CPU
/// was already running that program.
#[inline]
pub fn switch_to(slot: u16) {
    if !on() {
        return;
    }
    let cpu = crate::cpu::cpu_id() as usize;
    let Some(c) = CPUS.get(cpu) else { return };
    if !c.has.load(Relaxed) || c.cur.load(Relaxed) == slot {
        return;
    }
    switch_slow(slot);
}

#[cold]
fn switch_slow(slot: u16) {
    let was_on = crate::interrupt::intr_get();
    crate::interrupt::intr_off();
    // Read again with interrupts off: the thread may have moved CPUs.
    let cpu = crate::cpu::cpu_id() as usize;
    if cpu < MAX_CORE_NUM {
        if let Some(src) = source(cpu) {
            account(cpu, src);
        }
        CPUS[cpu].cur.store(slot, Relaxed);
    }
    if was_on {
        crate::interrupt::intr_on();
    }
}

/// From the calling CPU's timer tick, when its one-second window closes:
/// L2 and L3 hit shares over the window, in thousandths; `u16::MAX` where
/// unknown.
pub fn window(cpu: usize) -> (u16, u16) {
    const NONE: (u16, u16) = (u16::MAX, u16::MAX);
    if !on() || cpu >= MAX_CORE_NUM {
        return NONE;
    }
    let Some(src) = source(cpu) else { return NONE };
    // The tick runs with interrupts off.
    account(cpu, src);
    let d: [u64; EV] = core::array::from_fn(|k| {
        let t = CPUS[cpu].total[k].load(Relaxed);
        t.wrapping_sub(CPUS[cpu].win[k].swap(t, Relaxed))
    });
    (
        hit_permille(src, &d, L2_HIT, L2_MISS),
        hit_permille(src, &d, L3_HIT, L3_MISS),
    )
}

/// `hit / (hit + miss)` in thousandths; `u16::MAX` when either count is not
/// real or nothing was counted.
pub fn hit_permille(src: &Source, d: &[u64; EV], hit: usize, miss: usize) -> u16 {
    if src.valid & (1 << hit) == 0 || src.valid & (1 << miss) == 0 {
        return u16::MAX;
    }
    let all = d[hit] as u128 + d[miss] as u128;
    if all == 0 {
        return u16::MAX;
    }
    (d[hit] as u128 * 1000 / all) as u16
}

/// The slot for a program named `name` (its executable's basename), made on
/// first use. Called at `execve`, never in a hot path.
pub fn program_slot(name: &str) -> u16 {
    if !on() {
        return 0;
    }
    let mut key = [0u8; NAME_LEN];
    let b = name.as_bytes();
    let n = b.len().min(NAME_LEN);
    key[..n].copy_from_slice(&b[..n]);
    let mut t = NAMES.lock();
    if let Some(i) = (1..t.used).find(|&i| t.names[i] == key) {
        return i as u16;
    }
    if t.used >= PROG_SLOTS - 1 {
        return (PROG_SLOTS - 1) as u16;
    }
    let i = t.used;
    t.names[i] = key;
    t.used += 1;
    i as u16
}

/// Since-boot counts of one CPU (for other kernel code, e.g. a scheduler that
/// wants to learn from them); `None` without a PMU there.
pub fn cpu_counts(cpu: usize) -> Option<[u64; EV]> {
    source(cpu)?;
    Some(core::array::from_fn(|k| CPUS[cpu].total[k].load(Relaxed)))
}

/// Since-boot counts of one program slot.
pub fn program_counts(slot: u16) -> [u64; EV] {
    let s = (slot as usize).min(PROG_SLOTS - 1);
    core::array::from_fn(|k| PROG[s][k].load(Relaxed))
}

/// Everything, for `/proc/perf/cpu`.
pub struct Snapshot {
    pub on: bool,
    /// Per CPU: its source and its since-boot counts.
    pub cpus: Vec<Option<(&'static Source, [u64; EV])>>,
    /// Name and counts of every program slot that counted anything.
    pub progs: Vec<(String, [u64; EV])>,
}

pub fn snapshot(cpus: usize) -> Snapshot {
    let cpus = cpus.min(MAX_CORE_NUM);
    let mut out = Snapshot {
        on: on(),
        cpus: Vec::new(),
        progs: Vec::new(),
    };
    for cpu in 0..cpus {
        out.cpus
            .push(source(cpu).map(|s| (s, cpu_counts(cpu).unwrap_or([0; EV]))));
    }
    let names: Vec<[u8; NAME_LEN]> = {
        let t = NAMES.lock();
        t.names[..t.used].to_vec()
    };
    for slot in 0..PROG_SLOTS {
        let c = program_counts(slot as u16);
        if c.iter().all(|&v| v == 0) {
            continue;
        }
        let name = if slot == 0 {
            String::from("(sin-programa)")
        } else if slot == PROG_SLOTS - 1 {
            String::from("(otros)")
        } else {
            match names.get(slot) {
                Some(n) => {
                    let len = n.iter().position(|&b| b == 0).unwrap_or(NAME_LEN);
                    String::from_utf8_lossy(&n[..len]).replace(' ', "_")
                }
                None => alloc::format!("slot{}", slot),
            }
        };
        out.progs.push((name, c));
    }
    out
}

fn pct(out: &mut String, pm: u16) {
    if pm == u16::MAX {
        out.push_str(" -");
    } else {
        let _ = write!(out, " {}.{}", pm / 10, pm % 10);
    }
}

/// Misses (L2 and L3) per thousand instructions, and instructions per cycle
/// x100; `None` where not counted.
fn mpki_ipc(src_valid: u8, c: &[u64; EV]) -> (Option<u64>, Option<u64>) {
    let has = |k: usize| src_valid & (1 << k) != 0;
    let mpki = (has(L2_MISS) && has(INSTR) && c[INSTR] != 0)
        .then(|| (c[L2_MISS] as u128 * 1_000_000 / c[INSTR] as u128) as u64);
    let ipc = (has(INSTR) && has(CYCLES) && c[CYCLES] != 0)
        .then(|| (c[INSTR] as u128 * 100 / c[CYCLES] as u128) as u64);
    (mpki, ipc)
}

fn milli(out: &mut String, v: Option<u64>) {
    match v {
        Some(v) => {
            let _ = write!(out, " {}.{:03}", v / 1000, v % 1000);
        }
        None => out.push_str(" -"),
    }
}

fn hundredths(out: &mut String, v: Option<u64>) {
    match v {
        Some(v) => {
            let _ = write!(out, " {}.{:02}", v / 100, v % 100);
        }
        None => out.push_str(" -"),
    }
}

/// Append the cache section of `/proc/perf/cpu`.
pub fn render_into(out: &mut String, s: &Snapshot) {
    let _ = writeln!(
        out,
        "# cache -- PMU counters, measurement only (CACHESTAT=0 turns it off)"
    );
    if !s.on {
        let _ = writeln!(out, "cache off on this boot (CACHESTAT=0)");
        return;
    }
    // One line per distinct source, naming the CPUs that use it.
    let mut seen: Vec<&'static str> = Vec::new();
    for c in s.cpus.iter().flatten() {
        if !seen.contains(&c.0.name) {
            seen.push(c.0.name);
        }
    }
    if seen.is_empty() {
        let _ = writeln!(
            out,
            "cache unavailable (no usable PMU: a VM without a virtual PMU, an unknown CPU, or riscv64)"
        );
        return;
    }
    for name in &seen {
        let _ = write!(out, "cache source {}: cpus", name);
        for (cpu, c) in s.cpus.iter().enumerate() {
            if c.is_some_and(|c| c.0.name == *name) {
                let _ = write!(out, " {}", cpu);
            }
        }
        let _ = writeln!(out);
    }
    let _ = write!(out, "# cache cpuN");
    for n in EV_NAMES {
        let _ = write!(out, " {}", n);
    }
    let _ = writeln!(
        out,
        " l2_hit% l3_hit% l2_mpki ipc  ((-) = not counted here)"
    );
    let mut total = [0u64; EV];
    let mut valid_all = 0xffu8;
    for (cpu, c) in s.cpus.iter().enumerate() {
        let Some((src, counts)) = c else { continue };
        valid_all &= src.valid;
        for (t, v) in total.iter_mut().zip(counts) {
            *t = t.wrapping_add(*v);
        }
        let _ = write!(out, "cache cpu{}", cpu);
        line_tail(out, src.valid, counts);
    }
    let _ = write!(out, "cache total");
    line_tail(out, valid_all, &total);
    let _ = writeln!(
        out,
        "# prog name {} l2_hit% l3_hit% l2_mpki ipc  (by the program running on the CPU, kernel work included)",
        EV_NAMES.join(" ")
    );
    let mut progs: Vec<&(String, [u64; EV])> = s.progs.iter().collect();
    progs.sort_by_key(|(_, c)| core::cmp::Reverse(c[L2_HIT] + c[L2_MISS] + c[L3_HIT] + c[L3_MISS]));
    for (name, c) in progs {
        let _ = write!(out, "prog {}", name);
        line_tail(out, valid_all, c);
    }
}

fn line_tail(out: &mut String, valid: u8, c: &[u64; EV]) {
    for (k, v) in c.iter().enumerate() {
        if valid & (1 << k) == 0 {
            out.push_str(" -");
        } else {
            let _ = write!(out, " {}", v);
        }
    }
    let probe = Source {
        name: "",
        valid,
        access: 0,
        width: [0; EV],
    };
    pct(out, hit_permille(&probe, c, L2_HIT, L2_MISS));
    pct(out, hit_permille(&probe, c, L3_HIT, L3_MISS));
    let (mpki, ipc) = mpki_ipc(valid, c);
    milli(out, mpki);
    hundredths(out, ipc);
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    static FULL: Source = Source {
        name: "test",
        valid: 0b11_1111,
        access: 0,
        width: [48; EV],
    };
    static ARM: Source = Source {
        name: "arm",
        valid: 0b11_1111,
        access: 1 << L2_HIT | 1 << L3_HIT,
        width: [32, 32, 32, 32, 32, 64],
    };

    #[test]
    fn deltas_wrap_at_the_counter_width() {
        let last = [(1 << 48) - 10, 0, 0, 0, 0, 0];
        let now = [5, 1, 2, 3, 4, 5];
        let d = deltas(&FULL, &last, &now);
        assert_eq!(d, [15, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn lookups_become_hits() {
        let last = [u32::MAX as u64 - 99, 0, 0, 0, 0, 0];
        let now = [900, 300, 50, 80, 0, 0];
        let d = deltas(&ARM, &last, &now);
        // 1000 L2 lookups, 300 misses: 700 hits; L3 had fewer lookups than
        // misses counted (counters skew): zero, never a wrap.
        assert_eq!(d[L2_HIT], 700);
        assert_eq!(d[L2_MISS], 300);
        assert_eq!(d[L3_HIT], 0);
    }

    #[test]
    fn invalid_counts_stay_zero_and_shares_unknown() {
        static L3ONLY: Source = Source {
            name: "llc",
            valid: 1 << L3_HIT | 1 << L3_MISS,
            access: 1 << L3_HIT,
            width: [48; EV],
        };
        let d = deltas(&L3ONLY, &[0; EV], &[9, 9, 100, 25, 9, 9]);
        assert_eq!(d, [0, 0, 75, 25, 0, 0]);
        assert_eq!(hit_permille(&L3ONLY, &d, L2_HIT, L2_MISS), u16::MAX);
        assert_eq!(hit_permille(&L3ONLY, &d, L3_HIT, L3_MISS), 750);
        assert_eq!(hit_permille(&FULL, &[0; EV], L2_HIT, L2_MISS), u16::MAX);
    }

    #[test]
    fn render_lists_cpus_totals_and_programs_by_traffic() {
        let s = Snapshot {
            on: true,
            cpus: alloc::vec![
                Some((&FULL, [900, 100, 60, 40, 10_000, 20_000])),
                None,
                Some((&FULL, [100, 0, 0, 0, 1_000, 1_000])),
            ],
            progs: alloc::vec![
                (String::from("bash"), [1, 1, 1, 1, 10, 10]),
                (String::from("rustc"), [800, 100, 60, 40, 9_000, 18_000]),
            ],
        };
        let mut out = String::new();
        render_into(&mut out, &s);
        assert!(out.contains("\ncache source test: cpus 0 2\n"), "{}", out);
        assert!(
            out.contains("\ncache cpu0 900 100 60 40 10000 20000 90.0 60.0 10.000 0.50\n"),
            "{}",
            out
        );
        assert!(!out.contains("cache cpu1"), "{}", out);
        assert!(
            out.contains("\ncache total 1000 100 60 40 11000 21000 90.9 60.0 9.090 0.52\n"),
            "{}",
            out
        );
        let rustc = out.find("prog rustc").unwrap();
        let bash = out.find("prog bash").unwrap();
        assert!(rustc < bash, "{}", out);
    }

    #[test]
    fn render_without_pmu_or_switched_off_says_why() {
        let mut out = String::new();
        render_into(
            &mut out,
            &Snapshot {
                on: true,
                cpus: alloc::vec![None, None],
                progs: Vec::new(),
            },
        );
        assert!(out.contains("cache unavailable"), "{}", out);
        let mut out = String::new();
        render_into(
            &mut out,
            &Snapshot {
                on: false,
                cpus: Vec::new(),
                progs: Vec::new(),
            },
        );
        assert!(out.contains("CACHESTAT=0"), "{}", out);
    }

    /// The program-slot table and the boot switch, both of them global and
    /// one-way: a name takes a slot for the rest of the boot, and the table
    /// filling up is a state nothing undoes. So this is the **only** test
    /// that touches [`program_slot`] or [`configure`], and it asks everything
    /// it has to ask here, in order, ending with the table full.
    ///
    /// What it is about: the slot is what every count is filed under, so two
    /// programs sharing one slot is two programs' work charged to one name,
    /// and one program taking a new slot on every `execve` is a table that
    /// fills up in a few seconds of shell.
    #[test]
    fn program_slots_are_one_per_name_kept_to_fifteen_bytes_until_the_table_fills() {
        configure("ROOT=/dev/vda:LOG=error");
        assert!(enabled(), "nothing on the line turned it off");

        // A name gets a slot, and asking again gets the same one: `execve` of
        // the same program must not take a slot each time.
        let a = program_slot("prog-a");
        assert_ne!(a, 0, "a named program is not slot 0 (no program yet)");
        assert_ne!(a, (PROG_SLOTS - 1) as u16, "nor the overflow slot");
        assert_eq!(program_slot("prog-a"), a, "the same name took a new slot");
        let b = program_slot("prog-b");
        assert_ne!(b, a, "two programs share one slot");
        assert_eq!(program_slot("prog-a"), a, "and the first one still holds");

        // Fifteen bytes of the name are kept, as Linux's `comm` is: two
        // programs that differ only past the fifteenth byte ARE one slot, and
        // two that differ inside it are not.
        let fifteen = program_slot("0123456789abcde");
        assert_eq!(
            program_slot("0123456789abcde-and-more"),
            fifteen,
            "the name is not cut at fifteen bytes"
        );
        assert_ne!(
            program_slot("0123456789abcdX"),
            fifteen,
            "a difference inside the fifteen bytes was lost"
        );
        // A short name is not confused with a longer one that starts with it:
        // the key is zero-padded, not compared as a prefix.
        assert_ne!(program_slot("0123456789abcd"), fifteen);

        // Off, every program is slot 0: nothing is counted, so nothing needs
        // a name.
        configure("LOG=error:CACHESTAT=0:ROOT=/dev/vda");
        assert!(!enabled());
        assert_eq!(program_slot("prog-a"), 0);
        assert_eq!(program_slot("never-seen-before"), 0);
        configure("ROOT=/dev/vda:LOG=error");
        assert_eq!(program_slot("prog-a"), a, "the slot survived the switch");

        // And the table fills up: once it is full every further program is
        // the last slot, shared, rather than overwriting someone else's.
        let mut fitted = 0;
        let mut slot = 0;
        for i in 0..PROG_SLOTS {
            slot = program_slot(&alloc::format!("fill{}", i));
            if slot == (PROG_SLOTS - 1) as u16 {
                break;
            }
            fitted += 1;
        }
        assert_eq!(
            slot,
            (PROG_SLOTS - 1) as u16,
            "the table never filled: {} names in {} slots",
            fitted,
            PROG_SLOTS
        );
        assert_eq!(
            program_slot("one-more-after-the-end"),
            (PROG_SLOTS - 1) as u16,
            "a program past the table did not share the last slot"
        );
        // Slot 0 is "no program" and the last is "everyone else", so the
        // names that fit are the ones in between: `PROG_SLOTS - 2` of them,
        // five of which this test took before it started filling (`prog-a`,
        // `prog-b` and the three fifteen-byte keys).
        const TAKEN_ABOVE: usize = 5;
        assert_eq!(
            fitted + TAKEN_ABOVE,
            PROG_SLOTS - 2,
            "the table holds the wrong number of programs"
        );
        assert_eq!(program_slot("prog-a"), a, "a full table lost a known name");
    }

    #[test]
    fn ten_thousandths_print_as_percent() {
        let mut s = String::new();
        pct(&mut s, 905);
        pct(&mut s, u16::MAX);
        assert_eq!(s, " 90.5 -");
    }
}
