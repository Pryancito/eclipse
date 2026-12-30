//! `SIGIO` delivery: what `kill_fasync` -> `send_sigio` does in Linux
//! (`fs/fcntl.c`) for a description with `O_ASYNC` on and an owner.
//!
//! In Linux the driver calls `kill_fasync` itself at the moment data
//! arrives or room frees up, and the signal goes from there. Here the
//! moment is a readiness *edge* on the file's event bus, and the bus fires
//! its wakers **with its own lock held** (`EventBus::change`): sending a
//! signal from inside one would take the target's locks, wake its threads
//! and maybe walk every process of a group, all under a pipe's or a
//! socket's lock. So the waker only wakes a watcher, a task of its own per
//! description, and the watcher sends the signal from there, with no bus
//! lock held.
//!
//! The watcher is started by `F_SETFL`/`FIOASYNC` turning `O_ASYNC` on
//! (Linux's `->fasync(fd, filp, 1)`) and ended when it is turned off, when
//! the description is gone (it holds it only weakly, and looks at least
//! once every [`TICK`]), and parks without a subscription while there is
//! no owner. Who to signal, with which signal, is read from the owner table
//! each time, as `send_sigio` reads `f_owner`, so an `F_SETOWN` that moves
//! the owner takes effect at the next edge without restarting anything.
//!
//! Which files have edges is `linux_object::fs::sigio_edge`'s to say:
//! pipes, sockets (unix, TCP, UDP, raw), eventfd, mqueues and terminals
//! (pty, VT). Linux's eventfd has no `->fasync` and never sends `SIGIO`;
//! this one does, which a program that asked for it can only welcome. A
//! file with no edge sends nothing, as a Linux file with no `->fasync`
//! does, and its watcher ends at once.
//!
//! Edge-triggered, as Linux is: one signal per publication, also when the
//! file was readable already. A busy socket with `O_ASYNC` and no handler
//! for `SIGIO` ends its process at the first byte, which is `SIGIO`'s
//! default action in Linux too.

use super::{get, Fown, Kind};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::convert::TryFrom;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::{Context, Poll, Waker};
use core::time::Duration;
use linux_object::fs::{sigio_edge, FileLike, PollEvents};
use linux_object::process::{Credentials, ProcessExt};
use linux_object::signal::{SigInfo, Signal, SignalCode};
use lock::Mutex;
use zircon_object::object::KernelObject;
use zircon_object::task::Process;

/// How often a parked watcher looks on its own whether its description is
/// still open. Nothing tells it when the last descriptor closes (it holds
/// no strong reference, so the close drops the description and that is
/// all), and a watcher on a closed file would otherwise wait on a bus
/// nobody publishes to for good. It is also when a VT's deferred byte
/// (`Stdin::flush_ready_flag`) is seen, if nothing else flushed it first.
const TICK: Duration = Duration::from_secs(1);

/// The two directions an owner is told about, and the edge it is woken on.
fn both() -> PollEvents {
    PollEvents::IN | PollEvents::OUT
}

/// `band_table` in `fs/fcntl.c` (`mangle_poll` is the identity on every
/// architecture here): the `poll` bits each `POLL_*` code stands for.
const BAND_IN: isize = 0x001 | 0x040;
const BAND_OUT: isize = 0x004 | 0x100 | 0x200;
const BAND_ERR: isize = 0x008;

/// One `O_ASYNC` description's watch, shared by the watcher and the
/// syscalls that start, move and stop it.
struct Watch {
    state: Mutex<State>,
    /// Held by a look from its counters to its last signal sent: a look
    /// that finds nothing moved because another took the move first waits
    /// for that one's signal to be queued. The `write` that made the edge
    /// thus returns with the signal pending, whichever of the two sent it.
    sending: Mutex<()>,
}

struct State {
    /// `fa_fd`: the descriptor `O_ASYNC` was set through.
    fd: i32,
    /// `O_ASYNC` turned off, or the description gone: the watcher ends.
    done: bool,
    /// `readiness_seq` of `IN` and of `OUT` when they were last looked at;
    /// `None` while there is no owner, and the watcher parks unsubscribed.
    ///
    /// Taken in the syscall that arms the watch, not by the watcher when it
    /// first runs: a write that comes straight after `F_SETFL(O_ASYNC)`,
    /// before the new task has been scheduled, is an edge the owner is owed.
    seen: Option<(u64, u64)>,
    /// The watcher's task, woken when any of the above changes.
    kick: Option<Waker>,
    /// The watcher has returned (see [`Ended`]).
    ended: bool,
}

impl Watch {
    /// Sets `seen` from the file's counters now (or clears it), and wakes
    /// the watcher to act on it.
    fn arm(self: &Arc<Self>, file: &Arc<dyn FileLike>, owned: bool) {
        let seen = if owned { counters(&**file) } else { None };
        let kick = {
            let mut state = self.state.lock();
            state.seen = seen;
            state.kick.take()
        };
        if seen.is_some() {
            armed(Arc::downgrade(file), self.clone());
        }
        if let Some(kick) = kick {
            kick.wake();
        }
    }

    fn stop(&self) {
        let kick = {
            let mut state = self.state.lock();
            state.done = true;
            state.kick.take()
        };
        if let Some(kick) = kick {
            kick.wake();
        }
    }
}

/// The descriptions with `O_ASYNC` on, each with its watch.
static FASYNC: Mutex<Vec<Fasync>> = Mutex::new(Vec::new());

/// One entry of [`FASYNC`]: the description, weakly, and its watch.
type Fasync = (Weak<dyn FileLike>, Arc<Watch>);

fn same(entry: &Weak<dyn FileLike>, file: &Arc<dyn FileLike>) -> bool {
    core::ptr::addr_eq(entry.as_ptr(), Arc::as_ptr(file))
}

fn watch_of(file: &Arc<dyn FileLike>) -> Option<Arc<Watch>> {
    FASYNC
        .lock()
        .iter()
        .find(|(entry, _)| entry.strong_count() > 0 && same(entry, file))
        .map(|(_, watch)| watch.clone())
}

/// The file's `IN` and `OUT` counters, `None` for a file with no edge.
fn counters(file: &dyn FileLike) -> Option<(u64, u64)> {
    Some((
        sigio_edge::readiness_seq(file, PollEvents::IN)?,
        sigio_edge::readiness_seq(file, PollEvents::OUT)?,
    ))
}

/// `->fasync(fd, filp, on)`: `O_ASYNC` went on or off through descriptor
/// `fd`. On, and not on already, starts a watch; off ends it. Turning it on
/// again keeps the first `fd`, as `setfl` only calls `->fasync` when the
/// flag changes.
pub(super) fn fasync(file: &Arc<dyn FileLike>, fd: i32, on: bool) {
    let mut table = FASYNC.lock();
    table.retain(|(entry, _)| entry.strong_count() > 0);
    let at = table.iter().position(|(entry, _)| same(entry, file));
    match (at, on) {
        (None, true) => {
            let watch = Arc::new(Watch {
                state: Mutex::new(State {
                    fd,
                    done: false,
                    seen: None,
                    kick: None,
                    ended: false,
                }),
                sending: Mutex::new(()),
            });
            table.push((Arc::downgrade(file), watch.clone()));
            drop(table);
            watch.arm(file, get(file).id != 0);
            kernel_hal::thread::spawn(watcher(Arc::downgrade(file), watch));
        }
        (Some(at), false) => {
            let (_, watch) = table.swap_remove(at);
            drop(table);
            watch.stop();
        }
        _ => {}
    }
}

/// The owner of `file` was set or cleared: a watch with no owner parks
/// without its subscription, and one given an owner starts counting edges
/// from now.
pub(super) fn owner_changed(file: &Arc<dyn FileLike>, owned: bool) {
    if let Some(watch) = watch_of(file) {
        let had = watch.state.lock().seen.is_some();
        // A move from one owner to another keeps the count: the next edge
        // goes to the new one.
        if had != owned {
            watch.arm(file, owned);
        }
    }
}

/// The watch of one description, until it is done.
async fn watcher(file: Weak<dyn FileLike>, watch: Arc<Watch>) {
    let _ended = Ended(watch.clone());
    loop {
        let Some(f) = file.upgrade() else {
            watch.stop();
            return;
        };
        let subscribed = match look(&f, &watch) {
            Look::Done => return,
            Look::Idle => None,
            Look::Watch(seen) => Some(seen),
        };
        drop(f);
        // The subscription is made inside the wait, with the wait's own
        // waker, and the strong reference is gone before the first await:
        // a parked watcher keeps no file open.
        Wait {
            file: &file,
            seen: subscribed,
            sub: None,
            tick: None,
            watch: &watch,
            polled: false,
        }
        .await;
    }
}

enum Look {
    Done,
    Idle,
    /// Subscribe from this whole-file counter.
    Watch(u64),
}

/// Compares the counters with what was last seen, signals the owner for
/// each direction that moved and is ready, and says what to wait for next.
fn look(file: &Arc<dyn FileLike>, watch: &Watch) -> Look {
    let _sending = watch.sending.lock();
    // The whole-file counter first: a publication between it and the two
    // below is counted now, and the subscription made from it fires at once,
    // so nothing is lost and nothing is sent twice.
    let Some(whole) = sigio_edge::readiness_seq(&**file, both()) else {
        watch.stop();
        return Look::Done;
    };
    let Some((now_in, now_out)) = counters(&**file) else {
        watch.stop();
        return Look::Done;
    };
    let (fd, moved) = {
        let mut state = watch.state.lock();
        if state.done {
            return Look::Done;
        }
        let Some((was_in, was_out)) = state.seen else {
            return Look::Idle;
        };
        state.seen = Some((now_in, now_out));
        (state.fd, (now_in != was_in, now_out != was_out))
    };
    if moved.0 || moved.1 {
        let fown = get(file);
        if fown.id != 0 {
            for code in reasons(&**file, moved) {
                send_sigio(&fown, fd, code);
            }
        }
    }
    Look::Watch(whole)
}

/// What a move of the counters is to the owner, by the file's level now:
/// `POLL_IN` for data to read (or the end of it), `POLL_OUT` for room to
/// write, `POLL_ERR` for an error that is neither.
///
/// The level is what keeps one end of a pipe from being told about the
/// other end's business. Both ends publish on one bus, and Linux keeps
/// `fasync_readers` and `fasync_writers` apart: a reader's own `read`
/// pulses `WRITABLE` for the writers, and the read end, never writable, is
/// not told.
fn reasons(file: &dyn FileLike, (moved_in, moved_out): (bool, bool)) -> Vec<SignalCode> {
    let mut out = Vec::new();
    let Ok(level) = file.poll(both()) else {
        return out;
    };
    if moved_in && level.read {
        out.push(SignalCode::POLL_IN);
    }
    if moved_out && level.write {
        out.push(SignalCode::POLL_OUT);
    }
    if out.is_empty() && level.error {
        out.push(SignalCode::POLL_ERR);
    }
    out
}

/// `send_sigio`: the owner is one thread, one process, or every process of
/// a group, each passed through `sigio_perm` on its own.
pub(super) fn send(fown: &Fown, fd: i32, code: SignalCode) {
    send_sigio(fown, fd, code)
}

fn send_sigio(fown: &Fown, fd: i32, code: SignalCode) {
    let id = fown.id as u64;
    match fown.kind {
        Kind::Tid => {
            if let Some((process, thread)) = linux_object::process::find_thread(id) {
                if permitted(fown, &process) {
                    to_thread(fown, &thread, fd, code);
                }
            }
        }
        Kind::Pid => {
            // `PIDTYPE_TGID`: whichever task the number names, the signal is
            // its whole process's.
            let process = linux_object::process::find_task(id)
                .or_else(|| linux_object::process::find_thread(id).map(|(p, _)| p));
            if let Some(process) = process {
                if permitted(fown, &process) {
                    to_process(fown, &process, fd, code);
                }
            }
        }
        Kind::Pgrp => {
            for process in linux_object::process::all_live_processes() {
                if linux_object::process::effective_pgid(&process) == id
                    && permitted(fown, &process)
                {
                    to_process(fown, &process, fd, code);
                }
            }
        }
    }
}

fn permitted(fown: &Fown, process: &Arc<Process>) -> bool {
    // `hook_file_send_sigiotask`: a domain that scoped signals when the
    // owner was set reaches only processes in it.
    if let Some(sub) = fown
        .landlock
        .as_ref()
        .filter(|_| process.id() != fown.setter_pid)
    {
        if !linux_object::landlock::may_signal(sub, process) {
            return false;
        }
    }
    match process.try_linux() {
        Some(linux) => sigio_perm(fown.uid, fown.euid, &linux.credentials()),
        None => false,
    }
}

/// `sigio_perm`: the setter's effective uid is root, or either of its uids
/// is the target's real or saved uid. Not `CAP_KILL`, and not the target's
/// effective uid, as `kill(2)` has it.
pub(super) fn sigio_perm(uid: u32, euid: u32, target: &Credentials) -> bool {
    euid == 0
        || euid == target.suid
        || euid == target.ruid
        || uid == target.suid
        || uid == target.ruid
}

/// The signal, and its `siginfo_t`: `F_SETSIG`'s with `si_band`/`si_fd`/
/// `POLL_*`, or plain `SIGIO` from the kernel (`SEND_SIG_PRIV`).
fn signal_of(fown: &Fown, fd: i32, code: SignalCode) -> Option<(Signal, SigInfo)> {
    if fown.signum == 0 {
        return None;
    }
    let signal = Signal::try_from(fown.signum).ok()?;
    let band = match code {
        SignalCode::POLL_IN => BAND_IN,
        SignalCode::POLL_OUT => BAND_OUT,
        _ => BAND_ERR,
    };
    Some((signal, SigInfo::sigpoll(signal, code, band, fd)))
}

fn plain() -> (Signal, SigInfo) {
    (Signal::SIGIO, SigInfo::from_kernel(Signal::SIGIO))
}

/// `send_sigio_to_task` for a process: the `F_SETSIG` signal, or `SIGIO`
/// when there is none or it could not be queued (the comment there: "we
/// fall back on the old plain SIGIO signal").
fn to_process(fown: &Fown, process: &Arc<Process>, fd: i32, code: SignalCode) {
    let pid = process.id() as usize;
    if let Some((signal, info)) = signal_of(fown, fd, code) {
        if linux_object::process::send_signal_to_process_with_info(pid, signal, Some(info)).is_ok()
        {
            return;
        }
    }
    let (signal, info) = plain();
    let _ = linux_object::process::send_signal_to_process_with_info(pid, signal, Some(info));
}

/// The same, for an `F_OWNER_TID` owner: thread-directed.
fn to_thread(fown: &Fown, thread: &Arc<zircon_object::task::Thread>, fd: i32, code: SignalCode) {
    if let Some((signal, info)) = signal_of(fown, fd, code) {
        if crate::signal::queue_signal_to_thread(thread, signal, info).is_ok() {
            return;
        }
    }
    let (signal, info) = plain();
    let _ = crate::signal::queue_signal_to_thread(thread, signal, info);
}

/// One wait of the watcher: until the file publishes an edge, the watch is
/// kicked, or a [`TICK`] passes. Whichever comes first, the watcher looks
/// again; a wake that turns out to be nothing sends nothing, because the
/// counters have not moved.
struct Wait<'a> {
    file: &'a Weak<dyn FileLike>,
    /// The whole-file counter to subscribe from; `None` to park unsubscribed.
    seen: Option<u64>,
    sub: Option<linux_object::sync::ReadinessSub>,
    tick: Option<Pin<alloc::boxed::Box<dyn Future<Output = ()> + Send>>>,
    watch: &'a Arc<Watch>,
    polled: bool,
}

impl Future for Wait<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.polled {
            // Woken: by the edge, the kick or the tick, and any of them
            // means look again. Dropping `self` drops the subscription.
            return Poll::Ready(());
        }
        self.polled = true;
        {
            let mut state = self.watch.state.lock();
            if state.done {
                return Poll::Ready(());
            }
            state.kick = Some(cx.waker().clone());
        }
        if let Some(seen) = self.seen {
            let Some(file) = self.file.upgrade() else {
                return Poll::Ready(());
            };
            self.sub = sigio_edge::subscribe_edge(&*file, both(), cx.waker(), seen);
        }
        let deadline = kernel_hal::timer::deadline_after(TICK);
        let mut tick: Pin<alloc::boxed::Box<dyn Future<Output = ()> + Send>> =
            alloc::boxed::Box::pin(kernel_hal::thread::sleep_until(deadline));
        if tick.as_mut().poll(cx).is_ready() {
            return Poll::Ready(());
        }
        self.tick = Some(tick);
        Poll::Pending
    }
}

/// The watches with an owner, for [`run_due`]: Linux sends `SIGIO` from
/// inside the `write` that made the edge (`kill_fasync`), so the writer
/// finds the signal pending on its way back to user mode. The watcher alone
/// sends it whenever it gets to run, and the bus wakes it after the counter
/// moved: often after the `write` has returned (gVisor
/// `FIOASYNCSelfTarget`: `io_received` was 0). So every syscall's end, while
/// there is a watch with an owner anywhere, looks at their counters too;
/// whichever look comes first sends, and [`Watch::sending`] makes the other
/// wait for its signal.
#[allow(clippy::type_complexity)]
static ARMED: Mutex<Vec<(Weak<dyn FileLike>, Arc<Watch>)>> = Mutex::new(Vec::new());
static ANY_ARMED: AtomicBool = AtomicBool::new(false);

fn armed(file: Weak<dyn FileLike>, watch: Arc<Watch>) {
    let mut armed = ARMED.lock();
    if !armed.iter().any(|(_, w)| Arc::ptr_eq(w, &watch)) {
        armed.push((file, watch));
    }
    ANY_ARMED.store(true, Ordering::Release);
}

/// Whether a watch has an owner: one load, for every syscall's end.
pub(crate) fn any_due() -> bool {
    ANY_ARMED.load(Ordering::Acquire)
}

/// Sends the signals of the edges published since the last look, with no
/// lock held, and forgets the watches done or without an owner.
pub(crate) fn run_due() {
    let all: Vec<_> = {
        let mut armed = ARMED.lock();
        armed.retain(|(file, watch)| {
            let state = watch.state.lock();
            file.strong_count() > 0 && !state.done && state.seen.is_some()
        });
        ANY_ARMED.store(!armed.is_empty(), Ordering::Release);
        armed.clone()
    };
    for (file, watch) in all {
        if let Some(file) = file.upgrade() {
            look(&file, &watch);
        }
    }
}

/// Marks the watch ended when its watcher returns, however it returns.
struct Ended(Arc<Watch>);

impl Drop for Ended {
    fn drop(&mut self) {
        self.0.state.lock().ended = true;
    }
}

/// For a test: `file`'s watch, if `O_ASYNC` is on, as a function that says
/// whether its watcher has ended.
#[cfg(test)]
pub(super) fn watch_ended(file: &Arc<dyn FileLike>) -> Option<impl Fn() -> bool> {
    let watch = watch_of(file)?;
    Some(move || watch.state.lock().ended)
}
