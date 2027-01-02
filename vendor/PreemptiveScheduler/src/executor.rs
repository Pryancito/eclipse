use crate::context::{Context as ExecuterContext, ContextData};
use alloc::alloc::{Allocator, Global, Layout};
use core::pin::Pin;
use {
    alloc::boxed::Box,
    alloc::sync::Arc,
    core::task::{Context, Poll},
};

use crate::arch::executor_entry;
use crate::task_collection::{Task, TaskCollection};
use crate::waker_page::WakerRef;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicUsize, Ordering};

#[derive(Debug, PartialEq, Eq)]
#[repr(u8)]
enum ExecutorState {
    STRONG,
    WEAK, // 执行完一次future后就需要被drop
    KILLED,
    UNUSED,
}

pub struct Executor {
    id: usize,
    task_collection: Arc<TaskCollection>,
    stack_base: usize,
    /// Bottom soft-guard region unmapped via [`set_stack_guard_hooks`].
    hard_guard_bottom: bool,
    /// Top guard (above usable stack) unmapped — catches a neighbour growing down.
    hard_guard_top: bool,
    pub context: ExecuterContext,
    #[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
    context_data: core::cell::UnsafeCell<ContextData>,
    /// Read by fault attribution on peer CPUs while this executor is polling.
    task_id: AtomicUsize,
    state: AtomicU8,
    /// The task checked out for the poll currently in flight, with its waker.
    /// The panic-containment path needs to name — and retire — the future that
    /// was running when a fault hit this executor's stack, and `task_id` alone
    /// cannot do that.
    ///
    /// Raw pointers rather than `Arc` clones on purpose: this is the hot poll
    /// path, where the surrounding code goes out of its way to avoid refcount
    /// round-trips (see `Task::waker`'s doc). Both are set immediately before
    /// `Task::poll` and cleared immediately after, and the `Arc`s they borrow
    /// from are live locals of `run` across that whole window — including while
    /// the poll is parked by preemption. Observers may test whether a poll is
    /// active, but only [`Executor::abandon_current_task`] dereferences them,
    /// from a fault inside that poll on this same CPU. Publishing the task
    /// pointer last makes its acquire load also publish the matching waker.
    current_task: AtomicPtr<Task>,
    current_waker: AtomicPtr<WakerRef>,
    /// A shared-reference entry point still permits only one polling loop.
    /// Context switches resume that loop rather than entering `run` again.
    run_started: AtomicBool,
    scheduler_critical: AtomicBool,
    /// A weak loop can return under a user root. Keep its owner alive until the
    /// runtime releases this executor after switching back to its kernel root.
    return_cr3_pin: spin::Mutex<Option<(Arc<Task>, usize)>>,
    /// Set when this executor's coroutine stack was abandoned mid-poll (see
    /// [`Executor::abandon_current_task`]). Separate from `state` because it is
    /// written through a shared `&Executor` while the runtime still holds its
    /// `Arc`, and because it must survive the `WEAK` transition that
    /// `downgrade_strong_executor` performs afterwards.
    abandoned: AtomicBool,
    /// Forces the runtime to REPLACE this executor instead of resuming it.
    ///
    /// Set by [`abandon_idle_executor`](Self::abandon_idle_executor): a fault
    /// taken between polls has no task to blame, so `task_id` is already 0 and
    /// `is_running_future()` would say "nothing in flight, just resume it" —
    /// straight back onto the faulting instruction on a corrupt stack. This
    /// flag makes the runtime take the replace path instead.
    force_replace: AtomicBool,
    /// [null-exec guard] Resume-ownership latch. See [`ResumeClaim`].
    resume_claim: ResumeClaim,
    /// The poll frozen on this executor has nothing to do until its CPU is
    /// kicked: set by the frame itself as it parks
    /// (`runtime::sched_yield_until_kicked`), cleared by it when it is taken
    /// up again. A CPU whose parked frames all say so may halt.
    waits_kick: AtomicBool,
    /// Nanoseconds the polls of this executor spent parked mid-poll
    /// (`runtime::park_current`), since it was made. A poll is frozen on the
    /// executor it started on and taken up on it again, so the difference
    /// of two reads around one poll is the time that poll was not running:
    /// the CPU ran others meanwhile, or halted, and counted that itself.
    parked_ns: core::sync::atomic::AtomicU64,
}

/// An `Executor` with no stack behind it, for the tests that only read or
/// write its shared metadata.
///
/// `Executor::new` is not callable on the host at all -- it allocates a 2.6 MiB
/// stack and `init_stack_and_context` reads `cr3`, a privileged instruction
/// that SIGSEGVs a user-mode test process -- so this literal is the only seam
/// through which the observers and the containment latches can be exercised.
/// `ManuallyDrop` because `Drop for Executor` retires `stack_base - GUARD_SIZE`
/// into the real quarantine/pool machinery, and there is no stack here to
/// retire.
///
/// Module scope rather than inside one test module: [`executor_observer_tests`],
/// the sibling [`metadata_tests`] and `runtime::probe_tests` build one, and
/// the last of those is the reason it is `pub(crate)`: las dos puertas que
/// deciden si se vuelve a entrar en un marco parado (`executor_frame_resumable`
/// y `executor_stack_abandonable`) toman un `&Executor` y viven alli.
#[cfg(test)]
pub(crate) fn metadata_only_executor() -> core::mem::ManuallyDrop<Executor> {
    // No stack is allocated: these tests exercise shared metadata only,
    // and must not run the stack-retirement destructor.
    core::mem::ManuallyDrop::new(Executor {
        id: 0,
        task_collection: TaskCollection::new(0),
        stack_base: 0,
        hard_guard_bottom: false,
        hard_guard_top: false,
        context: ExecuterContext::default(),
        #[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
        context_data: core::cell::UnsafeCell::new(ContextData::default()),
        task_id: AtomicUsize::new(0),
        state: AtomicU8::new(ExecutorState::UNUSED as u8),
        current_task: AtomicPtr::new(core::ptr::null_mut()),
        current_waker: AtomicPtr::new(core::ptr::null_mut()),
        run_started: AtomicBool::new(false),
        scheduler_critical: AtomicBool::new(false),
        return_cr3_pin: spin::Mutex::new(None),
        abandoned: AtomicBool::new(false),
        force_replace: AtomicBool::new(false),
        resume_claim: ResumeClaim::new(),
        waits_kick: AtomicBool::new(false),
        parked_ns: core::sync::atomic::AtomicU64::new(0),
    })
}

/// Un ejecutor de mentira con la geometria de pila y las trabas que se le
/// digan, para los tests que viven FUERA de este modulo.
///
/// `runtime::probe_tests` prueba las dos puertas que toman un `&Executor`
/// (`executor_frame_resumable` y `executor_stack_abandonable`), y los campos
/// que esas puertas leen son privados de aqui. Esto es la unica forma de
/// armarlos sin abrir el `struct` a todo el crate.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct StubExecutor {
    /// Base de la pila usable. Las puertas leen `[base, base + STACK_SIZE)`,
    /// asi que detras tiene que haber memoria de verdad.
    pub(crate) stack_base: usize,
    /// Con guarda dura `canary_intact()` contesta sin leer la banda.
    pub(crate) hard_guard_bottom: bool,
    /// Contabilidad del planificador en curso: cierra todo abandono.
    pub(crate) scheduler_critical: bool,
    /// El sp del marco parado que `executor_frame_resumable` va a mirar.
    pub(crate) parked_sp: Option<usize>,
}

#[cfg(test)]
impl StubExecutor {
    pub(crate) fn build(self) -> core::mem::ManuallyDrop<Executor> {
        let mut executor = metadata_only_executor();
        executor.stack_base = self.stack_base;
        executor.hard_guard_bottom = self.hard_guard_bottom;
        executor
            .scheduler_critical
            .store(self.scheduler_critical, Ordering::Release);
        if let Some(sp) = self.parked_sp {
            executor.context.set_context(sp);
        }
        executor
    }
}

/// Lo que los observadores y las trabas de contencion contestan sin pila
/// detras; ver las notas del modulo.
/// One lock for every test that touches this module's globals.
///
/// The stack pool, the two live-stack registries, the retired-stack table and
/// the spine are module statics, and each test module that empties one of them
/// used to have a `LOCK` of its own -- which serialises that module against
/// itself and against nothing else. `Executor::new` touches all of them in a
/// single call, so a test that calls it would have raced all four. One lock
/// for the lot, and the four modules take this one.
#[cfg(test)]
pub(crate) fn executor_globals_lock() -> std::sync::MutexGuard<'static, ()> {
    crate::evaluate_log_arguments_in_tests();
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Empty the stack pool, the overflow retention list and the retired-stack
/// table.
///
/// For a test that built an `Executor` and let it go: the block is retained in
/// coroutine-stack land on purpose (it must never go back to the shared
/// arena), so without this every test that creates one leaves a block behind
/// for the next to pick up, and a test about a FRESH block would get a pooled
/// one. The caller must hold [`executor_globals_lock`].
#[cfg(test)]
pub(crate) fn wipe_stack_pool_for_test() {
    use core::sync::atomic::Ordering;
    *RETIRED_STACKS.lock() = [RetiredStack::EMPTY; RETIRED_STACKS_CAP];
    RETIRED_OCCUPIED.store(0, Ordering::SeqCst);
    RETIRED_PENDING_CPUS.store(0, Ordering::SeqCst);
    RETIRED_SPILL.lock().clear();
    RETIRED_SPILLED.store(0, Ordering::SeqCst);
    CPUS_IN_USER.store(0, Ordering::SeqCst);
    CPUS_HALTED_IDLE.store(0, Ordering::SeqCst);
    for slot in STACK_POOL.iter() {
        slot.store(0, Ordering::SeqCst);
    }
    STACK_OVERFLOW.lock().clear();
}

/// What `Executor::new` builds, and what its stack looks like when it is
/// built, reused and retired; see the module docs.
/// The idle-loop hang detector's streak, for the run-loop tests.
#[cfg(test)]
pub(crate) fn swap_idle_streak_for_test(v: u64) -> u64 {
    IDLE_STREAK.swap(v, core::sync::atomic::Ordering::SeqCst)
}

#[cfg(test)]
mod birth_tests;

#[cfg(test)]
mod metadata_tests;

#[cfg(test)]
mod poison_bound_tests;

#[cfg(test)]
mod executor_observer_tests {
    use super::*;

    #[test]
    fn runtime_transitions_do_not_require_an_exclusive_executor_borrow() {
        let _: fn(&Executor) = Executor::run;
        let _: fn(&Executor) = Executor::mark_weak;
        let executor = metadata_only_executor();
        let shared: &Executor = &executor;
        assert!(!shared.killed());
        shared.mark_weak();
        assert_eq!(
            shared.state.load(Ordering::Acquire),
            ExecutorState::WEAK as u8
        );
        shared
            .state
            .store(ExecutorState::KILLED as u8, Ordering::Release);
        assert!(shared.killed());
    }

    #[test]
    fn peer_fault_attribution_can_observe_task_transitions_without_a_runtime_lock() {
        let executor = Arc::new(metadata_only_executor());
        let writer = executor.clone();
        let thread = std::thread::spawn(move || {
            for _ in 0..2_000 {
                writer.task_id.store(7, Ordering::Relaxed);
                writer.task_id.store(0, Ordering::Relaxed);
            }
        });
        for _ in 0..2_000 {
            assert!(matches!(executor.task_id(), 0 | 7));
            let _ = executor.is_running_future();
        }
        thread.join().unwrap();
        assert_eq!(executor.task_id(), 0);
    }

    #[test]
    fn shared_run_entry_rejects_a_second_polling_loop_before_touching_the_stack() {
        let executor = metadata_only_executor();
        assert!(!executor.run_started.swap(true, Ordering::AcqRel));
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| executor.run())).is_err());
    }

    #[test]
    fn scheduler_critical_guard_distinguishes_bookkeeping_from_poll_and_quiescence() {
        let executor = metadata_only_executor();
        assert!(!executor.is_scheduler_critical());
        {
            let critical = SchedulerCritical::new(&executor.scheduler_critical);
            assert!(executor.is_scheduler_critical());
            critical.set(false);
            assert!(!executor.is_scheduler_critical());
            critical.set(true);
            assert!(executor.is_scheduler_critical());
        }
        assert!(!executor.is_scheduler_critical());
    }

    #[test]
    fn lazy_address_space_pin_retains_the_original_owner_until_the_root_changes() {
        struct OwnerFuture(Arc<()>);
        impl core::future::Future for OwnerFuture {
            type Output = ();
            fn poll(
                self: core::pin::Pin<&mut Self>,
                _: &mut core::task::Context<'_>,
            ) -> core::task::Poll<()> {
                let _ = &self.0;
                core::task::Poll::Ready(())
            }
        }

        let owner = Arc::new(());
        let weak_owner = Arc::downgrade(&owner);
        let task = Arc::new(Task::new(OwnerFuture(owner.clone()), 0, None));
        let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
        assert!(task.poll(&mut cx).is_ready());
        let mut pin = None;
        retain_address_space_owner(&mut pin, &task, 0x1000);
        drop(task);
        drop(owner);

        let generic = Arc::new(Task::new(core::future::pending::<()>(), 0, None));
        let weak_generic = Arc::downgrade(&generic);
        retain_address_space_owner(&mut pin, &generic, 0x1000);
        drop(generic);
        assert!(weak_generic.upgrade().is_none());
        assert!(weak_owner.upgrade().is_some());

        let same_process = Arc::new(Task::new(
            OwnerFuture(weak_owner.upgrade().unwrap()),
            0,
            None,
        ));
        let weak_same_process = Arc::downgrade(&same_process);
        retain_address_space_owner(&mut pin, &same_process, 0x1000);
        drop(same_process);
        assert!(weak_same_process.upgrade().is_none());
        assert!(weak_owner.upgrade().is_some());

        let next_owner = Arc::new(());
        let weak_next_owner = Arc::downgrade(&next_owner);
        let next = Arc::new(Task::new(OwnerFuture(next_owner.clone()), 0, None));
        retain_address_space_owner(&mut pin, &next, 0x2000);
        drop(next);
        drop(next_owner);
        assert!(weak_owner.upgrade().is_none());
        assert!(weak_next_owner.upgrade().is_some());
        let executor = metadata_only_executor();
        executor.retain_root_until_runtime(&mut pin);
        drop(pin);
        assert!(weak_next_owner.upgrade().is_some());
        // Simulate runtime-side destruction only after switching away from the
        // weak loop's root; metadata-only executors do not run a real Drop.
        drop(executor.return_cr3_pin.lock().take());
        assert!(weak_next_owner.upgrade().is_none());
    }
}

struct SchedulerCritical<'a>(&'a AtomicBool);

impl<'a> SchedulerCritical<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        let guard = Self(flag);
        guard.set(true);
        guard
    }

    fn set(&self, critical: bool) {
        self.0.store(critical, Ordering::Release);
    }
}

impl Drop for SchedulerCritical<'_> {
    fn drop(&mut self) {
        self.set(false);
    }
}

fn retain_address_space_owner(pin: &mut Option<(Arc<Task>, usize)>, task: &Arc<Task>, root: usize) {
    if pin
        .as_ref()
        .is_none_or(|(_, pinned_root)| *pinned_root != root)
    {
        *pin = Some((task.clone(), root));
    }
}

/// [null-exec guard] The exclusive right to stand on one executor's stack.
///
/// The runtime claims it before every `switch` INTO the executor and releases
/// it only once control is back on the runtime stack, with the executor's frame
/// saved and parked. A second resumer is the double-consume that pops a dead
/// frame's zeros as `ret`/`cr3`, so it must fail and be reported, never run.
///
/// `0` means parked, and a holder is stored as **`cpu + 1`**. The bias is not
/// cosmetic: `Drop` reads this latch to decide whether a CPU is still standing
/// on the stack, and leaks the block if one is. Storing the raw id would make
/// **CPU 0** — the BSP, the CPU that runs almost everything — indistinguishable
/// from parked, so dropping an executor CPU 0 was executing on would hand its
/// block back to the buddy heap: the `[double-alloc]` that lets a later
/// `Vec`/`Box` land on a live coroutine stack and zero its saved return slots.
///
/// Split out of `Executor` so the rules below can be tested without allocating
/// a multi-MiB stack, which is the only reason they had no tests at all.
pub(crate) struct ResumeClaim(core::sync::atomic::AtomicUsize);

/// The latch value that means "nobody is standing on this stack".
const PARKED: usize = 0;

impl ResumeClaim {
    pub(crate) const fn new() -> Self {
        Self(core::sync::atomic::AtomicUsize::new(PARKED))
    }

    /// Claim the stack for `cpu`. `Err(holder)` names the CPU that already has
    /// it — including `cpu` itself, because coming back round to an executor
    /// this CPU is already standing on is not re-entrancy to allow, it is the
    /// same double-consume seen from one CPU. The caller must NOT switch in.
    pub(crate) fn try_claim(&self, cpu: usize) -> Result<(), usize> {
        use core::sync::atomic::Ordering::{AcqRel, Acquire};
        match self.0.compare_exchange(PARKED, cpu + 1, AcqRel, Acquire) {
            Ok(_) => Ok(()),
            Err(holder) => Err(holder - 1),
        }
    }

    /// Release the claim `cpu` holds. `Err(holder)` means the latch did not name
    /// `cpu`: either nobody held it, or another CPU did.
    ///
    /// The latch is cleared either way, on purpose. Refusing to clear would
    /// leave the executor unresumable for the rest of the boot, which is worse
    /// than the bookkeeping slip being reported — and this is a guard whose job
    /// is to *name* what went wrong, not to add a second way to wedge.
    pub(crate) fn release_by(&self, cpu: usize) -> Result<(), Option<usize>> {
        let held = self.0.swap(PARKED, core::sync::atomic::Ordering::AcqRel);
        match held {
            PARKED => Err(None),
            h if h - 1 == cpu => Ok(()),
            h => Err(Some(h - 1)),
        }
    }

    /// The CPU standing on this stack, if any. Read by `Drop` to decide whether
    /// the block may be recycled.
    pub(crate) fn holder(&self) -> Option<usize> {
        match self.0.load(core::sync::atomic::Ordering::Acquire) {
            PARKED => None,
            h => Some(h - 1),
        }
    }
}

/// Idle-loop iterations since any task was last polled (hang detector; see the
/// idle branch in `run`). Global because all executors on a CPU share progress.
static IDLE_STREAK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// Scheduler-loop branch counters, surfaced via [`sched_stats`] for
// `/proc/perf/kernel` so a busy-spin can be attributed: `polled` = a task was
// available to run, `weak_yield` = no task but a weak executor outstanding so we
// spun via `sched_yield` instead of halting.
///
/// `polled` is per-CPU with a cache line each, and summed on read. It is bumped
/// on **every task poll**, so as one shared word it was a read-modify-write
/// that every CPU in the machine performed on one line, tens of thousands of
/// times a second, for a number nothing reads but `/proc`. A statistic must not
/// be the most contended line in the scheduler; `weak_yield` stays shared
/// because it is bumped only when a CPU finds no task but a weak executor
/// outstanding, which is rare by construction.
static SCHED_POLLED: [crate::runtime::CacheAligned; lock::MAX_CORE_NUM] =
    [const { crate::runtime::CacheAligned::new() }; lock::MAX_CORE_NUM];
static SCHED_WEAK_YIELD: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Turns the strong executor handed to parked weak executors while its own run
/// queue still had work -- the thing that used not to happen at all.
static SCHED_WEAK_TURN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// `(tasks polled, weak-executor yields, weak turns taken with work still
/// queued)` since boot.
pub fn sched_stats() -> (u64, u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    let polled = SCHED_POLLED.iter().map(|c| c.0.load(Relaxed)).sum();
    (
        polled,
        SCHED_WEAK_YIELD.load(Relaxed),
        SCHED_WEAK_TURN.load(Relaxed),
    )
}

/// Polls that would have started with interrupts masked, and that
/// [`open_interrupts_for_poll`] opened them for.
static MASKED_POLLS_OPENED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// How many task polls found interrupts masked on the way in and had them
/// opened, since boot. Each is a poll that used to run masked because of
/// whatever ran before it on that CPU.
pub fn masked_polls_opened() -> u64 {
    MASKED_POLLS_OPENED.load(core::sync::atomic::Ordering::Relaxed)
}

/// Whether a poll about to start should have interrupts opened first: the
/// CPU's scheduler loop is live (`ready`), they are masked (`!enabled`), and
/// no kernel lock is held (`lock_depth == 0`) -- a held lock's mask is its
/// guard's to give back, and nobody else's.
pub(crate) fn poll_should_open_interrupts(ready: bool, enabled: bool, lock_depth: i32) -> bool {
    ready && !enabled && lock_depth == 0
}

/// Every task is polled with interrupts open once this CPU runs its
/// scheduler loop (`run_until_idle`, where it also becomes a TLB-shootdown
/// target that has to be able to take the IPI).
///
/// Nothing between two polls said what the state was. A poll that returns
/// `Pending` leaves the CPU as it was at the await, and the thread future
/// awaits with interrupts masked all the time: everything after a return
/// from user mode runs masked (the exception entry sets the mask), and only
/// a system call body is opened, by `run_with_irq_enable!`, on its first
/// poll and no other. So a time-slice yield, a wake-up preemption on the way
/// out of a call or a fault that waits handed the executor a masked CPU, and
/// the next task it polled ran masked -- a system call resumed after its own
/// first await, say, which was meant to run open. The boot CPU, which no
/// `secondary_init` opens, ran its loop masked until some poll left it open.
///
/// A masked CPU takes no timer tick and no TLB-shootdown IPI. x86_64
/// escalates a shootdown to an NMI; aarch64 and riscv64 have nothing above
/// the mask, so a resumed call spinning there on a lock that does not pump
/// the shootdown queue (the `spin` locks of the vendored filesystems: sfs
/// leaks its namespace lock when a panic in `get_inode` is contained) kept
/// the initiator waiting for good: `[tlb-shootdown] WEDGED ack wait ...
/// pending=0x1`, the boot CPU every time, and a shell that stopped
/// answering once the other CPUs had queued up behind the initiator.
#[inline]
pub(crate) fn open_interrupts_for_poll(cpu: usize) {
    if poll_should_open_interrupts(
        crate::runtime::polls_open(cpu),
        crate::arch::intr_get(),
        lock::lock_depth(),
    ) {
        MASKED_POLLS_OPENED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        crate::arch::intr_on();
    }
}

/// Idle stack blocks (pool + overflow list) that [`trim_idle_stacks`] saw on
/// its previous call.
static IDLE_AT_LAST_TRIM: AtomicUsize = AtomicUsize::new(0);
/// Stack blocks [`trim_idle_stacks`] has given back, since boot.
static TRIMMED_STACKS: AtomicUsize = AtomicUsize::new(0);

/// How many retained stack blocks have been given back to their allocator.
pub fn trimmed_stacks() -> usize {
    TRIMMED_STACKS.load(Ordering::Relaxed)
}

/// Give idle stack blocks back to the heap, keeping `keep` of them. Answers
/// the bytes freed.
///
/// Retired blocks are kept out of the heap (see [`STACK_POOL`]), and that
/// used to be for ever: the set of blocks only grew to the highest number of
/// executors ever alive at once. Each is 2.6 MiB of request and a 4 MiB
/// buddy block, so one burst of synchronous waiters -- 200 `cat`s of a
/// served FAT in QEMU, 63 parked per CPU -- pinned 546 MiB of kernel heap
/// for the rest of the boot, and on real hardware 441 of them held the heap
/// at its 2 GiB ceiling until an allocation failed (2026-11-20).
///
/// For the periodic reclaim worker, from a task: removing a guard band is a
/// page-table change with a TLB shootdown. Only blocks that stayed idle
/// across a whole period go, and half the excess at a time: a block counted
/// at the last call and still idle now has been out of every grace period for
/// at least that long, which is what keeping them out of the heap was for, and
/// a burst that comes back within a period still finds its stacks waiting.
pub fn trim_idle_stacks(keep: usize) -> usize {
    let (pool, overflow) = stack_pool_stats();
    let idle = pool + overflow;
    let before = IDLE_AT_LAST_TRIM.swap(idle, Ordering::Relaxed);
    let excess = idle.min(before).saturating_sub(keep);
    let want = excess.div_ceil(2);
    if want == 0 {
        return 0;
    }
    let Some(remove) = *STACK_GUARD_REMOVE.lock() else {
        return 0;
    };
    let mut freed = 0;
    for _ in 0..want {
        let Some(alloc_base) = stack_pool_pop() else {
            break;
        };
        // Pooled blocks always have both hard bands (`reclaim_retired_stack`
        // pools no other kind): give the pages back to the mapping first, as
        // `set_stack_guard_hooks` requires before the heap sees the VA.
        remove(alloc_base, GUARD_SIZE);
        remove(alloc_base + GUARD_SIZE + STACK_SIZE, TOP_GUARD_SIZE);
        // The pool handed it to nobody else.
        stack_block_free(alloc_base);
        freed += ALLOC_SIZE;
        TRIMMED_STACKS.fetch_add(1, Ordering::Relaxed);
    }
    IDLE_AT_LAST_TRIM.fetch_sub(freed / ALLOC_SIZE, Ordering::Relaxed);
    freed
}

/// `(stack-pool occupied slots, overflow-list length)` — how many freed
/// executor stacks are retained out of the buddy heap right now.
pub fn stack_pool_stats() -> (usize, usize) {
    use core::sync::atomic::Ordering::Relaxed;
    let pool = STACK_POOL.iter().filter(|s| s.load(Relaxed) != 0).count();
    let overflow = STACK_OVERFLOW.lock().len();
    (pool, overflow)
}

const PAGE_SIZE: usize = 4096;
/// Soft / hard guard **below** the usable stack. Soft path fills canary words;
/// hard path (when hooks are registered) unmaps these pages so overflow #PFs
/// instead of smashing neighbouring heap (`rip=0x3` / `[rsp0]=0x13486`).
///
/// 512 KiB (was 128 KiB / 16 KiB). Even with `"stack-probes": {"kind": "inline"}`
/// in `zCore/x86_64.json`, keep a wide bottom hole so a missed probe / IRQ nest
/// still #PFs before neighbour heap smash. Proven: hard_guard_executors=64 still
/// soft-smashed with 128 KiB (hole jumped or neighbour smash) before probes
/// were enabled on the custom target.
pub const GUARD_SIZE: usize = PAGE_SIZE * 128; // 512 KiB
/// Unmapped region **above** the usable stack. A neighbour stack growing down
/// hits this before smashing this stack's high return-address slots.
pub const TOP_GUARD_SIZE: usize = PAGE_SIZE * 16; // 64 KiB
/// 2 MiB usable coroutine stack. History: 256 KiB and 512 KiB overflowed into
/// neighbouring heap (`rip=0x0` / `[rsp0]=0x13446`); 1 MiB still saw near-
/// overflow at labwc/lunarbar desktop start (timer smash → `rip=0x3`). Extra
/// headroom is cheap relative to a guard-page-less smash.
///
/// Per-executor footprint: `STACK_SIZE + GUARD_SIZE + TOP_GUARD_SIZE`
/// (= 2 MiB + 512 KiB + 64 KiB). 64 executors ≈ 160 MiB — fine in a 512 MiB heap.
pub const STACK_SIZE: usize = 4096 * 512;
const ALLOC_SIZE: usize = STACK_SIZE + GUARD_SIZE + TOP_GUARD_SIZE;
// Page-aligned so the hard-guard path can `unmap` 4K PTEs in the BSS heap.
const ALLOC_LAYOUT: Layout = match Layout::from_size_align(ALLOC_SIZE, PAGE_SIZE) {
    Ok(l) => l,
    Err(_) => unreachable!(),
};

/// Magic written across the soft-guard region below every coroutine stack.
/// Layout: `[BOTTOM_GUARD GUARD_SIZE][usable STACK_SIZE][TOP_GUARD TOP_GUARD_SIZE]`.
/// Usable grows down from `stack_base + STACK_SIZE` toward `stack_base`; bottom
/// guard is `[stack_base - GUARD_SIZE, stack_base)`; top guard is
/// `[stack_base + STACK_SIZE, stack_base + STACK_SIZE + TOP_GUARD_SIZE)`.
const STACK_CANARY: u64 = 0x5354_4143_4b5f_4f56; // "STACK_OV"
const GUARD_WORDS: usize = GUARD_SIZE / core::mem::size_of::<u64>();

/// Lo que se escribe por la zona utilizable de una pila recien nacida, para
/// que un `ret` a un hueco que nadie uso sea un `rip` malo y distinguible en
/// vez de `rip = 0`.
///
/// Estaba declarado dentro del bloque `unsafe` que lo escribe, asi que las
/// filas de `stack_birth_benches` tenian que copiarlo y vigilar la copia con
/// un test. Aqui lo ven los dos.
pub(crate) const STACK_POISON: u64 = 0xDEAD_BEEF_DEAD_BEEF;

/// Escribe [`STACK_POISON`] por las `bytes` de zona utilizable que empiezan en
/// `base`.
///
/// # Safety
///
/// `[base, base + bytes)` tiene que estar mapeado, alineado a 8, ser multiplo
/// de 8, y quien llama tiene que ser su unico dueño mientras esto corre.
#[inline]
pub(crate) unsafe fn poison_usable_region(base: usize, bytes: usize) {
    let words = bytes / core::mem::size_of::<u64>();
    // SAFETY: lo que el llamante promete arriba.
    unsafe { core::slice::from_raw_parts_mut(base as *mut u64, words) }.fill(STACK_POISON);
    // Lo unico que el `volatile` de antes conseguia de verdad: que nadie
    // decida que estas escrituras estan muertas. Una vez, no una por palabra.
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

// ── la cota del envenenado ─────────────────────────────────────
//
// Envenenar la zona utilizable entera es el 99,8 % de una preempcion a mitad
// de poll (`stack_birth_benches`), y el coste es lineal en el tamaño, asi que
// una cota vale su proporcion. Lo que hacia insegura cualquier cota es lo que
// la cota deja SIN tocar en un bloque que viene del fondo de pilas: no es
// relleno, son los marcos que dejo su ocupante anterior, con un `cr3` vivo y
// una `rip` dentro del texto del kernel, o sea el unico contenido que
// `classify_parked_frame` acepta
// (`runtime::probe_tests::executor_gates::a_recycled_frame_is_the_one_content_the_gate_accepts`).
//
// **Lo que hace segura la cota: preguntarle al hardware.** La MMU marca el bit
// de sucio (`D`) del PTE en la primera escritura a cada pagina. Una cota que
// cubra todas las paginas con `D` puesto cubre, por construccion, todo lo que
// cualquier ocupante de este bloque haya escrito jamas.
//
// **Cuando se puede borrar el bit, y cuando no.** Borrar `D` sin derribar el
// TLB de todas las CPUs deja una ventana en la que una entrada de TLB que ya
// trae `D` puesto absorbe la escritura y el hardware no vuelve a tocar la
// tabla (Intel SDM vol. 3, 4.8), o sea una pagina escrita que leeriamos como
// limpia -- justo el fallo que la cota no puede permitirse. Por eso el bit
// solo se borra en un sitio, el gancho de marcar limpio
// ([`set_stack_mark_clean_hook`]), y solo en el momento en que «no escrito
// desde» y «tiene veneno» dicen lo mismo: un bloque recien envenenado ENTERO.
// Un envenenado acotado no lo borra nunca. Y el gancho tiene que derribar el
// TLB de todas las CPUs antes de volver; si el derribo no llego a alguna (una
// CPU a la que no se pudo mandar la IPI, o una encendida que aun no las
// atiende), vuelve a poner el bit en todo el bloque, que es el lado seguro.
// Fuera de ese borrado, `D` solo acumula, asi que la respuesta es **monotona y
// conservadora**: puede sobrar region, nunca faltar. Lo que se obtiene es una
// marca de agua POR BLOQUE desde su ultimo envenenado entero, que es
// exactamente lo que hacia falta y lo que `stack_high_water()` no es (un
// global muestreado solo en `sched_yield`).
//
// La cota se pide en paginas de 4 KiB porque es la unidad del bit. La zona
// utilizable ya esta partida en 4 KiB casi siempre: instalar las dos guardas
// duras parte las paginas enormes de los dos extremos del bloque, y el bloque
// entero son 2.560 KiB, asi que solo se queda enorme la de en medio cuando el
// bloque cruza tres paginas de 2 MiB. Donde no se pueda contestar (mapeo
// enorme, una arquitectura sin bit de sucio en hardware -- riscv64 lo pone a
// mano en cada mapeo y aarch64 solo tiene el de acceso), el gancho contesta
// `None` y se envenena la zona entera, igual que la guarda dura degrada al
// canario blando.

/// Que parte de `[base, base + size)` ha sido escrita alguna vez, en bytes
/// contados **desde el tope** (la pila crece hacia abajo, asi que lo escrito
/// es el final del bloque).
///
/// `None` significa «no se puede contestar»: el llamante envenena todo.
/// Contestar de mas es correcto; contestar de menos no.
type StackDirtyDepthHook = fn(base: usize, size: usize) -> Option<usize>;

static STACK_DIRTY_DEPTH: spin::Mutex<Option<StackDirtyDepthHook>> = spin::Mutex::new(None);

/// Registrar el lector del bit de sucio, que es lo que acota el envenenado.
///
/// # Safety
///
/// El gancho tiene que **sobreestimar o acertar, nunca quedarse corto**: si
/// devuelve `Some(n)`, ninguna palabra por debajo de `base + size - n` puede
/// haber sido escrita desde que se creo el mapeo, o desde la ultima vez que
/// la zona se enveneno entera y se marco limpia
/// ([`set_stack_mark_clean_hook`]). Tiene que contestar sin
/// tomar cerrojos que el planificador pueda estar sosteniendo y sin derribar
/// el TLB, porque corre dentro de `Executor::new`, con interrupciones
/// apagadas. Un gancho que no pueda prometer eso devuelve `None`.
pub unsafe fn set_stack_dirty_depth_hook(hook: StackDirtyDepthHook) {
    *STACK_DIRTY_DEPTH.lock() = Some(hook);
}

/// Tell the page table that `[base, base + size)` now holds poison and
/// nothing else, so that it can forget the writes it has recorded there.
///
/// The dirty bit only bounds the poison if it starts clean, and on the one
/// architecture that has it the kernel heap never does: every page of it
/// reads written from boot, so the answer was always "the whole region" and
/// the bound never acted (`0 bounded, 158 whole` after a file benchmark).
/// A block that has just been poisoned whole is the one moment at which
/// "not written since" and "holds poison" are the same statement.
type StackMarkCleanHook = fn(base: usize, size: usize);

static STACK_MARK_CLEAN: spin::Mutex<Option<StackMarkCleanHook>> = spin::Mutex::new(None);

/// Register the hook that forgets recorded writes: see
/// [`StackMarkCleanHook`].
///
/// # Safety
///
/// After the hook returns, a page of the region must read clean to the
/// dirty-depth hook only if **no CPU can write it without that write being
/// recorded**: clearing the bit in the entry is not enough, every TLB that
/// may hold the entry with the bit set has to drop it first. A hook that
/// cannot promise that for a page leaves the page as it was, or reading
/// written: in particular a shootdown that skipped a CPU (unreachable, or
/// online but not taking IPIs yet) has not made that promise for any page.
/// It is called from `Executor::new`, interrupts off, on a block nobody else
/// may touch; unlike the dirty-depth hook it may shoot down TLBs there, with
/// a wait that keeps answering this CPU's own shootdowns.
pub unsafe fn set_stack_mark_clean_hook(hook: StackMarkCleanHook) {
    *STACK_MARK_CLEAN.lock() = Some(hook);
}

/// The test twin of [`set_stack_mark_clean_hook`]; take
/// [`with_dirty_depth_hook`]'s guard first, which serialises both.
#[cfg(test)]
pub(crate) fn set_mark_clean_hook_for_test(hook: Option<StackMarkCleanHook>) {
    *STACK_MARK_CLEAN.lock() = hook;
}

/// Poner o quitar el gancho, y devolver el cerrojo que serializa a los tests
/// que lo tocan: es un global y `cargo test` corre en paralelo.
#[cfg(test)]
pub(crate) fn with_dirty_depth_hook(
    hook: Option<StackDirtyDepthHook>,
) -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    *STACK_DIRTY_DEPTH.lock() = hook;
    guard
}

/// Bloques cuyo envenenado se pudo acotar, y bloques que hubo que envenenar
/// enteros porque el gancho no contesto.
static POISON_BOUNDED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static POISON_WHOLE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// Paginas de 4 KiB que la cota se ha ahorrado envenenar, acumuladas.
static POISON_PAGES_SAVED: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

/// `(acotados, enteros, paginas ahorradas)` del envenenado de pilas.
pub fn poison_bound_counts() -> (usize, usize, usize) {
    use core::sync::atomic::Ordering::Relaxed;
    (
        POISON_BOUNDED.load(Relaxed),
        POISON_WHOLE.load(Relaxed),
        POISON_PAGES_SAVED.load(Relaxed),
    )
}

/// Cuanto hay que envenenar de `[base, base + size)`, en bytes desde el tope.
///
/// Devuelve `size` cuando no hay cota que valga. Redondea la respuesta del
/// gancho **hacia arriba** a pagina y la recorta a `size`: una cota que no
/// llegue al final de su propia pagina dejaria media pagina sucia sin tocar,
/// y una mayor que la region es un gancho roto, no una invitacion a salirse.
pub(crate) fn poison_bound(base: usize, size: usize) -> usize {
    let Some(hook) = *STACK_DIRTY_DEPTH.lock() else {
        return size;
    };
    match hook(base, size) {
        Some(depth) => {
            let pages = depth.div_ceil(PAGE_SIZE);
            (pages * PAGE_SIZE).min(size)
        }
        None => size,
    }
}

/// How much of `[base, base + size)` the quarantine write-protects, in
/// bytes from the top: what [`poison_bound`] says was written, and one page
/// below it, for a frame that goes a little deeper than any before it.
pub(crate) fn quarantine_len(base: usize, size: usize) -> usize {
    let bound = poison_bound(base, size);
    if bound == size {
        return size;
    }
    (bound + PAGE_SIZE).min(size)
}

/// Envenenar lo que haga falta de la zona utilizable, que es lo que paga cada
/// preempcion a mitad de poll. Ver el bloque de arriba.
///
/// # Safety
///
/// Como [`poison_usable_region`]: `[base, base + size)` mapeado, alineado y
/// de uso exclusivo del llamante.
pub(crate) unsafe fn poison_usable_region_bounded(base: usize, size: usize) {
    use core::sync::atomic::Ordering::Relaxed;
    let bound = poison_bound(base, size);
    if bound == size {
        POISON_WHOLE.fetch_add(1, Relaxed);
    } else {
        POISON_BOUNDED.fetch_add(1, Relaxed);
        POISON_PAGES_SAVED.fetch_add((size - bound) / PAGE_SIZE, Relaxed);
    }
    // Lo escrito es el FINAL del bloque: la pila crece hacia abajo desde
    // `base + size`. Envenenar los primeros `bound` bytes en vez de los
    // ultimos dejaria intactos justo los marcos que la cota existe para tapar.
    // SAFETY: `bound <= size`, asi que `[base + size - bound, base + size)`
    // cae dentro de lo que el llamante promete.
    unsafe { poison_usable_region(base + size - bound, bound) };
    // The whole region is poison now and nothing has run on it: the one
    // moment at which its recorded writes can be forgotten, so that the
    // next occupant's are the only ones the bound sees.
    if bound == size {
        let hook = *STACK_MARK_CLEAN.lock();
        if let Some(hook) = hook {
            hook(base, size);
        }
    }
}

/// Envenenar toda la zona utilizable, sin preguntar la cota, y olvidar lo
/// escrito en ella. Para un bloque recien salido del asignador.
///
/// # Safety
///
/// Como [`poison_usable_region`].
pub(crate) unsafe fn poison_usable_region_whole(base: usize, size: usize) {
    use core::sync::atomic::Ordering::Relaxed;
    POISON_WHOLE.fetch_add(1, Relaxed);
    // SAFETY: lo que promete el llamante.
    unsafe { poison_usable_region(base, size) };
    let hook = *STACK_MARK_CLEAN.lock();
    if let Some(hook) = hook {
        hook(base, size);
    }
}

/// La palabra que le toca al hueco `i` de la banda de guarda.
///
/// El indice va DENTRO de cada palabra para que un `memset` del valor magico
/// no se cuele como banda intacta. Nombrada para que los tests de la puerta de
/// abandono (`runtime::probe_tests`) pinten la banda igual que
/// `Executor::new`, en vez de repetir el XOR y pasar si uno de los dos se
/// equivoca.
#[cfg(test)]
pub(crate) fn stack_canary_word(i: usize) -> u64 {
    STACK_CANARY ^ i as u64
}

/// Lo que cuesta nacer una pila de corrutina; ver las notas del modulo.
#[cfg(test)]
mod stack_birth_benches;

// ── Live coroutine-stack registry (double-alloc tripwire) ────────────────────
//
// Every crash capture zeroes a run of a *transient* executor's stack (exec
// ids 2,3,4 — the downgraded ones whose stacks are freed and reused — never
// the immortal 0/1), and the fill is zeros, not the `0xDEADBEEF` poison
// `Executor::new` writes. That is the signature of a plain zero-initialised
// heap buffer (`vec![0; n]`, a zeroed Box) handed out by the buddy allocator
// over memory that is STILL a live coroutine stack — a heap double-allocation
// / use-after-free of a stack.
//
// This registry records every live stack allocation; the kernel's global
// allocator calls [`alloc_overlaps_live_stack`] on each block it hands out, so
// the double-alloc is caught at the moment it is dispensed, with the
// allocating call chain (the writer's own path) on the stack. Lock-free by
// construction (atomics only): it is consulted from inside the allocator lock.
const STACK_REG_SLOTS: usize = 512;
static STACK_REG_BASE: [core::sync::atomic::AtomicUsize; STACK_REG_SLOTS] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; STACK_REG_SLOTS];

// Retain the former summary only in tests. Clearing it after removing a base
// can erase the bit of a replacement inserted in between, so production
// lookups must use the authoritative base array.
#[cfg(test)]
const STACK_REG_WORDS: usize = STACK_REG_SLOTS / 64;
const _: () = assert!(
    STACK_REG_SLOTS % 64 == 0,
    "STACK_REG_OCC indexes STACK_REG_BASE 64 slots per word: the count must divide"
);
#[cfg(test)]
static STACK_REG_OCC: [core::sync::atomic::AtomicU64; STACK_REG_WORDS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; STACK_REG_WORDS];

/// Stacks [`stack_reg_insert`] could not record because the table was full.
///
/// Monotonic on purpose: a dropped insert may later be balanced by that stack
/// being freed, but nothing here can tell, so the count never goes down. It
/// therefore only ever over-reports incompleteness — the safe direction for a
/// check whose whole value is knowing when a clean result means nothing.
static STACK_REG_BASE_OVERFLOW: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

/// One past the highest slot of [`STACK_REG_BASE`] that has ever been written,
/// so that [`alloc_overlaps_live_stack`] stops there instead of at 512.
///
/// The scan it bounds is the hottest loop in the kernel that nobody had
/// measured: the `GlobalAlloc` hook calls that function on **every block it
/// hands out**, and it walked all `STACK_REG_SLOTS` entries — 4 KiB, 64
/// cachelines — with an `Acquire` load each. Measured at 138 ns with *no live
/// stack at all* and 143 with four, which is the giveaway: the cost never had
/// anything to do with how many stacks were live, and both call sites' comments
/// described it as "a short scan" and "a scan of the small live-executor set".
/// A machine with four executors now pays four loads.
///
/// Monotonic, and that is the whole safety argument. It is raised with
/// `fetch_max` and never lowered, not on removal and not on reuse, so it can
/// only ever over-approximate the occupied range. That is the one direction a
/// bound in front of a tripwire may err in: too high costs a few loads of
/// zero, too low would turn a live stack into "no overlap" — a false negative
/// from a check whose entire value is that a clean answer means something.
/// (This is why it is a high-water mark and not the occupancy *summary* the
/// `#[cfg(test)]` model next door replays: that one was cleared on removal,
/// which could erase the bit of a replacement inserted in between.)
///
/// The ordering is the other half. The `fetch_max` is published **before** the
/// `compare_exchange` that writes the slot, and the reader loads this with
/// `Acquire` before any slot. So a reader that can see slot `i` non-zero has
/// synchronised with that slot's releasing CAS, which is ordered after the
/// `fetch_max`, and therefore reads a bound greater than `i`: **any base
/// visible to a reader is inside the bound that reader read.** A registration
/// that lands after the reader sampled the bound is missed — exactly as it was
/// missed before, by loading its slot while it was still zero.
///
/// The `.min(STACK_REG_SLOTS)` at each use is not defensive noise: `fetch_max`
/// can only ever be given `i + 1` for an in-range `i`, so the bound cannot
/// exceed the array — but the slice index is in the global allocator's path,
/// where a panic is not a diagnostic but a second fault, so the clamp buys
/// panic-freedom from the compiler rather than from an argument.
///
/// What the bound does **not** buy: the full-table rows. A scan with the
/// bound at 512 does the same 512 loads plus one, and the `_with_the_table_full`
/// and `_in_the_last_slot` rows move by 20-30 % between runs of the *same*
/// binary (±50 to ±170 ns on a 300-400 ns figure). Do not read a difference
/// out of those two rows in either direction; the rows that carry the finding
/// are the shallow ones, where the figure is a handful of nanoseconds and the
/// error bar is under one.
static STACK_REG_BASE_HWM: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

/// Record `[alloc_base, alloc_base + ALLOC_SIZE)` as a live stack. `base == 0`
/// slots are free. Counts, rather than silently drops, an insert that does not
/// fit: an unrecorded stack makes [`alloc_overlaps_live_stack`] return false
/// negatives, and a caller that cannot see that would read "no overlap" as
/// "no aliasing".
fn stack_reg_insert(alloc_base: usize) {
    use core::sync::atomic::Ordering::{AcqRel, Relaxed};
    for (i, slot) in STACK_REG_BASE.iter().enumerate() {
        // Load first (see the note on `stack_reg_remove`).
        if slot.load(Relaxed) != 0 {
            continue;
        }
        #[cfg(test)]
        stack_reg_occ_set(i);
        // Before the CAS, not after: see the ordering paragraph on
        // `STACK_REG_BASE_HWM`. Raising it for a CAS that then fails is
        // harmless, since the bound may over-approximate and may not
        // under-approximate.
        STACK_REG_BASE_HWM.fetch_max(i + 1, AcqRel);
        if slot
            .compare_exchange(0, alloc_base, AcqRel, Relaxed)
            .is_ok()
        {
            return;
        }
        // Replay the removed summary algorithm only for its regression model.
        #[cfg(test)]
        if slot.load(Relaxed) == 0 {
            stack_reg_occ_clear(i);
        }
    }
    STACK_REG_BASE_OVERFLOW.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// Mark slot `i` as possibly occupied. See [`STACK_REG_OCC`].
#[inline]
#[cfg(test)]
fn stack_reg_occ_set(i: usize) {
    STACK_REG_OCC[i / 64].fetch_or(1u64 << (i % 64), core::sync::atomic::Ordering::AcqRel);
}

/// Model the old, racy clear performed after a base was removed.
#[inline]
#[cfg(test)]
fn stack_reg_occ_clear(i: usize) {
    STACK_REG_OCC[i / 64].fetch_and(!(1u64 << (i % 64)), core::sync::atomic::Ordering::Release);
}

/// [diag] Live stacks missing from the hand-out registry; non-zero means
/// [`alloc_overlaps_live_stack`] can return false negatives.
pub fn untracked_alloc_stacks() -> usize {
    STACK_REG_BASE_OVERFLOW.load(core::sync::atomic::Ordering::Relaxed)
}

/// Remove a stack recorded by [`stack_reg_insert`].
///
/// All four tables below are fixed arrays of `AtomicUsize` scanned from slot 0
/// for the first free (or matching) entry, and a `compare_exchange` that FAILS
/// is still a read-modify-write: it takes the cacheline exclusively and
/// invalidates every other CPU's copy. So a scan that CASes its way past 300
/// occupied slots sent 300 invalidations for 300 answers it could have had from
/// a shared load -- and `alloc_overlaps_live_stack`, which the kernel's global
/// allocator calls on EVERY block it hands out, is reading those same lines.
/// A relaxed load first, and the CAS only where the load says it can succeed,
/// keeps the traffic on the one line that changes. The CAS still decides: a
/// slot that another CPU took between the load and it simply fails and the scan
/// moves on, exactly as before.
fn stack_reg_remove(alloc_base: usize) {
    use core::sync::atomic::Ordering::{AcqRel, Relaxed};
    // Not bounded by `STACK_REG_BASE_HWM`, deliberately: lowering the bound is
    // what would make it unsafe, so a removal must not be the thing that
    // teaches it a slot is free, and a remove that scans a few hundred slots
    // of zero happens once per executor teardown rather than once per
    // allocation.
    for (i, slot) in STACK_REG_BASE.iter().enumerate() {
        if slot.load(Relaxed) != alloc_base {
            continue;
        }
        let _ = i;
        if slot
            .compare_exchange(alloc_base, 0, AcqRel, Relaxed)
            .is_ok()
        {
            // The test model can now hide a concurrently inserted replacement;
            // the production lookup reads the base directly.
            #[cfg(test)]
            stack_reg_occ_clear(i);
            return;
        }
    }
}

/// Whether `[ptr, ptr + len)` overlaps any live coroutine-stack allocation.
///
/// Returns the overlapping `alloc_base` if so. The global allocator calls this
/// on every block it dispenses: a hit means the buddy handed out memory that is
/// still a live executor stack — the double-alloc these crashes are chasing.
///
/// There is no exclusion for `Executor::new` allocating its own stack, and
/// none is needed: that allocation is what *calls* this, and the two registry
/// inserts happen on the line after it returns. Both this comment and the
/// caller's used to promise one ("excludes an exact `alloc_base` match with
/// `len >= ALLOC_SIZE`"), which the body has never implemented — a stated
/// guarantee in front of a `panic!` in the global allocator, describing an
/// exemption nothing has ever needed.
///
/// An end that overflows the address space saturates rather than wrapping:
/// nonsense input must not come back as "no overlap" from a check whose whole
/// job is to refuse.
pub fn alloc_overlaps_live_stack(ptr: usize, len: usize) -> Option<usize> {
    use core::sync::atomic::Ordering::Acquire;
    let a_end = ptr.saturating_add(len);
    // Loaded before any slot, and bounds the scan: see
    // [`STACK_REG_BASE_HWM`], which carries the argument that no base this
    // loop can observe lies beyond it.
    let hwm = STACK_REG_BASE_HWM.load(Acquire);
    for slot in STACK_REG_BASE[..hwm.min(STACK_REG_SLOTS)].iter() {
        let base = slot.load(Acquire);
        if base == 0 {
            continue;
        }
        let b_end = base.saturating_add(ALLOC_SIZE);
        if ptr < b_end && base < a_end {
            return Some(base);
        }
    }
    None
}

/// Optional hard-guard install/remove. Registered by kernel-hal once page
/// tables are ready. `install` returns false to keep the soft canary.
type StackGuardHook = fn(guard_base: usize, guard_size: usize) -> bool;
type StackGuardRemove = fn(guard_base: usize, guard_size: usize);

static STACK_GUARD_INSTALL: spin::Mutex<Option<StackGuardHook>> = spin::Mutex::new(None);
static STACK_GUARD_REMOVE: spin::Mutex<Option<StackGuardRemove>> = spin::Mutex::new(None);

/// Executors created with an unmapped (hard) guard vs soft canary.
static HARD_GUARD_EXECUTORS: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
static SOFT_GUARD_EXECUTORS: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

/// `(hard_guard count, soft_guard count)` of executors created this boot.
pub fn hard_guard_executor_counts() -> (usize, usize) {
    use core::sync::atomic::Ordering::Relaxed;
    (
        HARD_GUARD_EXECUTORS.load(Relaxed),
        SOFT_GUARD_EXECUTORS.load(Relaxed),
    )
}

/// Where stack blocks come from, when not from the heap: `alloc(size)` hands
/// out a page-aligned, mapped, read-write block or `None`; `free(base, size)`
/// takes one back and answers `true`, or answers `false` for a block it did
/// not hand out (one from the heap, made before the hooks or when `alloc`
/// said no), which then goes back to the heap.
type StackBlockAlloc = fn(size: usize) -> Option<usize>;
type StackBlockFree = fn(base: usize, size: usize) -> bool;

static STACK_BLOCK_HOOKS: spin::Mutex<Option<(StackBlockAlloc, StackBlockFree)>> =
    spin::Mutex::new(None);

/// Register where stack blocks come from. The kernel maps them from scattered
/// frames (`kernel_hal::vmap_stack`), because a heap block is 4 MiB of
/// physically contiguous memory, which a long-running machine runs out of
/// while it still has gigabytes free.
///
/// # Safety
/// `alloc` must hand out blocks nothing else owns, mapped read-write for
/// `size` bytes; `free` must take back only blocks `alloc` handed out.
pub unsafe fn set_stack_alloc_hooks(alloc: StackBlockAlloc, free: StackBlockFree) {
    *STACK_BLOCK_HOOKS.lock() = Some((alloc, free));
}

/// A fresh stack block: from the registered allocator if it has one, from the
/// heap otherwise. `None` when neither has one: the caller decides, and only
/// [`Executor::new`] turns that into the kernel's OOM report.
fn stack_block_try_alloc() -> Option<usize> {
    // Copied out: an `if let` on `*lock()` would hold the lock through the
    // allocation.
    let hooks = *STACK_BLOCK_HOOKS.lock();
    if let Some((alloc, _)) = hooks {
        if let Some(base) = alloc(ALLOC_SIZE) {
            return Some(base);
        }
    }
    // Counted before the heap is asked (see [`heap_stacks_live`]), and
    // taken back off if it says no.
    HEAP_STACK_BLOCKS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    match Global.allocate(ALLOC_LAYOUT) {
        Ok(block) => Some(block.cast::<u8>().as_ptr() as usize),
        Err(_) => {
            HEAP_STACK_BLOCKS.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
            STACK_ALLOC_REFUSED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            None
        }
    }
}

/// Stack blocks asked for and refused by both the block hooks and the heap,
/// since boot.
static STACK_ALLOC_REFUSED: AtomicUsize = AtomicUsize::new(0);

/// How many times [`stack_block_try_alloc`] found no block anywhere.
pub fn stack_alloc_refusals() -> usize {
    STACK_ALLOC_REFUSED.load(core::sync::atomic::Ordering::Relaxed)
}

/// Give a stack block back to whichever allocator made it. Its guard bands
/// must already be removed.
fn stack_block_free(base: usize) {
    let hooks = *STACK_BLOCK_HOOKS.lock();
    if let Some((_, free)) = hooks {
        if free(base, ALLOC_SIZE) {
            return;
        }
    }
    HEAP_STACK_BLOCKS.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
    // SAFETY: not the hook's, so it came from `Global.allocate(ALLOC_LAYOUT)`
    // in `stack_block_alloc`, and the caller owns it.
    unsafe {
        Global.deallocate(
            core::ptr::NonNull::new_unchecked(base as *mut u8),
            ALLOC_LAYOUT,
        );
    }
}

/// Register unmapped-guard hooks. Safe to call once at boot; later calls replace.
///
/// # Safety
/// Hooks must remap frames on remove before the VA is returned to the heap,
/// and must not free BSS-owned physical frames to the frame allocator.
pub unsafe fn set_stack_guard_hooks(install: StackGuardHook, remove: StackGuardRemove) {
    *STACK_GUARD_INSTALL.lock() = Some(install);
    *STACK_GUARD_REMOVE.lock() = Some(remove);
}

/// True once [`set_stack_guard_hooks`] has registered install/remove.
pub fn stack_guard_hooks_registered() -> bool {
    STACK_GUARD_INSTALL.lock().is_some()
}

// ── Freed-stack quarantine (diagnostic; armed by STACKQUARANTINE=1) ───────────
//
// Instead of returning a freed coroutine stack straight to the heap, hold it
// write-protected in a bounded ring so a dangling pointer that writes into it
// faults at the writer's rip (see `kernel_hal::stack_guard`'s quarantine). This
// pins the use-after-free that smashes transient-executor stacks. Off by default
// because it holds `QUAR_RING` allocations back and adds a TLB shootdown per
// free — both fine for a diagnostic run, not for normal operation.

/// Protect a freed usable stack; returns false if it could not (caller frees
/// normally). Unprotect restores it just before the real free.
type StackQuarProtect = fn(usable_base: usize, size: usize) -> bool;
type StackQuarUnprotect = fn(usable_base: usize, size: usize);

static STACK_QUAR_PROTECT: spin::Mutex<Option<StackQuarProtect>> = spin::Mutex::new(None);
static STACK_QUAR_UNPROTECT: spin::Mutex<Option<StackQuarUnprotect>> = spin::Mutex::new(None);

static QUARANTINE_ENABLED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// How many freed stacks to hold write-protected at once. Each is
/// `ALLOC_SIZE` (~2.6 MiB); the ring bounds the memory held out of the heap.
const QUAR_RING: usize = 24;
static QUAR_RING_SLOTS: [core::sync::atomic::AtomicUsize; QUAR_RING] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; QUAR_RING];
static QUAR_RING_IDX: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Freed stacks awaiting an SMP grace period before they may be reused or
/// returned to the heap.
///
/// A stack stops being "owned" by its executor before every CPU has
/// necessarily passed through a scheduler point that proves it is no longer
/// still executing, or about to resume, on that saved frame. Returning the
/// block to the pool/heap in that window is the exact `[double-alloc]` /
/// `[null-exec]` corruption: the next zero-init consumer blanks a frame that
/// was merely late, not dead. Keep the block off the allocator until every
/// online CPU has reached the runtime stack once after retirement; only then is
/// it quiescent enough to recycle.
///
/// 1024, up from 256: a slot is 32 bytes, and a full table leaks every later
/// stack whole (2.6 MiB each). One CPU slow to reach a quiescent point while
/// a GL client spawns and kills threads in bursts filled 256 slots, and the
/// leak then ran until the heap hit its ceiling.
const RETIRED_STACKS_CAP: usize = 1024;

#[derive(Copy, Clone)]
struct RetiredStack {
    alloc_base: usize,
    hard_guard_bottom: bool,
    hard_guard_top: bool,
    /// Bytes write-protected at the top of the usable stack (the
    /// quarantine), 0 for none: what the reclaim gives write back to.
    protected: usize,
    pending_cpus: u64,
}

impl RetiredStack {
    const EMPTY: Self = Self {
        alloc_base: 0,
        hard_guard_bottom: false,
        hard_guard_top: false,
        protected: 0,
        pending_cpus: 0,
    };
}

static RETIRED_STACKS: spin::Mutex<[RetiredStack; RETIRED_STACKS_CAP]> =
    spin::Mutex::new([RetiredStack::EMPTY; RETIRED_STACKS_CAP]);

/// Where a retired stack waits when [`RETIRED_STACKS`] is full, instead of
/// being leaked whole.
///
/// The table filled on real hardware again on 2027-01-02: a 20-CPU desktop
/// building the kernel with 20 jobs retired 1.7 million weak-executor stacks
/// in 83 minutes, and whenever one CPU was slow to reach a quiescent point
/// the 1024 slots were gone in a burst. 3414 blocks were leaked that way,
/// 2.6 MiB each: they held the vmap window full, every later stack fell back
/// to the kernel heap as a 4 MiB buddy block, and the heap sat at its
/// ceiling with 44000 refusals. The table had been empty again long before
/// the capture (0 waiting): the CPU had been only late, and the blocks
/// could all have gone back.
///
/// Only ever taken with [`RETIRED_STACKS`] held (table, then spill), so a
/// sweep sees both at once and [`RETIRED_PENDING_CPUS`] stays a superset.
/// It never grows under either lock: growing it is a heap allocation, the
/// heap may map pages, and a TLB shootdown sent while CPUs spin on this
/// lock with interrupts off is never answered. The new buffer is made
/// with both locks let go ([`spill_retired_stack`]), and the old one freed
/// the same way.
static RETIRED_SPILL: spin::Mutex<alloc::vec::Vec<RetiredStack>> =
    spin::Mutex::new(alloc::vec::Vec::new());

/// Blocks in [`RETIRED_SPILL`] now: moved under both locks, so exact when read
/// with them held; a plain read is the fast exit of the sweep.
static RETIRED_SPILLED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// Every block that ever waited in the spill, and the most there at once.
static RETIRED_SPILLED_TOTAL: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
static RETIRED_SPILL_PEAK: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
/// The CPUs a block was waiting on when the table was found full, ORed: the
/// ones slow to reach a quiescent point, for the next report.
static RETIRED_FULL_WAITED_ON: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Cuantos huecos de [`RETIRED_STACKS`] estan ocupados ahora mismo.
///
/// La tabla la recorria entera `observe_cpu_quiescent_locked`, 256 huecos de 40
/// bytes (10 KiB, ~160 lineas de cache) sin cota ninguna, y
/// [`note_cpu_quiescent`] se llama **tres veces por vuelta del bucle de
/// `run_until_idle`** (`runtime.rs`), o sea en cada preempcion y en cada
/// aparcada, en cada CPU. En regimen estable la tabla esta vacia, asi que eran
/// 256 lecturas para no enterarse de nada: medido, 95,2 ns con la tabla vacia
/// frente a 8,3 ns de tomar el cerrojo y no barrer
/// (`grace_period_tests::benches`). Y lo que se acorta es la **seccion critica
/// de un `spin::Mutex` global a todas las CPUs**, que es donde los bucles de
/// planificacion se encuentran.
///
/// **Es exacto, no una aproximacion.** Todas las mutaciones de la tabla pasan
/// por el cerrojo, y este contador se mueve en las mismas secciones criticas,
/// asi que leido con la tabla tomada vale el numero real de huecos ocupados.
/// Lo comprueba `the_count_is_always_the_number_of_occupied_slots` paso a paso
/// sobre secuencias aleatorias, y
/// `the_bounded_sweep_reclaims_exactly_what_the_unbounded_one_would` compara el
/// conjunto reclamado con el del recorrido entero.
static RETIRED_OCCUPIED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// CPUs que algun hueco de [`RETIRED_STACKS`] puede estar esperando todavia.
///
/// Un **superconjunto** de la union de los `pending_cpus` de la tabla: los bits
/// se encienden bajo el cerrojo al aparcar un bloque, y cada CPU apaga el suyo
/// bajo el cerrojo al terminar un barrido que lo ha quitado de todos los
/// huecos. Un bit encendido de mas solo cuesta tomar el cerrojo una vez; uno
/// apagado de menos no puede pasar, porque nadie lo apaga sin haber barrido.
///
/// Sirve para que [`note_cpu_quiescent_between_polls`] pueda llamarse en
/// **cada** vuelta del bucle de `Executor::run` sin tocar el cerrojo global:
/// sin nada que esperar de esta CPU es una lectura de una linea de cache que
/// casi nunca se escribe.
static RETIRED_PENDING_CPUS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Register the quarantine protect/unprotect hooks (kernel-hal, bare-metal).
///
/// # Safety
/// `unprotect` must restore the exact flags `protect` cleared before the VA is
/// freed, and neither may hand a `.bss` frame to the frame allocator.
pub unsafe fn set_stack_quarantine_hooks(protect: StackQuarProtect, unprotect: StackQuarUnprotect) {
    *STACK_QUAR_PROTECT.lock() = Some(protect);
    *STACK_QUAR_UNPROTECT.lock() = Some(unprotect);
}

/// Arm/disarm the freed-stack quarantine (STACKQUARANTINE=1 at boot).
pub fn set_stack_quarantine_enabled(on: bool) {
    QUARANTINE_ENABLED.store(on, core::sync::atomic::Ordering::SeqCst);
}

/// Push a just-freed `alloc_base` into the ring; returns the `alloc_base` it
/// evicted (`0` if the slot was empty).
///
/// Eviction no longer implies "safe to unprotect + free": a stack that has aged
/// out of the diagnostic ring may still be the one a stale parked frame resumes
/// on under SMP. Bare-metal therefore treats the evicted block as permanently
/// retired instead of returning it to the shared buddy arena.
fn quar_ring_push(alloc_base: usize) -> usize {
    use core::sync::atomic::Ordering;
    let idx = QUAR_RING_IDX.fetch_add(1, Ordering::Relaxed) % QUAR_RING;
    QUAR_RING_SLOTS[idx].swap(alloc_base, Ordering::AcqRel)
}

/// Keep `base` in [`STACK_OVERFLOW`], never growing the list with its lock
/// held.
///
/// Growing it is an allocation, and an allocation can map memory and send a
/// TLB shootdown; a CPU spinning on this lock -- `Executor::new` pops from it
/// -- has interrupts off and never answers, and the two wait on each other
/// forever. So the bigger buffer is made with the lock let go, and the old
/// one freed the same way.
fn overflow_push(base: usize) {
    loop {
        let mut list = STACK_OVERFLOW.lock();
        if list.len() < list.capacity() {
            list.push(base);
            return;
        }
        let want = (list.capacity() * 2).max(16);
        drop(list);
        let mut bigger = alloc::vec::Vec::with_capacity(want);
        let mut list = STACK_OVERFLOW.lock();
        if list.capacity() >= want {
            // Someone else grew it meanwhile: try again with theirs.
            drop(list);
            drop(bigger);
            continue;
        }
        bigger.extend_from_slice(&list);
        let old = core::mem::replace(&mut *list, bigger);
        drop(list);
        drop(old);
    }
}

/// Install the hard guard bands a retired block is missing, and answer which
/// bands it has now as `(bottom, top)`.
///
/// All or nothing: a band installed here is taken away again if its partner
/// cannot be, so a block that stays soft does not keep a guard slot it will
/// never give back. The hooks are copied out of their locks first, for the
/// reason `Executor::new` does it.
fn harden_retired_guards(retired: &RetiredStack) -> (bool, bool) {
    let had = (retired.hard_guard_bottom, retired.hard_guard_top);
    if had.0 && had.1 {
        return had;
    }
    let install = *STACK_GUARD_INSTALL.lock();
    let remove = *STACK_GUARD_REMOVE.lock();
    let (Some(install), Some(remove)) = (install, remove) else {
        return had;
    };
    let bottom_base = retired.alloc_base;
    let top_base = retired.alloc_base + GUARD_SIZE + STACK_SIZE;
    let bottom = had.0 || install(bottom_base, GUARD_SIZE);
    let top = had.1 || install(top_base, TOP_GUARD_SIZE);
    if bottom && top {
        HARDENED_AT_RETIRE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        return (true, true);
    }
    if bottom && !had.0 {
        remove(bottom_base, GUARD_SIZE);
    }
    if top && !had.1 {
        remove(top_base, TOP_GUARD_SIZE);
    }
    had
}

/// Soft-guarded blocks that [`harden_retired_guards`] saved from the leak.
static HARDENED_AT_RETIRE: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

/// Soft-guarded retired blocks leaked, since boot.
static SOFT_LEAKED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// `(soft blocks given hard guards when they retired, soft blocks leaked)`.
pub fn soft_stack_retire_stats() -> (usize, usize) {
    use core::sync::atomic::Ordering::Relaxed;
    (HARDENED_AT_RETIRE.load(Relaxed), SOFT_LEAKED.load(Relaxed))
}

fn reclaim_retired_stack(slot: &mut RetiredStack) {
    let retired = *slot;
    if retired.alloc_base == 0 {
        return;
    }
    if retired.protected != 0 {
        // Copied out before the call, for the reason `Executor::new` copies
        // its guard hook: an `if let` on `*lock()` would hold the lock
        // through the shootdown.
        let unprotect = *STACK_QUAR_UNPROTECT.lock();
        if let Some(unprotect) = unprotect {
            let len = retired.protected;
            unprotect(retired.alloc_base + GUARD_SIZE + STACK_SIZE - len, len);
        }
    }
    // Never return a coroutine stack block to the shared buddy arena (`Global`):
    // it also backs userspace frames, and a retirement that turned out to be one
    // grace period early — a parked frame a frozen SMP sibling still resumes
    // onto — would let a stale kernel write corrupt whatever userspace page
    // reused the block, a silent fault the live-stack registry cannot catch (the
    // block left the registry at `Drop`). Keep every hard-guarded block in
    // coroutine-stack land: the fixed pool first, then the overflow retention
    // list, both with guards installed so reuse is a cheap re-poison.
    // A block that got a soft canary at birth -- the guard hook refused, most
    // often because the reserve of page-table frames for splitting a huge
    // mapping was spent -- gets its hard guards now, if the hook can give them
    // this time. It used to be leaked whole on the spot, and on a heap grown
    // into the linear map every new stack landed in a fresh 2 MiB region,
    // asked for a split frame, got none, and was leaked when it retired: the
    // heap grew again to make the next one, until it hit its ceiling (441
    // live 4 MiB blocks in the OOM report of 2026-11-20).
    let (bottom, top) = harden_retired_guards(&retired);
    let retired = RetiredStack {
        hard_guard_bottom: bottom,
        hard_guard_top: top,
        ..retired
    };
    if retired.hard_guard_bottom && retired.hard_guard_top {
        if !stack_pool_push(retired.alloc_base) {
            overflow_push(retired.alloc_base);
        }
        *slot = RetiredStack::EMPTY;
        return;
    }
    // A soft-guarded block cannot be pooled — `Executor::new`'s reuse path
    // assumes hard guards are already installed — and returning it to `Global` is
    // the exact aliasing above, so leak it instead. With the hardening above
    // this is left to blocks born before the hooks (early boot) and to bands
    // the hook still refuses at retirement (registry full, split reserve spent
    // again before the reclaim worker refilled it).
    //
    // Except a block from the vmap window. Giving it back there UNMAPS it:
    // its frames go to the frame allocator and its slot stays empty until a
    // TLB flush, so a write that turns out to be one grace period late
    // faults on an unmapped page instead of corrupting the next owner of the
    // frames. That is safer than the leak, which on a machine where every
    // stack came out soft ran the window dry and then sent every new stack
    // to the kernel heap until it hit its ceiling.
    let hooks = *STACK_BLOCK_HOOKS.lock();
    let remove = *STACK_GUARD_REMOVE.lock();
    if let (Some((_, free)), Some(remove)) = (hooks, remove) {
        // `free` wants the mapping as `alloc` made it: a band that did get
        // installed (one of the two) comes out first, as `trim_idle_stacks`
        // does for pooled blocks. For a heap block that is then leaked
        // anyway this only maps its own pages back.
        if retired.hard_guard_bottom {
            remove(retired.alloc_base, GUARD_SIZE);
        }
        if retired.hard_guard_top {
            remove(retired.alloc_base + GUARD_SIZE + STACK_SIZE, TOP_GUARD_SIZE);
        }
        if free(retired.alloc_base, ALLOC_SIZE) {
            SOFT_FREED_TO_VMAP.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            *slot = RetiredStack::EMPTY;
            return;
        }
    }
    let n = SOFT_LEAKED.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
    warn!(
        "[stack-retire] leaking soft-guarded retired stack {:#x} rather than returning it to the \
         shared arena (leaked {} so far)",
        retired.alloc_base, n,
    );
    *slot = RetiredStack::EMPTY;
}

/// Stacks [`observe_cpu_quiescent_locked`] takes out of the table in one
/// pass, to be reclaimed once the lock is let go.
const RECLAIM_BATCH: usize = 8;

/// What one pass took out of the table: the stacks, how many, and whether
/// more were ready than fit.
struct ReclaimBatch {
    stacks: [RetiredStack; RECLAIM_BATCH],
    len: usize,
    more: bool,
}

/// Note that `cpu` has passed a quiescent point, and take out of the table
/// (up to [`RECLAIM_BATCH`]) the stacks no CPU is waited on for any more.
///
/// They are reclaimed by the caller, **after** it lets the lock go: reclaiming
/// a protected stack unprotects its guard pages, which is a page-table change
/// and a TLB shootdown, and a CPU spinning on this lock -- a `spin::Mutex`,
/// with interrupts off -- never answers one. Both CPUs then wait on each other
/// forever.
fn observe_cpu_quiescent_locked(
    retired: &mut [RetiredStack; RETIRED_STACKS_CAP],
    cpu: Option<usize>,
) -> ReclaimBatch {
    let mut batch = ReclaimBatch {
        stacks: [RetiredStack::EMPTY; RECLAIM_BATCH],
        len: 0,
        more: false,
    };
    // Salida rapida: con la tabla vacia no hay nada que mirar. Lee
    // [`RETIRED_OCCUPIED`] -- el contador se mueve bajo este mismo cerrojo, que
    // el llamante ya tiene tomado, asi que aqui vale el numero exacto.
    if RETIRED_OCCUPIED.load(core::sync::atomic::Ordering::Relaxed) == 0
        && RETIRED_SPILLED.load(core::sync::atomic::Ordering::Relaxed) == 0
    {
        return batch;
    }
    let bit = match cpu {
        Some(cpu) if cpu < 64 => 1u64 << cpu,
        Some(_) => return batch,
        None => 0,
    };
    // The spill first: it holds the oldest blocks, those that did not fit.
    if RETIRED_SPILLED.load(core::sync::atomic::Ordering::Relaxed) != 0 {
        let mut spill = RETIRED_SPILL.lock();
        let mut i = 0;
        while i < spill.len() {
            spill[i].pending_cpus &= !bit;
            if spill[i].pending_cpus != 0 {
                i += 1;
                continue;
            }
            if batch.len == RECLAIM_BATCH {
                batch.more = true;
                i += 1;
                continue;
            }
            batch.stacks[batch.len] = spill.swap_remove(i);
            batch.len += 1;
            RETIRED_SPILLED.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
        }
    }
    for slot in retired.iter_mut() {
        if slot.alloc_base == 0 {
            continue;
        }
        slot.pending_cpus &= !bit;
        if slot.pending_cpus != 0 {
            continue;
        }
        if batch.len == RECLAIM_BATCH {
            // Ready, and left in the table with nothing pending: the next
            // pass (`cpu` None) takes it.
            batch.more = true;
            continue;
        }
        batch.stacks[batch.len] = *slot;
        batch.len += 1;
        *slot = RetiredStack::EMPTY;
        RETIRED_OCCUPIED.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
    }
    // Este barrido ha quitado el bit de `cpu` de todos los huecos: ya no hay
    // nada en la tabla que lo espere (ver [`RETIRED_PENDING_CPUS`]).
    if bit != 0 {
        RETIRED_PENDING_CPUS.fetch_and(!bit, core::sync::atomic::Ordering::Relaxed);
    }
    batch
}

/// Reclaim what [`observe_cpu_quiescent_locked`] took out, with the lock let go.
fn reclaim_batch(batch: &mut ReclaimBatch) {
    for slot in batch.stacks[..batch.len].iter_mut() {
        reclaim_retired_stack(slot);
    }
}

/// [`note_cpu_quiescent`] for the top of `Executor::run`'s loop, between two
/// polls: takes the global lock only when some retired block may still be
/// waiting on this CPU.
///
/// Between two polls this CPU stands on its own executor's stack, which it
/// holds claimed (so it is not a retired block: `Drop` leaks a claimed stack
/// instead of retiring it), and the only way it resumes a parked frame is the
/// `switch` in `run_until_idle`, which it has left. The same argument as the
/// halt point further down the same loop, already a quiescent point.
///
/// It has to be one: a CPU that always has another task to poll never halts,
/// and polls that never run past their time slice never send it back to
/// `run_until_idle` either. Such a CPU kept its bit in every retired block's
/// `pending_cpus` for as long as it stayed busy, the 1024-slot table filled
/// about two minutes after boot on a 20-CPU desktop, and every stack freed
/// after that was leaked whole (`[stack-retire] retired-stack table full`).
#[inline]
pub(crate) fn note_cpu_quiescent_between_polls(cpu: usize) {
    note_cpu_quiescent_if_waited_on(cpu)
}

/// CPUs running a thread in user mode right now, set by
/// [`note_cpu_entering_user`] and cleared by [`note_cpu_left_user`].
///
/// User mode is a quiescent state for the retired-stack grace period, as it
/// is for Linux's RCU (`rcu_user_enter`, context tracking): a CPU there holds
/// no reference to any parked frame. A block retired while a CPU is in it is
/// not made to wait for that CPU at all ([`retire_stack_after_grace`]),
/// because that CPU may stay there for good: a program that makes no system
/// call, on a CPU with nobody else to run, takes no turn back to the
/// scheduler, and with the tick stopped not even an interrupt. Waited for
/// like any other CPU, it held every stack freed meanwhile: compiling Eclipse
/// on itself (one `cc1` busy per CPU, thousands of short processes parking on
/// the served root) filled the vmap window and then the kernel heap with
/// ~2900 of them, and the kernel stopped on an allocation of one more.
///
/// One cache line per CPU: every system call enters and leaves user mode, so
/// a shared word would be written by every CPU on every one of them. Only a
/// retirement reads them all.
static CPUS_IN_USER: InUser =
    InUser([const { InUserFlag(core::sync::atomic::AtomicBool::new(false)) }; 64]);

#[repr(align(64))]
struct InUserFlag(core::sync::atomic::AtomicBool);

struct InUser([InUserFlag; 64]);

impl InUser {
    /// The CPUs in user mode now, as a mask.
    fn load(&self, order: Ordering) -> u64 {
        self.0
            .iter()
            .enumerate()
            .filter(|(_, f)| f.0.load(order))
            .fold(0, |mask, (cpu, _)| mask | 1u64 << cpu)
    }

    /// Put exactly the CPUs of `mask` in user mode (tests).
    #[cfg(test)]
    fn store(&self, mask: u64, order: Ordering) {
        for (cpu, f) in self.0.iter().enumerate() {
            f.0.store(mask & (1u64 << cpu) != 0, order);
        }
    }
}

/// CPUs halted in `Executor::run`'s idle halt right now, with `NOHZ=1`
/// ([`set_idle_quiescent`]). Linux RCU's dyntick-idle extended quiescent
/// state, for the retired-stack grace period: a CPU halted there stands on
/// its own executor's stack and resumes nothing but the instruction after
/// the halt -- the argument written at that halt for why reaching it is a
/// quiescent point holds for the whole time it stays there.
///
/// Needed once an idle CPU may sleep for a second instead of 50 ms: every
/// stack retired meanwhile would wait that long for it, and the 256-slot
/// table already overflowed on real hardware at 50 ms (16 blocks leaked
/// whole in the 2026-12-10 capture).
static CPUS_HALTED_IDLE: InUser =
    InUser([const { InUserFlag(core::sync::atomic::AtomicBool::new(false)) }; 64]);

/// Whether the idle halt is an extended quiescent state ([`CPUS_HALTED_IDLE`]).
static IDLE_QUIESCENT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Make the idle halt an extended quiescent state for this boot (`NOHZ=1`).
pub fn set_idle_quiescent(on: bool) {
    IDLE_QUIESCENT.store(on, Ordering::Relaxed);
}

/// This CPU is about to halt in `Executor::run` (`true`), or is back
/// (`false`). No-op unless [`set_idle_quiescent`].
#[inline]
pub(crate) fn note_cpu_halted_idle(halted: bool) {
    if !IDLE_QUIESCENT.load(Ordering::Relaxed) {
        return;
    }
    let cpu = crate::arch::cpu_id() as usize;
    if let Some(flag) = CPUS_HALTED_IDLE.0.get(cpu) {
        flag.0.store(halted, Ordering::SeqCst);
    }
}

/// A thread of this CPU is about to enter user mode: a quiescent point (see
/// [`CPUS_IN_USER`]), and from here until [`note_cpu_left_user`] one that
/// newly retired stacks do not wait for.
///
/// Sound for the reason the top of `Executor::run`'s loop is: the CPU
/// stands on the stack of the executor polling the thread, which it holds
/// claimed (a claimed stack is never a retired one), holds no reference to
/// any other parked frame, and only resumes one through the `switch` in
/// `run_until_idle`, which it has left. The bit is set with `SeqCst` after
/// that point, and a retiring CPU reads it with `SeqCst` after the block
/// became unreachable: a CPU seen in user mode then passed a quiescent state
/// after it.
#[inline]
pub fn note_cpu_entering_user() {
    let cpu = crate::arch::cpu_id() as usize;
    note_cpu_quiescent_if_waited_on(cpu);
    if let Some(flag) = CPUS_IN_USER.0.get(cpu) {
        flag.0.store(true, Ordering::SeqCst);
    }
}

/// The thread [`note_cpu_entering_user`] announced is back in the kernel:
/// newly retired stacks wait for this CPU again. Coming back is a quiescent
/// point too, the same one.
#[inline]
pub fn note_cpu_left_user() {
    let cpu = crate::arch::cpu_id() as usize;
    if let Some(flag) = CPUS_IN_USER.0.get(cpu) {
        flag.0.store(false, Ordering::SeqCst);
    }
    note_cpu_quiescent_if_waited_on(cpu);
}

#[inline]
fn note_cpu_quiescent_if_waited_on(cpu: usize) {
    if cpu < 64
        && RETIRED_PENDING_CPUS.load(core::sync::atomic::Ordering::Relaxed) & (1u64 << cpu) != 0
    {
        note_cpu_quiescent(cpu);
    }
}

pub(crate) fn note_cpu_quiescent(cpu: usize) {
    let mut cpu = Some(cpu);
    loop {
        let mut emptied = alloc::vec::Vec::new();
        let mut batch = {
            let mut retired = RETIRED_STACKS.lock();
            let batch = observe_cpu_quiescent_locked(&mut retired, cpu);
            // An emptied spill gives its buffer back (freed below, with the
            // locks let go); the next full table makes a new one.
            if RETIRED_SPILLED.load(core::sync::atomic::Ordering::Relaxed) == 0 {
                if let Some(mut spill) = RETIRED_SPILL.try_lock() {
                    if spill.is_empty() && spill.capacity() != 0 {
                        emptied = core::mem::take(&mut *spill);
                    }
                }
            }
            batch
        };
        drop(emptied);
        reclaim_batch(&mut batch);
        if !batch.more {
            return;
        }
        // This CPU's bit is gone from every slot already; what is left is
        // the ready ones that did not fit.
        cpu = None;
    }
}

/// Stacks leaked because the retired-stack table was full.
static RETIRED_OVERFLOW: AtomicUsize = AtomicUsize::new(0);
/// Stacks leaked because a CPU still stood on them at `Drop`.
static CLAIMED_AT_DROP_LEAKED: AtomicUsize = AtomicUsize::new(0);
/// Soft-guarded retired stacks given back to the vmap window instead of
/// being leaked: unmapped there, so a late write faults rather than
/// corrupting whatever the frames hold next.
static SOFT_FREED_TO_VMAP: AtomicUsize = AtomicUsize::new(0);
/// Stack blocks taken from the kernel heap and not yet given back. Each is a
/// 4 MiB buddy block: this number times four is what stacks cost the heap.
static HEAP_STACK_BLOCKS: AtomicUsize = AtomicUsize::new(0);

/// Where every coroutine stack block has gone, for the OOM report and
/// `/proc/perf/kernel`. Allocates nothing.
#[derive(Clone, Copy, Debug, Default)]
pub struct StackLeakStats {
    /// Blocks in the kernel heap now (each a 4 MiB buddy block).
    pub heap_blocks: usize,
    /// Leaked: the retired-stack table was full.
    pub table_full: usize,
    /// Leaked: soft-guarded at retirement, and not a vmap block.
    pub soft: usize,
    /// Soft-guarded at retirement, given back to the vmap window.
    pub soft_freed: usize,
    /// Leaked: a CPU still stood on the stack when its executor dropped.
    pub claimed_at_drop: usize,
    /// Waiting out a grace period in the retired table now.
    pub retired_waiting: usize,
    /// Idle in the pool and the overflow list now.
    pub pooled: usize,
    /// Every block that waited its grace period past the full table (in the
    /// spill, instead of being leaked), and the most there at once.
    pub spilled: usize,
    pub spill_peak: usize,
    /// The CPUs waited on whenever the table was full, ORed.
    pub full_waited_on: u64,
}

/// Whether any coroutine stack is a block of the kernel heap right now: one
/// [`stack_block_alloc`] took from the heap because there were no block
/// hooks or they said no, and that has not gone back to it.
///
/// What [`alloc_overlaps_live_stack`] is FOR. The `GlobalAlloc` tripwire asks
/// whether the heap handed out a block that is still somebody's stack, and
/// the heap can only do that with a stack it owns. A stack from the block
/// hooks (`vmap_stack` on x86_64) lies in a window of its own, never in the
/// heap's arena or the regions it grew into, so no heap block can overlap it
/// whatever the buddy does wrong. With the hooks in, every stack is one of
/// those, and the check is a scan of up to [`STACK_REG_BASE_HWM`] slots that
/// cannot hit -- on every allocation, for the rest of the boot once a burst
/// of parked waiters raised the mark (it never comes down). So the caller
/// asks this first: one load while it is zero.
///
/// The count goes up BEFORE the heap is asked for the block, and down only
/// after the block is off both registries and back in the heap, so a stack
/// the registry holds that came from the heap is always counted. Leaked heap
/// stacks stay counted, which only keeps the scan on.
#[inline]
pub fn heap_stacks_live() -> bool {
    HEAP_STACK_BLOCKS.load(core::sync::atomic::Ordering::Acquire) != 0
}

/// See [`StackLeakStats`].
pub fn stack_leak_stats() -> StackLeakStats {
    use core::sync::atomic::Ordering::Relaxed;
    StackLeakStats {
        heap_blocks: HEAP_STACK_BLOCKS.load(Relaxed),
        table_full: RETIRED_OVERFLOW.load(Relaxed),
        soft: SOFT_LEAKED.load(Relaxed),
        soft_freed: SOFT_FREED_TO_VMAP.load(Relaxed),
        claimed_at_drop: CLAIMED_AT_DROP_LEAKED.load(Relaxed),
        retired_waiting: RETIRED_OCCUPIED.load(Relaxed) + RETIRED_SPILLED.load(Relaxed),
        spilled: RETIRED_SPILLED_TOTAL.load(Relaxed),
        spill_peak: RETIRED_SPILL_PEAK.load(Relaxed),
        full_waited_on: RETIRED_FULL_WAITED_ON.load(Relaxed),
        pooled: {
            let pool = STACK_POOL.iter().filter(|s| s.load(Relaxed) != 0).count();
            // `try_lock`: this runs from the OOM report, maybe on a CPU
            // that holds the list's lock.
            pool + STACK_OVERFLOW.try_lock().map_or(0, |l| l.len())
        },
    }
}

/// Park `entry` in [`RETIRED_STACKS`], or past it in [`RETIRED_SPILL`] when
/// the table is full. `Err` with the spill's capacity when it is full too:
/// the caller grows it, unlocked.
fn retire_park(entry: RetiredStack) -> Result<(), usize> {
    use core::sync::atomic::Ordering;
    let mut retired = RETIRED_STACKS.lock();
    for slot in retired.iter_mut() {
        if slot.alloc_base == 0 {
            *slot = entry;
            RETIRED_OCCUPIED.fetch_add(1, Ordering::Relaxed);
            RETIRED_PENDING_CPUS.fetch_or(entry.pending_cpus, Ordering::Relaxed);
            return Ok(());
        }
    }
    RETIRED_FULL_WAITED_ON.fetch_or(entry.pending_cpus, Ordering::Relaxed);
    let mut spill = RETIRED_SPILL.lock();
    if spill.len() < spill.capacity() {
        // No allocation: the room is there already.
        spill.push(entry);
        let now = RETIRED_SPILLED.fetch_add(1, Ordering::Relaxed) + 1;
        RETIRED_SPILLED_TOTAL.fetch_add(1, Ordering::Relaxed);
        RETIRED_SPILL_PEAK.fetch_max(now, Ordering::Relaxed);
        RETIRED_PENDING_CPUS.fetch_or(entry.pending_cpus, Ordering::Relaxed);
        return Ok(());
    }
    // Full: the capacity a new buffer needs, made by the caller unlocked.
    Err(spill.capacity())
}

/// [`retire_park`], growing the spill with both locks let go when it is full
/// too. `false` when the heap would not give the room.
fn spill_retired_stack(entry: RetiredStack) -> bool {
    // A few rounds: another CPU may fill the room made between two.
    for _ in 0..4 {
        let cap = match retire_park(entry) {
            Ok(()) => return true,
            Err(cap) => cap,
        };
        let want = core::cmp::max(RETIRED_STACKS_CAP, cap.saturating_mul(2));
        let mut fresh: alloc::vec::Vec<RetiredStack> = alloc::vec::Vec::new();
        if fresh.try_reserve_exact(want).is_err() {
            return false;
        }
        let old = {
            let _retired = RETIRED_STACKS.lock();
            let mut spill = RETIRED_SPILL.lock();
            if spill.capacity() >= fresh.capacity() {
                // Someone grew it meanwhile: ours goes back unused.
                fresh
            } else {
                // Within the room reserved: no allocation under the locks.
                fresh.extend_from_slice(&spill);
                core::mem::replace(&mut *spill, fresh)
            }
        };
        drop(old);
    }
    false
}

fn retire_stack_after_grace(
    alloc_base: usize,
    hard_guard_bottom: bool,
    hard_guard_top: bool,
    protected: usize,
) {
    use core::sync::atomic::Ordering;

    let cpu = crate::arch::cpu_id() as usize;
    // Not the CPUs in user mode: see [`CPUS_IN_USER`]. Nor, with `NOHZ=1`,
    // those halted idle: see [`CPUS_HALTED_IDLE`].
    let mut pending = crate::runtime::executor_ready_mask()
        & !CPUS_IN_USER.load(Ordering::SeqCst)
        & !CPUS_HALTED_IDLE.load(Ordering::SeqCst);
    if cpu < 64 {
        pending &= !(1u64 << cpu);
    }

    note_cpu_quiescent(cpu);

    if pending == 0 {
        let mut slot = RetiredStack {
            alloc_base,
            hard_guard_bottom,
            hard_guard_top,
            protected,
            pending_cpus: 0,
        };
        reclaim_retired_stack(&mut slot);
        return;
    }

    let entry = RetiredStack {
        alloc_base,
        hard_guard_bottom,
        hard_guard_top,
        protected,
        pending_cpus: pending,
    };
    if spill_retired_stack(entry) {
        return;
    }

    let n = RETIRED_OVERFLOW.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 16 {
        error!(
            "[stack-retire] retired-stack table full while parking {:#x} (report {}/16) — \
             leaking the block instead of returning it to the allocator before quiescence \
             (cpus not yet quiescent: {:#x})",
            alloc_base,
            n,
            RETIRED_PENDING_CPUS.load(Ordering::Relaxed)
        );
    }
}

fn executor_alloc_id() -> usize {
    use core::sync::atomic::{AtomicUsize, Ordering};
    static EXECUTOR_ID: AtomicUsize = AtomicUsize::new(1);
    EXECUTOR_ID.fetch_add(1, Ordering::SeqCst)
}

fn note_first_executor_created(_hard_guard_bottom: bool, _hard_guard_top: bool) {
    use core::sync::atomic::{AtomicBool, Ordering};
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if LOGGED.swap(true, Ordering::SeqCst) {
        return;
    }
}

fn note_soft_guard_fallback(reason: &'static str) {
    use core::sync::atomic::{AtomicBool, Ordering};
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if LOGGED.swap(true, Ordering::SeqCst) {
        return;
    }
    // Soft canary still detects overflow, but later than an unmapped guard —
    // desktop bring-up previously reached rip=0 / [rsp0]=0x13446 first.
    error!(
        "stack_guard: HARD GUARD UNAVAILABLE ({}) — falling back to soft canary; \
         overflow may smash neighbouring heap before the next IRQ tripwire \
         (rip=0 / [rsp0]=0x13446 class)",
        reason
    );
}

/// [diag] Lock-free registry of live coroutine-stack allocations.
///
/// Kernel coroutine stacks and userspace VMO frames come out of the SAME
/// buddy arena (`zCore::memory`: `frame_alloc` and the `GlobalAlloc` impl both
/// call `HEAP.0.lock().allocate`). If that allocator ever hands the same block
/// to both, the consequences match the crashes in
/// `docs/README-crash-repro.md` exactly: a freshly created VMO is zero-filled,
/// which would blank a live kernel stack (`rip=0x0`, `[rsp0..3]=0`,
/// `region=usable` — an overflow would have faulted in the unmapped guard
/// instead), and userspace then writing its buffer sprays arbitrary bytes over
/// kernel stacks and heap objects (the mangled return addresses and the
/// clobbered `KObjectBase` name `String`).
///
/// Walking `GLOBAL_RUNTIME` to test that costs a `try_lock` per CPU, far too
/// much for an allocator hot path — and heavy enough to shift the timing that
/// reproduces the bug. This registry is plain atomics: registering is one
/// store, and a check is a handful of relaxed loads.
const MAX_TRACKED_STACKS: usize = 512;
static STACK_REG: [core::sync::atomic::AtomicUsize; MAX_TRACKED_STACKS] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; MAX_TRACKED_STACKS];
/// Live stacks that did not fit `STACK_REG` (the check is then incomplete;
/// reported so a silent gap is never mistaken for a clean result).
static STACK_REG_OVERFLOW: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
/// [`STACK_REG_BASE_HWM`]'s twin for this table, bounding
/// [`overlapping_live_stack`], which `frame_alloc` calls on every frame range
/// it hands out. Measured at 137 ns with no live stack and 146 with four.
/// The monotonicity and ordering arguments are the ones written out on
/// [`STACK_REG_BASE_HWM`]; nothing here differs but the array.
static STACK_REG_HWM: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Publish `[alloc_base, alloc_base + ALLOC_SIZE)` as a live stack.
fn register_stack(alloc_base: usize) {
    use core::sync::atomic::Ordering::{AcqRel, Relaxed};
    for (i, slot) in STACK_REG.iter().enumerate() {
        // Load first: see the note on `stack_reg_remove`. This table is the one
        // `overlapping_live_stack` reads from the frame allocator.
        if slot.load(Relaxed) != 0 {
            continue;
        }
        STACK_REG_HWM.fetch_max(i + 1, AcqRel);
        if slot
            .compare_exchange(0, alloc_base, AcqRel, Relaxed)
            .is_ok()
        {
            return;
        }
    }
    STACK_REG_OVERFLOW.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// Retract a stack registered by [`register_stack`].
fn unregister_stack(alloc_base: usize) {
    use core::sync::atomic::Ordering::{AcqRel, Relaxed};
    for slot in STACK_REG.iter() {
        if slot.load(Relaxed) != alloc_base {
            continue;
        }
        if slot
            .compare_exchange(alloc_base, 0, AcqRel, Relaxed)
            .is_ok()
        {
            return;
        }
    }
}

/// Publish a stack in BOTH registries, as one operation.
///
/// They hold the same set and exist for the same check, but they are read by
/// different callers: `STACK_REG` (via [`overlapping_live_stack`]) by the
/// frame allocator, `STACK_REG_BASE` (via [`alloc_overlaps_live_stack`]) by
/// the `GlobalAlloc` hook — and coroutine stacks are allocated through that
/// second one. The two inserts used to sit at opposite ends of
/// `Executor::new`, two guard installs (page-table splits with their TLB
/// shootdowns) and a 2.6 MiB poison loop apart, so for the length of that
/// window a stack was refused to the frame allocator and waved past the hook
/// that actually hands stacks out. One function, one call site, no window.
fn publish_live_stack(alloc_base: usize) {
    register_stack(alloc_base);
    stack_reg_insert(alloc_base);
}

/// Retract a stack from both registries. The twin of [`publish_live_stack`];
/// a stack left in either one is a permanent false positive, and a false
/// positive here is a `panic!` inside the global allocator.
fn retract_live_stack(alloc_base: usize) {
    stack_reg_remove(alloc_base);
    unregister_stack(alloc_base);
}

/// [diag] Does `[start, start + len)` overlap a live coroutine-stack
/// allocation (guards included)? Returns the offending stack's alloc base.
///
/// Intended for the allocator to call on every block it is about to hand out:
/// an overlap means the block is already spoken for, and reporting it *at
/// hand-out* names the aliasing before any corruption happens — unlike a
/// canary or a watchpoint, which can only report damage after the fact.
/// Saturates on an overflowing end for the same reason as its twin: `?` on a
/// `checked_add` returned `None`, which this function spells "no overlap" —
/// the one answer a range it cannot even measure must not give.
pub fn overlapping_live_stack(start: usize, len: usize) -> Option<usize> {
    let end = start.saturating_add(len);
    // See [`STACK_REG_HWM`], and [`STACK_REG_BASE_HWM`] for why this is sound.
    let hwm = STACK_REG_HWM.load(core::sync::atomic::Ordering::Acquire);
    for slot in STACK_REG[..hwm.min(STACK_REG_SLOTS)].iter() {
        let base = slot.load(core::sync::atomic::Ordering::Acquire);
        if base != 0 && start < base.saturating_add(ALLOC_SIZE) && base < end {
            return Some(base);
        }
    }
    None
}

/// [diag] Live stacks that could not be tracked; non-zero means
/// [`overlapping_live_stack`] can return false negatives.
pub fn untracked_live_stacks() -> usize {
    STACK_REG_OVERFLOW.load(core::sync::atomic::Ordering::Relaxed)
}

// ── Spine-slot registry (null-exec hunt, generation 2) ───────────────────────
//
// Every surviving `[null-exec]` capture is the SAME instruction-level event:
// a `ret` at `stack_top - 0x508` pops zero. Static frame math pins that slot:
// `executor_entry` leaves rsp at `top - 0x8`; `run_executor`'s prologue
// (6 pushes + `sub 0x4C8`) leaves rsp at `top - 0x500`; its `call p.run()`
// therefore pushes the return-into-`run_executor` qword at `top - 0x508`.
// That qword is WRITE-ONCE for the executor's whole life: `Executor::run`
// never returns for a strong executor, no legitimate call chain re-pushes at
// that depth while `run` is live, and IRQ frames only grow downward from the
// interrupted rsp (always below). Yet in six captures it reads 0 with a
// ~0x400-byte all-zero blob above it — a foreign write.
//
// So: publish each live executor's spine slot (address + expected value)
// here. Two consumers:
//  * `kernel-hal`'s watchpoint module arms DR0-DR3 with the first four slots
//    on every CPU — the corruptor's store traps with ITS rip in the frame.
//  * The timer tick calls [`spine_verify`], a ≤16-load sweep that reports the
//    smash (and the zero blob's exact extent) within one tick of the write,
//    even if the debug registers miss it.
//
// Registration brackets exactly the write-once window: register at
// `Executor::run` entry (the slot was just written by the `call`), unregister
// at `run`'s only `return` (before `run_executor`'s post-run calls
// legitimately re-push there) and in `Drop` (covers the abandon path, where
// `run` never returns). A pool re-poison can only touch an UNREGISTERED slot,
// so any hit on a registered slot is the corruptor.

/// Registry capacity: two slots per CPU this kernel can run on.
///
/// Live executors are one strong executor per CPU plus that CPU's parked
/// weaks, so the bound has to come from the CPU count and not from a guess.
/// It was a flat 16 and "16 is generous" — on a 20-thread desktop (two RTX
/// 2060 Super, `-smp 20`) the strong executors alone overflowed it: four
/// `[spine] registry full (16 slots): executor id=17..20 goes UNWATCHED`
/// lines 4.47 s into a real boot, i.e. the null-exec hunt reported a clean
/// sweep on a machine where four live executors were watched by nobody.
/// `MAX_CORE_NUM` is what every other per-CPU array in the system is sized
/// by, and the sibling [`STACK_POOL_CAP`] took the same lesson from a GL=1
/// spawn burst.
///
/// Cost is a sweep of this many atomic loads per timer tick, with an early
/// `continue` on every empty slot, and `4 * 8 * SPINE_SLOTS` bytes of BSS —
/// 4 KiB. The overflow counter and its message stay: `weak_executors` is a
/// `Vec` with no cap, so no constant can promise "always enough", and a
/// blind spot nobody counts still reads exactly like a clean run.
pub const SPINE_SLOTS: usize = 2 * lock::MAX_CORE_NUM;
static SPINE_ADDR: [core::sync::atomic::AtomicUsize; SPINE_SLOTS] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; SPINE_SLOTS];
static SPINE_VAL: [core::sync::atomic::AtomicU64; SPINE_SLOTS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; SPINE_SLOTS];
static SPINE_EXEC: [core::sync::atomic::AtomicUsize; SPINE_SLOTS] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; SPINE_SLOTS];
static SPINE_BASE: [core::sync::atomic::AtomicUsize; SPINE_SLOTS] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; SPINE_SLOTS];
static SPINE_ACCESS: spin::Mutex<()> = spin::Mutex::new(());
/// Bumped on every register/unregister for watchpoint re-sync.
static SPINE_GEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// One full smash report is enough; later mismatches only bump this.
static SPINE_SMASHES: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// Registrations the table had no room for, i.e. live executors whose spine
/// slot is watched by nobody. Monotonic, like the stack registries'
/// [`STACK_REG_OVERFLOW`] — and for the same reason: the whole hunt is built on
/// "a hit on a registered slot is the corruptor", so a slot that never got
/// registered is a blind spot, and a blind spot nobody counts reads exactly
/// like a clean run.
static SPINE_OVERFLOW: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// One past the highest slot index this boot has ever occupied.
///
/// **Why a high-water mark.** The registry is `2 * MAX_CORE_NUM` = 128 slots
/// because a 20-thread desktop overflowed a flat 16, and `spine_verify` runs
/// from the timer tick on EVERY CPU, so the sweep's length was 128 regardless
/// of how many executors the machine actually has. On a two-CPU boot that is
/// 126 loads of empty slots per tick per CPU; at `-smp 20` it is 5.000 sweeps
/// a second, each reading 16 cachelines of `SPINE_ADDR` that other CPUs write
/// whenever they register or retire an executor.
///
/// `spine_register` always takes the lowest free slot, so the occupied slots
/// stay packed at the bottom and this is the length of the packed region: on a
/// two-CPU boot a handful, at `-smp 20` a few dozen, never 128 unless 128 were
/// genuinely live at once. It does not shrink — a mark that fell back would
/// have to be recomputed under the same lock it exists to shorten, and the
/// peak is what bounds the array anyway.
///
/// It is also the "nothing is registered yet" test: zero means the sweep can
/// return without taking `SPINE_ACCESS` at all, which is what every CPU's tick
/// does before the first executor is born.
static SPINE_HIGH: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// How far a sweep of the spine registry has to go. See [`SPINE_HIGH`].
#[inline]
fn spine_high() -> usize {
    SPINE_HIGH
        .load(core::sync::atomic::Ordering::Acquire)
        .min(SPINE_SLOTS)
}

fn spine_register(slot: usize, val: u64, exec_id: usize, stack_base: usize) {
    use core::sync::atomic::Ordering::{AcqRel, Relaxed, Release};
    let _interrupts = crate::InterruptGuard::new(false);
    let _access = SPINE_ACCESS.lock();
    for i in 0..SPINE_SLOTS {
        // Load first: see the note on `stack_reg_remove`. `spine_verify` sweeps
        // this same array from the timer tick on every CPU.
        if SPINE_ADDR[i].load(Relaxed) != 0 {
            continue;
        }
        if SPINE_ADDR[i]
            .compare_exchange(0, usize::MAX, AcqRel, Relaxed)
            .is_ok()
        {
            // Payload first, then the real address (Release) so a concurrent
            // sweep never pairs the new address with a stale expected value.
            SPINE_VAL[i].store(val, Relaxed);
            SPINE_EXEC[i].store(exec_id, Relaxed);
            SPINE_BASE[i].store(stack_base, Relaxed);
            SPINE_ADDR[i].store(slot, Release);
            // Before the generation bump, so a sweep that reacts to the new
            // generation already sees a mark that covers slot `i`.
            SPINE_HIGH.fetch_max(i + 1, Release);
            SPINE_GEN.fetch_add(1, Release);
            return;
        }
    }
    drop(_access);
    drop(_interrupts);
    // Full: this executor's slot goes unwatched. Best-effort as a diagnostic,
    // but not silent — 16 slots cover "CPUs + parked weaks" and the sibling
    // pool's cap of 32 was already found too small by a GL=1 burst, so say so
    // rather than letting the hunt look armed while the victim is unwatched.
    let n = SPINE_OVERFLOW.fetch_add(1, Relaxed) + 1;
    if n <= 4 {
        error!(
            "[spine] registry full ({} slots): executor id={} slot {:#x} goes UNWATCHED \
             (dropped {} so far) — a smash on it will be seen by neither the debug \
             registers nor the tick sweep",
            SPINE_SLOTS, exec_id, slot, n,
        );
    }
}

/// Spine registrations dropped because the table was full: live executors whose
/// slot no watchpoint covers and no sweep reads. Non-zero means the hunt has
/// blind spots; zero means every live executor was watched.
pub fn unwatched_spine_slots() -> usize {
    SPINE_OVERFLOW.load(core::sync::atomic::Ordering::Relaxed)
}

fn spine_unregister(slot: usize) {
    use core::sync::atomic::Ordering::{AcqRel, Relaxed, Release};
    let _interrupts = crate::InterruptGuard::new(false);
    let _access = SPINE_ACCESS.lock();
    for i in 0..spine_high() {
        if SPINE_ADDR[i]
            .compare_exchange(slot, 0, AcqRel, Relaxed)
            .is_ok()
        {
            SPINE_GEN.fetch_add(1, Release);
            return;
        }
    }
}

/// Drop-path unregister: clear any entry whose slot lies on this stack. Covers
/// abandoned executors (their `run` never returned) right before the stack is
/// pooled/freed — the pool re-poison must not fire the watch.
fn spine_unregister_by_stack(stack_base: usize) {
    use core::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
    let _interrupts = crate::InterruptGuard::new(false);
    let _access = SPINE_ACCESS.lock();
    let lo = stack_base;
    let hi = stack_base + STACK_SIZE;
    for i in 0..spine_high() {
        let a = SPINE_ADDR[i].load(Acquire);
        if a != 0 && a != usize::MAX && a >= lo && a < hi {
            if SPINE_ADDR[i]
                .compare_exchange(a, 0, SeqCst, Relaxed)
                .is_ok()
            {
                SPINE_GEN.fetch_add(1, Release);
            }
        }
    }
}

/// Registration generation, for per-CPU debug-register re-sync.
pub fn spine_gen() -> u64 {
    SPINE_GEN.load(core::sync::atomic::Ordering::Acquire)
}

/// First `out.len()` registered spine-slot addresses (0-padded).
pub fn spine_snapshot(out: &mut [usize]) -> usize {
    use core::sync::atomic::Ordering::Acquire;
    let mut n = 0;
    for i in 0..SPINE_SLOTS {
        if n >= out.len() {
            break;
        }
        let a = SPINE_ADDR[i].load(Acquire);
        if a != 0 && a != usize::MAX {
            out[n] = a;
            n += 1;
        }
    }
    for s in out[n..].iter_mut() {
        *s = 0;
    }
    n
}

/// Is `addr` currently a registered spine slot? (`#DB` handler filter: a hit
/// on an unregistered slot is pool-poison/reuse noise, not the corruptor.)
/// Returns the owning executor id when registered.
pub fn spine_owner_of(addr: usize) -> Option<usize> {
    use core::sync::atomic::Ordering::{Acquire, Relaxed};
    // The two values the table uses for itself, which no slot address can be:
    // `0` is an empty entry and `usize::MAX` is one being reserved. Matching on
    // either handed back whatever executor id the entry held last — a stale one
    // for an empty entry, an unpublished one for a reserving entry — so the
    // caller would read "registered, and this is the victim" for an address
    // nobody is watching, and then dereference it. Today's one caller filters
    // both out before asking (`ours()` drops a disabled register), which is why
    // this has never fired; the filter belongs here, where the promise is made.
    if addr == 0 || addr == usize::MAX {
        return None;
    }
    for i in 0..SPINE_SLOTS {
        if SPINE_ADDR[i].load(Acquire) == addr {
            return Some(SPINE_EXEC[i].load(Relaxed));
        }
    }
    None
}

/// Copy a registered return slot while retirement and reuse are excluded.
/// IRQ/debug handlers skip a busy registry instead of waiting on it.
pub fn spine_sample(addr: usize) -> Option<(usize, u64)> {
    crate::run_with_intr_saved_off! {
        let _access = SPINE_ACCESS.try_lock()?;
        for i in 0..SPINE_SLOTS {
            let registered = SPINE_ADDR[i].load(Ordering::Acquire);
            if registered == 0 || registered == usize::MAX || registered != addr {
                continue;
            }
            let exec_id = SPINE_EXEC[i].load(Ordering::Relaxed);
            // SAFETY: registration publishes an initialized, aligned return
            // slot; the registry guard keeps its stack alive until this read.
            let value = unsafe { core::ptr::read_volatile(addr as *const u64) };
            return Some((exec_id, value));
        }
        return None;
    }
}

/// The value `addr` was registered with (what [`spine_verify`] expects it to
/// hold), if it is a registered slot. Like [`spine_sample`], a busy registry
/// answers `None` instead of waiting. The `#DB` handler compares it with the
/// sampled word: a slot that still holds it was not written, whatever the
/// debug registers said.
pub fn spine_expected(addr: usize) -> Option<u64> {
    crate::run_with_intr_saved_off! {
        let _access = SPINE_ACCESS.try_lock()?;
        if addr == 0 || addr == usize::MAX {
            return None;
        }
        for i in 0..SPINE_SLOTS {
            if SPINE_ADDR[i].load(Ordering::Acquire) == addr {
                return Some(SPINE_VAL[i].load(Ordering::Relaxed));
            }
        }
        return None;
    }
}

/// One detected spine smash, for the caller (kernel-hal's timer tick) to
/// print with its IRQ-safe spin serial writer — no logging happens here, so
/// this is callable from IRQ context without touching the console lock.
#[derive(Clone, Copy)]
pub struct SpineSmash {
    /// How many smashes had been seen before this one (0 = first).
    pub ordinal: usize,
    /// The victim executor's id.
    pub exec_id: usize,
    /// The overwritten spine slot's address.
    pub slot: usize,
    /// The write-once value the slot must hold (return into `run_executor`).
    pub expected: u64,
    /// What the slot holds now.
    pub found: u64,
    /// The victim stack's usable range.
    pub stack_base: usize,
    pub stack_top: usize,
    /// The inspected range: only the registered immutable return word.
    /// These addresses are diagnostic numbers, not a lease to read stack memory.
    pub blob_lo: usize,
    pub blob_hi: usize,
}

/// Timer-tick sweep: verify every registered spine slot still holds its
/// expected return address. Detection runs within one tick of the write —
/// usually BEFORE the victim unwinds into the fatal `ret` — and returns the
/// first mismatch's facts for the caller to report. A ≤16-load sweep when
/// nothing is wrong.
pub fn spine_verify() -> Option<SpineSmash> {
    use core::sync::atomic::Ordering::{Acquire, Relaxed};
    // Do not allow local preemption while holding the registry lifetime lock.
    // IRQ callers never spin; unregister/reuse waits until the protected read
    // finishes. Registered return words are immutable until unregister, unlike
    // arbitrary surrounding frame words, which must not be scanned.
    // One relaxed-ish load before anything else: with no registration yet
    // there is nothing to verify, and this is the common case on every CPU's
    // tick until the first executor is born. It also keeps the global
    // `SPINE_ACCESS` CAS off the tick in that window.
    let high = spine_high();
    if high == 0 {
        return None;
    }
    let _interrupts = crate::InterruptGuard::new(false);
    let _access = SPINE_ACCESS.try_lock()?;
    for i in 0..high {
        let a = SPINE_ADDR[i].load(Acquire);
        if a == 0 || a == usize::MAX {
            continue;
        }
        let expect = SPINE_VAL[i].load(Relaxed);
        let exec_id = SPINE_EXEC[i].load(Relaxed);
        let base = SPINE_BASE[i].load(Relaxed);
        // SAFETY: registration pins this aligned return word's stack lifetime,
        // and its normal writer cannot return/reuse it until unregister obtains
        // the same lock. Only an independently invalid smash can modify it.
        let now = unsafe { core::ptr::read_volatile(a as *const u64) };
        if now == expect {
            continue;
        }
        let ordinal = SPINE_SMASHES.fetch_add(1, Relaxed);
        // Self-heal the expectation so the SAME unrepaired slot is reported
        // once, not at tick rate forever — while a FUTURE write to it (or to
        // any other slot) still re-triggers detection.
        SPINE_VAL[i].store(now, Relaxed);
        let top = base + STACK_SIZE;
        return Some(SpineSmash {
            ordinal,
            exec_id,
            slot: a,
            expected: expect,
            found: now,
            stack_base: base,
            stack_top: top,
            blob_lo: a,
            blob_hi: a + 8,
        });
    }
    None
}

// ── Dedicated executor-stack pool (SMP `[null-exec]` fix) ─────────────────────
//
// Executor stacks (`ALLOC_SIZE` each) come out of the SAME buddy heap as every
// `Vec`/`Box`. Returning a freed stack to that heap lets a later
// zero-initialising allocation land on it; under SMP a coroutine can still be
// racing on that block, and the zero-fill blanks its saved return addresses ->
// `RET` to 0 (the multi-core-ONLY `[null-exec]`: single-core soaks of 55 min /
// 400+ respawn cycles never hit it, a `-smp 4` boot triple-faults in ~10 min).
// Keeping freed stacks in a stack-ONLY free list means heap `Box`/`Vec` memory
// and executor-stack memory can never overlap, which removes that corruption
// class at the root. Pooled blocks keep their hard guard pages installed and
// their `[guard|usable|guard]` layout, so reuse is just a re-poison of the
// usable region — no unmap/remap churn and no TLB shootdowns (unlike the
// diagnostic quarantine). Under GL=1 the compositor can spawn and kill 30+
// threads in rapid bursts across 4 CPUs; the old cap of 32 overflowed, letting
// freed stack memory reach the general heap and trigger the SMP [null-exec]
// corruption. 128 covers a ~4×30 peak burst with headroom
// (balanced create/free keeps the pool near-empty in steady state).
const STACK_POOL_CAP: usize = 128;
static STACK_POOL: [core::sync::atomic::AtomicUsize; STACK_POOL_CAP] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; STACK_POOL_CAP];

/// Overflow retention for freed hard-guarded stack blocks when [`STACK_POOL`] is
/// full. A coroutine stack block must NEVER be returned to the shared buddy
/// arena (`Global`): that arena also backs userspace VMO frames, so a stack that
/// reaches it and is later handed to userspace can be corrupted by a stale
/// SMP-late write to a parked frame the retirement grace period reclaimed one
/// period too early. The live-stack registry cannot flag that (the block left
/// the registry at `Drop`), so it surfaces as a silent SIGSEGV in an innocent
/// process — e.g. the wallpaper renderer faulting in bounds-checked code with a
/// float-heavy stack and no `[double-alloc]`. Keeping every freed block in
/// coroutine-stack land (pool first, this list once the pool is full, both with
/// hard guards still installed) removes that aliasing at the root. Retained
/// blocks are re-handed by [`stack_pool_pop`], so the cost is bounded by peak
/// concurrent stacks, not cumulative churn.
static STACK_OVERFLOW: spin::Mutex<alloc::vec::Vec<usize>> =
    spin::Mutex::new(alloc::vec::Vec::new());

/// Take a pooled stack block (its `alloc_base`, hard guards already installed),
/// or `None` if the pool is empty. The fixed array is scanned lock-free (one
/// atomic swap per slot); the overflow retention list is checked last.
fn stack_pool_pop() -> Option<usize> {
    use core::sync::atomic::Ordering::{AcqRel, Relaxed};
    for slot in STACK_POOL.iter() {
        // A relaxed load before the swap. In steady state the pool is
        // near-empty (creates and frees balance), so the old unconditional
        // `swap` wrote all `STACK_POOL_CAP` slots to learn there was nothing
        // there -- 128 read-modify-writes, taking 128 cachelines exclusively,
        // on every `Executor::new`, which is once per mid-poll preemption on
        // every CPU. See the note on `stack_reg_remove`.
        if slot.load(Relaxed) == 0 {
            continue;
        }
        let base = slot.swap(0, AcqRel);
        if base != 0 {
            return Some(base);
        }
    }
    STACK_OVERFLOW.lock().pop()
}

/// Return a hard-guarded stack block to the pool. `false` if the pool is full
/// (the caller must free it to the heap instead). Lock-free.
fn stack_pool_push(alloc_base: usize) -> bool {
    use core::sync::atomic::Ordering::{AcqRel, Relaxed};
    for slot in STACK_POOL.iter() {
        if slot.load(Relaxed) != 0 {
            continue;
        }
        if slot
            .compare_exchange(0, alloc_base, AcqRel, Relaxed)
            .is_ok()
        {
            return true;
        }
    }
    false
}

/// Releases of a resume claim by a CPU that did not hold it
/// ([`Executor::release_resume`]): each one is a bug in who owns a stack.
static RESUME_CLAIM_SLIPS: AtomicUsize = AtomicUsize::new(0);

/// How many resume-claim releases were reported as slips since boot. Only
/// the first 16 are logged; this keeps counting.
pub fn resume_claim_slips() -> usize {
    RESUME_CLAIM_SLIPS.load(Ordering::Relaxed)
}

impl Executor {
    /// [`Executor::try_new`], or the kernel's OOM report when no stack
    /// block can be had: for the executors a CPU cannot do without (its
    /// first, and the one that replaces a dead frame).
    pub fn new(task_collection: Arc<TaskCollection>) -> Pin<Box<Self>> {
        match Self::try_new(task_collection) {
            Some(executor) => executor,
            // `handle_alloc_error`, not `expect`: the kernel's OOM report
            // (heap figures, why growth was refused, the heaviest allocation
            // sites) runs from the alloc error handler.
            None => alloc::alloc::handle_alloc_error(ALLOC_LAYOUT),
        }
    }

    /// A new executor, or `None` when there is no stack block for it in the
    /// pool, the block hooks or the heap. A mid-poll preemption asks this
    /// way: with no stack it lets the frozen poll go on instead of stopping
    /// the kernel (see `Runtime::downgrade_strong_executor`).
    pub fn try_new(task_collection: Arc<TaskCollection>) -> Option<Pin<Box<Self>>> {
        // Reuse a pooled stack if one is available (its hard guards are already
        // installed); otherwise carve a fresh block from the heap and install
        // guards below. Pooling keeps freed executor stacks out of the general
        // heap — see `STACK_POOL` — so a zero-init allocation can never blank a
        // live coroutine's stack.
        let pooled = stack_pool_pop();
        let alloc_base = match pooled {
            Some(base) => base,
            None => stack_block_try_alloc()?,
        };
        debug_assert_eq!(alloc_base % PAGE_SIZE, 0);
        // Both registries, together, right here.
        //
        // They hold the same set and exist for the same check, but they are
        // read by different callers: `STACK_REG` (via `overlapping_live_stack`)
        // by the frame allocator, `STACK_REG_BASE` (via
        // `alloc_overlaps_live_stack`) by the `GlobalAlloc` hook — and
        // coroutine stacks are allocated through that second one. The insert
        // for it used to sit at the far end of this function, after two guard
        // installs (page-table splits with their TLB shootdowns) and a 2.6 MiB
        // poison loop, carrying a comment that said it recorded the stack
        // "from the first instant it can be aliased". The first instant is the
        // one above, where `Global.allocate` returned; everything between was
        // a window in which a block aliasing this stack could be handed out on
        // another CPU and the hook would wave it through — which is exactly
        // the `[double-alloc]` these registries were added to catch.
        publish_live_stack(alloc_base);
        let stack_base = alloc_base + GUARD_SIZE;
        let top_guard_base = stack_base + STACK_SIZE;
        // Prefer unmapped guards (hard). Soft canary only if hooks are missing
        // or install refuses (e.g. huge-page leaf). Bare-metal boot must call
        // `stack_guard::init` before the first `Executor::new`
        // (`warm_runtimes` right after hooks).
        //
        // Install bottom and top separately (hook API is one range per call;
        // stack_guard stores each base independently). A POOLED block already
        // has its hard guards installed (they were never removed while pooled),
        // so skip the install and report both hard.
        let (hard_guard_bottom, hard_guard_top) = if pooled.is_some() {
            (true, true)
        } else {
            // The hook out of its lock first: a `match` on `*lock()` keeps
            // the guard for the whole match, and installing a guard unmaps a
            // page -- a TLB shootdown -- while another CPU's `Executor::new`
            // spins on this lock with interrupts off and never answers it.
            let install = *STACK_GUARD_INSTALL.lock();
            match install {
                Some(f) => {
                    let ok_bottom = f(alloc_base, GUARD_SIZE);
                    if !ok_bottom {
                        note_soft_guard_fallback(
                            "bottom install refused (huge PTE / unmap failed)",
                        );
                    }
                    let ok_top = f(top_guard_base, TOP_GUARD_SIZE);
                    if !ok_top {
                        note_soft_guard_fallback("top install refused (huge PTE / unmap failed)");
                    }
                    (ok_bottom, ok_top)
                }
                None => {
                    note_soft_guard_fallback("hooks not registered yet");
                    (false, false)
                }
            }
        };
        if !hard_guard_bottom {
            unsafe {
                let p = alloc_base as *mut u64;
                for i in 0..GUARD_WORDS {
                    core::ptr::write_volatile(p.add(i), STACK_CANARY ^ i as u64);
                }
            }
            SOFT_GUARD_EXECUTORS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        } else {
            HARD_GUARD_EXECUTORS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        // Poison usable stack before context is written on top. Fresh buddy
        // pages are BSS-zero; a RET into never-used slots was rip=0 / [rsp]=0.
        // Non-zero poison makes that a distinctive bad-RIP #PF instead.
        //
        // **This is almost all of a mid-poll preemption.** A thread the timer
        // interrupts inside a poll freezes its frame as a weak executor and
        // the CPU continues in a NEW one, so every such preemption runs this
        // function; with the stack pool warm (the steady state) every other
        // step is a pool pop, two registry inserts and three quarantine
        // sweeps, about 150 ns in total, against ~104.000 ns here. The
        // `executor::stack_birth_benches` rows carry the table.
        //
        // The loop used to be `write_volatile` per word. A volatile write has
        // to happen exactly as written, so the compiler could neither widen
        // the stores nor vectorise them: what ran was one 8-byte store per
        // iteration, 262.144 times. `fill` writes the SAME bytes over the same
        // region and lets the compiler pick the store width, which on the host
        // is 103.600 ns -> 77.400 ns, a quarter off every mid-poll preemption
        // (`poison_a_whole_stack_one_volatile_word_at_a_time` against
        // `poison_a_whole_stack_with_a_fill_and_a_fence`; the sibling test
        // `the_fill_and_the_volatile_loop_write_the_same_bytes` pins that the
        // two write the same thing).
        //
        // The `volatile` was never about ordering or about another CPU seeing
        // these stores -- a block only reaches here after the grace period has
        // retired it, so nobody else may touch it -- it was about the stores
        // not being dropped as dead. The compiler fence below is what says
        // that, and says it once instead of 262.144 times.
        // SAFETY: `[stack_base, stack_base + STACK_SIZE)` is this block's usable
        // region, mapped and 8-aligned, and this executor is its only owner
        // until it publishes itself below.
        //
        // A block that did not come from the pool is poisoned whole. The
        // bound reads the page table's dirty bits, and a fresh vmap stack is
        // fresh frames in fresh entries: every page present and clean, so the
        // bound said "nothing written" and nothing was poisoned -- the stack
        // started out holding whatever its recycled frames last held, old
        // kernel stacks' return addresses included, which a stray RET then
        // follows and every stack scan reads as real frames. (A heap block's
        // pages read dirty and were poisoned whole anyway.)
        if pooled.is_some() {
            unsafe { poison_usable_region_bounded(stack_base, STACK_SIZE) };
        } else {
            unsafe { poison_usable_region_whole(stack_base, STACK_SIZE) };
        }
        note_first_executor_created(hard_guard_bottom, hard_guard_top);
        let mut pin_executor = Pin::new(Box::new(Executor {
            id: executor_alloc_id(),
            task_collection,
            stack_base,
            hard_guard_bottom,
            hard_guard_top,
            context: ExecuterContext::default(),
            #[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
            context_data: core::cell::UnsafeCell::new(ContextData::default()),
            task_id: AtomicUsize::new(0),
            state: AtomicU8::new(ExecutorState::UNUSED as u8),
            current_task: AtomicPtr::new(core::ptr::null_mut()),
            current_waker: AtomicPtr::new(core::ptr::null_mut()),
            run_started: AtomicBool::new(false),
            scheduler_critical: AtomicBool::new(false),
            return_cr3_pin: spin::Mutex::new(None),
            abandoned: AtomicBool::new(false),
            force_replace: AtomicBool::new(false),
            resume_claim: ResumeClaim::new(),
            waits_kick: AtomicBool::new(false),
            parked_ns: core::sync::atomic::AtomicU64::new(0),
        }));

        pin_executor.init_stack_and_context();

        trace!(
            "stack top 0x{:x} executor addr 0x{:x}, pgbr = 0x{:x}",
            pin_executor.context.get_sp(),
            pin_executor.context.get_pc(),
            pin_executor.context.get_pgbr(),
        );
        Some(pin_executor)
    }

    // stack layout: [executor_addr | context ]
    fn init_stack_and_context(&mut self) {
        let mut stack_top = self.stack_base + STACK_SIZE;
        let self_addr = self as *const Self as usize;
        #[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
        {
            stack_top = unsafe { push_stack(stack_top, [self_addr, 0usize]) };
            *self.context_data.get_mut() = ContextData::new(
                executor_entry as *const () as usize,
                stack_top,
                crate::arch::pg_base_register(),
            );
            self.context.set_context(self.context_data.get() as usize);
        }
        #[cfg(target_arch = "x86_64")]
        {
            stack_top = unsafe { push_stack(stack_top, self_addr) };
            let context_data = ContextData::new(
                executor_entry as *const () as usize,
                stack_top,
                crate::arch::pg_base_register(),
            );
            stack_top = unsafe { push_stack(stack_top, context_data) };
            self.context.set_context(stack_top);
        }
    }

    #[inline(never)]
    pub fn run(&self) {
        assert!(
            !self.run_started.swap(true, Ordering::AcqRel),
            "executor polling loop entered twice"
        );
        let critical = SchedulerCritical::new(&self.scheduler_critical);
        // Spine-slot capture (see the registry above): at this point our
        // caller `run_executor`'s `call` has just written the
        // return-into-`run_executor` qword at `stack_top - 0x508`, and it must
        // stay untouched until `run` returns. `[rbp + 8]` at function entry IS
        // that slot (frame pointers are enabled build-wide; `run`'s prologue
        // pushed rbp and set rbp = rsp, so rbp + 8 = entry rsp = &return
        // address). Validate geometry + a `.text`-range value before
        // registering so an inlining/FP change degrades to "unwatched", never
        // to a false trap.
        #[cfg(target_arch = "x86_64")]
        let spine_slot: usize = {
            let rbp: usize;
            // SAFETY: reads the frame-pointer register only.
            unsafe {
                core::arch::asm!("mov {}, rbp", out(reg) rbp,
                    options(nomem, nostack, preserves_flags))
            };
            let slot = rbp.wrapping_add(8);
            let top = self.stack_base + STACK_SIZE;
            if slot >= top - 0x800 && slot + 8 <= top && slot & 7 == 0 {
                // SAFETY: within this executor's own live stack.
                let val = unsafe { core::ptr::read_volatile(slot as *const u64) };
                if crate::runtime::kernel_resume_address(val) {
                    spine_register(slot, val, self.id, self.stack_base);
                    // This CPU may still watch what the slot's address was
                    // in an earlier life of this stack: watch it as it is now.
                    crate::arch::watch_resync();
                    slot
                } else {
                    0
                }
            } else {
                0
            }
        };
        #[cfg(not(target_arch = "x86_64"))]
        let spine_slot: usize = 0;
        // Lazy-TLB safety pin.
        //
        // `ThreadSwitchFuture::poll` leaves this CPU on the polled thread's
        // *process* page table after the poll (lazy-TLB: it skips reloading the
        // kernel CR3 to avoid a TLB flush per poll). The scheduler code below —
        // `take_task` and `steal_task_from_other_cpu` — therefore runs under
        // that user CR3. Those routines only touch kernel-half memory, which is
        // mapped in every process page table, so that is fine *as long as the
        // page table still exists*.
        //
        // The danger is the page table being freed out from under us: if the
        // process whose CR3 we are holding exits and is reaped on another CPU,
        // its `PageTableImpl` drops and the root (PML4) / intermediate frames go
        // back to the frame allocator and get reused. The MMU then walks freed,
        // overwritten page-table memory on the next TLB miss, so our own kernel
        // stack / the iret frame we are about to build reads garbage -> `iretq`
        // to ring-0 junk -> #UD. This is exactly the intermittent SMP crash seen
        // under `apk` (rapid fork/exit) — and ctxcheck never fires because the
        // saved `UserContext` is valid; it is the physical memory behind it that
        // changes under the stale CR3.
        //
        // Pin the task that established the current hardware root. Its retained
        // ThreadSwitchFuture owns Thread -> Process -> vmar -> page table even
        // after completion. A generic kernel future need not switch roots or own
        // that process, so an unchanged root must retain the ORIGINAL task.
        // Release that owner only after a poll leaves a different root active.
        let mut _cr3_pin: Option<(Arc<Task>, usize)> = None;
        let mut polls_since_weak = 0u64;
        let mut barren_weak_turns = 0u32;
        // When the parked weak executors last had a turn (or were first
        // seen parked), by the clock: see `runtime::WEAK_TURN_MAX_WAIT_NS`.
        let mut weak_turn_at: Option<u64> = None;
        // Passes of this loop a kicked weak turn has let woken tasks go
        // first.
        let mut kick_waits = 0u32;
        // The last task this loop released still runnable (preempted or
        // yielded), until the next pick says whether it was set aside for a
        // different one. See `runtime::kick_idle_for_set_aside`.
        let mut set_aside: Option<alloc::sync::Arc<WakerRef>> = None;
        // The last pick was a rescue (see below): the next pass with work of
        // our own queued serves that work first.
        let mut last_rescued = false;
        // The last poll ended with its task blocked, so a task it woke on
        // another CPU may be taken here next (see `crate::sync_wake`).
        let mut sync_after_block = false;
        // This CPU halted with frames parked that wait for a kick, and has
        // come out of the halt: they get one turn before it halts again,
        // which is the look at their deadlines (see the idle branch below).
        let mut weak_turn_owed = false;
        // `SCHED=eclipse` rule 4: a steal scan this CPU let go by since its
        // last one. A CPU never halts on a skipped scan: it scans once more
        // first (see `eclipse_rules::steal_due`).
        let mut steal_skipped = false;
        // Rule 1: a wake this CPU's last poll kept from a halted CPU, which
        // it still owes an interrupt unless it takes the task itself.
        let mut kept_wake: Option<usize> = None;
        let mut steal_forced = false;
        // Rule 3: when the timer armed for a deferred weak turn fires (the
        // clock's deadline). A deadline, not a flag: the timer is one-shot,
        // and a flag left set after it fired -- a wake caught without a
        // halt, then a long task -- let the next halt go with none armed.
        let mut weak_wake_at: Option<u64> = None;
        // Entry attribution (see `runtime::WAKE_ENTRY_RESUMED`): this CPU is
        // about to look at its run queue having just arrived on this stack,
        // which is neither "waited for an interrupt" nor "waited out someone
        // else's turn".
        crate::runtime::note_entry_reason(crate::runtime::WAKE_ENTRY_RESUMED);
        loop {
            // Between two polls: a quiescent point for the retired-stack
            // grace period. See `note_cpu_quiescent_between_polls`.
            note_cpu_quiescent_between_polls(crate::arch::cpu_id() as usize);
            // Balance pull: a CPU that always has exactly one local task never
            // hits the idle steal below, so a peer sitting on a backlog stays
            // overloaded. Every 32 polls, if we have one runnable task and a
            // peer has at least three we may poll, pull one first. Ownership
            // of the waker page stays with the victim (same as idle steal).
            // A parked weak executor is a task's poll frozen mid-poll, and the
            // frozen frame still holds that task's borrow -- so the queue defers
            // its wakes and the task cannot run again, by any route, until the
            // frame is resumed. Resuming them only when this queue drains
            // starves exactly the case where it never drains: two threads doing
            // nothing but `sched_yield(2)` on one CPU measured 547.763 turns for
            // one and 0 in twenty seconds for the other. So give the frames a
            // turn on a bounded cadence. Only the strong executor does this: a
            // weak one doing it would resume weak frames from inside a weak
            // frame.
            //
            // The cadence backs off while the turns free nothing. A frame whose
            // borrow the resume releases is gone after one turn, and 8 polls is
            // the cadence that case wants. A frame that cannot finish yet stays,
            // and then every turn is a stack switch -- plus one per live frame
            // inside the weak loop -- buying nothing, on a CPU that by
            // definition never drains its queue. So count the turns that came
            // back with no fewer frames parked and double the interval, to a
            // cap: bounded cost when the frames are stuck, unchanged response
            // when they are not.
            //
            // And a turn that was asked for is given ahead of the cadence:
            // whoever delivered what a parked thread waits for said so (see
            // `runtime::kick_weak_turn`), and the frame can finish now. It
            // goes ahead of tasks that have just had the CPU, and lets
            // tasks that were woken and wait for it go first, but only a
            // couple of them (`runtime::WEAK_KICK_PATIENCE`).
            let waiting = crate::runtime::weak_waiting_here();
            // The clock is read only with frames parked: never on the
            // ordinary pass.
            let overdue = if waiting == 0 {
                weak_turn_at = None;
                // A kick with no frame parked here is for a wait that is
                // over. The idle branch drops it too, but a queue that
                // never drains never gets there, and a kick left standing
                // is a turn owed for good (`runtime::turn_owed_here`). One
                // relaxed load of this CPU's own line when nothing was asked.
                let _ = crate::runtime::take_weak_kick();
                false
            } else {
                let now = crate::runtime::now_ns_pub();
                if weak_turn_at.is_none() {
                    weak_turn_at = now;
                }
                crate::runtime::weak_turn_overdue(waiting, weak_turn_at, now)
            };
            let state = self.state.load(Ordering::Acquire);
            if state != ExecutorState::WEAK as u8
                && state != ExecutorState::KILLED as u8
                && waiting != 0
                && crate::runtime::weak_turn_wanted(
                    waiting,
                    if overdue { u64::MAX } else { polls_since_weak },
                    crate::runtime::weak_turn_interval(
                        barren_weak_turns,
                        crate::runtime::WEAK_TURN_EVERY,
                    ),
                    {
                        let now = crate::runtime::weak_kick_pending()
                            && crate::runtime::kick_goes_now(
                                self.task_collection.has_woken_ready(),
                                kick_waits,
                            );
                        if now {
                            kick_waits = 0;
                            crate::runtime::take_weak_kick()
                        } else {
                            if crate::runtime::weak_kick_pending() {
                                kick_waits = kick_waits.saturating_add(1);
                            }
                            false
                        }
                    },
                )
            {
                polls_since_weak = 0;
                weak_turn_at = crate::runtime::now_ns_pub();
                // This is also the turn a halt owes the frames (see the
                // idle branch), and the look rule 3's timer was armed for:
                // after a long halt this one is overdue, and the idle
                // branch gave them a second one right after it.
                weak_turn_owed = false;
                weak_wake_at = None;
                SCHED_WEAK_TURN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                // A wake the last poll kept (`SCHED=eclipse` rule 1) waits
                // for the sync pick below, which this turn skips: other
                // executors run, this CPU may halt, and the woken task's
                // halted CPU would sleep on with it (the served disk went
                // 20 s without an answer in QEMU). Send it now.
                if let Some(owner) = kept_wake.take() {
                    crate::eclipse_rules::note_kept_late();
                    crate::runtime::maybe_send_resched_ipi(owner as u8);
                }
                critical.set(false);
                crate::runtime::sched_yield();
                critical.set(true);
                // Read back on the far side of the switch: fewer frames parked
                // than before means the turn did its job, so go back to the
                // fast cadence.
                if crate::runtime::weak_waiting_here() < waiting {
                    barren_weak_turns = 0;
                } else {
                    barren_weak_turns = barren_weak_turns.saturating_add(1);
                }
                crate::runtime::note_entry_reason(crate::runtime::WAKE_ENTRY_RESUMED);
                continue;
            }
            // A reschedule request for this CPU means "look at your run queue
            // soon". We are about to, so it is satisfied here, before the scan
            // rather than only when the scan comes up empty: with work in the
            // queue the empty branch below is never reached, so the bit stayed
            // set for the rest of the run and `request_resched` took its
            // already-pending early return for every later wake — no IPI, each
            // wake waiting for the next interrupt. See
            // `runtime::clear_need_resched` for why this must be on this side
            // of the scan.
            crate::runtime::clear_need_resched(crate::arch::cpu_id() as usize);
            let mut task_info = None;
            // Called on every pass, so the rebalance cadence is unchanged by
            // whether a rescue kick arrived.
            let rebalance = crate::runtime::rebalance_due();
            let rescue_kicked = crate::runtime::take_rescue_kick();
            if rebalance || rescue_kicked {
                // Rescue first, and with no condition on our own load: a peer
                // holding a task its mask forbids there is holding something
                // NOBODY comes for. Its owner refuses it every pass and kicks
                // us, but the kick is only read by `steal_task_from_other_cpu`,
                // which this loop reaches only when our own queue came up
                // empty. A CPU with work of its own never does -- so the task
                // never runs again, rather than running late. See
                // `runtime::STRANDED`.
                //
                // But not twice running while our own queue has work. A
                // CPU-bound task stranded on a peer is preempted back onto
                // that peer, which forwards it here again, so every pass came
                // with a fresh rescue kick and the rescue took the same task
                // each time: a thread woken on THIS CPU's own queue, pinned
                // here beside it, waited 80-500 ms. Alternate, and keep the
                // kick for the next pass so the stranded task is not dropped.
                if last_rescued && self.task_collection.has_ready() {
                    if rescue_kicked {
                        crate::runtime::note_rescue_kick(crate::arch::cpu_id() as usize);
                    }
                } else if crate::runtime::stranded_peer_exists() {
                    task_info = crate::runtime::rescue_stranded_task();
                }
                if rescue_kicked && task_info.is_none() && !last_rescued {
                    crate::runtime::note_rescue_kick_empty();
                }
                // Balance pull: only on the rebalance tick, and only off a
                // peer that is ahead of us proportionally (see
                // `runtime::balance_victim_min`). A rescue kick is not a
                // reason to rebalance.
                //
                // This used to read `ready_num() == Some(1)`, so a CPU with
                // two or more runnable tasks never pulled and a lopsided
                // split was a fixed point rather than a transient.
                if rebalance && task_info.is_none() {
                    if let Some(local) = self.task_collection.ready_num() {
                        if local >= 1 {
                            task_info = crate::runtime::steal_for_balance(local);
                        }
                    }
                }
            }
            last_rescued = task_info.is_some();
            let mut sync_took = false;
            if task_info.is_none() && core::mem::take(&mut sync_after_block) {
                task_info = crate::sync_wake::take_task(kept_wake);
                sync_took = task_info.is_some();
            }
            if let Some(owner) = kept_wake.take() {
                // Taken only if the task taken is the kept wake's: the same
                // poll may have woken a second task, on a busy CPU, after
                // the kept one, and the hint names the last wake. Taking
                // that one leaves the halted CPU asleep with its task.
                if sync_took
                    && task_info
                        .as_ref()
                        .is_some_and(|(_, _, w)| w.owner_cpu() == owner)
                {
                    crate::eclipse_rules::note_kept_outcome(true);
                } else {
                    crate::eclipse_rules::note_kept_late();
                    crate::runtime::maybe_send_resched_ipi(owner as u8);
                }
            }
            if task_info.is_none() {
                task_info = self.task_collection.take_task();
            }
            if task_info.is_none() {
                if !crate::eclipse_rules::steal_rule_on() {
                    task_info = crate::runtime::steal_task_from_other_cpu();
                } else if {
                    let cpu = crate::arch::cpu_id() as usize;
                    core::mem::take(&mut steal_forced)
                        || crate::eclipse_rules::steal_due(cpu)
                        || crate::runtime::rescue_kick_pending(cpu)
                        || crate::runtime::resched_pending_for(cpu)
                } {
                    task_info = crate::runtime::steal_task_from_other_cpu();
                    crate::eclipse_rules::note_steal(
                        crate::arch::cpu_id() as usize,
                        task_info.is_some(),
                    );
                    steal_skipped = false;
                } else {
                    steal_skipped = true;
                }
            }
            if let Some((key, task, mut waker_ref)) = task_info {
                if let Some(prev) = set_aside.take() {
                    if !alloc::sync::Arc::ptr_eq(&prev, &waker_ref) && prev.waiting_for_cpu() {
                        crate::runtime::kick_idle_for_set_aside(
                            prev.allowed_mask(),
                            prev.owner_cpu(),
                        );
                    }
                }
                // `waker_ref` is the task's one shared waker (built at insert):
                // no per-poll `Arc::new`, and the borrowed bit was already set
                // atomically by the generator under the collection lock —
                // setting it again here was redundant.
                let waker = woke::waker_ref(&waker_ref);
                let mut cx = Context::from_waker(&waker);
                self.task_id.store(task.id(), Ordering::Relaxed);
                debug!("running future {}:{}", self.id(), task.id());
                // Hang detector: a task is being polled, so clear the idle-loop
                // streak. If the machine then spins the idle loop many times with
                // tasks still present but nothing polled, a wake was lost (see the
                // else-branch dump below).
                // Read before the write. `IDLE_STREAK` is only ever non-zero
                // while the machine is making no progress at all, so on a busy
                // machine this stored a 0 over a 0 on every poll from every
                // CPU -- a write to a shared line, and therefore an
                // invalidation on every other core, to change nothing.
                if IDLE_STREAK.load(core::sync::atomic::Ordering::Relaxed) != 0 {
                    IDLE_STREAK.store(0, core::sync::atomic::Ordering::Relaxed);
                }
                let cpu = crate::arch::cpu_id() as usize;
                if cpu < lock::MAX_CORE_NUM {
                    SCHED_POLLED[cpu]
                        .0
                        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                }
                // Publish who is running before entering the future: if the
                // poll faults, the panic-containment path reads these to retire
                // exactly this task (see `runtime::abandon_current_task`). Both
                // are cleared right after the poll returns, so a fault outside
                // a poll finds no victim and the kernel halts as before.
                self.current_waker
                    .store(Arc::as_ptr(&waker_ref).cast_mut(), Ordering::Relaxed);
                self.current_task
                    .store(Arc::as_ptr(&task).cast_mut(), Ordering::Release);
                crate::sync_wake::clear();
                if crate::eclipse_rules::learn_on() {
                    crate::eclipse_rules::poll_begin(cpu, task.id() as u64);
                }
                critical.set(false);
                // After `critical` drops: an interrupt may land in the poll,
                // and that is where the mask is opened.
                open_interrupts_for_poll(cpu);
                let ret = task.poll(&mut cx);
                critical.set(true);
                self.current_task
                    .store(core::ptr::null_mut(), Ordering::Release);
                self.current_waker
                    .store(core::ptr::null_mut(), Ordering::Relaxed);
                // Did this future overflow the coroutine stack?  The stack is a
                // guard-page-less heap allocation: an overflow silently corrupts
                // the adjacent heap object.  Detect it immediately and panic so
                // the corrupted heap is never used — continuing with a clobbered
                // heap leads to null fn-ptr calls and an unrecoverable crash loop
                // (the labwc/Wayland crash with garbled process names).
                if !self.canary_intact() {
                    panic!(
                        "\n[stackcheck] COROUTINE STACK OVERFLOW: executor id={} task_id={} \
                         stack_base={:#x} size={:#x} — halting before corrupted heap is used\n",
                        self.id(),
                        task.id(),
                        self.stack_base,
                        STACK_SIZE
                    );
                }
                debug!("back from future {}:{}", self.id(), task.id());
                self.task_id.store(0, Ordering::Relaxed);
                retain_address_space_owner(&mut _cr3_pin, &task, crate::arch::pg_base_register());
                // Borrow-release ordering — this is load-bearing for SMP.
                //
                // The OLD order (mark_borrowed(false), then drop_by_ref on
                // Ready) opened a window where a completed task was published
                // as (borrowed=0, dropped=0). A wake that raced with the poll
                // (deferred by take_notified while we were borrowed — routine
                // for IRQ-driven futures) then let ANOTHER executor take and
                // re-poll the SAME completed task. If a timer preemption
                // parked either executor in that window, the late
                // mark_borrowed(false) could land on a slab slot that had
                // been removed and REUSED, wiping the borrow bit of an
                // unrelated live task -> two executors polling one future ->
                // the second spins forever on the future lock
                // (task_collection.rs, Task::poll) while the first sits
                // parked as a weak executor: the >8s DEADLOCK banner.
                //
                // Therefore: on Ready, publish `dropped` FIRST and leave the
                // borrow bit SET. take_notified masks dropped tasks, so the
                // task can never be handed out again; the generator's
                // dropped-branch remove() -> clear() wipes all bits (borrow
                // included) atomically with freeing the slot, BEFORE the slot
                // can be reused by insert(). Only a Pending poll releases the
                // borrow here, and only after Task::poll has returned (future
                // lock already released).
                match ret {
                    Poll::Ready(()) => {
                        debug!("task over id = {}", task.id());
                        waker_ref.drop_by_ref();
                    }
                    Poll::Pending => {
                        // A task pinned away from the CPU whose queue holds
                        // it moves here, where it may run, instead of going
                        // back to be forwarded on every wake. Its old slot,
                        // borrow and all, is gone then.
                        let moved = crate::runtime::adopt_stranded(
                            key,
                            &task,
                            &waker_ref,
                            &self.task_collection,
                        )
                        .or_else(|| {
                            // `SCHED=eclipse` card 6: a task this CPU keeps
                            // taking as a sync wake joins its partner here.
                            let cpu = crate::arch::cpu_id() as usize;
                            (crate::eclipse_rules::spread_rule_on()
                                && waker_ref.owner_cpu() != cpu
                                && crate::eclipse_rules::join_partner_due(
                                    cpu,
                                    task.id() as u64,
                                    sync_took,
                                ))
                            .then(|| {
                                crate::runtime::adopt_partner(
                                    key,
                                    &task,
                                    &waker_ref,
                                    &self.task_collection,
                                )
                            })
                            .flatten()
                        });
                        match moved {
                            Some(moved) => waker_ref = moved,
                            None => waker_ref.mark_borrowed(false),
                        }
                    }
                };
                // Still runnable: preempted or yielded rather than blocked.
                // Whether it was set aside is known only once the next pick
                // is made. Only this case pays for the clone.
                let poll_blocked = !waker_ref.waiting_for_cpu();
                if !poll_blocked {
                    set_aside = Some(waker_ref.clone());
                } else {
                    // Blocked (or finished): whatever it woke on another CPU
                    // may follow it here.
                    sync_after_block = true;
                }
                // Rule 1: what this poll taught about its task's wakes, and
                // a kept wake it still owes: taken by the sync pick below
                // when the poll blocked, sent now when it did not or when
                // this executor is about to end.
                if let Some(owner) = crate::eclipse_rules::learn_on()
                    .then(|| {
                        crate::eclipse_rules::poll_end(crate::arch::cpu_id() as usize, poll_blocked)
                    })
                    .flatten()
                {
                    if poll_blocked
                        && self.state.load(Ordering::Acquire) != ExecutorState::WEAK as u8
                    {
                        kept_wake = Some(owner);
                    } else {
                        crate::eclipse_rules::note_kept_late();
                        crate::runtime::maybe_send_resched_ipi(owner as u8);
                    }
                }
                polls_since_weak = polls_since_weak.saturating_add(1);
                // The next scan is reached by a poll returning, so a wake it
                // serves waited for a CPU that was busy running this task.
                crate::runtime::note_entry_reason(crate::runtime::WAKE_ENTRY_AFTER_POLL);
                if self.state.load(Ordering::Acquire) == ExecutorState::WEAK as u8 {
                    self.state
                        .store(ExecutorState::KILLED as u8, Ordering::Release);
                    // Past this return, `run_executor`'s post-run calls
                    // legitimately re-push over the spine slot — stop
                    // watching it first.
                    if spine_slot != 0 {
                        spine_unregister(spine_slot);
                        // And off THIS CPU's debug registers now, not at the
                        // next tick: the interrupts taken in `run_executor`
                        // push their frames over the slot (see
                        // `arch::watch_resync`).
                        #[cfg(target_arch = "x86_64")]
                        crate::arch::watch_resync();
                    }
                    self.retain_root_until_runtime(&mut _cr3_pin);
                    return;
                }
            } else {
                set_aside = None;
                // Our run queue is drained (and stealing found nothing), so a
                // request raised *during* the scan above has also been satisfied
                // by simply running out of work.
                crate::runtime::clear_need_resched(crate::arch::cpu_id() as usize);
                let runtime = crate::runtime::get_current_runtime();
                let task_num = runtime.task_num();
                let weak_executor = runtime.weak_executor_num();
                // With the halt turned off (`SYNCHALT=0`) no frame counts
                // as waiting for a kick, and every one is given its turn.
                let weak_wait_kick = if crate::runtime::weak_halt_enabled() {
                    runtime.weak_waiting_kick_num()
                } else {
                    0
                };
                drop(runtime);
                // A kick with no frame parked here is for a wait that is
                // over: left standing, it would keep this CPU from halting.
                if weak_executor == 0 {
                    let _ = crate::runtime::take_weak_kick();
                }
                // `SCHED=eclipse` rule 3: frames parked here that only "go
                // on" (no kick, no turn owed by a halt) and whose last turns
                // found nothing are left until a short timer, instead of
                // being turned through again and again with the CPU at full
                // power. A kick or the halt's end gives them their turn.
                let kicked = crate::runtime::weak_kick_pending();
                let mut defer_weak = false;
                if crate::eclipse_rules::weak_rule_on()
                    && weak_executor != 0
                    && !kicked
                    && !weak_turn_owed
                {
                    if let crate::eclipse_rules::WeakPlan::HaltFor(ns) =
                        crate::eclipse_rules::weak_plan(crate::eclipse_rules::weak_empty_streak(
                            crate::arch::cpu_id() as usize,
                        ))
                    {
                        let now = crate::runtime::now_ns_pub();
                        let armed = matches!((weak_wake_at, now), (Some(at), Some(n)) if n < at);
                        if armed || crate::eclipse_rules::wake_after(ns) {
                            if !armed {
                                crate::eclipse_rules::note_weak_deferred();
                                weak_wake_at = now.map(|n| n.saturating_add(ns));
                            }
                            defer_weak = true;
                        }
                    }
                }
                // TODO: some cores may exit by mistake when we have multi-cores
                if cfg!(feature = "baremetal-test") && task_num == 0 {
                    debug!("all done! exit and reboot");
                    critical.set(false);
                    crate::runtime::sched_yield();
                    critical.set(true);
                } else if !defer_weak
                    && crate::runtime::idle_weak_turn_due(
                        weak_executor,
                        weak_wait_kick,
                        kicked,
                        weak_turn_owed,
                    )
                {
                    // A frame parked here can go on, or may: one that was
                    // preempted or gave a turn away, one that was kicked,
                    // one that has not looked since this CPU last halted.
                    //
                    // Not so when every frame waits for a kick and none has
                    // come: a thread waiting for a server in another
                    // process, which is every call to a driver or a
                    // filesystem that is one. Giving those a turn whenever
                    // there was nothing else to do made this branch a loop
                    // -- here, the runtime, each frame's look, back -- that
                    // kept the CPU at full power for as long as the server
                    // took, and the idle poll and the halt below were never
                    // reached. They are now, and the kick is what brings
                    // the CPU out of them (`runtime::kick_weak_turn`).
                    debug!("return to runtime and run weak executor");
                    SCHED_WEAK_YIELD.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    let was_owed = core::mem::take(&mut weak_turn_owed) && !kicked;
                    // This is the turn a kick asks for: one left standing
                    // would buy the next frame to park a turn before
                    // anything it waits for could have run.
                    let _ = crate::runtime::take_weak_kick();
                    weak_wake_at = None;
                    // The cadence above counts from here too: otherwise the
                    // next pass finds the frames overdue and turns them again.
                    weak_turn_at = crate::runtime::now_ns_pub();
                    let measure = crate::eclipse_rules::weak_rule_on();
                    let t0 = if measure {
                        crate::runtime::now_ns_pub()
                    } else {
                        None
                    };
                    critical.set(false);
                    crate::runtime::sched_yield();
                    critical.set(true);
                    if measure {
                        let took = t0.and_then(|t| {
                            crate::runtime::now_ns_pub().map(|n| n.saturating_sub(t))
                        });
                        let after = crate::runtime::get_current_runtime().weak_executor_num();
                        crate::eclipse_rules::note_weak_turn_given(
                            crate::arch::cpu_id() as usize,
                            t0.zip(took).map(|(t, d)| t + d),
                            was_owed.then(|| {
                                crate::eclipse_rules::owed_turn_useful(took, weak_executor, after)
                            }),
                        );
                        crate::eclipse_rules::note_weak_turn(
                            crate::arch::cpu_id() as usize,
                            crate::eclipse_rules::weak_turn_productive(
                                took,
                                weak_executor,
                                after,
                                self.task_collection.has_ready(),
                            ),
                        );
                    }
                } else if crate::runtime::halt_poll(
                    crate::arch::cpu_id() as usize,
                    // A kick is as good as a task: what a parked frame
                    // waits for has come.
                    || {
                        self.task_collection.has_ready()
                            || (weak_executor != 0 && crate::runtime::weak_kick_pending())
                    },
                    crate::runtime::idle_work_pending,
                ) {
                    // Polled the queue for a moment before getting ready to
                    // halt, and a wake came inside the window: served without
                    // an IPI, a halt or a tick to stretch and restore (see
                    // `runtime::halt_poll`).
                    crate::runtime::note_entry_reason(crate::runtime::WAKE_ENTRY_HALT_POLLED);
                    continue;
                } else if crate::runtime::run_idle_callback() {
                    // The idle callback made progress (e.g. drained deferred
                    // driver jobs that may have woken tasks): re-check the run
                    // queue instead of halting until the next interrupt.
                    continue;
                } else {
                    // Hang detector (diagnostics only): the run queue is empty so
                    // we are about to halt until the next interrupt. If tasks still
                    // exist, count idle-loop iterations; the 250 Hz timer wakes us
                    // ~every 4 ms, so ~750 iterations with no task polled ≈ 3 s.
                    // `IDLE_STREAK` is global and reset on every real poll, so it
                    // only climbs while *no* CPU makes progress.
                    //
                    // Snapshot the page bits ONLY at report cadence:
                    // `debug_pending` walks every collection under its lock,
                    // far too heavy to run on each of the ~250 idle passes/s.
                    //
                    // Classification: `notified > 0` (affinity-parked) and
                    // `borrowed > 0` (in-flight on another executor) are normal
                    // under SMP; only tasks-exist-but-nothing-pending can never
                    // recover on its own = a genuine lost wake.
                    if task_num > 0 {
                        let s = IDLE_STREAK.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        if s == 750 || (s > 750 && s % 2500 == 0) {
                            let (tn, n, d, b) = self.task_collection.debug_pending();
                            if n == 0 && b == 0 {
                                warn!(
                                    "[sched] possible lost wake: {} task(s) parked \
                                     (notified=0 borrowed=0 dropped={}) after {} idle passes",
                                    tn, d, s
                                );
                            }
                        }
                    }
                    debug!("no other tasks, wait for interrupt");
                    // Rule 4: never halt on a scan let go by.
                    if core::mem::take(&mut steal_skipped) {
                        steal_forced = true;
                        continue;
                    }
                    // About to halt with an empty run queue: a quiescent
                    // point for the retired-stack grace period, and the
                    // ONLY one an idle CPU ever reaches.
                    //
                    // `note_cpu_quiescent` was called from three places, all
                    // of them in `run_until_idle`'s loop — and this branch
                    // does not go back there. `sched_yield` below covers the
                    // weak-executor case, but a CPU whose queue is drained,
                    // whose steal scan found nothing and whose runtime holds
                    // no weak executor halts HERE and stays inside
                    // `Executor::run` until work arrives. It is a perfectly
                    // ordinary state on a desktop with more cores than
                    // threads, and while a CPU is in it, its bit in every
                    // retired block's `pending_cpus` never clears. Those
                    // blocks then sit in the 256-slot table for good, and once
                    // it is full every later freed stack is leaked whole
                    // (~2.6 MiB each, `[stack-retire] retired-stack table
                    // full`) — on a workload that frees stacks in bursts
                    // (labwc under GL=1 spawns and kills 30+ threads at a
                    // time, see `STACK_POOL_CAP`).
                    //
                    // Sound, not a relaxation: what the grace period is
                    // protecting against is a CPU still executing on, or
                    // about to resume, a frame parked on the retired block.
                    // This CPU is executing on its OWN executor's stack and
                    // the only frame it will resume is its own, on the
                    // instruction after the halt. A parked executor frame is
                    // only ever resumed by the `switch` in `run_until_idle`,
                    // which this CPU has left. "Reached the runtime stack" is
                    // a sufficient condition for quiescence, not the
                    // necessary one.
                    note_cpu_quiescent(crate::arch::cpu_id() as usize);
                    // Halt protocol vs lost wakes. Publish "sleeping" FIRST,
                    // then re-check the queue with IRQs off, and only then
                    // halt. `wait_for_interrupt` closes the last window
                    // itself on all three architectures: x86 by the one-
                    // instruction shadow of `sti; hlt`, riscv and aarch64 by
                    // stalling with interrupts still masked, which `wfi` is
                    // specified to allow. A remote waker
                    // does notify -> read sleeping-mask (both SeqCst): either
                    // it sees us sleeping and kicks us with the reschedule
                    // IPI, or its notify is ordered before our recheck and we
                    // see the ready bit and skip the halt. Either way the
                    // wake cannot fall into the check-then-halt window (which
                    // previously cost up to one full 4 ms tick).
                    let cpu = crate::arch::cpu_id() as usize;
                    let intr_was_on = crate::arch::intr_get();
                    crate::arch::intr_off();
                    crate::runtime::set_cpu_sleeping(cpu, true);
                    // Stop advertising this CPU to thieves: its queue is empty
                    // and its steal scan found nothing, so every peer that
                    // probes it from here pays two compare-exchanges on lines
                    // this CPU owns, for nothing. Only the owner clears the bit,
                    // and this is the only place it does -- see
                    // `runtime::STEALABLE`. BEFORE the recheck below, so a wake
                    // that races either sets the bit again or is seen there.
                    crate::runtime::note_not_stealable(cpu);
                    // A reschedule request raised since the scan cleared it,
                    // or a rescue request the scan's pass came too early
                    // for, is a peer pointing at work this CPU has yet to
                    // look for (a backlog it can steal, a task pinned here
                    // on a peer's queue: see `runtime::kick_idle_for_set_aside`
                    // and `runtime::kick_for_affinity`), so it counts as
                    // ready too.
                    //
                    // And so does a kick for a frame parked here: the one
                    // that kicks stores it and then reads the sleeping
                    // mask, as a waker does with its wake, so it either
                    // sees this CPU sleeping and sends the interrupt or
                    // its kick is seen here.
                    if self.task_collection.has_ready()
                        || crate::runtime::resched_pending_for(cpu)
                        || crate::runtime::rescue_kick_pending(cpu)
                        || (weak_executor != 0 && crate::runtime::weak_kick_before_halt(cpu))
                    {
                        // The wake landed in the check-then-halt window and
                        // the recheck caught it: no interrupt was waited for.
                        crate::runtime::note_entry_reason(crate::runtime::WAKE_ENTRY_SKIPPED_HALT);
                    } else {
                        if weak_executor != 0 {
                            crate::runtime::note_weak_halt();
                        }
                        // Rule 1: nothing kept may sleep through this halt.
                        if crate::eclipse_rules::wake_rule_on() {
                            crate::eclipse_rules::send_deferred_wake();
                        }
                        let halt_from = if crate::eclipse_rules::spread_rule_on()
                            || crate::eclipse_rules::idle_rule_on()
                        {
                            crate::runtime::now_ns_pub()
                        } else {
                            None
                        };
                        critical.set(false);
                        note_cpu_halted_idle(true);
                        crate::arch::wait_for_interrupt();
                        note_cpu_halted_idle(false);
                        critical.set(true);
                        if let (Some(from), Some(to)) = (halt_from, crate::runtime::now_ns_pub()) {
                            crate::eclipse_rules::note_halt(cpu, from, to);
                            // Idle rule: a halt that ended inside the poll
                            // window is a wake a poll would have caught.
                            crate::eclipse_rules::note_idle_outcome(
                                cpu,
                                to.saturating_sub(from) < crate::runtime::poll_window_ns(),
                            );
                        }
                        // Whatever ended the halt, the frames parked here
                        // look once before the next: a wait's deadline is
                        // looked at by the frame that waits, and so is
                        // anything that nobody kicks for.
                        weak_turn_owed = weak_executor != 0
                            && !(crate::eclipse_rules::weak_rule_on()
                                && crate::eclipse_rules::owed_turn_skip(
                                    cpu,
                                    crate::runtime::now_ns_pub(),
                                ));
                        weak_wake_at = None;
                        // Whatever this CPU serves next waited for an
                        // interrupt to end the halt. Published AFTER the halt
                        // returns, not before: a reason stored before `hlt`
                        // would also be read by the claim that the recheck
                        // above lets through on a later pass.
                        //
                        // And split by whether a kick was aimed here: a
                        // request pending on the far side of the halt was
                        // raised while this CPU was inside it, because the
                        // branch above cleared it before the recheck and a
                        // request that landed after the clear would have been
                        // seen by the recheck instead of halting. Read before
                        // anything else runs, since the scan below clears it.
                        crate::runtime::note_entry_reason(
                            if crate::runtime::resched_pending_for(cpu) {
                                crate::runtime::WAKE_ENTRY_HALT_KICKED
                            } else {
                                crate::runtime::WAKE_ENTRY_HALT_TIMER
                            },
                        );
                    }
                    crate::runtime::set_cpu_sleeping(cpu, false);
                    crate::runtime::note_idle_kick_served(cpu);
                    if intr_was_on {
                        crate::arch::intr_on();
                    }
                }
            }
        }
    }

    // 当前是否在运行future
    // 发生supervisor时钟中断时, 若executor在运行future, 则
    // 说明该future超时, 需要切换到另一个executor来执行其他future.
    pub fn is_running_future(&self) -> bool {
        self.task_id.load(Ordering::Relaxed) != 0
            || self
                .force_replace
                .load(core::sync::atomic::Ordering::Acquire)
    }

    pub fn killed(&self) -> bool {
        self.state.load(Ordering::Acquire) == ExecutorState::KILLED as u8
            || self.abandoned.load(core::sync::atomic::Ordering::SeqCst)
    }

    /// Whether this executor is *inside* `Task::poll` right now.
    ///
    /// Stricter than [`is_running_future`](Self::is_running_future), which stays
    /// true for the rest of the loop iteration after the poll returns. Only
    /// during the poll itself is there a future that can be retired, so this is
    /// what the panic-containment path tests: a fault in the scheduler's own
    /// code between polls has no task to blame and must not kill one.
    pub fn is_polling(&self) -> bool {
        !self.current_task.load(Ordering::Acquire).is_null()
    }

    /// Abandoning scheduler bookkeeping could strand queue locks or a checkout
    /// that has not yet been published as the current poll. Fail closed there.
    pub(crate) fn is_scheduler_critical(&self) -> bool {
        self.scheduler_critical.load(Ordering::Acquire)
    }

    fn retain_root_until_runtime(&self, pin: &mut Option<(Arc<Task>, usize)>) {
        *self.return_cr3_pin.lock() = pin.take();
    }

    /// Whether `sp` points into this executor's *usable* coroutine stack
    /// (guard bands excluded).
    ///
    /// The panic path uses this to prove that the faulting frames really are on
    /// the stack it is about to abandon, before it switches away from them. A
    /// fault taken on some other stack — the boot/idle stack, an IST stack —
    /// has nothing to do with this executor's task.
    pub fn stack_contains(&self, sp: usize) -> bool {
        (self.stack_base..self.stack_base + STACK_SIZE).contains(&sp)
    }

    /// [null-exec guard] Claim the exclusive right to stand on this executor's
    /// stack. `Err(holder_cpu)` means another CPU already owns it — resuming
    /// now would be the double-consume that pops a dead frame (`ret` to 0 /
    /// `cr3` garbage). The caller must NOT switch in on failure.
    pub fn try_claim_resume(&self, cpu: usize) -> Result<(), usize> {
        self.resume_claim.try_claim(cpu)
    }

    /// Release the resume claim `cpu` holds. Only call once control is back OFF
    /// this executor's stack (its context frame saved and parked) — releasing
    /// while still standing on it re-opens the double-resume window this closes.
    ///
    /// Takes the CPU so a release by anyone but the holder is *seen*. It used to
    /// take nothing and clear unconditionally, which made the latch a guard
    /// anybody could switch off: a caller releasing a claim it never made left
    /// the stack open to a second resumer with nothing said. The clear still
    /// happens either way (see [`ResumeClaim::release_by`]).
    pub fn release_resume(&self, cpu: usize) {
        if let Err(held) = self.resume_claim.release_by(cpu) {
            let n = RESUME_CLAIM_SLIPS.fetch_add(1, Ordering::Relaxed);
            if n < 16 {
                match held {
                    Some(holder) => error!(
                        "[resume-claim] executor id={} released by CPU{} but claimed by CPU{} \
                         (report {}/16)",
                        self.id(),
                        cpu,
                        holder,
                        n + 1
                    ),
                    None => error!(
                        "[resume-claim] executor id={} released by CPU{} but nobody claimed it \
                         (report {}/16)",
                        self.id(),
                        cpu,
                        n + 1
                    ),
                }
            }
        }
    }

    /// Retire the task this executor is polling and mark the executor dead.
    ///
    /// After this, [`killed`](Self::killed) reports `true`, so the runtime drops
    /// this executor instead of ever resuming its (abandoned) stack, and the
    /// task is both marked finished and removed from the collection so no other
    /// CPU picks it up. The stack itself is not touched here — the caller is
    /// still standing on it and must switch away before it can be freed.
    ///
    /// Returns `false` when there is nothing to abandon or the future could not
    /// be retired, in which case nothing has been changed.
    ///
    /// # Safety
    ///
    /// May only be called from the CPU running this executor, as the immediate
    /// prelude to switching off its stack for good.
    pub unsafe fn abandon_current_task(&self) -> bool {
        // SAFETY: non-null means `run` is inside `Task::poll`, so the `Arc`s
        // these borrow from are live in that (current, faulted) frame.
        let Some(task) = self.current_task.load(Ordering::Acquire).as_ref() else {
            return false;
        };
        if !task.abandon() {
            return false;
        }
        // Publish the task as dropped so the collection's generator removes the
        // slab slot. The borrow bit is deliberately left set (as on the normal
        // `Ready` path) so nothing can hand this task out in the window before
        // the removal lands.
        //
        // This has to be the store that flips `finish`. That flag and
        // `WakerRef::dropped` are one `AtomicBool`, and `drop_by_ref` calls
        // `mark_dropped` only on the false→true edge. `abandon` used to set it
        // first, the edge never happened, and the slot stayed in the slab
        // with `borrowed` stuck at 1 — invisible to the hang detector, which
        // treats a borrowed task as a poll in progress.
        if let Some(waker) = self.current_waker.load(Ordering::Relaxed).as_ref() {
            waker.drop_by_ref();
        } else {
            task.waker().drop_by_ref();
        }
        self.abandoned
            .store(true, core::sync::atomic::Ordering::SeqCst);
        true
    }

    /// Abandon this executor after a fault taken **outside** any poll.
    ///
    /// The idle/scheduler half of [`abandon_current_task`](Self::abandon_current_task).
    /// A null-range fault on an executor's stack while it is between tasks (an
    /// IRQ landing on the idle path, a corrupted return slot in the scheduler's
    /// own frames) has NO task to retire, so `abandon_current_task` refuses and
    /// the machine used to halt — even though nothing of value was in flight and
    /// the core was perfectly recoverable.
    ///
    /// Here there is no future to leak and no task to kill: just retire the
    /// executor. `killed()` becomes true so the runtime drops it rather than
    /// resuming its corrupt stack, and `force_replace` makes the runtime build a
    /// fresh strong executor instead of switching straight back into this one.
    ///
    /// Returns `false` if a poll IS in flight — that is the task case, and
    /// killing the task is strictly better than discarding the whole executor.
    ///
    /// # Safety
    ///
    /// May only be called from the CPU running this executor, as the immediate
    /// prelude to switching off its stack for good.
    /// Force the runtime to rebuild this executor without retiring anything.
    /// Last resort for a fault whose task could not be retired: the stack is
    /// dead either way and must not be resumed.
    pub fn force_replace_executor(&self) {
        self.force_replace
            .store(true, core::sync::atomic::Ordering::Release);
        self.abandoned
            .store(true, core::sync::atomic::Ordering::SeqCst);
    }

    pub unsafe fn abandon_idle_executor(&self) -> bool {
        if !self.current_task.load(Ordering::Acquire).is_null() {
            return false;
        }
        self.force_replace
            .store(true, core::sync::atomic::Ordering::Release);
        self.abandoned
            .store(true, core::sync::atomic::Ordering::SeqCst);
        true
    }

    pub fn mark_weak(&self) {
        self.state
            .store(ExecutorState::WEAK as u8, Ordering::Release);
    }

    /// Say whether the poll frozen here waits for a kick of its CPU. Only
    /// the frame itself does, on its own CPU, around its park.
    pub(crate) fn set_waits_kick(&self, waits: bool) {
        self.waits_kick.store(waits, Ordering::Release);
    }

    /// Whether the poll frozen here waits for a kick of its CPU.
    pub(crate) fn waits_kick(&self) -> bool {
        self.waits_kick.load(Ordering::Acquire)
    }

    /// The poll running here was parked for `ns`, and is taken up again.
    pub(crate) fn note_parked(&self, ns: u64) {
        self.parked_ns.fetch_add(ns, Ordering::Relaxed);
    }

    /// Nanoseconds the polls of this executor spent parked, since it was made.
    pub(crate) fn parked_ns(&self) -> u64 {
        self.parked_ns.load(Ordering::Relaxed)
    }

    pub fn id(&self) -> usize {
        self.id
    }

    pub fn task_id(&self) -> usize {
        self.task_id.load(Ordering::Relaxed)
    }

    /// Base address of this executor's coroutine stack (lowest address).
    pub fn stack_base(&self) -> usize {
        self.stack_base
    }

    /// [diag] Whether the soft-guard canary below the usable stack is intact.
    ///
    /// Layout: `[BOTTOM_GUARD][usable STACK_SIZE][TOP_GUARD]`. With a hard
    /// (unmapped) bottom guard, overflow #PFs before touching heap — report
    /// intact. Soft path samples canary words at both ends of the bottom guard.
    pub fn canary_intact(&self) -> bool {
        if self.hard_guard_bottom {
            return true;
        }
        unsafe {
            let p = (self.stack_base - GUARD_SIZE) as *const u64;
            // High end of the guard (first words an overflow smashes).
            let high_ok = (0..8).all(|i| {
                let idx = GUARD_WORDS - 1 - i;
                core::ptr::read_volatile(p.add(idx)) == (STACK_CANARY ^ idx as u64)
            });
            // Low end (catches a large downward jump past the edge samples).
            let low_ok =
                (0..4).all(|i| core::ptr::read_volatile(p.add(i)) == (STACK_CANARY ^ i as u64));
            high_ok && low_ok
        }
    }
}

impl Drop for Executor {
    fn drop(&mut self) {
        let alloc_base = self.stack_base - GUARD_SIZE;

        // [null-exec root guard] Never free or reuse a stack a CPU is still
        // standing on. The claim is parked only once control is OFF this
        // executor's stack (its frame parked and `release_resume` called). If
        // it is non-zero at Drop, some CPU claimed this executor and is
        // executing on (or switching into) its stack RIGHT NOW — returning that
        // block to the buddy heap is precisely the `[double-alloc]` that let a
        // later `Vec`/`Box` land on a live coroutine stack and zero its saved
        // return slots (the labwc/Wayland `wl_list` NULL-deref crash class).
        //
        // The quarantine and recycle pool both assume quiescence here and so
        // cannot save this case; the only safe action is to LEAK the block —
        // never write-protect it (that would fault the CPU still on it), never
        // free it, never recycle it. One stack (~2.6 MiB) leaked is a bounded
        // cost next to heap corruption and an unrecoverable crash loop. The log
        // names the still-standing CPU so the remaining lifetime race can be
        // traced to where an executor is dropped while claimed.
        let owner = self.resume_claim.holder().map(|cpu| cpu + 1).unwrap_or(0);
        if owner != 0 {
            use core::sync::atomic::Ordering;
            let n = CLAIMED_AT_DROP_LEAKED.fetch_add(1, Ordering::Relaxed) + 1;
            // Drop the tracking entries (bounded registries) but NOT the memory.
            retract_live_stack(alloc_base);
            spine_unregister_by_stack(self.stack_base);
            error!(
                "[null-exec root guard] executor id={} dropped while cpu={} still stands on its \
                 stack {:#x}..{:#x} — leaking the block instead of freeing it (leaked {} so far); \
                 this is the free-while-live race, contained",
                self.id,
                owner.wrapping_sub(1),
                self.stack_base,
                self.stack_base + STACK_SIZE,
                n,
            );
            return;
        }

        // Stop tracking this stack BEFORE it goes back to the heap/pool, so a
        // later legitimate reuse of the freed range is not flagged as a
        // double-alloc.
        retract_live_stack(alloc_base);
        // Abandoned executors never return from `run`, so their spine slot is
        // still registered here; clear it before the pool re-poison writes
        // through it (a watched write would misreport the poison loop as the
        // corruptor).
        spine_unregister_by_stack(self.stack_base);
        // [null-exec root fix] A dropped executor may still have an SMP-late
        // parked frame. Neither the pool nor the general heap may see this
        // block until every online CPU has run on its OWN runtime stack since
        // retirement. Quarantine remains the diagnostic fast-path: if the
        // protect hook is available, freeze the usable region now so any stale
        // writer faults as `[stack-uaf]` during that grace period.
        let on_this_stack = {
            #[cfg(target_arch = "x86_64")]
            {
                let rsp: usize;
                // SAFETY: reads RSP only.
                unsafe {
                    core::arch::asm!(
                        "mov {}, rsp",
                        out(reg) rsp,
                        options(nomem, nostack, preserves_flags)
                    );
                }
                rsp >= alloc_base && rsp < alloc_base + ALLOC_SIZE
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                false
            }
        };
        let protect = *STACK_QUAR_PROTECT.lock();
        let quarantine_always = protect.is_some();
        let want_quarantine =
            quarantine_always || QUARANTINE_ENABLED.load(core::sync::atomic::Ordering::Relaxed);
        let mut protected = 0;
        if want_quarantine && !on_this_stack {
            if let Some(protect) = protect {
                // Only what was ever written of the stack, from its top: a
                // parked frame that writes late writes where it stood, in
                // what it wrote then. Protecting all 2.5 MiB edited 640
                // page-table entries and read them back, then again to give
                // them back, at every preemption mid-poll: a sixth of the
                // kernel's instructions under four fsstress writers
                // (generic/476), for a stack of a few dozen KiB.
                let len = quarantine_len(self.stack_base, STACK_SIZE);
                if len != 0 && protect(self.stack_base + STACK_SIZE - len, len) {
                    protected = len;
                }
            }
        }
        retire_stack_after_grace(
            alloc_base,
            self.hard_guard_bottom,
            self.hard_guard_top,
            protected,
        );
    }
}

unsafe impl Send for Executor {}
unsafe impl Sync for Executor {}

pub unsafe fn push_stack<T>(stack_top: usize, val: T) -> usize {
    let stack_top = (stack_top as *mut T).sub(1);
    *stack_top = val;
    stack_top as _
}

/// The SMP grace period that decides when a freed coroutine stack may be
/// handed out again — which had no tests.
///
/// Getting it wrong one period early is the `[double-alloc]` / `[null-exec]`
/// corruption this whole file is built around: a block returned while an SMP
/// sibling could still resume a parked frame onto it, and then zero-filled by
/// its next consumer. Getting it wrong the other way leaks 2.6 MiB a time.
///
/// These drive the table directly rather than through `Executor::drop`, which
/// needs a real coroutine stack; the decisions live in
/// [`retire_stack_after_grace`] and [`observe_cpu_quiescent_locked`], and they
/// are what is exercised here. They share the module's globals, so they lock.
/// The interrupt state a task is polled with. `Executor::run` needs a real
/// coroutine stack, so these drive the call it makes before each poll.
#[cfg(test)]
mod poll_interrupt_tests {
    use super::{masked_polls_opened, open_interrupts_for_poll, poll_should_open_interrupts};
    use crate::runtime::{resched_test_lock, set_polls_open_mask_for_test};

    /// Puts the open-poll mask and this thread's interrupt state back.
    struct Restore {
        mask: u64,
        _intr: crate::InterruptGuard,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            set_polls_open_mask_for_test(self.mask);
        }
    }
    fn with_open_mask(mask: u64) -> Restore {
        Restore {
            _intr: crate::InterruptGuard::new(crate::arch::intr_get()),
            mask: set_polls_open_mask_for_test(mask),
        }
    }

    #[test]
    fn only_a_masked_poll_on_a_live_cpu_with_no_lock_held_is_opened() {
        assert!(poll_should_open_interrupts(true, false, 0));
        assert!(!poll_should_open_interrupts(true, true, 0), "already open");
        assert!(
            !poll_should_open_interrupts(false, false, 0),
            "a CPU that has not reached its scheduler loop keeps its mask"
        );
        assert!(
            !poll_should_open_interrupts(true, false, 1),
            "a kernel lock's mask is its guard's to give back"
        );
    }

    #[test]
    fn a_poll_after_one_that_left_interrupts_masked_runs_with_them_open() {
        // The previous poll returned `Pending` with them masked, as the
        // thread future does after every trap from user mode. The next task
        // on this CPU must still be able to take the TLB-shootdown IPI.
        let _l = resched_test_lock();
        let cpu = crate::arch::cpu_id() as usize;
        let _r = with_open_mask(1u64 << cpu);
        crate::arch::intr_off();
        let before = masked_polls_opened();
        open_interrupts_for_poll(cpu);
        assert!(crate::arch::intr_get(), "the poll would have run masked");
        assert_eq!(masked_polls_opened(), before + 1);
        open_interrupts_for_poll(cpu);
        assert!(crate::arch::intr_get());
        assert_eq!(
            masked_polls_opened(),
            before + 1,
            "an open poll is not counted"
        );
    }

    #[test]
    fn a_cpu_still_coming_up_is_polled_as_it_is() {
        let _l = resched_test_lock();
        let cpu = crate::arch::cpu_id() as usize;
        let _r = with_open_mask(!(1u64 << cpu));
        crate::arch::intr_off();
        open_interrupts_for_poll(cpu);
        assert!(!crate::arch::intr_get());
    }
}

#[cfg(test)]
mod resume_claim_tests {
    use super::ResumeClaim;

    /// The BSP. Written as a literal on purpose: this is the id the bias exists
    /// for, and naming a constant would let the constant move with a mutation.
    const BSP: usize = 0;

    #[test]
    fn a_parked_stack_names_nobody() {
        let claim = ResumeClaim::new();
        assert_eq!(claim.holder(), None);
    }

    #[test]
    fn the_first_cpu_to_ask_gets_the_stack() {
        let claim = ResumeClaim::new();
        assert_eq!(claim.try_claim(3), Ok(()));
        assert_eq!(claim.holder(), Some(3));
    }

    #[test]
    fn a_second_cpu_is_refused_and_told_who_has_it() {
        let claim = ResumeClaim::new();
        assert_eq!(claim.try_claim(2), Ok(()));
        assert_eq!(
            claim.try_claim(5),
            Err(2),
            "a refused resumer has to name the holder: that report is the only \
             thing that turns a double-consume into a diagnosable event"
        );
        assert_eq!(claim.holder(), Some(2), "and the refusal changed nothing");
    }

    #[test]
    fn the_cpu_that_already_holds_it_is_refused_too() {
        let claim = ResumeClaim::new();
        assert_eq!(claim.try_claim(4), Ok(()));
        assert_eq!(
            claim.try_claim(4),
            Err(4),
            "coming back round to a stack this CPU is already standing on is \
             not re-entrancy to allow, it is the same double-consume from one CPU"
        );
    }

    /// The rule the whole `cpu + 1` bias exists for. `Drop` decides whether a
    /// block may go back to the heap by asking [`ResumeClaim::holder`], so a
    /// latch that stored the raw id would report the BSP as parked — and the
    /// BSP is the CPU that runs almost everything.
    #[test]
    fn a_stack_the_first_cpu_stands_on_does_not_read_as_parked() {
        let claim = ResumeClaim::new();
        assert_eq!(claim.try_claim(BSP), Ok(()));
        assert_eq!(claim.holder(), Some(BSP));
        assert_ne!(
            claim.holder(),
            None,
            "storing the raw cpu id makes CPU 0 look parked, and Drop then hands \
             a block back to the buddy heap with a CPU still executing on it"
        );
        assert_eq!(claim.try_claim(1), Err(BSP), "and it still excludes others");
    }

    #[test]
    fn a_released_stack_is_free_for_anyone() {
        let claim = ResumeClaim::new();
        assert_eq!(claim.try_claim(1), Ok(()));
        assert_eq!(claim.release_by(1), Ok(()));
        assert_eq!(claim.holder(), None);
        assert_eq!(claim.try_claim(7), Ok(()), "including a different CPU");
        assert_eq!(claim.holder(), Some(7));
    }

    #[test]
    fn releasing_a_stack_another_cpu_holds_is_reported() {
        let claim = ResumeClaim::new();
        assert_eq!(claim.try_claim(2), Ok(()));
        assert_eq!(
            claim.release_by(6),
            Err(Some(2)),
            "a guard anybody can switch off is not a guard: the slip has to be \
             named, and it has to name the CPU whose claim was thrown away"
        );
    }

    #[test]
    fn releasing_a_stack_nobody_holds_is_reported_as_nobody() {
        let claim = ResumeClaim::new();
        assert_eq!(claim.release_by(1), Err(None));
    }

    /// Reported, and cleared anyway. Refusing to clear would leave the executor
    /// unresumable for the rest of the boot: a second way to wedge, added by the
    /// guard that exists to stop one.
    #[test]
    fn a_release_that_was_reported_still_parks_the_stack() {
        let claim = ResumeClaim::new();
        assert_eq!(claim.try_claim(2), Ok(()));
        assert!(claim.release_by(6).is_err());
        assert_eq!(claim.holder(), None);
        assert_eq!(claim.try_claim(9), Ok(()));
    }

    #[test]
    fn two_cpus_asking_at_once_leave_exactly_one_standing_on_the_stack() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static WON: AtomicUsize = AtomicUsize::new(0);
        WON.store(0, Ordering::SeqCst);
        static CLAIM: ResumeClaim = ResumeClaim::new();

        let peer = std::thread::spawn(|| {
            if CLAIM.try_claim(1).is_ok() {
                WON.fetch_add(1, Ordering::SeqCst);
            }
        });
        if CLAIM.try_claim(0).is_ok() {
            WON.fetch_add(1, Ordering::SeqCst);
        }
        peer.join().unwrap();
        assert_eq!(
            WON.load(Ordering::SeqCst),
            1,
            "both CPUs were handed the same parked frame"
        );
        assert!(claimed_by_one_of(&CLAIM, 0, 1));
    }

    fn claimed_by_one_of(claim: &ResumeClaim, a: usize, b: usize) -> bool {
        matches!(claim.holder(), Some(h) if h == a || h == b)
    }
}

#[cfg(test)]
mod grace_period_tests {
    use super::*;
    use core::sync::atomic::Ordering;

    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        super::executor_globals_lock()
    }

    /// Empty every global these tests read, and hand back the ready mask that
    /// was there. The host's `cpu_id()` is hardwired to 0, so "us" is CPU 0.
    struct Fresh {
        _guard: std::sync::MutexGuard<'static, ()>,
        saved_ready: u64,
    }

    impl Drop for Fresh {
        fn drop(&mut self) {
            crate::runtime::set_executor_ready_mask_for_test(self.saved_ready);
            *RETIRED_STACKS.lock() = [RetiredStack::EMPTY; RETIRED_STACKS_CAP];
            RETIRED_OCCUPIED.store(0, Ordering::SeqCst);
            RETIRED_PENDING_CPUS.store(0, Ordering::SeqCst);
            RETIRED_SPILL.lock().clear();
            RETIRED_SPILLED.store(0, Ordering::SeqCst);
            for slot in STACK_POOL.iter() {
                slot.store(0, Ordering::SeqCst);
            }
            STACK_OVERFLOW.lock().clear();
        }
    }

    fn fresh(ready: u64) -> Fresh {
        let guard = test_lock();
        let saved_ready = crate::runtime::set_executor_ready_mask_for_test(ready);
        *RETIRED_STACKS.lock() = [RetiredStack::EMPTY; RETIRED_STACKS_CAP];
        RETIRED_OCCUPIED.store(0, Ordering::SeqCst);
        RETIRED_PENDING_CPUS.store(0, Ordering::SeqCst);
        RETIRED_SPILL.lock().clear();
        RETIRED_SPILLED.store(0, Ordering::SeqCst);
        for slot in STACK_POOL.iter() {
            slot.store(0, Ordering::SeqCst);
        }
        STACK_OVERFLOW.lock().clear();
        Fresh {
            _guard: guard,
            saved_ready,
        }
    }

    /// A hard-guarded block reaches the pool; anything else is leaked. So
    /// "was it reclaimed" is "is it in the pool".
    fn pooled(base: usize) -> bool {
        STACK_POOL.iter().any(|s| s.load(Ordering::SeqCst) == base)
            || STACK_OVERFLOW.lock().contains(&base)
    }

    fn parked(base: usize) -> Option<u64> {
        RETIRED_STACKS
            .lock()
            .iter()
            .find(|s| s.alloc_base == base)
            .map(|s| s.pending_cpus)
    }

    fn retire(base: usize) {
        retire_stack_after_grace(base, true, true, 0);
    }

    #[test]
    fn on_a_uniprocessor_a_freed_stack_is_reusable_at_once() {
        // Only CPU 0 has an executor, and CPU 0 is the one retiring: there is
        // no sibling that could hold a parked frame, so waiting for one would
        // be waiting forever.
        let _f = fresh(0b1);
        retire(0x1000_0000);
        assert!(pooled(0x1000_0000));
        assert_eq!(
            parked(0x1000_0000),
            None,
            "nothing to wait for, yet it waited"
        );
    }

    #[test]
    fn a_stack_is_held_until_every_other_ready_cpu_has_passed_through() {
        let _f = fresh(0b1011); // CPUs 0, 1 and 3 have executors; we are 0.
        retire(0x2000_0000);
        assert_eq!(
            parked(0x2000_0000),
            Some(0b1010),
            "the retiring CPU waited on itself"
        );
        assert!(!pooled(0x2000_0000));

        note_cpu_quiescent(1);
        assert_eq!(parked(0x2000_0000), Some(0b1000));
        assert!(
            !pooled(0x2000_0000),
            "reclaimed with CPU 3 still unaccounted for"
        );

        note_cpu_quiescent(3);
        assert_eq!(parked(0x2000_0000), None);
        assert!(pooled(0x2000_0000));
    }

    #[test]
    fn a_cpu_reporting_twice_does_not_count_twice() {
        let _f = fresh(0b0111);
        retire(0x3000_0000);
        assert_eq!(parked(0x3000_0000), Some(0b0110));
        note_cpu_quiescent(1);
        note_cpu_quiescent(1);
        note_cpu_quiescent(1);
        assert_eq!(
            parked(0x3000_0000),
            Some(0b0100),
            "a repeat report cleared CPU 2"
        );
        assert!(!pooled(0x3000_0000));
    }

    #[test]
    fn a_cpu_that_appears_after_the_retirement_is_not_waited_on() {
        // The mask is sampled at retirement on purpose: a CPU whose executor
        // did not exist when the block was freed cannot hold a frame parked on
        // it, so making the block wait for it would be a leak, not caution.
        let _f = fresh(0b0011);
        retire(0x4000_0000);
        assert_eq!(parked(0x4000_0000), Some(0b0010));
        crate::runtime::set_executor_ready_mask_for_test(0b1111);
        note_cpu_quiescent(1);
        assert!(pooled(0x4000_0000));
    }

    #[test]
    fn an_id_past_the_mask_reports_for_nobody() {
        let _f = fresh(0b0011);
        // Waited on by the boot CPU and CPU 2 — the shape a block retired by
        // CPU 1 has. `1u64 << 64` is not a no-op: on x86 the shift amount
        // wraps, so id 64 would report for CPU 0 and id 127 for CPU 63. Every
        // other per-CPU accessor in this crate refuses such an id.
        park_as(0x5000_0000, 0b0101);
        note_cpu_quiescent(64);
        note_cpu_quiescent(127);
        note_cpu_quiescent(usize::MAX);
        assert_eq!(
            parked(0x5000_0000),
            Some(0b0101),
            "an id with no bit cleared one"
        );
        assert!(!pooled(0x5000_0000));
        note_cpu_quiescent(0);
        note_cpu_quiescent(2);
        assert!(pooled(0x5000_0000));
    }

    /// Park a block as if a CPU other than this host's CPU 0 had retired it,
    /// so the waited-on set can include bit 0 — which is what a real machine
    /// looks like whenever the retiring CPU is not the boot CPU.
    fn park_as(base: usize, pending_cpus: u64) {
        let mut retired = RETIRED_STACKS.lock();
        let slot = retired
            .iter_mut()
            .find(|s| s.alloc_base == 0)
            .expect("retired table full");
        // Ocupar un hueco a mano cuenta igual que ocuparlo por la puerta: ver
        // `RETIRED_OCCUPIED`. Sin esto el contador se queda en cero, el barrido
        // sale por la salida rapida y lo aparcado aqui no se reclama nunca.
        RETIRED_OCCUPIED.fetch_add(1, Ordering::SeqCst);
        RETIRED_PENDING_CPUS.fetch_or(pending_cpus, Ordering::SeqCst);
        *slot = RetiredStack {
            alloc_base: base,
            hard_guard_bottom: true,
            hard_guard_top: true,
            protected: 0,
            pending_cpus,
        };
    }

    #[test]
    fn more_ready_blocks_than_one_batch_are_all_reclaimed() {
        let _f = fresh(0b0011);
        let n = 3 * RECLAIM_BATCH + 1;
        for i in 0..n {
            park_as(0x7000_0000 + i * 0x10_0000, 0b0010);
        }
        note_cpu_quiescent(1);
        for i in 0..n {
            assert!(
                pooled(0x7000_0000 + i * 0x10_0000),
                "block {} left behind",
                i
            );
        }
        assert_eq!(RETIRED_OCCUPIED.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_guard_is_unprotected_with_the_table_let_go() {
        // Unprotecting is a page-table change and a TLB shootdown; a CPU
        // spinning on the table's lock with interrupts off never answers it.
        use core::sync::atomic::AtomicBool;
        static FREE: AtomicBool = AtomicBool::new(false);
        static CALLED: AtomicBool = AtomicBool::new(false);
        fn unprotect(_base: usize, _len: usize) {
            CALLED.store(true, Ordering::SeqCst);
            let free =
                RETIRED_STACKS.try_lock().is_some() && STACK_QUAR_UNPROTECT.try_lock().is_some();
            FREE.store(free, Ordering::SeqCst);
        }
        let _f = fresh(0b0011);
        let saved = STACK_QUAR_UNPROTECT.lock().replace(unprotect);
        park_as(0x7800_0000, 0b0010);
        for slot in RETIRED_STACKS.lock().iter_mut() {
            if slot.alloc_base == 0x7800_0000 {
                slot.protected = STACK_SIZE;
            }
        }
        note_cpu_quiescent(1);
        *STACK_QUAR_UNPROTECT.lock() = saved;
        assert!(CALLED.load(Ordering::SeqCst));
        assert!(
            FREE.load(Ordering::SeqCst),
            "unprotected under the table's lock"
        );
        assert!(pooled(0x7800_0000));
    }

    #[test]
    fn each_block_keeps_its_own_count() {
        let _f = fresh(0b0111);
        retire(0x6000_0000);
        note_cpu_quiescent(1);
        retire(0x6100_0000);
        // The second block was retired after CPU 1 reported, so it still waits
        // for both peers; the first waits only for CPU 2.
        assert_eq!(parked(0x6000_0000), Some(0b0100));
        assert_eq!(parked(0x6100_0000), Some(0b0110));
        note_cpu_quiescent(2);
        assert!(pooled(0x6000_0000));
        assert_eq!(
            parked(0x6100_0000),
            Some(0b0010),
            "the second block was let go early"
        );
        note_cpu_quiescent(1);
        assert!(pooled(0x6100_0000));
    }

    #[test]
    fn a_soft_guarded_block_is_leaked_rather_than_pooled() {
        // `Executor::new`'s reuse path assumes hard guards are already
        // installed, and returning the block to the shared buddy arena is the
        // aliasing the pool exists to prevent — so the only remaining option
        // is to leak it. What matters here is that it does not reach the pool.
        let _f = fresh(0b0001);
        retire_stack_after_grace(0x7000_0000, true, false, 0);
        retire_stack_after_grace(0x7100_0000, false, true, 0);
        assert!(!pooled(0x7000_0000));
        assert!(!pooled(0x7100_0000));
        assert_eq!(
            parked(0x7000_0000),
            None,
            "a leaked block still holds a slot"
        );
        assert_eq!(parked(0x7100_0000), None);
    }

    #[test]
    fn a_quarantined_block_is_unprotected_before_it_is_handed_back() {
        use core::sync::atomic::AtomicUsize;
        static UNPROTECTED: AtomicUsize = AtomicUsize::new(0);
        fn record(usable_base: usize, _size: usize) {
            UNPROTECTED.store(usable_base, Ordering::SeqCst);
        }
        let _f = fresh(0b0011);
        UNPROTECTED.store(0, Ordering::SeqCst);
        // SAFETY: the recorder touches no page tables; this is the host.
        unsafe { set_stack_quarantine_hooks(|_, _| true, record) };

        retire_stack_after_grace(0x8000_0000, true, true, STACK_SIZE);
        assert_eq!(
            UNPROTECTED.load(Ordering::SeqCst),
            0,
            "unprotected before quiescence"
        );
        note_cpu_quiescent(1);
        assert_eq!(
            UNPROTECTED.load(Ordering::SeqCst),
            0x8000_0000 + GUARD_SIZE,
            "a write-protected block went back to the pool still read-only"
        );
        assert!(pooled(0x8000_0000));

        *STACK_QUAR_PROTECT.lock() = None;
        *STACK_QUAR_UNPROTECT.lock() = None;
    }

    /// A stack quarantined only at its top is given back write access to
    /// that same range, not to the whole stack nor from its bottom.
    #[test]
    fn a_quarantine_of_the_top_is_unprotected_where_it_was_protected() {
        use core::sync::atomic::AtomicUsize;
        static BASE: AtomicUsize = AtomicUsize::new(0);
        static LEN: AtomicUsize = AtomicUsize::new(0);
        fn record(usable_base: usize, size: usize) {
            BASE.store(usable_base, Ordering::SeqCst);
            LEN.store(size, Ordering::SeqCst);
        }
        let _f = fresh(0b0011);
        // SAFETY: the recorder touches no page tables; this is the host.
        unsafe { set_stack_quarantine_hooks(|_, _| true, record) };

        retire_stack_after_grace(0x8800_0000, true, true, 3 * PAGE_SIZE);
        note_cpu_quiescent(1);
        assert_eq!(
            (BASE.load(Ordering::SeqCst), LEN.load(Ordering::SeqCst)),
            (
                0x8800_0000 + GUARD_SIZE + STACK_SIZE - 3 * PAGE_SIZE,
                3 * PAGE_SIZE
            )
        );
        assert!(pooled(0x8800_0000));

        *STACK_QUAR_PROTECT.lock() = None;
        *STACK_QUAR_UNPROTECT.lock() = None;
    }

    /// The quarantine covers what was written and a page more, the whole
    /// stack when nothing says what was written, and never more than it.
    #[test]
    fn the_quarantine_covers_what_was_written_and_a_page_more() {
        fn two_pages(_: usize, _: usize) -> Option<usize> {
            Some(2 * PAGE_SIZE - 100)
        }
        fn all_but_a_page(_: usize, size: usize) -> Option<usize> {
            Some(size - PAGE_SIZE + 1)
        }
        fn unknown(_: usize, _: usize) -> Option<usize> {
            None
        }
        let _g = with_dirty_depth_hook(Some(two_pages));
        assert_eq!(quarantine_len(0x1000_0000, STACK_SIZE), 3 * PAGE_SIZE);
        drop(_g);
        let _g = with_dirty_depth_hook(Some(all_but_a_page));
        assert_eq!(quarantine_len(0x1000_0000, STACK_SIZE), STACK_SIZE);
        drop(_g);
        let _g = with_dirty_depth_hook(Some(unknown));
        assert_eq!(quarantine_len(0x1000_0000, STACK_SIZE), STACK_SIZE);
        drop(_g);
        let _g = with_dirty_depth_hook(None);
        assert_eq!(quarantine_len(0x1000_0000, STACK_SIZE), STACK_SIZE);
    }

    /// El anillo de diagnostico, que es lo que `Drop for Executor` usa para
    /// decidir que bloque se desaloja cuando la cuarentena esta armada.
    ///
    /// Lo que devuelve es el bloque DESALOJADO, no el que entra: en
    /// bare-metal ese es el que se da por retirado para siempre (no vuelve a
    /// la arena compartida), asi que confundirlo con el que acaba de entrar
    /// seria liberar el bloque que se acaba de proteger.
    #[test]
    fn the_quarantine_ring_hands_back_the_block_it_evicts() {
        let _f = fresh(0b0001);
        for slot in QUAR_RING_SLOTS.iter() {
            slot.store(0, Ordering::SeqCst);
        }
        QUAR_RING_IDX.store(0, Ordering::SeqCst);

        // Las primeras QUAR_RING entradas desalojan huecos vacios: cero, que
        // es "no habia nada", no "se desalojo la direccion 0".
        let first: alloc::vec::Vec<usize> =
            (0..QUAR_RING).map(|i| 0x1_0000 + i * ALLOC_SIZE).collect();
        for base in first.iter() {
            assert_eq!(quar_ring_push(*base), 0, "el anillo empezaba vacio");
        }
        // Y a partir de ahi, cada entrada saca la mas vieja, en orden.
        for (i, base) in first.iter().enumerate() {
            let fresh_base = 0x9_0000 + i * ALLOC_SIZE;
            assert_eq!(
                quar_ring_push(fresh_base),
                *base,
                "la vuelta {i} del anillo no saco el bloque mas antiguo"
            );
        }

        for slot in QUAR_RING_SLOTS.iter() {
            slot.store(0, Ordering::SeqCst);
        }
        QUAR_RING_IDX.store(0, Ordering::SeqCst);
    }

    /// El indice del anillo es un contador que no se reinicia nunca, asi que
    /// la unica cosa que lo mantiene dentro de la tabla es el `%`. Un
    /// desbordamiento del contador es la primera vez que ese modulo tiene que
    /// valer para algo.
    #[test]
    fn the_ring_index_stays_inside_the_table_across_a_counter_wrap() {
        let _f = fresh(0b0001);
        for slot in QUAR_RING_SLOTS.iter() {
            slot.store(0, Ordering::SeqCst);
        }
        QUAR_RING_IDX.store(usize::MAX - 2, Ordering::SeqCst);

        // Cuatro entradas: tres antes del desbordamiento y una despues. Nadie
        // escribe fuera, y el bloque que entro vuelve a salir una vuelta
        // despues, con el indice ya reiniciado.
        for i in 0..4 {
            quar_ring_push(0x4_0000 + i * ALLOC_SIZE);
        }
        let live: alloc::vec::Vec<usize> = QUAR_RING_SLOTS
            .iter()
            .map(|s| s.load(Ordering::SeqCst))
            .filter(|v| *v != 0)
            .collect();
        assert_eq!(
            live.len(),
            4,
            "una entrada se perdio o se escribio dos veces"
        );

        for slot in QUAR_RING_SLOTS.iter() {
            slot.store(0, Ordering::SeqCst);
        }
        QUAR_RING_IDX.store(0, Ordering::SeqCst);
    }

    #[test]
    fn a_full_table_leaks_the_block_rather_than_handing_it_back_early() {
        let _f = fresh(0b0011);
        for i in 0..RETIRED_STACKS_CAP {
            retire(0x9000_0000 + i * ALLOC_SIZE);
        }
        assert_eq!(parked(0x9000_0000), Some(0b0010));
        let overflow = 0x9000_0000 + RETIRED_STACKS_CAP * ALLOC_SIZE;
        retire(overflow);
        // No slot, so no way to know when it is safe: the one thing that must
        // not happen is for it to be reused anyway.
        assert_eq!(parked(overflow), None);
        assert!(
            !pooled(overflow),
            "a block with nowhere to wait was handed out anyway"
        );
    }

    #[test]
    fn one_peer_that_never_reports_holds_every_block_retired_after_it() {
        // Why the call site matters as much as the arithmetic. The mask is
        // sampled once, at retirement, and only a report clears a bit — so a
        // single ready CPU that never reaches a quiescent point pins every
        // block retired from then on, until the table is full and the rest
        // are leaked outright. `Executor::run`'s idle branch is where an idle
        // CPU sits, and it is why that branch reports before it halts.
        let _f = fresh(0b0111);
        for i in 0..8 {
            retire(0xb000_0000 + i * ALLOC_SIZE);
        }
        for _ in 0..4 {
            note_cpu_quiescent(1);
        }
        for i in 0..8 {
            let base = 0xb000_0000 + i * ALLOC_SIZE;
            assert_eq!(parked(base), Some(0b0100), "block {}", i);
            assert!(!pooled(base));
        }
        note_cpu_quiescent(2);
        for i in 0..8 {
            assert!(pooled(0xb000_0000 + i * ALLOC_SIZE), "block {}", i);
        }
    }

    #[test]
    fn the_pool_falls_back_to_the_retention_list_instead_of_the_heap() {
        // A coroutine stack block must never reach the shared buddy arena,
        // which also backs userspace frames. Past `STACK_POOL_CAP` the
        // overflow list is what keeps it in stack land.
        let _f = fresh(0b0001);
        for i in 0..STACK_POOL_CAP + 4 {
            retire(0xa000_0000 + i * ALLOC_SIZE);
        }
        for i in 0..STACK_POOL_CAP + 4 {
            assert!(pooled(0xa000_0000 + i * ALLOC_SIZE), "block {} was lost", i);
        }
        assert_eq!(STACK_OVERFLOW.lock().len(), 4);
        // And they come back out, pool first then the retention list.
        let mut seen = 0;
        while stack_pool_pop().is_some() {
            seen += 1;
        }
        assert_eq!(seen, STACK_POOL_CAP + 4);
    }

    /// El contador vale, paso a paso, el numero real de huecos ocupados.
    ///
    /// Es la unica cosa que sostiene la salida rapida de
    /// `observe_cpu_quiescent_locked`: un contador que se quede ALTO solo
    /// cuesta un recorrido de mas, pero uno que se quede BAJO deja bloques
    /// aparcados para siempre, y eso en la maquina es memoria de pila que no
    /// vuelve. Asi que se comprueba despues de CADA operacion, no al final.
    ///
    /// La secuencia es pseudoaleatoria y no una lista escrita a mano porque lo
    /// que puede desincronizar el contador son las combinaciones: retirar sobre
    /// un hueco que acaba de quedar libre, reportar por una CPU que ya reporto,
    /// llenar la tabla y retirar una vez mas, reportar con la tabla vacia.
    #[test]
    fn the_count_is_always_the_number_of_occupied_slots() {
        let _f = fresh(0b0111);
        let occupied = || {
            RETIRED_STACKS
                .lock()
                .iter()
                .filter(|s| s.alloc_base != 0)
                .count()
        };
        let mut seed = 0x243f_6a88_85a3_08d3u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for step in 0..4000u64 {
            match next() % 3 {
                0 => retire(0xf000_0000 + (next() % 64) as usize * ALLOC_SIZE),
                1 => note_cpu_quiescent((next() % 4) as usize),
                _ => park_as(
                    0xf800_0000 + (next() % 64) as usize * ALLOC_SIZE,
                    next() % 0b1000,
                ),
            }
            assert_eq!(
                RETIRED_OCCUPIED.load(Ordering::SeqCst),
                occupied(),
                "el contador se desincronizo en el paso {}",
                step
            );
            let waited = RETIRED_STACKS
                .lock()
                .iter()
                .fold(0u64, |m, s| m | s.pending_cpus);
            assert_eq!(
                waited & !RETIRED_PENDING_CPUS.load(Ordering::SeqCst),
                0,
                "un hueco espera a una CPU que la mascara ya no tiene, paso {}",
                step
            );
        }
    }

    /// Y la salida rapida no se salta ni un reclamo: con la misma secuencia de
    /// entrada, el conjunto de bloques que acaban en el fondo es el mismo con
    /// la cota que sin ella.
    ///
    /// El «sin ella» se simula poniendo el contador por encima de cero antes de
    /// cada barrido, que es exactamente lo que hacia el codigo de antes:
    /// recorrer la tabla entera sin preguntar si habia algo. Si la cota se
    /// comiera un reclamo, los dos conjuntos no coincidirian.
    #[test]
    fn the_bounded_sweep_reclaims_exactly_what_the_unbounded_one_would() {
        fn run(force_full_sweep: bool) -> alloc::vec::Vec<usize> {
            let _f = fresh(0b0111);
            let bases: alloc::vec::Vec<usize> =
                (0..12).map(|i| 0x1_0000_0000 + i * ALLOC_SIZE).collect();
            for (i, base) in bases.iter().enumerate() {
                // Mitad por la puerta normal y mitad aparcados a mano, para que
                // el conjunto esperado no sea trivialmente "todos".
                if i % 2 == 0 {
                    retire(*base);
                } else {
                    park_as(*base, 0b0101);
                }
                for cpu in 0..3 {
                    if force_full_sweep {
                        // Lo que hacia el codigo de antes de la cota.
                        RETIRED_OCCUPIED.fetch_add(1, Ordering::SeqCst);
                        note_cpu_quiescent(cpu);
                        RETIRED_OCCUPIED.fetch_sub(1, Ordering::SeqCst);
                    } else {
                        note_cpu_quiescent(cpu);
                    }
                }
            }
            let mut got: alloc::vec::Vec<usize> =
                bases.into_iter().filter(|b| pooled(*b)).collect();
            got.sort_unstable();
            got
        }
        let bounded = run(false);
        let unbounded = run(true);
        assert_eq!(
            bounded, unbounded,
            "la cota reclama un conjunto distinto del recorrido entero"
        );
        assert!(
            !bounded.is_empty(),
            "ninguno de los dos reclamo nada: el test no prueba nada"
        );
    }

    /// Una CPU que nunca se queda sin trabajo ni agota su turno solo pasa por
    /// la cima del bucle de `Executor::run`: ese punto basta para soltar lo
    /// que la tabla le esperaba, y sin el, el bloque se quedaba aparcado para
    /// siempre (en hardware real, la tabla llena a los dos minutos).
    #[test]
    fn a_cpu_that_only_polls_releases_what_waits_on_it() {
        let _f = fresh(0b0111);
        retire(0x3_0000_0000);
        assert_eq!(parked(0x3_0000_0000), Some(0b0110));
        assert_eq!(RETIRED_PENDING_CPUS.load(Ordering::SeqCst), 0b0110);

        // Una CPU a la que nadie espera no toca la tabla.
        note_cpu_quiescent_between_polls(3);
        assert_eq!(parked(0x3_0000_0000), Some(0b0110));

        note_cpu_quiescent_between_polls(1);
        assert_eq!(parked(0x3_0000_0000), Some(0b0100));
        assert_eq!(RETIRED_PENDING_CPUS.load(Ordering::SeqCst), 0b0100);
        assert!(!pooled(0x3_0000_0000));

        note_cpu_quiescent_between_polls(2);
        assert!(pooled(0x3_0000_0000), "la CPU ocupada no solto el bloque");
        assert_eq!(parked(0x3_0000_0000), None);
        assert_eq!(RETIRED_PENDING_CPUS.load(Ordering::SeqCst), 0);
        assert_eq!(RETIRED_OCCUPIED.load(Ordering::SeqCst), 0);
    }

    /// Mas bloques que huecos, retirados mientras dos CPUs solo hacen polls:
    /// ninguno se pierde por tabla llena.
    #[test]
    fn busy_cpus_keep_the_table_from_filling() {
        let _f = fresh(0b0111);
        let leaked = RETIRED_OVERFLOW.load(Ordering::SeqCst);
        for i in 0..(3 * RETIRED_STACKS_CAP) {
            retire(0x4_0000_0000 + i * ALLOC_SIZE);
            note_cpu_quiescent_between_polls(1);
            note_cpu_quiescent_between_polls(2);
            // El fondo es acotado; vaciarlo para no confundir "reclamado" con
            // "no cabia en el fondo".
            for slot in STACK_POOL.iter() {
                slot.store(0, Ordering::SeqCst);
            }
            STACK_OVERFLOW.lock().clear();
        }
        assert_eq!(RETIRED_OVERFLOW.load(Ordering::SeqCst), leaked);
        assert_eq!(RETIRED_OCCUPIED.load(Ordering::SeqCst), 0);
    }

    /// A CPU slow to reach a quiescent point while more stacks retire than the
    /// table holds: none is leaked, each waits past the table for that CPU,
    /// and all go back once it gets there (2027-01-02: 3414 leaked whole on
    /// a 20-CPU build, the table long empty again when looked at).
    #[test]
    fn a_full_table_spills_instead_of_leaking() {
        let _f = fresh(0b0011);
        let leaked = RETIRED_OVERFLOW.load(Ordering::SeqCst);
        let n = 3 * RETIRED_STACKS_CAP + 5;
        for i in 0..n {
            retire(0x6_0000_0000 + i * ALLOC_SIZE);
        }
        assert_eq!(
            RETIRED_OVERFLOW.load(Ordering::SeqCst),
            leaked,
            "leaked at a full table"
        );
        assert_eq!(RETIRED_OCCUPIED.load(Ordering::SeqCst), RETIRED_STACKS_CAP);
        assert_eq!(
            RETIRED_SPILLED.load(Ordering::SeqCst),
            n - RETIRED_STACKS_CAP
        );
        assert_eq!(stack_leak_stats().retired_waiting, n);
        assert_ne!(stack_leak_stats().full_waited_on & 0b10, 0);
        // Still waiting: nothing reclaimed before CPU 1 gets there.
        assert!(!pooled(0x6_0000_0000 + (n - 1) * ALLOC_SIZE));
        let mut back = 0;
        note_cpu_quiescent(1);
        // Pool and overflow hold them all; count and empty both.
        back += STACK_POOL
            .iter()
            .filter(|s| s.load(Ordering::SeqCst) != 0)
            .count();
        back += STACK_OVERFLOW.lock().len();
        assert_eq!(back, n, "not every block went back");
        assert_eq!(RETIRED_OCCUPIED.load(Ordering::SeqCst), 0);
        assert_eq!(RETIRED_SPILLED.load(Ordering::SeqCst), 0);
        assert_eq!(RETIRED_PENDING_CPUS.load(Ordering::SeqCst), 0);
        assert_eq!(
            RETIRED_SPILL.lock().capacity(),
            0,
            "the emptied spill kept its buffer"
        );
    }

    /// Y la salida rapida solo se toma con la tabla de verdad vacia: un bloque
    /// aparcado la desarma.
    #[test]
    fn a_pending_block_disarms_the_early_return() {
        let _f = fresh(0b0011);
        assert_eq!(RETIRED_OCCUPIED.load(Ordering::SeqCst), 0);
        retire(0x2_0000_0000);
        assert_eq!(
            RETIRED_OCCUPIED.load(Ordering::SeqCst),
            1,
            "un bloque esperando dejo el contador en cero"
        );
        note_cpu_quiescent(1);
        assert!(pooled(0x2_0000_0000), "la cota se comio el reclamo");
        assert_eq!(
            RETIRED_OCCUPIED.load(Ordering::SeqCst),
            0,
            "el reclamo no bajo el contador"
        );
    }

    /// Rows for el barrido de cuarentena y el fondo de pilas, que es lo que el
    /// bucle del planificador de **cada CPU** atraviesa en cada punto de
    /// planificacion.
    ///
    /// `note_cpu_quiescent` se llama tres veces por vuelta de
    /// `run_until_idle` (`runtime.rs:1757`, `:1796`, `:1853`), o sea en cada
    /// preempcion y en cada aparcada. Y cada llamada hace dos cosas que no
    /// dependen de si hay algo que reclamar:
    ///
    /// 1. Toma `RETIRED_STACKS.lock()`, que es **un solo `spin::Mutex` global
    ///    para todas las CPUs**. En una maquina con varios nucleos los bucles
    ///    de planificacion se serializan ahi.
    /// 2. Recorre los [`RETIRED_STACKS_CAP`] huecos **enteros**, 256 de 40
    ///    bytes = 10 KiB, ~160 lineas de cache, sin cota ninguna. En regimen
    ///    estable la tabla esta casi siempre vacia, asi que son 256 lecturas
    ///    para no enterarse de nada.
    ///
    /// Es la misma forma que los dos cables trampa del #1800 (512 huecos
    /// atomicos en cada malloc) y que el `stack_pool_pop` de antes de su carga
    /// relajada. La fila que lo dice es
    /// `sweep_the_retired_table_with_nothing_in_it` leida contra
    /// `sweep_the_retired_table_with_one_block_pending`: si las dos dan la
    /// misma cifra, el barrido no va de cuantos bloques hay esperando.
    ///
    /// Las filas del fondo estan al lado porque son el otro extremo de la
    /// misma preempcion: `stack_pool_pop` la pide en `Executor::new` y
    /// `stack_pool_push` la devuelve al reclamar. Las dos recorren
    /// [`STACK_POOL_CAP`] huecos, y las dos ya llevan la carga relajada
    /// delante del RMW, asi que estan aqui para **confirmar** que ese arreglo
    /// sigue puesto y no para buscarle un hallazgo.
    ///
    /// Caveats, los de siempre en este crate: el anfitrion tiene una CPU, asi
    /// que **ninguna fila incluye la contienda del cerrojo global**, que es
    /// justo lo que mas duele en la maquina; `cpu_id()` es 0; y el perfil de
    /// test paga `debug_assert!`s que el kernel no paga. Cada fila sostiene el
    /// cerrojo de test de este modulo y deja los globales como estaban.
    #[cfg(test)]
    mod benches {
        use super::*;
        use test::{black_box, Bencher};

        /// Bases separadas `ALLOC_SIZE` para que no se solapen entre si.
        fn retire_n(n: usize) {
            for i in 0..n {
                retire(0xc000_0000 + i * ALLOC_SIZE);
            }
        }

        // ── el barrido de cuarentena, por punto de planificacion ───────────

        /// **El caso comun**: tabla vacia. El cerrojo global mas 256 huecos
        /// leidos para nada. Leer las dos filas de abajo contra esta.
        #[bench]
        fn sweep_the_retired_table_with_nothing_in_it(b: &mut Bencher) {
            let _f = fresh(0b0001);
            b.iter(|| note_cpu_quiescent(black_box(0)));
        }

        /// Un bloque esperando a un par que no es quien barre: un hueco
        /// ocupado de 256. Si cuesta lo mismo que la fila de arriba, el
        /// barrido no va de cuantos bloques hay.
        #[bench]
        fn sweep_the_retired_table_with_one_block_pending(b: &mut Bencher) {
            let _f = fresh(0b0011);
            retire_n(1);
            b.iter(|| note_cpu_quiescent(black_box(0)));
        }

        /// Y la tabla llena, que es la cota de arriba del barrido.
        #[bench]
        fn sweep_the_retired_table_full(b: &mut Bencher) {
            let _f = fresh(0b0011);
            retire_n(RETIRED_STACKS_CAP);
            b.iter(|| note_cpu_quiescent(black_box(0)));
        }

        /// El cerrojo global solo, sin barrido: lo que queda si el recorrido
        /// se acota. Con una sola CPU es un `swap` sin contienda, asi que esta
        /// fila es el **suelo optimista** — en la maquina es el punto donde
        /// los bucles de planificacion se encuentran.
        #[bench]
        fn take_the_retired_table_lock_and_nothing_else(b: &mut Bencher) {
            let _f = fresh(0b0001);
            b.iter(|| black_box(RETIRED_STACKS.lock()[0].alloc_base));
        }

        // ── el fondo de pilas, una vez por preempcion en cada sentido ──────

        /// Lo que `Executor::new` paga por preguntar al fondo vacio. Con la
        /// carga relajada delante son 128 lecturas; sin ella eran 128 RMW.
        #[bench]
        fn take_a_stack_from_an_empty_pool(b: &mut Bencher) {
            let _f = fresh(0b0001);
            b.iter(|| black_box(stack_pool_pop()));
        }

        /// Un acierto en el ULTIMO hueco, que es el peor caso de la busqueda.
        /// Se devuelve dentro del bucle para que la fila mida siempre un
        /// acierto y no un fondo que se vacia en la primera vuelta.
        #[bench]
        fn take_a_stack_from_a_pool_holding_one_in_the_last_slot(b: &mut Bencher) {
            let _f = fresh(0b0001);
            let base = 0xd000_0000;
            b.iter(|| {
                STACK_POOL[STACK_POOL_CAP - 1].store(base, Ordering::SeqCst);
                black_box(stack_pool_pop())
            });
        }

        /// Y la devolucion al fondo vacio: acierta en el primer hueco.
        #[bench]
        fn give_a_stack_back_to_an_empty_pool(b: &mut Bencher) {
            let _f = fresh(0b0001);
            let base = 0xd100_0000;
            b.iter(|| {
                let ok = stack_pool_push(black_box(base));
                STACK_POOL[0].store(0, Ordering::SeqCst);
                black_box(ok)
            });
        }

        /// La devolucion a un fondo lleno: 128 huecos recorridos para
        /// responder `false`, y el bloque se va a la lista de retencion.
        #[bench]
        fn give_a_stack_back_to_a_full_pool(b: &mut Bencher) {
            let _f = fresh(0b0001);
            for (i, slot) in STACK_POOL.iter().enumerate() {
                slot.store(0xe000_0000 + i * ALLOC_SIZE, Ordering::SeqCst);
            }
            b.iter(|| black_box(stack_pool_push(black_box(0xd200_0000))));
        }

        /// El contador que `/proc/perf/kernel` imprime: cuenta los huecos
        /// ocupados y luego toma el `spin::Mutex` de la lista de retencion.
        #[bench]
        fn read_the_stack_pool_counters_with_an_empty_pool(b: &mut Bencher) {
            let _f = fresh(0b0001);
            b.iter(stack_pool_stats);
        }
    }
}

/// The two live-stack registries and the two overlap checks over them.
///
/// Neither had a test, and a false positive in either one is not a wrong log
/// line: both callers in `zCore/src/memory.rs` end in `panic!`, inside the
/// global allocator, with the heap lock just released. A false negative is the
/// `[double-alloc]` they were written to catch going past unnoticed.
#[cfg(test)]
mod stack_registry_tests {
    use super::*;
    use core::sync::atomic::Ordering;

    /// Both registries are module globals; every test here empties them.
    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        super::executor_globals_lock()
    }

    struct Clean(std::sync::MutexGuard<'static, ()>);

    impl Drop for Clean {
        fn drop(&mut self) {
            for slot in STACK_REG.iter() {
                slot.store(0, Ordering::SeqCst);
            }
            for slot in STACK_REG_BASE.iter() {
                slot.store(0, Ordering::SeqCst);
            }
            for word in STACK_REG_OCC.iter() {
                word.store(0, Ordering::SeqCst);
            }
            STACK_REG_OVERFLOW.store(0, Ordering::SeqCst);
            STACK_REG_BASE_OVERFLOW.store(0, Ordering::SeqCst);
            // The two scan bounds are monotonic in production, on purpose.
            // Emptying the tables without lowering them would leave every
            // later test and bench row scanning the deepest slot any earlier
            // one happened to touch, so the fixture that empties the tables
            // puts the bounds back with them.
            STACK_REG_HWM.store(0, Ordering::SeqCst);
            STACK_REG_BASE_HWM.store(0, Ordering::SeqCst);
        }
    }

    /// Empty both registries and both scan bounds *without* taking the lock,
    /// for a case that already holds it through a [`Clean`] guard and wants a
    /// fresh table for the next one. `clean()` cannot be nested: the lock is a
    /// plain `std::sync::Mutex`, and taking it twice on one thread hangs.
    fn wipe_registries() {
        for slot in STACK_REG.iter() {
            slot.store(0, Ordering::SeqCst);
        }
        for slot in STACK_REG_BASE.iter() {
            slot.store(0, Ordering::SeqCst);
        }
        for word in STACK_REG_OCC.iter() {
            word.store(0, Ordering::SeqCst);
        }
        STACK_REG_OVERFLOW.store(0, Ordering::SeqCst);
        STACK_REG_BASE_OVERFLOW.store(0, Ordering::SeqCst);
        STACK_REG_HWM.store(0, Ordering::SeqCst);
        STACK_REG_BASE_HWM.store(0, Ordering::SeqCst);
    }
    fn clean() -> Clean {
        let g = test_lock();
        for slot in STACK_REG.iter() {
            slot.store(0, Ordering::SeqCst);
        }
        for slot in STACK_REG_BASE.iter() {
            slot.store(0, Ordering::SeqCst);
        }
        for word in STACK_REG_OCC.iter() {
            word.store(0, Ordering::SeqCst);
        }
        STACK_REG_OVERFLOW.store(0, Ordering::SeqCst);
        STACK_REG_BASE_OVERFLOW.store(0, Ordering::SeqCst);
        STACK_REG_HWM.store(0, Ordering::SeqCst);
        STACK_REG_BASE_HWM.store(0, Ordering::SeqCst);
        Clean(g)
    }

    /// A plausible stack allocation base: page-aligned and far from both ends
    /// of the address space, so a test that means to overflow has to say so.
    const BASE: usize = 0x1000_0000;

    /// `polled` went from one shared word to one per CPU, so the reader has to
    /// add them up: a sum that only read CPU 0 would report a fraction of the
    /// polls and make `/proc/perf/kernel` quietly wrong.
    #[test]
    fn the_poll_count_is_the_sum_over_every_cpu() {
        let _g = test_lock();
        let saved: std::vec::Vec<u64> = SCHED_POLLED
            .iter()
            .map(|c| c.0.swap(0, Ordering::SeqCst))
            .collect();
        // Tres CPUs distintas, incluida la ultima de la tabla.
        SCHED_POLLED[0].0.store(5, Ordering::SeqCst);
        SCHED_POLLED[1].0.store(7, Ordering::SeqCst);
        SCHED_POLLED[lock::MAX_CORE_NUM - 1]
            .0
            .store(11, Ordering::SeqCst);
        let (polled, _, _) = sched_stats();
        for (c, v) in SCHED_POLLED.iter().zip(saved) {
            c.0.store(v, Ordering::SeqCst);
        }
        assert_eq!(
            polled, 23,
            "el conteo de polls no suma todas las CPUs: /proc miente"
        );
    }

    // ── the bound in front of the two tripwires ────────────────────────────

    /// What each lookup did before `STACK_REG_BASE_HWM` and `STACK_REG_HWM`
    /// bounded it: the whole table, every time.
    fn unbounded_heap_lookup(ptr: usize, len: usize) -> Option<usize> {
        let a_end = ptr.saturating_add(len);
        for slot in STACK_REG_BASE.iter() {
            let base = slot.load(Ordering::Acquire);
            if base == 0 {
                continue;
            }
            let b_end = base.saturating_add(ALLOC_SIZE);
            if ptr < b_end && base < a_end {
                return Some(base);
            }
        }
        None
    }

    /// The frame table's twin of [`unbounded_heap_lookup`].
    fn unbounded_frame_lookup(start: usize, len: usize) -> Option<usize> {
        let end = start.saturating_add(len);
        for slot in STACK_REG.iter() {
            let base = slot.load(Ordering::Acquire);
            if base != 0 && start < base.saturating_add(ALLOC_SIZE) && base < end {
                return Some(base);
            }
        }
        None
    }

    /// A base that cannot overlap any other: bases are spaced four MiB apart,
    /// which is more than `ALLOC_SIZE`.
    fn nth(i: usize) -> usize {
        BASE + (i + 1) * 4 * 1024 * 1024
    }

    /// The bound may only ever over-approximate, so the two lookups have to
    /// agree on every state the registries can be in — including after the
    /// churn that moves live stacks to higher slots than the bound was first
    /// raised for.
    #[test]
    fn the_scan_bound_never_hides_a_live_stack() {
        let _c = clean();
        let mut compared = 0usize;
        let mut hits = 0usize;
        let mut misses = 0usize;

        // How many stacks are live, from none to a full table.
        for &live in &[0usize, 1, 2, 4, 7, 64, 511, 512] {
            wipe_registries();
            for i in 0..live {
                publish_live_stack(nth(i));
            }
            // A base that is there, one that never was, and the slot just
            // past the deepest one in use.
            for probe in [nth(0), nth(live.saturating_sub(1)), nth(live), nth(600)] {
                assert_eq!(
                    alloc_overlaps_live_stack(probe, 64),
                    unbounded_heap_lookup(probe, 64),
                    "heap lookup disagreed with the full walk: live={live} probe={probe:#x}",
                );
                assert_eq!(
                    overlapping_live_stack(probe, 4096),
                    unbounded_frame_lookup(probe, 4096),
                    "frame lookup disagreed with the full walk: live={live} probe={probe:#x}",
                );
                if unbounded_heap_lookup(probe, 64).is_some() {
                    hits += 1;
                } else {
                    misses += 1;
                }
                compared += 2;
            }
        }

        // Churn: fill, retract from the bottom, and re-publish. The freed
        // slots are reused from slot 0, so this is the shape that would catch
        // a bound that tracked *current* occupancy instead of the high-water
        // mark — and it is also the shape a real machine produces, since
        // transient executors come and go while the immortal two stay.
        {
            wipe_registries();
            for i in 0..8 {
                publish_live_stack(nth(i));
            }
            for i in 0..5 {
                retract_live_stack(nth(i));
            }
            for i in 8..11 {
                publish_live_stack(nth(i));
            }
            for i in 0..12 {
                let probe = nth(i);
                assert_eq!(
                    alloc_overlaps_live_stack(probe, 64),
                    unbounded_heap_lookup(probe, 64),
                    "heap lookup disagreed after churn: probe={probe:#x}",
                );
                assert_eq!(
                    overlapping_live_stack(probe, 4096),
                    unbounded_frame_lookup(probe, 4096),
                    "frame lookup disagreed after churn: probe={probe:#x}",
                );
                compared += 2;
            }
        }

        assert_eq!(compared, 8 * 4 * 2 + 12 * 2);
        assert!(hits > 0 && misses > 0, "every probe went the same way");
    }

    /// The bound is the thing that makes the scan cheap, so it has to be
    /// tight: a machine with four executors must not be scanning 512 slots.
    #[test]
    fn the_bound_is_as_tight_as_the_slots_actually_used() {
        let _c = clean();
        assert_eq!(STACK_REG_BASE_HWM.load(Ordering::SeqCst), 0);
        assert_eq!(STACK_REG_HWM.load(Ordering::SeqCst), 0);
        for i in 0..4 {
            publish_live_stack(nth(i));
        }
        assert_eq!(
            STACK_REG_BASE_HWM.load(Ordering::SeqCst),
            4,
            "the heap scan reaches past the slots in use"
        );
        assert_eq!(STACK_REG_HWM.load(Ordering::SeqCst), 4);
    }

    /// And it must not come back down, which is the whole safety argument:
    /// a bound that fell to the current occupancy could exclude a slot a
    /// concurrent insert had just taken above it.
    #[test]
    fn retiring_every_stack_does_not_lower_the_bound() {
        let _c = clean();
        for i in 0..6 {
            publish_live_stack(nth(i));
        }
        assert_eq!(STACK_REG_BASE_HWM.load(Ordering::SeqCst), 6);
        for i in 0..6 {
            retract_live_stack(nth(i));
        }
        assert_eq!(
            STACK_REG_BASE_HWM.load(Ordering::SeqCst),
            6,
            "a removal lowered the scan bound"
        );
        assert_eq!(STACK_REG_HWM.load(Ordering::SeqCst), 6);
        // And a stack published afterwards, back in slot 0, is still found.
        publish_live_stack(nth(0));
        assert_eq!(alloc_overlaps_live_stack(nth(0), 64), Some(nth(0)));
        assert_eq!(overlapping_live_stack(nth(0), 4096), Some(nth(0)));
    }

    /// Model the removed summary and reproduce its failing reuse interleaving.
    /// The production lookup must still find the base when this model loses
    /// the replacement's occupancy bit.
    mod occupancy {
        use super::*;

        #[test]
        fn a_reused_slot_remains_visible_when_the_old_remover_clears_its_summary() {
            let _c = clean();
            let old = BASE;
            let replacement = BASE + ALLOC_SIZE * 2;
            stack_reg_insert(old);
            // La precondicion se comprueba AQUI, antes de que haya un hilo al
            // otro lado de una barrera. Estaba dentro del `remover` como un
            // `assert!` sobre su propio `compare_exchange`, y un panico ahi
            // es un hilo que nunca llega a su `wait()`: el hilo principal se
            // queda en `cleared.wait()` para siempre y el test no falla, se
            // CUELGA. No hay nombre de test en la salida, no hay veredicto, y
            // la vuelta entera de la suite se pierde -- lo mismo que hacian
            // los cuatro drenajes sin tope del #1911, por otro camino.
            // Encontrado con la mutacion que convierte el `!= 0` de
            // `stack_reg_insert` en `== 0`: entonces la insercion de arriba no
            // entra, el CAS del `remover` no encaja, y esto colgaba.
            assert_eq!(
                STACK_REG_BASE[0].load(Ordering::SeqCst),
                old,
                "la insercion no dejo la base en el hueco 0, asi que el \
                 interleaving que este test reproduce no puede ocurrir"
            );
            let cleared = std::sync::Arc::new(std::sync::Barrier::new(2));
            let resume = std::sync::Arc::new(std::sync::Barrier::new(2));
            let peer_cleared = cleared.clone();
            let peer_resume = resume.clone();
            let remover = std::thread::spawn(move || {
                // El veredicto sale por el `join`, no por un panico entre dos
                // barreras.
                let took = STACK_REG_BASE[0]
                    .compare_exchange(old, 0, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok();
                peer_cleared.wait();
                peer_resume.wait();
                stack_reg_occ_clear(0);
                took
            });
            cleared.wait();
            stack_reg_insert(replacement);
            resume.wait();
            assert!(
                remover.join().unwrap(),
                "el removedor no se llevo la base que acababa de entrar"
            );
            assert!(!bit_of(0));
            assert_eq!(
                alloc_overlaps_live_stack(replacement + 4096, 8),
                Some(replacement)
            );
        }

        fn bit_of(i: usize) -> bool {
            STACK_REG_OCC[i / 64].load(Ordering::SeqCst) & (1u64 << (i % 64)) != 0
        }

        fn slot_of(base: usize) -> Option<usize> {
            STACK_REG_BASE
                .iter()
                .position(|s| s.load(Ordering::SeqCst) == base)
        }

        #[test]
        fn publishing_a_stack_sets_its_slots_bit_and_retracting_clears_it() {
            let _c = clean();
            stack_reg_insert(BASE);
            let i = slot_of(BASE).expect("la base no entro en la tabla");
            assert!(
                bit_of(i),
                "la base esta puesta y su bit no: el lookup la salta"
            );
            stack_reg_remove(BASE);
            assert!(!bit_of(i), "el bit sobrevivio a su base");
        }

        /// The safe direction: a bit with no base behind it costs one load of a
        /// zero, and must never be reported as an overlap.
        #[test]
        fn a_bit_with_no_base_behind_it_is_not_an_overlap() {
            let _c = clean();
            stack_reg_occ_set(7);
            assert_eq!(
                alloc_overlaps_live_stack(BASE, ALLOC_SIZE),
                None,
                "un bit sin base detras se conto como solape"
            );
            // Y el caso que de verdad muerde: una direccion BAJA. Sin saltar la
            // base cero, el slot vacio se lee como el rango [0, ALLOC_SIZE) y
            // cualquier bloque de ahi abajo sale como solape -- un `panic!`
            // dentro del allocator global por un bit de mas.
            assert_eq!(
                alloc_overlaps_live_stack(0x1000, 0x1000),
                None,
                "un slot vacio se leyo como el rango [0, ALLOC_SIZE)"
            );
        }

        /// The summary must not become the table's capacity: a bit left set
        /// over a free slot would make that slot unreachable for good, and the
        /// table would silently shrink one stack at a time.
        #[test]
        fn a_stale_bit_does_not_cost_the_table_a_slot() {
            let _c = clean();
            // Todos los bits puestos, ninguna base: la tabla esta vacia.
            for word in STACK_REG_OCC.iter() {
                word.store(u64::MAX, Ordering::SeqCst);
            }
            let before = untracked_alloc_stacks();
            stack_reg_insert(BASE);
            assert_eq!(
                untracked_alloc_stacks(),
                before,
                "con los bits sucios la tabla se declaro llena estando vacia"
            );
            assert_eq!(
                alloc_overlaps_live_stack(BASE, ALLOC_SIZE),
                Some(BASE),
                "y la base que si entro no se encuentra"
            );
        }

        /// Every slot the table has stays usable and findable, so the summary
        /// covers the last word as well as the first.
        #[test]
        fn the_whole_table_is_still_reachable_through_the_summary() {
            let _c = clean();
            for i in 0..STACK_REG_SLOTS {
                stack_reg_insert(BASE + i * ALLOC_SIZE);
            }
            assert_eq!(
                untracked_alloc_stacks(),
                0,
                "la tabla no acepto sus propias 512 entradas"
            );
            // La primera, una del medio y la ultima.
            for i in [0, STACK_REG_SLOTS / 2, STACK_REG_SLOTS - 1] {
                let base = BASE + i * ALLOC_SIZE;
                assert_eq!(
                    alloc_overlaps_live_stack(base, 1),
                    Some(base),
                    "la entrada {} no se encuentra por el resumen",
                    i
                );
            }
            for i in 0..STACK_REG_SLOTS {
                stack_reg_remove(BASE + i * ALLOC_SIZE);
            }
            assert_eq!(
                STACK_REG_OCC
                    .iter()
                    .map(|w| w.load(Ordering::SeqCst))
                    .fold(0u64, |a, b| a | b),
                0,
                "al vaciar la tabla quedaron bits puestos"
            );
        }
    }

    use super::{publish_live_stack as publish, retract_live_stack as retract};

    #[test]
    fn both_registries_answer_for_a_stack_the_moment_it_is_published() {
        // The frame allocator reads one of them and the `GlobalAlloc` hook the
        // other. A stack visible to one and not the other is a stack half the
        // machine can be handed.
        let _c = clean();
        publish(BASE);
        let inside = BASE + ALLOC_SIZE / 2;
        assert_eq!(overlapping_live_stack(inside, 64), Some(BASE));
        assert_eq!(alloc_overlaps_live_stack(inside, 64), Some(BASE));
    }

    #[test]
    fn a_stack_only_half_published_is_a_hole_in_one_of_the_two_checks() {
        // This is the shape of the bug: `register_stack` ran at the top of
        // `Executor::new` and `stack_reg_insert` at the bottom, two guard
        // installs and a 2.6 MiB poison loop later. In between, the frame
        // allocator would refuse a block over this stack and the `GlobalAlloc`
        // hook — the one stacks are actually allocated through — would not.
        let _c = clean();
        register_stack(BASE);
        let inside = BASE + ALLOC_SIZE / 2;
        assert_eq!(overlapping_live_stack(inside, 64), Some(BASE));
        assert_eq!(
            alloc_overlaps_live_stack(inside, 64),
            None,
            "this is the window; if it has closed, the test above is the one that matters"
        );
    }

    #[test]
    fn a_retracted_stack_stops_being_reported_by_both() {
        // A stale entry is a permanent false positive, and a false positive
        // here panics the kernel out of the global allocator.
        let _c = clean();
        publish(BASE);
        retract(BASE);
        let inside = BASE + ALLOC_SIZE / 2;
        assert_eq!(overlapping_live_stack(inside, 64), None);
        assert_eq!(alloc_overlaps_live_stack(inside, 64), None);
    }

    #[test]
    fn a_block_ending_exactly_where_a_stack_begins_does_not_overlap() {
        // Half-open ranges: the byte at `base` belongs to the stack, the byte
        // before it does not. Getting this off by one costs a live kernel.
        let _c = clean();
        publish(BASE);
        assert_eq!(overlapping_live_stack(BASE - 4096, 4096), None);
        assert_eq!(alloc_overlaps_live_stack(BASE - 4096, 4096), None);
        assert_eq!(overlapping_live_stack(BASE - 4096, 4097), Some(BASE));
        assert_eq!(alloc_overlaps_live_stack(BASE - 4096, 4097), Some(BASE));
    }

    #[test]
    fn a_block_starting_exactly_where_a_stack_ends_does_not_overlap() {
        let _c = clean();
        publish(BASE);
        assert_eq!(overlapping_live_stack(BASE + ALLOC_SIZE, 4096), None);
        assert_eq!(alloc_overlaps_live_stack(BASE + ALLOC_SIZE, 4096), None);
        assert_eq!(overlapping_live_stack(BASE + ALLOC_SIZE - 1, 1), Some(BASE));
        assert_eq!(
            alloc_overlaps_live_stack(BASE + ALLOC_SIZE - 1, 1),
            Some(BASE)
        );
    }

    #[test]
    fn a_stack_is_reported_by_the_guard_bands_too_not_only_its_usable_part() {
        // The registries record `alloc_base`, which is the bottom guard. A
        // block landing in a guard band is still a block landing on this
        // allocation, and the guard is what an overflow is supposed to hit.
        let _c = clean();
        publish(BASE);
        assert_eq!(overlapping_live_stack(BASE, 8), Some(BASE));
        assert_eq!(alloc_overlaps_live_stack(BASE, 8), Some(BASE));
        let top_guard = BASE + GUARD_SIZE + STACK_SIZE;
        assert_eq!(overlapping_live_stack(top_guard, 8), Some(BASE));
        assert_eq!(alloc_overlaps_live_stack(top_guard, 8), Some(BASE));
    }

    #[test]
    fn a_range_whose_end_overflows_the_address_space_is_never_called_clean() {
        // `overlapping_live_stack` used to `?` on a `checked_add`, which this
        // function spells "no overlap" — the one answer a range it cannot even
        // measure must not give, when the caller reads it as permission to
        // hand the block out.
        let _c = clean();
        publish(BASE);
        assert_eq!(overlapping_live_stack(BASE, usize::MAX), Some(BASE));
        assert_eq!(alloc_overlaps_live_stack(BASE, usize::MAX), Some(BASE));
    }

    #[test]
    fn a_fresh_stack_does_not_flag_itself() {
        // Both doc comments used to promise an exemption for exactly this, and
        // neither function has ever had one. It works because the check runs
        // as part of the allocation and the inserts come after it.
        let _c = clean();
        assert_eq!(alloc_overlaps_live_stack(BASE, ALLOC_SIZE), None);
        publish(BASE);
        // And once published it does flag: a second hand-out of the same block
        // is the double-alloc, whatever its size.
        assert_eq!(alloc_overlaps_live_stack(BASE, ALLOC_SIZE), Some(BASE));
    }

    #[test]
    fn two_stacks_side_by_side_are_told_apart() {
        let _c = clean();
        let second = BASE + ALLOC_SIZE;
        publish(BASE);
        publish(second);
        assert_eq!(alloc_overlaps_live_stack(second + 8, 8), Some(second));
        retract(second);
        assert_eq!(alloc_overlaps_live_stack(second + 8, 8), None);
        assert_eq!(
            alloc_overlaps_live_stack(BASE + 8, 8),
            Some(BASE),
            "retracting one stack unregistered its neighbour"
        );
    }

    #[test]
    fn a_stack_that_did_not_fit_is_counted_rather_than_dropped_in_silence() {
        // A full table makes both checks return false negatives. The counters
        // are what stops a clean result being mistaken for a clean machine.
        let _c = clean();
        for i in 0..MAX_TRACKED_STACKS {
            publish(BASE + (i + 1) * ALLOC_SIZE);
        }
        assert_eq!(untracked_live_stacks(), 0);
        assert_eq!(untracked_alloc_stacks(), 0);
        let overflowing = BASE + (MAX_TRACKED_STACKS + 1) * ALLOC_SIZE;
        publish(overflowing);
        assert_eq!(untracked_live_stacks(), 1);
        assert_eq!(untracked_alloc_stacks(), 1);
        assert_eq!(
            alloc_overlaps_live_stack(overflowing + 8, 8),
            None,
            "the false negative is real — which is what the counter is for"
        );
    }

    #[test]
    fn the_overflow_counters_never_go_back_down() {
        // A dropped insert may later be balanced by that stack being freed,
        // and nothing here can tell. Over-reporting incompleteness is the safe
        // direction for a counter whose only job is to say when a clean result
        // means nothing.
        let _c = clean();
        for i in 0..MAX_TRACKED_STACKS {
            publish(BASE + (i + 1) * ALLOC_SIZE);
        }
        let overflowing = BASE + (MAX_TRACKED_STACKS + 1) * ALLOC_SIZE;
        publish(overflowing);
        retract(overflowing);
        assert_eq!(untracked_live_stacks(), 1);
        assert_eq!(untracked_alloc_stacks(), 1);
    }

    /// Rows for the two double-alloc tripwires, which are the only thing in
    /// this crate on a path the kernel takes on *every* allocation.
    ///
    /// `alloc_overlaps_live_stack` is called by the kernel's `GlobalAlloc` on
    /// every block it hands out, and `overlapping_live_stack` by
    /// `frame_alloc` on every frame range. Both walk a fixed array of 512
    /// `AtomicUsize` — 4 KiB, 64 cachelines — with an `Acquire` load per slot
    /// and no bound on how far they go, whatever the number of live stacks
    /// actually is. So each row here is read for two things: what the check
    /// costs on a machine with four executors (the real case), and whether
    /// that cost has anything to do with four.
    ///
    /// Every row holds the registries' own test lock and empties both tables
    /// on the way out, because they are module globals that the rest of this
    /// file's tests assert on.
    ///
    /// Not modelled, for the same reasons as the crate's other bench modules:
    /// one host thread owns the lines uncontended, where a real machine has
    /// several CPUs allocating at once; and the test profile pays
    /// `debug_assert!`s the kernel does not.
    #[cfg(test)]
    mod benches {
        use super::*;
        use test::{black_box, Bencher};

        /// Bases `ALLOC_SIZE` apart and then rounded up, so no two of them
        /// overlap and none overlaps `PROBE`.
        fn fill(n: usize) {
            for i in 0..n {
                publish_live_stack(BASE + (i + 1) * 4 * 1024 * 1024);
            }
        }

        /// A block the allocator might hand out, below every base `fill`
        /// uses, so a miss really walks the whole table.
        const PROBE: usize = BASE;

        // ── the GlobalAlloc tripwire, per kernel heap allocation ───────────

        /// The check on a machine that has not created an executor yet: 512
        /// loads of zero. Read the next two rows against this one — if they
        /// are the same figure, the scan is not about live stacks at all.
        #[bench]
        fn the_heap_tripwire_with_no_live_stacks(b: &mut Bencher) {
            let _c = clean();
            b.iter(|| alloc_overlaps_live_stack(black_box(PROBE), black_box(64)));
        }

        /// What a real machine actually asks: two immortal executors and a
        /// couple of transient ones.
        #[bench]
        fn the_heap_tripwire_with_four_live_stacks(b: &mut Bencher) {
            let _c = clean();
            fill(4);
            b.iter(|| alloc_overlaps_live_stack(black_box(PROBE), black_box(64)));
        }

        #[bench]
        fn the_heap_tripwire_with_sixty_four_live_stacks(b: &mut Bencher) {
            let _c = clean();
            fill(64);
            b.iter(|| alloc_overlaps_live_stack(black_box(PROBE), black_box(64)));
        }

        /// Unreachable below 512 live executors, and the noisiest row here:
        /// it swings between 265 and 346 ns across runs of one binary. See the
        /// last paragraph on [`STACK_REG_BASE_HWM`] before reading anything
        /// into a change in it.
        #[bench]
        fn the_heap_tripwire_with_the_table_full(b: &mut Bencher) {
            let _c = clean();
            fill(512);
            b.iter(|| alloc_overlaps_live_stack(black_box(PROBE), black_box(64)));
        }

        /// The hit: an aliasing block, caught on the first slot. This is the
        /// case the tripwire exists for and the only one that ends early.
        #[bench]
        fn the_heap_tripwire_catching_an_alias_in_the_first_slot(b: &mut Bencher) {
            let _c = clean();
            fill(4);
            let probe = BASE + 4 * 1024 * 1024;
            b.iter(|| alloc_overlaps_live_stack(black_box(probe), black_box(64)));
        }

        /// The same hit against the last stack of a full table, which is the
        /// worst case the check can have — and, like the row above, too noisy
        /// to read a change out of (325 to 419 ns, same binary).
        #[bench]
        fn the_heap_tripwire_catching_an_alias_in_the_last_slot(b: &mut Bencher) {
            let _c = clean();
            fill(512);
            let probe = BASE + 512 * 4 * 1024 * 1024;
            b.iter(|| alloc_overlaps_live_stack(black_box(probe), black_box(64)));
        }

        /// A block the size of a page rather than 64 bytes, to show the
        /// length is not what the scan costs.
        #[bench]
        fn the_heap_tripwire_on_a_page_sized_block(b: &mut Bencher) {
            let _c = clean();
            fill(4);
            b.iter(|| alloc_overlaps_live_stack(black_box(PROBE), black_box(4096)));
        }

        // ── the frame_alloc tripwire, per frame range ──────────────────────

        #[bench]
        fn the_frame_tripwire_with_no_live_stacks(b: &mut Bencher) {
            let _c = clean();
            b.iter(|| overlapping_live_stack(black_box(PROBE), black_box(4096)));
        }

        #[bench]
        fn the_frame_tripwire_with_four_live_stacks(b: &mut Bencher) {
            let _c = clean();
            fill(4);
            b.iter(|| overlapping_live_stack(black_box(PROBE), black_box(4096)));
        }

        #[bench]
        fn the_frame_tripwire_with_the_table_full(b: &mut Bencher) {
            let _c = clean();
            fill(512);
            b.iter(|| overlapping_live_stack(black_box(PROBE), black_box(4096)));
        }

        // ── publishing and retracting a stack ──────────────────────────────

        /// What `Executor::new` pays to publish its stack in both registries,
        /// on an empty table: the first free slot is slot 0.
        #[bench]
        fn publish_a_stack_into_empty_registries(b: &mut Bencher) {
            let _c = clean();
            b.iter(|| {
                publish_live_stack(black_box(PROBE));
                retract_live_stack(black_box(PROBE));
            });
        }

        /// The same with four stacks already there, so each insert scans past
        /// them and each remove scans to the matching slot.
        #[bench]
        fn publish_a_stack_into_registries_holding_four(b: &mut Bencher) {
            let _c = clean();
            fill(4);
            b.iter(|| {
                publish_live_stack(black_box(PROBE));
                retract_live_stack(black_box(PROBE));
            });
        }

        /// The overflow path: both tables full, so both inserts scan all 512
        /// slots, find nothing, and bump a counter. Reached only after 512
        /// live stacks, but it is what the scan costs when it fails.
        #[bench]
        fn publish_a_stack_when_both_registries_are_full(b: &mut Bencher) {
            let _c = clean();
            fill(512);
            b.iter(|| publish_live_stack(black_box(PROBE)));
        }

        // ── the counters /proc reads ───────────────────────────────────────

        /// `sched_stats` sums one `polled` counter per CPU, so it is 64 loads
        /// plus two, every time `/proc/perf/kernel` is read.
        #[bench]
        fn read_the_scheduler_counters(b: &mut Bencher) {
            b.iter(sched_stats);
        }

        /// `stack_pool_stats` counts the occupied slots of the retained-stack
        /// pool and then takes a `spin::Mutex` for the overflow list.
        #[bench]
        fn read_the_stack_pool_counters(b: &mut Bencher) {
            b.iter(stack_pool_stats);
        }

        #[bench]
        fn read_the_guard_counts(b: &mut Bencher) {
            b.iter(hard_guard_executor_counts);
        }

        /// The two incompleteness counters, which are what makes a clean
        /// tripwire result mean anything: one relaxed load each.
        #[bench]
        fn read_the_untracked_stack_counts(b: &mut Bencher) {
            b.iter(|| (untracked_alloc_stacks(), untracked_live_stacks()));
        }
    }
}

/// The spine-slot registry, which had no tests at all.
///
/// It is the whole of the `[null-exec]` hunt's second generation: what it
/// publishes is what the debug registers watch on every CPU and what the timer
/// tick sweeps, so every one of its answers is load-bearing in a way a
/// diagnostic's usually is not. A slot it forgets to publish is a corruptor
/// nobody catches; a slot it publishes wrongly is an innocent writer reported
/// as the corruptor, with `note_heap_smash_suspected()` called on its name; an
/// address it hands out that is not on the victim's stack is a `#PF` inside the
/// timer tick, on the one machine that was about to explain the bug.
///
/// Every test here works on real memory of its own, because `spine_verify`
/// **reads** the addresses it is given: a fake address would not test the
/// sweep, it would crash it.
#[cfg(test)]
mod spine_tests {
    use super::*;
    use core::sync::atomic::Ordering;

    /// The table is a module global, so the tests take turns.
    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        super::executor_globals_lock()
    }

    fn wipe() {
        for s in SPINE_ADDR.iter() {
            s.store(0, Ordering::SeqCst);
        }
        for s in SPINE_VAL.iter() {
            s.store(0, Ordering::SeqCst);
        }
        for s in SPINE_EXEC.iter() {
            s.store(0, Ordering::SeqCst);
        }
        for s in SPINE_BASE.iter() {
            s.store(0, Ordering::SeqCst);
        }
        SPINE_SMASHES.store(0, Ordering::SeqCst);
        SPINE_OVERFLOW.store(0, Ordering::SeqCst);
        // `SPINE_HIGH` is deliberately NOT reset: it is monotonic for the life
        // of the process by design (see its own comment), so a test that wants
        // the sweep to reach a slot it wrote by hand moves the mark itself.
    }

    struct Clean(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

    impl Drop for Clean {
        fn drop(&mut self) {
            // Left behind, a registered entry points at a buffer this test is
            // about to free: the next `spine_verify` in the suite would read it.
            wipe();
        }
    }

    fn clean() -> Clean {
        let g = test_lock();
        wipe();
        Clean(g)
    }

    /// `SPINE_GEN` is monotonic for the life of the process (it is a re-sync
    /// counter, not state), so tests read it as a difference.
    fn gen_now() -> u64 {
        spine_gen()
    }

    /// A plausible write-once value: the return into `run_executor`, which is a
    /// kernel `.text` address. Nothing in the registry validates it — `run`
    /// does that before registering — so its only job here is to be distinct
    /// from whatever a smash writes.
    const RETURN_INTO_RUN_EXECUTOR: u64 = 0xffff_ff00_0020_1234;
    /// A value no blob walk may absorb: not the corruptor's and not zero.
    const UNTOUCHED: u64 = 0x5555_5555_5555_5555;

    /// A stand-in for an executor stack: memory this test owns, since
    /// `spine_verify` reads the registered slot. It reads only that word now;
    /// it used to walk up to 4 KiB either side of it, clamped to the stack.
    ///
    /// The declared base may sit *inside* the buffer, so that the stack's
    /// edges the report names are not the buffer's. A `Vec<u64>` is
    /// 8-aligned, which is all a spine slot needs.
    struct Fake {
        mem: alloc::vec::Vec<u64>,
        base_off: usize,
    }

    impl Fake {
        fn new(words: usize, base_off: usize, fill: u64) -> Self {
            let mut mem = alloc::vec::Vec::with_capacity(words);
            mem.resize(words, fill);
            Self { mem, base_off }
        }

        fn start(&self) -> usize {
            self.mem.as_ptr() as usize
        }

        /// The address the registry is told the usable stack begins at.
        fn base(&self) -> usize {
            self.start() + self.base_off * 8
        }

        /// Byte `off` above the declared base.
        fn at(&self, off: usize) -> usize {
            self.base() + off
        }

        fn set(&mut self, addr: usize, val: u64) {
            let i = (addr - self.start()) / 8;
            self.mem[i] = val;
        }
    }

    /// The registered slots, in table order.
    fn watched() -> alloc::vec::Vec<usize> {
        let mut out = [0usize; SPINE_SLOTS];
        let n = spine_snapshot(&mut out);
        out[..n].to_vec()
    }

    #[test]
    #[cfg(target_arch = "x86_64")]
    fn a_tick_can_check_a_peers_immutable_registered_return_slot() {
        let _c = clean();
        let fake = Fake::new(64, 0, UNTOUCHED);
        let slot = fake.at(8 * 8);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 7, fake.base());
        let previous = crate::arch::set_cpu_id_for_test(1);
        assert!(spine_verify().is_some());
        crate::arch::set_cpu_id_for_test(previous);
        assert!(spine_verify().is_none());
    }

    #[test]
    fn retirement_cannot_pass_a_reader_and_an_interrupted_writer_does_not_block_the_irq() {
        let _c = clean();
        let fake = Fake::new(64, 0, UNTOUCHED);
        let slot = fake.at(8 * 8);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 7, fake.base());
        let access = SPINE_ACCESS.lock();
        assert!(spine_verify().is_none());
        let entered = std::sync::Arc::new(std::sync::Barrier::new(2));
        let completed = std::sync::Arc::new(AtomicBool::new(false));
        let peer_entered = entered.clone();
        let peer_completed = completed.clone();
        let retire = std::thread::spawn(move || {
            peer_entered.wait();
            spine_unregister(slot);
            peer_completed.store(true, Ordering::Release);
        });
        entered.wait();
        assert!(!completed.load(Ordering::Acquire));
        assert_eq!(watched(), alloc::vec![slot]);
        drop(access);
        retire.join().unwrap();
        assert!(completed.load(Ordering::Acquire));
        assert!(watched().is_empty());
    }

    #[test]
    fn the_sweep_requires_backing_memory_only_for_the_registered_word() {
        let _c = clean();
        let fake = Fake::new(1, 0, 0);
        spine_register(fake.base(), RETURN_INTO_RUN_EXECUTOR, 7, fake.base());
        let smash = spine_verify().unwrap();
        assert_eq!(smash.found, 0);
        assert_eq!(smash.blob_lo, fake.base());
        assert_eq!(smash.blob_hi, fake.base() + 8);
    }

    #[test]
    fn registry_lock_operations_restore_enabled_and_disabled_interrupt_states() {
        let _c = clean();
        let _restore = crate::InterruptGuard::new(crate::arch::intr_get());
        let fake = Fake::new(1, 0, RETURN_INTO_RUN_EXECUTOR);
        for enabled in [false, true] {
            if enabled {
                crate::arch::intr_on();
            } else {
                crate::arch::intr_off();
            }
            spine_register(fake.base(), RETURN_INTO_RUN_EXECUTOR, 7, fake.base());
            assert_eq!(crate::arch::intr_get(), enabled);
            assert!(spine_verify().is_none());
            assert_eq!(crate::arch::intr_get(), enabled);
            let busy = SPINE_ACCESS.lock();
            assert!(spine_verify().is_none());
            assert_eq!(crate::arch::intr_get(), enabled);
            drop(busy);
            spine_unregister(fake.base());
            assert_eq!(crate::arch::intr_get(), enabled);
        }
    }

    #[test]
    fn a_registered_slot_is_handed_to_the_watchpoints_and_names_its_owner() {
        // The snapshot is what every CPU loads into DR0-DR3, and the owner is
        // what the #DB handler prints as the victim. A registration that
        // publishes neither is an executor the hunt does not cover.
        let _c = clean();
        let fake = Fake::new(64, 0, UNTOUCHED);
        let slot = fake.at(8 * 8);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 7, fake.base());
        assert_eq!(watched(), alloc::vec![slot]);
        assert_eq!(spine_owner_of(slot), Some(7));
    }

    #[test]
    fn an_address_no_executor_registered_names_nobody() {
        // The #DB handler uses this as its noise filter: a hit on a slot that
        // is no longer registered is the pool re-poison, not the corruptor.
        let _c = clean();
        let fake = Fake::new(64, 0, UNTOUCHED);
        let slot = fake.at(8 * 8);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 7, fake.base());
        assert_eq!(spine_owner_of(slot + 8), None);
        assert_eq!(spine_owner_of(fake.base()), None);
    }

    #[test]
    fn the_two_values_the_table_keeps_for_itself_never_name_an_owner() {
        // `0` is an empty entry and `usize::MAX` an entry being reserved.
        // Matching on either handed back the executor id the entry held last
        // -- stale, or not yet published -- and the caller would then read the
        // address as a live victim and dereference it.
        let _c = clean();
        let fake = Fake::new(64, 0, UNTOUCHED);
        let slot = fake.at(8 * 8);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 9, fake.base());
        spine_unregister(slot);
        // The entry is empty now, and still remembers executor 9.
        assert_eq!(SPINE_EXEC[0].load(Ordering::SeqCst), 9);
        assert_eq!(spine_owner_of(0), None);
        // And the reservation window, which only `spine_register` can be
        // inside: written by hand because a test cannot stand in it.
        SPINE_ADDR[0].store(usize::MAX, Ordering::SeqCst);
        assert_eq!(spine_owner_of(usize::MAX), None);
    }

    #[test]
    fn the_sweep_stops_at_the_highest_slot_ever_used() {
        // `spine_verify` runs from the timer tick on every CPU, so its length
        // is paid 250 times a second per core. The registry is 128 slots
        // because a 20-thread machine needs them; a two-CPU machine must not
        // pay for the 126 it never fills.
        let _c = clean();
        // The mark is monotonic for the life of the test process, so what this
        // pins is the step: one registration into slot 0 does not widen the
        // swept region past slot 0. A sweep whose length were `SPINE_SLOTS`
        // would stay 128 whatever is registered.
        let before = spine_high();
        let mut fake = Fake::new(64, 0, UNTOUCHED);
        let slot = fake.at(8 * 8);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 1, fake.base());
        assert_eq!(spine_high(), before.max(1));
        // And the slot is really swept, i.e. the shortened region still
        // reaches it: a mark one slot short would hide a smash on it.
        fake.set(slot, 0);
        assert!(
            spine_verify().is_some(),
            "a smash inside the swept region must still be found"
        );
    }

    #[test]
    fn an_entry_above_the_mark_is_not_swept_at_all() {
        // The counterpart of the test above, and the one that actually pins
        // the bound: an entry written past the high-water mark looks exactly
        // like a registered slot whose word has been overwritten, so a sweep
        // that still ran to `SPINE_SLOTS` would report it. The memory is the
        // test's own, so a mutation that ignores the mark fails here instead
        // of faulting.
        let _c = clean();
        // The mark is monotonic for the life of the process and the suite
        // includes a test that fills the table, so it is set by hand here --
        // which is also the configuration this is about: a machine with one
        // live executor and 127 slots it will never use.
        let was = spine_high();
        SPINE_HIGH.store(1, Ordering::SeqCst);
        let above = 5;
        let fake = Fake::new(64, 0, UNTOUCHED);
        let slot = fake.at(8 * 8);
        SPINE_BASE[above].store(fake.base(), Ordering::SeqCst);
        SPINE_EXEC[above].store(42, Ordering::SeqCst);
        SPINE_VAL[above].store(RETURN_INTO_RUN_EXECUTOR, Ordering::SeqCst);
        SPINE_ADDR[above].store(slot, Ordering::SeqCst);
        // `UNTOUCHED` is not the registered return address, so this entry IS
        // a mismatch; only the mark keeps the sweep away from it.
        let seen = spine_verify().map(|s| s.exec_id);
        SPINE_HIGH.fetch_max(was, Ordering::SeqCst);
        assert_eq!(
            seen, None,
            "slot {above} is above the mark and must not be read"
        );
    }

    #[test]
    fn the_mark_never_falls_back_when_a_slot_is_given_back() {
        // It is a high-water mark on purpose: recomputing it on unregister
        // would mean another pass over the table under the very lock the mark
        // exists to spend less time holding.
        let _c = clean();
        let fake = Fake::new(64, 0, UNTOUCHED);
        let slot = fake.at(8 * 8);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 1, fake.base());
        let with_one = spine_high();
        spine_unregister(slot);
        assert_eq!(spine_high(), with_one);
    }

    #[test]
    fn every_registration_and_every_removal_moves_the_generation() {
        // Each CPU reprograms its debug registers only when this number moves.
        // A registration that does not move it is watched by whichever CPUs
        // happen to reprogram for some other reason, and by no others.
        let _c = clean();
        let fake = Fake::new(64, 0, UNTOUCHED);
        let slot = fake.at(8 * 8);
        let before = gen_now();
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 1, fake.base());
        let after_register = gen_now();
        assert!(
            after_register > before,
            "registering must move the generation: {} -> {}",
            before,
            after_register
        );
        spine_unregister(slot);
        assert!(
            gen_now() > after_register,
            "removing must move it too, or a CPU keeps watching a retired slot"
        );
    }

    #[test]
    fn a_slot_given_back_stops_being_watched() {
        // `run` unregisters before returning, because past that return its
        // caller's own calls legitimately re-push over the slot.
        let _c = clean();
        let fake = Fake::new(64, 0, UNTOUCHED);
        let slot = fake.at(8 * 8);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 3, fake.base());
        spine_unregister(slot);
        assert!(watched().is_empty());
        assert_eq!(spine_owner_of(slot), None);
    }

    #[test]
    fn an_entry_being_reserved_is_not_watched_and_not_swept() {
        // The window between claiming a slot and publishing its address holds
        // `usize::MAX`, which is neither an address to arm a register on nor
        // one the sweep may read -- reading it is a non-canonical fault in the
        // timer tick, which kills the machine that was about to name the bug.
        // A mutation that drops the sentinel check in `spine_verify` reads
        // `usize::MAX` as a `*const u64`: a misaligned dereference, which is a
        // non-unwinding panic and aborts the whole test process rather than
        // printing a FAILED line -- but it does name this test in the
        // backtrace, and the snapshot half below falls the ordinary way.
        let _c = clean();
        SPINE_ADDR[0].store(usize::MAX, Ordering::SeqCst);
        SPINE_BASE[0].store(0, Ordering::SeqCst);
        // By hand too, because the sweep stops at the high-water mark and only
        // `spine_register` moves it: without this the sweep would never reach
        // slot 0 and the assertion below would hold for the wrong reason.
        SPINE_HIGH.fetch_max(1, Ordering::SeqCst);
        assert!(watched().is_empty());
        assert!(spine_verify().is_none());
    }

    #[test]
    fn a_slot_that_still_holds_its_return_address_is_not_a_smash() {
        // The sweep runs on every tick on every CPU; a false positive here is
        // a console storm and a `note_heap_smash_suspected()` on an innocent.
        let _c = clean();
        let mut fake = Fake::new(64, 0, UNTOUCHED);
        let slot = fake.at(8 * 8);
        fake.set(slot, RETURN_INTO_RUN_EXECUTOR);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 4, fake.base());
        assert!(spine_verify().is_none());
    }

    #[test]
    fn an_overwritten_slot_is_reported_with_the_facts_the_printer_needs() {
        // The report is written straight to the serial port by a caller in IRQ
        // context, so these fields are the entire post-mortem.
        let _c = clean();
        let mut fake = Fake::new(64, 0, UNTOUCHED);
        let slot = fake.at(8 * 8);
        fake.set(slot, RETURN_INTO_RUN_EXECUTOR);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 12, fake.base());
        fake.set(slot, 0);
        let smash = spine_verify().expect("an overwritten spine slot is a smash");
        assert_eq!(smash.ordinal, 0);
        assert_eq!(smash.exec_id, 12);
        assert_eq!(smash.slot, slot);
        assert_eq!(smash.expected, RETURN_INTO_RUN_EXECUTOR);
        assert_eq!(smash.found, 0);
        assert_eq!(smash.stack_base, fake.base());
        // The usable region is 2 MiB, and the top is where the slot is
        // measured from: a report that names the wrong top makes every offset
        // in it wrong.
        assert_eq!(smash.stack_top, fake.base() + 0x20_0000);
    }

    #[test]
    fn the_same_unrepaired_slot_is_reported_once_and_not_at_tick_rate() {
        // Nothing repairs the slot, and the sweep runs 250 times a second on
        // every CPU. Reporting it every time buries the first report -- the
        // only one with the rest of the machine still intact -- under
        // thousands of copies, on a serial console at 115200 baud.
        let _c = clean();
        let mut fake = Fake::new(64, 0, UNTOUCHED);
        let slot = fake.at(8 * 8);
        fake.set(slot, RETURN_INTO_RUN_EXECUTOR);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 5, fake.base());
        fake.set(slot, 0);
        assert!(spine_verify().is_some());
        assert!(spine_verify().is_none());
        assert!(spine_verify().is_none());
    }

    #[test]
    fn a_later_write_to_a_healed_slot_is_reported_again() {
        // The cure for the tick storm must not be "stop watching this slot":
        // the corruptor writes more than once, and each write is a fresh
        // chance to catch it with a different rip.
        let _c = clean();
        let mut fake = Fake::new(64, 0, UNTOUCHED);
        let slot = fake.at(8 * 8);
        fake.set(slot, RETURN_INTO_RUN_EXECUTOR);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 5, fake.base());
        fake.set(slot, 0);
        assert!(spine_verify().is_some());
        assert!(spine_verify().is_none());
        fake.set(slot, 0x0a0a_0a0a);
        let second = spine_verify().expect("a second write to the slot is a second smash");
        assert_eq!(second.found, 0x0a0a_0a0a);
        assert_eq!(
            second.expected, 0,
            "the healed expectation is what it found last"
        );
        assert!(spine_owner_of(slot).is_some(), "and it is still watched");
    }

    #[test]
    fn each_smash_is_numbered_so_a_second_victim_is_not_read_as_the_first() {
        let _c = clean();
        let mut one = Fake::new(64, 0, UNTOUCHED);
        let mut two = Fake::new(64, 0, UNTOUCHED);
        let slot_one = one.at(8 * 8);
        let slot_two = two.at(8 * 8);
        one.set(slot_one, RETURN_INTO_RUN_EXECUTOR);
        two.set(slot_two, RETURN_INTO_RUN_EXECUTOR);
        spine_register(slot_one, RETURN_INTO_RUN_EXECUTOR, 1, one.base());
        spine_register(slot_two, RETURN_INTO_RUN_EXECUTOR, 2, two.base());
        one.set(slot_one, 0);
        two.set(slot_two, 0);
        let first = spine_verify().expect("first");
        let second = spine_verify().expect("second");
        assert_eq!(first.ordinal, 0);
        assert_eq!(second.ordinal, 1);
        assert_ne!(first.slot, second.slot);
    }

    #[test]
    fn the_report_only_inspects_the_registered_word_despite_a_surrounding_blob() {
        let _c = clean();
        let mut fake = Fake::new(64, 0, UNTOUCHED);
        let slot = fake.at(8 * 8);
        fake.set(slot, RETURN_INTO_RUN_EXECUTOR);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 6, fake.base());
        for w in 5..=12 {
            fake.set(fake.at(w * 8), 0);
        }
        let smash = spine_verify().expect("smash");
        assert_eq!(smash.blob_lo, slot);
        assert_eq!(smash.blob_hi, slot + 8);
    }

    #[test]
    fn surrounding_zero_and_foreign_words_are_not_part_of_the_registered_snapshot() {
        let _c = clean();
        let mut fake = Fake::new(64, 0, UNTOUCHED);
        let slot = fake.at(8 * 8);
        fake.set(slot, RETURN_INTO_RUN_EXECUTOR);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 6, fake.base());
        let foreign = 0x0000_0000_1a1a_1a1a;
        fake.set(fake.at(6 * 8), foreign);
        fake.set(fake.at(7 * 8), 0);
        fake.set(slot, foreign);
        fake.set(fake.at(9 * 8), 0);
        fake.set(fake.at(10 * 8), foreign);
        let smash = spine_verify().expect("smash");
        assert_eq!(smash.found, foreign);
        assert_eq!(smash.blob_lo, slot);
        assert_eq!(smash.blob_hi, slot + 8);
    }

    #[test]
    fn the_sweep_does_not_walk_a_zero_filled_stack() {
        let _c = clean();
        // Surrounding zero-filled words must not expand the inspected range.
        let mut fake = Fake::new(0x800, 0, 0);
        let slot = fake.at(0x2000);
        fake.set(slot, RETURN_INTO_RUN_EXECUTOR);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 8, fake.base());
        fake.set(slot, 0);
        fake.set(slot - 0x1010, UNTOUCHED);
        fake.set(slot + 0x1010, UNTOUCHED);
        let smash = spine_verify().expect("smash");
        assert_eq!(smash.blob_lo, slot);
        assert_eq!(smash.blob_hi, slot + 8);
    }

    // The two tests below were "the sweep stops at the bottom / top of the
    // victim stack". There is no sweep any more (see
    // `the_report_only_inspects_the_registered_word_despite_a_surrounding_blob`),
    // so `blob_lo == slot` and `blob_hi == slot + 8` held whatever a clamp
    // did, and the names promised a check nothing made. What the report
    // still says about the edges is which stack the slot is on, and that is
    // what they check now.

    #[test]
    fn the_report_names_the_bottom_of_the_victim_stack() {
        let _c = clean();
        // The declared base sits 0x2000 into the buffer, so the buffer's own
        // start is not an answer that passes.
        let mut fake = Fake::new(0x800, 0x400, 0);
        let slot = fake.at(0x100);
        fake.set(slot, RETURN_INTO_RUN_EXECUTOR);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 8, fake.base());
        fake.set(slot, 0);
        let smash = spine_verify().expect("smash");
        assert_eq!(smash.stack_base, fake.base());
        assert_eq!(smash.stack_top, fake.base() + STACK_SIZE);
        assert!(smash.stack_base <= smash.blob_lo && smash.blob_hi <= smash.stack_top);
    }

    #[test]
    fn the_report_names_the_top_of_the_victim_stack() {
        // The spine slot lives 0x508 bytes below the top on every real
        // victim, so the top is the edge a reader of the report compares it
        // with.
        let _c = clean();
        let mut fake = Fake::new(0x20_0000 / 8 + 0x400, 0, 0);
        let top = fake.at(0x20_0000);
        let slot = top - 0x508;
        fake.set(slot, RETURN_INTO_RUN_EXECUTOR);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 8, fake.base());
        fake.set(slot, 0);
        let smash = spine_verify().expect("smash");
        assert_eq!(smash.stack_top, top);
        assert_eq!(smash.stack_top - smash.slot, 0x508);
        assert_eq!((smash.blob_lo, smash.blob_hi), (slot, slot + 8));
    }

    #[test]
    fn retiring_a_stack_clears_every_slot_on_it_and_none_on_its_neighbour() {
        // An abandoned executor's `run` never returns, so `Drop` clears its
        // slots by stack. Leaving one behind leaves the pool's re-poison
        // writing through a watched address; clearing one too many stops
        // watching a live executor. Neither reads memory, so these addresses
        // are invented.
        let _c = clean();
        let victim = 0x1000_0000;
        let neighbour = victim + 0x20_0000;
        let elsewhere = 0x4000_0000;
        // The very first and very last words of the usable region: both belong
        // to the victim.
        spine_register(victim, RETURN_INTO_RUN_EXECUTOR, 1, victim);
        spine_register(victim + 0x20_0000 - 8, RETURN_INTO_RUN_EXECUTOR, 2, victim);
        // The neighbour's own first word, one byte past the victim's end.
        spine_register(neighbour, RETURN_INTO_RUN_EXECUTOR, 3, neighbour);
        spine_register(elsewhere, RETURN_INTO_RUN_EXECUTOR, 4, elsewhere);
        let before = gen_now();
        spine_unregister_by_stack(victim);
        assert!(
            gen_now() > before,
            "and it moves the generation, or a CPU keeps DR0 on a retired stack"
        );
        assert_eq!(spine_owner_of(victim), None);
        assert_eq!(spine_owner_of(victim + 0x20_0000 - 8), None);
        assert_eq!(spine_owner_of(neighbour), Some(3));
        assert_eq!(spine_owner_of(elsewhere), Some(4));
    }

    /// The registry has to be big enough for the machines this kernel runs
    /// on. It was a flat 16, and a 20-thread desktop overflowed it with its
    /// strong executors alone -- four `goes UNWATCHED` lines 4.47 s into a
    /// real boot, with the hunt then reporting a clean sweep. One slot per CPU
    /// is the floor; the constant leaves a second for that CPU's parked weaks.
    #[test]
    fn every_cpu_the_kernel_supports_has_a_slot_to_be_watched_in() {
        assert!(
            SPINE_SLOTS >= lock::MAX_CORE_NUM,
            "{} slots cannot watch {} CPUs",
            SPINE_SLOTS,
            lock::MAX_CORE_NUM
        );
        // And the 20 of the machine this came from, with room for weaks.
        let _c = clean();
        let base = 0x1000_0000;
        for id in 1..=20 {
            spine_register(
                base + id * 0x20_0000,
                RETURN_INTO_RUN_EXECUTOR,
                id,
                base + id * 0x20_0000,
            );
        }
        assert_eq!(
            unwatched_spine_slots(),
            0,
            "executor id=17..20 are the ones the real boot dropped"
        );
        assert_eq!(spine_owner_of(base + 20 * 0x20_0000), Some(20));
    }

    #[test]
    fn a_full_registry_says_so_instead_of_dropping_the_slot_in_silence() {
        // Unwatched and uncounted, the hunt reports a clean sweep on a
        // machine where the victim was never watched at all. `weak_executors`
        // has no cap, so the table CAN still fill however it is sized -- what
        // must never happen is filling in silence.
        let _c = clean();
        let base = 0x1000_0000;
        for i in 0..SPINE_SLOTS {
            spine_register(
                base + i * 0x20_0000,
                RETURN_INTO_RUN_EXECUTOR,
                i,
                base + i * 0x20_0000,
            );
        }
        assert_eq!(unwatched_spine_slots(), 0);
        let unlucky = base + SPINE_SLOTS * 0x20_0000;
        spine_register(unlucky, RETURN_INTO_RUN_EXECUTOR, 99, unlucky);
        assert_eq!(unwatched_spine_slots(), 1);
        assert_eq!(spine_owner_of(unlucky), None);
        // And it evicted nobody: dropping the newcomer is the whole point.
        assert_eq!(watched().len(), SPINE_SLOTS);
        assert_eq!(spine_owner_of(base), Some(0));
    }

    #[test]
    fn a_slot_given_back_is_handed_to_the_next_executor() {
        // Registrations outlive no executor, so the table must not fill up
        // permanently over a boot's worth of spawn and exit.
        let _c = clean();
        let base = 0x1000_0000;
        for i in 0..SPINE_SLOTS {
            spine_register(
                base + i * 0x20_0000,
                RETURN_INTO_RUN_EXECUTOR,
                i,
                base + i * 0x20_0000,
            );
        }
        spine_unregister(base + 3 * 0x20_0000);
        let newcomer = base + (SPINE_SLOTS + 8) * 0x20_0000;
        spine_register(newcomer, RETURN_INTO_RUN_EXECUTOR, 77, newcomer);
        assert_eq!(spine_owner_of(newcomer), Some(77));
        assert_eq!(unwatched_spine_slots(), 0);
    }

    #[test]
    fn the_snapshot_reports_no_more_slots_than_it_was_given_room_for() {
        // The caller arms four debug registers from a four-element array and
        // trusts the count; writing past it, or leaving a stale address in the
        // tail, arms a register on whatever was there before.
        let _c = clean();
        let base = 0x1000_0000;
        for i in 0..3 {
            spine_register(
                base + i * 0x20_0000,
                RETURN_INTO_RUN_EXECUTOR,
                i,
                base + i * 0x20_0000,
            );
        }
        let mut two = [0usize; 2];
        assert_eq!(spine_snapshot(&mut two), 2);
        assert_eq!(two, [base, base + 0x20_0000]);
        let mut roomy = [0xaaaa_aaaausize; 5];
        assert_eq!(spine_snapshot(&mut roomy), 3);
        assert_eq!(roomy[3], 0, "the tail must be cleared, not left stale");
        assert_eq!(roomy[4], 0);
    }

    /// **A sample copies the registered word while retirement and reuse are
    /// excluded, and names its owner.**
    ///
    /// The `#DB` handler asks for this with the faulting address in hand: the
    /// registry guard is what keeps the stack behind that address alive until
    /// the read lands, which is the whole reason the copy happens here and not
    /// in the handler.
    #[test]
    fn a_sample_copies_the_registered_word_and_names_its_owner() {
        let _c = clean();
        let mut fake = Fake::new(16, 0, UNTOUCHED);
        let slot = fake.at(4 * 8);
        fake.set(slot, RETURN_INTO_RUN_EXECUTOR);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 42, fake.base());
        assert_eq!(
            spine_sample(slot),
            Some((42, RETURN_INTO_RUN_EXECUTOR)),
            "the sample is the live word, not the value registration recorded"
        );
        fake.set(slot, 0);
        assert_eq!(
            spine_sample(slot),
            Some((42, 0)),
            "and it is re-read on every ask: a snapshot taken at registration \
             would hide the very smash this exists to catch"
        );
    }

    /// **The expected value is the registered one, and only for a slot.**
    ///
    /// The `#DB` handler drops a hit whose slot still holds this value: a
    /// guest whose debug registers are not its own matched addresses it
    /// never armed, and four such hits of intact slots stopped every timer
    /// callback before the guest kernel panicked.
    #[test]
    fn the_expected_value_is_the_registered_one() {
        let _c = clean();
        let mut fake = Fake::new(16, 0, UNTOUCHED);
        let slot = fake.at(4 * 8);
        fake.set(slot, RETURN_INTO_RUN_EXECUTOR);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 5, fake.base());
        assert_eq!(spine_expected(slot), Some(RETURN_INTO_RUN_EXECUTOR));
        fake.set(slot, 0);
        assert_eq!(
            spine_expected(slot),
            Some(RETURN_INTO_RUN_EXECUTOR),
            "a smash changes the word, not what it should be"
        );
        assert_eq!(spine_expected(slot + 8), None);
        assert_eq!(spine_expected(0), None);
        assert_eq!(spine_expected(usize::MAX), None);
        spine_unregister(slot);
        assert_eq!(
            spine_expected(slot),
            None,
            "an unregistered slot expects nothing"
        );
    }

    /// **An address nobody registered is sampled as nothing.**
    ///
    /// The two values the table uses for itself -- `0` for an empty entry and
    /// `usize::MAX` for one being reserved -- can never be a slot address, and
    /// matching on either would hand back whatever executor id the entry held
    /// last for an address nobody is watching.
    #[test]
    fn an_unregistered_address_is_sampled_as_nothing() {
        let _c = clean();
        let fake = Fake::new(16, 0, UNTOUCHED);
        let slot = fake.at(4 * 8);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 7, fake.base());
        assert_eq!(spine_sample(slot + 8), None, "a neighbour is not the slot");
        assert_eq!(spine_sample(0), None);
        assert_eq!(spine_sample(usize::MAX), None);
    }

    /// **A busy registry is skipped, not waited on.**
    ///
    /// This is called from the `#DB` handler and the timer tick. Waiting on
    /// `SPINE_ACCESS` there means spinning in an interrupt handler on a lock
    /// whose holder is `Executor::new` with interrupts off -- the holder can
    /// never finish, because finishing needs the CPU the handler is standing
    /// on.
    #[test]
    fn a_busy_registry_is_skipped_rather_than_waited_on() {
        let _c = clean();
        let mut fake = Fake::new(16, 0, UNTOUCHED);
        let slot = fake.at(4 * 8);
        fake.set(slot, RETURN_INTO_RUN_EXECUTOR);
        spine_register(slot, RETURN_INTO_RUN_EXECUTOR, 3, fake.base());
        let held = SPINE_ACCESS.lock();
        assert_eq!(
            spine_sample(slot),
            None,
            "con el registro tomado la respuesta es \"no se\", nunca una espera"
        );
        drop(held);
        assert_eq!(spine_sample(slot), Some((3, RETURN_INTO_RUN_EXECUTOR)));
    }
}
