//! io_uring: `io_uring_setup(2)`, `io_uring_enter(2)` and
//! `io_uring_register(2)` (`io_uring/*.c`).
//!
//! The ring itself is `linux_object::fs::io_uring`. A submission is carried
//! out through the same code the matching syscall runs (`IORING_OP_READ` is
//! `pread`, `IORING_OP_SENDMSG` is `sendmsg`, ...), first in the thread that
//! submits it, as Linux issues a request inline. A request that would have to
//! wait -- a read of an empty pipe, an accept with nobody connecting, a poll,
//! a timeout, anything with `IOSQE_ASYNC` -- goes to the process's worker on
//! the ring instead: a thread of the same process, like Linux's `io-wq`
//! workers, that runs every such request at once and posts each completion
//! when it comes. Cancelling one drops it where it waits.
//!
//! A registered file, and every file an operation names, is held from the
//! moment it is submitted: the operation reaches it under a number of its
//! own ([`AliasGuard`]), so closing the descriptor afterwards does not take
//! it away, as in Linux.

use super::*;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::task::{Context, Poll};
use core::time::Duration;
use futures::future::{select, Either};
use futures::stream::{FuturesUnordered, StreamExt};
use linux_object::fs::io_uring::uapi::*;
use linux_object::fs::io_uring::{
    AliasGuard, BufMem, BufRing, Cqe, FixedBuf, Inflight, IoUring, IoUringParams, Job, Layout,
    ProvidedBuf, Restrictions, Ring, RingMem, Sqe, Worker, POSTED, SILENT,
};
use linux_object::thread::{CurrentThreadExt, NewTask, ThreadExt};
use linux_object::time::TimeSpec;
use lock::Mutex;
use zircon_object::task::Thread;

/// The opcodes (`enum io_uring_op`).
mod op {
    pub const NOP: u8 = 0;
    pub const READV: u8 = 1;
    pub const WRITEV: u8 = 2;
    pub const FSYNC: u8 = 3;
    pub const READ_FIXED: u8 = 4;
    pub const WRITE_FIXED: u8 = 5;
    pub const POLL_ADD: u8 = 6;
    pub const POLL_REMOVE: u8 = 7;
    pub const SYNC_FILE_RANGE: u8 = 8;
    pub const SENDMSG: u8 = 9;
    pub const RECVMSG: u8 = 10;
    pub const TIMEOUT: u8 = 11;
    pub const TIMEOUT_REMOVE: u8 = 12;
    pub const ACCEPT: u8 = 13;
    pub const ASYNC_CANCEL: u8 = 14;
    pub const LINK_TIMEOUT: u8 = 15;
    pub const CONNECT: u8 = 16;
    pub const FALLOCATE: u8 = 17;
    pub const OPENAT: u8 = 18;
    pub const CLOSE: u8 = 19;
    pub const FILES_UPDATE: u8 = 20;
    pub const STATX: u8 = 21;
    pub const READ: u8 = 22;
    pub const WRITE: u8 = 23;
    pub const FADVISE: u8 = 24;
    pub const MADVISE: u8 = 25;
    pub const SEND: u8 = 26;
    pub const RECV: u8 = 27;
    pub const OPENAT2: u8 = 28;
    pub const EPOLL_CTL: u8 = 29;
    pub const SPLICE: u8 = 30;
    pub const PROVIDE_BUFFERS: u8 = 31;
    pub const REMOVE_BUFFERS: u8 = 32;
    pub const TEE: u8 = 33;
    pub const SHUTDOWN: u8 = 34;
    pub const RENAMEAT: u8 = 35;
    pub const UNLINKAT: u8 = 36;
    pub const MKDIRAT: u8 = 37;
    pub const SYMLINKAT: u8 = 38;
    pub const LINKAT: u8 = 39;
    pub const MSG_RING: u8 = 40;
    pub const FSETXATTR: u8 = 41;
    pub const SETXATTR: u8 = 42;
    pub const FGETXATTR: u8 = 43;
    pub const GETXATTR: u8 = 44;
    pub const SOCKET: u8 = 45;
    pub const URING_CMD: u8 = 46;
    pub const SEND_ZC: u8 = 47;
    pub const SENDMSG_ZC: u8 = 48;
    pub const READ_MULTISHOT: u8 = 49;
    pub const WAITID: u8 = 50;
    pub const FUTEX_WAIT: u8 = 51;
    pub const FUTEX_WAKE: u8 = 52;
    pub const FIXED_FD_INSTALL: u8 = 54;
    pub const FTRUNCATE: u8 = 55;
    pub const BIND: u8 = 56;
    pub const LISTEN: u8 = 57;
    pub const EPOLL_WAIT: u8 = 59;
    pub const PIPE: u8 = 62;
    /// The highest opcode `IORING_REGISTER_PROBE` describes.
    pub const LAST: u8 = PIPE;
}

/// Whether this kernel carries out `opcode` (`IO_URING_OP_SUPPORTED`).
fn supported(opcode: u8) -> bool {
    matches!(
        opcode,
        0..=48
            | op::READ_MULTISHOT
            | op::WAITID
            | op::FUTEX_WAIT
            | op::FUTEX_WAKE
            | 54..=57
            | op::EPOLL_WAIT
            | op::PIPE
    )
}

/// Whether `opcode` acts on the descriptor in `sqe->fd` (`needs_file`).
fn needs_file(opcode: u8) -> bool {
    use op::*;
    matches!(
        opcode,
        READV
            | URING_CMD
            | READ_MULTISHOT
            | EPOLL_WAIT
            | WRITEV
            | FSYNC
            | READ_FIXED
            | WRITE_FIXED
            | POLL_ADD
            | SYNC_FILE_RANGE
            | SENDMSG
            | SENDMSG_ZC
            | SEND_ZC
            | RECVMSG
            | ACCEPT
            | CONNECT
            | FALLOCATE
            | READ
            | WRITE
            | FADVISE
            | SEND
            | RECV
            | EPOLL_CTL
            | SPLICE
            | TEE
            | SHUTDOWN
            | MSG_RING
            | FSETXATTR
            | FGETXATTR
            | FIXED_FD_INSTALL
            | FTRUNCATE
            | BIND
            | LISTEN
    )
}

const IORING_FSYNC_DATASYNC: u32 = 1;
const MSG_DONTWAIT: usize = 0x40;
const MSG_WAITALL: usize = 0x100;
const IORING_TIMEOUT_ABS: u32 = 1 << 0;
const IORING_TIMEOUT_UPDATE: u32 = 1 << 1;
/// `O_CLOEXEC`, which a direct descriptor cannot carry.
const O_CLOEXEC: usize = 0o2000000;
const IORING_TIMEOUT_BOOTTIME: u32 = 1 << 2;
const IORING_TIMEOUT_REALTIME: u32 = 1 << 3;
const IORING_LINK_TIMEOUT_UPDATE: u32 = 1 << 4;
const IORING_TIMEOUT_ETIME_SUCCESS: u32 = 1 << 5;
const IORING_TIMEOUT_MULTISHOT: u32 = 1 << 6;
const IORING_TIMEOUT_IMMEDIATE_ARG: u32 = 1 << 7;
const IORING_RECVSEND_POLL_FIRST: u32 = 1 << 0;
const IORING_RECV_MULTISHOT: u32 = 1 << 1;
const IORING_REGISTER_SEND_MSG_RING: u32 = 31;
const IORING_SEND_VECTORIZED: u32 = 1 << 5;
/// `IORING_RECVSEND_FIXED_BUF`: a zero-copy send from a registered buffer.
const IORING_RECVSEND_FIXED_BUF: u32 = 1 << 2;
/// `IORING_SEND_ZC_REPORT_USAGE`: the notification says whether the data
/// was copied (`IORING_NOTIF_USAGE_ZC_COPIED`), as it always is here.
const IORING_SEND_ZC_REPORT_USAGE: u32 = 1 << 3;
const IORING_NOTIF_USAGE_ZC_COPIED: i32 = 1 << 31;
/// `IORING_CQE_F_NOTIF`.
const IORING_CQE_F_NOTIF: u32 = 1 << 3;
const MSG_NOSIGNAL: usize = 0x4000;
/// `IORING_RECVSEND_BUNDLE`: a send or receive over as many provided
/// buffers as there are, one completion for them all.
const IORING_RECVSEND_BUNDLE: u32 = 1 << 4;
const IORING_TIMEOUT_CLOCK_MASK: u32 = IORING_TIMEOUT_BOOTTIME | IORING_TIMEOUT_REALTIME;
const IORING_POLL_ADD_MULTI: u32 = 1 << 0;
const IORING_POLL_UPDATE_EVENTS: u32 = 1 << 1;
const IORING_POLL_UPDATE_USER_DATA: u32 = 1 << 2;
const IORING_POLL_ADD_LEVEL: u32 = 1 << 3;
const IORING_ASYNC_CANCEL_ALL: u32 = 1 << 0;
const IORING_ASYNC_CANCEL_FD: u32 = 1 << 1;
const IORING_ASYNC_CANCEL_ANY: u32 = 1 << 2;
const IORING_ASYNC_CANCEL_FD_FIXED: u32 = 1 << 3;
const IORING_ASYNC_CANCEL_USERDATA: u32 = 1 << 4;
const IORING_ASYNC_CANCEL_OP: u32 = 1 << 5;
const IORING_MSG_DATA: u64 = 0;
const IORING_MSG_SEND_FD: u64 = 1;
const IORING_MSG_RING_CQE_SKIP: u32 = 1 << 0;
const IORING_MSG_RING_FLAGS_PASS: u32 = 1 << 1;
const IORING_FILE_INDEX_ALLOC: u32 = u32::MAX;
const IORING_REGISTER_FILES_SKIP: i32 = -2;
const SPLICE_F_FD_IN_FIXED: u32 = 1 << 31;
const IORING_NOP_INJECT_RESULT: u32 = 1 << 0;
const IORING_NOP_FILE: u32 = 1 << 1;
const IORING_NOP_FIXED_FILE: u32 = 1 << 2;
/// A NOP that completes with a 32-byte CQE: `off` and `addr` in its
/// `big_cqe`.
const IORING_NOP_CQE32: u32 = 1 << 5;

const IORING_ENTER_GETEVENTS: u32 = 1 << 0;
const IORING_ENTER_SQ_WAKEUP: u32 = 1 << 1;
const IORING_ENTER_SQ_WAIT: u32 = 1 << 2;
const IORING_ENTER_EXT_ARG: u32 = 1 << 3;
const IORING_ENTER_REGISTERED_RING: u32 = 1 << 4;
const IORING_ENTER_ABS_TIMER: u32 = 1 << 5;
const ENTER_FLAGS: u32 = IORING_ENTER_GETEVENTS
    | IORING_ENTER_SQ_WAKEUP
    | IORING_ENTER_SQ_WAIT
    | IORING_ENTER_EXT_ARG
    | IORING_ENTER_REGISTERED_RING
    | IORING_ENTER_ABS_TIMER
    | IORING_ENTER_NO_IOWAIT;
/// The wait is not counted as I/O wait: nothing counts it here anyway.
const IORING_ENTER_NO_IOWAIT: u32 = 1 << 7;

const IORING_REGISTER_USE_REGISTERED_RING: u32 = 1 << 31;
/// `IORING_MAX_REG_BUFFERS`.
const MAX_REG_BUFFERS: u32 = 1 << 14;
/// `IORING_MAX_FIXED_FILES`.
const MAX_FIXED_FILES: u32 = 1 << 20;
/// How long an idle worker waits for more before its thread ends.
const WORKER_IDLE: Duration = Duration::from_millis(1000);

/// One submission, as it travels from the SQ to its completion.
struct Req {
    sqe: Sqe,
    /// Its place in submission order.
    seq: u64,
    /// What `prep` already found wrong with it: it completes with this.
    fail: Option<i32>,
    /// Its file, held since it was submitted.
    file: Option<Arc<dyn FileLike>>,
    /// The second file of a splice or tee (`splice_fd_in`).
    file_in: Option<Arc<dyn FileLike>>,
    /// Its entry in the ring's table once it may run past its submission.
    inflight: Option<Arc<Inflight>>,
    /// `Ring::completions` when it was submitted, for a counting timeout.
    cq_base: u64,
    /// A single-shot poll of a ring, watching that ring since it was
    /// handed to the worker.
    watch: Mutex<Option<Unwatch>>,
    /// Its descriptor (and whether it is a registered one), looked up when
    /// it runs (`io_assign_file`): a request may use a slot an earlier one
    /// of the same submission fills.
    lazy: Option<(i32, bool)>,
    /// The tags of the registered file and buffer it uses: theirs are
    /// posted only once it is done with them.
    holds: Vec<Arc<linux_object::fs::io_uring::RsrcTag>>,
    /// A `POLL_ADD` armed on its file's events since it was handed to the
    /// worker ([`arm_poll`]).
    arm: Mutex<Option<PollArm>>,
    /// A `READV`/`WRITEV` handed to the worker: its vector, copied when it
    /// was submitted (`IORING_FEAT_SUBMIT_STABLE`).
    iovs: Mutex<Option<Vec<[u64; 2]>>>,
    /// The 16 more bytes of a 32-byte completion (`io_req_set_res32`'s
    /// `extra1`, `extra2`), on a `CQE32` or `CQE_MIXED` ring.
    big: Mutex<Option<[u64; 2]>>,
    /// A zero-copy send's notification (`IORING_CQE_F_NOTIF`), posted
    /// right after its completion with this `res`.
    notif: Mutex<Option<i32>>,
    /// What a send that goes on in the worker already sent (`done_io`).
    done_io: core::sync::atomic::AtomicUsize,
    /// A `SEND`/`SEND_ZC`'s destination, copied when it was handed to the
    /// worker (`io_send_setup` copies it at prep).
    dest: Mutex<Option<(linux_object::net::SockAddr, usize)>>,
}

/// A poll armed on its file's events (`io_poll_add`, then `io_poll_wake`
/// for each event): the completions are posted where the file publishes.
struct PollArm {
    /// The events it waits for (a `POLL_UPDATE` changes them).
    events: Arc<core::sync::atomic::AtomicU32>,
    _sub: linux_object::sync::ReadinessSub,
}

/// Whether `req`'s file is an O_NONBLOCK pipe or FIFO, which the ring
/// still waits on (see `must_wait`).
fn nb_pipe(req: &Req) -> bool {
    req.file
        .as_ref()
        .is_some_and(|f| f.flags().non_block() && nowait_file(f))
}

/// A file Linux marks `FMODE_NOWAIT` that the ring still waits on when its
/// descriptor is O_NONBLOCK: a pipe, a FIFO, a socket. The ring tries it
/// without blocking and, on `EAGAIN`, arms a poll and tries again; only
/// `MSG_DONTWAIT` (or `IORING_ACCEPT_DONTWAIT`) asks for the `EAGAIN`.
/// An I/O wait counted on the CPU it began on, until dropped.
struct IoWait(usize);

impl IoWait {
    fn begin() -> Self {
        IoWait(kernel_hal::kstats::iowait_begin())
    }
}

impl Drop for IoWait {
    fn drop(&mut self) {
        kernel_hal::kstats::iowait_end(self.0);
    }
}

/// `IORING_ACCEPT_DONTWAIT` (in `ioprio`).
const IORING_ACCEPT_DONTWAIT: u32 = 1 << 1;
/// A send's destination: the copy taken at submission, or `addr2` now.
fn req_dest(req: &Req) -> LxResult<Option<(linux_object::net::SockAddr, usize)>> {
    if let Some(d) = *req.dest.lock() {
        return Ok(Some(d));
    }
    let (at, len) = (req.sqe.off() as usize, req.sqe.addr_len() as usize);
    if at == 0 {
        return Ok(None);
    }
    Ok(Some((crate::net::read_sockaddr(at, len)?, len)))
}

/// The request's file (a listening socket) is readable still.
fn sock_nonempty(req: &Req) -> u32 {
    match req.file.as_ref().map(|f| f.poll(PollEvents::IN)) {
        Some(Ok(s)) if s.read => IORING_CQE_F_SOCK_NONEMPTY,
        _ => 0,
    }
}

/// `IORING_ACCEPT_MULTISHOT`, `IORING_ACCEPT_POLL_FIRST` (in `ioprio`).
const IORING_ACCEPT_MULTISHOT: u32 = 1 << 0;
const IORING_ACCEPT_POLL_FIRST: u32 = 1 << 2;

/// On the worker, an O_NONBLOCK socket's `EAGAIN` (without
/// `MSG_DONTWAIT`) is waited out: what [`nowait_file`] says.
fn nb_retry(req: &Req, inline: bool, r: &LxResult<usize>) -> bool {
    if inline || *r != Err(LxError::EAGAIN) || !nb_pipe(req) {
        return false;
    }
    let sqe = &req.sqe;
    match sqe.opcode() {
        op::SEND | op::RECV | op::SENDMSG | op::RECVMSG | op::SEND_ZC | op::SENDMSG_ZC => {
            sqe.op_flags() as usize & MSG_DONTWAIT == 0
        }
        op::ACCEPT => sqe.ioprio() as u32 & IORING_ACCEPT_DONTWAIT == 0,
        _ => true,
    }
}

fn nowait_file(f: &Arc<dyn FileLike>) -> bool {
    f.as_socket().is_ok()
        || f.clone()
            .downcast_arc::<linux_object::fs::File>()
            .is_ok_and(|f| f.is_pipe_or_fifo())
}

/// What a bus publication says, as poll events.
fn bus_events(e: linux_object::sync::Event) -> PollEvents {
    use linux_object::sync::Event;
    let mut p = PollEvents::empty();
    if e.contains(Event::READABLE) {
        p |= PollEvents::IN;
    }
    if e.contains(Event::WRITABLE) {
        p |= PollEvents::OUT;
    }
    if e.contains(Event::ERROR) {
        p |= PollEvents::ERR;
    }
    if e.contains(Event::CLOSED) {
        p |= PollEvents::HUP;
    }
    p
}

/// Arm `req`, a `POLL_ADD` handed to the worker, on its file's events, if
/// the file offers them ([`FileLike::listen_events`]): each event then
/// completes it (or, multishot, posts one more completion) at once, from
/// the publisher, with only the CQ touched; the worker does the rest.
fn arm_poll(ring: &Arc<Ring>, req: &Req) -> Option<PollArm> {
    if req.op() != op::POLL_ADD {
        return None;
    }
    let file = req.file.as_ref()?;
    let inf = req.inflight.clone()?;
    let multi = req.sqe.len() & IORING_POLL_ADD_MULTI != 0;
    let events = poll_events(req.sqe.op_flags());
    let want = Arc::new(core::sync::atomic::AtomicU32::new(events.bits() as u32));
    let w = want.clone();
    let r = Arc::downgrade(ring);
    // A poll of the ring's own eventfd does not signal it again
    // (`eventfd_signal_allowed`), or each completion would make another.
    let own_efd = ring.eventfd.lock().as_ref().is_some_and(|(e, _)| {
        let e: Arc<dyn FileLike> = e.clone();
        Arc::ptr_eq(&e, file)
    });
    let inf2 = inf.clone();
    let l: linux_object::sync::Listener = Arc::new(move |published, _state| {
        if inf.is_cancelled().is_some() {
            return true;
        }
        let Some(ring) = r.upgrade() else {
            return true;
        };
        let asked = PollEvents::from_bits_truncate(w.load(Ordering::Acquire) as u16)
            | PollEvents::ERR
            | PollEvents::HUP;
        let mask = bus_events(published) & asked;
        if mask.is_empty() {
            return false;
        }
        let cqe = |flags| Cqe {
            user_data: inf.user_data.load(Ordering::Acquire),
            res: mask.bits() as i32,
            flags,
            big: [0; 2],
        };
        // A wakeup of the ring's own eventfd by the ring makes a multishot
        // poll one-shot (`io_poll_wake` on `EPOLL_URING_WAKE`), which breaks
        // the loop of a completion signalling the eventfd that completes
        // the poll again; and that last completion does not signal again.
        let from_ring = linux_object::fs::io_uring::uring_waking();
        if multi && !from_ring && ring.post_quiet(cqe(IORING_CQE_F_MORE), false, true) {
            inf.notify.notify();
            return false;
        }
        // The one completion, or a multishot's last: the CQ is full.
        if inf.cancel(POSTED) {
            ring.post_quiet(cqe(0), true, !(own_efd && from_ring));
        }
        true
    });
    let sub = file.listen_events(events, l)?;
    // A multishot poll of a file that is ready already completes once at
    // once (`io_poll_add` → `__io_arm_poll_handler`).
    if multi {
        let now = ready_now(file, events);
        if !now.is_empty() {
            let cqe = Cqe {
                user_data: req.user_data(),
                res: now.bits() as i32,
                flags: IORING_CQE_F_MORE,
                big: [0; 2],
            };
            if !ring.post_more(cqe) && inf2.cancel(POSTED) {
                let last = Cqe { flags: 0, ..cqe };
                ring.post(last, false, false);
            }
        }
    }
    Some(PollArm {
        events: want,
        _sub: sub,
    })
}

impl Req {
    fn op(&self) -> u8 {
        self.sqe.opcode()
    }
    fn user_data(&self) -> u64 {
        match &self.inflight {
            Some(i) => i.user_data.load(Ordering::Acquire),
            None => self.sqe.user_data(),
        }
    }
}

/// A request and the `IORING_OP_LINK_TIMEOUT` that follows it, if any.
struct Link {
    req: Req,
    timeout: Option<Req>,
}

/// A link chain (`IOSQE_IO_LINK`): run one after the other, and what follows
/// a failure is cancelled, unless the failing one was `IOSQE_IO_HARDLINK`.
struct Chain {
    links: VecDeque<Link>,
    /// Waits for everything submitted before it (`REQ_F_IO_DRAIN` on the
    /// head): a drain anywhere in the link puts it on the head, and on the
    /// request after the link (`io_init_req_drain`, `drain_next`).
    drain: bool,
}

impl Chain {
    fn first_seq(&self) -> u64 {
        self.links.front().map_or(0, |l| l.req.seq)
    }
    fn drains(&self) -> bool {
        self.drain
    }
}

/// What a worker is handed.
enum Work {
    Chain(Chain),
    /// Look at the drain queue (`IOSQE_IO_DRAIN`).
    Drain,
}

/// What [`Syscall::run_one`] answers: a completion, or "this has to wait".
enum Issued {
    Done(i32, u32),
    WouldBlock,
}

/// What a worker thread is started for, found by its thread id.
struct Start {
    ring: Arc<Ring>,
    worker: Arc<Worker>,
    sqpoll: bool,
    thread_fn: ThreadFn,
    syscall_entry: VirtAddr,
}

lazy_static::lazy_static! {
    static ref STARTS: Mutex<BTreeMap<KoID, Start>> = Mutex::new(BTreeMap::new());
}

/// Ids of the threads that are io_uring workers, which never count as the
/// process's own threads.
static WORKER_COUNT: AtomicU64 = AtomicU64::new(0);
/// The kernel's own threads in processes (workers and SQPOLL threads), which
/// do not keep their process alive.
static IO_THREADS: Mutex<alloc::collections::BTreeSet<KoID>> =
    Mutex::new(alloc::collections::BTreeSet::new());

fn neg(e: LxError) -> i32 {
    -(e as i32)
}

fn res_of(r: SysResult) -> i32 {
    match r {
        Ok(n) => n as i32,
        Err(e) => neg(e),
    }
}

/// Whether a file can make a read or write wait for ever: anything but a
/// regular file, a directory or a block device, whose I/O always ends.
fn can_wait(file: &Arc<dyn FileLike>) -> bool {
    match file.downcast_ref::<File>() {
        Some(f) => !matches!(
            f.metadata().map(|m| m.type_),
            Ok(FileType::File)
                | Ok(FileType::Dir)
                | Ok(FileType::BlockDevice)
                | Ok(FileType::SymLink)
        ),
        None => true,
    }
}

fn ready_now(file: &Arc<dyn FileLike>, events: PollEvents) -> PollEvents {
    match file.poll(events) {
        Ok(st) => PollEvents::revents(&st, events),
        Err(_) => PollEvents::ERR,
    }
}

/// Resolves once `file` is ready for `events` (or has an error or hung up),
/// with what it is ready for.
struct Ready<'a> {
    file: &'a Arc<dyn FileLike>,
    events: PollEvents,
    sub: Option<linux_object::sync::ReadinessSub>,
    tick: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl<'a> Ready<'a> {
    fn new(file: &'a Arc<dyn FileLike>, events: PollEvents) -> Self {
        Ready {
            file,
            events,
            sub: None,
            tick: None,
        }
    }
}

impl Future for Ready<'_> {
    type Output = PollEvents;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<PollEvents> {
        let this = &mut *self;
        loop {
            let r = ready_now(this.file, this.events);
            if !r.is_empty() {
                return Poll::Ready(r);
            }
            // Re-armed on every pass: a subscription fires once.
            this.sub = this.file.subscribe_readiness(this.events, cx.waker());
            if this.sub.is_some() {
                let r = ready_now(this.file, this.events);
                if !r.is_empty() {
                    return Poll::Ready(r);
                }
            }
            // A backstop for a file with no event source, and for one whose
            // source may miss an edge.
            let ms = if this.sub.is_some() { 200 } else { 10 };
            if this.tick.is_none() {
                let at = kernel_hal::timer::timer_now() + Duration::from_millis(ms);
                this.tick = Some(Box::pin(kernel_hal::thread::sleep_until(at)));
            }
            match this.tick.as_mut().unwrap().as_mut().poll(cx) {
                Poll::Ready(()) => {
                    this.tick = None;
                    continue;
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// Resolves once `file` has published an event for `events` past `seen`
/// ([`FileLike::readiness_seq`]), whatever its flags say now.
struct Edge<'a> {
    file: &'a Arc<dyn FileLike>,
    events: PollEvents,
    seen: u64,
    sub: Option<linux_object::sync::ReadinessSub>,
    tick: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl Future for Edge<'_> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = &mut *self;
        loop {
            if this.file.readiness_seq(this.events) != Some(this.seen) {
                return Poll::Ready(());
            }
            this.sub = this.file.subscribe_edge(this.events, cx.waker(), this.seen);
            if this.file.readiness_seq(this.events) != Some(this.seen) {
                return Poll::Ready(());
            }
            let ms = if this.sub.is_some() { 200 } else { 5 };
            if this.tick.is_none() {
                let at = kernel_hal::timer::timer_now() + Duration::from_millis(ms);
                this.tick = Some(Box::pin(kernel_hal::thread::sleep_until(at)));
            }
            match this.tick.as_mut().unwrap().as_mut().poll(cx) {
                Poll::Ready(()) => {
                    this.tick = None;
                    continue;
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// A multishot `POLL_ADD`: one completion with `IORING_CQE_F_MORE` for each
/// event the file publishes, as each wakeup of Linux's `io_poll_wake` posts
/// one, until a cancel, or until the CQ has no room, which ends it with a
/// last completion (`io_poll_check_events`).
async fn poll_multishot(
    ring: &Arc<Ring>,
    req: &Req,
    file: &Arc<dyn FileLike>,
    mut events: PollEvents,
    inf: &Arc<Inflight>,
) -> Issued {
    let mut last = file.readiness_seq(events);
    let mut first = true;
    // For a file with no publication counter: posted for this stretch of
    // readiness already.
    let mut fired = false;
    loop {
        let seen = inf.notify.gen();
        if let Some(r) = inf.is_cancelled() {
            return Issued::Done(r, 0);
        }
        if let Some(u) = inf.update.lock().take() {
            if u[2] & 1 != 0 {
                events = poll_events(u[0] as u32);
                last = file.readiness_seq(events);
                first = true;
            }
        }
        let now = ready_now(file, events);
        let n = match (last, file.readiness_seq(events)) {
            (Some(l), Some(s)) => {
                last = Some(s);
                let moved = s.wrapping_sub(l).min(64) as usize;
                if first && !now.is_empty() {
                    moved.max(1)
                } else {
                    moved
                }
            }
            _ => {
                if now.is_empty() {
                    fired = false;
                    0
                } else if fired {
                    0
                } else {
                    fired = true;
                    1
                }
            }
        };
        first = false;
        let mask = if now.is_empty() {
            events & !(PollEvents::ERR | PollEvents::HUP)
        } else {
            now
        };
        for _ in 0..n {
            let cqe = Cqe {
                user_data: req.user_data(),
                res: mask.bits() as i32,
                flags: IORING_CQE_F_MORE,
                big: [0; 2],
            };
            let f = file.clone();
            let refresh: linux_object::fs::io_uring::Refresh =
                Arc::new(move || ready_now(&f, events).bits() as u32);
            if !ring.post_poll_more(cqe, refresh) {
                return Issued::Done(mask.bits() as i32, 0);
            }
        }
        if n > 0 {
            continue;
        }
        match last {
            Some(l) => {
                let wait = Edge {
                    file,
                    events,
                    seen: l,
                    sub: None,
                    tick: None,
                };
                futures::pin_mut!(wait);
                let _ = select(wait, inf.notify.changed(seen)).await;
            }
            None if fired => {
                let sleep = kernel_hal::thread::sleep_until(
                    kernel_hal::timer::timer_now() + Duration::from_millis(5),
                );
                futures::pin_mut!(sleep);
                let _ = select(sleep, inf.notify.changed(seen)).await;
            }
            None => {
                let wait = Ready::new(file, events);
                futures::pin_mut!(wait);
                let _ = select(wait, inf.notify.changed(seen)).await;
            }
        }
    }
}

/// A multishot `POLL_ADD` armed on its file's events ([`arm_poll`]): the
/// file's events post its completions; this posts the first if the file is
/// ready already, follows updates and cancels, and tells the eventfd.
async fn poll_multishot_armed(
    ring: &Arc<Ring>,
    req: &Req,
    file: &Arc<dyn FileLike>,
    events: PollEvents,
    inf: &Arc<Inflight>,
    arm: PollArm,
) -> Issued {
    let _ = (req, file, events);
    loop {
        let seen = inf.notify.gen();
        ring.flush_quiet();
        if let Some(r) = inf.is_cancelled() {
            drop(arm);
            ring.flush_quiet();
            return Issued::Done(r, 0);
        }
        if let Some(u) = inf.update.lock().take() {
            if u[2] & 1 != 0 {
                arm.events.store(u[0] as u32 & 0xffff, Ordering::Release);
            }
        }
        inf.notify.changed(seen).await;
    }
}

/// Resolves with what `inf` was cancelled with.
async fn cancelled(inf: &Inflight) -> i32 {
    loop {
        let seen = inf.notify.gen();
        if let Some(r) = inf.is_cancelled() {
            return r;
        }
        inf.notify.changed(seen).await;
    }
}

/// The deadline (`timer_now` instant) a timeout `ts` with `flags` names.
fn deadline_of(ts: Duration, flags: u32) -> Duration {
    let now = kernel_hal::timer::timer_now();
    if flags & IORING_TIMEOUT_ABS == 0 {
        return now + ts;
    }
    if flags & IORING_TIMEOUT_REALTIME != 0 {
        let wall = kernel_hal::timer::wall_clock_now();
        return now + ts.saturating_sub(wall);
    }
    ts
}

/// A timeout's time: in `addr` itself, as nanoseconds, with
/// `IORING_TIMEOUT_IMMEDIATE_ARG`, else the timespec it points at
/// (`io_parse_user_time`).
fn timeout_arg(sqe: &Sqe) -> LxResult<Duration> {
    if sqe.op_flags() & IORING_TIMEOUT_IMMEDIATE_ARG != 0 {
        return Ok(Duration::from_nanos(sqe.addr()));
    }
    read_timespec(sqe.addr())
}

fn read_timespec(addr: u64) -> LxResult<Duration> {
    let ts = UserInPtr::<TimeSpec>::from(addr as usize).read()?;
    if (ts.sec as isize) < 0 || (ts.nsec as isize) < 0 || ts.nsec >= 1_000_000_000 {
        return Err(LxError::EINVAL);
    }
    Ok(Duration::new(ts.sec as u64, ts.nsec as u32))
}

/// The ring a number names: a descriptor, or with `registered` an index
/// into the process's registered rings.
fn ring_of(proc: &LinuxProcess, fd: usize, registered: bool) -> LxResult<Arc<IoUring>> {
    if registered {
        return proc.io_uring_rings().get(fd as u32).ok_or(LxError::EINVAL);
    }
    let f = proc.get_file_like((fd as i32).into())?;
    f.downcast_arc::<IoUring>().map_err(|_| LxError::EOPNOTSUPP)
}

impl Syscall<'_> {
    /// `io_uring_setup(entries, params)`.
    pub async fn sys_io_uring_setup(
        &mut self,
        entries: u32,
        mut params: UserInOutPtr<IoUringParams>,
    ) -> SysResult {
        let mut p = params.read()?;
        if p.resv.iter().any(|&w| w != 0) {
            return Err(LxError::EINVAL);
        }
        let flags = p.flags;
        if flags & !SETUP_FLAGS != 0 {
            return Err(LxError::EINVAL);
        }
        // `io_uring_sanitise_params`.
        if flags & IORING_SETUP_CQE32 != 0 && flags & IORING_SETUP_CQE_MIXED != 0 {
            return Err(LxError::EINVAL);
        }
        if flags & IORING_SETUP_SQ_AFF != 0 && flags & IORING_SETUP_SQPOLL == 0 {
            return Err(LxError::EINVAL);
        }
        if flags & IORING_SETUP_TASKRUN_FLAG != 0
            && flags & (IORING_SETUP_COOP_TASKRUN | IORING_SETUP_DEFER_TASKRUN) == 0
        {
            return Err(LxError::EINVAL);
        }
        if flags & IORING_SETUP_DEFER_TASKRUN != 0
            && (flags & IORING_SETUP_SINGLE_ISSUER == 0 || flags & IORING_SETUP_SQPOLL != 0)
        {
            return Err(LxError::EINVAL);
        }
        if flags & IORING_SETUP_ATTACH_WQ != 0 {
            let f = self
                .linux_process()
                .get_file_like((p.wq_fd as i32).into())?;
            if f.downcast_ref::<IoUring>().is_none() {
                return Err(LxError::EINVAL);
            }
        }
        if flags & IORING_SETUP_SQ_AFF != 0
            && p.sq_thread_cpu as usize >= kernel_hal::cpu::cpu_count() as usize
        {
            return Err(LxError::EINVAL);
        }
        let (sq, cq) = ring_sizes(entries, &p)?;
        let layout = Layout::new(sq, cq, flags);
        let idle = if p.sq_thread_idle == 0 {
            1000
        } else {
            p.sq_thread_idle
        };
        let ring = if flags & IORING_SETUP_NO_MMAP != 0 {
            // The rings and the SQEs in the caller's memory, at the
            // addresses it gives (`io_create_region` with user memory).
            let vmar = self.zircon_process().vmar();
            Ring::new_in(
                layout,
                flags,
                idle,
                Some((
                    &vmar,
                    p.cq_off.user_addr as usize,
                    p.sq_off.user_addr as usize,
                )),
            )?
        } else {
            Ring::new(layout, flags, idle)?
        };
        if flags & IORING_SETUP_R_DISABLED == 0 {
            claim_submitter(&ring, self.thread.id());
        }
        let (sq_off, cq_off) = layout.offsets();
        p.sq_entries = sq;
        p.cq_entries = cq;
        p.features = FEATURES;
        let (sq_user, cq_user) = (p.sq_off.user_addr, p.cq_off.user_addr);
        p.sq_off = sq_off;
        p.cq_off = cq_off;
        if flags & IORING_SETUP_NO_MMAP != 0 {
            p.sq_off.user_addr = sq_user;
            p.cq_off.user_addr = cq_user;
        }
        params.write(p)?;
        let file = IoUring::new(ring.clone());
        let fd = if flags & IORING_SETUP_REGISTERED_FD_ONLY != 0 {
            self.linux_process().io_uring_rings().insert(None, file)? as usize
        } else {
            self.linux_process().add_file_cloexec(file, true)?.into()
        };
        if flags & IORING_SETUP_SQ_AFF != 0 {
            ring.sq_aff
                .store(1u64 << p.sq_thread_cpu, Ordering::Release);
        }
        if flags & IORING_SETUP_SQPOLL != 0 && ring.enabled.load(Ordering::Acquire) {
            self.start_sqpoll(&ring);
        }
        Ok(fd)
    }

    /// `io_uring_enter(fd, to_submit, min_complete, flags, arg, argsz)`.
    pub async fn sys_io_uring_enter(
        &mut self,
        fd: usize,
        to_submit: u32,
        min_complete: u32,
        flags: u32,
        arg: usize,
        argsz: usize,
    ) -> SysResult {
        if flags & !ENTER_FLAGS != 0 {
            return Err(LxError::EINVAL);
        }
        let file = ring_of(
            self.linux_process(),
            fd,
            flags & IORING_ENTER_REGISTERED_RING != 0,
        )
        .map_err(|e| {
            if e == LxError::EINVAL {
                LxError::EBADF
            } else {
                e
            }
        })?;
        let ring = file.ring.clone();
        drop(file);
        if !ring.enabled.load(Ordering::Acquire) {
            return Err(LxError::EBADFD);
        }
        // The wait's arguments are checked before anything is submitted.
        let wait = if flags & IORING_ENTER_GETEVENTS != 0 {
            Some(self.wait_args(flags, arg, argsz)?)
        } else {
            None
        };
        // `IORING_SETUP_SINGLE_ISSUER`: only its thread submits, and with
        // `DEFER_TASKRUN` only it reaps, since the completions are its work
        // to run (`__io_uring_add_tctx_node_from_submit`, `io_run_local_work`).
        let single =
            ring.flags & IORING_SETUP_SINGLE_ISSUER != 0 && ring.flags & IORING_SETUP_SQPOLL == 0;
        if single && ring.submitter.load(Ordering::Acquire) != self.thread.id() {
            let reaps = wait.is_some() && ring.flags & IORING_SETUP_DEFER_TASKRUN != 0;
            if to_submit > 0 || reaps {
                return Err(LxError::EEXIST);
            }
        }
        let mut submitted = 0usize;
        if ring.flags & IORING_SETUP_SQPOLL != 0 {
            if ring.sqpoll.lock().is_none() {
                return Err(LxError::EOWNERDEAD);
            }
            if flags & IORING_ENTER_SQ_WAKEUP != 0 {
                ring.sq_moved.notify();
            }
            if flags & IORING_ENTER_SQ_WAIT != 0 {
                loop {
                    let seen = ring.sq_moved.gen();
                    if ring.sq_pending() < ring.layout().sq_entries {
                        break;
                    }
                    linux_object::process::interruptible(ring.sq_moved.changed(seen)).await?;
                }
            }
            submitted = to_submit as usize;
        } else if to_submit > 0 {
            submitted = self.submit(&ring, to_submit).await;
        }
        if let Some((deadline, min_wait, sigmask, sigsz)) = wait {
            let min = min_complete.min(ring.layout().cq_entries);
            let mut guard = self.install_temp_sigmask(sigmask.into(), sigsz)?;
            // The wait is an I/O wait while requests are in flight, unless
            // the caller says not (`io_cqring_wait`: `current_pending_io`).
            let io = flags & IORING_ENTER_NO_IOWAIT == 0 && !ring.inflight.lock().is_empty();
            let _io = io.then(IoWait::begin);
            let r = self.wait_cqes(&ring, min, deadline, min_wait).await;
            if let Err(e) = r {
                if e == LxError::EINTR {
                    if let Some(g) = guard.as_mut() {
                        g.keep_for_signal();
                    }
                }
                drop(guard);
                if submitted == 0 {
                    return Err(e);
                }
            }
        }
        Ok(submitted)
    }

    /// The wait an `io_uring_enter` asked for: its deadline, and the signal
    /// mask to wait with and that mask's size.
    fn wait_args(
        &self,
        flags: u32,
        arg: usize,
        argsz: usize,
    ) -> LxResult<(Option<Duration>, Option<Duration>, usize, usize)> {
        if flags & IORING_ENTER_EXT_ARG == 0 {
            // `arg` is a signal mask of `argsz` bytes.
            return Ok((None, None, arg, argsz));
        }
        if arg == 0 {
            return Ok((None, None, 0, 0));
        }
        // `struct io_uring_getevents_arg`.
        if argsz != 24 {
            return Err(LxError::EINVAL);
        }
        let words = UserInPtr::<[u64; 3]>::from(arg).read()?;
        let sigmask = words[0] as usize;
        let sigsz = (words[1] & 0xffff_ffff) as usize;
        // `min_wait_usec` (`IORING_FEAT_MIN_TIMEOUT`).
        let min_wait = match words[1] >> 32 {
            0 => None,
            us => Some(kernel_hal::timer::timer_now() + Duration::from_micros(us)),
        };
        let ts = words[2] as usize;
        let deadline = if ts == 0 {
            None
        } else {
            let d = read_timespec(ts as u64)?;
            Some(if flags & IORING_ENTER_ABS_TIMER != 0 {
                d
            } else {
                kernel_hal::timer::timer_now() + d
            })
        };
        // The min-wait is waited in full even past a shorter timeout
        // (`io_cqring_min_timer_wakeup` arms the timeout after it).
        let deadline = match (deadline, min_wait) {
            (Some(d), Some(m)) => Some(d.max(m)),
            (d, _) => d,
        };
        Ok((deadline, min_wait, sigmask, sigsz))
    }

    /// Wait for `min` completions in the CQ: `ETIME` at the deadline,
    /// `EINTR` for a signal.
    /// With `min_wait`, once that instant has passed one completion is
    /// enough (`IORING_FEAT_MIN_TIMEOUT`).
    async fn wait_cqes(
        &self,
        ring: &Arc<Ring>,
        min: u32,
        deadline: Option<Duration>,
        min_wait: Option<Duration>,
    ) -> LxResult<()> {
        // A timeout request that fires ends the wait however few entries
        // there are (`io_should_wake`, `cq_timeouts`).
        let timeouts = ring.cq_timeouts.load(Ordering::Acquire);
        loop {
            let seen = ring.posted.gen();
            // `io_run_local_work`: a DEFER_TASKRUN ring's completions reach
            // the CQ as its submitter waits for them.
            ring.run_deferred();
            ring.flush_overflow();
            if ring.cq_ready() >= min || ring.cq_timeouts.load(Ordering::Acquire) != timeouts {
                return Ok(());
            }
            let now = kernel_hal::timer::timer_now();
            let short = match min_wait {
                Some(m) if now >= m => {
                    if ring.cq_ready() > 0 {
                        return Ok(());
                    }
                    None
                }
                m => m,
            };
            // Wake at the min-wait instant too, to look again.
            let wake = match (short, deadline) {
                (Some(m), Some(d)) => Some(m.min(d)),
                (m, d) => m.or(d),
            };
            let r = if deadline.is_some_and(|d| now >= d) {
                Err(LxError::ETIME)
            } else if let Some(w) = wake {
                let sleep = kernel_hal::thread::sleep_until(w);
                futures::pin_mut!(sleep);
                linux_object::process::interruptible(select(ring.posted.changed(seen), sleep))
                    .await
                    .map(|_| ())
            } else {
                linux_object::process::interruptible(ring.posted.changed(seen)).await
            };
            if let Err(e) = r {
                // A wait cut short still succeeds when there is something to
                // reap (`io_cqring_wait`'s last line).
                ring.flush_overflow();
                return if ring.cq_ready() > 0 { Ok(()) } else { Err(e) };
            }
        }
    }

    /// Take up to `n` entries off the SQ and carry them out. Returns how many
    /// were taken (`io_submit_sqes`).
    async fn submit(&mut self, ring: &Arc<Ring>, n: u32) -> usize {
        let sqes = ring.take_sqes_at(n);
        let end = sqes.last().map(|e| e.0);
        let mut taken = 0;
        let mut chain: Option<Chain> = None;
        // The open link has a request that failed its preparation.
        let mut chain_failed = false;
        let submit_all = ring.flags & IORING_SETUP_SUBMIT_ALL != 0;
        for (at, sqe) in sqes {
            taken += 1;
            let mut req = self.prep(ring, sqe);
            let failed = req.fail.is_some();
            if chain_failed && req.fail.is_none() {
                req.fail = Some(neg(LxError::ECANCELED));
            }
            let links = sqe.flags() & (IOSQE_IO_LINK | IOSQE_IO_HARDLINK) != 0;
            match chain.as_mut() {
                Some(c) if sqe.opcode() == op::LINK_TIMEOUT => {
                    let last = c.links.back_mut().unwrap();
                    if last.timeout.is_some() {
                        req.fail = Some(neg(LxError::EINVAL));
                        c.links.push_back(Link { req, timeout: None });
                    } else {
                        last.timeout = Some(req);
                    }
                }
                Some(c) => {
                    if sqe.flags() & IOSQE_IO_DRAIN != 0 {
                        c.drain = true;
                        ring.drain_next.store(true, Ordering::Relaxed);
                    }
                    c.links.push_back(Link { req, timeout: None })
                }
                None => {
                    if sqe.opcode() == op::LINK_TIMEOUT {
                        // Not after a linked request (`io_link_timeout_prep`).
                        req.fail = Some(neg(LxError::EINVAL));
                    }
                    let mut links = VecDeque::new();
                    links.push_back(Link { req, timeout: None });
                    let drain = (sqe.flags() & IOSQE_IO_DRAIN != 0)
                        | ring.drain_next.swap(false, Ordering::Relaxed);
                    chain = Some(Chain { links, drain });
                }
            }
            if failed {
                // A request that fails its preparation fails the link it is
                // in (`io_submit_fail_init`): the rest of the link is still
                // taken, and fails too. The submission stops where the
                // failed request ends its link, or is alone.
                let mut c = chain.take().unwrap();
                let n = c.links.len();
                for (i, l) in c.links.iter_mut().enumerate() {
                    if i + 1 < n && l.req.fail.is_none() {
                        l.req.fail = Some(neg(LxError::ECANCELED));
                    }
                }
                if links {
                    chain = Some(c);
                    chain_failed = true;
                    continue;
                }
                chain_failed = false;
                if !submit_all {
                    if let Some(end) = end {
                        ring.rewind_sq(end, at);
                    }
                    self.queue_chain(ring, c).await;
                    break;
                }
                self.queue_chain(ring, c).await;
                continue;
            }
            if !links {
                chain_failed = false;
                let c = chain.take().unwrap();
                self.queue_chain(ring, c).await;
            }
        }
        if let Some(c) = chain.take() {
            self.queue_chain(ring, c).await;
        }
        taken
    }

    /// Check a submission and take what it holds (`io_init_req`).
    fn prep(&self, ring: &Arc<Ring>, sqe: Sqe) -> Req {
        let mut req = Req {
            sqe,
            seq: ring.seq(),
            fail: None,
            file: None,
            file_in: None,
            inflight: None,
            cq_base: ring.completions.load(Ordering::Acquire),
            watch: Mutex::new(None),
            lazy: None,
            holds: Vec::new(),
            arm: Mutex::new(None),
            iovs: Mutex::new(None),
            big: Mutex::new(None),
            notif: Mutex::new(None),
            done_io: core::sync::atomic::AtomicUsize::new(0),
            dest: Mutex::new(None),
        };
        if let Err(e) = self.prep_check(ring, &mut req) {
            req.fail = Some(neg(e));
        }
        req
    }

    fn prep_check(&self, ring: &Arc<Ring>, req: &mut Req) -> LxResult<()> {
        let sqe = &req.sqe;
        let opcode = sqe.opcode();
        if sqe.flags() & !IOSQE_ALL != 0 {
            return Err(LxError::EINVAL);
        }
        if !supported(opcode) {
            return Err(LxError::EINVAL);
        }
        if let Some(r) = ring.restrictions.lock().as_ref() {
            if ring.enabled.load(Ordering::Acquire) {
                if !r.sqe_op[opcode as usize]
                    || sqe.flags() & !r.sqe_flags_allowed & !r.sqe_flags_required != 0
                    || sqe.flags() & r.sqe_flags_required != r.sqe_flags_required
                {
                    return Err(LxError::EACCES);
                }
            }
        }
        if sqe.flags() & IOSQE_BUFFER_SELECT != 0
            && !matches!(
                opcode,
                op::READ | op::READV | op::RECV | op::RECVMSG | op::READ_MULTISHOT | op::SEND
            )
        {
            return Err(LxError::EINVAL);
        }
        if matches!(opcode, op::SEND | op::RECV | op::RECVMSG | op::SENDMSG)
            && sqe.ioprio() as u32 & IORING_RECVSEND_BUNDLE != 0
            && (matches!(opcode, op::RECVMSG | op::SENDMSG)
                || sqe.flags() & IOSQE_BUFFER_SELECT == 0)
        {
            // `io_sendmsg_prep`, `io_recvmsg_prep`: bundles are for
            // `SEND` and `RECV` with selected buffers.
            return Err(LxError::EINVAL);
        }
        if matches!(
            opcode,
            op::READ
                | op::WRITE
                | op::READV
                | op::WRITEV
                | op::READ_FIXED
                | op::WRITE_FIXED
                | op::READ_MULTISHOT
        ) {
            // `io_prep_rw`: `ioprio_check_cap`.
            let prio = sqe.ioprio();
            let (class, level) = (prio >> 13, prio & 7);
            if class > 3 || (class == 0 && level != 0) {
                return Err(LxError::EINVAL);
            }
        }
        if opcode == op::ACCEPT {
            // `io_accept_prep`.
            let iou = sqe.ioprio() as u32;
            let slot = sqe.file_index();
            const SOCK_CLOEXEC: u32 = 0o2000000;
            const SOCK_NONBLOCK: u32 = 0o4000;
            if sqe.len() != 0
                || sqe.buf_index() != 0
                || iou
                    & !(IORING_ACCEPT_MULTISHOT | IORING_ACCEPT_DONTWAIT | IORING_ACCEPT_POLL_FIRST)
                    != 0
                || sqe.op_flags() & !(SOCK_CLOEXEC | SOCK_NONBLOCK) != 0
                || (slot != 0 && sqe.op_flags() & SOCK_CLOEXEC != 0)
                || (slot != 0
                    && iou & IORING_ACCEPT_MULTISHOT != 0
                    && slot != IORING_FILE_INDEX_ALLOC)
            {
                return Err(LxError::EINVAL);
            }
        }
        let p = sqe.personality();
        if p != 0 && !ring.personalities.lock().contains_key(&p) {
            return Err(LxError::EINVAL);
        }
        let nop_file = opcode == op::NOP && sqe.op_flags() & IORING_NOP_FILE != 0;
        if needs_file(opcode) || nop_file {
            let fixed = sqe.flags() & IOSQE_FIXED_FILE != 0
                || (nop_file && sqe.op_flags() & IORING_NOP_FIXED_FILE != 0);
            req.lazy = Some((sqe.fd(), fixed));
        } else if sqe.flags() & IOSQE_FIXED_FILE != 0
            && !matches!(opcode, op::CLOSE | op::NOP)
            && sqe.fd() >= 0
        {
            // `needs_file` is false: the flag is refused for such an op only
            // where Linux refuses it.
        }
        if matches!(opcode, op::READ_FIXED | op::WRITE_FIXED) {
            if let Some(t) = ring.hold_tag(&ring.buf_tags, sqe.buf_index() as usize) {
                req.holds.push(t);
            }
        }
        if matches!(opcode, op::SPLICE | op::TEE) {
            let fixed = sqe.op_flags() & SPLICE_F_FD_IN_FIXED != 0;
            req.file_in = Some(self.file_of(ring, sqe.splice_fd_in(), fixed)?);
        }
        Ok(())
    }

    /// Look up the request's file now that it runs: `-EBADF` (or whatever
    /// the lookup says) is then its completion.
    fn assign_file(&self, ring: &Arc<Ring>, req: &mut Req) {
        if let Some((fd, fixed)) = req.lazy.take() {
            if req.fail.is_none() {
                match self.file_of(ring, fd, fixed) {
                    Ok(f) => {
                        req.file = Some(f);
                        if fixed {
                            if let Some(t) = ring.hold_tag(&ring.file_tags, fd as u32 as usize) {
                                req.holds.push(t);
                            }
                        }
                    }
                    Err(e) => req.fail = Some(neg(e)),
                }
            }
        }
    }

    /// The file `fd` names: a registered one with `fixed`.
    fn file_of(&self, ring: &Arc<Ring>, fd: i32, fixed: bool) -> LxResult<Arc<dyn FileLike>> {
        if fixed {
            let files = ring.files.lock();
            return files
                .get(fd as u32 as usize)
                .and_then(|f| f.clone())
                .ok_or(LxError::EBADF);
        }
        if fd < 0 {
            return Err(LxError::EBADF);
        }
        self.linux_process().get_file_like(fd.into())
    }

    /// Start a chain: in this thread as far as it goes without waiting, the
    /// rest on the worker. Behind a drain it waits its turn.
    async fn queue_chain(&mut self, ring: &Arc<Ring>, chain: Chain) {
        let drain_pending = !ring.drain.lock().is_empty();
        if drain_pending || (chain.drains() && ring.older_inflight(chain.first_seq())) {
            for l in chain.links.iter() {
                let _ = l;
            }
            let chain = register_chain(ring, chain, self.zircon_process().id());
            ring.drain.lock().push_back(Box::new(Work::Chain(chain)));
            self.hand_to_worker(ring, Work::Drain);
            return;
        }
        if let Some(rest) = self.run_chain_inline(ring, chain).await {
            let rest = register_chain(ring, rest, self.zircon_process().id());
            // Watch a polled ring now, before anything else can post on it:
            // the poll then completes where that ring posts.
            let mut arm = None;
            if let Some(l) = rest.links.front() {
                if l.timeout.is_none() {
                    if let Some(u) = watch_ring(ring, &l.req) {
                        *l.req.watch.lock() = Some(u);
                    }
                }
                if l.req.watch.lock().is_none() {
                    if let Some(a) = arm_poll(ring, &l.req) {
                        *l.req.arm.lock() = Some(a);
                    }
                }
                if l.req.op() == op::FUTEX_WAIT {
                    arm = l.req.inflight.clone();
                }
            }
            self.hand_to_worker(ring, Work::Chain(rest));
            // A futex wait checks the word when it is submitted, so a wake
            // submitted after it finds it waiting: the submission returns
            // once the worker has it queued on the futex.
            if let Some(inf) = arm {
                loop {
                    let seen = inf.notify.gen();
                    if inf.armed.load(Ordering::Acquire) {
                        break;
                    }
                    inf.notify.changed(seen).await;
                }
            }
        }
    }

    /// Run `chain` as far as it goes without waiting; what is left of it, if
    /// a request in it has to wait.
    async fn run_chain_inline(&mut self, ring: &Arc<Ring>, mut chain: Chain) -> Option<Chain> {
        while let Some(mut link) = chain.links.pop_front() {
            self.assign_file(ring, &mut link.req);
            if link.req.fail.is_none()
                && (link.timeout.is_some() || self.must_wait(ring, &link.req))
            {
                chain.links.push_front(link);
                return Some(chain);
            }
            let (res, cflags) = match link.req.fail {
                Some(r) => (r, 0),
                None => match self.run_one(ring, &link.req, true).await {
                    Issued::Done(r, f) => (r, f),
                    Issued::WouldBlock => {
                        chain.links.push_front(link);
                        return Some(chain);
                    }
                },
            };
            let ok = link_ok(&link.req, res);
            complete(ring, &link.req, res, cflags, false);
            if let Some(t) = &link.timeout {
                complete(ring, t, disarmed(t), 0, false);
            }
            if !ok && link.req.sqe.flags() & IOSQE_IO_HARDLINK == 0 {
                let quiet = link.req.sqe.flags() & IOSQE_CQE_SKIP_SUCCESS != 0;
                cancel_rest_quiet(ring, chain, false, quiet);
                return None;
            }
        }
        None
    }

    /// Run what is left of a chain on the worker, waiting where it has to.
    async fn run_chain_async(&mut self, ring: &Arc<Ring>, mut chain: Chain) {
        while let Some(mut link) = chain.links.pop_front() {
            self.assign_file(ring, &mut link.req);
            let (res, cflags) = match link.req.fail {
                Some(r) => (r, 0),
                None => self.run_waiting(ring, &link).await,
            };
            if res == SILENT {
                if let Some(t) = &link.timeout {
                    complete(ring, t, SILENT, 0, true);
                }
                done_inflight(ring, &link.req);
                cancel_rest(ring, chain, true);
                return;
            }
            let ok = link_ok(&link.req, res);
            complete(ring, &link.req, res, cflags, true);
            if !ok && link.req.sqe.flags() & IOSQE_IO_HARDLINK == 0 {
                let quiet = link.req.sqe.flags() & IOSQE_CQE_SKIP_SUCCESS != 0;
                cancel_rest_quiet(ring, chain, true, quiet);
                return;
            }
        }
    }

    /// One request of a chain on the worker, with its linked timeout: what it
    /// completes with (the timeout's own completion is posted here).
    async fn run_waiting(&mut self, ring: &Arc<Ring>, link: &Link) -> (i32, u32) {
        let req = &link.req;
        let inf = req.inflight.clone().unwrap();
        let Some(t) = &link.timeout else {
            let work = Armed(self.run_one(ring, req, false), inf.clone());
            futures::pin_mut!(work);
            let stop = cancelled(&inf);
            futures::pin_mut!(stop);
            return match select(work, stop).await {
                Either::Left((Issued::Done(r, f), _)) => (r, f),
                Either::Left((Issued::WouldBlock, _)) => (neg(LxError::EAGAIN), 0),
                Either::Right((r, _)) => (r, 0),
            };
        };
        let ts = match t.fail {
            Some(r) => {
                complete(ring, t, r, 0, true);
                return (neg(LxError::ECANCELED), 0);
            }
            None => timeout_arg(&t.sqe),
        };
        let ts = match ts {
            Ok(ts) => ts,
            Err(e) => {
                complete(ring, t, neg(e), 0, true);
                return (neg(LxError::ECANCELED), 0);
            }
        };
        let deadline = deadline_of(ts, t.sqe.op_flags());
        let tinf = t.inflight.clone().unwrap();
        let work = Armed(self.run_one(ring, req, false), inf.clone());
        futures::pin_mut!(work);
        let stop = cancelled(&inf);
        futures::pin_mut!(stop);
        let work = select(work, stop);
        let expire = async {
            let sleep = kernel_hal::thread::sleep_until(deadline);
            futures::pin_mut!(sleep);
            let tstop = cancelled(&tinf);
            futures::pin_mut!(tstop);
            match select(sleep, tstop).await {
                Either::Left(_) => None,
                Either::Right((r, _)) => Some(r),
            }
        };
        futures::pin_mut!(expire);
        let finish = |done: Either<(Issued, _), (i32, _)>| match done {
            Either::Left((Issued::Done(r, f), _)) => (r, f),
            Either::Left((Issued::WouldBlock, _)) => (neg(LxError::EAGAIN), 0),
            Either::Right((r, _)) => (r, 0),
        };
        match select(work, expire).await {
            Either::Left((done, _)) => {
                complete(ring, t, disarmed(t), 0, true);
                finish(done)
            }
            Either::Right((None, _)) => {
                // A linked timeout's `-ETIME` is its success
                // (`IOSQE_CQE_SKIP_SUCCESS` drops it).
                let fired = if t.sqe.flags() & IOSQE_CQE_SKIP_SUCCESS != 0 {
                    SILENT
                } else {
                    neg(LxError::ETIME)
                };
                complete(ring, t, fired, 0, true);
                (neg(LxError::ECANCELED), 0)
            }
            Either::Right((Some(r), work)) => {
                // The timeout itself was cancelled: the request goes on.
                complete(ring, t, r, 0, true);
                finish(work.await)
            }
        }
    }

    /// Whether `req` has to wait, so that it cannot run in the submitter.
    fn must_wait(&self, _ring: &Arc<Ring>, req: &Req) -> bool {
        let sqe = &req.sqe;
        if sqe.flags() & IOSQE_ASYNC != 0 {
            return true;
        }
        let opcode = sqe.opcode();
        match opcode {
            op::TIMEOUT | op::WAITID | op::FUTEX_WAIT | op::READ_MULTISHOT => return true,
            op::RECV | op::RECVMSG if sqe.ioprio() as u32 & IORING_RECV_MULTISHOT != 0 => {
                return true
            }
            op::ACCEPT if sqe.ioprio() as u32 & IORING_ACCEPT_MULTISHOT != 0 => return true,
            op::EPOLL_WAIT => {
                let file = req.file.as_ref().unwrap();
                return ready_now(file, PollEvents::IN).is_empty();
            }
            op::POLL_ADD => {
                if sqe.len() & IORING_POLL_ADD_MULTI != 0 {
                    return true;
                }
                let file = req.file.as_ref().unwrap();
                return ready_now(file, poll_events(sqe.op_flags())).is_empty();
            }
            _ => {}
        }
        let Some(file) = req.file.as_ref() else {
            return false;
        };
        let msg_dontwait = matches!(
            opcode,
            op::SEND | op::RECV | op::SENDMSG | op::RECVMSG | op::SEND_ZC | op::SENDMSG_ZC
        ) && sqe.op_flags() as usize & MSG_DONTWAIT != 0;
        let dir = match opcode {
            op::READ | op::READV | op::READ_FIXED | op::RECV | op::RECVMSG | op::ACCEPT => {
                PollEvents::IN
            }
            op::WRITE
            | op::WRITEV
            | op::WRITE_FIXED
            | op::SEND
            | op::SENDMSG
            | op::SEND_ZC
            | op::SENDMSG_ZC => PollEvents::OUT,
            // A non-blocking connect too: `io_connect` takes its
            // `EINPROGRESS` as a cue to poll, and completes with the result.
            op::CONNECT => return true,
            // `io_splice_prep`, `io_tee_prep`: always on io-wq
            // (`REQ_F_FORCE_ASYNC`).
            op::SPLICE | op::TEE => return true,
            _ => return false,
        };
        // A pipe or FIFO read or written through the ring waits for its
        // data even when its descriptor is O_NONBLOCK: Linux arms a poll and
        // retries (`io_rw_should_retry`, pipes having `FMODE_NOWAIT`).
        let accept_dontwait =
            opcode == op::ACCEPT && sqe.ioprio() as u32 & IORING_ACCEPT_DONTWAIT != 0;
        let ring_waits = !accept_dontwait && nowait_file(file);
        if msg_dontwait || (file.flags().non_block() && !ring_waits) || !can_wait(file) {
            return false;
        }
        // `MSG_WAITALL` can need more than is there now: such a read waits
        // on the worker for the rest, never in the submitter.
        if matches!(opcode, op::RECV | op::RECVMSG) && sqe.op_flags() as usize & MSG_WAITALL != 0 {
            return true;
        }
        ready_now(file, dir).is_empty()
    }

    /// `IORING_OP_URING_CMD` on a socket (`io_uring_cmd_sock`): `cmd_op` in
    /// the low half of `off`, `level` and `optname` in `addr`, `optlen` in
    /// `file_index`'s place, `optval` in `addr3`. A file with no command of
    /// its own is `EOPNOTSUPP`.
    /// A `SEND`, `SENDMSG` or zero-copy one. In the submitter it does not
    /// wait (`MSG_DONTWAIT`, as Linux issues it `IO_URING_F_NONBLOCK`):
    /// `None` hands it to the worker, which goes on from what went out
    /// already when `MSG_WAITALL` on a stream wants the rest
    /// (`io_net_retry`, `done_io`).
    async fn send_any(
        &mut self,
        req: &Req,
        inline: bool,
        fd: usize,
        flags: usize,
    ) -> Option<LxResult<usize>> {
        let sqe = &req.sqe;
        let (addr, len) = (sqe.addr() as usize, sqe.len() as usize);
        let user_dontwait = flags & MSG_DONTWAIT != 0;
        let try_flags = if inline { flags | MSG_DONTWAIT } else { flags };
        let skip = req.done_io.load(Ordering::Relaxed);
        let msg = matches!(sqe.opcode(), op::SENDMSG | op::SENDMSG_ZC);
        let vectored = !msg && sqe.ioprio() as u32 & IORING_SEND_VECTORIZED != 0;
        let mut whole = 0;
        let r = loop {
            let r = if msg || vectored {
                let hdr = if msg {
                    match self.read_msghdr(addr) {
                        Ok(h) => h,
                        Err(e) => break Err(e),
                    }
                } else {
                    // `addr` is an iovec array of `len` entries.
                    linux_object::net::MsgHdr::from_parts(
                        sqe.off() as usize,
                        sqe.addr_len() as u32,
                        addr,
                        len,
                        0,
                        0,
                        0,
                    )
                };
                self.sendmsg_hdr_from(fd, &hdr, try_flags, skip, &mut whole)
                    .await
            } else {
                whole = len.saturating_sub(skip);
                match req_dest(req) {
                    Ok(d) => {
                        self.sendto_addr(fd, (addr + skip).into(), whole, try_flags, d)
                            .await
                    }
                    Err(e) => Err(e),
                }
            };
            if nb_retry(req, inline, &r) {
                let _ = Ready::new(req.file.as_ref().unwrap(), PollEvents::OUT).await;
                continue;
            }
            break r;
        };
        let stream = req
            .file
            .as_ref()
            .and_then(|f| f.as_socket().ok())
            .is_some_and(|s| {
                matches!(
                    s.socket_type(),
                    Some(linux_object::net::SocketType::SOCK_STREAM)
                        | Some(linux_object::net::SocketType::SOCK_SEQPACKET)
                )
            });
        let waitall = flags & MSG_WAITALL != 0 && stream;
        match r {
            Err(LxError::EAGAIN) if inline && !user_dontwait => None,
            Ok(n) if inline && waitall && n < whole => {
                req.done_io.store(skip + n, Ordering::Relaxed);
                None
            }
            Ok(n) => Some(Ok(skip + n)),
            Err(_) if skip > 0 => Some(Ok(skip)),
            Err(e) => Some(Err(e)),
        }
    }

    fn socket_cmd(&mut self, req: &Req, fd: usize) -> Issued {
        const SIOCINQ: u32 = 0;
        const SIOCOUTQ: u32 = 1;
        const GETSOCKOPT: u32 = 2;
        const SETSOCKOPT: u32 = 3;
        const GETSOCKNAME: u32 = 5;
        const SOL_SOCKET: usize = 1;
        let sqe = &req.sqe;
        if !req.file.as_ref().is_some_and(|f| f.as_socket().is_ok()) {
            return Issued::Done(neg(LxError::EOPNOTSUPP), 0);
        }
        let cmd = sqe.off() as u32;
        let level = sqe.addr() as u32 as usize;
        let optname = (sqe.addr() >> 32) as usize;
        let optlen = sqe.file_index();
        let optval = sqe.addr3() as usize;
        let r = match cmd {
            // `SOCKET_URING_OP_SIOCINQ`, `SOCKET_URING_OP_SIOCOUTQ`: the
            // protocol's `ioctl` answers, in the CQE (inet sockets only).
            SIOCINQ | SIOCOUTQ => {
                let f = req.file.as_ref().unwrap();
                let Some(out) = f.unsent_bytes() else {
                    return Issued::Done(neg(LxError::EOPNOTSUPP), 0);
                };
                if cmd == SIOCOUTQ {
                    Ok(out.min(i32::MAX as usize))
                } else if f.as_socket().is_ok_and(|s| s.is_listening()) {
                    Err(LxError::EINVAL)
                } else {
                    Ok(f.readable_bytes().unwrap_or(0).min(i32::MAX as usize))
                }
            }
            GETSOCKOPT => {
                if level != SOL_SOCKET {
                    return Issued::Done(neg(LxError::EOPNOTSUPP), 0);
                }
                let len = core::sync::atomic::AtomicU32::new(optlen);
                match self.sys_getsockopt(
                    fd,
                    level,
                    optname,
                    optval.into(),
                    crate::net::KernelOptLen(&len),
                ) {
                    Ok(_) => Ok(len.load(Ordering::Relaxed) as usize),
                    Err(e) => Err(e),
                }
            }
            SETSOCKOPT => self.sys_setsockopt(fd, level, optname, optval.into(), optlen as usize),
            GETSOCKNAME => {
                if sqe.ioprio() != 0
                    || (sqe.off() >> 32) != 0
                    || sqe.len() != 0
                    || sqe.op_flags() != 0
                {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                match optlen {
                    0 => self.sys_getsockname(fd, (sqe.addr() as usize).into(), optval.into()),
                    1 => self.sys_getpeername(fd, (sqe.addr() as usize).into(), optval.into()),
                    _ => Err(LxError::EINVAL),
                }
            }
            _ => Err(LxError::EOPNOTSUPP),
        };
        match r {
            Ok(v) => Issued::Done(v as i32, 0),
            Err(e) => Issued::Done(neg(e), 0),
        }
    }

    /// Carry out one request. `inline` in the submitter, where nothing may
    /// wait; on the worker otherwise.
    fn run_one<'b>(
        &'b mut self,
        ring: &'b Arc<Ring>,
        req: &'b Req,
        inline: bool,
    ) -> Pin<Box<dyn Future<Output = Issued> + Send + 'b>> {
        Box::pin(async move {
            let guard = req.file.as_ref().map(|f| {
                AliasGuard::new(
                    self.linux_process() as *const LinuxProcess as usize,
                    f.clone(),
                )
            });
            let fd = guard.as_ref().map(|g| g.fd());
            let creds = match req.sqe.personality() {
                0 => None,
                p => ring.personalities.lock().get(&p).cloned(),
            };
            let r = match creds {
                None => self.issue(ring, req, fd, inline).await,
                Some(c) => {
                    let thread = self.thread;
                    let proc = thread.proc().linux();
                    let tid = thread.id();
                    let work = Box::pin(self.issue(ring, req, fd, inline));
                    WithCreds {
                        proc,
                        tid,
                        creds: c,
                        work,
                    }
                    .await
                }
            };
            drop(guard);
            r
        })
    }

    /// The operation itself (`io_issue_sqe`).
    async fn issue(
        &mut self,
        ring: &Arc<Ring>,
        req: &Req,
        fd: Option<FileDesc>,
        inline: bool,
    ) -> Issued {
        let sqe = req.sqe;
        let fdn = || fd.unwrap_or(FileDesc::from(-1i32));
        let fdu = || usize::from(fdn());
        let addr = sqe.addr() as usize;
        let addr2 = sqe.off() as usize;
        let len = sqe.len() as usize;
        let off = sqe.off();
        let opf = sqe.op_flags();
        let done = |r: SysResult| Issued::Done(res_of(r), 0);
        match sqe.opcode() {
            op::NOP => {
                if opf
                    & !(IORING_NOP_INJECT_RESULT
                        | IORING_NOP_FILE
                        | IORING_NOP_FIXED_FILE
                        | 1 << 3
                        | 1 << 4
                        | IORING_NOP_CQE32)
                    != 0
                {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                if opf & IORING_NOP_CQE32 != 0 {
                    if ring.flags & (IORING_SETUP_CQE32 | IORING_SETUP_CQE_MIXED) == 0 {
                        return Issued::Done(neg(LxError::EINVAL), 0);
                    }
                    *req.big.lock() = Some([sqe.off(), sqe.addr()]);
                }
                let r = if opf & IORING_NOP_INJECT_RESULT != 0 {
                    sqe.len() as i32
                } else {
                    0
                };
                Issued::Done(r, 0)
            }
            op::READ_MULTISHOT => {
                if sqe.flags() & IOSQE_BUFFER_SELECT == 0
                    || sqe.ioprio() != 0
                    || addr != 0
                    || off != 0 && off != u64::MAX
                {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                if !can_wait(req.file.as_ref().unwrap()) {
                    return Issued::Done(neg(LxError::EBADFD), 0);
                }
                self.issue_multishot(ring, req, fdn()).await
            }
            op::RECV | op::RECVMSG if sqe.ioprio() as u32 & IORING_RECV_MULTISHOT != 0 => {
                if sqe.flags() & IOSQE_BUFFER_SELECT == 0
                    || sqe.op_flags() as usize & MSG_WAITALL != 0
                    || sqe.ioprio() as u32
                        & !(IORING_RECVSEND_POLL_FIRST
                            | IORING_RECV_MULTISHOT
                            | IORING_RECVSEND_BUNDLE)
                        != 0
                {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                self.issue_multishot(ring, req, fdn()).await
            }
            op::SEND if sqe.flags() & IOSQE_BUFFER_SELECT != 0 => {
                self.issue_send_selected(ring, req, fdu(), inline).await
            }
            op::RECV
                if sqe.flags() & IOSQE_BUFFER_SELECT != 0
                    && sqe.ioprio() as u32 & IORING_RECVSEND_BUNDLE != 0 =>
            {
                self.issue_recv_bundle(ring, req, fdn(), inline).await
            }
            op::READ | op::READ_FIXED | op::READV | op::RECV | op::RECVMSG
                if sqe.flags() & IOSQE_BUFFER_SELECT != 0 =>
            {
                self.issue_selected(ring, req, fdn(), inline).await
            }
            op::READ | op::READ_FIXED => {
                if sqe.opcode() == op::READ_FIXED {
                    if let Err(e) = fixed_range(ring, sqe.buf_index(), addr, len) {
                        return Issued::Done(neg(e), 0);
                    }
                }
                loop {
                    let r = self.rw_read(fdn(), addr, len, off, opf as usize).await;
                    if r == Err(LxError::EAGAIN) && !inline && nb_pipe(req) {
                        let _ = Ready::new(req.file.as_ref().unwrap(), PollEvents::IN).await;
                        continue;
                    }
                    return done(r);
                }
            }
            op::WRITE | op::WRITE_FIXED => {
                if sqe.opcode() == op::WRITE_FIXED {
                    if let Err(e) = fixed_range(ring, sqe.buf_index(), addr, len) {
                        return Issued::Done(neg(e), 0);
                    }
                }
                loop {
                    let r = self.rw_write(fdn(), addr, len, off, opf as usize).await;
                    if r == Err(LxError::EAGAIN) && !inline && nb_pipe(req) {
                        let _ = Ready::new(req.file.as_ref().unwrap(), PollEvents::OUT).await;
                        continue;
                    }
                    return done(r);
                }
            }
            op::READV | op::WRITEV if req.iovs.lock().is_some() => {
                let v = req.iovs.lock().clone().unwrap();
                done(
                    self.rw_iovs_kernel(fdn(), &v, off, opf as usize, sqe.opcode() == op::WRITEV)
                        .await,
                )
            }
            op::READV => {
                let r = if off == u64::MAX || off as i64 == -1 {
                    if opf != 0 {
                        self.sys_preadv2(fdn(), addr.into(), len, -1, opf as usize)
                            .await
                    } else {
                        self.sys_readv(fdn(), addr.into(), len).await
                    }
                } else {
                    match self
                        .sys_preadv2(fdn(), addr.into(), len, off as i64, opf as usize)
                        .await
                    {
                        Err(LxError::ESPIPE) => {
                            self.sys_preadv2(fdn(), addr.into(), len, -1, opf as usize)
                                .await
                        }
                        r => r,
                    }
                };
                done(r)
            }
            op::WRITEV => {
                let r = if off == u64::MAX || off as i64 == -1 {
                    if opf != 0 {
                        self.sys_pwritev2(fdn(), addr.into(), len, -1, opf as usize)
                            .await
                    } else {
                        self.sys_writev(fdn(), addr.into(), len).await
                    }
                } else {
                    match self
                        .sys_pwritev2(fdn(), addr.into(), len, off as i64, opf as usize)
                        .await
                    {
                        Err(LxError::ESPIPE) => {
                            self.sys_pwritev2(fdn(), addr.into(), len, -1, opf as usize)
                                .await
                        }
                        r => r,
                    }
                };
                done(r)
            }
            op::FSYNC => {
                if opf & !IORING_FSYNC_DATASYNC != 0 || addr != 0 || sqe.buf_index() != 0 {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                if opf & IORING_FSYNC_DATASYNC != 0 {
                    done(self.sys_fdatasync(fdn()).await)
                } else {
                    done(self.sys_fsync(fdn()).await)
                }
            }
            op::SYNC_FILE_RANGE => {
                done(self.sys_sync_file_range(fdn(), off as usize, len, opf as usize))
            }
            op::FALLOCATE => done(self.sys_fallocate(fdn(), len, off as usize, addr)),
            op::FADVISE => done(self.sys_fadvise64(fdn(), off as usize, len, opf as usize)),
            op::MADVISE => done(self.sys_madvise(addr, len, opf as usize)),
            op::FTRUNCATE => {
                if addr != 0 || len != 0 || opf != 0 {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                done(self.sys_ftruncate(fdn(), off as usize))
            }
            op::SENDMSG => match self.send_any(req, inline, fdu(), opf as usize).await {
                Some(r) => done(r),
                None => Issued::WouldBlock,
            },
            op::SEND_ZC | op::SENDMSG_ZC => {
                // `io_send_zc_prep`: the data is copied here, so the
                // notification follows at once, saying so with
                // `IORING_SEND_ZC_REPORT_USAGE`.
                let rflags = sqe.ioprio() as u32;
                if rflags
                    & !(IORING_RECVSEND_POLL_FIRST
                        | IORING_RECVSEND_FIXED_BUF
                        | IORING_SEND_ZC_REPORT_USAGE
                        | IORING_SEND_VECTORIZED)
                    != 0
                    || sqe.flags() & IOSQE_CQE_SKIP_SUCCESS != 0
                    || (sqe.opcode() == op::SENDMSG_ZC && rflags & IORING_SEND_VECTORIZED != 0)
                {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                if rflags & IORING_RECVSEND_FIXED_BUF == 0 && sqe.buf_index() != 0 {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                if !req.file.as_ref().is_some_and(|f| f.as_socket().is_ok()) {
                    return Issued::Done(neg(LxError::ENOTSOCK), 0);
                }
                if rflags & IORING_RECVSEND_FIXED_BUF != 0 {
                    let r = if sqe.opcode() == op::SEND_ZC && rflags & IORING_SEND_VECTORIZED == 0 {
                        fixed_range(ring, sqe.buf_index(), addr, len as usize)
                    } else if (sqe.buf_index() as usize) < ring.buffers.lock().len() {
                        Ok(())
                    } else {
                        Err(LxError::EFAULT)
                    };
                    if let Err(e) = r {
                        return Issued::Done(neg(e), 0);
                    }
                }
                let flags = opf as usize | MSG_NOSIGNAL;
                let Some(r) = self.send_any(req, inline, fdu(), flags).await else {
                    return Issued::WouldBlock;
                };
                let usage = if rflags & IORING_SEND_ZC_REPORT_USAGE != 0 {
                    IORING_NOTIF_USAGE_ZC_COPIED
                } else {
                    0
                };
                *req.notif.lock() = Some(usage);
                let (res, _) = match r {
                    Ok(n) => (n as i32, 0),
                    Err(e) => (neg(e), 0),
                };
                Issued::Done(res, IORING_CQE_F_MORE)
            }
            op::RECVMSG => loop {
                let r = self.sys_recvmsg(fdu(), addr.into(), opf as usize).await;
                if nb_retry(req, inline, &r) {
                    let _ = Ready::new(req.file.as_ref().unwrap(), PollEvents::IN).await;
                    continue;
                }
                return done(r);
            },
            op::SEND => {
                let dest = sqe.off() as usize;
                let dlen = sqe.addr_len() as usize;
                // `ioprio` holds IORING_RECVSEND_* (`io_sendmsg_prep`).
                let rflags = sqe.ioprio() as u32;
                if rflags & !(IORING_RECVSEND_POLL_FIRST | IORING_SEND_VECTORIZED) != 0 {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                let _ = (dest, dlen);
                match self.send_any(req, inline, fdu(), opf as usize).await {
                    Some(r) => done(r),
                    None => Issued::WouldBlock,
                }
            }
            op::RECV => loop {
                let r = self
                    .sys_recvfrom(fdu(), addr.into(), len, opf as usize, 0.into(), 0.into())
                    .await;
                if nb_retry(req, inline, &r) {
                    let _ = Ready::new(req.file.as_ref().unwrap(), PollEvents::IN).await;
                    continue;
                }
                return done(r);
            },
            op::ACCEPT if sqe.ioprio() as u32 & IORING_ACCEPT_MULTISHOT != 0 && !inline => {
                // A completion per connection, flagged MORE, until an error
                // or a full CQ ends it (`io_accept` with
                // `IORING_ACCEPT_MULTISHOT`).
                let inf = req.inflight.clone().unwrap();
                loop {
                    if let Some(r) = inf.is_cancelled() {
                        return Issued::Done(r, 0);
                    }
                    let r = self
                        .sys_accept4(fdu(), addr.into(), addr2.into(), opf as usize)
                        .await;
                    if r == Err(LxError::EAGAIN) {
                        let seen = inf.notify.gen();
                        let wait = Ready::new(req.file.as_ref().unwrap(), PollEvents::IN);
                        futures::pin_mut!(wait);
                        let _ = select(wait, inf.notify.changed(seen)).await;
                        continue;
                    }
                    let res = match self.direct_install(ring, sqe.file_index(), r) {
                        Issued::Done(res, _) => res,
                        other => return other,
                    };
                    if res < 0 {
                        return Issued::Done(res, 0);
                    }
                    let cqe = Cqe {
                        user_data: req.user_data(),
                        res,
                        flags: IORING_CQE_F_MORE | sock_nonempty(req),
                        big: [0; 2],
                    };
                    if !ring.post_more(cqe) {
                        return Issued::Done(res, 0);
                    }
                }
            }
            op::ACCEPT => {
                // `accept_flags`; `ioprio` holds IORING_ACCEPT_* (multishot,
                // dontwait, poll first), none of which changes one accept.
                let r = loop {
                    let r = self
                        .sys_accept4(fdu(), addr.into(), addr2.into(), opf as usize)
                        .await;
                    if nb_retry(req, inline, &r) {
                        let _ = Ready::new(req.file.as_ref().unwrap(), PollEvents::IN).await;
                        continue;
                    }
                    break r;
                };
                let ok = r.is_ok();
                match self.direct_install(ring, sqe.file_index(), r) {
                    Issued::Done(res, f) if ok && res >= 0 => {
                        Issued::Done(res, f | sock_nonempty(req))
                    }
                    other => other,
                }
            }
            op::URING_CMD => self.socket_cmd(req, fdu()),
            op::CONNECT => {
                let r = self.sys_connect(fdu(), addr.into(), addr2).await;
                // A non-blocking socket's connect in progress completes when
                // it is writable, with its outcome (`io_connect`'s
                // `in_progress`: `sock_error`).
                if r == Err(LxError::EINPROGRESS) && !inline {
                    if let Some(f) = req.file.as_ref() {
                        let _ = Ready::new(f, PollEvents::OUT).await;
                        let e = f.as_socket().map(|s| s.take_so_error()).unwrap_or(0);
                        return Issued::Done(-(e as i32).abs(), 0);
                    }
                }
                done(r)
            }
            op::BIND => done(self.sys_bind(fdu(), addr.into(), addr2).await),
            op::LISTEN => done(self.sys_listen(fdu(), len)),
            op::SHUTDOWN => done(self.sys_shutdown(fdu(), len)),
            op::SOCKET => {
                let r = self.sys_socket(sqe.fd() as usize, off as usize, len);
                self.direct_install(ring, sqe.file_index(), r)
            }
            op::EPOLL_WAIT => {
                if off != 0 || opf != 0 || sqe.buf_index() != 0 || sqe.splice_fd_in() != 0 {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                // `epoll_sendevents`: what is ready now; nothing yet waits
                // for the epoll file to be readable.
                let file = req.file.clone().unwrap();
                loop {
                    match self.sys_epoll_wait(fdn(), addr.into(), len, 0).await {
                        Ok(0) if !inline => {
                            let _ = Ready::new(&file, PollEvents::IN).await;
                        }
                        Ok(0) => return Issued::WouldBlock,
                        r => return done(r),
                    }
                }
            }
            op::PIPE => {
                if sqe.fd() != 0 || off != 0 || sqe.addr3() != 0 {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                done(self.pipe_op(ring, addr, opf as usize, sqe.file_index()))
            }
            op::OPENAT => {
                // `io_openat_prep`: a direct descriptor has no close-on-exec.
                if sqe.file_index() != 0 && opf as usize & O_CLOEXEC != 0 {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                let r = self.sys_openat(sqe.fd().into(), addr.into(), opf as usize, len);
                self.direct_install(ring, sqe.file_index(), r)
            }
            op::OPENAT2 => {
                if sqe.file_index() != 0 {
                    match UserInPtr::<u64>::from(addr2).read() {
                        Ok(f) if f as usize & O_CLOEXEC != 0 => {
                            return Issued::Done(neg(LxError::EINVAL), 0)
                        }
                        Ok(_) => {}
                        Err(e) => return Issued::Done(neg(e.into()), 0),
                    }
                }
                let r = self
                    .sys_openat2(sqe.fd().into(), addr.into(), addr2.into(), len)
                    .await;
                self.direct_install(ring, sqe.file_index(), r)
            }
            op::CLOSE => {
                let slot = sqe.file_index();
                if slot != 0 {
                    if sqe.fd() != 0 || sqe.flags() & IOSQE_FIXED_FILE != 0 {
                        return Issued::Done(neg(LxError::EINVAL), 0);
                    }
                    // `io_fixed_fd_remove`: no table, past it, empty slot.
                    let mut files = ring.files.lock();
                    if files.is_empty() {
                        return Issued::Done(neg(LxError::ENXIO), 0);
                    }
                    return match files.get_mut(slot as usize - 1) {
                        Some(s) if s.is_some() => {
                            *s = None;
                            drop(files);
                            ring.release_tag(&ring.file_tags, slot as usize - 1);
                            Issued::Done(0, 0)
                        }
                        Some(_) => Issued::Done(neg(LxError::EBADF), 0),
                        None => Issued::Done(neg(LxError::EINVAL), 0),
                    };
                }
                if sqe.flags() & IOSQE_FIXED_FILE != 0 || addr != 0 || len != 0 || off != 0 {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                // An io_uring descriptor is not closed through its own ring
                // (`io_close`: `io_is_uring_fops`).
                if let Ok(f) = self.linux_process().get_file_like(sqe.fd().into()) {
                    if f.downcast_ref::<IoUring>().is_some() {
                        return Issued::Done(neg(LxError::EBADF), 0);
                    }
                }
                done(self.sys_close(sqe.fd().into()))
            }
            op::STATX => done(self.sys_statx(
                sqe.fd().into(),
                addr.into(),
                opf as usize,
                len as u32,
                addr2.into(),
            )),
            op::EPOLL_CTL => {
                done(self.sys_epoll_ctl(fdn(), len as i32, (off as i32).into(), addr.into()))
            }
            op::SPLICE | op::TEE => self.issue_splice(req, inline).await,
            op::RENAMEAT => done(self.sys_renameat2(
                sqe.fd().into(),
                addr.into(),
                (len as i32).into(),
                addr2.into(),
                opf as usize,
            )),
            op::UNLINKAT => done(self.sys_unlinkat(sqe.fd().into(), addr.into(), opf as usize)),
            op::MKDIRAT => done(self.sys_mkdirat(sqe.fd().into(), addr.into(), len)),
            op::SYMLINKAT => done(self.sys_symlinkat(addr.into(), sqe.fd().into(), addr2.into())),
            op::LINKAT => done(self.sys_linkat(
                sqe.fd().into(),
                addr.into(),
                (len as i32).into(),
                addr2.into(),
                opf as usize,
            )),
            op::FGETXATTR => done(self.sys_xattr(
                XattrOp::Get,
                XattrTarget::Fd(fdn()),
                addr.into(),
                addr2,
                len,
            )),
            op::FSETXATTR => done(self.sys_xattr(
                XattrOp::Set {
                    size: len,
                    flags: opf as usize,
                },
                XattrTarget::Fd(fdn()),
                addr.into(),
                addr2,
                len,
            )),
            op::GETXATTR => done(self.sys_xattr(
                XattrOp::Get,
                XattrTarget::Path((sqe.addr3() as usize).into(), true),
                addr.into(),
                addr2,
                len,
            )),
            op::SETXATTR => done(self.sys_xattr(
                XattrOp::Set {
                    size: len,
                    flags: opf as usize,
                },
                XattrTarget::Path((sqe.addr3() as usize).into(), true),
                addr.into(),
                addr2,
                len,
            )),
            op::FILES_UPDATE => Issued::Done(res_of(self.files_update_op(ring, &sqe)), 0),
            op::PROVIDE_BUFFERS => Issued::Done(res_of(provide_buffers(ring, &sqe)), 0),
            op::REMOVE_BUFFERS => Issued::Done(res_of(remove_buffers(ring, &sqe)), 0),
            op::ASYNC_CANCEL => Issued::Done(res_of(self.async_cancel(ring, req)), 0),
            op::POLL_REMOVE => Issued::Done(res_of(poll_remove(ring, &sqe)), 0),
            op::TIMEOUT_REMOVE => Issued::Done(res_of(timeout_remove(ring, &sqe)), 0),
            op::MSG_RING => Issued::Done(res_of(self.msg_ring(ring, req)), 0),
            op::FIXED_FD_INSTALL => {
                // `IORING_FIXED_FD_NO_CLOEXEC` is the one flag.
                // `io_install_fixed_fd_prep`: a plain fd is EBADF.
                if sqe.flags() & IOSQE_FIXED_FILE == 0 {
                    return Issued::Done(neg(LxError::EBADF), 0);
                }
                if opf & !1 != 0 {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                // Not with other credentials (`REQ_F_CREDS`): EPERM.
                if sqe.personality() != 0 {
                    return Issued::Done(neg(LxError::EPERM), 0);
                }
                let f = req.file.clone().unwrap();
                done(
                    self.linux_process()
                        .add_file_cloexec(f, opf & 1 == 0)
                        .map(usize::from),
                )
            }
            op::POLL_ADD => self.issue_poll(ring, req, inline).await,
            op::TIMEOUT => self.issue_timeout(ring, req).await,
            op::WAITID => {
                // `io_waitid_prep`: no `waitid_flags` (nor the fields it
                // does not use).
                if opf != 0 || addr != 0 || sqe.buf_index() != 0 || sqe.addr3() != 0 {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                let r = self
                    .sys_waitid(
                        sqe.len() as i32,
                        sqe.fd() as usize,
                        addr2.into(),
                        sqe.file_index(),
                        0.into(),
                    )
                    .await;
                done(r.map(|_| 0))
            }
            op::FUTEX_WAIT | op::FUTEX_WAKE => {
                // `futex2` words: `fd` holds FUTEX2_* (size in the low two
                // bits, FUTEX2_PRIVATE = 128), `addr2` the value, `addr3`
                // the mask.
                let f2 = sqe.fd() as u32;
                if f2 & 3 != 2 || opf != 0 {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                let private = if f2 & 128 != 0 { 128 } else { 0 };
                let mask = sqe.addr3() as u32;
                let r = if sqe.opcode() == op::FUTEX_WAIT {
                    // FUTEX_WAIT_BITSET: answers 0 on a wake.
                    self.sys_futex(addr, 9 | private, addr2 as u32, 0, 0, mask)
                        .await
                } else {
                    // FUTEX_WAKE_BITSET.
                    self.sys_futex(addr, 10 | private, addr2 as u32, 0, 0, mask)
                        .await
                };
                done(r)
            }
            _ => Issued::Done(neg(LxError::EINVAL), 0),
        }
    }

    /// `IORING_OP_READ`: `read` at the file position for offset -1, `pread`
    /// otherwise; `rw_flags` go through `preadv2`.
    async fn rw_read(
        &self,
        fd: FileDesc,
        addr: usize,
        len: usize,
        off: u64,
        flags: usize,
    ) -> SysResult {
        if flags != 0 {
            let iov = [addr as u64, len as u64];
            return self.rw_iov_kernel(fd, iov, off, flags, false).await;
        }
        self.plain_read(fd, addr, len, off).await
    }

    /// A read at `off`, or at the file position for `-1`. A file with no
    /// position (pipe, socket, eventfd...) ignores the offset
    /// (`FMODE_STREAM`: io_uring passes it no `ppos`).
    async fn plain_read(&self, fd: FileDesc, addr: usize, len: usize, off: u64) -> SysResult {
        if off as i64 != -1 {
            match self.sys_pread(fd, addr.into(), len, off).await {
                Err(LxError::ESPIPE) => {}
                r => return r,
            }
        }
        self.sys_read(fd, addr.into(), len).await
    }

    async fn rw_write(
        &self,
        fd: FileDesc,
        addr: usize,
        len: usize,
        off: u64,
        flags: usize,
    ) -> SysResult {
        if flags != 0 {
            let iov = [addr as u64, len as u64];
            return self.rw_iov_kernel(fd, iov, off, flags, true).await;
        }
        self.plain_write(fd, addr, len, off).await
    }

    /// [`plain_read`](Self::plain_read)'s write.
    async fn plain_write(&self, fd: FileDesc, addr: usize, len: usize, off: u64) -> SysResult {
        if off as i64 != -1 {
            match self.sys_pwrite(fd, addr.into(), len, off).await {
                Err(LxError::ESPIPE) => {}
                r => return r,
            }
        }
        self.sys_write(fd, addr.into(), len).await
    }

    /// One buffer with `preadv2`/`pwritev2` flags. `preadv2` reads its
    /// vector from user memory, and there is none here, so the flags are
    /// applied around a plain read or write: `RWF_APPEND` writes at the end,
    /// `RWF_DSYNC`/`RWF_SYNC` sync after it, and the rest change nothing for
    /// one buffer.
    /// A vector the ring copied, a segment at a time: what moved until a
    /// short one, or the error of the first.
    async fn rw_iovs_kernel(
        &self,
        fd: FileDesc,
        iovs: &[[u64; 2]],
        off: u64,
        flags: usize,
        write: bool,
    ) -> SysResult {
        let mut total = 0usize;
        for iov in iovs {
            if iov[1] == 0 {
                continue;
            }
            let at = if off == u64::MAX || off as i64 == -1 {
                u64::MAX
            } else {
                off + total as u64
            };
            match self.rw_iov_kernel(fd, *iov, at, flags, write).await {
                Ok(n) => {
                    total += n;
                    if (n as u64) < iov[1] {
                        break;
                    }
                }
                Err(e) if total == 0 => return Err(e),
                Err(_) => break,
            }
        }
        Ok(total)
    }

    async fn rw_iov_kernel(
        &self,
        fd: FileDesc,
        iov: [u64; 2],
        off: u64,
        flags: usize,
        write: bool,
    ) -> SysResult {
        // RWF_HIPRI 1, RWF_DSYNC 2, RWF_SYNC 4, RWF_NOWAIT 8, RWF_APPEND 16,
        // RWF_NOAPPEND 32, RWF_ATOMIC 64, RWF_DONTCACHE 128.
        if flags & !0xff != 0 {
            return Err(LxError::EOPNOTSUPP);
        }
        let (addr, len) = (iov[0] as usize, iov[1] as usize);
        let r = if write {
            if flags & 16 != 0 {
                self.sys_write(fd, addr.into(), len).await
            } else {
                self.plain_write(fd, addr, len, off).await
            }
        } else {
            self.plain_read(fd, addr, len, off).await
        };
        if write && r.is_ok() && flags & 6 != 0 {
            self.sys_fdatasync(fd).await?;
        }
        r
    }

    /// A read with `IOSQE_BUFFER_SELECT`: into a buffer the kernel was given
    /// (`IORING_OP_PROVIDE_BUFFERS`), named in the completion.
    async fn issue_selected(
        &mut self,
        ring: &Arc<Ring>,
        req: &Req,
        fd: FileDesc,
        inline: bool,
    ) -> Issued {
        let sqe = req.sqe;
        let file = req.file.clone().unwrap();
        // On the worker, wait for the file first: a request that waits
        // holding its buffer would leave the next one without it.
        if !inline && can_wait(&file) && !file.flags().non_block() {
            let r = Ready::new(&file, PollEvents::IN).await;
            let _ = r;
        }
        // The most the transfer may take: the one iovec's length for
        // `READV` and `RECVMSG` (`io_iov_buffer_select_prep`), else `len`.
        let want = match sqe.opcode() {
            op::READV => {
                if sqe.len() != 1 {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                match UserInPtr::<[u64; 2]>::from(sqe.addr() as usize).read() {
                    Ok(v) => v[1] as usize,
                    Err(e) => return Issued::Done(neg(e.into()), 0),
                }
            }
            op::RECVMSG => 0,
            _ => sqe.len() as usize,
        };
        let pick = match pick_buffer(ring, sqe.buf_index(), want) {
            Ok(p) => p,
            Err(e) => return Issued::Done(neg(e), 0),
        };
        let (addr, len) = (pick.addr as usize, pick.len as usize);
        let r = match sqe.opcode() {
            op::READ | op::READV => self.plain_read(fd, addr, len, sqe.off()).await,
            op::RECV => {
                self.sys_recvfrom(
                    fd.into(),
                    addr.into(),
                    len,
                    sqe.op_flags() as usize,
                    0.into(),
                    0.into(),
                )
                .await
            }
            op::RECVMSG => {
                self.recvmsg_picked(fd, sqe.addr() as usize, addr, len, sqe.op_flags() as usize)
                    .await
            }
            _ => Err(LxError::EINVAL),
        };
        match r {
            Ok(n) => Issued::Done(n as i32, commit_buffer(ring, &pick, n)),
            Err(e) => {
                recycle_buffer(ring, pick);
                Issued::Done(neg(e), 0)
            }
        }
    }

    /// Receive into the buffers of a bundle, in order, as one `recvmsg`.
    async fn recv_into_bundle(&mut self, fd: FileDesc, picks: &[Pick], flags: usize) -> SysResult {
        let parts: Vec<(usize, usize)> = picks
            .iter()
            .map(|p| (p.addr as usize, p.len as usize))
            .collect();
        let iovs = kernel_hal::user::IoVecs::parts(&parts);
        let h = linux_object::net::MsgHdr::from_parts(0, 0, 0, 0, 0, 0, 0);
        self.recvmsg_into(fd.into(), None, h, iovs, flags, &mut [0; 3])
            .await
    }

    /// A `RECV` bundle (`IORING_RECVSEND_BUNDLE`): one receive into every
    /// buffer the group has, the first's id in the completion.
    async fn issue_recv_bundle(
        &mut self,
        ring: &Arc<Ring>,
        req: &Req,
        fd: FileDesc,
        inline: bool,
    ) -> Issued {
        let sqe = req.sqe;
        let file = req.file.clone().unwrap();
        let dontwait = sqe.op_flags() as usize & MSG_DONTWAIT != 0;
        loop {
            // On the worker, wait for data first, holding no buffer; an
            // O_NONBLOCK socket waits too, only MSG_DONTWAIT does not.
            if !inline && !dontwait && can_wait(&file) {
                let _ = Ready::new(&file, PollEvents::IN).await;
            }
            let picks = match pick_bundle(ring, sqe.buf_index(), sqe.len() as usize) {
                Ok(p) => p,
                Err(e) => return Issued::Done(neg(e), 0),
            };
            let flags = sqe.op_flags() as usize | MSG_DONTWAIT;
            return match self.recv_into_bundle(fd, &picks, flags).await {
                Ok(n) => {
                    let (f, _) = commit_bundle(ring, &picks, n);
                    Issued::Done(n as i32, f)
                }
                Err(LxError::EAGAIN) if !dontwait => {
                    recycle_bundle(ring, picks);
                    if inline {
                        Issued::WouldBlock
                    } else {
                        continue;
                    }
                }
                Err(e) => {
                    recycle_bundle(ring, picks);
                    Issued::Done(neg(e), 0)
                }
            };
        }
    }

    /// `SEND` with a selected buffer: the buffer's bytes, its id in the
    /// completion. A bundle (`IORING_RECVSEND_BUNDLE`) sends every buffer
    /// the group has, whole (`MSG_WAITALL`), and goes on, flagged
    /// `IORING_CQE_F_MORE`, while more are put in; the completion without
    /// it comes when the group is empty (`io_send_finish`).
    async fn issue_send_selected(
        &mut self,
        ring: &Arc<Ring>,
        req: &Req,
        fd: usize,
        inline: bool,
    ) -> Issued {
        let sqe = req.sqe;
        let bundle = sqe.ioprio() as u32 & IORING_RECVSEND_BUNDLE != 0;
        let rflags = sqe.ioprio() as u32;
        if rflags & !(IORING_RECVSEND_POLL_FIRST | IORING_RECVSEND_BUNDLE) != 0 || sqe.addr() != 0 {
            return Issued::Done(neg(LxError::EINVAL), 0);
        }
        let group = sqe.buf_index();
        let mut flags = sqe.op_flags() as usize;
        if bundle {
            flags |= MSG_WAITALL;
        }
        if inline {
            flags |= MSG_DONTWAIT;
        }
        let (dest, dlen) = (sqe.off() as usize, sqe.addr_len() as usize);
        loop {
            let picks = if bundle {
                pick_bundle(ring, group, sqe.len() as usize)
            } else {
                pick_buffer(ring, group, sqe.len() as usize).map(|p| alloc::vec![p])
            };
            let picks = match picks {
                Ok(p) => p,
                Err(e) => return Issued::Done(neg(e), 0),
            };
            let mut sent = 0usize;
            let mut err = None;
            for p in picks.iter() {
                let mut off = 0usize;
                while off < p.len as usize {
                    let r = self
                        .sys_sendto(
                            fd,
                            (p.addr as usize + off).into(),
                            p.len as usize - off,
                            flags,
                            dest.into(),
                            dlen,
                        )
                        .await;
                    match r {
                        Ok(n) if n > 0 => off += n,
                        Ok(_) => break,
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                    if !bundle {
                        break;
                    }
                }
                sent += off;
                if err.is_some() || off < p.len as usize {
                    break;
                }
            }
            if sent == 0 {
                recycle_bundle(ring, picks);
                return match err {
                    Some(LxError::EAGAIN) if inline => Issued::WouldBlock,
                    Some(e) => Issued::Done(neg(e), 0),
                    None => Issued::Done(0, 0),
                };
            }
            let (f, empty) = commit_bundle(ring, &picks, sent);
            // A bundle goes on while its group has buffers (`io_send_finish`):
            // what went out is posted with `IORING_CQE_F_MORE`, and the rest
            // waits for room in the socket, in the worker when this ran
            // inline.
            let again = matches!(err, None | Some(LxError::EAGAIN));
            if !bundle || empty || !again {
                return Issued::Done(sent as i32, f);
            }
            let more = ring.post_more(Cqe {
                user_data: req.user_data(),
                res: sent as i32,
                flags: f | IORING_CQE_F_MORE,
                big: [0; 2],
            });
            if !more {
                return Issued::Done(sent as i32, f);
            }
            if inline {
                return Issued::WouldBlock;
            }
        }
    }

    /// A `recvmsg` whose bytes go to a picked buffer: the header is the
    /// caller's (name, control, flags), its iovec at most one entry whose
    /// address is not used.
    async fn recvmsg_picked(
        &mut self,
        fd: FileDesc,
        msg: usize,
        addr: usize,
        len: usize,
        flags: usize,
    ) -> SysResult {
        let hdr = self.read_msghdr(msg)?;
        if hdr.msg_iovlen > 1 {
            return Err(LxError::EINVAL);
        }
        let iovs = kernel_hal::user::IoVecs::single(addr, len);
        self.recvmsg_into(fd.into(), Some(msg), hdr, iovs, flags, &mut [0; 3])
            .await
    }

    /// One shot of a multishot `RECVMSG` into the picked buffer at `buf`:
    /// `struct io_uring_recvmsg_out { u32 namelen, controllen, payloadlen,
    /// flags; }`, then `namelen` bytes of room for the name, `controllen` of
    /// room for the control messages, then the payload
    /// (`io_recvmsg_multishot`). The byte count of all of it and whether no
    /// payload came (which ends the multishot), or the error.
    async fn recvmsg_out(
        &mut self,
        fd: FileDesc,
        user: &linux_object::net::MsgHdr,
        buf: usize,
        len: usize,
        flags: usize,
    ) -> LxResult<(usize, bool)> {
        let (nl, cl) = (user.msg_namelen as usize, user.msg_controllen);
        let hdr = 16 + nl + cl;
        if len < hdr {
            return Err(LxError::EFAULT);
        }
        let name = if nl > 0 { buf + 16 } else { 0 };
        let ctl = if cl > 0 { buf + 16 + nl } else { 0 };
        let h = linux_object::net::MsgHdr::from_parts(name, nl as u32, 0, 0, ctl, cl, 0);
        let iovs = kernel_hal::user::IoVecs::single(buf + hdr, len - hdr);
        let mut rec = [0usize; 3];
        // `payloadlen` is a datagram's whole length, past what fits: the
        // receive is asked with `MSG_TRUNC`, as `io_recvmsg_multishot` does.
        // A stream's would throw its bytes away.
        let dgram = self
            .linux_process()
            .get_file_like(fd)
            .ok()
            .and_then(|f| f.as_socket().ok().map(|s| s.socket_type()))
            .is_some_and(|t| !matches!(t, Some(linux_object::net::SocketType::SOCK_STREAM)));
        let flags = if dgram { flags | 0x20 } else { flags };
        let n = self
            .recvmsg_into(fd.into(), None, h, iovs, flags, &mut rec)
            .await?;
        let out: [u32; 4] = [
            if nl > 0 { rec[0] as u32 } else { 0 },
            rec[1] as u32,
            n as u32,
            rec[2] as u32,
        ];
        // Bytes: what is left of an incrementally used buffer need not be
        // aligned.
        let mut bytes = [0u8; 16];
        for (i, w) in out.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_ne_bytes());
        }
        UserOutPtr::<u8>::from(buf).write_array(&bytes)?;
        Ok((hdr + n.min(len - hdr), n == 0))
    }

    /// `IORING_RECV_MULTISHOT` and `IORING_OP_READ_MULTISHOT`: a picked buffer
    /// for each arrival, posted with `IORING_CQE_F_MORE`, until the peer is
    /// done (a last `0`), the buffers run out (`-ENOBUFS`) or an error.
    async fn issue_multishot(&mut self, ring: &Arc<Ring>, req: &Req, fd: FileDesc) -> Issued {
        let sqe = req.sqe;
        let file = req.file.clone().unwrap();
        let inf = req.inflight.clone().unwrap();
        let recv = sqe.opcode() == op::RECV;
        let msg = if sqe.opcode() == op::RECVMSG {
            // The caller's `msghdr` is read once (`io_recvmsg_prep_setup`):
            // its name and control lengths size each shot's header. Its iov
            // has no part in a selected buffer.
            match self.read_msghdr(sqe.addr() as usize) {
                Ok(h) if h.msg_iovlen <= 1 => Some(h),
                Ok(_) => return Issued::Done(neg(LxError::EINVAL), 0),
                Err(e) => return Issued::Done(neg(e), 0),
            }
        } else {
            None
        };
        let want = if msg.is_some() { 0 } else { sqe.len() as usize };
        loop {
            {
                let seen = inf.notify.gen();
                let wait = Ready::new(&file, PollEvents::IN);
                futures::pin_mut!(wait);
                if let Either::Right(_) = select(wait, inf.notify.changed(seen)).await {
                    if let Some(r) = inf.is_cancelled() {
                        return Issued::Done(r, 0);
                    }
                    continue;
                }
            }
            if recv && sqe.ioprio() as u32 & IORING_RECVSEND_BUNDLE != 0 {
                let picks = match pick_bundle(ring, sqe.buf_index(), want) {
                    Ok(p) => p,
                    Err(e) => return Issued::Done(neg(e), 0),
                };
                let flags = sqe.op_flags() as usize | MSG_DONTWAIT;
                match self.recv_into_bundle(fd, &picks, flags).await {
                    Ok(0) => {
                        recycle_bundle(ring, picks);
                        return Issued::Done(0, 0);
                    }
                    Ok(n) => {
                        let (f, empty) = commit_bundle(ring, &picks, n);
                        // A bundle with no buffers left to go on with is
                        // the request's last (`REQ_F_BL_EMPTY`).
                        if empty {
                            return Issued::Done(n as i32, f);
                        }
                        let more = ring.post_more(Cqe {
                            user_data: req.user_data(),
                            res: n as i32,
                            flags: f | IORING_CQE_F_MORE,
                            big: [0; 2],
                        });
                        if !more {
                            return Issued::Done(n as i32, f);
                        }
                    }
                    Err(LxError::EAGAIN) => recycle_bundle(ring, picks),
                    Err(e) => {
                        recycle_bundle(ring, picks);
                        return Issued::Done(neg(e), 0);
                    }
                }
                continue;
            }
            let min = msg
                .as_ref()
                .map_or(0, |h| 16 + h.msg_namelen as usize + h.msg_controllen);
            let pick = match pick_buffer_min(ring, sqe.buf_index(), want, min) {
                Ok(p) => p,
                Err(e) => return Issued::Done(neg(e), 0),
            };
            let (addr, len) = (pick.addr as usize, pick.len as usize);
            let mut last = false;
            let r = if let Some(h) = msg.as_ref() {
                let flags = sqe.op_flags() as usize | MSG_DONTWAIT;
                self.recvmsg_out(fd, h, addr, len, flags)
                    .await
                    .map(|(n, end)| {
                        last = end;
                        n
                    })
            } else if recv {
                let flags = sqe.op_flags() as usize | MSG_DONTWAIT;
                self.sys_recvfrom(fd.into(), addr.into(), len, flags, 0.into(), 0.into())
                    .await
            } else if ready_now(&file, PollEvents::IN).is_empty() {
                Err(LxError::EAGAIN)
            } else {
                self.plain_read(fd, addr, len, u64::MAX).await
            };
            match r {
                Ok(0) => {
                    recycle_buffer(ring, pick);
                    return Issued::Done(0, 0);
                }
                Ok(n) => {
                    let f = commit_buffer(ring, &pick, n);
                    // The last shot, or one the CQ has no room for, is the
                    // request's own completion (`io_recv_finish`).
                    if last {
                        return Issued::Done(n as i32, f);
                    }
                    let more = ring.post_more(Cqe {
                        user_data: req.user_data(),
                        res: n as i32,
                        flags: f | IORING_CQE_F_MORE,
                        big: [0; 2],
                    });
                    if !more {
                        return Issued::Done(n as i32, f);
                    }
                }
                Err(LxError::EAGAIN) => recycle_buffer(ring, pick),
                Err(e) => {
                    recycle_buffer(ring, pick);
                    return Issued::Done(neg(e), 0);
                }
            }
        }
    }

    async fn issue_splice(&mut self, req: &Req, _inline: bool) -> Issued {
        let sqe = req.sqe;
        let fin = req.file_in.clone().unwrap();
        let fout = req.file.clone().unwrap();
        let flags = (sqe.op_flags() & !SPLICE_F_FD_IN_FIXED) as usize;
        let len = sqe.len() as usize;
        if sqe.opcode() == op::TEE {
            if sqe.addr() != 0 || sqe.off() != 0 {
                return Issued::Done(neg(LxError::EINVAL), 0);
            }
            let p = self.linux_process() as *const LinuxProcess as usize;
            let gin = AliasGuard::new(p, fin);
            let gout = AliasGuard::new(p, fout);
            let r = self.sys_tee(gin.fd(), gout.fd(), len, flags).await;
            return Issued::Done(res_of(r), 0);
        }
        let off_of = |v: u64| if v as i64 == -1 { None } else { Some(v as i64) };
        let r = splice::splice_files(
            &fin,
            off_of(sqe.addr()),
            &fout,
            off_of(sqe.off()),
            len,
            flags,
        )
        .await;
        Issued::Done(res_of(r), 0)
    }

    /// `IORING_OP_POLL_ADD`: one readiness, or (`IORING_POLL_ADD_MULTI`) one
    /// completion for each, flagged `IORING_CQE_F_MORE`, until cancelled.
    async fn issue_poll(&mut self, ring: &Arc<Ring>, req: &Req, inline: bool) -> Issued {
        let sqe = req.sqe;
        let flags = sqe.len();
        if flags & !(IORING_POLL_ADD_MULTI | IORING_POLL_ADD_LEVEL) != 0
            || sqe.addr() != 0
            || sqe.buf_index() != 0
            || sqe.off() != 0
        {
            return Issued::Done(neg(LxError::EINVAL), 0);
        }
        let file = req.file.clone().unwrap();
        let mut events = poll_events(sqe.op_flags());
        if inline {
            let r = ready_now(&file, events);
            return if r.is_empty() {
                Issued::WouldBlock
            } else {
                Issued::Done(r.bits() as i32, 0)
            };
        }
        let inf = req.inflight.clone().unwrap();
        let multi = flags & IORING_POLL_ADD_MULTI != 0;
        let pre = req.watch.lock().take();
        let _watch = pre.or_else(|| watch_ring(ring, req));
        let arm = req.arm.lock().take();
        if multi {
            if let Some(a) = arm {
                return poll_multishot_armed(ring, req, &file, events, &inf, a).await;
            }
            return poll_multishot(ring, req, &file, events, &inf).await;
        }
        loop {
            let seen = inf.notify.gen();
            if arm.is_some() {
                if let Some(r) = inf.is_cancelled() {
                    // The file's event posted it, or a cancel came.
                    ring.flush_quiet();
                    return Issued::Done(r, 0);
                }
            }
            if let Some(u) = inf.update.lock().take() {
                if u[2] & 1 != 0 {
                    events = poll_events(u[0] as u32);
                    if let Some(a) = arm.as_ref() {
                        a.events.store(events.bits() as u32, Ordering::Release);
                    }
                }
            }
            let r = {
                let wait = Ready::new(&file, events);
                futures::pin_mut!(wait);
                match select(wait, inf.notify.changed(seen)).await {
                    Either::Left((r, _)) => r,
                    Either::Right(_) => continue,
                }
            };
            if (_watch.is_some() || arm.is_some()) && !inf.cancel(POSTED) {
                // The watcher posted it first, or a cancel came.
                ring.flush_quiet();
                return Issued::Done(inf.is_cancelled().unwrap_or(POSTED), 0);
            }
            return Issued::Done(r.bits() as i32, 0);
        }
    }

    /// `IORING_OP_TIMEOUT`: `-ETIME` at its time, `0` once `off` other
    /// completions came first.
    async fn issue_timeout(&mut self, ring: &Arc<Ring>, req: &Req) -> Issued {
        let sqe = req.sqe;
        let mut flags = sqe.op_flags();
        if sqe.buf_index() != 0 || sqe.len() != 1 || sqe.splice_fd_in() != 0 || sqe.ioprio() != 0 {
            return Issued::Done(neg(LxError::EINVAL), 0);
        }
        if flags
            & !(IORING_TIMEOUT_ABS
                | IORING_TIMEOUT_CLOCK_MASK
                | IORING_TIMEOUT_ETIME_SUCCESS
                | IORING_TIMEOUT_MULTISHOT
                | IORING_TIMEOUT_IMMEDIATE_ARG)
            != 0
            || (flags & IORING_TIMEOUT_CLOCK_MASK).count_ones() > 1
        {
            return Issued::Done(neg(LxError::EINVAL), 0);
        }
        let multi = flags & IORING_TIMEOUT_MULTISHOT != 0;
        if multi && flags & IORING_TIMEOUT_ABS != 0 {
            return Issued::Done(neg(LxError::EINVAL), 0);
        }
        let mut ts = match timeout_arg(&sqe) {
            Ok(t) => t,
            Err(e) => return Issued::Done(neg(e), 0),
        };
        let count = sqe.off();
        let target = req.cq_base + count;
        let mut repeats = if multi { count } else { 0 };
        let inf = req.inflight.clone().unwrap();
        let mut deadline = deadline_of(ts, flags);
        loop {
            let seen_inf = inf.notify.gen();
            if let Some(u) = inf.update.lock().take() {
                ts = Duration::new(u[0], u[1] as u32);
                flags = (flags & !(IORING_TIMEOUT_ABS | IORING_TIMEOUT_CLOCK_MASK)) | u[2] as u32;
                deadline = deadline_of(ts, flags);
            }
            if !multi && count == 0 {
                let ns = deadline.as_nanos().min(u64::MAX as u128) as u64;
                inf.deadline.store(ns.max(1), Ordering::Release);
            }
            let seen_cq = ring.posted.gen();
            if count > 0 && !multi && ring.completions.load(Ordering::Acquire) >= target {
                return Issued::Done(0, 0);
            }
            if kernel_hal::timer::timer_now() >= deadline {
                if !multi {
                    return Issued::Done(neg(LxError::ETIME), 0);
                }
                if repeats == 1 {
                    return Issued::Done(neg(LxError::ETIME), 0);
                }
                repeats = repeats.saturating_sub(1);
                ring.post(
                    Cqe {
                        user_data: req.user_data(),
                        res: neg(LxError::ETIME),
                        flags: IORING_CQE_F_MORE,
                        big: [0; 2],
                    },
                    true,
                    true,
                );
                deadline += ts;
                continue;
            }
            let sleep = kernel_hal::thread::sleep_until(deadline);
            futures::pin_mut!(sleep);
            let watch = select(ring.posted.changed(seen_cq), inf.notify.changed(seen_inf));
            let _ = select(sleep, watch).await;
        }
    }

    /// A descriptor an operation made goes into the registered table instead
    /// when the request names a slot (`file_index`).
    fn direct_install(&self, ring: &Arc<Ring>, slot: u32, r: SysResult) -> Issued {
        let fd = match r {
            Ok(fd) => fd,
            Err(e) => return Issued::Done(neg(e), 0),
        };
        if slot == 0 {
            return Issued::Done(fd as i32, 0);
        }
        let proc = self.linux_process();
        let file = match proc.get_file_like(fd.into()) {
            Ok(f) => f,
            Err(e) => return Issued::Done(neg(e), 0),
        };
        let _ = proc.close_file(fd.into());
        match install_fixed(ring, slot, file) {
            Ok(n) => Issued::Done(n as i32, 0),
            Err(e) => Issued::Done(neg(e), 0),
        }
    }

    /// `IORING_OP_PIPE`: a pipe's two ends as descriptors, or with a slot
    /// as registered files, the write end in the slot after the read end's
    /// (`io_pipe_fixed`).
    fn pipe_op(&self, ring: &Arc<Ring>, fds: usize, flags: usize, slot: u32) -> SysResult {
        // O_CLOEXEC, O_NONBLOCK, O_DIRECT (and O_NOTIFICATION_PIPE, which
        // `pipe2` refuses here as it has no watch queues).
        self.sys_pipe2(fds.into(), flags)?;
        if slot == 0 {
            return Ok(0);
        }
        let mut out = UserOutPtr::<[i32; 2]>::from(fds);
        let got = UserInPtr::<[i32; 2]>::from(fds).read()?;
        let proc = self.linux_process();
        let mut files = [None, None];
        for (i, fd) in got.iter().enumerate() {
            files[i] = Some(proc.get_file_like((*fd).into())?);
            let _ = proc.close_file((*fd).into());
        }
        let r0 = install_fixed(ring, slot, files[0].take().unwrap())?;
        let second = if slot == IORING_FILE_INDEX_ALLOC {
            slot
        } else {
            slot + 1
        };
        let r1 = install_fixed(ring, second, files[1].take().unwrap())?;
        // `io_pipe_fixed` reports the indices, named or allocated.
        let (r0, r1) = if slot == IORING_FILE_INDEX_ALLOC {
            (r0, r1)
        } else {
            (slot - 1, slot)
        };
        out.write([r0 as i32, r1 as i32])?;
        Ok(0)
    }

    /// `IORING_OP_FILES_UPDATE`.
    fn files_update_op(&self, ring: &Arc<Ring>, sqe: &Sqe) -> SysResult {
        if sqe.flags() & IOSQE_FIXED_FILE != 0 || sqe.splice_fd_in() != 0 || sqe.op_flags() != 0 {
            return Err(LxError::EINVAL);
        }
        let n = sqe.len() as usize;
        if n == 0 {
            return Err(LxError::EINVAL);
        }
        let alloc = sqe.off() as u32 == IORING_FILE_INDEX_ALLOC;
        if !alloc {
            update_bounds(ring.files.lock().len(), sqe.off() as u32, n as u32)?;
        } else if n > MAX_FIXED_FILES as usize {
            return Err(LxError::EINVAL);
        }
        let fds = UserInPtr::<i32>::from(sqe.addr() as usize).read_array(n)?;
        if alloc {
            // Each descriptor into a free slot, whose index is written back.
            let out = UserOutPtr::<i32>::from(sqe.addr() as usize);
            let mut done = 0;
            for fd in fds {
                let file = self.registrable(fd)?;
                let slot = install_fixed(ring, IORING_FILE_INDEX_ALLOC, file)?;
                out.add(done).write(slot as i32)?;
                done += 1;
            }
            return Ok(done);
        }
        self.update_files(ring, sqe.off() as u32, &fds, None)
    }

    /// Replace the registered files from `offset` with `fds` (-1 empties a
    /// slot, `IORING_REGISTER_FILES_SKIP` leaves it).
    fn update_files(
        &self,
        ring: &Arc<Ring>,
        offset: u32,
        fds: &[i32],
        tags: Option<&[u64]>,
    ) -> SysResult {
        let len = ring.files.lock().len();
        if len == 0 {
            return Err(LxError::ENXIO);
        }
        if offset as usize + fds.len() > len {
            return Err(LxError::EINVAL);
        }
        let mut done = 0;
        for (i, &fd) in fds.iter().enumerate() {
            let slot = offset as usize + i;
            let tag = tags.map_or(0, |t| t[i]);
            if tag != 0 && fd == IORING_REGISTER_FILES_SKIP {
                return if done > 0 {
                    Ok(done)
                } else {
                    Err(LxError::EINVAL)
                };
            }
            let file = match fd {
                IORING_REGISTER_FILES_SKIP => {
                    done += 1;
                    continue;
                }
                -1 => None,
                fd => match self.registrable(fd) {
                    Ok(f) => Some(f),
                    Err(e) => return if done > 0 { Ok(done) } else { Err(e) },
                },
            };
            let had = ring.files.lock()[slot].is_some();
            if had {
                ring.release_tag(&ring.file_tags, slot);
            }
            let some = file.is_some();
            ring.files.lock()[slot] = file;
            if some {
                ring.set_tag(&ring.file_tags, slot, tag);
            }
            done += 1;
        }
        Ok(done)
    }

    /// The file `fd` names, if a ring may hold it: never an io_uring.
    fn registrable(&self, fd: i32) -> LxResult<Arc<dyn FileLike>> {
        if fd < 0 {
            return Err(LxError::EBADF);
        }
        let f = self.linux_process().get_file_like(fd.into())?;
        if f.downcast_ref::<IoUring>().is_some() {
            return Err(LxError::EBADF);
        }
        Ok(f)
    }

    /// `IORING_OP_ASYNC_CANCEL`.
    fn async_cancel(&self, ring: &Arc<Ring>, req: &Req) -> SysResult {
        let sqe = req.sqe;
        let flags = sqe.op_flags();
        if flags
            & !(IORING_ASYNC_CANCEL_ALL
                | IORING_ASYNC_CANCEL_FD
                | IORING_ASYNC_CANCEL_ANY
                | IORING_ASYNC_CANCEL_FD_FIXED
                | IORING_ASYNC_CANCEL_USERDATA
                | IORING_ASYNC_CANCEL_OP)
            != 0
        {
            return Err(LxError::EINVAL);
        }
        let key = Cancel {
            flags,
            user_data: sqe.addr(),
            fd: sqe.fd(),
            opcode: sqe.len() as u8,
        };
        let n = cancel_matching(ring, &key, req.seq);
        if n == 0 {
            return Err(LxError::ENOENT);
        }
        if key.all() {
            Ok(n)
        } else {
            Ok(0)
        }
    }

    /// `IORING_OP_MSG_RING`: a completion, or a registered file, for another
    /// ring.
    /// `IORING_REGISTER_SEND_MSG_RING`: one `IORING_MSG_DATA` message sent
    /// with no ring of the sender's (`io_uring_sync_msg_ring`).
    fn sync_msg_ring(&self, arg: usize, nr: u32) -> SysResult {
        if nr != 1 {
            return Err(LxError::EINVAL);
        }
        let raw = UserInPtr::<u8>::from(arg).read_array(64)?;
        let mut b = [0u8; 128];
        b[..64].copy_from_slice(&raw);
        let sqe = Sqe(b);
        if sqe.flags() != 0 || sqe.opcode() != op::MSG_RING {
            return Err(LxError::EINVAL);
        }
        let flags = sqe.op_flags();
        if flags & !(IORING_MSG_RING_CQE_SKIP | IORING_MSG_RING_FLAGS_PASS) != 0
            || sqe.addr() != IORING_MSG_DATA
            || (sqe.splice_fd_in() != 0 && flags & IORING_MSG_RING_FLAGS_PASS == 0)
        {
            return Err(LxError::EINVAL);
        }
        let file = self.linux_process().get_file_like(sqe.fd().into())?;
        let target = file
            .downcast_arc::<IoUring>()
            .map_err(|_| LxError::EBADFD)?;
        let t = &target.ring;
        if t.closed.load(Ordering::Acquire) || !t.enabled.load(Ordering::Acquire) {
            return Err(LxError::EBADFD);
        }
        let cflags = if flags & IORING_MSG_RING_FLAGS_PASS != 0 {
            sqe.file_index()
        } else {
            0
        };
        t.post(
            Cqe {
                user_data: sqe.off(),
                res: sqe.len() as i32,
                flags: cflags,
                big: [0; 2],
            },
            false,
            true,
        );
        Ok(0)
    }

    fn msg_ring(&self, ring: &Arc<Ring>, req: &Req) -> SysResult {
        let sqe = req.sqe;
        let target = req
            .file
            .as_ref()
            .and_then(|f| f.clone().downcast_arc::<IoUring>().ok())
            .ok_or(LxError::EBADFD)?;
        let flags = sqe.op_flags();
        if flags & !(IORING_MSG_RING_CQE_SKIP | IORING_MSG_RING_FLAGS_PASS) != 0 {
            return Err(LxError::EINVAL);
        }
        let t = &target.ring;
        if t.closed.load(Ordering::Acquire) {
            return Err(LxError::EBADFD);
        }
        match sqe.addr() {
            IORING_MSG_DATA => {
                if sqe.splice_fd_in() != 0 && flags & IORING_MSG_RING_FLAGS_PASS == 0 {
                    return Err(LxError::EINVAL);
                }
                if !t.enabled.load(Ordering::Acquire) {
                    return Err(LxError::EBADFD);
                }
                let cflags = if flags & IORING_MSG_RING_FLAGS_PASS != 0 {
                    sqe.file_index()
                } else {
                    0
                };
                t.post(
                    Cqe {
                        user_data: sqe.off(),
                        res: sqe.len() as i32,
                        flags: cflags,
                        big: [0; 2],
                    },
                    false,
                    true,
                );
                Ok(0)
            }
            IORING_MSG_SEND_FD => {
                if Arc::ptr_eq(t, ring) {
                    return Err(LxError::EINVAL);
                }
                let src = sqe.addr3() as usize;
                let file = ring
                    .files
                    .lock()
                    .get(src)
                    .and_then(|f| f.clone())
                    .ok_or(LxError::EBADF)?;
                let slot = install_fixed(t, sqe.file_index(), file)?;
                if flags & IORING_MSG_RING_CQE_SKIP == 0 {
                    t.post(
                        Cqe {
                            user_data: sqe.off(),
                            res: slot as i32,
                            flags: 0,
                            big: [0; 2],
                        },
                        false,
                        true,
                    );
                }
                Ok(0)
            }
            _ => Err(LxError::EINVAL),
        }
    }

    /// Hand `work` to this process's worker on `ring`, starting its thread
    /// if it has none.
    fn hand_to_worker(&self, ring: &Arc<Ring>, work: Work) {
        let pid = self.zircon_process().id();
        let w = ring.worker(pid);
        let start = {
            let mut q = w.queue.lock();
            q.push_back(Box::new(work));
            !w.alive.swap(true, Ordering::AcqRel)
        };
        w.notify.notify();
        if start {
            if let Err(e) = self.start_worker(ring, &w, false) {
                // No thread: nothing can wait, so what was handed over fails.
                w.alive.store(false, Ordering::Release);
                let jobs: Vec<Job> = w.queue.lock().drain(..).collect();
                for j in jobs {
                    if let Ok(work) = j.downcast::<Work>() {
                        if let Work::Chain(c) = *work {
                            fail_chain(ring, c, neg(e));
                        }
                    }
                }
            }
        }
    }

    /// Start a worker thread on `ring` (`create_io_worker`), or its SQPOLL
    /// thread with `sqpoll`.
    fn start_worker(&self, ring: &Arc<Ring>, w: &Arc<Worker>, sqpoll: bool) -> LxResult<()> {
        let mut reserved = self.linux_process().reserve_task(NewTask::Thread)?;
        let inherited = self.thread.lock_linux().new_thread();
        let t = Thread::create_linux_reserved(self.zircon_process(), inherited, &mut reserved)?;
        drop(reserved);
        t.inherit_sched(self.thread);
        self.linux_process()
            .thread_inherits_creds(self.thread.id(), t.id());
        // A worker never takes a signal meant for the process.
        t.lock_linux()
            .set_signal_mask(linux_object::signal::Sigset::new(u64::MAX));
        let name = if sqpoll {
            alloc::format!("iou-sqp-{}", self.thread.id())
        } else {
            alloc::format!("iou-wrk-{}", self.thread.id())
        };
        t.set_name(&name);
        // What `/proc/<tid>/comm` shows (Linux names its io threads so).
        t.lock_linux().comm = name.clone();
        let aff = if sqpoll {
            ring.sq_aff.load(Ordering::Acquire)
        } else {
            ring.iowq_aff.load(Ordering::Acquire)
        };
        if aff != 0 {
            let _ = t.set_affinity(aff);
        }
        w.tid.store(t.id(), Ordering::Release);
        IO_THREADS.lock().insert(t.id());
        STARTS.lock().insert(
            t.id(),
            Start {
                ring: ring.clone(),
                worker: w.clone(),
                sqpoll,
                thread_fn: self.thread_fn,
                syscall_entry: self.syscall_entry,
            },
        );
        if let Err(e) = t.start(worker_main) {
            STARTS.lock().remove(&t.id());
            IO_THREADS.lock().remove(&t.id());
            t.terminate_abandoned();
            return Err(e.into());
        }
        WORKER_COUNT.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Move the ring's live workers (not its SQPOLL thread) to `mask`.
    fn apply_iowq_aff(&self, ring: &Arc<Ring>, mask: u64) {
        let tids: Vec<u64> = ring
            .workers
            .lock()
            .values()
            .map(|w| w.tid.load(Ordering::Acquire))
            .collect();
        for t in self.zircon_process().threads() {
            if tids.contains(&t.id()) {
                let _ = t.set_affinity(mask);
            }
        }
    }

    fn start_sqpoll(&self, ring: &Arc<Ring>) {
        let w = Arc::new(Worker::default());
        w.alive.store(true, Ordering::Release);
        *ring.sqpoll.lock() = Some(self.zircon_process().id());
        if self.start_worker(ring, &w, true).is_err() {
            *ring.sqpoll.lock() = None;
        }
    }

    /// `io_uring_register(fd, opcode, arg, nr_args)`.
    pub async fn sys_io_uring_register(
        &mut self,
        fd: usize,
        opcode: u32,
        arg: usize,
        nr: u32,
    ) -> SysResult {
        let registered = opcode & IORING_REGISTER_USE_REGISTERED_RING != 0;
        let opcode = opcode & !IORING_REGISTER_USE_REGISTERED_RING;
        if fd as i32 == -1 && !registered {
            // No ring: `io_uring_register_blind`.
            return match opcode {
                IORING_REGISTER_SEND_MSG_RING => self.sync_msg_ring(arg, nr),
                IORING_REGISTER_QUERY => query(arg, nr),
                _ => Err(LxError::EINVAL),
            };
        }
        let file = ring_of(self.linux_process(), fd, registered).map_err(|e| {
            if registered && e == LxError::EINVAL {
                LxError::EINVAL
            } else if e == LxError::EINVAL {
                LxError::EBADF
            } else {
                e
            }
        })?;
        let ring = file.ring.clone();
        if let Some(r) = ring.restrictions.lock().as_ref() {
            if ring.enabled.load(Ordering::Acquire)
                && (opcode as usize >= 256 || !r.register_op[opcode as usize])
            {
                return Err(LxError::EACCES);
            }
        }
        match opcode {
            0 => self.register_buffers(&ring, arg, nr, None),
            1 => {
                if arg != 0 || nr != 0 {
                    return Err(LxError::EINVAL);
                }
                let mut b = ring.buffers.lock();
                if b.is_empty() {
                    return Err(LxError::ENXIO);
                }
                b.clear();
                drop(b);
                ring.release_all_tags(&ring.buf_tags);
                Ok(0)
            }
            2 => {
                self.files_limits(&ring, nr)?;
                let fds = UserInPtr::<i32>::from(arg).read_array(nr as usize)?;
                self.register_files(&ring, Some(&fds), nr, None)
            }
            3 => {
                if arg != 0 || nr != 0 {
                    return Err(LxError::EINVAL);
                }
                let mut f = ring.files.lock();
                if f.is_empty() {
                    return Err(LxError::ENXIO);
                }
                f.clear();
                drop(f);
                *ring.file_alloc.lock() = (0, 0);
                ring.release_all_tags(&ring.file_tags);
                Ok(0)
            }
            4 | 7 => {
                if nr != 1 {
                    return Err(LxError::EINVAL);
                }
                let efd = UserInPtr::<i32>::from(arg).read()?;
                let mut slot = ring.eventfd.lock();
                if slot.is_some() {
                    return Err(LxError::EBUSY);
                }
                let f = self.linux_process().get_file_like(efd.into())?;
                let e = f.downcast_arc::<EventFd>().map_err(|_| LxError::EINVAL)?;
                *slot = Some((e, opcode == 7));
                Ok(0)
            }
            5 => {
                if arg != 0 || nr != 0 {
                    return Err(LxError::EINVAL);
                }
                match ring.eventfd.lock().take() {
                    Some(_) => Ok(0),
                    None => Err(LxError::ENXIO),
                }
            }
            6 => {
                // `struct io_uring_files_update { u32 offset; u32 resv; u64 fds; }`.
                let w = UserInPtr::<[u64; 2]>::from(arg).read()?;
                if w[0] >> 32 != 0 {
                    return Err(LxError::EINVAL);
                }
                if nr == 0 {
                    return Err(LxError::EINVAL);
                }
                update_bounds(ring.files.lock().len(), w[0] as u32, nr)?;
                let fds = UserInPtr::<i32>::from(w[1] as usize).read_array(nr as usize)?;
                self.update_files(&ring, w[0] as u32, &fds, None)
            }
            8 => probe(arg, nr),
            9 => {
                if arg != 0 || nr != 0 {
                    return Err(LxError::EINVAL);
                }
                let mut p = ring.personalities.lock();
                let id = (1..=u16::MAX)
                    .find(|i| !p.contains_key(i))
                    .ok_or(LxError::EBUSY)?;
                p.insert(id, self.linux_process().save_creds());
                Ok(id as usize)
            }
            10 => {
                if arg != 0 {
                    return Err(LxError::EINVAL);
                }
                match ring.personalities.lock().remove(&(nr as u16)) {
                    Some(_) => Ok(0),
                    None => Err(LxError::EINVAL),
                }
            }
            11 => register_restrictions(&ring, arg, nr),
            12 => {
                if arg != 0 || nr != 0 {
                    return Err(LxError::EINVAL);
                }
                if ring.enabled.load(Ordering::Acquire) {
                    return Err(LxError::EBADFD);
                }
                ring.enabled.store(true, Ordering::Release);
                claim_submitter(&ring, self.thread.id());
                if ring.flags & IORING_SETUP_SQPOLL != 0 && ring.sqpoll.lock().is_none() {
                    self.start_sqpoll(&ring);
                }
                Ok(0)
            }
            13 | 15 => {
                // `struct io_uring_rsrc_register { u32 nr; u32 flags; u64
                // resv2; u64 data; u64 tags; }`.
                if nr as usize != 32 {
                    return Err(LxError::EINVAL);
                }
                let w = UserInPtr::<[u64; 4]>::from(arg).read()?;
                let (n, flags) = (w[0] as u32, (w[0] >> 32) as u32);
                if flags & !1 != 0 || w[1] != 0 {
                    return Err(LxError::EINVAL);
                }
                let sparse = flags & 1 != 0;
                if sparse && (w[2] != 0 || w[3] != 0) {
                    return Err(LxError::EINVAL);
                }
                let tags = if w[3] != 0 && n != 0 && n <= MAX_FIXED_FILES {
                    Some(UserInPtr::<u64>::from(w[3] as usize).read_array(n as usize)?)
                } else {
                    None
                };
                if opcode == 13 {
                    self.files_limits(&ring, n)?;
                    let fds = if sparse {
                        None
                    } else {
                        Some(UserInPtr::<i32>::from(w[2] as usize).read_array(n as usize)?)
                    };
                    self.register_files(&ring, fds.as_deref(), n, tags.as_deref())
                } else if sparse {
                    let mut b = ring.buffers.lock();
                    if !b.is_empty() {
                        return Err(LxError::EBUSY);
                    }
                    if n == 0 || n > MAX_REG_BUFFERS {
                        return Err(LxError::EINVAL);
                    }
                    *b = vec![FixedBuf::default(); n as usize];
                    ring.set_tags(&ring.buf_tags, n as usize, None);
                    Ok(0)
                } else {
                    self.register_buffers(&ring, w[2] as usize, n, tags.as_deref())
                }
            }
            14 | 16 => {
                // `struct io_uring_rsrc_update2 { u32 offset; u32 resv; u64
                // data; u64 tags; u32 nr; u32 resv2; }`.
                if nr as usize != 32 {
                    return Err(LxError::EINVAL);
                }
                let w = UserInPtr::<[u64; 4]>::from(arg).read()?;
                let offset = w[0] as u32;
                let n = w[3] as u32;
                if w[0] >> 32 != 0 || w[3] >> 32 != 0 {
                    return Err(LxError::EINVAL);
                }
                let tags = if w[2] != 0 {
                    Some(UserInPtr::<u64>::from(w[2] as usize).read_array(n as usize)?)
                } else {
                    None
                };
                if opcode == 14 {
                    update_bounds(ring.files.lock().len(), offset, n)?;
                    let fds = UserInPtr::<i32>::from(w[1] as usize).read_array(n as usize)?;
                    self.update_files(&ring, offset, &fds, tags.as_deref())
                } else {
                    self.update_buffers(&ring, offset, w[1] as usize, n, tags.as_deref())
                }
            }
            17 => {
                // `IORING_REGISTER_IOWQ_AFF`: `arg` is a CPU mask of `nr`
                // bytes for the ring's workers.
                if arg == 0 || nr == 0 {
                    return Err(LxError::EINVAL);
                }
                let bytes = UserInPtr::<u8>::from(arg).read_array((nr as usize).min(8))?;
                let mut mask = 0u64;
                for (i, b) in bytes.iter().enumerate() {
                    mask |= (*b as u64) << (i * 8);
                }
                let mask = mask & kernel_hal::cpu_online_mask();
                if mask == 0 {
                    return Err(LxError::EINVAL);
                }
                ring.iowq_aff.store(mask, Ordering::Release);
                self.apply_iowq_aff(&ring, mask);
                Ok(0)
            }
            18 => {
                if arg != 0 || nr != 0 {
                    return Err(LxError::EINVAL);
                }
                ring.iowq_aff.store(0, Ordering::Release);
                self.apply_iowq_aff(&ring, kernel_hal::cpu_online_mask());
                Ok(0)
            }
            19 => {
                if nr != 2 {
                    return Err(LxError::EINVAL);
                }
                let new = UserInPtr::<[u32; 2]>::from(arg).read()?;
                let old = {
                    let mut m = ring.iowq_max.lock();
                    let old = *m;
                    for i in 0..2 {
                        if new[i] != 0 {
                            m[i] = new[i];
                        }
                    }
                    old
                };
                let cpus = kernel_hal::cpu::cpu_count() as u32;
                let out = [
                    if old[0] == 0 { cpus } else { old[0] },
                    if old[1] == 0 { 1024 } else { old[1] },
                ];
                UserOutPtr::<[u32; 2]>::from(arg).write(out)?;
                Ok(0)
            }
            20 | 21 => self.register_ring_fds(&file, opcode == 20, arg, nr),
            22 => register_buf_ring(&ring, arg, nr),
            23 => {
                if nr != 1 {
                    return Err(LxError::EINVAL);
                }
                let r = UserInPtr::<[u64; 5]>::from(arg).read()?;
                let bgid = (r[1] >> 32) as u16;
                if r[1] >> 48 != 0 || r[2..].iter().any(|&w| w != 0) {
                    return Err(LxError::EINVAL);
                }
                match ring.buf_rings.lock().remove(&bgid) {
                    Some(_) => Ok(0),
                    None => Err(LxError::ENOENT),
                }
            }
            26 => {
                // `struct io_uring_buf_status { u32 buf_group; u32 head; u32
                // resv[8]; }`.
                if nr != 1 {
                    return Err(LxError::EINVAL);
                }
                let st = UserInPtr::<[u32; 10]>::from(arg).read()?;
                if st[2..].iter().any(|&w| w != 0) || st[0] > u16::MAX as u32 {
                    return Err(LxError::EINVAL);
                }
                let head = match ring.buf_rings.lock().get(&(st[0] as u16)) {
                    Some(b) => b.head,
                    None => return Err(LxError::ENOENT),
                };
                UserOutPtr::<u32>::from(arg + 4).write(head as u32)?;
                Ok(0)
            }
            24 => self.sync_cancel(&ring, arg, nr).await,
            25 => {
                // `struct io_uring_file_index_range { u32 off; u32 len; u64
                // resv; }`.
                let w = UserInPtr::<[u64; 2]>::from(arg).read()?;
                if w[1] != 0 {
                    return Err(LxError::EINVAL);
                }
                let (off, len) = (w[0] as u32, (w[0] >> 32) as u32);
                let files = ring.files.lock().len() as u64;
                // `io_register_file_alloc_range`: a sum past u32 is EOVERFLOW.
                if off.checked_add(len).is_none() {
                    return Err(LxError::EOVERFLOW);
                }
                if off as u64 + len as u64 > files {
                    return Err(LxError::EINVAL);
                }
                *ring.file_alloc.lock() = (off, off + len);
                Ok(0)
            }
            IORING_REGISTER_QUERY => query(arg, nr),
            30 => self.clone_buffers(&ring, arg, nr),
            33 => {
                // `IORING_REGISTER_RESIZE_RINGS`: `arg` is a `struct
                // io_uring_params` with the new sizes (`CQSIZE`, `CLAMP`),
                // and gets the new offsets back.
                if nr != 1 || ring.flags & IORING_SETUP_NO_MMAP != 0 {
                    return Err(LxError::EINVAL);
                }
                let mut params = UserInOutPtr::<IoUringParams>::from(arg);
                let mut p = params.read()?;
                if p.flags & !(IORING_SETUP_CQSIZE | IORING_SETUP_CLAMP) != 0 {
                    return Err(LxError::EINVAL);
                }
                // Linux's `COPY_FLAGS`: the ring's own layout flags come
                // back, so the process maps the new rings the same way.
                p.flags |= ring.flags
                    & (IORING_SETUP_NO_SQARRAY
                        | IORING_SETUP_SQE128
                        | IORING_SETUP_CQE32
                        | IORING_SETUP_NO_MMAP
                        | IORING_SETUP_CQE_MIXED);
                let (sq, cq) = ring_sizes(p.sq_entries, &p)?;
                let layout = Layout::new(sq, cq, ring.flags);
                // The process is to map the new rings next to the old ones
                // before it lets them go, SQ ring, CQ ring and SQEs each on
                // its own (the answer carries no `IORING_FEAT_SINGLE_MMAP`):
                // where `RLIMIT_AS` leaves no room for that, the resize
                // fails and the old rings stay.
                let page =
                    |n: usize| (n + kernel_hal::PAGE_SIZE - 1) & !(kernel_hal::PAGE_SIZE - 1);
                let sq_ring = layout.sq_array.unwrap_or(0) + sq as usize * 4;
                let cq_ring = linux_object::fs::io_uring::CQES + cq as usize * layout.cqe_size;
                let grow = page(sq_ring) + page(cq_ring) + page(layout.sqes_len);
                if !self.may_expand_vm(&self.zircon_process().vmar(), grow, None) {
                    return Err(LxError::ENOMEM);
                }
                if ring.flags & IORING_SETUP_SQPOLL != 0 {
                    // Linux parks the SQPOLL thread, which has taken what
                    // the process queued: let it submit that first.
                    let until = kernel_hal::timer::timer_now() + Duration::from_millis(500);
                    while ring.sqpoll.lock().is_some()
                        && ring.enabled.load(Ordering::Acquire)
                        && (ring.sq_pending() > 0 || ring.sq_busy.load(Ordering::Acquire))
                        && kernel_hal::timer::timer_now() < until
                    {
                        let seen = ring.sq_moved.gen();
                        ring.sq_moved.notify();
                        let nap = kernel_hal::thread::sleep_until(
                            kernel_hal::timer::timer_now() + Duration::from_micros(100),
                        );
                        futures::pin_mut!(nap);
                        let _ = select(ring.sq_moved.changed(seen), nap).await;
                    }
                }
                ring.resize(layout)?;
                let (sq_off, cq_off) = layout.offsets();
                p.sq_entries = sq;
                p.cq_entries = cq;
                p.sq_off = sq_off;
                p.cq_off = cq_off;
                params.write(p)?;
                Ok(0)
            }
            _ => Err(LxError::EINVAL),
        }
    }

    fn register_buffers(
        &self,
        ring: &Arc<Ring>,
        arg: usize,
        nr: u32,
        tags: Option<&[u64]>,
    ) -> SysResult {
        if nr == 0 || nr > MAX_REG_BUFFERS {
            return Err(LxError::EINVAL);
        }
        let iovs = UserInPtr::<[u64; 2]>::from(arg).read_array(nr as usize)?;
        let mut bufs = Vec::with_capacity(nr as usize);
        for (i, v) in iovs.into_iter().enumerate() {
            // `io_sqe_buffers_register`: no tag on an empty slot.
            if v[0] == 0 && tags.map_or(0, |t| t[i]) != 0 {
                return Err(LxError::EINVAL);
            }
            bufs.push(check_buffer(v[0], v[1])?);
        }
        let mut b = ring.buffers.lock();
        if !b.is_empty() {
            return Err(LxError::EBUSY);
        }
        *b = bufs;
        ring.set_tags(&ring.buf_tags, nr as usize, tags);
        Ok(0)
    }

    /// `IORING_REGISTER_CLONE_BUFFERS` (`io_register_clone_buffers`):
    /// `struct io_uring_clone_buffers { u32 src_fd, flags, src_off, dst_off,
    /// nr, pad[3]; }` copies `nr` of another ring's registered buffers
    /// (all with `nr` 0) to `dst_off` of this one's table, which grows as
    /// needed; with `IORING_REGISTER_DST_REPLACE` the table may have
    /// buffers already, and those in the range give way.
    fn clone_buffers(&self, ring: &Arc<Ring>, arg: usize, nr: u32) -> SysResult {
        const SRC_REGISTERED: u32 = 1 << 0;
        const DST_REPLACE: u32 = 1 << 1;
        if nr != 1 {
            return Err(LxError::EINVAL);
        }
        let a = UserInPtr::<[u32; 8]>::from(arg).read()?;
        let (src_fd, flags, src_off, dst_off, mut n) = (a[0], a[1], a[2], a[3], a[4]);
        if flags & !(SRC_REGISTERED | DST_REPLACE) != 0 || a[5..].iter().any(|&w| w != 0) {
            return Err(LxError::EINVAL);
        }
        if ring.buffers.lock().len() != 0 && flags & DST_REPLACE == 0 {
            return Err(LxError::EBUSY);
        }
        let src = ring_of(
            self.linux_process(),
            src_fd as usize,
            flags & SRC_REGISTERED != 0,
        )
        .map_err(|e| {
            if e == LxError::EINVAL && flags & SRC_REGISTERED == 0 {
                LxError::EBADF
            } else {
                e
            }
        })?;
        let from: Vec<FixedBuf> = src.ring.buffers.lock().clone();
        if n == 0 && (dst_off != 0 || src_off != 0) {
            return Err(LxError::EINVAL);
        }
        let nbufs = from.len() as u32;
        if nbufs == 0 {
            return Err(LxError::ENXIO);
        }
        if n == 0 {
            n = nbufs;
        } else if n > nbufs || n > MAX_REG_BUFFERS {
            return Err(LxError::EINVAL);
        }
        let end = n.checked_add(dst_off).ok_or(LxError::EOVERFLOW)?;
        if end > MAX_REG_BUFFERS {
            return Err(LxError::EINVAL);
        }
        match n.checked_add(src_off) {
            Some(e) if e <= nbufs => {}
            _ => return Err(LxError::EOVERFLOW),
        }
        let mut b = ring.buffers.lock();
        if b.len() != 0 && flags & DST_REPLACE == 0 {
            return Err(LxError::EBUSY);
        }
        let size = (end as usize).max(b.len());
        let mut table = b.clone();
        table
            .try_reserve(size - table.len())
            .map_err(|_| LxError::ENOMEM)?;
        table.resize(size, FixedBuf::default());
        for i in 0..n as usize {
            table[dst_off as usize + i] = from[src_off as usize + i];
        }
        let grow = size > b.len();
        *b = table;
        drop(b);
        // The replaced slots lose their tags; the copies carry none.
        let mut t = ring.buf_tags.lock();
        if grow {
            t.resize_with(size, || None);
        }
        let gone: Vec<_> = (dst_off as usize..end as usize)
            .filter_map(|i| t.get_mut(i).and_then(Option::take))
            .collect();
        drop(t);
        drop(gone);
        Ok(0)
    }

    fn update_buffers(
        &self,
        ring: &Arc<Ring>,
        offset: u32,
        data: usize,
        n: u32,
        tags: Option<&[u64]>,
    ) -> SysResult {
        update_bounds(ring.buffers.lock().len(), offset, n)?;
        let iovs = UserInPtr::<[u64; 2]>::from(data).read_array(n as usize)?;
        let mut done = 0;
        for (i, v) in iovs.into_iter().enumerate() {
            let tag = tags.map_or(0, |t| t[i]);
            let fail = |e| if done > 0 { Ok(done) } else { Err(e) };
            if v[0] == 0 && tag != 0 {
                return fail(LxError::EINVAL);
            }
            let b = match check_buffer(v[0], v[1]) {
                Ok(b) => b,
                Err(e) => return fail(e),
            };
            let slot = offset as usize + i;
            let had = ring.buffers.lock()[slot].len != 0;
            if had {
                ring.release_tag(&ring.buf_tags, slot);
            }
            ring.buffers.lock()[slot] = b;
            ring.set_tag(&ring.buf_tags, slot, tag);
            done += 1;
        }
        Ok(done)
    }

    /// What `io_sqe_files_register` checks before it reads the array.
    fn files_limits(&self, ring: &Arc<Ring>, n: u32) -> LxResult<()> {
        if !ring.files.lock().is_empty() {
            return Err(LxError::EBUSY);
        }
        if n == 0 {
            return Err(LxError::EINVAL);
        }
        let nofile = self.linux_process().nofile_limit() as u64;
        if n > MAX_FIXED_FILES || n as u64 > nofile {
            return Err(LxError::EMFILE);
        }
        Ok(())
    }

    fn register_files(
        &self,
        ring: &Arc<Ring>,
        fds: Option<&[i32]>,
        n: u32,
        tags: Option<&[u64]>,
    ) -> SysResult {
        self.files_limits(ring, n)?;
        let mut table: Vec<Option<Arc<dyn FileLike>>> = Vec::new();
        table
            .try_reserve_exact(n as usize)
            .map_err(|_| LxError::ENOMEM)?;
        for i in 0..n as usize {
            let fd = fds.map_or(-1, |f| f[i]);
            // `io_sqe_files_register`: no tag on an empty slot.
            if fd == -1 && tags.map_or(0, |t| t[i]) != 0 {
                return Err(LxError::EINVAL);
            }
            let file = match fd {
                -1 => None,
                fd => Some(self.registrable(fd)?),
            };
            table.push(file);
        }
        let mut f = ring.files.lock();
        if !f.is_empty() {
            return Err(LxError::EBUSY);
        }
        *f = table;
        ring.set_tags(&ring.file_tags, n as usize, tags);
        *ring.file_alloc.lock() = (0, n);
        Ok(0)
    }

    /// `IORING_REGISTER_RING_FDS` / `IORING_UNREGISTER_RING_FDS`: an array of
    /// `struct io_uring_rsrc_update { u32 offset; u32 resv; u64 data; }`.
    fn register_ring_fds(&self, _file: &Arc<IoUring>, add: bool, arg: usize, nr: u32) -> SysResult {
        if nr == 0 || nr > linux_object::fs::io_uring::RINGFD_REG_MAX {
            return Err(LxError::EINVAL);
        }
        let proc = self.linux_process();
        let regs = proc.io_uring_rings();
        let mut done = 0;
        for i in 0..nr as usize {
            let at = arg + i * 16;
            let w = match UserInPtr::<[u64; 2]>::from(at).read() {
                Ok(w) => w,
                Err(e) => return if done > 0 { Ok(done) } else { Err(e.into()) },
            };
            let offset = w[0] as u32;
            if w[0] >> 32 != 0 {
                return if done > 0 {
                    Ok(done)
                } else {
                    Err(LxError::EINVAL)
                };
            }
            if add {
                let r = (|| -> LxResult<u32> {
                    let f = proc.get_file_like((w[1] as i32).into())?;
                    let ring = f
                        .downcast_arc::<IoUring>()
                        .map_err(|_| LxError::EOPNOTSUPP)?;
                    let idx = if offset == u32::MAX {
                        None
                    } else {
                        Some(offset)
                    };
                    let got = regs.insert(idx, ring)?;
                    if UserOutPtr::<u32>::from(at).write(got).is_err() {
                        regs.remove(got);
                        return Err(LxError::EFAULT);
                    }
                    Ok(got)
                })();
                if let Err(e) = r {
                    return if done > 0 { Ok(done) } else { Err(e) };
                }
            } else {
                if offset >= linux_object::fs::io_uring::RINGFD_REG_MAX {
                    return if done > 0 {
                        Ok(done)
                    } else {
                        Err(LxError::EINVAL)
                    };
                }
                regs.remove(offset);
            }
            done += 1;
        }
        Ok(done)
    }

    /// `IORING_REGISTER_SYNC_CANCEL`: cancel and wait until what matched is
    /// gone.
    async fn sync_cancel(&self, ring: &Arc<Ring>, arg: usize, nr: u32) -> SysResult {
        if arg == 0 || nr != 1 {
            return Err(LxError::EINVAL);
        }
        // `struct io_uring_sync_cancel_reg { u64 addr; s32 fd; u32 flags;
        // struct __kernel_timespec timeout; u8 opcode; u8 pad[7]; u64
        // pad2[3]; }`: 64 bytes.
        let w = UserInPtr::<[u64; 8]>::from(arg).read()?;
        if w[4] >> 8 != 0 || w[5] != 0 || w[6] != 0 || w[7] != 0 {
            return Err(LxError::EINVAL);
        }
        let key = Cancel {
            flags: (w[1] >> 32) as u32,
            user_data: w[0],
            fd: w[1] as u32 as i32,
            opcode: w[4] as u8,
        };
        let deadline = if w[2] as i64 == -1 && w[3] as i64 == -1 {
            None
        } else {
            Some(kernel_hal::timer::timer_now() + Duration::new(w[2], w[3] as u32))
        };
        let n = cancel_matching(ring, &key, u64::MAX);
        if n == 0 {
            return Err(LxError::ENOENT);
        }
        // Wait until nothing that matches is in flight.
        loop {
            let seen = ring.posted.gen();
            let (left, left_async) = ring
                .inflight
                .lock()
                .values()
                .filter(|i| key.matches(i) && i.is_cancelled().is_some())
                .fold((false, false), |(_, a), i| (true, a || i.forced_async));
            if !left {
                break;
            }
            if let Some(d) = deadline {
                // A request waiting on a poll is cancelled at once; one an
                // io-wq worker runs takes the time it takes.
                if kernel_hal::timer::timer_now() >= d {
                    if !left_async {
                        break;
                    }
                    return Err(LxError::ETIME);
                }
                let sleep = kernel_hal::thread::sleep_until(d);
                futures::pin_mut!(sleep);
                linux_object::process::interruptible(select(ring.posted.changed(seen), sleep))
                    .await?;
            } else {
                linux_object::process::interruptible(ring.posted.changed(seen)).await?;
            }
        }
        Ok(if key.all() { n } else { 0 })
    }
}

/// The SQ and CQ sizes `io_uring_setup` makes for `entries` (`io_uring_fill_params`).
fn ring_sizes(entries: u32, p: &IoUringParams) -> LxResult<(u32, u32)> {
    let clamp = p.flags & IORING_SETUP_CLAMP != 0;
    if entries == 0 {
        return Err(LxError::EINVAL);
    }
    let entries = if entries > IORING_MAX_ENTRIES {
        if !clamp {
            return Err(LxError::EINVAL);
        }
        IORING_MAX_ENTRIES
    } else {
        entries
    };
    let sq = entries.next_power_of_two();
    let cq = if p.flags & IORING_SETUP_CQSIZE != 0 {
        if p.cq_entries == 0 {
            return Err(LxError::EINVAL);
        }
        let mut cq = p.cq_entries;
        if cq > IORING_MAX_CQ_ENTRIES {
            if !clamp {
                return Err(LxError::EINVAL);
            }
            cq = IORING_MAX_CQ_ENTRIES;
        }
        let cq = cq.next_power_of_two();
        if cq < sq {
            return Err(LxError::EINVAL);
        }
        cq
    } else {
        2 * sq
    };
    Ok((sq, cq))
}

/// An update of `n` slots from `offset` of a table of `len`: `ENXIO` with
/// no table, `EINVAL` past its end.
fn update_bounds(len: usize, offset: u32, n: u32) -> LxResult<()> {
    if len == 0 {
        return Err(LxError::ENXIO);
    }
    if offset as u64 + n as u64 > len as u64 {
        return Err(LxError::EINVAL);
    }
    Ok(())
}

/// `struct epoll_event`-style events of a poll request: the low 16 bits
/// (`IORING_FEAT_POLL_32BITS` keeps the rest, none of which this kernel
/// reports).
fn poll_events(v: u32) -> PollEvents {
    PollEvents::from_bits_truncate(v as u16)
}

/// A registered buffer as `IORING_REGISTER_BUFFERS` takes it.
fn check_buffer(base: u64, len: u64) -> LxResult<FixedBuf> {
    if base == 0 && len == 0 {
        return Ok(FixedBuf::default());
    }
    if base == 0 || len == 0 || len > 1 << 30 {
        return Err(LxError::EFAULT);
    }
    if base.checked_add(len).is_none() {
        return Err(LxError::EOVERFLOW);
    }
    // The memory has to be there, as `io_pin_pages` finds it.
    let first = UserInPtr::<u8>::from(base as usize).read()?;
    let last = UserInPtr::<u8>::from((base + len - 1) as usize).read()?;
    let _ = (first, last);
    Ok(FixedBuf { addr: base, len })
}

/// `IORING_OP_READ_FIXED`/`WRITE_FIXED`: the range has to lie in the
/// registered buffer.
fn fixed_range(ring: &Arc<Ring>, idx: u16, addr: usize, len: usize) -> LxResult<()> {
    let b = ring.buffers.lock();
    let buf = b.get(idx as usize).ok_or(LxError::EFAULT)?;
    let (addr, len) = (addr as u64, len as u64);
    if buf.len == 0 || addr < buf.addr || addr.saturating_add(len) > buf.addr + buf.len {
        return Err(LxError::EFAULT);
    }
    Ok(())
}

/// Put `file` in the registered table at `slot` (1-based, or
/// `IORING_FILE_INDEX_ALLOC` for the first free one in the allocation
/// range). Returns the index the completion reports: the allocated index, or
/// 0 for a named slot.
fn install_fixed(ring: &Arc<Ring>, slot: u32, file: Arc<dyn FileLike>) -> LxResult<u32> {
    let mut files = ring.files.lock();
    if files.is_empty() {
        // `io_file_bitmap_get` with no table is ENFILE.
        return Err(if slot == IORING_FILE_INDEX_ALLOC {
            LxError::ENFILE
        } else {
            LxError::ENXIO
        });
    }
    if slot == IORING_FILE_INDEX_ALLOC {
        let (lo, hi) = *ring.file_alloc.lock();
        let hi = (hi as usize).min(files.len());
        let free = (lo as usize..hi)
            .find(|&i| files[i].is_none())
            .ok_or(LxError::ENFILE)?;
        files[free] = Some(file);
        return Ok(free as u32);
    }
    let i = slot as usize - 1;
    let s = files.get_mut(i).ok_or(LxError::EINVAL)?;
    let had = s.replace(file).is_some();
    drop(files);
    if had {
        ring.release_tag(&ring.file_tags, i);
    }
    Ok(0)
}

/// `IORING_REGISTER_PBUF_RING` (`io_register_pbuf_ring`).
fn register_buf_ring(ring: &Arc<Ring>, arg: usize, nr: u32) -> SysResult {
    const IOU_PBUF_RING_MMAP: u16 = 1;
    const IOU_PBUF_RING_INC: u16 = 2;
    if nr != 1 {
        return Err(LxError::EINVAL);
    }
    // `struct io_uring_buf_reg { u64 ring_addr; u32 ring_entries; u16
    // bgid; u16 flags; u32 min_left; u16 inc_align; u16 resv2; u32
    // resv[4]; }`.
    let r = UserInPtr::<[u64; 5]>::from(arg).read()?;
    let addr = r[0];
    let entries = r[1] as u32;
    let bgid = (r[1] >> 32) as u16;
    let flags = (r[1] >> 48) as u16;
    let min_left = r[2] as u32;
    let inc_align = (r[2] >> 32) as u16 as u32;
    if (r[2] >> 48) != 0 || r[3] != 0 || r[4] != 0 {
        return Err(LxError::EINVAL);
    }
    if flags & !(IOU_PBUF_RING_MMAP | IOU_PBUF_RING_INC) != 0 {
        return Err(LxError::EINVAL);
    }
    let inc = flags & IOU_PBUF_RING_INC != 0;
    if (!inc && (min_left != 0 || inc_align != 0))
        || (inc_align != 0 && !inc_align.is_power_of_two())
    {
        return Err(LxError::EINVAL);
    }
    if !entries.is_power_of_two() || entries >= 65536 {
        return Err(LxError::EINVAL);
    }
    let mem = if flags & IOU_PBUF_RING_MMAP != 0 {
        if addr != 0 {
            return Err(LxError::EINVAL);
        }
        BufMem::Kernel(RingMem::new(entries as usize * 16)?)
    } else {
        if addr == 0 {
            return Err(LxError::EFAULT);
        }
        if addr % 4096 != 0 {
            return Err(LxError::EINVAL);
        }
        // Linux pins the ring's pages here: memory that is not there is
        // `EFAULT` now, not at the first use.
        UserInPtr::<u8>::from(addr as usize).read_array(entries as usize * 16)?;
        BufMem::User(addr)
    };
    // A group of classic buffers with some left is in use; an empty one
    // goes (`io_register_pbuf_ring`).
    {
        let mut p = ring.provided.lock();
        match p.get(&bgid) {
            Some(q) if !q.is_empty() => return Err(LxError::EEXIST),
            Some(_) => {
                p.remove(&bgid);
            }
            None => {}
        }
    }
    let mut rings = ring.buf_rings.lock();
    if rings.contains_key(&bgid) {
        return Err(LxError::EEXIST);
    }
    rings.insert(
        bgid,
        BufRing {
            entries,
            head: 0,
            inc,
            inc_align,
            min_left,
            mem,
        },
    );
    Ok(0)
}

/// A buffer taken from a group for one request.
#[derive(Clone, Copy)]
struct Pick {
    group: u16,
    addr: u64,
    len: u32,
    bid: u16,
    /// Its place in a buffer ring; `None` for a classic buffer.
    at: Option<u16>,
}

/// Take a buffer of group `group` for a transfer of up to `want` bytes (`0`
/// for the whole buffer): `ENOBUFS` when there is none
/// (`io_buffer_select`). A ring's head moves on at once, unless its buffers
/// are used up a piece at a time, so a request that waits does not leave
/// its buffer to the next one.
fn pick_buffer(ring: &Ring, group: u16, want: usize) -> LxResult<Pick> {
    pick_buffer_min(ring, group, want, 0)
}

/// [`pick_buffer`] for a shot that needs `min` bytes at least: what is
/// left of an incrementally used buffer that is shorter is retired, and the
/// next one taken (`io_recvmsg_prep_multishot` and the INC ring).
fn pick_buffer_min(ring: &Ring, group: u16, want: usize, min: usize) -> LxResult<Pick> {
    if let Some(b) = ring.buf_rings.lock().get_mut(&group) {
        let tail = b.tail()?;
        loop {
            if b.head == tail {
                return Err(LxError::ENOBUFS);
            }
            let (_, len, _) = b.get(b.head)?;
            if b.inc && (len as usize) < min {
                b.head = b.head.wrapping_add(1);
                continue;
            }
            break;
        }
        let at = b.head;
        let (addr, mut len, bid) = b.get(at)?;
        if want != 0 && (want as u64) < len as u64 {
            len = want as u32;
        }
        if !b.inc {
            b.head = b.head.wrapping_add(1);
        }
        return Ok(Pick {
            group,
            addr,
            len,
            bid,
            at: Some(at),
        });
    }
    let mut p = ring.provided.lock();
    let buf = p
        .get_mut(&group)
        .and_then(|q| q.pop_front())
        .ok_or(LxError::ENOBUFS)?;
    let len = if want == 0 {
        buf.len
    } else {
        (want as u64).min(buf.len as u64) as u32
    };
    Ok(Pick {
        group,
        addr: buf.addr,
        len,
        bid: buf.bid,
        at: None,
    })
}

/// `used` bytes went into `p`: the completion's buffer flags, with what is
/// left of an incrementally used ring buffer kept for the next one
/// (`io_kbuf_inc_commit`: `IORING_CQE_F_BUF_MORE`).
fn commit_buffer(ring: &Ring, p: &Pick, used: usize) -> u32 {
    let mut f = IORING_CQE_F_BUFFER | (p.bid as u32) << IORING_CQE_BUFFER_SHIFT;
    let Some(at) = p.at else {
        return f;
    };
    let mut rings = ring.buf_rings.lock();
    let Some(b) = rings.get_mut(&p.group) else {
        return f;
    };
    if !b.inc {
        return f;
    }
    let Ok((addr, len, _)) = b.get(at) else {
        return f;
    };
    let mut take = (used as u64).min(len as u64) as u32;
    if b.inc_align > 1 && take > 0 {
        take = take
            .div_ceil(b.inc_align)
            .saturating_mul(b.inc_align)
            .min(len);
    }
    let left = len - take;
    if take == 0 || (left > 0 && left >= b.min_left) {
        let _ = b.set(at, addr + take as u64, left);
        f |= IORING_CQE_F_BUF_MORE;
    } else {
        let _ = b.set(at, addr + take as u64, 0);
        b.head = at.wrapping_add(1);
    }
    f
}

/// `p` went unused: it goes back where it came from (`io_kbuf_recycle`).
fn recycle_buffer(ring: &Ring, p: Pick) {
    match p.at {
        None => ring
            .provided
            .lock()
            .entry(p.group)
            .or_default()
            .push_front(ProvidedBuf {
                addr: p.addr,
                len: p.len,
                bid: p.bid,
            }),
        Some(at) => {
            if let Some(b) = ring.buf_rings.lock().get_mut(&p.group) {
                if !b.inc && b.head == at.wrapping_add(1) {
                    b.head = at;
                }
            }
        }
    }
}

/// The buffers a bundle takes: every one a ring group has, from its head,
/// up to `max` bytes (`0` for no limit), without moving the head
/// (`io_ring_buffers_peek`); a classic group gives one. `ENOBUFS` when
/// there is none.
fn pick_bundle(ring: &Ring, group: u16, max: usize) -> LxResult<Vec<Pick>> {
    let mut out = Vec::new();
    if let Some(b) = ring.buf_rings.lock().get_mut(&group) {
        let tail = b.tail()?;
        let mut at = b.head;
        let mut left = if max == 0 { usize::MAX } else { max };
        while at != tail && left > 0 && out.len() < 1024 {
            let (addr, len, bid) = b.get(at)?;
            if len == 0 && b.inc {
                at = at.wrapping_add(1);
                continue;
            }
            let len = (len as usize).min(left) as u32;
            left -= len as usize;
            out.push(Pick {
                group,
                addr,
                len,
                bid,
                at: Some(at),
            });
            at = at.wrapping_add(1);
        }
        if out.is_empty() {
            return Err(LxError::ENOBUFS);
        }
        return Ok(out);
    }
    Ok(alloc::vec![pick_buffer(ring, group, max)?])
}

/// `used` bytes went into the bundle `picks`: the buffers they filled are
/// used up, what is left of the last of an incrementally used ring stays
/// (`io_kbuf_commit`). The completion's buffer flags (the first buffer's
/// id), and whether the group has no buffer left (`REQ_F_BL_EMPTY`).
fn commit_bundle(ring: &Ring, picks: &[Pick], used: usize) -> (u32, bool) {
    let first = picks[0];
    let mut f = IORING_CQE_F_BUFFER | (first.bid as u32) << IORING_CQE_BUFFER_SHIFT;
    if first.at.is_none() {
        let empty = ring
            .provided
            .lock()
            .get(&first.group)
            .map_or(true, |q| q.is_empty());
        return (f, empty);
    }
    let mut rings = ring.buf_rings.lock();
    let Some(b) = rings.get_mut(&first.group) else {
        return (f, true);
    };
    let mut left = used;
    for p in picks {
        let at = p.at.unwrap();
        if left == 0 {
            break;
        }
        let take = left.min(p.len as usize);
        left -= take;
        if b.inc {
            let Ok((addr, len, _)) = b.get(at) else {
                break;
            };
            // What a use takes is rounded up to `inc_align`, and a rest
            // under `min_left` is not kept, as in `commit_buffer`.
            let mut take = take as u32;
            if b.inc_align > 1 && take > 0 {
                take = take
                    .div_ceil(b.inc_align)
                    .saturating_mul(b.inc_align)
                    .min(len);
            }
            let rest = len - take;
            if take == 0 || (rest > 0 && rest >= b.min_left) {
                let _ = b.set(at, addr + take as u64, rest);
                b.head = at;
                f |= IORING_CQE_F_BUF_MORE;
                break;
            }
            let _ = b.set(at, addr + len as u64, 0);
        }
        b.head = at.wrapping_add(1);
    }
    let empty = b.tail().map_or(true, |t| t == b.head);
    (f, empty)
}

/// A bundle went unused: its buffers stay for the next request.
fn recycle_bundle(ring: &Ring, picks: Vec<Pick>) {
    for p in picks.into_iter().rev() {
        if p.at.is_none() {
            recycle_buffer(ring, p);
        }
    }
}

fn provide_buffers(ring: &Arc<Ring>, sqe: &Sqe) -> SysResult {
    let nbufs = sqe.fd();
    if nbufs <= 0 || nbufs > u16::MAX as i32 || sqe.op_flags() != 0 || sqe.splice_fd_in() != 0 {
        return Err(LxError::EINVAL);
    }
    if ring.buf_rings.lock().contains_key(&sqe.buf_index()) {
        return Err(LxError::EINVAL);
    }
    let len = sqe.len();
    let bid = sqe.off();
    if bid > u16::MAX as u64 || len == 0 {
        return Err(LxError::EINVAL);
    }
    let total = (len as u64)
        .checked_mul(nbufs as u64)
        .ok_or(LxError::EOVERFLOW)?;
    if sqe.addr().checked_add(total).is_none() {
        return Err(LxError::EOVERFLOW);
    }
    if bid + nbufs as u64 > u16::MAX as u64 + 1 {
        return Err(LxError::EINVAL);
    }
    let mut p = ring.provided.lock();
    let q = p.entry(sqe.buf_index()).or_default();
    for i in 0..nbufs as u64 {
        q.push_back(ProvidedBuf {
            addr: sqe.addr() + i * len as u64,
            len,
            bid: (bid + i) as u16,
        });
    }
    Ok(0)
}

fn remove_buffers(ring: &Arc<Ring>, sqe: &Sqe) -> SysResult {
    let n = sqe.fd();
    if n <= 0
        || n > u16::MAX as i32
        || sqe.addr() != 0
        || sqe.len() != 0
        || sqe.off() != 0
        || sqe.op_flags() != 0
    {
        return Err(LxError::EINVAL);
    }
    if ring.buf_rings.lock().contains_key(&sqe.buf_index()) {
        return Err(LxError::EINVAL);
    }
    let mut p = ring.provided.lock();
    let Some(q) = p.get_mut(&sqe.buf_index()) else {
        return Err(LxError::ENOENT);
    };
    let take = (n as usize).min(q.len());
    q.drain(..take);
    if q.is_empty() {
        p.remove(&sqe.buf_index());
    }
    Ok(take)
}

/// What a cancellation matches (`struct io_cancel_data`).
struct Cancel {
    flags: u32,
    user_data: u64,
    fd: i32,
    opcode: u8,
}

impl Cancel {
    fn all(&self) -> bool {
        self.flags & (IORING_ASYNC_CANCEL_ALL | IORING_ASYNC_CANCEL_ANY) != 0
    }
    fn matches(&self, i: &Inflight) -> bool {
        if self.flags & IORING_ASYNC_CANCEL_ANY != 0 {
            return true;
        }
        if self.flags & IORING_ASYNC_CANCEL_FD != 0 {
            let fixed = self.flags & IORING_ASYNC_CANCEL_FD_FIXED != 0;
            if i.fd != self.fd || i.fixed != fixed {
                return false;
            }
        }
        if self.flags & IORING_ASYNC_CANCEL_OP != 0 && i.opcode != self.opcode {
            return false;
        }
        let by_data = self.flags & IORING_ASYNC_CANCEL_USERDATA != 0
            || self.flags & (IORING_ASYNC_CANCEL_FD | IORING_ASYNC_CANCEL_OP) == 0;
        if by_data && i.user_data.load(Ordering::Acquire) != self.user_data {
            return false;
        }
        true
    }
}

/// Cancel what `key` matches, older than `before`: the number cancelled.
fn cancel_matching(ring: &Arc<Ring>, key: &Cancel, before: u64) -> usize {
    let found: Vec<Arc<Inflight>> = ring
        .inflight
        .lock()
        .iter()
        .filter(|(&s, i)| s != before && key.matches(i) && i.is_cancelled().is_none())
        .map(|(_, i)| i.clone())
        .collect();
    let mut n = 0;
    for i in found {
        if i.cancel(neg(LxError::ECANCELED)) {
            n += 1;
            if !key.all() {
                break;
            }
        }
    }
    n
}

fn poll_remove(ring: &Arc<Ring>, sqe: &Sqe) -> SysResult {
    let flags = sqe.len();
    if flags & !(IORING_POLL_UPDATE_EVENTS | IORING_POLL_UPDATE_USER_DATA | IORING_POLL_ADD_MULTI)
        != 0
        || sqe.buf_index() != 0
        || sqe.splice_fd_in() != 0
    {
        return Err(LxError::EINVAL);
    }
    let target = sqe.addr();
    let found = ring
        .inflight
        .lock()
        .values()
        .find(|i| {
            i.opcode == op::POLL_ADD
                && i.user_data.load(Ordering::Acquire) == target
                && i.is_cancelled().is_none()
        })
        .cloned();
    let Some(i) = found else {
        return Err(LxError::ENOENT);
    };
    if flags & (IORING_POLL_UPDATE_EVENTS | IORING_POLL_UPDATE_USER_DATA) == 0 {
        i.cancel(neg(LxError::ECANCELED));
        return Ok(0);
    }
    if flags & IORING_POLL_UPDATE_USER_DATA != 0 {
        i.user_data.store(sqe.off(), Ordering::Release);
    }
    if flags & IORING_POLL_UPDATE_EVENTS != 0 {
        *i.update.lock() = Some([sqe.op_flags() as u64, 0, 1, 0]);
    }
    i.notify.notify();
    Ok(0)
}

fn timeout_remove(ring: &Arc<Ring>, sqe: &Sqe) -> SysResult {
    let flags = sqe.op_flags();
    if sqe.buf_index() != 0 || sqe.len() != 0 || sqe.splice_fd_in() != 0 {
        return Err(LxError::EINVAL);
    }
    let update = flags & (IORING_TIMEOUT_UPDATE | IORING_LINK_TIMEOUT_UPDATE) != 0;
    // `io_timeout_remove_prep`: flags are checked before any lookup.
    if !update && flags != 0 {
        return Err(LxError::EINVAL);
    }
    if update {
        let known = IORING_TIMEOUT_UPDATE
            | IORING_LINK_TIMEOUT_UPDATE
            | IORING_TIMEOUT_ABS
            | IORING_TIMEOUT_CLOCK_MASK;
        if flags & !known != 0
            || (flags & IORING_TIMEOUT_UPDATE != 0) == (flags & IORING_LINK_TIMEOUT_UPDATE != 0)
            || (flags & IORING_TIMEOUT_CLOCK_MASK).count_ones() > 1
        {
            return Err(LxError::EINVAL);
        }
    }
    let target = sqe.addr();
    let want_op = if flags & IORING_LINK_TIMEOUT_UPDATE != 0 {
        op::LINK_TIMEOUT
    } else {
        op::TIMEOUT
    };
    let found = ring
        .inflight
        .lock()
        .values()
        .find(|i| {
            (i.opcode == want_op || (!update && i.opcode == op::LINK_TIMEOUT))
                && i.user_data.load(Ordering::Acquire) == target
        })
        .cloned();
    let Some(i) = found else {
        return Err(LxError::ENOENT);
    };
    if i.is_cancelled().is_some() {
        return Err(LxError::EALREADY);
    }
    if !update {
        if flags != 0 {
            return Err(LxError::EINVAL);
        }
        i.cancel(neg(LxError::ECANCELED));
        return Ok(0);
    }
    if (flags & IORING_TIMEOUT_UPDATE != 0) == (flags & IORING_LINK_TIMEOUT_UPDATE != 0) {
        return Err(LxError::EINVAL);
    }
    let ts = read_timespec(sqe.off())?;
    let tflags = flags & (IORING_TIMEOUT_ABS | IORING_TIMEOUT_CLOCK_MASK);
    *i.update.lock() = Some([ts.as_secs(), ts.subsec_nanos() as u64, tflags as u64, 0]);
    i.notify.notify();
    Ok(0)
}

/// `IORING_REGISTER_PROBE`: `struct io_uring_probe { u8 last_op; u8 ops_len;
/// u16 resv; u32 resv2[3]; struct io_uring_probe_op ops[]; }`, 16 bytes and
/// 8 per op.
/// `IORING_REGISTER_QUERY`, with or without a ring.
const IORING_REGISTER_QUERY: u32 = 35;
/// Register opcodes there are (`IORING_REGISTER_LAST`), past the query.
const REGISTER_LAST: u32 = 36;
/// `IO_MAX_QUERY_ENTRIES`: a longer chain is taken for a loop.
const MAX_QUERY_ENTRIES: usize = 1000;
/// `IO_MAX_QUERY_SIZE`: the largest answer, `struct io_uring_query_opcode`.
const MAX_QUERY_SIZE: usize = 48;

/// `io_query`: a chain of `struct io_uring_query_hdr`, each answered in
/// place (`result`, `size`) with its data written to `query_data`.
fn query(arg: usize, nr: u32) -> SysResult {
    if nr != 0 {
        return Err(LxError::EINVAL);
    }
    let mut at = arg;
    let mut n = 0;
    while at != 0 {
        let raw = UserInPtr::<[u8; 40]>::from(at).read()?;
        let u64_at = |o: usize| {
            u64::from_ne_bytes(core::convert::TryInto::try_into(&raw[o..o + 8]).unwrap())
        };
        let u32_at = |o: usize| {
            u32::from_ne_bytes(core::convert::TryInto::try_into(&raw[o..o + 4]).unwrap())
        };
        let (next, data, op, usize_, result) = (
            u64_at(0),
            u64_at(8) as usize,
            u32_at(16),
            u32_at(20),
            u32_at(24),
        );
        let resv = raw[28..40].iter().any(|&b| b != 0);
        let size = (usize_ as usize).min(MAX_QUERY_SIZE);
        let mut buf = [0u8; MAX_QUERY_SIZE];
        let ret: i32 = if op > 2 {
            neg(LxError::EOPNOTSUPP)
        } else if resv || result != 0 || size == 0 {
            neg(LxError::EINVAL)
        } else {
            UserInPtr::<u8>::from(data)
                .read_array(size)
                .map(|v| buf[..size].copy_from_slice(&v))?;
            match op {
                0 => {
                    // `struct io_uring_query_opcode`.
                    buf[0..4].copy_from_slice(&(op::LAST as u32 + 1).to_ne_bytes());
                    buf[4..8].copy_from_slice(&REGISTER_LAST.to_ne_bytes());
                    buf[8..16].copy_from_slice(&(FEATURES as u64).to_ne_bytes());
                    buf[16..24].copy_from_slice(&(SETUP_FLAGS as u64).to_ne_bytes());
                    buf[24..32].copy_from_slice(&(ENTER_FLAGS as u64).to_ne_bytes());
                    buf[32..40].copy_from_slice(&(IOSQE_ALL as u64).to_ne_bytes());
                    buf[40..44].copy_from_slice(&3u32.to_ne_bytes());
                    buf[44..48].fill(0);
                    48
                }
                // `IO_URING_QUERY_ZCRX`: no zero-copy receive here.
                1 => neg(LxError::EOPNOTSUPP),
                _ => {
                    // `struct io_uring_query_scq`: the rings' header ends
                    // where the CQEs start, on a cache line.
                    buf[..16].fill(0);
                    buf[0..8]
                        .copy_from_slice(&(linux_object::fs::io_uring::CQES as u64).to_ne_bytes());
                    buf[8..16].copy_from_slice(&64u64.to_ne_bytes());
                    16
                }
            }
        };
        let out_size = if ret >= 0 {
            let w = size.min(ret as usize);
            UserOutPtr::<u8>::from(data).write_array(&buf[..w])?;
            w as u32
        } else {
            usize_
        };
        let mut hdr = raw;
        hdr[20..24].copy_from_slice(&out_size.to_ne_bytes());
        hdr[24..28].copy_from_slice(&(if ret >= 0 { 0 } else { ret }).to_ne_bytes());
        UserOutPtr::<[u8; 40]>::from(at).write(hdr)?;
        at = next as usize;
        n += 1;
        if n >= MAX_QUERY_ENTRIES {
            return Err(LxError::ERANGE);
        }
    }
    Ok(0)
}

fn probe(arg: usize, nr: u32) -> SysResult {
    let nr = nr.min(256) as usize;
    let size = 16 + nr * 8;
    let cur = UserInPtr::<u8>::from(arg).read_array(size)?;
    if cur.iter().any(|&b| b != 0) {
        return Err(LxError::EINVAL);
    }
    let mut out = vec![0u8; size];
    out[0] = op::LAST;
    let ops = nr.min(op::LAST as usize + 1);
    out[1] = ops as u8;
    for i in 0..ops {
        let at = 16 + i * 8;
        out[at] = i as u8;
        if supported(i as u8) {
            out[at + 2] = 1;
        }
    }
    UserOutPtr::<u8>::from(arg).write_array(&out)?;
    Ok(0)
}

fn register_restrictions(ring: &Arc<Ring>, arg: usize, nr: u32) -> SysResult {
    if ring.enabled.load(Ordering::Acquire) {
        return Err(LxError::EBADFD);
    }
    let mut slot = ring.restrictions.lock();
    if slot.is_some() {
        return Err(LxError::EBUSY);
    }
    // None at all is allowed: then nothing is (`io_parse_restrictions`).
    if arg == 0 || nr > 256 {
        return Err(LxError::EINVAL);
    }
    let raw = if nr == 0 {
        Vec::new()
    } else {
        UserInPtr::<[u64; 2]>::from(arg).read_array(nr as usize)?
    };
    let mut r = Restrictions::default();
    for w in raw {
        let opcode = w[0] as u16;
        let v = (w[0] >> 16) as u8;
        match opcode {
            0 => r.register_op[v as usize] = true,
            1 => r.sqe_op[v as usize] = true,
            2 => r.sqe_flags_allowed = v,
            3 => r.sqe_flags_required = v,
            _ => return Err(LxError::EINVAL),
        }
    }
    *slot = Some(r);
    Ok(0)
}

/// Takes a [`Ring::watch`] away when it goes.
struct Unwatch(Arc<Ring>, u64);

/// A request's work on the worker: once polled the first time, it is in
/// place ([`Inflight::arm`]).
struct Armed<F>(F, Arc<Inflight>);

impl<F: Future + Unpin> Future for Armed<F> {
    type Output = F::Output;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let r = Pin::new(&mut self.0).poll(cx);
        self.1.arm();
        r
    }
}

/// The submitter of a `SINGLE_ISSUER` ring is the thread that made it, or
/// for one made disabled the one that enabled it.
fn claim_submitter(ring: &Ring, tid: u64) {
    if ring.flags & IORING_SETUP_SINGLE_ISSUER != 0 && ring.flags & IORING_SETUP_SQPOLL == 0 {
        let _ = ring
            .submitter
            .compare_exchange(0, tid, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// A request with a registered personality: its credentials are the
/// thread's only while its own code runs, each time it is polled, so the
/// other requests the same worker runs in between keep theirs.
struct WithCreds<'a, F> {
    proc: &'a LinuxProcess,
    tid: u64,
    creds: linux_object::process::SavedCreds,
    work: Pin<Box<F>>,
}

impl<F: Future> Future for WithCreds<'_, F> {
    type Output = F::Output;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let this = self.get_mut();
        let old = this.proc.override_creds(this.tid, &this.creds);
        let r = this.work.as_mut().poll(cx);
        this.proc.revert_creds(this.tid, old);
        r
    }
}

/// For a single-shot `POLL_ADD` of a ring: a watcher on that ring that
/// completes the poll as soon as the ring posts what it waits for.
fn watch_ring(ring: &Arc<Ring>, req: &Req) -> Option<Unwatch> {
    let sqe = req.sqe;
    if req.op() != op::POLL_ADD || req.fail.is_some() || sqe.len() & IORING_POLL_ADD_MULTI != 0 {
        return None;
    }
    let file = req.file.clone()?;
    let inf = req.inflight.clone()?;
    let target = file.clone().downcast_arc::<IoUring>().ok()?;
    let dest = ring.clone();
    let ev = poll_events(sqe.op_flags());
    let id = target.ring.watch(Arc::new(move || {
        if inf.is_cancelled().is_some() {
            return true;
        }
        let r = ready_now(&file, ev);
        if r.is_empty() {
            return false;
        }
        if inf.cancel(POSTED) {
            dest.post(
                Cqe {
                    user_data: inf.user_data.load(Ordering::Acquire),
                    res: r.bits() as i32,
                    flags: 0,
                    big: [0; 2],
                },
                false,
                true,
            );
        }
        true
    }));
    Some(Unwatch(target.ring.clone(), id))
}

impl Drop for Unwatch {
    fn drop(&mut self) {
        self.0.unwatch(self.1);
    }
}

/// Whether a completion lets the link go on (`req_set_fail` not called):
/// an error stops it, so does a short read or write, and a timeout's
/// `-ETIME` unless it asked to count as a success.
fn link_ok(req: &Req, res: i32) -> bool {
    if res == POSTED {
        return true;
    }
    let sqe = &req.sqe;
    match sqe.opcode() {
        op::READ | op::WRITE | op::READ_FIXED | op::WRITE_FIXED => {
            if sqe.flags() & IOSQE_BUFFER_SELECT != 0 {
                return res >= 0;
            }
            res >= 0 && res as u32 == sqe.len()
        }
        op::READV | op::WRITEV => {
            if res < 0 {
                return false;
            }
            let n = sqe.len() as usize;
            match UserInPtr::<[u64; 2]>::from(sqe.addr() as usize).read_array(n) {
                Ok(v) => v.iter().map(|x| x[1]).sum::<u64>() == res as u64,
                Err(_) => true,
            }
        }
        op::TIMEOUT => {
            res >= 0
                || (res == neg(LxError::ETIME)
                    && sqe.op_flags() & IORING_TIMEOUT_ETIME_SUCCESS != 0)
        }
        op::SEND | op::RECV => {
            if res < 0 {
                return false;
            }
            let waitall = sqe.op_flags() as usize & MSG_WAITALL != 0;
            !waitall || res as u32 >= sqe.len()
        }
        _ => res >= 0,
    }
}

/// Post `req`'s completion (none for a successful `IOSQE_CQE_SKIP_SUCCESS`
/// one or a silent cancellation) and take it off the in-flight table.
fn complete(ring: &Arc<Ring>, req: &Req, res: i32, cflags: u32, async_: bool) {
    if let Some(inf) = &req.inflight {
        inf.arm();
    }
    let skip = res == SILENT
        || res == POSTED
        || (res >= 0 && req.sqe.flags() & IOSQE_CQE_SKIP_SUCCESS != 0)
        || ring.closed.load(Ordering::Acquire);
    if !skip {
        let extra = *req.big.lock();
        let big = extra.unwrap_or([0; 2]);
        let cflags = if extra.is_some() && ring.flags & IORING_SETUP_CQE_MIXED != 0 {
            cflags | IORING_CQE_F_32
        } else {
            cflags
        };
        // A TIMEOUT that fires or whose count is met is not counted by
        // other counting timeouts (`io_timeout_fn` and `io_kill_timeout`
        // bump `cq_timeouts`); one removed is, and so is a linked timeout's
        // -ETIME (`io_link_timeout_fn` leaves `cq_timeouts` alone).
        let timeout = req.op() == op::TIMEOUT && (res == neg(LxError::ETIME) || res == 0);
        ring.post(
            Cqe {
                user_data: req.user_data(),
                res,
                flags: cflags,
                big,
            },
            timeout,
            async_,
        );
    }
    if let Some(nres) = req.notif.lock().take() {
        if res != SILENT && !ring.closed.load(Ordering::Acquire) {
            ring.post(
                Cqe {
                    user_data: req.user_data(),
                    res: nres,
                    flags: IORING_CQE_F_NOTIF,
                    big: [0; 2],
                },
                false,
                async_,
            );
        }
    }
    done_inflight(ring, req);
}

fn done_inflight(ring: &Arc<Ring>, req: &Req) {
    if let Some(inf) = &req.inflight {
        inf.arm();
        ring.remove_inflight(req.seq);
    }
}

/// What follows a failed link completes with `-ECANCELED`.
fn cancel_rest(ring: &Arc<Ring>, chain: Chain, async_: bool) {
    cancel_rest_quiet(ring, chain, async_, false)
}

/// [`cancel_rest`]; with `quiet` (the failed request asked for
/// `IOSQE_CQE_SKIP_SUCCESS`: `REQ_F_SKIP_LINK_CQES`), the cancelled ones
/// post nothing.
fn cancel_rest_quiet(ring: &Arc<Ring>, chain: Chain, async_: bool, quiet: bool) {
    for l in chain.links {
        // One that failed its own preparation reports that (`io_fail_links`).
        let res = if quiet {
            SILENT
        } else {
            l.req.fail.unwrap_or(neg(LxError::ECANCELED))
        };
        complete(ring, &l.req, res, 0, async_);
        if let Some(t) = &l.timeout {
            let r = if quiet {
                SILENT
            } else {
                neg(LxError::ECANCELED)
            };
            complete(ring, t, r, 0, async_);
        }
    }
}

/// What a linked timeout completes with when its request finished first
/// (`io_disarm_linked_timeout`): `-ECANCELED`, posted unless it asked for
/// `IOSQE_CQE_SKIP_SUCCESS`.
fn disarmed(t: &Req) -> i32 {
    if t.sqe.flags() & IOSQE_CQE_SKIP_SUCCESS != 0 {
        SILENT
    } else {
        neg(LxError::ECANCELED)
    }
}

/// Every request of `chain` completes with `res` (no worker to run them).
fn fail_chain(ring: &Arc<Ring>, chain: Chain, res: i32) {
    for l in chain.links {
        complete(ring, &l.req, res, 0, true);
        if let Some(t) = &l.timeout {
            complete(ring, t, neg(LxError::ECANCELED), 0, true);
        }
    }
}

/// Give each request of `chain` its place in the in-flight table, where
/// cancellation finds it.
fn register_chain(ring: &Arc<Ring>, mut chain: Chain, owner: u64) -> Chain {
    for (at, l) in chain.links.iter_mut().enumerate() {
        for r in core::iter::once(&mut l.req).chain(l.timeout.as_mut()) {
            if r.inflight.is_some() {
                continue;
            }
            let sqe = r.sqe;
            // What a vectored request reads its buffers from is the
            // caller's to reuse once it is submitted.
            if matches!(sqe.opcode(), op::READV | op::WRITEV)
                && sqe.flags() & IOSQE_BUFFER_SELECT == 0
                && (1..=1024).contains(&sqe.len())
            {
                if let Ok(v) =
                    UserInPtr::<[u64; 2]>::from(sqe.addr() as usize).read_array(sqe.len() as usize)
                {
                    *r.iovs.lock() = Some(v);
                }
            }
            if matches!(sqe.opcode(), op::SEND | op::SEND_ZC)
                && sqe.off() != 0
                && sqe.ioprio() as u32 & IORING_SEND_VECTORIZED == 0
            {
                if let Ok(sa) =
                    crate::net::read_sockaddr(sqe.off() as usize, sqe.addr_len() as usize)
                {
                    *r.dest.lock() = Some((sa, sqe.addr_len() as usize));
                }
            }
            // A plain TIMEOUT at the head of its chain is armed at its
            // submission: its deadline counts from then.
            let tflags = sqe.op_flags();
            let deadline = if at == 0
                && sqe.opcode() == op::TIMEOUT
                && sqe.off() == 0
                && tflags & IORING_TIMEOUT_MULTISHOT == 0
            {
                timeout_arg(&sqe).map_or(0, |ts| {
                    let d = deadline_of(ts, tflags).as_nanos().min(u64::MAX as u128) as u64;
                    d.max(1)
                })
            } else {
                0
            };
            let fixed = r.sqe.flags() & IOSQE_FIXED_FILE != 0;
            let i = Arc::new(Inflight {
                user_data: AtomicU64::new(r.sqe.user_data()),
                opcode: r.sqe.opcode(),
                fd: if needs_file(r.sqe.opcode()) {
                    r.sqe.fd()
                } else {
                    -1
                },
                fixed,
                cancelled: Default::default(),
                notify: Default::default(),
                update: Mutex::new(None),
                seq: r.seq,
                armed: AtomicBool::new(false),
                owner,
                forced_async: sqe.flags() & IOSQE_ASYNC != 0,
                deadline: AtomicU64::new(deadline),
            });
            ring.add_inflight(r.seq, i.clone());
            r.inflight = Some(i);
        }
    }
    chain
}

/// The requests process `pid` left running on `ring` as it died: each
/// completes with `-ECANCELED` (`io_uring_cancel_generic`), but a plain
/// TIMEOUT, which no task holds, fires as it would have
/// (`io_timeout_fn` runs off a timer).
fn orphan_requests(ring: &Arc<Ring>, pid: u64) {
    let mine: Vec<(u64, Arc<Inflight>)> = ring
        .inflight
        .lock()
        .iter()
        .filter(|(_, i)| i.owner == pid)
        .map(|(s, i)| (*s, i.clone()))
        .collect();
    for (seq, inf) in mine {
        ring.remove_inflight(seq);
        inf.arm();
        let user_data = inf.user_data.load(Ordering::Acquire);
        let cancelled = inf.is_cancelled();
        if matches!(cancelled, Some(SILENT) | Some(POSTED)) {
            continue;
        }
        let deadline = inf.deadline.load(Ordering::Acquire);
        if cancelled.is_none() && inf.opcode == op::TIMEOUT && deadline != 0 {
            let ring = ring.clone();
            kernel_hal::thread::spawn(async move {
                kernel_hal::thread::sleep_until(Duration::from_nanos(deadline)).await;
                if ring.closed.load(Ordering::Acquire) {
                    return;
                }
                let cqe = Cqe {
                    user_data,
                    res: neg(LxError::ETIME),
                    flags: 0,
                    big: [0; 2],
                };
                ring.post(cqe, true, true);
            });
            continue;
        }
        let cqe = Cqe {
            user_data,
            res: cancelled.unwrap_or(neg(LxError::ECANCELED)),
            flags: 0,
            big: [0; 2],
        };
        ring.post(cqe, false, true);
    }
}

/// The body of a worker thread.
fn worker_main(thread: CurrentThread) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
    Box::pin(async move {
        kernel_hal::thread::set_current_thread(Some(thread.inner()));
        let start = STARTS.lock().remove(&thread.id());
        if let Some(s) = start {
            if s.sqpoll {
                sqpoll_loop(&thread, s).await;
            } else {
                worker_loop(&thread, s).await;
            }
        }
        WORKER_COUNT.fetch_sub(1, Ordering::Relaxed);
        IO_THREADS.lock().remove(&thread.id());
        thread.release_robust_locks();
        kernel_hal::thread::set_current_thread(None);
    })
}

/// Whether the thread is to stop: it is dying, or every other thread of its
/// process has gone (a worker does not keep a process alive).
fn worker_should_stop(thread: &CurrentThread, ring: &Ring) -> bool {
    use zircon_object::task::ThreadState;
    if matches!(thread.state(), ThreadState::Dying | ThreadState::Dead)
        || thread.proc().has_exited()
        || ring.closed.load(Ordering::Acquire)
    {
        return true;
    }
    let me = thread.id();
    let tids = thread.proc().thread_ids();
    let io = IO_THREADS.lock();
    tids.iter().all(|t| *t == me || io.contains(t))
}

/// Whether thread `koid` is one of the kernel's io threads (an io_uring
/// worker or SQPOLL thread).
pub(crate) fn is_io_thread(koid: KoID) -> bool {
    IO_THREADS.lock().contains(&koid)
}

/// Whether an io thread has a stop to make: a `SIGSTOP` queued to it (its
/// mask blocks everything, so no ordinary wait gives way to it) or a stop
/// its tracer asked for.
fn io_stop_pending(thread: &Arc<Thread>) -> bool {
    linux_object::process::ptrace::interrupt_owed(thread)
        || thread
            .try_lock_linux()
            .is_some_and(|lt| lt.signals.contains(linux_object::signal::Signal::SIGSTOP))
}

/// An io thread's interruptible wait: like `interruptible_on`, and it also
/// gives way to a stop the thread owes ([`io_stop_pending`]). `Err` means
/// the caller is to look at its signals with [`io_signals`].
async fn io_wait<F: Future>(thread: &CurrentThread, future: F) -> Result<F::Output, ()> {
    let inner = thread.inner();
    futures::pin_mut!(future);
    let interrupted = async {
        let mut park = linux_object::process::SignalPark::new(&inner);
        loop {
            park.prepare();
            if linux_object::process::check_signals_of(&inner).is_err() || io_stop_pending(&inner) {
                return;
            }
            park.park(None).await;
        }
    };
    futures::pin_mut!(interrupted);
    match select(future, interrupted).await {
        Either::Left((out, _)) => Ok(out),
        Either::Right(_) => Err(()),
    }
}

/// An io thread's wait was cut short: make the stop it owes (Linux's io
/// threads take `SIGSTOP` in `get_signal`, and so stop for their tracer).
/// `true` when the thread is to end.
async fn io_signals(thread: &CurrentThread) -> bool {
    use linux_object::process::ptrace::{self, StopKind};
    use zircon_object::task::ThreadState;
    let inner = thread.inner();
    if matches!(inner.state(), ThreadState::Dying | ThreadState::Dead)
        || inner.proc().has_exited()
        || inner
            .try_lock_linux()
            .is_none_or(|lt| lt.signals.contains(linux_object::signal::Signal::SIGKILL))
    {
        return true;
    }
    let stop = {
        let mut lt = inner.lock_linux();
        let s = lt.signals.contains(linux_object::signal::Signal::SIGSTOP);
        lt.signals.remove(linux_object::signal::Signal::SIGSTOP);
        s
    };
    let Some(t) = ptrace::tracee_of(&inner) else {
        // Not traced: a stop is the process's job stop, which its other
        // threads make; an interrupt with no tracer is nothing to wait on.
        return false;
    };
    let kind = if stop {
        let info = linux_object::signal::SigInfo::from_user(
            linux_object::signal::Signal::SIGSTOP,
            0,
            0,
            linux_object::signal::SignalCode::USER,
        );
        t.state().siginfo = Some(info);
        Some(StopKind::Signal(
            linux_object::signal::Signal::SIGSTOP as u8,
        ))
    } else {
        ptrace::owed_interrupt(&t)
    };
    if let Some(kind) = kind {
        let _ = ptrace::stop(&inner, &t, kind).await;
    } else {
        // An interrupt that is no longer owed: do not spin on it.
        t.state().interrupt = false;
    }
    false
}

async fn worker_loop(thread: &CurrentThread, s: Start) {
    let ring = s.ring;
    let w = s.worker;
    let mut running: FuturesUnordered<Pin<Box<dyn Future<Output = ()> + Send + '_>>> =
        FuturesUnordered::new();
    let mut idle_since = kernel_hal::timer::timer_now();
    // Its process is going: what it ran is done for.
    let mut stopping = false;
    loop {
        let seen = w.notify.gen();
        let jobs: Vec<Job> = w.queue.lock().drain(..).collect();
        for job in jobs {
            let Ok(work) = job.downcast::<Work>() else {
                continue;
            };
            let ring = ring.clone();
            let w2 = w.clone();
            let thread_fn = s.thread_fn;
            let entry = s.syscall_entry;
            running.push(Box::pin(async move {
                let mut sc = Syscall {
                    thread,
                    thread_fn,
                    syscall_entry: entry,
                };
                match *work {
                    Work::Chain(c) => sc.run_chain_async(&ring, c).await,
                    Work::Drain => drain_pump(&ring, &w2).await,
                }
            }));
        }
        if worker_should_stop(thread, &ring) {
            stopping = true;
            break;
        }
        let now = kernel_hal::timer::timer_now();
        if running.is_empty() {
            if now >= idle_since + WORKER_IDLE {
                let q = w.queue.lock();
                if q.is_empty() {
                    w.alive.store(false, Ordering::Release);
                    drop(q);
                    break;
                }
                continue;
            }
        } else {
            idle_since = now;
        }
        let tick = kernel_hal::thread::sleep_until(now + WORKER_IDLE);
        futures::pin_mut!(tick);
        let wake = select(w.notify.changed(seen), tick);
        // An empty FuturesUnordered is ready at once (None): waiting on it
        // would spin, and each turn arms another timer.
        let r = if running.is_empty() {
            io_wait(thread, wake).await.map(|_| ())
        } else {
            let next = running.next();
            io_wait(thread, select(next, wake)).await.map(|_| ())
        };
        if r.is_err() && io_signals(thread).await {
            stopping = true;
            break;
        }
        if running.is_empty() {
            idle_since = kernel_hal::timer::timer_now();
        }
    }
    drop(running);
    if stopping && !ring.closed.load(Ordering::Acquire) {
        orphan_requests(&ring, thread.proc().id());
    }
    if w.alive.swap(false, Ordering::AcqRel) {
        // Died with work queued: it fails.
        let jobs: Vec<Job> = w.queue.lock().drain(..).collect();
        for j in jobs {
            if let Ok(work) = j.downcast::<Work>() {
                if let Work::Chain(c) = *work {
                    fail_chain(&ring, c, neg(LxError::ECANCELED));
                }
            }
        }
    }
}

/// Start what waits behind a drain once everything submitted before it has
/// completed, in order (`io_queue_deferred`).
async fn drain_pump(ring: &Arc<Ring>, w: &Arc<Worker>) {
    static PUMPING: AtomicBool = AtomicBool::new(false);
    let _ = &PUMPING;
    loop {
        let seen = ring.posted.gen();
        let next = {
            let mut d = ring.drain.lock();
            let Some(front) = d.front() else {
                return;
            };
            let ready = match front.downcast_ref::<Work>() {
                Some(Work::Chain(c)) => !c.drains() || !ring.older_inflight(c.first_seq()),
                _ => true,
            };
            if ready {
                d.pop_front()
            } else {
                None
            }
        };
        match next {
            Some(job) => {
                w.queue.lock().push_back(job);
                w.notify.notify();
            }
            None => {
                if ring.closed.load(Ordering::Acquire) {
                    return;
                }
                ring.posted.changed(seen).await;
            }
        }
    }
}

/// The SQPOLL thread: submits what the process puts in the SQ without a
/// syscall, and sleeps with `IORING_SQ_NEED_WAKEUP` set after `sq_thread_idle`
/// with nothing to do.
async fn sqpoll_loop(thread: &CurrentThread, s: Start) {
    let ring = s.ring;
    let mut sc = Syscall {
        thread,
        thread_fn: s.thread_fn,
        syscall_entry: s.syscall_entry,
    };
    let idle = Duration::from_millis(s_idle(&ring));
    let mut last_work = kernel_hal::timer::timer_now();
    loop {
        use zircon_object::task::ThreadState;
        if matches!(thread.state(), ThreadState::Dying | ThreadState::Dead)
            || thread.proc().has_exited()
            || ring.closed.load(Ordering::Acquire)
            || worker_should_stop(thread, &ring)
        {
            break;
        }
        let seen = ring.sq_moved.gen();
        if ring.enabled.load(Ordering::Acquire) && ring.sq_pending() > 0 {
            let n = ring.sq_pending();
            ring.sq_busy.store(true, Ordering::Release);
            sc.submit(&ring, n).await;
            ring.sq_busy.store(false, Ordering::Release);
            ring.sq_moved.notify();
            last_work = kernel_hal::timer::timer_now();
            continue;
        }
        let now = kernel_hal::timer::timer_now();
        if now < last_work + idle {
            // Spin briefly, as the SQPOLL thread polls: a short sleep.
            let sleep = kernel_hal::thread::sleep_until(now + Duration::from_micros(200));
            futures::pin_mut!(sleep);
            let r = io_wait(thread, select(ring.sq_moved.changed(seen), sleep)).await;
            if r.is_err() && io_signals(thread).await {
                break;
            }
            continue;
        }
        ring.sq_flags(IORING_SQ_NEED_WAKEUP, 0);
        if ring.sq_pending() > 0 {
            ring.sq_flags(0, IORING_SQ_NEED_WAKEUP);
            continue;
        }
        let tick = kernel_hal::thread::sleep_until(now + Duration::from_millis(1000));
        futures::pin_mut!(tick);
        let r = io_wait(thread, select(ring.sq_moved.changed(seen), tick)).await;
        ring.sq_flags(0, IORING_SQ_NEED_WAKEUP);
        if r.is_err() && io_signals(thread).await {
            break;
        }
        last_work = kernel_hal::timer::timer_now();
    }
    *ring.sqpoll.lock() = None;
    ring.posted.notify();
}

fn s_idle(ring: &Ring) -> u64 {
    ring.sq_thread_idle_ms as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_round_up_and_the_cq_is_twice_the_sq() {
        let p = IoUringParams::default();
        assert_eq!(ring_sizes(1, &p), Ok((1, 2)));
        assert_eq!(ring_sizes(5, &p), Ok((8, 16)));
        assert_eq!(ring_sizes(0, &p), Err(LxError::EINVAL));
        assert_eq!(ring_sizes(IORING_MAX_ENTRIES + 1, &p), Err(LxError::EINVAL));
        let clamp = IoUringParams {
            flags: IORING_SETUP_CLAMP,
            ..Default::default()
        };
        assert_eq!(
            ring_sizes(u32::MAX, &clamp),
            Ok((IORING_MAX_ENTRIES, 2 * IORING_MAX_ENTRIES))
        );
        let cq = IoUringParams {
            flags: IORING_SETUP_CQSIZE,
            cq_entries: 100,
            ..Default::default()
        };
        assert_eq!(ring_sizes(8, &cq), Ok((8, 128)));
        let small = IoUringParams {
            flags: IORING_SETUP_CQSIZE,
            cq_entries: 4,
            ..Default::default()
        };
        assert_eq!(ring_sizes(8, &small), Err(LxError::EINVAL));
    }

    #[test]
    fn the_probe_knows_the_opcodes_carried_out() {
        assert!(supported(op::NOP) && supported(op::READV) && supported(op::SOCKET));
        assert!(!supported(46) && !supported(47) && !supported(200));
        assert!(supported(op::LAST));
    }
}
