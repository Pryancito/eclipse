//! Pseudo-terminals (PTYs).
//!
//! A PTY is a bidirectional pipe with a TTY line discipline in the middle. The
//! *master* end is handed out by opening `/dev/ptmx`; the matching *slave*
//! appears as `/dev/pts/N` and behaves like a real terminal for the program
//! running on it (a shell). Terminal emulators such as xterm drive the master:
//! they write the user's keystrokes into it and read back the program's output
//! (plus the echoed input) to paint the window.
//!
//! Data flow:
//! - master write → input line discipline (cooking, signals, echo) → slave read
//! - slave write  → output processing (ONLCR) → master read
//! - echo produced while cooking input is written to the *master* read side, so
//!   the emulator shows what was typed.

use super::ioctl::*;
use crate::signal::Signal;
use crate::sync::{Event, EventBus};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use core::any::Any;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use core::task::{Context, Poll};
use core::time::Duration;
use kernel_hal::console::ConsoleWinSize;
use kernel_hal::user::{UserInPtr, UserOutPtr};
use lazy_static::lazy_static;
use lock::Mutex;
use rcore_fs::vfs::*;

/// A user pointer an ioctl was handed, read or written as `copy_from_user`
/// and `copy_to_user` do: `EFAULT` when it is not the caller's memory, never
/// a dereference of whatever address the caller chose.
fn user_copy<T>(r: core::result::Result<T, kernel_hal::user::Error>) -> Result<T> {
    r.map_err(|_| FsError::BadAddress)
}

pub mod devpts;

// termios c_iflag bits
/// How often a blocking read of a pty wakes up just to ask whether it should
/// still be waiting. Same figure and same reasoning as every other
/// interruptible wait in this kernel (`event_bus`, `semaphore`, `msgqueue`,
/// `flock`): a ceiling on how late a `kill` can be, not on how fast a byte
/// arrives.
const PTY_INTERRUPT_CHECK_TICK_MS: u64 = 100;

const IXON: u32 = 0x0400;
const IXANY: u32 = 0x0800;
// termios c_lflag bits
const ISIG: u32 = 0x0001;
const ICANON: u32 = 0x0002;
const ECHO: u32 = 0x0008;
const ECHOE: u32 = 0x0010;
const ECHONL: u32 = 0x0040;
const NOFLSH: u32 = 0x0080;
const ECHOCTL: u32 = 0x0200;
const IEXTEN: u32 = 0x8000;
// c_cc indices
const VINTR: usize = 0;
const VQUIT: usize = 1;
const VERASE: usize = 2;
const VKILL: usize = 3;
const VEOF: usize = 4;
const VSTART: usize = 8;
const VSTOP: usize = 9;
const VSUSP: usize = 10;
const VEOL: usize = 11;
const VREPRINT: usize = 12;
const VDISCARD: usize = 13;
const VWERASE: usize = 14;
const VLNEXT: usize = 15;
const VEOL2: usize = 16;

/// Mutable, lock-protected state shared by a master/slave pair.
struct PtyInner {
    /// Bytes the master wrote that the line discipline has not taken yet,
    /// for want of room (the tty flip buffer): taken as the slave reads.
    pending: VecDeque<u8>,
    /// Bytes available to the slave's `read` (cooked input from the master).
    input: VecDeque<u8>,
    /// Canonical-mode line being assembled before it is committed to `input`.
    canon: VecDeque<u8>,
    /// `VLNEXT` latch: the next input byte is taken verbatim. Persisted here (not
    /// a loop-local) so Ctrl-V and its quoted char may arrive in separate writes.
    lnext: bool,
    /// Virtual modem control lines (`TIOCM_*`) reported by `TIOCMGET`. A PTY has
    /// no real lines; this just remembers what a program set via `TIOCMSET`.
    modem: i32,
    /// Software flow control (IXON): when set by a `VSTOP` (Ctrl-S) from the
    /// master, program output is held in `output` until a `VSTART` (Ctrl-Q).
    stopped: bool,
    /// Canonical VEOF on an empty line: next slave read returns EOF (0) once.
    eof_pending: bool,
    /// How many bytes have ever been taken off the front of `input`, so a
    /// position in it can be named independently of what is still queued: the
    /// back of the queue is at `input_consumed + input.len()`.
    input_consumed: usize,
    /// Where a VEOF cut a canonical line short, as positions in the sequence
    /// `input_consumed` counts. Linux keeps the same thing as an `EOF` bit in
    /// the line discipline's `read_flags` bitmap, and `n_tty_read` stops there
    /// exactly as it stops on a newline.
    ///
    /// Without it a line committed by VEOF -- which carries no terminator --
    /// ran straight into the next one: `printf 'abc'; ^D; printf 'def\n'` came
    /// back from a single `read` as `abcdef\n`, so a program reading a line at
    /// a time (every prompt, every `read` builtin) saw the two joined. The
    /// marks cost nothing when nobody presses Ctrl-D: the queue stays empty.
    eof_marks: VecDeque<usize>,
    /// Bytes available to the master's `read` (program output + echoed input).
    output: VecDeque<u8>,
    /// Where the cursor sits on the master's line. One counter for program
    /// output and echo alike, because they land on one screen: `ONOCR` is
    /// defined in terms of it and `ONLRET` exists to keep it honest. See
    /// [`Termios::output_char`].
    out_column: usize,
    termios: Termios,
    winsize: ConsoleWinSize,
    /// `TIOCPKT` packet mode on the master (`tty->ctrl.packet`): every
    /// master `read` then starts with one status byte, `TIOCPKT_DATA` (0)
    /// before program output or a lone set of `TIOCPKT_*` flags.
    packet: bool,
    /// The `TIOCPKT_*` events not yet reported to a packet-mode master (the
    /// slave's `ctrl.pktstatus`). Only gathered while `packet` is on.
    pktstatus: u8,
}

impl PtyInner {
    /// Record a packet-mode event for the master, as `pty_stop`, `pty_start`,
    /// `pty_flush_buffer` and `n_tty_packet_mode_flush` do: set `set`, drop
    /// `clear`. Returns whether the master must be woken (packet mode is on).
    fn pkt_event(&mut self, set: u8, clear: u8) -> bool {
        if !self.packet {
            return false;
        }
        self.pktstatus = (self.pktstatus & !clear) | set;
        true
    }

    /// `pty_set_termios`: a packet-mode master hears whether the slave now
    /// does `^S`/`^Q` flow control itself (`TIOCPKT_DOSTOP`) or not
    /// (`TIOCPKT_NOSTOP`), so a remote-login client knows whether to handle
    /// those keys locally. Returns whether the master must be woken.
    fn set_termios(&mut self, t: Termios) -> bool {
        let flow =
            |t: &Termios| t.c_iflag & IXON != 0 && t.c_cc[VSTOP] == 0o23 && t.c_cc[VSTART] == 0o21;
        let (old, new) = (flow(&self.termios), flow(&t));
        // Out of canonical mode, the line being edited is input like any
        // other (`n_tty_set_termios` makes it readable at once).
        if self.termios.c_lflag & ICANON != 0 && t.c_lflag & ICANON == 0 {
            while let Some(b) = self.canon.pop_front() {
                self.input.push_back(b);
            }
        }
        self.termios = t;
        if old == new {
            return false;
        }
        let bit = if new { TIOCPKT_DOSTOP } else { TIOCPKT_NOSTOP };
        self.pkt_event(bit, TIOCPKT_DOSTOP | TIOCPKT_NOSTOP)
    }

    /// Throw away everything on the way in, as `n_tty_flush_buffer` does: the
    /// committed bytes, the line still being assembled, a VEOF waiting to be
    /// reported, and the line marks that went with them. The four moved
    /// together at every one of the four call sites already; keeping the
    /// counter honest is what made it worth a name, because a flush leaves
    /// positions behind that no byte will ever occupy.
    fn flush_input(&mut self) {
        self.pending.clear();
        self.input_consumed += self.input.len();
        self.input.clear();
        self.canon.clear();
        self.eof_pending = false;
        self.eof_marks.clear();
    }
}

/// How many bytes written to a master may wait for the line discipline
/// (the pty's flip buffer, `tty_buffer_set_limit`).
const PTY_FLIP_CAP: usize = 64 * 1024;

/// One pseudo-terminal pair.
pub struct Pty {
    id: u32,
    inner: Mutex<PtyInner>,
    /// Held by whoever feeds the line discipline from `pending`, so the
    /// bytes go in in the order they were written.
    feed: Mutex<()>,
    /// Readable-on-master signalling (output non-empty, or slave hung up).
    master_bus: Arc<Mutex<EventBus>>,
    /// Readable-on-slave signalling (input non-empty, or master closed).
    slave_bus: Arc<Mutex<EventBus>>,
    /// Foreground process group of the terminal (for signal delivery).
    fg_pgrp: AtomicI32,
    /// The session this pty is the controlling terminal of (`tty->ctrl.session`),
    /// 0 for none. See [`super::ctty`].
    session: super::ctty::Owner,
    /// Double-Ctrl-C arm: first VINTR for a pgrp stores it here; a second
    /// VINTR for the same pgrp escalates to SIGKILL (see
    /// [`crate::process::interrupt_or_force_pgrp`]).
    ctrl_c_armed_pgid: AtomicI32,
    /// Number of currently-open slave fds.
    slave_open: AtomicI32,
    /// Set once the slave has been opened at least once; the master only reports
    /// EOF after the slave was opened and then fully closed.
    slave_ever_open: AtomicBool,
    /// The master fd has been closed: the slave then sees EOF.
    master_closed: AtomicBool,
    /// `TIOCSPTLCK` flag: set when `/dev/ptmx` makes the pair, as Linux sets
    /// `TTY_PTY_LOCK`; while it is set the slave does not open (`EIO`, as
    /// `pty_open` answers) until `unlockpt(3)` clears it. `TIOCGPTLCK` reads it.
    locked: AtomicBool,
    /// Non-canonical `VTIME`: the monotonic deadline (ns) the slave read in
    /// progress is waiting on. Zero means no timer is running.
    vtime_deadline_ns: AtomicU64,
    /// Non-canonical `VMIN`: how many queued bytes would end the slave read
    /// that parked, already lowered to what its buffer can take. The thing
    /// that wakes the reader sees the queue but not the buffer, so the read
    /// leaves the number behind for it.
    slave_need: AtomicUsize,
    /// Who `/dev/pts/N` belongs to, and its mode.
    owner: Mutex<devpts::Owner>,
}

impl Pty {
    /// The pty number, the `N` of `/dev/pts/N`.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The session this pty is the controlling terminal of; for [`super::ctty`].
    pub(super) fn session_cell(&self) -> &super::ctty::Owner {
        &self.session
    }

    /// The foreground process group, 0 for none.
    pub fn fg_pgrp(&self) -> i32 {
        self.fg_pgrp.load(Ordering::Relaxed)
    }

    /// Make `pgid` the foreground group, and disarm a pending second Ctrl-C
    /// if the group changed, as `TIOCSPGRP` does.
    pub fn set_fg_pgrp(&self, pgid: i32) {
        let old = self.fg_pgrp.swap(pgid, Ordering::Relaxed);
        if old != pgid {
            crate::process::clear_interrupt_arm(&self.ctrl_c_armed_pgid);
        }
    }

    fn wake_master(&self) {
        self.master_bus.lock().set(Event::READABLE);
    }
    fn wake_slave(&self) {
        self.slave_bus.lock().set(Event::READABLE);
    }

    /// Latch `READABLE` on the slave's bus exactly when the slave is
    /// readable, after something that may or may not have made it so (a
    /// `tcsetattr`, which moves a half-typed line to the reader when it
    /// leaves canonical mode, and otherwise changes nothing a reader sees).
    ///
    /// The latch is a level: a `poll(POLLIN)` that subscribes while it is set
    /// is woken at once. Setting it on an empty queue -- what every
    /// `tcsetattr` did -- woke the poll, the poll found nothing to read and
    /// subscribed again, was woken again at once, and so on until a byte came
    /// in and its read cleared the latch. Every line editor sets the terminal
    /// raw before it waits for the first key (busybox ash, readline), so an
    /// idle shell in a terminal spun a CPU at its prompt, and typing stopped
    /// it. Linux wakes `read_wait` on `TCSETS` too, but its `n_tty_poll`
    /// looks at the queue instead of a latch.
    fn announce_slave_readable(&self) {
        if self.slave_readable() {
            self.wake_slave();
        } else {
            self.slave_bus.lock().clear(Event::READABLE);
        }
    }

    /// Every slave that was opened has been closed again: the master's
    /// `TTY_OTHER_CLOSED`. A master whose slave was never opened is not hung
    /// up here (Linux already answers `EIO` then; this kernel keeps waiting).
    fn slave_hung_up(&self) -> bool {
        self.slave_ever_open.load(Ordering::Relaxed) && self.slave_open.load(Ordering::Relaxed) <= 0
    }

    /// Master read side is satisfiable now (data ready, or hangup → `EIO`).
    fn master_readable(&self) -> bool {
        self.master_has_input() || self.slave_hung_up()
    }

    /// Whether the master has a byte (or a packet status) to read.
    fn master_has_input(&self) -> bool {
        let inner = self.inner.lock();
        // A packet-mode status byte is readable even while output is held.
        if inner.packet && inner.pktstatus != 0 {
            return true;
        }
        // Output paused by flow control (Ctrl-S) is withheld from the master.
        !inner.stopped && !inner.output.is_empty()
    }

    /// Slave read side is satisfiable now (data ready, or master closed → EOF).
    ///
    /// This is `poll(2)`'s answer, and deliberately not the blocking read's:
    /// `poll` reports a terminal readable as soon as one byte is queued,
    /// whatever `VMIN` says, while the read itself may still have to wait for
    /// more. See [`Pty::slave_read_ready`].
    fn slave_readable(&self) -> bool {
        let inner = self.inner.lock();
        !inner.input.is_empty() || inner.eof_pending || self.master_closed.load(Ordering::Relaxed)
    }

    /// Whether a write to the master would store anything.
    ///
    /// `poll(2)` promising POLLOUT on a queue that cannot take a byte is how a
    /// writer that polls before it writes becomes a spin, so this has to give
    /// the same answer as [`Pty::master_write`] -- including the case where
    /// the queue is full and the discipline keeps taking bytes anyway.
    fn master_writable(&self) -> bool {
        self.inner.lock().pending.len() < PTY_FLIP_CAP
    }

    /// Whether a write to the slave would store anything.
    fn slave_writable(&self) -> bool {
        self.inner.lock().output.len() < TTY_OUTPUT_CAP
    }

    /// Whether the *blocking* slave read parked in [`Pty::slave_read`] can now
    /// make progress.
    ///
    /// `File::read` is `loop { read_at; on EAGAIN await async_poll }`, so this
    /// and `slave_read` have to give the same answer to the same queue. Wiring
    /// the wait to `slave_readable` instead would spin the CPU between the
    /// first byte and the `VMIN`th: `read_at` says not yet, the wait says
    /// ready, round again with nothing changed.
    fn slave_read_ready(&self) -> bool {
        let inner = self.inner.lock();
        if inner.eof_pending || self.master_closed.load(Ordering::Relaxed) {
            return true;
        }
        if inner.termios.canonical() {
            return !inner.input.is_empty();
        }
        if inner.input.len() >= self.slave_need.load(Ordering::Relaxed).max(1) {
            return true;
        }
        drop(inner);
        // Short of the count, only the VTIME timer can end this wait. It is
        // only ever armed where returning on it is allowed, so reaching it is
        // enough on its own.
        self.vtime_expired()
    }

    /// True when the `VTIME` timer armed for the slave read in progress has
    /// run out.
    fn vtime_expired(&self) -> bool {
        let dl = self.vtime_deadline_ns.load(Ordering::Acquire);
        dl != 0 && kernel_hal::timer::timer_now().as_nanos() as u64 >= dl
    }

    /// Start the `VTIME` timer for a slave read that is about to wait, if it
    /// asked for one and has not started it already.
    ///
    /// With `VMIN > 0` the timer measures the gap *between* bytes, so it does
    /// not start until the first one is in. Starting it at the read would turn
    /// every `min 1 time N` program — the ordinary terminal setting — into one
    /// that comes back empty on an idle terminal, which a reader reads as end
    /// of file.
    fn arm_vtime(&self, termios: &Termios, queued: usize) {
        if termios.vtime() == 0 || (termios.vmin() > 0 && queued == 0) {
            return;
        }
        if self.vtime_deadline_ns.load(Ordering::Acquire) != 0 {
            return;
        }
        let now = kernel_hal::timer::timer_now().as_nanos() as u64;
        // VTIME is in deciseconds.
        let deadline = now.saturating_add((termios.vtime() as u64) * 100_000_000);
        self.vtime_deadline_ns.store(deadline, Ordering::Release);
    }

    /// Stop the `VTIME` timer: the read it belonged to is over.
    fn clear_vtime(&self) {
        self.vtime_deadline_ns.store(0, Ordering::Release);
    }

    /// Feed bytes written to the master through the input line discipline.
    ///
    /// Returns how many of `data` were taken, which may be fewer than were
    /// offered: the input queue is bounded, and a short write is how the
    /// writer is told to stop.
    fn master_write(&self, data: &[u8]) -> usize {
        let _feeding = self.feed.lock();
        let queued: Option<alloc::vec::Vec<u8>> = {
            let mut inner = self.inner.lock();
            (!inner.pending.is_empty()).then(|| {
                let mut all: alloc::vec::Vec<u8> = inner.pending.drain(..).collect();
                all.extend_from_slice(data);
                all
            })
        };
        let before = queued.as_ref().map_or(0, |q| q.len() - data.len());
        let bytes = queued.as_deref().unwrap_or(data);
        let done = self.receive(bytes);
        // What the discipline did not take waits, as far as there is room:
        // the bytes that waited before come first, so they always fit.
        let keep = (bytes.len() - done).min(PTY_FLIP_CAP.max(before));
        if keep > 0 {
            let mut inner = self.inner.lock();
            inner
                .pending
                .extend(bytes[done..done + keep].iter().copied());
        }
        (done + keep).saturating_sub(before)
    }

    /// Feed the line discipline what `pending` holds, now that it may have
    /// room: after a read of the slave or a change of mode.
    fn feed_pending(&self) {
        if self.inner.lock().pending.is_empty() {
            return;
        }
        self.master_write(&[]);
    }

    /// The line discipline's receive (`n_tty_receive_buf`): how many of
    /// `data` it took before its buffer was full.
    fn receive(&self, data: &[u8]) -> usize {
        let mut consumed = data.len();
        let mut wake_slave = false;
        let mut wake_master = false;
        let mut clear_master_readable = false;
        let mut clear_slave_readable = false;
        let mut signals: alloc::vec::Vec<Signal> = alloc::vec::Vec::new();
        {
            let mut inner = self.inner.lock();
            let iflag = inner.termios.c_iflag;
            let lflag = inner.termios.c_lflag;
            let cc = inner.termios.c_cc;
            let kill_echo = inner.termios.kill_echo();
            let utf8 = inner.termios.utf8_input();
            // Copies, not borrows: `inner` is a guard, so two field borrows of
            // it in one expression are two borrows of the guard.
            let termios = inner.termios;
            let mut out_col = inner.out_column;
            for (i, &b) in data.iter().enumerate() {
                // Room for one more? The rule is shared with the console and
                // with `fs/devfs/pty.rs`, so it lives in `ioctl.rs`. Both
                // queues here are bytes already, which is the unit it wants.
                let overflow =
                    match input_room(inner.input.len(), inner.canon.len(), lflag & ICANON != 0) {
                        InputRoom::Store => false,
                        InputRoom::Process => true,
                        // This end *has* a writer to answer, so it answers.
                        InputRoom::Full => {
                            consumed = i;
                            break;
                        }
                    };
                // What the byte becomes on the way in: `ISTRIP`, `IUCLC`,
                // then the CR/NL rules, in that order. The block used to be
                // here, again in the console and again in `fs/devfs/pty.rs`,
                // and none of the three had `ISTRIP` or `IUCLC`; it is one
                // question per input byte, so it is answered in `ioctl.rs`.
                let c = match termios.input_char(b) {
                    Some(c) => c,
                    None => continue,
                };

                // Literal-next (VLNEXT, Ctrl-V): the previous byte armed it, so
                // insert this one verbatim, skipping signal/edit interpretation.
                if inner.lnext {
                    inner.lnext = false;
                    if lflag & ICANON != 0 {
                        if overflow {
                            // `InputRoom::Process`: the last byte gives way.
                            inner.canon.pop_back();
                        }
                        inner.canon.push_back(c);
                        if echo_byte(&mut inner.output, c, &termios, &mut out_col) {
                            wake_master = true;
                        }
                    } else {
                        inner.input.push_back(c);
                        if echo_byte(&mut inner.output, c, &termios, &mut out_col) {
                            wake_master = true;
                        }
                        wake_slave = true;
                    }
                    continue;
                }

                // Software flow control (IXON): VSTOP (Ctrl-S) holds program
                // output bound for the master; VSTART (Ctrl-Q) releases it. With
                // IXANY, any byte releases. These control bytes are consumed.
                // `cc[X] == 0` means VDISABLE — do not match.
                if iflag & IXON != 0 {
                    if cc[VSTOP] != 0 && c == cc[VSTOP] {
                        if !inner.stopped && inner.pkt_event(TIOCPKT_STOP, TIOCPKT_START) {
                            wake_master = true;
                        }
                        inner.stopped = true;
                        clear_master_readable = true;
                        continue;
                    }
                    if cc[VSTART] != 0 && c == cc[VSTART] {
                        if inner.stopped {
                            inner.stopped = false;
                            if inner.pkt_event(TIOCPKT_START, TIOCPKT_STOP) {
                                wake_master = true;
                            }
                            if !inner.output.is_empty() {
                                wake_master = true;
                            }
                        }
                        continue;
                    }
                    if iflag & IXANY != 0 && inner.stopped {
                        inner.stopped = false;
                        if inner.pkt_event(TIOCPKT_START, TIOCPKT_STOP) {
                            wake_master = true;
                        }
                        if !inner.output.is_empty() {
                            wake_master = true;
                        }
                    }
                }

                // Discard (VDISCARD, Ctrl-O): no separate output queue to flush,
                // so just consume the byte under IEXTEN.
                if lflag & IEXTEN != 0 && cc[VDISCARD] != 0 && c == cc[VDISCARD] {
                    continue;
                }

                // Signal-generating characters.
                if lflag & ISIG != 0 {
                    // Ctrl-C: first press → SIGINT; second for the same pgrp →
                    // SIGKILL so a hung job can be torn down without closing
                    // the terminal emulator (foot, etc.).
                    if cc[VINTR] != 0 && c == cc[VINTR] {
                        if lflag & NOFLSH == 0 {
                            inner.flush_input();
                            clear_slave_readable = true;
                            // `isig` flushes through `n_tty_flush_buffer`,
                            // which tells a packet-mode master.
                            if inner.pkt_event(TIOCPKT_FLUSHREAD, 0) {
                                wake_master = true;
                            }
                        }
                        if inner.stopped {
                            inner.stopped = false;
                            inner.pkt_event(TIOCPKT_START, TIOCPKT_STOP);
                            wake_master = true;
                        }
                        let pgid = self.fg_pgrp.load(Ordering::Relaxed);
                        // Decided here, sent after `inner` is dropped, like
                        // the Ctrl-\ and Ctrl-Z below: a send walks the job
                        // tree and takes the targets' own locks, and this one
                        // went out from under the terminal's.
                        let sent =
                            crate::process::interrupt_escalation(pgid, &self.ctrl_c_armed_pgid);
                        signals.push(sent);
                        if lflag & ECHO != 0 {
                            let label: &[u8] = if sent == Signal::SIGKILL {
                                b"^C (killed)"
                            } else {
                                b"^C"
                            };
                            out_post(&mut inner.output, &termios, &mut out_col, label);
                            out_post(&mut inner.output, &termios, &mut out_col, b"\n");
                            wake_master = true;
                        }
                        continue;
                    }
                    let sig = if cc[VQUIT] != 0 && c == cc[VQUIT] {
                        Some((Signal::SIGQUIT, "^\\"))
                    } else if cc[VSUSP] != 0 && c == cc[VSUSP] {
                        Some((Signal::SIGTSTP, "^Z"))
                    } else {
                        None
                    };
                    if let Some((signal, label)) = sig {
                        if lflag & NOFLSH == 0 {
                            inner.flush_input();
                            clear_slave_readable = true;
                            // `isig` flushes through `n_tty_flush_buffer`,
                            // which tells a packet-mode master.
                            if inner.pkt_event(TIOCPKT_FLUSHREAD, 0) {
                                wake_master = true;
                            }
                        }
                        // Resume any output frozen by Ctrl-S so the signalled
                        // program isn't left blocked behind a stopped terminal.
                        if inner.stopped {
                            inner.stopped = false;
                            inner.pkt_event(TIOCPKT_START, TIOCPKT_STOP);
                            wake_master = true;
                        }
                        if lflag & ECHO != 0 {
                            out_post(&mut inner.output, &termios, &mut out_col, label.as_bytes());
                            out_post(&mut inner.output, &termios, &mut out_col, b"\n");
                            wake_master = true;
                        }
                        signals.push(signal);
                        continue;
                    }
                }

                if lflag & ICANON != 0 {
                    let iexten = lflag & IEXTEN != 0;
                    if iexten && cc[VWERASE] != 0 && c == cc[VWERASE] {
                        // Word erase: drop trailing blanks, then the word.
                        // ECHO alone gates it: with `stty -echo` nothing at all
                        // may reach the terminal (see VERASE below).
                        //
                        // One rubout per column, so the bytes that only
                        // continue a character do not each ask for one.
                        let echo = lflag & ECHO != 0;
                        let rub = |inner: &mut PtyInner, col: &mut usize, wake: &mut bool| {
                            let b = match inner.canon.pop_back() {
                                Some(b) => b,
                                None => return,
                            };
                            if echo && !(utf8 && utf8_continuation(b)) {
                                out_post(&mut inner.output, &termios, col, b"\x08 \x08");
                                *wake = true;
                            }
                        };
                        while matches!(inner.canon.back(), Some(&b' ') | Some(&b'\t')) {
                            rub(&mut inner, &mut out_col, &mut wake_master);
                        }
                        while let Some(&b) = inner.canon.back() {
                            if b == b' ' || b == b'\t' {
                                break;
                            }
                            rub(&mut inner, &mut out_col, &mut wake_master);
                        }
                    } else if iexten && cc[VREPRINT] != 0 && c == cc[VREPRINT] {
                        // Reprint the pending line on a fresh line.
                        if lflag & ECHO != 0 {
                            if lflag & ECHOCTL != 0 {
                                out_post(&mut inner.output, &termios, &mut out_col, b"^R");
                            }
                            out_post(&mut inner.output, &termios, &mut out_col, b"\n");
                            let pending: alloc::vec::Vec<u8> =
                                inner.canon.iter().copied().collect();
                            for b in pending {
                                echo_byte(&mut inner.output, b, &termios, &mut out_col);
                            }
                            wake_master = true;
                        }
                    } else if iexten && cc[VLNEXT] != 0 && c == cc[VLNEXT] {
                        inner.lnext = true;
                        if lflag & ECHO != 0 && lflag & ECHOCTL != 0 {
                            out_post(&mut inner.output, &termios, &mut out_col, b"^\x08");
                            wake_master = true;
                        }
                    } else if cc[VERASE] != 0 && c == cc[VERASE] {
                        // ECHO decides WHETHER to echo, ECHOE only decides HOW.
                        // Testing `ECHO | ECHOE` made a backspace visible under
                        // `stty -echo` -- ECHOE stays set in the default termios,
                        // so a password prompt echoed a rubout for every
                        // correction, painting over the prompt and telling an
                        // onlooker the secret was being edited. Linux's n_tty
                        // and this kernel's own console (`stdio.rs`) both gate
                        // on ECHO first.
                        //
                        // And it takes a *character*, not a byte. The line is
                        // kept as bytes, so under IUTF8 a `ñ` is two of them
                        // and taking one leaves half a character behind, which
                        // the program then reads as a byte that cannot be
                        // decoded. One rubout either way: however many bytes
                        // spell the character, it stands in one column.
                        let n = if utf8 {
                            let tail: alloc::vec::Vec<u8> = inner.canon.iter().copied().collect();
                            utf8_erase_len(&tail)
                        } else {
                            usize::from(!inner.canon.is_empty())
                        };
                        for _ in 0..n {
                            inner.canon.pop_back();
                        }
                        if n > 0 && lflag & ECHO != 0 {
                            if lflag & ECHOE != 0 {
                                out_post(&mut inner.output, &termios, &mut out_col, b"\x08 \x08");
                            } else {
                                out_post(&mut inner.output, &termios, &mut out_col, &[cc[VERASE]]);
                            }
                            wake_master = true;
                        }
                    } else if cc[VKILL] != 0 && c == cc[VKILL] {
                        let n = if utf8 {
                            inner
                                .canon
                                .iter()
                                .filter(|&&b| !utf8_continuation(b))
                                .count()
                        } else {
                            inner.canon.len()
                        };
                        inner.canon.clear();
                        // ECHOKE rubs the line out, ECHOK leaves it on screen
                        // and moves to the next one, neither shows anything.
                        // This end always rubbed out, which is the answer to a
                        // flag the cooked default does not even set: ECHOK is
                        // on there and ECHOKE is off, so the stock Ctrl-U is a
                        // newline. The console's discipline has had the three
                        // cases since it was written.
                        match kill_echo {
                            KillEcho::Rubout => {
                                // One per column, not per byte.
                                for _ in 0..n {
                                    out_post(
                                        &mut inner.output,
                                        &termios,
                                        &mut out_col,
                                        b"\x08 \x08",
                                    );
                                }
                                wake_master = true;
                            }
                            KillEcho::Newline => {
                                out_post(&mut inner.output, &termios, &mut out_col, b"\n");
                                wake_master = true;
                            }
                            KillEcho::Nothing => {}
                        }
                    } else if cc[VEOF] != 0 && c == cc[VEOF] {
                        // Commit the pending line without a newline; an empty
                        // line signals end-of-file to the reader (eof_pending).
                        let had_data = !inner.canon.is_empty();
                        while let Some(ch) = inner.canon.pop_front() {
                            inner.input.push_back(ch);
                        }
                        if had_data {
                            // The line ends here although no terminator does,
                            // so the mark is what tells the reader to stop.
                            let end = inner.input_consumed + inner.input.len();
                            inner.eof_marks.push_back(end);
                            wake_slave = true;
                        } else {
                            inner.eof_pending = true;
                            wake_slave = true;
                        }
                    } else {
                        // Overflowing (`InputRoom::Process`), the byte takes
                        // the place of the line's last one, as Linux's
                        // `read_head--` does: the line stops growing, and its
                        // newline still lands and ends it.
                        if overflow {
                            inner.canon.pop_back();
                        }
                        inner.canon.push_back(c);
                        if echo_byte(&mut inner.output, c, &termios, &mut out_col) {
                            wake_master = true;
                        }
                        // Commit the line on newline or a configured EOL delimiter.
                        let is_eol = c == b'\n'
                            || (cc[VEOL] != 0 && c == cc[VEOL])
                            || (cc[VEOL2] != 0 && c == cc[VEOL2]);
                        if is_eol {
                            while let Some(ch) = inner.canon.pop_front() {
                                inner.input.push_back(ch);
                            }
                            wake_slave = true;
                        }
                    }
                } else {
                    inner.input.push_back(c);
                    if echo_byte(&mut inner.output, c, &termios, &mut out_col) {
                        wake_master = true;
                    }
                    wake_slave = true;
                }
            }
            inner.out_column = out_col;
        }
        // Clear latched READABLE before waking: a later VSTART in the same
        // write may re-arm the master bus after a VSTOP cleared it.
        if clear_master_readable && !self.master_readable() {
            self.master_bus.lock().clear(Event::READABLE);
        }
        if clear_slave_readable && !self.slave_readable() {
            self.slave_bus.lock().clear(Event::READABLE);
        }
        if wake_master {
            self.wake_master();
        }
        if wake_slave {
            self.wake_slave();
        }
        let pgrp = self.fg_pgrp.load(Ordering::Relaxed);
        if pgrp > 0 {
            // Terminal-generated signals go to the whole foreground process
            // GROUP, not just its leader — otherwise Ctrl-C reaches only the
            // shell (or only the pipeline leader) and the running job survives.
            for signal in signals {
                let _ = crate::process::send_signal_to_pgrp(pgrp as usize, signal);
            }
        }
        consumed
    }

    /// Program output written to the slave, post-processed for the master.
    ///
    /// Returns how much was taken. Short when the master is not keeping up:
    /// see [`TTY_OUTPUT_CAP`].
    fn slave_write(&self, data: &[u8]) -> usize {
        if data.is_empty() {
            return 0;
        }
        let mut n = 0;
        let mut sent = false;
        {
            let mut inner = self.inner.lock();
            let termios = inner.termios;
            let mut out_col = inner.out_column;
            for &b in data {
                // Under ONLCR a `\n` leaves as `\r\n`: two bytes of the
                // budget, and never split across the cap. A `\r` left alone at
                // the end of the queue is not the line ending the program on
                // the other side is waiting for.
                //
                // `Posted::Nothing` is not a failure: the rule swallowed the
                // byte (`ONOCR` on a carriage return at column zero), so it is
                // consumed. Counting it as a short write would have the writer
                // offer the same byte again for ever.
                match out_post(&mut inner.output, &termios, &mut out_col, &[b]) {
                    Posted::Full => break,
                    Posted::Sent => sent = true,
                    Posted::Nothing => {}
                }
                n += 1;
            }
            inner.out_column = out_col;
        }
        // Not `n > 0`: a write of nothing but swallowed carriage returns is
        // consumed in full and puts not one byte in front of the master.
        if sent {
            self.wake_master();
        }
        n
    }

    fn master_read(&self, buf: &mut [u8]) -> Result<usize> {
        let mut inner = self.inner.lock();
        // Packet mode (`TIOCPKT`): a pending status is a read of its own, one
        // byte, ahead of any data and of a hang-up (`n_tty_read` looks at
        // `pktstatus` first). An empty buffer takes nothing, status included.
        if inner.packet && inner.pktstatus != 0 && !buf.is_empty() {
            buf[0] = core::mem::take(&mut inner.pktstatus);
            let empty = inner.stopped || inner.output.is_empty();
            drop(inner);
            if empty && !self.slave_hung_up() {
                self.master_bus.lock().clear(Event::READABLE);
            }
            return Ok(1);
        }
        // While stopped by flow control (Ctrl-S), hold output back from the
        // master, but still surface EOF if the slave has hung up.
        if inner.output.is_empty() || inner.stopped {
            drop(inner);
            if self.slave_hung_up() {
                // `n_tty_read` on the master: once the other side is closed
                // and nothing is left, the answer is `EIO`, not end of file.
                // Terminal emulators and `script` take either as "the child
                // is gone"; a caller that tells them apart expects `EIO`.
                return Err(FsError::DeviceError);
            }
            return Err(FsError::Again);
        }
        let mut n = 0;
        // Packet mode: data comes behind a `TIOCPKT_DATA` byte.
        if inner.packet && !buf.is_empty() {
            buf[0] = TIOCPKT_DATA;
            n = 1;
        }
        while n < buf.len() {
            match inner.output.pop_front() {
                Some(b) => {
                    buf[n] = b;
                    n += 1;
                }
                None => break,
            }
        }
        if inner.output.is_empty() {
            drop(inner);
            self.master_bus.lock().clear(Event::READABLE);
        }
        Ok(n)
    }

    fn slave_read(&self, buf: &mut [u8]) -> Result<usize> {
        let mut inner = self.inner.lock();
        let canon = inner.termios.canonical();
        if inner.input.is_empty() {
            if inner.eof_pending {
                inner.eof_pending = false;
                self.clear_vtime();
                drop(inner);
                if !self.slave_readable() {
                    self.slave_bus.lock().clear(Event::READABLE);
                }
                return Ok(0); // VEOF on empty line → EOF
            }
            if self.master_closed.load(Ordering::Relaxed) {
                self.clear_vtime();
                drop(inner);
                return Ok(0); // master closed → EOF
            }
        }
        // Non-canonical mode: VMIN and VTIME say when a read is over, not
        // whether the queue happens to be empty. Without them a `min 0` read —
        // which POSIX says comes back at once, with nothing if there is
        // nothing — waited for a byte that may never be typed.
        // A hang-up or a pending EOF ends the wait whatever VMIN says: no more
        // input is coming, so holding bytes back for a count that can never be
        // reached would strand them. `slave_read_ready` says the same, and the
        // two have to agree.
        let hungup = inner.eof_pending || self.master_closed.load(Ordering::Relaxed);
        let limit = if canon || hungup {
            buf.len()
        } else {
            let queued = inner.input.len();
            match inner
                .termios
                .noncanon_read(queued, buf.len(), self.vtime_expired())
            {
                TtyRead::Take(n) => n,
                TtyRead::Now => {
                    self.clear_vtime();
                    drop(inner);
                    return Ok(0);
                }
                TtyRead::Wait => {
                    self.slave_need
                        .store(inner.termios.noncanon_need(buf.len()), Ordering::Relaxed);
                    self.arm_vtime(&inner.termios, queued);
                    drop(inner);
                    return Err(FsError::Again);
                }
            }
        };
        if inner.input.is_empty() {
            // Canonical mode only: non-canonical never reaches here empty.
            drop(inner);
            return Err(FsError::Again);
        }
        self.clear_vtime();
        let mut n = 0;
        while n < limit {
            // A VEOF boundary ends this read as a newline would (`n_tty_read`
            // stops on either). Reaching it with nothing read yet means the
            // last read already stopped here, so the mark is spent and this
            // read carries on into the line behind it.
            if inner.eof_marks.front() == Some(&inner.input_consumed) {
                inner.eof_marks.pop_front();
                if n > 0 {
                    break;
                }
            }
            match inner.input.pop_front() {
                Some(b) => {
                    inner.input_consumed += 1;
                    buf[n] = b;
                    n += 1;
                    if canon && b == b'\n' {
                        break;
                    }
                }
                None => break,
            }
        }
        drop(inner);
        // Room in the line discipline: take what waits behind it.
        self.feed_pending();
        let inner = self.inner.lock();
        if inner.input.is_empty() && !inner.eof_pending {
            drop(inner);
            if !self.master_closed.load(Ordering::Relaxed) {
                self.slave_bus.lock().clear(Event::READABLE);
            }
        }
        Ok(n)
    }

    /// Shared ioctl handling for both ends. `is_master` selects the queue a
    /// count ioctl (`FIONREAD`/`TIOCOUTQ`) reports on.
    fn ioctl(&self, cmd: u32, data: usize, is_master: bool) -> Result<usize> {
        match cmd as usize {
            // The pair's number and lock are the master's requests
            // (`pty_unix98_ioctl`); the slave's ops have neither, so they are
            // `ENOTTY` there.
            TIOCGPTN | TIOCSPTLCK | TIOCGPTLCK if !is_master => Err(FsError::NotSupported),
            // Packet mode is the master's too (`pty_unix98_ioctl`); the slave
            // has no `ioctl` op for it, so `ENOTTY`.
            TIOCPKT | TIOCGPKT if !is_master => Err(FsError::NotSupported),
            // `pty_set_pktmode`: turning it on starts with no stale status.
            // VTE (gnome-terminal, xfce4-terminal...) sets it on every pty it
            // opens and gives up on `ENOTTY` ("Failed to open PTY").
            TIOCPKT => {
                let want = user_copy(UserInPtr::<i32>::from(data).read())? != 0;
                let mut inner = self.inner.lock();
                if want && !inner.packet {
                    inner.pktstatus = 0;
                }
                inner.packet = want;
                Ok(0)
            }
            TIOCGPKT => {
                let v = self.inner.lock().packet as i32;
                user_copy(UserOutPtr::<i32>::from(data).write(v))?;
                Ok(0)
            }
            TIOCGPTN => {
                let v: u32 = self.id;
                user_copy(UserOutPtr::<u32>::from(data).write(v))?;
                Ok(0)
            }
            TIOCSPTLCK => {
                let lock = user_copy(UserInPtr::<i32>::from(data).read())?;
                self.locked.store(lock != 0, Ordering::Relaxed);
                Ok(0)
            }
            // `tcdrain(3)` is `TCSBRK` with 1: output reaches the master's
            // queue as it is written, so there is nothing to wait for. A break
            // (0, `TCSBRKP`, `TIOCSBRK`/`TIOCCBRK`) has no line to go on: a pty
            // has no `break_ctl`, and `send_break` answers 0 then.
            TCSBRK | TCSBRKP | TIOCSBRK | TIOCCBRK => Ok(0),
            // `tcflow(3)`, the action by value (`n_tty_ioctl_helper`).
            // `TCOOFF`/`TCOON` hold and release this end's output, as Ctrl-S
            // and Ctrl-Q do on the slave; `TCIOFF`/`TCION` send the STOP or
            // START character to the other end; anything else is `EINVAL`.
            TCXONC => {
                const TCOOFF: usize = 0;
                const TCOON: usize = 1;
                const TCIOFF: usize = 2;
                const TCION: usize = 3;
                if !matches!(data, TCOOFF | TCOON | TCIOFF | TCION) {
                    return Err(FsError::InvalidParam);
                }
                // The master's own output is the slave's input, which is
                // never held here; only the slave's flow has a state.
                if is_master {
                    return Ok(0);
                }
                let mut inner = self.inner.lock();
                let mut wake = false;
                match data {
                    TCOOFF => {
                        let pkt = !inner.stopped && inner.pkt_event(TIOCPKT_STOP, TIOCPKT_START);
                        inner.stopped = true;
                        drop(inner);
                        if pkt {
                            self.wake_master();
                        } else if !self.master_readable() {
                            self.master_bus.lock().clear(Event::READABLE);
                        }
                        return Ok(0);
                    }
                    TCOON => {
                        if inner.stopped {
                            inner.stopped = false;
                            wake = !inner.output.is_empty()
                                | inner.pkt_event(TIOCPKT_START, TIOCPKT_STOP);
                        }
                    }
                    _ => {
                        let cc = inner.termios.c_cc;
                        let c = cc[if data == TCIOFF { VSTOP } else { VSTART }];
                        // `__DISABLED_CHAR`: nothing is sent.
                        if c != 0 && out_extend(&mut inner.output, &[c]) {
                            wake = !inner.stopped;
                        }
                    }
                }
                drop(inner);
                if wake {
                    self.wake_master();
                }
                Ok(0)
            }
            TIOCGPTLCK => {
                let v = self.locked.load(Ordering::Relaxed) as i32;
                user_copy(UserOutPtr::<i32>::from(data).write(v))?;
                Ok(0)
            }
            TCGETS => {
                let v: Termios = self.inner.lock().termios;
                user_copy(UserOutPtr::<Termios>::from(data).write(v))?;
                Ok(0)
            }
            TCGETS2 => {
                let t = self.inner.lock().termios;
                let v: Termios2 = t.into();
                user_copy(UserOutPtr::<Termios2>::from(data).write(v))?;
                Ok(0)
            }
            TCSETS | TCSETSW => {
                let t = user_copy(UserInPtr::<Termios>::from(data).read())?;
                if self.inner.lock().set_termios(t) {
                    self.wake_master();
                }
                // A switch of mode moves the line to the reader, and makes
                // room for what waits.
                self.feed_pending();
                self.announce_slave_readable();
                Ok(0)
            }
            TCSETS2 | TCSETSW2 => {
                let t2 = user_copy(UserInPtr::<Termios2>::from(data).read())?;
                if self.inner.lock().set_termios(t2.into()) {
                    self.wake_master();
                }
                // A switch of mode moves the line to the reader, and makes
                // room for what waits.
                self.feed_pending();
                self.announce_slave_readable();
                Ok(0)
            }
            TCSETSF => {
                // Set attributes and flush the input queue (Linux TCSETSF).
                let t = user_copy(UserInPtr::<Termios>::from(data).read())?;
                let pkt = {
                    let mut inner = self.inner.lock();
                    let flow = inner.set_termios(t);
                    inner.flush_input();
                    flow | inner.pkt_event(TIOCPKT_FLUSHREAD, 0)
                };
                if pkt {
                    self.wake_master();
                }
                // Not `input.is_empty()`, which is always true a line above:
                // the slave is ALSO readable when the master has closed, and
                // that readability is an EOF nobody else will re-announce.
                // Clearing it here left a program that had done its last
                // `tcsetattr(TCSAFLUSH)` -- which is what every line editor
                // does on the way out, and what `stty sane` is -- polling a
                // hung-up terminal that never reported ready again.
                if !self.slave_readable() {
                    self.slave_bus.lock().clear(Event::READABLE);
                }
                Ok(0)
            }
            TCSETSF2 => {
                let t2 = user_copy(UserInPtr::<Termios2>::from(data).read())?;
                let pkt = {
                    let mut inner = self.inner.lock();
                    let flow = inner.set_termios(t2.into());
                    inner.flush_input();
                    flow | inner.pkt_event(TIOCPKT_FLUSHREAD, 0)
                };
                if pkt {
                    self.wake_master();
                }
                if !self.slave_readable() {
                    self.slave_bus.lock().clear(Event::READABLE);
                }
                Ok(0)
            }
            TIOCGWINSZ => {
                let v: ConsoleWinSize = self.inner.lock().winsize;
                user_copy(UserOutPtr::<ConsoleWinSize>::from(data).write(v))?;
                Ok(0)
            }
            TIOCSWINSZ => {
                let ws = user_copy(UserInPtr::<ConsoleWinSize>::from(data).read())?;
                let changed = {
                    let mut inner = self.inner.lock();
                    let old = inner.winsize;
                    inner.winsize = ws;
                    old.ws_row != ws.ws_row
                        || old.ws_col != ws.ws_col
                        || old.ws_xpixel != ws.ws_xpixel
                        || old.ws_ypixel != ws.ws_ypixel
                };
                // Notify the foreground group that the window changed — but only
                // when it actually CHANGED, like Linux (`tty_do_resize`). foot
                // re-sends TIOCSWINSZ on every surface configure event, and an
                // unconditional signal per call lands a SIGWINCH storm on the
                // shell exactly while it prints its first prompt and arms line
                // editing: the redraws left the cursor a line below the prompt
                // and wedged the pending read.
                if changed {
                    let pgrp = self.fg_pgrp.load(Ordering::Relaxed);
                    if pgrp > 0 {
                        let _ =
                            crate::process::send_signal_to_pgrp(pgrp as usize, Signal::SIGWINCH);
                    }
                }
                Ok(0)
            }
            TIOCGPGRP => {
                let mut pgid = self.fg_pgrp.load(Ordering::Relaxed);
                if pgid == 0 {
                    // No foreground group recorded yet: report the CALLER's own
                    // pgrp, not a made-up constant. busybox ash's job-control
                    // init loops `killpg(0, SIGTTIN)` until tcgetpgrp() ==
                    // getpgrp(), so any other answer leaves the shell stopped
                    // before its first prompt (same fallback stdio's VT ioctl
                    // uses). This matters for xterm: it acquires the pty as
                    // ctty IMPLICITLY (setsid + first slave open, Linux
                    // `tty_open` semantics) without ever issuing TIOCSCTTY, so
                    // the explicit seeding in the syscall layer never fires —
                    // unlike foot/alacritty, whose login_tty() does. Since the
                    // controlling terminal is recorded (`ctty::on_open`), that
                    // implicit acquisition seeds the group too, so this only
                    // still matters with `tty.ctty=0` or after a hangup.
                    use zircon_object::object::KernelObject;
                    if let Some(arc) = kernel_hal::thread::get_current_thread() {
                        if let Ok(thread) = arc.downcast::<zircon_object::task::Thread>() {
                            pgid = crate::process::get_process_pgid(thread.proc().id()).unwrap_or(0)
                                as i32;
                        }
                    }
                }
                if pgid == 0 {
                    pgid = 1;
                }
                let v: i32 = pgid;
                user_copy(UserOutPtr::<i32>::from(data).write(v))?;
                Ok(0)
            }
            TIOCSPGRP => {
                let pgid = user_copy(UserInPtr::<i32>::from(data).read())?;
                let old = self.fg_pgrp.swap(pgid, Ordering::Relaxed);
                if old != pgid {
                    crate::process::clear_interrupt_arm(&self.ctrl_c_armed_pgid);
                }
                Ok(0)
            }
            // `tcflush(3)`: throw away what is queued and not yet read or
            // written. Answering `Ok(0)` and discarding nothing is a failure
            // nobody attributes to the kernel: `getpass(3)`, sudo, ssh and
            // every other password prompt call `tcflush(fd, TCIFLUSH)` first
            // precisely so that what was typed ahead does NOT land in the
            // password read -- and with the no-op it did, on a terminal with
            // echo off, so the typist never saw where it went. `stty`,
            // readline and screen flush for the same reason.
            //
            // The queue selector arrives BY VALUE (the ioctl takes an int, not
            // a pointer), so `data` IS the selector, and a selector outside the
            // three is `EINVAL` (`tty_perform_flush`'s `default:`).
            //
            // The queues are this end's, as `tty_perform_flush` works on the
            // tty it was called on and as `FIONREAD` below already reads them:
            // the master reads program output and writes keystrokes, the slave
            // the other way round.
            TCFLSH => {
                const TCIFLUSH: usize = 0;
                const TCOFLUSH: usize = 1;
                const TCIOFLUSH: usize = 2;
                let (read_side, write_side) = match data {
                    TCIFLUSH => (true, false),
                    TCOFLUSH => (false, true),
                    TCIOFLUSH => (true, true),
                    _ => return Err(FsError::InvalidParam),
                };
                let flush_input = if is_master { write_side } else { read_side };
                let flush_output = if is_master { read_side } else { write_side };
                let mut pkt = false;
                {
                    let mut inner = self.inner.lock();
                    if flush_input {
                        // The line being assembled goes with the bytes already
                        // committed (`n_tty_flush_buffer` resets both), and so
                        // does a VEOF waiting to be reported: it belongs to a
                        // line nobody will ever read now.
                        inner.flush_input();
                    }
                    if flush_output {
                        inner.output.clear();
                    }
                    // A packet-mode master hears of the slave's flushes
                    // (`n_tty_packet_mode_flush`, `pty_flush_buffer`); the
                    // master's own flushes of its queues are not news to it.
                    if !is_master {
                        let bits = if flush_input { TIOCPKT_FLUSHREAD } else { 0 }
                            | if flush_output { TIOCPKT_FLUSHWRITE } else { 0 };
                        pkt = inner.pkt_event(bits, 0);
                    }
                }
                if pkt {
                    self.wake_master();
                }
                if flush_input && !self.slave_readable() {
                    self.slave_bus.lock().clear(Event::READABLE);
                }
                if flush_output && !self.master_readable() {
                    self.master_bus.lock().clear(Event::READABLE);
                }
                Ok(0)
            }
            TIOCSCTTY | TIOCNOTTY => Ok(0),
            // Bytes readable at this end: the master reads program output, the
            // slave reads cooked input.
            FIONREAD => {
                // Counted with the lock held, written with it let go: a
                // write to user memory can fault, and the fault can wait on a
                // served disk, and `inner` is an interrupts-off spin lock.
                let v: i32 = {
                    let inner = self.inner.lock();
                    if is_master {
                        inner.output.len()
                    } else {
                        inner.input.len()
                    }
                } as i32;
                user_copy(UserOutPtr::<i32>::from(data).write(v))?;
                Ok(0)
            }
            // Bytes still queued toward the other end.
            TIOCOUTQ => {
                // As `FIONREAD`: the lock let go before user memory.
                let v: i32 = {
                    let inner = self.inner.lock();
                    if is_master {
                        inner.input.len() + inner.canon.len()
                    } else {
                        inner.output.len()
                    }
                } as i32;
                user_copy(UserOutPtr::<i32>::from(data).write(v))?;
                Ok(0)
            }
            // The session, not the foreground group, as on a VT (see
            // `process::terminal_session`); `ENOTTY` when there is none.
            TIOCGSID => {
                let fg = self.fg_pgrp.load(Ordering::Relaxed);
                let caller = super::stdio::caller_process();
                let sid = crate::process::terminal_session(fg, caller.as_ref())
                    .ok_or(FsError::NotSupported)?;
                user_copy(UserOutPtr::<i32>::from(data).write(sid as i32))?;
                Ok(0)
            }
            // Virtual modem control lines (no real hardware behind a PTY).
            TIOCMGET => {
                let v: i32 = self.inner.lock().modem;
                user_copy(UserOutPtr::<i32>::from(data).write(v))?;
                Ok(0)
            }
            TIOCMSET => {
                let v = user_copy(UserInPtr::<i32>::from(data).read())?;
                self.inner.lock().modem = v;
                Ok(0)
            }
            TIOCMBIS => {
                let v = user_copy(UserInPtr::<i32>::from(data).read())?;
                self.inner.lock().modem |= v;
                Ok(0)
            }
            TIOCMBIC => {
                let v = user_copy(UserInPtr::<i32>::from(data).read())?;
                self.inner.lock().modem &= !v;
                Ok(0)
            }
            // No real UART behind a PTY, so all serial line counters are zero.
            TIOCGICOUNT => {
                let v: SerialIcounter = SerialIcounter::default();
                user_copy(UserOutPtr::<SerialIcounter>::from(data).write(v))?;
                Ok(0)
            }
            _ => Err(FsError::NotSupported),
        }
    }
}

/// Append a post-processed run bound for the master: all of it, or none of it,
/// if [`TTY_OUTPUT_CAP`] has room. Returns whether it went in.
///
/// Half a run is worse on screen than neither: the runs that reach here are a
/// label, a `\x08 \x08` rubout or a byte the rule turned into two.
///
/// Every path that puts something in front of the master comes through
/// [`out_post`] and so through here: program output, the echo of a keystroke,
/// the `^C` label, a rubout. Leaving one of them to push straight onto the
/// queue would be enough to lose the bound, because the ones that are not
/// program output are driven by input the discipline *consumes* -- a master
/// sending nothing but Ctrl-C stores not one byte of input and still asks for
/// `^C\r\n` each time.
fn out_extend(out: &mut VecDeque<u8>, bytes: &[u8]) -> bool {
    if out.len() + bytes.len() > TTY_OUTPUT_CAP {
        return false;
    }
    out.extend(bytes);
    true
}

/// What happened to a run handed to [`out_post`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Posted {
    /// The run went out whole.
    Sent,
    /// The rule swallowed every byte of it, so there was nothing to send and
    /// nothing is wrong. Only `ONOCR` does this.
    ///
    /// Worth its own answer rather than sharing one with [`Posted::Full`]:
    /// `slave_write` stops at a full queue and reports a short write, and a
    /// writer told its carriage return did not fit would offer the same byte
    /// again forever.
    Nothing,
    /// The queue had no room for the whole run, so none of it went.
    Full,
}

/// Post-process a short run and put it in front of the master, whole or not
/// at all.
///
/// Every byte that reaches the master goes through here, program output and
/// echo alike, and they share one column -- which is what Linux does:
/// `__process_echoes` hands each byte it is about to put out to
/// `do_output_char` whenever `OPOST` is set (`drivers/tty/n_tty.c`). The
/// column has to be shared for the same reason: it is one line on one screen,
/// whatever put the bytes on it.
fn out_post(out: &mut VecDeque<u8>, termios: &Termios, column: &mut usize, run: &[u8]) -> Posted {
    // The longest run is the eleven bytes of `^C (killed)`, and the rule turns
    // at most one byte into two. It used to be sized for the three bytes of a
    // rubout, because the labels went out raw -- see the callers.
    let mut buf = [0u8; 32];
    let mut n = 0;
    let mut col = *column;
    for &b in run {
        for &o in termios.output_char(b, &mut col).as_bytes() {
            buf[n] = o;
            n += 1;
        }
    }
    if n == 0 {
        // Nothing to send, but the cursor may still have moved.
        *column = col;
        return Posted::Nothing;
    }
    if out_extend(out, &buf[..n]) {
        *column = col;
        Posted::Sent
    } else {
        Posted::Full
    }
}

/// Echo one input byte to the master read side. Returns whether anything was
/// written. Mirrors the console line discipline's `echo_char`.
fn echo_byte(out: &mut VecDeque<u8>, c: u8, termios: &Termios, column: &mut usize) -> bool {
    let lflag = termios.c_lflag;
    if lflag & ECHO == 0 {
        // ECHONL is the one thing a terminal with echo off still shows, and it
        // has one caller: getpass(3) clears ECHO and sets ECHONL so the Enter
        // that ends a password still moves the cursor off the prompt line.
        // Without it the password is invisible *and* so is the newline, and
        // whatever prints next lands on top of the prompt.
        let echonl = lflag & ICANON != 0 && lflag & ECHONL != 0;
        if !(c == b'\n' && echonl) {
            return false;
        }
    }
    // The answer is whether the byte actually went out, not whether the flags
    // said it should: the queue is bounded, and a caller that takes `true` for
    // "the master has something to read" would wake it for nothing. A byte the
    // rule swallowed did not go out either.
    let posted = match c {
        // A rubout is one thing on screen, so it goes out whole or not.
        0x7f | 0x08 => out_post(out, termios, column, b"\x08 \x08"),
        // `^X`, likewise. `\n`, `\r` and `\t` are control characters that
        // the terminal acts on rather than shows, so they are not captioned.
        c if c < 0x20 && c != b'\n' && c != b'\r' && c != b'\t' && lflag & ECHOCTL != 0 => {
            out_post(out, termios, column, &[b'^', c + 64])
        }
        c => out_post(out, termios, column, &[c]),
    };
    posted == Posted::Sent
}

lazy_static! {
    /// All live PTYs, keyed by number. A pair stays alive as long as either end
    /// (or any inherited fd) references its `Arc<Pty>`.
    static ref PTYS: Mutex<BTreeMap<u32, Arc<Pty>>> = Mutex::new(BTreeMap::new());
}

static NEXT_PTY: AtomicU32 = AtomicU32::new(0);

/// Allocate a fresh PTY pair and return the master INode. Called from the open
/// path when a process opens `/dev/ptmx`; `uid` is its fsuid, and the slave
/// belongs to it (`devpts_pty_new`).
pub fn alloc_ptmx(uid: u32) -> Arc<dyn INode> {
    alloc_ptmx_owned(devpts::Owner::of(uid))
}

/// [`alloc_ptmx`] for a pair whose slave starts as `owner` says, which also
/// names its devpts instance.
fn alloc_ptmx_owned(owner: devpts::Owner) -> Arc<dyn INode> {
    let id = NEXT_PTY.fetch_add(1, Ordering::Relaxed);
    let pty = Arc::new(Pty {
        id,
        feed: Mutex::new(()),
        inner: Mutex::new(PtyInner {
            input: VecDeque::new(),
            canon: VecDeque::new(),
            lnext: false,
            modem: TIOCM_DTR | TIOCM_RTS | TIOCM_CAR | TIOCM_CTS | TIOCM_DSR,
            stopped: false,
            eof_pending: false,
            input_consumed: 0,
            eof_marks: VecDeque::new(),
            pending: VecDeque::new(),
            output: VecDeque::new(),
            out_column: 0,
            termios: Termios::default_pty(),
            // A new pty has no size until its master says (`tty_init_dev`
            // zeroes `winsize`); 0x0 is what a program falls back from.
            winsize: ConsoleWinSize {
                ws_row: 0,
                ws_col: 0,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
            packet: false,
            pktstatus: 0,
        }),
        master_bus: Arc::new(Mutex::new(EventBus::default())),
        slave_bus: Arc::new(Mutex::new(EventBus::default())),
        fg_pgrp: AtomicI32::new(0),
        session: super::ctty::Owner::new(),
        ctrl_c_armed_pgid: AtomicI32::new(0),
        slave_open: AtomicI32::new(0),
        slave_ever_open: AtomicBool::new(false),
        master_closed: AtomicBool::new(false),
        locked: AtomicBool::new(true),
        vtime_deadline_ns: AtomicU64::new(0),
        slave_need: AtomicUsize::new(0),
        owner: Mutex::new(owner),
    });
    PTYS.lock().insert(id, pty.clone());
    Arc::new(PtyMaster { pty })
}

/// Open the slave `/dev/pts/N`. Returns `None` if the pair no longer exists
/// (its master was closed) or is still locked (no `unlockpt(3)` yet).
pub fn open_pts(id: u32) -> Option<Arc<dyn INode>> {
    let pty = PTYS.lock().get(&id).cloned()?;
    open_slave(pty)
}

/// Open the slave `/dev/pts/N` again for a caller that already has it open
/// (`/dev/tty`): the pair's lock is not asked again. `None` once the master
/// is closed.
pub fn reopen_pts(id: u32) -> Option<Arc<dyn INode>> {
    let pty = PTYS.lock().get(&id).cloned()?;
    open_slave_unlocked(pty)
}

/// Open the slave of `pty`, unless its master is closed or the pair is
/// locked (`pty_open`: `-EIO` while `TTY_PTY_LOCK` is set).
fn open_slave(pty: Arc<Pty>) -> Option<Arc<dyn INode>> {
    if pty.locked.load(Ordering::Relaxed) {
        return None;
    }
    open_slave_unlocked(pty)
}

/// [`open_slave`] without the lock check.
fn open_slave_unlocked(pty: Arc<Pty>) -> Option<Arc<dyn INode>> {
    if pty.master_closed.load(Ordering::Relaxed) {
        return None;
    }
    pty.slave_open.fetch_add(1, Ordering::Relaxed);
    pty.slave_ever_open.store(true, Ordering::Relaxed);
    Some(Arc::new(PtySlave { pty }))
}

/// Master endpoint INode (the `/dev/ptmx` open result).
pub struct PtyMaster {
    pty: Arc<Pty>,
}

/// Slave endpoint INode (`/dev/pts/N`).
pub struct PtySlave {
    pty: Arc<Pty>,
}

impl PtyMaster {
    /// Pty number of this master (the `N` of its `/dev/pts/N`).
    pub fn pty_id(&self) -> u32 {
        self.pty.id
    }

    /// `TIOCGPTPEER`: open this master's slave end directly, without going
    /// through `/dev/pts/N` (Linux 4.13+). Same bookkeeping as opening the
    /// path. `None` once the master is closed or while the pair is locked.
    ///
    /// rustix-openpty (alacritty and every other Rust terminal built on it)
    /// tries this ioctl FIRST and only falls back to `ptsname()` + `open()`
    /// on `ENOSYS`/`EPERM`; the generic `ENOTTY` the master answered for an
    /// unknown request was passed straight up as the program's fatal error
    /// (`Os { code: 25, message: "Not a tty" }`) on real hardware.
    pub fn open_peer(&self) -> Option<Arc<dyn INode>> {
        open_pts(self.pty.id)
    }

    /// The pair this is the master of.
    pub fn pair(&self) -> &Arc<Pty> {
        &self.pty
    }

    /// Park `waker` on the master-side event bus (see
    /// `FileLike::subscribe_readiness`; reached through `File`'s inode
    /// downcast). Safe to gate a long poll backstop on: every
    /// `master_bus` set is paired with actual master readability, and the
    /// VSTOP path clears a stale latch (see `Pty::slave_write_common`).
    pub fn subscribe_readiness(
        &self,
        events: crate::fs::PollEvents,
        waker: &core::task::Waker,
    ) -> crate::sync::ReadinessSub {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        crate::sync::subscribe_readiness_on(&self.pty.master_bus, mask, waker)
    }

    /// The master side's bus, for the edge an `O_ASYNC` owner is signalled
    /// on (`crate::fs::sigio_edge`): every byte the slave writes sets
    /// `READABLE` on it, which moves its counter even when the master was
    /// readable already.
    pub(crate) fn bus(&self) -> &Arc<Mutex<EventBus>> {
        &self.pty.master_bus
    }
}

impl PtySlave {
    /// Pty number of this slave (the `N` in `/dev/pts/N`).
    pub fn pty_id(&self) -> u32 {
        self.pty.id
    }

    /// Slave-side counterpart of [`PtyMaster::subscribe_readiness`].
    pub fn subscribe_readiness(
        &self,
        events: crate::fs::PollEvents,
        waker: &core::task::Waker,
    ) -> crate::sync::ReadinessSub {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        crate::sync::subscribe_readiness_on(&self.pty.slave_bus, mask, waker)
    }

    /// Slave-side counterpart of [`PtyMaster::bus`].
    pub(crate) fn bus(&self) -> &Arc<Mutex<EventBus>> {
        &self.pty.slave_bus
    }

    /// Set the terminal's foreground process group. Used by the syscall layer's
    /// `TIOCSCTTY` handling: adopting a controlling terminal sets its foreground
    /// group to the caller's pgrp (Linux `tty_jobctrl.c` semantics), which the
    /// inode-level ioctl cannot do itself — it has no process context.
    pub fn set_fg_pgrp(&self, pgid: i32) {
        self.pty.set_fg_pgrp(pgid)
    }

    /// The pair this is the slave of.
    pub fn pair(&self) -> &Arc<Pty> {
        &self.pty
    }
}

impl Drop for PtyMaster {
    fn drop(&mut self) {
        self.pty.master_closed.store(true, Ordering::Relaxed);
        // Hang up the session (`pty_close` -> `tty_vhangup` of the slave) and
        // wake any slave reader so it observes EOF. SIGHUP goes to the
        // foreground process GROUP: the shell's current foreground job (a
        // running `top`) must be hung up along with it, not survive as an
        // orphan writing into a dead pty. The session leader is hung up too
        // when the pty is somebody's controlling terminal; see
        // `ctty::hangup`.
        super::ctty::hangup(&self.pty);
        self.pty.wake_slave();
        PTYS.lock().remove(&self.pty.id);
    }
}

impl Drop for PtySlave {
    fn drop(&mut self) {
        if self.pty.slave_open.fetch_sub(1, Ordering::Relaxed) <= 1 {
            // Last slave gone: wake the master so it reports EOF.
            self.pty.wake_master();
        }
    }
}

/// Future that resolves when one PTY end becomes readable (data or hangup).
/// Manual future (rather than an `async` block) to match the `Pipe` pattern and
/// keep the boxed future `Send + Sync`.
struct PtyReadFuture<'a> {
    pty: &'a Pty,
    bus: Arc<Mutex<EventBus>>,
    check: fn(&Pty) -> bool,
    sub_id: Option<u64>,
    /// Slave reads only: a waker armed for the `VTIME` deadline, so a
    /// `min 0 time N` read comes back after N deciseconds instead of waiting
    /// for a byte. Nothing else would wake it — the only other source of
    /// wakeups on this end is the master writing, which is exactly what the
    /// timer is there to stop depending on.
    timer: Option<kernel_hal::timer_waker::TimerWakerSlot>,
    /// The place this wait has on its thread to be woken by a signal.
    signal: crate::sync::SignalWake,
    /// Whether this is the slave's read side, the only one with a line
    /// discipline and therefore the only one with a timer.
    slave: bool,
}

impl Drop for PtyReadFuture<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.sub_id.take() {
            self.bus.lock().unsubscribe(id);
        }
        kernel_hal::timer_waker::kill_timer_waker(&mut self.timer);
    }
}

impl Future for PtyReadFuture<'_> {
    type Output = Result<PollStatus>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        let this = self.get_mut();
        let ready = Ok(PollStatus {
            read: true,
            write: true,
            error: false,
            hangup: false,
        });
        if (this.check)(this.pty) {
            if let Some(id) = this.sub_id.take() {
                this.bus.lock().unsubscribe(id);
            }
            kernel_hal::timer_waker::kill_timer_waker(&mut this.timer);
            return Poll::Ready(ready);
        }
        // Not `sub_id.is_none()`: the callback is one-shot (it returns
        // `true`), so the bus drops it the moment it fires and the id names
        // nothing afterwards. A waiter that only asked `is_none()` parked again
        // with NO callback on the bus, so from the second wait on, only the
        // re-scan tick ever looked at the pty. See `EventBusFuture::poll`.
        let live = this
            .sub_id
            .map(|id| this.bus.lock().is_subscribed(id))
            .unwrap_or(false);
        if !live {
            this.sub_id = None;
            // Fallible Box: same densify-then-panic class as epoll under OOM.
            this.sub_id = crate::sync::subscribe_waker(
                &mut this.bus.lock(),
                crate::sync::Event::READABLE
                    | crate::sync::Event::WRITABLE
                    | crate::sync::Event::ERROR
                    | crate::sync::Event::CLOSED,
                cx.waker(),
            );
        }
        // The bus reports what the PTY does and nothing that happens to the
        // READER, so without this a `read` on a pty nobody writes to could not
        // be ended by a signal, by `kill`, or by its own process exiting: it
        // sat there until the other end typed. Checked after the readiness test
        // above, deliberately: data that is already there is delivered, and
        // `EINTR` is only synthesised for a read that would really block.
        // `FsError::Interrupted` is what the file layer turns into `EINTR`.
        //
        // The waker is left with the thread before the look
        // (`SignalWake::check`), so a signal queued after it wakes this
        // read by itself.
        let (interrupted, parked) = this.signal.check(cx.waker());
        if interrupted.is_err() {
            if let Some(id) = this.sub_id.take() {
                this.bus.lock().unsubscribe(id);
            }
            kernel_hal::timer_waker::kill_timer_waker(&mut this.timer);
            return Poll::Ready(Err(FsError::Interrupted));
        }
        // Whichever comes first: the VTIME deadline of a slave read, which
        // nothing else will announce, or the backstop that makes the check
        // above run again. The backstop is why a wait with no VTIME is still
        // interruptible; it is a ceiling on how late a `kill` can be, not on
        // how fast a byte arrives.
        //
        // A read the thread wakes for a signal keeps the backstop too, as
        // the insurance against a wake lost in the readiness wiring
        // (`crate::sync::LOST_WAKE_TICK_MS`).
        let _ = parked;
        let backstop = Some(kernel_hal::timer::deadline_after(Duration::from_millis(
            PTY_INTERRUPT_CHECK_TICK_MS,
        )));
        let vtime = if this.slave {
            match this.pty.vtime_deadline_ns.load(Ordering::Acquire) {
                0 => None,
                dl => Some(Duration::from_nanos(dl)),
            }
        } else {
            None
        };
        let deadline = match (backstop, vtime) {
            (Some(tick), Some(dl)) => Some(tick.min(dl)),
            (tick, dl) => tick.or(dl),
        };
        match deadline {
            Some(deadline) => {
                if !kernel_hal::timer_waker::ensure_timer_waker(&mut this.timer, deadline, cx) {
                    cx.waker().wake_by_ref();
                }
            }
            None => kernel_hal::timer_waker::kill_timer_waker(&mut this.timer),
        }
        // Re-check after subscribing: data may have arrived in the window
        // between the first check and the subscription, which would otherwise
        // be a missed wakeup.
        if (this.check)(this.pty) {
            if let Some(id) = this.sub_id.take() {
                this.bus.lock().unsubscribe(id);
            }
            kernel_hal::timer_waker::kill_timer_waker(&mut this.timer);
            Poll::Ready(ready)
        } else {
            Poll::Pending
        }
    }
}

fn readable_future<'a>(
    pty: &'a Pty,
    bus: Arc<Mutex<EventBus>>,
    check: fn(&Pty) -> bool,
    slave: bool,
) -> Pin<Box<dyn Future<Output = Result<PollStatus>> + Send + Sync + 'a>> {
    Box::pin(PtyReadFuture {
        pty,
        bus,
        check,
        sub_id: None,
        timer: None,
        signal: crate::sync::SignalWake::new(),
        slave,
    })
}

/// The inode of the pty master `file` is, if it is one.
pub fn master_inode(file: &dyn crate::fs::FileLike) -> Option<Arc<dyn INode>> {
    let inode = file.downcast_ref::<crate::fs::File>()?.inode();
    inode.downcast_ref::<PtyMaster>().is_some().then_some(inode)
}

/// Wait until a write to the pty master `file` would take a byte
/// (`n_tty_write`'s sleep on `write_wait`), or a signal.
pub async fn wait_master_writable(file: &dyn crate::fs::FileLike) -> crate::error::LxResult<()> {
    let Some(inode) = master_inode(file) else {
        return Ok(());
    };
    let Some(master) = inode.downcast_ref::<PtyMaster>() else {
        return Ok(());
    };
    readable_future(
        &master.pty,
        master.pty.master_bus.clone(),
        Pty::master_writable,
        false,
    )
    .await
    .map(|_| ())
    .map_err(Into::into)
}

impl PtyMaster {
    /// A packet-mode status byte waits to be read (`POLLPRI`).
    pub(crate) fn packet_status_pending(&self) -> bool {
        let inner = self.pty.inner.lock();
        inner.packet && inner.pktstatus != 0
    }
}

impl INode for PtyMaster {
    fn read_at(&self, _offset: usize, buf: &mut [u8]) -> Result<usize> {
        self.pty.master_read(buf)
    }
    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        let n = self.pty.master_write(buf);
        // Nothing fitted. A `write(2)` that returns 0 tells a program it made
        // no progress on a request that asked for some, and the loop it is
        // sitting in calls straight back with the same buffer: that is a spin,
        // not a wait. The queue is full, so say that instead.
        if n == 0 && !buf.is_empty() {
            return Err(FsError::Again);
        }
        Ok(n)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            // A hangup is `POLLHUP`, not `POLLIN` (`n_tty_poll`); `select`
            // counts it readable all the same.
            read: self.pty.master_has_input(),
            write: self.pty.master_writable(),
            error: false,
            // `n_tty_poll`: `TTY_OTHER_CLOSED` is `POLLHUP`.
            hangup: self.pty.slave_hung_up(),
        })
    }
    fn async_poll<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<PollStatus>> + Send + Sync + 'a>> {
        readable_future(
            &self.pty,
            self.pty.master_bus.clone(),
            Pty::master_readable,
            false,
        )
    }
    fn io_control(&self, cmd: u32, data: usize) -> Result<usize> {
        self.pty.ioctl(cmd, data, true)
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(pty_metadata(make_rdev(5, 2)))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

impl INode for PtySlave {
    fn read_at(&self, _offset: usize, buf: &mut [u8]) -> Result<usize> {
        self.pty.slave_read(buf)
    }
    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        // A hung-up terminal (`hung_up_tty_write`): nobody will ever read
        // what is written, so the program learns at once with `EIO`.
        if self.pty.master_closed.load(Ordering::Relaxed) {
            return Err(FsError::DeviceError);
        }
        let n = self.pty.slave_write(buf);
        // As on the master end: no room is EAGAIN, never a zero-byte write.
        if n == 0 && !buf.is_empty() {
            return Err(FsError::Again);
        }
        Ok(n)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: self.pty.slave_readable(),
            write: self.pty.slave_writable(),
            // `hung_up_tty_poll`: a terminal whose master is gone is
            // readable, writable, in error and hung up all at once.
            error: self.pty.master_closed.load(Ordering::Relaxed),
            hangup: self.pty.master_closed.load(Ordering::Relaxed),
        })
    }
    fn async_poll<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<PollStatus>> + Send + Sync + 'a>> {
        readable_future(
            &self.pty,
            self.pty.slave_bus.clone(),
            Pty::slave_read_ready,
            true,
        )
    }
    fn io_control(&self, cmd: u32, data: usize) -> Result<usize> {
        self.pty.ioctl(cmd, data, false)
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(devpts::slave_metadata(&self.pty))
    }
    fn set_metadata(&self, metadata: &Metadata) -> Result<()> {
        devpts::set_slave_metadata(&self.pty, metadata)
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::pty::devpts::devpts_fs()
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

/// `/dev/ptmx`, and the master an open of it makes, which `fstat` says is
/// `/dev/ptmx`: `crw-rw-rw-` as devtmpfs makes it (`tty_devnode`), since
/// anybody may make a pair. It said `0620` of root's, so a user opening it by
/// any name but the exact string `/dev/ptmx` was `EACCES`.
fn pty_metadata(rdev: usize) -> Metadata {
    Metadata {
        dev: 1,
        inode: 0,
        size: 0,
        // The block size of the devtmpfs it is on, as the global `ptmx`'s.
        blk_size: 4096,
        blocks: 0,
        atime: Timespec { sec: 0, nsec: 0 },
        mtime: Timespec { sec: 0, nsec: 0 },
        ctime: Timespec { sec: 0, nsec: 0 },
        type_: FileType::CharDevice,
        mode: 0o666,
        nlinks: 1,
        uid: 0,
        gid: 0,
        rdev,
    }
}

/// Marker INode registered at `/dev/ptmx`. Opening it is special-cased in the
/// `openat` path to mint a fresh master; direct reads/writes are not meaningful.
pub struct PtmxINode;

impl INode for PtmxINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: false,
            write: true,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(pty_metadata(make_rdev(5, 2)))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests;
