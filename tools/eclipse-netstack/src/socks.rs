//! The sockets of the stack: what the kernel asks for a program, and what
//! arrives for one.
//!
//! A program's socket is the kernel's object: the descriptor, its flags,
//! the queue `recvfrom` and `poll` read. What the kernel cannot do is put a
//! datagram on the card or take one off it, and that is what it asks of
//! this process, over a channel, in messages that go one way:
//!
//! ```text
//! all:    0  u32 zero   4  u32 op   8  u64 socket
//! BIND    (kernel to stack)  16  u16 port  18  u8 only  19  u8 zero, or 4 or 6 and then  20  [u8; 16] address
//! SEND    (kernel to stack)  16  [u8; 4] to    20  u16 port  22  u8 hop limit  23  u8 zero  24  the datagram
//! CLOSE   (kernel to stack)
//! DATA    (stack to kernel)  16  one record after another, to the end:
//!             0  u64 socket  8  [u8; 4] from  12  u16 port  14  u16 length  16  the datagram
//! ```
//!
//! little-endian, the addresses as they are written
//! (`linux-object/src/net/user_stack.rs` is the kernel's side, and says
//! the same). A datagram that travels as IPv6 is said the same way with
//! the longer address:
//!
//! ```text
//! SEND6   (kernel to stack)  16  [u8; 16] to   32  u16 port  34  u8 hop limit  35  u8 zero  36  the datagram
//! DATA6   (stack to kernel)  16  one record after another, to the end:
//!             0  u64 socket  8  [u8; 16] from  24  u16 port  26  u16 length  28  the datagram
//! ```
//!
//! A socket's port is one, whichever way a datagram for it travels: what
//! arrives is told in the order it arrived, in a `DATA` or a `DATA6` as
//! each travelled. Unless its `BIND` says the socket is for one version
//! of IP `only` (4 or 6, where 0 is both), as an `AF_INET` socket is and
//! one told `IPV6_V6ONLY`: then what arrives as the other is not its
//! own, and another socket can have the same port for that. A `BIND`
//! that says an address of the machine's is of a socket that was bound
//! to it: it hears what arrives at that address (and at everybody's or a
//! group's), and what it sends leaves from it, whichever address the card
//! would have picked.
//! The kernel numbers the sockets and gives out the ports, so a
//! `BIND` is told, not asked: the stack opens a smoltcp socket on that
//! port and from then on every datagram that arrives for it goes to the
//! kernel, at once, and every `SEND` goes to the card, to travel as many
//! hops as it says (0: as many as smoltcp gives a datagram by itself,
//! which is what a kernel from before the byte had a meaning sends: the
//! socket's options are the kernel's to keep). A `DATA` carries
//! all the datagrams of a turn of the stack, for whichever sockets (its
//! header's socket is zero): the kernel is woken once for them all.
//!
//! A socket that speaks ICMP (what `ping` opens) has no port to open:
//!
//! ```text
//! HEAR    (kernel to stack)
//! ICMP    (kernel to stack)  16  [u8; 4] to  20  u8 hop limit  21  three zero  24  the ICMP message
//! ```
//!
//! While any socket hears, from its `HEAR` to its `CLOSE`, every IPv4
//! packet of ICMP the card brings goes to the kernel whole, as a record of
//! a `DATA` for socket 0 and port 0: which socket it is for is the
//! kernel's to say. An `ICMP` is a message to send for a socket that
//! hears, behind an IPv4 header written here. The stack answers the
//! echoes that arrive, heard or not.
//!
//! A raw socket of any other protocol says which (`RAW`) and sends whole
//! packets (`PACKET`), in [`raw`]; what arrives of its protocol is a
//! record like what is heard of ICMP.
//!
//! A socket that speaks ICMPv6 is told of the same way (`HEAR6`,
//! `ICMP6`, in [`icmp6`]), and what it hears is a record of a `DATA6`;
//! so is what arrives for a raw socket of another protocol of IPv6
//! (`RAW6`, `PACKET6`, in [`raw6`]).
//!
//! Heard or not, too, the stack reads the ICMP messages that say that
//! something it sent was not delivered, and tells the kernel whose it
//! was ([`undelivered`]).
//!
//! A datagram for a group (224.0.0.0/4) leaves like any other, to the
//! card every member hears at. One arrives for the socket that has its
//! port while the machine is a member of the group, which the kernel
//! says ([`groups`]).
//!
//! A stream socket is the same bargain with more to say, and [`tcp`] has
//! it: the connection is a smoltcp socket here, and an `EVENTS` carries
//! what a turn made of every connection.
//!
//! Two more messages go to the kernel that are about no socket: how much
//! the card has carried (`COUNTS`, in [`crate::counts`]), and the IPv6
//! addresses it has (`SIX`, in [`six`]).
//!
//! A [`Stack`] is the interface and those sockets. It makes no system
//! call: whoever has it carries the messages.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use smoltcp::iface::Interface;
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::phy::Device;
use smoltcp::socket::{RawPacketMetadata, RawSocket, RawSocketBuffer};
use smoltcp::socket::{SocketHandle, SocketSet, UdpPacketMetadata, UdpSocket, UdpSocketBuffer};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{IpAddress, IpCidr, IpEndpoint, IpProtocol, IpVersion};
use smoltcp::wire::{Ipv4Address, Ipv4Packet, Ipv4Repr, Ipv6Address};

pub mod groups;
pub mod icmp6;
pub mod isn;
pub mod lease;
pub mod mld;
pub mod more;
pub mod neigh;
pub mod own;
pub mod raw;
pub mod raw6;
pub mod six;
pub mod tcp;
pub mod undelivered;
use groups::{OP_JOIN, OP_LEAVE};
use icmp6::{OP_HEAR6, OP_ICMP6};
use mld::{OP_JOIN6, OP_LEAVE6};
use raw::{OP_PACKET, OP_RAW};
use raw6::{OP_PACKET6, OP_RAW6};
use tcp::{OP_CONNECT, OP_CONNECT6, OP_LISTEN, OP_LISTEN6, OP_LISTEN6ONLY};
use tcp::{OP_SHUTDOWN, OP_WINDOW, OP_WRITE};
use undelivered::{Undelivered, Undelivered6, EV_UNDELIVERED, EV_UNDELIVERED6};

/// The operations of a message.
pub const OP_BIND: u32 = 1;
pub const OP_SEND: u32 = 2;
pub const OP_CLOSE: u32 = 3;
pub const OP_DATA: u32 = 4;
pub const OP_HEAR: u32 = 11;
pub const OP_ICMP: u32 = 12;
pub const OP_SEND6: u32 = 17;
pub const OP_DATA6: u32 = 18;
pub const OP_TAP: u32 = 26;
pub const OP_FRAME: u32 = 27;
pub const OP_FRAMES: u32 = 28;
/// `PING` (kernel to stack, then the same back): asked by the kernel's
/// watch of a stack that has said nothing for a while, to tell a quiet one
/// from a hung one (frozen, deadlocked), which it kills.
pub const OP_PING: u32 = 41;
/// `linux-object/src/net/user_stack.rs` `OP_SOCKOPT`.
pub const OP_SOCKOPT: u32 = 44;
/// `OP_INFO`: the `struct tcp_info` of a connection, answered with an
/// [`EV_INFO`] record of its bytes.
pub const OP_INFO: u32 = 45;
pub const EV_INFO: u16 = 10;
/// `OP_FASTOPEN`: what the next `CONNECT` of the socket opens with, as
/// `sendto(MSG_FASTOPEN)` says it: `16 u8 with an option  17 u8 the old
/// one  18 u8 the cookie's length  19 u8 0`, the cookie, then the bytes
/// its SYN carries. The kernel keeps the cookies, and is told what each
/// SYN-ACK said with an [`EV_FASTOPEN`] before the connection's
/// `CONNECTED`: `number` the peer's MSS, `0 u8 bit 0 the old option, bit
/// 1 the SYN with data was lost  1 u8 try_exp`, then the cookie.
pub const OP_FASTOPEN: u32 = 46;
/// `QUEUE` (the header's socket is the card): what the card's root
/// queueing discipline does to the frames that leave, `16 u32 most
/// packets (u32::MAX: no such limit)  20 u8 fq pacing`.
pub const OP_QUEUE: u32 = 47;

/// What a `QUEUE` says: of which card, the most packets its queue holds,
/// and whether it paces.
pub fn queue_of(m: &[u8]) -> Option<(u64, Option<u32>, bool)> {
    let (op, card) = parse_header(m)?;
    if op != OP_QUEUE || m.len() < HEADER_LEN + 5 {
        return None;
    }
    let most = u32::from_le_bytes(m[HEADER_LEN..HEADER_LEN + 4].try_into().ok()?);
    Some((
        card,
        (most != u32::MAX).then_some(most),
        m[HEADER_LEN + 4] != 0,
    ))
}
/// `ROUTE_METRICS` (the header's socket is the card): what the route to
/// a network says of the way, `16 u8 family (4 or 6)  17 u8 prefix
/// 18 [u8; 16] address  34 u32 mtu  38 u8 mtu locked  39 u32 advmss
/// 43 u32 initcwnd`, each 0 when it says nothing.
pub const OP_ROUTE_METRICS: u32 = 48;

/// What the kernel says of a card of the stack's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardSaid {
    /// Its queueing discipline: the most packets it holds, and whether
    /// it paces ([`OP_QUEUE`]).
    Queue(Option<u32>, bool),
    /// What the route to a network says ([`OP_ROUTE_METRICS`]).
    Route(IpCidr, ::tcp::conn::RouteMetrics),
    /// The longest IP packet it carries now ([`OP_CARD_MTU`]).
    Mtu(u32),
}

/// `CARD_MTU` (the header's socket is the card): the card carries IP
/// packets of up to `16 u32` bytes now.
pub const OP_CARD_MTU: u32 = 49;

/// A `QUEUE` or a `ROUTE_METRICS`: of which card, and what it says.
pub fn card_said(m: &[u8]) -> Option<(u64, CardSaid)> {
    if let Some((card, most, paces)) = queue_of(m) {
        return Some((card, CardSaid::Queue(most, paces)));
    }
    let (op, card) = parse_header(m)?;
    if op == OP_CARD_MTU && m.len() >= HEADER_LEN + 4 {
        let b = &m[HEADER_LEN..HEADER_LEN + 4];
        return Some((card, CardSaid::Mtu(u32::from_le_bytes(b.try_into().ok()?))));
    }
    if op != OP_ROUTE_METRICS || m.len() < HEADER_LEN + 31 {
        return None;
    }
    let b = &m[HEADER_LEN..];
    let word = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let cidr = match b[0] {
        4 => IpCidr::new(
            IpAddress::Ipv4(Ipv4Address::from_bytes(&b[2..6])),
            b[1].min(32),
        ),
        6 => IpCidr::new(
            IpAddress::Ipv6(Ipv6Address::from_bytes(&b[2..18])),
            b[1].min(128),
        ),
        _ => return None,
    };
    let metrics = ::tcp::conn::RouteMetrics {
        mtu: word(18),
        mtu_locked: b[22] != 0,
        advmss: word(23),
        initcwnd: word(27),
    };
    Some((card, CardSaid::Route(cidr, metrics)))
}
pub const EV_FASTOPEN: u16 = 11;
/// `MSG_ZEROCOPY`: the peer has every byte of the send `number`, which the
/// kernel marked with a `SOCKOPT` of [`SOCKOPT_ZEROCOPY`] after it.
pub const EV_ZEROCOPY: u16 = 12;
pub const SOCKOPT_ZEROCOPY: u32 = 0x7e03;
/// `TCP_NOTSENT_LOWAT`: `number` is what a write may take now, as of the
/// byte written `0 u64`; `8 u8` whether `poll` says writable. A `number`
/// of `u32::MAX` says there is no mark any more.
pub const EV_ROOM: u16 = 13;
/// A stamp of `SO_TIMESTAMPING`: `number` its key, `0 u8` its
/// `SCM_TSTAMP_*` (the kernel's `own_opts`).
pub const EV_TSTAMP: u16 = 15;
/// Urgent data: `number` is how many bytes of the stream come before the
/// urgent byte (`tcp_check_urg`), said before the byte itself.
pub const EV_URG: u16 = 16;
/// The counters of `/proc/net/netstat` and `snmp` the stack keeps, of
/// socket 0: each its name's length (`u8`), the name, its value (`u64`).
pub const EV_MIB: u16 = 14;

/// The socket of a `DATA` record that is an IPv4 packet of ICMP, or of a
/// `DATA6` record that is an IPv6 packet of ICMPv6, for whichever sockets
/// hear.
pub const HEARD: u64 = 0;

/// What every message starts with.
pub const HEADER_LEN: usize = 16;
/// Where the datagram starts in `SEND`.
pub const DATAGRAM_AT: usize = 24;
/// What each record of a `DATA` starts with.
pub const RECORD_LEN: usize = 16;
/// Where the datagram starts in `SEND6`.
pub const DATAGRAM6_AT: usize = 36;
/// What each record of a `DATA6` starts with.
pub const RECORD6_LEN: usize = 28;
/// The longest message: a channel's.
pub const MESSAGE_MAX: usize = 65536;

/// The IPv4 and UDP headers a datagram travels behind.
const HEADERS: usize = 20 + 8;
/// The IPv6 and UDP headers one travels behind.
const HEADERS6: usize = 40 + 8;
/// The IPv4 header an ICMP message travels behind.
const IP_HEADER: usize = 20;
/// The hops smoltcp gives a datagram whose socket was told none.
const HOPS: u8 = 64;
/// The datagrams a socket holds between the card and the kernel: as many
/// as a card delivers in one turn, since each turn empties it.
const RX_DATAGRAMS: usize = 64;
/// The datagrams a socket holds on their way to the card, while the card
/// has no room or the neighbour has not said where it is.
const TX_DATAGRAMS: usize = 32;

/// Why a message from the kernel was not done.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// Too short, an operation that is not one, or a group that is not
    /// a group's address.
    Malformed,
    /// A `BIND` for a socket that has a port, or to port 0; a `CONNECT`,
    /// a `LISTEN` or a `HEAR` for a socket that is one already.
    Bind,
    /// A message for a socket there is none of: never bound, or a
    /// connection that is over.
    NoSocket,
    /// A datagram longer than one frame carries.
    TooLong,
    /// A destination that is not on the card's network, with no gateway
    /// to send it through.
    Unreachable,
    /// The socket has [`TX_DATAGRAMS`] waiting already, or a `WRITE`
    /// carries more than the connection was said to take.
    Full,
}

/// A message's operation and socket, when it has both.
pub fn parse_header(m: &[u8]) -> Option<(u32, u64)> {
    if m.len() < HEADER_LEN {
        return None;
    }
    let op = u32::from_le_bytes(m[4..8].try_into().ok()?);
    let sock = u64::from_le_bytes(m[8..16].try_into().ok()?);
    Some((op, sock))
}

/// Make `m` a `DATA` with no records yet.
pub fn start_data(m: &mut Vec<u8>) {
    m.clear();
    m.extend_from_slice(&0u32.to_le_bytes());
    m.extend_from_slice(&OP_DATA.to_le_bytes());
    m.extend_from_slice(&0u64.to_le_bytes());
}

/// Make `m` a `DATA6` with no records yet.
pub fn start_data6(m: &mut Vec<u8>) {
    start_data(m);
    m[4..8].copy_from_slice(&OP_DATA6.to_le_bytes());
}

/// What each frame of a `FRAMES` starts with: its length.
pub const FRAME_RECORD_LEN: usize = 4;

/// Make `m` a `FRAMES` with no frames yet.
pub fn start_frames(m: &mut Vec<u8>) {
    start_data(m);
    m[4..8].copy_from_slice(&OP_FRAMES.to_le_bytes());
}

/// Add `frame`, whole, to the `FRAMES` message `m`.
pub fn push_frame(m: &mut Vec<u8>, frame: &[u8]) {
    m.extend_from_slice(&(frame.len() as u16).to_le_bytes());
    m.extend_from_slice(&[0, 0]);
    m.extend_from_slice(frame);
}

/// Add a record to the `DATA6` message `m`: `data`, from `addr:port`,
/// for socket `sock`.
pub fn push_record6(m: &mut Vec<u8>, sock: u64, addr: [u8; 16], port: u16, data: &[u8]) {
    m.extend_from_slice(&sock.to_le_bytes());
    m.extend_from_slice(&addr);
    m.extend_from_slice(&port.to_le_bytes());
    m.extend_from_slice(&(data.len() as u16).to_le_bytes());
    m.extend_from_slice(data);
}

/// Add a record to the `DATA` message `m`: `data`, from `addr:port`, for
/// socket `sock`.
pub fn push_record(m: &mut Vec<u8>, sock: u64, addr: [u8; 4], port: u16, data: &[u8]) {
    m.extend_from_slice(&sock.to_le_bytes());
    m.extend_from_slice(&addr);
    m.extend_from_slice(&port.to_le_bytes());
    m.extend_from_slice(&(data.len() as u16).to_le_bytes());
    m.extend_from_slice(data);
}

/// What [`Stack::arrived`] put in its message.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Arrived {
    /// Nothing had arrived: there is no message to send.
    Nothing,
    /// Everything that had arrived.
    All,
    /// As much as one message holds, or all there was of one kind: there
    /// is more to ask for.
    More,
}

/// A socket of whole IPv4 packets of ICMP, the longest of `room` bytes,
/// that holds so many that arrived and so many to send.
fn raw(room: usize, arrived: usize, to_send: usize) -> RawSocket<'static> {
    let buffer = |packets: usize| {
        RawSocketBuffer::new(
            vec![RawPacketMetadata::EMPTY; packets],
            vec![0u8; packets * room],
        )
    };
    RawSocket::new(
        IpVersion::Ipv4,
        IpProtocol::Icmp,
        buffer(arrived),
        buffer(to_send),
    )
}

/// A socket that every IPv4 packet of ICMP reaches, whole. It sends
/// nothing.
fn ear(room: usize) -> RawSocket<'static> {
    raw(room, RX_DATAGRAMS, 0)
}

/// A socket that sends whole IPv4 packets of ICMP, and that none reaches:
/// it has no room for one. Each socket that hears has its own, as each
/// datagram socket has its queue: what one program sends to a neighbour
/// that does not answer waits, and is dropped, in nobody else's way.
fn mouth(room: usize) -> RawSocket<'static> {
    raw(room, 0, TX_DATAGRAMS)
}

/// An interface and the sockets the kernel has on it.
pub struct Stack<D: for<'d> Device<'d> + crate::port::Listened> {
    iface: Interface<'static, D>,
    set: SocketSet<'static>,
    /// The datagram sockets.
    socks: BTreeMap<u64, SocketHandle>,
    /// The sockets that hear ICMP, and what each sends by.
    hearing: BTreeMap<u64, SocketHandle>,
    /// A socket that every IPv4 packet of ICMP reaches. What says that
    /// something was not delivered is read off it, and while a socket
    /// hears, all of it goes to the kernel.
    ear: SocketHandle,
    streams: tcp::Streams,
    /// The own TCP, when it is the one ([`own::on`]).
    own: Option<own::Own>,
    /// When the last [`poll`](Self::poll) was.
    now: Instant,
    /// Whether [`arrived`](Self::arrived) has given the kernel bytes for a
    /// program since [`brought_bytes`](Self::brought_bytes) last asked.
    brought: bool,
    /// Where what is not for the card's network goes, when anywhere.
    gateway: Option<Ipv4Address>,
    lease: lease::Leasing,
    six: six::Six,
    /// The other addresses and the routes.
    more: more::More,
    /// How many datagram sockets were given a port so far: of two that
    /// share one, the later takes what is for this machine alone.
    binds: u32,
    /// What smoltcp's count of the changes of its neighbours was when the
    /// kernel was last said them ([`neigh_news`](Self::neigh_news)).
    neigh_said: u32,
    /// The sockets that hear ICMPv6.
    hearing6: icmp6::Hearing6,
    /// The raw sockets of other protocols.
    raws: raw::Raws,
    /// The raw sockets of IPv6 of other protocols than ICMPv6.
    raws6: raw6::Raws6,
    /// The groups the machine is a member of, as the kernel said.
    groups: BTreeSet<Ipv4Address>,
    /// The same of IPv6, and what there is to say of them.
    mld: mld::Mld,
    /// Frames the card received while the kernel listens (`TAP`), taken
    /// off the card and waiting for a `FRAMES` to carry them.
    heard: VecDeque<Vec<u8>>,
}

impl<D: for<'d> Device<'d> + crate::port::Listened> Stack<D> {
    /// The stack of `iface`, with no sockets.
    pub fn new(iface: Interface<'static, D>) -> Stack<D> {
        let mut set = SocketSet::new(vec![]);
        let ear = set.add(ear(iface.device().capabilities().ip_mtu()));
        let own =
            own::on().then(|| own::Own::new(&mut set, iface.device().capabilities().ip_mtu()));
        Stack {
            iface,
            set,
            socks: BTreeMap::new(),
            hearing: BTreeMap::new(),
            ear,
            streams: tcp::Streams::default(),
            own,
            now: Instant::from_millis(0),
            brought: false,
            gateway: None,
            lease: lease::Leasing::default(),
            six: six::Six::default(),
            more: more::More::default(),
            neigh_said: 0,
            binds: 0,
            hearing6: icmp6::Hearing6::default(),
            raws: raw::Raws::default(),
            raws6: raw6::Raws6::default(),
            groups: BTreeSet::new(),
            mld: mld::Mld::default(),
            heard: VecDeque::new(),
        }
    }

    /// The card.
    pub fn device(&self) -> &D {
        self.iface.device()
    }

    /// The card, to put another in its place.
    pub fn device_mut(&mut self) -> &mut D {
        self.iface.device_mut()
    }

    /// The longest datagram this stack carries: what fits one frame, since
    /// it does not fragment.
    pub fn max_datagram(&self) -> usize {
        self.iface.device().capabilities().ip_mtu() - HEADERS
    }

    /// The longest one that travels as IPv6, whose header is longer.
    pub fn max_datagram6(&self) -> usize {
        self.iface.device().capabilities().ip_mtu() - HEADERS6
    }

    /// How many datagram sockets the kernel has here.
    pub fn sockets(&self) -> usize {
        self.socks.len()
    }

    /// How many sockets hear ICMP.
    pub fn hearing(&self) -> usize {
        self.hearing.len()
    }

    /// Whether `sock` is a socket here, of any kind.
    fn knows(&self, sock: u64) -> bool {
        self.socks.contains_key(&sock)
            || self.hearing.contains_key(&sock)
            || self.hearing6.knows(sock)
            || self.raws.knows(sock)
            || self.raws6.knows(sock)
            || self.streams.knows(sock)
            || self.own.as_ref().is_some_and(|own| own.knows(sock))
    }

    /// The longest ICMP message this stack carries: what fits one frame.
    fn max_icmp(&self) -> usize {
        self.iface.device().capabilities().ip_mtu() - IP_HEADER
    }

    /// `HEAR`: `sock` hears ICMP from now on.
    fn hear(&mut self, sock: u64) -> Result<bool, Refused> {
        if sock == HEARD || self.knows(sock) {
            return Err(Refused::Bind);
        }
        let room = self.iface.device().capabilities().ip_mtu();
        self.hearing.insert(sock, self.set.add(mouth(room)));
        Ok(false)
    }

    /// `ICMP`: a message of `sock`'s to send.
    fn icmp(&mut self, sock: u64, m: &[u8]) -> Result<bool, Refused> {
        if m.len() < DATAGRAM_AT {
            return Err(Refused::Malformed);
        }
        let handle = *self.hearing.get(&sock).ok_or(Refused::NoSocket)?;
        let to = Ipv4Address::from_bytes(&m[16..20]);
        let hop_limit = m[20];
        let message = &m[DATAGRAM_AT..];
        if hop_limit == 0 {
            return Err(Refused::Malformed);
        }
        if message.len() > self.max_icmp() {
            return Err(Refused::TooLong);
        }
        // What is sent before the card has an address has nobody to come
        // back to.
        let from = self.address().ok_or(Refused::Unreachable)?.address();
        if !self.reaches(to) {
            return Err(Refused::Unreachable);
        }
        let header = Ipv4Repr {
            src_addr: from,
            dst_addr: to,
            protocol: IpProtocol::Icmp,
            payload_len: message.len(),
            hop_limit,
        };
        let mut socket = self.set.get::<RawSocket>(handle);
        let packet = socket
            .send(IP_HEADER + message.len())
            .map_err(|_| Refused::Full)?;
        header.emit(
            &mut Ipv4Packet::new_unchecked(&mut packet[..IP_HEADER]),
            &ChecksumCapabilities::default(),
        );
        packet[IP_HEADER..].copy_from_slice(message);
        Ok(true)
    }

    /// `CLOSE` of a socket that hears, if `sock` is one. What it sent
    /// and can leave now does, as with a datagram socket; what waits for
    /// a neighbour that has not answered goes with it.
    fn deaf(&mut self, sock: u64) -> bool {
        let Some(handle) = self.hearing.remove(&sock) else {
            return false;
        };
        let _ = self.iface.poll(&mut self.set, self.now);
        self.set.remove(handle);
        true
    }

    /// Have the kernel told, by the next `EVENTS`, that what `said` is
    /// about was not delivered: the datagram socket that has the port it
    /// left by, or the connect under way it was the knock of. Only of
    /// what this stack sent: a message about somebody else's is no news
    /// here.
    fn undelivered(&mut self, said: &Undelivered) {
        let from = IpAddress::Ipv4(said.from);
        if !self
            .iface
            .ip_addrs()
            .iter()
            .any(|cidr| cidr.address() == from)
        {
            return;
        }
        match said.protocol {
            IpProtocol::Udp => {
                let set = &mut self.set;
                let mut socks = self.socks.iter();
                // The one that has the port for what travels as IPv4.
                let sock = socks.find(|&(_, &handle)| {
                    let socket = set.get::<UdpSocket>(handle);
                    socket.endpoint().port == said.local && socket.only() != Some(IpVersion::Ipv6)
                });
                if let Some((&sock, _)) = sock {
                    self.streams.owe(sock, EV_UNDELIVERED, 0, &said.bytes());
                }
            }
            IpProtocol::Tcp => self.connect_undelivered(said),
            _ => {}
        }
    }

    /// [`undelivered`](Self::undelivered), of what travelled as IPv6.
    fn undelivered6(&mut self, said: &Undelivered6) {
        let from = IpAddress::Ipv6(said.from);
        if !self
            .iface
            .ip_addrs()
            .iter()
            .any(|cidr| cidr.address() == from)
        {
            return;
        }
        match said.protocol {
            IpProtocol::Udp => {
                let set = &mut self.set;
                let mut socks = self.socks.iter();
                let sock = socks.find(|&(_, &handle)| {
                    let socket = set.get::<UdpSocket>(handle);
                    socket.endpoint().port == said.local && socket.only() != Some(IpVersion::Ipv4)
                });
                if let Some((&sock, _)) = sock {
                    self.streams.owe(sock, EV_UNDELIVERED6, 0, &said.bytes());
                }
            }
            IpProtocol::Tcp => self.connect_undelivered6(said),
            _ => {}
        }
    }

    /// Whether `addr` can be sent to: it is on the card's network, it is
    /// everybody, it is a group and the card has an address to send
    /// from, or there is a gateway to send it through. A datagram
    /// smoltcp cannot place stays at the head of its socket's queue with
    /// every later one behind it, so one that cannot go is not queued.
    pub fn reaches(&self, addr: Ipv4Address) -> bool {
        addr.is_broadcast()
            || (addr.is_multicast() && self.address().is_some())
            || self.iface.ip_addrs().iter().any(|cidr| match cidr {
                // No address yet is not the network of everything.
                IpCidr::Ipv4(cidr) => !cidr.address().is_unspecified() && cidr.contains_addr(&addr),
                #[allow(unreachable_patterns)]
                _ => false,
            })
            || (addr.is_unicast()
                && !addr.is_loopback()
                && (self.gateway.is_some()
                    || self.all_on_link()
                    || self.has_way(IpAddress::Ipv4(addr))))
    }

    /// Whether `addr` is on the card's own network: reached with no
    /// gateway between. Of several cards ([`crate::cards`]), the one a
    /// packet for it leaves by.
    pub fn on_link(&self, addr: Ipv4Address) -> bool {
        self.iface.ip_addrs().iter().any(|cidr| match cidr {
            IpCidr::Ipv4(cidr) => !cidr.address().is_unspecified() && cidr.contains_addr(&addr),
            #[allow(unreachable_patterns)]
            _ => false,
        })
    }

    /// Whether `sock` is a connection or a listener here.
    pub fn has_stream(&self, sock: u64) -> bool {
        self.streams.knows(sock) || self.own.as_ref().is_some_and(|own| own.knows(sock))
    }

    /// Whether no stream socket has anything here.
    /// The card's queueing discipline holds at most `most` packets now
    /// (`None`: it drops none on its own): with none at all, what TCP
    /// sends fails as Linux's does on a full device queue.
    pub fn card_said(&mut self, what: CardSaid) {
        match what {
            CardSaid::Queue(most, paces) => self.set_queue(most, paces),
            CardSaid::Route(cidr, metrics) => {
                if let Some(own) = self.own.as_mut() {
                    own.route_metrics(cidr, metrics);
                }
            }
            CardSaid::Mtu(mtu) => {
                self.iface.device().set_mtu(mtu as usize);
                let mtu = self.iface.device().capabilities().ip_mtu();
                if let Some(own) = self.own.as_mut() {
                    own.card_mtu(mtu);
                }
            }
        }
    }

    pub fn set_queue(&mut self, most: Option<u32>, paces: bool) {
        if let Some(own) = self.own.as_mut() {
            own.drops = most == Some(0);
            own.paces = paces;
        }
    }

    fn streams_empty(&self) -> bool {
        self.streams.is_empty() && self.own.as_ref().is_none_or(|own| own.is_empty())
    }

    /// Do what a message from the kernel says. `Ok(true)` when that left
    /// something to send or to tell the kernel, which the next
    /// [`poll`](Self::poll) and [`arrived`](Self::arrived) do.
    pub fn request(&mut self, m: &[u8]) -> Result<bool, Refused> {
        let (op, sock) = parse_header(m).ok_or(Refused::Malformed)?;
        match op {
            OP_CONNECT => self.connect(sock, m),
            OP_CONNECT6 => self.connect6(sock, m),
            OP_LISTEN => self.listen(sock, m, Some(IpVersion::Ipv4)),
            OP_LISTEN6 => self.listen(sock, m, None),
            OP_LISTEN6ONLY => self.listen(sock, m, Some(IpVersion::Ipv6)),
            OP_WRITE => self.write(sock, m),
            OP_SHUTDOWN if m.len() == HEADER_LEN => self.shutdown(sock),
            OP_WINDOW => self.window(sock, m),
            OP_SOCKOPT if self.own.is_some() => self.own_sockopt(sock, m),
            // smoltcp's TCP follows none of them.
            OP_SOCKOPT => Ok(false),
            OP_INFO if self.own.is_some() && m.len() == HEADER_LEN => self.own_info(sock),
            // smoltcp's says nothing of the kind: the kernel answers alone.
            OP_INFO => Ok(false),
            OP_FASTOPEN => self.fastopen(sock, m),
            OP_HEAR if m.len() == HEADER_LEN => self.hear(sock),
            OP_HEAR6 if m.len() == HEADER_LEN => self.hear6(sock),
            OP_JOIN => self.member(m, true),
            OP_LEAVE => self.member(m, false),
            OP_JOIN6 => self.member6(m, true),
            OP_LEAVE6 => self.member6(m, false),
            OP_TAP => {
                let on = *m.get(HEADER_LEN).ok_or(Refused::Malformed)? != 0;
                self.iface.device().listen(on);
                Ok(false)
            }
            OP_FRAME => self.put_frame(&m[HEADER_LEN..]),
            OP_ICMP => self.icmp(sock, m),
            OP_ICMP6 => self.icmp6(sock, m),
            OP_RAW => self.raw_open(sock, m),
            OP_PACKET => self.raw_packet(sock, m),
            OP_RAW6 => self.raw6_open(sock, m),
            OP_PACKET6 => self.raw6_packet(sock, m),
            OP_BIND => {
                // The port, for what, and when the socket was bound to an
                // address of the machine's, its version and the address:
                // what the socket then sends leaves from it, and it hears
                // what arrives at it and nowhere else.
                let rest = &m[HEADER_LEN..];
                let said: [u8; 4] = rest
                    .get(..4)
                    .and_then(|said| said.try_into().ok())
                    .ok_or(Refused::Malformed)?;
                let at = match (said[3], rest.len()) {
                    (0, 4) => IpAddress::Unspecified,
                    (4, 20) => IpAddress::Ipv4(Ipv4Address::from_bytes(&rest[4..8])),
                    (6, 20) => IpAddress::Ipv6(Ipv6Address::from_bytes(&rest[4..20])),
                    _ => return Err(Refused::Malformed),
                };
                let port = u16::from_le_bytes([said[0], said[1]]);
                let only = match said[2] {
                    0 => None,
                    4 => Some(IpVersion::Ipv4),
                    6 => Some(IpVersion::Ipv6),
                    _ => return Err(Refused::Malformed),
                };
                if port == 0 || self.knows(sock) {
                    return Err(Refused::Bind);
                }
                let room = self.max_datagram();
                let buffer = |datagrams: usize| {
                    UdpSocketBuffer::new(
                        vec![UdpPacketMetadata::EMPTY; datagrams],
                        vec![0u8; datagrams * room],
                    )
                };
                let mut socket = UdpSocket::new(buffer(RX_DATAGRAMS), buffer(TX_DATAGRAMS));
                socket
                    .bind(IpEndpoint::new(at, port))
                    .map_err(|_| Refused::Bind)?;
                socket.set_only(only);
                // Two sockets can have a port, when the kernel let them
                // (`SO_REUSEADDR`, `SO_REUSEPORT`): the later is the one
                // that hears what is for this machine alone.
                self.binds = self.binds.wrapping_add(1);
                socket.set_order(self.binds);
                self.socks.insert(sock, self.set.add(socket));
                Ok(false)
            }
            OP_SEND => {
                if m.len() < DATAGRAM_AT {
                    return Err(Refused::Malformed);
                }
                let handle = *self.socks.get(&sock).ok_or(Refused::NoSocket)?;
                let addr = Ipv4Address::from_bytes(&m[16..20]);
                let port = u16::from_le_bytes([m[20], m[21]]);
                let data = &m[DATAGRAM_AT..];
                if data.len() > self.max_datagram() {
                    return Err(Refused::TooLong);
                }
                // Port 0 is nobody's, and smoltcp says so with a panic in
                // a debug build.
                if port == 0 || !self.reaches(addr) || self.bound_as(handle, IpVersion::Ipv6) {
                    return Err(Refused::Unreachable);
                }
                let to = IpEndpoint::new(IpAddress::Ipv4(addr), port);
                self.hops(handle, m[22]);
                self.set
                    .get::<UdpSocket>(handle)
                    .send_slice(data, to)
                    .map_err(|_| Refused::Full)?;
                Ok(true)
            }
            OP_SEND6 => {
                if m.len() < DATAGRAM6_AT {
                    return Err(Refused::Malformed);
                }
                let handle = *self.socks.get(&sock).ok_or(Refused::NoSocket)?;
                let addr = Ipv6Address::from_bytes(&m[16..32]);
                let port = u16::from_le_bytes([m[32], m[33]]);
                let data = &m[DATAGRAM6_AT..];
                if data.len() > self.max_datagram6() {
                    return Err(Refused::TooLong);
                }
                if port == 0 || !self.reaches6(addr) || self.bound_as(handle, IpVersion::Ipv4) {
                    return Err(Refused::Unreachable);
                }
                let to = IpEndpoint::new(IpAddress::Ipv6(addr), port);
                self.hops(handle, m[34]);
                self.set
                    .get::<UdpSocket>(handle)
                    .send_slice(data, to)
                    .map_err(|_| Refused::Full)?;
                Ok(true)
            }
            OP_CLOSE if m.len() == HEADER_LEN => {
                // A socket closed before it had a port was never told here.
                if let Some(handle) = self.socks.remove(&sock) {
                    // What it sent and has not left goes first: a program
                    // that sends and ends has sent, and its `CLOSE` can
                    // be here before the stack had a turn. The `SEND`
                    // said there would be frames; this adds none.
                    let _ = self.iface.poll(&mut self.set, self.now);
                    self.set.remove(handle);
                    return Ok(false);
                }
                if self.deaf(sock)
                    || self.deaf6(sock)
                    || self.raw_close(sock)
                    || self.raw6_close(sock)
                {
                    return Ok(false);
                }
                Ok(self.close_stream(sock).unwrap_or(false))
            }
            _ => Err(Refused::Malformed),
        }
    }

    /// Whether the socket `handle` was bound to an address of `version`:
    /// what it sends leaves from that address, and so cannot go to one of
    /// the other version.
    fn bound_as(&mut self, handle: SocketHandle, version: IpVersion) -> bool {
        let at = self.set.get::<UdpSocket>(handle).endpoint().addr;
        !at.is_unspecified() && at.version() == version
    }

    /// Have the next datagram of the socket `handle` travel `hop_limit`
    /// hops at most, or as many as smoltcp gives one when that is 0.
    ///
    /// smoltcp keeps one hop limit for a socket and writes it when a
    /// datagram leaves, not when it is queued. So when the limit is to be
    /// another, the datagrams that wait leave first, with theirs: a
    /// `traceroute` sends one hop further each time from one socket, and
    /// several of its messages can be here before a turn of the stack.
    /// One that still cannot leave then (its neighbour has not answered,
    /// or the card has no room for a frame) goes with the new limit.
    fn hops(&mut self, handle: SocketHandle, hop_limit: u8) {
        let wanted = (hop_limit != 0).then_some(hop_limit);
        let has = self.set.get::<UdpSocket>(handle).hop_limit();
        // Said or not, smoltcp's own is this.
        if wanted.unwrap_or(HOPS) == has.unwrap_or(HOPS) {
            return;
        }
        let _ = self.iface.poll(&mut self.set, self.now);
        self.set.get::<UdpSocket>(handle).set_hop_limit(wanted);
    }

    /// Carry the card's frames through the stack, both ways. What arrived
    /// for a socket waits for [`arrived`](Self::arrived), which whoever
    /// polls calls next.
    /// The time the requests that follow are done at, if later than the
    /// last turn's: what a close resets with is stamped then
    /// (`reset_tsval.pkt`), not at the turn before it.
    pub fn clock(&mut self, now: Instant) {
        if now > self.now {
            self.now = now;
        }
    }

    pub fn poll(&mut self, now: Instant) {
        self.now = now;
        self.six_ask();
        self.mld_say();
        // What poll has to say about a frame it did not understand is not
        // news.
        let _ = self.iface.poll(&mut self.set, now);
        self.own_turn();
        self.lease_turn();
        self.six_turn();
        self.raw6_turn();
        self.mld_turn();
    }

    /// Make `m` the next message for the kernel of what the last
    /// [`poll`](Self::poll) brought: a `DATA` of the datagrams that
    /// arrived, taken off their sockets, and once there are no more of
    /// those an `EVENTS` of what became of the connections.
    pub fn arrived(&mut self, m: &mut Vec<u8>) -> Arrived {
        // The frames first, and in a message of their own: what a
        // program that listens on the interface hears is every frame as
        // it arrived, before anything made of it.
        match self.frames(m) {
            // There are the datagrams and the connections to ask for yet.
            Arrived::All | Arrived::More => Arrived::More,
            Arrived::Nothing => match self.datagrams(m) {
                Arrived::Nothing => self.events(m),
                // The connections have not been asked yet.
                Arrived::All if !self.streams_empty() => Arrived::More,
                arrived => arrived,
            },
        }
    }

    /// Make `m` the `FRAMES` of what the card received while the kernel
    /// listens: all of them, or as many as fit one message. Nothing at
    /// all while nobody listens, which is how it costs nothing then.
    fn frames(&mut self, m: &mut Vec<u8>) -> Arrived {
        self.heard.extend(self.iface.device().heard());
        if self.heard.is_empty() {
            return Arrived::Nothing;
        }
        start_frames(m);
        while let Some(frame) = self.heard.front() {
            if m.len() + FRAME_RECORD_LEN + frame.len() > MESSAGE_MAX {
                return Arrived::More;
            }
            let frame = self.heard.pop_front().expect("there is one");
            push_frame(m, &frame);
        }
        Arrived::All
    }

    /// `FRAME`: this whole frame on the wire, as it is. It is the
    /// kernel's, from a program's `AF_PACKET` socket, and nothing here
    /// looks inside it: a card carries what it is given.
    fn put_frame(&mut self, frame: &[u8]) -> Result<bool, Refused> {
        let room = self.iface.device().capabilities().max_transmission_unit;
        if frame.is_empty() || frame.len() > room {
            return Err(Refused::TooLong);
        }
        let now = self.now;
        let token = self.iface.device_mut().transmit().ok_or(Refused::Full)?;
        use smoltcp::phy::TxToken;
        token
            .consume(now, frame.len(), |slot| {
                slot.copy_from_slice(frame);
                Ok(())
            })
            .map_err(|_| Refused::Full)?;
        Ok(true)
    }

    /// Whether the messages [`arrived`](Self::arrived) made since this was
    /// last asked carried bytes for a program -- a datagram, or what came
    /// on a connection -- and not only news of the sockets: what a program
    /// may have an answer to.
    pub fn brought_bytes(&mut self) -> bool {
        core::mem::take(&mut self.brought)
    }

    /// Make `m` the `DATA` of the datagrams that arrived for the sockets,
    /// taking them off the sockets: all of them, or as many as fit one
    /// message.
    fn datagrams(&mut self, m: &mut Vec<u8>) -> Arrived {
        start_data(m);
        // Whether `m` is a `DATA6`: it is what its first datagram is.
        let mut six = false;
        for (&sock, &handle) in &self.socks {
            let mut socket = self.set.get::<UdpSocket>(handle);
            while let Ok((data, from)) = socket.peek() {
                let is_six = matches!(from.addr, IpAddress::Ipv6(_));
                if m.len() == HEADER_LEN {
                    six = is_six;
                    if six {
                        start_data6(m);
                    }
                } else if is_six != six {
                    // The other kind: the next message.
                    return Arrived::More;
                }
                let record = if six { RECORD6_LEN } else { RECORD_LEN };
                if m.len() + record + data.len() > MESSAGE_MAX {
                    return Arrived::More;
                }
                let Ok((data, from)) = socket.recv() else {
                    break;
                };
                match from.addr {
                    IpAddress::Ipv4(addr) => push_record(m, sock, addr.0, from.port, data),
                    IpAddress::Ipv6(addr) => push_record6(m, sock, addr.0, from.port, data),
                    _ => continue,
                }
                self.brought = true;
            }
        }
        if six {
            // What is heard of ICMP is told in a message of its own: the
            // next.
            return Arrived::More;
        }
        // What the ear heard: all of it for the sockets that hear, when
        // any does, and for the stack what says that something it sent
        // was not delivered.
        let hearing = !self.hearing.is_empty();
        let room = self.iface.device().capabilities().ip_mtu();
        loop {
            let said = {
                let mut socket = self.set.get::<RawSocket>(self.ear);
                if !socket.can_recv() {
                    break;
                }
                if hearing && m.len() + RECORD_LEN + room > MESSAGE_MAX {
                    return Arrived::More;
                }
                let Ok(packet) = socket.recv() else {
                    break;
                };
                if hearing {
                    if let Ok(header) = Ipv4Packet::new_checked(packet) {
                        push_record(m, HEARD, header.src_addr().0, 0, packet);
                        self.brought = true;
                    }
                }
                Undelivered::of(packet)
            };
            if let Some(said) = said {
                self.undelivered(&said);
            }
        }
        // What arrived of the protocols the raw sockets speak.
        if !self.raw_arrived(m) {
            return Arrived::More;
        }
        // What had nowhere to go, because its neighbour is asked for and
        // does not answer: this host says so to itself, and that is
        // heard and read like what a router says.
        loop {
            if hearing && m.len() + RECORD_LEN + undelivered::NOWHERE_LEN > MESSAGE_MAX {
                return Arrived::More;
            }
            let Some(quoted) = self.iface.unreached() else {
                break;
            };
            let packet = undelivered::nowhere(&quoted);
            if hearing {
                let us = [quoted[12], quoted[13], quoted[14], quoted[15]];
                push_record(m, HEARD, us, 0, &packet);
                self.brought = true;
            }
            if let Some(said) = Undelivered::of(&packet) {
                self.undelivered(&said);
            }
        }
        if m.len() == HEADER_LEN {
            // And what was heard of ICMPv6, in a `DATA6`.
            return self.heard6(m);
        }
        if self.hearing6.waits() || !self.raws6.heard.is_empty() {
            Arrived::More
        } else {
            Arrived::All
        }
    }

    /// When the own TCP next has something to do.
    pub fn own_due(&self) -> Option<Instant> {
        self.own.as_ref().and_then(|own| own.poll_at())
    }

    /// How long until the stack has something to do that no frame and no
    /// message will remind it of: a neighbour to ask again, a segment to
    /// send again, a connection to give up on, a router to ask for. `None`
    /// when there is nothing of the kind.
    pub fn idle_for(&self, now: Instant) -> Option<Duration> {
        let sockets = self.iface.poll_delay(&self.set, now);
        let own = self.own.as_ref().and_then(|own| own.poll_at()).map(|at| {
            if at > now {
                at - now
            } else {
                Duration::ZERO
            }
        });
        let six = self.six_idle(now);
        let mld = self.mld_idle(now);
        [sockets, own, six, mld].into_iter().flatten().min()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::port::testing::*;
    use smoltcp::wire::{Icmpv4Packet, Icmpv4Repr, UdpPacket};

    pub(crate) fn message(op: u32, sock: u64, rest: &[u8]) -> Vec<u8> {
        let mut m = Vec::new();
        m.extend_from_slice(&0u32.to_le_bytes());
        m.extend_from_slice(&op.to_le_bytes());
        m.extend_from_slice(&sock.to_le_bytes());
        m.extend_from_slice(rest);
        m
    }

    /// A `BIND` of a socket that is for both versions of IP.
    pub(crate) fn bind(sock: u64, port: u16) -> Vec<u8> {
        bind_only(sock, port, 0)
    }

    /// A `BIND` of a socket at the address `at` of the machine's.
    pub(crate) fn bind_at(sock: u64, port: u16, at: IpAddress) -> Vec<u8> {
        let [low, high] = port.to_le_bytes();
        let mut rest = vec![low, high, 0, 0];
        match at {
            IpAddress::Ipv4(at) => {
                rest[3] = 4;
                rest.extend_from_slice(&at.0);
                rest.extend_from_slice(&[0; 12]);
            }
            IpAddress::Ipv6(at) => {
                rest[3] = 6;
                rest.extend_from_slice(&at.0);
            }
            _ => {}
        }
        message(OP_BIND, sock, &rest)
    }

    /// A `BIND` of a socket that is for one version `only`: 4 or 6.
    pub(super) fn bind_only(sock: u64, port: u16, only: u8) -> Vec<u8> {
        let [low, high] = port.to_le_bytes();
        message(OP_BIND, sock, &[low, high, only, 0])
    }

    /// A `SEND` as a kernel that says no hop limit writes it.
    pub(crate) fn send(sock: u64, to: Ipv4Address, port: u16, data: &[u8]) -> Vec<u8> {
        send_hops(sock, to, port, 0, data)
    }

    pub(super) fn send_hops(
        sock: u64,
        to: Ipv4Address,
        port: u16,
        hop_limit: u8,
        data: &[u8],
    ) -> Vec<u8> {
        let mut rest = to.0.to_vec();
        rest.extend_from_slice(&port.to_le_bytes());
        rest.extend_from_slice(&[hop_limit, 0]);
        rest.extend_from_slice(data);
        message(OP_SEND, sock, &rest)
    }

    /// A stack over a bench's card, which THEIRS has met.
    fn stack() -> (Stack<crate::port::Port>, Window) {
        let mut bench = Bench::new();
        bench.meet();
        let Bench { window, iface, .. } = bench;
        (Stack::new(iface), window)
    }

    /// A datagram as the kernel is told of it: its socket, who sent it,
    /// and what it carried.
    pub(super) type Told = (u64, [u8; 4], u16, Vec<u8>);

    /// The records of a `DATA` message.
    pub(super) fn records(m: &[u8]) -> Vec<Told> {
        assert_eq!(parse_header(m), Some((OP_DATA, 0)));
        let (mut rest, mut out) = (&m[HEADER_LEN..], Vec::new());
        while !rest.is_empty() {
            let sock = u64::from_le_bytes(rest[..8].try_into().unwrap());
            let addr: [u8; 4] = rest[8..12].try_into().unwrap();
            let port = u16::from_le_bytes([rest[12], rest[13]]);
            let len = u16::from_le_bytes([rest[14], rest[15]]) as usize;
            out.push((
                sock,
                addr,
                port,
                rest[RECORD_LEN..RECORD_LEN + len].to_vec(),
            ));
            rest = &rest[RECORD_LEN + len..];
        }
        out
    }

    /// Poll, and what the kernel is told arrived.
    fn poll(stack: &mut Stack<crate::port::Port>) -> Vec<Told> {
        stack.poll(Instant::from_millis(1));
        let mut m = Vec::new();
        match stack.arrived(&mut m) {
            Arrived::Nothing => {
                assert_eq!(m.len(), HEADER_LEN);
                Vec::new()
            }
            Arrived::All => records(&m),
            Arrived::More => panic!("more than one message"),
        }
    }

    fn told(sock: u64, port: u16, data: &[u8]) -> Told {
        (sock, THEIR_IP.0, port, data.to_vec())
    }

    /// The UDP datagram in `frame`: its ports and what it carries, when it
    /// is one from us to THEIRS whose checksums hold.
    fn udp_of(frame: &[u8]) -> (u16, u16, Vec<u8>) {
        let ip = ipv4_of(frame);
        let ip = Ipv4Packet::new_checked(&ip[..]).unwrap();
        assert!(ip.verify_checksum());
        assert_eq!(ip.protocol(), IpProtocol::Udp);
        assert_eq!((ip.src_addr(), ip.dst_addr()), (OUR_IP, THEIR_IP));
        let udp = UdpPacket::new_checked(ip.payload()).unwrap();
        assert!(udp.verify_checksum(&ip.src_addr().into(), &ip.dst_addr().into()));
        (udp.src_port(), udp.dst_port(), udp.payload().to_vec())
    }

    /// A `TAP` as the kernel writes it.
    pub(super) fn tap(on: bool) -> Vec<u8> {
        message(OP_TAP, 0, &[u8::from(on), 0, 0, 0])
    }

    /// A `FRAME` as the kernel writes it.
    pub(super) fn frame_message(frame: &[u8]) -> Vec<u8> {
        message(OP_FRAME, 0, frame)
    }

    /// The frames of a `FRAMES` message.
    fn frames_of(m: &[u8]) -> Vec<Vec<u8>> {
        assert_eq!(parse_header(m), Some((OP_FRAMES, 0)));
        let (mut rest, mut out) = (&m[HEADER_LEN..], Vec::new());
        while !rest.is_empty() {
            let len = u16::from_le_bytes([rest[0], rest[1]]) as usize;
            out.push(rest[FRAME_RECORD_LEN..FRAME_RECORD_LEN + len].to_vec());
            rest = &rest[FRAME_RECORD_LEN + len..];
        }
        out
    }

    /// Nothing is copied for the kernel until it asks (`TAP`), every
    /// frame the card brings is said while it does -- the ones the stack
    /// makes nothing of as well, which is what `AF_PACKET` is for -- and
    /// nothing again once it stops.
    #[test]
    fn the_frames_the_card_brings_go_to_the_kernel_while_it_listens() {
        let (mut stack, window) = stack();
        let heard = |stack: &mut Stack<crate::port::Port>| -> Vec<Vec<u8>> {
            stack.poll(Instant::from_millis(1));
            let mut m = Vec::new();
            let said = match stack.arrived(&mut m) {
                Arrived::Nothing => Vec::new(),
                _ => frames_of(&m),
            };
            // The card finishes with the turn, so the next one has slots
            // again: a frame waits for one to answer it with.
            for msg in crate::port::testing::turn(stack.iface.device()) {
                window.done(stack.iface.device(), &msg);
            }
            said
        };

        // Nobody listening: the frame goes through the stack and no copy
        // of it is kept.
        window.deliver(stack.iface.device(), 0, &arp_request(OUR_IP));
        assert!(heard(&mut stack).is_empty());

        assert_eq!(stack.request(&tap(true)), Ok(false));
        // A frame of a protocol this stack answers, and one it makes
        // nothing of at all: both are the listener's.
        window.deliver(stack.iface.device(), 1, &arp_request(OUR_IP));
        let mut strange = arp_request(OUR_IP);
        strange[12..14].copy_from_slice(&0x86DDu16.to_be_bytes());
        window.deliver(stack.iface.device(), 2, &strange);
        // A frame is the listener's as the stack takes it off the card,
        // and a turn takes as many as it has room to answer.
        let mut said = heard(&mut stack);
        for _ in 0..4 {
            said.extend(heard(&mut stack));
        }
        assert_eq!(said.len(), 2, "both frames, whole and in order");
        assert_eq!(said[0], arp_request(OUR_IP));
        assert_eq!(said[1], strange);
        // Said once: the next turn has nothing to say.
        assert!(heard(&mut stack).is_empty());

        assert_eq!(stack.request(&tap(false)), Ok(false));
        window.deliver(stack.iface.device(), 3, &arp_request(OUR_IP));
        assert!(heard(&mut stack).is_empty(), "nothing once it stops");
    }

    /// A `FRAME` goes on the wire as it is, byte for byte: the kernel
    /// wrote the whole thing (an `AF_PACKET` socket's frame) and nothing
    /// here looks inside it.
    #[test]
    fn a_frame_the_kernel_sends_goes_out_as_it_is() {
        let (mut stack, window) = stack();
        let mut frame = vec![0x33, 0x33, 0, 1, 0, 2];
        frame.extend_from_slice(&[0x52, 0x54, 0, 0x12, 0x34, 0x56]);
        frame.extend_from_slice(&0x86DDu16.to_be_bytes());
        frame.extend_from_slice(&[0x60, 0, 0, 0, 0, 8, 17, 1]);
        assert_eq!(stack.request(&frame_message(&frame)), Ok(true));
        let turn = crate::port::testing::turn(stack.iface.device());
        let sent: Vec<Vec<u8>> = turn
            .iter()
            .filter(|m| m.op == udrivers::net::OP_TX)
            .map(|m| window.sent(m))
            .collect();
        assert_eq!(sent, vec![frame]);
    }

    /// A frame no card carries is refused, and nothing is put in a slot.
    #[test]
    fn a_frame_that_is_no_frame_is_refused() {
        let (mut stack, _window) = stack();
        assert_eq!(stack.request(&frame_message(&[])), Err(Refused::TooLong));
        let too_long = vec![0u8; 16 * 1024];
        assert_eq!(
            stack.request(&frame_message(&too_long)),
            Err(Refused::TooLong)
        );
        assert_eq!(
            stack.request(&message(OP_TAP, 0, &[])),
            Err(Refused::Malformed)
        );
    }

    #[test]
    fn the_messages_are_laid_out_as_the_kernel_lays_them_out() {
        // The same bytes `linux-object/src/net/user_stack.rs` builds and
        // reads, written out: neither side can move a field alone.
        let mut data = Vec::new();
        start_data(&mut data);
        push_record(
            &mut data,
            0x0807_0605_0403_0201,
            [10, 0, 9, 1],
            0x1234,
            b"hi",
        );
        assert_eq!(
            data,
            [
                0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 0, 9,
                1, 0x34, 0x12, 2, 0, b'h', b'i'
            ]
        );
        assert_eq!(
            send(7, Ipv4Address([10, 0, 9, 1]), 0x1234, b"hi"),
            [
                0, 0, 0, 0, 2, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 10, 0, 9, 1, 0x34, 0x12, 0, 0,
                b'h', b'i'
            ]
        );
        assert_eq!(parse_header(&data), Some((OP_DATA, 0)));
        assert_eq!(parse_header(&data[..HEADER_LEN - 1]), None);
        assert_eq!(
            bind_only(7, 5000, 4),
            [0, 0, 0, 0, 1, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0x88, 0x13, 4, 0]
        );
        assert_eq!(hear(7), [0, 0, 0, 0, 11, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            icmp(7, Ipv4Address([10, 0, 9, 1]), 64, &[8, 0]),
            [0, 0, 0, 0, 12, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 10, 0, 9, 1, 64, 0, 0, 0, 8, 0]
        );
        // The frames of an `AF_PACKET` socket, both ways.
        let mut frames = Vec::new();
        start_frames(&mut frames);
        push_frame(&mut frames, &[1, 2, 3]);
        assert_eq!(
            frames,
            [0, 0, 0, 0, 28, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 1, 2, 3]
        );
        assert_eq!(
            frame_message(&[1, 2, 3]),
            [0, 0, 0, 0, 27, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3]
        );
        assert_eq!(
            tap(true),
            [0, 0, 0, 0, 26, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0]
        );
        // A raw socket's two.
        assert_eq!(
            raw_open(7, 17),
            [0, 0, 0, 0, 29, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 17, 0, 0, 0]
        );
        assert_eq!(
            message(OP_PACKET, 7, &[0x45, 0]),
            [0, 0, 0, 0, 30, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0x45, 0]
        );
        assert_eq!(HEARD, 0);
        assert_eq!((OP_SEND, OP_CLOSE), (2, 3));
        assert_eq!((OP_TAP, OP_FRAME, OP_FRAMES), (26, 27, 28));
        assert_eq!(FRAME_RECORD_LEN, 4);
        assert_eq!((HEADER_LEN, DATAGRAM_AT, RECORD_LEN), (16, 24, 16));
    }

    #[test]
    fn a_datagram_for_a_bound_port_goes_to_the_kernel_with_who_sent_it() {
        let (mut stack, window) = stack();
        assert_eq!(stack.request(&bind(5, 7000)), Ok(false));
        assert_eq!(stack.request(&bind(6, 7001)), Ok(false));
        assert_eq!(stack.sockets(), 2);
        window.deliver(stack.device(), 0, &udp_frame(4000, 7000, b"hello"));
        window.deliver(stack.device(), 1, &udp_frame(4001, 7001, b""));
        window.deliver(stack.device(), 2, &udp_frame(4000, 7000, b"again"));
        // All three in one message, socket by socket.
        assert_eq!(
            poll(&mut stack),
            [
                told(5, 4000, b"hello"),
                told(5, 4000, b"again"),
                told(6, 4001, b"")
            ]
        );
        // Each is told once.
        assert!(poll(&mut stack).is_empty());
    }

    fn hear(sock: u64) -> Vec<u8> {
        message(OP_HEAR, sock, &[])
    }

    fn icmp(sock: u64, to: Ipv4Address, hop_limit: u8, icmp: &[u8]) -> Vec<u8> {
        let mut rest = to.0.to_vec();
        rest.extend_from_slice(&[hop_limit, 0, 0, 0]);
        rest.extend_from_slice(icmp);
        message(OP_ICMP, sock, &rest)
    }

    /// An echo with this identifier, as a program writes it.
    fn echo(ident: u16, data: &[u8]) -> Vec<u8> {
        let repr = Icmpv4Repr::EchoRequest {
            ident,
            seq_no: 1,
            data,
        };
        let mut bytes = vec![0u8; repr.buffer_len()];
        repr.emit(
            &mut Icmpv4Packet::new_unchecked(&mut bytes[..]),
            &ChecksumCapabilities::default(),
        );
        bytes
    }

    /// The ICMP message of an IPv4 packet from THEIRS to us.
    fn heard_of(packet: &[u8]) -> Vec<u8> {
        let ip = Ipv4Packet::new_checked(packet).unwrap();
        assert!(ip.verify_checksum());
        assert_eq!(ip.protocol(), IpProtocol::Icmp);
        assert_eq!((ip.src_addr(), ip.dst_addr()), (THEIR_IP, OUR_IP));
        ip.payload().to_vec()
    }

    #[test]
    fn while_a_socket_hears_every_packet_of_icmp_goes_to_the_kernel_whole() {
        let (mut stack, window) = stack();
        // Nobody hears: the answer to an echo nobody sent is dropped.
        window.deliver(stack.device(), 0, &echo_reply(7, 1, b"early"));
        assert!(poll(&mut stack).is_empty());
        assert_eq!(stack.request(&hear(5)), Ok(false));
        assert_eq!(stack.request(&hear(6)), Ok(false));
        assert_eq!(stack.hearing(), 2);
        window.deliver(stack.device(), 1, &echo_reply(7, 1, b"pong"));
        // Once, for whichever sockets: socket 0, from THEIRS, no port.
        let got = poll(&mut stack);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].0, got[0].1, got[0].2), (HEARD, THEIR_IP.0, 0));
        let answer = heard_of(&got[0].3);
        let answer = Icmpv4Packet::new_checked(&answer[..]).unwrap();
        assert_eq!(
            Icmpv4Repr::parse(&answer, &ChecksumCapabilities::default()),
            Ok(Icmpv4Repr::EchoReply {
                ident: 7,
                seq_no: 1,
                data: b"pong"
            })
        );
        assert!(poll(&mut stack).is_empty());
        // An echo for us is heard too, and answered here all the same.
        window.deliver(stack.device(), 2, &echo_request(OUR_IP, 9, 3, b"you?"));
        let got = poll(&mut stack);
        assert_eq!(got.len(), 1);
        assert_eq!(heard_of(&got[0].3)[0], 8);
        let turn = turn(stack.device());
        let answered = turn
            .iter()
            .filter(|m| m.op == udrivers::net::OP_TX)
            .map(|m| window.sent(m))
            .filter(|frame| frame.len() > 14 + 20 && frame[14 + 9] == 1 && frame[14 + 20] == 0)
            .count();
        assert_eq!(answered, 1);
    }

    #[test]
    fn an_icmp_message_leaves_by_the_card_behind_a_header_of_ours() {
        let (mut stack, window) = stack();
        assert_eq!(stack.request(&hear(5)), Ok(false));
        let ping = echo(0x1234, b"anybody there?");
        assert_eq!(stack.request(&icmp(5, THEIR_IP, 9, &ping)), Ok(true));
        assert!(poll(&mut stack).is_empty());
        let turn = turn(stack.device());
        assert_eq!(turn.len(), 1);
        let ip = ipv4_of(&window.sent(&turn[0]));
        let ip = Ipv4Packet::new_checked(&ip[..]).unwrap();
        assert!(ip.verify_checksum());
        assert_eq!(ip.protocol(), IpProtocol::Icmp);
        assert_eq!((ip.src_addr(), ip.dst_addr()), (OUR_IP, THEIR_IP));
        assert_eq!(ip.hop_limit(), 9);
        // The message is the program's, to the byte.
        assert_eq!(ip.payload(), &ping[..]);
    }

    #[test]
    fn an_icmp_message_that_cannot_go_is_refused() {
        let (mut stack, _window) = stack();
        let ping = echo(1, b"x");
        // A socket that does not hear has nothing to send.
        assert_eq!(
            stack.request(&icmp(5, THEIR_IP, 64, &ping)),
            Err(Refused::NoSocket)
        );
        assert_eq!(stack.request(&bind(4, 7000)), Ok(false));
        assert_eq!(
            stack.request(&icmp(4, THEIR_IP, 64, &ping)),
            Err(Refused::NoSocket)
        );
        // A socket is one thing, and socket 0 is not a socket.
        assert_eq!(stack.request(&hear(4)), Err(Refused::Bind));
        assert_eq!(stack.request(&hear(HEARD)), Err(Refused::Bind));
        assert_eq!(stack.request(&hear(5)), Ok(false));
        assert_eq!(stack.request(&hear(5)), Err(Refused::Bind));
        assert_eq!(stack.request(&bind(5, 7001)), Err(Refused::Bind));
        assert_eq!(
            stack.request(&message(OP_HEAR, 6, &[0])),
            Err(Refused::Malformed)
        );
        assert_eq!(
            stack.request(&message(OP_ICMP, 5, &[0; 7])),
            Err(Refused::Malformed)
        );
        // No hops is nowhere.
        assert_eq!(
            stack.request(&icmp(5, THEIR_IP, 0, &ping)),
            Err(Refused::Malformed)
        );
        assert_eq!(
            stack.request(&icmp(5, Ipv4Address([192, 168, 1, 1]), 64, &ping)),
            Err(Refused::Unreachable)
        );
        // One frame carries a message of the datagram's length and its
        // UDP header's, and no more.
        let longest = echo(1, &vec![0x55; stack.max_datagram()]);
        assert_eq!(stack.request(&icmp(5, THEIR_IP, 64, &longest)), Ok(true));
        let longer = echo(1, &vec![0x55; stack.max_datagram() + 1]);
        assert_eq!(
            stack.request(&icmp(5, THEIR_IP, 64, &longer)),
            Err(Refused::TooLong)
        );
    }

    #[test]
    fn with_the_last_socket_that_hears_the_kernel_hears_no_more() {
        let (mut stack, window) = stack();
        assert_eq!(stack.request(&hear(5)), Ok(false));
        assert_eq!(stack.request(&hear(6)), Ok(false));
        assert_eq!(stack.request(&message(OP_CLOSE, 5, &[])), Ok(false));
        window.deliver(stack.device(), 0, &echo_reply(7, 1, b"one"));
        assert_eq!(poll(&mut stack).len(), 1);
        assert_eq!(stack.request(&message(OP_CLOSE, 6, &[])), Ok(false));
        assert_eq!(stack.hearing(), 0);
        window.deliver(stack.device(), 1, &echo_reply(7, 2, b"two"));
        assert!(poll(&mut stack).is_empty());
        assert_eq!(
            stack.request(&icmp(6, THEIR_IP, 64, &echo(1, b"x"))),
            Err(Refused::NoSocket)
        );
        // And the next to hear, hears.
        assert_eq!(stack.request(&hear(7)), Ok(false));
        window.deliver(stack.device(), 2, &echo_reply(7, 3, b"three"));
        assert_eq!(poll(&mut stack).len(), 1);
    }

    #[test]
    fn what_waits_for_a_neighbour_that_never_answers_is_not_in_the_next_sockets_way() {
        let (mut stack, window) = stack();
        let nobody = Ipv4Address([10, 0, 9, 77]);
        let is_echo = |frame: &[u8]| frame.len() > 14 + 20 && frame[12..14] == [8, 0];
        // An echo to a neighbour nobody has heard of: asked for, and the
        // echo waits.
        assert_eq!(stack.request(&hear(5)), Ok(false));
        assert_eq!(
            stack.request(&icmp(5, nobody, 64, &echo(1, b"x"))),
            Ok(true)
        );
        assert!(poll(&mut stack).is_empty());
        let sent = turn(stack.device());
        assert_eq!(sent.len(), 1);
        assert!(is_arp_request_for(&window.sent(&sent[0]), nobody));
        window.done(stack.device(), &sent[0]);
        // Its program gives up. The echo to THEIRS of the next one leaves
        // at once: it is not behind the one that still waits.
        assert_eq!(stack.request(&message(OP_CLOSE, 5, &[])), Ok(false));
        assert_eq!(stack.request(&hear(6)), Ok(false));
        assert_eq!(
            stack.request(&icmp(6, THEIR_IP, 64, &echo(2, b"y"))),
            Ok(true)
        );
        assert!(poll(&mut stack).is_empty());
        let sent = turn(stack.device());
        assert_eq!(sent.len(), 1);
        assert!(is_echo(&window.sent(&sent[0])));
    }

    #[test]
    fn a_neighbour_that_was_just_asked_for_does_not_make_the_next_one_wait() {
        // A stack that has met nobody.
        let Bench { window, iface, .. } = Bench::new();
        let mut stack = Stack::new(iface);
        // Poll at `ms`, and the frames that put on the wire.
        let frames = |stack: &mut Stack<crate::port::Port>, ms: i64| -> Vec<Vec<u8>> {
            stack.poll(Instant::from_millis(ms));
            let mut out = Vec::new();
            for m in &turn(stack.device()) {
                if m.op == udrivers::net::OP_TX {
                    out.push(window.sent(m));
                    window.done(stack.device(), m);
                }
            }
            out
        };
        let names = Ipv4Address([10, 0, 9, 3]);
        stack.request(&bind(1, 5000)).unwrap();
        stack.request(&bind(2, 5001)).unwrap();
        // A question for a name server nobody has asked for yet: asked
        // for, and the question waits.
        assert_eq!(stack.request(&send(1, names, 53, b"who?")), Ok(true));
        let sent = frames(&mut stack, 1000);
        assert_eq!(sent.len(), 1);
        assert!(is_arp_request_for(&sent[0], names));
        // A moment later, a datagram for another machine. It is asked
        // for at once: smoltcp asked for one neighbour a second, whoever
        // it was, and the socket that was not let ask kept quiet for
        // three -- the first packet to a machine, three seconds late,
        // because something had just asked for the name server.
        assert_eq!(stack.request(&send(2, THEIR_IP, 7, b"hello")), Ok(true));
        let sent = frames(&mut stack, 1200);
        assert_eq!(sent.len(), 1);
        assert!(is_arp_request_for(&sent[0], THEIR_IP));
        // It answers, and the datagram leaves.
        window.deliver(stack.device(), 0, &arp_reply());
        let sent = frames(&mut stack, 1205);
        assert_eq!(sent.len(), 1);
        assert_eq!(udp_of(&sent[0]), (5001, 7, b"hello".to_vec()));
        // The one that has not answered is asked again a second after
        // the first time, and not before.
        assert!(frames(&mut stack, 1500).is_empty());
        assert!(frames(&mut stack, 1999).is_empty());
        let sent = frames(&mut stack, 2000);
        assert_eq!(sent.len(), 1);
        assert!(is_arp_request_for(&sent[0], names));
    }

    /// A stack that has met nobody, and its card's window.
    fn unmet() -> (Stack<crate::port::Port>, Window) {
        let Bench { window, iface, .. } = Bench::new();
        (Stack::new(iface), window)
    }

    /// Poll at `ms`: the frames that puts on the wire, the card done with
    /// each, and the messages for the kernel that makes.
    fn at(
        stack: &mut Stack<crate::port::Port>,
        window: &Window,
        ms: i64,
    ) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
        stack.poll(Instant::from_millis(ms));
        let mut frames = Vec::new();
        for m in &turn(stack.device()) {
            if m.op == udrivers::net::OP_TX {
                frames.push(window.sent(m));
                window.done(stack.device(), m);
            }
        }
        let mut messages = Vec::new();
        loop {
            let mut m = Vec::new();
            match stack.arrived(&mut m) {
                Arrived::Nothing => break,
                Arrived::All => {
                    messages.push(m);
                    break;
                }
                Arrived::More => messages.push(m),
            }
        }
        (frames, messages)
    }

    #[test]
    fn a_datagram_for_a_neighbour_that_never_answers_is_dropped_and_the_next_leaves() {
        let (mut stack, window) = unmet();
        let nobody = Ipv4Address([10, 0, 9, 77]);
        let asks_for = |frames: &[Vec<u8>], who: &[Ipv4Address]| {
            assert_eq!(frames.len(), who.len(), "{frames:?}");
            for (frame, &who) in frames.iter().zip(who) {
                assert!(is_arp_request_for(frame, who));
            }
        };
        let lost = |port: u8| vec![(1, EV_UNDELIVERED, 0, vec![10, 0, 9, 77, port, 0, 3, 1])];
        stack.request(&bind(1, 5000)).unwrap();
        // Two datagrams from one socket: for a neighbour that is not
        // there and, behind it, for one that is.
        assert_eq!(stack.request(&send(1, nobody, 9, b"lost")), Ok(true));
        assert_eq!(stack.request(&send(1, THEIR_IP, 7, b"hello")), Ok(true));
        // Asked for three times, a second apart, and nothing is said.
        for ms in [1000, 2000, 3000] {
            let (frames, messages) = at(&mut stack, &window, ms);
            asks_for(&frames, &[nobody]);
            assert!(messages.is_empty());
            let (frames, messages) = at(&mut stack, &window, ms + 999);
            assert!(frames.is_empty() && messages.is_empty());
        }
        // Then it is taken as absent: the datagram is dropped and the
        // kernel is told whose it was, as if a router had said there is
        // no such host. The neighbour is asked once more, and the
        // datagram that waited behind has its own asked for.
        let (frames, messages) = at(&mut stack, &window, 4000);
        asks_for(&frames, &[nobody, THEIR_IP]);
        assert_eq!(messages.len(), 1);
        assert_eq!(events(&messages[0]), lost(9));
        window.deliver(stack.device(), 0, &arp_reply());
        let (frames, messages) = at(&mut stack, &window, 4005);
        assert_eq!(frames.len(), 1);
        assert_eq!(udp_of(&frames[0]), (5000, 7, b"hello".to_vec()));
        assert!(messages.is_empty());

        // While it keeps not answering, what is for it is dropped at
        // once, and it is asked for no more than once a second.
        assert_eq!(stack.request(&send(1, nobody, 10, b"lost")), Ok(true));
        let (frames, messages) = at(&mut stack, &window, 4500);
        assert!(frames.is_empty());
        assert_eq!(events(&messages[0]), lost(10));
        assert_eq!(stack.request(&send(1, nobody, 11, b"lost")), Ok(true));
        let (frames, messages) = at(&mut stack, &window, 5000);
        asks_for(&frames, &[nobody]);
        assert_eq!(events(&messages[0]), lost(11));
        // Nothing is left to send, and nothing to wait for.
        assert_eq!(stack.idle_for(Instant::from_millis(5001)), None);

        // Left alone for three seconds it is asked for as at first: what
        // is for it waits for the answer, and has it.
        assert_eq!(stack.request(&send(1, nobody, 12, b"found")), Ok(true));
        let (frames, messages) = at(&mut stack, &window, 8000);
        asks_for(&frames, &[nobody]);
        assert!(messages.is_empty());
        window.deliver(stack.device(), 0, &arp_reply_from(nobody));
        let (frames, messages) = at(&mut stack, &window, 8010);
        assert_eq!(frames.len(), 1);
        let found = Ipv4Packet::new_checked(&frames[0][14..]).unwrap();
        assert_eq!(found.dst_addr(), nobody);
        assert!(found.payload().ends_with(b"found"));
        assert!(messages.is_empty());
    }

    #[test]
    fn a_ping_for_a_neighbour_that_never_answers_is_in_no_other_programs_way() {
        let (mut stack, window) = unmet();
        let nobody = Ipv4Address([10, 0, 9, 77]);
        let is_echo = |frame: &[u8]| frame.len() > 14 + 20 && frame[12..14] == [8, 0];
        // Two programs ping, the first of them a neighbour that is not
        // there. Each has its own queue: both neighbours are asked for
        // at once, and the echo for the one that answers leaves.
        assert_eq!(stack.request(&hear(5)), Ok(false));
        assert_eq!(stack.request(&hear(6)), Ok(false));
        let lost = echo(1, b"x");
        assert_eq!(stack.request(&icmp(5, nobody, 64, &lost)), Ok(true));
        assert_eq!(
            stack.request(&icmp(6, THEIR_IP, 64, &echo(2, b"y"))),
            Ok(true)
        );
        let (frames, messages) = at(&mut stack, &window, 1000);
        assert_eq!(frames.len(), 2);
        assert!(is_arp_request_for(&frames[0], nobody));
        assert!(is_arp_request_for(&frames[1], THEIR_IP));
        assert!(messages.is_empty());
        window.deliver(stack.device(), 0, &arp_reply());
        let (frames, _) = at(&mut stack, &window, 1005);
        assert_eq!(frames.len(), 1);
        assert!(is_echo(&frames[0]));
        for ms in [2000, 3000] {
            let (frames, messages) = at(&mut stack, &window, ms);
            assert_eq!(frames.len(), 1);
            assert!(is_arp_request_for(&frames[0], nobody));
            assert!(messages.is_empty());
        }
        // After three seconds the echo nobody will answer is dropped,
        // and the programs that hear are given what this host says of
        // it: no such host, from our own address, with the start of the
        // echo.
        let (frames, messages) = at(&mut stack, &window, 4000);
        assert_eq!(frames.len(), 1);
        assert!(is_arp_request_for(&frames[0], nobody));
        assert_eq!(messages.len(), 1);
        let heard = records(&messages[0]);
        assert_eq!(heard.len(), 1);
        assert_eq!((heard[0].0, heard[0].1), (HEARD, OUR_IP.0));
        let said = Ipv4Packet::new_checked(&heard[0].3[..]).unwrap();
        assert!(said.verify_checksum());
        assert_eq!((said.src_addr(), said.dst_addr()), (OUR_IP, OUR_IP));
        let said = said.payload();
        assert!(Icmpv4Packet::new_checked(said).unwrap().verify_checksum());
        assert_eq!(said[..2], [3, 1]);
        let quoted = Ipv4Packet::new_unchecked(&said[8..]);
        assert_eq!((quoted.src_addr(), quoted.dst_addr()), (OUR_IP, nobody));
        assert_eq!(quoted.protocol(), IpProtocol::Icmp);
        assert_eq!(said[8 + 20..], lost[..8]);
        // From then on, while it keeps not answering, an echo for it is
        // dropped at once and said so.
        assert_eq!(stack.request(&icmp(5, nobody, 64, &lost)), Ok(true));
        let (frames, messages) = at(&mut stack, &window, 4500);
        assert!(frames.is_empty());
        assert_eq!(records(&messages[0]).len(), 1);
        assert_eq!(stack.idle_for(Instant::from_millis(4501)), None);
    }

    /// A record of an `EVENTS`: its socket, what, number and bytes.
    type Event = (u64, u16, u32, Vec<u8>);

    /// The records of an `EVENTS` message.
    fn events(m: &[u8]) -> Vec<Event> {
        assert_eq!(parse_header(m), Some((tcp::OP_EVENTS, 0)));
        let (mut rest, mut out) = (&m[HEADER_LEN..], Vec::new());
        while !rest.is_empty() {
            let sock = u64::from_le_bytes(rest[..8].try_into().unwrap());
            let what = u16::from_le_bytes([rest[8], rest[9]]);
            let len = u16::from_le_bytes([rest[10], rest[11]]) as usize;
            let number = u32::from_le_bytes(rest[12..16].try_into().unwrap());
            out.push((sock, what, number, rest[16..16 + len].to_vec()));
            rest = &rest[16 + len..];
        }
        out
    }

    /// THEIRS says that the datagram we sent from port `local` to its
    /// port `port` found nobody there; the turn that makes, in which no
    /// socket hears, and the events the kernel is told.
    fn nobody_at(
        stack: &mut Stack<crate::port::Port>,
        window: &Window,
        local: u16,
        port: u16,
    ) -> Vec<Event> {
        let said = undelivered_frame(3, 3, IpProtocol::Udp, local, THEIR_IP, port);
        window.deliver(stack.device(), 0, &said);
        stack.poll(Instant::from_millis(1));
        // The card has the slot back for the next.
        turn(stack.device());
        let mut m = Vec::new();
        match stack.arrived(&mut m) {
            Arrived::Nothing => Vec::new(),
            Arrived::All => events(&m),
            Arrived::More => panic!("more than one message"),
        }
    }

    #[test]
    fn a_datagram_that_was_not_delivered_is_told_for_the_socket_of_its_port() {
        let (mut stack, window) = stack();
        assert_eq!(stack.request(&bind(5, 7000)), Ok(false));
        assert_eq!(stack.request(&bind(6, 7001)), Ok(false));
        // Nobody hears ICMP, and the stack does: where it went, and what
        // was said of it.
        assert_eq!(
            nobody_at(&mut stack, &window, 7001, 53),
            [(6, EV_UNDELIVERED, 0, vec![10, 0, 9, 1, 53, 0, 3, 3])]
        );
        // Once.
        assert!(poll(&mut stack).is_empty());
        // From a port no socket has: nobody's.
        assert_eq!(nobody_at(&mut stack, &window, 7002, 53), []);
        // A socket that closed: nobody's.
        assert_eq!(stack.request(&message(OP_CLOSE, 6, &[])), Ok(false));
        assert_eq!(nobody_at(&mut stack, &window, 7001, 53), []);
        assert_eq!(nobody_at(&mut stack, &window, 7000, 53).len(), 1);

        // What another machine sent is not ours to hear of, whatever port
        // it left by.
        let ours = undelivered_frame(3, 3, IpProtocol::Udp, 7000, THEIR_IP, 53);
        let mut quoted = ours[14 + 20 + 8..].to_vec();
        quoted[12..16].copy_from_slice(&[10, 0, 9, 77]);
        let theirs = icmp_frame(&undelivered_message(3, 3, &quoted));
        window.deliver(stack.device(), 0, &theirs);
        assert!(poll(&mut stack).is_empty());
    }

    #[test]
    fn while_a_socket_hears_what_was_not_delivered_is_heard_and_told() {
        let (mut stack, window) = stack();
        assert_eq!(stack.request(&bind(5, 7000)), Ok(false));
        assert_eq!(stack.request(&hear(9)), Ok(false));
        let said = undelivered_frame(11, 0, IpProtocol::Udp, 7000, THEIR_IP, 33434);
        window.deliver(stack.device(), 0, &said);
        stack.poll(Instant::from_millis(1));
        // The packet whole for the sockets that hear, as before...
        let mut m = Vec::new();
        assert_eq!(stack.arrived(&mut m), Arrived::More);
        let heard = records(&m);
        assert_eq!(heard.len(), 1);
        assert_eq!((heard[0].0, heard[0].1), (HEARD, THEIR_IP.0));
        assert_eq!(heard_of(&heard[0].3)[..2], [11, 0]);
        // ...and then whose datagram it was.
        assert_eq!(stack.arrived(&mut m), Arrived::All);
        assert_eq!(
            events(&m),
            [(5, EV_UNDELIVERED, 0, vec![10, 0, 9, 1, 0x9a, 0x82, 11, 0])]
        );
        assert_eq!(stack.arrived(&mut m), Arrived::Nothing);
    }

    #[test]
    fn a_send_leaves_by_the_card_from_the_sockets_port() {
        let (mut stack, window) = stack();
        assert_eq!(stack.request(&bind(5, 7000)), Ok(false));
        assert_eq!(stack.request(&send(5, THEIR_IP, 4000, b"reply")), Ok(true));
        assert!(poll(&mut stack).is_empty());
        let turn = turn(stack.device());
        assert_eq!(turn.len(), 1);
        assert_eq!(
            udp_of(&window.sent(&turn[0])),
            (7000, 4000, b"reply".to_vec())
        );
    }

    #[test]
    fn a_datagram_travels_as_many_hops_as_its_send_says() {
        let (mut stack, window) = stack();
        assert_eq!(stack.request(&bind(5, 7000)), Ok(false));
        // The hop limit and the datagram of each frame a turn sent, which
        // the card then finishes with.
        let left = |stack: &mut Stack<crate::port::Port>| -> Vec<(u8, Vec<u8>)> {
            assert!(poll(stack).is_empty());
            let mut frames = Vec::new();
            for m in turn(stack.device()) {
                if m.op == udrivers::net::OP_TX {
                    let frame = window.sent(&m);
                    frames.push((ipv4_of(&frame)[8], udp_of(&frame).2));
                }
                window.done(stack.device(), &m);
            }
            frames
        };
        let hops = |sent: &[(u8, &[u8])]| -> Vec<(u8, Vec<u8>)> {
            sent.iter().map(|(h, d)| (*h, d.to_vec())).collect()
        };
        // Not said: smoltcp's own.
        let said = send(5, THEIR_IP, 4000, b"any");
        assert_eq!(stack.request(&said), Ok(true));
        assert_eq!(left(&mut stack), hops(&[(64, b"any")]));
        // Said, and said again as another before the stack had a turn:
        // each leaves with its own, in order. What `traceroute` sends.
        // (Two at a time: the bench's card has two frames to send in.)
        let probes: [(u8, &[u8]); 4] = [(1, b"one"), (2, b"two"), (2, b"too"), (3, b"six")];
        for pair in probes.chunks(2) {
            for (limit, data) in pair {
                let said = send_hops(5, THEIR_IP, 4000, *limit, data);
                assert_eq!(stack.request(&said), Ok(true));
            }
            assert_eq!(left(&mut stack), hops(pair));
        }
        // Not said again, after it was: smoltcp's own again; and the most
        // there is.
        assert_eq!(stack.request(&said), Ok(true));
        assert_eq!(left(&mut stack), hops(&[(64, b"any")]));
        let far = send_hops(5, THEIR_IP, 4000, 255, b"far");
        assert_eq!(stack.request(&far), Ok(true));
        assert_eq!(left(&mut stack), hops(&[(255, b"far")]));
    }

    #[test]
    fn what_a_socket_sent_leaves_though_it_closes_at_once() {
        let (mut stack, window) = stack();
        assert_eq!(stack.request(&bind(5, 7000)), Ok(false));
        assert_eq!(stack.request(&send(5, THEIR_IP, 4000, b"last")), Ok(true));
        assert_eq!(stack.request(&send(5, THEIR_IP, 4001, b"words")), Ok(true));
        // The close comes before the stack had a turn.
        assert_eq!(stack.request(&message(OP_CLOSE, 5, &[])), Ok(false));
        assert_eq!(stack.sockets(), 0);
        assert!(poll(&mut stack).is_empty());
        let sent: Vec<_> = turn(stack.device())
            .iter()
            .map(|m| udp_of(&window.sent(m)))
            .collect();
        assert_eq!(
            sent,
            [
                (7000, 4000, b"last".to_vec()),
                (7000, 4001, b"words".to_vec())
            ]
        );
    }

    #[test]
    fn the_longest_datagram_is_what_one_frame_carries() {
        let (mut stack, window) = stack();
        assert_eq!(stack.max_datagram(), 1472);
        assert_eq!(stack.request(&bind(5, 7000)), Ok(false));
        let long = vec![0x5au8; 1473];
        assert_eq!(
            stack.request(&send(5, THEIR_IP, 4000, &long)),
            Err(Refused::TooLong)
        );
        assert_eq!(
            stack.request(&send(5, THEIR_IP, 4000, &long[..1472])),
            Ok(true)
        );
        poll(&mut stack);
        let turn = turn(stack.device());
        assert_eq!(turn.len(), 1);
        assert_eq!(turn[0].len as usize, 1514);
        assert_eq!(udp_of(&window.sent(&turn[0])).2, &long[..1472]);
        // And one that long arrives whole.
        window.deliver(stack.device(), 0, &udp_frame(4000, 7000, &long[..1472]));
        let got = poll(&mut stack);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].3, &long[..1472]);
    }

    #[test]
    fn what_cannot_be_done_is_refused_and_changes_nothing() {
        let (mut stack, _window) = stack();
        assert_eq!(stack.request(&[0; 15]), Err(Refused::Malformed));
        assert_eq!(stack.request(&message(9, 5, &[])), Err(Refused::Malformed));
        assert_eq!(
            stack.request(&message(OP_DATA, 5, &[0; 8])),
            Err(Refused::Malformed)
        );
        assert_eq!(
            stack.request(&message(OP_BIND, 5, &[1])),
            Err(Refused::Malformed)
        );
        assert_eq!(
            stack.request(&message(OP_BIND, 5, &[1, 2, 3])),
            Err(Refused::Malformed)
        );
        assert_eq!(
            stack.request(&message(OP_CLOSE, 5, &[0])),
            Err(Refused::Malformed)
        );
        assert_eq!(
            stack.request(&message(OP_SEND, 5, &[0; 7])),
            Err(Refused::Malformed)
        );
        assert_eq!(stack.request(&bind(5, 0)), Err(Refused::Bind));
        assert_eq!(
            stack.request(&send(5, THEIR_IP, 4000, b"x")),
            Err(Refused::NoSocket)
        );
        assert_eq!(stack.request(&bind(5, 7000)), Ok(false));
        assert_eq!(stack.request(&bind(5, 7001)), Err(Refused::Bind));
        // Port 0, and a network this card is not on.
        assert_eq!(
            stack.request(&send(5, THEIR_IP, 0, b"x")),
            Err(Refused::Unreachable)
        );
        assert_eq!(
            stack.request(&send(5, Ipv4Address([192, 168, 1, 1]), 53, b"x")),
            Err(Refused::Unreachable)
        );
        assert_eq!(stack.sockets(), 1);
        assert_eq!(stack.idle_for(Instant::from_millis(1)), None);
        assert!(turn(stack.device()).is_empty());
    }

    #[test]
    fn a_closed_socket_hears_nothing_and_its_port_can_be_bound_again() {
        let (mut stack, window) = stack();
        // A close for a socket never bound is not an error: the kernel
        // tells every close.
        assert_eq!(stack.request(&message(OP_CLOSE, 5, &[])), Ok(false));
        assert_eq!(stack.request(&bind(5, 7000)), Ok(false));
        assert_eq!(stack.request(&message(OP_CLOSE, 5, &[])), Ok(false));
        assert_eq!(stack.sockets(), 0);
        window.deliver(stack.device(), 0, &udp_frame(4000, 7000, b"late"));
        assert!(poll(&mut stack).is_empty());
        // What smoltcp answers to a datagram for no socket (an ICMP error)
        // is the card's to finish with.
        for m in turn(stack.device()) {
            window.done(stack.device(), &m);
        }
        assert_eq!(stack.request(&bind(6, 7000)), Ok(false));
        window.deliver(stack.device(), 1, &udp_frame(4000, 7000, b"now"));
        let got = poll(&mut stack);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, 6);
    }

    #[test]
    fn datagrams_wait_for_the_card_and_past_so_many_are_refused() {
        let (mut stack, window) = stack();
        assert_eq!(stack.request(&bind(5, 7000)), Ok(false));
        // The card has TX slots for the first ones; the rest wait in the
        // socket, and one more than it holds is refused.
        for i in 0..TX + TX_DATAGRAMS {
            assert_eq!(
                stack.request(&send(5, THEIR_IP, 4000, &[i as u8])),
                Ok(true)
            );
            poll(&mut stack);
        }
        assert_eq!(
            stack.request(&send(5, THEIR_IP, 4000, b"x")),
            Err(Refused::Full)
        );
        // As the card finishes with a slot, the next goes, in order.
        let mut seen = Vec::new();
        while seen.len() < TX + TX_DATAGRAMS {
            let turn = turn(stack.device());
            assert!(!turn.is_empty(), "the stack stopped sending");
            for m in &turn {
                seen.push(udp_of(&window.sent(m)).2[0]);
                window.done(stack.device(), m);
            }
            poll(&mut stack);
        }
        assert_eq!(seen, (0..(TX + TX_DATAGRAMS) as u8).collect::<Vec<_>>());
    }

    #[test]
    fn more_datagrams_than_a_message_holds_take_another() {
        let (mut stack, window) = stack();
        assert_eq!(stack.request(&bind(5, 7000)), Ok(false));
        // 48 of the longest: 44 fit one message.
        let long = vec![0x77u8; 1472];
        for i in 0..48u16 {
            let slot = (i % RX as u16) as u32;
            window.deliver(stack.device(), slot, &udp_frame(4000 + i, 7000, &long));
            stack.poll(Instant::from_millis(1));
            turn(stack.device());
        }
        let mut m = Vec::new();
        assert!(!stack.brought_bytes(), "nothing given yet");
        assert_eq!(stack.arrived(&mut m), Arrived::More);
        assert!(stack.brought_bytes(), "a program has something to answer");
        assert!(m.len() <= MESSAGE_MAX);
        let first = records(&m);
        assert_eq!(first.len(), 44);
        assert_eq!(stack.arrived(&mut m), Arrived::All);
        let second = records(&m);
        assert_eq!(second.len(), 4);
        // In the order they arrived, none twice.
        let ports: Vec<u16> = first.iter().chain(&second).map(|r| r.2).collect();
        assert_eq!(ports, (4000..4048).collect::<Vec<_>>());
        assert!(stack.brought_bytes());
        assert_eq!(stack.arrived(&mut m), Arrived::Nothing);
        assert!(!stack.brought_bytes());
    }

    #[test]
    fn a_datagram_for_a_neighbour_not_met_asks_for_it_and_goes_when_it_answers() {
        let mut bench = Bench::new();
        let Bench { window, iface, .. } = {
            // Nobody met: no `meet()`.
            bench.poll();
            bench
        };
        let mut stack = Stack::new(iface);
        assert_eq!(stack.request(&bind(5, 7000)), Ok(false));
        assert_eq!(stack.request(&send(5, THEIR_IP, 4000, b"wait")), Ok(true));
        poll(&mut stack);
        let asked = turn(stack.device());
        assert_eq!(asked.len(), 1);
        assert!(is_arp_request_for(&window.sent(&asked[0]), THEIR_IP));
        window.done(stack.device(), &asked[0]);
        // The datagram is still to go: the stack must be polled again
        // without a frame to make it.
        assert!(stack.idle_for(Instant::from_millis(1)).is_some());
        // THEIRS answers, and the datagram follows.
        window.deliver(stack.device(), 0, &arp_reply());
        poll(&mut stack);
        let sent: Vec<_> = turn(stack.device())
            .into_iter()
            .filter(|m| m.op == udrivers::net::OP_TX)
            .collect();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            udp_of(&window.sent(&sent[0])),
            (7000, 4000, b"wait".to_vec())
        );
        assert_eq!(stack.idle_for(Instant::from_millis(2)), None);
    }

    /// A `RAW` as the kernel writes it.
    fn raw_open(sock: u64, protocol: u8) -> Vec<u8> {
        message(OP_RAW, sock, &[protocol, 0, 0, 0])
    }

    /// An IPv4 packet as a program that writes its own header makes it:
    /// no sum, and an identification that will not travel.
    fn made(from: Ipv4Address, to: Ipv4Address, protocol: u8, hops: u8, body: &[u8]) -> Vec<u8> {
        let mut packet = vec![0x45, 0];
        packet.extend_from_slice(&((IP_HEADER + body.len()) as u16).to_be_bytes());
        packet.extend_from_slice(&[0x12, 0x34, 0, 0, hops, protocol, 0, 0]);
        packet.extend_from_slice(&from.0);
        packet.extend_from_slice(&to.0);
        packet.extend_from_slice(body);
        packet
    }

    #[test]
    fn a_raw_sockets_packet_leaves_as_it_was_made_from_the_cards_address() {
        let (mut stack, window) = stack();
        assert_eq!(stack.request(&raw_open(5, 17)), Ok(false));
        assert_eq!(stack.raws(), 1);
        let nowhere = Ipv4Address::UNSPECIFIED;
        let packet = made(
            nowhere,
            THEIR_IP,
            17,
            7,
            b"\x9c\x40\x1b\x58\x00\x0c\x00\x00data",
        );
        assert_eq!(stack.request(&message(OP_PACKET, 5, &packet)), Ok(true));
        // And one of another protocol, which Linux lets the same socket
        // send when it writes the header.
        let other = made(OUR_IP, THEIR_IP, 89, 1, b"hello, routers");
        assert_eq!(stack.request(&message(OP_PACKET, 5, &other)), Ok(true));
        assert!(poll(&mut stack).is_empty());
        let turn = turn(stack.device());
        assert_eq!(turn.len(), 2);
        let sent: Vec<Vec<u8>> = turn.iter().map(|m| ipv4_of(&window.sent(m))).collect();
        for (sent, (protocol, hops, body)) in sent.iter().zip([
            (IpProtocol::Udp, 7, &packet[IP_HEADER..]),
            (IpProtocol::from(89), 1, &other[IP_HEADER..]),
        ]) {
            let ip = Ipv4Packet::new_checked(&sent[..]).unwrap();
            assert!(ip.verify_checksum());
            assert_eq!(ip.protocol(), protocol);
            assert_eq!((ip.src_addr(), ip.dst_addr()), (OUR_IP, THEIR_IP));
            assert_eq!(ip.hop_limit(), hops);
            assert_eq!(ip.payload(), body);
        }
    }

    #[test]
    fn what_arrives_of_a_raw_sockets_protocol_is_told_whole_and_still_delivered() {
        let (mut stack, window) = stack();
        assert_eq!(stack.request(&bind(4, 7000)), Ok(false));
        assert_eq!(stack.request(&raw_open(5, 17)), Ok(false));
        assert_eq!(stack.request(&raw_open(6, 17)), Ok(false));
        // A socket of the protocol no packet is of hears nothing.
        assert_eq!(stack.request(&raw_open(7, 255)), Ok(false));
        window.deliver(stack.device(), 0, &udp_frame(4000, 7000, b"hello"));
        let got = poll(&mut stack);
        // The datagram for its socket, and the packet once for whichever
        // raw sockets: socket 0, from THEIRS, no port.
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], told(4, 4000, b"hello"));
        assert_eq!((got[1].0, got[1].1, got[1].2), (HEARD, THEIR_IP.0, 0));
        let ip = Ipv4Packet::new_checked(&got[1].3[..]).unwrap();
        assert_eq!(ip.protocol(), IpProtocol::Udp);
        assert_eq!((ip.src_addr(), ip.dst_addr()), (THEIR_IP, OUR_IP));
        let udp = UdpPacket::new_checked(ip.payload()).unwrap();
        assert_eq!((udp.src_port(), udp.dst_port()), (4000, 7000));
        assert_eq!(udp.payload(), b"hello");
        // What is heard of ICMP is not theirs: nobody said `HEAR`.
        window.deliver(stack.device(), 1, &echo_reply(7, 1, b"pong"));
        assert!(poll(&mut stack).is_empty());
        // While one speaks the protocol it is heard; after the last, not.
        assert_eq!(stack.request(&message(OP_CLOSE, 5, &[])), Ok(false));
        window.deliver(stack.device(), 2, &udp_frame(4000, 7000, b"again"));
        assert_eq!(poll(&mut stack).len(), 2);
        assert_eq!(stack.request(&message(OP_CLOSE, 6, &[])), Ok(false));
        assert_eq!(stack.request(&message(OP_CLOSE, 7, &[])), Ok(false));
        assert_eq!(stack.raws(), 0);
        window.deliver(stack.device(), 3, &udp_frame(4000, 7000, b"last"));
        assert_eq!(poll(&mut stack), [told(4, 4000, b"last")]);
    }

    #[test]
    fn a_raw_packet_that_cannot_go_is_refused() {
        let (mut stack, _window) = stack();
        let packet = made(OUR_IP, THEIR_IP, 17, 64, b"12345678");
        // Not a raw socket: none, and one of another kind.
        assert_eq!(
            stack.request(&message(OP_PACKET, 5, &packet)),
            Err(Refused::NoSocket)
        );
        assert_eq!(stack.request(&bind(4, 7000)), Ok(false));
        assert_eq!(
            stack.request(&message(OP_PACKET, 4, &packet)),
            Err(Refused::NoSocket)
        );
        // ICMP has its own bargain, a socket is one thing, and socket 0
        // is not a socket.
        assert_eq!(stack.request(&raw_open(5, 1)), Err(Refused::Malformed));
        assert_eq!(stack.request(&raw_open(4, 17)), Err(Refused::Bind));
        assert_eq!(stack.request(&raw_open(HEARD, 17)), Err(Refused::Bind));
        assert_eq!(stack.request(&raw_open(5, 17)), Ok(false));
        assert_eq!(stack.request(&raw_open(5, 6)), Err(Refused::Bind));
        assert_eq!(
            stack.request(&message(OP_RAW, 6, &[17])),
            Err(Refused::Malformed)
        );
        let refused = |stack: &mut Stack<crate::port::Port>, packet: &[u8]| {
            stack.request(&message(OP_PACKET, 5, packet)).unwrap_err()
        };
        // Not a packet: cut short, of IPv6, longer or shorter than it says,
        // with no hops to travel.
        assert_eq!(refused(&mut stack, &packet[..19]), Refused::Malformed);
        let mut six = packet.clone();
        six[0] = 0x65;
        assert_eq!(refused(&mut stack, &six), Refused::Malformed);
        let mut long = packet.clone();
        long.push(0);
        assert_eq!(refused(&mut stack, &long), Refused::Malformed);
        assert_eq!(refused(&mut stack, &packet[..27]), Refused::Malformed);
        let spent = made(OUR_IP, THEIR_IP, 17, 0, b"12345678");
        assert_eq!(refused(&mut stack, &spent), Refused::Malformed);
        // More than a frame carries.
        let room = stack.max_datagram() + 8;
        let fits = made(OUR_IP, THEIR_IP, 17, 64, &vec![0; room]);
        assert_eq!(stack.request(&message(OP_PACKET, 5, &fits)), Ok(true));
        let over = made(OUR_IP, THEIR_IP, 17, 64, &vec![0; room + 1]);
        assert_eq!(refused(&mut stack, &over), Refused::TooLong);
        // Somewhere no way leads.
        let far = made(OUR_IP, Ipv4Address([192, 0, 2, 1]), 17, 64, b"12345678");
        assert_eq!(refused(&mut stack, &far), Refused::Unreachable);
        // More protocols than one socket sends.
        for protocol in 100..103 {
            let packet = made(OUR_IP, THEIR_IP, protocol, 64, b"x");
            assert_eq!(stack.request(&message(OP_PACKET, 5, &packet)), Ok(true));
        }
        let fifth = made(OUR_IP, THEIR_IP, 103, 64, b"x");
        assert_eq!(refused(&mut stack, &fifth), Refused::Full);
    }
}
