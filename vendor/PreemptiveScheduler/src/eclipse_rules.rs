//! `SCHED=eclipse`: Eclipse's own rules for where tasks run and when a CPU
//! is woken, designed from what `/proc/perf/cpu` measured on real hardware
//! (an i9-10900X: 111 000 idle turns a second given to parked frames that
//! found nothing, 79 000 steal scans a second of which 1.6 % found a task).
//!
//! Every rule is off unless the boot asks for it, and each can be turned off
//! on its own, so an A/B on one image can say which helps:
//!
//! - **weak** (rule 3): a CPU with nothing to run whose parked frames keep
//!   coming back empty stops turning through them and halts, with a short
//!   timer to bring it back. See [`weak_plan`].
//! - **steal** (rule 4): an idle CPU whose steal scans keep finding nothing
//!   scans less often, and goes back to every pass the moment one succeeds.
//!   See [`steal_due`].
//!
//! - **wake** (rule 1): a task that wakes another on a halted CPU and then
//!   blocks within a few microseconds -- a client calling a server -- has
//!   the woken task run on its own CPU, without the wake interrupt and the
//!   halted CPU's climb out of `hlt`. Each task's habit is learned (see
//!   [`sync_score_next`]); a wrong guess costs the interrupt being sent a
//!   few microseconds late, when the waker goes back to user mode or its
//!   poll ends.
//!
//! - **spread** (rule 2): a new task goes to the CPU whose physical core
//!   (it and its SMT sibling) has been busy least lately, among those with
//!   the fewest runnable tasks, instead of the lowest-numbered one. See
//!   [`core_busy`].
//!
//! Nothing here changes a clock, an idle state or a priority.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use lock::MAX_CORE_NUM;

static WEAK_ON: AtomicBool = AtomicBool::new(false);
static STEAL_ON: AtomicBool = AtomicBool::new(false);
static WAKE_ON: AtomicBool = AtomicBool::new(false);
static IDLE_ON: AtomicBool = AtomicBool::new(false);
static SPREAD_ON: AtomicBool = AtomicBool::new(false);

/// Turn the rules on or off. Called once at boot from the command line.
pub fn set_eclipse_rules(wake: bool, spread: bool, weak: bool, steal: bool) {
    WAKE_ON.store(wake, Ordering::Relaxed);
    SPREAD_ON.store(spread, Ordering::Relaxed);
    WEAK_ON.store(weak, Ordering::Relaxed);
    STEAL_ON.store(steal, Ordering::Relaxed);
}

/// `SCHED=eclipse` idle rule: an idle CPU halts at once, without the poll.
pub fn set_idle_rule(on: bool) {
    IDLE_ON.store(on, Ordering::Relaxed);
}

#[inline]
pub fn idle_rule_on() -> bool {
    IDLE_ON.load(Ordering::Relaxed)
}

/// `(wake, spread, weak, steal)`: which rules this boot runs.
pub fn eclipse_rules() -> (bool, bool, bool, bool) {
    (
        WAKE_ON.load(Ordering::Relaxed),
        SPREAD_ON.load(Ordering::Relaxed),
        WEAK_ON.load(Ordering::Relaxed),
        STEAL_ON.load(Ordering::Relaxed),
    )
}

#[inline]
pub(crate) fn spread_rule_on() -> bool {
    SPREAD_ON.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn wake_rule_on() -> bool {
    WAKE_ON.load(Ordering::Relaxed)
}

/// Rule 1's habits are learned when rule 1 uses them, and when rule 2 does.
#[inline]
pub(crate) fn learn_on() -> bool {
    WAKE_ON.load(Ordering::Relaxed) || SPREAD_ON.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn weak_rule_on() -> bool {
    WEAK_ON.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn steal_rule_on() -> bool {
    STEAL_ON.load(Ordering::Relaxed)
}

// ── rule 3: idle turns to parked frames ─────────────────────────────────────

/// Empty turns in a row that are still given at once: a lock held across a
/// short wait is let go within a few turns, and a halt would only add the
/// wake-up to the wait.
pub const WEAK_FREE_TURNS: u32 = 8;
/// The first halt's timer. The LAPIC is not armed nearer than 200 us anyway.
pub const WEAK_HALT_MIN_NS: u64 = 200_000;
/// The longest a CPU halts before looking again, however long the streak.
pub const WEAK_HALT_MAX_NS: u64 = 1_000_000;
/// A turn that kept the CPU this long did work: a frame that was preempted
/// computing, not one that looked and parked again.
pub const WEAK_BUSY_TURN_NS: u64 = 20_000;

/// What an idle CPU with only "go on" frames parked should do now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WeakPlan {
    /// Give the turn now.
    Turn,
    /// Halt, with a timer this many ns away; the frames get their turn when
    /// the halt ends, whatever ends it.
    HaltFor(u64),
}

/// The plan after `empty` turns in a row that found nothing to do.
pub fn weak_plan(empty: u32) -> WeakPlan {
    if empty < WEAK_FREE_TURNS {
        return WeakPlan::Turn;
    }
    let doublings = (empty - WEAK_FREE_TURNS).min(16);
    WeakPlan::HaltFor((WEAK_HALT_MIN_NS << doublings).min(WEAK_HALT_MAX_NS))
}

/// Whether a turn found something: it ran long enough to be work, a frame
/// finished its poll, or it left a task ready to run.
pub fn weak_turn_productive(
    took_ns: Option<u64>,
    parked_before: usize,
    parked_after: usize,
    ready_after: bool,
) -> bool {
    ready_after || parked_after < parked_before || took_ns.is_some_and(|ns| ns >= WEAK_BUSY_TURN_NS)
}

static WEAK_EMPTY: [AtomicU32; MAX_CORE_NUM] = [const { AtomicU32::new(0) }; MAX_CORE_NUM];
static WEAK_DEFERRED: AtomicU64 = AtomicU64::new(0);
static WEAK_EMPTY_TOTAL: AtomicU64 = AtomicU64::new(0);

pub(crate) fn weak_empty_streak(cpu: usize) -> u32 {
    WEAK_EMPTY.get(cpu).map_or(0, |c| c.load(Ordering::Relaxed))
}

pub(crate) fn note_weak_turn(cpu: usize, productive: bool) {
    let Some(c) = WEAK_EMPTY.get(cpu) else { return };
    if productive {
        c.store(0, Ordering::Relaxed);
    } else {
        c.store(
            c.load(Ordering::Relaxed).saturating_add(1),
            Ordering::Relaxed,
        );
        WEAK_EMPTY_TOTAL.fetch_add(1, Ordering::Relaxed);
    }
}

/// A turn put off for a halt.
pub(crate) fn note_weak_deferred() {
    WEAK_DEFERRED.fetch_add(1, Ordering::Relaxed);
}

/// A kick or a halt's end: the next turn is owed, start counting again.
pub(crate) fn reset_weak_streak(cpu: usize) {
    if let Some(c) = WEAK_EMPTY.get(cpu) {
        c.store(0, Ordering::Relaxed);
    }
}

// ── card 7: the turn a halt owes, learned ───────────────────────────────────
//
// Whatever ends a halt, the frames parked on that CPU get one turn before
// the next halt, so a wait's deadline is looked at. In QEMU the learned
// rules halt 13 % more often than before, and weak-executor turns rose 20 %
// with them: most of those owed turns found the frames still waiting. Each
// CPU learns whether its owed turns do work (a frame finished its wait, or
// the turn ran 20 us or more): one that did sets the score to the top, one
// that did not takes a quarter off. Below `OWED_TURN_SCORE` the owed turn is
// skipped -- never for longer than `WEAK_HALT_MAX_NS` since the last turn
// given here, with a one-shot timer armed for when it falls due, so a
// deadline is still looked at within about 1 ms -- and one in
// `OWED_CONTROL_EVERY` is given anyway as a control.

/// Score from which a halt's owed turn is given.
pub const OWED_TURN_SCORE: u8 = 96;
/// One skippable owed turn in this many is given anyway, as a control.
pub const OWED_CONTROL_EVERY: u32 = 16;

static OWED_SCORE: [AtomicU8; MAX_CORE_NUM] = [const { AtomicU8::new(u8::MAX) }; MAX_CORE_NUM];
static OWED_TICK: [AtomicU32; MAX_CORE_NUM] = [const { AtomicU32::new(0) }; MAX_CORE_NUM];
static LAST_WEAK_TURN: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];
static OWED_GIVEN: AtomicU64 = AtomicU64::new(0);
static OWED_SKIPPED: AtomicU64 = AtomicU64::new(0);
static OWED_CONTROL: AtomicU64 = AtomicU64::new(0);

/// Whether a turn that ends a halt pays: a frame finished its wait, or the
/// turn ran long enough to be work.
pub fn owed_turn_useful(took_ns: Option<u64>, parked_before: usize, parked_after: usize) -> bool {
    parked_after < parked_before || took_ns.is_some_and(|ns| ns >= WEAK_BUSY_TURN_NS)
}

static OWED_ON: AtomicBool = AtomicBool::new(false);

/// Card 7 on or off (`SCHED.owed=1`; NOT in the `SCHED=eclipse` set: in
/// QEMU it left the served AHCI driver unanswered for 20 s at a time, killed
/// and restarted over and over, in 3 boots of 10).
pub fn set_owed_rule(on: bool) {
    OWED_ON.store(on, Ordering::Relaxed);
}

/// True: skip the turn the halt that just ended on `cpu` owes its frames.
pub(crate) fn owed_turn_skip(cpu: usize, now: Option<u64>) -> bool {
    if !weak_rule_on() || !OWED_ON.load(Ordering::Relaxed) || cpu >= MAX_CORE_NUM {
        return false;
    }
    let Some(now) = now else { return false };
    if now.saturating_sub(LAST_WEAK_TURN[cpu].load(Ordering::Relaxed)) >= WEAK_HALT_MAX_NS {
        return false;
    }
    if OWED_SCORE[cpu].load(Ordering::Relaxed) >= OWED_TURN_SCORE {
        return false;
    }
    if OWED_TICK[cpu].fetch_add(1, Ordering::Relaxed) % OWED_CONTROL_EVERY == 0 {
        OWED_CONTROL.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    // The next halt must end by the time the turn falls due, whatever the
    // tick does in between (an idle tick is stretched): without this timer
    // a frame waiting for its deadline slept as long as the CPU did (QEMU:
    // a 2 m 21 s sim run, a boot that never finished).
    let due = WEAK_HALT_MAX_NS - now.saturating_sub(LAST_WEAK_TURN[cpu].load(Ordering::Relaxed));
    if !wake_after(due.max(WEAK_HALT_MIN_NS)) {
        return false;
    }
    OWED_SKIPPED.fetch_add(1, Ordering::Relaxed);
    true
}

/// A weak turn was given on `cpu` at `now`; `owed_useful` is what an owed
/// turn taught (`None`: the turn was not an owed one).
pub(crate) fn note_weak_turn_given(cpu: usize, now: Option<u64>, owed_useful: Option<bool>) {
    if cpu >= MAX_CORE_NUM {
        return;
    }
    if let Some(now) = now {
        LAST_WEAK_TURN[cpu].store(now, Ordering::Relaxed);
    }
    if let Some(useful) = owed_useful {
        OWED_GIVEN.fetch_add(1, Ordering::Relaxed);
        let s = &OWED_SCORE[cpu];
        s.store(
            idle_score_next(s.load(Ordering::Relaxed), useful),
            Ordering::Relaxed,
        );
    }
}

/// `(owed turns given, skipped by what was learned, given as a control)`.
pub fn owed_turn_stats() -> (u64, u64, u64) {
    (
        OWED_GIVEN.load(Ordering::Relaxed),
        OWED_SKIPPED.load(Ordering::Relaxed),
        OWED_CONTROL.load(Ordering::Relaxed),
    )
}

static WAKE_AFTER_HOOK: AtomicUsize = AtomicUsize::new(0);

/// How the HAL brings this CPU out of a halt `ns` from now (a one-shot timer
/// on this CPU). Without it rule 3 never halts early: it gives every turn.
pub fn set_wake_after_hook(f: fn(u64)) {
    WAKE_AFTER_HOOK.store(f as usize, Ordering::Release);
}

/// Arm the wake, or say there is none to arm.
pub(crate) fn wake_after(ns: u64) -> bool {
    let Some(f) = lock::fn_slot::live_fn(WAKE_AFTER_HOOK.load(Ordering::Acquire)) else {
        return false;
    };
    // SAFETY: the word came from `set_wake_after_hook`, which only takes a
    // `fn(u64)`, and `live_fn` judged it to be inside the kernel text.
    let f: fn(u64) = unsafe { core::mem::transmute(f) };
    f(ns);
    true
}

// ── rule 4: steal scans with a budget ───────────────────────────────────────

/// Passes an idle CPU lets go by after this many failed scans in a row:
/// `1 << min(fails / STEAL_FAILS_PER_STEP, STEAL_MAX_SHIFT)` - 1.
pub const STEAL_FAILS_PER_STEP: u32 = 4;
pub const STEAL_MAX_SHIFT: u32 = 5;

static STEAL_FAILS: [AtomicU32; MAX_CORE_NUM] = [const { AtomicU32::new(0) }; MAX_CORE_NUM];
static STEAL_SKIP: [AtomicU32; MAX_CORE_NUM] = [const { AtomicU32::new(0) }; MAX_CORE_NUM];
static STEAL_SKIPPED: AtomicU64 = AtomicU64::new(0);

/// How many passes to let go by after `fails` failed scans in a row.
pub fn steal_gap(fails: u32) -> u32 {
    (1u32 << (fails / STEAL_FAILS_PER_STEP).min(STEAL_MAX_SHIFT)) - 1
}

/// Whether this idle pass scans. Always yes with the rule off.
pub(crate) fn steal_due(cpu: usize) -> bool {
    if !steal_rule_on() || cpu >= MAX_CORE_NUM {
        return true;
    }
    let skip = STEAL_SKIP[cpu].load(Ordering::Relaxed);
    if skip == 0 {
        return true;
    }
    STEAL_SKIP[cpu].store(skip - 1, Ordering::Relaxed);
    STEAL_SKIPPED.fetch_add(1, Ordering::Relaxed);
    false
}

/// What the scan this pass made found.
pub(crate) fn note_steal(cpu: usize, found: bool) {
    if !steal_rule_on() || cpu >= MAX_CORE_NUM {
        return;
    }
    if found {
        STEAL_FAILS[cpu].store(0, Ordering::Relaxed);
        STEAL_SKIP[cpu].store(0, Ordering::Relaxed);
    } else {
        let f = STEAL_FAILS[cpu].load(Ordering::Relaxed).saturating_add(1);
        STEAL_FAILS[cpu].store(f, Ordering::Relaxed);
        STEAL_SKIP[cpu].store(steal_gap(f), Ordering::Relaxed);
    }
}

/// Work arrived for this CPU by another road (a wake, a kick): scan on the
/// next pass again.
pub(crate) fn reset_steal_budget(cpu: usize) {
    if cpu < MAX_CORE_NUM {
        STEAL_FAILS[cpu].store(0, Ordering::Relaxed);
        STEAL_SKIP[cpu].store(0, Ordering::Relaxed);
    }
}

// ── rule 2: spread by physical core ─────────────────────────────────────────

/// A CPU's busy share is folded into its average once this much time has
/// passed since the last fold.
pub const BUSY_PERIOD_NS: u64 = 10_000_000;
/// A CPU that has not halted for this long is counted fully busy, whatever
/// its last average said: it has been running all along.
pub const BUSY_STALE_NS: u64 = 3 * BUSY_PERIOD_NS;

static BUSY_AVG: [AtomicU32; MAX_CORE_NUM] = [const { AtomicU32::new(0) }; MAX_CORE_NUM];
static BUSY_SINCE: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];
static BUSY_IDLE_ACC: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];

/// The average after one period: a quarter of the way to `busy_pm`.
pub fn busy_avg_next(avg: u32, busy_pm: u32) -> u32 {
    (avg * 3 + busy_pm.min(1000) + 2) / 4
}

/// The busy share of a period of `elapsed` ns that held `idle` ns of halt.
pub fn busy_permille_of(elapsed: u64, idle: u64) -> u32 {
    if elapsed == 0 {
        return 0;
    }
    1000 - (idle.min(elapsed) as u128 * 1000 / elapsed as u128) as u32
}

/// A halt of `cpu` from `start` to `end` (ns): account it, and fold the
/// period into the average when it is long enough.
pub(crate) fn note_halt(cpu: usize, start: u64, end: u64) {
    if !spread_rule_on() || cpu >= MAX_CORE_NUM {
        return;
    }
    let idle = BUSY_IDLE_ACC[cpu].load(Ordering::Relaxed) + end.saturating_sub(start);
    let since = BUSY_SINCE[cpu].load(Ordering::Relaxed);
    if since == 0 {
        BUSY_SINCE[cpu].store(end, Ordering::Relaxed);
        return;
    }
    let elapsed = end.saturating_sub(since);
    if elapsed < BUSY_PERIOD_NS {
        BUSY_IDLE_ACC[cpu].store(idle, Ordering::Relaxed);
        return;
    }
    let avg = busy_avg_next(
        BUSY_AVG[cpu].load(Ordering::Relaxed),
        busy_permille_of(elapsed, idle),
    );
    BUSY_AVG[cpu].store(avg, Ordering::Relaxed);
    BUSY_IDLE_ACC[cpu].store(0, Ordering::Relaxed);
    BUSY_SINCE[cpu].store(end, Ordering::Relaxed);
}

/// How busy `cpu` has been lately, in thousandths.
fn cpu_busy(cpu: usize, now: Option<u64>, sleeping: bool) -> u32 {
    let since = BUSY_SINCE[cpu].load(Ordering::Relaxed);
    if !sleeping && since != 0 && now.is_some_and(|n| n.saturating_sub(since) > BUSY_STALE_NS) {
        return 1000;
    }
    BUSY_AVG[cpu].load(Ordering::Relaxed)
}

/// How busy the physical core of `cpu` (it and its `siblings`) has been
/// lately: the sum of their shares, 0..=2000 on a two-thread core. Zero
/// with the rule off, so it never breaks a tie then.
pub(crate) fn core_busy(cpu: usize, siblings: u64, sleeping_mask: u64) -> u32 {
    if !spread_rule_on() || cpu >= MAX_CORE_NUM {
        return 0;
    }
    let now = crate::runtime::now_ns_pub();
    let mut total = cpu_busy(cpu, now, sleeping_mask >> cpu & 1 != 0);
    for s in 0..MAX_CORE_NUM.min(64) {
        if s != cpu && siblings >> s & 1 != 0 {
            total += cpu_busy(s, now, sleeping_mask >> s & 1 != 0);
        }
    }
    total
}

// ── idle rule, learned: spin the idle window, or halt at once? ─────────────
//
// Card 3 chose "halt at once until the kick"; in QEMU that alone made a
// futex wake round trip 2-3x slower and woke CPUs 25-45 % more often: every
// ping-pong wake paid a halt wake that the idle poll used to catch. Card 5
// ("que lo decida lo aprendido"): each CPU learns whether its idle polls pay.
// A poll that caught a wake, or a halt that ended inside the window (a poll
// would have caught it), counts for polling; a poll that ran out, or a halt
// longer than the window, for halting at once. Polls go ahead while the
// score says they mostly pay; one idle pass in `IDLE_CONTROL_EVERY` polls
// whatever the score says, as a control that keeps it honest. On the user's
// i9 9 spins in 10 ended in a halt anyway (445 s spun for nothing in 36
// minutes), so there it should learn to halt at once.

/// One idle pass in this many spins the window anyway, as a control.
pub const IDLE_CONTROL_EVERY: u32 = 16;
/// Score from which the idle poll is spun: a poll pays at least about a
/// third of the time.
pub const IDLE_POLL_SCORE: u8 = 96;

static IDLE_SCORE: [AtomicU8; MAX_CORE_NUM] = [const { AtomicU8::new(128) }; MAX_CORE_NUM];
static IDLE_TICK: [AtomicU32; MAX_CORE_NUM] = [const { AtomicU32::new(0) }; MAX_CORE_NUM];
static IDLE_SKIPPED: AtomicU64 = AtomicU64::new(0);
static IDLE_POLLED: AtomicU64 = AtomicU64::new(0);
static IDLE_CONTROL: AtomicU64 = AtomicU64::new(0);

/// The score after one idle pass. Quick wakes come in bursts (a ping-pong
/// pair, a request and its reply), and among the long idle passes of a
/// mostly idle CPU an average drowns them (in QEMU a score moving an eighth
/// either way polled 1 pass in 10, and CPUs still woke 25 % more often than
/// with the poll): a pass a poll caught, or would have, sets the score to
/// 255, and each pass it did not takes a quarter off. After a quick wake the
/// CPU polls its next three idle passes, then halts at once until the next.
pub fn idle_score_next(score: u8, poll_pays: bool) -> u8 {
    if poll_pays {
        u8::MAX
    } else {
        score - score / 4
    }
}

/// Whether this CPU spins its idle window now: always with the rule off;
/// with it on, when the CPU learned that its polls pay, or as a control.
#[inline]
pub(crate) fn idle_poll_now(cpu: usize) -> bool {
    if !idle_rule_on() || cpu >= MAX_CORE_NUM {
        return true;
    }
    if IDLE_TICK[cpu].fetch_add(1, Ordering::Relaxed) % IDLE_CONTROL_EVERY == 0 {
        IDLE_CONTROL.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    if IDLE_SCORE[cpu].load(Ordering::Relaxed) >= IDLE_POLL_SCORE {
        IDLE_POLLED.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    IDLE_SKIPPED.fetch_add(1, Ordering::Relaxed);
    false
}

/// What one idle pass of `cpu` taught: a poll caught a wake, or a halt
/// ended inside the poll window (`true`), or neither.
#[inline]
pub(crate) fn note_idle_outcome(cpu: usize, poll_pays: bool) {
    if !idle_rule_on() || cpu >= MAX_CORE_NUM {
        return;
    }
    let s = &IDLE_SCORE[cpu];
    s.store(
        idle_score_next(s.load(Ordering::Relaxed), poll_pays),
        Ordering::Relaxed,
    );
}

/// `(idle passes that halted at once, that polled by what was learned, that
/// polled as a control)`.
pub fn idle_stats() -> (u64, u64, u64) {
    (
        IDLE_SKIPPED.load(Ordering::Relaxed),
        IDLE_POLLED.load(Ordering::Relaxed),
        IDLE_CONTROL.load(Ordering::Relaxed),
    )
}

// ── rule 2, learned: spread a new task, or leave it by its spawner? ────────
//
// A task that wakes a task on another CPU and blocks right after (rule 1's
// habit score) hands its work over: what it spawns is its partner, and
// spreading the two over cores turns every hand-over into a cross-core
// wake (in QEMU the fixed spread made a pipe round trip under load 2.7-4x
// slower). Such a spawner's children are placed as before; any other's go
// to the least busy physical core. The decision feeds back on itself: a
// pair split by the spread gives its spawner cross-CPU wakes it blocks
// right after, raising the score, so its next children stay. One spawn in
// `SPREAD_CONTROL_EVERY` is placed the fixed way as a control.

/// One spawn in this many is placed as before, as a control.
pub const SPREAD_CONTROL_EVERY: u32 = 16;
static SPREAD_TICK: [AtomicU32; MAX_CORE_NUM] = [const { AtomicU32::new(0) }; MAX_CORE_NUM];
static SPREAD_SPREAD: AtomicU64 = AtomicU64::new(0);
static SPREAD_TOGETHER: AtomicU64 = AtomicU64::new(0);
static SPREAD_CONTROL: AtomicU64 = AtomicU64::new(0);

/// Whether the task being spawned on this CPU now goes to the least busy
/// physical core (true) or is placed as before (false).
pub(crate) fn spread_this_spawn() -> bool {
    if !spread_rule_on() {
        return false;
    }
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM {
        return false;
    }
    if SPREAD_TICK[cpu].fetch_add(1, Ordering::Relaxed) % SPREAD_CONTROL_EVERY == 0 {
        SPREAD_CONTROL.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    let spawner = CUR_TASK[cpu].load(Ordering::Relaxed);
    if spawner != 0 && sync_score(cpu, spawner - 1) >= SYNC_SCORE_KEEP {
        SPREAD_TOGETHER.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    SPREAD_SPREAD.fetch_add(1, Ordering::Relaxed);
    true
}

/// `(spawns spread, spawns left by a hand-over spawner, control spawns)`.
pub fn spread_stats() -> (u64, u64, u64) {
    (
        SPREAD_SPREAD.load(Ordering::Relaxed),
        SPREAD_TOGETHER.load(Ordering::Relaxed),
        SPREAD_CONTROL.load(Ordering::Relaxed),
    )
}

// ── rule 2, part two: join a pair after the fact ────────────────────────────
//
// Card 6 ("juntarlas después, por lo aprendido"): at spawn nothing says yet
// who a task will work with, so in QEMU the spawn-time check never kept a
// child by its spawner (0 in every boot) and a pipe round trip under load
// was 3-4x slower with the spread. After the fact it shows: a task that this
// CPU keeps taking as a sync wake (its partner here wakes it and blocks) is
// that partner's pair. After `JOIN_AFTER` such takes in a row it moves to
// this CPU's queue for good (`runtime::adopt_partner`), and the pair's
// wakes are same-CPU hand-offs from then on. One due move in
// `JOIN_CONTROL_EVERY` is left where it is, as a control.

/// Sync takes in a row of one task on one CPU that make it move there.
pub const JOIN_AFTER: u8 = 4;
/// One due move in this many is not made, as a control.
pub const JOIN_CONTROL_EVERY: u32 = 16;

static JOIN_SLOT: [[AtomicU64; SYNC_SLOTS]; MAX_CORE_NUM] =
    [const { [const { AtomicU64::new(0) }; SYNC_SLOTS] }; MAX_CORE_NUM];
static JOIN_TICK: [AtomicU32; MAX_CORE_NUM] = [const { AtomicU32::new(0) }; MAX_CORE_NUM];
static JOIN_DUE: AtomicU64 = AtomicU64::new(0);
static JOIN_CONTROL: AtomicU64 = AtomicU64::new(0);

/// The count after one poll of a task on this CPU: one more sync take in a
/// row, or back to zero.
pub fn join_count_next(count: u8, sync_took: bool) -> u8 {
    if sync_took {
        count.saturating_add(1)
    } else {
        0
    }
}

/// `task`, owned by another CPU, was just polled on `cpu`, taken as a sync
/// wake or not. True: move it to `cpu` now.
pub(crate) fn join_partner_due(cpu: usize, task: u64, sync_took: bool) -> bool {
    if !spread_rule_on() || cpu >= MAX_CORE_NUM {
        return false;
    }
    let slot = &JOIN_SLOT[cpu][(task as usize) % SYNC_SLOTS];
    let v = slot.load(Ordering::Relaxed);
    let count = if v >> 8 == task { v as u8 } else { 0 };
    let next = join_count_next(count, sync_took);
    if next < JOIN_AFTER {
        if next != 0 || v >> 8 == task {
            slot.store(task << 8 | next as u64, Ordering::Relaxed);
        }
        return false;
    }
    slot.store(task << 8, Ordering::Relaxed);
    if JOIN_TICK[cpu].fetch_add(1, Ordering::Relaxed) % JOIN_CONTROL_EVERY == 0 {
        JOIN_CONTROL.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    JOIN_DUE.fetch_add(1, Ordering::Relaxed);
    true
}

/// `(moves due, due moves left as a control)`.
pub fn join_stats() -> (u64, u64) {
    (
        JOIN_DUE.load(Ordering::Relaxed),
        JOIN_CONTROL.load(Ordering::Relaxed),
    )
}

// ── rule 1: a wake that stays with a waker about to block ───────────────────

/// A waker counts as "about to block" when its poll ends blocked within this
/// long of its first wake of a task on another CPU.
pub const SYNC_WINDOW_NS: u64 = 50_000;
/// Score (0..=255) from which a task's wakes are kept on its CPU.
pub const SYNC_SCORE_KEEP: u8 = 192;
/// Learned habits per CPU, direct-mapped by task id: tag[63:8] | score[7:0].
const SYNC_SLOTS: usize = 64;

static SYNC_TABLE: [[AtomicU64; SYNC_SLOTS]; MAX_CORE_NUM] =
    [const { [const { AtomicU64::new(0) }; SYNC_SLOTS] }; MAX_CORE_NUM];
/// The task polled on each CPU now, plus one (0: none).
static CUR_TASK: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];
/// When this poll first woke a task on another CPU (0: it has not).
static WOKE_AT: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];
/// A halted CPU this poll's wake did not interrupt, plus one (0: none).
static DEFERRED: [AtomicUsize; MAX_CORE_NUM] = [const { AtomicUsize::new(0) }; MAX_CORE_NUM];
/// A timer is set for the hold of this CPU's kept wake through user mode.
static HOLD_ARMED: [AtomicBool; MAX_CORE_NUM] = [const { AtomicBool::new(false) }; MAX_CORE_NUM];
static SYNC_KEPT: AtomicU64 = AtomicU64::new(0);
static SYNC_LATE: AtomicU64 = AtomicU64::new(0);
static SYNC_CONTROL: AtomicU64 = AtomicU64::new(0);
static SYNC_DROPPED: AtomicU64 = AtomicU64::new(0);

// ── rule 1, learned: is keeping the wake worth it for this waker? ──────────
//
// Keeping a wake saves the halted CPU an interrupt and a nap, and runs the
// woken task where its data is warm; it costs the woken task the wait until
// its waker blocks. What the learning compares, per waker, is that wait
// against what the interrupt would have cost it: the measured cost of
// waking a halted CPU on this machine (`runtime::halt_wake_cost_ns`).
//
// Self-check: one candidate in `SYNC_CONTROL_EVERY` is woken the fixed way
// (control group), so a waker is never locked into what it learned; and a
// waker whose kept wakes wait longer than `keep_limit_ns` has its habit
// dropped (score back to 0, relearned from scratch).

/// One keep candidate in this many is a control: woken the fixed way.
pub const SYNC_CONTROL_EVERY: u32 = 16;
/// What a kept wake may cost over the interrupt, for the nap it saves.
pub const SYNC_KEEP_SLACK_NS: u64 = 2_000;
/// The interrupt's cost before this machine has measured it.
pub const SYNC_DEFAULT_WAKE_COST_NS: u64 = 5_000;

/// Learned wait of this waker's kept wakes (EWMA, ns; 0 = none yet).
static KEPT_DELAY: [[AtomicU32; SYNC_SLOTS]; MAX_CORE_NUM] =
    [const { [const { AtomicU32::new(0) }; SYNC_SLOTS] }; MAX_CORE_NUM];
/// The waker whose wake this CPU keeps now, plus one, and when it kept it.
static KEPT_TASK: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];
static KEPT_AT: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];
static CONTROL_TICK: [AtomicU32; MAX_CORE_NUM] = [const { AtomicU32::new(0) }; MAX_CORE_NUM];

/// What a kept wake may make its task wait, given what an interrupt to a
/// halted CPU costs here (`wake_cost_ns`, 0 = not measured yet).
pub fn keep_limit_ns(wake_cost_ns: u64) -> u64 {
    let cost = if wake_cost_ns == 0 {
        SYNC_DEFAULT_WAKE_COST_NS
    } else {
        wake_cost_ns
    };
    2 * cost + SYNC_KEEP_SLACK_NS
}

/// The next learned wait: a quarter of the way to the new sample.
pub fn kept_delay_next(avg: u32, sample_ns: u64) -> u32 {
    let sample = sample_ns.min(u32::MAX as u64) as u32;
    if avg == 0 {
        sample.max(1)
    } else {
        ((avg as u64 * 3 + sample as u64 + 2) / 4).max(1) as u32
    }
}

/// The kept wake of this CPU ended: `taken` on this CPU right after its
/// waker blocked, or sent late as an interrupt. Teaches the waker's slot.
pub(crate) fn note_kept_outcome(taken: bool) {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM {
        return;
    }
    let task = KEPT_TASK[cpu].swap(0, Ordering::Relaxed);
    if task == 0 {
        return;
    }
    let task = task - 1;
    let at = KEPT_AT[cpu].load(Ordering::Relaxed);
    let Some(now) = crate::runtime::now_ns_pub() else {
        return;
    };
    let mut waited = now.saturating_sub(at);
    if !taken {
        waited += wake_cost_or_default();
    }
    let slot = &KEPT_DELAY[cpu][(task as usize) % SYNC_SLOTS];
    slot.store(
        kept_delay_next(slot.load(Ordering::Relaxed), waited),
        Ordering::Relaxed,
    );
}

fn wake_cost_or_default() -> u64 {
    match crate::runtime::halt_wake_cost_ns() {
        0 => SYNC_DEFAULT_WAKE_COST_NS,
        c => c,
    }
}

/// The next score after one wake. Slow to trust, quick to doubt: a wake
/// that blocked in time moves the score an eighth of the way to 255; one
/// that did not halves it, so a single miss puts the wakes back on the
/// interrupt (a miss costs a late wake, a hit only saves one).
pub fn sync_score_next(score: u8, blocked_in_time: bool) -> u8 {
    if blocked_in_time {
        ((score as u32 * 7 + 255 + 4) / 8) as u8
    } else {
        score / 2
    }
}

fn sync_slot(cpu: usize, task: u64) -> &'static AtomicU64 {
    &SYNC_TABLE[cpu][(task as usize) % SYNC_SLOTS]
}

fn sync_score(cpu: usize, task: u64) -> u8 {
    let v = sync_slot(cpu, task).load(Ordering::Relaxed);
    if v >> 8 == task {
        v as u8
    } else {
        0
    }
}

/// A poll of `task` is starting on `cpu`.
#[inline]
pub(crate) fn poll_begin(cpu: usize, task: u64) {
    if !learn_on() || cpu >= MAX_CORE_NUM {
        return;
    }
    // A kept wake no poll end took (a frame that parked half way and was
    // resumed elsewhere): never let it outlive the poll that kept it.
    if DEFERRED[cpu].load(Ordering::Relaxed) != 0 {
        send_deferred_wake();
    }
    HOLD_ARMED[cpu].store(false, Ordering::Relaxed);
    CUR_TASK[cpu].store(task + 1, Ordering::Relaxed);
    WOKE_AT[cpu].store(0, Ordering::Relaxed);
}

/// The poll on this CPU is waking a task owned by `owner`, another CPU.
/// True: do not interrupt `owner` now; the executor sends the wake when
/// this poll goes back to user mode or ends, unless it takes the task
/// itself.
pub(crate) fn keep_cross_wake(cpu: usize, owner: usize, owner_halted: bool) -> bool {
    if !learn_on() || cpu >= MAX_CORE_NUM || owner >= MAX_CORE_NUM {
        return false;
    }
    let cur = CUR_TASK[cpu].load(Ordering::Relaxed);
    if cur == 0 {
        return false; // not inside a poll: an interrupt's wake
    }
    if WOKE_AT[cpu].load(Ordering::Relaxed) == 0 {
        if let Some(now) = crate::runtime::now_ns_pub() {
            WOKE_AT[cpu].store(now.max(1), Ordering::Relaxed);
        }
    }
    if !wake_rule_on()
        || !owner_halted
        || !crate::sync_wake::sync_wake_enabled()
        || DEFERRED[cpu].load(Ordering::Relaxed) != 0
        || sync_score(cpu, cur - 1) < SYNC_SCORE_KEEP
    {
        return false;
    }
    let task = cur - 1;
    // Control group: this one goes the fixed way.
    if CONTROL_TICK[cpu].fetch_add(1, Ordering::Relaxed) % SYNC_CONTROL_EVERY == 0 {
        SYNC_CONTROL.fetch_add(1, Ordering::Relaxed);
        crate::prog_profile::note_rule1(cpu, 2);
        return false;
    }
    // Self-check: kept wakes that cost this waker's partner more than the
    // interrupt would have drop the habit; it is learned again from zero.
    let delay = &KEPT_DELAY[cpu][(task as usize) % SYNC_SLOTS];
    let learned = delay.load(Ordering::Relaxed);
    if learned != 0 && learned as u64 > keep_limit_ns(crate::runtime::halt_wake_cost_ns()) {
        sync_slot(cpu, task).store(task << 8, Ordering::Relaxed);
        delay.store(0, Ordering::Relaxed);
        SYNC_DROPPED.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    if let Some(now) = crate::runtime::now_ns_pub() {
        KEPT_AT[cpu].store(now, Ordering::Relaxed);
        KEPT_TASK[cpu].store(task + 1, Ordering::Relaxed);
    }
    DEFERRED[cpu].store(owner + 1, Ordering::Relaxed);
    SYNC_KEPT.fetch_add(1, Ordering::Relaxed);
    crate::prog_profile::note_rule1(cpu, 0);
    true
}

/// The poll on `cpu` ended, `blocked` or not: learn from it, and hand back
/// the CPU a kept wake still owes an interrupt to.
pub(crate) fn poll_end(cpu: usize, blocked: bool) -> Option<usize> {
    if !learn_on() || cpu >= MAX_CORE_NUM {
        return None;
    }
    let cur = CUR_TASK[cpu].swap(0, Ordering::Relaxed);
    let woke = WOKE_AT[cpu].swap(0, Ordering::Relaxed);
    if cur != 0 && woke != 0 {
        let in_time = blocked
            && crate::runtime::now_ns_pub()
                .is_some_and(|now| now.saturating_sub(woke) < SYNC_WINDOW_NS);
        let task = cur - 1;
        let next = sync_score_next(sync_score(cpu, task), in_time);
        sync_slot(cpu, task).store(task << 8 | next as u64, Ordering::Relaxed);
    }
    HOLD_ARMED[cpu].store(false, Ordering::Relaxed);
    match DEFERRED[cpu].swap(0, Ordering::Relaxed) {
        0 => None,
        o => Some(o - 1),
    }
}

/// The kept wake of this CPU's poll, on the way back to user mode. Linux's
/// WF_SYNC case is exactly this one: a pipe writer wakes its reader, returns
/// to user mode and blocks on its own read a few microseconds later. So the
/// wake is held through user mode for what is left of `SYNC_WINDOW_NS` after
/// it was made, with a one-shot timer so a waker that keeps running cannot
/// hold it longer: the timer's interrupt brings the CPU back here, where the
/// window is over and the wake is sent. Called on every entry to user mode;
/// one load when nothing is kept.
#[inline]
pub fn flush_deferred_wake() {
    // Every entry to user mode passes here: with rule 1 off, one load.
    if !wake_rule_on() {
        return;
    }
    let cpu = crate::arch::cpu_id() as usize;
    let Some(d) = DEFERRED.get(cpu) else { return };
    if d.load(Ordering::Relaxed) == 0 {
        return;
    }
    let woke = WOKE_AT[cpu].load(Ordering::Relaxed);
    if woke != 0 {
        if let Some(now) = crate::runtime::now_ns_pub() {
            let held = now.saturating_sub(woke);
            if held < SYNC_WINDOW_NS {
                if !HOLD_ARMED[cpu].swap(true, Ordering::Relaxed) {
                    wake_after(SYNC_WINDOW_NS - held);
                }
                return;
            }
        }
    }
    send_deferred_wake();
}

/// The kept wake of this CPU's poll, sent now: the poll is parking half way,
/// or the hold through user mode is over.
#[inline]
pub fn send_deferred_wake() {
    let cpu = crate::arch::cpu_id() as usize;
    let Some(d) = DEFERRED.get(cpu) else { return };
    if d.load(Ordering::Relaxed) == 0 {
        return;
    }
    if let Some(owner) = d.swap(0, Ordering::Relaxed).checked_sub(1) {
        note_kept_late();
        crate::prog_profile::note_rule1(cpu, 1);
        crate::runtime::maybe_send_resched_ipi(owner as u8);
    }
}

/// The poll on this CPU parks half way (a frame giving its CPU to another
/// executor). Its kept wake is sent, and the CPU stops counting as inside
/// that poll: otherwise a wake made later on this CPU -- from an interrupt
/// in the idle loop of the next executor, with no poll to end -- would be
/// kept for a poll that is not running, and nothing would ever send it.
pub(crate) fn poll_parked() {
    if !learn_on() {
        return;
    }
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM {
        return;
    }
    send_deferred_wake();
    CUR_TASK[cpu].store(0, Ordering::Relaxed);
    WOKE_AT[cpu].store(0, Ordering::Relaxed);
    HOLD_ARMED[cpu].store(false, Ordering::Relaxed);
}

/// A kept wake that had to be sent after all.
pub(crate) fn note_kept_late() {
    note_kept_outcome(false);
    SYNC_LATE.fetch_add(1, Ordering::Relaxed);
}

/// `(weak turns that found nothing, weak turns put off for a halt, steal
/// passes let go by, wakes kept on the waker's CPU, kept wakes sent late,
/// keep candidates woken the fixed way as a control, learned habits dropped
/// by the self-check)` for `/proc/perf/kernel`.
pub fn eclipse_rule_stats() -> (u64, u64, u64, u64, u64, u64, u64) {
    (
        WEAK_EMPTY_TOTAL.load(Ordering::Relaxed),
        WEAK_DEFERRED.load(Ordering::Relaxed),
        STEAL_SKIPPED.load(Ordering::Relaxed),
        SYNC_KEPT.load(Ordering::Relaxed),
        SYNC_LATE.load(Ordering::Relaxed),
        SYNC_CONTROL.load(Ordering::Relaxed),
        SYNC_DROPPED.load(Ordering::Relaxed),
    )
}

/// Every rule off and every learned score, streak, budget and counter back
/// to what a fresh boot has, for the tests that turn rules on. The caller
/// holds `runtime::resched_test_lock`: the rules reach the runtime's clock,
/// IPI sender and sleeping mask.
#[cfg(test)]
pub(crate) fn reset_for_test() {
    use Ordering::SeqCst as S;
    for f in [
        &WEAK_ON, &STEAL_ON, &WAKE_ON, &IDLE_ON, &SPREAD_ON, &OWED_ON,
    ] {
        f.store(false, S);
    }
    WAKE_AFTER_HOOK.store(0, S);
    for c in [
        &WEAK_DEFERRED,
        &WEAK_EMPTY_TOTAL,
        &OWED_GIVEN,
        &OWED_SKIPPED,
        &OWED_CONTROL,
        &STEAL_SKIPPED,
        &IDLE_SKIPPED,
        &IDLE_POLLED,
        &IDLE_CONTROL,
        &SPREAD_SPREAD,
        &SPREAD_TOGETHER,
        &SPREAD_CONTROL,
        &JOIN_DUE,
        &JOIN_CONTROL,
        &SYNC_KEPT,
        &SYNC_LATE,
        &SYNC_CONTROL,
        &SYNC_DROPPED,
    ] {
        c.store(0, S);
    }
    for cpu in 0..MAX_CORE_NUM {
        WEAK_EMPTY[cpu].store(0, S);
        OWED_SCORE[cpu].store(u8::MAX, S);
        OWED_TICK[cpu].store(0, S);
        LAST_WEAK_TURN[cpu].store(0, S);
        STEAL_FAILS[cpu].store(0, S);
        STEAL_SKIP[cpu].store(0, S);
        BUSY_AVG[cpu].store(0, S);
        BUSY_SINCE[cpu].store(0, S);
        BUSY_IDLE_ACC[cpu].store(0, S);
        IDLE_SCORE[cpu].store(128, S);
        IDLE_TICK[cpu].store(0, S);
        SPREAD_TICK[cpu].store(0, S);
        JOIN_TICK[cpu].store(0, S);
        CUR_TASK[cpu].store(0, S);
        WOKE_AT[cpu].store(0, S);
        DEFERRED[cpu].store(0, S);
        HOLD_ARMED[cpu].store(false, S);
        KEPT_TASK[cpu].store(0, S);
        KEPT_AT[cpu].store(0, S);
        CONTROL_TICK[cpu].store(0, S);
        for slot in 0..SYNC_SLOTS {
            JOIN_SLOT[cpu][slot].store(0, S);
            SYNC_TABLE[cpu][slot].store(0, S);
            KEPT_DELAY[cpu][slot].store(0, S);
        }
    }
}

/// What rule 1 learned about `task` on `cpu`, and what its kept wakes
/// waited, for the tests.
#[cfg(test)]
pub(crate) fn learned_for_test(cpu: usize, task: u64) -> (u8, u32) {
    (
        sync_score(cpu, task),
        KEPT_DELAY[cpu][(task as usize) % SYNC_SLOTS].load(Ordering::SeqCst),
    )
}

/// The CPU that this CPU's kept wake still owes an interrupt to.
#[cfg(test)]
pub(crate) fn deferred_for_test(cpu: usize) -> Option<usize> {
    DEFERRED[cpu].load(Ordering::SeqCst).checked_sub(1)
}

/// Seed the scores the tests start from.
#[cfg(test)]
pub(crate) fn set_scores_for_test(cpu: usize, idle: u8, owed: u8) {
    IDLE_SCORE[cpu].store(idle, Ordering::SeqCst);
    OWED_SCORE[cpu].store(owed, Ordering::SeqCst);
}

/// Seed what rule 1 learned about `task` on `cpu`.
#[cfg(test)]
pub(crate) fn set_sync_score_for_test(cpu: usize, task: u64, score: u8) {
    sync_slot(cpu, task).store(task << 8 | score as u64, Ordering::SeqCst);
}

/// Put every control tick of `cpu` past its control, so the next decision
/// is the learned one.
#[cfg(test)]
pub(crate) fn skip_controls_for_test(cpu: usize) {
    for t in [
        &OWED_TICK,
        &IDLE_TICK,
        &SPREAD_TICK,
        &JOIN_TICK,
        &CONTROL_TICK,
    ] {
        t[cpu].store(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
pub(crate) fn busy_for_test(cpu: usize) -> u32 {
    BUSY_AVG[cpu].load(Ordering::SeqCst)
}

#[cfg(test)]
pub(crate) fn idle_score_for_test(cpu: usize) -> u8 {
    IDLE_SCORE[cpu].load(Ordering::SeqCst)
}

#[cfg(test)]
pub(crate) fn set_busy_for_test(cpu: usize, permille: u32) {
    BUSY_AVG[cpu].store(permille, Ordering::SeqCst);
}

#[cfg(test)]
pub(crate) mod state_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_owed_turn_pays_when_a_frame_finished_or_it_worked() {
        assert!(owed_turn_useful(None, 3, 2));
        assert!(owed_turn_useful(Some(WEAK_BUSY_TURN_NS), 3, 3));
        assert!(!owed_turn_useful(Some(WEAK_BUSY_TURN_NS - 1), 3, 3));
        assert!(!owed_turn_useful(None, 3, 3));
    }

    #[test]
    fn a_pair_joins_after_four_sync_takes_in_a_row() {
        let c = (0..3).fold(0, |c, _| join_count_next(c, true));
        assert!(c < JOIN_AFTER);
        assert_eq!(join_count_next(c, false), 0);
        assert!(join_count_next(c, true) >= JOIN_AFTER);
        assert_eq!(join_count_next(u8::MAX, true), u8::MAX);
    }

    #[test]
    fn a_quick_wake_buys_three_polled_idle_passes() {
        assert_eq!(idle_score_next(0, true), 255);
        assert_eq!(idle_score_next(128, false), 96);
        assert_eq!(idle_score_next(0, false), 0);
        let after = |misses: usize| (0..misses).fold(255, |s, _| idle_score_next(s, false));
        assert!(after(3) >= IDLE_POLL_SCORE);
        assert!(after(4) < IDLE_POLL_SCORE);
    }

    #[test]
    fn keep_limit_follows_the_measured_wake_cost() {
        assert_eq!(
            keep_limit_ns(0),
            2 * SYNC_DEFAULT_WAKE_COST_NS + SYNC_KEEP_SLACK_NS
        );
        assert_eq!(keep_limit_ns(4_000), 10_000);
        assert!(keep_limit_ns(50_000) > keep_limit_ns(4_000));
    }

    #[test]
    fn kept_delay_learns_a_quarter_at_a_time_and_never_reads_as_none() {
        assert_eq!(kept_delay_next(0, 0), 1);
        assert_eq!(kept_delay_next(0, 8_000), 8_000);
        assert_eq!(kept_delay_next(8_000, 0), 6_000);
        assert_eq!(kept_delay_next(8_000, 40_000), 16_000);
        assert_eq!(kept_delay_next(u32::MAX, u64::MAX), u32::MAX);
        // A waker whose kept wakes always wait the whole window ends above
        // the limit, and the self-check drops its habit.
        let mut avg = 0;
        for _ in 0..8 {
            avg = kept_delay_next(avg, SYNC_WINDOW_NS);
        }
        assert!(avg as u64 > keep_limit_ns(4_000));
        // One that is taken within a few microseconds stays under it.
        let mut avg = 0;
        for _ in 0..8 {
            avg = kept_delay_next(avg, 3_000);
        }
        assert!((avg as u64) < keep_limit_ns(4_000));
    }

    #[test]
    fn the_first_empty_turns_are_free_then_the_halt_doubles_to_a_cap() {
        for n in 0..WEAK_FREE_TURNS {
            assert_eq!(weak_plan(n), WeakPlan::Turn);
        }
        assert_eq!(weak_plan(WEAK_FREE_TURNS), WeakPlan::HaltFor(200_000));
        assert_eq!(weak_plan(WEAK_FREE_TURNS + 1), WeakPlan::HaltFor(400_000));
        assert_eq!(weak_plan(WEAK_FREE_TURNS + 2), WeakPlan::HaltFor(800_000));
        assert_eq!(weak_plan(WEAK_FREE_TURNS + 3), WeakPlan::HaltFor(1_000_000));
        assert_eq!(weak_plan(u32::MAX), WeakPlan::HaltFor(1_000_000));
    }

    #[test]
    fn a_turn_is_productive_when_it_worked_finished_or_woke_something() {
        // Looked and parked again, quickly: nothing.
        assert!(!weak_turn_productive(Some(3_000), 2, 2, false));
        // A preempted computation ran its slice: work.
        assert!(weak_turn_productive(Some(4_000_000), 2, 2, false));
        // A frame finished its poll.
        assert!(weak_turn_productive(Some(1_000), 2, 1, false));
        // It woke a task.
        assert!(weak_turn_productive(Some(1_000), 2, 2, true));
        // No clock: only the other two signs count.
        assert!(!weak_turn_productive(None, 1, 1, false));
    }

    #[test]
    fn the_sync_score_learns_a_habit_in_a_few_wakes_and_forgets_it_too() {
        let mut s = 0u8;
        let mut n = 0;
        while s < SYNC_SCORE_KEEP {
            s = sync_score_next(s, true);
            n += 1;
        }
        // About a dozen wakes that blocked in time to trust the habit.
        assert!((8..=14).contains(&n), "{}", n);
        assert_eq!(sync_score_next(255, true), 255);
        // One miss and the wakes go back to interrupting.
        let s = sync_score_next(255, false);
        assert!(s < SYNC_SCORE_KEEP, "{}", s);
        assert_eq!(sync_score_next(0, false), 0);
    }

    #[test]
    fn the_busy_average_follows_the_share_not_halted() {
        assert_eq!(busy_permille_of(10_000, 0), 1000);
        assert_eq!(busy_permille_of(10_000, 7_500), 250);
        assert_eq!(busy_permille_of(10_000, 20_000), 0);
        assert_eq!(busy_permille_of(0, 0), 0);
        let mut a = 0;
        for _ in 0..20 {
            a = busy_avg_next(a, 1000);
        }
        assert!(a > 990, "{}", a);
        assert_eq!(busy_avg_next(1000, 0), 750);
    }

    #[test]
    fn failed_scans_widen_the_gap_and_cap_it() {
        assert_eq!(steal_gap(0), 0);
        assert_eq!(steal_gap(3), 0);
        assert_eq!(steal_gap(4), 1);
        assert_eq!(steal_gap(8), 3);
        assert_eq!(steal_gap(12), 7);
        assert_eq!(steal_gap(1000), 31);
    }
}
