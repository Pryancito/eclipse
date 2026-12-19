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
/// Each of the four reasons an object is "shared" refuses the discard ON ITS
/// OWN. The test above uses a contiguous object, which is also not private
/// anonymous memory, so the same `Refused` came out of the guard after it and
/// said nothing about this one: here each object is marked private anonymous
/// first, which takes that second reason away.
///
/// `is_physical()` is not among them because no object answers it without
/// answering `is_contiguous()` too (`physical.rs` returns true for both), so
/// that arm of the chain cannot be measured apart from this one.
fn each_way_of_being_shared_refuses_the_discard_on_its_own() {
    // Shared across fork: a `MAP_SHARED | MAP_ANONYMOUS` mapping, which IS
    // private-anonymous-shaped and is exactly the pair that used to pass.
    let on_fork = anon_vmo(1);
    on_fork.set_share_on_fork();
    assert_eq!(
        on_fork.discard_unseen(None, 0, 1),
        Discard::Refused,
        "a shared anonymous object gave its pages back under another sharer",
    );

    // Marked shared by the mapping path (`set_shared`).
    let shared = anon_vmo(1);
    shared.set_shared();
    assert_eq!(shared.discard_unseen(None, 0, 1), Discard::Refused);

    // Contiguous: a DMA buffer a device is reading right now.
    let contiguous = VmObject::new_contiguous(1, 12).unwrap();
    contiguous.set_anon_private();
    assert_eq!(contiguous.discard_unseen(None, 0, 1), Discard::Refused);

    // And an object that is none of the four does give them back, so the
    // three answers above are the sharing and not some other objection.
    let plain = anon_vmo(1);
    plain.test_write(0, 7);
    assert_eq!(plain.discard_unseen(None, 0, 1), Discard::Done);
    assert_eq!(plain.test_read(0), 0);
}

#[test]
/// An empty range discards nothing. `end <= first` and not `<`: the range is
/// half-open, so the two being equal is no range at all, and the pages from
/// `first` on belong to whoever still has them.
fn a_discard_of_no_pages_is_refused_rather_than_rounded_up() {
    let vmo = anon_vmo(3);
    for page in 0..3 {
        vmo.test_write(page, page as u8 + 1);
    }
    assert_eq!(
        vmo.discard_unseen(None, 1, 1),
        Discard::Refused,
        "an empty range was taken for a range",
    );
    for page in 0..3 {
        assert_eq!(
            vmo.test_read(page),
            page as u8 + 1,
            "page {} went with an empty range",
            page,
        );
    }
    // The range from the same page that is not empty does discard, so what
    // refused above was its length.
    assert_eq!(vmo.discard_unseen(None, 1, 2), Discard::Done);
    assert_eq!(vmo.test_read(1), 0);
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

#[test]
/// The runs of a range no window covers.
fn unseen_runs_subtract_the_windows() {
    use super::super::vmo::unseen_runs;
    assert_eq!(unseen_runs(0, 8, &[]), [(0, 8)]);
    assert_eq!(unseen_runs(0, 8, &[(0, 1)]), [(1, 8)]);
    assert_eq!(unseen_runs(0, 8, &[(6, 20), (2, 3)]), [(0, 2), (3, 6)]);
    assert!(unseen_runs(2, 4, &[(0, 10)]).is_empty());
    assert_eq!(unseen_runs(2, 6, &[(3, 4), (3, 5)]), [(2, 3), (5, 6)]);
}

#[test]
/// An `mremap` that moves and shrinks keeps one page in a new mapping: only
/// that page stays, the rest of the old range goes back.
fn a_window_showing_part_of_the_range_keeps_only_that_part() {
    let (vmar, vmo, base) = anon(4);
    vmar.remap(
        base,
        4 * PAGE_SIZE,
        PAGE_SIZE,
        true,
        Some(base + 8 * PAGE_SIZE),
    )
    .unwrap();
    assert_eq!(vmo.test_read(0), 1, "the moved page lost its bytes");
    for page in 1..4 {
        assert!(
            vmo.committed_paddr(page).is_none(),
            "page {} kept its frame",
            page
        );
    }
}

#[test]
/// A fork's independent copy of private anonymous memory is the child's
/// private anonymous memory; an unmarked object stays unmarked.
fn a_fork_copy_keeps_the_marker() {
    let vmo = anon_vmo(2);
    vmo.test_write(0, 9);
    assert!(vmo.fork_copy().unwrap().is_anon_private());
    let plain = VmObject::new_paged(2);
    assert!(!plain.fork_copy().unwrap().is_anon_private());
}

#[test]
/// Grown in place by `mremap`: the new tail is private anonymous too.
fn an_mremap_tail_is_marked() {
    let (vmar, _vmo, base) = anon(2);
    let at = vmar
        .remap(base, 2 * PAGE_SIZE, 4 * PAGE_SIZE, false, None)
        .unwrap();
    assert_eq!(at, base);
    vmar.madv_dontneed(base + 2 * PAGE_SIZE, 2 * PAGE_SIZE);
    let inner = vmar.inner.lock();
    let tail = inner
        .as_ref()
        .unwrap()
        .mappings
        .values()
        .find(|m| m.inner.lock().addr == base + 2 * PAGE_SIZE)
        .cloned();
    drop(inner);
    let tail = tail.expect("the grow made no tail mapping");
    assert!(
        tail.vmo.is_anon_private(),
        "the grown tail is not reclaimable"
    );
}

#[test]
/// Under a zircon-style snapshot clone, DONTNEED still makes the caller's
/// pages read as zero, and the clone keeps its snapshot.
fn dontneed_under_a_clone_zeroes_the_parent_and_keeps_the_clone() {
    let (vmar, vmo, base) = anon(2);
    let clone = vmo.create_child(false, 0, 2 * PAGE_SIZE).unwrap();
    vmo.test_write(1, 7);
    vmar.madv_dontneed(base, 2 * PAGE_SIZE);
    assert_eq!(vmo.test_read(0), 0, "page 0 kept its bytes after DONTNEED");
    assert_eq!(vmo.test_read(1), 0, "page 1 kept its bytes after DONTNEED");
    assert_eq!(clone.test_read(0), 1, "the clone lost its snapshot");
    assert_eq!(
        clone.test_read(1),
        2,
        "the clone saw the parent's later write"
    );
}
