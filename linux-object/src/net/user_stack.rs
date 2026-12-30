//! Sockets served by a network stack that runs as a process.
//!
//! The kernel has no stack of its own. `tools/eclipse-netstack` is smoltcp
//! in a process, with the machine's cards, and this is how a program
//! reaches it: the process registers one end of a channel
//! (`eclipse_netstack_serve`), and a datagram socket of any program is a
//! [`ServedUdpSocket`]. The descriptor, its flags, `poll` and `close` stay
//! here, as for any socket; what the socket sends and receives goes over the
//! channel.
//!
//! Every message is one way. Nothing here waits for an answer, so nothing a
//! program does on its socket can be held up by the stack beyond the stack
//! not delivering:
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
//! little-endian, the addresses as they are written. A `DATA` carries
//! every datagram a turn of the stack took off the card, for whichever
//! sockets (its header's socket is zero): one message wakes the kernel
//! once for all of them. The kernel numbers the
//! sockets and gives out the ports: `bind` answers at once, as the `Socket`
//! trait wants, and two sockets never get one port for the same version
//! of IP (`only`: see "IPv6 sockets"). A datagram that arrives
//! is queued on its socket here, up to [`RX_QUEUE_BYTES`], so `recvfrom` and
//! `poll` are answered from this side without a trip to the stack; past
//! that it is dropped, as a full receive buffer drops. Each `SEND` says
//! how many hops its datagram may travel, which is the socket's `IP_TTL`
//! (`IP_MULTICAST_TTL` to a group): the socket's options are kept here
//! and the stack has none of them. A hop limit of 0 is the stack's own
//! choice, and what a kernel from before the byte had a meaning sends.
//!
//! What this trusts: the stack is a process the system started for the
//! purpose. It sees every datagram of the sockets it serves and can forge
//! what they receive, as a card's driver can; a message it sends that names
//! no socket, or is no message, is dropped.
//!
//! A stream socket ([`ServedTcpSocket`], in `tcp`) is the same bargain: the
//! connection is the stack's, a smoltcp socket there, and what the program
//! has read from and may write to is counted here, so `read`, `write` and
//! `poll` answer without a trip:
//!
//! ```text
//! CONNECT  (kernel to stack)  16  [u8; 4] to  20  u16 port  22  u16 local port  24  u32 window  (28  [u8; 4] from)
//! LISTEN   (kernel to stack)  16  u16 port  18  u16 backlog  20  u32 window  (24  [u8; 4] at)
//! WRITE    (kernel to stack)  16  the bytes
//! SHUTDOWN (kernel to stack)
//! WINDOW   (kernel to stack)  16  u32 bytes
//! EVENTS   (stack to kernel)  16  one record after another, to the end:
//!              0  u64 socket  8  u16 what  10  u16 length  12  u32 number  16  `length` bytes
//!     CONNECTED  number: the bytes the stack takes
//!     FAILED     number: why (refused, timed out, reset, unreachable, no room,
//!                unreachable as IPv6)
//!                bytes: none, or u8 type, u8 code of the ICMP message that
//!                said the peer is unreachable (of the ICMPv6 message, for
//!                the last)
//!     ACCEPTED   socket: the listener.  number: the bytes the stack takes.
//!                bytes: u64 the new socket, [u8; 4] from, u16 port, u16 zero
//!     BYTES      bytes: what arrived
//!     EOF        the peer will send no more
//!     CREDIT     number: more bytes the stack takes
//!     UNDELIVERED  socket: a datagram socket's.
//!                bytes: [u8; 4] to, u16 port, u8 type, u8 code
//!     UNDELIVERED6 socket: a datagram socket's.
//!                bytes: [u8; 16] to, u16 port, u8 type, u8 code (ICMPv6's)
//! ```
//!
//! Bytes are counted both ways, so neither side holds more than it said
//! it would. The stack says how many bytes it takes (`CONNECTED`,
//! `ACCEPTED`, then `CREDIT` as the peer acknowledges them) and a `WRITE`
//! never carries more: a program that writes faster than the peer reads
//! finds its socket not writable. The kernel says how many bytes it
//! takes (`window`, then `WINDOW` as the program reads them) and the
//! stack sends no more `BYTES` than that: a program that does not read
//! closes the peer's window, as it should. A connection that arrives on
//! a listener is numbered by the stack, with [`ACCEPTED_BIT`] set, so its
//! numbers never meet the kernel's.
//!
//! # ICMP
//!
//! `ping` asks for a socket that speaks ICMP, and it is served too
//! ([`ServedIcmpSocket`], in `icmp`): the raw one (`SOCK_RAW`), which
//! writes whole ICMP messages and reads whole IP packets, and the one that
//! only pings (`SOCK_DGRAM`):
//!
//! ```text
//! HEAR    (kernel to stack)
//! ICMP    (kernel to stack)  16  [u8; 4] to  20  u8 hop limit  21  three zero  24  the ICMP message
//! ```
//!
//! The stack keeps no ICMP socket apart from another: while one hears
//! (from its `HEAR` to its `CLOSE`) every IPv4 packet of ICMP the card
//! brings goes to the kernel, whole, as a record of a `DATA` for socket 0
//! and port 0, and the kernel gives each socket what is its own -- a raw
//! one all of them, as Linux does, and one that pings the answers to its
//! own echoes. An `ICMP` is a message to send for a socket that hears,
//! behind an IPv4 header the stack writes, with the hop limit the socket
//! has (`IP_TTL`). An echo to this machine is answered here, and never
//! reaches the stack.
//!
//! # Raw sockets
//!
//! A raw socket of IPv4 of any other protocol is served as well
//! ([`ServedRawSocket`], in `raw`): what a program opens to speak a
//! protocol of its own, or to write whole packets (`IP_HDRINCL`,
//! `IPPROTO_RAW`):
//!
//! ```text
//! RAW     (kernel to stack)  16  u8 protocol  17  three zero
//! PACKET  (kernel to stack)  16  the IPv4 packet, whole
//! ```
//!
//! From its `RAW` to its `CLOSE` every IPv4 packet of the socket's
//! protocol the card brings goes to the kernel as what is heard of ICMP
//! does -- a record for socket 0 -- and the kernel gives each raw socket
//! the packets of its protocol. The stack still does with them what it
//! did. A `PACKET` leaves as it is, but from the card's address when it
//! is from nowhere and with its sum done again; the header is the
//! kernel's, or the program's when it writes its own.
//!
//! The raw sockets of `AF_INET6` that are not of ICMPv6 are served too
//! (`raw6`): `RAW6` and `PACKET6`, whose IPv6 header the stack writes.
//!
//! # What was not delivered
//!
//! A router that has no way on, or a host with nobody at the port, says
//! so in an ICMP message about what it could not deliver. The stack
//! reads those, heard or not, and says whose it was: `UNDELIVERED` for a
//! datagram, by the port it left from, and `FAILED` with the message's
//! type and code for a connect under way, which ends there. What the
//! program is told is decided here, and it is what Linux tells it
//! ([`icmp::undelivered_error`]):
//!
//! - a connect fails with the error the message means: `EHOSTUNREACH`
//!   for a host, `ENETUNREACH` for a network, `ECONNREFUSED` for a port.
//! - a datagram socket hears of it only when it is connected to where
//!   the datagram went, and only of what does not mend by itself (nobody
//!   at the port: `ECONNREFUSED`). Its next read or write fails with the
//!   error, once; `SO_ERROR` takes it too, and `poll` says there is
//!   one (`POLLERR`, with nothing to read). A socket
//!   that is not connected is told nothing, as on Linux without
//!   `IP_RECVERR`, which is not kept here.
//!
//! A datagram for a port of this machine that no socket has is refused
//! the same way, by the kernel itself.
//!
//! What travelled as IPv6 has ICMPv6 say it, with its own types and
//! codes, and the stack passes those on as they are: `UNDELIVERED6` for
//! a datagram and `FAILED` with "unreachable as IPv6" for a connect. The
//! errors are Linux's for them ([`icmp6::undelivered_error`]): nobody
//! answers at the address is `EHOSTUNREACH`, which is also what the
//! stack says to itself of a neighbour that does not answer; nobody at
//! the port, `ECONNREFUSED`; forbidden on the way, `EACCES`.
//!
//! # Groups
//!
//! A program that asks to hear a group (`IP_ADD_MEMBERSHIP`) makes the
//! machine a member of it, and the stack is told of the machine, not of
//! the socket (`groups`):
//!
//! ```text
//! JOIN    (kernel to stack)  16  [u8; 4] group
//! LEAVE   (kernel to stack)  16  [u8; 4] group
//! ```
//!
//! The groups of IPv6 are kept the same way (`IPV6_JOIN_GROUP`, `JOIN6`
//! and `LEAVE6`, in `groups6`).
//!
//! What arrives for the group arrives for the socket that has the port,
//! and what a socket here sends to it reaches the member in this machine
//! as well as the card.
//!
//! # What the card has carried
//!
//! The frames are the stack's and so is the count of them, which the
//! machine's interface has to show (`/proc/net/dev`, `ifconfig`):
//!
//! ```text
//! COUNTS  (stack to kernel)  16  eight u64: received bytes, frames, errors, dropped,
//!                                           then sent bytes, frames, errors, dropped
//! ```
//!
//! Each is how many since the process started, said every now and then
//! while they change and not for each frame. What is kept here
//! ([`StackLink::carried`]) is the sum of how much each grew, so the
//! interface's counts go on from where they were when a stack dies and
//! another comes, and a number that goes back adds nothing.
//!
//! # The card's IPv6 addresses
//!
//! The stack makes them, from its card and from what the link's router
//! says, and they come and go while it runs. The machine's interface
//! shows them (`ifconfig`, `ip -6`, `/proc/net/if_inet6`), so the stack
//! says all of them each time one changes:
//!
//! ```text
//! SIX     (stack to kernel)  16  [u8; 16] the router, or zeroes  32  one address after another, to the end:
//!             0  [u8; 16] address  16  u8 the bits of its network's prefix  17  seven zero
//! ```
//!
//! What is kept here ([`StackLink::sixes`]) is the last of them, and
//! nothing once the stack is gone.
//!
//! # This machine
//!
//! What a program sends to 127.0.0.0/8, or to the stack's own address, is
//! for another program of this machine, and neither the card nor the
//! stack has anything to add to it. It does not go to the stack: the
//! kernel has both sockets, so a datagram goes from the one straight onto
//! the queue of the one that has the port, and a connection is two stream
//! sockets joined to each other -- what one writes is what the other has
//! to read, and what the other reads is the room the one gets back. The
//! same sockets, queues and counts as above, with the kernel saying to
//! each end what the stack would have said; no TCP, and no message. A
//! socket bound to an address of 127.0.0.0/8 is this machine's alone: the
//! stack is never told of it, so nothing from the card reaches it.
//!
//! # A stack that comes and goes
//!
//! The sockets are the machine's, not the stack process's
//! ([`StackLink`]). A program opens one before any stack is served, and
//! it works for what stays in the machine; what would leave it is
//! `ENETDOWN` until a stack comes. When the process dies -- it is a
//! process, it can be restarted -- a socket that listens goes on
//! listening and a datagram socket keeps its port, and the next process
//! to serve is told of them (`LISTEN`, `BIND`) as if they had just been
//! made. What ends with the process is what only it had, the TCP of the
//! connections it carried: those are over (`ENETDOWN`, once, then the
//! end), as when a machine in between forgets a connection. The numbers
//! it gave out are forgotten with it, so the next can give them again.
//!
//! # IPv6 sockets
//!
//! A program does not ask what the stack speaks before it opens its
//! socket: plenty of them listen on an `AF_INET6` socket at `::` and
//! expect IPv4 to arrive there too. So an `AF_INET6` socket is served
//! like any other, and carries IPv4: `::` is every address,
//! `::ffff:a.b.c.d` is `a.b.c.d`, and `::1` is this machine, which no
//! version of IP has a part in. Such a socket is told its IPv4 addresses
//! the same way, as `::ffff:a.b.c.d`.
//!
//! A datagram socket of that family carries IPv6 as well. What it sends
//! to any other IPv6 address travels as IPv6, and what arrives as IPv6
//! for its port is its own, with the longer address:
//!
//! ```text
//! SEND6   (kernel to stack)  16  [u8; 16] to   32  u16 port  34  u8 hop limit  35  u8 zero  36  the datagram
//! DATA6   (stack to kernel)  16  one record after another, to the end:
//!             0  u64 socket  8  [u8; 16] from  24  u16 port  26  u16 length  28  the datagram
//! ```
//!
//! Where the card has no way to
//! ([`Sixes::reaches`]) is `ENETUNREACH`, and an address of the card's
//! own is this machine, like `::1`. How many hops such a datagram may
//! travel is the socket's `IPV6_UNICAST_HOPS` (`IPV6_MULTICAST_HOPS` to
//! a group), as `IP_TTL` is for what travels as IPv4: `traceroute -6`
//! sends one that may travel one, then two.
//!
//! What a socket of that family is asked about its options of IPv6's
//! level it answers itself ([`Socket::getsockopt_own`]): the hops, and
//! whether it is for IPv6 only.
//!
//! Which it is once it is told so (`IPV6_V6ONLY`), before it has a port.
//! A program that listens on one socket of each family tells its
//! `AF_INET6` one that, and gives both the same port: so a port is a
//! socket's for the versions of IP it takes ([`Takes`]), and one that
//! takes IPv4 and one that takes IPv6 have the same one. The stack is
//! told with each `BIND` (`only`: 0 for both, 4, or 6), and gives each
//! socket what arrived as its own; an `AF_INET` socket's says 4, so what
//! arrives as IPv6 for a port only it has is refused, as Linux refuses
//! it. A socket that is for IPv6 only has no way to an address of IPv4
//! however it is written (`ENETUNREACH`), and cannot be bound to one
//! (`EINVAL`). In this machine, what is sent to `::1` is for it and what
//! is sent to 127.0.0.1 is not; and it is told this machine is `::1`,
//! where a socket for both is told `::ffff:127.0.0.1`.
//!
//! So does a stream socket of that family. It connects to any other
//! IPv6 address with `CONNECT6`, and is told with `CONNECTED` which of
//! the card's addresses it connected from, which the stack chooses. It
//! listens with `LISTEN6`, for what arrives as either, or with
//! `LISTEN6ONLY` once it was told `IPV6_V6ONLY`; an `AF_INET` socket
//! listens with `LISTEN`, and who knocks at its port as IPv6 is refused
//! unless another listens there for that. A connection that arrives as
//! IPv6 is an `ACCEPTED6`:
//!
//! ```text
//! CONNECT6 (kernel to stack)  16  [u8; 16] to  32  u16 port  34  u16 local port  36  u32 window  (40  [u8; 16] from)
//! LISTEN6  (kernel to stack)  as LISTEN  (24  [u8; 16] at)
//! LISTEN6ONLY (kernel to stack)  as LISTEN6
//!     CONNECTED  bytes: none, or [u8; 16] the address it connected from
//!     ACCEPTED6  as ACCEPTED.  bytes: u64 the new socket, [u8; 16] from,
//!                u16 port, u16 zero, [u8; 16] the address it arrived at
//! ```
//!
//! And so do the sockets that speak ICMPv6, what `ping -6` opens
//! ([`icmp6`]):
//!
//! ```text
//! ICMP6   (kernel to stack)  16  [u8; 16] to  32  u8 hop limit  33  three zero  36  the ICMPv6 message
//! HEAR6   (kernel to stack)
//! ```
//!
//! As `ICMP` and `HEAR`, with two differences. The stack chooses the
//! address the message is from, and ICMPv6's sum covers it: so the sum
//! is the stack's to write, and the kernel leaves its place alone. And
//! what such a socket hears comes as records of a `DATA6` for socket 0,
//! each a whole IPv6 packet of ICMPv6 whose sum the stack saw is right.

use crate::error::{LxError, LxResult};
use crate::fs::{FileLike, OpenFlags, PollStatus};
use crate::net::*;
use crate::sync::{Event, EventBus};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use async_trait::async_trait;
use core::convert::TryInto;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;
use kernel_hal::drivers::net::stack_card::{Carried, More, Sixes};
use kernel_hal::sync::Mutex;
use log::warn;
use zcore_drivers::wire::{IpAddress, IpEndpoint, Ipv4Address, Ipv6Address, Ipv6Cidr};
use zircon_object::impl_kobject;
use zircon_object::ipc::{Channel, MessagePacket};
use zircon_object::object::*;
use zircon_object::{ZxError, ZxResult};

pub mod boot;
pub mod cards;
mod groups;
mod groups6;
mod icmp;
mod icmp6;
pub mod more;
pub mod neigh;
mod raw;
mod raw6;
mod tcp;
pub use groups::{join_message, leave_message, Membership, MEMBERSHIPS_MAX, OP_JOIN, OP_LEAVE};
pub use groups6::{join6_message, leave6_message, Membership6, MEMBERSHIPS6_MAX};
pub use groups6::{OP_JOIN6, OP_LEAVE6};
pub use icmp::ServedIcmpSocket;
pub use raw::ServedRawSocket;
pub use raw6::{packet6_message, raw6_message, OP_PACKET6, OP_RAW6};
pub use tcp::ServedTcpSocket;
pub use tcp::{fastopen_key_bytes, fastopen_key_text, forget_fastopen_cookies};

/// The operations of a message.
pub const OP_BIND: u32 = 1;
pub const OP_SEND: u32 = 2;
pub const OP_CLOSE: u32 = 3;
pub const OP_DATA: u32 = 4;
pub const OP_CONNECT: u32 = 5;
pub const OP_LISTEN: u32 = 6;
pub const OP_WRITE: u32 = 7;
pub const OP_SHUTDOWN: u32 = 8;
pub const OP_WINDOW: u32 = 9;
pub const OP_EVENTS: u32 = 10;
pub const OP_HEAR: u32 = 11;
pub const OP_ICMP: u32 = 12;
pub const OP_COUNTS: u32 = 13;
pub const OP_SIX: u32 = 16;
pub const OP_TAP: u32 = 26;
pub const OP_FRAME: u32 = 27;
pub const OP_FRAMES: u32 = 28;
pub const OP_RAW: u32 = 29;
pub const OP_PACKET: u32 = 30;
pub const OP_SEND6: u32 = 17;
pub const OP_DATA6: u32 = 18;
pub const OP_CONNECT6: u32 = 19;
pub const OP_LISTEN6: u32 = 20;
pub const OP_ICMP6: u32 = 21;
pub const OP_HEAR6: u32 = 22;
pub const OP_LISTEN6ONLY: u32 = 23;
/// `PING` (kernel to stack, then the same back): the kernel's watch asks it
/// of a stack that has said nothing for a while, to tell a quiet stack from
/// a hung one ([`Serving::ping`]).
pub const OP_PING: u32 = 41;
/// `CARDS` (kernel to stack, nothing after the header): the kernel has a
/// card to lend that it did not have when the stack started -- a TUN or
/// TAP interface that came up (`crate::net::tun`) -- and the stack borrows
/// what it finds, as it did at its start.
pub const OP_CARDS: u32 = 42;
/// The knobs of `/proc/sys/net` that the stack's TCP reads, after one of
/// them changed: `dir/name=value` lines.
pub const OP_KNOBS: u32 = 43;
/// A socket option the stack's TCP follows, for a connection or a
/// listener the stack has: `16 u32 level  20 u32 option  24 i32 value`.
pub const OP_SOCKOPT: u32 = 44;
/// Ask the stack for a connection's `struct tcp_info`: it answers with
/// an `INFO` record, of the bytes.
pub const OP_INFO: u32 = 45;
/// What the next `CONNECT` of a socket opens with, by TCP Fast Open:
/// `16 u8 with an option  17 u8 the old one  18 u8 the cookie's length
/// 19 u8 0`, the cookie, then the bytes its SYN carries
/// ([`fastopen_message`]).
pub const OP_FASTOPEN: u32 = 46;

/// `FASTOPEN`: the next connect of `sock` says `option` (a cookie, empty
/// to ask for one, `true` for the old option; none for data without a
/// cookie) and carries `data` in its SYN.
pub fn fastopen_message(
    sock: u64,
    option: Option<(&[u8], bool)>,
    data: &[u8],
    waits: bool,
) -> Vec<u8> {
    let (cookie, exp) = option.unwrap_or((&[], false));
    let mut m = header(OP_FASTOPEN, sock, 4 + cookie.len() + data.len());
    m.extend_from_slice(&[
        option.is_some() as u8,
        exp as u8,
        cookie.len() as u8,
        waits as u8,
    ]);
    m.extend_from_slice(cookie);
    m.extend_from_slice(data);
    m
}

/// `SOCKOPT` of an option that is bytes (`TCP_FASTOPEN_KEY`): the value
/// is their length, and they follow.
pub fn sockopt_bytes_message(sock: u64, level: u32, opt: u32, bytes: &[u8]) -> Vec<u8> {
    let mut m = header(OP_SOCKOPT, sock, 12 + bytes.len());
    m.extend_from_slice(&level.to_le_bytes());
    m.extend_from_slice(&opt.to_le_bytes());
    m.extend_from_slice(&(bytes.len() as i32).to_le_bytes());
    m.extend_from_slice(bytes);
    m
}

/// `SOCKOPT` of the stack's own, at `SOL_TCP`: the bytes written so far
/// end a record (`MSG_EOR`), which no later write joins in a segment.
pub const SOCKOPT_EOR: u32 = 0x7e01;
/// `SOCKOPT` of the stack's own, at `SOL_TCP`: `MSG_MORE` of the sends
/// that follow, until one says otherwise.
pub const SOCKOPT_MORE: u32 = 0x7e02;
/// `SOCKOPT` of the stack's own, at `SOL_TCP`: the bytes written so far
/// end the `MSG_ZEROCOPY` send whose number is the value, which the stack
/// says (`EV_ZEROCOPY`) once the peer has them all.
pub const SOCKOPT_ZEROCOPY: u32 = 0x7e03;
/// `SOL_TCP`.
pub const SOL_TCP_LEVEL: u32 = 6;

/// `SOCKOPT`: socket `sock` was told `level`, `opt`, `value`.
pub fn sockopt_message(sock: u64, level: u32, opt: u32, value: i32) -> Vec<u8> {
    let mut m = header(OP_SOCKOPT, sock, 12);
    m.extend_from_slice(&level.to_le_bytes());
    m.extend_from_slice(&opt.to_le_bytes());
    m.extend_from_slice(&value.to_le_bytes());
    m
}

/// The socket of a `DATA` record that is an IPv4 packet of ICMP, or of a
/// `DATA6` record that is an IPv6 packet of ICMPv6, for whichever sockets
/// hear: no socket has the number.
pub const HEARD: u64 = 0;

/// What a record of an `EVENTS` says.
pub const EV_CONNECTED: u16 = 1;
pub const EV_FAILED: u16 = 2;
pub const EV_ACCEPTED: u16 = 3;
pub const EV_BYTES: u16 = 4;
pub const EV_EOF: u16 = 5;
pub const EV_CREDIT: u16 = 6;
pub const EV_UNDELIVERED: u16 = 7;
pub const EV_ACCEPTED6: u16 = 8;
pub const EV_UNDELIVERED6: u16 = 9;
pub const EV_INFO: u16 = 10;
/// What the SYN-ACK of a Fast Open said, before the `CONNECTED`:
/// `number` the MSS, `0 u8 bit 0 the old option, bit 1 the SYN with data
/// was lost  1 u8 try_exp`, then the cookie.
pub const EV_FASTOPEN: u16 = 11;
/// The peer has every byte of the `MSG_ZEROCOPY` send `number`.
pub const EV_ZEROCOPY: u16 = 12;

/// Why a connection `FAILED`.
pub const WHY_REFUSED: u32 = 1;
pub const WHY_TIMED_OUT: u32 = 2;
pub const WHY_RESET: u32 = 3;
pub const WHY_UNREACHABLE: u32 = 4;
pub const WHY_NO_ROOM: u32 = 5;
pub const WHY_UNREACHABLE6: u32 = 6;

/// Set in the number of a socket the stack numbered: a connection that
/// arrived on a listener.
pub const ACCEPTED_BIT: u64 = 1 << 63;
/// The bytes of an `ACCEPTED` record.
pub const ACCEPTED_LEN: usize = 16;
/// The bytes of an `ACCEPTED6` record.
pub const ACCEPTED6_LEN: usize = 44;
/// The bytes of a stream the kernel holds unread: what `CONNECT` and
/// `LISTEN` say as their window.
pub const STREAM_WINDOW: usize = 256 * 1024;
/// The most bytes of one `WRITE`: what fits a channel message.
pub const WRITE_MAX: usize = 65536 - HEADER_LEN;
/// The connections a listener asks the stack to have ready to take when
/// `listen(2)` did not say ([`Socket::listen`](crate::net::Socket::listen)
/// without [`listen_backlog`](crate::net::Socket::listen_backlog)). The
/// stack holds it to a most of its own.
pub const LISTEN_BACKLOG: u16 = 8;

/// What every message starts with.
pub const HEADER_LEN: usize = 16;
/// Where the datagram starts in `SEND`.
pub const DATAGRAM_AT: usize = 24;
/// What each record of a `DATA` starts with.
pub const RECORD_LEN: usize = 16;
/// The numbers of a `COUNTS`.
pub const COUNTS: usize = 8;
/// The bytes of an `UNDELIVERED` record.
pub const UNDELIVERED_LEN: usize = 8;
/// The bytes of an `UNDELIVERED6` record.
pub const UNDELIVERED6_LEN: usize = 20;
/// The longest datagram UDP carries over IPv4.
pub const MAX_DATAGRAM: usize = 65507;
// A datagram and its header fit one channel message (65536 bytes).
const _: () = assert!(DATAGRAM_AT + MAX_DATAGRAM <= 65536);

/// The bytes of datagrams a socket holds unread; one more is dropped.
pub const RX_QUEUE_BYTES: usize = 256 * 1024;
/// The messages the stack may have unread before a `send` is refused
/// (`ENOBUFS`): a program that sends faster than the stack reads would
/// otherwise grow the channel without end.
pub const SEND_BACKLOG: usize = 1024;
/// The messages the stack may have unread before what would have it keep
/// something for a socket -- a port (`BIND`), a listener, a connection, an
/// ear for ICMP (`HEAR`), a group -- is refused (`ENOBUFS`). Those go past
/// [`SEND_BACKLOG`], as what lets go of something does, but a program that
/// made and closed sockets as fast as it could grew the channel without
/// end with them; what lets go is never refused.
pub const ADMIT_BACKLOG: usize = 4 * SEND_BACKLOG;
/// The stack's messages the link reads at once, with interrupts off: a
/// burst of them is read in turns, each short.
pub const PUMP_BATCH: usize = 64;

/// Where ephemeral ports come from (the IANA dynamic range).
const EPHEMERAL: core::ops::RangeInclusive<u16> = 49152..=65535;

fn header(op: u32, sock: u64, room: usize) -> Vec<u8> {
    let mut m = Vec::with_capacity(HEADER_LEN + room);
    m.extend_from_slice(&0u32.to_le_bytes());
    m.extend_from_slice(&op.to_le_bytes());
    m.extend_from_slice(&sock.to_le_bytes());
    m
}

/// `BIND`: socket `sock` has port `port`, for what arrives as `takes`.
/// When it was bound to the address `at` of a card's, sixteen bytes more
/// say it, and the byte before them its version (4 or 6): the socket
/// sends from that address and hears what arrives at it.
pub fn bind_message(sock: u64, port: u16, takes: Takes, at: Option<IpAddress>) -> Vec<u8> {
    let mut m = header(OP_BIND, sock, 20);
    m.extend_from_slice(&port.to_le_bytes());
    match at {
        Some(IpAddress::Ipv4(at)) => {
            m.extend_from_slice(&[takes.byte(), 4]);
            m.extend_from_slice(&at.0);
            m.extend_from_slice(&[0; 12]);
        }
        Some(IpAddress::Ipv6(at)) => {
            m.extend_from_slice(&[takes.byte(), 6]);
            m.extend_from_slice(&at.0);
        }
        _ => m.extend_from_slice(&[takes.byte(), 0]),
    }
    m
}

/// `SEND`: `data` from socket `sock` for `addr:port`, to travel
/// `hop_limit` hops at most (0: as many as the stack gives a datagram by
/// itself, which is what a stack from before this byte had a meaning
/// reads there).
pub fn send_message(sock: u64, addr: [u8; 4], port: u16, hop_limit: u8, data: &[u8]) -> Vec<u8> {
    let mut m = header(OP_SEND, sock, 8 + data.len());
    m.extend_from_slice(&addr);
    m.extend_from_slice(&port.to_le_bytes());
    m.extend_from_slice(&[hop_limit, 0]);
    m.extend_from_slice(data);
    m
}

/// `SEND6`: `data` from socket `sock` to `addr:port` as IPv6, to travel
/// `hop_limit` hops at most (0: as many as the stack gives one).
pub fn send6_message(sock: u64, addr: [u8; 16], port: u16, hop_limit: u8, data: &[u8]) -> Vec<u8> {
    let mut m = header(OP_SEND6, sock, 20 + data.len());
    m.extend_from_slice(&addr);
    m.extend_from_slice(&port.to_le_bytes());
    m.extend_from_slice(&[hop_limit, 0]);
    m.extend_from_slice(data);
    m
}

/// `HEAR`: socket `sock` hears ICMP from now on.
pub fn hear_message(sock: u64) -> Vec<u8> {
    header(OP_HEAR, sock, 0)
}

/// `ICMP`: `message` from socket `sock` to `addr`, to travel `hop_limit`
/// hops at most, which is not 0.
pub fn icmp_message(sock: u64, addr: [u8; 4], hop_limit: u8, message: &[u8]) -> Vec<u8> {
    let mut m = header(OP_ICMP, sock, 8 + message.len());
    m.extend_from_slice(&addr);
    m.extend_from_slice(&[hop_limit, 0, 0, 0]);
    m.extend_from_slice(message);
    m
}

/// `RAW`: socket `sock` speaks `protocol` of IPv4 from now on, whole
/// packets: a raw socket that is not one of ICMP.
pub fn raw_message(sock: u64, protocol: u8) -> Vec<u8> {
    let mut m = header(OP_RAW, sock, 4);
    m.extend_from_slice(&[protocol, 0, 0, 0]);
    m
}

/// `PACKET`: the IPv4 packet `packet`, header and all, from socket
/// `sock`.
pub fn packet_message(sock: u64, packet: &[u8]) -> Vec<u8> {
    let mut m = header(OP_PACKET, sock, packet.len());
    m.extend_from_slice(packet);
    m
}

/// `HEAR6`: socket `sock` hears ICMPv6 from now on.
pub fn hear6_message(sock: u64) -> Vec<u8> {
    header(OP_HEAR6, sock, 0)
}

/// `ICMP6`: `message` from socket `sock` to `addr`, to travel `hop_limit`
/// hops at most, which is not 0. Its sum is the stack's to write.
pub fn icmp6_message(sock: u64, addr: [u8; 16], hop_limit: u8, message: &[u8]) -> Vec<u8> {
    let mut m = header(OP_ICMP6, sock, 20 + message.len());
    m.extend_from_slice(&addr);
    m.extend_from_slice(&[hop_limit, 0, 0, 0]);
    m.extend_from_slice(message);
    m
}

/// `CLOSE`: socket `sock` is gone.
pub fn close_message(sock: u64) -> Vec<u8> {
    header(OP_CLOSE, sock, 0)
}

/// `COUNTS`: what the card has carried since the stack started, in the
/// order the message has them.
pub fn counts_message(counts: &[u64; COUNTS]) -> Vec<u8> {
    let mut m = header(OP_COUNTS, 0, COUNTS * 8);
    for count in counts {
        m.extend_from_slice(&count.to_le_bytes());
    }
    m
}

/// The numbers of a `COUNTS`, past its header: `None` when they are not
/// all there. What a later stack adds after them is not read.
pub fn parse_counts(numbers: &[u8]) -> Option<[u64; COUNTS]> {
    let mut counts = [0u64; COUNTS];
    for (i, count) in counts.iter_mut().enumerate() {
        *count = u64::from_le_bytes(numbers.get(i * 8..i * 8 + 8)?.try_into().ok()?);
    }
    Some(counts)
}

/// What each address of a `SIX` takes, and the most of them that are
/// taken: more than a card has.
const SIX_ADDRESS_LEN: usize = 24;
const SIX_ADDRESSES_MAX: usize = 16;

/// `SIX`: the card has `addresses`, and `router` is its link's.
pub fn six_message(router: Option<Ipv6Address>, addresses: &[Ipv6Cidr]) -> Vec<u8> {
    let mut m = header(OP_SIX, 0, 16 + addresses.len() * SIX_ADDRESS_LEN);
    m.extend_from_slice(&router.unwrap_or(Ipv6Address::UNSPECIFIED).0);
    for address in addresses {
        m.extend_from_slice(&address.address().0);
        m.extend_from_slice(&[address.prefix_len(), 0, 0, 0, 0, 0, 0, 0]);
    }
    m
}

/// What a `SIX` says, past its header: `None` when it is not whole, or
/// names what no card has -- an address that is a group's or none, a
/// prefix of more bits than an address.
pub fn parse_six(said: &[u8]) -> Option<(Option<Ipv6Address>, Vec<Ipv6Cidr>)> {
    let router = Ipv6Address::from_bytes(said.get(..16)?);
    let (records, rest) = said[16..].as_chunks::<SIX_ADDRESS_LEN>();
    if !rest.is_empty() || records.len() > SIX_ADDRESSES_MAX {
        return None;
    }
    let mut addresses = Vec::new();
    for record in records {
        let address = Ipv6Address::from_bytes(&record[..16]);
        let prefix = record[16];
        if !address.is_unicast() || prefix > 128 {
            return None;
        }
        addresses.push(Ipv6Cidr::new(address, prefix));
    }
    let router = (!router.is_unspecified()).then_some(router);
    if router.is_some_and(|router| !router.is_unicast()) {
        return None;
    }
    Some((router, addresses))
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

/// The address, port and datagram of a `SEND` message.
pub fn parse_send(m: &[u8]) -> Option<([u8; 4], u16, &[u8])> {
    if m.len() < DATAGRAM_AT || m.len() - DATAGRAM_AT > MAX_DATAGRAM {
        return None;
    }
    let addr: [u8; 4] = m[16..20].try_into().ok()?;
    let port = u16::from_le_bytes(m[20..22].try_into().ok()?);
    Some((addr, port, &m[DATAGRAM_AT..]))
}

/// What each record of a `FRAMES` starts with: the length of the frame.
pub const FRAME_RECORD_LEN: usize = 4;

/// The longest frame that travels either way, which is a jumbo one and
/// then some: a card's MTU is the stack's business, and this is only so
/// that nothing without end is copied.
pub const MAX_FRAME: usize = 16 * 1024;

/// `TAP`: from now on the stack says the frames its card receives (`on`),
/// or says them no more.
pub fn tap_message(on: bool) -> Vec<u8> {
    let mut m = header(OP_TAP, 0, 4);
    m.extend_from_slice(&[u8::from(on), 0, 0, 0]);
    m
}

/// Whether a `TAP` asks for the frames. `None` when it is no `TAP`.
pub fn parse_tap(m: &[u8]) -> Option<bool> {
    Some(m.get(HEADER_LEN)? != &0)
}

/// `FRAME`: this whole Ethernet frame on the wire of the stack's card
/// `card` ([`cards`]), as it is.
pub fn frame_message(card: u64, frame: &[u8]) -> Vec<u8> {
    let mut m = header(OP_FRAME, card, frame.len());
    m.extend_from_slice(frame);
    m
}

/// A `FRAMES` with no frames yet.
pub fn frames_message() -> Vec<u8> {
    header(OP_FRAMES, 0, 0)
}

/// Add `frame` to the `FRAMES` message `m`.
pub fn push_frame(m: &mut Vec<u8>, frame: &[u8]) {
    debug_assert!(frame.len() <= MAX_FRAME);
    m.extend_from_slice(&(frame.len() as u16).to_le_bytes());
    m.extend_from_slice(&[0, 0]);
    m.extend_from_slice(frame);
}

/// The first frame of `frames`, the rest of a `FRAMES` message, and what
/// follows it. `None` when what is there is not a whole frame.
pub fn parse_frame(frames: &[u8]) -> Option<(&[u8], &[u8])> {
    if frames.len() < FRAME_RECORD_LEN {
        return None;
    }
    let len = u16::from_le_bytes(frames[..2].try_into().ok()?) as usize;
    let end = FRAME_RECORD_LEN.checked_add(len)?;
    if len == 0 || end > frames.len() {
        return None;
    }
    Some((&frames[FRAME_RECORD_LEN..end], &frames[end..]))
}

/// A `DATA` with no records yet.
pub fn data_message() -> Vec<u8> {
    header(OP_DATA, 0, 0)
}

/// Add a record to the `DATA` message `m`: `data`, from `addr:port`, for
/// socket `sock`.
pub fn push_record(m: &mut Vec<u8>, sock: u64, addr: [u8; 4], port: u16, data: &[u8]) {
    debug_assert!(data.len() <= MAX_DATAGRAM);
    m.extend_from_slice(&sock.to_le_bytes());
    m.extend_from_slice(&addr);
    m.extend_from_slice(&port.to_le_bytes());
    m.extend_from_slice(&(data.len() as u16).to_le_bytes());
    m.extend_from_slice(data);
}

/// One record of a `DATA`: its socket, who sent the datagram, and it.
pub type Record<'a> = (u64, [u8; 4], u16, &'a [u8]);

/// The first record of `records`, the rest of a `DATA` message, and what
/// follows it. `None` when what is there is not a whole record.
pub fn parse_record(records: &[u8]) -> Option<(Record<'_>, &[u8])> {
    if records.len() < RECORD_LEN {
        return None;
    }
    let sock = u64::from_le_bytes(records[..8].try_into().ok()?);
    let addr: [u8; 4] = records[8..12].try_into().ok()?;
    let port = u16::from_le_bytes(records[12..14].try_into().ok()?);
    let len = u16::from_le_bytes(records[14..16].try_into().ok()?) as usize;
    let rest = &records[RECORD_LEN..];
    if len > rest.len() {
        return None;
    }
    Some(((sock, addr, port, &rest[..len]), &rest[len..]))
}

/// What each record of a `DATA6` starts with.
pub const RECORD6_LEN: usize = 28;

/// One record of a `DATA6`: the socket, who sent the datagram, and it.
pub type Record6<'a> = (u64, [u8; 16], u16, &'a [u8]);

/// The first record of `records`, the rest of a `DATA6` message, and
/// what follows it. `None` when what is there is not a whole record.
pub fn parse_record6(records: &[u8]) -> Option<(Record6<'_>, &[u8])> {
    if records.len() < RECORD6_LEN {
        return None;
    }
    let sock = u64::from_le_bytes(records[..8].try_into().ok()?);
    let addr: [u8; 16] = records[8..24].try_into().ok()?;
    let port = u16::from_le_bytes(records[24..26].try_into().ok()?);
    let len = u16::from_le_bytes(records[26..28].try_into().ok()?) as usize;
    let rest = &records[RECORD6_LEN..];
    if len > rest.len() {
        return None;
    }
    Some(((sock, addr, port, &rest[..len]), &rest[len..]))
}

/// `CONNECT`: socket `sock`, from port `local`, to `addr:port`; the kernel
/// takes `window` bytes of what arrives.
pub fn connect_message(sock: u64, addr: [u8; 4], port: u16, local: u16, window: u32) -> Vec<u8> {
    let mut m = header(OP_CONNECT, sock, 12);
    m.extend_from_slice(&addr);
    m.extend_from_slice(&port.to_le_bytes());
    m.extend_from_slice(&local.to_le_bytes());
    m.extend_from_slice(&window.to_le_bytes());
    m
}

/// `CONNECT6`: as [`connect_message`], to an IPv6 address.
pub fn connect6_message(sock: u64, addr: [u8; 16], port: u16, local: u16, window: u32) -> Vec<u8> {
    let mut m = header(OP_CONNECT6, sock, 24);
    m.extend_from_slice(&addr);
    m.extend_from_slice(&port.to_le_bytes());
    m.extend_from_slice(&local.to_le_bytes());
    m.extend_from_slice(&window.to_le_bytes());
    m
}

/// `LISTEN`: socket `sock` takes connections to `port`, `backlog` of them
/// ready at a time, and `window` bytes of what arrives on each.
pub fn listen_message(sock: u64, port: u16, backlog: u16, window: u32) -> Vec<u8> {
    listen_of(OP_LISTEN, sock, port, backlog, window)
}

/// `LISTEN6`: as [`listen_message`], for the connections that arrive as
/// IPv6 as well.
pub fn listen6_message(sock: u64, port: u16, backlog: u16, window: u32) -> Vec<u8> {
    listen_of(OP_LISTEN6, sock, port, backlog, window)
}

/// `LISTEN6ONLY`: as [`listen_message`], for the connections that arrive
/// as IPv6 and no others.
pub fn listen6only_message(sock: u64, port: u16, backlog: u16, window: u32) -> Vec<u8> {
    listen_of(OP_LISTEN6ONLY, sock, port, backlog, window)
}

fn listen_of(op: u32, sock: u64, port: u16, backlog: u16, window: u32) -> Vec<u8> {
    let mut m = header(op, sock, 8);
    m.extend_from_slice(&port.to_le_bytes());
    m.extend_from_slice(&backlog.to_le_bytes());
    m.extend_from_slice(&window.to_le_bytes());
    m
}

/// `WRITE`: `data` for the peer of socket `sock`.
pub fn write_message(sock: u64, data: &[u8]) -> Vec<u8> {
    debug_assert!(data.len() <= WRITE_MAX);
    let mut m = header(OP_WRITE, sock, data.len());
    m.extend_from_slice(data);
    m
}

/// `SHUTDOWN`: socket `sock` will write no more.
pub fn shutdown_message(sock: u64) -> Vec<u8> {
    header(OP_SHUTDOWN, sock, 0)
}

/// `WINDOW`: the kernel takes `bytes` more for socket `sock`.
pub fn window_message(sock: u64, bytes: u32) -> Vec<u8> {
    let mut m = header(OP_WINDOW, sock, 4);
    m.extend_from_slice(&bytes.to_le_bytes());
    m
}

/// An `EVENTS` with no records yet.
pub fn events_message() -> Vec<u8> {
    header(OP_EVENTS, 0, 0)
}

/// Add a record to the `EVENTS` message `m`.
pub fn push_event(m: &mut Vec<u8>, sock: u64, what: u16, number: u32, bytes: &[u8]) {
    debug_assert!(bytes.len() <= u16::MAX as usize);
    m.extend_from_slice(&sock.to_le_bytes());
    m.extend_from_slice(&what.to_le_bytes());
    m.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
    m.extend_from_slice(&number.to_le_bytes());
    m.extend_from_slice(bytes);
}

/// The bytes of an `ACCEPTED`: the new socket `sock`, connected from
/// `addr:port`.
pub fn accepted_bytes(sock: u64, addr: [u8; 4], port: u16) -> [u8; ACCEPTED_LEN] {
    let mut b = [0u8; ACCEPTED_LEN];
    b[..8].copy_from_slice(&sock.to_le_bytes());
    b[8..12].copy_from_slice(&addr);
    b[12..14].copy_from_slice(&port.to_le_bytes());
    b
}

/// The bytes of an `ACCEPTED6`: the new socket `sock`, connected from
/// `addr:port` to the card's address `at`.
pub fn accepted6_bytes(sock: u64, addr: [u8; 16], port: u16, at: [u8; 16]) -> [u8; ACCEPTED6_LEN] {
    let mut b = [0u8; ACCEPTED6_LEN];
    b[..8].copy_from_slice(&sock.to_le_bytes());
    b[8..24].copy_from_slice(&addr);
    b[24..26].copy_from_slice(&port.to_le_bytes());
    b[28..44].copy_from_slice(&at);
    b
}

/// One record of an `EVENTS`: its socket, what it says, its number and
/// its bytes.
pub type EventRecord<'a> = (u64, u16, u32, &'a [u8]);

/// The first record of `records`, the rest of an `EVENTS` message, and
/// what follows it. `None` when what is there is not a whole record.
pub fn parse_event(records: &[u8]) -> Option<(EventRecord<'_>, &[u8])> {
    if records.len() < RECORD_LEN {
        return None;
    }
    let sock = u64::from_le_bytes(records[..8].try_into().ok()?);
    let what = u16::from_le_bytes(records[8..10].try_into().ok()?);
    let len = u16::from_le_bytes(records[10..12].try_into().ok()?) as usize;
    let number = u32::from_le_bytes(records[12..16].try_into().ok()?);
    let rest = &records[RECORD_LEN..];
    if len > rest.len() {
        return None;
    }
    Some(((sock, what, number, &rest[..len]), &rest[len..]))
}

/// The bytes of an `UNDELIVERED`: the datagram that went to `addr:port`
/// was the subject of an ICMP message of this type and code.
pub fn undelivered_bytes(addr: [u8; 4], port: u16, kind: u8, code: u8) -> [u8; UNDELIVERED_LEN] {
    let mut bytes = [0u8; UNDELIVERED_LEN];
    bytes[..4].copy_from_slice(&addr);
    bytes[4..6].copy_from_slice(&port.to_le_bytes());
    bytes[6] = kind;
    bytes[7] = code;
    bytes
}

/// Where the datagram of an `UNDELIVERED` went, and the type and code of
/// the message about it.
pub fn parse_undelivered(bytes: &[u8]) -> Option<(IpEndpoint, u8, u8)> {
    let bytes: &[u8; UNDELIVERED_LEN] = bytes.try_into().ok()?;
    let addr = Ipv4Address([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let port = u16::from_le_bytes([bytes[4], bytes[5]]);
    Some((
        IpEndpoint::new(IpAddress::Ipv4(addr), port),
        bytes[6],
        bytes[7],
    ))
}

/// The bytes of an `UNDELIVERED6`: the datagram that went to `addr:port`
/// as IPv6 was the subject of an ICMPv6 message of this type and code.
pub fn undelivered6_bytes(addr: [u8; 16], port: u16, kind: u8, code: u8) -> [u8; UNDELIVERED6_LEN] {
    let mut bytes = [0u8; UNDELIVERED6_LEN];
    bytes[..16].copy_from_slice(&addr);
    bytes[16..18].copy_from_slice(&port.to_le_bytes());
    bytes[18] = kind;
    bytes[19] = code;
    bytes
}

/// Where the datagram of an `UNDELIVERED6` went, and the type and code
/// of the message about it.
pub fn parse_undelivered6(bytes: &[u8]) -> Option<(IpEndpoint, u8, u8)> {
    let bytes: &[u8; UNDELIVERED6_LEN] = bytes.try_into().ok()?;
    let mut addr = [0u8; 16];
    addr.copy_from_slice(&bytes[..16]);
    let port = u16::from_le_bytes([bytes[16], bytes[17]]);
    Some((
        IpEndpoint::new(IpAddress::Ipv6(Ipv6Address(addr)), port),
        bytes[18],
        bytes[19],
    ))
}

/// What a socket shares with the stack's link: where datagrams are queued
/// and what says so.
/// `SO_RCVTIMEO` and `SO_SNDTIMEO` as they were set: how long a socket that
/// blocks waits in a read or an accept (the first), in a write or a connect
/// (the second), before the call gives up. All zero waits without limit.
#[derive(Clone, Copy, Default, Debug)]
pub(super) struct Patience {
    pub(super) receive: [u8; 16],
    pub(super) send: [u8; 16],
}

impl Patience {
    /// `setsockopt`, when the option is one of the two.
    pub(super) fn set(&mut self, level: usize, opt: usize, data: &[u8]) -> Option<SysResult> {
        const SOL_SOCKET: usize = 1;
        const SO_RCVTIMEO: usize = 20;
        const SO_SNDTIMEO: usize = 21;
        if level != SOL_SOCKET || !matches!(opt, SO_RCVTIMEO | SO_SNDTIMEO) {
            return None;
        }
        Some(sockopt_timeval(data).map(|tv| {
            if opt == SO_RCVTIMEO {
                self.receive = tv;
            } else {
                self.send = tv;
            }
            0
        }))
    }
}

/// Where the waits of one call end. Reckoned at the first of them, so a
/// call that finds what it came for never reads the clock, and kept for
/// the rest: the time is the call's, not each wait's.
#[derive(Default)]
pub(super) struct Until(Option<Option<core::time::Duration>>);

impl Until {
    /// The end for a call that waits `tv` (a `struct timeval`).
    pub(super) fn of(&mut self, tv: &[u8; 16]) -> Option<core::time::Duration> {
        *self.0.get_or_insert_with(|| sockopt_deadline(tv))
    }
}

struct Shared {
    /// `READABLE` while the queue holds a datagram (or reading is over),
    /// `WRITABLE` always, `ERROR` while an error waits to be told.
    /// Changed under `inner`.
    bus: Arc<Mutex<EventBus>>,
    inner: Mutex<Inner>,
    hears: Hears,
    /// An `AF_INET6` socket's: which table lists it.
    v6: bool,
    /// One that was told to carry IPv6 alone (`IPV6_V6ONLY`), which it
    /// can be told until it has a port.
    only6: AtomicBool,
    /// Held while the socket takes its port (its identifier, for one
    /// that pings), from the look at whether it has one to the keeping
    /// of the one it took: two that take one at once, a send and a
    /// connect, give it one, and the second finds it. Each took its own,
    /// and the one that was not kept was nobody's for ever. Taken before
    /// the link's locks.
    binding: Mutex<()>,
}

/// What is queued on a socket.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hears {
    /// The datagrams for its port.
    Datagrams,
    /// Every IPv4 packet of ICMP, whole: a raw socket. One of
    /// `AF_INET6` (`v6`): every ICMPv6 message its filter lets by,
    /// without the IPv6 header.
    Icmp,
    /// The answers to the echoes it sent, which carry its `port` as
    /// their identifier, without the IP header: a socket that pings.
    Echoes,
    /// Every IPv4 packet of this protocol, which is not ICMP, whole: a
    /// raw socket of it ([`raw`]). One of `AF_INET6` (`v6`): what every
    /// IPv6 packet of this protocol, which is not ICMPv6, carries
    /// ([`raw6`]).
    Packets(u8),
}

impl Hears {
    /// What tells the stack that socket `sock`, of IPv6 when `six`,
    /// hears this. A socket of datagrams is told of by its port.
    fn said(self, sock: u64, six: bool) -> Vec<u8> {
        match self {
            Hears::Packets(protocol) if six => raw6_message(sock, protocol),
            Hears::Packets(protocol) => raw_message(sock, protocol),
            _ if six => hear6_message(sock),
            _ => hear_message(sock),
        }
    }
}

/// What a queued datagram costs besides its bytes, counted against
/// [`RX_QUEUE_BYTES`] with them, as Linux counts an skb's `truesize` and not
/// its length: a loop of empty datagrams added nothing to `queued_bytes`, so
/// a socket nobody read queued them without end, a heap entry each.
/// `queued_bytes` stays the payload, which is what `/proc/net/udp` shows.
const DATAGRAM_COST: usize = core::mem::size_of::<(IpEndpoint, Vec<u8>, u8, Ipv4Address)>();

struct Inner {
    /// What arrived: who sent it, the bytes, the hops it had left when
    /// that is known (ICMPv6), else 0, and the address of IPv4 it was
    /// sent to when that is known, else 0.0.0.0.
    queue: VecDeque<(IpEndpoint, Vec<u8>, u8, Ipv4Address)>,
    queued_bytes: usize,
    /// The port, once bound.
    port: Option<u16>,
    /// The address of 127.0.0.0/8 it was bound to, when it was: a socket
    /// of this machine alone, which the stack is not told of.
    here: Option<Ipv4Address>,
    /// The address of a card's it was bound to, when it was: what it
    /// sends leaves from it, and the stack is told so.
    bound: Option<IpAddress>,
    /// The peer of a connected socket.
    remote: Option<IpEndpoint>,
    /// Whether the peer was said as an address of IPv6: `::1`, which is
    /// kept as 127.0.0.1.
    remote_six: bool,
    flags: OpenFlags,
    /// `MSG_TRUNC` of the last read, for `recvmsg`.
    last_msg_flags: i32,
    /// The hops of the last read, for `recvmsg`.
    last_hops: u8,
    /// Where the last read was sent to, for `recvmsg` (`IP_PKTINFO`):
    /// 0.0.0.0 when not known.
    last_to: Ipv4Address,
    /// The types of ICMPv6 a raw socket does not want (`ICMP6_FILTER`):
    /// a bit each, set for one that is not, as the program wrote them
    /// (words of 32 bits, the lowest byte first on every machine this
    /// kernel runs on).
    blocked: [u8; 32],
    /// `shutdown(SHUT_RD)`: an empty queue is the end (and only that: what
    /// arrives after it is still queued, as on Linux).
    read_closed: bool,
    /// `shutdown(SHUT_WR)`: what is sent is `EPIPE`, connected or not
    /// (`sock_alloc_send_pskb`), and until the socket is gone.
    write_closed: bool,
    /// The port was asked for by number (`SOCK_BINDPORT_LOCK`): a
    /// disconnect keeps it. One the socket was given goes with it.
    port_asked: bool,
    /// The address was asked for (`SOCK_BINDADDR_LOCK`): a disconnect
    /// keeps the one a connect picked as well.
    addr_asked: bool,
    /// This machine was said to it as `::1`, bound to or connected to:
    /// shown so ([`shown_lo6`]).
    lo6: bool,
    /// The broadcast address it was bound to: it hears what is sent
    /// there, says it (`inet_rcv_saddr`) and is in the way of nobody bound
    /// to another one, while it sends as one bound to none.
    named: Option<Ipv4Address>,
    /// The address a connect picked to speak from (`inet_saddr`), until a
    /// disconnect: one of 127.0.0.0/8 reaches nothing off the machine.
    source: Option<Ipv4Address>,
    patience: Patience,
    /// What was said of a datagram this socket sent its peer and was not
    /// delivered: what the next read or write answers, once, and
    /// `SO_ERROR`.
    error: Option<LxError>,
    /// The groups it asked to be a member of (`IP_ADD_MEMBERSHIP`).
    groups: Vec<Ipv4Address>,
    /// And the ones of IPv6 (`IPV6_JOIN_GROUP`).
    groups6: Vec<Ipv6Address>,
}

impl Shared {
    /// Queue a datagram that arrived. `false` when there was no room.
    fn deliver(&self, from: IpEndpoint, data: &[u8]) -> bool {
        self.deliver_with(from, data, 0)
    }

    /// [`deliver`](Self::deliver), of what had `hops` left.
    fn deliver_with(&self, from: IpEndpoint, data: &[u8], hops: u8) -> bool {
        self.deliver_all(from, data, hops, Ipv4Address::UNSPECIFIED)
    }

    /// [`deliver`](Self::deliver), of what was sent to `to`.
    fn deliver_to(&self, from: IpEndpoint, to: Ipv4Address, data: &[u8]) -> bool {
        self.deliver_all(from, data, 0, to)
    }

    fn deliver_all(&self, from: IpEndpoint, data: &[u8], hops: u8, to: Ipv4Address) -> bool {
        let mut inner = self.inner.lock();
        if self.hears == Hears::Datagrams && !hears_from(inner.remote, from) {
            return false;
        }
        // What the queue would hold, its datagrams' entries included.
        let held = inner.queued_bytes + data.len() + (inner.queue.len() + 1) * DATAGRAM_COST;
        // Not `read_closed`: `shutdown(SHUT_RD)` does not stop a UDP socket
        // from receiving. `inet_shutdown` only sets `RCV_SHUTDOWN`, and
        // `__udp_enqueue_schedule_skb` never looks at it, so what arrives
        // later is queued and read; only an empty queue is the end.
        if held > RX_QUEUE_BYTES {
            return false;
        }
        let mut copy = Vec::new();
        if copy.try_reserve_exact(data.len()).is_err() || inner.queue.try_reserve(1).is_err() {
            return false;
        }
        copy.extend_from_slice(data);
        inner.queued_bytes += data.len();
        inner.queue.push_back((from, copy, hops, to));
        self.bus.lock().set(Event::READABLE);
        true
    }

    /// A socket with nothing queued, that can be written to: what cannot
    /// be sent is refused, not waited for.
    fn new(hears: Hears, v6: bool) -> Arc<Shared> {
        let mut bus = EventBus::default();
        bus.set(Event::WRITABLE);
        Arc::new(Shared {
            bus: Arc::new(Mutex::new(bus)),
            inner: Mutex::new(Inner {
                queue: VecDeque::new(),
                queued_bytes: 0,
                port: None,
                here: None,
                bound: None,
                remote: None,
                remote_six: false,
                flags: OpenFlags::RDWR,
                last_msg_flags: 0,
                last_hops: 0,
                last_to: Ipv4Address::UNSPECIFIED,
                blocked: [0; 32],
                read_closed: false,
                write_closed: false,
                port_asked: false,
                addr_asked: false,
                lo6: false,
                named: None,
                source: None,
                patience: Patience::default(),
                error: None,
                groups: Vec::new(),
                groups6: Vec::new(),
            }),
            hears,
            v6,
            only6: AtomicBool::new(false),
            binding: Mutex::new(()),
        })
    }

    /// Which versions of IP the socket is for.
    fn takes(&self) -> Takes {
        Takes::of(self.v6, self.only6.load(Ordering::Relaxed))
    }

    /// A datagram this socket sent to `to` was not delivered, and will
    /// not be the next time either: `error`. The program hears of it when
    /// the socket is connected to `to` (`__udp4_lib_err`: the socket is
    /// found by both ends of the datagram, and one that is not connected
    /// is told nothing without `IP_RECVERR`). Whoever waits to read is
    /// woken to be told.
    fn undelivered(&self, to: IpEndpoint, error: LxError) {
        let mut inner = self.inner.lock();
        if self.hears != Hears::Datagrams || inner.remote != Some(to) {
            return;
        }
        inner.error = Some(error);
        self.bus.lock().set(Event::ERROR);
    }

    /// The error that waits to be told, which is told once
    /// (`sock_error`).
    fn take_error(&self) -> Option<LxError> {
        Self::told(&self.bus, &mut self.inner.lock())
    }

    /// [`take_error`](Self::take_error), for who holds the socket's lock.
    fn told(bus: &Mutex<EventBus>, inner: &mut Inner) -> Option<LxError> {
        let error = inner.error.take()?;
        bus.lock().clear(Event::ERROR);
        Some(error)
    }

    /// Queue what is this socket's of an IPv4 packet of ICMP from `from`.
    fn deliver_heard(&self, from: Ipv4Address, packet: &[u8]) {
        if self.v6 {
            return;
        }
        let from = IpEndpoint::new(IpAddress::Ipv4(from), 0);
        match self.hears {
            Hears::Datagrams => {}
            // What is heard for the raw sockets of other protocols comes
            // the same way: each takes the packets of its own.
            Hears::Icmp => {
                if raw::protocol_of(packet) == Some(raw::ICMP) {
                    self.deliver(from, packet);
                }
            }
            Hears::Packets(protocol) => {
                if raw::protocol_of(packet) == Some(protocol) {
                    self.deliver(from, packet);
                }
            }
            Hears::Echoes => {
                let Some(message) = icmp::message_of(packet) else {
                    return;
                };
                let ident = self.inner.lock().port;
                if icmp::echo_reply_ident(message).is_some_and(|i| Some(i) == ident) {
                    self.deliver(from, message);
                }
            }
        }
    }

    /// Queue `message`, ICMPv6 from `from` that had `hops` left, when it
    /// is this socket's: any that a raw socket's filter lets by
    /// (`icmpv6_filter`), and for a socket that pings the answer to an
    /// echo of its own.
    fn deliver_heard6(&self, from: Ipv6Address, hops: u8, message: &[u8]) {
        let Some(&kind) = message.first() else {
            return;
        };
        if !self.v6 {
            return;
        }
        let from = IpEndpoint::new(IpAddress::Ipv6(from), 0);
        let wanted = {
            let inner = self.inner.lock();
            match self.hears {
                Hears::Datagrams | Hears::Packets(_) => false,
                Hears::Icmp => inner.blocked[usize::from(kind >> 3)] & (1 << (kind & 7)) == 0,
                Hears::Echoes => {
                    icmp6::echo_reply_ident(message).is_some_and(|i| Some(i) == inner.port)
                }
            }
        };
        if wanted {
            self.deliver_with(from, message, hops);
        }
    }

    /// The next datagram, taken off the queue or only looked at, as a
    /// socket of that family says who sent it.
    async fn receive(&self, data: &mut [u8], take: bool) -> (SysResult, Endpoint) {
        self.receive_now(data, take, false, false).await
    }

    /// [`receive`](Self::receive), not waiting when `dontwait`
    /// (`MSG_DONTWAIT`).
    async fn receive_now(
        &self,
        data: &mut [u8],
        take: bool,
        dontwait: bool,
        trunc: bool,
    ) -> (SysResult, Endpoint) {
        let nobody = || Endpoint::Ip(IpEndpoint::UNSPECIFIED);
        let mut until = Until::default();
        loop {
            let until = {
                let mut guard = self.inner.lock();
                let inner = &mut *guard;
                // Before what is queued, as Linux reads (`__skb_recv_udp`).
                if let Some(error) = Self::told(&self.bus, inner) {
                    return (Err(error), nobody());
                }
                let remote = inner.remote.filter(|_| self.hears != Hears::Datagrams);
                // A connected socket hears its peer and nobody else. One of
                // datagrams is told so as they arrive (`compute_score`),
                // and what was queued before the connect stays to be read.
                while matches!((inner.queue.front(), remote), (Some((from, ..)), Some(peer)) if *from != peer)
                {
                    if let Some((_, dropped, ..)) = inner.queue.pop_front() {
                        inner.queued_bytes -= dropped.len();
                    }
                }
                if let Some((from, datagram, hops, to)) = inner.queue.front() {
                    let (from, len, hops, to) = (*from, datagram.len(), *hops, *to);
                    let n = data.len().min(len);
                    data[..n].copy_from_slice(&datagram[..n]);
                    inner.last_hops = hops;
                    inner.last_to = to;
                    // MSG_TRUNC = 0x20: the datagram was longer than the buffer.
                    inner.last_msg_flags = if len > n { 0x20 } else { 0 };
                    if take {
                        inner.queue.pop_front();
                        inner.queued_bytes -= len;
                    }
                    if inner.queue.is_empty() && !inner.read_closed {
                        self.bus.lock().clear(Event::READABLE);
                    }
                    // `MSG_TRUNC` asked: the datagram's whole length.
                    let n = if trunc { len } else { n };
                    return (Ok(n), Endpoint::Ip(shown(self.takes(), from)));
                }
                // `__skb_recv_datagram`: one that does not wait is told to
                // try again before it is told of the end.
                if dontwait || inner.flags.contains(OpenFlags::NON_BLOCK) {
                    if !inner.read_closed {
                        self.bus.lock().clear(Event::READABLE);
                    }
                    return (Err(LxError::EAGAIN), nobody());
                }
                if inner.read_closed {
                    return (Ok(0), nobody());
                }
                self.bus.lock().clear(Event::READABLE);
                until.of(&inner.patience.receive)
            };
            // Woken by a datagram or by an error to be told, or ended by
            // a signal or by `SO_RCVTIMEO` (`EAGAIN`).
            let bus = self.bus.clone();
            let news = Event::READABLE | Event::ERROR;
            if let Err(e) = crate::sync::wait_for_event_until(bus, news, until).await {
                return (Err(e), nobody());
            }
        }
    }

    /// The wait of a read that blocks, outside `read` (a `splice` from
    /// the socket): it ends with `SO_RCVTIMEO` as the read's own does.
    async fn wait_readable(&self, until: &mut Until) -> LxResult<()> {
        let until = until.of(&self.inner.lock().patience.receive);
        let bus = self.bus.clone();
        let news = Event::READABLE | Event::ERROR;
        crate::sync::wait_for_event_until(bus, news, until).await?;
        Ok(())
    }

    /// Queue a datagram another program of this machine sent to `to`. A
    /// socket bound to one address hears what is for that address:
    /// `false` when this one is bound to another. A datagram there was no
    /// room for is lost, and was this socket's all the same.
    fn deliver_here(&self, to: Ipv4Address, from: IpEndpoint, data: &[u8]) -> bool {
        let (here, remote) = {
            let inner = self.inner.lock();
            (inner.here, inner.remote)
        };
        if !here.is_none_or(|here| here == to) || !hears_from(remote, from) {
            return false;
        }
        self.deliver_to(from, to, data);
        true
    }

    /// `shutdown(SHUT_WR)`.
    fn end_writing(&self) {
        self.inner.lock().write_closed = true;
    }

    /// `shutdown(SHUT_RD)`: whoever waits to read is told.
    fn end_reading(&self) {
        let mut inner = self.inner.lock();
        inner.read_closed = true;
        self.bus.lock().set(Event::READABLE);
    }
}

/// Whether a datagram socket connected to `remote` hears what `from`
/// sends: all, when it is not connected; else only its peer, from any
/// port when it was connected to port 0 (`compute_score`).
fn hears_from(remote: Option<IpEndpoint>, from: IpEndpoint) -> bool {
    remote.is_none_or(|peer| peer.addr == from.addr && (peer.port == 0 || peer.port == from.port))
}

/// Which versions of IP a socket is for: what arrives as each is its
/// own, and so is its port for each. A socket that is for one leaves the
/// port to another for the other, as `sshd` and others expect when they
/// listen on one socket of each family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Takes {
    /// An `AF_INET6` socket, which carries IPv4 too.
    Both,
    /// An `AF_INET` socket.
    Four,
    /// An `AF_INET6` socket that was told to carry IPv6 alone
    /// (`IPV6_V6ONLY`).
    Six,
}

impl Takes {
    /// What a socket takes that is `AF_INET6` when `v6`, and was told to
    /// carry IPv6 alone when `only6`.
    fn of(v6: bool, only6: bool) -> Takes {
        match (v6, only6) {
            (false, _) => Takes::Four,
            (true, false) => Takes::Both,
            (true, true) => Takes::Six,
        }
    }

    fn four(self) -> bool {
        self != Takes::Six
    }

    fn six(self) -> bool {
        self != Takes::Four
    }

    /// As a `BIND` says it: 0 for both, or the version.
    pub fn byte(self) -> u8 {
        match self {
            Takes::Both => 0,
            Takes::Four => 4,
            Takes::Six => 6,
        }
    }

    /// A bit for each version.
    fn bits(self) -> u8 {
        u8::from(self.four()) | u8::from(self.six()) << 1
    }
}

/// What a socket said of sharing its port before it took it:
/// `SO_REUSEADDR` and `SO_REUSEPORT`.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) struct Sharing {
    /// `SO_REUSEADDR`: another socket that said so too may have the port
    /// at the same address, unless one of the two listens.
    pub reuse: bool,
    /// `SO_REUSEPORT`, of a datagram socket: another that said so too
    /// may have the port.
    pub shares: bool,
}

/// A socket's hold on a port.
struct Hold {
    sock: u64,
    /// At which address of the machine's: none when at every one.
    at: Option<IpAddress>,
    /// For which versions of IP ([`Takes::bits`]).
    bits: u8,
    sharing: Sharing,
    /// A stream socket that listens: nobody shares a port with it.
    listening: bool,
    /// The socket asked for this port by its number: one that was given
    /// any leaves nothing behind.
    asked: bool,
    /// Its socket is gone, and what it closed keeps the port until then
    /// (`TIME_WAIT`).
    until: Option<Duration>,
}

/// For how long a connection that this machine closed first keeps its
/// port after it: Linux's `TCP_TIMEWAIT_LEN`.
pub(super) const TIME_WAIT: Duration = Duration::from_secs(60);

/// Whose a hold is when its socket is gone: no socket has this number.
const GONE: u64 = u64::MAX;

/// The ports that are taken, and the next to give to a socket that asks
/// for any.
///
/// As Linux has it (`inet_csk_bind_conflict`, `udp_lib_lport_inuse`): two
/// sockets are in each other's way on a port when they are for a same
/// version of IP at the same address, or either at every address;
/// unless both said `SO_REUSEADDR` and the one that has the port does
/// not listen, or both are datagram sockets that said `SO_REUSEPORT`. A
/// connection that arrived on a listener has the listener's port, with
/// what the listener said, for as long as it lives: a server that ends
/// and starts again while one is left takes its port back only with
/// `SO_REUSEADDR`. And so does one that closed before its peer did, for
/// [`TIME_WAIT`] after it is gone (`inet_twsk_bind_hash`), if its port
/// was asked for by number.
struct Ports {
    taken: BTreeMap<u16, Vec<Hold>>,
    next: u16,
}

impl Default for Ports {
    fn default() -> Self {
        Ports {
            taken: BTreeMap::new(),
            next: *EPHEMERAL.start(),
        }
    }
}

/// Whether a socket at `one` and a socket at `other` are in each other's
/// way on one port: at the same address, or either at every address.
fn clash(one: Option<IpAddress>, other: Option<IpAddress>) -> bool {
    one.is_none() || other.is_none() || one == other
}

impl Ports {
    /// The holds on `port` that a socket for `bits` at `at` meets.
    fn met(&self, port: u16, at: Option<IpAddress>, bits: u8) -> impl Iterator<Item = &Hold> {
        let holds = self.taken.get(&port).into_iter().flatten();
        holds.filter(move |hold| hold.bits & bits != 0 && clash(hold.at, at))
    }

    /// Whether a socket for `bits` that would be `at` that address (at
    /// every one when none) finds `port` taken, having said `sharing`.
    fn in_way(&self, port: u16, at: Option<IpAddress>, bits: u8, sharing: Sharing) -> bool {
        self.met(port, at, bits).any(|hold| {
            let reused = sharing.reuse && hold.sharing.reuse && !hold.listening;
            let shared = sharing.shares && hold.sharing.shares;
            !(reused || shared)
        })
    }

    /// Take the port `wanted`, or any when it is 0, for what the socket
    /// `sock` `takes`, `at` an address of the machine's or at every one.
    /// `EADDRINUSE` when another socket is in its way there, whatever
    /// the two said of `sharing` not helping, or none is left. A port
    /// given to one that asks for any is one nobody has there.
    fn take(
        &mut self,
        wanted: u16,
        takes: Takes,
        at: Option<IpAddress>,
        sock: u64,
        sharing: Sharing,
    ) -> LxResult<u16> {
        let bits = takes.bits();
        self.sweep(wanted, kernel_hal::timer::timer_now());
        let port = if wanted != 0 {
            if self.in_way(wanted, at, bits, sharing) {
                return Err(LxError::EADDRINUSE);
            }
            wanted
        } else {
            let span = EPHEMERAL.len() as u32;
            let first = self.next;
            let port = (0..span)
                .map(|i| {
                    let at = (first - EPHEMERAL.start()) as u32 + i;
                    EPHEMERAL.start() + (at % span) as u16
                })
                .find(|p| self.met(*p, at, bits).next().is_none())
                .ok_or(LxError::EADDRINUSE)?;
            self.next = if port == *EPHEMERAL.end() {
                *EPHEMERAL.start()
            } else {
                port + 1
            };
            port
        };
        self.taken.entry(port).or_default().push(Hold {
            sock,
            at,
            bits,
            sharing,
            listening: false,
            asked: wanted != 0,
            until: None,
        });
        Ok(port)
    }

    /// The socket `sock`, which has `port`, starts to listen.
    /// `EADDRINUSE` when another that it shares the port with listens
    /// already: `SO_REUSEADDR` lets two have a port, not two listen on
    /// it.
    fn listen(&mut self, port: u16, sock: u64) -> LxResult {
        let Some(holds) = self.taken.get_mut(&port) else {
            return Ok(());
        };
        let Some(own) = holds.iter().position(|hold| hold.sock == sock) else {
            return Ok(());
        };
        let (at, bits) = (holds[own].at, holds[own].bits);
        let taken = holds.iter().enumerate().any(|(i, hold)| {
            i != own && hold.listening && hold.bits & bits != 0 && clash(hold.at, at)
        });
        if taken {
            return Err(LxError::EADDRINUSE);
        }
        holds[own].listening = true;
        Ok(())
    }

    /// The socket `sock`, which has `port`, listens no more.
    fn quiet(&mut self, port: u16, sock: u64) {
        let holds = self.taken.get_mut(&port).into_iter().flatten();
        for hold in holds.filter(|hold| hold.sock == sock) {
            hold.listening = false;
        }
    }

    /// A connection `new` arrived on the listener `sock` of `port`: it
    /// has the port as the listener has it, and after the listener is
    /// gone.
    fn adopt(&mut self, port: u16, sock: u64, new: u64) {
        let Some(holds) = self.taken.get_mut(&port) else {
            return;
        };
        if let Some(theirs) = holds.iter().find(|hold| hold.sock == sock) {
            let hold = Hold {
                sock: new,
                at: theirs.at,
                bits: theirs.bits,
                sharing: theirs.sharing,
                listening: false,
                asked: theirs.asked,
                until: None,
            };
            holds.push(hold);
        }
    }

    /// The socket `sock` that had `port` is gone, having closed a
    /// connection before its peer did: what it had of the port stays
    /// `until` then, as it had it. One hold for all that were alike: a
    /// server's thousand connections leave one.
    fn linger(&mut self, port: u16, sock: u64, until: Duration) {
        let Some(holds) = self.taken.get_mut(&port) else {
            return;
        };
        if let Some(own) = holds.iter().position(|hold| hold.sock == sock) {
            let mut hold = holds.remove(own);
            let alike = holds.iter().position(|other| {
                other.sock == GONE
                    && (other.at, other.bits, other.sharing) == (hold.at, hold.bits, hold.sharing)
            });
            match alike {
                _ if !hold.asked => {}
                Some(other) => holds[other].until = Some(until),
                None => {
                    hold.sock = GONE;
                    hold.listening = false;
                    hold.until = Some(until);
                    holds.push(hold);
                }
            }
        }
        if holds.is_empty() {
            self.taken.remove(&port);
        }
    }

    /// Forget what was left on `port` until a time that `now` is.
    fn sweep(&mut self, port: u16, now: Duration) {
        if let Some(holds) = self.taken.get_mut(&port) {
            holds.retain(|hold| hold.until.is_none_or(|until| now < until));
            if holds.is_empty() {
                self.taken.remove(&port);
            }
        }
    }

    /// The socket `sock` that had `port` is gone.
    fn free(&mut self, port: u16, sock: u64) {
        if let Some(holds) = self.taken.get_mut(&port) {
            holds.retain(|hold| hold.sock != sock);
            if holds.is_empty() {
                self.taken.remove(&port);
            }
        }
    }
}

/// Which socket has each port, for what is IPv4 and for what is IPv6:
/// one socket for both, or one for each; and at each address of the
/// machine's a socket was bound to, one more.
#[derive(Default)]
struct Holders {
    four: BTreeMap<u16, Vec<(Option<IpAddress>, u64)>>,
    six: BTreeMap<u16, Vec<(Option<IpAddress>, u64)>>,
}

impl Holders {
    /// `sock` has `port`, for what it `takes`, `at` an address of the
    /// machine's or at every one.
    fn insert(&mut self, port: u16, sock: u64, takes: Takes, at: Option<IpAddress>) {
        if takes.four() {
            self.four.entry(port).or_default().push((at, sock));
        }
        if takes.six() {
            self.six.entry(port).or_default().push((at, sock));
        }
    }

    /// `sock` has `port` no more.
    fn remove(&mut self, port: u16, sock: u64) {
        for holders in [&mut self.four, &mut self.six] {
            if let Some(at) = holders.get_mut(&port) {
                at.retain(|(_, theirs)| *theirs != sock);
                if at.is_empty() {
                    holders.remove(&port);
                }
            }
        }
    }

    /// Who has `port` for what a program of this machine sends `to`
    /// there: the socket bound to that address, or else the one that has
    /// the port at every address. To an address of IPv6 when `six`:
    /// `::1` is this machine with no version of IP in between, so what
    /// is sent there finds a socket of `AF_INET` when no other has the
    /// port; what is sent to 127.0.0.1 never finds one that is for IPv6
    /// only.
    fn get(&self, port: u16, six: bool, to: IpAddress) -> Option<u64> {
        let pick = |holders: &BTreeMap<u16, Vec<(Option<IpAddress>, u64)>>| {
            let at = holders.get(&port)?;
            // Of two that share the port at one address, the one that
            // took it last.
            let exact = at.iter().rev().find(|(theirs, _)| *theirs == Some(to));
            let any = || at.iter().rev().find(|(theirs, _)| theirs.is_none());
            exact.or_else(any).map(|(_, sock)| *sock)
        };
        if six {
            pick(&self.six).or_else(|| pick(&self.four))
        } else {
            pick(&self.four)
        }
    }

    /// Every socket that has a port, once, and the port.
    fn each(&self) -> Vec<(u64, u16)> {
        let mut all: Vec<(u64, u16)> = Vec::new();
        for holders in [&self.four, &self.six] {
            for (port, at) in holders {
                for (_, sock) in at {
                    if !all.contains(&(*sock, *port)) {
                        all.push((*sock, *port));
                    }
                }
            }
        }
        all
    }
}

#[derive(Default)]
struct Table {
    socks: BTreeMap<u64, Weak<Shared>>,
    /// The stream sockets, the kernel's and the ones the stack numbered.
    streams: BTreeMap<u64, Weak<tcp::Stream>>,
    ports: Ports,
    /// TCP's ports, which are not UDP's.
    stream_ports: Ports,
    next_sock: u64,
    /// Which datagram socket has each port: where a datagram from another
    /// program of this machine goes.
    bound: Holders,
    /// The groups the machine is a member of, and how many sockets asked
    /// for each.
    groups: BTreeMap<Ipv4Address, usize>,
    /// The same of IPv6.
    groups6: BTreeMap<Ipv6Address, usize>,
    /// The sockets that hear ICMP.
    hearing: BTreeSet<u64>,
    /// The identifiers of the sockets that ping: their ports.
    idents: Ports,
    /// Which stream socket listens on each port: where a connection from
    /// another program of this machine goes.
    listening: Holders,
    /// The connections between two programs of this machine: each end's
    /// number to the other's, and to 0 once the other end has closed.
    joined: BTreeMap<u64, u64>,
}

/// A served socket as the machine's tables of sockets list it
/// (`/proc/net/tcp`, `/proc/net/udp`): what the kernel knows of it without
/// asking the stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Listed {
    /// Its address and port: no address when it has every one.
    pub local: IpEndpoint,
    /// Its peer, when it has one.
    pub remote: Option<IpEndpoint>,
    /// Its state, as Linux numbers them (`include/net/tcp_states.h`).
    pub state: u8,
    /// The bytes that arrived for it and no program has read.
    pub unread: usize,
    /// An `AF_INET6` socket: one of `/proc/net/tcp6` or `/proc/net/udp6`,
    /// where its addresses, which are IPv4's, are written as that family
    /// writes them (`::ffff:a.b.c.d`, and `::` for every address).
    pub v6: bool,
}

/// The states of a [`Listed`].
pub const TCP_ESTABLISHED: u8 = 1;
pub const TCP_SYN_SENT: u8 = 2;
pub const TCP_FIN_WAIT2: u8 = 5;
pub const TCP_CLOSE: u8 = 7;
pub const TCP_CLOSE_WAIT: u8 = 8;
pub const TCP_LAST_ACK: u8 = 9;
pub const TCP_LISTEN: u8 = 10;

/// The stack process that serves now.
struct Served {
    channel: Arc<Channel>,
    /// Which it is of the stacks there have been: 1 the first.
    turn: u64,
}

/// The served sockets of this machine, and the stack process that carries
/// what they say beyond it, while there is one.
///
/// The sockets are the machine's and not the process's: they are here
/// before the first stack is served, and when a stack dies they wait for
/// the next, which is told of the ones that are bound or listen. What
/// dies with a stack is what only it had: the connections it carried.
pub struct StackLink {
    served: Mutex<Option<Served>>,
    /// Whether a stack serves now: `served`, without its lock.
    up: AtomicBool,
    /// How many stacks there have been.
    turns: AtomicU64,
    /// The last fence asked for, and the last the stack answered
    /// ([`fence`](Self::fence)).
    fences: AtomicU64,
    fenced: AtomicU64,
    /// The longest datagram the stack carries: what fits one frame of its
    /// card, for a stack that does not fragment.
    max_datagram: AtomicUsize,
    /// The stack's address, which is the local address of every
    /// connection it carries, as the bytes of a big-endian number: 0
    /// while there is no stack, or it did not say.
    address: AtomicU32,
    table: Mutex<Table>,
    /// Held while a socket takes a port or starts to listen and the stack
    /// is told, and while a new stack is told of all that have: so each
    /// is told once. Taken before any other lock here.
    telling: Mutex<()>,
    /// Held while the stack's messages are read and given to their
    /// sockets ([`pump`](Self::pump)), so that two that read at once, the
    /// link's own task and a program that is about to wait, give them in
    /// the order the stack sent them.
    pumping: Mutex<()>,
    /// What the stacks' card has carried, all of them: see
    /// [`carried`](Self::carried).
    carried: Arc<Carried>,
    /// The last `COUNTS` of the stack that serves now: zero when it has
    /// said none, and for the next.
    counted: Mutex<[u64; COUNTS]>,
    /// The IPv6 addresses of the card of the stack that serves now: see
    /// [`sixes`](Self::sixes).
    sixes: Arc<Sixes>,
    /// The other addresses and the routes of that card: see
    /// [`more`](Self::more).
    more: Arc<More>,
    /// How many addresses and routes have been wished of the stack that
    /// serves now: see [`more`].
    wishes: AtomicU32,
    /// Whether no stack is expected, ever: see
    /// [`alone`](Self::alone).
    alone: AtomicBool,
    /// The cards of the stack that are not its first: see [`cards`].
    others: cards::Others,
    /// Itself, for the cards it shows, which reach their stack through it.
    me: Weak<StackLink>,
}

/// A stack process's turn at serving: what the task that reads its
/// channel holds.
pub struct Serving {
    link: Arc<StackLink>,
    channel: Arc<Channel>,
    turn: u64,
}

impl Serving {
    /// The sockets it serves.
    pub fn link(&self) -> &Arc<StackLink> {
        &self.link
    }

    /// The channel, for whoever sleeps on it until there is something to
    /// [`pump`](Self::pump).
    pub fn channel(&self) -> &Arc<Channel> {
        &self.channel
    }

    /// Its turn: what [`StackLink::give_up_redials`] is told.
    pub fn turn(&self) -> u64 {
        self.turn
    }

    /// Whether the process is gone.
    pub fn is_over(&self) -> bool {
        !self.link.serves(self.turn)
    }

    /// Read what the stack has sent: each datagram and event to its
    /// socket, [`PUMP_BATCH`] messages at most. The channel is still
    /// readable when more are left, so who waits on it is not kept
    /// waiting for them.
    pub fn pump(&self) {
        self.link.pump_on(&self.channel, self.turn);
    }

    /// Ask the stack for a `PING` back, past any backlog: what a stack that
    /// still reads its channel answers at once. Whether it was sent.
    pub fn ping(&self) -> bool {
        let msg = MessagePacket {
            data: header(OP_PING, 0, 0),
            handles: Vec::new(),
        };
        self.channel.write(msg).is_ok()
    }
}

/// The served sockets of this machine.
static MACHINE: Mutex<Option<Arc<StackLink>>> = Mutex::new(None);

/// The served sockets of this machine: where the socket of a program
/// that asked for the stack that runs as a process is made, whether one
/// runs yet or not.
pub fn machine() -> Arc<StackLink> {
    MACHINE.lock().get_or_insert_with(StackLink::new).clone()
}

/// A process serves a stack on `channel`, the kernel's end, that carries
/// datagrams of up to `max_datagram` bytes: a longer one is `EMSGSIZE` to
/// who sends it. `address` is the stack's own, which a connected socket
/// answers `getsockname` with. `ALREADY_BOUND` while another process
/// serves one.
pub fn serve(channel: Arc<Channel>, max_datagram: usize, address: [u8; 4]) -> ZxResult<Serving> {
    machine().attach(channel, max_datagram, address)
}

/// Where a frame sent on the machine's stack card goes: to the stack
/// that has the card, as a `FRAME`. This is what makes an `AF_PACKET`
/// socket work on a boot where the card is the stack's.
impl zcore_drivers::net::stack_card::Wire for StackLink {
    fn put(&self, card: u64, frame: &[u8]) -> bool {
        self.put_frame(card, frame)
    }

    fn configure(&self, card: u64, change: zcore_drivers::net::stack_card::Change) -> bool {
        StackLink::configure(self, card, change)
    }
}

/// Tell the stack that serves this machine there is a card to borrow
/// ([`OP_CARDS`]). Nothing happens where no stack runs: the card waits for
/// the next one, which borrows it at its start.
/// Whether a stack process serves now.
pub fn serves() -> bool {
    machine().current().is_some()
}

pub fn cards_arrived() {
    machine().cards_arrived();
}

/// Wait (50 ms at most) until the stack that serves this machine has done
/// every message told it before: a `PING` that carries a number comes
/// back after them.
pub async fn fence() {
    machine().fence().await
}

impl StackLink {
    async fn fence(&self) {
        if !self.up.load(Ordering::Acquire) {
            return;
        }
        let fence = self.fences.fetch_add(1, Ordering::AcqRel) + 1;
        if self.tell(header(OP_PING, fence, 0), true).is_err() {
            return;
        }
        for _ in 0..500 {
            if self.fenced.load(Ordering::Acquire) >= fence {
                return;
            }
            let at = kernel_hal::timer::timer_now() + core::time::Duration::from_micros(100);
            kernel_hal::thread::sleep_until(at).await;
        }
        warn!("user stack: fence {fence} not answered in 50 ms");
    }
}

/// Tell the stack the knobs its TCP reads ([`OP_KNOBS`]).
pub fn knobs(text: alloc::string::String) {
    let mut m = header(OP_KNOBS, 0, text.len());
    m.extend_from_slice(text.as_bytes());
    let _ = machine().tell(m, true);
}

/// Tell the stack that serves this machine whether to say the frames its
/// card receives. Nothing happens where no stack runs: the card is the
/// kernel's and its frames are already everyone's.
pub fn tap(on: bool) {
    machine().tap(on);
}

/// The IPv4 address a program names with `addr` on a socket of its
/// family: see "IPv6 sockets" above. `elsewhere` is the answer for an
/// IPv6 address that names nothing a stack without IPv6 has.
fn plain(v6: bool, addr: IpAddress, elsewhere: LxError) -> LxResult<IpAddress> {
    match (v6, addr) {
        (_, IpAddress::Unspecified) | (false, IpAddress::Ipv4(_)) => Ok(addr),
        (true, IpAddress::Ipv6(addr)) => {
            if addr.is_unspecified() {
                Ok(IpAddress::Ipv4(Ipv4Address::UNSPECIFIED))
            } else if addr.is_loopback() {
                Ok(IpAddress::v4(127, 0, 0, 1))
            } else {
                addr.as_ipv4().map(IpAddress::Ipv4).ok_or(elsewhere)
            }
        }
        _ => Err(LxError::EAFNOSUPPORT),
    }
}

/// As [`plain`], for a socket whose datagrams also travel as IPv6: an
/// IPv6 address that is none of those stays what it is.
fn either(v6: bool, addr: IpAddress, elsewhere: LxError) -> LxResult<IpAddress> {
    match addr {
        IpAddress::Ipv6(six)
            if v6 && !six.is_unspecified() && !six.is_loopback() && six.as_ipv4().is_none() =>
        {
            Ok(addr)
        }
        _ => plain(v6, addr, elsewhere),
    }
}

/// The header IPv6 has more than IPv4's: what the longest datagram of a
/// frame loses when it travels as IPv6.
const IPV6_MORE: usize = 20;

/// Whether `addr` is an IPv4 address written as one of IPv6
/// (`::ffff:a.b.c.d`): what a socket that is for IPv6 only has no way to
/// (`ENETUNREACH`) and cannot be bound to (`EINVAL`).
fn disguised(addr: IpAddress) -> bool {
    matches!(addr, IpAddress::Ipv6(addr) if addr.as_ipv4().is_some())
}

/// Whether `addr` is an address of IPv6 that is no IPv4 one in disguise:
/// `::1` among them, which [`plain`] makes 127.0.0.1.
fn said_as_six(addr: IpAddress) -> bool {
    matches!(addr, IpAddress::Ipv6(_)) && !disguised(addr)
}

/// `endpoint` as a socket that takes that says it: the other way of
/// [`plain`]. To one that is for IPv6 only this machine is `::1`, the
/// only address of IPv4 it is ever told.
fn shown(takes: Takes, endpoint: IpEndpoint) -> IpEndpoint {
    if takes == Takes::Four {
        return endpoint;
    }
    let addr = match endpoint.addr {
        IpAddress::Ipv4(addr) if takes == Takes::Six && addr.is_loopback() => Ipv6Address::LOOPBACK,
        IpAddress::Ipv4(addr) if !addr.is_unspecified() => Ipv6Address::from(addr),
        IpAddress::Ipv6(addr) => addr,
        _ => Ipv6Address::UNSPECIFIED,
    };
    IpEndpoint::new(IpAddress::Ipv6(addr), endpoint.port)
}

/// Whether `addr` is `::1`, which is 127.0.0.1 here.
fn is_lo6(addr: IpAddress) -> bool {
    matches!(addr, IpAddress::Ipv6(six) if six.is_loopback())
}

/// [`shown`], of a socket this machine was said to as `::1` when `lo6`:
/// 127.0.0.1 is `::1` to it again.
fn shown_lo6(takes: Takes, endpoint: IpEndpoint, lo6: bool) -> IpEndpoint {
    match endpoint.addr {
        IpAddress::Ipv4(addr) if lo6 && takes != Takes::Four && addr.is_loopback() => {
            IpEndpoint::new(IpAddress::Ipv6(Ipv6Address::LOOPBACK), endpoint.port)
        }
        _ => shown(takes, endpoint),
    }
}

impl StackLink {
    /// Sockets that no stack serves yet.
    pub fn new() -> Arc<StackLink> {
        Arc::new_cyclic(|me| StackLink {
            served: Mutex::new(None),
            up: AtomicBool::new(false),
            turns: AtomicU64::new(0),
            fences: AtomicU64::new(0),
            fenced: AtomicU64::new(0),
            max_datagram: AtomicUsize::new(0),
            address: AtomicU32::new(0),
            table: Mutex::new(Table::default()),
            telling: Mutex::new(()),
            pumping: Mutex::new(()),
            carried: Arc::new(Carried::default()),
            counted: Mutex::new([0; COUNTS]),
            sixes: Arc::new(Sixes::default()),
            more: Arc::new(More::default()),
            wishes: AtomicU32::new(0),
            alone: AtomicBool::new(false),
            others: cards::Others::default(),
            me: me.clone(),
        })
    }

    /// Itself, as the way to its stack of a card it shows.
    pub fn wire(&self) -> Arc<dyn zcore_drivers::net::stack_card::Wire> {
        let me: Arc<StackLink> = self.me.upgrade().expect("a link is used while it lives");
        me
    }

    /// Whether a stack process serves these sockets now.
    pub fn serves_now(&self) -> bool {
        self.current().is_some()
    }

    /// Tell the stack that serves these sockets there is a card to borrow
    /// ([`OP_CARDS`]). Nothing happens where none serves: the card waits
    /// for the next one, which borrows it at its start.
    pub fn cards_arrived(&self) {
        let _ = self.tell(header(OP_CARDS, 0, 0), true);
    }

    /// The datagram sockets as `/proc/net/udp` and `/proc/net/udp6` list
    /// them between the two, in the order of their numbers: the ones that have a port, as Linux lists the
    /// ones in its tables. One with a peer is established, as there, and
    /// the others are closed, which is how a datagram socket that is
    /// open and has no peer is listed. A socket that speaks ICMP is not
    /// UDP's and is not here.
    pub fn listed_datagrams(&self) -> Vec<Listed> {
        let socks: Vec<Arc<Shared>> = {
            let table = self.table.lock();
            table.socks.values().filter_map(Weak::upgrade).collect()
        };
        socks
            .iter()
            .filter(|shared| shared.hears == Hears::Datagrams)
            .filter_map(|shared| {
                let inner = shared.inner.lock();
                // The address of IPv4 it was bound to, this machine's
                // alone or a card's.
                let addr = match (inner.here, inner.bound) {
                    (Some(here), _) => here,
                    (None, Some(IpAddress::Ipv4(bound))) => bound,
                    _ => Ipv4Address::UNSPECIFIED,
                };
                Some(Listed {
                    local: IpEndpoint::new(IpAddress::Ipv4(addr), inner.port?),
                    remote: inner.remote,
                    state: if inner.remote.is_some() {
                        TCP_ESTABLISHED
                    } else {
                        TCP_CLOSE
                    },
                    unread: inner.queued_bytes,
                    v6: shared.v6,
                })
            })
            .collect()
    }

    /// What the card of the stacks that have served these sockets has
    /// carried, as each said it (`COUNTS`): for the interface that shows
    /// that card. It is the machine's, so it goes on through a stack
    /// that dies and the one that comes after.
    pub fn carried(&self) -> Arc<Carried> {
        self.carried.clone()
    }

    /// What the card of the stack that serves now has of IPv6, as it
    /// said last (`SIX`): for the interface that shows that card.
    /// Nothing while no stack serves.
    pub fn sixes(&self) -> Arc<Sixes> {
        self.sixes.clone()
    }

    /// [`serve`], on these sockets. The stack is told of the sockets that
    /// are there already and are its business: the datagram sockets that
    /// have a port and the stream sockets that listen, less the ones
    /// that are this machine's alone, and the ones that hear ICMP. And
    /// of the groups the machine is a member of.
    pub fn attach(
        self: &Arc<Self>,
        channel: Arc<Channel>,
        max_datagram: usize,
        address: [u8; 4],
    ) -> ZxResult<Serving> {
        if !(1..=MAX_DATAGRAM).contains(&max_datagram) {
            return Err(ZxError::INVALID_ARGS);
        }
        // The one before may have died a moment ago, with nobody there
        // yet to say so: ask its channel, after all it left unread.
        while self.pump_some() {}
        let _telling = self.telling.lock();
        let turn = {
            let mut served = self.served.lock();
            if served.is_some() {
                return Err(ZxError::ALREADY_BOUND);
            }
            let turn = self.turns.fetch_add(1, Ordering::AcqRel) + 1;
            self.max_datagram.store(max_datagram, Ordering::Release);
            self.address
                .store(u32::from_be_bytes(address), Ordering::Release);
            *served = Some(Served {
                channel: channel.clone(),
                turn,
            });
            self.up.store(true, Ordering::Release);
            turn
        };
        let (bound, listening, hearing) = {
            let table = self.table.lock();
            let bound: Vec<(u64, u16, Arc<Shared>)> = table
                .bound
                .each()
                .into_iter()
                .filter_map(|(sock, port)| {
                    let shared = table.socks.get(&sock).and_then(Weak::upgrade)?;
                    Some((sock, port, shared))
                })
                .collect();
            let listening: Vec<(u64, u16, Arc<tcp::Stream>)> = table
                .listening
                .each()
                .into_iter()
                .filter_map(|(sock, port)| {
                    let stream = table.streams.get(&sock).and_then(Weak::upgrade)?;
                    Some((sock, port, stream))
                })
                .collect();
            let hearing: Vec<Vec<u8>> = table
                .hearing
                .iter()
                .filter_map(|sock| {
                    let shared = table.socks.get(sock).and_then(Weak::upgrade)?;
                    Some(shared.hears.said(*sock, shared.v6))
                })
                .collect();
            (bound, listening, hearing)
        };
        for said in hearing {
            let _ = self.tell(said, true);
        }
        for (sock, port, shared) in bound {
            let (here, at) = {
                let inner = shared.inner.lock();
                (inner.here, inner.bound)
            };
            if here.is_none() {
                let _ = self.tell(bind_message(sock, port, shared.takes(), at), true);
            }
        }
        for (sock, port, stream) in listening {
            if stream.listens_for_the_stack() {
                let _ = self.tell(stream.listen_message(sock, port), true);
            }
        }
        // The connections the last stack died while making: this one is
        // asked to make them.
        let stranded: Vec<Arc<tcp::Stream>> = {
            let table = self.table.lock();
            table.streams.values().filter_map(Weak::upgrade).collect()
        };
        for stream in stranded {
            if let Some(connect) = stream.redial_now() {
                let _ = self.tell(connect, true);
            }
        }
        for group in self.groups() {
            let _ = self.tell(join_message(group.0), true);
        }
        for group in self.groups6() {
            let _ = self.tell(join6_message(group.0), true);
        }
        // A socket that was listening for frames before this stack came
        // is listening still: the new one is told, as the bound sockets
        // and the groups are.
        if crate::net::packet::has_packet_sockets() {
            self.tap(true);
        }
        Ok(Serving {
            link: self.clone(),
            channel,
            turn,
        })
    }

    /// The stack of turn `turn` died and no other came after it: the
    /// connections it died while making fail now (`ENETDOWN`). What its
    /// task calls once the wait for the next stack is over.
    pub fn give_up_redials(&self, turn: u64) {
        if !self.is_down() || self.turns.load(Ordering::Acquire) != turn {
            return;
        }
        let streams: Vec<Arc<tcp::Stream>> = {
            let table = self.table.lock();
            table.streams.values().filter_map(Weak::upgrade).collect()
        };
        for stream in streams {
            stream.give_up_redial();
        }
    }

    /// Whether no stack serves now: what leaves the machine has nowhere
    /// to go (`ENETDOWN`). What stays in it does not notice.
    pub fn is_down(&self) -> bool {
        !self.up.load(Ordering::Acquire)
    }

    /// The machine has no network card, so no stack is expected: its
    /// sockets are these all the same, for what its programs say to each
    /// other, and what would leave it has no way out and never will
    /// (`ENETUNREACH`), which is not a network that is down for now.
    pub fn alone(&self, on: bool) {
        self.alone.store(on, Ordering::Release);
    }

    /// What a socket is told when no stack serves and it wants out of the
    /// machine: `ENETDOWN` where one is expected, `ENETUNREACH` on a
    /// machine with no card ([`alone`](Self::alone)).
    pub fn down(&self) -> LxError {
        if self.alone.load(Ordering::Acquire) {
            LxError::ENETUNREACH
        } else {
            LxError::ENETDOWN
        }
    }

    /// Whether the stack of that turn still serves.
    fn serves(&self, turn: u64) -> bool {
        !self.is_down() && self.turns.load(Ordering::Acquire) == turn
    }

    /// The stack that serves now: its channel and its turn.
    fn current(&self) -> Option<(Arc<Channel>, u64)> {
        if self.is_down() {
            return None;
        }
        let served = self.served.lock();
        served.as_ref().map(|s| (s.channel.clone(), s.turn))
    }

    /// The stack's address: unspecified while there is none, or it did
    /// not say.
    fn address(&self) -> Ipv4Address {
        Ipv4Address(self.address.load(Ordering::Acquire).to_be_bytes())
    }

    /// Read what the stack that serves now has sent.
    ///
    /// The link's task does it when the stack's channel has something, and
    /// so does a program before it sleeps for what a socket has not got:
    /// the stack may have sent it already, with the task not yet run, and
    /// then the program has it without sleeping, without that task's turn
    /// and without being woken.
    pub fn pump(&self) {
        self.pump_some();
    }

    /// [`pump`](Self::pump): whether it stopped at [`PUMP_BATCH`], with
    /// more maybe left.
    fn pump_some(&self) -> bool {
        match self.current() {
            Some((channel, turn)) => self.pump_on(&channel, turn),
            None => false,
        }
    }

    /// Read what the stack of that turn has sent: each datagram onto its
    /// socket's queue, each event to its socket. [`PUMP_BATCH`] messages
    /// at most, with `pumping` held, which keeps interrupts off: the
    /// rest is the next call's, and the link's task makes it at once,
    /// since its channel is still readable (or closed). Whether it
    /// stopped there.
    fn pump_on(&self, channel: &Arc<Channel>, turn: u64) -> bool {
        let _pumping = self.pumping.lock();
        for _ in 0..PUMP_BATCH {
            if !self.serves(turn) {
                return false;
            }
            match channel.read() {
                Ok(msg) => self.take(&msg.data),
                Err(ZxError::SHOULD_WAIT) => return false,
                Err(_) => {
                    self.gone(turn);
                    return false;
                }
            }
        }
        true
    }

    fn take(&self, m: &[u8]) {
        match parse_header(m) {
            // What the watch hears is any message: this one says no more.
            Some((OP_PING, 0)) => {}
            Some((OP_PING, fence)) => {
                self.fenced.fetch_max(fence, Ordering::AcqRel);
            }
            Some((OP_DATA, _)) => self.take_datagrams(&m[HEADER_LEN..]),
            Some((OP_DATA6, _)) => self.take_datagrams6(&m[HEADER_LEN..]),
            Some((OP_EVENTS, _)) => self.take_events(&m[HEADER_LEN..]),
            Some((OP_COUNTS, 0)) => self.take_counts(&m[HEADER_LEN..]),
            Some((OP_COUNTS, card)) => match parse_counts(&m[HEADER_LEN..]) {
                Some(counts) => self.take_counts_of(card, counts),
                None => warn!("user stack: a COUNTS that is no counts of a card"),
            },
            Some((cards::OP_CARD, card)) => match cards::parse_card(&m[HEADER_LEN..]) {
                Some(said) => self.take_card(card, said),
                None => warn!(
                    "user stack: {} bytes that are no card",
                    m.len() - HEADER_LEN
                ),
            },
            Some((OP_FRAMES, card)) => self.take_frames(card, &m[HEADER_LEN..]),
            // Said before the stack had done the last wish: what
            // answers that one follows.
            Some((OP_SIX | more::OP_MORE, _)) if self.stale(m) => {}
            Some((OP_SIX, card)) => match parse_six(&m[HEADER_LEN..]) {
                Some((router, addresses)) if card != 0 => self.take_six_of(card, router, addresses),
                Some((router, addresses)) => self.sixes.say(addresses, router),
                None => warn!(
                    "user stack: {} bytes that are no addresses of a card",
                    m.len() - HEADER_LEN
                ),
            },
            Some((more::OP_MORE, card)) => match more::parse_more(&m[HEADER_LEN..]) {
                Some(said) => self.take_more(card, said),
                None => warn!(
                    "user stack: {} bytes that are no addresses and routes of a card",
                    m.len() - HEADER_LEN
                ),
            },
            Some((neigh::OP_NEIGH, card)) => {
                let now = kernel_hal::timer::timer_now().as_millis() as u64;
                match neigh::parse_neigh(&m[HEADER_LEN..], now) {
                    Some(met) => self.more_of(card).meet(met),
                    None => warn!(
                        "user stack: {} bytes that are no neighbours of a card",
                        m.len() - HEADER_LEN
                    ),
                }
            }
            _ => warn!(
                "user stack: a message that means nothing ({} bytes)",
                m.len()
            ),
        }
    }

    /// The frames the stack's card `card` received while the stack was
    /// told to say them (`TAP`), each to whoever listens on the interface
    /// that shows that card, or on every one: an `AF_PACKET` socket, and
    /// nothing else. The kernel
    /// does no network of its own on that card -- it is the stack's --
    /// so nothing here learns an address from these frames.
    fn take_frames(&self, card: u64, mut frames: &[u8]) {
        let on = self.ifindex_of(card);
        while !frames.is_empty() {
            let Some((frame, rest)) = parse_frame(frames) else {
                warn!(
                    "user stack: {} bytes that are no frame of a card",
                    frames.len()
                );
                return;
            };
            frames = rest;
            crate::net::packet::deliver_tapped_frame(frame, on);
        }
    }

    /// `frame`, whole, for the stack to put on the wire of its card
    /// `card`. False when it
    /// did not go: no stack serves, or it has more unread than it
    /// should. This is how an `AF_PACKET` socket reaches the wire on a
    /// boot where the card is the stack's ([`crate::net::packet`]).
    pub fn put_frame(&self, card: u64, frame: &[u8]) -> bool {
        frame.len() <= MAX_FRAME && self.tell(frame_message(card, frame), false).is_ok()
    }

    /// Ask the stack for the frames its card receives, or ask it to stop.
    /// What a stack that is not serving is not told, the next one is
    /// when it comes ([`StackLink::attach`]).
    pub fn tap(&self, on: bool) {
        let _ = self.tell(tap_message(on), true);
    }

    /// The card has carried this much since its stack started: what is
    /// more than that stack said last is added to what the machine's
    /// interface has carried.
    fn take_counts(&self, numbers: &[u8]) {
        let Some(now) = parse_counts(numbers) else {
            warn!(
                "user stack: {} bytes that are no counts of a card",
                numbers.len()
            );
            return;
        };
        let more = cards::grown(&mut self.counted.lock(), now);
        self.carried.add(&more);
    }

    fn take_events(&self, mut records: &[u8]) {
        while !records.is_empty() {
            let Some(((sock, what, number, bytes), rest)) = parse_event(records) else {
                warn!(
                    "user stack: {} bytes that are no record of an event",
                    records.len()
                );
                return;
            };
            records = rest;
            match what {
                EV_UNDELIVERED | EV_UNDELIVERED6 => self.undelivered(sock, what, bytes),
                _ => self.event(sock, what, number, bytes),
            }
        }
    }

    /// `UNDELIVERED`, or `UNDELIVERED6` as `what` says: an ICMP message,
    /// or one of ICMPv6, said that a datagram of socket `sock` was not
    /// delivered. Its program is told of an error that
    /// does not mend by itself, if the socket is one that hears of them
    /// ([`Shared::undelivered`]); the rest (a router that has no way just
    /// now, a datagram that ran out of hops) is the news of whoever asked
    /// for ICMP, and a datagram socket's program sends again or gives up
    /// by itself.
    fn undelivered(&self, sock: u64, what: u16, bytes: &[u8]) {
        let said = if what == EV_UNDELIVERED6 {
            parse_undelivered6(bytes)
                .map(|(to, kind, code)| (to, icmp6::undelivered_error(kind, code)))
        } else {
            parse_undelivered(bytes)
                .map(|(to, kind, code)| (to, icmp::undelivered_error(kind, code)))
        };
        let Some((to, error)) = said else {
            warn!("user stack: an UNDELIVERED of {} bytes", bytes.len());
            return;
        };
        let Some((error, true)) = error else {
            return;
        };
        let shared = self.table.lock().socks.get(&sock).and_then(Weak::upgrade);
        if let Some(shared) = shared {
            shared.undelivered(to, error);
        }
    }

    fn take_datagrams(&self, mut records: &[u8]) {
        while !records.is_empty() {
            let Some(((sock, addr, port, data), rest)) = parse_record(records) else {
                warn!(
                    "user stack: {} bytes that are no record of a datagram",
                    records.len()
                );
                return;
            };
            records = rest;
            if sock == HEARD {
                self.heard(Ipv4Address(addr), data);
                continue;
            }
            // A datagram for a socket that closed meanwhile is nobody's.
            let shared = self.table.lock().socks.get(&sock).and_then(Weak::upgrade);
            // Nor is one that travelled as IPv4 a socket's that is for
            // IPv6 only, whatever the stack says.
            if let Some(shared) = shared.filter(|shared| shared.takes().four()) {
                let from = IpEndpoint::new(IpAddress::Ipv4(Ipv4Address(addr)), port);
                shared.deliver(from, data);
            }
        }
    }

    /// The datagrams of a `DATA6`, each onto the queue of its socket:
    /// one of `AF_INET6`, since no other is given what travelled as
    /// IPv6.
    fn take_datagrams6(&self, mut records: &[u8]) {
        while !records.is_empty() {
            let Some(((sock, addr, port, data), rest)) = parse_record6(records) else {
                warn!(
                    "user stack: {} bytes that are no record of a datagram",
                    records.len()
                );
                return;
            };
            records = rest;
            if sock == HEARD {
                // A whole packet: of ICMPv6, or of a protocol a raw
                // socket speaks.
                if let Some((hops, message)) = icmp6::message_of(data) {
                    self.heard6(Ipv6Address(addr), hops, message);
                } else if let Some((protocol, hops, carried)) = raw6::carried_of(data) {
                    self.heard_raw6(Ipv6Address(addr), hops, protocol, carried);
                }
                continue;
            }
            let shared = self.table.lock().socks.get(&sock).and_then(Weak::upgrade);
            if let Some(shared) = shared.filter(|shared| shared.takes().six()) {
                let from = IpEndpoint::new(IpAddress::Ipv6(Ipv6Address(addr)), port);
                shared.deliver(from, data);
            }
        }
    }

    /// The process of that turn is gone, and the next stack can be
    /// served. The sockets stay: a listener goes on listening and a
    /// datagram socket keeps its port, for the programs of this machine
    /// now and for the next stack when it comes. What goes is what only
    /// the process had: a connection it carried is over (`ENETDOWN`),
    /// for who was asleep on it too.
    ///
    /// Called with `pumping` held, so that no message of the stack is
    /// halfway given to its sockets.
    fn gone(&self, turn: u64) {
        {
            let mut served = self.served.lock();
            if served.as_ref().map(|s| s.turn) != Some(turn) {
                return;
            }
            *served = None;
            self.up.store(false, Ordering::Release);
            self.address.store(0, Ordering::Release);
            // The next one counts from nothing.
            *self.counted.lock() = [0; COUNTS];
            // And says its own addresses.
            self.sixes.forget();
            self.more.forget();
            // The next one has done none of the wishes.
            self.wishes.store(0, Ordering::Release);
        }
        self.forget_cards();
        warn!("user stack: the process is gone");
        let (streams, numbered) = {
            let mut table = self.table.lock();
            let streams: Vec<Arc<tcp::Stream>> =
                table.streams.values().filter_map(Weak::upgrade).collect();
            let numbered: Vec<(u64, Arc<tcp::Stream>)> = table
                .streams
                .iter()
                .filter(|(sock, _)| *sock & ACCEPTED_BIT != 0)
                .filter_map(|(sock, stream)| Some((*sock, stream.upgrade()?)))
                .collect();
            // The numbers the process gave out are the next one's to give.
            table.streams.retain(|sock, _| sock & ACCEPTED_BIT == 0);
            (streams, numbered)
        };
        // And so is what a connection it numbered had of its listener's
        // port: the next stack's connection of the same number has its
        // own, which the first of the two to close took with it.
        for (sock, stream) in numbered {
            if let Some(port) = stream.let_go_of_port() {
                self.table.lock().stream_ports.free(port, sock);
            }
        }
        for stream in streams {
            stream.lose();
        }
    }

    /// A message to the stack. `ENETDOWN` when there is none, `ENOBUFS`
    /// when it has [`SEND_BACKLOG`] unread and `urgent` is not set.
    fn tell(&self, data: Vec<u8>, urgent: bool) -> LxResult<()> {
        self.tell_below(data, if urgent { usize::MAX } else { SEND_BACKLOG })
    }

    /// A message that has the stack keep something for a socket:
    /// `ENOBUFS` when it has [`ADMIT_BACKLOG`] unread, and then the
    /// caller keeps nothing of it either.
    fn admit(&self, data: Vec<u8>) -> LxResult<()> {
        self.tell_below(data, ADMIT_BACKLOG)
    }

    /// [`tell`](Self::tell), refused (`ENOBUFS`) when the stack has
    /// `backlog` unread.
    fn tell_below(&self, data: Vec<u8>, backlog: usize) -> LxResult<()> {
        let Some((channel, turn)) = self.current() else {
            return Err(self.down());
        };
        if backlog != usize::MAX && channel.peer_pending() >= backlog {
            return Err(LxError::ENOBUFS);
        }
        let msg = MessagePacket {
            data,
            handles: Vec::new(),
        };
        channel.write(msg).map_err(|_| {
            // The stack is gone, and it is let go of as the pump lets go
            // of it: between two of its messages, never in the middle of
            // one that is being given to its sockets, which would go on
            // giving to a link with no stack (a connection made Open after
            // its stack was forgotten, one accepted after the stack's
            // numbers were). Whoever pumps now, this thread among them,
            // finds the channel closed after what is left and lets go of
            // it then; the link's task is woken by the close to do so.
            if let Some(_pumping) = self.pumping.try_lock() {
                self.gone(turn);
            }
            LxError::ENETDOWN
        })
    }

    /// Give a socket the port `wanted`, or any when it is 0, for what it
    /// `takes`, and tell the stack, with the address `at` of a card's the
    /// socket was bound to, unless the socket is this machine's alone
    /// (bound `here`, within 127.0.0.0/8). `EADDRINUSE` when another has it for any of that
    /// or none is left. With no stack to tell, the port is the socket's
    /// all the same: the next stack is told when it comes. With a stack
    /// that has too much unread it is not (`ENOBUFS`, [`ADMIT_BACKLOG`]).
    /// At the broadcast address `named`, which the stack is not told, it
    /// has the port there and nowhere else.
    #[allow(clippy::too_many_arguments)]
    fn bind(
        &self,
        sock: u64,
        wanted: u16,
        takes: Takes,
        here: Option<Ipv4Address>,
        at: Option<IpAddress>,
        named: Option<Ipv4Address>,
        sharing: Sharing,
    ) -> LxResult<u16> {
        let _telling = self.telling.lock();
        // The port is the socket's at the address it was bound to: another
        // socket can have it at another.
        let whose = here
            .map(IpAddress::Ipv4)
            .or(at)
            .or(named.map(IpAddress::Ipv4));
        let port = {
            let mut table = self.table.lock();
            let port = table.ports.take(wanted, takes, whose, sock, sharing)?;
            table.bound.insert(port, sock, takes, whose);
            port
        };
        if here.is_none() {
            if let Err(LxError::ENOBUFS) = self.admit(bind_message(sock, port, takes, at)) {
                let mut table = self.table.lock();
                table.ports.free(port, sock);
                table.bound.remove(port, sock);
                return Err(LxError::ENOBUFS);
            }
        }
        Ok(port)
    }

    /// A socket is gone: its number and its port are free, and the stack
    /// is told, if it was ever told of the socket (`told`). Under
    /// `telling`, as a bind is: a stack that starts to serve is told of
    /// the socket and then of its close, or of neither, never of its
    /// close and then of it, which left its port there for nobody.
    fn close(&self, sock: u64, port: Option<u16>, told: bool) {
        self.let_go(sock, port, told, true);
    }

    /// [`close`](Self::close), of the port alone when not `gone`: a
    /// socket that a disconnect left with none (`__udp_disconnect`).
    fn let_go(&self, sock: u64, port: Option<u16>, told: bool, gone: bool) {
        let _telling = self.telling.lock();
        {
            let mut table = self.table.lock();
            if gone {
                table.socks.remove(&sock);
            }
            if let Some(port) = port {
                table.ports.free(port, sock);
                table.bound.remove(port, sock);
            }
        }
        if told {
            let _ = self.tell(close_message(sock), true);
        }
    }

    /// A socket that speaks ICMP is there, or ICMPv6 when `six`, or a
    /// raw one of another protocol: the stack is told to hear for it,
    /// and the next stack when it comes. `ENOBUFS` when the stack has too
    /// much unread ([`ADMIT_BACKLOG`]): then the socket is not there.
    fn hear(&self, sock: u64, hears: Hears, six: bool) -> LxResult<()> {
        let _telling = self.telling.lock();
        self.table.lock().hearing.insert(sock);
        if let Err(LxError::ENOBUFS) = self.admit(hears.said(sock, six)) {
            let mut table = self.table.lock();
            table.hearing.remove(&sock);
            table.socks.remove(&sock);
            return Err(LxError::ENOBUFS);
        }
        Ok(())
    }

    /// A socket that speaks ICMP is gone: its number is free, and its
    /// identifier if it had one, and the stack is told.
    fn deaf(&self, sock: u64, ident: Option<u16>) {
        let _telling = self.telling.lock();
        {
            let mut table = self.table.lock();
            table.socks.remove(&sock);
            table.hearing.remove(&sock);
            if let Some(ident) = ident {
                table.idents.free(ident, 0);
            }
        }
        let _ = self.tell(close_message(sock), true);
    }

    /// Give a socket that pings the identifier `wanted`, or any when it
    /// is 0. `EADDRINUSE` when another has it or none is left.
    fn ident(&self, wanted: u16) -> LxResult<u16> {
        let mut table = self.table.lock();
        // One socket for each: none shares.
        table
            .idents
            .take(wanted, Takes::Both, None, 0, Sharing::default())
    }

    /// The sockets that hear ICMP, of either kind.
    fn hearing(&self) -> Vec<Arc<Shared>> {
        let table = self.table.lock();
        let socks = table.hearing.iter();
        socks
            .filter_map(|sock| table.socks.get(sock).and_then(Weak::upgrade))
            .collect()
    }

    /// An IPv4 packet of ICMP from `from`, off the card or made here:
    /// to every socket that hears, which takes what is its own.
    fn heard(&self, from: Ipv4Address, packet: &[u8]) {
        for shared in self.hearing() {
            shared.deliver_heard(from, packet);
        }
    }

    /// An ICMPv6 message from `from` that had `hops` left, off the card
    /// or made here: to every socket that hears, which takes what is its
    /// own.
    fn heard6(&self, from: Ipv6Address, hops: u8, message: &[u8]) {
        for shared in self.hearing() {
            shared.deliver_heard6(from, hops, message);
        }
    }

    /// Whether `addr` is this machine: what is sent there is for another
    /// of its programs, and never leaves it.
    fn is_here(&self, addr: Ipv4Address) -> bool {
        addr.is_loopback()
            || (!self.address().is_unspecified() && addr == self.address())
            || self.is_another(addr)
            || self.is_also(addr)
    }

    /// The address this machine speaks from to who it reaches at `to`,
    /// which is one of its own: 127.0.0.1 within 127.0.0.0/8, as Linux
    /// picks it, and the stack's address to the stack's address.
    fn here_for(&self, to: Ipv4Address) -> Ipv4Address {
        if to.is_loopback() {
            Ipv4Address::new(127, 0, 0, 1)
        } else {
            to
        }
    }

    /// A datagram a program of this machine sent to an IPv6 address of
    /// the card's: onto the queue of the `AF_INET6` socket that has the
    /// port, unless it is bound to another address of this machine.
    /// `false` when there is none.
    fn send_here6(&self, from: IpEndpoint, port: u16, data: &[u8]) -> bool {
        let shared = {
            let table = self.table.lock();
            let sock = table.bound.get(port, true, from.addr);
            sock.and_then(|sock| table.socks.get(&sock))
                .and_then(Weak::upgrade)
        };
        shared.is_some_and(|shared| {
            let anywhere = shared.inner.lock().here.is_none();
            shared.v6 && anywhere && {
                crate::net::count_on_lo(data.len(), crate::net::LO_UDP6_HEADERS);
                shared.deliver(from, data);
                true
            }
        })
    }

    /// A datagram from one program of this machine to another: onto the
    /// queue of the socket that has the port, if one has, for what was
    /// sent to an address of IPv6 (`::1`) when `six`. `false` when
    /// nobody has it at that address: the datagram is lost, and who sent
    /// it is refused as a host with nobody at the port refuses.
    fn send_here(
        &self,
        from: IpEndpoint,
        to: Ipv4Address,
        port: u16,
        data: &[u8],
        six: bool,
    ) -> bool {
        let shared = {
            let table = self.table.lock();
            let sock = table.bound.get(port, six, IpAddress::Ipv4(to));
            sock.and_then(|sock| table.socks.get(&sock))
                .and_then(Weak::upgrade)
        };
        let taken = shared.is_some_and(|shared| shared.deliver_here(to, from, data));
        if taken {
            crate::net::count_on_lo(data.len(), crate::net::LO_UDP_HEADERS);
        }
        taken
    }
}

/// `SIOCOUTQ` (`TIOCOUTQ`): what a socket sent that has not left, or not
/// been acknowledged.
pub(crate) const SIOCOUTQ: usize = 0x5411;

/// Write `SIOCOUTQ`'s answer, an `int`, to `at`.
pub(crate) fn say_outq(at: usize, bytes: usize) -> LxResult<usize> {
    kernel_hal::user::UserOutPtr::<i32>::from(at).write(bytes.min(i32::MAX as usize) as i32)?;
    Ok(0)
}
/// A datagram socket whose stack is a process.
pub struct ServedUdpSocket {
    base: KObjectBase,
    link: Arc<StackLink>,
    sock: u64,
    /// An `AF_INET6` socket: see "IPv6 sockets" at the top.
    v6: bool,
    shared: Arc<Shared>,
    /// What `setsockopt` was told, for `getsockopt` to say again; the
    /// hop limits go with each datagram.
    opts: Mutex<StoredInetOpts>,
    /// The same, of the options that are IPv6's: how many hops what
    /// travels as IPv6 may (`IPV6_UNICAST_HOPS`, `IPV6_MULTICAST_HOPS`).
    six: Mutex<icmp6::Opts>,
    /// What each read says beside its bytes, as the program asked:
    /// `IP_PKTINFO` and `IP_RECVORIGDSTADDR`.
    says: Mutex<Says>,
    /// A datagram being put together (`up->pending`): where it goes, as
    /// the first part said, and its bytes so far.
    corked: Mutex<Option<(Option<Endpoint>, Vec<u8>)>>,
    /// `UDP_CORK`: every send is part of a datagram until it is taken
    /// off.
    cork: core::sync::atomic::AtomicBool,
    /// `MSG_MORE` of the send under way.
    more: core::sync::atomic::AtomicBool,
}

/// `SOL_UDP`, and its option that holds what is sent to go as one
/// datagram.
const SOL_UDP: usize = 17;
const UDP_CORK: usize = 1;

/// The control messages of IPv4 a datagram socket was asked for
/// (`ip_cmsg_recv_offset`).
#[derive(Clone, Copy, Debug, Default)]
struct Says {
    pktinfo: bool,
    origdst: bool,
}

/// `IPPROTO_IP` options that ask a datagram socket to say where what it
/// reads was sent to.
const IP_PKTINFO: usize = 8;
const IP_RECVORIGDSTADDR: usize = 20;

impl ServedUdpSocket {
    /// A datagram of `data`, sent now.
    fn write_now(&self, data: &[u8], sendto_endpoint: Option<Endpoint>) -> SysResult {
        // Where to, and whether that was said as an address of IPv6.
        let (to, six) = match sendto_endpoint {
            Some(Endpoint::Ip(mut to)) => {
                // `udp_sendmsg`: port 0 is nobody's.
                if to.port == 0 {
                    return Err(LxError::EINVAL);
                }
                let six = said_as_six(to.addr);
                to.addr = self.way(to.addr, LxError::ENETUNREACH)?;
                to.addr = self.anywhere_is_here(to.addr);
                (to, six)
            }
            Some(_) => return Err(LxError::EAFNOSUPPORT),
            None => {
                let inner = self.shared.inner.lock();
                (inner.remote.ok_or(LxError::EDESTADDRREQ)?, inner.remote_six)
            }
        };
        if let IpAddress::Ipv4(addr) = to.addr {
            // `ip_route_output`: everybody is not written to by accident.
            if addr.is_broadcast() && !self.opts.lock().broadcast {
                return Err(LxError::EACCES);
            }
        }
        // From an address of one version of IP there is no way to one of
        // the other.
        let bound = self.shared.inner.lock().bound;
        let addr = match (to.addr, bound) {
            (IpAddress::Ipv4(_), Some(IpAddress::Ipv6(_)))
            | (IpAddress::Ipv6(_), Some(IpAddress::Ipv4(_))) => {
                return Err(LxError::ENETUNREACH);
            }
            (IpAddress::Ipv4(addr), _) => addr,
            (IpAddress::Ipv6(addr), _) => return self.write6(addr, to.port, data),
            _ => return Err(LxError::EAFNOSUPPORT),
        };
        let (here, source, shut) = {
            let mut inner = self.shared.inner.lock();
            // What was said of a datagram before this one is told first,
            // and this one is not sent (`sock_error`).
            if let Some(error) = Shared::told(&self.shared.bus, &mut inner) {
                return Err(error);
            }
            (inner.here, inner.source, inner.write_closed)
        };
        if self.link.is_here(addr) {
            if shut {
                return Err(LxError::EPIPE);
            }
            // No card, so no frame to fit: the longest datagram there is.
            if data.len() > MAX_DATAGRAM {
                return Err(LxError::EMSGSIZE);
            }
            let port = self.autobind()?;
            // To a program of this machine too, from the address the
            // socket was bound to.
            let from = match (here, bound) {
                (Some(here), _) => here,
                (None, Some(IpAddress::Ipv4(bound))) => bound,
                _ => source.unwrap_or_else(|| self.link.here_for(addr)),
            };
            let from = IpEndpoint::new(IpAddress::Ipv4(from), port);
            if !self.link.send_here(from, addr, to.port, data, six) {
                // Nobody at the port, said as the ICMP message that
                // would have come back says it.
                self.shared.undelivered(to, LxError::ECONNREFUSED);
            }
            return Ok(data.len());
        }
        // `ip_route_output`: nothing leaves the machine from an address
        // that is only the machine's.
        if here.is_some() || source.is_some_and(|s| s.is_loopback()) {
            return Err(LxError::EINVAL);
        }
        // Nothing leaves the machine while no stack serves.
        if self.link.is_down() {
            return Err(self.link.down());
        }
        if data.len() > self.link.max_datagram.load(Ordering::Acquire) {
            return Err(LxError::EMSGSIZE);
        }
        if shut {
            return Err(LxError::EPIPE);
        }
        let port = self.autobind()?;
        let said = send_message(self.sock, addr.0, to.port, self.hop_limit(addr), data);
        self.link.tell(said, false)?;
        if addr.is_multicast() {
            self.loop_back(port, to, data);
        }
        Ok(data.len())
    }

    /// `UDP_CORK`: taken off, the datagram put together so far goes
    /// (`udp_push_pending_frames`).
    fn set_cork(&self, data: &[u8]) -> SysResult {
        let on = match data.len() {
            0..=3 => return Err(LxError::EINVAL),
            _ => i32::from_ne_bytes([data[0], data[1], data[2], data[3]]) != 0,
        };
        self.cork.store(on, Ordering::Release);
        if !on {
            let pending = self.corked.lock().take();
            if let Some((to, whole)) = pending {
                self.write_now(&whole, to)?;
            }
        }
        Ok(0)
    }

    /// A socket of `link`, `AF_INET6` when `v6`.
    pub fn new(link: Arc<StackLink>, v6: bool) -> LxResult<Self> {
        let shared = Shared::new(Hears::Datagrams, v6);
        let sock = {
            let mut table = link.table.lock();
            table.next_sock += 1;
            let sock = table.next_sock;
            table.socks.insert(sock, Arc::downgrade(&shared));
            sock
        };
        Ok(ServedUdpSocket {
            base: KObjectBase::new(),
            link,
            sock,
            v6,
            shared,
            opts: Mutex::new(StoredInetOpts::default()),
            six: Mutex::new(icmp6::Opts::default()),
            says: Mutex::new(Says::default()),
            corked: Mutex::new(None),
            cork: core::sync::atomic::AtomicBool::new(false),
            more: core::sync::atomic::AtomicBool::new(false),
        })
    }

    /// `IP_PKTINFO`, `IP_RECVORIGDSTADDR`: an `int`, or a byte, that
    /// turns the message on or off (`do_ip_setsockopt`).
    fn set_says(&self, opt: usize, data: &[u8]) -> SysResult {
        let on = match data.len() {
            0 => return Err(LxError::EINVAL),
            1..=3 => data[0] != 0,
            _ => i32::from_ne_bytes([data[0], data[1], data[2], data[3]]) != 0,
        };
        let mut says = self.says.lock();
        if opt == IP_PKTINFO {
            says.pktinfo = on;
        } else {
            says.origdst = on;
        }
        Ok(0)
    }

    /// Where the last datagram read went: the address it was sent to,
    /// or, of one from the stack, which does not say, the address the
    /// socket has, and the port.
    fn last_destination(&self) -> (Ipv4Address, u16) {
        let inner = self.shared.inner.lock();
        let to = if !inner.last_to.is_unspecified() {
            inner.last_to
        } else if let Some(here) = inner.here {
            here
        } else if let Some(IpAddress::Ipv4(bound)) = inner.bound {
            bound
        } else {
            self.link.address()
        };
        (to, inner.port.unwrap_or(0))
    }

    /// How many hops a datagram for `to` may travel: `IP_TTL`, or
    /// `IP_MULTICAST_TTL` when `to` is a group's address. Never 0, which
    /// on the wire to the stack means the stack's own.
    fn hop_limit(&self, to: Ipv4Address) -> u8 {
        let opts = self.opts.lock();
        let limit = if to.is_multicast() {
            opts.mcast_ttl
        } else {
            opts.ip_ttl
        };
        limit.clamp(1, 255) as u8
    }

    /// Send `data` to `addr:port`, an IPv6 address that is no IPv4 one
    /// in disguise: by the stack as IPv6, or to the socket of this
    /// machine that has the port when the address is the card's own.
    fn write6(&self, addr: Ipv6Address, port: u16, data: &[u8]) -> SysResult {
        let here = {
            let mut inner = self.shared.inner.lock();
            if let Some(error) = Shared::told(&self.shared.bus, &mut inner) {
                return Err(error);
            }
            inner.here
        };
        let sixes = &self.link.sixes;
        if sixes.has(&addr) {
            if data.len() > MAX_DATAGRAM {
                return Err(LxError::EMSGSIZE);
            }
            let from = IpEndpoint::new(IpAddress::Ipv6(addr), self.autobind()?);
            if !self.link.send_here6(from, port, data) {
                let to = IpEndpoint::new(IpAddress::Ipv6(addr), port);
                self.shared.undelivered(to, LxError::ECONNREFUSED);
            }
            return Ok(data.len());
        }
        // Nothing leaves the machine from an address that is only the
        // machine's, nor while no stack serves, nor for where the card
        // has no way to.
        if here.is_some() {
            return Err(LxError::EINVAL);
        }
        if self.link.is_down() {
            return Err(self.link.down());
        }
        if !self.link.reaches6(&addr) {
            return Err(LxError::ENETUNREACH);
        }
        if data.len() + IPV6_MORE > self.link.max_datagram.load(Ordering::Acquire) {
            return Err(LxError::EMSGSIZE);
        }
        let from = self.autobind()?;
        // As many hops as the socket was told (`IPV6_UNICAST_HOPS`,
        // `IPV6_MULTICAST_HOPS`). When it was not, a group's is not to
        // leave the link, and the rest travel as far as the stack lets a
        // datagram.
        let said = self.six.lock().hops_said(&addr);
        let hop_limit = said.unwrap_or(u8::from(addr.is_multicast()));
        let said = send6_message(self.sock, addr.0, port, hop_limit, data);
        self.link.tell(said, false)?;
        if addr.is_multicast() {
            self.loop_back6(from, addr, port, data);
        }
        Ok(data.len())
    }

    /// The socket's port, binding it to any when it has none: what a send
    /// or a connect on an unbound socket does.
    fn autobind(&self) -> LxResult<u16> {
        if let Some(port) = self.shared.inner.lock().port {
            return Ok(port);
        }
        let _binding = self.shared.binding.lock();
        if let Some(port) = self.shared.inner.lock().port {
            return Ok(port);
        }
        // At the address it was bound to, if a disconnect let go of the
        // port it had there.
        let (here, bound, named) = {
            let inner = self.shared.inner.lock();
            (inner.here, inner.bound, inner.named)
        };
        let takes = self.shared.takes();
        let sharing = Sharing::default();
        let port = (self.link).bind(self.sock, 0, takes, here, bound, named, sharing)?;
        self.shared.inner.lock().port = Some(port);
        Ok(port)
    }

    /// `ip_route_output_key_hash_rcu`: everybody's address, as a
    /// destination, is the address the socket speaks from, or else
    /// 127.0.0.1; and `::` is `::1` (`udpv6_sendmsg`), which is kept as
    /// 127.0.0.1.
    fn anywhere_is_here(&self, addr: IpAddress) -> IpAddress {
        if !addr.is_unspecified() {
            return addr;
        }
        let inner = self.shared.inner.lock();
        let from = match (inner.here, inner.bound) {
            (Some(here), _) => Some(here),
            (None, Some(IpAddress::Ipv4(bound))) if matches!(addr, IpAddress::Ipv4(_)) => {
                Some(bound)
            }
            _ => None,
        };
        IpAddress::Ipv4(from.unwrap_or(Ipv4Address::new(127, 0, 0, 1)))
    }

    /// `IPV6_V6ONLY`: the socket carries IPv6 alone, or both again.
    /// Something to say before the socket has a port, which is its own
    /// for what it carries (`do_ipv6_setsockopt`).
    fn set_only6(&self, data: &[u8]) -> SysResult {
        let only6 = icmp6::flag(data)?;
        let _binding = self.shared.binding.lock();
        let inner = self.shared.inner.lock();
        if inner.port.is_some() {
            return Err(LxError::EINVAL);
        }
        self.shared.only6.store(only6, Ordering::Relaxed);
        Ok(0)
    }

    /// `addr` as [`either`] reads it, when this socket has a way there:
    /// one that is for IPv6 only has none to an address of IPv4,
    /// however it is written (`elsewhere`).
    fn way(&self, addr: IpAddress, elsewhere: LxError) -> LxResult<IpAddress> {
        if self.shared.takes() == Takes::Six && disguised(addr) {
            return Err(elsewhere);
        }
        either(self.v6, addr, elsewhere)
    }
}

/// A question the kernel itself asks for a program whose sockets are
/// served, and waits the answer of: its resolver's, to a name server.
/// The program's own sockets go by the stack that runs as a process, so
/// what the kernel asks on its behalf goes the same way, from a datagram
/// socket of this machine like any other.
pub struct Asked {
    socket: ServedUdpSocket,
    /// When the wait for the answer ends.
    until: core::time::Duration,
}

/// Send `question` to `to` by the stack of `link`, to wait `patience` for
/// what comes back: from a socket of the address's family, so who has an
/// address of IPv6 is asked as IPv6. What a `sendto` would say when it
/// cannot go: `ENETDOWN` with no stack, `ENETUNREACH` with no way there.
pub async fn ask(
    link: &Arc<StackLink>,
    to: IpEndpoint,
    question: &[u8],
    patience: core::time::Duration,
) -> LxResult<Asked> {
    let v6 = matches!(to.addr, IpAddress::Ipv6(_));
    let socket = ServedUdpSocket::new(link.clone(), v6)?;
    // Connected: what anybody else sends to its port is not an answer.
    socket.connect(Endpoint::Ip(to)).await?;
    Socket::write(&socket, question, None)?;
    Ok(Asked {
        socket,
        until: kernel_hal::timer::timer_now() + patience,
    })
}

impl Asked {
    /// The next datagram from who was asked. `ETIMEDOUT` when the
    /// patience ran out first, `EINTR` when a signal ended the wait.
    pub async fn answer(&self) -> LxResult<Vec<u8>> {
        let now = kernel_hal::timer::timer_now();
        let left = self.until.checked_sub(now).filter(|left| !left.is_zero());
        let left = left.ok_or(LxError::ETIMEDOUT)?;
        // The read gives up as `SO_RCVTIMEO` has it: all zero would be
        // never.
        let micros = left.as_micros().max(1) as u64;
        let mut tv = [0u8; 16];
        tv[..8].copy_from_slice(&((micros / 1_000_000) as i64).to_ne_bytes());
        tv[8..].copy_from_slice(&((micros % 1_000_000) as i64).to_ne_bytes());
        self.socket.shared.inner.lock().patience.receive = tv;
        let mut buf = vec![0u8; MAX_DATAGRAM];
        match self.socket.shared.receive(&mut buf, true).await.0 {
            Ok(n) => {
                buf.truncate(n);
                Ok(buf)
            }
            Err(LxError::EAGAIN) => Err(LxError::ETIMEDOUT),
            Err(e) => Err(e),
        }
    }
}

impl Drop for ServedUdpSocket {
    fn drop(&mut self) {
        self.leave_every_group();
        self.link.leave_every_group6(&self.shared);
        let (port, here) = {
            let inner = self.shared.inner.lock();
            (inner.port, inner.here)
        };
        self.link.close(self.sock, port, here.is_none());
    }
}

#[async_trait]
impl Socket for ServedUdpSocket {
    async fn read(&self, data: &mut [u8]) -> (SysResult, Endpoint) {
        self.shared.receive(data, true).await
    }

    async fn peek(&self, data: &mut [u8]) -> (SysResult, Endpoint) {
        self.shared.receive(data, false).await
    }

    /// `MSG_DONTWAIT` is `EAGAIN` on an empty queue even once reading
    /// was shut, which `poll` says is readable.
    async fn recv_msg(
        &self,
        data: &mut [u8],
        flags: RecvFlags,
    ) -> (SysResult, Endpoint, Vec<Arc<dyn FileLike>>) {
        let (read, from) = self
            .shared
            .receive_now(data, !flags.peek, flags.dontwait, flags.trunc)
            .await;
        (read, from, Vec::new())
    }

    /// `ip_cmsg_recv_offset`, of a datagram of IPv4: `IP_PKTINFO` first,
    /// then `IP_ORIGDSTADDR`, as each was asked for.
    fn recv_cmsg_bytes(&self) -> Vec<(i32, i32, Vec<u8>)> {
        let says = *self.says.lock();
        if !says.pktinfo && !says.origdst {
            return Vec::new();
        }
        let (to, port) = self.last_destination();
        let mut said = Vec::new();
        if says.pktinfo {
            // `struct in_pktinfo`: the interface it came in by, the
            // address this end has there, and the one it was sent to.
            let index = if to.is_loopback() {
                let cards = crate::net::get_net_device();
                let lo = cards.iter().position(|card| card.is_loopback());
                lo.map_or(1, |at| at as u32 + 1)
            } else {
                crate::net::link_scope_index()
            };
            let mut info = Vec::with_capacity(12);
            info.extend_from_slice(&index.to_ne_bytes());
            info.extend_from_slice(&to.0);
            info.extend_from_slice(&to.0);
            said.push((0, IP_PKTINFO as i32, info));
        }
        if says.origdst {
            // `struct sockaddr_in` of where it went.
            let mut addr = Vec::with_capacity(16);
            addr.extend_from_slice(&2u16.to_ne_bytes());
            addr.extend_from_slice(&port.to_be_bytes());
            addr.extend_from_slice(&to.0);
            addr.extend_from_slice(&[0; 8]);
            said.push((0, IP_RECVORIGDSTADDR as i32, addr));
        }
        said
    }

    /// `udp_sendmsg` with `MSG_MORE` or `UDP_CORK`: the bytes join the
    /// datagram being put together, which goes where its first part
    /// said, as one, at the first send without either.
    fn write(&self, data: &[u8], sendto_endpoint: Option<Endpoint>) -> SysResult {
        let more = self.more.swap(false, Ordering::AcqRel) || self.cork.load(Ordering::Acquire);
        let mut corked = self.corked.lock();
        if corked.is_none() && !more {
            drop(corked);
            return self.write_now(data, sendto_endpoint);
        }
        let (_, bytes) = corked.get_or_insert_with(|| (sendto_endpoint, Vec::new()));
        if bytes.len() + data.len() > MAX_DATAGRAM {
            return Err(LxError::EMSGSIZE);
        }
        bytes
            .try_reserve(data.len())
            .map_err(|_| LxError::ENOBUFS)?;
        bytes.extend_from_slice(data);
        if more {
            return Ok(data.len());
        }
        let (to, whole) = corked.take().unwrap_or_default();
        drop(corked);
        self.write_now(&whole, to).map(|_| data.len())
    }

    fn send_more(&self, more: bool) {
        self.more.store(more, Ordering::Release);
    }

    fn poll(&self, _events: PollEvents) -> (bool, bool, bool) {
        let inner = self.shared.inner.lock();
        // An error is not something to read: `udp_poll` says it apart.
        // Neither is a socket shut both ways, which `FileLike::poll` says
        // is hung up.
        (
            !inner.queue.is_empty() || inner.read_closed,
            true,
            inner.error.is_some(),
        )
    }

    fn take_so_error(&self) -> i32 {
        self.shared.take_error().map_or(0, |e| e as isize as i32)
    }

    async fn connect(&self, endpoint: Endpoint) -> SysResult {
        let Endpoint::Ip(mut peer) = endpoint else {
            return Err(LxError::EAFNOSUPPORT);
        };
        let six = said_as_six(peer.addr);
        let lo6 = is_lo6(peer.addr);
        // `ip6_datagram_connect`: a socket that is for IPv6 only has no
        // way to an address of IPv4.
        peer.addr = self.way(peer.addr, LxError::ENETUNREACH)?;
        match peer.addr {
            IpAddress::Ipv4(_) => {}
            // `ip6_datagram_connect`: no way there is said now.
            IpAddress::Ipv6(addr) => {
                let sixes = &self.link.sixes;
                if !sixes.has(&addr) && !self.link.reaches6(&addr) {
                    return Err(LxError::ENETUNREACH);
                }
            }
            _ => return Err(LxError::EAFNOSUPPORT),
        }
        peer.addr = self.anywhere_is_here(peer.addr);
        if let IpAddress::Ipv4(to) = peer.addr {
            // `ip_route_connect`: everybody is not a peer by accident.
            if to.is_broadcast() && !self.opts.lock().broadcast {
                return Err(LxError::EACCES);
            }
            // Nor is anything off the machine one of a socket that speaks
            // from 127.0.0.0/8 (`ip_route_output_key_hash_rcu`).
            let from = {
                let inner = self.shared.inner.lock();
                inner.here.or(inner.source)
            };
            if from.is_some_and(|from| from.is_loopback()) && !self.link.is_here(to) {
                return Err(LxError::EINVAL);
            }
        }
        self.autobind()?;
        let mut inner = self.shared.inner.lock();
        inner.remote = Some(peer);
        inner.remote_six = six;
        inner.lo6 |= lo6;
        // `ip4_datagram_connect`: the address it speaks from is picked
        // once, and kept until a disconnect.
        if let (IpAddress::Ipv4(to), None, None, None) =
            (peer.addr, inner.here, inner.bound, inner.source)
        {
            let from = if self.link.is_here(to) {
                self.link.here_for(to)
            } else {
                self.link.address_toward(to)
            };
            inner.source = Some(from).filter(|from| !from.is_unspecified());
        }
        Ok(0)
    }

    /// `__udp_disconnect`: no destination any more, nor the address the
    /// connect picked; and no port, unless it was asked for by number.
    fn disconnect(&self) -> SysResult {
        let _binding = self.shared.binding.lock();
        let (port, told) = {
            let mut inner = self.shared.inner.lock();
            inner.remote = None;
            inner.remote_six = false;
            if !inner.addr_asked {
                inner.source = None;
                inner.lo6 = false;
            }
            let port = inner.port.filter(|_| !inner.port_asked);
            if port.is_some() {
                inner.port = None;
            }
            (port, inner.here.is_none())
        };
        if port.is_some() {
            self.link.let_go(self.sock, port, told, false);
        }
        Ok(0)
    }

    fn bind(&self, endpoint: Endpoint) -> SysResult {
        let Endpoint::Ip(mut local) = endpoint else {
            return Err(LxError::EINVAL);
        };
        // `inet6_bind`: an address of IPv4 is none for a socket that is
        // for IPv6 only.
        let lo6 = is_lo6(local.addr);
        local.addr = self.way(local.addr, LxError::EINVAL)?;
        // An address has to be one the machine has (`inet_bind`,
        // `inet6_bind`). At one of a card's the socket hears what arrives
        // at it and sends from it, which the stack is told; at
        // everybody's or a group's it is as one bound to no address.
        let bound = match local.addr {
            IpAddress::Ipv6(addr) if self.link.sixes.has(&addr) => Some(local.addr),
            IpAddress::Ipv6(_) => return Err(LxError::EADDRNOTAVAIL),
            IpAddress::Ipv4(addr) if addr.is_unspecified() || addr.is_loopback() => None,
            IpAddress::Ipv4(addr) if self.link.is_here(addr) => Some(local.addr),
            IpAddress::Ipv4(addr) if addr.is_broadcast() || addr.is_multicast() => None,
            IpAddress::Ipv4(_) => return Err(LxError::EADDRNOTAVAIL),
            _ => None,
        };
        // `inet_bind`: a socket that has a port is `EINVAL`.
        let _binding = self.shared.binding.lock();
        if self.shared.inner.lock().port.is_some() {
            return Err(LxError::EINVAL);
        }
        // At an address of 127.0.0.0/8 it is this machine's alone: the
        // stack, which would bring it what the card hears, is not told.
        let here = match local.addr {
            IpAddress::Ipv4(addr) if addr.is_loopback() => Some(addr),
            _ => None,
        };
        let named = match local.addr {
            IpAddress::Ipv4(addr) if addr.is_broadcast() => Some(addr),
            _ => None,
        };
        // Said before the port is taken: a stack that starts to serve
        // just then is told of the sockets that are not this machine's
        // alone.
        {
            let mut inner = self.shared.inner.lock();
            inner.here = here;
            inner.bound = bound;
            inner.named = named;
        }
        let takes = self.shared.takes();
        let sharing = {
            let opts = self.opts.lock();
            Sharing {
                reuse: opts.reuse_addr,
                shares: opts.reuse_port,
            }
        };
        let port = (self.link).bind(self.sock, local.port, takes, here, bound, named, sharing);
        let mut inner = self.shared.inner.lock();
        match port {
            Ok(port) => {
                inner.port = Some(port);
                inner.port_asked = local.port != 0;
                inner.addr_asked = !local.addr.is_unspecified();
                inner.lo6 = lo6;
            }
            Err(e) => {
                inner.here = None;
                inner.bound = None;
                inner.named = None;
                return Err(e);
            }
        }
        Ok(0)
    }

    fn shutdown(&self, howto: usize) -> SysResult {
        // `inet_shutdown`: what was shut stays shut, connected or not,
        // and one that is not is told so.
        let (rd, wr) = shutdown_sides(howto)?;
        if wr {
            self.shared.end_writing();
        }
        if rd {
            self.shared.end_reading();
        }
        if self.shared.inner.lock().remote.is_none() {
            return Err(LxError::ENOTCONN);
        }
        Ok(0)
    }

    fn endpoint(&self) -> Option<Endpoint> {
        let inner = self.shared.inner.lock();
        // A connected socket speaks from the address its datagrams leave
        // by (`ip4_datagram_connect`), and says so: it is how a program
        // asks which address of the machine reaches somewhere. `arping`
        // asked, was told 0.0.0.0, and asked the wire who has an address
        // on behalf of nobody.
        // One bound to an address of a card's speaks from that one.
        let picked = inner.named.or(inner.source).map(IpAddress::Ipv4);
        let from = inner
            .here
            .map(IpAddress::Ipv4)
            .or(inner.bound)
            .or(picked)
            .or_else(|| {
                Some(IpAddress::Ipv4(match inner.remote?.addr {
                    IpAddress::Ipv4(to) if self.link.is_here(to) => self.link.here_for(to),
                    IpAddress::Ipv4(to) => self.link.address_toward(to),
                    _ => return None,
                }))
            });
        let local = IpEndpoint::new(
            from.unwrap_or(IpAddress::Ipv4(Ipv4Address::UNSPECIFIED)),
            inner.port.unwrap_or(0),
        );
        let lo6 = inner.lo6;
        Some(Endpoint::Ip(shown_lo6(self.shared.takes(), local, lo6)))
    }

    /// A peer at port 0 is none to say (`inet_getname`), though what the
    /// socket hears is still only its.
    fn remote_endpoint(&self) -> Option<Endpoint> {
        let (remote, lo6) = {
            let inner = self.shared.inner.lock();
            (inner.remote.filter(|r| r.port != 0)?, inner.lo6)
        };
        Some(Endpoint::Ip(shown_lo6(self.shared.takes(), remote, lo6)))
    }

    fn is_inet(&self) -> bool {
        true
    }

    fn so_domain(&self) -> Option<u32> {
        Some(if self.v6 {
            Domain::AF_INET6 as u32
        } else {
            Domain::AF_INET as u32
        })
    }

    fn so_protocol(&self) -> Option<u32> {
        Some(17) // IPPROTO_UDP
    }

    fn socket_type(&self) -> Option<SocketType> {
        Some(SocketType::SOCK_DGRAM)
    }

    fn take_msg_flags(&self) -> i32 {
        core::mem::take(&mut self.shared.inner.lock().last_msg_flags)
    }

    fn setsockopt(&self, level: usize, opt: usize, data: &[u8]) -> SysResult {
        // The two timeouts are kept where the waits look.
        if let Some(kept) = self.shared.inner.lock().patience.set(level, opt, data) {
            return kept;
        }
        if level == 0 && matches!(opt, IP_PKTINFO | IP_RECVORIGDSTADDR) {
            return self.set_says(opt, data);
        }
        if level == SOL_UDP && opt == UDP_CORK {
            return self.set_cork(data);
        }
        if let Some(done) = self.membership(level, opt, data) {
            return done;
        }
        if level == icmp6::IPPROTO_IPV6 {
            // IPv6's are no options of an `AF_INET` socket
            // (`ip_setsockopt`).
            if !self.v6 {
                return Err(LxError::ENOPROTOOPT);
            }
            if opt == icmp6::IPV6_V6ONLY {
                return self.set_only6(data);
            }
            if let Some(done) = self.link.membership6(&self.shared, opt, data) {
                return done;
            }
            let mut six = self.six.lock();
            if let Some(kept) = six.set_hops(opt, data).or_else(|| six.set_loop(opt, data)) {
                return kept.map(|()| 0);
            }
        }
        if let Some(kept) = self.opts.lock().try_setsockopt(level, opt, data) {
            return kept;
        }
        setsockopt_unstored(self, level, opt, data)
    }

    fn getsockopt_own(&self, level: usize, opt: usize) -> Option<Vec<u8>> {
        if !self.v6 || level != icmp6::IPPROTO_IPV6 {
            return None;
        }
        if opt == icmp6::IPV6_V6ONLY {
            let only6 = self.shared.takes() == Takes::Six;
            return Some(i32::from(only6).to_ne_bytes().to_vec());
        }
        // Whether what arrives says its hops is not kept here: nothing
        // says it of a datagram.
        let said = self
            .six
            .lock()
            .get(opt)
            .filter(|_| !icmp6::tells_hops(opt))?;
        Some(said.to_ne_bytes().to_vec())
    }

    fn so_reuseaddr(&self) -> bool {
        self.opts.lock().reuse_addr
    }

    fn so_broadcast(&self) -> bool {
        self.opts.lock().broadcast
    }

    fn so_keepalive(&self) -> bool {
        self.opts.lock().keepalive
    }

    fn so_reuseport(&self) -> bool {
        self.opts.lock().reuse_port
    }

    fn so_linger(&self) -> (bool, i32) {
        let opts = self.opts.lock();
        (opts.linger_on, opts.linger_sec)
    }

    fn so_rcvtimeo(&self) -> [u8; 16] {
        self.shared.inner.lock().patience.receive
    }

    fn so_sndtimeo(&self) -> [u8; 16] {
        self.shared.inner.lock().patience.send
    }

    fn ip_tos(&self) -> u32 {
        self.opts.lock().ip_tos
    }

    fn ip_ttl(&self) -> u32 {
        self.opts.lock().ip_ttl
    }

    fn ip_multicast_ttl(&self) -> u32 {
        self.opts.lock().mcast_ttl
    }

    fn ip_multicast_loop(&self) -> bool {
        self.opts.lock().mcast_loop
    }

    fn ip_multicast_if(&self) -> u32 {
        self.opts.lock().mcast_if
    }
}

impl_kobject!(ServedUdpSocket);

#[async_trait]
impl FileLike for ServedUdpSocket {
    fn metadata(&self) -> LxResult<rcore_fs::vfs::Metadata> {
        Ok(crate::fs::anon_metadata(
            rcore_fs::vfs::FileType::Socket,
            self.id() as usize,
        ))
    }

    fn flags(&self) -> OpenFlags {
        self.shared.inner.lock().flags
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        self.shared.inner.lock().flags.take_settable(f);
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
        // `datagram_poll`: both ways shut is `POLLHUP`, connected or not.
        let hangup = {
            let inner = self.shared.inner.lock();
            inner.read_closed && inner.write_closed
        };
        Ok(PollStatus {
            read,
            write,
            error,
            hangup,
        })
    }

    /// The wait of a read that blocks (a `splice` from the socket): it
    /// ends with `SO_RCVTIMEO` as the read's own does.
    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        let mut until = Until::default();
        loop {
            let status = FileLike::poll(self, events)?;
            let (want_read, want_write) = (events.wants_read(), events.wants_write());
            if (want_read && status.read) || want_write || !want_read || status.error {
                return Ok(status);
            }
            self.shared.wait_readable(&mut until).await?;
        }
    }

    fn subscribe_readiness(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
    ) -> Option<crate::sync::ReadinessSub> {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_readiness_on(
            &self.shared.bus,
            mask,
            waker,
        ))
    }

    fn readiness_seq(&self, events: PollEvents) -> Option<u64> {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(self.shared.bus.lock().seq_for(mask))
    }

    fn subscribe_edge(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
        seen: u64,
    ) -> Option<crate::sync::ReadinessSub> {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_edge_on(
            &self.shared.bus,
            mask,
            waker,
            seen,
        ))
    }

    /// What `ifconfig` and `ip` ask of any socket: the interfaces are
    /// still the kernel's to list, whichever stack the socket is of.
    fn ioctl(&self, request: usize, arg1: usize, arg2: usize, arg3: usize) -> LxResult<usize> {
        // `udp_ioctl`: what is sent goes at once, `sk_wmem_alloc` is 0.
        if request == SIOCOUTQ {
            return say_outq(arg1, 0);
        }
        super::handle_net_ioctl(request, arg1, arg2, arg3, false)
    }

    /// `SIOCOUTQ` for io_uring's `SOCKET_URING_OP_SIOCOUTQ`.
    fn unsent_bytes(&self) -> Option<usize> {
        Some(0)
    }

    /// `FIONREAD`: the size of the next datagram, 0 when there is none.
    fn readable_bytes(&self) -> Option<usize> {
        let inner = self.shared.inner.lock();
        Some(inner.queue.front().map_or(0, |(_, d, ..)| d.len()))
    }

    fn as_socket(&self) -> LxResult<&dyn Socket> {
        Ok(self)
    }
}

#[cfg(test)]
mod tests;
