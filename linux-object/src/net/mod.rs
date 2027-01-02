//! Linux socket objects
//!

/// missing documentation
#[macro_use]
pub mod socket_address;
use crate::error::{LxError, LxResult};
use crate::fs::{FileLike, PollEvents};
use core::sync::atomic::{AtomicU64, Ordering};
use kernel_hal::user::{IoVecOut, UserInOutPtr, UserInPtr};
use log::*;
pub use socket_address::*;
use zcore_drivers::wire::{EthernetAddress, IpCidr, Ipv4Cidr, Ipv6Cidr};

pub fn ifreq_name(raw: &[u8; 16]) -> LxResult<&str> {
    let len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    core::str::from_utf8(&raw[..len]).map_err(|_| LxError::EINVAL)
}

/// The transport protocol of an IP packet, when its header says so directly
/// (an IPv6 extension header reads as "not known" and the caller must assume
/// anything).
fn ip_transport_protocol(packet: &[u8]) -> Option<u8> {
    match packet.first()? >> 4 {
        4 => packet.get(9).copied(),
        6 => packet.get(6).copied(),
        _ => None,
    }
}

fn loopback_tx_handler(packet: &[u8]) {
    let version = packet.first().map(|b| b >> 4).unwrap_or(4);
    // TCP and UDP over 127.0.0.1 concern nobody here but an `AF_PACKET`
    // socket: the ARP, NDP, router-advertisement and ICMP taps `push_packet`
    // also feeds read none of them. Building the frame anyway cost a zeroed
    // allocation and a copy of every loopback segment -- 64 KiB of each per
    // write in a bulk transfer -- on the way to being thrown away.
    if matches!(ip_transport_protocol(packet), Some(6) | Some(17)) && !packet::has_packet_sockets()
    {
        return;
    }
    let ethertype = if version == 6 { 0x86ddu16 } else { 0x0800u16 };
    // Size the ethernet frame to the actual packet. The old fixed 2 KiB stack
    // buffer truncated any IP packet larger than 2034 bytes, but loopback has a
    // large MTU; a truncated frame whose IP header still advertises the full
    // length is malformed and fails checksum/parse (or loses data) on the RX
    // side. `kernel_vec_zeroed` caps at MAX_KERNEL_VEC and is fallible, so an
    // oversized packet is dropped rather than truncated.
    let mut eth_frame = match kernel_vec_zeroed(14 + packet.len()) {
        Ok(v) => v,
        Err(_) => {
            warn!(
                "[loopback tx] frame alloc failed for {} bytes, dropping",
                packet.len()
            );
            return;
        }
    };
    eth_frame[12..14].copy_from_slice(&ethertype.to_be_bytes());
    eth_frame[14..].copy_from_slice(packet);
    packet::push_packet(&eth_frame);
}

/// The headers a TCP segment between two programs of this machine would
/// have had, IPv4's and TCP's: what [`count_on_lo`] adds to what was
/// written. `::1` is 127.0.0.1 here, so a joined connection is counted as
/// one of IPv4 whatever family its sockets are.
pub const LO_TCP_HEADERS: usize = 20 + 20;
/// The same for a datagram: IPv4's and UDP's.
pub const LO_UDP_HEADERS: usize = 20 + 8;
/// And for a datagram to an IPv6 address of the machine.
pub const LO_UDP6_HEADERS: usize = 40 + 8;
/// And for an ICMP message, whose own header is part of what is sent.
pub const LO_ICMP_HEADERS: usize = 20;
/// The same over IPv6.
pub const LO_ICMP6_HEADERS: usize = 40;

/// One packet of `payload` bytes, and `headers` more, went from a program
/// of this machine to another without being a frame anywhere: `lo` counts
/// it, as Linux's does for all that is delivered locally. Only what
/// carries data is counted: no handshake, no acknowledgement, no window.
#[inline]
pub fn count_on_lo(payload: usize, headers: usize) {
    zcore_drivers::net::loopback::count_local(1, (payload + headers) as u64);
}

/// Global initialization for the network stack.
pub fn init() {
    zcore_drivers::net::set_packet_callback(packet::push_packet);
    zcore_drivers::net::loopback::register_loopback_tx_callback(loopback_tx_handler);
    for iface in get_net_device() {
        ensure_ipv6_link_local(iface.as_ref());
    }
}

/// Derive the RFC 4862 link-local address (fe80::/64, EUI-64 IID) from a MAC.
pub fn ipv6_link_local_from_mac(mac: &EthernetAddress) -> zcore_drivers::wire::Ipv6Address {
    let b = mac.as_bytes();
    zcore_drivers::wire::Ipv6Address::new(
        0xfe80,
        0,
        0,
        0,
        u16::from(b[0] ^ 2) << 8 | u16::from(b[1]),
        u16::from(b[2]) << 8 | 0xff,
        0xfe << 8 | u16::from(b[3]),
        u16::from(b[4]) << 8 | u16::from(b[5]),
    )
}

/// Ensure every Ethernet iface has a link-local IPv6 address (required by DHCPv6).
pub fn ensure_ipv6_link_local(iface: &dyn zcore_drivers::scheme::NetScheme) {
    if iface.is_loopback() {
        return;
    }
    let expected = ipv6_link_local_from_mac(&iface.get_mac());
    let has_ll = iface.get_ip_address().iter().any(|ip| {
        matches!(
            ip,
            IpCidr::Ipv6(cidr) if cidr.address().is_link_local() || cidr.address() == expected
        )
    });
    if !has_ll {
        let ll = IpCidr::Ipv6(Ipv6Cidr::new(expected, 64));
        let _ = iface.add_ip_address(ll);
        info!(
            "[net] ensured link-local {} on {}",
            expected,
            iface.ifname()
        );
    }
}

pub fn iface_by_name(ifname: &str) -> LxResult<Arc<dyn zcore_drivers::scheme::NetScheme>> {
    get_net_device()
        .into_iter()
        .find(|iface| iface.ifname() == ifname)
        .ok_or(LxError::ENODEV)
}

/// Map Linux `ifindex` (1-based, see `SIOCGIFINDEX`) to our netdev list order.
/// `iface`'s root queueing discipline is `q` now: its card's stack is
/// told what it does to the frames that leave (a FIFO that holds none
/// drops them all, as a full device queue does).
pub fn set_queue(iface: &Arc<dyn zcore_drivers::scheme::NetScheme>, q: &netlink::qdisc::Qdisc) {
    let _ = iface.set_queue(zcore_drivers::scheme::Queue {
        limit: q.limit(),
        fair: q.kind == "fq",
    });
}

pub fn iface_by_linux_ifindex(idx: u32) -> LxResult<Arc<dyn zcore_drivers::scheme::NetScheme>> {
    if idx == 0 {
        return Err(LxError::ENODEV);
    }
    get_net_device()
        .get((idx as usize).saturating_sub(1))
        .cloned()
        .ok_or(LxError::ENODEV)
}

/// The index, as Linux numbers them, of the interface that an address of
/// a link (`fe80::/10`) is taken to be of: the machine's first that is
/// not the loopback, and 0 while it has none. Linux says with such an
/// address which link it is of (`sin6_scope_id`), and a resolver that
/// asked a name server at `fe80::1%eth0` takes for its answer only what
/// comes from that address of that link.
pub fn link_scope_index() -> u32 {
    let cards = get_net_device();
    let card = cards.iter().position(|iface| !iface.is_loopback());
    card.map_or(0, |at| at as u32 + 1)
}

/// Pick the Ethernet netdev for an IPv4 destination (never loopback).
pub fn netdev_for_ipv4(
    dst: zcore_drivers::wire::Ipv4Address,
) -> LxResult<Arc<dyn zcore_drivers::scheme::NetScheme>> {
    use zcore_drivers::wire::IpCidr;
    let mut best: Option<(u8, Arc<dyn zcore_drivers::scheme::NetScheme>)> = None;
    for iface in get_net_device().iter() {
        if iface.is_loopback() {
            continue;
        }
        for ip in iface.get_ip_address() {
            if let IpCidr::Ipv4(cidr) = ip {
                let addr = cidr.address();
                if cidr.prefix_len() == 0
                    || addr.is_unspecified()
                    || is_ipv4_placeholder(addr)
                    || addr.0[0] >= 240
                {
                    continue;
                }
                if cidr.contains_addr(&dst)
                    && best.as_ref().is_none_or(|(p, _)| cidr.prefix_len() > *p)
                {
                    best = Some((cidr.prefix_len(), iface.clone()));
                }
            }
        }
    }
    if let Some((_, dev)) = best {
        return Ok(dev);
    }
    for iface in get_net_device().iter() {
        if iface.is_loopback() {
            continue;
        }
        let has_v4 = iface.get_ip_address().iter().any(|ip| {
            matches!(
                ip,
                IpCidr::Ipv4(cidr)
                    if cidr.prefix_len() > 0 && !cidr.address().is_unspecified()
            )
        });
        if has_v4 {
            return Ok(iface.clone());
        }
    }
    Err(LxError::ENODEV)
}

pub fn iface_ipv4_cidr(iface: &dyn zcore_drivers::scheme::NetScheme) -> Option<Ipv4Cidr> {
    iface
        .get_ip_address()
        .into_iter()
        .find_map(|cidr| match cidr {
            IpCidr::Ipv4(cidr) => {
                let addr = cidr.address();
                if addr.is_unspecified() || cidr.prefix_len() == 0 || is_ipv4_placeholder(addr) {
                    None
                } else {
                    Some(cidr)
                }
            }
            _ => None,
        })
}

pub fn ipv4_sockaddr(addr: Ipv4Address) -> SockAddrIn {
    SockAddrIn {
        sin_family: AddressFamily::Internet.into(),
        sin_port: 0,
        sin_addr: u32::from_ne_bytes(addr.0),
        sin_zero: [0; 8],
    }
}

pub fn ipv4_netmask(prefix_len: u8) -> Ipv4Address {
    let mask = if prefix_len == 0 {
        0
    } else {
        u32::MAX << (32 - prefix_len as u32)
    };
    Ipv4Address::from_bytes(&mask.to_be_bytes())
}

pub fn ipv4_broadcast(addr: Ipv4Address, prefix_len: u8) -> Ipv4Address {
    let addr_u32 = u32::from_be_bytes(addr.0);
    let mask = if prefix_len == 0 {
        0
    } else {
        u32::MAX << (32 - prefix_len as u32)
    };
    let broadcast = addr_u32 | !mask;
    Ipv4Address::from_bytes(&broadcast.to_be_bytes())
}

pub fn prefix_len_from_netmask(addr: Ipv4Address) -> LxResult<u8> {
    let mask = u32::from_be_bytes(addr.0);
    let prefix_len = mask.leading_ones() as u8;
    let canonical = if prefix_len == 0 {
        0
    } else {
        u32::MAX << (32 - prefix_len as u32)
    };
    if mask != canonical {
        return Err(LxError::EINVAL);
    }
    Ok(prefix_len)
}

/// `/proc/net/netstat` and `/proc/net/snmp`.
pub mod mib;
/// Network namespaces.
pub mod netns;
/// Sockets served by a network stack that runs as a process.
pub mod user_stack;

pub mod ethtool;
/// missing documentation
pub mod packet;
/// `/dev/net/tun`: TUN and TAP interfaces.
pub mod sysctl;
pub mod tun;
pub mod veth;
pub use packet::*;

/// missing documentation
pub mod netlink;
pub use netlink::*;
pub mod unix;
pub use unix::*;

/// `NETLINK_AUDIT`: the audit socket and its records.
pub mod audit;
/// `AF_RDS`: reliable datagram sockets between the sockets of the machine.
pub mod rds;
/// `NETLINK_KOBJECT_UEVENT`: device events (hotplug) for udev and libudev.
pub mod uevent;

pub mod dns;

pub mod wait;

/// Who holds which inet socket, for hunter's network monitor.
pub mod netmon;

// pub mod stack;

// ============= Define =============

// ========TCP

// ========UDP

/// Largest single kernel-heap `Vec` allocation (avoids multi‑MiB smoltcp/socket buffers).
pub const MAX_KERNEL_VEC: usize = 4 * 1024 * 1024;

/// Allocate a zeroed buffer on the kernel heap, capped and fallible.
pub fn kernel_vec_zeroed(len: usize) -> crate::error::LxResult<alloc::vec::Vec<u8>> {
    if len > MAX_KERNEL_VEC {
        return Err(crate::error::LxError::ENOMEM);
    }
    let mut v = alloc::vec::Vec::new();
    v.try_reserve_exact(len)
        .map_err(|_| crate::error::LxError::ENOMEM)?;
    v.resize(len, 0);
    Ok(v)
}

// ========RAW

// ========RAW

// ========Other

/// missing documentation
pub const IPPROTO_IP: usize = 0;
/// missing documentation
pub const IP_HDRINCL: usize = 3;

pub const SOCKET_TYPE_MASK: usize = 0xff;

pub const SOCKET_FD: usize = 1000;
pub const SIOCADDRT: usize = 0x890b;
pub const SIOCDELRT: usize = 0x890c;

pub const SIOCGIFCONF: usize = 0x8912;
pub const SIOCGIFFLAGS: usize = 0x8913;
pub const SIOCSIFFLAGS: usize = 0x8914;
pub const SIOCGIFADDR: usize = 0x8915;
pub const SIOCSIFADDR: usize = 0x8916;
pub const SIOCGIFDSTADDR: usize = 0x8917;
pub const SIOCGIFBRDADDR: usize = 0x8919;
pub const SIOCSIFBRDADDR: usize = 0x891a;
pub const SIOCGIFNETMASK: usize = 0x891b;
pub const SIOCSIFNETMASK: usize = 0x891c;
pub const SIOCGIFMETRIC: usize = 0x891d;
pub const SIOCGIFMTU: usize = 0x8921;
/// Set the MTU of an interface.
pub const SIOCSIFMTU: usize = 0x8922;
pub const SIOCGIFHWADDR: usize = 0x8927;
pub const SIOCGIFINDEX: usize = 0x8933;
pub const SIOCGIFTXQLEN: usize = 0x8942;
pub const SIOCGIFMAP: usize = 0x8970;
pub const SIOCDARP: usize = 0x8953;
pub const SIOCGARP: usize = 0x8954;
pub const SIOCSARP: usize = 0x8955;
/// `arpreq.arp_flags`: the hardware address is known; and it was
/// written by hand.
pub const ATF_COM: u32 = 0x02;
pub const ATF_PERM: u32 = 0x04;
/// `struct arpreq`: `arp_pa` (a `sockaddr_in`), `arp_ha` (a `sockaddr`
/// with the hardware address in its data), `arp_flags`, `arp_netmask`,
/// `arp_dev`.
pub const ARPREQ_LEN: usize = 68;

/// The address of IPv4, the hardware address and the card's name (when
/// it names one) that a `struct arpreq` says.
pub fn arpreq_said(req: &[u8; ARPREQ_LEN]) -> LxResult<(IpAddress, [u8; 6], Option<&str>)> {
    if u16::from_ne_bytes([req[0], req[1]]) != 2 {
        return Err(LxError::EPFNOSUPPORT);
    }
    let address = IpAddress::v4(req[4], req[5], req[6], req[7]);
    let mut hardware = [0u8; 6];
    hardware.copy_from_slice(&req[18..24]);
    let name = &req[52..];
    let len = name.iter().position(|b| *b == 0).unwrap_or(name.len());
    let name = core::str::from_utf8(&name[..len]).map_err(|_| LxError::EINVAL)?;
    Ok((address, hardware, (!name.is_empty()).then_some(name)))
}

/// The card an `arpreq` is about: the one it names, or else the one
/// with a network of IPv4 that `address` is on.
fn arpreq_iface(
    address: &IpAddress,
    name: Option<&str>,
) -> LxResult<Arc<dyn zcore_drivers::scheme::NetScheme>> {
    if let Some(name) = name {
        return iface_by_name(name);
    }
    let on = |iface: &Arc<dyn zcore_drivers::scheme::NetScheme>| {
        let ours = iface.get_ip_address();
        ours.iter().any(|ours| ours.contains_addr(address))
    };
    get_net_device()
        .into_iter()
        .find(on)
        .ok_or(LxError::ENETUNREACH)
}
pub const ARPHRD_ETHER: u16 = 1;
pub const ARPHRD_LOOPBACK: u16 = 772;

pub const IFF_UP: u32 = 0x1;
pub const IFF_BROADCAST: u32 = 0x2;
pub const IFF_DEBUG: u32 = 0x4;
pub const IFF_LOOPBACK: u32 = 0x8;
pub const IFF_POINTOPOINT: u32 = 0x10;
pub const IFF_NOTRAILERS: u32 = 0x20;
pub const IFF_RUNNING: u32 = 0x40;
pub const IFF_NOARP: u32 = 0x80;
pub const IFF_PROMISC: u32 = 0x100;
pub const IFF_ALLMULTI: u32 = 0x200;
pub const IFF_MASTER: u32 = 0x400;
pub const IFF_SLAVE: u32 = 0x800;
pub const IFF_MULTICAST: u32 = 0x1000;
pub const IFF_LOWER_UP: u32 = 0x1_0000;
/// Kernel-writable bits mask for SIOCSIFFLAGS (ignored — we accept any write).
pub const IFF_CHANGE_ALL: u32 = 0xFFFF_FFFF;

/// `dev_get_flags` of `iface`: what `SIOCGIFFLAGS` and netlink say. With
/// `running` false, `dev->flags` alone, as sysfs prints it.
pub fn iface_flags(iface: &dyn zcore_drivers::scheme::NetScheme, running: bool) -> u32 {
    if iface.is_loopback() {
        // The `lo` of a network namespace of its own starts down.
        if !crate::net::netns::current().lo_up() {
            return IFF_LOOPBACK;
        }
        let lo = IFF_UP | IFF_LOOPBACK;
        return if running {
            lo | IFF_RUNNING | IFF_LOWER_UP
        } else {
            lo
        };
    }
    let mut flags = if iface.is_virtual() && iface.hw_type() != ARPHRD_ETHER {
        // A TUN device: `IFF_POINTOPOINT | IFF_NOARP | IFF_MULTICAST`.
        IFF_POINTOPOINT | IFF_NOARP | IFF_MULTICAST
    } else {
        IFF_BROADCAST | IFF_MULTICAST
    };
    if iface.is_up() {
        flags |= IFF_UP;
        // A real card always says it runs (udhcpc waits for it); a made
        // one does while a program has it.
        if running && (!iface.is_virtual() || iface.link_carrier_up()) {
            flags |= IFF_RUNNING | IFF_LOWER_UP;
        }
    }
    flags
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SockAddrHw {
    pub sa_family: u16,
    pub sa_data: [u8; 14],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union IfReqUnion {
    pub addr: SockAddrIn,
    pub hwaddr: SockAddrHw,
    pub ifindex: i32,
    pub ifmtu: i32,
    pub ifmetric: i32,
    pub ifqlen: i32,
    pub flags: i16,
    pub ifru_pad: [u64; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IfReq {
    pub ifr_name: [u8; 16],
    pub ifr_ifru: IfReqUnion,
}

impl IfReq {
    pub fn name(&self) -> &str {
        let len = self
            .ifr_name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.ifr_name.len());
        core::str::from_utf8(&self.ifr_name[..len]).unwrap_or("")
    }
}

pub const RTF_UP: u16 = 0x0001;
pub const RTF_GATEWAY: u16 = 0x0002;
pub const RTF_HOST: u16 = 0x0004;

#[repr(C)]
pub struct RtEntry {
    pub rt_pad1: usize,
    pub rt_dst: SockAddrIn,
    pub rt_gateway: SockAddrIn,
    pub rt_genmask: SockAddrIn,
    pub rt_flags: u16,
    pub rt_pad2: i16,
    pub rt_pad3: usize,
    pub rt_pad4: usize,
    pub rt_metric: i16,
    pub rt_dev: *mut u8,
    pub rt_mtu: usize,
    pub rt_window: usize,
    pub rt_irtt: u16,
}

#[repr(C)]
pub struct In6RtMsg {
    pub rtmsg_dst: [u8; 16],
    pub rtmsg_src: [u8; 16],
    pub rtmsg_gateway: [u8; 16],
    pub rtmsg_type: u32,
    pub rtmsg_dst_len: u16,
    pub rtmsg_src_len: u16,
    pub rtmsg_metric: u32,
    pub rtmsg_info: usize,
    pub rtmsg_flags: u32,
    pub rtmsg_ifindex: i32,
}

#[repr(C)]
pub struct IfConf {
    pub ifc_len: i32,
    pub ifc_buf: usize,
}

use numeric_enum_macro::numeric_enum;

numeric_enum! {
    #[repr(usize)]
    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    #[allow(non_camel_case_types)]
    /// Generic musl socket domain.
    pub enum Domain {
    /// Local communication
    AF_UNIX = 1,
        /// IPv4 Internet protocols
        AF_INET = 2,
        /// IPv6 Internet protocols
        AF_INET6 = 10,
        /// Kernel user interface device
        AF_NETLINK = 16,
    /// Low-level packet interface
    AF_PACKET = 17,
        /// Reliable Datagram Sockets (`net::rds`)
        AF_RDS = 21,
    }
}

numeric_enum! {
    #[repr(usize)]
    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    #[allow(non_camel_case_types)]
    /// Generic musl socket type.
    pub enum SocketType {
        /// Provides sequenced, reliable, two-way, connection-based byte streams.
        /// An out-of-band data transmission mechanism may be supported.
        SOCK_STREAM = 1,
        /// Supports datagrams (connectionless, unreliable messages of a fixed maximum length).
        SOCK_DGRAM = 2,
        /// Provides raw network protocol access.
        SOCK_RAW = 3,
        /// Provides a reliable datagram layer that does not guarantee ordering.
        SOCK_RDM = 4,
        /// Provides a sequenced, reliable, two-way connection-based data
        /// transmission path for datagrams of fixed maximum length;
        /// a consumer is required to read an entire packet with each input system call.
        SOCK_SEQPACKET = 5,
        /// Datagram Congestion Control Protocol socket
        SOCK_DCCP = 6,
        /// Obsolete and should not be used in new programs.
        SOCK_PACKET = 10,
        /// Set O_NONBLOCK flag on the open fd
        SOCK_NONBLOCK = 0x800,
        /// Set FD_CLOEXEC flag on the new fd
        SOCK_CLOEXEC = 0x80000,
    }
}

numeric_enum! {
    #[repr(usize)]
    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    #[allow(non_camel_case_types)]
    // define in include/uapi/linux/in.h
    /// Generic musl socket protocol.
    pub enum Protocol {
        /// Dummy protocol for TCP
        IPPROTO_IP = 0,
        /// Internet Control Message Protocol
        IPPROTO_ICMP = 1,
        /// Transmission Control Protocol
        IPPROTO_TCP = 6,
        /// User Datagram Protocol
        IPPROTO_UDP = 17,
        /// IPv6-in-IPv4 tunnelling
        IPPROTO_IPV6 = 41,
        /// ICMPv6
        IPPROTO_ICMPV6 = 58,
    }
}

numeric_enum! {
    #[repr(usize)]
    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    #[allow(non_camel_case_types)]
    /// Generic musl socket level.
    pub enum Level {
        /// ipproto ip
        IPPROTO_IP = 0,
        /// sol socket
        SOL_SOCKET = 1,
        /// ipproto tcp
        IPPROTO_TCP = 6,
    }
}

#[repr(C)]
pub struct MsgHdr {
    pub msg_name: UserInOutPtr<SockAddr>,
    pub msg_namelen: u32,
    _pad1: u32,
    pub msg_iov: UserInPtr<IoVecOut>,
    pub msg_iovlen: usize,
    pub msg_control: UserInOutPtr<u8>,
    pub msg_controllen: usize,
    pub msg_flags: i32,
    _pad2: i32,
}

impl MsgHdr {
    pub fn set_msg_name_len(&mut self, len: u32) {
        self.msg_namelen = len;
    }

    /// Build one out of the seven fields a caller supplied, whatever width
    /// the caller wrote them at.
    ///
    /// A 32-bit caller's `struct msghdr` is 28 bytes against this one's 56 ---
    /// every pointer and every `size_t` is half as wide --- so its fields are
    /// read one at a time and widened, and this is where they land. The
    /// padding is the compiler's, and that is exactly why this constructor
    /// exists rather than a literal at the call site: `_pad1` and `_pad2` are
    /// private, and a widening conversion that had to name them would be
    /// asserting a layout instead of using one.
    #[allow(clippy::too_many_arguments)]
    pub fn from_parts(
        msg_name: usize,
        msg_namelen: u32,
        msg_iov: usize,
        msg_iovlen: usize,
        msg_control: usize,
        msg_controllen: usize,
        msg_flags: i32,
    ) -> Self {
        Self {
            msg_name: msg_name.into(),
            msg_namelen,
            _pad1: 0,
            msg_iov: msg_iov.into(),
            msg_iovlen,
            msg_control: msg_control.into(),
            msg_controllen,
            msg_flags,
            _pad2: 0,
        }
    }
}

numeric_enum! {
    #[repr(usize)]
    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    /// Generic musl socket optname.
    pub enum SolOptname {
        /// `SO_DEBUG`: kept nowhere, read as Linux's default 0.
        DEBUG = 1,
        /// reuseaddr
        REUSEADDR = 2,
        /// `SO_TYPE`: the `SOCK_*` this socket was created with (sans CLOEXEC/NONBLOCK).
        TYPE = 3,
        /// error
        ERROR = 4,
        /// `SO_DONTROUTE`: kept nowhere, read as Linux's default 0.
        DONTROUTE = 5,
        /// `SO_BROADCAST` — allow datagrams to the broadcast address.
        BROADCAST = 6,
        /// sndbuf
        SNDBUF = 7,  // 获取发送缓冲区长度
        /// rcvbuf
        RCVBUF = 8,  // 获取接收缓冲区长度
        /// `SO_KEEPALIVE` — periodic probes on idle TCP connections.
        KEEPALIVE = 9,
        /// `SO_OOBINLINE`: kept nowhere, read as Linux's default 0.
        OOBINLINE = 10,
        /// `SO_NO_CHECK`: `sk_no_check_tx`, off unless set.
        NOCHECK = 11,
        /// linger
        LINGER = 13,
        /// `SO_REUSEPORT` — allow multiple binds on the same port.
        REUSEPORT = 15,
        /// `SO_RCVLOWAT`: read as Linux's default `sk_rcvlowat`, 1.
        RCVLOWAT = 18,
        /// `SO_SNDLOWAT`: always 1 in Linux, which never lets it be set.
        SNDLOWAT = 19,
        /// `SO_RCVTIMEO` — receive timeout (`struct timeval`).
        RCVTIMEO = 20,
        /// `SO_SNDTIMEO` — send timeout (`struct timeval`).
        SNDTIMEO = 21,
        /// `SO_BINDTODEVICE`: no socket here is bound to a device, which
        /// Linux reads back as an empty name.
        BINDTODEVICE = 25,
        /// `SO_ACCEPTCONN` — nonzero while the socket is a passive listener.
        ACCEPTCONN = 30,
        /// `SO_PROTOCOL` — protocol passed to `socket(2)` (read-only).
        PROTOCOL = 38,
        /// `SO_DOMAIN` — address family / domain (read-only).
        DOMAIN = 39,
    }
}

numeric_enum! {
    #[repr(usize)]
    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    /// Generic musl socket optname.
    pub enum TcpOptname {
        /// TCP_NODELAY — disable Nagle
        NODELAY = 1,
        /// TCP_KEEPIDLE — idle seconds before the first keepalive probe
        KEEPIDLE = 4,
        /// TCP_KEEPINTVL — seconds between keepalive probes
        KEEPINTVL = 5,
        /// TCP_KEEPCNT — number of unacked probes before giving up
        KEEPCNT = 6,
        /// congestion
        CONGESTION = 13,
    }
}

numeric_enum! {
    #[repr(usize)]
    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    /// Generic musl socket optname.
    pub enum IpOptname {
        /// IP_TOS — type of service
        TOS = 1,
        /// IP_TTL — unicast hop limit
        TTL = 2,
        /// hdrincl
        HDRINCL = 3,
        /// IP_MULTICAST_IF — outbound multicast interface
        MulticastIf = 32,
        /// IP_MULTICAST_TTL — multicast hop limit
        MulticastTtl = 33,
        /// IP_MULTICAST_LOOP — loopback multicast locally (`IP_ADD_MEMBERSHIP` is 35).
        MulticastLoop = 34,
    }
}

// ============= Define =============

/// The interfaces of the caller's network namespace, in the order that
/// numbers them there (`ifindex` is the place plus one): `lo` and the
/// cards that are in it ([`netns::sees`]). Every one of the machine's in
/// its own namespace.
pub fn get_net_device() -> alloc::vec::Vec<Arc<dyn zcore_drivers::scheme::NetScheme>> {
    let all = kernel_hal::net::get_net_device();
    let ns = netns::current().card_id();
    if ns == 0 && !netns::any_card_moved() {
        return all;
    }
    all.into_iter()
        .filter(|iface| iface.is_loopback() || iface.netns() == ns)
        .collect()
}

/// Deferred IRQ drain when epoll/poll is not waiting on sockets.
const DEFERRED_IDLE_INTERVAL_US: u64 = 20_000;

static LAST_DEFERRED_IDLE_US: AtomicU64 = AtomicU64::new(0);

// `fd_is_socket` / `fd_is_interactive` lived here: "is this fd a socket?"
// answered by comparing the NUMBER against `SOCKET_FD`. poll, select and
// epoll asked them to decide whether a wait had to pump the network stack.
// They are gone because the premise is gone: a socket only gets a descriptor
// at or above `SOCKET_FD` while the process is allowed to hold one that high
// (see `LinuxProcess::add_socket`), so a process with a small
// `RLIMIT_NOFILE` has sockets on low descriptors. The three waits ask
// `FileLike::is_socket` now, which is answered by `as_socket` so there is one
// definition of "is a socket" and not two. `fd_is_socket` also cast the
// descriptor to `usize`, so a negative fd -- poll(2)'s "ignore this entry" --
// came out enormous and read as a socket, and the stack was pumped for it.

#[inline]
fn mono_us() -> u64 {
    kernel_hal::timer::timer_now().as_micros() as u64
}

/// Claim one turn of a periodic job, for exactly one caller per interval.
///
/// `load` / compare / `store` is not a throttle under SMP, it is a starting
/// gun: every CPU that reaches the check inside the same interval reads the
/// same `last`, every one of them passes, and every one of them stores `now`
/// and runs the body. That is not theoretical -- it is the six-CPU pile-up on
/// the e1000e `iface` lock captured on real hardware, when the kernel had a
/// network stack of its own and its housekeeping was the body: the holder
/// and the five that spun behind it were all inside what this throttle is
/// supposed to let one CPU run.
///
/// The `compare_exchange` makes the stamp the claim: the winner moves it and
/// runs, the losers see the moved stamp on the retry and go home. Returns
/// whether the caller won the turn.
fn claim_interval(slot: &AtomicU64, now: u64, interval_us: u64) -> bool {
    claim_interval_seen(slot, slot.load(Ordering::Relaxed), now, interval_us)
}

/// [`claim_interval`] from a stamp the caller has already read.
///
/// Split out for the tests, and only for them: a test that calls
/// `claim_interval` one CPU after another cannot fail, because by the time the
/// second one loads the stamp the first has already stored it -- the bug needs
/// every CPU to have loaded the *old* stamp before any of them stores, which is
/// precisely what handing them all the same `last` reproduces, without threads
/// and without a timing window.
fn claim_interval_seen(slot: &AtomicU64, mut last: u64, now: u64, interval_us: u64) -> bool {
    loop {
        if now.wrapping_sub(last) < interval_us {
            return false;
        }
        match slot.compare_exchange_weak(last, now, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return true,
            // Someone else moved it. Re-read and re-judge rather than assume
            // they claimed *this* interval: the stamp they wrote may still be
            // old enough that this caller is owed the turn.
            Err(current) => last = current,
        }
    }
}

/// Register wakers for poll/epoll/select so MSI/TTY IRQs resume the task before timers.
pub fn register_io_wait_wakers(
    waker: &core::task::Waker,
    watch_net: bool,
    watch_interactive: bool,
) {
    register_io_wait_wakers_hid(waker, watch_net, watch_interactive, false)
}

/// [`register_io_wait_wakers`] plus the input-device list.
///
/// `watch_hid` is its own flag and not folded into `watch_interactive`, which
/// is true for every non-socket fd: an input frame fires its list, and a
/// 1 kHz mouse firing the TTY list would wake every shell parked on a spare
/// VT a thousand times a second. See `crate::fs::devfs::input::wait`.
pub fn register_io_wait_wakers_hid(
    waker: &core::task::Waker,
    watch_net: bool,
    watch_interactive: bool,
    watch_hid: bool,
) {
    if watch_net {
        kernel_hal::net::register_net_rx_waker(waker.clone());
    }
    if watch_interactive {
        crate::fs::stdio::register_tty_intr_waker(waker.clone());
    }
    if watch_hid {
        crate::fs::devfs::input::wait::register_input_waker(waker.clone());
    }
}

/// Called on the poll after an IRQ or timer wake (keep registrations).
pub fn retain_io_wait_wakers(waker: &core::task::Waker, watch_net: bool, watch_interactive: bool) {
    retain_io_wait_wakers_hid(waker, watch_net, watch_interactive, false)
}

/// [`retain_io_wait_wakers`] plus the input-device list.
pub fn retain_io_wait_wakers_hid(
    waker: &core::task::Waker,
    watch_net: bool,
    watch_interactive: bool,
    watch_hid: bool,
) {
    if watch_net {
        kernel_hal::net::retain_net_rx_waker(waker);
    }
    if watch_interactive {
        crate::fs::stdio::retain_tty_intr_waker(waker);
    }
    if watch_hid {
        crate::fs::devfs::input::wait::retain_input_waker(waker);
    }
}

/// Remove this wait's waker from IRQ lists when the wait future completes or is
/// dropped. Without this, epoll/poll re-arm leaves stale entries that a later
/// IRQ can fire into after the wait cycle finished.
pub fn clear_io_wait_wakers(waker: &core::task::Waker, watch_net: bool, watch_interactive: bool) {
    clear_io_wait_wakers_hid(waker, watch_net, watch_interactive, false)
}

/// [`clear_io_wait_wakers`] plus the input-device list. Always safe to pass
/// `watch_hid: true` on a clear: removing a registration that was never made
/// is a no-op, and leaving one behind is what fires into a recycled task.
pub fn clear_io_wait_wakers_hid(
    waker: &core::task::Waker,
    watch_net: bool,
    watch_interactive: bool,
    watch_hid: bool,
) {
    if watch_net {
        kernel_hal::net::clear_net_rx_waker(waker);
    }
    if watch_interactive {
        crate::fs::stdio::clear_tty_intr_waker(waker);
    }
    if watch_hid {
        crate::fs::devfs::input::wait::clear_input_waker(waker);
    }
}

/// The interrupt work a wait on sockets runs each tick, at least, and at
/// most: more of it the more of it waits.
const DEFERRED_JOBS_PER_TICK: usize = 4;
const DEFERRED_JOBS_PER_TICK_MAX: usize = 12;

/// One tick of an I/O wait loop: HID/USB first, then the work interrupts
/// left to be done.
///
/// No card is looked at here: a card is its stack's, which is a process
/// and is told of what arrives by the card's interrupt. A wait that
/// watches no socket runs that work more rarely, so that shell and TTY
/// loops are not held by it.
///
/// `watch_input` is whether the wait has a terminal or an input node in
/// it, which is what the xHCI poll is for: see [`polls_input`].
pub fn io_wait_tick(watch_net: bool, watch_input: bool) {
    if polls_input(watch_net, watch_input) {
        kernel_hal::input_poll::poll_input_devices();
    }
    if watch_net {
        let pending = kernel_hal::deferred_job::pending_deferred_jobs();
        let most = DEFERRED_JOBS_PER_TICK_MAX - DEFERRED_JOBS_PER_TICK;
        kernel_hal::deferred_job::drain_deferred_jobs_max(
            DEFERRED_JOBS_PER_TICK + pending.min(most),
        );
    } else if claim_interval(&LAST_DEFERRED_IDLE_US, mono_us(), DEFERRED_IDLE_INTERVAL_US) {
        kernel_hal::deferred_job::drain_deferred_jobs_max(1);
    }
}

/// Whether a wait polls the USB keyboard and mouse on its tick.
///
/// Not one on sockets with no terminal or input node among them (an
/// eventfd or a pipe beside them is neither): no key or mouse frame is
/// anything it waits for, and the timer polls the controller anyway
/// (125 Hz) besides its MSI. Under nginx every `epoll_wait` of a worker
/// came here (its eventfd made the set "interactive"), and the xHCI poll
/// it ran up to a thousand times a second -- MMIO, the controller's locks
/// and a copy of its list -- was 3% of the kernel's work, the network's
/// waits paying for input nobody there reads.
pub(crate) fn polls_input(watch_net: bool, watch_input: bool) -> bool {
    watch_input || !watch_net
}

/// Pre-DHCP sentinel (Class E); must never be used for TX or ICMP.
pub fn is_ipv4_placeholder(addr: zcore_drivers::wire::Ipv4Address) -> bool {
    addr == zcore_drivers::wire::Ipv4Address::new(240, 0, 0, 0)
}

/// A `SO_RCVTIMEO` / `SO_SNDTIMEO` value (`struct timeval`, 16 bytes) as the
/// deadline of a call that starts now: `None` when it is zero, which is the
/// default and means "wait for as long as it takes".
///
/// Rounded UP to whole milliseconds with a floor of one, as `sock_set_timeout`
/// rounds up to jiffies: the `tv_usec = 1` that libc-test's `socket.c` sets
/// is one jiffy on Linux, not one microsecond, and a datagram the loopback
/// has already queued is still found. Before this the value was stored for
/// `getsockopt` and never looked at by `recv`, `recvfrom` or `accept`: a
/// receive with nothing coming waited forever, timeout or no timeout, and in
/// the libc-test that is a case with no output at all instead of one that
/// says `recvfrom ... failed: errno = EAGAIN` and goes on to its TCP half.
pub(crate) fn sockopt_deadline(tv: &[u8; 16]) -> Option<core::time::Duration> {
    let (mut sec, mut usec) = ([0u8; 8], [0u8; 8]);
    sec.copy_from_slice(&tv[0..8]);
    usec.copy_from_slice(&tv[8..16]);
    let (sec, usec) = (i64::from_ne_bytes(sec), i64::from_ne_bytes(usec));
    if sec == NO_WAIT_SEC {
        return Some(kernel_hal::timer::timer_now());
    }
    if sec <= 0 && usec <= 0 {
        return None;
    }
    let ms = sec.max(0) as u64 * 1000 + (usec.max(0) as u64).div_ceil(1000);
    Some(kernel_hal::timer::timer_now() + core::time::Duration::from_millis(ms.max(1)))
}

// ============= SocketHandle =============

// ============= Rand Port =============

/// Return an unpredictable 64-bit value.
///
/// Previously this returned the constant `10000`, which made every DNS
/// transaction ID identical and the ephemeral-port seed fully predictable — the
/// TXID is the resolver's only anti-spoofing check, so a constant made DNS
/// responses trivially forgeable. We now mix a hardware timestamp (rdtsc on
/// x86_64, the monotonic timer elsewhere) into a persistent SplitMix64 counter,
/// so successive calls are distinct and hard to predict even when the clock is
/// coarse.
pub fn rand() -> u64 {
    use core::sync::atomic::{AtomicU64, Ordering};
    // Golden-ratio odd increment (SplitMix64). Persisting the state across calls
    // guarantees distinct outputs even if two calls read the same timestamp.
    static STATE: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
    let ts = timestamp_entropy();
    let mut z = STATE
        .fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed)
        .wrapping_add(ts);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Best-effort high-resolution entropy for [`rand`].
#[allow(unsafe_code)]
fn timestamp_entropy() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: `rdtsc` is a plain timestamp read with no memory effects.
        unsafe { core::arch::x86_64::_rdtsc() }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        kernel_hal::timer::timer_now().as_nanos() as u64
    }
}

/// Allocate a local ephemeral port in the dynamic range [49152, 65535].
///
/// Uses an atomic counter, seeded once from [`rand`]: the previous `static mut`
/// read-modify-write was a data race (UB) under SMP and could hand the same port
/// to two concurrent `connect()`s. NOTE: this does not (cannot) consult the
/// smoltcp `SocketSet` for an in-use collision — some callers invoke this while
/// already holding the global SOCKETS lock (e.g. tcp `connect`), so re-locking
/// it here would deadlock. The random seed plus the monotonically advancing
/// counter makes a same-4-tuple collision unlikely in practice.
/// `shutdown(2)`'s `how`: which halves it names, `EINVAL` past `SHUT_RDWR`.
pub(crate) fn shutdown_sides(howto: usize) -> LxResult<(bool, bool)> {
    match howto {
        0 => Ok((true, false)),
        1 => Ok((false, true)),
        2 => Ok((true, true)),
        _ => Err(LxError::EINVAL),
    }
}

/// Serializes the socket tests of this module tree: they share the
/// machine's served sockets and its ports.
#[cfg(test)]
pub(crate) static NET_TEST_LOCK: lock::Mutex<()> = lock::Mutex::new(());

#[cfg(test)]
mod addr_tests;
/// A signal ends a blocking netlink or uevent read; see the module notes.
#[cfg(test)]
mod blocking_read_signal_tests;
#[cfg(test)]
mod call_tests;
#[cfg(test)]
mod ioctl_tests;
#[cfg(test)]
mod loopback_tx_tests;
#[cfg(test)]
mod netns_stack_tests;
/// A card the tests plug in, and the `SIOC*` requests asked of it.
#[cfg(test)]
pub(crate) mod test_card;

// ============= IOCTL =============

/// How many bytes of the caller's a request's argument is, and whether the
/// answer is written into them; `None` for a request this family has not.
fn net_ioctl_arg(request: usize, ipv6: bool) -> Option<(usize, bool)> {
    Some(match request {
        SIOCGIFCONF => (size_of::<IfConf>(), true),
        SIOCGIFINDEX | SIOCGIFFLAGS | SIOCGIFADDR | SIOCGIFBRDADDR | SIOCGIFDSTADDR
        | SIOCGIFNETMASK | SIOCGIFHWADDR | SIOCGIFTXQLEN | SIOCGIFMAP | SIOCGIFMTU
        | SIOCGIFMETRIC => (size_of::<IfReq>(), true),
        SIOCSIFFLAGS | SIOCSIFADDR | SIOCSIFBRDADDR | SIOCSIFNETMASK | SIOCSIFMTU => {
            (size_of::<IfReq>(), false)
        }
        SIOCADDRT | SIOCDELRT if ipv6 => (size_of::<In6RtMsg>(), false),
        SIOCADDRT | SIOCDELRT => (size_of::<RtEntry>(), false),
        SIOCGARP => (ARPREQ_LEN, true),
        SIOCSARP | SIOCDARP => (ARPREQ_LEN, false),
        _ => return None,
    })
}

/// [`net_ioctl_changes`], and an `ethtool` request that sets something
/// ([`ethtool::changes`], `arg` its `ifreq`).
pub fn ioctl_changes(request: usize, arg: usize) -> bool {
    net_ioctl_changes(request) || (request == ethtool::SIOCETHTOOL && ethtool::changes(arg))
}

/// Whether a `SIOC*` request changes the machine's network (an address,
/// a flag, a route, a neighbour): those are for `CAP_NET_ADMIN`, which the
/// caller of [`handle_net_ioctl`] asks, since only it knows who calls.
pub fn net_ioctl_changes(request: usize) -> bool {
    matches!(
        request,
        SIOCSIFFLAGS
            | SIOCSIFMTU
            | SIOCSIFADDR
            | SIOCSIFBRDADDR
            | SIOCSIFNETMASK
            | SIOCADDRT
            | SIOCDELRT
            | SIOCSARP
            | SIOCDARP
    )
}

/// The kernel's copy of a request's argument, in words so that every
/// structure of [`net_ioctl_arg`] is aligned in it.
const NET_IOCTL_WORDS: usize = 16;
const _: () = assert!(size_of::<RtEntry>() <= NET_IOCTL_WORDS * 8);
const _: () = assert!(size_of::<In6RtMsg>() <= NET_IOCTL_WORDS * 8);
const _: () = assert!(size_of::<IfReq>() <= NET_IOCTL_WORDS * 8);
const _: () = assert!(ARPREQ_LEN <= NET_IOCTL_WORDS * 8);

/// The interface requests (`SIOC*`) of any socket.
///
/// `arg1` is the caller's pointer, and what it points at is read and
/// written here as user memory is: checked, and an address that is not the
/// caller's to read or write is `EFAULT`. The requests themselves
/// ([`net_ioctl_held`]) work on the kernel's copy and never see it. So do
/// the two pointers a structure carries inside: the list `SIOCGIFCONF`
/// fills and the interface name of a route.
pub fn handle_net_ioctl(
    request: usize,
    arg1: usize,
    arg2: usize,
    arg3: usize,
    ipv6: bool,
) -> LxResult<usize> {
    if request == ethtool::SIOCETHTOOL {
        return ethtool::ioctl(arg1);
    }
    let (len, answers) = net_ioctl_arg(request, ipv6).ok_or(LxError::ENOSYS)?;
    let said = UserInPtr::<u8>::from(arg1).read_array(len)?;
    let mut held = [0u64; NET_IOCTL_WORDS];
    #[allow(unsafe_code)]
    // SAFETY: `held` is the kernel's, `len` fits it (asserted above), and
    // any bytes are a `u64`.
    let bytes = unsafe { core::slice::from_raw_parts_mut(held.as_mut_ptr() as *mut u8, len) };
    bytes.copy_from_slice(&said);
    let at = held.as_mut_ptr() as usize;

    if request == SIOCGIFCONF {
        #[allow(unsafe_code)]
        // SAFETY: an `IfConf` of the kernel's, aligned, filled above.
        let ifc = unsafe { &mut *(at as *mut IfConf) };
        if ifc.ifc_len < 0 {
            return Err(LxError::EINVAL);
        }
        let theirs = ifc.ifc_buf;
        let all = get_net_device().len() * size_of::<IfReq>();
        if theirs == 0 {
            // No list to fill: how long one would be, as Linux answers.
            ifc.ifc_len = all.min(i32::MAX as usize) as i32;
        } else {
            let room = (ifc.ifc_len as usize).min(all);
            let mut list = alloc::vec![0u8; room];
            ifc.ifc_buf = list.as_mut_ptr() as usize;
            ifc.ifc_len = room as i32;
            net_ioctl_held(request, at, arg2, arg3, ipv6)?;
            let filled = (ifc.ifc_len.max(0) as usize).min(room);
            UserInOutPtr::<u8>::from(theirs).write_array(&list[..filled])?;
            ifc.ifc_buf = theirs;
            ifc.ifc_len = filled as i32;
        }
        UserInOutPtr::<u8>::from(arg1).write_array(bytes)?;
        return Ok(0);
    }

    // A route names its interface through a pointer: the name comes into
    // the kernel too, and the route points at that.
    let mut name = [0u8; 17];
    if matches!(request, SIOCADDRT | SIOCDELRT) && !ipv6 {
        #[allow(unsafe_code)]
        // SAFETY: an `RtEntry` of the kernel's, aligned, filled above.
        let rt = unsafe { &mut *(at as *mut RtEntry) };
        if !rt.rt_dev.is_null() {
            let theirs = UserInPtr::<u8>::from(rt.rt_dev as usize);
            for (i, byte) in name.iter_mut().take(16).enumerate() {
                *byte = theirs.add(i).read()?;
                if *byte == 0 {
                    break;
                }
            }
            rt.rt_dev = name.as_mut_ptr();
        }
    }

    let ret = net_ioctl_held(request, at, arg2, arg3, ipv6)?;
    if answers {
        UserInOutPtr::<u8>::from(arg1).write_array(bytes)?;
    }
    Ok(ret)
}

/// [`handle_net_ioctl`] once the argument is the kernel's: `arg1` is the
/// address of the kernel's copy, and so is every pointer inside it.
fn net_ioctl_held(
    request: usize,
    arg1: usize,
    _arg2: usize,
    _arg3: usize,
    ipv6: bool,
) -> LxResult<usize> {
    match request {
        // SIOCGIFCONF: get list of interfaces
        SIOCGIFCONF => {
            #[allow(unsafe_code)]
            let ifc = unsafe { &mut *(arg1 as *mut IfConf) };
            if ifc.ifc_len < 0 {
                return Err(LxError::EINVAL);
            }
            let buf_bytes = ifc.ifc_len as usize;
            let req_size = size_of::<IfReq>();

            // `inet_gifconf`: one `ifreq` per IPv4 address, so a card that
            // has none is not in the list (ifconfig shows it from
            // /proc/net/dev instead).
            let ifaces: alloc::vec::Vec<_> = get_net_device()
                .into_iter()
                .filter(|iface| iface_ipv4_cidr(&**iface).is_some())
                .collect();
            let max = if buf_bytes >= req_size {
                buf_bytes / req_size
            } else {
                0
            };
            let count = core::cmp::min(max, ifaces.len());

            #[allow(unsafe_code)]
            let out = unsafe { core::slice::from_raw_parts_mut(ifc.ifc_buf as *mut u8, buf_bytes) };
            for (i, iface) in ifaces.iter().enumerate().take(count) {
                let mut ifr_name = [0u8; 16];
                let name = iface.get_ifname();
                let n = core::cmp::min(15, name.len());
                ifr_name[..n].copy_from_slice(&name.as_bytes()[..n]);

                let addr = iface_ipv4_cidr(&**iface)
                    .map(|cidr| ipv4_sockaddr(cidr.address()))
                    .unwrap_or_else(|| ipv4_sockaddr(Ipv4Address::UNSPECIFIED));
                // Zeroed first: the address is not all of the union, and
                // the rest of it goes to the caller as well.
                #[allow(unsafe_code)]
                let mut ifr: IfReq = unsafe { core::mem::zeroed() };
                ifr.ifr_name = ifr_name;
                ifr.ifr_ifru.addr = addr;

                let start = i * req_size;
                let end = start + req_size;
                if end <= out.len() {
                    #[allow(unsafe_code)]
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            &ifr as *const IfReq as *const u8,
                            out[start..end].as_mut_ptr(),
                            req_size,
                        );
                    }
                }
            }

            ifc.ifc_len = (count * req_size) as i32;
            Ok(0)
        }

        SIOCGIFINDEX => {
            #[allow(unsafe_code)]
            let ifr = unsafe { &mut *(arg1 as *mut IfReq) };
            let ifname = ifreq_name(&ifr.ifr_name)?;
            let ifaces = get_net_device();
            for (i, iface) in ifaces.iter().enumerate() {
                if iface.ifname() == ifname {
                    ifr.ifr_ifru = IfReqUnion {
                        ifindex: (i + 1) as i32,
                    };
                    return Ok(0);
                }
            }
            Err(LxError::ENODEV)
        }

        // SIOCGIFFLAGS: get interface flags
        SIOCGIFFLAGS => {
            #[allow(unsafe_code)]
            let ifr = unsafe { &mut *(arg1 as *mut IfReq) };
            let ifname = ifreq_name(&ifr.ifr_name)?;
            // Do not hide the NIC behind STATUS.LU. udhcpc uses
            // SIOCGIFFLAGS and waits forever without IFF_RUNNING if the
            // PHY report lags the actual link (the v0.5.0 netlink path
            // always advertised RUNNING for the same reason).
            let flags = iface_flags(&*iface_by_name(ifname)?, true);
            ifr.ifr_ifru = IfReqUnion {
                flags: flags as i16,
            };
            Ok(0)
        }

        SIOCSIFFLAGS => {
            #[allow(unsafe_code)]
            let ifr = unsafe { &*(arg1 as *const IfReq) };
            let ifname = ifreq_name(&ifr.ifr_name)?;
            #[allow(unsafe_code)]
            let new_flags = unsafe { ifr.ifr_ifru.flags } as u32;
            warn!(
                "SIOCSIFFLAGS: {} flags={:#x} (admin {})",
                ifname,
                new_flags,
                if new_flags & IFF_UP != 0 {
                    "up"
                } else {
                    "down"
                }
            );
            let iface = iface_by_name(ifname)?;
            // The `lo` of a namespace of its own is only its `IFF_UP`.
            let ns = crate::net::netns::current();
            if !ns.is_initial() && iface.is_loopback() {
                ns.set_lo_up(new_flags & IFF_UP != 0);
                return Ok(0);
            }
            let _ = iface.set_promiscuous(new_flags & IFF_PROMISC != 0);
            let _ = iface.set_allmulti(new_flags & IFF_ALLMULTI != 0);
            // Do not soft-reset the PHY (that used to drop RX on every `ifconfig up`).
            let _ = iface.set_up(new_flags & IFF_UP != 0);
            Ok(0)
        }

        SIOCGIFADDR => {
            #[allow(unsafe_code)]
            let ifr = unsafe { &mut *(arg1 as *mut IfReq) };
            let ifname = ifreq_name(&ifr.ifr_name)?;
            let iface = iface_by_name(ifname)?;
            // `devinet_ioctl`: a card with no IPv4 address has none to
            // give, which is EADDRNOTAVAIL and not 0.0.0.0.
            let cidr = iface_ipv4_cidr(&*iface).ok_or(LxError::EADDRNOTAVAIL)?;
            ifr.ifr_ifru = IfReqUnion {
                addr: ipv4_sockaddr(cidr.address()),
            };
            Ok(0)
        }

        SIOCSIFADDR => {
            #[allow(unsafe_code)]
            let ifr = unsafe { &*(arg1 as *const IfReq) };
            let ifname = ifreq_name(&ifr.ifr_name)?;
            let iface = iface_by_name(ifname)?;
            #[allow(unsafe_code)]
            let addr =
                unsafe { Ipv4Address::from_bytes(&ifr.ifr_ifru.addr.sin_addr.to_ne_bytes()) };
            let prefix_len = iface_ipv4_cidr(&*iface)
                .map(|cidr| cidr.prefix_len())
                .unwrap_or(24); // default /24 until SIOCSIFNETMASK sets the real prefix
            info!("SIOCSIFADDR: {} -> {}/{}", ifname, addr, prefix_len);
            iface
                .set_ipv4_address(Ipv4Cidr::new(addr, prefix_len))
                .map_err(|_| LxError::EINVAL)?;
            Ok(0)
        }

        // SIOCSIFBRDADDR: set broadcast address.
        // The broadcast is fully determined by addr + netmask; we just accept the
        // write silently and return success so udhcpc / ifconfig don't error out.
        SIOCSIFBRDADDR => Ok(0),

        SIOCGIFBRDADDR => {
            #[allow(unsafe_code)]
            let ifr = unsafe { &mut *(arg1 as *mut IfReq) };
            let ifname = ifreq_name(&ifr.ifr_name)?;
            let iface = iface_by_name(ifname)?;
            let cidr = iface_ipv4_cidr(&*iface).ok_or(LxError::EADDRNOTAVAIL)?;
            ifr.ifr_ifru = IfReqUnion {
                addr: ipv4_sockaddr(ipv4_broadcast(cidr.address(), cidr.prefix_len())),
            };
            Ok(0)
        }

        // SIOCGIFDSTADDR: the point-to-point peer. `devinet_ioctl` answers
        // `ifa_address`, which on a card that is not point-to-point is the
        // card's own address (`ifa_address == ifa_local`), and
        // EADDRNOTAVAIL on a card with none. It answered 0.0.0.0 always.
        SIOCGIFDSTADDR => {
            #[allow(unsafe_code)]
            let ifr = unsafe { &mut *(arg1 as *mut IfReq) };
            let ifname = ifreq_name(&ifr.ifr_name)?;
            let iface = iface_by_name(ifname)?;
            let cidr = iface_ipv4_cidr(&*iface).ok_or(LxError::EADDRNOTAVAIL)?;
            ifr.ifr_ifru = IfReqUnion {
                addr: ipv4_sockaddr(cidr.address()),
            };
            Ok(0)
        }

        SIOCGIFNETMASK => {
            #[allow(unsafe_code)]
            let ifr = unsafe { &mut *(arg1 as *mut IfReq) };
            let ifname = ifreq_name(&ifr.ifr_name)?;
            let iface = iface_by_name(ifname)?;
            let cidr = iface_ipv4_cidr(&*iface).ok_or(LxError::EADDRNOTAVAIL)?;
            ifr.ifr_ifru = IfReqUnion {
                addr: ipv4_sockaddr(ipv4_netmask(cidr.prefix_len())),
            };
            Ok(0)
        }

        SIOCSIFNETMASK => {
            #[allow(unsafe_code)]
            let ifr = unsafe { &*(arg1 as *const IfReq) };
            let ifname = ifreq_name(&ifr.ifr_name)?;
            let iface = iface_by_name(ifname)?;
            #[allow(unsafe_code)]
            let netmask =
                unsafe { Ipv4Address::from_bytes(&ifr.ifr_ifru.addr.sin_addr.to_ne_bytes()) };
            let prefix_len = prefix_len_from_netmask(netmask)?;
            let addr = iface_ipv4_cidr(&*iface)
                .map(|cidr| cidr.address())
                .unwrap_or(Ipv4Address::UNSPECIFIED);
            iface
                .set_ipv4_address(Ipv4Cidr::new(addr, prefix_len))
                .map_err(|_| LxError::EINVAL)?;
            Ok(0)
        }

        // SIOCGIFHWADDR: get hardware address
        SIOCGIFHWADDR => {
            #[allow(unsafe_code)]
            let ifr = unsafe { &mut *(arg1 as *mut IfReq) };
            let ifname = ifreq_name(&ifr.ifr_name)?;
            let iface = iface_by_name(ifname)?;
            let mac = iface.get_mac();
            unsafe {
                if iface.is_loopback() {
                    ifr.ifr_ifru.hwaddr.sa_family = ARPHRD_LOOPBACK;
                    ifr.ifr_ifru.hwaddr.sa_data[..6].copy_from_slice(&[0; 6]);
                } else {
                    ifr.ifr_ifru.hwaddr.sa_family = ARPHRD_ETHER;
                    ifr.ifr_ifru.hwaddr.sa_data[..6].copy_from_slice(mac.as_bytes());
                }
            }
            Ok(0)
        }

        SIOCGIFTXQLEN => {
            #[allow(unsafe_code)]
            let ifr = unsafe { &mut *(arg1 as *mut IfReq) };
            // `dev_ifsioc_locked`: a card the machine has not is ENODEV.
            let _ = iface_by_name(ifreq_name(&ifr.ifr_name)?)?;
            ifr.ifr_ifru = IfReqUnion { ifqlen: 1000 };
            Ok(0)
        }

        // SIOCGIFMAP: get the device's hardware parameters (struct ifmap:
        // mem_start/mem_end/base_addr/irq/dma/port). We have no such legacy
        // ISA-style parameters to report, so we zero the whole `ifmap` (which
        // fits in `ifru_pad`, 24 bytes). busybox `ifconfig` queries this for
        // every interface; answering keeps the log free of ENOTTY errors.
        SIOCGIFMAP => {
            #[allow(unsafe_code)]
            let ifr = unsafe { &mut *(arg1 as *mut IfReq) };
            let ifname = ifreq_name(&ifr.ifr_name)?;
            let _ = iface_by_name(ifname)?;
            ifr.ifr_ifru = IfReqUnion {
                ifru_pad: [0u64; 3],
            };
            Ok(0)
        }

        // SIOCGIFMTU: get MTU
        SIOCGIFMTU => {
            #[allow(unsafe_code)]
            let ifr = unsafe { &mut *(arg1 as *mut IfReq) };
            let ifname = ifreq_name(&ifr.ifr_name)?;
            let iface = iface_by_name(ifname)?;
            let mtu = if iface.is_loopback() {
                crate::net::netns::current().lo_mtu()
            } else {
                iface.get_mtu()
            };
            ifr.ifr_ifru = IfReqUnion { ifmtu: mtu as i32 };
            Ok(0)
        }

        // SIOCSIFMTU: `dev_set_mtu`. A negative one is `EINVAL`; the `lo`
        // of a namespace of its own keeps what it is given, a card takes
        // it if its driver can.
        SIOCSIFMTU => {
            #[allow(unsafe_code)]
            let ifr = unsafe { &*(arg1 as *const IfReq) };
            let iface = iface_by_name(ifreq_name(&ifr.ifr_name)?)?;
            #[allow(unsafe_code)]
            let mtu = unsafe { ifr.ifr_ifru.ifmtu };
            let mtu = core::convert::TryFrom::try_from(mtu).map_err(|_| LxError::EINVAL)?;
            let ns = crate::net::netns::current();
            if iface.is_loopback() {
                ns.set_lo_mtu(mtu);
                return Ok(0);
            }
            iface.set_mtu(mtu).map_err(|_| LxError::EOPNOTSUPP)?;
            Ok(0)
        }

        // SIOCGIFMETRIC: get metric
        SIOCGIFMETRIC => {
            #[allow(unsafe_code)]
            let ifr = unsafe { &mut *(arg1 as *mut IfReq) };
            // `dev_ifsioc_locked`: a card the machine has not is ENODEV.
            let _ = iface_by_name(ifreq_name(&ifr.ifr_name)?)?;
            ifr.ifr_ifru = IfReqUnion { ifmetric: 0 };
            Ok(0)
        }

        // SIOCADDRT: add route
        SIOCADDRT => {
            if ipv6 {
                #[allow(unsafe_code)]
                let rt = unsafe { &*(arg1 as *const In6RtMsg) };
                use zcore_drivers::wire::{IpAddress, IpCidr, Ipv6Address, Ipv6Cidr};
                let dst_addr = Ipv6Address::from_bytes(&rt.rtmsg_dst);
                let gateway = if (rt.rtmsg_flags & RTF_GATEWAY as u32) != 0 {
                    let addr = Ipv6Address::from_bytes(&rt.rtmsg_gateway);
                    Some(IpAddress::Ipv6(addr))
                } else {
                    None
                };
                // `ip6_route_add`: a prefix past 128 bits is EINVAL (and
                // `Ipv6Cidr::new` would panic on it).
                if rt.rtmsg_dst_len > 128 || rt.rtmsg_src_len > 128 {
                    return Err(LxError::EINVAL);
                }
                let cidr = IpCidr::Ipv6(Ipv6Cidr::new(dst_addr, rt.rtmsg_dst_len as u8));
                let iface = if rt.rtmsg_ifindex > 0 {
                    iface_by_linux_ifindex(rt.rtmsg_ifindex as u32)?
                } else {
                    iface_by_name("eth0")?
                };
                info!(
                    "SIOCADDRT IPv6: cidr={:?}, gateway={:?}, dev={}",
                    cidr,
                    gateway,
                    iface.get_ifname()
                );
                iface.add_route(cidr, gateway).map_err(|_| LxError::EIO)?;
                Ok(0)
            } else {
                #[allow(unsafe_code)]
                let rt = unsafe { &*(arg1 as *const RtEntry) };
                let gateway = if (rt.rt_flags & RTF_GATEWAY) != 0 {
                    let addr = Ipv4Address::from_bytes(&rt.rt_gateway.sin_addr.to_ne_bytes());
                    Some(IpAddress::Ipv4(addr))
                } else {
                    None
                };
                let dst_addr = Ipv4Address::from_bytes(&rt.rt_dst.sin_addr.to_ne_bytes());
                let genmask = Ipv4Address::from_bytes(&rt.rt_genmask.sin_addr.to_ne_bytes());
                let prefix_len = prefix_len_from_netmask(genmask).unwrap_or(0);
                let cidr = IpCidr::Ipv4(Ipv4Cidr::new(dst_addr, prefix_len));

                let ifname_owned;
                let ifname = if !rt.rt_dev.is_null() {
                    #[allow(unsafe_code)]
                    {
                        ifname_owned = unsafe { copy_ifname(rt.rt_dev)? };
                        ifname_owned.as_str()
                    }
                } else {
                    "eth0" // default to eth0 if not specified
                };

                info!(
                    "SIOCADDRT: cidr={:?}, gateway={:?}, dev={}",
                    cidr, gateway, ifname
                );
                let iface = iface_by_name(ifname)?;
                iface.add_route(cidr, gateway).map_err(|_| LxError::EIO)?;
                Ok(0)
            }
        }

        // SIOCDELRT: delete route
        SIOCDELRT => {
            if ipv6 {
                #[allow(unsafe_code)]
                let rt = unsafe { &*(arg1 as *const In6RtMsg) };
                use zcore_drivers::wire::{IpAddress, IpCidr, Ipv6Address, Ipv6Cidr};
                let dst_addr = Ipv6Address::from_bytes(&rt.rtmsg_dst);
                let gateway = if (rt.rtmsg_flags & RTF_GATEWAY as u32) != 0 {
                    let addr = Ipv6Address::from_bytes(&rt.rtmsg_gateway);
                    Some(IpAddress::Ipv6(addr))
                } else {
                    None
                };
                // `ip6_route_add`: a prefix past 128 bits is EINVAL (and
                // `Ipv6Cidr::new` would panic on it).
                if rt.rtmsg_dst_len > 128 || rt.rtmsg_src_len > 128 {
                    return Err(LxError::EINVAL);
                }
                let cidr = IpCidr::Ipv6(Ipv6Cidr::new(dst_addr, rt.rtmsg_dst_len as u8));
                let iface = if rt.rtmsg_ifindex > 0 {
                    iface_by_linux_ifindex(rt.rtmsg_ifindex as u32)?
                } else {
                    iface_by_name("eth0")?
                };
                info!(
                    "SIOCDELRT IPv6: cidr={:?}, gateway={:?}, dev={}",
                    cidr,
                    gateway,
                    iface.get_ifname()
                );
                iface.del_route(cidr, gateway).map_err(|_| LxError::EIO)?;
                Ok(0)
            } else {
                #[allow(unsafe_code)]
                let rt = unsafe { &*(arg1 as *const RtEntry) };
                let gateway = if (rt.rt_flags & RTF_GATEWAY) != 0 {
                    let addr = Ipv4Address::from_bytes(&rt.rt_gateway.sin_addr.to_ne_bytes());
                    Some(IpAddress::Ipv4(addr))
                } else {
                    None
                };
                let dst_addr = Ipv4Address::from_bytes(&rt.rt_dst.sin_addr.to_ne_bytes());
                let genmask = Ipv4Address::from_bytes(&rt.rt_genmask.sin_addr.to_ne_bytes());
                let prefix_len = prefix_len_from_netmask(genmask).unwrap_or(0);
                let cidr = IpCidr::Ipv4(Ipv4Cidr::new(dst_addr, prefix_len));

                let ifname_owned;
                let ifname = if !rt.rt_dev.is_null() {
                    #[allow(unsafe_code)]
                    {
                        ifname_owned = unsafe { copy_ifname(rt.rt_dev)? };
                        ifname_owned.as_str()
                    }
                } else {
                    "eth0" // default to eth0 if not specified
                };

                info!(
                    "SIOCDELRT: cidr={:?}, gateway={:?}, dev={}",
                    cidr, gateway, ifname
                );
                let iface = iface_by_name(ifname)?;
                iface.del_route(cidr, gateway).map_err(|_| LxError::EIO)?;
                Ok(0)
            }
        }

        // `arp -s`, `arp -d` and what `arp` asked before it read
        // `/proc/net/arp`: a neighbour of IPv4 written by hand, forgotten,
        // or said.
        SIOCSARP | SIOCDARP | SIOCGARP => {
            #[allow(unsafe_code)]
            let req = unsafe { &mut *(arg1 as *mut [u8; ARPREQ_LEN]) };
            let (address, hardware, name) = arpreq_said(req)?;
            let iface = arpreq_iface(&address, name)?;
            let known = iface.get_neighbours();
            let known = known.iter().find(|n| n.address == address);
            match request {
                SIOCGARP => {
                    let known = known.ok_or(LxError::ENXIO)?;
                    req[16..18].copy_from_slice(&ARPHRD_ETHER.to_ne_bytes());
                    req[18..24].copy_from_slice(&known.hardware);
                    let flags = ATF_COM | if known.fixed() { ATF_PERM } else { 0 };
                    req[32..36].copy_from_slice(&flags.to_ne_bytes());
                    Ok(0)
                }
                _ => {
                    let hardware = (request == SIOCSARP).then_some(hardware);
                    if hardware.is_none() && known.is_none() {
                        return Err(LxError::ENXIO);
                    }
                    iface.set_neighbour(address, hardware).map_err(|e| {
                        use zcore_drivers::DeviceError::*;
                        match e {
                            NotSupported => LxError::EOPNOTSUPP,
                            NotReady => LxError::ENETDOWN,
                            _ => LxError::EINVAL,
                        }
                    })?;
                    Ok(0)
                }
            }
        }

        _ => Err(LxError::ENOSYS),
    }
}

// ============= IOCTL =============
// ============= Rand Port =============

// ============= Util =============

/// What a `recv`/`recvfrom`/`recvmsg` asks of the read besides its bytes:
/// the `MSG_PEEK`, `MSG_TRUNC` and `MSG_DONTWAIT` bits of its `flags`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecvFlags {
    /// `MSG_PEEK`: what is read stays queued -- bytes, record boundaries and
    /// `SCM_RIGHTS` descriptors, which the caller gets copies of.
    pub peek: bool,
    /// `MSG_TRUNC`: on a datagram or seqpacket socket, answer the length of
    /// the whole message even when the buffer is shorter
    /// (`unix_dgram_recvmsg`: `err = (flags & MSG_TRUNC) ? skb->len - skip :
    /// size`), which is how `recv(fd, NULL, 0, MSG_PEEK | MSG_TRUNC)` sizes
    /// the next datagram.
    pub trunc: bool,
    /// `MSG_DONTWAIT`: this one call does not block, whatever the open
    /// file's `O_NONBLOCK` says. It used to be done by setting `O_NONBLOCK`
    /// on the shared open file for the length of the call, which another
    /// thread's blocking read on the same file, or its `fcntl`, saw or
    /// undid.
    pub dontwait: bool,
    /// The caller has nowhere to put the sender's address (`read(2)`, a
    /// `recvfrom` with no `src_addr`, a `recvmsg` with no `msg_name`): a
    /// socket that names the sender may answer an empty name and save
    /// building it. On a unix stream that was a `String` clone, under the
    /// socket's IRQ-off lock, for every read.
    pub nameless: bool,
}

impl RecvFlags {
    /// A plain read.
    pub const NONE: Self = Self {
        peek: false,
        trunc: false,
        dontwait: false,
        nameless: false,
    };
    /// `MSG_PEEK` alone.
    pub const PEEK: Self = Self {
        peek: true,
        trunc: false,
        dontwait: false,
        nameless: false,
    };

    /// The bits of a `recv*` `flags` argument that the read itself honours.
    pub fn from_msg_flags(flags: usize) -> Self {
        const MSG_PEEK: usize = 0x2;
        const MSG_TRUNC: usize = 0x20;
        const MSG_DONTWAIT: usize = 0x40;
        Self {
            peek: flags & MSG_PEEK != 0,
            trunc: flags & MSG_TRUNC != 0,
            dontwait: flags & MSG_DONTWAIT != 0,
            nameless: false,
        }
    }
}

#[allow(unsafe_code)]
/// Copy a C interface name from a user pointer into an owned string.
///
/// Bounded to Linux `IFNAMSIZ` (16, including the NUL). Never walks past that
/// limit and never panics on bad UTF-8 or a missing terminator — those become
/// `EINVAL` / `EFAULT` instead of taking the machine down.
///
/// # Safety
/// `s` must be readable for at most `IFNAMSIZ` bytes in the caller's address
/// space (or be null, which returns `EFAULT`). Callers still owe a proper
/// `copy_from_user`; this only removes the unbounded/`unwrap` hazards.
pub unsafe fn copy_ifname(s: *const u8) -> Result<alloc::string::String, LxError> {
    const IFNAMSIZ: usize = 16;
    if s.is_null() {
        return Err(LxError::EFAULT);
    }
    let mut buf = [0u8; IFNAMSIZ];
    let mut len = 0;
    while len < IFNAMSIZ {
        let b = unsafe { core::ptr::read(s.add(len)) };
        if b == 0 {
            break;
        }
        buf[len] = b;
        len += 1;
    }
    if len == 0 || len == IFNAMSIZ {
        // empty, or no NUL within IFNAMSIZ
        return Err(LxError::EINVAL);
    }
    core::str::from_utf8(&buf[..len])
        .map(alloc::string::String::from)
        .map_err(|_| LxError::EINVAL)
}

#[allow(unsafe_code)]
/// # Safety
/// Convert C string to Rust string. Prefer [`copy_ifname`] for user pointers.
#[deprecated(note = "use copy_ifname for user-supplied pointers")]
pub unsafe fn from_cstr(s: *const u8) -> &'static str {
    use core::{slice, str};
    let len = (0usize..IFNAMSIZ_LEGACY)
        .find(|&i| unsafe { *s.add(i) == 0 })
        .unwrap_or(IFNAMSIZ_LEGACY);
    str::from_utf8(unsafe { slice::from_raw_parts(s, len) }).unwrap_or("")
}

const IFNAMSIZ_LEGACY: usize = 16;

// ============= Util =============

use crate::error::*;
use alloc::boxed::Box;
use alloc::fmt::Debug;
use alloc::sync::Arc;
use async_trait::async_trait;
// use core::ops::{Deref, DerefMut};
/// Common methods that a socket must have
#[async_trait]
pub trait Socket: Send + Sync + Debug + downcast_rs::DowncastSync {
    /// missing documentation
    async fn read(&self, data: &mut [u8]) -> (SysResult, Endpoint);
    /// Receive without consuming buffered data when supported.
    async fn peek(&self, data: &mut [u8]) -> (SysResult, Endpoint) {
        self.read(data).await
    }
    /// missing documentation
    fn write(&self, data: &[u8], sendto_endpoint: Option<Endpoint>) -> SysResult;
    /// wait for some event (in, out, err) on a fd
    fn poll(&self, _events: PollEvents) -> (bool, bool, bool) {
        // Default implementation: socket type does not support poll().
        // Return (false, false, false) instead of panicking.
        warn!("poll() called on a socket that does not implement it");
        (false, false, false)
    }
    /// missing documentation
    async fn connect(&self, endpoint: Endpoint) -> SysResult;
    /// `connect(2)` to an `AF_UNSPEC` address: a datagram socket forgets its
    /// destination. A socket with nothing to forget refuses the address as
    /// one of the wrong family, which is what a unix stream does
    /// (`unix_validate_addr`).
    fn disconnect(&self) -> SysResult {
        Err(LxError::EINVAL)
    }
    /// missing documentation
    fn bind(&self, _endpoint: Endpoint) -> SysResult {
        Err(LxError::EINVAL)
    }
    /// missing documentation
    fn listen(&self) -> SysResult {
        Err(LxError::EOPNOTSUPP)
    }
    /// `listen(2)` with the backlog it was given, already clamped to
    /// `somaxconn` as `__sys_listen` does. A socket that keeps no queue of
    /// its own for it listens as [`listen`](Self::listen) does.
    fn listen_backlog(&self, _backlog: u16) -> SysResult {
        self.listen()
    }
    /// Whether this socket is a passive listener (`SIOCINQ`/`FIONREAD` is
    /// `EINVAL` on one, per unix(7) / tcp(7)).
    fn is_listening(&self) -> bool {
        false
    }
    /// missing documentation
    fn shutdown(&self, _howto: usize) -> SysResult {
        Err(LxError::EINVAL)
    }
    /// missing documentation
    async fn accept(&self) -> LxResult<(Arc<dyn FileLike>, Endpoint)> {
        Err(LxError::EOPNOTSUPP)
    }
    /// missing documentation
    fn endpoint(&self) -> Option<Endpoint> {
        None
    }
    /// missing documentation
    fn remote_endpoint(&self) -> Option<Endpoint> {
        None
    }
    /// PID of the process connected to the other end (`SO_PEERCRED`), if this
    /// socket type tracks it. Only AF_UNIX does; the rest return `None`.
    fn peer_pid(&self) -> Option<i32> {
        None
    }
    /// The thread on the other end when the two were wired
    /// (`SO_PEERPIDFD_THREAD`). Only AF_UNIX records it.
    fn peer_tid(&self) -> Option<u64> {
        None
    }
    /// `SO_PEERCRED`'s `struct ucred` as this socket took it when it was
    /// wired to its peer (`sk_peer_cred`), if it took one. Only AF_UNIX does.
    /// A snapshot and not the peer's credentials now: a process that
    /// connects and then `exec`s a setuid binary is still who it was.
    fn peer_cred(&self) -> Option<[u8; 12]> {
        None
    }
    /// Whether every message read from this socket should come with the
    /// sender's credentials attached as an `SCM_CREDENTIALS` control message
    /// (`SO_PASSCRED`).
    ///
    /// It is how a receiver learns WHICH process sent a message, and it cannot
    /// be forged: the kernel fills the `ucred` in, so the number is as
    /// trustworthy as the kernel. chromium's zygote is built on exactly that
    /// -- the browser hands the zygote a `SOCK_SEQPACKET` pair, the forked
    /// child pings it, and the browser reads the child's REAL pid out of the
    /// credentials, because the zygote's own idea of the pid is not one the
    /// browser can check.
    fn passcred(&self) -> bool {
        false
    }
    /// Turn `SO_PASSCRED` on or off.
    ///
    /// Only AF_UNIX carries credentials, and only AF_UNIX stores the bit. On
    /// every other socket Linux still ACCEPTS the option (it is a generic
    /// `sock` flag set in `sock_setsockopt`, not a per-family one), so
    /// refusing it here would fail a call that succeeds on Linux, and the
    /// default answers accordingly: taken, and inert, since no credentials
    /// will ever ride a TCP segment.
    fn set_passcred(&self, _on: bool) -> SysResult {
        Ok(0)
    }
    /// Take the credentials of the process that SENT the bytes this `recvmsg`
    /// has just read, stamped when they were written.
    ///
    /// Sampling at send time is the whole point. The alternative -- reading the
    /// peer endpoint's owner back afterwards, as `peer_pid` does -- answers a
    /// different question, and chromium is the case where the two differ: the
    /// zygote hands an inherited `socketpair` end to a child it just forked,
    /// so the writer is a process that never created the socket. A `socketpair`
    /// has no creator recorded at all, and the browser would read pid 0.
    ///
    /// `None` when nothing was stamped (no credentials queued, or a non-unix
    /// socket); the caller then has nothing to attach.
    fn recv_creds(&self) -> Option<[u8; 12]> {
        None
    }
    /// Send one message with the file descriptors it carries (`SCM_RIGHTS`
    /// ancillary data over a unix socket). Only AF_UNIX supports it. This is
    /// how seatd hands an opened DRM/input device to a Wayland compositor and
    /// how clients pass shm/dmabuf buffers back.
    ///
    /// The bytes and the fds are ONE unit, as the skb that `unix_dgram_sendmsg`
    /// and `unix_stream_sendmsg` build carries both (`scm_send` fills
    /// `UNIXCB(skb).fp` before the skb is queued). A socket takes `fds` (leaves
    /// the Vec empty) only when it queued at least the first byte; on any
    /// error they are still the caller's, so a blocking retry sends them once.
    /// [`Socket::send_msg`] with the `struct ucred` of an `SCM_CREDENTIALS`
    /// message, already checked: what a socket that carries credentials
    /// (AF_UNIX) gives the receiver in place of the writer's own. Others
    /// take no credentials, as `__scm_send` checks them for any family and
    /// only unix sockets keep them.
    fn send_msg_as(
        &self,
        data: &[u8],
        to: Option<Endpoint>,
        fds: &mut alloc::vec::Vec<Arc<dyn FileLike>>,
        creds: Option<[u8; 12]>,
    ) -> SysResult {
        let _ = creds;
        self.send_msg(data, to, fds)
    }
    fn send_msg(
        &self,
        data: &[u8],
        to: Option<Endpoint>,
        fds: &mut alloc::vec::Vec<Arc<dyn FileLike>>,
    ) -> SysResult {
        // `__scm_send`: `SCM_RIGHTS` on a socket that is not `PF_UNIX` is
        // `EINVAL` (`if (!ops || ops->family != PF_UNIX)`).
        if !fds.is_empty() {
            return Err(LxError::EINVAL);
        }
        self.write(data, to)
    }
    /// `sendmsg`'s `flags` and every control message (`level`, `type`,
    /// data), before the bytes are gathered, for a family with flags or
    /// control messages of its own to check (RDS: `MSG_ZEROCOPY`,
    /// `RDS_CMSG_*`). Asked only of a socket whose [`Socket::so_domain`] is
    /// one that has them; the default takes them all.
    fn send_control(&self, _flags: usize, _cmsgs: &[(i32, i32, alloc::vec::Vec<u8>)]) -> SysResult {
        Ok(0)
    }
    /// What a send that may not wait answers when the socket said `EAGAIN`:
    /// `EAGAIN` itself, but `ENOBUFS` on RDS, where it means the receiver
    /// is congested (`rds_cong_wait`).
    fn send_full_errno(&self) -> LxError {
        LxError::EAGAIN
    }
    /// `MSG_MORE` of the send that follows: a datagram socket keeps
    /// what it is given until a send without it (`UDP_CORK` for one
    /// send).
    fn send_more(&self, _more: bool) {}
    /// `MSG_EOR` of the send that just queued all it was given: a stream
    /// adds nothing more to the segment that ends it (`tcp_eor_send`).
    fn send_eor(&self) {}
    /// `MSG_ZEROCOPY` of a send that queued something, on a socket with
    /// `SO_ZEROCOPY`: it is told of on the error queue once sent.
    fn send_zerocopy(&self) {}
    /// Whether a `MSG_ZEROCOPY` send lends its pages: each element of
    /// the send is a frag (`SO_ZEROCOPY` on a stream that has a device).
    fn zerocopy_frags(&self) -> bool {
        false
    }
    /// `tcp_read_sock`: the next byte is the urgent one, where a
    /// `splice` from the socket stops with nothing.
    fn at_urgent_mark(&self) -> bool {
        false
    }
    /// The oldest of the error queue, for `MSG_ERRQUEUE`: the level, the
    /// type and the bytes of its control message (a `sock_extended_err`
    /// and the offender's address). `None` when it is empty.
    fn recv_err(&self) -> Option<(i32, i32, alloc::vec::Vec<u8>)> {
        None
    }
    /// [`recv_err`](Self::recv_err) with all the control messages of the
    /// entry, and whether its packet was cut (`MSG_TRUNC`).
    #[allow(clippy::type_complexity)]
    fn recv_err_all(&self) -> Option<(alloc::vec::Vec<(i32, i32, alloc::vec::Vec<u8>)>, bool)> {
        self.recv_err().map(|m| (alloc::vec![m], false))
    }
    /// Wait until a send of a `need`-byte message would not block, for a
    /// blocking `sendmsg` that got `EAGAIN`. `None`: the socket has no wait
    /// of its own, and `POLLOUT` is the answer.
    async fn wait_send_room(&self, _need: usize) -> Option<LxResult<()>> {
        None
    }
    /// `recvmsg`: read (or, with `peek`, peek) into `data`, and take the
    /// file descriptors the peer attached via `SCM_RIGHTS` to what was
    /// read, detached with the bytes so that no other read can take them.
    /// What the caller does not install it drops, as `scm_detach_fds`
    /// does, with `MSG_CTRUNC`.
    ///
    /// `flags.trunc` (`MSG_TRUNC`) is a request a socket may ignore: only a
    /// message socket that keeps its records whole answers with a record's
    /// full length.
    ///
    /// `flags.dontwait` (`MSG_DONTWAIT`): a socket whose read cannot be told
    /// not to block is asked first whether a read would block, and a "yes"
    /// is `EAGAIN`. A second reader taking the data between the two looks
    /// makes this call wait for more, as a racing `poll` + `read` would.
    async fn recv_msg(
        &self,
        data: &mut [u8],
        flags: RecvFlags,
    ) -> (SysResult, Endpoint, alloc::vec::Vec<Arc<dyn FileLike>>) {
        if flags.dontwait {
            let (readable, _, error) = self.poll(PollEvents::IN);
            if !readable && !error {
                let nobody = Endpoint::Unix(alloc::string::String::new());
                return (Err(LxError::EAGAIN), nobody, alloc::vec::Vec::new());
            }
        }
        let (read, from) = if flags.peek {
            self.peek(data).await
        } else {
            self.read(data).await
        };
        (read, from, alloc::vec::Vec::new())
    }
    /// Set a socket option.
    ///
    /// We don't yet plumb most options into the smoltcp sockets, but the common
    /// ones that applications set (apk's HTTPS client sets several before a
    /// download) are well-known and harmless to accept: returning success is the
    /// correct, lenient behaviour — failing them would make clients abort. We
    /// recognise the standard option names so the log stays quiet for them and
    /// only note a genuinely unknown option, instead of crying "unimplemented"
    /// on every ordinary `SO_*`/`TCP_*` call (which was a red herring while
    /// debugging download failures). The data path is unchanged.
    fn setsockopt(&self, level: usize, opt: usize, data: &[u8]) -> SysResult {
        setsockopt_unstored(self, level, opt, data)
    }
    /// missing documentation
    fn ioctl(&self, _request: usize, _arg1: usize, _arg2: usize, _arg3: usize) -> SysResult {
        warn!("ioctl is unimplemented for this socket");
        Ok(0)
    }
    /// Get Socket recv and send buffer capacity
    fn get_buffer_capacity(&self) -> Option<(usize, usize)> {
        None
    }
    /// Get Socket Type
    fn socket_type(&self) -> Option<SocketType> {
        None
    }
    /// `getsockopt(SO_ERROR)`: return and clear the pending socket error (0 if none).
    fn take_so_error(&self) -> i32 {
        0
    }
    /// `getsockopt(SO_REUSEADDR)`: current flag. Default false (Linux default);
    /// TCP overrides with the value `setsockopt` stored.
    fn so_reuseaddr(&self) -> bool {
        false
    }
    /// `getsockopt(SO_BROADCAST)`: current flag. Default false.
    fn so_broadcast(&self) -> bool {
        false
    }
    /// `getsockopt(SO_KEEPALIVE)`: current flag. Default false.
    fn so_keepalive(&self) -> bool {
        false
    }
    /// `getsockopt(SO_REUSEPORT)`: current flag. Default false.
    fn so_reuseport(&self) -> bool {
        false
    }
    /// `getsockopt(SO_LINGER)`: `(l_onoff, l_linger)`. Default off.
    fn so_linger(&self) -> (bool, i32) {
        (false, 0)
    }
    /// `getsockopt(SO_RCVLOWAT)`: Linux's default `sk_rcvlowat`, 1.
    fn so_rcvlowat(&self) -> u32 {
        1
    }
    /// `getsockopt(SO_NO_CHECK)`: off by default.
    fn so_no_check(&self) -> bool {
        false
    }
    /// `getsockopt(SO_RCVTIMEO)`: 16-byte `struct timeval`. Default zero.
    fn so_rcvtimeo(&self) -> [u8; 16] {
        [0; 16]
    }
    /// `getsockopt(SO_SNDTIMEO)`: 16-byte `struct timeval`. Default zero.
    fn so_sndtimeo(&self) -> [u8; 16] {
        [0; 16]
    }
    /// `getsockopt(TCP_KEEPIDLE)`. Default 7200.
    fn tcp_keepidle(&self) -> Option<u32> {
        None
    }
    /// `getsockopt(TCP_KEEPINTVL)`. Default 75.
    fn tcp_keepintvl(&self) -> Option<u32> {
        None
    }
    /// `getsockopt(TCP_KEEPCNT)`. Default 9.
    fn tcp_keepcnt(&self) -> Option<u32> {
        None
    }
    /// `getsockopt` of an `IPPROTO_TCP` option the socket answers itself
    /// (`TCP_INFO`, `TCP_MAXSEG`...): `None` for one it does not.
    fn tcp_getsockopt(&self, _opt: usize) -> Option<LxResult<alloc::vec::Vec<u8>>> {
        None
    }
    /// Have what [`tcp_getsockopt`](Self::tcp_getsockopt) says of the
    /// connection be fresh: a socket whose connection is somewhere else
    /// asks for it, and waits a little for the answer.
    async fn tcp_refresh(&self) {}
    /// After a `setsockopt` of TCP at `level` and `opt`: wait a little
    /// for a socket whose connection is somewhere else to hear what the
    /// option makes of it (`TCP_NOTSENT_LOWAT`: what a write may take).
    async fn tcp_settle(&self, _level: usize, _opt: usize) {}
    /// Whether a send may open a connection
    /// ([`fastopen_send`](Self::fastopen_send)): TCP alone. Asked first, as
    /// that question is a boxed future even for a socket that says no.
    fn opens_with_send(&self) -> bool {
        false
    }
    /// A send of TCP that opens the connection (`tcp_sendmsg_fastopen`):
    /// one with `MSG_FASTOPEN` (`fastopen`), or the first of a socket
    /// whose `TCP_FASTOPEN_CONNECT` connect waits for it. `Some` with how
    /// many of `data` the SYN carries, a blocking one once the connection
    /// is made (the caller sends the rest as any send), or with the error;
    /// `None` for a send that is no such thing, which the caller makes as
    /// any. `nonblock` is `MSG_DONTWAIT` or `O_NONBLOCK`.
    /// Only for a socket that [may open one](Self::opens_with_send).
    async fn fastopen_send(
        &self,
        _data: &[u8],
        _to: Option<Endpoint>,
        _fastopen: bool,
        _nonblock: bool,
    ) -> Option<SysResult> {
        None
    }
    /// `getsockopt(IP_HDRINCL)`: whether the caller supplies the IPv4 header.
    /// Default false; raw AF_INET overrides.
    fn ip_hdrincl(&self) -> bool {
        false
    }
    /// `getsockopt(IP_TOS)`. Default 0.
    fn ip_tos(&self) -> u32 {
        0
    }
    /// `getsockopt(IP_TTL)`. Default 64.
    fn ip_ttl(&self) -> u32 {
        64
    }
    /// `getsockopt(IP_MULTICAST_TTL)`. Default 1.
    fn ip_multicast_ttl(&self) -> u32 {
        1
    }
    /// `getsockopt(IP_MULTICAST_LOOP)`. Default true.
    fn ip_multicast_loop(&self) -> bool {
        true
    }
    /// `getsockopt(IP_MULTICAST_IF)` as `in_addr` (network order word). Default 0.
    fn ip_multicast_if(&self) -> u32 {
        0
    }
    /// `getsockopt(TCP_NODELAY)`: Nagle disabled. Default false; TCP overrides.
    fn tcp_nodelay(&self) -> bool {
        false
    }
    /// True only for real `IPPROTO_TCP` sockets (`ServedTcpSocket`).
    /// `SOCK_STREAM` alone is not enough (AF_UNIX streams are not TCP).
    fn is_tcp(&self) -> bool {
        false
    }
    /// True for AF_INET / AF_INET6 sockets that speak `IPPROTO_IP` options
    /// (TCP/UDP/ICMP/raw). AF_UNIX / netlink / AF_PACKET stay false.
    fn is_inet(&self) -> bool {
        false
    }
    /// True for `SOCK_RAW` IPv4 that may set/get `IP_HDRINCL`.
    fn is_raw_ipv4(&self) -> bool {
        false
    }
    /// `getsockopt(SO_DOMAIN)`: `AF_*` this socket was opened with.
    fn so_domain(&self) -> Option<u32> {
        None
    }
    /// `getsockopt(SO_PROTOCOL)`: protocol number from `socket(2)`.
    fn so_protocol(&self) -> Option<u32> {
        None
    }
    /// Flags for the last `recv`/`recvmsg` (e.g. `MSG_TRUNC`); cleared on take.
    fn take_msg_flags(&self) -> i32 {
        0
    }
    /// What the last read has to say beside its bytes, to a `recvmsg`
    /// with room for control messages: the level, the type and the `int`
    /// of each (the hops an ICMPv6 message had left, for a socket that
    /// was asked to say).
    fn recv_cmsgs(&self) -> alloc::vec::Vec<(i32, i32, i32)> {
        alloc::vec::Vec::new()
    }
    /// The same, of messages that are no `int`: the level, the type and
    /// the bytes of each (`IP_PKTINFO`'s `struct in_pktinfo`,
    /// `IP_ORIGDSTADDR`'s `struct sockaddr_in`), after those.
    fn recv_cmsg_bytes(&self) -> alloc::vec::Vec<(i32, i32, alloc::vec::Vec<u8>)> {
        alloc::vec::Vec::new()
    }
    /// What the socket says an option is, of a level that only sockets
    /// of some family have and `getsockopt` keeps no table for (IPv6's,
    /// ICMPv6's): its bytes, or `None` when the socket has no such
    /// option (`ENOPROTOOPT`).
    fn getsockopt_own(&self, _level: usize, _opt: usize) -> Option<alloc::vec::Vec<u8>> {
        None
    }
    /// `getsockopt(SOL_PACKET, opt)` of a packet socket, `input` being what
    /// the caller's buffer held (`PACKET_HDRLEN` reads a version there).
    fn getsockopt_packet(&self, _opt: usize, _input: &[u8]) -> LxResult<alloc::vec::Vec<u8>> {
        Err(LxError::ENOPROTOOPT)
    }
}

/// Stored `SOL_SOCKET` / `IPPROTO_IP` knobs for inet sockets that used to
/// accept set as a no-op while get always answered the defaults (ICMP, raw).
#[derive(Debug, Clone)]
pub(crate) struct StoredInetOpts {
    pub reuse_addr: bool,
    pub broadcast: bool,
    pub keepalive: bool,
    pub reuse_port: bool,
    pub linger_on: bool,
    pub linger_sec: i32,
    pub rcv_timeo: [u8; 16],
    pub snd_timeo: [u8; 16],
    pub ip_tos: u32,
    pub ip_ttl: u32,
    pub mcast_ttl: u32,
    pub mcast_loop: bool,
    pub mcast_if: u32,
}

impl Default for StoredInetOpts {
    fn default() -> Self {
        Self {
            reuse_addr: false,
            broadcast: false,
            keepalive: false,
            reuse_port: false,
            linger_on: false,
            linger_sec: 0,
            rcv_timeo: [0; 16],
            snd_timeo: [0; 16],
            ip_tos: 0,
            ip_ttl: 64,
            mcast_ttl: 1,
            mcast_loop: true,
            mcast_if: 0,
        }
    }
}

impl StoredInetOpts {
    /// Apply a common inet sockopt. `Some` = handled (incl. errors);
    /// `None` = caller should keep going (e.g. raw `IP_HDRINCL`).
    pub fn try_setsockopt(&mut self, level: usize, opt: usize, data: &[u8]) -> Option<SysResult> {
        const SOL_SOCKET: usize = 1;
        const IPPROTO_IP: usize = 0;
        const IPPROTO_TCP: usize = 6;
        if level == SOL_SOCKET && matches!(opt, 3 | 4 | 30 | 38 | 39) {
            return Some(Err(LxError::ENOPROTOOPT));
        }
        if level == IPPROTO_TCP {
            return Some(Err(LxError::ENOPROTOOPT));
        }
        if level == SOL_SOCKET {
            match opt {
                2 | 6 | 9 | 15 => {
                    if data.len() < 4 {
                        return Some(Err(LxError::EINVAL));
                    }
                    let on = u32::from_ne_bytes([data[0], data[1], data[2], data[3]]) != 0;
                    match opt {
                        2 => self.reuse_addr = on,
                        6 => self.broadcast = on,
                        9 => self.keepalive = on,
                        _ => self.reuse_port = on,
                    }
                    return Some(Ok(0));
                }
                13 => {
                    if data.len() < 8 {
                        return Some(Err(LxError::EINVAL));
                    }
                    self.linger_on = i32::from_ne_bytes([data[0], data[1], data[2], data[3]]) != 0;
                    self.linger_sec = i32::from_ne_bytes([data[4], data[5], data[6], data[7]]);
                    return Some(Ok(0));
                }
                20 | 21 => {
                    let tv = match sockopt_timeval(data) {
                        Ok(tv) => tv,
                        Err(e) => return Some(Err(e)),
                    };
                    if opt == 20 {
                        self.rcv_timeo = tv;
                    } else {
                        self.snd_timeo = tv;
                    }
                    return Some(Ok(0));
                }
                _ => {}
            }
        }
        if level == IPPROTO_IP {
            // Leave HDRINCL to the caller (raw only).
            if opt == 3 {
                return None;
            }
            if matches!(opt, 1 | 2 | 32 | 33 | 34) {
                let val = if data.len() >= 4 {
                    u32::from_ne_bytes([data[0], data[1], data[2], data[3]])
                } else if !data.is_empty() {
                    u32::from(data[0])
                } else {
                    return Some(Err(LxError::EINVAL));
                };
                match opt {
                    1 => self.ip_tos = val,
                    2 => self.ip_ttl = val,
                    32 => self.mcast_if = val,
                    33 => self.mcast_ttl = val,
                    _ => self.mcast_loop = val != 0,
                }
                return Some(Ok(0));
            }
        }
        None
    }
}

/// `net.core.wmem_default` and `net.core.rmem_default`: the `SO_SNDBUF` and
/// `SO_RCVBUF` of a socket nothing has set them on.
pub const MEM_DEFAULT: usize = 212_992;

/// `setsockopt` for an option the socket keeps nowhere: the answers of
/// [`Socket::setsockopt`] when a socket does not say otherwise, for one that
/// keeps a few options itself and has this say the rest.
pub(crate) fn setsockopt_unstored<S: Socket + ?Sized>(
    socket: &S,
    level: usize,
    opt: usize,
    data: &[u8],
) -> SysResult {
    const SOL_SOCKET: usize = 1;
    const IPPROTO_IP: usize = 0;
    const IPPROTO_TCP: usize = 6;
    const IP_HDRINCL: usize = 3;
    // Read-only SOL_SOCKET options — Linux rejects set with ENOPROTOOPT.
    if level == SOL_SOCKET && matches!(opt, 3 | 4 | 19 | 30 | 38 | 39) {
        // SO_TYPE / SO_ERROR / SO_SNDLOWAT / SO_ACCEPTCONN / SO_PROTOCOL /
        // SO_DOMAIN. `sock_setsockopt` answers `SO_SNDLOWAT` with
        // `-ENOPROTOOPT` outright: the send low-water mark is fixed at 1.
        return Err(LxError::ENOPROTOOPT);
    }
    // `do_tcp_setsockopt` is TCP-only; other families must not swallow TCP_*.
    if level == IPPROTO_TCP && !socket.is_tcp() {
        return Err(LxError::ENOPROTOOPT);
    }
    // `do_ip_setsockopt` is inet-only; IP_HDRINCL further needs SOCK_RAW IPv4.
    if level == IPPROTO_IP {
        if !socket.is_inet() {
            return Err(LxError::ENOPROTOOPT);
        }
        if opt == IP_HDRINCL && !socket.is_raw_ipv4() {
            return Err(LxError::ENOPROTOOPT);
        }
    }
    check_setsockopt_len(level, opt, data)?;
    let known = match level {
        // SO_REUSEADDR, BROADCAST, SNDBUF, RCVBUF, KEEPALIVE, LINGER,
        // REUSEPORT, RCVTIMEO, SNDTIMEO — the usual setsockopt traffic.
        SOL_SOCKET => matches!(opt, 2 | 6 | 7 | 8 | 9 | 13 | 15 | 20 | 21),
        // TCP_NODELAY, TCP_KEEPIDLE/CNT/INTVL, TCP_CONGESTION.
        IPPROTO_TCP => matches!(opt, 1 | 4 | 5 | 6 | 13),
        // IP_TOS, IP_TTL, IP_HDRINCL, multicast knobs.
        IPPROTO_IP => matches!(opt, 1 | 2 | 3 | 32 | 33 | 34 | 35),
        _ => false,
    };
    if !known {
        debug!(
            "setsockopt: accepting unhandled level={} opt={}",
            level, opt
        );
    }
    Ok(0)
}

/// The `struct timeval` a `SO_RCVTIMEO` or `SO_SNDTIMEO` is set to, as
/// [`sockopt_deadline`] reads it. `tv_usec` must be in `0..1_000_000`,
/// and outside it `sock_set_timeout` answers `EDOM`, not `EINVAL`.
pub(crate) fn sockopt_timeval(data: &[u8]) -> LxResult<[u8; 16]> {
    if data.len() < 16 {
        return Err(LxError::EINVAL);
    }
    let mut tv = [0u8; 16];
    tv.copy_from_slice(&data[..16]);
    let usec = i64::from_ne_bytes([tv[8], tv[9], tv[10], tv[11], tv[12], tv[13], tv[14], tv[15]]);
    if !(0..1_000_000).contains(&usec) {
        return Err(LxError::EDOM);
    }
    // `sock_set_timeout`: a negative `tv_sec` is a timeout of nothing at
    // all, so the wait ends at once with `EAGAIN`, where `{0, 0}` is no
    // timeout. Kept as [`NO_WAIT_SEC`], and read back as `{0, 0}`
    // ([`sockopt_timeval_out`]), as Linux reads back a zero timeout.
    let sec = i64::from_ne_bytes([tv[0], tv[1], tv[2], tv[3], tv[4], tv[5], tv[6], tv[7]]);
    if sec < 0 {
        tv[..8].copy_from_slice(&NO_WAIT_SEC.to_ne_bytes());
        tv[8..].copy_from_slice(&0i64.to_ne_bytes());
    }
    Ok(tv)
}

/// The `tv_sec` a stored timeout holds when it was set negative: no wait.
const NO_WAIT_SEC: i64 = i64::MIN;

/// A stored `SO_RCVTIMEO` / `SO_SNDTIMEO` as `getsockopt` reports it.
pub fn sockopt_timeval_out(tv: [u8; 16]) -> [u8; 16] {
    if tv[..8] == NO_WAIT_SEC.to_ne_bytes() {
        [0; 16]
    } else {
        tv
    }
}

/// Minimum `optlen` for a known sockopt before we accept it as a no-op.
///
/// Linux rejects short buffers with `EINVAL` (`sock_setsockopt` /
/// `do_tcp_setsockopt`); accepting 0–3 bytes for an `int` option used to
/// succeed silently.
pub(crate) fn check_setsockopt_len(level: usize, opt: usize, data: &[u8]) -> LxResult<()> {
    const SOL_SOCKET: usize = 1;
    const IPPROTO_IP: usize = 0;
    const IPPROTO_TCP: usize = 6;
    let need = match (level, opt) {
        (SOL_SOCKET, 13) => 8,                     // struct linger
        (SOL_SOCKET, 20 | 21) => 16,               // struct timeval
        (SOL_SOCKET, 2 | 6 | 7 | 8 | 9 | 15) => 4, // int options
        (IPPROTO_TCP, 1 | 4 | 5 | 6) => 4,         // int TCP_* (not CONGESTION)
        // The IP level is NOT the socket level: `do_ip_setsockopt` reads the
        // value from four bytes when it has them and from ONE when it does
        // not --
        //     if (optlen >= sizeof(int)) { ... get_user(val, ...) }
        //     else if (optlen >= sizeof(char)) { ... val = (int) ucval; }
        // -- so `setsockopt(fd, IPPROTO_IP, IP_TTL, "\100", 1)` is an
        // ordinary call, and demanding four bytes refused it. IP_TOS (1),
        // IP_TTL (2), IP_HDRINCL (3) and IP_MULTICAST_TTL (33) all go through
        // that path.
        (IPPROTO_IP, 1 | 2 | 3 | 33 | 34) => 1, // TOS/TTL/HDRINCL/mcast TTL/LOOP
        // IP_MULTICAST_IF (32) takes an address; IP_ADD_MEMBERSHIP (35) a
        // `struct ip_mreq` (not LOOP — that is 34).
        (IPPROTO_IP, 32 | 35) => 4,
        _ => 0,
    };
    if need > 0 && data.len() < need {
        return Err(LxError::EINVAL);
    }
    Ok(())
}

#[cfg(test)]
mod setsockopt_len_tests {
    use super::check_setsockopt_len;
    use crate::error::LxError;

    #[test]
    fn a_short_int_optlen_is_einval() {
        // SO_KEEPALIVE = 9; used to succeed with an empty buffer.
        assert_eq!(check_setsockopt_len(1, 9, &[]), Err(LxError::EINVAL));
        assert_eq!(check_setsockopt_len(1, 9, &[1]), Err(LxError::EINVAL));
        assert_eq!(check_setsockopt_len(1, 9, &1u32.to_ne_bytes()), Ok(()));
        // TCP_KEEPIDLE = 4
        assert_eq!(check_setsockopt_len(6, 4, &[1, 0]), Err(LxError::EINVAL));
        assert_eq!(check_setsockopt_len(6, 4, &7200u32.to_ne_bytes()), Ok(()));
        // timeval needs 16
        assert_eq!(check_setsockopt_len(1, 20, &[0u8; 8]), Err(LxError::EINVAL));
        assert_eq!(check_setsockopt_len(1, 20, &[0u8; 16]), Ok(()));
    }

    /// The IP level takes a one-byte value where the socket level does not:
    /// `do_ip_setsockopt` falls back to reading an `unsigned char`. Demanding
    /// four bytes there refused `setsockopt(fd, IPPROTO_IP, IP_TTL, "\100", 1)`,
    /// which is how a caller with a `char` has always set it.
    #[test]
    fn the_ip_level_reads_a_lone_byte_where_the_socket_level_will_not() {
        for opt in [1, 2, 3, 33] {
            assert_eq!(check_setsockopt_len(0, opt, &[64]), Ok(()), "opt {}", opt);
            assert_eq!(
                check_setsockopt_len(0, opt, &64u32.to_ne_bytes()),
                Ok(()),
                "opt {}",
                opt
            );
            // Nothing to read is still nothing to read.
            assert_eq!(check_setsockopt_len(0, opt, &[]), Err(LxError::EINVAL));
        }
        // An address or a `struct ip_mreq` is not an int with a short form.
        assert_eq!(check_setsockopt_len(0, 32, &[1]), Err(LxError::EINVAL));
        assert_eq!(check_setsockopt_len(0, 35, &[1]), Err(LxError::EINVAL));
        // And the socket level keeps its four-byte minimum.
        assert_eq!(check_setsockopt_len(1, 9, &[1]), Err(LxError::EINVAL));
    }
}

downcast_rs::impl_downcast!(sync Socket);

/*
bitflags::bitflags! {
    /// Socket flags
    #[derive(Default)]
    struct SocketFlags: usize {
        const SOCK_NONBLOCK = 0x800;
        const SOCK_CLOEXEC = 0x80000;
    }
}

impl From<SocketFlags> for OpenOptions {
    fn from(flags: SocketFlags) -> OpenOptions {
        OpenOptions {
            nonblock: flags.contains(SocketFlags::SOCK_NONBLOCK),
            close_on_exec: flags.contains(SocketFlags::SOCK_CLOEXEC),
        }
    }
}
*/

/// One `/proc/net/{tcp,udp}` address cell: the IPv4 bytes read as a
/// little-endian u32 in hex, a colon, then the port in hex — the exact
/// encoding `netstat`/`ss` parse (127.0.0.1:53 → "0100007F:0035").
/// Non-IPv4 addresses render as unspecified; `/proc/net/tcp` is the
/// IPv4 table on Linux too.
fn proc_net_hex_addr(addr: zcore_drivers::wire::IpAddress, port: u16) -> alloc::string::String {
    use zcore_drivers::wire::IpAddress;
    let v4 = match addr {
        IpAddress::Ipv4(a) => u32::from_le_bytes(a.0),
        _ => 0,
    };
    alloc::format!("{:08X}:{:04X}", v4, port)
}

/// Which of a protocol's two tables: `/proc/net/tcp` or `/proc/net/tcp6`,
/// `/proc/net/udp` or `/proc/net/udp6`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ProcNetFamily {
    V4,
    V6,
}

impl ProcNetFamily {
    /// The table a socket of the stack that runs as a process is in: the
    /// one of the family it was opened with.
    fn of_served(sock: &user_stack::Listed) -> Self {
        if sock.v6 {
            ProcNetFamily::V6
        } else {
            ProcNetFamily::V4
        }
    }

    /// An address cell as this table writes it.
    fn cell(self, addr: zcore_drivers::wire::IpAddress, port: u16) -> alloc::string::String {
        match self {
            ProcNetFamily::V4 => proc_net_hex_addr(addr, port),
            ProcNetFamily::V6 => proc_net_hex_addr6(addr, port),
        }
    }

    /// The names of the two address columns, as wide as the cells.
    fn columns(self) -> &'static str {
        match self {
            ProcNetFamily::V4 => "local_address rem_address  ",
            ProcNetFamily::V6 => {
                "local_address                         remote_address                       "
            }
        }
    }
}

/// One `/proc/net/{tcp6,udp6}` address cell: the sixteen bytes as four
/// u32 read little-endian, each in hex, a colon, then the port in hex --
/// what `netstat` parses (`::1` port 22 is
/// "00000000000000000000000001000000:0016"). An IPv4 address is written
/// the way an `AF_INET6` socket says one, `::ffff:a.b.c.d`, and no address
/// is `::`.
fn proc_net_hex_addr6(addr: zcore_drivers::wire::IpAddress, port: u16) -> alloc::string::String {
    use core::fmt::Write;
    use zcore_drivers::wire::IpAddress;
    let mut bytes = [0u8; 16];
    match addr {
        IpAddress::Ipv6(a) => bytes = a.0,
        IpAddress::Ipv4(a) if !a.is_unspecified() => {
            bytes[10] = 0xff;
            bytes[11] = 0xff;
            bytes[12..].copy_from_slice(&a.0);
        }
        _ => {}
    }
    let mut cell = alloc::string::String::with_capacity(37);
    for word in [0, 4, 8, 12] {
        let word = u32::from_le_bytes([
            bytes[word],
            bytes[word + 1],
            bytes[word + 2],
            bytes[word + 3],
        ]);
        let _ = write!(cell, "{:08X}", word);
    }
    let _ = write!(cell, ":{:04X}", port);
    cell
}

/// `/proc/net/tcp` rendered from the live smoltcp socket set, in the layout
/// of Documentation/networking/proc_net_tcp.rst. The queue/timer columns are
/// zeros (not tracked at this granularity) and the socket's slot number
/// doubles as the inode column — unique per row, which is all `netstat -t`
/// needs to list connections.
///
/// After them come the stream sockets whose stack is a process
/// ([`user_stack`]), which are not in that set: the ones the kernel made
/// for the programs that asked for that stack, or for every program on a
/// boot where that stack is the machine's network ([`user_stack::boot`]).
///
/// The sockets that have an IPv6 address, and the `AF_INET6` ones of the
/// stack that runs as a process, are not here: they are
/// [`proc_net_tcp6_content`]'s.
pub fn proc_net_tcp_content() -> alloc::string::String {
    proc_net_tcp_of(ProcNetFamily::V4, &netns::current().link().listed_streams())
}

/// `/proc/net/tcp6`: the same table for the sockets of the other family,
/// with its wider addresses. `netstat` reads both, and said that this one
/// was missing each time it ran.
pub fn proc_net_tcp6_content() -> alloc::string::String {
    proc_net_tcp_of(ProcNetFamily::V6, &netns::current().link().listed_streams())
}

/// One of the two tables of TCP, with `served` the sockets of the stack
/// that runs as a process: the ones of the table's family are listed.
fn proc_net_tcp_of(family: ProcNetFamily, served: &[user_stack::Listed]) -> alloc::string::String {
    use core::fmt::Write;
    let mut s = alloc::format!(
        "  sl  {} st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n",
        family.columns()
    );
    let served = served
        .iter()
        .filter(|sock| ProcNetFamily::of_served(sock) == family);
    for (i, sock) in served.enumerate() {
        let _ = writeln!(
            s,
            "{:4}: {} {} {:02X} 00000000:{:08X} 00:00000000 00000000     0        0 {} 1 0000000000000000 100 0 0 10 0",
            i,
            family.cell(sock.local.addr, sock.local.port),
            proc_net_peer(family, sock.remote),
            sock.state,
            sock.unread,
            1000 + i,
        );
    }
    s
}

/// The peer's cell of a served socket's row: nobody when it has none.
fn proc_net_peer(
    family: ProcNetFamily,
    peer: Option<zcore_drivers::wire::IpEndpoint>,
) -> alloc::string::String {
    match peer {
        Some(peer) => family.cell(peer.addr, peer.port),
        None => family.cell(zcore_drivers::wire::IpAddress::Unspecified, 0),
    }
}

/// `/proc/net/udp` from the live smoltcp socket set. UDP rows carry state 07
/// (TCP_CLOSE) like Linux does for unconnected datagram sockets.
///
/// After them come the datagram sockets whose stack is a process, as in
/// [`proc_net_tcp_content`]: the ones that have a port, with their peer
/// and state 01 when they are connected, and the bytes they hold unread.
/// The sockets of the other family are [`proc_net_udp6_content`]'s.
pub fn proc_net_udp_content() -> alloc::string::String {
    proc_net_udp_of(
        ProcNetFamily::V4,
        &netns::current().link().listed_datagrams(),
    )
}

/// `/proc/net/udp6`: as [`proc_net_tcp6_content`].
pub fn proc_net_udp6_content() -> alloc::string::String {
    proc_net_udp_of(
        ProcNetFamily::V6,
        &netns::current().link().listed_datagrams(),
    )
}

/// One of the two tables of UDP, with `served` the sockets of the stack
/// that runs as a process: the ones of the table's family are listed.
fn proc_net_udp_of(family: ProcNetFamily, served: &[user_stack::Listed]) -> alloc::string::String {
    use core::fmt::Write;
    let mut s = alloc::format!(
        "  sl  {} st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n",
        family.columns()
    );
    let served = served
        .iter()
        .filter(|sock| ProcNetFamily::of_served(sock) == family);
    for (i, sock) in served.enumerate() {
        let _ = writeln!(
            s,
            "{:4}: {} {} {:02X} 00000000:{:08X} 00:00000000 00000000     0        0 {} 2 0000000000000000 0",
            i,
            family.cell(sock.local.addr, sock.local.port),
            proc_net_peer(family, sock.remote),
            sock.state,
            sock.unread,
            1000 + i,
        );
    }
    s
}

#[cfg(test)]
mod proc_net_tests {
    use super::*;
    use zcore_drivers::wire::Ipv4Address;

    #[test]
    fn hex_addr_is_little_endian_ipv4_and_hex_port() {
        // The canonical example from proc_net_tcp.rst: 127.0.0.1:53.
        let addr = zcore_drivers::wire::IpAddress::Ipv4(Ipv4Address::new(127, 0, 0, 1));
        assert_eq!(proc_net_hex_addr(addr, 53), "0100007F:0035");
        let any = zcore_drivers::wire::IpAddress::Ipv4(Ipv4Address::UNSPECIFIED);
        assert_eq!(proc_net_hex_addr(any, 0), "00000000:0000");
    }

    /// The sockets of the stack that runs as a process come after the
    /// kernel's own, in the same columns: `netstat` reads the addresses,
    /// the state and the queues by their place in the line.
    #[test]
    fn the_served_sockets_are_rows_of_the_same_tables() {
        use alloc::vec::Vec;
        use user_stack::{Listed, TCP_CLOSE, TCP_ESTABLISHED, TCP_LISTEN};
        use zcore_drivers::wire::{IpAddress, IpEndpoint};
        let at = |a: [u8; 4], port| IpEndpoint::new(IpAddress::Ipv4(Ipv4Address(a)), port);
        let served = [
            Listed {
                local: at([0, 0, 0, 0], 22),
                remote: None,
                state: TCP_LISTEN,
                unread: 0,
                v6: false,
            },
            Listed {
                local: at([10, 0, 9, 15], 49152),
                remote: Some(at([10, 0, 9, 1], 80)),
                state: TCP_ESTABLISHED,
                unread: 0x1234,
                v6: false,
            },
        ];
        // Whatever the kernel's own set holds while other tests run, the
        // served rows are the last two, numbered one after the other.
        let tcp = proc_net_tcp_of(ProcNetFamily::V4, &served);
        let rows: Vec<&str> = tcp.lines().collect();
        assert!(rows[0].starts_with("  sl  local_address rem_address   st tx_queue rx_queue"));
        let (listening, open) = (rows[rows.len() - 2], rows[rows.len() - 1]);
        let (sl, rest) = listening.split_once(": ").unwrap();
        let sl: usize = sl.trim().parse().unwrap();
        assert_eq!(
            rest,
            alloc::format!(
                "00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 {} 1 0000000000000000 100 0 0 10 0",
                1000 + sl
            )
        );
        assert_eq!(
            open,
            alloc::format!(
                "{:4}: 0F09000A:C000 0109000A:0050 01 00000000:00001234 00:00000000 00000000     0        0 {} 1 0000000000000000 100 0 0 10 0",
                sl + 1,
                1001 + sl
            )
        );
        // With none served, the table is as it was.
        assert_eq!(
            proc_net_tcp_of(ProcNetFamily::V4, &[]).lines().count(),
            rows.len() - 2
        );
        // And they are not the other family's.
        assert_eq!(
            proc_net_tcp_of(ProcNetFamily::V6, &served).lines().count(),
            proc_net_tcp_of(ProcNetFamily::V6, &[]).lines().count()
        );

        let served = [
            Listed {
                local: at([0, 0, 0, 0], 68),
                remote: None,
                state: TCP_CLOSE,
                unread: 5,
                v6: false,
            },
            Listed {
                local: at([127, 0, 0, 1], 5353),
                remote: Some(at([10, 0, 9, 1], 53)),
                state: TCP_ESTABLISHED,
                unread: 0,
                v6: false,
            },
        ];
        let udp = proc_net_udp_of(ProcNetFamily::V4, &served);
        let rows: Vec<&str> = udp.lines().collect();
        assert!(rows[0].ends_with("inode ref pointer drops"));
        let (plain, connected) = (rows[rows.len() - 2], rows[rows.len() - 1]);
        let (sl, rest) = plain.split_once(": ").unwrap();
        let sl: usize = sl.trim().parse().unwrap();
        assert_eq!(
            rest,
            alloc::format!(
                "00000000:0044 00000000:0000 07 00000000:00000005 00:00000000 00000000     0        0 {} 2 0000000000000000 0",
                1000 + sl
            )
        );
        assert_eq!(
            connected,
            alloc::format!(
                "{:4}: 0100007F:14E9 0109000A:0035 01 00000000:00000000 00:00000000 00000000     0        0 {} 2 0000000000000000 0",
                sl + 1,
                1001 + sl
            )
        );
    }

    /// An `AF_INET6` socket is a row of the IPv6 tables, whose addresses
    /// are sixteen bytes: the IPv4 address it has is written the way such
    /// a socket says one, and one that has none is `::`.
    #[test]
    fn an_ipv6_socket_is_a_row_of_the_ipv6_tables() {
        use alloc::vec::Vec;
        use user_stack::{Listed, TCP_CLOSE, TCP_ESTABLISHED, TCP_LISTEN};
        use zcore_drivers::wire::{IpAddress, IpEndpoint, Ipv6Address};
        // The cell, as Linux writes `::1` and `netstat` reads it back.
        assert_eq!(
            proc_net_hex_addr6(IpAddress::Ipv6(Ipv6Address::LOOPBACK), 22),
            "00000000000000000000000001000000:0016"
        );
        assert_eq!(
            proc_net_hex_addr6(IpAddress::Unspecified, 0),
            "00000000000000000000000000000000:0000"
        );
        let at = |a: [u8; 4], port| IpEndpoint::new(IpAddress::Ipv4(Ipv4Address(a)), port);
        let served = [
            Listed {
                local: at([0, 0, 0, 0], 22),
                remote: None,
                state: TCP_LISTEN,
                unread: 0,
                v6: true,
            },
            Listed {
                local: at([10, 0, 9, 15], 22),
                remote: Some(at([10, 0, 9, 1], 40000)),
                state: TCP_ESTABLISHED,
                unread: 3,
                v6: true,
            },
            Listed {
                local: at([0, 0, 0, 0], 80),
                remote: None,
                state: TCP_LISTEN,
                unread: 0,
                v6: false,
            },
        ];
        let tcp6 = proc_net_tcp_of(ProcNetFamily::V6, &served);
        let rows: Vec<&str> = tcp6.lines().collect();
        // The header Linux writes, to the space.
        assert_eq!(
            rows[0],
            "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode"
        );
        let (listening, open) = (rows[rows.len() - 2], rows[rows.len() - 1]);
        let (sl, rest) = listening.split_once(": ").unwrap();
        let sl: usize = sl.trim().parse().unwrap();
        assert_eq!(
            rest,
            alloc::format!(
                "00000000000000000000000000000000:0016 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 {} 1 0000000000000000 100 0 0 10 0",
                1000 + sl
            )
        );
        assert_eq!(
            open,
            alloc::format!(
                "{:4}: 0000000000000000FFFF00000F09000A:0016 0000000000000000FFFF00000109000A:9C40 01 00000000:00000003 00:00000000 00000000     0        0 {} 1 0000000000000000 100 0 0 10 0",
                sl + 1,
                1001 + sl
            )
        );
        // The IPv4 socket is the other table's, and only it.
        let tcp = proc_net_tcp_of(ProcNetFamily::V4, &served);
        assert!(tcp.lines().last().unwrap().contains(": 00000000:0050 "));
        assert_eq!(
            tcp.lines().count(),
            proc_net_tcp_of(ProcNetFamily::V4, &[]).lines().count() + 1
        );

        let served = [Listed {
            local: at([0, 0, 0, 0], 5353),
            remote: None,
            state: TCP_CLOSE,
            unread: 0,
            v6: true,
        }];
        let udp6 = proc_net_udp_of(ProcNetFamily::V6, &served);
        let rows: Vec<&str> = udp6.lines().collect();
        assert_eq!(
            rows[0],
            "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops"
        );
        let (_, rest) = rows[rows.len() - 1].split_once(": ").unwrap();
        assert!(rest.starts_with(
            "00000000000000000000000000000000:14E9 00000000000000000000000000000000:0000 07 00000000:00000000 "
        ));
        assert_eq!(
            proc_net_udp_of(ProcNetFamily::V4, &served).lines().count(),
            proc_net_udp_of(ProcNetFamily::V4, &[]).lines().count()
        );
    }
}

/// `/proc/net/unix`: the bound (named + abstract) sockets from the unix
/// registry. Connected-but-unnamed pairs are not registered anywhere, so —
/// unlike Linux — they do not show; the named listeners tools grep for
/// (X11, Wayland, D-Bus paths) all do.
pub fn proc_net_unix_content() -> alloc::string::String {
    use core::fmt::Write;
    let mut s =
        alloc::string::String::from("Num       RefCount Protocol Flags    Type St Inode Path\n");
    for (i, (path, refs, listening)) in unix::registry_snapshot().into_iter().enumerate() {
        // Type 0001 = SOCK_STREAM; St 01 = LISTEN-ish/unconnected.
        let st = if listening { "01" } else { "03" };
        let _ = writeln!(
            s,
            "{:08x}: {:08X} 00000000 00010000 0001 {} {} {}",
            i,
            refs,
            st,
            2000 + i,
            path,
        );
    }
    s
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_arpreq_says_an_address_where_it_is_and_on_which_card() {
        // `arp -i eth0 -s 10.0.2.77 02:00:00:00:00:77`, as busybox fills it.
        let mut req = [0u8; ARPREQ_LEN];
        req[..2].copy_from_slice(&2u16.to_ne_bytes());
        req[4..8].copy_from_slice(&[10, 0, 2, 77]);
        req[16..18].copy_from_slice(&ARPHRD_ETHER.to_ne_bytes());
        req[18..24].copy_from_slice(&[2, 0, 0, 0, 0, 0x77]);
        req[52..56].copy_from_slice(b"eth0");
        let who = zcore_drivers::wire::IpAddress::v4(10, 0, 2, 77);
        assert_eq!(
            arpreq_said(&req),
            Ok((who, [2, 0, 0, 0, 0, 0x77], Some("eth0")))
        );
        // With no card named, the one whose network it is on is looked for.
        req[52..56].fill(0);
        assert_eq!(arpreq_said(&req).map(|said| said.2), Ok(None));
        // Not an address of IPv4.
        req[..2].copy_from_slice(&10u16.to_ne_bytes());
        assert_eq!(arpreq_said(&req), Err(LxError::EPFNOSUPPORT));
    }

    use super::*;
    use zcore_drivers::wire::Ipv4Address;

    /// Six CPUs reaching the same throttle in the same interval: exactly one
    /// gets the turn.
    ///
    /// The old `load` / compare / `store` gave the turn to all six, which is
    /// the e1000e pile-up in the hardware panic -- one CPU inside `add_route`
    /// holding the smoltcp `iface` lock and the other five spinning on it in
    /// `seed_neighbor`, both reached from this one body.
    #[test]
    fn claim_interval_admits_one_caller_per_interval() {
        let slot = AtomicU64::new(500_000);
        let now = 1_000_000;
        // All six have loaded the same stamp before any of them stores: the
        // interleaving the old `load` / compare / `store` could not survive.
        let winners = (0..6)
            .filter(|_| claim_interval_seen(&slot, 500_000, now, 250_000))
            .count();
        assert_eq!(winners, 1);
        assert_eq!(slot.load(Ordering::Relaxed), now);
    }

    /// The same interleaving, but the stamp the racers read is old enough that
    /// the *next* interval is owed too: the loser must not be handed the turn
    /// by the retry, because the winner has just run the body.
    #[test]
    fn claim_interval_losers_do_not_win_on_the_retry() {
        let slot = AtomicU64::new(0);
        let now = 10_000_000;
        let winners = (0..6)
            .filter(|_| claim_interval_seen(&slot, 0, now, 250_000))
            .count();
        assert_eq!(winners, 1);
    }

    #[test]
    fn claim_interval_refuses_before_the_interval_is_up() {
        let slot = AtomicU64::new(0);
        assert!(claim_interval(&slot, 1_000_000, 250_000));
        assert!(!claim_interval(&slot, 1_000_000 + 249_999, 250_000));
        // The refusals must not move the stamp, or a stream of early callers
        // would push the next real turn out forever.
        assert_eq!(slot.load(Ordering::Relaxed), 1_000_000);
    }

    #[test]
    fn claim_interval_gives_the_turn_again_once_the_interval_elapses() {
        let slot = AtomicU64::new(0);
        assert!(claim_interval(&slot, 1_000_000, 250_000));
        assert!(claim_interval(&slot, 1_250_000, 250_000));
        assert_eq!(slot.load(Ordering::Relaxed), 1_250_000);
    }

    /// A fresh slot reads 0, so during the first interval of uptime the stamp
    /// is indistinguishable from "ran just now" and the turn is refused. That
    /// is the old behaviour kept deliberately: the first caller is a DHCP-time
    /// poll, the work is periodic housekeeping, and it simply happens one
    /// interval later.
    #[test]
    fn claim_interval_waits_out_the_first_interval_of_uptime() {
        let slot = AtomicU64::new(0);
        assert!(!claim_interval(&slot, 1, 250_000));
        assert!(claim_interval(&slot, 250_000, 250_000));
    }

    /// The clock is `u64` micros and never wraps in any plausible uptime, but
    /// the arithmetic is `wrapping_sub` on purpose; keep it that way, because
    /// a plain subtraction here panics in debug rather than merely misjudging.
    #[test]
    fn claim_interval_survives_a_clock_that_went_backwards() {
        let slot = AtomicU64::new(5_000_000);
        // now < last: `wrapping_sub` yields a huge number, so the turn is
        // granted and the stamp is repaired to the new reading.
        assert!(claim_interval(&slot, 1_000, 250_000));
        assert_eq!(slot.load(Ordering::Relaxed), 1_000);
    }

    #[test]
    fn ipv4_placeholder_is_class_e_sentinel() {
        assert!(is_ipv4_placeholder(Ipv4Address::new(240, 0, 0, 0)));
        assert!(!is_ipv4_placeholder(Ipv4Address::new(192, 168, 1, 1)));
        assert!(!is_ipv4_placeholder(Ipv4Address::new(0, 0, 0, 0)));
    }
}

#[cfg(test)]
mod ioctl_arg_tests {
    use super::*;

    #[test]
    fn every_request_with_an_arm_has_a_length_that_fits_the_copy() {
        for request in 0x8900..0x8a00 {
            for ipv6 in [false, true] {
                if let Some((len, _)) = net_ioctl_arg(request, ipv6) {
                    assert!(len != 0 && len <= NET_IOCTL_WORDS * 8, "{:#x}", request);
                }
            }
        }
        // Only the ones that ask are written back to.
        assert_eq!(
            net_ioctl_arg(SIOCGIFADDR, false),
            Some((size_of::<IfReq>(), true))
        );
        assert_eq!(
            net_ioctl_arg(SIOCSIFADDR, false),
            Some((size_of::<IfReq>(), false))
        );
        assert_eq!(net_ioctl_arg(0x89ff, false), None);
    }

    #[test]
    fn a_null_argument_is_efault_and_an_unknown_request_enosys() {
        assert_eq!(
            handle_net_ioctl(SIOCGIFMETRIC, 0, 0, 0, false),
            Err(LxError::EFAULT)
        );
        assert_eq!(
            handle_net_ioctl(SIOCGIFCONF, 0, 0, 0, false),
            Err(LxError::EFAULT)
        );
        assert_eq!(
            handle_net_ioctl(0x89ff, 0, 0, 0, false),
            Err(LxError::ENOSYS)
        );
    }

    #[test]
    fn the_answer_goes_into_the_callers_structure() {
        let _m = super::test_card::a_machine();
        #[allow(unsafe_code)]
        let mut ifr: IfReq = unsafe { core::mem::zeroed() };
        ifr.ifr_name[..4].copy_from_slice(b"eth0");
        ifr.ifr_ifru.ifmetric = 7;
        let at = &mut ifr as *mut IfReq as usize;
        assert_eq!(handle_net_ioctl(SIOCGIFMETRIC, at, 0, 0, false), Ok(0));
        #[allow(unsafe_code)]
        let metric = unsafe { ifr.ifr_ifru.ifmetric };
        assert_eq!(metric, 0);
    }
}

#[cfg(test)]
mod polls_input_tests {
    use super::polls_input;

    /// Only a wait on nothing but sockets leaves the USB input alone.
    #[test]
    fn a_wait_on_sockets_alone_does_not_poll_the_keyboard() {
        assert!(!polls_input(true, false));
        assert!(polls_input(true, true));
        assert!(polls_input(false, true));
        assert!(polls_input(false, false));
    }
}
