//! A write-combining huge leaf, walked with the real x86-64 entry.
//!
//! x86 keeps a 2 MiB or 1 GiB leaf's PAT bit at bit 12, inside the address
//! mask, so `X86PTE::addr()` of such a leaf reads 4 KiB past its frame. The
//! walker aligns a huge leaf's address down to its size before using it;
//! these tests pin that down in `query`, `split_huge_page` and `unmap`, which
//! the test entry of `walker_tests` (no PAT bit) cannot reach. Found by Kani
//! (`utils::pte::kani_proofs`).

use super::*;
use crate::mem::PhysFrame;
use crate::utils::pte::x86_64::{self, X86PTE};
use crate::utils::test_frames;
use alloc::vec;

const K: usize = PageSize::Size4K as usize;
const M: usize = PageSize::Size2M as usize;

type Pt = PageTableImpl<PageTableLevel4, X86PTE>;

/// Read-write user memory, write-combining (cache policy 3).
fn wc() -> MMUFlags {
    MMUFlags::from_bits_truncate((MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER).bits() | 3)
}

/// A table with one write-combining 2 MiB leaf at `vaddr` on `base`, built
/// while PAT entry 7 is write-combining, so the leaf really has bit 12 set.
fn a_wc_huge_leaf(vaddr: VirtAddr, base: PhysAddr) -> Pt {
    test_frames::install();
    let mut pt = Pt::new();
    x86_64::set_pat_wc_ready(true);
    pt.map(Page::new_aligned(vaddr, PageSize::Size2M), base, wc())
        .unwrap();
    x86_64::set_pat_wc_ready(false);
    let (entry, _) = pt.get_entry_mut(vaddr).unwrap();
    assert_eq!(entry.addr(), base + K, "the leaf lost its PAT bit");
    pt
}

#[test]
fn query_of_a_wc_huge_leaf_names_its_own_frame() {
    let _g = crate::utils::pte::tests::PAT_WC.lock();
    let vaddr = 0x2f00_0000_0000;
    let base = 18 * M;
    let pt = a_wc_huge_leaf(vaddr, base);
    for off in [0, 0x11, K, M - 1] {
        let (paddr, _, size) = pt.query(vaddr + off).unwrap();
        assert_eq!(size, PageSize::Size2M);
        assert_eq!(paddr, base + off, "offset {:#x}", off);
    }
}

#[test]
fn splitting_a_wc_huge_leaf_keeps_every_child_on_its_frame() {
    let _g = crate::utils::pte::tests::PAT_WC.lock();
    let vaddr = 0x3000_0000_0000;
    let base = 20 * M;
    let mut pt = a_wc_huge_leaf(vaddr, base);
    let mut frames = vec![];
    pt.split_huge_page(vaddr, || {
        let f = PhysFrame::new_zero()?;
        let paddr = f.paddr();
        frames.push(f);
        Some(paddr)
    })
    .unwrap();
    // The first and the last child: the last one is where an unaligned base
    // spilled into the next 2 MiB, which belongs to someone else.
    for i in [0usize, 1, 511] {
        let (paddr, _, size) = pt.query(vaddr + i * K).unwrap();
        assert_eq!(size, PageSize::Size4K);
        assert_eq!(paddr, base + i * K, "child {}", i);
    }
}

#[test]
fn clear_dirty_on_a_wc_4k_leaf_does_not_confuse_pat_with_huge_page() {
    let _g = crate::utils::pte::tests::PAT_WC.lock();
    test_frames::install();
    let vaddr = 0x3200_0000_0000;
    let base = 24 * M;
    let mut pt = Pt::new();
    x86_64::set_pat_wc_ready(true);
    pt.map(Page::new_aligned(vaddr, PageSize::Size4K), base, wc())
        .unwrap();
    x86_64::set_pat_wc_ready(false);

    let (entry, size) = pt.get_entry_mut(vaddr).unwrap();
    assert_eq!(size, PageSize::Size4K);
    assert_ne!(entry.raw() & (1 << 7), 0, "4 KiB PAT bit was not set");
    entry.set_dirty();
    assert_eq!(entry.dirty(), Some(true));
    assert!(entry.clear_dirty());
    assert_eq!(entry.dirty(), Some(false));
    assert_ne!(entry.raw() & (1 << 7), 0, "clearing D must preserve PAT");
}

#[test]
fn unmap_of_a_wc_huge_leaf_hands_back_its_own_frame() {
    let _g = crate::utils::pte::tests::PAT_WC.lock();
    let vaddr = 0x3100_0000_0000;
    let base = 22 * M;
    let mut pt = a_wc_huge_leaf(vaddr, base);
    assert_eq!(
        pt.unmap_no_shootdown(vaddr).unwrap(),
        (base, PageSize::Size2M)
    );
    assert!(matches!(pt.query(vaddr), Err(PagingError::NotMapped)));
}
