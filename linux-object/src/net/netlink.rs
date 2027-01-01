// udpsocket

use super::socket_address::*;
use crate::fs::{OpenFlags, PollEvents, PollStatus};
use crate::net::get_net_device;
use crate::{
    error::{LxError, LxResult},
    fs::FileLike,
    net::{
        AddressFamily, Endpoint, Socket, SocketType, SysResult, ARPHRD_ETHER, ARPHRD_LOOPBACK,
        IFF_CHANGE_ALL, IFF_UP,
    },
};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use async_trait::async_trait;
use bitflags::bitflags;
use core::{mem::size_of, slice};
use kernel_hal::thread;
use lock::Mutex;
use zcore_drivers::scheme::RouteInfo;
use zcore_drivers::wire::IpCidr;
use zcore_drivers::wire::{IpAddress, Ipv4Address, Ipv6Address};

/// Bound queued netlink replies (unread sockets must not grow without limit).
const NETLINK_RX_QUEUE_MAX: usize = 64;

/// El cuerpo de un `NLMSG_ERROR`: el errno NEGADO y la cabecera de la peticion
/// que lo provoco, que es lo que `libnetlink` compara contra su `nlmsg_seq`.
///
/// `error == 0` es el ACK de exito; cualquier otro valor es un fallo, y
/// `iproute2` lo imprime con `strerror(-err->error)`.
#[repr(C)]
#[derive(Copy, Clone)]
struct NetlinkError {
    error: i32,
    msg: NetlinkMessageHeader,
}

const _: () = {
    assert!(size_of::<NetlinkError>() == 20);
};

/// Los errnos con los que contesta esta ruta. No hay `LxError` aqui: lo que
/// viaja por el socket es el numero de Linux, y escribirlo a mano es la unica
/// forma de que la tabla se lea de una vez.
mod errno {
    pub const EPERM: i32 = 1;
    pub const ENOENT: i32 = 2;
    pub const ESRCH: i32 = 3;
    pub const EIO: i32 = 5;
    pub const EEXIST: i32 = 17;
    pub const ENODEV: i32 = 19;
    pub const EINVAL: i32 = 22;
    pub const ENOMEM: i32 = 12;
    pub const EOPNOTSUPP: i32 = 95;
    pub const ENETDOWN: i32 = 100;
    pub const EADDRNOTAVAIL: i32 = 99;
    pub const ENETUNREACH: i32 = 101;
}

/// El errno que le corresponde a un fallo del driver.
///
/// Un `DeviceError` no dice nada a userspace: `ip` imprime lo que saque de
/// `strerror`, asi que un `NotSupported` tiene que llegar como EOPNOTSUPP y no
/// como un EIO que manda a buscar un fallo de hardware que no existe.
fn errno_del_driver(e: zcore_drivers::DeviceError) -> i32 {
    use zcore_drivers::DeviceError::*;
    match e {
        NotSupported => errno::EOPNOTSUPP,
        InvalidParam | BufferTooSmall => errno::EINVAL,
        AlreadyExists => errno::EEXIST,
        NoResources | DmaError => errno::ENOMEM,
        NotReady => errno::ENETDOWN,
        IoError => errno::EIO,
    }
}

fn push_netlink_rx(queue: &mut Vec<Vec<u8>>, msg: Vec<u8>) {
    if queue.len() >= NETLINK_RX_QUEUE_MAX {
        queue.remove(0);
    }
    queue.push(msg);
}

// Needed by `impl_kobject!`
#[allow(unused_imports)]
use zircon_object::object::*;

pub struct NetlinkSocketState {
    base: zircon_object::object::KObjectBase,
    data: Arc<Mutex<Vec<Vec<u8>>>>,
    local_endpoint: Arc<Mutex<Option<NetlinkEndpoint>>>,
    flags: Arc<Mutex<OpenFlags>>,
    /// Type requested at `socket(2)` — `SO_TYPE` must report this, not a
    /// hardcoded `SOCK_RAW` (callers may open `SOCK_DGRAM`).
    sock_type: SocketType,
    /// Last recvmsg flags (`MSG_TRUNC`, …); cleared by [`Socket::take_msg_flags`].
    last_msg_flags: Mutex<i32>,
    /// Whether whoever opened it held `CAP_NET_ADMIN`: without it the
    /// socket asks and is told, and changes nothing (`EPERM`).
    admin: bool,
    /// `NETLINK_GENERIC` and not `NETLINK_ROUTE`: its messages go to
    /// [`genl`].
    generic: bool,
}

impl Default for NetlinkSocketState {
    fn default() -> Self {
        Self::new(SocketType::SOCK_RAW)
    }
}
impl NetlinkSocketState {
    /// Create a netlink socket of the given type (`SOCK_RAW` or `SOCK_DGRAM`).
    pub fn new(sock_type: SocketType) -> Self {
        Self::new_of(sock_type, true)
    }

    /// [`Self::new`], for an opener that holds `CAP_NET_ADMIN` (`admin`) or
    /// does not.
    pub fn new_of(sock_type: SocketType, admin: bool) -> Self {
        Self {
            admin,
            generic: false,
            base: zircon_object::object::KObjectBase::new(),
            data: Arc::new(Mutex::new(Vec::new())),
            local_endpoint: Arc::new(Mutex::new(None)),
            flags: Arc::new(Mutex::new(OpenFlags::RDWR)),
            sock_type,
            last_msg_flags: Mutex::new(0),
        }
    }

    /// A `NETLINK_GENERIC` socket ([`genl`]).
    pub fn new_generic(sock_type: SocketType, admin: bool) -> Self {
        Self {
            generic: true,
            ..Self::new_of(sock_type, admin)
        }
    }

    /// Queue a message nobody asked for on this socket, for its next
    /// `recv`: what `netlink_sendskb` does for the cookie of a POSIX message
    /// queue's `SIGEV_THREAD` notification ([`crate::ipc::deliver`]).
    pub fn push_datagram(&self, msg: Vec<u8>) {
        push_netlink_rx(&mut self.data.lock(), msg);
    }

    fn auto_port_id(&self) -> u32 {
        let reduced = self.base.id % u32::MAX as u64;
        (reduced as u32).max(1)
    }

    fn local_port_id(&self) -> u32 {
        self.local_endpoint
            .lock()
            .as_ref()
            .map(|e| e.port_id)
            .filter(|&p| p != 0)
            .unwrap_or_else(|| self.auto_port_id())
    }
}

impl NetlinkSocketState {
    /// One message off the queue (`consume`) or a look at it, answering
    /// what was copied, or the whole message's length (`full`).
    async fn receive(
        &self,
        data: &mut [u8],
        consume: bool,
        full: bool,
    ) -> (LxResult<usize>, Endpoint) {
        let endpoint = Endpoint::Netlink(NetlinkEndpoint::new(0, 0));
        let non_block = self.flags.lock().contains(OpenFlags::NON_BLOCK);

        loop {
            let maybe_msg = {
                let mut buffer = self.data.lock();
                if buffer.is_empty() {
                    None
                } else {
                    let msg = if consume {
                        buffer.remove(0)
                    } else {
                        buffer[0].clone()
                    };
                    // Guard the header index: a short/partial buffer would panic
                    // on `msg[4]`/`msg[5]`.
                    let msg_type = if msg.len() >= 6 {
                        u16::from_le_bytes([msg[4], msg[5]])
                    } else {
                        0
                    };
                    info!("[netlink] read: type={}, len={}", msg_type, msg.len());
                    Some(msg)
                }
            };

            match maybe_msg {
                Some(msg) => {
                    let n = core::cmp::min(msg.len(), data.len());
                    if n != 0 {
                        data[..n].copy_from_slice(&msg[..n]);
                    }
                    // Netlink is a datagram protocol: a message larger than the
                    // caller's buffer is truncated and its remainder DISCARDED.
                    // Do NOT re-queue `msg[n..]` as a new message — a headerless
                    // fragment corrupts netlink framing for the next reader.
                    // Report MSG_TRUNC (0x20) so recvmsg callers see the cut.
                    *self.last_msg_flags.lock() = if msg.len() > data.len() { 0x20 } else { 0 };
                    info!("[netlink] read hex: {:?}", &msg[..n]);
                    return (Ok(if full { msg.len() } else { n }), endpoint);
                }
                None if non_block => return (Err(LxError::EAGAIN), endpoint),
                None => {
                    // A signal ends the wait (EINTR), as in `packet.rs`: this
                    // loop polls, so nothing else would (blocking_read_signal_tests).
                    if let Err(e) = crate::process::check_signals() {
                        return (Err(e), endpoint);
                    }
                    kernel_hal::deferred_job::drain_deferred_jobs();
                    thread::sleep_until(
                        kernel_hal::timer::timer_now() + core::time::Duration::from_millis(5),
                    )
                    .await;
                }
            }
        }
    }
}

/// `nlmsg_pid` echoed in dump replies must match what userland put in the request
/// (fastfetch/musl filter on this field; falls back to process pid if getsockname fails).
fn reply_nl_pid(req: &NetlinkMessageHeader, local_port: u32) -> u32 {
    if req.nlmsg_pid != 0 {
        req.nlmsg_pid
    } else {
        local_port
    }
}

#[async_trait]
impl Socket for NetlinkSocketState {
    /// missing documentation
    async fn read(&self, data: &mut [u8]) -> (LxResult<usize>, Endpoint) {
        self.receive(data, true, false).await
    }

    async fn peek(&self, data: &mut [u8]) -> (LxResult<usize>, Endpoint) {
        self.receive(data, false, false).await
    }

    /// `netlink_recvmsg`: `MSG_PEEK` leaves the message queued, and
    /// `MSG_TRUNC` answers its whole length however short the buffer. That
    /// is how iproute2 sizes a reply (`rtnl_recvmsg` peeks with no buffer
    /// at all), and the 0 it got here was "EOF on netlink".
    async fn recv_msg(
        &self,
        data: &mut [u8],
        flags: crate::net::RecvFlags,
    ) -> (SysResult, Endpoint, Vec<Arc<dyn FileLike>>) {
        if flags.dontwait && self.data.lock().is_empty() {
            let none = Endpoint::Netlink(NetlinkEndpoint::new(0, 0));
            return (Err(LxError::EAGAIN), none, Vec::new());
        }
        let (r, from) = self.receive(data, !flags.peek, flags.trunc).await;
        (r, from, Vec::new())
    }

    /// One `write` can carry SEVERAL netlink messages back to back — that is how
    /// `ip addr flush` deletes every address on an interface: it batches one
    /// RTM_DELADDR per address into a single send. Handling only the first left
    /// the rest in place, which is half of why a stale `0.0.0.0/0` survived a
    /// flush. Walk the batch, advancing by the NLMSG-aligned length.
    ///
    /// What is not a message is sent and dropped, and the write still
    /// answers its whole length: `netlink_sendmsg` does not read the payload,
    /// and `netlink_rcv_skb` loops only while a header fits and stops without
    /// a word at a message whose `nlmsg_len` is shorter than its header or
    /// longer than what is left (`return 0`). Nothing is answered for it, not
    /// even an `NLMSG_ERROR`.
    ///
    /// A destination port other than the kernel's (0) is `ECONNREFUSED`:
    /// `netlink_sendmsg` sends to it with `netlink_unicast`, which refuses a
    /// port nobody has, and this kernel has no user-to-user netlink, so no
    /// port is anybody's. The destination used to be ignored, and the
    /// message was run as a request to the kernel instead -- the "quietly
    /// sending to the kernel" that [`connect`](Self::connect) refuses.
    fn write(&self, data: &[u8], sendto_endpoint: Option<Endpoint>) -> SysResult {
        if let Some(Endpoint::Netlink(nl)) = &sendto_endpoint {
            if nl.port_id != 0 {
                return Err(LxError::ECONNREFUSED);
            }
        }
        // Cleared once per `write`, so every message in the batch appends to the
        // same reply stream — as Linux does.
        self.data.lock().clear();
        let whole = data;
        let mut offset = 0usize;
        // `saturating_sub`, NOT `-`: NLMSG_ALIGN rounds the offset UP, so a
        // final message whose length is not a multiple of 4 leaves
        // `offset > whole.len()`. Plain subtraction wraps around in `usize` and
        // the loop spins forever in the kernel — which is exactly what a
        // `ip addr flush` did before this line was written this way.
        while whole.len().saturating_sub(offset) >= size_of::<NetlinkMessageHeader>() {
            // `read_unaligned`: the batch advances by NLMSG_ALIGN(len), so a
            // later message need not share the buffer's alignment.
            #[allow(unsafe_code)]
            let Some(probe) = read_struct::<NetlinkMessageHeader>(whole, offset) else {
                break;
            };
            let nlmsg_len = probe.nlmsg_len as usize;
            // Safe: the loop condition above guarantees `offset + 16 <= len`.
            let remaining = whole.len() - offset;
            if nlmsg_len < size_of::<NetlinkMessageHeader>() || nlmsg_len > remaining {
                // `netlink_rcv_skb`'s `if (nlh->nlmsg_len < NLMSG_HDRLEN ||
                // skb->len < nlh->nlmsg_len) return 0;`: the rest of the
                // batch is dropped, what was done before it stays done, and
                // the write is not an error even when it is the first.
                break;
            }
            // Shadow `data` so the per-message body below reads exactly one
            // message, unchanged from when it handled the whole buffer.
            let data = &whole[offset..offset + nlmsg_len];
            offset = offset.saturating_add((nlmsg_len + 3) & !3);

            #[allow(unsafe_code)]
            let Some(header) = read_struct::<NetlinkMessageHeader>(data, 0) else {
                break;
            };
            let header = &header;
            let message_type = NetlinkMessageType::from(header.nlmsg_type);
            info!(
                "Netlink write: message_type={:?}, len={}, seq={}, hex: {:?}",
                message_type, header.nlmsg_len, header.nlmsg_seq, data
            );
            let local_port = self.local_port_id();
            let reply_pid = reply_nl_pid(header, local_port);
            let mut buffer = self.data.lock();
            if self.generic {
                genl::handle(header, data, reply_pid, self.admin, &mut buffer);
                continue;
            }
            if let NetlinkMessageType::Unknown(
                ty @ (qdisc::RTM_NEWQDISC | qdisc::RTM_DELQDISC | qdisc::RTM_GETQDISC),
            ) = message_type
            {
                qdisc::prune();
                qdisc::handle(ty, header, data, reply_pid, self.admin, &mut buffer);
                continue;
            }
            // `rtnetlink_rcv_msg`: everything that is not a `GET` is for
            // `CAP_NET_ADMIN`.
            let changes = matches!(
                message_type,
                NetlinkMessageType::NewLink
                    | NetlinkMessageType::DelLink
                    | NetlinkMessageType::SetLink
                    | NetlinkMessageType::NewAddr
                    | NetlinkMessageType::DelAddr
                    | NetlinkMessageType::NewRoute
                    | NetlinkMessageType::DelRoute
                    | NetlinkMessageType::NewNeigh
                    | NetlinkMessageType::DelNeigh
            );
            if changes && !self.admin {
                push_ack(&mut buffer, header, reply_pid, errno::EPERM);
                continue;
            }
            // A network namespace of its own has only its `lo`, whose
            // addresses and routes are fixed: what is asked of them there is
            // taken as done and changes nothing of the machine's.
            if changes
                && !matches!(
                    message_type,
                    NetlinkMessageType::NewLink | NetlinkMessageType::SetLink
                )
                && !crate::net::netns::current().is_initial()
                && ns_net_devices().iter().all(|iface| iface.is_loopback())
            {
                push_ack(&mut buffer, header, reply_pid, 0);
                continue;
            }
            match message_type {
                NetlinkMessageType::GetLink => {
                    let ifaces = ns_net_devices();
                    // A request for one (no `NLM_F_DUMP`) by `IFLA_IFNAME`
                    // answers that one, or `ENODEV` (`rtnl_getlink`).
                    let one_named = (!header.nlmsg_flags.contains(NetlinkMessageFlags::ROOT))
                        .then(|| {
                            link_name(
                                data,
                                size_of::<NetlinkMessageHeader>() + size_of::<IfaceInfoMsg>(),
                            )
                        })
                        .flatten();
                    if let Some(name) = &one_named {
                        if !ifaces.iter().any(|iface| iface.get_ifname() == *name) {
                            push_ack(&mut buffer, header, reply_pid, errno::ENODEV);
                            continue;
                        }
                    }
                    info!("Netlink GetLink: found {} interfaces", ifaces.len());
                    for (i, iface) in ifaces.iter().enumerate() {
                        let mut msg = Vec::new();
                        let new_header = NetlinkMessageHeader {
                            nlmsg_len: 0, // to be determined later
                            nlmsg_type: NetlinkMessageType::NewLink.into(),
                            nlmsg_flags: NetlinkMessageFlags::MULTI,
                            nlmsg_seq: header.nlmsg_seq,
                            nlmsg_pid: reply_pid,
                        };
                        msg.push_ext(new_header);

                        let is_loopback = iface.is_loopback();
                        let ifi_type = if is_loopback {
                            ARPHRD_LOOPBACK
                        } else {
                            iface.hw_type()
                        };
                        // `loopback_setup`: `dev->flags = IFF_LOOPBACK`, no
                        // NOARP, so `ip link` shows `<LOOPBACK,UP,LOWER_UP>`.
                        // A real card always reports RUNNING like v0.5.0:
                        // gating on STATUS.LU made `ip link` show NO-CARRIER
                        // while the PHY was still coming up, so udhcpc/`ip`
                        // skipped the NIC that DHCP needs.
                        let ifi_flags = crate::net::iface_flags(&**iface, true);
                        let wanted = if header.nlmsg_flags.contains(NetlinkMessageFlags::ROOT) {
                            0
                        } else {
                            read_struct::<IfaceInfoMsg>(data, size_of::<NetlinkMessageHeader>())
                                .map_or(0, |m| m.ifi_index)
                        };
                        if wanted > 0 && wanted != (i as i32) + 1 {
                            continue;
                        }
                        if one_named
                            .as_ref()
                            .is_some_and(|name| *name != iface.get_ifname())
                        {
                            continue;
                        }

                        let if_info = IfaceInfoMsg {
                            ifi_family: (u16::from(AddressFamily::Unspecified)) as u8,
                            ifi_pad: 0,
                            ifi_type,
                            ifi_index: (i as i32) + 1, // Linux interface indices start at 1
                            ifi_flags,
                            ifi_change: IFF_CHANGE_ALL, // all flags changeable (kernel convention)
                        };
                        msg.align4();
                        msg.push_ext(if_info);

                        let mut attrs = Vec::new();

                        let mac_addr = iface.get_mac();
                        let has_l2 = is_loopback || ifi_type == ARPHRD_ETHER;
                        if has_l2 {
                            push_rtattr_bytes(
                                &mut attrs,
                                RouteAttrTypes::Address.into(),
                                if is_loopback {
                                    &[0; 6]
                                } else {
                                    mac_addr.as_bytes()
                                },
                            );
                        }

                        if !is_loopback && has_l2 {
                            // Broadcast MAC for Ethernet.
                            push_rtattr_bytes(
                                &mut attrs,
                                RouteAttrTypes::Broadcast.into(),
                                &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
                            );
                        }

                        // IFLA_MTU: the card's own, as SIOCGIFMTU says it
                        // (65536 for `lo`, what a driver set for the rest).
                        push_rtattr_u32(
                            &mut attrs,
                            RouteAttrTypes::MTU.into(),
                            iface.get_mtu() as u32,
                        );

                        // ifOperStatus: 6 == IF_OPER_UP.
                        push_rtattr_bytes(&mut attrs, RouteAttrTypes::OperState.into(), &[6u8]);

                        // IFLA_LINK: for plain Ethernet, point to self ifindex.
                        push_rtattr_u32(&mut attrs, RouteAttrTypes::Link.into(), (i as u32) + 1);

                        let ifname = iface.get_ifname();
                        // IFLA_IFNAME includes a null terminator (Linux kernel convention)
                        let mut ifname_bytes = Vec::from(ifname.as_bytes());
                        ifname_bytes.push(0u8);
                        push_rtattr_bytes(&mut attrs, RouteAttrTypes::Ifname.into(), &ifname_bytes);

                        msg.align4();
                        msg.append(&mut attrs);

                        msg.align4();
                        msg.set_ext(0, msg.len() as u32);

                        push_netlink_rx(&mut buffer, msg);
                    }
                }
                NetlinkMessageType::NewLink | NetlinkMessageType::SetLink => {
                    let errno =
                        change_link(data, header, message_type == NetlinkMessageType::NewLink);
                    push_ack(&mut buffer, header, reply_pid, errno);
                }
                NetlinkMessageType::DelLink => {
                    let errno = match find_link(data) {
                        Err(e) => e,
                        Ok(iface) => match iface.delete() {
                            Ok(()) => 0,
                            Err(e) => errno_del_driver(e),
                        },
                    };
                    push_ack(&mut buffer, header, reply_pid, errno);
                }
                NetlinkMessageType::GetAddr => {
                    let ifaces = ns_net_devices();
                    for iface in &ifaces {
                        crate::net::ensure_ipv6_link_local(iface.as_ref());
                    }
                    // Byte pattern of the pre-DHCP placeholder IPv4 address.
                    let placeholder_v4: [u8; 4] = [240, 0, 0, 0];
                    // RTM_GETADDR carries the requested address family in the first
                    // byte after the netlink header (rtgenmsg.rtgen_family /
                    // ifaddrmsg.ifa_family). `ip -4 addr flush` / `ip -6 addr flush`
                    // dump with AF_INET / AF_INET6 and rely on the kernel to filter,
                    // then turn every returned address into an RTM_DELADDR. If we
                    // ignore the filter and dump every family, `ip -4 addr flush`
                    // also wipes IPv6 addresses (and vice-versa) — e.g. running
                    // `udhcpc` after `udhcpc6` silently drops the DHCPv6 global.
                    let req_family: u8 = data
                        .get(size_of::<NetlinkMessageHeader>())
                        .copied()
                        .unwrap_or(0);
                    let af_inet: u8 = {
                        let f: u16 = AddressFamily::Internet.into();
                        f as u8
                    };
                    let af_inet6: u8 = {
                        let f: u16 = AddressFamily::Internet6.into();
                        f as u8
                    };
                    for (i, iface) in ifaces.iter().enumerate() {
                        let ip_addrs = iface.get_ip_address();
                        for ip in &ip_addrs {
                            let ip_addr = ip.address();
                            let ip_bytes = ip_addr.as_bytes();

                            // Skip placeholder IPv4 240.0.0.0 entries (assigned before DHCP).
                            if ip_bytes == placeholder_v4 {
                                continue;
                            }

                            // Skip FREE SLOTS. The drivers hold a fixed pool of
                            // address slots and mark an empty one as
                            // `0.0.0.0/0`: `add_ip_address` fills the first such
                            // slot, `remove_ip_address` resets one back to it.
                            // They are bookkeeping, not addresses, and reporting
                            // them had two visible costs:
                            //
                            //  * `ip addr show eth0` listed three phantom
                            //    `inet 0.0.0.0/0` entries beside the real one;
                            //  * `ip addr flush` never terminated. busybox loops
                            //    `for(;;)` { dump; delete everything returned; }
                            //    and stops only when a dump comes back empty. It
                            //    kept being handed slots that deleting cannot
                            //    remove, so it dumped and deleted forever.
                            //
                            // (Before the ACK fix below, that loop exited early
                            // for the wrong reason: the flush "failed", so it
                            // never spun. Fixing one exposed the other.)
                            if ip_addr.is_unspecified() && ip.prefix_len() == 0 {
                                continue;
                            }

                            // Derive address family from byte width.
                            let ifa_family: u8 = if ip_bytes.len() == 4 {
                                af_inet
                            } else {
                                af_inet6
                            };

                            // Honor the requested family filter (AF_UNSPEC = dump all).
                            if req_family != 0 && req_family != ifa_family {
                                continue;
                            }

                            // Compute scope per RFC 2473 / rt_scope_t:
                            //   RT_SCOPE_HOST=254  (loopback), RT_SCOPE_LINK=253 (link-local), 0 (global)
                            let ifa_scope: u8 = if ip_bytes.len() == 16 {
                                // IPv6 link-local: fe80::/10 (first byte 0xfe, second byte top-2-bits == 10).
                                if ip_bytes[0] == 0xfe && (ip_bytes[1] & 0xc0) == 0x80 {
                                    253 // RT_SCOPE_LINK
                                } else if ip_bytes
                                    == [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]
                                {
                                    254 // RT_SCOPE_HOST (::1)
                                } else {
                                    0 // RT_SCOPE_UNIVERSE
                                }
                            } else {
                                // IPv4 loopback 127.x.x.x
                                if ip_bytes[0] == 127 {
                                    254 // RT_SCOPE_HOST
                                } else {
                                    0 // RT_SCOPE_UNIVERSE
                                }
                            };

                            let mut msg = Vec::new();
                            let new_header = NetlinkMessageHeader {
                                nlmsg_len: 0, // to be determined later
                                nlmsg_type: NetlinkMessageType::NewAddr.into(),
                                nlmsg_flags: NetlinkMessageFlags::MULTI,
                                nlmsg_seq: header.nlmsg_seq,
                                nlmsg_pid: reply_pid,
                            };
                            msg.push_ext(new_header);

                            let if_addr = IfaceAddrMsg {
                                ifa_family,
                                ifa_prefixlen: ip.prefix_len(),
                                ifa_flags: 0,
                                ifa_scope,
                                ifa_index: (i + 1) as u32, // must match GetLink ifi_index (1-based)
                            };
                            msg.align4();
                            msg.push_ext(if_addr);

                            let mut attrs = Vec::new();

                            // IFA_LOCAL and IFA_ADDRESS are both used by userland.
                            push_rtattr_bytes(&mut attrs, IfAddrAttrTypes::Local.into(), ip_bytes);
                            push_rtattr_bytes(
                                &mut attrs,
                                IfAddrAttrTypes::Address.into(),
                                ip_bytes,
                            );

                            // Label (interface name) with NUL terminator.
                            let ifname = iface.get_ifname();
                            let mut ifname_bytes = Vec::from(ifname.as_bytes());
                            ifname_bytes.push(0u8);
                            push_rtattr_bytes(
                                &mut attrs,
                                IfAddrAttrTypes::Label.into(),
                                &ifname_bytes,
                            );

                            // IFA_FLAGS (musl getifaddrs / udhcpc6 expect this on IPv6 addrs).
                            if ip_bytes.len() == 16 {
                                let flags: u32 =
                                    if ip_bytes[0] == 0xfe && (ip_bytes[1] & 0xc0) == 0x80 {
                                        0x82 // IFA_F_NODAD | IFA_F_PERMANENT
                                    } else {
                                        0x80 // IFA_F_PERMANENT
                                    };
                                push_rtattr_u32(&mut attrs, IfAddrAttrTypes::Flags.into(), flags);
                            }

                            // IPv4 broadcast if applicable.
                            if ip_bytes.len() == 4 {
                                let bcast = ipv4_broadcast(
                                    zcore_drivers::wire::Ipv4Address::from_bytes(ip_bytes),
                                    ip.prefix_len(),
                                );
                                push_rtattr_bytes(
                                    &mut attrs,
                                    IfAddrAttrTypes::Broadcast.into(),
                                    bcast.as_bytes(),
                                );
                            }

                            msg.align4();
                            msg.append(&mut attrs);

                            msg.align4();
                            msg.set_ext(0, msg.len() as u32);

                            push_netlink_rx(&mut buffer, msg);
                        }
                    }
                }
                NetlinkMessageType::NewAddr => {
                    let errno = match parse_ifaddr_cidr(data) {
                        None => {
                            log::warn!("[netlink] NewAddr: unparsable request");
                            errno::EINVAL
                        }
                        Some((ifindex, cidr)) => {
                            match crate::net::iface_by_linux_ifindex(ifindex) {
                                Err(_) => {
                                    log::warn!("[netlink] NewAddr: unknown ifindex {}", ifindex);
                                    errno::ENODEV
                                }
                                Ok(iface) => match iface.add_ip_address(cidr) {
                                    Err(e) => {
                                        log::warn!(
                                            "[netlink] NewAddr {} on {}: {:?}",
                                            cidr,
                                            iface.get_ifname(),
                                            e
                                        );
                                        errno_del_driver(e)
                                    }
                                    Ok(()) => {
                                        if let IpCidr::Ipv4(v4) = cidr {
                                            // La direccion YA esta puesta; esto
                                            // solo la asciende a primaria, y hay
                                            // drivers que no lo implementan (el
                                            // loopback, por ejemplo). Un fallo
                                            // aqui no puede convertir un
                                            // `ip addr add` que tomo en un error.
                                            if let Err(e) = iface.set_ipv4_address(v4) {
                                                log::warn!(
                                                    "[netlink] NewAddr {}: added, but not promoted to primary on {}: {:?}",
                                                    cidr,
                                                    iface.get_ifname(),
                                                    e
                                                );
                                            }
                                        }
                                        log::debug!(
                                            "[netlink] NewAddr {} on {} ifindex={}",
                                            cidr,
                                            iface.get_ifname(),
                                            ifindex
                                        );
                                        0
                                    }
                                },
                            }
                        }
                    };
                    push_ack(&mut buffer, header, reply_pid, errno);
                }
                NetlinkMessageType::NewRoute => {
                    let errno = match parse_route_request(data) {
                        None => {
                            log::warn!("[netlink] NewRoute: unparsable request");
                            errno::EINVAL
                        }
                        Some((rtm, dst_cidr, gw_ip, oif)) => {
                            let _ = rtm;
                            let errno = if oif != 0 {
                                match crate::net::iface_by_linux_ifindex(oif) {
                                    Err(_) => {
                                        log::warn!("[netlink] NewRoute: unknown oif {}", oif);
                                        errno::ENODEV
                                    }
                                    // `ip route add default dev eth0` on a
                                    // card that has a default route: Linux
                                    // says it is there, and `replace` puts
                                    // the new one in its place.
                                    Ok(iface)
                                        if default_is_taken(
                                            header.nlmsg_flags,
                                            &dst_cidr,
                                            gw_ip.is_none(),
                                            &iface.get_routes(),
                                        ) =>
                                    {
                                        errno::EEXIST
                                    }
                                    Ok(iface) => match iface.add_route(dst_cidr, gw_ip) {
                                        Err(e) => {
                                            log::warn!(
                                                "[netlink] NewRoute {:?} via {}: {:?}",
                                                dst_cidr,
                                                iface.get_ifname(),
                                                e
                                            );
                                            errno_del_driver(e)
                                        }
                                        Ok(()) => {
                                            info!(
                                                "[netlink] NewRoute: {:?} gw={:?} via {} (oif {})",
                                                dst_cidr,
                                                gw_ip,
                                                iface.get_ifname(),
                                                oif
                                            );
                                            0
                                        }
                                    },
                                }
                            } else if matches!(
                                gw_ip,
                                Some(zcore_drivers::wire::IpAddress::Ipv6(gw)) if gw.is_link_local()
                            ) {
                                // An IPv6 gateway on the link names no link:
                                // every card has an `fe80::/64`. Linux's
                                // `ip6_validate_gw` skips its route lookup
                                // for a link-local gateway and then refuses
                                // with `EINVAL` ("Egress device not
                                // specified"), whatever addresses the cards
                                // have.
                                log::warn!("[netlink] NewRoute: link-local gateway and no RTA_OIF");
                                errno::EINVAL
                            } else if let Some(gw) = gw_ip {
                                match iface_de_la_pasarela(&gw) {
                                    // Ninguna interfaz tiene una direccion de la
                                    // familia de la pasarela: es exactamente el
                                    // ENETUNREACH de Linux, no un exito.
                                    None => {
                                        log::warn!(
                                            "[netlink] NewRoute: no iface for gateway {:?}",
                                            gw
                                        );
                                        errno::ENETUNREACH
                                    }
                                    Some(iface) => match iface.add_route(dst_cidr, Some(gw)) {
                                        Err(e) => {
                                            log::warn!(
                                                "[netlink] NewRoute {:?} gw={:?}: {:?}",
                                                dst_cidr,
                                                gw,
                                                e
                                            );
                                            errno_del_driver(e)
                                        }
                                        Ok(()) => 0,
                                    },
                                }
                            } else {
                                // Ni dispositivo ni pasarela: no hay por donde
                                // instalarla. Antes se contestaba OK y la ruta
                                // no existia. Linux lo dice `ENODEV`:
                                // `fib_check_nh_nongw` busca la tarjeta del
                                // `RTA_OIF` que no hay (`inetdev_by_index(net,
                                // 0)`) con `err = -ENODEV`.
                                log::warn!("[netlink] NewRoute: neither RTA_OIF nor RTA_GATEWAY");
                                errno::ENODEV
                            };
                            errno
                        }
                    };
                    if errno == 0 {
                        route_metrics::apply(data);
                    }
                    push_ack(&mut buffer, header, reply_pid, errno);
                }
                NetlinkMessageType::GetRoute => {
                    let ifaces = ns_net_devices();
                    for (i, iface) in ifaces.iter().enumerate() {
                        let ifindex = (i + 1) as u32;
                        for route in iface.get_routes() {
                            push_route_dump_entry(
                                &mut buffer,
                                header.nlmsg_seq,
                                reply_pid,
                                ifindex,
                                &route,
                            );
                        }
                    }
                    info!("[netlink] GetRoute: dumped routes");
                }
                NetlinkMessageType::NewNeigh | NetlinkMessageType::DelNeigh => {
                    // `ip neigh add|replace|change|del`, and `ip neigh
                    // flush`, which is a `DelNeigh` for each it was shown.
                    let new = matches!(message_type, NetlinkMessageType::NewNeigh);
                    let asked = parse_neigh_request(data).ok_or(errno::EINVAL);
                    let done = asked.and_then(|(ndm, address, hardware)| {
                        let iface = crate::net::iface_by_linux_ifindex(ndm.ndm_ifindex as u32)
                            .map_err(|_| errno::ENODEV)?;
                        let known = iface.get_neighbours();
                        let hardware = neigh_request(
                            new,
                            header.nlmsg_flags,
                            &ndm,
                            address,
                            hardware,
                            &known,
                        )?;
                        iface
                            .set_neighbour(address, hardware)
                            .map_err(errno_del_driver)
                    });
                    if let Err(errno) = done {
                        log::warn!("[netlink] {:?}: errno {}", message_type, errno);
                    }
                    push_ack(&mut buffer, header, reply_pid, done.err().unwrap_or(0));
                }
                NetlinkMessageType::GetNeigh => {
                    // The family asked for, when one is: the first byte
                    // behind the header.
                    let family = data.get(size_of::<NetlinkMessageHeader>()).copied();
                    let now = kernel_hal::timer::timer_now().as_millis() as u64;
                    let ifaces = ns_net_devices();
                    for (i, iface) in ifaces.iter().enumerate() {
                        for neighbour in iface.get_neighbours() {
                            let msg = neigh_dump_entry(
                                header.nlmsg_seq,
                                reply_pid,
                                (i + 1) as u32,
                                &neighbour,
                                now,
                            );
                            if family.is_none_or(|f| f == 0 || f == msg[16]) {
                                push_netlink_rx(&mut buffer, msg);
                            }
                        }
                    }
                }
                NetlinkMessageType::DelAddr => {
                    let errno = match parse_ifaddr_cidr(data) {
                        None => {
                            log::warn!("[netlink] DelAddr: unparsable request");
                            errno::EINVAL
                        }
                        Some((ifindex, cidr)) => {
                            match crate::net::iface_by_linux_ifindex(ifindex) {
                                Err(_) => {
                                    log::warn!("[netlink] DelAddr: unknown ifindex {}", ifindex);
                                    errno::ENODEV
                                }
                                Ok(iface) => {
                                    // Una link-local de IPv6 no se quita: la pila
                                    // la necesita y quitarla deja la interfaz sin
                                    // vecindad. Se contesta exito porque es una
                                    // negativa deliberada, no un fallo.
                                    let skip = matches!(
                                        cidr,
                                        zcore_drivers::wire::IpCidr::Ipv6(v6) if v6.address().is_link_local()
                                    );
                                    if skip {
                                        0
                                    } else if !iface.get_ip_address().contains(&cidr) {
                                        // `inet_rtm_deladdr` walks the card's
                                        // `ifa_list` and, when nothing matches
                                        // the address and its prefix, answers
                                        // `-EADDRNOTAVAIL` ("ipv4: Address not
                                        // found"); `inet6_addr_del` does the
                                        // same. Asked here and not left to the
                                        // driver, because the drivers answer
                                        // it differently (`InvalidParam`, or
                                        // `ip_cfg`'s quiet success), and
                                        // neither is what `ip addr del` and
                                        // the DHCP clients that take
                                        // EADDRNOTAVAIL as "already gone" are
                                        // told by Linux.
                                        log::warn!(
                                            "[netlink] DelAddr {}: not on {}",
                                            cidr,
                                            iface.get_ifname()
                                        );
                                        errno::EADDRNOTAVAIL
                                    } else {
                                        match iface.remove_ip_address(cidr) {
                                            Err(e) => {
                                                log::warn!(
                                                    "[netlink] DelAddr {} from {}: {:?}",
                                                    cidr,
                                                    iface.get_ifname(),
                                                    e
                                                );
                                                errno_del_driver(e)
                                            }
                                            Ok(()) => {
                                                info!(
                                                    "[netlink] DelAddr: removed {} from {} (ifindex {})",
                                                    cidr,
                                                    iface.get_ifname(),
                                                    ifindex
                                                );
                                                0
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    };
                    push_ack(&mut buffer, header, reply_pid, errno);
                }
                NetlinkMessageType::DelRoute => {
                    let errno = match parse_route_request(data) {
                        None => {
                            log::warn!("[netlink] DelRoute: unparsable request");
                            errno::EINVAL
                        }
                        Some((_rtm, dst_cidr, gw_ip, oif)) => {
                            let ifaces = ns_net_devices();
                            let iface = if oif != 0 {
                                crate::net::iface_by_linux_ifindex(oif).ok()
                            } else {
                                // `ip route del <dst>` no lleva RTA_OIF, y antes
                                // eso era un no-op con ACK de exito: la ruta
                                // seguia ahi y nadie se enteraba. La dueña es la
                                // interfaz que tiene esa ruta instalada.
                                ifaces
                                    .iter()
                                    .find(|i| i.get_routes().iter().any(|r| r.dst == dst_cidr))
                                    .cloned()
                            };
                            match iface {
                                None => {
                                    log::warn!(
                                        "[netlink] DelRoute: no iface holds {:?} (oif {})",
                                        dst_cidr,
                                        oif
                                    );
                                    // Lo que Linux contesta cuando la ruta a
                                    // borrar no existe, tambien con un
                                    // `RTA_OIF` de una tarjeta que no hay:
                                    // `rtm_to_fib_config` solo lo guarda, y
                                    // `fib_table_delete` no encuentra nada.
                                    errno::ESRCH
                                }
                                Some(iface) => match iface.del_route(dst_cidr, gw_ip) {
                                    Err(e) => {
                                        log::warn!(
                                            "[netlink] DelRoute {:?} from {}: {:?}",
                                            dst_cidr,
                                            iface.get_ifname(),
                                            e
                                        );
                                        errno_del_driver(e)
                                    }
                                    Ok(()) => {
                                        info!(
                                            "[netlink] DelRoute: removed {:?} gw={:?} from {}",
                                            dst_cidr,
                                            gw_ip,
                                            iface.get_ifname()
                                        );
                                        0
                                    }
                                },
                            }
                        }
                    };
                    push_ack(&mut buffer, header, reply_pid, errno);
                }
                NetlinkMessageType::Noop
                | NetlinkMessageType::Error
                | NetlinkMessageType::Done
                | NetlinkMessageType::Overrun => {
                    // A control message, not a request: `netlink_rcv_skb`
                    // (net/netlink/af_netlink.c) does `if (nlh->nlmsg_type <
                    // NLMSG_MIN_TYPE) goto ack;` with `err = 0`, so it is
                    // answered only when `NLM_F_ACK` asks, with an ACK of 0.
                    // Only a type rtnetlink does not know is EOPNOTSUPP.
                    push_ack(&mut buffer, header, reply_pid, 0);
                }
                NetlinkMessageType::Unknown(t) if t < 0x10 => {
                    // The rest of the types below `NLMSG_MIN_TYPE`, which
                    // `netlink_rcv_skb` skips the same way.
                    push_ack(&mut buffer, header, reply_pid, 0);
                }
                _ => {
                    // Unknown/unimplemented request: return NLMSG_ERROR with -EOPNOTSUPP.
                    // This is better than a silent NLMSG_DONE which confuses userland.
                    let err = NetlinkError {
                        error: -errno::EOPNOTSUPP,
                        msg: *header,
                    };
                    let mut msg = Vec::new();
                    let new_header = NetlinkMessageHeader {
                        nlmsg_len: 0,
                        nlmsg_type: NetlinkMessageType::Error.into(),
                        nlmsg_flags: NetlinkMessageFlags::MULTI,
                        nlmsg_seq: header.nlmsg_seq,
                        nlmsg_pid: reply_pid,
                    };
                    msg.push_ext(new_header);
                    msg.align4();
                    msg.push_ext(err);
                    msg.align4();
                    msg.set_ext(0, msg.len() as u32);
                    push_netlink_rx(&mut buffer, msg);
                }
            }
            let is_dump = matches!(
                message_type,
                NetlinkMessageType::GetLink
                    | NetlinkMessageType::GetAddr
                    | NetlinkMessageType::GetRoute
                    | NetlinkMessageType::GetNeigh
            );
            if is_dump {
                let mut msg = Vec::new();
                let new_header = NetlinkMessageHeader {
                    nlmsg_len: 0, // to be determined later
                    nlmsg_type: NetlinkMessageType::Done.into(),
                    nlmsg_flags: NetlinkMessageFlags::MULTI,
                    nlmsg_seq: header.nlmsg_seq,
                    nlmsg_pid: reply_pid,
                };
                msg.push_ext(new_header);
                msg.align4();
                msg.push_ext(0i32);
                msg.align4();
                msg.set_ext(0, msg.len() as u32);
                push_netlink_rx(&mut buffer, msg);
                info!(
                    "[netlink] write: pushed DONE, buffer len now {}",
                    buffer.len()
                );
            }
        }
        self.base.signal_set(Signal::READABLE);
        Ok(whole.len())
    }

    /// `netlink_connect`. Connecting to the kernel (port 0) is what a
    /// netlink socket's sends do anyway, so it succeeds and changes nothing;
    /// an address of another family is `EINVAL`. Another process's port is
    /// a destination this kernel cannot deliver to, so it stays refused
    /// (`EOPNOTSUPP`) rather than quietly sending to the kernel instead.
    async fn connect(&self, endpoint: Endpoint) -> SysResult {
        match endpoint {
            Endpoint::Netlink(nl) if nl.port_id == 0 => Ok(0),
            Endpoint::Netlink(_) => {
                warn!("[netlink] connect: to another process's port is not supported");
                Err(LxError::EOPNOTSUPP)
            }
            _ => Err(LxError::EINVAL),
        }
    }

    /// `netlink_connect` with `AF_UNSPEC`: back to the kernel, which is
    /// where this socket sends already.
    fn disconnect(&self) -> SysResult {
        Ok(0)
    }

    fn bind(&self, endpoint: Endpoint) -> SysResult {
        if let Endpoint::Netlink(mut netlink) = endpoint {
            if netlink.port_id == 0 {
                netlink.port_id = self.auto_port_id();
            }
            *self.local_endpoint.lock() = Some(netlink);
            Ok(0)
        } else {
            Err(LxError::EINVAL)
        }
    }

    fn listen(&self) -> SysResult {
        warn!("[netlink] listen: not supported on netlink sockets");
        Err(LxError::EOPNOTSUPP)
    }

    fn shutdown(&self, _howto: usize) -> SysResult {
        // Netlink has no half-close at all: `netlink_ops.shutdown` is
        // `sock_no_shutdown` (net/netlink/af_netlink.c), which answers
        // `-EOPNOTSUPP` whatever `how` is. `__sys_shutdown_sock` checks no
        // `how` of its own -- the `EINVAL` for a bad one is each protocol's
        // (`inet_shutdown`, `unix_shutdown`) -- so there is nothing to
        // check before refusing.
        Err(LxError::EOPNOTSUPP)
    }

    async fn accept(&self) -> LxResult<(Arc<dyn FileLike>, Endpoint)> {
        warn!("[netlink] accept: not supported on netlink sockets");
        Err(LxError::EOPNOTSUPP)
    }

    fn endpoint(&self) -> Option<Endpoint> {
        let groups = self
            .local_endpoint
            .lock()
            .as_ref()
            .map(|e| e.multicast_groups_mask)
            .unwrap_or(0);
        Some(Endpoint::Netlink(NetlinkEndpoint::new(
            self.local_port_id(),
            groups,
        )))
    }

    fn remote_endpoint(&self) -> Option<Endpoint> {
        // Netlink sockets are connectionless; no remote endpoint.
        None
    }

    fn socket_type(&self) -> Option<SocketType> {
        Some(self.sock_type)
    }

    fn so_domain(&self) -> Option<u32> {
        Some(crate::net::Domain::AF_NETLINK as u32)
    }

    fn so_protocol(&self) -> Option<u32> {
        // `NETLINK_GENERIC` (16) or `NETLINK_ROUTE` (0), as `socket` asked.
        Some(if self.generic { 16 } else { 0 })
    }

    fn take_msg_flags(&self) -> i32 {
        core::mem::replace(&mut *self.last_msg_flags.lock(), 0)
    }

    fn ioctl(&self, request: usize, arg1: usize, arg2: usize, arg3: usize) -> SysResult {
        crate::net::handle_net_ioctl(request, arg1, arg2, arg3, false)
    }

    fn poll(&self, _events: PollEvents) -> (bool, bool, bool) {
        let readable = !self.data.lock().is_empty();
        (readable, true, false)
    }
}

zircon_object::impl_kobject!(NetlinkSocketState);

#[async_trait]
impl FileLike for NetlinkSocketState {
    /// A socket reports `S_IFSOCK` to `fstat(2)`, as on Linux.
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
        // Sockets do not support positioned reads.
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

    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        let (read, write, error) = Socket::poll(self, events);
        Ok(PollStatus {
            read,
            write,
            error,
            hangup: false,
        })
    }

    fn ioctl(&self, request: usize, arg1: usize, arg2: usize, arg3: usize) -> LxResult<usize> {
        Socket::ioctl(self, request, arg1, arg2, arg3)
    }

    /// `FIONREAD`/`SIOCINQ`: size of the next queued netlink message (0 if empty).
    fn readable_bytes(&self) -> Option<usize> {
        Some(self.data.lock().first().map(|m| m.len()).unwrap_or(0))
    }

    fn as_socket(&self) -> LxResult<&dyn Socket> {
        Ok(self)
    }
}

/// Common structure:
/// | nlmsghdr | ifinfomsg/ifaddrmsg | rtattr | rtattr | rtattr | ... | rtattr
/// All aligned to 4 bytes boundary
#[repr(C)]
#[derive(Debug, Copy, Clone)]
struct NetlinkMessageHeader {
    nlmsg_len: u32,                   // length of message including header
    nlmsg_type: u16,                  // message content
    nlmsg_flags: NetlinkMessageFlags, // additional flags
    nlmsg_seq: u32,                   // sequence number
    nlmsg_pid: u32,                   // sending process port id
}

const _: () = {
    // Linux rtnetlink ABI sanity checks (x86_64): nlmsghdr is 16 bytes.
    assert!(size_of::<NetlinkMessageHeader>() == 16);
};

#[repr(C)]
#[derive(Debug, Copy, Clone)]
struct IfaceInfoMsg {
    // Matches Linux `struct ifinfomsg` layout.
    ifi_family: u8,
    ifi_pad: u8,
    ifi_type: u16,
    ifi_index: i32,
    ifi_flags: u32,
    ifi_change: u32,
}

const _: () = {
    // Linux `struct ifinfomsg` is 16 bytes.
    assert!(size_of::<IfaceInfoMsg>() == 16);
};

#[repr(C)]
#[derive(Debug, Copy, Clone)]
struct IfaceAddrMsg {
    ifa_family: u8,
    ifa_prefixlen: u8,
    ifa_flags: u8,
    ifa_scope: u8,
    ifa_index: u32,
}

const _: () = {
    // Linux `struct ifaddrmsg` is 8 bytes.
    assert!(size_of::<IfaceAddrMsg>() == 8);
};

#[repr(C)]
#[derive(Debug, Copy, Clone)]
struct RouteAttr {
    rta_len: u16,
    rta_type: u16,
}

const _: () = {
    // Linux `struct rtattr` is 4 bytes.
    assert!(size_of::<RouteAttr>() == 4);
};

bitflags! {
    struct NetlinkMessageFlags : u16 {
        const REQUEST = 0x01;
        const MULTI = 0x02;
        const ACK = 0x04;
        const ECHO = 0x08;
        const DUMP_INTR = 0x10;
        const DUMP_FILTERED = 0x20;
        // GET request
        const ROOT = 0x100;
        const MATCH = 0x200;
        const ATOMIC = 0x400;
        const DUMP = 0x100 | 0x200;
        // NEW request
        const REPLACE = 0x100;
        const EXCL = 0x200;
        const CREATE = 0x400;
        const APPEND = 0x800;
        // DELETE request
        const NONREC = 0x100;
        // ACK message
        const CAPPED = 0x100;
        const ACK_TLVS = 0x200;
    }
}

enum_with_unknown! {
    /// Netlink message types
    pub doc enum NetlinkMessageType(u16) {
        /// Nothing
        Noop = 1,
        /// Error
        Error = 2,
        /// End of a dump
        Done = 3,
        /// Data lost
        Overrun = 4,
        /// New link
        NewLink = 16,
        /// Delete link
        DelLink = 17,
        /// Get link
        GetLink = 18,
        /// Set link
        SetLink = 19,
        /// New addr
        NewAddr = 20,
        /// Delete addr
        DelAddr = 21,
        /// Get addr
        GetAddr = 22,
        /// New route
        NewRoute = 24,
        /// Delete route
        DelRoute = 25,
        /// Get route
        GetRoute = 26,
        /// New neighbour
        NewNeigh = 28,
        /// Delete neighbour
        DelNeigh = 29,
        /// Get neighbour
        GetNeigh = 30,
    }
}

enum_with_unknown! {
    /// Route Attr Types
    pub doc enum RouteAttrTypes(u16) {
        /// Unspecified
        Unspecified = 0,
        /// MAC Address
        Address = 1,
        /// Broadcast
        Broadcast = 2,
        /// Interface name
        Ifname = 3,
        /// MTU
        MTU = 4,
        /// Link
        Link = 5,
        /// Operational state (IF_OPER_*)
        OperState = 16,
    }
}

enum_with_unknown! {
    /// ifaddrmsg attribute types (IFA_*)
    pub doc enum IfAddrAttrTypes(u16) {
        /// Unspecified
        Unspecified = 0,
        /// IFA_ADDRESS
        Address = 1,
        /// IFA_LOCAL
        Local = 2,
        /// IFA_LABEL
        Label = 3,
        /// IFA_BROADCAST
        Broadcast = 4,
        /// IFA_FLAGS
        Flags = 8,
    }
}

fn push_rtattr_bytes(dst: &mut Vec<u8>, rta_type: u16, payload: &[u8]) {
    let attr = RouteAttr {
        rta_len: (payload.len() + size_of::<RouteAttr>()) as u16,
        rta_type,
    };
    dst.align4();
    dst.push_ext(attr);
    dst.extend_from_slice(payload);
}

fn push_rtattr_u32(dst: &mut Vec<u8>, rta_type: u16, v: u32) {
    push_rtattr_bytes(dst, rta_type, &v.to_ne_bytes());
}

const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;

#[repr(C)]
#[derive(Copy, Clone)]
struct RouteMsg {
    rtm_family: u8,
    rtm_dst_len: u8,
    rtm_src_len: u8,
    rtm_tos: u8,
    rtm_table: u8,
    rtm_protocol: u8,
    rtm_scope: u8,
    rtm_type: u8,
    rtm_flags: u32,
}

const _: () = {
    assert!(size_of::<RouteMsg>() == 12);
};

/// Build a CIDR from an address and the prefix length a netlink message
/// carried, or `None` when the two do not go together.
///
/// The prefix length arrives straight from a `sendmsg` on an `AF_NETLINK`
/// socket — `ifa_prefixlen` of `struct ifaddrmsg`, `rtm_dst_len` of
/// `struct rtmsg` — and smoltcp's `Ipv4Cidr::new`/`Ipv6Cidr::new` **panic**
/// when it is out of range (`["Prefix length should be <= 32"][..]` and
/// `assert!(prefix_len <= 128)`). Six call sites handed it over unchecked, so
/// one `RTM_NEWADDR` with `ifa_prefixlen = 33` — twelve bytes of attacker
/// data, no privilege needed to build the socket — took the kernel down.
///
/// Linux checks the same thing and answers `EINVAL` (`inet_rtm_newaddr`:
/// `ifa_prefixlen > 32`; `rtm_to_fib_config`: `fc_dst_len > 32`), which is
/// what the `None` here turns into.
/// Copy a fixed-size netlink struct out of a message at `off`, or `None` when
/// the message is not long enough to hold one.
///
/// Every one of these reads is from a `Vec<u8>` a process handed to
/// `sendmsg`, at an NLMSG_ALIGN(4) offset inside a buffer the allocator only
/// aligned to 1, so a `&NlStruct` pointed at it may be misaligned for its own
/// `u32` fields: undefined behaviour, and a fault on the architectures that
/// check alignment. The same read was written five times over, `read_unaligned`
/// in one of them and a plain reference in the other four — with the bound
/// check somewhere else, or missing. Here it is written once, and the bound
/// sits against the read it protects.
fn read_struct<T: Copy>(data: &[u8], off: usize) -> Option<T> {
    if data.len().checked_sub(off)? < size_of::<T>() {
        return None;
    }
    #[allow(unsafe_code)]
    Some(unsafe { core::ptr::read_unaligned(data[off..].as_ptr() as *const T) })
}

/// Walk the `rtattr` chain that follows the fixed body of a netlink message,
/// handing each attribute's type and payload to `f`.
///
/// Both request parsers carried their own copy of this loop, down to the same
/// comment — and it is four lines of arithmetic on numbers a process chose:
/// `rta_len` below the header names a payload of negative length, and past the
/// end names bytes the message does not have. Either one is a slice out of
/// bounds, which in a kernel is not an exception. Linux's `RTA_OK` checks the
/// same two bounds; this is the one place that does.
fn for_each_rtattr(data: &[u8], mut off: usize, mut f: impl FnMut(u16, &[u8])) {
    while let Some(rta) = read_struct::<RouteAttr>(data, off) {
        let rta_len = rta.rta_len as usize;
        // `read_struct` succeeded, so `off + 4 <= data.len()`.
        if rta_len < size_of::<RouteAttr>() || rta_len > data.len() - off {
            break;
        }
        f(
            rta.rta_type,
            &data[off + size_of::<RouteAttr>()..off + rta_len],
        );
        // The NEXT attribute starts at RTA_ALIGN(rta_len); the padding is
        // between attributes, never counted inside one.
        off += (rta_len + 3) & !3;
    }
}

fn cidr_from_parts(addr: IpAddress, prefix_len: u8) -> Option<IpCidr> {
    match addr {
        IpAddress::Ipv4(v4) if prefix_len <= 32 => Some(IpCidr::Ipv4(
            zcore_drivers::wire::Ipv4Cidr::new(v4, prefix_len),
        )),
        IpAddress::Ipv6(v6) if prefix_len <= 128 => Some(IpCidr::Ipv6(
            zcore_drivers::wire::Ipv6Cidr::new(v6, prefix_len),
        )),
        _ => None,
    }
}

/// `IFLA_ADDRESS`, `IFLA_IFNAME`, `IFLA_MTU`.
const IFLA_ADDRESS: u16 = 1;
const IFLA_IFNAME: u16 = 3;
const IFLA_MTU: u16 = 4;

/// The interface a link request names: by `ifi_index`, or by `IFLA_IFNAME`
/// when that is 0, among the caller's namespace's. The errno when there is
/// none.
fn find_link(data: &[u8]) -> Result<alloc::sync::Arc<dyn zcore_drivers::scheme::NetScheme>, i32> {
    let off = size_of::<NetlinkMessageHeader>();
    let msg: IfaceInfoMsg = read_struct(data, off).ok_or(errno::EINVAL)?;
    if msg.ifi_index > 0 {
        return crate::net::iface_by_linux_ifindex(msg.ifi_index as u32).map_err(|_| errno::ENODEV);
    }
    let name = link_name(data, off + size_of::<IfaceInfoMsg>()).ok_or(errno::ENODEV)?;
    crate::net::iface_by_name(&name).map_err(|_| errno::ENODEV)
}

/// The `IFLA_IFNAME` of the attributes from `off` on, if they have one.
fn link_name(data: &[u8], off: usize) -> Option<alloc::string::String> {
    let mut name: Option<alloc::string::String> = None;
    for_each_rtattr(data, off, |t, payload| {
        if t & NLA_TYPE_MASK == IFLA_IFNAME {
            let end = payload
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(payload.len());
            name = core::str::from_utf8(&payload[..end]).ok().map(Into::into);
        }
    });
    name
}

/// The interfaces the caller's network namespace has: every one of the
/// machine's in its own; `lo` and the cards moved there in another
/// ([`crate::net::netns`]).
fn ns_net_devices() -> Vec<Arc<dyn zcore_drivers::scheme::NetScheme>> {
    get_net_device()
}

/// `IFLA_LINK`, `IFLA_NET_NS_PID`, `IFLA_LINKINFO`, `IFLA_NET_NS_FD`.
const IFLA_NET_NS_PID: u16 = 19;
const IFLA_LINKINFO: u16 = 18;
const IFLA_NET_NS_FD: u16 = 28;
/// `IFLA_INFO_KIND`, `IFLA_INFO_DATA`, and `VETH_INFO_PEER` in the data.
const IFLA_INFO_KIND: u16 = 1;
const IFLA_INFO_DATA: u16 = 2;
const VETH_INFO_PEER: u16 = 1;
/// The bits of an attribute's type that are its type (`NLA_TYPE_MASK`):
/// a nested one may carry `NLA_F_NESTED`.
const NLA_TYPE_MASK: u16 = 0x3fff;

/// The namespace the attributes from `off` on move an interface to
/// (`rtnl_link_get_net`): `Ok(None)` when they name none, `Err` when the
/// one they name is not there.
fn link_target_ns(
    data: &[u8],
    off: usize,
) -> Result<Option<Arc<crate::net::netns::NetNamespace>>, i32> {
    let mut asked: Option<Result<Arc<crate::net::netns::NetNamespace>, i32>> = None;
    for_each_rtattr(data, off, |t, payload| {
        let word = payload
            .get(..4)
            .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]));
        match (t & NLA_TYPE_MASK, word) {
            (IFLA_NET_NS_FD, Some(fd)) => {
                asked = Some(crate::net::netns::from_fd(fd as i32).ok_or(errno::EINVAL))
            }
            (IFLA_NET_NS_PID, Some(pid)) => {
                asked = Some(crate::net::netns::of_pid(pid).ok_or(errno::ESRCH))
            }
            _ => {}
        }
    });
    asked.transpose()
}

/// `IFLA_LINKINFO`'s kind, and its data, when the attributes have one.
fn link_info(data: &[u8], off: usize) -> Option<(alloc::string::String, Vec<u8>)> {
    let mut info: Option<Vec<u8>> = None;
    for_each_rtattr(data, off, |t, payload| {
        if t & NLA_TYPE_MASK == IFLA_LINKINFO {
            info = Some(payload.to_vec());
        }
    });
    let info = info?;
    let (mut kind, mut more) = (None, Vec::new());
    for_each_rtattr(&info, 0, |t, payload| match t & NLA_TYPE_MASK {
        IFLA_INFO_KIND => {
            let end = payload
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(payload.len());
            kind = core::str::from_utf8(&payload[..end]).ok().map(Into::into);
        }
        IFLA_INFO_DATA => more = payload.to_vec(),
        _ => {}
    });
    Some((kind?, more))
}

/// `RTM_NEWLINK` with `NLM_F_CREATE` of a kind this kernel makes:
/// `veth` (`veth_newlink`), its peer named by `VETH_INFO_PEER`, which is an
/// `ifinfomsg` and attributes of its own. Both ends are made in the
/// caller's namespace, and then each goes where its attributes say.
fn new_link(data: &[u8], kind: &str, info: &[u8]) -> i32 {
    if kind != "veth" {
        return errno::EOPNOTSUPP;
    }
    let off = size_of::<NetlinkMessageHeader>() + size_of::<IfaceInfoMsg>();
    let mut peer: Option<Vec<u8>> = None;
    for_each_rtattr(info, 0, |t, payload| {
        if t & NLA_TYPE_MASK == VETH_INFO_PEER {
            peer = Some(payload.to_vec());
        }
    });
    let peer_attrs = size_of::<IfaceInfoMsg>();
    let peer_name = peer.as_deref().and_then(|p| link_name(p, peer_attrs));
    let (here, there) = match (
        link_target_ns(data, off),
        peer.as_deref()
            .map_or(Ok(None), |p| link_target_ns(p, peer_attrs)),
    ) {
        (Ok(here), Ok(there)) => (here, there),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    let ns = crate::net::netns::current().card_id();
    let to_here = here.as_ref().map_or(ns, |to| to.card_id());
    let to_there = there.as_ref().map_or(ns, |to| to.card_id());
    let name = link_name(data, off).unwrap_or_else(|| crate::net::veth::free_name(to_here, ""));
    // Not the same as the first, which may have been free a moment ago.
    let peer_name = peer_name.unwrap_or_else(|| crate::net::veth::free_name(to_there, &name));
    let (a, b) = match crate::net::veth::make_pair(&name, &peer_name, ns, to_here, to_there) {
        Ok(pair) => pair,
        Err(e) => return e,
    };
    for (end, to) in [(a, to_here), (b, to_there)] {
        if to != ns {
            let _ = zcore_drivers::scheme::NetScheme::set_netns(&*end, to);
        }
    }
    0
}

/// `RTM_NEWLINK` and `RTM_SETLINK` on an interface the machine has
/// (`do_setlink`): its flags (`IFF_UP`), its MTU and its hardware address.
/// A new link of a kind (`IFLA_LINKINFO`) is not something this kernel
/// makes (`EOPNOTSUPP`).
fn change_link(data: &[u8], header: &NetlinkMessageHeader, new: bool) -> i32 {
    let off = size_of::<NetlinkMessageHeader>();
    let Some(msg) = read_struct::<IfaceInfoMsg>(data, off) else {
        return errno::EINVAL;
    };
    let attrs = off + size_of::<IfaceInfoMsg>();
    let iface = match find_link(data) {
        Ok(iface) => iface,
        Err(e) if new && header.nlmsg_flags.contains(NetlinkMessageFlags::CREATE) => {
            let _ = e;
            return match link_info(data, attrs) {
                Some((kind, info)) => new_link(data, &kind, &info),
                None => errno::EOPNOTSUPP,
            };
        }
        Err(e) => return e,
    };
    if new
        && header.nlmsg_flags.contains(NetlinkMessageFlags::CREATE)
        && header.nlmsg_flags.contains(NetlinkMessageFlags::EXCL)
    {
        return errno::EEXIST;
    }
    // To another namespace (`do_setlink`'s `rtnl_link_get_net`): only a
    // card that can move.
    match link_target_ns(data, attrs) {
        Ok(Some(to)) => {
            if iface.is_loopback() {
                return errno::EINVAL;
            }
            // `__dev_change_net_namespace`: a name the namespace has.
            if iface.netns() != to.card_id()
                && crate::net::veth::taken(&iface.get_ifname(), to.card_id())
            {
                return errno::EEXIST;
            }
            if let Err(e) = iface.set_netns(to.card_id()) {
                return match e {
                    zcore_drivers::DeviceError::NotSupported => errno::EINVAL,
                    e => errno_del_driver(e),
                };
            }
            return 0;
        }
        Ok(None) => {}
        Err(e) => return e,
    }
    // The `lo` of a namespace of its own is only its `IFF_UP`.
    let ns = crate::net::netns::current();
    if !ns.is_initial() && iface.is_loopback() {
        if msg.ifi_flags != 0 || msg.ifi_change != 0 {
            let now = crate::net::iface_flags(&*iface, false);
            let wanted = if msg.ifi_change != 0 {
                (msg.ifi_flags & msg.ifi_change) | (now & !msg.ifi_change)
            } else {
                msg.ifi_flags
            };
            ns.set_lo_up(wanted & IFF_UP != 0);
        }
        return 0;
    }
    let mut mtu = None;
    let mut mac = None;
    let mut bad = false;
    for_each_rtattr(
        data,
        off + size_of::<IfaceInfoMsg>(),
        |t, payload| match t {
            IFLA_MTU => match payload.get(..4) {
                Some(b) => mtu = Some(u32::from_ne_bytes([b[0], b[1], b[2], b[3]])),
                None => bad = true,
            },
            IFLA_ADDRESS => match payload.get(..6) {
                Some(b) if payload.len() == 6 => {
                    let mut m = [0u8; 6];
                    m.copy_from_slice(b);
                    mac = Some(m);
                }
                _ => bad = true,
            },
            _ => {}
        },
    );
    if bad {
        return errno::EINVAL;
    }
    if let Some(mtu) = mtu {
        if mtu as usize != iface.get_mtu() {
            if let Err(e) = iface.set_mtu(mtu as usize) {
                return errno_del_driver(e);
            }
        }
    }
    if let Some(mac) = mac {
        if mac != *iface.get_mac().as_bytes() {
            if let Err(e) = iface.set_mac(mac) {
                return errno_del_driver(e);
            }
        }
    }
    if msg.ifi_flags != 0 || msg.ifi_change != 0 {
        let now = crate::net::iface_flags(&*iface, false);
        let wanted = if msg.ifi_change != 0 {
            (msg.ifi_flags & msg.ifi_change) | (now & !msg.ifi_change)
        } else {
            msg.ifi_flags
        };
        if (wanted ^ now) & IFF_UP != 0 {
            if let Err(e) = iface.set_up(wanted & IFF_UP != 0) {
                return errno_del_driver(e);
            }
        }
    }
    0
}

fn parse_ifaddr_cidr(data: &[u8]) -> Option<(u32, IpCidr)> {
    let ifa_off = size_of::<NetlinkMessageHeader>();
    let ifa: IfaceAddrMsg = read_struct(data, ifa_off)?;
    let mut ip_bytes: Option<Vec<u8>> = None;
    for_each_rtattr(
        data,
        ifa_off + size_of::<IfaceAddrMsg>(),
        |rta_type, payload| {
            let t = IfAddrAttrTypes::from(rta_type);
            if matches!(t, IfAddrAttrTypes::Local | IfAddrAttrTypes::Address)
                && (payload.len() == 4 || payload.len() == 16)
            {
                ip_bytes = Some(payload.to_vec());
            }
        },
    );
    let bytes = ip_bytes?;
    let (addr, whole) = if bytes.len() == 4 {
        let mut arr = [0u8; 4];
        arr.copy_from_slice(&bytes);
        (IpAddress::Ipv4(Ipv4Address::from_bytes(&arr)), 32)
    } else {
        let mut arr = [0u8; 16];
        arr.copy_from_slice(&bytes);
        (IpAddress::Ipv6(Ipv6Address::from_bytes(&arr)), 128)
    };
    let prefix = if ifa.ifa_prefixlen != 0 {
        ifa.ifa_prefixlen
    } else {
        whole
    };
    let cidr = cidr_from_parts(addr, prefix)?;
    Some((ifa.ifa_index, cidr))
}

/// Whether a request for a default route with no router (`on_link`) is
/// one to refuse because the card has a default route of that family
/// already: `NLM_F_EXCL` says so (`ip route add`), and without it
/// (`ip route replace`) the new one takes its place.
fn default_is_taken(
    flags: NetlinkMessageFlags,
    to: &IpCidr,
    on_link: bool,
    routes: &[RouteInfo],
) -> bool {
    let same = |have: &IpCidr| matches!(have, IpCidr::Ipv4(_)) == matches!(to, IpCidr::Ipv4(_));
    on_link
        && to.prefix_len() == 0
        && flags.contains(NetlinkMessageFlags::EXCL)
        && routes
            .iter()
            .any(|have| have.dst.prefix_len() == 0 && same(&have.dst))
}

fn parse_route_request(data: &[u8]) -> Option<(RouteMsg, IpCidr, Option<IpAddress>, u32)> {
    let rtm_off = size_of::<NetlinkMessageHeader>();
    let rtm: RouteMsg = read_struct(data, rtm_off)?;
    let mut dst_bytes: Option<Vec<u8>> = None;
    let mut gw_ip: Option<IpAddress> = None;
    let mut oif: u32 = 0;
    for_each_rtattr(
        data,
        rtm_off + size_of::<RouteMsg>(),
        |rta_type, payload| match rta_type {
            RTA_DST if payload.len() == 4 || payload.len() == 16 => {
                dst_bytes = Some(payload.to_vec());
            }
            RTA_GATEWAY if payload.len() == 4 => {
                let mut arr = [0u8; 4];
                arr.copy_from_slice(payload);
                gw_ip = Some(IpAddress::Ipv4(Ipv4Address::from_bytes(&arr)));
            }
            RTA_GATEWAY if payload.len() == 16 => {
                let mut arr = [0u8; 16];
                arr.copy_from_slice(payload);
                gw_ip = Some(IpAddress::Ipv6(Ipv6Address::from_bytes(&arr)));
            }
            RTA_OIF if payload.len() == 4 => {
                let mut arr = [0u8; 4];
                arr.copy_from_slice(payload);
                oif = u32::from_ne_bytes(arr);
            }
            _ => {}
        },
    );

    let dst_cidr = if let Some(bytes) = dst_bytes {
        let addr = if bytes.len() == 4 {
            let mut arr = [0u8; 4];
            arr.copy_from_slice(&bytes);
            IpAddress::Ipv4(Ipv4Address::from_bytes(&arr))
        } else {
            let mut arr = [0u8; 16];
            arr.copy_from_slice(&bytes);
            IpAddress::Ipv6(Ipv6Address::from_bytes(&arr))
        };
        cidr_from_parts(addr, rtm.rtm_dst_len)?
    } else if rtm.rtm_family as u16 == AddressFamily::Internet.into() {
        cidr_from_parts(IpAddress::v4(0, 0, 0, 0), rtm.rtm_dst_len)?
    } else if rtm.rtm_family as u16 == AddressFamily::Internet6.into() {
        cidr_from_parts(IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 0), rtm.rtm_dst_len)?
    } else {
        let gw = gw_ip?;
        match gw {
            IpAddress::Ipv4(_) => IpCidr::new(IpAddress::v4(0, 0, 0, 0), 0),
            IpAddress::Ipv6(_) => IpCidr::new(IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 0), 0),
            _ => return None,
        }
    };

    Some((rtm, dst_cidr, gw_ip, oif))
}

fn push_route_dump_entry(
    buffer: &mut Vec<Vec<u8>>,
    seq: u32,
    pid: u32,
    ifindex: u32,
    route: &RouteInfo,
) {
    let (family, dst_len, dst_bytes, scope) = match route.dst {
        IpCidr::Ipv4(cidr) => {
            let f: u16 = AddressFamily::Internet.into();
            (
                f as u8,
                cidr.prefix_len(),
                cidr.address().as_bytes().to_vec(),
                if route.gateway.is_some() { 0u8 } else { 253u8 },
            )
        }
        IpCidr::Ipv6(cidr) => {
            let f: u16 = AddressFamily::Internet6.into();
            (
                f as u8,
                cidr.prefix_len(),
                cidr.address().as_bytes().to_vec(),
                if route.gateway.is_some() { 0u8 } else { 253u8 },
            )
        }
        _ => return,
    };

    let mut msg = Vec::new();
    let new_header = NetlinkMessageHeader {
        nlmsg_len: 0,
        nlmsg_type: NetlinkMessageType::NewRoute.into(),
        nlmsg_flags: NetlinkMessageFlags::MULTI,
        nlmsg_seq: seq,
        nlmsg_pid: pid,
    };
    msg.push_ext(new_header);

    let rtm = RouteMsg {
        rtm_family: family,
        rtm_dst_len: dst_len,
        rtm_src_len: 0,
        rtm_tos: 0,
        rtm_table: 254,  // RT_TABLE_MAIN
        rtm_protocol: 4, // RTPROT_STATIC
        rtm_scope: scope,
        // RTN_UNICAST is 1, not 2 (2 is RTN_LOCAL). With 2, iproute2 rendered
        // every route as `local ...` and a default route as `local 0.0.0.0/0`
        // instead of `default`, so `grep default` and every "is there a default
        // route?" check (the udhcpc script, the desktop's route probe) missed a
        // route that was actually installed and working.
        rtm_type: 1, // RTN_UNICAST
        // No flags. The low bits of rtm_flags are the single-path nexthop flags
        // RTNH_F_DEAD (0x01) and RTNH_F_PERVASIVE (0x02); setting them made
        // iproute2 print "dead pervasive" on every route, marking a live route
        // dead. A normal installed route carries no flags here.
        rtm_flags: 0,
    };
    msg.align4();
    msg.push_ext(rtm);

    let mut attrs = Vec::new();
    // A default route (prefix 0) carries NO RTA_DST: iproute2 prints the literal
    // word "default" only when the destination attribute is absent and dst_len
    // is 0. Emitting RTA_DST=0.0.0.0 instead made it render "0.0.0.0/0", so
    // `ip route | grep default` (the udhcpc default-route probe, the desktop's
    // connectivity check) found nothing even though the route was installed.
    if dst_len != 0 {
        push_rtattr_bytes(&mut attrs, RTA_DST, &dst_bytes);
    }
    if let Some(gw) = route.gateway {
        push_rtattr_bytes(&mut attrs, RTA_GATEWAY, gw.as_bytes());
    }
    push_rtattr_u32(&mut attrs, RTA_OIF, ifindex);

    msg.align4();
    msg.append(&mut attrs);
    msg.align4();
    msg.set_ext(0, msg.len() as u32);
    push_netlink_rx(buffer, msg);
}

/// What a neighbour's message starts with (`struct ndmsg`).
#[repr(C)]
#[derive(Copy, Clone)]
struct NeighMsg {
    ndm_family: u8,
    ndm_pad1: u8,
    ndm_pad2: u16,
    ndm_ifindex: i32,
    ndm_state: u16,
    ndm_flags: u8,
    ndm_type: u8,
}

const _: () = {
    assert!(size_of::<NeighMsg>() == 12);
};

const NDA_DST: u16 = 1;
const NDA_LLADDR: u16 = 2;
/// Heard from not long ago, and known from before that.
const NUD_REACHABLE: u16 = 0x02;
const NUD_STALE: u16 = 0x04;
/// Written by hand: there until it is taken away.
const NUD_PERMANENT: u16 = 0x80;

/// What a `RTM_NEWNEIGH` or a `RTM_DELNEIGH` that asks says: its
/// `ndmsg`, the address (`NDA_DST`) and the hardware address
/// (`NDA_LLADDR`) when it has one. `None` when it is not whole or has no
/// address.
fn parse_neigh_request(data: &[u8]) -> Option<(NeighMsg, IpAddress, Option<[u8; 6]>)> {
    let off = size_of::<NetlinkMessageHeader>();
    let ndm: NeighMsg = read_struct(data, off)?;
    let (mut address, mut hardware) = (None, None);
    for_each_rtattr(
        data,
        off + size_of::<NeighMsg>(),
        |kind, payload| match kind {
            NDA_DST if payload.len() == 4 => {
                address = Some(IpAddress::Ipv4(Ipv4Address::from_bytes(payload)));
            }
            NDA_DST if payload.len() == 16 => {
                address = Some(IpAddress::Ipv6(Ipv6Address::from_bytes(payload)));
            }
            NDA_LLADDR if payload.len() == 6 => {
                let mut at = [0u8; 6];
                at.copy_from_slice(payload);
                hardware = Some(at);
            }
            _ => {}
        },
    );
    Some((ndm, address?, hardware))
}

/// What is to be done for a request about a neighbour of a card that
/// has met `known`: the hardware address to write for it by hand, or
/// none to forget it; or the errno Linux answers (`neigh_add`,
/// `neigh_delete`).
///
/// A new one (`new`) needs a hardware address and is written to stay
/// (`NUD_PERMANENT`, which is what `ip neigh add` says when it is told
/// nothing): one that grows old is the stack's to learn, not anyone's to
/// write. `NLM_F_EXCL` refuses one that is known, and without
/// `NLM_F_CREATE` only a known one is changed.
fn neigh_request(
    new: bool,
    flags: NetlinkMessageFlags,
    ndm: &NeighMsg,
    address: IpAddress,
    hardware: Option<[u8; 6]>,
    known: &[zcore_drivers::scheme::NeighbourInfo],
) -> Result<Option<[u8; 6]>, i32> {
    let family: u16 = match address {
        IpAddress::Ipv4(_) => AddressFamily::Internet.into(),
        _ => AddressFamily::Internet6.into(),
    };
    if ndm.ndm_family as u16 != family {
        return Err(errno::EINVAL);
    }
    let is_known = known.iter().any(|n| n.address == address);
    if !new {
        return if is_known {
            Ok(None)
        } else {
            Err(errno::ENOENT)
        };
    }
    let hardware = hardware.ok_or(errno::EINVAL)?;
    if ndm.ndm_state & NUD_PERMANENT == 0 {
        return Err(errno::EOPNOTSUPP);
    }
    if is_known && flags.contains(NetlinkMessageFlags::EXCL) {
        return Err(errno::EEXIST);
    }
    if !is_known && !flags.contains(NetlinkMessageFlags::CREATE) {
        return Err(errno::ENOENT);
    }
    Ok(Some(hardware))
}

/// The `RTM_NEWNEIGH` that says `neighbour` of the interface `ifindex`
/// in a dump, at `now` milliseconds since boot: reachable until its
/// time is up, stale after.
fn neigh_dump_entry(
    seq: u32,
    pid: u32,
    ifindex: u32,
    neighbour: &zcore_drivers::scheme::NeighbourInfo,
    now: u64,
) -> Vec<u8> {
    let family: u16 = match neighbour.address {
        IpAddress::Ipv4(_) => AddressFamily::Internet.into(),
        _ => AddressFamily::Internet6.into(),
    };
    let mut msg = Vec::new();
    msg.push_ext(NetlinkMessageHeader {
        nlmsg_len: 0,
        nlmsg_type: NetlinkMessageType::NewNeigh.into(),
        nlmsg_flags: NetlinkMessageFlags::MULTI,
        nlmsg_seq: seq,
        nlmsg_pid: pid,
    });
    msg.push_ext(NeighMsg {
        ndm_family: family as u8,
        ndm_pad1: 0,
        ndm_pad2: 0,
        ndm_ifindex: ifindex as i32,
        ndm_state: if neighbour.fixed() {
            NUD_PERMANENT
        } else if now < neighbour.until_ms {
            NUD_REACHABLE
        } else {
            NUD_STALE
        },
        ndm_flags: 0,
        ndm_type: 1, // RTN_UNICAST
    });
    let mut attrs = Vec::new();
    push_rtattr_bytes(&mut attrs, NDA_DST, neighbour.address.as_bytes());
    push_rtattr_bytes(&mut attrs, NDA_LLADDR, &neighbour.hardware);
    msg.align4();
    msg.append(&mut attrs);
    msg.align4();
    msg.set_ext(0, msg.len() as u32);
    msg
}

/// La interfaz por la que instalar una ruta cuya peticion trae pasarela pero
/// no `RTA_OIF`: la primera que tenga una direccion de la familia de la
/// pasarela.
fn iface_de_la_pasarela(gw: &IpAddress) -> Option<Arc<dyn zcore_drivers::scheme::NetScheme>> {
    ns_net_devices().into_iter().find(|i| {
        i.get_ip_address().iter().any(|a| {
            matches!((a, gw), (IpCidr::Ipv4(_), IpAddress::Ipv4(_)))
                || matches!((a, gw), (IpCidr::Ipv6(_), IpAddress::Ipv6(_)))
        })
    })
}

/// Contesta a una peticion de escritura con su `NLMSG_ERROR`: `errno == 0` es
/// el ACK de exito, y cualquier otro valor es el fallo de verdad.
///
/// El ACK de exito sale SOLO si la peticion lo pidio con `NLM_F_ACK`, que es
/// lo que hace Linux. **Un fallo sale siempre**, con `NLM_F_ACK` o sin el:
/// Linux tampoco se lo calla, y callarselo es justo lo que hacia que
/// `ip addr add` dijera que todo fue bien y el sintoma apareciera despues y en
/// otro sitio (sin direccion en la interfaz, o sin ruta por defecto).
///
/// Acking unconditionally is what broke `ip addr flush`. busybox's
/// `rtnl_send_check` writes the batch of RTM_DELADDR messages, peeks the
/// socket, and treats ANY `NLMSG_ERROR` it finds as a failure — it never
/// inspects `error`, so a success ACK is indistinguishable from a real one:
///
/// ```text
/// if (h->nlmsg_type == NLMSG_ERROR) { errno = -err->error; return -1; }
/// ```
///
/// Its flush messages carry NLM_F_REQUEST only, so on Linux nothing comes back,
/// the peek returns EAGAIN, and the flush succeeds. Here every one of them got
/// an ACK, the peek found NLMSG_ERROR, and `ip` printed
/// "can't send flush request" — leaving a stale 0.0.0.0/0 beside each real
/// address.
///
/// `ip addr add` and `ip route add|del` go through `rtnl_talk`, which DOES set
/// NLM_F_ACK and waits for the reply, so they keep their ACK and keep working.
/// Y ese mismo `rtnl_send_check` es lo que hace que un fallo sin `NLM_F_ACK`
/// llegue: trata cualquier `NLMSG_ERROR` como un fallo, que es lo que es.
fn push_ack(buffer: &mut Vec<Vec<u8>>, req: &NetlinkMessageHeader, nl_pid: u32, errno: i32) {
    if errno == 0 && !req.nlmsg_flags.contains(NetlinkMessageFlags::ACK) {
        info!(
            "[netlink] no ACK requested (flags={:#x}, seq={}); staying silent like Linux",
            req.nlmsg_flags.bits(),
            req.nlmsg_seq
        );
        return;
    }
    let err = NetlinkError {
        error: -errno,
        msg: *req,
    };
    let mut msg = Vec::new();
    let ack = NetlinkMessageHeader {
        nlmsg_len: 0,
        nlmsg_type: NetlinkMessageType::Error.into(),
        nlmsg_flags: NetlinkMessageFlags::empty(),
        nlmsg_seq: req.nlmsg_seq,
        nlmsg_pid: nl_pid,
    };
    msg.push_ext(ack);
    msg.push_ext(err);
    msg.align4();
    msg.set_ext(0, msg.len() as u32);
    info!(
        "[netlink] push_ack: seq={}, len={}, errno={}",
        req.nlmsg_seq,
        msg.len(),
        errno
    );
    push_netlink_rx(buffer, msg);
}

fn ipv4_broadcast(
    addr: zcore_drivers::wire::Ipv4Address,
    prefix_len: u8,
) -> zcore_drivers::wire::Ipv4Address {
    let ip = u32::from_be_bytes(addr.0);
    // Both ends are shifts a `u32` cannot take: `<< 32` for a /0, and a shift
    // count that wraps below zero for anything past /32. The first is the
    // `prefix_len == 0` arm; the clamp is the second. `/32` is not a special
    // case -- it shifts by 0 and its broadcast is the address itself.
    let mask = if prefix_len == 0 {
        0
    } else {
        u32::MAX << (32 - prefix_len.min(32) as u32)
    };
    let bcast = ip | (!mask);
    zcore_drivers::wire::Ipv4Address::from_bytes(&bcast.to_be_bytes())
}

trait VecExt {
    fn align4(&mut self);
    fn push_ext<T: Sized>(&mut self, data: T);
    fn set_ext<T: Sized>(&mut self, offset: usize, data: T);
}

impl VecExt for Vec<u8> {
    fn align4(&mut self) {
        let len = (self.len() + 3) & !3;
        if len > self.len() {
            self.resize(len, 0);
        }
    }

    fn push_ext<T: Sized>(&mut self, data: T) {
        #[allow(unsafe_code)]
        let bytes =
            unsafe { slice::from_raw_parts(&data as *const T as *const u8, size_of::<T>()) };
        for byte in bytes {
            self.push(*byte);
        }
    }

    fn set_ext<T: Sized>(&mut self, offset: usize, data: T) {
        if self.len() < offset + size_of::<T>() {
            self.resize(offset + size_of::<T>(), 0);
        }
        #[allow(unsafe_code)]
        let bytes =
            unsafe { slice::from_raw_parts(&data as *const T as *const u8, size_of::<T>()) };
        self[offset..(bytes.len() + offset)].copy_from_slice(bytes);
    }
}

#[cfg(test)]
mod netlink_tests {
    //! Host tests for what a process is allowed to send down an `AF_NETLINK`
    //! socket, and for what comes back.
    //!
    //! This is `ip`, `udhcpc`, `getifaddrs()` and every "am I online?" probe
    //! on the box, and the whole surface is length fields and prefix lengths
    //! copied out of a buffer userspace wrote. None of it needs an interface
    //! or the network stack: the parsers take a `&[u8]`, and the builders
    //! hand back a `Vec<u8>`, so a request can be built here and walked back
    //! the way `iproute2` walks it.

    use super::*;

    // Edicion 2018: `TryInto` no esta en el preludio.
    use core::convert::TryInto;

    const NLMSG_HDR: usize = size_of::<NetlinkMessageHeader>();
    const IFA_LOCAL: u16 = 2;
    const IFA_ADDRESS: u16 = 1;

    /// A `nlmsghdr` with its length filled in by the caller's buffer, the way
    /// `libnetlink` writes one.
    fn header(msg_type: u16) -> NetlinkMessageHeader {
        NetlinkMessageHeader {
            nlmsg_len: 0,
            nlmsg_type: msg_type,
            nlmsg_flags: NetlinkMessageFlags::REQUEST,
            nlmsg_seq: 7,
            nlmsg_pid: 0,
        }
    }

    /// `ip addr add <addr>/<prefix> dev <ifindex>`, as it reaches the kernel.
    fn newaddr_request(ifindex: u32, prefixlen: u8, attr_type: u16, addr: &[u8]) -> Vec<u8> {
        let mut msg = Vec::new();
        msg.push_ext(header(NetlinkMessageType::NewAddr.into()));
        msg.push_ext(IfaceAddrMsg {
            ifa_family: if addr.len() == 4 { 2 } else { 10 },
            ifa_prefixlen: prefixlen,
            ifa_flags: 0,
            ifa_scope: 0,
            ifa_index: ifindex,
        });
        let mut attrs = Vec::new();
        push_rtattr_bytes(&mut attrs, attr_type, addr);
        msg.append(&mut attrs);
        msg.align4();
        msg.set_ext(0, msg.len() as u32);
        msg
    }

    /// `ip route add <dst>/<len> via <gw> dev <oif>`.
    fn newroute_request(dst_len: u8, dst: Option<&[u8]>, gw: Option<&[u8]>, oif: u32) -> Vec<u8> {
        let mut msg = Vec::new();
        msg.push_ext(header(NetlinkMessageType::NewRoute.into()));
        msg.push_ext(RouteMsg {
            rtm_family: if dst.map(|d| d.len()) == Some(16) {
                10
            } else {
                2
            },
            rtm_dst_len: dst_len,
            rtm_src_len: 0,
            rtm_tos: 0,
            rtm_table: 254,
            rtm_protocol: 4,
            rtm_scope: 0,
            rtm_type: 1,
            rtm_flags: 0,
        });
        let mut attrs = Vec::new();
        if let Some(d) = dst {
            push_rtattr_bytes(&mut attrs, RTA_DST, d);
        }
        if let Some(g) = gw {
            push_rtattr_bytes(&mut attrs, RTA_GATEWAY, g);
        }
        if oif != 0 {
            push_rtattr_u32(&mut attrs, RTA_OIF, oif);
        }
        msg.align4();
        msg.append(&mut attrs);
        msg.align4();
        msg.set_ext(0, msg.len() as u32);
        msg
    }

    // ---- the prefix length that took the kernel down ---------------------

    /// The panic. `ifa_prefixlen`/`rtm_dst_len` are one byte of the buffer a
    /// process hands to `sendmsg`, and smoltcp's `Ipv4Cidr::new` does not
    /// return an error for an impossible prefix — it indexes a one-element
    /// array and brings the machine down. Linux answers `EINVAL`.
    #[test]
    fn a_prefix_longer_than_the_address_is_refused_not_fatal() {
        for bad in [33u8, 64, 128, 255] {
            assert_eq!(cidr_from_parts(IpAddress::v4(10, 0, 0, 1), bad), None);
        }
        for bad in [129u8, 200, 255] {
            assert_eq!(
                cidr_from_parts(IpAddress::v6(0xfe80, 0, 0, 0, 0, 0, 0, 1), bad),
                None
            );
        }
    }

    #[test]
    fn every_prefix_an_address_can_carry_is_accepted() {
        for good in [0u8, 1, 8, 24, 31, 32] {
            assert!(cidr_from_parts(IpAddress::v4(10, 0, 0, 1), good).is_some());
        }
        for good in [0u8, 64, 127, 128] {
            assert!(cidr_from_parts(IpAddress::v6(0xfe80, 0, 0, 0, 0, 0, 0, 1), good).is_some());
        }
    }

    /// The bound belongs to the address family, not to the message: a v4
    /// address with a /64 is the v6 bound leaking onto a v4 address.
    #[test]
    fn the_bound_is_the_one_of_the_address_family() {
        assert!(cidr_from_parts(IpAddress::v4(10, 0, 0, 1), 64).is_none());
        assert!(cidr_from_parts(IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1), 64).is_some());
    }

    /// The same byte reaches the kernel through `RTM_NEWADDR` and through
    /// `RTM_NEWROUTE`; both used to hand it over unchecked.
    #[test]
    fn an_address_message_with_an_impossible_prefix_is_dropped() {
        let msg = newaddr_request(2, 33, IFA_LOCAL, &[10, 0, 0, 5]);
        assert_eq!(parse_ifaddr_cidr(&msg), None);
    }

    /// An `RTA_DST` whose payload is neither four bytes nor sixteen is not a
    /// destination, and must not be taken for one: the copy that follows is
    /// into a fixed `[u8; 16]`, and `copy_from_slice` of seventeen bytes
    /// into it **panics** -- the kernel down from an attribute a process
    /// wrote, which is the shape every bound in this module exists for.
    ///
    /// The route is then the one the rest of the message names, as Linux
    /// takes it: a default route through the gateway.
    #[test]
    fn a_destination_that_is_not_an_address_long_is_not_a_destination() {
        for len in [1usize, 3, 5, 15, 17, 20, 32] {
            let bytes = alloc::vec![7u8; len];
            let msg = newroute_request(0, Some(&bytes), Some(&[10, 0, 0, 1]), 2);
            let (_, dst, gw, oif) =
                parse_route_request(&msg).unwrap_or_else(|| panic!("len {}", len));
            assert_eq!(
                dst,
                IpCidr::new(IpAddress::v4(0, 0, 0, 0), 0),
                "len {}: the attribute is ignored, not read as an address",
                len
            );
            assert_eq!(gw, Some(IpAddress::v4(10, 0, 0, 1)), "len {}", len);
            assert_eq!(oif, 2, "len {}", len);
        }
        // And the two lengths that ARE an address still are.
        let msg = newroute_request(24, Some(&[192, 168, 1, 0]), None, 2);
        let (_, dst, _, _) = parse_route_request(&msg).expect("a v4 destination");
        assert_eq!(dst, IpCidr::new(IpAddress::v4(192, 168, 1, 0), 24));
    }

    #[test]
    fn a_route_message_with_an_impossible_prefix_is_dropped() {
        let msg = newroute_request(33, Some(&[10, 0, 0, 0]), None, 2);
        assert!(parse_route_request(&msg).is_none());
        // Also on the branch that carries no destination at all.
        let msg = newroute_request(99, None, Some(&[192, 168, 1, 1]), 2);
        assert!(parse_route_request(&msg).is_none());
    }

    // ---- what a well-formed request parses to ----------------------------

    #[test]
    fn an_address_request_round_trips_through_the_attribute_walk() {
        let msg = newaddr_request(3, 24, IFA_LOCAL, &[192, 168, 1, 50]);
        let (ifindex, cidr) = parse_ifaddr_cidr(&msg).unwrap();
        assert_eq!(ifindex, 3);
        assert_eq!(
            cidr,
            IpCidr::Ipv4(zcore_drivers::wire::Ipv4Cidr::new(
                Ipv4Address::new(192, 168, 1, 50),
                24
            ))
        );
    }

    /// `IFA_ADDRESS` and `IFA_LOCAL` both name the address; `ip` sends one or
    /// the other depending on the interface.
    #[test]
    fn either_address_attribute_is_accepted() {
        let a = parse_ifaddr_cidr(&newaddr_request(1, 24, IFA_ADDRESS, &[10, 1, 2, 3]));
        let b = parse_ifaddr_cidr(&newaddr_request(1, 24, IFA_LOCAL, &[10, 1, 2, 3]));
        assert!(a.is_some());
        assert_eq!(a, b);
    }

    #[test]
    fn an_ipv6_address_request_parses_as_ipv6() {
        let addr = [0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1u8];
        let (ifindex, cidr) = parse_ifaddr_cidr(&newaddr_request(4, 64, IFA_LOCAL, &addr)).unwrap();
        assert_eq!(ifindex, 4);
        assert!(matches!(cidr, IpCidr::Ipv6(v6) if v6.prefix_len() == 64));
    }

    /// A message with no address attribute names no address, so there is
    /// nothing to add or remove.
    #[test]
    fn an_address_request_with_no_address_is_dropped() {
        let mut msg = Vec::new();
        msg.push_ext(header(NetlinkMessageType::NewAddr.into()));
        msg.push_ext(IfaceAddrMsg {
            ifa_family: 2,
            ifa_prefixlen: 24,
            ifa_flags: 0,
            ifa_scope: 0,
            ifa_index: 1,
        });
        msg.set_ext(0, msg.len() as u32);
        assert_eq!(parse_ifaddr_cidr(&msg), None);
    }

    /// Truncated before the `ifaddrmsg` even starts.
    #[test]
    fn a_message_too_short_to_hold_its_own_body_is_dropped() {
        let short = alloc::vec![0u8; NLMSG_HDR + 4];
        assert_eq!(parse_ifaddr_cidr(&short), None);
        assert!(parse_route_request(&short).is_none());
    }

    #[test]
    fn a_route_request_carries_its_destination_gateway_and_interface() {
        let msg = newroute_request(24, Some(&[10, 9, 0, 0]), Some(&[10, 9, 0, 1]), 7);
        let (rtm, dst, gw, oif) = parse_route_request(&msg).unwrap();
        assert_eq!(rtm.rtm_dst_len, 24);
        assert_eq!(
            dst,
            IpCidr::Ipv4(zcore_drivers::wire::Ipv4Cidr::new(
                Ipv4Address::new(10, 9, 0, 0),
                24
            ))
        );
        assert_eq!(gw, Some(IpAddress::Ipv4(Ipv4Address::new(10, 9, 0, 1))));
        assert_eq!(oif, 7);
    }

    /// The default route: no `RTA_DST` and a zero prefix. This is the shape
    /// `udhcpc` installs, and the one whose rendering has already gone wrong
    /// twice.
    #[test]
    fn a_default_route_has_no_destination_attribute() {
        let msg = newroute_request(0, None, Some(&[192, 168, 1, 1]), 2);
        let (_rtm, dst, gw, oif) = parse_route_request(&msg).unwrap();
        assert_eq!(dst.prefix_len(), 0);
        assert_eq!(gw, Some(IpAddress::Ipv4(Ipv4Address::new(192, 168, 1, 1))));
        assert_eq!(oif, 2);
    }

    // ---- the attribute walk itself ---------------------------------------

    /// `rta_len` is attacker-controlled. Below the header it names a negative
    /// payload, and past the end it names bytes the message does not have;
    /// either one used to be a slice out of bounds, which in a kernel is not
    /// an exception.
    #[test]
    fn an_attribute_length_out_of_range_stops_the_walk() {
        for bad in [0u16, 1, 3, 0xffff] {
            let mut msg = newaddr_request(1, 24, IFA_LOCAL, &[10, 0, 0, 1]);
            // Overwrite the attribute header's length, which sits right after
            // the fixed part of the message.
            let at = NLMSG_HDR + size_of::<IfaceAddrMsg>();
            msg[at..at + 2].copy_from_slice(&bad.to_ne_bytes());
            assert_eq!(parse_ifaddr_cidr(&msg), None, "rta_len {}", bad);
        }
    }

    /// An attribute whose payload is not an address is not an address. A
    /// 5-byte `IFA_LOCAL` would otherwise be copied into a 4- or 16-byte
    /// array.
    #[test]
    fn an_address_attribute_of_the_wrong_width_is_ignored() {
        for width in [0usize, 1, 3, 5, 8, 15, 17] {
            let payload = alloc::vec![1u8; width];
            let msg = newaddr_request(1, 24, IFA_LOCAL, &payload);
            assert_eq!(parse_ifaddr_cidr(&msg), None, "payload of {} bytes", width);
        }
    }

    /// The walk advances by `RTA_ALIGN(rta_len)`, so an attribute with an odd
    /// payload does not push the next one off its alignment. A route message
    /// carries three attributes in a row, and the gateway is behind the
    /// destination.
    #[test]
    fn an_attribute_is_found_behind_one_of_odd_length() {
        let mut msg = Vec::new();
        msg.push_ext(header(NetlinkMessageType::NewRoute.into()));
        msg.push_ext(RouteMsg {
            rtm_family: 2,
            rtm_dst_len: 24,
            rtm_src_len: 0,
            rtm_tos: 0,
            rtm_table: 254,
            rtm_protocol: 4,
            rtm_scope: 0,
            rtm_type: 1,
            rtm_flags: 0,
        });
        let mut attrs = Vec::new();
        // RTA_PRIORITY-ish filler of 3 bytes: not a multiple of 4.
        push_rtattr_bytes(&mut attrs, 6, &[1, 2, 3]);
        push_rtattr_bytes(&mut attrs, RTA_DST, &[10, 9, 0, 0]);
        push_rtattr_u32(&mut attrs, RTA_OIF, 9);
        msg.append(&mut attrs);
        msg.align4();
        msg.set_ext(0, msg.len() as u32);
        let (_rtm, dst, _gw, oif) = parse_route_request(&msg).unwrap();
        assert_eq!(
            dst.address(),
            IpAddress::Ipv4(Ipv4Address::new(10, 9, 0, 0))
        );
        assert_eq!(oif, 9);
    }

    /// The message sits at an NLMSG_ALIGN(4) offset inside a byte buffer the
    /// allocator only aligned to 1, so its `u32` fields can land anywhere.
    /// Taking a `&struct` to that was undefined behaviour and a fault on the
    /// architectures that check.
    #[test]
    fn a_message_at_an_odd_address_parses_the_same() {
        let msg = newaddr_request(3, 24, IFA_LOCAL, &[192, 168, 1, 50]);
        let want = parse_ifaddr_cidr(&msg);
        assert!(want.is_some());
        for skew in 1..4usize {
            let mut skewed = alloc::vec![0u8; skew];
            skewed.extend_from_slice(&msg);
            assert_eq!(parse_ifaddr_cidr(&skewed[skew..]), want, "skew {}", skew);
        }
    }

    // ---- what the builders write -----------------------------------------

    /// `rta_len` counts the header and the payload and is NOT rounded up: the
    /// padding is between attributes, not inside one. Written by
    /// `push_rtattr_bytes` and read by the two walks above — nothing else
    /// keeps the two in step, so the round trip is the test that matters.
    #[test]
    fn an_attribute_declares_its_header_plus_its_payload() {
        let mut attrs = Vec::new();
        push_rtattr_bytes(&mut attrs, RTA_DST, &[1, 2, 3, 4]);
        assert_eq!(u16::from_ne_bytes([attrs[0], attrs[1]]), 8);
        assert_eq!(u16::from_ne_bytes([attrs[2], attrs[3]]), RTA_DST);
        assert_eq!(&attrs[4..8], &[1, 2, 3, 4]);

        let mut odd = Vec::new();
        push_rtattr_bytes(&mut odd, 6, &[9, 9, 9]);
        assert_eq!(u16::from_ne_bytes([odd[0], odd[1]]), 7);
        // No padding of its own: the next attribute aligns before writing.
        assert_eq!(odd.len(), 7);
        push_rtattr_bytes(&mut odd, RTA_OIF, &[0, 0, 0, 0]);
        assert_eq!(odd.len(), 8 + 8);
    }

    #[test]
    fn a_second_default_route_is_refused_to_add_and_taken_to_replace() {
        let all = IpCidr::new(IpAddress::v4(0, 0, 0, 0), 0);
        let all6 = IpCidr::new(IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 0), 0);
        let net = IpCidr::new(IpAddress::v4(192, 0, 2, 0), 24);
        let through = |dst, gateway| RouteInfo { dst, gateway };
        let gateway = [through(all, Some(IpAddress::v4(10, 0, 2, 2)))];
        let on_link = [through(net, None), through(all, None)];
        let add = NetlinkMessageFlags::REQUEST | NetlinkMessageFlags::EXCL;
        let replace = NetlinkMessageFlags::REQUEST;
        for have in [&gateway[..], &on_link[..]] {
            assert!(default_is_taken(add, &all, true, have));
            assert!(!default_is_taken(replace, &all, true, have));
            // One through a router, to a network, or of the other family
            // is not this question.
            assert!(!default_is_taken(add, &all, false, have));
            assert!(!default_is_taken(add, &net, true, have));
            assert!(!default_is_taken(add, &all6, true, have));
        }
        assert!(!default_is_taken(add, &all, true, &on_link[..1]));
    }

    #[test]
    fn a_neighbour_is_written_or_forgotten_as_the_request_and_its_flags_say() {
        use zcore_drivers::scheme::NeighbourInfo;
        const MAC: [u8; 6] = [2, 0, 0, 0, 0, 0x77];
        let who = IpAddress::Ipv4(Ipv4Address::new(10, 0, 2, 77));
        // `ip neigh add 10.0.2.77 lladdr 02:00:00:00:00:77 dev eth0`, as
        // it is on the wire.
        let mut data = alloc::vec![0u8; 16];
        data.push_ext(NeighMsg {
            ndm_family: 2,
            ndm_pad1: 0,
            ndm_pad2: 0,
            ndm_ifindex: 2,
            ndm_state: NUD_PERMANENT,
            ndm_flags: 0,
            ndm_type: 0,
        });
        push_rtattr_bytes(&mut data, NDA_DST, &[10, 0, 2, 77]);
        push_rtattr_bytes(&mut data, NDA_LLADDR, &MAC);
        let (ndm, address, hardware) = parse_neigh_request(&data).unwrap();
        assert_eq!((ndm.ndm_ifindex, address, hardware), (2, who, Some(MAC)));
        // With no address it asks nothing.
        assert!(parse_neigh_request(&data[..28]).is_none());

        let create = NetlinkMessageFlags::REQUEST | NetlinkMessageFlags::CREATE;
        let add = create | NetlinkMessageFlags::EXCL;
        let replace = create | NetlinkMessageFlags::REPLACE;
        let change = NetlinkMessageFlags::REQUEST | NetlinkMessageFlags::REPLACE;
        let met = [NeighbourInfo {
            address: who,
            hardware: [0x52, 0x55, 10, 0, 2, 2],
            until_ms: 5_000,
        }];
        let ask = |new, flags, hardware, known: &[NeighbourInfo]| {
            neigh_request(new, flags, &ndm, who, hardware, known)
        };
        // add: only one that is not known; replace: either; change: only
        // one that is.
        assert_eq!(ask(true, add, Some(MAC), &[]), Ok(Some(MAC)));
        assert_eq!(ask(true, add, Some(MAC), &met), Err(errno::EEXIST));
        assert_eq!(ask(true, replace, Some(MAC), &met), Ok(Some(MAC)));
        assert_eq!(ask(true, replace, Some(MAC), &[]), Ok(Some(MAC)));
        assert_eq!(ask(true, change, Some(MAC), &met), Ok(Some(MAC)));
        assert_eq!(ask(true, change, Some(MAC), &[]), Err(errno::ENOENT));
        // Without where it is, nothing to write.
        assert_eq!(ask(true, add, None, &[]), Err(errno::EINVAL));
        // del: one that is known, whatever else it says.
        assert_eq!(ask(false, change, None, &met), Ok(None));
        assert_eq!(ask(false, change, Some(MAC), &met), Ok(None));
        assert_eq!(ask(false, change, None, &[]), Err(errno::ENOENT));
        // One to grow old is not anyone's to write, and the family is
        // the address's.
        let learnt = NeighMsg {
            ndm_state: NUD_REACHABLE,
            ..ndm
        };
        assert_eq!(
            neigh_request(true, add, &learnt, who, Some(MAC), &[]),
            Err(errno::EOPNOTSUPP)
        );
        let six = NeighMsg {
            ndm_family: 10,
            ..ndm
        };
        assert_eq!(
            neigh_request(true, add, &six, who, Some(MAC), &[]),
            Err(errno::EINVAL)
        );
    }

    #[test]
    fn a_neighbour_is_dumped_with_its_addresses_and_whether_it_is_still_there() {
        use zcore_drivers::scheme::NeighbourInfo;
        let neighbour = NeighbourInfo {
            address: IpAddress::Ipv4(Ipv4Address::new(10, 0, 2, 2)),
            hardware: [0x52, 0x55, 10, 0, 2, 2],
            until_ms: 5_000,
        };
        let msg = neigh_dump_entry(7, 9, 2, &neighbour, 4_999);
        assert_eq!(
            u32::from_ne_bytes([msg[0], msg[1], msg[2], msg[3]]) as usize,
            msg.len()
        );
        assert_eq!(u16::from_ne_bytes([msg[4], msg[5]]), 28, "RTM_NEWNEIGH");
        let ndm: NeighMsg = read_struct(&msg, 16).unwrap();
        assert_eq!(ndm.ndm_family, 2);
        assert_eq!(ndm.ndm_ifindex, 2);
        assert_eq!(ndm.ndm_state, NUD_REACHABLE);
        let mut seen = Vec::new();
        for_each_rtattr(&msg, 28, |kind, payload| {
            seen.push((kind, payload.to_vec()))
        });
        assert_eq!(
            seen,
            [
                (NDA_DST, alloc::vec![10, 0, 2, 2]),
                (NDA_LLADDR, alloc::vec![0x52, 0x55, 10, 0, 2, 2]),
            ]
        );
        // Its time up, it was there once.
        // Written by hand, it is there for good.
        let fixed = NeighbourInfo {
            until_ms: NeighbourInfo::FIXED,
            ..neighbour.clone()
        };
        let msg = neigh_dump_entry(7, 9, 2, &fixed, 4_999);
        let ndm: NeighMsg = read_struct(&msg, 16).unwrap();
        assert_eq!(ndm.ndm_state, NUD_PERMANENT);
        let msg = neigh_dump_entry(7, 9, 2, &neighbour, 5_000);
        let ndm: NeighMsg = read_struct(&msg, 16).unwrap();
        assert_eq!(ndm.ndm_state, NUD_STALE);
        // One of IPv6 carries its sixteen bytes.
        let six = NeighbourInfo {
            address: IpAddress::Ipv6(zcore_drivers::wire::Ipv6Address::new(
                0xfe80, 0, 0, 0, 0, 0, 0, 2,
            )),
            ..neighbour
        };
        let msg = neigh_dump_entry(7, 9, 2, &six, 0);
        assert_eq!(msg[16], 10);
        assert_eq!(msg.len(), 16 + 12 + 20 + 12);
    }

    #[test]
    fn a_built_message_declares_its_whole_length() {
        let msg = newaddr_request(3, 24, IFA_LOCAL, &[192, 168, 1, 50]);
        let declared = u32::from_ne_bytes([msg[0], msg[1], msg[2], msg[3]]) as usize;
        assert_eq!(declared, msg.len());
        assert_eq!(msg.len() % 4, 0);
    }

    #[test]
    fn aligning_pads_with_zeroes_and_leaves_an_aligned_buffer_alone() {
        let mut v = alloc::vec![7u8; 5];
        v.align4();
        assert_eq!(v, alloc::vec![7, 7, 7, 7, 7, 0, 0, 0]);
        let before = v.clone();
        v.align4();
        assert_eq!(v, before);
    }

    /// The bound of [`read_struct`] is the one thing between a short message
    /// and a read off the end of the buffer, and from outside a parser it
    /// cannot be seen: a truncated message answers `None` either way, once
    /// because the struct did not fit and once because the garbage it read
    /// named no address. So it is asked here directly.
    #[test]
    fn a_struct_that_does_not_fit_is_not_read() {
        assert!(read_struct::<RouteAttr>(&[1, 2, 3], 0).is_none());
        assert!(read_struct::<RouteAttr>(&[1, 2, 3, 4], 0).is_some());
        // The offset counts too: four bytes are not four bytes from byte two.
        assert!(read_struct::<RouteAttr>(&[1, 2, 3, 4], 2).is_none());
        // An offset past the end must not wrap round to a huge length.
        assert!(read_struct::<RouteAttr>(&[1, 2, 3, 4], 99).is_none());
        assert!(read_struct::<NetlinkMessageHeader>(&[0u8; 15], 0).is_none());
        assert!(read_struct::<NetlinkMessageHeader>(&[0u8; 16], 0).is_some());
    }

    /// A zeroed `ifa_prefixlen` means the whole address here: `ip addr add
    /// 10.0.0.5 dev eth0`, with no prefix written, is how an address is most
    /// often added, and the field arrives at 0. (Linux takes a literal /0;
    /// nothing configures one, and reading it as /32 is what makes the
    /// prefix-less form work.)
    #[test]
    fn a_zero_prefix_means_the_whole_address() {
        let (_, cidr) =
            parse_ifaddr_cidr(&newaddr_request(1, 0, IFA_LOCAL, &[10, 0, 0, 5])).unwrap();
        assert_eq!(cidr.prefix_len(), 32);
        let addr = [0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1u8];
        let (_, cidr) = parse_ifaddr_cidr(&newaddr_request(1, 0, IFA_LOCAL, &addr)).unwrap();
        assert_eq!(cidr.prefix_len(), 128);
    }

    /// `set_ext` past the end grows the buffer rather than panicking, which
    /// is what lets a builder reserve the length field before it knows it.
    #[test]
    fn writing_past_the_end_grows_the_buffer() {
        let mut v: Vec<u8> = Vec::new();
        v.set_ext(0, 0x1122_3344u32);
        assert_eq!(v.len(), 4);
        assert_eq!(u32::from_ne_bytes([v[0], v[1], v[2], v[3]]), 0x1122_3344);
    }

    // ---- the rest ---------------------------------------------------------

    /// A broadcast address is the host part set to ones. Both ends of the
    /// range are shifts a `u32` cannot take.
    #[test]
    fn the_broadcast_address_covers_both_ends_of_the_prefix() {
        let a = Ipv4Address::new(192, 168, 1, 50);
        assert_eq!(ipv4_broadcast(a, 24), Ipv4Address::new(192, 168, 1, 255));
        assert_eq!(ipv4_broadcast(a, 16), Ipv4Address::new(192, 168, 255, 255));
        // A /32 is a single host: it is its own broadcast.
        assert_eq!(ipv4_broadcast(a, 32), a);
        // A /0 is everything.
        assert_eq!(ipv4_broadcast(a, 0), Ipv4Address::new(255, 255, 255, 255));
        // Out of range must not shift by a negative amount.
        assert_eq!(ipv4_broadcast(a, 33), a);
    }

    /// The reply must echo the port id the request carried, because that is
    /// what musl and fastfetch filter on; a request that left it at 0 (it has
    /// not called `bind`) gets the socket's own.
    #[test]
    fn the_reply_echoes_the_port_id_of_the_request() {
        let mut req = header(NetlinkMessageType::GetLink.into());
        req.nlmsg_pid = 4321;
        assert_eq!(reply_nl_pid(&req, 99), 4321);
        req.nlmsg_pid = 0;
        assert_eq!(reply_nl_pid(&req, 99), 99);
    }

    /// The reply queue is bounded, so a socket nobody reads cannot grow until
    /// the kernel heap is gone. What it drops is the oldest message.
    #[test]
    fn the_reply_queue_is_bounded() {
        let mut q: Vec<Vec<u8>> = Vec::new();
        for i in 0..NETLINK_RX_QUEUE_MAX + 10 {
            push_netlink_rx(&mut q, alloc::vec![i as u8]);
        }
        assert_eq!(q.len(), NETLINK_RX_QUEUE_MAX);
        assert_eq!(q.last().unwrap()[0], (NETLINK_RX_QUEUE_MAX + 9) as u8);
        assert_eq!(q[0][0], 10u8);
    }

    /// `shutdown` on netlink is `EOPNOTSUPP` for every `how`, valid or not:
    /// `netlink_ops.shutdown = sock_no_shutdown`. It used to succeed for
    /// anything, and then for the three valid values, where Linux succeeds
    /// for none.
    #[test]
    fn shutdown_is_not_supported_on_netlink() {
        let nl = NetlinkSocketState::default();
        for how in [0, 1, 2, 3, 99] {
            assert_eq!(
                Socket::shutdown(&nl, how),
                Err(LxError::EOPNOTSUPP),
                "{how}"
            );
        }
    }

    /// `getsockopt(SO_TYPE)` must report the type passed to `socket(2)`,
    /// not a hardcoded `SOCK_RAW`.
    #[test]
    fn so_type_reports_the_type_the_socket_was_opened_with() {
        assert_eq!(
            Socket::socket_type(&NetlinkSocketState::new(SocketType::SOCK_RAW)),
            Some(SocketType::SOCK_RAW)
        );
        assert_eq!(
            Socket::socket_type(&NetlinkSocketState::new(SocketType::SOCK_DGRAM)),
            Some(SocketType::SOCK_DGRAM)
        );
    }

    /// Idle netlink must answer `FIONREAD` with 0, not fall through to ENOTTY.
    #[test]
    fn an_idle_netlink_socket_reports_zero_bytes_readable() {
        let nl = NetlinkSocketState::default();
        assert_eq!(FileLike::readable_bytes(&nl), Some(0));
    }

    /// Netlink is not inet: `IPPROTO_IP` / `IPPROTO_TCP` must be ENOPROTOOPT.
    #[test]
    fn ip_and_tcp_sockopts_on_netlink_are_enoprotoopt() {
        let nl = NetlinkSocketState::default();
        assert!(!Socket::is_inet(&nl));
        assert_eq!(
            Socket::setsockopt(&nl, 0, 2, &64u32.to_ne_bytes()),
            Err(LxError::ENOPROTOOPT)
        );
        assert_eq!(
            Socket::setsockopt(&nl, 6, 1, &1u32.to_ne_bytes()),
            Err(LxError::ENOPROTOOPT)
        );
    }

    /// `MSG_DONTWAIT` through the trait's own `recv_msg`, which a socket
    /// that does not take the flag itself goes through: nothing queued is
    /// `EAGAIN` at once on a blocking socket, whose flags stay as they were;
    /// something queued is read.
    #[async_std::test]
    async fn dontwait_on_a_blocking_socket_does_not_block() {
        let nl = NetlinkSocketState::new(SocketType::SOCK_RAW);
        let dontwait = crate::net::RecvFlags {
            dontwait: true,
            ..crate::net::RecvFlags::NONE
        };
        let mut buf = [0u8; 16];
        let (n, _, _) = Socket::recv_msg(&nl, &mut buf, dontwait).await;
        assert_eq!(n, Err(LxError::EAGAIN));
        assert!(!FileLike::flags(&nl).contains(OpenFlags::NON_BLOCK));
        push_netlink_rx(&mut nl.data.lock(), alloc::vec![0u8; 8]);
        let (n, _, _) = Socket::recv_msg(&nl, &mut buf, dontwait).await;
        assert_eq!(n, Ok(8));
    }

    /// A short recv on a queued netlink message must set `MSG_TRUNC` (0x20).
    #[async_std::test]
    async fn a_short_netlink_read_reports_msg_trunc() {
        let nl = NetlinkSocketState::new(SocketType::SOCK_RAW);
        FileLike::set_flags(&nl, OpenFlags::RDWR | OpenFlags::NON_BLOCK).unwrap();
        push_netlink_rx(&mut nl.data.lock(), alloc::vec![0u8; 64]);
        let mut buf = [0u8; 16];
        let (n, _) = Socket::read(&nl, &mut buf).await;
        assert_eq!(n, Ok(16));
        assert_eq!(Socket::take_msg_flags(&nl), 0x20, "MSG_TRUNC");
        // A whole message is not truncated.
        push_netlink_rx(&mut nl.data.lock(), alloc::vec![1u8; 8]);
        let mut whole = [0u8; 32];
        assert_eq!(Socket::read(&nl, &mut whole).await.0, Ok(8));
        assert_eq!(Socket::take_msg_flags(&nl), 0);
    }

    /// Lee un `NLMSG_ERROR` como lo lee `libnetlink`: el tipo de la cabecera,
    /// el `error` que viene detras y la longitud declarada.
    fn lee_error(msg: &[u8]) -> (u16, i32, u32) {
        let len = u32::from_ne_bytes(msg[0..4].try_into().unwrap());
        let tipo = u16::from_ne_bytes(msg[4..6].try_into().unwrap());
        let error = i32::from_ne_bytes(msg[NLMSG_HDR..NLMSG_HDR + 4].try_into().unwrap());
        (tipo, error, len)
    }

    fn pide_ack(con_ack: bool) -> NetlinkMessageHeader {
        let mut h = header(NetlinkMessageType::NewAddr.into());
        if con_ack {
            h.nlmsg_flags |= NetlinkMessageFlags::ACK;
        }
        h
    }

    /// El fallo tiene que salir SIN que la peticion pida `NLM_F_ACK`: es lo que
    /// hace Linux, y es la mitad del arreglo. Con la regla anterior
    /// («sin NLM_F_ACK, silencio») un `ip addr add` a una interfaz que no
    /// existe no recibia nada y se daba por bueno.
    #[test]
    fn un_fallo_sale_aunque_no_se_pida_ack() {
        let mut buffer = Vec::new();
        push_ack(&mut buffer, &pide_ack(false), 42, errno::ENODEV);
        assert_eq!(buffer.len(), 1, "un fallo no se calla nunca");
        let (tipo, error, _) = lee_error(&buffer[0]);
        assert_eq!(tipo, u16::from(NetlinkMessageType::Error));
        assert_eq!(error, -19, "el errno viaja NEGADO, como nlmsgerr");
    }

    /// Y la regla de Linux para el exito sigue en pie: sin `NLM_F_ACK` no sale
    /// nada. Es lo que hace que `ip addr flush` funcione (su `rtnl_send_check`
    /// toma cualquier `NLMSG_ERROR` por un fallo).
    #[test]
    fn el_ack_de_exito_sigue_callandose_sin_la_bandera() {
        let mut buffer = Vec::new();
        push_ack(&mut buffer, &pide_ack(false), 42, 0);
        assert!(buffer.is_empty(), "un exito sin NLM_F_ACK no contesta");
    }

    /// Con la bandera, el exito es un `NLMSG_ERROR` con `error == 0` y los 36
    /// bytes de `nlmsghdr` + `nlmsgerr` que espera userspace.
    #[test]
    fn el_ack_de_exito_con_la_bandera_lleva_cero() {
        let mut buffer = Vec::new();
        push_ack(&mut buffer, &pide_ack(true), 42, 0);
        assert_eq!(buffer.len(), 1);
        let (tipo, error, len) = lee_error(&buffer[0]);
        assert_eq!(tipo, u16::from(NetlinkMessageType::Error));
        assert_eq!(error, 0);
        assert_eq!(len as usize, buffer[0].len());
        assert_eq!(len, 36, "16 de nlmsghdr + 4 de error + 16 de la copia");
    }

    /// Un fallo con la bandera puesta tampoco se convierte en exito.
    #[test]
    fn con_la_bandera_el_fallo_sigue_siendo_fallo() {
        let mut buffer = Vec::new();
        push_ack(&mut buffer, &pide_ack(true), 42, errno::EINVAL);
        assert_eq!(lee_error(&buffer[0]).1, -22);
    }

    /// El `nlmsg_seq` de la peticion tiene que volver tal cual dentro de la
    /// copia: `rtnl_talk` descarta todo lo que no lleve SU secuencia, asi que
    /// un fallo con la secuencia mal puesta se pierde igual que no mandarlo.
    #[test]
    fn el_fallo_devuelve_la_secuencia_de_la_peticion() {
        let mut buffer = Vec::new();
        let mut req = pide_ack(true);
        req.nlmsg_seq = 1234;
        push_ack(&mut buffer, &req, 42, errno::ESRCH);
        let msg = &buffer[0];
        assert_eq!(
            u32::from_ne_bytes(msg[8..12].try_into().unwrap()),
            1234,
            "la secuencia de la cabecera del ACK"
        );
        // Y la copia de la peticion empieza tras el `error`.
        let copia = NLMSG_HDR + 4;
        assert_eq!(
            u32::from_ne_bytes(msg[copia + 8..copia + 12].try_into().unwrap()),
            1234,
            "la secuencia dentro de la copia de la peticion"
        );
    }

    /// Cada fallo del driver tiene su errno, y ninguno cae en un EIO que
    /// mandaria a buscar un fallo de hardware que no existe.
    #[test]
    fn cada_fallo_de_driver_tiene_su_errno() {
        use zcore_drivers::DeviceError::*;
        for (e, esperado) in [
            (NotSupported, 95),
            (InvalidParam, 22),
            (BufferTooSmall, 22),
            (AlreadyExists, 17),
            (NoResources, 12),
            (DmaError, 12),
            (NotReady, 100),
            (IoError, 5),
        ] {
            assert_eq!(errno_del_driver(e), esperado, "{:?}", e);
        }
    }

    /// Y el camino completo, por el socket: `ip addr add ... dev <ifindex que
    /// no existe>`. Antes contestaba un ACK de exito y la direccion no estaba
    /// en ninguna parte; el sintoma salia despues, sin red y sin un error que
    /// lo explicara.
    #[test]
    fn newaddr_a_una_interfaz_que_no_existe_contesta_enodev() {
        let nl = NetlinkSocketState::default();
        let req = newaddr_request(9999, 24, IFA_LOCAL, &[10, 0, 0, 5]);
        assert_eq!(Socket::write(&nl, &req, None), Ok(req.len()));
        let cola = nl.data.lock();
        assert_eq!(cola.len(), 1, "un fallo contesta sin que se pida NLM_F_ACK");
        assert_eq!(lee_error(&cola[0]).1, -19, "-ENODEV");
    }

    /// Una peticion que el parser no entiende (aqui, sin atributo de
    /// direccion) es EINVAL, no un exito.
    #[test]
    fn una_peticion_de_direccion_sin_direccion_es_einval() {
        let nl = NetlinkSocketState::default();
        let mut req = Vec::new();
        req.push_ext(header(NetlinkMessageType::NewAddr.into()));
        req.push_ext(IfaceAddrMsg {
            ifa_family: 2,
            ifa_prefixlen: 24,
            ifa_flags: 0,
            ifa_scope: 0,
            ifa_index: 1,
        });
        req.align4();
        req.set_ext(0, req.len() as u32);
        assert_eq!(Socket::write(&nl, &req, None), Ok(req.len()));
        let cola = nl.data.lock();
        assert_eq!(cola.len(), 1);
        assert_eq!(lee_error(&cola[0]).1, -22, "-EINVAL");
    }

    /// `ip route del <dst>` que no encuentra la ruta es ESRCH. Es el caso que
    /// no se intentaba siquiera: sin RTA_OIF no se buscaba dueño, no se
    /// borraba nada y se contestaba que si.
    #[test]
    fn borrar_una_ruta_que_nadie_tiene_es_esrch() {
        let nl = NetlinkSocketState::default();
        let req = newroute_request(24, Some(&[10, 1, 2, 0]), None, 0);
        let mut req = req;
        req.set_ext(4, u16::from(NetlinkMessageType::DelRoute));
        assert_eq!(Socket::write(&nl, &req, None), Ok(req.len()));
        let cola = nl.data.lock();
        assert_eq!(cola.len(), 1);
        assert_eq!(lee_error(&cola[0]).1, -3, "-ESRCH");
    }
}

/// `netlink_connect`: to the kernel it succeeds, `AF_UNSPEC` too, and an
/// address of another family is `EINVAL`. It used to be `EOPNOTSUPP` for
/// all of them, which libraries that connect before they send took for a
/// kernel without netlink.
#[cfg(test)]
mod connect_tests {
    use super::*;

    #[async_std::test]
    async fn connecting_to_the_kernel_works_and_another_family_is_einval() {
        let nl = NetlinkSocketState::new(SocketType::SOCK_RAW);
        assert_eq!(
            Socket::connect(&nl, Endpoint::Netlink(NetlinkEndpoint::new(0, 0))).await,
            Ok(0)
        );
        assert_eq!(Socket::disconnect(&nl), Ok(0));
        assert_eq!(
            Socket::connect(&nl, Endpoint::Unix("/x".into())).await,
            Err(LxError::EINVAL)
        );
    }

    /// An `RTM_GETLINK` dump request: a header and a zeroed `ifinfomsg`.
    fn getlink_dump() -> Vec<u8> {
        let mut req = vec![0u8; 32];
        req[0..4].copy_from_slice(&32u32.to_ne_bytes());
        req[4..6].copy_from_slice(&18u16.to_ne_bytes()); // RTM_GETLINK
        req[6..8].copy_from_slice(&0x301u16.to_ne_bytes()); // REQUEST | DUMP
        req
    }

    /// `sendto` with a destination port other than the kernel's goes to
    /// that port through `netlink_unicast`, and to a port nobody has it is
    /// `ECONNREFUSED`. This kernel has no user-to-user netlink, so no port is
    /// anybody's; the destination used to be ignored and the message run as
    /// a request to the kernel, which answered it with a link dump.
    #[test]
    fn sendto_another_port_is_refused_not_executed() {
        let nl = NetlinkSocketState::new(SocketType::SOCK_RAW);
        let req = getlink_dump();
        assert_eq!(
            Socket::write(
                &nl,
                &req,
                Some(Endpoint::Netlink(NetlinkEndpoint::new(1234, 0)))
            ),
            Err(LxError::ECONNREFUSED)
        );
        assert!(nl.data.lock().is_empty(), "the request was run anyway");
    }

    /// The port a socket bound is the port it reports, and **port 1 is a
    /// port**. Zero is the kernel's own, which in a `bind` means "pick one
    /// for me", so zero is the only value that falls back to the automatic
    /// one. Every test that bound a port used a big number, and a check
    /// written against any other single value answered the same for all of
    /// them.
    #[test]
    fn a_bound_port_is_reported_back_and_port_one_is_a_port() {
        for port in [1u32, 2, 1234, u32::MAX] {
            let nl = NetlinkSocketState::new(SocketType::SOCK_RAW);
            assert_eq!(
                Socket::bind(&nl, Endpoint::Netlink(NetlinkEndpoint::new(port, 0))),
                Ok(0)
            );
            assert_eq!(nl.local_port_id(), port, "port {}", port);
            assert!(
                matches!(
                    Socket::endpoint(&nl),
                    Some(Endpoint::Netlink(e)) if e.port_id == port
                ),
                "and getsockname says the same: port {}",
                port
            );
        }
        // Zero is the one that means "give me one".
        let nl = NetlinkSocketState::new(SocketType::SOCK_RAW);
        assert_eq!(
            Socket::bind(&nl, Endpoint::Netlink(NetlinkEndpoint::new(0, 0))),
            Ok(0)
        );
        assert_ne!(
            nl.local_port_id(),
            0,
            "a socket bound to port 0 is given a port of its own"
        );
    }

    #[test]
    fn sendto_the_kernel_port_still_works() {
        let nl = NetlinkSocketState::new(SocketType::SOCK_RAW);
        let req = getlink_dump();
        assert_eq!(
            Socket::write(
                &nl,
                &req,
                Some(Endpoint::Netlink(NetlinkEndpoint::new(0, 0)))
            ),
            Ok(req.len())
        );
        assert!(!nl.data.lock().is_empty(), "the kernel did not answer");
    }
}

/// The dumps and the changes, asked of a machine with cards in it.
#[cfg(test)]
mod dump_tests;
#[cfg(test)]
mod fuzz_tests;
mod genl;
pub mod qdisc;
mod route_metrics;
mod tcp_metrics;
