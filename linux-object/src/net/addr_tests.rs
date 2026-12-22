//! The arithmetic of an address: the link-local one a card is given, the
//! networks a packet is routed by, and the sentinel that is not an address
//! at all.

use super::test_card::{plug, Card};
use super::*;
use alloc::vec;
use zcore_drivers::scheme::NetScheme;
use zcore_drivers::wire::{Ipv6Address, Ipv6Cidr};

/// `240.0.0.0` is the one address the kernel hands out to mean "none
/// yet": the rest of class E is nobody's, but a card at `240.0.0.1` has an
/// address, and a packet for its network must leave by it.
#[test]
fn only_the_sentinel_itself_is_the_placeholder() {
    assert!(is_ipv4_placeholder(Ipv4Address::new(240, 0, 0, 0)));
    assert!(!is_ipv4_placeholder(Ipv4Address::new(240, 0, 0, 1)));
    assert!(!is_ipv4_placeholder(Ipv4Address::new(239, 255, 255, 255)));
    assert!(!is_ipv4_placeholder(Ipv4Address::new(0, 0, 0, 0)));
}

/// A card whose address is in class E is still no card for a packet: the
/// whole of `240.0.0.0/4` is unrouted, so the first byte decides, not the
/// sentinel alone. With `>= 240` read as `> 240` a card at `240.0.0.1`
/// would be picked for its own network and every packet on it dropped by
/// the first router that saw it.
#[test]
fn a_card_in_class_e_is_no_card_for_a_packet() {
    let plugged = plug(vec![
        Card::loopback(),
        Card::ether("eth0", [2, 0, 0, 0, 0, 1])
            .with_address(IpCidr::new(IpAddress::v4(10, 0, 0, 1), 8)),
        Card::ether("eth1", [2, 0, 0, 0, 0, 2])
            .with_address(IpCidr::new(IpAddress::v4(240, 0, 0, 1), 24)),
    ]);
    // `eth1` holds `240.0.0.2` and `eth0` does not, and the packet still
    // goes by `eth0`: the only card of the two with a network.
    assert_eq!(
        netdev_for_ipv4(Ipv4Address::new(240, 0, 0, 2))
            .unwrap()
            .ifname(),
        "eth0",
        "its own network is not a network"
    );
    // What it does have is an address, which is not the same question.
    assert!(iface_ipv4_cidr(plugged.card("eth1")).is_some());
}

/// Of two cards whose networks both hold the destination, the one with the
/// longer prefix carries it, as every routing table does: the `/24` and not
/// the `/8`.
#[test]
fn the_longest_prefix_that_holds_the_address_carries_it() {
    let _plugged = plug(vec![
        Card::loopback(),
        Card::ether("eth0", [2, 0, 0, 0, 0, 1])
            .with_address(IpCidr::new(IpAddress::v4(10, 0, 0, 1), 8)),
        Card::ether("eth1", [2, 0, 0, 0, 0, 2])
            .with_address(IpCidr::new(IpAddress::v4(10, 0, 2, 1), 24)),
    ]);
    assert_eq!(
        netdev_for_ipv4(Ipv4Address::new(10, 0, 2, 50))
            .unwrap()
            .ifname(),
        "eth1"
    );
    // One the longer prefix does not hold goes by the shorter.
    assert_eq!(
        netdev_for_ipv4(Ipv4Address::new(10, 9, 9, 9))
            .unwrap()
            .ifname(),
        "eth0"
    );
    // And the loopback carries none of it, whatever it is addressed.
    assert_eq!(
        netdev_for_ipv4(Ipv4Address::new(127, 0, 0, 1))
            .unwrap()
            .ifname(),
        "eth0",
        "a card of its own network, or any card, but never lo"
    );
}

/// A card that already has a link-local address of its own keeps it: a
/// second one is a second source address for every neighbour discovery,
/// and the one the neighbour answered may not be the one the next packet
/// goes out with.
#[test]
fn a_card_that_already_has_a_link_local_is_given_no_other() {
    let mine = Ipv6Address::new(0xfe80, 0, 0, 0, 0x0260, 0x97ff, 0xfe00, 0x0001);
    let plugged = plug(vec![Card::ether("eth0", [0x52, 0x54, 0, 1, 2, 3])
        .with_address(IpCidr::Ipv6(Ipv6Cidr::new(mine, 64)))]);
    let card = plugged.card("eth0");
    ensure_ipv6_link_local(card);
    let addresses = card.get_ip_address();
    assert_eq!(addresses.len(), 1, "no second link-local: {addresses:?}");
    assert_eq!(addresses[0], IpCidr::Ipv6(Ipv6Cidr::new(mine, 64)));
}

/// And the loopback is given none at all: `::1` is its address and a
/// link-local derived from its all-zero hardware address is not.
#[test]
fn the_loopback_is_given_no_link_local() {
    let plugged = plug(vec![Card::loopback()]);
    let card = plugged.card("lo");
    let before = card.get_ip_address().len();
    ensure_ipv6_link_local(card);
    assert_eq!(card.get_ip_address().len(), before);
}

/// A kernel buffer is capped, and the cap is a size that is allowed: a
/// buffer of exactly `MAX_KERNEL_VEC` is the largest a socket can ask for,
/// and the one past it is the first refusal.
#[test]
fn the_largest_kernel_buffer_is_the_cap_itself() {
    assert_eq!(
        kernel_vec_zeroed(MAX_KERNEL_VEC).map(|v| v.len()),
        Ok(MAX_KERNEL_VEC)
    );
    assert_eq!(
        kernel_vec_zeroed(MAX_KERNEL_VEC + 1).err(),
        Some(LxError::ENOMEM)
    );
    assert_eq!(kernel_vec_zeroed(8).unwrap(), alloc::vec![0u8; 8], "zeroed");
}
