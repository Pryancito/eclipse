//! The controlling-terminal record itself; the ioctls and the opens that
//! use it are tested end to end in `linux-syscall` (`file/ctty/tests.rs`).
//!
//! Fixed pids live in 42_8xx here.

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
