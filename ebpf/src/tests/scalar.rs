//! The range arithmetic against the concrete one, on random values: for
//! values inside the input ranges, the result must lie in the answer's.

use crate::insn::*;
use crate::scalar::Scalar;

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    /// A number with a bias towards edges: small, near powers of two,
    /// near the sign bit, near the top.
    pub fn edgy(&mut self) -> u64 {
        match self.below(6) {
            0 => self.below(16),
            1 => (1u64 << self.below(64))
                .wrapping_add(self.below(3))
                .wrapping_sub(1),
            2 => u64::MAX - self.below(16),
            3 => (1u64 << 63).wrapping_add(self.below(16)).wrapping_sub(8),
            4 => self.next() & 0xffff_ffff,
            _ => self.next(),
        }
    }
}

fn contains(s: &Scalar, v: u64) -> bool {
    s.umin <= v && v <= s.umax && s.smin <= v as i64 && v as i64 <= s.smax
}

/// A random range and a value in it.
fn sample(rng: &mut Rng) -> (Scalar, u64) {
    let a = rng.edgy();
    let b = if rng.below(3) == 0 { a } else { rng.edgy() };
    let s = if rng.below(2) == 0 {
        Scalar::urange(a.min(b), a.max(b))
    } else {
        let (x, y) = (a as i64, b as i64);
        Scalar::srange(x.min(y), x.max(y))
    };
    // A value inside: try the bounds, then random points.
    let v = match rng.below(4) {
        0 => s.umin,
        1 => s.umax,
        _ => {
            let span = s.umax - s.umin;
            s.umin
                + if span == u64::MAX {
                    rng.next()
                } else {
                    rng.below(span + 1)
                }
        }
    };
    if contains(&s, v) {
        (s, v)
    } else {
        (Scalar::konst(v), v)
    }
}

const OPS: [u8; 12] = [ADD, SUB, MUL, DIV, OR, AND, LSH, RSH, MOD, XOR, ARSH, MOV];

#[test]
fn alu_ranges_contain_the_results() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..400_000 {
        let (a, x) = sample(&mut rng);
        let (b, y) = sample(&mut rng);
        let op = OPS[rng.below(OPS.len() as u64) as usize];
        let off = match op {
            DIV | MOD if rng.below(2) == 0 => 1,
            MOV => [0, 8, 16, 32][rng.below(4) as usize],
            _ => 0,
        };
        let r64 = a.alu64(op, off, b);
        let v64 = crate::alu::alu64(op, off, x, y);
        assert!(
            contains(&r64, v64),
            "64 {op:#x} off {off}: {a:?} {x:#x} / {b:?} {y:#x} -> {r64:?} {v64:#x}"
        );
        let off32 = if op == MOV && off == 32 { 0 } else { off };
        let r32 = a.alu32(op, off32, b);
        let v32 = crate::alu::alu32(op, off32, x, y, false);
        assert!(
            contains(&r32, v32),
            "32 {op:#x}: {a:?} {x:#x} / {b:?} {y:#x} -> {r32:?} {v32:#x}"
        );
    }
}

const JOPS: [u8; 11] = [JEQ, JNE, JGT, JGE, JLT, JLE, JSGT, JSGE, JSLT, JSLE, JSET];

#[test]
fn jump_decisions_and_refinements_are_sound() {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    for _ in 0..400_000 {
        let (a, x) = sample(&mut rng);
        let (b, y) = sample(&mut rng);
        let op = JOPS[rng.below(JOPS.len() as u64) as usize];
        let t = crate::alu::jump_taken(op, x, y, true);
        if let Some(d) = a.compare(op, &b) {
            assert_eq!(d, t, "{op:#x} {a:?} {x:#x} {b:?} {y:#x}");
        }
        match a.refine(op, b, t) {
            Some((ra, rb)) => {
                assert!(
                    contains(&ra, x) && contains(&rb, y),
                    "{op:#x} {t} {a:?} {x:#x} {b:?} {y:#x} -> {ra:?} {rb:?}"
                );
            }
            None => panic!("refine said impossible: {op:#x} {t} {a:?} {x:#x} {b:?} {y:#x}"),
        }
    }
}
