//! Two things `exit_linux` has to do on its way out, besides reporting the
//! code: hand back what the thread was holding for others.
//!
//! Both are wiring. What each of them does is tested where it lives --
//! `linux-object`'s `thread::robust_exit_tests` walks the list, and
//! `process::dying_thread_signal_tests` hands a signal back -- and neither
//! of those says that the thread's own exit CALLS them. A thread that dies
//! without them leaves a lock marked as held by a thread that is gone, and
//! a signal answered `0` that is delivered to nobody.
//!
//! Fixed pids live in 45_47x here.

extern crate std;

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use linux_object::process::{LinuxProcess, ProcessExt};
use linux_object::signal::Signal as LinuxSignal;
use linux_object::thread::{CurrentThreadExt, RobustList, ThreadExt};
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

const FUTEX_WAITERS: u32 = 0x8000_0000;
const FUTEX_OWNER_DIED: u32 = 0x4000_0000;
/// The list node, and the lock word before it, as `pthread_mutex_t` has them.
const NODE: usize = 0x40;
const FUTEX_OFFSET: usize = 0x10;
const WORD: usize = NODE + FUTEX_OFFSET;

fn a_process(pid: KoID, name: &str) -> Arc<Process> {
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, name, LinuxProcess::new(RamFS::new(), 0))
        .unwrap()
}

/// A thread that exits holding a robust lock marks it owner-dead, so the
/// next `pthread_mutex_lock` gets `EOWNERDEAD` instead of sleeping for the
/// life of the process. `exit(2)` is one of the ways in, and the one every
/// thread that calls it takes.
#[test]
#[allow(unsafe_code)]
fn a_thread_that_exits_releases_the_robust_lock_it_held() {
    let proc = a_process(45_471, "robusto");
    // Another thread, so the process is not gone with the one that exits.
    let _stays = Thread::create_linux(&proc).unwrap();
    let base = Box::leak(Box::new([0usize; 16])).as_ptr() as usize;

    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let tid = sys.thread.id() as u32;
            unsafe {
                let word = |off: usize| &*((base + off) as *const AtomicUsize);
                // The head: one node, nothing pending, the lock before it.
                word(0).store(base + NODE, Ordering::SeqCst);
                word(8).store(FUTEX_OFFSET, Ordering::SeqCst);
                word(16).store(0, Ordering::SeqCst);
                word(NODE).store(base, Ordering::SeqCst);
                (*((base + WORD) as *const AtomicU32)).store(tid | FUTEX_WAITERS, Ordering::SeqCst);
            }
            sys.thread
                .set_robust_list(base.into(), core::mem::size_of::<RobustList>());
            sys.thread.exit_linux(0);
        })
    });

    let word = unsafe { (*((base + WORD) as *const AtomicU32)).load(Ordering::SeqCst) };
    proc.exit(0);
    assert_eq!(
        word,
        FUTEX_WAITERS | FUTEX_OWNER_DIED,
        "the thread died holding it and its waiter sleeps for good"
    );
}

/// A signal sent to the PROCESS is queued to one thread, chosen because it
/// had it unblocked. If that thread leaves before it returns to user mode,
/// the signal goes back to the process for a thread that stays: left on the
/// dying thread it was answered `0` by `sigqueue` and delivered to nobody.
#[test]
fn a_shared_signal_goes_back_to_the_process_when_its_thread_leaves() {
    let proc = a_process(45_472, "senales");
    let leader = Thread::create_linux(&proc).unwrap();
    let stays = Thread::create_linux(&proc).unwrap();
    assert_eq!(
        leader.id(),
        proc.id(),
        "the first thread made holds the pid"
    );

    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            sys.thread
                .lock_linux()
                .send_shared_signal(LinuxSignal::SIGUSR1, None, None)
                .unwrap();
            sys.thread.exit_linux(0);
        })
    });

    // It goes to the thread that stays, which has it unblocked; with none
    // that wants it, it would go back onto the process's own queue.
    let back = stays.lock_linux().signals.contains(LinuxSignal::SIGUSR1)
        || leader.lock_linux().signals.contains(LinuxSignal::SIGUSR1)
        || proc.linux().shared_pending().contains(LinuxSignal::SIGUSR1);
    proc.exit(0);
    assert!(
        back,
        "the signal left with the thread it was queued to: nothing delivers it now"
    );
}
