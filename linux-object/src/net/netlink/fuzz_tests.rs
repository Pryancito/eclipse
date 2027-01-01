//! Netlink messages as a program that lies writes them: any type and
//! flags, fixed parts too short or too long, attributes whose lengths run
//! past their message, nest into nothing or are zero, several messages in
//! one write, the last one cut. Whatever is asked, a write answers, and
//! the kernel does not panic: netlink is open to every program.

use super::*;
use crate::net::test_card::a_machine;
use alloc::vec::Vec;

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
}

/// The types worth asking: every `RTM_*` this kernel reads, the qdisc
/// ones, the generic ones, and now and then any at all.
fn a_type(r: &mut Rng) -> u16 {
    const KNOWN: [u16; 20] = [
        16, 17, 18, 19, 20, 21, 22, 24, 25, 26, 28, 29, 30, 36, 37, 38, 0x10, 0x11, 0x12, 0x13,
    ];
    match r.below(8) {
        0 => r.next() as u16,
        1 => r.below(0x80) as u16,
        _ => KNOWN[r.below(KNOWN.len() as u64) as usize],
    }
}

/// Attributes, nested now and then, with lengths that do not always say
/// the truth.
fn attrs(r: &mut Rng, out: &mut Vec<u8>, depth: u32) {
    for _ in 0..r.below(6) {
        let kind = match r.below(4) {
            0 => r.next() as u16,
            _ => r.below(64) as u16 | if r.below(4) == 0 { 0x8000 } else { 0 },
        };
        let start = out.len();
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&kind.to_ne_bytes());
        if depth < 3 && r.below(3) == 0 {
            attrs(r, out, depth + 1);
        } else {
            for _ in 0..r.below(24) {
                out.push(r.next() as u8);
            }
        }
        let true_len = (out.len() - start) as u16;
        let said = match r.below(6) {
            0 => r.next() as u16,
            1 => r.below(4) as u16,
            2 => true_len.wrapping_add(r.below(8) as u16),
            _ => true_len,
        };
        out[start..start + 2].copy_from_slice(&said.to_ne_bytes());
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
}

fn message(r: &mut Rng) -> Vec<u8> {
    let mut m = Vec::new();
    m.extend_from_slice(&[0u8; 4]);
    m.extend_from_slice(&a_type(r).to_ne_bytes());
    let flags = match r.below(3) {
        0 => r.next() as u16,
        _ => 0x1 | [0, 0x4, 0x300, 0x400, 0x200 | 0x400, 0x100][r.below(6) as usize],
    };
    m.extend_from_slice(&flags.to_ne_bytes());
    m.extend_from_slice(&(r.next() as u32).to_ne_bytes());
    m.extend_from_slice(&0u32.to_ne_bytes());
    // The fixed part: nothing, too little, or as much as `ifinfomsg`,
    // `ifaddrmsg`, `rtmsg`, `ndmsg`, `tcmsg` or `genlmsghdr` take.
    let body = [0usize, 1, 2, 4, 8, 12, 16, 20, 24][r.below(9) as usize];
    for i in 0..body {
        // Families and indexes small enough to mean something.
        m.push(if i == 0 {
            [0, 2, 10, 7, 17][r.below(5) as usize]
        } else {
            r.below(4) as u8
        });
    }
    while m.len() % 4 != 0 {
        m.push(0);
    }
    attrs(r, &mut m, 0);
    let len = m.len() as u32;
    let said = match r.below(8) {
        0 => r.next() as u32,
        1 => len.saturating_sub(r.below(16) as u32),
        _ => len,
    };
    m[..4].copy_from_slice(&said.to_ne_bytes());
    m
}

fn batch(r: &mut Rng) -> Vec<u8> {
    let mut all = Vec::new();
    for _ in 0..1 + r.below(3) {
        all.extend_from_slice(&message(r));
    }
    if r.below(5) == 0 {
        let cut = r.below(all.len() as u64 + 1) as usize;
        all.truncate(cut);
    }
    all
}

#[test]
fn a_lying_program_never_breaks_netlink() {
    let _m = a_machine();
    let mut r = Rng(0x5eed_1234_abcd_ef01);
    let runs = option_env!("NL_FUZZ_RUNS")
        .and_then(|s| s.parse().ok())
        .unwrap_or(3000u32);
    let (mut acks, mut errors, mut answers) = (0u32, 0u32, 0u32);
    for i in 0..runs {
        let req = batch(&mut r);
        let nl = match i % 3 {
            0 => NetlinkSocketState::new_generic(SocketType::SOCK_RAW, i % 2 == 0),
            _ => NetlinkSocketState::new_of(SocketType::SOCK_RAW, i % 2 == 0),
        };
        let _ = Socket::write(&nl, &req, None);
        // Something answers: the requests reach the handlers.
        let out = core::mem::take(&mut *nl.data.lock());
        for m in &out {
            let kind = u16::from_ne_bytes([m[4], m[5]]);
            if kind == u16::from(NetlinkMessageType::Error) {
                let errno = i32::from_ne_bytes([m[16], m[17], m[18], m[19]]);
                acks += (errno == 0) as u32;
                errors += (errno != 0) as u32;
            } else {
                answers += 1;
            }
        }
    }
    assert!(
        acks > 0 && errors > runs / 10 && answers > runs / 100,
        "{} acks, {} errors, {} answers",
        acks,
        errors,
        answers
    );
}
