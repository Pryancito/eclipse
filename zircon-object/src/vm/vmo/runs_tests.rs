//! Runs of a huge-page object and the pins on them (`runs.rs`).
use super::*;

/// One run of `pages` pages, holding 7 in its first byte.
fn one_run(pages: usize) -> (Arc<VmObject>, Arc<VmObject>) {
    let run = VmObject::new_paged(pages);
    run.test_write(0, 7);
    let vmo = VmObject::new_runs(alloc::vec![Some(run.clone())], pages, None).unwrap();
    (vmo, run)
}

/// A hole punch over a pinned huge page (an `io_uring` ring or a device
/// buffer in a hugetlbfs file) let the run go: the pool saw it held by
/// nobody and gave it to the next process, while the pinner went on
/// writing its frames. The run stays until it is unpinned.
#[test]
fn a_forget_keeps_a_pinned_run_until_it_is_unpinned() {
    let (vmo, run) = one_run(2);
    vmo.pin(PAGE_SIZE, PAGE_SIZE).unwrap();
    vmo.forget_range(0, 2);
    assert!(
        Arc::strong_count(&run) > 1,
        "a pinned run went back to its pool"
    );
    assert!(vmo.committed_paddr(1).is_some());
    vmo.unpin(PAGE_SIZE, PAGE_SIZE).unwrap();
    vmo.forget_range(0, 2);
    assert_eq!(Arc::strong_count(&run), 1, "an unpinned run stayed");
    assert!(vmo.committed_paddr(0).is_none());
}

/// Pins are counted by page: a run pinned twice over parts of it and
/// unpinned once is still pinned.
#[test]
fn a_run_stays_pinned_until_its_last_page_is_unpinned() {
    let (vmo, run) = one_run(4);
    vmo.pin(0, 2 * PAGE_SIZE).unwrap();
    vmo.pin(3 * PAGE_SIZE, 1).unwrap();
    vmo.unpin(0, 2 * PAGE_SIZE).unwrap();
    vmo.forget_range(0, 4);
    assert!(Arc::strong_count(&run) > 1, "one page was still pinned");
    vmo.unpin(3 * PAGE_SIZE, 1).unwrap();
    vmo.forget_range(0, 4);
    assert_eq!(Arc::strong_count(&run), 1);
}
