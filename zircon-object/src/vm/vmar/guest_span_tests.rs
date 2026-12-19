//! `vmo_span` is what a KVM memory slot maps a guest's RAM from: the
//! process's own VMO, mapped a second time into the guest's address space.
//! The second mapping has to inherit the first one's permission ceiling, so
//! the span has to say what it is.
use super::*;

#[test]
/// A mapping whose ceiling has no WRITE (a `MAP_SHARED` mapping of a file
/// opened read-only, a write-sealed memfd, `SHM_RDONLY`) says so, and one
/// with WRITE says that: the slot built from it may write only where the
/// process itself could ever be allowed to.
fn a_span_carries_the_ceiling_of_its_mapping() {
    let vmar = VmAddressRegion::new_root();
    let ro = MMUFlags::READ | MMUFlags::USER;
    let rw = ro | MMUFlags::WRITE;
    let at = vmar
        .map_ext(
            None,
            VmObject::new_paged(2),
            0,
            2 * PAGE_SIZE,
            ro,
            ro,
            false,
            false,
            false,
        )
        .unwrap();
    let (_, off, left, ceiling) = vmar
        .find_mapping(at)
        .unwrap()
        .vmo_span(at + PAGE_SIZE)
        .unwrap();
    assert_eq!((off, left), (PAGE_SIZE, PAGE_SIZE));
    assert!(
        !ceiling.contains(MMUFlags::WRITE),
        "a read-only ceiling read as writable"
    );

    let at = vmar
        .map_ext(
            None,
            VmObject::new_paged(1),
            0,
            PAGE_SIZE,
            rw,
            ro,
            false,
            false,
            false,
        )
        .unwrap();
    let (.., ceiling) = vmar.find_mapping(at).unwrap().vmo_span(at).unwrap();
    assert!(ceiling.contains(MMUFlags::WRITE));
}
