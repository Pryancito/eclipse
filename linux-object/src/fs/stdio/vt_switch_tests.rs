//! The `VT_PROCESS` switch handshake as the ioctls drive it, and the three
//! VT-management requests whose answer is not just "stored and read back".
//!
//! This is the code between Ctrl+Alt+F1 and the display moving. A VT left
//! owned by a process that cannot be reached is a screen that never comes
//! back, and nothing reports it: the machine is fine behind the black.
//!
//! Without the `graphic` feature `active_vt()` is 0, `num_vts()` is 1 and
//! `switch_vt` is a no-op, so what a test can see is the pending target, the
//! VT's mode and owner, and the KD mode -- which is where every one of these
//! decisions lands anyway.

use super::vt_test_sync::vt_test_lock;
use super::*;
use crate::process::LinuxProcess;
use crate::thread::ThreadExt;
use kernel_hal::console::{kd_mode_vt, set_kd_mode_vt, KD_GRAPHICS, KD_TEXT};
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, Thread, ROOT_JOB};

/// The VT these tests own. 0 is the active one (and the serial console), and
/// 2, 3, 5 and 6 belong to the other modules.
const VT: usize = 4;

/// The active VT, which is where a switch starts from.
const CUR: usize = 0;

/// The pids this file hands out, a range of its own.
static NEXT_PID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(97_400);

/// A process that is really there, so a signal sent to it is delivered.
fn a_live_process() -> u64 {
    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    let proc =
        Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "vt", LinuxProcess::new(RamFS::new(), 0))
            .unwrap();
    // A process with no thread has nowhere to put a signal; the owner of a
    // VT is a running compositor.
    Thread::create_linux(&proc).unwrap();
    pid
}

/// `vt` taken with `VT_SETMODE(VT_PROCESS)` by `owner`, asking for `relsig`
/// and `acqsig`.
fn owned_by(vt: usize, owner: u64, relsig: i16, acqsig: i16) {
    *tty_vt_mode(vt).lock() = VtMode {
        mode: VT_PROCESS,
        waitv: 0,
        relsig,
        acqsig,
        frsig: 0,
    };
    TTY_STATES[vt_clamp(vt)]
        .vt_owner
        .store(owner, Ordering::Relaxed);
    set_kd_mode_vt(vt, KD_GRAPHICS);
}

fn release(vt: usize) {
    *tty_vt_mode(vt).lock() = VtMode::auto();
    TTY_STATES[vt_clamp(vt)]
        .vt_owner
        .store(0, Ordering::Relaxed);
    set_kd_mode_vt(vt, KD_TEXT);
}

fn pending() -> i32 {
    VT_SWITCH_PENDING.load(Ordering::Relaxed)
}

fn mode_of(vt: usize) -> u8 {
    tty_vt_mode(vt).lock().mode
}

fn ioctl<T>(cmd: usize, v: &T) -> Result<usize> {
    tty_ioctl(VT, cmd as u32, v as *const T as usize)
}

// ---- a switch to the VT already on screen -------------------------------

/// Asking for the VT that is already on screen DROPS a release that was
/// still pending.
///
/// It is the Ctrl+Alt+Fn of a user who changed their mind, and the pending
/// target is a target nobody is going to. Leaving it set makes the next
/// unrelated switch look like one that is waiting for an owner, so it waits
/// for an answer that is never coming.
#[test]
fn a_switch_to_the_vt_on_screen_drops_a_pending_release() {
    let _alone = vt_test_lock();
    VT_SWITCH_PENDING.store(2, Ordering::Relaxed);
    request_vt_switch(CUR, SwitchAsk::Ioctl);
    assert_eq!(pending(), -1, "the release nobody is waiting for stayed");
    VT_SWITCH_PENDING.store(-1, Ordering::Relaxed);
}

/// `VT_ACTIVATE` counts VTs from ONE, and the last one exists.
///
/// `chvt 1` is tty1, which is VT 0 here. Handing the number straight through
/// puts the display one VT along from the one the user asked for -- and the
/// bound is `<=`, so the LAST VT is a VT a switch may reach.
#[test]
fn vt_activate_counts_from_one_and_the_last_vt_is_reachable() {
    let _alone = vt_test_lock();
    let last = kernel_hal::console::num_vts();
    // A release pending stands in for "the switch was reached": asking for
    // the VT already on screen clears it.
    VT_SWITCH_PENDING.store(2, Ordering::Relaxed);
    assert_eq!(tty_ioctl(VT, VT_ACTIVATE as u32, 1), Ok(0));
    assert_eq!(
        pending(),
        -1,
        "VT_ACTIVATE(1) did not reach the switch for the first VT"
    );
    assert_eq!(
        last, 1,
        "this build has one VT, so VT_ACTIVATE(1) is both the first and the last"
    );
    VT_SWITCH_PENDING.store(-1, Ordering::Relaxed);
}

/// A VT number past the last console is `ENXIO`; one that is merely not
/// there yet is dropped, quietly, with `Ok`.
///
/// `eclipse-init` asks for tty7 before the graphic console is up, so the
/// quiet drop is load-bearing. The line between the two is
/// `MAX_NR_CONSOLES`, inclusive: `chvt 63` is a number Linux accepts.
#[test]
fn a_vt_number_past_the_last_console_is_enxio() {
    let _alone = vt_test_lock();
    VT_SWITCH_PENDING.store(-1, Ordering::Relaxed);
    assert_eq!(
        tty_ioctl(VT, VT_ACTIVATE as u32, 0),
        Err(FsError::NoSuchDeviceOrAddress),
        "VT 0 does not exist: the numbers start at one"
    );
    assert_eq!(
        tty_ioctl(VT, VT_ACTIVATE as u32, MAX_NR_CONSOLES),
        Ok(0),
        "the last console Linux names is a number it accepts"
    );
    assert_eq!(
        tty_ioctl(VT, VT_ACTIVATE as u32, MAX_NR_CONSOLES + 1),
        Err(FsError::NoSuchDeviceOrAddress)
    );
    assert_eq!(pending(), -1, "a number out of range started a switch");
}

// ---- the release handshake ----------------------------------------------

/// A VT in `VT_PROCESS` mode with NO owner is not waiting for anybody.
///
/// `VT_SETMODE(VT_AUTO)` relinquishes the VT by clearing the owner, and the
/// mode is what the caller last stored; a VT whose owner is 0 has nobody to
/// send `relsig` to, so the switch has to go through at once. Treating it as
/// owned sends a signal to process 0, finds it cannot be reached, and gives
/// the VT back -- undoing a handshake the caller still believes it holds.
#[test]
fn a_process_mode_vt_with_no_owner_is_switched_away_from_at_once() {
    let _alone = vt_test_lock();
    VT_SWITCH_PENDING.store(-1, Ordering::Relaxed);
    *tty_vt_mode(CUR).lock() = VtMode {
        mode: VT_PROCESS,
        waitv: 0,
        relsig: 10,
        acqsig: 12,
        frsig: 0,
    };
    TTY_STATES[CUR].vt_owner.store(0, Ordering::Relaxed);

    request_vt_switch(1, SwitchAsk::Ioctl);

    assert_eq!(
        pending(),
        -1,
        "the switch waited for an owner that is not there"
    );
    assert_eq!(
        mode_of(CUR),
        VT_PROCESS,
        "the VT was given back although nobody had taken it"
    );
    release(CUR);
}

/// An owner that cannot be SENT TO is as good as a dead one: the VT goes
/// back to the kernel.
///
/// `relsig` 0 is "no signal" and anything outside 1..=64 is not a signal
/// either, so there is no way to ask the owner to release. Linux's
/// `kill_pid` refuses the number and runs the same `reset_vc`. Switching
/// away with the VT still owned leaves it in `KD_GRAPHICS` with nobody to
/// draw on it.
#[test]
fn an_owner_that_cannot_be_signalled_loses_the_vt() {
    let _alone = vt_test_lock();
    VT_SWITCH_PENDING.store(-1, Ordering::Relaxed);
    let owner = a_live_process();
    // A live owner, but a `relsig` that names no signal.
    owned_by(CUR, owner, 0, 12);

    request_vt_switch(1, SwitchAsk::Ioctl);

    assert_eq!(pending(), -1, "it waited for an answer it never asked for");
    assert_eq!(
        mode_of(CUR),
        VT_AUTO,
        "the VT stayed owned by a process that cannot be told to release"
    );
    assert_eq!(
        TTY_STATES[CUR].vt_owner.load(Ordering::Relaxed),
        0,
        "and it kept its owner"
    );
    assert_eq!(kd_mode_vt(CUR), KD_TEXT, "and it stayed in graphics mode");
    release(CUR);
}

/// A live owner that CAN be signalled keeps the VT, and the switch waits.
#[test]
fn a_live_owner_is_asked_to_release_and_the_switch_waits() {
    let _alone = vt_test_lock();
    VT_SWITCH_PENDING.store(-1, Ordering::Relaxed);
    let owner = a_live_process();
    owned_by(CUR, owner, 10, 12);

    request_vt_switch(1, SwitchAsk::Ioctl);

    assert_eq!(pending(), 1, "the switch did not wait for the release");
    assert_eq!(mode_of(CUR), VT_PROCESS, "the owner kept the VT");
    VT_SWITCH_PENDING.store(-1, Ordering::Relaxed);
    release(CUR);
}

// ---- VT_RELDISP ---------------------------------------------------------

/// `VT_RELDISP(0)` REFUSES the switch; anything else allows it.
///
/// That way round: an application that will not give up the display answers
/// 0, and a switch that went through anyway is the compositor still holding
/// DRM master while the text console draws over it.
#[test]
fn a_reldisp_of_zero_refuses_the_switch_and_anything_else_allows_it() {
    let _alone = vt_test_lock();
    let owner = a_live_process();
    // An `acqsig` that names no signal, so a switch that COMPLETES leaves a
    // mark: the target cannot be told it is active, and
    // `complete_vt_switch` gives it back. Without that mark a refusal and a
    // completion look the same from here.
    owned_by(VT, owner, 10, 0);

    VT_SWITCH_PENDING.store(VT as i32, Ordering::Relaxed);
    assert_eq!(tty_ioctl(VT, VT_RELDISP as u32, 0), Ok(0));
    assert_eq!(pending(), -1, "a refusal left the switch pending");
    assert_eq!(
        mode_of(VT),
        VT_PROCESS,
        "a refused switch completed anyway: the target was acquired"
    );

    // Allowed: the switch completes, so the target is acquired -- and this
    // one cannot be told, so it is given back.
    VT_SWITCH_PENDING.store(VT as i32, Ordering::Relaxed);
    assert_eq!(tty_ioctl(VT, VT_RELDISP as u32, 1), Ok(0));
    assert_eq!(pending(), -1);
    assert_eq!(
        mode_of(VT),
        VT_AUTO,
        "the allowed switch did not complete: the target was never acquired"
    );
    release(VT);
}

/// A release pending for the FIRST VT is a release pending.
///
/// The target is kept as "-1 for none", so 0 is a VT like any other. Reading
/// it as "nothing pending" leaves `VT_RELDISP` with nothing to complete, and
/// the switch to tty1 never happens: the compositor released the display and
/// the text console never arrived.
#[test]
fn a_release_pending_for_the_first_vt_is_still_pending() {
    let _alone = vt_test_lock();
    VT_SWITCH_PENDING.store(0, Ordering::Relaxed);
    assert_eq!(tty_ioctl(VT, VT_RELDISP as u32, 1), Ok(0));
    assert_eq!(
        pending(),
        -1,
        "a release for VT 0 was read as no release at all"
    );
    // And the refusal of the same one is a refusal.
    VT_SWITCH_PENDING.store(0, Ordering::Relaxed);
    assert_eq!(tty_ioctl(VT, VT_RELDISP as u32, 0), Ok(0));
    assert_eq!(pending(), -1);
}

/// A switch request made while a release is pending for the first VT is
/// looked at as one.
///
/// Same off-by-one from the other side: with the pending target read as
/// "none", the request runs the whole release handshake again from scratch
/// instead of retargeting the one in flight.
#[test]
fn a_request_while_the_first_vt_is_pending_retargets_instead_of_restarting() {
    let _alone = vt_test_lock();
    // The VT being switched AWAY from is not owned, so without the pending
    // release the request would go straight through and leave the stale
    // target behind -- which is the mark a retarget is told apart by.
    release(CUR);
    VT_SWITCH_PENDING.store(0, Ordering::Relaxed);

    request_vt_switch(1, SwitchAsk::Ioctl);

    assert_eq!(
        pending(),
        1,
        "the pending release for VT 0 was read as no release at all"
    );
    VT_SWITCH_PENDING.store(-1, Ordering::Relaxed);
    release(CUR);
}

// ---- the acquire half ---------------------------------------------------

/// An `acqsig` that names no signal gives the VT back.
///
/// There is nobody to tell that the VT is theirs again, so nobody is going
/// to draw on it. Treating "no signal to send" as "sent" leaves the VT in
/// `KD_GRAPHICS`, owned, with its owner never told -- the black screen this
/// whole branch exists to avoid.
#[test]
fn an_acqsig_that_names_no_signal_gives_the_vt_back() {
    let _alone = vt_test_lock();
    let owner = a_live_process();
    owned_by(VT, owner, 10, 0);

    complete_vt_switch(VT);

    assert_eq!(
        mode_of(VT),
        VT_AUTO,
        "the VT stayed owned with nobody told it was active"
    );
    assert_eq!(kd_mode_vt(VT), KD_TEXT, "and stayed blank");
    release(VT);
}

/// An `acqsig` that IS delivered leaves the VT where it is.
///
/// The other way round: a compositor that was told its VT is active keeps
/// the VT and the graphics mode, because it is about to present. Giving it
/// back here is the text console drawing over a live desktop.
#[test]
fn an_acqsig_that_reaches_its_owner_leaves_the_vt_alone() {
    let _alone = vt_test_lock();
    let owner = a_live_process();
    owned_by(VT, owner, 10, 12);

    complete_vt_switch(VT);

    assert_eq!(
        mode_of(VT),
        VT_PROCESS,
        "the VT was taken off a compositor that had just been woken"
    );
    assert_eq!(
        TTY_STATES[vt_clamp(VT)].vt_owner.load(Ordering::Relaxed),
        owner
    );
    assert_eq!(kd_mode_vt(VT), KD_GRAPHICS, "and put back into text mode");
    release(VT);
}

// ---- VT_SETMODE through the ioctl ---------------------------------------

/// `VT_SETMODE` refuses a mode it does not know THROUGH THE IOCTL, and
/// stores nothing.
///
/// The rule was measured on its own; what the ioctl does with the answer was
/// not. Storing an unrecognised mode makes every later `mode == VT_PROCESS`
/// read false, so the VT looks unowned to the switch handshake while the
/// caller believes it has taken it.
#[test]
fn vt_setmode_through_the_ioctl_refuses_and_keeps_what_was_there() {
    let _alone = vt_test_lock();
    release(VT);
    let good = VtMode {
        mode: VT_PROCESS,
        waitv: 0,
        relsig: 10,
        acqsig: 12,
        frsig: 0,
    };
    assert_eq!(ioctl(VT_SETMODE, &good), Ok(0));
    assert_eq!(mode_of(VT), VT_PROCESS);

    let bad = VtMode { mode: 99, ..good };
    assert_eq!(
        ioctl(VT_SETMODE, &bad),
        Err(FsError::InvalidParam),
        "a mode that is not a mode was accepted"
    );
    assert_eq!(
        mode_of(VT),
        VT_PROCESS,
        "the mode it refused was stored anyway"
    );

    // And `VT_AUTO` relinquishes: mode back, owner gone.
    let auto = VtMode {
        mode: VT_AUTO,
        ..good
    };
    assert_eq!(ioctl(VT_SETMODE, &auto), Ok(0));
    assert_eq!(mode_of(VT), VT_AUTO);
    assert_eq!(
        TTY_STATES[vt_clamp(VT)].vt_owner.load(Ordering::Relaxed),
        0,
        "VT_AUTO left an owner behind"
    );
    release(VT);
}

/// A null pointer to `VT_SETMODE` and to `KDGKBENT` is `EFAULT`.
///
/// `copy_from_user` of the struct is what fails, and `tty_ioctl` answers
/// `EFAULT` for it. A keymap loader that passes one otherwise gets `Ok` and
/// a `kb_value` written through address 2.
#[test]
fn a_null_argument_is_efault_and_not_a_write_through_zero() {
    let _alone = vt_test_lock();
    assert_eq!(
        tty_ioctl(VT, VT_SETMODE as u32, 0),
        Err(FsError::BadAddress)
    );
    assert_eq!(tty_ioctl(VT, KDGKBENT as u32, 0), Err(FsError::BadAddress));
    assert_eq!(tty_ioctl(VT, TIOCLINUX as u32, 0), Err(FsError::BadAddress));
}
