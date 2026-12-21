//! Host tests for the TTY line discipline — `Stdin::push`.
//!
//! This is the code between a keystroke and what a shell's `read()`
//! returns. Breaking it does not fail loudly; it leaves a console that
//! swallows backspace, never completes a line, or stops answering Ctrl-C,
//! and none of that shows up until someone sits in front of a terminal.
//!
//! What a test can see here is which characters become *readable* and
//! when, which is the half that matters. Echo is not observable: it goes
//! to `vt_console_write_str`, a no-op without the `graphic` feature, which
//! `linux-object` does not enable.
//!
//! `Stdin::new` gives each test its own buffers, but `c_termios` and the
//! flow-control flag are per-VT globals, so the tests share one VT and
//! serialise on [`SERIAL`], resetting both as they start.

use super::*;
use crate::process::LinuxProcess;
use crate::thread::ThreadExt;
use alloc::string::String;
use core::sync::atomic::AtomicU64;
use lock::Mutex as TestMutex;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, Thread, ROOT_JOB};

static SERIAL: TestMutex<()> = TestMutex::new(());

/// The pids [`foreground`] hands out: a global table, so a range of
/// their own, one per call.
static NEXT_PID: AtomicU64 = AtomicU64::new(96_300);

/// A process made the foreground group of [`VT`], which is where a Ctrl-C
/// the line discipline recognises shows: that group is sent `SIGINT`, and
/// nothing else in the system hears about it.
fn foreground() -> Arc<Thread> {
    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    let proc =
        Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "fg", LinuxProcess::new(RamFS::new(), 0))
            .unwrap();
    let thread = Thread::create_linux(&proc).unwrap();
    TTY_STATES[VT].fg_pgrp.store(pid as i32, Ordering::Relaxed);
    thread
}

/// Whether `thread` has been sent a `SIGINT` (and taken it, so the next
/// Ctrl-C of the same test is looked at by itself).
fn interrupted(thread: &Arc<Thread>) -> bool {
    let mut lt = thread.lock_linux();
    let got = lt.signals.contains(crate::signal::Signal::SIGINT);
    if got {
        lt.take_siginfo(crate::signal::Signal::SIGINT);
    }
    got
}

/// A VT that is neither the serial console (0) nor the graphics VT.
const VT: usize = 3;

/// `Termios::default_tty()` with `c_lflag`/`c_iflag` overridden, installed
/// on [`VT`], plus a fresh `Stdin` bound to it.
fn tty(lflag: u32, iflag: u32) -> Stdin {
    let mut t = Termios::default_tty();
    t.c_lflag = lflag;
    t.c_iflag = iflag;
    *tty_termios(VT).lock() = t;
    TTY_STATES[VT].flow_stopped.store(false, Ordering::Relaxed);
    TTY_STATES[VT].fg_pgrp.store(0, Ordering::Relaxed);
    crate::process::clear_interrupt_arm(&TTY_STATES[VT].ctrl_c_armed_pgid);
    Stdin::new(VT)
}

/// The cooked default: ISIG | ICANON | ECHO | ECHOE | ECHOK | IEXTEN,
/// ICRNL | IXON | IMAXBEL.
fn cooked() -> Stdin {
    let d = Termios::default_tty();
    tty(d.c_lflag, d.c_iflag)
}

fn feed(s: &Stdin, text: &str) {
    for c in text.chars() {
        s.push(c);
    }
}

/// Everything a reader could take right now, leaving the buffer empty.
///
/// Decoded back from the bytes the queue holds, so a test may write what
/// the user typed and read it back as such; [`drain_bytes`] is for the
/// tests that care about the bytes themselves.
fn drain(s: &Stdin) -> String {
    String::from_utf8_lossy(&drain_bytes(s)).into_owned()
}

/// The same, as the bytes a `read(2)` would actually hand over.
fn drain_bytes(s: &Stdin) -> Vec<u8> {
    let mut out = Vec::new();
    while s.can_read() {
        out.push(s.pop());
    }
    out
}

fn flow_stopped() -> bool {
    TTY_STATES[VT].flow_stopped.load(Ordering::Relaxed)
}

const DEL: char = '\u{7f}';
const CTRL_C: char = '\u{3}';
const CTRL_D: char = '\u{4}';
const CTRL_O: char = '\u{f}';
const CTRL_Q: char = '\u{11}';
const CTRL_R: char = '\u{12}';
const CTRL_S: char = '\u{13}';
const CTRL_U: char = '\u{15}';
const CTRL_V: char = '\u{16}';
const CTRL_W: char = '\u{17}';

// ---- canonical line assembly ---------------------------------------

#[test]
fn a_canonical_line_is_delivered_only_on_its_newline() {
    let _g = SERIAL.lock();
    let s = cooked();
    feed(&s, "hola");
    // Still being edited: a reader must see nothing at all.
    assert!(!s.can_read());
    s.push('\n');
    // And then the whole line at once, newline included.
    assert_eq!(drain(&s), "hola\n");
    assert!(!s.can_read());
}

#[test]
fn a_key_that_is_not_ascii_reaches_the_program_as_utf8() {
    // The queue used to hold `char`s and the read cast each one to a
    // single byte. On the Spanish layout that made `ñ` (U+00F1) arrive as
    // the lone byte 0xf1 — Latin-1 in a system that is UTF-8 everywhere
    // else, and not a valid character at all.
    let _g = SERIAL.lock();
    let s = cooked();
    feed(&s, "ñ\n");
    assert_eq!(drain_bytes(&s), b"\xc3\xb1\n");
}

#[test]
fn two_different_keys_no_longer_arrive_as_the_same_byte() {
    // `€` is U+20AC and `¬` is U+00AC. Cast to one byte both came out as
    // 0xac, so AltGr+5 and AltGr+6 on the Spanish layout were the same
    // key as far as any program could tell.
    let _g = SERIAL.lock();
    let s = cooked();
    feed(&s, "€\n");
    let euro = drain_bytes(&s);
    feed(&s, "¬\n");
    let not = drain_bytes(&s);
    assert_eq!(euro, "€\n".as_bytes());
    assert_eq!(not, "¬\n".as_bytes());
    assert_ne!(euro, not);
}

#[test]
fn every_key_the_spanish_layout_can_produce_survives_the_trip() {
    // The eleven characters outside ASCII that `symbols/es` can reach.
    let _g = SERIAL.lock();
    let s = cooked();
    let keys = "ñÑ¡¿ºª´¨€·¬";
    feed(&s, keys);
    s.push('\n');
    assert_eq!(drain(&s), alloc::format!("{}\n", keys));
}

#[test]
fn a_reader_with_room_for_one_byte_gets_the_character_in_pieces() {
    // `read(fd, buf, 1)` is what `getchar` does. A character may not be
    // dropped because it does not fit, and it may not be handed over
    // whole into a buffer that has no room for it.
    let _g = SERIAL.lock();
    let s = cooked();
    feed(&s, "ñ\n");
    let mut got = Vec::new();
    for _ in 0..3 {
        let mut one = [0u8; 1];
        assert_eq!(s.read_at(0, &mut one), Ok(1));
        got.push(one[0]);
    }
    assert_eq!(got, b"\xc3\xb1\n");
}

#[test]
fn erasing_an_accented_letter_takes_the_whole_letter() {
    // The console edits the pending line as characters, so this already
    // worked; the test is here because the pseudo-terminal's discipline
    // is a separate implementation that did not, and the two are supposed
    // to agree.
    let _g = SERIAL.lock();
    let s = cooked();
    feed(&s, "añ");
    s.push(DEL);
    s.push('\n');
    assert_eq!(drain_bytes(&s), b"a\n");
}

#[test]
fn a_line_with_an_accent_comes_back_in_one_read() {
    // The read stops at the newline that ends the line, and at nothing
    // else: no byte inside a character may be mistaken for one.
    let _g = SERIAL.lock();
    let s = cooked();
    feed(&s, "añón\n");
    let mut buf = [0u8; 64];
    let n = s.read_at(0, &mut buf).unwrap();
    assert_eq!(&buf[..n], "añón\n".as_bytes());
}

#[test]
fn how_many_bytes_are_waiting_is_bytes_and_not_keys() {
    // `TIOCINQ`/`FIONREAD` answers in bytes, and a reader sizes its
    // buffer with it.
    let _g = SERIAL.lock();
    let s = cooked();
    feed(&s, "ñ\n");
    assert_eq!(s.buf.lock().len(), 3);
}

#[test]
fn icrnl_completes_a_line_but_inlcr_and_igncr_do_not() {
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    // ICRNL (the default): Enter sends CR, and it must land as '\n'.
    let s = tty(d.c_lflag, I_ICRNL);
    feed(&s, "ab\r");
    assert_eq!(drain(&s), "ab\n");

    // IGNCR: the CR is dropped outright, so the line stays open.
    let s = tty(d.c_lflag, I_IGNCR);
    feed(&s, "ab\r");
    assert!(!s.can_read());
    s.push('\n');
    assert_eq!(drain(&s), "ab\n");

    // INLCR: '\n' becomes '\r', which is not an end-of-line, so the line
    // does NOT complete -- the translation runs before the EOL test.
    let s = tty(d.c_lflag, I_INLCR);
    feed(&s, "ab\n");
    assert!(!s.can_read());
}

#[test]
fn a_seven_bit_terminal_ends_its_line_with_the_return_key() {
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    // On a 7-bit line Enter arrives as 0x8d, and ISTRIP is what makes it
    // a carriage return for ICRNL to end the line with. This discipline
    // carried its own copy of the CR/NL block with no ISTRIP in it, so
    // the key did nothing at all.
    let s = tty(d.c_lflag, I_ISTRIP | I_ICRNL);
    feed(&s, "ab\u{8d}");
    assert_eq!(drain(&s), "ab\n");

    // Without it the byte is just a byte and the line stays open.
    let s = tty(d.c_lflag, I_ICRNL);
    feed(&s, "ab\u{8d}");
    assert!(!s.can_read());
}

#[test]
fn iuclc_folds_what_is_typed_and_iexten_turns_it_off() {
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    let s = tty(d.c_lflag, I_IUCLC | I_ICRNL);
    assert_ne!(d.c_lflag & L_IEXTEN, 0);
    feed(&s, "HOLA\r");
    assert_eq!(drain(&s), "hola\n");

    let s = tty(d.c_lflag & !L_IEXTEN, I_IUCLC | I_ICRNL);
    feed(&s, "HOLA\r");
    assert_eq!(drain(&s), "HOLA\n");
}

#[test]
fn a_latin1_keystroke_is_the_byte_the_line_sent() {
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    // This queue is chars where the other two disciplines are bytes, and
    // the input flags are a byte's rules. The serial console is the
    // caller ISTRIP exists for and it hands in `byte as char`, so a
    // scalar that fits in a byte IS that byte: `Ñ` is 0xd1, and a 7-bit
    // line carrying 0xd1 delivered 0x51.
    let s = tty(d.c_lflag, I_ISTRIP | I_ICRNL);
    feed(&s, "Ñ\r");
    assert_eq!(drain(&s), "Q\n");
}

#[test]
fn a_scalar_no_byte_could_have_carried_goes_through_untouched() {
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    // Above U+00FF there is no byte to apply a byte's rules to, and the
    // char must reach the queue whole rather than be truncated into one.
    let s = tty(d.c_lflag, I_ISTRIP | I_IUCLC | I_ICRNL);
    feed(&s, "€\r");
    assert_eq!(drain(&s), "€\n");
}

#[test]
fn veol_and_veol2_terminate_a_line_like_newline_does() {
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    let mut t = Termios::default_tty();
    t.c_cc[VEOL] = b';';
    t.c_cc[VEOL2] = b'!';
    *tty_termios(VT).lock() = t;
    let s = Stdin::new(VT);
    feed(&s, "uno;");
    assert_eq!(drain(&s), "uno;");
    feed(&s, "dos!");
    assert_eq!(drain(&s), "dos!");
    // A VEOL of 0 means "disabled", never "matches NUL".
    let s = tty(d.c_lflag, d.c_iflag);
    feed(&s, "tres\0");
    assert!(!s.can_read());
}

#[test]
fn a_control_char_set_to_zero_is_disabled_not_a_match_for_nul() {
    let _g = SERIAL.lock();
    // The same rule on the `cc_match` side, which every signal and
    // editing character goes through. Disabling VINTR must make Ctrl-C
    // ordinary input AND must not turn NUL into the interrupt character.
    let mut t = Termios::default_tty();
    t.c_cc[VINTR] = 0;
    *tty_termios(VT).lock() = t;
    TTY_STATES[VT].flow_stopped.store(false, Ordering::Relaxed);
    crate::process::clear_interrupt_arm(&TTY_STATES[VT].ctrl_c_armed_pgid);
    let s = Stdin::new(VT);
    let fg = foreground();
    s.push('\0');
    s.push(CTRL_C);
    s.push('\n');
    assert_eq!(drain(&s), alloc::format!("\0{}\n", CTRL_C));
    assert!(!interrupted(&fg));
}

// ---- line editing ---------------------------------------------------

#[test]
fn verase_removes_one_character_and_vkill_the_whole_line() {
    let _g = SERIAL.lock();
    let s = cooked();
    feed(&s, "abc");
    s.push(DEL);
    s.push('\n');
    assert_eq!(drain(&s), "ab\n");

    feed(&s, "borrame");
    s.push(CTRL_U);
    s.push('\n');
    assert_eq!(drain(&s), "\n");
}

#[test]
fn verase_on_an_empty_line_erases_nothing() {
    let _g = SERIAL.lock();
    let s = cooked();
    // Backspace at the prompt must not eat into a previous line, and must
    // not leave anything readable.
    s.push(DEL);
    s.push(DEL);
    assert!(!s.can_read());
    feed(&s, "x\n");
    assert_eq!(drain(&s), "x\n");
}

#[test]
fn vwerase_drops_trailing_blanks_then_one_word() {
    let _g = SERIAL.lock();
    let s = cooked();
    feed(&s, "foo bar  ");
    s.push(CTRL_W);
    s.push('\n');
    assert_eq!(drain(&s), "foo \n");
    // A second word erase takes "foo " down to empty (the blank it stops
    // at belongs to the word it just removed).
    feed(&s, "foo bar");
    s.push(CTRL_W);
    s.push(CTRL_W);
    s.push('\n');
    assert_eq!(drain(&s), "\n");
}

#[test]
fn the_extended_editing_chars_need_iexten() {
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    // Without IEXTEN, Ctrl-W / Ctrl-R / Ctrl-V are ordinary input.
    let s = tty(d.c_lflag & !L_IEXTEN, d.c_iflag);
    feed(&s, "ab");
    s.push(CTRL_W);
    s.push(CTRL_R);
    s.push(CTRL_V);
    s.push('\n');
    let line = drain(&s);
    assert_eq!(line, alloc::format!("ab{}{}{}\n", CTRL_W, CTRL_R, CTRL_V));
    // With it, the same Ctrl-W edits the line instead.
    let s = cooked();
    feed(&s, "ab cd");
    s.push(CTRL_W);
    s.push('\n');
    assert_eq!(drain(&s), "ab \n");
}

#[test]
fn vlnext_quotes_the_next_character_even_a_signal_one() {
    let _g = SERIAL.lock();
    let s = cooked();
    let fg = foreground();
    feed(&s, "x");
    s.push(CTRL_V);
    // Ctrl-C right after Ctrl-V is data, not SIGINT: the line survives and
    // the foreground group is sent nothing.
    s.push(CTRL_C);
    s.push('\n');
    assert_eq!(drain(&s), alloc::format!("x{}\n", CTRL_C));
    assert!(!interrupted(&fg));
    // The quote is one-shot: the next Ctrl-C is a signal again.
    feed(&s, "y");
    s.push(CTRL_C);
    assert!(interrupted(&fg));
    assert!(!s.can_read());
}

#[test]
fn vreprint_redraws_without_changing_the_pending_line() {
    let _g = SERIAL.lock();
    let s = cooked();
    feed(&s, "intacta");
    s.push(CTRL_R);
    s.push('\n');
    assert_eq!(drain(&s), "intacta\n");
}

// ---- end of file ----------------------------------------------------

#[test]
fn veof_delivers_a_partial_line_and_only_signals_eof_on_an_empty_one() {
    let _g = SERIAL.lock();
    let s = cooked();
    feed(&s, "abc");
    s.push(CTRL_D);
    // The partial line becomes readable with no newline appended, and this
    // is NOT end of file -- the shell must keep reading.
    assert_eq!(drain(&s), "abc");
    assert!(!s.eof_pending.load(Ordering::Acquire));
    // Ctrl-D at the start of a line is end of file.
    s.push(CTRL_D);
    assert!(!s.can_read());
    assert!(s.eof_pending.load(Ordering::Acquire));
}

#[test]
fn an_interrupt_clears_a_pending_eof() {
    let _g = SERIAL.lock();
    let s = cooked();
    s.push(CTRL_D);
    assert!(s.eof_pending.load(Ordering::Acquire));
    s.push(CTRL_C);
    // Otherwise the next read would return 0 and the shell would exit on
    // a Ctrl-C.
    assert!(!s.eof_pending.load(Ordering::Acquire));
}

// ---- raw mode -------------------------------------------------------

#[test]
fn raw_mode_delivers_every_character_as_it_arrives() {
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    let s = tty(d.c_lflag & !ICANON, d.c_iflag);
    s.push('a');
    assert_eq!(drain(&s), "a");
    feed(&s, "bc");
    assert_eq!(drain(&s), "bc");
}

/// A raw console with `min`/`time` set, as `stty -icanon min N time M`
/// leaves it.
fn raw_tty(vmin: u8, vtime: u8) -> Stdin {
    let d = Termios::default_tty();
    let s = tty(d.c_lflag & !ICANON, d.c_iflag);
    let mut t = *tty_termios(VT).lock();
    t.c_cc[VMIN_CC] = vmin;
    t.c_cc[VTIME_CC] = vtime;
    *tty_termios(VT).lock() = t;
    s
}

#[test]
fn a_raw_read_with_min_zero_comes_back_empty_instead_of_waiting() {
    // `stty -icanon min 0 time 0`: POSIX says the read returns at once
    // with whatever is there, including nothing.
    let _g = SERIAL.lock();
    let s = raw_tty(0, 0);
    let mut buf = [0u8; 16];
    assert_eq!(s.read_at(0, &mut buf), Ok(0));
    feed(&s, "abc");
    assert_eq!(s.read_at(0, &mut buf), Ok(3));
    assert_eq!(&buf[..3], b"abc");
}

#[test]
fn the_wait_and_the_read_agree_on_when_a_raw_read_is_over() {
    // `File::read` is `loop { read_at; on EAGAIN await the wait }`. The
    // wait used to answer "is there a byte", so under `min 4` every byte
    // between the first and the fourth had the loop going round at full
    // tilt: the read said not yet, the wait said ready, nothing changed.
    let _g = SERIAL.lock();
    let s = raw_tty(4, 0);
    let mut buf = [0u8; 16];
    for n in 0..4 {
        assert_eq!(s.read_at(0, &mut buf), Err(FsError::Again), "{} queued", n);
        assert!(!s.read_ready(), "{} byte(s) queued", n);
        s.push('x');
    }
    assert!(s.read_ready());
    assert_eq!(s.read_at(0, &mut buf), Ok(4));
}

#[test]
fn poll_calls_a_console_readable_as_soon_as_a_byte_is_there() {
    // `n_tty_poll` and `n_tty_read` do not ask the same question: poll
    // reports the terminal readable on the first byte whatever VMIN says,
    // while the read itself still waits. Giving poll the read's answer
    // would leave a `select` loop asleep on a terminal that has input.
    let _g = SERIAL.lock();
    let s = raw_tty(4, 0);
    let mut buf = [0u8; 16];
    assert_eq!(s.read_at(0, &mut buf), Err(FsError::Again));
    s.push('x');
    assert!(s.poll_ready(), "poll sees the byte");
    assert!(
        INode::poll(&s).unwrap().read,
        "and poll(2) is wired to that answer, not the read's"
    );
    assert!(!s.read_ready(), "the read is still short of its minimum");
}

#[test]
fn a_raw_read_hands_over_everything_queued_and_not_just_the_minimum() {
    // `n_tty_read` copies up to the buffer size; VMIN decides when the
    // read returns, not how much it may carry. Capping at VMIN left the
    // rest queued and sent the reader round again for bytes it had room
    // for.
    let _g = SERIAL.lock();
    let s = raw_tty(2, 0);
    feed(&s, "abcdef");
    let mut buf = [0u8; 16];
    assert_eq!(s.read_at(0, &mut buf), Ok(6));
    assert_eq!(&buf[..6], b"abcdef");
}

#[test]
fn a_buffer_smaller_than_the_minimum_does_not_wait_for_ever() {
    // `read(fd, buf, 2)` under `min 4`: the caller cannot take four bytes,
    // so a read that insisted on four would never come back, and a wait
    // that insisted on four would sleep through the wakeup.
    let _g = SERIAL.lock();
    let s = raw_tty(4, 0);
    let mut buf = [0u8; 2];
    assert_eq!(s.read_at(0, &mut buf), Err(FsError::Again));
    feed(&s, "ab");
    assert!(s.read_ready());
    assert_eq!(s.read_at(0, &mut buf), Ok(2));
}

#[test]
fn the_between_bytes_timer_does_not_start_on_an_empty_queue() {
    // With VMIN > 0 the timer measures the gap between bytes. Starting it
    // at the read would let a `min 1 time N` program come back empty on an
    // idle terminal, which every reader takes for end of file.
    let _g = SERIAL.lock();
    let s = raw_tty(2, 5);
    let mut buf = [0u8; 16];
    assert_eq!(s.read_at(0, &mut buf), Err(FsError::Again));
    assert_eq!(s.vtime_deadline_ns.load(Ordering::Relaxed), 0);
    s.push('a');
    assert_eq!(s.read_at(0, &mut buf), Err(FsError::Again));
    assert_ne!(
        s.vtime_deadline_ns.load(Ordering::Relaxed),
        0,
        "the first byte starts it"
    );
}

#[test]
fn a_read_that_came_back_leaves_no_timer_running_behind_it() {
    let _g = SERIAL.lock();
    let s = raw_tty(0, 5);
    let mut buf = [0u8; 16];
    assert_eq!(s.read_at(0, &mut buf), Err(FsError::Again));
    assert_ne!(s.vtime_deadline_ns.load(Ordering::Relaxed), 0);
    s.push('a');
    assert_eq!(s.read_at(0, &mut buf), Ok(1));
    assert_eq!(s.vtime_deadline_ns.load(Ordering::Relaxed), 0);
}

#[test]
fn a_read_of_no_bytes_is_over_before_the_settings_are_consulted() {
    // Every mode, including `min 1`, which otherwise may not come back
    // empty.
    let _g = SERIAL.lock();
    let s = raw_tty(1, 0);
    feed(&s, "abc");
    assert_eq!(s.read_at(0, &mut []), Ok(0));
    // And the bytes are still there for a read with room.
    let mut buf = [0u8; 16];
    assert_eq!(s.read_at(0, &mut buf), Ok(3));
}

// ---- signals --------------------------------------------------------

#[test]
fn vintr_signals_the_foreground_group_and_flushes_what_was_typed() {
    let _g = SERIAL.lock();
    let s = cooked();
    let fg = foreground();
    feed(&s, "a medio escribir");
    s.push(CTRL_C);
    assert!(!s.can_read());
    assert!(interrupted(&fg));
}

/// The group of the terminal the key was typed on, and NOBODY else: the
/// Ctrl-C used to also leave a global latch that the next syscall of any
/// process took as `EINTR`, whichever terminal -- or none -- it had.
#[test]
fn a_ctrl_c_reaches_the_foreground_group_and_nobody_else() {
    let _g = SERIAL.lock();
    let s = cooked();
    let bystander = foreground();
    let fg = foreground();
    s.push(CTRL_C);
    assert!(interrupted(&fg));
    assert!(!interrupted(&bystander));
}

#[test]
fn noflsh_keeps_the_pending_input_across_an_interrupt() {
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    let s = tty(d.c_lflag | NOFLSH, d.c_iflag);
    let fg = foreground();
    feed(&s, "abc");
    s.push(CTRL_C);
    assert!(interrupted(&fg));
    // The half-typed line is still there, so the newline still delivers it.
    s.push('\n');
    assert_eq!(drain(&s), "abc\n");
}

#[test]
fn without_isig_an_interrupt_character_is_ordinary_input() {
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    let s = tty(d.c_lflag & !ISIG, d.c_iflag);
    let fg = foreground();
    feed(&s, "a");
    s.push(CTRL_C);
    s.push('\n');
    assert_eq!(drain(&s), alloc::format!("a{}\n", CTRL_C));
    assert!(!interrupted(&fg));
}

// ---- software flow control -----------------------------------------

/// `tcdrain(3)` and `tcflow(3)` on a VT: `TCSBRK` answered `ENOTTY`, so
/// a program that drains before exiting saw no terminal; `TCOOFF` and
/// `TCOON` are Ctrl-S and Ctrl-Q from the program's side.
#[test]
fn tcdrain_and_tcflow_on_a_vt() {
    let _g = SERIAL.lock();
    for cmd in [TCSBRK, TCSBRKP, TIOCSBRK, TIOCCBRK] {
        assert_eq!(tty_ioctl(VT, cmd as u32, 1), Ok(0), "{:#x}", cmd);
    }
    assert_eq!(tty_ioctl(VT, TCXONC as u32, 0), Ok(0));
    assert!(flow_stopped(), "TCOOFF holds the output");
    assert_eq!(tty_ioctl(VT, TCXONC as u32, 1), Ok(0));
    assert!(!flow_stopped(), "TCOON releases it");
    assert_eq!(tty_ioctl(VT, TCXONC as u32, 2), Ok(0));
    assert_eq!(tty_ioctl(VT, TCXONC as u32, 3), Ok(0));
    assert_eq!(tty_ioctl(VT, TCXONC as u32, 4), Err(FsError::InvalidParam));
}

#[test]
fn ixon_consumes_stop_and_start_without_delivering_them() {
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    let s = tty(d.c_lflag, IXON | I_ICRNL);
    feed(&s, "a");
    s.push(CTRL_S);
    assert!(flow_stopped());
    s.push(CTRL_Q);
    assert!(!flow_stopped());
    s.push('\n');
    // Neither Ctrl-S nor Ctrl-Q may reach the reader.
    assert_eq!(drain(&s), "a\n");
}

/// A writer behind Ctrl-S waits asleep and goes on once Ctrl-Q lands,
/// looking at the flag a hundred times a second rather than spinning on
/// it (see `wait_while_output_stopped`).
#[test]
fn a_writer_behind_ctrl_s_sleeps_until_ctrl_q() {
    extern crate std;
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    let s = Arc::new(tty(d.c_lflag, IXON | I_ICRNL));
    let inode: Arc<dyn INode> = s.clone();
    assert!(!console_output_stopped(inode.as_ref()));
    s.push(CTRL_S);
    assert!(console_output_stopped(inode.as_ref()));
    let typist = {
        let s = s.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            s.push(CTRL_Q);
        })
    };
    let start = kernel_hal::timer::timer_now();
    async_std::task::block_on(wait_while_output_stopped(inode.as_ref())).unwrap();
    typist.join().unwrap();
    assert!(!console_output_stopped(inode.as_ref()));
    assert!(kernel_hal::timer::timer_now() - start >= core::time::Duration::from_millis(20));
}

/// Only a VT terminal can be frozen: any other inode never waits.
#[test]
fn only_a_vt_terminal_waits_on_ctrl_s() {
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    let s = tty(d.c_lflag, IXON | I_ICRNL);
    s.push(CTRL_S);
    let other: Arc<dyn INode> = Arc::new(crate::fs::devfs::RandomINode::new(false));
    assert!(!console_output_stopped(other.as_ref()));
    s.push(CTRL_Q);
}

#[test]
fn ixany_lets_any_character_resume_stopped_output() {
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    let s = tty(d.c_lflag, IXON | IXANY | I_ICRNL);
    s.push(CTRL_S);
    assert!(flow_stopped());
    // The resuming byte is still delivered as input.
    s.push('z');
    assert!(!flow_stopped());
    s.push('\n');
    assert_eq!(drain(&s), "z\n");
}

#[test]
fn without_ixany_input_does_not_resume_stopped_output() {
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    let s = tty(d.c_lflag, IXON | I_ICRNL);
    s.push(CTRL_S);
    s.push('z');
    assert!(flow_stopped());
}

#[test]
fn a_job_control_signal_lifts_an_output_freeze() {
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    let s = tty(d.c_lflag, IXON | I_ICRNL);
    let fg = foreground();
    s.push(CTRL_S);
    assert!(flow_stopped());
    // Otherwise the signalled process stays blocked behind the Ctrl-S and
    // the terminal looks hung.
    s.push(CTRL_C);
    assert!(!flow_stopped());
    assert!(interrupted(&fg));
}

#[test]
fn vdiscard_is_swallowed_under_iexten() {
    let _g = SERIAL.lock();
    let d = Termios::default_tty();
    let s = tty(d.c_lflag, d.c_iflag);
    feed(&s, "ab");
    s.push(CTRL_O);
    s.push('\n');
    assert_eq!(drain(&s), "ab\n");
    // Without IEXTEN it is ordinary input.
    let s = tty(d.c_lflag & !L_IEXTEN, d.c_iflag);
    feed(&s, "ab");
    s.push(CTRL_O);
    s.push('\n');
    assert_eq!(drain(&s), alloc::format!("ab{}\n", CTRL_O));
}

// ---- the outgoing escape-sequence sniffer ---------------------------

/// A VT of its own for the outgoing tests, because they drive the shared
/// `vt_stdin(vt)` rather than a private `Stdin`.
const VT_OUT: usize = 4;

fn drain_vt_out() -> String {
    let s = vt_stdin(VT_OUT);
    let mut out = Vec::new();
    while s.can_read() {
        out.push(s.pop());
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[test]
fn decckm_follows_smkx_and_rmkx() {
    let _g = SERIAL.lock();
    // `\E[?1h` / `\E[?1l` is how a shell switches the arrow keys between
    // application and normal mode; miss it and every arrow key sends the
    // wrong prefix.
    APP_CURSOR_KEYS.store(false, Ordering::SeqCst);
    tty_handle_outgoing(VT_OUT, b"\x1b[?1h");
    assert!(APP_CURSOR_KEYS.load(Ordering::SeqCst));
    tty_handle_outgoing(VT_OUT, b"\x1b[?1l");
    assert!(!APP_CURSOR_KEYS.load(Ordering::SeqCst));
    // Another private mode must not move it.
    APP_CURSOR_KEYS.store(true, Ordering::SeqCst);
    tty_handle_outgoing(VT_OUT, b"\x1b[?25l");
    assert!(APP_CURSOR_KEYS.load(Ordering::SeqCst));
    APP_CURSOR_KEYS.store(false, Ordering::SeqCst);
}

#[test]
fn a_device_status_report_is_answered_on_the_same_vt() {
    let _g = SERIAL.lock();
    let _ = drain_vt_out();
    tty_handle_outgoing(VT_OUT, b"\x1b[5n");
    assert_eq!(drain_vt_out(), "\x1b[0n");
    // Embedded in ordinary output, and answered once per write however
    // many times it appears.
    tty_handle_outgoing(VT_OUT, b"hola\x1b[5nadios\x1b[5n");
    assert_eq!(drain_vt_out(), "\x1b[0n");
    // Ordinary output alone is never answered.
    tty_handle_outgoing(VT_OUT, b"nada que ver");
    assert_eq!(drain_vt_out(), "");
}

#[test]
fn a_truncated_escape_sequence_is_ignored_not_misread() {
    let _g = SERIAL.lock();
    let _ = drain_vt_out();
    APP_CURSOR_KEYS.store(false, Ordering::SeqCst);
    // Each of these ends mid-sequence; the parser must run off none of
    // them, answer nothing and change nothing.
    for partial in [
        &b"\x1b"[..],
        &b"\x1b["[..],
        &b"\x1b[?"[..],
        &b"\x1b[?1"[..],
        &b"\x1b[5"[..],
    ] {
        tty_handle_outgoing(VT_OUT, partial);
    }
    tty_handle_outgoing(VT_OUT, b"");
    assert_eq!(drain_vt_out(), "");
    assert!(!APP_CURSOR_KEYS.load(Ordering::SeqCst));
}

// ---- the bypass -----------------------------------------------------

#[test]
fn push_bytes_bypasses_the_line_discipline_entirely() {
    let _g = SERIAL.lock();
    let s = cooked();
    let fg = foreground();
    // A TTY query response goes straight to the reader: no line assembly,
    // no signal handling, no echo -- even though this is cooked mode and
    // the payload contains an interrupt character.
    s.push_bytes(&[b'\x1b', b'[', b'0', b'n', 3]);
    assert_eq!(drain(&s), alloc::format!("\x1b[0n{}", CTRL_C));
    assert!(!interrupted(&fg));
}

// ---- the queue is bounded -------------------------------------------
//
// A console has no way to ask a keyboard to wait and no writer to hand a
// short count to, so all a bound can do at this end is stop storing. What
// it may never stop doing is *interpreting*: Ctrl-C is how a user rescues
// the program that stopped reading, which is the very thing that filled
// the queue.

#[test]
fn the_queue_stops_at_the_bound() {
    let _g = SERIAL.lock();
    let s = tty(ECHO, 0); // raw: every character becomes readable at once
    for _ in 0..(N_TTY_BUF_SIZE + 500) {
        s.push('x');
    }
    assert_eq!(s.buf.lock().len(), N_TTY_BUF_SIZE);
}

#[test]
fn a_query_a_program_asks_for_cannot_grow_the_queue_without_end() {
    // The one path here a program drives on its own, with no keyboard and
    // no privilege: `\x1b[5n` written to its **own stdout** makes the
    // kernel answer `\x1b[0n` into its stdin. A loop of those, never
    // reading, used to be an unprivileged process asking for every page
    // the kernel had.
    let _g = SERIAL.lock();
    let s = vt_stdin(VT);
    drain_bytes(&s);
    for _ in 0..N_TTY_BUF_SIZE {
        tty_handle_outgoing(VT, b"\x1b[5n");
    }
    assert_eq!(s.buf.lock().len(), N_TTY_BUF_SIZE);
    // And the answer is still a whole answer, not a bound cutting through
    // the middle of one.
    let got = drain_bytes(&s);
    assert_eq!(got.len(), N_TTY_BUF_SIZE);
    assert_eq!(&got[..4], b"\x1b[0n");
}

#[test]
fn a_line_that_fills_the_queue_can_still_be_erased() {
    let _g = SERIAL.lock();
    let s = cooked();
    for _ in 0..N_TTY_BUF_SIZE {
        s.push('x');
    }
    assert_eq!(s.canon_buf.lock().len(), N_TTY_BUF_SIZE);
    // Full, and the erase still gets through -- otherwise the terminal is
    // wedged with no way out but killing whatever holds it.
    s.push(DEL);
    assert_eq!(s.canon_buf.lock().len(), N_TTY_BUF_SIZE - 1);
    s.push('z');
    assert_eq!(s.canon_buf.lock().len(), N_TTY_BUF_SIZE);
    s.push(CTRL_U);
    assert!(s.canon_buf.lock().is_empty());
}

#[test]
fn a_line_that_fills_the_queue_still_commits() {
    // Linux never refuses the terminator of a line that is all the queue
    // holds: `n_tty_receive_buf_common` (`overflow = ldata->icanon &&
    // ldata->canon_head == tail`, then `ldata->read_head--`) lets each
    // byte past the bound take the place of the line's last one, so the
    // newline lands and the line is delivered, cut short. It used to be
    // dropped, and a 4 KiB line typed or pasted hung its reader.
    let _g = SERIAL.lock();
    let s = cooked();
    for _ in 0..N_TTY_BUF_SIZE {
        s.push('x');
    }
    s.push('y');
    assert_eq!(s.canon_buf.lock().len(), N_TTY_BUF_SIZE, "not grown");
    s.push('\n');
    assert!(s.can_read());
    assert!(s.canon_buf.lock().is_empty());
    let line = drain_bytes(&s);
    assert_eq!(line.len(), N_TTY_BUF_SIZE);
    assert_eq!(line.last(), Some(&b'\n'));
    assert!(line[..N_TTY_BUF_SIZE - 1].iter().all(|&b| b == b'x'));
}

#[test]
fn a_full_queue_still_answers_ctrl_c() {
    // With a line already waiting for a reader the rule's answer is
    // `Full`, which a PTY turns into a short write. A keyboard has nobody
    // to tell, so it keeps interpreting and only stops storing.
    let _g = SERIAL.lock();
    let s = cooked();
    let fg = foreground();
    feed(&s, "hecho\n");
    for _ in 0..N_TTY_BUF_SIZE {
        s.push('x');
    }
    assert_eq!(
        input_room(s.buf.lock().len(), editing_bytes(&s.canon_buf.lock()), true),
        InputRoom::Full
    );
    assert!(!interrupted(&fg));
    s.push(CTRL_C);
    assert!(interrupted(&fg));
}

#[test]
fn the_line_being_edited_is_measured_in_bytes_and_not_in_keystrokes() {
    // `canon_buf` holds characters, the bound is a buffer size, and on the
    // Spanish layout those are not the same count: `ñ` is two bytes, so it
    // fills the queue in half the keystrokes `x` needs.
    let _g = SERIAL.lock();
    let s = cooked();
    for _ in 0..(N_TTY_BUF_SIZE / 2) {
        s.push('ñ');
    }
    assert_eq!(s.canon_buf.lock().len(), N_TTY_BUF_SIZE / 2);
    assert_eq!(editing_bytes(&s.canon_buf.lock()), N_TTY_BUF_SIZE);
    // Full: the next character is dropped, in half the keystrokes.
    s.push('z');
    assert_eq!(s.canon_buf.lock().len(), N_TTY_BUF_SIZE / 2);
}

#[test]
fn room_comes_back_when_the_program_reads() {
    let _g = SERIAL.lock();
    let s = tty(ECHO, 0);
    for _ in 0..N_TTY_BUF_SIZE {
        s.push('x');
    }
    assert_eq!(s.buf.lock().len(), N_TTY_BUF_SIZE);
    for _ in 0..10 {
        s.pop();
    }
    for _ in 0..50 {
        s.push('y');
    }
    assert_eq!(s.buf.lock().len(), N_TTY_BUF_SIZE);
    // Exactly the room that was freed, and nothing the queue had before.
    let tail: Vec<u8> = s.buf.lock().iter().rev().take(10).copied().collect();
    assert_eq!(tail, vec![b'y'; 10]);
}

// ---- the output word, c_oflag ---------------------------------------
//
// What goes out is not observable here (`vt_console_write_str` is a no-op
// without the `graphic` feature), but the cursor is: it is per-VT state,
// and it is what `ONOCR` decides on. A wiring mistake shows up as a
// column that stops moving, or that moves for the program and not for the
// echo.

/// Install `bits` as this VT's output flags and put the cursor at zero.
fn oflag(bits: u32) -> Stdin {
    let s = cooked();
    tty_termios(VT).lock().c_oflag = bits;
    tty_column(VT).store(0, Ordering::Relaxed);
    s
}

fn column() -> usize {
    tty_column(VT).load(Ordering::Relaxed)
}

#[test]
fn program_output_moves_the_console_cursor() {
    let _g = SERIAL.lock();
    let _s = oflag(O_OPOST | O_ONLCR);
    tty_post_out(VT, b"hola");
    assert_eq!(column(), 4);
    // ONLCR takes it back to the start of the next line.
    tty_post_out(VT, b"\n");
    assert_eq!(column(), 0);
}

#[test]
fn the_cursor_carries_across_separate_writes() {
    // Not a local: the first byte of every write would look like column
    // zero, and ONOCR would swallow every carriage return on the machine.
    let _g = SERIAL.lock();
    let _s = oflag(O_OPOST | O_ONOCR);
    tty_post_out(VT, b"ab");
    tty_post_out(VT, b"cd");
    assert_eq!(column(), 4);
}

#[test]
fn a_raw_console_moves_no_cursor_at_all() {
    // With OPOST off not one bit of the word is consulted, the column
    // included -- which is right, because nothing is being translated.
    let _g = SERIAL.lock();
    let _s = oflag(0);
    tty_post_out(VT, b"hola");
    assert_eq!(column(), 0);
}

#[test]
fn the_echo_moves_the_same_cursor_as_the_program() {
    // One line on one screen. `__process_echoes` post-processes every byte
    // it puts out when OPOST is set (`drivers/tty/n_tty.c`), so the echo
    // has to count -- otherwise a terminal with ONOCR drops the carriage
    // return that ends a line the user typed.
    let _g = SERIAL.lock();
    let s = oflag(O_OPOST | O_ONOCR);
    s.echo_char('x');
    assert_eq!(column(), 1);
    s.echo_char('y');
    assert_eq!(column(), 2);
    // And the program's output continues from there.
    tty_post_out(VT, b"z");
    assert_eq!(column(), 3);
}

#[test]
fn a_tab_echoes_as_a_tab_and_not_as_caret_i() {
    // Linux's `echo_char` spells out the exception: `L_ECHOCTL && iscntrl(c)
    // && c != '\t'`. This end captioned the tab, which put `^I` on screen
    // where the user expected the cursor to move, and the live PTY -- the
    // same rule, written separately -- did not.
    let _g = SERIAL.lock();
    let s = oflag(O_OPOST);
    s.echo_char('\t');
    assert_eq!(
        column(),
        8,
        "a tab moves to the next stop, it is not two characters"
    );
}

#[test]
fn the_reprint_moves_to_a_fresh_line_with_one_newline_and_not_two() {
    // The one echo in this file that wrote its own carriage return, around
    // the rule that adds one. With ONLCR that was a redundant `\r`; with
    // `-onlcr` the return took the cursor to column zero on the line it was
    // already on, and with OCRNL it became a second newline, so the redraw
    // landed two lines down. Linux echoes the single `\n`
    // (`echo_char_raw('\n', ldata)` in `n_tty.c`), as every other label
    // here already did.
    let _g = SERIAL.lock();
    let s = oflag(O_OPOST | O_ONOCR);
    feed(&s, "ab");
    assert_eq!(column(), 2);
    s.push(CTRL_R);
    // `^R` is two columns, the newline moves down without returning, and
    // the redrawn `ab` is two more. A handwritten `\r` in the middle would
    // have reset the count.
    assert_eq!(
        column(),
        6,
        "the carriage return was not the echo's to send"
    );
}

#[test]
fn a_multi_byte_character_takes_one_column() {
    let _g = SERIAL.lock();
    let s = oflag(O_OPOST);
    tty_termios(VT).lock().c_iflag |= I_IUTF8;
    tty_column(VT).store(0, Ordering::Relaxed);
    s.echo_char('ñ');
    assert_eq!(column(), 1);
}

#[test]
fn a_staged_run_longer_than_the_buffer_still_comes_out_whole() {
    // `tty_post_out` flushes a fixed buffer in pieces, and may only do so
    // where a character ends. The column is what proves every byte was
    // accounted for across the flushes.
    let _g = SERIAL.lock();
    let _s = oflag(O_OPOST);
    let long = alloc::vec![b'x'; 1000];
    tty_post_out(VT, &long);
    assert_eq!(column(), 1000);
}

#[test]
fn a_run_of_multi_byte_characters_crosses_the_flush_boundary_intact() {
    let _g = SERIAL.lock();
    let _s = oflag(O_OPOST);
    tty_termios(VT).lock().c_iflag |= I_IUTF8;
    tty_column(VT).store(0, Ordering::Relaxed);
    let mut run = alloc::vec::Vec::new();
    for _ in 0..500 {
        run.extend_from_slice("ñ".as_bytes());
    }
    tty_post_out(VT, &run);
    assert_eq!(column(), 500, "500 characters, 1000 bytes, 500 columns");
}

/// Erasing a character walks the cursor back. The erase sequence used to
/// go out raw, so the column stayed where the typed character had left it
/// and every later `\t` in the program's own output expanded against a
/// count one too high -- and it never came back into line.
#[test]
fn an_erase_echo_moves_the_cursor_back() {
    let _g = SERIAL.lock();
    let s = oflag(O_OPOST);
    s.push('a');
    s.push('b');
    assert_eq!(column(), 2);
    // VERASE (0x7f by default) with ECHOE: back, blank, back.
    s.push('\x7f');
    assert_eq!(column(), 1, "the erase took the cursor back with it");
    s.push('\x7f');
    assert_eq!(column(), 0);
}

/// `VKILL` erases the whole line, so the cursor ends where the line began.
#[test]
fn a_kill_echo_takes_the_cursor_back_to_the_start_of_the_line() {
    let _g = SERIAL.lock();
    let s = oflag(O_OPOST);
    for c in "hola".chars() {
        s.push(c);
    }
    assert_eq!(column(), 4);
    // VKILL is Ctrl-U, and ECHOKE makes it rub the line out.
    tty_termios(VT).lock().c_lflag |= crate::fs::ioctl::L_ECHOKE | ECHOE;
    s.push('\x15');
    assert_eq!(column(), 0);
}

/// The `^C` label is two columns and a newline, and the newline is what
/// `ONLCR` acts on.
#[test]
fn the_interrupt_label_goes_through_the_output_rules() {
    let _g = SERIAL.lock();
    let s = oflag(O_OPOST | O_ONLCR);
    for c in "hola".chars() {
        s.push(c);
    }
    s.push(CTRL_C);
    assert_eq!(
        column(),
        0,
        "^C and a newline leave the cursor at the start"
    );
}

// ---- the gaps this tanda closed ----------------------------------------

/// Whether `thread` has been sent `signal` (and taken it).
fn signalled(thread: &Arc<Thread>, signal: crate::signal::Signal) -> bool {
    let mut lt = thread.lock_linux();
    let got = lt.signals.contains(signal);
    if got {
        lt.take_siginfo(signal);
    }
    got
}

/// `VWERASE` takes a TAB for a blank, like a space.
///
/// A tab is what separates words in anything indented, so a word erase that
/// does not know it rubs out the whole run back to the last space -- on a
/// shell line made of tab-separated arguments, every argument at once. Both
/// halves of the rule read the same two characters: the trailing blanks it
/// skips first, and the blank it stops at.
#[test]
fn word_erase_takes_a_tab_for_a_blank_like_a_space() {
    let _g = SERIAL.lock();
    let s = cooked();
    // A tab between the two words: the erase takes `dos` and stops at it.
    feed(&s, "uno\tdos");
    s.push(CTRL_W);
    assert_eq!(s.canon_buf.lock().iter().collect::<String>(), "uno\t");
    // And trailing tabs are skipped before the word, exactly like spaces.
    feed(&s, "dos\t\t");
    s.push(CTRL_W);
    assert_eq!(
        s.canon_buf.lock().iter().collect::<String>(),
        "uno\t",
        "the trailing tabs were not skipped before the word"
    );
    s.push('\n');
    assert_eq!(drain(&s), "uno\t\n");
}

/// A character that did not fit is not a character that ends a line.
///
/// With a line already waiting for a reader the rule's answer is `Full`, and
/// a `\n` that was not stored must not commit the line being edited: the
/// bytes go into a queue that is already at its bound, which is the bound
/// being lost at the one moment it is doing something. The commit is
/// `is_eol && stored` for that reason, and a `store_char` that claims to
/// have stored what it dropped is the same hole from the other side.
#[test]
fn a_line_whose_terminator_did_not_fit_is_not_delivered() {
    let _g = SERIAL.lock();
    let s = cooked();
    // Committed and unread, so the answer is `Full` and not `Process`.
    feed(&s, "hecho\n");
    let committed = s.buf.lock().len();
    assert_eq!(committed, 6);
    for _ in 0..(N_TTY_BUF_SIZE - committed) {
        s.push('x');
    }
    assert_eq!(
        input_room(s.buf.lock().len(), editing_bytes(&s.canon_buf.lock()), true),
        InputRoom::Full
    );
    s.push('\n');
    assert_eq!(
        s.buf.lock().len(),
        committed,
        "a line nobody had room for was delivered over the bound"
    );
}

/// A query answered into a full line cannot grow the queue either.
///
/// `push_bytes` is the kernel answering a `\x1b[5n` the program wrote to its
/// own stdout, so it has nobody to hand a short count to -- and the room it
/// has to measure includes the line the user is in the middle of typing.
/// Measuring only what is committed lets an answer land on top of a 4 KiB
/// line being edited.
#[test]
fn a_query_answered_over_a_full_line_cannot_grow_the_queue() {
    let _g = SERIAL.lock();
    let s = cooked();
    for _ in 0..N_TTY_BUF_SIZE {
        s.push('x');
    }
    assert!(s.buf.lock().is_empty(), "the line is still being edited");
    assert_eq!(editing_bytes(&s.canon_buf.lock()), N_TTY_BUF_SIZE);
    s.push_bytes(b"\x1b[0n");
    assert!(
        s.buf.lock().is_empty(),
        "the answer was stored on top of a full line"
    );
}

/// A quoted character joining the line being edited does not wake a reader.
///
/// `VLNEXT` in canonical mode puts the character in the LINE, which no
/// reader can have until its newline. Waking one there is a `read` told the
/// terminal is readable, finding nothing, and going round again: the busy
/// loop the raw path's wake is carefully kept out of.
#[test]
fn a_quoted_character_in_a_line_does_not_wake_a_reader() {
    let _g = SERIAL.lock();
    let s = cooked();
    s.eventbus.lock().clear(Event::READABLE);
    s.push(CTRL_V);
    s.push(CTRL_C);
    assert_eq!(
        s.canon_buf.lock().iter().collect::<String>(),
        "\u{3}",
        "the quoted Ctrl-C joined the line instead of signalling"
    );
    assert!(s.buf.lock().is_empty());
    assert!(
        !s.eventbus.lock().events().contains(Event::READABLE),
        "a reader was woken for a line it cannot have yet"
    );
    // In raw mode the same character IS readable, so there the wake stands.
    let r = tty(ECHO | crate::fs::ioctl::L_IEXTEN, 0);
    r.eventbus.lock().clear(Event::READABLE);
    r.push(CTRL_V);
    r.push(CTRL_C);
    assert!(r.eventbus.lock().events().contains(Event::READABLE));
}

/// A committed line wakes a reader, and an end-of-file does too.
///
/// It is the other half of the test above: the wake that must happen. A
/// `wake_readers` that marks the flag and never reaches the bus leaves every
/// parked reader waiting for the re-scan tick instead of the keystroke.
#[test]
fn a_committed_line_wakes_a_reader() {
    let _g = SERIAL.lock();
    let s = cooked();
    s.eventbus.lock().clear(Event::READABLE);
    feed(&s, "hola");
    assert!(
        !s.eventbus.lock().events().contains(Event::READABLE),
        "nothing is readable while the line is being edited"
    );
    s.push(CTRL_D);
    assert!(s.can_read(), "Ctrl-D commits the line without its newline");
    assert!(
        s.eventbus.lock().events().contains(Event::READABLE),
        "the committed line did not wake the reader waiting for it"
    );
}

/// Taking the last byte leaves the terminal NOT readable.
///
/// `poll` is level-reported, so a bus left `READABLE` over an empty queue is
/// a poller woken into a `read` that answers `EAGAIN`, for ever. And the
/// clear must not happen while bytes are still queued, which is the same
/// test the other way round.
#[test]
fn taking_the_last_byte_leaves_the_terminal_quiet() {
    let _g = SERIAL.lock();
    let s = tty(ECHO, 0); // raw: each byte readable at once
    s.push('a');
    s.push('b');
    assert!(s.eventbus.lock().events().contains(Event::READABLE));
    assert_eq!(s.pop(), b'a');
    assert!(
        s.eventbus.lock().events().contains(Event::READABLE),
        "the terminal went quiet with a byte still queued"
    );
    assert_eq!(s.pop(), b'b');
    assert!(
        !s.eventbus.lock().events().contains(Event::READABLE),
        "the terminal stayed readable with nothing left"
    );
}

/// Ctrl-\ and Ctrl-Z lift a Ctrl-S freeze, as Ctrl-C does.
///
/// A job-control signal has to reach a program that can then run, print or
/// die; left behind a frozen terminal it is blocked in `write` instead, and
/// the user who pressed Ctrl-Z sees nothing happen. All three characters
/// lift it, and only reading the first of them leaves the other two stuck.
#[test]
fn a_quit_and_a_suspend_lift_a_flow_control_freeze() {
    let _g = SERIAL.lock();
    for stopper in [CTRL_C, '\u{1c}', '\u{1a}'] {
        let s = cooked();
        let fg = foreground();
        s.push(CTRL_S);
        assert!(flow_stopped(), "the Ctrl-S froze the output");
        s.push(stopper);
        assert!(
            !flow_stopped(),
            "{:?} left the terminal frozen behind it",
            stopper
        );
        let _ = fg;
    }
}

/// Ctrl-\ sends `SIGQUIT` and Ctrl-Z sends `SIGTSTP`, each its own.
///
/// They are two different keys with two different jobs -- a core dump and a
/// stop -- and the group they go to is this terminal's foreground group.
/// Sending one for the other is Ctrl-Z killing the job it was meant to
/// suspend.
#[test]
fn a_quit_and_a_suspend_send_their_own_signal_to_the_group() {
    let _g = SERIAL.lock();
    let s = cooked();
    let fg = foreground();
    s.push('\u{1c}');
    assert!(
        signalled(&fg, crate::signal::Signal::SIGQUIT),
        "Ctrl-\\ did not send SIGQUIT"
    );
    assert!(
        !signalled(&fg, crate::signal::Signal::SIGTSTP),
        "Ctrl-\\ sent a stop as well"
    );
    s.push('\u{1a}');
    assert!(
        signalled(&fg, crate::signal::Signal::SIGTSTP),
        "Ctrl-Z did not send SIGTSTP"
    );
    assert!(!signalled(&fg, crate::signal::Signal::SIGQUIT));
}

/// A `^\` and a `^Z` label end with a newline, like `^C`.
///
/// The program is about to stop or to die, and whatever it had half-written
/// stays on the line unless the label ends it. The column is what says so:
/// a label without its newline leaves the cursor two along.
#[test]
fn a_quit_and_a_suspend_end_their_label_with_a_newline() {
    let _g = SERIAL.lock();
    for key in ['\u{1c}', '\u{1a}'] {
        let s = oflag(O_OPOST | O_ONLCR);
        let fg = foreground();
        feed(&s, "hola");
        assert_eq!(column(), 4);
        s.push(key);
        assert_eq!(
            column(),
            0,
            "{:?} left the cursor in the middle of the line",
            key
        );
        let _ = fg;
    }
}

/// `VKILL` with `ECHOK` and not `ECHOKE` echoes a newline, and with neither
/// echoes nothing.
///
/// The three answers are Linux's `kill_echo`: rub the line out, start a
/// fresh line, or say nothing at all. Swapping the last two is a terminal
/// that moves the cursor where the user asked for silence and stays put
/// where they asked for a new line.
#[test]
fn the_kill_echo_puts_the_cursor_where_each_mode_says() {
    let _g = SERIAL.lock();
    // ECHOK without ECHOKE: a bare newline.
    let s = oflag(O_OPOST | O_ONLCR);
    tty_termios(VT).lock().c_lflag &= !crate::fs::ioctl::L_ECHOKE;
    tty_termios(VT).lock().c_lflag |= crate::fs::ioctl::L_ECHOK;
    feed(&s, "hola");
    assert_eq!(column(), 4);
    s.push(CTRL_U);
    assert_eq!(column(), 0, "ECHOK did not start a fresh line");

    // Neither: nothing is echoed, so the cursor does not move.
    let q = oflag(O_OPOST | O_ONLCR);
    tty_termios(VT).lock().c_lflag &= !(crate::fs::ioctl::L_ECHOKE | crate::fs::ioctl::L_ECHOK);
    feed(&q, "hola");
    assert_eq!(column(), 4);
    q.push(CTRL_U);
    assert!(q.canon_buf.lock().is_empty(), "the line was still erased");
    assert_eq!(
        column(),
        4,
        "a terminal asked for silence moved the cursor anyway"
    );
}

/// The `^` of a `VLNEXT` parks the cursor ON it, with a backspace.
///
/// Linux echoes `^` and then a backspace so the quoted character lands where
/// the caret is, instead of after it. Without the backspace the caret stays
/// on the screen and the quoted character appears beside it.
#[test]
fn the_caret_of_a_quoted_character_parks_the_cursor_on_itself() {
    let _g = SERIAL.lock();
    let s = oflag(O_OPOST);
    feed(&s, "ab");
    assert_eq!(column(), 2);
    s.push(CTRL_V);
    assert_eq!(
        column(),
        2,
        "the caret was left on the screen with the cursor past it"
    );
}

/// `CSI 5 n` is answered and `CSI 6 n` is NOT.
///
/// A cursor position report injected here races ahead of the real terminal's
/// own answer over a serial line, and `/etc/profile`'s resize probe then
/// runs `stty rows 1 cols 1`: `nano` exits. Reading only the final `n`
/// answers every private report request there is.
#[test]
fn a_status_report_is_answered_and_a_cursor_report_is_not() {
    let _g = SERIAL.lock();
    let s = vt_stdin(VT);
    drain_bytes(&s);
    tty_handle_outgoing(VT, b"\x1b[5n");
    assert_eq!(
        drain_bytes(&s),
        b"\x1b[0n",
        "the status report went unanswered"
    );
    tty_handle_outgoing(VT, b"\x1b[6n");
    assert!(
        drain_bytes(&s).is_empty(),
        "a cursor position report was synthesised"
    );
}
