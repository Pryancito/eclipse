//! CUBIC's window over time, as RFC 9438 draws it and Linux's
//! `tcp_cubic.c` grows it: the numbers each test expects come from the
//! RFC's curve `W(t) = C (t - K)^3 + W_max` (C 0.4, beta 0.7), the
//! Reno-friendly estimate, HyStart's two exits, not from this file's code.

use super::*;
use std::vec::Vec;

/// One connection's sender, ACK-clocked: every RTT each segment of the
/// window is acknowledged, one ACK per segment, evenly spread.
struct Sim {
    cc: Cc,
    cwnd: u32,
    ssthresh: u32,
    now: u64,
    snd_nxt: Seq,
    snd_una: Seq,
    limited: bool,
}

impl Sim {
    fn new(p: CubicParams, cwnd: u32, ssthresh: u32) -> Sim {
        let mut cc = Cc::new(Algo::Cubic, p);
        // Away from 0: jiffies 0 is "no epoch" to CUBIC, as on Linux,
        // whose jiffies never start there.
        let now = 1_000_000_000;
        cc.init(Seq(0), Instant(now));
        Sim {
            cc,
            cwnd,
            ssthresh,
            now,
            snd_nxt: Seq(0),
            snd_una: Seq(0),
            limited: true,
        }
    }

    fn ack(&mut self, rtt_us: u32) {
        self.snd_una = self.snd_una + 1000;
        self.snd_nxt = self.snd_una + 1000 * self.cwnd;
        let Sim {
            cc,
            cwnd,
            ssthresh,
            now,
            snd_nxt,
            snd_una,
            limited,
        } = self;
        let mut s = Sock {
            cwnd,
            ssthresh,
            snd_nxt: *snd_nxt,
            snd_una: *snd_una,
            now: Instant(*now),
            cwnd_limited: *limited,
            pacing_rate: 0,
            paced: false,
        };
        cc.pkts_acked(&mut s, Some(rtt_us));
        cc.cong_avoid(&mut s, 1);
    }

    /// One round trip of `rtt_us`.
    fn round(&mut self, rtt_us: u32) {
        let n = self.cwnd.max(1);
        for _ in 0..n {
            self.now += (rtt_us / n) as u64;
            self.ack(rtt_us);
        }
    }

    /// Rounds for `secs`, the window at the end of each.
    fn run(&mut self, secs: f64, rtt_us: u32) -> Vec<(f64, u32)> {
        let start = self.now;
        let mut out = Vec::new();
        while ((self.now - start) as f64) < secs * 1e6 {
            self.round(rtt_us);
            out.push(((self.now - start) as f64 / 1e6, self.cwnd));
        }
        out
    }

    fn loss(&mut self) {
        self.ssthresh = self.cc.ssthresh(self.cwnd);
        self.cwnd = self.ssthresh;
    }
}

/// RFC 9438's `W_cubic(t)`, in segments, `t` seconds into the epoch.
fn w_cubic(t: f64, w_max: f64, cwnd_at_loss_reduced: f64) -> f64 {
    const C: f64 = 0.4;
    let k = ((w_max - cwnd_at_loss_reduced) / C).cbrt();
    C * (t - k).powi(3) + w_max
}

fn no_hystart() -> CubicParams {
    CubicParams {
        hystart: false,
        ..CubicParams::default()
    }
}

/// `3 (1 - beta) / (1 + beta)`: what the Reno-friendly estimate grows
/// by each round trip (RFC 9438 4.3).
const ALPHA: f64 = 3.0 * (1.0 - 0.7) / (1.0 + 0.7);

/// What RFC 9438 says the window is `t` seconds into the epoch of a path
/// of `rtt` seconds: the larger of the curve and the Reno estimate that
/// started at the reduced window.
fn rfc(t: f64, rtt: f64, w_max: f64, reduced: f64) -> f64 {
    w_cubic(t, w_max, reduced).max(reduced + ALPHA * t / rtt)
}

/// Every round's window is where the RFC's window is, give or take
/// `slack` segments and one round trip: Linux aims a least RTT ahead
/// (`bictcp_update`'s `t += delay_min`) and gets there within the round.
fn follows(got: &[(f64, u32)], from: f64, rtt: f64, slack: f64, want: impl Fn(f64) -> f64) {
    let mut checked = 0;
    for &(t, w) in got.iter().filter(|(t, _)| *t >= from) {
        let (a, b) = (want(t), want(t + rtt));
        let (lo, hi) = (a.min(b) - slack, a.max(b) + slack);
        let w = w as f64;
        assert!(
            (lo..=hi).contains(&w),
            "at {t:.2} s the window is {w}, the RFC says {a:.1} to {b:.1}"
        );
        checked += 1;
    }
    assert!(checked >= 5);
}

/// After a loss at 100 segments the window is 70 (beta 0.7), climbs
/// concave back to 100 by K = cbrt(30 / 0.4) = 4.2 s, stays near it, and
/// then grows convex past it. Linux's `bictcp_update` aims one minimum RTT
/// ahead (`t += delay_min`), so the window at `t` is the curve at
/// `t + RTT`.
#[test]
fn after_a_loss_the_window_follows_the_cubic_curve() {
    let mut s = Sim::new(no_hystart(), 100, 100);
    s.loss();
    assert_eq!((s.cwnd, s.ssthresh), (70, 70));
    let got = s.run(8.0, 100_000);
    follows(&got, 0.3, 0.1, 1.5, |t| rfc(t, 0.1, 100.0, 70.0));
    // The plateau: within two segments of W_max for a second around K.
    for &(t, w) in got.iter().filter(|(t, _)| (3.7..4.7).contains(t)) {
        assert!((98..=101).contains(&w), "at {t:.2}: {w}");
    }
}

/// Fast convergence: a loss below the last W_max remembers less than the
/// window it came at, `W_max = cwnd (1 + beta) / 2` (RFC 9438 4.7), so
/// the curve's plateau is lower and comes sooner; without it the plateau
/// is the window of the loss.
#[test]
fn a_second_loss_below_w_max_converges_lower() {
    for fast in [true, false] {
        let p = CubicParams {
            fast_convergence: fast,
            ..no_hystart()
        };
        let mut s = Sim::new(p, 100, 100);
        s.loss();
        s.loss();
        assert_eq!(s.cwnd, 49, "70 * 0.7");
        let w_max = if fast { 70.0 * 1.7 / 2.0 } else { 70.0 };
        let got = s.run(6.0, 100_000);
        follows(&got, 0.3, 0.1, 1.5, |t| rfc(t, 0.1, w_max, 49.0));
    }
}

/// The Reno-friendly region: on a short path the window a Reno flow
/// would have, `W_est`, grows by `3 (1 - beta) / (1 + beta)` = 0.53
/// segments each round trip, and CUBIC never grows slower than that
/// (RFC 9438 4.3). Off, it is the curve alone.
#[test]
fn on_a_short_path_the_window_grows_at_least_as_reno_would() {
    for friendly in [true, false] {
        let p = CubicParams {
            tcp_friendliness: friendly,
            ..no_hystart()
        };
        let mut s = Sim::new(p, 20, 20);
        s.loss();
        assert_eq!(s.cwnd, 14);
        let got = s.run(2.0, 10_000);
        if friendly {
            // 14 to 120 in two seconds, where the curve alone is at 20.
            follows(&got, 0.2, 0.01, 4.0, |t| rfc(t, 0.01, 20.0, 14.0));
        } else {
            follows(&got, 0.2, 0.01, 1.0, |t| w_cubic(t, 20.0, 14.0));
        }
    }
}

/// With no loss yet (no W_max to go back to) the curve starts flat at
/// the window, and Linux grows it by at least 5 % each round trip
/// (`cnt` at most 20) until the curve is steeper.
#[test]
fn the_first_epoch_grows_five_percent_a_round_trip() {
    let p = CubicParams {
        tcp_friendliness: false,
        ..no_hystart()
    };
    let mut s = Sim::new(p, 40, 40);
    let got = s.run(2.0, 100_000);
    follows(&got, 0.3, 0.1, 2.0, |t| 40.0 * 1.05f64.powf(t / 0.1));
}

/// A retransmission timeout (`TCP_CA_Loss`) forgets W_max: the epoch
/// after it is a first epoch again, 5 % a round trip from the window it
/// starts at, with no plateau at the old W_max.
#[test]
fn a_timeout_forgets_the_last_w_max() {
    let mut s = Sim::new(no_hystart(), 100, 100);
    s.loss();
    s.cc.on_loss(s.snd_nxt, Instant(s.now));
    let got = s.run(1.0, 100_000);
    // Faster than the concave curve towards 100, which is at 87 by 1 s.
    follows(&got, 0.3, 0.1, 2.0, |t| 70.0 * 1.05f64.powf(t / 0.1));
}

/// `cubictcp_init` (a connection whose algorithm is set again) starts
/// over the same way.
#[test]
fn init_starts_over() {
    let mut s = Sim::new(no_hystart(), 100, 100);
    s.loss();
    s.cc.init(s.snd_nxt, Instant(s.now));
    let got = s.run(1.0, 100_000);
    follows(&got, 0.3, 0.1, 2.0, |t| 70.0 * 1.05f64.powf(t / 0.1));
}

/// An application-limited idle time shifts the epoch (`CA_EVENT_TX_START`):
/// the window goes on from where the curve was, as if the idle time had
/// not passed, instead of jumping to where the curve would be by now.
#[test]
fn an_idle_time_does_not_move_the_curve_on() {
    let mut s = Sim::new(no_hystart(), 100, 100);
    s.loss();
    s.run(1.0, 100_000);
    let idle = 5_000u64;
    s.now += idle * 1000;
    s.cc.tx_start(idle as u32, Instant(s.now));
    let got = s.run(1.5, 100_000);
    // One second in already: the curve from 1.0 s on, not from 6 s.
    follows(&got, 0.0, 0.1, 1.5, |t| rfc(1.0 + t, 0.1, 100.0, 70.0));
}

/// A window that the sender does not fill does not grow
/// (`tcp_is_cwnd_limited`), in slow start or after it.
#[test]
fn a_window_not_filled_does_not_grow() {
    for (cwnd, ssthresh) in [(10, 1000), (50, 50)] {
        let mut s = Sim::new(no_hystart(), cwnd, ssthresh);
        s.limited = false;
        s.run(2.0, 100_000);
        assert_eq!(s.cwnd, cwnd);
    }
}

/// HyStart's delay exit: once a round's smallest RTT (of 8 samples at
/// least) is more than `clamp(min_rtt / 8, 4 ms, 16 ms)` over the least
/// seen, slow start ends there (`ssthresh = cwnd`). 100 ms paths allow
/// 12.5 ms: 14 ms more ends it, 11 ms more does not. Below
/// `hystart_low_window` (16) it is not looked at.
#[test]
fn hystart_ends_slow_start_when_the_rtt_grows() {
    let delay_only = CubicParams {
        hystart_detect: HYSTART_DELAY,
        ..CubicParams::default()
    };
    for (cwnd, extra, ends) in [(16, 14_000, true), (16, 11_000, false), (4, 14_000, false)] {
        let mut s = Sim::new(delay_only, cwnd, 1 << 30);
        s.round(100_000);
        let before = s.cwnd;
        s.round(100_000 + extra);
        if ends {
            // At the round's ninth sample: the first eight only count.
            assert_eq!(s.ssthresh, before + 9, "slow start ended in this round");
            assert!(s.cwnd <= s.ssthresh + 1, "and grew no more");
            let at = s.cwnd;
            s.run(0.5, 100_000 + extra);
            // Four round trips: 16 times the window in slow start, some
            // 5 % a round trip after it.
            assert!(s.cwnd < at * 13 / 10, "growing as after slow start");
        } else {
            assert_eq!(s.ssthresh, 1 << 30);
            assert_eq!(s.cwnd, 2 * before, "slow start doubles");
        }
    }
}

/// HyStart's ACK-train exit: ACKs closer than 2 ms apart that go on for
/// more than half the least RTT mean the pipe is full. ACKs further apart
/// are no train. A paced sender's train may last the whole least RTT and
/// more (`hystart_ack_delay`) before it counts.
#[test]
fn hystart_ends_slow_start_on_a_long_ack_train() {
    let train_only = CubicParams {
        hystart_detect: HYSTART_ACK_TRAIN,
        ..CubicParams::default()
    };
    // 16 ACKs over 10 ms: 0.6 ms apart, a train past 5 ms.
    let mut s = Sim::new(train_only, 16, 1 << 30);
    s.round(10_000);
    // Past 5 ms, at the ninth ACK; no more growth after it.
    assert_eq!(s.ssthresh, 16 + 9, "ended in the first round");
    assert!(s.cwnd <= s.ssthresh + 1, "{}", s.cwnd);
    // 16 over 100 ms: 6 ms apart, no train.
    let mut s = Sim::new(train_only, 16, 1 << 30);
    s.round(100_000);
    assert_eq!(s.ssthresh, 1 << 30);
    assert_eq!(s.cwnd, 32);
}

/// A train of ACKs 0.6 ms apart for `acks` ACKs, each with a 10 ms RTT
/// sample, from a sender paced or not at `rate` bytes a second: whether
/// HyStart ended slow start.
fn train_ends_slow_start(acks: u32, paced: bool, rate: u64) -> bool {
    let train_only = CubicParams {
        hystart_detect: HYSTART_ACK_TRAIN,
        ..CubicParams::default()
    };
    let mut s = Sim::new(train_only, 32, 1 << 30);
    let start = s.now;
    let (cwnd, ssthresh) = (&mut s.cwnd, &mut s.ssthresh);
    let mut sock = Sock {
        cwnd,
        ssthresh,
        snd_nxt: Seq(32_000),
        snd_una: Seq(0),
        now: Instant(start),
        cwnd_limited: true,
        pacing_rate: rate,
        paced,
    };
    for i in 1..=acks {
        sock.now = Instant(start + 600 * i as u64);
        sock.snd_una = Seq(1000 * i);
        s.cc.pkts_acked(&mut sock, Some(10_000));
    }
    *sock.ssthresh != 1 << 30
}

/// A paced sender's ACKs may come as a train for the whole least RTT and
/// then `hystart_ack_delay` more: `GSO_LEGACY_MAX_SIZE * 4` bytes at the
/// pacing rate, 1 ms at most. Unpaced, half of both is enough.
#[test]
fn hystart_gives_a_paced_train_the_whole_rtt_and_its_ack_delay() {
    // 1 GB/s: 65536 * 4 / 1e9 s = 262 us of ACK delay. The round starts
    // at the first ACK, so 18 ACKs are a 10.2 ms train, short of 10.262.
    let fast = 1_000_000_000;
    assert!(!train_ends_slow_start(18, true, fast));
    // 19: 10.8 ms, past it.
    assert!(train_ends_slow_start(19, true, fast));
    // 1 MB/s: the delay is the most, 1 ms, so 10.8 ms is not enough.
    assert!(!train_ends_slow_start(19, true, 1_000_000));
    // Unpaced: past (10 + 0.262) / 2 ms, 5.4 ms at the tenth ACK.
    assert!(!train_ends_slow_start(9, false, fast));
    assert!(train_ends_slow_start(10, false, fast));
}

/// Each of HyStart's two ways out is asked for alone
/// (`hystart_detect`): a long ACK train does not end the slow start of
/// one that only watches the delay, nor a growing RTT that of one that
/// only watches the trains.
#[test]
fn each_hystart_exit_is_on_only_when_asked_for() {
    let delay_only = CubicParams {
        hystart_detect: HYSTART_DELAY,
        ..CubicParams::default()
    };
    // The train of `hystart_ends_slow_start_on_a_long_ack_train`.
    let mut s = Sim::new(delay_only, 16, 1 << 30);
    s.round(10_000);
    assert_eq!(s.ssthresh, 1 << 30);
    // The RTT growth of `hystart_ends_slow_start_when_the_rtt_grows`,
    // with ACKs 6 ms apart: no train.
    let train_only = CubicParams {
        hystart_detect: HYSTART_ACK_TRAIN,
        ..CubicParams::default()
    };
    let mut s = Sim::new(train_only, 16, 1 << 30);
    s.round(100_000);
    s.round(114_000);
    assert_eq!(s.ssthresh, 1 << 30);
}

/// One ACK for many segments (a stretch ACK, GRO) grows the window by as
/// many segments as it is worth: Reno in congestion avoidance adds one
/// each window's worth (`tcp_cong_avoid_ai`), three for three windows.
#[test]
fn a_stretch_ack_is_worth_every_segment_it_covers() {
    let mut cc = Cc::new(Algo::Reno, CubicParams::default());
    let (mut cwnd, mut ssthresh) = (10, 10);
    let mut s = Sock {
        cwnd: &mut cwnd,
        ssthresh: &mut ssthresh,
        snd_nxt: Seq(0),
        snd_una: Seq(0),
        now: Instant(1_000_000),
        cwnd_limited: true,
        pacing_rate: 0,
        paced: false,
    };
    cc.cong_avoid(&mut s, 30);
    assert_eq!(cwnd, 13);
}

/// RTT samples of the second after a reduction (the epoch's start) are
/// left out of the least RTT (`cubictcp_acked`), later ones are not.
#[test]
fn rtt_samples_right_after_a_reduction_are_left_out() {
    let mut s = Sim::new(no_hystart(), 100, 100);
    s.round(100_000);
    s.loss();
    s.round(100_000);
    s.run(0.5, 10_000);
    assert_eq!(s.cc.bic.delay_min, 100_000, "within the second");
    s.run(0.6, 10_000);
    assert_eq!(s.cc.bic.delay_min, 10_000);
}

/// The names `TCP_CONGESTION` and `net.ipv4.tcp_congestion_control` use.
#[test]
fn the_algorithms_go_by_their_linux_names() {
    for a in [Algo::Cubic, Algo::Reno] {
        assert_eq!(Algo::from_name(a.name()), Some(a));
    }
    assert_eq!(Algo::Cubic.name(), "cubic");
    assert_eq!(Algo::Reno.name(), "reno");
    assert_eq!(Algo::from_name("reno\n"), Some(Algo::Reno));
    assert_eq!(Algo::from_name("bbr"), None);
    assert_eq!(Algo::from_name(""), None);
}
