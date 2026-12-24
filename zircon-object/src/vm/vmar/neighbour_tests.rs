//! Neighbours that only touch a range, and a lookup that lands on the very
//! first byte of a region: the places where a VMAR decides whether
//! something is IN what it was asked about. The tests that cover these
//! paths all work well inside the ranges they use, where including a
//! neighbour and leaving it out give the same answer.
//!
//! In a file of its own because `vmar.rs` sits at its size ceiling.
use super::*;

fn rw() -> MMUFlags {
    MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER
}

/// A root with a child region of `child_pages` at page 0 and a mapping of
/// `map_pages` right above it: `(root, child, base)`.
fn a_region_and_a_mapping_above_it(
    child_pages: usize,
    map_pages: usize,
) -> (Arc<VmAddressRegion>, Arc<VmAddressRegion>, VirtAddr) {
    let root = VmAddressRegion::new_root();
    let child = root
        .allocate_at(
            0,
            child_pages * PAGE_SIZE,
            VmarFlags::CAN_MAP_RXW,
            PAGE_SIZE,
        )
        .expect("child VMAR");
    let vmo = VmObject::new_paged(map_pages);
    root.map_at(child_pages * PAGE_SIZE, vmo, 0, map_pages * PAGE_SIZE, rw())
        .expect("mapping above the child");
    let base = root.addr();
    (root, child, base)
}

/// `protect` answers for the whole range or for none of it, and what covers
/// the range is what OVERLAPS it. A child region that merely ends where the
/// range begins covers none of it -- it is not a hole in the range either,
/// and counting it as cover means subtracting an address above the range
/// from one below it.
#[test]
fn a_region_that_ends_where_the_range_begins_covers_none_of_it() {
    let (root, _child, base) = a_region_and_a_mapping_above_it(2, 2);
    let page = |n: usize| base + n * PAGE_SIZE;
    // The range is exactly the mapping, which starts where the child ends.
    assert_eq!(
        root.protect(page(2), 2 * PAGE_SIZE, MMUFlags::READ | MMUFlags::USER),
        Ok(())
    );
    // And one page of it, still above the child.
    assert_eq!(
        root.protect(page(3), PAGE_SIZE, MMUFlags::READ | MMUFlags::USER),
        Ok(())
    );
    // A range that really does run off the end of the mapping is not
    // covered, and the child below covers nothing of it either.
    assert_eq!(
        root.protect(page(2), 3 * PAGE_SIZE, MMUFlags::READ | MMUFlags::USER),
        Err(ZxError::NOT_FOUND)
    );
}

/// A fault on the FIRST byte of a child region belongs to that child: a
/// region contains its own base address. (Its end address is the next
/// region's first byte and is not its, which the fall-through below covers
/// either way.)
#[test]
fn a_fault_on_the_first_byte_of_a_child_region_is_the_childs_to_resolve() {
    let root = VmAddressRegion::new_root();
    let child = root
        .allocate_at(
            2 * PAGE_SIZE,
            2 * PAGE_SIZE,
            VmarFlags::CAN_MAP_RXW,
            PAGE_SIZE,
        )
        .expect("child VMAR");
    let vmo = VmObject::new_paged(2);
    child
        .map_at(0, vmo, 0, 2 * PAGE_SIZE, rw())
        .expect("mapping inside the child");
    let child_base = child.addr();
    // Nothing of the root's own is mapped there, so the only way this
    // fault resolves is through the child that owns the address.
    assert_eq!(
        root.handle_page_fault(child_base, MMUFlags::READ),
        Ok(()),
        "a fault on the first byte of a child region found nothing"
    );
    assert_eq!(
        root.handle_page_fault(child_base + PAGE_SIZE, MMUFlags::READ),
        Ok(())
    );
    // Below the child there is nothing at all.
    assert_eq!(
        root.handle_page_fault(child_base - PAGE_SIZE, MMUFlags::READ),
        Err(ZxError::NOT_FOUND)
    );
}

/// An object that something has MAPPED cannot have its cache policy
/// changed: those pages are in an address space already, mapped as the
/// policy they had. A dead mapping is not a mapping -- the list is swept
/// of those first -- so this needs a live one, which is why the object's
/// own tests could not see it.
#[test]
fn an_object_with_a_live_mapping_refuses_a_cache_policy() {
    let root = VmAddressRegion::new_root();
    let vmo = VmObject::new_paged(2);
    root.map_at(0, vmo.clone(), 0, 2 * PAGE_SIZE, rw())
        .expect("mapping");
    assert_eq!(
        vmo.set_cache_policy(CachePolicy::Uncached),
        Err(ZxError::BAD_STATE),
        "an object in an address space had its cache policy changed"
    );
    // Unmapped, it is nobody's to object: the same call goes through.
    root.unmap(root.addr(), 2 * PAGE_SIZE).unwrap();
    assert_eq!(vmo.set_cache_policy(CachePolicy::Uncached), Ok(()));
}

/// The vdso base is the mapping that is BOTH named for the vdso and placed
/// at the vdso's code page: the image is mapped more than once (the loader
/// maps its header separately), and the aux vector wants the one the code
/// is at.
#[test]
fn the_vdso_base_is_the_mapping_that_is_both_the_vdso_and_its_code_page() {
    let root = VmAddressRegion::new_root();
    let vdso = VmObject::new_paged(16);
    vdso.set_name("vdso/full");
    let other = VmObject::new_paged(16);
    other.set_name("not-the-vdso");
    // The vdso image, but not at the code page.
    root.map_at(0, vdso.clone(), 0, PAGE_SIZE, rw()).unwrap();
    // The code page, but not of the vdso.
    root.map_at(PAGE_SIZE, other, 0x7000, PAGE_SIZE, rw())
        .unwrap();
    assert_eq!(
        root.vdso_base_addr(),
        None,
        "half of what names the vdso base was taken for the whole of it"
    );
    // Both at once.
    root.map_at(2 * PAGE_SIZE, vdso, 0x7000, PAGE_SIZE, rw())
        .unwrap();
    assert_eq!(root.vdso_base_addr(), Some(root.addr() + 2 * PAGE_SIZE));
}

/// `unmap` takes out the mappings that OVERLAP the range. The one that
/// ends exactly where the range begins is not one of them: unmapping a
/// range must not take its neighbour below with it, and the keys of the
/// mappings it does take are removed from the tree before being put back,
/// so a neighbour on that list is a mapping that never comes back.
#[test]
fn unmapping_a_range_leaves_the_mapping_that_ends_where_it_begins() {
    let root = VmAddressRegion::new_root();
    root.map_at(0, VmObject::new_paged(1), 0, PAGE_SIZE, rw())
        .unwrap();
    root.map_at(PAGE_SIZE, VmObject::new_paged(1), 0, PAGE_SIZE, rw())
        .unwrap();
    let base = root.addr();
    root.unmap(base + PAGE_SIZE, PAGE_SIZE).unwrap();
    assert_eq!(
        root.handle_page_fault(base, MMUFlags::READ),
        Ok(()),
        "the neighbour below the range went with it"
    );
    assert_eq!(
        root.handle_page_fault(base + PAGE_SIZE, MMUFlags::READ),
        Err(ZxError::NOT_FOUND)
    );
}
