//! `VmAddressRegion::protect` finds the mappings under the VMAR lock and
//! changes them after letting go of it. `zx_vmar_unmap` on another thread
//! can cut one of them in that gap; the protect then has to work on what
//! the mapping still covers, not on the pages it covered when it was found.
use super::*;

const RW: MMUFlags = MMUFlags::READ.union(MMUFlags::WRITE).union(MMUFlags::USER);

/// A four-page mapping and the `Arc` a concurrent `protect` would hold.
fn four_pages() -> (Arc<VmAddressRegion>, VirtAddr, Arc<VmMapping>) {
    let vmar = VmAddressRegion::new_root_zircon();
    let addr = vmar
        .map(None, VmObject::new_paged(4), 0, 4 * PAGE_SIZE, RW)
        .unwrap();
    let mapping = vmar.find_mapping(addr).unwrap();
    (vmar, addr, mapping)
}

#[test]
/// The whole mapping went: `cut` emptied its page flags. The page indices
/// the protect had worked out were out of range for them, and the bound
/// check in `update_range_in` was a kernel panic.
fn protecting_a_mapping_an_unmap_just_removed_does_nothing() {
    let (vmar, addr, mapping) = four_pages();
    vmar.unmap(addr, 4 * PAGE_SIZE).unwrap();
    mapping.protect(MMUFlags::READ, addr, addr + 4 * PAGE_SIZE);
    assert_eq!(mapping.size(), 0);
}

#[test]
/// The front went: what is left starts two pages later. Only those two
/// pages change, and they are the ones at their own addresses, not the two
/// the old indices would have named.
fn protecting_a_mapping_cut_at_the_front_changes_only_what_is_left() {
    let (vmar, addr, mapping) = four_pages();
    vmar.unmap(addr, 2 * PAGE_SIZE).unwrap();
    mapping.protect(
        MMUFlags::READ | MMUFlags::USER,
        addr + 3 * PAGE_SIZE,
        addr + 4 * PAGE_SIZE,
    );
    assert_eq!(mapping.get_flags(addr + 2 * PAGE_SIZE).unwrap(), RW);
    assert_eq!(
        mapping.get_flags(addr + 3 * PAGE_SIZE).unwrap(),
        MMUFlags::READ | MMUFlags::USER
    );
    // And a range that also names the pages cut away is not a panic.
    mapping.protect(MMUFlags::READ, addr, addr + 4 * PAGE_SIZE);
}
