//! ECN, as packetdrill's `ecn/`, `cwnd_moderation/…-ecn-…` and
//! `fastopen/server/pure-syn-data.pkt` scripts drive Linux.

use super::ecn::{CE, ECT0, NOT_ECT};
use super::*;
use crate::wire::{CWR, ECE};

fn peer_syn_opts() -> Options {
    Options {
        mss: Some(1000),
        wscale: Some(6),
        sack_perm: true,
        ..Options::default()
    }
}

#[test]
fn ecn_uses_ect0() {
    // ecn/ecn-uses-ect0.pkt, tcp_ecn=1.
    let mut c = Conn::connect(Config { ecn: 1, ..cfg() }, Seq(ISS), t(0));
    let o = outs(&mut c, t(2));
    assert_eq!(o[0].flags, SYN | ECE | CWR, "> SEW");
    assert_eq!(o[0].ecn, NOT_ECT);
    c.input(
        &seg(0, SYN | ACK | ECE, ISS + 1, 32767, peer_syn_opts(), &[]),
        t(4),
    );
    let o = outs(&mut c, t(4));
    assert_eq!((o[0].flags, o[0].ecn), (ACK, NOT_ECT), "> . 1:1(0)");
    assert_eq!(c.info(t(4)).options & 8, 8, "TCPI_OPT_ECN");
    c.send(&[7u8; 1000]);
    let o = outs(&mut c, t(6));
    assert_eq!((o[0].flags, o[0].ecn), (PSH | ACK, ECT0), "> [ect0] P.");
}

#[test]
fn a_synack_without_ece_or_with_cwr_says_no() {
    for flags in [SYN | ACK, SYN | ACK | ECE | CWR] {
        let mut c = Conn::connect(Config { ecn: 1, ..cfg() }, Seq(ISS), t(0));
        outs(&mut c, t(0));
        c.input(&seg(0, flags, ISS + 1, 32767, peer_syn_opts(), &[]), t(4));
        outs(&mut c, t(4));
        c.send(&[7u8; 1000]);
        assert_eq!(outs(&mut c, t(6))[0].ecn, NOT_ECT);
    }
}

#[test]
fn a_syn_sent_again_does_not_ask() {
    let mut c = Conn::connect(Config { ecn: 1, ..cfg() }, Seq(ISS), t(0));
    outs(&mut c, t(0));
    c.poll(t(1000));
    assert_eq!(outs(&mut c, t(1000))[0].flags, SYN);
}

#[test]
fn a_listener_agrees_when_tcp_ecn_is_not_0() {
    // fastopen/server/pure-syn-data.pkt, its two last parts.
    let syn = seg(0, SYN | ECE | CWR, 0, 32792, peer_syn_opts(), &[]);
    for (ecn, want) in [(0, SYN | ACK), (2, SYN | ACK | ECE), (1, SYN | ACK | ECE)] {
        let mut c = Conn::accept(Config { ecn, ..cfg() }, Seq(1234), &syn, t(0));
        assert_eq!(outs(&mut c, t(0))[0].flags, want, "tcp_ecn={ecn}");
    }
    // Only asked with both.
    let syn = seg(0, SYN | ECE, 0, 32792, peer_syn_opts(), &[]);
    let mut c = Conn::accept(cfg(), Seq(1234), &syn, t(0));
    assert_eq!(outs(&mut c, t(0))[0].flags, SYN | ACK);
}

/// A connection of a listener that agreed (tcp_ecn=2), the peer's MSS
/// 1000, established at 200 ms.
fn agreed() -> Conn {
    let mut cfg = cfg();
    cfg.timestamps = false;
    let opts = Options {
        mss: Some(1000),
        wscale: Some(7),
        sack_perm: true,
        ..Options::default()
    };
    let syn = seg(0, SYN | ECE | CWR, 0, 32792, opts, &[]);
    let mut c = Conn::accept(cfg, Seq(0), &syn, t(100));
    assert_eq!(outs(&mut c, t(100))[0].flags, SYN | ACK | ECE);
    c.input(&seg(1, ACK, 1, 320, Options::default(), &[]), t(200));
    c.take_events();
    c
}

#[test]
fn cwnd_moderation_ecn_enter_cwr_no_moderation_700() {
    // cwnd_moderation/cwnd-moderation-ecn-enter-cwr-no-moderation-700.pkt
    let mut c = agreed();
    c.send(&[0u8; 4000]);
    let o = outs(&mut c, t(200));
    assert!(o.iter().all(|o| o.ecn == ECT0));
    assert_eq!(c.info(t(205)).snd_cwnd, 10);
    c.input(
        &seg(1, ACK | ECE, 1001, 320, Options::default(), &[]),
        t(300),
    );
    let i = c.info(t(305));
    assert_eq!((i.ca_state, i.snd_cwnd), (2, 4), "TCP_CA_CWR");
}

#[test]
fn the_first_new_data_after_ece_says_cwr() {
    let mut c = agreed();
    c.send(&[0u8; 4000]);
    outs(&mut c, t(200));
    c.input(
        &seg(1, ACK | ECE, 1001, 320, Options::default(), &[]),
        t(300),
    );
    c.send(&[0u8; 2000]);
    let o = outs(&mut c, t(300));
    assert!(!o.is_empty());
    assert_eq!(o[0].flags & CWR, CWR);
    assert!(o[1..].iter().all(|o| o.flags & CWR == 0));
}

#[test]
fn ce_has_every_segment_say_ece_until_cwr() {
    let mut c = agreed();
    c.set_arrival_ecn(CE);
    c.input(
        &seg(1, ACK | PSH, 1, 320, Options::default(), &[1u8; 100]),
        t(300),
    );
    let o = outs(&mut c, t(300));
    assert_eq!(o.len(), 1, "acknowledged at once");
    assert_eq!(o[0].flags & ECE, ECE);
    c.set_arrival_ecn(ECT0);
    c.input(
        &seg(101, ACK | PSH, 1, 320, Options::default(), &[1u8; 100]),
        t(310),
    );
    c.poll(t(400));
    assert_eq!(outs(&mut c, t(400))[0].flags & ECE, ECE, "still");
    c.input(
        &seg(
            201,
            ACK | PSH | CWR,
            1,
            320,
            Options::default(),
            &[1u8; 100],
        ),
        t(410),
    );
    let o = outs(&mut c, t(410));
    assert_eq!(o[0].flags & ECE, 0);
    assert_eq!(c.info(t(410)).options & 24, 24, "ECN and ECN_SEEN");
}
