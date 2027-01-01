//! A file's page cache keeps the set of the pages stored into since their
//! last writeback (`vmo/paged/dirty.rs`). The rule every test here checks:
//! a page of it is mapped writable only while it is in the set, so no store
//! can land in a page a writeback already read without marking it again.
use super::tests::{hook_turn, FaultPublishHookGuard, Release, FAULT_PUBLISH_HOOK};
use super::*;
use crate::vm::FrameFiller;
use std::{
    sync::{mpsc, Mutex as StdMutex},
    time::Duration,
};

struct File(usize);

impl FrameFiller for File {
    fn source_len(&self) -> usize {
        self.0 * PAGE_SIZE
    }
    fn fill_page(&self, offset: usize, buf: &mut [u8]) {
        buf.fill((offset / PAGE_SIZE) as u8 + 1);
    }
}

const RW: MMUFlags = MMUFlags::READ.union(MMUFlags::WRITE).union(MMUFlags::USER);

/// A cache of `pages` pages mapped `MAP_SHARED` read-write at the returned
/// address of `root`, nothing in its set yet (the libos HAL maps every page
/// at `map` time, writable: the set is emptied once, as a writeback would).
fn mapped_cache(pages: usize) -> (Arc<VmObject>, Arc<VmAddressRegion>, VirtAddr) {
    let vmo = VmObject::new_paged_cache(pages, Arc::new(File(pages)));
    assert!(vmo.tracks_dirty(), "a page cache keeps the set");
    let root = VmAddressRegion::new_root();
    root.map_ext(
        Some(0),
        vmo.clone(),
        0,
        pages * PAGE_SIZE,
        RW,
        RW,
        false,
        false,
        true,
    )
    .unwrap();
    vmo.take_dirty(pages, false).unwrap();
    let addr = root.addr();
    (vmo, root, addr)
}

/// Whether the entry of `addr` in `root` lets a store through.
fn writable(root: &Arc<VmAddressRegion>, addr: VirtAddr) -> bool {
    root.find_mapping(addr)
        .and_then(|m| m.query_vaddr(addr).ok())
        .is_some_and(|(_, flags, _)| flags.contains(MMUFlags::WRITE))
}

/// The rule: writable only while marked.
fn assert_rule(root: &Arc<VmAddressRegion>, vmo: &VmObject, addr: VirtAddr, page: usize) {
    if writable(root, addr) {
        assert!(
            vmo.is_dirty(page),
            "page {} is writable but not marked",
            page
        );
    }
}

fn store(root: &Arc<VmAddressRegion>, addr: VirtAddr) {
    root.handle_page_fault(addr, MMUFlags::WRITE | MMUFlags::USER)
        .unwrap();
}

#[test]
fn a_store_marks_its_page_and_a_writeback_takes_write_away() {
    let (vmo, root, addr) = mapped_cache(3);
    for page in 0..3 {
        assert!(!writable(&root, addr + page * PAGE_SIZE));
        assert!(!vmo.is_dirty(page));
    }
    // A read maps the page read-only and marks nothing.
    root.handle_page_fault(addr, MMUFlags::READ | MMUFlags::USER)
        .unwrap();
    assert!(!writable(&root, addr) && !vmo.is_dirty(0));
    store(&root, addr + PAGE_SIZE);
    assert!(writable(&root, addr + PAGE_SIZE));
    assert!(vmo.is_dirty(1) && !vmo.is_dirty(0) && !vmo.is_dirty(2));
    assert_eq!(vmo.take_dirty(3, false), Some(alloc::vec![(1, 1)]));
    assert!(
        !writable(&root, addr + PAGE_SIZE),
        "the writeback left WRITE"
    );
    assert!(!vmo.is_dirty(1));
    // The next store faults and marks it again.
    store(&root, addr + PAGE_SIZE);
    assert_eq!(vmo.take_dirty(3, false), Some(alloc::vec![(1, 1)]));
    assert_eq!(vmo.take_dirty(3, false), Some(alloc::vec![]));
}

#[test]
fn pages_past_the_limit_stay_marked() {
    let (vmo, root, addr) = mapped_cache(3);
    store(&root, addr);
    store(&root, addr + 2 * PAGE_SIZE);
    // A file of two pages: page 2 lies past its end, is not written, and
    // keeps its writable entry, so it must stay marked.
    assert_eq!(vmo.take_dirty(2, false), Some(alloc::vec![(0, 1)]));
    assert!(vmo.is_dirty(2));
    assert_rule(&root, &vmo, addr + 2 * PAGE_SIZE, 2);
    assert_eq!(vmo.take_dirty(3, false), Some(alloc::vec![(2, 1)]));
}

#[test]
fn a_writeback_reaches_every_mapping_of_the_cache() {
    let vmo = VmObject::new_paged_cache(1, Arc::new(File(1)));
    let root = VmAddressRegion::new_root();
    for at in [0, 4 * PAGE_SIZE] {
        root.map_ext(
            Some(at),
            vmo.clone(),
            0,
            PAGE_SIZE,
            RW,
            RW,
            false,
            false,
            true,
        )
        .unwrap();
    }
    vmo.take_dirty(1, false).unwrap();
    let (a, b) = (root.addr(), root.addr() + 4 * PAGE_SIZE);
    store(&root, a);
    store(&root, b);
    assert!(writable(&root, a) && writable(&root, b));
    assert_eq!(vmo.take_dirty(1, false), Some(alloc::vec![(0, 1)]));
    assert!(!writable(&root, a) && !writable(&root, b));
}

/// A write fault stopped between its commit and its entry's install, and a
/// writeback run then: whatever the order, the page ends writable only if
/// it is marked, and then the next writeback writes it.
#[test]
fn a_writeback_racing_a_write_fault_never_leaves_a_writable_unmarked_page() {
    let (vmo, root, addr) = mapped_cache(1);
    // Not in the cache, so the fault takes the whole path (a page that is
    // mapped read-only is made writable in place, with no window).
    vmo.decommit(0, PAGE_SIZE).unwrap();
    let _turn = hook_turn();
    let (reached_tx, reached_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release = Release(release_tx);
    let reached_tx = StdMutex::new(reached_tx);
    let release_rx = StdMutex::new(release_rx);
    let fired = AtomicBool::new(false);
    *FAULT_PUBLISH_HOOK.lock() = Some(Arc::new(move |va: VirtAddr| {
        if va != addr || fired.swap(true, Ordering::SeqCst) {
            return;
        }
        reached_tx.lock().unwrap().send(()).unwrap();
        release_rx.lock().unwrap().recv().unwrap();
    }));
    let _hook_guard = FaultPublishHookGuard;
    std::thread::scope(|s| {
        let root2 = root.clone();
        s.spawn(move || store(&root2, addr));
        reached_rx.recv_timeout(Duration::from_secs(60)).unwrap();
        // The writeback finds nothing marked yet.
        assert_eq!(vmo.take_dirty(1, false), Some(alloc::vec![]));
        drop(release);
    });
    assert!(writable(&root, addr));
    assert_rule(&root, &vmo, addr, 0);
    assert_eq!(vmo.take_dirty(1, false), Some(alloc::vec![(0, 1)]));
    assert!(!writable(&root, addr));
}

#[test]
fn mprotect_does_not_make_a_clean_page_writable() {
    let (vmo, root, addr) = mapped_cache(2);
    store(&root, addr);
    root.handle_page_fault(addr + PAGE_SIZE, MMUFlags::READ | MMUFlags::USER)
        .unwrap();
    root.protect(addr, 2 * PAGE_SIZE, MMUFlags::READ | MMUFlags::USER)
        .unwrap();
    root.protect(addr, 2 * PAGE_SIZE, RW).unwrap();
    // The marked page may be writable again; the clean one may not.
    assert_rule(&root, &vmo, addr, 0);
    assert!(!writable(&root, addr + PAGE_SIZE));
    store(&root, addr + PAGE_SIZE);
    assert!(vmo.is_dirty(1));
}

#[test]
fn the_half_an_unmap_splits_off_is_read_only() {
    let (vmo, root, addr) = mapped_cache(3);
    for page in 0..3 {
        store(&root, addr + page * PAGE_SIZE);
    }
    root.unmap(addr + PAGE_SIZE, PAGE_SIZE).unwrap();
    assert!(!writable(&root, addr + 2 * PAGE_SIZE));
    // All three were stored into, the unmapped one too: the set keeps them
    // for the writeback.
    assert!(vmo.is_dirty(2));
    assert_eq!(vmo.take_dirty(3, false), Some(alloc::vec![(0, 3)]));
    assert!(!writable(&root, addr));
    store(&root, addr + 2 * PAGE_SIZE);
    assert_eq!(vmo.take_dirty(3, false), Some(alloc::vec![(2, 1)]));
}

#[test]
fn a_fork_child_maps_the_cache_read_only() {
    let (vmo, root, addr) = mapped_cache(1);
    vmo.set_share_on_fork();
    store(&root, addr);
    let child = VmAddressRegion::new_root();
    child.fork_from(&root, false).unwrap();
    let (_, flags, _) = child.find_mapping(addr).unwrap().query_vaddr(addr).unwrap();
    assert!(
        !flags.contains(MMUFlags::WRITE),
        "the child's entry is writable"
    );
}

#[test]
fn a_kernel_store_marks_and_a_mirror_does_not() {
    let (vmo, _root, _addr) = mapped_cache(3);
    vmo.write_mirror(PAGE_SIZE, &[9; 16]).unwrap();
    assert_eq!(vmo.take_dirty(3, false), Some(alloc::vec![]));
    vmo.write(PAGE_SIZE - 8, &[9; 16]).unwrap();
    assert_eq!(vmo.take_dirty(3, false), Some(alloc::vec![(0, 2)]));
}

#[test]
fn a_pin_stops_the_set() {
    let (vmo, _root, _addr) = mapped_cache(1);
    vmo.pin(0, PAGE_SIZE).unwrap();
    assert!(!vmo.tracks_dirty());
    assert_eq!(vmo.take_dirty(1, false), None);
    assert!(vmo.is_dirty(0), "an untracked page may always differ");
    vmo.unpin(0, PAGE_SIZE).unwrap();
}

#[test]
fn an_anonymous_object_keeps_no_set() {
    let vmo = VmObject::new_paged(1);
    assert!(!vmo.tracks_dirty());
    assert_eq!(vmo.take_dirty(1, false), None);
}

/// `msync` (`leave`) and a cache in memory (`keep_dirty`): the pages are
/// written and stay marked and writable, so the next store takes no fault.
#[test]
fn a_writeback_that_leaves_the_set_keeps_write() {
    let (vmo, root, addr) = mapped_cache(2);
    store(&root, addr);
    assert_eq!(vmo.take_dirty(2, true), Some(alloc::vec![(0, 1)]));
    assert!(writable(&root, addr) && vmo.is_dirty(0));
    vmo.keep_dirty();
    assert_eq!(vmo.take_dirty(2, false), Some(alloc::vec![(0, 1)]));
    assert!(writable(&root, addr) && vmo.is_dirty(0));
    assert_rule(&root, &vmo, addr, 0);
}

/// What a real machine's `map` does with a clean page of a cache: no mark,
/// and no `WRITE`, so the first store faults and marks it. Mapping it
/// writable instead let stores in with nothing in the set, and a writeback
/// that trusts the set dropped them: an `msync` that wrote nothing.
#[test]
fn a_bare_metal_eager_map_leaves_clean_pages_read_only_and_unmarked() {
    let vmo = VmObject::new_paged_cache(2, Arc::new(File(2)));
    vmo.commit(0, 2 * PAGE_SIZE).unwrap();
    vmo.take_dirty(2, false).unwrap();
    vmo.write(PAGE_SIZE, &[7]).unwrap();
    let root = VmAddressRegion::new_root();
    super::dirty_fault::BARE_EAGER_MAP.with(|b| b.set(true));
    let mapped = root.map_ext(
        Some(0),
        vmo.clone(),
        0,
        2 * PAGE_SIZE,
        RW,
        RW,
        false,
        false,
        true,
    );
    super::dirty_fault::BARE_EAGER_MAP.with(|b| b.set(false));
    mapped.unwrap();
    let addr = root.addr();
    assert!(!vmo.is_dirty(0), "the eager map marked a clean page");
    assert!(!writable(&root, addr), "a clean page went in writable");
    assert!(
        writable(&root, addr + PAGE_SIZE),
        "a stored page went in read-only"
    );
    store(&root, addr);
    assert!(vmo.is_dirty(0) && writable(&root, addr));
}

/// A copy-on-write clone of a cache (a `MAP_PRIVATE` mapping of the file)
/// moves its frames into a hidden node the set knows nothing of: from then
/// on the cache cannot tell its stored pages, and stops trusting the set.
#[test]
fn a_clone_of_the_cache_stops_the_set() {
    let (vmo, _root, _addr) = mapped_cache(2);
    let _child = vmo.create_child(false, 0, 2 * PAGE_SIZE).unwrap();
    assert!(
        !vmo.tracks_dirty(),
        "the cache still trusts its set after a clone"
    );
}
