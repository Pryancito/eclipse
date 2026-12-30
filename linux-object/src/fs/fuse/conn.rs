//! A FUSE connection: the requests of one mounted filesystem on their way
//! to its server and back.
//!
//! A request is made by whoever calls into the filesystem -- a system call,
//! from the synchronous VFS -- and waits for its answer as a request to any
//! other filesystem a process serves does: parked between looks
//! (`SyncWait`), its CPU kicked when the answer is written. The server reads
//! requests from `/dev/fuse` and writes answers there ([`super::dev`]).
//!
//! A wait never outlives what can end it. A signal that the caller would
//! take interrupts the request (`FUSE_INTERRUPT`, for the server to answer
//! or not), unless the server said it does not take interrupts. A signal
//! that kills the caller ends the wait at once: a request the server has
//! not read is taken back, one it has read is left to it, and its answer,
//! when it comes, is thrown away. Linux makes the killed caller wait for
//! that answer; here a server that never answers leaves no process that
//! cannot be killed. And when the server goes -- every `/dev/fuse` file of
//! the connection closed, or the connection aborted through `fusectl` or an
//! unmount -- every request out is ended with `ECONNABORTED` and every one
//! after with `ENOTCONN`.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use kernel_hal::thread::{KickSlot, SyncWait};
use lock::Mutex;
use zircon_object::task::Thread;

use super::abi::{self, Body, InHeader, OutHeader};
use crate::error::LxError;
use crate::process::ProcessExt;
use crate::sync::{Event, EventBus};
use zircon_object::object::KernelObject;

/// What a request got back: the server's payload, or an `errno`.
pub type Reply = Result<Vec<u8>, LxError>;

/// Where a request is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Queued, not read by the server yet.
    Pending,
    /// Read by the server, waiting for its answer.
    Sent,
    /// Answered, or ended without one.
    Done,
}

pub struct Req {
    unique: u64,
    opcode: u32,
    /// The whole request as the server reads it, header included.
    msg: Vec<u8>,
    /// The longest payload its answer may carry, and whether a shorter one
    /// is fine too (a read's, a link's target) or only exactly that long.
    out_max: usize,
    out_var: bool,
    /// The thread waiting for the answer, if one does.
    caller: Option<Weak<Thread>>,
    st: Mutex<ReqState>,
    kick: KickSlot,
}

struct ReqState {
    phase: Phase,
    /// The caller took a signal while this was out.
    interrupted: bool,
    /// The caller is gone (killed): an answer is thrown away.
    orphan: bool,
    answer: Option<Reply>,
}

impl Req {
    /// Whether the thread that asked is dead or dying: a request not read
    /// yet is not shown to the server (`fuse_dev_do_read` never sees one
    /// the killed caller already took back), even if the caller's own wait
    /// has not woken to take it back yet.
    fn caller_gone(&self) -> bool {
        match &self.caller {
            None => false,
            Some(w) => w
                .upgrade()
                .is_none_or(|t| crate::process::fatal_signal_pending(&t)),
        }
    }

    fn finish(&self, answer: Reply) {
        let mut st = self.st.lock();
        if st.phase == Phase::Done {
            return;
        }
        st.phase = Phase::Done;
        st.answer = Some(answer);
        drop(st);
        self.kick.kick();
    }
}

/// What `INIT` settled.
#[derive(Clone, Copy, Debug)]
pub struct Init {
    pub minor: u32,
    pub flags: u32,
    pub max_write: u32,
    pub max_read: u32,
}

struct State {
    connected: bool,
    initialized: bool,
    /// `INIT` was refused or answered wrongly: every request is refused.
    conn_error: bool,
    init: Init,
    next_unique: u64,
    pending: VecDeque<Arc<Req>>,
    /// Requests whose `INTERRUPT` is to be read, first of all.
    interrupts: VecDeque<Arc<Req>>,
    /// `(nodeid, nlookup)` to forget, read before the requests.
    forgets: VecDeque<(u64, u64)>,
    processing: BTreeMap<u64, Arc<Req>>,
    /// `/dev/fuse` files attached: the last one closed aborts.
    devs: usize,
}

/// One connection: what a `/dev/fuse` file is attached to by a mount.
pub struct Conn {
    /// Its number in `fusectl`: the mount's `st_dev`.
    pub dev: usize,
    st: Mutex<State>,
    /// Readable while there is a request to read; error once aborted.
    pub bus: Arc<Mutex<EventBus>>,
    pub no_interrupt: AtomicBool,
    pub no_create: AtomicBool,
    pub no_flush: AtomicBool,
    pub no_access: AtomicBool,
    pub no_open: AtomicBool,
    pub no_opendir: AtomicBool,
    pub no_fsync: AtomicBool,
    pub no_fallocate: AtomicBool,
    pub no_rename2: AtomicBool,
    pub no_lseek: AtomicBool,
    pub no_xattr: AtomicBool,
    /// Who mounted it: the only caller let in without `allow_other`.
    pub user_id: u32,
    pub group_id: u32,
    pub allow_other: bool,
    pub default_permissions: bool,
    /// Requests waiting for their answer, for `fusectl`'s `waiting`.
    pub waiting: AtomicU32,
    /// The filesystem it serves, for a second mount by the same `fd`.
    pub fs: Mutex<Weak<super::node::FuseFs>>,
    /// Interrupts the server was told about, for the tests.
    pub interrupts_sent: AtomicU64,
    /// `fusectl`'s `max_background` and `congestion_threshold`: kept and
    /// shown, as the limits Linux applies to background requests.
    pub max_background: AtomicU32,
    pub congestion_threshold: AtomicU32,
}

/// How many connections there are, for `fusectl` and the path cache.
static LIVE: AtomicU32 = AtomicU32::new(0);
static CONNS: Mutex<BTreeMap<usize, Weak<Conn>>> = Mutex::new(BTreeMap::new());

/// Whether a filesystem of `st_dev` `dev` is a FUSE mount's, whose names
/// only its server knows: the path cache keeps none of them.
pub fn is_fuse_dev(dev: usize) -> bool {
    LIVE.load(Ordering::Relaxed) != 0 && CONNS.lock().contains_key(&dev)
}

/// How many connections are alive.
pub fn live() -> u32 {
    LIVE.load(Ordering::Relaxed)
}

/// The connections alive, by number: `fusectl`'s directories.
pub fn all() -> Vec<Arc<Conn>> {
    CONNS.lock().values().filter_map(Weak::upgrade).collect()
}

/// The connection numbered `dev`.
pub fn by_dev(dev: usize) -> Option<Arc<Conn>> {
    CONNS.lock().get(&dev).and_then(Weak::upgrade)
}

impl Drop for Conn {
    fn drop(&mut self) {
        CONNS.lock().remove(&self.dev);
        LIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The caller of a request, as its header says it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Caller {
    pub uid: u32,
    pub gid: u32,
    pub pid: u32,
}

impl Caller {
    /// The thread calling, by its filesystem ids, and its process.
    pub fn current() -> Self {
        let Some(arc) = kernel_hal::thread::get_current_thread() else {
            return Self::default();
        };
        let Ok(thread) = arc.downcast::<Thread>() else {
            return Self::default();
        };
        let proc = thread.proc();
        let Some(lp) = proc.try_linux() else {
            return Self::default();
        };
        let c = lp.credentials();
        Self {
            uid: c.fsuid,
            gid: c.fsgid,
            pid: proc.id() as u32,
        }
    }
}

fn current_thread() -> Option<Arc<Thread>> {
    kernel_hal::thread::get_current_thread()?
        .downcast::<Thread>()
        .ok()
}

impl Conn {
    pub fn new(
        user_id: u32,
        group_id: u32,
        allow_other: bool,
        default_permissions: bool,
        max_read: u32,
    ) -> Arc<Self> {
        let dev = rcore_fs::vfs::anon_dev();
        let conn = Arc::new(Self {
            dev,
            st: Mutex::new(State {
                connected: true,
                initialized: false,
                conn_error: false,
                init: Init {
                    minor: 0,
                    flags: 0,
                    max_write: 4096,
                    max_read,
                },
                next_unique: 0,
                pending: VecDeque::new(),
                interrupts: VecDeque::new(),
                forgets: VecDeque::new(),
                processing: BTreeMap::new(),
                devs: 1,
            }),
            bus: EventBus::new(),
            no_interrupt: AtomicBool::new(false),
            no_create: AtomicBool::new(false),
            no_flush: AtomicBool::new(false),
            no_access: AtomicBool::new(false),
            no_open: AtomicBool::new(false),
            no_opendir: AtomicBool::new(false),
            no_fsync: AtomicBool::new(false),
            no_fallocate: AtomicBool::new(false),
            no_rename2: AtomicBool::new(false),
            no_lseek: AtomicBool::new(false),
            no_xattr: AtomicBool::new(false),
            user_id,
            group_id,
            allow_other,
            default_permissions,
            waiting: AtomicU32::new(0),
            fs: Mutex::new(Weak::new()),
            interrupts_sent: AtomicU64::new(0),
            // `FUSE_DEFAULT_MAX_BACKGROUND` and three quarters of it.
            max_background: AtomicU32::new(12),
            congestion_threshold: AtomicU32::new(9),
        });
        CONNS.lock().insert(dev, Arc::downgrade(&conn));
        LIVE.fetch_add(1, Ordering::Relaxed);
        conn
    }

    pub fn connected(&self) -> bool {
        self.st.lock().connected
    }

    /// Whether the server answered `INIT`.
    pub fn initialized(&self) -> bool {
        self.st.lock().initialized
    }

    /// Whether the server has something to read.
    pub fn has_requests(&self) -> bool {
        Self::readable(&self.st.lock())
    }

    pub fn init(&self) -> Init {
        self.st.lock().init
    }

    /// The `/dev/fuse` files attached to it, one more.
    pub fn attach_dev(&self) -> bool {
        let mut st = self.st.lock();
        if !st.connected {
            return false;
        }
        st.devs += 1;
        true
    }

    /// One of its `/dev/fuse` files closed: the last one aborts it.
    pub fn detach_dev(&self) {
        let last = {
            let mut st = self.st.lock();
            st.devs = st.devs.saturating_sub(1);
            st.devs == 0
        };
        if last {
            self.abort();
        }
    }

    /// End the connection: every request out ends, every later one is
    /// `ENOTCONN`, and the server's reads say `ENODEV`.
    pub fn abort(&self) {
        let ended: Vec<Arc<Req>> = {
            let mut st = self.st.lock();
            if !st.connected {
                return;
            }
            st.connected = false;
            st.interrupts.clear();
            st.forgets.clear();
            let mut ended: Vec<Arc<Req>> = st.pending.drain(..).collect();
            ended.extend(core::mem::take(&mut st.processing).into_values());
            ended
        };
        for req in ended {
            req.finish(Err(LxError::ECONNABORTED));
        }
        self.bus
            .lock()
            .change(Event::empty(), Event::READABLE | Event::ERROR);
    }

    fn readable(st: &State) -> bool {
        !st.interrupts.is_empty()
            || !st.forgets.is_empty()
            || st.pending.iter().any(|r| !r.caller_gone())
    }

    fn update_bus(&self, st: &State) {
        let on = Self::readable(st);
        let mut bus = self.bus.lock();
        if on {
            bus.change(Event::empty(), Event::READABLE);
        } else if st.connected {
            bus.change(Event::READABLE, Event::empty());
        }
    }

    /// Queue `INIT`, the first request of every connection. Nobody waits for
    /// it: its answer is taken in by the write that brings it.
    pub fn send_init(self: &Arc<Self>) {
        let body = Body::new()
            .u32(abi::KERNEL_VERSION)
            .u32(abi::KERNEL_MINOR_VERSION)
            .u32(128 * 1024)
            .u32(
                abi::ASYNC_READ
                    | abi::ATOMIC_O_TRUNC
                    | abi::BIG_WRITES
                    | abi::ASYNC_DIO
                    | abi::NO_OPEN_SUPPORT
                    | abi::PARALLEL_DIROPS
                    | abi::MAX_PAGES
                    | abi::NO_OPENDIR_SUPPORT
                    | abi::INIT_EXT,
            )
            .u32(0)
            .zeros(44);
        let req = self.make(abi::INIT, 0, Caller::default(), body.0, 64, true, true);
        let mut st = self.st.lock();
        st.pending.push_back(req);
        self.update_bus(&st);
    }

    #[allow(clippy::too_many_arguments)]
    fn make(
        &self,
        opcode: u32,
        nodeid: u64,
        caller: Caller,
        body: Vec<u8>,
        out_max: usize,
        out_var: bool,
        background: bool,
    ) -> Arc<Req> {
        let unique = {
            let mut st = self.st.lock();
            st.next_unique += 2;
            st.next_unique
        };
        let mut msg = Vec::with_capacity(abi::IN_HEADER + body.len());
        InHeader {
            len: (abi::IN_HEADER + body.len()) as u32,
            opcode,
            unique,
            nodeid,
            uid: caller.uid,
            gid: caller.gid,
            pid: caller.pid,
        }
        .put(&mut msg);
        msg.extend_from_slice(&body);
        Arc::new(Req {
            unique,
            opcode,
            msg,
            out_max,
            out_var,
            caller: if background {
                None
            } else {
                current_thread().map(|t| Arc::downgrade(&t))
            },
            st: Mutex::new(ReqState {
                phase: Phase::Pending,
                interrupted: false,
                orphan: background,
                answer: None,
            }),
            kick: KickSlot::new(),
        })
    }

    /// Queue `(nodeid, nlookup)` to be forgotten. Nothing comes back.
    pub fn forget(&self, nodeid: u64, nlookup: u64) {
        if nodeid == 0 || nlookup == 0 {
            return;
        }
        let mut st = self.st.lock();
        if !st.connected || !st.initialized {
            return;
        }
        st.forgets.push_back((nodeid, nlookup));
        self.update_bus(&st);
    }

    /// Send a request nobody waits for (`RELEASE`): its answer is dropped.
    pub fn send_background(&self, opcode: u32, nodeid: u64, body: Vec<u8>) {
        let req = self.make(opcode, nodeid, Caller::current(), body, 0, true, true);
        let mut st = self.st.lock();
        if !st.connected || !st.initialized || st.conn_error {
            return;
        }
        st.pending.push_back(req);
        self.update_bus(&st);
    }

    /// Ask the server and wait for its answer: the payload, at most
    /// `out_max` bytes (exactly that many unless `out_var`), or the
    /// `errno` it said or the wait ended with.
    pub fn call(
        self: &Arc<Self>,
        opcode: u32,
        nodeid: u64,
        body: Vec<u8>,
        out_max: usize,
        out_var: bool,
    ) -> Reply {
        self.call_as(opcode, nodeid, Caller::current(), body, out_max, out_var)
    }

    pub fn call_as(
        self: &Arc<Self>,
        opcode: u32,
        nodeid: u64,
        caller: Caller,
        body: Vec<u8>,
        out_max: usize,
        out_var: bool,
    ) -> Reply {
        let thread = current_thread();
        self.wait_initialized(thread.as_ref())?;
        let req = self.make(opcode, nodeid, caller, body, out_max, out_var, false);
        {
            let mut st = self.st.lock();
            if !st.connected {
                return Err(LxError::ENOTCONN);
            }
            if st.conn_error {
                return Err(LxError::ECONNREFUSED);
            }
            st.pending.push_back(req.clone());
            self.update_bus(&st);
        }
        self.waiting.fetch_add(1, Ordering::Relaxed);
        let answer = self.wait_answer(&req, thread.as_ref());
        self.waiting.fetch_sub(1, Ordering::Relaxed);
        answer
    }

    /// Before `INIT` is answered requests wait for it, killably.
    fn wait_initialized(&self, thread: Option<&Arc<Thread>>) -> Result<(), LxError> {
        let mut wait = SyncWait::new();
        loop {
            {
                let st = self.st.lock();
                if !st.connected {
                    return Err(LxError::ENOTCONN);
                }
                if st.initialized {
                    return if st.conn_error {
                        Err(LxError::ECONNREFUSED)
                    } else {
                        Ok(())
                    };
                }
            }
            if thread.is_some_and(crate::process::fatal_signal_pending) {
                return Err(LxError::EINTR);
            }
            crate::fs::served::between_looks(&mut wait);
        }
    }

    fn wait_answer(&self, req: &Arc<Req>, thread: Option<&Arc<Thread>>) -> Reply {
        let mut wait = SyncWait::new();
        loop {
            req.kick.park_here();
            {
                let mut st = req.st.lock();
                if let Some(answer) = st.answer.take() {
                    drop(st);
                    req.kick.leave();
                    return answer;
                }
                if let Some(thread) = thread {
                    let signalled = crate::process::check_signals_of(thread).is_err();
                    if signalled && !st.interrupted && !self.no_interrupt.load(Ordering::Relaxed) {
                        st.interrupted = true;
                        if st.phase == Phase::Sent {
                            drop(st);
                            let _ = self.queue_interrupt(req);
                            st = req.st.lock();
                        }
                    }
                    if signalled && crate::process::fatal_signal_pending(thread) {
                        match st.phase {
                            Phase::Pending => {
                                st.phase = Phase::Done;
                                drop(st);
                                let mut c = self.st.lock();
                                c.pending.retain(|r| !Arc::ptr_eq(r, req));
                                self.update_bus(&c);
                            }
                            _ => {
                                st.orphan = true;
                                drop(st);
                            }
                        }
                        req.kick.leave();
                        return Err(LxError::EINTR);
                    }
                }
            }
            crate::fs::served::until_kicked(&mut wait);
        }
    }

    /// Have the server read an `INTERRUPT` for `req`, unless one is already
    /// queued. `EINVAL` when `req` was never interrupted.
    fn queue_interrupt(&self, req: &Arc<Req>) -> Result<(), LxError> {
        if !req.st.lock().interrupted {
            return Err(LxError::EINVAL);
        }
        let mut st = self.st.lock();
        if !st.connected {
            return Ok(());
        }
        if !st.interrupts.iter().any(|r| Arc::ptr_eq(r, req)) {
            st.interrupts.push_back(req.clone());
        }
        self.update_bus(&st);
        Ok(())
    }

    /// What the server reads next, if anything is to be read, in a buffer of
    /// `room` bytes: an interrupt before a forget before a request. A
    /// request too long for the buffer is ended (`E2BIG`) and the next one
    /// tried, as Linux does.
    pub fn take(&self, room: usize) -> Result<Option<Vec<u8>>, LxError> {
        let mut st = self.st.lock();
        if !st.connected {
            return Err(LxError::ENODEV);
        }
        let need =
            abi::MIN_READ_BUFFER.max(abi::IN_HEADER + abi::WRITE_IN + st.init.max_write as usize);
        if room < need {
            return Err(LxError::EINVAL);
        }
        if let Some(req) = st.interrupts.pop_front() {
            self.update_bus(&st);
            drop(st);
            self.interrupts_sent.fetch_add(1, Ordering::Relaxed);
            let mut msg = Vec::with_capacity(abi::IN_HEADER + 8);
            InHeader {
                len: (abi::IN_HEADER + 8) as u32,
                opcode: abi::INTERRUPT,
                unique: req.unique | abi::INT_REQ_BIT,
                ..InHeader::default()
            }
            .put(&mut msg);
            msg.extend_from_slice(&req.unique.to_le_bytes());
            return Ok(Some(msg));
        }
        if !st.forgets.is_empty() && (st.pending.is_empty() || st.forgets.len() > 16) {
            let mut msg;
            if st.forgets.len() == 1 || st.init.minor < 16 {
                let (nodeid, nlookup) = st.forgets.pop_front().unwrap();
                msg = Vec::with_capacity(abi::IN_HEADER + 8);
                InHeader {
                    len: (abi::IN_HEADER + 8) as u32,
                    opcode: abi::FORGET,
                    unique: 0,
                    nodeid,
                    ..InHeader::default()
                }
                .put(&mut msg);
                msg.extend_from_slice(&nlookup.to_le_bytes());
            } else {
                let n = st
                    .forgets
                    .len()
                    .min((room - abi::IN_HEADER - 8) / 16)
                    .min(4096);
                let len = abi::IN_HEADER + 8 + 16 * n;
                msg = Vec::with_capacity(len);
                InHeader {
                    len: len as u32,
                    opcode: abi::BATCH_FORGET,
                    unique: 0,
                    ..InHeader::default()
                }
                .put(&mut msg);
                msg.extend_from_slice(&(n as u32).to_le_bytes());
                msg.extend_from_slice(&0u32.to_le_bytes());
                for _ in 0..n {
                    let (nodeid, nlookup) = st.forgets.pop_front().unwrap();
                    msg.extend_from_slice(&nodeid.to_le_bytes());
                    msg.extend_from_slice(&nlookup.to_le_bytes());
                }
            }
            self.update_bus(&st);
            return Ok(Some(msg));
        }
        while let Some(req) = st.pending.pop_front() {
            if req.caller_gone() {
                req.finish(Err(LxError::EINTR));
                continue;
            }
            if req.msg.len() > room {
                drop(st);
                req.finish(Err(LxError::E2BIG));
                st = self.st.lock();
                continue;
            }
            let interrupted = {
                let mut r = req.st.lock();
                if r.phase != Phase::Pending {
                    continue;
                }
                r.phase = Phase::Sent;
                r.interrupted
            };
            st.processing.insert(req.unique, req.clone());
            if interrupted && !self.no_interrupt.load(Ordering::Relaxed) {
                st.interrupts.push_back(req.clone());
            }
            self.update_bus(&st);
            return Ok(Some(req.msg.clone()));
        }
        self.update_bus(&st);
        Ok(None)
    }

    /// A write of the server to `/dev/fuse`: one answer, or a notification.
    pub fn answer(&self, buf: &[u8]) -> Result<usize, LxError> {
        let oh = OutHeader::parse(buf).ok_or(LxError::EINVAL)?;
        if oh.len as usize != buf.len() {
            return Err(LxError::EINVAL);
        }
        if oh.unique == 0 {
            return super::notify::notify(self, oh.error, &buf[abi::OUT_HEADER..])
                .map(|_| buf.len());
        }
        if oh.error > 0 || oh.error <= -512 {
            return Err(LxError::EINVAL);
        }
        let mut st = self.st.lock();
        if !st.connected {
            return Err(LxError::ENOENT);
        }
        if oh.unique & abi::INT_REQ_BIT != 0 {
            let req = st
                .processing
                .get(&(oh.unique & !abi::INT_REQ_BIT))
                .cloned()
                .ok_or(LxError::ENOENT)?;
            drop(st);
            if buf.len() != abi::OUT_HEADER {
                return Err(LxError::EINVAL);
            }
            if oh.error == -(LxError::ENOSYS as i32) {
                self.no_interrupt.store(true, Ordering::Relaxed);
            } else if oh.error == -(LxError::EAGAIN as i32) {
                self.queue_interrupt(&req)?;
            }
            return Ok(buf.len());
        }
        let req = st.processing.remove(&oh.unique).ok_or(LxError::ENOENT)?;
        drop(st);
        let payload = &buf[abi::OUT_HEADER..];
        let mut wrote = Ok(buf.len());
        let answer = if oh.error != 0 {
            if !payload.is_empty() {
                wrote = Err(LxError::EINVAL);
                Err(LxError::EIO)
            } else {
                Err(errno_of(-oh.error))
            }
        } else if payload.len() > req.out_max || (!req.out_var && payload.len() != req.out_max) {
            wrote = Err(LxError::EINVAL);
            Err(LxError::EIO)
        } else {
            Ok(payload.to_vec())
        };
        if req.opcode == abi::INIT {
            self.took_init(&answer);
        }
        let orphan = req.st.lock().orphan;
        if orphan {
            if let Ok(p) = &answer {
                self.forget_orphan(req.opcode, p);
            }
        }
        req.finish(answer);
        wrote
    }

    /// An entry the server made for a caller that is gone: it counts a
    /// lookup nobody will ever forget, so forget it now.
    fn forget_orphan(&self, opcode: u32, payload: &[u8]) {
        if matches!(
            opcode,
            abi::LOOKUP | abi::CREATE | abi::MKNOD | abi::MKDIR | abi::SYMLINK | abi::LINK
        ) {
            if let Some(e) = abi::EntryOut::parse(payload) {
                self.forget(e.nodeid, 1);
            }
        }
    }

    fn took_init(&self, answer: &Reply) {
        let mut st = self.st.lock();
        st.initialized = true;
        let Ok(p) = answer else {
            st.conn_error = true;
            return;
        };
        let (Some(major), Some(minor)) = (abi::u32_at(p, 0), abi::u32_at(p, 4)) else {
            st.conn_error = true;
            return;
        };
        if major != abi::KERNEL_VERSION {
            st.conn_error = true;
            return;
        }
        st.init.minor = minor;
        if minor >= 6 {
            st.init.flags = abi::u32_at(p, 12).unwrap_or(0);
        }
        if minor >= 5 {
            let max_write = abi::u32_at(p, 20).unwrap_or(0);
            st.init.max_write = max_write.clamp(4096, 1 << 20);
        }
        if st.init.flags & abi::NO_OPEN_SUPPORT != 0 {
            // Only said; ENOSYS to OPEN is what turns it on.
        }
        st.init.max_read = st.init.max_read.clamp(4096, 1 << 20);
    }
}

/// The `errno` a server said, as this kernel names it.
pub fn errno_of(n: i32) -> LxError {
    if n <= 0 {
        LxError::EIO
    } else {
        LxError::from_errno(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_answer(unique: u64, minor: u32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&((abi::OUT_HEADER + 64) as u32).to_le_bytes());
        b.extend_from_slice(&0i32.to_le_bytes());
        b.extend_from_slice(&unique.to_le_bytes());
        b.extend_from_slice(&abi::KERNEL_VERSION.to_le_bytes());
        b.extend_from_slice(&minor.to_le_bytes());
        b.extend_from_slice(&[0u8; 56]);
        b
    }

    fn unique_of(msg: &[u8]) -> u64 {
        abi::u64_at(msg, 8).unwrap()
    }

    #[test]
    fn init_is_the_first_request_and_its_answer_initializes() {
        let conn = Conn::new(0, 0, false, false, u32::MAX);
        conn.send_init();
        assert!(conn.has_requests());
        // A buffer under FUSE_MIN_READ_BUFFER is refused.
        assert_eq!(conn.take(100).unwrap_err(), LxError::EINVAL);
        let msg = conn.take(abi::MIN_READ_BUFFER).unwrap().unwrap();
        assert_eq!(abi::u32_at(&msg, 4), Some(abi::INIT));
        assert!(!conn.has_requests());
        let mut answer = init_answer(unique_of(&msg), 31);
        // A length that is not the write's is EINVAL, and changes nothing.
        answer[0] = 1;
        assert_eq!(conn.answer(&answer).unwrap_err(), LxError::EINVAL);
        assert!(!conn.initialized());
        let answer = init_answer(unique_of(&msg), 31);
        assert_eq!(conn.answer(&answer), Ok(answer.len()));
        assert!(conn.initialized());
        assert_eq!(conn.init().minor, 31);
        // The same unique again is no request of this connection.
        assert_eq!(conn.answer(&answer).unwrap_err(), LxError::ENOENT);
    }

    #[test]
    fn an_abort_ends_the_server_reads_and_last_detach_aborts() {
        let conn = Conn::new(0, 0, false, false, u32::MAX);
        assert!(conn.attach_dev());
        conn.detach_dev();
        assert!(conn.connected());
        conn.detach_dev();
        assert!(!conn.connected());
        assert_eq!(
            conn.take(abi::MIN_READ_BUFFER).unwrap_err(),
            LxError::ENODEV
        );
        assert!(!conn.attach_dev());
    }

    #[test]
    fn forgets_are_read_before_requests_and_batched() {
        let conn = Conn::new(0, 0, false, false, u32::MAX);
        // Nothing to forget before INIT is answered.
        conn.forget(9, 1);
        conn.send_init();
        let msg = conn.take(abi::MIN_READ_BUFFER).unwrap().unwrap();
        conn.answer(&init_answer(unique_of(&msg), 31)).unwrap();
        assert!(!conn.has_requests());
        conn.forget(5, 1);
        let msg = conn.take(abi::MIN_READ_BUFFER).unwrap().unwrap();
        assert_eq!(abi::u32_at(&msg, 4), Some(abi::FORGET));
        assert_eq!(abi::u64_at(&msg, 16), Some(5));
        assert!(conn.take(abi::MIN_READ_BUFFER).unwrap().is_none());
        // More than one waiting: one BATCH_FORGET with all of them.
        conn.forget(6, 1);
        conn.forget(7, 2);
        let msg = conn.take(abi::MIN_READ_BUFFER).unwrap().unwrap();
        assert_eq!(abi::u32_at(&msg, 4), Some(abi::BATCH_FORGET));
        assert_eq!(abi::u32_at(&msg, abi::IN_HEADER), Some(2));
    }

    #[test]
    fn notifications_with_unknown_codes_are_refused() {
        let conn = Conn::new(0, 0, false, false, u32::MAX);
        let mut b = Vec::new();
        b.extend_from_slice(&(abi::OUT_HEADER as u32).to_le_bytes());
        b.extend_from_slice(&99i32.to_le_bytes());
        b.extend_from_slice(&0u64.to_le_bytes());
        assert_eq!(conn.answer(&b).unwrap_err(), LxError::EINVAL);
    }
}
