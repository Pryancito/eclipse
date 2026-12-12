//! The two decisions a kill is: whom, and whether to kill at all. Both are
//! taken on numbers rather than on a machine, which is what lets them be
//! tested here -- a host test has no job tree to fill with processes.

use super::*;

/// Serializes the tests that drive [`DYING`], which is one figure for the
/// machine and cannot be built per test.
static DYING_TEST_LOCK: lock::Mutex<()> = lock::Mutex::new(());

fn v(pid: KoID, score: u64, held_bytes: u64) -> Victim {
    Victim {
        pid,
        score,
        held_bytes,
    }
}

#[test]
fn with_nobody_to_pick_there_is_no_victim() {
    assert_eq!(worst_of([]), None);
}

#[test]
fn the_worst_score_is_the_one_picked() {
    let worst = worst_of([
        v(10, 700, 1 << 20),
        v(11, 1400, 2 << 20),
        v(12, 900, 9 << 20),
    ]);
    assert_eq!(worst, Some(v(11, 1400, 2 << 20)), "not the worst score");
}

/// A score of zero is not a candidate at all: that is how `init` and a process
/// at `OOM_SCORE_ADJ_MIN` are kept unpickable rather than merely unlikely, and
/// `oom_badness` answers zero for exactly those two.
#[test]
fn a_process_scoring_zero_is_never_picked() {
    assert_eq!(worst_of([v(1, 0, 512 << 20)]), None, "init was picked");
    assert_eq!(
        worst_of([v(1, 0, 512 << 20), v(7, 4, 1 << 20)]),
        Some(v(7, 4, 1 << 20)),
        "the only candidate was passed over for one scoring zero"
    );
    assert_eq!(
        oom_badness(INIT_PID, 1000, 1 << 20, 1 << 20),
        0,
        "init scored above zero"
    );
    assert_eq!(
        oom_badness(42, OOM_SCORE_ADJ_MIN, 1 << 20, 1 << 20),
        0,
        "a process at the floor scored above zero"
    );
}

/// Ties are broken on held bytes and then on the pid, so that the same machine
/// in the same state kills the same process. A tie broken by the order the job
/// tree happened to be walked in makes an OOM report nobody can reproduce.
#[test]
fn a_tie_is_broken_on_what_is_held_and_then_on_the_pid() {
    // The LOWER pid holds more, so held bytes and pid disagree and only a
    // ranking that reads held bytes can pick the right one.
    assert_eq!(
        worst_of([v(10, 1400, 8 << 20), v(11, 1400, 1 << 20)]),
        Some(v(10, 1400, 8 << 20)),
        "the tie did not go to the one holding more"
    );
    // Reversed input order, same answer: the ranking is not the walk's.
    assert_eq!(
        worst_of([v(11, 1400, 1 << 20), v(10, 1400, 8 << 20)]),
        Some(v(10, 1400, 8 << 20)),
        "the answer depended on the order the rows came in"
    );
    // A complete tie, both ways round: the higher pid, whichever order the
    // rows came in. Without the pid in the key the answer is simply the last
    // row, so one order would agree by accident.
    for rows in [
        [v(10, 1400, 4 << 20), v(11, 1400, 4 << 20)],
        [v(11, 1400, 4 << 20), v(10, 1400, 4 << 20)],
    ] {
        assert_eq!(
            worst_of(rows),
            Some(v(11, 1400, 4 << 20)),
            "a complete tie was not broken on the pid"
        );
    }
}

/// Nobody has been killed yet, so nothing is being waited for.
#[test]
fn with_nobody_killed_yet_a_kill_is_not_held_back() {
    let _g = DYING_TEST_LOCK.lock();
    DYING.store(0, Ordering::Relaxed);
    assert!(!still_dying([1, 2, 3], 1));
    // ... and pid 0 is not a pid: a machine whose process 0 was somehow alive
    // must not hold every kill back for ever.
    assert!(!still_dying([0], 1));
}

/// A victim that is still on the census is still on its way out, and a second
/// kill waits for it. `SIGKILL` is asynchronous -- it has to reach the
/// process, every thread has to leave the kernel, and only then do the pages
/// come back -- so without this a machine briefly short of memory loses every
/// process it has, in order of size.
#[test]
fn a_victim_that_has_not_left_yet_holds_the_next_kill_back() {
    let _g = DYING_TEST_LOCK.lock();
    mark_dying(77, 0);
    assert!(
        still_dying([12, 77, 90], 1),
        "a kill was allowed while the last victim was still alive"
    );
    DYING.store(0, Ordering::Relaxed);
}

/// ... and once it is gone, the next kill may go ahead. The census is what
/// says so, not a flag the dying process clears: a process that is leaving
/// cannot be relied on to say so, and a flag nothing clears is a killer that
/// kills once per boot.
#[test]
fn once_the_victim_is_gone_the_next_kill_may_go_ahead() {
    let _g = DYING_TEST_LOCK.lock();
    mark_dying(77, 0);
    assert!(
        !still_dying([12, 90], 1),
        "the killer kept waiting for a process that had already gone"
    );
    DYING.store(0, Ordering::Relaxed);
}

/// The badness itself, on the scale `/proc/<pid>/oom_score` reports: a process
/// of no size and no adjustment is 666, and the adjustment moves it by its
/// thousandths of all memory.
#[test]
fn the_badness_is_the_share_of_memory_held_plus_the_adjustment() {
    let total = 1_000_000u64;
    assert_eq!(oom_badness(9, 0, 0, total), 666, "the floor of the scale");
    assert_eq!(
        oom_badness(9, 0, total, total),
        (1000 + 1000) * 2 / 3,
        "a process holding all of memory is not at the top"
    );
    // An adjustment of +1000 counts as all of memory again, so the top of the
    // scale -- 2000 -- is a process that holds everything AND asks to be
    // picked first.
    assert_eq!(
        oom_badness(9, 1000, 0, total),
        (1000 + 1000) * 2 / 3,
        "the adjustment is not counted as all of memory"
    );
    assert_eq!(
        oom_badness(9, 1000, total, total),
        2000,
        "the top of the scale"
    );
    // A negative adjustment takes it down, and never below zero.
    assert!(
        oom_badness(9, -500, 0, total) < 666,
        "a negative adjustment did not help"
    );
}

/// A fault that found no memory waits for a victim that is dying or was just
/// killed, and fails only when nothing on the machine may be killed.
#[test]
fn a_fault_waits_for_a_kill_and_gives_up_only_with_nobody_to_kill() {
    assert_eq!(
        fault_oom_after(Kill::Killed(v(7, 900, 1 << 20))),
        FaultOom::Retry
    );
    assert_eq!(fault_oom_after(Kill::StillDying), FaultOom::Retry);
    assert_eq!(fault_oom_after(Kill::Nobody), FaultOom::GiveUp);
}

/// However long a victim takes to leave, the fault does not wait forever.
#[test]
fn a_fault_gives_up_after_its_retries() {
    assert_eq!(pagefault_out_of_memory(FAULT_OOM_RETRIES), FaultOom::GiveUp);
}

/// An `mmap` or a `fork` that waits for the heap gives up when a fault
/// would, and not before: a second was too short for a `fork` queued behind
/// other waiters.
#[test]
fn an_mmap_waiting_for_the_heap_gives_up_after_its_retries() {
    assert_eq!(heap_out_of_memory(HEAP_OOM_RETRIES), FaultOom::GiveUp);
    assert_eq!(HEAP_OOM_RETRIES, FAULT_OOM_RETRIES);
}

/// init and the servers at -1000 are the ones the heap's reserve is for.
#[test]
fn only_init_and_minus_1000_may_use_the_heap_reserve() {
    assert!(oom_unkillable(INIT_PID, 0));
    assert!(oom_unkillable(4242, OOM_SCORE_ADJ_MIN));
    assert!(!oom_unkillable(4242, 0));
    assert!(!oom_unkillable(4242, -999));
}

/// Each mapping is kernel heap, which no page shows: a process of 65 000
/// mappings must outscore an empty process, and one holding the same 4 MiB
/// of pages in fewer mappings.
#[test]
fn mappings_count_towards_what_a_process_holds() {
    let total = (1u64 << 30) / BADNESS_PAGE;
    let score = |held: u64| oom_badness(100, 0, held / BADNESS_PAGE, total);
    let empty = held_bytes(0, 0, 0, 0);
    let mapper = held_bytes(4 << 20, 0, 0, 65_000);
    let few = held_bytes(4 << 20, 0, 0, 10);
    assert_eq!(mapper, (4 << 20) + 65_000 * MAPPING_HEAP_BYTES);
    let picked = worst_of([
        v(1001, score(empty), empty),
        v(1002, score(few), few),
        v(1003, score(mapper), mapper),
    ]);
    assert_eq!(
        picked.map(|w| w.pid),
        Some(1003),
        "the mapper was not picked"
    );
}

#[test]
fn what_a_process_holds_saturates_instead_of_wrapping() {
    assert_eq!(held_bytes(u64::MAX, 1, 1, 1), u64::MAX);
    assert_eq!(held_bytes(0, 0, 0, u64::MAX), u64::MAX);
}

fn member(pid: KoID, pgid: KoID, sid: KoID) -> JobMember {
    JobMember {
        pid,
        pgid,
        sid,
        killable: true,
    }
}

/// A heap filler and its children share its process group: they go with it.
/// The shell that started it leads the session, and stays, even when it has
/// no job control and the job shares its group.
#[test]
fn the_victims_job_goes_with_it_but_not_its_session_leader() {
    let shell = member(100, 0, 0);
    let filler = member(200, 100, 100);
    let child_a = member(201, 100, 100);
    let child_b = member(202, 100, 100);
    let other_job = member(300, 300, 100);
    let mut job = job_of(201, [shell, filler, child_a, child_b, other_job]);
    job.sort();
    assert_eq!(job, vec![200, 202]);
}

/// init, a -1000 server, and a victim alone in its group take nobody.
#[test]
fn a_job_never_takes_what_the_killer_may_not() {
    let protected = JobMember {
        killable: false,
        ..member(401, 400, 1)
    };
    let job = job_of(402, [member(400, 400, 1), protected, member(402, 400, 1)]);
    assert_eq!(
        job,
        vec![400],
        "only the killable member that leads no session"
    );
    assert!(job_of(500, [member(500, 0, 1)]).is_empty());
    assert!(job_of(999, [member(500, 0, 1)]).is_empty(), "a victim gone");
}

/// A victim that has taken its `SIGKILL` is marked exited at once, but its
/// pages come back only when its last thread has left and its address
/// space is cleared, and until then it is still in its job. The killer
/// waits for that, not for the exit: asked of the live processes only, it
/// took a second process 20 ms after the first, while the first was still
/// giving its memory back.
#[test]
fn a_victim_exited_but_not_yet_torn_down_holds_the_next_kill_back() {
    use crate::thread::ThreadExt;
    let _g = DYING_TEST_LOCK.lock();
    const PID: KoID = 57_701;
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        PID,
        "victim",
        LinuxProcess::new(rcore_fs_ramfs::RamFS::new(), 0),
    )
    .unwrap();
    // A thread that has not left yet, as a thread still on its way out of
    // a system call is: the process is exited, not terminated.
    let _thread = Thread::create_linux(&proc).unwrap();
    proc.exit(9);
    assert!(matches!(proc.status(), Status::Exited(_)));
    assert!(
        ROOT_JOB.find_process(PID).is_some(),
        "the shape this test turns on: exited and still in its job"
    );
    assert!(
        !live_processes().iter().any(|p| p.id() == PID),
        "an exited process is not live"
    );
    mark_dying(PID, 1_000);
    assert!(
        still_dying(census().iter().map(|p| p.id()), 1_001),
        "the killer went on while its victim's memory had not come back"
    );
    DYING.store(0, Ordering::Relaxed);
}

/// A victim that has not left after its grace is stuck (a thread in a wait
/// `SIGKILL` does not end): the killer stops waiting for it rather than
/// waiting for the rest of the boot while every fault gives up.
#[test]
fn a_victim_stuck_past_its_grace_no_longer_holds_kills_back() {
    let _g = DYING_TEST_LOCK.lock();
    mark_dying(77, 10_000);
    assert!(still_dying([77], 10_000 + OOM_VICTIM_GRACE_MS - 1));
    assert!(
        !still_dying([77], 10_000 + OOM_VICTIM_GRACE_MS),
        "the killer waited past the grace for a victim that is not leaving"
    );
    DYING.store(0, Ordering::Relaxed);
}
