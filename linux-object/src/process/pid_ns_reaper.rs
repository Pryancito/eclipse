//! What a PID namespace's init is to the processes in it: the one orphans
//! go to (`pid_ns->child_reaper`), and the one whose death ends them all
//! (`zap_pid_ns_processes`); and the rest of who takes an orphan: its
//! parent, a subreaper, init.

use super::*;

pub(super) fn live_init() -> Option<Arc<Process>> {
    let init = ROOT_JOB.find_process(INIT_PID)?;
    if matches!(init.status(), Status::Exited(_)) {
        None
    } else {
        Some(init)
    }
}

/// Nearest live ancestor of `proc` that volunteered as a child subreaper via
/// `prctl(PR_SET_CHILD_SUBREAPER)` — prctl(2): orphans are reparented to it
/// instead of init (how session managers like tmux or `systemd --user` adopt
/// their descendants). The walk is capped so a corrupted parent chain can
/// never wedge the teardown path.
pub(super) fn nearest_live_subreaper(proc: &Arc<Process>) -> Option<Arc<Process>> {
    // Not past the init of its PID namespace (`find_new_reaper`).
    let stop = ns_init_of(proc);
    let mut cur = proc.try_linux()?.parent();
    for _ in 0..64 {
        let p = cur?;
        if Some(p.id()) == stop {
            return None;
        }
        if matches!(p.status(), Status::Exited(_)) {
            cur = p.try_linux()?.parent();
            continue;
        }
        match p.try_linux() {
            Some(lp) if lp.is_child_subreaper() => return Some(p),
            Some(lp) => cur = lp.parent(),
            None => return None,
        }
    }
    None
}

/// Choose who reaps a terminating child: its real parent while that parent is
/// still alive, otherwise the nearest live subreaper ancestor, otherwise INIT
/// (PID 1) — orphan reparenting. Returns `None` when nobody can take it (no
/// living parent, subreaper or init), so the exit status is dropped instead of
/// being leaked onto a dead process that will never `wait` for it.
pub(super) fn reaper_for(parent: &Arc<Process>) -> Option<Arc<Process>> {
    if !matches!(parent.status(), Status::Exited(_)) {
        return Some(parent.clone());
    }
    if let Some(subreaper) = nearest_live_subreaper(parent) {
        return Some(subreaper);
    }
    // Parent already gone: hand the child to PID 1 (init), unless the parent
    // *is* init (it is exiting → the system is going down anyway).
    let init = ns_reaper(parent)?;
    if init.id() == parent.id() {
        None
    } else {
        Some(init)
    }
}

/// The init of `proc`'s PID namespace, alive, to take its orphans
/// (`find_new_reaper`); the machine's init in the machine's namespace; and
/// nobody in a namespace whose init has died, whose processes are being
/// killed anyway.
pub(super) fn ns_reaper(proc: &Arc<Process>) -> Option<Arc<Process>> {
    let Some(lp) = proc.try_linux() else {
        return live_init();
    };
    let ns = lp.pid_ns();
    if ns.is_initial() {
        return live_init();
    }
    // Once its init has died, nobody outside takes what is left: Linux's
    // init reaps every one of them before its own death is reported
    // (`zap_pid_ns_processes`), so none of them is ever seen from above. Here
    // their exits are dropped, as for any process nobody can wait for. Handed
    // to the machine's init, they stayed zombies a `getpgid` still found
    // after the namespace's init was reaped (LTP pidns05).
    if ns.is_dying() {
        return None;
    }
    match ns.init().and_then(find_task) {
        Some(p) if !matches!(p.status(), Status::Exited(_)) => Some(p),
        _ => live_init(),
    }
}

/// The init of `proc`'s PID namespace, past which a search for a
/// subreaper does not go: what is above it is outside the namespace.
pub(super) fn ns_init_of(proc: &Arc<Process>) -> Option<KoID> {
    let ns = proc.try_linux()?.pid_ns();
    if ns.is_initial() {
        None
    } else {
        ns.init()
    }
}

/// `dying` is the init of its PID namespace: nothing new is made there,
/// and every process left in it is killed, as by a `SIGKILL` from the
/// kernel (`zap_pid_ns_processes`). Their deaths then go to their parents,
/// or past them to the init above, by the usual rules.
pub(super) fn zap_pid_ns_if_init(dying: &Arc<Process>) {
    let Some(lp) = dying.try_linux() else {
        return;
    };
    let ns = lp.pid_ns();
    if ns.is_initial() || ns.init() != Some(dying.id()) {
        return;
    }
    ns.mark_dying();
    let code = exit_code_killed_by(LinuxSignal::SIGKILL as u8);
    for (_, koid) in ns.members() {
        if koid == dying.id() {
            continue;
        }
        // A thread's number names no process here: its process is a member
        // too, and is killed as one.
        if let Some(p) = find_task(koid) {
            if !matches!(p.status(), Status::Exited(_)) {
                p.exit(code);
            }
        }
    }
}
