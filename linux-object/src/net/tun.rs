//! `/dev/net/tun`: TUN and TAP interfaces, whose wire is a program.
//!
//! A program opens `/dev/net/tun` and makes an interface with `TUNSETIFF`
//! (`tunN` or `tapN`, or the name it gives): what the machine sends by that
//! interface is what the program reads, and what the program writes is what
//! arrived by it. A TAP interface carries Ethernet frames; a TUN interface
//! carries IP packets and has no link layer at all.
//!
//! The interface is the kernel's, like every interface of the machine: its
//! name, its index, its flags, its MTU and its hardware address are kept
//! here ([`TunCard`]), and it is in the kernel's list from `TUNSETIFF` until
//! it is gone, so `ip link`, `SIOCGIFINDEX` and netlink see it at once. Its
//! traffic is the network stack's, which runs as a process
//! (`tools/eclipse-netstack`): a TUN or TAP card is lent to that stack as the
//! cards the kernel drives are (`zcore_drivers::net::lent`), when it comes up,
//! and the kernel tells the stack there is a card to borrow (`CARDS`,
//! [`crate::net::user_stack::cards_arrived`]). The stack speaks Ethernet
//! to every card, so to a TUN card too: what it sends is stripped of its
//! Ethernet header before the program reads it, what the program writes is
//! given one, and the stack's questions for a neighbour's hardware address
//! on such a card (ARP, IPv6 neighbour solicitations) are answered here, for
//! any address, with a made-up one ([`PEER_MAC`]): a TUN link has nobody on it
//! but the program, which takes whatever is sent.
//!
//! The addresses and routes of the interface are the stack's once it has
//! the card, which says it back like any other (`CARD`, `MORE`, `SIX`): the
//! kernel gives that word to this card ([`NetScheme::adopt`]) instead of
//! showing a second interface for it, and asks the stack what the
//! interface is asked to change. Before, what is set is kept here and told
//! to the stack when it has the card.
//!
//! An interface lasts as long as a file is attached to it, or while it is
//! persistent (`TUNSETPERSIST`) until `ip link del` takes it away. One file
//! per interface: a second attach is `EBUSY` (no `IFF_MULTI_QUEUE`).
//!
//! What this does not do: several queues, a socket filter (`TUNSETTXFILTER`,
//! `TUNATTACHFILTER`), offloads (`TUNSETOFFLOAD` is taken and changes
//! nothing; a `virtio_net_hdr` is read past and written as all zero), and a
//! TUN or TAP card on a machine whose network has no stack process (one
//! with no card at all) carries nothing.

use crate::error::{LxError, LxResult};
use crate::fs::{FileLike, OpenFlags, PollEvents, PollStatus};
use crate::sync::{Event, EventBus};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use async_trait::async_trait;
use core::convert::TryInto;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use kernel_hal::user::{UserInPtr, UserOutPtr};
use lock::Mutex;
use zcore_drivers::net::lent::{FrameTaker, Lent};
use zcore_drivers::scheme::{NeighbourInfo, NetScheme, NetStats, RouteInfo, Scheme};
use zcore_drivers::wire::{EthernetAddress, IpAddress, IpCidr, Ipv4Cidr};
use zcore_drivers::{DeviceError, DeviceResult};
use zircon_object::object::*;

/// `TUNSETIFF`: make an interface, or attach to one.
pub const TUNSETIFF: u32 = 0x4004_54ca;
/// `TUNSETNOCSUM`, taken and ignored as Linux does.
pub const TUNSETNOCSUM: u32 = 0x4004_54c8;
/// `TUNSETDEBUG`.
pub const TUNSETDEBUG: u32 = 0x4004_54c9;
/// `TUNSETPERSIST`: whether the interface outlives its file.
pub const TUNSETPERSIST: u32 = 0x4004_54cb;
/// `TUNSETOWNER`.
pub const TUNSETOWNER: u32 = 0x4004_54cc;
/// `TUNSETLINK`: the `ARPHRD_*` of the interface.
pub const TUNSETLINK: u32 = 0x4004_54cd;
/// `TUNSETGROUP`.
pub const TUNSETGROUP: u32 = 0x4004_54ce;
/// `TUNGETFEATURES`.
pub const TUNGETFEATURES: u32 = 0x8004_54cf;
/// `TUNSETOFFLOAD`.
pub const TUNSETOFFLOAD: u32 = 0x4004_54d0;
/// `TUNSETTXFILTER`.
pub const TUNSETTXFILTER: u32 = 0x4004_54d1;
/// `TUNGETIFF`: the interface the file is attached to.
pub const TUNGETIFF: u32 = 0x8004_54d2;
/// `TUNGETSNDBUF`.
pub const TUNGETSNDBUF: u32 = 0x8004_54d3;
/// `TUNSETSNDBUF`.
pub const TUNSETSNDBUF: u32 = 0x4004_54d4;
/// `TUNGETVNETHDRSZ`.
pub const TUNGETVNETHDRSZ: u32 = 0x8004_54d7;
/// `TUNSETVNETHDRSZ`.
pub const TUNSETVNETHDRSZ: u32 = 0x4004_54d8;
/// `TUNSETQUEUE`.
pub const TUNSETQUEUE: u32 = 0x4004_54d9;
/// `TUNSETIFINDEX`.
pub const TUNSETIFINDEX: u32 = 0x4004_54da;
/// `TUNSETVNETLE`, `TUNGETVNETLE`, `TUNSETVNETBE`, `TUNGETVNETBE`.
pub const TUNSETVNETLE: u32 = 0x4004_54dc;
pub const TUNGETVNETLE: u32 = 0x8004_54dd;
pub const TUNSETVNETBE: u32 = 0x4004_54de;
pub const TUNGETVNETBE: u32 = 0x8004_54df;
/// `TUNGETDEVNETNS`.
pub const TUNGETDEVNETNS: u32 = 0x54e3;

pub const IFF_TUN: u16 = 0x0001;
pub const IFF_TAP: u16 = 0x0002;
pub const IFF_NAPI: u16 = 0x0010;
pub const IFF_NAPI_FRAGS: u16 = 0x0020;
pub const IFF_NO_CARRIER: u16 = 0x0040;
pub const IFF_NO_PI: u16 = 0x1000;
/// What `TUNGETIFF` says of a file with no socket filter: the same bit as
/// [`IFF_NO_PI`], as in Linux.
pub const IFF_NOFILTER: u16 = 0x1000;
pub const IFF_ONE_QUEUE: u16 = 0x2000;
pub const IFF_VNET_HDR: u16 = 0x4000;
pub const IFF_TUN_EXCL: u16 = 0x8000;
pub const IFF_MULTI_QUEUE: u16 = 0x0100;
pub const IFF_ATTACH_QUEUE: u16 = 0x0200;
pub const IFF_DETACH_QUEUE: u16 = 0x0400;
pub const IFF_PERSIST: u16 = 0x0800;

/// The flags a file asks for that are the interface's (`TUN_FEATURES`).
const TUN_FEATURES: u16 =
    IFF_NO_PI | IFF_ONE_QUEUE | IFF_VNET_HDR | IFF_MULTI_QUEUE | IFF_NAPI | IFF_NAPI_FRAGS;

/// `struct tun_pi`'s flag of a packet cut short to fit the read.
pub const TUN_PKT_STRIP: u16 = 0x0001;

/// The hardware address the program is taken to have on a TUN link: what
/// the stack's questions for any neighbour there are answered with.
pub const PEER_MAC: [u8; 6] = [0x02, 0x00, 0x5e, 0x00, 0x53, 0x01];

/// The MTU a new interface has (`ETH_DATA_LEN`).
const DEFAULT_MTU: usize = 1500;
/// The smallest MTU an interface may be given (`ETH_MIN_MTU` is 68 for IP).
const MIN_MTU: usize = 68;
/// The largest: `MAX_MTU` of tun.c, less the Ethernet header for TAP.
fn max_mtu(tap: bool) -> usize {
    if tap {
        65535 - 14
    } else {
        65535
    }
}

/// How many packets wait for the program before the next is dropped
/// (`tx_queue_len` of a TUN device).
const QUEUE_MAX: usize = 500;

/// `sizeof(struct virtio_net_hdr)`, what `TUNSETVNETHDRSZ` starts at.
const VNET_HDR_DEFAULT: usize = 10;

/// `ETH_P_IP`, `ETH_P_IPV6`, `ETH_P_ARP`.
const ETH_P_IP: u16 = 0x0800;
const ETH_P_IPV6: u16 = 0x86dd;
const ETH_P_ARP: u16 = 0x0806;

/// The made interfaces, while they last.
static TUNS: Mutex<Vec<Arc<TunCard>>> = Mutex::new(Vec::new());

/// A TUN or TAP interface.
pub struct TunCard {
    name: String,
    tap: bool,
    /// `TUN_FEATURES` the last attach asked for, and `IFF_PERSIST`.
    flags: AtomicU32,
    mac: Mutex<[u8; 6]>,
    mtu: AtomicUsize,
    up: AtomicBool,
    /// Gone from the machine (`ip link del`, or the last file closed).
    gone: AtomicBool,
    /// The file attached, when one is.
    attached: Mutex<Weak<TunFile>>,
    /// What the machine sent, for the program to read: whole packets as the
    /// program reads them, without the `tun_pi` and the `virtio_net_hdr`.
    queue: Mutex<VecDeque<Vec<u8>>>,
    eventbus: Arc<Mutex<EventBus>>,
    lent: Lent,
    /// Whether the stack was told of the card since it came up.
    offered: AtomicBool,
    /// The card the stack says this one is, once it has it.
    said: Mutex<Option<Arc<dyn NetScheme>>>,
    /// What was set before the stack had the card.
    addresses: Mutex<Vec<IpCidr>>,
    routes: Mutex<Vec<RouteInfo>>,
    vnet_hdr_sz: AtomicUsize,
    stats: Mutex<NetStats>,
    owner: AtomicU32,
    group: AtomicU32,
}

impl TunCard {
    fn new(name: String, tap: bool) -> Arc<Self> {
        Arc::new(TunCard {
            name,
            tap,
            flags: AtomicU32::new(0),
            mac: Mutex::new(random_mac()),
            mtu: AtomicUsize::new(DEFAULT_MTU),
            up: AtomicBool::new(false),
            gone: AtomicBool::new(false),
            attached: Mutex::new(Weak::new()),
            queue: Mutex::new(VecDeque::new()),
            eventbus: EventBus::new(),
            lent: Lent::default(),
            offered: AtomicBool::new(false),
            said: Mutex::new(None),
            addresses: Mutex::new(Vec::new()),
            routes: Mutex::new(Vec::new()),
            vnet_hdr_sz: AtomicUsize::new(VNET_HDR_DEFAULT),
            stats: Mutex::new(NetStats::default()),
            owner: AtomicU32::new(u32::MAX),
            group: AtomicU32::new(u32::MAX),
        })
    }

    fn flags(&self) -> u16 {
        self.flags.load(Ordering::Acquire) as u16
    }

    fn persistent(&self) -> bool {
        self.flags() & IFF_PERSIST != 0
    }

    /// The interface's index, as Linux numbers them: 0 once it is gone.
    fn ifindex(&self) -> u32 {
        kernel_hal::net::get_net_device()
            .iter()
            .position(|interface| interface.get_ifname() == self.name)
            .map_or(0, |at| at as u32 + 1)
    }

    /// The uevents of the interface and its two queues (`register_netdevice`
    /// and `unregister_netdevice`: the device first and its queues after
    /// it on the way in, the other way round on the way out).
    fn uevents(&self, action: &str) {
        use crate::net::uevent::{broadcast, Uevent};
        let dev = alloc::format!("/devices/virtual/net/{}", self.name);
        let index = alloc::format!("{}", self.ifindex());
        let net = |action| {
            let props = [
                ("INTERFACE", self.name.as_str()),
                ("IFINDEX", index.as_str()),
            ];
            broadcast(&Uevent {
                action,
                devpath: &dev,
                props: &[("SUBSYSTEM", "net"), props[0], props[1]],
            });
        };
        let queues = |action| {
            for q in ["rx-0", "tx-0"] {
                let path = alloc::format!("{}/queues/{}", dev, q);
                broadcast(&Uevent {
                    action,
                    devpath: &path,
                    props: &[("SUBSYSTEM", "queues")],
                });
            }
        };
        if action == "add" {
            net(action);
            queues(action);
        } else {
            queues(action);
            net(action);
        }
    }

    fn said(&self) -> Option<Arc<dyn NetScheme>> {
        self.said.lock().clone()
    }

    /// Take the interface away: from the machine, from the stack, and from
    /// the file attached to it.
    fn take_away(self: &Arc<Self>) {
        if self.gone.swap(true, Ordering::AcqRel) {
            return;
        }
        TUNS.lock().retain(|tun| !Arc::ptr_eq(tun, self));
        self.uevents("remove");
        let me: Arc<dyn NetScheme> = self.clone();
        let _ = kernel_hal::drivers::hotplug::remove(&zcore_drivers::Device::Net(me));
        // The stack's loan ends: its turns on the card say so, the one
        // that sleeps woken to see it.
        if let Some(taker) = self.lent.taker() {
            taker.interrupted();
        }
        let _ = self.lent.set(None);
        *self.said.lock() = None;
        self.queue.lock().clear();
        self.eventbus.lock().set(Event::READABLE | Event::ERROR);
        info!("tun: {} is gone", self.name);
    }

    /// What a file asks for on attach becomes the interface's.
    fn take_features(&self, asked: u16) {
        let kept = self.flags() & !TUN_FEATURES;
        self.flags
            .store(u32::from(kept | (asked & TUN_FEATURES)), Ordering::Release);
    }

    /// Tell the stack there is a card to borrow, once per time it comes up.
    fn offer(&self) {
        if self.up.load(Ordering::Acquire) && !self.offered.swap(true, Ordering::AcqRel) {
            crate::net::user_stack::cards_arrived();
        }
    }

    /// A frame for the stack, as if it had arrived on the wire: a GRO
    /// packet of segments of `gso` bytes each, or an ordinary one (0).
    fn to_stack(&self, frame: Vec<u8>, gso: u16) {
        {
            let mut stats = self.stats.lock();
            stats.rx_packets += 1;
            stats.rx_bytes += frame.len() as u64;
        }
        match self.lent.taker() {
            Some(taker) => {
                taker.take_gro(frame, gso);
                taker.done();
            }
            None => self.stats.lock().rx_dropped += 1,
        }
    }

    /// An answer for the stack, from inside its own turn (it is sending):
    /// given after, from a task of its own.
    fn answer(&self, frame: Vec<u8>) {
        let Some(taker) = self.lent.taker() else {
            return;
        };
        kernel_hal::thread::spawn(async move {
            taker.take(frame);
            taker.done();
        });
    }

    /// A packet for the program, as it reads it (no `tun_pi`).
    fn to_program(&self, packet: Vec<u8>) {
        if self.attached.lock().upgrade().is_none() {
            self.stats.lock().tx_dropped += 1;
            return;
        }
        let mut queue = self.queue.lock();
        if queue.len() >= QUEUE_MAX {
            drop(queue);
            self.stats.lock().tx_dropped += 1;
            return;
        }
        {
            let mut stats = self.stats.lock();
            stats.tx_packets += 1;
            stats.tx_bytes += packet.len() as u64;
        }
        queue.push_back(packet);
        drop(queue);
        self.eventbus.lock().set(Event::READABLE);
    }

    /// The answer a TUN link gives the stack's ARP request `frame`.
    fn arp_answer(&self, frame: &[u8]) -> Option<Vec<u8>> {
        let arp = frame.get(14..42)?;
        // Ethernet, IPv4, 6 and 4, a request.
        if arp[0..8] != [0, 1, 8, 0, 6, 4, 0, 1] {
            return None;
        }
        let (sha, spa, tpa) = (&arp[8..14], &arp[14..18], &arp[24..28]);
        if tpa == spa {
            // Gratuitous: nobody answers it.
            return None;
        }
        let mut reply = Vec::with_capacity(42);
        reply.extend_from_slice(sha);
        reply.extend_from_slice(&PEER_MAC);
        reply.extend_from_slice(&ETH_P_ARP.to_be_bytes());
        reply.extend_from_slice(&[0, 1, 8, 0, 6, 4, 0, 2]);
        reply.extend_from_slice(&PEER_MAC);
        reply.extend_from_slice(tpa);
        reply.extend_from_slice(sha);
        reply.extend_from_slice(spa);
        Some(reply)
    }

    /// The answer a TUN link gives the stack's neighbour solicitation
    /// `frame` (ICMPv6 135): an advertisement of the target at
    /// [`PEER_MAC`].
    fn nd_answer(&self, frame: &[u8]) -> Option<Vec<u8>> {
        let ip = frame.get(14..)?;
        if ip.len() < 40 + 24 || ip[0] >> 4 != 6 || ip[6] != 58 || ip[40] != 135 {
            return None;
        }
        let src: [u8; 16] = ip[8..24].try_into().ok()?;
        let target: [u8; 16] = ip[48..64].try_into().ok()?;
        // DAD (from ::) asks whether anybody has the address: nobody does.
        if src == [0; 16] {
            return None;
        }
        let our_mac = &frame[6..12];
        let mut icmp = Vec::with_capacity(32);
        icmp.extend_from_slice(&[136, 0, 0, 0]);
        // Solicited and override.
        icmp.extend_from_slice(&[0x60, 0, 0, 0]);
        icmp.extend_from_slice(&target);
        // Target link-layer address.
        icmp.extend_from_slice(&[2, 1]);
        icmp.extend_from_slice(&PEER_MAC);
        let sum = icmp6_checksum(&target, &src, &icmp);
        icmp[2..4].copy_from_slice(&sum.to_be_bytes());
        let mut reply = Vec::with_capacity(14 + 40 + icmp.len());
        reply.extend_from_slice(our_mac);
        reply.extend_from_slice(&PEER_MAC);
        reply.extend_from_slice(&ETH_P_IPV6.to_be_bytes());
        reply.extend_from_slice(&[0x60, 0, 0, 0]);
        reply.extend_from_slice(&(icmp.len() as u16).to_be_bytes());
        reply.extend_from_slice(&[58, 255]);
        reply.extend_from_slice(&target);
        reply.extend_from_slice(&src);
        reply.extend_from_slice(&icmp);
        Some(reply)
    }
}

/// The checksum of an ICMPv6 message `body` from `src` to `dst`.
fn icmp6_checksum(src: &[u8; 16], dst: &[u8; 16], body: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut add = |bytes: &[u8]| {
        for pair in bytes.chunks(2) {
            let word = u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)]);
            sum += u32::from(word);
        }
    };
    add(src);
    add(dst);
    add(&(body.len() as u32).to_be_bytes());
    add(&[0, 0, 0, 58]);
    add(body);
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// A locally administered unicast address, different each time.
fn random_mac() -> [u8; 6] {
    let mut mac = [0u8; 6];
    kernel_hal::rand::fill_random(&mut mac);
    mac[0] = (mac[0] & 0xfe) | 0x02;
    mac
}

impl Scheme for TunCard {
    fn name(&self) -> &str {
        "tun"
    }
}

impl NetScheme for TunCard {
    fn recv(&self, _buf: &mut [u8]) -> DeviceResult<usize> {
        Err(DeviceError::NotReady)
    }

    /// A frame the stack sends by this interface.
    fn send(&self, frame: &[u8]) -> DeviceResult<usize> {
        if self.gone.load(Ordering::Acquire) {
            return Err(DeviceError::NotReady);
        }
        if !self.up.load(Ordering::Acquire) {
            self.stats.lock().tx_dropped += 1;
            return Ok(frame.len());
        }
        let on = self.ifindex();
        if self.tap {
            crate::net::packet::deliver_frame(
                frame,
                crate::net::packet::FrameMeta::ethernet(on, crate::net::packet::PACKET_OUTGOING),
            );
            self.to_program(frame.to_vec());
            return Ok(frame.len());
        }
        if frame.len() < 14 {
            return Err(DeviceError::InvalidParam);
        }
        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        match ethertype {
            ETH_P_ARP => {
                if let Some(reply) = self.arp_answer(frame) {
                    self.answer(reply);
                }
            }
            ETH_P_IP | ETH_P_IPV6 => {
                if let Some(reply) = self.nd_answer(frame) {
                    self.answer(reply);
                    return Ok(frame.len());
                }
                let packet = &frame[14..];
                crate::net::packet::deliver_ip_packet(packet, on, true);
                self.to_program(packet.to_vec());
            }
            _ => self.stats.lock().tx_dropped += 1,
        }
        Ok(frame.len())
    }

    fn lend(&self, taker: Option<Arc<dyn FrameTaker>>) -> DeviceResult {
        if self.gone.load(Ordering::Acquire) && taker.is_some() {
            return Err(DeviceError::NotReady);
        }
        let lending = taker.is_some();
        self.lent.set(taker)?;
        if !lending {
            *self.said.lock() = None;
            self.offered.store(false, Ordering::Release);
            // Taken back: offered again, to the next stack, if it is up.
            self.offer();
        }
        Ok(())
    }

    fn can_lend(&self) -> bool {
        true
    }

    fn is_virtual(&self) -> bool {
        true
    }

    fn adopt(&self, said: Option<Arc<dyn NetScheme>>) {
        if let Some(card) = &said {
            // What was set before is the stack's to have now.
            for address in self.addresses.lock().iter() {
                match address {
                    IpCidr::Ipv4(v4) if card.get_ip_address().is_empty() => {
                        let _ = card.set_ipv4_address(*v4);
                    }
                    other => {
                        let _ = card.add_ip_address(*other);
                    }
                }
            }
            for route in self.routes.lock().iter() {
                let _ = card.add_route(route.dst, route.gateway);
            }
            let mtu = self.get_mtu();
            if mtu != DEFAULT_MTU {
                let _ = card.set_mtu(mtu);
            }
        }
        *self.said.lock() = said;
    }

    fn get_mac(&self) -> EthernetAddress {
        EthernetAddress(*self.mac.lock())
    }

    fn ifname(&self) -> &str {
        &self.name
    }

    fn is_loopback(&self) -> bool {
        false
    }

    fn get_ifname(&self) -> String {
        self.name.clone()
    }

    fn get_ip_address(&self) -> Vec<IpCidr> {
        match self.said() {
            Some(card) => card.get_ip_address(),
            None => self.addresses.lock().clone(),
        }
    }

    fn set_ipv4_address(&self, cidr: Ipv4Cidr) -> DeviceResult {
        if let Some(card) = self.said() {
            return card.set_ipv4_address(cidr);
        }
        // The primary: first, with the others kept.
        let mut addresses = self.addresses.lock();
        addresses.retain(|a| *a != IpCidr::Ipv4(cidr));
        addresses.insert(0, IpCidr::Ipv4(cidr));
        Ok(())
    }

    fn add_ip_address(&self, cidr: IpCidr) -> DeviceResult {
        if let Some(card) = self.said() {
            let has_v4 = card
                .get_ip_address()
                .iter()
                .any(|a| matches!(a, IpCidr::Ipv4(_)));
            return match cidr {
                IpCidr::Ipv4(v4) if !has_v4 => card.set_ipv4_address(v4),
                _ => card.add_ip_address(cidr),
            };
        }
        let mut addresses = self.addresses.lock();
        if addresses.contains(&cidr) {
            return Err(DeviceError::AlreadyExists);
        }
        addresses.push(cidr);
        Ok(())
    }

    fn remove_ip_address(&self, cidr: IpCidr) -> DeviceResult {
        if let Some(card) = self.said() {
            return card.remove_ip_address(cidr);
        }
        let mut addresses = self.addresses.lock();
        let before = addresses.len();
        addresses.retain(|a| *a != cidr);
        if addresses.len() == before {
            return Err(DeviceError::InvalidParam);
        }
        Ok(())
    }

    fn set_queue(&self, queue: zcore_drivers::scheme::Queue) -> DeviceResult {
        match self.said() {
            Some(card) => card.set_queue(queue),
            None => Err(DeviceError::NotReady),
        }
    }

    fn set_route_metrics(
        &self,
        dst: IpCidr,
        metrics: zcore_drivers::scheme::RouteMetrics,
    ) -> DeviceResult {
        match self.said() {
            Some(card) => card.set_route_metrics(dst, metrics),
            None => Err(DeviceError::NotReady),
        }
    }

    fn add_route(&self, cidr: IpCidr, gateway: Option<IpAddress>) -> DeviceResult {
        // A TUN interface is a line to one machine with no link layer:
        // what goes through a gateway there goes to the line, whoever the
        // gateway is (`ip route add X via OURS dev tun0` is packetdrill's).
        let gateway = gateway.filter(|_| self.tap);
        if let Some(card) = self.said() {
            return card.add_route(cidr, gateway);
        }
        self.routes.lock().push(RouteInfo { dst: cidr, gateway });
        Ok(())
    }

    fn del_route(&self, cidr: IpCidr, gateway: Option<IpAddress>) -> DeviceResult {
        let gateway = gateway.filter(|_| self.tap);
        if let Some(card) = self.said() {
            return card.del_route(cidr, gateway);
        }
        let mut routes = self.routes.lock();
        let before = routes.len();
        routes.retain(|r| r.dst != cidr);
        if routes.len() == before {
            return Err(DeviceError::InvalidParam);
        }
        Ok(())
    }

    fn get_routes(&self) -> Vec<RouteInfo> {
        match self.said() {
            Some(card) => card.get_routes(),
            None => {
                // The networks of its addresses, and what was set.
                let mut routes: Vec<RouteInfo> = self
                    .addresses
                    .lock()
                    .iter()
                    .map(|a| RouteInfo {
                        dst: network_of(*a),
                        gateway: None,
                    })
                    .collect();
                routes.extend(self.routes.lock().iter().cloned());
                routes
            }
        }
    }

    fn get_neighbours(&self) -> Vec<NeighbourInfo> {
        self.said()
            .map_or_else(Vec::new, |card| card.get_neighbours())
    }

    fn set_neighbour(&self, address: IpAddress, hardware: Option<[u8; 6]>) -> DeviceResult {
        match self.said() {
            Some(card) => card.set_neighbour(address, hardware),
            None => Err(DeviceError::NotSupported),
        }
    }

    fn get_stats(&self) -> NetStats {
        self.stats.lock().clone()
    }

    fn get_mtu(&self) -> usize {
        self.mtu.load(Ordering::Relaxed)
    }

    fn set_mtu(&self, mtu: usize) -> DeviceResult {
        if !(MIN_MTU..=max_mtu(self.tap)).contains(&mtu) {
            return Err(DeviceError::InvalidParam);
        }
        self.mtu.store(mtu, Ordering::Relaxed);
        // The stack that has the card sends and takes packets that long.
        if let Some(card) = self.said() {
            let _ = card.set_mtu(mtu);
        }
        Ok(())
    }

    fn set_mac(&self, mac: [u8; 6]) -> DeviceResult {
        if !self.tap {
            return Err(DeviceError::NotSupported);
        }
        if mac[0] & 1 != 0 || mac == [0; 6] {
            return Err(DeviceError::InvalidParam);
        }
        *self.mac.lock() = mac;
        Ok(())
    }

    fn poll(&self) -> DeviceResult {
        Ok(())
    }

    fn is_up(&self) -> bool {
        self.up.load(Ordering::Acquire)
    }

    fn set_up(&self, up: bool) -> DeviceResult {
        self.up.store(up, Ordering::Release);
        if up {
            self.offer();
        }
        Ok(())
    }

    fn link_carrier_up(&self) -> bool {
        self.attached.lock().upgrade().is_some()
    }

    fn hw_type(&self) -> u16 {
        if self.tap {
            1
        } else {
            crate::net::packet::ARPHRD_NONE
        }
    }

    fn delete(&self) -> DeviceResult {
        let me = TUNS
            .lock()
            .iter()
            .find(|tun| core::ptr::eq(Arc::as_ptr(tun), self))
            .cloned();
        if let Some(me) = me {
            me.take_away();
        }
        Ok(())
    }
}

/// The network `address` is on, as a route says it.
fn network_of(address: IpCidr) -> IpCidr {
    match address {
        IpCidr::Ipv4(v4) => IpCidr::Ipv4(v4.network()),
        IpCidr::Ipv6(v6) => IpCidr::Ipv6(v6.network()),
        other => other,
    }
}

/// The longest a program waits for the stack to take an interface it
/// brought up ([`settle`]).
const SETTLE_MAX: core::time::Duration = core::time::Duration::from_secs(2);

/// Wait, a while at most, until the stack has every TUN or TAP interface
/// that is up: on Linux an interface that is up carries at once, and its
/// addresses are the machine's as soon as they are set. Nothing to wait
/// for (no such interface, or no stack process) costs a look at a list.
pub async fn settle() {
    let pending = || {
        crate::net::user_stack::serves()
            && TUNS.lock().iter().any(|card| {
                card.up.load(Ordering::Acquire)
                    && card.offered.load(Ordering::Acquire)
                    && !card.gone.load(Ordering::Acquire)
                    && card.said.lock().is_none()
            })
    };
    if !pending() {
        return;
    }
    let until = kernel_hal::timer::timer_now() + SETTLE_MAX;
    while pending() && kernel_hal::timer::timer_now() < until {
        kernel_hal::thread::sleep_until(
            kernel_hal::timer::timer_now() + core::time::Duration::from_millis(2),
        )
        .await;
    }
}

/// The interface called `name`, if it is a TUN or TAP one.
pub fn tun_named(name: &str) -> Option<Arc<TunCard>> {
    TUNS.lock().iter().find(|tun| tun.name == name).cloned()
}

/// The first free name of `pattern` (`tun%d`, `tap%d`, or one of the
/// caller's with `%d` in it).
fn free_name(pattern: &str) -> LxResult<String> {
    let taken: Vec<String> = kernel_hal::net::get_net_device()
        .iter()
        .map(|i| i.get_ifname())
        .collect();
    let (head, tail) = pattern.split_once("%d").ok_or(LxError::EINVAL)?;
    for n in 0..1024 {
        let name = alloc::format!("{head}{n}{tail}");
        if name.len() < 16 && !taken.contains(&name) {
            return Ok(name);
        }
    }
    Err(LxError::ENFILE)
}

/// An open file of `/dev/net/tun`.
pub struct TunFile {
    base: KObjectBase,
    me: Weak<TunFile>,
    flags: Mutex<OpenFlags>,
    card: Mutex<Option<Arc<TunCard>>>,
    sndbuf: AtomicU32,
}

impl_kobject!(TunFile);

impl TunFile {
    pub fn new(flags: OpenFlags) -> Arc<Self> {
        Arc::new_cyclic(|me| TunFile {
            base: KObjectBase::new(),
            me: me.clone(),
            flags: Mutex::new(flags),
            card: Mutex::new(None),
            sndbuf: AtomicU32::new(i32::MAX as u32),
        })
    }

    fn card(&self) -> Option<Arc<TunCard>> {
        let card = self.card.lock().clone()?;
        (!card.gone.load(Ordering::Acquire)).then_some(card)
    }

    /// `TUNSETIFF` with the `ifreq` at `arg`, by a caller who holds
    /// `CAP_NET_ADMIN` or not.
    fn set_iff(&self, arg: usize, admin: bool) -> LxResult<usize> {
        let mut ifr: [u8; 40] = UserInPtr::<[u8; 40]>::from(arg).read()?;
        let len = ifr[..16].iter().position(|&b| b == 0).unwrap_or(16);
        let asked = core::str::from_utf8(&ifr[..len])
            .map_err(|_| LxError::EINVAL)?
            .into();
        let asked: String = asked;
        let flags = u16::from_ne_bytes([ifr[16], ifr[17]]);
        if self.card.lock().is_some() {
            // `__tun_chr_ioctl`: a file attached already.
            return Err(LxError::EEXIST);
        }
        let kind = flags & (IFF_TUN | IFF_TAP);
        let existing = if asked.is_empty() {
            None
        } else {
            kernel_hal::net::get_net_device()
                .into_iter()
                .find(|i| i.get_ifname() == asked)
        };
        let card = match existing {
            Some(interface) => {
                if flags & IFF_TUN_EXCL != 0 {
                    return Err(LxError::EBUSY);
                }
                let tun = tun_named(&asked).ok_or(LxError::EINVAL)?;
                let wanted_tap = match kind {
                    IFF_TUN => false,
                    IFF_TAP => true,
                    _ => return Err(LxError::EINVAL),
                };
                if wanted_tap != tun.tap {
                    return Err(LxError::EINVAL);
                }
                if flags & IFF_MULTI_QUEUE != 0 {
                    return Err(LxError::EINVAL);
                }
                let _ = interface;
                if !admin && !owns(&tun) {
                    return Err(LxError::EPERM);
                }
                if tun.attached.lock().upgrade().is_some() {
                    return Err(LxError::EBUSY);
                }
                tun
            }
            None => {
                if !admin {
                    return Err(LxError::EPERM);
                }
                let (tap, pattern) = match kind {
                    IFF_TUN => (false, "tun%d"),
                    IFF_TAP => (true, "tap%d"),
                    _ => return Err(LxError::EINVAL),
                };
                if flags & IFF_MULTI_QUEUE != 0 {
                    return Err(LxError::EINVAL);
                }
                let name = if asked.is_empty() {
                    free_name(pattern)?
                } else if asked.contains("%d") {
                    free_name(&asked)?
                } else {
                    asked.clone()
                };
                if !valid_name(&name) {
                    return Err(LxError::EINVAL);
                }
                let card = TunCard::new(name, tap);
                let shown: Arc<dyn NetScheme> = card.clone();
                if !kernel_hal::drivers::hotplug::add(zcore_drivers::Device::Net(shown)) {
                    return Err(LxError::ENOMEM);
                }
                TUNS.lock().push(card.clone());
                card.uevents("add");
                info!(
                    "tun: {} is made ({})",
                    card.name,
                    if tap { "TAP" } else { "TUN" }
                );
                card
            }
        };
        *card.attached.lock() = self.me.clone();
        card.take_features(flags);
        *self.card.lock() = Some(card.clone());
        card.eventbus.lock().clear(Event::ERROR);
        // The name back to the caller, and the flags as they are now.
        let name = card.name.as_bytes();
        ifr[..16].fill(0);
        ifr[..name.len()].copy_from_slice(name);
        let now = tun_flags(&card);
        ifr[16..18].copy_from_slice(&now.to_ne_bytes());
        UserOutPtr::<[u8; 40]>::from(arg).write(ifr)?;
        Ok(0)
    }

    fn get_iff(&self, arg: usize) -> LxResult<usize> {
        let card = self.card().ok_or(LxError::EBADFD)?;
        let mut ifr = [0u8; 40];
        let name = card.name.as_bytes();
        ifr[..name.len()].copy_from_slice(name);
        let flags = tun_flags(&card) | IFF_NOFILTER;
        ifr[16..18].copy_from_slice(&flags.to_ne_bytes());
        UserOutPtr::<[u8; 40]>::from(arg).write(ifr)?;
        Ok(0)
    }

    /// The ioctls of the file, by a caller who holds `CAP_NET_ADMIN` or not.
    pub fn ioctl_as(&self, cmd: u32, arg: usize, admin: bool) -> LxResult<usize> {
        match cmd {
            TUNSETIFF => self.set_iff(arg, admin),
            TUNGETIFF => self.get_iff(arg),
            TUNGETFEATURES => {
                let features = u32::from(IFF_TUN | IFF_TAP | IFF_NO_CARRIER | TUN_FEATURES);
                UserOutPtr::<u32>::from(arg).write(features)?;
                Ok(0)
            }
            TUNSETPERSIST => {
                let card = self.card().ok_or(LxError::EBADFD)?;
                if !admin && !owns(&card) {
                    return Err(LxError::EPERM);
                }
                let kept = card.flags() & !IFF_PERSIST;
                let persist = if arg != 0 { IFF_PERSIST } else { 0 };
                card.flags
                    .store(u32::from(kept | persist), Ordering::Release);
                Ok(0)
            }
            TUNSETOWNER => {
                let card = self.card().ok_or(LxError::EBADFD)?;
                card.owner.store(arg as u32, Ordering::Relaxed);
                Ok(0)
            }
            TUNSETGROUP => {
                let card = self.card().ok_or(LxError::EBADFD)?;
                card.group.store(arg as u32, Ordering::Relaxed);
                Ok(0)
            }
            TUNSETLINK => {
                let card = self.card().ok_or(LxError::EBADFD)?;
                if card.up.load(Ordering::Acquire) {
                    return Err(LxError::EBUSY);
                }
                Ok(0)
            }
            TUNSETOFFLOAD | TUNSETNOCSUM | TUNSETDEBUG | TUNSETTXFILTER => {
                self.card().ok_or(LxError::EBADFD)?;
                Ok(0)
            }
            TUNGETSNDBUF => {
                UserOutPtr::<i32>::from(arg).write(self.sndbuf.load(Ordering::Relaxed) as i32)?;
                Ok(0)
            }
            TUNSETSNDBUF => {
                let v: i32 = UserInPtr::<i32>::from(arg).read()?;
                if v <= 0 {
                    return Err(LxError::EINVAL);
                }
                self.sndbuf.store(v as u32, Ordering::Relaxed);
                Ok(0)
            }
            TUNGETVNETHDRSZ => {
                let card = self.card().ok_or(LxError::EBADFD)?;
                UserOutPtr::<i32>::from(arg)
                    .write(card.vnet_hdr_sz.load(Ordering::Relaxed) as i32)?;
                Ok(0)
            }
            TUNSETVNETHDRSZ => {
                let card = self.card().ok_or(LxError::EBADFD)?;
                let v: i32 = UserInPtr::<i32>::from(arg).read()?;
                if v < VNET_HDR_DEFAULT as i32 {
                    return Err(LxError::EINVAL);
                }
                card.vnet_hdr_sz.store(v as usize, Ordering::Relaxed);
                Ok(0)
            }
            TUNSETVNETLE | TUNSETVNETBE | TUNGETVNETLE | TUNGETVNETBE => Err(LxError::EINVAL),
            TUNSETQUEUE => Err(LxError::EINVAL),
            TUNSETIFINDEX => Err(LxError::EINVAL),
            _ => Err(LxError::ENOTTY),
        }
    }

    /// The bytes the program writes become a frame for the stack.
    fn put(&self, buf: &[u8]) -> LxResult<usize> {
        let card = self.card().ok_or(LxError::EBADFD)?;
        if !card.up.load(Ordering::Acquire) {
            return Err(LxError::EIO);
        }
        let flags = card.flags();
        let mut at = 0;
        let mut gso = 0;
        if flags & IFF_VNET_HDR != 0 {
            at += card.vnet_hdr_sz.load(Ordering::Relaxed);
            gso = vnet_gso_size(buf.get(..at).ok_or(LxError::EINVAL)?);
        }
        let mut proto = None;
        if flags & IFF_NO_PI == 0 {
            let pi = buf.get(at..at + 4).ok_or(LxError::EINVAL)?;
            proto = Some(u16::from_be_bytes([pi[2], pi[3]]));
            at += 4;
        }
        if buf.len() < at {
            return Err(LxError::EINVAL);
        }
        let payload = &buf[at..];
        let mtu = card.get_mtu();
        let on = card.ifindex();
        if card.tap {
            if payload.len() < 14 {
                return Err(LxError::EINVAL);
            }
            if payload.len() > mtu + 14 + 4 {
                return Err(LxError::EMSGSIZE);
            }
            crate::net::packet::deliver_frame(
                payload,
                crate::net::packet::FrameMeta::ethernet(on, crate::net::packet::PACKET_HOST),
            );
            card.to_stack(payload.to_vec(), gso);
            return Ok(buf.len());
        }
        if payload.is_empty() {
            return Err(LxError::EINVAL);
        }
        if payload.len() > mtu.max(65535) {
            return Err(LxError::EMSGSIZE);
        }
        let ethertype = match proto {
            Some(p) if p != 0 => p,
            _ => match payload[0] >> 4 {
                4 => ETH_P_IP,
                6 => ETH_P_IPV6,
                _ => return Err(LxError::EINVAL),
            },
        };
        crate::net::packet::deliver_ip_packet(payload, on, false);
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.extend_from_slice(&*card.mac.lock());
        frame.extend_from_slice(&PEER_MAC);
        frame.extend_from_slice(&ethertype.to_be_bytes());
        frame.extend_from_slice(payload);
        card.to_stack(frame, gso);
        Ok(buf.len())
    }

    /// The next packet into `buf`, with its `tun_pi` and `virtio_net_hdr`
    /// in front as the interface's flags say.
    fn take(&self, card: &TunCard, buf: &mut [u8]) -> LxResult<Option<usize>> {
        if buf.is_empty() {
            return Ok(Some(0));
        }
        let flags = card.flags();
        let vnet = if flags & IFF_VNET_HDR != 0 {
            card.vnet_hdr_sz.load(Ordering::Relaxed)
        } else {
            0
        };
        let pi = if flags & IFF_NO_PI == 0 { 4 } else { 0 };
        if buf.len() < vnet + pi {
            // `tun_put_user`: no room even for the headers.
            let mut queue = card.queue.lock();
            if queue.is_empty() {
                return Ok(None);
            }
            queue.pop_front();
            return Err(LxError::EINVAL);
        }
        let packet = {
            let mut queue = card.queue.lock();
            let Some(packet) = queue.pop_front() else {
                card.eventbus.lock().clear(Event::READABLE);
                return Ok(None);
            };
            if queue.is_empty() {
                card.eventbus.lock().clear(Event::READABLE);
            }
            packet
        };
        let mut at = 0;
        buf[..vnet].fill(0);
        at += vnet;
        let room = buf.len() - vnet - pi;
        if pi != 0 {
            let mut pi_flags = 0u16;
            if packet.len() > room {
                pi_flags |= TUN_PKT_STRIP;
            }
            let proto = if card.tap {
                packet
                    .get(12..14)
                    .map_or(0, |b| u16::from_be_bytes([b[0], b[1]]))
            } else if packet.first().map(|b| b >> 4) == Some(6) {
                ETH_P_IPV6
            } else {
                ETH_P_IP
            };
            buf[at..at + 2].copy_from_slice(&pi_flags.to_ne_bytes());
            buf[at + 2..at + 4].copy_from_slice(&proto.to_be_bytes());
            at += 4;
        }
        let n = packet.len().min(room);
        buf[at..at + n].copy_from_slice(&packet[..n]);
        Ok(Some(at + n))
    }
}

/// `tun_flags`: what the interface's flags are, as `TUNGETIFF` and
/// `TUNSETIFF` say them back.
fn tun_flags(card: &TunCard) -> u16 {
    let kind = if card.tap { IFF_TAP } else { IFF_TUN };
    kind | (card.flags() & (TUN_FEATURES | IFF_PERSIST))
}

/// Whether the caller is the interface's owner or of its group
/// (`tun_not_capable`). Nobody, while neither is set.
fn owns(card: &TunCard) -> bool {
    let (owner, group) = (
        card.owner.load(Ordering::Relaxed),
        card.group.load(Ordering::Relaxed),
    );
    if owner == u32::MAX && group == u32::MAX {
        return false;
    }
    let Some((_, euid, egid)) = crate::process::current_ucred() else {
        return false;
    };
    (owner != u32::MAX && euid == owner) || (group != u32::MAX && egid == group)
}

/// `dev_valid_name`.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() < 16
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains(':')
        && !name.chars().any(|c| c.is_whitespace())
}

impl Drop for TunFile {
    fn drop(&mut self) {
        let Some(card) = self.card.lock().take() else {
            return;
        };
        *card.attached.lock() = Weak::new();
        card.queue.lock().clear();
        if !card.persistent() {
            card.take_away();
        }
    }
}

#[async_trait]
impl FileLike for TunFile {
    fn flags(&self) -> OpenFlags {
        *self.flags.lock()
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        self.flags.lock().take_settable(f);
        Ok(())
    }

    fn link_name(&self) -> String {
        String::from("/dev/net/tun")
    }

    fn metadata(&self) -> LxResult<rcore_fs::vfs::Metadata> {
        let mut m =
            crate::fs::anon_metadata(rcore_fs::vfs::FileType::CharDevice, self.id() as usize);
        m.mode = 0o666;
        m.rdev = rcore_fs::vfs::make_rdev(10, 200);
        Ok(m)
    }

    fn is_char_device(&self) -> bool {
        true
    }

    async fn read(&self, buf: &mut [u8]) -> LxResult<usize> {
        loop {
            let card = self.card().ok_or(LxError::EBADFD)?;
            if let Some(n) = self.take(&card, buf)? {
                return Ok(n);
            }
            if self.flags().non_block() {
                return Err(LxError::EAGAIN);
            }
            let bus = card.eventbus.clone();
            drop(card);
            crate::sync::wait_for_event(bus, Event::READABLE).await?;
        }
    }

    fn write(&self, buf: &[u8]) -> LxResult<usize> {
        self.put(buf)
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::ESPIPE)
    }

    fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        let Some(card) = self.card() else {
            return Ok(PollStatus {
                read: false,
                write: false,
                error: true,
                hangup: false,
            });
        };
        let read = !card.queue.lock().is_empty();
        Ok(PollStatus {
            read,
            write: true,
            error: false,
            hangup: false,
        })
    }

    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        loop {
            let status = self.poll(events)?;
            if status.read || status.error || events.contains(PollEvents::OUT) {
                return Ok(status);
            }
            let Some(card) = self.card() else {
                return Ok(status);
            };
            let bus = card.eventbus.clone();
            drop(card);
            crate::sync::wait_for_event(bus, Event::READABLE | Event::ERROR).await?;
        }
    }

    fn subscribe_readiness(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
    ) -> Option<crate::sync::ReadinessSub> {
        let card = self.card()?;
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_readiness_on(
            &card.eventbus,
            mask,
            waker,
        ))
    }

    fn readable_bytes(&self) -> Option<usize> {
        let card = self.card()?;
        let queue = card.queue.lock();
        Some(queue.front().map_or(0, |p| p.len()))
    }

    fn ioctl(&self, request: usize, arg1: usize, _arg2: usize, _arg3: usize) -> LxResult<usize> {
        // Without the caller's capabilities, which the syscall layer passes
        // through [`TunFile::ioctl_as`]: nobody holds them here.
        self.ioctl_as(request as u32, arg1, false)
    }
}

/// The `/dev/net/tun` node (char 10:200); every open is a [`TunFile`].
pub struct TunDev {
    inode_id: usize,
}

impl TunDev {
    pub fn new() -> Self {
        TunDev {
            inode_id: rcore_fs_devfs::DevFS::new_inode_id(),
        }
    }
}

impl Default for TunDev {
    fn default() -> Self {
        Self::new()
    }
}

impl rcore_fs::vfs::INode for TunDev {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
        Err(rcore_fs::vfs::FsError::InvalidParam)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> rcore_fs::vfs::Result<usize> {
        Err(rcore_fs::vfs::FsError::InvalidParam)
    }

    fn poll(&self) -> rcore_fs::vfs::Result<rcore_fs::vfs::PollStatus> {
        Ok(rcore_fs::vfs::PollStatus::default())
    }

    fn metadata(&self) -> rcore_fs::vfs::Result<rcore_fs::vfs::Metadata> {
        Ok(rcore_fs::vfs::Metadata {
            dev: rcore_fs::vfs::DEVFS_DEV,
            inode: self.inode_id,
            size: 0,
            blk_size: 0,
            blocks: 0,
            atime: rcore_fs::vfs::Timespec { sec: 0, nsec: 0 },
            mtime: rcore_fs::vfs::Timespec { sec: 0, nsec: 0 },
            ctime: rcore_fs::vfs::Timespec { sec: 0, nsec: 0 },
            type_: rcore_fs::vfs::FileType::CharDevice,
            mode: 0o666,
            nlinks: 1,
            uid: 0,
            gid: 0,
            rdev: rcore_fs::vfs::make_rdev(10, 200),
        })
    }

    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tun_link_answers_the_stacks_arp_request_with_the_peer() {
        let card = TunCard::new("tun9".into(), false);
        let mut req = Vec::new();
        req.extend_from_slice(&[0xff; 6]);
        req.extend_from_slice(&[2, 2, 2, 2, 2, 2]);
        req.extend_from_slice(&ETH_P_ARP.to_be_bytes());
        req.extend_from_slice(&[0, 1, 8, 0, 6, 4, 0, 1]);
        req.extend_from_slice(&[2, 2, 2, 2, 2, 2]);
        req.extend_from_slice(&[10, 0, 0, 1]);
        req.extend_from_slice(&[0; 6]);
        req.extend_from_slice(&[10, 0, 0, 2]);
        let reply = card.arp_answer(&req).unwrap();
        assert_eq!(&reply[..6], &[2, 2, 2, 2, 2, 2]);
        assert_eq!(&reply[20..22], &[0, 2]);
        assert_eq!(&reply[22..28], &PEER_MAC);
        assert_eq!(&reply[28..32], &[10, 0, 0, 2]);
        assert_eq!(&reply[38..42], &[10, 0, 0, 1]);
    }

    #[test]
    fn names_are_checked_as_linux_does() {
        assert!(valid_name("tun0"));
        assert!(!valid_name(""));
        assert!(!valid_name("a/b"));
        assert!(!valid_name("0123456789abcdef"));
    }

    #[test]
    fn the_mtu_is_kept_inside_its_limits() {
        let card = TunCard::new("tap9".into(), true);
        assert!(card.set_mtu(67).is_err());
        assert!(card.set_mtu(68).is_ok());
        assert!(card.set_mtu(65521).is_ok());
        assert!(card.set_mtu(65522).is_err());
        let tun = TunCard::new("tun8".into(), false);
        assert!(tun.set_mtu(65535).is_ok());
        assert!(tun.set_mtu(65536).is_err());
    }

    /// A GSO header (packetdrill's gro-mss-option.pkt: TCPV4, gso_size
    /// 1000) says the size of the segments the packet joins.
    #[test]
    fn a_virtio_header_says_the_gso_size_of_a_tcp_packet() {
        let hdr = |gso_type: u8| [0, gso_type, 54, 0, 0xe8, 0x03, 0, 0, 0, 0];
        assert_eq!(vnet_gso_size(&hdr(1)), 1000);
        assert_eq!(vnet_gso_size(&hdr(4)), 1000);
        assert_eq!(vnet_gso_size(&hdr(0x81)), 1000);
        // None, and UDP.
        assert_eq!(vnet_gso_size(&hdr(0)), 0);
        assert_eq!(vnet_gso_size(&hdr(3)), 0);
        assert_eq!(vnet_gso_size(&[0, 1]), 0);
    }

    /// The stack that has the card is told its MTU: what was set before
    /// it took it, and each change after.
    #[test]
    fn the_stack_that_has_the_card_is_told_its_mtu() {
        let tun = TunCard::new("tun7".into(), false);
        assert!(tun.set_mtu(1520).is_ok());
        let stack = Arc::new(crate::net::test_card::Card::ether("s0", [2; 6]));
        tun.adopt(Some(stack.clone()));
        assert!(tun.set_mtu(9000).is_ok());
        assert!(tun.set_mtu(65536).is_err());
        assert_eq!(stack.told.lock().mtus, [1520, 9000]);
    }
}

/// The `gso_size` a `virtio_net_hdr` says of a TCP packet (`gso_type`
/// `VIRTIO_NET_HDR_GSO_TCPV4` or `TCPV6`, with or without ECN): the size of
/// the segments it joins, which the stack takes it as. 0 for any other.
fn vnet_gso_size(hdr: &[u8]) -> u16 {
    const GSO_TCPV4: u8 = 1;
    const GSO_TCPV6: u8 = 4;
    const GSO_ECN: u8 = 0x80;
    if hdr.len() < 6 || !matches!(hdr[1] & !GSO_ECN, GSO_TCPV4 | GSO_TCPV6) {
        return 0;
    }
    u16::from_le_bytes([hdr[4], hdr[5]])
}

/// `write(2)` on `file`: a frame written to a TUN or TAP card that a stack
/// process borrows is done with, as it is when the stack is the kernel's,
/// once the call returns. The stack has done first what was said to it
/// before (a `listen`, a knob), and then the frame and what it made: the
/// events it says of sockets are in when the next system call looks. A
/// program that injects packets (packetdrill) sees what it would see on
/// Linux, in order. Any other file is written as ever.
pub async fn write(file: &Arc<dyn FileLike>, buf: &[u8]) -> LxResult<usize> {
    let Some(tun) = file.downcast_ref::<TunFile>() else {
        return file.write(buf);
    };
    let taker = tun.card().and_then(|card| card.lent.taker());
    let Some(taker) = taker else {
        return file.write(buf);
    };
    crate::net::user_stack::fence().await;
    let wrote = file.write(buf)?;
    for tries in 0..=500 {
        if taker.idle() {
            break;
        }
        if tries == 500 {
            log::warn!("tun: the stack was not done with a frame after 50 ms");
            break;
        }
        let at = kernel_hal::timer::timer_now() + core::time::Duration::from_micros(100);
        kernel_hal::thread::sleep_until(at).await;
    }
    crate::net::user_stack::fence().await;
    Ok(wrote)
}
