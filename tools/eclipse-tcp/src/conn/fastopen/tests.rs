//! Fast Open driven as the packetdrill scripts of `tcp/fastopen` drive
//! Linux.

use super::super::*;
use crate::wire::{Options, Segment};
use alloc::vec;
use alloc::vec::Vec;

fn cfg() -> Config {
    Config {
        timestamps: false,
        rmem: [4096, 540000, 15 * 1024 * 1024],
        ..Config::default()
    }
}

fn t(ms: u64) -> Instant {
    Instant::from_millis(ms)
}

fn seg<'a>(seq: u32, flags: u16, ack: u32, options: Options, payload: &'a [u8]) -> Segment<'a> {
    Segment {
        src_port: 8080,
        dst_port: 40000,
        seq: Seq(seq),
        ack: Seq(ack),
        flags,
        window: 5840,
        urgent: 0,
        options,
        payload,
    }
}

fn outs(c: &mut Conn, now: Instant) -> Vec<Out> {
    let mut v = Vec::new();
    while let Some(o) = c.output(now) {
        v.push(o);
        assert!(v.len() < 100);
    }
    v
}

const ISS: u32 = 7_000_000;

fn synack_opts(mss: u16, cookie: Option<&[u8]>) -> Options {
    Options {
        mss: Some(mss),
        sack_perm: true,
        wscale: Some(6),
        fastopen: cookie.map(|c| c.to_vec()),
        ..Options::default()
    }
}

#[test]
fn a_cookie_request_asks_and_hears_the_cookie() {
    // client/nonblocking-sendto.pkt, the warmup:
    // > S 0:0(0) <mss 1460,nop,nop,sackOK,nop,wscale 8,FO,nop,nop>
    let mut c = Conn::connect_fastopen(cfg(), Seq(ISS), t(0), Some((vec![], false)), &[]);
    let o = outs(&mut c, t(0));
    assert_eq!(o.len(), 1);
    assert_eq!(o[0].options.fastopen, Some(vec![]));
    assert_eq!(o[0].len(), 0);
    // < S. 123:123(0) ack 1 <..., FO abcd1234,nop,nop>
    let cookie = [0xab, 0xcd, 0x12, 0x34];
    c.input(
        &seg(
            123,
            SYN | ACK,
            ISS + 1,
            synack_opts(1460, Some(&cookie)),
            &[],
        ),
        t(10),
    );
    let said = c.take_fastopen_said().unwrap();
    assert_eq!(said.cookie, Some((cookie.to_vec(), false)));
    assert_eq!((said.mss, said.syn_drop, said.try_exp), (1460, false, 0));
    assert!(!c.syn_data_acked());
    assert_eq!(c.take_events(), [Event::Connected]);
}

#[test]
fn a_syn_with_data_that_is_taken() {
    // > S 0:1000(1000) <..., FO abcd1234,nop,nop>
    let data = [5u8; 1000];
    let cookie = vec![0xab, 0xcd, 0x12, 0x34];
    let mut c = Conn::connect_fastopen(cfg(), Seq(ISS), t(0), Some((cookie.clone(), false)), &data);
    let o = outs(&mut c, t(0));
    assert_eq!(o.len(), 1);
    assert_eq!((o[0].flags, o[0].len()), (SYN, 1000));
    assert_eq!(o[0].options.fastopen, Some(cookie));
    // < S. 1234:1234(0) ack 1001 <mss 940,..., FO 12345678,nop,nop>
    let fresh = [0x12, 0x34, 0x56, 0x78];
    c.input(
        &seg(
            1234,
            SYN | ACK,
            ISS + 1001,
            synack_opts(940, Some(&fresh)),
            &[],
        ),
        t(50),
    );
    assert_eq!(c.take_events(), [Event::Acked(1000), Event::Connected]);
    assert!(c.syn_data_acked());
    assert_eq!(c.info(t(50)).options & 32, 32, "TCPI_OPT_SYN_DATA");
    let said = c.take_fastopen_said().unwrap();
    assert_eq!(said.mss, 940);
    // > . 1001:1001(0) ack 1
    let o = outs(&mut c, t(50));
    assert_eq!(o.len(), 1);
    assert_eq!(
        (o[0].flags, o[0].seq, o[0].ack),
        (ACK, Seq(ISS + 1001), Seq(1235))
    );
}

#[test]
fn data_the_syn_ack_does_not_take_goes_again_at_once() {
    // client/syn-data-only-syn-acked.pkt: > S 0:700(700), < S. ack 1,
    // > P. 1:701(700) ack 1 and no ACK alone before it.
    let data = [5u8; 700];
    let cookie = vec![0x12, 0x34, 0xab, 0xcd];
    let mut c = Conn::connect_fastopen(cfg(), Seq(ISS), t(0), Some((cookie.clone(), false)), &data);
    outs(&mut c, t(0));
    c.input(
        &seg(0, SYN | ACK, ISS + 1, synack_opts(1040, Some(&cookie)), &[]),
        t(20),
    );
    let o = outs(&mut c, t(20));
    assert_eq!(o.len(), 1);
    assert_eq!(
        (o[0].flags, o[0].seq, o[0].ack, o[0].len()),
        (PSH | ACK, Seq(ISS + 1), Seq(1), 700)
    );
    assert!(!c.syn_data_acked());
    assert_eq!(c.info(t(20)).options & 32, 0);
}

#[test]
fn a_syn_sent_again_is_plain_and_the_data_follows() {
    // client/syn-data-timeout.pkt: +1 > S 0:0(0) <mss 1460,nop,nop,
    // sackOK,nop,wscale 8>, < S. 0:0(0) ack 1, > P. 1:1001(1000) ack 1.
    let data = [5u8; 1000];
    let cookie = vec![0xab, 0xcd, 0x12, 0x34];
    let mut c = Conn::connect_fastopen(cfg(), Seq(ISS), t(0), Some((cookie, false)), &data);
    outs(&mut c, t(0));
    let at = c.poll_at().unwrap();
    c.poll(at);
    let o = outs(&mut c, at);
    assert_eq!(o.len(), 1);
    assert_eq!((o[0].flags, o[0].len()), (SYN, 0));
    assert_eq!(o[0].options.fastopen, None);
    c.input(
        &seg(0, SYN | ACK, ISS + 1, synack_opts(1460, None), &[]),
        at + Duration::from_millis(20),
    );
    let said = c.take_fastopen_said().unwrap();
    assert!(
        said.syn_drop,
        "no cookie and the data not taken after a retry"
    );
    let o = outs(&mut c, at + Duration::from_millis(20));
    assert_eq!(o.len(), 1);
    assert_eq!((o[0].flags, o[0].len()), (PSH | ACK, 1000));
}

#[test]
fn no_cookie_to_a_request_tries_the_old_option() {
    // client/fallback-exp-opt.pkt: FO asked, none given: try_exp 1.
    let mut c = Conn::connect_fastopen(cfg(), Seq(ISS), t(0), Some((vec![], false)), &[]);
    outs(&mut c, t(0));
    c.input(
        &seg(123, SYN | ACK, ISS + 1, synack_opts(1460, None), &[]),
        t(10),
    );
    assert_eq!(c.take_fastopen_said().unwrap().try_exp, 1);
    let mut c = Conn::connect_fastopen(cfg(), Seq(ISS), t(0), Some((vec![], true)), &[]);
    let o = outs(&mut c, t(0));
    assert!(o[0].options.fastopen_exp);
    c.input(
        &seg(123, SYN | ACK, ISS + 1, synack_opts(1460, None), &[]),
        t(10),
    );
    assert_eq!(c.take_fastopen_said().unwrap().try_exp, 2);
}

#[test]
fn a_child_takes_the_syn_s_data_and_sends_before_the_handshake_ends() {
    // server/basic-rw.pkt: < S 0:10(10) <..., FOEXP TFO_COOKIE>,
    // > S. 0:0(0) ack 11, then a write goes as > P. 1:101(100) ack 11.
    let syn_opts = Options {
        mss: Some(1460),
        sack_perm: true,
        fastopen: Some(vec![1; 8]),
        fastopen_exp: true,
        ..Options::default()
    };
    let payload = [9u8; 10];
    let syn = seg(0, SYN, 0, syn_opts, &payload);
    let mut c = Conn::accept(cfg(), Seq(ISS), &syn, t(0));
    c.take_syn_data(&syn);
    assert_eq!(c.take_events(), [Event::Readable, Event::Connected]);
    let o = outs(&mut c, t(0));
    assert_eq!(o.len(), 1);
    assert_eq!((o[0].flags, o[0].ack), (SYN | ACK, Seq(11)));
    assert_eq!(
        o[0].options.fastopen, None,
        "a good cookie is not said again"
    );
    assert_eq!(c.recv_all(), payload.to_vec());
    c.send(&[1u8; 100]);
    let o = outs(&mut c, t(100));
    assert_eq!(o.len(), 1);
    assert_eq!(
        (o[0].flags, o[0].seq, o[0].ack, o[0].len()),
        (PSH | ACK, Seq(ISS + 1), Seq(11), 100)
    );
    assert_eq!(c.info(t(100)).options & 32, 32);
    // server/reset-before-accept.pkt: a RST then resets it.
    c.input(
        &seg(11, RST | ACK, ISS + 1, Options::default(), &[]),
        t(200),
    );
    assert_eq!(c.take_events(), [Event::Reset, Event::Closed]);
}

#[test]
fn a_syn_ack_gives_the_cookie_the_listener_decided() {
    // server/simple1.pkt: > S. 0:0(0) ack 1428933 <..., FOEXP 00abaaabe8e954c2>
    let syn_opts = Options {
        mss: Some(1012),
        fastopen: Some(vec![]),
        fastopen_exp: true,
        ..Options::default()
    };
    let syn = seg(1428932, SYN, 0, syn_opts, &[]);
    let mut c = Conn::accept(cfg(), Seq(ISS), &syn, t(0));
    let cookie = vec![0, 0xab, 0xaa, 0xab, 0xe8, 0xe9, 0x54, 0xc2];
    c.set_synack_cookie(Some((cookie.clone(), true)));
    let o = outs(&mut c, t(0));
    assert_eq!(o[0].options.fastopen, Some(cookie));
    assert!(o[0].options.fastopen_exp);
    // Sent again, the SYN-ACK says no cookie.
    let at = c.poll_at().unwrap();
    c.poll(at);
    let o = outs(&mut c, at);
    assert_eq!(o[0].flags, SYN | ACK);
    assert_eq!(o[0].options.fastopen, None);
}

#[test]
fn an_echo_of_a_time_never_said_resets() {
    // client/synack-data.pkt: < S. ... <TS val 1000000 ecr 9999>: > R 1001:1001(0)
    let cfg = Config {
        timestamps: true,
        ..cfg()
    };
    let mut c = Conn::connect(cfg, Seq(ISS), t(1));
    outs(&mut c, t(1));
    let opts = Options {
        mss: Some(1040),
        timestamp: Some((1000000, 9999)),
        ..Options::default()
    };
    c.input(&seg(0, SYN | ACK, ISS + 1, opts, &[]), t(11));
    let o = outs(&mut c, t(11));
    assert_eq!(o.len(), 1);
    assert_eq!((o[0].flags, o[0].seq), (RST, Seq(ISS + 1)));
    assert_eq!(c.state(), State::SynSent);
}

/// `client/simultaneous-fast-open.pkt`: SYNs with data cross; the
/// SYN-ACK of all we sent ends the handshake, its SYN D-SACKed.
#[test]
fn crossed_syns_with_data() {
    let cookie = vec![0xab, 0xcd, 0x12, 0x34];
    let data = vec![7u8; 1000];
    let mut c = Conn::connect_fastopen(cfg(), Seq(ISS), t(0), Some((cookie, false)), &data);
    let syn = outs(&mut c, t(0));
    assert_eq!(syn[0].len(), 1000);
    let opts = Options {
        mss: Some(1040),
        sack_perm: true,
        wscale: Some(6),
        fastopen: Some(vec![0x87, 0x65, 0x43, 0x21]),
        ..Options::default()
    };
    c.input(&seg(1234, SYN, 0, opts.clone(), &[1u8; 500]), t(5));
    let synack = outs(&mut c, t(5));
    assert_eq!(synack.len(), 1);
    assert_eq!(synack[0].flags & (SYN | ACK), SYN | ACK);
    assert_eq!(synack[0].len(), 0);
    assert_eq!(synack[0].ack, Seq(1235));
    let opts = Options {
        mss: Some(940),
        sack_perm: true,
        wscale: Some(6),
        ..Options::default()
    };
    c.input(&seg(1234, SYN | ACK, ISS + 1001, opts, &[]), t(50));
    assert_eq!(c.state(), State::Established);
    let ack = outs(&mut c, t(50));
    assert_eq!(ack.len(), 1, "{ack:?}");
    assert_eq!(ack[0].seq, Seq(ISS + 1001));
    assert_eq!(ack[0].ack, Seq(1235));
    assert_eq!(ack[0].options.sack.first(), Some(&(Seq(1234), Seq(1235))));
}

#[test]
fn syn_data_not_taken_goes_again_once_and_the_rest_follows() {
    // client/syn-data-only-syn-acked.pkt, the last test: sendto(6000).
    let data = [5u8; 6000];
    let cookie = vec![0x12, 0x34, 0xab, 0xcd];
    let mut c = Conn::connect_fastopen(
        cfg(),
        Seq(ISS),
        t(0),
        Some((cookie.clone(), false)),
        &data[..1420],
    );
    c.send(&data[1420..]);
    let o = outs(&mut c, t(0));
    assert_eq!(o.len(), 1);
    let mut synack = seg(9999, SYN | ACK, ISS + 1, synack_opts(1460, None), &[]);
    synack.window = 65535;
    c.input(&synack, t(20));
    let mut got = Vec::new();
    c.output_each(t(20), |_, o| {
        got.push((o.seq - Seq(ISS), o.len(), o.flags & PSH != 0))
    });
    assert_eq!(
        got,
        [
            (1, 1420, true),
            (1421, 1460, false),
            (2881, 1460, true),
            (4341, 1460, false),
            (5801, 200, true)
        ]
    );
    let info = c.info(t(20));
    assert_eq!((info.retrans, info.unacked), (1, 5));
    let mut got = Vec::new();
    c.output_each(t(25), |_, o| got.push((o.seq - Seq(ISS), o.len())));
    assert_eq!(got, []);
}
