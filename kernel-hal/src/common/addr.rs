//! Definition of phyical, virtual addresses and helper functions.

use crate::PAGE_SIZE;

/// Physical address.
pub type PhysAddr = usize;

/// Virtual address.
pub type VirtAddr = usize;

/// Device address.
pub type DevVAddr = usize;

pub const fn align_down(addr: usize) -> usize {
    addr & !(PAGE_SIZE - 1)
}

pub const fn align_up(addr: usize) -> usize {
    (addr + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)
}

/// The whole pages covering `[start, end)`: the first page's base and the
/// length up to the end of the last page.
///
/// Not `(align_down(start), align_up(end - start))`, which is how the boot
/// page tables used to size each kernel section: from a `start` that is not
/// page-aligned, the length counted from the rounded-down base comes out one
/// page short whenever `start`'s offset into its page plus the rounded length
/// passes a page boundary, leaving the section's last bytes unmapped.
pub const fn page_span(start: usize, end: usize) -> (usize, usize) {
    let base = align_down(start);
    (base, align_up(end) - base)
}

pub const fn is_aligned(addr: usize) -> bool {
    page_offset(addr) == 0
}

pub const fn page_count(size: usize) -> usize {
    align_up(size) / PAGE_SIZE
}

pub const fn page_offset(addr: usize) -> usize {
    addr & (PAGE_SIZE - 1)
}

/// `regions` with `cut` taken out, at page granularity: what is left of a
/// region on either side of the cut is shrunk to whole pages that do not
/// touch it, and nothing empty is kept.
///
/// `regions` are expected page-aligned (free memory always is by the time it
/// gets here); `cut` need not be -- a device tree, an initrd or a firmware
/// reservation ends wherever it ends, and the page it ends in is not free.
pub fn subtract_range(
    regions: alloc::vec::Vec<core::ops::Range<PhysAddr>>,
    cut: &core::ops::Range<PhysAddr>,
) -> alloc::vec::Vec<core::ops::Range<PhysAddr>> {
    let mut out = alloc::vec::Vec::with_capacity(regions.len() + 1);
    for r in regions {
        if cut.start >= cut.end || cut.end <= r.start || r.end <= cut.start {
            out.push(r);
            continue;
        }
        let left = r.start..align_down(cut.start).max(r.start);
        // Round the cut's end up only when it ends inside the region: a cut
        // running to the top of the address space would overflow `align_up`.
        let right = if cut.end < r.end {
            align_up(cut.end).min(r.end)..r.end
        } else {
            r.end..r.end
        };
        for piece in [left, right] {
            if piece.start < piece.end {
                out.push(piece);
            }
        }
    }
    out
}

#[cfg(test)]
mod subtract_tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn a_cut_inside_a_region_splits_it_on_page_bounds() {
        let r = subtract_range(vec![0x8000_0000..0x9000_0000], &(0x8100_0800..0x8200_0001));
        assert_eq!(r, vec![0x8000_0000..0x8100_0000, 0x8200_1000..0x9000_0000]);
    }

    #[test]
    fn a_cut_to_the_top_of_the_address_space_leaves_only_the_left_piece() {
        let r = subtract_range(vec![0x8000_0000..0x9000_0000], &(0x8800_0000..usize::MAX));
        assert_eq!(r, vec![0x8000_0000..0x8800_0000]);
    }

    #[test]
    fn cuts_at_the_edges_and_outside() {
        let regions = vec![0x1000..0x5000, 0x8000..0x9000];
        assert_eq!(subtract_range(regions.clone(), &(0..0x1000)), regions);
        assert_eq!(subtract_range(regions.clone(), &(0x5000..0x8000)), regions);
        assert_eq!(
            subtract_range(regions.clone(), &(0..0x2000)),
            vec![0x2000..0x5000, 0x8000..0x9000]
        );
        assert_eq!(
            subtract_range(regions.clone(), &(0x4fff..0x8001)),
            vec![0x1000..0x4000]
        );
        // An empty cut is no cut.
        assert_eq!(subtract_range(regions.clone(), &(0x3000..0x3000)), regions);
    }

    #[test]
    fn a_cut_covering_a_whole_region_removes_it() {
        assert_eq!(
            subtract_range(vec![0x1000..0x3000], &(0x800..0x3800)),
            vec![]
        );
        // Both ends inside one page of the region: that page goes, nothing empty stays.
        assert_eq!(
            subtract_range(vec![0x1000..0x2000], &(0x1100..0x1200)),
            vec![]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The whole module is built on a 4 KiB page; lock that assumption down so
    // the rest of the expectations below stay meaningful.
    #[test]
    fn page_size_is_4k() {
        assert_eq!(PAGE_SIZE, 4096);
        // PAGE_SIZE must be a power of two for the bit-mask tricks to work.
        assert!(PAGE_SIZE.is_power_of_two());
    }

    #[test]
    fn align_down_basic() {
        assert_eq!(align_down(0), 0);
        assert_eq!(align_down(1), 0);
        assert_eq!(align_down(PAGE_SIZE - 1), 0);
        assert_eq!(align_down(PAGE_SIZE), PAGE_SIZE);
        assert_eq!(align_down(PAGE_SIZE + 1), PAGE_SIZE);
        assert_eq!(align_down(0x1234), 0x1000);
        assert_eq!(align_down(0x2fff), 0x2000);
    }

    #[test]
    fn align_down_is_idempotent() {
        for &a in &[0usize, 1, 0x999, 0x1000, 0x1abc, 0x10_0000 + 7] {
            let once = align_down(a);
            assert_eq!(once, align_down(once));
            assert!(is_aligned(once));
            // Never rounds up.
            assert!(once <= a);
            // Stays within one page below the input.
            assert!(a - once < PAGE_SIZE);
        }
    }

    #[test]
    fn align_up_basic() {
        assert_eq!(align_up(0), 0);
        assert_eq!(align_up(1), PAGE_SIZE);
        assert_eq!(align_up(PAGE_SIZE - 1), PAGE_SIZE);
        assert_eq!(align_up(PAGE_SIZE), PAGE_SIZE);
        assert_eq!(align_up(PAGE_SIZE + 1), 2 * PAGE_SIZE);
        assert_eq!(align_up(0x1234), 0x2000);
        assert_eq!(align_up(0x2000), 0x2000);
    }

    #[test]
    fn align_up_is_idempotent_and_never_rounds_down() {
        for &a in &[0usize, 1, 0x999, 0x1000, 0x1abc, 0x10_0000 + 7] {
            let once = align_up(a);
            assert_eq!(once, align_up(once));
            assert!(is_aligned(once));
            assert!(once >= a);
            assert!(once - a < PAGE_SIZE);
        }
    }

    #[test]
    fn align_up_down_relationship() {
        // For an already-aligned address the two agree; otherwise they bracket
        // the address exactly one page apart.
        for &a in &[0x1000usize, 0x2000, 0x10_0000] {
            assert_eq!(align_down(a), align_up(a));
        }
        for &a in &[1usize, 0x999, 0x1001, 0x2abc] {
            assert_eq!(align_up(a) - align_down(a), PAGE_SIZE);
        }
    }

    #[test]
    fn is_aligned_basic() {
        assert!(is_aligned(0));
        assert!(is_aligned(PAGE_SIZE));
        assert!(is_aligned(4 * PAGE_SIZE));
        assert!(!is_aligned(1));
        assert!(!is_aligned(PAGE_SIZE - 1));
        assert!(!is_aligned(PAGE_SIZE + 1));
        assert!(!is_aligned(0x1234));
    }

    #[test]
    fn page_offset_basic() {
        assert_eq!(page_offset(0), 0);
        assert_eq!(page_offset(1), 1);
        assert_eq!(page_offset(PAGE_SIZE), 0);
        assert_eq!(page_offset(PAGE_SIZE + 7), 7);
        assert_eq!(page_offset(0x1234), 0x234);
        // offset + aligned base reconstructs the original address.
        for &a in &[0usize, 1, 0x1234, 0x2fff, 0x10_0007] {
            assert_eq!(align_down(a) + page_offset(a), a);
        }
    }

    #[test]
    fn page_count_basic() {
        assert_eq!(page_count(0), 0);
        assert_eq!(page_count(1), 1);
        assert_eq!(page_count(PAGE_SIZE), 1);
        assert_eq!(page_count(PAGE_SIZE + 1), 2);
        assert_eq!(page_count(2 * PAGE_SIZE), 2);
        assert_eq!(page_count(2 * PAGE_SIZE - 1), 2);
        assert_eq!(page_count(10 * PAGE_SIZE), 10);
    }

    #[test]
    fn page_count_matches_align_up() {
        for &size in &[0usize, 1, 0x999, 0x1000, 0x1001, 0x12_3456] {
            assert_eq!(page_count(size) * PAGE_SIZE, align_up(size));
        }
    }
}

#[cfg(test)]
mod page_span_tests {
    use super::{page_span, PAGE_SIZE};

    #[test]
    fn an_aligned_range_is_itself() {
        assert_eq!(page_span(0x1000, 0x3000), (0x1000, 0x2000));
        assert_eq!(page_span(0x1000, 0x1000), (0x1000, 0));
    }

    #[test]
    fn an_unaligned_start_still_reaches_the_page_holding_the_end() {
        // 0x1800..0x2900: pages 0x1000 and 0x2000. `align_up(end - start)`
        // is 0x2000 too here, but 0x1f00..0x3100 shows the difference:
        // 0x1200 rounds up to 0x2000 and stops at 0x3000, short of 0x30ff.
        assert_eq!(page_span(0x1800, 0x2900), (0x1000, 0x2000));
        let (base, len) = page_span(0x1f00, 0x3100);
        assert_eq!((base, len), (0x1000, 0x3000));
        assert!(base + len >= 0x3100);
    }

    #[test]
    fn the_span_always_covers_the_range_in_whole_pages() {
        for start in (0..3 * PAGE_SIZE).step_by(0x100) {
            for end in (start..start + 3 * PAGE_SIZE).step_by(0x180) {
                let (base, len) = page_span(start, end);
                assert_eq!(base % PAGE_SIZE, 0);
                assert_eq!(len % PAGE_SIZE, 0);
                assert!(
                    base <= start && base + len >= end,
                    "{:#x}..{:#x}",
                    start,
                    end
                );
                assert!(
                    base + len < end + PAGE_SIZE,
                    "{:#x}..{:#x} over-covers",
                    start,
                    end
                );
            }
        }
    }
}
