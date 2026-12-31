//! `veth`: pairs of virtual Ethernet cards, each end the other's wire.
//!
//! `ip link add A type veth peer name B` makes two interfaces of the
//! machine; a frame sent by one arrives on the other, as if a cable joined
//! two cards. Each end is the kernel's in the way a TUN card is
//! (`crate::net::tun`): its name, index, flags, MTU and hardware address
//! are kept here ([`VethCard`]), and its traffic is that of the network
//! stack that borrows it, which runs as a process (`tools/eclipse-netstack`):
//! the end is lent to the stack of its network namespace when it comes up,
//! and that stack is told there is a card to borrow
//! ([`NetNamespace::cards_arrived`], which starts one for a namespace that
//! has none). What one stack sends on its end the other end gives to the
//! stack that has it.
//!
//! An end can move to another network namespace (`ip link set A netns NS`,
//! [`NetScheme::set_netns`]): it goes down, its stack gives it back, and it
//! is seen only from there. So two namespaces joined by a pair talk to each
//! other through their two stacks, as on Linux.
//!
//! The addresses and routes set on an end before its stack has it are kept
//! here and given to the stack with the card, as a TUN card's are. Taking
//! away one end (`ip link del`, or the namespace it is in dying) takes the
//! other with it.
//!
//! What this does not do: offloads (`ethtool -K` is answered from
//! [`crate::net::ethtool`] and changes nothing on the wire), `IFF_PROMISC`
//! filtering, and `AF_PACKET` sockets on an end, which see nothing of what
//! crosses it.
//!
//! [`NetNamespace::cards_arrived`]: crate::net::netns::NetNamespace::cards_arrived

use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use lock::Mutex;
use zcore_drivers::net::lent::{FrameTaker, Lent};
use zcore_drivers::scheme::{NeighbourInfo, NetScheme, NetStats, RouteInfo, Scheme};
use zcore_drivers::wire::{EthernetAddress, IpAddress, IpCidr, Ipv4Cidr};
use zcore_drivers::{DeviceError, DeviceResult};

/// The MTU a new end has (`ETH_DATA_LEN`).
const DEFAULT_MTU: usize = 1500;
/// The smallest and the largest MTU an end may be given (`veth_get_max_mtu`
/// without XDP is 65535 less the Ethernet header).
const MIN_MTU: usize = 68;
const MAX_MTU: usize = 65535 - 14;

/// The ends there are, while they last.
static ENDS: Mutex<Vec<Arc<VethCard>>> = Mutex::new(Vec::new());

/// One end of a pair.
pub struct VethCard {
    name: String,
    mac: Mutex<[u8; 6]>,
    mtu: AtomicUsize,
    up: AtomicBool,
    gone: AtomicBool,
    peer: Mutex<Weak<VethCard>>,
    /// The network namespace it is in ([`NetScheme::netns`]).
    netns: AtomicU64,
    lent: Lent,
    /// Whether its stack was told of it since it came up.
    offered: AtomicBool,
    /// The card its stack says this one is, once it has it.
    said: Mutex<Option<Arc<dyn NetScheme>>>,
    /// What was set before the stack had the card.
    addresses: Mutex<Vec<IpCidr>>,
    routes: Mutex<Vec<RouteInfo>>,
    stats: Mutex<NetStats>,
}

/// A locally administered unicast address, different each time.
fn random_mac() -> [u8; 6] {
    let mut mac = [0u8; 6];
    kernel_hal::rand::fill_random(&mut mac);
    mac[0] = (mac[0] & 0xfe) | 0x02;
    mac
}

/// Whether `name` is one an interface may have (`dev_valid_name`).
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() < 16
        && name != "."
        && name != ".."
        && !name
            .bytes()
            .any(|b| b == b'/' || b == b':' || b.is_ascii_whitespace())
}

/// Whether an interface of the machine is called `name` now, in any
/// namespace: names are the machine's here.
/// Whether an interface of the namespace `netns` ([`NetScheme::netns`]) is
/// called `name`: names are a namespace's own (`__dev_get_by_name` on its
/// list), and every one has its `lo`.
pub fn taken(name: &str, netns: u64) -> bool {
    kernel_hal::net::get_net_device()
        .iter()
        .any(|iface| iface.get_ifname() == name && (iface.is_loopback() || iface.netns() == netns))
}

/// The first `vethN` no interface of the namespace `netns` is called, other
/// than `but`.
pub fn free_name(netns: u64, but: &str) -> String {
    (0..)
        .map(|n| alloc::format!("veth{n}"))
        .find(|name| name != but && !taken(name, netns))
        .expect("some vethN is free")
}

/// Make the pair `name`, `peer`, in the namespace `netns`, both down, for
/// `name` to go to the namespace `here` and `peer` to `there`: the two ends.
/// `EEXIST` when a name is taken where its end goes, `EINVAL` when it is
/// none.
pub fn make_pair(
    name: &str,
    peer: &str,
    netns: u64,
    here: u64,
    there: u64,
) -> Result<(Arc<VethCard>, Arc<VethCard>), i32> {
    mod errno {
        pub const EEXIST: i32 = 17;
        pub const ENOMEM: i32 = 12;
        pub const EINVAL: i32 = 22;
    }
    if !valid_name(name) || !valid_name(peer) || name == peer {
        return Err(errno::EINVAL);
    }
    if taken(name, here) || taken(peer, there) {
        return Err(errno::EEXIST);
    }
    let a = VethCard::new(name.into(), netns);
    let b = VethCard::new(peer.into(), netns);
    *a.peer.lock() = Arc::downgrade(&b);
    *b.peer.lock() = Arc::downgrade(&a);
    for end in [&a, &b] {
        let shown: Arc<dyn NetScheme> = end.clone();
        if !kernel_hal::drivers::hotplug::add(zcore_drivers::Device::Net(shown)) {
            a.take_away();
            return Err(errno::ENOMEM);
        }
        ENDS.lock().push(end.clone());
    }
    info!("veth: {name} and {peer} are made");
    Ok((a, b))
}

impl VethCard {
    fn new(name: String, netns: u64) -> Arc<Self> {
        Arc::new(VethCard {
            name,
            mac: Mutex::new(random_mac()),
            mtu: AtomicUsize::new(DEFAULT_MTU),
            up: AtomicBool::new(false),
            gone: AtomicBool::new(false),
            peer: Mutex::new(Weak::new()),
            netns: AtomicU64::new(netns),
            lent: Lent::default(),
            offered: AtomicBool::new(false),
            said: Mutex::new(None),
            addresses: Mutex::new(Vec::new()),
            routes: Mutex::new(Vec::new()),
            stats: Mutex::new(NetStats::default()),
        })
    }

    fn said(&self) -> Option<Arc<dyn NetScheme>> {
        self.said.lock().clone()
    }

    fn peer(&self) -> Option<Arc<VethCard>> {
        self.peer.lock().upgrade()
    }

    /// Take this end away, from the machine and from its stack, and the
    /// other end with it.
    fn take_away(self: &Arc<Self>) {
        if self.gone.swap(true, Ordering::AcqRel) {
            return;
        }
        ENDS.lock().retain(|end| !Arc::ptr_eq(end, self));
        let me: Arc<dyn NetScheme> = self.clone();
        let _ = kernel_hal::drivers::hotplug::remove(&zcore_drivers::Device::Net(me));
        self.give_back();
        info!("veth: {} is gone", self.name);
        if let Some(peer) = self.peer() {
            peer.take_away();
        }
    }

    /// The stack's loan ends: its turns on the card say so, the one that
    /// sleeps woken to see it.
    fn give_back(&self) {
        if let Some(taker) = self.lent.taker() {
            taker.interrupted();
        }
        let _ = self.lent.set(None);
        *self.said.lock() = None;
        self.offered.store(false, Ordering::Release);
    }

    /// Tell the stack of its namespace there is a card to borrow, once
    /// per time it comes up.
    fn offer(&self) {
        if self.up.load(Ordering::Acquire) && !self.offered.swap(true, Ordering::AcqRel) {
            match crate::net::netns::by_card_id(self.netns.load(Ordering::Acquire)) {
                Some(ns) => ns.cards_arrived(),
                None => self.offered.store(false, Ordering::Release),
            }
        }
    }

    /// A frame that arrived by the wire, for the stack that has the card.
    fn arrived(&self, frame: &[u8]) {
        if !self.up.load(Ordering::Acquire) {
            self.stats.lock().rx_dropped += 1;
            return;
        }
        match self.lent.taker() {
            Some(taker) => {
                {
                    let mut stats = self.stats.lock();
                    stats.rx_packets += 1;
                    stats.rx_bytes += frame.len() as u64;
                }
                taker.take(frame.to_vec());
                taker.done();
            }
            None => self.stats.lock().rx_dropped += 1,
        }
    }

    /// Whether it is up and was offered, and its stack does not have it
    /// yet: what [`settle`] waits for.
    fn pending(&self) -> bool {
        self.up.load(Ordering::Acquire)
            && self.offered.load(Ordering::Acquire)
            && !self.gone.load(Ordering::Acquire)
            && self.said.lock().is_none()
    }
}

impl Scheme for VethCard {
    fn name(&self) -> &str {
        "veth"
    }
}

impl NetScheme for VethCard {
    fn recv(&self, _buf: &mut [u8]) -> DeviceResult<usize> {
        Err(DeviceError::NotReady)
    }

    /// A frame the stack sends by this end: the other end's.
    fn send(&self, frame: &[u8]) -> DeviceResult<usize> {
        if self.gone.load(Ordering::Acquire) {
            return Err(DeviceError::NotReady);
        }
        if frame.len() < 14 || frame.len() > self.get_mtu() + 14 + 4 {
            self.stats.lock().tx_dropped += 1;
            return Ok(frame.len());
        }
        let peer = self.peer().filter(|_| self.up.load(Ordering::Acquire));
        match peer {
            Some(peer) => {
                {
                    let mut stats = self.stats.lock();
                    stats.tx_packets += 1;
                    stats.tx_bytes += frame.len() as u64;
                }
                peer.arrived(frame);
            }
            None => self.stats.lock().tx_dropped += 1,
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
        }
        *self.said.lock() = said;
    }

    fn netns(&self) -> u64 {
        self.netns.load(Ordering::Acquire)
    }

    /// `dev_change_net_namespace`: down, out of its stack, and then the
    /// other namespace's.
    fn set_netns(&self, netns: u64) -> DeviceResult {
        if self.gone.load(Ordering::Acquire) {
            return Err(DeviceError::NotReady);
        }
        if self.netns() == netns {
            return Ok(());
        }
        self.up.store(false, Ordering::Release);
        self.give_back();
        // The addresses were of the namespace it leaves (Linux flushes them).
        self.addresses.lock().clear();
        self.routes.lock().clear();
        self.netns.store(netns, Ordering::Release);
        crate::net::netns::card_moved();
        info!("veth: {} is in net:[{:#x}] now", self.name, netns);
        Ok(())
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

    fn add_route(&self, cidr: IpCidr, gateway: Option<IpAddress>) -> DeviceResult {
        if let Some(card) = self.said() {
            return card.add_route(cidr, gateway);
        }
        self.routes.lock().push(RouteInfo { dst: cidr, gateway });
        Ok(())
    }

    fn del_route(&self, cidr: IpCidr, gateway: Option<IpAddress>) -> DeviceResult {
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
                let mut routes: Vec<RouteInfo> = self
                    .addresses
                    .lock()
                    .iter()
                    .map(|a| RouteInfo {
                        dst: match *a {
                            IpCidr::Ipv4(v4) => IpCidr::Ipv4(v4.network()),
                            IpCidr::Ipv6(v6) => IpCidr::Ipv6(v6.network()),
                            other => other,
                        },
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
        if !(MIN_MTU..=MAX_MTU).contains(&mtu) {
            return Err(DeviceError::InvalidParam);
        }
        self.mtu.store(mtu, Ordering::Relaxed);
        Ok(())
    }

    fn set_mac(&self, mac: [u8; 6]) -> DeviceResult {
        if mac[0] & 1 != 0 || mac == [0; 6] {
            return Err(DeviceError::InvalidParam);
        }
        if self.said().is_some() {
            // The stack has the card by this address: not while it is lent.
            return Err(DeviceError::NotReady);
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

    /// The carrier is the other end's being up (`veth_open`'s
    /// `netif_carrier_on` once both are).
    fn link_carrier_up(&self) -> bool {
        self.peer().is_some_and(|peer| peer.is_up())
    }

    fn delete(&self) -> DeviceResult {
        let me = ENDS
            .lock()
            .iter()
            .find(|end| core::ptr::eq(Arc::as_ptr(end), self))
            .cloned();
        if let Some(me) = me {
            me.take_away();
        }
        Ok(())
    }
}

/// The longest a program waits for the stack of its namespace to take an
/// end that was brought up there ([`settle`]): a stack that has to be
/// started first is a process to exec.
const SETTLE_MAX: core::time::Duration = core::time::Duration::from_secs(10);

/// Wait, a while at most, until the stack of the caller's namespace has
/// every end there that is up: on Linux a card that is up carries at once.
/// Nothing to wait for (no end, or every one taken) costs a look at a list.
pub async fn settle() {
    let ns = crate::net::netns::current().card_id();
    let pending = || {
        ENDS.lock()
            .iter()
            .any(|end| end.netns() == ns && end.pending())
    };
    if !pending() {
        return;
    }
    let until = kernel_hal::timer::timer_now() + SETTLE_MAX;
    while pending() && kernel_hal::timer::timer_now() < until {
        kernel_hal::thread::sleep_until(
            kernel_hal::timer::timer_now() + core::time::Duration::from_millis(5),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_checked_as_linux_does() {
        assert!(valid_name("iou-ptp-cl"));
        assert!(!valid_name(""));
        assert!(!valid_name("a/b"));
        assert!(!valid_name("a b"));
        assert!(!valid_name("0123456789abcdef"));
        assert!(valid_name("0123456789abcde"));
    }

    #[test]
    fn a_frame_sent_on_one_end_arrives_on_the_other_only_when_both_are_up() {
        let a = VethCard::new("vt-a".into(), 0);
        let b = VethCard::new("vt-b".into(), 0);
        *a.peer.lock() = Arc::downgrade(&b);
        *b.peer.lock() = Arc::downgrade(&a);
        let frame = [0u8; 60];
        a.send(&frame).unwrap();
        assert_eq!(a.get_stats().tx_dropped, 1);
        a.up.store(true, Ordering::Release);
        a.send(&frame).unwrap();
        // Up on this side, down on the other: it arrives and is dropped.
        assert_eq!(a.get_stats().tx_packets, 1);
        assert_eq!(b.get_stats().rx_dropped, 1);
        assert!(!a.link_carrier_up());
        b.up.store(true, Ordering::Release);
        assert!(a.link_carrier_up());
    }

    /// Names are a namespace's own (`__dev_get_by_name` on its list): the
    /// pair `vq0`/`vq1` made for one namespace leaves both names free in
    /// another, and taken in its own (`EEXIST`, as `ip link add` says).
    #[test]
    fn a_name_is_taken_only_in_the_namespace_its_card_is_in() {
        const EEXIST: i32 = 17;
        const NS_A: u64 = 0xF6AA_0001;
        const NS_B: u64 = 0xF6AA_0002;
        let _g = crate::net::NET_TEST_LOCK.lock();
        kernel_hal::drivers::install_hotplug_sink();
        let (a0, a1) = make_pair("vq0", "vq1", 0, NS_A, NS_A).unwrap();
        a0.set_netns(NS_A).unwrap();
        a1.set_netns(NS_A).unwrap();
        assert!(taken("vq0", NS_A) && taken("vq1", NS_A));
        assert!(!taken("vq0", NS_B) && !taken("vq0", 0));
        assert_eq!(
            make_pair("vq0", "vq9", 0, NS_A, NS_A).map(|_| ()),
            Err(EEXIST)
        );
        assert_eq!(
            make_pair("vq8", "vq1", 0, NS_B, NS_A).map(|_| ()),
            Err(EEXIST),
            "the peer's name is checked where the peer goes"
        );
        let made = make_pair("vq0", "vq1", 0, NS_B, NS_B);
        for end in [&a0, &a1] {
            let _ = end.delete();
        }
        let (b0, b1) = made.expect("the same names in another namespace");
        for end in [&b0, &b1] {
            let _ = end.delete();
        }
    }

    #[test]
    fn a_moved_end_goes_down_and_forgets_its_addresses() {
        let a = VethCard::new("vt-m".into(), 0);
        a.up.store(true, Ordering::Release);
        a.add_ip_address(IpCidr::Ipv4(Ipv4Cidr::new(
            zcore_drivers::wire::Ipv4Address::new(10, 0, 0, 1),
            24,
        )))
        .unwrap();
        a.set_netns(0xF600_0001).unwrap();
        assert_eq!(a.netns(), 0xF600_0001);
        assert!(!a.is_up());
        assert!(a.get_ip_address().is_empty());
    }
}
