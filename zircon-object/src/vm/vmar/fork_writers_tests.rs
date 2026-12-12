//! A fork's eager copy of a parent with other threads: those threads store
//! through their PTEs with no lock, so the copy write-protects the parent
//! first and a store waits for the copy (`fork-hammer` P7 got a child page
//! mixing writer passes hundreds apart, which the parent never held).
use super::*;

/// One written page of a fresh object, faulted in WRITABLE through a mapping
/// of `parent`: `(object, address, mapping)`.
fn written_page(parent: &Arc<VmAddressRegion>) -> (Arc<VmObject>, VirtAddr, Arc<VmMapping>) {
    let vmo = VmObject::new_paged(1);
    let rw = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
    parent.map_at(0, vmo.clone(), 0, PAGE_SIZE, rw).unwrap();
    let addr = parent.addr();
    parent
        .handle_page_fault(addr, MMUFlags::WRITE | MMUFlags::USER)
        .unwrap();
    vmo.test_write(0, 7);
    let mapping = parent.find_mapping(addr).unwrap();
    assert!(writable(&mapping, addr), "not writable to begin with");
    (vmo, addr, mapping)
}

fn writable(mapping: &VmMapping, addr: VirtAddr) -> bool {
    let (_, flags, _) = mapping.query_vaddr(addr).unwrap();
    flags.contains(MMUFlags::WRITE)
}

/// With other threads about: the parent's PTE loses WRITE before its page
/// is copied, inside a `cow_fault_seq` window (a racing store faults and
/// retries until it closes), and the next store gets WRITE back on the same
/// frame -- the parent's memory is still its own, nothing to copy.
#[test]
fn a_copy_racing_writers_write_protects_before_it_copies() {
    let parent = VmAddressRegion::new_root();
    let (vmo, addr, mapping) = written_page(&parent);
    let (frame, _, _) = mapping.query_vaddr(addr).unwrap();
    let seq = vmo.cow_fault_seq();

    let copy = vmo.fork_copy_racing_writers().unwrap();

    assert!(
        !writable(&mapping, addr),
        "a sibling thread could store into the page while it was copied"
    );
    assert_eq!(vmo.cow_fault_seq(), seq + 2, "no closed fork window");
    parent
        .handle_page_fault(addr, MMUFlags::WRITE | MMUFlags::USER)
        .unwrap();
    assert!(writable(&mapping, addr));
    assert_eq!(mapping.query_vaddr(addr).unwrap().0, frame, "copied");
    vmo.test_write(0, 9);
    assert_eq!(copy.test_read(0), 7);
}

/// Alone (the common single-threaded fork): no PTE pass, no extra fault.
#[test]
fn a_copy_with_no_other_writer_leaves_the_parent_writable() {
    let parent = VmAddressRegion::new_root();
    let (vmo, addr, mapping) = written_page(&parent);
    let seq = vmo.cow_fault_seq();
    let copy = vmo.fork_copy().unwrap();
    assert!(writable(&mapping, addr));
    assert_eq!(vmo.cow_fault_seq(), seq);
    assert_eq!(copy.test_read(0), 7);
}

/// `fork_from` is what tells the two apart: not alone takes the window.
#[test]
fn a_fork_not_alone_copies_inside_the_window() {
    let parent = VmAddressRegion::new_root();
    let (vmo, _addr, _mapping) = written_page(&parent);
    let seq = vmo.cow_fault_seq();
    VmAddressRegion::new_root()
        .fork_from(&parent, true)
        .unwrap();
    assert_eq!(vmo.cow_fault_seq(), seq);
    VmAddressRegion::new_root()
        .fork_from(&parent, false)
        .unwrap();
    assert_eq!(vmo.cow_fault_seq(), seq + 2);
}
