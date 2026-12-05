//! The frame allocator's bitmap, proved with Verus.
//!
//! One bit per physical frame, set while the frame is free. A tree of
//! 16-way nodes (the `bitmap-allocator` crate's segment tree, which this
//! replaces with the same layout) finds a free frame in a few steps: each
//! node keeps a 16-bit summary with a bit set for every child that still
//! has a free frame. `docs/README-verus.md` lists what is proved.
#![no_std]
#![allow(unused)]

use core::ops::Range;
use vstd::prelude::*;
// Proof-only: erased, with the proofs that use them, outside Verus.
#[cfg(verus_keep_ghost)]
use vstd::arithmetic::div_mod::{
    lemma_fundamental_div_mod, lemma_fundamental_div_mod_converse, lemma_mod_pos_bound,
};
#[cfg(verus_keep_ghost)]
use vstd::arithmetic::power2::{lemma2_to64, lemma_pow2_strictly_increases, pow2};
#[cfg(verus_keep_ghost)]
use vstd::bits::{lemma_usize_shl_is_mul, lemma_usize_shr_is_div};
#[cfg(verus_keep_ghost)]
use vstd::std_specs::bits::axiom_u16_trailing_zeros;

verus! {

/// Bit `i` of `x`.
pub open spec fn bit(x: u16, i: int) -> bool {
    (x >> (i as u16)) & 1u16 == 1u16
}

/// No bit of `v` is set.
pub open spec fn none_set(v: Seq<bool>) -> bool {
    forall|k: int| 0 <= k < v.len() ==> !#[trigger] v[k]
}

/// No bit of `v` at or after `key` is set.
pub open spec fn none_from(v: Seq<bool>, key: int) -> bool {
    forall|k: int| key <= k < v.len() ==> !#[trigger] v[k]
}

/// `k` is the first set bit of `v` at or after `key`.
pub open spec fn first_from(v: Seq<bool>, key: int, k: int) -> bool {
    &&& key <= k < v.len()
    &&& v[k]
    &&& none_from(v.subrange(0, k), key)
}

/// `v` with the bits in `start..end` set to `val`.
pub open spec fn with_range(v: Seq<bool>, start: int, end: int, val: bool) -> Seq<bool> {
    Seq::new(v.len(), |m: int| if start <= m < end { val } else { v[m] })
}

/// A bitmap of `cap()` bits.
pub trait Bits: Sized {
    /// How many bits.
    spec fn cap() -> nat;

    /// The bitmap of this type fits a `usize` with room to spare.
    spec fn cap_ok() -> bool;

    /// The bits, `true` for free.
    spec fn view(&self) -> Seq<bool>;

    /// The node's summaries agree with what is below them.
    spec fn wf(&self) -> bool;

    proof fn lemma_cap()
        requires
            Self::cap_ok(),
        ensures
            16 <= Self::cap() <= 0x1000_0000,
    ;

    proof fn lemma_len(&self)
        ensures
            self.view().len() == Self::cap(),
    ;

    fn capacity() -> (c: usize)
        requires
            Self::cap_ok(),
        ensures
            c == Self::cap(),
    ;

    /// No bit is free.
    fn is_empty(&self) -> (b: bool)
        requires
            self.wf(),
            Self::cap_ok(),
        ensures
            b == none_set(self.view()),
    ;

    /// Whether bit `key` is free.
    fn test(&self, key: usize) -> (b: bool)
        requires
            self.wf(),
            Self::cap_ok(),
            key < Self::cap(),
        ensures
            b == self.view()[key as int],
    ;

    /// Takes the lowest free bit.
    fn alloc(&mut self) -> (r: Option<usize>)
        requires
            old(self).wf(),
            Self::cap_ok(),
        ensures
            final(self).wf(),
            match r {
                Some(k) => first_from(old(self).view(), 0, k as int) && final(self).view()
                    == old(self).view().update(k as int, false),
                None => none_set(old(self).view()) && *final(self) == *old(self),
            },
    ;

    /// The lowest free bit at or after `key`.
    fn next(&self, key: usize) -> (r: Option<usize>)
        requires
            self.wf(),
            Self::cap_ok(),
        ensures
            match r {
                Some(k) => first_from(self.view(), key as int, k as int),
                None => none_from(self.view(), key as int),
            },
    ;

    /// Frees bit `key`; refuses (false, nothing changed) a bit past the
    /// end or one already free.
    fn dealloc(&mut self, key: usize) -> (ok: bool)
        requires
            old(self).wf(),
            Self::cap_ok(),
        ensures
            final(self).wf(),
            ok == (key < Self::cap() && !old(self).view()[key as int]),
            ok ==> final(self).view() == old(self).view().update(key as int, true),
            !ok ==> *final(self) == *old(self),
    ;

    /// Sets every bit in `start..end` to `val`.
    fn set_range(&mut self, start: usize, end: usize, val: bool)
        requires
            old(self).wf(),
            Self::cap_ok(),
            start <= end <= Self::cap(),
        ensures
            final(self).wf(),
            final(self).view() == with_range(old(self).view(), start as int, end as int, val),
    ;
}

/// 16 bits: the leaves of the tree.
pub struct Leaf(pub u16);

proof fn lemma_clear(x: u16, i: u16, j: u16)
    requires
        i < 16,
        j < 16,
    ensures
        ((x & !(1u16 << i)) >> j) & 1u16 == 1u16 <==> (j != i && (x >> j) & 1u16 == 1u16),
{
    assert(((x & !(1u16 << i)) >> j) & 1u16 == 1u16 <==> (j != i && (x >> j) & 1u16 == 1u16))
        by (bit_vector)
        requires
            i < 16,
            j < 16,
    ;
}

proof fn lemma_set(x: u16, i: u16, j: u16)
    requires
        i < 16,
        j < 16,
    ensures
        ((x | (1u16 << i)) >> j) & 1u16 == 1u16 <==> (j == i || (x >> j) & 1u16 == 1u16),
{
    assert(((x | (1u16 << i)) >> j) & 1u16 == 1u16 <==> (j == i || (x >> j) & 1u16 == 1u16))
        by (bit_vector)
        requires
            i < 16,
            j < 16,
    ;
}

proof fn lemma_mask(x: u16, s: u32, e: u32, j: u16)
    requires
        s <= e <= 16,
        j < 16,
    ensures
        ((x | (((1u32 << e) - (1u32 << s)) as u16)) >> j) & 1u16 == 1u16 <==> ((s <= j && j
            < e) || (x >> j) & 1u16 == 1u16),
        ((x & !(((1u32 << e) - (1u32 << s)) as u16)) >> j) & 1u16 == 1u16 <==> (!(s <= j && j
            < e) && (x >> j) & 1u16 == 1u16),
{
    assert(((x | (((1u32 << e) - (1u32 << s)) as u16)) >> j) & 1u16 == 1u16 <==> ((s <= j && j
        < e) || (x >> j) & 1u16 == 1u16)) by (bit_vector)
        requires
            s <= e <= 16,
            j < 16,
    ;
    assert(((x & !(((1u32 << e) - (1u32 << s)) as u16)) >> j) & 1u16 == 1u16 <==> (!(s <= j && j
        < e) && (x >> j) & 1u16 == 1u16)) by (bit_vector)
        requires
            s <= e <= 16,
            j < 16,
    ;
}

proof fn lemma_zero(x: u16)
    ensures
        x == 0 <==> forall|j: u16| j < 16 ==> (x >> j) & 1u16 != 1u16,
{
    assert(x == 0 ==> forall|j: u16| j < 16 ==> (x >> j) & 1u16 != 1u16) by (bit_vector);
    if x != 0 {
        axiom_u16_trailing_zeros(x);
        let t = x.trailing_zeros() as u16;
        assert(t < 16);
        assert((x >> t) & 1u16 == 1u16);
    }
}

impl Leaf {
    proof fn lemma_empty(&self)
        ensures
            (self.0 == 0) == none_set(self.view()),
    {
        lemma_zero(self.0);
        if self.0 == 0 {
            assert forall|k: int| 0 <= k < 16 implies !#[trigger] self.view()[k] by {
                assert((self.0 >> (k as u16)) & 1u16 != 1u16);
            }
        } else {
            let j = choose|j: u16| j < 16 && (self.0 >> j) & 1u16 == 1u16;
            assert(self.view()[j as int]);
        }
    }
}

impl Bits for Leaf {
    open spec fn cap() -> nat {
        16
    }

    open spec fn cap_ok() -> bool {
        true
    }

    open spec fn view(&self) -> Seq<bool> {
        Seq::new(16, |i: int| bit(self.0, i))
    }

    open spec fn wf(&self) -> bool {
        true
    }

    proof fn lemma_cap() {
    }

    proof fn lemma_len(&self) {
    }

    #[inline(always)]
    fn capacity() -> (c: usize) {
        16
    }

    #[inline(always)]
    fn is_empty(&self) -> (b: bool) {
        proof {
            self.lemma_empty();
        }
        self.0 == 0
    }

    #[inline(always)]
    fn test(&self, key: usize) -> (b: bool) {
        (self.0 >> (key as u16)) & 1 == 1
    }

    #[inline(always)]
    fn alloc(&mut self) -> (r: Option<usize>) {
        proof {
            axiom_u16_trailing_zeros(self.0);
            self.lemma_empty();
        }
        let i = self.0.trailing_zeros() as u16;
        if i < 16 {
            let ghost before = self.view();
            self.0 &= !(1u16 << i);
            proof {
                assert forall|j: int| 0 <= j < 16 implies #[trigger] self.view()[j] == before.update(
                    i as int,
                    false,
                )[j] by {
                    lemma_clear(old(self).0, i, j as u16);
                }
                assert(self.view() =~= before.update(i as int, false));
                assert forall|j: int| 0 <= j < i implies !#[trigger] before.subrange(0, i as int)[j] by {
                    assert((old(self).0 >> (j as u16)) & 1u16 == 0u16);
                }
            }
            Some(i as usize)
        } else {
            None
        }
    }

    #[inline(always)]
    fn next(&self, key: usize) -> (r: Option<usize>) {
        if key >= 16 {
            return None;
        }
        // Bit by bit, as `bitmap-allocator` does: the next free bit is
        // usually the one asked for or close after it, and on targets with
        // no count-trailing-zeros instruction this is the cheaper way there.
        let mut i = key;
        while i < 16
            invariant
                key <= i <= 16,
                forall|j: int| key <= j < i ==> !#[trigger] bit(self.0, j),
            decreases 16 - i,
        {
            if (self.0 >> (i as u16)) & 1 == 1 {
                proof {
                    assert forall|j: int| key <= j < i implies !#[trigger] self.view().subrange(
                        0,
                        i as int,
                    )[j] by {
                        assert(!bit(self.0, j));
                    }
                }
                return Some(i);
            }
            i += 1;
        }
        proof {
            assert forall|j: int| key <= j < 16 implies !#[trigger] self.view()[j] by {
                assert(!bit(self.0, j));
            }
        }
        None
    }

    #[inline(always)]
    fn dealloc(&mut self, key: usize) -> (ok: bool) {
        if key >= 16 || (self.0 >> (key as u16)) & 1 == 1 {
            return false;
        }
        let ghost before = self.view();
        self.0 |= 1u16 << (key as u16);
        proof {
            assert forall|j: int| 0 <= j < 16 implies #[trigger] self.view()[j] == before.update(
                key as int,
                true,
            )[j] by {
                lemma_set(old(self).0, key as u16, j as u16);
            }
            assert(self.view() =~= before.update(key as int, true));
        }
        true
    }

    #[inline(always)]
    fn set_range(&mut self, start: usize, end: usize, val: bool) {
        let ghost before = self.view();
        let (s, e) = (start as u32, end as u32);
        proof {
            assert((1u32 << s) <= (1u32 << e) && (1u32 << e) - (1u32 << s) <= 0xffffu32)
                by (bit_vector)
                requires
                    s <= e <= 16,
            ;
        }
        let m = ((1u32 << e) - (1u32 << s)) as u16;
        if val {
            self.0 |= m;
        } else {
            self.0 &= !m;
        }
        proof {
            assert forall|j: int| 0 <= j < 16 implies #[trigger] self.view()[j] == with_range(
                before,
                start as int,
                end as int,
                val,
            )[j] by {
                lemma_mask(old(self).0, s, e, j as u16);
            }
            assert(self.view() =~= with_range(before, start as int, end as int, val));
        }
    }
}

/// A node over 16 children: bit `i` of `bitset` is set while child `i`
/// still has a free bit.
pub struct Cascade<T> {
    pub bitset: u16,
    pub sub: [T; 16],
}

/// The 16-bit leaf, by its `bitmap-allocator` name.
pub type BitAlloc16 = Leaf;
/// A node over 16 children, by its `bitmap-allocator` name.
pub type BitAllocCascade16<T> = Cascade<T>;
/// 256 bits.
pub type BitAlloc256 = Cascade<BitAlloc16>;
/// 4K bits.
pub type BitAlloc4K = Cascade<BitAlloc256>;
/// 64K bits.
pub type BitAlloc64K = Cascade<BitAlloc4K>;
/// 1M bits.
pub type BitAlloc1M = Cascade<BitAlloc64K>;
/// 16M bits: 64 GiB of 4 KiB frames.
pub type BitAlloc16M = Cascade<BitAlloc1M>;
/// 256M bits.
pub type BitAlloc256M = Cascade<BitAlloc16M>;

/// `x` clamped to `0..=c`.
pub open spec fn clip(x: int, c: int) -> int {
    if x < 0 {
        0
    } else if x > c {
        c
    } else {
        x
    }
}

/// Where bit `m` of a node with children of `c` bits is: child `m / c`,
/// bit `m % c` of it.
proof fn lemma_index(m: int, c: int)
    requires
        0 <= m,
        0 < c,
    ensures
        m == (m / c) * c + m % c,
        0 <= m % c < c,
        0 <= m / c,
        m < 16 * c ==> m / c < 16,
{
    lemma_fundamental_div_mod(m, c);
    lemma_mod_pos_bound(m, c);
    assert(m == (m / c) * c + m % c) by (nonlinear_arith)
        requires
            m == c * (m / c) + (m % c),
    ;
    assert(0 <= m / c) by (nonlinear_arith)
        requires
            m == (m / c) * c + m % c,
            0 <= m % c < c,
            0 <= m,
            0 < c,
    ;
    assert(m < 16 * c ==> m / c < 16) by (nonlinear_arith)
        requires
            m == (m / c) * c + m % c,
            0 <= m % c < c,
            0 < c,
    ;
}

/// Bit `r` of child `i` is bit `i * c + r` of the node, and the bits of
/// the node are in the order of (child, bit).
proof fn lemma_join(i: int, r: int, c: int)
    requires
        0 <= r < c,
        0 <= i,
    ensures
        (i * c + r) / c == i,
        (i * c + r) % c == r,
        0 <= i * c,
        i < 16 ==> i * c + r < 16 * c,
{
    lemma_fundamental_div_mod_converse(i * c + r, c, i, r);
    assert(0 <= i * c) by (nonlinear_arith)
        requires
            0 <= i,
            0 < c,
    ;
    assert(i < 16 ==> i * c + r < 16 * c) by (nonlinear_arith)
        requires
            0 <= r < c,
            0 <= i,
    ;
}

/// Bits of a node are ordered by (child, bit).
proof fn lemma_order(q: int, s: int, i: int, r: int, c: int)
    requires
        0 <= q,
        0 <= s < c,
        0 <= i,
        0 <= r < c,
    ensures
        (q * c + s < i * c + r) <==> (q < i || (q == i && s < r)),
        (q * c + s >= i * c) <==> q >= i,
{
    if q < i {
        assert(q * c + s < i * c + r && q * c + s < i * c) by (nonlinear_arith)
            requires
                q < i,
                0 <= s < c,
                0 <= r,
        ;
    } else if q > i {
        assert(q * c >= (i + 1) * c) by (nonlinear_arith)
            requires
                q >= i + 1,
                c > 0,
        ;
        assert((i + 1) * c == i * c + c) by (nonlinear_arith);
    }
}

impl<T: Bits> Cascade<T> {
    /// Bit `i * cap + r` of the node is bit `r` of child `i`.
    proof fn lemma_at(&self, i: int, r: int)
        requires
            0 <= i < 16,
            0 <= r < T::cap(),
        ensures
            self.view()[i * T::cap() + r] == self.sub[i].view()[r],
            0 <= i * T::cap() + r < Self::cap(),
    {
        lemma_join(i, r, T::cap() as int);
    }

    /// Bit `m` of the node is bit `m % cap` of child `m / cap`.
    proof fn lemma_of(&self, m: int)
        requires
            0 <= m < Self::cap(),
        ensures
            0 <= m / (T::cap() as int) < 16,
            0 <= m % (T::cap() as int) < T::cap(),
            m == (m / (T::cap() as int)) * T::cap() + m % (T::cap() as int),
            self.view()[m] == self.sub[m / (T::cap() as int)].view()[m % (T::cap() as int)],
    {
        lemma_index(m, T::cap() as int);
    }

    proof fn lemma_wf_at(&self, i: int)
        requires
            self.wf(),
            0 <= i < 16,
        ensures
            self.sub[i].wf(),
            bit(self.bitset, i) == !none_set(self.sub[i].view()),
    {
    }

    /// An empty summary means no free bit below it.
    proof fn lemma_empty(&self)
        requires
            self.wf(),
            T::cap() > 0,
        ensures
            (self.bitset == 0) == none_set(self.view()),
    {
        lemma_zero(self.bitset);
        self.lemma_none();
        if self.bitset != 0 {
            let j = choose|j: u16| j < 16 && (self.bitset >> j) & 1u16 == 1u16;
            assert(bit(self.bitset, j as int));
            self.lemma_wf_at(j as int);
            assert(!none_set(self.sub[j as int].view()));
        } else {
            assert forall|i: int| 0 <= i < 16 implies none_set(#[trigger] self.sub[i].view()) by {
                assert((self.bitset >> (i as u16)) & 1u16 != 1u16);
                assert(!bit(self.bitset, i));
                self.lemma_wf_at(i);
            }
        }
    }

    /// The node has no free bit exactly when no child has one.
    proof fn lemma_none(&self)
        requires
            T::cap() > 0,
        ensures
            none_set(self.view()) <==> forall|i: int| 0 <= i < 16 ==> none_set(
                #[trigger] self.sub[i].view(),
            ),
    {
        if none_set(self.view()) {
            assert forall|i: int| 0 <= i < 16 implies none_set(#[trigger] self.sub[i].view()) by {
                self.sub[i].lemma_len();
                assert forall|r: int| 0 <= r < self.sub[i].view().len() implies !#[trigger] self.sub[i].view()[r] by {
                    self.lemma_at(i, r);
                }
            }
        }
        if forall|i: int| 0 <= i < 16 ==> none_set(#[trigger] self.sub[i].view()) {
            assert forall|m: int| 0 <= m < self.view().len() implies !#[trigger] self.view()[m] by {
                self.lemma_of(m);
                let q = m / (T::cap() as int);
                self.sub[q].lemma_len();
                assert(none_set(self.sub[q].view()));
            }
        }
    }

    /// `set_range`'s progress: children before `i` done, the rest untouched.
    pub open spec fn progress(&self, before: Self, i: int, start: int, end: int, val: bool) -> bool {
        &&& self.wf()
        &&& forall|j: int|
            0 <= j < i ==> #[trigger] self.sub[j].view() == with_range(
                before.sub[j].view(),
                clip(start - j * T::cap(), T::cap() as int),
                clip(end - j * T::cap(), T::cap() as int),
                val,
            )
        &&& forall|j: int| i <= j < 16 ==> #[trigger] self.sub[j] == before.sub[j]
    }

    /// One child's share of `set_range(start, end, val)`: `b..e` is
    /// `start..end` clipped to child `i`.
    #[allow(clippy::too_many_arguments)] // three are ghosts, erased
    #[inline(always)]
    fn child(
        &mut self,
        i: usize,
        b: usize,
        e: usize,
        val: bool,
        Ghost(before): Ghost<Self>,
        Ghost(start): Ghost<int>,
        Ghost(end): Ghost<int>,
    )
        requires
            T::cap_ok(),
            i < 16,
            old(self).progress(before, i as int, start, end, val),
            b == clip(start - i * T::cap(), T::cap() as int),
            e == clip(end - i * T::cap(), T::cap() as int),
            b <= e,
        ensures
            final(self).progress(before, i + 1, start, end, val),
    {
        proof {
            T::lemma_cap();
            assert(old(self).sub[i as int] == before.sub[i as int]);
            self.lemma_wf_at(i as int);
        }
        self.sub[i].set_range(b, e, val);
        self.refresh(i);
        proof {
            assert forall|j: int| i + 1 <= j < 16 implies #[trigger] self.sub[j] == before.sub[j] by {
                assert(old(self).sub[j] == before.sub[j]);
            }
            assert forall|j: int| 0 <= j < i + 1 implies #[trigger] self.sub[j].view() == with_range(
                before.sub[j].view(),
                clip(start - j * T::cap(), T::cap() as int),
                clip(end - j * T::cap(), T::cap() as int),
                val,
            ) by {
                if j < i {
                    assert(old(self).sub[j].view() == with_range(
                        before.sub[j].view(),
                        clip(start - j * T::cap(), T::cap() as int),
                        clip(end - j * T::cap(), T::cap() as int),
                        val,
                    ));
                }
            }
        }
    }

    /// The summary bit `i` after child `i` changed.
    #[inline(always)]
    fn refresh(&mut self, i: usize)
        requires
            T::cap_ok(),
            i < 16,
            old(self).sub[i as int].wf(),
            forall|j: int|
                0 <= j < 16 && j != i ==> #[trigger] old(self).sub[j].wf() && bit(
                    old(self).bitset,
                    j,
                ) == !none_set(old(self).sub[j].view()),
        ensures
            final(self).wf(),
            final(self).sub == old(self).sub,
    {
        let ghost before = self.bitset;
        let e = self.sub[i].is_empty();
        if e {
            self.bitset &= !(1u16 << (i as u16));
        } else {
            self.bitset |= 1u16 << (i as u16);
        }
        proof {
            assert forall|j: int| 0 <= j < 16 implies #[trigger] self.sub[j].wf() && bit(
                self.bitset,
                j,
            ) == !none_set(self.sub[j].view()) by {
                lemma_clear(before, i as u16, j as u16);
                lemma_set(before, i as u16, j as u16);
                if j != i {
                    assert(old(self).sub[j].wf());
                }
            }
        }
    }
}

impl<T: Bits> Bits for Cascade<T> {
    open spec fn cap() -> nat {
        16 * T::cap()
    }

    open spec fn cap_ok() -> bool {
        T::cap_ok() && 16 * T::cap() <= 0x1000_0000
    }

    open spec fn view(&self) -> Seq<bool> {
        Seq::new(
            16 * T::cap(),
            |m: int| self.sub[m / (T::cap() as int)].view()[m % (T::cap() as int)],
        )
    }

    open spec fn wf(&self) -> bool {
        forall|i: int|
            #![trigger self.sub[i]]
            0 <= i < 16 ==> self.sub[i].wf() && bit(self.bitset, i) == !none_set(
                self.sub[i].view(),
            )
    }

    proof fn lemma_cap() {
        T::lemma_cap();
    }

    proof fn lemma_len(&self) {
    }

    #[inline(always)]
    fn capacity() -> (c: usize) {
        proof {
            T::lemma_cap();
        }
        T::capacity() * 16
    }

    #[inline(always)]
    fn is_empty(&self) -> (b: bool) {
        proof {
            T::lemma_cap();
            self.lemma_empty();
        }
        self.bitset == 0
    }

    #[inline(always)]
    fn test(&self, key: usize) -> (b: bool) {
        proof {
            T::lemma_cap();
            self.lemma_of(key as int);
        }
        let c = T::capacity();
        self.sub[key / c].test(key % c)
    }

    #[inline(always)]
    fn alloc(&mut self) -> (r: Option<usize>) {
        proof {
            T::lemma_cap();
        }
        proof {
            self.lemma_empty();
        }
        if self.bitset == 0 {
            return None;
        }
        let ghost before = *self;
        proof {
            axiom_u16_trailing_zeros(self.bitset);
            lemma_zero(self.bitset);
        }
        let i = self.bitset.trailing_zeros() as usize;
        proof {
            assert(bit(self.bitset, i as int));
            self.lemma_wf_at(i as int);
            self.sub[i as int].lemma_len();
        }
        let c = T::capacity();
        match self.sub[i].alloc() {
            None => {
                proof {
                    assert(false);
                }
                None
            },
            Some(k) => {
                proof {
                    before.sub[i as int].lemma_len();
                }
                self.refresh(i);
                proof {
                    self.lemma_at(i as int, k as int);
                    let res = i * c + k;
                    let v = before.view();
                    assert forall|m: int| 0 <= m < v.len() implies #[trigger] self.view()[m] == v.update(
                        res as int,
                        false,
                    )[m] by {
                        self.lemma_of(m);
                        before.lemma_of(m);
                        let q = m / (c as int);
                        let s = m % (c as int);
                        lemma_join(i as int, k as int, c as int);
                        lemma_join(q, s, c as int);
                        lemma_order(q, s, i as int, k as int, c as int);
                    }
                    assert(self.view() =~= v.update(res as int, false));
                    before.lemma_of(res as int);
                    lemma_join(i as int, k as int, c as int);
                    assert(0 <= res < v.len());
                    assert(v[res as int]);
                    assert forall|j: int| 0 <= j < res implies !#[trigger] v.subrange(0, res as int)[j] by {
                        before.lemma_of(j);
                        let q = j / (c as int);
                        let s = j % (c as int);
                        lemma_join(i as int, k as int, c as int);
                        lemma_order(q, s, i as int, k as int, c as int);
                        if q < i {
                            assert((before.bitset >> (q as u16)) & 1u16 == 0u16);
                            assert(!bit(before.bitset, q));
                            before.lemma_wf_at(q);
                            before.sub[q].lemma_len();
                        } else {
                            assert(!before.sub[i as int].view().subrange(0, k as int)[s]);
                        }
                    }
                    assert(first_from(v, 0, res as int));
                }
                Some(i * c + k)
            },
        }
    }

    #[inline(always)]
    fn next(&self, key: usize) -> (r: Option<usize>) {
        proof {
            T::lemma_cap();
        }
        let c = T::capacity();
        let first = key / c;
        let mut i = first;
        proof {
            lemma_index(key as int, c as int);
        }
        while i < 16
            invariant
                self.wf(),
                Self::cap_ok(),
                c == T::cap(),
                16 <= c,
                first == key / c,
                first <= i,
                first * c <= key,
                key < first * c + c,
                forall|m: int| key <= m < i * c && m < Self::cap() ==> !#[trigger] self.view()[m],
            decreases 16 - i,
        {
            if (self.bitset >> (i as u16)) & 1 == 1 {
                proof {
                    lemma_join(i as int, 0, c as int);
                    lemma_join(first as int, 0, c as int);
                    if i > first {
                        assert(first * c + c <= i * c) by (nonlinear_arith)
                            requires
                                i >= first + 1,
                                0 < c,
                        ;
                    }
                }
                let local = if i == first {
                    key - i * c
                } else {
                    0
                };
                if let Some(x) = self.sub[i].next(local) {
                    proof {
                        self.sub[i as int].lemma_len();
                        lemma_join(i as int, x as int, c as int);
                        self.lemma_at(i as int, x as int);
                        let res = i * c + x;
                        assert forall|m: int| key <= m < res implies !#[trigger] self.view().subrange(
                            0,
                            res as int,
                        )[m] by {
                            self.lemma_of(m);
                            let q = m / (c as int);
                            let s = m % (c as int);
                            if m >= i * c {
                                lemma_join(q, s, c as int);
                                lemma_order(q, s, i as int, x as int, c as int);
                                assert(!self.sub[i as int].view().subrange(0, x as int)[s]);
                            }
                        }
                    }
                    return Some(i * c + x);
                }
                proof {
                    assert forall|m: int| key <= m < (i + 1) * c && m < Self::cap() implies !#[trigger] self.view()[m] by {
                        self.lemma_of(m);
                        let q = m / (c as int);
                        let s = m % (c as int);
                        if m >= i * c {
                            lemma_join(q, s, c as int);
                            lemma_order(q, s, i as int, 0, c as int);
                            lemma_join(i as int, 0, c as int);
                            assert(q == i) by (nonlinear_arith)
                                requires
                                    m == q * c + s,
                                    0 <= s < c,
                                    i * c <= m < (i + 1) * c,
                            ;
                            self.sub[i as int].lemma_len();
                            assert(s >= local);
                        }
                    }
                }
            } else {
                proof {
                    assert(!bit(self.bitset, i as int));
                    self.lemma_wf_at(i as int);
                    assert forall|m: int| key <= m < (i + 1) * c && m < Self::cap() implies !#[trigger] self.view()[m] by {
                        self.lemma_of(m);
                        let q = m / (c as int);
                        let s = m % (c as int);
                        if m >= i * c {
                            lemma_join(q, s, c as int);
                            lemma_order(q, s, i as int, 0, c as int);
                            assert(q == i) by (nonlinear_arith)
                                requires
                                    m == q * c + s,
                                    0 <= s < c,
                                    i * c <= m < (i + 1) * c,
                            ;
                            self.sub[q].lemma_len();
                        }
                    }
                }
            }
            proof {
                assert((i + 1) * c == i * c + c) by (nonlinear_arith);
            }
            i += 1;
        }
        proof {
            assert forall|m: int| key <= m < self.view().len() implies !#[trigger] self.view()[m] by {
                assert(m < i * c) by (nonlinear_arith)
                    requires
                        i >= 16,
                        m < 16 * c,
                        0 < c,
                ;
            }
        }
        None
    }

    #[inline(always)]
    fn dealloc(&mut self, key: usize) -> (ok: bool) {
        proof {
            T::lemma_cap();
        }
        let c = T::capacity();
        let i = key / c;
        proof {
            lemma_index(key as int, c as int);
        }
        if i >= 16 {
            proof {
                assert(key >= 16 * c) by (nonlinear_arith)
                    requires
                        key == i * c + key % c,
                        i >= 16,
                        0 <= key % c,
                ;
            }
            return false;
        }
        let ghost before = *self;
        let r = key % c;
        proof {
            before.lemma_at(i as int, r as int);
            before.sub[i as int].lemma_len();
        }
        if !self.sub[i].dealloc(r) {
            proof {
                assert(self.sub@ =~= before.sub@);
                assert(self.sub == before.sub);
                assert(*self == before);
            }
            return false;
        }
        self.refresh(i);
        proof {
            let v = before.view();
            assert forall|m: int| 0 <= m < v.len() implies #[trigger] self.view()[m] == v.update(
                key as int,
                true,
            )[m] by {
                self.lemma_of(m);
                before.lemma_of(m);
                lemma_join(i as int, r as int, c as int);
                lemma_join(m / (c as int), m % (c as int), c as int);
                before.sub[m / (c as int)].lemma_len();
            }
            assert(self.view() =~= v.update(key as int, true));
        }
        true
    }

    #[inline(always)]
    fn set_range(&mut self, start: usize, end: usize, val: bool) {
        proof {
            T::lemma_cap();
        }
        let c = T::capacity();
        let ghost before = *self;
        let mut i = start / c;
        proof {
            lemma_index(start as int, c as int);
            assert(i <= 16) by (nonlinear_arith)
                requires
                    start == i * c + start % c,
                    0 <= start % c,
                    start <= 16 * c,
                    0 < c,
            ;
            lemma_join(i as int, 0, c as int);
            if i < 16 {
                assert(i * c < 16 * c) by (nonlinear_arith)
                    requires
                        i < 16,
                        0 < c,
                ;
            }
            assert forall|j: int| 0 <= j < i implies #[trigger] self.sub[j].view() == with_range(
                before.sub[j].view(),
                clip(start - j * c, c as int),
                clip(end - j * c, c as int),
                val,
            ) by {
                assert(j * c + c <= start) by (nonlinear_arith)
                    requires
                        j < start / c,
                        start == (start / c) * c + start % c,
                        0 <= start % c,
                ;
                self.sub[j].lemma_len();
                assert(self.sub[j].view() =~= with_range(
                    before.sub[j].view(),
                    clip(start - j * c, c as int),
                    clip(end - j * c, c as int),
                    val,
                ));
            }
        }
        let mut base = i * c;
        // The first child: the range may start inside it.
        if i < 16 && base < end {
            let e = if end - base < c {
                end - base
            } else {
                c
            };
            self.child(i, start - base, e, val, Ghost(before), Ghost(start as int), Ghost(end as int));
            proof {
                assert((i + 1) * c == i * c + c) by (nonlinear_arith);
                assert(i * c + c <= 16 * c) by (nonlinear_arith)
                    requires
                        i < 16,
                ;
            }
            i += 1;
            base += c;
        }
        // Children wholly inside the range.
        while i < 16 && base + c <= end
            invariant
                self.progress(before, i as int, start as int, end as int, val),
                base == i * c,
                c == T::cap(),
                16 <= c,
                Self::cap_ok(),
                start <= end <= Self::cap(),
                start <= base,
                base <= 16 * c,
                i <= 16,
            decreases 16 - i,
        {
            self.child(i, 0, c, val, Ghost(before), Ghost(start as int), Ghost(end as int));
            proof {
                assert((i + 1) * c == i * c + c) by (nonlinear_arith);
                assert(i * c + c <= 16 * c) by (nonlinear_arith)
                    requires
                        i < 16,
                ;
            }
            i += 1;
            base += c;
        }
        // The last child: the range may end inside it.
        if i < 16 && base < end {
            self.child(i, 0, end - base, val, Ghost(before), Ghost(start as int), Ghost(end as int));
            proof {
                assert((i + 1) * c == i * c + c) by (nonlinear_arith);
                assert(i * c + c <= 16 * c) by (nonlinear_arith)
                    requires
                        i < 16,
                ;
            }
            i += 1;
            base += c;
        }
        proof {
            assert(i >= 16 || base >= end);
            assert forall|j: int| 0 <= j < 16 implies #[trigger] self.sub[j].view() == with_range(
                before.sub[j].view(),
                clip(start - j * c, c as int),
                clip(end - j * c, c as int),
                val,
            ) by {
                if j >= i {
                    assert(j * c >= end) by (nonlinear_arith)
                        requires
                            j >= i,
                            i >= 16 || i * c >= end,
                            j < 16,
                            0 < c,
                    ;
                    self.sub[j].lemma_len();
                    assert(self.sub[j].view() =~= with_range(
                        before.sub[j].view(),
                        clip(start - j * c, c as int),
                        clip(end - j * c, c as int),
                        val,
                    ));
                }
            }
            let v = before.view();
            assert forall|m: int| 0 <= m < v.len() implies #[trigger] self.view()[m] == with_range(
                v,
                start as int,
                end as int,
                val,
            )[m] by {
                self.lemma_of(m);
                before.lemma_of(m);
                let q = m / (c as int);
                before.sub[q].lemma_len();
            }
            assert(self.view() =~= with_range(v, start as int, end as int, val));
        }
    }
}

/// `size` free bits of `v` from `b` on, `b` a multiple of `align`.
pub open spec fn fits(v: Seq<bool>, b: int, size: int, align: int) -> bool {
    &&& 0 <= b
    &&& b % align == 0
    &&& b + size <= v.len()
    &&& forall|j: int| b <= j < b + size ==> #[trigger] v[j]
}

/// After a used bit at `n - 1`, the next multiple of `al` past it, and no
/// multiple of `al` before that is past it.
proof fn lemma_next_aligned(n: int, al: int, x: int)
    requires
        al > 0,
        n >= 1,
        x >= 0,
        x % al == 0,
    ensures
        (((n - 1) / al) + 1) * al % al == 0,
        n <= (((n - 1) / al) + 1) * al <= n - 1 + al,
        x < (((n - 1) / al) + 1) * al ==> x <= n - 1,
{
    let q = (n - 1) / al;
    lemma_index(n - 1, al);
    lemma_index(x, al);
    lemma_fundamental_div_mod_converse((q + 1) * al, al, q + 1, 0);
    assert((q + 1) * al == q * al + al) by (nonlinear_arith);
    let k = x / al;
    if x < (q + 1) * al {
        assert(k <= q) by (nonlinear_arith)
            requires
                x == k * al,
                x < (q + 1) * al,
                al > 0,
        ;
        assert(k * al <= q * al) by (nonlinear_arith)
            requires
                k <= q,
                al > 0,
        ;
    }
}

/// The first `size` free bits starting at a multiple of `2^align_log2`,
/// as `bitmap-allocator` finds them: none for a size of 0, or an
/// alignment past the bitmap's size.
pub fn find_contiguous<T: Bits>(ba: &T, size: usize, align_log2: usize) -> (r: Option<usize>)
    requires
        ba.wf(),
        T::cap_ok(),
    ensures
        match r {
            Some(b) => size >= 1 && pow2(align_log2 as nat) <= T::cap() && fits(
                ba.view(),
                b as int,
                size as int,
                pow2(align_log2 as nat) as int,
            ) && forall|x: int|
                0 <= x < b ==> !fits(ba.view(), x, size as int, pow2(align_log2 as nat) as int),
            None => size == 0 || T::cap() < pow2(align_log2 as nat) || forall|x: int|
                0 <= x ==> !fits(ba.view(), x, size as int, pow2(align_log2 as nat) as int),
        },
{
    proof {
        T::lemma_cap();
        ba.lemma_len();
    }
    let cap = T::capacity();
    if size == 0 {
        return None;
    }
    if align_log2 >= 32 {
        proof {
            lemma2_to64();
            if align_log2 > 32 {
                lemma_pow2_strictly_increases(32, align_log2 as nat);
            }
        }
        return None;
    }
    proof {
        lemma_pow2_strictly_increases(align_log2 as nat, 32);
        lemma2_to64();
        assert(pow2(0) == 1) by (compute);
        if align_log2 > 0 {
            lemma_pow2_strictly_increases(0, align_log2 as nat);
        }
        lemma_usize_shl_is_mul(1, align_log2);
    }
    let align = 1usize << align_log2;
    if cap < align || ba.is_empty() {
        proof {
            if cap >= align {
                assert forall|x: int| 0 <= x implies !fits(ba.view(), x, size as int, align as int) by {
                    if fits(ba.view(), x, size as int, align as int) {
                        assert(ba.view()[x]);
                    }
                }
            }
        }
        return None;
    }
    let ghost v = ba.view();
    let mut base: usize = 0;
    let mut offset: usize = 0;
    proof {
        lemma_fundamental_div_mod_converse(0, align as int, 0, 0);
    }
    while offset < cap
        invariant
            ba.wf(),
            T::cap_ok(),
            v == ba.view(),
            v.len() == cap,
            cap == T::cap(),
            cap <= 0x1000_0000,
            align == pow2(align_log2 as nat),
            align_log2 < 32,
            1 <= align <= cap,
            1 <= size,
            base % align == 0,
            base <= offset <= cap + align,
            offset - base < size,
            forall|j: int| base <= j < offset ==> #[trigger] v[j],
            forall|x: int| 0 <= x < base ==> !fits(v, x, size as int, align as int),
        decreases cap + align - offset,
    {
        match ba.next(offset) {
            None => {
                proof {
                    assert forall|x: int| 0 <= x implies !fits(v, x, size as int, align as int) by {
                        if x >= base && fits(v, x, size as int, align as int) {
                            let y = if x >= offset {
                                x
                            } else {
                                offset as int
                            };
                            assert(v[y]);
                        }
                    }
                }
                return None;
            },
            Some(next) => {
                if next != offset {
                    proof {
                        lemma_usize_shr_is_div((next - 1) as usize, align_log2);
                        let q = ((next - 1) as int) / (align as int);
                        lemma_index((next - 1) as int, align as int);
                        assert((q + 1) * align <= next - 1 + align) by (nonlinear_arith)
                            requires
                                q * align <= next - 1,
                        ;
                        assert((q + 1) * align == (q + 1) * pow2(align_log2 as nat));
                        lemma_usize_shl_is_mul((q + 1) as usize, align_log2);
                        lemma_next_aligned(next as int, align as int, 0);
                        assert forall|x: int|
                            0 <= x < (q + 1) * align implies !fits(
                            v,
                            x,
                            size as int,
                            align as int,
                        ) by {
                            if x >= base && fits(v, x, size as int, align as int) {
                                lemma_next_aligned(next as int, align as int, x);
                                let y = if x >= offset {
                                    x
                                } else {
                                    offset as int
                                };
                                assert(v[y]);
                                assert(!v.subrange(0, next as int)[y]);
                            }
                        }
                    }
                    base = (((next - 1) >> align_log2) + 1) << align_log2;
                    offset = base;
                } else {
                    offset += 1;
                    if offset - base == size {
                        return Some(base);
                    }
                }
            },
        }
    }
    proof {
        assert forall|x: int| 0 <= x implies !fits(v, x, size as int, align as int) by {
            if x >= base && fits(v, x, size as int, align as int) {
                assert(x + size > cap);
            }
        }
    }
    None
}

/// Takes the first `size` free bits starting at a multiple of
/// `2^align_log2` ([`find_contiguous`]).
pub fn alloc_contiguous<T: Bits>(ba: &mut T, size: usize, align_log2: usize) -> (r: Option<usize>)
    requires
        old(ba).wf(),
        T::cap_ok(),
    ensures
        final(ba).wf(),
        match r {
            Some(b) => size >= 1 && pow2(align_log2 as nat) <= T::cap() && fits(
                old(ba).view(),
                b as int,
                size as int,
                pow2(align_log2 as nat) as int,
            ) && (forall|x: int|
                0 <= x < b ==> !fits(old(ba).view(), x, size as int, pow2(align_log2 as nat) as int))
                && final(ba).view() == with_range(
                old(ba).view(),
                b as int,
                b + size,
                false,
            ),
            None => (size == 0 || T::cap() < pow2(align_log2 as nat) || forall|x: int|
                0 <= x ==> !fits(old(ba).view(), x, size as int, pow2(align_log2 as nat) as int))
                && *final(ba) == *old(ba),
        },
{
    match find_contiguous(ba, size, align_log2) {
        Some(base) => {
            proof {
                ba.lemma_len();
                T::lemma_cap();
            }
            ba.set_range(base, base + size, false);
            Some(base)
        },
        None => None,
    }
}

/// Every size of tree the kernel uses fits: 16^7 bits is the largest.
pub proof fn lemma_sizes()
    ensures
        BitAlloc16::cap_ok(),
        BitAlloc256::cap_ok(),
        BitAlloc4K::cap_ok(),
        BitAlloc64K::cap_ok(),
        BitAlloc1M::cap_ok(),
        BitAlloc16M::cap_ok(),
        BitAlloc256M::cap_ok(),
        BitAlloc256M::cap() == 0x1000_0000,
{
}

/// The state [`Shape::DEFAULT`] builds: every summary and leaf 0.
pub open spec fn zeroed_leaf(l: Leaf) -> bool {
    l.0 == 0
}

impl Leaf {
    /// All bits used, and the (trivial) invariant holds.
    pub proof fn lemma_zeroed(&self)
        requires
            self.0 == 0,
        ensures
            self.wf(),
            none_set(self.view()),
    {
        self.lemma_empty();
    }
}

impl<T: Bits> Cascade<T> {
    /// A node whose summary is 0 over children with no free bit holds its
    /// invariant: the `DEFAULT` tree, built from 0s, is a good tree.
    pub proof fn lemma_zeroed(&self)
        requires
            self.bitset == 0,
            T::cap() > 0,
            forall|i: int| 0 <= i < 16 ==> #[trigger] self.sub[i].wf() && none_set(self.sub[i].view()),
        ensures
            self.wf(),
            none_set(self.view()),
    {
        assert forall|i: int| 0 <= i < 16 implies !bit(self.bitset, i) by {
            let k = i as u16;
            assert((0u16 >> k) & 1u16 == 0u16) by (bit_vector);
        }
        self.lemma_none();
    }
}

} // verus!

/// What a type's empty tree is and how many bits it has, as constants.
/// Not checked by Verus: `DEFAULT` is all zeros, which `lemma_zeroed`
/// shows is a good tree with no free bit, and `CAP` is `cap()`
/// (`lemma_sizes`).
pub trait Shape: Sized {
    const CAP: usize;
    const DEFAULT: Self;
}

impl Shape for Leaf {
    const CAP: usize = 16;
    const DEFAULT: Self = Leaf(0);
}

impl<T: Shape> Shape for Cascade<T> {
    const CAP: usize = T::CAP * 16;
    const DEFAULT: Self = Cascade {
        bitset: 0,
        sub: [T::DEFAULT; 16],
    };
}

impl Default for Leaf {
    fn default() -> Self {
        <Self as Shape>::DEFAULT
    }
}

impl<T: Shape> Default for Cascade<T> {
    fn default() -> Self {
        <Self as Shape>::DEFAULT
    }
}

/// The `bitmap-allocator` interface, over the proved operations. A misuse
/// it caught with a panic (a key or range past the end, freeing a free
/// bit) still panics here, checked once at the top instead of at the leaf.
pub trait BitAlloc: Default {
    /// The bitmap has `CAP` bits, `0..CAP`.
    const CAP: usize;

    /// No bit free. Workaround for `const fn new() -> Self`.
    const DEFAULT: Self;

    /// Takes the lowest free bit.
    fn alloc(&mut self) -> Option<usize>;

    /// Takes the first `size` free bits starting at a multiple of
    /// `2^align_log2`, and returns where they start.
    fn alloc_contiguous(&mut self, size: usize, align_log2: usize) -> Option<usize>;

    /// The lowest free bit at or after `key`.
    fn next(&self, key: usize) -> Option<usize>;

    /// Frees a used bit.
    fn dealloc(&mut self, key: usize);

    /// Frees every bit in `range`.
    fn insert(&mut self, range: Range<usize>);

    /// Takes every bit in `range`.
    fn remove(&mut self, range: Range<usize>);

    /// Whether some bit is free.
    #[deprecated = "use `!self.is_empty()` instead"]
    fn any(&self) -> bool;

    /// No bit is free.
    fn is_empty(&self) -> bool;

    /// Whether bit `key` is free.
    fn test(&self, key: usize) -> bool;
}

impl<B: Bits + Shape + Default> BitAlloc for B {
    const CAP: usize = <B as Shape>::CAP;

    const DEFAULT: Self = <B as Shape>::DEFAULT;

    #[inline]
    fn alloc(&mut self) -> Option<usize> {
        Bits::alloc(self)
    }

    #[inline]
    fn alloc_contiguous(&mut self, size: usize, align_log2: usize) -> Option<usize> {
        alloc_contiguous(self, size, align_log2)
    }

    #[inline]
    fn next(&self, key: usize) -> Option<usize> {
        Bits::next(self, key)
    }

    #[inline]
    fn dealloc(&mut self, key: usize) {
        assert!(
            Bits::dealloc(self, key),
            "dealloc of bit {key}: past the end or already free"
        );
    }

    #[inline]
    fn insert(&mut self, range: Range<usize>) {
        assert!(range.start <= range.end && range.end <= <B as Shape>::CAP);
        Bits::set_range(self, range.start, range.end, true);
    }

    #[inline]
    fn remove(&mut self, range: Range<usize>) {
        assert!(range.start <= range.end && range.end <= <B as Shape>::CAP);
        Bits::set_range(self, range.start, range.end, false);
    }

    #[inline]
    fn any(&self) -> bool {
        !Bits::is_empty(self)
    }

    #[inline]
    fn is_empty(&self) -> bool {
        Bits::is_empty(self)
    }

    #[inline]
    fn test(&self, key: usize) -> bool {
        assert!(key < <B as Shape>::CAP);
        Bits::test(self, key)
    }
}
