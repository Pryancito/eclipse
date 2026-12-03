//! A hosted (`aspace-separate`) root VMAR owns a window of the one host
//! address space, and every page any root maps lands in one shared table
//! keyed by address. A window handed back while a mapping of it still lives
//! goes to the next root, and that mapping's eventual unmap takes the new
//! owner's pages with it. CI caught it as
//! `shrinking_leaves_the_pages_it_kept_mapped` losing the PTE of its first
//! page, now and then, on an unrelated change.
use super::*;

#[test]
/// A mapping that outlives its root keeps the root's window out of reuse,
/// so its late unmap cannot reach a page of whoever comes next.
fn a_mapping_that_outlives_its_root_cannot_unmap_the_next_owner() {
    let old = VmAddressRegion::new_root();
    let old_base = old.addr();
    let vmo = VmObject::new_paged(1);
    old.map_at(0, vmo, 0, PAGE_SIZE, MMUFlags::READ).unwrap();
    old.handle_page_fault(old_base, MMUFlags::READ).unwrap();
    let late = old.find_mapping(old_base).unwrap();
    drop(old);

    let new = VmAddressRegion::new_root();
    assert_ne!(
        new.addr(),
        old_base,
        "a window was reused while a mapping of it was still alive"
    );
    let vmo = VmObject::new_paged(1);
    new.map_at(0, vmo, 0, PAGE_SIZE, MMUFlags::READ).unwrap();
    new.handle_page_fault(new.addr(), MMUFlags::READ).unwrap();
    let kept = new.find_mapping(new.addr()).unwrap();
    drop(late);
    assert!(
        kept.query_vaddr(new.addr()).is_ok(),
        "the old root's mapping unmapped the new root's page"
    );
}

#[test]
/// Dropping a root tears its mappings down before anything else can take
/// its window: no page of it is left in the shared table afterwards.
fn dropping_a_root_unmaps_its_pages_before_the_window_is_free() {
    let root = VmAddressRegion::new_root();
    let base = root.addr();
    let vmo = VmObject::new_paged(1);
    root.map_at(0, vmo, 0, PAGE_SIZE, MMUFlags::READ).unwrap();
    root.handle_page_fault(base, MMUFlags::READ).unwrap();
    let table = root.page_table.clone();
    drop(root);
    assert!(
        table.lock().query(base).is_err(),
        "a dropped root left a page mapped in its window"
    );
}
