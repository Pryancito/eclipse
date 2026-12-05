#![no_std]
#![allow(unused)]

use vstd::prelude::*;

verus! {

global size_of usize == 8;

/// What the walk can say instead of a table or an entry.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WalkError {
    /// Nothing is mapped on the way.
    NotMapped,
    /// A leaf above the level asked for covers the address.
    AlreadyMapped,
    /// A table was needed and no frame was left for it.
    NoMemory,
}

/// The tables, as the walk sees them: frames of 512 entries in physical
/// memory, read and changed only through these calls.
///
/// This is the trusted edge. Verus checks the walk against these contracts;
/// the kernel's implementation of them (`kernel-hal`) is ordinary Rust.
pub trait Tables {
    type E: Copy;

    /// Every table frame the walk may touch, by physical address.
    spec fn mem(&self) -> Map<usize, Seq<Self::E>>;

    spec fn leaf(e: Self::E) -> bool;

    spec fn present(e: Self::E) -> bool;

    spec fn unused(e: Self::E) -> bool;

    /// The frame a table entry points to.
    spec fn table(e: Self::E) -> usize;

    fn is_leaf(e: &Self::E) -> (b: bool)
        ensures
            b == Self::leaf(*e),
    ;

    fn is_present(e: &Self::E) -> (b: bool)
        ensures
            b == Self::present(*e),
    ;

    fn is_unused(e: &Self::E) -> (b: bool)
        ensures
            b == Self::unused(*e),
    ;

    fn addr(e: &Self::E) -> (a: usize)
        ensures
            a == Self::table(*e),
    ;

    /// An unused entry is neither a leaf nor a table.
    proof fn unused_is_empty(e: Self::E)
        ensures
            Self::unused(e) ==> !Self::leaf(e) && !Self::present(e),
    ;

    /// A frame for a new table, every entry of it unused, that is none of
    /// the tables there are.
    fn alloc(&mut self) -> (r: Option<usize>)
        ensures
            match r {
                None => final(self).mem() == old(self).mem(),
                Some(c) => {
                    &&& !old(self).mem().contains_key(c)
                    &&& final(self).mem().dom() == old(self).mem().dom().insert(c)
                    &&& forall|x: usize| #[trigger]
                        old(self).mem().contains_key(x) ==> final(self).mem()[x] == old(self).mem()[x]
                    &&& final(self).mem()[c].len() == 512
                    &&& forall|j: int| 0 <= j < 512 ==> #[trigger] Self::unused(final(self).mem()[c][j])
                },
            },
    ;

    /// Make slot `i` of table `t` point to the table `c`.
    fn link(&mut self, t: usize, i: usize, c: usize)
        requires
            old(self).mem().contains_key(t),
            old(self).mem()[t].len() == 512,
            i < 512,
        ensures
            final(self).mem() == old(self).mem().insert(t, final(self).mem()[t]),
            final(self).mem()[t].len() == 512,
            forall|j: int| 0 <= j < 512 && j != i ==> #[trigger] final(self).mem()[t][j] == old(self).mem()[t][j],
            !Self::leaf(final(self).mem()[t][i as int]),
            Self::present(final(self).mem()[t][i as int]),
            Self::table(final(self).mem()[t][i as int]) == c,
    ;

    /// Put `e` in slot `i` of table `t`.
    fn write(&mut self, t: usize, i: usize, e: Self::E)
        requires
            old(self).mem().contains_key(t),
            old(self).mem()[t].len() == 512,
            i < 512,
        ensures
            final(self).mem() == old(self).mem().insert(t, old(self).mem()[t].update(i as int, e)),
    ;

    /// What `map`, `update` and the like are told to put in an entry.
    type Args;

    /// The entry `map` makes from the unused `old` at `level`: above level 0,
    /// never a table (a leaf, or not present: a `PROT_NONE` huge page is not
    /// a leaf on every architecture).
    fn make(&self, old: &Self::E, args: &Self::Args, level: usize) -> (e: Self::E)
        requires
            Self::unused(*old),
        ensures
            level > 0 ==> (Self::leaf(e) || !Self::present(e)),
    ;

    /// The entry `update` makes of the leaf `old` at `level`: above level 0,
    /// never a table.
    fn remake(&self, old: &Self::E, args: &Self::Args, level: usize) -> (e: Self::E)
        requires
            level > 0 ==> Self::leaf(*old),
        ensures
            level > 0 ==> (Self::leaf(e) || !Self::present(e)),
    ;

    /// `e`, cleared.
    fn cleared(e: &Self::E) -> (r: Self::E)
        ensures
            Self::unused(r),
    ;

    fn read(&self, t: usize, i: usize) -> (e: Self::E)
        requires
            self.mem().contains_key(t),
            self.mem()[t].len() == 512,
            i < 512,
        ensures
            e == self.mem()[t][i as int],
    ;
}

/// The index `va` takes in a table at level `l` (0 holds the 4 KiB entries).
pub open spec fn idx(va: usize, l: nat) -> int {
    ((va >> ((12 + 9 * l) as usize)) & 511usize) as int
}

#[inline(always)]
pub fn index(va: usize, l: usize) -> (r: usize)
    requires
        l < 4,
    ensures
        r == idx(va, l as nat),
        r < 512,
{
    let s = 12 + 9 * l;
    let r = (va >> s) & 511;
    assert(r < 512) by (bit_vector)
        requires
            r == (va >> s) & 511usize,
    ;
    r
}

pub proof fn lemma_idx(va: usize, l: nat)
    ensures
        0 <= idx(va, l) < 512,
{
    let s = (12 + 9 * l) as usize;
    let r = (va >> s) & 511usize;
    assert(r < 512) by (bit_vector)
        requires
            r == (va >> s) & 511usize,
    ;
}

/// What `va` translates to below table `t` at level `l`: the leaf entry and
/// its level, or nothing.
///
/// A leaf above level 0 counts whether or not it is present (a `PROT_NONE`
/// huge page is still a mapping); at level 0 anything but an unused entry
/// does.
pub open spec fn mapped<T: Tables>(m: Map<usize, Seq<T::E>>, t: usize, l: nat, va: usize) -> Option<
    (T::E, nat),
>
    decreases l,
{
    let e = m[t][idx(va, l)];
    if l == 0 {
        if T::unused(e) {
            None
        } else {
            Some((e, 0))
        }
    } else if T::leaf(e) {
        Some((e, l))
    } else if T::present(e) && m.contains_key(T::table(e)) {
        mapped::<T>(m, T::table(e), (l - 1) as nat, va)
    } else {
        None
    }
}

/// The table at level `target` on the way to `va` from table `t` at level `l`.
pub open spec fn reach<T: Tables>(
    m: Map<usize, Seq<T::E>>,
    t: usize,
    l: nat,
    va: usize,
    target: nat,
) -> Option<usize>
    decreases l,
{
    if target >= l {
        if target == l {
            Some(t)
        } else {
            None
        }
    } else {
        let e = m[t][idx(va, l)];
        if !T::leaf(e) && T::present(e) && m.contains_key(T::table(e)) {
            reach::<T>(m, T::table(e), (l - 1) as nat, va, target)
        } else {
            None
        }
    }
}

/// `va1` and `va2` take the same indices at every level above `l`.
pub open spec fn same_above(va1: usize, va2: usize, l: nat, top: nat) -> bool {
    forall|k: nat| l < k <= top ==> #[trigger] idx(va1, k) == idx(va2, k)
}

/// A well-formed tree of tables under `root`, whose level is `top`:
/// every table it reaches is a full table the walk may read, no entry on the
/// way points outside the tables, and no table is reached two ways (so
/// changing one entry changes only the addresses under it).
pub open spec fn wf<T: Tables>(m: Map<usize, Seq<T::E>>, root: usize, top: nat) -> bool {
    &&& m.contains_key(root)
    &&& forall|va: usize, l: nat|
        l <= top && (#[trigger] reach::<T>(m, root, top, va, l)) is Some ==> {
            let t = reach::<T>(m, root, top, va, l)->0;
            &&& m.contains_key(t)
            &&& m[t].len() == 512
            &&& (l > 0 && !T::leaf(m[t][idx(va, l)]) && T::present(m[t][idx(va, l)])) ==> m.contains_key(
                T::table(m[t][idx(va, l)]),
            )
        }
    &&& forall|va1: usize, va2: usize, l1: nat, l2: nat|
        l1 <= top && l2 <= top && (#[trigger] reach::<T>(m, root, top, va1, l1)) is Some && (
        #[trigger] reach::<T>(m, root, top, va2, l2)) == reach::<T>(m, root, top, va1, l1) ==> l1
            == l2 && same_above(va1, va2, l1, top)
}

// ---------------------------------------------------------------------------
// Composing walks: reaching a table part of the way, then going on from it.
// ---------------------------------------------------------------------------
proof fn lemma_reach_compose<T: Tables>(
    m: Map<usize, Seq<T::E>>,
    t: usize,
    l: nat,
    va: usize,
    mid: nat,
    target: nat,
)
    requires
        target <= mid <= l,
        reach::<T>(m, t, l, va, mid) is Some,
    ensures
        reach::<T>(m, t, l, va, target) == reach::<T>(
            m,
            reach::<T>(m, t, l, va, mid)->0,
            mid,
            va,
            target,
        ),
    decreases l,
{
    if mid < l {
        let e = m[t][idx(va, l)];
        lemma_reach_compose::<T>(m, T::table(e), (l - 1) as nat, va, mid, target);
    }
}

proof fn lemma_mapped_compose<T: Tables>(
    m: Map<usize, Seq<T::E>>,
    t: usize,
    l: nat,
    va: usize,
    mid: nat,
)
    requires
        mid <= l,
        reach::<T>(m, t, l, va, mid) is Some,
    ensures
        mapped::<T>(m, t, l, va) == mapped::<T>(m, reach::<T>(m, t, l, va, mid)->0, mid, va),
    decreases l,
{
    if mid < l {
        let e = m[t][idx(va, l)];
        lemma_mapped_compose::<T>(m, T::table(e), (l - 1) as nat, va, mid);
    }
}

/// One step down from a table reached at level `l`.
proof fn lemma_step<T: Tables>(m: Map<usize, Seq<T::E>>, root: usize, top: nat, va: usize, l: nat)
    requires
        0 < l <= top,
        reach::<T>(m, root, top, va, l) is Some,
    ensures
        ({
            let t = reach::<T>(m, root, top, va, l)->0;
            let e = m[t][idx(va, l)];
            &&& reach::<T>(m, root, top, va, (l - 1) as nat) == (if !T::leaf(e) && T::present(e)
                && m.contains_key(T::table(e)) {
                Some(T::table(e))
            } else {
                None::<usize>
            })
            &&& mapped::<T>(m, root, top, va) == (if T::leaf(e) {
                Some((e, l))
            } else if T::present(e) && m.contains_key(T::table(e)) {
                mapped::<T>(m, T::table(e), (l - 1) as nat, va)
            } else {
                None
            })
        }),
{
    let t = reach::<T>(m, root, top, va, l)->0;
    lemma_reach_compose::<T>(m, root, top, va, l, (l - 1) as nat);
    lemma_mapped_compose::<T>(m, root, top, va, l);
    let e = m[t][idx(va, l)];
    assert(reach::<T>(m, T::table(e), (l - 1) as nat, va, (l - 1) as nat) == Some(T::table(e)));
}

/// The table at level `target` on the way to `va`, as `p1_table_of` and its
/// kin walk to it: a leaf above it is `AlreadyMapped`, an entry that is not
/// present is `NotMapped`.
#[inline(always)]
pub fn table_for<T: Tables>(tabs: &T, root: usize, top: usize, va: usize, target: usize) -> (r:
    Result<usize, WalkError>)
    requires
        top < 4,
        target <= top,
        wf::<T>(tabs.mem(), root, top as nat),
    ensures
        match r {
            Ok(t) => reach::<T>(tabs.mem(), root, top as nat, va, target as nat) == Some(t),
            Err(WalkError::AlreadyMapped) => {
                &&& reach::<T>(tabs.mem(), root, top as nat, va, target as nat) is None
                &&& mapped::<T>(tabs.mem(), root, top as nat, va) is Some
                &&& (mapped::<T>(tabs.mem(), root, top as nat, va)->0).1 > target
            },
            Err(WalkError::NotMapped) => {
                &&& reach::<T>(tabs.mem(), root, top as nat, va, target as nat) is None
                &&& mapped::<T>(tabs.mem(), root, top as nat, va) is None
            },
            Err(WalkError::NoMemory) => false,
        },
{
    let ghost m = tabs.mem();
    let mut t = root;
    let mut l = top;
    proof {
        assert(reach::<T>(m, root, top as nat, va, top as nat) == Some(root));
    }
    while l > target
        invariant
            target <= l <= top < 4,
            m == tabs.mem(),
            wf::<T>(m, root, top as nat),
            reach::<T>(m, root, top as nat, va, l as nat) == Some(t),
        decreases l,
    {
        let i = index(va, l);
        let e = tabs.read(t, i);
        proof {
            lemma_step::<T>(m, root, top as nat, va, l as nat);
        }
        if T::is_leaf(&e) {
            proof {
                lemma_reach_compose::<T>(m, root, top as nat, va, l as nat, target as nat);
            }
            return Err(WalkError::AlreadyMapped);
        }
        if !T::is_present(&e) {
            proof {
                lemma_reach_compose::<T>(m, root, top as nat, va, l as nat, target as nat);
            }
            return Err(WalkError::NotMapped);
        }
        t = T::addr(&e);
        l -= 1;
    }
    Ok(t)
}

/// What the entry in slot `e` at level `l` maps by itself.
pub open spec fn slot_mapped<T: Tables>(e: T::E, l: nat) -> Option<(T::E, nat)> {
    if l == 0 {
        if T::unused(e) {
            None
        } else {
            Some((e, 0))
        }
    } else if T::leaf(e) {
        Some((e, l))
    } else {
        None
    }
}

/// The entry that decides what `va` maps, as `get_entry_mut` finds it: the
/// first leaf on the way, or the 4 KiB entry: `(table, index, level, entry)`. A
/// leaf above `max_leaf` (a size the kernel does not map) is
/// `AlreadyMapped`, as `next_table_mut` has always said of it.
#[inline(always)]
pub fn leaf_slot<T: Tables>(tabs: &T, root: usize, top: usize, va: usize, max_leaf: usize) -> (r: Result<
    (usize, usize, usize, T::E),
    WalkError,
>)
    requires
        top < 4,
        wf::<T>(tabs.mem(), root, top as nat),
    ensures
        match r {
            Ok((t, i, l, e)) => {
                &&& l <= top
                &&& e == tabs.mem()[t][i as int]
                &&& reach::<T>(tabs.mem(), root, top as nat, va, l as nat) == Some(t)
                &&& i == idx(va, l as nat)
                &&& i < 512
                &&& tabs.mem()[t].len() == 512
                &&& l > 0 ==> T::leaf(tabs.mem()[t][i as int])
                &&& l <= max_leaf || l == 0
                &&& mapped::<T>(tabs.mem(), root, top as nat, va) == slot_mapped::<T>(
                    tabs.mem()[t][i as int],
                    l as nat,
                )
            },
            Err(WalkError::NotMapped) => mapped::<T>(tabs.mem(), root, top as nat, va) is None,
            Err(WalkError::AlreadyMapped) => {
                &&& mapped::<T>(tabs.mem(), root, top as nat, va) is Some
                &&& (mapped::<T>(tabs.mem(), root, top as nat, va)->0).1 > max_leaf
            },
            Err(_) => false,
        },
{
    let ghost m = tabs.mem();
    let mut t = root;
    let mut l = top;
    proof {
        assert(reach::<T>(m, root, top as nat, va, top as nat) == Some(root));
    }
    while l > 0
        invariant
            l <= top < 4,
            m == tabs.mem(),
            wf::<T>(m, root, top as nat),
            reach::<T>(m, root, top as nat, va, l as nat) == Some(t),
        decreases l,
    {
        let i = index(va, l);
        let e = tabs.read(t, i);
        proof {
            lemma_step::<T>(m, root, top as nat, va, l as nat);
        }
        if T::is_leaf(&e) {
            if l > max_leaf {
                return Err(WalkError::AlreadyMapped);
            }
            return Ok((t, i, l, e));
        }
        if !T::is_present(&e) {
            return Err(WalkError::NotMapped);
        }
        t = T::addr(&e);
        l -= 1;
    }
    let i = index(va, 0);
    proof {
        lemma_mapped_compose::<T>(m, root, top as nat, va, 0);
    }
    let e = tabs.read(t, i);
    Ok((t, i, 0, e))
}

// ---------------------------------------------------------------------------
// Changing tables: two maps of tables that agree on every slot a walk uses
// give that walk the same answer.
// ---------------------------------------------------------------------------

/// `m2` holds the slot `va` uses at level `k` in table `y` as `m` does, and a
/// table entry there points to a table both know.
pub open spec fn slot_agrees<T: Tables>(
    m: Map<usize, Seq<T::E>>,
    m2: Map<usize, Seq<T::E>>,
    y: usize,
    k: nat,
    va: usize,
) -> bool {
    &&& m2.contains_key(y)
    &&& m2[y][idx(va, k)] == m[y][idx(va, k)]
    &&& (k > 0 && !T::leaf(m[y][idx(va, k)]) && T::present(m[y][idx(va, k)])) ==> (m.contains_key(
        T::table(m[y][idx(va, k)]),
    ) && m2.contains_key(T::table(m[y][idx(va, k)])))
}

proof fn lemma_reach_agree<T: Tables>(
    m: Map<usize, Seq<T::E>>,
    m2: Map<usize, Seq<T::E>>,
    x: usize,
    j: nat,
    va: usize,
    lo: nat,
)
    requires
        forall|k: nat|
            lo < k <= j && (#[trigger] reach::<T>(m, x, j, va, k)) is Some ==> slot_agrees::<T>(
                m,
                m2,
                reach::<T>(m, x, j, va, k)->0,
                k,
                va,
            ),
    ensures
        forall|k: nat| lo <= k ==> #[trigger] reach::<T>(m2, x, j, va, k) == reach::<T>(m, x, j, va, k),
    decreases j,
{
    if lo < j {
        assert(reach::<T>(m, x, j, va, j) == Some(x));
        assert(slot_agrees::<T>(m, m2, x, j, va));
        let e = m[x][idx(va, j)];
        if !T::leaf(e) && T::present(e) {
            let c = T::table(e);
            assert forall|k: nat| lo < k <= (j - 1) as nat && (#[trigger] reach::<T>(m, c, (j - 1) as nat, va, k)) is Some implies slot_agrees::<T>(
                m,
                m2,
                reach::<T>(m, c, (j - 1) as nat, va, k)->0,
                k,
                va,
            ) by {
                assert(reach::<T>(m, x, j, va, k) == reach::<T>(m, c, (j - 1) as nat, va, k));
            }
            lemma_reach_agree::<T>(m, m2, c, (j - 1) as nat, va, lo);
            assert forall|k: nat| lo <= k implies #[trigger] reach::<T>(m2, x, j, va, k) == reach::<T>(
                m,
                x,
                j,
                va,
                k,
            ) by {
                if k < j {
                    assert(reach::<T>(m2, x, j, va, k) == reach::<T>(m2, c, (j - 1) as nat, va, k));
                    assert(reach::<T>(m, x, j, va, k) == reach::<T>(m, c, (j - 1) as nat, va, k));
                }
            }
        } else {
            assert forall|k: nat| lo <= k implies #[trigger] reach::<T>(m2, x, j, va, k) == reach::<T>(
                m,
                x,
                j,
                va,
                k,
            ) by {
                if k < j {
                    assert(m2[x][idx(va, j)] == e);
                }
            }
        }
    } else {
        assert forall|k: nat| lo <= k implies #[trigger] reach::<T>(m2, x, j, va, k) == reach::<T>(
            m,
            x,
            j,
            va,
            k,
        ) by {}
    }
}

proof fn lemma_mapped_agree<T: Tables>(
    m: Map<usize, Seq<T::E>>,
    m2: Map<usize, Seq<T::E>>,
    x: usize,
    j: nat,
    va: usize,
)
    requires
        forall|k: nat|
            k <= j && (#[trigger] reach::<T>(m, x, j, va, k)) is Some ==> slot_agrees::<T>(
                m,
                m2,
                reach::<T>(m, x, j, va, k)->0,
                k,
                va,
            ),
    ensures
        mapped::<T>(m2, x, j, va) == mapped::<T>(m, x, j, va),
    decreases j,
{
    assert(reach::<T>(m, x, j, va, j) == Some(x));
    assert(slot_agrees::<T>(m, m2, x, j, va));
    if j > 0 {
        let e = m[x][idx(va, j)];
        if !T::leaf(e) && T::present(e) {
            let c = T::table(e);
            assert forall|k: nat| k <= (j - 1) as nat && (#[trigger] reach::<T>(m, c, (j - 1) as nat, va, k)) is Some implies slot_agrees::<T>(
                m,
                m2,
                reach::<T>(m, c, (j - 1) as nat, va, k)->0,
                k,
                va,
            ) by {
                assert(reach::<T>(m, x, j, va, k) == reach::<T>(m, c, (j - 1) as nat, va, k));
            }
            lemma_mapped_agree::<T>(m, m2, c, (j - 1) as nat, va);
        }
    }
}

// ---------------------------------------------------------------------------
// Adding a table: a fresh, empty table hung from an unused slot.
// ---------------------------------------------------------------------------

/// An unused entry is neither a leaf nor a pointer to a table.
pub open spec fn empty<T: Tables>(e: T::E) -> bool {
    T::unused(e) && !T::leaf(e) && !T::present(e)
}

/// `m2` is `m` with the new table `c`, all of it unused, hung from slot `i`
/// of table `t`.
pub open spec fn linked<T: Tables>(
    m: Map<usize, Seq<T::E>>,
    m2: Map<usize, Seq<T::E>>,
    t: usize,
    i: int,
    c: usize,
) -> bool {
    &&& !m.contains_key(c)
    &&& m2.dom() == m.dom().insert(c)
    &&& forall|x: usize| x != t && #[trigger] m.contains_key(x) ==> m2[x] == m[x]
    &&& m2[t].len() == m[t].len()
    &&& forall|j: int| 0 <= j < m[t].len() && j != i ==> #[trigger] m2[t][j] == m[t][j]
    &&& !T::leaf(m2[t][i]) && T::present(m2[t][i]) && T::table(m2[t][i]) == c
    &&& m2[c].len() == 512
    &&& forall|j: int| 0 <= j < 512 ==> #[trigger] empty::<T>(m2[c][j])
}

/// `va` goes through slot `i` of the table `t` reached at level `l`.
pub open spec fn through<T: Tables>(
    m: Map<usize, Seq<T::E>>,
    root: usize,
    top: nat,
    va: usize,
    l: nat,
    t: usize,
    i: int,
) -> bool {
    reach::<T>(m, root, top, va, l) == Some(t) && idx(va, l) == i
}

proof fn lemma_link_walk<T: Tables>(
    m: Map<usize, Seq<T::E>>,
    m2: Map<usize, Seq<T::E>>,
    root: usize,
    top: nat,
    l: nat,
    t: usize,
    i: int,
    c: usize,
    vl: usize,
    va: usize,
)
    requires
        wf::<T>(m, root, top),
        0 < l <= top,
        reach::<T>(m, root, top, vl, l) == Some(t),
        0 <= i < 512,
        empty::<T>(m[t][i]),
        linked::<T>(m, m2, t, i, c),
    ensures
        mapped::<T>(m2, root, top, va) == mapped::<T>(m, root, top, va),
        forall|k: nat|
            #[trigger] reach::<T>(m2, root, top, va, k) == if through::<T>(m, root, top, va, l, t, i)
                && k == l - 1 {
                Some(c)
            } else {
                reach::<T>(m, root, top, va, k)
            },
{
    assert(m.contains_key(t) && m[t].len() == 512);
    if through::<T>(m, root, top, va, l, t, i) {
        // Above level l the way is as it was.
        assert forall|k: nat|
            l < k <= top && (#[trigger] reach::<T>(m, root, top, va, k)) is Some implies slot_agrees::<T>(
            m,
            m2,
            reach::<T>(m, root, top, va, k)->0,
            k,
            va,
        ) by {
            let y = reach::<T>(m, root, top, va, k)->0;
            if y == t {
                assert(reach::<T>(m, root, top, vl, l) == reach::<T>(m, root, top, va, k));
            }
        }
        lemma_reach_agree::<T>(m, m2, root, top, va, l);
        assert(reach::<T>(m2, root, top, va, l) == Some(t));
        // From t on, the new table, all of it empty.
        lemma_mapped_compose::<T>(m, root, top, va, l);
        lemma_mapped_compose::<T>(m2, root, top, va, l);
        let lc = (l - 1) as nat;
        lemma_idx(va, lc);
        assert(m2.contains_key(c));
        assert(empty::<T>(m2[c][idx(va, lc)]));
        assert(mapped::<T>(m2, t, l, va) == mapped::<T>(m2, c, lc, va));
        assert(mapped::<T>(m2, c, lc, va) is None);
        assert forall|k: nat|
            #[trigger] reach::<T>(m2, root, top, va, k) == if k == l - 1 {
                Some(c)
            } else {
                reach::<T>(m, root, top, va, k)
            } by {
            if k < l {
                lemma_reach_compose::<T>(m, root, top, va, l, k);
                lemma_reach_compose::<T>(m2, root, top, va, l, k);
                assert(reach::<T>(m2, t, l, va, k) == reach::<T>(m2, c, lc, va, k));
            }
        }
    } else {
        assert forall|k: nat|
            k <= top && (#[trigger] reach::<T>(m, root, top, va, k)) is Some implies slot_agrees::<T>(
            m,
            m2,
            reach::<T>(m, root, top, va, k)->0,
            k,
            va,
        ) by {
            let y = reach::<T>(m, root, top, va, k)->0;
            lemma_idx(va, k);
            assert(m.contains_key(y));
            assert(y != c);
            if y == t {
                assert(reach::<T>(m, root, top, vl, l) == reach::<T>(m, root, top, va, k));
                assert(k == l);
                assert(idx(va, k) != i);
                assert(m2[t][idx(va, k)] == m[t][idx(va, k)]);
            } else {
                assert(m2[y] == m[y]);
            }
        }
        lemma_reach_agree::<T>(m, m2, root, top, va, 0);
        lemma_mapped_agree::<T>(m, m2, root, top, va);
    }
}

proof fn lemma_link<T: Tables>(
    m: Map<usize, Seq<T::E>>,
    m2: Map<usize, Seq<T::E>>,
    root: usize,
    top: nat,
    va: usize,
    l: nat,
    t: usize,
    i: int,
    c: usize,
)
    requires
        wf::<T>(m, root, top),
        0 < l <= top,
        reach::<T>(m, root, top, va, l) == Some(t),
        i == idx(va, l),
        empty::<T>(m[t][i]),
        linked::<T>(m, m2, t, i, c),
    ensures
        wf::<T>(m2, root, top),
        forall|va2: usize| #[trigger] mapped::<T>(m2, root, top, va2) == mapped::<T>(m, root, top, va2),
        reach::<T>(m2, root, top, va, (l - 1) as nat) == Some(c),
{
    lemma_idx(va, l);
    assert forall|va2: usize| #[trigger] mapped::<T>(m2, root, top, va2) == mapped::<T>(m, root, top, va2) by {
        lemma_link_walk::<T>(m, m2, root, top, l, t, i, c, va, va2);
    }
    lemma_link_walk::<T>(m, m2, root, top, l, t, i, c, va, va);
    assert(through::<T>(m, root, top, va, l, t, i));
    // Every table reached is whole, and points only at tables.
    assert forall|va2: usize, k: nat|
        k <= top && (#[trigger] reach::<T>(m2, root, top, va2, k)) is Some implies {
            let y = reach::<T>(m2, root, top, va2, k)->0;
            &&& m2.contains_key(y)
            &&& m2[y].len() == 512
            &&& (k > 0 && !T::leaf(m2[y][idx(va2, k)]) && T::present(m2[y][idx(va2, k)])) ==> m2.contains_key(
                T::table(m2[y][idx(va2, k)]),
            )
        } by {
        lemma_link_walk::<T>(m, m2, root, top, l, t, i, c, va, va2);
        let y = reach::<T>(m2, root, top, va2, k)->0;
        lemma_idx(va2, k);
        if through::<T>(m, root, top, va2, l, t, i) && k == l - 1 {
            assert(y == c);
            assert(empty::<T>(m2[c][idx(va2, k)]));
        } else {
            assert(reach::<T>(m, root, top, va2, k) == Some(y));
            assert(m.contains_key(y) && m[y].len() == 512);
            assert(y != c);
            if y == t {
                assert(reach::<T>(m, root, top, va, l) == reach::<T>(m, root, top, va2, k));
                assert(k == l);
                if idx(va2, k) != i {
                    assert(m2[t][idx(va2, k)] == m[t][idx(va2, k)]);
                }
            } else {
                assert(m2[y] == m[y]);
            }
        }
    }
    // No table is reached two ways.
    assert forall|va1: usize, va2: usize, l1: nat, l2: nat|
        l1 <= top && l2 <= top && (#[trigger] reach::<T>(m2, root, top, va1, l1)) is Some && (
        #[trigger] reach::<T>(m2, root, top, va2, l2)) == reach::<T>(m2, root, top, va1, l1) implies l1
        == l2 && same_above(va1, va2, l1, top) by {
        lemma_link_walk::<T>(m, m2, root, top, l, t, i, c, va, va1);
        lemma_link_walk::<T>(m, m2, root, top, l, t, i, c, va, va2);
        let x = reach::<T>(m2, root, top, va1, l1)->0;
        let n1 = through::<T>(m, root, top, va1, l, t, i) && l1 == l - 1;
        let n2 = through::<T>(m, root, top, va2, l, t, i) && l2 == l - 1;
        if n1 && n2 {
            assert(same_above(va1, va2, l, top));
            assert forall|k: nat| l1 < k <= top implies #[trigger] idx(va1, k) == idx(va2, k) by {
                if k > l {
                    assert(idx(va1, k) == idx(va2, k));
                }
            }
        } else if n1 {
            assert(reach::<T>(m, root, top, va2, l2) == Some(c));
        } else if n2 {
            assert(reach::<T>(m, root, top, va1, l1) == Some(c));
        } else {
            assert(reach::<T>(m, root, top, va1, l1) == Some(x));
            assert(reach::<T>(m, root, top, va2, l2) == Some(x));
        }
    }
}

/// The table at level `target` on the way to `va`, made (with the tables
/// above it) where there is none, as `p1_table_or_create` and
/// `get_entry_mut_or_create` do. Whatever it returns, the tree stays well
/// formed and no address translates to anything else: an empty table maps
/// nothing.
#[inline(always)]
pub fn table_for_or_create<T: Tables>(
    tabs: &mut T,
    root: usize,
    top: usize,
    va: usize,
    target: usize,
) -> (r: Result<usize, WalkError>)
    requires
        top < 4,
        target <= top,
        wf::<T>(old(tabs).mem(), root, top as nat),
    ensures
        wf::<T>(final(tabs).mem(), root, top as nat),
        forall|va2: usize| #[trigger]
            mapped::<T>(final(tabs).mem(), root, top as nat, va2) == mapped::<T>(
                old(tabs).mem(),
                root,
                top as nat,
                va2,
            ),
        match r {
            Ok(t) => reach::<T>(final(tabs).mem(), root, top as nat, va, target as nat) == Some(t),
            Err(WalkError::AlreadyMapped) => {
                &&& mapped::<T>(old(tabs).mem(), root, top as nat, va) is Some
                &&& (mapped::<T>(old(tabs).mem(), root, top as nat, va)->0).1 > target
            },
            Err(WalkError::NotMapped) => mapped::<T>(old(tabs).mem(), root, top as nat, va) is None,
            Err(WalkError::NoMemory) => true,
        },
{
    let ghost m0 = tabs.mem();
    assert(m0 == old(tabs).mem());
    let mut t = root;
    let mut l = top;
    proof {
        assert(reach::<T>(m0, root, top as nat, va, top as nat) == Some(root));
    }
    while l > target
        invariant
            target <= l <= top < 4,
            m0 == old(tabs).mem(),
            wf::<T>(tabs.mem(), root, top as nat),
            forall|va2: usize| #[trigger]
                mapped::<T>(tabs.mem(), root, top as nat, va2) == mapped::<T>(m0, root, top as nat, va2),
            reach::<T>(tabs.mem(), root, top as nat, va, l as nat) == Some(t),
        decreases l,
    {
        let ghost m = tabs.mem();
        let i = index(va, l);
        let e = tabs.read(t, i);
        proof {
            lemma_step::<T>(m, root, top as nat, va, l as nat);
            T::unused_is_empty(e);
        }
        if T::is_unused(&e) {
            let c = match tabs.alloc() {
                Some(c) => c,
                None => return Err(WalkError::NoMemory),
            };
            let ghost m1 = tabs.mem();
            tabs.link(t, i, c);
            proof {
                let m2 = tabs.mem();
                assert(m2.dom() == m.dom().insert(c));
                assert forall|x: usize| x != t && #[trigger] m.contains_key(x) implies m2[x] == m[x] by {
                    assert(m1.contains_key(x));
                }
                assert forall|j: int| 0 <= j < 512 implies #[trigger] empty::<T>(m2[c][j]) by {
                    assert(m2[c] == m1[c]);
                    T::unused_is_empty(m1[c][j]);
                }
                assert(m2[t].len() == m[t].len());
                lemma_link::<T>(m, m2, root, top as nat, va, l as nat, t, i as int, c);
            }
            t = c;
        } else {
            if T::is_leaf(&e) {
                return Err(WalkError::AlreadyMapped);
            }
            if !T::is_present(&e) {
                return Err(WalkError::NotMapped);
            }
            t = T::addr(&e);
        }
        l -= 1;
    }
    Ok(t)
}

// ---------------------------------------------------------------------------
// Writing one entry that is not a table: exactly the addresses under it change.
// ---------------------------------------------------------------------------

/// `va1` and `va2` take the same indices at level `l` and every level above:
/// they lie in the same entry of level `l`.
pub open spec fn same_from(va1: usize, va2: usize, l: nat, top: nat) -> bool {
    forall|k: nat| l <= k <= top ==> #[trigger] idx(va1, k) == idx(va2, k)
}

/// An entry the walk would not go down through.
pub open spec fn not_table<T: Tables>(e: T::E) -> bool {
    T::leaf(e) || !T::present(e)
}

/// The way to level `l` depends only on the indices above it.
proof fn lemma_reach_indices<T: Tables>(
    m: Map<usize, Seq<T::E>>,
    x: usize,
    j: nat,
    va1: usize,
    va2: usize,
    l: nat,
)
    requires
        l <= j,
        forall|k: nat| l < k <= j ==> #[trigger] idx(va1, k) == idx(va2, k),
    ensures
        reach::<T>(m, x, j, va1, l) == reach::<T>(m, x, j, va2, l),
    decreases j,
{
    if l < j {
        assert(idx(va1, j) == idx(va2, j));
        let e = m[x][idx(va1, j)];
        lemma_reach_indices::<T>(m, T::table(e), (j - 1) as nat, va1, va2, l);
    }
}

proof fn lemma_write_walk<T: Tables>(
    m: Map<usize, Seq<T::E>>,
    m2: Map<usize, Seq<T::E>>,
    root: usize,
    top: nat,
    va: usize,
    l: nat,
    t: usize,
    e2: T::E,
    va2: usize,
)
    requires
        wf::<T>(m, root, top),
        l <= top,
        reach::<T>(m, root, top, va, l) == Some(t),
        l > 0 ==> not_table::<T>(m[t][idx(va, l)]),
        l > 0 ==> not_table::<T>(e2),
        m2 == m.insert(t, m[t].update(idx(va, l), e2)),
    ensures
        mapped::<T>(m2, root, top, va2) == if same_from(va, va2, l, top) {
            slot_mapped::<T>(e2, l)
        } else {
            mapped::<T>(m, root, top, va2)
        },
        forall|k: nat| #[trigger] reach::<T>(m2, root, top, va2, k) == reach::<T>(m, root, top, va2, k),
{
    let i = idx(va, l);
    lemma_idx(va, l);
    assert(m.contains_key(t) && m[t].len() == 512);
    {
        if same_from(va, va2, l, top) {
            assert forall|k: nat| l < k <= top implies #[trigger] idx(va, k) == idx(va2, k) by {
                assert(idx(va, k) == idx(va2, k));
            }
            lemma_reach_indices::<T>(m, root, top, va, va2, l);
            assert(idx(va2, l) == i);
            assert forall|k: nat|
                l < k <= top && (#[trigger] reach::<T>(m, root, top, va2, k)) is Some implies slot_agrees::<T>(
                m,
                m2,
                reach::<T>(m, root, top, va2, k)->0,
                k,
                va2,
            ) by {
                let y = reach::<T>(m, root, top, va2, k)->0;
                if y == t {
                    assert(reach::<T>(m, root, top, va, l) == reach::<T>(m, root, top, va2, k));
                }
            }
            lemma_reach_agree::<T>(m, m2, root, top, va2, l);
            lemma_mapped_compose::<T>(m2, root, top, va2, l);
            assert(m2[t][i] == e2);
            assert forall|k: nat| #[trigger] reach::<T>(m2, root, top, va2, k) == reach::<T>(m, root, top, va2, k) by {
                if k < l {
                    lemma_reach_compose::<T>(m, root, top, va2, l, k);
                    lemma_reach_compose::<T>(m2, root, top, va2, l, k);
                }
            }
        } else {
            assert forall|k: nat|
                k <= top && (#[trigger] reach::<T>(m, root, top, va2, k)) is Some implies slot_agrees::<T>(
                m,
                m2,
                reach::<T>(m, root, top, va2, k)->0,
                k,
                va2,
            ) by {
                let y = reach::<T>(m, root, top, va2, k)->0;
                lemma_idx(va2, k);
                if y == t {
                    assert(reach::<T>(m, root, top, va, l) == reach::<T>(m, root, top, va2, k));
                    assert(k == l);
                    assert(same_above(va, va2, l, top));
                    if idx(va2, l) == i {
                        assert forall|k2: nat| l <= k2 <= top implies #[trigger] idx(va, k2) == idx(
                            va2,
                            k2,
                        ) by {
                            if k2 > l {
                                assert(idx(va, k2) == idx(va2, k2));
                            }
                        }
                    }
                    assert(m2[t][idx(va2, k)] == m[t][idx(va2, k)]);
                }
            }
            lemma_reach_agree::<T>(m, m2, root, top, va2, 0);
            lemma_mapped_agree::<T>(m, m2, root, top, va2);
        }
    }
}

proof fn lemma_write<T: Tables>(
    m: Map<usize, Seq<T::E>>,
    m2: Map<usize, Seq<T::E>>,
    root: usize,
    top: nat,
    va: usize,
    l: nat,
    t: usize,
    e2: T::E,
)
    requires
        wf::<T>(m, root, top),
        l <= top,
        reach::<T>(m, root, top, va, l) == Some(t),
        l > 0 ==> not_table::<T>(m[t][idx(va, l)]),
        l > 0 ==> not_table::<T>(e2),
        m2 == m.insert(t, m[t].update(idx(va, l), e2)),
    ensures
        wf::<T>(m2, root, top),
        forall|va2: usize| #[trigger]
            mapped::<T>(m2, root, top, va2) == if same_from(va, va2, l, top) {
                slot_mapped::<T>(e2, l)
            } else {
                mapped::<T>(m, root, top, va2)
            },
{
    let i = idx(va, l);
    lemma_idx(va, l);
    assert(m.contains_key(t) && m[t].len() == 512);
    assert forall|va2: usize| #[trigger]
        mapped::<T>(m2, root, top, va2) == if same_from(va, va2, l, top) {
            slot_mapped::<T>(e2, l)
        } else {
            mapped::<T>(m, root, top, va2)
        } by {
        lemma_write_walk::<T>(m, m2, root, top, va, l, t, e2, va2);
    }
    assert forall|va2: usize, k: nat|
        k <= top && (#[trigger] reach::<T>(m2, root, top, va2, k)) is Some implies {
            let y = reach::<T>(m2, root, top, va2, k)->0;
            &&& m2.contains_key(y)
            &&& m2[y].len() == 512
            &&& (k > 0 && !T::leaf(m2[y][idx(va2, k)]) && T::present(m2[y][idx(va2, k)])) ==> m2.contains_key(
                T::table(m2[y][idx(va2, k)]),
            )
        } by {
        lemma_write_walk::<T>(m, m2, root, top, va, l, t, e2, va2);
        assert(reach::<T>(m2, root, top, va2, k) == reach::<T>(m, root, top, va2, k));
        let y = reach::<T>(m, root, top, va2, k)->0;
        lemma_idx(va2, k);
        if y == t && idx(va2, k) == i {
            assert(reach::<T>(m, root, top, va, l) == reach::<T>(m, root, top, va2, k));
        }
    }
    assert forall|va1: usize, va2: usize, l1: nat, l2: nat|
        l1 <= top && l2 <= top && (#[trigger] reach::<T>(m2, root, top, va1, l1)) is Some && (
        #[trigger] reach::<T>(m2, root, top, va2, l2)) == reach::<T>(m2, root, top, va1, l1) implies l1
        == l2 && same_above(va1, va2, l1, top) by {
        lemma_write_walk::<T>(m, m2, root, top, va, l, t, e2, va1);
        lemma_write_walk::<T>(m, m2, root, top, va, l, t, e2, va2);
        assert(reach::<T>(m2, root, top, va1, l1) == reach::<T>(m, root, top, va1, l1));
        assert(reach::<T>(m2, root, top, va2, l2) == reach::<T>(m, root, top, va2, l2));
    }
}

/// `map`: the entry for `va` at `level`, its tables made where there are
/// none, filled with what `make` gives, if it was unused.
///
/// On `Ok((t, i, e))` (where the entry now is, and what it holds), every address in that entry of
/// `level` maps to it, and every other address maps what it did; otherwise
/// nothing maps anything else. Either way the tree stays well formed.
#[inline(always)]
pub fn map<T: Tables>(
    tabs: &mut T,
    root: usize,
    top: usize,
    va: usize,
    level: usize,
    args: &T::Args,
) -> (r: Result<(usize, usize, T::E), WalkError>)
    requires
        top < 4,
        level <= top,
        wf::<T>(old(tabs).mem(), root, top as nat),
    ensures
        wf::<T>(final(tabs).mem(), root, top as nat),
        match r {
            Ok((t, i, e)) => {
                &&& final(tabs).mem().contains_key(t)
                &&& final(tabs).mem()[t][i as int] == e
                &&& final(tabs).mem()[t].len() == 512
                &&& i < 512
                &&& forall|va2: usize| #[trigger]
                    mapped::<T>(final(tabs).mem(), root, top as nat, va2) == if same_from(
                        va,
                        va2,
                        level as nat,
                        top as nat,
                    ) {
                        slot_mapped::<T>(final(tabs).mem()[t][i as int], level as nat)
                    } else {
                        mapped::<T>(old(tabs).mem(), root, top as nat, va2)
                    }
            },
            Err(_) => forall|va2: usize| #[trigger]
                mapped::<T>(final(tabs).mem(), root, top as nat, va2) == mapped::<T>(
                    old(tabs).mem(),
                    root,
                    top as nat,
                    va2,
                ),
        },
{
    let ghost m0 = tabs.mem();
    let t = table_for_or_create(tabs, root, top, va, level)?;
    let ghost m1 = tabs.mem();
    let i = index(va, level);
    proof {
        assert(m1.contains_key(t) && m1[t].len() == 512);
    }
    let old_e = tabs.read(t, i);
    if !T::is_unused(&old_e) {
        return Err(WalkError::AlreadyMapped);
    }
    let e = tabs.make(&old_e, args, level);
    proof {
        T::unused_is_empty(old_e);
    }
    tabs.write(t, i, e);
    proof {
        lemma_write::<T>(m1, tabs.mem(), root, top as nat, va, level as nat, t, e);
        assert(tabs.mem()[t][i as int] == e);
        assert forall|va2: usize| #[trigger]
            mapped::<T>(tabs.mem(), root, top as nat, va2) == if same_from(
                va,
                va2,
                level as nat,
                top as nat,
            ) {
                slot_mapped::<T>(e, level as nat)
            } else {
                mapped::<T>(m0, root, top as nat, va2)
            } by {
            assert(mapped::<T>(m1, root, top as nat, va2) == mapped::<T>(m0, root, top as nat, va2));
        }
    }
    Ok((t, i, e))
}

/// `unmap`: the entry that decides what `va` maps, cleared. On `Ok((e, l))`
/// (what it held, and its level) every address in that entry maps nothing
/// and every other address maps what it did. `NotMapped` changes nothing.
#[inline(always)]
pub fn unmap<T: Tables>(tabs: &mut T, root: usize, top: usize, va: usize, max_leaf: usize) -> (r: Result<
    (T::E, usize),
    WalkError,
>)
    requires
        top < 4,
        wf::<T>(old(tabs).mem(), root, top as nat),
    ensures
        wf::<T>(final(tabs).mem(), root, top as nat),
        match r {
            Ok((e, l)) => {
                &&& l <= top
                &&& l <= max_leaf || l == 0
                &&& mapped::<T>(old(tabs).mem(), root, top as nat, va) == Some((e, l as nat))
                &&& forall|va2: usize| #[trigger]
                    mapped::<T>(final(tabs).mem(), root, top as nat, va2) == if same_from(
                        va,
                        va2,
                        l as nat,
                        top as nat,
                    ) {
                        None
                    } else {
                        mapped::<T>(old(tabs).mem(), root, top as nat, va2)
                    }
            },
            Err(WalkError::NotMapped) => {
                &&& mapped::<T>(old(tabs).mem(), root, top as nat, va) is None
                &&& final(tabs).mem() == old(tabs).mem()
            },
            Err(WalkError::AlreadyMapped) => {
                &&& mapped::<T>(old(tabs).mem(), root, top as nat, va) is Some
                &&& (mapped::<T>(old(tabs).mem(), root, top as nat, va)->0).1 > max_leaf
                &&& final(tabs).mem() == old(tabs).mem()
            },
            Err(_) => false,
        },
{
    let (t, i, l, e) = leaf_slot(tabs, root, top, va, max_leaf)?;
    let ghost m0 = tabs.mem();
    if T::is_unused(&e) {
        proof {
            T::unused_is_empty(e);
        }
        return Err(WalkError::NotMapped);
    }
    let c = T::cleared(&e);
    proof {
        T::unused_is_empty(c);
    }
    tabs.write(t, i, c);
    proof {
        lemma_write::<T>(m0, tabs.mem(), root, top as nat, va, l as nat, t, c);
    }
    Ok((e, l))
}

/// `update`: the leaf that maps `va`, remade by `remake`. On
/// `Ok((old, l, t, i, new))`
/// every address in that entry maps the new leaf, every other address what
/// it did. `NotMapped` changes nothing.
#[inline(always)]
#[allow(clippy::type_complexity)]
pub fn update<T: Tables>(
    tabs: &mut T,
    root: usize,
    top: usize,
    va: usize,
    max_leaf: usize,
    args: &T::Args,
) -> (r: Result<(T::E, usize, usize, usize, T::E), WalkError>)
    requires
        top < 4,
        wf::<T>(old(tabs).mem(), root, top as nat),
    ensures
        wf::<T>(final(tabs).mem(), root, top as nat),
        match r {
            Ok((e, l, t, i, n)) => {
                &&& final(tabs).mem().contains_key(t) && final(tabs).mem()[t].len() == 512 && i < 512
                &&& final(tabs).mem()[t][i as int] == n
                &&& l <= top
                &&& l <= max_leaf || l == 0
                &&& mapped::<T>(old(tabs).mem(), root, top as nat, va) == Some((e, l as nat))
                &&& final(tabs).mem().contains_key(t)
                &&& final(tabs).mem()[t].len() == 512
                &&& i < 512
                &&& forall|va2: usize| #[trigger]
                    mapped::<T>(final(tabs).mem(), root, top as nat, va2) == if same_from(
                        va,
                        va2,
                        l as nat,
                        top as nat,
                    ) {
                        slot_mapped::<T>(final(tabs).mem()[t][i as int], l as nat)
                    } else {
                        mapped::<T>(old(tabs).mem(), root, top as nat, va2)
                    }
            },
            Err(WalkError::NotMapped) => {
                &&& mapped::<T>(old(tabs).mem(), root, top as nat, va) is None
                &&& final(tabs).mem() == old(tabs).mem()
            },
            Err(WalkError::AlreadyMapped) => {
                &&& mapped::<T>(old(tabs).mem(), root, top as nat, va) is Some
                &&& (mapped::<T>(old(tabs).mem(), root, top as nat, va)->0).1 > max_leaf
                &&& final(tabs).mem() == old(tabs).mem()
            },
            Err(_) => false,
        },
{
    let (t, i, l, e) = leaf_slot(tabs, root, top, va, max_leaf)?;
    let ghost m0 = tabs.mem();
    if T::is_unused(&e) {
        proof {
            T::unused_is_empty(e);
        }
        return Err(WalkError::NotMapped);
    }
    let n = tabs.remake(&e, args, l);
    tabs.write(t, i, n);
    proof {
        lemma_write::<T>(m0, tabs.mem(), root, top as nat, va, l as nat, t, n);
        assert(tabs.mem()[t][i as int] == n);
    }
    Ok((e, l, t, i, n))
}

} // verus!
