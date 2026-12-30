//! The one thread a forked child starts with --- and giving the child back
//! when it cannot be given one.
//!
//! Out of `task.rs` as its own module because of what it now holds: the undo.
//! A `clone` that answers an error made NO child, and this is the only place
//! in this kernel where a child exists before the call can still fail.
//!
//! The thread path says so in its own words, beside its
//! `terminate_abandoned`: *"the fork path above asks about the pidfd's word
//! before it forks, so it has no child to take back"*. That was true of the
//! pidfd and false of `CLONE_SETTLS`, whose `struct user_desc` is read in
//! `set_child_thread_pointer`, **after** `fork_from` has filed the child in
//! its parent's table and stamped it `Running`. The child then had no thread
//! and never would, so it never exited, never became a zombie and never left
//! the table: a live child, forever.
//!
//! What that costs the parent is not a leak but a wrong answer. A `wait`
//! asks `wait_child_any_interest`, which answers `ECHILD` only when NEITHER
//! the live table nor the zombies hold a candidate; with the phantom in the
//! live table it answers `EAGAIN` instead, which `wait4`/`waitid` turn into
//! **0**. So a 32-bit process that had reaped its only child was told, for
//! the rest of its life, "you have children, none of them ready" --- and a
//! loop written the way every shell writes it never ends. Found by the i386
//! probe in Eclipse: its step 85 expects `ECHILD` and got 0, in the image
//! that had just run step 88's deliberately-refused `clone`.

use super::*;

/// What a `clone` without `CLONE_THREAD` shares with its caller instead of
/// copying: the memory (`CLONE_VM`), the descriptor table (`CLONE_FILES`),
/// the root, working directory and umask (`CLONE_FS`) and the signal
/// handlers (`CLONE_SIGHAND`). A plain `fork` shares none of them, and a
/// `vfork` the memory.
#[derive(Default, Clone, Copy)]
pub(super) struct CloneShare {
    pub(super) vm: bool,
    files: bool,
    fs: bool,
    sighand: bool,
    /// `CLONE_SYSVSEM`: the `SEM_UNDO` list.
    sysvsem: bool,
    /// `CLONE_CLEAR_SIGHAND`: the copy's caught signals go back to default.
    clear_sighand: bool,
}

impl CloneShare {
    pub(super) fn of(f: CloneFlags) -> Self {
        CloneShare {
            vm: f.contains(CloneFlags::VM),
            files: f.contains(CloneFlags::FILES),
            fs: f.contains(CloneFlags::FS),
            sighand: f.contains(CloneFlags::SIGHAND),
            sysvsem: f.contains(CloneFlags::SYSVSEM),
            clear_sighand: f.contains(CloneFlags::CLEAR_SIGHAND),
        }
    }
}

impl Syscall<'_> {
    /// The child process of a `fork` or `vfork` (`shares_memory`), in the
    /// places `reserved` took for it, inside the namespaces `words` asked
    /// for. Its first thread is [`Self::start_forked_thread`]'s.
    pub(super) fn new_child_process(
        &self,
        shares_memory: bool,
        words: &mut ParentWords,
        reserved: &mut linux_object::thread::TaskReservation,
    ) -> LxResult<Arc<Process>> {
        if !words.set_tid.is_empty() {
            let ns = match &words.pid_ns {
                Some(ns) => ns.clone(),
                None => self.linux_process().pid_ns_for_children(),
            };
            super::set_tid::check(self.linux_process(), &ns, &words.set_tid)?;
            reserved.set_tid = core::mem::take(&mut words.set_tid);
        }
        // `cgroup_can_fork`: counted where the child goes, `EAGAIN` past
        // a `pids.max`.
        let into = super::clone_into::take(self.thread.id());
        let charge = linux_object::cgroup::charge_fork(self.zircon_process(), into)?;
        let new_proc = Process::fork_reserved(
            self.zircon_process(),
            shares_memory,
            words.pid_ns.take(),
            reserved,
        )?;
        charge.commit(&new_proc);
        if let Some(ns) = words.user_ns.take() {
            new_proc.linux().enter_user_ns(ns);
        }
        if let Some(copy) = words.mnt_ns.take() {
            new_proc.linux().enter_mnt_ns(copy);
        }
        if let Some(ns) = words.nsproxy.take() {
            new_proc.linux().set_nsproxy(ns.forked(shares_memory));
        }
        // `timens_on_fork` -> `vdso_join_timens`: a child that reads its
        // clocks in another time namespace than the one its vDSO was made
        // for stops answering them from the vDSO, which knows nothing of
        // the offsets.
        if !shares_memory {
            linux_object::vdso::follow_time_ns(&new_proc.vmar(), &new_proc.linux().nsproxy().time);
        }
        // Before the child's first thread exists: it runs with them shared
        // from its first instruction.
        let parent = self.linux_process();
        if words.share.files {
            new_proc.linux().share_files_of(parent);
        }
        if words.share.sighand {
            new_proc.linux().share_signal_actions_of(parent);
        } else if words.share.clear_sighand {
            new_proc.linux().clear_signal_handlers();
        }
        if words.share.sysvsem {
            new_proc.linux().share_undo_list_of(parent);
        }
        if words.share.fs {
            LinuxProcess::join_fs_of(self.zircon_process(), &new_proc);
        }
        Ok(new_proc)
    }

    /// The one thread a forked (or vforked) child starts with: this thread's
    /// context with the stack, TLS and return value the caller asked for,
    /// and the TID bookkeeping of `ctid` done BEFORE it runs a single user
    /// instruction. Returns the child's thread id.
    ///
    /// The child's address space already exists (a copy from `fork_from`,
    /// or this one from `vfork_from`), so `CLONE_CHILD_SETTID` cannot go
    /// through this thread's `UserOutPtr`: after a `fork` that writes the
    /// parent's memory, which the child does not see. It is written into the
    /// child's VMAR instead; see [`publish_child_tid`].
    // The eighth argument is the `TaskReservation` of 41ff6cd, which has to
    // reach `create_linux_reserved` from the caller that took the places. The
    // thread path's `clone_start` -- the function this one is the same shape
    // as, and for the same reason -- carries this allow already, as do the
    // other syscall entry points that pass a Linux call's own arguments
    // through. Grouping them into a struct would hide which of them the call
    // reads before the child exists, which is what this module is about.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_forked_thread(
        &self,
        new_proc: &Arc<Process>,
        newsp: usize,
        newtls: usize,
        ctid: ChildTidRequest,
        child_of: ChildOf,
        words: ParentWords,
        reserved: &mut linux_object::thread::TaskReservation,
        trace_flags: u64,
    ) -> LxResult<KoID> {
        // What the child thread takes from this one -- the signal mask above
        // all, which a `fork` inherits (sigprocmask(2)). `false`: a fork does
        // not share the address space, so the alternate signal stack comes
        // across too. (For a vfork, Linux's rule is `(clone_flags &
        // (CLONE_VM|CLONE_VFORK)) == CLONE_VM`, and a vfork sets BOTH bits,
        // so the stack comes across there just the same.)
        // Outside the block below, because the answer is asked for after it:
        // the fd is handed out before `start` and its failure reported after.
        let mut pidfd: LxResult<Option<linux_object::fs::FileDesc>> = Ok(None);
        let inherited = self.thread.lock_linux().forked_child();
        let new_thread = Thread::create_linux_reserved(new_proc, inherited, reserved)
            .inspect_err(|_| abandon_unstarted_child(new_proc, None))?;
        // Everything from here to `start` can fail, and the child process is
        // ALREADY filed in its parent's child table: `fork_from` put it there
        // before this function was called. So the whole fallible tail is one
        // block with ONE error path, which takes back the thread that will
        // never run and the child that was never born -- the same shape as
        // the thread path's `clone_start`, and for the same reason.
        let up_to_start = (|| -> LxResult<()> {
            new_proc.linux().set_forking_thread(self.thread.id());
            let mut new_ctx = self.thread.context_cloned()?;
            if newsp != 0 {
                new_ctx.set_field(UserContextField::StackPointer, newsp);
            }
            if newtls != 0 {
                self.set_child_thread_pointer(&mut new_ctx, newtls)?;
            }
            new_ctx.set_field(UserContextField::ReturnValue, 0);
            // A FreeBSD child returns 0 in %rax, 1 in %rdx and a clear carry flag
            // (cpu_fork, sys/amd64/amd64/vm_machdep.c). libc's fork() stub branches
            // on carry, so a stale CF inherited from the parent's context would make
            // the child believe fork() failed. Linux needs only %rax = 0.
            #[cfg(target_arch = "x86_64")]
            if self.linux_process().abi() == linux_object::process::Abi::Freebsd {
                let g = new_ctx.general_mut();
                g.rdx = 1;
                g.rflags &= !1;
            }
            new_thread.with_context(|ctx| *ctx = new_ctx)?;
            // A child forked inside a signal handler has the handler's frame in
            // its copy of the stack, and returns from it.
            new_thread.inherit_backup_contexts(self.thread);
            new_thread.inherit_sched(self.thread);
            publish_child_tid(&new_thread, ctid);
            // Everything below this line and above `start` is "what the child has
            // to be holding before it can execute an instruction", and it is in
            // the same function as the `start` on purpose: each of these used to
            // be done somewhere the child was already running by the time it
            // happened.
            match child_of {
                ChildOf::Caller(signal) => new_proc.linux().set_exit_signal(signal),
                ChildOf::CallersParent => {
                    linux_object::process::give_to_callers_parent(self.zircon_process(), new_proc)
                }
            }
            // hunter: inherit the parent's syscall whitelist into the child so a
            // process cannot shed its policy merely by forking, and seed a fresh
            // anomaly window for the new pid.
            //
            // BEFORE `start`, and that is the whole point: a pid with no
            // whitelist registered is permissive (`is_syscall_allowed` answers
            // `Ok` on a map miss), so every instant the child is runnable without
            // its inherited policy is an instant in which it may make a syscall
            // the policy forbids. Started first, that window is real on any
            // machine with a second CPU to run the child on -- and on one CPU
            // too, if the parent is preempted here. Linux installs the child's
            // credentials and seccomp filters in `copy_process`, before
            // `wake_up_new_task`, for the same reason.
            hunter::task_fork(self.zircon_process().id(), new_proc.id());
            // The caller's words, last before `start` (see `ParentWords`). The
            // pidfd's can still fail if another thread took the page's write
            // permission away since `check`; the child then runs anyway, as
            // every child did when its pidfd was handed out after it started.
            pidfd = words
                .pidfd
                .map(|slot| {
                    self.hand_out_pidfd(PidFd::new(new_proc.clone(), PIDFD_OPEN_FLAGS), slot)
                })
                .transpose();
            if let Some(mut slot) = words.parent_tid {
                let vtid = self.linux_process().pid_vnr(new_thread.id());
                let _ = slot.write_if_not_null(vtid as i32);
            }
            // The probes in the copied memory, and the returns this thread
            // owes, are the child's too (`uprobe_dup_mmap`,
            // `uprobe_copy_process`).
            if linux_object::uprobe::any() {
                linux_object::uprobe::forked(
                    &self.zircon_process().vmar(),
                    &new_proc.vmar(),
                    self.thread.id(),
                    new_thread.id(),
                );
            }
            // A tracer that follows forks has the child from its first
            // instruction (`ptrace_init_task`, in `copy_process`).
            if linux_object::process::ptrace::any_traced() {
                linux_object::process::ptrace::on_clone(
                    &self.thread.inner(),
                    &new_thread,
                    trace_flags,
                );
            }
            new_thread.start(self.thread_fn).inspect_err(|_| {
                if let Ok(Some(fd)) = pidfd {
                    let _ = self.linux_process().close_file(fd);
                }
            })?;
            Ok(())
        })();
        if let Err(err) = up_to_start {
            abandon_unstarted_child(new_proc, Some(&new_thread));
            return Err(err);
        }
        // PAST `start`: the child is running. A pidfd word that cannot be
        // written is reported, as it was before, and the child is NOT taken
        // back -- Linux never reaches here (it writes the word before it
        // wakes the child), and killing something that is already executing
        // user instructions is a different change from this one.
        pidfd?;
        Ok(new_thread.id())
    }
}

/// Take back a child that was filed in its parent's table and then could not
/// be finished, before it ran one instruction.
///
/// Linux's `bad_fork_*` unwind. The order is the whole of it, and it is the
/// opposite of the obvious one, because **the teardown is what runs the
/// child's termination callback**: `remove_thread` on the last thread sees an
/// empty list and calls `terminate()` itself, and that callback is what files
/// the zombie and sends the parent its `SIGCHLD`. So everything that has to
/// be true of this child's death has to be true BEFORE it is torn down:
///
/// 1. **No exit signal.** A `clone` that answers an error tells the parent
///    nothing: Linux's `bad_fork_*` labels never reach `exit_notify`. Left at
///    its inherited `SIGCHLD` a refused `CLONE_SETTLS` queued a real Linux
///    `SIGCHLD` --- visible to a handler, a `signalfd` or a `sigwait` --- for
///    a child that was never born. `0` is "send nothing" (`clone3`).
/// 2. **Out of the parent's table**, with the mark that stops the callback
///    filing a zombie ([`LinuxProcess::abandon_child`]). Done after the
///    teardown, as this first was, the callback had already filed the zombie
///    and the mark stayed behind UNCONSUMED --- a stale entry under a pid the
///    kernel recycles, which would swallow the zombie of the next real child
///    to wear it. (Pointed out by Copilot on the #2428.)
/// 3. **Then** the teardown, which is what releases the address space and
///    takes the child out of its job: its one thread leaving, when there is
///    one, and `exit` only when there is not. `Thread::kill` is no use here
///    --- on a thread that never ran it finds no coroutine, so the thread
///    never leaves the list, the list never empties and nothing is ever
///    released.
///
/// The parent is looked up on the child and not passed in, because it is not
/// always the caller: `CLONE_PARENT` hands the child to the caller's own
/// parent (`give_to_callers_parent`), and it is that table the child has to
/// leave.
fn abandon_unstarted_child(child: &Arc<Process>, thread: Option<&Arc<Thread>>) {
    child.linux().set_exit_signal(0);
    if let Some(parent) = child.linux().parent() {
        parent.linux().abandon_child(child.id());
    }
    match thread {
        // The child has one thread and it never ran: taking it off the list
        // IS the teardown (`remove_thread` -> `terminate`), and the exit code
        // comes from the hint, which nobody will read.
        Some(thread) => thread.terminate_abandoned(),
        // Nothing was created to take back, so the process has to be told.
        None => child.exit(0),
    }
}
