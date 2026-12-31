//! What did not get where it was sent: the errors ICMP brings.
//!
//! A router with no way on, or a host with nobody at the port, says so in
//! an ICMP message that carries the start of what it could not deliver:
//! its IPv4 header and the first bytes behind it, which for UDP and for
//! TCP are the two ports. That is enough to know whose it was, and this
//! says it ([`Undelivered::of`]).
//!
//! What the program is told is not the stack's to decide. The kernel
//! hears which socket it was and what the message said, in a record of an
//! `EVENTS` ([`super::tcp`]):
//!
//! ```text
//!     UNDELIVERED  socket: a datagram socket's.
//!                  bytes: [u8; 4] to, u16 port, u8 type, u8 code
//!     FAILED       number: unreachable.  bytes: u8 type, u8 code
//! ```
//!
//! The first for a datagram, whatever socket of the kernel's sent it from
//! the port it left by; whether that socket's program hears of it is the
//! kernel's business (on Linux a connected one does, of some). The second
//! for a connect under way, which ends there: the socket is forgotten
//! without another word to a peer there is no way to. A connection that
//! is made is told nothing: what it sent is sent again, as Linux does.
//!
//! One such message the stack says to itself: of what it had for a
//! neighbour on the card's network that is asked for and does not answer
//! ([`nowhere`]), which is what Linux does. smoltcp asks three times, a
//! second apart, and then drops the datagram, and every other for that
//! neighbour while it keeps not answering: left in its socket it would
//! wait for good, and everything the socket has behind it too.
//!
//! Three types are errors of this kind, destination unreachable (3),
//! time exceeded (11) and parameter problem (12): Linux's
//! `__udp4_lib_err` makes the last `EPROTO`, an error that does not mend
//! (`harderr`), and `tcp_v4_err` ends a connect with it. A message that says a datagram was too long for
//! the way (3, code 4) is passed on like the rest: this stack sends
//! nothing longer than a frame and does not learn a shorter way from it.
//!
//! What travelled as IPv6 has ICMPv6 say the same of it, with other
//! numbers ([`Undelivered6`]): the four types that are errors, 1 to 4,
//! quote the packet from its IPv6 header on. The kernel hears of it the
//! same way, with the longer address and ICMPv6's type and code:
//!
//! ```text
//!     UNDELIVERED6  socket: a datagram socket's.
//!                   bytes: [u8; 16] to, u16 port, u8 type, u8 code
//!     FAILED        number: unreachable, as IPv6.  bytes: u8 type, u8 code
//! ```
//!
//! and of a neighbour that does not answer the stack says to itself that
//! the address is unreachable ([`nowhere6`]).

use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{Icmpv4Packet, IpProtocol, Ipv4Address, Ipv4Packet, Ipv4Repr};
use smoltcp::wire::{Icmpv6Packet, IpAddress, Ipv6Address, Ipv6Packet, Ipv6Repr};

/// The record of an `EVENTS` that says a datagram was not delivered.
pub const EV_UNDELIVERED: u16 = 7;
/// The bytes of that record.
pub const UNDELIVERED_LEN: usize = 8;

/// ICMP's destination unreachable.
pub const UNREACHABLE: u8 = 3;
/// ICMP's time exceeded.
pub const TIME_EXCEEDED: u8 = 11;
/// ICMP's parameter problem: a header the other end did not understand.
/// It quotes what it is about as the other two do, behind a pointer and
/// three bytes that say nothing.
pub const PARAMETER: u8 = 12;
/// The code of an unreachable that is about the length of what was sent,
/// not about where it went.
pub const TOO_LONG: u8 = 4;
/// The last code of an unreachable that means something.
pub const LAST_CODE: u8 = 15;

/// The code of an unreachable that says the host is not there.
pub const HOST: u8 = 1;

/// The IPv4 header a message quotes, without options.
const QUOTED_HEADER: usize = 20;
/// What a message has to quote: that header and eight bytes more.
const QUOTED: usize = QUOTED_HEADER + 8;
/// The packet this host says to itself: an IPv4 header, the eight bytes
/// an unreachable starts with, and what it quotes.
pub const NOWHERE_LEN: usize = 20 + 8 + QUOTED;

/// The IPv4 packet of ICMP that says the host `quoted` was for is not
/// there, from the address it was sent from to that same address: what a
/// router says of what it has no way on for, said here of what smoltcp
/// dropped because its neighbour does not answer. `quoted` is the start
/// of that packet, as [`smoltcp::iface::Interface::unreached`] gives it.
pub fn nowhere(quoted: &[u8; QUOTED]) -> [u8; NOWHERE_LEN] {
    let us = Ipv4Address::from_bytes(&quoted[12..16]);
    let mut packet = [0u8; NOWHERE_LEN];
    let (header, message) = packet.split_at_mut(20);
    Ipv4Repr {
        src_addr: us,
        dst_addr: us,
        protocol: IpProtocol::Icmp,
        payload_len: message.len(),
        hop_limit: 64,
    }
    .emit(
        &mut Ipv4Packet::new_unchecked(header),
        &ChecksumCapabilities::default(),
    );
    message[0] = UNREACHABLE;
    message[1] = HOST;
    message[8..].copy_from_slice(quoted);
    Icmpv4Packet::new_unchecked(message).fill_checksum();
    packet
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// What an ICMP message says was not delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Undelivered {
    /// The message's type and code.
    pub kind: u8,
    pub code: u8,
    /// UDP or TCP.
    pub protocol: IpProtocol,
    /// Who sent it, and from which port.
    pub from: Ipv4Address,
    pub local: u16,
    /// Where it was going.
    pub to: Ipv4Address,
    pub port: u16,
    /// The sequence number a TCP segment quoted starts with, and the
    /// MTU of the way that a "too long" says (`ICMP_FRAG_NEEDED`'s
    /// next-hop MTU, 0 for every other message).
    pub seq: u32,
    pub mtu: u32,
}

impl Undelivered {
    /// What `packet`, an IPv4 packet of ICMP, says was not delivered:
    /// `None` when it is no such message, when its checksum does not hold
    /// or when what it quotes is not the start of a UDP datagram or of a
    /// TCP segment.
    pub fn of(packet: &[u8]) -> Option<Undelivered> {
        let packet = Ipv4Packet::new_checked(packet).ok()?;
        if packet.protocol() != IpProtocol::Icmp {
            return None;
        }
        let message = packet.payload();
        if !Icmpv4Packet::new_checked(message).ok()?.verify_checksum() {
            return None;
        }
        let (kind, code) = (message[0], message[1]);
        if !matches!(kind, UNREACHABLE | TIME_EXCEEDED | PARAMETER) {
            return None;
        }
        // Behind the type, the code, the checksum and four bytes more.
        let quoted = message.get(8..)?;
        if quoted.len() < QUOTED_HEADER || quoted[0] >> 4 != 4 {
            return None;
        }
        let header = usize::from(quoted[0] & 0x0f) * 4;
        if header < QUOTED_HEADER {
            return None;
        }
        // The ports are in the first fragment and in no other.
        if u16::from_be_bytes([quoted[6], quoted[7]]) & 0x1fff != 0 {
            return None;
        }
        let protocol = IpProtocol::from(quoted[9]);
        if !matches!(protocol, IpProtocol::Udp | IpProtocol::Tcp) {
            return None;
        }
        let ports = quoted.get(header..header + 4)?;
        let seq = quoted.get(header + 4..header + 8).map_or(0, be32);
        let mtu = if kind == UNREACHABLE && code == TOO_LONG {
            u32::from(u16::from_be_bytes([message[6], message[7]]))
        } else {
            0
        };
        Some(Undelivered {
            kind,
            code,
            protocol,
            from: Ipv4Address::from_bytes(&quoted[12..16]),
            local: u16::from_be_bytes([ports[0], ports[1]]),
            to: Ipv4Address::from_bytes(&quoted[16..20]),
            port: u16::from_be_bytes([ports[2], ports[3]]),
            seq,
            mtu,
        })
    }

    /// The bytes of the `UNDELIVERED` that says it.
    pub fn bytes(&self) -> [u8; UNDELIVERED_LEN] {
        let mut bytes = [0u8; UNDELIVERED_LEN];
        bytes[..4].copy_from_slice(&self.to.0);
        bytes[4..6].copy_from_slice(&self.port.to_le_bytes());
        bytes[6] = self.kind;
        bytes[7] = self.code;
        bytes
    }
}

/// The record of an `EVENTS` that says a datagram that travelled as IPv6
/// was not delivered, and its bytes.
pub const EV_UNDELIVERED6: u16 = 9;
pub const UNDELIVERED6_LEN: usize = 20;

/// ICMPv6's errors: destination unreachable, packet too big, time
/// exceeded, parameter problem. Every type from the first to the last is
/// one.
pub const UNREACHABLE6: u8 = 1;
pub const TOO_BIG6: u8 = 2;
pub const PARAMETER6: u8 = 4;
/// The code of an unreachable that says nobody answers at the address.
pub const ADDRESS6: u8 = 3;

/// The IPv6 header a message quotes, and what it has to quote: that
/// header and eight bytes more.
const QUOTED6_HEADER: usize = 40;
const QUOTED6: usize = QUOTED6_HEADER + 8;
/// The packet this host says to itself: an IPv6 header, the eight bytes
/// an unreachable starts with, and what it quotes.
pub const NOWHERE6_LEN: usize = 40 + 8 + QUOTED6;

/// [`nowhere`], of IPv6: the packet of ICMPv6 that says nobody answers at
/// the address `quoted` was for, from the address it was sent from to
/// that same address. `quoted` is the start of that packet, as
/// [`smoltcp::iface::Interface::unreached6`] gives it.
pub fn nowhere6(quoted: &[u8; QUOTED6]) -> [u8; NOWHERE6_LEN] {
    let us = Ipv6Address::from_bytes(&quoted[8..24]);
    let mut packet = [0u8; NOWHERE6_LEN];
    let (header, message) = packet.split_at_mut(40);
    Ipv6Repr {
        src_addr: us,
        dst_addr: us,
        next_header: IpProtocol::Icmpv6,
        payload_len: message.len(),
        hop_limit: 64,
    }
    .emit(&mut Ipv6Packet::new_unchecked(header));
    message[0] = UNREACHABLE6;
    message[1] = ADDRESS6;
    message[8..].copy_from_slice(quoted);
    let us = IpAddress::Ipv6(us);
    Icmpv6Packet::new_unchecked(message).fill_checksum(&us, &us);
    packet
}

/// What an ICMPv6 message says was not delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Undelivered6 {
    /// The message's type and code.
    pub kind: u8,
    pub code: u8,
    /// UDP or TCP.
    pub protocol: IpProtocol,
    /// Who sent it, and from which port.
    pub from: Ipv6Address,
    pub local: u16,
    /// Where it was going.
    pub to: Ipv6Address,
    pub port: u16,
    /// The sequence number of a TCP segment quoted, and the MTU a
    /// "packet too big" says (0 for every other message).
    pub seq: u32,
    pub mtu: u32,
}

impl Undelivered6 {
    /// What `packet`, an IPv6 packet of ICMPv6, says was not delivered:
    /// `None` when it is no such message, when its sum does not hold or
    /// when what it quotes is not the start of a UDP datagram or of a
    /// TCP segment right behind an IPv6 header.
    pub fn of(packet: &[u8]) -> Option<Undelivered6> {
        let packet = Ipv6Packet::new_checked(packet).ok()?;
        if packet.next_header() != IpProtocol::Icmpv6 {
            return None;
        }
        let message = packet.payload();
        // Behind the type, the code, the sum and four bytes more.
        let quoted = message.get(8..)?;
        let (kind, code) = (message[0], message[1]);
        if !(UNREACHABLE6..=PARAMETER6).contains(&kind) {
            return None;
        }
        let (from, to) = (packet.src_addr().into(), packet.dst_addr().into());
        if !Icmpv6Packet::new_unchecked(message).verify_checksum(&from, &to) {
            return None;
        }
        if quoted.len() < QUOTED6_HEADER || quoted[0] >> 4 != 6 {
            return None;
        }
        let protocol = IpProtocol::from(quoted[6]);
        if !matches!(protocol, IpProtocol::Udp | IpProtocol::Tcp) {
            return None;
        }
        let ports = quoted.get(QUOTED6_HEADER..QUOTED6_HEADER + 4)?;
        let seq = quoted
            .get(QUOTED6_HEADER + 4..QUOTED6_HEADER + 8)
            .map_or(0, be32);
        let mtu = if kind == TOO_BIG6 {
            be32(&message[4..8])
        } else {
            0
        };
        Some(Undelivered6 {
            kind,
            code,
            protocol,
            from: Ipv6Address::from_bytes(&quoted[8..24]),
            local: u16::from_be_bytes([ports[0], ports[1]]),
            to: Ipv6Address::from_bytes(&quoted[24..40]),
            port: u16::from_be_bytes([ports[2], ports[3]]),
            seq,
            mtu,
        })
    }

    /// The bytes of the `UNDELIVERED6` that says it.
    pub fn bytes(&self) -> [u8; UNDELIVERED6_LEN] {
        let mut bytes = [0u8; UNDELIVERED6_LEN];
        bytes[..16].copy_from_slice(&self.to.0);
        bytes[16..18].copy_from_slice(&self.port.to_le_bytes());
        bytes[18] = self.kind;
        bytes[19] = self.code;
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::port::testing::*;

    /// The IPv4 packet of a frame from THEIRS, which is what the stack is
    /// given of it.
    fn packet(frame: &[u8]) -> Vec<u8> {
        frame[14..].to_vec()
    }

    #[test]
    fn an_unreachable_says_whose_datagram_it_was() {
        let said = undelivered_frame(3, 3, IpProtocol::Udp, 7000, THEIR_IP, 53);
        assert_eq!(
            Undelivered::of(&packet(&said)),
            Some(Undelivered {
                kind: 3,
                code: 3,
                protocol: IpProtocol::Udp,
                from: OUR_IP,
                local: 7000,
                to: THEIR_IP,
                port: 53,
                seq: 0x0008_0000,
                mtu: 0,
            })
        );
        let said = undelivered_frame(11, 0, IpProtocol::Tcp, 49152, Ipv4Address([1, 2, 3, 4]), 80);
        let said = Undelivered::of(&packet(&said)).unwrap();
        assert_eq!(
            (said.kind, said.code, said.protocol),
            (11, 0, IpProtocol::Tcp)
        );
        assert_eq!(
            (said.local, said.to, said.port),
            (49152, Ipv4Address([1, 2, 3, 4]), 80)
        );
        // The record: where it went, then what was said.
        assert_eq!(said.bytes(), [1, 2, 3, 4, 80, 0, 11, 0]);
        assert_eq!((EV_UNDELIVERED, UNDELIVERED_LEN), (7, 8));
        // A parameter problem is: Linux's `__udp4_lib_err` makes it
        // `EPROTO` with `harderr`, and `tcp_v4_err` ends a connect with
        // it, as `Undelivered6::of` says ICMPv6's parameter problem (type 4).
        let said = undelivered_frame(12, 0, IpProtocol::Tcp, 49152, THEIR_IP, 80);
        assert_eq!(
            Undelivered::of(&packet(&said)),
            Some(Undelivered {
                kind: 12,
                code: 0,
                protocol: IpProtocol::Tcp,
                from: OUR_IP,
                local: 49152,
                to: THEIR_IP,
                port: 80,
                seq: 0x0008_0000,
                mtu: 0,
            })
        );
    }

    #[test]
    fn what_is_no_such_message_says_nothing() {
        // An echo's answer, and an echo.
        assert_eq!(Undelivered::of(&packet(&echo_reply(7, 1, b"pong"))), None);
        assert_eq!(
            Undelivered::of(&packet(&echo_request(OUR_IP, 7, 1, b"x"))),
            None
        );
        // Not ICMP at all.
        assert_eq!(
            Undelivered::of(&packet(&udp_frame(4000, 7000, b"hello"))),
            None
        );
        // A quench and a redirect: not said here (`__udp4_lib_err` goes
        // `out` on a quench, and a redirect is `ipv4_sk_redirect`'s).
        for kind in [4, 5] {
            let said = undelivered_frame(kind, 0, IpProtocol::Udp, 7000, THEIR_IP, 53);
            assert_eq!(Undelivered::of(&packet(&said)), None, "type {kind}");
        }
        // About an echo of ours: no ports to know a socket by.
        let said = undelivered_frame(3, 1, IpProtocol::Icmp, 7000, THEIR_IP, 53);
        assert_eq!(Undelivered::of(&packet(&said)), None);

        let good = packet(&undelivered_frame(
            3,
            3,
            IpProtocol::Udp,
            7000,
            THEIR_IP,
            53,
        ));
        assert!(Undelivered::of(&good).is_some());
        // A checksum that does not hold.
        let mut bad = good.clone();
        bad[20 + 1] ^= 1;
        assert_eq!(Undelivered::of(&bad), None);
        // Cut before the ports: the packet's own length says so, and
        // its checksum is redone so that only the length is wrong.
        let cut = icmp_frame(&undelivered_message(3, 3, &good[28..28 + 22]));
        assert_eq!(Undelivered::of(&packet(&cut)), None);
        // A later fragment of something, where the ports are not.
        let mut quoted = good[28..].to_vec();
        quoted[7] = 1;
        let later = icmp_frame(&undelivered_message(3, 3, &quoted));
        assert_eq!(Undelivered::of(&packet(&later)), None);
        // IPv4 options in what is quoted move the ports, and are read.
        let mut quoted = good[28..48].to_vec();
        quoted[0] = 0x46;
        quoted.extend_from_slice(&[1, 1, 1, 1]);
        quoted.extend_from_slice(&good[48..]);
        let with_options = icmp_frame(&undelivered_message(3, 3, &quoted));
        let said = Undelivered::of(&packet(&with_options)).unwrap();
        assert_eq!((said.local, said.port), (7000, 53));
    }

    #[test]
    fn what_this_host_says_to_itself_as_ipv6_is_read_like_what_a_router_says() {
        // The start of a datagram from fec0::7 port 5000 to fec0::77
        // port 9, as smoltcp keeps it.
        let (us, nobody) = (
            Ipv6Address::new(0xfec0, 0, 0, 0, 0, 0, 0, 7),
            Ipv6Address::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x77),
        );
        let mut quoted = [0u8; 48];
        Ipv6Repr {
            src_addr: us,
            dst_addr: nobody,
            next_header: IpProtocol::Udp,
            payload_len: 12,
            hop_limit: 64,
        }
        .emit(&mut Ipv6Packet::new_unchecked(&mut quoted[..40]));
        quoted[40..46].copy_from_slice(&[0x13, 0x88, 0, 9, 0, 12]);
        let packet = nowhere6(&quoted);
        assert_eq!(packet.len(), 96);
        // From us to us, ICMPv6, 64 hops; unreachable, the address; and
        // what was kept, behind four bytes that say nothing.
        let ip = Ipv6Packet::new_checked(&packet[..]).unwrap();
        assert_eq!((ip.src_addr(), ip.dst_addr()), (us, us));
        assert_eq!((ip.next_header(), ip.hop_limit()), (IpProtocol::Icmpv6, 64));
        assert_eq!(packet[40..42], [1, 3]);
        assert_eq!(packet[44..48], [0; 4]);
        assert_eq!(packet[48..], quoted);
        let said = Undelivered6 {
            kind: 1,
            code: 3,
            protocol: IpProtocol::Udp,
            from: us,
            local: 5000,
            to: nobody,
            port: 9,
            seq: be32(&quoted[44..48]),
            mtu: 0,
        };
        assert_eq!(Undelivered6::of(&packet), Some(said));
        // The record: where it went, then what was said.
        let mut bytes = nobody.0.to_vec();
        bytes.extend_from_slice(&[9, 0, 1, 3]);
        assert_eq!(said.bytes()[..], bytes[..]);
        assert_eq!((EV_UNDELIVERED6, UNDELIVERED6_LEN), (9, 20));
        let there = Undelivered6 {
            to: Ipv6Address::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x99),
            port: 0x1234,
            code: 4,
            ..said
        };
        assert_eq!(there.bytes()[16..], [0x34, 0x12, 1, 4]);

        // A sum that does not hold, a packet cut short, and what is not
        // IPv6 at all say nothing.
        let mut wrong = packet;
        wrong[95] ^= 1;
        assert_eq!(Undelivered6::of(&wrong), None);
        assert_eq!(Undelivered6::of(&packet[..95]), None);
        assert_eq!(Undelivered6::of(&packet[..47]), None);
        assert_eq!(Undelivered6::of(&[]), None);
        assert_eq!(Undelivered6::of(&quoted), None);
    }
}
