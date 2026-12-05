//! What the page-table walker does, proved with Kani, for each of the
//! three architectures the kernel runs on.
//!
//! The walker is one generic piece of code; each architecture runs it with
//! its own entry format and depth (`bare/arch/*/vm.rs`): x86_64 with
//! [`X86PTE`] and 4 levels, AArch64 with [`AARCH64PTE`] and 4 levels, RISC-V
//! with [`Rv64PTE`] and 3 (Sv39). Every proof below runs once per
//! architecture, on a real [`PageTableImpl`] of that kind; the frames come
//! from [`crate::utils::kani_pmem`].
//!
//! One proof over a fully free address does not finish: CBMC turns every
//! 512-entry table into 32 768 bits and every write at an index it does not
//! know into a new copy of them. So the proof is split the way the walker
//! is, in three groups (see `docs/README-kani.md` for the commands):
//!
//! 1. [`an_address_splits_into_four_indices_exactly`]: every user address is
//!    its table indices and its offset, nothing lost, nothing shared, so
//!    two different pages differ in at least one index.
//! 2. `<arch>::every_index`: for each level, a page whose index AT THAT LEVEL
//!    is any of the 512 (the others fixed), any frame the format can address
//!    and any permissions: `map` maps exactly that page to exactly that
//!    frame, every byte of it, and every page differing from it at that
//!    level stays unmapped. Every level runs the same code
//!    (`next_table_mut_or_create`, then the next index), so with (1) this
//!    covers two pages that differ anywhere. `query`, `update` and `unmap`
//!    all find their entry through the same `get_entry_mut`, so this also
//!    shows they reach the right entry.
//! 3. `<arch>::edges`: for each level, the first and the last entry of its
//!    table (index 0 and 511 there), any frame and any permissions: a second
//!    `map` is refused and changes nothing; `update` changes the frame, the
//!    permissions or both of that page only, and a mapped neighbour in the
//!    same table at that level keeps its frame and permissions; `unmap`
//!    hands back the frame it mapped, leaves the page unmapped and the
//!    neighbour as it was; nothing updates it back into existence. The index
//!    here is fixed: with it free, these do not fit in 16 GB. What they do
//!    to the entry does not depend on the index, and (2) shows the entry is
//!    the right one for any index.
//!
//! Every proof that maps also reads the leaf the MMU would use, walking the
//! tables by the architectural index fields without the walker's code.

use super::*;
use crate::utils::pte::aarch64::AARCH64PTE;
use crate::utils::pte::riscv64::Rv64PTE;
use crate::utils::pte::x86_64::X86PTE;

/// One architecture's walker: the entry format and the levels it is used
/// with in `bare/arch/*/vm.rs`, and what that format can address.
trait Arch {
    type L: PageTableLevel;
    type P: GenericPTE;
    /// Fixed indices 1, 2, 3, 4 at the levels this walker has (the top one
    /// left out on a 3-level walker), in the lower half.
    const FIXED: VirtAddr;
    /// Frames the entry can name are below `1 << PHYS_BITS`.
    const PHYS_BITS: u32;
    /// The descriptor's bits, as the MMU reads them.
    fn raw(e: &Self::P) -> u64;
    /// What the architecture manual says a pointer to the next table is,
    /// above the last level, read from the bits alone.
    fn is_table(raw: u64) -> bool;
    /// What it says a valid 4 KiB page is, at the last level.
    fn is_page(raw: u64) -> bool;
}

/// x86_64: 4 levels, 52-bit frames.
struct X86;
impl Arch for X86 {
    type L = PageTableLevel4;
    type P = X86PTE;
    const FIXED: VirtAddr = (1 << 39) | (2 << 30) | (3 << 21) | (4 << 12);
    const PHYS_BITS: u32 = 52;
    fn raw(e: &X86PTE) -> u64 {
        e.raw()
    }
    /// Intel SDM 4.5: P (bit 0) set and PS (bit 7) clear.
    fn is_table(raw: u64) -> bool {
        raw & 1 != 0 && raw & (1 << 7) == 0
    }
    /// P set (bit 7 is PAT at this level, not PS).
    fn is_page(raw: u64) -> bool {
        raw & 1 != 0
    }
}

/// AArch64 with 4 KiB granule: 4 levels, 40-bit output addresses.
struct Aarch64;
impl Arch for Aarch64 {
    type L = PageTableLevel4;
    type P = AARCH64PTE;
    const FIXED: VirtAddr = (1 << 39) | (2 << 30) | (3 << 21) | (4 << 12);
    const PHYS_BITS: u32 = 40;
    fn raw(e: &AARCH64PTE) -> u64 {
        e.raw()
    }
    /// ARM ARM D8.3: a table descriptor at levels 0..2 is bits[1:0] = 0b11
    /// (0b01 is a block).
    fn is_table(raw: u64) -> bool {
        raw & 0b11 == 0b11
    }
    /// At level 3 only 0b11 is a page; 0b01 is reserved and faults.
    fn is_page(raw: u64) -> bool {
        raw & 0b11 == 0b11
    }
}

/// RISC-V Sv39: 3 levels, 56-bit frames.
struct Riscv;
impl Arch for Riscv {
    type L = PageTableLevel3;
    type P = Rv64PTE;
    const FIXED: VirtAddr = (2 << 30) | (3 << 21) | (4 << 12);
    const PHYS_BITS: u32 = 56;
    fn raw(e: &Rv64PTE) -> u64 {
        e.raw()
    }
    /// Privileged spec 4.3.2: V (bit 0) set and R, W, X (bits 1..3) clear.
    fn is_table(raw: u64) -> bool {
        raw & 1 != 0 && raw & 0b1110 == 0
    }
    /// V set, R or X set, and not W without R (reserved).
    fn is_page(raw: u64) -> bool {
        raw & 1 != 0 && raw & 0b1010 != 0 && !(raw & 0b0100 != 0 && raw & 0b0010 == 0)
    }
}

type Pt<A> = PageTableImpl<<A as Arch>::L, <A as Arch>::P>;

const K: usize = PageSize::Size4K as usize;

/// The page at index `i` at the level of `shift` (12, 21, 30 or 39), with
/// every other index as in [`Arch::FIXED`].
fn page_at<A: Arch>(shift: u32, i: usize) -> VirtAddr {
    (A::FIXED & !((ENTRY_COUNT - 1) << shift)) | (i << shift)
}

/// A user page whose index at the level of `shift` is any of the 512.
fn a_page_varying_at<A: Arch>(shift: u32) -> VirtAddr {
    let i: usize = kani::any();
    kani::assume(i < ENTRY_COUNT);
    page_at::<A>(shift, i)
}

/// Any 4 KiB-aligned frame the format can address.
fn any_frame<A: Arch>() -> PhysAddr {
    let p: usize = kani::any();
    kani::assume(p % K == 0);
    kani::assume(p < 1 << A::PHYS_BITS);
    p
}

/// Any permissions a process can ask for, readable (the formats cannot say
/// write-only, see `pte::kani_proofs`), cached and ordinary memory.
fn any_access() -> MMUFlags {
    let f = MMUFlags::from_bits_truncate(kani::any())
        & (MMUFlags::WRITE | MMUFlags::EXECUTE | MMUFlags::USER);
    f | MMUFlags::READ
}

fn a_table<A: Arch>() -> Pt<A> {
    crate::utils::kani_pmem::reset();
    Pt::<A>::try_new().expect("kani_pmem has a root frame")
}

#[kani::proof]
fn an_address_splits_into_four_indices_exactly() {
    let a: usize = kani::any();
    let b: usize = kani::any();
    // 48 bits: AArch64's lower half; x86_64's (47) and Sv39's (38) are in it.
    kani::assume(a < 1 << 48 && b < 1 << 48);
    for i in [p4_index(a), p3_index(a), p2_index(a), p1_index(a)] {
        assert!(i < ENTRY_COUNT);
    }
    let rebuilt = (p4_index(a) << 39)
        | (p3_index(a) << 30)
        | (p2_index(a) << 21)
        | (p1_index(a) << 12)
        | PageSize::Size4K.page_offset(a);
    assert_eq!(rebuilt, a);
    let same_indices = p4_index(a) == p4_index(b)
        && p3_index(a) == p3_index(b)
        && p2_index(a) == p2_index(b)
        && p1_index(a) == p1_index(b);
    assert_eq!(
        same_indices,
        PageSize::Size4K.align_down(a) == PageSize::Size4K.align_down(b)
    );
}

/// The leaf entry the MMU would use for `vaddr`, found without the walker:
/// the indices are the architectural bit fields, written out here rather
/// than taken from `p4_index` and friends, and every step must be a table
/// descriptor by the architecture's own bits ([`Arch::is_table`]), not the
/// format's `is_leaf`. So a walker that read its indices in the wrong
/// order, or a `query` that agreed with a `map` on the wrong entry, fails.
/// A caller that expects a mapping checks [`Arch::is_page`] on the result.
fn mmu_leaf<A: Arch>(pt: &Pt<A>, vaddr: VirtAddr) -> A::P {
    let mut table = pt.table_phys();
    let shifts: &[u32] = if A::L::LEVEL == 4 {
        &[39, 30, 21]
    } else {
        &[30, 21]
    };
    for &shift in shifts {
        let e = table_of::<A::P>(table)[(vaddr >> shift) & 0x1ff];
        assert!(A::is_table(A::raw(&e)), "the MMU's walk breaks");
        table = e.addr();
    }
    table_of::<A::P>(table)[(vaddr >> 12) & 0x1ff]
}

/// `map`, then `query` of that page, of any byte in it, and of another page
/// differing at the same level.
fn map_maps_that_page_and_no_other<A: Arch>(shift: u32) {
    let mut pt = a_table::<A>();
    let vaddr = a_page_varying_at::<A>(shift);
    let paddr = any_frame::<A>();
    let flags = any_access();
    pt.map(Page::new_aligned(vaddr, PageSize::Size4K), paddr, flags)
        .expect("a fresh table has room for one page");
    assert!(matches!(pt.query(vaddr), Ok(q) if q == (paddr, flags, PageSize::Size4K)));
    let leaf = mmu_leaf::<A>(&pt, vaddr);
    assert!(A::is_page(A::raw(&leaf)) && leaf.addr() == paddr && leaf.flags() == flags);

    let off: usize = kani::any();
    kani::assume(off < K);
    assert!(matches!(pt.query(vaddr + off), Ok((p, _, _)) if p == paddr + off));

    let other = a_page_varying_at::<A>(shift);
    kani::assume(other != vaddr);
    assert!(pt.query(other).is_err(), "another page became mapped");
}

/// A second `map` of the same page is refused and changes nothing.
fn map_over_a_mapping_is_refused<A: Arch>(vaddr: VirtAddr) {
    let mut pt = a_table::<A>();
    let paddr = any_frame::<A>();
    let flags = any_access();
    let page = Page::new_aligned(vaddr, PageSize::Size4K);
    pt.map(page, paddr, flags).unwrap();
    assert!(matches!(
        pt.map(page, any_frame::<A>(), any_access()),
        Err(PagingError::AlreadyMapped)
    ));
    assert!(matches!(pt.query(vaddr), Ok(q) if q == (paddr, flags, PageSize::Size4K)));
    let leaf = mmu_leaf::<A>(&pt, vaddr);
    assert!(A::is_page(A::raw(&leaf)) && leaf.addr() == paddr && leaf.flags() == flags);
}

/// `update` changes the permissions, the frame, or both, of that page only;
/// `unmap` hands back the frame it mapped and leaves the page unmapped;
/// nothing updates it back into existence. `neighbour` is a live mapping
/// in the same table as `vaddr` at the level being checked, and both
/// leave it exactly as it was.
fn update_and_unmap_change_only_that_page<A: Arch>(vaddr: VirtAddr, neighbour: VirtAddr) {
    let mut pt = a_table::<A>();
    let n_paddr = any_frame::<A>();
    let n_flags = any_access();
    pt.map(
        Page::new_aligned(neighbour, PageSize::Size4K),
        n_paddr,
        n_flags,
    )
    .unwrap();
    let neighbour_intact = |pt: &Pt<A>| matches!(pt.query(neighbour), Ok(q) if q == (n_paddr, n_flags, PageSize::Size4K));

    let paddr = any_frame::<A>();
    let flags = any_access();
    pt.map(Page::new_aligned(vaddr, PageSize::Size4K), paddr, flags)
        .unwrap();

    let new_paddr = if kani::any() {
        Some(any_frame::<A>())
    } else {
        None
    };
    let new_flags = if kani::any() {
        Some(any_access())
    } else {
        None
    };
    assert!(matches!(
        pt.update_no_shootdown(vaddr, new_paddr, new_flags),
        Ok(PageSize::Size4K)
    ));
    let want = new_paddr.unwrap_or(paddr);
    let want_flags = new_flags.unwrap_or(flags);
    assert!(matches!(pt.query(vaddr), Ok(q) if q == (want, want_flags, PageSize::Size4K)));
    let leaf = mmu_leaf::<A>(&pt, vaddr);
    assert!(A::is_page(A::raw(&leaf)) && leaf.addr() == want && leaf.flags() == want_flags);
    assert!(neighbour_intact(&pt), "update changed another page");

    assert!(matches!(pt.unmap_no_shootdown(vaddr), Ok(u) if u == (want, PageSize::Size4K)));
    assert!(matches!(pt.query(vaddr), Err(PagingError::NotMapped)));
    assert!(!A::is_page(A::raw(&mmu_leaf::<A>(&pt, vaddr))));
    assert!(neighbour_intact(&pt), "unmap changed another page");

    assert!(matches!(
        pt.update_no_shootdown(vaddr, None, Some(any_access())),
        Err(PagingError::NotMapped)
    ));
    assert!(matches!(pt.query(vaddr), Err(PagingError::NotMapped)));
    assert!(!A::is_page(A::raw(&mmu_leaf::<A>(&pt, vaddr))));
    assert!(
        neighbour_intact(&pt),
        "a refused update changed another page"
    );
}

// Every proof below unwinds to 8: dropping the table at the end walks its
// list of intermediate frames, up to 6 with a neighbour in another branch.
//
// Per architecture: `<arch>::every_index` (group 2) runs WITHOUT
// `--max-field-sensitivity-array-size`; `<arch>::edges` (group 3) runs WITH
// `--cbmc-args --max-field-sensitivity-array-size 512`: CBMC then keeps each
// entry of a table as its own variable, and a write at an index it knows
// touches that one entry (12.6 M variables down to 0.3 M). With the index
// free it would do the opposite.

macro_rules! every_index_at {
    ($arch:ty, $name:ident, $shift:expr) => {
        mod $name {
            use super::super::super::*;

            #[kani::proof]
            #[kani::unwind(8)]
            fn map_maps_that_page_and_no_other() {
                super::super::super::map_maps_that_page_and_no_other::<$arch>($shift);
            }
        }
    };
}

macro_rules! edges_at {
    ($arch:ty, $name:ident, $shift:expr) => {
        mod $name {
            use super::super::super::*;

            #[kani::proof]
            #[kani::unwind(8)]
            fn first_entry_map_over_a_mapping_is_refused() {
                map_over_a_mapping_is_refused::<$arch>(page_at::<$arch>($shift, 0));
            }

            #[kani::proof]
            #[kani::unwind(8)]
            fn last_entry_map_over_a_mapping_is_refused() {
                map_over_a_mapping_is_refused::<$arch>(page_at::<$arch>($shift, ENTRY_COUNT - 1));
            }

            #[kani::proof]
            #[kani::unwind(8)]
            fn first_entry_update_and_unmap_change_only_that_page() {
                update_and_unmap_change_only_that_page::<$arch>(
                    page_at::<$arch>($shift, 0),
                    page_at::<$arch>($shift, 1),
                );
            }

            #[kani::proof]
            #[kani::unwind(8)]
            fn last_entry_update_and_unmap_change_only_that_page() {
                update_and_unmap_change_only_that_page::<$arch>(
                    page_at::<$arch>($shift, ENTRY_COUNT - 1),
                    page_at::<$arch>($shift, ENTRY_COUNT - 2),
                );
            }
        }
    };
}

/// x86_64 (`bare/arch/x86_64/vm.rs`): `X86PTE`, 4 levels.
mod x86 {
    mod every_index {
        every_index_at!(X86, p1, 12);
        every_index_at!(X86, p2, 21);
        every_index_at!(X86, p3, 30);
        every_index_at!(X86, p4, 39);
    }
    mod edges {
        edges_at!(X86, p1, 12);
        edges_at!(X86, p2, 21);
        edges_at!(X86, p3, 30);
        edges_at!(X86, p4, 39);
    }
}

/// AArch64 (`bare/arch/aarch64/vm.rs`): `AARCH64PTE`, 4 levels.
mod aarch64 {
    mod every_index {
        every_index_at!(Aarch64, p1, 12);
        every_index_at!(Aarch64, p2, 21);
        every_index_at!(Aarch64, p3, 30);
        every_index_at!(Aarch64, p4, 39);
    }
    mod edges {
        edges_at!(Aarch64, p1, 12);
        edges_at!(Aarch64, p2, 21);
        edges_at!(Aarch64, p3, 30);
        edges_at!(Aarch64, p4, 39);
    }
}

/// RISC-V (`bare/arch/riscv/vm.rs`): `Rv64PTE`, Sv39, 3 levels.
mod riscv {
    mod every_index {
        every_index_at!(Riscv, p1, 12);
        every_index_at!(Riscv, p2, 21);
        every_index_at!(Riscv, p3, 30);
    }
    mod edges {
        edges_at!(Riscv, p1, 12);
        edges_at!(Riscv, p2, 21);
        edges_at!(Riscv, p3, 30);
    }
}
