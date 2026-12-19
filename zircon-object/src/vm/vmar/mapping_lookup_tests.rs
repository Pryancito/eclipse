//! What a single address resolves to inside a mapping: the backing object
//! and the offset into it ([`VmMapping::vmo_span`]), the triple a crash dump
//! prints ([`VmAddressRegion::describe_addr`]), and the protection of the one
//! page it lands on ([`VmMapping::get_flags`]).
//!
//! In a file of its own because `vmar.rs` sits at its size ceiling.
use super::*;

/// Three pages of `vmo`, mapped `pages` long starting `vmo_offset` bytes into
/// the object. The offset is never zero in these tests: with a zero offset,
/// "the offset into the object" and "the offset into the mapping" are the
/// same number, and no test could tell a sum from either of its terms.
fn mapped(
    root: &Arc<VmAddressRegion>,
    vmo_offset: usize,
    pages: usize,
    name: &str,
) -> (VirtAddr, Arc<VmObject>) {
    let vmo = VmObject::new_paged(pages + vmo_offset / PAGE_SIZE);
    vmo.set_name(name);
    let addr = root
        .map(
            None,
            vmo.clone(),
            vmo_offset,
            pages * PAGE_SIZE,
            MMUFlags::READ,
        )
        .unwrap();
    (addr, vmo)
}

/// `describe_addr` is what turns a bare `pc=0x7f…` into
/// `lib.so + 0x1234`, so all three of its parts have to be right: the start
/// of the mapping (which is what the fault address is printed relative to),
/// the offset of the fault INSIDE THE OBJECT -- the object offset the
/// mapping starts at plus how far in the address is, not either one alone --
/// and the object's name, which is the file `addr2line` is then run against.
#[test]
fn describe_addr_gives_the_mapping_start_the_file_offset_and_the_name() {
    let root = VmAddressRegion::new_root();
    let vmo_offset = 3 * PAGE_SIZE;
    let (addr, _vmo) = mapped(&root, vmo_offset, 2, "libwlroots.so.13");

    for into in [0usize, 0x1234, PAGE_SIZE, 2 * PAGE_SIZE - 1] {
        let (start, file_off, name) = root.describe_addr(addr + into).unwrap();
        assert_eq!(start, addr, "the mapping starts where it was mapped");
        assert_eq!(
            file_off,
            vmo_offset + into,
            "{:#x} into the mapping is {:#x} into the object",
            into,
            vmo_offset + into,
        );
        assert_eq!(name, "libwlroots.so.13");
    }
}

/// And an address in no mapping at all has nothing to describe: a crash dump
/// that invents a mapping for a wild pointer sends the reader to the wrong
/// library.
#[test]
fn describe_addr_of_an_unmapped_address_describes_nothing() {
    let root = VmAddressRegion::new_root();
    let (addr, _vmo) = mapped(&root, PAGE_SIZE, 2, "anon");
    assert!(root.describe_addr(addr + 2 * PAGE_SIZE).is_none());
    assert!(root.describe_addr(addr - 1).is_none());
    assert!(root.describe_addr(0).is_none());
}

/// `vmo_span` is `vmo_and_offset` plus how much of the mapping is left from
/// that address on. A guest memory slot is built from the pair, so a span
/// that counts from the wrong end -- or counts the whole mapping whatever
/// address it was asked about -- hands the guest memory that is not there.
#[test]
fn vmo_span_counts_from_the_address_to_the_end_of_the_mapping() {
    let root = VmAddressRegion::new_root();
    let vmo_offset = PAGE_SIZE;
    let pages = 3;
    let (addr, vmo) = mapped(&root, vmo_offset, pages, "slot");
    let map = root.find_mapping(addr).unwrap();

    for into in [0usize, 0x40, PAGE_SIZE, pages * PAGE_SIZE - 1] {
        let (object, off, left, _ceiling) = map.vmo_span(addr + into).unwrap();
        assert!(Arc::ptr_eq(&object, &vmo));
        assert_eq!(off, vmo_offset + into);
        assert_eq!(
            left,
            pages * PAGE_SIZE - into,
            "{:#x} bytes in, {:#x} must be left",
            into,
            pages * PAGE_SIZE - into,
        );
        // The two must not disagree: `vmo_span` is `vmo_and_offset` with the
        // remainder added, not a second implementation of it.
        assert_eq!(map.vmo_and_offset(addr + into).unwrap().1, off);
    }
}

/// The ends of the span are exact: the last byte of the mapping is inside it
/// (with one byte left), the first byte past it is not, and neither is
/// anything below its start.
#[test]
fn vmo_span_stops_at_the_edges_of_its_own_mapping() {
    let root = VmAddressRegion::new_root();
    let (addr, _vmo) = mapped(&root, PAGE_SIZE, 2, "slot");
    let map = root.find_mapping(addr).unwrap();
    let len = 2 * PAGE_SIZE;

    assert_eq!(map.vmo_span(addr + len - 1).unwrap().2, 1);
    assert!(map.vmo_span(addr + len).is_none(), "one past the end");
    assert!(map.vmo_span(addr - 1).is_none(), "one below the start");
    assert!(map.vmo_and_offset(addr + len).is_none());
    assert!(map.vmo_and_offset(addr - 1).is_none());
}

/// `get_flags` answers for the PAGE the address lands on, not for the
/// mapping: after an `mprotect` of one page in the middle, its neighbours
/// must still report what they had. This is what a fault handler asks before
/// it decides whether the access was allowed.
#[test]
fn get_flags_answers_per_page_after_a_partial_protect() {
    let root = VmAddressRegion::new_root();
    let (addr, _vmo) = mapped(&root, PAGE_SIZE, 3, "three");
    let map = root.find_mapping(addr).unwrap();
    let page = |n: usize| addr + n * PAGE_SIZE;

    for n in 0..3 {
        let flags = map.get_flags(page(n)).unwrap();
        assert!(flags.contains(MMUFlags::READ), "page {} starts readable", n);
        assert!(
            !flags.contains(MMUFlags::WRITE),
            "page {} starts read-only",
            n,
        );
    }

    root.protect(page(1), PAGE_SIZE, MMUFlags::READ | MMUFlags::WRITE)
        .unwrap();

    assert!(!map.get_flags(page(0)).unwrap().contains(MMUFlags::WRITE));
    assert!(map.get_flags(page(1)).unwrap().contains(MMUFlags::WRITE));
    assert!(!map.get_flags(page(2)).unwrap().contains(MMUFlags::WRITE));
    // Within a page the answer is the same for every byte of it.
    assert_eq!(
        map.get_flags(page(1) + PAGE_SIZE - 1).unwrap(),
        map.get_flags(page(1)).unwrap(),
    );
    assert_eq!(
        map.get_flags(page(2) - 1).unwrap(),
        map.get_flags(page(1)).unwrap(),
        "the last byte of a page belongs to that page",
    );
}

/// And an address outside the mapping has no flags to give. The page index
/// `get_flags` computes is used to index the mapping's per-page array, so a
/// slack bound here is an out-of-bounds read, not a wrong answer.
#[test]
fn get_flags_outside_the_mapping_is_refused() {
    let root = VmAddressRegion::new_root();
    let (addr, _vmo) = mapped(&root, PAGE_SIZE, 2, "two");
    let map = root.find_mapping(addr).unwrap();
    let len = 2 * PAGE_SIZE;

    assert!(map.get_flags(addr).is_ok());
    assert!(map.get_flags(addr + len - 1).is_ok());
    assert_eq!(map.get_flags(addr + len), Err(ZxError::NO_MEMORY));
    assert_eq!(map.get_flags(addr - 1), Err(ZxError::NO_MEMORY));
    assert_eq!(map.get_flags(0), Err(ZxError::NO_MEMORY));
}
