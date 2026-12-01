//! Accounting of the locks this crate hands out: the one change this copy of
//! `spin` makes to upstream 0.9.4.
//!
//! # Why
//!
//! The kernel *contains* some panics (`zcore::oops`): instead of halting it
//! abandons the coroutine that faulted, without unwinding it, and keeps
//! running. That is only sound when the abandoned call chain holds no lock,
//! because no destructor of it ever runs and a lock it held is never released.
//! The kernel's own locks (`lock::Mutex`, `lock::RwLock`, ...) count
//! themselves in `lock::lock_depth()`, and containment refuses while that is
//! non-zero. The `spin` locks did not count anywhere, and the vendored
//! filesystems, the scheduler, the drivers and the console all use them: a
//! panic in sfs `get_inode` under `find()`'s `namespace.read()` was contained,
//! the read lock leaked, and every CPU that later wanted that namespace for
//! writing spun on it forever.
//!
//! # What
//!
//! Every lock in this crate reports to the kernel when it starts to acquire
//! ([`acquiring`]) and when it has released ([`released`]); the kernel keeps
//! one counter per CPU, and `lock::spin_lock_depth()` reads it back.
//!
//! The rules the locks follow, so that the counter can only ever *over*-state
//! what this CPU holds, never under-state it:
//!
//! - `acquiring` comes **before** the first atomic operation of an acquire, and
//!   a failed `try_*` takes it back with `released`. A CPU abandoned between
//!   the two has, at worst, a waiter's claim on the lock (a ticket, a reader
//!   increment, an `UPGRADED` bit), and each of those wedges the lock just as
//!   surely as holding it.
//! - `released` comes **after** the atomic operation that releases.
//! - Each guard counts once, from the acquire that created it to its `Drop`
//!   (or the `force_*unlock` that stands in for the `Drop` of a forgotten
//!   one). A guard that turns into another guard of the same lock
//!   (`upgrade`, `downgrade_to_upgradeable`) counts once throughout;
//!   `downgrade` takes the new read lock with an `acquiring` of its own before
//!   the old guard's `Drop` gives its count back.
//! - `Once::call_once` counts for as long as this CPU is running the
//!   initializer: every other caller spins on `Running` meanwhile, which is a
//!   lock in all but name. The `Complete` fast path counts nothing.
//! - A guard that is leaked (`leak`, `mem::forget` without a `force_unlock`)
//!   keeps its count for good. That is the truth: the lock is held for good.
//!
//! A guard dropped on a different CPU than the one that took it (a guard held
//! across an `.await` that migrated) leaves the first CPU counting it and the
//! second one at 0 (the kernel's count stops at 0): over-stated again, which
//! only ever makes containment more cautious.
//!
//! # Cost
//!
//! On bare metal the two calls are `extern "Rust"` functions the kernel's
//! `lock` crate defines: with the kernel's fat LTO they inline into a per-CPU
//! slot lookup and a plain (non-`lock`ed) increment, the same lookup a
//! `lock::Mutex` does for its `push_off`, without the interrupt masking.
//!
//! Hosted (libos, `xtask`, every `cargo test`) there is nothing to protect and
//! no kernel to link against: the calls go through a hook that is unset unless
//! a test installs one with [`set_host_hooks`], so they cost a relaxed load and
//! a branch.

/// This CPU is about to start acquiring a lock (or to run a `Once`
/// initializer).
#[inline(always)]
pub(crate) fn acquiring() {
    imp::acquiring()
}

/// This CPU has released a lock (or finished a `Once` initializer, or given
/// up on a `try_*` acquire).
#[inline(always)]
pub(crate) fn released() {
    imp::released()
}

#[cfg(target_os = "none")]
mod imp {
    // Defined by the kernel's `lock` crate (`vendor/kernel-sync`), which every
    // bare-metal binary of this tree links. A bare-metal binary that links
    // `spin` without it fails to link, which is the point: it would otherwise
    // be a kernel whose panic containment cannot see these locks.
    extern "Rust" {
        fn __spin_lock_acquiring();
        fn __spin_lock_released();
    }

    #[inline(always)]
    pub(super) fn acquiring() {
        // SAFETY: plain Rust functions with no arguments and no preconditions.
        unsafe { __spin_lock_acquiring() }
    }

    #[inline(always)]
    pub(super) fn released() {
        // SAFETY: as above.
        unsafe { __spin_lock_released() }
    }
}

#[cfg(not(target_os = "none"))]
mod imp {
    use super::HostHooks;
    use core::sync::atomic::{AtomicPtr, Ordering};

    pub(super) static HOOKS: AtomicPtr<HostHooks> = AtomicPtr::new(core::ptr::null_mut());

    #[inline(always)]
    pub(super) fn acquiring() {
        let hooks = HOOKS.load(Ordering::Acquire);
        if !hooks.is_null() {
            // SAFETY: only ever set from a `&'static HostHooks`.
            (unsafe { &*hooks }.acquiring)()
        }
    }

    #[inline(always)]
    pub(super) fn released() {
        let hooks = HOOKS.load(Ordering::Acquire);
        if !hooks.is_null() {
            // SAFETY: as above.
            (unsafe { &*hooks }.released)()
        }
    }
}

/// What a hosted build calls in place of the kernel's per-CPU counter.
#[cfg(not(target_os = "none"))]
#[derive(Debug)]
pub struct HostHooks {
    /// Called where the kernel's `__spin_lock_acquiring` would be.
    pub acquiring: fn(),
    /// Called where the kernel's `__spin_lock_released` would be.
    pub released: fn(),
}

/// Route a hosted build's lock accounting to `hooks`, or nowhere (`None`).
///
/// For tests: a host has no "this CPU", so what the hooks count (a thread
/// local, typically) is theirs to choose. The setting is process-wide.
#[cfg(not(target_os = "none"))]
pub fn set_host_hooks(hooks: Option<&'static HostHooks>) {
    let ptr = hooks.map_or(core::ptr::null_mut(), |h| {
        h as *const HostHooks as *mut HostHooks
    });
    imp::HOOKS.store(ptr, core::sync::atomic::Ordering::Release);
}

#[cfg(test)]
mod tests {
    //! Every way into and out of every lock of this crate, against a
    //! per-thread count: what matters is that each path leaves it where it
    //! found it, and that it is non-zero exactly while something is held.

    use super::*;
    use core::cell::Cell;
    use std::prelude::v1::*;

    std::thread_local! {
        static HELD: Cell<i32> = const { Cell::new(0) };
    }

    std::thread_local! {
        /// What the lock under test looked like (locked?) at each hook call.
        static PROBE: Cell<Option<&'static (dyn Fn() -> bool + Sync)>> = const { Cell::new(None) };
        static SEEN: core::cell::RefCell<Vec<(char, bool)>> = const { core::cell::RefCell::new(Vec::new()) };
    }

    fn note(what: char) {
        if let Some(probe) = PROBE.with(|p| p.get()) {
            SEEN.with(|s| s.borrow_mut().push((what, probe())));
        }
    }
    fn inc() {
        note('+');
        HELD.with(|h| h.set(h.get() + 1));
    }
    fn dec() {
        note('-');
        HELD.with(|h| h.set(h.get() - 1));
    }
    static HOOKS: HostHooks = HostHooks {
        acquiring: inc,
        released: dec,
    };

    /// This thread's count, with the hooks installed (idempotent: every test
    /// installs the same pair, and they only touch the calling thread).
    fn held() -> i32 {
        set_host_hooks(Some(&HOOKS));
        HELD.with(|h| h.get())
    }

    /// The order that makes the count an over-statement: `acquiring` before
    /// the lock is taken, `released` after it is let go. Reversed, a CPU
    /// abandoned between the two would hold a lock its count says it does not.
    #[test]
    fn the_count_brackets_the_hold() {
        static M: crate::mutex::SpinMutex<()> = crate::mutex::SpinMutex::new(());
        static L: crate::rwlock::RwLock<()> = crate::rwlock::RwLock::new(());
        static M_LOCKED: fn() -> bool = || M.is_locked();
        static L_LOCKED: fn() -> bool = || L.writer_count() + L.reader_count() != 0;
        let start = held();
        let probe = |p: &'static (dyn Fn() -> bool + Sync), body: &dyn Fn()| {
            SEEN.with(|s| s.borrow_mut().clear());
            PROBE.with(|c| c.set(Some(p)));
            body();
            PROBE.with(|c| c.set(None));
            SEEN.with(|s| s.borrow().clone())
        };
        let seen = probe(&M_LOCKED, &|| drop(M.lock()));
        assert_eq!(seen, [('+', false), ('-', false)]);
        let seen = probe(&M_LOCKED, &|| drop(M.try_lock()));
        assert_eq!(seen, [('+', false), ('-', false)]);
        let seen = probe(&L_LOCKED, &|| drop(L.write()));
        assert_eq!(seen, [('+', false), ('-', false)]);
        let seen = probe(&L_LOCKED, &|| drop(L.read()));
        assert_eq!(seen, [('+', false), ('-', false)]);
        let seen = probe(&L_LOCKED, &|| drop(L.upgradeable_read()));
        assert_eq!(seen, [('+', false), ('-', false)]);
        assert_eq!(held(), start);
    }

    #[test]
    fn spin_mutex() {
        let start = held();
        let m = crate::mutex::SpinMutex::<_>::new(0);
        let g = m.lock();
        assert_eq!(held(), start + 1);
        assert!(m.try_lock().is_none());
        assert_eq!(held(), start + 1, "a failed try_lock kept a count");
        drop(g);
        assert_eq!(held(), start);
        let g = m.try_lock().unwrap();
        assert_eq!(held(), start + 1);
        core::mem::forget(g);
        assert_eq!(held(), start + 1, "a forgotten guard is a held lock");
        unsafe { m.force_unlock() };
        assert_eq!(held(), start);
    }

    #[test]
    #[cfg(feature = "ticket_mutex")]
    fn ticket_mutex() {
        let start = held();
        let m = crate::mutex::TicketMutex::<_>::new(0);
        let g = m.lock();
        assert_eq!(held(), start + 1);
        assert!(m.try_lock().is_none());
        assert_eq!(held(), start + 1, "a failed try_lock kept a count");
        drop(g);
        assert_eq!(held(), start);
        core::mem::forget(m.try_lock().unwrap());
        assert_eq!(held(), start + 1);
        unsafe { m.force_unlock() };
        assert_eq!(held(), start);
    }

    #[test]
    fn the_default_mutex() {
        let start = held();
        let m = crate::Mutex::new(0);
        {
            let _g = m.lock();
            assert_eq!(held(), start + 1);
            assert!(m.try_lock().is_none());
            assert_eq!(held(), start + 1);
        }
        assert_eq!(held(), start);
        // `Debug` peeks with a `try_lock`.
        let _ = format!("{:?}", m);
        assert_eq!(held(), start);
    }

    #[test]
    fn rwlock_readers_and_writers() {
        let start = held();
        let l = crate::RwLock::new(0);
        let r1 = l.read();
        let r2 = l.try_read().unwrap();
        assert_eq!(held(), start + 2);
        assert!(l.try_write().is_none());
        assert_eq!(held(), start + 2, "a failed try_write kept a count");
        drop(r1);
        drop(r2);
        assert_eq!(held(), start);
        let w = l.write();
        assert_eq!(held(), start + 1);
        assert!(l.try_read().is_none());
        assert!(l.try_upgradeable_read().is_none());
        assert_eq!(held(), start + 1, "a failed try_read kept a count");
        drop(w);
        assert_eq!(held(), start);
        core::mem::forget(l.read());
        assert_eq!(held(), start + 1);
        unsafe { l.force_read_decrement() };
        assert_eq!(held(), start);
        core::mem::forget(l.write());
        assert_eq!(held(), start + 1);
        unsafe { l.force_write_unlock() };
        assert_eq!(held(), start);
    }

    #[test]
    fn rwlock_upgrades_and_downgrades() {
        let start = held();
        let l = crate::RwLock::new(0);
        let u = l.upgradeable_read();
        assert_eq!(held(), start + 1);
        let w = u.upgrade();
        assert_eq!(held(), start + 1, "upgrade is the same hold");
        let u = w.downgrade_to_upgradeable();
        assert_eq!(held(), start + 1);
        let w = match u.try_upgrade() {
            Ok(w) => w,
            Err(_) => panic!("nobody else holds it"),
        };
        assert_eq!(held(), start + 1);
        let r = w.downgrade();
        assert_eq!(held(), start + 1, "downgrade is the same hold");
        let u = l.try_upgradeable_read().unwrap();
        assert_eq!(held(), start + 2);
        let r2 = u.downgrade();
        assert_eq!(held(), start + 2);
        drop(r);
        drop(r2);
        assert_eq!(held(), start);
    }

    #[test]
    #[cfg(feature = "lock_api")]
    fn lock_api_raw_locks() {
        // Edition 2015: a `use` would look for the crate at this crate's root.
        use crate::rwlock::RwLock;
        let start = held();
        let m = crate::mutex::SpinMutex::<()>::new(());
        lock_api_crate::RawMutex::lock(&m);
        assert_eq!(held(), start + 1);
        unsafe { lock_api_crate::RawMutex::unlock(&m) };
        assert_eq!(held(), start);
        #[cfg(feature = "ticket_mutex")]
        {
            let t = crate::mutex::TicketMutex::<()>::new(());
            assert!(lock_api_crate::RawMutex::try_lock(&t));
            assert_eq!(held(), start + 1);
            unsafe { lock_api_crate::RawMutex::unlock(&t) };
            assert_eq!(held(), start);
        }

        let l = RwLock::<()>::new(());
        lock_api_crate::RawRwLock::lock_shared(&l);
        assert_eq!(held(), start + 1);
        unsafe { lock_api_crate::RawRwLock::unlock_shared(&l) };
        lock_api_crate::RawRwLock::lock_exclusive(&l);
        assert_eq!(held(), start + 1);
        unsafe { lock_api_crate::RawRwLockDowngrade::downgrade(&l) };
        assert_eq!(held(), start + 1);
        unsafe { lock_api_crate::RawRwLock::unlock_shared(&l) };
        assert_eq!(held(), start);
        lock_api_crate::RawRwLockUpgrade::lock_upgradable(&l);
        unsafe { lock_api_crate::RawRwLockUpgrade::upgrade(&l) };
        assert_eq!(held(), start + 1);
        unsafe { lock_api_crate::RawRwLock::unlock_exclusive(&l) };
        assert_eq!(held(), start);
    }

    #[test]
    fn once_counts_only_while_initializing() {
        let start = held();
        let once = crate::Once::<i32>::new();
        let seen = *once.call_once(|| held());
        assert_eq!(seen, start + 1, "the initializer runs as a lock holder");
        assert_eq!(held(), start);
        once.call_once(|| unreachable!());
        assert_eq!(held(), start, "the fast path counted");
        let failing = crate::Once::<i32>::new();
        assert!(failing.try_call_once(|| Err(())).is_err());
        assert_eq!(held(), start);
        let lazy = crate::Lazy::<i32>::new(|| 7);
        assert_eq!(*lazy, 7);
        assert_eq!(held(), start);
    }

    #[test]
    fn barrier() {
        let start = held();
        let b = crate::Barrier::new(1);
        assert!(b.wait().is_leader());
        assert_eq!(held(), start);
    }
}
