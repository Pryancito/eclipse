//! The controlling-terminal record itself; the ioctls and the opens that
//! use it are tested end to end in `linux-syscall` (`file/ctty/tests.rs`).
//!
//! Fixed pids live in 42_8xx here.

extern crate std;

use super::*;
use crate::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

/// A process of the root job, which is where the census
/// ([`all_live_processes`]) looks: `Job::root()` mints a job of its OWN, so
/// a process made in one is in no census, and every rule here that walks the
/// session or a process group would pass it by.
fn a_process(pid: KoID) -> Arc<Process> {
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "ctty", LinuxProcess::new(RamFS::new(), 0))
        .unwrap()
}

/// `tty_nr` is the device number as `new_encode_dev` packs it, which is
/// what procps decodes to name the terminal: `tty1` is `4:1`, `pts/3` is
/// `136:3`, and a pts past 255 keeps the rest of its minor above the major.
#[test]
fn tty_nr_is_the_device_number_new_encode_dev_packs() {
    assert_eq!(Ctty::Vt(0).tty_nr(), 0x401);
    assert_eq!(Ctty::Vt(5).tty_nr(), 0x406);
    assert_eq!(new_encode_dev(PTS_MAJOR, 3), (136 << 8) | 3);
    assert_eq!(
        new_encode_dev(PTS_MAJOR, 300),
        (300 & 0xff) | (136 << 8) | (256 << 12)
    );
}

/// A kernel-started VT shell has its VT as controlling terminal, and the VT
/// is its session's: what keeps job control working on the text consoles.
/// A fork shares it, `setsid` leaves it behind, and the leader's exit gives
/// the VT back.
#[test]
fn a_console_shell_has_its_vt_and_a_fork_shares_it() {
    const VT: usize = 4;
    let shell = a_process(42_801);
    attach_console(&shell, VT);
    assert_eq!(of_process(shell.linux()), Some(Ctty::Vt(VT as u8)));
    assert_eq!(Ctty::Vt(VT as u8).session(), 42_801);
    assert_eq!(stat_fields(shell.linux()).0, 0x405);

    let child = Process::fork_from(&shell).unwrap();
    assert_eq!(of_process(child.linux()), Some(Ctty::Vt(VT as u8)));
    child.linux().become_session_leader(child.id());
    assert_eq!(of_process(child.linux()), None, "setsid");
    assert_eq!(stat_fields(child.linux()), (0, -1));

    on_exit(&shell);
    assert_eq!(Ctty::Vt(VT as u8).session(), 0, "the VT is free again");
    assert_eq!(of_process(shell.linux()), None);
}

/// The VT [`super::active_vt`] answers in a test, which has no screen to
/// switch: `usize::MAX` for "ask the console".
static ACTIVE_VT: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(usize::MAX);

pub(super) fn active_vt() -> Option<usize> {
    match ACTIVE_VT.load(Ordering::SeqCst) {
        usize::MAX => None,
        vt => Some(vt),
    }
}

/// A fresh pair: its slave, opened as a file, and the pair (whose master
/// is the first element, kept alive for as long as the pair should be).
fn a_pts() -> (Arc<dyn INode>, Arc<File>, Arc<Pty>) {
    let master = super::super::pty::alloc_ptmx(0);
    let pair = master.downcast_ref::<PtyMaster>().unwrap().pair().clone();
    let slave = super::super::pty::reopen_pts(pair.id()).unwrap();
    let path = alloc::format!("/dev/pts/{}", pair.id());
    (master, File::new(slave, OpenFlags::RDWR, path), pair)
}

/// Two threads of one session leader opening two free terminals at once:
/// one of them becomes the session's terminal, and the other is nobody's.
/// The check that the leader has none and the claim used to be two steps,
/// so both threads could pass the check, both terminals were claimed, and
/// the second link overwrote the first -- leaving a pty owned by a session
/// that no longer had it, which its leader's exit never gave back.
#[test]
fn a_leader_racing_itself_takes_one_terminal() {
    const THREADS: usize = 4;
    for round in 0..48u64 {
        let leader = a_process(42_900 + round);
        let pairs: alloc::vec::Vec<_> = (0..THREADS).map(|_| a_pts()).collect();
        let start = std::sync::Barrier::new(THREADS);
        std::thread::scope(|s| {
            for (_, file, _) in &pairs {
                let (leader, start) = (&leader, &start);
                s.spawn(move || {
                    start.wait();
                    on_open(leader, &**file, OpenFlags::RDWR, "");
                });
            }
        });
        let owned: alloc::vec::Vec<_> = pairs
            .iter()
            .filter(|(_, _, pair)| Ctty::Pty(pair.clone()).session() == leader.id())
            .map(|(_, _, pair)| Ctty::Pty(pair.clone()))
            .collect();
        assert_eq!(
            owned.len(),
            1,
            "round {}: terminals the session owns",
            round
        );
        assert_eq!(
            of_process(leader.linux()).as_ref(),
            owned.first(),
            "round {}: the leader's terminal",
            round
        );
        on_exit(&leader);
        assert!(
            pairs
                .iter()
                .all(|(_, _, pair)| Ctty::Pty(pair.clone()).session() == 0),
            "round {}: the leader's exit left a terminal owned",
            round
        );
    }
}

/// A fork copies the link before the child is in the job tree, where the
/// walk of a hangup cannot reach it: a child that turns up with that copy
/// after the terminal hung up must not have the terminal.
#[test]
fn a_link_copied_before_a_hangup_is_no_link_after_it() {
    let leader = a_process(42_810);
    let (master, file, pair) = a_pts();
    on_open(&leader, &*file, OpenFlags::RDWR, "");
    assert_eq!(of_process(leader.linux()), Some(Ctty::Pty(pair.clone())));
    let child = a_process(42_811);
    child.linux().become_session_leader(leader.id());

    // `fork`, up to the point the child is not yet anybody's to see.
    let copy = leader.linux().with_ctty(|l| l.forked());
    // The terminal emulator closes the master.
    drop(master);
    assert_eq!(Ctty::Pty(pair.clone()).session(), 0, "the hangup");
    // And the child is published with the copy.
    child.linux().with_ctty(|l| *l = copy);

    assert_eq!(
        of_process(child.linux()),
        None,
        "the child kept the terminal"
    );
    assert_eq!(stat_fields(child.linux()), (0, -1));
}

/// `/dev/tty0` and `/dev/console` are the VT on screen for the checks as
/// much as for what the ioctl then does, and their node answers every
/// downcast as VT 0's: the checks used to ask about VT 0 whatever VT was
/// on screen.
#[test]
fn the_current_vt_node_is_the_vt_on_screen() {
    const VT: usize = 3;
    let shell = a_process(42_812);
    attach_console(&shell, VT);
    ACTIVE_VT.store(VT, Ordering::SeqCst);
    let console = File::new(
        stdio::current_vt_tty(),
        OpenFlags::RDWR,
        alloc::string::String::from("/dev/console"),
    );
    let seen = of_file(&*console);
    ACTIVE_VT.store(usize::MAX, Ordering::SeqCst);
    on_exit(&shell);
    assert_eq!(seen, Some((Ctty::Vt(VT as u8), false)));
}

/// `/dev/console` (and `/dev/tty0`) is never taken by an open, by whatever
/// name it is reached (`tty_open`: `noctty` for both devices): only the
/// literal paths used to be refused, so a link to it gave VT 0 away.
#[test]
fn the_console_by_another_name_is_not_taken() {
    let leader = a_process(42_813);
    let console = File::new(
        stdio::current_vt_tty(),
        OpenFlags::RDWR,
        alloc::string::String::from("/tmp/console"),
    );
    on_open(&leader, &*console, OpenFlags::RDWR, "/tmp/console");
    let had = of_process(leader.linux());
    on_exit(&leader);
    assert_eq!(had, None);
}

/// A process with one thread that blocks every signal, so a signal sent to
/// it waits on `shared_pending` where a test can read it: a process with no
/// thread at all drops what is sent to it (`send_to_process`).
fn a_signal_sink(pid: KoID) -> Arc<Process> {
    use crate::thread::ThreadExt;
    let proc = a_process(pid);
    let thread = zircon_object::task::Thread::create_linux(&proc).unwrap();
    thread
        .lock_linux()
        .block_signals(&crate::signal::Sigset::new(u64::MAX));
    proc
}

/// A job of session `sid`, in a process group of its own, in the foreground
/// of its terminal: what a shell leaves behind every `fg`.
fn a_foreground_job(pid: KoID, sid: KoID, tty: &Ctty) -> Arc<Process> {
    let job = a_signal_sink(pid);
    job.linux().become_session_leader(sid);
    job.linux().set_pgid_raw(pid);
    tty.set_fg_pgrp(pid as i32);
    job
}

/// Two terminals are the same terminal, and nothing else is: a VT by its
/// number, a pty by its pair, and a VT is never a pty.
#[test]
fn two_terminals_are_the_same_only_when_they_are_the_same_terminal() {
    let (_m1, _f1, one) = a_pts();
    let (_m2, _f2, two) = a_pts();
    assert_eq!(Ctty::Vt(2), Ctty::Vt(2));
    assert_ne!(Ctty::Vt(2), Ctty::Vt(3));
    assert_eq!(Ctty::Pty(one.clone()), Ctty::Pty(one.clone()));
    assert_ne!(Ctty::Pty(one.clone()), Ctty::Pty(two));
    assert_ne!(Ctty::Vt(0), Ctty::Pty(one));
}

/// A terminal is given up by the session that has it and by nobody else:
/// a release in the name of another session takes nothing away and voids no
/// link (the generation it would bump is what every link is checked
/// against).
#[test]
fn a_release_in_the_name_of_another_session_takes_nothing() {
    let (_m, file, pair) = a_pts();
    let leader = a_process(42_820);
    on_open(&leader, &*file, OpenFlags::RDWR, "");
    let tty = Ctty::Pty(pair);
    assert_eq!(tty.session(), leader.id());
    let generation = tty.generation();
    assert!(!tty.release(42_821), "another session's release");
    assert_eq!(tty.session(), leader.id());
    assert_eq!(tty.generation(), generation, "a link was voided");
    assert!(tty.release(leader.id()));
    assert_eq!(tty.session(), 0);
    on_exit(&leader);
}

/// A terminal handed to another session -- a steal, or a console given to
/// its shell -- is no longer the link of whoever had it, which is what the
/// generation the hand-over bumps is for.
#[test]
fn a_terminal_handed_over_voids_the_links_made_before_it() {
    let (_m, file, pair) = a_pts();
    let leader = a_process(42_822);
    on_open(&leader, &*file, OpenFlags::RDWR, "");
    let tty = Ctty::Pty(pair);
    assert_eq!(of_process(leader.linux()), Some(tty.clone()));
    // Under TTY_LOCK in production; this test has it to itself.
    tty.hand_over(42_823);
    assert_eq!(of_process(leader.linux()), None, "the link of the session");
    assert_eq!(stat_fields(leader.linux()), (0, -1));
}

/// An open takes no terminal unless it can read it (a process with only
/// write access must not get the privileges of a controlling terminal), and
/// the master end of a pty is never taken by whatever name it is opened.
#[test]
fn an_open_that_cannot_read_and_an_open_of_a_master_take_no_terminal() {
    let (master, file, pair) = a_pts();
    let tty = Ctty::Pty(pair);
    let write_only = a_process(42_824);
    on_open(&write_only, &*file, OpenFlags::WRONLY, "");
    assert_eq!(of_process(write_only.linux()), None, "a write-only open");
    assert_eq!(tty.session(), 0);

    let on_the_master = a_process(42_825);
    let path = alloc::string::String::from("/tmp/ptmx");
    let mf = File::new(master, OpenFlags::RDWR, path.clone());
    on_open(&on_the_master, &*mf, OpenFlags::RDWR, &path);
    assert_eq!(of_process(on_the_master.linux()), None, "the master end");
    assert_eq!(tty.session(), 0);
}

/// A hangup remembers the foreground group on the session leader, and the
/// leader's own exit then hangs that group up and wakes it -- only the
/// members of its own session, since a group is a bare number here and the
/// number may have come back in another session since.
#[test]
fn a_hangup_remembers_the_foreground_group_and_the_exit_wakes_only_its_own() {
    let (master, file, pair) = a_pts();
    let leader = a_process(42_826);
    on_open(&leader, &*file, OpenFlags::RDWR, "");
    let tty = Ctty::Pty(pair);
    let job = a_foreground_job(42_827, leader.id(), &tty);
    // The same group number in another session: the hangup's own SIGHUP
    // reaches it (`kill_pgrp` takes no session), the exit's must not.
    let elsewhere = a_signal_sink(42_828);
    elsewhere.linux().set_pgid_raw(job.id());

    drop(master);
    assert!(job.linux().shared_pending().contains(Signal::SIGHUP));
    assert!(
        !job.linux().shared_pending().contains(Signal::SIGCONT),
        "woken by the hangup itself"
    );

    on_exit(&leader);
    assert!(
        job.linux().shared_pending().contains(Signal::SIGCONT),
        "the group the hangup remembered"
    );
    assert!(
        !elsewhere.linux().shared_pending().contains(Signal::SIGCONT),
        "a group of that number in another session"
    );
}

/// Taking a new terminal makes a leader forget the group a hangup
/// remembered: the group of a terminal two terminals ago is not hung up by
/// its exit.
#[test]
fn a_new_terminal_makes_the_leader_forget_the_group_a_hangup_remembered() {
    let leader = a_process(42_829);
    let (master, file, pair) = a_pts();
    on_open(&leader, &*file, OpenFlags::RDWR, "");
    let job = a_foreground_job(42_830, leader.id(), &Ctty::Pty(pair));
    drop(master);

    // The shell opens another terminal, which is then taken from it.
    let (_m2, file2, pair2) = a_pts();
    on_open(&leader, &*file2, OpenFlags::RDWR, "");
    assert_eq!(of_process(leader.linux()), Some(Ctty::Pty(pair2.clone())));
    Ctty::Pty(pair2).hand_over(42_831);

    on_exit(&leader);
    assert!(
        !job.linux().shared_pending().contains(Signal::SIGCONT),
        "the group of a terminal it had given up"
    );
}

/// A leader whose own link was voided gives nothing up: the terminal its
/// stale link names may be the session's again, through a member, and the
/// exit must not hang that up.
#[test]
fn a_leader_whose_link_was_voided_takes_the_terminal_from_nobody() {
    let leader = a_process(42_832);
    let (_m, file, pair) = a_pts();
    on_open(&leader, &*file, OpenFlags::RDWR, "");
    let tty = Ctty::Pty(pair);
    let member = Process::fork_from(&leader).unwrap();
    // The console is handed to the session again, and the member is the one
    // that links to it this time.
    tty.hand_over(leader.id());
    set_ctty(&member, &tty);
    assert_eq!(of_process(leader.linux()), None, "the leader's old link");
    assert_eq!(of_process(member.linux()), Some(tty.clone()));

    on_exit(&leader);
    assert_eq!(
        of_process(member.linux()),
        Some(tty.clone()),
        "the member's link"
    );
    assert_eq!(tty.session(), leader.id(), "the session's terminal");
}

/// `TIOCNOTTY` hangs the foreground group up and wakes it, so a job stopped
/// in the foreground of a terminal nobody has any more is not left stopped
/// for ever; the leader's exit hangs it up without waking it. Either way the
/// terminal is left with no foreground group.
#[test]
fn giving_a_terminal_up_by_hand_wakes_the_foreground_group_and_an_exit_does_not() {
    let leader = a_process(42_834);
    let (_m, file, pair) = a_pts();
    on_open(&leader, &*file, OpenFlags::RDWR, "");
    let tty = Ctty::Pty(pair);
    let job = a_foreground_job(42_835, leader.id(), &tty);
    assert_eq!(tiocnotty(&leader, &tty, false), Ok(()));
    assert!(job.linux().shared_pending().contains(Signal::SIGHUP));
    assert!(
        job.linux().shared_pending().contains(Signal::SIGCONT),
        "a job stopped in the foreground stays stopped"
    );
    assert_eq!(
        tty.fg_pgrp(),
        0,
        "the foreground group of nobody's terminal"
    );
    assert_eq!(tty.session(), 0);

    let second = a_process(42_836);
    let (_m2, file2, pair2) = a_pts();
    on_open(&second, &*file2, OpenFlags::RDWR, "");
    let other = Ctty::Pty(pair2);
    let job2 = a_foreground_job(42_837, second.id(), &other);
    on_exit(&second);
    assert!(job2.linux().shared_pending().contains(Signal::SIGHUP));
    assert!(
        !job2.linux().shared_pending().contains(Signal::SIGCONT),
        "an exit woke the foreground group"
    );
    assert_eq!(other.fg_pgrp(), 0);
}

/// `TIOCSCTTY` is a session leader's: a member of the session that already
/// has the terminal is refused, rather than told it already has it.
#[test]
fn tiocsctty_from_a_member_of_the_session_that_has_it_is_eperm() {
    let leader = a_process(42_838);
    let (_m, file, pair) = a_pts();
    on_open(&leader, &*file, OpenFlags::RDWR, "");
    let tty = Ctty::Pty(pair);
    let member = Process::fork_from(&leader).unwrap();
    assert_eq!(tiocsctty(&member, &tty, true, false), Err(LxError::EPERM));
    on_exit(&leader);
}

/// A descriptor only opened for writing buys no controlling terminal
/// without `CAP_SYS_ADMIN`, and buys one with it.
#[test]
fn a_write_only_fd_takes_no_terminal_without_cap_sys_admin() {
    let leader = a_process(42_840);
    leader
        .linux()
        .change_capabilities(|caps| {
            caps.effective &= !(1 << CAP_SYS_ADMIN);
            Ok(())
        })
        .unwrap();
    assert!(!leader.linux().capable(CAP_SYS_ADMIN));
    let (_m, _file, pair) = a_pts();
    let tty = Ctty::Pty(pair);
    assert_eq!(tiocsctty(&leader, &tty, false, false), Err(LxError::EPERM));
    assert_eq!(tty.session(), 0, "it took the terminal anyway");

    let admin = a_process(42_841);
    assert_eq!(tiocsctty(&admin, &tty, false, false), Ok(()));
    assert_eq!(tty.session(), admin.id());
    on_exit(&admin);
}

/// `TIOCNOTTY` on the master end of a pty is `ENOTTY` -- the terminal
/// emulator must not be able to take the terminal from the session it is
/// serving -- and from a member of the session it drops that member's link
/// alone.
#[test]
fn tiocnotty_is_enotty_on_a_master_and_a_member_drops_only_its_own_link() {
    let leader = a_process(42_842);
    let (_m, file, pair) = a_pts();
    on_open(&leader, &*file, OpenFlags::RDWR, "");
    let tty = Ctty::Pty(pair);
    assert_eq!(
        tiocnotty(&leader, &tty, true),
        Err(LxError::ENOTTY),
        "the master end"
    );
    assert_eq!(tty.session(), leader.id(), "given up through the master");

    let member = Process::fork_from(&leader).unwrap();
    assert_eq!(of_process(member.linux()), Some(tty.clone()));
    assert_eq!(tiocnotty(&member, &tty, false), Ok(()));
    assert_eq!(of_process(member.linux()), None, "the member's own link");
    assert_eq!(tty.session(), leader.id(), "the session's terminal");
    assert_eq!(of_process(leader.linux()), Some(tty.clone()));
    on_exit(&leader);
}

/// The master end is exempt from the terminal having to be the caller's
/// own: a terminal emulator asks `TIOCGSID` about the session it serves,
/// which is never its own.
#[test]
fn the_master_end_is_exempt_from_the_terminal_being_the_callers_own() {
    let leader = a_process(42_844);
    let (_m, file, pair) = a_pts();
    on_open(&leader, &*file, OpenFlags::RDWR, "");
    let tty = Ctty::Pty(pair);
    let emulator = a_process(42_845);
    assert_eq!(of_process(emulator.linux()), None);
    assert_eq!(check_own(emulator.linux(), &tty, true), Ok(()));
    assert_eq!(tiocgsid(emulator.linux(), &tty, true), Ok(leader.id()));
    assert_eq!(
        check_own(emulator.linux(), &tty, false),
        Err(LxError::ENOTTY),
        "the slave end of a terminal that is not the caller's"
    );
    on_exit(&leader);
}

/// `TIOCSPGRP` of group 0 is no group at all, not a negative one: `ESRCH`
/// in its own order, after the terminal has been checked.
#[test]
fn the_group_zero_of_tiocspgrp_is_no_group_and_not_einval() {
    let leader = a_process(42_846);
    let (_m, file, pair) = a_pts();
    on_open(&leader, &*file, OpenFlags::RDWR, "");
    let tty = Ctty::Pty(pair);
    assert_eq!(tiocspgrp_verdict(&leader, &tty, 0), Err(LxError::ESRCH));
    assert_eq!(tiocspgrp_verdict(&leader, &tty, -1), Err(LxError::EINVAL));
    assert_eq!(tiocspgrp_verdict(&leader, &tty, leader.id() as i32), Ok(()));
    on_exit(&leader);
}

/// What a log line names a terminal by: the name its device node has.
#[test]
fn a_terminal_reads_in_a_log_as_its_device_name() {
    assert_eq!(alloc::format!("{:?}", Ctty::Vt(0)), "tty1");
    assert_eq!(alloc::format!("{:?}", Ctty::Vt(6)), "tty7");
    let (_m, _file, pair) = a_pts();
    let id = pair.id();
    let tty = Ctty::Pty(pair);
    assert_eq!(alloc::format!("{:?}", tty), alloc::format!("pts/{}", id));
    assert_eq!(tty.tty_nr(), new_encode_dev(PTS_MAJOR, id as u64));
}

/// Either end of a VT names the VT: a shell's stdout (`Stdout`) is a
/// terminal as much as its stdin is, which is what `isatty(1)` and a
/// `TIOCGPGRP` on fd 1 ask.
#[test]
fn both_ends_of_a_vt_are_that_vt() {
    let vt = 6usize;
    let input: Arc<dyn INode> = stdio::vt_stdin(vt);
    let output: Arc<dyn INode> = stdio::vt_stdout(vt);
    assert_eq!(of_inode(&input), Some((Ctty::Vt(vt as u8), false)));
    assert_eq!(of_inode(&output), Some((Ctty::Vt(vt as u8), false)));
    let not_a_tty: Arc<dyn INode> = dev_tty_node();
    assert_eq!(of_inode(&not_a_tty), None, "/dev/tty itself is no terminal");
}

/// `/dev/tty` as a node: told apart from every terminal by its type, and
/// stats as 5:0 (`TTYAUX_MAJOR`), as Linux's does.
#[test]
fn dev_tty_is_known_by_its_type_and_stats_as_5_0() {
    let node = dev_tty_node();
    assert!(is_dev_tty(&*node));
    assert!(!is_dev_tty(&*stdio::vt_stdin(0)));
    assert!(!is_dev_tty(&*stdio::current_vt_tty()));
    let m = node.metadata().unwrap();
    assert_eq!(m.type_, FileType::CharDevice);
    assert_eq!(m.rdev, make_rdev(5, 0));
    assert_eq!(m.mode, 0o666);
    assert!(node.poll().unwrap().write, "its I/O is VT 0's");
}

/// An open of `/dev/tty` is the opener's controlling terminal, and ENXIO
/// for a process that has none, as `tty_open_current_tty` answers.
#[test]
fn opening_dev_tty_reaches_the_callers_own_terminal_or_is_enxio() {
    // VT 6's session and foreground group: shared with stdio's VT node
    // tests, so both take the VT lock.
    const VT: usize = 6;
    let _g = stdio::vt_test_sync::vt_test_lock();
    let nobody = a_process(42_850);
    assert_eq!(
        controlling_inode(nobody.linux()).err(),
        Some(LxError::ENXIO),
        "no controlling terminal"
    );

    let shell = a_process(42_851);
    attach_console(&shell, VT);
    let node = controlling_inode(shell.linux()).unwrap();
    let stdin = node.downcast_ref::<Stdin>().expect("the VT's own node");
    assert_eq!(stdin.vt(), VT);
    on_exit(&shell);

    let leader = a_process(42_852);
    let (_m, file, pair) = a_pts();
    on_open(&leader, &*file, OpenFlags::RDWR, "");
    let node = controlling_inode(leader.linux()).unwrap();
    let slave = node.downcast_ref::<PtySlave>().expect("the pty's slave");
    assert!(Arc::ptr_eq(slave.pair(), &pair));
    on_exit(&leader);
}

/// `TIOCGPGRP` carried out on the VT the checks were made on reads that
/// VT's foreground group, whichever VT is on screen.
#[test]
fn a_vt_ioctl_reads_the_named_vt() {
    const VT: usize = 6;
    let _g = stdio::vt_test_sync::vt_test_lock();
    let before = stdio::vt_foreground_pgrp(VT);
    stdio::set_vt_foreground_pgrp(VT, 4321);
    let mut pgrp: i32 = 0;
    let got = vt_ioctl(
        VT as u8,
        crate::fs::ioctl::TIOCGPGRP as u32,
        &mut pgrp as *mut i32 as usize,
    );
    stdio::set_vt_foreground_pgrp(VT, before);
    assert_eq!(got, Ok(0));
    assert_eq!(pgrp, 4321);
}
