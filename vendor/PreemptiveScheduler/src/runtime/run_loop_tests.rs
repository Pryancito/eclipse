//! `Executor::run`, the scheduler's loop, driven on the host.
//!
//! Every other test of this crate checks one decision on its own: what the
//! steal scan picks, what a rule learns, when a CPU may halt. This module
//! runs the loop that puts them together, on a host thread standing in for
//! a CPU, with real queues of real tasks:
//!
//! - a task is a script (`core::future::poll_fn`) that can wake other
//!   tasks, block, yield or finish, and says where it ran;
//! - the loop leaves when a script calls [`stop`], which marks the running
//!   executor weak: a weak executor goes back to its runtime after the poll
//!   it is in, exactly as one does on the machine;
//! - a halt (`arch::wait_for_interrupt`) runs the hook the test installed,
//!   which is "an interrupt arrived": it usually spawns the task that the
//!   loop should find on its way out of the halt.
//!
//! What cannot run here is a switch of stacks: the turns given to parked
//! (weak) frames and `sched_yield`. The tests keep the loop out of them.

use super::placement_tests::{placed, Placed};
use super::*;
use crate::eclipse_rules::set_eclipse_rules;
use crate::eclipse_rules::state_tests::Rules;
use core::sync::atomic::Ordering as O;
use core::task::{Poll, Waker};
use std::boxed::Box;
use std::sync::Mutex;

std::thread_local! {
    /// The executor `run` is in on this host thread.
    static RUNNING: core::cell::RefCell<Option<Arc<Pin<Box<Executor>>>>> =
        const { core::cell::RefCell::new(None) };
}

/// From inside a poll: the loop returns once this poll is over.
fn stop() {
    RUNNING.with(|r| r.borrow().as_ref().expect("not inside run").mark_weak());
}

/// The id of the task being polled.
fn my_id() -> u64 {
    RUNNING.with(|r| r.borrow().as_ref().expect("not inside run").task_id()) as u64
}

fn here() -> usize {
    crate::arch::cpu_id() as usize
}

/// Run a fresh executor over `cpu`'s queue until a script calls [`stop`].
/// Halts more than `max_halts` times are a lost test: it panics.
fn run_on(cpu: usize, max_halts: usize, mut on_halt: impl FnMut(usize) + 'static) {
    let previous = crate::arch::set_cpu_id_for_test(cpu as u8);
    let executor = {
        let rt = GLOBAL_RUNTIME.force(cpu).lock();
        Arc::new(Executor::new(rt.task_collection.clone()))
    };
    RUNNING.with(|r| *r.borrow_mut() = Some(executor.clone()));
    let mut halts = 0;
    crate::arch::set_halt_hook_for_test(Some(Box::new(move || {
        halts += 1;
        assert!(halts <= max_halts, "the loop halted {} times", halts);
        on_halt(halts);
    })));
    executor.run();
    crate::arch::set_halt_hook_for_test(None);
    RUNNING.with(|r| *r.borrow_mut() = None);
    crate::arch::set_cpu_id_for_test(previous);
}

/// A loop that must never halt.
fn run_no_halt(cpu: usize) {
    run_on(cpu, 0, |_| {});
}

/// A task that runs once, notes where, and ends the loop.
fn stopper(
    log: &Arc<Mutex<Vec<(&'static str, usize)>>>,
    name: &'static str,
) -> impl Future<Output = ()> + Send + 'static {
    let log = log.clone();
    core::future::poll_fn(move |_| {
        log.lock().unwrap().push((name, here()));
        stop();
        Poll::Ready(())
    })
}

type Log = Arc<Mutex<Vec<(&'static str, usize)>>>;

fn log() -> Log {
    Arc::new(Mutex::new(Vec::new()))
}

fn entries(log: &Log) -> Vec<(&'static str, usize)> {
    log.lock().unwrap().clone()
}

/// A task that parks on its first poll (handing out its waker and ending
/// the loop), and on its next one notes where it ran, then finishes or
/// stays parked as `finish` says.
fn sleeper(
    log: &Log,
    name: &'static str,
    waker: &Arc<Mutex<Option<(Waker, u64)>>>,
    finish: bool,
) -> impl Future<Output = ()> + Send + 'static {
    let (log, waker) = (log.clone(), waker.clone());
    let mut polls = 0;
    core::future::poll_fn(move |cx| {
        polls += 1;
        if polls == 1 {
            *waker.lock().unwrap() = Some((cx.waker().clone(), my_id()));
            stop();
            return Poll::Pending;
        }
        log.lock().unwrap().push((name, here()));
        stop();
        if finish {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
}

/// A task that wakes `target` and blocks (nobody wakes it again), after
/// running `before` with its own id.
fn waker_of(
    log: &Log,
    target: &Arc<Mutex<Option<(Waker, u64)>>>,
    before: impl Fn(u64) + Send + 'static,
    yields: bool,
) -> impl Future<Output = ()> + Send + 'static {
    let (log, target) = (log.clone(), target.clone());
    let mut polls = 0;
    core::future::poll_fn(move |cx| {
        polls += 1;
        if polls > 1 {
            log.lock().unwrap().push(("waker again", here()));
            stop();
            return Poll::Ready(());
        }
        log.lock().unwrap().push(("waker", here()));
        before(my_id());
        target.lock().unwrap().as_ref().unwrap().0.wake_by_ref();
        if yields {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    })
}

/// What every test here stands in: `ready` CPUs, standing on `cpu`, the
/// rules off, a recorded clock and IPI sender, the idle poll off (its
/// window would spin on a frozen clock), no idle callback.
struct World {
    rules: Rules,
    saved_poll_ns: u64,
    saved_idle_cb: usize,
    saved_streak: u64,
    _placed: Placed,
}

impl World {
    fn new(ready: u64, cpu: u8) -> World {
        let placed = placed(ready, cpu);
        let rules = Rules::under_lock();
        clear_kicks();
        let saved_poll_ns = halt_poll_stats().0;
        set_halt_poll_ns(0);
        World {
            rules,
            saved_poll_ns,
            saved_idle_cb: swap_idle_callback_for_test(0),
            saved_streak: crate::executor::swap_idle_streak_for_test(0),
            _placed: placed,
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        set_halt_poll_ns(self.saved_poll_ns);
        swap_idle_callback_for_test(self.saved_idle_cb);
        crate::executor::swap_idle_streak_for_test(self.saved_streak);
        crate::arch::set_halt_hook_for_test(None);
        clear_kicks();
        // `rules` and then the placement fixture put the rest back.
    }
}

/// The per-CPU kick latches a test may leave set.
fn clear_kicks() {
    IDLE_KICK_PENDING.store(0, O::SeqCst);
    for k in WEAK_KICK.iter().chain(WEAK_WAITING.iter()) {
        k.0.store(0, O::SeqCst);
    }
}

fn task_num(cpu: usize) -> usize {
    GLOBAL_RUNTIME.force(cpu).lock().task_num()
}

// ── one poll ───────────────────────────────────────────────────────────────

#[test]
fn una_tarea_lista_se_sondea_una_vez_y_si_termina_se_suelta() {
    let _w = World::new(0b1, 0);
    let l = log();
    spawn_task(stopper(&l, "t"), None, Some(0), None);
    let (polled, _, _) = crate::executor::sched_stats();
    run_no_halt(0);
    assert_eq!(entries(&l), [("t", 0)]);
    assert_eq!(crate::executor::sched_stats().0, polled + 1);
    // Finished: dropped, so never handed out again.
    let rt = GLOBAL_RUNTIME.force(0).lock();
    assert!(rt.task_collection.take_task().is_none());
}

#[test]
fn una_tarea_que_cede_vuelve_a_la_cola_y_se_sondea_otra_vez() {
    let _w = World::new(0b1, 0);
    let l = log();
    let l2 = l.clone();
    let mut polls = 0;
    spawn_task(
        core::future::poll_fn(move |cx| {
            polls += 1;
            l2.lock().unwrap().push(("yield", polls));
            if polls == 1 {
                // Still runnable: it asked for the CPU again.
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            stop();
            Poll::Ready(())
        }),
        None,
        Some(0),
        None,
    );
    run_no_halt(0);
    assert_eq!(entries(&l), [("yield", 1), ("yield", 2)]);
}

#[test]
fn una_tarea_bloqueada_no_se_vuelve_a_sondear_hasta_que_la_despiertan() {
    let _w = World::new(0b1, 0);
    let l = log();
    let w = Arc::new(Mutex::new(None));
    spawn_task(sleeper(&l, "s", &w, true), None, Some(0), None);
    run_no_halt(0);
    assert!(entries(&l).is_empty(), "first poll parks");
    // Nothing to run: the loop halts, and the "interrupt" wakes it.
    let w2 = w.clone();
    run_on(0, 1, move |_| {
        w2.lock().unwrap().as_ref().unwrap().0.wake_by_ref()
    });
    assert_eq!(entries(&l), [("s", 0)]);
}

// ── the idle path ──────────────────────────────────────────────────────────

#[test]
fn una_cpu_sin_trabajo_se_para_y_lo_que_llega_la_despierta() {
    let _w = World::new(0b1, 0);
    let l = log();
    let l2 = l.clone();
    run_on(0, 1, move |_| {
        assert!(cpu_is_sleeping(0), "published asleep across the halt");
        assert!(
            !crate::arch::intr_get(),
            "and halted with interrupts masked"
        );
        spawn_task(stopper(&l2, "late"), None, Some(0), None);
    });
    assert_eq!(entries(&l), [("late", 0)]);
    assert!(!cpu_is_sleeping(0), "awake again after the halt");
    assert!(crate::arch::intr_get(), "interrupts put back as found");
}

static CALLBACK_SPAWNS: AtomicU64 = AtomicU64::new(0);
static CALLBACK_SAYS: AtomicBool = AtomicBool::new(false);
static CALLBACK_LOG: Mutex<Option<Log>> = Mutex::new(None);

fn idle_callback() -> bool {
    if CALLBACK_SPAWNS.fetch_add(1, O::SeqCst) == 0 {
        let l = CALLBACK_LOG.lock().unwrap().clone().unwrap();
        spawn_task(stopper(&l, "from callback"), None, Some(here()), None);
    }
    CALLBACK_SAYS.load(O::SeqCst)
}

#[test]
fn el_trabajo_del_callback_de_reposo_evita_la_parada() {
    let _w = World::new(0b1, 0);
    for says in [true, false] {
        let l = log();
        *CALLBACK_LOG.lock().unwrap() = Some(l.clone());
        CALLBACK_SPAWNS.store(0, O::SeqCst);
        CALLBACK_SAYS.store(says, O::SeqCst);
        set_idle_callback(idle_callback);
        // Progress or not, the task it queued is seen before any halt: by
        // the next pass, or by the recheck with the CPU published asleep.
        run_no_halt(0);
        assert_eq!(
            entries(&l),
            [("from callback", 0)],
            "callback said {}",
            says
        );
        swap_idle_callback_for_test(0);
    }
}

#[test]
fn el_detector_de_despertares_perdidos_cuenta_las_paradas_con_tareas_aparcadas() {
    let _w = World::new(0b1, 0);
    let l = log();
    // A task parked for good: tasks exist, nothing runnable.
    let w = Arc::new(Mutex::new(None));
    spawn_task(sleeper(&l, "never", &w, true), None, Some(0), None);
    run_no_halt(0);
    let l2 = l.clone();
    run_on(0, 760, move |n| {
        if n == 760 {
            spawn_task(stopper(&l2, "end"), None, Some(0), None);
        }
    });
    let streak = crate::executor::swap_idle_streak_for_test(0);
    assert_eq!(entries(&l), [("end", 0)]);
    // 759 idle passes counted; the poll that ended the loop reset it.
    assert_eq!(streak, 0, "a real poll resets the streak");
}

#[test]
fn una_cpu_vacia_roba_trabajo_de_otra() {
    let _w = World::new(0b11, 0);
    let l = log();
    spawn_task(stopper(&l, "stolen"), None, Some(1), None);
    let (_, _, ok, ..) = sched_steal_stats();
    run_no_halt(0);
    assert_eq!(entries(&l), [("stolen", 0)]);
    assert_eq!(sched_steal_stats().2, ok + 1);
}

#[test]
fn con_la_regla_4_un_barrido_aplazado_nunca_acaba_en_parada() {
    let w = World::new(0b11, 0);
    set_eclipse_rules(false, false, false, true);
    // Four failed scans: the next pass lets one go by.
    for _ in 0..4 {
        crate::eclipse_rules::note_steal(0, false);
    }
    let l = log();
    spawn_task(stopper(&l, "found"), None, Some(1), None);
    let skipped = crate::eclipse_rules::eclipse_rule_stats().2;
    // The skipped pass reaches the halt branch, which scans once more
    // instead of halting: the task on CPU 1 is found without a halt.
    run_no_halt(0);
    assert_eq!(entries(&l), [("found", 0)]);
    assert_eq!(crate::eclipse_rules::eclipse_rule_stats().2, skipped + 1);
    drop(w);
}

#[test]
fn con_la_regla_4_un_barrido_que_encuentra_algo_restablece_el_presupuesto() {
    let _w = World::new(0b11, 0);
    set_eclipse_rules(false, false, false, true);
    let l = log();
    spawn_task(stopper(&l, "found"), None, Some(1), None);
    run_no_halt(0);
    assert_eq!(entries(&l), [("found", 0)]);
    // Nothing left anywhere: scans fail, then the CPU halts.
    let l2 = l.clone();
    run_on(0, 1, move |_| {
        spawn_task(stopper(&l2, "end"), None, Some(0), None)
    });
    assert_eq!(entries(&l), [("found", 0), ("end", 0)]);
}

#[test]
fn una_peticion_de_rescate_sin_nada_que_rescatar_se_cuenta_vacia() {
    let _w = World::new(0b11, 0);
    let l = log();
    spawn_task(stopper(&l, "own"), None, Some(0), None);
    note_rescue_kick(0);
    let (_, taken, empty) = sched_rescue_kick_stats();
    run_no_halt(0);
    let (_, taken2, empty2) = sched_rescue_kick_stats();
    assert_eq!((taken2, empty2), (taken + 1, empty + 1));
    assert_eq!(entries(&l), [("own", 0)]);
}

#[test]
fn una_tarea_anclada_fuera_de_su_cola_se_muda_a_la_cpu_que_la_corre() {
    let _w = World::new(0b11, 0);
    let l = log();
    let w = Arc::new(Mutex::new(None));
    // Born on CPU 1, allowed on CPU 0 only.
    spawn_task(
        sleeper(&l, "pinned", &w, false),
        None,
        Some(1),
        Some(Arc::new(AtomicU64::new(0b1))),
    );
    let moved = sched_tasks_moved();
    run_no_halt(0);
    assert_eq!(sched_tasks_moved(), moved + 1);
    assert_eq!((task_num(0), task_num(1)), (1, 0), "it lives on CPU 0 now");
    // Its next wake lands on CPU 0's queue.
    w.lock().unwrap().as_ref().unwrap().0.wake_by_ref();
    run_no_halt(0);
    assert_eq!(entries(&l), [("pinned", 0)]);
}

// ── sync wakes and `SCHED=eclipse` rule 1 ──────────────────────────────────

/// A sleeper parked on CPU 1, and its waker.
fn parked_on_1(l: &Log, finish: bool) -> Arc<Mutex<Option<(Waker, u64)>>> {
    let w = Arc::new(Mutex::new(None));
    spawn_task(sleeper(l, "woken", &w, finish), None, Some(1), None);
    run_no_halt(1);
    assert!(w.lock().unwrap().is_some());
    w
}

#[test]
fn lo_que_despierta_una_tarea_que_se_bloquea_se_sondea_en_su_cpu() {
    let w = World::new(0b11, 0);
    let l = log();
    let b = parked_on_1(&l, true);
    spawn_task(waker_of(&l, &b, |_| {}, false), None, Some(0), None);
    let (taken, _) = crate::sync_wake::sync_wake_stats();
    run_no_halt(0);
    assert_eq!(
        entries(&l),
        [("waker", 0), ("woken", 0)],
        "B ran where A blocked"
    );
    assert_eq!(crate::sync_wake::sync_wake_stats().0, taken + 1);
    // CPU 1 was busy, not halted: a resched request, maybe an IPI; never
    // anything on CPU 0's behalf.
    assert!(w.rules.ipis().iter().all(|&c| c == 1));
}

#[test]
fn con_el_dueno_parado_no_hay_toma_sincrona_y_el_dueno_recibe_el_aviso() {
    let w = World::new(0b11, 0);
    let l = log();
    let b = parked_on_1(&l, true);
    w.rules.sleeping(0b10);
    spawn_task(waker_of(&l, &b, |_| {}, false), None, Some(0), None);
    let l2 = l.clone();
    w.rules.ipis();
    let (taken, _) = crate::sync_wake::sync_wake_stats();
    run_no_halt(0);
    // No sync pick: CPU 1 was sent the wake and runs B itself, unless
    // another CPU with nothing to do steals it first -- which CPU 0 does.
    assert_eq!(crate::sync_wake::sync_wake_stats().0, taken);
    assert_eq!(w.rules.ipis(), [1], "CPU 1 was kicked");
    assert_eq!(entries(&l), [("waker", 0), ("woken", 0)]);
}

/// Rule 1 on, with A (whatever its id) trusted to block right after its
/// wakes.
fn trust_me(id: u64) {
    crate::eclipse_rules::set_sync_score_for_test(0, id, u8::MAX);
}

#[test]
fn la_regla_1_se_queda_el_despertar_de_un_dueno_parado_y_toma_la_tarea() {
    let w = World::new(0b11, 0);
    let l = log();
    let b = parked_on_1(&l, true);
    w.rules.sleeping(0b10);
    w.rules.ipis(); // what the setup sent
    set_eclipse_rules(true, false, false, false);
    crate::eclipse_rules::skip_controls_for_test(0);
    spawn_task(waker_of(&l, &b, trust_me, false), None, Some(0), None);
    run_no_halt(0);
    assert_eq!(entries(&l), [("waker", 0), ("woken", 0)]);
    assert!(w.rules.ipis().is_empty(), "the halted CPU was never woken");
    let (_, _, _, kept, late, _, _) = crate::eclipse_rules::eclipse_rule_stats();
    assert_eq!((kept, late), (1, 0));
}

#[test]
fn la_regla_1_envia_tarde_lo_guardado_si_la_tarea_ya_no_se_puede_tomar() {
    let w = World::new(0b11, 0);
    let l = log();
    let b = parked_on_1(&l, true);
    w.rules.sleeping(0b10);
    w.rules.ipis(); // what the setup sent
    set_eclipse_rules(true, false, false, false);
    crate::eclipse_rules::skip_controls_for_test(0);
    spawn_task(waker_of(&l, &b, trust_me, false), None, Some(0), None);
    // CPU 1's runtime is busy: the sync pick (a try_lock) misses.
    let busy = GLOBAL_RUNTIME.force(1).lock();
    let l2 = l.clone();
    run_on(0, 1, move |_| {
        spawn_task(stopper(&l2, "end"), None, Some(0), None)
    });
    drop(busy);
    assert_eq!(entries(&l), [("waker", 0), ("end", 0)]);
    assert_eq!(
        w.rules.ipis().iter().filter(|&&c| c == 1).count(),
        1,
        "the kept wake was sent after all, once"
    );
    let (_, _, _, kept, late, _, _) = crate::eclipse_rules::eclipse_rule_stats();
    assert_eq!((kept, late), (1, 1));
}

#[test]
fn la_regla_1_envia_enseguida_lo_guardado_si_quien_desperto_no_se_bloquea() {
    let w = World::new(0b11, 0);
    let l = log();
    let b = parked_on_1(&l, true);
    w.rules.sleeping(0b10);
    w.rules.ipis(); // what the setup sent
    set_eclipse_rules(true, false, false, false);
    crate::eclipse_rules::skip_controls_for_test(0);
    // A wakes B and stays runnable (yields).
    spawn_task(waker_of(&l, &b, trust_me, true), None, Some(0), None);
    run_no_halt(0);
    assert_eq!(entries(&l), [("waker", 0), ("waker again", 0)]);
    assert_eq!(w.rules.ipis(), [1]);
    assert_eq!(crate::eclipse_rules::eclipse_rule_stats().4, 1);
}

#[test]
fn una_pareja_que_se_despierta_una_y_otra_vez_acaba_en_la_misma_cpu() {
    let _w = World::new(0b11, 0);
    let l = log();
    let b = parked_on_1(&l, false);
    set_eclipse_rules(false, true, false, false);
    crate::eclipse_rules::skip_controls_for_test(0);
    let b_id = b.lock().unwrap().as_ref().unwrap().1;
    // Three sync takes of B on CPU 0 already counted: this one moves it.
    for _ in 0..(crate::eclipse_rules::JOIN_AFTER - 1) {
        crate::eclipse_rules::join_partner_due(0, b_id, true);
    }
    let joined = sched_tasks_joined();
    spawn_task(waker_of(&l, &b, |_| {}, false), None, Some(0), None);
    run_no_halt(0);
    assert_eq!(entries(&l), [("waker", 0), ("woken", 0)]);
    assert_eq!(sched_tasks_joined(), joined + 1);
    // A (blocked) and B both live on CPU 0 now.
    assert_eq!((task_num(0), task_num(1)), (2, 0));
}

// ── rule 3: frames parked here ─────────────────────────────────────────────

#[test]
fn la_regla_3_aplaza_el_turno_de_marcos_que_no_encuentran_nada() {
    let w = World::new(0b1, 0);
    w.rules.with_timer();
    set_eclipse_rules(false, false, true, false);
    // One frame parked on this CPU, that only "goes on" (no kick).
    {
        let mut rt = GLOBAL_RUNTIME.force(0).lock();
        let frame = Arc::new(Executor::new(rt.task_collection.clone()));
        frame.mark_weak();
        rt.weak_executors.push(Some(frame));
    }
    // Its last ten turns found nothing.
    for _ in 0..10 {
        crate::eclipse_rules::note_weak_turn(0, false);
    }
    let l = log();
    let l2 = l.clone();
    let deferred = crate::eclipse_rules::eclipse_rule_stats().1;
    let (halts, _) = weak_halt_stats();
    run_on(0, 1, move |_| {
        spawn_task(stopper(&l2, "end"), None, Some(0), None)
    });
    assert_eq!(entries(&l), [("end", 0)]);
    assert_eq!(crate::eclipse_rules::eclipse_rule_stats().1, deferred + 1);
    assert_eq!(
        w.rules.armed(),
        [crate::eclipse_rules::WEAK_HALT_MAX_NS.min(crate::eclipse_rules::WEAK_HALT_MIN_NS << 2)],
        "halted with the timer for the frames' turn"
    );
    assert_eq!(weak_halt_stats().0, halts + 1);
    GLOBAL_RUNTIME.force(0).lock().weak_executors.clear();
}

// ── what the rules learn from a halt ───────────────────────────────────────

/// Running between halts takes 5 ms on this clock.
fn busy_5ms() -> bool {
    crate::eclipse_rules::state_tests::advance_clock(5_000_000);
    false
}

#[test]
fn una_parada_ensena_a_las_reglas_2_y_de_reposo() {
    let _w = World::new(0b1, 0);
    set_eclipse_rules(false, true, false, false);
    crate::eclipse_rules::set_idle_rule(true);
    set_idle_callback(busy_5ms);
    let l = log();
    let l2 = l.clone();
    // Each halt lasts 5 ms too: half the time halted.
    run_on(0, 3, move |n| {
        crate::eclipse_rules::state_tests::advance_clock(5_000_000);
        if n == 3 {
            spawn_task(stopper(&l2, "end"), None, Some(0), None);
        }
    });
    assert_eq!(entries(&l), [("end", 0)]);
    // The first halt starts the clock; the second and the third each close
    // a 10 ms period half halted: 500 permille, folded twice.
    let half = crate::eclipse_rules::busy_avg_next(0, 500);
    assert_eq!(
        crate::eclipse_rules::busy_for_test(0),
        crate::eclipse_rules::busy_avg_next(half, 500)
    );
    // Long halts with no poll window: polling would not have paid.
    assert!(crate::eclipse_rules::idle_score_for_test(0) < 128);
}

// ── turns for frames parked on this CPU ────────────────────────────────────
//
// On the machine a weak turn is a switch to the runtime, which resumes the
// parked frames and comes back. On the host `sched_yield` finds no current
// executor in the runtime and returns at once: the turn is given and
// nothing is resumed, which is what a turn that frees nothing looks like.

/// A task that yields `n` times, noting the weak turns given so far before
/// each poll, then ends the loop.
fn yielder(n: usize, turns: &Arc<Mutex<Vec<u64>>>) -> impl Future<Output = ()> + Send + 'static {
    let turns = turns.clone();
    let mut polls = 0;
    core::future::poll_fn(move |cx| {
        turns.lock().unwrap().push(crate::executor::sched_stats().2);
        polls += 1;
        if polls > n {
            stop();
            return Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    })
}

/// What is checked is the promise, not the cadence (which may become a
/// measure of time): a frame parked on a CPU whose queue never drains still
/// gets turns, and turns that free nothing come further apart.
#[test]
fn un_marco_aparcado_recibe_turnos_aunque_la_cola_no_se_vacie_y_se_espacian_si_no_sirven() {
    let _w = World::new(0b1, 0);
    publish_weak_waiting(1);
    let turns = Arc::new(Mutex::new(Vec::new()));
    spawn_task(yielder(200, &turns), None, Some(0), None);
    let start = crate::executor::sched_stats().2;
    run_no_halt(0);
    let seen: Vec<u64> = turns.lock().unwrap().iter().map(|t| t - start).collect();
    let at = |n: u64| seen.iter().position(|&t| t == n);
    let (Some(first), Some(second), Some(third)) = (at(1), at(2), at(3)) else {
        panic!(
            "a frame parked beside a busy queue was starved: {:?}",
            seen.last()
        );
    };
    assert!(first > 0, "the queue's own task goes first");
    assert!(
        third - second > second - first,
        "barren turns are spaced out"
    );
}

#[test]
fn un_turno_pedido_se_da_enseguida_si_nadie_espera_despertado() {
    let _w = World::new(0b1, 0);
    publish_weak_waiting(1);
    let turns = Arc::new(Mutex::new(Vec::new()));
    spawn_task(yielder(2, &turns), None, Some(0), None);
    let start = crate::executor::sched_stats().2;
    // The task is new (woken), so the kick waits for it first; a kick
    // with nothing woken goes at once.
    kick_weak_turn(0);
    run_no_halt(0);
    let seen: Vec<u64> = turns.lock().unwrap().iter().map(|t| t - start).collect();
    assert_eq!(
        seen.last(),
        Some(&1),
        "the asked-for turn was given: {:?}",
        seen
    );
    assert!(!weak_kick_pending(), "and the request taken");
}

/// One frame parked on CPU 0 that only "goes on", or waits for a kick.
fn park_frame(waits_kick: bool) {
    let mut rt = GLOBAL_RUNTIME.force(0).lock();
    let frame = Arc::new(Executor::new(rt.task_collection.clone()));
    frame.mark_weak();
    frame.set_waits_kick(waits_kick);
    rt.weak_executors.push(Some(frame));
}

#[test]
fn con_la_regla_3_una_cpu_deja_de_dar_turnos_vacios_y_se_para() {
    let w = World::new(0b1, 0);
    w.rules.with_timer();
    set_eclipse_rules(false, false, true, false);
    crate::eclipse_rules::set_owed_rule(true);
    park_frame(false);
    let (_, yields, _) = crate::executor::sched_stats();
    let empty = crate::eclipse_rules::eclipse_rule_stats().0;
    let l = log();
    let l2 = l.clone();
    run_on(0, 2, move |n| {
        if n == 2 {
            spawn_task(stopper(&l2, "end"), None, Some(0), None);
        }
    });
    assert_eq!(entries(&l), [("end", 0)]);
    let (_, yields2, _) = crate::executor::sched_stats();
    // Eight free turns, then a halt with the timer; the halt owes one turn,
    // given, then the next halt.
    assert_eq!(
        yields2 - yields,
        crate::eclipse_rules::WEAK_FREE_TURNS as u64 + 1
    );
    assert_eq!(
        crate::eclipse_rules::eclipse_rule_stats().0 - empty,
        crate::eclipse_rules::WEAK_FREE_TURNS as u64 + 1
    );
    assert_eq!(
        crate::eclipse_rules::owed_turn_stats().0,
        1,
        "the owed turn was learned from"
    );
    assert_eq!(w.rules.armed().len(), 2, "each halt had its timer");
    GLOBAL_RUNTIME.force(0).lock().weak_executors.clear();
}

#[test]
fn un_marco_que_espera_un_aviso_deja_parar_la_cpu() {
    let _w = World::new(0b1, 0);
    let saved = weak_halt_enabled();
    set_weak_halt(true);
    park_frame(true);
    let (_, yields, _) = crate::executor::sched_stats();
    let l = log();
    let l2 = l.clone();
    run_on(0, 2, move |n| {
        if n == 2 {
            spawn_task(stopper(&l2, "end"), None, Some(0), None);
        }
    });
    set_weak_halt(saved);
    assert_eq!(entries(&l), [("end", 0)]);
    // No turn before the first halt; the one it owes after it.
    assert_eq!(crate::executor::sched_stats().1 - yields, 1);
    GLOBAL_RUNTIME.force(0).lock().weak_executors.clear();
}

#[test]
fn un_aviso_para_un_marco_aparcado_evita_la_parada() {
    let _w = World::new(0b1, 0);
    set_weak_halt(true);
    park_frame(true);
    let (_, yields, _) = crate::executor::sched_stats();
    let l = log();
    let l2 = l.clone();
    // The kick arrives in the halt: the turn follows it, then the next halt.
    run_on(0, 2, move |n| {
        if n == 1 {
            kick_weak_turn(0);
        } else {
            spawn_task(stopper(&l2, "end"), None, Some(0), None);
        }
    });
    assert_eq!(entries(&l), [("end", 0)]);
    assert_eq!(
        crate::executor::sched_stats().1 - yields,
        1,
        "one turn: kick and owed together"
    );
    assert!(!weak_kick_pending());
    GLOBAL_RUNTIME.force(0).lock().weak_executors.clear();
}

// ── the idle poll ──────────────────────────────────────────────────────────

#[test]
fn lo_que_llega_durante_la_espera_activa_se_sirve_sin_parar() {
    let _w = World::new(0b1, 0);
    set_halt_poll_ns(u64::MAX);
    let l = log();
    let l2 = l.clone();
    let helper = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        spawn_task(stopper(&l2, "polled"), None, Some(0), None);
    });
    let (_, hits, _) = halt_poll_stats();
    run_no_halt(0);
    helper.join().unwrap();
    assert_eq!(entries(&l), [("polled", 0)]);
    assert_eq!(halt_poll_stats().1, hits + 1);
}

// ── a task set aside, and a stack overflow ─────────────────────────────────

#[test]
fn una_tarea_apartada_por_otra_avisa_a_una_cpu_ociosa() {
    let w = World::new(0b11, 0);
    w.rules.sleeping(0b10);
    let l = log();
    let turns = Arc::new(Mutex::new(Vec::new()));
    // X yields once; Y, woken meanwhile, goes ahead of it.
    spawn_task(yielder(1, &turns), None, Some(0), None);
    spawn_task(stopper(&l, "y"), None, Some(0), None);
    w.rules.ipis();
    let kicks = idle_backlog_kick_stats();
    run_no_halt(0);
    if entries(&l).len() == 1 && turns.lock().unwrap().len() == 1 {
        // Y was picked over X, which waits for a CPU: the idle CPU 1 is
        // told to come and take it.
        assert_eq!(idle_backlog_kick_stats(), kicks + 1);
        assert_eq!(w.rules.ipis(), [1]);
    }
}

#[test]
fn un_desbordamiento_de_la_pila_de_la_corrutina_para_la_maquina() {
    let _w = World::new(0b1, 0);
    static SAVED: AtomicU64 = AtomicU64::new(0);
    spawn_task(
        core::future::poll_fn(|_| {
            let base = RUNNING.with(|r| r.borrow().as_ref().unwrap().stack_base());
            let word = (base - 8) as *mut u64;
            // The first word an overflow smashes: the top of the guard band.
            unsafe {
                SAVED.store(word.read_volatile(), O::SeqCst);
                word.write_volatile(0);
            }
            Poll::<()>::Pending
        }),
        None,
        Some(0),
        None,
    );
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_no_halt(0)));
    let message = r.expect_err("an overflow must stop the loop");
    let text = message
        .downcast_ref::<std::string::String>()
        .cloned()
        .unwrap_or_default();
    assert!(text.contains("COROUTINE STACK OVERFLOW"), "{}", text);
    // Put the band back so the stack can be retired, and the thread as found.
    let executor = RUNNING.with(|r| r.borrow_mut().take()).unwrap();
    unsafe { ((executor.stack_base() - 8) as *mut u64).write_volatile(SAVED.load(O::SeqCst)) };
    crate::arch::set_halt_hook_for_test(None);
    crate::arch::set_cpu_id_for_test(0);
}

// ── where a task is born, with rule 2 ──────────────────────────────────────

#[test]
fn con_la_regla_2_un_nacimiento_va_al_nucleo_fisico_menos_ocupado() {
    let _w = World::new(0b111, 0);
    for cpu in 1..3 {
        drop(GLOBAL_RUNTIME.force(cpu).lock());
    }
    let busy = |c: [u32; 3]| {
        for (cpu, b) in c.iter().enumerate() {
            crate::eclipse_rules::set_busy_for_test(cpu, *b);
        }
    };
    busy([900, 100, 500]);
    // Rule 2 off: among equals, the lowest CPU.
    spawn_task(core::future::pending(), None, None, None);
    assert_eq!((task_num(0), task_num(1), task_num(2)), (1, 0, 0));

    set_eclipse_rules(false, true, false, false);
    crate::eclipse_rules::skip_controls_for_test(0);
    // CPU 0 is ahead by a task now; 1 and 2 tie, and CPU 1's core is idler.
    spawn_task(core::future::pending(), None, None, None);
    assert_eq!((task_num(0), task_num(1), task_num(2)), (1, 1, 0));

    // Hyperthreads: CPUs 1 and 2 share a core, busy 100 + 850 together,
    // more than CPU 0's 900 alone.
    set_smt_siblings(1, 0b100);
    set_smt_siblings(2, 0b010);
    assert_eq!(smt_siblings(1), 0b100);
    busy([900, 100, 850]);
    GLOBAL_RUNTIME.force(1).lock().task_collection = TaskCollection::new(1);
    GLOBAL_RUNTIME.force(0).lock().task_collection = TaskCollection::new(0);
    spawn_task(core::future::pending(), None, None, None);
    set_smt_siblings(1, 0);
    set_smt_siblings(2, 0);
    assert_eq!((task_num(0), task_num(1), task_num(2)), (1, 0, 0));
    assert_eq!(cpu_runnable(0), Some(1), "what placement sees on CPU 0");
}

// ── the small switches the kernel sets at boot ─────────────────────────────

fn idle_work_waiting() -> bool {
    true
}

#[test]
fn los_interruptores_del_arranque_hacen_lo_que_dicen() {
    let w = World::new(0b1, 0);
    // Hand-off hints kept for every pick.
    let saved = handoff_enabled();
    set_handoff(true);
    assert!(handoff_enabled());
    let _ = handoff_stats();
    set_handoff(saved);

    // Idle work cuts the poll short: it is the idle callback's turn.
    let saved_hook = swap_idle_work_hook_for_test(0);
    assert!(!idle_work_pending());
    set_idle_work_hook(idle_work_waiting);
    assert!(idle_work_pending());
    set_halt_poll_ns(1_000_000);
    set_halt_poll_fit(false);
    assert_eq!(
        halt_poll_fit_stats().1,
        1_000_000,
        "unfitted: the whole window"
    );
    let (_, _, misses) = halt_poll_stats();
    assert!(!halt_poll(0, || false, idle_work_pending));
    assert_eq!(halt_poll_stats().2, misses + 1);
    assert!(
        !current_cpu_halt_polling(),
        "the poll bit is cleared on the way out"
    );
    set_halt_poll_fit(true);
    swap_idle_work_hook_for_test(saved_hook);

    // No clock: no poll.
    w.rules.no_clock();
    assert!(!halt_poll(0, || true, || false));
    assert!(!halt_poll(MAX_CORE_NUM, || true, || false));

    // A timeout tick with no executor running on this CPU parks nothing.
    handle_timeout();
    sched_yield_until_kicked();
    assert!(crate::arch::intr_get());
}

/// A kick for a wait that is already over (nobody parked here), on a CPU
/// whose queue never drains: it used to stay set, and `turn_owed_here`
/// kept a vCPU out of its guest for good.
#[test]
fn un_aviso_sin_marcos_aparcados_no_queda_debido_con_la_cola_llena() {
    let _w = World::new(0b1, 0);
    publish_weak_waiting(0);
    let owed = Arc::new(Mutex::new(Vec::new()));
    let o = owed.clone();
    let mut polls = 0;
    kick_weak_turn(0);
    assert!(!turn_owed_here(), "nothing parked: no turn is owed");
    spawn_task(
        core::future::poll_fn(move |cx| {
            o.lock().unwrap().push(turn_owed_here());
            polls += 1;
            if polls > 50 {
                stop();
                return Poll::Ready(());
            }
            cx.waker().wake_by_ref();
            Poll::Pending
        }),
        None,
        Some(0),
        None,
    );
    run_no_halt(0);
    let seen = owed.lock().unwrap().clone();
    assert!(
        seen.iter().all(|&b| !b),
        "a stale kick stayed owed: {:?}",
        seen
    );
    assert!(!weak_kick_pending(), "and the run loop dropped it");
}

/// Rule 1: the poll keeps A's wake from halted CPU 1, then wakes B on busy
/// CPU 2 and blocks. The sync pick takes B (the hint names the last wake),
/// so CPU 1 is still owed its interrupt: it used to sleep on with A.
#[test]
fn la_regla_1_envia_lo_guardado_si_la_toma_sincrona_es_de_otra_cpu() {
    let w = World::new(0b111, 0);
    let l = log();
    let a = parked_on_1(&l, true);
    let b = Arc::new(Mutex::new(None));
    spawn_task(sleeper(&l, "b", &b, true), None, Some(2), None);
    run_no_halt(2);
    w.rules.sleeping(0b010);
    w.rules.ipis(); // what the setup sent
    set_eclipse_rules(true, false, false, false);
    crate::eclipse_rules::skip_controls_for_test(0);
    let l2 = l.clone();
    spawn_task(
        core::future::poll_fn(move |_| {
            l2.lock().unwrap().push(("waker", here()));
            trust_me(my_id());
            a.lock().unwrap().as_ref().unwrap().0.wake_by_ref();
            b.lock().unwrap().as_ref().unwrap().0.wake_by_ref();
            Poll::<()>::Pending
        }),
        None,
        Some(0),
        None,
    );
    run_no_halt(0);
    assert_eq!(entries(&l), [("waker", 0), ("b", 0)], "B was the sync pick");
    assert!(
        w.rules.ipis().contains(&1),
        "the halted CPU 1 was sent the wake it was kept from"
    );
    let (_, _, _, kept, late, _, _) = crate::eclipse_rules::eclipse_rule_stats();
    assert_eq!((kept, late), (1, 1));
}

/// Idle work that takes a second the first time it is asked, then none.
static LONG_IDLE_WORK: AtomicU64 = AtomicU64::new(0);
fn long_idle_work_once() -> bool {
    if LONG_IDLE_WORK.fetch_add(1, O::SeqCst) == 0 {
        crate::eclipse_rules::state_tests::advance_clock(1_000_000_000);
        return true;
    }
    false
}

/// Rule 3's timer is one-shot: once its deadline has passed without a
/// halt (the CPU found other work), the next halt arms it again instead of
/// sleeping on a timer that already fired.
#[test]
fn con_la_regla_3_un_temporizador_ya_vencido_se_vuelve_a_armar() {
    let w = World::new(0b1, 0);
    w.rules.with_timer();
    set_eclipse_rules(false, false, true, false);
    park_frame(false);
    for _ in 0..10 {
        crate::eclipse_rules::note_weak_turn(0, false);
    }
    LONG_IDLE_WORK.store(0, O::SeqCst);
    set_idle_callback(long_idle_work_once);
    w.rules.armed();
    let l = log();
    let l2 = l.clone();
    run_on(0, 1, move |_| {
        spawn_task(stopper(&l2, "end"), None, Some(0), None)
    });
    assert_eq!(entries(&l), [("end", 0)]);
    assert_eq!(
        w.rules.armed().len(),
        2,
        "armed for the first look, and again after its deadline passed"
    );
    GLOBAL_RUNTIME.force(0).lock().weak_executors.clear();
}

/// After a long halt the frames are owed a turn, and the cadence finds
/// them overdue too: one turn, not one for each.
#[test]
fn tras_una_parada_larga_los_marcos_reciben_un_solo_turno() {
    let _w = World::new(0b1, 0);
    let saved = weak_halt_enabled();
    set_weak_halt(true);
    park_frame(true);
    publish_weak_waiting(1);
    let (_, yields, turns) = crate::executor::sched_stats();
    let l = log();
    let l2 = l.clone();
    run_on(0, 2, move |n| {
        if n == 1 {
            crate::eclipse_rules::state_tests::advance_clock(1_000_000_000);
        } else {
            spawn_task(stopper(&l2, "end"), None, Some(0), None);
        }
    });
    set_weak_halt(saved);
    assert_eq!(entries(&l), [("end", 0)]);
    let (_, yields2, turns2) = crate::executor::sched_stats();
    assert_eq!(
        (yields2 - yields) + (turns2 - turns),
        1,
        "one turn after the halt"
    );
    GLOBAL_RUNTIME.force(0).lock().weak_executors.clear();
}
