//! Pages of anonymous memory out in swap and back (`swap.rs`).
use super::*;
use crate::vm::swap::SwapStore;
use crate::vm::swap::{
    self as swap_store,
    ram::{install, RamStore},
};
use crate::vm::{VmAddressRegion, VmObject};
use core::sync::atomic::AtomicUsize;
use std::sync::Mutex as StdMutex;
/// `mmap(MAP_PRIVATE | MAP_ANONYMOUS)` of `n` pages, page `i` holding
/// `i + 1` in its first byte and `0xa5` in its last.
fn anon(n: usize) -> Arc<VmObject> {
    let vmo = VmObject::new_paged_with_resizable(true, n);
    vmo.set_anon_private();
    for page in 0..n {
        vmo.test_write(page, page as u8 + 1);
        vmo.write(page * PAGE_SIZE + PAGE_SIZE - 1, &[0xa5])
            .unwrap();
    }
    vmo
}

fn last_byte(vmo: &VmObject, page: usize) -> u8 {
    let mut b = [0];
    vmo.read(page * PAGE_SIZE + PAGE_SIZE - 1, &mut b).unwrap();
    b[0]
}

#[test]
fn a_page_out_in_swap_leaves_its_frame_and_reads_back_whole() {
    let swap = install(RamStore::default());
    let vmo = anon(4);
    assert_eq!(vmo.swap_out(1, 3).unwrap(), 2);
    assert!(vmo.committed_paddr(1).is_none() && vmo.committed_paddr(2).is_none());
    assert!(vmo.committed_paddr(0).is_some() && vmo.committed_paddr(3).is_some());
    assert_eq!(vmo.swapped_pages(), 2);
    assert_eq!(swap.store.kept(), 2);
    assert_eq!(
        vmo.committed_pages_in_range(0, 4),
        2,
        "a page in swap is no resident page"
    );
    assert_eq!((vmo.test_read(1), last_byte(&vmo, 1)), (2, 0xa5));
    assert_eq!((vmo.test_read(2), last_byte(&vmo, 2)), (3, 0xa5));
    assert_eq!(swap.store.kept(), 0, "a page back in memory keeps no slot");
    assert_eq!(vmo.swapped_pages(), 0);
    assert!(vmo.committed_paddr(1).is_some());
}

#[test]
fn a_write_to_a_page_in_swap_keeps_the_rest_of_its_bytes() {
    let swap = install(RamStore::default());
    let vmo = anon(1);
    assert_eq!(vmo.swap_out(0, 1).unwrap(), 1);
    vmo.write(100, &[7]).unwrap();
    assert_eq!((vmo.test_read(0), last_byte(&vmo, 0)), (1, 0xa5));
    let mut b = [0];
    vmo.read(100, &mut b).unwrap();
    assert_eq!(b[0], 7);
    assert_eq!(swap.store.kept(), 0);
}

#[test]
fn nothing_leaves_without_a_store_or_once_it_is_full() {
    {
        let _serial = swap_store::ram::serial();
        let vmo = anon(2);
        assert_eq!(vmo.swap_out(0, 2).unwrap(), 0);
        assert!(vmo.committed_paddr(0).is_some());
    }
    let swap = install(RamStore::with_room(1));
    let vmo = anon(3);
    assert_eq!(vmo.swap_out(0, 3).unwrap(), 1, "only one page had room");
    assert_eq!(swap.store.kept(), 1);
    assert_eq!(vmo.committed_pages_in_range(0, 3), 2);
    for page in 0..3 {
        assert_eq!(vmo.test_read(page), page as u8 + 1);
    }
}

#[test]
fn decommit_shrink_and_whole_page_zero_let_slots_go_unread() {
    let swap = install(RamStore::default());
    let vmo = anon(6);
    assert_eq!(vmo.swap_out(0, 6).unwrap(), 6);
    vmo.decommit(0, PAGE_SIZE).unwrap();
    vmo.zero(PAGE_SIZE, PAGE_SIZE).unwrap();
    vmo.set_len(4 * PAGE_SIZE).unwrap();
    assert_eq!(
        swap.store.kept(),
        2,
        "pages 2 and 3 are all that is left out"
    );
    assert_eq!(swap.store.loads(), 0, "pages not wanted were read back");
    assert_eq!((vmo.test_read(0), vmo.test_read(1)), (0, 0));
    assert_eq!((vmo.test_read(2), vmo.test_read(3)), (3, 4));
    vmo.set_len(6 * PAGE_SIZE).unwrap();
    assert_eq!(vmo.test_read(5), 0, "a page cut off came back after a grow");
    drop(vmo);
    assert_eq!(swap.store.kept(), 0);
}

#[test]
fn zeroing_part_of_a_page_in_swap_keeps_the_other_part() {
    let _swap = install(RamStore::default());
    let vmo = anon(1);
    vmo.swap_out(0, 1).unwrap();
    vmo.zero(0, 16).unwrap();
    assert_eq!((vmo.test_read(0), last_byte(&vmo, 0)), (0, 0xa5));
}

#[test]
fn a_dropped_object_lets_its_slots_go() {
    let swap = install(RamStore::default());
    let vmo = anon(3);
    vmo.swap_out(0, 3).unwrap();
    let before = swap_store::swapped_pages();
    drop(vmo);
    assert_eq!(swap.store.kept(), 0);
    assert_eq!(swap_store::swapped_pages(), before - 3);
}

/// Both sides of a `fork` read the pages it found out in swap from the
/// same slots: nothing is read back for the fork, and a slot goes only
/// when neither side needs it.
fn fork_keeps_pages_in_swap(fork: fn(&Arc<VmObject>) -> Arc<VmObject>) {
    let swap = install(RamStore::default());
    let vmo = anon(3);
    vmo.swap_out(0, 3).unwrap();
    let child = fork(&vmo);
    assert_eq!(swap.store.loads(), 0, "a fork read pages back");
    assert_eq!(swap.store.kept(), 3, "slots doubled or went");
    assert_eq!((vmo.swapped_pages(), child.swapped_pages()), (3, 3));
    vmo.test_write(1, 9);
    for page in 0..3 {
        assert_eq!(child.test_read(page), page as u8 + 1);
        assert_eq!(last_byte(&child, page), 0xa5);
    }
    assert_eq!(vmo.test_read(1), 9, "the parent's write reached the child");
    assert_eq!(child.swapped_pages(), 0);
    assert_eq!(swap.store.kept(), 2, "pages 0 and 2 are the parent's still");
    drop(vmo);
    assert_eq!(swap.store.kept(), 0);
}

#[test]
fn a_fork_copy_leaves_pages_in_swap_for_both_sides() {
    fork_keeps_pages_in_swap(|v| v.fork_copy().unwrap());
}

#[test]
fn a_flat_cow_fork_leaves_pages_in_swap_for_both_sides() {
    fork_keeps_pages_in_swap(|v| v.fork_share().unwrap());
}

#[test]
fn a_slot_a_fork_shares_stays_until_the_last_side_lets_go() {
    let swap = install(RamStore::default());
    let vmo = anon(1);
    vmo.swap_out(0, 1).unwrap();
    let child = vmo.fork_copy().unwrap();
    drop(vmo);
    assert_eq!(
        swap.store.kept(),
        1,
        "the child's page went with the parent"
    );
    assert_eq!(child.test_read(0), 1);
    assert_eq!(swap.store.kept(), 0);
}

#[test]
fn a_fork_copy_over_many_turns_misses_no_page_in_swap() {
    let _swap = install(RamStore::default());
    let n = 3 * FORK_COPY_BATCH + 5;
    let vmo = anon(n);
    for page in (1..n).step_by(2) {
        vmo.swap_out(page, page + 1).unwrap();
    }
    let child = vmo.fork_copy().unwrap();
    assert_eq!(child.swapped_pages(), n / 2);
    for page in 0..n {
        assert_eq!(child.test_read(page), page as u8 + 1, "page {page}");
    }
}

#[test]
fn a_zircon_clone_brings_pages_back_and_its_parent_stops_swapping() {
    let swap = install(RamStore::default());
    let vmo = anon(2);
    vmo.swap_out(0, 2).unwrap();
    let clone = vmo.create_child(false, 0, 2 * PAGE_SIZE).unwrap();
    assert_eq!(swap.store.kept(), 0);
    assert_eq!((clone.test_read(0), clone.test_read(1)), (1, 2));
    assert_eq!(
        vmo.swap_out(0, 2).unwrap(),
        0,
        "a clone reads through its parent"
    );
}

#[test]
fn pinned_shared_and_file_pages_stay() {
    let _swap = install(RamStore::default());
    let pinned = anon(2);
    pinned.pin(0, PAGE_SIZE).unwrap();
    assert_eq!(pinned.swap_out(0, 2).unwrap(), 1, "the pinned page left");
    assert!(pinned.committed_paddr(0).is_some());
    pinned.unpin(0, PAGE_SIZE).unwrap();

    let shared = VmObject::new_paged(1);
    shared.set_share_on_fork();
    shared.test_write(0, 1);
    assert_eq!(shared.swap_out(0, 1).unwrap(), 0);

    let plain = VmObject::new_paged(1);
    plain.test_write(0, 1);
    assert_eq!(
        plain.swap_out(0, 1).unwrap(),
        0,
        "only marked anonymous memory goes"
    );
}

#[test]
fn a_page_that_cannot_be_read_back_fails_every_touch() {
    let swap = install(RamStore::default());
    let vmo = anon(1);
    vmo.swap_out(0, 1).unwrap();
    swap.store.break_loads();
    let mut b = [0];
    assert_eq!(vmo.read(0, &mut b), Err(ZxError::IO));
    assert_eq!(
        vmo.read(0, &mut b),
        Err(ZxError::IO),
        "the page became zeros"
    );
    assert_eq!(swap.store.kept(), 1);
}

#[test]
fn a_mapped_page_leaves_the_page_table_and_faults_back() {
    let _swap = install(RamStore::default());
    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = anon(2);
    let rw = MMUFlags::READ | MMUFlags::WRITE;
    vmar.map_at(0, vmo.clone(), 0, 2 * PAGE_SIZE, rw).unwrap();
    let base = vmar.addr();
    vmar.handle_page_fault(base, MMUFlags::WRITE).unwrap();
    let mapping = vmar.find_mapping(base).unwrap();
    let mapped = |m: &VmMapping| m.query_vaddr(base).is_ok();
    assert!(mapped(&mapping), "the fault mapped nothing");
    assert_eq!(vmo.swap_out(0, 2).unwrap(), 2);
    assert!(
        !mapped(&mapping),
        "the page table still maps a frame that went to swap"
    );
    vmar.handle_page_fault(base, MMUFlags::READ).unwrap();
    assert!(mapped(&mapping));
    assert_eq!(vmo.test_read(0), 1);
}

#[test]
fn a_sweep_takes_idle_pages_from_its_hand_on_and_wraps_round() {
    let swap = install(RamStore::default());
    let vmo = anon(6);
    // No mapping touched any page: all idle. Two go, from page 0.
    assert_eq!(vmo.swap_out_idle(2).unwrap(), (2, 2));
    assert!(vmo.committed_paddr(0).is_none() && vmo.committed_paddr(1).is_none());
    // The next sweep goes on from page 2.
    assert_eq!(vmo.swap_out_idle(3).unwrap().0, 3);
    assert_eq!(vmo.committed_paddr(5).map(|_| ()), Some(()));
    // Then round past the end: page 5, and nothing else is left.
    assert_eq!(vmo.swap_out_idle(4).unwrap().0, 1);
    assert_eq!(vmo.swap_out_idle(4).unwrap(), (0, 0));
    assert_eq!(swap.store.kept(), 6);
    for page in 0..6 {
        assert_eq!(vmo.test_read(page), page as u8 + 1);
    }
}

#[test]
fn every_slot_goes_when_both_sides_of_a_fork_go_unread() {
    let swap = install(RamStore::default());
    for parent_first in [false, true] {
        let before = swap_store::swapped_pages();
        let vmo = anon(4);
        vmo.swap_out(0, 4).unwrap();
        let child = vmo.fork_copy().unwrap();
        assert_eq!(
            swap_store::swapped_pages(),
            before + 4,
            "a fork counted twice"
        );
        if parent_first {
            drop(vmo);
            drop(child);
        } else {
            drop(child);
            drop(vmo);
        }
        assert_eq!(swap.store.kept(), 0, "parent first: {parent_first}");
        assert_eq!(swap_store::swapped_pages(), before);
    }
}

/// A store on "disk": its loads may wait, so each one is counted as made
/// with or without the family lock of `watched` held.
struct Disk {
    ram: RamStore,
    watched: StdMutex<Option<Arc<VMObjectPaged>>>,
    locked: AtomicUsize,
    unlocked: AtomicUsize,
}

impl SwapStore for Disk {
    fn store(&self, src: PhysAddr) -> Option<u64> {
        self.ram.store(src)
    }
    fn load(&self, slot: u64, dst: PhysAddr) -> ZxResult {
        if let Some(vmo) = self.watched.lock().unwrap().as_ref() {
            let n = if vmo.lock.is_locked() {
                &self.locked
            } else {
                &self.unlocked
            };
            n.fetch_add(1, Ordering::Relaxed);
        }
        self.ram.load(slot, dst)
    }
    fn free(&self, slot: u64) {
        self.ram.free(slot)
    }
    fn may_block(&self, _slot: u64) -> bool {
        true
    }
}

/// `n` pages of a root object out on a [`Disk`]: `(disk, vmo)`, the store
/// installed until the serial guard goes.
fn on_disk(
    n: usize,
) -> (
    Arc<Disk>,
    Arc<VMObjectPaged>,
    std::sync::MutexGuard<'static, ()>,
) {
    let serial = swap_store::ram::serial();
    let disk = Arc::new(Disk {
        ram: RamStore::default(),
        watched: StdMutex::new(None),
        locked: AtomicUsize::new(0),
        unlocked: AtomicUsize::new(0),
    });
    swap_store::set_store(Some(disk.clone() as Arc<dyn SwapStore>));
    let vmo = VMObjectPaged::new(n);
    for page in 0..n {
        vmo.write(page * PAGE_SIZE, &[page as u8 + 1]).unwrap();
    }
    assert_eq!(vmo.swap_out(0, n).unwrap(), n);
    *disk.watched.lock().unwrap() = Some(vmo.clone());
    (disk, vmo, serial)
}

#[test]
fn a_page_on_disk_is_read_back_with_no_lock_held() {
    let (disk, vmo, _serial) = on_disk(3);
    let mut b = [0];
    vmo.read(PAGE_SIZE, &mut b).unwrap();
    assert_eq!(b[0], 2);
    vmo.commit_page(2, MMUFlags::WRITE).unwrap();
    VMObjectTrait::swap_in_all(&*vmo).unwrap();
    assert_eq!(
        disk.locked.load(Ordering::Relaxed),
        0,
        "a disk read under the family lock"
    );
    assert_eq!(disk.unlocked.load(Ordering::Relaxed), 3);
    assert_eq!(disk.ram.kept(), 0, "a slot outlived its page");
    for page in 0..3 {
        vmo.read(page * PAGE_SIZE, &mut b).unwrap();
        assert_eq!(b[0], page as u8 + 1);
    }
    *disk.watched.lock().unwrap() = None;
    swap_store::set_store(None);
}

#[test]
fn a_page_on_disk_let_go_of_during_its_read_is_not_put_back() {
    let (disk, vmo, _serial) = on_disk(1);
    // As if the read had been made and the page decommitted meanwhile: the
    // staged frame must not land where the page no longer is.
    let mut staged = None;
    let mut first = true;
    let ret = vmo.filling(|range_changes| {
        if first {
            first = false;
            return vmo.commit_page_locked(0, MMUFlags::READ, range_changes);
        }
        vmo.decommit(0, PAGE_SIZE).unwrap();
        staged = Some(());
        vmo.commit_page_locked(0, MMUFlags::READ, range_changes)
    });
    assert!(staged.is_some());
    assert_eq!(
        ret.unwrap(),
        kernel_hal::mem::ZERO_FRAME.paddr(),
        "a page decommitted while it was read came back with its old bytes"
    );
    assert_eq!(disk.ram.kept(), 0);
    *disk.watched.lock().unwrap() = None;
    swap_store::set_store(None);
}

/// A store in front of a disk, as `swap_disk`'s zswap front: each page is
/// in memory when `may_block` is asked, and its writer puts it on the disk
/// and lets the copy in memory go right after that answer. Its loads are
/// counted as made with or without the family lock of `watched` held.
struct Racing {
    disk: Disk,
    /// Slots whose copy in memory went after `may_block` said no.
    gone: StdMutex<alloc::collections::BTreeSet<u64>>,
}

impl SwapStore for Racing {
    fn store(&self, src: PhysAddr) -> Option<u64> {
        self.disk.store(src)
    }
    fn load(&self, slot: u64, dst: PhysAddr) -> ZxResult {
        self.disk.load(slot, dst)
    }
    fn free(&self, slot: u64) {
        self.gone.lock().unwrap().remove(&slot);
        self.disk.free(slot)
    }
    fn may_block(&self, slot: u64) -> bool {
        // In memory now; on the disk an instant later.
        !self.gone.lock().unwrap().insert(slot)
    }
    fn load_now(&self, slot: u64, dst: PhysAddr) -> Option<ZxResult> {
        if self.gone.lock().unwrap().contains(&slot) {
            return None;
        }
        Some(self.disk.load(slot, dst))
    }
}

/// `may_block` and the load after it are two looks at the store: a page
/// that went to the disk between them was read with the family lock held
/// (interrupts off, a spin lock) as if it were still in memory.
#[test]
fn a_page_that_reaches_the_disk_after_may_block_is_read_with_no_lock_held() {
    let serial = swap_store::ram::serial();
    let store = Arc::new(Racing {
        disk: Disk {
            ram: RamStore::default(),
            watched: StdMutex::new(None),
            locked: AtomicUsize::new(0),
            unlocked: AtomicUsize::new(0),
        },
        gone: StdMutex::new(Default::default()),
    });
    swap_store::set_store(Some(store.clone() as Arc<dyn SwapStore>));
    let vmo = VMObjectPaged::new(3);
    for page in 0..3 {
        vmo.write(page * PAGE_SIZE, &[page as u8 + 1]).unwrap();
    }
    assert_eq!(vmo.swap_out(0, 3).unwrap(), 3);
    *store.disk.watched.lock().unwrap() = Some(vmo.clone());
    let mut b = [0];
    vmo.read(0, &mut b).unwrap();
    assert_eq!(b[0], 1);
    vmo.commit_page(1, MMUFlags::WRITE).unwrap();
    VMObjectTrait::swap_in_all(&*vmo).unwrap();
    assert_eq!(
        store.disk.locked.load(Ordering::Relaxed),
        0,
        "a disk read under the family lock"
    );
    assert_eq!(store.disk.unlocked.load(Ordering::Relaxed), 3);
    assert_eq!(store.disk.ram.kept(), 0, "a slot outlived its page");
    for page in 0..3 {
        vmo.read(page * PAGE_SIZE, &mut b).unwrap();
        assert_eq!(b[0], page as u8 + 1);
    }
    *store.disk.watched.lock().unwrap() = None;
    swap_store::set_store(None);
    drop(serial);
}

/// A swap-out collects the mappings of the object, takes `WRITE` away
/// from them and later unmaps them. A mapping made in between (an `mremap`
/// that moves the memory installs entries for every committed frame at
/// once) was reached by neither: its entries, writable, went on pointing at
/// frames the swap-out freed.
#[test]
fn a_mapping_made_during_a_swap_out_is_not_left_onto_freed_frames() {
    let _swap = install(RamStore::default());
    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = anon(2);
    let rw = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
    vmar.map_at(0, vmo.clone(), 0, 2 * PAGE_SIZE, rw).unwrap();
    let base = vmar.addr();
    for page in 0..2 {
        vmar.handle_page_fault(base + page * PAGE_SIZE, MMUFlags::WRITE)
            .unwrap();
    }
    let to = base + 0x10_0000;
    let moved = {
        let vmar = vmar.clone();
        move || {
            let at = vmar
                .remap_within(
                    base,
                    2 * PAGE_SIZE,
                    2 * PAGE_SIZE,
                    true,
                    Some(to),
                    0,
                    usize::MAX,
                )
                .unwrap();
            assert_eq!(at, to);
        }
    };
    *AFTER_WRITERS_STOPPED.lock() = Some(alloc::boxed::Box::new(moved));
    let gone = vmo.swap_out(0, 2).unwrap();
    assert!(AFTER_WRITERS_STOPPED.lock().is_none(), "the hook never ran");
    let mapping = vmar.find_mapping(to).unwrap();
    for page in 0..2 {
        if let Ok((paddr, _, _)) = mapping.query_vaddr(to + page * PAGE_SIZE) {
            assert_eq!(
                vmo.committed_paddr(page),
                Some(paddr),
                "page {page} is mapped onto a frame the object no longer holds ({gone} went out)"
            );
        }
    }
    for page in 0..2 {
        assert_eq!(vmo.test_read(page), page as u8 + 1);
    }
}

/// A fault that found no frame and the reclaim worker sweep the same object
/// from the same hand. When the worker moved out the pages the fault's
/// sweep had just found idle, the sweep counted them as its own and
/// stopped: nothing moved, and the fault went to the OOM killer with the
/// swap nearly empty.
#[test]
fn a_sweep_whose_pages_another_took_goes_on_to_the_next_idle_ones() {
    let _swap = install(RamStore::default());
    let vmo = anon(8);
    let other = vmo.clone();
    *BEFORE_RUN_OUT.lock() = Some(alloc::boxed::Box::new(move || {
        assert_eq!(other.swap_out(0, 2).unwrap(), 2);
    }));
    let (gone, _) = vmo.swap_out_idle(2).unwrap();
    assert!(BEFORE_RUN_OUT.lock().is_none(), "the hook never ran");
    assert_eq!(gone, 2, "the sweep stopped at pages it did not move");
    assert!(vmo.committed_paddr(2).is_none() && vmo.committed_paddr(3).is_none());
    assert!(vmo.committed_paddr(4).is_some());
    for page in 0..8 {
        assert_eq!(vmo.test_read(page), page as u8 + 1);
    }
}
