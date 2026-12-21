//! The `tty_ioctl` requests a getty, `stty`, a shell's job control and an
//! X server send to a VT, each answered the way Linux's `tty_ioctl.c` and
//! `vt_ioctl.c` answer them: what is set is read back, what is fixed on a
//! console reads as Linux's console, and a pointer that is not the
//! caller's is `EFAULT`.
//!
//! The expected numbers are written out from the headers.

use super::*;
use lock::Mutex as TestMutex;

/// A VT of this module's own: 3, 4, 5 and 6 belong to other tests.
const VT: usize = 2;

static SERIAL: TestMutex<()> = TestMutex::new(());

fn out<T: Default>(cmd: usize) -> T {
    let mut v = T::default();
    assert_eq!(
        tty_ioctl(VT, cmd as u32, &mut v as *mut T as usize),
        Ok(0),
        "{:#x}",
        cmd
    );
    v
}

/// `tcgetattr`, as the fields `==` can compare.
fn termios() -> (u32, u32, u32, u32, u8, [u8; 19]) {
    key(&tcgetattr())
}

fn tcgetattr() -> Termios {
    let mut t = Termios::default_tty();
    t.c_lflag = 0xdead;
    assert_eq!(set(TCGETS, &mut t), Ok(0));
    t
}

fn key(t: &Termios) -> (u32, u32, u32, u32, u8, [u8; 19]) {
    (t.c_iflag, t.c_oflag, t.c_cflag, t.c_lflag, t.c_line, t.c_cc)
}

fn set<T>(cmd: usize, v: &T) -> Result<usize> {
    tty_ioctl(VT, cmd as u32, v as *const T as usize)
}

/// `tcsetattr` then `tcgetattr` gives back what was set, through both the
/// old and the `termios2` layout, and `TCSETSF` also drops what was typed.
#[test]
fn what_tcsetattr_sets_tcgetattr_reads_back() {
    let _alone = SERIAL.lock();
    let saved = tcgetattr();
    // `stty raw -echo`: no ICANON, ISIG or ECHO, one byte at a time.
    let mut raw = saved;
    raw.c_lflag &= !(0o2 | 0o1 | 0o10); // ICANON, ISIG, ECHO
    raw.c_cc[6] = 1; // VMIN
    raw.c_cc[5] = 0; // VTIME
    assert_eq!(set(TCSETS, &raw), Ok(0));
    assert_eq!(termios(), key(&raw));
    // TCSETSW is TCSETS after the output drains: the same here.
    assert_eq!(set(TCSETSW, &saved), Ok(0));
    assert_eq!(termios(), key(&saved));

    // termios2 carries the same flags, and the speed of B38400.
    let t2: Termios2 = out(TCGETS2);
    assert_eq!(t2.c_lflag, saved.c_lflag);
    assert_eq!(t2.c_cflag & 0o10017, 0o17, "CBAUD is B38400");
    assert_eq!((t2.c_ispeed, t2.c_ospeed), (38400, 38400));
    let mut raw2 = t2;
    raw2.c_lflag = raw.c_lflag;
    assert_eq!(set(TCSETS2, &raw2), Ok(0));
    assert_eq!(tcgetattr().c_lflag, raw.c_lflag);
    assert_eq!(set(TCSETSW2, &t2), Ok(0));
    assert_eq!(termios(), key(&saved));

    // TCSETSF: "flush pending input" (tcsetattr(TCSAFLUSH)), which is what
    // a password prompt does so that nothing typed before it is read as
    // the password.
    for (cmd, how) in [(TCSETSF, 0usize), (TCSETSF2, 1)] {
        vt_stdin(VT).push_bytes(b"typed ahead");
        assert_eq!(out::<i32>(FIONREAD), 11, "FIONREAD before {}", how);
        let r = if how == 0 {
            set(cmd, &saved)
        } else {
            set(cmd, &t2)
        };
        assert_eq!(r, Ok(0));
        assert_eq!(out::<i32>(FIONREAD), 0, "FIONREAD after {}", how);
        assert_eq!(termios(), key(&saved));
    }
}

/// `tcsetpgrp` then `tcgetpgrp`.
#[test]
fn the_foreground_group_set_is_the_one_read() {
    let _alone = SERIAL.lock();
    let saved = tty_fg_pgrp(VT).load(Ordering::Relaxed);
    assert_eq!(set(TIOCSPGRP, &4242i32), Ok(0));
    assert_eq!(out::<i32>(TIOCGPGRP), 4242);
    assert_eq!(vt_foreground_pgrp(VT), 4242);
    set_vt_foreground_pgrp(VT, 4343);
    assert_eq!(out::<i32>(TIOCGPGRP), 4343);
    tty_fg_pgrp(VT).store(saved, Ordering::Relaxed);
}

/// `tcgetsid` is the terminal's SESSION, not its foreground group: Linux
/// `tiocgsid()` answers `pid_vnr(tty->session)`, so it does not move when a
/// shell puts a job in the foreground. This test used to require the
/// foreground group back, so `tcgetsid(fd) != getsid(0)` for every job a
/// shell ran in the foreground. A terminal with no session is `ENOTTY`.
#[test]
fn tcgetsid_is_the_session_and_not_the_foreground_group() {
    use crate::process::ProcessExt;
    use zircon_object::task::{Process, ROOT_JOB};
    let _alone = SERIAL.lock();
    let saved = tty_fg_pgrp(VT).load(Ordering::Relaxed);
    let leader =
        Process::create_linux(&ROOT_JOB, rcore_fs_ramfs::RamFS::new(), 0, None, 47_301).unwrap();
    leader.linux().become_session_leader(leader.id());
    // A job the shell started: same session, a group of its own.
    let job = Process::fork_from(&leader).unwrap();
    job.linux().set_pgid_raw(job.id());
    assert_ne!(job.id(), leader.id());

    assert_eq!(set(TIOCSPGRP, &(leader.id() as i32)), Ok(0));
    assert_eq!(out::<i32>(TIOCGSID), leader.id() as i32);
    assert_eq!(set(TIOCSPGRP, &(job.id() as i32)), Ok(0));
    assert_eq!(out::<i32>(TIOCGPGRP), job.id() as i32);
    assert_eq!(
        out::<i32>(TIOCGSID),
        leader.id() as i32,
        "the foreground job moved the terminal's session"
    );
    kernel_hal::user::set_strict_user_half(true);
    let efault = tty_ioctl(VT, TIOCGSID as u32, 0xffff_8000_0000_0000);
    kernel_hal::user::set_strict_user_half(false);
    assert_eq!(efault, Err(FsError::BadAddress), "a session, a bad pointer");

    // Nobody is in the recorded group and nobody is asking: no session.
    tty_fg_pgrp(VT).store(0, Ordering::Relaxed);
    let mut v = 0i32;
    assert_eq!(
        tty_ioctl(VT, TIOCGSID as u32, &mut v as *mut i32 as usize),
        Err(FsError::NotSupported),
        "ENOTTY"
    );
    tty_fg_pgrp(VT).store(saved, Ordering::Relaxed);
}

/// What a console says of its keyboard: a PC 101-key one (`KB_101` is 2),
/// in `K_XLATE` (1) until told otherwise, each mode `kbd.h` defines taken
/// and anything else `EINVAL`; the LEDs set are the LEDs read.
#[test]
fn the_keyboard_is_a_pc_keyboard_in_the_mode_it_was_given() {
    let _alone = SERIAL.lock();
    assert_eq!(out::<u8>(KDGKBTYPE), 2, "KB_101");
    assert_eq!(out::<i32>(KDGKBMODE), 1, "K_XLATE");
    // K_RAW, K_XLATE, K_MEDIUMRAW, K_UNICODE, K_OFF.
    for mode in [0usize, 2, 3, 4, 1] {
        assert_eq!(tty_ioctl(VT, KDSKBMODE as u32, mode), Ok(0), "{}", mode);
        assert_eq!(out::<i32>(KDGKBMODE), mode as i32);
    }
    assert_eq!(
        tty_ioctl(VT, KDSKBMODE as u32, 5),
        Err(FsError::InvalidParam)
    );
    assert_eq!(out::<i32>(KDGKBMODE), 1, "a refused mode changes nothing");

    // LED_SCR 1, LED_NUM 2, LED_CAP 4.
    assert_eq!(tty_ioctl(VT, KDSETLED as u32, 0b110), Ok(0));
    assert_eq!(out::<i32>(KDGETLED), 0b110);
    assert_eq!(tty_ioctl(VT, KDSETLED as u32, 0), Ok(0));
    assert_eq!(out::<i32>(KDGETLED), 0);
    // `vt_do_kdskled`: a bit past the LEDs (0x07) and their mode (0x70) is
    // EINVAL, and the LEDs stay as they were.
    assert_eq!(tty_ioctl(VT, KDSETLED as u32, 0x77), Ok(0));
    for bad in [0x08, 0x80, 0x100, 0xff] {
        assert_eq!(
            tty_ioctl(VT, KDSETLED as u32, bad),
            Err(FsError::InvalidParam),
            "{bad:#x}"
        );
    }
    assert_eq!(out::<i32>(KDGETLED), 0x77);
    assert_eq!(tty_ioctl(VT, KDSETLED as u32, 0), Ok(0));
    assert_eq!(tty_ioctl(VT, KDMKTONE as u32, 0x1234), Ok(0));
}

/// `KDGKBENT` fills `kb_value` from the table and index the caller put in
/// `struct kbentry`; a null one is `EFAULT`, the `copy_from_user` of
/// `vt_do_kdgkbent` failing.
#[test]
fn kdgkbent_answers_in_the_entry_it_was_given() {
    let _alone = SERIAL.lock();
    // kb_table, kb_index, kb_value. Keycode 1 is Escape, in the plain
    // table: KT_LATIN, 0x1b.
    let mut entry = [0u8, 1, 0xff, 0xff];
    assert_eq!(
        tty_ioctl(VT, KDGKBENT as u32, entry.as_mut_ptr() as usize),
        Ok(0)
    );
    assert_eq!(u16::from_ne_bytes([entry[2], entry[3]]), 0x001b);
    assert_eq!(&entry[..2], [0, 1], "the caller's half is left alone");
    assert_eq!(
        tty_ioctl(VT, KDGKBENT as u32, 0),
        Err(FsError::BadAddress),
        "a NULL pointer is a failed copy, EFAULT, as any other bad one"
    );
}

fn kbent(table: u8, index: u8) -> u16 {
    let mut entry = [table, index, 0xff, 0xff];
    assert_eq!(
        tty_ioctl(VT, KDGKBENT as u32, entry.as_mut_ptr() as usize),
        Ok(0)
    );
    u16::from_ne_bytes([entry[2], entry[3]])
}

/// `kb_index` is the console keycode, which is the input layer's: the
/// modifiers and the cursor keys are answered from their own tables, as
/// `loadkeys` and a kdrive X server read them back. They all read 0.
#[test]
fn kdgkbent_answers_the_modifiers_and_the_cursor_keys() {
    let _alone = SERIAL.lock();
    // keycode, KT_SHIFT (7) or KT_CUR (6) or KT_SPEC (2) entry.
    for (code, want, name) in [
        (42u8, 0x0700u16, "Shift_L: K_SHIFT"),
        (54, 0x0700, "Shift_R: K_SHIFT"),
        (29, 0x0702, "Control_L: K_CTRL"),
        (97, 0x0702, "Control_R: K_CTRL"),
        (56, 0x0703, "Alt: K_ALT"),
        (100, 0x0701, "AltGr: K_ALTGR"),
        (108, 0x0600, "Down: K_DOWN"),
        (105, 0x0601, "Left: K_LEFT"),
        (106, 0x0602, "Right: K_RIGHT"),
        (103, 0x0603, "Up: K_UP"),
        (96, 0x030e, "KP_Enter: K_PENTER"),
        (28, 0x0201, "Return: K_ENTER"),
    ] {
        assert_eq!(kbent(0, code), want, "{} (keycode {})", name, code);
    }
    // A letter is KT_LETTER (`0xfb61` in Linux's `plain_map`), and the
    // shift table gives its capital.
    assert_eq!(kbent(0, 30), 0x0b61, "a");
    assert_eq!(kbent(1, 30), 0x0b41, "A");
    // Nothing bound (KEY_RESERVED) is K_HOLE, `plain_map[0]` = `0xf200`.
    assert_eq!(kbent(0, 0), 0x0200);
}

/// What the VT layer says of itself: the VT the caller is on is the one
/// `cfgetospeed`/`cfgetispeed` of `TCGETS2`: the speeds `CBAUD` names
/// (`tty_termios_baud_rate`), the input's own when `CIBAUD` names one and
/// the output's when it is `B0`, and 0 for a line hung up with `B0`.
#[test]
fn termios2_says_the_speed_the_cbaud_bits_name() {
    let _alone = SERIAL.lock();
    let saved = tcgetattr();
    for (cbaud, speed) in [
        (0o15, 9600),       // B9600
        (0o17, 38400),      // B38400
        (0o10002, 115200),  // B115200
        (0o10017, 4000000), // B4000000
        (0o1, 50),          // B50
    ] {
        let mut t = saved;
        t.c_cflag = (t.c_cflag & !0o10017) | cbaud;
        assert_eq!(set(TCSETS, &t), Ok(0));
        let t2: Termios2 = out(TCGETS2);
        assert_eq!((t2.c_ispeed, t2.c_ospeed), (speed, speed), "{cbaud:#o}");
    }
    // CIBAUD (`<< IBSHIFT`) B9600 with B115200 out.
    let mut t = saved;
    t.c_cflag = (t.c_cflag & !0o10017) | 0o10002 | (0o15 << 16);
    assert_eq!(set(TCSETS, &t), Ok(0));
    let t2: Termios2 = out(TCGETS2);
    assert_eq!((t2.c_ispeed, t2.c_ospeed), (9600, 115200));
    // B0: hang up.
    let mut t = saved;
    t.c_cflag &= !0o10017;
    assert_eq!(set(TCSETS, &t), Ok(0));
    let t2: Termios2 = out(TCGETS2);
    assert_eq!((t2.c_ispeed, t2.c_ospeed), (0, 0));
    assert_eq!(set(TCSETS, &saved), Ok(0));
}

/// `VT_ACTIVATE 0` and one past `MAX_NR_CONSOLES` (63) are ENXIO, as
/// `vt_ioctl` answers `chvt 0`; the active VT does not move.
#[test]
fn vt_activate_of_no_vt_is_enxio() {
    let _alone = SERIAL.lock();
    let active = kernel_hal::console::active_vt();
    for bad in [0usize, 64, 1000] {
        assert_eq!(
            tty_ioctl(VT, VT_ACTIVATE as u32, bad),
            Err(FsError::NoSuchDeviceOrAddress),
            "{bad}"
        );
    }
    assert_eq!(kernel_hal::console::active_vt(), active);
}

/// `VT_OPENQRY` hands out, `VT_GETSTATE` counts VTs from 1 with bit 0
/// unused, and a mode set with `VT_SETMODE` is the one `VT_GETMODE` reads.
#[test]
fn the_vt_layer_answers_in_vt_numbers_from_one() {
    let _alone = SERIAL.lock();
    let active = kernel_hal::console::active_vt() as i32;
    assert_eq!(out::<i32>(VT_OPENQRY), active + 1);
    let st: VtStat = {
        let mut s = VtStat {
            v_active: 0,
            v_signal: 0xffff,
            v_state: 0,
        };
        assert_eq!(
            tty_ioctl(VT, VT_GETSTATE as u32, &mut s as *mut _ as usize),
            Ok(0)
        );
        s
    };
    assert_eq!(st.v_active as i32, active + 1);
    assert_eq!(st.v_signal, 0);
    assert_eq!(st.v_state & 1, 0, "bit 0 is no VT");
    assert_ne!(st.v_state & (1 << (VT + 1)), 0, "this VT is in use");

    let mode = VtMode {
        mode: VT_AUTO,
        waitv: 1,
        relsig: 0,
        acqsig: 0,
        frsig: 0,
    };
    assert_eq!(set(VT_SETMODE, &mode), Ok(0));
    let mut back = VtMode::auto();
    back.waitv = 0;
    assert_eq!(
        tty_ioctl(VT, VT_GETMODE as u32, &mut back as *mut _ as usize),
        Ok(0)
    );
    assert_eq!((back.mode, back.waitv), (VT_AUTO, 1));
    assert_eq!(vt_owner(VT), 0, "VT_AUTO has no owner");
    assert_eq!(
        tty_ioctl(VT, VT_SETMODE as u32, 0),
        Err(FsError::BadAddress),
        "a NULL pointer is a failed copy, EFAULT, as any other bad one"
    );
    *tty_vt_mode(VT).lock() = VtMode::auto();

    // Nothing to wait for, nothing pending to release, and VTs are never
    // freed: all three are accepted.
    assert_eq!(tty_ioctl(VT, VT_WAITACTIVE as u32, 1), Ok(0));
    assert_eq!(tty_ioctl(VT, VT_DISALLOCATE as u32, 0), Ok(0));
    assert_eq!(tty_ioctl(VT, TIOCSCTTY as u32, 0), Ok(0));
    assert_eq!(tty_ioctl(VT, TIOCNOTTY as u32, 0), Ok(0));
}

/// A VT has no serial line behind it: Linux's console reports DTR, RTS,
/// CTS, carrier and DSR up, nothing queued for output and every line
/// counter at zero, and takes the line setters without complaint.
#[test]
fn a_vt_is_a_serial_line_that_is_always_up() {
    let _alone = SERIAL.lock();
    // TIOCM_DTR 0x002, TIOCM_RTS 0x004, TIOCM_CTS 0x020, TIOCM_CAR 0x040,
    // TIOCM_DSR 0x100.
    assert_eq!(out::<i32>(TIOCMGET), 0x002 | 0x004 | 0x020 | 0x040 | 0x100);
    for cmd in [TIOCMSET, TIOCMBIS, TIOCMBIC] {
        assert_eq!(set(cmd, &0i32), Ok(0));
    }
    assert_eq!(out::<i32>(TIOCOUTQ), 0);
    let mut counts = SerialIcounter {
        rx: 7,
        ..Default::default()
    };
    assert_eq!(
        tty_ioctl(VT, TIOCGICOUNT as u32, &mut counts as *mut _ as usize),
        Ok(0)
    );
    assert_eq!(counts.rx, 0);
    assert_eq!(counts.tx, 0);
    for cmd in [TCSBRK, TCSBRKP, TIOCSBRK, TIOCCBRK] {
        assert_eq!(tty_ioctl(VT, cmd as u32, 0), Ok(0), "{:#x}", cmd);
    }
}

/// `TIOCLINUX` answers `TIOCL_GETSHIFTSTATE` (6) in the byte it was given,
/// with no modifier held, refuses another subcommand with `EINVAL` like
/// Linux, and a null argument.
#[test]
fn tioclinux_answers_the_shift_state_in_place() {
    let _alone = SERIAL.lock();
    let mut arg = [6u8, 0xaa];
    assert_eq!(
        tty_ioctl(VT, TIOCLINUX as u32, arg.as_mut_ptr() as usize),
        Ok(0)
    );
    if !(SHIFT_DOWN.load(Ordering::SeqCst)
        || CTRL_DOWN.load(Ordering::SeqCst)
        || ALTGR_DOWN.load(Ordering::SeqCst)
        || LEFT_ALT_DOWN.load(Ordering::SeqCst))
    {
        assert_eq!(arg[0], 0);
    }
    assert_eq!(arg[1], 0xaa, "one byte answered");
    let mut other = [3u8];
    assert_eq!(
        tty_ioctl(VT, TIOCLINUX as u32, other.as_mut_ptr() as usize),
        Err(FsError::InvalidParam)
    );
    assert_eq!(
        tty_ioctl(VT, TIOCLINUX as u32, 0),
        Err(FsError::BadAddress),
        "a NULL pointer is a failed copy, EFAULT, as any other bad one"
    );
}

/// A request no terminal knows is `ENOTTY` (`NotSupported` here).
#[test]
fn a_request_that_is_not_a_terminal_one_is_enotty() {
    assert_eq!(tty_ioctl(VT, 0x1234_5678, 0), Err(FsError::NotSupported));
}

/// The window size set with `TIOCSWINSZ` is the one `TIOCGWINSZ` reads,
/// and `0x0` gives back the console's own.
#[test]
fn the_window_size_set_is_the_one_read_until_cleared() {
    let _alone = SERIAL.lock();
    let own: ConsoleWinSize = out(TIOCGWINSZ);
    let small = ConsoleWinSize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    assert_eq!(set(TIOCSWINSZ, &small), Ok(0));
    let back: ConsoleWinSize = out(TIOCGWINSZ);
    assert_eq!((back.ws_row, back.ws_col), (24, 80));
    assert_eq!(set(TIOCSWINSZ, &ConsoleWinSize::default()), Ok(0));
    let again: ConsoleWinSize = out(TIOCGWINSZ);
    assert_eq!((again.ws_row, again.ws_col), (own.ws_row, own.ws_col));
}

/// A pointer outside the caller's half is `EFAULT` for every request that
/// reads or writes one.
#[test]
fn a_pointer_that_is_not_the_callers_is_efault() {
    let _alone = SERIAL.lock();
    struct Strict;
    impl Drop for Strict {
        fn drop(&mut self) {
            kernel_hal::user::set_strict_user_half(false);
        }
    }
    kernel_hal::user::set_strict_user_half(true);
    let _strict = Strict;
    const KERNEL: usize = 0xffff_8000_0000_0000;
    for cmd in [
        TCGETS,
        TCGETS2,
        TCSETS,
        TCSETS2,
        TCSETSF,
        TCSETSF2,
        TIOCGPGRP,
        TIOCSPGRP,
        TIOCGWINSZ,
        TIOCSWINSZ,
        KDGKBTYPE,
        KDGKBMODE,
        KDGETLED,
        KDGKBENT,
        VT_OPENQRY,
        VT_GETMODE,
        VT_SETMODE,
        VT_GETSTATE,
        FIONREAD,
        TIOCOUTQ,
        // TIOCGSID is not here: with no session it is ENOTTY before the
        // pointer is looked at, as `tiocgsid()` is. Its EFAULT is checked
        // where it has a session, in `tcgetsid_is_the_session_...`.
        TIOCMGET,
        TIOCGICOUNT,
        TIOCLINUX,
    ] {
        assert_eq!(
            tty_ioctl(VT, cmd as u32, KERNEL),
            Err(FsError::BadAddress),
            "{:#x}",
            cmd
        );
    }
}

// ---- the gaps this tanda closed ----------------------------------------

/// A process of this file's own, made the foreground group of [`VT`], so a
/// signal the terminal sends to that group shows up on it.
fn foreground() -> alloc::sync::Arc<zircon_object::task::Thread> {
    use crate::process::LinuxProcess;
    use crate::thread::ThreadExt;
    use rcore_fs_ramfs::RamFS;
    use zircon_object::task::{Process, Thread, ROOT_JOB};
    static NEXT_PID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(98_200);
    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    let proc =
        Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "fg", LinuxProcess::new(RamFS::new(), 0))
            .unwrap();
    let thread = Thread::create_linux(&proc).unwrap();
    tty_fg_pgrp(VT).store(pid as i32, Ordering::Relaxed);
    thread
}

fn got_winch(thread: &alloc::sync::Arc<zircon_object::task::Thread>) -> bool {
    use crate::thread::ThreadExt;
    let mut lt = thread.lock_linux();
    let got = lt.signals.contains(crate::signal::Signal::SIGWINCH);
    if got {
        lt.take_siginfo(crate::signal::Signal::SIGWINCH);
    }
    got
}

/// A resize in EITHER direction sends `SIGWINCH`, and a resize to the same
/// size sends nothing.
///
/// `resize` over a serial line sets rows and columns together, but `stty
/// cols 100` moves one of them, and a full-screen program that is not told
/// goes on drawing to the width it last heard. Reading only the rows is a
/// `nano` that never reflows on a window dragged sideways.
#[test]
fn a_resize_in_either_direction_tells_the_foreground_group() {
    let _alone = SERIAL.lock();
    let saved: ConsoleWinSize = out(TIOCGWINSZ);
    let fg = foreground();
    let base = ConsoleWinSize {
        ws_row: 30,
        ws_col: 90,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    assert_eq!(set(TIOCSWINSZ, &base), Ok(0));
    let _ = got_winch(&fg);

    // The same size again: nothing happened, so nobody is told.
    assert_eq!(set(TIOCSWINSZ, &base), Ok(0));
    assert!(!got_winch(&fg), "a resize to the same size was announced");

    // Rows only.
    let taller = ConsoleWinSize { ws_row: 31, ..base };
    assert_eq!(set(TIOCSWINSZ, &taller), Ok(0));
    assert!(got_winch(&fg), "a change of rows was not announced");

    // Columns only -- the half that was not measured.
    let wider = ConsoleWinSize {
        ws_col: 100,
        ..taller
    };
    assert_eq!(set(TIOCSWINSZ, &wider), Ok(0));
    assert!(got_winch(&fg), "a change of columns was not announced");

    assert_eq!(set(TIOCSWINSZ, &saved), Ok(0));
    tty_fg_pgrp(VT).store(0, Ordering::Relaxed);
}

/// Handing the terminal to ANOTHER group disarms the double-Ctrl-C.
///
/// The arm is "this group has had one Ctrl-C already", so the second one
/// escalates to `SIGKILL`. A job that finishes and gives the terminal back
/// to the shell must not leave the next job one keystroke from being
/// killed -- and handing it to the SAME group, which is what a shell does
/// over and over, must not disarm what the user has just armed.
#[test]
fn giving_the_terminal_to_another_group_disarms_the_double_interrupt() {
    let _alone = SERIAL.lock();
    let saved = tty_fg_pgrp(VT).load(Ordering::Relaxed);
    let armed = &TTY_STATES[vt_clamp(VT)].ctrl_c_armed_pgid;

    assert_eq!(set(TIOCSPGRP, &5151i32), Ok(0));
    armed.store(5151, Ordering::Relaxed);
    // The same group again: the arm stands.
    assert_eq!(set(TIOCSPGRP, &5151i32), Ok(0));
    assert_eq!(
        armed.load(Ordering::Relaxed),
        5151,
        "handing the terminal back to the same job disarmed it"
    );
    // Another group: disarmed.
    assert_eq!(set(TIOCSPGRP, &5252i32), Ok(0));
    assert_eq!(
        armed.load(Ordering::Relaxed),
        0,
        "the next job started one keystroke from a SIGKILL"
    );
    tty_fg_pgrp(VT).store(saved, Ordering::Relaxed);
    crate::process::clear_interrupt_arm(armed);
}

/// `tcgetpgrp` never answers 0.
///
/// 0 is not a process group, and a shell that reads it compares it with its
/// own `getpgrp()`, decides it is a BACKGROUND job and sends itself
/// `SIGTTIN` -- in a tight loop, because nothing ever changes. A terminal
/// with no group and no caller to ask answers 1.
#[test]
fn a_terminal_with_no_group_does_not_answer_zero() {
    let _alone = SERIAL.lock();
    let saved = tty_fg_pgrp(VT).load(Ordering::Relaxed);
    tty_fg_pgrp(VT).store(0, Ordering::Relaxed);
    assert_eq!(
        out::<i32>(TIOCGPGRP),
        1,
        "a terminal with no foreground group answered 0"
    );
    tty_fg_pgrp(VT).store(saved, Ordering::Relaxed);
}

/// `TCSETSF` throws away the pending end-of-file with the rest of the
/// queue.
///
/// It is `tcsetattr(TCSAFLUSH)`, which every password prompt runs to turn
/// the echo off: what was typed ahead is discarded, and a Ctrl-D typed ahead
/// is part of what was typed. Left behind, the prompt's first `read`
/// answers 0 and the program takes it for an end of input.
#[test]
fn a_flushing_tcsetattr_throws_away_a_pending_end_of_file() {
    let _alone = SERIAL.lock();
    let saved = tcgetattr();
    let sin = vt_stdin(VT);
    sin.buf.lock().clear();
    sin.canon_buf.lock().clear();
    sin.eof_pending.store(true, Ordering::Release);
    sin.vtime_deadline_ns.store(12345, Ordering::Release);

    assert_eq!(set(TCSETSF, &saved), Ok(0));

    assert!(
        !sin.eof_pending.load(Ordering::Acquire),
        "the end of file typed ahead survived the flush"
    );
    assert_eq!(
        sin.vtime_deadline_ns.load(Ordering::Acquire),
        0,
        "and so did the timer of the read that was thrown away"
    );
}

/// `TCFLSH` throws away the input queue for `TCIFLUSH` and `TCIOFLUSH`, and
/// leaves it alone for `TCOFLUSH`.
///
/// The selector is passed BY VALUE and `tcflush(3)` takes it as its own
/// argument, which is how it gets passed wrong; `TCOFLUSH` is "the output",
/// and a console draws synchronously, so there is nothing to throw away.
/// Discarding the input for it is a `tcdrain`-style call eating what the
/// user typed.
#[test]
fn a_flush_of_the_output_leaves_the_input_queue_alone() {
    let _alone = SERIAL.lock();
    let sin = vt_stdin(VT);
    const TCIFLUSH: usize = 0;
    const TCOFLUSH: usize = 1;
    const TCIOFLUSH: usize = 2;

    sin.buf.lock().clear();
    sin.push_bytes(b"typed");
    assert_eq!(tty_ioctl(VT, TCFLSH as u32, TCOFLUSH), Ok(0));
    assert_eq!(
        sin.buf.lock().len(),
        5,
        "a flush of the output threw the input away"
    );

    assert_eq!(tty_ioctl(VT, TCFLSH as u32, TCIOFLUSH), Ok(0));
    assert!(
        sin.buf.lock().is_empty(),
        "TCIOFLUSH left the input queue behind"
    );

    sin.push_bytes(b"typed");
    assert_eq!(tty_ioctl(VT, TCFLSH as u32, TCIFLUSH), Ok(0));
    assert!(sin.buf.lock().is_empty());

    // A fourth value is `EINVAL`: a caller that got the selector wrong
    // otherwise believes the queue was thrown away.
    assert_eq!(
        tty_ioctl(VT, TCFLSH as u32, 3),
        Err(FsError::InvalidParam),
        "a selector that is not one of the three was accepted"
    );
}
