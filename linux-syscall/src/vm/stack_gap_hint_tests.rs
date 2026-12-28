//! An `mmap` hint that reaches into the gap under the stack is not taken,
//! as Linux's `get_unmapped_area` drops it (`vm_start_gap`): the kernel
//! places the mapping itself (LTP `stack_clash`, CVE-2017-1000364).

use super::{mmap_offset, Placement, PAGE_SIZE};
use alloc::sync::Arc;
use zircon_object::vm::{VmAddressRegion, STACK_GUARD_GAP};

fn with_gap() -> (Arc<VmAddressRegion>, usize) {
    let vmar = VmAddressRegion::new_root();
    let bottom = vmar.addr() + 0x4000_0000;
    vmar.set_stack_gap(bottom);
    (vmar, bottom)
}

#[test]
fn a_hint_in_the_gap_under_the_stack_is_dropped() {
    let (vmar, bottom) = with_gap();
    let hint = |at: usize| mmap_offset(Placement::Hint, at, PAGE_SIZE, &vmar, usize::MAX);
    assert_eq!(hint(bottom - PAGE_SIZE), None, "just under the stack");
    assert_eq!(hint(bottom - STACK_GUARD_GAP), None, "the gap's first page");
    let below = bottom - STACK_GUARD_GAP - PAGE_SIZE;
    assert_eq!(hint(below), Some(below - vmar.addr()), "just under the gap");
    assert_eq!(
        mmap_offset(Placement::Hint, below, 2 * PAGE_SIZE, &vmar, usize::MAX),
        None,
        "running into it"
    );
}

#[test]
fn a_fixed_mapping_in_the_gap_is_where_it_was_asked() {
    let (vmar, bottom) = with_gap();
    for placement in [Placement::Fixed, Placement::FixedNoReplace] {
        assert_eq!(
            mmap_offset(placement, bottom - PAGE_SIZE, PAGE_SIZE, &vmar, usize::MAX),
            Some(bottom - PAGE_SIZE - vmar.addr()),
            "{:?}",
            placement
        );
    }
}
