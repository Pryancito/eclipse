//! What the page-table walker does, proved with Kani.
//!
//! The entries are the real x86-64 ones ([`X86PTE`]) in a real 4-level
//! [`PageTableImpl`]; the frames come from [`crate::utils::kani_pmem`].
//!
//! One proof over a fully free address does not finish: CBMC turns every
//! 512-entry table into 32 768 bits and every write at an index it does not
//! know into a new copy of them. So the proof is split the way the walker
//! is, in three groups, run by two commands (see `docs/README-kani.md`):
//!
//! 1. [`an_address_splits_into_four_indices_exactly`]: every user address is
//!    its four table indices and its offset, nothing lost, nothing shared, so
//!    two different pages differ in at least one index.
//! 2. [`every_index`]: for each level, a page whose index AT THAT LEVEL is
//!    any of the 512 (the others fixed), any frame and any permissions:
//!    `map` maps exactly that page to exactly that frame, every byte of it,
//!    and every page differing from it at that level stays unmapped. Every
//!    level runs the same code (`next_table_mut_or_create`, then the next
//!    index), so with (1) this covers two pages that differ anywhere. `query`,
//!    `update` and `unmap` all find their entry through the same
//!    `get_entry_mut`, so this also shows they reach the right entry.
//! 3. [`edges`]: for each level, the first and the last entry of its table
//!    (index 0 and 511 there), any frame and any permissions: a second `map`
//!    is refused and changes nothing; `update` changes the frame, the
//!    permissions or both of that page only; `unmap` hands back the frame it
//!    mapped and leaves the page unmapped; nothing updates it back into
//!    existence. The index here is fixed: with it free, these do not fit in
//!    16 GB. What they do to the entry does not depend on the index, and (2)
//!    shows the entry is the right one for any index.

use super::*;
use crate::utils::pte::x86_64::X86PTE;

type Pt = PageTableImpl<PageTableLevel4, X86PTE>;

const K: usize = PageSize::Size4K as usize;

/// Fixed indices 1, 2, 3, 4 at the four levels, in the lower half.
const FIXED: VirtAddr = (1 << 39) | (2 << 30) | (3 << 21) | (4 << 12);

/// The page at index `i` at the level of `shift` (12, 21, 30 or 39), with
/// every other index as in [`FIXED`].
fn page_at(shift: u32, i: usize) -> VirtAddr {
    (FIXED & !((ENTRY_COUNT - 1) << shift)) | (i << shift)
}

/// A user page whose index at the level of `shift` is any of the 512.
fn a_page_varying_at(shift: u32) -> VirtAddr {
    let i: usize = kani::any();
    kani::assume(i < ENTRY_COUNT);
    page_at(shift, i)
}

/// Any 4 KiB-aligned frame x86-64 can address.
fn any_frame() -> PhysAddr {
    let p: usize = kani::any();
    kani::assume(p % K == 0);
    kani::assume(p < 1 << 52);
    p
}

/// Any permissions a process can ask for, readable (the formats cannot say
/// write-only, see `pte::kani_proofs`), cached and ordinary memory.
fn any_access() -> MMUFlags {
    let f = MMUFlags::from_bits_truncate(kani::any())
        & (MMUFlags::WRITE | MMUFlags::EXECUTE | MMUFlags::USER);
    f | MMUFlags::READ
}

fn a_table() -> Pt {
    Pt::try_new().expect("kani_pmem has a root frame")
}

#[kani::proof]
fn an_address_splits_into_four_indices_exactly() {
    let a: usize = kani::any();
    let b: usize = kani::any();
    kani::assume(a < 1 << 47 && b < 1 << 47);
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

/// `map`, then `query` of that page, of any byte in it, and of another page
/// differing at the same level.
fn map_maps_that_page_and_no_other(shift: u32) {
    let mut pt = a_table();
    let vaddr = a_page_varying_at(shift);
    let paddr = any_frame();
    let flags = any_access();
    pt.map(Page::new_aligned(vaddr, PageSize::Size4K), paddr, flags)
        .expect("a fresh table has room for one page");
    assert!(matches!(pt.query(vaddr), Ok(q) if q == (paddr, flags, PageSize::Size4K)));

    let off: usize = kani::any();
    kani::assume(off < K);
    assert!(matches!(pt.query(vaddr + off), Ok((p, _, _)) if p == paddr + off));

    let other = a_page_varying_at(shift);
    kani::assume(other != vaddr);
    assert!(pt.query(other).is_err(), "another page became mapped");
}

/// A second `map` of the same page is refused and changes nothing.
fn map_over_a_mapping_is_refused(vaddr: VirtAddr) {
    let mut pt = a_table();
    let paddr = any_frame();
    let flags = any_access();
    let page = Page::new_aligned(vaddr, PageSize::Size4K);
    pt.map(page, paddr, flags).unwrap();
    assert!(matches!(
        pt.map(page, any_frame(), any_access()),
        Err(PagingError::AlreadyMapped)
    ));
    assert!(matches!(pt.query(vaddr), Ok(q) if q == (paddr, flags, PageSize::Size4K)));
}

/// `update` changes the permissions, the frame, or both, of that page only
/// (`neighbour` shares its table); `unmap` hands back the frame it mapped,
/// leaves the page unmapped, and nothing updates it back into existence.
fn update_and_unmap_change_only_that_page(vaddr: VirtAddr, neighbour: VirtAddr) {
    let mut pt = a_table();
    let paddr = any_frame();
    pt.map(
        Page::new_aligned(vaddr, PageSize::Size4K),
        paddr,
        any_access(),
    )
    .unwrap();

    let new_paddr = if kani::any() { Some(any_frame()) } else { None };
    let new_flags = any_access();
    assert!(matches!(
        pt.update_no_shootdown(vaddr, new_paddr, Some(new_flags)),
        Ok(PageSize::Size4K)
    ));
    let want = new_paddr.unwrap_or(paddr);
    assert!(matches!(pt.query(vaddr), Ok(q) if q == (want, new_flags, PageSize::Size4K)));
    assert!(pt.query(neighbour).is_err(), "update mapped another page");

    assert!(matches!(pt.unmap_no_shootdown(vaddr), Ok(u) if u == (want, PageSize::Size4K)));
    assert!(matches!(pt.query(vaddr), Err(PagingError::NotMapped)));
    assert!(matches!(
        pt.update_no_shootdown(vaddr, None, Some(any_access())),
        Err(PagingError::NotMapped)
    ));
    assert!(pt.query(neighbour).is_err(), "unmap mapped another page");
}

// Every proof below unwinds to 5: dropping the table at the end walks its
// list of 3 intermediate frames.

/// Group 2. Run WITHOUT `--max-field-sensitivity-array-size`.
mod every_index {
    macro_rules! at_level {
        ($name:ident, $shift:expr) => {
            mod $name {
                #[kani::proof]
                #[kani::unwind(5)]
                fn map_maps_that_page_and_no_other() {
                    super::super::map_maps_that_page_and_no_other($shift);
                }
            }
        };
    }
    at_level!(p1, 12);
    at_level!(p2, 21);
    at_level!(p3, 30);
    at_level!(p4, 39);
}

/// Group 3. Run WITH `--cbmc-args --max-field-sensitivity-array-size 512`:
/// CBMC then keeps each entry of a table as its own variable, and a write
/// at an index it knows touches that one entry (12.6 M variables down to
/// 0.3 M). With the index free it would do the opposite.
mod edges {
    use super::*;

    macro_rules! at_level {
        ($name:ident, $shift:expr) => {
            mod $name {
                use super::*;

                #[kani::proof]
                #[kani::unwind(5)]
                fn first_entry_map_over_a_mapping_is_refused() {
                    map_over_a_mapping_is_refused(page_at($shift, 0));
                }

                #[kani::proof]
                #[kani::unwind(5)]
                fn last_entry_map_over_a_mapping_is_refused() {
                    map_over_a_mapping_is_refused(page_at($shift, ENTRY_COUNT - 1));
                }

                #[kani::proof]
                #[kani::unwind(5)]
                fn first_entry_update_and_unmap_change_only_that_page() {
                    update_and_unmap_change_only_that_page(page_at($shift, 0), page_at($shift, 1));
                }

                #[kani::proof]
                #[kani::unwind(5)]
                fn last_entry_update_and_unmap_change_only_that_page() {
                    update_and_unmap_change_only_that_page(
                        page_at($shift, ENTRY_COUNT - 1),
                        page_at($shift, ENTRY_COUNT - 2),
                    );
                }
            }
        };
    }
    at_level!(p1, 12);
    at_level!(p2, 21);
    at_level!(p3, 30);
    at_level!(p4, 39);
}
