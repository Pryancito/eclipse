//! What a packet between two programs of this machine looks like to an
//! `AF_PACKET` socket, and what `lo` counts for it.

use super::packet::PacketSocketState;
use super::*;
use crate::fs::FileLike;
use crate::fs::OpenFlags;
use alloc::{sync::Arc, vec, vec::Vec};

/// `ETH_P_ALL`: a socket that hears every frame, whatever its protocol.
const ETH_P_ALL: u16 = 0x0003;

/// A tap that hears the loopback, and what it heard.
struct Tap(Arc<PacketSocketState>);

impl Tap {
    fn on() -> Self {
        let socket = PacketSocketState::new(SocketType::SOCK_RAW, ETH_P_ALL).unwrap();
        FileLike::set_flags(&*socket, OpenFlags::RDWR | OpenFlags::NON_BLOCK).unwrap();
        Self(socket)
    }

    /// Every frame it has heard so far, longest read first so that none is
    /// cut short.
    async fn heard(&self) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        loop {
            let mut buf = [0u8; 256];
            match Socket::read(&*self.0, &mut buf).await.0 {
                Ok(n) => frames.push(buf[..n].to_vec()),
                Err(_) => return frames,
            }
        }
    }
}

/// The protocol of an IP packet is read where each version says it: byte 9
/// of an IPv4 header, byte 6 of an IPv6 one. Read at the other's offset it
/// is some other field entirely --- in IPv4 byte 6 is the fragment flags,
/// so a fragmented TCP segment would read as a protocol the kernel has
/// never heard of.
#[test]
fn the_transport_protocol_is_read_where_each_version_puts_it() {
    let mut v4 = [0u8; 20];
    v4[0] = 0x45;
    v4[6] = 17;
    v4[9] = 6;
    assert_eq!(ip_transport_protocol(&v4), Some(6), "IPv4: byte 9");

    let mut v6 = [0u8; 40];
    v6[0] = 0x60;
    v6[6] = 17;
    v6[9] = 6;
    assert_eq!(ip_transport_protocol(&v6), Some(17), "IPv6: byte 6");

    // The version is the HIGH nibble. An IPv4 header whose length is 6
    // words reads as `0x46`, and the low nibble says nothing about it.
    let mut long_v4 = [0u8; 24];
    long_v4[0] = 0x46;
    long_v4[9] = 6;
    assert_eq!(ip_transport_protocol(&long_v4), Some(6));

    // Nothing else is known: an IPv6 extension header is "assume anything".
    assert_eq!(ip_transport_protocol(&[0x00]), None);
    assert_eq!(ip_transport_protocol(&[]), None);
    // And neither version's field is there in a header cut short.
    assert_eq!(ip_transport_protocol(&[0x45; 9]), None);
    assert_eq!(ip_transport_protocol(&[0x60; 6]), None);
}

/// A packet of this machine to itself goes up as an Ethernet frame with
/// the ethertype of its version in the two bytes before the packet, in the
/// order of the wire, and every byte of the packet after it.
#[async_std::test]
async fn an_ip_packet_goes_up_as_a_frame_of_its_own_version() {
    let _lock = crate::net::NET_TEST_LOCK.lock();
    let tap = Tap::on();

    let mut v4 = vec![0u8; 28];
    v4[0] = 0x45;
    v4[9] = 1; // ICMP, which an `AF_PACKET` socket is not the only reader of
    v4[20..28].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    loopback_tx_handler(&v4);

    let mut v6 = vec![0u8; 48];
    v6[0] = 0x60;
    v6[6] = 58; // ICMPv6
    loopback_tx_handler(&v6);

    let heard = tap.heard().await;
    assert_eq!(heard.len(), 2, "both went up");
    assert_eq!(heard[0].len(), 14 + v4.len(), "a 14 byte ethernet header");
    assert_eq!(&heard[0][12..14], &[0x08, 0x00], "IPv4, big endian");
    assert_eq!(&heard[0][14..], &v4[..], "every byte of the packet");
    assert_eq!(&heard[1][12..14], &[0x86, 0xdd], "IPv6, big endian");
    assert_eq!(&heard[1][14..], &v6[..]);
}

/// A packet with no first byte says no version, and `lo` carries IPv4:
/// a frame of IPv6 would be parsed as one by everything that reads it.
#[async_std::test]
async fn a_packet_that_says_no_version_goes_up_as_ipv4() {
    let _lock = crate::net::NET_TEST_LOCK.lock();
    let tap = Tap::on();
    loopback_tx_handler(&[]);
    let heard = tap.heard().await;
    assert_eq!(heard.len(), 1);
    assert_eq!(&heard[0][12..14], &[0x08, 0x00]);
    assert_eq!(heard[0].len(), 14);
}

/// A segment or a datagram of the loopback is built only for a socket that
/// listens for it --- that is the saving --- but it IS built for one: with
/// a tap on, `tcpdump -i lo` sees the connections of this machine, which
/// is the whole of what it is for.
#[async_std::test]
async fn a_loopback_segment_is_built_for_a_tap_that_listens_for_it() {
    let _lock = crate::net::NET_TEST_LOCK.lock();
    let tap = Tap::on();
    let mut tcp = vec![0u8; 40];
    tcp[0] = 0x45;
    tcp[9] = 6;
    loopback_tx_handler(&tcp);

    let mut udp = vec![0u8; 28];
    udp[0] = 0x45;
    udp[9] = 17;
    loopback_tx_handler(&udp);

    assert_eq!(tap.heard().await.len(), 2, "TCP and UDP reach a tap");
}

/// What `lo` is told a local packet weighed: the bytes written plus the
/// headers the two programs never built. The constants are those headers,
/// and they are the wire's: an IPv4 header is twenty bytes (its source
/// address is at 12 and is four bytes), an IPv6 one is forty (its
/// destination address is at 24 and is sixteen), a TCP header with no
/// options is twenty (its urgent pointer is at 18) and a UDP one is eight
/// (its checksum is at 6).
#[test]
fn the_headers_a_local_packet_never_had_are_the_wires_own() {
    const IPV4: usize = 12 + 4;
    const IPV6: usize = 24 + 16;
    const TCP: usize = 18 + 2;
    const UDP: usize = 6 + 2;
    assert_eq!(LO_TCP_HEADERS, IPV4 + 4 + TCP, "IPv4 and TCP");
    assert_eq!(LO_UDP_HEADERS, IPV4 + 4 + UDP, "IPv4 and UDP");
    assert_eq!(LO_UDP6_HEADERS, IPV6 + UDP, "IPv6 and UDP");
    assert_eq!(LO_ICMP_HEADERS, IPV4 + 4, "IPv4 alone: ICMP's is the data");
    assert_eq!(LO_ICMP6_HEADERS, IPV6, "IPv6 alone");
}

/// And what it counts is the two together: a count of the payload alone
/// would say less than the link ever carried.
#[test]
fn a_local_packet_is_counted_with_its_headers() {
    let before = zcore_drivers::net::loopback::local_counted();
    count_on_lo(100, LO_TCP_HEADERS);
    let after = zcore_drivers::net::loopback::local_counted();
    assert_eq!(after.0 - before.0, 1, "one packet");
    assert_eq!(after.1 - before.1, (100 + LO_TCP_HEADERS) as u64);
}
