//! Connections driven segment by segment, as packetdrill drives Linux:
//! the scripts these follow are named.

use super::*;
use crate::wire::{self, Options, Segment};
use alloc::vec;
use alloc::vec::Vec;

fn cfg() -> Config {
    Config {
        // `defaults.sh`: tcp_rmem's most is 15 MiB.
        rmem: [4096, 540000, 15 * 1024 * 1024],
        ..Config::default()
    }
}

fn t(ms: u64) -> Instant {
    Instant::from_millis(ms)
}

/// A segment from the peer: `seq` and `ack` relative to the starts.
pub(super) fn seg<'a>(
    seq: u32,
    flags: u16,
    ack: u32,
    window: u16,
    options: Options,
    payload: &'a [u8],
) -> Segment<'a> {
    Segment {
        src_port: 8080,
        dst_port: 40000,
        seq: Seq(seq),
        ack: Seq(ack),
        flags,
        window,
        urgent: 0,
        options,
        payload,
    }
}

fn outs(c: &mut Conn, now: Instant) -> Vec<Out> {
    let v = c.output_all(now);
    assert!(v.len() < 100, "a connection that never stops sending");
    v
}

pub(super) const ISS: u32 = 1_000_000;

#[test]
fn close_local_close_then_remote_fin() {
    // tcp/close/close-local-close-then-remote-fin.pkt
    let mut c = Conn::connect(cfg(), Seq(ISS), t(0));
    let o = outs(&mut c, t(10));
    assert_eq!(o.len(), 1);
    assert_eq!(o[0].flags, SYN);
    let opts = &o[0].options;
    assert_eq!(opts.mss, Some(1460));
    assert!(opts.sack_perm);
    assert!(opts.timestamp.is_some());
    assert_eq!(opts.wscale, Some(8));
    // < S. 0:0(0) ack 1 win 32768 <mss 1000,nop,wscale 6,nop,nop,sackOK>
    let peer = Options {
        mss: Some(1000),
        wscale: Some(6),
        sack_perm: true,
        ..Options::default()
    };
    c.input(&seg(0, SYN | ACK, ISS + 1, 32768, peer, &[]), t(10));
    assert_eq!(c.take_events(), [Event::Connected]);
    let o = outs(&mut c, t(10));
    assert_eq!(o.len(), 1, "the third packet at once");
    assert_eq!(
        (o[0].flags, o[0].seq, o[0].ack),
        (ACK, Seq(ISS + 1), Seq(1))
    );
    assert_eq!(o[0].options.timestamp, None, "the peer has no timestamps");
    assert_eq!(c.send_mss(), 1000);
    // write(3, ..., 1000) = 1000: > P. 1:1001(1000) ack 1
    assert_eq!(c.send(&[7u8; 1000]), 1000);
    let o = outs(&mut c, t(10));
    assert_eq!(o.len(), 1);
    assert_eq!(
        (o[0].flags, o[0].seq, o[0].payload.len()),
        (PSH | ACK, Seq(ISS + 1), 1000)
    );
    c.input(
        &seg(1, ACK, ISS + 1001, 257, Options::default(), &[]),
        t(10),
    );
    assert_eq!(c.take_events(), [Event::Acked(1000)]);
    // close: > F. 1001:1001(0) ack 1
    c.close();
    let o = outs(&mut c, t(10));
    assert_eq!(o.len(), 1);
    assert_eq!((o[0].flags, o[0].seq), (FIN | ACK, Seq(ISS + 1001)));
    c.input(
        &seg(1, ACK, ISS + 1002, 257, Options::default(), &[]),
        t(10),
    );
    assert_eq!(c.state(), State::FinWait2);
    // < F. 1:1(0) ack 1002: > . 1002:1002(0) ack 2
    c.input(
        &seg(1, FIN | ACK, ISS + 1002, 257, Options::default(), &[]),
        t(10),
    );
    assert_eq!(c.take_events(), [Event::Eof]);
    let o = outs(&mut c, t(10));
    assert_eq!(o.len(), 1);
    assert_eq!(
        (o[0].flags, o[0].seq, o[0].ack),
        (ACK, Seq(ISS + 1002), Seq(2))
    );
    assert_eq!(c.state(), State::TimeWait);
    c.poll(t(10) + TIME_WAIT);
    assert_eq!(c.state(), State::Closed);
}

#[test]
fn a_passive_open_answers_only_what_was_offered() {
    // tcp/blocking/blocking-read.pkt: < S 0:0(0) win 32792 <mss 1000,nop,wscale 7>
    let syn_opts = Options {
        mss: Some(1000),
        wscale: Some(7),
        ..Options::default()
    };
    let syn = seg(0, SYN, 0, 32792, syn_opts, &[]);
    let mut c = Conn::accept(cfg(), Seq(ISS), &syn, t(100));
    let o = outs(&mut c, t(100));
    assert_eq!(o.len(), 1);
    // > S. 0:0(0) ack 1 <mss 1460,nop,wscale 8>
    assert_eq!((o[0].flags, o[0].ack), (SYN | ACK, Seq(1)));
    assert_eq!(
        wire::write_options(&o[0].options),
        [2, 4, 0x05, 0xb4, 1, 3, 3, 8]
    );
    c.input(&seg(1, ACK, ISS + 1, 257, Options::default(), &[]), t(200));
    assert_eq!(c.take_events(), [Event::Connected]);
    assert!(outs(&mut c, t(200)).is_empty());
    // < P. 1:2001(2000) ack 1: > . 1:1(0) ack 2001 at once
    let data = [1u8; 2000];
    c.input(
        &seg(1, PSH | ACK, ISS + 1, 257, Options::default(), &data),
        t(300),
    );
    assert_eq!(c.take_events(), [Event::Readable]);
    let o = outs(&mut c, t(300));
    assert_eq!(o.len(), 1);
    assert_eq!((o[0].flags, o[0].ack), (ACK, Seq(2001)));
    assert_eq!(c.recv_all().len(), 2000);
}

#[test]
fn syns_go_again_at_one_two_and_four_seconds_then_give_up() {
    let mut c = Conn::connect(
        Config {
            syn_retries: 2,
            ..cfg()
        },
        Seq(ISS),
        t(0),
    );
    assert_eq!(outs(&mut c, t(0)).len(), 1);
    assert_eq!(c.poll_at(), Some(t(1000)));
    c.poll(t(1000));
    assert_eq!(outs(&mut c, t(1000))[0].flags, SYN);
    assert_eq!(c.poll_at(), Some(t(3000)));
    c.poll(t(3000));
    assert_eq!(outs(&mut c, t(3000))[0].flags, SYN);
    assert_eq!(c.poll_at(), Some(t(7000)));
    c.poll(t(7000));
    assert_eq!(c.take_events(), [Event::TimedOut, Event::Closed]);
    assert!(outs(&mut c, t(7000)).is_empty());
}

#[test]
fn a_reset_to_a_syn_is_a_refusal() {
    let mut c = Conn::connect(cfg(), Seq(ISS), t(0));
    outs(&mut c, t(0));
    c.input(
        &seg(0, RST | ACK, ISS + 1, 0, Options::default(), &[]),
        t(5),
    );
    assert_eq!(c.take_events(), [Event::Refused, Event::Closed]);
    assert_eq!(c.state(), State::Closed);
}

pub(super) fn established(peer_ts: bool) -> Conn {
    let syn_opts = Options {
        mss: Some(1460),
        wscale: Some(7),
        sack_perm: true,
        timestamp: peer_ts.then_some((100, 0)),
        ..Options::default()
    };
    let syn = seg(0, SYN, 0, 65535, syn_opts, &[]);
    let mut c = Conn::accept(cfg(), Seq(ISS), &syn, t(0));
    outs(&mut c, t(0));
    let ts = peer_ts.then_some((110, 0));
    c.input(
        &seg(
            1,
            ACK,
            ISS + 1,
            257,
            Options {
                timestamp: ts,
                ..Options::default()
            },
            &[],
        ),
        t(50),
    );
    c.take_events();
    c
}

#[test]
fn after_the_quick_acks_one_segment_waits_for_the_delayed_ack() {
    let mut c = established(false);
    let one = [0u8; 100];
    let mut at = 100;
    let mut seq = 1;
    for _ in 0..QUICKACKS_MAX {
        c.input(
            &seg(seq, ACK, ISS + 1, 257, Options::default(), &one),
            t(at),
        );
        assert_eq!(outs(&mut c, t(at)).len(), 1, "a quick ACK");
        seq += 100;
        at += 10;
    }
    c.input(
        &seg(seq, ACK, ISS + 1, 257, Options::default(), &one),
        t(at),
    );
    assert!(outs(&mut c, t(at)).is_empty(), "this one waits");
    assert_eq!(c.poll_at(), Some(t(at) + DELACK_MIN));
    c.poll(t(at) + DELACK_MIN);
    assert_eq!(outs(&mut c, t(at) + DELACK_MIN).len(), 1);
}

#[test]
fn timestamps_are_echoed_and_time_the_round_trip() {
    let mut c = established(true);
    assert_eq!(c.send_mss(), 1460 - 12);
    c.send(&[5u8; 100]);
    let o = outs(&mut c, t(1000));
    assert_eq!(o.len(), 1);
    let (val, ecr) = o[0].options.timestamp.unwrap();
    assert_eq!(ecr, 110);
    c.input(
        &seg(
            1,
            ACK,
            ISS + 101,
            257,
            Options {
                timestamp: Some((120, val)),
                ..Options::default()
            },
            &[],
        ),
        t(1100),
    );
    assert_eq!(c.take_events(), [Event::Acked(100)]);
    // The handshake's 50 ms (`tcp_synack_rtt_meas`), then 100 ms:
    // srtt 50 + 50/8, rto = srtt + 200.
    assert_eq!(c.rto, Duration::from_micros(256_250));
}

#[test]
fn a_lost_segment_goes_again_after_the_timeout_and_the_window_shrinks() {
    let mut c = established(false);
    // No loss probe before the timeout.
    c.cfg.tlp = false;
    c.send(&[1u8; 3000]);
    let o = outs(&mut c, t(100));
    assert_eq!(o.len(), 3);
    // The handshake took 50 ms: rto = 50 + 200.
    assert_eq!(c.poll_at(), Some(t(350)));
    c.poll(t(350));
    let o = outs(&mut c, t(350));
    assert_eq!(o.len(), 1, "cwnd is one segment after a timeout");
    assert_eq!(o[0].seq, Seq(ISS + 1));
    assert_eq!(c.poll_at(), Some(t(350 + 500)), "backed off twice as long");
}

#[test]
fn three_sacks_above_a_hole_send_it_again() {
    let mut c = established(false);
    c.send(&[1u8; 1460 * 5]);
    assert_eq!(outs(&mut c, t(100)).len(), 5);
    for i in 3..=5 {
        let sack = vec![(Seq(ISS + 1 + 1460 * 2), Seq(ISS + 1 + 1460 * i))];
        let opts = Options {
            sack,
            ..Options::default()
        };
        c.input(&seg(1, ACK, ISS + 1 + 1460, 257, opts, &[]), t(150));
    }
    let o = outs(&mut c, t(150));
    assert_eq!(o.len(), 1, "the hole, and nothing new: cwnd is full");
    assert_eq!(o[0].seq, Seq(ISS + 1 + 1460));
    assert_eq!(o[0].payload.len(), 1460);
}

#[test]
fn nagle_holds_a_short_segment_while_one_is_in_flight() {
    let mut c = established(false);
    c.send(&[1u8; 10]);
    assert_eq!(outs(&mut c, t(100)).len(), 1);
    c.send(&[2u8; 10]);
    assert!(outs(&mut c, t(100)).is_empty());
    c.input(&seg(1, ACK, ISS + 11, 257, Options::default(), &[]), t(150));
    let o = outs(&mut c, t(150));
    assert_eq!(o.len(), 1);
    assert_eq!(o[0].payload, vec![2u8; 10]);
}

#[test]
fn out_of_order_bytes_wait_for_the_hole() {
    let mut c = established(false);
    c.input(
        &seg(101, ACK, ISS + 1, 257, Options::default(), &[2u8; 100]),
        t(100),
    );
    let o = outs(&mut c, t(100));
    assert_eq!(o[0].ack, Seq(1), "a duplicate ACK at once");
    c.input(
        &seg(1, ACK, ISS + 1, 257, Options::default(), &[1u8; 100]),
        t(110),
    );
    let o = outs(&mut c, t(110));
    assert_eq!(o.last().unwrap().ack, Seq(201));
    let got = c.recv_all();
    assert_eq!(got.len(), 200);
    assert_eq!(got[99], 1);
    assert_eq!(got[100], 2);
}

#[test]
fn a_reset_in_the_window_but_not_exact_gets_a_challenge_ack() {
    let mut c = established(false);
    c.input(&seg(50, RST, 0, 0, Options::default(), &[]), t(100));
    assert_eq!(c.state(), State::Established);
    assert_eq!(outs(&mut c, t(100)).len(), 1);
    c.input(&seg(1, RST, 0, 0, Options::default(), &[]), t(100));
    assert_eq!(c.take_events(), [Event::Reset, Event::Closed]);
}

#[test]
fn the_window_scale_says_the_largest_buffer() {
    assert_eq!(initial_wscale(6291456), 7);
    assert_eq!(initial_wscale(15 * 1024 * 1024), 8);
    assert_eq!(initial_wscale(65535), 0);
}

#[test]
fn psh_where_linux_says_it() {
    // tcp/fast_recovery/prr-ss-30pkt-lost-1_4-11_16.pkt: write(20000),
    // > P. 1:10001(10000), and then single segments say no PSH.
    let mut c = established(false);
    c.send(&[0u8; 20000]);
    let o = c.output_all(t(100));
    assert_eq!(o.len(), 10, "the initial window");
    // At this rate `tcp_tso_autosize` makes GSO packets of
    // `tcp_min_tso_segs` (2): each says PSH on its last segment.
    for (i, o) in o.iter().enumerate() {
        assert_eq!(o.flags & PSH != 0, i % 2 == 1, "segment {i}");
    }
    c.input(
        &seg(1, ACK, ISS + 1 + 1460, 257, Options::default(), &[]),
        t(150),
    );
    let o = c.output_all(t(150));
    assert!(!o.is_empty());
    assert_eq!(o[0].flags & PSH, 0, "{:?}", o[0].flags);
    // The end of the write says it, alone too.
    let mut c = established(false);
    c.send(&[0u8; 100]);
    assert_eq!(c.output_all(t(100))[0].flags, PSH | ACK);
}

#[test]
fn tcp_info_says_what_linux_says() {
    let mut c = established(true);
    let i = c.info(t(50));
    assert_eq!(
        (i.state, i.options, i.snd_wscale, i.rcv_wscale),
        (1, 7, 7, 8)
    );
    assert_eq!(i.snd_mss, 1448);
    assert_eq!(i.snd_cwnd, 10);
    c.send(&[0u8; 3000]);
    let o = c.output_all(t(100));
    let i = c.info(t(100));
    assert_eq!(i.unacked, 3);
    assert_eq!(i.bytes_sent, 3000);
    assert_eq!(i.data_segs_out, 3);
    let (val, _) = o[2].options.timestamp.unwrap();
    c.input(
        &seg(
            1,
            ACK,
            ISS + 3001,
            257,
            Options {
                timestamp: Some((130, val)),
                ..Options::default()
            },
            &[],
        ),
        t(140),
    );
    let i = c.info(t(150));
    // The SYN counts, as on Linux (`tcp_snd_una_update`).
    assert_eq!((i.unacked, i.bytes_acked), (0, 3001));
    assert_eq!(i.last_ack_recv, 10);
    let b = i.bytes();
    assert_eq!(b.len(), INFO_LEN);
    assert_eq!(b[0], 1);
    assert_eq!(
        u32::from_ne_bytes(b[16..20].try_into().unwrap()),
        1448,
        "snd_mss at 16"
    );
    assert_eq!(
        u32::from_ne_bytes(b[80..84].try_into().unwrap()),
        i.snd_cwnd,
        "snd_cwnd at 80"
    );
    assert_eq!(
        u64::from_ne_bytes(b[120..128].try_into().unwrap()),
        3001,
        "bytes_acked at 120"
    );
    assert_eq!(
        u64::from_ne_bytes(b[200..208].try_into().unwrap()),
        3000,
        "bytes_sent at 200"
    );
}

#[test]
fn reading_a_full_window_says_it_open_at_once() {
    let mut c = established(false);
    let mut seq = 1u32;
    let mut at = 100;
    // The peer sends up to the right edge it was told, as a sender does.
    let mut edge: u32 = 1 + 65535;
    for _ in 0..10_000 {
        let n = edge.saturating_sub(seq).min(1000);
        if n == 0 {
            break;
        }
        c.input(
            &seg(
                seq,
                ACK,
                ISS + 1,
                257,
                Options::default(),
                &[7u8; 1000][..n as usize],
            ),
            t(at),
        );
        seq += n;
        at += 1;
        for o in outs(&mut c, t(at)) {
            edge = o.ack.0 + ((o.window as u32) << 8);
        }
    }
    assert!(c.recv_queue() > 0);
    assert!(outs(&mut c, t(at)).is_empty());
    c.recv_all();
    let o = outs(&mut c, t(at));
    assert_eq!(
        o.len(),
        1,
        "a window update, not a wait for the persist probe"
    );
    assert!(o[0].window > 0);
}

#[test]
fn output_each_says_what_output_all_says() {
    for by_ref in [false, true] {
        let (mut a, mut b) = (established(false), established(false));
        a.set_payload_by_reference(by_ref);
        b.set_payload_by_reference(by_ref);
        for n in [100usize, 1448 * 3, 1448, 70_000, 5] {
            let bytes: Vec<u8> = (0..n).map(|i| i as u8).collect();
            a.send(&bytes);
            b.send(&bytes);
        }
        let all: Vec<(Out, Vec<u8>)> = a
            .output_all(t(60))
            .into_iter()
            .map(|o| {
                let (x, y) = a.payload_of(&o);
                let p = [x, y].concat();
                (o, p)
            })
            .collect();
        let mut each = Vec::new();
        b.output_each(t(60), |c, o| {
            let (x, y) = c.payload_of(o);
            each.push((o.clone(), [x, y].concat()));
        });
        assert_eq!(all.len(), each.len());
        assert!(!all.is_empty());
        for ((o1, p1), (o2, p2)) in all.iter().zip(&each) {
            assert_eq!((o1.seq, o1.flags, o1.window), (o2.seq, o2.flags, o2.window));
            assert_eq!(p1, p2);
            assert_eq!(p1.len(), o1.len());
        }
    }
}

#[path = "accept_tests.rs"]
mod accept_tests;
#[path = "ecn_tests.rs"]
mod ecn_tests;
#[path = "mtup_tests.rs"]
mod mtup_tests;
#[path = "sack_tests.rs"]
mod sack_tests;

/// `slow_start/slow-start-after-idle.pkt`: a window of 36 idle for two
/// seconds starts again from 10 (`tcp_cwnd_restart`), and the first GSO
/// packet is half of it.
#[test]
fn a_window_idle_for_longer_than_an_rto_starts_again() {
    let mut c = established(false);
    // As the script sets it.
    c.cfg.min_tso_segs = 10;
    c.cwnd = 36;
    let rto = c.rto;
    let data = vec![0u8; 20000];
    assert_eq!(c.send(&data), 20000);
    let at = t(50) + rto + rto + rto;
    let sent = c.output_all(at);
    assert_eq!(c.cwnd, 10);
    assert_eq!(sent.len(), 10);
    assert!(sent[4].flags & PSH != 0, "a GSO packet of half the window");
    assert!(c.ssthresh >= 27);
}

#[test]
fn a_window_idle_for_less_than_an_rto_is_kept() {
    let mut c = established(false);
    c.cwnd = 36;
    let data = vec![0u8; 20000];
    c.send(&data);
    c.output_all(t(60));
    assert_eq!(c.cwnd, 36);
}

/// `eor/no-coalesce-small.pkt`: a send with `MSG_EOR` ends its segment;
/// the next write starts a new one.
#[test]
fn a_record_ends_its_segment() {
    let syn_opts = Options {
        mss: Some(1000),
        wscale: Some(10),
        sack_perm: true,
        ..Options::default()
    };
    let syn = seg(0, SYN, 0, 32792, syn_opts, &[]);
    let mut c = Conn::accept(cfg(), Seq(ISS), &syn, t(0));
    outs(&mut c, t(0));
    c.input(&seg(1, ACK, ISS + 1, 514, Options::default(), &[]), t(10));
    c.send(&vec![0u8; 10400]);
    c.send(&vec![0u8; 400]);
    c.mark_eor();
    c.send(&vec![0u8; 10000]);
    let first = c.output_all(t(10));
    assert_eq!(first.iter().map(|o| o.len()).sum::<usize>(), 10000);
    c.input(
        &seg(1, ACK, ISS + 10001, 514, Options::default(), &[]),
        t(11),
    );
    let next = c.output_all(t(11));
    assert_eq!(next[0].len(), 800, "the record, alone");
    assert_eq!(next[0].seq, Seq(ISS + 10001));
    assert_eq!(next[1].seq, Seq(ISS + 10801));
}

/// `ioctl/ioctl-siocinq-fin.pkt`: data with the FIN, after data read.
#[test]
fn data_with_the_fin_is_taken() {
    let syn_opts = Options {
        mss: Some(1000),
        sack_perm: true,
        ..Options::default()
    };
    let syn = seg(0, SYN, 0, 20000, syn_opts, &[]);
    let mut c = Conn::accept(cfg(), Seq(ISS), &syn, t(0));
    outs(&mut c, t(0));
    c.input(
        &seg(1, ACK, ISS + 1, 20000, Options::default(), &[]),
        t(100),
    );
    c.input(
        &seg(1, ACK | PSH, ISS + 1, 257, Options::default(), &[1u8; 1000]),
        t(100),
    );
    let a = outs(&mut c, t(100));
    assert_eq!(a.last().unwrap().ack, Seq(1001), "{a:?}");
    let mut buf = [0u8; 1000];
    assert_eq!(c.recv(&mut buf), 1000);
    let w = outs(&mut c, t(120));
    assert!(w.is_empty(), "no window update: {w:?}");
    c.input(
        &seg(
            1001,
            ACK | PSH | FIN,
            ISS + 1,
            257,
            Options::default(),
            &[2u8; 1000],
        ),
        t(190),
    );
    let b = outs(&mut c, t(190));
    assert_eq!(b.last().unwrap().ack, Seq(2002), "{b:?}");
}

/// `nagle/sockopt_cork_nodelay.pkt`.
#[test]
fn the_cork_holds_short_segments_until_taken_off_or_pushed() {
    let syn_opts = Options {
        mss: Some(1000),
        wscale: Some(7),
        ..Options::default()
    };
    let syn = seg(0, SYN, 0, 32792, syn_opts, &[]);
    let mut c = Conn::accept(cfg(), Seq(ISS), &syn, t(0));
    outs(&mut c, t(0));
    c.input(&seg(1, ACK, ISS + 1, 257, Options::default(), &[]), t(10));
    c.set_cork(true);
    c.send(&[0u8; 40]);
    assert!(outs(&mut c, t(10)).is_empty());
    c.send(&[0u8; 40]);
    assert!(outs(&mut c, t(60)).is_empty());
    c.set_cork(false);
    let o = outs(&mut c, t(70));
    assert_eq!((o.len(), o[0].len()), (1, 80));
    assert!(o[0].flags & PSH != 0);
    c.input(&seg(1, ACK, ISS + 81, 257, Options::default(), &[]), t(80));
    c.set_cork(true);
    c.send(&[0u8; 40]);
    c.send(&[0u8; 40]);
    assert!(outs(&mut c, t(130)).is_empty());
    c.set_nodelay(true);
    let o = outs(&mut c, t(140));
    assert_eq!((o.len(), o[0].len()), (1, 80));
    c.input(
        &seg(1, ACK, ISS + 161, 257, Options::default(), &[]),
        t(150),
    );
    c.set_more(true);
    c.send(&[0u8; 40]);
    c.send(&[0u8; 40]);
    assert!(outs(&mut c, t(200)).is_empty());
    c.set_nodelay(true);
    let o = outs(&mut c, t(210));
    assert_eq!((o.len(), o[0].len()), (1, 80));
    assert_eq!(o[0].flags & PSH, 0, "MSG_MORE marks no push");
}

/// `user_timeout/user_timeout.pkt`: data for a socket the program closed
/// is answered with a reset.
#[test]
fn data_after_the_program_closed_resets() {
    let mut c = established(false);
    c.close_orphan();
    let fin = outs(&mut c, t(100));
    assert!(fin[0].flags & FIN != 0);
    c.input(&seg(1, ACK, ISS + 1, 257, Options::default(), b"x"), t(200));
    let r = outs(&mut c, t(200));
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].flags, RST);
    assert_eq!(r[0].seq, Seq(ISS + 1));
    assert_eq!(c.state(), State::Closed);
}

#[test]
fn a_syn_with_data_too_long_for_the_way_goes_again_plain() {
    // fastopen/client/syn-data-icmp-unreach-frag-needed.pkt
    let cfg = Config {
        timestamps: false,
        ..cfg()
    };
    let mut c = Conn::connect_fastopen(
        cfg,
        Seq(ISS),
        t(0),
        Some((vec![0xab; 4], false)),
        &[7u8; 1000],
    );
    let o = outs(&mut c, t(0));
    assert_eq!(
        (o.len(), o[0].len(), o[0].options.mss),
        (1, 1000, Some(1460))
    );
    assert!(c.icmp_in_window(ISS));
    assert!(!c.icmp_in_window(ISS + 5000));
    // mtu 800: the SYN goes again at once, plain, saying the MSS of the way.
    c.path_mss(800 - 40, t(10));
    let o = outs(&mut c, t(10));
    assert_eq!(o.len(), 1);
    assert_eq!(
        (o[0].flags, o[0].len(), o[0].options.mss),
        (SYN, 0, Some(760))
    );
    assert_eq!(o[0].options.fastopen, None);
    // The SYN-ACK takes none of the data: it goes, cut to the way.
    let synack = Options {
        mss: Some(1040),
        wscale: Some(6),
        sack_perm: true,
        ..Options::default()
    };
    c.input(&seg(0, SYN | ACK, ISS + 1, 5840, synack, &[]), t(30));
    let o = outs(&mut c, t(30));
    let lens: Vec<usize> = o.iter().map(|o| o.len()).collect();
    assert_eq!(lens, [760, 240]);
    assert_eq!(o[0].seq, Seq(ISS + 1));
}

#[test]
fn a_segment_too_long_for_the_way_goes_again_cut() {
    let mut c = established(false);
    c.cfg.tlp = false;
    c.send(&[1u8; 2920]);
    let o = outs(&mut c, t(100));
    assert_eq!(o.len(), 2);
    // Too long for a way of 1000 bytes: both go again, in four.
    assert!(c.icmp_in_window(ISS + 1));
    c.path_mss(960, t(110));
    let o = outs(&mut c, t(110));
    let lens: Vec<(u32, usize)> = o.iter().map(|o| (o.seq.0 - ISS, o.len())).collect();
    assert_eq!(lens, [(1, 960), (961, 500), (1461, 960), (2421, 500)]);
    // Wider is no news.
    c.path_mss(1400, t(120));
    assert_eq!(c.send_mss(), 960);
}

#[test]
fn slow_start_after_win_update_grows_by_what_is_acked() {
    // slow_start/slow-start-after-win-update.pkt
    let cfg = Config {
        min_tso_segs: 10,
        ..cfg()
    };
    let syn_opts = Options {
        mss: Some(1000),
        wscale: Some(7),
        sack_perm: true,
        ..Options::default()
    };
    let syn = seg(0, SYN, 0, 65535, syn_opts, &[]);
    let mut c = Conn::accept(cfg, Seq(ISS), &syn, t(0));
    outs(&mut c, t(0));
    c.input(&seg(1, ACK, ISS + 1, 511, Options::default(), &[]), t(100));
    c.send(&[0u8; 26000]);
    let o = outs(&mut c, t(100));
    assert_eq!(o.iter().map(|o| o.len()).sum::<usize>(), 10000);
    assert_eq!(c.info(t(100)).snd_cwnd, 10);
    c.input(
        &seg(1, ACK, ISS + 10001, 511, Options::default(), &[]),
        t(200),
    );
    assert_eq!(c.info(t(200)).snd_cwnd, 20);
    let o = outs(&mut c, t(200));
    assert_eq!(o.iter().map(|o| o.len()).sum::<usize>(), 16000);
    c.input(
        &seg(1, ACK, ISS + 26001, 0, Options::default(), &[]),
        t(300),
    );
    assert_eq!(c.info(t(300)).snd_cwnd, 36);
}

#[test]
fn the_chronographs_count_busy_and_window_limited_time() {
    // tcp_info/tcp-info-rwnd-limited.pkt
    let mut c = Conn::connect(cfg(), Seq(ISS), t(0));
    outs(&mut c, t(0));
    let synack = Options {
        mss: Some(1000),
        sack_perm: true,
        ..Options::default()
    };
    c.input(&seg(0, SYN | ACK, ISS + 1, 0, synack, &[]), t(10));
    outs(&mut c, t(10));
    assert_eq!(c.info(t(10)).rwnd_limited, 0);
    c.send(&[0u8; 1000]);
    assert!(outs(&mut c, t(10)).is_empty());
    assert_eq!(c.info(t(110)).rwnd_limited, 100_000);
    c.input(&seg(1, ACK, ISS + 1, 2000, Options::default(), &[]), t(210));
    let o = outs(&mut c, t(210));
    assert_eq!(o.len(), 1);
    assert_eq!(c.info(t(210)).rwnd_limited, 200_000);
    c.input(
        &seg(1, ACK, ISS + 1001, 10, Options::default(), &[]),
        t(240),
    );
    c.send(&[0u8; 1000]);
    assert!(outs(&mut c, t(240)).is_empty());
    c.input(
        &seg(1, ACK, ISS + 1001, 2000, Options::default(), &[]),
        t(340),
    );
    let i = c.info(t(340));
    assert_eq!((i.rwnd_limited, i.busy_time), (300_000, 330_000));
    outs(&mut c, t(340));
    c.input(
        &seg(1, ACK, ISS + 2001, 2000, Options::default(), &[]),
        t(360),
    );
    assert_eq!(c.info(t(400)).busy_time, 350_000);
}

#[test]
fn https_client_pushes_each_gso_packet() {
    // nagle/https_client.pkt
    let cfg = Config {
        timestamps: false,
        nodelay: true,
        ..cfg()
    };
    let mut c = Conn::connect(cfg, Seq(ISS), t(0));
    outs(&mut c, t(0));
    let synack = Options {
        mss: Some(974),
        wscale: Some(7),
        sack_perm: true,
        ..Options::default()
    };
    c.input(&seg(0, SYN | ACK, ISS + 1, 5792, synack, &[]), t(100));
    c.output_all(t(100));
    c.send(&[0u8; 517]);
    c.output_all(t(100));
    c.input(
        &seg(1, ACK, ISS + 518, 229, Options::default(), &[]),
        t(200),
    );
    c.input(
        &seg(
            1,
            ACK | PSH,
            ISS + 518,
            229,
            Options::default(),
            &[1u8; 143],
        ),
        t(200),
    );
    c.output_all(t(200));
    c.recv_all();
    c.send(&[0u8; 51]);
    c.output_all(t(200));
    c.send(&[0u8; 2002]);
    let o = c.output_all(t(230));
    let got: Vec<(usize, bool)> = o.iter().map(|o| (o.len(), o.flags & PSH != 0)).collect();
    assert_eq!(got, [(974, false), (974, true), (54, true)]);
}

#[test]
fn a_write_takes_what_the_unsent_mark_lets_it() {
    // notsent_lowat/notsent-lowat-setsockopt.pkt
    let syn_opts = Options {
        mss: Some(1000),
        wscale: Some(7),
        sack_perm: true,
        ..Options::default()
    };
    let syn = seg(0, SYN, 0, 32792, syn_opts, &[]);
    let mut c = Conn::accept(cfg(), Seq(ISS), &syn, t(0));
    outs(&mut c, t(0));
    c.input(&seg(1, ACK, ISS + 1, 257, Options::default(), &[]), t(10));
    c.set_notsent_lowat(Some(4000));
    // write(4, ..., 59000) = 26000; > P. 1:10001(10000)
    let (room, writable) = c.write_room(59000);
    assert_eq!((room, writable), (26000, true));
    c.send(&[0u8; 26000]);
    let sent: usize = outs(&mut c, t(10)).iter().map(|o| o.len()).sum();
    assert_eq!(sent, 10000);
    assert_eq!(c.write_room(59000), (0, false));
    // Each ACK of 2000 lets 4000 more go; below 2000 unsent it is writable.
    for (i, ack) in [2001u32, 4001, 6001, 8001].into_iter().enumerate() {
        let now = t(20 + 10 * i as u64);
        c.input(&seg(1, ACK, ISS + ack, 257, Options::default(), &[]), now);
        let sent: usize = outs(&mut c, now).iter().map(|o| o.len()).sum();
        assert_eq!(sent, 4000);
        assert_eq!(c.write_room(59000).1, ack == 8001);
    }
}

/// `user_timeout/user-timeout-probe.pkt`: what the device does not take
/// waits for the probe timer, which tries again every 500 ms with no
/// backoff, and the user timeout ends the connection.
#[test]
fn a_device_that_takes_nothing_is_probed_until_the_user_timeout() {
    let mut c = established(false);
    c.set_user_timeout(Some(Duration::from_millis(3000)));
    c.set_device_drops(true);
    c.send(&[0u8; 24]);
    let start = c.rto.max(RTO_MIN).millis();
    let mut ended = None;
    for ms in (100..6000).step_by(10) {
        c.poll(t(ms));
        assert!(outs(&mut c, t(ms)).iter().all(|o| o.len() == 0));
        if ended.is_none() && c.state() == State::Closed {
            ended = Some(ms);
        }
    }
    // The first probe a timer's base after the write, then one every
    // 500 ms: 6 before the 3 s of the user timeout.
    let ended = ended.expect("timed out");
    assert!(
        (100 + start + 3000..=100 + start + 3020).contains(&ended),
        "ended at {ended}, start {start}"
    );
    assert_eq!(c.probes_out, 6);
    assert_eq!(c.info(t(6000)).backoff, 0);
    assert!(c.take_events().contains(&Event::TimedOut));
}

#[test]
fn a_write_takes_what_the_send_buffer_holds() {
    // epoll/epoll_out_edge.pkt: tcp_wmem's default 50000.
    let syn_opts = Options {
        mss: Some(1000),
        wscale: Some(7),
        sack_perm: true,
        ..Options::default()
    };
    let syn = seg(0, SYN, 0, 32792, syn_opts, &[]);
    let mut cfg = cfg();
    cfg.wmem = [4096, 50000, 4194304];
    let mut c = Conn::accept(cfg, Seq(ISS), &syn, t(0));
    outs(&mut c, t(0));
    c.input(&seg(1, ACK, ISS + 1, 257, Options::default(), &[]), t(0));
    assert_eq!(c.sndbuf(), 50000);
    let (room, writable) = c.write_room(59000);
    assert_eq!((room, writable), (58000, true));
    c.send(&[0u8; 58000]);
    c.set_nospace();
    let sent: usize = outs(&mut c, t(0)).iter().map(|o| o.len()).sum();
    assert_eq!(sent, 10000);
    assert!(!c.write_room(59000).1);
}

#[test]
fn a_small_send_buffer_takes_three_skbs() {
    // timestamping/partial.pkt: SO_SNDBUF 1000, mss 988, window 2000.
    let syn_opts = Options {
        mss: Some(1000),
        ..Options::default()
    };
    let syn = seg(0, SYN, 0, 2000, syn_opts, &[]);
    let mut c = Conn::accept(cfg(), Seq(ISS), &syn, t(0));
    outs(&mut c, t(0));
    c.input(&seg(1, ACK, ISS + 1, 2000, Options::default(), &[]), t(10));
    c.set_sndbuf(Some(2000));
    assert_eq!(c.write_room(10000).0, 3000);
}

#[test]
fn the_urgent_pointer_marks_the_byte_before_it() {
    use crate::wire::URG;
    let mut c = established(false);
    let mut s = seg(1, ACK | URG, ISS + 1, 257, Options::default(), &[1u8; 100]);
    s.urgent = 100;
    c.input(&s, t(100));
    assert_eq!(c.take_urgent(), Some(99), "the last byte is the urgent one");
    assert_eq!(c.take_urgent(), None, "said once");
    // The same pointer again is no new mark; one behind it neither.
    c.input(&s, t(110));
    assert_eq!(c.take_urgent(), None);
}

#[test]
fn the_final_fin_goes_whatever_the_congestion_window_says() {
    let syn_opts = Options {
        mss: Some(1000),
        sack_perm: true,
        wscale: Some(7),
        ..Options::default()
    };
    let syn = seg(0, SYN, 0, 32792, syn_opts, &[]);
    let mut c = Conn::accept(cfg(), Seq(ISS), &syn, t(0));
    outs(&mut c, t(0));
    c.input(&seg(1, ACK, ISS + 1, 257, Options::default(), &[]), t(10));
    outs(&mut c, t(10));
    c.send(&[0u8; 10000]);
    assert_eq!(outs(&mut c, t(20)).len(), 10, "the whole initial window");
    c.close();
    let o = outs(&mut c, t(30));
    assert_eq!(o.len(), 1);
    assert_eq!(o[0].flags & wire::FIN, wire::FIN);
    // The loss probe, 2 RTT and 2 ms after the FIN, sends it again.
    assert_eq!(c.poll_at(), Some(t(52)));
}

/// packetdrill's gro/gro-mss-option.pkt: a GRO packet of ten segments of
/// 1000 bytes is one segment, acknowledged once, and the MSS it says the
/// peer sends is 1000 (`tcpi_rcv_mss`), not its whole length.
#[test]
fn a_gro_packet_says_the_mss_of_the_segments_it_joined() {
    let mut c = established(false);
    let data = [7u8; 10000];
    let gro = seg(1, ACK, ISS + 1, 257, Options::default(), &data);
    c.input_gro(&gro, 1000, t(60));
    let acks = outs(&mut c, t(60));
    assert_eq!(acks.len(), 1);
    assert_eq!(acks[0].ack, Seq(1 + 10000));
    assert_eq!(c.info(t(60)).rcv_mss, 1000);
}

#[test]
fn an_echo_older_than_35_minutes_is_no_round_trip() {
    // A peer that echoes a made-up TSecr, 50 minutes in the past, for a
    // segment sent again (so only the timestamp can time it): Linux's
    // `tcp_rtt_tsopt_us` takes no sample past INT_MAX microseconds.
    let mut c = established(true);
    c.cfg.tlp = false;
    c.send(&[7u8; 100]);
    assert_eq!(outs(&mut c, t(100)).len(), 1);
    c.poll(t(350));
    let o = outs(&mut c, t(350));
    assert_eq!(o.len(), 1, "sent again at the timeout");
    let (val, _) = o[0].options.timestamp.unwrap();
    let forged = val.wrapping_sub(50 * 60 * 1000);
    c.input(
        &seg(
            1,
            ACK,
            ISS + 101,
            257,
            Options {
                timestamp: Some((130, forged)),
                ..Options::default()
            },
            &[],
        ),
        t(400),
    );
    assert_eq!(c.take_events(), [Event::Acked(100)]);
    let info = c.info(t(400));
    assert!(
        info.rtt < 1_000_000,
        "srtt {} us from a forged echo",
        info.rtt
    );
    assert!(c.rto < RTO_MAX, "rto {:?}", c.rto);
}

#[test]
fn a_closed_window_takes_a_bare_fin() {
    // The reader is slow and the window is shut when the peer's FIN
    // comes: taken all the same, as Linux takes it, and the end is read
    // after the bytes before it.
    let mut c = established(false);
    c.rcv_space = 1000;
    c.rcv_ssthresh = 1000;
    c.input(
        &seg(1, ACK, ISS + 1, 257, Options::default(), &[3u8; 1000]),
        t(100),
    );
    assert_eq!(c.window_now(), 0);
    outs(&mut c, t(100));
    c.take_events();
    c.input(
        &seg(1001, FIN | ACK, ISS + 1, 257, Options::default(), &[]),
        t(110),
    );
    assert_eq!(c.state(), State::CloseWait);
    assert_eq!(c.take_events(), [Event::Eof]);
    let o = outs(&mut c, t(110));
    assert_eq!(
        o.last().map(|o| o.ack),
        Some(Seq(1002)),
        "the FIN acknowledged"
    );
    assert_eq!(c.recv_all().len(), 1000);
}
