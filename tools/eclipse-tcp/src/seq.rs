//! Sequence numbers, which wrap at 2^32 and compare within half of it
//! (RFC 9293 section 3.4, Linux's `before` and `after`).

use core::cmp::Ordering;
use core::ops::{Add, Sub};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Seq(pub u32);

impl Seq {
    /// Whether `self` comes before `other`.
    pub fn before(self, other: Seq) -> bool {
        (self.0.wrapping_sub(other.0) as i32) < 0
    }
    /// Whether `self` comes after `other`.
    pub fn after(self, other: Seq) -> bool {
        other.before(self)
    }
    /// The later of the two.
    pub fn max(self, other: Seq) -> Seq {
        if self.before(other) {
            other
        } else {
            self
        }
    }
    /// The earlier of the two.
    pub fn min(self, other: Seq) -> Seq {
        if self.before(other) {
            self
        } else {
            other
        }
    }
    /// Whether `lo <= self < hi`.
    pub fn within(self, lo: Seq, hi: Seq) -> bool {
        !self.before(lo) && self.before(hi)
    }
}

impl PartialOrd for Seq {
    fn partial_cmp(&self, other: &Seq) -> Option<Ordering> {
        Some(if self == other {
            Ordering::Equal
        } else if self.before(*other) {
            Ordering::Less
        } else {
            Ordering::Greater
        })
    }
}

impl Add<u32> for Seq {
    type Output = Seq;
    fn add(self, n: u32) -> Seq {
        Seq(self.0.wrapping_add(n))
    }
}

impl Sub<u32> for Seq {
    type Output = Seq;
    fn sub(self, n: u32) -> Seq {
        Seq(self.0.wrapping_sub(n))
    }
}

impl Sub<Seq> for Seq {
    type Output = u32;
    /// How far `self` is past `other` (the caller knows it is not before).
    fn sub(self, other: Seq) -> u32 {
        self.0.wrapping_sub(other.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_compare_across_the_wrap() {
        let a = Seq(u32::MAX - 5);
        let b = a + 10;
        assert_eq!(b, Seq(4));
        assert!(a.before(b));
        assert!(b.after(a));
        assert_eq!(b - a, 10);
        assert!(Seq(0).within(a, b));
        assert!(!b.within(a, b));
        assert_eq!(a.max(b), b);
        assert!(a < b);
    }
}
