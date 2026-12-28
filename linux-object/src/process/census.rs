//! The process census: who is alive, and the lookups that go through it.
//!
//! Every syscall that takes a pid, a process group or a user and has to find
//! out who that names comes through here: `kill(-pgid)`, `getpgid`,
//! `getsid`, `setpriority`, `sched_setaffinity` on somebody else, `setsid`'s
//! own veto, and the `/proc` listing. Linux keeps a hash table per pid type
//! (`pid->tasks[PIDTYPE_PGID]`) so each of those walks the group and nothing
//! else; here the only index is the job tree, so the census is built first
//! and filtered afterwards.
//!
//! That makes the cost of the census the cost of all of them, which is why
//! it lives in one file with its own bench family
//! (`linux-object/benches/process_census.rs`) and
//! [`all_live_processes_in`] as the seam those rows and the tests measure a
//! KNOWN tree through -- `all_live_processes` can only ever be asked about
//! the one root job, whose contents are whatever the rest of the system
//! happens to have running.

use super::*;
use crate::thread::NewTask;

/// The effective process group of every live process, for [`setsid_verdict`].
pub fn live_effective_pgids() -> Vec<KoID> {
    all_live_processes().iter().map(effective_pgid).collect()
}

/// `getpgid`: the effective process-group id of process `pid`, a zombie's
/// included -- it keeps the group it died in until it is reaped.
pub fn get_process_pgid(pid: KoID) -> LxResult<KoID> {
    Ok(effective_pgid(&find_task(pid).ok_or(LxError::ESRCH)?))
}

/// `tcsetpgrp(3)` (`TIOCSPGRP`): whether the caller may make `pgid` the
/// foreground group of its terminal, as `tiocspgrp` decides: a negative
/// number is `EINVAL`, one no live process is in is `ESRCH`, and a group of
/// another session is `EPERM`. Whether the terminal is the caller's
/// controlling one, which `tiocspgrp` asks between the first two, is
/// `crate::fs::ctty::tiocspgrp_verdict`'s question.
pub fn foreground_group_verdict(caller: &Arc<Process>, pgid: i32) -> LxResult<()> {
    if pgid < 0 {
        return Err(LxError::EINVAL);
    }
    let pgid = pgid as KoID;
    // `session_of_pgrp`: a member of the group, a zombie's included (it is
    // in its group until reaped), or else the process that pid names, group
    // leader or not -- `tiocspgrp` takes any pid of the caller's session.
    let member = all_live_processes()
        .into_iter()
        .chain(unreaped_zombies())
        .find(|p| effective_pgid(p) == pgid)
        .or_else(|| find_task(pgid))
        .ok_or(LxError::ESRCH)?;
    if effective_sid(&member) != effective_sid(caller) {
        return Err(LxError::EPERM);
    }
    Ok(())
}

/// `tcgetsid(3)` (`TIOCGSID`): the session a terminal belongs to, given the
/// foreground group it records and the process asking.
///
/// Linux `tiocgsid()` (drivers/tty/tty_jobctrl.c) answers
/// `pid_vnr(tty->session)`, and `ENOTTY` (`None` here) when the tty has no
/// session. That is `crate::fs::ctty::tiocgsid` now; this guess is what the
/// terminals still answer with `tty.ctty=0`, from before the controlling
/// terminal was recorded. The tty's session is found through its foreground
/// group: `tiocspgrp` only ever accepts a group of the tty's own session
/// ([`foreground_group_verdict`]), so any live member of that group names it.
/// With no foreground group, or none of its members left, the answer is the
/// caller's own session -- the same assumption `TIOCGPGRP`'s fallback makes,
/// that the caller is asking about its own controlling terminal. Both ioctls used to answer the
/// foreground GROUP here, so `tcgetsid(fd) != getsid(0)` as soon as a shell
/// put a job in the foreground.
pub fn terminal_session(fg_pgrp: i32, caller: Option<&Arc<Process>>) -> Option<KoID> {
    if fg_pgrp > 0 {
        let fg = fg_pgrp as KoID;
        if let Some(member) = all_live_processes()
            .into_iter()
            .find(|p| effective_pgid(p) == fg)
        {
            return Some(effective_sid(&member));
        }
    }
    caller.map(effective_sid)
}

/// `getsid`: the effective session id of process `pid`, as [`get_process_pgid`].
pub fn get_process_sid(pid: KoID) -> LxResult<KoID> {
    Ok(effective_sid(&find_task(pid).ok_or(LxError::ESRCH)?))
}

/// The process `pid` names as Linux's pid table answers: one that is alive,
/// or a zombie nobody has reaped yet (`find_task_by_vpid()`).
///
/// A zombie answered `ESRCH` to everybody but its parent's `kill`: it leaves
/// the job when its last thread is gone, so `getpgid`, `getsid`,
/// `pidfd_open` and `/proc/<pid>` could not find it, and `ps` never showed a
/// `<defunct>`. Such a zombie is where its reaper keeps it. And the other
/// way round, a process a `wait*` has already collected can still be in the
/// job finishing its teardown; its pid names nothing, as after Linux's
/// `release_task()`, and `kill(pid, 0)` right after the `waitpid` said it
/// was there.
pub fn find_task(pid: KoID) -> Option<Arc<Process>> {
    find_task_in(&ROOT_JOB, pid)
}

/// [`find_task`] over one job's subtree, for the tests.
pub fn find_task_in(job: &Arc<Job>, pid: KoID) -> Option<Arc<Process>> {
    let found = job.find_process(pid).or_else(|| {
        all_live_processes_in(job)
            .iter()
            .find_map(|parent| parent.try_linux()?.dead_child(pid))
    })?;
    let reaped = found.try_linux().is_some_and(|linux| linux.is_reaped());
    (!reaped).then_some(found)
}

/// The zombies nobody has reaped yet, in or out of the job: the processes
/// `/proc` lists besides the live ones.
pub fn unreaped_zombies() -> Vec<Arc<Process>> {
    unreaped_zombies_in(&ROOT_JOB)
}

/// [`unreaped_zombies`] over one job's subtree, for the tests.
pub fn unreaped_zombies_in(job: &Arc<Job>) -> Vec<Arc<Process>> {
    all_live_processes_in(job)
        .iter()
        .filter_map(|parent| parent.try_linux().map(|linux| linux.dead_children()))
        .flatten()
        .filter(|zombie| zombie.try_linux().is_none_or(|linux| !linux.is_reaped()))
        .collect()
}

/// Every process a pid still names: the live ones and the zombies nobody
/// has reaped. A walk over a process group or over a user's tasks visits a
/// zombie on Linux (`do_each_pid_thread`, `for_each_process_thread`) until
/// `release_task()`, and `getpriority(PRIO_PGRP)` counts it.
pub fn live_and_zombie_processes() -> Vec<Arc<Process>> {
    let mut procs = all_live_processes();
    procs.extend(unreaped_zombies());
    procs
}

/// The live process thread `tid` belongs to.
///
/// `kill(2)` takes a pid, and on Linux a pid is a TID: `kill_pid_info()`
/// finds the task with `pid_task(pid, PIDTYPE_PID)` and signals its whole
/// thread group, so `kill(gettid(), sig)` from any thread reaches its own
/// process. Here only the leader's id is its process's id (`create_linux`
/// hands it the pid); every other thread's id is one no process has, so a
/// lookup that only knew pids answered `ESRCH` when a worker thread named
/// itself -- or when anybody probed a worker's tid with `kill(tid, 0)`.
///
/// It walks the census, so it belongs on the path where the pid named no
/// process, not in front of it.
pub fn process_of_thread(tid: KoID) -> Option<Arc<Process>> {
    process_of_thread_in(&ROOT_JOB, tid)
}

/// [`process_of_thread`] over one job's subtree, for the tests.
pub fn process_of_thread_in(job: &Arc<Job>, tid: KoID) -> Option<Arc<Process>> {
    all_live_processes_in(job)
        .into_iter()
        .find(|proc| proc.thread_ids().contains(&tid))
}

/// The live thread `tid` names, anywhere on the machine, with its process.
///
/// `tkill(2)` is `find_task_by_vpid(tid)`: a tid is looked up across the
/// whole system, not inside the caller's process, and only then judged by
/// `check_kill_permission()`. Like [`process_of_thread`] it walks the census,
/// so it is for the call that did not find the tid at home.
pub fn find_thread(tid: KoID) -> Option<(Arc<Process>, Arc<Thread>)> {
    find_thread_in(&ROOT_JOB, tid)
}

/// [`find_thread`] over one job's subtree, for the tests.
pub fn find_thread_in(job: &Arc<Job>, tid: KoID) -> Option<(Arc<Process>, Arc<Thread>)> {
    let proc = process_of_thread_in(job, tid)?;
    let thread = proc.get_child(tid).ok()?.downcast_arc::<Thread>().ok()?;
    Some((proc, thread))
}

/// The live members of `job` and of every job under it, appended to `out`.
///
/// It asks each job for its members and its children DIRECTLY
/// ([`Job::processes`], [`Job::children`]). Asking for the ids and then
/// looking each one up -- which is what this did -- is the same answer for a
/// quadratic price, because the lookup is a linear scan of the very list the
/// ids came from. See the module doc for why that price is everybody's.
fn collect_live_processes(job: &Arc<Job>, out: &mut Vec<Arc<Process>>) {
    out.extend(
        job.processes()
            .into_iter()
            .filter(|proc| !matches!(proc.status(), Status::Exited(_))),
    );
    for child_job in job.children() {
        collect_live_processes(&child_job, out);
    }
}

/// All non-exited processes in the root job tree.
pub fn all_live_processes() -> Vec<Arc<Process>> {
    all_live_processes_in(&ROOT_JOB)
}

/// The same census of any one job's subtree, which is what the benches and
/// the tests can hold still: the root job holds whatever else is running.
pub fn all_live_processes_in(job: &Arc<Job>) -> Vec<Arc<Process>> {
    let mut processes = Vec::new();
    collect_live_processes(job, &mut processes);
    processes
}

/// The process `pid` names, exited or not.
///
/// `find_task_by_vpid()`: the lookup a syscall that takes a pid does before
/// it can ask anything else about it.
pub fn find_process(pid: KoID) -> Option<Arc<Process>> {
    ROOT_JOB.find_process(pid)
}

/// How many tasks user `uid` has on the machine: what `RLIMIT_NPROC` is held
/// against.
///
/// Linux counts TASKS, not processes -- `copy_creds` charges every new one to
/// its real uid, a thread like any other -- and lets one go only in
/// `release_task`, so a zombie still counts until somebody reaps it. A zombie
/// has left the job here, so it is looked for where its parent keeps it.
pub fn tasks_of_user(uid: u32) -> usize {
    tasks_of_user_in(&ROOT_JOB, uid)
}

/// [`tasks_of_user`] over one job's subtree, for the tests.
pub fn tasks_of_user_in(job: &Arc<Job>, uid: u32) -> usize {
    all_live_processes_in(job)
        .iter()
        .filter_map(|proc| {
            let linux = proc.try_linux()?;
            let own = if linux.uid() == uid {
                proc.thread_count()
            } else {
                0
            };
            Some(own + linux.zombies_of_user(uid))
        })
        .sum()
}

impl LinuxProcess {
    /// `copy_process`'s `RLIMIT_NPROC` test, for one more task started by
    /// this process: `EAGAIN` once its real user has as many as its soft
    /// limit allows. Root, and a caller with `CAP_SYS_RESOURCE` or
    /// `CAP_SYS_ADMIN`, are not held to it, as in Linux, but their tasks are
    /// counted all the same.
    ///
    /// The answer is the places the task takes ([`TaskReservation`]), taken
    /// in the same step as each test: the machine-wide `threads-max` first,
    /// which holds root too, then the user's count ([`user_tasks`]). The
    /// call hands them to what it makes, and they go back if it makes
    /// nothing. This used to take a census before the task existed, so two
    /// `clone`s racing could both get the last place; the census
    /// ([`tasks_of_user`]) is what the count is checked against now.
    ///
    /// [`TaskReservation`]: crate::thread::TaskReservation
    pub fn reserve_task(&self, kind: NewTask) -> LxResult<crate::thread::TaskReservation> {
        let mut reserved = crate::thread::reserve_task_slots(kind)?;
        let limit = self
            .rlimit(RLIMIT_NPROC, None, false)
            .map_or(RLIM_INFINITY, |limit| limit.cur);
        let ruid = self.uid();
        let held = limit != RLIM_INFINITY
            && ruid != ROOT_UID
            && !self.capable(CAP_SYS_RESOURCE)
            && !self.capable(CAP_SYS_ADMIN);
        match UserUnit::charge(ruid, held.then_some(limit)) {
            Some(unit) => reserved.user = Some(unit),
            None => {
                info!(
                    "RLIMIT_NPROC: uid {} is at its limit of {} tasks",
                    ruid, limit
                );
                return Err(LxError::EAGAIN);
            }
        }
        Ok(reserved)
    }

    /// The dead child `pid` names, as long as this process keeps it: on file
    /// as a zombie, or exited and not on file yet. Only asked about a pid the
    /// job no longer has, so a child found in the live table is a dead one.
    /// Where `waitpid(-pgid)` looks for a zombie child's group: moved with
    /// the zombie by a `setpgid` on it.
    pub(crate) fn refile_zombie_pgid(&self, pid: KoID, pgid: KoID) {
        if let Some(zombie) = self.inner.lock().reaped_children.get_mut(&pid) {
            zombie.pgid = pgid;
        }
    }

    fn dead_child(&self, pid: KoID) -> Option<Arc<Process>> {
        let inner = self.inner.lock();
        match inner.reaped_children.get(&pid) {
            Some(zombie) => zombie._wears_pid.clone(),
            None => inner.children.get(&pid).cloned(),
        }
    }

    /// Every dead child this process keeps, as [`Self::dead_child`]. The
    /// status of a live-table one is read after the lock is let go.
    fn dead_children(&self) -> Vec<Arc<Process>> {
        let (mut zombies, children): (Vec<_>, Vec<_>) = {
            let inner = self.inner.lock();
            (
                inner
                    .reaped_children
                    .values()
                    .filter_map(|zombie| zombie._wears_pid.clone())
                    .collect(),
                inner.children.values().cloned().collect(),
            )
        };
        zombies.extend(
            children
                .into_iter()
                .filter(|child| matches!(child.status(), Status::Exited(_))),
        );
        zombies
    }

    /// The children of this process that are zombies of user `uid`.
    ///
    /// The zombies are taken out under the lock and asked their uid after it
    /// is let go: their lock is not to be taken under their parent's.
    fn zombies_of_user(&self, uid: u32) -> usize {
        let zombies: Vec<Arc<Process>> = self
            .inner
            .lock()
            .reaped_children
            .values()
            .filter_map(|zombie| zombie._wears_pid.clone())
            .collect();
        zombies
            .iter()
            .filter(|zombie| zombie.try_linux().is_some_and(|linux| linux.uid() == uid))
            .count()
    }
}

#[cfg(test)]
mod nproc_tests;

#[cfg(test)]
mod zombie_lookup_tests;
