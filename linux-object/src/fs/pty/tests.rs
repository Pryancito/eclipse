//! Host tests for the pseudo-terminal pair.
//!
//! Every terminal emulator, `ssh` session and `tmux` pane runs through
//! this. It is a second, independent implementation of the line discipline
//! (the console's lives in `stdio.rs`), so the two can drift apart, and a
//! regression here is invisible until someone is typing into a shell.
//!
//! Unlike the console's, this one's echo **is** observable: it goes into
//! the same queue the master reads, so these tests check what the terminal
//! would actually display as well as what the program would read.
//!
//! A `Pty` owns all its state, so each test builds its own pair and
//! nothing is shared — no serialisation needed.

use super::*;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::mem::ManuallyDrop;

/// `crate::sync`'s interrupt switch, in the two shapes these tests need.
mod interrupts {
    use crate::sync::test_interrupt;

    pub(super) fn clear() {
        test_interrupt::clear();
    }

    /// From the very next check on, every wait must give up.
    pub(super) fn interrupt_now() {
        test_interrupt::interrupt_after(0, crate::error::LxError::EINTR);
    }
}

/// A waker that does nothing. Polled by hand, not with `block_on`: a
/// mutation that leaves the wait with no way out would hang instead of
/// failing, and a hang is not a detected failure.
fn noop_waker() -> core::task::Waker {
    use core::task::{RawWaker, RawWakerVTable, Waker};
    unsafe fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(core::ptr::null(), &VTABLE)
    }
    unsafe fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) }
}

/// A `read` on a pty hears from the PTY and from nothing that happens to
/// the reader. So a shell waiting for a line that never comes -- every
/// terminal emulator, every `ssh` session, every `tmux` pane -- sat in a
/// wait that no signal, no `kill` and not even its own process exiting
/// could reach.
#[test]
fn a_read_on_a_silent_pty_can_still_be_killed() {
    interrupts::clear();
    let p = pty();
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut fut = readable_future(&p, p.master_bus.clone(), Pty::master_readable, false);
    assert!(
        matches!(fut.as_mut().poll(&mut cx), Poll::Pending),
        "nothing has been written, so the read has to wait"
    );

    interrupts::interrupt_now();
    let ended = matches!(
        fut.as_mut().poll(&mut cx),
        Poll::Ready(Err(FsError::Interrupted))
    );
    interrupts::clear();
    assert!(
        ended,
        "a read nothing will ever answer must give up when the thread is \
         killed: FsError::Interrupted is what becomes EINTR"
    );
}

/// The argument of a terminal ioctl is the caller's pointer, copied as
/// `copy_to_user`/`copy_from_user` copy it: a bad one is `EFAULT`. It
/// was dereferenced as it came, so `ioctl(ptmx, TCGETS, 0)` wrote a
/// `termios` to address 0 in the kernel.
/// `tcdrain(3)` (`TCSBRK` 1) and `tcsendbreak(3)` answered `ENOTTY`, so
/// a program that drains before it exits saw its terminal as no
/// terminal. `tcflow(3)` (`TCXONC`) holds and releases the slave's output
/// as Ctrl-S and Ctrl-Q do, sends STOP/START, and refuses a fifth action.
#[test]
fn tcdrain_and_tcflow_are_terminal_requests() {
    let p = pty();
    for cmd in [TCSBRK, TCSBRKP, TIOCSBRK, TIOCCBRK] {
        for arg in [0, 1] {
            assert_eq!(p.ioctl(cmd as u32, arg, false), Ok(0), "{:#x} {}", cmd, arg);
        }
    }
    p.slave_write(b"x");
    assert_eq!(p.ioctl(TCXONC as u32, 0, false), Ok(0), "TCOOFF");
    assert!(!p.master_readable(), "output held by TCOOFF");
    assert_eq!(p.ioctl(TCXONC as u32, 1, false), Ok(0), "TCOON");
    assert!(p.master_readable(), "output released by TCOON");
    p.inner.lock().output.clear();
    assert_eq!(p.ioctl(TCXONC as u32, 2, false), Ok(0), "TCIOFF");
    assert_eq!(p.ioctl(TCXONC as u32, 3, false), Ok(0), "TCION");
    let sent: Vec<u8> = p.inner.lock().output.iter().copied().collect();
    assert_eq!(sent, [0x13, 0x11], "STOP then START, as c_cc names them");
    assert_eq!(p.ioctl(TCXONC as u32, 4, false), Err(FsError::InvalidParam));
    assert_eq!(p.ioctl(TCXONC as u32, 4, true), Err(FsError::InvalidParam));
}

/// `ptsname(3)` and `unlockpt(3)` are asked of the master; the slave
/// answered `TIOCGPTN` too, where Linux says `ENOTTY`.
#[test]
fn the_pair_s_number_and_lock_are_the_master_s() {
    let p = pty();
    let mut v = 0u32;
    let at = &mut v as *mut u32 as usize;
    for cmd in [TIOCGPTN, TIOCSPTLCK, TIOCGPTLCK] {
        assert_eq!(
            p.ioctl(cmd as u32, at, false),
            Err(FsError::NotSupported),
            "{:#x}",
            cmd
        );
    }
    assert_eq!(p.ioctl(TIOCGPTLCK as u32, at, true), Ok(0));
    assert_eq!(v, 0, "the fixture's pair is unlocked");
}

#[test]
fn a_bad_ioctl_pointer_is_efault_and_a_good_one_is_written() {
    let p = pty();
    for cmd in [TCGETS, TCSETS, TIOCGWINSZ, TIOCSWINSZ, TIOCGPTN, TIOCSPTLCK] {
        assert_eq!(
            p.ioctl(cmd as u32, 0, true),
            Err(FsError::BadAddress),
            "ioctl {:#x} with a NULL argument",
            cmd
        );
    }
    let mut ws = ConsoleWinSize::default();
    assert_eq!(
        p.ioctl(
            TIOCGWINSZ as u32,
            &mut ws as *mut ConsoleWinSize as usize,
            true
        ),
        Ok(0)
    );
}

fn read_wait(p: &Pty, slave: bool) -> PtyReadFuture<'_> {
    PtyReadFuture {
        pty: p,
        bus: if slave {
            p.slave_bus.clone()
        } else {
            p.master_bus.clone()
        },
        check: if slave {
            Pty::slave_readable
        } else {
            Pty::master_readable
        },
        sub_id: None,
        timer: None,
        signal: crate::sync::SignalWake::new(),
        slave,
    }
}

/// A read whose thread takes its waker keeps the insurance tick against
/// a lost wake: the bus wakes it for a byte and the thread for a signal,
/// and the tick is what is left if the bus ever misses one.
#[test]
fn a_parked_read_on_a_silent_pty_keeps_its_tick_and_can_be_killed() {
    use crate::sync::test_interrupt;
    let p = pty();
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    for slave in [false, true] {
        interrupts::clear();
        test_interrupt::takes_wakers(true);
        let mut fut = read_wait(&p, slave);
        assert!(matches!(Pin::new(&mut fut).poll(&mut cx), Poll::Pending));
        assert!(fut.timer.is_some(), "slave={}: no insurance tick", slave);
        assert!(test_interrupt::parked_wait().is_some());

        interrupts::interrupt_now();
        let ended = matches!(
            Pin::new(&mut fut).poll(&mut cx),
            Poll::Ready(Err(FsError::Interrupted))
        );
        assert!(ended, "slave={}", slave);
        drop(fut);
        assert_eq!(test_interrupt::parked_wait(), None);
    }
    interrupts::clear();
}

/// A thread that takes no waker keeps the tick that looks for a signal.
#[test]
fn a_read_the_thread_does_not_take_keeps_its_tick() {
    interrupts::clear();
    let p = pty();
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut fut = read_wait(&p, false);
    assert!(matches!(Pin::new(&mut fut).poll(&mut cx), Poll::Pending));
    assert!(fut.timer.is_some());
}

/// A fresh pair with one slave open, as `alloc_ptmx` + `open_pts` would
/// leave it, but without registering in the global `PTYS` map.
fn pty() -> Pty {
    Pty {
        id: 0,
        feed: Mutex::new(()),
        inner: Mutex::new(PtyInner {
            input: VecDeque::new(),
            canon: VecDeque::new(),
            lnext: false,
            modem: 0,
            stopped: false,
            eof_pending: false,
            input_consumed: 0,
            eof_marks: VecDeque::new(),
            pending: VecDeque::new(),
            output: VecDeque::new(),
            out_column: 0,
            termios: Termios::default_tty(),
            winsize: ConsoleWinSize {
                ws_row: 24,
                ws_col: 80,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
            packet: false,
            pktstatus: 0,
        }),
        master_bus: Arc::new(Mutex::new(EventBus::default())),
        slave_bus: Arc::new(Mutex::new(EventBus::default())),
        fg_pgrp: AtomicI32::new(0),
        session: crate::fs::ctty::Owner::new(),
        ctrl_c_armed_pgid: AtomicI32::new(0),
        slave_open: AtomicI32::new(1),
        slave_ever_open: AtomicBool::new(true),
        master_closed: AtomicBool::new(false),
        locked: AtomicBool::new(false),
        vtime_deadline_ns: AtomicU64::new(0),
        slave_need: AtomicUsize::new(0),
        owner: Mutex::new(devpts::Owner::of(0)),
    }
}

/// `tcflush(fd, TCIFLUSH)` from the program throws away what was typed
/// ahead. This used to answer `Ok(0)` and keep every byte, which is how
/// type-ahead ends up inside a password prompt.
#[test]
fn tciflush_from_the_slave_discards_typed_ahead_input() {
    let p = pty();
    p.master_write(b"secret-typed-early\r");
    assert!(!p.inner.lock().input.is_empty());
    assert_eq!(p.ioctl(TCFLSH as u32, 0, false), Ok(0));
    assert!(p.inner.lock().input.is_empty());
    assert!(p.inner.lock().canon.is_empty());
    assert_eq!(slave_reads(&p), Vec::<String>::new());
}

fn set_pkt(p: &Pty, on: i32) -> Result<usize> {
    p.ioctl(TIOCPKT as u32, &on as *const i32 as usize, true)
}

fn master_take(p: &Pty) -> Result<Vec<u8>> {
    let mut buf = [0u8; 64];
    let n = p.master_read(&mut buf)?;
    Ok(buf[..n].to_vec())
}

/// VTE sets packet mode on every pty it opens and gives up with
/// "Failed to open PTY: Inappropriate ioctl for device" on `ENOTTY`.
/// The master takes it, says so back, and the slave does not.
#[test]
fn packet_mode_is_the_master_s_request() {
    let p = pty();
    assert_eq!(set_pkt(&p, 1), Ok(0));
    let mut v: i32 = -1;
    assert_eq!(
        p.ioctl(TIOCGPKT as u32, &mut v as *mut i32 as usize, true),
        Ok(0)
    );
    assert_eq!(v, 1);
    assert_eq!(set_pkt(&p, 0), Ok(0));
    assert_eq!(
        p.ioctl(TIOCGPKT as u32, &mut v as *mut i32 as usize, true),
        Ok(0)
    );
    assert_eq!(v, 0);
    let one: i32 = 1;
    assert_eq!(
        p.ioctl(TIOCPKT as u32, &one as *const i32 as usize, false),
        Err(FsError::NotSupported)
    );
    assert_eq!(p.ioctl(TIOCPKT as u32, 0, true), Err(FsError::BadAddress));
}

/// In packet mode program output reaches the master behind a
/// `TIOCPKT_DATA` byte; out of it, as it is.
#[test]
fn packet_mode_puts_a_data_byte_ahead_of_output() {
    let p = pty();
    set_pkt(&p, 1).unwrap();
    p.slave_write(b"hi");
    assert_eq!(master_take(&p), Ok(vec![TIOCPKT_DATA, b'h', b'i']));
    assert_eq!(master_take(&p), Err(FsError::Again));
    set_pkt(&p, 0).unwrap();
    p.slave_write(b"yo");
    assert_eq!(master_take(&p), Ok(b"yo".to_vec()));
}

/// Ctrl-S and Ctrl-Q reach a packet-mode master as lone status bytes,
/// readable even while the output is held.
#[test]
fn packet_mode_reports_stop_and_start() {
    let p = pty();
    set_flags(&p, |t| t.c_iflag |= IXON);
    set_pkt(&p, 1).unwrap();
    p.slave_write(b"x");
    p.master_write(&[0o23]);
    assert!(p.master_readable());
    assert_eq!(master_take(&p), Ok(vec![TIOCPKT_STOP]));
    assert!(!p.master_readable(), "output is held while stopped");
    p.master_write(&[0o21]);
    assert_eq!(master_take(&p), Ok(vec![TIOCPKT_START]));
    assert_eq!(master_take(&p), Ok(vec![TIOCPKT_DATA, b'x']));
}

/// The slave's flushes are news to a packet-mode master; turning packet
/// mode on starts from a clean status.
#[test]
fn packet_mode_reports_the_slave_s_flushes() {
    let p = pty();
    set_pkt(&p, 1).unwrap();
    assert_eq!(p.ioctl(TCFLSH as u32, 2, false), Ok(0));
    assert_eq!(
        master_take(&p),
        Ok(vec![TIOCPKT_FLUSHREAD | TIOCPKT_FLUSHWRITE])
    );
    // The master flushing its own queues tells it nothing.
    assert_eq!(p.ioctl(TCFLSH as u32, 2, true), Ok(0));
    assert_eq!(master_take(&p), Err(FsError::Again));
    // A status left from before packet mode went off is not replayed.
    assert_eq!(p.ioctl(TCFLSH as u32, 0, false), Ok(0));
    set_pkt(&p, 0).unwrap();
    set_pkt(&p, 1).unwrap();
    assert_eq!(master_take(&p), Err(FsError::Again));
}

/// `pty_set_termios`: whether the slave does ^S/^Q itself.
#[test]
fn packet_mode_reports_flow_control_changes() {
    let p = pty();
    set_flags(&p, |t| t.c_iflag |= IXON);
    set_pkt(&p, 1).unwrap();
    let mut t = p.inner.lock().termios;
    t.c_iflag &= !IXON;
    assert_eq!(
        p.ioctl(TCSETS as u32, &t as *const Termios as usize, false),
        Ok(0)
    );
    assert_eq!(master_take(&p), Ok(vec![TIOCPKT_NOSTOP]));
    t.c_iflag |= IXON;
    assert_eq!(
        p.ioctl(TCSETS as u32, &t as *const Termios as usize, false),
        Ok(0)
    );
    assert_eq!(master_take(&p), Ok(vec![TIOCPKT_DOSTOP]));
    // No change, no news.
    assert_eq!(
        p.ioctl(TCSETS as u32, &t as *const Termios as usize, false),
        Ok(0)
    );
    assert_eq!(master_take(&p), Err(FsError::Again));
}

/// Half-typed line included: the line being assembled is part of the input
/// queue (`n_tty_flush_buffer` resets both).
#[test]
fn tciflush_discards_a_half_typed_line_too() {
    let p = pty();
    p.master_write(b"half-a-line");
    assert!(!p.inner.lock().canon.is_empty());
    assert_eq!(p.ioctl(TCFLSH as u32, 0, false), Ok(0));
    assert!(p.inner.lock().canon.is_empty());
    p.master_write(b"rest\r");
    assert_eq!(slave_reads(&p), vec![String::from("rest\n")]);
}

/// `TCOFLUSH` from the program drops what it wrote and the terminal has
/// not read yet, and leaves the input queue alone.
#[test]
fn tcoflush_from_the_slave_drops_pending_output_only() {
    let p = pty();
    p.master_write(b"typed\r");
    p.slave_write(b"printed");
    assert!(!p.inner.lock().output.is_empty());
    assert_eq!(p.ioctl(TCFLSH as u32, 1, false), Ok(0));
    assert!(p.inner.lock().output.is_empty());
    assert!(!p.inner.lock().input.is_empty());
}

/// `TCIOFLUSH` takes both, and the selector is read by value.
#[test]
fn tcioflush_takes_both_queues() {
    let p = pty();
    p.master_write(b"typed\r");
    p.slave_write(b"printed");
    assert_eq!(p.ioctl(TCFLSH as u32, 2, false), Ok(0));
    assert!(p.inner.lock().input.is_empty());
    assert!(p.inner.lock().output.is_empty());
}

/// A selector outside the three is `EINVAL` (`tty_perform_flush`'s
/// `default:`), not a silent success over the wrong queue.
#[test]
fn an_unknown_flush_selector_is_einval() {
    let p = pty();
    p.master_write(b"typed\r");
    assert_eq!(p.ioctl(TCFLSH as u32, 3, false), Err(FsError::InvalidParam));
    assert_eq!(
        p.ioctl(TCFLSH as u32, usize::MAX, false),
        Err(FsError::InvalidParam)
    );
    // And nothing was thrown away on the way to the error.
    assert!(!p.inner.lock().input.is_empty());
}

/// From the master the two queues swap over: the master READS program
/// output, so its `TCIFLUSH` is the one that drops it.
#[test]
fn the_masters_queues_are_the_other_way_round() {
    let p = pty();
    p.master_write(b"typed\r");
    p.slave_write(b"printed");
    assert_eq!(p.ioctl(TCFLSH as u32, 0, true), Ok(0));
    assert!(p.inner.lock().output.is_empty());
    assert!(!p.inner.lock().input.is_empty());
    assert_eq!(p.ioctl(TCFLSH as u32, 1, true), Ok(0));
    assert!(p.inner.lock().input.is_empty());
}

/// Flushing the input queue must not un-announce an EOF: the slave is
/// readable while the master is gone, and nobody re-announces that.
#[test]
fn flushing_input_keeps_the_hangup_readable() {
    let p = pty();
    p.master_write(b"typed\r");
    p.master_closed.store(true, Ordering::Relaxed);
    p.slave_bus.lock().set(Event::READABLE);
    assert_eq!(p.ioctl(TCFLSH as u32, 0, false), Ok(0));
    assert!(p.slave_readable());
    assert!(p.slave_bus.lock().events().contains(Event::READABLE));
}

fn set_flags(p: &Pty, f: impl FnOnce(&mut Termios)) {
    f(&mut p.inner.lock().termios);
}

/// Everything the program would read right now, one `read` at a time (so
/// canonical mode's one-line-per-read rule shows up).
fn slave_reads(p: &Pty) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        let mut buf = [0u8; 64];
        match p.slave_read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.push(String::from_utf8_lossy(&buf[..n]).into_owned()),
            Err(_) => break,
        }
    }
    out
}

/// Everything the terminal would display right now.
fn master_drain(p: &Pty) -> String {
    let mut out = String::new();
    loop {
        let mut buf = [0u8; 128];
        match p.master_read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.push_str(&String::from_utf8_lossy(&buf[..n])),
            Err(_) => break,
        }
    }
    out
}

/// The two INode ends of one pair, for the tests that go in through
/// `write_at` and `poll` rather than straight at the discipline.
///
/// Never dropped: `Drop for PtyMaster` reaches into the global `PTYS` map,
/// and these pairs were never registered there. Everything else in this
/// module keeps to its own `Pty`, and this keeps that true.
fn ends(p: Arc<Pty>) -> (ManuallyDrop<PtyMaster>, ManuallyDrop<PtySlave>) {
    (
        ManuallyDrop::new(PtyMaster { pty: p.clone() }),
        ManuallyDrop::new(PtySlave { pty: p }),
    )
}

const DEL: u8 = 0x7f;
const CTRL_C: u8 = 3;
const CTRL_D: u8 = 4;
const CTRL_O: u8 = 15;
const CTRL_Q: u8 = 17;
const CTRL_R: u8 = 18;
const CTRL_S: u8 = 19;
const CTRL_U: u8 = 21;
const CTRL_V: u8 = 22;
const CTRL_W: u8 = 23;

// ---- echo_byte, on its own -----------------------------------------

/// A `Termios` with these `c_lflag` bits and no output post-processing.
fn lflag(bits: u32) -> Termios {
    let mut t = Termios::default_tty();
    t.c_lflag = bits;
    t.c_oflag = 0;
    t
}

/// Echo one byte with a throwaway column, and hand back what went out.
fn echoed(t: &Termios, c: u8) -> Vec<u8> {
    let mut out = VecDeque::new();
    let mut col = 0usize;
    echo_byte(&mut out, c, t, &mut col);
    Vec::from(out)
}

#[test]
fn echo_byte_renders_each_class_of_character() {
    let mut out = VecDeque::new();
    let mut col = 0usize;
    // ECHO off: nothing written, and the caller is told so.
    assert!(!echo_byte(&mut out, b'a', &lflag(0), &mut col));
    assert!(out.is_empty());

    // Newline becomes CRLF only when OPOST|ONLCR are both on.
    let mut t = lflag(ECHO);
    t.c_oflag = O_OPOST | O_ONLCR;
    let mut out = VecDeque::new();
    let mut col = 0usize;
    assert!(echo_byte(&mut out, b'\n', &t, &mut col));
    assert_eq!(Vec::from(out), b"\r\n");
    assert_eq!(echoed(&lflag(ECHO), b'\n'), b"\n".to_vec());

    // Backspace and DEL both erase visually.
    for c in [0x08u8, DEL] {
        assert_eq!(echoed(&lflag(ECHO), c), b"\x08 \x08".to_vec());
    }

    // Tab and CR go out as themselves, never as ^I / ^M.
    assert_eq!(echoed(&lflag(ECHO | ECHOCTL), b'\t'), b"\t".to_vec());
    assert_eq!(echoed(&lflag(ECHO | ECHOCTL), b'\r'), b"\r".to_vec());

    // Other control characters: caret notation under ECHOCTL, raw without.
    assert_eq!(echoed(&lflag(ECHO | ECHOCTL), CTRL_C), b"^C".to_vec());
    assert_eq!(echoed(&lflag(ECHO), CTRL_C), alloc::vec![CTRL_C]);
}

#[test]
fn an_echoed_byte_goes_through_the_same_output_rule_as_program_output() {
    // `__process_echoes` hands every byte it is about to put out to
    // `do_output_char` when OPOST is set (`drivers/tty/n_tty.c`), so a
    // terminal with OCRNL echoes a typed carriage return as a newline.
    // Before this the echo path only knew OPOST|ONLCR.
    let mut t = lflag(ECHO);
    t.c_oflag = O_OPOST | O_OCRNL;
    assert_eq!(echoed(&t, b'\r'), b"\n".to_vec());
}

#[test]
fn an_echo_the_rule_swallowed_does_not_claim_to_have_written_anything() {
    // ONOCR at column zero. A `true` here wakes the master for a queue
    // that has nothing new in it.
    let mut t = lflag(ECHO);
    t.c_oflag = O_OPOST | O_ONOCR;
    let mut out = VecDeque::new();
    let mut col = 0usize;
    assert!(!echo_byte(&mut out, b'\r', &t, &mut col));
    assert!(out.is_empty());
}

#[test]
fn echoed_bytes_move_the_same_cursor_the_program_output_moves() {
    // One line on one screen. If the echo of a typed character did not
    // count, ONOCR would think the cursor was still at column zero and
    // swallow the carriage return that ends the line.
    let mut t = lflag(ECHO);
    t.c_oflag = O_OPOST | O_ONOCR;
    let mut out = VecDeque::new();
    let mut col = 0usize;
    echo_byte(&mut out, b'a', &t, &mut col);
    assert_eq!(col, 1);
    assert!(echo_byte(&mut out, b'\r', &t, &mut col));
    assert_eq!(Vec::from(out), b"a\r".to_vec());
}

#[test]
fn a_run_that_does_not_fit_leaves_the_cursor_where_it_was() {
    // out_post is whole-or-nothing, and a column that moved for bytes
    // that never went out would make every later ONOCR decision wrong.
    let mut t = Termios::default_tty();
    t.c_oflag = O_OPOST;
    let mut out: VecDeque<u8> = (0..TTY_OUTPUT_CAP as u32).map(|_| b'x').collect();
    let mut col = 7usize;
    assert_eq!(out_post(&mut out, &t, &mut col, b"ab"), Posted::Full);
    assert_eq!(col, 7);
    assert_eq!(out.len(), TTY_OUTPUT_CAP);
}

// ---- the whole of c_oflag, end to end -------------------------------

/// Set this PTY's output flags, leaving everything else stock.
fn with_oflag(p: &Pty, bits: u32) {
    p.inner.lock().termios.c_oflag = bits;
}

#[test]
fn program_output_gets_the_whole_output_word_not_just_onlcr() {
    // The bug: every site asked `OPOST && ONLCR` together, so `stty opost
    // -onlcr ocrnl` -- a perfectly ordinary thing to ask for -- fell into
    // the raw branch and the carriage return went out untranslated.
    let p = pty();
    with_oflag(&p, O_OPOST | O_OCRNL);
    assert_eq!(p.slave_write(b"a\rb"), 3);
    assert_eq!(master_drain(&p), "a\nb");
}

#[test]
fn onocr_swallows_the_carriage_return_without_shortening_the_write() {
    // The writer must be told all three bytes were taken. A short count
    // here has it offer the same carriage return again, for ever.
    let p = pty();
    with_oflag(&p, O_OPOST | O_ONOCR);
    assert_eq!(p.slave_write(b"\rab"), 3);
    assert_eq!(master_drain(&p), "ab");
}

#[test]
fn the_column_carries_across_separate_writes() {
    // It is one line on one screen, so where the last write left the
    // cursor is where the next one starts. Keeping the column in a local
    // would make the first byte of every write look like column zero.
    let p = pty();
    with_oflag(&p, O_OPOST | O_ONOCR);
    p.slave_write(b"ab");
    p.slave_write(b"\r");
    assert_eq!(master_drain(&p), "ab\r", "mid-line, so the return stands");
}

/// ...and does not wake the terminal either.
///
/// The count is what the writer is told; the wake-up is what the terminal
/// is told, and here they disagree on purpose. Waking on the count hands
/// the emulator a `poll` that says READABLE over a queue with nothing new
/// in it, and the `read` behind it answers `EAGAIN` -- a spin on every
/// swallowed carriage return.
#[test]
fn a_write_of_nothing_but_swallowed_returns_is_consumed_whole() {
    let p = pty();
    with_oflag(&p, O_OPOST | O_ONOCR);
    assert_eq!(p.slave_write(b"\r\r\r"), 3);
    assert!(
        !p.master_bus.lock().events().contains(Event::READABLE),
        "the terminal was woken for bytes that never went out"
    );
    assert_eq!(master_drain(&p), "");
    // A byte that does go out still wakes it.
    p.slave_write(b"a");
    assert!(p.master_bus.lock().events().contains(Event::READABLE));
}

#[test]
fn olcuc_reaches_the_terminal() {
    let p = pty();
    with_oflag(&p, O_OPOST | O_OLCUC);
    p.slave_write(b"hola\n");
    assert_eq!(master_drain(&p), "HOLA\n");
}

#[test]
fn the_program_leaves_the_cursor_where_the_echo_picks_it_up() {
    // The other direction of the shared cursor, and the one a local would
    // hide: the input path has to start from where the program's last
    // write left the line, or the first thing the user types after a
    // prompt looks like column zero and ONOCR swallows the return that
    // ends it.
    let p = pty();
    with_oflag(&p, O_OPOST | O_ONOCR);
    {
        let mut inner = p.inner.lock();
        inner.termios.c_lflag = ECHO;
        // ICRNL is on in the cooked default and would turn the typed
        // return into a newline before the echo ever saw it.
        inner.termios.c_iflag = 0;
    }
    p.slave_write(b"$ ");
    assert_eq!(master_drain(&p), "$ ");
    // Mid-line now, so the typed return is a real one and is echoed.
    p.master_write(b"\r");
    assert_eq!(master_drain(&p), "\r");
}

#[test]
fn the_echo_and_the_program_share_one_cursor() {
    // A typed character is on the same line as the program's output, so
    // ONOCR has to count it. Two columns would make the terminal drop a
    // carriage return that was wanted, or send one that was not.
    let p = pty();
    with_oflag(&p, O_OPOST | O_ONOCR);
    // Raw mode so the typed byte is echoed and delivered at once.
    p.inner.lock().termios.c_lflag = ECHO;
    p.master_write(b"x");
    assert_eq!(master_drain(&p), "x");
    // The cursor is at column 1 now, so a program's return is a real one.
    p.slave_write(b"\r");
    assert_eq!(master_drain(&p), "\r");
}

#[test]
fn the_stock_terminal_still_turns_a_newline_into_carriage_return_newline() {
    // The one translation that was already working, and the one every
    // shell on the machine depends on.
    let p = pty();
    p.slave_write(b"hola\n");
    assert_eq!(master_drain(&p), "hola\r\n");
}

#[test]
fn a_raw_terminal_translates_nothing_at_all() {
    let p = pty();
    with_oflag(&p, 0);
    p.slave_write(b"a\r\nb");
    assert_eq!(master_drain(&p), "a\r\nb");
}

#[test]
fn a_swallowed_run_is_not_a_full_queue() {
    // The two are one answer only if you never have to tell them apart,
    // and `slave_write` does: a writer told its byte did not fit offers
    // the same byte again for ever.
    let mut t = Termios::default_tty();
    t.c_oflag = O_OPOST | O_ONOCR;
    let mut out = VecDeque::new();
    let mut col = 0usize;
    assert_eq!(out_post(&mut out, &t, &mut col, b"\r"), Posted::Nothing);
    assert!(out.is_empty());
}

#[test]
fn a_rubout_takes_the_shared_column_back_with_it() {
    // The rubout is three bytes that leave the cursor one column to the
    // left of where it was, and the column has to know. VKILL's identical
    // `\x08 \x08` went through the rule two lines away from VERASE's,
    // which did not.
    let p = pty();
    p.master_write(b"abc");
    assert_eq!(p.inner.lock().out_column, 3);
    p.master_write(b"\x7f");
    assert_eq!(master_drain(&p), "abc\x08 \x08");
    assert_eq!(p.inner.lock().out_column, 2, "the cursor moved left");
}

#[test]
fn a_tab_after_a_rubout_lands_on_the_stop_the_cursor_is_actually_on() {
    // What a drifted column costs, in the one rule that reads it: a tab
    // expands from the column, so one byte of drift across a tab stop is
    // eight columns of difference on screen. Eight typed, one rubbed out,
    // so the cursor is at seven and the tab is worth one column -- with
    // the column stuck at eight it is worth a whole stop.
    let p = pty();
    p.master_write(b"12345678");
    p.master_write(b"\x7f");
    assert_eq!(p.inner.lock().out_column, 7);
    let _ = master_drain(&p);
    p.slave_write(b"\t");
    assert_eq!(p.inner.lock().out_column, 8, "one column, not a whole stop");
}

#[test]
fn the_signal_label_goes_out_through_the_output_rule_like_everything_else() {
    // The `^C` and its newline were written straight onto the queue as
    // `^C\r\n`, around the rule the same bytes from a program obey. With
    // ONLCR off the terminal returns its own carriage, so the extra one is
    // a column the cursor loses.
    let p = pty();
    with_oflag(&p, O_OPOST);
    p.master_write(b"\x03");
    assert_eq!(master_drain(&p), "^C\n");
}

#[test]
fn the_reprint_label_does_too() {
    let p = pty();
    with_oflag(&p, O_OPOST);
    p.master_write(b"ab\x12");
    assert_eq!(master_drain(&p), "ab^R\nab");
}

// ---- canonical input ------------------------------------------------

#[test]
fn a_canonical_line_reaches_the_program_only_on_its_newline() {
    let p = pty();
    p.master_write(b"hola");
    // Still being edited: nothing for the program to read yet.
    assert!(!p.slave_readable());
    // But it is already echoed to the terminal.
    assert_eq!(master_drain(&p), "hola");
    p.master_write(b"\n");
    assert_eq!(slave_reads(&p), vec!["hola\n"]);
    assert_eq!(master_drain(&p), "\r\n");
}

#[test]
fn a_canonical_read_stops_at_the_end_of_one_line() {
    let p = pty();
    p.master_write(b"una\ndos\n");
    // Two lines queued, but each read returns exactly one -- what a shell
    // depends on to not swallow the next command.
    assert_eq!(slave_reads(&p), vec!["una\n", "dos\n"]);
}

#[test]
fn a_raw_read_takes_everything_queued() {
    let p = pty();
    set_flags(&p, |t| t.c_lflag &= !ICANON);
    p.master_write(b"una\ndos\n");
    assert_eq!(slave_reads(&p), vec!["una\ndos\n"]);
}

/// A raw terminal with `min`/`time` set, as `stty -icanon min N time M`
/// leaves it.
fn raw(p: &Pty, vmin: u8, vtime: u8) {
    set_flags(p, |t| {
        t.c_lflag &= !ICANON;
        t.c_cc[VMIN_CC] = vmin;
        t.c_cc[VTIME_CC] = vtime;
    });
}

#[test]
fn a_raw_read_with_min_zero_comes_back_empty_instead_of_waiting() {
    // `stty -icanon min 0 time 0` is the polling read, and POSIX says it
    // returns at once with whatever is there, including nothing. This end
    // answered EAGAIN, so a program with a blocking descriptor waited for
    // a byte that was never going to be typed. It is the same shape as any
    // "no data" mistaken for "not ready yet": the queue cannot tell the
    // two apart, only VMIN can.
    let p = pty();
    raw(&p, 0, 0);
    let mut buf = [0u8; 16];
    assert_eq!(p.slave_read(&mut buf), Ok(0));
}

#[test]
fn nothing_queued_and_nothing_asked_for_is_not_a_reason_to_wake_a_reader() {
    // The floor of one byte on the count a reader parks on. Without it a
    // terminal with an empty queue reads as ready before any read has
    // parked, and the blocking loop goes round on nothing.
    let p = pty();
    raw(&p, 1, 0);
    assert!(!p.slave_read_ready());
    p.master_write(b"a");
    assert!(p.slave_read_ready());
}

#[test]
fn a_raw_read_with_min_zero_still_takes_what_is_queued() {
    let p = pty();
    raw(&p, 0, 0);
    p.master_write(b"abc");
    let mut buf = [0u8; 16];
    assert_eq!(p.slave_read(&mut buf), Ok(3));
    assert_eq!(&buf[..3], b"abc");
    // And is empty again straight after, without waiting.
    assert_eq!(p.slave_read(&mut buf), Ok(0));
}

#[test]
fn a_raw_read_with_the_default_minimum_waits_for_its_byte() {
    // VMIN=1 is the cooked default and the one `stty raw` leaves alone, so
    // this is the behaviour that must not change: an empty queue waits.
    let p = pty();
    raw(&p, 1, 0);
    let mut buf = [0u8; 16];
    assert_eq!(p.slave_read(&mut buf), Err(FsError::Again));
    assert!(!p.slave_read_ready());
}

#[test]
fn a_raw_read_holds_the_bytes_back_until_the_minimum_is_met() {
    let p = pty();
    raw(&p, 4, 0);
    let mut buf = [0u8; 16];
    p.master_write(b"ab");
    assert_eq!(p.slave_read(&mut buf), Err(FsError::Again));
    p.master_write(b"cd");
    assert_eq!(p.slave_read(&mut buf), Ok(4));
    assert_eq!(&buf[..4], b"abcd");
}

#[test]
fn the_wait_and_the_read_agree_on_when_a_raw_read_is_over() {
    // `File::read` is `loop { read_at; on EAGAIN await the wait }`. If the
    // wait says ready while the read says not yet, the loop spins at full
    // tilt on a terminal that is merely half way to its minimum.
    let p = pty();
    raw(&p, 4, 0);
    let mut buf = [0u8; 16];
    for n in 0..4 {
        assert_eq!(
            p.slave_read(&mut buf),
            Err(FsError::Again),
            "{} byte(s) queued",
            n
        );
        assert!(!p.slave_read_ready(), "{} byte(s) queued", n);
        p.master_write(b"x");
    }
    assert!(p.slave_read_ready());
    assert_eq!(p.slave_read(&mut buf), Ok(4));
}

#[test]
fn a_buffer_smaller_than_the_minimum_does_not_wait_for_ever() {
    // `read(fd, buf, 2)` under `min 4`: the caller cannot take four bytes,
    // so a read that insisted on four would never come back. The wait has
    // to know this too, or the reader sleeps through the wakeup that would
    // have let it through.
    let p = pty();
    raw(&p, 4, 0);
    let mut buf = [0u8; 2];
    assert_eq!(p.slave_read(&mut buf), Err(FsError::Again));
    p.master_write(b"ab");
    assert!(p.slave_read_ready());
    assert_eq!(p.slave_read(&mut buf), Ok(2));
}

#[test]
fn a_hangup_hands_over_what_is_queued_however_short_of_the_minimum() {
    // Nothing more is coming, so a count that can never be reached would
    // strand the bytes that did arrive.
    let p = pty();
    raw(&p, 8, 0);
    p.master_write(b"ab");
    let mut buf = [0u8; 16];
    assert_eq!(p.slave_read(&mut buf), Err(FsError::Again));
    p.master_closed.store(true, Ordering::Relaxed);
    assert!(p.slave_read_ready());
    assert_eq!(p.slave_read(&mut buf), Ok(2));
    assert_eq!(p.slave_read(&mut buf), Ok(0), "and then end of file");
}

#[test]
fn min_zero_does_not_swallow_the_end_of_file_of_a_closed_master() {
    // Both answers are `Ok(0)`, so the only way to tell them apart is what
    // happens next; an EOF that is really a poll would have the reader
    // loop for ever on a terminal that is gone.
    let p = pty();
    raw(&p, 0, 0);
    p.master_closed.store(true, Ordering::Relaxed);
    let mut buf = [0u8; 16];
    assert_eq!(p.slave_read(&mut buf), Ok(0));
    assert!(p.slave_read_ready(), "a closed master stays ready");
}

#[test]
fn canonical_mode_is_untouched_by_min_and_time() {
    // VMIN and VTIME have no meaning with ICANON set, and a line
    // discipline that consulted them anyway would hold back a whole line
    // that is already complete.
    let p = pty();
    set_flags(&p, |t| {
        t.c_cc[VMIN_CC] = 8;
        t.c_cc[VTIME_CC] = 3;
    });
    p.master_write(b"hi\n");
    assert_eq!(slave_reads(&p), vec!["hi\n"]);
}

#[test]
fn a_raw_read_never_waits_on_a_timer_it_was_not_asked_for() {
    // The timer is the only thing that can end a wait short of the count,
    // so arming one where VTIME is zero would make a `min 4 time 0` read
    // come back with two bytes.
    let p = pty();
    raw(&p, 4, 0);
    let mut buf = [0u8; 16];
    p.master_write(b"ab");
    assert_eq!(p.slave_read(&mut buf), Err(FsError::Again));
    assert_eq!(
        p.vtime_deadline_ns.load(Ordering::Relaxed),
        0,
        "no deadline without VTIME"
    );
}

#[test]
fn the_between_bytes_timer_does_not_start_on_an_empty_queue() {
    // With VMIN > 0 the timer measures the gap between bytes. Starting it
    // at the read would let a `min 1 time N` program — the ordinary
    // terminal setting — come back empty on an idle terminal, which every
    // reader takes for end of file.
    let p = pty();
    raw(&p, 2, 5);
    let mut buf = [0u8; 16];
    assert_eq!(p.slave_read(&mut buf), Err(FsError::Again));
    assert_eq!(p.vtime_deadline_ns.load(Ordering::Relaxed), 0);
    p.master_write(b"a");
    assert_eq!(p.slave_read(&mut buf), Err(FsError::Again));
    assert_ne!(
        p.vtime_deadline_ns.load(Ordering::Relaxed),
        0,
        "the first byte starts it"
    );
}

#[test]
fn a_read_that_came_back_leaves_no_timer_running_behind_it() {
    // A stale deadline would end the *next* read early, and that read may
    // be one whose settings forbid coming back empty at all.
    let p = pty();
    raw(&p, 0, 5);
    let mut buf = [0u8; 16];
    assert_eq!(p.slave_read(&mut buf), Err(FsError::Again));
    assert_ne!(p.vtime_deadline_ns.load(Ordering::Relaxed), 0);
    p.master_write(b"a");
    assert_eq!(p.slave_read(&mut buf), Ok(1));
    assert_eq!(p.vtime_deadline_ns.load(Ordering::Relaxed), 0);
}

#[test]
fn icrnl_completes_a_line_but_inlcr_and_igncr_do_not() {
    let p = pty();
    p.master_write(b"ab\r");
    assert_eq!(slave_reads(&p), vec!["ab\n"]);

    let p = pty();
    set_flags(&p, |t| t.c_iflag = I_IGNCR);
    p.master_write(b"ab\r");
    assert!(!p.slave_readable());

    let p = pty();
    set_flags(&p, |t| t.c_iflag = I_INLCR);
    p.master_write(b"ab\n");
    // '\n' became '\r', which is not an end of line.
    assert!(!p.slave_readable());
}

#[test]
fn a_seven_bit_terminal_ends_its_line_with_the_return_key() {
    // On a 7-bit line Enter arrives as 0x8d, and ISTRIP is what makes it
    // a carriage return for ICRNL to end the line with. The copy of the
    // CR/NL block this file used to carry had no ISTRIP in it, so the key
    // did nothing.
    let p = pty();
    set_flags(&p, |t| t.c_iflag |= I_ISTRIP);
    p.master_write(&[b'a', b'b', 0x8d]);
    assert_eq!(slave_reads(&p), vec!["ab\n"]);

    // Without it the byte is just a byte and the line stays open.
    let p = pty();
    p.master_write(&[b'a', b'b', 0x8d]);
    assert!(!p.slave_readable());
}

#[test]
fn iuclc_folds_the_keystrokes_and_iexten_turns_it_off() {
    let p = pty();
    set_flags(&p, |t| {
        assert_ne!(t.c_lflag & L_IEXTEN, 0);
        t.c_iflag |= I_IUCLC;
    });
    p.master_write(b"HOLA\r");
    assert_eq!(slave_reads(&p), vec!["hola\n"]);

    let p = pty();
    set_flags(&p, |t| {
        t.c_iflag |= I_IUCLC;
        t.c_lflag &= !L_IEXTEN;
    });
    p.master_write(b"HOLA\r");
    assert_eq!(slave_reads(&p), vec!["HOLA\n"]);
}

#[test]
fn veol_terminates_a_line_and_a_zero_control_char_is_disabled() {
    let p = pty();
    set_flags(&p, |t| t.c_cc[VEOL] = b';');
    p.master_write(b"uno;");
    assert_eq!(slave_reads(&p), vec!["uno;"]);

    // VEOL back at its default of 0 must not make NUL an end of line.
    let p = pty();
    p.master_write(b"dos\0");
    assert!(!p.slave_readable());
}

// ---- line editing ---------------------------------------------------

#[test]
fn verase_removes_one_character_and_echoes_the_rubout() {
    let p = pty();
    p.master_write(b"abc");
    assert_eq!(master_drain(&p), "abc");
    p.master_write(&[DEL]);
    assert_eq!(master_drain(&p), "\x08 \x08");
    p.master_write(b"\n");
    assert_eq!(slave_reads(&p), vec!["ab\n"]);
}

#[test]
fn verase_on_an_empty_line_erases_nothing_and_echoes_nothing() {
    let p = pty();
    p.master_write(&[DEL, DEL]);
    // No rubout for a character that was never there, or the terminal
    // would eat the prompt.
    assert_eq!(master_drain(&p), "");
    assert!(!p.slave_readable());
}

#[test]
fn with_echo_off_nothing_at_all_reaches_the_terminal() {
    // `stty -echo`, which is what a password prompt does. ECHOE stays set,
    // because it is in the default termios and nothing clears it.
    let p = pty();
    set_flags(&p, |t| t.c_lflag &= !ECHO);
    assert!(p.inner.lock().termios.c_lflag & ECHOE != 0);
    p.master_write(b"secreto");
    assert_eq!(master_drain(&p), "");
    // A correction must be silent too: a rubout here paints over the
    // prompt and tells an onlooker the secret is being edited.
    p.master_write(&[DEL]);
    assert_eq!(master_drain(&p), "");
    p.master_write(&[CTRL_W]);
    assert_eq!(master_drain(&p), "");
    // The program still gets what was typed.
    p.master_write(b"\n");
    assert_eq!(slave_reads(&p), vec!["\n"]);
}

#[test]
fn without_echoe_an_erase_echoes_the_erase_character_itself() {
    // ECHO decides whether to echo; ECHOE only decides how.
    let p = pty();
    set_flags(&p, |t| t.c_lflag &= !ECHOE);
    p.master_write(b"ab");
    let _ = master_drain(&p);
    p.master_write(&[DEL]);
    assert_eq!(master_drain(&p), "\x7f");
}

#[test]
fn vkill_rubs_the_line_out_on_the_stock_terminal() {
    // `tty_std_termios` has ECHOK and ECHOKE both, and ECHOKE wins, so
    // Ctrl-U on a terminal nobody reconfigured walks back over the line it
    // threw away. The default here was missing ECHOKE, so this used to
    // echo a bare newline and leave the killed line on screen.
    let p = pty();
    p.master_write(b"abcd");
    let _ = master_drain(&p);
    p.master_write(&[CTRL_U]);
    assert_eq!(master_drain(&p), "\x08 \x08".repeat(4));
    p.master_write(b"\n");
    assert_eq!(slave_reads(&p), vec!["\n"]);
}

#[test]
fn vkill_echoes_a_newline_when_the_program_asks_for_echok_alone() {
    let p = pty();
    set_flags(&p, |t| t.c_lflag &= !L_ECHOKE);
    p.master_write(b"abcd");
    let _ = master_drain(&p);
    p.master_write(&[CTRL_U]);
    assert_eq!(master_drain(&p), "\r\n");
}

#[test]
fn vkill_shows_nothing_when_the_program_asks_for_neither_flag() {
    let p = pty();
    set_flags(&p, |t| t.c_lflag &= !(L_ECHOK | L_ECHOKE));
    p.master_write(b"abcd");
    let _ = master_drain(&p);
    p.master_write(&[CTRL_U]);
    assert_eq!(master_drain(&p), "");
    // The line is still gone, echo or no echo.
    p.master_write(b"\n");
    assert_eq!(slave_reads(&p), vec!["\n"]);
}

#[test]
fn vkill_paints_nothing_back_over_a_password_prompt() {
    // ECHO off with ECHOK left where it was: rubouts or a newline would
    // both say something about a secret nobody may see the shape of.
    let p = pty();
    set_flags(&p, |t| t.c_lflag &= !ECHO);
    p.master_write(b"hunter2");
    let _ = master_drain(&p);
    p.master_write(&[CTRL_U]);
    assert_eq!(master_drain(&p), "");
}

#[test]
fn echonl_ends_the_line_of_a_prompt_that_turned_echo_off() {
    // getpass(3): ECHO off, ECHONL on. The password stays invisible and
    // the Enter that ends it does not.
    let p = pty();
    set_flags(&p, |t| {
        t.c_lflag &= !ECHO;
        t.c_lflag |= ECHONL;
    });
    p.master_write(b"hunter2\n");
    assert_eq!(master_drain(&p), "\r\n");
    assert_eq!(slave_reads(&p), vec!["hunter2\n"]);
}

#[test]
fn echonl_shows_the_newline_and_nothing_else() {
    let p = pty();
    set_flags(&p, |t| {
        t.c_lflag &= !ECHO;
        t.c_lflag |= ECHONL;
    });
    p.master_write(b"ab");
    assert_eq!(master_drain(&p), "", "the characters stay hidden");
}

#[test]
fn echo_off_without_echonl_leaves_the_newline_invisible_too() {
    let p = pty();
    set_flags(&p, |t| t.c_lflag &= !ECHO);
    p.master_write(b"hunter2\n");
    assert_eq!(master_drain(&p), "");
}

#[test]
fn echonl_is_a_canonical_mode_flag_and_does_nothing_raw() {
    // POSIX: "If ICANON is also set". In raw mode the newline is data
    // like any other byte, and ECHO is what decides whether data is
    // shown.
    let p = pty();
    set_flags(&p, |t| {
        t.c_lflag &= !(ICANON | ECHO);
        t.c_lflag |= ECHONL;
    });
    p.master_write(b"a\nb");
    assert_eq!(master_drain(&p), "");
}

#[test]
fn backspace_over_an_accented_letter_takes_the_whole_letter() {
    // `ñ` travels as 0xc3 0xb1. Taking one byte would leave the 0xc3 in
    // the line, and the shell would then read a byte that is not a
    // character. On a Spanish keyboard this is every `ñ` and every accent.
    let p = pty();
    p.master_write("añ".as_bytes());
    let _ = master_drain(&p);
    p.master_write(&[DEL]);
    assert_eq!(master_drain(&p), "\x08 \x08", "one column, one rubout");
    p.master_write(b"\n");
    assert_eq!(slave_reads(&p), vec!["a\n"]);
}

#[test]
fn backspace_over_a_three_and_a_four_byte_character() {
    for text in ["a€", "a😀"] {
        let p = pty();
        p.master_write(text.as_bytes());
        let _ = master_drain(&p);
        p.master_write(&[DEL]);
        assert_eq!(master_drain(&p), "\x08 \x08", "{}", text);
        p.master_write(b"\n");
        assert_eq!(slave_reads(&p), vec!["a\n"], "{}", text);
    }
}

#[test]
fn a_terminal_that_says_it_is_not_utf8_erases_one_byte() {
    // IUTF8 is what says the line is characters. Without it the terminal
    // is a byte pipe and Backspace takes a byte, which is what a program
    // sending raw bytes through a cooked terminal is asking for.
    let p = pty();
    set_flags(&p, |t| t.c_iflag &= !I_IUTF8);
    p.master_write("añ".as_bytes());
    let _ = master_drain(&p);
    p.master_write(&[DEL]);
    p.master_write(b"\n");
    // The 0xc3 survives, so what is read is not valid UTF-8.
    let mut buf = [0u8; 16];
    let n = p.slave_read(&mut buf).unwrap();
    assert_eq!(&buf[..n], &[b'a', 0xc3, b'\n']);
}

#[test]
fn backspace_on_an_empty_line_still_shows_nothing() {
    let p = pty();
    p.master_write(&[DEL]);
    assert_eq!(master_drain(&p), "");
}

#[test]
fn word_erase_counts_columns_and_not_bytes() {
    // `añb` is four bytes and three columns. One rubout per byte would
    // walk the cursor one place too far and paint over what is left of the
    // prompt.
    let p = pty();
    p.master_write("hola añb".as_bytes());
    let _ = master_drain(&p);
    p.master_write(&[CTRL_W]);
    assert_eq!(master_drain(&p), "\x08 \x08".repeat(3));
    p.master_write(b"\n");
    assert_eq!(slave_reads(&p), vec!["hola \n"]);
}

#[test]
fn the_kill_rubout_counts_columns_and_not_bytes() {
    let p = pty();
    set_flags(&p, |t| t.c_lflag |= L_ECHOKE);
    p.master_write("añ€".as_bytes());
    let _ = master_drain(&p);
    p.master_write(&[CTRL_U]);
    assert_eq!(master_drain(&p), "\x08 \x08".repeat(3));
}

#[test]
fn a_multibyte_character_arrives_whole_however_it_was_written() {
    // A terminal emulator may hand over the two bytes of `ñ` in separate
    // writes; the line discipline may not treat the halves as characters
    // of their own.
    let p = pty();
    for b in "ñ".as_bytes() {
        p.master_write(&[*b]);
    }
    p.master_write(b"\n");
    assert_eq!(slave_reads(&p), vec!["ñ\n"]);
}

#[test]
fn vwerase_drops_trailing_blanks_then_one_word() {
    let p = pty();
    p.master_write(b"foo bar  ");
    let _ = master_drain(&p);
    p.master_write(&[CTRL_W]);
    // Two blanks plus the three letters of "bar".
    assert_eq!(master_drain(&p), "\x08 \x08".repeat(5));
    p.master_write(b"\n");
    assert_eq!(slave_reads(&p), vec!["foo \n"]);
}

#[test]
fn vreprint_redraws_the_pending_line_without_changing_it() {
    let p = pty();
    p.master_write(b"intacta");
    let _ = master_drain(&p);
    p.master_write(&[CTRL_R]);
    // ECHOCTL is in the cooked default, so the "^R" marker is drawn first.
    assert_eq!(master_drain(&p), "^R\r\nintacta");
    p.master_write(b"\n");
    assert_eq!(slave_reads(&p), vec!["intacta\n"]);

    // Without ECHOCTL only the fresh line and the pending text.
    let p = pty();
    set_flags(&p, |t| t.c_lflag &= !ECHOCTL);
    p.master_write(b"intacta");
    let _ = master_drain(&p);
    p.master_write(&[CTRL_R]);
    assert_eq!(master_drain(&p), "\r\nintacta");
}

#[test]
fn vlnext_quotes_the_next_byte_even_an_interrupt() {
    let p = pty();
    p.master_write(&[CTRL_V]);
    p.master_write(&[CTRL_C]);
    p.master_write(b"\n");
    // The Ctrl-C is data, not a signal, and it is echoed as ^C rather than
    // acting as one.
    assert_eq!(slave_reads(&p), vec!["\x03\n"]);

    // The latch is one-shot: the SECOND Ctrl-C is a signal again, so it
    // flushes the line the first one was quoted into.
    let p = pty();
    p.master_write(&[CTRL_V, CTRL_C]);
    assert_eq!(p.inner.lock().canon.len(), 1);
    let _ = master_drain(&p);
    p.master_write(&[CTRL_C]);
    assert!(p.inner.lock().canon.is_empty());
    assert_eq!(master_drain(&p), "^C\r\n");
}

#[test]
fn vlnext_survives_a_write_boundary() {
    // Ctrl-V and the byte it quotes routinely arrive in separate writes
    // from a terminal, which is why the latch lives in `PtyInner`.
    let p = pty();
    p.master_write(&[CTRL_V]);
    assert!(p.inner.lock().lnext);
    p.master_write(&[CTRL_C]);
    p.master_write(b"\n");
    assert_eq!(slave_reads(&p), vec!["\x03\n"]);
}

#[test]
fn the_extended_editing_bytes_need_iexten() {
    let p = pty();
    set_flags(&p, |t| t.c_lflag &= !IEXTEN);
    p.master_write(b"ab cd");
    p.master_write(&[CTRL_W]);
    p.master_write(b"\n");
    // Ctrl-W is ordinary input without IEXTEN.
    assert_eq!(slave_reads(&p), vec!["ab cd\x17\n"]);
}

// ---- end of file ----------------------------------------------------

#[test]
fn veof_delivers_a_partial_line_and_only_ends_the_file_on_an_empty_one() {
    let p = pty();
    p.master_write(b"abc");
    p.master_write(&[CTRL_D]);
    // The partial line arrives with no newline...
    let mut buf = [0u8; 64];
    assert_eq!(p.slave_read(&mut buf).unwrap(), 3);
    assert_eq!(&buf[..3], b"abc");
    // ...and this is NOT end of file: the program must keep reading, so
    // the next read blocks rather than returning 0.
    assert!(!p.inner.lock().eof_pending);
    assert!(p.slave_read(&mut buf).is_err());

    // Ctrl-D at the start of a line IS end of file, exactly once.
    p.master_write(&[CTRL_D]);
    assert!(p.inner.lock().eof_pending);
    assert_eq!(p.slave_read(&mut buf).unwrap(), 0);
    assert!(p.slave_read(&mut buf).is_err());
}

#[test]
fn a_line_cut_short_by_veof_does_not_run_into_the_next_one() {
    let p = pty();
    // What `printf 'abc'; ^D; printf 'def\n'` puts down the line. The
    // first line has no terminator of its own, so before the EOF marks
    // one `read` handed back `abcdef\n` and the program saw one line.
    p.master_write(b"abc");
    p.master_write(&[CTRL_D]);
    p.master_write(b"def\n");
    assert_eq!(slave_reads(&p), vec!["abc", "def\n"]);
}

#[test]
fn two_lines_cut_short_by_veof_each_come_back_on_their_own() {
    let p = pty();
    for line in [&b"one"[..], &b"two"[..], &b"three"[..]] {
        p.master_write(line);
        p.master_write(&[CTRL_D]);
    }
    assert_eq!(slave_reads(&p), vec!["one", "two", "three"]);
}

#[test]
fn a_read_that_fills_its_buffer_exactly_at_the_boundary_does_not_come_back_empty() {
    let p = pty();
    p.master_write(b"abc");
    p.master_write(&[CTRL_D]);
    p.master_write(b"de\n");
    // A three-byte buffer takes the whole first line and stops at the
    // boundary without having looked at it, so the next read must not
    // spend its turn on the leftover mark.
    let mut buf = [0u8; 3];
    assert_eq!(p.slave_read(&mut buf).unwrap(), 3);
    assert_eq!(&buf[..], b"abc");
    assert_eq!(p.slave_read(&mut buf).unwrap(), 3);
    assert_eq!(&buf[..], b"de\n");
}

#[test]
fn a_flush_takes_the_boundaries_with_it() {
    let p = pty();
    p.master_write(b"abc");
    p.master_write(&[CTRL_D]);
    assert_eq!(p.ioctl(TCFLSH as u32, 0, false), Ok(0));
    assert!(p.inner.lock().eof_marks.is_empty());
    // And the position the flush skipped past may not be mistaken for a
    // boundary by whatever is typed next.
    p.master_write(b"xyz\n");
    assert_eq!(slave_reads(&p), vec!["xyz\n"]);
}

#[test]
fn an_interrupt_clears_a_pending_eof() {
    let p = pty();
    p.master_write(&[CTRL_D]);
    assert!(p.inner.lock().eof_pending);
    p.master_write(&[CTRL_C]);
    // Otherwise the next read returns 0 and the shell exits on a Ctrl-C.
    assert!(!p.inner.lock().eof_pending);
}

// ---- signals --------------------------------------------------------

#[test]
fn an_interrupt_flushes_the_pending_input_and_echoes_its_label() {
    let p = pty();
    p.master_write(b"a medio escribir");
    let _ = master_drain(&p);
    p.master_write(&[CTRL_C]);
    assert!(!p.slave_readable());
    assert_eq!(master_drain(&p), "^C\r\n");
}

#[test]
fn noflsh_keeps_the_pending_input_across_an_interrupt() {
    let p = pty();
    set_flags(&p, |t| t.c_lflag |= NOFLSH);
    p.master_write(b"abc");
    p.master_write(&[CTRL_C]);
    p.master_write(b"\n");
    assert_eq!(slave_reads(&p), vec!["abc\n"]);
}

#[test]
fn without_isig_an_interrupt_byte_is_ordinary_input() {
    let p = pty();
    set_flags(&p, |t| t.c_lflag &= !ISIG);
    p.master_write(&[b'a', CTRL_C, b'\n']);
    assert_eq!(slave_reads(&p), vec!["a\x03\n"]);
}

// ---- flow control ---------------------------------------------------

#[test]
fn ctrl_s_holds_program_output_back_from_the_terminal() {
    let p = pty();
    p.slave_write(b"antes\n");
    p.master_write(&[CTRL_S]);
    // The program's output is queued but must not reach the terminal.
    assert_eq!(master_drain(&p), "");
    assert!(!p.master_readable());
    p.master_write(&[CTRL_Q]);
    assert_eq!(master_drain(&p), "antes\r\n");
    // Neither control byte may reach the program.
    assert!(!p.slave_readable());
}

#[test]
fn ixany_lets_any_byte_resume_and_still_delivers_it() {
    let p = pty();
    set_flags(&p, |t| t.c_iflag |= IXANY);
    p.slave_write(b"x");
    p.master_write(&[CTRL_S]);
    assert_eq!(master_drain(&p), "");
    p.master_write(b"z\n");
    // Output flows again, and 'z' was input, not just a resume trigger.
    assert!(master_drain(&p).starts_with('x'));
    assert_eq!(slave_reads(&p), vec!["z\n"]);
}

#[test]
fn without_ixany_an_ordinary_byte_does_not_resume_output() {
    let p = pty();
    p.slave_write(b"x");
    p.master_write(&[CTRL_S]);
    p.master_write(b"z\n");
    assert_eq!(master_drain(&p), "");
    assert!(p.inner.lock().stopped);
}

#[test]
fn an_interrupt_lifts_an_output_freeze() {
    let p = pty();
    p.slave_write(b"x");
    p.master_write(&[CTRL_S]);
    assert!(p.inner.lock().stopped);
    // Otherwise the signalled program stays blocked behind the Ctrl-S.
    p.master_write(&[CTRL_C]);
    assert!(!p.inner.lock().stopped);
    assert_eq!(master_drain(&p), "x^C\r\n");
}

#[test]
fn a_second_ctrl_c_escalates_to_sigkill_and_echoes_killed() {
    let p = pty();
    p.fg_pgrp.store(4242, Ordering::Relaxed);
    p.master_write(&[CTRL_C]);
    assert_eq!(
        p.ctrl_c_armed_pgid.load(Ordering::Relaxed),
        4242,
        "first Ctrl-C arms the pgrp"
    );
    assert_eq!(master_drain(&p), "^C\r\n");
    p.master_write(&[CTRL_C]);
    assert_eq!(
        p.ctrl_c_armed_pgid.load(Ordering::Relaxed),
        0,
        "second Ctrl-C clears the arm after force-kill"
    );
    assert_eq!(master_drain(&p), "^C (killed)\r\n");
}

#[test]
fn changing_fg_pgrp_clears_the_ctrl_c_arm() {
    let p = pty();
    p.fg_pgrp.store(100, Ordering::Relaxed);
    p.master_write(&[CTRL_C]);
    assert_eq!(p.ctrl_c_armed_pgid.load(Ordering::Relaxed), 100);
    let mut pgid: i32 = 200;
    assert!(p
        .ioctl(TIOCSPGRP as u32, &mut pgid as *mut i32 as usize, true)
        .is_ok());
    assert_eq!(p.fg_pgrp.load(Ordering::Relaxed), 200);
    assert_eq!(
        p.ctrl_c_armed_pgid.load(Ordering::Relaxed),
        0,
        "a new foreground job must not inherit a force-kill arm"
    );
}

#[test]
fn vdiscard_is_swallowed_under_iexten() {
    let p = pty();
    p.master_write(&[b'a', CTRL_O, b'\n']);
    assert_eq!(slave_reads(&p), vec!["a\n"]);
    let p = pty();
    set_flags(&p, |t| t.c_lflag &= !IEXTEN);
    p.master_write(&[b'a', CTRL_O, b'\n']);
    assert_eq!(slave_reads(&p), vec!["a\x0f\n"]);
}

// ---- output post-processing ----------------------------------------

#[test]
fn slave_write_expands_newlines_only_under_opost_and_onlcr() {
    let p = pty();
    p.slave_write(b"uno\ndos\n");
    assert_eq!(master_drain(&p), "uno\r\ndos\r\n");

    let p = pty();
    set_flags(&p, |t| t.c_oflag = 0);
    p.slave_write(b"uno\ndos\n");
    assert_eq!(master_drain(&p), "uno\ndos\n");

    // An empty write is a no-op, not a wake.
    let p = pty();
    assert_eq!(p.slave_write(b""), 0);
    assert!(!p.master_readable());
}

// ---- hangup ---------------------------------------------------------

#[test]
fn a_hung_up_end_says_so_in_poll_and_a_write_to_it_is_eio() {
    // Linux: the master of a pair whose slave closed polls `POLLHUP`
    // (`TTY_OTHER_CLOSED`), and a slave whose master closed is a hung-up
    // terminal: `POLLHUP|POLLERR` to `poll`, `EIO` to `write`.
    let p = Arc::new(pty());
    let (master, slave) = ends(p.clone());
    assert!(
        !master.poll().unwrap().hangup,
        "a fresh pair is not hung up"
    );
    assert!(!slave.poll().unwrap().hangup);
    assert_eq!(slave.write_at(0, b"x"), Ok(1));

    p.slave_ever_open.store(true, Ordering::Relaxed);
    p.slave_open.store(0, Ordering::Relaxed);
    assert!(
        master.poll().unwrap().hangup,
        "the master missed the hangup"
    );

    p.master_closed.store(true, Ordering::Relaxed);
    let st = slave.poll().unwrap();
    assert!(
        st.hangup && st.error,
        "the slave missed the hangup: {:?}",
        st
    );
    assert_eq!(
        slave.write_at(0, b"x"),
        Err(FsError::DeviceError),
        "a write to a hung-up terminal was taken"
    );
}

#[test]
fn an_empty_queue_is_eagain_until_the_far_end_hangs_up() {
    let p = pty();
    let mut buf = [0u8; 8];
    // Both ends open, nothing queued: try again, not end of file.
    assert!(p.master_read(&mut buf).is_err());
    assert!(p.slave_read(&mut buf).is_err());

    // Slave closes: the master now reads EIO, as `n_tty_read` answers
    // once the other side is closed.
    p.slave_open.store(0, Ordering::Relaxed);
    assert_eq!(p.master_read(&mut buf), Err(FsError::DeviceError));
    assert!(p.master_readable());

    // Master closes: the slave reads EOF.
    let p = pty();
    p.master_closed.store(true, Ordering::Relaxed);
    assert_eq!(p.slave_read(&mut buf).unwrap(), 0);
}

#[test]
fn output_already_queued_survives_the_slave_hanging_up() {
    let p = pty();
    p.slave_write(b"ultimas palabras\n");
    p.slave_open.store(0, Ordering::Relaxed);
    // The terminal must still get what the program printed before exiting,
    // and only then see EOF.
    let mut buf = [0u8; 128];
    let n = p.master_read(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"ultimas palabras\r\n");
    assert_eq!(p.master_read(&mut buf), Err(FsError::DeviceError));
}

// ---- flow control: both queues are bounded --------------------------
//
// A terminal is the one file where the reader is a person, so the writer
// can outrun it by any factor and for any length of time. Linux answers
// that with a bound at each end -- `N_TTY_HELD` on the way in,
// `TTYB_DEFAULT_MEM_LIMIT` on the way out -- and a short write to say so.
// Without one, `yes > /dev/pts/N` with nobody reading the master is an
// unprivileged program asking the kernel for every page it has.

#[test]
fn a_raw_write_longer_than_the_input_queue_waits_in_the_flip_buffer() {
    // Linux takes a master write into the tty's flip buffer, and the line
    // discipline takes from there what its 4096 bytes hold (gVisor
    // `PtyTest.NoncanonBigWrite`). Only a full flip buffer is a short write.
    let p = pty();
    raw(&p, 1, 0);
    let big = vec![b'x'; N_TTY_HELD + 512];
    assert_eq!(p.master_write(&big), N_TTY_HELD + 512);
    assert_eq!(p.inner.lock().input.len(), N_TTY_HELD);
    assert_eq!(p.inner.lock().pending.len(), 512);
    // Bounded all the same: the loop of a caller is no way to keep
    // allocating.
    assert_eq!(
        p.master_write(&vec![b'x'; PTY_FLIP_CAP]),
        PTY_FLIP_CAP - 512
    );
    assert_eq!(p.master_write(b"x"), 0);
    assert_eq!(p.inner.lock().input.len(), N_TTY_HELD);
}

#[test]
fn what_did_not_fit_goes_in_once_the_program_has_read() {
    let p = pty();
    raw(&p, 1, 0);
    assert_eq!(
        p.master_write(&vec![b'x'; N_TTY_HELD + 500]),
        N_TTY_HELD + 500
    );
    let mut buf = [0u8; 100];
    assert_eq!(p.slave_read(&mut buf), Ok(100));
    // Exactly the room that was freed, and in the order written.
    let inner = p.inner.lock();
    assert_eq!(inner.input.len(), N_TTY_HELD);
    assert_eq!(inner.pending.len(), 400);
}

#[test]
fn the_committed_input_and_the_line_being_edited_share_one_budget() {
    // Two queues in this file, one buffer in Linux: `canon_head` and
    // `read_tail` are indices into the same `read_buf`. Budgeting them
    // separately would double the bound, and `TIOCOUTQ` at this end
    // already reports the two added together.
    let p = pty();
    p.master_write(b"hecho\n"); // 6 bytes committed to `input`
    assert_eq!(p.inner.lock().input.len(), 6);
    let rest = N_TTY_HELD - 6;
    assert_eq!(p.master_write(&vec![b'x'; rest + 100]), rest + 100);
    let inner = p.inner.lock();
    assert_eq!(inner.input.len() + inner.canon.len(), N_TTY_HELD);
    assert_eq!(inner.pending.len(), 100);
}

#[test]
fn a_line_that_fills_the_queue_can_still_be_erased() {
    // The case the bound may not refuse. A canonical line long enough to
    // fill the queue on its own, with nothing committed behind it: if the
    // write is turned away here it turns away VERASE too, and the terminal
    // is wedged at the one moment the user needs to shorten the line, with
    // no way out but closing it.
    let p = pty();
    set_flags(&p, |t| t.c_lflag &= !ECHO);
    assert_eq!(p.master_write(&vec![b'x'; N_TTY_HELD]), N_TTY_HELD);
    assert_eq!(p.inner.lock().canon.len(), N_TTY_HELD);
    assert_eq!(p.master_write(&[DEL]), 1);
    assert_eq!(p.inner.lock().canon.len(), N_TTY_HELD - 1);
    // One column free, and the line takes one more character.
    p.master_write(b"z");
    assert_eq!(p.inner.lock().canon.len(), N_TTY_HELD);
    p.master_write(&[CTRL_U]);
    assert!(p.inner.lock().canon.is_empty());
}

#[test]
fn a_line_that_fills_the_queue_stops_growing_and_still_commits() {
    // The other half of the same rule: the bytes are taken so the editing
    // characters keep working, the line stops growing, and its newline
    // still ends it. Linux `n_tty_receive_buf_common` computes `overflow
    // = ldata->icanon && ldata->canon_head == tail` and, with the buffer
    // full, does `ldata->read_head--` before letting one more byte in:
    // each byte past the bound takes the place of the line's last one,
    // so the newline lands and a 4095-byte line plus `\n` is handed over.
    // This used to drop the newline, so pasting a 4 KiB line into any
    // cooked reader (`cat`, `read`, a prompt) hung until a VERASE.
    let p = pty();
    set_flags(&p, |t| t.c_lflag &= !ECHO);
    p.master_write(&vec![b'x'; N_TTY_BUF_SIZE]);
    assert_eq!(p.master_write(b"yyy"), 3); // taken
    assert_eq!(p.inner.lock().canon.len(), N_TTY_BUF_SIZE); // not grown
    assert_eq!(
        p.inner.lock().canon.back(),
        Some(&b'y'),
        "the last byte gives way"
    );
    assert_eq!(p.master_write(b"\n"), 1);
    let inner = p.inner.lock();
    assert!(inner.canon.is_empty());
    assert_eq!(inner.input.len(), N_TTY_BUF_SIZE);
    assert_eq!(inner.input.back(), Some(&b'\n'));
    assert!(inner
        .input
        .iter()
        .take(N_TTY_BUF_SIZE - 1)
        .all(|&b| b == b'x'));
    drop(inner);
    assert!(p.slave_readable());
}

#[test]
fn a_line_that_fills_the_queue_still_answers_ctrl_c() {
    let p = pty();
    set_flags(&p, |t| t.c_lflag &= !ECHO);
    p.master_write(&vec![b'x'; N_TTY_HELD]);
    p.master_write(&[CTRL_C]);
    assert!(p.inner.lock().canon.is_empty());
}

#[test]
fn program_output_stops_at_the_cap_and_says_how_much_it_took() {
    let p = pty();
    set_flags(&p, |t| t.c_oflag = 0); // no ONLCR: one byte is one byte
    let big = vec![b'x'; TTY_OUTPUT_CAP + 1024];
    assert_eq!(p.slave_write(&big), TTY_OUTPUT_CAP);
    assert_eq!(p.inner.lock().output.len(), TTY_OUTPUT_CAP);
    assert_eq!(p.slave_write(b"x"), 0);
    assert_eq!(p.inner.lock().output.len(), TTY_OUTPUT_CAP);
}

#[test]
fn the_cap_never_splits_a_crlf_pair() {
    // Under ONLCR a newline leaves as two bytes. Letting the `\r` in and
    // stopping before the `\n` would leave the reader a carriage return
    // that is not the line ending it is waiting for -- and the writer,
    // told one byte went in, would send the `\n` again.
    let p = pty();
    p.slave_write(&vec![b'x'; TTY_OUTPUT_CAP - 1]);
    assert_eq!(p.inner.lock().output.len(), TTY_OUTPUT_CAP - 1);
    assert_eq!(p.slave_write(b"\n"), 0);
    assert_eq!(p.inner.lock().output.len(), TTY_OUTPUT_CAP - 1);
    // One more byte of room and the pair goes in whole.
    let mut buf = [0u8; 1];
    assert_eq!(p.master_read(&mut buf), Ok(1));
    assert_eq!(p.slave_write(b"\n"), 1);
    assert_eq!(p.inner.lock().output.len(), TTY_OUTPUT_CAP);
}

#[test]
fn output_room_comes_back_when_the_terminal_reads() {
    let p = pty();
    set_flags(&p, |t| t.c_oflag = 0);
    p.slave_write(&vec![b'x'; TTY_OUTPUT_CAP]);
    let mut buf = [0u8; 300];
    assert_eq!(p.master_read(&mut buf), Ok(300));
    assert_eq!(p.slave_write(&vec![b'y'; 1000]), 300);
}

#[test]
fn an_echo_cannot_push_the_output_queue_past_its_cap() {
    // The echo of a keystroke goes into the same queue the program writes
    // to, so it is bounded by the same number or it is not bounded at all.
    let p = pty();
    set_flags(&p, |t| t.c_oflag = 0);
    p.slave_write(&vec![b'x'; TTY_OUTPUT_CAP]);
    p.master_write(b"abc\n");
    assert_eq!(p.inner.lock().output.len(), TTY_OUTPUT_CAP);
    // The input itself still went in: the two directions are two budgets.
    assert_eq!(p.inner.lock().input.len(), 4);
}

#[test]
fn a_master_sending_nothing_but_ctrl_c_cannot_grow_the_output_queue() {
    // The bound on the input queue does not cover this on its own. A
    // signal character is *consumed* -- it is never stored -- so no number
    // of them fills the input queue, and each one asks for a `^C` on
    // screen. Every append toward the master has to go through the cap,
    // not just the ones carrying program output.
    let p = pty();
    set_flags(&p, |t| t.c_oflag = 0);
    for _ in 0..(TTY_OUTPUT_CAP / 2) {
        p.master_write(&[CTRL_C]);
    }
    assert!(p.inner.lock().input.is_empty());
    assert!(p.inner.lock().output.len() <= TTY_OUTPUT_CAP);
}

#[test]
fn a_full_queue_is_eagain_and_never_a_zero_byte_write() {
    // `write(2)` returning 0 tells a program it made no progress on a
    // request that asked for some, and the loop it sits in calls straight
    // back with the same buffer. That is a spin, not a wait.
    let p = Arc::new(pty());
    set_flags(&p, |t| {
        t.c_lflag &= !ICANON;
        t.c_oflag = 0;
    });
    let (master, slave) = ends(p.clone());
    assert_eq!(
        slave.write_at(0, &vec![b'x'; TTY_OUTPUT_CAP]),
        Ok(TTY_OUTPUT_CAP)
    );
    assert_eq!(slave.write_at(0, b"x"), Err(FsError::Again));
    let all = N_TTY_HELD + PTY_FLIP_CAP;
    assert_eq!(master.write_at(0, &vec![b'y'; all]), Ok(all));
    assert_eq!(master.write_at(0, b"y"), Err(FsError::Again));
    // An empty write is still a no-op and not an error.
    assert_eq!(slave.write_at(0, b""), Ok(0));
    assert_eq!(master.write_at(0, b""), Ok(0));
}

#[test]
fn poll_stops_promising_writable_once_the_queue_is_full() {
    let p = Arc::new(pty());
    set_flags(&p, |t| {
        t.c_lflag &= !(ICANON | ECHO);
        t.c_oflag = 0;
    });
    let (master, slave) = ends(p.clone());
    assert!(slave.poll().unwrap().write);
    assert!(master.poll().unwrap().write);

    // One end at a time: the two queues are two budgets, so filling the
    // one the program writes to may not report the terminal's end full.
    p.slave_write(&vec![b'x'; TTY_OUTPUT_CAP]);
    assert!(!slave.poll().unwrap().write);
    assert!(master.poll().unwrap().write);

    p.master_write(&vec![b'y'; N_TTY_HELD]);
    assert!(
        master.poll().unwrap().write,
        "the flip buffer still has room"
    );
    p.master_write(&vec![b'y'; PTY_FLIP_CAP]);
    assert!(!master.poll().unwrap().write);

    let mut buf = [0u8; 8];
    let _ = p.master_read(&mut buf);
    let _ = p.slave_read(&mut buf);
    assert!(slave.poll().unwrap().write);
    assert!(master.poll().unwrap().write);
}

#[test]
fn writable_measures_the_same_queue_the_write_does() {
    // The line discipline full, what is written waits; the flip buffer
    // full, nothing more is taken and poll says so.
    let p = Arc::new(pty());
    set_flags(&p, |t| t.c_lflag &= !ECHO);
    let (master, _slave) = ends(p.clone());
    p.master_write(b"hecho\n");
    p.master_write(&vec![b'x'; N_TTY_HELD - 6]);
    {
        let inner = p.inner.lock();
        assert_eq!(inner.input.len(), 6);
        assert_eq!(inner.canon.len(), N_TTY_HELD - 6);
    }
    assert!(master.poll().unwrap().write);
    assert_eq!(p.master_write(b"z"), 1);
    assert_eq!(p.inner.lock().pending.len(), 1);
    p.master_write(&vec![b'z'; PTY_FLIP_CAP]);
    assert!(!master.poll().unwrap().write);

    // The program takes the committed line and the room comes back.
    let mut buf = [0u8; 16];
    assert_eq!(p.slave_read(&mut buf), Ok(6));
    assert!(master.poll().unwrap().write);
}

#[test]
fn the_two_bounds_are_the_numbers_linux_uses() {
    // Not arbitrary, and not ours to round off: a program that has been
    // sized against a Linux terminal -- a shell reading a line, a pager
    // filling a screen -- is sized against these.
    assert_eq!(N_TTY_BUF_SIZE, 4096); // N_TTY_HELD, drivers/tty/n_tty.c
    assert_eq!(TTY_OUTPUT_CAP, 640 * 1024); // TTYB_DEFAULT_MEM_LIMIT
}

#[test]
fn a_line_being_edited_keeps_taking_bytes_with_the_queue_full() {
    // The line fills the queue on its own: the discipline still takes
    // bytes (a Backspace has to reach it), so nothing waits behind it.
    let p = Arc::new(pty());
    set_flags(&p, |t| t.c_lflag &= !ECHO);
    let (master, _slave) = ends(p.clone());
    p.master_write(&vec![b'x'; N_TTY_HELD]);
    assert!(master.poll().unwrap().write);
    p.master_write(b"\n");
    assert_eq!(p.inner.lock().pending.len(), 0);
    // Committed and full: the next byte waits for the reader.
    p.master_write(b"y");
    assert_eq!(p.inner.lock().pending.len(), 1);
}

// ---- what nothing else measured --------------------------------------

/// The `termios` bits and `c_cc` indices, as `asm-generic/termbits.h`
/// writes them.
///
/// Every test here sets a flag by its name and reads the behaviour back,
/// so a bit written at the wrong place behaves the same in all of them
/// and means something else entirely to `stty`, which sends the numbers
/// from its own copy of that header. `ECHOE` at `ECHOK`'s bit turns
/// "rub the character out" into "move to the next line"; `VEOL2` one
/// past its place reads a byte of `c_cc` that holds nothing.
#[test]
fn the_termios_bits_and_control_indices_are_the_ones_linux_writes() {
    // c_iflag
    assert_eq!(IXON, 0o002000);
    assert_eq!(IXANY, 0o004000);
    // c_lflag
    assert_eq!(ISIG, 0o000001);
    assert_eq!(ICANON, 0o000002);
    assert_eq!(ECHO, 0o000010);
    assert_eq!(ECHOE, 0o000020);
    assert_eq!(ECHONL, 0o000100);
    assert_eq!(NOFLSH, 0o000200);
    assert_eq!(ECHOCTL, 0o001000);
    assert_eq!(IEXTEN, 0o100000);
    // c_cc, in the order the array is laid out.
    assert_eq!(
        [
            VINTR, VQUIT, VERASE, VKILL, VEOF, VSTART, VSTOP, VSUSP, VEOL, VREPRINT, VDISCARD,
            VWERASE, VLNEXT, VEOL2
        ],
        [0, 1, 2, 3, 4, 8, 9, 10, 11, 12, 13, 14, 15, 16]
    );
    // And the default terminal really does carry the characters at those
    // places, so the indices above are read against something.
    let t = Termios::default_tty();
    assert_eq!(t.c_cc[VINTR], CTRL_C);
    assert_eq!(t.c_cc[VQUIT], 0o34);
    assert_eq!(t.c_cc[VERASE], 0o177);
    assert_eq!(t.c_cc[VKILL], CTRL_U);
    assert_eq!(t.c_cc[VEOF], CTRL_D);
    assert_eq!(t.c_cc[VSTART], CTRL_Q);
    assert_eq!(t.c_cc[VSTOP], CTRL_S);
    assert_eq!(t.c_cc[VWERASE], CTRL_W);
    assert_eq!(t.c_cc[VLNEXT], CTRL_V);
    assert_eq!(t.c_cc[VREPRINT], CTRL_R);
    assert_eq!(t.c_cc[VDISCARD], CTRL_O);
}

/// How often a parked terminal read looks up to see whether its thread
/// was killed.
///
/// It is the gap between a `kill` and the terminal read giving up, so it
/// is a figure a person feels: a tenth of a second is under what anybody
/// notices, and every test of the interrupt path arms the switch and
/// polls by hand, which never reaches the tick at all.
#[test]
fn a_parked_read_looks_for_a_kill_ten_times_a_second() {
    assert_eq!(PTY_INTERRUPT_CHECK_TICK_MS, 100);
}

/// `VTIME` is counted in deciseconds, as `termios(3)` says.
///
/// Nothing measured the unit: the tests of the timer arm it and then
/// make it expire by hand, which works whatever a decisecond is worth.
/// A tenth of that turns `min 0 time 10` -- a second of patience -- into
/// a tenth of one, and the program reads an empty buffer as end of file.
#[test]
fn a_vtime_is_counted_in_deciseconds() {
    let p = pty();
    set_flags(&p, |t| {
        t.c_lflag &= !ICANON;
        t.c_cc[VMIN_CC] = 0;
        t.c_cc[VTIME_CC] = 3;
    });
    let before = kernel_hal::timer::timer_now().as_nanos() as u64;
    let termios = p.inner.lock().termios;
    p.arm_vtime(&termios, 0);
    let after = kernel_hal::timer::timer_now().as_nanos() as u64;
    let deadline = p.vtime_deadline_ns.load(Ordering::Acquire);
    assert!(
        deadline >= before + 300_000_000 && deadline <= after + 300_000_000,
        "three deciseconds is 300 ms: {} is not in {}..{}",
        deadline,
        before + 300_000_000,
        after + 300_000_000
    );
}

/// A control character set to zero is DISABLED, not "the NUL byte".
///
/// `stty intr undef` writes a zero into `c_cc`, and every one of these
/// comparisons has to let a zero through -- a terminal where NUL is
/// Ctrl-S holds its own output the first time a program writes a binary
/// zero into it. The tests of flow control all set the characters to
/// their defaults, so the guard is never reached.
#[test]
fn a_control_character_set_to_zero_is_disabled() {
    let p = pty();
    set_flags(&p, |t| {
        t.c_iflag |= IXON;
        t.c_cc[VSTOP] = 0;
        t.c_cc[VSTART] = 0;
        t.c_cc[VDISCARD] = 0;
        t.c_lflag &= !ICANON;
    });
    p.master_write(&[0]);
    assert!(
        !p.inner.lock().stopped,
        "a NUL held the output of a terminal whose stop character is off"
    );
    assert_eq!(
        slave_reads(&p),
        vec![String::from("\0")],
        "the NUL was eaten as a control character"
    );
}

/// A master whose slave was never opened is not hung up.
///
/// `ptmx` is opened before the child is forked, so between the two there
/// is a window in which no slave has ever existed -- and a hang-up there
/// is the terminal emulator reading `EIO` from a pty whose shell has not
/// started yet. What makes a master hung up is a slave that WAS opened
/// and is gone; the count alone cannot tell the two apart.
#[test]
fn a_master_whose_slave_was_never_opened_is_not_hung_up() {
    let p = pty();
    // The fixture starts with the pair already open; this is the window
    // between `open(ptmx)` and the fork, where it is not.
    p.slave_open.store(0, Ordering::Relaxed);
    p.slave_ever_open.store(false, Ordering::Relaxed);
    assert!(!p.slave_hung_up(), "no slave has ever been opened");
    assert_eq!(master_take(&p), Err(FsError::Again), "not EIO yet");
    assert!(!p.master_readable());
    // Opened and closed again: now it is.
    p.slave_ever_open.store(true, Ordering::Relaxed);
    assert!(p.slave_hung_up());
    assert_eq!(master_take(&p), Err(FsError::DeviceError));
    assert!(p.master_readable());
}

/// A pending end-of-file makes the slave readable, and stays until the
/// read that takes it.
///
/// `poll(2)` has to report a terminal readable when a Ctrl-D is waiting,
/// or the shell parks in `poll` with its end of file in hand -- which is
/// what a terminal that never answers `exit` looks like. And the read
/// that commits a line in front of a pending Ctrl-D must not leave the
/// terminal unreadable either.
#[test]
fn a_pending_end_of_file_makes_the_slave_readable() {
    let p = pty();
    p.master_write(&[CTRL_D]);
    assert!(p.inner.lock().eof_pending);
    assert!(
        p.slave_readable(),
        "a Ctrl-D waiting is something for poll to report"
    );
    assert_eq!(p.slave_read(&mut [0u8; 8]), Ok(0));
    assert!(!p.slave_readable(), "and it is gone once it is taken");

    // A line, then a Ctrl-D: the read of the line leaves the end of file
    // behind it, so the terminal is still readable.
    let q = pty();
    q.master_write(b"hi\n");
    q.master_write(&[CTRL_D]);
    let mut buf = [0u8; 8];
    assert_eq!(q.slave_read(&mut buf), Ok(3));
    assert!(
        q.slave_readable(),
        "the end of file behind the line was lost"
    );
    assert!(
        q.slave_bus.lock().events().contains(Event::READABLE),
        "and the bus still says so, so a parked poll wakes"
    );
    assert_eq!(q.slave_read(&mut buf), Ok(0));
}

/// A read of nothing takes nothing, packet status included.
///
/// `read(fd, buf, 0)` is a legal call, and a status byte dropped into a
/// buffer of no bytes is a status the master never sees: packet mode
/// exists so a master can tell a flush from data, and a lost
/// `TIOCPKT_FLUSHREAD` leaves `script` writing bytes the terminal threw
/// away.
#[test]
fn a_read_of_nothing_does_not_take_the_packet_status() {
    let p = pty();
    set_flags(&p, |t| t.c_iflag |= IXON);
    set_pkt(&p, 1).unwrap();
    p.slave_write(b"x");
    p.master_write(&[CTRL_S]);
    assert_eq!(p.inner.lock().pktstatus, TIOCPKT_STOP);
    // Nothing is taken, and with the output held there is nothing else
    // to answer with either, so it is the ordinary "not yet".
    assert_eq!(p.master_read(&mut []), Err(FsError::Again));
    assert_eq!(
        p.inner.lock().pktstatus,
        TIOCPKT_STOP,
        "the status was taken by a read with nowhere to put it"
    );
    assert_eq!(master_take(&p), Ok(vec![TIOCPKT_STOP]));
}

/// After a status byte the master stays readable for what is behind it,
/// and is only quiet when there is nothing left at all.
///
/// Three things can be behind a status: data the master may now take,
/// data held back by a Ctrl-S, and a slave that has hung up. Only the
/// middle one leaves the master unreadable, and a bus latched the wrong
/// way is a terminal emulator asleep in `poll` with output waiting.
#[test]
fn a_status_read_leaves_the_master_readable_for_what_is_behind_it() {
    // Held back by flow control: nothing more to take.
    let stopped = pty();
    set_flags(&stopped, |t| t.c_iflag |= IXON);
    set_pkt(&stopped, 1).unwrap();
    stopped.slave_write(b"x");
    stopped.master_write(&[CTRL_S]);
    assert_eq!(master_take(&stopped), Ok(vec![TIOCPKT_STOP]));
    assert!(!stopped.master_readable());
    assert!(!stopped.master_bus.lock().events().contains(Event::READABLE));

    // Released again: the data behind the status is readable.
    let going = pty();
    set_flags(&going, |t| t.c_iflag |= IXON);
    set_pkt(&going, 1).unwrap();
    going.slave_write(b"x");
    going.master_write(&[CTRL_S]);
    assert_eq!(master_take(&going), Ok(vec![TIOCPKT_STOP]));
    going.master_write(&[CTRL_Q]);
    assert_eq!(master_take(&going), Ok(vec![TIOCPKT_START]));
    assert!(
        going.master_readable(),
        "the output released by the Ctrl-Q is waiting"
    );
    assert!(going.master_bus.lock().events().contains(Event::READABLE));
    assert_eq!(master_take(&going), Ok(vec![TIOCPKT_DATA, b'x']));

    // Hung up with nothing left: still readable, because the read that
    // follows is the `EIO` the emulator is waiting for.
    let gone = pty();
    set_pkt(&gone, 1).unwrap();
    gone.inner.lock().pktstatus = TIOCPKT_FLUSHREAD;
    gone.wake_master();
    gone.slave_open.store(0, Ordering::Relaxed);
    assert_eq!(master_take(&gone), Ok(vec![TIOCPKT_FLUSHREAD]));
    assert!(
        gone.master_bus.lock().events().contains(Event::READABLE),
        "a master whose slave is gone must not be left asleep"
    );
    assert_eq!(master_take(&gone), Err(FsError::DeviceError));
}

/// Reading the pair's packet mode is the master's request too, not just
/// setting it.
///
/// `pty_unix98_ioctl` answers both on the master and the slave has no
/// `ioctl` op for either, so both are `ENOTTY` there. The test above
/// asks the slave to SET it and stops at that.
#[test]
fn reading_the_packet_mode_is_the_masters_request_as_well() {
    let p = pty();
    let mut v: i32 = -1;
    assert_eq!(
        p.ioctl(TIOCGPKT as u32, &mut v as *mut i32 as usize, false),
        Err(FsError::NotSupported)
    );
    assert_eq!(v, -1, "the slave was answered anyway");
    // And the master's own answer is there to be had, so the refusal
    // above is about which end asked.
    assert_eq!(
        p.ioctl(TIOCGPKT as u32, &mut v as *mut i32 as usize, true),
        Ok(0)
    );
    assert_eq!(v, 0);
}

/// Word erase stops at a TAB as it stops at a space.
///
/// `n_tty`'s word erase treats both as the blank between words, and a
/// shell line is full of tabs -- completion puts them there. Counting
/// only spaces makes Ctrl-W on `ls\tsrc` eat the whole line, which is a
/// command the person did not type being left in front of the cursor.
#[test]
fn word_erase_takes_a_tab_for_a_blank_like_a_space() {
    // Trailing blanks first, then the word: both kinds of blank.
    let p = pty();
    p.master_write(b"one two\t \t");
    p.master_write(&[CTRL_W]);
    p.master_write(b"\n");
    assert_eq!(slave_reads(&p), vec![String::from("one \n")]);

    // And the blank in front of the word is where it stops.
    let q = pty();
    q.master_write(b"ls\tsrc");
    q.master_write(&[CTRL_W]);
    q.master_write(b"\n");
    assert_eq!(
        slave_reads(&q),
        vec![String::from("ls\t\n")],
        "the tab was eaten as part of the word"
    );
}

/// Ctrl-V shows its caption only when ECHO and ECHOCTL are BOTH on.
///
/// ECHOCTL stays set in the cooked default, so an `||` here paints a
/// `^` into a password prompt the moment somebody types a Ctrl-V to
/// quote a character -- the one place the terminal is supposed to show
/// nothing at all.
#[test]
fn a_quoted_character_shows_its_caption_only_with_echo_on() {
    let p = pty();
    set_flags(&p, |t| {
        t.c_lflag &= !ECHO;
        assert!(t.c_lflag & ECHOCTL != 0, "the default sets ECHOCTL");
    });
    p.master_write(&[CTRL_V]);
    assert!(p.inner.lock().lnext, "the quote was still armed");
    assert_eq!(
        master_drain(&p),
        "",
        "a terminal with echo off showed the quote"
    );
    // With echo on it is captioned, so the test above is about ECHO.
    let q = pty();
    q.master_write(&[CTRL_V]);
    assert_eq!(master_drain(&q), "^\u{8}");
}

/// A quit and a suspend put their caption on a line of its own, as an
/// interrupt does.
///
/// It is what moves the shell's next prompt off the line the person was
/// typing on: without the newline the prompt lands on top of `^Z`, and
/// `jobs` is read over the top of the command that was suspended.
#[test]
fn a_quit_and_a_suspend_end_their_caption_with_a_newline() {
    for (byte, caption) in [(0o34u8, "^\\\r\n"), (0o32, "^Z\r\n")] {
        let p = pty();
        p.master_write(b"half-typed");
        assert_eq!(master_drain(&p), "half-typed");
        p.master_write(&[byte]);
        assert_eq!(master_drain(&p), caption, "{:#o}", byte);
    }
}

/// A `VEOF` boundary is counted from the start of the queue's life, not
/// from where the queue happens to begin.
///
/// The mark says which byte of the stream a Ctrl-D ended a line at, and
/// `input_consumed` is what makes it absolute: a mark stored as a length
/// is a mark that moves every time a read takes something, so the second
/// `read` of a session comes back short at a boundary that was never
/// there -- which a program reads as the end of its input.
#[test]
fn an_end_of_file_mark_counts_from_the_start_of_the_stream() {
    let p = pty();
    // One line taken first, so the queue no longer starts at zero.
    p.master_write(b"first\n");
    let mut buf = [0u8; 64];
    assert_eq!(p.slave_read(&mut buf), Ok(6));
    assert_eq!(p.inner.lock().input_consumed, 6);
    // Then a line committed by Ctrl-D rather than by a newline, and a
    // second line behind it.
    p.master_write(b"half");
    p.master_write(&[CTRL_D]);
    p.master_write(b"rest\n");
    assert_eq!(
        slave_reads(&p),
        vec![String::from("half"), String::from("rest\n")],
        "the Ctrl-D boundary did not land where the Ctrl-D was"
    );
}

/// A Ctrl-S and a Ctrl-Q in one write leave the master readable.
///
/// The stop latches the master's bus down and the start is supposed to
/// put it back, and both happen before either is looked at -- a `write`
/// of a paste, or of what a program sends to flow-control itself. A bus
/// cleared unconditionally at the end of the write is a terminal
/// emulator asleep in `poll` with the output already released.
#[test]
fn a_stop_and_a_start_in_one_write_leave_the_master_readable() {
    let p = pty();
    set_flags(&p, |t| t.c_iflag |= IXON);
    p.slave_write(b"x");
    assert!(p.master_readable());
    p.master_write(&[CTRL_S, CTRL_Q]);
    assert!(!p.inner.lock().stopped, "the start did not release it");
    assert!(p.master_readable());
    assert!(
        p.master_bus.lock().events().contains(Event::READABLE),
        "a parked master was left asleep in front of released output"
    );
    assert_eq!(master_drain(&p), "x");
}

/// An interrupt that flushes the queue and a line typed behind it in the
/// same write leave the slave readable.
///
/// Same shape from the other end: the Ctrl-C latches the slave's bus
/// down and the bytes behind it put something back, so clearing at the
/// end of the write parks the program in front of a line it can read.
#[test]
fn an_interrupt_with_a_line_behind_it_leaves_the_slave_readable() {
    let p = pty();
    let mut typed = alloc::vec![CTRL_C];
    typed.extend_from_slice(b"after\n");
    p.master_write(&typed);
    assert!(
        p.slave_readable(),
        "the line typed behind the interrupt is there to read"
    );
    assert!(
        p.slave_bus.lock().events().contains(Event::READABLE),
        "a parked program was left asleep in front of a whole line"
    );
    assert_eq!(slave_reads(&p), vec![String::from("after\n")]);
}

/// A non-canonical read short of `VMIN` comes back with what there is
/// once the other end has gone.
///
/// `VMIN` is a count the terminal waits for, and a hang-up is the
/// promise that no more is coming: holding the bytes back for a count
/// that can never be reached loses them, and the program reads end of
/// file with its answer still in the queue. A pending Ctrl-D says the
/// same thing as a closed master, and only the master was consulted.
#[test]
fn a_short_read_gives_up_its_count_once_an_end_of_file_is_pending() {
    let p = pty();
    set_flags(&p, |t| {
        t.c_lflag &= !ICANON;
        t.c_cc[VMIN_CC] = 8;
        t.c_cc[VTIME_CC] = 0;
    });
    p.master_write(b"abc");
    let mut buf = [0u8; 64];
    assert_eq!(
        p.slave_read(&mut buf),
        Err(FsError::Again),
        "three of eight, and more may still be typed"
    );
    // Now the other end says there will be no more.
    p.inner.lock().eof_pending = true;
    assert_eq!(p.slave_read(&mut buf), Ok(3));
    assert_eq!(&buf[..3], b"abc");
    assert!(
        p.slave_read_ready(),
        "the wait and the read have to agree, or the read spins"
    );
}

/// A quit is a quit and a suspend is a suspend, and both reach the whole
/// foreground group.
///
/// The captions `^\` and `^Z` are echoed beside the signal, so a test
/// that reads the terminal cannot tell which of the two was sent: the
/// label is right either way. And the signals are not interchangeable --
/// Ctrl-\ is the one that is supposed to dump core and end the job,
/// Ctrl-Z the one that stops it; swapped, Ctrl-\ leaves a stopped job
/// behind at every press and Ctrl-Z kills work.
///
/// The signal is blocked in the group's thread so it stays pending and
/// can be read back, which is how `disposition_change_tests` does it.
#[test]
fn a_quit_and_a_suspend_send_their_own_signal_to_the_group() {
    use crate::process::{LinuxProcess, ProcessExt};
    use crate::signal::Sigset;
    use crate::thread::ThreadExt;
    use rcore_fs_ramfs::RamFS;
    use zircon_object::task::{Thread, ROOT_JOB};

    for (byte, want, other) in [
        (0o34u8, Signal::SIGQUIT, Signal::SIGTSTP),
        (0o32, Signal::SIGTSTP, Signal::SIGQUIT),
    ] {
        let pid = 920_000 + byte as u64;
        let proc = zircon_object::task::Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            pid,
            "pty-signal",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let thread = Thread::create_linux(&proc).unwrap();
        // Blocked everywhere, so it is queued rather than acted on.
        let mask = Sigset::new((1 << (want as u64 - 1)) | (1 << (other as u64 - 1)));
        thread.lock_linux().set_signal_mask(mask);

        let p = pty();
        p.fg_pgrp.store(pid as i32, Ordering::Relaxed);
        p.master_write(&[byte]);
        let pending = proc.linux().shared_pending();
        assert!(
            pending.contains(want),
            "{:#o} did not send {:?}",
            byte,
            want
        );
        assert!(
            !pending.contains(other),
            "{:#o} sent {:?} as well",
            byte,
            other
        );
    }
}

/// With no foreground group there is nobody to signal, and group zero is
/// not a group.
///
/// A pty that no session has claimed carries `fg_pgrp` zero -- every one
/// between `open(ptmx)` and the shell's `TIOCSPGRP` -- and process group
/// zero means "this process's own group" to every caller that takes one.
/// Fanning a terminal signal out to it sends Ctrl-C to whoever happens to
/// be running, which here is the kernel thread doing the write.
#[test]
fn a_terminal_with_no_foreground_group_signals_nobody() {
    let p = pty();
    assert_eq!(p.fg_pgrp.load(Ordering::Relaxed), 0);
    // The characters are still read as characters: flushed, echoed and
    // consumed. Only the fan-out is skipped.
    p.master_write(b"typed");
    p.master_write(&[CTRL_C]);
    assert_eq!(master_drain(&p), "typed^C\r\n");
    assert!(p.inner.lock().input.is_empty());
    assert!(p.inner.lock().canon.is_empty());
    assert_eq!(
        p.ctrl_c_armed_pgid.load(Ordering::Relaxed),
        0,
        "no group to arm"
    );
}

/// A Ctrl-S takes the master's latched READABLE down with it.
///
/// Output held by flow control is withheld from the master, so a bus
/// left READABLE over it is a terminal emulator woken into a `read` that
/// answers `EAGAIN`, again and again, for as long as the Ctrl-S lasts --
/// a spin, not a stall. Nothing measured the latch outside packet mode,
/// where the status byte re-arms the bus straight after and hides it.
#[test]
fn a_stop_takes_the_masters_latched_readable_down_with_it() {
    let p = pty();
    set_flags(&p, |t| t.c_iflag |= IXON);
    p.slave_write(b"output");
    assert!(
        p.master_bus.lock().events().contains(Event::READABLE),
        "the program's output woke the terminal"
    );
    p.master_write(&[CTRL_S]);
    assert!(p.inner.lock().stopped);
    assert!(!p.master_readable(), "the output is held back");
    assert!(
        !p.master_bus.lock().events().contains(Event::READABLE),
        "the terminal was left awake over output it cannot have"
    );
    // And the Ctrl-Q puts it back.
    p.master_write(&[CTRL_Q]);
    assert!(p.master_bus.lock().events().contains(Event::READABLE));
    assert_eq!(master_drain(&p), "output");
}

/// A second Ctrl-S must not clear a status byte's READABLE.
///
/// The latch is cleared only when there is nothing left to read, and a
/// packet-mode status that nobody has taken yet is something: the first
/// Ctrl-S queues `TIOCPKT_STOP` and re-arms the bus on its way out, but a
/// second one on an already-stopped terminal queues nothing, so the clear
/// is the last word. Clearing it there leaves the emulator asleep in
/// `poll` with the stop notice in hand.
#[test]
fn a_second_stop_leaves_a_pending_status_byte_readable() {
    let p = pty();
    set_flags(&p, |t| t.c_iflag |= IXON);
    set_pkt(&p, 1).unwrap();
    p.slave_write(b"x");
    p.master_write(&[CTRL_S]);
    assert_eq!(p.inner.lock().pktstatus, TIOCPKT_STOP);
    assert!(p.master_bus.lock().events().contains(Event::READABLE));
    // Not read: the status is still waiting when the next Ctrl-S lands.
    p.master_write(&[CTRL_S]);
    assert_eq!(
        p.inner.lock().pktstatus,
        TIOCPKT_STOP,
        "the second stop queued nothing of its own"
    );
    assert!(p.master_readable(), "a status byte nobody took is readable");
    assert!(
        p.master_bus.lock().events().contains(Event::READABLE),
        "the stop notice was cleared out from under the terminal"
    );
    assert_eq!(master_take(&p), Ok(vec![TIOCPKT_STOP]));
}

/// An interrupt must not latch the slave down over a closed master.
///
/// The flush behind a Ctrl-C empties the input queue and the pending
/// end-of-file with it, so after one of those the only thing that can
/// still make the terminal readable is a master that has gone away --
/// which is the program's end of file, and the one case the clear has to
/// leave alone. Every other test of the flush has the master still open,
/// where the queue is the only reason and the guard never decides.
#[test]
fn an_interrupt_does_not_latch_the_slave_down_over_a_closed_master() {
    let p = pty();
    p.master_write(b"hi\n");
    assert!(
        p.slave_bus.lock().events().contains(Event::READABLE),
        "the committed line woke the program"
    );
    p.master_closed.store(true, Ordering::Relaxed);
    p.master_write(&[CTRL_C]);
    assert!(p.inner.lock().input.is_empty(), "the flush took the line");
    assert!(!p.inner.lock().eof_pending, "and the mark with it");
    assert!(
        p.slave_readable(),
        "a closed master is the program's end of file"
    );
    assert!(
        p.slave_bus.lock().events().contains(Event::READABLE),
        "the program was left asleep on an end of file it already had"
    );
    assert_eq!(p.slave_read(&mut [0u8; 8]), Ok(0));
}

/// `VEOL2` ends a line on its OWN character, not on `VEOL`'s.
///
/// They exist to be two: `VEOL2` is the second delimiter, and the pair is
/// how a line-oriented program takes both `\r` and, say, `;` as the end of
/// a line. The tests of canonical mode leave both at zero or set only
/// one, so nothing says which cell the second comparison reads -- and a
/// `VEOL2` measured against `VEOL` never ends anything a plain `VEOL`
/// would not have ended already.
#[test]
fn a_second_line_delimiter_ends_a_line_on_its_own_character() {
    let p = pty();
    set_flags(&p, |t| {
        t.c_cc[VEOL] = b'#';
        t.c_cc[VEOL2] = b'%';
    });
    p.master_write(b"ab%");
    assert_eq!(
        slave_reads(&p),
        vec![String::from("ab%")],
        "the second delimiter did not end the line"
    );
    // The first one still works, and on its own character too.
    let q = pty();
    set_flags(&q, |t| {
        t.c_cc[VEOL] = b'#';
        t.c_cc[VEOL2] = b'%';
    });
    q.master_write(b"cd#");
    assert_eq!(slave_reads(&q), vec![String::from("cd#")]);
}

/// A waker that counts how often it was woken.
fn counting_waker() -> (core::task::Waker, Arc<core::sync::atomic::AtomicUsize>) {
    struct Count(Arc<core::sync::atomic::AtomicUsize>);
    impl alloc::task::Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let n = Arc::new(core::sync::atomic::AtomicUsize::new(0));
    (core::task::Waker::from(Arc::new(Count(n.clone()))), n)
}

/// Park a `poll(POLLIN)` on the slave, as `poll(2)` does, and say whether it
/// was woken the moment it parked.
fn poll_in_woken_at_once(p: &Pty) -> bool {
    let (waker, woken) = counting_waker();
    let _sub = crate::sync::subscribe_readiness_on(&p.slave_bus, Event::READABLE, &waker);
    woken.load(Ordering::SeqCst) > 0
}

/// A shell's line editor sets the terminal raw and then polls it for the
/// first key. Nothing is typed, so the poll must sleep: on the hardware the
/// `tcsetattr` left `READABLE` latched on an empty queue, every poll was
/// woken the moment it parked, found nothing, parked again -- an idle
/// busybox `sh` in foot burned most of a CPU at its prompt until a key was
/// typed.
#[test]
fn tcsetattr_on_an_empty_terminal_does_not_wake_a_poll_for_input() {
    let p = pty();
    let raw = lflag(ECHOE);
    for cmd in [TCSETS, TCSETSW] {
        assert_eq!(
            p.ioctl(cmd as u32, &raw as *const Termios as usize, false),
            Ok(0)
        );
        assert!(!p.slave_readable());
        assert!(
            !poll_in_woken_at_once(&p),
            "a poll for input on an empty terminal was woken by tcsetattr (cmd {:#x})",
            cmd
        );
    }
    // A key does wake it, and its read puts the poll back to sleep.
    p.master_write(b"x");
    assert!(poll_in_woken_at_once(&p));
    assert_eq!(slave_reads(&p), vec![String::from("x")]);
    assert!(!poll_in_woken_at_once(&p));
}

/// What a switch of mode does make readable is still announced: a line half
/// typed in canonical mode goes to the reader when the program leaves it.
#[test]
fn tcsetattr_that_hands_a_half_typed_line_over_wakes_the_poll() {
    let p = pty();
    p.master_write(b"half");
    assert!(
        !p.slave_readable(),
        "canonical mode holds an unfinished line"
    );
    assert!(!poll_in_woken_at_once(&p));
    let raw = lflag(ECHOE);
    assert_eq!(
        p.ioctl(TCSETS as u32, &raw as *const Termios as usize, false),
        Ok(0)
    );
    assert!(p.slave_readable());
    assert!(poll_in_woken_at_once(&p));
}
