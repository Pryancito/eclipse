use super::user_stack::{Patience, Until};
use crate::fs::{FileLike, OpenFlags, PollEvents, PollStatus};
use crate::{
    error::{LxError, LxResult},
    net::{Domain, Endpoint, RecvFlags, Socket, SocketType, SysResult},
    sync::{Event, EventBus},
};
use alloc::{
    boxed::Box,
    collections::VecDeque,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use async_trait::async_trait;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use core::time::Duration;
use lock::Mutex;
use zircon_object::object::*;

pub mod gc;
mod registry;

use registry::REGISTRY;
pub use registry::{BindOwner, MAX_BOUND_PER_UID, MAX_BOUND_PRIVILEGED};

/// Bound on one end's inbound queue: what a peer that never reads can pin
/// in the fixed kernel heap. Linux bounds the same thing by `sk_sndbuf`.
pub const UNIX_STREAM_BUF_MAX: usize = 4 * 1024 * 1024;

const SO_SNDBUF: usize = 7;
const SO_RCVBUF: usize = 8;
const SO_NO_CHECK: usize = 11;
const SO_LINGER: usize = 13;
const SO_RCVLOWAT: usize = 18;
const SO_SNDBUFFORCE: usize = 32;
const SO_RCVBUFFORCE: usize = 33;

/// `net.core.wmem_max` and `net.core.rmem_max`: the most a plain
/// `SO_SNDBUF` or `SO_RCVBUF` asks for counts as.
const SOCK_BUF_MAX: usize = 212_992;
/// `SOCK_MIN_RCVBUF` (`2048 + sizeof(struct sk_buff)`) and
/// `SOCK_MIN_SNDBUF`, twice that: the least either option sets.
const SOCK_MIN_RCVBUF: usize = 2304;
const SOCK_MIN_SNDBUF: usize = 2 * SOCK_MIN_RCVBUF;

/// The `SOL_SOCKET` buffer and mark options as `getsockopt` reads them back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SockBufs {
    /// `sk_sndbuf`: `net.core.wmem_default` until set.
    pub sndbuf: usize,
    /// `sk_rcvbuf`: `net.core.rmem_default` until set.
    pub rcvbuf: usize,
    /// `sk_rcvlowat`, 1 until set.
    pub rcvlowat: u32,
    /// `SO_LINGER`: on, and the time in seconds.
    pub linger: (bool, i32),
    /// `SO_NO_CHECK` (`sk_no_check_tx`).
    pub no_check: bool,
}

impl Default for SockBufs {
    fn default() -> Self {
        SockBufs {
            sndbuf: crate::net::MEM_DEFAULT,
            rcvbuf: crate::net::MEM_DEFAULT,
            rcvlowat: 1,
            linger: (false, 0),
            no_check: false,
        }
    }
}

impl SockBufs {
    /// `__sock_set_sndbuf` / `__sock_set_rcvbuf`: twice what was asked, at
    /// least the minimum. A plain option is first held to the `*mem_max`
    /// sysctl (as an unsigned number, so a negative one is the most); a
    /// `*FORCE` one only to `INT_MAX / 2`, a negative one being 0. Whether
    /// the caller may force is the syscall's question.
    pub fn set_size(&mut self, opt: usize, val: i32) {
        let asked = match opt {
            SO_SNDBUF | SO_RCVBUF => (val as u32 as usize).min(SOCK_BUF_MAX),
            _ => (val.max(0) as usize).min(i32::MAX as usize / 2),
        };
        match opt {
            SO_SNDBUF | SO_SNDBUFFORCE => self.sndbuf = (asked * 2).max(SOCK_MIN_SNDBUF),
            _ => self.rcvbuf = (asked * 2).max(SOCK_MIN_RCVBUF),
        }
    }
}

/// What a writer (or a `POLLOUT` poller) needs to know about its peer's
/// inbound queue, read under the *peer's* lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PeerQueue {
    /// Bytes the queue can still take.
    space: usize,
    /// The peer shut its receive side: a write answers `EPIPE` at once.
    read_closed: bool,
    /// The room the asker needs: the size of the message a blocking
    /// `sendmsg` waits to send (`UnixPollWait::need`), 0 for any room.
    need: usize,
}

/// `unix_writable`: whether a write on this end would return without
/// waiting. `None` is "no live peer" (`ENOTCONN`/`EPIPE`, immediate). With a
/// peer, a shut write side or a peer that stopped reading answer at once
/// (`EPIPE`), and otherwise it is a matter of room in the peer's queue.
///
/// This used to be "the peer is alive", full queue or not, so a blocking
/// `write` on a full socket came back `EAGAIN` -- an errno only a
/// non-blocking fd may see -- and `poll(POLLOUT)` said "go ahead" to a
/// writer that could not.
///
/// For a message socket "room" is room for the message that is waiting,
/// not for one byte: a `SOCK_SEQPACKET` or `SOCK_DGRAM` message goes in
/// whole or not at all, so a queue with less space than it was still
/// "writable", and a blocking `sendmsg` went round `EAGAIN` -> `POLLOUT`
/// ready -> `EAGAIN` without ever sleeping.
fn write_would_not_block(write_closed: bool, peer: Option<PeerQueue>) -> bool {
    match peer {
        None => true,
        Some(peer) => {
            write_closed || peer.read_closed || (peer.space > 0 && peer.space >= peer.need)
        }
    }
}

/// Wake whoever waits for `WRITABLE` on `bus` without leaving the flag on.
///
/// The flag is deliberately not latched (see `connect_pair`): every fresh
/// `poll`/`epoll` re-scan subscribes anew, and `EventBus::subscribe` fires
/// at once on any set flag. A set-then-clear is one transition, seen only by
/// the callbacks that asked for `WRITABLE`, and leaves nothing behind.
fn pulse_writable(bus: &mut EventBus) {
    bus.set(Event::WRITABLE);
    bus.clear(Event::WRITABLE);
}

/// Snapshot the bound-socket registry for `/proc/net/unix`:
/// `(path, strong reference count, is_listening)` per live entry, sorted by
/// path so the listing is stable across reads.
pub(crate) fn registry_snapshot() -> alloc::vec::Vec<(String, usize, bool)> {
    let (mut rows, socks): (alloc::vec::Vec<_>, alloc::vec::Vec<_>) = REGISTRY
        .lock()
        .live()
        .map(|(path, count, sock)| ((path.clone(), count, sock.is_listening()), sock))
        .unzip();
    // A socket whose last reference was ours goes here, with the registry
    // unlocked: its `Drop` unregisters it.
    drop(socks);
    rows.sort();
    rows
}

/// Unix domain socket (AF_UNIX / AF_LOCAL) implementation.
///
/// Supports the full AF_UNIX workflow (as used by many DHCP clients and daemons):
/// - Server: socket → bind → listen → accept
/// - Client: socket → connect  (→ ENOENT if nothing is bound at the path,
///   ECONNREFUSED if a socket is bound there but not listening — Linux)
pub struct UnixSocketState {
    base: KObjectBase,
    inner: Arc<Mutex<UnixInner>>,
    /// The Landlock domain of whoever made the socket (the `f_cred` of its
    /// file, which `sock_is_scoped` reads): an abstract name in another
    /// domain is out of reach of a client that scopes abstract sockets.
    landlock: Option<Arc<crate::landlock::Domain>>,
}

/// One SCM_RIGHTS batch in flight: the stream offset it rides at, the fds,
/// their charge, and the in-flight count of the sockets and epolls among
/// them that the garbage collector follows ([`gc`]).
type PendingFds = (
    usize,
    Vec<Arc<dyn FileLike>>,
    crate::kmem::InFlight,
    Option<gc::InFlightNodes>,
);

#[derive(Debug)]
struct UnixInner {
    flags: OpenFlags,
    /// The permission bits of the socket's sockfs inode: `S_IRWXUGO` from
    /// `sock_alloc`, changed by `fchmod(2)`, and the mode (less the umask)
    /// `unix_bind` gives the node it makes in the filesystem.
    perm: u16,
    /// The `SOL_SOCKET` options a unix socket keeps beside its timeouts and
    /// flags: see [`SockBufs`].
    bufs: SockBufs,
    /// The most this end's inbound stream queue holds: the `SO_SNDBUF` of
    /// the peer that writes into it (`sock_alloc_send_pskb` waits while the
    /// writer's `sk_wmem_alloc` is at its `sk_sndbuf`), for every type:
    /// raising it lets a blocked message writer go on too (gVisor
    /// `IncreasedSocketSendBufUnblocksWrites`).
    queue_cap: usize,
    /// The `type` argument this socket was created with. `sys_socket` routes
    /// EVERY AF_UNIX type here -- `(Domain::AF_UNIX, _, _)`. The bytes always
    /// travel through the peer's `buffer`; what the type changes is whether a
    /// write is one record (`SOCK_SEQPACKET` / `SOCK_DGRAM`, see `records`)
    /// and whether `sendmsg` may truncate an oversized message (stream only).
    sock_type: SocketType,
    /// Local bound path (set by bind or inherited on accept)
    path: String,
    /// Weak ref to the connected peer socket's inner state
    peer: Option<Weak<Mutex<UnixInner>>>,
    /// Inbound data buffer
    buffer: VecDeque<u8>,
    /// Who the bytes in `buffer` are charged to: the processes that wrote
    /// them, as Linux charges queued bytes to their sender (`crate::kmem`).
    /// Each end holds up to [`UNIX_STREAM_BUF_MAX`], and nothing else stops
    /// one process from filling a few hundred of them.
    charges: crate::kmem::ChargedBytes,
    /// Monotonic total bytes ever appended to `buffer` (for SCM_RIGHTS fd/byte
    /// stream synchronization).
    total_written: usize,
    /// Monotonic total bytes ever consumed from `buffer`.
    total_read: usize,
    /// Record boundaries in `buffer`, as the `total_written` offset where
    /// each message from a message-oriented peer ends. A read never crosses
    /// one, so `recvmsg` returns one message per call, as Linux does for
    /// `SOCK_SEQPACKET` and `SOCK_DGRAM`.
    ///
    /// Without them two queued messages came out of one `recvmsg` glued
    /// together. ipc-channel (Servo's IPC) sizes its read to the largest
    /// fragment and checks the byte count against the header of the first
    /// one: a second message in the same read made the counts disagree, so
    /// the content process's replies never reached the browser and every
    /// page stayed blank under a "Nueva pestaña" tab.
    ///
    /// A read shorter than the record drops the rest and sets `MSG_TRUNC`,
    /// as Linux does.
    records: VecDeque<usize>,
    /// The last read cut its message short (`MSG_TRUNC` in `msg_flags`).
    msg_trunc: bool,
    /// Messages of no bytes from a message-oriented peer: the offset each
    /// stands at, before the bytes of the message that follows it, and
    /// whether descriptors came with it. Linux queues an empty skb for
    /// them, which a read returns as 0 (gVisor `ZeroLengthSend`); they
    /// used to vanish, so a reader waited for them for ever. At most
    /// [`EMPTY_MSGS_MAX`] wait, as Linux charges each skb to the sender.
    empty_msgs: VecDeque<(usize, bool)>,
    eventbus: EventBus,
    /// True after listen() is called
    is_listening: bool,
    /// Pending connections waiting for accept()
    accept_queue: VecDeque<Arc<UnixSocketState>>,
    /// `listen(2)`'s backlog (`sk_max_ack_backlog`), already clamped to
    /// `somaxconn`: the queue is full once it holds MORE than this
    /// (`unix_recvq_full`), and a connect then waits or gets `EAGAIN`.
    backlog: usize,
    /// True once a successful connect() has completed both ends
    connected: bool,
    /// True when the peer has closed / disconnected
    peer_closed: bool,
    /// `sk_err` = `ECONNRESET`: the peer of this stream or seqpacket end
    /// went away with bytes it never read (`unix_release_sock`). The next
    /// read that finds nothing queued, or `SO_ERROR`, takes it.
    reset: bool,
    read_closed: bool,
    write_closed: bool,
    /// PID of the process that created this socket, reported to the *peer* via
    /// `SO_PEERCRED` (seatd reads it to authorize a Wayland client). `0` until
    /// set by `sys_socket`.
    owner_pid: i32,
    /// The `struct ucred` this end shows its peer (`init_peercred`), taken
    /// from the caller at `listen`, at a client's `connect` and at
    /// `socketpair`. A snapshot, as Linux's `sk_peer_cred` is: reading the
    /// owner's credentials back when asked let a client connect, `exec` a
    /// setuid binary and be seen as root by a daemon that checks
    /// `SO_PEERCRED`.
    cred: Option<[u8; 12]>,
    /// The thread that took `cred` (`sk_peer_pid[PIDTYPE_PID]` of the
    /// peer): what `SO_PEERPIDFD_THREAD` names.
    cred_tid: Option<u64>,
    /// The peer's `cred_tid` as it was when the two were wired.
    peer_tid: Option<u64>,
    /// The `(dev, inode)` of the filesystem node `bind` made for this
    /// socket's pathname, which a `connect` or `sendto` by that name must
    /// find there: an unlinked or replaced node no longer reaches it.
    fs_node: Option<(usize, usize)>,
    /// The peer's `cred` as it was when the two were wired: what
    /// `SO_PEERCRED` answers, even after the peer is gone.
    peer_cred: Option<[u8; 12]>,
    /// File descriptors handed to us by the peer via `SCM_RIGHTS`. Each batch is
    /// tagged with the `total_written` stream offset at which it was attached
    /// (the end of the carrying message's bytes), so a `recvmsg` only receives
    /// the fds once it has consumed the bytes they accompanied. Without this
    /// byte/fd synchronization a `recvmsg` reading an fd-less message (e.g.
    /// seatd's ENABLE_SEAT event) would steal the fd queued for a later
    /// OPEN_DEVICE reply, so the compositor's device fd arrives mismatched.
    ///
    /// Each batch is counted and charged to the process that sent it until
    /// it is received or this end goes ([`crate::kmem::InFlight`]).
    pending_fds: VecDeque<PendingFds>,
    /// `SO_PASSCRED`: hand the peer's credentials to every `recvmsg` on this
    /// end, as an `SCM_CREDENTIALS` control message. Off until a `setsockopt`
    /// asks for it, as in Linux.
    passcred: bool,
    /// `SO_REUSEADDR`, `SO_KEEPALIVE` and `SO_BROADCAST`, kept for
    /// `getsockopt` as `sock_setsockopt` keeps them for every family. A unix
    /// socket does nothing else with them.
    reuse_addr: bool,
    keepalive: bool,
    broadcast: bool,
    /// `SO_RCVTIMEO` and `SO_SNDTIMEO`: how long a read or an `accept`
    /// (the first), or a write that found no room (the second), waits
    /// before it answers `EAGAIN`. Zero waits for as long as it takes.
    patience: Patience,
    /// The sender's `struct ucred` for each message sitting in `buffer`, tagged
    /// with the `total_written` offset of its first byte, exactly as
    /// `pending_fds` is. Linux samples credentials in `scm_send`, at SEND time,
    /// and the reason is chromium: the zygote writes through a `socketpair` end
    /// it inherited, so the writer is NOT whoever created the socket, and a
    /// `socketpair` records no creator at all. Reading an owner back later
    /// would answer pid 0.
    ///
    /// Consecutive messages from the same process share one entry, so a busy
    /// one-writer socket (the common case) keeps a single record.
    pending_creds: VecDeque<(usize, [u8; 12])>,
    /// The last record `recv_creds` handed out, for a `recvmsg` that reads no
    /// new message: Linux answers such a call with the credentials still
    /// associated with the connection rather than with nothing.
    last_creds: Option<[u8; 12]>,
    /// Datagram senders that found this end's queue full and are waiting
    /// for room. A datagram sent by address (or through a one-way
    /// `connect`) has no `peer` pointing back at its sender, so the drain
    /// that makes room could not name whom to wake without this list.
    room_waiters: Vec<Weak<Mutex<UnixInner>>>,
    /// A datagram socket with no peer whose last send by address found the
    /// target full: `POLLOUT` waits for that target's drain, which clears
    /// this, instead of answering at once and spinning `send_all`.
    waiting_room: bool,
    /// A datagram sender that found its target full and could not be put
    /// on its `room_waiters` (`ROOM_WAITERS_MAX`): no drain will wake it,
    /// so it looks again at this time. Until then an unconnected sender is
    /// not writable, and while it is set a `POLLOUT` wait ticks.
    room_retry_at: Option<Duration>,
    /// For a datagram socket: the bound path of whoever sent each message
    /// in `buffer`, tagged with the offset of its first byte, as
    /// `pending_creds` is. `recvfrom` names the sender (`unix_copy_addr`
    /// of the skb's socket); it used to name the receiver itself.
    /// Consecutive messages from one path share an entry.
    dgram_sources: VecDeque<(usize, String)>,
    /// `SO_ATTACH_BPF`: the program every message into this end runs
    /// through (`sk_filter`, datagrams and seqpackets as in Linux).
    filter: Option<crate::bpf::SocketFilter>,
    /// `SO_COOKIE` / `bpf_get_socket_cookie`.
    cookie: u64,
    /// The peer's bound path when `connect_pair` wired it, which `recvfrom`
    /// on a stream or seqpacket end reports. Kept here so a read clones one
    /// string under its own lock, as it always did, instead of locking the
    /// peer for its name.
    peer_name: String,
    /// The smallest message (`SOCK_SEQPACKET`, `SOCK_DGRAM`) a writer is
    /// waiting to fit into this end's queue, 0 if none: the drain that
    /// makes that much room wakes the writers, which a drain that does not
    /// start from a full queue would not. Only the wake is decided here;
    /// each waiting send checks the room against its own size
    /// (`UnixPollWait::need`) and records itself again if it still does
    /// not fit. A single size shared by every writer for both used to lose
    /// waiters: a smaller send that went in cleared it, and a bigger one
    /// that did not overwrote it, so a drain that made room for the first
    /// message woke nobody.
    msg_room_need: usize,
    /// How much the queue held when a write into it was last refused
    /// kernel memory (`crate::kmem`), 0 for none: until the reader takes
    /// some of it the queue reads as full, so that the writer waits for that
    /// read as it waits for room (`sock_alloc_send_pskb` waiting on
    /// `sk_wmem_alloc`). A blocking `write` that met its quota with bytes
    /// still queued answered `ENOMEM`, where Linux sleeps until the reader
    /// gives them back (stress-ng `sockpair`, which fills a thousand pairs).
    refused_at: usize,
}

/// How many datagram senders one full queue keeps a wake for. A sender left
/// out has nobody to wake it and looks again every [`ROOM_RETRY`] instead
/// (`room_retry_at`), so the cap costs latency, not correctness.
const ROOM_WAITERS_MAX: usize = 64;

/// The most an emptied queue keeps of the block it grew: enough for the
/// usual message to go in without a reallocation, not the megabytes one
/// burst left behind.
const BUFFER_KEPT: usize = 64 * 1024;

/// The backlog of a listener that was given none (`listen` called without
/// `listen_backlog`): Linux's `somaxconn`, which is what any larger one is
/// clamped to.
const DEFAULT_BACKLOG: usize = 4096;

/// Whether a connect waiting on a full listener (`unix_wait_for_peer`)
/// should look again: the queue has room, or there is no listener left to
/// wait for, which the next look answers with its errno.
fn accept_room(listener: &UnixInner) -> bool {
    !listener.is_listening
        || listener.read_closed
        || listener.accept_queue.len() <= listener.backlog
}

/// How often a datagram sender left off a full target's `room_waiters`
/// looks for room again.
const ROOM_RETRY: Duration = Duration::from_millis(10);

/// How many messages of no bytes may wait unread on one socket.
const EMPTY_MSGS_MAX: usize = 1024;

/// How many per-message credential records may pile up unclaimed before
/// `write` starts retiring the ones whose bytes have already been read. Small
/// on purpose: a socket with one writer only ever holds a single record, and a
/// deep queue only happens when several processes alternate on one end.
const PENDING_CREDS_SOFT_MAX: usize = 16;

/// `struct ucred` as its bytes: `pid`, `uid`, `gid`.
/// The `struct ucred` of a message that carries none: pid 0, and the
/// overflow uid and gid an invalid id reads as (`from_kuid_munged`).
const NOBODY_CREDS: [u8; 12] = {
    let mut rec = [0u8; 12];
    let id = crate::process::OVERFLOW_ID.to_ne_bytes();
    let mut i = 0;
    while i < 4 {
        rec[4 + i] = id[i];
        rec[8 + i] = id[i];
        i += 1;
    }
    rec
};

fn ucred_bytes((pid, uid, gid): (i32, u32, u32)) -> [u8; 12] {
    let mut rec = [0u8; 12];
    for (i, w) in [pid as u32, uid, gid].iter().enumerate() {
        rec[i * 4..i * 4 + 4].copy_from_slice(&w.to_ne_bytes());
    }
    rec
}

/// Record that a message of `need` bytes waits for room in `queue`,
/// keeping the smallest such need (`UnixInner::msg_room_need`).
fn note_room_need(queue: &mut UnixInner, need: usize) {
    if queue.msg_room_need == 0 || need < queue.msg_room_need {
        queue.msg_room_need = need;
    }
}

impl UnixInner {
    /// Room left in this end's inbound queue.
    fn send_space(&self) -> usize {
        if self.refused_at != 0 && self.buffer.len() >= self.refused_at {
            return 0;
        }
        self.queue_cap
            .min(UNIX_STREAM_BUF_MAX)
            .saturating_sub(self.buffer.len())
    }

    /// What a peer writing into this end wants to know.
    fn as_peer_queue(&self) -> PeerQueue {
        PeerQueue {
            space: self.send_space(),
            read_closed: self.read_closed,
            need: 0,
        }
    }

    /// The live peer, if any. The caller drops our lock before locking it
    /// (self→peer nested inside peer→self is the AB-BA cycle `write` names).
    fn live_peer(&self) -> Option<Arc<Mutex<UnixInner>>> {
        self.peer.as_ref().and_then(|w| w.upgrade())
    }

    fn is_dgram(&self) -> bool {
        self.sock_type == SocketType::SOCK_DGRAM
    }

    /// An unconnected datagram socket sends by address: writable unless
    /// its last target was full, until that target drains (`waiting_room`)
    /// or, for a sender it could not list, until its retry time.
    fn may_send_by_address(&self) -> bool {
        self.is_dgram()
            && self.peer.is_none()
            && !self.waiting_room
            && self
                .room_retry_at
                .is_none_or(|t| kernel_hal::timer::timer_now() >= t)
    }

    /// The other end is gone, which a read or a poll reports as EOF. An
    /// unconnected datagram socket has no other end to lose: it receives
    /// from whoever sends to its address, and waits like Linux's
    /// `unix_dgram_recvmsg` does.
    fn peer_gone(&self) -> bool {
        if self.is_dgram() && !self.connected {
            return false;
        }
        self.peer_closed || self.peer.as_ref().is_none_or(|w| w.strong_count() == 0)
    }

    /// Take down `READABLE` and `CLOSED` when nothing backs them any more:
    /// no bytes, no connection to accept, no shut read side and no lost
    /// peer. The bus is latched and a subscription fires at once on a set
    /// bit, so a stale bit turns every wait on it (a blocked `read`, a
    /// `poll`) into a loop that never sleeps. They go stale when a datagram
    /// socket forgets the peer whose `Drop` set them (`disconnect`, a new
    /// `connect`), which resets `peer_closed` but not the bus.
    fn clear_stale_readable(&mut self) {
        if self.buffer.is_empty()
            && self.empty_msgs.is_empty()
            && self.accept_queue.is_empty()
            && !self.read_closed
            && (self.is_dgram() || !self.peer_gone())
        {
            self.eventbus.clear(Event::READABLE | Event::CLOSED);
        }
    }

    /// How far a stream read may go, as `unix_stream_read_generic` goes
    /// skb by skb: what is queued, but no further than
    ///
    /// * the end of the first write that carried descriptors (it breaks
    ///   after an skb with `fp`), which a stream records in `records`
    ///   (gVisor `ReadsNotCoalescedAfterFDPass`), nor the start of a second
    ///   batch (`FDPassNotCoalesced`);
    /// * the first byte written with other credentials than those before
    ///   (`unix_skb_scm_eq`: gVisor `CredsNotCoalescedUp`/`Down`).
    fn stream_read_limit(&self) -> usize {
        let queued = self.buffer.len();
        let read = self.total_read;
        let mut limit = queued;
        if let Some(end) = self.records.front().filter(|end| **end > read) {
            limit = limit.min(end - read);
        }
        let mut ahead = self
            .pending_fds
            .iter()
            .map(|(offset, ..)| *offset)
            .filter(|offset| *offset >= read && *offset < read + queued);
        if let (Some(_), Some(second)) = (ahead.next(), ahead.next()) {
            limit = limit.min(second - read);
        }
        // Credentials split a read only for a reader that asks for them
        // (`check_creds` in `unix_stream_read_generic` is set by
        // `SOCK_PASSCRED` at read time): without it the bytes run together
        // (gVisor `CoalescedCredsNoPasscred`, `CoalescedDifferingCreds`).
        if let Some(change) = self
            .pending_creds
            .iter()
            .map(|(offset, _)| *offset)
            .filter(|_| self.passcred)
            .find(|offset| *offset > read && *offset < read + queued)
        {
            limit = limit.min(change - read);
        }
        limit
    }

    /// The batches of descriptors that ride on bytes before offset `end`.
    fn take_fds_before(&mut self, end: usize) -> VecDeque<PendingFds> {
        let read = end;
        let due = self
            .pending_fds
            .iter()
            .take_while(|(offset, ..)| *offset < read)
            .count();
        if due == self.pending_fds.len() {
            return core::mem::take(&mut self.pending_fds);
        }
        let mut out = VecDeque::new();
        // No memory for the list: they go with the next read instead.
        if out.try_reserve(due).is_ok() {
            out.extend(self.pending_fds.drain(..due));
        }
        out
    }

    /// Whether `peer` points at `me`.
    fn peer_is(&self, me: &Arc<Mutex<UnixInner>>) -> bool {
        self.peer
            .as_ref()
            .is_some_and(|w| core::ptr::eq(w.as_ptr(), Arc::as_ptr(me)))
    }
}

/// Wake every datagram sender `waiters` names: there is room now (or the
/// target is gone, which their next send reports). Called with no
/// `UnixInner` lock held.
fn wake_room_waiters(waiters: Vec<Weak<Mutex<UnixInner>>>) {
    for waiter in waiters.into_iter().filter_map(|w| w.upgrade()) {
        let mut wi = waiter.lock();
        wi.waiting_room = false;
        pulse_writable(&mut wi.eventbus);
    }
}

impl Default for UnixSocketState {
    fn default() -> Self {
        Self {
            base: KObjectBase::new(),
            landlock: crate::landlock::current().and_then(|s| s.domain),
            inner: Arc::new(Mutex::new(UnixInner {
                flags: OpenFlags::RDWR,
                perm: 0o777,
                bufs: SockBufs::default(),
                queue_cap: crate::net::MEM_DEFAULT,
                sock_type: SocketType::SOCK_STREAM,
                path: String::new(),
                peer: None,
                buffer: VecDeque::new(),
                charges: crate::kmem::ChargedBytes::new(),
                total_written: 0,
                total_read: 0,
                records: VecDeque::new(),
                msg_trunc: false,
                empty_msgs: VecDeque::new(),
                eventbus: EventBus::default(),
                is_listening: false,
                accept_queue: VecDeque::new(),
                backlog: DEFAULT_BACKLOG,
                connected: false,
                peer_closed: false,
                reset: false,
                read_closed: false,
                write_closed: false,
                owner_pid: 0,
                cred: None,
                fs_node: None,
                peer_cred: None,
                cred_tid: None,
                peer_tid: None,
                pending_fds: VecDeque::new(),
                passcred: false,
                reuse_addr: false,
                keepalive: false,
                broadcast: false,
                patience: Patience::default(),
                pending_creds: VecDeque::new(),
                last_creds: None,
                room_waiters: Vec::new(),
                waiting_room: false,
                room_retry_at: None,
                dgram_sources: VecDeque::new(),
                peer_name: String::new(),
                msg_room_need: 0,
                refused_at: 0,
                filter: None,
                cookie: crate::bpf::new_socket_cookie(),
            })),
        }
    }
}

impl UnixSocketState {
    /// Create a new Unix socket wrapped in Arc (needed everywhere).
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Record the PID of the process that created this socket, so the peer can
    /// read it via `SO_PEERCRED` (used by seatd to authorize a client).
    pub fn set_owner_pid(&self, pid: i32) {
        self.inner.lock().owner_pid = pid;
    }

    /// Take the caller's credentials as the ones this end shows its peer
    /// (`init_peercred`): at `listen`, at a client's `connect`, at
    /// `socketpair`. Outside a process (the kernel's own sockets) nothing
    /// is taken.
    pub fn snapshot_cred(&self) {
        if let Some(cred) = crate::process::current_ucred().map(ucred_bytes) {
            let mut inner = self.inner.lock();
            inner.cred = Some(cred);
            inner.cred_tid = current_tid();
        }
    }

    /// The thread on the other end as it was when the two were wired
    /// (`SO_PEERPIDFD_THREAD`).
    pub fn peer_tid(&self) -> Option<u64> {
        self.inner.lock().peer_tid
    }

    /// Record the `type` this socket was requested with (see `UnixInner::sock_type`).
    pub fn set_socket_type(&self, sock_type: SocketType) {
        self.inner.lock().sock_type = sock_type;
    }

    /// The `type` this socket was requested with. The server end that
    /// `connect` builds takes the listener's, so a `SOCK_SEQPACKET` server
    /// answers in records too.
    pub fn sock_type(&self) -> SocketType {
        self.inner.lock().sock_type
    }

    /// Wire two sockets together bidirectionally.
    /// Must be called while neither inner lock is held.
    pub fn connect_pair(a: &Arc<Self>, b: &Arc<Self>) {
        let (a_name, a_cred, a_sndbuf, a_tid) = {
            let ai = a.inner.lock();
            (ai.path.clone(), ai.cred, ai.bufs.sndbuf, ai.cred_tid)
        };
        let (b_name, b_cred, b_sndbuf, b_tid) = {
            let bi = b.inner.lock();
            (bi.path.clone(), bi.cred, bi.bufs.sndbuf, bi.cred_tid)
        };
        {
            let mut ai = a.inner.lock();
            // `b` writes into this queue: its `SO_SNDBUF` is the bound.
            ai.queue_cap = b_sndbuf;
            ai.peer_name = b_name;
            ai.peer_cred = b_cred;
            ai.peer_tid = b_tid;
            ai.peer = Some(Arc::downgrade(&b.inner));
            ai.connected = true;
            // Do NOT latch WRITABLE on the eventbus. Stream sockets report
            // POLLOUT from peer-liveness in poll()/UnixPollWait synchronously;
            // a permanent WRITABLE flag made every fresh POLLIN async_poll
            // (poll/epoll re-scan) either busy-spin (callback matched OUT) or
            // retain orphan wakers (masked OUT + no Drop) — both seen at
            // labwc start. WRITABLE wakes belong to transitions, not connect.
        }
        {
            let mut bi = b.inner.lock();
            bi.queue_cap = a_sndbuf;
            bi.peer_name = a_name;
            bi.peer_cred = a_cred;
            bi.peer_tid = a_tid;
            bi.peer = Some(Arc::downgrade(&a.inner));
            bi.connected = true;
        }
    }

    /// Queue one message, and the `SCM_RIGHTS` descriptors in `fds` with it,
    /// on the socket it is addressed to: `sendto_endpoint` for a datagram
    /// that names one, the connected peer otherwise.
    ///
    /// The descriptors go in under the SAME lock of the target as the bytes,
    /// tagged with the offset of the message's first byte, as
    /// `unix_dgram_sendmsg` / `unix_stream_sendmsg` put the fds on the skb
    /// (`scm_send` -> `unix_scm_to_skb`) that carries the bytes. They used to
    /// be queued by a separate call, on the connected peer only, before the
    /// write: a socket with no peer sending by address got `ENOTCONN`, a
    /// connected one sending elsewhere handed the fds to its peer, and with
    /// several senders to one receiver another sender's message could slip
    /// in at the tagged offset and carry them off. `SCM_CREDENTIALS` was
    /// already stamped here, under this lock.
    ///
    /// `fds` is taken only once nothing can fail any more and the first byte
    /// is going in; on any error (`EAGAIN`, `EMSGSIZE`, `EPIPE`, ...) it is
    /// still the caller's, so `send_all`'s blocking retry sends it once. On a
    /// stream the rest of a split message goes in with an empty `fds`: the
    /// descriptors arrive with the first byte.
    fn write_inner(
        &self,
        data: &[u8],
        sendto_endpoint: Option<Endpoint>,
        fds: &mut Vec<Arc<dyn FileLike>>,
        creds: Option<[u8; 12]>,
    ) -> SysResult {
        // Read before the peer's lock is taken, as everything of ours is.
        let (own_passcred, own_sndbuf, own_cookie) = {
            let me = self.inner.lock();
            (me.passcred, me.bufs.sndbuf, me.cookie)
        };
        // Counted and charged before any lock: past the sender's
        // `RLIMIT_NOFILE` in flight is ETOOMANYREFS, as in Linux, and over
        // its kernel memory quota ENOMEM. Dropped (uncharged) on any error.
        let inflight = if fds.is_empty() {
            None
        } else {
            Some((
                crate::kmem::InFlight::try_new(fds.len())?,
                gc::InFlightNodes::of(fds)?,
            ))
        };
        // Resolve the peer and release our own lock BEFORE taking the peer's, so
        // two connected ends writing concurrently can't deadlock: holding
        // self→peer here while the peer's `write` holds peer→self is a classic
        // AB-BA lock cycle. Because `lock::Mutex` is an IRQ-disabling spinlock,
        // that cycle hangs the whole machine — which is exactly what happened
        // when a Wayland client (alacritty) and the compositor (labwc) flooded
        // their socket bidirectionally. Mirrors `peer_pid`.
        let (own_peer, message, sock_type, connected, own_name) = {
            let mut inner = self.inner.lock();
            // `unix_stream_sendmsg` asks for a peer BEFORE it looks at
            // `SEND_SHUTDOWN`: a stream or seqpacket end that never had one
            // is `ENOTCONN` (and no `SIGPIPE`) even once shut down.
            if inner.write_closed && (inner.is_dgram() || inner.peer.is_some()) {
                return Err(LxError::EPIPE);
            }
            // This is the look again that `room_retry_at` was waiting for.
            if inner.room_retry_at.is_some() {
                inner.room_retry_at = None;
            }
            let message = matches!(
                inner.sock_type,
                SocketType::SOCK_SEQPACKET | SocketType::SOCK_DGRAM
            );
            // Only a datagram's receiver keeps who sent each message.
            let own_name = (inner.sock_type == SocketType::SOCK_DGRAM).then(|| inner.path.clone());
            // Upgraded under our lock, as before: no `Weak` clone per write.
            (
                inner.peer.as_ref().map(|w| w.upgrade()),
                message,
                inner.sock_type,
                inner.connected,
                own_name,
            )
        };
        // Where the bytes go. A datagram sent with an address goes there,
        // connected or not (`unix_dgram_sendmsg`); a stream refuses an
        // address (`unix_stream_sendmsg`: `EISCONN` connected, `EOPNOTSUPP`
        // not); a seqpacket ignores it (`unix_seqpacket_sendmsg` clears
        // `msg_namelen`). The target is looked up with our lock released:
        // its lock nests under none of ours.
        let by_address = match (sock_type, sendto_endpoint) {
            (SocketType::SOCK_DGRAM, Some(Endpoint::Unix(path))) => {
                Some(Self::resolve_dgram(&path, &self.inner)?.inner.clone())
            }
            (SocketType::SOCK_DGRAM, Some(_)) => return Err(LxError::EINVAL),
            (SocketType::SOCK_STREAM, Some(_)) => {
                return Err(if connected {
                    LxError::EISCONN
                } else {
                    LxError::EOPNOTSUPP
                });
            }
            _ => None,
        };
        let peer = match by_address {
            Some(target) => target,
            None => match own_peer {
                None => return Err(LxError::ENOTCONN),
                // A datagram whose connected destination went away is
                // `ECONNREFUSED` on Linux; a stream's is `EPIPE`.
                Some(peer) => peer.ok_or(if sock_type == SocketType::SOCK_DGRAM {
                    LxError::ECONNREFUSED
                } else {
                    LxError::EPIPE
                })?,
            },
        };
        // A stream write of no bytes makes no skb (`unix_stream_sendmsg`
        // loops while `sent < len`), so descriptors sent with it go nowhere
        // and are closed (gVisor `ZeroLengthMessageFDDiscarded`).
        if sock_type == SocketType::SOCK_STREAM && data.is_empty() {
            fds.clear();
            return Ok(0);
        }
        // `sk_filter(other, skb)`: the receiver's program sees a message
        // before it is queued, after the size check (`unix_dgram_sendmsg`
        // refuses an oversized one before it finds the receiver). It runs
        // with no lock held: these are spinlocks with interrupts off, and a
        // program takes its maps' locks. Dropped means dropped silently:
        // the sender is told it went, and descriptors riding along are
        // closed with it, as freeing the skb closes them.
        let filter = if message {
            peer.lock().filter.clone()
        } else {
            None
        };
        let data = match filter {
            None => data,
            Some(f) => {
                if data.len() > own_sndbuf.saturating_sub(32).min(UNIX_STREAM_BUF_MAX) {
                    return Err(LxError::EMSGSIZE);
                }
                match f.keep(data, own_cookie) {
                    Some(n) => &data[..n],
                    None => {
                        fds.clear();
                        return Ok(data.len());
                    }
                }
            }
        };
        let mut pi = peer.lock();
        if pi.read_closed {
            return Err(LxError::EPIPE);
        }
        // A full datagram target remembers us so that its drain can wake
        // us: nothing else points from it back at a sender by address.
        // `false` when it could not: the list is at its cap.
        let full = |pi: &mut UnixInner| -> bool {
            if sock_type != SocketType::SOCK_DGRAM {
                return true;
            }
            let me = Arc::downgrade(&self.inner);
            if pi.room_waiters.iter().any(|w| w.ptr_eq(&me)) {
                return true;
            }
            if pi.room_waiters.len() >= ROOM_WAITERS_MAX {
                // Senders that went away hold places they will never use.
                pi.room_waiters.retain(|w| w.strong_count() > 0);
                if pi.room_waiters.len() >= ROOM_WAITERS_MAX {
                    return false;
                }
            }
            pi.room_waiters.push(me);
            true
        };
        // Bound the peer's inbound buffer so a peer that never reads cannot grow
        // it without limit and exhaust the fixed kernel heap (a local DoS). Write
        // only what fits and return that count (correct stream semantics — the
        // syscall layer already loops on short writes); return EAGAIN when the
        // buffer is completely full. This method is synchronous and never blocked
        // before, so no blocking behavior is lost.
        // A message the queue could never hold is `EMSGSIZE` whatever the
        // room now. Asked after the full-queue answer, as it was, it came
        // back `EAGAIN` from a full queue and recorded a need for room no
        // drain can make: the blocking sender slept for ever.
        // The bound is the writer's `SO_SNDBUF`, as `unix_dgram_sendmsg`
        // has it (`len > sk_sndbuf - 32`).
        if message && data.len() > own_sndbuf.saturating_sub(32).min(UNIX_STREAM_BUF_MAX) {
            return Err(LxError::EMSGSIZE);
        }
        let space = if message && data.is_empty() && pi.empty_msgs.len() >= EMPTY_MSGS_MAX {
            0
        } else {
            pi.send_space()
        };
        if space == 0 {
            if message {
                note_room_need(&mut pi, data.len().max(1));
            }
            let listed = full(&mut pi);
            drop(pi);
            self.wait_for_room(&peer, 1, listed);
            return Err(LxError::EAGAIN);
        }
        // A message goes in whole or not at all: a short write would split
        // one record into two. Too big for the queue ever is `EMSGSIZE`;
        // too big for the room left now is `EAGAIN`, which `sendmsg` waits on
        // for a blocking caller.
        if message && data.len() > space {
            note_room_need(&mut pi, data.len());
            let listed = full(&mut pi);
            drop(pi);
            self.wait_for_room(&peer, data.len(), listed);
            return Err(LxError::EAGAIN);
        }
        let n = data.len().min(space);
        // The slot for the descriptors is reserved before the bytes are
        // charged, so that once they are, nothing between here and the
        // append can fail and leave one queued without the other.
        if inflight.is_some() {
            pi.pending_fds.try_reserve(1).map_err(|_| LxError::ENOMEM)?;
        }
        if message && n == 0 {
            pi.empty_msgs.try_reserve(1).map_err(|_| LxError::ENOMEM)?;
        }
        // The room in the queue itself, asked for before anything is charged
        // or queued: `extend` on a kernel heap with no block that big was a
        // kernel panic, a whole machine lost to one writer.
        pi.buffer.try_reserve(n).map_err(|_| LxError::ENOMEM)?;
        // Charged to the writer before anything is queued or stamped: over
        // its kernel memory quota, or into the heap's reserve, the send is
        // `ENOMEM` with nothing sent (`crate::kmem`).
        if let Err(e) = pi.charges.charge(n) {
            // Refused: the block just reserved must not stay behind on an
            // empty queue, uncharged (the same rule the drain keeps).
            if pi.buffer.is_empty() && pi.buffer.capacity() > BUFFER_KEPT {
                pi.buffer = VecDeque::new();
            }
            // With bytes of its still queued, the next read gives some back:
            // the queue is full until then, as for a writer short of room.
            // An empty queue has no read to wait for.
            if pi.buffer.is_empty() {
                return Err(e.into());
            }
            pi.refused_at = pi.buffer.len();
            if message {
                note_room_need(&mut pi, n.max(1));
            }
            let listed = full(&mut pi);
            drop(pi);
            self.wait_for_room(&peer, 1, listed);
            return Err(LxError::EAGAIN);
        }
        pi.refused_at = 0;
        let n_offset = pi.total_written;
        // Tag the batch with the offset of the message's FIRST byte: the
        // peer receives the fds on the recvmsg that reads past it (see
        // `read_core`), as Linux hands a passed fd over with the first data
        // byte. Taken here, under the lock the bytes go in under, so no other
        // sender's message can be appended at this offset in between.
        let inflight_queued = inflight.is_some();
        if let Some((inflight, nodes)) = inflight {
            pi.pending_fds
                .push_back((n_offset, core::mem::take(fds), inflight, nodes));
        }
        // Stamp the writer's credentials onto this message before its bytes go
        // in, so `total_written` is still the index of its FIRST byte -- the
        // same tagging the descriptors use, and the same gate (`offset <
        // total_read`) delivers both. Nothing is stamped when the kernel
        // itself is writing: there is no process to name.
        //
        // A reader using plain `read` never drains these records, so retire the
        // ones whose bytes it has already consumed once the queue grows past a
        // handful: such a record can no longer be reported to anyone, and
        // `last_creds` keeps the most recent of them as the fallback answer.
        // Without this, writers alternating on a socket nobody calls `recvmsg`
        // on would grow the queue without bound.
        while pi.pending_creds.len() > PENDING_CREDS_SOFT_MAX {
            match pi.pending_creds.front() {
                Some((offset, _)) if *offset < pi.total_read => {
                    let (_, rec) = pi.pending_creds.pop_front().unwrap();
                    pi.last_creds = Some(rec);
                }
                _ => break,
            }
        }
        // Who this message says it is from (`unix_scm_to_skb` and
        // `maybe_add_creds`): the `SCM_CREDENTIALS` the writer sent, else
        // the writer itself if either end has `SO_PASSCRED` now, else
        // nobody -- pid 0 and the overflow ids, which is what a reader that
        // turns `SO_PASSCRED` on later is told of bytes written before
        // (gVisor `WriteBeforeSoPassCredRecvEnd`). The writer used to be
        // named whatever the options said.
        let rec = match creds {
            Some(given) => Some(given),
            None if own_passcred || pi.passcred => crate::process::current_ucred().map(ucred_bytes),
            None => crate::process::current_ucred().map(|_| NOBODY_CREDS),
        };
        if let Some(rec) = rec {
            if pi.pending_creds.back().map(|(_, c)| *c) != Some(rec) {
                pi.pending_creds.push_back((n_offset, rec));
            }
        }
        // `extend(&slice)` takes VecDeque's Copy-slice specialization (a pair
        // of memcpys) instead of the element-wise TrustedLen loop.
        if let Some(name) = own_name {
            if n > 0
                && pi
                    .dgram_sources
                    .back()
                    .is_none_or(|(_, last)| *last != name)
            {
                pi.dgram_sources.push_back((n_offset, name));
            }
        }
        pi.buffer.extend(&data[..n]);
        pi.total_written += n;
        if (message || inflight_queued) && n > 0 {
            // A stream records only the end of a write that carried
            // descriptors: no read goes past it (`stream_read_limit`).
            let end = pi.total_written;
            pi.records.push_back(end);
        } else if message {
            let at = pi.total_written;
            pi.empty_msgs.push_back((at, inflight_queued));
        }
        // Bytes make the peer readable, and so does a message of no bytes,
        // which waits in `empty_msgs` for the read that returns it. A
        // stream's empty write queues nothing, and READABLE for it would be
        // a promise the read could not keep: the blocked reader would find
        // the buffer empty, park on a bus that already said READABLE, wake
        // at once, and go round that loop for ever.
        if n > 0 || message {
            pi.eventbus.set(Event::READABLE);
        }
        Ok(n)
    }

    /// Return true if this socket has been marked as listening.
    pub fn is_listening(&self) -> bool {
        self.inner.lock().is_listening
    }

    /// Whether `connect_pair` / `mark_connected` has wired a peer. A second
    /// `connect(2)` must see this and answer `EISCONN`.
    pub fn is_connected(&self) -> bool {
        self.inner.lock().connected
    }

    /// `unix_stream_connect`'s gate before wiring, its switch on the
    /// socket's state:
    ///
    /// ```c
    /// case TCP_CLOSE:       break;
    /// case TCP_ESTABLISHED: err = -EISCONN; goto out_unlock;
    /// default:              err = -EINVAL;  goto out_unlock;
    /// ```
    ///
    /// Already connected is `EISCONN`. A listener (`TCP_LISTEN`) is the
    /// `default` arm, `EINVAL`: it is not connected to anybody, it simply
    /// cannot become a client.
    pub fn may_connect(&self) -> LxResult<()> {
        let inner = self.inner.lock();
        if inner.connected {
            Err(LxError::EISCONN)
        } else if inner.is_listening {
            Err(LxError::EINVAL)
        } else {
            Ok(())
        }
    }

    /// Mark this socket as connected (used by sys_connect for the client side).
    pub fn mark_connected(&self) {
        self.inner.lock().connected = true;
    }

    /// Register this socket under `path` so that connect() can find it,
    /// counted to the kernel. `bind(2)` goes through [`Self::bind_path`].
    pub fn register(path: String, socket: Arc<Self>) -> LxResult<()> {
        REGISTRY.lock().insert(path, &socket, BindOwner::KERNEL)
    }

    /// `bind(2)` of an AF_UNIX name: `unix_bind`. Already bound is
    /// `EINVAL`, a name a live socket holds `EADDRINUSE`, and a user at
    /// its cap of bound names `ENOMEM` (see `registry`).
    ///
    /// The check that the socket is unbound, the registration and the
    /// recording of the path are one step under the registry lock. They
    /// were three, in `sys_bind`: two threads binding one socket to two
    /// names both passed the check and both registered, and the loser's
    /// `EINVAL` left its name in the registry pointing at the winner's
    /// socket, with a slot of the cap gone for as long as it lived.
    pub fn bind_path(self: &Arc<Self>, path: String, owner: BindOwner) -> LxResult<()> {
        self.bind_path_at(path, owner, None)
    }

    /// [`Self::bind_path`] for a pathname whose filesystem node `bind`
    /// made: `fs_node` is recorded in the same step, so no `connect` finds
    /// the name without it.
    pub fn bind_path_at(
        self: &Arc<Self>,
        path: String,
        owner: BindOwner,
        fs_node: Option<(usize, usize)>,
    ) -> LxResult<()> {
        let mut registry = REGISTRY.lock();
        let mut inner = self.inner.lock();
        if !inner.path.is_empty() {
            return Err(LxError::EINVAL);
        }
        registry.insert(path.clone(), self, owner)?;
        registry.set_node(&path, fs_node);
        inner.path = path.clone();
        inner.fs_node = fs_node;
        let peer = inner.live_peer();
        drop(inner);
        drop(registry);
        // What the peer reports of us (`getpeername`, the sender of what we
        // write) is our address now, not at connect time: Linux reads
        // `unix_sk(skb->sk)->addr` and `unix_peer(sk)->addr` when asked
        // (gVisor `BindAfterConnectSenderAddr`).
        if let Some(peer) = peer {
            peer.lock().peer_name = path;
        }
        Ok(())
    }

    /// `unix_autobind`: bind to the first free abstract name of five hex
    /// digits (`\0` and `%05x`), counting on from where the last one
    /// stopped, as Linux's `ordernum` does. `ENOSPC` when all 2^20 are held.
    pub fn autobind(self: &Arc<Self>, owner: BindOwner) -> LxResult<String> {
        static NEXT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        for _ in 0..(1u32 << 20) {
            let n = NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed) & 0xf_ffff;
            let name = alloc::format!("\0{:05x}", n);
            match self.bind_path_at(name.clone(), owner, None) {
                Ok(()) => return Ok(name),
                Err(LxError::EADDRINUSE) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(LxError::ENOSPC)
    }

    /// The filesystem node `bind` made for this socket, if any.
    pub fn fs_node(&self) -> Option<(usize, usize)> {
        self.inner.lock().fs_node
    }

    /// The listener a `connect()` to `path` must reach, with Linux's errno
    /// split. Every AF_UNIX `connect()` -- the `sys_connect` fast path and
    /// the trait method alike -- decides through here, so this is the one
    /// place the rule lives.
    ///
    /// * A **pathname** socket nobody bound is `ENOENT`: on Linux that means
    ///   "no socket file at this path", and on this kernel `bind()` creates
    ///   no inode, so a registry miss is exactly that case (a leftover file
    ///   from a dead process cannot exist here).
    /// * An **abstract** name (leading NUL) nobody bound is `ECONNREFUSED`:
    ///   abstract names have no file, and Linux reports "no listener" for
    ///   them -- which is what libxcb expects when it tries `\0/tmp/.X11-
    ///   unix/X0` before falling back to the pathname socket.
    /// * A socket bound there but not listening is `ECONNREFUSED`.
    ///
    /// A pathname miss used to be `ECONNREFUSED` too. PulseAudio's
    /// `pa_unix_socket_is_stale()` treats ECONNREFUSED from connect() as
    /// "a dead socket file is in the way" and `unlink()`s it -- which then
    /// failed with ENOENT because there never was a file -- so
    /// `module-native-protocol-unix` refused to load and the daemon ran
    /// with no socket at all: every libpulse client, Firefox's cubeb
    /// included, got ENOENT on /run/pulse/native. With ENOENT here
    /// `pa_unix_socket_remove_stale()` returns 0 and the module binds.
    pub fn resolve_listener(path: &str) -> LxResult<Arc<Self>> {
        let Some(server) = Self::lookup(path) else {
            return Err(if path.starts_with('\0') {
                LxError::ECONNREFUSED
            } else {
                LxError::ENOENT
            });
        };
        if !server.inner.lock().is_listening {
            return Err(LxError::ECONNREFUSED);
        }
        server.landlock_reachable(path)?;
        Ok(server)
    }

    /// The Landlock domain of whoever made the socket.
    pub fn landlock_domain(&self) -> Option<&Arc<crate::landlock::Domain>> {
        self.landlock.as_ref()
    }

    /// `hook_unix_stream_connect` / `hook_unix_may_send`: an abstract name
    /// whose socket was made outside the caller's scoped domain is `EPERM`.
    fn landlock_reachable(&self, path: &str) -> LxResult<()> {
        if !path.starts_with('\0') {
            return Ok(());
        }
        let Some(sub) = crate::landlock::current() else {
            return Ok(());
        };
        let scope = crate::landlock::scope::ABSTRACT_UNIX_SOCKET;
        if crate::landlock::is_scoped(
            sub.domain.as_ref().unwrap(),
            self.landlock.as_deref(),
            scope,
        ) {
            crate::landlock::log::denied_scope(
                &sub,
                crate::landlock::log::Request::AbstractUnix {
                    name: path.as_bytes(),
                },
            );
            return Err(LxError::EPERM);
        }
        Ok(())
    }

    /// The datagram socket a `connect()` or a `sendto()` by address from
    /// `me` reaches at `path`, as `unix_dgram_connect` / `unix_dgram_sendmsg`
    /// find it: nobody bound there is `ENOENT` for a pathname and
    /// `ECONNREFUSED` for an abstract name (the split `resolve_listener`
    /// explains), a socket of another type is `EPROTOTYPE`
    /// (`unix_find_other` matches the type), and one connected to somebody
    /// else is `EPERM` (`unix_may_send`).
    fn resolve_dgram(path: &str, me: &Arc<Mutex<UnixInner>>) -> LxResult<Arc<Self>> {
        let Some(target) = Self::lookup(path) else {
            return Err(if path.starts_with('\0') {
                LxError::ECONNREFUSED
            } else {
                LxError::ENOENT
            });
        };
        if !Arc::ptr_eq(&target.inner, me) {
            let ti = target.inner.lock();
            if !ti.is_dgram() {
                // Not found by an abstract name: see `connect_stream`.
                return Err(if path.starts_with('\0') {
                    LxError::ECONNREFUSED
                } else {
                    LxError::EPROTOTYPE
                });
            }
            if ti.peer.is_some() && !ti.peer_is(me) {
                return Err(LxError::EPERM);
            }
        }
        // A send to the peer it is connected to is not asked again.
        let connected_to_it = me
            .lock()
            .peer
            .as_ref()
            .and_then(|w| w.upgrade())
            .is_some_and(|p| Arc::ptr_eq(&p, &target.inner));
        if !connected_to_it {
            target.landlock_reachable(path)?;
        }
        Ok(target)
    }

    /// After a datagram send found `target` full: `POLLOUT` waits for the
    /// target's drain. Set, then checked against the target again, because
    /// the drain may have run between the failed send and the set, and its
    /// wake would then be lost under our late `true`.
    ///
    /// A sender the target could not `listed` waits for no drain, which
    /// would never wake it: it was left parked on a `WRITABLE` nobody
    /// pulses. It looks again after [`ROOM_RETRY`] instead.
    fn wait_for_room(&self, target: &Arc<Mutex<UnixInner>>, need: usize, listed: bool) {
        if !listed {
            self.inner.lock().room_retry_at = Some(kernel_hal::timer::deadline_after(ROOM_RETRY));
            return;
        }
        {
            let mut inner = self.inner.lock();
            if !inner.is_dgram() || inner.peer.is_some() {
                return;
            }
            inner.waiting_room = true;
        }
        if target.lock().send_space() >= need {
            self.inner.lock().waiting_room = false;
        }
    }

    /// `connect(2)` of a datagram socket: it only names the default
    /// destination, one way. The target is not told and keeps receiving
    /// from anyone, and connecting again just changes the destination
    /// (`unix_dgram_connect` has no `EISCONN`).
    pub fn connect_dgram(&self, path: &str) -> LxResult<()> {
        let target = Self::resolve_dgram(path, &self.inner)?;
        let (target_cred, target_tid) = {
            let t = target.inner.lock();
            (t.cred, t.cred_tid)
        };
        let mut inner = self.inner.lock();
        inner.peer_cred = target_cred;
        inner.peer_tid = target_tid;
        inner.peer = Some(Arc::downgrade(&target.inner));
        inner.peer_closed = false;
        inner.connected = true;
        // The old peer's `Drop` may have left READABLE|CLOSED on the bus.
        inner.clear_stale_readable();
        Ok(())
    }

    /// The name of the live socket bound with node `node` (`(dev,
    /// inode)`), whatever path reached the node: see `Registry::by_node`.
    pub fn name_of_node(node: (usize, usize)) -> Option<String> {
        let found = REGISTRY.lock().by_node(node);
        // The socket is dropped here, outside the registry lock: its `Drop`
        // takes that lock.
        found.map(|(path, _sock)| path)
    }

    /// Look up a registered socket by path.
    pub fn lookup(path: &str) -> Option<Arc<Self>> {
        // No sweep: a dead name does not upgrade (`Registry::get`).
        REGISTRY.lock().get(path)
    }

    /// Remove a registration, but ONLY if its socket is already dead.
    ///
    /// This is identity-checked on purpose. `sys_connect` stamps the
    /// LISTENER's path onto every accepted server-side socket (so
    /// getsockname works), and `dup()` creates additional droppable handles
    /// carrying the same path. An unconditional remove-by-key meant the
    /// first accepted connection the server closed evicted the LISTENER's
    /// own registry entry: from that moment every new connect() failed
    /// ECONNREFUSED while the server was alive and serving — exactly the
    /// "some Wayland clients connect, later ones are refused" flakiness
    /// seen at desktop-session start. A dropping socket can never upgrade
    /// its own Weak (strong count already 0), so "entry is dead" is
    /// equivalent to "entry is me (or stale)": the live listener's entry
    /// survives any same-path sibling's death.
    pub fn unregister(path: &str) {
        let mut registry = REGISTRY.lock();
        if registry.is_dead(path) {
            registry.remove(path);
        }
    }

    /// `connect(2)` of a stream or seqpacket socket to the listener at
    /// `path` (`unix_stream_connect`): build the server's end, wire it to
    /// `client` and queue it for `accept`, all under the listener's lock,
    /// so a full queue is seen by exactly the connects that would overfill
    /// it. Wiring at connect time lets the client send its first bytes
    /// (the X11 handshake, say) before the server accepts.
    ///
    /// A full queue (`unix_recvq_full`: more than the backlog) is `EAGAIN`
    /// for a non-blocking client; a blocking one waits for an `accept` to
    /// make room (`unix_wait_for_peer`), for `SO_SNDTIMEO` at most. The
    /// queue used to take every connection: a loop of connect-and-close
    /// against a listener that never accepts grew the kernel heap without
    /// bound.
    pub async fn connect_stream(client: &Arc<Self>, path: &str) -> LxResult<()> {
        // What the server's end will report of us (`init_peercred(newsk)`
        // in `unix_stream_connect`): who we are now, not later.
        client.snapshot_cred();
        let mut until = Until::default();
        loop {
            // `unix_find_other` matches the socket type before anything
            // asks whether it listens: a stream connecting to a datagram
            // socket's address is `EPROTOTYPE`, not `ECONNREFUSED`. An
            // abstract name is hashed with its type (`unix_abstract_hash`),
            // so one of another type is not found at all: `ECONNREFUSED`
            // (gVisor `ConnectWithWrongType`).
            if let Some(other) = Self::lookup(path) {
                if other.sock_type() != client.sock_type() {
                    return Err(if path.starts_with('\0') {
                        LxError::ECONNREFUSED
                    } else {
                        LxError::EPROTOTYPE
                    });
                }
            }
            // Already connected is `EISCONN`, a listener `EINVAL`.
            client.may_connect()?;
            let server = Self::resolve_listener(path)?;
            let server_side = Self::new();
            server_side.set_path(server.bound_path());
            server_side.set_socket_type(server.sock_type());
            // `unix_stream_connect` copies the listener's `SO_PASSCRED`
            // onto the new end (`unix_sock_inherit_flags`): what `accept`
            // returns has it too (gVisor `InheritPasscred`).
            let passcred = server.inner.lock().passcred;
            server_side.inner.lock().passcred = passcred;
            // The client's SO_PEERCRED reads this end's owner. Left at 0 it
            // named no process, so the client saw uid -1: Abyss's ec-ipc
            // refuses a socket "owned by uid 4294967295, not 0".
            server_side.set_owner_pid(server.owner_pid());
            // `copy_peercred(sk, other)`: the client sees the credentials
            // the listener took at `listen`.
            let (listener_cred, listener_tid) = {
                let si = server.inner.lock();
                (si.cred, si.cred_tid)
            };
            {
                let mut ss = server_side.inner.lock();
                ss.cred = listener_cred;
                ss.cred_tid = listener_tid;
            }
            {
                let mut si = server.inner.lock();
                // `unix_stream_connect`: not listening any more, or shut
                // down for reading, is `ECONNREFUSED`.
                if !si.is_listening || si.read_closed {
                    return Err(LxError::ECONNREFUSED);
                }
                if si.accept_queue.len() <= si.backlog {
                    si.accept_queue
                        .try_reserve(1)
                        .map_err(|_| LxError::ENOMEM)?;
                    // Locks the client and the new end, never the listener:
                    // the client is neither listening nor connected, so no
                    // path takes its lock and then this one.
                    Self::connect_pair(client, &server_side);
                    si.accept_queue.push_back(server_side);
                    si.eventbus.set(Event::READABLE);
                    return Ok(());
                }
            }
            drop(server_side);
            // Only the queue is waited on: holding the listener itself would
            // keep its last close from happening, and from waking us.
            let listener = server.inner.clone();
            drop(server);
            let until = {
                let ci = client.inner.lock();
                if ci.flags.contains(OpenFlags::NON_BLOCK) {
                    return Err(LxError::EAGAIN);
                }
                until.of(&ci.patience.send)
            };
            UnixEventWait {
                inner: listener,
                mask: Event::WRITABLE,
                ready: Some(accept_room),
                sub_id: None,
                timer: None,
                signal: crate::sync::SignalWake::new(),
                parked: false,
                until,
            }
            .await?;
        }
    }

    /// Push an already-wired server-side endpoint into this server's accept
    /// queue, to be handed out by the next `accept()`.
    pub fn push_accept(self: &Arc<Self>, peer: Arc<UnixSocketState>) {
        let mut inner = self.inner.lock();
        inner.accept_queue.push_back(peer);
        inner.eventbus.set(Event::READABLE);
    }

    /// Set the local bound path (used to label the server side of a pair).
    pub fn set_path(&self, path: String) {
        self.inner.lock().path = path;
    }

    /// The permission bits of the socket's own inode (see `UnixInner::perm`).
    pub fn perm(&self) -> u16 {
        self.inner.lock().perm
    }

    /// `setsockopt(SOL_SOCKET, opt)` for the options [`SockBufs`] keeps, or
    /// `None` for another one. A new `SO_SNDBUF` becomes the bound of the
    /// peer's stream queue at once, and a writer waiting for room is woken
    /// to look at it.
    fn set_buf_option(&self, opt: usize, data: &[u8]) -> Option<SysResult> {
        let int = |data: &[u8]| -> LxResult<i32> {
            data.get(..4)
                .map(|b| i32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
                .ok_or(LxError::EINVAL)
        };
        let mut inner = self.inner.lock();
        let set = match opt {
            SO_SNDBUF | SO_SNDBUFFORCE | SO_RCVBUF | SO_RCVBUFFORCE => match int(data) {
                Ok(v) => {
                    inner.bufs.set_size(opt, v);
                    Ok(0)
                }
                Err(e) => Err(e),
            },
            SO_RCVLOWAT => int(data).map(|v| {
                // `sock_setsockopt`: a negative mark is `INT_MAX`, zero is 1.
                inner.bufs.rcvlowat = match v {
                    v if v < 0 => i32::MAX as u32,
                    0 => 1,
                    v => v as u32,
                };
                0
            }),
            SO_NO_CHECK => int(data).map(|v| {
                inner.bufs.no_check = v != 0;
                0
            }),
            SO_LINGER => {
                if data.len() < 8 {
                    Err(LxError::EINVAL)
                } else {
                    let on = int(&data[..4]).unwrap_or(0) != 0;
                    let secs = int(&data[4..8]).unwrap_or(0);
                    // Turning it off leaves the time as it was.
                    inner.bufs.linger = if on {
                        (true, secs)
                    } else {
                        (false, inner.bufs.linger.1)
                    };
                    Ok(0)
                }
            }
            _ => return None,
        };
        if set.is_ok() && matches!(opt, SO_SNDBUF | SO_SNDBUFFORCE) {
            let sndbuf = inner.bufs.sndbuf;
            let peer = inner.live_peer();
            drop(inner);
            if let Some(peer) = peer {
                peer.lock().queue_cap = sndbuf;
            }
            pulse_writable(&mut self.inner.lock().eventbus);
        }
        Some(set)
    }

    /// The bytes in the live peer's queue, which on a connected pair are
    /// the ones this end wrote and the peer has not read.
    /// `SO_ATTACH_BPF` (an `int`, the fd of a socket filter program) and
    /// `SO_DETACH_BPF` (= `SO_DETACH_FILTER`). `None` for another option.
    /// Classic `SO_ATTACH_FILTER` is not taken: `ENOPROTOOPT`, so that a
    /// caller knows its filter is not running rather than believing it is.
    fn set_filter_option(&self, opt: usize, data: &[u8]) -> Option<SysResult> {
        const SO_ATTACH_FILTER: usize = 26;
        const SO_DETACH_FILTER: usize = 27;
        const SO_LOCK_FILTER: usize = 44;
        const SO_ATTACH_BPF: usize = 50;
        match opt {
            SO_ATTACH_BPF => Some((|| {
                if data.len() < 4 {
                    return Err(LxError::EINVAL);
                }
                let fd = i32::from_ne_bytes([data[0], data[1], data[2], data[3]]);
                let prog = crate::bpf::socket_filter_by_fd(fd)?;
                self.inner.lock().filter = Some(prog);
                Ok(0)
            })()),
            SO_DETACH_FILTER => Some(match self.inner.lock().filter.take() {
                Some(_) => Ok(0),
                None => Err(LxError::ENOENT),
            }),
            SO_ATTACH_FILTER | SO_LOCK_FILTER => Some(Err(LxError::ENOPROTOOPT)),
            _ => None,
        }
    }

    pub fn unread_by_peer(&self) -> usize {
        let peer = self.inner.lock().live_peer();
        peer.map_or(0, |peer| peer.lock().buffer.len())
    }

    /// `fchmod(2)` on the socket: the new permission bits of its inode.
    pub fn set_perm(&self, mode: u16) {
        self.inner.lock().perm = mode & 0o7777;
    }

    /// The local bound path.
    pub fn bound_path(&self) -> String {
        self.inner.lock().path.clone()
    }

    /// The sockets and epolls this socket holds, for the collector: the
    /// ones in its queued `SCM_RIGHTS` batches and its unaccepted
    /// connections, one entry per reference.
    fn held_nodes(&self) -> Vec<Arc<dyn FileLike>> {
        let inner = self.inner.lock();
        let mut out: Vec<Arc<dyn FileLike>> = Vec::new();
        for (_, batch, _, nodes) in &inner.pending_fds {
            if nodes.is_some() {
                out.extend(batch.iter().filter(|f| gc::is_node(f)).cloned());
            }
        }
        out.extend(
            inner
                .accept_queue
                .iter()
                .map(|c| c.clone() as Arc<dyn FileLike>),
        );
        out
    }

    /// Empty what a garbage socket holds (`unix_gc`'s `hitlist`): the
    /// batches in its queue and its unaccepted connections. Handed back to
    /// be dropped with no lock held.
    fn purge_for_gc(&self) -> (VecDeque<PendingFds>, VecDeque<Arc<UnixSocketState>>) {
        let mut inner = self.inner.lock();
        (
            core::mem::take(&mut inner.pending_fds),
            core::mem::take(&mut inner.accept_queue),
        )
    }

    /// The pid recorded by [`Self::set_owner_pid`]. `connect` copies a
    /// listener's into the server end it builds, so the client's
    /// `SO_PEERCRED` names the server process (Linux: `unix_stream_connect`
    /// copies the listener's `sk_peer_cred` into the new socket).
    pub fn owner_pid(&self) -> i32 {
        self.inner.lock().owner_pid
    }
}

impl UnixSocketState {
    /// A read with no control buffer: `Socket::read`, and `read(2)` with
    /// `nameless`.
    async fn read_plain(&self, data: &mut [u8], flags: RecvFlags) -> (LxResult<usize>, Endpoint) {
        let mut due = VecDeque::new();
        let read = self.read_core(data, flags, &mut due, &mut Vec::new()).await;
        // Nobody collects them here: closed now, as `scm_destroy` closes
        // what a read without a control buffer detached.
        drop(due);
        read
    }

    /// The read behind `Socket::read`, `peek` and `recv_msg`. The fd
    /// batches whose messages this read reaches are detached into `due`
    /// under the same lock hold that consumes the bytes, so they belong to
    /// this call and to no other: a second reader cannot take them, nor a
    /// later read find them. The caller drops them (closing the files) with
    /// no lock held, since a passed socket's `Drop` may lock this one.
    ///
    /// With `flags.peek` nothing is consumed: the bytes, the record and
    /// the descriptors stay queued, and `peeked` gets a second reference to
    /// each descriptor the read reaches, which `recvmsg` installs as new
    /// descriptors of the caller (`unix_peek_fds`: `scm_fp_dup`). The plain
    /// path pays one untaken branch for it.
    async fn read_core(
        &self,
        data: &mut [u8],
        flags: RecvFlags,
        due: &mut VecDeque<PendingFds>,
        peeked: &mut Vec<Arc<dyn FileLike>>,
    ) -> (LxResult<usize>, Endpoint) {
        let mut until = Until::default();
        loop {
            let mut inner = self.inner.lock();
            // Who sent a message is named where one is read; an EOF or an
            // error names nobody (Linux leaves `msg_namelen` at 0 then).
            inner.msg_trunc = false;

            // `unix_stream_read_generic`: `if (sk->sk_state != TCP_ESTABLISHED)
            // return -EINVAL;` -- a socket that was never connected (or is a
            // listener) has no stream to read from. Parking here instead, as
            // this used to, was a hang: nothing can ever wake a reader on a
            // socket with no peer to write to it. `connected` is set by every
            // wiring path (`connect_pair`, `mark_connected`) and stays set
            // after the peer goes away, so this only names the never-wired.
            // A datagram socket is the exception: it receives from whoever
            // sends to its address, connected or not.
            if !inner.connected && !inner.is_dgram() {
                return (Err(LxError::EINVAL), Endpoint::Unix(String::new()));
            }

            // Queued bytes come out before a receive-side shutdown is honoured:
            // Linux only reports `RCV_SHUTDOWN` as EOF once the receive queue
            // is empty (`unix_stream_read_generic` peeks the queue first). The
            // old order answered `shutdown(SHUT_RD)` with 0 straight away and
            // silently dropped whatever the peer had already sent.
            let empty_head = inner
                .empty_msgs
                .front()
                .is_some_and(|(at, _)| *at == inner.total_read);
            if !inner.buffer.is_empty() || empty_head {
                // Records already read past are spent (a stream read before
                // the type was known, say); drop them so the head is current.
                while inner
                    .records
                    .front()
                    .is_some_and(|end| *end <= inner.total_read)
                {
                    inner.records.pop_front();
                }
                let available = match inner.records.front() {
                    // A message of no bytes comes before the bytes of the
                    // next one, which start where it stands.
                    _ if empty_head => 0,
                    _ if inner.sock_type == SocketType::SOCK_STREAM => inner.stream_read_limit(),
                    Some(end) => (*end - inner.total_read).min(inner.buffer.len()),
                    None => inner.stream_read_limit(),
                };
                let len = core::cmp::min(data.len(), available);
                // `MSG_TRUNC` on a message: the answer is the whole
                // message, and a read (not a peek) takes all of it, as
                // `unix_dgram_recvmsg` frees the skb whatever it copied. A
                // stream has no message to measure and ignores the flag,
                // as `unix_stream_read_generic` does.
                let whole = flags.trunc
                    && inner.sock_type != SocketType::SOCK_STREAM
                    && !inner.records.is_empty();
                let answer = if whole { available } else { len };
                // A message read into less room than it has is cut, and the
                // caller told so in `msg_flags` (`MSG_TRUNC`); a read, not a
                // peek, takes all of it (`unix_dgram_recvmsg` frees the skb
                // whatever it copied). The rest used to wait at the head for
                // the next read, which Linux never hands out (gVisor
                // `SplitRecv`, `RecvmsgMsghdrFlagMsgTrunc`).
                let message = inner.sock_type != SocketType::SOCK_STREAM
                    && (empty_head || !inner.records.is_empty());
                let cut = message && len < available;
                inner.msg_trunc = cut;
                let consume = if cut { available } else { len };
                // Who sent this message, which `recvfrom` reports. A
                // datagram's sender is in `dgram_sources`; a connected
                // stream or seqpacket end's is its peer (`unix_copy_addr`).
                // A caller with nowhere to put it gets an empty name, which
                // costs no allocation: `read(2)` on a stream is the hot path.
                let source = if inner.is_dgram() {
                    let at = inner.total_read;
                    while inner.dgram_sources.len() > 1 && inner.dgram_sources[1].0 <= at {
                        inner.dgram_sources.pop_front();
                    }
                    let name = match inner.dgram_sources.front() {
                        Some((offset, name)) if *offset <= at && !flags.nameless => name.clone(),
                        _ => String::new(),
                    };
                    name
                } else if flags.nameless {
                    String::new()
                } else {
                    inner.peer_name.clone()
                };
                // Bulk copy from the deque's two contiguous halves instead of a
                // per-byte pop_front loop: every Wayland/D-Bus message crosses
                // here, and the byte loop made each one O(n) branchy work under
                // an IRQ-disabling lock.
                let (front, back) = inner.buffer.as_slices();
                if len <= front.len() {
                    data[..len].copy_from_slice(&front[..len]);
                } else {
                    data[..front.len()].copy_from_slice(front);
                    data[front.len()..len].copy_from_slice(&back[..len - front.len()]);
                }
                if flags.peek {
                    // The descriptors this read would have taken -- those of
                    // every message whose first byte it reaches -- copied,
                    // and left where they are.
                    let reach = inner.total_read + len;
                    let reached = || {
                        inner
                            .pending_fds
                            .iter()
                            .take_while(move |(offset, ..)| *offset < reach)
                    };
                    // A copy of a queued socket is a reference the collector
                    // must not miss (`unix_peek_fds` takes `unix_gc_lock`).
                    let _change = reached()
                        .any(|(.., nodes)| nodes.is_some())
                        .then(gc::EdgeChange::begin);
                    for (_, batch, ..) in reached() {
                        if peeked.try_reserve(batch.len()).is_err() {
                            break;
                        }
                        peeked.extend(batch.iter().cloned());
                    }
                    return (Ok(answer), Endpoint::Unix(source));
                }
                let len = answer;
                let was_full = inner.send_space() == 0;
                inner.buffer.drain(..consume);
                inner.charges.release(consume);
                inner.total_read += consume;
                // The descriptors of every message this read reached:
                // Linux hands `UNIXCB(skb).fp` to the read that consumes
                // the skb (`unix_detach_fds`).
                // A stream read of no bytes still takes the descriptors of
                // the message at the head, as `unix_stream_read_generic`
                // detaches them from the skb it reaches whatever it copies
                // (gVisor `ZeroLengthRecvReceivesFD`).
                // A message of no bytes takes the batch sent with it, which
                // stands at its own offset (gVisor `ZeroLengthSendWithFD`).
                let empty_with_fds =
                    empty_head && inner.empty_msgs.pop_front().is_some_and(|(_, fds)| fds);
                let reach =
                    if (len == 0 && inner.sock_type == SocketType::SOCK_STREAM) || empty_with_fds {
                        inner.total_read + 1
                    } else {
                        inner.total_read
                    };
                if inner
                    .pending_fds
                    .front()
                    .is_some_and(|(offset, ..)| *offset < reach)
                {
                    // Sockets or epolls leaving a queue for this reader:
                    // the collector must not count them in both places.
                    let _change = inner
                        .pending_fds
                        .iter()
                        .take_while(|(offset, ..)| *offset < reach)
                        .any(|(.., nodes)| nodes.is_some())
                        .then(gc::EdgeChange::begin);
                    *due = inner.take_fds_before(reach);
                }
                if inner.buffer.is_empty() && inner.empty_msgs.is_empty() {
                    inner.eventbus.clear(Event::READABLE);
                    // A queue that once held megabytes kept its block for as
                    // long as the socket lived, uncharged: a browser's IPC
                    // channels, each a few MiB of kernel heap at rest.
                    // Dropped whole rather than shrunk: `shrink_to` allocates
                    // the smaller block first, under this lock, on a heap
                    // that may be short; an empty queue allocates nothing.
                    if inner.buffer.capacity() > BUFFER_KEPT {
                        inner.buffer = VecDeque::new();
                    }
                }
                // A writer parks only once it has seen the queue full (its
                // `write` got `EAGAIN`, `UnixPollWait` found no room), so a
                // drain from full is the one that has anyone to wake. The
                // wake goes to the *peer's* bus, after our lock is released.
                // A message writer parks on less room than it needs instead,
                // and is woken by the drain that makes that much.
                let room_made =
                    inner.msg_room_need != 0 && inner.send_space() >= inner.msg_room_need;
                if room_made {
                    inner.msg_room_need = 0;
                }
                let peer = if was_full || room_made {
                    inner.live_peer()
                } else {
                    None
                };
                // A datagram that did not fit waits on any drain, full or
                // not: it may have needed more room than was left.
                let waiters = if inner.room_waiters.is_empty() {
                    None
                } else {
                    Some(core::mem::take(&mut inner.room_waiters))
                };
                drop(inner);
                if let Some(peer) = peer {
                    pulse_writable(&mut peer.lock().eventbus);
                }
                if let Some(waiters) = waiters {
                    wake_room_waiters(waiters);
                }
                return (Ok(len), Endpoint::Unix(source));
            }

            // `sock_error` before `RCV_SHUTDOWN`, as
            // `unix_stream_read_generic` asks them on an empty queue.
            if inner.reset {
                inner.reset = false;
                return (Err(LxError::ECONNRESET), Endpoint::Unix(String::new()));
            }

            if inner.read_closed {
                return (Ok(0), Endpoint::Unix(String::new()));
            }

            // EOF: peer gone. Not for a datagram socket, whose peer's
            // close or `SHUT_WR` ends nothing here (`unix_release_sock`
            // shuts down only a stream or seqpacket peer): it waits, as
            // Linux does (gVisor `ReadOneSideClosed`).
            if inner.peer_gone() && inner.connected && !inner.is_dgram() {
                return (Ok(0), Endpoint::Unix(String::new()));
            }

            if flags.dontwait || inner.flags.contains(OpenFlags::NON_BLOCK) {
                return (Err(LxError::EAGAIN), Endpoint::Unix(String::new()));
            }
            let until = until.of(&inner.patience.receive);
            // Nothing to read and no EOF: a READABLE or CLOSED still on the
            // bus is stale and would end the wait below at once, every time.
            inner.clear_stale_readable();

            drop(inner);
            // Park on the eventbus until a peer write / shutdown / close flips
            // READABLE (or CLOSED); the loop re-validates the condition after
            // each wake. Event-driven, so a blocked reader resumes on the very
            // write instead of on a retry timer.
            if let Err(err) = (UnixEventWait {
                inner: self.inner.clone(),
                mask: Event::READABLE | Event::CLOSED,
                ready: None,
                sub_id: None,
                timer: None,
                signal: crate::sync::SignalWake::new(),
                parked: false,
                until,
            })
            .await
            {
                return (Err(err), Endpoint::Unix(self.inner.lock().path.clone()));
            }
        }
    }
}

impl UnixSocketState {
    /// `POLLHUP`, as `unix_poll` and `unix_dgram_poll` set it: both
    /// directions shut (`sk_shutdown == SHUTDOWN_MASK`), or a stream or
    /// seqpacket socket in `TCP_CLOSE`, neither connected nor listening.
    ///
    /// A stream end's receive side is shut by its own `SHUT_RD` and by the
    /// peer's `SHUT_WR` or close (`peer_closed`); its send side by its own
    /// `SHUT_WR`, the peer's `SHUT_RD` and the peer's close. A datagram
    /// socket's only by its own `shutdown`: `unix_shutdown` touches the
    /// other end for the connection-oriented types alone.
    fn hangup(&self) -> bool {
        let (closed, rcv, snd, peer) = {
            let i = self.inner.lock();
            if i.is_dgram() {
                return i.read_closed && i.write_closed;
            }
            let peer_dead = i.connected && i.peer.as_ref().is_none_or(|w| w.strong_count() == 0);
            (
                !i.connected && !i.is_listening,
                i.read_closed || i.peer_closed,
                i.write_closed || peer_dead,
                i.live_peer(),
            )
        };
        // The peer's lock with ours released (see `write`).
        closed || (rcv && (snd || peer.is_some_and(|p| p.lock().read_closed)))
    }
}

impl Drop for UnixSocketState {
    fn drop(&mut self) {
        let path = self.inner.lock().path.clone();
        if !path.is_empty() {
            Self::unregister(path.as_str());
        }
        // EOF notification: when the last handle sharing this end drops (dup()s
        // and SCM_RIGHTS-passed fds share `inner`), mark the peer closed and
        // wake anything parked on its eventbus. Blocking readers and pollers
        // are event-driven now, so without this they would never notice a peer
        // that vanished without calling shutdown().
        if Arc::strong_count(&self.inner) == 1 {
            let (peer, waiters, unread) = {
                let mut inner = self.inner.lock();
                let waiters = core::mem::take(&mut inner.room_waiters);
                let unread = !inner.is_dgram() && !inner.buffer.is_empty();
                (
                    inner.peer.as_ref().and_then(|w| w.upgrade()),
                    waiters,
                    unread,
                )
            };
            // Only an end that points back at us loses its peer. A datagram
            // socket we merely sent to (a one-way `connect`) was never ours
            // to close: telling it so made its poll say POLLIN forever.
            if let Some(peer) = peer {
                let mut pi = peer.lock();
                if pi.peer_is(&self.inner) {
                    pi.peer_closed = true;
                    // Closed with bytes it never read: the peer is reset.
                    if unread {
                        pi.reset = true;
                    }
                    // A datagram peer has nothing to wake for: its reads
                    // and polls do not end on our close, and a bit left on
                    // its bus would make every wait there spin.
                    if !pi.is_dgram() {
                        pi.eventbus.set(Event::READABLE | Event::CLOSED);
                    }
                }
            }
            // Senders waiting for room here learn on their next try that
            // there is nobody to send to.
            wake_room_waiters(waiters);
        }
        // A listener going away: a connect parked on its full queue holds
        // `inner` (so the count below is not 1) and must look again, and
        // find nobody listening. The unaccepted connections go now, with
        // no lock held, as they would have with `inner`.
        let unaccepted = {
            let mut inner = self.inner.lock();
            if inner.is_listening {
                inner.is_listening = false;
                pulse_writable(&mut inner.eventbus);
                // As `accept` and the collector's purge take them out.
                let _change = (!inner.accept_queue.is_empty()).then(gc::EdgeChange::begin);
                core::mem::take(&mut inner.accept_queue)
            } else {
                VecDeque::new()
            }
        };
        drop(unaccepted);
    }
}

/// Future that resolves once the socket's eventbus carries any bit of `mask`.
///
/// The bits are checked under the same `UnixInner` lock that every writer
/// holds while `set()`ing them, so a transition between the check and the
/// waker subscription cannot be lost. Used by the blocking `read`/`accept`
/// paths, which re-validate their own condition after each wake.
struct UnixEventWait {
    inner: Arc<Mutex<UnixInner>>,
    mask: Event,
    /// When set, what makes the wait Ready instead of a bit of `mask` on
    /// the bus: `mask` then only names the transitions that wake it to
    /// look, which may be pulses ([`pulse_writable`]) that leave no bit.
    ready: Option<fn(&UnixInner) -> bool>,
    sub_id: Option<u64>,
    /// Backstop timer slot (`timer_waker`): armed once while Pending; re-polls
    /// only refresh the waker. Drop/`take()` cancel so a late tick cannot wake
    /// a finished task — the lunarbar null fn-ptr `#PF` (`rip=0x3` in
    /// `timer_tick`) after Wayland sessions.
    timer: Option<kernel_hal::timer_waker::TimerWakerSlot>,
    /// The place this wait has on its thread to be woken by a signal:
    /// while it has one, no backstop timer is armed.
    signal: crate::sync::SignalWake,
    /// Whether the last poll left the waker with the thread, so that a wake
    /// the tick finds is a lost one and not a look for a signal.
    parked: bool,
    /// When the wait gives up with `EAGAIN` (`SO_RCVTIMEO`), if it does.
    until: Option<Duration>,
}

impl Drop for UnixEventWait {
    fn drop(&mut self) {
        if let Some(id) = self.sub_id.take() {
            self.inner.lock().eventbus.unsubscribe(id);
        }
        kernel_hal::timer_waker::kill_timer_waker(&mut self.timer);
    }
}

impl Future for UnixEventWait {
    /// `Err` when the wait was interrupted -- a signal, a kill, the process
    /// exiting. The event bus reports only what the SOCKET does, so without
    /// this the wait could not be ended by anything that happens to the
    /// waiter, and a client parked on an idle Wayland or D-Bus connection
    /// survived every attempt to kill it.
    type Output = LxResult<()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        {
            let mut inner = this.inner.lock();
            let ready = match this.ready {
                Some(ready) => ready(&inner),
                None => !(inner.eventbus.events() & this.mask).is_empty(),
            };
            if ready {
                if let Some(id) = this.sub_id.take() {
                    // Ready, and our callback still listed: the bus never
                    // fired it and the insurance tick is what woke us.
                    if this.parked
                        && inner.eventbus.is_subscribed(id)
                        && this.timer.as_ref().is_some_and(|t| t.is_done())
                    {
                        crate::sync::note_lost_wake(
                            "unix socket",
                            inner.eventbus.events(),
                            this.mask,
                        );
                    }
                    inner.eventbus.unsubscribe(id);
                }
                kernel_hal::timer_waker::kill_timer_waker(&mut this.timer);
                return Poll::Ready(Ok(()));
            }
            // Not `sub_id.is_none()`: one-shot callback; see `EventBusFuture`.
            let live = this
                .sub_id
                .map(|id| inner.eventbus.is_subscribed(id))
                .unwrap_or(false);
            if !live {
                this.sub_id = None;
                this.sub_id =
                    crate::sync::subscribe_waker(&mut inner.eventbus, this.mask, cx.waker());
            }
        }
        // Nothing on the socket. Before parking again, ask whether this
        // thread is still supposed to be waiting at all: the bus only reports
        // what the socket does, so this is the only thing here that can answer
        // a signal or a kill. Checked AFTER the readiness test, deliberately:
        // Linux serves a read it can serve now and synthesises EINTR only when
        // it would otherwise block.
        //
        // The waker is left with the thread before the look
        // (`SignalWake::check`), so a signal queued after it wakes this
        // wait by itself.
        let (interrupted, parked) = this.signal.check(cx.waker());
        if let Err(err) = interrupted {
            if let Some(id) = this.sub_id.take() {
                this.inner.lock().eventbus.unsubscribe(id);
            }
            kernel_hal::timer_waker::kill_timer_waker(&mut this.timer);
            return Poll::Ready(Err(err));
        }
        this.parked = parked;
        // `SO_RCVTIMEO` ran out: `sock_rcvtimeo`'s answer is `EAGAIN`.
        if let Some(until) = this.until {
            if kernel_hal::timer::timer_now() >= until {
                if let Some(id) = this.sub_id.take() {
                    this.inner.lock().eventbus.unsubscribe(id);
                }
                kernel_hal::timer_waker::kill_timer_waker(&mut this.timer);
                return Poll::Ready(Err(LxError::EAGAIN));
            }
        }
        // Backstop. For a wait the thread did not take, nothing on the bus
        // ever fires for a signal, so this tick is what bounds how late a
        // `kill` can be. For one it took, the signal wakes it by itself, but
        // a wake lost between the peer's write and this wait is still only
        // ended by a tick: removing it (2026-11-17) left a Wayland client
        // asleep until something else happened on its socket, and the GPU
        // desktop froze for tens of seconds. See `LOST_WAKE_TICK_MS`. Arm
        // once; refresh waker on re-poll — never push a fresh `timer_set`
        // every Pending (that was the churn behind the desktop null fn-ptr
        // #PF).
        let tick_ms = if parked {
            crate::sync::LOST_WAKE_TICK_MS
        } else {
            20
        };
        // The parked insurance tick goes on the `NOHZ=1` grid; the 20 ms one
        // bounds how late a signal is, and stays exact.
        let mut deadline = if parked {
            kernel_hal::nohz::backstop_after(Duration::from_millis(tick_ms))
        } else {
            kernel_hal::timer::deadline_after(Duration::from_millis(tick_ms))
        };
        if let Some(until) = this.until {
            deadline = deadline.min(until);
        }
        if !kernel_hal::timer_waker::ensure_timer_waker(&mut this.timer, deadline, cx) {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }
}

/// Future behind [`FileLike::async_poll`]: resolves with the poll status once
/// any *requested* readiness (or an EOF/error condition) holds, parking a
/// waker on the eventbus meanwhile. This is what lets `poll`/`select`/`epoll`
/// wake on the very write that makes a Wayland socket readable, instead of
/// noticing it on the multiplex fallback tick.
struct UnixPollWait<'a> {
    sock: &'a UnixSocketState,
    events: PollEvents,
    /// Subscription id from [`EventBus::subscribe`], if a waker is parked.
    /// Must be unsubscribed on Ready/`Drop`: poll/epoll re-scan creates a
    /// fresh future every pass, and without cleanup a POLLIN waiter that
    /// correctly ignores latched WRITABLE would leave an orphan callback per
    /// scan — filling the bus and corrupting the heap (observed as #DF in
    /// `__from_user` when labwc started parking for real).
    sub_id: Option<u64>,
    /// When the wait gives up with `EAGAIN`: `SO_SNDTIMEO` for a write
    /// that found no room, `SO_RCVTIMEO` for a read (`splice`).
    until: Option<Duration>,
    /// What wakes the wait at `until`.
    timer: Option<kernel_hal::timer_waker::TimerWakerSlot>,
    /// For `POLLOUT`: the room needed, the size of the message a blocking
    /// `sendmsg` on a message socket waits to send (`wait_send_room`); 0
    /// for any room, as `poll(2)` asks, which does not know the size.
    need: usize,
}

impl Drop for UnixPollWait<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.sub_id.take() {
            self.sock.inner.lock().eventbus.unsubscribe(id);
        }
        kernel_hal::timer_waker::kill_timer_waker(&mut self.timer);
    }
}

impl Future for UnixPollWait<'_> {
    type Output = LxResult<PollStatus>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        // Everything that lives under our own lock: read-side readiness, and
        // the waker subscription. For POLLOUT the deciding state (room in the
        // peer's queue) lives under the *peer's* lock, which must not be taken
        // inside ours; so the waker is parked FIRST and the peer looked at
        // second. A drain that lands between the look and the park would be
        // a lost wake (the pulse is a transition, not a latch); one that
        // lands after the park fires the waker, and one before it is seen by
        // the look.
        let (ready, write_closed, peer, retry_at) = {
            let mut inner = this.sock.inner.lock();
            let peer_gone = inner.peer_gone();
            let free_dgram = inner.may_send_by_address();
            let readable = !inner.buffer.is_empty()
                || !inner.empty_msgs.is_empty()
                || (inner.is_listening && !inner.accept_queue.is_empty())
                || inner.read_closed
                || (peer_gone && !inner.is_dgram());
            let want_read = this.events.wants_read();
            let want_write = this.events.wants_write();
            let ready = (want_read && readable)
                || (want_write && (peer_gone || free_dgram))
                || (!want_read && !want_write);
            if ready {
                if let Some(id) = this.sub_id.take() {
                    inner.eventbus.unsubscribe(id);
                }
            } else {
                // Not readable: a READABLE/CLOSED left on the bus is stale,
                // and the subscription below would fire on it at once.
                if !readable {
                    inner.clear_stale_readable();
                }
                // Not `sub_id.is_none()`: one-shot callback; see `EventBusFuture`.
                // Without this a drained peer leaves poll/epoll Pending forever.
                let live = this
                    .sub_id
                    .map(|id| inner.eventbus.is_subscribed(id))
                    .unwrap_or(false);
                if !live {
                    this.sub_id = None;
                    // Wake only for events we actually asked for. connect_pair
                    // latches WRITABLE and EventBus::subscribe fires immediately on
                    // already-set flags: if the callback also matched WRITABLE while
                    // the waiter only wanted POLLIN, every fresh async_poll (poll/
                    // epoll re-scan creates a new future) woke the task with no
                    // data → busy-spin shared across labwc/seatd/lunarbg/lunarbar.
                    // Same mask contract as EventBusFuture (used by read()).
                    let mut wake_mask = Event::CLOSED | Event::ERROR;
                    if want_read {
                        wake_mask |= Event::READABLE;
                    }
                    if want_write {
                        wake_mask |= Event::WRITABLE;
                    }
                    this.sub_id =
                        crate::sync::subscribe_waker(&mut inner.eventbus, wake_mask, cx.waker());
                }
            }
            let peer = if !ready && want_write {
                inner.live_peer()
            } else {
                None
            };
            let retry_at = if want_write {
                inner.room_retry_at
            } else {
                None
            };
            (ready, inner.write_closed, peer, retry_at)
        };
        // POLLOUT with a live peer: ready once a write would not block. A
        // message that does not fit yet records itself on the peer, under
        // the lock its drain takes, after our waker was parked: the drain
        // that makes the room wakes us.
        let need = this.need;
        let ready = ready
            || peer.is_some_and(|peer| {
                let mut pi = peer.lock();
                let queue = PeerQueue {
                    need,
                    ..pi.as_peer_queue()
                };
                let fits = write_would_not_block(write_closed, Some(queue));
                if !fits && need > queue.space {
                    note_room_need(&mut pi, need);
                }
                fits
            });
        if !ready {
            let now = kernel_hal::timer::timer_now();
            // A datagram sender its full target could not list has no drain
            // to wake it: it looks again on a tick. Moved on under the lock
            // once it has passed, so that every poll in between arms the
            // same deadline rather than a new timer each.
            let tick = retry_at.map(|t| {
                if t > now {
                    return t;
                }
                let next = kernel_hal::timer::deadline_after(ROOM_RETRY);
                let mut inner = this.sock.inner.lock();
                if inner.room_retry_at.is_some() {
                    inner.room_retry_at = Some(next);
                }
                next
            });
            let deadline = match (this.until, tick) {
                (Some(until), Some(tick)) => until.min(tick),
                (until, tick) => match until.or(tick) {
                    Some(deadline) => deadline,
                    None => return Poll::Pending,
                },
            };
            if this.until.is_none_or(|until| now < until) {
                if !kernel_hal::timer_waker::ensure_timer_waker(&mut this.timer, deadline, cx) {
                    cx.waker().wake_by_ref();
                }
                return Poll::Pending;
            }
            // `sock_sndtimeo` / `sock_rcvtimeo` ran out.
            if let Some(id) = this.sub_id.take() {
                this.sock.inner.lock().eventbus.unsubscribe(id);
            }
            kernel_hal::timer_waker::kill_timer_waker(&mut this.timer);
            return Poll::Ready(Err(LxError::EAGAIN));
        }
        if let Some(id) = this.sub_id.take() {
            this.sock.inner.lock().eventbus.unsubscribe(id);
        }
        kernel_hal::timer_waker::kill_timer_waker(&mut this.timer);
        let (read, write, error) = Socket::poll(this.sock, this.events);
        Poll::Ready(Ok(PollStatus {
            read,
            write,
            error,
            hangup: this.sock.hangup(),
        }))
    }
}

#[async_trait]
impl Socket for UnixSocketState {
    // -----------------------------------------------------------------------
    // read — dequeue bytes from our inbound buffer
    // -----------------------------------------------------------------------
    async fn read(&self, data: &mut [u8]) -> (LxResult<usize>, Endpoint) {
        self.read_plain(data, RecvFlags::NONE).await
    }

    /// `recv(MSG_PEEK)`: the bytes, left queued.
    async fn peek(&self, data: &mut [u8]) -> (LxResult<usize>, Endpoint) {
        let mut peeked = Vec::new();
        let read = self
            .read_core(data, RecvFlags::PEEK, &mut VecDeque::new(), &mut peeked)
            .await;
        drop(peeked);
        read
    }

    /// `recvmsg`: the bytes and, detached under the same lock hold, the
    /// descriptors that came with them. With `MSG_PEEK` the bytes and the
    /// descriptors stay queued and the caller gets copies of the
    /// descriptors, as `unix_peek_fds` dups them. It used to be a read:
    /// a peek took the message, and its fds, away from the next `recvmsg`.
    async fn recv_msg(
        &self,
        data: &mut [u8],
        flags: RecvFlags,
    ) -> (LxResult<usize>, Endpoint, Vec<Arc<dyn FileLike>>) {
        let mut due = VecDeque::new();
        let mut peeked = Vec::new();
        let (read, from) = self.read_core(data, flags, &mut due, &mut peeked).await;
        if flags.peek {
            return (read, from, peeked);
        }
        let mut fds: Vec<Arc<dyn FileLike>> = Vec::new();
        // Each batch's `InFlight` goes here, handing the charge back to
        // its sender as the descriptors become the receiver's.
        for (_, batch, _inflight, _nodes) in due {
            if fds.is_empty() {
                fds = batch;
            } else {
                fds.extend(batch);
            }
        }
        (read, from, fds)
    }

    // -----------------------------------------------------------------------
    // write — append bytes into the peer's inbound buffer
    // -----------------------------------------------------------------------
    /// The requested type, so callers can distinguish a message-oriented
    /// AF_UNIX socket from a stream one. Reported even though the transport is
    /// a byte stream either way: a caller that must not silently split a
    /// message needs to know what the user asked for, and the alternative
    /// (`None`) is indistinguishable from "no idea".
    fn socket_type(&self) -> Option<SocketType> {
        Some(self.inner.lock().sock_type)
    }

    fn so_domain(&self) -> Option<u32> {
        Some(Domain::AF_UNIX as u32)
    }

    fn so_protocol(&self) -> Option<u32> {
        Some(0)
    }

    fn write(&self, data: &[u8], sendto_endpoint: Option<Endpoint>) -> SysResult {
        // No descriptors: an empty `Vec` allocates nothing, so the plain
        // read/write path every Wayland message takes costs what it did.
        self.write_inner(data, sendto_endpoint, &mut Vec::new(), None)
    }

    fn send_msg(
        &self,
        data: &[u8],
        to: Option<Endpoint>,
        fds: &mut Vec<Arc<dyn FileLike>>,
    ) -> SysResult {
        self.write_inner(data, to, fds, None)
    }

    fn send_msg_as(
        &self,
        data: &[u8],
        to: Option<Endpoint>,
        fds: &mut Vec<Arc<dyn FileLike>>,
        creds: Option<[u8; 12]>,
    ) -> SysResult {
        self.write_inner(data, to, fds, creds)
    }

    /// `POLLOUT` with the size of the message in it: a `SOCK_SEQPACKET` or
    /// `SOCK_DGRAM` message goes in whole, so one byte of room is not room
    /// for it, and a wait that took it for room went round `EAGAIN` ->
    /// ready -> `EAGAIN` without sleeping. A stream takes what fits.
    async fn wait_send_room(&self, need: usize) -> Option<LxResult<()>> {
        let (until, need) = {
            let inner = self.inner.lock();
            let message = matches!(
                inner.sock_type,
                SocketType::SOCK_SEQPACKET | SocketType::SOCK_DGRAM
            );
            (
                crate::net::sockopt_deadline(&inner.patience.send),
                if message { need } else { 0 },
            )
        };
        Some(
            UnixPollWait {
                sock: self,
                events: PollEvents::OUT,
                sub_id: None,
                until,
                timer: None,
                need,
            }
            .await
            .map(|_| ()),
        )
    }

    // -----------------------------------------------------------------------
    // connect — look up the server, enqueue ourselves, wire both ends
    // -----------------------------------------------------------------------
    async fn connect(&self, endpoint: Endpoint) -> SysResult {
        if let Endpoint::Unix(path) = endpoint {
            // Resolve the listener (ENOENT / ECONNREFUSED as Linux does). The
            // wiring below looks the server up again by path, so only the
            // errno decision is needed here.
            Self::resolve_listener(&path)?;

            // We need Arc<Self> to wire both ends.
            // Since connect() only has &self, we look ourselves up via the
            // REGISTRY (if we're bound) or build a temporary
            // Arc by reconstructing from our KObjectBase id — but the simplest
            // approach is to create a fresh connected socket on the client side
            // and wire it. sys_connect already has the Arc and will call
            // push_accept; here we just confirm the server is listening.
            // The actual wiring is done in sys_connect via connect_pair().
            Ok(0)
        } else {
            Err(LxError::EINVAL)
        }
    }

    /// `unix_dgram_connect` with `AF_UNSPEC`: the default destination goes,
    /// and the socket receives from anyone again. A stream has no such
    /// thing: the trait's `EINVAL`.
    fn disconnect(&self) -> SysResult {
        let mut inner = self.inner.lock();
        if !inner.is_dgram() {
            return Err(LxError::EINVAL);
        }
        inner.peer = None;
        inner.peer_cred = None;
        inner.peer_tid = None;
        inner.peer_closed = false;
        inner.connected = false;
        // As in `connect_dgram`: the EOF the old peer announced is gone.
        inner.clear_stale_readable();
        Ok(0)
    }

    // -----------------------------------------------------------------------
    // bind — record the local path
    // -----------------------------------------------------------------------
    fn bind(&self, endpoint: Endpoint) -> SysResult {
        if let Endpoint::Unix(path) = endpoint {
            // `unix_bind`: already bound (`u->addr`) is `EINVAL`. Without the
            // check a second bind overwrote `path` and left the old registry
            // entry orphaned (or raced a second `register`).
            let mut inner = self.inner.lock();
            if !inner.path.is_empty() {
                return Err(LxError::EINVAL);
            }
            inner.path = path;
            Ok(0)
        } else {
            Err(LxError::EINVAL)
        }
    }

    // -----------------------------------------------------------------------
    // listen — mark socket as passive
    // -----------------------------------------------------------------------
    fn listen(&self) -> SysResult {
        // `unix_listen` ends with `init_peercred(sk)`: what every client
        // that connects from now on is shown. Taken before our lock, since
        // it reads the caller's credentials.
        let cred = crate::process::current_ucred().map(ucred_bytes);
        let tid = current_tid();
        // `unix_listen`: only STREAM/SEQPACKET; DGRAM is `EOPNOTSUPP`.
        // Without the type check, `socket(AF_UNIX, SOCK_DGRAM); bind;
        // listen` succeeded and produced a "listener" nothing can accept
        // on (datagram sockets have no accept queue).
        let mut inner = self.inner.lock();
        match inner.sock_type {
            SocketType::SOCK_STREAM | SocketType::SOCK_SEQPACKET => {}
            _ => return Err(LxError::EOPNOTSUPP),
        }
        // `unix_listen`: no local address (`!u->addr`) is `EINVAL`. Without
        // the check, `socket(); listen()` succeeded and produced a listener
        // nothing can connect to (no path in the bind table).
        if inner.path.is_empty() {
            return Err(LxError::EINVAL);
        }
        // Connected (or already has a peer) is not `TCP_CLOSE`/`TCP_LISTEN`.
        if inner.connected || inner.peer.is_some() {
            return Err(LxError::EINVAL);
        }
        inner.is_listening = true;
        if cred.is_some() {
            inner.cred = cred;
            // `init_peercred(sk)` sets the listener's own `sk_peer_cred`:
            // `SO_PEERCRED` on a listening socket names its owner (gVisor
            // `PeerCredAfterListen`).
            inner.peer_cred = cred;
            inner.cred_tid = tid;
            inner.peer_tid = tid;
        }
        Ok(0)
    }

    /// `unix_listen` keeps the backlog (`sk_max_ack_backlog`), and a second
    /// `listen` on a listener changes it. A queue that grew past a smaller
    /// new one only stops taking connections until it drains.
    fn listen_backlog(&self, backlog: u16) -> SysResult {
        self.listen()?;
        let mut inner = self.inner.lock();
        inner.backlog = backlog as usize;
        // A bigger queue may have room for a connect that waits.
        pulse_writable(&mut inner.eventbus);
        Ok(0)
    }

    fn is_listening(&self) -> bool {
        UnixSocketState::is_listening(self)
    }

    // -----------------------------------------------------------------------
    // accept — dequeue a pending connection and return connected pair
    // -----------------------------------------------------------------------
    async fn accept(&self) -> LxResult<(Arc<dyn FileLike>, Endpoint)> {
        // `unix_accept`: DGRAM has no accept (`EOPNOTSUPP`); not listening is
        // `EINVAL` before waiting. Without the checks, `accept` on a
        // fresh/connected/datagram socket blocked (or `EAGAIN`ed) forever.
        {
            let inner = self.inner.lock();
            match inner.sock_type {
                SocketType::SOCK_STREAM | SocketType::SOCK_SEQPACKET => {}
                _ => return Err(LxError::EOPNOTSUPP),
            }
            if !inner.is_listening {
                return Err(LxError::EINVAL);
            }
        }
        let mut until = Until::default();
        loop {
            let mut inner = self.inner.lock();
            // The connection leaves a place the collector counts as held
            // by this listener for the caller's fd table.
            let change = (!inner.accept_queue.is_empty()).then(gc::EdgeChange::begin);
            let popped = inner.accept_queue.pop_front();
            drop(change);
            if let Some(server_side) = popped {
                if inner.accept_queue.is_empty() {
                    inner.eventbus.clear(Event::READABLE);
                }
                // From full to not: a connect parked in `connect_stream`
                // may go in now (`unix_accept` wakes `peer_wait`).
                if inner.accept_queue.len() == inner.backlog {
                    pulse_writable(&mut inner.eventbus);
                }
                drop(inner);

                // `server_side` was already wired to the connecting client in
                // `sys_connect`, so any bytes the client sent before we accepted
                // (e.g. the X11 connection setup) are already buffered.
                // Clone the peer weak ref without nesting locks to label the
                // returned endpoint with the client's path.
                let peer_weak = server_side.inner.lock().peer.clone();
                let peer_path = peer_weak
                    .and_then(|w| w.upgrade())
                    .map(|p| p.lock().path.clone())
                    .unwrap_or_default();
                return Ok((server_side, Endpoint::Unix(peer_path)));
            }

            // `unix_accept` after `shutdown(SHUT_RD)`: the queue is empty and
            // `skb_recv_datagram` answers no skb with err 0, which becomes
            // `EINVAL`. `shutdown` latched READABLE on this bus, so waiting
            // here would be Ready at once, every time: a spin inside one
            // `poll` that no signal could end.
            if inner.read_closed {
                return Err(LxError::EINVAL);
            }

            if inner.flags.contains(OpenFlags::NON_BLOCK) {
                return Err(LxError::EAGAIN);
            }
            let until = until.of(&inner.patience.receive);
            drop(inner);
            // Park on the eventbus: `push_accept` sets READABLE when a client
            // connects, so a blocked accept resumes immediately.
            UnixEventWait {
                inner: self.inner.clone(),
                mask: Event::READABLE | Event::CLOSED,
                ready: None,
                sub_id: None,
                timer: None,
                signal: crate::sync::SignalWake::new(),
                parked: false,
                until,
            }
            .await?;
        }
    }

    fn shutdown(&self, howto: usize) -> SysResult {
        // `unix_shutdown`: `if (mode < SHUT_RD || mode > SHUT_RDWR) return
        // -EINVAL;`. Anything else used to fall through both `if`s below and
        // return Ok having shut nothing down -- the caller believed the half
        // it named was closed.
        if howto > 2 {
            return Err(LxError::EINVAL);
        }
        // Take the peer ref under our lock but drop our lock before locking the
        // peer, to avoid the self→peer / peer→self AB-BA deadlock (see `write`).
        let shut_rd = howto == 0 || howto == 2;
        let shut_wr = howto == 1 || howto == 2;
        let peer = {
            let mut inner = self.inner.lock();
            if shut_rd {
                inner.read_closed = true;
                inner.eventbus.set(Event::READABLE); // wake blocked reader
            }
            if shut_wr {
                inner.write_closed = true;
                // A writer of ours parked on a full peer now gets EPIPE.
                pulse_writable(&mut inner.eventbus);
            }
            // `unix_shutdown` tells the peer only of a stream or seqpacket
            // end: a datagram peer goes on reading what is queued and then
            // waits (`EAGAIN`), with no `POLLRDHUP` (gVisor
            // `PeerWriteShutdown`, `WriteShutdownPeerRdHupWakeup`).
            if inner.is_dgram() {
                None
            } else {
                inner.live_peer()
            }
        };
        if let Some(peer) = peer {
            let mut pi = peer.lock();
            if shut_wr {
                pi.peer_closed = true;
                pi.eventbus.set(Event::READABLE); // wake blocked reader
            }
            if shut_rd {
                // `unix_shutdown` wakes the peer too: its writer parked on
                // our full queue must learn that nobody will drain it (EPIPE)
                // instead of sleeping until we close.
                pulse_writable(&mut pi.eventbus);
            }
        }
        Ok(0)
    }

    fn endpoint(&self) -> Option<Endpoint> {
        // Unbound / unnamed AF_UNIX still has a local address: just
        // `AF_UNIX` with empty `sun_path` (`unix_getname`). Returning
        // `None` made `getsockname` fail with `EINVAL`.
        Some(Endpoint::Unix(self.inner.lock().path.clone()))
    }

    fn remote_endpoint(&self) -> Option<Endpoint> {
        // Drop our lock before taking the peer's (see `write`): holding self→peer
        // here races AB-BA against a concurrent `write`/`shutdown` on the peer.
        let peer = {
            let inner = self.inner.lock();
            match inner.peer.as_ref()?.upgrade() {
                Some(peer) => peer,
                // `unix_peer` outlives the peer's close: a connected stream
                // or seqpacket end goes on naming the socket it was wired
                // to, as `unix_getname` does, rather than `ENOTCONN`.
                None if !inner.is_dgram() && inner.connected => {
                    return Some(Endpoint::Unix(inner.peer_name.clone()));
                }
                None => return None,
            }
        };
        let path = peer.lock().path.clone();
        Some(Endpoint::Unix(path))
    }

    /// The peer's credentials as they were when the two were wired.
    fn peer_cred(&self) -> Option<[u8; 12]> {
        self.inner.lock().peer_cred
    }

    fn peer_tid(&self) -> Option<u64> {
        UnixSocketState::peer_tid(self)
    }

    fn peer_pid(&self) -> Option<i32> {
        // The connected peer's `owner_pid` — i.e. the process on the other end.
        // Release our own lock before taking the peer's to avoid holding both.
        let peer = {
            let inner = self.inner.lock();
            inner.peer.as_ref()?.upgrade()?
        };
        let pid = peer.lock().owner_pid;
        Some(pid)
    }

    fn passcred(&self) -> bool {
        self.inner.lock().passcred
    }

    /// The `SOL_SOCKET` options a unix socket keeps: `SO_RCVTIMEO` and
    /// `SO_SNDTIMEO` (which its waits honour), and the flags
    /// `SO_REUSEADDR`, `SO_KEEPALIVE` and `SO_BROADCAST`. `SO_REUSEPORT` on
    /// is `EOPNOTSUPP`, as `sock_setsockopt` answers for a socket that is
    /// not inet. The rest are taken and checked as before.
    fn setsockopt(&self, level: usize, opt: usize, data: &[u8]) -> SysResult {
        const SOL_SOCKET: usize = 1;
        const SO_REUSEADDR: usize = 2;
        const SO_KEEPALIVE: usize = 9;
        const SO_BROADCAST: usize = 6;
        const SO_REUSEPORT: usize = 15;
        if let Some(kept) = self.inner.lock().patience.set(level, opt, data) {
            return kept;
        }
        // A unix socket has no options of its own above `SOL_SOCKET`: its
        // `proto_ops` has no `setsockopt`, which `__sys_setsockopt` answers
        // with `EOPNOTSUPP`.
        if level != SOL_SOCKET {
            return Err(LxError::EOPNOTSUPP);
        }
        if let Some(kept) = self.set_buf_option(opt, data) {
            return kept;
        }
        if let Some(done) = self.set_filter_option(opt, data) {
            return done;
        }
        let r = super::setsockopt_unstored(self, level, opt, data)?;
        if level == SOL_SOCKET
            && matches!(
                opt,
                SO_REUSEADDR | SO_KEEPALIVE | SO_BROADCAST | SO_REUSEPORT
            )
        {
            let mut word = [0u8; 4];
            word.copy_from_slice(&data[..4]);
            let on = i32::from_ne_bytes(word) != 0;
            let mut inner = self.inner.lock();
            match opt {
                SO_REUSEADDR => inner.reuse_addr = on,
                SO_KEEPALIVE => inner.keepalive = on,
                SO_BROADCAST => inner.broadcast = on,
                _ if on => return Err(LxError::EOPNOTSUPP),
                _ => {}
            }
        }
        Ok(r)
    }

    fn so_reuseaddr(&self) -> bool {
        self.inner.lock().reuse_addr
    }

    /// `MSG_TRUNC` when the last read cut its message short.
    fn take_msg_flags(&self) -> i32 {
        const MSG_TRUNC: i32 = 0x20;
        if core::mem::take(&mut self.inner.lock().msg_trunc) {
            MSG_TRUNC
        } else {
            0
        }
    }

    /// `SO_ERROR` reads and clears the reset a peer left.
    fn take_so_error(&self) -> i32 {
        const ECONNRESET: i32 = 104;
        let mut inner = self.inner.lock();
        if core::mem::take(&mut inner.reset) {
            ECONNRESET
        } else {
            0
        }
    }

    fn get_buffer_capacity(&self) -> Option<(usize, usize)> {
        let bufs = self.inner.lock().bufs;
        Some((bufs.rcvbuf, bufs.sndbuf))
    }

    fn so_linger(&self) -> (bool, i32) {
        self.inner.lock().bufs.linger
    }

    fn so_rcvlowat(&self) -> u32 {
        self.inner.lock().bufs.rcvlowat
    }

    fn so_no_check(&self) -> bool {
        self.inner.lock().bufs.no_check
    }

    fn so_keepalive(&self) -> bool {
        self.inner.lock().keepalive
    }

    fn so_broadcast(&self) -> bool {
        self.inner.lock().broadcast
    }

    fn so_rcvtimeo(&self) -> [u8; 16] {
        self.inner.lock().patience.receive
    }

    fn so_sndtimeo(&self) -> [u8; 16] {
        self.inner.lock().patience.send
    }

    fn set_passcred(&self, on: bool) -> SysResult {
        self.inner.lock().passcred = on;
        Ok(0)
    }

    fn recv_creds(&self) -> Option<[u8; 12]> {
        let mut inner = self.inner.lock();
        // Every record whose message has been consumed (`offset` is its first
        // byte, so the gate is strict `<`) belongs to bytes already handed out
        // and can never apply to a later read. The one to report is the
        // EARLIEST of them -- Linux attaches the credentials of the first
        // message a `recvmsg` returns -- and the rest are retired behind it.
        let mut first = None;
        while inner
            .pending_creds
            .front()
            .is_some_and(|(offset, _)| *offset < inner.total_read)
        {
            let (_, rec) = inner.pending_creds.pop_front().unwrap();
            if first.is_none() {
                first = Some(rec);
            }
            inner.last_creds = Some(rec);
        }
        first.or(inner.last_creds)
    }

    fn ioctl(&self, request: usize, arg1: usize, arg2: usize, arg3: usize) -> SysResult {
        // `sockatmark(3)`: whether the next byte is the out-of-band mark.
        // A unix socket here carries no `MSG_OOB` byte, so never; Linux's
        // `unix_ioctl` answers the same 0 for a queue with no OOB skb.
        const SIOCATMARK: usize = 0x8905;
        if request == SIOCATMARK {
            kernel_hal::user::UserOutPtr::<i32>::from(arg1).write(0)?;
            return Ok(0);
        }
        // `SIOCOUTQ` (`TIOCOUTQ`): what this end sent that its peer has not
        // read yet (`unix_outq_len`, the writer's `sk_wmem_alloc`). Nothing
        // once the peer is gone: its queue went with it.
        const SIOCOUTQ: usize = 0x5411;
        if request == SIOCOUTQ {
            let unread = self.unread_by_peer();
            kernel_hal::user::UserOutPtr::<i32>::from(arg1)
                .write(unread.min(i32::MAX as usize) as i32)?;
            return Ok(0);
        }
        crate::net::handle_net_ioctl(request, arg1, arg2, arg3, false)
    }

    fn poll(&self, _events: PollEvents) -> (bool, bool, bool) {
        let (listening, unconnected_dgram, reset);
        let (readable, write_closed, peer, free_dgram) = {
            let inner = self.inner.lock();
            // `read_closed` counts as readable: a read would return immediately
            // (EOF), which is exactly what POLLIN promises.
            let readable = !inner.buffer.is_empty()
                || !inner.empty_msgs.is_empty()
                || (inner.is_listening && !inner.accept_queue.is_empty())
                || (inner.peer_closed && !inner.is_dgram())
                || inner.read_closed;
            let free_dgram = inner.may_send_by_address();
            listening = inner.is_listening;
            unconnected_dgram = inner.is_dgram() && inner.peer.is_none();
            reset = inner.reset;
            // A datagram end is writable by the room its peer has, shut
            // down or not (`unix_dgram_poll`; gVisor
            // `PollOutAfterWriteShutdownIsCapacityBased`).
            let write_closed = inner.write_closed && !inner.is_dgram();
            (readable, write_closed, inner.live_peer(), free_dgram)
        };
        // POLLOUT is "a write would not block": a live peer with room, or one
        // a write answers at once. The peer's queue is read under its own
        // lock, after ours is gone.
        // With no peer to fill, `unix_writable` holds for anything but a
        // listener: a write answers at once (`ENOTCONN`, `EPIPE`). An
        // unconnected datagram socket is `free_dgram`'s to decide.
        let writable = free_dgram
            || match peer {
                Some(peer) => {
                    let queue = peer.lock().as_peer_queue();
                    write_would_not_block(write_closed, Some(queue))
                }
                None => !listening && !unconnected_dgram,
            };
        (readable, writable, reset)
    }
}

impl_kobject!(UnixSocketState);

#[async_trait]
impl FileLike for UnixSocketState {
    /// A socket reports `S_IFSOCK` to `fstat(2)`, as on Linux.
    fn metadata(&self) -> LxResult<rcore_fs::vfs::Metadata> {
        let mut md = crate::fs::anon_metadata(rcore_fs::vfs::FileType::Socket, self.id() as usize);
        md.mode = self.perm();
        Ok(md)
    }

    fn flags(&self) -> OpenFlags {
        self.inner.lock().flags
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        self.inner.lock().flags.take_settable(f);
        Ok(())
    }

    async fn read(&self, buf: &mut [u8]) -> LxResult<usize> {
        // `read(2)` has nowhere to put a name: none is built.
        let flags = RecvFlags {
            nameless: true,
            ..RecvFlags::NONE
        };
        self.read_plain(buf, flags).await.0
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::ESPIPE)
    }

    fn write(&self, buf: &[u8]) -> LxResult<usize> {
        Socket::write(self, buf, None)
    }

    fn poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        let (read, write, error) = Socket::poll(self, events);
        Ok(PollStatus {
            read,
            write,
            error,
            hangup: self.hangup(),
        })
    }

    fn subscribe_readiness(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
    ) -> Option<crate::sync::ReadinessSub> {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        let id = {
            let mut inner = self.inner.lock();
            crate::sync::subscribe_waker(&mut inner.eventbus, mask, waker)
        };
        Some(match id {
            Some(id) => {
                let inner = self.inner.clone();
                crate::sync::ReadinessSub::try_new(move || {
                    inner.lock().eventbus.unsubscribe(id);
                })
                .unwrap_or_else(|| {
                    // Heap full: drop the park rather than panic the kernel
                    // (the Ollama download OOM landed on this 16-byte Box).
                    self.inner.lock().eventbus.unsubscribe(id);
                    crate::sync::ReadinessSub::noop()
                })
            }
            None => crate::sync::ReadinessSub::noop(),
        })
    }

    fn readiness_seq(&self, events: PollEvents) -> Option<u64> {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(self.inner.lock().eventbus.seq_for(mask))
    }

    fn subscribe_edge(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
        seen: u64,
    ) -> Option<crate::sync::ReadinessSub> {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        let id = self.inner.lock().eventbus.subscribe_edge(mask, waker, seen);
        Some(match id {
            Some(id) => {
                let inner = self.inner.clone();
                crate::sync::ReadinessSub::try_new(move || {
                    inner.lock().eventbus.unsubscribe(id);
                })
                .unwrap_or_else(|| {
                    self.inner.lock().eventbus.unsubscribe(id);
                    crate::sync::ReadinessSub::noop()
                })
            }
            None => crate::sync::ReadinessSub::noop(),
        })
    }

    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        // Event-driven readiness: stay Pending with a waker parked on the
        // socket's eventbus until a requested event (or EOF/close) holds, then
        // report the status. `sys_poll`/`select`/`epoll` poll this future with
        // their own Context, so a peer write wakes them immediately — the same
        // contract the pipe implementation follows.
        let until = {
            let inner = self.inner.lock();
            crate::net::sockopt_deadline(if events.wants_write() {
                &inner.patience.send
            } else {
                &inner.patience.receive
            })
        };
        UnixPollWait {
            sock: self,
            events,
            sub_id: None,
            until,
            timer: None,
            need: 0,
        }
        .await
    }

    fn ioctl(&self, request: usize, arg1: usize, arg2: usize, arg3: usize) -> LxResult<usize> {
        Socket::ioctl(self, request, arg1, arg2, arg3)
    }

    /// What `FIONREAD` reports: bytes sitting in this end's receive queue.
    fn readable_bytes(&self) -> Option<usize> {
        Some(self.inner.lock().buffer.len())
    }

    /// The peer closed or shut down writing, or this end shut down reading:
    /// `unix_poll`'s `RCV_SHUTDOWN`.
    fn read_hangup(&self) -> bool {
        let inner = self.inner.lock();
        inner.peer_closed || inner.read_closed
    }

    fn as_socket(&self) -> LxResult<&dyn Socket> {
        Ok(self)
    }
}

/// For tests written against the old fixed 4 MiB queue: an end that may
/// send messages that big and takes that much in.
#[cfg(test)]
impl UnixSocketState {
    pub(crate) fn make_roomy(&self) {
        let mut inner = self.inner.lock();
        inner.bufs.sndbuf = 2 * UNIX_STREAM_BUF_MAX;
        inner.queue_cap = UNIX_STREAM_BUF_MAX;
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod fd_passing_tests;

#[cfg(test)]
mod write_room_tests;

#[cfg(test)]
mod poll_subscription_soak_tests;

#[cfg(test)]
mod edge_direction_tests;

#[cfg(test)]
mod is_socket_tests;

/// What sortix os-test's `unix` suite found different from Linux: `POLLHUP`,
/// `POLLOUT` with no peer, `getpeername` after a close, `send` after
/// `shutdown` with no peer.
#[cfg(test)]
mod hangup_tests;

/// `SOCK_SEQPACKET` / `SOCK_DGRAM` keep each write as one record. Servo's
/// ipc-channel depends on it: it reads with a buffer as big as its largest
/// fragment and expects exactly one fragment back.
#[cfg(test)]
mod record_tests;

#[cfg(test)]
mod signal_wake_tests;

/// `SOCK_DGRAM` by address, as `unix_dgram_sendmsg` / `unix_dgram_connect`
/// do it: a bound datagram socket receives from anyone who sends to its
/// path, `connect` only names a default destination, and the receiver is
/// never told. syslog's `/dev/log` and `sd_notify`'s `NOTIFY_SOCKET` are
/// both this, and both used to fail: `connect` asked for a listener.
#[cfg(test)]
mod dgram_address_tests;

/// Datagram senders past `ROOM_WAITERS_MAX` on one full target: nobody
/// lists them, so no drain can wake them. They used to wait for one
/// anyway (`waiting_room`, a park on a `WRITABLE` only that drain pulses)
/// and never send again.
#[cfg(test)]
mod room_gate_tests;
#[cfg(test)]
mod room_waiter_cap_tests;

#[cfg(test)]
mod sockopt_tests;

#[cfg(test)]
mod scm_dgram_tests;

#[cfg(test)]
mod peek_tests;

#[cfg(test)]
mod gc_tests;

#[cfg(test)]
mod registry_tests;

/// A listener's queue holds at most `backlog + 1` unaccepted connections:
/// a full one is `EAGAIN` for a non-blocking connect and a wait for a
/// blocking one. It used to take every connection.
#[cfg(test)]
mod backlog_tests;

/// `SO_ATTACH_BPF`: the receiver's socket filter drops, trims or keeps
/// each message (LTP `bpf_prog01`-`07` send through one).
#[cfg(test)]
mod bpf_filter_tests;

/// The calling thread's id, if a user thread is on this CPU.
fn current_tid() -> Option<u64> {
    let t = kernel_hal::thread::get_current_thread()?;
    Some(t.downcast::<zircon_object::task::Thread>().ok()?.id())
}

/// A full stream soaked with writes, reads, peeks and descriptors: no byte
/// lost and the end comes at `SHUT_WR`.
#[cfg(test)]
mod no_loss_soak_tests;
