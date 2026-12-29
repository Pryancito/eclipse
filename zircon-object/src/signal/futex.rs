use crate::{object::*, task::Thread};
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::*;
use core::task::{Context, Poll, Waker};
use kernel_hal::sync::Mutex;

/// What a futex operation answers when its word cannot be accessed: not
/// mapped, or not mapped with the access the operation needs. That is
/// Zircon's answer for a bad `value_ptr`; the Linux layer turns it into
/// `EFAULT` (`linux_syscall`'s `futex_err`).
pub const FUTEX_FAULT: ZxError = ZxError::INVALID_ARGS;

/// A primitive for creating userspace synchronization tools.
///
/// ## SYNOPSIS
/// A **futex** is a Fast Userspace muTEX. It is a low level
/// synchronization primitive which is a building block for higher level
/// APIs such as `pthread_mutex_t` and `pthread_cond_t`.
/// Futexes are designed to not enter the kernel or allocate kernel
/// resources in the uncontested case.
pub struct Futex {
    base: KObjectBase,
    /// The word: a user address (private futexes) or the physmap view of the
    /// frame behind it (process-shared ones). Never dereferenced directly --
    /// a user page can go away at any time -- only through
    /// `kernel_hal::uaccess` (see `read_value`). Atomic only so that
    /// [`retarget`](Futex::retarget) can move a process-shared futex to the
    /// frame that now backs its word; every other futex keeps the one it was
    /// made with.
    value: AtomicPtr<AtomicI32>,
    inner: Mutex<FutexInner>,
}

impl_kobject!(Futex);

#[derive(Default)]
struct FutexInner {
    waiter_queue: VecDeque<Arc<Waiter>>,
    /// NOTE: use `set_owner`
    owner: Option<Arc<Thread>>,
}

impl Futex {
    /// Create a new Futex.
    ///
    /// The parameter `value` is the reference to
    /// an userspace `AtomicI32`. This reference is the
    /// information used in kernel to track what futex given threads are
    /// waiting on. For the Zircon-style wait/wake/requeue API the kernel never
    /// modifies `*value`: it is up to userspace code to correctly atomically
    /// modify this value across threads in order to build mutexes and so on.
    /// The Linux PI-futex helpers ([`load`](Futex::load),
    /// [`compare_exchange`](Futex::compare_exchange),
    /// [`store_by_waiters`](Futex::store_by_waiters)) are the exception: there
    /// the kernel drives the lock word, as `FUTEX_LOCK_PI`/`UNLOCK_PI` require.
    pub fn new(value: &'static AtomicI32) -> Arc<Self> {
        Self::new_at(value as *const AtomicI32 as usize)
    }

    /// [`new`](Self::new) for a word known only by its address: a user
    /// word. No Rust reference is made to it -- the user can unmap it at any
    /// time, which a `&'static AtomicI32` would forbid -- and the futex only
    /// ever reaches it through `kernel_hal::uaccess`, which answers a fault
    /// there with `FUTEX_FAULT` instead of a kernel page fault.
    pub fn new_at(addr: usize) -> Arc<Self> {
        Arc::new(Futex {
            base: KObjectBase::default(),
            value: AtomicPtr::new(addr as *mut AtomicI32),
            inner: Mutex::new(FutexInner::default()),
        })
    }

    /// Wait on a futex.
    ///
    /// This atomically verifies that `value_ptr` still contains the value `current_value`
    /// and sleeps until the futex is made available by a call to [`wake`].
    ///
    /// See [`wait_with_owner`] for advanced usage and more details.
    ///
    /// [`wait_with_owner`]: Futex::wait_with_owner
    /// [`wake`]: Futex::wake
    pub fn wait(self: &Arc<Self>, current_value: i32) -> impl Future<Output = ZxResult> {
        self.wait_with_owner(current_value, None, None)
    }

    /// The address of the word this futex reads and writes.
    pub fn word_addr(&self) -> usize {
        self.value.load(Ordering::Acquire) as usize
    }

    /// Point this futex at `value` from now on, keeping its waiters and owner.
    ///
    /// For a futex keyed by something other than the word's address -- the
    /// process-shared ones, keyed by object and offset -- whose backing frame
    /// was released (the object shrank, a page was decommitted) and another
    /// one now backs the same offset. Linux keys those by inode and page
    /// offset too, so the waiters queued before stay on the same queue; the
    /// old frame must never be touched again. Under the queue lock, so no
    /// check-and-enqueue straddles the move.
    pub fn retarget(&self, value: &'static AtomicI32) {
        let _queue = self.inner.lock();
        self.value.store(
            value as *const AtomicI32 as *mut AtomicI32,
            Ordering::Release,
        );
    }

    /// For a report on a wait that has gone on too long: the word as it is
    /// now, how many waiters the queue holds, and how many of them are live
    /// (neither woken nor given up). Never for a decision.
    pub fn debug_peek(&self) -> (Option<i32>, usize, usize) {
        let value = self.read_value().ok();
        let inner = self.inner.lock();
        let live = inner
            .waiter_queue
            .iter()
            .filter(|w| !w.is_tombstone_unlocked())
            .count();
        (value, inner.waiter_queue.len(), live)
    }

    /// Wake some number of threads waiting on a futex.
    ///
    /// It wakes at most `wake_count` of the waiters that are waiting on this futex.
    /// Return the number of waiters that were woken up.
    ///
    /// # Ownership
    ///
    /// The owner of the futex is set to nothing, regardless of the wake count.
    pub fn wake(&self, wake_count: usize) -> usize {
        // Drain up to `wake_count` waiters in a single critical section,
        // clear the owner in the same lock, then deliver wakeups after the
        // lock is released. `Waiter::wake` takes the waiter lock, so holding
        // futex.inner -> waiter.inner here while poll/Drop take
        // waiter.inner -> futex.inner would be a lock-order inversion
        // (deadlock under SMP). This collapses N lock acquires (one per
        // waker) into one for the common case.
        if wake_count == 0 {
            self.inner.lock().set_owner(None);
            return 0;
        }
        // Wake-one fast path (the canonical pthread_mutex_unlock case): one
        // lock acquire, zero allocations.
        if wake_count == 1 {
            let waiter = {
                let mut inner = self.inner.lock();
                let w = inner.waiter_queue.pop_front();
                inner.set_owner(None);
                w
            };
            return match waiter {
                Some(w) if w.wake() => 1,
                Some(_) => {
                    // Tombstoned (cancelled / timed out); try the next live waiter.
                    loop {
                        let w = self.inner.lock().waiter_queue.pop_front();
                        match w {
                            Some(w) if w.wake() => break 1,
                            Some(_) => continue,
                            None => break 0,
                        }
                    }
                }
                None => 0,
            };
        }
        // Wake-many (broadcast / condvar): drain the batch under one lock,
        // wake outside it. Trades N lock acquires for one Vec allocation.
        let batch: alloc::vec::Vec<Arc<Waiter>> = {
            let mut inner = self.inner.lock();
            let take = wake_count.min(inner.waiter_queue.len());
            let mut v = alloc::vec::Vec::with_capacity(take);
            for _ in 0..take {
                if let Some(w) = inner.waiter_queue.pop_front() {
                    v.push(w);
                }
            }
            inner.set_owner(None);
            v
        };
        let mut woken = 0;
        for waiter in batch {
            // Tombstoned waiters (timed-out / cancelled) return false and
            // must not consume the wake count.
            if waiter.wake() {
                woken += 1;
            }
        }
        // Tombstone top-up: rare path where some popped waiters were already
        // cancelled. Keep semantics: we must wake exactly up to `wake_count`
        // live waiters when available.
        while woken < wake_count {
            let waiter = self.inner.lock().waiter_queue.pop_front();
            match waiter {
                Some(waiter) => {
                    if waiter.wake() {
                        woken += 1;
                    }
                }
                None => break,
            }
        }
        woken
    }

    /// `FUTEX_WAKE_BITSET`: wake at most `wake_count` of the waiters whose
    /// mask shares a bit with `bitset`, in queue order; the others stay
    /// queued. [`FUTEX_MATCH_ANY`] is a plain [`wake`](Self::wake). A wake with
    /// a mask the waiter did not name woke it anyway (gVisor
    /// `WaitBitset_WakeBitsetNoMatch`).
    pub fn wake_bitset(&self, wake_count: usize, bitset: u32) -> usize {
        if bitset == FUTEX_MATCH_ANY {
            return self.wake(wake_count);
        }
        let mut woken = 0;
        while woken < wake_count {
            // Picked under the queue lock, woken outside it (see `wake`).
            let batch: Vec<Arc<Waiter>> = {
                let mut inner = self.inner.lock();
                let mut picked = Vec::new();
                let mut i = 0;
                while i < inner.waiter_queue.len() && picked.len() < wake_count - woken {
                    if inner.waiter_queue[i].bitset & bitset != 0 {
                        picked.extend(inner.waiter_queue.remove(i));
                    } else {
                        i += 1;
                    }
                }
                inner.set_owner(None);
                picked
            };
            if batch.is_empty() {
                break;
            }
            // A tombstoned waiter does not count, and the next one is
            // looked for.
            for waiter in batch {
                if waiter.wake() {
                    woken += 1;
                }
            }
        }
        woken
    }

    /// Read the futex word with no lock held: a page that is not present is
    /// faulted in (demand paging, copy-on-write) as a plain access would be,
    /// and one that is not mapped readable is [`FUTEX_FAULT`].
    ///
    /// Every access to the word goes through `kernel_hal::uaccess`. The word
    /// is a user address (private futexes) or the physmap view of the frame
    /// behind it (process-shared ones); a sibling thread can `munmap` or
    /// `mprotect` a user word at any time, and a plain dereference of it was
    /// then a kernel page fault the kernel halted on -- with this futex's
    /// spin lock held, where containment refuses. The primitives turn that
    /// fault into an error instead.
    ///
    /// On a `libos` build the read goes through the host and a page the host
    /// no longer has reads as zero, which is what `ZX_VMO_OP_DECOMMIT`
    /// promises (`FutexTest.WaitExitRace`; see `kernel_hal::user::try_read_u32`).
    fn read_value(&self) -> ZxResult<i32> {
        // SAFETY: the word is a user address or a live kernel mapping (see
        // `new`/`retarget`); a fault on it is caught by the exception table.
        unsafe { kernel_hal::uaccess::raw::read_u32(self.word_addr()) }
            .map(|v| v as i32)
            .map_err(|_| FUTEX_FAULT)
    }

    /// Read the word with this futex's queue lock (a spin lock) held: never
    /// resolves a fault, so a page that is merely not present yet comes back
    /// as `Err` too. The caller drops its locks, calls
    /// [`fault_in`](Self::fault_in) and retries, as Linux's futex code does
    /// with `pagefault_disable()` around `get_futex_value_locked`.
    fn read_value_locked(&self) -> Result<i32, kernel_hal::uaccess::Fault> {
        // SAFETY: as `read_value`.
        unsafe { kernel_hal::uaccess::raw_nofault::read_u32(self.word_addr()) }.map(|v| v as i32)
    }

    /// Make the word present (and writable, with `write`) with no lock held,
    /// after a `_locked` access failed. `Err` is a real [`FUTEX_FAULT`].
    fn fault_in(&self, write: bool) -> ZxResult {
        let addr = self.word_addr();
        // SAFETY: as `read_value`. An atomic add of zero leaves the word as
        // it is and is a write access on every architecture.
        let r = unsafe {
            if write {
                kernel_hal::uaccess::raw::fetch_add_u32(addr, 0)
            } else {
                kernel_hal::uaccess::raw::read_u32(addr)
            }
        };
        r.map(|_| ()).map_err(|_| FUTEX_FAULT)
    }

    /// Compare-and-swap the word with the queue lock held; see
    /// [`read_value_locked`](Self::read_value_locked).
    fn compare_exchange_locked(
        &self,
        current: i32,
        new: i32,
    ) -> Result<Result<i32, i32>, kernel_hal::uaccess::Fault> {
        // SAFETY: as `read_value`.
        unsafe {
            kernel_hal::uaccess::raw_nofault::cmpxchg_u32(
                self.word_addr(),
                current as u32,
                new as u32,
            )
        }
        .map(|r| r.map(|v| v as i32).map_err(|v| v as i32))
    }

    /// Fast comparison against the futex's current value, without taking the
    /// queue lock or allocating a waiter.
    ///
    /// Used by `FUTEX_WAIT` to short-circuit `EAGAIN` when userspace already
    /// lost the cmpxchg race — the canonical sysbench / pthread mutex hot
    /// path. A `false` result is authoritative; a `true` result must still
    /// be re-checked under the queue lock by the slow path.
    ///
    /// [`FUTEX_FAULT`] when the word is not mapped readable.
    pub fn value_eq(&self, expected: i32) -> ZxResult<bool> {
        Ok(self.read_value()? == expected)
    }

    // ------ Kernel-side word updates (Linux PI futexes) ------
    //
    // Linux's priority-inheritance futex ops (FUTEX_LOCK_PI / UNLOCK_PI /
    // TRYLOCK_PI) differ from every other futex command in that the KERNEL
    // owns the lock word's transitions: it writes the owner TID into the
    // word on acquisition, sets FUTEX_WAITERS while a thread blocks, and
    // clears the word on release. The three helpers below are the only
    // places this object writes the user word; the plain wait/wake API above
    // never does.

    /// Load the current value of the futex word; [`FUTEX_FAULT`] when it
    /// is not mapped readable.
    pub fn load(&self) -> ZxResult<i32> {
        self.read_value()
    }

    /// Compare-and-swap the futex word: `current -> new`. On failure the
    /// value actually found is returned in the inner `Err`; [`FUTEX_FAULT`]
    /// when the word is not mapped writable. No lock is held, so a missing or
    /// copy-on-write page is resolved like any user access.
    pub fn compare_exchange(&self, current: i32, new: i32) -> ZxResult<Result<i32, i32>> {
        // SAFETY: as `read_value`.
        unsafe {
            kernel_hal::uaccess::raw::cmpxchg_u32(self.word_addr(), current as u32, new as u32)
        }
        .map(|r| r.map(|v| v as i32).map_err(|v| v as i32))
        .map_err(|_| FUTEX_FAULT)
    }

    /// Store `with_waiters` into the futex word if at least one waiter is
    /// queued, `without_waiters` otherwise, and report which one happened.
    ///
    /// The queue check and the store happen under the queue lock, so they are
    /// atomic with respect to a waiter's check-and-enqueue in
    /// [`wait`](Futex::wait): either the waiter is already queued (and the
    /// caller wakes it), or its enqueue-time value check sees the stored
    /// value and fails with `BAD_STATE` (so it retries). Without this, an
    /// unlocker could observe an empty queue, a locker enqueue against the
    /// still-owned word, and the unlocker then clear the word — a lost
    /// wakeup. This is `FUTEX_UNLOCK_PI`'s release step.
    ///
    /// Queued waiters that were already cancelled (tombstoned) still count:
    /// the worst case is a stale `with_waiters` value that costs the next
    /// locker one extra kernel round trip, never a lost wakeup.
    ///
    /// [`FUTEX_FAULT`] when the word is not mapped writable. The store is
    /// made with the queue lock held and so never resolves a fault; a page
    /// that is only not present (or copy-on-write) is faulted in with the
    /// lock dropped and the whole step retried.
    pub fn store_by_waiters(&self, with_waiters: i32, without_waiters: i32) -> ZxResult<bool> {
        loop {
            let inner = self.inner.lock();
            let has_waiters = !inner.waiter_queue.is_empty();
            let value = if has_waiters {
                with_waiters
            } else {
                without_waiters
            };
            // SAFETY: as `read_value`.
            match unsafe {
                kernel_hal::uaccess::raw_nofault::write_u32(self.word_addr(), value as u32)
            } {
                Ok(()) => return Ok(has_waiters),
                Err(_) => {
                    drop(inner);
                    self.fault_in(true)?;
                }
            }
        }
    }

    /// Compare-and-swap the futex word `current ->` `with_waiters` if at
    /// least one waiter is queued, `without_waiters` otherwise.
    ///
    /// Like [`store_by_waiters`](Futex::store_by_waiters), the queue check
    /// and the swap happen under the queue lock, so no waiter can enqueue in
    /// between. This is `FUTEX_LOCK_PI` taking a free word: Linux's
    /// `futex_lock_pi_atomic` keeps `FUTEX_WAITERS` only when a waiter is
    /// queued in the kernel (`futex_top_waiter`), and drops it otherwise.
    pub fn compare_exchange_by_waiters(
        &self,
        current: i32,
        with_waiters: i32,
        without_waiters: i32,
    ) -> ZxResult<Result<i32, i32>> {
        loop {
            let inner = self.inner.lock();
            let new = if inner.waiter_queue.is_empty() {
                without_waiters
            } else {
                with_waiters
            };
            match self.compare_exchange_locked(current, new) {
                Ok(r) => return Ok(r),
                Err(_) => {
                    // As `store_by_waiters`: fault in unlocked, retry.
                    drop(inner);
                    self.fault_in(true)?;
                }
            }
        }
    }

    // ------ Advanced APIs on Zircon ------

    /// Get the owner of the futex.
    pub fn owner(&self) -> Option<Arc<Thread>> {
        self.inner.lock().owner.clone()
    }

    /// Whether nobody waits on this futex and nobody owns it, so its
    /// process may forget it (see [`FutexTable`]).
    pub fn is_idle(&self) -> bool {
        let inner = self.inner.lock();
        inner.waiter_queue.is_empty() && inner.owner.is_none()
    }

    /// Wait on a futex.
    ///
    /// This atomically verifies that `value_ptr` still contains the value `current_value`
    /// and sleeps until the futex is made available by a call to [`wake`].
    ///
    /// # SPURIOUS WAKEUPS
    ///
    /// This implementation currently does not generate spurious wakeups.
    ///
    /// # Ownership
    ///
    /// A successful call results in the owner of the futex being set to the
    /// thread referenced by the `new_owner`, or to nothing if it is `None`.
    ///
    /// # Errors
    ///
    /// - `INVALID_ARGS`: One of the following is true
    ///   - `new_owner` is currently a member of the waiters for this.
    ///   - `new_owner` has not been started yet.
    /// - `BAD_STATE`: `current_value` does not match the value at `value_ptr`.
    /// - `TIMED_OUT`: The thread was not woken before deadline passed.
    ///
    /// [`wake`]: Futex::wake
    pub fn wait_with_owner(
        self: &Arc<Self>,
        current_value: i32,
        thread: Option<Arc<Thread>>,
        new_owner: Option<Arc<Thread>>,
    ) -> impl Future<Output = ZxResult> {
        self.wait_masked(current_value, thread, new_owner, FUTEX_MATCH_ANY)
    }

    /// [`wait`](Self::wait) of a thread blocked in `FUTEX_LOCK_PI`. Linux
    /// gives such a waiter a `pi_state`, and the ordinary operations refuse
    /// a word that has one queued (see [`has_pi_waiter`](Self::has_pi_waiter)).
    pub fn wait_pi(self: &Arc<Self>, current_value: i32) -> impl Future<Output = ZxResult> {
        self.wait_kind(current_value, None, None, FUTEX_MATCH_ANY, true)
    }

    /// Whether a thread blocked in `FUTEX_LOCK_PI` ([`wait_pi`](Self::wait_pi))
    /// is queued: `futex_wake`, `futex_requeue` and `futex_wake_op` answer
    /// `EINVAL` for such a word.
    pub fn has_pi_waiter(&self) -> bool {
        self.inner
            .lock()
            .waiter_queue
            .iter()
            .any(|w| w.pi && w.is_live())
    }

    /// Whether the first waiter queued is an ordinary one: `FUTEX_LOCK_PI`,
    /// `FUTEX_TRYLOCK_PI` and `FUTEX_UNLOCK_PI` then answer `EINVAL`
    /// (`attach_to_pi_state` with no `pi_state`).
    pub fn top_waiter_is_ordinary(&self) -> bool {
        self.inner
            .lock()
            .waiter_queue
            .iter()
            .find(|w| w.is_live())
            .is_some_and(|w| !w.pi)
    }

    /// [`wait`](Self::wait) that only a [`wake_bitset`](Self::wake_bitset)
    /// sharing a bit with `bitset` ends (`FUTEX_WAIT_BITSET`), or a plain
    /// [`wake`](Self::wake).
    pub fn wait_bitset(
        self: &Arc<Self>,
        current_value: i32,
        bitset: u32,
    ) -> impl Future<Output = ZxResult> {
        self.wait_masked(current_value, None, None, bitset)
    }

    fn wait_masked(
        self: &Arc<Self>,
        current_value: i32,
        thread: Option<Arc<Thread>>,
        new_owner: Option<Arc<Thread>>,
        bitset: u32,
    ) -> impl Future<Output = ZxResult> {
        self.wait_kind(current_value, thread, new_owner, bitset, false)
    }

    fn wait_kind(
        self: &Arc<Self>,
        current_value: i32,
        thread: Option<Arc<Thread>>,
        new_owner: Option<Arc<Thread>>,
        bitset: u32,
        pi: bool,
    ) -> impl Future<Output = ZxResult> {
        #[must_use = "wait does nothing unless polled/`await`-ed"]
        struct FutexFuture {
            waiter: Arc<Waiter>,
            current_value: i32,
            new_owner: Option<Arc<Thread>>,
        }
        impl Future for FutexFuture {
            type Output = ZxResult;

            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                loop {
                    if let Some(ready) = self.poll_once(cx) {
                        return ready;
                    }
                }
            }
        }
        impl FutexFuture {
            /// One attempt at [`poll`](Future::poll); `None` asks for another,
            /// after the futex word was faulted in with every lock dropped.
            fn poll_once(&self, cx: &mut Context<'_>) -> Option<Poll<ZxResult>> {
                let mut inner = self.waiter.inner.lock();
                // check wakeup
                if inner.woken {
                    inner.reported = true;
                    // set new owner on success
                    inner.futex.inner.lock().set_owner(self.new_owner.clone());
                    return Some(Poll::Ready(Ok(())));
                }
                // first time?
                if inner.waker.is_none() {
                    let futex = inner.futex.clone();
                    let mut futex_inner = futex.inner.lock();
                    // Check the value while holding the futex queue lock: a
                    // concurrent FUTEX_WAKE pops waiters under the same lock,
                    // so the check-and-enqueue is atomic with respect to it.
                    // Checking the value before taking the lock allowed a wake
                    // to slip in between the check and the enqueue, leaving
                    // the waiter asleep forever (lost wakeup), which hung
                    // pthread barriers/condvars (e.g. sysbench startup).
                    //
                    // Read without resolving a fault: both locks are spin
                    // locks. A word whose page is not present is faulted in
                    // with them dropped and the poll starts over (nothing has
                    // been queued yet); one that is not mapped at all ends
                    // the wait with FUTEX_FAULT (Linux: EFAULT).
                    let value = match futex.read_value_locked() {
                        Ok(value) => value,
                        Err(_) => {
                            drop(futex_inner);
                            drop(inner);
                            if let Err(e) = futex.fault_in(false) {
                                return Some(Poll::Ready(Err(e)));
                            }
                            return None;
                        }
                    };
                    if value != self.current_value {
                        return Some(Poll::Ready(Err(ZxError::BAD_STATE)));
                    }
                    // check new owner
                    if !futex_inner.is_valid_new_owner(&self.new_owner) {
                        return Some(Poll::Ready(Err(ZxError::INVALID_ARGS)));
                    }
                    inner.waker.replace(cx.waker().clone());
                    futex_inner.waiter_queue.push_back(self.waiter.clone());
                } else if inner
                    .waker
                    .as_ref()
                    .is_some_and(|waker| !waker.will_wake(cx.waker()))
                {
                    // Already queued, and re-polled with a DIFFERENT waker.
                    // `Future::poll` only promises to wake the waker of the
                    // MOST RECENT poll, so keeping the first one is a lost
                    // wakeup: the waiter then sleeps to its deadline, or for
                    // good when it has none.
                    inner.waker = Some(cx.waker().clone());
                }
                Some(Poll::Pending)
            }
        }
        // The FutexFuture will be dropped when the thread is no longer waiting
        // if we wake without be woken, remove myself from the waiter_queue
        impl Drop for FutexFuture {
            fn drop(&mut self) {
                let mut inner = self.waiter.inner.lock();
                if inner.woken && !inner.reported && inner.waker.is_none() {
                    // A wake counted this waiter, and the wait ended (timeout,
                    // signal, kill) before a poll reported it. Linux answers 0
                    // there, so the wake is never lost; this future can no
                    // longer answer, so the wake goes to the next waiter
                    // instead. Without it, the unlocker of a mutex whose one
                    // woken waiter timed out leaves the others asleep behind
                    // a free lock. After the waiter lock: `wake` takes the
                    // futex lock and then other waiters' locks.
                    let futex = inner.futex.clone();
                    drop(inner);
                    futex.wake(1);
                    return;
                }
                if !inner.woken {
                    // Tombstone the waiter: if a concurrent wake/requeue
                    // already popped it from the queue (so the search below
                    // misses), its wake() must report "already consumed".
                    inner.woken = true;
                    let futex = inner.futex.clone();
                    let queue = &mut futex.inner.lock().waiter_queue;
                    if let Some(pos) = queue.iter().position(|x| Arc::ptr_eq(x, &self.waiter)) {
                        // Nobody cares about the order of queue, so just remove faster
                        queue.swap_remove_back(pos);
                    }
                }
            }
        }
        FutexFuture {
            waiter: Arc::new(Waiter {
                thread,
                bitset,
                pi,
                inner: Mutex::new(WaiterInner {
                    waker: None,
                    woken: false,
                    reported: false,
                    futex: self.clone(),
                }),
            }),
            current_value,
            new_owner,
        }
    }

    /// Wake exactly one thread from the futex wait queue.
    ///
    /// If there is at least one thread to wake, the owner of the futex will
    /// be set to the thread which was woken. Otherwise, the futex will have
    /// no owner.
    ///
    /// # Ownership
    ///
    /// If there is at least one thread to wake, the owner of the futex will be
    /// set to the thread which was woken. Otherwise, the futex will have no owner.
    pub fn wake_single_owner(&self) {
        // Pop the waiter and set the new owner under one lock acquire
        // (pre-compute the next owner from the popped waiter's thread).
        // The actual wake happens after the lock is released to preserve the
        // futex.inner -> waiter.inner ordering ban.
        //
        // A popped waiter may be a tombstone: cancelled or timed out, yet
        // still queued because the `FutexFuture` that owned it searched its
        // previous queue after a `requeue` had already moved it (see the
        // retarget comment there). A tombstone is not "a thread to wake", so
        // it may neither become the owner nor strand the live waiter behind
        // it -- keep going, exactly as `wake` does.
        loop {
            let waiter = {
                let mut inner = self.inner.lock();
                let w = inner.waiter_queue.pop_front();
                let new_owner = w.as_ref().and_then(|w| w.thread.clone());
                inner.set_owner(new_owner);
                w
            };
            match waiter {
                // Woken for real: the owner installed above is its thread.
                Some(waiter) if waiter.wake() => return,
                // Tombstoned: owns nothing and wakes nothing. Next.
                Some(_) => continue,
                // Queue drained: the lock above left the futex unowned.
                None => return,
            }
        }
    }

    /// Requeuing is a generalization of waking.
    ///
    /// First, verifies that the value in `current_value` matches the value of the futex,
    /// and if not reports `ZxError::BAD_STATE`. After waking `wake_count` threads,
    /// `requeue_count` threads are moved from the original futex's wait queue to the
    /// wait queue corresponding to another `requeue_futex`.
    ///
    /// This requeueing behavior may be used to avoid thundering herds on wake.
    ///
    /// Returns how many waiters were woken plus how many were moved, which is
    /// the number `FUTEX_REQUEUE`/`FUTEX_CMP_REQUEUE` answer with on Linux.
    ///
    /// # Ownership
    ///
    /// The owner of this futex is set to nothing, regardless of the wake count.
    /// The owner of the `requeue_futex` is set to the thread `new_requeue_owner`.
    ///
    /// # Errors
    ///
    /// - `BAD_STATE`: `check_value` was asked for and `current_value` does not
    ///   match the value of this futex (Linux answers `EAGAIN`).
    /// - `INVALID_ARGS`: `new_requeue_owner` is one of the waiters, so it would
    ///   come out owning a futex it is itself blocked on.
    pub fn requeue(
        &self,
        current_value: i32,
        wake_count: usize,
        requeue_count: usize,
        requeue_futex: &Arc<Futex>,
        new_requeue_owner: Option<Arc<Thread>>,
        check_value: bool,
    ) -> ZxResult<usize> {
        // Locks are taken in address order below so that two concurrent
        // requeues with swapped futexes cannot deadlock (ABBA) -- and first
        // of all the degenerate case where both are the SAME futex, which no
        // ordering can save.
        let this = self as *const Futex;
        let that = Arc::as_ptr(requeue_futex);
        if this == that {
            // A futex requeued onto itself. Zircon rejects it one layer up
            // (`zx_futex_requeue` answers INVALID_ARGS when `value_ptr` and
            // `requeue_ptr` are the same futex), so this is the Linux side:
            // there it is legal, and since moving waiters from a queue to
            // itself changes nothing, all that is left is the wake half.
            //
            // What Linux does NOT skip is the comparison. `futex_requeue`
            // (kernel/futex/requeue.c) reads the word under the bucket lock
            // before touching a single waiter and answers EAGAIN when it no
            // longer matches, whether or not the two addresses are equal --
            // `double_lock_hb` exists precisely so the same-bucket case goes
            // through the identical path. Returning `Ok` and waking anyway,
            // which is what this branch used to do, tells a condvar
            // broadcast it won a race it had lost and wakes the sleepers it
            // was supposed to leave alone.
            {
                // Under the queue lock, for the same reason the two-futex
                // path below checks there: it must not race a waiter's
                // check-and-enqueue. `wake` takes the lock again afterwards;
                // a waiter that slips in between is merely woken too, which
                // the API allows, whereas one skipped would be lost.
                //
                // Without resolving a fault under the lock: see
                // `read_value_locked`.
                if check_value {
                    loop {
                        let queue = self.inner.lock();
                        match self.read_value_locked() {
                            Ok(value) if value != current_value => return Err(ZxError::BAD_STATE),
                            Ok(_) => break,
                            Err(_) => {
                                drop(queue);
                                self.fault_in(false)?;
                            }
                        }
                    }
                }
            }
            // Linux counts the waiters it "moves" onto the same queue as
            // well: `futex_requeue` answers woken plus requeued, and a
            // requeue of two waiters onto their own word is 2, not 0
            // (gVisor `RequeueCountsWaiters`). Those that stay are counted
            // up to `requeue_count`, the live ones only. `requeue` wakes
            // none for a 0, where `wake` wakes nobody too.
            let woken = if wake_count == 0 {
                0
            } else {
                self.wake(wake_count)
            };
            let staying = self
                .inner
                .lock()
                .waiter_queue
                .iter()
                .filter(|w| !w.is_tombstone_unlocked())
                .count();
            return Ok(woken + staying.min(requeue_count));
        }
        let mut to_wake = alloc::vec::Vec::new();
        let mut to_requeue = alloc::vec::Vec::new();
        {
            // Hold BOTH queue locks while moving waiters: if a waiter is
            // popped from this queue but not yet visible on the target one,
            // a concurrent FUTEX_WAKE on the target (e.g. a mutex unlock
            // racing musl's condvar unlock_requeue) finds an empty queue and
            // the wakeup is lost — threads then stall until a timeout.
            let (mut inner, mut new_inner);
            loop {
                let (a, b);
                if (this as usize) <= (that as usize) {
                    a = self.inner.lock();
                    b = requeue_futex.inner.lock();
                } else {
                    b = requeue_futex.inner.lock();
                    a = self.inner.lock();
                }
                if check_value {
                    // check value (under the queue lock, like FUTEX_WAIT
                    // does), without resolving a fault there: on one, drop
                    // both locks, fault the word in and start over. Nothing
                    // has moved yet.
                    match self.read_value_locked() {
                        Ok(value) if value != current_value => return Err(ZxError::BAD_STATE),
                        Ok(_) => {}
                        Err(_) => {
                            drop(a);
                            drop(b);
                            self.fault_in(false)?;
                            continue;
                        }
                    }
                }
                inner = a;
                new_inner = b;
                break;
            }
            // A thread may not own a futex it is itself blocked on: that is
            // what `wait_with_owner` already refuses through the very same
            // helper, and `zx_futex_requeue` documents the rule for
            // `new_requeue_owner` too. Asked of BOTH queues -- a waiter of
            // this futex is one requeue away from waiting on the other one --
            // and before anything moves, so a rejected call leaves every
            // waiter exactly where it was.
            if !inner.is_valid_new_owner(&new_requeue_owner)
                || !new_inner.is_valid_new_owner(&new_requeue_owner)
            {
                return Err(ZxError::INVALID_ARGS);
            }
            // Peel live wake targets *before* choosing whom to requeue.
            // Popping `wake_count` slots blindly then topping up after the
            // move steals waiters that should have been requeued (or fails
            // to wake anyone when the leading slots were tombstones and
            // everything live had already been moved).
            while to_wake.len() < wake_count {
                match inner.waiter_queue.pop_front() {
                    Some(waiter) if waiter.is_tombstone_unlocked() => continue,
                    Some(waiter) => to_wake.push(waiter),
                    None => break,
                }
            }
            let requeue_count = requeue_count.min(inner.waiter_queue.len());
            for waiter in inner.waiter_queue.drain(..requeue_count) {
                new_inner.waiter_queue.push_back(waiter.clone());
                to_requeue.push(waiter);
            }
            inner.set_owner(None);
            new_inner.set_owner(new_requeue_owner);
        }
        // Retarget waiters after releasing the queue locks (`reset_futex`
        // takes the waiter lock; taking it under futex.inner would invert
        // the poll/Drop lock order). A waiter cancelled in this window
        // searches its old queue, misses, and stays tombstoned on the new
        // queue, where wake() skips it without consuming a count.
        let requeued = to_requeue.len();
        for waiter in to_requeue {
            waiter.reset_futex(requeue_futex.clone());
        }
        // Deliver wakeups last, with no futex lock held. No post-requeue
        // top-up: remaining source waiters were deliberately left alone,
        // and requeued ones now live on the target queue.
        let mut woken = 0;
        let mut missed = 0;
        for waiter in to_wake {
            if waiter.wake() {
                woken += 1;
            } else {
                missed += 1;
            }
        }
        // A waiter picked above can turn out to be gone: `is_tombstone_unlocked`
        // reads a contended waiter lock as live, and the holder may be its
        // `FutexFuture::drop` (timeout, signal) blocked on our queue lock,
        // which then tombstones it. Its wake was asked for and must reach a
        // live waiter: one still on this queue first, else one that was just
        // moved -- that one was counted as requeued, and waking it instead
        // leaves the sum `woken + requeued` unchanged.
        while missed > 0 {
            missed -= 1;
            if self.wake_one_keeping_owner() {
                woken += 1;
            } else if requeued > 0 && requeue_futex.wake_one_keeping_owner() {
                // Counted once already, among the moved.
            } else {
                break;
            }
        }
        Ok(woken + requeued)
    }

    /// Wake the first live waiter, leaving the owner alone. `requeue`'s
    /// top-up: `wake(1)` would also clear the owner the requeue just set.
    fn wake_one_keeping_owner(&self) -> bool {
        loop {
            let waiter = self.inner.lock().waiter_queue.pop_front();
            match waiter {
                Some(w) if w.wake() => return true,
                Some(_) => continue,
                None => return false,
            }
        }
    }
}

impl FutexInner {
    fn is_valid_new_owner(&self, new_owner: &Option<Arc<Thread>>) -> bool {
        // TODO: check whether the thread has been started yet
        if let Some(new_owner) = &new_owner {
            if self
                .waiter_queue
                .iter()
                .filter_map(|waiter| waiter.thread.as_ref())
                .any(|thread| Arc::ptr_eq(thread, new_owner))
            {
                return false;
            }
        }
        true
    }

    fn set_owner(&mut self, owner: Option<Arc<Thread>>) {
        // TODO: change the priority of owner thread
        self.owner = owner;
    }
}

/// The futexes of one process, keyed by the address of their word.
///
/// A futex is only worth remembering while someone waits on it, owns it, or
/// holds it: userspace names a futex by any aligned word it likes (a mutex
/// on the stack, one in a freed block, or every word of the address space in
/// a loop), and a table that kept every one for the life of the process was
/// kernel heap that only exit gave back. Inserting past the threshold sweeps
/// the entries nobody references and nobody waits on; the threshold then
/// doubles from what survived, so a sweep costs amortized constant time.
#[derive(Default)]
pub struct FutexTable {
    map: hashbrown::HashMap<usize, Arc<Futex>>,
    sweep_at: usize,
}

/// The table sweeps no earlier than this many entries.
const FUTEX_TABLE_MIN_SWEEP: usize = 64;

impl FutexTable {
    /// The futex of the word at `addr`, made with `create` if the table has
    /// none.
    ///
    /// The swept entries go into `swept` instead of being dropped here, and the
    /// caller must let that vector go **with the table's lock released**. This
    /// table lives inside a process's `inner`, so a `retain` that dropped them
    /// in place ran their `Drop` under that spin lock -- and dropping the last
    /// `Arc<Futex>` drops its waiter queue and its owner: a `Waker`'s vtable,
    /// the oneshot send in `ExceptionObject::drop`, and a `Thread` whose `proc`
    /// field is a strong `Arc` back to that very process. This is the hot path
    /// (every futex wait and wake goes through it) and the sweep fires every
    /// time the table passes its threshold, so it is the likeliest of the
    /// family to actually be reached.
    pub fn get_or_create(
        &mut self,
        addr: usize,
        create: impl FnOnce() -> Arc<Futex>,
        swept: &mut Vec<Arc<Futex>>,
    ) -> Arc<Futex> {
        if let Some(futex) = self.map.get(&addr) {
            return futex.clone();
        }
        if self.map.len() >= self.sweep_at.max(FUTEX_TABLE_MIN_SWEEP) {
            self.map.retain(|_, futex| {
                if Arc::strong_count(futex) > 1 || !futex.is_idle() {
                    true
                } else {
                    swept.push(futex.clone());
                    false
                }
            });
            self.sweep_at = (self.map.len() * 2).max(FUTEX_TABLE_MIN_SWEEP);
        }
        let futex = create();
        self.map.insert(addr, futex.clone());
        futex
    }

    /// `get_or_create` with the swept futexes let go right here.
    ///
    /// Only for callers that hold no lock -- the tests below. In a process the
    /// table lives inside `inner`, so the sweep has to hand them out; see
    /// `get_or_create`.
    pub fn get_or_create_dropping_swept(
        &mut self,
        addr: usize,
        create: impl FnOnce() -> Arc<Futex>,
    ) -> Arc<Futex> {
        let mut swept = Vec::new();
        let futex = self.get_or_create(addr, create, &mut swept);
        drop(swept);
        futex
    }

    /// Forget every futex.
    pub fn clear(&mut self) {
        self.map.clear();
    }

    /// How many futexes the table remembers right now.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the table remembers no futex.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

struct Waiter {
    /// The thread waiting on the futex.
    thread: Option<Arc<Thread>>,
    /// The `FUTEX_WAIT_BITSET` mask: only a [`Futex::wake_bitset`] whose mask
    /// shares a bit with it wakes this waiter. [`FUTEX_MATCH_ANY`] for every
    /// other wait; a plain [`Futex::wake`] wakes any waiter.
    bitset: u32,
    /// A `FUTEX_LOCK_PI` waiter ([`Futex::wait_pi`]).
    pi: bool,
    inner: Mutex<WaiterInner>,
}

/// `FUTEX_BITSET_MATCH_ANY`: the mask of a wait that names none.
pub const FUTEX_MATCH_ANY: u32 = u32::MAX;

struct WaiterInner {
    /// The waker of waiting future. `None` indicates first poll.
    waker: Option<Waker>,
    woken: bool,
    /// A poll answered `Ready(Ok)` for the wake. A future dropped woken but
    /// not reported hands its wake on; see `FutexFuture::drop`.
    reported: bool,
    futex: Arc<Futex>,
}

impl Waiter {
    /// Not a tombstone: not yet woken nor cancelled. Asked with the futex
    /// lock held, which comes before a waiter's lock everywhere but in a
    /// waiter's own poll, so only tried: a waiter whose lock is busy is
    /// being polled or woken and counts as there.
    fn is_live(&self) -> bool {
        self.inner.try_lock().is_none_or(|i| !i.woken)
    }

    /// Wake up the waiting thread.
    ///
    /// Returns `false` if the waiter was already woken or cancelled (its
    /// future dropped, e.g. on timeout), in which case it must not consume
    /// a wake count. The waker is invoked after releasing the waiter lock.
    fn wake(&self) -> bool {
        let waker = {
            let mut inner = self.inner.lock();
            if inner.woken {
                return false;
            }
            inner.woken = true;
            inner.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
            true
        } else {
            false
        }
    }

    /// Peek whether this waiter is already cancelled/woken, without blocking.
    ///
    /// Used under a futex queue lock where taking `waiter.inner` for real
    /// would invert the poll/Drop order. A contested lock is treated as
    /// live so a waiter mid-poll is not skipped.
    fn is_tombstone_unlocked(&self) -> bool {
        match self.inner.try_lock() {
            Some(inner) => inner.woken,
            None => false,
        }
    }

    /// Reset futex on requeue.
    fn reset_futex(&self, futex: Arc<Futex>) {
        self.inner.lock().futex = futex;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::{Job, Process};
    use alloc::boxed::Box;
    use alloc::vec::Vec;
    use core::time::Duration;
    use futures::task::{waker, ArcWake};

    /// A futex over a freshly leaked word, so every test owns its own value
    /// instead of sharing one `static` with the next one.
    fn futex_with(value: i32) -> Arc<Futex> {
        Futex::new(Box::leak(Box::new(AtomicI32::new(value))))
    }

    /// A waker that only counts, so a test can ask "was THIS waiter woken?"
    /// rather than "did somebody wake".
    struct Counter(AtomicUsize);

    impl Counter {
        fn count(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl ArcWake for Counter {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A waiter blocked on `futex`, queued by polling its future once by hand.
    ///
    /// Driving the future instead of spawning a task is what makes these
    /// tests exact: the queue is in a known state at every line, there is no
    /// sleep to tune, and dropping the returned future is a cancellation with
    /// no race in it. Hold on to the future -- dropping it cancels the wait.
    #[allow(clippy::type_complexity)]
    fn queue_waiter(
        futex: &Arc<Futex>,
        value: i32,
        thread: Option<Arc<Thread>>,
    ) -> (Pin<Box<dyn Future<Output = ZxResult>>>, Arc<Counter>) {
        let counter = Arc::new(Counter(AtomicUsize::new(0)));
        let mut future: Pin<Box<dyn Future<Output = ZxResult>>> =
            Box::pin(futex.wait_with_owner(value, thread, None));
        let waker = waker(counter.clone());
        assert_eq!(
            future.as_mut().poll(&mut Context::from_waker(&waker)),
            Poll::Pending,
            "the waiter should be on the queue now"
        );
        (future, counter)
    }

    /// gVisor `RequeueCountsWaiters`: two waiters requeued onto their own
    /// word, none woken, are both counted, and both stay queued.
    #[test]
    fn a_requeue_onto_the_same_word_counts_the_waiters_it_keeps() {
        let futex = futex_with(0);
        let waiters: Vec<_> = (0..2).map(|_| queue_waiter(&futex, 0, None)).collect();
        assert_eq!(futex.requeue(0, 0, 7, &futex, None, false), Ok(2));
        assert_eq!(
            waiters[0].1.count() + waiters[1].1.count(),
            0,
            "one was woken"
        );
        assert_eq!(futex.inner.lock().waiter_queue.len(), 2);
        assert_eq!(futex.requeue(0, 0, 1, &futex, None, false), Ok(1));
    }

    /// `FUTEX_WAKE_BITSET` wakes only the waiters whose mask shares a bit
    /// with its own, in order, and leaves the others queued; a plain wake
    /// still wakes any of them (gVisor `WaitBitset_WakeBitsetNoMatch`).
    #[test]
    fn a_bitset_wake_wakes_only_the_waiters_whose_mask_it_shares() {
        let futex = futex_with(1);
        let masked = |bits: u32| {
            let counter = Arc::new(Counter(AtomicUsize::new(0)));
            let mut future: Pin<Box<dyn Future<Output = ZxResult>>> =
                Box::pin(futex.wait_bitset(1, bits));
            let waker = waker(counter.clone());
            assert_eq!(
                future.as_mut().poll(&mut Context::from_waker(&waker)),
                Poll::Pending
            );
            (future, counter)
        };
        let a = masked(0b0100_0001);
        let b = masked(0b0000_0010);
        let c = masked(0b0000_0001);
        assert_eq!(futex.wake_bitset(5, 0b0010_1000), 0, "no bit in common");
        assert_eq!(futex.inner.lock().waiter_queue.len(), 3);
        assert_eq!(futex.wake_bitset(1, 0b0000_0001), 1);
        assert_eq!(
            (a.1.count(), b.1.count(), c.1.count()),
            (1, 0, 0),
            "in order"
        );
        assert_eq!(futex.wake_bitset(5, 0b0000_0001), 1);
        assert_eq!((a.1.count(), b.1.count(), c.1.count()), (1, 0, 1));
        assert_eq!(
            futex.wake_bitset(5, FUTEX_MATCH_ANY),
            1,
            "match-any is a plain wake"
        );
        assert_eq!(b.1.count(), 1);
        drop((a, b, c));
        let d = masked(0b1000);
        assert_eq!(futex.wake(1), 1, "a plain wake wakes a masked waiter");
        assert_eq!(d.1.count(), 1);
    }

    /// A cancelled waiter still sitting on a queue.
    ///
    /// This state is reachable for real: `requeue` retargets waiters AFTER
    /// releasing the queue locks, so one cancelled inside that window looks
    /// for itself on the queue it has just left, misses, and stays behind on
    /// the new one -- which is exactly what the comment there says. Building
    /// it by hand is the same state without the race.
    fn enqueue_tombstone(futex: &Arc<Futex>, thread: Option<Arc<Thread>>) {
        let waiter = Arc::new(Waiter {
            thread,
            bitset: FUTEX_MATCH_ANY,
            pi: false,
            inner: Mutex::new(WaiterInner {
                waker: None,
                woken: true,
                reported: false,
                futex: futex.clone(),
            }),
        });
        futex.inner.lock().waiter_queue.push_back(waiter);
    }

    /// Two threads of one throwaway process, to hang futex ownership on.
    fn two_threads() -> (Arc<Thread>, Arc<Thread>) {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        (
            Thread::create(&proc, "one").expect("failed to create thread"),
            Thread::create(&proc, "two").expect("failed to create thread"),
        )
    }

    #[async_std::test]
    async fn wait() {
        static VALUE: AtomicI32 = AtomicI32::new(1);
        let futex = Futex::new(&VALUE);

        let count = futex.wake(1);
        assert_eq!(count, 0);

        // inconsistent value should fail.
        assert_eq!(futex.wait(0).await, Err(ZxError::BAD_STATE));

        // spawn a new task to wake me up.
        {
            let futex = futex.clone();
            async_std::task::spawn(async move {
                async_std::task::sleep(Duration::from_millis(10)).await;
                VALUE.store(2, Ordering::SeqCst);
                let count = futex.wake(1);
                assert_eq!(count, 1);
            });
        }
        // wait for wake.
        futex.wait(1).await.unwrap();
        assert_eq!(VALUE.load(Ordering::SeqCst), 2);
        assert_eq!(futex.wake(1), 0);
    }

    #[async_std::test]
    async fn requeue() {
        static VALUE: AtomicI32 = AtomicI32::new(1);
        let futex = Futex::new(&VALUE);
        static REQUEUE_VALUE: AtomicI32 = AtomicI32::new(100);
        let requeue_futex = Futex::new(&REQUEUE_VALUE);

        let count = futex.wake(1);
        assert_eq!(count, 0);

        // inconsistent value should fail.
        assert_eq!(futex.wait(0).await, Err(ZxError::BAD_STATE));

        // spawn a new task to wait
        {
            let futex = futex.clone();
            async_std::task::spawn(async move {
                futex.wait(1).await.unwrap();
            });
        }
        // spawn a new task to requeue.
        {
            let futex = futex.clone();
            async_std::task::spawn(async move {
                async_std::task::sleep(Duration::from_millis(10)).await;
                VALUE.store(2, Ordering::SeqCst);

                let waiters = futex.inner.lock().waiter_queue.clone();
                assert_eq!(waiters.len(), 2);

                // inconsistent value should fail.
                assert_eq!(
                    futex.requeue(1, 1, 1, &requeue_futex, None, true),
                    Err(ZxError::BAD_STATE)
                );
                assert!(futex.requeue(2, 1, 1, &requeue_futex, None, true).is_ok());
                // 1 waiter waken, 1 waiter moved into `requeue_futex`.
                assert_eq!(futex.inner.lock().waiter_queue.len(), 0);
                assert_eq!(requeue_futex.inner.lock().waiter_queue.len(), 1);
                assert!(Arc::ptr_eq(
                    &requeue_futex.inner.lock().waiter_queue[0],
                    &waiters[1]
                ));
                // wake the requeued waiter.
                assert_eq!(requeue_futex.wake(1), 1);
            });
        }
        // wait for wake.
        futex.wait(1).await.unwrap();
        assert_eq!(VALUE.load(Ordering::SeqCst), 2);
    }

    #[async_std::test]
    async fn owner() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");

        static VALUE: AtomicI32 = AtomicI32::new(1);
        let futex = proc.get_futex(&VALUE);
        assert!(futex.owner().is_none());
        futex.inner.lock().set_owner(Some(thread.clone()));

        {
            let futex = futex.clone();
            let thread = thread.clone();
            async_std::task::spawn(async move {
                futex
                    .wait_with_owner(1, Some(thread.clone()), Some(thread))
                    .await
                    .unwrap();
            });
        }
        async_std::task::sleep(Duration::from_millis(10)).await;
        assert_eq!(
            futex
                .wait_with_owner(1, Some(thread.clone()), Some(thread.clone()))
                .await
                .unwrap_err(),
            ZxError::INVALID_ARGS
        );

        futex.inner.lock().set_owner(None);
        futex.wake_single_owner();
        assert!(Arc::ptr_eq(&futex.owner().unwrap(), &thread));
        assert_eq!(futex.wake(1), 0);
    }

    /// The Linux PI-futex word helpers: CAS acquisition, and the unlock-side
    /// store that must agree with the wait queue under the queue lock.
    #[async_std::test]
    async fn pi_word_helpers() {
        const WAITERS: i32 = 0x8000_0000_u32 as i32;
        static VALUE: AtomicI32 = AtomicI32::new(0);
        let futex = Futex::new(&VALUE);

        // Uncontended acquire: 0 -> tid, exactly what musl's
        // pthread_mutexattr_setprotocol(PTHREAD_PRIO_INHERIT) probe needs.
        assert_eq!(futex.load().unwrap(), 0);
        assert_eq!(futex.compare_exchange(0, 7).unwrap(), Ok(0));
        assert_eq!(futex.load().unwrap(), 7);
        // A stale expectation fails and reports the real value.
        assert_eq!(futex.compare_exchange(0, 9).unwrap(), Err(7));

        // Unlock with nobody queued clears the word entirely.
        assert!(!futex.store_by_waiters(WAITERS, 0).unwrap());
        assert_eq!(futex.load().unwrap(), 0);

        // A blocked locker: owner 7 again, waiter publishes FUTEX_WAITERS and
        // sleeps on the contended value.
        assert_eq!(futex.compare_exchange(0, 7).unwrap(), Ok(0));
        assert_eq!(futex.compare_exchange(7, 7 | WAITERS).unwrap(), Ok(7));
        let waiter = {
            let futex = futex.clone();
            async_std::task::spawn(async move { futex.wait(7 | WAITERS).await })
        };
        async_std::task::sleep(Duration::from_millis(10)).await;
        // Unlock with a waiter queued: the word keeps FUTEX_WAITERS with owner
        // 0 (so the woken locker's CAS takes it and later unlocks still enter
        // the kernel), and the caller is told to wake somebody.
        assert!(futex.store_by_waiters(WAITERS, 0).unwrap());
        assert_eq!(futex.load().unwrap(), WAITERS);
        assert_eq!(futex.wake(1), 1);
        waiter.await.unwrap();
        // The woken locker takes the free word, preserving the flag bit.
        assert_eq!(
            futex.compare_exchange(WAITERS, 8 | WAITERS).unwrap(),
            Ok(WAITERS)
        );
        assert_eq!(futex.load().unwrap() & 0x3fff_ffff, 8);
    }
    /// `zx_futex_wake` clears the owner "regardless of the wake count", zero
    /// included -- and a zero wake must not disturb the queue.
    /// A signal ending a `FUTEX_WAIT` races a `FUTEX_WAKE` that may already
    /// have won: `Waiter::wake` takes the wake count and marks the waiter
    /// before the future is polled again. `sys_futex` polls its future ONE
    /// more time before answering EINTR, and this is the invariant that poll
    /// rests on -- a waiter woken while nobody was looking reports the wake
    /// on the next poll, whoever schedules it. Dropping the future instead
    /// tombstones the waiter, and the `pthread_cond_signal` that had already
    /// been counted against it would be lost for good.
    #[test]
    fn a_wake_taken_before_the_poll_is_still_reported_by_it() {
        let futex = futex_with(1);
        let (mut future, counter) = queue_waiter(&futex, 1, None);

        assert_eq!(futex.wake(1), 1, "the wake found a live waiter");
        assert_eq!(counter.count(), 1);
        assert!(futex.inner.lock().waiter_queue.is_empty());

        // Poll from a DIFFERENT waker, the way the interrupted wait does:
        // the signal's task is what drives the future the last time.
        let other = Arc::new(Counter(AtomicUsize::new(0)));
        let waker = waker(other);
        assert_eq!(
            future.as_mut().poll(&mut Context::from_waker(&waker)),
            Poll::Ready(Ok(())),
            "the wake is still there for the next poll, not lost with it"
        );
    }

    /// The same race when nobody polls again: a timeout, a kill, or a
    /// signal whose last poll came just before the wake. The future is
    /// dropped woken and unreported, so it hands the wake to the next waiter
    /// rather than eating it.
    #[test]
    fn a_wake_dropped_unreported_goes_to_the_next_waiter() {
        let futex = futex_with(1);
        let (first, first_counter) = queue_waiter(&futex, 1, None);
        let (mut second, second_counter) = queue_waiter(&futex, 1, None);

        assert_eq!(futex.wake(1), 1);
        assert_eq!(first_counter.count(), 1, "the wake went to the first");
        assert_eq!(second_counter.count(), 0);

        drop(first);
        assert_eq!(
            second_counter.count(),
            1,
            "the first waiter ended without reporting its wake: the second gets it"
        );
        let waker = waker(second_counter.clone());
        assert_eq!(
            second.as_mut().poll(&mut Context::from_waker(&waker)),
            Poll::Ready(Ok(()))
        );
        assert!(futex.is_idle());
    }

    /// A wake that WAS reported is not handed on: that would wake two
    /// threads for one `FUTEX_WAKE`.
    #[test]
    fn a_reported_wake_is_not_handed_on() {
        let futex = futex_with(1);
        let (mut first, first_counter) = queue_waiter(&futex, 1, None);
        let (_second, second_counter) = queue_waiter(&futex, 1, None);

        assert_eq!(futex.wake(1), 1);
        let waker = waker(first_counter);
        assert_eq!(
            first.as_mut().poll(&mut Context::from_waker(&waker)),
            Poll::Ready(Ok(()))
        );
        drop(first);
        assert_eq!(second_counter.count(), 0, "the second sleeps on");
    }

    /// A cancelled waiter that nobody woke hands nothing on either.
    #[test]
    fn a_cancel_with_no_wake_wakes_nobody() {
        let futex = futex_with(1);
        let (first, _) = queue_waiter(&futex, 1, None);
        let (_second, second_counter) = queue_waiter(&futex, 1, None);
        drop(first);
        assert_eq!(second_counter.count(), 0);
        assert_eq!(futex.inner.lock().waiter_queue.len(), 1);
    }

    #[test]
    fn a_wake_of_zero_clears_the_owner_and_touches_nobody() {
        let (thread, _) = two_threads();
        let futex = futex_with(1);
        let (_waiter, counter) = queue_waiter(&futex, 1, None);
        futex.inner.lock().set_owner(Some(thread));

        assert_eq!(futex.wake(0), 0);
        assert!(futex.owner().is_none());
        assert_eq!(counter.count(), 0);
        assert_eq!(futex.inner.lock().waiter_queue.len(), 1);
    }

    /// A wake takes exactly the batch it was asked for and leaves the rest.
    #[test]
    fn a_wake_takes_exactly_the_batch_it_was_asked_for() {
        let futex = futex_with(1);
        let waiters: Vec<_> = (0..4).map(|_| queue_waiter(&futex, 1, None)).collect();
        let (owner, _) = two_threads();
        futex.inner.lock().set_owner(Some(owner));

        assert_eq!(futex.wake(2), 2);
        // "The owner of the futex is set to nothing, regardless of the wake
        // count" -- on this path as much as on the other two.
        assert!(futex.owner().is_none());
        assert_eq!(waiters[0].1.count(), 1);
        assert_eq!(waiters[1].1.count(), 1);
        assert_eq!(waiters[2].1.count(), 0);
        assert_eq!(waiters[3].1.count(), 0);
        assert_eq!(futex.inner.lock().waiter_queue.len(), 2);
    }

    /// The condvar broadcast: `INT_MAX` waiters asked for, however many are
    /// there woken, once each, and the queue left empty.
    #[test]
    fn waking_more_than_are_queued_drains_the_queue_once() {
        let futex = futex_with(1);
        let waiters: Vec<_> = (0..3).map(|_| queue_waiter(&futex, 1, None)).collect();

        assert_eq!(futex.wake(i32::MAX as usize), 3);
        for (_, counter) in &waiters {
            assert_eq!(counter.count(), 1);
        }
        assert_eq!(futex.wake(i32::MAX as usize), 0);
        for (_, counter) in &waiters {
            assert_eq!(counter.count(), 1);
        }
    }

    /// Cancelling a wait (the timed-out `FUTEX_WAIT`) takes the waiter off
    /// the queue, so it neither gets woken nor eats somebody else's wake.
    #[test]
    fn a_cancelled_wait_leaves_the_queue() {
        let futex = futex_with(1);
        let (waiter, counter) = queue_waiter(&futex, 1, None);
        assert_eq!(futex.inner.lock().waiter_queue.len(), 1);

        drop(waiter);
        assert_eq!(futex.inner.lock().waiter_queue.len(), 0);
        assert_eq!(futex.wake(1), 0);
        assert_eq!(counter.count(), 0);
    }

    /// Wake-one over a tombstone: it must not report "one woken" for a waiter
    /// that is not there any more, nor leave the live one asleep behind it.
    #[test]
    fn a_tombstone_does_not_consume_a_wake_of_one() {
        let futex = futex_with(1);
        enqueue_tombstone(&futex, None);
        let (_waiter, counter) = queue_waiter(&futex, 1, None);

        assert_eq!(futex.wake(1), 1);
        assert_eq!(counter.count(), 1);
        assert_eq!(futex.inner.lock().waiter_queue.len(), 0);

        // And a queue of nothing but tombstones is an empty queue: it wakes
        // nobody and says so, rather than reporting the one it discarded.
        enqueue_tombstone(&futex, None);
        enqueue_tombstone(&futex, None);
        assert_eq!(futex.wake(1), 0);
        assert_eq!(futex.inner.lock().waiter_queue.len(), 0);
    }

    /// The same for the batch path, where the top-up loop has to go back to
    /// the queue for as many live waiters as the tombstones displaced.
    #[test]
    fn a_tombstone_does_not_consume_a_wake_in_a_batch() {
        let futex = futex_with(1);
        enqueue_tombstone(&futex, None);
        let (_first, first) = queue_waiter(&futex, 1, None);
        enqueue_tombstone(&futex, None);
        let (_second, second) = queue_waiter(&futex, 1, None);

        assert_eq!(futex.wake(2), 2);
        assert_eq!(first.count(), 1);
        assert_eq!(second.count(), 1);
    }

    /// `zx_futex_wake_single_owner` says the owner becomes "the thread which
    /// was woken". A tombstone at the head of the queue is nobody's thread:
    /// handing it the futex left the live waiter asleep AND named a cancelled
    /// thread as owner of a lock it was no longer waiting for.
    #[test]
    fn wake_single_owner_skips_a_tombstone_and_owns_the_thread_it_woke() {
        let (gone, live) = two_threads();
        let futex = futex_with(1);
        enqueue_tombstone(&futex, Some(gone.clone()));
        let (_waiter, counter) = queue_waiter(&futex, 1, Some(live.clone()));

        futex.wake_single_owner();
        assert_eq!(counter.count(), 1, "the live waiter is the one to wake");
        let owner = futex.owner().expect("the woken thread owns the futex");
        assert!(Arc::ptr_eq(&owner, &live));
        assert!(!Arc::ptr_eq(&owner, &gone));
    }

    /// "Otherwise, the futex will have no owner": a queue of nothing but
    /// tombstones is an empty queue.
    #[test]
    fn wake_single_owner_over_an_empty_queue_leaves_no_owner() {
        let (gone, previous) = two_threads();
        let futex = futex_with(1);
        futex.inner.lock().set_owner(Some(previous));
        enqueue_tombstone(&futex, Some(gone));

        futex.wake_single_owner();
        assert!(futex.owner().is_none());

        futex.wake_single_owner();
        assert!(futex.owner().is_none());
    }

    /// A futex requeued onto ITSELF. Zircon rejects it one layer up, so this
    /// is the Linux path, where it is legal -- `FUTEX_CMP_REQUEUE` with
    /// `uaddr1 == uaddr2`. Linux still reads the word first and answers
    /// EAGAIN when it moved; this branch used to return success and wake the
    /// sleepers anyway, telling a broadcast it had won a race it lost.
    #[test]
    fn requeueing_a_futex_onto_itself_still_checks_the_value() {
        let futex = futex_with(1);
        let (_waiter, counter) = queue_waiter(&futex, 1, None);

        assert_eq!(
            futex.requeue(99, 1, 1, &futex, None, true),
            Err(ZxError::BAD_STATE)
        );
        assert_eq!(counter.count(), 0, "nobody may be woken on a mismatch");
        assert_eq!(futex.inner.lock().waiter_queue.len(), 1);

        // With the value it was told, the same call is an ordinary wake.
        assert_eq!(futex.requeue(1, 1, 1, &futex, None, true), Ok(1));
        assert_eq!(counter.count(), 1);
        assert_eq!(futex.inner.lock().waiter_queue.len(), 0);
    }

    /// `FUTEX_REQUEUE` (no `CMP_`) passes no value to compare, and then the
    /// self-requeue is a plain wake whatever the word says -- answered, as
    /// Linux answers it, with the woken plus the ones it "moved" onto the
    /// same queue: 2 woken and 1 of the 1 left.
    #[test]
    fn requeueing_a_futex_onto_itself_unchecked_is_a_plain_wake() {
        let futex = futex_with(1);
        let waiters: Vec<_> = (0..3).map(|_| queue_waiter(&futex, 1, None)).collect();

        assert_eq!(futex.requeue(99, 2, 1, &futex, None, false), Ok(3));
        assert_eq!(waiters[0].1.count(), 1);
        assert_eq!(waiters[1].1.count(), 1);
        assert_eq!(waiters[2].1.count(), 0);
        assert_eq!(futex.inner.lock().waiter_queue.len(), 1);
    }

    /// Linux answers a requeue with how many it woke plus how many it moved.
    /// Answering zero told every caller that the broadcast reached nobody.
    #[test]
    fn requeue_answers_how_many_it_woke_and_how_many_it_moved() {
        let source = futex_with(1);
        let target = futex_with(2);
        let waiters: Vec<_> = (0..4).map(|_| queue_waiter(&source, 1, None)).collect();
        let (owner, next_owner) = two_threads();
        source.inner.lock().set_owner(Some(owner));

        assert_eq!(
            source.requeue(1, 1, 2, &target, Some(next_owner.clone()), true),
            Ok(3)
        );
        assert_eq!(waiters[0].1.count(), 1, "the first is woken");
        assert_eq!(source.inner.lock().waiter_queue.len(), 1);
        assert_eq!(target.inner.lock().waiter_queue.len(), 2);
        // "The owner of this futex is set to nothing, regardless of the wake
        // count. The owner of the `requeue_futex` is set to the thread
        // `new_requeue_owner`."
        assert!(source.owner().is_none());
        assert!(Arc::ptr_eq(&target.owner().unwrap(), &next_owner));

        // The two that moved are woken by the target now, not by the source.
        assert_eq!(source.wake(2), 1);
        assert_eq!(waiters[1].1.count(), 0);
        assert_eq!(target.wake(2), 2);
        assert_eq!(waiters[1].1.count(), 1);
        assert_eq!(waiters[2].1.count(), 1);
    }

    /// A waiter that was moved belongs to the queue it was moved TO, so
    /// cancelling it has to take it off that one. Leaving it on the old
    /// futex's queue would strand a tombstone on the new one for good.
    #[test]
    fn a_cancelled_wait_leaves_the_queue_it_was_moved_to() {
        let source = futex_with(1);
        let target = futex_with(2);
        let (waiter, counter) = queue_waiter(&source, 1, None);

        assert_eq!(source.requeue(1, 0, 1, &target, None, true), Ok(1));
        assert_eq!(target.inner.lock().waiter_queue.len(), 1);

        drop(waiter);
        assert_eq!(target.inner.lock().waiter_queue.len(), 0);
        assert_eq!(target.wake(1), 0);
        assert_eq!(counter.count(), 0);
    }

    /// Asking to move more than are queued moves what there is.
    #[test]
    fn requeue_moves_no_more_than_are_queued() {
        let source = futex_with(1);
        let target = futex_with(2);
        let _waiters: Vec<_> = (0..2).map(|_| queue_waiter(&source, 1, None)).collect();

        assert_eq!(
            source.requeue(1, 0, i32::MAX as usize, &target, None, true),
            Ok(2)
        );
        assert_eq!(source.inner.lock().waiter_queue.len(), 0);
        assert_eq!(target.inner.lock().waiter_queue.len(), 2);
    }

    /// A leading tombstone must not consume the wake budget before requeue
    /// chooses whom to move — otherwise the live waiter is requeued (or left
    /// stranded) and nobody is woken.
    #[test]
    fn requeue_skips_tombstones_before_choosing_whom_to_move() {
        let source = futex_with(1);
        let target = futex_with(2);
        enqueue_tombstone(&source, None);
        let waiters: Vec<_> = (0..2).map(|_| queue_waiter(&source, 1, None)).collect();

        assert_eq!(source.requeue(1, 1, 1, &target, None, true), Ok(2));
        assert_eq!(waiters[0].1.count(), 1, "the first live waiter is woken");
        assert_eq!(waiters[1].1.count(), 0, "the second is moved, not woken");
        assert_eq!(source.inner.lock().waiter_queue.len(), 0);
        assert_eq!(target.inner.lock().waiter_queue.len(), 1);
    }

    /// A waiter `requeue` picks to wake while its own `FutexFuture::drop`
    /// holds its lock (so `is_tombstone_unlocked` calls it live) and then
    /// tombstones it. Run once per `requeue_count`: with the next live waiter
    /// left on the source queue, and with it already moved to the target.
    fn a_wake_picked_from_a_waiter_cancelled_meanwhile_reaches_the_next(requeue_count: usize) {
        let source = futex_with(1);
        let target = futex_with(2);
        let cancelled_counter = Arc::new(Counter(AtomicUsize::new(0)));
        let cancelled = Arc::new(Waiter {
            thread: None,
            bitset: FUTEX_MATCH_ANY,
            pi: false,
            inner: Mutex::new(WaiterInner {
                waker: Some(waker(cancelled_counter.clone())),
                woken: false,
                reported: false,
                futex: source.clone(),
            }),
        });
        source
            .inner
            .lock()
            .waiter_queue
            .push_back(cancelled.clone());
        let (_live, live) = queue_waiter(&source, 1, None);

        // The other side of the race, as `FutexFuture::drop` runs it: the
        // waiter lock held while the requeue picks, then the tombstone.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let dropper = {
            let (cancelled, source) = (cancelled.clone(), source.clone());
            std::thread::spawn(move || {
                let mut inner = cancelled.inner.lock();
                locked_tx.send(()).unwrap();
                // Popped under the queue lock, so once the queue is short
                // the requeue has released it and chosen.
                while source.inner.lock().waiter_queue.len() == 2 {
                    std::thread::yield_now();
                }
                inner.woken = true;
                inner.waker = None;
            })
        };
        locked_rx.recv().unwrap();
        assert_eq!(
            source.requeue(1, 1, requeue_count, &target, None, true),
            Ok(1)
        );
        dropper.join().unwrap();
        assert_eq!(cancelled_counter.count(), 0);
        assert_eq!(live.count(), 1, "the wake reaches the live waiter");
        assert_eq!(source.inner.lock().waiter_queue.len(), 0);
        assert_eq!(target.inner.lock().waiter_queue.len(), 0);
    }

    #[test]
    fn a_wake_picked_from_a_waiter_cancelled_meanwhile_reaches_one_left_behind() {
        a_wake_picked_from_a_waiter_cancelled_meanwhile_reaches_the_next(0);
    }

    #[test]
    fn a_wake_picked_from_a_waiter_cancelled_meanwhile_reaches_one_moved() {
        a_wake_picked_from_a_waiter_cancelled_meanwhile_reaches_the_next(1);
    }

    /// Same shape with a requeue count that would have swallowed every live
    /// waiter under the old pop-then-top-up path.
    #[test]
    fn requeue_still_wakes_when_tombstones_lead_and_the_rest_would_move() {
        let source = futex_with(1);
        let target = futex_with(2);
        enqueue_tombstone(&source, None);
        enqueue_tombstone(&source, None);
        let waiters: Vec<_> = (0..2).map(|_| queue_waiter(&source, 1, None)).collect();

        assert_eq!(source.requeue(1, 1, 2, &target, None, true), Ok(2));
        assert_eq!(waiters[0].1.count(), 1);
        assert_eq!(waiters[1].1.count(), 0);
        assert_eq!(target.inner.lock().waiter_queue.len(), 1);
        assert_eq!(source.inner.lock().waiter_queue.len(), 0);
    }

    /// A thread may not come out owning a futex it is itself blocked on.
    /// `wait_with_owner` has always refused it; the requeue side set the new
    /// owner without ever asking.
    #[test]
    fn a_waiter_cannot_be_made_the_owner_of_the_futex_it_waits_on() {
        let (blocked, _) = two_threads();
        let source = futex_with(1);
        let target = futex_with(2);
        let (_on_target, on_target) = queue_waiter(&target, 2, Some(blocked.clone()));
        let (_moving, moving) = queue_waiter(&source, 1, None);

        assert_eq!(
            source.requeue(1, 0, 1, &target, Some(blocked.clone()), true),
            Err(ZxError::INVALID_ARGS)
        );
        // And a rejected call leaves every waiter where it was.
        assert_eq!(source.inner.lock().waiter_queue.len(), 1);
        assert_eq!(target.inner.lock().waiter_queue.len(), 1);
        assert!(target.owner().is_none());
        assert_eq!(on_target.count(), 0);
        assert_eq!(moving.count(), 0);

        // Waiting on the SOURCE and on nothing else is the same answer: it is
        // one requeue away from waiting on the target.
        let (waiting, elsewhere) = two_threads();
        let other_source = futex_with(1);
        let other_target = futex_with(2);
        let (_on_source, _) = queue_waiter(&other_source, 1, Some(waiting.clone()));
        assert_eq!(
            other_source.requeue(1, 0, 1, &other_target, Some(waiting), true),
            Err(ZxError::INVALID_ARGS)
        );
        assert_eq!(other_source.inner.lock().waiter_queue.len(), 1);
        assert_eq!(other_target.inner.lock().waiter_queue.len(), 0);
        assert!(other_target.owner().is_none());

        // Any other thread is a fine owner, and then the move happens.
        assert_eq!(
            other_source.requeue(1, 0, 1, &other_target, Some(elsewhere.clone()), true),
            Ok(1)
        );
        assert_eq!(other_target.inner.lock().waiter_queue.len(), 1);
        assert!(Arc::ptr_eq(&other_target.owner().unwrap(), &elsewhere));
    }

    /// The two-futex path compares the value too, and a call it refuses must
    /// not have moved or woken anybody on the way to refusing.
    #[test]
    fn a_requeue_whose_value_moved_leaves_both_queues_alone() {
        let source = futex_with(1);
        let target = futex_with(2);
        let waiters: Vec<_> = (0..2).map(|_| queue_waiter(&source, 1, None)).collect();
        let (owner, _) = two_threads();
        source.inner.lock().set_owner(Some(owner.clone()));

        assert_eq!(
            source.requeue(99, 1, 1, &target, None, true),
            Err(ZxError::BAD_STATE)
        );
        assert_eq!(waiters[0].1.count(), 0);
        assert_eq!(waiters[1].1.count(), 0);
        assert_eq!(source.inner.lock().waiter_queue.len(), 2);
        assert_eq!(target.inner.lock().waiter_queue.len(), 0);
        assert!(Arc::ptr_eq(&source.owner().unwrap(), &owner));
    }

    /// A thread already waiting on the futex cannot be named its owner by a
    /// second waiter: it would come out owning a lock it is itself blocked on.
    /// The test that has covered this since always AWAITS the answer, so with
    /// the check gone it waits for ever instead of failing; polling by hand
    /// turns that into a failure with a name on it.
    #[test]
    fn a_waiter_cannot_be_named_the_owner_by_a_second_wait() {
        let (blocked, other) = two_threads();
        let futex = futex_with(1);
        let (_first, _) = queue_waiter(&futex, 1, Some(blocked.clone()));

        let counter = Arc::new(Counter(AtomicUsize::new(0)));
        let waker = waker(counter);
        let mut second = Box::pin(futex.wait_with_owner(1, Some(other.clone()), Some(blocked)));
        assert_eq!(
            second.as_mut().poll(&mut Context::from_waker(&waker)),
            Poll::Ready(Err(ZxError::INVALID_ARGS))
        );
        // Refused before queueing: the second waiter never joined.
        assert_eq!(futex.inner.lock().waiter_queue.len(), 1);

        // Somebody who is not on the queue is a fine owner, and then the wait
        // goes through.
        let mut third = Box::pin(futex.wait_with_owner(1, None, Some(other)));
        assert_eq!(
            third.as_mut().poll(&mut Context::from_waker(&waker)),
            Poll::Pending
        );
        assert_eq!(futex.inner.lock().waiter_queue.len(), 2);
    }

    /// `Future::poll` only promises to wake the waker of the LAST poll. A
    /// waiter that keeps the first one wakes a task that is no longer
    /// listening, and the one that is sleeps on.
    #[test]
    fn a_re_poll_with_a_new_waker_wakes_the_new_one() {
        let futex = futex_with(1);
        let stale = Arc::new(Counter(AtomicUsize::new(0)));
        let fresh = Arc::new(Counter(AtomicUsize::new(0)));
        let (stale_waker, fresh_waker) = (waker(stale.clone()), waker(fresh.clone()));
        let mut future = Box::pin(futex.wait(1));

        assert_eq!(
            future.as_mut().poll(&mut Context::from_waker(&stale_waker)),
            Poll::Pending
        );
        assert_eq!(
            future.as_mut().poll(&mut Context::from_waker(&fresh_waker)),
            Poll::Pending
        );
        // Still one waiter, not two.
        assert_eq!(futex.inner.lock().waiter_queue.len(), 1);

        assert_eq!(futex.wake(1), 1);
        assert_eq!(stale.count(), 0, "the stale waker wakes nobody useful");
        assert_eq!(fresh.count(), 1);
        assert_eq!(
            future.as_mut().poll(&mut Context::from_waker(&fresh_waker)),
            Poll::Ready(Ok(()))
        );
    }

    /// `FUTEX_UNLOCK_PI`'s release step counts a tombstone as a waiter on
    /// purpose: the worst case is one extra kernel round trip for the next
    /// locker, while missing a real waiter would be a lost wakeup.
    #[test]
    fn store_by_waiters_counts_a_tombstone() {
        const WAITERS: i32 = 0x8000_0000_u32 as i32;
        let futex = futex_with(7);

        assert!(!futex.store_by_waiters(WAITERS, 0).unwrap());
        assert_eq!(futex.load().unwrap(), 0);

        enqueue_tombstone(&futex, None);
        assert!(futex.store_by_waiters(WAITERS, 0).unwrap());
        assert_eq!(futex.load().unwrap(), WAITERS);
    }

    /// The `FUTEX_WAIT` fast path must agree with the check the enqueue does
    /// under the queue lock, in both directions.
    #[test]
    fn value_eq_agrees_with_the_queued_check() {
        let futex = futex_with(1);
        assert!(futex.value_eq(1).unwrap());
        assert!(!futex.value_eq(2).unwrap());

        let counter = Arc::new(Counter(AtomicUsize::new(0)));
        let waker = waker(counter);
        let mut mismatch = Box::pin(futex.wait(2));
        assert_eq!(
            mismatch.as_mut().poll(&mut Context::from_waker(&waker)),
            Poll::Ready(Err(ZxError::BAD_STATE))
        );
        assert_eq!(futex.inner.lock().waiter_queue.len(), 0);
    }

    /// Every distinct word a process ever named used to stay in its table
    /// until exit. Ten thousand idle futexes, each dropped as soon as it was
    /// made, leave a table no bigger than one sweep's worth.
    #[test]
    fn a_table_forgets_the_futexes_nobody_holds_waits_on_or_owns() {
        let mut table = FutexTable::default();
        let words: &'static [AtomicI32] =
            Box::leak((0..10_000).map(|_| AtomicI32::new(0)).collect());
        for word in words {
            drop(
                table.get_or_create_dropping_swept(word as *const _ as usize, || Futex::new(word)),
            );
        }
        assert!(
            table.len() <= FUTEX_TABLE_MIN_SWEEP,
            "{} idle futexes are still remembered",
            table.len()
        );
        let first = table
            .get_or_create_dropping_swept(words[0].as_ptr() as usize, || Futex::new(&words[0]));
        let again = table
            .get_or_create_dropping_swept(words[0].as_ptr() as usize, || Futex::new(&words[0]));
        assert!(
            Arc::ptr_eq(&first, &again),
            "a futex someone holds is the one the next call gets"
        );
    }

    /// WHEN the sweep fires, which the test above does not measure: it
    /// asserts only that the table ends up no bigger than one sweep's worth,
    /// and a table that sweeps on every single insert satisfies that too.
    /// Here the size is checked after every insert, so the threshold is
    /// measured from both sides -- it sweeps when the table REACHES it, and
    /// the next threshold is the one computed from what survived, not the
    /// floor of a `min` that would sweep again two inserts later.
    #[test]
    fn the_table_sweeps_when_it_reaches_its_threshold_and_not_a_moment_before() {
        let mut table = FutexTable::default();
        let words: &'static [AtomicI32] = Box::leak(
            (0..3 * FUTEX_TABLE_MIN_SWEEP)
                .map(|_| AtomicI32::new(0))
                .collect(),
        );
        let key = |w: &AtomicI32| w as *const _ as usize;

        // Every futex here is idle and let go at once, so a sweep keeps none
        // of them and its effect on the size is unmistakable.
        for (n, word) in words.iter().enumerate().take(FUTEX_TABLE_MIN_SWEEP) {
            drop(table.get_or_create_dropping_swept(key(word), || Futex::new(word)));
            assert_eq!(
                table.len(),
                n + 1,
                "the table swept at {} entries, below its threshold of {}",
                n + 1,
                FUTEX_TABLE_MIN_SWEEP,
            );
        }

        // The call that finds the table AT the threshold sweeps it first, and
        // then inserts: one entry left, not one more than the threshold.
        let crossing = &words[FUTEX_TABLE_MIN_SWEEP];
        drop(table.get_or_create_dropping_swept(key(crossing), || Futex::new(crossing)));
        assert_eq!(
            table.len(),
            1,
            "the table did not sweep on reaching {} entries",
            FUTEX_TABLE_MIN_SWEEP,
        );

        // Nothing survived, so the new threshold is the floor again -- not
        // twice the single entry that is left.
        for n in 1..FUTEX_TABLE_MIN_SWEEP {
            let word = &words[FUTEX_TABLE_MIN_SWEEP + n];
            drop(table.get_or_create_dropping_swept(key(word), || Futex::new(word)));
            assert_eq!(
                table.len(),
                n + 1,
                "the table swept again at {} entries, below the floor",
                n + 1,
            );
        }
    }

    /// A sweep keeps the futexes that still matter: one a caller holds, one
    /// with a waiter on its queue, and one a thread owns with nobody
    /// waiting. An idle one is replaced by a fresh object after the sweep.
    #[test]
    fn a_sweep_keeps_the_held_the_waited_on_and_the_owned() {
        let proc = Process::create(&Job::root(), "futex-table").unwrap();
        let thread = Thread::create(&proc, "owner").unwrap();
        let mut table = FutexTable::default();
        let word = |v| -> &'static AtomicI32 { Box::leak(Box::new(AtomicI32::new(v))) };
        let key = |w: &'static AtomicI32| w as *const _ as usize;

        let held_word = word(0);
        let held = table.get_or_create_dropping_swept(key(held_word), || Futex::new(held_word));

        let waited_word = word(0);
        let waited_id = {
            let futex =
                table.get_or_create_dropping_swept(key(waited_word), || Futex::new(waited_word));
            futex.id()
        };
        let (_waiting, _) = queue_waiter(
            &table.get_or_create_dropping_swept(key(waited_word), || unreachable!()),
            0,
            None,
        );

        let owned_word = word(0);
        let owned_id = {
            let futex =
                table.get_or_create_dropping_swept(key(owned_word), || Futex::new(owned_word));
            futex.inner.lock().set_owner(Some(thread.clone()));
            futex.id()
        };

        let idle_word = word(0);
        let idle_id = table
            .get_or_create_dropping_swept(key(idle_word), || Futex::new(idle_word))
            .id();

        let filler: &'static [AtomicI32] = Box::leak(
            (0..10 * FUTEX_TABLE_MIN_SWEEP)
                .map(|_| AtomicI32::new(0))
                .collect(),
        );
        for w in filler {
            drop(table.get_or_create_dropping_swept(key(w), || Futex::new(w)));
        }

        assert!(Arc::ptr_eq(
            &held,
            &table.get_or_create_dropping_swept(key(held_word), || unreachable!())
        ));
        assert_eq!(
            table
                .get_or_create_dropping_swept(key(waited_word), || unreachable!())
                .id(),
            waited_id,
            "a futex with a waiter keeps its queue"
        );
        assert_eq!(
            table
                .get_or_create_dropping_swept(key(owned_word), || unreachable!())
                .id(),
            owned_id,
            "a futex a thread owns keeps its owner"
        );
        assert_ne!(
            table
                .get_or_create_dropping_swept(key(idle_word), || Futex::new(idle_word))
                .id(),
            idle_id,
            "the idle one was swept"
        );
    }

    // ------ A word that faults (kernel_hal::uaccess) ------
    //
    // The fault is injected (`kernel_hal::uaccess::testing`): on bare metal it
    // is a sibling thread's `munmap`/`mprotect` between the syscall's check
    // and the access, which a host test cannot stage. `inject(n, r)` makes the
    // next `n` lock-held (`_nofault`) accesses and the next `r` resolving ones
    // of this thread fault.

    use kernel_hal::uaccess::testing::inject;

    #[test]
    fn a_wait_whose_word_is_not_present_under_the_lock_faults_it_in_and_queues() {
        let futex = futex_with(4);
        inject(1, 0);
        let (_w, _c) = queue_waiter(&futex, 4, None);
        inject(0, 0);
        assert_eq!(futex.inner.lock().waiter_queue.len(), 1);
    }

    #[test]
    fn a_wait_on_a_word_that_is_gone_is_a_fault_and_queues_nothing() {
        let futex = futex_with(4);
        inject(1, 1);
        let counter = Arc::new(Counter(AtomicUsize::new(0)));
        let mut future = Box::pin(futex.wait(4));
        let waker = waker(counter);
        assert_eq!(
            future.as_mut().poll(&mut Context::from_waker(&waker)),
            Poll::Ready(Err(FUTEX_FAULT))
        );
        inject(0, 0);
        assert!(futex.inner.lock().waiter_queue.is_empty());
    }

    #[test]
    fn the_unlocked_accessors_answer_futex_fault() {
        let futex = futex_with(9);
        inject(0, 1);
        assert_eq!(futex.load(), Err(FUTEX_FAULT));
        inject(0, 1);
        assert_eq!(futex.value_eq(9), Err(FUTEX_FAULT));
        inject(0, 1);
        assert_eq!(futex.compare_exchange(9, 1), Err(FUTEX_FAULT));
        inject(0, 0);
        assert_eq!(futex.load(), Ok(9), "a faulted CAS stores nothing");
        assert_eq!(futex.debug_peek().0, Some(9));
    }

    #[test]
    fn the_locked_stores_retry_after_faulting_the_word_in() {
        let futex = futex_with(3);
        inject(1, 0);
        assert_eq!(futex.store_by_waiters(WAITERS_BIT, 0), Ok(false));
        assert_eq!(futex.load(), Ok(0));
        inject(1, 0);
        assert_eq!(futex.compare_exchange_by_waiters(0, 5, 6), Ok(Ok(0)));
        assert_eq!(futex.load(), Ok(6));
        // And a word that stays unmapped is a fault, with nothing written.
        inject(1, 1);
        assert_eq!(futex.store_by_waiters(WAITERS_BIT, 0), Err(FUTEX_FAULT));
        inject(1, 1);
        assert_eq!(futex.compare_exchange_by_waiters(6, 5, 7), Err(FUTEX_FAULT));
        inject(0, 0);
        assert_eq!(futex.load(), Ok(6));
    }

    const WAITERS_BIT: i32 = i32::MIN;

    #[test]
    fn a_checked_requeue_retries_or_faults_and_moves_nobody() {
        let from = futex_with(1);
        let to = futex_with(0);
        let (_w, _c) = queue_waiter(&from, 1, None);
        inject(1, 1);
        assert_eq!(
            from.requeue(1, 0, 1, &to, None, true),
            Err(FUTEX_FAULT),
            "an unmapped word answers EFAULT"
        );
        inject(0, 0);
        assert_eq!(from.inner.lock().waiter_queue.len(), 1, "nobody moved");
        assert!(to.inner.lock().waiter_queue.is_empty());
        // The same futex on both sides takes its own path.
        inject(1, 1);
        assert_eq!(from.requeue(1, 1, 0, &from, None, true), Err(FUTEX_FAULT));
        inject(0, 0);
        assert_eq!(from.inner.lock().waiter_queue.len(), 1, "nobody woken");
        // A word only not present is faulted in and the requeue goes ahead.
        inject(1, 0);
        assert_eq!(from.requeue(1, 0, 1, &to, None, true), Ok(1));
        inject(0, 0);
        assert_eq!(to.inner.lock().waiter_queue.len(), 1);
    }
}
