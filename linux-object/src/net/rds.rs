//! `AF_RDS`: Reliable Datagram Sockets, between the sockets of this machine.
//!
//! An RDS socket (`socket(AF_RDS, SOCK_SEQPACKET, 0)`) is bound to an IP
//! address of the machine and a port, and sends whole messages to the
//! address and port of another RDS socket, reliably and in order. Linux
//! carries them over a transport (TCP to port 16385 between machines, or
//! InfiniBand); between two sockets of the same machine it hands them over
//! in the kernel (`rds_loop_transport`).
//!
//! Eclipse does the second only: a message to an address of this machine
//! goes straight into the receiving socket's queue, which is all LTP's
//! `recvmsg03` and `io_uring04` ask of RDS. A message to another machine is
//! `ENETUNREACH`: there is no RDS-over-TCP to a peer here. The TCP transport
//! (`SO_RDS_TRANSPORT` = `RDS_TRANS_TCP`) is the one a socket says it has,
//! as on Linux for an address served by TCP; InfiniBand is `ENOPROTOOPT`.
//!
//! What follows Linux (`net/rds/{af_rds,bind,send,recv,cong}.c`):
//!
//! - bind: no wildcard, broadcast or multicast address (`EINVAL`), only an
//!   address of the machine (`EADDRNOTAVAIL`, or `ENOPROTOOPT` once a
//!   transport was chosen), no rebinding, port 0 picks a free one;
//! - send: flags other than `MSG_DONTWAIT` and `MSG_ZEROCOPY` are
//!   `EOPNOTSUPP`, an unbound socket or no destination `ENOTCONN`, a message
//!   past 1 MiB or past half the socket's `SO_SNDBUF` `EMSGSIZE`, memory that
//!   is not there `EFAULT`; a destination with no socket bound takes the
//!   message and drops it, as `rds_recv_incoming` does;
//! - congestion: a receiver holding more than half its `SO_RCVBUF` is
//!   congested, and a send to it waits, or is `ENOBUFS` when it may not
//!   (`rds_cong_wait`). That is the bound on what one socket's queue holds:
//!   half its receive buffer and one message more. Every queued message is
//!   charged to its sender's kernel memory quota, as Linux charges a queued
//!   message to the socket that sent it, so no process can make the kernel
//!   keep more than its quota on its behalf.
//!
//! **Zerocopy.** `SO_ZEROCOPY` and `MSG_ZEROCOPY` are accepted, and with
//! them an `RDS_CMSG_ZCOPY_COOKIE`, but the message is copied: no user page
//! is pinned for it, ever. The send that faults half way has pinned nothing
//! to give back, so the reference-count bug of CVE-2026-43494 (LTP
//! `io_uring04`, "PinTheft": a failed zerocopy send unpinned pages it had
//! pinned, and then again) has nothing to work on here. No completion
//! notification follows: the copy is done when `sendmsg` returns.

use super::unix::SockBufs;
use crate::error::{LxError, LxResult};
use crate::fs::{FileLike, OpenFlags, PollEvents, PollStatus};
use crate::net::{Endpoint, Socket, SocketType, SysResult};
use crate::sync::{Event, EventBus};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use async_trait::async_trait;
use core::convert::TryInto;
use core::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use lock::Mutex;
use zcore_drivers::wire::{IpAddress, IpEndpoint};

// Needed by `impl_kobject!`
#[allow(unused_imports)]
use zircon_object::object::*;

/// `AF_RDS`.
pub const AF_RDS: usize = 21;
/// `SOL_RDS`, the level of its options and control messages.
pub const SOL_RDS: usize = 276;

/// `SO_RDS_TRANSPORT`.
const SO_RDS_TRANSPORT: usize = 8;
/// `RDS_RECVERR`, `RDS_CONG_MONITOR`: kept and read back.
const RDS_RECVERR: usize = 5;
const RDS_CONG_MONITOR: usize = 6;
/// `RDS_CANCEL_SENT_TO`: nothing is ever left unsent here to cancel.
const RDS_CANCEL_SENT_TO: usize = 1;
/// `RDS_GET_MR`, `RDS_FREE_MR`, `RDS_GET_MR_FOR_DEST`: memory regions for
/// RDMA, which the TCP transport has not (`get_mr` is NULL there).
const RDS_GET_MR: usize = 2;
const RDS_FREE_MR: usize = 3;
const RDS_GET_MR_FOR_DEST: usize = 7;
/// `RDS_TRANS_IB`, `RDS_TRANS_GAP` (was iWARP), `RDS_TRANS_TCP`.
const RDS_TRANS_TCP: i32 = 2;
const RDS_TRANS_COUNT: i32 = 3;
/// `RDS_TRANS_NONE`, what `getsockopt(SO_RDS_TRANSPORT)` reads with none.
const RDS_TRANS_NONE: i32 = !0;
/// `SO_ZEROCOPY` (`SOL_SOCKET`).
const SO_ZEROCOPY: usize = 60;
/// `RDS_CMSG_ZCOPY_COOKIE`.
const RDS_CMSG_ZCOPY_COOKIE: i32 = 12;
/// The RDMA and atomic control messages (`RDS_CMSG_RDMA_ARGS` ..
/// `RDS_CMSG_MASKED_ATOMIC_CSWP`): operations of a transport with RDMA.
const RDS_CMSG_RDMA_FIRST: i32 = 1;
const RDS_CMSG_RDMA_LAST: i32 = 9;

/// `MSG_DONTWAIT`, `MSG_CMSG_COMPAT`, `MSG_ZEROCOPY`: the flags
/// `rds_sendmsg` takes.
const MSG_DONTWAIT: usize = 0x40;
const MSG_CMSG_COMPAT: usize = 0x8000_0000;
const MSG_ZEROCOPY: usize = 0x400_0000;
/// `MSG_TRUNC`, in what `recvmsg` returns.
const MSG_TRUNC: i32 = 0x20;

/// `RDS_MAX_MSG_SIZE`.
pub const MAX_MSG: usize = 1 << 20;
/// What a queued message costs besides its bytes (its entry and header).
const MSG_OVERHEAD: usize = 64;
/// `RDS_FLAG_PROBE_PORT`: never a port a socket is bound to.
const PROBE_PORT: u16 = 1;

/// One message in a receive queue.
struct Msg {
    from: IpEndpoint,
    data: Vec<u8>,
    /// Charged to the sender until it is read or dropped.
    _charge: crate::kmem::Charge,
}

/// The receiving half of a socket, which senders reach through the table.
struct Inner {
    queue: Mutex<VecDeque<Msg>>,
    /// Bytes in `queue` (`rs_rcv_bytes`).
    bytes: AtomicUsize,
    /// Half the socket's `SO_RCVBUF` (`rds_sk_rcvbuf`): past it, congested.
    limit: AtomicUsize,
    /// The socket's own readiness: `READABLE` with a message queued,
    /// `WRITABLE` always (a send never waits on its own queue).
    bus: Arc<Mutex<EventBus>>,
    /// `READABLE` while the queue is not congested: what a sender waits on.
    room: Arc<Mutex<EventBus>>,
}

impl Inner {
    fn congested(&self) -> bool {
        self.bytes.load(Ordering::Acquire) > self.limit.load(Ordering::Acquire)
    }

    /// The bits of both buses, after the queue changed. Called with the
    /// queue's lock held, so a push and a pop cannot set them out of order.
    fn update(&self, queue: &VecDeque<Msg>) {
        let mut bus = self.bus.lock();
        if queue.is_empty() {
            bus.clear(Event::READABLE);
        } else {
            bus.set(Event::READABLE);
        }
        drop(bus);
        let mut room = self.room.lock();
        if self.congested() {
            room.clear(Event::READABLE);
        } else {
            room.set(Event::READABLE);
        }
    }
}

/// Where a bound socket is found: its network namespace, address, port.
type Key = (u64, IpAddress, u16);

lazy_static::lazy_static! {
    /// The bound sockets (`bind_hash_table`).
    static ref BOUND: Mutex<BTreeMap<Key, Weak<Inner>>> = Mutex::new(BTreeMap::new());
}

/// What `setsockopt` and `bind`/`connect` set.
struct State {
    bound: Option<IpEndpoint>,
    conn: Option<IpEndpoint>,
    transport: Option<i32>,
    bufs: SockBufs,
    zerocopy: bool,
    recverr: bool,
    cong_monitor: bool,
    rcv_timeo: [u8; 16],
    /// The congested receiver the last send found, for the wait.
    waiting_on: Option<Weak<Inner>>,
}

/// An `AF_RDS` socket.
pub struct RdsSocket {
    base: KObjectBase,
    inner: Arc<Inner>,
    st: Mutex<State>,
    flags: Mutex<OpenFlags>,
    /// The network namespace it was made in (`sock_net`).
    ns: u64,
    last_msg_flags: AtomicI32,
}

/// `rds_create`: only `SOCK_SEQPACKET`, only protocol 0.
pub fn create(sock_type: SocketType, protocol: usize) -> LxResult<Arc<RdsSocket>> {
    if sock_type != SocketType::SOCK_SEQPACKET || protocol != 0 {
        return Err(LxError::ESOCKTNOSUPPORT);
    }
    Ok(Arc::new(RdsSocket::new(super::netns::current().inum())))
}

/// An address of the machine: loopback, or one of an interface's. A
/// socket of another network namespace has only its loopback.
fn is_local(ns: u64, addr: IpAddress) -> bool {
    if addr.is_loopback() {
        return true;
    }
    if ns != super::netns::INIT_INUM {
        return false;
    }
    super::get_net_device().iter().any(|iface| {
        iface
            .get_ip_address()
            .iter()
            .any(|cidr| cidr.address() == addr)
    })
}

/// The address checks of `rds_bind`, `rds_connect` and `rds_sendmsg`: a
/// wildcard, broadcast or multicast address names no socket.
fn check_unicast(ep: &Endpoint) -> LxResult<IpEndpoint> {
    match ep {
        Endpoint::Ip(ip)
            if !ip.addr.is_unspecified() && !ip.addr.is_broadcast() && !ip.addr.is_multicast() =>
        {
            Ok(*ip)
        }
        _ => Err(LxError::EINVAL),
    }
}

impl RdsSocket {
    fn new(ns: u64) -> Self {
        let bufs = SockBufs::default();
        let inner = Arc::new(Inner {
            queue: Mutex::new(VecDeque::new()),
            bytes: AtomicUsize::new(0),
            limit: AtomicUsize::new(bufs.rcvbuf / 2),
            bus: Arc::new(Mutex::new(EventBus::default())),
            room: Arc::new(Mutex::new(EventBus::default())),
        });
        inner.bus.lock().set(Event::WRITABLE);
        inner.room.lock().set(Event::READABLE);
        RdsSocket {
            base: KObjectBase::new(),
            inner,
            st: Mutex::new(State {
                bound: None,
                conn: None,
                transport: None,
                bufs,
                zerocopy: false,
                recverr: false,
                cong_monitor: false,
                rcv_timeo: [0; 16],
                waiting_on: None,
            }),
            flags: Mutex::new(OpenFlags::RDWR),
            ns,
            last_msg_flags: AtomicI32::new(0),
        }
    }

    /// `rds_add_bound`: the port asked for, or with 0 the first free one
    /// from a random start. `None` when the port (or every port) is taken.
    fn add_bound(&self, addr: IpAddress, port: u16) -> Option<u16> {
        let mut table = BOUND.lock();
        table.retain(|_, w| w.strong_count() > 0);
        let free = |p: u16| p != 0 && p != PROBE_PORT && !table.contains_key(&(self.ns, addr, p));
        let port = if port != 0 {
            free(port).then_some(port)?
        } else {
            let mut r = [0u8; 2];
            kernel_hal::rand::fill_random(&mut r);
            let start = u16::from_ne_bytes(r).max(2);
            (0..=u16::MAX)
                .map(|i| start.wrapping_add(i))
                .find(|&p| free(p))?
        };
        table.insert((self.ns, addr, port), Arc::downgrade(&self.inner));
        Some(port)
    }

    /// The socket a message to `to` goes to, or `None` when no socket is
    /// bound there.
    fn find(&self, to: &IpEndpoint) -> Option<Arc<Inner>> {
        BOUND
            .lock()
            .get(&(self.ns, to.addr, to.port))
            .and_then(Weak::upgrade)
    }

    /// Put one message of `from` into `to`'s queue, or `EAGAIN` when `to`
    /// is congested (`rds_cong_wait`, `ENOBUFS` to a caller that may not
    /// wait).
    fn deliver(to: &Inner, from: IpEndpoint, data: &[u8]) -> LxResult<()> {
        let charge = crate::kmem::Charge::try_new(data.len() + MSG_OVERHEAD)?;
        let mut copy = Vec::new();
        copy.try_reserve_exact(data.len())
            .map_err(|_| LxError::ENOMEM)?;
        copy.extend_from_slice(data);
        let mut queue = to.queue.lock();
        if to.congested() {
            return Err(LxError::EAGAIN);
        }
        queue.try_reserve(1).map_err(|_| LxError::ENOMEM)?;
        to.bytes.fetch_add(copy.len(), Ordering::AcqRel);
        queue.push_back(Msg {
            from,
            data: copy,
            _charge: charge,
        });
        to.update(&queue);
        Ok(())
    }

    /// Take (or with `consume` false, copy) the first message.
    fn take(&self, data: &mut [u8], consume: bool) -> Option<(usize, usize, IpEndpoint)> {
        let mut queue = self.inner.queue.lock();
        let msg = queue.front()?;
        let n = msg.data.len().min(data.len());
        data[..n].copy_from_slice(&msg.data[..n]);
        let (whole, from) = (msg.data.len(), msg.from);
        if consume {
            queue.pop_front();
            self.inner.bytes.fetch_sub(whole, Ordering::AcqRel);
            self.inner.update(&queue);
        }
        Some((n, whole, from))
    }

    async fn receive(&self, data: &mut [u8], consume: bool) -> (SysResult, Endpoint) {
        let none = Endpoint::Ip(IpEndpoint::new(IpAddress::Unspecified, 0));
        let deadline = super::sockopt_deadline(&self.st.lock().rcv_timeo);
        loop {
            if let Some((n, whole, from)) = self.take(data, consume) {
                // A message whose tail did not fit is gone, and the reader is
                // told (`MSG_TRUNC`).
                let trunc = if whole > n { MSG_TRUNC } else { 0 };
                self.last_msg_flags.store(trunc, Ordering::Relaxed);
                return (Ok(n), Endpoint::Ip(from));
            }
            if self.flags.lock().contains(OpenFlags::NON_BLOCK) {
                return (Err(LxError::EAGAIN), none);
            }
            if let Err(e) =
                crate::sync::wait_for_event_until(self.inner.bus.clone(), Event::READABLE, deadline)
                    .await
            {
                return (Err(e), none);
            }
        }
    }

    fn readable(&self) -> bool {
        !self.inner.queue.lock().is_empty()
    }
}

impl Drop for RdsSocket {
    /// `rds_remove_bound`, and the queue goes with the socket
    /// (`rds_clear_recv_queue`), its charges given back.
    fn drop(&mut self) {
        if let Some(b) = self.st.lock().bound {
            let mut table = BOUND.lock();
            let key = (self.ns, b.addr, b.port);
            if table
                .get(&key)
                .is_some_and(|w| core::ptr::eq(w.as_ptr(), Arc::as_ptr(&self.inner)))
            {
                table.remove(&key);
            }
        }
    }
}

#[async_trait]
impl Socket for RdsSocket {
    async fn read(&self, data: &mut [u8]) -> (SysResult, Endpoint) {
        self.receive(data, true).await
    }

    async fn peek(&self, data: &mut [u8]) -> (SysResult, Endpoint) {
        self.receive(data, false).await
    }

    /// `rds_sendmsg`, once the bytes are in: the destination is checked,
    /// the message goes to the socket bound there, or nowhere.
    fn write(&self, data: &[u8], to: Option<Endpoint>) -> SysResult {
        let (from, dest, sndbuf) = {
            let st = self.st.lock();
            let dest = match &to {
                Some(ep) => Some(check_unicast(ep)?),
                None => st.conn,
            };
            match (st.bound, dest) {
                (Some(from), Some(dest)) => (from, dest, st.bufs.sndbuf),
                _ => return Err(LxError::ENOTCONN),
            }
        };
        // `ipv6_addr_v4mapped(&daddr) ^ ipv6_addr_v4mapped(&rs->rs_bound_addr)`.
        if matches!(from.addr, IpAddress::Ipv4(_)) != matches!(dest.addr, IpAddress::Ipv4(_)) {
            return Err(LxError::EOPNOTSUPP);
        }
        if data.len() > MAX_MSG || data.len() > sndbuf / 2 {
            return Err(LxError::EMSGSIZE);
        }
        if !is_local(self.ns, dest.addr) {
            return Err(LxError::ENETUNREACH);
        }
        let Some(receiver) = self.find(&dest) else {
            // `rds_recv_incoming`: no socket there, the message is dropped.
            return Ok(data.len());
        };
        match Self::deliver(&receiver, from, data) {
            Ok(()) => {
                self.st.lock().waiting_on = None;
                Ok(data.len())
            }
            Err(LxError::EAGAIN) => {
                self.st.lock().waiting_on = Some(Arc::downgrade(&receiver));
                Err(LxError::EAGAIN)
            }
            Err(e) => Err(e),
        }
    }

    /// The wait of `rds_cong_wait`: until the receiver the last send found
    /// congested has room, or is gone. A signal ends it with `EINTR`.
    async fn wait_send_room(&self, _need: usize) -> Option<LxResult<()>> {
        let to = self.st.lock().waiting_on.take();
        let Some(to) = to.and_then(|w| w.upgrade()) else {
            return Some(Ok(()));
        };
        if !to.congested() {
            return Some(Ok(()));
        }
        let room = to.room.clone();
        drop(to);
        Some(
            crate::sync::wait_for_event(room, Event::READABLE)
                .await
                .map(|_| ()),
        )
    }

    fn poll(&self, _events: PollEvents) -> (bool, bool, bool) {
        (self.readable(), true, false)
    }

    /// `rds_connect`: the default destination, no handshake.
    async fn connect(&self, endpoint: Endpoint) -> SysResult {
        let ip = match &endpoint {
            Endpoint::Ip(ip) if ip.addr.is_unspecified() => return Err(LxError::EDESTADDRREQ),
            ep => check_unicast(ep)?,
        };
        self.st.lock().conn = Some(ip);
        Ok(0)
    }

    fn bind(&self, endpoint: Endpoint) -> SysResult {
        let ip = check_unicast(&endpoint)?;
        let mut st = self.st.lock();
        if st.bound.is_some() {
            return Err(LxError::EINVAL);
        }
        if !is_local(self.ns, ip.addr) {
            // With a transport chosen, `laddr_check` refuses the address.
            return Err(if st.transport.is_some() {
                LxError::ENOPROTOOPT
            } else {
                LxError::EADDRNOTAVAIL
            });
        }
        let port = self
            .add_bound(ip.addr, ip.port)
            .ok_or(LxError::EADDRINUSE)?;
        st.bound = Some(IpEndpoint::new(ip.addr, port));
        st.transport = Some(RDS_TRANS_TCP);
        Ok(0)
    }

    fn shutdown(&self, howto: usize) -> SysResult {
        // `sock_no_shutdown`.
        let _ = crate::net::shutdown_sides(howto)?;
        Err(LxError::EOPNOTSUPP)
    }

    fn endpoint(&self) -> Option<Endpoint> {
        let bound = self.st.lock().bound;
        Some(Endpoint::Ip(bound.unwrap_or_else(|| {
            IpEndpoint::new(IpAddress::Unspecified, 0)
        })))
    }

    fn remote_endpoint(&self) -> Option<Endpoint> {
        self.st.lock().conn.map(Endpoint::Ip)
    }

    fn setsockopt(&self, level: usize, opt: usize, data: &[u8]) -> SysResult {
        const SOL_SOCKET: usize = 1;
        const SO_SNDBUF: usize = 7;
        const SO_RCVBUF: usize = 8;
        const SO_RCVTIMEO: usize = 20;
        const SO_SNDBUFFORCE: usize = 32;
        const SO_RCVBUFFORCE: usize = 33;
        let int = || -> LxResult<i32> {
            let b: [u8; 4] = data.get(..4).ok_or(LxError::EINVAL)?.try_into().unwrap();
            Ok(i32::from_ne_bytes(b))
        };
        let mut st = self.st.lock();
        if level == SOL_SOCKET {
            match opt {
                SO_SNDBUF | SO_RCVBUF | SO_SNDBUFFORCE | SO_RCVBUFFORCE => {
                    st.bufs.set_size(opt, int()?);
                    self.inner
                        .limit
                        .store(st.bufs.rcvbuf / 2, Ordering::Release);
                    let queue = self.inner.queue.lock();
                    self.inner.update(&queue);
                    return Ok(0);
                }
                // `sock_setsockopt`: a PF_RDS socket may ask for zerocopy.
                SO_ZEROCOPY => {
                    let on = int()?;
                    if !(0..=1).contains(&on) {
                        return Err(LxError::EINVAL);
                    }
                    st.zerocopy = on == 1;
                    return Ok(0);
                }
                SO_RCVTIMEO => {
                    st.rcv_timeo = super::sockopt_timeval(data)?;
                    return Ok(0);
                }
                _ => {
                    drop(st);
                    return super::setsockopt_unstored(self, level, opt, data);
                }
            }
        }
        // `rds_setsockopt`: of any other level, nothing.
        if level != SOL_RDS {
            return Err(LxError::ENOPROTOOPT);
        }
        match opt {
            SO_RDS_TRANSPORT => {
                // `rds_set_transport`.
                if st.transport.is_some() {
                    return Err(LxError::EOPNOTSUPP);
                }
                if data.len() != 4 {
                    return Err(LxError::EINVAL);
                }
                let t = int()?;
                if !(0..RDS_TRANS_COUNT).contains(&t) {
                    return Err(LxError::EINVAL);
                }
                // `rds_trans_get`: no InfiniBand here, nor anything in the
                // slot iWARP had.
                if t != RDS_TRANS_TCP {
                    return Err(LxError::ENOPROTOOPT);
                }
                st.transport = Some(t);
                Ok(0)
            }
            RDS_RECVERR | RDS_CONG_MONITOR => {
                // `rds_set_bool_option`.
                if data.len() < 4 {
                    return Err(LxError::EINVAL);
                }
                let on = int()? != 0;
                if opt == RDS_RECVERR {
                    st.recverr = on;
                } else {
                    st.cong_monitor = on;
                }
                Ok(0)
            }
            // Nothing waits unsent to be cancelled.
            RDS_CANCEL_SENT_TO => Ok(0),
            RDS_GET_MR | RDS_FREE_MR | RDS_GET_MR_FOR_DEST => Err(LxError::EOPNOTSUPP),
            _ => Err(LxError::ENOPROTOOPT),
        }
    }

    /// `rds_getsockopt`: `SO_RDS_TRANSPORT` and `RDS_RECVERR`. The
    /// `RDS_INFO_*` tables are not kept.
    fn getsockopt_own(&self, level: usize, opt: usize) -> Option<Vec<u8>> {
        if level != SOL_RDS {
            return None;
        }
        let st = self.st.lock();
        let v = match opt {
            SO_RDS_TRANSPORT => st.transport.unwrap_or(RDS_TRANS_NONE),
            RDS_RECVERR => i32::from(st.recverr),
            _ => return None,
        };
        Some(v.to_ne_bytes().to_vec())
    }

    /// `sendmsg`'s flags and control messages, before the bytes are
    /// gathered: `rds_sendmsg`'s flag check, and `rds_cmsg_send`'s walk of
    /// the `SOL_RDS` messages.
    fn send_control(&self, flags: usize, cmsgs: &[(i32, i32, Vec<u8>)]) -> SysResult {
        if flags & !(MSG_DONTWAIT | MSG_CMSG_COMPAT | MSG_ZEROCOPY) != 0 {
            return Err(LxError::EOPNOTSUPP);
        }
        let zcopy = flags & MSG_ZEROCOPY != 0 && self.st.lock().zerocopy;
        for (level, kind, data) in cmsgs {
            if *level != SOL_RDS as i32 {
                continue;
            }
            match *kind {
                // `rds_cmsg_zcopy`: a cookie for a zerocopy send only. The
                // copy finishes before `sendmsg` returns; the cookie names
                // nothing left to complete.
                RDS_CMSG_ZCOPY_COOKIE if zcopy && data.len() >= 4 => {}
                RDS_CMSG_ZCOPY_COOKIE => return Err(LxError::EINVAL),
                RDS_CMSG_RDMA_FIRST..=RDS_CMSG_RDMA_LAST => return Err(LxError::EOPNOTSUPP),
                _ => return Err(LxError::EINVAL),
            }
        }
        Ok(0)
    }

    fn send_full_errno(&self) -> LxError {
        LxError::ENOBUFS
    }

    fn get_buffer_capacity(&self) -> Option<(usize, usize)> {
        let st = self.st.lock();
        Some((st.bufs.rcvbuf, st.bufs.sndbuf))
    }

    fn socket_type(&self) -> Option<SocketType> {
        Some(SocketType::SOCK_SEQPACKET)
    }

    fn so_domain(&self) -> Option<u32> {
        Some(AF_RDS as u32)
    }

    fn so_protocol(&self) -> Option<u32> {
        Some(0)
    }

    fn take_msg_flags(&self) -> i32 {
        self.last_msg_flags.swap(0, Ordering::Relaxed)
    }
}

zircon_object::impl_kobject!(RdsSocket);

#[async_trait]
impl FileLike for RdsSocket {
    fn metadata(&self) -> LxResult<rcore_fs::vfs::Metadata> {
        Ok(crate::fs::anon_metadata(
            rcore_fs::vfs::FileType::Socket,
            self.id() as usize,
        ))
    }

    fn flags(&self) -> OpenFlags {
        *self.flags.lock()
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        self.flags.lock().take_settable(f);
        Ok(())
    }

    async fn read(&self, buf: &mut [u8]) -> LxResult<usize> {
        Socket::read(self, buf).await.0
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::ESPIPE)
    }

    /// `write(2)` has no destination: the connected one, or `ENOTCONN`.
    fn write(&self, buf: &[u8]) -> LxResult<usize> {
        Socket::write(self, buf, None)
    }

    fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        Ok(PollStatus {
            read: self.readable(),
            write: true,
            error: false,
            hangup: false,
        })
    }

    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        FileLike::poll(self, events)
    }

    fn subscribe_readiness(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
    ) -> Option<crate::sync::ReadinessSub> {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_readiness_on(
            &self.inner.bus,
            mask,
            waker,
        ))
    }

    fn readiness_seq(&self, events: PollEvents) -> Option<u64> {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(self.inner.bus.lock().seq_for(mask))
    }

    fn subscribe_edge(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
        seen: u64,
    ) -> Option<crate::sync::ReadinessSub> {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_edge_on(
            &self.inner.bus,
            mask,
            waker,
            seen,
        ))
    }

    fn readable_bytes(&self) -> Option<usize> {
        Some(self.inner.queue.lock().front().map_or(0, |m| m.data.len()))
    }

    fn as_socket(&self) -> LxResult<&dyn Socket> {
        Ok(self)
    }
}

#[cfg(test)]
mod tests;
