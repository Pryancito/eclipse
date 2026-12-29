//! Yama's ptrace restrictions (`/proc/sys/kernel/yama/ptrace_scope` and
//! `prctl(PR_SET_PTRACER)`), on top of the ordinary ptrace permission
//! check.
//!
//! - scope 0: the ordinary check only.
//! - scope 1 (the default, as on most distributions): `PTRACE_ATTACH` and
//!   `PTRACE_SEIZE` reach only a descendant of the caller, a process that
//!   named the caller (or an ancestor of it) with `PR_SET_PTRACER`, or any
//!   process with `CAP_SYS_PTRACE`.
//! - scope 2: only with `CAP_SYS_PTRACE`.
//! - scope 3: never; and the scope can no longer change.

use super::*;
use core::sync::atomic::AtomicU8;

/// The scope.
static SCOPE: AtomicU8 = AtomicU8::new(1);

/// The tracer a process allowed with `PR_SET_PTRACER`.
#[derive(Clone)]
enum Allowed {
    /// `PR_SET_PTRACER_ANY`.
    Any,
    /// One task: the exception goes with that thread, and ends when it does.
    Task(Weak<Thread>),
}

/// The exceptions, by tracee process.
static EXCEPTIONS: Mutex<BTreeMap<KoID, Allowed>> = Mutex::new(BTreeMap::new());

/// `PR_SET_PTRACER_ANY`, as the `unsigned long` argument of `prctl`.
pub const PR_SET_PTRACER_ANY: usize = usize::MAX;

/// The scope.
pub fn scope() -> u8 {
    SCOPE.load(Ordering::Relaxed)
}

/// Write the scope, from the text of the sysctl: 0 to 3, and nothing once
/// it is 3. `false` changes nothing.
pub fn set_scope(text: &str) -> bool {
    let Ok(v) = text.trim().parse::<u8>() else {
        return false;
    };
    if v > 3 || scope() == 3 {
        return false;
    }
    SCOPE.store(v, Ordering::Relaxed);
    true
}

/// `prctl(PR_SET_PTRACER, arg)` from process `tracee`: 0 drops the
/// exception, [`PR_SET_PTRACER_ANY`] allows anyone, any other value names
/// the tracer by tid. `EINVAL` for a tid that names nobody.
pub fn set_ptracer(tracee: KoID, arg: usize) -> LxResult<()> {
    let allowed = match arg {
        0 => {
            EXCEPTIONS.lock().remove(&tracee);
            return Ok(());
        }
        PR_SET_PTRACER_ANY => Allowed::Any,
        tid => {
            let thread = thread_of_tid(tid as KoID).ok_or(LxError::EINVAL)?;
            Allowed::Task(Arc::downgrade(&thread))
        }
    };
    EXCEPTIONS.lock().insert(tracee, allowed);
    Ok(())
}

/// Whether process `ancestor` is `proc` or one of its ancestors.
fn is_ancestor(ancestor: KoID, proc: &Arc<Process>) -> bool {
    let mut walker = Some(proc.clone());
    // A bound for a parent chain a race made circular.
    for _ in 0..4096 {
        let Some(p) = walker else {
            return false;
        };
        if p.id() == ancestor {
            return true;
        }
        walker = p.try_linux().and_then(|lp| lp.parent());
    }
    false
}

/// Whether `target` allowed `caller` with `PR_SET_PTRACER`.
fn exception_allows(caller: &Arc<Process>, target: KoID) -> bool {
    // Already its tracer: as good as an exception (`ptracer_exception_found`
    // asks `ptrace_parent` first), so a tracer keeps reaching a tracee that
    // took its exception back.
    let traced_by_caller = TRACEES
        .lock()
        .values()
        .any(|t| t.pid == target && t.tracer == caller.id());
    if traced_by_caller {
        return true;
    }
    let allowed = EXCEPTIONS.lock().get(&target).cloned();
    match allowed {
        None => false,
        Some(Allowed::Any) => true,
        Some(Allowed::Task(tracer)) => tracer.upgrade().is_some_and(|th| {
            use zircon_object::task::ThreadState;
            !matches!(th.state(), ThreadState::Dying | ThreadState::Dead)
                && is_ancestor(th.proc().id(), caller)
        }),
    }
}

/// Yama's answer for `PTRACE_ATTACH`/`PTRACE_SEIZE` of process `target` by
/// process `caller`, which has `CAP_SYS_PTRACE` or not.
pub fn may_attach(caller: &Arc<Process>, target: &Arc<Process>, cap_sys_ptrace: bool) -> bool {
    match scope() {
        0 => true,
        1 => {
            cap_sys_ptrace
                || is_ancestor(caller.id(), target)
                || exception_allows(caller, target.id())
        }
        2 => cap_sys_ptrace,
        _ => false,
    }
}

/// Yama's answer for `PTRACE_TRACEME` to a parent that has
/// `CAP_SYS_PTRACE` or not.
pub fn may_traceme(parent_cap_sys_ptrace: bool) -> bool {
    match scope() {
        0 | 1 => true,
        2 => parent_cap_sys_ptrace,
        _ => false,
    }
}

/// An `execve` in thread `caller`, not the leader, of process `proc` ran
/// the image on in `leader`: the old leader is gone, and with it the
/// exceptions the process made; an exception naming `caller` as the tracer
/// goes on naming the thread the image now runs in.
pub fn leader_replaced(proc: KoID, caller: &Thread, leader: &Arc<Thread>) {
    let mut all = EXCEPTIONS.lock();
    all.remove(&proc);
    for allowed in all.values_mut() {
        if let Allowed::Task(t) = allowed {
            if t.upgrade().is_some_and(|th| th.id() == caller.id()) {
                *t = Arc::downgrade(leader);
            }
        }
    }
}

/// Process `pid` is gone: its exception with it.
pub fn process_gone(pid: KoID) {
    EXCEPTIONS.lock().remove(&pid);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scope_takes_0_to_3_and_3_is_for_good() {
        let before = scope();
        assert!(!set_scope("4"));
        assert!(!set_scope("x"));
        assert!(set_scope("0\n"));
        assert_eq!(scope(), 0);
        assert!(set_scope("1"));
        assert_eq!(scope(), 1);
        SCOPE.store(before, Ordering::Relaxed);
    }

    #[test]
    fn an_unknown_tracer_is_einval_and_zero_clears() {
        assert!(matches!(
            set_ptracer(0x7fff_fff0, 123_456_789),
            Err(LxError::EINVAL)
        ));
        set_ptracer(0x7fff_fff0, PR_SET_PTRACER_ANY).unwrap();
        assert!(EXCEPTIONS.lock().contains_key(&0x7fff_fff0));
        set_ptracer(0x7fff_fff0, 0).unwrap();
        assert!(!EXCEPTIONS.lock().contains_key(&0x7fff_fff0));
    }
}
