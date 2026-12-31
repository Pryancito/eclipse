use super::Scheme;
use crate::wire::{EthernetAddress, IpCidr, Ipv4Cidr};
use crate::{DeviceError, DeviceResult};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

#[derive(Debug, Clone, Default)]
pub struct NetStats {
    pub rx_bytes: u64,
    pub rx_packets: u64,
    pub tx_bytes: u64,
    pub tx_packets: u64,
    /// RX errors / drops (driver-specific; shown in /proc/net/dev).
    pub rx_errors: u64,
    pub rx_dropped: u64,
    pub tx_errors: u64,
    pub tx_dropped: u64,
}

/// What a root queueing discipline does to the frames that leave a card
/// (`net/sched`): of interest to the TCP that sends there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Queue {
    /// A FIFO's most packets (`pfifo limit N`): 0 drops every frame, and
    /// the sender is told, as of a full device queue (`NET_XMIT_DROP`).
    pub limit: Option<u32>,
    /// `fq`: each flow paced at its rate.
    pub fair: bool,
}

/// What a route says of the way to its machines (`RTA_METRICS` of `ip
/// route ... mtu lock N advmss N initcwnd N`): each 0 when it says
/// nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RouteMetrics {
    /// The path MTU (`RTAX_MTU`), and whether it is locked: not to be
    /// learned from ICMP.
    pub mtu: u32,
    pub mtu_locked: bool,
    /// The MSS to say in a SYN (`RTAX_ADVMSS`).
    pub advmss: u32,
    /// The first congestion window (`RTAX_INITCWND`).
    pub initcwnd: u32,
}

#[derive(Debug, Clone)]
pub struct RouteInfo {
    pub dst: IpCidr,
    pub gateway: Option<crate::wire::IpAddress>,
}

/// A machine of a card's link whose hardware address is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeighbourInfo {
    pub address: crate::wire::IpAddress,
    pub hardware: [u8; 6],
    /// The time, in milliseconds since boot, it is taken as there until:
    /// past it, it was there once. [`Self::FIXED`] for one written by
    /// hand, which is there until it is taken away.
    pub until_ms: u64,
}

impl NeighbourInfo {
    /// The `until_ms` of a neighbour written by hand.
    pub const FIXED: u64 = u64::MAX;

    /// Whether it was written by hand (`ip neigh replace`, `arp -s`).
    pub fn fixed(&self) -> bool {
        self.until_ms == Self::FIXED
    }
}

pub trait NetScheme: Scheme {
    fn recv(&self, buf: &mut [u8]) -> DeviceResult<usize>;
    fn send(&self, buf: &[u8]) -> DeviceResult<usize>;
    fn can_recv(&self) -> bool {
        true
    }
    fn can_send(&self) -> bool {
        true
    }
    /// Lend the card to a network stack that is not the kernel's (`Some`),
    /// or take it back (`None`): see [`crate::net::lent`]. While it is
    /// lent the frames it receives go to the taker and the kernel's own
    /// stack leaves it alone; [`send`](Self::send) is how the borrower's
    /// frames leave. A driver that cannot be lent says so, which is what
    /// every driver does that does not answer here.
    fn lend(&self, _taker: Option<Arc<dyn crate::net::lent::FrameTaker>>) -> DeviceResult {
        Err(DeviceError::NotSupported)
    }
    /// Whether [`lend`](Self::lend) is something this driver does at all,
    /// which a boot has to know before it promises the card to anybody.
    fn can_lend(&self) -> bool {
        false
    }
    /// Whether this card is lent ([`can_lend`](Self::can_lend)) even
    /// where it has no interrupt line of its own to be told of its frames
    /// by: the ones whose drivers say no here need the legacy line of
    /// their slot, or a boot that says `unetlend=any`. An ordinary boot
    /// that has the line lends those too.
    fn lends_unasked(&self) -> bool {
        self.can_lend()
    }
    /// Whether this card is a virtual one a program made (a TUN or TAP
    /// device, `/dev/net/tun`): it is lent whenever it comes up, beyond
    /// what the boot lends, and it stays in the kernel's list of
    /// interfaces while lent, since the kernel keeps its name, its flags
    /// and its index; the stack's word of its addresses is given to it
    /// ([`adopt`](Self::adopt)) instead of being shown as a card of its
    /// own.
    fn is_virtual(&self) -> bool {
        false
    }
    /// The card the stack that borrowed this one says it is (`Some`), or
    /// none any more: where a [virtual](Self::is_virtual) card asks for
    /// its addresses and routes from then on.
    fn adopt(&self, _said: Option<Arc<dyn NetScheme>>) {}
    /// The network namespace the interface is in, by its number in
    /// `/proc/<pid>/ns/net`: 0 for the machine's, which every card the
    /// kernel drives is in for good.
    fn netns(&self) -> u64 {
        0
    }
    /// Move the interface to the namespace `netns` (`IFLA_NET_NS_FD`):
    /// only a virtual card that can be lent moves.
    fn set_netns(&self, _netns: u64) -> DeviceResult {
        Err(DeviceError::NotSupported)
    }
    /// Whether the interface is up (`IFF_UP`), as `ip link set up` or
    /// `SIOCSIFFLAGS` left it. A real card is, from its probe on.
    fn is_up(&self) -> bool {
        true
    }
    /// Bring the interface up or down. What a real card did is what it
    /// always did: look at its link again, or stop carrying.
    fn set_up(&self, up: bool) -> DeviceResult {
        if up {
            let _ = self.refresh_link();
            self.poll()
        } else {
            self.admin_down()
        }
    }
    /// `ARPHRD_*` of the interface: Ethernet unless it says otherwise
    /// (a TUN device is `ARPHRD_NONE`).
    fn hw_type(&self) -> u16 {
        1
    }
    /// What the card's root queueing discipline does to the frames that
    /// leave (`tc qdisc`): for the stack that sends on it.
    fn set_queue(&self, _queue: Queue) -> DeviceResult {
        Err(DeviceError::NotSupported)
    }
    /// What the route to `dst` says of the way (`ip route ... mtu`),
    /// for the stack that sends there.
    fn set_route_metrics(&self, _dst: IpCidr, _metrics: RouteMetrics) -> DeviceResult {
        Err(DeviceError::NotSupported)
    }
    /// Set the MTU (`SIOCSIFMTU`, `IFLA_MTU`).
    fn set_mtu(&self, _mtu: usize) -> DeviceResult {
        Err(DeviceError::NotSupported)
    }
    /// Set the hardware address (`SIOCSIFHWADDR`, `IFLA_ADDRESS`).
    fn set_mac(&self, _mac: [u8; 6]) -> DeviceResult {
        Err(DeviceError::NotSupported)
    }
    /// Take the interface away (`ip link del`): only a virtual card can be.
    fn delete(&self) -> DeviceResult {
        Err(DeviceError::NotSupported)
    }
    fn get_mac(&self) -> EthernetAddress;
    /// Returns the interface name as a string slice without allocating heap memory.
    fn ifname(&self) -> &str {
        ""
    }
    /// Returns whether this interface is loopback without allocating heap memory.
    fn is_loopback(&self) -> bool {
        self.ifname() == "lo"
    }
    fn get_ifname(&self) -> String {
        self.ifname().into()
    }
    fn get_ip_address(&self) -> Vec<IpCidr>;
    fn set_ipv4_address(&self, _cidr: Ipv4Cidr) -> DeviceResult {
        Err(DeviceError::NotSupported)
    }
    fn add_ip_address(&self, _cidr: IpCidr) -> DeviceResult {
        Err(DeviceError::NotSupported)
    }
    fn remove_ip_address(&self, _cidr: IpCidr) -> DeviceResult {
        Err(DeviceError::NotSupported)
    }
    fn add_route(&self, _cidr: IpCidr, _gateway: Option<crate::wire::IpAddress>) -> DeviceResult {
        Err(DeviceError::NotSupported)
    }
    fn del_route(&self, _cidr: IpCidr, _gateway: Option<crate::wire::IpAddress>) -> DeviceResult {
        Err(DeviceError::NotSupported)
    }
    fn get_routes(&self) -> Vec<RouteInfo> {
        Vec::new()
    }
    /// The neighbours the card has met, when it knows.
    fn get_neighbours(&self) -> Vec<NeighbourInfo> {
        Vec::new()
    }
    /// Write by hand that `address` is at `hardware` on the card's link,
    /// or with none forget where it is.
    fn set_neighbour(
        &self,
        _address: crate::wire::IpAddress,
        _hardware: Option<[u8; 6]>,
    ) -> DeviceResult {
        Err(DeviceError::NotSupported)
    }
    fn get_stats(&self) -> NetStats {
        NetStats::default()
    }
    fn get_mtu(&self) -> usize {
        1500
    }
    fn get_arp_content(&self) -> String {
        String::new()
    }
    fn poll(&self) -> DeviceResult;
    /// SIOCSIFFLAGS / admin up — drivers may re-probe link (default no-op).
    fn refresh_link(&self) -> DeviceResult {
        Ok(())
    }
    /// Physical carrier up (for SIOCGIFFLAGS IFF_LOWER_UP / RUNNING).
    fn link_carrier_up(&self) -> bool {
        true
    }
    /// SIOCSIFFLAGS admin-down — quiesce datapath without tearing down the iface.
    fn admin_down(&self) -> DeviceResult {
        Ok(())
    }
    /// IFF_PROMISC — unicast (+ typically multicast) promiscuous receive.
    fn set_promiscuous(&self, _on: bool) -> DeviceResult {
        Ok(())
    }
    /// IFF_ALLMULTI — accept all multicast without programming the MTA.
    fn set_allmulti(&self, _on: bool) -> DeviceResult {
        Ok(())
    }
    /// Replace the hardware multicast filter list (ignored when allmulti/promisc).
    fn set_multicast_list(&self, _addrs: &[[u8; 6]]) -> DeviceResult {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{IpAddress, Ipv4Address};

    /// A NIC that implements only what `NetScheme` requires, so every other
    /// answer a test reads is the trait's own default.
    struct BareNic;

    impl Scheme for BareNic {
        fn name(&self) -> &str {
            "bare-nic"
        }
    }

    impl NetScheme for BareNic {
        fn recv(&self, _buf: &mut [u8]) -> DeviceResult<usize> {
            Ok(0)
        }
        fn send(&self, _buf: &[u8]) -> DeviceResult<usize> {
            Ok(0)
        }
        fn get_mac(&self) -> EthernetAddress {
            EthernetAddress([0x02, 0, 0, 0, 0, 1])
        }
        fn ifname(&self) -> &str {
            "bare0"
        }
        fn is_loopback(&self) -> bool {
            false
        }
        fn get_ifname(&self) -> String {
            String::from("bare0")
        }
        fn get_ip_address(&self) -> Vec<IpCidr> {
            Vec::new()
        }
        fn poll(&self) -> DeviceResult {
            Ok(())
        }
    }

    fn v4(a: u8, b: u8, c: u8, d: u8, prefix: u8) -> IpCidr {
        IpCidr::new(IpAddress::Ipv4(Ipv4Address::new(a, b, c, d)), prefix)
    }

    /// Reconfiguring the addresses or routes of a NIC that does not implement
    /// it must FAIL, not silently succeed: `ifconfig` reporting success on an
    /// address the device never took is worse than an error, because the
    /// routing table and the hardware then disagree with no way to tell.
    #[test]
    fn address_and_route_changes_are_refused_by_default() {
        let nic = BareNic;
        assert_eq!(
            nic.set_ipv4_address(Ipv4Cidr::new(Ipv4Address::new(10, 0, 0, 2), 24)),
            Err(DeviceError::NotSupported)
        );
        assert_eq!(
            nic.add_ip_address(v4(10, 0, 0, 3, 24)),
            Err(DeviceError::NotSupported)
        );
        assert_eq!(
            nic.remove_ip_address(v4(10, 0, 0, 3, 24)),
            Err(DeviceError::NotSupported)
        );
        assert_eq!(
            nic.add_route(v4(0, 0, 0, 0, 0), None),
            Err(DeviceError::NotSupported)
        );
        assert_eq!(
            nic.del_route(v4(0, 0, 0, 0, 0), None),
            Err(DeviceError::NotSupported)
        );
    }

    /// The read-only queries, by contrast, answer emptily rather than fail:
    /// `/proc/net/route` and `/proc/net/arp` are read on a healthy system and
    /// an error there would be reported as a broken procfs.
    #[test]
    fn the_read_only_queries_answer_empty_by_default() {
        let nic = BareNic;
        assert!(nic.get_routes().is_empty());
        assert!(nic.get_arp_content().is_empty());
    }

    /// 1500 is Ethernet's own MTU, which is the only safe guess: a default
    /// larger than the link would make every full-size frame fail to go out.
    #[test]
    fn the_default_mtu_is_the_ethernet_one() {
        assert_eq!(BareNic.get_mtu(), 1500);
    }

    /// A driver that counts nothing must report zeros, not stale or random
    /// numbers; `/proc/net/dev` is read by userspace tools that diff it.
    #[test]
    fn the_default_statistics_are_all_zero() {
        let s = BareNic.get_stats();
        assert_eq!(
            (s.rx_bytes, s.rx_packets, s.tx_bytes, s.tx_packets),
            (0, 0, 0, 0)
        );
        assert_eq!(
            (s.rx_errors, s.rx_dropped, s.tx_errors, s.tx_dropped),
            (0, 0, 0, 0)
        );
    }

    /// A device with no queue bookkeeping must say it can do both: claiming
    /// it cannot receive would park the stack on a NIC that works.
    #[test]
    fn a_device_without_queue_bookkeeping_claims_it_can_do_both() {
        assert!(BareNic.can_recv());
        assert!(BareNic.can_send());
    }

    /// Carrier is assumed up by default, because a driver that does not read
    /// the PHY cannot tell -- and reporting the link down would stop DHCP on
    /// a cable that is plugged in.
    #[test]
    fn carrier_is_assumed_up_when_the_driver_cannot_tell() {
        assert!(BareNic.link_carrier_up());
    }

    /// The flag/filter setters are no-ops that SUCCEED: a NIC with no
    /// hardware filter receives everything anyway, so promiscuous mode is
    /// already in effect and an error would fail `tcpdump` for nothing.
    #[test]
    fn the_filter_and_link_knobs_succeed_as_no_ops() {
        let nic = BareNic;
        assert_eq!(nic.refresh_link(), Ok(()));
        assert_eq!(nic.admin_down(), Ok(()));
        assert_eq!(nic.set_promiscuous(true), Ok(()));
        assert_eq!(nic.set_allmulti(true), Ok(()));
        assert_eq!(nic.set_multicast_list(&[[1, 0, 0x5e, 0, 0, 1]]), Ok(()));
    }

    /// `NetStats` is handed around as `Default` in the default `get_stats`;
    /// the derive must stay all-zero.
    #[test]
    fn default_netstats_is_all_zero() {
        let s = NetStats::default();
        assert_eq!(s.rx_bytes + s.rx_packets + s.tx_bytes + s.tx_packets, 0);
        assert_eq!(s.rx_errors + s.rx_dropped + s.tx_errors + s.tx_dropped, 0);
    }

    /// A route with no gateway is on-link, which is a different thing from a
    /// route through 0.0.0.0; the `Option` must survive a clone.
    #[test]
    fn a_route_without_a_gateway_stays_without_one() {
        let r = RouteInfo {
            dst: v4(192, 168, 1, 0, 24),
            gateway: None,
        };
        let c = r.clone();
        assert!(c.gateway.is_none());
        assert_eq!(c.dst, v4(192, 168, 1, 0, 24));
    }

    struct DefaultNic;
    impl Scheme for DefaultNic {
        fn name(&self) -> &str {
            "default-nic"
        }
    }
    impl NetScheme for DefaultNic {
        fn recv(&self, _buf: &mut [u8]) -> DeviceResult<usize> {
            Ok(0)
        }
        fn send(&self, _buf: &[u8]) -> DeviceResult<usize> {
            Ok(0)
        }
        fn get_mac(&self) -> EthernetAddress {
            EthernetAddress::default()
        }
        fn get_ip_address(&self) -> Vec<IpCidr> {
            Vec::new()
        }
        fn poll(&self) -> DeviceResult {
            Ok(())
        }
    }

    struct MockLoopback;
    impl Scheme for MockLoopback {
        fn name(&self) -> &str {
            "loopback"
        }
    }
    impl NetScheme for MockLoopback {
        fn recv(&self, _buf: &mut [u8]) -> DeviceResult<usize> {
            Ok(0)
        }
        fn send(&self, _buf: &[u8]) -> DeviceResult<usize> {
            Ok(0)
        }
        fn get_mac(&self) -> EthernetAddress {
            EthernetAddress::default()
        }
        fn ifname(&self) -> &str {
            "lo"
        }
        fn is_loopback(&self) -> bool {
            true
        }
        fn get_ip_address(&self) -> Vec<IpCidr> {
            Vec::new()
        }
        fn poll(&self) -> DeviceResult {
            Ok(())
        }
    }

    #[test]
    fn ifname_and_is_loopback_contract() {
        let bare = BareNic;
        assert_eq!(bare.ifname(), "bare0");
        assert_eq!(bare.get_ifname(), "bare0");
        assert!(!bare.is_loopback());

        let lo = MockLoopback;
        assert_eq!(lo.ifname(), "lo");
        assert_eq!(lo.get_ifname(), "lo");
        assert!(lo.is_loopback());

        let def = DefaultNic;
        assert_eq!(def.ifname(), "");
        assert_eq!(def.get_ifname(), "");
        assert!(!def.is_loopback());
    }
}
