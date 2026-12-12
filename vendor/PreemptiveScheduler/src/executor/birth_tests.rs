//! What `Executor::new` builds, and what happens to its stack when the
//! executor is built, reused and retired.
//!
//! This module could not exist until now. `init_stack_and_context` reads CR3,
//! a privileged instruction that in a user-mode test process is a #GP --
//! SIGSEGV before the test reports anything -- so every test of this file's
//! machinery had to go through the `metadata_only_executor` literal and could
//! never watch the real constructor do its work. `arch::pg_base_register` now
//! has a host stand-in beside the `cli`/`sti` and `hal_cpu_idle` ones, which
//! makes `Executor::new` callable here.
//!
//! What that constructor does is not bookkeeping. It carves a 2.6 MiB block,
//! installs (or fails to install) a guard page at each end, poisons the usable
//! 2 MiB so a `ret` into a never-used slot is a distinctive bad-RIP fault
//! instead of `rip = 0`, publishes the block in two live-stack registries so
//! neither the frame allocator nor the `GlobalAlloc` hook can hand out memory
//! that aliases it, and writes the saved frame `switch.S` will resume. Every
//! one of those steps has a crash class behind it, named in the comments of
//! `Executor::new` and of `Drop for Executor`.

use super::*;
use alloc::sync::Arc;
use core::sync::atomic::Ordering;

/// An empty run queue for an executor that is never going to poll it.
fn collection() -> Arc<crate::task_collection::TaskCollection> {
    crate::task_collection::TaskCollection::new(0)
}

/// Every global this file reads, emptied, and put back on the way out.
///
/// The stack pool, the overflow retention list, the retired-stack table, the
/// guard hooks and the quarantine hooks are all module statics, and
/// `Executor::new` touches the lot in one call. The lock is
/// [`super::executor_globals_lock`], shared with the three other modules that
/// empty any of them.
struct Fresh {
    _guard: std::sync::MutexGuard<'static, ()>,
    saved_ready: u64,
}

impl Drop for Fresh {
    fn drop(&mut self) {
        crate::runtime::set_executor_ready_mask_for_test(self.saved_ready);
        wipe();
    }
}

fn wipe() {
    *RETIRED_STACKS.lock() = [RetiredStack::EMPTY; RETIRED_STACKS_CAP];
    RETIRED_OCCUPIED.store(0, Ordering::SeqCst);
    CPUS_IN_USER.store(0, Ordering::SeqCst);
    for slot in STACK_POOL.iter() {
        slot.store(0, Ordering::SeqCst);
    }
    STACK_OVERFLOW.lock().clear();
    *STACK_GUARD_INSTALL.lock() = None;
    *STACK_GUARD_REMOVE.lock() = None;
    *STACK_QUAR_PROTECT.lock() = None;
    *STACK_QUAR_UNPROTECT.lock() = None;
}

/// `ready` is the set of CPUs a retirement waits for. `0` means "nobody else
/// is online", which is what makes a `Drop` reclaim its block immediately
/// instead of parking it in the retired-stack table.
fn fresh(ready: u64) -> Fresh {
    let guard = super::executor_globals_lock();
    let saved_ready = crate::runtime::set_executor_ready_mask_for_test(ready);
    wipe();
    Fresh {
        _guard: guard,
        saved_ready,
    }
}

/// A guard-install hook that always succeeds, and the count of its calls.
mod hooks {
    use core::sync::atomic::{AtomicUsize, Ordering};

    pub static INSTALLED: AtomicUsize = AtomicUsize::new(0);
    pub static REMOVED: AtomicUsize = AtomicUsize::new(0);

    pub fn install_ok(_base: usize, _size: usize) -> bool {
        INSTALLED.fetch_add(1, Ordering::SeqCst);
        true
    }

    pub fn install_refused(_base: usize, _size: usize) -> bool {
        INSTALLED.fetch_add(1, Ordering::SeqCst);
        false
    }

    /// Takes the bottom band and refuses the top one.
    pub fn install_bottom_only(_base: usize, size: usize) -> bool {
        INSTALLED.fetch_add(1, Ordering::SeqCst);
        size == super::GUARD_SIZE
    }

    pub fn remove(_base: usize, _size: usize) {
        REMOVED.fetch_add(1, Ordering::SeqCst);
    }

    pub fn reset() {
        INSTALLED.store(0, Ordering::SeqCst);
        REMOVED.store(0, Ordering::SeqCst);
    }
}

/// **The geometry, the poison and the saved frame, from the real constructor.**
///
/// `[bottom guard][usable STACK_SIZE][top guard]`, the block page-aligned
/// because the guard installs are page-table operations, and the saved frame
/// written at the very top of the usable region: `switch.S` pops it from
/// there, so `sp` landing anywhere else is a resume onto someone else's
/// memory. `pc` is `executor_entry` -- the assembly stub, not `run` -- because
/// the stub is what consumes the argument slot below it.
#[test]
fn a_fresh_executor_is_a_guarded_poisoned_block_with_a_frame_on_top() {
    let _f = fresh(0);
    let executor = Executor::new(collection());

    let alloc_base = executor.stack_base - GUARD_SIZE;
    assert_eq!(alloc_base % PAGE_SIZE, 0, "el bloque no esta alineado");
    assert_eq!(executor.stack_base, alloc_base + GUARD_SIZE);

    let sp = executor.context.get_sp();
    assert!(
        sp > executor.stack_base && sp <= executor.stack_base + STACK_SIZE,
        "el marco guardado no cae dentro de la region usable: {:#x}",
        sp
    );
    assert_eq!(sp % 8, 0);
    assert_eq!(
        executor.context.get_pc(),
        executor_entry as *const () as usize
    );
    assert_eq!(executor.context.get_pgbr(), crate::arch::HOST_PG_BASE);
    assert!(executor.stack_contains(executor.stack_base));
    assert!(executor.stack_contains(executor.stack_base + STACK_SIZE - 1));
    assert!(!executor.stack_contains(alloc_base));

    // The poison, read where nothing has been written over it: the bottom of
    // the usable region. The saved frame lives at the far end.
    unsafe {
        let p = executor.stack_base as *const u64;
        for i in 0..8 {
            assert_eq!(
                core::ptr::read_volatile(p.add(i)),
                STACK_POISON,
                "la pila no se envenenó en la palabra {}",
                i
            );
        }
    }
}

/// **Both live-stack registries get the block, and from the first instant.**
///
/// They hold the same set and answer different callers: the frame allocator
/// asks `overlapping_live_stack`, the `GlobalAlloc` hook asks
/// `alloc_overlaps_live_stack`, and coroutine stacks are allocated through the
/// second one. A block missing from either is a block the corresponding
/// allocator will happily hand out again -- the `[double-alloc]` that let a
/// `Vec` land on a live coroutine stack and zero its saved return slots.
#[test]
fn a_live_stack_is_published_in_both_registries_and_retracted_at_drop() {
    let _f = fresh(0);
    let executor = Executor::new(collection());
    let alloc_base = executor.stack_base - GUARD_SIZE;

    assert_eq!(
        overlapping_live_stack(executor.stack_base + STACK_SIZE / 2, 8),
        Some(alloc_base),
        "el asignador de marcos no ve la pila viva"
    );
    assert_eq!(
        alloc_overlaps_live_stack(alloc_base, 8),
        Some(alloc_base),
        "el gancho de GlobalAlloc no ve el bloque vivo"
    );
    // And nothing outside the block is claimed by it.
    assert_eq!(
        overlapping_live_stack(alloc_base - PAGE_SIZE, PAGE_SIZE),
        None
    );

    drop(executor);
    assert_eq!(
        overlapping_live_stack(alloc_base + GUARD_SIZE, 8),
        None,
        "la pila retirada sigue anotada como viva"
    );
    assert_eq!(alloc_overlaps_live_stack(alloc_base, 8), None);
}

/// **No guard hooks is the soft path: a canary instead of an unmapped page.**
///
/// Bare metal registers the hooks right after boot, but the executors created
/// before that -- and any block whose guard install a huge PTE refuses -- have
/// to fall back to something. The fallback is a known pattern written over the
/// bottom guard, which `canary_intact` reads afterwards: with a hard guard an
/// overflow faults before it reaches the heap, without one the canary is the
/// only evidence it happened.
#[test]
fn with_no_hooks_the_guard_is_a_canary_and_canary_intact_can_read_it() {
    let _f = fresh(0);
    let (hard_before, soft_before) = hard_guard_executor_counts();
    let executor = Executor::new(collection());

    assert!(!executor.hard_guard_bottom && !executor.hard_guard_top);
    assert_eq!(
        hard_guard_executor_counts(),
        (hard_before, soft_before + 1),
        "el ejecutor blando no se conto como blando"
    );
    assert!(executor.canary_intact());

    // And an overflow past the edge of the usable region is what it reports:
    // the first words an overflow smashes are the high end of the guard.
    unsafe {
        let high = (executor.stack_base - 8) as *mut u64;
        core::ptr::write_volatile(high, 0);
    }
    assert!(
        !executor.canary_intact(),
        "el canario no vio una escritura por debajo del borde"
    );
}

/// **With the hooks registered the guards are hard, and there is no canary.**
///
/// Two installs, not one: the hook API takes a single range per call and
/// `stack_guard` stores each base independently, so the bottom and the top go
/// in separately. A single install would leave one end of every stack open.
#[test]
fn with_hooks_registered_both_ends_are_installed_separately() {
    let _f = fresh(0);
    hooks::reset();
    unsafe { set_stack_guard_hooks(hooks::install_ok, hooks::remove) };
    assert!(stack_guard_hooks_registered());

    let (hard_before, soft_before) = hard_guard_executor_counts();
    let executor = Executor::new(collection());

    assert!(executor.hard_guard_bottom && executor.hard_guard_top);
    assert_eq!(
        hooks::INSTALLED.load(Ordering::SeqCst),
        2,
        "los dos extremos no se instalaron por separado"
    );
    assert_eq!(hard_guard_executor_counts(), (hard_before + 1, soft_before));
    assert!(
        executor.canary_intact(),
        "con guarda dura el canario contesta intacto sin leer nada"
    );
}

/// **An install the hooks refuse falls back to the canary, end by end.**
///
/// A huge-page leaf cannot be split into a guard, and the honest answer is a
/// soft guard and a count, not a stack with a guard it does not have.
#[test]
fn an_install_the_hooks_refuse_falls_back_to_the_canary() {
    let _f = fresh(0);
    hooks::reset();
    unsafe { set_stack_guard_hooks(hooks::install_refused, hooks::remove) };

    let (_, soft_before) = hard_guard_executor_counts();
    let executor = Executor::new(collection());

    assert!(!executor.hard_guard_bottom && !executor.hard_guard_top);
    assert_eq!(hooks::INSTALLED.load(Ordering::SeqCst), 2);
    assert_eq!(hard_guard_executor_counts().1, soft_before + 1);
    assert!(executor.canary_intact(), "el canario no se escribio");
}

/// **A retired hard-guarded block goes to the pool and comes back out of it.**
///
/// It must never go back to `Global`: that arena also backs userspace frames,
/// and a retirement one grace period early would let a stale kernel write
/// corrupt whatever page reused the block -- a fault the live-stack registry
/// cannot catch, because the block left the registry at `Drop`. So the block
/// stays in coroutine-stack land, with its guards still installed, and the
/// next `Executor::new` re-uses it: same `alloc_base`, and **no further
/// install**, which is the half of the contract that says the pooled block
/// still has the guards it was given.
#[test]
fn a_retired_hard_guarded_block_is_pooled_and_handed_back_without_reinstalling() {
    let _f = fresh(0);
    hooks::reset();
    unsafe { set_stack_guard_hooks(hooks::install_ok, hooks::remove) };

    let first = Executor::new(collection());
    let alloc_base = first.stack_base - GUARD_SIZE;
    assert_eq!(stack_pool_stats(), (0, 0));
    drop(first);
    assert_eq!(
        stack_pool_stats(),
        (1, 0),
        "el bloque retirado no quedo en la reserva"
    );

    let installs = hooks::INSTALLED.load(Ordering::SeqCst);
    let second = Executor::new(collection());
    assert_eq!(
        second.stack_base - GUARD_SIZE,
        alloc_base,
        "no se reutilizo el bloque de la reserva"
    );
    assert!(second.hard_guard_bottom && second.hard_guard_top);
    assert_eq!(
        hooks::INSTALLED.load(Ordering::SeqCst),
        installs,
        "se volvio a instalar la guarda de un bloque que ya la tenia"
    );
    assert_eq!(stack_pool_stats(), (0, 0), "la reserva no se vacio");
}

/// **With the pool full, the block goes to the overflow list, not to `Global`.**
///
/// Same reason as above: the pool is a fixed array and churn is unbounded, so
/// there has to be somewhere else for a freed block to go that is not the
/// shared arena.
#[test]
fn a_retired_block_with_the_pool_full_is_retained_in_the_overflow_list() {
    let _f = fresh(0);
    hooks::reset();
    unsafe { set_stack_guard_hooks(hooks::install_ok, hooks::remove) };
    // The block is carved first, with the pool empty: filling it beforehand
    // would hand `Executor::new` one of the fake addresses below and the
    // poison loop would write to it.
    let executor = Executor::new(collection());
    let alloc_base = executor.stack_base - GUARD_SIZE;
    // And now every slot is taken, by addresses nothing will hand out.
    for (i, slot) in STACK_POOL.iter().enumerate() {
        slot.store((i + 1) * PAGE_SIZE, Ordering::SeqCst);
    }
    drop(executor);

    let (pool, overflow) = stack_pool_stats();
    assert_eq!(pool, STACK_POOL_CAP);
    assert_eq!(overflow, 1, "el bloque no se retuvo");
    assert_eq!(STACK_OVERFLOW.lock()[0], alloc_base);
}

/// **A soft-guarded block is leaked rather than pooled or freed.**
///
/// `Executor::new`'s reuse path assumes the pooled block already has its hard
/// guards, so a soft one cannot be pooled; and returning it to `Global` is the
/// aliasing above. Leaking it is the only remaining answer, and it is bounded
/// in practice because it only happens before the hooks exist.
#[test]
fn a_retired_soft_guarded_block_is_leaked_and_not_pooled() {
    let _f = fresh(0);
    let executor = Executor::new(collection());
    assert!(!executor.hard_guard_bottom);
    drop(executor);
    assert_eq!(
        stack_pool_stats(),
        (0, 0),
        "un bloque con guarda blanda entro en la reserva"
    );
}

/// **A soft-guarded block gets its hard guards when it retires, and is pooled.**
///
/// The leak above was meant for early boot, but a reserve of split frames
/// that was spent made every new stack soft, and each was leaked as it
/// retired: on real hardware that took the heap to its 2 GiB ceiling (441
/// stack blocks live in the OOM report of 2026-11-20). If the hook can give
/// the bands now, the block is as good as any pooled one.
#[test]
fn a_soft_block_that_can_be_hardened_at_retirement_is_pooled() {
    let _f = fresh(0);
    hooks::reset();
    unsafe { set_stack_guard_hooks(hooks::install_refused, hooks::remove) };
    let executor = Executor::new(collection());
    assert!(!executor.hard_guard_bottom && !executor.hard_guard_top);
    let alloc_base = executor.stack_base - GUARD_SIZE;

    unsafe { set_stack_guard_hooks(hooks::install_ok, hooks::remove) };
    let (hardened, leaked) = soft_stack_retire_stats();
    drop(executor);
    assert_eq!(
        stack_pool_stats(),
        (1, 0),
        "el bloque no entro en la reserva"
    );
    assert_eq!(soft_stack_retire_stats(), (hardened + 1, leaked));

    let installs = hooks::INSTALLED.load(Ordering::SeqCst);
    let again = Executor::new(collection());
    assert_eq!(again.stack_base - GUARD_SIZE, alloc_base);
    assert!(again.hard_guard_bottom && again.hard_guard_top);
    assert_eq!(hooks::INSTALLED.load(Ordering::SeqCst), installs);
}

/// **A soft block whose bands cannot all be installed is still leaked, whole,
/// and keeps no guard it half got.**
#[test]
fn a_soft_block_half_hardened_at_retirement_gives_the_half_back_and_is_leaked() {
    let _f = fresh(0);
    hooks::reset();
    unsafe { set_stack_guard_hooks(hooks::install_refused, hooks::remove) };
    let executor = Executor::new(collection());

    unsafe { set_stack_guard_hooks(hooks::install_bottom_only, hooks::remove) };
    let removed = hooks::REMOVED.load(Ordering::SeqCst);
    let (hardened, leaked) = soft_stack_retire_stats();
    drop(executor);
    assert_eq!(stack_pool_stats(), (0, 0));
    assert_eq!(soft_stack_retire_stats(), (hardened, leaked + 1));
    assert_eq!(
        hooks::REMOVED.load(Ordering::SeqCst),
        removed + 1,
        "la banda de abajo se quedo puesta en un bloque filtrado"
    );
}

/// **Idle blocks a burst left behind go back to the heap, a period at a time.**
///
/// Retention used to be for ever: 200 parked `cat`s in QEMU kept 546 MiB of
/// kernel heap, and 441 stacks on real hardware kept it at its ceiling. A
/// block goes only once it has been idle across two calls, half the excess
/// a call, and never below `keep`; each loses its guard bands first.
#[test]
fn idle_blocks_beyond_keep_go_back_to_the_heap_half_the_excess_a_period() {
    let _f = fresh(0);
    hooks::reset();
    unsafe { set_stack_guard_hooks(hooks::install_ok, hooks::remove) };
    let burst: alloc::vec::Vec<_> = (0..6).map(|_| Executor::new(collection())).collect();
    drop(burst);
    assert_eq!(stack_pool_stats(), (6, 0));

    IDLE_AT_LAST_TRIM.store(0, Ordering::SeqCst);
    let trimmed = trimmed_stacks();
    assert_eq!(
        trim_idle_stacks(2),
        0,
        "first sight: nothing has been idle a period yet"
    );
    let removed = hooks::REMOVED.load(Ordering::SeqCst);
    assert_eq!(
        trim_idle_stacks(2),
        2 * ALLOC_SIZE,
        "half of the 4 over keep"
    );
    assert_eq!(stack_pool_stats(), (4, 0));
    assert_eq!(
        hooks::REMOVED.load(Ordering::SeqCst),
        removed + 4,
        "two bands a block"
    );
    assert_eq!(trim_idle_stacks(2), ALLOC_SIZE);
    assert_eq!(trim_idle_stacks(2), ALLOC_SIZE);
    assert_eq!(trim_idle_stacks(2), 0, "keep is kept");
    assert_eq!(stack_pool_stats(), (2, 0));
    assert_eq!(trimmed_stacks(), trimmed + 4);
}

/// **A block retired while other CPUs are online waits for all of them.**
///
/// A dropped executor may still have an SMP-late parked frame, so neither the
/// pool nor the heap may see the block until every online CPU has run on its
/// own runtime stack since the retirement. The table is where it waits, and
/// `note_cpu_quiescent` is each CPU saying it has.
#[test]
fn a_block_retired_with_peers_online_waits_for_every_one_of_them() {
    let _f = fresh(0b111);
    hooks::reset();
    unsafe { set_stack_guard_hooks(hooks::install_ok, hooks::remove) };

    let executor = Executor::new(collection());
    let alloc_base = executor.stack_base - GUARD_SIZE;
    drop(executor);
    assert_eq!(
        stack_pool_stats(),
        (0, 0),
        "se reclamo sin esperar a las otras CPUs"
    );
    assert_eq!(RETIRED_OCCUPIED.load(Ordering::SeqCst), 1);

    // CPU 0 is us and was already discounted at retirement; 1 and 2 have to
    // say so, and only the last one reclaims.
    crate::executor::note_cpu_quiescent(1);
    assert_eq!(stack_pool_stats(), (0, 0));
    crate::executor::note_cpu_quiescent(2);
    assert_eq!(
        stack_pool_stats(),
        (1, 0),
        "el bloque no se reclamo al pasar la ultima CPU"
    );
    assert_eq!(RETIRED_OCCUPIED.load(Ordering::SeqCst), 0);
    assert_eq!(
        STACK_POOL
            .iter()
            .find(|s| s.load(Ordering::SeqCst) != 0)
            .map(|s| s.load(Ordering::SeqCst)),
        Some(alloc_base)
    );
}

/// **A CPU in user mode is not waited for.**
///
/// User mode is a quiescent state (Linux's RCU treats it the same way): a
/// CPU there holds no parked frame. And it may stay there for good -- a
/// program with no system calls, alone on its CPU, takes no turn back to the
/// scheduler. Waited for, it held every stack retired meanwhile: compiling
/// Eclipse on itself filled the heap with ~2900 of them and the kernel
/// stopped. Here CPU 2 is in user mode when the block retires, so only CPU 1
/// has to pass a quiescent point.
#[test]
fn a_block_retired_while_a_cpu_is_in_user_mode_does_not_wait_for_it() {
    let _f = fresh(0b111);
    hooks::reset();
    unsafe { set_stack_guard_hooks(hooks::install_ok, hooks::remove) };
    CPUS_IN_USER.store(0b100, Ordering::SeqCst);

    drop(Executor::new(collection()));
    assert_eq!(stack_pool_stats(), (0, 0), "CPU 1 has not passed one yet");
    crate::executor::note_cpu_quiescent(1);
    assert_eq!(
        stack_pool_stats(),
        (1, 0),
        "the block waited for the CPU in user mode"
    );
    assert_eq!(RETIRED_OCCUPIED.load(Ordering::SeqCst), 0);
}

/// **Entering user mode is a quiescent point, and leaving it ends the
/// exemption.**
///
/// A block retired while this CPU was in the kernel waits for it; entering
/// user mode is the CPU saying it has passed one. Back in the kernel, the
/// next block waits for it again.
#[test]
fn entering_user_mode_is_a_quiescent_point_and_leaving_it_ends_the_exemption() {
    let me = crate::arch::cpu_id() as usize;
    let other = if me == 0 { 1 } else { 0 };
    let _f = fresh((1 << me) | (1 << other));
    hooks::reset();
    unsafe { set_stack_guard_hooks(hooks::install_ok, hooks::remove) };

    // Retired here, it waits for `other`; make it wait for `me` instead, as
    // a retirement on `other` would have.
    drop(Executor::new(collection()));
    assert_eq!(RETIRED_OCCUPIED.load(Ordering::SeqCst), 1);
    for slot in RETIRED_STACKS
        .lock()
        .iter_mut()
        .filter(|s| s.alloc_base != 0)
    {
        slot.pending_cpus = 1 << me;
    }
    RETIRED_PENDING_CPUS.fetch_or(1 << me, Ordering::SeqCst);
    note_cpu_entering_user();
    assert_eq!(
        RETIRED_OCCUPIED.load(Ordering::SeqCst),
        0,
        "entering user mode passed no point"
    );
    assert_eq!(CPUS_IN_USER.load(Ordering::SeqCst), 1 << me);
    note_cpu_left_user();
    assert_eq!(
        CPUS_IN_USER.load(Ordering::SeqCst),
        0,
        "still exempt back in the kernel"
    );
}

/// **An executor dropped while a CPU still stands on its stack leaks it.**
///
/// This is the free-while-live race, contained. The resume claim is parked
/// only once control is off the executor's stack, so a claim still held at
/// `Drop` means some CPU is executing on that block right now: returning it to
/// the heap is precisely the `[double-alloc]` that zeroed saved return slots
/// under a live coroutine (the labwc `wl_list` NULL-deref class). The tracking
/// entries go, the memory does not.
#[test]
fn an_executor_dropped_while_a_cpu_stands_on_it_leaks_the_block() {
    let _f = fresh(0);
    hooks::reset();
    unsafe { set_stack_guard_hooks(hooks::install_ok, hooks::remove) };

    let executor = Executor::new(collection());
    let alloc_base = executor.stack_base - GUARD_SIZE;
    executor.try_claim_resume(3).expect("nadie lo tenia");
    drop(executor);

    assert_eq!(
        stack_pool_stats(),
        (0, 0),
        "se reciclo una pila sobre la que una CPU estaba"
    );
    assert_eq!(RETIRED_OCCUPIED.load(Ordering::SeqCst), 0);
    // Pero las dos anotaciones si se retiran: el bloque es inalcanzable, y
    // dejarlo anotado haria que cualquier reutilizacion legitima de ese rango
    // se denunciara como doble reserva para siempre.
    assert_eq!(overlapping_live_stack(alloc_base + GUARD_SIZE, 8), None);
    assert_eq!(alloc_overlaps_live_stack(alloc_base, 8), None);
}

/// **The quarantine freezes the usable region of a retired block.**
///
/// It is the diagnostic fast path: with the protect hook available, a stale
/// writer to a parked frame faults as `[stack-uaf]` during the grace period
/// instead of corrupting whatever reused the block. The unprotect must restore
/// it before the block is handed out again, which is what the pair of counts
/// here pins.
#[test]
fn the_quarantine_protects_a_retired_block_and_unprotects_it_before_reuse() {
    use core::sync::atomic::AtomicUsize;
    static PROTECTED: AtomicUsize = AtomicUsize::new(0);
    static UNPROTECTED: AtomicUsize = AtomicUsize::new(0);
    fn protect(_base: usize, _size: usize) -> bool {
        PROTECTED.fetch_add(1, Ordering::SeqCst);
        true
    }
    fn unprotect(_base: usize, _size: usize) {
        UNPROTECTED.fetch_add(1, Ordering::SeqCst);
    }

    let _f = fresh(0b11);
    hooks::reset();
    PROTECTED.store(0, Ordering::SeqCst);
    UNPROTECTED.store(0, Ordering::SeqCst);
    unsafe { set_stack_guard_hooks(hooks::install_ok, hooks::remove) };
    unsafe { set_stack_quarantine_hooks(protect, unprotect) };

    let executor = Executor::new(collection());
    drop(executor);
    assert_eq!(
        PROTECTED.load(Ordering::SeqCst),
        1,
        "la region usable no se congelo al retirarla"
    );
    assert_eq!(UNPROTECTED.load(Ordering::SeqCst), 0);

    crate::executor::note_cpu_quiescent(1);
    assert_eq!(
        UNPROTECTED.load(Ordering::SeqCst),
        1,
        "el bloque entro en la reserva congelado"
    );
    assert_eq!(stack_pool_stats(), (1, 0));
}

// ── the two switches the boot path throws, and the resume latch ────────────

/// **The public setter installs the dirty-depth hook the poison bound reads.**
///
/// It is `unsafe` for a reason the signature cannot say: the hook runs inside
/// `Executor::new`, with interrupts off, so it may take no lock the scheduler
/// might be holding and may not shoot down the TLB. A hook that cannot promise
/// that answers `None` and the whole 2 MiB gets poisoned instead.
#[test]
fn el_gancho_de_profundidad_se_instala_por_la_puerta_publica() {
    fn clean_block(_base: usize, _size: usize) -> Option<usize> {
        Some(0)
    }
    // The lock this returns is the one every test that touches the hook takes;
    // it also parks the hook, which the setter below then replaces.
    let _lock = with_dirty_depth_hook(None);
    // SAFETY: the hook below takes no lock and touches no page tables.
    unsafe { set_stack_dirty_depth_hook(clean_block) };
    assert!(
        STACK_DIRTY_DEPTH.lock().is_some(),
        "el gancho tiene que quedar puesto: sin el, cada executor envenena \
         los 2 MiB enteros"
    );
    *STACK_DIRTY_DEPTH.lock() = None;
}

/// **The quarantine switch is a plain boot flag (`STACKQUARANTINE=1`).**
///
/// Armed, a retired block is write-protected until it is handed out again, so
/// a use-after-free on a discarded coroutine stack faults at the write instead
/// of corrupting whoever got the block next.
#[test]
fn la_cuarentena_se_arma_y_se_desarma_con_una_bandera() {
    let _f = fresh(0);
    let saved = QUARANTINE_ENABLED.load(Ordering::SeqCst);
    set_stack_quarantine_enabled(true);
    assert!(QUARANTINE_ENABLED.load(Ordering::SeqCst));
    set_stack_quarantine_enabled(false);
    assert!(!QUARANTINE_ENABLED.load(Ordering::SeqCst));
    QUARANTINE_ENABLED.store(saved, Ordering::SeqCst);
}

/// **A resume claim released by its holder is released quietly.**
///
/// The claim is what closes the double-resume window: two CPUs that both
/// decide to resume the same parked stack would run one saved frame twice.
/// Releasing is only legal once control is back OFF the stack -- its frame
/// saved and parked -- because releasing while still standing on it re-opens
/// exactly that window.
#[test]
fn una_reclamacion_devuelta_por_su_dueno_no_dice_nada() {
    let _f = fresh(0);
    let executor = Executor::new(collection());
    assert_eq!(executor.try_claim_resume(2), Ok(()));
    let slips = resume_claim_slips();
    executor.release_resume(2);
    assert_eq!(
        resume_claim_slips(),
        slips,
        "its owner's release is no slip"
    );
    assert_eq!(
        executor.resume_claim.holder(),
        None,
        "la pila queda parada y libre para el siguiente que la reanude"
    );
}

/// **A release by anyone but the holder is reported, and still clears.**
///
/// It used to take no CPU at all and clear unconditionally, which made the
/// latch a guard anybody could switch off: a caller releasing a claim it never
/// made left the stack open to a second resumer with nothing said. The clear
/// still happens -- refusing to clear would strand the stack forever -- but
/// now the slip is *seen*.
#[test]
fn una_reclamacion_devuelta_por_otro_se_delata_y_se_suelta_igual() {
    let _f = fresh(0);
    let executor = Executor::new(collection());
    assert_eq!(executor.try_claim_resume(1), Ok(()));
    let slips = resume_claim_slips();
    executor.release_resume(5);
    assert_eq!(resume_claim_slips(), slips + 1, "the slip is reported");
    assert_eq!(
        executor.resume_claim.holder(),
        None,
        "el pestillo se suelta de todas formas: dejarlo echado dejaria la \
         pila sin poder reanudarse nunca"
    );
}

/// **A release of a claim nobody made is reported too.**
///
/// Different report from the one above on purpose: "released by CPU5 but
/// claimed by CPU1" is a bug in who owns the stack, and "released by CPU5 but
/// nobody claimed it" is a bug in the claim/release pairing. The two have
/// different fixes.
#[test]
fn soltar_una_reclamacion_que_nadie_pidio_tambien_se_delata() {
    let _f = fresh(0);
    let executor = Executor::new(collection());
    assert_eq!(executor.resume_claim.holder(), None);
    let slips = resume_claim_slips();
    executor.release_resume(0);
    assert_eq!(resume_claim_slips(), slips + 1, "the slip is reported");
    assert_eq!(executor.resume_claim.holder(), None);
}

/// A fake block allocator for the stack-block hooks: heap blocks it counts,
/// so a test can tell its blocks from the scheduler's own heap fallback.
mod blocks {
    use alloc::alloc::{Allocator, Global};
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    pub static GIVEN: AtomicUsize = AtomicUsize::new(0);
    pub static TAKEN_BACK: AtomicUsize = AtomicUsize::new(0);
    pub static LAST: AtomicUsize = AtomicUsize::new(0);
    pub static REFUSE: AtomicBool = AtomicBool::new(false);

    pub fn reset() {
        GIVEN.store(0, Ordering::SeqCst);
        TAKEN_BACK.store(0, Ordering::SeqCst);
        LAST.store(0, Ordering::SeqCst);
        REFUSE.store(false, Ordering::SeqCst);
    }

    pub fn alloc(size: usize) -> Option<usize> {
        if REFUSE.load(Ordering::SeqCst) {
            return None;
        }
        assert_eq!(size, super::ALLOC_SIZE);
        let base = Global
            .allocate(super::ALLOC_LAYOUT)
            .ok()?
            .cast::<u8>()
            .as_ptr() as usize;
        GIVEN.fetch_add(1, Ordering::SeqCst);
        LAST.store(base, Ordering::SeqCst);
        Some(base)
    }

    /// Only the block it handed out last is its own; anything else is not.
    pub fn free(base: usize, size: usize) -> bool {
        if base != LAST.load(Ordering::SeqCst) {
            return false;
        }
        assert_eq!(size, super::ALLOC_SIZE);
        // SAFETY: `alloc` made it with this layout.
        unsafe {
            Global.deallocate(
                core::ptr::NonNull::new_unchecked(base as *mut u8),
                super::ALLOC_LAYOUT,
            )
        };
        TAKEN_BACK.fetch_add(1, Ordering::SeqCst);
        true
    }
}

/// Clears the block hooks when a test ends, passing or not.
struct NoBlockHooks;

impl Drop for NoBlockHooks {
    fn drop(&mut self) {
        *super::STACK_BLOCK_HOOKS.lock() = None;
    }
}

/// **A fresh stack comes from the block allocator, and goes back to it.**
///
/// The kernel maps stacks from scattered frames, because a heap block is
/// 4 MiB of contiguous RAM that a long-running machine stops having. The
/// scheduler must take its blocks from there, and a trimmed block must go
/// back there rather than to the heap, which never handed it out.
#[test]
fn a_stack_comes_from_the_block_allocator_and_goes_back_to_it() {
    let _f = fresh(0);
    let _h = NoBlockHooks;
    hooks::reset();
    blocks::reset();
    unsafe { set_stack_guard_hooks(hooks::install_ok, hooks::remove) };
    unsafe { super::set_stack_alloc_hooks(blocks::alloc, blocks::free) };

    let heap_before = super::HEAP_STACK_BLOCKS.load(Ordering::SeqCst);
    let executor = Executor::new(collection());
    assert_eq!(blocks::GIVEN.load(Ordering::SeqCst), 1);
    assert_eq!(
        super::HEAP_STACK_BLOCKS.load(Ordering::SeqCst),
        heap_before,
        "a stack from the block allocator is not a heap block: the \
         GlobalAlloc tripwire may skip its scan for it"
    );
    if heap_before == 0 {
        assert!(!super::heap_stacks_live());
    }
    assert_eq!(
        executor.stack_base - GUARD_SIZE,
        blocks::LAST.load(Ordering::SeqCst)
    );
    drop(executor);
    assert_eq!(stack_pool_stats(), (1, 0), "retired to the pool as before");

    IDLE_AT_LAST_TRIM.store(0, Ordering::SeqCst);
    assert_eq!(trim_idle_stacks(0), 0);
    assert_eq!(trim_idle_stacks(0), ALLOC_SIZE);
    assert_eq!(
        blocks::TAKEN_BACK.load(Ordering::SeqCst),
        1,
        "the trim gave it to the allocator that made it"
    );
}

/// **When the block allocator says no, the heap still serves.**
///
/// And the block goes back to the heap: the allocator's `free` answers
/// `false` for a block it never made.
#[test]
fn a_refused_block_comes_from_the_heap_and_goes_back_there() {
    let _f = fresh(0);
    let _h = NoBlockHooks;
    hooks::reset();
    blocks::reset();
    blocks::REFUSE.store(true, Ordering::SeqCst);
    unsafe { set_stack_guard_hooks(hooks::install_ok, hooks::remove) };
    unsafe { super::set_stack_alloc_hooks(blocks::alloc, blocks::free) };

    let executor = Executor::new(collection());
    assert_eq!(blocks::GIVEN.load(Ordering::SeqCst), 0);
    assert!(
        super::heap_stacks_live(),
        "a live heap-backed stack keeps the GlobalAlloc tripwire scanning"
    );
    assert_eq!(
        super::alloc_overlaps_live_stack(executor.stack_base, 8),
        Some(executor.stack_base - GUARD_SIZE)
    );
    drop(executor);
    IDLE_AT_LAST_TRIM.store(0, Ordering::SeqCst);
    assert_eq!(trim_idle_stacks(0), 0);
    assert_eq!(trim_idle_stacks(0), ALLOC_SIZE);
    assert_eq!(
        blocks::TAKEN_BACK.load(Ordering::SeqCst),
        0,
        "not its block"
    );
}
