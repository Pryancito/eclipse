//! What a dying thread does with the robust locks it still holds, and which
//! queue it wakes.
//!
//! A robust lock exists for one situation: its owner dies holding it and
//! somebody else is waiting, typically in ANOTHER process, on a
//! `PTHREAD_PROCESS_SHARED` mutex in a `MAP_SHARED` page. Linux marks the
//! word `FUTEX_OWNER_DIED` and wakes the waiter with shared flags
//! (`handle_futex_death`), so the waiter's `pthread_mutex_lock` returns
//! `EOWNERDEAD` instead of sleeping forever.
//!
//! The wake used to go to the dead thread's PER-PROCESS futex table, which is
//! not where a waiter without `FUTEX_PRIVATE_FLAG` on a shared page sleeps:
//! that one is on the shared futex keyed by object and offset. The word was
//! marked and the waiter never woke.
//!
//! The walk is driven here through [`release_robust_locks_of`], which takes a
//! plain `Thread`; [`CurrentThreadExt::release_robust_locks`] is that call on
//! the current thread, and the run loop makes it on every way a thread dies.
//!
//! The same death in a **32-bit** thread --- where every word of the list is
//! four bytes wide --- is in `linux-syscall`'s `compat32::robust::tests`, and
//! not here: a 32-bit list's pointers have to fit in a `u32`, so it cannot
//! live at a host heap address like the ones below, and reading it needs the
//! process's own low page to be the current address space. That harness
//! (`on_a_thread`) is over there.

extern crate std;

use super::*;
use crate::process::{LinuxProcess, ProcessExt};
use alloc::boxed::Box;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicU32, AtomicUsize};
use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

/// The bits of a robust lock word (`<linux/futex.h>`).
const FUTEX_WAITERS: u32 = 0x8000_0000;
const FUTEX_OWNER_DIED: u32 = 0x4000_0000;

/// Where the pieces of the list sit, as byte offsets from its head: the head
/// itself (`next`, `futex_offset`, `list_op_pending`), one node, and the lock
/// word `FUTEX_OFFSET` bytes past that node.
const NODE: usize = 0x40;
const FUTEX_OFFSET: usize = 0x10;
const WORD: usize = NODE + FUTEX_OFFSET;

fn noop_waker() -> Waker {
    fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(core::ptr::null(), &VTABLE)
    }
    fn nop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, nop, nop, nop);
    unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) }
}

fn a_linux_process(name: &str) -> Arc<Process> {
    Process::create_with_ext(&ROOT_JOB, name, LinuxProcess::new(RamFS::new(), 0)).unwrap()
}

/// Lay out a robust list holding one lock owned by `tid` with a waiter
/// recorded on it, and register it on `thread`.
///
/// The list is written at `at` and its pointers name `seen_at`, the address
/// the thread itself sees it at: the two differ for a shared page, which the
/// test writes through the frame and the thread reads through its mapping.
///
/// # Safety
/// `at..at + WORD + 4` must be writable memory of this test.
unsafe fn hold_one_robust_lock(thread: &Thread, at: usize, seen_at: usize, tid: u32) {
    let word = |off: usize| &*((at + off) as *const AtomicUsize);
    // The head: `next` points at the node, and nothing is pending.
    word(0).store(seen_at + NODE, Ordering::SeqCst);
    word(8).store(FUTEX_OFFSET, Ordering::SeqCst);
    word(16).store(0, Ordering::SeqCst);
    // The node: the last one, so its `next` comes back to the head.
    word(NODE).store(seen_at, Ordering::SeqCst);
    let lock = &*((at + WORD) as *const AtomicU32);
    lock.store(tid | FUTEX_WAITERS, Ordering::SeqCst);
    thread.set_robust_list(seen_at.into(), core::mem::size_of::<RobustList>());
}

fn lock_word(base: usize) -> u32 {
    unsafe { (*((base + WORD) as *const AtomicU32)).load(Ordering::SeqCst) }
}

#[test]
fn a_shared_lock_wakes_the_queue_a_shared_waiter_sleeps_on() {
    let _serialised = shared_futex::serialised_for_test();
    let owner = a_linux_process("robust-shared");
    let dying = Thread::create_linux(&owner).unwrap();
    let tid = dying.id() as u32;

    // One `MAP_SHARED | MAP_ANONYMOUS` page holding the list and the lock,
    // the way a `PTHREAD_PROCESS_SHARED` robust mutex lives.
    let vmar = owner.vmar();
    let (_vmo, user, frame) = shared_futex::map_shared_page_for_test(&vmar);
    unsafe { hold_one_robust_lock(&dying, frame, user, tid) };

    // A `FUTEX_WAIT` without the private flag on that word -- glibc's for
    // every robust mutex, musl's for a process-shared one -- sleeps here,
    // and so does one from any other process that maps the page.
    let queue = shared_futex::shared_futex_at(&vmar, user + WORD)
        .expect("a word in a shared page has a shared futex");
    let mut wait = Box::pin(queue.wait((tid | FUTEX_WAITERS) as i32));
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(Pin::new(&mut wait).poll(&mut cx).is_pending());

    release_robust_locks_of(&dying);

    assert_eq!(
        lock_word(frame),
        FUTEX_WAITERS | FUTEX_OWNER_DIED,
        "the word is marked the way the libcs read it: owner gone, waiter kept"
    );
    assert!(
        matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Ready(Ok(()))),
        "the waiter was never woken: the wake went to a queue it was not on, \
         and its `pthread_mutex_lock` sleeps forever"
    );
    // See `map_shared_page_for_test` for why the mapping is never undone.
    core::mem::forget(owner);
}

/// A PI robust mutex that is NOT process-shared but sits in a `MAP_SHARED`
/// page: its waiters' `FUTEX_LOCK_PI | FUTEX_PRIVATE_FLAG` sleeps on the
/// per-process table, while the death wakes with shared flags, which pick
/// the shared futex for that page. Linux hands the lock over through its
/// pi_state whatever the flags were; without one, the wake went to a queue
/// the waiter was not on and its lock call slept forever.
#[test]
fn a_pi_lock_in_shared_memory_wakes_a_private_pi_waiter() {
    let _serialised = shared_futex::serialised_for_test();
    let owner = a_linux_process("robust-pi-private");
    let dying = Thread::create_linux(&owner).unwrap();
    let tid = dying.id() as u32;

    let vmar = owner.vmar();
    let (_vmo, user, frame) = shared_futex::map_shared_page_for_test(&vmar);
    unsafe { hold_one_robust_lock(&dying, frame, user, tid) };
    // Bit 0 of the pointer that names the entry: a PI lock.
    unsafe { (*(frame as *const AtomicUsize)).store(user + NODE + 1, Ordering::SeqCst) };

    // Where `sys_futex` puts a waiter that passed FUTEX_PRIVATE_FLAG.
    let queue = owner.linux().get_futex(user + WORD).unwrap();
    assert!(
        !Arc::ptr_eq(
            &queue,
            &shared_futex::shared_futex_at(&vmar, user + WORD).unwrap()
        ),
        "the two flags name two different queues for this word"
    );
    let mut wait = Box::pin(queue.wait((tid | FUTEX_WAITERS) as i32));
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(Pin::new(&mut wait).poll(&mut cx).is_pending());

    release_robust_locks_of(&dying);

    assert_eq!(lock_word(frame), FUTEX_WAITERS | FUTEX_OWNER_DIED);
    assert!(
        matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Ready(Ok(()))),
        "the private PI waiter was never woken: its FUTEX_LOCK_PI sleeps \
         for the life of the process"
    );
    // See `map_shared_page_for_test` for why the mapping is never undone.
    core::mem::forget(owner);
}

#[test]
fn a_private_lock_still_wakes_the_process_own_queue() {
    let owner = a_linux_process("robust-private");
    let dying = Thread::create_linux(&owner).unwrap();
    let tid = dying.id() as u32;
    // Memory no shared object backs: the per-process table is its home.
    let base = Box::leak(Box::new([0usize; 16])).as_ptr() as usize;
    unsafe { hold_one_robust_lock(&dying, base, base, tid) };

    let queue = owner.linux().get_futex(base + WORD).unwrap();
    let mut wait = Box::pin(queue.wait((tid | FUTEX_WAITERS) as i32));
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(Pin::new(&mut wait).poll(&mut cx).is_pending());

    release_robust_locks_of(&dying);

    assert_eq!(lock_word(base), FUTEX_WAITERS | FUTEX_OWNER_DIED);
    assert!(
        matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Ready(Ok(()))),
        "a lock no other process can see is woken on the process's own table"
    );
}

#[test]
fn the_list_is_released_once_however_many_death_paths_reach_it() {
    let owner = a_linux_process("robust-once");
    let dying = Thread::create_linux(&owner).unwrap();
    let tid = dying.id() as u32;
    let base = Box::leak(Box::new([0usize; 16])).as_ptr() as usize;
    unsafe { hold_one_robust_lock(&dying, base, base, tid) };

    release_robust_locks_of(&dying);
    {
        let linux = dying.lock_linux();
        assert_eq!(
            (linux.robust_list.as_addr(), linux.robust_list_len),
            (0, 0),
            "the list is taken, as Linux's `futex_cleanup` clears it"
        );
    }
    // `exit(2)` releases and then falls out of the run loop, which releases
    // again. Put the word back to this thread's own tid: a list that was
    // only read, not taken, would be walked a second time and mark it again.
    let as_it_was = tid | FUTEX_WAITERS;
    unsafe { (*((base + WORD) as *const AtomicU32)).store(as_it_was, Ordering::SeqCst) };
    release_robust_locks_of(&dying);
    assert_eq!(
        lock_word(base),
        as_it_was,
        "the second death path walked the list again"
    );
}

/// A list whose `futex_offset` points the lock word outside the address
/// space (non-canonical, or simply unmapped) is skipped, the way Linux's
/// `get_user` fault skips it. Found by tools/sysfuzz as a kernel #GP in
/// `release_robust_locks` at the thread's exit.
#[test]
fn a_lock_word_outside_the_address_space_is_skipped() {
    let owner = a_linux_process("robust-garbage");
    let dying = Thread::create_linux(&owner).unwrap();
    let base = Box::leak(Box::new([0usize; 16])).as_ptr() as usize;
    unsafe { hold_one_robust_lock(&dying, base, base, dying.id() as u32) };
    // Rewrite the head's `futex_offset` so `node + offset` is non-canonical.
    let offset = 0xf0a0_e40b_ea18_f348usize.wrapping_sub(base + NODE) & !3;
    unsafe { (*((base + 8) as *const AtomicUsize)).store(offset, Ordering::SeqCst) };
    // The user-half bound the machine applies (host addresses pass it).
    kernel_hal::user::set_strict_user_half(true);
    release_robust_locks_of(&dying);
    kernel_hal::user::set_strict_user_half(false);
    assert_eq!(
        lock_word(base),
        dying.id() as u32 | FUTEX_WAITERS,
        "the real word is untouched"
    );
}

/// The tid the word is compared against is the DYING THREAD's, not its
/// process's. Every test above uses a process's first thread, whose tid is
/// the pid -- that is how a thread-group leader is made -- so none of them
/// can tell the two apart. A worker thread can: its lock must be released
/// when IT dies, and a comparison against the pid would leave every lock a
/// `pthread_create`d thread held marked as somebody else's and its waiters
/// asleep for the life of the process.
#[test]
fn a_worker_thread_releases_its_own_locks_and_not_its_leaders() {
    let owner = a_linux_process("robust-worker");
    let leader = Thread::create_linux(&owner).unwrap();
    let worker = Thread::create_linux(&owner).unwrap();
    assert_ne!(
        worker.id(),
        leader.id(),
        "the premise: a worker's tid is not the pid"
    );

    let base = Box::leak(Box::new([0usize; 16])).as_ptr() as usize;
    unsafe { hold_one_robust_lock(&worker, base, base, worker.id() as u32) };
    release_robust_locks_of(&worker);
    assert_eq!(
        lock_word(base),
        FUTEX_WAITERS | FUTEX_OWNER_DIED,
        "the worker's own lock was left for dead with its waiter on it"
    );

    // And the leader's lock is not the worker's to release.
    let other = Box::leak(Box::new([0usize; 16])).as_ptr() as usize;
    unsafe { hold_one_robust_lock(&worker, other, other, leader.id() as u32) };
    release_robust_locks_of(&worker);
    assert_eq!(
        lock_word(other),
        leader.id() as u32 | FUTEX_WAITERS,
        "a word naming another thread as the owner is left alone"
    );
}

/// A list head at an address that is not aligned for the width its length
/// declared is not walked: the reads would be unaligned ones of the thread's
/// own memory, and on a native list a four-byte-aligned head makes every
/// word of the walk straddle two of the thread's.
#[test]
fn a_list_head_misaligned_for_its_width_is_not_walked() {
    let owner = a_linux_process("robust-misaligned");
    let dying = Thread::create_linux(&owner).unwrap();
    let tid = dying.id() as u32;
    let block = Box::leak(Box::new([0usize; 32])).as_ptr() as usize;
    // Four past an eight-aligned block: an address a 32-bit list may have
    // and a native one may not.
    let base = block + 4;
    assert_ne!(base % core::mem::size_of::<usize>(), 0);
    // Written unaligned, because that is the only way this list exists: the
    // walk is what must refuse to read it, and a test that wrote it through
    // an aligned pointer could not lay it out at all.
    unsafe {
        let put = |off: usize, v: usize| ((base + off) as *mut usize).write_unaligned(v);
        put(0, base + NODE);
        put(8, FUTEX_OFFSET);
        put(16, 0);
        put(NODE, base);
        ((base + WORD) as *mut u32).write_unaligned(tid | FUTEX_WAITERS);
    }
    dying.set_robust_list(base.into(), core::mem::size_of::<RobustList>());

    release_robust_locks_of(&dying);
    assert_eq!(
        unsafe { ((base + WORD) as *const u32).read_unaligned() },
        tid | FUTEX_WAITERS,
        "the word is untouched: the head could not be read at that width"
    );
}

/// `get_robust_list(2)` answers the head and the size of the structure it
/// was registered with, which is what a debugger and `CRIU` read back. It
/// used to answer a length of zero -- a length no `set_robust_list` accepts
/// and which, handed back to one, says "no list at all".
#[test]
fn the_registered_list_reads_back_with_the_length_of_its_head() {
    let owner = a_linux_process("robust-get");
    let thread = Thread::create_linux(&owner).unwrap();
    let block = Box::leak(Box::new([0usize; 8]));
    let head = block.as_ptr() as usize;
    thread.set_robust_list(head.into(), core::mem::size_of::<RobustList>());

    let out = Box::leak(Box::new([0usize; 2]));
    let (head_out, len_out) = (out.as_ptr() as usize, out.as_ptr() as usize + 8);
    assert_eq!(
        thread.get_robust_list(head_out.into(), len_out.into()),
        Ok(0)
    );
    assert_eq!(out[0], head, "the head it registered");
    assert_eq!(
        out[1],
        core::mem::size_of::<RobustList>(),
        "and the size of the head, which is what `set_robust_list` takes"
    );
}
