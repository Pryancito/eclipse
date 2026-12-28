//! No mapping the kernel places goes into the gap under the stack (LTP
//! `stack_clash`, CVE-2017-1000364); a fixed one still does.

use super::*;

const FLOOR: usize = 0x1_0000;
const MIB: usize = 1 << 20;

/// A Linux-like address space with a 16-page "stack" whose top is `top`
/// (an offset), its gap set, and everything from `FLOOR` up to `free` bytes
/// below the stack taken by a sub-region. Returns the stack's bottom.
fn space(top: usize, free: usize) -> (Arc<VmAddressRegion>, VirtAddr) {
    let root = VmAddressRegion::new_root();
    let stack = top - 16 * PAGE_SIZE;
    map(&root, Some(stack), 16 * PAGE_SIZE).expect("stack");
    let bottom = root.addr() + stack;
    root.set_stack_gap(bottom);
    let filled = stack - free - FLOOR;
    root.allocate(Some(FLOOR), filled, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
        .expect("filler");
    (root, bottom)
}

fn map(vmar: &Arc<VmAddressRegion>, at: Option<usize>, len: usize) -> ZxResult<usize> {
    vmar.map_ext_within(
        at,
        VmObject::new_paged(len / PAGE_SIZE),
        0,
        len,
        MMUFlags::RXW | MMUFlags::USER,
        MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
        false,
        false,
        false,
        FLOOR,
        usize::MAX,
    )
}

fn bottom_up_top(root: &Arc<VmAddressRegion>) -> usize {
    root.end_addr() - root.addr()
}

#[test]
fn the_gap_is_the_256_pages_under_the_stack() {
    let (root, bottom) = space(bottom_up_top(&VmAddressRegion::new_root()), 3 * MIB);
    assert_eq!(STACK_GUARD_GAP, MIB);
    assert_eq!(root.stack_gap(), Some((bottom - MIB, bottom)));
    assert!(root.in_stack_gap(bottom - PAGE_SIZE, PAGE_SIZE));
    assert!(
        root.in_stack_gap(bottom - MIB - PAGE_SIZE, 2 * PAGE_SIZE),
        "reaches in"
    );
    assert!(
        !root.in_stack_gap(bottom - MIB - PAGE_SIZE, PAGE_SIZE),
        "ends at it"
    );
    assert!(!root.in_stack_gap(bottom, PAGE_SIZE), "the stack itself");
}

/// The space below is full but for 3 MiB under the stack: the search may use
/// the 2 MiB under the gap and nothing more, where it used to put the mapping
/// right under the stack.
#[test]
fn a_bottom_up_search_steps_over_the_gap() {
    let (root, bottom) = space(bottom_up_top(&VmAddressRegion::new_root()), 3 * MIB);
    assert_eq!(
        map(&root, None, 5 * MIB / 2),
        Err(ZxError::NO_MEMORY),
        "only 2 MiB fit"
    );
    let at = map(&root, None, 2 * MIB).expect("under the gap");
    assert_eq!(at + 2 * MIB, bottom - MIB, "ends where the gap starts");
    assert_eq!(
        map(&root, None, PAGE_SIZE),
        Err(ZxError::NO_MEMORY),
        "only the gap is left"
    );
}

/// `MAP_FIXED` is not the kernel's choice: it goes into the gap, as in Linux.
#[test]
fn a_fixed_mapping_still_goes_into_the_gap() {
    let (root, bottom) = space(bottom_up_top(&VmAddressRegion::new_root()), 3 * MIB);
    let at = bottom - PAGE_SIZE - root.addr();
    assert_eq!(map(&root, Some(at), PAGE_SIZE), Ok(bottom - PAGE_SIZE));
}

/// A top-down address space (a CUDA program) steps down over it too.
#[test]
fn a_top_down_search_steps_over_the_gap() {
    let probe = VmAddressRegion::new_root();
    let ceiling = (probe.end_addr() - top_down::TOP_DOWN_GAP) & !(PAGE_SIZE - 1);
    let (root, bottom) = space(ceiling - probe.addr(), 64 * MIB);
    root.set_mmap_top_down();
    let at = map(&root, None, 4 * PAGE_SIZE).expect("placed");
    assert_eq!(
        at + 4 * PAGE_SIZE,
        bottom - MIB,
        "the highest hole under the gap"
    );
    root.forget_top_down();
}

/// A forked address space has its parent's stack, so its gap too.
#[test]
fn a_fork_keeps_the_gap() {
    let (parent, bottom) = space(bottom_up_top(&VmAddressRegion::new_root()), 3 * MIB);
    let child = VmAddressRegion::new_root();
    child.fork_from(&parent, false).unwrap();
    assert_eq!(child.stack_gap(), Some((bottom - MIB, bottom)));
}

/// An address space whose loader named no stack keeps every hole.
#[test]
fn no_stack_no_gap() {
    let root = VmAddressRegion::new_root();
    assert_eq!(root.stack_gap(), None);
    assert!(!root.in_stack_gap(root.addr() + FLOOR, PAGE_SIZE));
}
