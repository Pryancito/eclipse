//! What a `read(2)` on a virtual terminal hands back, and when a reader
//! parked on one is allowed to wake up.
//!
//! The wait and the read have to give the SAME answer to the same queue:
//! `File::read` is `loop { read_at; on EAGAIN await the wait }`, so a wait
//! that says "ready" where the read says "not yet" is a CPU at full tilt
//! with nothing happening. Every figure here is one of those two answers.
//!
//! A `Stdin` of this module's own, on a VT of its own, so nothing is shared.

use super::*;
use lock::Mutex as TestMutex;

/// `Stdin::new` gives each test its own buffers, but the termios is a
/// per-VT global, so the tests share one VT and serialise on this.
static SERIAL: TestMutex<()> = TestMutex::new(());

/// A VT nobody else uses: 0 is active, 2, 3, 4, 5 and 6 belong to the other
/// modules.
const VT: usize = 1;

/// A terminal in raw mode with `VMIN`/`VTIME` as given, and an empty queue.
fn raw(vmin: u8, vtime: u8) -> Stdin {
    let mut t = Termios::default_tty();
    t.c_lflag &= !ICANON;
    t.c_cc[VMIN_CC] = vmin;
    t.c_cc[VTIME_CC] = vtime;
    *tty_termios(VT).lock() = t;
    Stdin::new(VT)
}

fn cooked() -> Stdin {
    *tty_termios(VT).lock() = Termios::default_tty();
    Stdin::new(VT)
}

fn feed(s: &Stdin, text: &str) {
    for c in text.chars() {
        s.push(c);
    }
}

// ---- the wait --------------------------------------------------------

/// With a `VTIME` running, a reader is not ready until the timer says so.
///
/// `min 0 time N` is the one combination that comes back with nothing, and
/// only once the N deciseconds are up. Treating `min 0` alone as "always
/// ready" makes `read` return `Ok(0)` at once -- which a program reads as
/// end of file, so `dd`, `read -t` and every serial probe written that way
/// stop before they have waited at all.
#[test]
fn a_timed_read_of_nothing_waits_for_its_timer() {
    let _alone = SERIAL.lock();
    let s = raw(0, 3);
    assert!(
        !s.read_ready(),
        "a read with a timer running was ready before it had waited"
    );
    // The timer has to be armed by somebody: the read on its way past, or
    // the wait itself. Expired, the reader is ready with nothing queued.
    s.vtime_deadline_ns.store(1, Ordering::Release);
    assert!(s.read_ready(), "the expired timer did not end the wait");

    // `min 0 time 0` IS always ready: that read never blocks.
    let poll_like = raw(0, 0);
    assert!(poll_like.read_ready());
}

/// A reader waiting for `VMIN` bytes needs `VMIN`, not `VMIN` plus one.
///
/// The number is the count the read left behind for the wait, already
/// lowered to what its buffer can take, and the comparison has to be the
/// read's own: one byte out of step is a `read` that answers with `VMIN`
/// bytes while the wait still calls the terminal not ready, so the two
/// disagree and the loop spins.
#[test]
fn a_reader_waiting_for_vmin_bytes_wakes_on_the_vmin_th() {
    let _alone = SERIAL.lock();
    let s = raw(4, 0);
    s.read_need.store(4, Ordering::Relaxed);
    feed(&s, "abc");
    assert!(!s.read_ready(), "three of four bytes is not ready");
    s.push('d');
    assert!(s.read_ready(), "the fourth byte did not end the wait");
}

/// A wait with no minimum at all still needs a byte.
///
/// `read_need` is 0 until a read has parked and left its number, and an
/// empty queue meeting a need of zero is "ready" -- a wait that ends at once
/// on a terminal nobody has typed at. The floor of one is what keeps it a
/// wait.
#[test]
fn a_wait_that_was_told_no_minimum_still_waits_for_a_byte() {
    let _alone = SERIAL.lock();
    let s = raw(1, 0);
    s.read_need.store(0, Ordering::Relaxed);
    assert!(
        !s.read_ready(),
        "an empty terminal was ready for a reader that had asked for nothing"
    );
    s.push('a');
    assert!(s.read_ready());
}

/// A pending end-of-file ends the wait, in canonical mode above all.
///
/// Canonical mode asks `can_read()`, and a Ctrl-D on an empty line queues
/// no byte at all: without the end-of-file test first, a shell that was sent
/// `exit` parks in `read` with its end of file in hand and never answers.
#[test]
fn a_pending_end_of_file_ends_the_wait() {
    let _alone = SERIAL.lock();
    let s = cooked();
    s.push('\u{4}');
    assert!(s.eof_pending.load(Ordering::Acquire), "arrange failed");
    assert!(!s.can_read(), "and it queued no byte");
    assert!(
        s.read_ready(),
        "a reader was left parked on an end of file it already had"
    );
}

/// `poll(2)` reports a terminal with a timer running as readable, where the
/// wait does not.
///
/// Linux's `n_tty_poll` asks for `TIME_CHAR ? 0 : MIN_CHAR` bytes: with a
/// timer, the read is going to come back shortly whatever is queued, so the
/// terminal counts as readable. Dropping the timer half leaves a `select`
/// on a `min 1 time 1` terminal -- which is how `screen` and `minicom` set
/// one up -- blocked in `poll` while the read behind it would have returned.
#[test]
fn poll_reports_a_timed_terminal_readable_and_the_wait_does_not() {
    let _alone = SERIAL.lock();
    let s = raw(1, 3);
    assert!(
        s.poll_ready(),
        "poll called a terminal with a timer running unreadable"
    );
    assert!(
        !s.read_ready(),
        "and the blocking wait must not say the same, or it spins"
    );
    // No timer and a minimum: neither of them is ready.
    let q = raw(1, 0);
    assert!(!q.poll_ready());
    assert!(!q.read_ready());
    // No minimum: both are.
    let r = raw(0, 0);
    assert!(r.poll_ready());
    assert!(r.read_ready());
}

/// `VTIME` is counted in deciseconds, as `termios(3)` says.
///
/// Nothing measured the unit: every test of the timer arms it and expires it
/// by hand, which works whatever a decisecond is worth. A tenth of it turns
/// `min 0 time 10` -- a second of patience -- into a tenth of one, and the
/// program reads an empty buffer as end of file.
#[test]
fn a_vtime_is_counted_in_deciseconds() {
    let _alone = SERIAL.lock();
    let s = raw(0, 3);
    let termios = *tty_termios(VT).lock();
    let before = kernel_hal::timer::timer_now().as_nanos() as u64;
    s.arm_vtime(&termios, 0);
    let after = kernel_hal::timer::timer_now().as_nanos() as u64;
    let deadline = s.vtime_deadline_ns.load(Ordering::Acquire);
    assert!(
        deadline >= before + 300_000_000 && deadline <= after + 300_000_000,
        "three deciseconds is 300 ms: {} is not in {}..{}",
        deadline,
        before + 300_000_000,
        after + 300_000_000
    );
}

// ---- the read --------------------------------------------------------

/// A canonical read takes the end-of-file that is waiting and answers 0.
///
/// `Ok(0)` is what a shell reads as `exit`. Leaving the flag set means the
/// read answers `EAGAIN` instead and the shell goes back to sleep -- a
/// terminal that never answers `exit`.
#[test]
fn a_read_takes_the_end_of_file_that_is_waiting() {
    let _alone = SERIAL.lock();
    let s = cooked();
    s.push('\u{4}');
    let mut buf = [0u8; 8];
    assert_eq!(
        s.read_at(0, &mut buf),
        Ok(0),
        "the end of file was not taken"
    );
    assert_eq!(
        s.read_at(0, &mut buf),
        Err(FsError::Again),
        "and it is gone once it is taken"
    );
}

/// A canonical read stops at the newline; a raw one does not.
///
/// One line per `read` is the whole of canonical mode. A raw read that stops
/// at a newline hands a shell in `-icanon` its input a line at a time, which
/// is what `read -n` and every full-screen program were put in raw mode to
/// get away from.
#[test]
fn a_raw_read_does_not_stop_at_a_newline() {
    let _alone = SERIAL.lock();
    let s = raw(1, 0);
    feed(&s, "ab\ncd");
    let mut buf = [0u8; 16];
    assert_eq!(s.read_at(0, &mut buf), Ok(5));
    assert_eq!(&buf[..5], b"ab\ncd", "the raw read stopped at the newline");

    // And the canonical one does stop there, with the rest left behind.
    let q = cooked();
    feed(&q, "ab\ncd\n");
    assert_eq!(q.read_at(0, &mut buf), Ok(3));
    assert_eq!(&buf[..3], b"ab\n");
    assert_eq!(q.read_at(0, &mut buf), Ok(3));
    assert_eq!(&buf[..3], b"cd\n");
}

/// A read takes at most what `VMIN`/`VTIME` allows, and not the whole
/// buffer.
///
/// The rule's answer is a count, and handing the buffer length instead
/// empties a queue a `min 2` read was told to leave alone.
#[test]
fn a_raw_read_takes_what_the_rule_says_and_not_the_whole_buffer() {
    let _alone = SERIAL.lock();
    let s = raw(2, 0);
    feed(&s, "abcd");
    let mut buf = [0u8; 2];
    assert_eq!(s.read_at(0, &mut buf), Ok(2));
    assert_eq!(&buf[..2], b"ab");
    assert_eq!(s.buf.lock().len(), 2, "the rest was taken as well");
}

/// A read that comes back with nothing CLEARS the timer it waited on.
///
/// The deadline is one per terminal and it is "no timer armed" when zero, so
/// a deadline left behind from the read that just gave up is already in the
/// past for the next one: `arm_vtime` sees a non-zero value, leaves it
/// alone, and the following read returns `Ok(0)` at once -- an end of file,
/// for ever, on a terminal nobody has typed at.
#[test]
fn a_read_that_times_out_clears_the_timer_behind_it() {
    let _alone = SERIAL.lock();
    let s = raw(0, 3);
    s.vtime_deadline_ns.store(1, Ordering::Release);
    let mut buf = [0u8; 8];
    assert_eq!(
        s.read_at(0, &mut buf),
        Ok(0),
        "the expired timer ends the read"
    );
    assert_eq!(
        s.vtime_deadline_ns.load(Ordering::Acquire),
        0,
        "the read left its expired deadline behind"
    );
    // And a read that DID take something clears it too.
    s.vtime_deadline_ns.store(1, Ordering::Release);
    feed(&s, "a");
    assert_eq!(s.read_at(0, &mut buf), Ok(1));
    assert_eq!(s.vtime_deadline_ns.load(Ordering::Acquire), 0);
}

/// A read that parks leaves behind the count the wait is to look for.
///
/// The wait sees the queue but not the reader's buffer, so the number has to
/// come from the read. Without it the wait looks for one byte and wakes a
/// `min 4` read on the first -- which answers `EAGAIN` and parks again: the
/// spin `read_ready` exists to avoid.
#[test]
fn a_read_that_parks_leaves_the_count_the_wait_looks_for() {
    let _alone = SERIAL.lock();
    let s = raw(4, 0);
    s.read_need.store(0, Ordering::Relaxed);
    let mut buf = [0u8; 16];
    assert_eq!(s.read_at(0, &mut buf), Err(FsError::Again));
    assert_eq!(
        s.read_need.load(Ordering::Relaxed),
        4,
        "the read parked without saying what it was waiting for"
    );
    // Lowered to what the buffer can take: a `min 4` read into two bytes
    // waits for two, or it waits for a fourth byte it could not hand over.
    let mut small = [0u8; 2];
    s.read_need.store(0, Ordering::Relaxed);
    assert_eq!(s.read_at(0, &mut small), Err(FsError::Again));
    assert_eq!(s.read_need.load(Ordering::Relaxed), 2);
}

// ---- the inode ---------------------------------------------------------

/// A VT node is major 4, minor `vt + 1`: `/dev/tty1` is VT 0.
///
/// It is what `ttyname()` reads back, and `stat("/dev/tty1")` has to agree
/// with `fstat` on fd 0 or a shell cannot name its own terminal. The two
/// ends of one VT -- its stdin and its stdout -- carry the same pair for the
/// same reason.
#[test]
fn a_vt_node_is_major_four_minor_vt_plus_one() {
    let _alone = SERIAL.lock();
    for vt in [0usize, 1, 6] {
        let sin = Stdin::new(vt);
        let md = sin.metadata().unwrap();
        assert_eq!(md.rdev, make_rdev(4, vt + 1), "/dev/tty{}", vt + 1);
        assert_eq!(md.type_, FileType::CharDevice);
        let sout = Stdout { vt };
        assert_eq!(sout.metadata().unwrap().rdev, md.rdev, "the two ends agree");
        assert_eq!(sout.metadata().unwrap().inode, md.inode);
    }
}

/// A write to either end of a frozen console is a write that has to wait.
///
/// The syscall dispatcher asks this before the write, so the spin inside
/// `tty_write_out` finds nothing to wait for. It is asked of the file the
/// program is writing to, and a program writes to its STDOUT: answering
/// `false` for a `Stdout` puts the wait back in the spin, which is a whole
/// CPU at 100% for as long as the user leaves the terminal frozen.
#[test]
fn either_end_of_a_frozen_console_is_a_write_that_waits() {
    let _alone = SERIAL.lock();
    let sin = Stdin::new(VT);
    let sout = Stdout { vt: VT };
    TTY_STATES[VT].flow_stopped.store(true, Ordering::Relaxed);
    assert!(console_output_stopped(&sin));
    assert!(
        console_output_stopped(&sout),
        "a write to stdout did not count as held by the Ctrl-S"
    );
    TTY_STATES[VT].flow_stopped.store(false, Ordering::Relaxed);
    assert!(!console_output_stopped(&sin));
    assert!(!console_output_stopped(&sout));
    // Anything that is not a VT terminal is never held: a `CurrentVtTty`
    // hands out its inner `Stdin`, so this is asked of a node that is
    // neither.
    TTY_STATES[VT].flow_stopped.store(true, Ordering::Relaxed);
    assert!(
        !console_output_stopped(&NotATerminal),
        "something that is not a terminal was held by a terminal's Ctrl-S"
    );
    TTY_STATES[VT].flow_stopped.store(false, Ordering::Relaxed);
}

/// A binary file written to a console does not panic the kernel.
///
/// `tty_post_out` stages its output in a 256-byte array and flushes it where
/// a character ends; a continuation byte is not a control byte, so
/// `output_char` hands it back as itself and "a character ends here" says
/// no. Eight orphan continuation bytes in a row -- `cat` on any binary file,
/// or on `/dev/urandom` -- walked the index from 248 to 256 and off the end
/// of the array: a kernel panic in the console write path, from an
/// unprivileged `write(1, ...)`.
#[test]
fn a_run_of_orphan_continuation_bytes_does_not_run_off_the_staging_buffer() {
    let _alone = SERIAL.lock();
    tty_termios(VT).lock().c_oflag = O_OPOST | O_ONLCR;
    tty_column(VT).store(0, Ordering::Relaxed);
    // Every length around the boundary, so the run lands at each offset the
    // staging buffer could flush at.
    for lead in 240..=260usize {
        let mut data = alloc::vec![b'a'; lead];
        data.extend_from_slice(&[0x80u8; 16]);
        tty_post_out(VT, &data);
    }
    // And a `\n` under ONLCR is two bytes of the budget, so the same walk
    // with the one rule that can overshoot by more than one.
    for lead in 250..=258usize {
        let mut data = alloc::vec![b'\n'; lead];
        data.extend_from_slice(&[0x80u8; 16]);
        tty_post_out(VT, &data);
    }
}

/// An inode that is not a terminal at all, for the question above.
struct NotATerminal;

impl INode for NotATerminal {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        Ok(buf.len())
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: true,
            error: false,
            hangup: false,
        })
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}
