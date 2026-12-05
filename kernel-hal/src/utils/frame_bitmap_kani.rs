//! The frame allocator's bitmap, proved with Kani.
//!
//! zCore hands out every physical frame from a `frame_bitmap::BitAlloc16M`
//! (`zCore/src/memory_x86_64.rs`), the same crate this crate uses under
//! `libos`. Verus proves `verified/frame-bitmap` for every size of tree
//! (`docs/README-verus.md`); these proofs check the same operations again on
//! the Rust that is compiled once the proofs are erased, through the
//! `BitAlloc` interface the kernel calls. A frame handed out twice has two owners, and nothing
//! after that can be trusted; a frame never handed back is a leak. So each
//! proof keeps its own list of which bits are free, written without the
//! allocator, and shows every operation changes exactly what it should:
//!
//! - `insert` frees exactly its range and `remove` takes exactly its range;
//! - `alloc` gives the lowest free bit, and only takes that one;
//! - `dealloc` of an allocated bit frees exactly that bit;
//! - `next(key)` is the lowest free bit at or after `key`;
//! - `alloc_contiguous(size, align)` gives the lowest aligned base whose
//!   whole run is free, inside the bitmap, and takes exactly that run; when
//!   it says no, there is no such run, and nothing changed;
//! - `is_empty` is true exactly when no bit is free.
//!
//! All from ANY state: every one of the 2^N sets of free bits.
//!
//! `BitAlloc16M` is `BitAllocCascade16` five times over the 16-bit leaf
//! `BitAlloc16`, and the cascade is one piece of generic code. The proofs run
//! on the leaf (16 bits) and on one level of cascade over it, `BitAlloc256`
//! (256 bits), which is what zCore's type is made of. `alloc_contiguous` is
//! `find_contiguous` (a search that asks only `next` and `is_empty`) and then
//! `remove`; on 256 bits its search loop is too long for CBMC, so it is
//! proved on the leaf and on a cascade over a 1-bit leaf written here
//! ([`One`], 16 bits), and its two ingredients on `BitAlloc256` itself.
//!
//! Every loop here is at most 16 steps (256 bits are walked as 16 x 16):
//! CBMC unrolls a loop whose start is symbolic to the full unwind bound, so
//! one 256-step loop anywhere makes the library's 16-step loops 256 too.

use frame_bitmap::{BitAlloc, BitAlloc16, BitAlloc256, BitAllocCascade16, Bits, Shape};

/// `f(i)` for every bit `i` below `N`, in order, in loops of at most 16.
fn each<const N: usize>(mut f: impl FnMut(usize)) {
    for hi in 0..N.div_ceil(16) {
        for lo in 0..16 {
            let i = hi * 16 + lo;
            if i < N {
                f(i);
            }
        }
    }
}

/// The lowest bit below `N` for which `p` holds.
fn first<const N: usize>(p: impl Fn(usize) -> bool) -> Option<usize> {
    let mut found = None;
    each::<N>(|i| {
        if found.is_none() && p(i) {
            found = Some(i);
        }
    });
    found
}

/// Any set of free bits: built from an empty bitmap by handing back each
/// bit the list says is free, so it is a state the allocator can reach, with
/// its list of free bits beside it.
fn any_state<B: BitAlloc, const N: usize>() -> (B, [bool; N]) {
    assert_eq!(B::CAP, N);
    let mut ba = B::DEFAULT;
    // Not `kani::any::<[bool; N]>()`, which fills the array in one N-step
    // loop.
    let mut free = [false; N];
    each::<N>(|i| free[i] = kani::any());
    each::<N>(|i| {
        if free[i] {
            ba.dealloc(i);
        }
    });
    (ba, free)
}

/// The allocator agrees with the list, bit by bit.
fn agrees<B: BitAlloc, const N: usize>(ba: &B, free: &[bool; N]) {
    let mut any = false;
    each::<N>(|i| {
        assert_eq!(ba.test(i), free[i], "a bit changed that should not have");
        any |= free[i];
    });
    assert_eq!(ba.is_empty(), !any);
}

/// A cascade keeps one summary bit per child, "this child has a free bit",
/// and `alloc` trusts it: a set bit over an empty child is an `unwrap` panic,
/// a clear bit over a non-empty child hides its frames. `test` and
/// `is_empty` never read those bits, so [`agrees`] cannot see them. Here: for
/// any child `c`, take everything below it (`remove` recomputes those
/// children's bits) and `alloc` must give the lowest free bit from `c` on,
/// which it finds by `c`'s own summary bit and those above.
fn summaries_agree<B: BitAlloc, const N: usize>(mut ba: B, free: &[bool; N]) {
    let child = N / 16;
    let c: usize = kani::any();
    kani::assume(c < 16);
    let base = c * child;
    if base > 0 {
        ba.remove(0..base);
    }
    assert_eq!(ba.alloc(), first::<N>(|i| i >= base && free[i]));
}

/// Any non-empty range inside the bitmap. (Every caller in zCore skips an
/// empty one; the cascade panics on it.)
fn any_range<const N: usize>() -> core::ops::Range<usize> {
    let start: usize = kani::any();
    let end: usize = kani::any();
    kani::assume(start < end && end <= N);
    start..end
}

fn insert_frees_exactly_its_range<B: BitAlloc, const N: usize>() {
    let (mut ba, mut free) = any_state::<B, N>();
    let r = any_range::<N>();
    ba.insert(r.clone());
    each::<N>(|i| free[i] |= r.contains(&i));
    agrees(&ba, &free);
    summaries_agree(ba, &free);
}

fn remove_takes_exactly_its_range<B: BitAlloc, const N: usize>() {
    let (mut ba, mut free) = any_state::<B, N>();
    let r = any_range::<N>();
    ba.remove(r.clone());
    each::<N>(|i| free[i] &= !r.contains(&i));
    agrees(&ba, &free);
    summaries_agree(ba, &free);
}

fn alloc_takes_the_lowest_free_bit<B: BitAlloc, const N: usize>() {
    let (mut ba, mut free) = any_state::<B, N>();
    let lowest = first::<N>(|i| free[i]);
    assert_eq!(ba.alloc(), lowest);
    if let Some(i) = lowest {
        free[i] = false;
    }
    agrees(&ba, &free);
    summaries_agree(ba, &free);
}

fn dealloc_frees_exactly_that_bit<B: BitAlloc, const N: usize>() {
    let (mut ba, mut free) = any_state::<B, N>();
    let k: usize = kani::any();
    kani::assume(k < N && !free[k]);
    ba.dealloc(k);
    free[k] = true;
    agrees(&ba, &free);
    summaries_agree(ba, &free);
}

fn next_is_the_lowest_free_bit_from_key<B: BitAlloc, const N: usize>() {
    let (ba, free) = any_state::<B, N>();
    let key: usize = kani::any();
    kani::assume(key < N);
    assert_eq!(ba.next(key), first::<N>(|i| i >= key && free[i]));
    agrees(&ba, &free);
    summaries_agree(ba, &free);
}

fn alloc_contiguous_takes_the_first_aligned_free_run<B: BitAlloc, const N: usize>(
    max_align_log2: usize,
) {
    let (mut ba, mut free) = any_state::<B, N>();
    let size: usize = kani::any();
    let align_log2: usize = kani::any();
    kani::assume(size >= 1 && size <= N && align_log2 <= max_align_log2);
    let align = 1usize << align_log2;
    // `run[i]`: how many free bits in a row start at `i`, from the top down.
    let mut run = [0usize; N];
    each::<N>(|j| {
        let i = N - 1 - j;
        run[i] = if !free[i] {
            0
        } else if i + 1 < N {
            run[i + 1] + 1
        } else {
            1
        };
    });
    let want = first::<N>(|b| b % align == 0 && run[b] >= size);
    let got = ba.alloc_contiguous(size, align_log2);
    assert_eq!(got, want);
    if let Some(base) = got {
        each::<N>(|i| free[i] &= !(base..base + size).contains(&i));
    }
    agrees(&ba, &free);
    summaries_agree(ba, &free);
}

/// A 1-bit leaf, written as plainly as it can be, to put a cascade over:
/// 16 bits in all, small enough for `alloc_contiguous`'s search through a
/// cascade (with 2-bit leaves, 32 bits, CBMC runs out of 15 GB).
#[derive(Default)]
pub struct One(bool);

impl Shape for One {
    const CAP: usize = 1;
    const DEFAULT: Self = One(false);
}

impl Bits for One {
    fn capacity() -> usize {
        1
    }
    fn is_empty(&self) -> bool {
        !self.0
    }
    fn test(&self, key: usize) -> bool {
        assert!(key == 0);
        self.0
    }
    fn alloc(&mut self) -> Option<usize> {
        let was = self.0;
        self.0 = false;
        was.then_some(0)
    }
    fn next(&self, key: usize) -> Option<usize> {
        (key == 0 && self.0).then_some(0)
    }
    fn dealloc(&mut self, key: usize) -> bool {
        if key == 0 && !self.0 {
            self.0 = true;
            true
        } else {
            false
        }
    }
    fn set_range(&mut self, start: usize, end: usize, val: bool) {
        assert!(start <= end && end <= 1);
        if start < end {
            self.0 = val;
        }
    }
}

macro_rules! proofs_for {
    ($name:ident, $ty:ty, $n:expr) => {
        mod $name {
            use super::*;

            #[kani::proof]
            #[kani::unwind(17)]
            fn insert_frees_exactly_its_range() {
                super::insert_frees_exactly_its_range::<$ty, $n>();
            }

            #[kani::proof]
            #[kani::unwind(17)]
            fn remove_takes_exactly_its_range() {
                super::remove_takes_exactly_its_range::<$ty, $n>();
            }

            #[kani::proof]
            #[kani::unwind(17)]
            fn alloc_takes_the_lowest_free_bit() {
                super::alloc_takes_the_lowest_free_bit::<$ty, $n>();
            }

            #[kani::proof]
            #[kani::unwind(17)]
            fn dealloc_frees_exactly_that_bit() {
                super::dealloc_frees_exactly_that_bit::<$ty, $n>();
            }

            #[kani::proof]
            #[kani::unwind(17)]
            fn next_is_the_lowest_free_bit_from_key() {
                super::next_is_the_lowest_free_bit_from_key::<$ty, $n>();
            }
        }
    };
}

proofs_for!(leaf, BitAlloc16, 16);
proofs_for!(cascade, BitAlloc256, 256);

mod contiguous {
    use super::*;

    #[kani::proof]
    #[kani::unwind(18)]
    fn leaf() {
        alloc_contiguous_takes_the_first_aligned_free_run::<BitAlloc16, 16>(4);
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn cascade_over_one_bit() {
        alloc_contiguous_takes_the_first_aligned_free_run::<BitAllocCascade16<One>, 16>(4);
    }
}
