//! Congestion control: CUBIC as `net/ipv4/tcp_cubic.c` has it (with
//! HyStart), and Reno (`tcp_reno_cong_avoid`), behind the few calls
//! Linux's `tcp_congestion_ops` make.
//!
//! Times are kept as Linux keeps them: jiffies of one millisecond
//! (`HZ` 1000) where CUBIC counts in jiffies, microseconds elsewhere.

use crate::seq::Seq;
use crate::time::Instant;

/// `net.ipv4.tcp_congestion_control`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Algo {
    #[default]
    Cubic,
    Reno,
}

impl Algo {
    /// The name `TCP_CONGESTION` and the knob say.
    pub fn name(self) -> &'static str {
        match self {
            Algo::Cubic => "cubic",
            Algo::Reno => "reno",
        }
    }

    pub fn from_name(name: &str) -> Option<Algo> {
        match name.trim() {
            "cubic" => Some(Algo::Cubic),
            "reno" => Some(Algo::Reno),
            _ => None,
        }
    }
}

/// `tcp_cubic`'s module parameters (`/sys/module/tcp_cubic/parameters`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CubicParams {
    pub fast_convergence: bool,
    pub beta: u32,
    pub bic_scale: u32,
    pub tcp_friendliness: bool,
    pub hystart: bool,
    /// `HYSTART_ACK_TRAIN` 1, `HYSTART_DELAY` 2.
    pub hystart_detect: u32,
    pub hystart_low_window: u32,
    pub hystart_ack_delta_us: u32,
}

impl Default for CubicParams {
    fn default() -> CubicParams {
        CubicParams {
            fast_convergence: true,
            beta: 717,
            bic_scale: 41,
            tcp_friendliness: true,
            hystart: true,
            hystart_detect: HYSTART_ACK_TRAIN | HYSTART_DELAY,
            hystart_low_window: 16,
            hystart_ack_delta_us: 2000,
        }
    }
}

pub const HYSTART_ACK_TRAIN: u32 = 1;
pub const HYSTART_DELAY: u32 = 2;
const HYSTART_MIN_SAMPLES: u32 = 8;
const BICTCP_BETA_SCALE: u32 = 1024;
const BICTCP_HZ: u32 = 10;
const HZ: u64 = 1000;

/// `struct bictcp`.
#[derive(Clone, Debug, Default)]
struct Bic {
    cnt: u32,
    last_max_cwnd: u32,
    last_cwnd: u32,
    last_time: u32,
    bic_origin_point: u32,
    bic_k: u32,
    delay_min: u32,
    epoch_start: u32,
    ack_cnt: u32,
    tcp_cwnd: u32,
    sample_cnt: u32,
    found: bool,
    round_start: u32,
    end_seq: Seq,
    last_ack: u32,
    curr_rtt: u32,
}

/// One connection's congestion control: what of `struct tcp_sock` it
/// reads and writes is given to each call.
#[derive(Clone, Debug)]
pub struct Cc {
    pub algo: Algo,
    p: CubicParams,
    bic: Bic,
    /// `snd_cwnd_cnt`.
    pub cwnd_cnt: u32,
}

/// What of the connection the calls see.
pub struct Sock<'a> {
    pub cwnd: &'a mut u32,
    pub ssthresh: &'a mut u32,
    pub snd_nxt: Seq,
    pub snd_una: Seq,
    pub now: Instant,
    /// `tcp_is_cwnd_limited`.
    pub cwnd_limited: bool,
    /// `sk_pacing_rate`, bytes a second.
    pub pacing_rate: u64,
    /// `sk_pacing_status` is not `SK_PACING_NONE`: sends are paced.
    pub paced: bool,
}

fn jiffies(now: Instant) -> u32 {
    now.millis() as u32
}

fn usecs(now: Instant) -> u32 {
    now.micros() as u32
}

impl Cc {
    pub fn new(algo: Algo, p: CubicParams) -> Cc {
        Cc {
            algo,
            p,
            bic: Bic::default(),
            cwnd_cnt: 0,
        }
    }

    /// `cubictcp_init`.
    pub fn init(&mut self, snd_nxt: Seq, now: Instant) {
        self.bic = Bic::default();
        if self.algo == Algo::Cubic && self.p.hystart {
            self.hystart_reset(snd_nxt, now);
        }
    }

    fn hystart_reset(&mut self, snd_nxt: Seq, now: Instant) {
        let b = &mut self.bic;
        b.round_start = usecs(now);
        b.last_ack = b.round_start;
        b.end_seq = snd_nxt;
        b.curr_rtt = u32::MAX;
        b.sample_cnt = 0;
    }

    /// `ssthresh`: what the window comes down to at a loss.
    pub fn ssthresh(&mut self, cwnd: u32) -> u32 {
        match self.algo {
            Algo::Reno => (cwnd >> 1).max(2),
            Algo::Cubic => {
                let b = &mut self.bic;
                b.epoch_start = 0;
                b.last_max_cwnd = if cwnd < b.last_max_cwnd && self.p.fast_convergence {
                    cwnd * (BICTCP_BETA_SCALE + self.p.beta) / (2 * BICTCP_BETA_SCALE)
                } else {
                    cwnd
                };
                (cwnd * self.p.beta / BICTCP_BETA_SCALE).max(2)
            }
        }
    }

    /// `set_state` to `TCP_CA_Loss`.
    pub fn on_loss(&mut self, snd_nxt: Seq, now: Instant) {
        if self.algo == Algo::Cubic {
            self.bic = Bic::default();
            self.hystart_reset(snd_nxt, now);
        }
    }

    /// `CA_EVENT_TX_START`: sending again after the pipe ran dry, `idle`
    /// jiffies since the last send.
    pub fn tx_start(&mut self, idle_ms: u32, now: Instant) {
        if self.algo != Algo::Cubic {
            return;
        }
        let b = &mut self.bic;
        if b.epoch_start != 0 && idle_ms as i32 > 0 {
            let n = jiffies(now);
            b.epoch_start = b.epoch_start.wrapping_add(idle_ms);
            if (b.epoch_start.wrapping_sub(n) as i32) > 0 {
                b.epoch_start = n;
            }
        }
    }

    /// `pkts_acked`: an RTT sample (`rtt_us`, none when the ACK gave none).
    pub fn pkts_acked(&mut self, s: &mut Sock, rtt_us: Option<u32>) {
        if self.algo != Algo::Cubic {
            return;
        }
        let Some(rtt) = rtt_us else { return };
        let b = &mut self.bic;
        // Samples right after fast recovery are left out.
        if b.epoch_start != 0 && (jiffies(s.now).wrapping_sub(b.epoch_start) as i32) < HZ as i32 {
            return;
        }
        let delay = rtt.max(1);
        if b.delay_min == 0 || b.delay_min > delay {
            b.delay_min = delay;
        }
        if !b.found
            && *s.cwnd < *s.ssthresh
            && self.p.hystart
            && *s.cwnd >= self.p.hystart_low_window
        {
            self.hystart_update(s, delay);
        }
    }

    fn hystart_update(&mut self, s: &mut Sock, delay: u32) {
        if s.snd_una.after(self.bic.end_seq) {
            self.hystart_reset(s.snd_nxt, s.now);
        }
        let p = self.p;
        let b = &mut self.bic;
        if p.hystart_detect & HYSTART_ACK_TRAIN != 0 {
            let now = usecs(s.now);
            if (now.wrapping_sub(b.last_ack) as i32) <= p.hystart_ack_delta_us as i32 {
                b.last_ack = now;
                // `hystart_ack_delay`, halved without pacing.
                let ack_delay = (65536u64 * 4 * 1_000_000)
                    .checked_div(s.pacing_rate)
                    .map_or(0, |d| d.min(1000) as u32);
                let mut threshold = b.delay_min + ack_delay;
                if !s.paced {
                    threshold >>= 1;
                }
                if (now.wrapping_sub(b.round_start) as i32) > threshold as i32 {
                    b.found = true;
                    *s.ssthresh = *s.cwnd;
                }
            }
        }
        if p.hystart_detect & HYSTART_DELAY != 0 {
            if b.curr_rtt > delay {
                b.curr_rtt = delay;
            }
            if b.sample_cnt < HYSTART_MIN_SAMPLES {
                b.sample_cnt += 1;
            } else {
                let thresh = (b.delay_min >> 3).clamp(4000, 16000);
                if b.curr_rtt > b.delay_min + thresh {
                    b.found = true;
                    *s.ssthresh = *s.cwnd;
                }
            }
        }
    }

    /// `cong_avoid`: `acked` segments were delivered.
    pub fn cong_avoid(&mut self, s: &mut Sock, acked: u32) {
        if !s.cwnd_limited {
            return;
        }
        let mut acked = acked;
        if *s.cwnd < *s.ssthresh {
            acked = slow_start(s, acked);
            if acked == 0 {
                return;
            }
        }
        let w = match self.algo {
            Algo::Reno => *s.cwnd,
            Algo::Cubic => {
                self.update(*s.cwnd, acked, s.now);
                self.bic.cnt
            }
        };
        self.cong_avoid_ai(s, w, acked);
    }

    /// `tcp_cong_avoid_ai`.
    fn cong_avoid_ai(&mut self, s: &mut Sock, w: u32, acked: u32) {
        let w = w.max(1);
        if self.cwnd_cnt >= w {
            self.cwnd_cnt = 0;
            *s.cwnd += 1;
        }
        self.cwnd_cnt += acked;
        if self.cwnd_cnt >= w {
            let delta = self.cwnd_cnt / w;
            self.cwnd_cnt -= delta * w;
            *s.cwnd += delta;
        }
    }

    /// `bictcp_update`.
    fn update(&mut self, cwnd: u32, acked: u32, now: Instant) {
        let p = self.p;
        let b = &mut self.bic;
        let tj = jiffies(now);
        b.ack_cnt += acked;
        let friendly = 'calc: {
            if b.last_cwnd == cwnd && (tj.wrapping_sub(b.last_time) as i32) <= (HZ / 32) as i32 {
                return;
            }
            if b.epoch_start != 0 && tj == b.last_time {
                break 'calc true;
            }
            b.last_cwnd = cwnd;
            b.last_time = tj;
            if b.epoch_start == 0 {
                b.epoch_start = tj;
                b.ack_cnt = acked;
                b.tcp_cwnd = cwnd;
                if b.last_max_cwnd <= cwnd {
                    b.bic_k = 0;
                    b.bic_origin_point = cwnd;
                } else {
                    let factor = cube_factor(p.bic_scale);
                    b.bic_k = cubic_root(factor * (b.last_max_cwnd - cwnd) as u64);
                    b.bic_origin_point = b.last_max_cwnd;
                }
            }
            let mut t = tj.wrapping_sub(b.epoch_start) as i32 as i64 as u64;
            t += (b.delay_min as u64).div_ceil(1000);
            t = (t << BICTCP_HZ) / HZ;
            let k = b.bic_k as u64;
            let offs = k.abs_diff(t);
            let cube_rtt_scale = (p.bic_scale * 10) as u64;
            // Unsigned 64-bit arithmetic as the C it follows: it wraps there.
            let cube = cube_rtt_scale
                .wrapping_mul(offs)
                .wrapping_mul(offs)
                .wrapping_mul(offs);
            let delta = (cube >> (10 + 3 * BICTCP_HZ)) as u32;
            let target = if t < k {
                b.bic_origin_point.wrapping_sub(delta)
            } else {
                b.bic_origin_point + delta
            };
            b.cnt = if target > cwnd {
                cwnd / (target - cwnd)
            } else {
                100 * cwnd
            };
            if b.last_max_cwnd == 0 && b.cnt > 20 {
                b.cnt = 20;
            }
            true
        };
        if friendly && p.tcp_friendliness {
            let beta_scale = 8 * (BICTCP_BETA_SCALE + p.beta) / 3 / (BICTCP_BETA_SCALE - p.beta);
            let delta = (cwnd * beta_scale) >> 3;
            if delta > 0 {
                while b.ack_cnt > delta {
                    b.ack_cnt -= delta;
                    b.tcp_cwnd += 1;
                }
            }
            if b.tcp_cwnd > cwnd {
                let d = b.tcp_cwnd - cwnd;
                let max_cnt = cwnd / d;
                if b.cnt > max_cnt {
                    b.cnt = max_cnt;
                }
            }
        }
        b.cnt = b.cnt.max(2);
    }
}

/// `tcp_slow_start`: what of `acked` was left over at ssthresh.
fn slow_start(s: &mut Sock, acked: u32) -> u32 {
    let cwnd = (*s.cwnd + acked).min(*s.ssthresh);
    let left = acked - (cwnd - *s.cwnd);
    *s.cwnd = cwnd;
    left
}

fn cube_factor(bic_scale: u32) -> u64 {
    (1u64 << (10 + 3 * BICTCP_HZ)) / (bic_scale as u64 * 10)
}

/// `cubic_root`: the cube root, as near as Linux's table and Newton step
/// make it.
fn cubic_root(a: u64) -> u32 {
    const V: [u8; 64] = [
        0, 54, 54, 54, 118, 118, 118, 118, 123, 129, 134, 138, 143, 147, 151, 156, 157, 161, 164,
        168, 170, 173, 176, 179, 181, 185, 187, 190, 192, 194, 197, 199, 200, 202, 204, 206, 209,
        211, 213, 215, 217, 219, 221, 222, 224, 225, 227, 229, 231, 232, 234, 236, 237, 239, 240,
        242, 244, 245, 246, 248, 250, 251, 252, 254,
    ];
    let b = 64 - a.leading_zeros();
    if b < 7 {
        return ((V[a as usize] as u32) + 35) >> 6;
    }
    let b = ((b * 84) >> 8) - 1;
    let shift = a >> (b * 3);
    let mut x = (((V[shift as usize] as u64) + 10) << b) >> 6;
    // Newton-Raphson: x = (2x + a / x^2) / 3.
    x = 2 * x + a / (x * (x - 1));
    x = (x * 341) >> 10;
    x as u32
}

#[cfg(test)]
mod cubic_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssthresh_is_seven_tenths_for_cubic_and_half_for_reno() {
        let mut c = Cc::new(Algo::Cubic, CubicParams::default());
        assert_eq!(c.ssthresh(10), 7);
        let mut r = Cc::new(Algo::Reno, CubicParams::default());
        assert_eq!(r.ssthresh(10), 5);
        assert_eq!(r.ssthresh(3), 2);
    }

    #[test]
    fn cube_root_as_linux() {
        for (a, want) in [
            (0u64, 0u32),
            (27, 3),
            (1000, 10),
            (1 << 30, 1024),
            (8_000_000_000, 2000),
        ] {
            let got = cubic_root(a);
            assert!((got as i64 - want as i64).abs() <= 1, "{a}: {got}");
        }
    }

    #[test]
    fn slow_start_stops_at_ssthresh() {
        let (mut cwnd, mut ss) = (10, 12);
        let mut s = Sock {
            cwnd: &mut cwnd,
            ssthresh: &mut ss,
            snd_nxt: Seq(0),
            snd_una: Seq(0),
            now: Instant(0),
            cwnd_limited: true,
            pacing_rate: 0,
            paced: false,
        };
        assert_eq!(slow_start(&mut s, 5), 3);
        assert_eq!(cwnd, 12);
    }
}
