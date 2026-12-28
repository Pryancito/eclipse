//! Top-down placement of a Linux process's `mmap`s, as Linux places them,
//! for the address spaces that ask for it.
//!
//! This kernel places an `mmap` with no address bottom-up: the first hole
//! from `mmap_min_addr` that fits (`find_free_area`). Linux places it
//! top-down, in the highest hole below `mmap_base`, just under the stack, so
//! a 64-bit program's buffers sit near `0x7f...`.
//!
//! CUDA depends on that. With unified addressing a GPU maps host memory at
//! the address the CPU sees it at: `cuMemHostRegister` hands UVM the
//! buffer's own address, and the RM must place a virtual allocation of the
//! GPU there. The low part of a GPU VA space is the RM's: the GSP's split
//! range at 4 GiB, the RM's internal range, everything the RM places itself,
//! which it places bottom-up. A buffer placed bottom-up lands among them,
//! the RM cannot put the GPU's allocation there
//! (NV_ERR_INSUFFICIENT_RESOURCES), and `cuMemHostRegister` answers
//! CUDA_ERROR_OUT_OF_MEMORY. Placed as Linux places it, it is far above.
//!
//! So an address space is switched to top-down when its process becomes a
//! CUDA program (its first `/dev/nvidia-uvm` call, which `cuInit` makes),
//! from then on and for every `mmap` that names no address. Anything else
//! keeps the placement it always had.

use super::*;
use lock::Mutex;

/// The address spaces placed top-down, by koid (never reused), with the
/// highest address a placement may end at.
static TOP_DOWN: Mutex<BTreeMap<KoID, VirtAddr>> = Mutex::new(BTreeMap::new());

/// How far below the end of the address space top-down placement starts:
/// Linux's smallest stack gap (`MIN_GAP`, 128 MiB) on top of the stack's own
/// 8 MiB, rounded up to 256 MiB.
pub const TOP_DOWN_GAP: usize = 256 << 20;

impl VmAddressRegion {
    /// Place this address space's `mmap`s that name no address top-down from
    /// [`TOP_DOWN_GAP`] below its end, as Linux does, from now on. Asking
    /// again changes nothing.
    pub fn set_mmap_top_down(&self) {
        let Some(ceiling) = self.end_addr().checked_sub(TOP_DOWN_GAP) else {
            return;
        };
        let ceiling = ceiling & !(PAGE_SIZE - 1);
        TOP_DOWN.lock().entry(self.id()).or_insert(ceiling);
    }

    /// Whether [`VmAddressRegion::set_mmap_top_down`] was asked of this one.
    pub fn mmap_top_down(&self) -> bool {
        TOP_DOWN.lock().contains_key(&self.id())
    }

    /// Forget this one: its koid is not reused, but the table should not
    /// keep every CUDA program that ever ran.
    pub(super) fn forget_top_down(&self) {
        TOP_DOWN.lock().remove(&self.id());
    }
}

/// The top-down placement of `len` bytes aligned to `align`, as an offset
/// into `vmar`, in the highest hole that ends at or below the address
/// space's ceiling and starts at or above `floor` (an offset); `None` when
/// `vmar` is not placed top-down, or no hole fits, and the bottom-up search
/// goes on as before.
pub(super) fn place(
    vmar: &VmAddressRegion,
    inner: &VmarInner,
    floor: VirtAddr,
    len: usize,
    align: usize,
    max_offset: usize,
) -> Option<usize> {
    // Only the Linux mmap path passes a floor (`mmap_min_addr`); every other
    // caller places at offset 0 upward and depends on it (the ELF loader's
    // image region, see `map_ext`), whatever the address space asked for.
    if floor == 0 {
        return None;
    }
    let ceiling = *TOP_DOWN.lock().get(&vmar.id())?;
    let base = vmar.addr;
    let align = align.max(PAGE_SIZE);
    let floor = base + floor;
    let mut top = ceiling.min(base + max_offset.min(vmar.size));
    loop {
        let cand = top.checked_sub(len)? & !(align - 1);
        if cand < floor {
            return None;
        }
        let end = cand + len;
        // The mapping that starts highest below `end`, if it reaches `cand`.
        if let Some((_, m)) = inner.mappings.range(..end).next_back() {
            if m.end_addr() > cand {
                top = m.addr();
                continue;
            }
        }
        // The gap under the stack.
        if let Some((gap, _)) = super::stack_gap::hit(inner, cand, end) {
            top = gap;
            continue;
        }
        // The lowest-starting child in the way.
        if let Some(start) = inner
            .children
            .iter()
            .filter(|ch| ch.addr() < end && ch.end_addr() > cand)
            .map(|ch| ch.addr())
            .min()
        {
            top = start;
            continue;
        }
        return Some(cand - base);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn anon(vmar: &Arc<VmAddressRegion>, len: usize) -> usize {
        vmar.map_ext_within(
            None,
            VmObject::new_paged(len / PAGE_SIZE),
            0,
            len,
            MMUFlags::RXW | MMUFlags::USER,
            MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
            false,
            false,
            false,
            0x1_0000,
            usize::MAX,
        )
        .expect("mapped")
    }

    #[test]
    fn a_top_down_address_space_places_from_its_ceiling_down() {
        let root = VmAddressRegion::new_root();
        let low = anon(&root, 16 * PAGE_SIZE);
        assert!(low < root.addr() + (1 << 32), "bottom-up before");
        root.set_mmap_top_down();
        assert!(root.mmap_top_down());
        let ceiling = (root.end_addr() - TOP_DOWN_GAP) & !(PAGE_SIZE - 1);
        let first = anon(&root, 16 << 20);
        assert_eq!(first + (16 << 20), ceiling, "the highest hole");
        let second = anon(&root, 4 * PAGE_SIZE);
        assert_eq!(second + 4 * PAGE_SIZE, first, "just below the first");
        root.unmap(first, 16 << 20).expect("unmapped");
        let third = anon(&root, 8 * PAGE_SIZE);
        assert_eq!(third + 8 * PAGE_SIZE, ceiling, "the hole the first left");
        root.forget_top_down();
        assert!(!root.mmap_top_down());
    }

    /// `place` asked directly, which is the only way to vary the floor and
    /// the alignment: the mmap path always passes `mmap_min_addr` and a page.
    fn placed(
        root: &Arc<VmAddressRegion>,
        floor: VirtAddr,
        len: usize,
        align: usize,
    ) -> Option<usize> {
        let guard = root.inner.lock();
        let inner = guard.as_ref().unwrap();
        place(root, inner, floor, len, align, usize::MAX)
    }

    fn ceiling_of(root: &Arc<VmAddressRegion>) -> VirtAddr {
        (root.end_addr() - TOP_DOWN_GAP) & !(PAGE_SIZE - 1)
    }

    /// A caller that passes no floor is not the Linux mmap path, and is
    /// placed bottom-up however the address space was asked to place: the ELF
    /// loader's image region must land at offset 0 or a non-PIE binary's
    /// absolute vaddrs move and every process of it faults. A CUDA program is
    /// still an ELF.
    #[test]
    fn a_caller_with_no_floor_is_never_placed_top_down() {
        let root = VmAddressRegion::new_root();
        root.set_mmap_top_down();
        assert_eq!(
            placed(&root, 0, 16 * PAGE_SIZE, PAGE_SIZE),
            None,
            "a floorless placement was moved to the top of the space",
        );
        // With a floor the same request IS placed, so the `None` above is the
        // floor and not something else about the request.
        assert!(placed(&root, 0x1_0000, 16 * PAGE_SIZE, PAGE_SIZE).is_some());
        root.forget_top_down();
    }

    /// The alignment a caller asks for is honoured, and a page is the least
    /// of it: `zx_vmar_allocate` takes the alignment from user space and may
    /// ask for one byte, and an address rounded to one byte is an address no
    /// page table can map.
    #[test]
    fn a_placement_is_aligned_to_what_was_asked_and_never_less_than_a_page() {
        let root = VmAddressRegion::new_root();
        root.set_mmap_top_down();
        let two_mib = 2 << 20;
        let at = placed(&root, 0x1_0000, 16 * PAGE_SIZE, two_mib).expect("placed");
        assert_eq!(
            (root.addr() + at) % two_mib,
            0,
            "a 2 MiB-aligned request landed at {:#x}",
            root.addr() + at,
        );
        let byte = placed(&root, 0x1_0000, 16 * PAGE_SIZE, 1).expect("placed");
        assert_eq!(
            (root.addr() + byte) % PAGE_SIZE,
            0,
            "an alignment of one byte placed {:#x}",
            root.addr() + byte,
        );
        root.forget_top_down();
    }

    /// The floor is a floor, not a wall: a hole that starts exactly on it is
    /// a hole that fits. One `<=` and the last page of the address space
    /// below the ceiling stops being usable, which for a program whose
    /// mappings reach that far means falling back to bottom-up placement --
    /// the very thing the top-down space was asked for.
    #[test]
    fn a_hole_that_starts_exactly_on_the_floor_fits() {
        let root = VmAddressRegion::new_root();
        root.set_mmap_top_down();
        let ceiling = ceiling_of(&root);
        // Exactly the span from the floor to the ceiling.
        let floor = 0x1_0000;
        let len = ceiling - (root.addr() + floor);
        assert_eq!(
            placed(&root, floor, len, PAGE_SIZE),
            Some(floor),
            "the hole from the floor to the ceiling did not fit",
        );
        // And one page more does not fit, so the fit above is the floor and
        // not an unbounded search.
        assert_eq!(placed(&root, floor, len + PAGE_SIZE, PAGE_SIZE), None);
        root.forget_top_down();
    }

    /// A mapping that ends exactly where the candidate starts is not in the
    /// way. The search walks down past everything that overlaps, so one `>=`
    /// here steps over a hole that was free -- and the next hole down may be
    /// a long way down.
    #[test]
    fn a_mapping_that_ends_where_the_candidate_starts_is_not_in_the_way() {
        let root = VmAddressRegion::new_root();
        root.set_mmap_top_down();
        let ceiling = ceiling_of(&root);
        let len = 16 * PAGE_SIZE;
        let want = ceiling - len;
        // A mapping whose last byte is the one below `want`.
        root.map_at(
            want - PAGE_SIZE - root.addr(),
            VmObject::new_paged(1),
            0,
            PAGE_SIZE,
            MMUFlags::READ,
        )
        .expect("mapped below");
        assert_eq!(
            placed(&root, 0x1_0000, len, PAGE_SIZE).map(|off| root.addr() + off),
            Some(want),
            "a mapping that only touches the candidate pushed the search down",
        );
        root.forget_top_down();
    }

    /// And the same for a child VMAR: one that ends exactly where the
    /// candidate starts is not over it. The two halves of the child filter
    /// are strict for the same reason the mapping test above gives.
    #[test]
    fn a_child_that_ends_where_the_candidate_starts_is_not_in_the_way() {
        let root = VmAddressRegion::new_root();
        root.set_mmap_top_down();
        let ceiling = ceiling_of(&root);
        let len = 16 * PAGE_SIZE;
        let want = ceiling - len;
        let _child = root
            .allocate_at(
                want - 4 * PAGE_SIZE - root.addr(),
                4 * PAGE_SIZE,
                VmarFlags::CAN_MAP_RXW,
                PAGE_SIZE,
            )
            .expect("child below");
        assert_eq!(
            placed(&root, 0x1_0000, len, PAGE_SIZE).map(|off| root.addr() + off),
            Some(want),
            "a child that only touches the candidate pushed the search down",
        );
        root.forget_top_down();
    }

    /// With more than one child VMAR over the candidate window, the search
    /// drops below the LOWEST of them: dropping below the highest one leaves
    /// the window still overlapping the other, and the placement that comes
    /// out of the loop overlaps a sub-region of the address space.
    #[test]
    fn the_search_drops_below_the_lowest_child_in_the_way() {
        let root = VmAddressRegion::new_root();
        root.set_mmap_top_down();
        let ceiling = ceiling_of(&root);
        let len = 16 * PAGE_SIZE;
        // Two touching children, together covering the highest window and
        // the pages below it.
        let lower = ceiling - 2 * len;
        let upper = ceiling - len;
        let a = root
            .allocate_at(lower - root.addr(), len, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .expect("lower child");
        let b = root
            .allocate_at(upper - root.addr(), len, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .expect("upper child");

        let at = root.addr() + placed(&root, 0x1_0000, len, PAGE_SIZE).expect("placed");
        assert_eq!(
            at + len,
            lower,
            "the placement at {:#x} is not below both children",
            at,
        );
        assert!(
            at + len <= a.addr() && at + len <= b.addr(),
            "the placement overlaps a child VMAR",
        );
        root.forget_top_down();
    }

    #[test]
    fn asking_again_keeps_the_first_ceiling() {
        let root = VmAddressRegion::new_root();
        root.set_mmap_top_down();
        root.set_mmap_top_down();
        assert_eq!(
            TOP_DOWN
                .lock()
                .get(&root.id())
                .copied()
                .map(|c| c % PAGE_SIZE),
            Some(0)
        );
        root.forget_top_down();
    }
}
