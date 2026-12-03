//! The controlling-terminal record itself; the ioctls and the opens that
//! use it are tested end to end in `linux-syscall` (`file/ctty/tests.rs`).
//!
//! Fixed pids live in 42_8xx here.

extern crate std;

use super::*;
use crate::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::Job;

fn a_process(pid: KoID) -> Arc<Process> {
    Process::create_with_fixed_id_ext(
        &Job::root(),
        pid,
        "ctty",
        LinuxProcess::new(RamFS::new(), 0),
    )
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
