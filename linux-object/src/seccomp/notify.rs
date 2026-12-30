//! `SECCOMP_RET_USER_NOTIF`: a filter that asks a supervisor in userspace.
//!
//! A filter installed with `SECCOMP_FILTER_FLAG_NEW_LISTENER` comes with a
//! [`Notifier`], and the descriptor `seccomp(2)` answers is a [`Listener`]
//! on it. When the filter answers `USER_NOTIF`, the thread making the call
//! posts a notification ([`Notifier::post`]) and waits for the supervisor,
//! which reads it (`SECCOMP_IOCTL_NOTIF_RECV`), may put descriptors in the
//! waiting process (`SECCOMP_IOCTL_NOTIF_ADDFD`), and answers it
//! (`SECCOMP_IOCTL_NOTIF_SEND`): an error, a value, or "make the call"
//! (`SECCOMP_USER_NOTIF_FLAG_CONTINUE`).
//!
//! A notification goes through three stages, as Linux's `seccomp_knotif`:
//! posted and unread ([`Stage::Init`]), read and unanswered
//! ([`Stage::Sent`]), and answered ([`Stage::Replied`]). Only a read one can
//! be answered or given descriptors, and exactly once.
//!
//! What ends a wait besides an answer:
//!
//! * A signal. Before the notification is read the wait is interruptible:
//!   the call is cut short, and made again after a handler with
//!   `SA_RESTART` (`-ERESTARTSYS`), or after any handler at all when the
//!   filter was installed with `SECCOMP_FILTER_FLAG_RESTART_BEFORE_RECV`
//!   (`-ERESTARTNOINTR`: nobody has seen it, so making it again is safe).
//!   After it is read the same, unless the filter has
//!   `SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV`: then only a kill ends it.
//! * The listener being closed: every notification not yet answered is
//!   answered `ENOSYS`, and so is every one posted afterwards.
//!
//! The supervisor learns that nobody can post any more -- every thread that
//! had the filter is gone ([`Notifier::orphan`]) -- from `POLLHUP`, and from
//! `ENOENT` where it waits to read.
//!
//! One lock, the notifier's, covers every notification of a filter, as
//! Linux's `notify_lock`. Nothing that can take a descriptor table's lock or
//! drop a file runs under it: installing a descriptor can close one that was
//! there, and that one may be this very listener.

use super::Data;
use crate::error::{LxError, LxResult};
use crate::fs::{FileLike, OpenFlags, PollEvents, PollStatus};
use crate::sync::{Event, EventBus};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use async_trait::async_trait;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::{Context, Poll, Waker};
use lock::Mutex;
use zircon_object::object::*;

/// `sizeof(struct seccomp_notif)`: id, pid, flags and the call.
pub const NOTIF_SIZE: usize = 80;
/// `sizeof(struct seccomp_notif_resp)`: id, val, error, flags.
pub const RESP_SIZE: usize = 24;
/// `sizeof(struct seccomp_data)`.
pub const DATA_SIZE: usize = 64;
/// `SECCOMP_NOTIFY_ADDFD_SIZE_VER0`: the smallest `seccomp_notif_addfd`.
pub const ADDFD_SIZE: usize = 24;

/// `SECCOMP_USER_NOTIF_FLAG_CONTINUE`: make the call after all.
pub const FLAG_CONTINUE: u32 = 1 << 0;
/// `SECCOMP_USER_NOTIF_FD_SYNC_WAKE_UP`: the waiting thread and the
/// supervisor hand the CPU to each other. A hint about where to wake
/// whom, which this scheduler decides by itself, so it is only kept.
pub const FD_SYNC_WAKE_UP: u64 = 1 << 0;
/// `SECCOMP_ADDFD_FLAG_SETFD`: at the descriptor the supervisor names.
pub const ADDFD_FLAG_SETFD: u32 = 1 << 0;
/// `SECCOMP_ADDFD_FLAG_SEND`: and answer the call with it.
pub const ADDFD_FLAG_SEND: u32 = 1 << 1;

/// Where a notification is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    /// Posted, not read.
    Init,
    /// Read, not answered.
    Sent,
    /// Answered.
    Replied,
}

/// A one-shot wake for one waiter: rung, it stays rung until silenced.
#[derive(Default)]
pub struct Bell(Mutex<(bool, Option<Waker>)>);

impl Bell {
    /// Ring it, and wake whoever waits.
    pub fn ring(&self) {
        let waker = {
            let mut b = self.0.lock();
            b.0 = true;
            b.1.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }

    /// Back to quiet.
    fn silence(&self) {
        self.0.lock().0 = false;
    }

    /// Whether it has been rung since it was last silenced.
    pub fn is_rung(&self) -> bool {
        self.0.lock().0
    }

    /// Until it is rung. Not interruptible by itself: put it under
    /// `interruptible_on` or `killable_on`.
    pub fn wait(&self) -> impl Future<Output = ()> + '_ {
        BellWait(self)
    }
}

struct BellWait<'a>(&'a Bell);

impl Future for BellWait<'_> {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut b = (self.0).0.lock();
        if b.0 {
            Poll::Ready(())
        } else {
            b.1 = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

/// A descriptor the supervisor puts in the waiting process
/// (`SECCOMP_IOCTL_NOTIF_ADDFD`), installed by the waiting thread itself, in
/// its own table, as Linux's `seccomp_handle_addfd`.
pub struct AddFd {
    /// The open file.
    pub file: Arc<dyn FileLike>,
    /// The descriptor it goes at (`SETFD`), or the lowest free one.
    pub at: Option<usize>,
    /// `O_CLOEXEC` in `newfd_flags`.
    pub cloexec: bool,
    /// The call is answered with the descriptor (`SEND`).
    pub send: bool,
    /// The descriptor, or why there is none; `None` until it is done.
    result: Mutex<Option<LxResult<usize>>>,
    done: Bell,
}

impl AddFd {
    /// A request for `file`.
    pub fn new(file: Arc<dyn FileLike>, at: Option<usize>, cloexec: bool, send: bool) -> Arc<Self> {
        Arc::new(AddFd {
            file,
            at,
            cloexec,
            send,
            result: Mutex::new(None),
            done: Bell::default(),
        })
    }

    fn finish(&self, r: LxResult<usize>) {
        *self.result.lock() = Some(r);
        self.done.ring();
    }
}

/// A notification as the supervisor reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Notif {
    /// Its id, unique in the filter.
    pub id: u64,
    /// The thread that is waiting, by kernel id; the supervisor sees it in
    /// its own pid namespace.
    pub tid: u64,
    /// The call.
    pub data: Data,
}

impl Notif {
    /// `struct seccomp_notif` with `pid` in it.
    pub fn to_bytes(&self, pid: u32) -> [u8; NOTIF_SIZE] {
        let mut b = [0u8; NOTIF_SIZE];
        b[0..8].copy_from_slice(&self.id.to_ne_bytes());
        b[8..12].copy_from_slice(&pid.to_ne_bytes());
        // flags: none are defined.
        b[16..].copy_from_slice(&self.data.to_bytes());
        b
    }
}

/// What the waiting thread does with its call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Make it (`SECCOMP_USER_NOTIF_FLAG_CONTINUE`).
    Continue,
    /// Do not; this is what goes in the result register: the error, which
    /// the supervisor gives negative, when it gave one, else the value.
    Return(isize),
    /// A signal cut the wait short. `always`: the call is made again after
    /// any handler (`-ERESTARTNOINTR`); else only after one with
    /// `SA_RESTART` (`-ERESTARTSYS`).
    Interrupted {
        /// See above.
        always: bool,
    },
}

/// `ENOSYS` as a result register: what a call nobody can answer gets.
const ENOSYS_RET: isize = -(LxError::ENOSYS as isize);

/// Whether the thread that asked has been doomed by a fatal signal, so the
/// supervisor no longer sees what it asked. A closure rather than the
/// thread, so the notifier's futures do not carry the whole `Thread` type,
/// which proving the syscall futures `Send` would have to walk through.
type Doomed = Box<dyn Fn() -> bool + Send + Sync>;

struct Slot {
    id: u64,
    tid: u64,
    /// The waiting thread, when there is one to ask whether it is dying.
    thread: Option<Doomed>,
    data: Data,
    stage: Stage,
    error: i32,
    val: i64,
    flags: u32,
    addfd: VecDeque<Arc<AddFd>>,
    bell: Arc<Bell>,
}

#[derive(Default)]
struct State {
    /// The listener is open.
    attached: bool,
    next_id: u64,
    slots: Vec<Slot>,
    flags: u64,
}

impl Slot {
    /// Whether its thread still waits for an answer. A killed one is about
    /// to take its notification back, and Linux has taken it back before a
    /// `waitpid` can report the death: to the supervisor it is gone now.
    fn alive(&self) -> bool {
        self.thread.as_ref().is_none_or(|doomed| !doomed())
    }
}

impl State {
    /// The notification `id`, while its thread waits for it.
    fn slot(&mut self, id: u64) -> Option<&mut Slot> {
        self.slots
            .iter_mut()
            .find(|s| s.id == id)
            .filter(|s| s.alive())
    }
}

/// The notifications of one filter, and who waits on them.
pub struct Notifier {
    state: Mutex<State>,
    /// The listener's readiness: `READABLE` while a notification is unread,
    /// `WRITABLE` while one is read and unanswered, `CLOSED` once nobody can
    /// post.
    bus: Arc<Mutex<EventBus>>,
    orphaned: AtomicBool,
    /// `SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV`.
    wait_killable: bool,
    /// `SECCOMP_FILTER_FLAG_RESTART_BEFORE_RECV`.
    restart_before_recv: bool,
}

impl Notifier {
    /// The notifier of a new filter, with its listener open.
    pub fn new(wait_killable: bool, restart_before_recv: bool) -> Arc<Self> {
        Arc::new(Notifier {
            state: Mutex::new(State {
                attached: true,
                // Linux draws the first id at random; any start will do as
                // long as each is used once.
                next_id: 1,
                ..Default::default()
            }),
            bus: EventBus::new(),
            orphaned: AtomicBool::new(false),
            wait_killable,
            restart_before_recv,
        })
    }

    /// Bring the listener's readiness in line with the notifications.
    fn publish(&self, st: &State) {
        let mut want = Event::empty();
        for s in &st.slots {
            match s.stage {
                Stage::Init => want |= Event::READABLE,
                Stage::Sent => want |= Event::WRITABLE,
                Stage::Replied => {}
            }
        }
        if self.orphaned.load(Ordering::Acquire) {
            want |= Event::CLOSED;
        }
        let all = Event::READABLE | Event::WRITABLE | Event::CLOSED;
        let mut bus = self.bus.lock();
        let now = bus.events() & all;
        if now != want {
            bus.change(now & !want, want & !now);
        }
    }

    /// Every thread that had the filter is gone: nobody will post again.
    pub fn orphan(&self) {
        self.orphaned.store(true, Ordering::Release);
        let st = self.state.lock();
        self.publish(&st);
    }

    /// Whether the listener is still open.
    pub fn is_attached(&self) -> bool {
        self.state.lock().attached
    }

    /// Whether [`Self::orphan`] has happened.
    pub fn is_orphaned(&self) -> bool {
        self.orphaned.load(Ordering::Acquire)
    }

    /// The listener is closed (`seccomp_notify_detach`): every notification
    /// not answered yet is answered `ENOSYS`, as is every later one.
    pub fn detach(&self) {
        let mut st = self.state.lock();
        st.attached = false;
        for s in st.slots.iter_mut().filter(|s| s.stage != Stage::Replied) {
            s.stage = Stage::Replied;
            s.error = -(LxError::ENOSYS as i32);
            s.val = 0;
            s.flags = 0;
            s.bell.ring();
        }
        self.publish(&st);
    }

    /// The thread `tid` asks about the call `data`: `None` when nobody is
    /// listening any more, which is `ENOSYS`.
    pub fn post(self: &Arc<Self>, tid: u64, data: Data) -> Option<Ticket> {
        self.post_from(tid, None, data)
    }

    /// [`Self::post`] by `thread`, which the supervisor stops seeing the
    /// moment it is killed.
    pub fn post_by(
        self: &Arc<Self>,
        thread: &Arc<zircon_object::task::Thread>,
        data: Data,
    ) -> Option<Ticket> {
        let weak = Arc::downgrade(thread);
        let doomed: Doomed = Box::new(move || {
            weak.upgrade()
                .is_none_or(|t| crate::process::fatal_signal_pending(&t))
        });
        self.post_from(thread.id(), Some(doomed), data)
    }

    fn post_from(self: &Arc<Self>, tid: u64, thread: Option<Doomed>, data: Data) -> Option<Ticket> {
        let mut st = self.state.lock();
        if !st.attached {
            return None;
        }
        let id = st.next_id;
        st.next_id = st.next_id.wrapping_add(1);
        let bell = Arc::new(Bell::default());
        if st.slots.try_reserve(1).is_err() {
            return None;
        }
        st.slots.push(Slot {
            id,
            tid,
            thread,
            data,
            stage: Stage::Init,
            error: 0,
            val: 0,
            flags: 0,
            addfd: VecDeque::new(),
            bell: bell.clone(),
        });
        // A sync wake of the supervisor: the poster waits for the answer
        // next ([`ask`]).
        kernel_hal::thread::wake_sync(|| self.publish(&st));
        Some(Ticket {
            notifier: self.clone(),
            id,
            bell,
        })
    }

    /// `SECCOMP_IOCTL_NOTIF_RECV` without waiting: the oldest unread
    /// notification, now read; `None` when there is none yet; `ENOENT` when
    /// there is none and nobody can post one.
    pub fn try_recv(&self) -> LxResult<Option<Notif>> {
        let mut st = self.state.lock();
        let found = st
            .slots
            .iter_mut()
            .find(|s| s.stage == Stage::Init && s.alive())
            .map(|s| {
                s.stage = Stage::Sent;
                // A thread that waits killably once read waits so from here:
                // it is told to look again. A sync wake: it only waits again,
                // and the supervisor goes on to answer it.
                kernel_hal::thread::wake_sync(|| s.bell.ring());
                Notif {
                    id: s.id,
                    tid: s.tid,
                    data: s.data,
                }
            });
        if found.is_some() {
            self.publish(&st);
            return Ok(found);
        }
        if self.is_orphaned() {
            return Err(LxError::ENOENT);
        }
        Ok(None)
    }

    /// `SECCOMP_IOCTL_NOTIF_RECV`: wait for an unread notification, and
    /// read it. A signal ends the wait (`EINTR`).
    pub async fn recv(&self) -> LxResult<Notif> {
        loop {
            if let Some(n) = self.try_recv()? {
                return Ok(n);
            }
            crate::sync::wait_for_event(self.bus.clone(), Event::READABLE | Event::CLOSED).await?;
        }
    }

    /// The supervisor could not be told of `id` (its buffer faulted): it
    /// goes back to unread, to be read again, if nothing has happened to it.
    pub fn unrecv(&self, id: u64) {
        let mut st = self.state.lock();
        if let Some(s) = st.slot(id).filter(|s| s.stage == Stage::Sent) {
            s.stage = Stage::Init;
            // A thread that went killable when it was read goes back to an
            // interruptible wait ("make sure it's not stuck").
            s.bell.ring();
            self.publish(&st);
        }
    }

    /// `SECCOMP_IOCTL_NOTIF_SEND`.
    pub fn send(&self, id: u64, val: i64, error: i32, flags: u32) -> LxResult {
        if flags & !FLAG_CONTINUE != 0 {
            return Err(LxError::EINVAL);
        }
        if flags & FLAG_CONTINUE != 0 && (error != 0 || val != 0) {
            return Err(LxError::EINVAL);
        }
        let mut st = self.state.lock();
        let s = st.slot(id).ok_or(LxError::ENOENT)?;
        // Exactly one answer.
        if s.stage != Stage::Sent {
            return Err(LxError::EINPROGRESS);
        }
        s.stage = Stage::Replied;
        s.error = error;
        s.val = val;
        s.flags = flags;
        s.bell.ring();
        self.publish(&st);
        Ok(())
    }

    /// `SECCOMP_IOCTL_NOTIF_ID_VALID`: whether `id` is read and its thread
    /// still waits for the answer.
    pub fn id_valid(&self, id: u64) -> LxResult {
        let mut st = self.state.lock();
        match st.slot(id) {
            Some(s) if s.stage == Stage::Sent => Ok(()),
            _ => Err(LxError::ENOENT),
        }
    }

    /// `SECCOMP_IOCTL_NOTIF_SET_FLAGS`.
    pub fn set_flags(&self, flags: u64) -> LxResult {
        if flags & !FD_SYNC_WAKE_UP != 0 {
            return Err(LxError::EINVAL);
        }
        self.state.lock().flags = flags;
        Ok(())
    }

    /// Queue `req` on the read notification `id`, for its thread to install.
    fn queue_addfd(&self, id: u64, req: &Arc<AddFd>) -> LxResult {
        let mut st = self.state.lock();
        let s = st.slot(id).ok_or(LxError::ENOENT)?;
        // Not before the supervisor has read it, nor once it is answered.
        if s.stage != Stage::Sent {
            return Err(LxError::EINPROGRESS);
        }
        if req.send {
            // One answer, and it comes after the other descriptors.
            if !s.addfd.is_empty() {
                return Err(LxError::EBUSY);
            }
            s.stage = Stage::Replied;
        }
        s.addfd.try_reserve(1).map_err(|_| LxError::ENOMEM)?;
        s.addfd.push_back(req.clone());
        // Sync wakes: the supervisor waits for the descriptor next
        // ([`Self::addfd`]).
        let bell = s.bell.clone();
        kernel_hal::thread::wake_sync(|| {
            bell.ring();
            self.publish(&st);
        });
        Ok(())
    }

    /// The supervisor gave up waiting for `req`: take it back if its thread
    /// has not started on it, and say whether it did.
    fn withdraw_addfd(&self, id: u64, req: &Arc<AddFd>) -> bool {
        let mut st = self.state.lock();
        let Some(s) = st.slot(id) else {
            return false;
        };
        let Some(at) = s.addfd.iter().position(|r| Arc::ptr_eq(r, req)) else {
            return false;
        };
        s.addfd.remove(at);
        // Answered by the descriptor, which will not come: read again, to
        // be answered another way.
        if req.send && s.stage == Stage::Replied {
            s.stage = Stage::Sent;
        }
        self.publish(&st);
        true
    }

    /// `SECCOMP_IOCTL_NOTIF_ADDFD`: the descriptor the waiting thread got
    /// for `req`. A signal before it started on it takes it back (`EINTR`),
    /// and with `SEND` the notification is unanswered again.
    pub async fn addfd(&self, id: u64, req: Arc<AddFd>) -> LxResult<usize> {
        self.queue_addfd(id, &req)?;
        let waited = crate::process::interruptible(req.done.wait()).await;
        if waited.is_err() && self.withdraw_addfd(id, &req) {
            return Err(LxError::EINTR);
        }
        // Done, or under way and so done in a moment.
        req.done.wait().await;
        let r = req.result.lock().take();
        r.unwrap_or(Err(LxError::ESRCH))
    }

    /// `seccomp_notify_poll`.
    pub fn poll(&self) -> PollStatus {
        let st = self.state.lock();
        PollStatus {
            read: st.slots.iter().any(|s| s.stage == Stage::Init),
            write: st.slots.iter().any(|s| s.stage == Stage::Sent),
            error: false,
            hangup: self.is_orphaned(),
        }
    }

    /// How many notifications there are, in any stage.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.state.lock().slots.len()
    }
}

/// What a waiting thread does next ([`Ticket::step`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Wait for the bell; only a kill ends the wait when `killable`.
    Wait {
        /// See above.
        killable: bool,
    },
    /// The wait is over.
    Done(Answer),
}

/// A posted notification, held by the thread that waits for its answer.
/// Dropping it takes the notification back, however the wait ended.
pub struct Ticket {
    notifier: Arc<Notifier>,
    id: u64,
    bell: Arc<Bell>,
}

impl Ticket {
    /// The id the supervisor sees.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// What there is to do now: install the descriptors queued for this
    /// thread with `install`, then either the answer or a wait.
    pub fn step(&self, install: &mut dyn FnMut(&AddFd) -> LxResult<usize>) -> Step {
        let n = &self.notifier;
        loop {
            let req = {
                let mut st = n.state.lock();
                self.bell.silence();
                let killable = n.wait_killable;
                let Some(s) = st.slots.iter_mut().find(|s| s.id == self.id) else {
                    return Step::Done(Answer::Return(ENOSYS_RET));
                };
                match s.addfd.pop_front() {
                    Some(req) => req,
                    None if s.stage == Stage::Replied => {
                        return Step::Done(if s.flags & FLAG_CONTINUE != 0 {
                            Answer::Continue
                        } else if s.error != 0 {
                            Answer::Return(s.error as isize)
                        } else {
                            Answer::Return(s.val as isize)
                        });
                    }
                    None => {
                        return Step::Wait {
                            killable: killable && s.stage >= Stage::Sent,
                        }
                    }
                }
            };
            // Out of the lock: see the module's notes.
            let r = install(&req);
            {
                let mut st = n.state.lock();
                let s = st.slots.iter_mut().find(|s| s.id == self.id);
                if let (Some(s), true) = (s, req.send) {
                    match r {
                        Ok(fd) => {
                            s.flags = 0;
                            s.error = 0;
                            s.val = fd as i64;
                        }
                        // Not answered after all: the supervisor may try
                        // again, or answer another way.
                        Err(_) => s.stage = Stage::Sent,
                    }
                    n.publish(&st);
                }
            }
            req.finish(r);
        }
    }

    /// A signal (`killed`: a kill) ended a wait that [`Self::step`] asked
    /// for with `was_killable`. `None`: keep waiting, killably now -- the
    /// supervisor read it in the meantime and the filter wants that.
    ///
    /// Otherwise the notification goes, in the same lock that decided it
    /// (`interrupted:` in `seccomp_do_user_notification`): a supervisor
    /// that read it after the decision would answer a call that is being
    /// made again, and its restart would be read twice.
    pub fn interrupted(&self, was_killable: bool) -> Option<Answer> {
        let n = &self.notifier;
        let (answer, left) = {
            let mut st = n.state.lock();
            let at = st.slots.iter().position(|s| s.id == self.id);
            let stage = at.map_or(Stage::Replied, |at| st.slots[at].stage);
            if !was_killable && n.wait_killable && stage >= Stage::Sent {
                return None;
            }
            let left = at.map(|at| st.slots.remove(at).addfd);
            n.publish(&st);
            let always = n.restart_before_recv && stage == Stage::Init;
            (Answer::Interrupted { always }, left)
        };
        for req in left.into_iter().flatten() {
            req.finish(Err(LxError::ESRCH));
        }
        Some(answer)
    }

    /// Until there is something new for [`Self::step`].
    pub fn wait(&self) -> impl Future<Output = ()> + '_ {
        self.bell.wait()
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let n = &self.notifier;
        let left = {
            let mut st = n.state.lock();
            let Some(at) = st.slots.iter().position(|s| s.id == self.id) else {
                return;
            };
            let s = st.slots.remove(at);
            n.publish(&st);
            s.addfd
        };
        // The thread went away before it got to them.
        for req in left {
            req.finish(Err(LxError::ESRCH));
        }
    }
}

/// The thread `thread` asks `notifier` about its call `data`, and waits
/// for the answer (`seccomp_do_user_notification`): what it does with the
/// call. Descriptors the supervisor sends meanwhile go in its process's
/// table.
pub async fn ask(
    notifier: &Arc<Notifier>,
    thread: &Arc<zircon_object::task::Thread>,
    data: Data,
) -> Answer {
    use crate::process::{interruptible_on, killable_on, ProcessExt};
    let Some(ticket) = notifier.post_by(thread, data) else {
        return Answer::Return(ENOSYS_RET);
    };
    let proc = thread.proc().linux();
    loop {
        match ticket.step(&mut |r| install(proc, r)) {
            Step::Done(a) => return a,
            Step::Wait { killable } => {
                let ended = if killable {
                    use crate::thread::ThreadExt;
                    let ext = thread.linux_ext();
                    ext.inspect(|e| e.set_killable_wait(true));
                    let killed = killable_on(thread, ticket.wait()).await.is_none();
                    ext.inspect(|e| e.set_killable_wait(false));
                    killed
                } else {
                    interruptible_on(thread, ticket.wait()).await.is_err()
                };
                if ended {
                    if let Some(a) = ticket.interrupted(killable) {
                        return a;
                    }
                }
            }
        }
    }
}

/// Put `req`'s file in `proc`'s table (`receive_fd`, `receive_fd_replace`):
/// the lowest free descriptor, `EMFILE` past `RLIMIT_NOFILE`; or the one it
/// names, `EBADF` past the limit, closing what was there.
pub fn install(proc: &crate::process::LinuxProcess, req: &AddFd) -> LxResult<usize> {
    match req.at {
        None => proc
            .add_file_cloexec(req.file.clone(), req.cloexec)
            .map(usize::from),
        Some(fd) => {
            if fd as u64 >= proc.file_limit().cur {
                return Err(LxError::EBADF);
            }
            // What was there is closed out here, out of every lock.
            let _old = proc.replace_file(fd.into(), req.file.clone(), req.cloexec)?;
            Ok(fd)
        }
    }
}

/// The descriptor `SECCOMP_FILTER_FLAG_NEW_LISTENER` answers: an anonymous
/// `seccomp notify` file whose ioctls are answered in `linux-syscall`.
pub struct Listener {
    base: KObjectBase,
    notifier: Arc<Notifier>,
    flags: Mutex<OpenFlags>,
}

impl_kobject!(Listener);

impl Listener {
    /// The listener of `notifier`, open for reading and writing.
    pub fn new(notifier: Arc<Notifier>) -> Arc<Self> {
        Arc::new(Listener {
            base: KObjectBase::new(),
            notifier,
            flags: Mutex::new(OpenFlags::RDWR),
        })
    }

    /// What it listens to.
    pub fn notifier(&self) -> &Arc<Notifier> {
        &self.notifier
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.notifier.detach();
    }
}

#[async_trait]
impl FileLike for Listener {
    fn flags(&self) -> OpenFlags {
        *self.flags.lock()
    }

    fn link_name(&self) -> String {
        String::from("anon_inode:seccomp notify")
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        self.flags.lock().take_settable(f);
        Ok(())
    }

    async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    fn write(&self, _buf: &[u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::ESPIPE)
    }

    fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        Ok(self.notifier.poll())
    }

    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        loop {
            let s = self.notifier.poll();
            if (events.wants_read() && s.read) || (events.wants_write() && s.write) || s.hangup {
                return Ok(s);
            }
            let mask = crate::fs::poll_events_to_bus_mask(events);
            crate::sync::wait_for_event(self.notifier.bus.clone(), mask).await?;
        }
    }

    fn subscribe_readiness(
        &self,
        events: PollEvents,
        waker: &Waker,
    ) -> Option<crate::sync::ReadinessSub> {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_readiness_on(
            &self.notifier.bus,
            mask,
            waker,
        ))
    }

    /// Answered in `linux-syscall` (`task/seccomp_notify.rs`), which has the
    /// descriptor tables and the pid namespaces.
    fn ioctl(&self, _request: usize, _arg1: usize, _arg2: usize, _arg3: usize) -> LxResult<usize> {
        Err(LxError::ENOTTY)
    }
}

#[cfg(test)]
mod tests;
