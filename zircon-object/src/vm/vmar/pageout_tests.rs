//! `MADV_PAGEOUT` and `MADV_COLD` (`pageout.rs`).
use super::*;
use crate::vm::swap::ram::{install, serial, RamStore};

fn rw() -> MMUFlags {
    MMUFlags::READ | MMUFlags::WRITE
}

/// A private anonymous object of `n` pages, page `i` holding `i + 1`.
fn anon(n: usize) -> Arc<VmObject> {
    let vmo = VmObject::new_paged(n);
    vmo.set_anon_private();
    for page in 0..n {
        vmo.test_write(page, page as u8 + 1);
    }
    vmo
}

fn in_ram(vmo: &VmObject) -> Vec<bool> {
    (0..vmo.len() / PAGE_SIZE)
        .map(|p| vmo.committed_paddr(p).is_some())
        .collect()
}

#[test]
fn pageout_sends_the_pages_of_the_range_and_no_others() {
    let swap = install(RamStore::default());
    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = anon(4);
    // Mapped from VMO page 1 on: address page k shows VMO page k + 1.
    vmar.map_at(0, vmo.clone(), PAGE_SIZE, 3 * PAGE_SIZE, rw())
        .unwrap();
    let base = vmar.addr();
    assert_eq!(vmar.madv_pageout(base + PAGE_SIZE, PAGE_SIZE), 1);
    assert_eq!(in_ram(&vmo), [true, true, false, true]);
    assert_eq!(swap.store.kept(), 1);
    assert_eq!(swap.store.loads(), 0);
    assert_eq!(vmo.test_read(2), 3, "the page came back with its bytes");
}

#[test]
fn pageout_crosses_mappings_and_sub_regions() {
    let swap = install(RamStore::default());
    let vmar = VmAddressRegion::new_root_zircon();
    let a = anon(2);
    let b = anon(2);
    vmar.map_at(0, a.clone(), 0, 2 * PAGE_SIZE, rw()).unwrap();
    let sub = vmar
        .allocate_at(
            2 * PAGE_SIZE,
            2 * PAGE_SIZE,
            VmarFlags::CAN_MAP_RXW | VmarFlags::SPECIFIC,
            PAGE_SIZE,
        )
        .unwrap();
    sub.map_at(0, b.clone(), 0, 2 * PAGE_SIZE, rw()).unwrap();
    let base = vmar.addr();
    // From the second page of `a` to the first of `b`.
    assert_eq!(vmar.madv_pageout(base + PAGE_SIZE, 2 * PAGE_SIZE), 2);
    assert_eq!(in_ram(&a), [true, false]);
    assert_eq!(in_ram(&b), [false, true]);
    assert_eq!(swap.store.kept(), 2);
    assert_eq!((a.test_read(1), b.test_read(0)), (2, 1));
}

#[test]
fn pageout_moves_nothing_without_a_store_or_for_memory_not_the_processs_own() {
    {
        let _serial = serial();
        let vmar = VmAddressRegion::new_root_zircon();
        let vmo = anon(1);
        vmar.map_at(0, vmo.clone(), 0, PAGE_SIZE, rw()).unwrap();
        let base = vmar.addr();
        assert_eq!(vmar.madv_pageout(base, PAGE_SIZE), 0, "no swapon");
        assert_eq!(in_ram(&vmo), [true]);
    }

    let swap = install(RamStore::default());
    let shared = anon(1);
    shared.set_share_on_fork();
    let plain = VmObject::new_paged(1);
    plain.test_write(0, 1);
    let vmar = VmAddressRegion::new_root_zircon();
    vmar.map_at(0, shared.clone(), 0, PAGE_SIZE, rw()).unwrap();
    vmar.map_at(PAGE_SIZE, plain.clone(), 0, PAGE_SIZE, rw())
        .unwrap();
    assert_eq!(vmar.madv_pageout(vmar.addr(), 2 * PAGE_SIZE), 0);
    assert_eq!((in_ram(&shared), in_ram(&plain)), (vec![true], vec![true]));
    assert_eq!(swap.store.kept(), 0);
}

#[test]
fn cold_keeps_every_page_where_it_is() {
    let _swap = install(RamStore::default());
    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = anon(2);
    vmar.map_at(0, vmo.clone(), 0, 2 * PAGE_SIZE, rw()).unwrap();
    vmar.handle_page_fault(vmar.addr(), MMUFlags::WRITE)
        .unwrap();
    vmar.madv_cold(vmar.addr(), 2 * PAGE_SIZE);
    assert_eq!(in_ram(&vmo), [true, true], "COLD is not PAGEOUT");
    assert_eq!((vmo.test_read(0), vmo.test_read(1)), (1, 2));
}
