//! Two connections talking through a wire that lies: segments dropped,
//! doubled, reordered and mangled (sequence and ACK numbers anywhere,
//! any flags, windows, SACK blocks, timestamps, MSS and window scale),
//! with the programs writing, reading, closing and aborting at random.
//! Nothing a peer sends may make the engine panic or overflow (debug
//! builds check arithmetic), loop without end, or break what the
//! program is told.

use super::*;
use crate::wire::{self, Options, Segment};
use alloc::vec;
use alloc::vec::Vec;

/// xorshift64*: the same run for the same seed, no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, one_in: u64) -> bool {
        self.below(one_in) == 0
    }
}

#[derive(Clone)]
struct Wire {
    seq: Seq,
    ack: Seq,
    flags: u16,
    window: u16,
    urgent: u16,
    options: Options,
    payload: Vec<u8>,
}

impl Wire {
    fn of(out: &Out, c: &Conn) -> Wire {
        let (a, b) = c.payload_of(out);
        let mut payload = a.to_vec();
        payload.extend_from_slice(b);
        Wire {
            seq: out.seq,
            ack: out.ack,
            flags: out.flags,
            window: out.window,
            urgent: 0,
            options: out.options.clone(),
            payload,
        }
    }
    fn segment(&self) -> Segment<'_> {
        Segment {
            src_port: 1,
            dst_port: 2,
            seq: self.seq,
            ack: self.ack,
            flags: self.flags,
            window: self.window,
            urgent: self.urgent,
            options: self.options.clone(),
            payload: &self.payload,
        }
    }
}

fn mangle(r: &mut Rng, w: &mut Wire) {
    match r.below(12) {
        0 => w.seq = Seq(r.next() as u32),
        1 => w.seq = w.seq + (r.below(200_000) as u32).wrapping_sub(100_000),
        2 => w.ack = Seq(r.next() as u32),
        3 => w.ack = w.ack + (r.below(200_000) as u32).wrapping_sub(100_000),
        4 => w.flags = r.below(0x200) as u16,
        5 => w.window = r.next() as u16,
        6 => w.urgent = r.next() as u16,
        7 => {
            let n = 1 + r.below(4) as usize;
            w.options.sack = (0..n)
                .map(|_| {
                    let base = w.ack + (r.below(2_000_000) as u32).wrapping_sub(1_000_000);
                    let len = r.next() as u32 % 100_000;
                    if r.chance(3) {
                        (base + len, base)
                    } else {
                        (base, base + len)
                    }
                })
                .collect();
        }
        8 => {
            w.options.timestamp = Some((r.next() as u32, r.next() as u32));
        }
        9 => {
            w.options.mss = Some(r.next() as u16 % 3000);
            w.options.wscale = Some(r.below(20) as u8);
            w.options.sack_perm = r.chance(2);
        }
        10 => {
            let n = r.below(3000) as usize;
            w.payload = (0..n).map(|_| r.next() as u8).collect();
        }
        _ => w.options.fastopen = Some(vec![0u8; 8]),
    }
}

fn cfg(r: &mut Rng) -> Config {
    Config {
        mss: 88 + r.below(1400) as u16,
        timestamps: r.chance(2),
        sack: !r.chance(4),
        window_scaling: !r.chance(4),
        ecn: r.below(3) as u8,
        nodelay: r.chance(2),
        tlp: !r.chance(3),
        mtu_probing: r.below(3) as u8,
        cc: if r.chance(2) { Algo::Cubic } else { Algo::Reno },
        rcv_space: 1024 + r.below(300_000) as u32,
        ..Config::default()
    }
}

fn drive(c: &mut Conn, r: &mut Rng, now: Instant) {
    match r.below(10) {
        0..=3 => {
            let n = r.below(40_000) as usize;
            let bytes = vec![0x5a; n];
            let took = c.send(&bytes);
            assert!(took <= n);
        }
        4 | 5 => {
            let mut buf = vec![0u8; r.below(70_000) as usize];
            let got = c.recv(&mut buf);
            assert!(got <= buf.len());
        }
        6 => c.set_cork(r.chance(2)),
        7 if r.chance(60) => c.close(),
        8 if r.chance(200) => c.abort(now),
        _ => c.set_more(r.chance(2)),
    }
    let _ = c.info(now);
    let _ = c.send_mss();
}

/// One run; `true` when both ends ever reached ESTABLISHED.
fn run(seed: u64) -> bool {
    let mut r = Rng(seed | 1);
    let mut now = Instant::from_millis(1);
    let mut a = Conn::connect(cfg(&mut r), Seq(r.next() as u32), now);
    let mut b: Option<Conn> = None;
    let b_cfg = cfg(&mut r);
    let b_iss = Seq(r.next() as u32);
    let by_ref = r.chance(2);
    a.set_payload_by_reference(by_ref);
    let mut to_b: Vec<Wire> = Vec::new();
    let mut to_a: Vec<Wire> = Vec::new();
    let mut established = false;
    let mangle_one_in = [3, 5, 20, 100][r.below(4) as usize];
    for _ in 0..400 {
        now = now + Duration::from_micros(r.below(300_000));
        // Outputs of each end, bounded: an end that never stops sending
        // is a bug of its own.
        for (c, q) in [(Some(&mut a), &mut to_b), (b.as_mut(), &mut to_a)] {
            let Some(c) = c else { continue };
            c.poll(now);
            let mut n = 0;
            while let Some(out) = c.output(now) {
                n += 1;
                assert!(n < 2000, "seed {seed}: an end that never stops sending");
                q.push(Wire::of(&out, c));
            }
            let _ = c.take_events();
            let _ = c.poll_at();
        }
        for (q, into_b) in [(&mut to_b, true), (&mut to_a, false)] {
            let mut pending = core::mem::take(q);
            if r.chance(4) && pending.len() > 1 {
                let i = r.below(pending.len() as u64) as usize;
                let j = r.below(pending.len() as u64) as usize;
                pending.swap(i, j);
            }
            for mut w in pending {
                if r.chance(10) {
                    continue;
                }
                if r.chance(mangle_one_in) {
                    mangle(&mut r, &mut w);
                }
                let copies = if r.chance(15) { 2 } else { 1 };
                for _ in 0..copies {
                    let seg = w.segment();
                    if into_b {
                        match b.as_mut() {
                            Some(b) => b.input(&seg, now),
                            None if seg.has(wire::SYN) && !seg.has(wire::ACK) => {
                                b = Some(Conn::accept(b_cfg.clone(), b_iss, &seg, now));
                            }
                            None => {}
                        }
                    } else {
                        a.input(&seg, now);
                    }
                }
            }
        }
        drive(&mut a, &mut r, now);
        if let Some(b) = b.as_mut() {
            drive(b, &mut r, now);
        }
        if a.state() == State::Established
            && b.as_ref().map(|b| b.state()) == Some(State::Established)
        {
            established = true;
        }
    }
    established
}

#[test]
fn a_lying_wire_never_breaks_the_engine() {
    let mut up = 0;
    let runs: u64 = option_env!("TCP_FUZZ_RUNS")
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    for seed in 0..runs {
        let s = 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(seed + 1);
        up += run(s) as u32;
    }
    // The wire lies only now and then: most pairs still connect.
    assert!(up > runs as u32 / 2, "only {up} of {runs} connected");
}

/// Every panic of many runs, each place once with its first seed:
/// `N=20000 cargo test --lib survey -- --ignored --nocapture`.
#[test]
#[ignore]
fn survey() {
    use std::sync::Mutex;
    static SEEN: Mutex<Vec<(std::string::String, u64)>> = Mutex::new(Vec::new());
    std::panic::set_hook(std::boxed::Box::new(|i| {
        let l = i
            .location()
            .map(|l| {
                std::format!(
                    "{}:{} {}",
                    l.file(),
                    l.line(),
                    i.payload().downcast_ref::<&str>().copied().unwrap_or("")
                )
            })
            .unwrap_or_default();
        SEEN.lock().unwrap().push((l, 0));
    }));
    let runs: u64 = std::env::var("N")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3000);
    for seed in 0..runs {
        let s = 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(seed + 1);
        if std::panic::catch_unwind(|| run(s)).is_err() {
            SEEN.lock().unwrap().last_mut().unwrap().1 = seed;
        }
    }
    let v = SEEN.lock().unwrap();
    let mut m: std::collections::BTreeMap<&str, (u32, u64)> = Default::default();
    for (l, s) in v.iter() {
        let e = m.entry(l).or_insert((0, *s));
        e.0 += 1;
    }
    for (l, (n, s)) in m {
        std::eprintln!("{n:5} {l} (seed {s})");
    }
}
