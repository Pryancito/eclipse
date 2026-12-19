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
