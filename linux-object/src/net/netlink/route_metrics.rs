//! `RTA_METRICS` of a route (`ip route add|change ... mtu lock N advmss N
//! initcwnd N`): told to the stack that sends on the card, for the TCP
//! connections to the route's machines.

use super::{
    for_each_rtattr, iface_de_la_pasarela, parse_route_request, NetlinkMessageHeader, RouteMsg,
};
use core::mem::size_of;
use zcore_drivers::scheme::RouteMetrics;

const RTA_METRICS: u16 = 8;
const RTAX_LOCK: u16 = 1;
const RTAX_MTU: u16 = 2;
const RTAX_ADVMSS: u16 = 8;
const RTAX_INITCWND: u16 = 11;

/// A route that was put in place: its metrics, when it has any, to the
/// card it goes through.
pub(super) fn apply(data: &[u8]) {
    let (Some(m), Some((_, dst, gw, oif))) = (metrics_of(data), parse_route_request(data)) else {
        return;
    };
    let iface = if oif != 0 {
        crate::net::iface_by_linux_ifindex(oif).ok()
    } else {
        gw.as_ref().and_then(iface_de_la_pasarela)
    };
    if let Some(iface) = iface {
        if let Err(e) = iface.set_route_metrics(dst, m) {
            log::debug!("[netlink] route metrics {:?}: {:?}", dst, e);
        }
    }
}

/// The metrics of an `RTM_NEWROUTE` request, when it has any.
pub(super) fn metrics_of(data: &[u8]) -> Option<RouteMetrics> {
    let off = size_of::<NetlinkMessageHeader>() + size_of::<RouteMsg>();
    let mut nested: Option<alloc::vec::Vec<u8>> = None;
    for_each_rtattr(data, off, |kind, payload| {
        if kind & 0x3fff == RTA_METRICS {
            nested = Some(payload.to_vec());
        }
    });
    let nested = nested?;
    let mut m = RouteMetrics::default();
    let mut locks = 0u32;
    for_each_rtattr(&nested, 0, |kind, payload| {
        let Some(word) = payload.get(..4) else {
            return;
        };
        let v = u32::from_ne_bytes([word[0], word[1], word[2], word[3]]);
        match kind {
            RTAX_LOCK => locks = v,
            RTAX_MTU => m.mtu = v,
            RTAX_ADVMSS => m.advmss = v,
            RTAX_INITCWND => m.initcwnd = v,
            _ => {}
        }
    });
    m.mtu_locked = locks & (1 << RTAX_MTU) != 0;
    (m != RouteMetrics::default()).then_some(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attr(kind: u16, payload: &[u8]) -> alloc::vec::Vec<u8> {
        let len = 4 + payload.len();
        let mut a = alloc::vec::Vec::new();
        a.extend_from_slice(&(len as u16).to_ne_bytes());
        a.extend_from_slice(&kind.to_ne_bytes());
        a.extend_from_slice(payload);
        while a.len() % 4 != 0 {
            a.push(0);
        }
        a
    }

    #[test]
    fn mtu_lock_advmss_and_initcwnd_are_read() {
        let mut nested = attr(RTAX_LOCK, &(1u32 << RTAX_MTU).to_ne_bytes());
        nested.extend(attr(RTAX_MTU, &640u32.to_ne_bytes()));
        nested.extend(attr(RTAX_ADVMSS, &600u32.to_ne_bytes()));
        nested.extend(attr(RTAX_INITCWND, &11u32.to_ne_bytes()));
        let mut data = alloc::vec![0u8; size_of::<NetlinkMessageHeader>() + size_of::<RouteMsg>()];
        data.extend(attr(RTA_METRICS, &nested));
        let len = data.len() as u32;
        data[..4].copy_from_slice(&len.to_ne_bytes());
        let m = metrics_of(&data).expect("metrics");
        assert_eq!(
            m,
            RouteMetrics {
                mtu: 640,
                mtu_locked: true,
                advmss: 600,
                initcwnd: 11
            }
        );
    }
}
