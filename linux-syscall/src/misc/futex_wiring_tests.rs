//! The futex through the syscall: the park a thread goes into and the wake
//! that takes it out again.
//!
//! `sys_futex` is the largest function in this file and the one every
//! threaded program in the system rests on -- a contended
//! `pthread_mutex_lock`, every `pthread_cond_wait`, musl's `__synccall`, the
//! `xshmfence` handshake of every GL client -- and until now **no test named
//! it**. Its pure halves are covered next door: `futex_op_tests` owns the
//! `op`/`val3` verdict and `futex_deadline_tests` owns the arithmetic that
//! turns a timeout into a deadline. Neither can see whether the syscall
//! ASKS those questions, in what order, or what it does with the answers.
//!
//! Four pieces of wiring are what this file is for.
//!
//! The first is **order**. `op` is judged before `uaddr` is looked at, so an
//! operation this kernel does not serve is `ENOSYS` even when the word is a
//! null pointer; swap the two and a program probing for `FUTEX_WAIT_BITSET`
//! support learns `EFAULT` instead and glibc's fallback never fires. The
//! word is then checked on EVERY call rather than once when the `Futex` is
//! created, which is the fix for a kernel page fault at `sys_futex`
//! reproducible to the byte from PulseAudio. And a `FUTEX_WAIT` whose word
//! has already changed answers `EAGAIN` before the `timespec` is read at
//! all, so a hot contended mutex pays for neither.
//!
//! The second is **which clock an absolute deadline is on**. A plain
//! `FUTEX_WAIT` timeout is RELATIVE; a `FUTEX_WAIT_BITSET` one is a point on
//! the monotonic clock, or on the wall clock when `FUTEX_CLOCK_REALTIME`
//! says so. The three readings of one `timespec` differ by billions:
//! monotonic time here is the host's uptime and the wall clock is seconds
//! since 1970, so a deadline read on the wrong one of them either fires at
//! once or parks for a decade. No pure test can tell them apart, because
//! the function that does the arithmetic is handed the clock it is to use.
//!
//! The third is the **pair**: a thread parked with no deadline at all comes
//! back only because another thread's `FUTEX_WAKE` reached it, and the count
//! it asked for is how many it took. That needs two threads of one process,
//! so a wait and the wake that ends it are made from two host threads here.
//!
//! The fourth is the **argument order**, which a requeue is the only call to
//! make visible: `val` is how many to wake, `val2` how many to move and
//! `uaddr2` where to move them. All three are the same width and two of
//! them are counts, so nothing but a move that really happens says they
//! arrived in the right places.
//!
//! One trap measured while writing this: **every word gets its own
//! address**. `LinuxProcess::get_futex` keeps the queue it made for an
//! address for the life of the process, so a word reused across tests
//! carries the previous test's waiters -- real or tombstoned -- into this
//! one. Each word below is leaked for the life of the binary and used once.
//!
//! Fixed pids live in 47_26x.

extern crate std;

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use core::sync::atomic::{AtomicI32, Ordering};
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;
use zircon_object::vm::{MMUFlags, VmObject, PAGE_SIZE};

/// `FUTEX_BITSET_MATCH_ANY`: the mask musl and glibc are the only callers to
/// send, and the only one this kernel honours. Zero is the empty set, which
/// is `EINVAL`.
const MATCH_ANY: u32 = 0xffff_ffff;

/// A command number above every one `<linux/futex.h>` defines.
const AN_OPERATION_OF_NOBODY: u32 = 0x20;

/// How long a wait that is meant to time out asks for.
const A_TIMEOUT: Duration = Duration::from_millis(1_500);

/// The floor a wait that really waited has to clear, and the ceiling one
/// that was already past has to stay under. One value for both, so the two
/// readings of the same `timespec` cannot both pass.
const HALFWAY: Duration = Duration::from_millis(1_000);

/// How long a wake retries for while the waiters park: 3 seconds, well
/// inside the 20 the harness gives the whole call.
const TRIES: usize = 300;

/// A gap between tries, long enough that the retries are not a spin.
const A_MOMENT: Duration = Duration::from_millis(10);

/// How long a thread that is going to signal the process waits for the park
/// it is meant to interrupt: 20 seconds, the harness's own cap for one call.
///
/// Deliberately much larger than [`TRIES`], and deliberately a budget that
/// sends NOTHING when it runs out. A waiter is slower to park when the whole
/// suite is running than when its own test is, and a helper that gives up
/// and signals anyway reports a wrong answer for a call it was never about.
const A_SIGNAL_BUDGET: usize = 2_000;

/// What the two tests below send, and the reason they send a signal rather
/// than ending the process.
///
/// `Process::exit` is not a signal: it takes the process out from under the
/// call, and a `FUTEX_WAIT` that gets as far as its bounds check after that
/// answers **ESRCH**, not EINTR. Measured, with `exit(137)` in place of this:
/// four of ten whole-suite runs at 16 threads, `left: Err(ESRCH)`, while the
/// same test passed every time on its own and at one thread. The park is
/// simply slower to be reached when fifteen other tests are running, and no
/// handshake can fix that, because the thing being raced is the process's
/// own existence.
///
/// A signal cannot lose that race in either direction. Queued before the
/// park, it is answered by the `check_signals_of` at the top of the park;
/// queued after, by the park's own wake. The process stays alive for both,
/// so both orderings give EINTR and the test stops depending on which one
/// happened. It is also what the kernel comment this covers is actually
/// about: musl's `__synccall` sends SIGRT34 to every other thread of a very
/// much living process.
///
/// Any disposition but "ignore" would do here (see
/// `signal_default_action_interrupts`); SIGUSR1 is the one with nothing else
/// attached to it.
const A_SIGNAL: linux_object::signal::Signal = linux_object::signal::Signal::SIGUSR1;

fn a_process(pid: KoID, name: &str) -> Arc<Process> {
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, name, LinuxProcess::new(RamFS::new(), 0))
        .unwrap()
}

/// A futex word of this binary's own, holding `value`.
///
/// Leaked on purpose. `LinuxProcess::get_futex` builds an `&'static
/// AtomicI32` out of the address and the per-process table keeps the queue
/// under that address for good, so a word that goes out of scope leaves the
/// kernel holding a pointer into freed memory, and a word used twice brings
/// the first test's queue into the second.
fn a_futex_word(value: i32) -> &'static AtomicI32 {
    Box::leak(Box::new(AtomicI32::new(value)))
}

/// Where a word is, as userspace names it.
fn addr_of(word: &AtomicI32) -> usize {
    word as *const AtomicI32 as usize
}

/// An address in the **kernel half**, which `access_ok()` refuses: the first
/// one past `kernel_hal::user::USER_MAX`. Readable by nothing, at any
/// alignment, so a handler that dereferences it answers `EFAULT` for that
/// reason and no other.
const UNREADABLE: usize = 0x0000_8000_0000_0000;

/// The user-half bound of `access_ok()`, applied on this thread for as long
/// as the guard lives. `libos` exempts host addresses from it by default,
/// because the host's own heap and stack are not user-half addresses; a test
/// that wants to watch a kernel pointer be refused has to ask for the bound.
struct StrictUserHalf;

impl StrictUserHalf {
    fn on() -> Self {
        kernel_hal::user::set_strict_user_half(true);
        Self
    }
}

impl Drop for StrictUserHalf {
    fn drop(&mut self) {
        kernel_hal::user::set_strict_user_half(false);
    }
}

/// The `Syscall` the harness lends, as a `&mut` one, for the calls that want
/// one. Every field is `Copy`.
fn as_mut<'a>(sys: &Syscall<'a>) -> Syscall<'a> {
    Syscall {
        thread: sys.thread,
        thread_fn: sys.thread_fn,
        syscall_entry: sys.syscall_entry,
    }
}

async fn futex(
    sys: &Syscall<'_>,
    uaddr: usize,
    op: u32,
    val: u32,
    val2: usize,
    uaddr2: usize,
    val3: u32,
) -> SysResult {
    sys.sys_futex(uaddr, op, val, val2, uaddr2, val3).await
}

/// `sys_futex` reached through the syscall table instead of by name.
async fn by_number(sys: &Syscall<'_>, args: [usize; 6]) -> isize {
    let mut own = as_mut(sys);
    own.syscall(crate::Sys::FUTEX as u32, args).await
}

/// A thread of `proc` parked on `addr` with `op`, on its own host thread.
///
/// `on_a_thread` blocks until the call it makes comes back, so a wait and
/// the wake that ends it cannot both be made from the test's own thread.
/// Both threads belong to the SAME process deliberately: the per-process
/// futex table keys by address within one process, so a waiter and a waker
/// in two processes would queue on two different `Futex`es and the wake
/// would reach nobody.
fn a_waiter(
    proc: &Arc<Process>,
    addr: usize,
    op: u32,
    timeout: Option<Duration>,
) -> std::thread::JoinHandle<SysResult> {
    let proc = proc.clone();
    std::thread::spawn(move || {
        on_a_thread(&proc, move |sys| {
            Box::pin(async move {
                // The `timespec` lives in the future, which is pinned, so
                // the address handed to the kernel stays put for the whole
                // call. A null one is "block indefinitely".
                let deadline = timeout.map(TimeSpec::from_duration);
                let at = deadline
                    .as_ref()
                    .map_or(0, |t| t as *const TimeSpec as usize);
                futex(sys, addr, op, 0, at, 0, MATCH_ANY).await
            })
        })
    })
}

/// Ask for `count` wakes on `addr` until one of them finds somebody, and
/// answer with that first non-zero count. `None` when the budget ran out
/// without anybody being there.
async fn a_wake_that_finds_somebody(
    sys: &Syscall<'_>,
    addr: usize,
    op: u32,
    count: u32,
) -> Option<usize> {
    for _ in 0..TRIES {
        match futex(sys, addr, op, count, 0, 0, 0).await {
            Ok(0) => async_std::task::sleep(A_MOMENT).await,
            other => return other.ok(),
        }
    }
    None
}

/// Give the waiters time to park.
///
/// This used to ask for ZERO wakes all the while, on the belief that a
/// count of zero wakes nobody. On Linux it wakes one (`futex_wake` counts
/// after waking), so the waiters are just given the time.
async fn the_waiters_have_time_to_park() {
    for _ in 0..60 {
        async_std::task::sleep(A_MOMENT).await;
    }
}

/// `op` and `val3` are the whole of what Linux decides before it looks at
/// the address, and this kernel decides them in that order too: every
/// refusal below is answered with a null word, which would be `EFAULT` if
/// the address were looked at first.
///
/// What it costs to get this backwards is a program that cannot probe. The
/// requeue-PI pair is exactly that case: glibc's condvars ask for it, read
/// `ENOSYS` and fall back to a plain requeue. `EFAULT` is not a refusal it
/// knows how to retry.
#[test]
fn an_operation_this_kernel_does_not_serve_is_judged_before_the_word_is_looked_at() {
    let proc = a_process(47_260, "futex-op-order");
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            for op in [
                FUTEX_WAIT_REQUEUE_PI,
                FUTEX_CMP_REQUEUE_PI,
                AN_OPERATION_OF_NOBODY,
            ] {
                assert_eq!(
                    futex(sys, 0, op, 0, 0, 0, MATCH_ANY).await,
                    Err(LxError::ENOSYS),
                    "op {:#x} with a null word",
                    op
                );
            }
            // The realtime bit on a command that has no absolute deadline
            // to put on a clock is the same answer, and the same order.
            assert_eq!(
                futex(sys, 0, FUTEX_WAKE | FUTEX_CLOCK_REALTIME, 1, 0, 0, 0).await,
                Err(LxError::ENOSYS),
                "a wake carrying FUTEX_CLOCK_REALTIME"
            );
            // An empty bitset is EINVAL, and that too is decided from `op`
            // and `val3` alone.
            assert_eq!(
                futex(sys, 0, FUTEX_WAKE_BITSET, 1, 0, 0, 0).await,
                Err(LxError::EINVAL),
                "a bitset wake with an empty mask"
            );
            assert_eq!(
                futex(sys, 0, FUTEX_WAIT_BITSET, 0, 0, 0, 0).await,
                Err(LxError::EINVAL),
                "a bitset wait with an empty mask"
            );
            // And an operation that IS served gets as far as the word, which
            // is where the null pointer is finally noticed.
            assert_eq!(
                futex(sys, 0, FUTEX_WAKE, 1, 0, 0, 0).await,
                Err(LxError::EFAULT),
                "a wake of a null word"
            );
        })
    });
}

/// The word is checked on every call, before any command does anything with
/// it, which is what keeps an unmapped word from taking the machine down
/// through whichever command happened to be asked.
///
/// What a bad word answers is `get_futex_key`'s: an unaligned one is
/// `EINVAL` for every command. A NULL one makes a private key from the
/// address alone, so the commands that never read the word (a wake, a
/// plain requeue) find nobody and answer 0, and the rest fault (`EFAULT`).
#[test]
fn a_futex_word_that_is_null_or_unaligned_is_refused_whatever_the_operation_asked() {
    let proc = a_process(47_261, "futex-bad-word");
    let word = a_futex_word(0);
    let elsewhere = a_futex_word(0);
    let good = addr_of(word);
    let target = addr_of(elsewhere);
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            for op in [
                FUTEX_WAIT,
                FUTEX_WAKE,
                FUTEX_REQUEUE,
                FUTEX_CMP_REQUEUE,
                FUTEX_LOCK_PI,
                FUTEX_LOCK_PI2,
                FUTEX_TRYLOCK_PI,
                FUTEX_UNLOCK_PI,
                FUTEX_WAIT_BITSET,
                FUTEX_WAKE_BITSET,
            ] {
                let never_reads = matches!(op, FUTEX_WAKE | FUTEX_WAKE_BITSET | FUTEX_REQUEUE);
                assert_eq!(
                    futex(sys, 0, op | FUTEX_PRIVATE_FLAG, 0, 0, target, MATCH_ANY).await,
                    if never_reads {
                        Ok(0)
                    } else {
                        Err(LxError::EFAULT)
                    },
                    "op {:#x} with a null word",
                    op
                );
                // One byte past a word that IS fine: the alignment a futex
                // word needs is the only thing wrong here.
                assert_eq!(
                    futex(
                        sys,
                        good + 1,
                        op | FUTEX_PRIVATE_FLAG,
                        0,
                        0,
                        target,
                        MATCH_ANY
                    )
                    .await,
                    Err(LxError::EINVAL),
                    "op {:#x} one byte off an aligned word",
                    op
                );
            }
            // And the word itself, aligned, is served.
            assert_eq!(
                futex(sys, good, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1, 0, 0, 0).await,
                Ok(0),
                "a wake of a word nobody waits on"
            );
            assert_eq!(
                futex(
                    sys,
                    good,
                    FUTEX_WAKE_BITSET | FUTEX_PRIVATE_FLAG,
                    1,
                    0,
                    0,
                    MATCH_ANY
                )
                .await,
                Ok(0),
                "a bitset wake of a word nobody waits on"
            );
        })
    });
}

/// A `FUTEX_WAIT` whose word no longer holds the value the caller expected
/// is `EAGAIN`, and it gets there without reading the timeout.
///
/// That is the ordinary outcome of a contended `pthread_mutex_lock`: the
/// userspace compare-and-swap lost, the value moved again before the
/// syscall arrived, and the right answer is "look again" with nothing
/// allocated and nothing parked. The order is visible because a `timespec`
/// the kernel cannot read would be `EFAULT` if it were read first -- which
/// is also how this test knows the pointer really is unreadable.
///
/// The unreadable pointer is one in the **kernel half**, with the user-half
/// bound of `access_ok()` turned on for this thread. It used to be a
/// misaligned one, which was a cheaper way of saying the same thing until it
/// stopped being true: the timeout now goes through
/// [`crate::narrow::narrow_get`], whose wide branch no longer demands
/// `align_of::<TimeSpec>()`, because a 32-bit process passing a
/// `struct __kernel_timespec` is entitled to a 4-aligned one. A misaligned
/// timeout is read fine and is then merely `EINVAL`, which measures the
/// order of nothing.
#[test]
fn the_timeout_is_read_before_the_word_is_compared() {
    let proc = a_process(47_262, "futex-eagain");
    let moved = a_futex_word(7);
    let still = a_futex_word(0);
    let changed = addr_of(moved);
    let unchanged = addr_of(still);
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            // Per thread, so this changes nothing for the tests beside it,
            // and the futex words themselves are host-heap addresses, which
            // are in the user half.
            let _strict = StrictUserHalf::on();
            // `SYSCALL_DEFINE6(futex)` copies the timeout in before
            // `do_futex` compares anything, so an unreadable one is EFAULT
            // even on a word that has already moved. It used to be EAGAIN.
            assert_eq!(
                futex(
                    sys,
                    changed,
                    FUTEX_WAIT | FUTEX_PRIVATE_FLAG,
                    0,
                    UNREADABLE,
                    0,
                    0
                )
                .await,
                Err(LxError::EFAULT),
                "an unreadable timespec on a word that had already moved"
            );
            // With no timeout at all, the moved word is EAGAIN.
            assert_eq!(
                futex(sys, changed, FUTEX_WAIT | FUTEX_PRIVATE_FLAG, 0, 0, 0, 0).await,
                Err(LxError::EAGAIN),
                "a wait on a word that had already moved"
            );
            // Same call on a word that did NOT move: EFAULT too.
            assert_eq!(
                futex(
                    sys,
                    unchanged,
                    FUTEX_WAIT | FUTEX_PRIVATE_FLAG,
                    0,
                    UNREADABLE,
                    0,
                    0
                )
                .await,
                Err(LxError::EFAULT),
                "an unreadable timespec on a word that matched"
            );
            // And on a word holding the value the caller gave.
            assert_eq!(
                futex(
                    sys,
                    changed,
                    FUTEX_WAIT | FUTEX_PRIVATE_FLAG,
                    7,
                    UNREADABLE,
                    0,
                    0
                )
                .await,
                Err(LxError::EFAULT),
                "a wait whose expected value really is the word's"
            );
            // And a `timespec` that is readable but names no duration is
            // EINVAL, whether or not we would have ended up waiting.
            for bad in [
                TimeSpec {
                    sec: 1,
                    nsec: 1_000_000_000,
                },
                TimeSpec {
                    sec: usize::MAX,
                    nsec: 0,
                },
            ] {
                let at = &bad as *const TimeSpec as usize;
                assert_eq!(
                    futex(sys, unchanged, FUTEX_WAIT | FUTEX_PRIVATE_FLAG, 0, at, 0, 0).await,
                    Err(LxError::EINVAL),
                    "timespec {:?}",
                    bad
                );
                assert_eq!(
                    futex(
                        sys,
                        unchanged,
                        FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG,
                        0,
                        at,
                        0,
                        MATCH_ANY
                    )
                    .await,
                    Err(LxError::EINVAL),
                    "timespec {:?} on a bitset wait",
                    bad
                );
            }
        })
    });
}

/// A plain `FUTEX_WAIT` timeout is a duration counted from now; a
/// `FUTEX_WAIT_BITSET` one is a point on the monotonic clock.
///
/// The same `timespec` read the other way round is off by the host's whole
/// uptime: a relative 1.5 s read as an absolute monotonic deadline is
/// already hours past and comes back at once, and an absolute deadline read
/// as a relative one parks for as long as the machine has been up. Both
/// mistakes are invisible to the function that does the arithmetic, which
/// is handed the clock to use.
#[test]
fn a_relative_timeout_ends_an_untouched_wait_and_the_bitset_one_is_an_absolute_deadline() {
    let proc = a_process(47_263, "futex-timeout");
    let relative = a_futex_word(0);
    let absolute = a_futex_word(0);
    let counted = addr_of(relative);
    let dated = addr_of(absolute);
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let soon = TimeSpec::from_duration(A_TIMEOUT);
            let at = &soon as *const TimeSpec as usize;
            let started = std::time::Instant::now();
            assert_eq!(
                futex(sys, counted, FUTEX_WAIT | FUTEX_PRIVATE_FLAG, 0, at, 0, 0).await,
                Err(LxError::ETIMEDOUT),
                "a wait nobody woke"
            );
            assert!(
                started.elapsed() >= HALFWAY,
                "the relative timeout was read as a deadline already past: back in {:?}",
                started.elapsed()
            );
            // The same wait as a point on the monotonic clock. Read as a
            // relative timeout it would park for the host's uptime and the
            // harness would give up on the call instead.
            let deadline =
                TimeSpec::from_duration(Duration::from(TimeSpec::now_monotonic()) + A_TIMEOUT);
            let at = &deadline as *const TimeSpec as usize;
            let started = std::time::Instant::now();
            assert_eq!(
                futex(
                    sys,
                    dated,
                    FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG,
                    0,
                    at,
                    0,
                    MATCH_ANY
                )
                .await,
                Err(LxError::ETIMEDOUT),
                "a bitset wait nobody woke"
            );
            assert!(
                started.elapsed() >= HALFWAY,
                "the monotonic deadline was read on another clock: back in {:?}",
                started.elapsed()
            );
        })
    });
}

/// `FUTEX_CLOCK_REALTIME` is which clock an absolute deadline is a point
/// on, and the two clocks here are nowhere near each other: monotonic time
/// is the host's uptime, a few thousand seconds, and the wall clock is
/// seconds since 1970.
///
/// So one deadline tells the two readings apart with no timing to measure.
/// A point a second and a half into the future of the monotonic clock is
/// decades past on the wall clock, and a kernel that reads it there answers
/// at once.
#[test]
fn the_realtime_bit_says_which_clock_an_absolute_deadline_is_on() {
    let proc = a_process(47_264, "futex-clock");
    let word = a_futex_word(0);
    let addr = addr_of(word);
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let wall = Duration::from(TimeSpec::now());
            let mono = Duration::from(TimeSpec::now_monotonic());
            // The premise, stated rather than assumed: this test says
            // nothing unless the two clocks really are far apart.
            assert!(
                wall > mono + A_TIMEOUT,
                "the wall clock {:?} is not past the monotonic one {:?}",
                wall,
                mono
            );
            let deadline = TimeSpec::from_duration(mono + A_TIMEOUT);
            let at = &deadline as *const TimeSpec as usize;
            let started = std::time::Instant::now();
            assert_eq!(
                futex(
                    sys,
                    addr,
                    FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME,
                    0,
                    at,
                    0,
                    MATCH_ANY
                )
                .await,
                Err(LxError::ETIMEDOUT),
                "a wall-clock deadline in 1970"
            );
            assert!(
                started.elapsed() < HALFWAY,
                "a deadline long past on the wall clock waited anyway: {:?}",
                started.elapsed()
            );
        })
    });
}

/// Two threads parked with nothing to end the wait but a wake, and the
/// wakes that end them.
///
/// This is the pair the whole call exists for, and the only test here that
/// can see it: an untimed wait is what a contended `pthread_mutex_lock` and
/// a `pthread_cond_wait` come down to, and nothing in the kernel ends one
/// but a matching `FUTEX_WAKE`. The count asked for is how many are taken,
/// which is `pthread_cond_signal` against `pthread_cond_broadcast`: one
/// call takes one of the two and leaves the other where it was.
///
/// The second waiter has a deadline it must not reach.
#[test]
fn a_wake_releases_the_waiters_one_at_a_time_and_a_count_of_zero_releases_one() {
    let proc = a_process(47_265, "futex-pair");
    let word = a_futex_word(0);
    let addr = addr_of(word);
    let untimed = a_waiter(&proc, addr, FUTEX_WAIT | FUTEX_PRIVATE_FLAG, None);
    let timed = a_waiter(
        &proc,
        addr,
        FUTEX_WAIT | FUTEX_PRIVATE_FLAG,
        Some(Duration::from_secs(10)),
    );
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            the_waiters_have_time_to_park().await;
            // A count of zero wakes one: `futex_wake` wakes before it
            // compares (`if (++ret >= nr_wake) break;`).
            assert_eq!(
                a_wake_that_finds_somebody(sys, addr, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 0).await,
                Some(1),
                "a wake of zero did not take exactly one of the two waiters"
            );
            assert_eq!(
                a_wake_that_finds_somebody(sys, addr, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1).await,
                Some(1),
                "the second wake did not reach the other waiter"
            );
            assert_eq!(
                futex(sys, addr, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1, 0, 0, 0).await,
                Ok(0),
                "a third wake found somebody still queued"
            );
        })
    });
    assert_eq!(
        untimed.join().unwrap(),
        Ok(0),
        "the waiter with no deadline"
    );
    assert_eq!(timed.join().unwrap(), Ok(0), "the waiter with a deadline");
}

/// gVisor's `WakeWrongKind`: on a private word a shared-kind wait and a
/// private wake are different futexes (Linux marks the shared key
/// `FUT_OFF_MMSHARED`), so the private wake finds nobody and only a
/// shared-kind one ends the wait.
#[test]
fn a_private_wake_does_not_reach_a_shared_kind_waiter() {
    let proc = a_process(47_272, "futex-kinds");
    let word = a_futex_word(0);
    let addr = addr_of(word);
    let shared = a_waiter(&proc, addr, FUTEX_WAIT, Some(Duration::from_secs(10)));
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            the_waiters_have_time_to_park().await;
            assert_eq!(
                futex(sys, addr, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1, 0, 0, 0).await,
                Ok(0),
                "a private wake took a shared-kind waiter"
            );
            assert_eq!(
                a_wake_that_finds_somebody(sys, addr, FUTEX_WAKE, 1).await,
                Some(1),
                "the shared-kind wake did not reach its waiter"
            );
        })
    });
    assert_eq!(shared.join().unwrap(), Ok(0));
}

/// An uncontended priority-inheritance lock takes the word and gives it
/// back, which is the whole of what musl probes for.
///
/// `pthread_mutexattr_setprotocol(PTHREAD_PRIO_INHERIT)` issues one
/// `FUTEX_LOCK_PI` on a zero word and passes the kernel's errno straight
/// out; PulseAudio asserts on it and aborts the process for anything but 0
/// or `ENOTSUP`, which is how supertux2 died on real hardware. So the test
/// is what the word holds afterwards, not merely that nothing failed: the
/// owner's tid goes in, the flag bits that were there stay, a second lock
/// by the owner is `EDEADLK`, somebody else's word is `EAGAIN` to try and
/// `EPERM` to unlock, and the unlock that does belong clears the word back
/// to a plain userspace compare-and-swap.
#[test]
fn an_uncontended_priority_lock_takes_the_word_and_gives_it_back() {
    let proc = a_process(47_266, "futex-pi");
    let free = a_futex_word(0);
    let flagged = a_futex_word(FUTEX_WAITERS | FUTEX_OWNER_DIED);
    // A task that exists and is not the calling thread: another process.
    let _holder = a_process(47_277, "futex-pi-holder");
    let theirs = a_futex_word(47_277);
    let second = a_futex_word(0);
    let mine = addr_of(free);
    let marked = addr_of(flagged);
    let somebody_elses = addr_of(theirs);
    let with_pi2 = addr_of(second);
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let tid = (sys.thread.id() as i32) & FUTEX_TID_MASK;
            assert_ne!(tid, 0, "a thread with tid 0 cannot own a PI lock");
            assert_eq!(
                futex(sys, mine, FUTEX_LOCK_PI | FUTEX_PRIVATE_FLAG, 0, 0, 0, 0).await,
                Ok(0),
                "an uncontended PI lock"
            );
            assert_eq!(
                free.load(Ordering::SeqCst),
                tid,
                "the lock word does not name its owner"
            );
            // The owner asking again is a deadlock it is told about, and
            // that answer comes before the try/sleep split.
            assert_eq!(
                futex(sys, mine, FUTEX_LOCK_PI | FUTEX_PRIVATE_FLAG, 0, 0, 0, 0).await,
                Err(LxError::EDEADLK),
                "locking a PI mutex this thread already holds"
            );
            assert_eq!(
                futex(sys, mine, FUTEX_TRYLOCK_PI | FUTEX_PRIVATE_FLAG, 0, 0, 0, 0).await,
                Err(LxError::EDEADLK),
                "trying for a PI mutex this thread already holds"
            );
            assert_eq!(
                futex(sys, mine, FUTEX_UNLOCK_PI | FUTEX_PRIVATE_FLAG, 0, 0, 0, 0).await,
                Ok(0),
                "unlocking a PI mutex this thread holds"
            );
            assert_eq!(
                free.load(Ordering::SeqCst),
                0,
                "the unlock left something in the word with nobody queued"
            );
            assert_eq!(
                futex(sys, mine, FUTEX_UNLOCK_PI | FUTEX_PRIVATE_FLAG, 0, 0, 0, 0).await,
                Err(LxError::EPERM),
                "unlocking a PI mutex nobody holds"
            );
            // A free word that still carries the robust-mutex marks keeps
            // the owner-death one for the new owner, and drops a stale
            // FUTEX_WAITERS when nobody is queued: `futex_lock_pi_atomic`
            // with no top waiter computes `newval = (uval &
            // FUTEX_OWNER_DIED) | vpid`.
            assert_eq!(
                futex(sys, marked, FUTEX_LOCK_PI | FUTEX_PRIVATE_FLAG, 0, 0, 0, 0).await,
                Ok(0),
                "a PI lock on a free word with the flag bits set"
            );
            assert_eq!(
                flagged.load(Ordering::SeqCst),
                tid | FUTEX_OWNER_DIED,
                "the acquire must keep OWNER_DIED and only OWNER_DIED"
            );
            // Somebody else's word: there is nothing to take and nothing to
            // give back.
            assert_eq!(
                futex(
                    sys,
                    somebody_elses,
                    FUTEX_TRYLOCK_PI | FUTEX_PRIVATE_FLAG,
                    0,
                    0,
                    0,
                    0
                )
                .await,
                Err(LxError::EAGAIN),
                "trying for a PI mutex another thread holds"
            );
            assert_eq!(
                futex(
                    sys,
                    somebody_elses,
                    FUTEX_UNLOCK_PI | FUTEX_PRIVATE_FLAG,
                    0,
                    0,
                    0,
                    0
                )
                .await,
                Err(LxError::EPERM),
                "unlocking a PI mutex another thread holds"
            );
            assert_eq!(
                theirs.load(Ordering::SeqCst),
                47_277,
                "a refused PI operation wrote to the word anyway"
            );
            // `FUTEX_TRYLOCK_PI` never sleeps, so it never reads the
            // timeout either: a `timespec` that names no duration at all is
            // nothing to it.
            let nonsense = TimeSpec {
                sec: 0,
                nsec: 2_000_000_000,
            };
            let at = &nonsense as *const TimeSpec as usize;
            assert_eq!(
                futex(
                    sys,
                    somebody_elses,
                    FUTEX_TRYLOCK_PI | FUTEX_PRIVATE_FLAG,
                    0,
                    at,
                    0,
                    0
                )
                .await,
                Err(LxError::EAGAIN),
                "a try-lock read a timeout it never uses"
            );
            // `FUTEX_LOCK_PI2` is the same acquire on its own clock, and
            // the third name in the arm.
            assert_eq!(
                futex(
                    sys,
                    with_pi2,
                    FUTEX_LOCK_PI2 | FUTEX_PRIVATE_FLAG,
                    0,
                    0,
                    0,
                    0
                )
                .await,
                Ok(0),
                "an uncontended LOCK_PI2"
            );
            assert_eq!(
                second.load(Ordering::SeqCst),
                tid,
                "LOCK_PI2 did not take the word"
            );
        })
    });
}

/// `FUTEX_CMP_REQUEUE` reads the word and refuses if it has moved;
/// `FUTEX_REQUEUE` does not read it at all.
///
/// Which of the two was asked for is the only thing that tells the kernel
/// whether to check, and the check is what makes a `pthread_cond_broadcast`
/// safe against a mutex that changed hands underneath it. The target word
/// is resolved through the futex table rather than the bounds check, so a
/// target this kernel cannot key answers `EINVAL` where the source word
/// would have answered `EFAULT`.
#[test]
fn a_compare_requeue_checks_the_word_before_it_moves_anybody() {
    let proc = a_process(47_267, "futex-cmp");
    let word = a_futex_word(5);
    let elsewhere = a_futex_word(0);
    let from = addr_of(word);
    let to = addr_of(elsewhere);
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            assert_eq!(
                futex(
                    sys,
                    from,
                    FUTEX_CMP_REQUEUE | FUTEX_PRIVATE_FLAG,
                    1,
                    1,
                    to,
                    4
                )
                .await,
                Err(LxError::EAGAIN),
                "a compare-requeue against a value the word does not hold"
            );
            assert_eq!(
                futex(
                    sys,
                    from,
                    FUTEX_CMP_REQUEUE | FUTEX_PRIVATE_FLAG,
                    1,
                    1,
                    to,
                    5
                )
                .await,
                Ok(0),
                "a compare-requeue of a word nobody waits on"
            );
            // The plain requeue never reads the word, so the value it is
            // handed is nothing to it.
            assert_eq!(
                futex(sys, from, FUTEX_REQUEUE | FUTEX_PRIVATE_FLAG, 1, 1, to, 4).await,
                Ok(0),
                "a plain requeue read the value it was given"
            );
            // The target: not through the bounds check, so not EFAULT. A
            // misaligned one is `get_futex_key`'s EINVAL; a NULL one is a
            // valid private key there (alignment and `access_ok` are all it
            // asks), so with nobody waiting the call answers 0 -- the same
            // model the NULL source word follows in
            // `a_futex_word_that_is_null_or_unaligned_is_refused_whatever_the_operation_asked`.
            assert_eq!(
                futex(
                    sys,
                    from,
                    FUTEX_CMP_REQUEUE | FUTEX_PRIVATE_FLAG,
                    1,
                    1,
                    0,
                    5
                )
                .await,
                Ok(0),
                "a private requeue onto NULL"
            );
            // ... after the same comparison as any other target.
            assert_eq!(
                futex(
                    sys,
                    from,
                    FUTEX_CMP_REQUEUE | FUTEX_PRIVATE_FLAG,
                    1,
                    1,
                    0,
                    4
                )
                .await,
                Err(LxError::EAGAIN),
                "a private requeue onto NULL skipped the comparison"
            );
            let bad = to + 1;
            assert_eq!(
                futex(
                    sys,
                    from,
                    FUTEX_CMP_REQUEUE | FUTEX_PRIVATE_FLAG,
                    1,
                    1,
                    bad,
                    5
                )
                .await,
                Err(LxError::EINVAL),
                "a requeue target at {:#x}",
                bad
            );
        })
    });
}

/// A requeue wakes `val` of the waiters and moves `val2` of the rest to the
/// word `uaddr2` names, and answers with how many it touched in all.
///
/// Three arguments of the same width, two of them counts, and nothing but a
/// move that really happens says which is which: swap the two counts and a
/// broadcast wakes the wrong number, put the target anywhere else and the
/// waiters it moved are on a queue nobody can reach and sleep for good.
/// Answering 0 instead of the total is its own bug -- it told every caller
/// that a broadcast had reached nobody.
#[test]
fn a_requeue_wakes_the_count_it_was_given_and_moves_the_rest_to_the_word_it_names() {
    let proc = a_process(47_268, "futex-requeue");
    let word = a_futex_word(0);
    let elsewhere = a_futex_word(0);
    let from = addr_of(word);
    let to = addr_of(elsewhere);
    // Three waiters and two DIFFERENT counts, so the number to wake and
    // the number to move cannot pass for one another.
    let untimed = a_waiter(&proc, from, FUTEX_WAIT | FUTEX_PRIVATE_FLAG, None);
    let timed = [
        a_waiter(
            &proc,
            from,
            FUTEX_WAIT | FUTEX_PRIVATE_FLAG,
            Some(Duration::from_secs(10)),
        ),
        a_waiter(
            &proc,
            from,
            FUTEX_WAIT | FUTEX_PRIVATE_FLAG,
            Some(Duration::from_secs(10)),
        ),
    ];
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            the_waiters_have_time_to_park().await;
            assert_eq!(
                futex(
                    sys,
                    from,
                    FUTEX_CMP_REQUEUE | FUTEX_PRIVATE_FLAG,
                    1,
                    2,
                    to,
                    0
                )
                .await,
                Ok(3),
                "one woken and two moved is three waiters accounted for"
            );
            // The source queue is empty now: one left through the wake and
            // two through the move.
            assert_eq!(
                futex(sys, from, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 3, 0, 0, 0).await,
                Ok(0),
                "somebody was still on the word the requeue emptied"
            );
            // And the two that moved are both on the target word. The move
            // happens inside the requeue call, so they are there already
            // and there is nothing to wait for: a wake addressed to the
            // target finds exactly the two of them.
            assert_eq!(
                futex(sys, to, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 3, 0, 0, 0).await,
                Ok(2),
                "the waiters the requeue moved were not both on the target"
            );
        })
    });
    assert_eq!(untimed.join().unwrap(), Ok(0), "the untimed waiter");
    for (n, waiter) in IntoIterator::into_iter(timed).enumerate() {
        assert_eq!(waiter.join().unwrap(), Ok(0), "timed waiter {}", n);
    }
}

/// The six arguments reach `sys_futex` in the order the syscall table hands
/// them over, each one pinned by an answer only it can produce.
///
/// A dispatch table is a long column of calls whose arguments are all
/// `usize`, and the compiler has nothing to say about two of them swapped.
#[test]
fn the_arguments_arrive_in_the_order_the_syscall_table_names_them() {
    let proc = a_process(47_269, "futex-by-number");
    let word = a_futex_word(0);
    let moved = a_futex_word(3);
    let elsewhere = a_futex_word(0);
    let addr = addr_of(word);
    let changed = addr_of(moved);
    let to = addr_of(elsewhere);
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let private = (FUTEX_WAKE | FUTEX_PRIVATE_FLAG) as usize;
            // First: the word. One byte off and it is EINVAL.
            assert_eq!(
                by_number(sys, [addr + 1, private, 1, 0, 0, 0]).await,
                -(LxError::EINVAL as isize),
                "the word is not the first argument"
            );
            assert_eq!(
                by_number(sys, [addr, private, 1, 0, 0, 0]).await,
                0,
                "a wake of a word nobody waits on, by number"
            );
            // Second: the operation.
            assert_eq!(
                by_number(sys, [addr, FUTEX_WAIT_REQUEUE_PI as usize, 0, 0, 0, 0]).await,
                -(LxError::ENOSYS as isize),
                "the operation is not the second argument"
            );
            // Third: the value a wait compares the word against.
            assert_eq!(
                by_number(
                    sys,
                    [
                        changed,
                        (FUTEX_WAIT | FUTEX_PRIVATE_FLAG) as usize,
                        0,
                        0,
                        0,
                        0
                    ]
                )
                .await,
                -(LxError::EAGAIN as isize),
                "the expected value is not the third argument"
            );
            // Fourth: where the timeout is. A readable `timespec` that
            // names no duration can come from nowhere else.
            let bad = TimeSpec {
                sec: 0,
                nsec: 2_000_000_000,
            };
            let at = &bad as *const TimeSpec as usize;
            assert_eq!(
                by_number(
                    sys,
                    [
                        addr,
                        (FUTEX_WAIT | FUTEX_PRIVATE_FLAG) as usize,
                        0,
                        at,
                        0,
                        0
                    ]
                )
                .await,
                -(LxError::EINVAL as isize),
                "the timeout is not the fourth argument"
            );
            // Fifth: the requeue target. Were the fourth and fifth swapped,
            // the target would be the count 1 and that is no futex word.
            assert_eq!(
                by_number(
                    sys,
                    [
                        addr,
                        (FUTEX_CMP_REQUEUE | FUTEX_PRIVATE_FLAG) as usize,
                        1,
                        1,
                        to,
                        0
                    ]
                )
                .await,
                0,
                "the requeue target is not the fifth argument"
            );
            // Sixth: the bitset. Empty is EINVAL and anything else is not.
            assert_eq!(
                by_number(
                    sys,
                    [
                        addr,
                        (FUTEX_WAKE_BITSET | FUTEX_PRIVATE_FLAG) as usize,
                        1,
                        0,
                        0,
                        0
                    ]
                )
                .await,
                -(LxError::EINVAL as isize),
                "the bitset is not the sixth argument"
            );
            assert_eq!(
                by_number(
                    sys,
                    [
                        addr,
                        (FUTEX_WAKE_BITSET | FUTEX_PRIVATE_FLAG) as usize,
                        1,
                        0,
                        0,
                        MATCH_ANY as usize
                    ]
                )
                .await,
                0,
                "a bitset wake with a full mask, by number"
            );
        })
    });
}

/// Every futex call whose operation was understood is counted, and the ones
/// that went looking for a word another process shares are counted apart.
///
/// Those counters are not decoration: the futex storm that `epoll_pwait`
/// and `tokio` turned into was found by subtracting them, and the cost of
/// the shared-word search -- a second descent of the address space on a
/// call that almost always answers "no" -- is only visible because the
/// probes and the descents are counted separately from the calls.
///
/// Every bound here is a floor, never an exact figure: the counters are
/// machine-wide and every other test in this binary adds to them while this
/// one runs. A floor is still enough, because a call that stopped counting
/// stops moving them at all.
#[test]
fn every_futex_call_whose_operation_was_understood_is_counted() {
    let proc = a_process(47_270, "futex-counted");
    let word = a_futex_word(0);
    let addr = addr_of(word);
    /// How many of each kind of call to make.
    const EACH: u64 = 32;
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let (ops, probes, _, walks) = kernel_hal::kstats::futex_stats();
            for _ in 0..EACH {
                // A private wake: one call, one bounds check, no search.
                assert_eq!(
                    futex(sys, addr, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1, 0, 0, 0).await,
                    Ok(0)
                );
                // And one without the flag, which has to go looking for a
                // word two processes share before it can answer.
                assert_eq!(futex(sys, addr, FUTEX_WAKE, 1, 0, 0, 0).await, Ok(0));
            }
            let (now_ops, now_probes, _, now_walks) = kernel_hal::kstats::futex_stats();
            assert!(
                now_ops >= ops + 2 * EACH,
                "{} calls counted {} of them",
                2 * EACH,
                now_ops - ops
            );
            assert!(
                now_probes >= probes + EACH,
                "{} calls without the private flag counted {} searches",
                EACH,
                now_probes - probes
            );
            // One descent for the bounds check on every call, and a second
            // one for the search the calls without the flag perform.
            assert!(
                now_walks >= walks + 3 * EACH,
                "{} calls counted {} descents of the address space",
                2 * EACH,
                now_walks - walks
            );
        })
    });
}

/// A thread of `proc` contending for the PI lock at `addr`, on its own host
/// thread, answering with what it got and which tid it is.
///
/// Its own tid is the point: what the word holds after the hand-off is the
/// claim this makes, and only the thread that took it knows the number.
fn a_pi_waiter(proc: &Arc<Process>, addr: usize) -> std::thread::JoinHandle<(SysResult, i32)> {
    let proc = proc.clone();
    std::thread::spawn(move || {
        on_a_thread(&proc, move |sys| {
            Box::pin(async move {
                let tid = (sys.thread.id() as i32) & FUTEX_TID_MASK;
                let got = futex(sys, addr, FUTEX_LOCK_PI | FUTEX_PRIVATE_FLAG, 0, 0, 0, 0).await;
                (got, tid)
            })
        })
    })
}

/// A contended PI lock publishes `FUTEX_WAITERS` in the word, and the
/// owner's unlock passes the word on with that mark still in it.
///
/// This is the half of the protocol a single thread cannot reach, and the
/// mark is the whole of why the unlock has to come to the kernel at all: a
/// word that does not carry it is released by a userspace compare-and-swap
/// and the thread queued behind it is never woken. After the hand-off the
/// word names its new owner AND still says somebody was queued, because the
/// acquire keeps the flag bits it found rather than overwriting the word.
///
/// The test knows the waiter is queued by watching for that mark rather
/// than by sleeping for a while: the bit appearing is the waiter's own
/// announcement that it is about to park.
#[test]
fn a_contended_priority_lock_passes_the_word_from_its_owner_to_the_waiter() {
    let proc = a_process(47_271, "futex-pi-pair");
    let word = a_futex_word(0);
    let addr = addr_of(word);
    let theirs = proc.clone();
    let waiter = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let tid = (sys.thread.id() as i32) & FUTEX_TID_MASK;
            assert_eq!(
                futex(sys, addr, FUTEX_LOCK_PI | FUTEX_PRIVATE_FLAG, 0, 0, 0, 0).await,
                Ok(0),
                "the uncontended acquire this test starts from"
            );
            // Only now that the word is held can anybody contend for it.
            let waiter = a_pi_waiter(&theirs, addr);
            let mut queued = false;
            for _ in 0..TRIES {
                if word.load(Ordering::SeqCst) & FUTEX_WAITERS != 0 {
                    queued = true;
                    break;
                }
                async_std::task::sleep(A_MOMENT).await;
            }
            assert!(
                queued,
                "the contending thread never marked the word: {:#x}",
                word.load(Ordering::SeqCst)
            );
            assert_eq!(
                word.load(Ordering::SeqCst),
                tid | FUTEX_WAITERS,
                "the mark did not go in beside the owner that is still there"
            );
            assert_eq!(
                futex(sys, addr, FUTEX_UNLOCK_PI | FUTEX_PRIVATE_FLAG, 0, 0, 0, 0).await,
                Ok(0),
                "the owner's unlock with somebody queued"
            );
            waiter
        })
    });
    let (got, their_tid) = waiter.join().unwrap();
    assert_eq!(got, Ok(0), "the thread that waited for the lock");
    assert_ne!(their_tid, 0, "a thread with tid 0 cannot own a PI lock");
    assert_eq!(
        word.load(Ordering::SeqCst),
        their_tid | FUTEX_WAITERS,
        "the word did not pass to the waiter with its mark still on it"
    );
}

/// Which clock a PI lock's absolute deadline is a point on is decided by
/// the command, not by the caller: `FUTEX_LOCK_PI` always reads it on the
/// wall clock, `FUTEX_LOCK_PI2` on the monotonic one unless
/// `FUTEX_CLOCK_REALTIME` says otherwise.
///
/// `FUTEX_LOCK_PI` predates the flag and could never carry it, which is
/// exactly why its clock is not negotiable and why nothing but a timed
/// contended lock can show which one it used. One deadline tells all three
/// readings apart: a point a second and a half ahead of the monotonic clock
/// is decades past on the wall clock.
#[test]
fn a_contended_priority_lock_times_out_on_the_clock_its_command_chooses() {
    let proc = a_process(47_272, "futex-pi-clock");
    // One word per case: a lock that timed out leaves its mark behind.
    // Held by a task that exists (another process), so the lock waits.
    let _holder = a_process(47_278, "futex-pi-clock-holder");
    let on_the_wall = addr_of(a_futex_word(47_278));
    let on_the_tick = addr_of(a_futex_word(47_278));
    let told_otherwise = addr_of(a_futex_word(47_278));
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let wall = Duration::from(TimeSpec::now());
            let mono = Duration::from(TimeSpec::now_monotonic());
            assert!(
                wall > mono + A_TIMEOUT,
                "the wall clock {:?} is not past the monotonic one {:?}",
                wall,
                mono
            );
            let deadline = TimeSpec::from_duration(mono + A_TIMEOUT);
            let at = &deadline as *const TimeSpec as usize;
            let started = std::time::Instant::now();
            assert_eq!(
                futex(
                    sys,
                    on_the_wall,
                    FUTEX_LOCK_PI | FUTEX_PRIVATE_FLAG,
                    0,
                    at,
                    0,
                    0
                )
                .await,
                Err(LxError::ETIMEDOUT),
                "a LOCK_PI on a word another thread holds"
            );
            assert!(
                started.elapsed() < HALFWAY,
                "LOCK_PI read its deadline on the monotonic clock: {:?}",
                started.elapsed()
            );
            let started = std::time::Instant::now();
            assert_eq!(
                futex(
                    sys,
                    on_the_tick,
                    FUTEX_LOCK_PI2 | FUTEX_PRIVATE_FLAG,
                    0,
                    at,
                    0,
                    0
                )
                .await,
                Err(LxError::ETIMEDOUT),
                "a LOCK_PI2 on a word another thread holds"
            );
            assert!(
                started.elapsed() >= HALFWAY,
                "LOCK_PI2 read its deadline on the wall clock: {:?}",
                started.elapsed()
            );
            let started = std::time::Instant::now();
            assert_eq!(
                futex(
                    sys,
                    told_otherwise,
                    FUTEX_LOCK_PI2 | FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME,
                    0,
                    at,
                    0,
                    0
                )
                .await,
                Err(LxError::ETIMEDOUT),
                "a LOCK_PI2 told to use the wall clock"
            );
            assert!(
                started.elapsed() < HALFWAY,
                "FUTEX_CLOCK_REALTIME did not change the clock: {:?}",
                started.elapsed()
            );
        })
    });
}

/// A page of this binary's own for a shared mapping to land on.
///
/// The hosted page table maps a frame with `MAP_FIXED` at the user address,
/// so that address has to be a page-aligned region this process already
/// owns: anywhere else the mapping lands on whatever the host keeps there.
/// Leaked, and never touched through this type again.
#[repr(align(4096))]
struct APage([u8; 4096]);

impl APage {
    /// Where this page begins, as userspace names it.
    fn at(&self) -> usize {
        self.0.as_ptr() as usize
    }
}

/// One page of a SHARED object mapped into `proc` read-write, and the user
/// address its futex word sits at.
///
/// This is the shape libxshmfence uses, and the reason shared futexes exist
/// at all: one `int32` in a `memfd` that two processes map, waited on by the
/// X client and woken by the X server, neither side carrying the private
/// flag.
fn a_shared_object() -> Arc<VmObject> {
    assert_eq!(PAGE_SIZE, 4096, "the pages these tests leak are 4 KiB");
    let vmo = VmObject::new_paged(1);
    vmo.set_share_on_fork();
    vmo.commit(0, PAGE_SIZE).unwrap();
    vmo
}

/// `vmo` mapped read-write into `proc`, and the user address of the word at
/// the start of it.
///
/// Each call leaks its own page, so two processes handed the same object
/// name its word at two DIFFERENT addresses, which is the case the shared
/// table exists for.
fn mapped_into(proc: &Arc<Process>, vmo: &Arc<VmObject>) -> usize {
    let user = Box::leak(Box::new(APage([0; 4096]))).at();
    let vmar = proc.vmar();
    vmar.map_at(
        user - vmar.addr(),
        vmo.clone(),
        0,
        PAGE_SIZE,
        MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
    )
    .unwrap();
    // The mapping must never be undone: the frame now covers a page of this
    // binary's own heap, and tearing it down would leave that address
    // unmapped for the rest of the run.
    core::mem::forget(proc.clone());
    user
}

/// A word in a mapping two processes could share belongs to one queue, and
/// the per-process table is a different one: the private flag picks which,
/// and a wake sent to the wrong one reaches nobody at all.
///
/// This is the whole of what the shared-futex table is for, and the
/// asymmetry behind `eglgears_wayland` running while `glxgears` hung on the
/// same machine. libxshmfence waits and wakes on a word in a shared `memfd`
/// with no private flag; serving that from the per-process table, which
/// keys by the caller's own virtual address, gives each side its own queue,
/// so the X server's wake never reaches the client and the window freezes
/// with no way to tell why. Wayland clients do not use xshmfence, which is
/// why only one of the two hung.
///
/// Nothing in the test reads the word: it is a fresh committed page, so it
/// holds zero, which is the value the waiter expects.
#[test]
fn a_word_in_a_shared_mapping_is_a_different_queue_from_the_private_one() {
    let proc = a_process(47_273, "futex-shared");
    let addr = mapped_into(&proc, &a_shared_object());
    let waiting = a_waiter(&proc, addr, FUTEX_WAIT, Some(Duration::from_secs(10)));
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            // A second of wakes carrying the private flag, which go to the
            // per-process table: the waiter is not there to be found.
            for _ in 0..100 {
                assert_eq!(
                    futex(sys, addr, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1, 0, 0, 0).await,
                    Ok(0),
                    "a private wake reached a waiter queued on the shared word"
                );
                async_std::task::sleep(A_MOMENT).await;
            }
            // And one without the flag, which goes looking for the shared
            // word first and finds the queue the waiter is really on.
            assert_eq!(
                a_wake_that_finds_somebody(sys, addr, FUTEX_WAKE, 1).await,
                Some(1),
                "a shared wake did not reach the waiter on the shared word"
            );
        })
    });
    assert_eq!(
        waiting.join().unwrap(),
        Ok(0),
        "the waiter on the shared word"
    );
}

/// Two processes mapping one object at two different addresses wait and
/// wake on ONE queue, and the per-process table cannot serve them.
///
/// This is the case the shared table exists for, and the one no single
/// process can show: the per-process table keys by the caller's own virtual
/// address inside its own process, so two processes naming the same word
/// get two queues and neither can ever reach the other. Here the two
/// addresses are deliberately different, which is what a `memfd` mapped by
/// an X client and the X server looks like, and the wake crosses from one
/// process to the other only because the futex is keyed by the object and
/// the offset instead.
///
/// The private flag cannot cross: a wake carrying it stays in the waker's
/// own table, however long it keeps asking.
#[test]
fn a_wake_in_one_process_reaches_a_waiter_in_another_on_a_word_they_share() {
    let word = a_shared_object();
    let theirs = a_process(47_274, "futex-shared-waiter");
    let ours = a_process(47_275, "futex-shared-waker");
    let there = mapped_into(&theirs, &word);
    let here = mapped_into(&ours, &word);
    assert_ne!(
        there, here,
        "the two processes have to name the word at different addresses, or \
         the per-process table would serve them by accident"
    );
    let waiting = a_waiter(&theirs, there, FUTEX_WAIT, Some(Duration::from_secs(10)));
    on_a_thread(&ours, move |sys| {
        Box::pin(async move {
            // A second of wakes carrying the private flag: they stay in
            // this process's own table and cross to nobody.
            for _ in 0..100 {
                assert_eq!(
                    futex(sys, here, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1, 0, 0, 0).await,
                    Ok(0),
                    "a private wake crossed into another process"
                );
                async_std::task::sleep(A_MOMENT).await;
            }
            // And one without it, which is keyed by the object and reaches
            // the thread waiting in the other process.
            assert_eq!(
                a_wake_that_finds_somebody(sys, here, FUTEX_WAKE, 1).await,
                Some(1),
                "a shared wake did not cross to the waiter in the other process"
            );
        })
    });
    assert_eq!(
        waiting.join().unwrap(),
        Ok(0),
        "the waiter in the other process"
    );
}

/// A signal ends a `FUTEX_WAIT` that nothing woke, with `EINTR`.
///
/// This is the half of the park that is not about futexes at all, and the
/// bug it closes is not a late `^C`. musl implements `setuid`, `seteuid`,
/// `setgid` and friends with `__synccall`, which blocks every application
/// signal, stops each other thread with SIGRT34 and waits for it to check
/// in. A thread parked in a condvar that cannot hear that is a process
/// parked FOR GOOD, deaf to `^C` because the signals are already blocked:
/// that is gzdoom printing its version banner and never coming back, and it
/// would be any threaded musl program that drops privilege.
///
/// The body says so in a comment and nothing tested it: the `interrupted`
/// arm of the race was five lines at zero. A timeout cannot stand in for
/// it, because a timeout comes back `ETIMEDOUT` through a different arm --
/// the point is `EINTR`, which is the answer musl's `__timedwait` expects
/// and re-waits on.
///
/// Shaped like `file/file/setlkw_tests.rs`: the thread that parks is the
/// test's own, so the call is certainly entered before anything can end it,
/// and the kill comes from a thread of its own.
#[test]
fn a_signal_ends_a_wait_that_nothing_woke() {
    let proc = a_process(49_202, "futex-eintr");
    let word = a_futex_word(0);
    let addr = addr_of(word);
    // Not a word to wait on: a flag the test sets immediately before it
    // parks, so the kill cannot land anywhere but on that park.
    //
    // A fixed sleep here is what a first draft of this test used, and it is
    // a race twice over: too short and the signal arrives before the call is
    // entered, too long and it is dead time in every run. Worse, a helper
    // that gives up waiting and acts ANYWAY turns a slow machine into an
    // interruption at the wrong moment -- which is exactly how this test
    // failed once in eight runs of the whole suite while passing every time
    // on its own. So the budget here is the harness's own, and running out
    // of it sends nothing: the park then hangs and says so, instead of a
    // confusing assertion about the wrong call.
    //
    // And what arrives is a SIGNAL, not the end of the process, which is
    // what the flag alone could not make safe: see [`A_SIGNAL`].
    let ready = a_futex_word(0);
    std::thread::spawn(move || {
        for _ in 0..A_SIGNAL_BUDGET {
            if ready.load(Ordering::SeqCst) != 0 {
                linux_object::process::send_signal_to_process(49_202, A_SIGNAL).unwrap();
                return;
            }
            std::thread::sleep(A_MOMENT);
        }
    });
    let got = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            ready.store(1, Ordering::SeqCst);
            // No timeout at all: a null `timespec` is "block
            // indefinitely", so nothing but a wake or a signal can end
            // this. Nobody wakes it.
            futex(
                sys,
                addr,
                FUTEX_WAIT | FUTEX_PRIVATE_FLAG,
                0,
                0,
                0,
                MATCH_ANY,
            )
            .await
        })
    });
    assert_eq!(
        got,
        Err(LxError::EINTR),
        "a parked wait did not come out on a signal"
    );
}

/// A signal ends a CONTENDED priority lock too, instead of leaving it
/// unkillable.
///
/// The same race, one function along, and the comment there records the
/// same fix being needed twice: awaiting the raw future left a contended PI
/// mutex unkillable. It is worth its own test rather than being taken on
/// trust from the `FUTEX_WAIT` one, because the two parks are written out
/// separately -- two `select`s, two `poll!`s, two `CANCELED` arms -- so a
/// fix applied to one of them says nothing about the other. The seven lines
/// of this one were at zero while the wake and the timeout cases next door
/// both passed.
///
/// The kill waits for the waiter's own announcement, the `FUTEX_WAITERS`
/// mark in the word, rather than for a while: the bit appearing is the
/// waiter saying it is about to park.
#[test]
fn a_signal_ends_a_contended_priority_lock_instead_of_leaving_it_unkillable() {
    let proc = a_process(49_203, "futex-pi-eintr");
    let word = a_futex_word(0);
    let addr = addr_of(word);
    let theirs = proc.clone();
    let victim = proc.clone();
    std::thread::spawn(move || {
        // On the budget rather than on [`TRIES`], and sending nothing if it
        // runs out: see [`A_SIGNAL_BUDGET`]. Two marks are waited for, not
        // one, because a signal is delivered to a THREAD: the first is the
        // waiter's own announcement that it is about to park (before it, the
        // signal would land on the OWNER's uncontended acquire instead), and
        // the second is the owner's thread being gone, which leaves the
        // parked waiter as the only thread `send_signal_to_process` can pick.
        for _ in 0..A_SIGNAL_BUDGET {
            if word.load(Ordering::SeqCst) & FUTEX_WAITERS != 0 && victim.threads().len() == 1 {
                linux_object::process::send_signal_to_process(49_203, A_SIGNAL).unwrap();
                return;
            }
            std::thread::sleep(A_MOMENT);
        }
    });
    let waiter = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            assert_eq!(
                futex(sys, addr, FUTEX_LOCK_PI | FUTEX_PRIVATE_FLAG, 0, 0, 0, 0).await,
                Ok(0),
                "the uncontended acquire this test starts from"
            );
            // Only now that the word is held can anybody contend for it,
            // and only a contender publishes the mark the killer waits for.
            let waiter = a_pi_waiter(&theirs, addr);
            // Waited for HERE as well as in the killer, and not as a
            // belt-and-braces: `on_a_thread` ends the process with its last
            // thread, so an owner that returned before the contender's
            // thread existed would take the process down and the contender
            // would never get as far as parking.
            let mut queued = false;
            for _ in 0..TRIES {
                if word.load(Ordering::SeqCst) & FUTEX_WAITERS != 0 {
                    queued = true;
                    break;
                }
                async_std::task::sleep(A_MOMENT).await;
            }
            assert!(
                queued,
                "the contending thread never marked the word: {:#x}",
                word.load(Ordering::SeqCst)
            );
            waiter
        })
    });
    let (got, their_tid) = waiter.join().unwrap();
    assert_ne!(their_tid, 0, "a thread with tid 0 cannot own a PI lock");
    assert_eq!(
        got,
        Err(LxError::EINTR),
        "a thread queued behind a PI lock did not come out on a signal"
    );
}

/// A requeue that carries no private flag resolves its TARGET through the
/// shared table too, not just its source.
///
/// Both sides, or the waiters are moved onto a queue nobody can reach again
/// and sleep for good -- Linux keys both ends through `get_futex_key`. The
/// source half is covered by the wake test above; the target half was one
/// line at zero, because every requeue test here is private.
///
/// The asymmetry is what makes it invisible otherwise: a requeue whose
/// target came out of the per-process table still SUCCEEDS and still
/// answers 1. The waiter is simply somewhere nobody will ever wake it from,
/// so the only assertion that can tell the two apart is a shared wake on
/// the target afterwards finding somebody.
#[test]
fn a_shared_requeue_moves_its_waiters_somewhere_a_shared_wake_can_reach() {
    let proc = a_process(49_204, "futex-shared-requeue");
    // Two pages of one shared object, named at two addresses of this
    // process: a requeue has a source and a destination and they must be
    // different words.
    let from = mapped_into(&proc, &a_shared_object());
    let to = mapped_into(&proc, &a_shared_object());
    assert_ne!(from, to, "the source and the target are the same word");

    // Parked on the SHARED source queue, with a deadline long enough that
    // only the requeue and the wake below can end it.
    let waiting = a_waiter(&proc, from, FUTEX_WAIT, Some(Duration::from_secs(10)));
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            // Wake nobody, move one, and only once the waiter is really
            // queued: a requeue that found nobody answers 0 and would make
            // the wake below prove nothing.
            let mut moved = None;
            for _ in 0..TRIES {
                match futex(sys, from, FUTEX_CMP_REQUEUE, 0, 1, to, 0).await {
                    Ok(0) => async_std::task::sleep(A_MOMENT).await,
                    other => {
                        moved = other.ok();
                        break;
                    }
                }
            }
            assert_eq!(
                moved,
                Some(1),
                "a shared requeue never found the waiter on the shared source"
            );

            // A PRIVATE wake on the target reaches nobody: if the requeue
            // had resolved the target through the per-process table, this is
            // where the waiter would be, and this assertion is the one that
            // fails.
            for _ in 0..50 {
                assert_eq!(
                    futex(sys, to, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1, 0, 0, 0).await,
                    Ok(0),
                    "the requeue put the waiter on the private queue of the target"
                );
                async_std::task::sleep(A_MOMENT).await;
            }

            // And a shared one finds it, which is the whole point.
            assert_eq!(
                a_wake_that_finds_somebody(sys, to, FUTEX_WAKE, 1).await,
                Some(1),
                "a shared wake did not reach the waiter the requeue moved"
            );
        })
    });
    assert_eq!(
        waiting.join().unwrap(),
        Ok(0),
        "the waiter that was moved and then woken"
    );
}

/// `attach_to_pi_owner`: a PI word held by a TID no task has is `ESRCH`, for
/// a lock and a try alike; and `futex_requeue` refuses a count that is
/// negative as an `int`.
#[test]
fn a_pi_word_held_by_nobody_is_esrch_and_a_negative_requeue_count_einval() {
    let proc = a_process(47_276, "futex-dead-owner");
    let dead = addr_of(a_futex_word(0x1234));
    let from = addr_of(a_futex_word(0));
    let to = addr_of(a_futex_word(0));
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            for op in [FUTEX_LOCK_PI, FUTEX_TRYLOCK_PI] {
                assert_eq!(
                    futex(sys, dead, op | FUTEX_PRIVATE_FLAG, 0, 0, 0, 0).await,
                    Err(LxError::ESRCH),
                    "op {:#x} on a word whose owner does not exist",
                    op
                );
            }
            assert_eq!(
                futex(
                    sys,
                    from,
                    FUTEX_REQUEUE | FUTEX_PRIVATE_FLAG,
                    u32::MAX,
                    0,
                    to,
                    0
                )
                .await,
                Err(LxError::EINVAL),
                "a negative wake count"
            );
            assert_eq!(
                futex(
                    sys,
                    from,
                    FUTEX_CMP_REQUEUE | FUTEX_PRIVATE_FLAG,
                    1,
                    u32::MAX as usize,
                    to,
                    0
                )
                .await,
                Err(LxError::EINVAL),
                "a negative requeue count"
            );
        })
    });
}

/// The word of a PI lock whose owner unlocked it and exited between the
/// kernel's read of the word and its look-up of that owner: a TID nobody
/// has. Used by one test only (see `a_futex_word` on why words are not
/// shared).
static UNLOCKED_UNDER_THE_LOOKUP: AtomicI32 = AtomicI32::new(0x1235);

/// A PI word whose owner is gone by the time the kernel looks it up is
/// `ESRCH` only when the word STILL names it (Linux's `handle_exit_race`).
///
/// The race this pins: the last iteration of a worker loop unlocks the
/// mutex and the thread exits, while a contender is between reading the
/// word (owner = that thread) and looking the owner up. The look-up fails,
/// but the lock is free now. ESRCH there is fatal: musl's
/// `pthread_mutex_timedlock_pi` sleeps until the deadline on any errno but
/// 0, ETIMEDOUT and EDEADLK, and `pthread_mutex_lock` has none -- six
/// threads on one PRIO_INHERIT mutex hung that way in QEMU riscv64, with
/// the word at 0 and three threads asleep for good.
///
/// The window is opened by `pi_owner_lookup_hook`: the word read names a
/// TID nobody has, and the hook clears it before the look-up, as the
/// owner's unlock would. The acquire has to take the free lock.
#[test]
fn a_pi_owner_that_unlocked_and_left_during_the_lookup_leaves_the_lock_to_take() {
    let proc = a_process(49_990, "futex-pi-exit-race");
    let addr = addr_of(&UNLOCKED_UNDER_THE_LOOKUP);
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let tid = (sys.thread.id() as i32) & FUTEX_TID_MASK;
            // The owner's unlock, as the kernel looks the owner up.
            crate::misc::pi_owner_lookup_hook::set(|| {
                UNLOCKED_UNDER_THE_LOOKUP.store(0, Ordering::SeqCst)
            });
            assert_eq!(
                futex(sys, addr, FUTEX_LOCK_PI | FUTEX_PRIVATE_FLAG, 0, 0, 0, 0).await,
                Ok(0),
                "a lock its owner let go of while the kernel looked the owner up"
            );
            assert_eq!(
                UNLOCKED_UNDER_THE_LOOKUP.load(Ordering::SeqCst) & FUTEX_TID_MASK,
                tid,
                "the acquire did not take the free word"
            );
        })
    });
}

/// `FUTEX_WAKE_OP` does its atomic step on the second word, wakes the first
/// one's waiters, and the second one's when the old value passes the
/// comparison. An operation Linux does not have is `ENOSYS`.
#[test]
fn a_wake_op_changes_the_second_word_atomically() {
    let proc = a_process(47_279, "futex-wake-op");
    let first = addr_of(a_futex_word(0));
    let second_word = a_futex_word(5);
    let second = addr_of(second_word);
    // op ADD (1), cmp GT (4), oparg 1, cmparg 4.
    let add_one_if_over_four = (1 << 28) | (4 << 24) | (1 << 12) | 4;
    // Shifted SET: the word becomes 1 << 3.
    let set_bit_three = (8 << 28) | (3 << 12);
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            const FUTEX_WAKE_OP: u32 = 5;
            let op = FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG;
            assert_eq!(
                futex(sys, first, op, 1, 1, second, add_one_if_over_four).await,
                Ok(0)
            );
            assert_eq!(second_word.load(Ordering::SeqCst), 6);
            assert_eq!(
                futex(sys, first, op, 1, 1, second, set_bit_three).await,
                Ok(0)
            );
            assert_eq!(second_word.load(Ordering::SeqCst), 8);
            // Operation 7 and comparison 9 are nobody's.
            assert_eq!(
                futex(sys, first, op, 1, 1, second, 7 << 28).await,
                Err(LxError::ENOSYS)
            );
            assert_eq!(
                futex(sys, first, op, 1, 1, second, 9 << 24).await,
                Err(LxError::ENOSYS)
            );
            assert_eq!(second_word.load(Ordering::SeqCst), 8);
        })
    });
}

/// A NULL private first word is a key nobody waits on, not a reason to skip
/// the operation: the atomic step on the second word still happens (gVisor
/// `PrivateFutexTest.WakeOp0Set`, `...Add`: the word stayed 1).
#[test]
fn a_wake_op_with_a_null_first_word_still_changes_the_second() {
    let proc = a_process(49_911, "futex-wake-op-null");
    let second_word = a_futex_word(1);
    let second = addr_of(second_word);
    // op SET (0), oparg 2, cmp EQ (0), cmparg 0.
    let set_two = 2 << 12;
    // op ADD (1), oparg 1.
    let add_one = (1 << 28) | (1 << 12);
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            const FUTEX_WAKE_OP: u32 = 5;
            let op = FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG;
            assert_eq!(futex(sys, 0, op, 0, 0, second, set_two).await, Ok(0));
            assert_eq!(second_word.load(Ordering::SeqCst), 2);
            assert_eq!(futex(sys, 0, op, 0, 0, second, add_one).await, Ok(0));
            assert_eq!(second_word.load(Ordering::SeqCst), 3);
        })
    });
}

/// `FUTEX_WAKE_BITSET` with a mask the waiter's `FUTEX_WAIT_BITSET` does not
/// share wakes nobody; one it shares wakes it.
#[test]
fn a_bitset_wake_reaches_only_a_waiter_whose_mask_it_shares() {
    let proc = a_process(49_912, "futex-bitset");
    let word = addr_of(a_futex_word(1));
    let waiter = {
        let proc = proc.clone();
        std::thread::spawn(move || {
            on_a_thread(&proc, move |sys| {
                Box::pin(async move {
                    futex(
                        sys,
                        word,
                        FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG,
                        1,
                        0,
                        0,
                        0b0100_0001,
                    )
                    .await
                })
            })
        })
    };
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            the_waiters_have_time_to_park().await;
            let wake = FUTEX_WAKE_BITSET | FUTEX_PRIVATE_FLAG;
            assert_eq!(futex(sys, word, wake, 1, 0, 0, 0b0010_1000).await, Ok(0));
            assert_eq!(futex(sys, word, wake, 1, 0, 0, 0b0000_0001).await, Ok(1));
        })
    });
    assert_eq!(waiter.join().unwrap(), Ok(0));
}
