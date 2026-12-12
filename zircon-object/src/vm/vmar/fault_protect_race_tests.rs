//! A fault reads the page's protection, commits the page with no mapping
//! lock held, and installs the PTE later. An `mprotect` that runs in between
//! finds no PTE to change -- so the install must not use the protection it
//! read before, or it hands back the access `mprotect` just took away.
use super::tests::{hook_turn, FaultPublishHookGuard, Release, FAULT_PUBLISH_HOOK};
use super::*;
use std::{
    sync::{mpsc, Mutex as StdMutex},
    time::Duration,
};

/// Takes a fault at `fault_at`, stops it where the publish hook fires for
/// `addr` (between its commit and its PTE install), runs `meanwhile`, and
/// lets it go.
fn with_fault_stalled(
    vmar: &Arc<VmAddressRegion>,
    addr: VirtAddr,
    access: MMUFlags,
    fault_at: VirtAddr,
    meanwhile: impl FnOnce(),
) {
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
        let vmar = vmar.clone();
        s.spawn(move || {
            let _ = vmar.handle_page_fault(fault_at, access);
        });
        reached_rx.recv_timeout(Duration::from_secs(60)).unwrap();
        meanwhile();
        drop(release);
    });
}

#[test]
fn write_fault_does_not_undo_a_concurrent_mprotect_read_only() {
    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = VmObject::new_paged(1);
    vmar.map_at(0, vmo, 0, PAGE_SIZE, MMUFlags::READ | MMUFlags::WRITE)
        .unwrap();
    let addr = vmar.addr();
    let mapping = vmar.find_mapping(addr).unwrap();
    with_fault_stalled(&vmar, addr, MMUFlags::WRITE, addr, || {
        vmar.protect(addr, PAGE_SIZE, MMUFlags::READ).unwrap();
    });
    if let Ok((_, flags, _)) = mapping.query_vaddr(addr) {
        assert!(
            !flags.contains(MMUFlags::WRITE),
            "the write fault installed a writable PTE on a page mprotect had made read-only"
        );
    }
    // And the retry is refused, as a write to a read-only page is.
    assert_eq!(
        vmar.handle_page_fault(addr, MMUFlags::WRITE),
        Err(ZxError::ACCESS_DENIED)
    );
}

#[test]
fn fault_around_does_not_map_a_page_mprotect_made_inaccessible() {
    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = VmObject::new_paged(2);
    vmo.test_write(1, 7);
    vmar.map_at(0, vmo, 0, 2 * PAGE_SIZE, MMUFlags::READ | MMUFlags::WRITE)
        .unwrap();
    let addr = vmar.addr();
    let guard = addr + PAGE_SIZE;
    let mapping = vmar.find_mapping(addr).unwrap();
    // The read fault on page 0 commits page 1 by fault-around, and page 1
    // turns PROT_NONE (a guard page) before fault-around installs it.
    with_fault_stalled(&vmar, guard, MMUFlags::READ, addr, || {
        vmar.protect(guard, PAGE_SIZE, MMUFlags::empty()).unwrap();
    });
    if let Ok((_, flags, _)) = mapping.query_vaddr(guard) {
        assert!(
            !flags.contains(MMUFlags::READ),
            "a PROT_NONE page kept a readable PTE"
        );
    }
}
