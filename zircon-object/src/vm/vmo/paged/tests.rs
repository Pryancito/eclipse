use super::*;

#[test]
fn read_write() {
    let vmo = VmObject::new_paged(2);
    super::super::tests::read_write(&*vmo);
}

#[test]
fn create_child() {
    let vmo = VmObject::new_paged(1);
    let child_vmo = vmo.create_child(false, 0, PAGE_SIZE).unwrap();

    // write to parent and make sure clone doesn't see it
    vmo.test_write(0, 1);
    assert_eq!(vmo.test_read(0), 1);
    assert_eq!(child_vmo.test_read(0), 0);

    // write to clone and make sure parent doesn't see it
    child_vmo.test_write(0, 2);
    assert_eq!(vmo.test_read(0), 1);
    assert_eq!(child_vmo.test_read(0), 2);
}

/// A backing source that counts how it is read: page by page
/// (`fill_page`) or by range (`fill_range`), and what each range asked
/// for. Page `i` of the source reads as byte `i`.
struct CountingSource {
    pages: usize,
    page_reads: AtomicUsize,
    range_reads: AtomicUsize,
    ranges: Mutex<Vec<(usize, usize)>>,
    /// Only `fill_page`: the default `fill_range` loop then applies.
    pages_only: bool,
}

impl CountingSource {
    fn new(pages: usize, pages_only: bool) -> Arc<Self> {
        Arc::new(Self {
            pages,
            page_reads: AtomicUsize::new(0),
            range_reads: AtomicUsize::new(0),
            ranges: Mutex::new(Vec::new()),
            pages_only,
        })
    }
    fn page_reads(&self) -> usize {
        self.page_reads.load(Ordering::Relaxed)
    }
    fn range_reads(&self) -> usize {
        self.range_reads.load(Ordering::Relaxed)
    }
    fn ranges(&self) -> Vec<(usize, usize)> {
        self.ranges.lock().clone()
    }
}

impl FrameFiller for CountingSource {
    fn source_len(&self) -> usize {
        self.pages * PAGE_SIZE
    }
    fn fill_page(&self, offset: usize, buf: &mut [u8]) {
        self.page_reads.fetch_add(1, Ordering::Relaxed);
        if offset < self.source_len() {
            buf.fill((offset / PAGE_SIZE) as u8);
        }
    }
    fn fill_range(&self, offset: usize, buf: &mut [u8]) {
        if self.pages_only {
            // What a source that only knows `fill_page` gets.
            for (i, chunk) in buf.chunks_mut(PAGE_SIZE).enumerate() {
                self.fill_page(offset + i * PAGE_SIZE, chunk);
            }
            return;
        }
        self.range_reads.fetch_add(1, Ordering::Relaxed);
        self.ranges.lock().push((offset, buf.len()));
        for (i, chunk) in buf.chunks_mut(PAGE_SIZE).enumerate() {
            let off = offset + i * PAGE_SIZE;
            if off < self.source_len() {
                chunk.fill((off / PAGE_SIZE) as u8);
            }
        }
    }
}

fn page_byte(vmo: &VmObject, page: usize) -> u8 {
    let mut b = [0u8; 1];
    vmo.read(page * PAGE_SIZE, &mut b).unwrap();
    b[0]
}

/// The point of `prefill`: a fault's 16-page window costs the source ONE
/// read, and every commit inside the window afterwards is a hit.
#[test]
fn prefill_reads_the_whole_window_with_one_source_read() {
    let src = CountingSource::new(32, false);
    let vmo = VmObject::new_paged_cache(32, src.clone());
    vmo.prefill(0, 16);
    assert_eq!(src.range_reads(), 1);
    assert_eq!(src.ranges(), vec![(0, 16 * PAGE_SIZE)]);
    assert_eq!(src.page_reads(), 0, "no page-by-page reads");
    assert_eq!(vmo.committed_pages_in_range(0, 32), 16);
    for page in 0..16 {
        vmo.commit_page(page, MMUFlags::READ).unwrap();
        assert_eq!(page_byte(&vmo, page), page as u8, "page {page}");
    }
    assert_eq!(
        (src.range_reads(), src.page_reads()),
        (1, 0),
        "the commits inside a prefilled window must not touch the source"
    );
    // Outside the window the source is still read on demand.
    vmo.commit_page(20, MMUFlags::READ).unwrap();
    assert_eq!(page_byte(&vmo, 20), 20);
    assert_eq!(src.page_reads(), 1);
}

/// Supplied pages are resident without the source being read, and a
/// page that was already there keeps what it held.
#[test]
fn supplied_pages_are_resident_and_the_source_is_not_read() {
    let src = CountingSource::new(32, false);
    let vmo = VmObject::new_paged_cache(32, src.clone());
    vmo.commit_page(1, MMUFlags::READ).unwrap();
    let reads = (src.range_reads(), src.page_reads());
    vmo.supply(0, &vec![0xAAu8; 3 * PAGE_SIZE]);
    assert_eq!(vmo.committed_pages_in_range(0, 32), 3);
    assert_eq!(page_byte(&vmo, 0), 0xAA);
    assert_eq!(page_byte(&vmo, 1), 1, "the resident page is kept");
    assert_eq!(page_byte(&vmo, 2), 0xAA);
    assert_eq!((src.range_reads(), src.page_reads()), reads);
    // Past the end of the object nothing is taken. The counter clamps to
    // the object, so it cannot see a page supplied past the end: only a
    // lookup of that page answers for it.
    vmo.supply(31, &vec![0xBBu8; 2 * PAGE_SIZE]);
    assert_eq!(vmo.committed_pages_in_range(0, 32), 4);
    assert_eq!(page_byte(&vmo, 31), 0xBB);
    assert!(
        vmo.committed_paddr(32).is_none(),
        "a page past the end of the object was supplied"
    );
}

/// Pages already resident are neither re-read nor replaced: the read
/// spans the missing pages only, and a page that was written keeps what
/// was written.
#[test]
fn prefill_reads_only_the_span_of_missing_pages_and_keeps_the_resident_ones() {
    let src = CountingSource::new(32, false);
    let vmo = VmObject::new_paged_cache(32, src.clone());
    vmo.commit_page(0, MMUFlags::WRITE).unwrap();
    vmo.write(0, &[0xee]).unwrap();
    vmo.commit_page(15, MMUFlags::READ).unwrap();
    assert_eq!(src.page_reads(), 2);
    vmo.prefill(0, 16);
    assert_eq!(src.ranges(), vec![(PAGE_SIZE, 14 * PAGE_SIZE)]);
    assert_eq!(vmo.committed_pages_in_range(0, 16), 16);
    assert_eq!(page_byte(&vmo, 0), 0xee, "a resident page was replaced");
    assert_eq!(page_byte(&vmo, 1), 1);
    assert_eq!(page_byte(&vmo, 14), 14);
    // One missing page is left to the commit that follows: there is no
    // batch to gain, and a range read would cost an allocation.
    vmo.commit_page(16, MMUFlags::READ).unwrap();
    vmo.commit_page(18, MMUFlags::READ).unwrap();
    let before = src.range_reads();
    vmo.prefill(16, 3);
    assert_eq!(src.range_reads(), before);
    assert_eq!(vmo.committed_pages_in_range(17, 18), 0);
}

/// The window is clipped to the object and to the source: nothing is
/// read past either, and the pages past the source stay uncommitted
/// (they are the zero tail a commit hands out on its own).
#[test]
fn prefill_stops_at_the_end_of_the_source_and_of_the_object() {
    let src = CountingSource::new(5, false);
    let vmo = VmObject::new_paged_cache(8, src.clone());
    vmo.prefill(2, 16);
    assert_eq!(src.ranges(), vec![(2 * PAGE_SIZE, 3 * PAGE_SIZE)]);
    assert_eq!(vmo.committed_pages_in_range(0, 8), 3);
    assert_eq!(vmo.committed_pages_in_range(2, 5), 3);
    // Entirely past the source, or past the object: nothing at all.
    vmo.prefill(5, 16);
    vmo.prefill(8, 16);
    vmo.prefill(usize::MAX / PAGE_SIZE, 16);
    assert_eq!(src.range_reads(), 1);
    assert_eq!(vmo.committed_pages_in_range(0, 8), 3);
}

/// A `MAP_PRIVATE` file mapping is a borrower with no source of its own;
/// its prefill lands in the page cache it borrows from, at the borrowed
/// offset, and the borrower's commits then resolve to those frames.
#[test]
fn a_borrower_prefills_the_page_cache_it_borrows_from() {
    let src = CountingSource::new(32, false);
    let cache = VmObject::new_paged_cache(32, src.clone());
    let borrower = VmObject::new_paged_borrowing(8, cache.clone(), 4 * PAGE_SIZE);
    borrower.prefill(0, 16);
    assert_eq!(src.ranges(), vec![(4 * PAGE_SIZE, 16 * PAGE_SIZE)]);
    assert_eq!(cache.committed_pages_in_range(4, 20), 16);
    assert_eq!(
        borrower.committed_pages_in_range(0, 8),
        0,
        "a borrower owns no clean pages"
    );
    let paddr = borrower.commit_page(0, MMUFlags::READ).unwrap();
    assert_eq!(Some(paddr), cache.committed_paddr(4));
    assert_eq!(page_byte(&borrower, 0), 4);
    assert_eq!((src.range_reads(), src.page_reads()), (1, 0));
    // Past the cache: nothing. Two pages of this borrower are inside the
    // cache and the rest are not, so a run that starts at page 2 begins
    // exactly at its end, and one that starts at page 3 begins beyond it
    // -- which is a length that has gone round, not a short read.
    let long = VmObject::new_paged_borrowing(8, cache.clone(), 30 * PAGE_SIZE);
    long.prefill(2, 16);
    long.prefill(3, 16);
    assert_eq!(src.range_reads(), 1);
    assert_eq!(cache.committed_pages_in_range(20, 32), 0);
}

/// After a fork the source lives in the hidden parent and the leaf
/// resolves through it page by page as before: prefill does nothing there
/// rather than reaching into a node it does not own.
#[test]
fn prefill_is_a_no_op_below_a_hidden_parent() {
    let src = CountingSource::new(32, false);
    let vmo = VmObject::new_paged_with_source(32, src.clone());
    let child = vmo.create_child(false, 0, 32 * PAGE_SIZE).unwrap();
    child.prefill(0, 16);
    vmo.prefill(0, 16);
    assert_eq!(src.range_reads(), 0);
    child.commit_page(3, MMUFlags::READ).unwrap();
    assert_eq!(page_byte(&child, 3), 3);
    assert_eq!(src.page_reads(), 1);
}

/// A source that only implements `fill_page` is still batched by the
/// trait's default loop: same pages resident, same contents.
#[test]
fn a_source_without_a_range_read_is_prefilled_page_by_page() {
    let src = CountingSource::new(32, true);
    let vmo = VmObject::new_paged_cache(32, src.clone());
    vmo.prefill(0, 16);
    assert_eq!(src.page_reads(), 16);
    assert_eq!(vmo.committed_pages_in_range(0, 16), 16);
    assert_eq!(page_byte(&vmo, 9), 9);
    // And an object with no source at all has nothing to prefill.
    let anon = VmObject::new_paged(32);
    anon.prefill(0, 16);
    assert_eq!(anon.committed_pages_in_range(0, 32), 0);
}

/// A source that, while it is read, uses the objects it is told to --
/// what a read that waits for a served disk lets another task of the CPU
/// do. Each use takes that object's family lock, so with the lock still
/// held by the read the re-entrancy tripwire fires (or the test hangs).
/// Page `i` reads as byte `i + 1`, and `bump` makes the next read return
/// a different byte after reporting a change to `watch`, as a `write(2)`
/// landing in the middle of the read would.
struct ProbeSource {
    pages: usize,
    reads: AtomicUsize,
    touch: Mutex<Vec<alloc::sync::Weak<VmObject>>>,
    add: core::sync::atomic::AtomicU8,
    bump: Mutex<Option<alloc::sync::Weak<VmObject>>>,
}

impl ProbeSource {
    fn new(pages: usize) -> Arc<Self> {
        Arc::new(Self {
            pages,
            reads: AtomicUsize::new(0),
            touch: Mutex::new(Vec::new()),
            add: core::sync::atomic::AtomicU8::new(1),
            bump: Mutex::new(None),
        })
    }
    fn touch(&self, vmo: &Arc<VmObject>) {
        self.touch.lock().push(Arc::downgrade(vmo));
    }
    fn reads(&self) -> usize {
        self.reads.load(Ordering::Relaxed)
    }
}

impl FrameFiller for ProbeSource {
    fn source_len(&self) -> usize {
        self.pages * PAGE_SIZE
    }
    fn fill_page(&self, offset: usize, buf: &mut [u8]) {
        self.reads.fetch_add(1, Ordering::Relaxed);
        let touch: Vec<_> = self
            .touch
            .lock()
            .iter()
            .filter_map(|w| w.upgrade())
            .collect();
        for vmo in &touch {
            let _ = vmo.len();
            let _ = vmo.committed_pages_in_range(0, 1);
        }
        let add = self.add.load(Ordering::Relaxed);
        if let Some(watch) = self.bump.lock().take().and_then(|w| w.upgrade()) {
            // The file changes after this read took its bytes.
            self.add.store(add + 100, Ordering::Relaxed);
            watch.note_source_change();
        }
        if offset < self.source_len() {
            buf.fill((offset / PAGE_SIZE) as u8 + add);
        }
    }
}

/// The bug that stopped a machine whose root is on a served NVMe disk:
/// a page read from its file with its family's lock held. Every way a
/// page reaches its source is tried here with a source that takes the
/// locks it must not find taken.
#[test]
fn a_page_is_read_from_its_source_with_no_lock_of_its_family_held() {
    let src = ProbeSource::new(8);
    let cache = VmObject::new_paged_cache(8, src.clone());
    src.touch(&cache);
    // A fault on the cache (MAP_SHARED) and a read(2) of it.
    cache.commit_page(0, MMUFlags::READ).unwrap();
    assert_eq!(page_byte(&cache, 0), 1);
    assert_eq!(page_byte(&cache, 1), 2);
    // A borrower (MAP_PRIVATE): neither its lock nor the cache's.
    let borrower = VmObject::new_paged_borrowing(4, cache.clone(), 2 * PAGE_SIZE);
    src.touch(&borrower);
    assert_eq!(
        borrower.commit_page(0, MMUFlags::READ).unwrap(),
        cache.committed_paddr(2).unwrap()
    );
    borrower.commit_page(1, MMUFlags::WRITE).unwrap();
    assert_eq!(page_byte(&borrower, 1), 4);
    assert_eq!(page_byte(&cache, 3), 4);
    // The fault-around read.
    cache.prefill(4, 4);
    assert_eq!(cache.committed_pages_in_range(4, 8), 4);
    assert_eq!(page_byte(&cache, 6), 7);
    // Below a hidden parent, which holds the source after a fork.
    let private = VmObject::new_paged_with_source(8, src.clone());
    src.touch(&private);
    let child = private.create_child(false, 0, 8 * PAGE_SIZE).unwrap();
    src.touch(&child);
    child.commit_page(5, MMUFlags::WRITE).unwrap();
    assert_eq!(page_byte(&child, 5), 6);
    assert_eq!(page_byte(&private, 5), 6);
    // A mapping's eager commit, which does not run its closure again.
    let eager = VmObject::new_paged_with_source(8, src.clone());
    src.touch(&eager);
    let mut got = Vec::new();
    eager
        .commit_pages_with(&mut |commit| {
            for i in 0..3 {
                got.push(commit(i, MMUFlags::READ)?);
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(got.len(), 3);
    assert_eq!(Some(got[2]), eager.committed_paddr(2));
    assert_eq!(page_byte(&eager, 2), 3);
}

/// A read that took its bytes before a write to the file finished is
/// not kept: the page is read again, and holds what the write left.
#[test]
fn a_page_read_while_its_source_changes_is_read_again() {
    let src = ProbeSource::new(4);
    let cache = VmObject::new_paged_cache(4, src.clone());
    *src.bump.lock() = Some(Arc::downgrade(&cache));
    cache.commit_page(1, MMUFlags::READ).unwrap();
    assert_eq!(page_byte(&cache, 1), 102);
    assert_eq!(src.reads(), 2);
}

/// `zero` over whole pages of a file-backed object commits them only to
/// drop them: it must not read them, or each run would read again what
/// the one before dropped. The partial pages at the two ends are read
/// and keep their other bytes.
#[test]
fn zeroing_whole_pages_of_a_file_does_not_read_them() {
    let src = ProbeSource::new(4);
    let vmo = VmObject::new_paged_with_source(4, src.clone());
    vmo.zero(100, 3 * PAGE_SIZE).unwrap();
    assert_eq!(src.reads(), 2, "only the two partial pages");
    let mut b = [0u8; 1];
    vmo.read(99, &mut b).unwrap();
    assert_eq!(b[0], 1);
    vmo.read(100, &mut b).unwrap();
    assert_eq!(b[0], 0);
    vmo.read(3 * PAGE_SIZE + 99, &mut b).unwrap();
    assert_eq!(b[0], 0);
    vmo.read(3 * PAGE_SIZE + 100, &mut b).unwrap();
    assert_eq!(b[0], 4);
}

#[test]
fn fork_copy_lazy() {
    struct Filler;
    impl FrameFiller for Filler {
        fn source_len(&self) -> usize {
            2 * PAGE_SIZE
        }
        fn fill_page(&self, offset: usize, buf: &mut [u8]) {
            buf.fill(if offset == 0 { 0xaa } else { 0xbb });
        }
    }
    let vmo = VmObject::new_paged_with_source(2, Arc::new(Filler));
    // Touch (and modify) only page 0; page 1 stays uncommitted.
    vmo.commit_page(0, MMUFlags::WRITE).unwrap();
    vmo.test_write(0, 1);

    let child = vmo.fork_copy().unwrap();
    // The committed page was copied with the parent's modification…
    assert_eq!(child.test_read(0), 1);
    // …and further parent writes don't leak into the child (independent frame).
    vmo.test_write(0, 7);
    assert_eq!(child.test_read(0), 1);
    // The untouched page still demand-fills from the shared source.
    let mut buf = [0u8; 1];
    child.read(PAGE_SIZE, &mut buf).unwrap();
    assert_eq!(buf[0], 0xbb);
}

/// Copy-on-write accounting across a parent and two snapshots of it: each
/// first write commits exactly one page, and in the VMO that wrote, not in
/// a sibling and not in the parent.
///
/// It was `#[ignore] // FIXME` with no reason given. The only explanation was
/// in `vmo/mod.rs`, which blamed `physical::tests::read_write` for writing
/// through a raw paddr that could be ZERO_FRAME. That test now owns its
/// frames (`PhysFrame::new_contiguous`), so the cause is gone. The global
/// `vmo_page_bytes()` delta it also compared is left out: that counter is
/// the whole test binary's, and a parallel test moves it (see
/// `range_bound_tests::a_commit_past_the_end_allocates_nothing`).
#[test]
fn zero_page_write() {
    let vmo0 = VmObject::new_paged(1);
    let vmo1 = vmo0.create_child(false, 0, PAGE_SIZE).unwrap();
    let vmo2 = vmo0.create_child(false, 0, PAGE_SIZE).unwrap();
    let vmos = [vmo0, vmo1, vmo2];

    // no committed pages
    for vmo in &vmos {
        assert_eq!(vmo.get_info().committed_bytes, 0);
    }

    // copy-on-write
    for i in 0..3 {
        vmos[i].test_write(0, i as u8);
        for j in 0..3 {
            assert_eq!(vmos[j].test_read(0), if j <= i { j as u8 } else { 0 });
            assert_eq!(
                vmos[j].get_info().committed_bytes as usize,
                if j <= i { PAGE_SIZE } else { 0 }
            );
        }
    }
}

/// `VmoClone2TestCase.ObjMemAccounting` and `OffsetTest2`, on the
/// scaled figure: a shared page is half each side's, a forked page is
/// its forker's, and a snapshot's snapshots share their grandparent's
/// pages with the original by halves once the middle one is gone. And
/// the cousin's data: the snapshot's snapshot still reads what it saw.
/// A page read three ways is a third of a page each, and the third of
/// a byte left over is reported in the fraction field, in the units the
/// core tests read it in (`VmoClone2TestCase.Overflow`): a whole byte is
/// `1 << 63`.
#[test]
fn a_third_of_a_byte_is_reported_in_units_of_two_to_the_minus_63() {
    let vmo = VmObject::new_paged(1);
    vmo.test_write(0, 1);
    let clone = vmo.create_child(false, 0, PAGE_SIZE).unwrap();
    let clone2 = clone.create_child(false, 0, PAGE_SIZE).unwrap();
    for v in [&vmo, &clone, &clone2] {
        let info = v.get_info();
        assert_eq!(info.populated_scaled_bytes as usize, PAGE_SIZE / 3);
        assert_eq!(
            info.populated_fractional_scaled_bytes,
            0x8000_0000_0000_0000u64 / 3
        );
        assert_eq!(
            info.committed_fractional_scaled_bytes,
            0x8000_0000_0000_0000u64 / 3
        );
    }
    drop(clone2);
    for v in [&vmo, &clone] {
        let info = v.get_info();
        assert_eq!(info.populated_scaled_bytes as usize, PAGE_SIZE / 2);
        assert_eq!(info.populated_fractional_scaled_bytes, 0);
    }
}

/// A child's offset is counted from the root of its tree, and a chain
/// of offsets whose sum wraps around is refused where the wrap happens,
/// at `create_child` or at `set_size` (`VmoClone2TestCase.NoAccumulatedOverflow`).
#[test]
fn an_offset_that_wraps_counted_from_the_root_is_invalid() {
    let vmo = VmObject::new_paged(0);
    let child1 = vmo.create_child(false, 0xffff_ffff_ffff_8000, 0).unwrap();
    assert_eq!(
        child1.create_child(false, 0x8000, 0).err(),
        Some(ZxError::INVALID_ARGS)
    );
    let child2 = child1.create_child(true, 0x4000, 0).unwrap();
    assert_eq!(child2.set_len(0x8000).err(), Some(ZxError::INVALID_ARGS));
    assert!(child2.set_len(0x2000).is_ok());
}

#[test]
fn a_shared_page_is_split_equally_between_the_vmos_that_read_it() {
    let scaled = |vmo: &Arc<VmObject>| vmo.get_info().populated_scaled_bytes as usize;
    let vmo = VmObject::new_paged(2);
    vmo.test_write(0, 1);
    vmo.test_write(1, 1);
    assert_eq!(scaled(&vmo), 2 * PAGE_SIZE);
    let clone = vmo.create_child(false, 0, 2 * PAGE_SIZE).unwrap();
    assert_eq!((scaled(&vmo), scaled(&clone)), (PAGE_SIZE, PAGE_SIZE));
    // The original forks page 0: that one is its own, the old one is the
    // clone's alone, and page 1 stays shared.
    vmo.test_write(0, 2);
    assert_eq!(
        (scaled(&vmo), scaled(&clone)),
        (3 * PAGE_SIZE / 2, 3 * PAGE_SIZE / 2)
    );
    clone.test_write(1, 2);
    assert_eq!(
        (scaled(&vmo), scaled(&clone)),
        (2 * PAGE_SIZE, 2 * PAGE_SIZE)
    );

    // OffsetTest2: four pages; a clone of pages 1..4; two clones of that
    // one covering its pages 0..2 and 2..3; the middle clone writes its
    // page 1 and is closed.
    let vmo = VmObject::new_paged(4);
    for i in 0..4 {
        vmo.test_write(i, i as u8 + 1);
    }
    let offset_clone = vmo.create_child(false, PAGE_SIZE, 3 * PAGE_SIZE).unwrap();
    let clone1 = offset_clone.create_child(false, 0, 2 * PAGE_SIZE).unwrap();
    let clone2 = offset_clone
        .create_child(false, 2 * PAGE_SIZE, PAGE_SIZE)
        .unwrap();
    offset_clone.test_write(1, 9);
    drop(offset_clone);
    assert_eq!((clone1.test_read(0), clone1.test_read(1)), (2, 3));
    assert_eq!(clone2.test_read(0), 4);
    assert_eq!(
        vmo.test_read(2),
        3,
        "the original lost the page its grandchild forked"
    );
    assert_eq!(scaled(&vmo), 5 * PAGE_SIZE / 2, "1 + 1/2 + 1/2 + 1/2");
    assert_eq!(scaled(&clone1), PAGE_SIZE, "1/2 + 1/2");
    assert_eq!(scaled(&clone2), PAGE_SIZE / 2);
    drop(clone1);
    assert_eq!(scaled(&vmo), 7 * PAGE_SIZE / 2, "1 + 1 + 1 + 1/2");
    assert_eq!(scaled(&clone2), PAGE_SIZE / 2);
    assert_eq!(clone2.test_read(0), 4);
    drop(clone2);
    assert_eq!(scaled(&vmo), 4 * PAGE_SIZE);
    assert_eq!(vmo.test_read(3), 4);
    assert_ne!(vmo.get_info().populated_fractional_scaled_bytes, u64::MAX);
}

#[test]
fn overflow() {
    let vmo0 = VmObject::new_paged(2);
    vmo0.test_write(0, 1);
    let vmo1 = vmo0.create_child(false, 0, 2 * PAGE_SIZE).unwrap();
    vmo1.test_write(1, 2);
    let vmo2 = vmo1.create_child(false, 0, 3 * PAGE_SIZE).unwrap();
    vmo2.test_write(2, 3);
    assert_eq!(vmo0.get_info().committed_bytes as usize, PAGE_SIZE);
    assert_eq!(vmo1.get_info().committed_bytes as usize, PAGE_SIZE);
    assert_eq!(vmo2.get_info().committed_bytes as usize, PAGE_SIZE);
}

#[test]
fn many_clones() {
    const N: usize = 4;
    let old: u8 = 0xa;
    let new: u8 = 0xb;
    let permutations = [
        [0, 1, 2, 3],
        [0, 1, 3, 2],
        [0, 2, 1, 3],
        [0, 2, 3, 1],
        [0, 3, 1, 2],
        [0, 3, 2, 1],
        [1, 0, 2, 3],
        [1, 0, 3, 2],
        [1, 2, 0, 3],
        [1, 2, 3, 0],
        [1, 3, 0, 2],
        [1, 3, 2, 0],
        [2, 1, 0, 3],
        [2, 1, 3, 0],
        [2, 0, 1, 3],
        [2, 0, 3, 1],
        [2, 3, 1, 0],
        [2, 3, 0, 1],
        [3, 1, 2, 0],
        [3, 1, 0, 2],
        [3, 2, 1, 0],
        [3, 2, 0, 1],
        [3, 0, 1, 2],
        [3, 0, 2, 1],
    ];
    for i in 0..24 {
        let vmo0 = VmObject::new_paged(1);
        vmo0.write(0, &[old]).unwrap();
        let vmo1 = vmo0.create_child(false, 0, PAGE_SIZE).unwrap();
        let vmo2 = vmo0.create_child(false, 0, PAGE_SIZE).unwrap();
        let vmo3 = vmo1.create_child(false, 0, PAGE_SIZE).unwrap();
        let vmos: [Arc<VmObject>; 4] = [vmo0.clone(), vmo1.clone(), vmo2.clone(), vmo3.clone()];
        let mut write: [bool; 4] = [false; 4];
        let perm = permutations[i];
        println!("{:?}", perm);
        for j in 0..N {
            println!("j = {}, write = {}", j, perm[j]);
            vmos[perm[j]].write(0, &[new]).unwrap();
            write[perm[j]] = true;
            let mut buf: [u8; 1] = [0];
            for k in 0..N {
                vmos[k].read(0, &mut buf).unwrap();
                println!("vmo[{}] = {:x}", k, buf[0]);
                if write[k] {
                    assert!(buf[0] == new);
                } else {
                    assert!(buf[0] == old);
                }
                buf[0] = 0;
            }
        }
    }
}

impl VmObject {
    pub fn test_write(&self, page: usize, value: u8) {
        self.write(page * PAGE_SIZE, &[value]).unwrap();
    }

    pub fn test_read(&self, page: usize) -> u8 {
        let mut buf = [0; 1];
        self.read(page * PAGE_SIZE, &mut buf).unwrap();
        buf[0]
    }
}

/// `read` and `write` had no bound at all: a read four pages into a
/// one-page object answered `Ok(())` after resolving page 4 through the
/// demand-zero path, and the matching write would have allocated a frame
/// at an index `len()` says does not exist, where nothing ever frees it.
#[test]
fn a_range_outside_the_object_is_refused_by_the_object() {
    let vmo = VmObject::new_paged(1);
    let mut buf = [0u8; 8];
    assert_eq!(vmo.len(), PAGE_SIZE);
    assert_eq!(vmo.read(PAGE_SIZE - 8, &mut buf), Ok(()));

    assert_eq!(
        vmo.read(4 * PAGE_SIZE, &mut buf),
        Err(ZxError::OUT_OF_RANGE)
    );
    assert_eq!(
        vmo.read(PAGE_SIZE - 7, &mut buf),
        Err(ZxError::OUT_OF_RANGE)
    );
    assert_eq!(vmo.write(PAGE_SIZE, &[1u8; 1]), Err(ZxError::OUT_OF_RANGE));
    assert_eq!(
        vmo.committed_pages_in_range(0, 1),
        0,
        "a refused read must not have committed anything"
    );
}

/// The three range operations share one shape of bound, and all three of
/// them have to survive a sum that wraps -- `zx_vmo_op_range(ZX_VMO_OP_
/// ZERO)` passes `offset` and `len` through from userspace untouched.
#[test]
fn a_range_whose_end_wraps_is_refused_too() {
    let vmo = VmObject::new_paged(2);
    let mut buf = [0u8; 8];
    assert_eq!(
        vmo.read(usize::MAX - 3, &mut buf),
        Err(ZxError::OUT_OF_RANGE)
    );
    assert_eq!(
        vmo.write(usize::MAX - 3, &[0u8; 8]),
        Err(ZxError::OUT_OF_RANGE)
    );
    assert_eq!(vmo.zero(usize::MAX - 3, 8), Err(ZxError::OUT_OF_RANGE));
    assert_eq!(
        vmo.zero(usize::MAX - PAGE_SIZE + 1, 2 * PAGE_SIZE),
        Err(ZxError::OUT_OF_RANGE)
    );
    // The whole object is still in range.
    assert_eq!(vmo.zero(0, 2 * PAGE_SIZE), Ok(()));
}

/// `align_log2` is an absolute log2, so 0 is not "page alignment": the
/// frame allocator is handed `align_log2 - PAGE_SIZE_LOG2`, and anything
/// below the page shift made that underflow. `sys_vmo_create_contiguous`
/// maps 0 to `PAGE_SIZE_LOG2` and rejects the rest, but it is the only
/// caller that knows, and it is two crates away.
#[test]
fn a_contiguous_vmo_takes_an_absolute_log2_alignment() {
    assert!(VmObject::new_contiguous(1, PAGE_SIZE_LOG2).is_ok());
    assert!(VmObject::new_contiguous(1, PAGE_SIZE_LOG2 + 1).is_ok());
    assert_eq!(
        VmObject::new_contiguous(1, 0).err(),
        Some(ZxError::INVALID_ARGS)
    );
    assert_eq!(
        VmObject::new_contiguous(1, PAGE_SIZE_LOG2 - 1).err(),
        Some(ZxError::INVALID_ARGS)
    );
}

/// Counting pages is a question, not a command: asking about pages the
/// object does not have answers zero. It used to assert, and the caller
/// that runs on every `/proc/<pid>/status` read carries a hand-written
/// clamp and an early return purely to stay out of that assertion.
#[test]
fn counting_pages_past_the_end_answers_zero_instead_of_panicking() {
    let vmo = VmObject::new_paged(2);
    vmo.commit_page(0, MMUFlags::WRITE).unwrap();
    assert_eq!(vmo.committed_pages_in_range(0, 2), 1);
    assert_eq!(vmo.committed_pages_in_range(0, 64), 1);
    assert_eq!(vmo.committed_pages_in_range(2, 64), 0);
    assert_eq!(vmo.committed_pages_in_range(64, 65), 0);
    assert_eq!(vmo.committed_pages_in_range(64, 8), 0);
}

/// A copy-on-write family checked against a model of what each object must
/// read, through random snapshots of sub-ranges, writes and drops.
///
/// The hand-written cases above each pin one shape; the collapse of a hidden
/// node (`remove_child` -> `replace_child` on the grandparent ->
/// `release_unwanted_pages_in_parent`) has a branch per combination of which
/// sibling is gone, which ranges overlap and which side already copied a
/// page, and most of those were reached by no test at all (the 2026-11-25
/// coverage run: `replace_child`'s range filter, split-frame move and owner
/// walk at 0 %). A wrong branch there is a process reading another one's
/// page after a fork, so here every live object is read back after every
/// step, and the lone survivor of each family is checked for frames it can
/// no longer see.
mod cow_model {
    use super::*;

    /// What one live object must read: `None` is a page nothing ever wrote
    /// (reads as zero, and must not be charged to anyone).
    struct Model {
        vmo: Arc<VmObject>,
        pages: Vec<Option<u8>>,
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            // xorshift64*: deterministic, so a failing seed is a repro.
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    fn check(live: &[Model], seed: u64, step: usize) {
        for (n, m) in live.iter().enumerate() {
            for (p, want) in m.pages.iter().enumerate() {
                let got = m.vmo.test_read(p);
                assert_eq!(
                    got,
                    want.unwrap_or(0),
                    "seed {} step {}: object {} page {}",
                    seed,
                    step,
                    n,
                    p
                );
            }
        }
    }

    fn run(seed: u64, steps: usize) {
        let mut rng = Rng(seed | 1);
        let root_pages = 1 + rng.below(6);
        let mut live = vec![Model {
            vmo: VmObject::new_paged(root_pages),
            pages: vec![None; root_pages],
        }];
        let mut value = 1u8;
        for step in 0..steps {
            match rng.below(10) {
                // Snapshot a sub-range of a live object.
                0..=2 if live.len() < 8 => {
                    let i = rng.below(live.len());
                    let len = live[i].pages.len();
                    let off = rng.below(len);
                    let n = 1 + rng.below(len - off);
                    let vmo = live[i]
                        .vmo
                        .create_child(false, off * PAGE_SIZE, n * PAGE_SIZE)
                        .unwrap();
                    let pages = live[i].pages[off..off + n].to_vec();
                    live.push(Model { vmo, pages });
                }
                // Write one page of one object.
                0..=6 => {
                    let i = rng.below(live.len());
                    let p = rng.below(live[i].pages.len());
                    value = value.wrapping_add(1).max(1);
                    live[i].vmo.test_write(p, value);
                    live[i].pages[p] = Some(value);
                }
                // Drop one object (never the last).
                _ if live.len() > 1 => {
                    let i = rng.below(live.len());
                    live.swap_remove(i);
                }
                _ => {}
            }
            check(&live, seed, step);
        }
        // Down to one survivor, in a random order: every collapse on the way.
        while live.len() > 1 {
            let i = rng.below(live.len());
            live.swap_remove(i);
            check(&live, seed, steps);
        }
        let last = &live[0];
        let written = last.pages.iter().filter(|p| p.is_some()).count();
        let committed = last.vmo.get_info().committed_bytes as usize;
        // Alone, it is charged whole for every frame it reads. A page it
        // reads as written must be one of them; anything above that is a
        // frame the collapse kept that no one can reach any more.
        assert!(
            committed <= last.pages.len() * PAGE_SIZE,
            "seed {}: {} committed bytes in a {}-page object",
            seed,
            committed,
            last.pages.len()
        );
        assert!(
            committed >= written * PAGE_SIZE,
            "seed {}: {} committed bytes, {} pages written",
            seed,
            committed,
            written
        );
    }

    #[test]
    fn random_families_read_what_the_model_says() {
        for seed in 0..3000u64 {
            run(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) + 7, 60);
        }
    }

    /// The shape `replace_child`'s range filter is for: a hidden node whose
    /// two children each see only part of it, collapsing under a grandparent.
    #[test]
    fn a_collapse_under_a_grandparent_keeps_only_what_the_survivors_read() {
        let a = VmObject::new_paged(4);
        for p in 0..4 {
            a.test_write(p, 0x10 + p as u8);
        }
        // a -> H1(a', b); a' -> H2(a'', c), each child a sub-range.
        let b = a.create_child(false, PAGE_SIZE, 2 * PAGE_SIZE).unwrap();
        let c = a.create_child(false, 2 * PAGE_SIZE, 2 * PAGE_SIZE).unwrap();
        b.test_write(0, 0xb0);
        a.test_write(2, 0xa2);
        drop(a);
        // c alone above H2's range: what it reads must survive both merges.
        assert_eq!(c.test_read(0), 0x12);
        assert_eq!(c.test_read(1), 0x13);
        assert_eq!(b.test_read(0), 0xb0);
        assert_eq!(b.test_read(1), 0x12);
        drop(b);
        assert_eq!(c.test_read(0), 0x12);
        assert_eq!(c.test_read(1), 0x13);
        assert_eq!(c.get_info().committed_bytes as usize, 2 * PAGE_SIZE);
    }
}
/// A process that forks twice, writes a page and exits: both children must
/// still read the page as it was at their fork. On master the second child
/// read zeros -- the original page went to the first child alone when the
/// parent's hidden node collapsed (see `replace_child`).
#[test]
fn two_forks_then_the_parent_writes_and_exits() {
    let a = VmObject::new_paged(1);
    a.test_write(0, 0x10);
    let b = a.create_child(false, 0, PAGE_SIZE).unwrap();
    let c = a.create_child(false, 0, PAGE_SIZE).unwrap();
    a.test_write(0, 0xa0);
    drop(a);
    assert_eq!(b.test_read(0), 0x10);
    assert_eq!(c.test_read(0), 0x10);
}

/// `committed_paddrs` answers what `committed_paddr` of each page would,
/// in order, a buffer at a time, and says where to go on from.
#[test]
fn committed_pages_are_handed_out_a_buffer_at_a_time() {
    let vmo = VmObject::new_paged(16);
    for page in [1, 3, 4, 9, 15] {
        vmo.commit_page(page, MMUFlags::WRITE).unwrap();
    }
    assert!(vmo.committed_paddr(2).is_none());
    let one = |p| vmo.committed_paddr(p).unwrap();
    let mut out = [(0, 0, false); 2];
    assert_eq!(vmo.committed_paddrs(0, 16, &mut out), (2, 4));
    assert_eq!(out, [(1, one(1), false), (3, one(3), false)]);
    assert_eq!(vmo.committed_paddrs(4, 16, &mut out), (2, 15));
    assert_eq!(out, [(4, one(4), false), (9, one(9), false)]);
    assert_eq!(vmo.committed_paddrs(15, 16, &mut out).0, 1);
    assert_eq!(vmo.committed_paddrs(15, 16, &mut out), (1, 16));
    // A window that stops short leaves out what is past it.
    let mut wide = [(0, 0, false); 8];
    assert_eq!(vmo.committed_paddrs(2, 9, &mut wide), (2, 9));
    assert_eq!(&wide[..2], &[(3, one(3), false), (4, one(4), false)]);
    assert_eq!(vmo.committed_paddrs(5, 9, &mut wide), (0, 9));
    assert_eq!(vmo.committed_paddrs(9, 9, &mut wide), (0, 9));
}

/// `fork_copy` copies in batches, one turn of the family lock each: every
/// committed page of every batch, the last short one included, reaches the
/// child, and no page the parent never touched is made up.
#[test]
fn fork_copy_spans_batches() {
    let pages = 3 * FORK_COPY_BATCH + 5;
    let vmo = VmObject::new_paged(pages + 10);
    for i in 0..pages {
        if i % 7 != 3 {
            vmo.test_write(i, (i % 251) as u8 + 1);
        }
    }
    let child = vmo.fork_copy().unwrap();
    for i in 0..pages + 10 {
        let mut b = [0u8; 1];
        child.read(i * PAGE_SIZE, &mut b).unwrap();
        let want = if i < pages && i % 7 != 3 {
            (i % 251) as u8 + 1
        } else {
            0
        };
        assert_eq!(b[0], want, "page {}", i);
    }
    assert_eq!(
        child.committed_pages_in_range(0, pages + 10),
        vmo.committed_pages_in_range(0, pages + 10)
    );
}

/// `zx_vmo_create_child` passes the user's offset through unrounded: an
/// unaligned one is an error for that call, not a kernel panic.
#[test]
fn an_unaligned_child_offset_is_refused() {
    let vmo = VmObject::new_paged(2);
    assert_eq!(
        vmo.create_child(false, 1, PAGE_SIZE).map(|_| ()),
        Err(ZxError::INVALID_ARGS)
    );
    assert_eq!(
        vmo.create_child(false, 0, PAGE_SIZE + 1).map(|_| ()),
        Err(ZxError::INVALID_ARGS)
    );
    assert!(vmo.create_child(false, PAGE_SIZE, PAGE_SIZE).is_ok());
}

/// Two pages is what a batched read is for, and the threshold sits on
/// that line: a window of exactly two, and a window of three where
/// exactly two pages are missing, are each read in one go. A window one
/// page shorter than that is left to the commit that follows, which the
/// test above covers; this one holds the line from the other side.
#[test]
fn a_window_of_exactly_two_missing_pages_is_read_in_one_go() {
    let src = CountingSource::new(32, false);
    let vmo = VmObject::new_paged_cache(32, src.clone());
    vmo.prefill(0, 2);
    assert_eq!(src.ranges(), vec![(0, 2 * PAGE_SIZE)]);
    assert_eq!(vmo.committed_pages_in_range(0, 2), 2);
    assert_eq!(page_byte(&vmo, 1), 1);
    // Three pages with the middle one already resident: still two
    // missing, still one read, and it spans both ends.
    vmo.commit_page(5, MMUFlags::READ).unwrap();
    vmo.prefill(4, 3);
    assert_eq!(
        src.ranges(),
        vec![(0, 2 * PAGE_SIZE), (4 * PAGE_SIZE, 3 * PAGE_SIZE)]
    );
    assert_eq!(vmo.committed_pages_in_range(4, 7), 3);
    assert_eq!(page_byte(&vmo, 6), 6);
}

/// `committed_paddrs` answers with how many pages it reported and where
/// the next question starts. That second answer is a cursor a caller
/// walks with, so it can never land below the range it asked about --
/// not when there is no room to report into, and not when the range is
/// empty -- or the walk goes round again on the same pages.
#[test]
fn the_cursor_of_committed_paddrs_never_lands_below_the_range_asked_for() {
    let vmo = VmObject::new_paged(8);
    vmo.commit_page(5, MMUFlags::WRITE).unwrap();
    let mut out = [(0usize, 0usize, false); 4];
    assert_eq!(vmo.committed_paddrs(0, 8, &mut out), (1, 8));
    assert_eq!(out[0].0, 5);
    // No room to report into: nothing is reported, and the cursor is the
    // end of the range asked for, not the first page that was found.
    assert_eq!(vmo.committed_paddrs(0, 8, &mut []), (0, 8));
    // An empty range: the cursor is the higher of its two ends.
    assert_eq!(vmo.committed_paddrs(5, 3, &mut out), (0, 5));
}

/// A source whose read uses the object it is read for: a write that
/// lands on a page of the window, and a truncation that puts the rest of
/// the window past the end. Neither reports a changed source, so the
/// pages the read brought back still go in -- which is the point.
struct MeddlingSource {
    pages: usize,
    meddle: Mutex<Option<alloc::sync::Weak<VmObject>>>,
}

impl MeddlingSource {
    fn new(pages: usize) -> Arc<Self> {
        Arc::new(Self {
            pages,
            meddle: Mutex::new(None),
        })
    }
}

impl FrameFiller for MeddlingSource {
    fn source_len(&self) -> usize {
        self.pages * PAGE_SIZE
    }
    fn fill_page(&self, offset: usize, buf: &mut [u8]) {
        if offset < self.source_len() {
            buf.fill((offset / PAGE_SIZE) as u8);
        }
    }
    fn fill_range(&self, offset: usize, buf: &mut [u8]) {
        // Once, and with no lock of this source held: the two calls below
        // take the object's family lock and read this source again.
        let meddle = self.meddle.lock().take();
        if let Some(vmo) = meddle.and_then(|w| w.upgrade()) {
            vmo.write(PAGE_SIZE, &[0xCC]).unwrap();
            vmo.set_len(2 * PAGE_SIZE).unwrap();
        }
        for (i, chunk) in buf.chunks_mut(PAGE_SIZE).enumerate() {
            let off = offset + i * PAGE_SIZE;
            if off < self.source_len() {
                chunk.fill((off / PAGE_SIZE) as u8);
            }
        }
    }
}

/// The pages a prefill read go into the object AS IT IS when the read
/// comes back, not as it was when the window was planned: a page that
/// became resident meanwhile keeps what was put there, and a page that
/// the object no longer has is dropped. The counter cannot witness the
/// second one -- it clamps to the object -- so the page is looked up.
#[test]
fn a_prefill_puts_its_pages_in_the_object_the_read_came_back_to() {
    let src = MeddlingSource::new(32);
    let vmo = VmObject::new_paged_cache(4, src.clone());
    *src.meddle.lock() = Some(Arc::downgrade(&vmo));
    vmo.prefill(0, 4);
    assert_eq!(vmo.len(), 2 * PAGE_SIZE, "the source did not truncate");
    assert_eq!(
        page_byte(&vmo, 1),
        0xCC,
        "the page a write had landed on was filled over"
    );
    assert_eq!(page_byte(&vmo, 0), 0);
    assert!(
        vmo.committed_paddr(2).is_none() && vmo.committed_paddr(3).is_none(),
        "a page past the end the object now has was filled in"
    );
}

/// What a snapshot reads through its parent stops at the window that
/// parent lends it, and so does what it is charged for. The pages a
/// resizable snapshot grows past that window are its own demand-zero
/// tail, read by nobody else -- and so are the pages a snapshot OF that
/// snapshot can reach through its own window but no ancestor lends.
/// Charging them as shared is what `VmoClone2TestCase.OffsetTest2`
/// polls on for ever.
#[test]
fn the_pages_past_the_window_an_ancestor_lends_are_read_by_nobody() {
    let scaled = |vmo: &Arc<VmObject>| vmo.get_info().populated_scaled_bytes as usize;
    let vmo = VmObject::new_paged(4);
    for i in 0..4 {
        vmo.test_write(i, 1);
    }
    // Two of the four pages are lent to the snapshot, each read by two.
    let snap = vmo.create_child(true, 0, 2 * PAGE_SIZE).unwrap();
    assert_eq!(scaled(&snap), PAGE_SIZE);
    assert_eq!(scaled(&vmo), 3 * PAGE_SIZE);
    // Growing the snapshot does not grow what its parent lends it.
    snap.set_len(4 * PAGE_SIZE).unwrap();
    assert_eq!(snap.len(), 4 * PAGE_SIZE);
    assert_eq!(
        scaled(&snap),
        PAGE_SIZE,
        "the tail it grew itself is nobody else's"
    );
    // A snapshot of that snapshot reaches four pages of its own parent,
    // and the window between the two of them is still two pages: the
    // pages above it are read through nothing, however far up a walk
    // that did not stop could go.
    let snap2 = snap.create_child(true, 0, 4 * PAGE_SIZE).unwrap();
    let third = 2 * (PAGE_SIZE / 3);
    assert_eq!(scaled(&snap2), third);
    assert_eq!(scaled(&snap), third);
    assert_eq!(scaled(&vmo), third + 2 * PAGE_SIZE);
}

/// Shrinking a snapshot drops its own pages and tells its parent which of
/// them it no longer reads -- the ones its window reaches, and only
/// those. A page its window never covered is not its parent's to release
/// on its word: the sibling that reads it is still reading it.
#[test]
fn shrinking_a_snapshot_gives_back_only_the_pages_its_window_reaches() {
    let vmo = VmObject::new_paged(4);
    for i in 0..4 {
        vmo.test_write(i, 1);
    }
    let snap = vmo.create_child(true, 0, 2 * PAGE_SIZE).unwrap();
    // Grown past the two pages it is lent, then cut back below them: the
    // page at the far end of the window is the one on the line.
    snap.set_len(4 * PAGE_SIZE).unwrap();
    snap.set_len(PAGE_SIZE).unwrap();
    assert_eq!(snap.len(), PAGE_SIZE);
    for i in 0..4 {
        assert_eq!(
            vmo.test_read(i),
            1,
            "page {i} of the original was given away with the snapshot's tail"
        );
    }
    assert_eq!(snap.test_read(0), 1, "the page it kept");
    let scaled = |vmo: &Arc<VmObject>| vmo.get_info().populated_scaled_bytes as usize;
    assert_eq!(scaled(&snap), PAGE_SIZE / 2);
    assert_eq!(scaled(&vmo), 7 * PAGE_SIZE / 2);
}

/// What a window of a snapshot has committed in it: the pages of its own,
/// plus the ones it still reads through its parent -- and only those
/// INSIDE the window asked about. A count is asked for a window and has
/// to answer for that window and not for everything the object can reach:
/// `/proc/<pid>/statm` asks once per mapping, and a mapping's window is
/// mostly holes.
#[test]
fn counting_a_window_of_a_snapshot_answers_for_that_window_only() {
    let vmo = VmObject::new_paged(4);
    for i in 0..4 {
        vmo.test_write(i, 1);
    }
    let snap = vmo.create_child(true, 0, 4 * PAGE_SIZE).unwrap();
    // Nothing of its own yet: those four pages are the original's.
    assert_eq!(snap.committed_pages_in_range(0, 4), 0);
    // The original writes two of them, which splits those two: the
    // snapshot reads the frames they were and is charged for them.
    vmo.test_write(0, 2);
    vmo.test_write(1, 2);
    assert_eq!(snap.committed_pages_in_range(0, 4), 2);
    assert_eq!(
        snap.committed_pages_in_range(0, 1),
        1,
        "the count of one page counted every page the snapshot can reach"
    );
    assert_eq!(snap.committed_pages_in_range(1, 2), 1);
    assert_eq!(snap.committed_pages_in_range(2, 4), 0);
    assert_eq!(snap.committed_pages_in_range(1, 1), 0);
    assert_eq!(
        snap.test_read(0),
        1,
        "the snapshot still reads the old page"
    );
}

/// A copying fork is refused for each of its reasons ON ITS OWN. They are
/// four conditions in one `if`, and a test that trips several at once
/// cannot tell which one answered -- nor notice when one stops being
/// asked at all.
#[test]
fn a_copying_fork_is_refused_for_each_reason_on_its_own() {
    // A child of someone: its pages are not all its own to copy.
    let vmo = VmObject::new_paged(2);
    let child = vmo.create_child(false, 0, 2 * PAGE_SIZE).unwrap();
    assert_eq!(child.fork_copy().err(), Some(ZxError::NOT_SUPPORTED));

    // A pinned page: a device holds that address.
    let vmo = VmObject::new_paged(2);
    vmo.commit_page(0, MMUFlags::READ).unwrap();
    vmo.pin(0, PAGE_SIZE).unwrap();
    assert_eq!(vmo.fork_copy().err(), Some(ZxError::NOT_SUPPORTED));

    // A cache policy that is not the ordinary one.
    let vmo = VmObject::new_paged(2);
    vmo.set_cache_policy(CachePolicy::Uncached).unwrap();
    assert_eq!(vmo.fork_copy().err(), Some(ZxError::NOT_SUPPORTED));

    // Contiguous pages: the copy would not be contiguous.
    let vmo = VmObject::new_contiguous(2, 12).unwrap();
    assert_eq!(vmo.fork_copy().err(), Some(ZxError::NOT_SUPPORTED));

    // And one with none of the four reasons is copied, bytes and all.
    let vmo = VmObject::new_paged(2);
    vmo.test_write(1, 7);
    let copy = vmo.fork_copy().unwrap();
    assert_eq!(copy.test_read(1), 7);
}

/// A cache policy may be set while pages are already committed only when
/// the policy it is leaving is the ordinary one: that is the transition
/// the device drivers do (commit, then turn the cache off for the
/// buffer). Leaving any other policy with pages still there is refused,
/// because those pages are already mapped as that policy says.
#[test]
fn a_cache_policy_is_set_over_committed_pages_only_on_the_way_out_of_cached() {
    let vmo = VmObject::new_paged(2);
    vmo.commit_page(0, MMUFlags::WRITE).unwrap();
    assert_eq!(
        vmo.set_cache_policy(CachePolicy::Uncached),
        Ok(()),
        "turning the cache off for pages already committed is the point"
    );
    assert_eq!(
        vmo.set_cache_policy(CachePolicy::WriteCombining),
        Err(ZxError::BAD_STATE),
        "those pages are already mapped uncached"
    );
    // With nothing committed there is nothing already mapped, so any
    // policy still goes.
    let vmo = VmObject::new_paged(2);
    vmo.set_cache_policy(CachePolicy::Uncached).unwrap();
    assert_eq!(vmo.set_cache_policy(CachePolicy::WriteCombining), Ok(()));
}

/// Neither a policy other than the ordinary one nor a pinned page lets an
/// object be cloned, and each refuses on its own: a clone would read the
/// same frames through a hidden parent that knows nothing of either.
#[test]
fn an_uncached_or_pinned_object_refuses_a_clone_for_its_own_reason() {
    let vmo = VmObject::new_paged(2);
    vmo.set_cache_policy(CachePolicy::Uncached).unwrap();
    assert_eq!(
        vmo.create_child(false, 0, 2 * PAGE_SIZE).err(),
        Some(ZxError::BAD_STATE)
    );

    let vmo = VmObject::new_paged(2);
    vmo.commit_page(0, MMUFlags::READ).unwrap();
    vmo.pin(0, PAGE_SIZE).unwrap();
    assert_eq!(
        vmo.create_child(false, 0, 2 * PAGE_SIZE).err(),
        Some(ZxError::BAD_STATE)
    );
    // And once it is unpinned it clones like any other.
    vmo.unpin(0, PAGE_SIZE).unwrap();
    assert!(vmo.create_child(false, 0, 2 * PAGE_SIZE).is_ok());
}

/// What a snapshot inherits when the leaf it was split from dies: the hidden
/// node hands over the pages its WINDOW reaches and no others. The page just
/// past the window belongs to nobody -- handing it over puts a frame at an
/// index past the end of a two-page object, where nothing ever looks for it
/// again and no `decommit` or `Drop` of the snapshot can reach it; the page
/// below the window is not even an index this snapshot can name (the merge
/// subtracts the window's start from it).
#[test]
fn a_snapshot_inherits_the_pages_its_window_reaches_and_no_others() {
    let vmo = VmObject::new_paged(4);
    for page in 0..4 {
        vmo.test_write(page, page as u8 + 1);
    }
    // A window over the middle two pages, so there is a page of the parent on
    // each side of it.
    let snap = vmo
        .create_child(false, PAGE_SIZE, 2 * PAGE_SIZE)
        .expect("snapshot");
    // The leaf the snapshot was split from dies: the hidden node collapses
    // into the snapshot.
    drop(vmo);
    assert_eq!(
        snap.test_read(0),
        2,
        "the first page of the window was lost"
    );
    assert_eq!(
        snap.test_read(1),
        3,
        "the second page of the window was lost"
    );
    assert!(
        snap.committed_paddr(2).is_none(),
        "a page past the window came over, at an index the object does not have"
    );
}

/// A leaf that zeroes a whole page gives the frame up, and the hidden node
/// hands it to the SIBLING only where the sibling's window reaches: the page
/// just past the window is nobody's, and the page below it is not an index
/// the sibling can name at all.
#[test]
fn a_page_given_up_goes_to_the_sibling_only_inside_the_siblings_window() {
    let vmo = VmObject::new_paged(4);
    for page in 0..4 {
        vmo.test_write(page, page as u8 + 1);
    }
    let snap = vmo
        .create_child(false, PAGE_SIZE, 2 * PAGE_SIZE)
        .expect("snapshot");
    // The leaf writes the page just above the window and the one just below
    // it, so that it owns a copy of each and the hidden node still holds the
    // frame underneath, and then gives both of them up.
    vmo.zero(3 * PAGE_SIZE, PAGE_SIZE).unwrap();
    vmo.zero(0, PAGE_SIZE).unwrap();
    assert!(
        snap.committed_paddr(2).is_none(),
        "the page above the window came over, past the end of the object"
    );
    // The window itself is untouched, and still reads through the parent.
    assert_eq!(snap.test_read(0), 2);
    assert_eq!(snap.test_read(1), 3);
    // The pages the original gave up read back as zero for it alone.
    assert_eq!(vmo.test_read(0), 0);
    assert_eq!(vmo.test_read(3), 0);
}

/// A snapshot that wrote a page of its own keeps what it wrote when the leaf
/// it was split from dies. The hidden node hands its frames to the survivor,
/// and the survivor's own copy is the newer one: handing a frame over on top
/// of it puts the bytes from before the snapshot's write back in place, which
/// is a silent data loss no read can tell from a correct one.
#[test]
fn a_snapshot_keeps_its_own_copy_when_the_tree_collapses_onto_it() {
    let vmo = VmObject::new_paged(4);
    for page in 0..4 {
        vmo.test_write(page, page as u8 + 1);
    }
    let snap = vmo
        .create_child(false, PAGE_SIZE, 2 * PAGE_SIZE)
        .expect("snapshot");
    snap.test_write(0, 0xee);
    drop(vmo);
    assert_eq!(snap.test_read(0), 0xee, "the collapse undid the write");
    // The page it never wrote still comes over from the hidden node.
    assert_eq!(snap.test_read(1), 3);
}

/// The same rule on the other path: a page the OTHER leaf gives up is handed
/// to this one only if this one has no copy of its own at that index.
#[test]
fn a_page_the_other_leaf_gives_up_does_not_land_on_a_copy_of_our_own() {
    let vmo = VmObject::new_paged(4);
    for page in 0..4 {
        vmo.test_write(page, page as u8 + 1);
    }
    let snap = vmo
        .create_child(false, PAGE_SIZE, 2 * PAGE_SIZE)
        .expect("snapshot");
    // Both leaves write the same page of the hidden node, so each owns a copy
    // of it and the node still holds the frame they were split from.
    snap.test_write(0, 0xee);
    vmo.test_write(1, 0x11);
    // Now the other leaf gives its page up: the frame underneath is nobody's,
    // because the only leaf whose window reaches it has its own.
    vmo.zero(PAGE_SIZE, PAGE_SIZE).unwrap();
    assert_eq!(
        snap.test_read(0),
        0xee,
        "the page given up landed on our copy"
    );
    assert_eq!(vmo.test_read(1), 0);
}
