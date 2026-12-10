//! Card 4 of the user's own scheduler (`SCHED=eclipse`): a profile per
//! program, by executable name. It only measures: no scheduling decision
//! reads it. It is what a later card can learn from, and what tells which
//! programs the learned rules help or hurt.
//!
//! Per program: how many turns its threads had on a CPU (one poll of a
//! thread: from being run until it blocks or is preempted), the CPU time in
//! user and kernel mode, how long a turn lasts (mean and a running average
//! that follows the recent behaviour), how often a thread came back on a
//! different CPU than last time, and the wakes rule 1 kept on its CPU, sent
//! late or left to the fixed way as a control.
//!
//! Fixed table, lock free: a program claims a slot with one compare-exchange
//! on its name's hash the first time it is seen; the last slot takes every
//! program once the table is full. Off (`SCHED.learn=0`, or no
//! `SCHED=eclipse`): one relaxed load per thread turn.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering::Relaxed};

use lock::MAX_CORE_NUM;

/// Programs told apart; the last one is "every other program".
pub const PROG_SLOTS: usize = 64;
/// Bytes of the name kept for the report.
pub const PROG_NAME_LEN: usize = 16;
/// No program: a kernel task, or a CPU not running a user thread's poll.
pub const NO_PROG: u8 = u8::MAX;

static ON: AtomicBool = AtomicBool::new(false);

struct Slot {
    /// Hash of the name, 0 = free.
    tag: AtomicU64,
    name: [AtomicU64; PROG_NAME_LEN / 8],
    turns: AtomicU64,
    user_ns: AtomicU64,
    sys_ns: AtomicU64,
    /// Running average of one turn's CPU time, ns (a quarter of the way to
    /// each new sample).
    turn_avg: AtomicU64,
    moved: AtomicU64,
    kept: AtomicU64,
    late: AtomicU64,
    control: AtomicU64,
}

const fn slot() -> Slot {
    Slot {
        tag: AtomicU64::new(0),
        name: [const { AtomicU64::new(0) }; PROG_NAME_LEN / 8],
        turns: AtomicU64::new(0),
        user_ns: AtomicU64::new(0),
        sys_ns: AtomicU64::new(0),
        turn_avg: AtomicU64::new(0),
        moved: AtomicU64::new(0),
        kept: AtomicU64::new(0),
        late: AtomicU64::new(0),
        control: AtomicU64::new(0),
    }
}

static SLOTS: [Slot; PROG_SLOTS] = [const { slot() }; PROG_SLOTS];
/// The program whose thread this CPU is running, for the wakes it makes.
static CUR_PROG: [AtomicU8; MAX_CORE_NUM] = [const { AtomicU8::new(NO_PROG) }; MAX_CORE_NUM];
static CLAIMS: AtomicU32 = AtomicU32::new(0);

pub fn set_prog_profile(on: bool) {
    ON.store(on, Relaxed);
}

#[inline]
pub fn prog_profile_on() -> bool {
    ON.load(Relaxed)
}

/// FNV-1a, never 0.
pub fn name_hash(name: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in name {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h.max(1)
}

/// The slot of the program called `name`, claimed the first time.
pub fn prog_slot(name: &str) -> u8 {
    let bytes = name.as_bytes();
    let tag = name_hash(bytes);
    let last = PROG_SLOTS - 1;
    let start = (tag % last as u64) as usize;
    for i in 0..last {
        let idx = (start + i) % last;
        let s = &SLOTS[idx];
        match s.tag.compare_exchange(0, tag, Relaxed, Relaxed) {
            Ok(_) => {
                let mut words = [0u64; PROG_NAME_LEN / 8];
                for (j, &b) in bytes.iter().take(PROG_NAME_LEN).enumerate() {
                    words[j / 8] |= (b as u64) << ((j % 8) * 8);
                }
                for (w, v) in s.name.iter().zip(words) {
                    w.store(v, Relaxed);
                }
                CLAIMS.fetch_add(1, Relaxed);
                return idx as u8;
            }
            Err(t) if t == tag => return idx as u8,
            Err(_) => {}
        }
    }
    last as u8
}

/// Next running average: a quarter of the way to `sample`.
pub fn stretch_avg_next(avg: u64, sample: u64) -> u64 {
    if avg == 0 {
        sample
    } else if sample >= avg {
        avg + (sample - avg) / 4
    } else {
        avg - (avg - sample) / 4
    }
}

/// A thread of program `slot` starts a turn on `cpu`: the wakes made until
/// the turn ends are its.
#[inline]
pub fn prog_enter(cpu: usize, slot: u8) {
    if let Some(c) = CUR_PROG.get(cpu) {
        c.store(slot, Relaxed);
    }
}

/// The turn of a thread of program `slot` on `cpu` ended, after `user_ns`
/// in user mode and `sys_ns` in the kernel; `moved`: the thread's turn
/// before ran on another CPU.
pub fn prog_turn_end(cpu: usize, slot: u8, user_ns: u64, sys_ns: u64, moved: bool) {
    if let Some(c) = CUR_PROG.get(cpu) {
        c.store(NO_PROG, Relaxed);
    }
    let Some(s) = SLOTS.get(slot as usize) else {
        return;
    };
    s.turns.fetch_add(1, Relaxed);
    s.user_ns.fetch_add(user_ns, Relaxed);
    s.sys_ns.fetch_add(sys_ns, Relaxed);
    let ns = user_ns + sys_ns;
    s.turn_avg
        .store(stretch_avg_next(s.turn_avg.load(Relaxed), ns), Relaxed);
    if moved {
        s.moved.fetch_add(1, Relaxed);
    }
}

/// What rule 1 did with a wake made on `cpu`: 0 kept, 1 sent late, 2 control.
pub(crate) fn note_rule1(cpu: usize, what: u8) {
    if !prog_profile_on() {
        return;
    }
    let Some(p) = CUR_PROG.get(cpu) else { return };
    let Some(s) = SLOTS.get(p.load(Relaxed) as usize) else {
        return;
    };
    match what {
        0 => s.kept.fetch_add(1, Relaxed),
        1 => s.late.fetch_add(1, Relaxed),
        _ => s.control.fetch_add(1, Relaxed),
    };
}

/// One program's row.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProgRow {
    pub name: [u8; PROG_NAME_LEN],
    pub other: bool,
    pub turns: u64,
    pub user_ns: u64,
    pub sys_ns: u64,
    pub turn_avg_ns: u64,
    pub moved: u64,
    pub kept: u64,
    pub late: u64,
    pub control: u64,
}

/// Every program seen, busiest first; `None` when off.
pub fn prog_rows() -> Option<alloc::vec::Vec<ProgRow>> {
    if !prog_profile_on() {
        return None;
    }
    let mut out = alloc::vec::Vec::new();
    for (i, s) in SLOTS.iter().enumerate() {
        let other = i == PROG_SLOTS - 1;
        if !other && s.tag.load(Relaxed) == 0 {
            continue;
        }
        let turns = s.turns.load(Relaxed);
        if turns == 0 {
            continue;
        }
        let mut name = [0u8; PROG_NAME_LEN];
        for (j, w) in s.name.iter().enumerate() {
            name[j * 8..j * 8 + 8].copy_from_slice(&w.load(Relaxed).to_le_bytes());
        }
        if out.try_reserve(1).is_err() {
            break;
        }
        out.push(ProgRow {
            name,
            other,
            turns,
            user_ns: s.user_ns.load(Relaxed),
            sys_ns: s.sys_ns.load(Relaxed),
            turn_avg_ns: s.turn_avg.load(Relaxed),
            moved: s.moved.load(Relaxed),
            kept: s.kept.load(Relaxed),
            late: s.late.load(Relaxed),
            control: s.control.load(Relaxed),
        });
    }
    out.sort_unstable_by(|a, b| (b.user_ns + b.sys_ns).cmp(&(a.user_ns + a.sys_ns)));
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_running_average_starts_at_the_first_sample_and_moves_a_quarter() {
        assert_eq!(stretch_avg_next(0, 800), 800);
        assert_eq!(stretch_avg_next(800, 1600), 1000);
        assert_eq!(stretch_avg_next(1000, 200), 800);
    }

    #[test]
    fn a_name_keeps_its_slot_and_two_names_get_two() {
        let a = prog_slot("prog-profile-test-a");
        let b = prog_slot("prog-profile-test-b");
        assert_ne!(a, b);
        assert_eq!(prog_slot("prog-profile-test-a"), a);
        assert!((a as usize) < PROG_SLOTS - 1);
    }

    /// The switch is one global: the tests that turn it take turns.
    fn on_off_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn a_turn_lands_in_its_program_row() {
        let _l = on_off_lock();
        set_prog_profile(true);
        let s = prog_slot("prog-profile-turns");
        // CPUs no other test of the crate stands on: the scheduler tests
        // make rule 1 wakes on the low ones.
        prog_enter(40, s);
        note_rule1(40, 0);
        prog_turn_end(40, s, 3_000, 1_000, true);
        // Out of the turn: nobody's wake.
        note_rule1(40, 1);
        prog_turn_end(41, s, 8_000, 0, false);
        let rows = prog_rows().unwrap();
        let r = rows
            .iter()
            .find(|r| r.name.starts_with(b"prog-profile-tur"))
            .expect("row");
        assert_eq!((r.turns, r.user_ns, r.sys_ns), (2, 11_000, 1_000));
        assert_eq!((r.moved, r.kept, r.late), (1, 1, 0));
        assert_eq!(r.turn_avg_ns, 5_000);
    }

    #[test]
    fn rule_1_outcomes_land_in_the_row_of_the_program_running_there() {
        let _l = on_off_lock();
        set_prog_profile(true);
        let s = prog_slot("prog-profile-rule1");
        prog_enter(42, s);
        note_rule1(42, 0);
        note_rule1(42, 1);
        note_rule1(42, 1);
        note_rule1(42, 2);
        prog_turn_end(42, s, 1_000, 0, false);
        // A CPU past the table, and a slot past it, are ignored.
        note_rule1(MAX_CORE_NUM, 0);
        prog_turn_end(MAX_CORE_NUM, NO_PROG, 1, 1, true);
        let rows = prog_rows().unwrap();
        let r = rows
            .iter()
            .find(|r| r.name.starts_with(b"prog-profile-rul"))
            .expect("row");
        assert_eq!((r.kept, r.late, r.control), (1, 2, 1));
        assert!(!r.other);
        set_prog_profile(false);
        // Off: nothing is counted and nothing is reported.
        prog_enter(42, s);
        note_rule1(42, 0);
        assert!(prog_rows().is_none());
        set_prog_profile(true);
        let r = prog_rows().unwrap();
        let r = r
            .iter()
            .find(|r| r.name.starts_with(b"prog-profile-rul"))
            .unwrap();
        assert_eq!(r.kept, 1, "a wake made with the profile off was counted");
    }
}
