//! `RLIMIT_NPROC`: who counts toward a user's tasks, and when one more is
//! refused.
//!
//! Each test runs under a uid of its own, so the census of the whole machine
//! -- and the count `reserve_task` holds them to -- holds only what that
//! test made.
//! Fixed pids live in 45_30x here; they are a global table, so every file
//! that pins one has its own range.

extern crate std;

use super::*;
use crate::thread::{LinuxThread, NewTask, ThreadExt};
use async_std::task::block_on;
use rcore_fs_ramfs::RamFS;

/// Whether one more thread of `proc` may start: its places are taken and
/// given straight back.
fn may_start(proc: &Arc<Process>) -> LxResult {
    proc.linux().reserve_task(NewTask::Thread).map(drop)
}

fn a_job() -> Arc<Job> {
    ROOT_JOB.create_child().unwrap()
}

/// A process of real uid `ruid` and effective uid `euid`, with `threads`
/// threads.
fn a_process(job: &Arc<Job>, pid: KoID, (ruid, euid): (u32, u32), threads: usize) -> Arc<Process> {
    let proc =
        Process::create_with_fixed_id_ext(job, pid, "nproc", LinuxProcess::new(RamFS::new(), 0))
            .unwrap();
    for _ in 0..threads {
        Thread::create_linux(&proc).unwrap();
    }
    proc.linux().set_resuid(ruid, euid, euid).unwrap();
    proc
}

/// A soft limit of `tasks`, under a hard one above it, so that reading the
/// wrong one of the two shows.
fn limit(proc: &Arc<Process>, tasks: u64) {
    let new = RLimit {
        cur: tasks,
        max: tasks + 10,
    };
    proc.linux().rlimit(RLIMIT_NPROC, Some(new), true).unwrap();
}

#[test]
fn every_thread_of_the_user_counts_and_nobody_else_s() {
    let job = a_job();
    a_process(&job, 45_301, (45_301, 45_301), 3);
    a_process(&job, 45_302, (45_301, 45_301), 1);
    a_process(&job, 45_303, (45_302, 45_302), 2);

    assert_eq!(tasks_of_user_in(&job, 45_301), 4);
    assert_eq!(tasks_of_user_in(&job, 45_302), 2);
    assert_eq!(tasks_of_user_in(&job, 45_303), 0);
    assert_eq!(
        tasks_of_user(45_301),
        4,
        "the machine's census is the job's: nobody else runs as this user"
    );
}

/// The real uid is the one charged, as in Linux (`real_cred->user`).
#[test]
fn the_real_uid_is_the_one_charged() {
    let job = a_job();
    a_process(&job, 45_304, (45_304, 45_305), 2);

    assert_eq!(tasks_of_user_in(&job, 45_304), 2);
    assert_eq!(tasks_of_user_in(&job, 45_305), 0);
}

/// A zombie has left the job, and still counts until it is reaped
/// (`release_task`).
#[test]
fn a_zombie_counts_until_it_is_reaped() {
    let job = a_job();
    let parent = a_process(&job, 45_306, (0, 0), 1);
    let child = Process::fork_from(&parent).unwrap();
    let pid = child.id();
    child.linux().set_resuid(45_306, 45_306, 45_306).unwrap();
    let other = Process::fork_from(&parent).unwrap();
    other.linux().set_resuid(45_307, 45_307, 45_307).unwrap();
    child.exit(0);
    other.exit(0);
    drop((child, other));

    assert_eq!(tasks_of_user_in(&job, 45_306), 1, "the zombie");
    assert_eq!(tasks_of_user_in(&job, 45_307), 1, "the other user's zombie");
    assert_eq!(
        block_on(wait_child(&parent, pid, true, true)).map(|(status, _)| status),
        Ok(wait_status_exited(0))
    );
    assert_eq!(tasks_of_user_in(&job, 45_306), 0, "reaped, it is gone");
    assert_eq!(tasks_of_user_in(&job, 45_307), 1, "and only that one");
}

#[test]
fn one_more_task_is_refused_once_the_user_has_as_many_as_the_limit() {
    let proc = a_process(&a_job(), 45_308, (45_308, 45_308), 2);

    limit(&proc, 3);
    assert_eq!(may_start(&proc), Ok(()), "2 of 3");
    Thread::create_linux(&proc).unwrap();
    assert_eq!(may_start(&proc), Err(LxError::EAGAIN), "3 of 3");
    limit(&proc, 0);
    assert_eq!(may_start(&proc), Err(LxError::EAGAIN));
}

#[test]
fn unlimited_lets_everything_through() {
    let proc = a_process(&a_job(), 45_309, (45_309, 45_309), 3);

    assert_eq!(may_start(&proc), Ok(()));
}

/// `p->real_cred->user != INIT_USER && !capable(CAP_SYS_RESOURCE) &&
/// !capable(CAP_SYS_ADMIN)`: a real root, or an effective one, is let past.
#[test]
fn root_real_or_effective_is_not_held_to_it() {
    let job = a_job();
    for (pid, ids) in [
        (45_310, (0, 0)),
        (45_311, (0, 45_311)),
        (45_312, (45_312, 0)),
    ] {
        let proc = a_process(&job, pid, ids, 2);
        limit(&proc, 0);
        assert_eq!(may_start(&proc), Ok(()), "{:?}", ids);
    }
}

/// The user's other processes count against this one's limit, and only the
/// user's.
#[test]
fn the_limit_is_held_against_the_whole_user() {
    let job = a_job();
    a_process(&job, 45_313, (45_313, 45_313), 2);
    a_process(&job, 45_314, (45_314, 45_314), 5);
    let proc = a_process(&job, 45_315, (45_313, 45_313), 1);

    limit(&proc, 4);
    assert_eq!(may_start(&proc), Ok(()), "3 of 4");
    limit(&proc, 3);
    assert_eq!(may_start(&proc), Err(LxError::EAGAIN), "3 of 3");
}

/// The count `reserve_task` holds a user to agrees with the census of what
/// that user has: threads of live processes, a process with none counts one,
/// a zombie one until it is reaped.
#[test]
fn the_count_agrees_with_the_census() {
    let job = a_job();
    let parent = a_process(&job, 45_316, (45_316, 45_316), 3);
    a_process(&job, 45_317, (45_316, 45_316), 1);
    assert_eq!(user_tasks(45_316), 4);
    assert_eq!(tasks_of_user_in(&job, 45_316), 4);

    let child = Process::fork_from(&parent).unwrap();
    let pid = child.id();
    assert_eq!(
        user_tasks(45_316),
        5,
        "a child with no thread yet is a task"
    );
    Thread::create_linux(&child).unwrap();
    assert_eq!(user_tasks(45_316), 5, "its first thread is that task");
    child.exit(0);
    drop(child);
    assert_eq!(user_tasks(45_316), 5, "a zombie still counts");
    assert_eq!(tasks_of_user_in(&job, 45_316), 5);
    assert_eq!(
        block_on(wait_child(&parent, pid, true, true)).map(|(status, _)| status),
        Ok(wait_status_exited(0))
    );
    assert_eq!(user_tasks(45_316), 4, "reaped, it is gone");
    assert_eq!(tasks_of_user_in(&job, 45_316), 4);
}

/// `setresuid` moves the process's tasks to the new real uid, and leaves
/// the old one with nothing of it.
#[test]
fn a_new_real_uid_takes_the_tasks_along() {
    // An effective root, so that it may take any real uid.
    let proc = a_process(&a_job(), 45_318, (45_318, 0), 3);
    assert_eq!((user_tasks(45_318), user_tasks(45_319)), (3, 0));
    proc.linux().set_resuid(45_319, 45_319, 45_319).unwrap();
    assert_eq!((user_tasks(45_318), user_tasks(45_319)), (0, 3));
    assert_eq!(proc.linux().user_tasks().charged(), (45_319, 3));
}

/// A reservation that was never spent -- the `clone` failed before it made
/// the task -- gives its place back; one that was spent is the task's.
#[test]
fn an_unspent_reservation_gives_its_place_back() {
    let proc = a_process(&a_job(), 45_320, (45_320, 45_320), 1);
    limit(&proc, 2);
    let reserved = proc.linux().reserve_task(NewTask::Thread).unwrap();
    assert_eq!(reserved.holds(), (true, false, true));
    assert_eq!(user_tasks(45_320), 2);
    assert_eq!(may_start(&proc), Err(LxError::EAGAIN), "the place is taken");
    drop(reserved);
    assert_eq!(user_tasks(45_320), 1);

    let mut reserved = proc.linux().reserve_task(NewTask::Thread).unwrap();
    let thread =
        Thread::create_linux_reserved(&proc, LinuxThread::initial(), &mut reserved).unwrap();
    assert_eq!(reserved.holds(), (false, false, false), "all spent");
    drop(reserved);
    assert_eq!(user_tasks(45_320), 2, "the thread holds it now");
    assert_eq!(may_start(&proc), Err(LxError::EAGAIN));
    thread.terminate_abandoned();
    drop(thread);
    assert_eq!(user_tasks(45_320), 1, "and gives it back when it goes");
    assert_eq!(may_start(&proc), Ok(()));
}

/// A `fork`'s reservation becomes the child: the process takes the user
/// place and the machine's process place, its first thread the thread place.
#[test]
fn a_fork_spends_its_reservation_on_the_child() {
    let parent = a_process(&a_job(), 45_321, (45_321, 45_321), 1);
    limit(&parent, 2);
    let mut reserved = parent.linux().reserve_task(NewTask::Process).unwrap();
    assert_eq!(reserved.holds(), (true, true, true));
    let child = Process::fork_reserved(&parent, false, None, &mut reserved).unwrap();
    assert_eq!(reserved.holds(), (true, false, false));
    Thread::create_linux_reserved(&child, LinuxThread::initial(), &mut reserved).unwrap();
    assert_eq!(reserved.holds(), (false, false, false));
    drop(reserved);
    assert_eq!(user_tasks(45_321), 2);
    assert_eq!(may_start(&parent), Err(LxError::EAGAIN));
}

/// The race the census had: with one place left, threads that all ask at
/// once -- each holding what it got, as a `clone` does while it makes the
/// task -- get exactly one place between them, not one each.
#[test]
fn racing_creators_never_get_past_the_limit() {
    use std::sync::Barrier;
    const RACERS: usize = 16;
    for (pid, kind) in [(45_322, NewTask::Thread), (45_323, NewTask::Process)] {
        let uid = pid as u32;
        let proc = a_process(&a_job(), pid, (uid, uid), 2);
        limit(&proc, 5);
        let barrier = Arc::new(Barrier::new(RACERS));
        let racers: Vec<_> = (0..RACERS)
            .map(|_| {
                let (proc, barrier) = (proc.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    proc.linux().reserve_task(kind).ok()
                })
            })
            .collect();
        let won: Vec<_> = racers
            .into_iter()
            .filter_map(|racer| racer.join().unwrap())
            .collect();
        assert_eq!(
            won.len(),
            3,
            "{:?}: 2 tasks + 3 places = the limit of 5",
            kind
        );
        assert_eq!(user_tasks(uid), 5);
        drop(won);
        assert_eq!(user_tasks(uid), 2, "{:?}: every place given back", kind);
    }
}

/// Root and the capable are not held to the limit, but they are counted:
/// a uid that drops root later is held to the tasks it really has.
#[test]
fn root_is_counted_even_when_not_held() {
    let proc = a_process(&a_job(), 45_324, (45_324, 0), 1);
    limit(&proc, 1);
    let reserved: Vec<_> = (0..3)
        .map(|_| proc.linux().reserve_task(NewTask::Thread).unwrap())
        .collect();
    assert_eq!(user_tasks(45_324), 4);
    drop(reserved);
    assert_eq!(user_tasks(45_324), 1);
}
