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

/// A source that hands out fresh runs of `pages` pages and counts what it
/// is told: how many runs it made and how many first uses it heard of.
struct Counting {
    pages: usize,
    keep: bool,
    fills: core::sync::atomic::AtomicUsize,
    touches: core::sync::atomic::AtomicUsize,
}

impl Counting {
    fn new(pages: usize, keep: bool) -> Arc<Self> {
        Arc::new(Counting {
            pages,
            keep,
            fills: Default::default(),
            touches: Default::default(),
        })
    }
    fn counts(&self) -> (usize, usize) {
        use core::sync::atomic::Ordering::Relaxed;
        (self.fills.load(Relaxed), self.touches.load(Relaxed))
    }
}

impl RunSource for Counting {
    fn fill(&self, _i: usize) -> Option<Arc<VmObject>> {
        self.fills
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        Some(VmObject::new_paged(self.pages))
    }
    fn touched(&self, _run: &Arc<VmObject>) {
        self.touches
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    fn keeps_unseen(&self) -> bool {
        self.keep
    }
}

fn two_runs_from(src: &Arc<Counting>) -> Arc<VmObject> {
    VmObject::new_runs(
        alloc::vec![None, None],
        src.pages,
        Some(src.clone() as Arc<dyn RunSource>),
    )
    .unwrap()
}

/// A punch that covers only part of a huge page keeps the page: Linux
/// zeroes the part (`hugetlbfs_zero_partial_page`) and frees only the huge
/// pages the range covers whole. Rounding the first run down dropped the
/// run the range starts inside, data of the pages before the hole included.
#[test]
fn a_forget_over_part_of_a_run_keeps_that_run() {
    let src = Counting::new(4, false);
    let vmo = two_runs_from(&src);
    vmo.test_write(0, 9);
    vmo.test_write(4, 5);
    vmo.forget_range(1, 7);
    assert!(
        vmo.committed_paddr(0).is_some(),
        "the run the hole starts in went"
    );
    assert_eq!(vmo.test_read(0), 9);
    assert!(
        vmo.committed_paddr(4).is_none(),
        "the run covered whole stayed"
    );
    vmo.forget_range(0, 3);
    assert!(
        vmo.committed_paddr(0).is_some(),
        "the run the hole ends in went"
    );
}

/// A run given back and made again is a new huge page, and its first use
/// is told again: the pool marks the page it is given as used from that
/// call (`HugePages_Rsvd` / `Free`), so a slot still marked as touched from
/// the page before left the new one counted as free while mapped.
#[test]
fn a_run_made_again_after_a_forget_is_told_as_used_again() {
    let src = Counting::new(2, false);
    let vmo = two_runs_from(&src);
    vmo.test_write(0, 1);
    vmo.test_write(1, 2);
    assert_eq!(
        src.counts(),
        (1, 1),
        "one run made, its first use told once"
    );
    vmo.forget_range(0, 2);
    vmo.test_write(0, 3);
    assert_eq!(src.counts(), (2, 2), "the new run's first use was not told");
}

/// The resident count of a range that starts inside a run counts that
/// run's pages from the start on (`/proc/<pid>/smaps` of a mapping that
/// begins past a huge page's first page, `mincore`).
#[test]
fn the_resident_count_of_a_range_starting_inside_a_run_counts_that_run() {
    let src = Counting::new(4, false);
    let vmo = two_runs_from(&src);
    vmo.test_write(0, 1);
    assert_eq!(vmo.committed_pages_in_range(1, 8), 3);
    assert_eq!(vmo.committed_pages_in_range(2, 3), 1);
    assert_eq!(vmo.committed_pages_in_range(5, 8), 0);
    vmo.test_write(4, 1);
    assert_eq!(vmo.committed_pages_in_range(6, 8), 2);
}

/// `forget_unseen` drops the runs no mapping shows, unless the source keeps
/// them (a hugetlbfs file's own pages outlive every mapping of them).
#[test]
fn unseen_runs_go_unless_their_source_keeps_them() {
    for keep in [false, true] {
        let src = Counting::new(2, keep);
        let vmo = two_runs_from(&src);
        vmo.test_write(0, 1);
        vmo.test_write(2, 1);
        assert_eq!(vmo.forget_unseen(0, 4), !keep);
        let left = vmo.committed_pages_in_range(0, 4);
        assert_eq!(left, if keep { 4 } else { 0 }, "keep = {}", keep);
    }
}
