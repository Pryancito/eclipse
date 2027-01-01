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
    clear_dying();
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
    mark_dying(vec![77], 0);
    assert!(
        still_dying([12, 77, 90], 1),
        "a kill was allowed while the last victim was still alive"
    );
    clear_dying();
}

/// ... and once it is gone, the next kill may go ahead. The census is what
/// says so, not a flag the dying process clears: a process that is leaving
/// cannot be relied on to say so, and a flag nothing clears is a killer that
/// kills once per boot.
#[test]
fn once_the_victim_is_gone_the_next_kill_may_go_ahead() {
    let _g = DYING_TEST_LOCK.lock();
    mark_dying(vec![77], 0);
    assert!(
        !still_dying([12, 90], 1),
        "the killer kept waiting for a process that had already gone"
    );
    clear_dying();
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

/// [`job_of`] for any size of group: the tests of who is in a group take
/// small ones, and [`a_small_group_loses_only_its_victim`] the threshold.
fn group_of(victim: KoID, members: impl IntoIterator<Item = JobMember>) -> Vec<KoID> {
    job_at_least(victim, members, 1)
}

/// A filler that forked a watcher and a few helpers is not a spread
/// program: the victim goes alone. Eight others in its group are, and go
/// with it.
#[test]
fn a_small_group_loses_only_its_victim() {
    let mut members = vec![member(10, 0, 0), member(20, 0, 10)];
    for pid in 21..21 + OOM_GROUP_MIN as KoID - 1 {
        members.push(member(pid, 20, 10));
    }
    assert!(job_of(20, members.clone()).is_empty());
    members.push(member(99, 20, 10));
    assert_eq!(job_of(20, members).len(), OOM_GROUP_MIN);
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
    let mut job = group_of(201, [shell, filler, child_a, child_b, other_job]);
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
    let job = group_of(402, [member(400, 400, 1), protected, member(402, 400, 1)]);
    assert_eq!(
        job,
        vec![400],
        "only the killable member that leads no session"
    );
    assert!(group_of(500, [member(500, 0, 1)]).is_empty());
    assert!(
        group_of(999, [member(500, 0, 1)]).is_empty(),
        "a victim gone"
    );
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
    mark_dying(vec![PID], 1_000);
    assert!(
        still_dying(census().iter().map(|p| p.id()), 1_001),
        "the killer went on while its victim's memory had not come back"
    );
    clear_dying();
}

/// A victim that has not left after its grace is stuck (a thread in a wait
/// `SIGKILL` does not end): the killer stops waiting for it rather than
/// waiting for the rest of the boot while every fault gives up.
#[test]
fn a_victim_stuck_past_its_grace_no_longer_holds_kills_back() {
    let _g = DYING_TEST_LOCK.lock();
    mark_dying(vec![77], 10_000);
    assert!(still_dying([77], 10_000 + OOM_VICTIM_GRACE_MS - 1));
    assert!(
        !still_dying([77], 10_000 + OOM_VICTIM_GRACE_MS),
        "the killer waited past the grace for a victim that is not leaving"
    );
    clear_dying();
}

/// The victim and two members of its process group, as the census sees
/// them: one session leader above them that the kill leaves alone.
fn killed_group() -> Vec<KoID> {
    let members = [
        member(10, 0, 0),  // the shell: a session leader, never in the job
        member(20, 0, 10), // the victim, leader of its group
        member(21, 20, 10),
        member(22, 20, 10),
    ];
    let job = group_of(20, members);
    assert_eq!(job, [21, 22]);
    signalled_by_kill(20, &job)
}

/// The kill takes a group, and the group's members leave at their own pace:
/// the victim gone first is not the group's memory back. Watching the
/// victim's pid alone, the next shortage took another process while two
/// members were still tearing down.
#[test]
fn a_group_member_still_leaving_holds_the_next_kill_back_after_its_leader_left() {
    let _g = DYING_TEST_LOCK.lock();
    mark_dying(killed_group(), 0);
    assert!(
        still_dying([10, 21, 22, 90], 1),
        "the victim left, two of its group had not, and the killer went on"
    );
    assert!(
        still_dying([10, 22, 90], 1),
        "one member of the group still leaving must hold the next kill back"
    );
    clear_dying();
}

/// Once the last of the group has left, the next kill may go ahead.
#[test]
fn once_the_whole_group_is_gone_the_next_kill_may_go_ahead() {
    let _g = DYING_TEST_LOCK.lock();
    mark_dying(killed_group(), 0);
    assert!(
        !still_dying([10, 90], 1),
        "the group is gone, the killer waited on"
    );
    clear_dying();
}

/// A member stuck past the grace (a thread in a wait `SIGKILL` does not end)
/// stops holding kills back, as a stuck victim does: one grace for the
/// group, from the kill.
#[test]
fn a_group_member_stuck_past_the_grace_no_longer_holds_kills_back() {
    let _g = DYING_TEST_LOCK.lock();
    mark_dying(killed_group(), 5_000);
    assert!(still_dying([22], 5_000 + OOM_VICTIM_GRACE_MS - 1));
    assert!(
        !still_dying([22], 5_000 + OOM_VICTIM_GRACE_MS),
        "the killer waited past the grace for a member that is not leaving"
    );
    // And it is never picked again (`MMF_OOM_SKIP`): `select_and_kill`
    // leaves every pid of the last kill out of the ranking.
    assert!(dying_pids().contains(&22));
    clear_dying();
}

/// A process stuck past its grace stays out of the ranking after the next
/// kill, too. Remembering only the last kill, two processes no `SIGKILL`
/// could end (VT shells whose program was never found) were killed turn
/// about every grace for half a minute, while the stress test filling
/// memory was never picked.
#[test]
fn a_victim_stuck_past_its_grace_is_never_picked_again_after_later_kills() {
    let _g = DYING_TEST_LOCK.lock();
    clear_dying();
    mark_dying(vec![105], 0);
    assert!(!still_dying([1, 105, 106], OOM_VICTIM_GRACE_MS));
    mark_dying(vec![106], OOM_VICTIM_GRACE_MS);
    assert!(!still_dying([1, 105, 106], 2 * OOM_VICTIM_GRACE_MS));
    let skipped = dying_pids();
    assert!(
        skipped.contains(&105) && skipped.contains(&106),
        "a stuck victim was forgotten by the next kill: {:?}",
        skipped
    );
    // Gone from the census, its pid is free for a new process.
    mark_dying(Vec::new(), 3 * OOM_VICTIM_GRACE_MS);
    assert!(!still_dying([1, 106], 3 * OOM_VICTIM_GRACE_MS));
    assert_eq!(dying_pids(), [106]);
    clear_dying();
}

/// Every process the kill signalled is a victim to the fault path: a
/// faulting thread of a member stops waiting for memory, as one of the
/// victim does. The session leader and the rest of the machine are not.
#[test]
fn every_member_of_the_killed_group_is_an_oom_victim() {
    let _g = DYING_TEST_LOCK.lock();
    mark_dying(killed_group(), 0);
    for pid in [20, 21, 22] {
        assert!(is_oom_victim(pid), "pid {} was killed with the group", pid);
    }
    for pid in [0, 10, 90] {
        assert!(!is_oom_victim(pid), "pid {} was not killed", pid);
    }
    clear_dying();
    assert!(!is_oom_victim(20));
}

/// The group the kill records is the group it signals: protected processes
/// and session leaders keep the rules they had, and are neither signalled
/// nor waited for.
#[test]
fn protected_processes_and_session_leaders_are_not_in_the_killed_group() {
    let mut init_starts = member(31, 20, 10);
    init_starts.killable = false; // at OOM_SCORE_ADJ_MIN
    let members = [
        member(10, 0, 0),
        member(20, 0, 10),
        member(21, 20, 10),
        init_starts,
        member(32, 20, 0), // a session leader that shares the group
    ];
    let job = group_of(20, members);
    assert_eq!(signalled_by_kill(20, &job), [20, 21]);
}

/// The same with real processes: the victim has finished terminating and
/// left its job, a member of its group exited but still has a thread on its
/// way out. The killer waits for the member.
#[test]
fn a_real_member_not_yet_torn_down_holds_the_kill_back_once_its_leader_is_gone() {
    use crate::thread::ThreadExt;
    let _g = DYING_TEST_LOCK.lock();
    const LEADER: KoID = 57_711;
    const MEMBER: KoID = 57_712;
    let member = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        MEMBER,
        "member",
        LinuxProcess::new(rcore_fs_ramfs::RamFS::new(), 0),
    )
    .unwrap();
    let _thread = Thread::create_linux(&member).unwrap();
    member.exit(9);
    assert!(ROOT_JOB.find_process(MEMBER).is_some());
    assert!(
        ROOT_JOB.find_process(LEADER).is_none(),
        "the leader has left (never created here)"
    );
    mark_dying(vec![LEADER, MEMBER], 1_000);
    assert!(
        still_dying(census().iter().map(|p| p.id()), 1_001),
        "the leader was gone and the killer went on with a member still leaving"
    );
    clear_dying();
}

/// A victim still giving RAM back is leaving, not stuck: the grace counts
/// from the last megabyte it gave back. On real hardware the killer took
/// ollama, then Xwayland and labwc, then etcher, the portal and the
/// terminal, each almost exactly the grace after the last, while each was
/// still tearing down.
#[test]
fn a_victim_still_giving_memory_back_is_waited_for_past_the_grace() {
    let _g = DYING_TEST_LOCK.lock();
    const GIB: usize = 1 << 30;
    mark_dying_at(vec![77], 0, Some(40 * GIB), None);
    // Half a grace in, a gigabyte has come back.
    assert!(still_dying_at(
        [77],
        OOM_VICTIM_GRACE_MS / 2,
        Some(39 * GIB)
    ));
    // Past the grace from the kill, but not from the gigabyte.
    assert!(
        still_dying_at([77], OOM_VICTIM_GRACE_MS + 10, Some(39 * GIB)),
        "the killer gave up on a victim that was still giving memory back"
    );
    // Nothing more comes back: a grace after the last gigabyte it is stuck.
    assert!(!still_dying_at(
        [77],
        OOM_VICTIM_GRACE_MS / 2 + OOM_VICTIM_GRACE_MS,
        Some(39 * GIB)
    ));
    clear_dying();
}

/// Less than a megabyte back is noise (other processes), not the victim
/// leaving.
#[test]
fn a_trickle_of_memory_does_not_keep_a_stuck_victim_waited_for() {
    let _g = DYING_TEST_LOCK.lock();
    mark_dying_at(vec![77], 0, Some(100 << 20), None);
    assert!(!still_dying_at(
        [77],
        OOM_VICTIM_GRACE_MS,
        Some((100 << 20) - PROGRESS_STEP / 2)
    ));
    clear_dying();
}

/// However much it gives back, a victim is waited for at most
/// `OOM_VICTIM_MAX_MS` from the kill.
#[test]
fn a_victim_is_never_waited_for_past_the_longest_wait() {
    assert!(grace_left(0, OOM_VICTIM_MAX_MS - 1, OOM_VICTIM_MAX_MS - 1));
    assert!(!grace_left(0, OOM_VICTIM_MAX_MS - 1, OOM_VICTIM_MAX_MS));
    assert!(grace_left(0, 0, OOM_VICTIM_GRACE_MS - 1));
    assert!(!grace_left(0, 0, OOM_VICTIM_GRACE_MS));
}

/// A kill for the kernel heap is worth repeating only if the last one gave
/// the heap room: when what fills it is not a process, every kill is a
/// program lost for nothing.
#[test]
fn a_heap_kill_helped_only_if_it_gave_the_heap_room() {
    assert!(!heap_kill_helped(0, 0));
    assert!(!heap_kill_helped(
        1 << 20,
        (1 << 20) + HEAP_KILL_MIN_GAIN - 1
    ));
    assert!(heap_kill_helped(1 << 20, (1 << 20) + HEAP_KILL_MIN_GAIN));
    // Room shrinking meanwhile is no help either.
    assert!(!heap_kill_helped(64 << 20, 1 << 20));
}

/// The heap's room at a kill made for it is taken by the next judgement
/// once, and a kill for RAM records none.
#[test]
fn only_a_heap_kill_is_judged_on_the_heap() {
    let _g = DYING_TEST_LOCK.lock();
    mark_dying_at(vec![77], 0, None, None);
    assert_eq!(DYING.lock().heap_room_at_kill, None);
    mark_dying_at(vec![77], 0, None, Some(4096));
    assert_eq!(DYING.lock().heap_room_at_kill.take(), Some(4096));
    assert_eq!(DYING.lock().heap_room_at_kill, None);
    clear_dying();
}

#[test]
fn a_fault_whose_pages_the_worker_moved_out_waits_instead_of_killing() {
    // The fault's own sweep gave nothing, but pages went to swap meanwhile:
    // frames were freed, so it faults again rather than kill.
    assert!(swap_moved(0, 10, 42));
    assert!(swap_moved(4096, 10, 10));
    // Nothing went anywhere: now the killer.
    assert!(!swap_moved(0, 10, 10));
}
