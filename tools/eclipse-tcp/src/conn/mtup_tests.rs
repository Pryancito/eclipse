//! A route's MTU and MTU probing, as `mtu_probe/basic-v4.pkt` drives
//! Linux.

use super::*;

/// The segments as packetdrill sees them with GSO off: `(seq, len, PSH)`,
/// relative to the ISS.
fn sent(o: &[Out]) -> Vec<(u32, usize, bool)> {
    o.iter()
        .filter(|o| o.len() > 0)
        .map(|o| ((o.seq - Seq(ISS)) as u32, o.len(), o.flags & PSH != 0))
        .collect()
}

#[test]
fn a_probe_larger_than_the_mss_goes_once_the_route_carries_more() {
    // tcp_mtu_probing=2, tcp_base_mss=512, and
    // `ip route change ... advmss 600 mtu lock 640 initcwnd 11`.
    let mut cfg = Config {
        mtu_probing: 2,
        base_mss: 512,
        timestamps: false,
        sack: false,
        ..cfg()
    };
    RouteMetrics {
        mtu: 640,
        mtu_locked: true,
        advmss: 600,
        initcwnd: 11,
    }
    .apply(&mut cfg);
    // < S 0:0(0) win 50000 <mss 1460,nop,wscale 0>
    let syn_opts = Options {
        mss: Some(1460),
        wscale: Some(0),
        ..Options::default()
    };
    let mut c = Conn::accept(cfg, Seq(ISS), &seg(0, SYN, 0, 50000, syn_opts, &[]), t(100));
    let o = outs(&mut c, t(100));
    // > S. 0:0(0) ack 1 win 65535 <mss 600,nop,wscale 8>
    assert_eq!(o[0].options.mss, Some(600));
    c.input(
        &seg(1, ACK, ISS + 1, 50000, Options::default(), &[]),
        t(100),
    );
    assert_eq!(c.send_mss(), 600);
    // `ip route change ... advmss 1460 mtu lock 1500`, then a write of
    // 4000: a probe of 986 first, the rest at the old MSS in a GSO packet
    // of half the window, and the tail.
    c.set_route_mtu(1500);
    assert_eq!(c.send(&[7u8; 4000]), 4000);
    let o = outs(&mut c, t(300));
    assert_eq!(
        sent(&o),
        [
            (1, 986, false),
            (987, 600, false),
            (1587, 600, false),
            (2187, 600, false),
            (2787, 600, false),
            (3387, 600, true),
            (3987, 14, true),
        ]
    );
    // < . 1:1(0) ack 4001: the probe arrived, and the next write goes
    // at its size.
    c.input(
        &seg(1, ACK, ISS + 4001, 50000, Options::default(), &[]),
        t(300),
    );
    assert_eq!(c.send(&[7u8; 2000]), 2000);
    let o = outs(&mut c, t(400));
    assert_eq!(
        sent(&o),
        [(4001, 986, false), (4987, 986, false), (5973, 28, true)]
    );
}
