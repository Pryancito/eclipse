//! [`walk_mapped`](super::walk_mapped) looks a mapping up once, however many
//! pages of it a range covers.

use super::{span_at, walk_by, walk_mapped, PAGE_SIZE};
use alloc::sync::Arc;
use kernel_hal::MMUFlags;
use linux_object::error::LxError;
use zircon_object::vm::{VmAddressRegion, VmObject};

/// An anonymous mapping of `pages` at `base` in a fresh address space. Under
/// libos that is the host's, so the bases here are far above the ones the
/// other walk tests use (they run at the same time).
fn mapped(base: usize, pages: usize) -> (Arc<VmAddressRegion>, usize) {
    let vmar = VmAddressRegion::new_root();
    let addr = vmar.addr() + base;
    map_at(&vmar, base, pages);
    (vmar, addr)
}

fn map_at(vmar: &Arc<VmAddressRegion>, base: usize, pages: usize) {
    vmar.map_ext_min(
        Some(base),
        VmObject::new_paged(pages),
        0,
        pages * PAGE_SIZE,
        MMUFlags::RXW,
        MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
        false,
        false,
        false,
        0,
    )
    .unwrap();
}

#[test]
fn a_walk_looks_each_mapping_up_once_not_each_page() {
    // 1 GiB, never touched: what a V8 cage or a PartitionAlloc pool
    // looks like when it is madvised. A page at a time this was 262144
    // lookups; one per mapping it is one.
    let pages = (1 << 30) / PAGE_SIZE;
    let (vmar, addr) = mapped(0x60_0000_0000, pages);
    let len = pages * PAGE_SIZE;
    let mut n = 0;
    let mut counted = |at| {
        n += 1;
        span_at(&vmar, at)
    };
    assert_eq!(walk_by(addr, addr + len, &mut counted), Ok(0));
    // A range that runs past the end: one lookup for the mapping, one
    // for the hole that ends the walk.
    assert_eq!(
        walk_by(addr, addr + len + 4 * PAGE_SIZE, &mut counted),
        Err(LxError::ENOMEM)
    );
    assert_eq!(n, 3);
}

#[test]
fn a_walk_crosses_from_one_mapping_into_the_next() {
    let (vmar, addr) = mapped(0x70_0000_0000, 2);
    map_at(&vmar, 0x70_0000_0000 + 2 * PAGE_SIZE, 3);
    assert_eq!(
        walk_mapped(&vmar, addr + PAGE_SIZE, addr + 5 * PAGE_SIZE),
        Ok(0)
    );
    assert_eq!(
        walk_mapped(&vmar, addr + PAGE_SIZE, addr + 6 * PAGE_SIZE),
        Err(LxError::ENOMEM)
    );
}
