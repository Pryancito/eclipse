//! A process's handle table, proved with Verus.
//!
//! A handle is a process's capability to a kernel object: the object and the
//! rights the process holds on it. This crate is every change the kernel makes
//! to a table -- install, close, duplicate, replace, the batches a channel
//! message moves -- and the two rights checks the handle syscalls make, each
//! with a proof of exactly what it does to the table (`docs/README-verus.md`).
//!
//! The table itself is reached through [`Slots`], whose contracts are trusted:
//! `zircon-object` implements it over its `HashMap` of handles.
#![no_std]
#![allow(unused)]

extern crate alloc;

use alloc::vec::Vec;
use vstd::pervasive::unreached;
use vstd::prelude::*;
// Proof-only: erased, with the proofs that use them, outside Verus.
#[cfg(verus_keep_ghost)]
use vstd::set_lib::lemma_len_subset;
#[cfg(verus_keep_ghost)]
use vstd::std_specs::iter::IteratorSpec;

verus! {

/// A handle id is 30 bits; the handle's value is the id shifted up two
/// with the low two bits set, so no value is 0 (`ZX_HANDLE_INVALID`).
pub const ID_MASK: u32 = 0x3fff_ffff;

/// The most handles one table holds (Zircon's `kMaxHandleCount`).
pub const MAX_COUNT: usize = 256 * 1024;

/// `ZX_RIGHT_SAME_RIGHTS`: a request for the handle's own rights, never a
/// right a handle holds.
pub const SAME_RIGHTS: u32 = 0x8000_0000;

/// The handle value of an id.
pub open spec fn value_of(id: u32) -> u32 {
    (id << 2u32) | 3u32
}

/// Every right in `a` is also in `b`.
pub open spec fn within(a: u32, b: u32) -> bool {
    a & b == a
}

/// How far `x` is after `s` counting ids upwards and wrapping at 2^30.
pub open spec fn dist(s: u32, x: u32) -> int {
    if x >= s {
        x - s
    } else {
        x + 0x4000_0000 - s
    }
}

/// What a table refuses with.
pub enum Refused<V> {
    /// The value names no handle in the table.
    BadHandle,
    /// The table is full; the handle that would have gone in, for the
    /// caller to drop once its lock is let go.
    Full(V),
}

/// A handle table, as this crate sees it: a map from handle values to
/// entries, of which it knows the rights and object of each one's handle.
/// `H` is a handle on its way in or out of the table, `V` an entry in it.
///
/// This is the trusted edge. Verus checks the table operations against
/// these contracts; `zircon-object`'s implementation of them is ordinary
/// Rust over a `HashMap`.
#[allow(clippy::len_without_is_empty)]
pub trait Slots {
    type H;

    type V;

    /// The entries in the table, by handle value.
    spec fn view(&self) -> Map<u32, Self::V>;

    /// The rights a handle holds.
    spec fn rights(h: Self::H) -> u32;

    /// The object a handle refers to.
    spec fn object(h: Self::H) -> int;

    /// The rights of an entry's handle.
    spec fn rights_of(v: Self::V) -> u32;

    /// The object of an entry's handle.
    spec fn object_of(v: Self::V) -> int;

    fn len(&self) -> (n: usize)
        ensures
            n == self.view().len(),
    ;

    /// The rights of the handle `k` names.
    fn rights_at(&self, k: u32) -> (r: Option<u32>)
        ensures
            match r {
                Some(x) => self.view().contains_key(k) && x == Self::rights_of(self.view()[k]),
                None => !self.view().contains_key(k),
            },
    ;

    /// Put `v` at `k` if no handle is there, else hand it back. One
    /// lookup, where asking first and inserting after would be two.
    fn try_insert(&mut self, k: u32, v: Self::V) -> (r: Result<(), Self::V>)
        ensures
            match r {
                Ok(()) => !old(self).view().contains_key(k) && final(self).view() == old(self).view().insert(k, v),
                Err(w) => old(self).view().contains_key(k) && final(self).view() == old(self).view() && w == v,
            },
    ;

    /// Take the handle `k` names out of the table.
    fn take(&mut self, k: u32) -> (r: Option<Self::H>)
        ensures
            match r {
                Some(v) => {
                    &&& old(self).view().contains_key(k)
                    &&& final(self).view() == old(self).view().remove(k)
                    &&& Self::rights(v) == Self::rights_of(old(self).view()[k])
                    &&& Self::object(v) == Self::object_of(old(self).view()[k])
                },
                None => !old(self).view().contains_key(k) && final(self).view() == old(self).view(),
            },
    ;

    /// The entry a handle becomes as it lands in a table.
    fn arrive(h: Self::H) -> (v: Self::V)
        ensures
            Self::rights_of(v) == Self::rights(h),
            Self::object_of(v) == Self::object(h),
    ;

    /// A new handle to the object of the one `k` names, with `rights`.
    fn copy(&self, k: u32, rights: u32) -> (r: Option<Self::H>)
        ensures
            match r {
                Some(h) => {
                    &&& self.view().contains_key(k)
                    &&& Self::object(h) == Self::object_of(self.view()[k])
                    &&& Self::rights(h) == rights
                },
                None => !self.view().contains_key(k),
            },
    ;

    /// A new handle to the object of `h`, with `rights`.
    fn copy_of(h: &Self::H, rights: u32) -> (w: Self::H)
        ensures
            Self::object(w) == Self::object(*h),
            Self::rights(w) == rights,
    ;
}

/// `after` is `before` with one handle more, at `k`: a value `before` did not
/// use, with `rights` on `object`.
pub open spec fn added<T: Slots>(
    before: Map<u32, T::V>,
    after: Map<u32, T::V>,
    k: u32,
    rights: u32,
    object: int,
) -> bool {
    &&& !before.contains_key(k)
    &&& k & 3 == 3
    &&& after.contains_key(k)
    &&& after == before.insert(k, after[k])
    &&& T::rights_of(after[k]) == rights
    &&& T::object_of(after[k]) == object
}

proof fn lemma_value(id: u32)
    requires
        id <= ID_MASK,
    ensures
        value_of(id) & 3 == 3,
        value_of(id) != 0,
{
    assert(id <= 0x3fff_ffff ==> ((id << 2u32) | 3u32) & 3 == 3) by (bit_vector);
    assert(id <= 0x3fff_ffff ==> ((id << 2u32) | 3u32) != 0) by (bit_vector);
}

proof fn lemma_value_injective(a: u32, b: u32)
    requires
        a <= ID_MASK,
        b <= ID_MASK,
        value_of(a) == value_of(b),
    ensures
        a == b,
{
    assert(a <= 0x3fff_ffff && b <= 0x3fff_ffff && ((a << 2u32) | 3u32) == ((b << 2u32) | 3u32)
        ==> a == b) by (bit_vector);
}

proof fn lemma_next_id(id: u32)
    requires
        id <= ID_MASK,
    ensures
        ((id + 1) as u32) & ID_MASK == if id == ID_MASK { 0 } else { (id + 1) as u32 },
{
    assert(id <= 0x3fff_ffff ==> (((id + 1) as u32) & 0x3fff_ffff) == if id == 0x3fff_ffff {
        0u32
    } else {
        (id + 1) as u32
    }) by (bit_vector);
}

proof fn lemma_and_comm(a: u32, b: u32)
    ensures
        a & b == b & a,
        a & a == a,
{
    assert(a & b == b & a) by (bit_vector);
    assert(a & a == a) by (bit_vector);
}

/// Put `v` in the table at a value no handle in it has, the first free one
/// from id `*next`, and answer that value; `*next` moves past it.
///
/// Ids wrap at 2^30 and skip the values still in use. A table holds fewer
/// than 2^30 handles, so one of any 2^30 ids in a row is free: the search
/// ends, which is what `decreases` proves.
#[inline(always)]
pub fn install<T: Slots>(tab: &mut T, next: &mut u32, v: T::V) -> (k: u32)
    requires
        old(tab).view().len() < MAX_COUNT,
        *old(next) <= ID_MASK,
    ensures
        !old(tab).view().contains_key(k),
        final(tab).view() == old(tab).view().insert(k, v),
        k & 3 == 3,
        k != 0,
        *final(next) <= ID_MASK,
{
    let ghost before = tab.view();
    let mut cur = v;
    let ghost start = *next;
    let ghost mut seen: Set<u32> = Set::empty();
    let ghost mut count: int = 0;
    loop
        invariant
            *next <= ID_MASK,
            start <= ID_MASK,
            0 <= count < 0x4000_0000,
            dist(start, *next) == count,
            seen.len() == count,
            seen.subset_of(tab.view().dom()),
            forall|k: u32|
                #![trigger seen.contains(k)]
                seen.contains(k) ==> exists|x: u32| #![trigger value_of(x)]
                    x <= ID_MASK && dist(start, x) < count && k == value_of(x),
            tab.view().len() < MAX_COUNT,
            tab.view() == before,
            before == old(tab).view(),
            cur == v,
        decreases 0x4000_0000 - count,
    {
        let id = *next;
        let key = (id << 2) | 3;
        proof {
            lemma_value(id);
            lemma_next_id(id);
        }
        *next = (id + 1) & ID_MASK;
        match tab.try_insert(key, cur) {
            Ok(()) => return key,
            Err(w) => cur = w,
        }
        proof {
            if seen.contains(key) {
                let x = choose|x: u32| #![trigger value_of(x)] x <= ID_MASK && dist(start, x) < count && key == value_of(x);
                lemma_value_injective(x, id);
            }
            seen = seen.insert(key);
            count = count + 1;
            lemma_len_subset(seen, tab.view().dom());
            assert forall|k: u32| #![trigger seen.contains(k)] seen.contains(k) implies exists|x: u32| #![trigger value_of(x)]
                x <= ID_MASK && dist(start, x) < count && k == value_of(x) by {
                if k == key {
                    assert(id <= ID_MASK && dist(start, id) < count && k == value_of(id));
                } else {
                    let x = choose|x: u32| #![trigger value_of(x)] x <= ID_MASK && dist(start, x) < count - 1 && k == value_of(x);
                    assert(x <= ID_MASK && dist(start, x) < count && k == value_of(x));
                }
            }
        }
    }
}

/// Install `v` in the table and answer its value, or hand it back when
/// the table is full.
#[inline(always)]
pub fn add<T: Slots>(tab: &mut T, next: &mut u32, v: T::H) -> (r: Result<u32, T::H>)
    requires
        *old(next) <= ID_MASK,
    ensures
        *final(next) <= ID_MASK,
        match r {
            Ok(k) => {
                &&& old(tab).view().len() < MAX_COUNT
                &&& added::<T>(old(tab).view(), final(tab).view(), k, T::rights(v), T::object(v))
            },
            Err(w) => {
                &&& old(tab).view().len() >= MAX_COUNT
                &&& final(tab).view() == old(tab).view()
                &&& w == v
            },
        },
{
    if tab.len() >= MAX_COUNT {
        return Err(v);
    }
    Ok(install(tab, next, T::arrive(v)))
}

/// Install all of `vs`, in order, or none of them when they do not all fit.
#[inline(always)]
pub fn add_all<T: Slots>(tab: &mut T, next: &mut u32, vs: Vec<T::H>) -> (r: Result<Vec<u32>, Vec<T::H>>)
    requires
        *old(next) <= ID_MASK,
    ensures
        *final(next) <= ID_MASK,
        match r {
            Ok(ks) => {
                &&& old(tab).view().len() + vs.len() <= MAX_COUNT
                &&& ks.len() == vs.len()
                &&& forall|i: int, j: int| 0 <= i < j < ks.len() ==> ks[i] != ks[j]
                &&& forall|i: int|
                    #![trigger ks[i]]
                    0 <= i < ks.len() ==> {
                        &&& !old(tab).view().contains_key(ks[i])
                        &&& ks[i] & 3 == 3
                        &&& final(tab).view().contains_key(ks[i])
                        &&& T::rights_of(final(tab).view()[ks[i]]) == T::rights(vs[i])
                        &&& T::object_of(final(tab).view()[ks[i]]) == T::object(vs[i])
                    }
                &&& forall|k: u32|
                    #![trigger final(tab).view().contains_key(k)]
                    final(tab).view().contains_key(k) <==> old(tab).view().contains_key(k) || ks@.contains(k)
                &&& forall|k: u32|
                    #![trigger old(tab).view().contains_key(k)]
                    old(tab).view().contains_key(k) ==> final(tab).view()[k] == old(tab).view()[k]
            },
            Err(back) => {
                &&& old(tab).view().len() + vs.len() > MAX_COUNT
                &&& final(tab).view() == old(tab).view()
                &&& back@ == vs@
            },
        },
{
    let n = vs.len();
    let len = tab.len();
    if len > MAX_COUNT || n > MAX_COUNT - len {
        return Err(vs);
    }
    let ghost before = tab.view();
    let ghost items = vs@;
    let mut ks: Vec<u32> = Vec::with_capacity(n);
    let mut it = vs.into_iter();
    loop
        invariant
            it.obeys_prophetic_iter_laws(),
            n == items.len(),
            ks.len() <= n,
            it.remaining() == items.subrange(ks.len() as int, n as int),
            *next <= ID_MASK,
            before.len() + n <= MAX_COUNT,
            tab.view().len() == before.len() + ks.len(),
            forall|i: int, j: int| 0 <= i < j < ks.len() ==> ks[i] != ks[j],
            forall|i: int|
                #![trigger ks[i]]
                0 <= i < ks.len() ==> {
                    &&& !before.contains_key(ks[i])
                    &&& ks[i] & 3 == 3
                    &&& tab.view().contains_key(ks[i])
                    &&& T::rights_of(tab.view()[ks[i]]) == T::rights(items[i])
                    &&& T::object_of(tab.view()[ks[i]]) == T::object(items[i])
                },
            forall|k: u32|
                #![trigger tab.view().contains_key(k)]
                tab.view().contains_key(k) <==> before.contains_key(k) || ks@.contains(k),
            forall|k: u32|
                #![trigger before.contains_key(k)]
                before.contains_key(k) ==> tab.view()[k] == before[k],
        ensures
            ks.len() == n,
        decreases it.remaining().len(),
    {
        let ghost rem = it.remaining();
        match it.next() {
            None => {
                assert(rem.len() == 0);
                assert(rem.len() == n - ks.len());
                break;
            },
            Some(v) => {
                assert(v == items[ks.len() as int]);
                let ghost t0 = tab.view();
                let ghost ks0 = ks@;
                match add(tab, next, v) {
                    Ok(k) => {
                        proof {
                            assert(!ks0.contains(k));
                        }
                        ks.push(k);
                        proof {
                            assert forall|k2: u32| #![trigger tab.view().contains_key(k2)]
                                tab.view().contains_key(k2) <==> before.contains_key(k2) || ks@.contains(k2) by {
                                if ks0.contains(k2) {
                                    let j = choose|j: int| 0 <= j < ks0.len() && ks0[j] == k2;
                                    assert(ks@[j] == k2);
                                }
                                if ks@.contains(k2) && k2 != k {
                                    let j = choose|j: int| 0 <= j < ks@.len() && ks@[j] == k2;
                                    assert(ks0[j] == k2);
                                }
                                assert(ks@[ks@.len() - 1] == k);
                            }
                        }
                    },
                    Err(w) => {
                        proof {
                            assert(false);
                        }
                        return unreached();
                    },
                }
            },
        }
    }
    assert(ks.len() == n);
    Ok(ks)
}

/// Take every handle `ks` names out of the table, whatever the ones before
/// it did. The flag says whether every value named a handle, once.
///
/// The values a caller closes or moves out are ones it may never be able
/// to name again, so a bad value early in the list must not leave the
/// handles after it behind.
#[inline(always)]
pub fn take_all<T: Slots>(tab: &mut T, ks: &[u32]) -> (r: (Vec<T::H>, bool))
    ensures
        forall|k: u32|
            #![trigger final(tab).view().contains_key(k)]
            final(tab).view().contains_key(k) <==> old(tab).view().contains_key(k) && !ks@.contains(k),
        forall|k: u32|
            #![trigger final(tab).view().contains_key(k)]
            final(tab).view().contains_key(k) ==> final(tab).view()[k] == old(tab).view()[k],
        r.1 <==> {
            &&& forall|i: int| #![trigger ks@[i]] 0 <= i < ks.len() ==> old(tab).view().contains_key(ks@[i])
            &&& forall|i: int, j: int| 0 <= i < j < ks.len() ==> ks@[i] != ks@[j]
        },
        r.1 ==> {
            &&& r.0.len() == ks.len()
            &&& forall|i: int|
                #![trigger r.0[i]]
                0 <= i < ks.len() ==> {
                    &&& T::rights(r.0[i]) == T::rights_of(old(tab).view()[ks@[i]])
                    &&& T::object(r.0[i]) == T::object_of(old(tab).view()[ks@[i]])
                }
        },
{
    let ghost before = tab.view();
    let mut out: Vec<T::H> = Vec::with_capacity(ks.len());
    let mut ok = true;
    let mut i: usize = 0;
    while i < ks.len()
        invariant
            i <= ks.len(),
            forall|k: u32|
                #![trigger tab.view().contains_key(k)]
                tab.view().contains_key(k) <==> before.contains_key(k) && !(exists|j: int|
                    0 <= j < i && ks@[j] == k),
            forall|k: u32|
                #![trigger tab.view().contains_key(k)]
                tab.view().contains_key(k) ==> tab.view()[k] == before[k],
            ok <==> {
                &&& forall|j: int| #![trigger ks@[j]] 0 <= j < i ==> before.contains_key(ks@[j])
                &&& forall|j: int, j2: int| 0 <= j < j2 < i ==> ks@[j] != ks@[j2]
            },
            ok ==> {
                &&& out.len() == i
                &&& forall|j: int|
                    #![trigger out[j]]
                    0 <= j < i ==> {
                        &&& T::rights(out[j]) == T::rights_of(before[ks@[j]])
                        &&& T::object(out[j]) == T::object_of(before[ks@[j]])
                    }
            },
        decreases ks.len() - i,
    {
        let k = ks[i];
        let ghost t0 = tab.view();
        let ghost out0 = out@;
        match tab.take(k) {
            Some(v) => {
                out.push(v);
                proof {
                    assert forall|j: int| 0 <= j < i implies ks@[j] != k by {
                        if ks@[j] == k {
                            assert(exists|j2: int| 0 <= j2 < i && ks@[j2] == k);
                        }
                    }
                }
            },
            None => {
                proof {
                    if before.contains_key(k) {
                        let j = choose|j: int| 0 <= j < i && ks@[j] == k;
                        assert(ks@[j] == ks@[i as int]);
                    }
                }
                ok = false;
            },
        }
        i += 1;
        proof {
            assert forall|k2: u32| #![trigger tab.view().contains_key(k2)]
                tab.view().contains_key(k2) <==> before.contains_key(k2) && !(exists|j: int|
                    0 <= j < i && ks@[j] == k2) by {
                if exists|j: int| 0 <= j < i - 1 && ks@[j] == k2 {
                    let j = choose|j: int| 0 <= j < i - 1 && ks@[j] == k2;
                    assert(0 <= j < i && ks@[j] == k2);
                }
                if k2 == k {
                    assert(0 <= i - 1 < i && ks@[i - 1] == k2);
                }
                if exists|j: int| 0 <= j < i && ks@[j] == k2 {
                    let j = choose|j: int| 0 <= j < i && ks@[j] == k2;
                    if j < i - 1 {
                        assert(exists|j3: int| 0 <= j3 < i - 1 && ks@[j3] == k2);
                    }
                }
            }
        }
    }
    proof {
        assert forall|k: u32| (exists|j: int| 0 <= j < ks.len() && ks@[j] == k) <==> ks@.contains(k) by {}
    }
    (out, ok)
}

/// A second handle to the object of the one `k` names, with `rights`.
#[inline(always)]
pub fn duplicate<T: Slots>(tab: &mut T, next: &mut u32, k: u32, rights: u32) -> (r: Result<u32, Refused<T::H>>)
    requires
        *old(next) <= ID_MASK,
    ensures
        *final(next) <= ID_MASK,
        match r {
            Ok(nk) => {
                &&& old(tab).view().contains_key(k)
                &&& added::<T>(old(tab).view(), final(tab).view(), nk, rights, T::object_of(old(tab).view()[k]))
            },
            Err(Refused::BadHandle) => !old(tab).view().contains_key(k) && final(tab).view() == old(tab).view(),
            Err(Refused::Full(_)) => {
                &&& old(tab).view().contains_key(k)
                &&& old(tab).view().len() >= MAX_COUNT
                &&& final(tab).view() == old(tab).view()
            },
        },
{
    let v = match tab.copy(k, rights) {
        Some(v) => v,
        None => return Err(Refused::BadHandle),
    };
    match add(tab, next, v) {
        Ok(nk) => Ok(nk),
        Err(v) => Err(Refused::Full(v)),
    }
}

/// Replace the handle `k` names with one to the same object with `rights`,
/// in one step: answer the new value and the old handle, for the caller to
/// close with its lock let go; `None` when `k` names nothing.
///
/// A table never holds more than [`MAX_COUNT`] handles: [`add`] and
/// [`add_all`] are the only ways in, and both refuse past it. So with the
/// old handle out there is always room for the new one.
#[inline(always)]
pub fn replace<T: Slots>(tab: &mut T, next: &mut u32, k: u32, rights: u32) -> (r: Option<(u32, T::H)>)
    requires
        *old(next) <= ID_MASK,
        old(tab).view().len() <= MAX_COUNT,
    ensures
        *final(next) <= ID_MASK,
        match r {
            Some((nk, gone)) => {
                &&& old(tab).view().contains_key(k)
                &&& T::rights(gone) == T::rights_of(old(tab).view()[k])
                &&& T::object(gone) == T::object_of(old(tab).view()[k])
                &&& added::<T>(old(tab).view().remove(k), final(tab).view(), nk, rights, T::object_of(old(tab).view()[k]))
            },
            None => !old(tab).view().contains_key(k) && final(tab).view() == old(tab).view(),
        },
{
    let ghost before = tab.view();
    let gone = tab.take(k)?;
    proof {
        assert(tab.view().len() == before.len() - 1);
    }
    let nk = install(tab, next, T::arrive(T::copy_of(&gone, rights)));
    Some((nk, gone))
}

/// The rights a duplicate or replacement of a handle with `have` gets when
/// `requested` is asked for: `have` itself for [`SAME_RIGHTS`], else
/// `requested` if it is no more than `have`. Never more than `have`.
#[inline(always)]
pub fn replacement_rights(have: u32, requested: u32) -> (r: Option<u32>)
    ensures
        match r {
            Some(x) => {
                &&& within(x, have)
                &&& (requested == SAME_RIGHTS && x == have) || (requested != SAME_RIGHTS && x
                    == requested)
            },
            None => requested != SAME_RIGHTS && !within(requested, have),
        },
{
    proof {
        lemma_and_comm(have, requested);
    }
    if requested == SAME_RIGHTS {
        Some(have)
    } else if have & requested != requested {
        None
    } else {
        Some(requested)
    }
}

/// Whether `have` holds every right in `want`.
#[inline(always)]
pub fn has_rights(have: u32, want: u32) -> (b: bool)
    ensures
        b == within(want, have),
{
    proof {
        lemma_and_comm(have, want);
    }
    have & want == want
}

/// `ZX_RIGHT_DUPLICATE`.
pub const RIGHT_DUPLICATE: u32 = 1 << 0;

/// `ZX_RIGHT_TRANSFER`.
pub const RIGHT_TRANSFER: u32 = 1 << 1;

/// `ZX_HANDLE_OP_MOVE`: the handle leaves the sender's table.
pub const OP_MOVE: u32 = 0;

/// `ZX_HANDLE_OP_DUP`: a duplicate travels, the sender keeps its handle.
pub const OP_DUP: u32 = 1;

/// Why a handle may not travel in a channel message.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refusal {
    /// No `TRANSFER`, or a `DUP` without `DUPLICATE`.
    AccessDenied,
    /// The handle is the channel written, or either of its endpoints.
    NotSupported,
    /// The type the sender named is not the object's.
    WrongType,
    /// An unknown operation, or rights the handle does not hold.
    InvalidArgs,
}

/// What a handle with rights `src` may travel as, checked in Zircon's
/// order: the rights it arrives with, or why it may not go.
pub open spec fn transfer_spec(
    src: u32,
    op: u32,
    requested: u32,
    names_endpoint: bool,
    type_ok: bool,
) -> Result<u32, Refusal> {
    if !within(RIGHT_TRANSFER, src) {
        Err(Refusal::AccessDenied)
    } else if names_endpoint {
        Err(Refusal::NotSupported)
    } else if !type_ok {
        Err(Refusal::WrongType)
    } else if (op != OP_MOVE && op != OP_DUP) || (requested != SAME_RIGHTS && !within(requested, src)) {
        Err(Refusal::InvalidArgs)
    } else if op == OP_DUP && !within(RIGHT_DUPLICATE, src) {
        Err(Refusal::AccessDenied)
    } else if requested == SAME_RIGHTS {
        Ok(src)
    } else {
        Ok(requested)
    }
}

/// The rights a handle with `src` travels with in a channel message, or
/// why it may not travel. `names_endpoint`: the handle is the channel being
/// written or one of its two endpoints; `type_ok`: the sender named no type,
/// or the object's.
///
/// A handle only travels with `TRANSFER`, never with more rights than it
/// had, never as a duplicate without `DUPLICATE`, and never into its own
/// channel.
#[inline(always)]
pub fn transfer_rights(
    src: u32,
    op: u32,
    requested: u32,
    names_endpoint: bool,
    type_ok: bool,
) -> (r: Result<u32, Refusal>)
    ensures
        r == transfer_spec(src, op, requested, names_endpoint, type_ok),
        r is Ok ==> {
            &&& within(r->Ok_0, src)
            &&& within(RIGHT_TRANSFER, src)
            &&& op == OP_MOVE || (op == OP_DUP && within(RIGHT_DUPLICATE, src))
            &&& !names_endpoint
            &&& type_ok
        },
{
    proof {
        lemma_and_comm(src, src);
    }
    if !has_rights(src, RIGHT_TRANSFER) {
        Err(Refusal::AccessDenied)
    } else if names_endpoint {
        Err(Refusal::NotSupported)
    } else if !type_ok {
        Err(Refusal::WrongType)
    } else if (op != OP_MOVE && op != OP_DUP) || (requested != SAME_RIGHTS && !has_rights(src, requested)) {
        Err(Refusal::InvalidArgs)
    } else if op == OP_DUP && !has_rights(src, RIGHT_DUPLICATE) {
        Err(Refusal::AccessDenied)
    } else if requested == SAME_RIGHTS {
        Ok(src)
    } else {
        Ok(requested)
    }
}

/// Every handle of a message, or none: the handles in order when every
/// item is one, else the first error, with every handle dropped -- closed --
/// on the way out.
#[inline(always)]
pub fn all_or_none<H, E>(items: Vec<Result<H, E>>) -> (r: Result<Vec<H>, E>)
    ensures
        match r {
            Ok(hs) => {
                &&& hs.len() == items.len()
                &&& forall|i: int| #![trigger items[i]] 0 <= i < items.len() ==> items[i] == Ok::<H, E>(hs[i])
            },
            Err(e) => exists|i: int|
                #![trigger items[i]]
                0 <= i < items.len() && items[i] == Err::<H, E>(e) && forall|j: int|
                    #![trigger items[j]]
                    0 <= j < i ==> items[j] is Ok,
        },
{
    let ghost all = items@;
    let n = items.len();
    let mut out: Vec<H> = Vec::with_capacity(n);
    let mut it = items.into_iter();
    loop
        invariant
            it.obeys_prophetic_iter_laws(),
            all == items@,
            n == all.len(),
            out.len() <= n,
            it.remaining() == all.subrange(out.len() as int, n as int),
            forall|i: int| #![trigger all[i]] 0 <= i < out.len() ==> all[i] == Ok::<H, E>(out[i]),
        ensures
            out.len() == n,
            forall|i: int| #![trigger all[i]] 0 <= i < out.len() ==> all[i] == Ok::<H, E>(out[i]),
        decreases it.remaining().len(),
    {
        let ghost rem = it.remaining();
        match it.next() {
            None => {
                assert(rem.len() == n - out.len());
                break;
            },
            Some(Ok(h)) => {
                let ghost i = out.len() as int;
                out.push(h);
                proof {
                    assert forall|j: int| #![trigger all[j]] 0 <= j < out.len() implies all[j] == Ok::<H, E>(out[j]) by {
                        if j < i {
                        } else {
                            assert(all[i] == rem[0]);
                        }
                    }
                }
            },
            Some(Err(e)) => {
                proof {
                    let i = out.len() as int;
                    assert(all[i] == rem[0]);
                    assert forall|j: int| #![trigger items@[j]] 0 <= j < i implies items@[j] is Ok by {
                        assert(all[j] == Ok::<H, E>(out[j]));
                    }
                    assert(items@[i] == Err::<H, E>(e));
                }
                return Err(e);
            },
        }
    }
    proof {
        assert forall|i: int| #![trigger items@[i]] 0 <= i < items.len() implies items@[i] == Ok::<H, E>(out[i]) by {
            assert(all[i] == Ok::<H, E>(out[i]));
        }
    }
    Ok(out)
}

} // verus!
