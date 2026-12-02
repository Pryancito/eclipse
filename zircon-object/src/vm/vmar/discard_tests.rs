//! Private anonymous memory a process lets go of goes back to the
//! allocator, and only where nothing can still read it (`discard.rs`).
use super::*;

fn rw() -> MMUFlags {
    MMUFlags::READ | MMUFlags::WRITE
}

/// The object of a Linux `mmap(MAP_PRIVATE | MAP_ANONYMOUS)` of `n` pages.
fn anon_vmo(n: usize) -> Arc<VmObject> {
    let vmo = VmObject::new_paged(n);
    vmo.set_anon_private();
    vmo
}

/// A private anonymous object of `n` pages, every page written with its
/// index + 1, mapped whole: `(vmar, vmo, base)`.
fn anon(n: usize) -> (Arc<VmAddressRegion>, Arc<VmObject>, VirtAddr) {
    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = anon_vmo(n);
    for page in 0..n {
        vmo.test_write(page, page as u8 + 1);
    }
    vmar.map_at(0, vmo.clone(), 0, n * PAGE_SIZE, rw()).unwrap();
    let base = vmar.addr();
    (vmar, vmo, base)
}

#[test]
/// The bug: DONTNEED zeroed the page in place and the VMO kept its frame,
/// so a browser purging all day never gave a byte back.
fn dontneed_gives_the_frames_back() {
    let (vmar, vmo, base) = anon(4);
    vmar.madv_dontneed(base + PAGE_SIZE, 2 * PAGE_SIZE);
    assert!(vmo.committed_paddr(1).is_none(), "page 1 kept its frame");
    assert!(vmo.committed_paddr(2).is_none(), "page 2 kept its frame");
    assert_eq!(
        vmo.test_read(1),
        0,
        "a discarded page must read back as zero"
    );
    assert_eq!(vmo.test_read(0), 1, "page 0 was outside the range");
    assert_eq!(vmo.test_read(3), 4, "page 3 was outside the range");
}

#[test]
/// After a hole is punched the two halves share one VMO, so the old
/// `share_count() > 1` guard called them "shared": DONTNEED then neither
/// freed nor zeroed, and the next read saw the old bytes.
fn dontneed_after_a_split_still_discards_and_zeroes() {
    let (vmar, vmo, base) = anon(4);
    vmar.unmap(base + PAGE_SIZE, PAGE_SIZE).unwrap();
    assert!(vmo.share_count() > 1, "the split no longer shares the VMO");
    vmar.madv_dontneed(base + 3 * PAGE_SIZE, PAGE_SIZE);
    assert!(vmo.committed_paddr(3).is_none(), "page 3 kept its frame");
    assert_eq!(vmo.test_read(3), 0, "stale bytes after DONTNEED");
    assert_eq!(vmo.test_read(2), 3, "the other page of that half changed");
    assert_eq!(vmo.test_read(0), 1, "the other half changed");
}

#[test]
/// A hole in a mapping: the frames under it are nobody's any more.
fn munmap_of_part_gives_those_frames_back() {
    let (vmar, vmo, base) = anon(4);
    vmar.unmap(base + PAGE_SIZE, 2 * PAGE_SIZE).unwrap();
    assert!(
        vmo.committed_paddr(1).is_none(),
        "hole page 1 kept its frame"
    );
    assert!(
        vmo.committed_paddr(2).is_none(),
        "hole page 2 kept its frame"
    );
    assert_eq!(vmo.test_read(0), 1);
    assert_eq!(vmo.test_read(3), 4);
}

#[test]
/// Head and tail trimmed, as an allocator does after mapping twice the
/// size it wants to get an aligned block.
fn trimming_both_ends_gives_their_frames_back() {
    let (vmar, vmo, base) = anon(4);
    vmar.unmap(base, PAGE_SIZE).unwrap();
    vmar.unmap(base + 3 * PAGE_SIZE, PAGE_SIZE).unwrap();
    assert!(vmo.committed_paddr(0).is_none(), "head kept its frame");
    assert!(vmo.committed_paddr(3).is_none(), "tail kept its frame");
    assert_eq!(vmo.test_read(1), 2);
    assert_eq!(vmo.test_read(2), 3);
}

#[test]
/// `mmap(MAP_FIXED, PROT_NONE)` over part of a mapping is how mozjemalloc
/// and the JIT decommit: the old pages under it must go.
fn a_fixed_map_over_part_gives_the_old_frames_back() {
    let (vmar, vmo, base) = anon(4);
    vmar.map_ext(
        Some(PAGE_SIZE),
        anon_vmo(1),
        0,
        PAGE_SIZE,
        MMUFlags::empty(),
        MMUFlags::empty(),
        true,
        false,
        false,
    )
    .unwrap();
    assert_eq!(
        vmar.find_mapping(base + PAGE_SIZE).unwrap().addr(),
        base + PAGE_SIZE
    );
    assert!(
        vmo.committed_paddr(1).is_none(),
        "the overwritten page kept its frame"
    );
    assert_eq!(vmo.test_read(2), 3);
}

#[test]
/// `mremap` maps the same VMO window at the new address BEFORE it cuts the
/// old one: those pages are seen, and must keep their contents.
fn a_moved_mapping_keeps_its_pages() {
    let (vmar, vmo, base) = anon(2);
    // Something right after, so growing cannot happen in place.
    vmar.map_at(2 * PAGE_SIZE, anon_vmo(1), 0, PAGE_SIZE, rw())
        .unwrap();
    let new = vmar
        .remap(base, 2 * PAGE_SIZE, 4 * PAGE_SIZE, true, None)
        .unwrap();
    assert_ne!(new, base, "the mapping did not move");
    assert_eq!(vmo.test_read(0), 1, "the move lost page 0");
    assert_eq!(vmo.test_read(1), 2, "the move lost page 1");
    assert!(vmo.committed_paddr(0).is_some());
}

#[test]
/// Two mappings of the same pages: DONTNEED through one must not take the
/// other's data.
fn pages_another_mapping_shows_are_left_alone() {
    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = anon_vmo(1);
    vmo.test_write(0, 9);
    vmar.map_at(0, vmo.clone(), 0, PAGE_SIZE, rw()).unwrap();
    vmar.map_at(PAGE_SIZE, vmo.clone(), 0, PAGE_SIZE, rw())
        .unwrap();
    vmar.madv_dontneed(vmar.addr(), PAGE_SIZE);
    assert_eq!(
        vmo.test_read(0),
        9,
        "the other mapping's page was discarded"
    );
    assert!(vmo.committed_paddr(0).is_some());
}

#[test]
/// The whole object unmapped: no walk, the VMO just drops.
fn a_whole_munmap_still_drops_the_object() {
    let (vmar, vmo, base) = anon(2);
    let weak = Arc::downgrade(&vmo);
    drop(vmo);
    vmar.unmap(base, 2 * PAGE_SIZE).unwrap();
    assert!(
        weak.upgrade().is_none(),
        "the object outlived its only mapping"
    );
}

#[test]
/// `discard_unseen` answers for itself: shared objects are refused.
fn a_shared_object_is_refused() {
    let vmo = anon_vmo(1);
    vmo.test_write(0, 5);
    let contiguous = VmObject::new_contiguous(1, 12).unwrap();
    assert_eq!(contiguous.discard_unseen(None, 0, 1), Discard::Refused);
    assert_eq!(vmo.discard_unseen(None, 0, 1), Discard::Done);
    assert_eq!(vmo.test_read(0), 0);
}

#[test]
/// An object some other holder may map or read again (the loader's ELF
/// image, a VMO behind a handle) keeps its frames when a mapping of part of
/// it goes: discarding them booted to an init whose code read as zeros.
fn an_object_not_from_anonymous_mmap_keeps_its_frames() {
    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = VmObject::new_paged(4);
    for page in 0..4 {
        vmo.test_write(page, page as u8 + 1);
    }
    vmar.map_at(0, vmo.clone(), 0, 4 * PAGE_SIZE, rw()).unwrap();
    let base = vmar.addr();
    vmar.unmap(base + PAGE_SIZE, 2 * PAGE_SIZE).unwrap();
    vmar.madv_dontneed(base, PAGE_SIZE);
    assert_eq!(
        vmo.test_read(1),
        2,
        "a hole's page of a kept object was discarded"
    );
    assert_eq!(
        vmo.test_read(2),
        3,
        "a hole's page of a kept object was discarded"
    );
    assert_eq!(vmo.discard_unseen(None, 1, 3), Discard::Refused);
}
