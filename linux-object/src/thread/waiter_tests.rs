//! The waker a wait leaves on a thread, and what the guard republishes.
//!
//! A wait on something else -- bytes on a socket, room in a pipe -- parks
//! its waker here so that a signal queued to the thread ends it without a
//! timer that looks every 100 ms. The wait is polled again and again, with
//! a waker that is not always the same object, and the number it holds is
//! what tells its park from another thread's.

extern crate std;

use super::*;
use crate::process::ProcessExt;
use core::sync::atomic::AtomicUsize;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

fn a_thread(pid: u64) -> Arc<Thread> {
    let proc = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, pid).unwrap();
    Thread::create_linux(&proc).unwrap()
}

/// A waker that counts its wakes on `count`, and whose identity is that
/// counter: two wakers over two counters are two different wakers, which is
/// what `Waker::will_wake` compares.
fn counting_waker(count: &'static AtomicUsize) -> Waker {
    use core::task::{RawWaker, RawWakerVTable};
    fn raw(ptr: *const ()) -> RawWaker {
        unsafe fn clone(ptr: *const ()) -> RawWaker {
            raw(ptr)
        }
        unsafe fn wake(ptr: *const ()) {
            (*(ptr as *const AtomicUsize)).fetch_add(1, Ordering::SeqCst);
        }
        unsafe fn drop(_: *const ()) {}
        RawWaker::new(ptr, &RawWakerVTable::new(clone, wake, wake, drop))
    }
    unsafe { Waker::from_raw(raw(count as *const AtomicUsize as *const ())) }
}

/// A wait polled again with a DIFFERENT waker parks the new one: an
/// executor hands out a fresh waker whenever the task is moved, and the old
/// one then wakes nobody. Keeping the first is a wait that sleeps through
/// the signal it parked for.
#[test]
fn parking_again_with_another_waker_replaces_the_one_held() {
    static FIRST: AtomicUsize = AtomicUsize::new(0);
    static AGAIN: AtomicUsize = AtomicUsize::new(0);
    let thread = a_thread(79_201);
    let ext = thread.linux_ext().unwrap();
    let mut wait = None;
    assert!(ext.park_waiter(&mut wait, &counting_waker(&FIRST)));
    // The same wait, polled again from another place: same number, other waker.
    let before = wait;
    assert!(ext.park_waiter(&mut wait, &counting_waker(&AGAIN)));
    assert_eq!(wait, before, "it is the same wait, not a second one");

    ext.wake_waiter();
    assert_eq!(
        (FIRST.load(Ordering::SeqCst), AGAIN.load(Ordering::SeqCst)),
        (0, 1),
        "the wake went to the waker the wait last parked"
    );
}

/// The numbers are handed out from a counter, so no two parks share one:
/// a wait that ends on one thread must not be able to name the wait parked
/// on another.
#[test]
fn two_threads_parks_are_numbered_apart() {
    static ONE: AtomicUsize = AtomicUsize::new(0);
    static TWO: AtomicUsize = AtomicUsize::new(0);
    let (a, b) = (a_thread(79_202), a_thread(79_203));
    let (mut first, mut second) = (None, None);
    assert!(a
        .linux_ext()
        .unwrap()
        .park_waiter(&mut first, &counting_waker(&ONE)));
    assert!(b
        .linux_ext()
        .unwrap()
        .park_waiter(&mut second, &counting_waker(&TWO)));
    assert_ne!(
        first, second,
        "two parks share a number: ending one would let the other's waker go"
    );

    // And the number is what the unpark is matched against: B's number does
    // not end A's wait.
    a.linux_ext().unwrap().unpark_waiter(second.unwrap());
    a.linux_ext().unwrap().wake_waiter();
    assert_eq!(
        ONE.load(Ordering::SeqCst),
        1,
        "A's wait was ended by B's number"
    );
    // And the other way about: the number parked here is matched exactly,
    // not against everything handed out before it.
    b.linux_ext().unwrap().unpark_waiter(first.unwrap());
    b.linux_ext().unwrap().wake_waiter();
    assert_eq!(
        TWO.load(Ordering::SeqCst),
        1,
        "B's wait was ended by a number older than its own"
    );
}

/// A signal going AWAY is not news: the guard wakes the parked wait only
/// for a bit that was not deliverable before, not for any change of the
/// word. Delivering one of two leaves the other published and wakes
/// nobody, and a wait woken for a signal it has already taken polls, finds
/// nothing and sleeps again -- forever, if every delivery wakes it.
#[test]
fn taking_a_signal_does_not_wake_the_parked_wait() {
    static WOKEN: AtomicUsize = AtomicUsize::new(0);
    let thread = a_thread(79_204);
    let ext = thread.linux_ext().unwrap();
    let mut wait = None;
    assert!(ext.park_waiter(&mut wait, &counting_waker(&WOKEN)));

    thread.lock_linux().queue_signal(Signal::SIGUSR1, None);
    thread.lock_linux().queue_signal(Signal::SIGTERM, None);
    assert_eq!(WOKEN.load(Ordering::SeqCst), 2, "each new bit is news");

    let took = thread.lock_linux().handle_signal();
    assert_eq!(took.map(|(s, _, _)| s), Some(Signal::SIGUSR1));
    assert_eq!(
        WOKEN.load(Ordering::SeqCst),
        2,
        "the word shrank: nothing became deliverable that was not"
    );
    assert_ne!(ext.deliverable(), 0, "the other signal is still published");
}

/// The lock-free seccomp word is republished by the guard, like the signal
/// one: `seccomp(2)` installs a filter through the locked state, and every
/// system call of that thread reads the word instead of taking the lock.
/// Left stale, the filter is installed and never consulted.
#[test]
fn the_guard_republishes_the_seccomp_word() {
    let thread = a_thread(79_205);
    let ext = thread.linux_ext().unwrap();
    assert!(!ext.seccomp_is_on(), "a thread starts outside any sandbox");

    thread.lock_linux().set_seccomp(seccomp::Seccomp::Strict);
    assert!(
        ext.seccomp_is_on(),
        "the filter was installed and the fast path still says there is none"
    );

    thread.lock_linux().set_seccomp(seccomp::Seccomp::Disabled);
    assert!(!ext.seccomp_is_on(), "and the word follows it back down");
}
