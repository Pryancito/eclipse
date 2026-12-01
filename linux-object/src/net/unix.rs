use super::user_stack::{Patience, Until};
use crate::fs::{FileLike, OpenFlags, PollEvents, PollStatus};
use crate::{
    error::{LxError, LxResult},
    net::{Domain, Endpoint, Socket, SocketType, SysResult},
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
use hashbrown::HashMap;
use lazy_static::lazy_static;
use lock::Mutex;
use zircon_object::object::*;

lazy_static! {
    static ref UNIX_SOCKETS: Mutex<HashMap<String, Weak<UnixSocketState>>> =
        Mutex::new(HashMap::new());
}

const MAX_UNIX_SOCKET_REGISTRY: usize = 1024;

/// Bound on one end's inbound queue: what a peer that never reads can pin
/// in the fixed kernel heap. Linux bounds the same thing by `sk_sndbuf`.
pub const UNIX_STREAM_BUF_MAX: usize = 4 * 1024 * 1024;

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
    let map = UNIX_SOCKETS.lock();
    let mut rows: alloc::vec::Vec<(String, usize, bool)> = map
        .iter()
        .filter_map(|(path, weak)| {
            weak.upgrade()
                .map(|sock| (path.clone(), weak.strong_count(), sock.is_listening()))
        })
        .collect();
    rows.sort();
    rows
}

fn purge_dead_registry(map: &mut HashMap<String, Weak<UnixSocketState>>) {
    map.retain(|_, weak| weak.strong_count() > 0);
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
}

/// One SCM_RIGHTS batch in flight: the stream offset it rides at, the fds,
/// and their charge.
type PendingFds = (usize, Vec<Arc<dyn FileLike>>, crate::kmem::InFlight);

#[derive(Debug)]
struct UnixInner {
    flags: OpenFlags,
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
    /// A read shorter than the record leaves the rest at the head for the
    /// next read. Linux would drop it and set `MSG_TRUNC`; keeping it loses
    /// nothing and is what this socket did before records existed.
    records: VecDeque<usize>,
    eventbus: EventBus,
    /// True after listen() is called
    is_listening: bool,
    /// Pending connections waiting for accept()
    accept_queue: VecDeque<Arc<UnixSocketState>>,
    /// True once a successful connect() has completed both ends
    connected: bool,
    /// True when the peer has closed / disconnected
    peer_closed: bool,
    read_closed: bool,
    write_closed: bool,
    /// PID of the process that created this socket, reported to the *peer* via
    /// `SO_PEERCRED` (seatd reads it to authorize a Wayland client). `0` until
    /// set by `sys_socket`.
    owner_pid: i32,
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
}

/// How many datagram senders one full queue keeps a wake for. A sender left
/// out has nobody to wake it and looks again every [`ROOM_RETRY`] instead
/// (`room_retry_at`), so the cap costs latency, not correctness.
const ROOM_WAITERS_MAX: usize = 64;

/// How often a datagram sender left off a full target's `room_waiters`
/// looks for room again.
const ROOM_RETRY: Duration = Duration::from_millis(10);

/// How many per-message credential records may pile up unclaimed before
/// `write` starts retiring the ones whose bytes have already been read. Small
/// on purpose: a socket with one writer only ever holds a single record, and a
/// deep queue only happens when several processes alternate on one end.
const PENDING_CREDS_SOFT_MAX: usize = 16;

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
        UNIX_STREAM_BUF_MAX.saturating_sub(self.buffer.len())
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
            && self.accept_queue.is_empty()
            && !self.read_closed
            && !self.peer_gone()
        {
            self.eventbus.clear(Event::READABLE | Event::CLOSED);
        }
    }

    /// Take the fd batches whose messages have been read into (see
    /// `read_core`). Dropped by the caller with this lock released: the last
    /// reference to a passed socket may be in there, and its `Drop` locks
    /// its peer, which can be this very socket.
    fn take_due_fds(&mut self) -> VecDeque<PendingFds> {
        let read = self.total_read;
        let due = self
            .pending_fds
            .iter()
            .take_while(|(offset, _, _)| *offset < read)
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
            inner: Arc::new(Mutex::new(UnixInner {
                flags: OpenFlags::RDWR,
                sock_type: SocketType::SOCK_STREAM,
                path: String::new(),
                peer: None,
                buffer: VecDeque::new(),
                charges: crate::kmem::ChargedBytes::new(),
                total_written: 0,
                total_read: 0,
                records: VecDeque::new(),
                eventbus: EventBus::default(),
                is_listening: false,
                accept_queue: VecDeque::new(),
                connected: false,
                peer_closed: false,
                read_closed: false,
                write_closed: false,
                owner_pid: 0,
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
        let a_name = a.inner.lock().path.clone();
        let b_name = b.inner.lock().path.clone();
        {
            let mut ai = a.inner.lock();
            ai.peer_name = b_name;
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
            bi.peer_name = a_name;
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
    ) -> SysResult {
        // Counted and charged before any lock: past the sender's
        // `RLIMIT_NOFILE` in flight is ETOOMANYREFS, as in Linux, and over
        // its kernel memory quota ENOMEM. Dropped (uncharged) on any error.
        let inflight = if fds.is_empty() {
            None
        } else {
            Some(crate::kmem::InFlight::try_new(fds.len())?)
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
            if inner.write_closed {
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
        if message && data.len() > UNIX_STREAM_BUF_MAX {
            return Err(LxError::EMSGSIZE);
        }
        let space = pi.send_space();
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
        // Charged to the writer before anything is queued or stamped: over
        // its kernel memory quota, or into the heap's reserve, the send is
        // `ENOMEM` with nothing sent (`crate::kmem`).
        pi.charges.charge(n)?;
        let n_offset = pi.total_written;
        // Tag the batch with the offset of the message's FIRST byte: the
        // peer receives the fds on the recvmsg that reads past it (see
        // `read_core`), as Linux hands a passed fd over with the first data
        // byte. Taken here, under the lock the bytes go in under, so no other
        // sender's message can be appended at this offset in between.
        if let Some(inflight) = inflight {
            pi.pending_fds
                .push_back((n_offset, core::mem::take(fds), inflight));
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
        if let Some((pid, uid, gid)) = crate::process::current_ucred() {
            let mut rec = [0u8; 12];
            for (i, w) in [pid as u32, uid, gid].iter().enumerate() {
                rec[i * 4..i * 4 + 4].copy_from_slice(&w.to_ne_bytes());
            }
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
        if message && n > 0 {
            let end = pi.total_written;
            pi.records.push_back(end);
        }
        // Only bytes make the peer readable. A zero-length send queues no
        // record here (Linux would deliver an empty datagram; this queue
        // has no way to hold one), so READABLE for it was a promise the
        // read could not keep: the blocked reader found the buffer empty,
        // parked on a bus that already said READABLE, woke at once, and
        // went round that loop for ever without looking for a signal.
        if n > 0 {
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

    /// Register this socket under `path` so that connect() can find it.
    pub fn register(path: String, socket: Arc<Self>) -> LxResult<()> {
        let mut map = UNIX_SOCKETS.lock();
        purge_dead_registry(&mut map);
        if let Some(w) = map.get(&path) {
            if w.upgrade().is_some() {
                return Err(LxError::EADDRINUSE);
            }
        }
        if map.len() >= MAX_UNIX_SOCKET_REGISTRY {
            return Err(LxError::ENOMEM);
        }
        map.insert(path, Arc::downgrade(&socket));
        Ok(())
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
    pub fn resolve_listener(path: &String) -> LxResult<Arc<Self>> {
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
        Ok(server)
    }

    /// The datagram socket a `connect()` or a `sendto()` by address from
    /// `me` reaches at `path`, as `unix_dgram_connect` / `unix_dgram_sendmsg`
    /// find it: nobody bound there is `ENOENT` for a pathname and
    /// `ECONNREFUSED` for an abstract name (the split `resolve_listener`
    /// explains), a socket of another type is `EPROTOTYPE`
    /// (`unix_find_other` matches the type), and one connected to somebody
    /// else is `EPERM` (`unix_may_send`).
    fn resolve_dgram(path: &String, me: &Arc<Mutex<UnixInner>>) -> LxResult<Arc<Self>> {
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
                return Err(LxError::EPROTOTYPE);
            }
            if ti.peer.is_some() && !ti.peer_is(me) {
                return Err(LxError::EPERM);
            }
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
    pub fn connect_dgram(&self, path: &String) -> LxResult<()> {
        let target = Self::resolve_dgram(path, &self.inner)?;
        let mut inner = self.inner.lock();
        inner.peer = Some(Arc::downgrade(&target.inner));
        inner.peer_closed = false;
        inner.connected = true;
        // The old peer's `Drop` may have left READABLE|CLOSED on the bus.
        inner.clear_stale_readable();
        Ok(())
    }

    /// Look up a registered socket by path.
    pub fn lookup(path: &String) -> Option<Arc<Self>> {
        let mut map = UNIX_SOCKETS.lock();
        purge_dead_registry(&mut map);
        if let Some(w) = map.get(path) {
            if let Some(arc) = w.upgrade() {
                return Some(arc);
            }
            map.remove(path);
        }
        None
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
        let mut map = UNIX_SOCKETS.lock();
        if let Some(w) = map.get(path) {
            if w.upgrade().is_none() {
                map.remove(path);
            }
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

    /// The local bound path.
    pub fn bound_path(&self) -> String {
        self.inner.lock().path.clone()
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
    /// The read behind `Socket::read` and `recv_msg`. The fd batches whose
    /// messages this read reaches are detached into `due` under the same
    /// lock hold that consumes the bytes, so they belong to this call and
    /// to no other: a second reader cannot take them, nor a later read
    /// find them. The caller drops them (closing the files) with no lock
    /// held, since a passed socket's `Drop` may lock this one.
    async fn read_core(
        &self,
        data: &mut [u8],
        due: &mut VecDeque<PendingFds>,
    ) -> (LxResult<usize>, Endpoint) {
        let mut until = Until::default();
        loop {
            let mut inner = self.inner.lock();
            // Who sent a message is named where one is read; an EOF or an
            // error names nobody (Linux leaves `msg_namelen` at 0 then).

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
            if !inner.buffer.is_empty() {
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
                    Some(end) => (*end - inner.total_read).min(inner.buffer.len()),
                    None => inner.buffer.len(),
                };
                let len = core::cmp::min(data.len(), available);
                // Who sent this message, which `recvfrom` reports. A
                // datagram's sender is in `dgram_sources`; a connected
                // stream or seqpacket end's is its peer (`unix_copy_addr`).
                let source = if inner.is_dgram() {
                    let at = inner.total_read;
                    while inner.dgram_sources.len() > 1 && inner.dgram_sources[1].0 <= at {
                        inner.dgram_sources.pop_front();
                    }
                    let name = match inner.dgram_sources.front() {
                        Some((offset, name)) if *offset <= at => name.clone(),
                        _ => String::new(),
                    };
                    name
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
                let was_full = inner.send_space() == 0;
                inner.buffer.drain(..len);
                inner.charges.release(len);
                inner.total_read += len;
                // The descriptors of every message this read reached:
                // Linux hands `UNIXCB(skb).fp` to the read that consumes
                // the skb (`unix_detach_fds`).
                if inner
                    .pending_fds
                    .front()
                    .is_some_and(|(offset, _, _)| *offset < inner.total_read)
                {
                    *due = inner.take_due_fds();
                }
                if inner.buffer.is_empty() {
                    inner.eventbus.clear(Event::READABLE);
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

            if inner.read_closed {
                return (Ok(0), Endpoint::Unix(String::new()));
            }

            // EOF: peer gone
            if inner.peer_gone() && inner.connected {
                return (Ok(0), Endpoint::Unix(String::new()));
            }

            if inner.flags.contains(OpenFlags::NON_BLOCK) {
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
            let (peer, waiters) = {
                let mut inner = self.inner.lock();
                let waiters = core::mem::take(&mut inner.room_waiters);
                (inner.peer.as_ref().and_then(|w| w.upgrade()), waiters)
            };
            // Only an end that points back at us loses its peer. A datagram
            // socket we merely sent to (a one-way `connect`) was never ours
            // to close: telling it so made its poll say POLLIN forever.
            if let Some(peer) = peer {
                let mut pi = peer.lock();
                if pi.peer_is(&self.inner) {
                    pi.peer_closed = true;
                    pi.eventbus.set(Event::READABLE | Event::CLOSED);
                }
            }
            // Senders waiting for room here learn on their next try that
            // there is nobody to send to.
            wake_room_waiters(waiters);
        }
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
            if !(inner.eventbus.events() & this.mask).is_empty() {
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
        let mut deadline = kernel_hal::timer::deadline_after(Duration::from_millis(tick_ms));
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
                || (inner.is_listening && !inner.accept_queue.is_empty())
                || inner.read_closed
                || peer_gone;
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
            hangup: false,
        }))
    }
}

#[async_trait]
impl Socket for UnixSocketState {
    // -----------------------------------------------------------------------
    // read — dequeue bytes from our inbound buffer
    // -----------------------------------------------------------------------
    async fn read(&self, data: &mut [u8]) -> (LxResult<usize>, Endpoint) {
        let mut due = VecDeque::new();
        let read = self.read_core(data, &mut due).await;
        // Nobody collects them here: closed now, as `scm_destroy` closes
        // what a read without a control buffer detached.
        drop(due);
        read
    }

    /// `recvmsg`: the bytes and, detached under the same lock hold, the
    /// descriptors that came with them. `peek` is a read here, as it is for
    /// `read` (the trait's default `peek`).
    async fn recv_msg(
        &self,
        data: &mut [u8],
        _peek: bool,
    ) -> (LxResult<usize>, Endpoint, Vec<Arc<dyn FileLike>>) {
        let mut due = VecDeque::new();
        let (read, from) = self.read_core(data, &mut due).await;
        let mut fds: Vec<Arc<dyn FileLike>> = Vec::new();
        // Each batch's `InFlight` goes here, handing the charge back to
        // its sender as the descriptors become the receiver's.
        for (_, batch, _inflight) in due {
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
        self.write_inner(data, sendto_endpoint, &mut Vec::new())
    }

    fn send_msg(
        &self,
        data: &[u8],
        to: Option<Endpoint>,
        fds: &mut Vec<Arc<dyn FileLike>>,
    ) -> SysResult {
        self.write_inner(data, to, fds)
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
            // UNIX_SOCKETS registry (if we're bound) or build a temporary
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
            if let Some(server_side) = inner.accept_queue.pop_front() {
                if inner.accept_queue.is_empty() {
                    inner.eventbus.clear(Event::READABLE);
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
            inner.live_peer()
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
            inner.peer.as_ref()?.upgrade()?
        };
        let path = peer.lock().path.clone();
        Some(Endpoint::Unix(path))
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
        crate::net::handle_net_ioctl(request, arg1, arg2, arg3, false)
    }

    fn poll(&self, _events: PollEvents) -> (bool, bool, bool) {
        let (readable, write_closed, peer, free_dgram) = {
            let inner = self.inner.lock();
            // `read_closed` counts as readable: a read would return immediately
            // (EOF), which is exactly what POLLIN promises.
            let readable = !inner.buffer.is_empty()
                || (inner.is_listening && !inner.accept_queue.is_empty())
                || inner.peer_closed
                || inner.read_closed;
            let free_dgram = inner.may_send_by_address();
            (readable, inner.write_closed, inner.live_peer(), free_dgram)
        };
        // POLLOUT is "a write would not block": a live peer with room, or one
        // a write answers at once. The peer's queue is read under its own
        // lock, after ours is gone.
        let writable = free_dgram
            || peer.is_some_and(|peer| {
                let queue = peer.lock().as_peer_queue();
                write_would_not_block(write_closed, Some(queue))
            });
        (readable, writable, false)
    }
}

impl_kobject!(UnixSocketState);

#[async_trait]
impl FileLike for UnixSocketState {
    /// A socket reports `S_IFSOCK` to `fstat(2)`, as on Linux.
    fn metadata(&self) -> LxResult<rcore_fs::vfs::Metadata> {
        Ok(crate::fs::anon_metadata(
            rcore_fs::vfs::FileType::Socket,
            self.id() as usize,
        ))
    }

    fn flags(&self) -> OpenFlags {
        self.inner.lock().flags
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        self.inner.lock().flags.take_settable(f);
        Ok(())
    }

    async fn read(&self, buf: &mut [u8]) -> LxResult<usize> {
        Socket::read(self, buf).await.0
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
            hangup: false,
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

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;

    /// `SIOCINQ`/`FIONREAD` on a listening socket is `EINVAL`.
    #[test]
    fn a_listening_socket_reports_is_listening() {
        let s = UnixSocketState::new();
        assert!(!Socket::is_listening(&*s));
        Socket::bind(&*s, Endpoint::Unix(String::from("/tmp/inq.sock"))).unwrap();
        Socket::listen(&*s).unwrap();
        assert!(Socket::is_listening(&*s));
    }

    /// FIOASYNC / F_SETFL(O_ASYNC) used to "succeed" on sockets while the
    /// hand-rolled `set_flags` never copied the bit — same silent lie as
    /// the missing ASYNC in take_settable before that was fixed.
    #[test]
    fn set_flags_keeps_o_async_on_a_socket() {
        let s = UnixSocketState::new();
        assert!(!s.flags().contains(OpenFlags::ASYNC));
        let mut f = s.flags();
        f.set(OpenFlags::ASYNC, true);
        s.set_flags(f).unwrap();
        assert!(
            s.flags().contains(OpenFlags::ASYNC),
            "O_ASYNC must survive set_flags so F_GETFL can see it"
        );
        f.set(OpenFlags::ASYNC, false);
        s.set_flags(f).unwrap();
        assert!(!s.flags().contains(OpenFlags::ASYNC));
    }

    /// A credential record only comes out once the bytes it was stamped on
    /// have been read, the earliest applicable one is the one reported, and a
    /// `recvmsg` that reads nothing new still gets the last answer -- the same
    /// byte/ancillary synchronization `pending_fds` uses.
    #[test]
    fn credentials_follow_the_bytes_they_were_stamped_on() {
        let s = UnixSocketState::new();
        let first = [1u8; 12];
        let second = [2u8; 12];
        {
            let mut inner = s.inner.lock();
            // Two messages of four bytes each, as `write` would tag them: the
            // offset is the index of the message's FIRST byte.
            inner.pending_creds.push_back((0, first));
            inner.pending_creds.push_back((4, second));
            inner.total_written = 8;
        }
        assert_eq!(
            Socket::recv_creds(&*s),
            None,
            "nothing has been read yet, so no message's credentials are due"
        );
        s.inner.lock().total_read = 4;
        assert_eq!(
            Socket::recv_creds(&*s),
            Some(first),
            "only the first message's bytes are consumed"
        );
        assert_eq!(
            Socket::recv_creds(&*s),
            Some(first),
            "a read that advances nothing keeps the connection's last answer"
        );
        s.inner.lock().total_read = 8;
        assert_eq!(Socket::recv_creds(&*s), Some(second));
        assert!(s.inner.lock().pending_creds.is_empty());
    }

    /// `listen` / `accept` on `SOCK_DGRAM` is `EOPNOTSUPP` (`unix_listen` /
    /// `unix_accept`). They used to succeed (listen) or hang (accept).
    #[test]
    fn listen_and_accept_refuse_datagram() {
        let s = UnixSocketState::new();
        s.set_socket_type(SocketType::SOCK_DGRAM);
        Socket::bind(&*s, Endpoint::Unix(String::from("/tmp/dgram.sock"))).unwrap();
        assert_eq!(Socket::listen(&*s), Err(LxError::EOPNOTSUPP));
    }

    #[async_std::test]
    async fn accept_on_datagram_is_eopnotsupp() {
        let s = UnixSocketState::new();
        s.set_socket_type(SocketType::SOCK_DGRAM);
        assert_eq!(Socket::accept(&*s).await.err(), Some(LxError::EOPNOTSUPP));
    }

    /// `listen` without `bind` must be `EINVAL` (`unix_listen`: no local
    /// address). It used to mark the socket listening with an empty path.
    #[test]
    fn listen_without_bind_is_einval() {
        let s = UnixSocketState::new();
        assert_eq!(Socket::listen(&*s), Err(LxError::EINVAL));
        Socket::bind(&*s, Endpoint::Unix(String::from("/tmp/listen.sock"))).unwrap();
        assert!(Socket::listen(&*s).is_ok());
        assert!(s.is_listening());
    }

    /// Unbound `getsockname` must succeed with an empty path (`unix_getname`
    /// returns just `AF_UNIX`). `endpoint()` used to yield `None` → `EINVAL`.
    #[test]
    fn unbound_endpoint_is_empty_unix_not_none() {
        let s = UnixSocketState::new();
        match s.endpoint() {
            Some(Endpoint::Unix(p)) => assert!(p.is_empty(), "unnamed: empty path"),
            other => panic!("expected Some(Unix(\"\")), got {:?}", other),
        }
        Socket::bind(&*s, Endpoint::Unix(String::from("/tmp/named.sock"))).unwrap();
        match s.endpoint() {
            Some(Endpoint::Unix(p)) => assert_eq!(p, "/tmp/named.sock"),
            other => panic!("expected Some(Unix(/tmp/named.sock)), got {:?}", other),
        }
    }

    /// `SO_PASSCRED` is off until someone asks for it, it survives being asked
    /// for, and it is PER END: chromium's browser turns it on for its own end
    /// of the pair and never touches the end it hands to the zygote, so a flag
    /// that leaked across would have the child's `recvmsg` carrying
    /// credentials nobody asked it to carry.
    #[test]
    fn passcred_is_off_by_default_and_belongs_to_one_end() {
        let mine = UnixSocketState::new();
        let theirs = UnixSocketState::new();
        UnixSocketState::connect_pair(&mine, &theirs);
        assert!(!Socket::passcred(&*mine));
        assert!(!Socket::passcred(&*theirs));

        assert_eq!(Socket::set_passcred(&*mine, true), Ok(0));
        assert!(Socket::passcred(&*mine));
        assert!(
            !Socket::passcred(&*theirs),
            "the peer never asked for credentials"
        );

        // And it can be turned back off, which is what a zero `optval` means.
        assert_eq!(Socket::set_passcred(&*mine, false), Ok(0));
        assert!(!Socket::passcred(&*mine));
    }

    /// `SO_TYPE` must report what `socket`/`socketpair` asked for. The default
    /// is STREAM; DGRAM/SEQPACKET survive `set_socket_type`.
    #[test]
    fn socket_type_reports_what_was_asked_for() {
        let s = UnixSocketState::new();
        assert_eq!(Socket::socket_type(&*s), Some(SocketType::SOCK_STREAM));
        s.set_socket_type(SocketType::SOCK_DGRAM);
        assert_eq!(Socket::socket_type(&*s), Some(SocketType::SOCK_DGRAM));
        s.set_socket_type(SocketType::SOCK_SEQPACKET);
        assert_eq!(Socket::socket_type(&*s), Some(SocketType::SOCK_SEQPACKET));
    }

    /// A second `bind` on an already-bound socket is `EINVAL` (`unix_bind`).
    /// It used to overwrite the path and leave the first registry entry.
    /// What `sys_connect` relies on to give the client the server's pid for
    /// `SO_PEERCRED`: the listener's owner can be read back and copied.
    #[test]
    fn owner_pid_reads_back_for_the_server_end() {
        let listener = UnixSocketState::new();
        listener.set_owner_pid(42);
        let server_side = UnixSocketState::new();
        assert_eq!(server_side.owner_pid(), 0);
        server_side.set_owner_pid(listener.owner_pid());
        let client = UnixSocketState::new();
        UnixSocketState::connect_pair(&client, &server_side);
        assert_eq!(client.peer_pid(), Some(42));
    }

    #[test]
    fn binding_twice_is_einval() {
        let s = UnixSocketState::new();
        Socket::bind(&*s, Endpoint::Unix(String::from("/tmp/once.sock"))).unwrap();
        assert_eq!(
            Socket::bind(&*s, Endpoint::Unix(String::from("/tmp/twice.sock"))),
            Err(LxError::EINVAL)
        );
        assert_eq!(s.bound_path(), "/tmp/once.sock");
    }

    /// `accept` on a socket that never listened is `EINVAL`. It used to
    /// wait (or `EAGAIN`) as if a queue existed.
    #[async_std::test]
    async fn accept_without_listen_is_einval() {
        let s = UnixSocketState::new();
        assert_eq!(Socket::accept(&*s).await.err(), Some(LxError::EINVAL));
        Socket::bind(&*s, Endpoint::Unix(String::from("/tmp/accept.sock"))).unwrap();
        // Bound but not listening is still EINVAL.
        assert_eq!(Socket::accept(&*s).await.err(), Some(LxError::EINVAL));
    }

    /// A second `connect` on an already-wired socket is `EISCONN`. It used
    /// to rewire the peer and queue another accept. A listening one is
    /// `EINVAL`: `unix_stream_connect` answers `EISCONN` only for
    /// `TCP_ESTABLISHED`, and every state but `TCP_CLOSE` and that one
    /// (`TCP_LISTEN` among them) falls to its `default: err = -EINVAL`.
    #[test]
    fn a_second_connect_is_eisconn() {
        let fresh = UnixSocketState::new();
        assert!(fresh.may_connect().is_ok());
        let (a, b) = (UnixSocketState::new(), UnixSocketState::new());
        UnixSocketState::connect_pair(&a, &b);
        assert_eq!(a.may_connect(), Err(LxError::EISCONN));
        assert!(a.is_connected());
        let listener = UnixSocketState::new();
        Socket::bind(
            &*listener,
            Endpoint::Unix(String::from("/tmp/eisconn.sock")),
        )
        .unwrap();
        Socket::listen(&*listener).unwrap();
        assert_eq!(listener.may_connect(), Err(LxError::EINVAL));
    }

    /// Reproduces the X11 connection-setup race: an X client writes its first
    /// bytes (the connection setup) immediately after `connect()`, before the
    /// server calls `accept()`. With connect-time wiring those bytes must be
    /// buffered for the server, not rejected with `ENOTCONN`.
    #[test]
    fn client_write_before_accept_is_buffered() {
        let server = UnixSocketState::new();
        server.inner.lock().is_listening = true;

        // Simulate what sys_connect now does: create the server-side endpoint,
        // wire it to the client, and queue it for accept().
        let client = UnixSocketState::new();
        let server_side = UnixSocketState::new();
        server_side.set_path(String::from("\0/tmp/.X11-unix/X0"));
        UnixSocketState::connect_pair(&client, &server_side);
        server.push_accept(server_side.clone());

        // Client sends the handshake before the server has accepted.
        let n = Socket::write(&*client, b"x11-setup", None).expect("write before accept");
        assert_eq!(n, 9);

        // The bytes are waiting on the server side; the connection is queued.
        assert_eq!(server_side.inner.lock().buffer.len(), 9);
        assert_eq!(server.inner.lock().accept_queue.len(), 1);
    }

    /// connect() errno split, as Linux: a PATHNAME nobody bound is ENOENT
    /// (no socket file exists); an ABSTRACT name nobody bound is
    /// ECONNREFUSED (no file to speak of, "no listener"); a bound-but-not-
    /// listening socket is ECONNREFUSED; a listener resolves. The pathname
    /// ENOENT is what PulseAudio's stale-socket check needs -- ECONNREFUSED
    /// made it unlink a phantom file and refuse to create /run/pulse/native.
    #[test]
    fn connect_resolution_is_enoent_then_econnrefused_then_ok() {
        let path = String::from("/run/pulse/native-test-resolve");
        assert!(matches!(
            UnixSocketState::resolve_listener(&path),
            Err(LxError::ENOENT)
        ));
        let abstract_name = String::from("\0/tmp/.X11-unix/Xtest-resolve");
        assert!(matches!(
            UnixSocketState::resolve_listener(&abstract_name),
            Err(LxError::ECONNREFUSED)
        ));
        let s = UnixSocketState::new();
        UnixSocketState::register(path.clone(), s.clone()).unwrap();
        assert!(matches!(
            UnixSocketState::resolve_listener(&path),
            Err(LxError::ECONNREFUSED)
        ));
        s.inner.lock().is_listening = true;
        assert!(UnixSocketState::resolve_listener(&path).is_ok());
    }

    /// A socket with no peer must report `ENOTCONN` on write.
    #[test]
    fn write_without_peer_is_enotconn() {
        let lone = UnixSocketState::new();
        assert!(matches!(
            Socket::write(&*lone, b"x", None),
            Err(LxError::ENOTCONN)
        ));
    }

    /// bind registry: register/lookup and duplicate-bind refusal; unregister
    /// is identity-checked, so a dying same-path sibling (an accepted socket
    /// carries the listener's path, dup() handles do too) can NEVER evict a
    /// live listener — that eviction was exactly the bug that made Wayland
    /// clients get ECONNREFUSED as soon as the compositor closed its first
    /// accepted connection.
    #[test]
    fn register_lookup_roundtrip() {
        let path = String::from("\0/tmp/.X11-unix/Xtest-reg");
        let s = UnixSocketState::new();
        UnixSocketState::register(path.clone(), s.clone()).unwrap();
        assert!(UnixSocketState::lookup(&path).is_some());

        let s2 = UnixSocketState::new();
        assert!(matches!(
            UnixSocketState::register(path.clone(), s2),
            Err(LxError::EADDRINUSE)
        ));

        // A same-path sibling dying (its Drop calls unregister) must not
        // remove the live listener's entry.
        let sibling = UnixSocketState::new();
        sibling.set_path(path.clone());
        drop(sibling);
        assert!(UnixSocketState::lookup(&path).is_some());

        // Explicit unregister while the listener is alive is a no-op too.
        UnixSocketState::unregister(&path);
        assert!(UnixSocketState::lookup(&path).is_some());

        // Once the listener itself dies, the entry goes with it.
        drop(s);
        assert!(UnixSocketState::lookup(&path).is_none());
    }

    /// A reader blocked on an empty socket is woken by the peer's write (no
    /// retry timer involved — the eventbus subscription must fire).
    #[async_std::test]
    async fn blocked_read_wakes_on_peer_write() {
        let a = UnixSocketState::new();
        let b = UnixSocketState::new();
        UnixSocketState::connect_pair(&a, &b);

        let reader = {
            let b = b.clone();
            async_std::task::spawn(async move {
                let mut buf = [0u8; 8];
                let (r, _) = Socket::read(&*b, &mut buf).await;
                (r.unwrap(), buf)
            })
        };
        // Give the reader a chance to park on the eventbus first.
        async_std::task::sleep(core::time::Duration::from_millis(20)).await;
        Socket::write(&*a, b"hola", None).unwrap();
        let (n, buf) = reader.await;
        assert_eq!(&buf[..n], b"hola");
    }

    /// Dropping the last handle of one end must wake and EOF a blocked reader
    /// on the other end, even without an explicit shutdown().
    #[async_std::test]
    async fn blocked_read_eofs_when_peer_drops() {
        let a = UnixSocketState::new();
        let b = UnixSocketState::new();
        UnixSocketState::connect_pair(&a, &b);

        let reader = {
            let b = b.clone();
            async_std::task::spawn(async move {
                let mut buf = [0u8; 8];
                let (r, _) = Socket::read(&*b, &mut buf).await;
                r.unwrap()
            })
        };
        async_std::task::sleep(core::time::Duration::from_millis(20)).await;
        drop(a);
        assert_eq!(reader.await, 0, "peer drop must read as EOF");
    }

    /// End-to-end: after the server accepts, it reads what the client wrote
    /// before the accept, and its reply reaches the client (full duplex).
    #[async_std::test]
    async fn accept_then_full_duplex() {
        let server = UnixSocketState::new();
        server.inner.lock().is_listening = true;

        let client = UnixSocketState::new();
        let server_side = UnixSocketState::new();
        UnixSocketState::connect_pair(&client, &server_side);
        server.push_accept(server_side);
        Socket::write(&*client, b"ping", None).unwrap();

        let (accepted, _ep) = Socket::accept(&*server).await.unwrap();

        // Server reads the bytes the client sent before accept.
        let mut buf = [0u8; 16];
        let n = accepted.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"ping");

        // Reply path: server -> client.
        accepted.write(b"pong").unwrap();
        let mut cbuf = [0u8; 16];
        let (r, _) = Socket::read(&*client, &mut cbuf).await;
        assert_eq!(&cbuf[..r.unwrap()], b"pong");
    }

    /// connect_pair must NOT latch WRITABLE. Even if something else sets it,
    /// async_poll(POLLIN) on an empty connected socket must stay Pending
    /// without a synchronous wake — otherwise every poll/epoll re-scan busy-
    /// spins (or leaked wakers before Drop unsubscribed).
    #[test]
    fn poll_in_empty_connected_does_not_spuriously_wake() {
        use core::sync::atomic::{AtomicBool, Ordering};
        use core::task::{RawWaker, RawWakerVTable, Waker};

        static WOKE: AtomicBool = AtomicBool::new(false);

        fn raw(ptr: *const ()) -> RawWaker {
            fn clone(ptr: *const ()) -> RawWaker {
                raw(ptr)
            }
            fn wake(_: *const ()) {
                WOKE.store(true, Ordering::SeqCst);
            }
            fn wake_by_ref(_: *const ()) {
                WOKE.store(true, Ordering::SeqCst);
            }
            fn drop(_: *const ()) {}
            RawWaker::new(ptr, &RawWakerVTable::new(clone, wake, wake_by_ref, drop))
        }

        WOKE.store(false, Ordering::SeqCst);
        let a = UnixSocketState::new();
        let b = UnixSocketState::new();
        UnixSocketState::connect_pair(&a, &b);
        assert!(
            a.inner.lock().buffer.is_empty(),
            "precondition: empty receive buffer"
        );
        // Simulate the old connect_pair latch — POLLIN must still ignore it.
        a.inner.lock().eventbus.set(Event::WRITABLE);

        let waker = unsafe { Waker::from_raw(raw(core::ptr::null())) };
        let mut cx = Context::from_waker(&waker);
        let mut fut = UnixPollWait {
            sock: &a,
            events: PollEvents::IN,
            sub_id: None,
            until: None,
            timer: None,
            need: 0,
        };
        match Pin::new(&mut fut).poll(&mut cx) {
            Poll::Pending => {}
            Poll::Ready(Ok(_status)) => {
                panic!("POLLIN on empty connected socket must be Pending, got Ready")
            }
            Poll::Ready(Err(e)) => panic!("unexpected err {:?}", e),
        }
        assert!(
            !WOKE.load(Ordering::SeqCst),
            "latched WRITABLE must not wake a POLLIN-only waiter"
        );
        assert!(
            fut.sub_id.is_some(),
            "POLLIN waiter must retain a bus subscription while Pending"
        );
        let n_after_park = a.inner.lock().eventbus.get_callback_len();
        assert!(n_after_park >= 1, "subscription must be on the bus");

        // Dropping the future (as poll/epoll do every re-scan) must unsubscribe
        // — otherwise each scan leaks a callback and fills the bus.
        drop(fut);
        assert_eq!(
            a.inner.lock().eventbus.get_callback_len(),
            n_after_park - 1,
            "Drop must unsubscribe the parked POLLIN waker"
        );

        // POLLOUT on a connected socket is ready immediately (writable).
        let mut fut_out = UnixPollWait {
            sock: &a,
            events: PollEvents::OUT,
            sub_id: None,
            until: None,
            timer: None,
            need: 0,
        };
        match Pin::new(&mut fut_out).poll(&mut cx) {
            Poll::Ready(Ok(status)) => {
                assert!(status.write, "connected peer ⇒ writable");
            }
            other => panic!("POLLOUT expected Ready(write), got {:?}", other),
        }
    }

    /// `POLLRDNORM` alone is the streams spelling of "readable". Using
    /// `contains(IN)` made `want_read` false, so the
    /// `(!want_read && !want_write)` fallback answered Ready on an empty
    /// socket — the wait never blocked.
    #[test]
    fn poll_rdnorm_empty_connected_stays_pending() {
        use core::task::{RawWaker, RawWakerVTable, Waker};

        fn raw(ptr: *const ()) -> RawWaker {
            fn clone(ptr: *const ()) -> RawWaker {
                raw(ptr)
            }
            fn wake(_: *const ()) {}
            fn wake_by_ref(_: *const ()) {}
            fn drop(_: *const ()) {}
            RawWaker::new(ptr, &RawWakerVTable::new(clone, wake, wake_by_ref, drop))
        }

        let a = UnixSocketState::new();
        let b = UnixSocketState::new();
        UnixSocketState::connect_pair(&a, &b);
        let waker = unsafe { Waker::from_raw(raw(core::ptr::null())) };
        let mut cx = Context::from_waker(&waker);
        let mut fut = UnixPollWait {
            sock: &a,
            events: PollEvents::RDNORM,
            sub_id: None,
            until: None,
            timer: None,
            need: 0,
        };
        match Pin::new(&mut fut).poll(&mut cx) {
            Poll::Pending => {}
            Poll::Ready(Ok(_)) => {
                panic!("POLLRDNORM on empty connected socket must be Pending, not Ready")
            }
            Poll::Ready(Err(e)) => panic!("unexpected err {:?}", e),
        }
        assert!(
            fut.sub_id.is_some(),
            "RDNORM waiter must park on READABLE like IN"
        );
    }

    /// `unix_stream_read_generic`: `if (sk->sk_state != TCP_ESTABLISHED)
    /// return -EINVAL;`. A read on a socket that was never connected used to
    /// park on the eventbus forever (nothing can ever write to it), or answer
    /// EAGAIN on a non-blocking one -- "try again" for a condition that no
    /// retry can change. Blocking or not, the answer is EINVAL.
    #[async_std::test]
    async fn read_on_a_never_connected_socket_is_einval() {
        let lone = UnixSocketState::new();
        let mut buf = [0u8; 8];
        let (r, _) = Socket::read(&*lone, &mut buf).await;
        assert!(matches!(r, Err(LxError::EINVAL)), "blocking: {:?}", r);

        lone.inner.lock().flags |= OpenFlags::NON_BLOCK;
        let (r, _) = Socket::read(&*lone, &mut buf).await;
        assert!(matches!(r, Err(LxError::EINVAL)), "non-blocking: {:?}", r);

        // A listener is not a stream either.
        let listener = UnixSocketState::new();
        listener.inner.lock().is_listening = true;
        let (r, _) = Socket::read(&*listener, &mut buf).await;
        assert!(matches!(r, Err(LxError::EINVAL)), "listener: {:?}", r);
    }

    /// Linux reports `RCV_SHUTDOWN` as EOF only once the receive queue is
    /// empty: bytes the peer sent before `shutdown(SHUT_RD)` are still
    /// delivered. Answering 0 straight away dropped them on the floor.
    #[async_std::test]
    async fn shutdown_rd_delivers_what_was_already_queued_before_eof() {
        let a = UnixSocketState::new();
        let b = UnixSocketState::new();
        UnixSocketState::connect_pair(&a, &b);
        Socket::write(&*a, b"queued", None).unwrap();

        assert!(Socket::shutdown(&*b, 0).is_ok(), "SHUT_RD");
        let mut buf = [0u8; 16];
        let (r, _) = Socket::read(&*b, &mut buf).await;
        assert_eq!(r.unwrap(), 6, "the queued bytes come out first");
        assert_eq!(&buf[..6], b"queued");
        let (r, _) = Socket::read(&*b, &mut buf).await;
        assert_eq!(r.unwrap(), 0, "then EOF, without blocking");
    }

    /// `unix_shutdown`: `if (mode < SHUT_RD || mode > SHUT_RDWR) return
    /// -EINVAL;`. Any other value used to match neither half and return Ok
    /// with both halves still open.
    #[test]
    fn shutdown_refuses_a_how_that_is_not_a_how() {
        let a = UnixSocketState::new();
        let b = UnixSocketState::new();
        UnixSocketState::connect_pair(&a, &b);

        for bogus in [3usize, 0x2a, usize::MAX] {
            assert!(
                matches!(Socket::shutdown(&*a, bogus), Err(LxError::EINVAL)),
                "how={:#x}",
                bogus
            );
        }
        let ai = a.inner.lock();
        assert!(!ai.read_closed && !ai.write_closed, "nothing was shut down");
        drop(ai);
        // The three real values still act: SHUT_WR on one side, and
        // SHUT_RDWR (2, the upper bound of the check) on the other closes
        // both halves at once.
        assert!(Socket::shutdown(&*a, 1).is_ok());
        assert!(a.inner.lock().write_closed);
        assert!(matches!(
            Socket::write(&*a, b"x", None),
            Err(LxError::EPIPE)
        ));
        assert!(Socket::shutdown(&*b, 2).is_ok(), "SHUT_RDWR is a how");
        let bi = b.inner.lock();
        assert!(bi.read_closed && bi.write_closed, "SHUT_RDWR closes both");
    }
}

#[cfg(test)]
mod fd_passing_tests {
    use super::*;

    /// Two connected endpoints: bytes written to `.0` arrive at `.1`.
    fn pair() -> (Arc<UnixSocketState>, Arc<UnixSocketState>) {
        let a = UnixSocketState::new();
        let b = UnixSocketState::new();
        UnixSocketState::connect_pair(&a, &b);
        (a, b)
    }

    /// Some file to pass. A socket is one, and it needs no filesystem.
    fn a_file() -> Arc<dyn FileLike> {
        UnixSocketState::new()
    }

    /// Whether two handles are the same object — the only thing that matters
    /// about a passed descriptor.
    fn same(x: &Arc<dyn FileLike>, y: &Arc<dyn FileLike>) -> bool {
        core::ptr::eq(Arc::as_ptr(x) as *const u8, Arc::as_ptr(y) as *const u8)
    }

    /// Send `bytes` with `fds` attached.
    fn send_with(from: &Arc<UnixSocketState>, mut fds: Vec<Arc<dyn FileLike>>, bytes: &[u8]) {
        Socket::send_msg(&**from, bytes, None, &mut fds).expect("send_msg");
        assert!(fds.is_empty());
    }

    /// Read `n` bytes on `at` with `read`, which takes no descriptors.
    async fn recv_bytes(at: &Arc<UnixSocketState>, n: usize) -> usize {
        let mut buf = vec![0u8; n];
        Socket::read(&**at, &mut buf).await.0.expect("read")
    }

    /// `recvmsg` of `n` bytes on `at`: how many came, and the descriptors
    /// that came with them.
    async fn recv_msg(at: &Arc<UnixSocketState>, n: usize) -> (usize, Vec<Arc<dyn FileLike>>) {
        let mut buf = vec![0u8; n];
        let (got, _, fds) = Socket::recv_msg(&**at, &mut buf, false).await;
        (got.expect("recvmsg"), fds)
    }

    #[async_std::test]
    async fn a_descriptor_arrives_with_the_message_it_was_sent_with() {
        let (a, b) = pair();
        let f = a_file();
        send_with(&a, vec![f.clone()], b"hola");
        assert_eq!(b.inner.lock().pending_fds.len(), 1, "queued with the bytes");
        let (n, got) = recv_msg(&b, 4).await;
        assert_eq!((n, got.len()), (4, 1));
        assert!(same(&got[0], &f));
        assert!(b.inner.lock().pending_fds.is_empty());
    }

    #[async_std::test]
    async fn a_batch_comes_out_whole_and_in_order() {
        // However many the receiver has room for: what it cannot install is
        // its to drop (`scm_detach_fds`, `MSG_CTRUNC`), not the next read's.
        let (a, b) = pair();
        let f: Vec<Arc<dyn FileLike>> = (0..3).map(|_| a_file()).collect();
        send_with(&a, f.clone(), b"hola");
        let (_, got) = recv_msg(&b, 4).await;
        assert_eq!(got.len(), 3);
        for (want, have) in f.iter().zip(got.iter()) {
            assert!(same(want, have), "in the order they were sent");
        }
    }

    #[async_std::test]
    async fn one_read_over_two_messages_takes_both_batches() {
        let (a, b) = pair();
        let first: Vec<Arc<dyn FileLike>> = (0..3).map(|_| a_file()).collect();
        let second = a_file();
        send_with(&a, first.clone(), b"uno");
        send_with(&a, vec![second.clone()], b"dos");
        let (n, got) = recv_msg(&b, 6).await;
        assert_eq!((n, got.len()), (6, 4));
        assert!(same(&got[0], &first[0]) && same(&got[2], &first[2]));
        assert!(same(&got[3], &second));
    }

    /// A read that does not collect the descriptors of the message it
    /// reads into (a plain `read`, a `recvmsg` with no control buffer) is
    /// the end of them, as `scm_destroy` is on Linux, and at once: they
    /// used to wait at the head of the queue until the next read, holding
    /// the passed file open and the sender's in-flight count up -- for
    /// good, when the message read was the last one.
    #[async_std::test]
    async fn descriptors_a_plain_read_reaches_are_closed_by_that_read() {
        let (a, b) = pair();
        let one = a_file();
        let two = a_file();
        send_with(&a, vec![one.clone()], b"aaaa");
        send_with(&a, vec![two.clone()], b"bbbb");
        assert_eq!(recv_bytes(&b, 4).await, 4);
        assert_eq!(Arc::strong_count(&one), 1, "closed by the read itself");
        assert_eq!(
            b.inner.lock().pending_fds.len(),
            1,
            "the next message's stay"
        );
        let (_, got) = recv_msg(&b, 4).await;
        assert_eq!(got.len(), 1, "only the message just read brings its fds");
        assert!(same(&got[0], &two));
    }

    #[async_std::test]
    async fn each_message_hands_over_its_own_descriptors_and_not_the_next_ones() {
        // The reason the fds are tagged with a byte offset at all: a peer that
        // reads a header first and the body second must get the first
        // message's descriptor with the first message.
        let (a, b) = pair();
        let one = a_file();
        let two = a_file();
        send_with(&a, vec![one.clone()], b"aaaa");
        send_with(&a, vec![two.clone()], b"bbbb");

        let (_, got) = recv_msg(&b, 4).await;
        assert_eq!(got.len(), 1);
        assert!(same(&got[0], &one));

        let (_, got) = recv_msg(&b, 4).await;
        assert_eq!(got.len(), 1);
        assert!(same(&got[0], &two));
    }

    #[async_std::test]
    async fn a_descriptor_sent_with_a_message_nobody_has_read_yet_waits() {
        let (a, b) = pair();
        send_with(&a, vec![a_file()], b"aaaa");
        send_with(&a, vec![a_file()], b"bbbb");
        // Only the first message has been read, so only its descriptor is due.
        assert_eq!(recv_msg(&b, 4).await.1.len(), 1);
        assert_eq!(b.inner.lock().pending_fds.len(), 1);
    }

    #[test]
    fn passing_a_descriptor_with_no_peer_is_enotconn() {
        // Not a panic and not a silent success: the caller has to learn that
        // the file did not go anywhere.
        let lone = UnixSocketState::new();
        let mut fds = vec![a_file()];
        assert!(matches!(
            Socket::send_msg(&*lone, b"x", None, &mut fds),
            Err(LxError::ENOTCONN)
        ));
        assert_eq!(fds.len(), 1, "still the caller's");
    }

    #[async_std::test]
    async fn a_message_without_descriptors_hands_back_none() {
        let (a, b) = pair();
        send_with(&a, Vec::new(), b"hola");
        let (n, got) = recv_msg(&b, 4).await;
        assert_eq!((n, got.len()), (4, 0));
    }
}

#[cfg(test)]
mod write_room_tests {
    //! `POLLOUT` and the blocking writer on a unix stream socket, which
    //! Linux decides from the room in the peer's queue and this kernel
    //! decided from the peer being alive: a writer facing a full queue was
    //! told "go ahead", got `EAGAIN` from a blocking fd, and had nobody to
    //! wake it once the reader drained.

    use super::*;
    use alloc::task::Wake;
    use alloc::vec;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use core::task::Waker;

    /// A waker that counts its wakes.
    struct Counter(AtomicUsize);

    impl Wake for Counter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn counting_waker() -> (Arc<Counter>, Waker) {
        let counter = Arc::new(Counter(AtomicUsize::new(0)));
        (counter.clone(), Waker::from(counter))
    }

    fn pair() -> (Arc<UnixSocketState>, Arc<UnixSocketState>) {
        let a = UnixSocketState::new();
        let b = UnixSocketState::new();
        UnixSocketState::connect_pair(&a, &b);
        (a, b)
    }

    /// A read that has data waiting resolves on its first poll.
    fn read_now(sock: &UnixSocketState, buf: &mut [u8]) -> usize {
        async_std::task::block_on(Socket::read(sock, buf))
            .0
            .unwrap()
    }

    /// Write from `a` until its peer's queue is full.
    fn fill(a: &UnixSocketState) {
        let chunk = vec![7u8; 1 << 20];
        loop {
            match Socket::write(a, &chunk, None) {
                Ok(_) => {}
                Err(LxError::EAGAIN) => return,
                Err(e) => panic!("filling: {:?}", e),
            }
        }
    }

    fn poll_out<'a>(
        sock: &'a UnixSocketState,
        waker: &Waker,
    ) -> (Poll<LxResult<PollStatus>>, UnixPollWait<'a>) {
        wait_room(sock, 0, waker)
    }

    /// A blocking `sendmsg` of a `need`-byte message waiting for room.
    fn wait_room<'a>(
        sock: &'a UnixSocketState,
        need: usize,
        waker: &Waker,
    ) -> (Poll<LxResult<PollStatus>>, UnixPollWait<'a>) {
        let mut fut = UnixPollWait {
            sock,
            events: PollEvents::OUT,
            sub_id: None,
            until: None,
            timer: None,
            need,
        };
        let mut cx = Context::from_waker(waker);
        let polled = Pin::new(&mut fut).poll(&mut cx);
        (polled, fut)
    }

    #[test]
    fn a_write_would_not_block_without_a_peer_or_with_room_and_blocks_on_a_full_queue() {
        // No live peer: ENOTCONN/EPIPE come back at once.
        assert!(write_would_not_block(false, None));
        let room = PeerQueue {
            space: 1,
            read_closed: false,
            need: 0,
        };
        let full = PeerQueue {
            space: 0,
            read_closed: false,
            need: 0,
        };
        assert!(write_would_not_block(false, Some(room)));
        assert!(!write_would_not_block(false, Some(full)));
        // A shut write side, or a peer that stopped reading, answer EPIPE at
        // once whatever the queue holds.
        assert!(write_would_not_block(true, Some(full)));
        assert!(write_would_not_block(
            false,
            Some(PeerQueue {
                space: 0,
                read_closed: true,
                need: 0,
            })
        ));
        // A message waiting for 20 bytes is not helped by 10.
        let short = PeerQueue {
            space: 10,
            read_closed: false,
            need: 20,
        };
        assert!(!write_would_not_block(false, Some(short)));
        assert!(write_would_not_block(
            false,
            Some(PeerQueue { space: 20, ..short })
        ));
    }

    /// A `SOCK_SEQPACKET` message bigger than the room left is `EAGAIN`,
    /// and the blocking `sendmsg` waited on `POLLOUT`, which calls any room
    /// at all writable: it went `EAGAIN`, poll ready, `EAGAIN` for ever
    /// without sleeping. Now it waits for room for its message, and the
    /// drain that makes it -- which does not start from full -- wakes it.
    #[test]
    fn a_message_bigger_than_the_room_left_parks_until_it_fits() {
        let (a, b) = seqpacket_pair();
        Socket::write(&*a, &[1u8; 16], None).unwrap();
        Socket::write(&*a, &vec![2u8; UNIX_STREAM_BUF_MAX - 16 - 10], None).unwrap();
        assert_eq!(Socket::write(&*a, &[3u8; 20], None), Err(LxError::EAGAIN));
        let (wakes, waker) = counting_waker();
        let (polled, fut) = wait_room(&a, 20, &waker);
        assert!(
            polled.is_pending(),
            "ten bytes of room is no room for twenty"
        );
        let mut buf = [0u8; 16];
        assert_eq!(read_now(&b, &mut buf), 16);
        assert_eq!(
            wakes.0.load(Ordering::SeqCst),
            1,
            "the drain that makes room for the message wakes its sender"
        );
        let mut fut = fut;
        let mut cx = Context::from_waker(&waker);
        assert!(matches!(
            Pin::new(&mut fut).poll(&mut cx),
            Poll::Ready(Ok(PollStatus { write: true, .. }))
        ));
        assert_eq!(Socket::write(&*a, &[3u8; 20], None), Ok(20));
    }

    fn seqpacket_pair() -> (Arc<UnixSocketState>, Arc<UnixSocketState>) {
        let (a, b) = pair();
        a.set_socket_type(SocketType::SOCK_SEQPACKET);
        b.set_socket_type(SocketType::SOCK_SEQPACKET);
        (a, b)
    }

    /// Two writers on one end, and one need for room they used to share:
    /// a smaller send that went in cleared it, and a bigger one that did
    /// not overwrote it. Either way the drain that made room for the first
    /// writer's message woke nobody, and that writer slept for ever.
    #[test]
    fn a_writer_waiting_for_room_is_not_forgotten_for_another_writer() {
        for other_fits in [true, false] {
            let (a, b) = seqpacket_pair();
            Socket::write(&*a, &[1u8; 16], None).unwrap();
            Socket::write(&*a, &vec![2u8; UNIX_STREAM_BUF_MAX - 16 - 15], None).unwrap();
            // Fifteen bytes of room. The first writer's twenty do not fit.
            assert_eq!(Socket::write(&*a, &[3u8; 20], None), Err(LxError::EAGAIN));
            let (wakes, waker) = counting_waker();
            let (polled, fut) = wait_room(&a, 20, &waker);
            assert!(polled.is_pending());
            if other_fits {
                // Another thread's five bytes go in: ten bytes of room.
                assert_eq!(Socket::write(&*a, &[4u8; 5], None), Ok(5));
            } else {
                // Another thread's message is far too big for now.
                assert_eq!(
                    Socket::write(&*a, &vec![4u8; 1 << 20], None),
                    Err(LxError::EAGAIN)
                );
            }
            // Room for twenty, not for a megabyte.
            let mut buf = [0u8; 16];
            assert_eq!(read_now(&b, &mut buf), 16);
            assert_eq!(
                wakes.0.load(Ordering::SeqCst),
                1,
                "other_fits={}: the first writer was not woken",
                other_fits
            );
            let mut fut = fut;
            let mut cx = Context::from_waker(&waker);
            assert!(Pin::new(&mut fut).poll(&mut cx).is_ready());
            assert_eq!(Socket::write(&*a, &[3u8; 20], None), Ok(20));
        }
    }

    /// The big writer woken with the small one checks its own size, does
    /// not fit, and is woken again by the drain that makes its room.
    #[test]
    fn a_writer_woken_for_another_writer_s_room_waits_again_for_its_own() {
        let (a, b) = seqpacket_pair();
        Socket::write(&*a, &[1u8; 16], None).unwrap();
        Socket::write(&*a, &vec![2u8; UNIX_STREAM_BUF_MAX - 16 - 15], None).unwrap();
        let (big_wakes, big_waker) = counting_waker();
        let (polled, big) = wait_room(&a, 1 << 20, &big_waker);
        assert!(polled.is_pending());
        let (_small_wakes, small_waker) = counting_waker();
        let (polled, _small) = wait_room(&a, 20, &small_waker);
        assert!(polled.is_pending());
        let mut buf = [0u8; 16];
        assert_eq!(read_now(&b, &mut buf), 16);
        let mut big = big;
        let mut cx = Context::from_waker(&big_waker);
        assert!(Pin::new(&mut big).poll(&mut cx).is_pending(), "31 bytes");
        let woken = big_wakes.0.load(Ordering::SeqCst);
        let mut rest = vec![0u8; UNIX_STREAM_BUF_MAX];
        assert!(read_now(&b, &mut rest) > 0);
        assert!(big_wakes.0.load(Ordering::SeqCst) > woken);
        assert!(Pin::new(&mut big).poll(&mut cx).is_ready());
    }

    #[test]
    fn the_queue_stops_at_its_bound_and_pollout_says_so() {
        let (a, b) = pair();
        assert!(
            Socket::poll(&*a, PollEvents::OUT).1,
            "fresh pair is writable"
        );
        fill(&a);
        assert_eq!(b.inner.lock().buffer.len(), UNIX_STREAM_BUF_MAX);
        assert!(
            !Socket::poll(&*a, PollEvents::OUT).1,
            "POLLOUT on a full queue used to say writable"
        );
        // The bound is a stream bound: a write takes what fits.
        let mut buf = [0u8; 10];
        assert_eq!(read_now(&b, &mut buf), 10);
        assert_eq!(Socket::write(&*a, &[1u8; 64], None).unwrap(), 10);
        assert!(!Socket::poll(&*a, PollEvents::OUT).1);
    }

    #[test]
    fn a_writer_parked_on_a_full_queue_is_woken_by_a_read_and_nothing_stays_latched() {
        let (a, b) = pair();
        fill(&a);
        let (wakes, waker) = counting_waker();
        let (polled, fut) = poll_out(&a, &waker);
        assert!(polled.is_pending(), "no room: the writer must park");
        assert!(fut.sub_id.is_some(), "parked means a waker on our bus");
        assert_eq!(wakes.0.load(Ordering::SeqCst), 0);

        let mut buf = [0u8; 1];
        assert_eq!(read_now(&b, &mut buf), 1);
        assert_eq!(
            wakes.0.load(Ordering::SeqCst),
            1,
            "the drain of a full queue must wake the parked writer"
        );
        // The wake is a transition, not a latch: nothing is left on the bus
        // for the next POLLIN re-scan to trip over (the labwc busy-spin).
        assert!(!a.inner.lock().eventbus.events().contains(Event::WRITABLE));

        let mut fut = fut;
        let mut cx = Context::from_waker(&waker);
        match Pin::new(&mut fut).poll(&mut cx) {
            Poll::Ready(Ok(status)) => assert!(status.write),
            other => panic!(
                "after the drain the writer must be ready: {:?}",
                other.is_pending()
            ),
        }
        assert!(
            fut.sub_id.is_none(),
            "a ready future leaves no waker behind"
        );
    }

    #[test]
    fn a_drain_that_does_not_come_from_full_wakes_nobody() {
        // Not a parked writer's concern, but a POLLIN re-scan's: every wake
        // on this bus is a pass over its callbacks, so a socket that never
        // filled must not pulse on every read.
        let (a, b) = pair();
        Socket::write(&*a, b"hola", None).unwrap();
        let (wakes, waker) = counting_waker();
        let id = subscribe_waker_on(&a, Event::WRITABLE, &waker);
        let mut buf = [0u8; 4];
        assert_eq!(read_now(&b, &mut buf), 4);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
        a.inner.lock().eventbus.unsubscribe(id);
    }

    fn subscribe_waker_on(sock: &UnixSocketState, mask: Event, waker: &Waker) -> u64 {
        let mut inner = sock.inner.lock();
        crate::sync::subscribe_waker(&mut inner.eventbus, mask, waker).expect("subscribed")
    }

    #[test]
    fn the_peer_shutting_its_read_side_wakes_a_parked_writer_into_epipe() {
        let (a, b) = pair();
        fill(&a);
        let (wakes, waker) = counting_waker();
        let (polled, _fut) = poll_out(&a, &waker);
        assert!(polled.is_pending());
        Socket::shutdown(&*b, 0).unwrap();
        assert_eq!(
            wakes.0.load(Ordering::SeqCst),
            1,
            "SHUT_RD on the peer used to leave our writer asleep until close"
        );
        assert!(Socket::poll(&*a, PollEvents::OUT).1, "EPIPE does not block");
        assert!(matches!(
            Socket::write(&*a, b"x", None),
            Err(LxError::EPIPE)
        ));
    }

    #[test]
    fn shutting_our_own_write_side_wakes_our_parked_writer() {
        let (a, _b) = pair();
        fill(&a);
        let (wakes, waker) = counting_waker();
        let (polled, _fut) = poll_out(&a, &waker);
        assert!(polled.is_pending());
        Socket::shutdown(&*a, 1).unwrap();
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        assert!(Socket::poll(&*a, PollEvents::OUT).1);
        assert!(matches!(
            Socket::write(&*a, b"x", None),
            Err(LxError::EPIPE)
        ));
    }

    #[test]
    fn a_peer_that_goes_away_wakes_a_parked_writer() {
        let (a, b) = pair();
        fill(&a);
        let (wakes, waker) = counting_waker();
        let (polled, fut) = poll_out(&a, &waker);
        assert!(polled.is_pending());
        drop(b);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        let mut fut = fut;
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut fut).poll(&mut cx).is_ready());
    }

    /// The whole round trip the syscall layer runs for a blocking writer:
    /// `write` until `EAGAIN`, `async_poll(OUT)`, again -- against a reader
    /// that drains slowly. Every byte must arrive, in order.
    #[async_std::test]
    async fn a_blocking_writer_gets_every_byte_through_a_slow_reader() {
        let (a, b) = pair();
        let total = UNIX_STREAM_BUF_MAX + 3 * (1 << 20) + 17;
        let writer = {
            let a = a.clone();
            async_std::task::spawn(async move {
                let chunk = vec![0x5au8; 1 << 20];
                let mut sent = 0usize;
                while sent < total {
                    let want = (total - sent).min(chunk.len());
                    match Socket::write(&*a, &chunk[..want], None) {
                        Ok(n) => sent += n,
                        Err(LxError::EAGAIN) => {
                            FileLike::async_poll(&*a, PollEvents::OUT).await.unwrap();
                        }
                        Err(e) => panic!("writer: {:?}", e),
                    }
                }
                sent
            })
        };
        let mut got = 0usize;
        let mut buf = vec![0u8; 256 * 1024];
        while got < total {
            async_std::task::sleep(core::time::Duration::from_millis(1)).await;
            let (r, _) = Socket::read(&*b, &mut buf).await;
            let n = r.unwrap();
            assert!(buf[..n].iter().all(|&x| x == 0x5a));
            got += n;
        }
        assert_eq!(writer.await, total);
        assert_eq!(got, total);
    }
}

#[cfg(test)]
mod poll_subscription_soak_tests {
    //! The shape read out of the kernel panic photographed on 2026-10-21
    //! (`memory allocation of 16 bytes failed` inside
    //! `UnixSocketState::subscribe_readiness`, under `sys_poll`, after ~656 s
    //! of desktop): a readiness subscription leaked per `poll` pass, growing
    //! the socket's event bus until the kernel heap was gone.
    //!
    //! It is not what happens. `sys_poll` parks a fresh waker on every pass of
    //! the wait and drops the previous pass's first (`this.subs.clear()`), and
    //! the handle unsubscribes on drop, so a session of any length leaves the
    //! bus holding nothing. The 16 bytes that failed are the `Box` of that
    //! handle's unsubscribe closure — an `Arc` and a `u64` — which is to say
    //! this path is where the heap ran out, not what emptied it.
    //!
    //! These pin that, so the reading can be discarded by a test run rather
    //! than by reading the code again next time.

    use super::*;
    use alloc::task::Wake;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use core::task::Waker;

    struct Counter(AtomicUsize);

    impl Wake for Counter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn a_waker() -> Waker {
        Waker::from(Arc::new(Counter(AtomicUsize::new(0))))
    }

    fn pair() -> (Arc<UnixSocketState>, Arc<UnixSocketState>) {
        let a = UnixSocketState::new();
        let b = UnixSocketState::new();
        UnixSocketState::connect_pair(&a, &b);
        (a, b)
    }

    fn parked_on(sock: &UnixSocketState) -> usize {
        sock.inner.lock().eventbus.get_callback_len()
    }

    /// A poll session as long as the one in the crash: pass after pass of
    /// subscribe-then-drop on the same socket, with nothing to read, which is
    /// what a compositor's idle fd does for ten minutes.
    #[test]
    fn ten_thousand_poll_passes_leave_nothing_parked_on_the_bus() {
        let (a, _b) = pair();
        let waker = a_waker();
        for pass in 0..10_000 {
            let sub = FileLike::subscribe_readiness(&*a, PollEvents::IN, &waker);
            assert!(sub.is_some(), "a unix socket must answer with a handle");
            // One parked waker at a time, never two: the previous pass's is
            // gone before this one is made.
            assert_eq!(parked_on(&a), 1, "pass {}", pass);
            drop(sub);
            assert_eq!(parked_on(&a), 0, "pass {} left a waker behind", pass);
        }
    }

    /// The same session held open across passes, the way `sys_poll` holds it:
    /// the handles of a pass are dropped as a set at the top of the next one.
    #[test]
    fn a_whole_set_of_handles_unparks_when_the_pass_ends() {
        let (a, _b) = pair();
        let waker = a_waker();
        let mut subs = alloc::vec::Vec::new();
        for _ in 0..64 {
            subs.push(FileLike::subscribe_readiness(&*a, PollEvents::IN, &waker));
        }
        assert_eq!(parked_on(&a), 64);
        subs.clear();
        assert_eq!(parked_on(&a), 0);
    }

    /// Readiness that is already there is answered on the spot, with nothing
    /// stored: the pass that returns to userspace parks no waker at all.
    #[test]
    fn a_socket_with_data_parks_no_waker() {
        let (a, b) = pair();
        Socket::write(&*b, b"hola", None).unwrap();
        let waker = a_waker();
        let sub = FileLike::subscribe_readiness(&*a, PollEvents::IN, &waker);
        assert!(sub.is_some());
        assert_eq!(parked_on(&a), 0);
        drop(sub);
        assert_eq!(parked_on(&a), 0);
    }

    /// And dropping the socket while a handle is still alive must not keep
    /// the socket alive through the closure the handle carries: the handle
    /// holds an `Arc` to the inner state, so the test is that unsubscribing
    /// after the last user fd is gone is harmless, not that it is skipped.
    #[test]
    fn a_handle_outliving_its_socket_unsubscribes_without_a_fuss() {
        let (a, _b) = pair();
        let waker = a_waker();
        let sub = FileLike::subscribe_readiness(&*a, PollEvents::IN, &waker);
        let inner = a.inner.clone();
        drop(a);
        drop(sub);
        assert_eq!(inner.lock().eventbus.get_callback_len(), 0);
    }
}

#[cfg(test)]
mod edge_direction_tests {
    //! An edge-triggered `epoll` entry must not be re-armed by a publication
    //! in a direction it never asked about.
    //!
    //! `edge_step` takes an fd's publication counter whole, and
    //! `readiness_seq` hands it the whole **bus**: one counter shared by
    //! READABLE and WRITABLE. A producer that publishes only WRITABLE moves
    //! the counter an `EPOLLET | EPOLLIN` entry is watching, and the next
    //! scan reports the same readable level `epoll_wait` already handed out.
    //!
    //! A unix stream socket does exactly that on the one path that matters
    //! under load: a reader draining a **full** queue pulses WRITABLE on its
    //! peer's bus ([`pulse_writable`]) to wake a writer parked on room.
    //! Nothing about the peer's own receive queue changed.

    use super::*;
    use crate::fs::{Epoll, EpollEvent};
    /// `EPOLLET`, which `fs::epoll` keeps private.
    const EPOLLET: u32 = 1 << 31;
    use crate::fs::FileLike;
    use alloc::sync::Arc;
    use core::future::Future;
    use core::task::{Context, Poll, Waker};

    const IN: u32 = PollEvents::IN.bits() as u32;
    const ADD: i32 = 1;

    struct Nop;
    impl alloc::task::Wake for Nop {
        fn wake(self: Arc<Self>) {}
    }

    fn wait_now(ep: &Epoll) -> Vec<(u32, u64)> {
        let waker = Waker::from(Arc::new(Nop));
        let mut cx = Context::from_waker(&waker);
        let mut fut = alloc::boxed::Box::pin(ep.wait(16, 0));
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(r) => r.unwrap().iter().map(|e| (e.events, e.data)).collect(),
            Poll::Pending => panic!("a zero-timeout wait finishes at once"),
        }
    }

    #[test]
    fn a_writable_only_pulse_does_not_re_report_an_already_reported_readable_level() {
        let a = UnixSocketState::new();
        let b = UnixSocketState::new();
        UnixSocketState::connect_pair(&a, &b);

        // A has ten bytes waiting, and never reads them.
        Socket::write(&*b, b"0123456789", None).unwrap();
        // Fill B's queue: a drain from full is the one that pulses A's bus.
        let chunk = alloc::vec![0u8; 256 * 1024];
        while b.inner.lock().buffer.len() < UNIX_STREAM_BUF_MAX {
            match Socket::write(&*a, &chunk, None) {
                Ok(n) if n > 0 => {}
                _ => break,
            }
        }
        assert_eq!(
            b.inner.lock().buffer.len(),
            UNIX_STREAM_BUF_MAX,
            "the drain must be a drain from full, the only one that pulses"
        );

        let ep = Epoll::new(OpenFlags::empty());
        ep.ctl(
            ADD,
            crate::fs::FileDesc::from(3),
            EpollEvent {
                events: IN | EPOLLET,
                data: 7,
            },
            Some(a.clone()),
        )
        .unwrap();

        assert_eq!(wait_now(&ep), alloc::vec![(IN, 7)], "the first edge");
        assert!(
            wait_now(&ep).is_empty(),
            "a level nobody republished is quiet: that is what EPOLLET means"
        );

        // B drains one byte of its full queue. A's ten bytes are untouched.
        let seq_before = a.readiness_seq(PollEvents::IN);
        let mut buf = [0u8; 1];
        async_std::task::block_on(Socket::read(&*b, &mut buf))
            .0
            .unwrap();
        assert_eq!(
            a.inner.lock().buffer.len(),
            10,
            "A's receive queue did not change"
        );

        assert!(
            wait_now(&ep).is_empty(),
            "a WRITABLE-only pulse (A's seq {:?} -> {:?}) re-armed an \
             EPOLLIN|EPOLLET entry and re-reported a level epoll_wait had \
             already handed out",
            seq_before,
            a.readiness_seq(PollEvents::IN)
        );
    }
}

#[cfg(test)]
mod is_socket_tests {
    //! The other half of the fix in `LinuxProcess::add_socket`: poll, select
    //! and epoll ask the FILE whether it is a socket, so a socket that said
    //! no would be a wait that never pumps the network stack underneath it.
    //! That used to be read off the descriptor number, which only worked
    //! while every socket was numbered from 1000 up.
    //!
    //! No socket implements `is_socket`: the trait's default answers from
    //! `as_socket`, which every socket already implements and nothing else
    //! does. These check that the derivation really reaches them -- and that
    //! an ordinary file still says no, which is the half that would make the
    //! whole thing useless if it broke.

    use super::*;
    use crate::net::netlink::NetlinkSocketState;

    #[test]
    fn un_socket_unix_se_declara_socket() {
        let s = UnixSocketState::new();
        assert!(FileLike::is_socket(&*s));
    }

    #[test]
    fn un_socket_netlink_se_declara_socket() {
        let s = NetlinkSocketState::new(SocketType::SOCK_RAW);
        assert!(FileLike::is_socket(&s));
    }

    #[test]
    fn un_fichero_normal_no_es_un_socket() {
        use crate::process::dup_fd_tests::{an_open_log, Log};
        let f = an_open_log(Log::new(), crate::fs::OpenFlags::RDWR);
        assert!(!f.is_socket());
    }
}

/// `SOCK_SEQPACKET` / `SOCK_DGRAM` keep each write as one record. Servo's
/// ipc-channel depends on it: it reads with a buffer as big as its largest
/// fragment and expects exactly one fragment back.
#[cfg(test)]
mod record_tests {
    use super::*;

    fn pair(ty: SocketType) -> (Arc<UnixSocketState>, Arc<UnixSocketState>) {
        let a = UnixSocketState::new();
        let b = UnixSocketState::new();
        UnixSocketState::connect_pair(&a, &b);
        a.set_socket_type(ty);
        b.set_socket_type(ty);
        (a, b)
    }

    async fn read(at: &Arc<UnixSocketState>, n: usize) -> Vec<u8> {
        let mut buf = vec![0u8; n];
        let got = Socket::read(&**at, &mut buf).await.0.expect("read");
        buf.truncate(got);
        buf
    }

    #[async_std::test]
    async fn two_seqpacket_messages_come_out_one_per_read() {
        let (a, b) = pair(SocketType::SOCK_SEQPACKET);
        Socket::write(&*a, b"primero", None).unwrap();
        Socket::write(&*a, b"segundo!", None).unwrap();
        assert_eq!(read(&b, 4096).await, b"primero");
        assert_eq!(read(&b, 4096).await, b"segundo!");
    }

    #[async_std::test]
    async fn a_datagram_pair_keeps_boundaries_too() {
        let (a, b) = pair(SocketType::SOCK_DGRAM);
        Socket::write(&*a, b"uno", None).unwrap();
        Socket::write(&*a, b"dos", None).unwrap();
        assert_eq!(read(&b, 64).await, b"uno");
        assert_eq!(read(&b, 64).await, b"dos");
    }

    #[async_std::test]
    async fn a_short_read_leaves_the_rest_of_the_record_and_stops_there() {
        let (a, b) = pair(SocketType::SOCK_SEQPACKET);
        Socket::write(&*a, b"abcdef", None).unwrap();
        Socket::write(&*a, b"XYZ", None).unwrap();
        assert_eq!(read(&b, 4).await, b"abcd");
        assert_eq!(read(&b, 64).await, b"ef");
        assert_eq!(read(&b, 64).await, b"XYZ");
    }

    #[async_std::test]
    async fn a_stream_still_reads_across_writes() {
        let (a, b) = pair(SocketType::SOCK_STREAM);
        Socket::write(&*a, b"ab", None).unwrap();
        Socket::write(&*a, b"cd", None).unwrap();
        assert_eq!(read(&b, 64).await, b"abcd");
    }

    #[test]
    fn a_message_never_goes_in_half() {
        let (a, b) = pair(SocketType::SOCK_SEQPACKET);
        let filler = vec![0u8; UNIX_STREAM_BUF_MAX - 10];
        Socket::write(&*a, &filler, None).unwrap();
        // Ten bytes of room, twenty asked: nothing goes in.
        assert_eq!(Socket::write(&*a, &[1u8; 20], None), Err(LxError::EAGAIN));
        assert_eq!(b.inner.lock().buffer.len(), filler.len());
        // Bigger than the queue could ever hold.
        let (c, _d) = pair(SocketType::SOCK_SEQPACKET);
        assert_eq!(
            Socket::write(&*c, &vec![0u8; UNIX_STREAM_BUF_MAX + 1], None),
            Err(LxError::EMSGSIZE)
        );
    }

    /// Too big ever is `EMSGSIZE` on a full queue too. It used to be
    /// `EAGAIN` there, with a need for more room than the queue has, so a
    /// blocking `sendmsg` waited for a drain that could never make it.
    #[test]
    fn a_message_too_big_ever_is_emsgsize_on_a_full_queue_too() {
        for ty in [SocketType::SOCK_SEQPACKET, SocketType::SOCK_DGRAM] {
            let (a, b) = pair(ty);
            Socket::write(&*a, &vec![0u8; UNIX_STREAM_BUF_MAX], None).unwrap();
            assert_eq!(
                Socket::write(&*a, &vec![0u8; UNIX_STREAM_BUF_MAX + 1], None),
                Err(LxError::EMSGSIZE),
                "{:?}",
                ty
            );
            assert_eq!(b.inner.lock().msg_room_need, 0, "no need recorded");
        }
    }
}

#[cfg(test)]
mod signal_wake_tests {
    //! The blocking read and `accept` of a unix socket, woken for a signal
    //! by the thread instead of by a 20 ms tick.

    use super::*;
    use crate::sync::test_interrupt;
    use alloc::task::Wake;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use core::task::Waker;

    struct Counter(AtomicUsize);

    impl Wake for Counter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn counting_waker() -> (Arc<Counter>, Waker) {
        let counter = Arc::new(Counter(AtomicUsize::new(0)));
        (counter.clone(), Waker::from(counter))
    }

    /// Puts the thread of the test back as every other test expects it.
    struct Restore;

    impl Drop for Restore {
        fn drop(&mut self) {
            test_interrupt::clear();
        }
    }

    fn read_wait(sock: &UnixSocketState) -> UnixEventWait {
        UnixEventWait {
            inner: sock.inner.clone(),
            mask: Event::READABLE | Event::CLOSED,
            sub_id: None,
            timer: None,
            signal: crate::sync::SignalWake::new(),
            parked: false,
            until: None,
        }
    }

    /// A reader whose thread takes its waker arms only the insurance tick
    /// (`LOST_WAKE_TICK_MS`, not the 20 ms one); the signal wakes
    /// it, and it ends with the interruption and leaves nothing behind on
    /// the thread or on the socket.
    #[test]
    fn a_parked_reader_keeps_the_insurance_tick_and_ends_for_a_signal() {
        let _restore = Restore;
        test_interrupt::clear();
        test_interrupt::takes_wakers(true);
        let sock = UnixSocketState::new();
        let (count, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);

        let mut wait = read_wait(&sock);
        assert!(matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending));
        let tick = wait.timer.as_ref().expect("no insurance tick").deadline();
        assert!(
            tick > kernel_hal::timer::deadline_after(Duration::from_millis(20)),
            "the parked reader's tick is the insurance, not the 20 ms signal look"
        );
        assert!(test_interrupt::parked_wait().is_some());
        // Polled again with nothing new: the same tick, not a second one.
        assert!(matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending));
        assert!(wait.timer.is_some());

        test_interrupt::interrupt_after(0, LxError::EINTR);
        assert_eq!(count.0.load(Ordering::SeqCst), 0);
        test_interrupt::wake_parked();
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
        assert!(matches!(
            Pin::new(&mut wait).poll(&mut cx),
            Poll::Ready(Err(LxError::EINTR))
        ));
        assert!(wait.sub_id.is_none());
        drop(wait);
        assert_eq!(test_interrupt::parked_wait(), None);
    }

    /// A wait that ends with what it waited for, or is abandoned, gives the
    /// place on the thread back.
    #[test]
    fn a_reader_that_ends_or_is_dropped_leaves_the_thread_free() {
        let _restore = Restore;
        test_interrupt::clear();
        test_interrupt::takes_wakers(true);
        let sock = UnixSocketState::new();
        let (_count, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);

        let mut wait = read_wait(&sock);
        assert!(matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending));
        assert!(test_interrupt::parked_wait().is_some());
        sock.inner.lock().eventbus.set(Event::READABLE);
        assert!(matches!(
            Pin::new(&mut wait).poll(&mut cx),
            Poll::Ready(Ok(()))
        ));
        drop(wait);
        assert_eq!(test_interrupt::parked_wait(), None);
        sock.inner.lock().eventbus.clear(Event::READABLE);

        let mut wait = read_wait(&sock);
        assert!(matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending));
        assert!(test_interrupt::parked_wait().is_some());
        drop(wait);
        assert_eq!(test_interrupt::parked_wait(), None);
    }

    /// A zero-length send queues no byte, so it must not say READABLE: a
    /// blocked reader woke on it, found nothing, parked on a bus still
    /// saying READABLE and went round for ever, deaf to signals.
    #[test]
    fn a_zero_length_send_leaves_a_blocked_reader_parked() {
        let _restore = Restore;
        test_interrupt::clear();
        for ty in [
            SocketType::SOCK_STREAM,
            SocketType::SOCK_SEQPACKET,
            SocketType::SOCK_DGRAM,
        ] {
            let (a, b) = (UnixSocketState::new(), UnixSocketState::new());
            a.set_socket_type(ty);
            b.set_socket_type(ty);
            UnixSocketState::connect_pair(&a, &b);
            assert_eq!(Socket::write(&*a, b"", None), Ok(0));
            let (_count, waker) = counting_waker();
            let mut cx = Context::from_waker(&waker);
            let mut wait = read_wait(&b);
            assert!(
                matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending),
                "{:?}: an empty send woke the reader",
                ty
            );
            let mut poll_in = UnixPollWait {
                sock: &b,
                events: PollEvents::IN,
                sub_id: None,
                until: None,
                timer: None,
                need: 0,
            };
            assert!(Pin::new(&mut poll_in).poll(&mut cx).is_pending());
        }
    }

    /// The `READABLE | CLOSED` an old datagram peer's `Drop` left behind
    /// goes with that peer when the socket disconnects or connects
    /// elsewhere; it used to stay, and every read after spun on it.
    #[test]
    fn forgetting_a_datagram_peer_forgets_its_eof() {
        let _restore = Restore;
        test_interrupt::clear();
        let bound = |path: &str| {
            let s = UnixSocketState::new();
            s.set_socket_type(SocketType::SOCK_DGRAM);
            Socket::bind(&*s, Endpoint::Unix(path.into())).unwrap();
            UnixSocketState::register(path.into(), s.clone()).unwrap();
            s
        };
        let (_count, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);
        for reconnect in [false, true] {
            let name = |x: &str| alloc::format!("/run/stale-{}{}", x, reconnect as u8);
            let (a, b, c) = (bound(&name("a")), bound(&name("b")), bound(&name("c")));
            a.connect_dgram(&b.bound_path()).unwrap();
            b.connect_dgram(&a.bound_path()).unwrap();
            drop(a);
            assert!(b.inner.lock().eventbus.events().contains(Event::CLOSED));
            if reconnect {
                b.connect_dgram(&c.bound_path()).unwrap();
            } else {
                Socket::disconnect(&*b).unwrap();
            }
            let mut wait = read_wait(&b);
            assert!(
                matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending),
                "reconnect={}: the gone peer's EOF stayed on the bus",
                reconnect
            );
            drop(c);
        }
    }

    /// A context that takes no waker (a kernel task, a second wait of the
    /// thread) keeps the tick: it is all that looks for its signal.
    #[test]
    fn a_reader_the_thread_does_not_take_keeps_its_tick() {
        let _restore = Restore;
        test_interrupt::clear();
        let sock = UnixSocketState::new();
        let (_count, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);

        let mut wait = read_wait(&sock);
        assert!(matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending));
        assert!(wait.timer.is_some());

        test_interrupt::takes_wakers(true);
        let mut first = read_wait(&sock);
        assert!(matches!(Pin::new(&mut first).poll(&mut cx), Poll::Pending));
        let mut second = read_wait(&sock);
        assert!(matches!(Pin::new(&mut second).poll(&mut cx), Poll::Pending));
        assert!(first.parked && !second.parked);
        assert!(first.timer.is_some(), "the insurance tick");
        assert!(second.timer.is_some());
    }
}

/// `SOCK_DGRAM` by address, as `unix_dgram_sendmsg` / `unix_dgram_connect`
/// do it: a bound datagram socket receives from anyone who sends to its
/// path, `connect` only names a default destination, and the receiver is
/// never told. syslog's `/dev/log` and `sd_notify`'s `NOTIFY_SOCKET` are
/// both this, and both used to fail: `connect` asked for a listener.
#[cfg(test)]
mod dgram_address_tests {
    use super::*;

    fn bound(path: &str, ty: SocketType) -> Arc<UnixSocketState> {
        let s = UnixSocketState::new();
        s.set_socket_type(ty);
        Socket::bind(&*s, Endpoint::Unix(path.into())).unwrap();
        UnixSocketState::register(path.into(), s.clone()).unwrap();
        s
    }

    fn dgram() -> Arc<UnixSocketState> {
        let s = UnixSocketState::new();
        s.set_socket_type(SocketType::SOCK_DGRAM);
        s
    }

    fn to(path: &str) -> Option<Endpoint> {
        Some(Endpoint::Unix(path.into()))
    }

    async fn read(at: &Arc<UnixSocketState>) -> Vec<u8> {
        let mut buf = vec![0u8; 64];
        let got = Socket::read(&**at, &mut buf).await.0.expect("read");
        buf.truncate(got);
        buf
    }

    #[async_std::test]
    async fn two_senders_reach_one_bound_socket_by_address() {
        let rx = bound("/run/dgram-test-a", SocketType::SOCK_DGRAM);
        let (a, b) = (dgram(), dgram());
        assert_eq!(Socket::write(&*a, b"uno", to("/run/dgram-test-a")), Ok(3));
        assert_eq!(Socket::write(&*b, b"dos", to("/run/dgram-test-a")), Ok(3));
        assert_eq!(read(&rx).await, b"uno");
        assert_eq!(read(&rx).await, b"dos");
    }

    #[async_std::test]
    async fn connect_names_the_destination_and_the_receiver_is_not_told() {
        let rx = bound("/run/dgram-test-b", SocketType::SOCK_DGRAM);
        let tx = dgram();
        tx.connect_dgram(&"/run/dgram-test-b".into()).unwrap();
        // Connecting again is allowed: there is no EISCONN for datagrams.
        tx.connect_dgram(&"/run/dgram-test-b".into()).unwrap();
        assert_eq!(Socket::write(&*tx, b"hola", None), Ok(4));
        assert!(rx.inner.lock().peer.is_none());
        assert_eq!(read(&rx).await, b"hola");
        // The sender going away is no EOF for a receiver that never had a
        // peer: its poll stays quiet.
        drop(tx);
        assert!(!Socket::poll(&*rx, PollEvents::IN).0);
    }

    #[test]
    fn who_is_not_there_answers_as_linux() {
        let tx = dgram();
        assert_eq!(
            Socket::write(&*tx, b"x", to("/run/dgram-test-nobody")),
            Err(LxError::ENOENT)
        );
        assert_eq!(
            Socket::write(&*tx, b"x", to("\0dgram-test-nobody")),
            Err(LxError::ECONNREFUSED)
        );
        let _stream = bound("/run/dgram-test-c", SocketType::SOCK_STREAM);
        assert_eq!(
            Socket::write(&*tx, b"x", to("/run/dgram-test-c")),
            Err(LxError::EPROTOTYPE)
        );
        assert_eq!(
            tx.connect_dgram(&"/run/dgram-test-c".into()),
            Err(LxError::EPROTOTYPE)
        );
        // No address and no destination.
        assert_eq!(Socket::write(&*tx, b"x", None), Err(LxError::ENOTCONN));
    }

    #[test]
    fn a_socket_connected_elsewhere_refuses_others() {
        let rx = bound("/run/dgram-test-d", SocketType::SOCK_DGRAM);
        let other = bound("/run/dgram-test-e", SocketType::SOCK_DGRAM);
        rx.connect_dgram(&"/run/dgram-test-e".into()).unwrap();
        let tx = dgram();
        assert_eq!(
            Socket::write(&*tx, b"x", to("/run/dgram-test-d")),
            Err(LxError::EPERM)
        );
        // Its own peer may still send to it.
        other.connect_dgram(&"/run/dgram-test-d".into()).unwrap();
        assert_eq!(Socket::write(&*other, b"x", None), Ok(1));
    }

    #[async_std::test]
    async fn an_unconnected_datagram_socket_waits_to_read_instead_of_einval() {
        let rx = bound("/run/dgram-test-f", SocketType::SOCK_DGRAM);
        rx.inner.lock().flags |= OpenFlags::NON_BLOCK;
        let mut buf = [0u8; 8];
        assert_eq!(Socket::read(&*rx, &mut buf).await.0, Err(LxError::EAGAIN));
        // And it is writable: it sends by address.
        assert!(Socket::poll(&*rx, PollEvents::OUT).1);
    }

    #[test]
    fn a_stream_refuses_an_address() {
        let s = UnixSocketState::new();
        assert_eq!(
            Socket::write(&*s, b"x", to("/run/dgram-test-g")),
            Err(LxError::EOPNOTSUPP)
        );
        let (a, b) = (UnixSocketState::new(), UnixSocketState::new());
        UnixSocketState::connect_pair(&a, &b);
        assert_eq!(
            Socket::write(&*a, b"x", to("/run/dgram-test-g")),
            Err(LxError::EISCONN)
        );
    }

    #[async_std::test]
    async fn recvfrom_names_who_sent_each_datagram() {
        let rx = bound("/run/dgram-test-i", SocketType::SOCK_DGRAM);
        let a = bound("/run/dgram-test-j", SocketType::SOCK_DGRAM);
        let unnamed = dgram();
        Socket::write(&*a, b"1", to("/run/dgram-test-i")).unwrap();
        Socket::write(&*a, b"2", to("/run/dgram-test-i")).unwrap();
        Socket::write(&*unnamed, b"3", to("/run/dgram-test-i")).unwrap();
        Socket::write(&*a, b"4", to("/run/dgram-test-i")).unwrap();
        let mut buf = [0u8; 8];
        for (want, from) in [
            (b"1", "/run/dgram-test-j"),
            (b"2", "/run/dgram-test-j"),
            (b"3", ""),
            (b"4", "/run/dgram-test-j"),
        ] {
            let (got, who) = Socket::read(&*rx, &mut buf).await;
            assert_eq!(&buf[..got.unwrap()], want);
            assert!(
                matches!(who, Endpoint::Unix(ref p) if p == from),
                "{}",
                from
            );
        }
    }

    #[async_std::test]
    async fn a_stream_end_names_its_peer() {
        let (a, b) = (UnixSocketState::new(), UnixSocketState::new());
        b.set_path("/run/dgram-test-server".into());
        UnixSocketState::connect_pair(&a, &b);
        Socket::write(&*b, b"hi", None).unwrap();
        let mut buf = [0u8; 8];
        let (_, who) = Socket::read(&*a, &mut buf).await;
        assert!(matches!(who, Endpoint::Unix(ref p) if p == "/run/dgram-test-server"));
    }

    #[async_std::test]
    async fn a_full_target_holds_pollout_until_it_drains() {
        let rx = bound("/run/dgram-test-h", SocketType::SOCK_DGRAM);
        let tx = dgram();
        let big = vec![7u8; UNIX_STREAM_BUF_MAX - 8];
        assert_eq!(
            Socket::write(&*tx, &big, to("/run/dgram-test-h")),
            Ok(big.len())
        );
        assert_eq!(
            Socket::write(&*tx, &[1u8; 16], to("/run/dgram-test-h")),
            Err(LxError::EAGAIN)
        );
        assert!(!Socket::poll(&*tx, PollEvents::OUT).1);
        let mut buf = vec![0u8; big.len()];
        assert_eq!(Socket::read(&*rx, &mut buf).await.0, Ok(big.len()));
        assert!(Socket::poll(&*tx, PollEvents::OUT).1);
        assert_eq!(
            Socket::write(&*tx, &[1u8; 16], to("/run/dgram-test-h")),
            Ok(16)
        );
    }
}

/// Datagram senders past `ROOM_WAITERS_MAX` on one full target: nobody
/// lists them, so no drain can wake them. They used to wait for one
/// anyway (`waiting_room`, a park on a `WRITABLE` only that drain pulses)
/// and never send again.
#[cfg(test)]
mod room_waiter_cap_tests {
    use super::*;
    use alloc::task::Wake;
    use core::task::Waker;

    struct Nop;

    impl Wake for Nop {
        fn wake(self: Arc<Self>) {}
    }

    #[async_std::test]
    async fn a_sender_the_full_target_could_not_list_still_sends_again() {
        let path = "/run/dgram-test-cap";
        let rx = UnixSocketState::new();
        rx.set_socket_type(SocketType::SOCK_DGRAM);
        Socket::bind(&*rx, Endpoint::Unix(path.into())).unwrap();
        UnixSocketState::register(path.into(), rx.clone()).unwrap();
        let to = || Some(Endpoint::Unix(path.into()));
        let dgram = || {
            let s = UnixSocketState::new();
            s.set_socket_type(SocketType::SOCK_DGRAM);
            s
        };
        let big = vec![7u8; UNIX_STREAM_BUF_MAX - 8];
        assert_eq!(Socket::write(&*dgram(), &big, to()), Ok(big.len()));
        let senders: Vec<_> = (0..ROOM_WAITERS_MAX + 1).map(|_| dgram()).collect();
        for tx in &senders {
            assert_eq!(Socket::write(&**tx, &[1u8; 16], to()), Err(LxError::EAGAIN));
        }
        let last = senders.last().unwrap();
        // The one left off the list parks with a tick of its own.
        let waker = Waker::from(Arc::new(Nop));
        let mut cx = Context::from_waker(&waker);
        let mut wait = UnixPollWait {
            sock: last,
            events: PollEvents::OUT,
            sub_id: None,
            until: None,
            timer: None,
            need: 0,
        };
        assert!(Pin::new(&mut wait).poll(&mut cx).is_pending());
        assert!(wait.timer.is_some(), "nothing else would ever wake it");
        drop(wait);

        let mut buf = vec![0u8; big.len()];
        assert_eq!(Socket::read(&*rx, &mut buf).await.0, Ok(big.len()));
        async_std::task::sleep(ROOM_RETRY * 3).await;
        for (i, tx) in senders.iter().enumerate() {
            assert!(
                Socket::poll(&**tx, PollEvents::OUT).1,
                "sender {} is still waiting for a wake nobody owes it",
                i
            );
            assert_eq!(Socket::write(&**tx, &[1u8; 16], to()), Ok(16));
        }
    }
}

#[cfg(test)]
mod sockopt_tests;

#[cfg(test)]
mod scm_dgram_tests;
