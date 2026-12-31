//! SACK, RACK, PRR, the loss probe and the RTO, as packetdrill's
//! `sack/`, `fast_recovery/`, `fast_retransmit/` and `limited_transmit/`
//! scripts drive Linux: each test names its script, and its segments
//! are the script's (peer MSS 1000, an RTT of 100 ms, no timestamps).

use super::*;

/// `< S 0:0(0) win 32792 <mss 1000,sackOK,nop,nop,nop,wscale 7>` at 0,
/// the SYN-ACK, and `< . 1:1(0) ack 1 win 320` at 100 ms.
fn script_conn(sack: bool, win: u16) -> Conn {
    let syn_opts = Options {
        mss: Some(1000),
        wscale: Some(7),
        sack_perm: sack,
        ..Options::default()
    };
    let mut cfg = cfg();
    cfg.timestamps = false;
    let syn = seg(0, SYN, 0, 32792, syn_opts, &[]);
    let mut c = Conn::accept(cfg, Seq(0), &syn, t(0));
    outs(&mut c, t(0));
    c.input(&seg(1, ACK, 1, win, Options::default(), &[]), t(100));
    c.take_events();
    c
}

fn sack_ack(ack: u32, win: u16, blocks: &[(u32, u32)]) -> Segment<'static> {
    let opts = Options {
        sack: blocks.iter().map(|&(l, r)| (Seq(l), Seq(r))).collect(),
        ..Options::default()
    };
    seg(1, ACK, ack, win, opts, &[])
}

/// The data segments of `outs`, as `start:end` pairs.
fn ranges(o: &[Out]) -> Vec<(u32, u32)> {
    o.iter()
        .filter(|o| o.len() > 0)
        .map(|o| (o.seq.0, o.seq.0 + o.len() as u32))
        .collect()
}

#[test]
fn prr_ss_10pkt_lost_1() {
    // fast_recovery/prr-ss-10pkt-lost-1.pkt
    let mut c = script_conn(true, 320);
    c.send(&[0u8; 10000]);
    assert_eq!(ranges(&outs(&mut c, t(100))).len(), 10);
    c.input(&sack_ack(1, 320, &[(1001, 2001)]), t(210));
    assert!(outs(&mut c, t(210)).is_empty());
    c.input(&sack_ack(1, 320, &[(1001, 3001)]), t(220));
    assert!(outs(&mut c, t(220)).is_empty());
    c.input(&sack_ack(1, 320, &[(1001, 4001)]), t(230));
    assert_eq!(ranges(&outs(&mut c, t(230))), [(1, 1001)], "fast recovery");
    let i = c.info(t(240));
    assert_eq!((i.ca_state, i.snd_cwnd, i.snd_ssthresh), (3, 7, 7));
    c.send(&[0u8; 7000]);
    assert!(outs(&mut c, t(250)).is_empty(), "cwnd is full");
    let mut at = 260;
    for (n, end) in (5001..=10001).step_by(1000).enumerate() {
        c.input(&sack_ack(1, 320, &[(1001, end)]), t(at));
        let want = 10001 + 1000 * n as u32;
        assert_eq!(
            ranges(&outs(&mut c, t(at))),
            [(want, want + 1000)],
            "one for one"
        );
        at += 10;
    }
    at += 10;
    c.input(&sack_ack(10001, 320, &[]), t(at));
    let o = outs(&mut c, t(at));
    assert_eq!(ranges(&o), [(16001, 17001)]);
    assert!(o[0].flags & PSH != 0);
    let i = c.info(t(at + 10));
    assert_eq!((i.ca_state, i.snd_cwnd, i.snd_ssthresh), (0, 7, 7));
}

#[test]
fn sack_shift_sacked_7_3_4_8_9_fack() {
    // sack/sack-shift-sacked-7-3-4-8-9-fack.pkt
    let mut c = script_conn(true, 1024);
    c.send(&[0u8; 10000]);
    outs(&mut c, t(100));
    c.input(&sack_ack(1, 257, &[(7001, 8001)]), t(200));
    assert!(outs(&mut c, t(200)).is_empty(), "RACK waits a quarter RTT");
    assert_eq!(c.poll_at(), Some(t(227)), "the reordering timer");
    c.poll(t(227));
    assert_eq!(ranges(&outs(&mut c, t(227))), [(1, 1001)]);
    let i = c.info(t(227));
    assert_eq!((i.ca_state, i.lost, i.reordering), (3, 7, 3));
    c.input(&sack_ack(1, 257, &[(3001, 4001), (7001, 8001)]), t(229));
    assert_eq!(ranges(&outs(&mut c, t(229))), [(1001, 2001)]);
    let i = c.info(t(229));
    assert_eq!((i.lost, i.reordering), (6, 5));
    c.input(&sack_ack(1, 257, &[(3001, 5001), (7001, 8001)]), t(231));
    assert_eq!(ranges(&outs(&mut c, t(231))), [(2001, 3001)]);
    assert_eq!(c.info(t(231)).lost, 5);
}

#[test]
fn sack_shift_sacked_2_6_8_3_9_nofack() {
    // sack/sack-shift-sacked-2-6-8-3-9-nofack.pkt
    let mut c = script_conn(true, 1024);
    c.send(&[0u8; 10000]);
    outs(&mut c, t(100));
    c.input(&sack_ack(1, 257, &[(2001, 3001)]), t(200));
    c.input(&sack_ack(1, 257, &[(2001, 3001), (6001, 7001)]), t(201));
    assert!(outs(&mut c, t(201)).is_empty());
    c.input(
        &sack_ack(1, 257, &[(2001, 3001), (6001, 7001), (8001, 9001)]),
        t(202),
    );
    assert_eq!(ranges(&outs(&mut c, t(202))), [(1, 1001)]);
    let i = c.info(t(202));
    assert_eq!((i.ca_state, i.lost), (3, 6));
    c.input(
        &sack_ack(1, 257, &[(2001, 4001), (6001, 7001), (8001, 9001)]),
        t(209),
    );
    assert_eq!(ranges(&outs(&mut c, t(209))), [(1001, 2001)]);
    let i = c.info(t(209));
    assert_eq!((i.lost, i.reordering), (5, 6));
    c.input(
        &sack_ack(1, 257, &[(2001, 4001), (6001, 7001), (8001, 10001)]),
        t(219),
    );
    outs(&mut c, t(219));
    assert_eq!(c.info(t(219)).lost, 5);
    c.input(
        &sack_ack(1001, 257, &[(2001, 4001), (6001, 7001), (8001, 10001)]),
        t(302),
    );
    outs(&mut c, t(302));
    assert_eq!(c.info(t(302)).lost, 4);
    c.input(&sack_ack(4001, 257, &[(6001, 7001), (8001, 10001)]), t(319));
    outs(&mut c, t(319));
    assert_eq!(c.info(t(319)).lost, 3);
    c.input(&sack_ack(7001, 257, &[(8001, 10001)]), t(329));
    outs(&mut c, t(329));
    c.input(&sack_ack(10001, 257, &[]), t(429));
    outs(&mut c, t(429));
    let i = c.info(t(429));
    assert_eq!(
        (i.ca_state, i.unacked, i.sacked, i.lost, i.retrans),
        (0, 0, 0, 0, 0)
    );
}

#[test]
fn fr_4pkt_sack() {
    // fast_retransmit/fr-4pkt-sack.pkt, at the peer's MSS of 1000.
    let mut c = script_conn(true, 257);
    c.send(&[0u8; 4000]);
    outs(&mut c, t(100));
    c.input(&sack_ack(1, 257, &[(1001, 2001)]), t(200));
    c.input(&sack_ack(1, 257, &[(1001, 3001)]), t(200));
    c.input(&sack_ack(1, 257, &[(1001, 4001)]), t(200));
    assert_eq!(ranges(&outs(&mut c, t(200))), [(1, 1001)]);
    c.input(&sack_ack(4001, 257, &[]), t(300));
    assert!(outs(&mut c, t(300)).is_empty());
    assert_eq!(c.info(t(300)).ca_state, 0);
}

#[test]
fn limited_transmit_without_sack() {
    // limited_transmit/limited-transmit-no-sack.pkt: each duplicate ACK
    // lets one new segment go.
    let mut c = script_conn(false, 320);
    c.send(&[0u8; 10000]);
    outs(&mut c, t(100));
    c.send(&[0u8; 2000]);
    assert!(outs(&mut c, t(100)).is_empty());
    c.input(&sack_ack(1, 320, &[]), t(200));
    assert_eq!(ranges(&outs(&mut c, t(200))), [(10001, 11001)]);
    c.input(&sack_ack(1, 320, &[]), t(201));
    assert_eq!(ranges(&outs(&mut c, t(201))), [(11001, 12001)]);
    c.input(&sack_ack(1, 320, &[]), t(202));
    assert_eq!(
        ranges(&outs(&mut c, t(202))),
        [(1, 1001)],
        "the third: recovery"
    );
    assert_eq!(c.info(t(202)).ca_state, 3);
}

#[test]
fn a_tail_loss_is_probed_after_two_round_trips() {
    // `tcp_send_loss_probe`: the last segment again at 2 srtt + 2 ms.
    let mut c = script_conn(true, 320);
    c.send(&[0u8; 3000]);
    outs(&mut c, t(100));
    assert_eq!(c.poll_at(), Some(t(302)));
    c.poll(t(302));
    assert_eq!(ranges(&outs(&mut c, t(302))), [(2001, 3001)]);
    // Then the RTO, from the probe.
    let rto = c.backed_off_rto();
    assert_eq!(c.poll_at(), Some(t(302) + rto));
}

#[test]
fn the_rto_sends_the_head_and_marks_everything_lost() {
    let mut c = script_conn(true, 320);
    c.cfg.tlp = false;
    c.send(&[0u8; 5000]);
    outs(&mut c, t(100));
    let at = c.poll_at().unwrap();
    c.poll(at);
    assert_eq!(ranges(&outs(&mut c, at)), [(1, 1001)]);
    let i = c.info(at);
    assert_eq!(
        (i.ca_state, i.lost, i.snd_cwnd, i.snd_ssthresh),
        (4, 5, 1, 7)
    );
    c.input(&sack_ack(1001, 320, &[]), at + Duration::from_millis(100));
    let o = outs(&mut c, at + Duration::from_millis(100));
    assert_eq!(ranges(&o), [(1001, 2001), (2001, 3001)], "slow start again");
}

#[test]
fn the_receiver_says_its_holes_in_sack_blocks() {
    let mut c = script_conn(true, 320);
    let data = [7u8; 1000];
    c.input(&seg(1001, ACK, 1, 320, Options::default(), &data), t(110));
    let o = outs(&mut c, t(110));
    assert_eq!(o[0].ack, Seq(1));
    assert_eq!(o[0].options.sack, [(Seq(1001), Seq(2001))]);
    c.input(&seg(3001, ACK, 1, 320, Options::default(), &data), t(111));
    let o = outs(&mut c, t(111));
    assert_eq!(
        o[0].options.sack,
        [(Seq(3001), Seq(4001)), (Seq(1001), Seq(2001))],
        "the newest first"
    );
    c.input(&seg(2001, ACK, 1, 320, Options::default(), &data), t(112));
    let o = outs(&mut c, t(112));
    assert_eq!(o[0].options.sack, [(Seq(1001), Seq(4001))], "joined");
    c.input(&seg(1, ACK, 1, 320, Options::default(), &data), t(113));
    let o = outs(&mut c, t(113));
    assert_eq!(o[0].ack, Seq(4001));
    assert!(o[0].options.sack.is_empty());
    // The same bytes again: a D-SACK, once.
    c.input(&seg(1, ACK, 1, 320, Options::default(), &data), t(114));
    let o = outs(&mut c, t(114));
    assert_eq!(o[0].options.sack, [(Seq(1), Seq(1001))]);
}

#[test]
fn cubic_bulk_166k_idle_restart() {
    // cubic/cubic-bulk-166k-idle-restart.pkt
    let syn_opts = Options {
        mss: Some(1000),
        wscale: Some(10),
        sack_perm: true,
        ..Options::default()
    };
    let mut cfg = cfg();
    cfg.timestamps = false;
    cfg.min_tso_segs = 4;
    cfg.tlp = false;
    cfg.slow_start_after_idle = false;
    let syn = seg(0, SYN, 0, 32792, syn_opts, &[]);
    let mut c = Conn::accept(cfg, Seq(0), &syn, t(0));
    c.set_pacing(true);
    outs(&mut c, t(0));
    c.input(&seg(1, ACK, 1, 514, Options::default(), &[]), t(100));
    c.take_events();
    c.send(&[0u8; 40000]);
    outs(&mut c, t(100));
    let mut at = 100;
    let mut cwnds = Vec::new();
    for n in 1..=20u32 {
        run_until(&mut c, at, at + 100);
        at += 100;
        c.input(
            &seg(1, ACK, 1 + 2000 * n, 514, Options::default(), &[]),
            t(at),
        );
        outs(&mut c, t(at));
        cwnds.push(c.info(t(at)).snd_cwnd);
    }
    assert_eq!(cwnds[19], 48, "{:?}", cwnds);
    run_until(&mut c, at, at + 4000);
    at += 4000;
    c.send(&[0u8; 160000]);
    outs(&mut c, t(at));
    for n in 21..=30u32 {
        run_until(&mut c, at, at + 100);
        at += 100;
        c.input(
            &seg(1, ACK, 1 + 2000 * n, 514, Options::default(), &[]),
            t(at),
        );
        outs(&mut c, t(at));
        cwnds.push(c.info(t(at)).snd_cwnd);
    }
    assert_eq!(cwnds[29], 48, "{:?}", cwnds);
}

/// Time goes from `from` to `to` ms: the timers (the pace among them)
/// run when due, and what they let go is sent.
fn run_until(c: &mut Conn, from: u64, to: u64) {
    let mut now = Instant::from_millis(from);
    let end = Instant::from_millis(to);
    while let Some(due) = c.poll_at().filter(|&d| d < end) {
        now = due.max(now);
        c.poll(now);
        outs(c, now);
    }
}
