use super::*;

const MIB: usize = 1 << 20;

fn heap(used: usize, total: usize, reach: usize) -> Heap<impl FnOnce() -> usize> {
    Heap {
        used,
        total,
        reach: move || reach,
    }
}

/// The reach must not be asked on the fast path: on x86_64 it sums a counter
/// of every CPU, and the fast path is every queued byte.
fn heap_unasked(used: usize, total: usize) -> Heap<impl FnOnce() -> usize> {
    Heap {
        used,
        total,
        reach: || panic!("the fast path asked for the heap's reach"),
    }
}

#[test]
fn far_from_both_edges_the_reach_is_not_asked() {
    assert_eq!(admit(MIB, MIB, 0, heap_unasked(10 * MIB, 64 * MIB)), Ok(()));
    assert_eq!(
        admit(MIB, MIB, 2 * MIB, heap_unasked(10 * MIB, 64 * MIB)),
        Ok(())
    );
}

#[test]
fn the_default_share_is_a_quarter_of_the_reach_not_of_the_heap_now() {
    // 64 MiB heap now, able to grow to 2 GiB: 100 MiB is under a quarter of
    // the reach though over a quarter of the heap.
    assert_eq!(
        admit(100 * MIB, MIB, 0, heap(10 * MIB, 64 * MIB, 2048 * MIB)),
        Ok(())
    );
    assert_eq!(
        admit(513 * MIB, MIB, 0, heap(10 * MIB, 64 * MIB, 2048 * MIB)),
        Err(Refusal::Quota)
    );
}

#[test]
fn an_explicit_limit_replaces_the_share() {
    assert_eq!(
        admit(3 * MIB, MIB, 2 * MIB, heap(0, 64 * MIB, 2048 * MIB)),
        Err(Refusal::Quota)
    );
    assert_eq!(
        admit(900 * MIB, MIB, 1024 * MIB, heap(0, 64 * MIB, 2048 * MIB)),
        Ok(())
    );
}

#[test]
fn nobody_charged_takes_the_last_eighth() {
    // Reach 64 MiB: the reserve starts at 56 MiB.
    assert_eq!(
        admit(MIB, MIB, 0, heap(55 * MIB, 64 * MIB, 64 * MIB)),
        Ok(())
    );
    assert_eq!(
        admit(MIB, MIB, 0, heap(56 * MIB, 64 * MIB, 64 * MIB)),
        Err(Refusal::Reserve)
    );
    // An explicit limit does not reach into it either.
    assert_eq!(
        admit(MIB, MIB, usize::MAX, heap(56 * MIB, 64 * MIB, 64 * MIB)),
        Err(Refusal::Reserve)
    );
}

#[test]
fn a_reach_below_the_heap_counts_as_the_heap() {
    assert_eq!(admit(MIB, MIB, 0, heap(10 * MIB, 64 * MIB, 0)), Ok(()));
}

#[test]
fn a_heap_of_unknown_size_applies_only_an_explicit_limit() {
    assert_eq!(admit(usize::MAX / 2, 1, 0, heap_unasked(0, 0)), Ok(()));
    assert_eq!(admit(3, 1, 2, heap_unasked(0, 0)), Err(Refusal::Quota));
}

#[test]
fn a_refused_charge_charges_nothing_and_is_counted() {
    let acct = KmemAccount::with_limit(0);
    assert_eq!(
        acct.try_charge_on(MIB, heap(0, 64 * MIB, 64 * MIB), || false),
        Ok(())
    );
    assert_eq!(
        acct.try_charge_on(MIB, heap(60 * MIB, 64 * MIB, 64 * MIB), || false),
        Err(Refusal::Reserve)
    );
    assert_eq!(
        acct.try_charge_on(16 * MIB, heap(0, 64 * MIB, 64 * MIB), || false),
        Err(Refusal::Quota)
    );
    assert_eq!(acct.charged(), MIB);
    assert_eq!(acct.peak(), MIB);
    assert_eq!(acct.refused(), (1, 1));
    acct.uncharge(MIB);
    assert_eq!(acct.charged(), 0);
    assert_eq!(acct.peak(), MIB);
}

/// The network stack's answer to the kernel's `PING` is charged to it: in
/// the heap's reserve it goes in all the same, up to its own limit, and the
/// question of whose reserve it is comes only once the heap said no.
#[test]
fn the_reserve_owner_charges_into_the_reserve_up_to_its_limit() {
    let acct = KmemAccount::with_limit(4 * MIB);
    let full = || heap(60 * MIB, 64 * MIB, 64 * MIB);
    assert_eq!(acct.try_charge_on(MIB, full(), || true), Ok(()));
    assert_eq!(
        acct.try_charge_on(4 * MIB, full(), || true),
        Err(Refusal::Quota)
    );
    assert_eq!(
        acct.try_charge_on(MIB, full(), || false),
        Err(Refusal::Reserve)
    );
    let asked = core::cell::Cell::new(false);
    let roomy = heap(0, 64 * MIB, 64 * MIB);
    assert_eq!(
        acct.try_charge_on(MIB, roomy, || {
            asked.set(true);
            true
        }),
        Ok(())
    );
    assert!(
        !asked.get(),
        "asked whose reserve it is with the heap not in it"
    );
    assert_eq!(acct.charged(), 2 * MIB);
}

#[test]
fn a_fork_starts_empty_with_the_parents_limit() {
    let parent = KmemAccount::with_limit(7 * MIB);
    parent.try_charge(MIB).unwrap();
    let child = parent.forked();
    assert_eq!(child.charged(), 0);
    assert_eq!(child.limit_setting(), 7 * MIB);
}

#[test]
fn bytes_are_given_back_to_whoever_wrote_them() {
    let a = KmemAccount::with_limit(0);
    let b = KmemAccount::with_limit(0);
    let mut q = ChargedBytes::new();
    q.charge_to(Some(a.clone()), 100).unwrap();
    q.charge_to(Some(a.clone()), 50).unwrap();
    q.charge_to(Some(b.clone()), 10).unwrap();
    q.charge_to(None, 5).unwrap();
    q.charge_to(Some(a.clone()), 1).unwrap();
    // Two runs of `a`, one of `b`: each run's bookkeeping is charged with it.
    assert_eq!(a.charged(), 151 + 2 * RUN_COST);
    assert_eq!(b.charged(), 10 + RUN_COST);
    // Part of the first run.
    q.release(120);
    assert_eq!(a.charged(), 31 + 2 * RUN_COST);
    // The rest of it, all of `b`'s and two of the kernel's five.
    q.release(30 + 10 + 2);
    assert_eq!(a.charged(), 1 + RUN_COST);
    assert_eq!(b.charged(), 0);
    // The kernel's last three and `a`'s last byte.
    q.release(4);
    assert_eq!(a.charged(), RUN_COST);
    assert_eq!(q.charged(), RUN_COST);
}

#[test]
fn a_queue_freed_with_bytes_in_it_gives_them_back() {
    let a = KmemAccount::with_limit(0);
    {
        let mut q = ChargedBytes::new();
        q.charge_to(Some(a.clone()), 4096).unwrap();
        assert_eq!(q.charged(), 4096 + RUN_COST);
    }
    assert_eq!(a.charged(), 0);
}

#[test]
fn a_write_over_the_quota_queues_nothing() {
    let a = KmemAccount::with_limit(1000);
    let mut q = ChargedBytes::new();
    q.charge_to(Some(a.clone()), 500).unwrap();
    assert_eq!(q.charge_to(Some(a.clone()), 600), Err(Refusal::Quota));
    // A new run's bookkeeping counts too.
    let b = KmemAccount::with_limit(100);
    assert_eq!(q.charge_to(Some(b.clone()), 100), Err(Refusal::Quota));
    assert_eq!(b.charged(), 0);
    assert_eq!(a.charged(), 500 + RUN_COST);
    q.release(500);
    assert_eq!(a.charged(), RUN_COST);
}

#[test]
fn a_drained_queue_keeps_its_last_run_for_the_next_message() {
    let a = KmemAccount::with_limit(0);
    let b = KmemAccount::with_limit(0);
    let mut q = ChargedBytes::new();
    for _ in 0..3 {
        q.charge_to(Some(a.clone()), 64).unwrap();
        q.release(64);
    }
    // One run all along: its bookkeeping was charged once.
    assert_eq!(a.charged(), RUN_COST);
    // Somebody else's bytes behind the empty run; the empty one goes with
    // the next release.
    q.charge_to(Some(b.clone()), 8).unwrap();
    q.release(8);
    assert_eq!(a.charged(), 0);
    assert_eq!(b.charged(), RUN_COST);
    drop(q);
    assert_eq!(b.charged(), 0);
}

/// Drift: any interleaving of writers (the kernel's uncharged bytes among
/// them) and of reads of any size leaves each account holding exactly the
/// bytes still queued from it plus its runs' bookkeeping, never less (an
/// underflow is the `debug_assert` in `uncharge`), and nothing once the
/// queue is drained and freed.
#[test]
fn any_interleaving_of_writes_and_reads_returns_every_account_to_zero() {
    let accts = [KmemAccount::with_limit(0), KmemAccount::with_limit(0)];
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = |m: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % m
    };
    for _round in 0..50 {
        let mut q = ChargedBytes::new();
        // The model: (writer, bytes) in queue order, `None` the kernel's.
        let mut model: alloc::collections::VecDeque<(Option<usize>, usize)> =
            alloc::collections::VecDeque::new();
        for _ in 0..200 {
            if next(3) != 0 {
                let who = match next(3) {
                    2 => None,
                    i => Some(i as usize),
                };
                let n = next(300) as usize;
                q.charge_to(who.map(|i| accts[i].clone()), n).unwrap();
                model.push_back((who, n));
            } else {
                let mut n = next(500) as usize;
                q.release(n);
                while n > 0 {
                    let Some(front) = model.front_mut() else {
                        break;
                    };
                    let k = n.min(front.1);
                    front.1 -= k;
                    n -= k;
                    if front.1 == 0 {
                        model.pop_front();
                    }
                }
            }
            for (i, acct) in accts.iter().enumerate() {
                let queued: usize = model
                    .iter()
                    .filter(|(w, _)| *w == Some(i))
                    .map(|(_, n)| n)
                    .sum();
                assert!(
                    acct.charged() >= queued,
                    "account {} holds {} for {} queued",
                    i,
                    acct.charged(),
                    queued
                );
            }
        }
        let all: usize = model.iter().map(|(_, n)| n).sum();
        q.release(all);
        drop(q);
        for acct in &accts {
            assert_eq!(acct.charged(), 0, "a drained, freed queue left a charge");
        }
    }
}

#[test]
fn releasing_more_than_was_charged_stops_at_the_end() {
    let a = KmemAccount::with_limit(0);
    let mut q = ChargedBytes::new();
    q.charge_to(Some(a.clone()), 10).unwrap();
    q.release(1000);
    assert_eq!(a.charged(), RUN_COST);
    q.release(1);
}

#[test]
fn a_charge_is_all_or_nothing_and_goes_back_when_dropped() {
    let a = KmemAccount::with_limit(100);
    let c = Charge::try_to(Some(a.clone()), 60).unwrap();
    assert_eq!((c.bytes(), a.charged()), (60, 60));
    assert_eq!(
        Charge::try_to(Some(a.clone()), 41).unwrap_err(),
        Refusal::Quota
    );
    assert_eq!(a.charged(), 60, "a refused charge takes nothing");
    let kernel = Charge::try_to(None, 1 << 40).unwrap();
    assert_eq!(kernel.bytes(), 0, "the kernel's own work is not charged");
    drop(c);
    assert_eq!(a.charged(), 0);
}

#[test]
fn inotify_watches_stop_at_the_limit() {
    let a = KmemAccount::with_limit(0);
    a.inotify_watches_get(2).unwrap();
    a.inotify_watches_get(2).unwrap();
    assert_eq!(a.inotify_watches_get(2), Err(crate::error::LxError::ENOSPC));
    assert_eq!(a.inotify_watches(), 2);
    a.inotify_watches_put(2);
    assert_eq!(a.inotify_watches(), 0);
}

#[test]
fn descriptors_in_flight_stop_past_the_limit_and_come_back_when_received() {
    use crate::error::LxError;
    let a = KmemAccount::with_limit(0);
    let mut first = InFlight::try_to(Some(a.clone()), 3, 4).unwrap();
    assert_eq!(a.inflight(), 3);
    assert_eq!(a.charged(), 3 * INFLIGHT_FD_COST + INFLIGHT_BATCH_COST);
    // At the limit is not over it: like Linux, the batch that starts there
    // goes, and the one after is refused.
    let second = InFlight::try_to(Some(a.clone()), 2, 4).unwrap();
    assert_eq!(a.inflight(), 5);
    assert_eq!(
        InFlight::try_to(Some(a.clone()), 1, 4).unwrap_err(),
        LxError::ETOOMANYREFS
    );
    assert_eq!(a.inflight(), 5, "a refused batch counts nothing");
    first.received(2);
    assert_eq!((first.fds(), a.inflight()), (1, 3));
    drop((first, second));
    assert_eq!((a.inflight(), a.charged()), (0, 0));
    // Over the memory quota is ENOMEM, and counts nothing either.
    let tight = KmemAccount::with_limit(INFLIGHT_BATCH_COST);
    assert_eq!(
        InFlight::try_to(Some(tight.clone()), 1, 100).unwrap_err(),
        LxError::ENOMEM
    );
    assert_eq!((tight.inflight(), tight.charged()), (0, 0));
}

/// The queues themselves, written by a process whose limit is `limit`.
#[test]
fn a_mapping_is_admitted_out_of_the_reserve_without_asking_the_reach() {
    // 1 GiB heap, 100 MiB used: far from the reserve.
    assert!(heap_admits(4096, 100 << 20, 1 << 30, || panic!(
        "reach asked"
    )));
    // No heap figures (the host build): nothing to refuse on.
    assert!(heap_admits(usize::MAX, usize::MAX, 0, || panic!(
        "reach asked"
    )));
}

#[test]
fn a_mapping_into_the_reserve_of_a_heap_that_cannot_grow_is_refused() {
    let total = 1140 << 20;
    // The heap at 1000 of 1140 MiB, nowhere to grow (reach = total): past
    // the eighth kept for the kernel.
    assert!(!heap_admits(4096, 1000 << 20, total, || total));
    // The same heap with RAM left to grow into is not short.
    assert!(heap_admits(4096, 1000 << 20, total, || 2 * total));
}

/// Both edges are inclusive: a charge that reaches the quota exactly fits,
/// and so does one that leaves the kernel's reserve exactly whole. Neither
/// is the fast path's edge, which is the heap as it is now.
#[test]
fn the_last_byte_of_the_quota_and_of_the_reserve_still_fits() {
    // A 64 MiB heap able to reach 2 GiB: the default share is 512 MiB.
    let roomy = || heap(0, 64 * MIB, 2048 * MIB);
    assert_eq!(admit(512 * MIB, MIB, 0, roomy()), Ok(()));
    assert_eq!(
        admit(512 * MIB + 1, MIB, 0, roomy()),
        Err(Refusal::Quota),
        "and the byte after it does not"
    );
    // The reserve starts at 2048 MiB less its eighth.
    let floor = 2048 * MIB - 2048 * MIB / RESERVE_DIV;
    assert_eq!(
        admit(MIB, MIB, 0, heap(floor - MIB, 64 * MIB, 2048 * MIB)),
        Ok(())
    );
    assert_eq!(
        admit(MIB, MIB, 0, heap(floor - MIB + 1, 64 * MIB, 2048 * MIB)),
        Err(Refusal::Reserve),
        "and the byte after it does not"
    );
}

/// `/proc/<pid>/status` tells the two refusals apart because they point at
/// different culprits, and `/proc/meminfo` counts every one of them.
#[test]
fn each_refusal_is_counted_under_its_own_reason_and_in_the_machines_total() {
    let before = refused_total();
    let acct = KmemAccount::with_limit(2 * MIB);
    let roomy = || heap(0, 64 * MIB, 64 * MIB);
    assert_eq!(
        acct.try_charge_on(3 * MIB, roomy(), || false),
        Err(Refusal::Quota)
    );
    assert_eq!(
        acct.try_charge_on(4 * MIB, roomy(), || false),
        Err(Refusal::Quota)
    );
    assert_eq!(
        acct.try_charge_on(MIB, heap(60 * MIB, 64 * MIB, 64 * MIB), || false),
        Err(Refusal::Reserve)
    );
    assert_eq!(
        acct.refused(),
        (2, 1),
        "two of its own limit, one of the kernel's reserve"
    );
    assert!(refused_total() > before, "and all three in the machine's");
}

/// Giving back exactly what a run holds takes the run away, its bookkeeping
/// with it -- unless it is the queue's last one, which stays emptied for the
/// next message.
#[test]
fn releasing_exactly_a_runs_bytes_takes_the_run_with_them() {
    let first = KmemAccount::with_limit(MIB);
    let second = KmemAccount::with_limit(MIB);
    let mut q = ChargedBytes::new();
    q.charge_to(Some(first.clone()), 100).unwrap();
    q.charge_to(Some(second.clone()), 50).unwrap();
    assert_eq!(first.charged(), 100 + RUN_COST);
    q.release(100);
    assert_eq!(first.charged(), 0, "the run went, bookkeeping and all");
    assert_eq!(second.charged(), 50 + RUN_COST, "the one behind it stays");
    q.release(50);
    assert_eq!(second.charged(), RUN_COST, "the last run waits, emptied");
    drop(q);
    assert_eq!(second.charged(), 0);
}

/// Linux refuses the send that **starts** already over the limit
/// (`unix_inflight > rlimit`), so a batch that starts exactly at it goes in
/// whole and the count overshoots by up to one batch.
#[test]
fn a_batch_of_descriptors_that_starts_at_the_limit_still_goes() {
    let acct = KmemAccount::with_limit(MIB);
    let first = InFlight::try_to(Some(acct.clone()), 4, 4).unwrap();
    assert_eq!(acct.inflight(), 4, "exactly at the limit");
    let second = InFlight::try_to(Some(acct.clone()), 2, 4).unwrap();
    assert_eq!(acct.inflight(), 6, "a send that starts at it goes whole");
    assert_eq!(
        InFlight::try_to(Some(acct.clone()), 1, 4).err(),
        Some(crate::error::LxError::ETOOMANYREFS),
        "the next one starts over it"
    );
    assert_eq!(acct.inflight(), 6, "and a refused batch counts nothing");
    drop((first, second));
    assert_eq!((acct.inflight(), acct.charged()), (0, 0));
}

/// What a mapping asks for is part of the answer: the heap is admitted or
/// refused on where its bytes would leave it, not on where it is now.
#[test]
fn a_mapping_is_weighed_with_the_bytes_it_asks_for() {
    // A 64 MiB heap that cannot grow: its reserve starts at 56 MiB.
    assert!(heap_admits(MIB, 40 * MIB, 64 * MIB, || 64 * MIB));
    assert!(
        !heap_admits(32 * MIB, 40 * MIB, 64 * MIB, || 64 * MIB),
        "40 MiB used and 32 more asked for is past the reserve"
    );
}

/// What a descriptor in flight costs, which every test above uses by name: a
/// unix socket end held only by a queue measured 760 bytes of heap, so a
/// kibibyte covers the common open file descriptions, and the batch's own
/// entry in the queue 64.
#[test]
fn a_descriptor_in_flight_costs_a_kibibyte() {
    assert_eq!(INFLIGHT_FD_COST, 1024);
    assert_eq!(INFLIGHT_BATCH_COST, 64);
}

mod queues {
    extern crate std;

    use super::*;
    use crate::fs::Pipe;
    use crate::net::{Socket, UnixSocketState};
    use crate::process::{LinuxProcess, ProcessExt};
    use crate::thread::ThreadExt;
    use rcore_fs::vfs::{FsError, INode};
    use rcore_fs_ramfs::RamFS;
    use zircon_object::task::{Process, Thread, ROOT_JOB};

    /// `f` run as a thread of a process whose kernel memory limit is
    /// `limit`, handed that process's account.
    fn as_a_process_limited_to<R>(
        pid: u64,
        limit: usize,
        f: impl FnOnce(&Arc<KmemAccount>) -> R,
    ) -> R {
        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            pid,
            "kmem",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let thread = Thread::create_linux(&proc).unwrap();
        let acct = proc.linux().kmem().clone();
        // The thread itself is charged to the process: the limit is on top
        // of it, and `charged` leaves it out.
        assert_eq!(acct.charged(), crate::thread::THREAD_KMEM_COST);
        acct.set_limit(if limit == 0 {
            0
        } else {
            limit + crate::thread::THREAD_KMEM_COST
        });
        let r = async_std::task::block_on(async {
            kernel_hal::thread::set_current_thread(Some(thread.clone()));
            let r = f(&acct);
            kernel_hal::thread::set_current_thread(None);
            r
        });
        thread.terminate_abandoned();
        r
    }

    /// What `acct` holds besides the thread of `as_a_process_limited_to`.
    fn charged(acct: &KmemAccount) -> usize {
        acct.charged() - crate::thread::THREAD_KMEM_COST
    }

    #[test]
    fn a_thread_is_charged_to_its_process_until_it_goes() {
        use crate::thread::THREAD_KMEM_COST;
        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            45_207,
            "kmem",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let acct = proc.linux().kmem().clone();
        acct.set_limit(2 * THREAD_KMEM_COST);
        let one = Thread::create_linux(&proc).unwrap();
        let two = Thread::create_linux(&proc).unwrap();
        assert_eq!(acct.charged(), 2 * THREAD_KMEM_COST);
        assert_eq!(
            Thread::create_linux(&proc).err(),
            Some(zircon_object::ZxError::NO_MEMORY)
        );
        one.terminate_abandoned();
        two.terminate_abandoned();
        drop((one, two));
    }

    #[test]
    fn a_pipe_write_over_the_quota_is_enomem_and_a_read_gives_it_back() {
        as_a_process_limited_to(45_201, 4096 + RUN_COST, |acct| {
            let (r, w) = Pipe::create_pair();
            assert_eq!(w.write_at(0, &[1u8; 4096]), Ok(4096));
            assert_eq!(charged(acct), 4096 + RUN_COST);
            assert_eq!(w.write_at(0, &[1u8; 1]), Err(FsError::NoMemory));
            let mut sink = [0u8; 1000];
            assert_eq!(r.read_at(0, &mut sink), Ok(1000));
            assert_eq!(charged(acct), 3096 + RUN_COST);
            assert_eq!(w.write_at(0, &[1u8; 1000]), Ok(1000));
            drop((r, w));
            assert_eq!(charged(acct), 0);
        });
    }

    #[test]
    fn passed_descriptors_are_the_senders_until_the_peer_takes_them() {
        as_a_process_limited_to(45_203, 0, |acct| {
            let a = UnixSocketState::new();
            let b = UnixSocketState::new();
            UnixSocketState::connect_pair(&a, &b);
            let file = || -> Arc<dyn crate::fs::FileLike> { UnixSocketState::new() };
            let mut fds = alloc::vec![file(), file(), file()];
            assert_eq!(Socket::send_msg(&*a, b"x", None, &mut fds), Ok(1));
            assert_eq!(acct.inflight(), 3);
            let before = charged(acct);
            let mut byte = [0u8; 1];
            let (r, _, got) = async_std::task::block_on(Socket::recv_msg(
                &*b,
                &mut byte,
                crate::net::RecvFlags::NONE,
            ));
            assert_eq!(r, Ok(1));
            // Out of the queue together: what the receiver does not
            // install it drops, as `scm_detach_fds` does.
            assert_eq!(got.len(), 3);
            assert_eq!(acct.inflight(), 0, "received, none in flight");
            assert_eq!(
                charged(acct),
                before - 3 * INFLIGHT_FD_COST - INFLIGHT_BATCH_COST - 1
            );
            drop((a, b));
            assert_eq!((acct.inflight(), charged(acct)), (0, 0));
        });
    }

    /// A plain `read` of the message they came with closes them and gives
    /// them back to their sender at once. They used to stay queued, open and
    /// charged, until the next read -- for good when it was the last
    /// message, short of closing the socket.
    #[test]
    fn passed_descriptors_a_plain_read_reaches_go_back_at_once() {
        as_a_process_limited_to(45_210, 0, |acct| {
            let a = UnixSocketState::new();
            let b = UnixSocketState::new();
            UnixSocketState::connect_pair(&a, &b);
            let passed: Arc<dyn crate::fs::FileLike> = UnixSocketState::new();
            let mut fds = alloc::vec![passed.clone()];
            assert_eq!(Socket::send_msg(&*a, b"x", None, &mut fds), Ok(1));
            assert_eq!(acct.inflight(), 1);
            let mut byte = [0u8; 1];
            let (r, _) = async_std::task::block_on(Socket::read(&*b, &mut byte));
            assert_eq!(r, Ok(1));
            assert_eq!(acct.inflight(), 0, "nothing in flight after the read");
            assert_eq!(Arc::strong_count(&passed), 1, "the passed file is closed");
            drop((a, b));
        });
    }

    #[test]
    fn passed_descriptors_the_peer_never_reads_go_back_with_the_socket() {
        as_a_process_limited_to(45_209, 0, |acct| {
            let a = UnixSocketState::new();
            let b = UnixSocketState::new();
            UnixSocketState::connect_pair(&a, &b);
            let file = || -> Arc<dyn crate::fs::FileLike> { UnixSocketState::new() };
            let mut fds = alloc::vec![file(), file()];
            assert_eq!(Socket::send_msg(&*a, b"x", None, &mut fds), Ok(1));
            assert_eq!(acct.inflight(), 2);
            drop((a, b));
            assert_eq!((acct.inflight(), charged(acct)), (0, 0));
        });
    }

    #[test]
    fn record_locks_are_charged_to_their_taker_and_a_split_needs_room() {
        use crate::fs::record_lock::{release_description, setlk, LockRequest, HELD_COST};
        as_a_process_limited_to(45_208, 2 * HELD_COST, |acct| {
            let key = (usize::MAX - 3, 1);
            let r = |exclusive, start, end| LockRequest {
                exclusive,
                start,
                end,
                owner: 0xF10C,
                ofd: true,
            };
            assert_eq!(setlk(key, &r(true, 0, 10), false), Ok(true));
            assert_eq!(charged(acct), HELD_COST);
            // Every other byte: one more lock fits, the next is ENOLCK.
            assert_eq!(setlk(key, &r(true, 20, 30), false), Ok(true));
            assert_eq!(
                setlk(key, &r(true, 40, 50), false),
                Err(crate::error::LxError::ENOLCK)
            );
            // A hole needs a lock for the far piece, and leaves both as they were.
            assert_eq!(
                setlk(key, &r(true, 4, 6), true),
                Err(crate::error::LxError::ENOLCK)
            );
            assert_eq!(charged(acct), 2 * HELD_COST);
            // Filling the gap merges all into one, and gives a lock back.
            assert_eq!(setlk(key, &r(true, 10, 20), false), Ok(true));
            assert_eq!(charged(acct), HELD_COST);
            release_description(0xF10C);
            assert_eq!(charged(acct), 0);
        });
    }

    /// Trimming a lock from its own start takes no new lock: the piece that
    /// survives is the far one, and it keeps the charge the whole lock held.
    /// Counting it as a split asks for room that is not needed, and an
    /// `F_UNLCK` of bytes the caller already owns comes back `ENOLCK` at the
    /// limit -- a process unable to let go of its own lock.
    #[test]
    fn trimming_a_lock_from_its_own_start_needs_no_new_room() {
        use crate::fs::record_lock::{release_description, setlk, LockRequest, HELD_COST};
        as_a_process_limited_to(45_209, HELD_COST, |acct| {
            let key = (usize::MAX - 4, 1);
            let r = |start, end| LockRequest {
                exclusive: true,
                start,
                end,
                owner: 0xF10D,
                ofd: true,
            };
            assert_eq!(setlk(key, &r(0, 100), false), Ok(true));
            assert_eq!(
                charged(acct),
                HELD_COST,
                "one lock, and no room for another"
            );
            assert_eq!(
                setlk(key, &r(0, 50), true),
                Ok(true),
                "the head is trimmed with the room the lock already has"
            );
            assert_eq!(charged(acct), HELD_COST);
            // The same from the far end: the near piece keeps the charge.
            assert_eq!(setlk(key, &r(80, 200), true), Ok(true));
            assert_eq!(charged(acct), HELD_COST);
            release_description(0xF10D);
            assert_eq!(charged(acct), 0);
        });
    }

    #[test]
    fn a_property_blob_is_charged_to_its_maker_until_it_goes() {
        use crate::fs::devfs::drm;
        let cost = crate::fs::devfs::drm_scheme::blob_cost(64);
        as_a_process_limited_to(45_207, cost, |acct| {
            let owner = 0xB10B_0001;
            let charge = || Charge::try_new(cost);
            let a = drm::create_blob_owned(alloc::vec![0; 64], true, owner, charge().unwrap());
            assert_eq!(charged(acct), cost);
            assert!(charge().is_err(), "a second one is over the limit");
            assert!(matches!(
                drm::destroy_blob(a, owner),
                drm::BlobDestroy::Destroyed
            ));
            assert_eq!(charged(acct), 0);
            drm::create_blob_owned(alloc::vec![0; 64], true, owner, charge().unwrap());
            drm::destroy_blobs_of(owner);
            assert_eq!(charged(acct), 0, "the fd closing frees it");
        });
    }

    #[test]
    fn a_semaphore_set_is_charged_to_its_maker_until_it_goes() {
        use crate::ipc::SemArray;
        let ten = SemArray::cost(10);
        as_a_process_limited_to(45_204, ten, |acct| {
            let set = SemArray::get_or_create(0, 10, 0o1600, 0, 0, &[]).unwrap();
            assert_eq!(charged(acct), ten);
            assert_eq!(
                SemArray::get_or_create(0, 1, 0o1600, 0, 0, &[]).err(),
                Some(crate::error::LxError::ENOMEM)
            );
            drop(set);
            assert_eq!(charged(acct), 0);
        });
    }

    #[test]
    fn epoll_entries_are_charged_to_the_epolls_maker() {
        use crate::fs::epoll::{Epoll, EpollEvent, EPITEM_COST};
        use crate::fs::{FileDesc, OpenFlags};
        as_a_process_limited_to(45_205, 2 * EPITEM_COST, |acct| {
            let ep = Epoll::new(OpenFlags::empty());
            let ev = EpollEvent { events: 1, data: 0 };
            let file = || -> Arc<dyn crate::fs::FileLike> { UnixSocketState::new() };
            const ADD: i32 = 1;
            const DEL: i32 = 2;
            const MOD: i32 = 3;
            ep.ctl(ADD, FileDesc::from(3usize), ev, Some(file()))
                .unwrap();
            ep.ctl(ADD, FileDesc::from(4usize), ev, Some(file()))
                .unwrap();
            assert_eq!(charged(acct), 2 * EPITEM_COST);
            assert_eq!(
                ep.ctl(ADD, FileDesc::from(5usize), ev, Some(file())),
                Err(crate::error::LxError::ENOMEM)
            );
            let f4 = ep.watched(FileDesc::from(4usize), 0).unwrap();
            ep.ctl(MOD, FileDesc::from(4usize), ev, Some(f4)).unwrap();
            assert_eq!(charged(acct), 2 * EPITEM_COST, "a MOD is no new entry");
            ep.ctl(DEL, FileDesc::from(3usize), ev, None).unwrap();
            assert_eq!(charged(acct), EPITEM_COST);
            drop(ep);
            assert_eq!(charged(acct), 0);
        });
    }

    /// The two ways an entry leaves besides `EPOLL_CTL_DEL`: a number closed
    /// and handed out again (an `EPOLL_CTL_ADD` of the new file replaces the
    /// stale entry) and the last close of a watched file. Each entry is
    /// charged once and given back once, whichever way it goes.
    #[test]
    fn epoll_entries_replaced_or_closed_give_their_charge_back_once() {
        use crate::fs::epoll::{Epoll, EpollEvent, EPITEM_COST};
        use crate::fs::{FileDesc, OpenFlags};
        as_a_process_limited_to(45_211, 2 * EPITEM_COST, |acct| {
            let ep = Epoll::new(OpenFlags::empty());
            let ev = EpollEvent { events: 1, data: 0 };
            let file = || -> Arc<dyn crate::fs::FileLike> { UnixSocketState::new() };
            const ADD: i32 = 1;
            let old = file();
            ep.ctl(ADD, FileDesc::from(3usize), ev, Some(old.clone()))
                .unwrap();
            // Number 3 closed and reused: the new file's ADD replaces it.
            let new = file();
            ep.ctl(ADD, FileDesc::from(3usize), ev, Some(new.clone()))
                .unwrap();
            assert_eq!(charged(acct), EPITEM_COST, "one entry, one charge");
            assert_eq!(ep.forget_closed(&old), 0, "the stale entry is gone");
            assert_eq!(ep.forget_closed(&new), 1);
            assert_eq!(charged(acct), 0, "a closed file's entry gave it back");
            ep.ctl(ADD, FileDesc::from(4usize), ev, Some(file()))
                .unwrap();
            ep.ctl(ADD, FileDesc::from(5usize), ev, Some(file()))
                .unwrap();
            assert_eq!(charged(acct), 2 * EPITEM_COST, "the quota is whole again");
            drop(ep);
            assert_eq!(charged(acct), 0);
        });
    }

    #[test]
    fn inotify_watches_are_charged_and_counted() {
        use crate::fs::{inotify::WATCH_COST, Inotify, OpenFlags};
        as_a_process_limited_to(45_206, 0, |acct| {
            let ino = Inotify::new(OpenFlags::empty());
            let a = ino.add_watch((7, 1), 2).unwrap();
            assert_eq!(
                ino.add_watch((7, 1), 2),
                Ok(a),
                "the same inode, the same watch"
            );
            ino.add_watch((7, 2), 2).unwrap();
            assert_eq!(charged(acct), 2 * WATCH_COST);
            assert_eq!(acct.inotify_watches(), 2);
            ino.rm_watch(a as i32).unwrap();
            assert_eq!(acct.inotify_watches(), 1);
            drop(ino);
            assert_eq!((charged(acct), acct.inotify_watches()), (0, 0));
        });
    }

    #[test]
    fn a_unix_send_over_the_quota_is_enomem_and_closing_gives_it_back() {
        as_a_process_limited_to(45_202, 64 * 1024, |acct| {
            let a = UnixSocketState::new();
            let b = UnixSocketState::new();
            UnixSocketState::connect_pair(&a, &b);
            let chunk = alloc::vec![7u8; 16 * 1024];
            let mut sent = 0;
            let refused = loop {
                match Socket::write(&*a, &chunk, None) {
                    Ok(n) => sent += n,
                    Err(e) => break e,
                }
                assert!(sent <= 64 * 1024, "the quota did not hold");
            };
            // Its bytes still queued: a full queue to the writer, which
            // waits for the reader rather than failing.
            assert_eq!(refused, crate::error::LxError::EAGAIN);
            assert_eq!(charged(acct), sent + RUN_COST);
            drop((a, b));
            assert_eq!(charged(acct), 0);
        });
    }

    /// Over its quota with bytes of its still queued, a writer is told the
    /// queue is full (`EAGAIN`, not writable) until the reader takes some,
    /// and may write again after: Linux sleeps in `sock_alloc_send_pskb`
    /// there. It answered `ENOMEM`, and stress-ng `sockpair` failed. With
    /// nothing queued there is no read to wait for, and it is `ENOMEM`.
    #[test]
    fn a_unix_send_over_the_quota_waits_for_the_reader_like_a_full_queue() {
        use crate::fs::FileLike;
        as_a_process_limited_to(45_203, 64 * 1024, |_| {
            let a = UnixSocketState::new();
            let b = UnixSocketState::new();
            UnixSocketState::connect_pair(&a, &b);
            let chunk = alloc::vec![7u8; 16 * 1024];
            let refused = loop {
                if let Err(e) = Socket::write(&*a, &chunk, None) {
                    break e;
                }
            };
            assert_eq!(
                refused,
                crate::error::LxError::EAGAIN,
                "a write over the quota with bytes queued failed instead of waiting"
            );
            assert!(
                !FileLike::poll(&*a, crate::fs::PollEvents::OUT)
                    .unwrap()
                    .write,
                "the writer is not told to wait for the reader"
            );
            let mut buf = alloc::vec![0u8; 16 * 1024];
            async_std::task::block_on(Socket::read(&*b, &mut buf))
                .0
                .unwrap();
            assert!(
                FileLike::poll(&*a, crate::fs::PollEvents::OUT)
                    .unwrap()
                    .write
            );
            assert!(Socket::write(&*a, &chunk[..1024], None).is_ok());
            drop((a, b));
        });
        as_a_process_limited_to(45_204, 1024, |_| {
            let a = UnixSocketState::new();
            let b = UnixSocketState::new();
            UnixSocketState::connect_pair(&a, &b);
            let chunk = alloc::vec![7u8; 16 * 1024];
            assert_eq!(
                Socket::write(&*a, &chunk, None).err(),
                Some(crate::error::LxError::ENOMEM)
            );
            drop((a, b));
        });
    }

    /// `too_many_unix_fds` lets a sender past the bound with
    /// `CAP_SYS_RESOURCE` **or** `CAP_SYS_ADMIN`, either one on its own.
    #[test]
    fn either_capability_lifts_the_bound_on_descriptors_in_flight() {
        use crate::process::{RLimit, CAP_SYS_ADMIN, RLIMIT_NOFILE};
        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            42_900,
            "kmem",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let thread = Thread::create_linux(&proc).unwrap();
        let lp = proc.linux();
        lp.rlimit(RLIMIT_NOFILE, Some(RLimit { cur: 4, max: 4096 }), true)
            .unwrap();
        lp.change_capabilities(|caps| {
            caps.effective &= !(1u64 << CAP_SYS_ADMIN);
            Ok(())
        })
        .unwrap();
        assert!(!lp.capable(CAP_SYS_ADMIN));
        async_std::task::block_on(async {
            kernel_hal::thread::set_current_thread(Some(thread.clone()));
            let over = InFlight::try_new(8).unwrap();
            assert_eq!(over.fds(), 8, "a first batch is never over the bound");
            let another = InFlight::try_new(1).unwrap();
            assert_eq!(
                another.fds(),
                1,
                "CAP_SYS_RESOURCE on its own lifts the bound"
            );
            kernel_hal::thread::set_current_thread(None);
        });
        thread.terminate_abandoned();
    }
}

/// What init and the -1000 servers charge may go into the reserve, but not
/// over their own limit.
#[test]
fn a_charge_in_the_reserve_still_keeps_to_its_limit() {
    let acct = KmemAccount::with_limit(2 * MIB);
    assert_eq!(acct.try_charge_in_reserve(MIB), Ok(()));
    assert_eq!(acct.try_charge_in_reserve(2 * MIB), Err(Refusal::Quota));
    assert_eq!(acct.charged(), MIB);
    let charge = Charge::try_to_with(Some(acct.clone()), MIB, true).unwrap();
    assert_eq!(acct.charged(), 2 * MIB);
    drop(charge);
    assert_eq!(acct.charged(), MIB);
}

/// The caller of a host test is no process at all, and so not one the
/// reserve is for.
#[test]
fn the_kernels_own_work_does_not_own_the_reserve() {
    assert!(!caller_owns_reserve());
}
