//! `read_memory`/`write_memory`: an unmapped address and the vDSO; and the
//! lookups that walk the region tree, on a region destroyed under them.

use super::*;

#[test]
fn an_unmapped_address_is_not_found_and_the_vdso_is_not_written() {
    let root = VmAddressRegion::new_root();
    let mut buf = [0u8; 8];
    assert_eq!(
        root.read_memory(root.addr(), &mut buf),
        Err(ZxError::NOT_FOUND)
    );
    assert_eq!(
        root.write_memory(root.addr(), &buf),
        Err(ZxError::NOT_FOUND)
    );

    let vdso = VmObject::new_paged(1);
    crate::task::register_vdso_vmo(vdso.id());
    let at = root
        .map(
            None,
            vdso.clone(),
            0,
            PAGE_SIZE,
            MMUFlags::READ | MMUFlags::EXECUTE,
        )
        .unwrap();
    assert_eq!(root.write_memory(at, &buf), Err(ZxError::ACCESS_DENIED));
    assert_eq!(root.read_memory(at, &mut buf), Ok(8));

    let plain = VmObject::new_paged(1);
    let at = root
        .map(None, plain, 0, PAGE_SIZE, MMUFlags::READ | MMUFlags::WRITE)
        .unwrap();
    assert_eq!(root.write_memory(at, &[1, 2, 3]), Ok(3));
}

/// `handle_page_fault` clones the child region that covers the address and
/// drops the parent's lock before recursing into it, so a `munmap` or
/// `zx_vmar_destroy` of that child can empty it in between. Every lookup
/// that walks into a child did `guard.as_ref().unwrap()` on it and panicked
/// the kernel on a dead one; a dead region maps nothing, and answers so.
#[test]
fn a_destroyed_region_answers_lookups_as_an_empty_one() {
    let root = VmAddressRegion::new_root();
    let child = root
        .allocate(None, 4 * PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
        .unwrap();
    let rw = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
    let at = child
        .map(Some(0), VmObject::new_paged(1), 0, PAGE_SIZE, rw)
        .unwrap();
    child.handle_page_fault(at, MMUFlags::READ).unwrap();
    // What the fault path holds once the parent's lock is gone.
    let held = child.clone();
    child.destroy().unwrap();
    assert!(held.is_dead());

    assert_eq!(
        held.handle_page_fault(at, MMUFlags::READ),
        Err(ZxError::NOT_FOUND)
    );
    assert!(held.find_mapping(at).is_none());
    assert!(held.get_vaddr_flags(at).is_err());
    assert!(held.get_mapping_flags(at).is_err());
    assert_eq!(held.vdso_base_addr(), None);
    held.dump_near(at, PAGE_SIZE);
    let mut buf = [0u8; 8];
    assert_eq!(held.read_memory(at, &mut buf), Err(ZxError::NOT_FOUND));
    // The parent no longer has it either: the fault is an ordinary bad access.
    assert_eq!(
        root.handle_page_fault(at, MMUFlags::READ),
        Err(ZxError::NOT_FOUND)
    );
}

/// A write into a page shared with a fork (`/proc/pid/mem`, ptrace) copies
/// it and unmaps the old frame from every mapping of the object, the one
/// written through included: `write_memory` held that mapping's lock across
/// the write and waited on itself for ever.
#[test]
fn a_write_into_a_shared_page_through_the_mapping_copies_it() {
    let root = VmAddressRegion::new_root();
    let vmo = VmObject::new_paged(1);
    vmo.test_write(0, 9);
    let at = root
        .map(
            None,
            vmo.clone(),
            0,
            PAGE_SIZE,
            MMUFlags::READ | MMUFlags::WRITE,
        )
        .unwrap();
    let fork = vmo.fork_share().unwrap();
    assert_eq!(root.write_memory(at, &[4]), Ok(1));
    let mut byte = [0u8; 1];
    assert_eq!(root.read_memory(at, &mut byte), Ok(1));
    assert_eq!((byte[0], fork.test_read(0)), (4, 9));
}
