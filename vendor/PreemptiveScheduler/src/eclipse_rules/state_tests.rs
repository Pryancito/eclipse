//! The `SCHED=eclipse` rules with their state: what each CPU learns, when a
//! rule acts on it, and what it counts.
//!
//! The pure step functions (`weak_plan`, `sync_score_next`, ...) are checked
//! next door in `tests`. This module turns the rules on, as `SCHED=eclipse`
//! does at boot, and drives the per-CPU tables through the calls the
//! executor and the waker make, with a clock, a one-shot timer and an IPI
//! sender that the test controls. Every test starts from a fresh boot's
//! state ([`reset_for_test`]) and leaves one behind.

use super::*;
use core::sync::atomic::Ordering::SeqCst;
use std::sync::{Mutex, MutexGuard};
use std::vec::Vec;

static NOW: AtomicU64 = AtomicU64::new(0);
fn clock() -> u64 {
    NOW.load(SeqCst)
}

/// Move the test clock on, from code that has no [`Rules`] at hand.
pub(crate) fn advance_clock(ns: u64) {
    NOW.fetch_add(ns, SeqCst);
}

static ARMED: Mutex<Vec<u64>> = Mutex::new(Vec::new());
fn arm(ns: u64) {
    ARMED.lock().unwrap_or_else(|e| e.into_inner()).push(ns);
}

static IPIS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
fn ipi(cpu: usize) {
    IPIS.lock().unwrap_or_else(|e| e.into_inner()).push(cpu);
}

/// The rules' world for one test: a clock at `NOW`, a timer that records
/// what it is armed for, an IPI sender that records where it sends, nobody
/// asleep, and the rules all off until the test turns them on.
pub(crate) struct Rules {
    _lock: Option<MutexGuard<'static, ()>>,
    saved_clock: usize,
    saved_ipi: usize,
    saved_cost: u64,
    saved_sleeping: u64,
    saved_stealable: u64,
    saved_cpu: Option<u8>,
}

impl Rules {
    /// Takes the runtime's test lock and stands on `cpu`.
    pub(crate) fn new(cpu: u8) -> Rules {
        let lock = crate::runtime::resched_test_lock();
        let mut r = Rules::under_lock();
        r._lock = Some(lock);
        r.saved_cpu = Some(crate::arch::set_cpu_id_for_test(cpu));
        r
    }

    /// For a caller that already holds `runtime::resched_test_lock` (and
    /// sets the CPU itself).
    pub(crate) fn under_lock() -> Rules {
        reset_for_test();
        NOW.store(1_000_000_000, SeqCst);
        ARMED.lock().unwrap_or_else(|e| e.into_inner()).clear();
        IPIS.lock().unwrap_or_else(|e| e.into_inner()).clear();
        Rules {
            _lock: None,
            saved_clock: crate::runtime::swap_now_ns_hook_for_test(clock as *const () as usize),
            saved_ipi: crate::runtime::swap_resched_ipi_sender_for_test(ipi as *const () as usize),
            saved_cost: crate::runtime::swap_halt_wake_cost_for_test(0),
            saved_sleeping: crate::runtime::swap_sleeping_cpus_for_test(0),
            saved_stealable: crate::runtime::swap_stealable_for_test(0),
            saved_cpu: None,
        }
    }

    pub(crate) fn at(&self, ns: u64) {
        NOW.store(ns, SeqCst);
    }

    pub(crate) fn now(&self) -> u64 {
        NOW.load(SeqCst)
    }

    pub(crate) fn advance(&self, ns: u64) {
        NOW.fetch_add(ns, SeqCst);
    }

    /// The timers armed since the last call.
    pub(crate) fn armed(&self) -> Vec<u64> {
        core::mem::take(&mut *ARMED.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// The IPIs sent since the last call.
    pub(crate) fn ipis(&self) -> Vec<usize> {
        core::mem::take(&mut *IPIS.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub(crate) fn with_timer(&self) {
        set_wake_after_hook(arm);
    }

    pub(crate) fn no_clock(&self) {
        crate::runtime::swap_now_ns_hook_for_test(0);
    }

    pub(crate) fn sleeping(&self, mask: u64) {
        crate::runtime::swap_sleeping_cpus_for_test(mask);
    }
}

impl Drop for Rules {
    fn drop(&mut self) {
        reset_for_test();
        crate::runtime::swap_now_ns_hook_for_test(self.saved_clock);
        crate::runtime::swap_resched_ipi_sender_for_test(self.saved_ipi);
        crate::runtime::swap_halt_wake_cost_for_test(self.saved_cost);
        crate::runtime::swap_sleeping_cpus_for_test(self.saved_sleeping);
        crate::runtime::swap_stealable_for_test(self.saved_stealable);
        if let Some(cpu) = self.saved_cpu {
            crate::arch::set_cpu_id_for_test(cpu);
        }
    }
}

// ── the switches ───────────────────────────────────────────────────────────

#[test]
fn las_reglas_nacen_apagadas_y_cada_una_se_enciende_sola() {
    let _r = Rules::new(0);
    assert_eq!(eclipse_rules(), (false, false, false, false));
    assert!(!idle_rule_on() && !learn_on());

    set_eclipse_rules(true, false, false, false);
    assert_eq!(eclipse_rules(), (true, false, false, false));
    assert!(wake_rule_on() && learn_on() && !spread_rule_on());

    set_eclipse_rules(false, true, false, false);
    assert!(
        learn_on(),
        "rule 2 uses rule 1's habits, so it learns them too"
    );
    assert!(spread_rule_on() && !wake_rule_on());

    set_eclipse_rules(false, false, true, true);
    assert_eq!(eclipse_rules(), (false, false, true, true));
    assert!(weak_rule_on() && steal_rule_on() && !learn_on());

    set_idle_rule(true);
    assert!(idle_rule_on());
}

// ── rule 3: idle turns to parked frames ────────────────────────────────────

#[test]
fn la_racha_de_turnos_vacios_crece_y_un_turno_util_la_corta() {
    let _r = Rules::new(0);
    assert_eq!(weak_empty_streak(2), 0);
    for _ in 0..5 {
        note_weak_turn(2, false);
    }
    assert_eq!(weak_empty_streak(2), 5);
    assert_eq!(weak_empty_streak(3), 0, "each CPU has its own streak");
    assert_eq!(eclipse_rule_stats().0, 5, "every empty turn is counted");

    note_weak_turn(2, true);
    assert_eq!(weak_empty_streak(2), 0);
    assert_eq!(
        eclipse_rule_stats().0,
        5,
        "a productive turn is not counted as empty"
    );

    note_weak_turn(2, false);
    reset_weak_streak(2);
    assert_eq!(weak_empty_streak(2), 0, "a kick starts the count again");

    note_weak_deferred();
    note_weak_deferred();
    assert_eq!(eclipse_rule_stats().1, 2);

    // A CPU past the tables is ignored, never a panic.
    note_weak_turn(MAX_CORE_NUM, false);
    reset_weak_streak(MAX_CORE_NUM);
    assert_eq!(weak_empty_streak(MAX_CORE_NUM), 0);
}

#[test]
fn el_temporizador_solo_se_arma_si_el_hal_dio_uno() {
    let r = Rules::new(0);
    assert!(!wake_after(300_000), "with no hook there is nothing to arm");
    assert!(r.armed().is_empty());
    r.with_timer();
    assert!(wake_after(300_000));
    assert_eq!(r.armed(), [300_000]);
}

// ── card 7: the turn a halt owes ───────────────────────────────────────────

#[test]
fn el_turno_debido_no_se_salta_con_la_regla_apagada_ni_sin_reloj() {
    let r = Rules::new(1);
    r.with_timer();
    set_scores_for_test(1, 128, 0);
    // Weak rule off, owed rule off.
    assert!(!owed_turn_skip(1, Some(r.now())));
    set_eclipse_rules(false, false, true, false);
    assert!(
        !owed_turn_skip(1, Some(r.now())),
        "card 7 is its own switch"
    );
    set_owed_rule(true);
    set_eclipse_rules(false, false, false, false);
    assert!(!owed_turn_skip(1, Some(r.now())), "and it needs rule 3");
    set_eclipse_rules(false, false, true, false);
    assert!(
        !owed_turn_skip(1, None),
        "no clock, no deadline to keep: give it"
    );
    assert!(!owed_turn_skip(MAX_CORE_NUM, Some(r.now())));
    assert!(r.armed().is_empty());
    assert_eq!(owed_turn_stats(), (0, 0, 0));
}

#[test]
fn un_turno_debido_que_no_paga_se_salta_con_un_temporizador_para_su_plazo() {
    let r = Rules::new(1);
    r.with_timer();
    set_eclipse_rules(false, false, true, false);
    set_owed_rule(true);

    // The last turn given here was 300 us ago.
    let last = r.now();
    note_weak_turn_given(1, Some(last), None);
    r.advance(300_000);

    // A fresh CPU trusts its owed turns: given.
    assert!(!owed_turn_skip(1, Some(r.now())));

    // Owed turns that keep finding nothing take the score down.
    for _ in 0..4 {
        note_weak_turn_given(1, Some(last), Some(false));
    }
    assert_eq!(owed_turn_stats().0, 4);
    // The first skippable one is the control (tick 0).
    assert!(!owed_turn_skip(1, Some(r.now())));
    assert_eq!(owed_turn_stats().2, 1);
    // The next is skipped, with the timer armed for when the turn falls due.
    assert!(owed_turn_skip(1, Some(r.now())));
    assert_eq!(r.armed(), [WEAK_HALT_MAX_NS - 300_000]);
    assert_eq!(owed_turn_stats().1, 1);

    // Close to the deadline the timer is never armed nearer than the floor.
    r.at(last + WEAK_HALT_MAX_NS - 10_000);
    assert!(owed_turn_skip(1, Some(r.now())));
    assert_eq!(r.armed(), [WEAK_HALT_MIN_NS]);

    // At the deadline the turn is given, whatever was learned.
    r.at(last + WEAK_HALT_MAX_NS);
    assert!(!owed_turn_skip(1, Some(r.now())));

    // One useful owed turn and they are trusted again.
    note_weak_turn_given(1, Some(r.now()), Some(true));
    r.advance(1_000);
    assert!(!owed_turn_skip(1, Some(r.now())));
}

#[test]
fn sin_temporizador_el_turno_debido_nunca_se_salta() {
    let r = Rules::new(1);
    set_eclipse_rules(false, false, true, false);
    set_owed_rule(true);
    set_scores_for_test(1, 128, 0);
    note_weak_turn_given(1, Some(r.now()), None);
    OWED_TICK[1].store(1, SeqCst); // past the control
    assert!(
        !owed_turn_skip(1, Some(r.now() + 1_000)),
        "skipping with nothing to bring the CPU back would sleep through the deadline"
    );
    assert_eq!(owed_turn_stats().1, 0);
    note_weak_turn_given(MAX_CORE_NUM, Some(1), Some(true));
    assert_eq!(
        owed_turn_stats().0,
        0,
        "a CPU past the table teaches nothing"
    );
}

// ── rule 4: steal scans with a budget ──────────────────────────────────────

#[test]
fn con_la_regla_4_apagada_se_barre_en_cada_pasada() {
    let _r = Rules::new(0);
    for _ in 0..20 {
        note_steal(0, false);
        assert!(steal_due(0));
    }
    assert_eq!(eclipse_rule_stats().2, 0);
}

#[test]
fn los_barridos_fallidos_espacian_los_siguientes_y_un_acierto_vuelve_a_cada_pasada() {
    let _r = Rules::new(0);
    set_eclipse_rules(false, false, false, true);
    // Three failures: still every pass.
    for _ in 0..3 {
        note_steal(3, false);
        assert!(steal_due(3));
    }
    // The fourth: one pass let go by, then a scan.
    note_steal(3, false);
    assert!(!steal_due(3));
    assert!(steal_due(3));
    assert_eq!(eclipse_rule_stats().2, 1);
    // Eight in a row: three let go by.
    for _ in 0..4 {
        note_steal(3, false);
    }
    let skipped = (0..10).take_while(|_| !steal_due(3)).count();
    assert_eq!(skipped, steal_gap(8) as usize);
    // A scan that found something: every pass again.
    note_steal(3, true);
    assert!(steal_due(3));
    // Work that came another way resets the budget too.
    for _ in 0..8 {
        note_steal(3, false);
    }
    reset_steal_budget(3);
    assert!(steal_due(3));
    // Other CPUs are untouched, and a CPU past the table always scans.
    assert!(steal_due(4));
    note_steal(MAX_CORE_NUM, false);
    reset_steal_budget(MAX_CORE_NUM);
    assert!(steal_due(MAX_CORE_NUM));
}

// ── rule 2: busy share by physical core ────────────────────────────────────

#[test]
fn con_la_regla_2_apagada_ningun_nucleo_parece_ocupado() {
    let r = Rules::new(0);
    note_halt(0, r.now(), r.now() + 1_000);
    assert_eq!(core_busy(0, 0b10, 0), 0);
    assert_eq!(
        BUSY_SINCE[0].load(SeqCst),
        0,
        "nothing is accounted with the rule off"
    );
}

#[test]
fn la_ocupacion_de_un_nucleo_se_promedia_por_periodos_y_suma_a_su_hermano() {
    let r = Rules::new(0);
    set_eclipse_rules(false, true, false, false);
    let t0 = r.now();
    // The first halt only starts the clock.
    note_halt(2, t0 - 1_000, t0);
    assert_eq!(BUSY_SINCE[2].load(SeqCst), t0);
    assert_eq!(core_busy(2, 0, 0b100), 0);
    // Halts inside a period accumulate: 2.5 ms of halt in the first 5 ms.
    note_halt(2, t0 + 2_500_000, t0 + 5_000_000);
    assert_eq!(
        BUSY_AVG[2].load(SeqCst),
        0,
        "no fold before the period is over"
    );
    // At 10 ms the period folds: 7.5 ms halted of 10, 25 % busy, a quarter
    // of the way from 0.
    note_halt(2, t0 + 5_000_000, t0 + 10_000_000);
    assert_eq!(BUSY_AVG[2].load(SeqCst), busy_avg_next(0, 250));
    r.at(t0 + 10_000_000);
    let own = core_busy(2, 0, 0b100);
    assert_eq!(own, busy_avg_next(0, 250));

    // A sibling fully busy for a period adds its share.
    note_halt(3, t0, t0);
    note_halt(3, t0 + 10_000_000, t0 + 10_000_000);
    let sibling = BUSY_AVG[3].load(SeqCst);
    assert_eq!(sibling, busy_avg_next(0, 1000));
    assert_eq!(core_busy(2, 0b1000, 0b1100), own + sibling);
    assert_eq!(
        core_busy(2, 0b1100, 0b1100),
        own + sibling,
        "a CPU is not its own sibling"
    );

    // A CPU that has not halted for three periods is counted fully busy,
    // unless it is asleep right now.
    r.at(t0 + 10_000_000 + BUSY_STALE_NS + 1);
    assert_eq!(core_busy(2, 0, 0), 1000);
    assert_eq!(core_busy(2, 0, 0b100), own);
    assert_eq!(core_busy(MAX_CORE_NUM, 0, 0), 0);
}

// ── idle rule: spin the window, or halt at once ────────────────────────────

#[test]
fn con_la_regla_de_reposo_apagada_siempre_se_espera_en_la_ventana() {
    let _r = Rules::new(0);
    for _ in 0..40 {
        note_idle_outcome(0, false);
        assert!(idle_poll_now(0));
    }
    assert_eq!(idle_stats(), (0, 0, 0));
}

#[test]
fn una_cpu_aprende_si_su_espera_activa_paga_y_un_control_la_mantiene_honesta() {
    let _r = Rules::new(0);
    set_idle_rule(true);
    // Tick 0 is the control.
    assert!(idle_poll_now(5));
    assert_eq!(idle_stats(), (0, 0, 1));
    // A fresh CPU's score (128) polls.
    assert!(idle_poll_now(5));
    assert_eq!(idle_stats().1, 1);
    // Two passes where the poll did not pay: 128 -> 96 -> 72, below 96.
    note_idle_outcome(5, false);
    assert!(idle_poll_now(5), "96 still polls");
    note_idle_outcome(5, false);
    let mut halted = 0;
    let mut controls = 0;
    for _ in 0..(IDLE_CONTROL_EVERY - 3) {
        if idle_poll_now(5) {
            controls += 1;
        } else {
            halted += 1;
        }
    }
    assert_eq!((halted, controls), (IDLE_CONTROL_EVERY - 3, 0));
    // The 16th pass is a control: polls whatever the score.
    assert!(idle_poll_now(5));
    assert_eq!(idle_stats().2, 2);
    // A quick wake and it polls again.
    note_idle_outcome(5, true);
    assert!(idle_poll_now(5));
    assert_eq!(idle_stats().0, (IDLE_CONTROL_EVERY - 3) as u64);
    // Out of range: poll, as before the rule.
    assert!(idle_poll_now(MAX_CORE_NUM));
    note_idle_outcome(MAX_CORE_NUM, false);
}

// ── rule 1: a wake that stays with a waker about to block ───────────────────

/// One poll of `task` on CPU 0 that wakes a task on CPU 1 and blocks `after`
/// ns later. Returns what `keep_cross_wake` answered and the CPU the kept
/// wake is owed to.
fn ping(r: &Rules, task: u64, owner_halted: bool, after: u64) -> (bool, Option<usize>) {
    poll_begin(0, task);
    let kept = keep_cross_wake(0, 1, owner_halted);
    r.advance(after);
    (kept, poll_end(0, true))
}

#[test]
fn sin_aprender_nada_ni_se_guarda_ni_se_cuenta() {
    let r = Rules::new(0);
    poll_begin(0, 7);
    assert!(!keep_cross_wake(0, 1, true));
    assert_eq!(poll_end(0, true), None);
    assert_eq!(
        learned_for_test(0, 7),
        (0, 0),
        "learning is off with rules 1 and 2"
    );
    poll_parked();
    // A wake outside any poll (from an interrupt) is never kept.
    set_eclipse_rules(true, false, false, false);
    assert!(!keep_cross_wake(0, 1, true));
    assert!(!keep_cross_wake(MAX_CORE_NUM, 1, true));
    assert!(!keep_cross_wake(0, MAX_CORE_NUM, true));
    assert_eq!(poll_end(MAX_CORE_NUM, true), None);
    poll_begin(MAX_CORE_NUM, 1);
    assert!(r.ipis().is_empty());
}

#[test]
fn un_despertador_que_se_bloquea_a_tiempo_aprende_a_quedarse_la_tarea() {
    let r = Rules::new(0);
    set_eclipse_rules(true, false, false, false);
    // Wakes of a busy owner are never kept, but they are learned from.
    let mut n = 0;
    while learned_for_test(0, 7).0 < SYNC_SCORE_KEEP {
        assert_eq!(ping(&r, 7, false, 5_000), (false, None));
        n += 1;
        assert!(n < 20, "never learned");
    }
    // Now the owner is halted: the wake is kept, and owed to CPU 1 at the end.
    let (kept, owed) = ping(&r, 7, true, 5_000);
    // Tick 0 of this CPU's keep candidates is the control.
    assert!(!kept);
    assert_eq!(owed, None);
    assert_eq!(eclipse_rule_stats().5, 1, "the control is counted");
    let (kept, owed) = ping(&r, 7, true, 5_000);
    assert!(kept);
    assert_eq!(owed, Some(1));
    assert_eq!(eclipse_rule_stats().3, 1);
    // The executor took it itself: the wait is learned, no IPI.
    note_kept_outcome(true);
    let (_, waited) = learned_for_test(0, 7);
    assert_eq!(waited, 5_000);
    assert!(r.ipis().is_empty());
    // Another task in the same slot has no habit of its own.
    assert_eq!(learned_for_test(0, 7 + SYNC_SLOTS as u64).0, 0);
}

#[test]
fn un_despertador_que_tarda_en_bloquearse_pierde_el_habito() {
    let r = Rules::new(0);
    set_eclipse_rules(true, false, false, false);
    for _ in 0..20 {
        ping(&r, 9, false, 5_000);
    }
    let trusted = learned_for_test(0, 9).0;
    assert!(trusted >= SYNC_SCORE_KEEP);
    // Blocked, but after the window: a miss halves the score.
    ping(&r, 9, false, SYNC_WINDOW_NS);
    assert_eq!(learned_for_test(0, 9).0, sync_score_next(trusted, false));
    // A poll that did not block at all is a miss too.
    poll_begin(0, 9);
    assert!(!keep_cross_wake(0, 1, true), "below the bar again");
    assert_eq!(poll_end(0, false), None);
    assert!(learned_for_test(0, 9).0 < SYNC_SCORE_KEEP);
    // A poll that woke nobody across CPUs teaches nothing.
    let before = learned_for_test(0, 9).0;
    poll_begin(0, 9);
    assert_eq!(poll_end(0, true), None);
    assert_eq!(learned_for_test(0, 9).0, before);
}

#[test]
fn las_esperas_largas_de_lo_guardado_borran_el_habito() {
    let r = Rules::new(0);
    set_eclipse_rules(true, false, false, false);
    for _ in 0..20 {
        ping(&r, 4, false, 1_000);
    }
    CONTROL_TICK[0].store(1, SeqCst); // past the control
                                      // A kept wake that was sent late, after a whole window: far above what
                                      // the interrupt would have cost.
    let (kept, owed) = ping(&r, 4, true, 1_000);
    assert!(kept);
    assert_eq!(owed, Some(1));
    r.advance(SYNC_WINDOW_NS);
    note_kept_late();
    assert_eq!(eclipse_rule_stats().4, 1);
    assert!(learned_for_test(0, 4).1 as u64 > keep_limit_ns(0));
    // The next candidate drops the habit instead of keeping.
    poll_begin(0, 4);
    assert!(!keep_cross_wake(0, 1, true));
    assert_eq!(learned_for_test(0, 4), (0, 0));
    assert_eq!(eclipse_rule_stats().6, 1);
    poll_end(0, true);
}

#[test]
fn con_sync_wake_apagado_no_se_guarda_ningun_despertar() {
    let r = Rules::new(0);
    set_eclipse_rules(true, false, false, false);
    for _ in 0..20 {
        ping(&r, 3, false, 1_000);
    }
    CONTROL_TICK[0].store(1, SeqCst);
    crate::sync_wake::set_sync_wake(false);
    let (kept, _) = ping(&r, 3, true, 1_000);
    crate::sync_wake::set_sync_wake(true);
    assert!(!kept, "rule 1 needs the sync pick that takes the task");
}

#[test]
fn una_espera_sin_reloj_no_ensena_nada() {
    let r = Rules::new(0);
    set_eclipse_rules(true, false, false, false);
    KEPT_TASK[0].store(5, SeqCst);
    r.no_clock();
    note_kept_outcome(true);
    assert_eq!(learned_for_test(0, 4).1, 0);
    // Nothing kept: nothing to learn either.
    note_kept_outcome(false);
    assert_eq!(learned_for_test(0, 4).1, 0);
}

#[test]
fn un_despertar_guardado_cuenta_el_coste_de_la_interrupcion_si_se_envio_tarde() {
    let r = Rules::new(0);
    set_eclipse_rules(true, false, false, false);
    crate::runtime::swap_halt_wake_cost_for_test(7_000);
    for _ in 0..20 {
        ping(&r, 2, false, 1_000);
    }
    CONTROL_TICK[0].store(1, SeqCst);
    let (kept, _) = ping(&r, 2, true, 3_000);
    assert!(kept);
    note_kept_late();
    assert_eq!(learned_for_test(0, 2).1, 3_000 + 7_000);
}

#[test]
fn el_despertar_guardado_se_retiene_en_modo_usuario_hasta_el_final_de_la_ventana() {
    let r = Rules::new(0);
    r.with_timer();
    set_eclipse_rules(true, false, false, false);
    for _ in 0..20 {
        ping(&r, 6, false, 1_000);
    }
    CONTROL_TICK[0].store(1, SeqCst);
    // CPU 1 is halted: the IPI will reach it.
    r.sleeping(0b10);
    poll_begin(0, 6);
    assert!(keep_cross_wake(0, 1, true));
    r.advance(10_000);
    // Back to user mode 10 us after the wake: held, with a timer for the
    // rest of the window, armed once.
    flush_deferred_wake();
    flush_deferred_wake();
    assert_eq!(r.armed(), [SYNC_WINDOW_NS - 10_000]);
    assert!(r.ipis().is_empty());
    assert_eq!(deferred_for_test(0), Some(1));
    // The timer's interrupt brings the CPU back after the window: sent.
    r.advance(SYNC_WINDOW_NS);
    flush_deferred_wake();
    assert_eq!(r.ipis(), [1]);
    assert_eq!(deferred_for_test(0), None);
    assert_eq!(eclipse_rule_stats().4, 1, "counted as late");
    // Nothing kept: the user-mode path does nothing.
    flush_deferred_wake();
    send_deferred_wake();
    assert!(r.ipis().is_empty());
    poll_end(0, true);
}

#[test]
fn con_la_regla_1_apagada_la_vuelta_a_usuario_no_mira_nada() {
    let r = Rules::new(0);
    DEFERRED[0].store(2, SeqCst);
    flush_deferred_wake();
    assert_eq!(
        deferred_for_test(0),
        Some(1),
        "rule 1 off: one load and out"
    );
    // Without a clock a held wake cannot be timed: it goes at once.
    set_eclipse_rules(true, false, false, false);
    r.sleeping(0b10);
    WOKE_AT[0].store(r.now(), SeqCst);
    r.no_clock();
    flush_deferred_wake();
    assert_eq!(r.ipis(), [1]);
}

#[test]
fn un_sondeo_que_se_aparca_a_medias_envia_lo_guardado_y_deja_de_contar() {
    let r = Rules::new(0);
    set_eclipse_rules(true, false, false, false);
    r.sleeping(0b100);
    poll_begin(0, 11);
    DEFERRED[0].store(3, SeqCst);
    WOKE_AT[0].store(r.now(), SeqCst);
    poll_parked();
    assert_eq!(r.ipis(), [2]);
    assert_eq!(CUR_TASK[0].load(SeqCst), 0);
    assert_eq!(WOKE_AT[0].load(SeqCst), 0);
    // A wake from the next executor's idle loop is not kept for that poll.
    assert!(!keep_cross_wake(0, 2, true));
    // And a new poll never inherits a kept wake: it is sent first.
    DEFERRED[0].store(3, SeqCst);
    poll_begin(0, 12);
    assert_eq!(r.ipis(), [2]);
    assert_eq!(deferred_for_test(0), None);
    // Learning off: parking touches nothing.
    set_eclipse_rules(false, false, false, false);
    CUR_TASK[0].store(5, SeqCst);
    poll_parked();
    assert_eq!(CUR_TASK[0].load(SeqCst), 5);
}

// ── rule 2, learned: spread a spawn, or keep it by its spawner ──────────────

#[test]
fn un_nacimiento_se_reparte_salvo_que_quien_lo_crea_entregue_su_trabajo() {
    let r = Rules::new(0);
    assert!(!spread_this_spawn(), "rule 2 off");
    set_eclipse_rules(false, true, false, false);
    // Tick 0 is the control.
    assert!(!spread_this_spawn());
    assert_eq!(spread_stats(), (0, 0, 1));
    // Outside a poll, or a spawner with no hand-over habit: spread.
    assert!(spread_this_spawn());
    poll_begin(0, 21);
    assert!(spread_this_spawn());
    assert_eq!(spread_stats().0, 2);
    // A spawner that hands its work over keeps its children.
    while learned_for_test(0, 21).0 < SYNC_SCORE_KEEP {
        keep_cross_wake(0, 1, false);
        r.advance(1_000);
        poll_end(0, true);
        poll_begin(0, 21);
    }
    assert!(!spread_this_spawn());
    assert_eq!(spread_stats().1, 1);
    poll_end(0, true);
    // On a CPU past the table: never.
    crate::arch::set_cpu_id_for_test(MAX_CORE_NUM as u8);
    assert!(!spread_this_spawn());
    crate::arch::set_cpu_id_for_test(0);
}

// ── rule 2, part two: join a pair after the fact ────────────────────────────

#[test]
fn una_pareja_se_junta_tras_cuatro_tomas_sincronas_seguidas() {
    let _r = Rules::new(0);
    assert!(!join_partner_due(0, 30, true), "rule 2 off");
    set_eclipse_rules(false, true, false, false);
    // The first due move is the control: left where it is.
    for _ in 0..(JOIN_AFTER - 1) {
        assert!(!join_partner_due(0, 30, true));
    }
    assert!(!join_partner_due(0, 30, true));
    assert_eq!(join_stats(), (0, 1));
    // The count started again: four more, and this one moves.
    for _ in 0..(JOIN_AFTER - 1) {
        assert!(!join_partner_due(0, 30, true));
    }
    assert!(join_partner_due(0, 30, true));
    assert_eq!(join_stats(), (1, 1));
    // A poll that was not a sync take breaks the run.
    for _ in 0..(JOIN_AFTER - 1) {
        join_partner_due(0, 30, true);
    }
    assert!(!join_partner_due(0, 30, false));
    assert!(!join_partner_due(0, 30, true));
    // Another task in the same slot starts from zero, and does not disturb
    // the slot while it is not a sync take.
    let other = 30 + SYNC_SLOTS as u64;
    assert!(!join_partner_due(0, other, false));
    assert_eq!(JOIN_SLOT[0][30 % SYNC_SLOTS].load(SeqCst) >> 8, 30);
    assert!(!join_partner_due(0, other, true));
    assert_eq!(JOIN_SLOT[0][30 % SYNC_SLOTS].load(SeqCst), other << 8 | 1);
    assert!(!join_partner_due(MAX_CORE_NUM, 30, true));
}
