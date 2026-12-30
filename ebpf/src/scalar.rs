//! What the verifier knows about a number: an unsigned and a signed range.
//!
//! Every operation here is an over-approximation: if the inputs lie in
//! their ranges, the concrete result ([`crate::alu`]) lies in the answer's.
//! That is the only property the verifier needs from this file, and it is
//! what the tests check against [`crate::alu`] on random values. Where a
//! bound is not obvious the answer is "anything" ([`Scalar::UNKNOWN`]):
//! losing precision only refuses programs, it never lets a bad one through.
//!
//! Both inputs known is folded with the concrete operation itself (the
//! caller does that, `verifier`), so constants are exact.

use crate::insn::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Scalar {
    pub umin: u64,
    pub umax: u64,
    pub smin: i64,
    pub smax: i64,
}

const SIGN: u64 = 1 << 63;

/// The smallest `2^k - 1` at or above `x`.
fn ones_up_to(x: u64) -> u64 {
    if x == 0 {
        0
    } else {
        u64::MAX >> x.leading_zeros()
    }
}

impl Scalar {
    pub const UNKNOWN: Scalar = Scalar {
        umin: 0,
        umax: u64::MAX,
        smin: i64::MIN,
        smax: i64::MAX,
    };

    pub fn konst(v: u64) -> Scalar {
        Scalar {
            umin: v,
            umax: v,
            smin: v as i64,
            smax: v as i64,
        }
    }

    /// `[lo, hi]` unsigned.
    pub fn urange(lo: u64, hi: u64) -> Scalar {
        Scalar {
            umin: lo,
            umax: hi,
            ..Scalar::UNKNOWN
        }
        .norm()
    }

    /// `[lo, hi]` signed.
    pub fn srange(lo: i64, hi: i64) -> Scalar {
        Scalar {
            smin: lo,
            smax: hi,
            ..Scalar::UNKNOWN
        }
        .norm()
    }

    /// Any value of `bytes` bytes, zero-extended.
    pub fn width(bytes: usize) -> Scalar {
        if bytes >= 8 {
            Scalar::UNKNOWN
        } else {
            Scalar::urange(0, (1u64 << (bytes * 8)) - 1)
        }
    }

    pub fn as_const(&self) -> Option<u64> {
        (self.umin == self.umax).then_some(self.umin)
    }

    /// Tighten each range with what the other says; `None` when nothing is
    /// left (an impossible branch).
    pub fn tighten(mut self) -> Option<Scalar> {
        for _ in 0..2 {
            if self.umin > self.umax || self.smin > self.smax {
                return None;
            }
            // Unsigned range in one sign half: the same numbers, signed.
            if (self.umin ^ self.umax) & SIGN == 0 {
                self.smin = self.smin.max(self.umin as i64);
                self.smax = self.smax.min(self.umax as i64);
            }
            // Signed range in one sign half: the same numbers, unsigned.
            if (self.smin >= 0) == (self.smax >= 0) {
                self.umin = self.umin.max(self.smin as u64);
                self.umax = self.umax.min(self.smax as u64);
            }
        }
        (self.umin <= self.umax && self.smin <= self.smax).then_some(self)
    }

    /// [`Scalar::tighten`] of a range that cannot be empty.
    fn norm(self) -> Scalar {
        self.tighten().unwrap_or(Scalar::UNKNOWN)
    }

    /// The range of the low 32 bits, as a range of `[0, 2^32)`.
    pub fn low32(&self) -> (u64, u64) {
        const M: u64 = 0xffff_ffff;
        if self.umin >> 32 == self.umax >> 32 {
            (self.umin & M, self.umax & M)
        } else {
            (0, M)
        }
    }

    /// The result of the 64-bit `op` on `self` and `src`, when the
    /// instruction's `off` (signed division, sign-extending move) and `imm`
    /// (byte swap width) are as given. Both constant is the caller's: it
    /// folds them exactly.
    pub fn alu64(self, op: u8, off: i16, src: Scalar) -> Scalar {
        let a = self;
        let b = src;
        let r = match op {
            ADD => {
                let u = match (a.umin.checked_add(b.umin), a.umax.checked_add(b.umax)) {
                    (Some(lo), Some(hi)) => (lo, hi),
                    _ => (0, u64::MAX),
                };
                let s = match (a.smin.checked_add(b.smin), a.smax.checked_add(b.smax)) {
                    (Some(lo), Some(hi)) => (lo, hi),
                    _ => (i64::MIN, i64::MAX),
                };
                Scalar {
                    umin: u.0,
                    umax: u.1,
                    smin: s.0,
                    smax: s.1,
                }
            }
            SUB => {
                let u = if a.umin >= b.umax {
                    (a.umin - b.umax, a.umax - b.umin)
                } else {
                    (0, u64::MAX)
                };
                let s = match (a.smin.checked_sub(b.smax), a.smax.checked_sub(b.smin)) {
                    (Some(lo), Some(hi)) => (lo, hi),
                    _ => (i64::MIN, i64::MAX),
                };
                Scalar {
                    umin: u.0,
                    umax: u.1,
                    smin: s.0,
                    smax: s.1,
                }
            }
            MUL => match a.umax.checked_mul(b.umax) {
                Some(hi) => Scalar::urange(a.umin * b.umin, hi),
                None => Scalar::UNKNOWN,
            },
            // A zero divisor answers 0, which `0..` already holds.
            DIV if off == 0 => match a.umax.checked_div(b.umin) {
                Some(hi) => Scalar::urange(a.umin / b.umax, hi),
                None => Scalar::urange(0, a.umax),
            },
            MOD if off == 0 => {
                if b.umin == 0 {
                    Scalar::urange(0, a.umax)
                } else {
                    Scalar::urange(0, a.umax.min(b.umax - 1))
                }
            }
            AND => Scalar::urange(0, a.umax.min(b.umax)),
            OR => Scalar::urange(a.umin.max(b.umin), ones_up_to(a.umax.max(b.umax))),
            XOR => Scalar::urange(0, ones_up_to(a.umax.max(b.umax))),
            LSH if b.umax < 64 => {
                if a.umax <= u64::MAX >> b.umax {
                    Scalar::urange(a.umin << b.umin, a.umax << b.umax)
                } else {
                    Scalar::UNKNOWN
                }
            }
            RSH if b.umax < 64 => Scalar::urange(a.umin >> b.umax, a.umax >> b.umin),
            ARSH if b.umax < 64 => {
                let lo = (a.smin >> b.umin).min(a.smin >> b.umax);
                let hi = (a.smax >> b.umin).max(a.smax >> b.umax);
                Scalar::srange(lo, hi)
            }
            MOV => match off {
                8 => Scalar::srange(i8::MIN as i64, i8::MAX as i64),
                16 => Scalar::srange(i16::MIN as i64, i16::MAX as i64),
                32 => Scalar::srange(i32::MIN as i64, i32::MAX as i64),
                _ => b,
            },
            _ => Scalar::UNKNOWN,
        };
        r.norm()
    }

    /// The result of the 32-bit `op` (zero-extended) on the low halves.
    pub fn alu32(self, op: u8, off: i16, src: Scalar) -> Scalar {
        const M: u64 = 0xffff_ffff;
        let (alo, ahi) = self.low32();
        let (blo, bhi) = src.low32();
        let full = Scalar::urange(0, M);
        let r = match op {
            ADD if ahi + bhi <= M => Scalar::urange(alo + blo, ahi + bhi),
            SUB if alo >= bhi => Scalar::urange(alo - bhi, ahi - blo),
            MUL if ahi.checked_mul(bhi).is_some_and(|p| p <= M) => {
                Scalar::urange(alo * blo, ahi * bhi)
            }
            DIV if off == 0 => match ahi.checked_div(blo) {
                Some(hi) => Scalar::urange(alo / bhi, hi),
                None => Scalar::urange(0, ahi),
            },
            MOD if off == 0 => {
                if blo == 0 {
                    Scalar::urange(0, ahi)
                } else {
                    Scalar::urange(0, ahi.min(bhi - 1))
                }
            }
            AND => Scalar::urange(0, ahi.min(bhi)),
            OR => Scalar::urange(alo.max(blo), ones_up_to(ahi.max(bhi))),
            XOR => Scalar::urange(0, ones_up_to(ahi.max(bhi))),
            LSH if bhi < 32 && ahi <= M >> bhi => Scalar::urange(alo << blo, ahi << bhi),
            RSH if bhi < 32 => Scalar::urange(alo >> bhi, ahi >> blo),
            MOV if off == 0 => Scalar::urange(blo, bhi),
            _ => full,
        };
        r.norm()
    }

    /// Whether `self op src` (64-bit, unsigned or signed as `op` says) is
    /// always true (`Some(true)`), never (`Some(false)`), or either.
    pub fn compare(&self, op: u8, src: &Scalar) -> Option<bool> {
        let (a, b) = (self, src);
        match op {
            JEQ => {
                if let (Some(x), Some(y)) = (a.as_const(), b.as_const()) {
                    Some(x == y)
                } else if a.umin > b.umax || a.umax < b.umin || a.smin > b.smax || a.smax < b.smin {
                    Some(false)
                } else {
                    None
                }
            }
            JNE => a.compare(JEQ, b).map(|t| !t),
            JGT => decide(a.umin > b.umax, a.umax <= b.umin),
            JGE => decide(a.umin >= b.umax, a.umax < b.umin),
            JLT => decide(a.umax < b.umin, a.umin >= b.umax),
            JLE => decide(a.umax <= b.umin, a.umin > b.umax),
            JSGT => decide(a.smin > b.smax, a.smax <= b.smin),
            JSGE => decide(a.smin >= b.smax, a.smax < b.smin),
            JSLT => decide(a.smax < b.smin, a.smin >= b.smax),
            JSLE => decide(a.smax <= b.smin, a.smin > b.smax),
            JSET => {
                if let (Some(x), Some(y)) = (a.as_const(), b.as_const()) {
                    Some(x & y != 0)
                } else if ones_up_to(a.umax) & ones_up_to(b.umax) == 0 {
                    Some(false)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// What the two operands can be once `self op src` is known to be
    /// `taken` (64-bit). `None` when that cannot happen.
    pub fn refine(self, op: u8, src: Scalar, taken: bool) -> Option<(Scalar, Scalar)> {
        // `JSET` not taken has no opposite jump: nothing is learnt, and the
        // path is as possible as before. (Answering `None` here would cut
        // a path the program can take: never.)
        let op = match (taken, negate(op)) {
            (true, _) => op,
            (false, Some(n)) => n,
            (false, None) => return Some((self, src)),
        };
        let (mut a, mut b) = (self, src);
        match op {
            JEQ => {
                let both = Scalar {
                    umin: a.umin.max(b.umin),
                    umax: a.umax.min(b.umax),
                    smin: a.smin.max(b.smin),
                    smax: a.smax.min(b.smax),
                };
                a = both;
                b = both;
            }
            JNE => {
                if let Some(c) = b.as_const() {
                    a = not_equal(a, c)?;
                }
                if let Some(c) = a.as_const() {
                    b = not_equal(b, c)?;
                }
            }
            JGT => {
                a.umin = a.umin.max(b.umin.checked_add(1)?);
                b.umax = b.umax.min(a.umax.checked_sub(1)?);
            }
            JGE => {
                a.umin = a.umin.max(b.umin);
                b.umax = b.umax.min(a.umax);
            }
            JLT => return b.refine(JGT, a, true).map(|(b, a)| (a, b)),
            JLE => return b.refine(JGE, a, true).map(|(b, a)| (a, b)),
            JSGT => {
                a.smin = a.smin.max(b.smin.checked_add(1)?);
                b.smax = b.smax.min(a.smax.checked_sub(1)?);
            }
            JSGE => {
                a.smin = a.smin.max(b.smin);
                b.smax = b.smax.min(a.smax);
            }
            JSLT => return b.refine(JSGT, a, true).map(|(b, a)| (a, b)),
            JSLE => return b.refine(JSGE, a, true).map(|(b, a)| (a, b)),
            // `JSET` taken or not says nothing a range can hold, but a
            // range that has no common bit with a constant can't take it.
            JSET => {}
            _ => {}
        }
        Some((a.tighten()?, b.tighten()?))
    }
}

/// `taken`/`not` as an answer to [`Scalar::compare`].
fn decide(always: bool, never: bool) -> Option<bool> {
    if always {
        Some(true)
    } else if never {
        Some(false)
    } else {
        None
    }
}

/// The jump that is taken exactly when `op` is not. `JSET` has none.
fn negate(op: u8) -> Option<u8> {
    Some(match op {
        JEQ => JNE,
        JNE => JEQ,
        JGT => JLE,
        JLE => JGT,
        JGE => JLT,
        JLT => JGE,
        JSGT => JSLE,
        JSLE => JSGT,
        JSGE => JSLT,
        JSLT => JSGE,
        _ => return None,
    })
}

/// `a` with `c` taken out, where that shrinks a bound.
fn not_equal(mut a: Scalar, c: u64) -> Option<Scalar> {
    if a.umin == c {
        a.umin = a.umin.checked_add(1)?;
    }
    if a.umax == c {
        a.umax = a.umax.checked_sub(1)?;
    }
    if a.smin == c as i64 {
        a.smin = a.smin.checked_add(1)?;
    }
    if a.smax == c as i64 {
        a.smax = a.smax.checked_sub(1)?;
    }
    a.tighten()
}
