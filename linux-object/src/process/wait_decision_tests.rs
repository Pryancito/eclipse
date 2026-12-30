//! What a `wait*` is allowed to collect, and what a dying child leaves
//! behind for it to collect.
//!
//! These are the two halves of one decision and they are easy to get subtly
//! wrong in ways nothing notices for a while. A parent that leaves a zombie
//! it will never wait for leaks a pid for the life of the process; a parent
//! that auto-reaps when it should not loses the exit status of a child it was
//! about to wait for, and the `wait` comes back `ECHILD`. Both show up as
//! "the build hangs sometimes" rather than as anything that points here.
//!
//! The rules are `do_notify_parent` (kernel/signal.c) and `wait_task_zombie`
//! (kernel/exit.c). Four functions implement them here and none had a test:
//! [`child_death_policy`], [`parent_wants_sigchld_for_stops`],
//! [`LinuxProcess::take_wait_notification`] and
//! [`scan_waitable_children`] with [`claim_exited_child`].
//!
//! Fixed pids live in 93_5xx here; they are a global table, so every file
//! that pins one has its own range.

use super::*;
use crate::signal::{SignalAction, SignalActionFlags, SIG_DFL, SIG_IGN};
use crate::thread::ThreadExt;
use rcore_fs_ramfs::RamFS;

fn a_parent(pid: KoID) -> Arc<Process> {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "parent",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    Thread::create_linux(&proc).unwrap();
    proc
}

/// Set the parent's `SIGCHLD` disposition, which is the whole input to the
/// death policy.
fn sigchld_action(proc: &Arc<Process>, handler: usize, flags: SignalActionFlags) {
    proc.linux().set_signal_action(
        LinuxSignal::SIGCHLD,
        SignalAction {
            handler,
            flags,
            restorer: 0,
            mask: Default::default(),
        },
    );
}

const SIGCHLD: u8 = LinuxSignal::SIGCHLD as u8;

/// What a dying child leaves behind: the autoreap decision.
mod the_death_policy {
    use super::*;

    /// The ordinary program: `SIGCHLD` left alone. The zombie stays for
    /// `wait*` to collect and the signal is sent.
    #[test]
    fn a_default_sigchld_leaves_the_zombie_and_sends_the_signal() {
        let parent = a_parent(93_501);
        assert_eq!(
            child_death_policy(parent.linux(), SIGCHLD),
            ChildDeathPolicy {
                autoreap: false,
                notify: true,
            }
        );
    }

    /// A handler installed is still "I will wait for them": sigaction(2) only
    /// changes the zombie when `SA_NOCLDWAIT` says so.
    #[test]
    fn a_handler_on_its_own_changes_nothing_about_the_zombie() {
        let parent = a_parent(93_502);
        sigchld_action(&parent, 0x4000, SignalActionFlags::empty());
        assert_eq!(
            child_death_policy(parent.linux(), SIGCHLD),
            ChildDeathPolicy {
                autoreap: false,
                notify: true,
            }
        );
    }

    /// `signal(SIGCHLD, SIG_IGN)` is the explicit "I will never wait for
    /// them": the child is released at once and NO signal is sent. A daemon
    /// that forks workers and never waits does exactly this, and leaving the
    /// zombie would leak a pid per worker for the life of the daemon.
    #[test]
    fn sig_ign_releases_the_child_and_says_nothing() {
        let parent = a_parent(93_503);
        sigchld_action(&parent, SIG_IGN, SignalActionFlags::empty());
        assert_eq!(
            child_death_policy(parent.linux(), SIGCHLD),
            ChildDeathPolicy {
                autoreap: true,
                notify: false,
            }
        );
    }

    /// `SA_NOCLDWAIT` with a handler is the half-way house, and the one worth
    /// a test of its own because the two halves point different ways: no
    /// zombie, but the handler still runs. A program that wants to log each
    /// child's death without ever calling `wait` asks for this.
    #[test]
    fn nocldwait_releases_the_child_but_still_runs_the_handler() {
        let parent = a_parent(93_504);
        sigchld_action(&parent, 0x4000, SignalActionFlags::NOCLDWAIT);
        assert_eq!(
            child_death_policy(parent.linux(), SIGCHLD),
            ChildDeathPolicy {
                autoreap: true,
                notify: true,
            }
        );
    }

    /// And the rule that bounds all three: they apply only when the child's
    /// exit signal IS `SIGCHLD`. A `clone` with a custom exit signal must not
    /// have its zombie swallowed by the parent's `SIGCHLD` disposition --
    /// which is what a thread library's pid-per-thread bookkeeping depends
    /// on, and what a `SIG_IGN` on `SIGCHLD` would otherwise destroy.
    #[test]
    fn a_custom_exit_signal_is_not_governed_by_the_sigchld_disposition() {
        let parent = a_parent(93_505);
        sigchld_action(&parent, SIG_IGN, SignalActionFlags::NOCLDWAIT);
        assert_eq!(
            child_death_policy(parent.linux(), LinuxSignal::SIGUSR1 as u8),
            ChildDeathPolicy {
                autoreap: false,
                notify: true,
            },
            "SIG_IGN and SA_NOCLDWAIT on SIGCHLD say nothing about a SIGUSR1 exit signal"
        );
    }

    /// `clone3` with `exit_signal = 0` wants no signal at all, and still a
    /// zombie: the pid is the parent's to collect.
    #[test]
    fn an_exit_signal_of_zero_leaves_the_zombie_and_sends_nothing() {
        let parent = a_parent(93_506);
        assert_eq!(
            child_death_policy(parent.linux(), 0),
            ChildDeathPolicy {
                autoreap: false,
                notify: false,
            }
        );
    }

    /// `SIG_DFL` is not `SIG_IGN`, however much the default action of
    /// `SIGCHLD` is to ignore it. The distinction is the whole of
    /// `do_notify_parent`'s test, and collapsing the two would auto-reap
    /// every child of every ordinary program.
    #[test]
    fn sig_dfl_is_not_sig_ign() {
        let parent = a_parent(93_507);
        sigchld_action(&parent, SIG_DFL, SignalActionFlags::empty());
        assert!(!child_death_policy(parent.linux(), SIGCHLD).autoreap);
    }
}

/// Whether a child STOPPING is worth a signal, which is a different flag.
mod stops {
    use super::*;

    /// By default a stop is reported.
    #[test]
    fn a_parent_hears_about_a_stop_by_default() {
        let parent = a_parent(93_511);
        assert!(parent_wants_sigchld_for_stops(&parent));
    }

    /// `SA_NOCLDSTOP` is the shell's flag: it drives job control through
    /// `wait(WUNTRACED)` and does not want a signal for every `^Z`.
    #[test]
    fn nocldstop_silences_the_stops_and_nothing_else() {
        let parent = a_parent(93_512);
        sigchld_action(&parent, 0x4000, SignalActionFlags::NOCLDSTOP);
        assert!(!parent_wants_sigchld_for_stops(&parent));
        assert!(
            child_death_policy(parent.linux(), SIGCHLD).notify,
            "NOCLDSTOP is about stops; a DEATH is still reported"
        );
    }
}

/// What `wait*` collects, and what it leaves pending.
mod what_a_wait_collects {
    use super::*;

    /// `WUNTRACED` and nothing else: a stop is collected and the pending
    /// flag is cleared, so a second `wait` does not report the same stop.
    #[test]
    fn a_stop_is_collected_once() {
        let proc = a_parent(93_521);
        let interest = WaitInterest {
            exited: true,
            stopped: true,
            continued: false,
            children: WaitChildren::Sigchld,
            thread: None,
        };
        proc.linux().job_stop(&proc, LinuxSignal::SIGTSTP as u8);
        assert_eq!(
            proc.linux().take_wait_notification(interest, true),
            Some(wait_status_stopped(LinuxSignal::SIGTSTP as u8))
        );
        assert_eq!(
            proc.linux().take_wait_notification(interest, true),
            None,
            "the stop was already collected"
        );
    }

    /// `WNOWAIT` (`reap = false`) peeks: the same stop is still there for the
    /// next caller. `waitid(WNOWAIT)` exists so a program can look at a
    /// child's state and leave it collectable.
    #[test]
    fn a_peek_leaves_the_stop_for_the_next_wait() {
        let proc = a_parent(93_522);
        let interest = WaitInterest {
            exited: true,
            stopped: true,
            continued: false,
            children: WaitChildren::Sigchld,
            thread: None,
        };
        proc.linux().job_stop(&proc, LinuxSignal::SIGSTOP as u8);
        let peeked = proc.linux().take_wait_notification(interest, false);
        assert_eq!(
            peeked,
            Some(wait_status_stopped(LinuxSignal::SIGSTOP as u8))
        );
        assert_eq!(
            proc.linux().take_wait_notification(interest, true),
            peeked,
            "WNOWAIT must not consume what it reported"
        );
    }

    /// A classic `wait4` has no `WUNTRACED`, so a stopped child is not
    /// something it may report -- and the stop stays pending for whoever
    /// does ask. A `wait` that returned a stop to a program that did not ask
    /// for one reports a status word the program has no branch for.
    #[test]
    fn a_classic_wait_does_not_see_a_stop_and_does_not_eat_it() {
        let proc = a_parent(93_523);
        proc.linux().job_stop(&proc, LinuxSignal::SIGTSTP as u8);
        assert_eq!(
            proc.linux()
                .take_wait_notification(WaitInterest::EXITED_ONLY, true),
            None
        );
        let with_untraced = WaitInterest {
            exited: true,
            stopped: true,
            continued: false,
            children: WaitChildren::Sigchld,
            thread: None,
        };
        assert!(
            proc.linux()
                .take_wait_notification(with_untraced, true)
                .is_some(),
            "the stop was still there for the wait that asked for it"
        );
    }

    /// `WCONTINUED`, the same way round.
    #[test]
    fn a_continue_is_collected_only_by_the_wait_that_asked_for_it() {
        let proc = a_parent(93_524);
        proc.linux().job_stop(&proc, LinuxSignal::SIGSTOP as u8);
        proc.linux().job_continue(&proc);
        let continued = WaitInterest {
            exited: true,
            stopped: false,
            continued: true,
            children: WaitChildren::Sigchld,
            thread: None,
        };
        assert_eq!(
            proc.linux()
                .take_wait_notification(WaitInterest::EXITED_ONLY, true),
            None
        );
        assert_eq!(
            proc.linux().take_wait_notification(continued, true),
            Some(WAIT_STATUS_CONTINUED)
        );
        assert_eq!(proc.linux().take_wait_notification(continued, true), None);
    }

    /// A child stopped and then resumed before anybody waited: the resume
    /// SUPERSEDES the uncollected stop, and a `wait` that asked for both
    /// reports the continue and nothing else.
    ///
    /// Which is Linux, and not obviously so -- the stop happened first, and a
    /// queue would report it first. But `wait` reports a child's STATE, not a
    /// log of its transitions: `task_stopped_code` looks at whether the task
    /// is stopped NOW, and a resumed one is not. A shell that printed
    /// "Stopped" for a job already running again would be reporting
    /// something that stopped being true before it was asked.
    #[test]
    fn a_resume_supersedes_a_stop_that_nobody_collected() {
        let proc = a_parent(93_525);
        proc.linux().job_stop(&proc, LinuxSignal::SIGTSTP as u8);
        proc.linux().job_continue(&proc);
        let both = WaitInterest {
            exited: true,
            stopped: true,
            continued: true,
            children: WaitChildren::Sigchld,
            thread: None,
        };
        assert_eq!(
            proc.linux().take_wait_notification(both, true),
            Some(WAIT_STATUS_CONTINUED),
            "the child is running, so the stop is not its state any more"
        );
        assert_eq!(proc.linux().take_wait_notification(both, true), None);
    }
}

/// Which child a `wait*` picks, over the whole set of them.
mod which_child {
    use super::*;

    /// A child that reports `Status::Exited` and is STILL in the parent's
    /// live table: the window [`claim_exited_child`] exists for.
    ///
    /// It has to be built by hand, because `exit` runs the death notify
    /// straight away here and that takes the child out of `children` -- which
    /// is exactly why the window is narrow, and why two waiters racing inside
    /// it is the kind of thing no ordinary test reaches. Putting the child
    /// back is modelling the moment before `PROCESS_TERMINATED` ran, not
    /// working around the code.
    fn exited_but_not_yet_recorded(parent: &Arc<Process>, code: i64) -> Arc<Process> {
        let child = Process::fork_from(parent).unwrap();
        child.exit(code);
        // `forget_child` clears the zombie record the notify just wrote, and
        // the insert puts the live child back where it was a moment before.
        parent.linux().forget_child(child.id());
        parent
            .linux()
            .inner
            .lock()
            .children
            .insert(child.id(), child.clone());
        child
    }

    /// Nothing to collect: no child has done anything.
    #[test]
    fn a_parent_whose_children_are_all_running_collects_nothing() {
        let parent = a_parent(93_531);
        let _a = Process::fork_from(&parent).unwrap();
        let _b = Process::fork_from(&parent).unwrap();
        assert!(
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, None).is_none(),
            "neither child has exited or stopped"
        );
    }

    /// A child that exited is found, and reaping it means the second scan
    /// does not find it again.
    #[test]
    fn an_exited_child_is_collected_once() {
        let parent = a_parent(93_532);
        let child = Process::fork_from(&parent).unwrap();
        let pid = child.id();
        child.exit(7);

        let (got, status, _, _) =
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, None)
                .expect("the child exited")
                .expect("and it is collectable");
        assert_eq!(got, pid);
        assert_eq!(status, wait_status_exited(7));
        assert!(
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, None).is_none(),
            "it was already collected"
        );
    }

    /// `WNOWAIT` over the whole set: the exited child is reported and left
    /// where it was.
    #[test]
    fn a_peeking_scan_leaves_the_child_collectable() {
        let parent = a_parent(93_533);
        let child = Process::fork_from(&parent).unwrap();
        let pid = child.id();
        child.exit(3);

        for _ in 0..2 {
            let (got, _, _, _) =
                scan_waitable_children(&parent, false, WaitInterest::EXITED_ONLY, None)
                    .expect("the child exited")
                    .expect("and it is collectable");
            assert_eq!(got, pid, "a peek must not consume the child");
        }
    }

    /// `waitpid(-pgid)` for a child that had ALREADY EXITED. This is how a
    /// job-control shell waits for a whole pipeline, and it could not work:
    /// recording the exit takes the child out of `children`, and the group
    /// filter only ever looked at live children, so the status was lost and
    /// the wait answered `ECHILD`.
    ///
    /// The zombie now remembers the group it died in, the way a zombie keeps
    /// its pgid in Linux.
    #[test]
    fn a_group_wait_collects_a_child_that_already_exited() {
        let parent = a_parent(93_534);
        let child = Process::fork_from(&parent).unwrap();
        let pid = child.id();
        child.linux().set_pgid_raw(pid); // its own group, as a pipeline leader
        child.exit(1);

        let (got, status, _, _) =
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, Some(pid))
                .expect("the child of that group exited")
                .expect("and its status is collectable");
        assert_eq!((got, status), (pid, wait_status_exited(1)));
    }

    /// And the filter is still a filter: a dead child of ANOTHER group is not
    /// collected by a wait that asked for this one.
    #[test]
    fn a_group_wait_ignores_a_dead_child_of_another_group() {
        let parent = a_parent(93_540);
        let child = Process::fork_from(&parent).unwrap();
        let pid = child.id();
        child.linux().set_pgid_raw(pid);
        child.exit(1);

        assert!(
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, Some(93_540 + 7))
                .is_none(),
            "the dead child is in group {} and the wait asked for another",
            pid
        );
        assert!(
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, Some(pid)).is_some(),
            "and it is still there for the group that owns it"
        );
    }

    /// The group a zombie is matched against is the one it DIED in. `setpgid`
    /// moves a live child; once it is dead the number is fixed, because there
    /// is no longer a process to ask.
    #[test]
    fn a_zombie_is_matched_against_the_group_it_died_in() {
        let parent = a_parent(93_541);
        let child = Process::fork_from(&parent).unwrap();
        let pid = child.id();
        child.linux().set_pgid_raw(pid);
        // Moved again while still alive: the LAST group is the one that counts.
        child.linux().set_pgid_raw(93_541);
        child.exit(0);

        assert!(
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, Some(pid)).is_none(),
            "it left that group before it died"
        );
        assert!(
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, Some(93_541))
                .is_some(),
            "and it died in this one"
        );
    }

    /// A stop is found by the scan too, and only by a scan that asked for
    /// one -- the same rule as `take_wait_notification`, now over the set.
    #[test]
    fn a_stopped_child_is_found_only_by_the_scan_that_asked_for_stops() {
        let parent = a_parent(93_535);
        let child = Process::fork_from(&parent).unwrap();
        child.linux().job_stop(&child, LinuxSignal::SIGTSTP as u8);

        assert!(
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, None).is_none(),
            "a classic wait4 does not report a stop"
        );
        let with_untraced = WaitInterest {
            exited: true,
            stopped: true,
            continued: false,
            children: WaitChildren::Sigchld,
            thread: None,
        };
        let (got, status, _, _) = scan_waitable_children(&parent, true, with_untraced, None)
            .expect("the child stopped")
            .expect("and the scan asked for stops");
        assert_eq!(got, child.id());
        assert_eq!(status, wait_status_stopped(LinuxSignal::SIGTSTP as u8));
    }

    /// The claim: two waiters can both see `Status::Exited` before either
    /// holds the process lock, and only one may report it. The second
    /// `claim_exited_child` for the same pid has to fail, or the same child
    /// is collected twice and the second `wait` returns a pid that no longer
    /// exists.
    #[test]
    fn only_one_claim_of_a_child_can_succeed() {
        let parent = a_parent(93_536);
        let child = exited_but_not_yet_recorded(&parent, 5);
        let pid = child.id();
        let cpu = child_cpu(&child);

        assert!(
            claim_exited_child(&parent, pid, cpu),
            "the first claim wins"
        );
        assert!(
            !claim_exited_child(&parent, pid, cpu),
            "the second claim must lose: the child is already somebody's"
        );
    }

    /// And the claim's CPU time is folded into `RUSAGE_CHILDREN` once, by
    /// whoever won it. Twice would make a `times(2)` loop report time the
    /// children never spent.
    #[test]
    fn a_lost_claim_does_not_charge_the_childrens_cpu_twice() {
        let parent = a_parent(93_537);
        let child = exited_but_not_yet_recorded(&parent, 0);
        let pid = child.id();
        let cpu = ChildCpu {
            utime_ns: 1_000,
            stime_ns: 2_000,
            ..Default::default()
        };

        let before = parent.linux().children_cpu_ns();
        assert!(claim_exited_child(&parent, pid, cpu));
        let after_one = parent.linux().children_cpu_ns();
        assert_eq!(
            (after_one.0 - before.0, after_one.1 - before.1),
            (1_000, 2_000)
        );
        assert!(!claim_exited_child(&parent, pid, cpu));
        assert_eq!(
            parent.linux().children_cpu_ns(),
            after_one,
            "the losing claim charged the time a second time"
        );
    }

    /// A child already reaped out of the live table (the `SA_NOCLDWAIT` and
    /// death-notify path records it here) is still collectable, and exactly
    /// once. This is the shortcut at the top of the scan, which exists
    /// because the child is off the live table by then and its record is
    /// all there is to ask for a status.
    #[test]
    fn a_recorded_exit_is_collectable_without_the_child() {
        let parent = a_parent(93_538);
        parent.linux().record_child_exit(
            424_242,
            9,
            ChildCpu {
                utime_ns: 7,
                stime_ns: 11,
                ..Default::default()
            },
            93_538,
        );
        let (pid, status, cpu, _) =
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, None)
                .expect("there is a recorded exit")
                .expect("and it is collectable");
        assert_eq!((pid, status), (424_242, wait_status_exited(9)));
        assert_eq!((cpu.utime_ns, cpu.stime_ns), (7, 11));
        assert!(
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, None).is_none(),
            "collected once"
        );
    }

    /// The whole syscall, which is the claim that matters: `waitpid(-pgid)`
    /// for a pipeline whose process has already finished. It used to answer
    /// `ECHILD` -- "you have no such children" -- with the child's exit status
    /// sitting in the parent's own table, uncollectable by anybody, and a
    /// shell waiting on that job would be told the job never existed.
    #[test]
    fn a_nonblocking_group_wait_reports_the_dead_child_and_not_echild() {
        extern crate std;
        let parent = a_parent(93_542);
        let child = Process::fork_from(&parent).unwrap();
        let pid = child.id();
        child.linux().set_pgid_raw(pid);
        child.exit(4);

        let got = async_std::task::block_on(wait_child_any_interest(
            &parent,
            true,
            true,
            WaitInterest::EXITED_ONLY,
            Some(pid),
        ));
        assert_eq!(
            got.map(|(p, status, _)| (p, status)),
            Ok((pid, wait_status_exited(4)))
        );
    }

    /// And `ECHILD` is still the answer when there really is no such child:
    /// the group nobody is in.
    #[test]
    fn a_group_wait_for_a_group_with_no_children_is_still_echild() {
        extern crate std;
        let parent = a_parent(93_543);
        let _live = Process::fork_from(&parent).unwrap();
        let got = async_std::task::block_on(wait_child_any_interest(
            &parent,
            true,
            true,
            WaitInterest::EXITED_ONLY,
            Some(93_543 + 99),
        ));
        assert_eq!(got.map(|(p, _, _)| p), Err(LxError::ECHILD));
    }

    /// A recorded exit reaches a group wait too, by the pgid stored with it:
    /// the shortcut used to be skipped altogether for a group wait, because
    /// there was no group to match against and no process left to ask.
    #[test]
    fn a_group_wait_takes_a_recorded_exit_of_its_own_group() {
        let parent = a_parent(93_539);
        parent
            .linux()
            .record_child_exit(424_243, 1, ChildCpu::default(), 93_539);
        assert!(
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, Some(93_539 + 7))
                .is_none(),
            "it is not in the group that was asked for"
        );
        let (pid, _, _, _) =
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, Some(93_539))
                .expect("it is in this one")
                .expect("and it is collectable");
        assert_eq!(pid, 424_243);
    }

    /// `waitid(P_PGID, WSTOPPED)` on a group whose only member is a zombie:
    /// `ECHILD`, measured on Linux 6.18, blocking or not. A dead child is no
    /// child of a wait for stops (`wait_task_zombie` answers 0 without
    /// `WEXITED`, and leaves `notask_error` as it was), so there is nothing
    /// to wait for. This used to say Linux blocks; it answers at once.
    #[test]
    fn a_group_wait_for_stops_on_a_group_that_only_has_a_zombie_is_echild() {
        extern crate std;
        let parent = a_parent(93_544);
        parent
            .linux()
            .record_child_exit(424_244, 0, ChildCpu::default(), 93_544);
        let got = async_std::task::block_on(wait_child_any_interest(
            &parent,
            true,
            true,
            STOPS_ONLY,
            Some(93_544),
        ));
        assert_eq!(got.map(|(p, _, _)| p), Err(LxError::ECHILD));
    }

    /// And over all the children: with only zombies left, a wait for stops
    /// is `ECHILD` there too, where it blocked for good; with a live child
    /// next to them there is something to wait for (both measured on Linux
    /// 6.18).
    #[test]
    fn a_wait_for_stops_alone_has_no_dead_child_to_wait_for() {
        extern crate std;
        use async_std::task::block_on;
        let parent = a_parent(93_571);
        parent
            .linux()
            .record_child_exit(424_271, 3, ChildCpu::default(), 93_571);
        let stops = |interest| {
            block_on(wait_child_any_interest(
                &parent, true, false, interest, None,
            ))
            .map(|(p, _, _)| p)
        };
        assert_eq!(stops(STOPS_ONLY), Err(LxError::ECHILD));
        let _live = Process::fork_from(&parent).unwrap();
        assert_eq!(
            stops(STOPS_ONLY),
            Err(LxError::EAGAIN),
            "a live child is still to be waited for"
        );
        assert_eq!(
            stops(WaitInterest::EXITED_ONLY),
            Ok(424_271),
            "and a wait that takes deaths takes the zombie"
        );
    }

    const STOPS_ONLY: WaitInterest = WaitInterest {
        exited: false,
        stopped: true,
        continued: false,
        children: WaitChildren::Sigchld,
        thread: None,
    };
}

/// The zombie bookkeeping: `reaped_children`, and the mark that keeps a
/// late death notify from writing a second record for a child somebody
/// already collected.
///
/// Three lines implement it -- the `waited_without_zombie` insert in
/// [`claim_exited_child`], the early return it drives in
/// [`LinuxProcess::record_child_exit`], and the `reaped_children` removal in
/// [`LinuxProcess::forget_child`] -- and a mutation run found that breaking
/// any of the three left all 3098 tests of this crate green. What each one
/// prevents is a pid reaped TWICE: `waitpid` answering a second time for a
/// child the caller already buried, which a shell reads as a job that
/// finished twice.
///
/// The window is the same one [`what_a_wait_collects`] builds by hand: a
/// child that has exited and whose `PROCESS_TERMINATED` callback has not run
/// yet. The helper below asserts its own precondition, because a helper that
/// silently started WITH a zombie record would send every test in here down
/// the recorded-exit path and they would all still pass.
mod the_zombie_bookkeeping {
    use super::*;

    /// A child that has exited and that nothing has recorded yet.
    fn exited_in_the_window(parent: &Arc<Process>, code: i64) -> Arc<Process> {
        extern crate std;
        let child = Process::fork_from(parent).unwrap();
        child.exit(code);
        // `exit` runs the death notify straight away here, so undo both
        // halves of it: drop the record it wrote, and put the child back on
        // the list it took it off. That is the state one instant earlier,
        // not a state the kernel never has.
        parent.linux().forget_child(child.id());
        assert!(
            async_std::task::block_on(wait_child(parent, child.id(), true, false)).is_err(),
            "the window has to START with no record, or nothing below is testing the live path"
        );
        parent
            .linux()
            .inner
            .lock()
            .children
            .insert(child.id(), child.clone());
        child
    }

    /// A reaping wait took the live exit; the notify arrives afterwards. The
    /// mark is what tells it the child is already buried.
    #[test]
    fn a_wait_that_collected_a_live_exit_leaves_no_zombie_behind() {
        extern crate std;
        let parent = a_parent(93_551);
        let child = exited_in_the_window(&parent, 3);
        let (pid, status, _, _) =
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, None)
                .expect("the exited child is collectable")
                .expect("and this waiter won the claim");
        assert_eq!(pid, child.id());
        assert_eq!(status, wait_status_exited(3));
        parent.linux().record_child_exit(
            child.id(),
            3,
            ChildCpu::default(),
            effective_pgid(&child),
        );
        assert!(
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, None).is_none(),
            "a second record for a collected child is a pid reaped twice"
        );
        assert_eq!(
            async_std::task::block_on(wait_child(&parent, child.id(), true, true)).err(),
            Some(LxError::ECHILD),
            "and `waitpid` on it says there is no such child any more"
        );
    }

    /// `WNOWAIT` consumed nothing, so the notify still owes a zombie: the
    /// mark belongs to waiters that REAPED, not to every one that looked.
    /// The other direction of the test above, and the one that fails if the
    /// mark is made unconditional.
    #[test]
    fn a_peek_that_reaped_nothing_still_leaves_the_exit_to_be_collected() {
        let parent = a_parent(93_552);
        let child = exited_in_the_window(&parent, 7);
        let (pid, _, _, _) =
            scan_waitable_children(&parent, false, WaitInterest::EXITED_ONLY, None)
                .expect("a peek sees the exit")
                .expect("and reports it");
        assert_eq!(pid, child.id());
        // The notify takes the child off the list and leaves the record, so
        // from here the only thing that can answer is the record itself.
        parent.linux().record_child_exit(
            child.id(),
            7,
            ChildCpu::default(),
            effective_pgid(&child),
        );
        let (again, status, _, _) =
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, None)
                .expect("the peek left it for a real wait")
                .expect("which collects it");
        assert_eq!((again, status), (child.id(), wait_status_exited(7)));
    }

    /// `SIGCHLD` ignored (or `SA_NOCLDWAIT`): the child is released outright,
    /// and a `wait` for it ends `ECHILD`, which is what POSIX says. Leaving
    /// the record behind hands the caller a status for a child the kernel
    /// already let go.
    #[test]
    fn forgetting_a_child_leaves_nothing_for_a_later_wait() {
        extern crate std;
        let parent = a_parent(93_553);
        parent
            .linux()
            .record_child_exit(424_251, 5, ChildCpu::default(), 93_553);
        parent.linux().forget_child(424_251);
        assert!(
            scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, None).is_none(),
            "the child was released, so there is nothing to collect"
        );
        assert_eq!(
            async_std::task::block_on(wait_child(&parent, 424_251, true, true)).err(),
            Some(LxError::ECHILD),
            "a wait for a released child ends ECHILD, not with its status"
        );
    }
}

/// What a stop leaves for `wait*` when something OTHER than a plain
/// `SIGCONT` ends it: a kill, or a second stop signal.
///
/// Both lines these pin are stated in the code they test and neither had a
/// test: a mutation run flipped [`LinuxProcess::job_wake_to_die`]'s
/// `leave_stop(false)` to `true` and dropped
/// [`LinuxProcess::job_stop`]'s idempotence guard, and all 3101 tests of the
/// crate stayed green. What a shell sees of either is a line it prints:
/// "Continued" for a job that was killed, or "Stopped" twice for one
/// Ctrl-Z.
mod a_stop_that_is_broken_or_repeated {
    use super::*;

    const STOPS: WaitInterest = WaitInterest {
        exited: true,
        stopped: true,
        continued: false,
        children: WaitChildren::Sigchld,
        thread: None,
    };
    const CONTINUES: WaitInterest = WaitInterest {
        exited: true,
        stopped: false,
        continued: true,
        children: WaitChildren::Sigchld,
        thread: None,
    };

    /// `job_wake_to_die` breaks the stop so the parked thread can run the
    /// default SIGKILL action. It is not a continue, and a parent in
    /// `wait(WCONTINUED)` must not be told that the process resumed: it did
    /// not, it died.
    #[test]
    fn a_stop_broken_to_kill_the_process_is_not_a_continue() {
        let proc = a_parent(93_561);
        proc.linux().job_stop(&proc, LinuxSignal::SIGTSTP as u8);
        proc.linux().job_wake_to_die(&proc);
        assert_eq!(
            proc.linux().take_wait_notification(CONTINUES, true),
            None,
            "the process was killed, not resumed"
        );
        // And the stop it was in is gone with it: there is nothing left to
        // report about a process on its way out.
        assert_eq!(proc.linux().take_wait_notification(STOPS, true), None);
    }

    /// The same for a stop that NOBODY collected first, which is the order a
    /// `kill -9` on a Ctrl-Z'd job actually takes: the stop is still pending
    /// when the kill arrives.
    #[test]
    fn a_kill_over_an_uncollected_stop_reports_neither() {
        let proc = a_parent(93_562);
        proc.linux().job_stop(&proc, LinuxSignal::SIGSTOP as u8);
        assert_eq!(
            proc.linux().take_wait_notification(STOPS, false),
            Some(wait_status_stopped(LinuxSignal::SIGSTOP as u8)),
            "the stop is pending, and the peek leaves it pending"
        );
        proc.linux().job_wake_to_die(&proc);
        let both = WaitInterest {
            exited: true,
            stopped: true,
            continued: true,
            children: WaitChildren::Sigchld,
            thread: None,
        };
        assert_eq!(
            proc.linux().take_wait_notification(both, true),
            None,
            "neither a stop nor a continue survives the wake-to-die"
        );
    }

    /// A second stop signal to a process that is ALREADY stopped changes
    /// nothing: `job_stop` returns early. Without that, the stop goes
    /// pending again and the parent is told a second time about one Ctrl-Z
    /// -- a shell prints "Stopped" twice for a job that stopped once.
    #[test]
    fn a_second_stop_signal_does_not_report_the_stop_twice() {
        let proc = a_parent(93_563);
        proc.linux().job_stop(&proc, LinuxSignal::SIGTSTP as u8);
        assert_eq!(
            proc.linux().take_wait_notification(STOPS, true),
            Some(wait_status_stopped(LinuxSignal::SIGTSTP as u8))
        );
        proc.linux().job_stop(&proc, LinuxSignal::SIGSTOP as u8);
        assert_eq!(
            proc.linux().take_wait_notification(STOPS, true),
            None,
            "it was already stopped, so there is no new stop to report"
        );
        // And the signal of the collected stop is not rewritten by the
        // second one either: a `wait` that had not collected it yet would
        // otherwise report SIGSTOP for a Ctrl-Z.
        proc.linux().job_continue(&proc);
        proc.linux().job_stop(&proc, LinuxSignal::SIGTSTP as u8);
        assert_eq!(
            proc.linux().take_wait_notification(STOPS, true),
            Some(wait_status_stopped(LinuxSignal::SIGTSTP as u8)),
            "a stop AFTER a continue is a new stop and does report"
        );
    }
}
