//! `threads-max`: the machine-wide places are taken in the same step as the
//! test, so tasks made at once cannot go past the cap together.
//!
//! [`LIVE_TASKS`] and [`LIVE_PROCS`] are the whole machine's, and the other
//! tests make threads and processes while these run, so the race is shown
//! on a counter of its own ([`take_below`], the step every reservation is
//! made of), and the reservations against caps no other test can move:
//! zero, and none.

extern crate std;

use super::*;
use std::sync::Barrier;

/// Many CPUs asking for the last places at once get exactly as many as
/// there are, and the counter never goes past the cap.
#[test]
fn racing_takers_get_exactly_the_places_left() {
    const RACERS: usize = 32;
    const MAX: u64 = 10;
    let counter = Arc::new(AtomicUsize::new(4));
    let barrier = Arc::new(Barrier::new(RACERS));
    let racers: Vec<_> = (0..RACERS)
        .map(|_| {
            let (counter, barrier) = (counter.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                take_below(&counter, MAX)
            })
        })
        .collect();
    let won = racers
        .into_iter()
        .map(|racer| racer.join().unwrap())
        .filter(|&won| won)
        .count();
    assert_eq!(won, 6, "4 taken + 6 = the cap of 10");
    assert_eq!(counter.load(Ordering::SeqCst), 10);
}

#[test]
fn at_the_cap_nothing_is_taken() {
    for kind in [NewTask::Thread, NewTask::Process] {
        assert_eq!(
            reserve_task_slots_below(kind, 0).map(|r| r.holds()),
            Err(LxError::EAGAIN)
        );
    }
}

/// A reservation holds what its kind needs, and gives back what it was
/// not asked to spend.
#[test]
fn a_reservation_holds_its_kind_s_places() {
    let thread = reserve_task_slots_below(NewTask::Thread, u64::MAX).unwrap();
    assert_eq!(thread.holds(), (true, false, false));
    let process = reserve_task_slots_below(NewTask::Process, u64::MAX).unwrap();
    assert_eq!(process.holds(), (true, true, false));
}

/// What a thread costs its process's kernel-memory account, written out.
/// The quota is the only thing that stops one process from making threads
/// until the heap is gone -- 31,000 threads of one process took about 17
/// KiB each in QEMU -- so the number is the stop itself, and a test phrased
/// in terms of the constant agrees with any number it holds, half included.
#[test]
fn a_thread_costs_sixteen_kilobytes_of_its_process_quota() {
    use crate::process::{LinuxProcess, ProcessExt};
    use rcore_fs_ramfs::RamFS;
    use zircon_object::task::{Thread, ROOT_JOB};

    assert_eq!(THREAD_KMEM_COST, 16 * 1024);

    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        45_931,
        "thread-cost",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let acct = proc.linux().kmem().clone();
    // Written out: two threads' worth and not a byte more.
    acct.set_limit(32 * 1024);
    let one = Thread::create_linux(&proc).unwrap();
    let two = Thread::create_linux(&proc).unwrap();
    assert_eq!(acct.charged(), 32 * 1024, "two threads fill it exactly");
    assert_eq!(
        Thread::create_linux(&proc).err(),
        Some(zircon_object::ZxError::NO_MEMORY),
        "a third thread is refused, as `clone` answers ENOMEM"
    );
    one.terminate_abandoned();
    two.terminate_abandoned();
    drop((one, two));
}
