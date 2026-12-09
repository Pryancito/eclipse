//! `committed_pages_in_range`: what `/proc/<pid>/statm`, `/proc/memhogs`
//! and the OOM badness count, for every mapping of a process.
//!
//! It was a tree lookup per page of the window, holes included: a browser
//! that reserves gigabytes it never touches made every read of a process's
//! `statm` walk millions of pages, and a monitor that reads it for each
//! process (`top`, the `sysinfo` crate) kept a CPU at 100 % for a second.
use super::*;

/// A big object with a few pages committed, far apart.
fn sparse(pages: usize, committed: &[usize]) -> Arc<VmObject> {
    let vmo = VmObject::new_paged(pages);
    for &p in committed {
        vmo.write(p * PAGE_SIZE, &[1]).unwrap();
    }
    vmo
}

#[test]
fn counts_only_the_committed_pages_inside_the_window() {
    let vmo = sparse(4096, &[0, 7, 1000, 4095]);
    assert_eq!(vmo.committed_pages_in_range(0, 4096), 4);
    assert_eq!(vmo.committed_pages_in_range(1, 4095), 2);
    assert_eq!(vmo.committed_pages_in_range(7, 8), 1);
    assert_eq!(vmo.committed_pages_in_range(8, 1000), 0);
    assert_eq!(vmo.committed_pages_in_range(5, 5), 0);
    assert_eq!(vmo.committed_pages_in_range(9, 3), 0, "an empty window");
    // Past the end clamps, as before.
    assert_eq!(vmo.committed_pages_in_range(4000, 1 << 40), 1);
}

#[test]
fn a_huge_mostly_empty_window_is_counted_without_visiting_every_page() {
    // 64 GiB of address space, two pages touched: at one lookup per page
    // this is 16 M lookups, seconds in a debug build.
    let pages = 16 << 20;
    let vmo = sparse(pages, &[3, pages - 1]);
    let start = std::time::Instant::now();
    for _ in 0..100 {
        assert_eq!(vmo.committed_pages_in_range(0, pages), 2);
    }
    assert!(
        start.elapsed() < std::time::Duration::from_secs(1),
        "100 counts of a 16 M-page window took {:?}",
        start.elapsed()
    );
}

#[test]
fn a_child_still_counts_what_its_parent_lends_and_its_own_copies() {
    let parent = sparse(64, &[1, 2, 40]);
    let child = parent.create_child(false, 0, 64 * PAGE_SIZE).unwrap();
    let own_before = child.committed_pages_in_range(0, 64);
    // A write of the child gives it a page of its own; the count must not
    // count that page twice (own and lent).
    child.write(2 * PAGE_SIZE, &[9]).unwrap();
    child.write(10 * PAGE_SIZE, &[9]).unwrap();
    let after = child.committed_pages_in_range(0, 64);
    assert!(after >= own_before, "{} < {}", after, own_before);
    assert!(
        after <= own_before + 2,
        "page 2 counted twice: {} -> {}",
        own_before,
        after
    );
    assert_eq!(child.committed_pages_in_range(10, 11), 1);
}
