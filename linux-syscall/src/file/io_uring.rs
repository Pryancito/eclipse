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

mod bpf_filter;
mod bufs;
mod register;
mod waitid;
mod worker;
use bufs::*;
use register::*;
pub(crate) use worker::is_io_thread;
use worker::*;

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
    pub const FUTEX_WAITV: u8 = 53;
    pub const FIXED_FD_INSTALL: u8 = 54;
    pub const FTRUNCATE: u8 = 55;
    pub const BIND: u8 = 56;
    pub const LISTEN: u8 = 57;
    pub const EPOLL_WAIT: u8 = 59;
    pub const READV_FIXED: u8 = 60;
    pub const WRITEV_FIXED: u8 = 61;
    pub const PIPE: u8 = 62;
    pub const NOP128: u8 = 63;
    pub const URING_CMD128: u8 = 64;
    pub const COPY_FILE_RANGE: u8 = 65;
    /// The highest opcode `IORING_REGISTER_PROBE` describes.
    pub const LAST: u8 = COPY_FILE_RANGE;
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
            | op::FUTEX_WAITV
            | 54..=57
            | op::EPOLL_WAIT
            | op::READV_FIXED
            | op::WRITEV_FIXED
            | op::PIPE
            | op::NOP128
            | op::URING_CMD128
            | op::COPY_FILE_RANGE
    )
}

/// Whether `opcode` acts on the descriptor in `sqe->fd` (`needs_file`).
fn needs_file(opcode: u8) -> bool {
    use op::*;
    matches!(
        opcode,
        READV
            | URING_CMD128
            | READV_FIXED
            | WRITEV_FIXED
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
            | COPY_FILE_RANGE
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
/// The wait arguments are an entry of the ring's wait region, `arg` its
/// offset there.
const IORING_ENTER_EXT_ARG_REG: u32 = 1 << 6;
const ENTER_FLAGS: u32 = IORING_ENTER_GETEVENTS
    | IORING_ENTER_EXT_ARG_REG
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
        if flags & IORING_SETUP_SQE128 != 0 && flags & IORING_SETUP_SQE_MIXED != 0 {
            return Err(LxError::EINVAL);
        }
        if flags & IORING_SETUP_SQ_REWIND != 0
            && (flags & IORING_SETUP_SQPOLL != 0 || flags & IORING_SETUP_NO_SQARRAY == 0)
        {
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
        // `rings_size`: a mixed ring needs room for a two-slot entry.
        if (flags & IORING_SETUP_SQE_MIXED != 0 && sq < 2)
            || (flags & IORING_SETUP_CQE_MIXED != 0 && cq < 2)
        {
            return Err(LxError::EOVERFLOW);
        }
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
        // `io_ctx_restriction_clone`: the task's restrictions are the ring's.
        if let Some(r) = self.linux_process().io_uring_restrict() {
            let mut r = (*r).clone();
            r.inherited = r.reg_registered;
            *ring.restrictions.lock() = Some(r);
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
        // The descriptor is held for the whole call (`fdget`): a close of
        // it from another thread meanwhile does not end the ring under a
        // waiter, whose completions would be lost.
        let ring = file.ring.clone();
        let _file = file;
        if !ring.enabled.load(Ordering::Acquire) {
            return Err(LxError::EBADFD);
        }
        // The wait's arguments are checked before anything is submitted.
        let wait = if flags & IORING_ENTER_GETEVENTS != 0 {
            Some(self.wait_args(&ring, flags, arg, argsz)?)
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
        ring: &Ring,
        flags: u32,
        arg: usize,
        argsz: usize,
    ) -> LxResult<(Option<Duration>, Option<Duration>, usize, usize)> {
        if flags & IORING_ENTER_EXT_ARG == 0 {
            // `arg` is a signal mask of `argsz` bytes.
            return Ok((None, None, arg, argsz));
        }
        if flags & IORING_ENTER_EXT_ARG_REG != 0 {
            return self.wait_args_reg(ring, flags, arg, argsz);
        }
        if arg == 0 {
            return Ok((None, None, 0, 0));
        }
        // `struct io_uring_getevents_arg`.
        if argsz != 24 {
            return Err(LxError::EINVAL);
        }
        let words = UserInPtr::<[u64; 3]>::from(arg).read()?;
        let ts = match words[2] {
            0 => None,
            t => Some(read_timespec(t)?),
        };
        Ok(Self::wait_of(flags, words[0] as usize, words[1], ts))
    }

    /// `io_get_ext_arg_reg`: the wait arguments at offset `off` of the
    /// ring's wait region, a `struct io_uring_reg_wait` (64 bytes). An
    /// IOPOLL ring takes none (`io_validate_ext_arg`).
    fn wait_args_reg(
        &self,
        ring: &Ring,
        flags: u32,
        off: usize,
        argsz: usize,
    ) -> LxResult<(Option<Duration>, Option<Duration>, usize, usize)> {
        if ring.flags & IORING_SETUP_IOPOLL != 0 || argsz != 64 {
            return Err(LxError::EINVAL);
        }
        let (base, size) = match *ring.param_region.lock() {
            Some((b, s, true)) => (b, s),
            _ => (0, 0),
        };
        if !off.is_multiple_of(8) || off.checked_add(64).is_none_or(|e| e > size) {
            return Err(LxError::EFAULT);
        }
        // ts (16), min_wait_usec, flags, sigmask, sigmask_sz.
        let w = UserInPtr::<[u64; 5]>::from(base + off).read()?;
        let wflags = (w[2] >> 32) as u32;
        if wflags & !1 != 0 {
            return Err(LxError::EINVAL);
        }
        // `IORING_REG_WAIT_TS`: the timespec holds.
        let ts = if wflags & 1 != 0 {
            let (sec, nsec) = (w[0] as i64, w[1] as i64);
            if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
                return Err(LxError::EINVAL);
            }
            Some(Duration::new(sec as u64, nsec as u32))
        } else {
            None
        };
        let words1 = (w[2] & 0xffff_ffff) << 32 | (w[4] & 0xffff_ffff);
        Ok(Self::wait_of(flags, w[3] as usize, words1, ts))
    }

    /// The wait from its parts: the signal mask and, in `words1`, its size
    /// (low half) and `min_wait_usec` (high half); the timeout.
    fn wait_of(
        flags: u32,
        sigmask: usize,
        words1: u64,
        ts: Option<Duration>,
    ) -> (Option<Duration>, Option<Duration>, usize, usize) {
        let sigsz = (words1 & 0xffff_ffff) as usize;
        // `min_wait_usec` (`IORING_FEAT_MIN_TIMEOUT`).
        let min_wait = match words1 >> 32 {
            0 => None,
            us => Some(kernel_hal::timer::timer_now() + Duration::from_micros(us)),
        };
        let deadline = ts.map(|d| {
            if flags & IORING_ENTER_ABS_TIMER != 0 {
                d
            } else {
                kernel_hal::timer::timer_now() + d
            }
        });
        // The min-wait is waited in full even past a shorter timeout
        // (`io_cqring_min_timer_wakeup` arms the timeout after it).
        let deadline = match (deadline, min_wait) {
            (Some(d), Some(m)) => Some(d.max(m)),
            (d, _) => d,
        };
        (deadline, min_wait, sigmask, sigsz)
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
        let _hold =
            (sqes.len() > 1).then(|| HoldWorker::new(ring.worker(self.zircon_process().id())));
        for (at, sqe) in sqes {
            // What a submission returns is SQ slots: a 128-byte entry of a
            // mixed ring is two (`io_submit_sqes`'s `left`).
            let mixed = ring.flags & IORING_SETUP_SQE_MIXED != 0;
            taken += if mixed && linux_object::fs::io_uring::is_128_op(sqe.opcode()) { 2 } else { 1 };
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
        // `io_submit_sqe`: the BPF filters run once the request is
        // prepared, out of the lock: they may read the request's memory.
        let r = self.prep_check(ring, &mut req).and_then(|_| {
            let f = ring
                .restrictions
                .lock()
                .as_ref()
                .and_then(|r| r.bpf.get(req.sqe.opcode() as usize).cloned());
            f.map_or(Ok(()), |f| bpf_filter::run_filters(&f, &req.sqe))
        });
        if let Err(e) = r {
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
        // `io_init_req`: `ioprio` only for the opcodes that read it
        // (`io_issue_def.ioprio`).
        if sqe.ioprio() != 0
            && !matches!(
                opcode,
                op::READV
                    | op::WRITEV
                    | op::READ_FIXED
                    | op::WRITE_FIXED
                    | op::SENDMSG
                    | op::RECVMSG
                    | op::ACCEPT
                    | op::READ
                    | op::WRITE
                    | op::SEND
                    | op::RECV
                    | op::SEND_ZC
                    | op::SENDMSG_ZC
                    | op::READ_MULTISHOT
                    | 60
                    | 61
            )
        {
            return Err(LxError::EINVAL);
        }
        if let Some(r) = ring.restrictions.lock().as_ref() {
            if r.op_registered
                && (ring.enabled.load(Ordering::Acquire) || r.inherited)
                && (!r.sqe_op[opcode as usize]
                    || sqe.flags() & !r.sqe_flags_allowed & !r.sqe_flags_required != 0
                    || sqe.flags() & r.sqe_flags_required != r.sqe_flags_required)
            {
                return Err(LxError::EACCES);
            }
        }
        if sqe.flags() & IOSQE_BUFFER_SELECT != 0
            && !matches!(
                opcode,
                op::READ
                    | op::READV
                    | op::RECV
                    | op::RECVMSG
                    | op::READ_MULTISHOT
                    | op::SEND
                    | op::WAITID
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
                | op::READV_FIXED
                | op::WRITEV_FIXED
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
            if !sqe.is_empty()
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
        let nop_file =
            matches!(opcode, op::NOP | op::NOP128) && sqe.op_flags() & IORING_NOP_FILE != 0;
        if needs_file(opcode) || nop_file {
            let fixed = sqe.flags() & IOSQE_FIXED_FILE != 0
                || (nop_file && sqe.op_flags() & IORING_NOP_FIXED_FILE != 0);
            req.lazy = Some((sqe.fd(), fixed));
        } else if sqe.flags() & IOSQE_FIXED_FILE != 0
            && !matches!(opcode, op::CLOSE | op::NOP | op::NOP128)
            && sqe.fd() >= 0
        {
            // `needs_file` is false: the flag is refused for such an op only
            // where Linux refuses it.
        }
        if matches!(
            opcode,
            op::READ_FIXED | op::WRITE_FIXED | op::READV_FIXED | op::WRITEV_FIXED
        ) {
            if let Some(t) = ring.hold_tag(&ring.buf_tags, sqe.buf_index() as usize) {
                req.holds.push(t);
            }
        }
        if matches!(opcode, op::SPLICE | op::TEE | op::COPY_FILE_RANGE) {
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
                if matches!(l.req.op(), op::FUTEX_WAIT | op::FUTEX_WAITV) {
                    arm = l.req.inflight.clone();
                }
            }
            self.hand_to_worker(ring, Work::Chain(rest));
            // A futex wait checks the word when it is submitted, so a wake
            // submitted after it finds it waiting: the submission returns
            // once the worker has it queued on the futex.
            if let Some(inf) = arm {
                // The worker has to take it now, held submission or not.
                let w = ring.worker(self.zircon_process().id());
                let held = w.hold.swap(0, Ordering::AcqRel);
                w.notify.notify();
                let _back = Rehold(w, held);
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
            let pid = self.zircon_process().id();
            let work = Armed(self.run_one(ring, req, false), inf.clone());
            futures::pin_mut!(work);
            let stop = cancelled(&inf);
            futures::pin_mut!(stop);
            return match select(work, stop).await {
                Either::Left((Issued::Done(r, f), _)) => (r, f),
                Either::Left((Issued::WouldBlock, _)) => (neg(LxError::EAGAIN), 0),
                Either::Right((r, work)) => {
                    // A cancelled futex wait leaves its futex from task work
                    // (`io_futex_complete`): a wake later in the same
                    // submission still finds it. Kept queued until the
                    // submission lets the worker go.
                    if matches!(req.op(), op::FUTEX_WAIT | op::FUTEX_WAITV) {
                        let w = ring.worker(pid);
                        loop {
                            let seen = w.notify.gen();
                            if w.hold.load(Ordering::Acquire) == 0 {
                                break;
                            }
                            w.notify.changed(seen).await;
                        }
                    }
                    drop(work);
                    (r, 0)
                }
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
        // `IORING_LINK_TIMEOUT_UPDATE` moves the deadline, before the
        // request reached the worker or while it waits here
        // (`io_linked_timeout_update`).
        let expire = async {
            let (mut deadline, mut tflags) = (deadline, t.sqe.op_flags());
            loop {
                let seen = tinf.notify.gen();
                if let Some(r) = tinf.is_cancelled() {
                    return Some(r);
                }
                if let Some(u) = tinf.update.lock().take() {
                    tflags = (tflags & !(IORING_TIMEOUT_ABS | IORING_TIMEOUT_CLOCK_MASK))
                        | u[2] as u32;
                    deadline = deadline_of(Duration::new(u[0], u[1] as u32), tflags);
                }
                if kernel_hal::timer::timer_now() >= deadline {
                    return None;
                }
                let sleep = kernel_hal::thread::sleep_until(deadline);
                futures::pin_mut!(sleep);
                if let Either::Left(_) = select(sleep, tinf.notify.changed(seen)).await {
                    return None;
                }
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
            op::TIMEOUT | op::WAITID | op::FUTEX_WAIT | op::FUTEX_WAITV | op::READ_MULTISHOT => {
                return true
            }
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
            op::READ
            | op::READV
            | op::READ_FIXED
            | op::READV_FIXED
            | op::RECV
            | op::RECVMSG
            | op::ACCEPT => PollEvents::IN,
            op::WRITE
            | op::WRITEV
            | op::WRITEV_FIXED
            | op::WRITE_FIXED
            | op::SEND
            | op::SENDMSG
            | op::SEND_ZC
            | op::SENDMSG_ZC => PollEvents::OUT,
            // A blocking connect waits on the worker. A non-blocking one is
            // tried here: `EAGAIN` (a full unix backlog) is its answer, and
            // `EINPROGRESS` goes on to poll on the worker (`io_connect`).
            op::CONNECT => return !file.flags().non_block(),
            // `io_splice_prep`, `io_tee_prep`: always on io-wq
            // (`REQ_F_FORCE_ASYNC`).
            op::SPLICE | op::TEE | op::COPY_FILE_RANGE => return true,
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
                    || !sqe.is_empty()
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
            op::NOP | op::NOP128 => {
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
            op::READV_FIXED | op::WRITEV_FIXED => {
                // `io_import_reg_vec`: every segment inside the registered
                // buffer, which `IOSQE_BUFFER_SELECT` has no part in.
                if sqe.flags() & IOSQE_BUFFER_SELECT != 0 {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                let v = match req.iovs.lock().clone() {
                    Some(v) => v,
                    None => match read_iovs(addr, len) {
                        Ok(v) => v,
                        Err(e) => return Issued::Done(neg(e), 0),
                    },
                };
                if let Err(e) = fixed_iovs(ring, sqe.buf_index(), &v) {
                    return Issued::Done(neg(e), 0);
                }
                let write = sqe.opcode() == op::WRITEV_FIXED;
                done(
                    self.rw_iovs_kernel(fdn(), &v, off, opf as usize, write)
                        .await,
                )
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
                        fixed_range(ring, sqe.buf_index(), addr, len)
                    } else if sqe.opcode() == op::SENDMSG_ZC {
                        // The `msghdr`'s iov, each segment in the buffer.
                        UserInPtr::<[u64; 2]>::from(addr + 16)
                            .read()
                            .map_err(LxError::from)
                            .and_then(|h| read_iovs(h[0] as usize, h[1] as usize))
                            .and_then(|v| fixed_iovs(ring, sqe.buf_index(), &v))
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
            op::URING_CMD | op::URING_CMD128 => self.socket_cmd(req, fdu()),
            op::CONNECT => {
                // Started in the submitter: what is left is to wait for it.
                let started = req.done_io.load(Ordering::Acquire) == 1;
                let r = if started {
                    Err(LxError::EINPROGRESS)
                } else {
                    self.sys_connect(fdu(), addr.into(), addr2).await
                };
                if r == Err(LxError::EINPROGRESS) && inline {
                    req.done_io.store(1, Ordering::Release);
                    return Issued::WouldBlock;
                }
                // A non-blocking socket's connect in progress completes when
                // it is writable, with its outcome (`io_connect`'s
                // `in_progress`: `sock_error`).
                if r == Err(LxError::EINPROGRESS) && !inline {
                    if let Some(f) = req.file.as_ref() {
                        let _ = Ready::new(f, PollEvents::OUT).await;
                        let e = f.as_socket().map(|s| s.take_so_error()).unwrap_or(0);
                        return Issued::Done(-e.abs(), 0);
                    }
                }
                done(r)
            }
            // `io_bind_prep`, `io_listen_prep`: fields neither uses.
            op::BIND if len != 0 || sqe.buf_index() != 0 || opf != 0 || sqe.splice_fd_in() != 0 => {
                Issued::Done(neg(LxError::EINVAL), 0)
            }
            op::LISTEN
                if addr != 0
                    || addr2 != 0
                    || sqe.buf_index() != 0
                    || opf != 0
                    || sqe.splice_fd_in() != 0 =>
            {
                Issued::Done(neg(LxError::EINVAL), 0)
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
            op::COPY_FILE_RANGE => {
                // `off_in` in `addr`, `off_out` in `off`, `fd_in` in
                // `splice_fd_in`; no flag but the fixed `fd_in`, and both
                // offsets explicit.
                if opf & !SPLICE_F_FD_IN_FIXED != 0
                    || sqe.addr3() != 0
                    || sqe.pad2() != 0
                    || sqe.buf_index() != 0
                    || addr as i64 == -1
                    || addr2 as i64 == -1
                {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                let fin = req.file_in.clone().unwrap();
                let fout = req.file.clone().unwrap();
                // Hashed by the file it writes (`io_wq_hash_work`): a second
                // copy into the same file waits, cancellable, for the first.
                let _turn = HashTurn::take(ring, Arc::as_ptr(&fout) as *const u8 as usize).await;
                let inf = req.inflight.clone().unwrap();
                if let Some(r) = inf.is_cancelled() {
                    return Issued::Done(r, 0);
                }
                inf.running.store(true, Ordering::Release);
                // In pieces, so that a cancel stops it with what it copied
                // (a short count), as a signal stops Linux's.
                const PIECE: usize = 1 << 20;
                let max_rw = i32::MAX as usize & !(kernel_hal::PAGE_SIZE - 1);
                let total = len.min(max_rw);
                let mut moved = 0usize;
                loop {
                    let r = self
                        .copy_file_range_with(
                            &fin,
                            &mut UserInOutPtr::from(0usize),
                            Some(addr as u64 + moved as u64),
                            &fout,
                            &mut UserInOutPtr::from(0usize),
                            Some(addr2 as u64 + moved as u64),
                            (total - moved).min(PIECE),
                            0,
                        )
                        .await;
                    let n = match r {
                        Ok(n) => n,
                        Err(e) if moved == 0 => return Issued::Done(neg(e), 0),
                        Err(_) => break,
                    };
                    moved += n;
                    if n < PIECE || moved >= total || inf.is_cancelled().is_some() {
                        break;
                    }
                    kernel_hal::thread::yield_now().await;
                }
                Issued::Done(moved as i32, 0)
            }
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
            op::WAITID => self.issue_waitid(ring, req).await,
            op::FUTEX_WAITV => {
                // `struct futex_waitv` array at `addr`, `len` of them; no
                // `futex_flags`. Completes with the index of the one woken.
                let nr = len;
                if opf != 0 || nr == 0 || nr > 128 || addr2 != 0 || sqe.buf_index() != 0 {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                let v = match UserInPtr::<[u64; 3]>::from(addr).read_array(nr) {
                    Ok(v) => v,
                    Err(e) => return Issued::Done(neg(e.into()), 0),
                };
                let mut waits = Vec::with_capacity(nr);
                for w in v.iter() {
                    let (val, uaddr, f2) = (w[0], w[1] as usize, w[2] as u32);
                    if f2 & !(3 | 128) != 0 || f2 & 3 != 2 || w[2] >> 32 != 0 || val >> 32 != 0 {
                        return Issued::Done(neg(LxError::EINVAL), 0);
                    }
                    let private = if f2 & 128 != 0 { 128 } else { 0 };
                    let mask = zircon_object::signal::FUTEX_MATCH_ANY;
                    waits.push(Box::pin(self.sys_futex(
                        uaddr,
                        9 | private,
                        val as u32,
                        0,
                        0,
                        mask,
                    )));
                }
                let (r, i, _) = futures::future::select_all(waits).await;
                done(r.map(|_| i))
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
                } else if addr2 as u32 == 0 {
                    // `FLAGS_STRICT`: a wake of none wakes none, where
                    // futex(2) would wake one.
                    Ok(0)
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
        if n == usize::MAX {
            return Ok(1);
        }
        if n == usize::MAX - 1 {
            return Err(LxError::EALREADY);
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
        if let Some(r) = self.linux_process().io_uring_restrict() {
            if let Some(f) = r.bpf.get(sqe.opcode() as usize) {
                bpf_filter::run_filters(f, &sqe)?;
            }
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
        !(by_data && i.user_data.load(Ordering::Acquire) != self.user_data)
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
            if !key.all() && i.running.load(Ordering::Acquire) {
                // `io_wq_cancel_cb` on running work: told to stop, not
                // taken off.
                return usize::MAX - 1;
            }
            if !key.all() && matches!(i.opcode, op::WAITID | op::FUTEX_WAIT | op::FUTEX_WAITV) {
                // `io_waitid_cancel` and `io_futex_cancel` answer with the
                // number they took off (`io_cancel_remove`), where other
                // cancels answer 0.
                return usize::MAX;
            }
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
    if sqe.buf_index() != 0 || !sqe.is_empty() || sqe.splice_fd_in() != 0 {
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
        // liburing's `io_uring_prep_timeout_update` always sets
        // `IORING_TIMEOUT_UPDATE`; `IORING_LINK_TIMEOUT_UPDATE` beside it
        // makes it the update of a linked timeout.
        if flags & !known != 0 || (flags & IORING_TIMEOUT_CLOCK_MASK).count_ones() > 1 {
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
    let ts = read_timespec(sqe.off())?;
    let tflags = flags & (IORING_TIMEOUT_ABS | IORING_TIMEOUT_CLOCK_MASK);
    *i.update.lock() = Some([ts.as_secs(), ts.subsec_nanos() as u64, tflags as u64, 0]);
    i.notify.notify();
    Ok(0)
}

/// The `struct iovec` array of a vectored request (`UIO_MAXIOV` at most).
fn read_iovs(addr: usize, n: usize) -> LxResult<Vec<[u64; 2]>> {
    if n > 1024 {
        return Err(LxError::EINVAL);
    }
    Ok(UserInPtr::<[u64; 2]>::from(addr).read_array(n)?)
}

/// Each segment of `iovs` inside registered buffer `idx`: `-EFAULT` for one
/// that is not, or for a buffer that is not there.
fn fixed_iovs(ring: &Arc<Ring>, idx: u16, iovs: &[[u64; 2]]) -> LxResult<()> {
    if (idx as usize) >= ring.buffers.lock().len() {
        return Err(LxError::EFAULT);
    }
    for v in iovs {
        if v[1] != 0 {
            fixed_range(ring, idx, v[0] as usize, v[1] as usize)?;
        }
    }
    Ok(())
}

/// Holds a worker's queue for one submission ([`Worker::hold`]).
struct HoldWorker(Arc<Worker>);

impl HoldWorker {
    fn new(w: Arc<Worker>) -> Self {
        w.hold.fetch_add(1, Ordering::AcqRel);
        HoldWorker(w)
    }
}

impl Drop for HoldWorker {
    fn drop(&mut self) {
        // Never below zero: a futex wait in the submission let the holds
        // go while it waited for the worker.
        let _ = self
            .0
            .hold
            .try_update(Ordering::AcqRel, Ordering::Acquire, |h| h.checked_sub(1));
        self.0.notify.notify();
    }
}

/// Puts back the holds a futex wait let go ([`HoldWorker`]).
struct Rehold(Arc<Worker>, u32);

impl Drop for Rehold {
    fn drop(&mut self) {
        self.0.hold.fetch_add(self.1, Ordering::AcqRel);
    }
}

/// A hashed request's turn on its file ([`Ring::hashed`]), given back when
/// it goes.
struct HashTurn<'a>(&'a Ring, usize);

impl<'a> HashTurn<'a> {
    async fn take(ring: &'a Ring, key: usize) -> HashTurn<'a> {
        loop {
            let seen = ring.hash_free.gen();
            if ring.hashed.lock().insert(key) {
                return HashTurn(ring, key);
            }
            ring.hash_free.changed(seen).await;
        }
    }
}

impl Drop for HashTurn<'_> {
    fn drop(&mut self) {
        self.0.hashed.lock().remove(&self.1);
        self.0.hash_free.notify();
    }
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
        // `io_copy_file_range`: a short copy fails the link.
        op::COPY_FILE_RANGE => res >= 0 && res as u32 == sqe.len(),
        op::READ | op::WRITE | op::READ_FIXED | op::WRITE_FIXED => {
            if sqe.flags() & IOSQE_BUFFER_SELECT != 0 {
                return res >= 0;
            }
            res >= 0 && res as u32 == sqe.len()
        }
        op::READV | op::WRITEV | op::READV_FIXED | op::WRITEV_FIXED => {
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
        op::SENDMSG | op::RECVMSG => {
            if res < 0 {
                return false;
            }
            if sqe.op_flags() as usize & MSG_WAITALL == 0 {
                return true;
            }
            // `struct msghdr`: `msg_iov` at 16, `msg_iovlen` at 24.
            let hdr = sqe.addr() as usize;
            let iov = UserInPtr::<u64>::from(hdr + 16).read();
            let n = UserInPtr::<u64>::from(hdr + 24).read();
            match (iov, n) {
                (Ok(iov), Ok(n)) if n <= 1024 => {
                    match UserInPtr::<[u64; 2]>::from(iov as usize).read_array(n as usize) {
                        Ok(v) => v.iter().map(|x| x[1]).sum::<u64>() <= res as u64,
                        Err(_) => true,
                    }
                }
                _ => true,
            }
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
            if matches!(
                sqe.opcode(),
                op::READV | op::WRITEV | op::READV_FIXED | op::WRITEV_FIXED
            ) && sqe.flags() & IOSQE_BUFFER_SELECT == 0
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
                running: AtomicBool::new(false),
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

#[cfg(test)]
mod tests;
