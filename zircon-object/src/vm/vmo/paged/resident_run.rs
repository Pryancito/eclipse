//! What a read fault on each page of a run gets, for the pages that need
//! nothing brought in: the pages a fault maps around the one it was for.
//!
//! Each used to be a fault of its own in all but the trap: the family lock
//! for whether it is past the end of the file, again to commit it, and the
//! page cache's under it, some 1,100 instructions to read back a frame that
//! was there. Starting one program does it for about 300 pages.

use super::*;

impl VMObjectPaged {
    /// Fills `out` with the frames a read of pages `first..` would get from
    /// [`commit_page`](VMObjectTrait::commit_page), and says how many: up to
    /// the first page that is not simply there. That one, and a page past the
    /// end of the file, is the caller's to ask for on its own.
    ///
    /// Only on an object outside any copy-on-write tree, with nothing in swap.
    pub(super) fn resident_run_of(&self, first: usize, out: &mut [PhysAddr]) -> usize {
        let inner = self.get_inner();
        if inner.parent.is_some() || inner.type_.is_hidden() || !inner.swapped.is_empty() {
            return 0;
        }
        let Some(left) = (inner.size / PAGE_SIZE).checked_sub(first) else {
            return 0;
        };
        // What the file is known to hold: a page past it may be no page.
        let known = match &inner.source {
            Some(_) => self.eof_hint.load(Ordering::Relaxed) / PAGE_SIZE,
            None => usize::MAX,
        };
        let n = out.len().min(left).min(known.saturating_sub(first));
        let out = &mut out[..n];
        // A read of a page a shared object does not have makes it: see
        // `shared_commit_flags`.
        let shared = self.is_shared_leaf(&inner);
        // The borrowed pages are asked for together too, and laid under this
        // object's own. The cache's lock is taken under this one, as
        // `commit_page_internal` does.
        let mut borrowed = 0;
        let mut window = 0;
        if let Some((cache, base, end)) = &inner.cache {
            let at = base + first * PAGE_SIZE;
            window = (end.saturating_sub(at)).div_ceil(PAGE_SIZE).min(n);
            borrowed = cache.resident_run(at / PAGE_SIZE, &mut out[..window]);
        }
        let demand_zero = inner.source.is_none() && !shared;
        let mut own = inner.frames.range(first..first + n).peekable();
        for (i, slot) in out.iter_mut().enumerate() {
            let mine = own.next_if(|(page, _)| *page == first + i);
            // A page of the file the cache does not answer for may be past
            // its end, a copy of it here or not.
            if i < window && i >= borrowed {
                return i;
            }
            match mine {
                Some((_, page)) if !shared || matches!(page.frame, PageFrame::Own(_)) => {
                    *slot = page.frame.paddr();
                }
                Some(_) => return i,
                None if i < borrowed => {}
                None if !demand_zero => return i,
                None => *slot = kernel_hal::mem::ZERO_FRAME.paddr(),
            }
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::super::held::REENTRY_DEPTH;
    use super::*;

    /// A file of `len` bytes, page `n` filled with `n + 1`.
    struct AFile {
        len: usize,
    }

    impl FrameFiller for AFile {
        fn fill_page(&self, offset: usize, buf: &mut [u8]) {
            buf.fill((offset / PAGE_SIZE + 1) as u8);
        }

        fn source_len(&self) -> usize {
            self.len
        }

        fn eof(&self) -> Option<usize> {
            Some(self.len)
        }
    }

    /// The run is what one read fault after another gets, and stops where
    /// one of them would have to bring a page in.
    fn is_what_each_fault_gets(vmo: &VmObject, first: usize, expected: usize) {
        let mut run = [0; 16];
        let n = vmo.resident_run(first, &mut run);
        assert_eq!(n, expected, "from page {}", first);
        for (i, paddr) in run[..n].iter().enumerate() {
            let page = first + i;
            assert!(!vmo.fault_past_eof(page), "page {}", page);
            let alone = vmo.commit_page(page, MMUFlags::READ).unwrap();
            assert_eq!(*paddr, alone, "page {}", page);
        }
    }

    #[test]
    fn anonymous_memory_answers_its_frames_and_the_zero_frame() {
        let vmo = VmObject::new_paged(10);
        for page in [1, 2, 5] {
            vmo.commit_page(page, MMUFlags::WRITE).unwrap();
        }
        is_what_each_fault_gets(&vmo, 0, 10);
        is_what_each_fault_gets(&vmo, 4, 6);
        is_what_each_fault_gets(&vmo, 10, 0);
        is_what_each_fault_gets(&vmo, 11, 0);
    }

    #[test]
    fn a_shared_object_has_no_zero_frame_to_give() {
        let vmo = VmObject::new_paged(8);
        vmo.set_shared();
        for page in [0, 1, 3] {
            vmo.commit_page(page, MMUFlags::WRITE).unwrap();
        }
        is_what_each_fault_gets(&vmo, 0, 2);
        is_what_each_fault_gets(&vmo, 3, 1);
    }

    #[test]
    fn a_snapshot_is_left_to_the_faults() {
        let vmo = VmObject::new_paged(4);
        vmo.commit_page(0, MMUFlags::WRITE).unwrap();
        let child = vmo.create_child(false, 0, 4 * PAGE_SIZE).unwrap();
        assert_eq!(child.resident_run(0, &mut [0; 4]), 0);
        assert_eq!(vmo.resident_run(0, &mut [0; 4]), 0);
    }

    #[test]
    fn a_file_mapping_answers_the_cache_s_pages_and_its_own_copies() {
        // Five pages and a bit of a sixth; the object goes on past the file.
        let len = 5 * PAGE_SIZE + 100;
        let cache = VmObject::new_paged_cache(8, Arc::new(AFile { len }));
        // The object's page 0 is the cache's page 1.
        let vmo = VmObject::new_paged_borrowing(10, cache.clone(), PAGE_SIZE);
        // Nothing is there yet, nor is the file's end known.
        is_what_each_fault_gets(&vmo, 0, 0);
        for page in [0, 1, 2, 4] {
            vmo.fault_past_eof(page);
            vmo.commit_page(page, MMUFlags::READ).unwrap();
        }
        // Page 3 (the file's page 4) was never read.
        is_what_each_fault_gets(&vmo, 0, 3);
        vmo.commit_page(1, MMUFlags::WRITE).unwrap();
        is_what_each_fault_gets(&vmo, 0, 3);
        // And with it there, up to the end of the file and not past it.
        vmo.commit_page(3, MMUFlags::READ).unwrap();
        is_what_each_fault_gets(&vmo, 0, 5);
        assert!(vmo.fault_past_eof(5));
    }

    #[test]
    fn a_run_takes_each_lock_once() {
        let cache = VmObject::new_paged_cache(
            16,
            Arc::new(AFile {
                len: 16 * PAGE_SIZE,
            }),
        );
        let vmo = VmObject::new_paged_borrowing(16, cache, 0);
        for page in 0..16 {
            vmo.fault_past_eof(page);
            vmo.commit_page(page, MMUFlags::READ).unwrap();
        }
        let before = LOCK_TAKES.with(|n| n.get());
        assert_eq!(vmo.resident_run(0, &mut [0; 16]), 16);
        assert_eq!(LOCK_TAKES.with(|n| n.get()) - before, 2);
    }

    /// The tripwire's list of held locks, whatever order they go in.
    #[test]
    fn a_lock_is_held_until_it_goes_and_no_longer() {
        let mut held = Held::new();
        for lock in [8, 16, 24, 16] {
            held.push(lock);
        }
        held.pop(16);
        assert!(held.contains(16), "taken twice, let go once");
        held.pop(8);
        assert!(!held.contains(8) && held.contains(16) && held.contains(24));
        held.pop(8);
        held.pop(24);
        held.pop(16);
        assert_eq!(held.len, 0);
        // More than it keeps: the ones kept still go.
        for lock in 1..=REENTRY_DEPTH + 3 {
            held.push(lock);
        }
        for lock in 1..=REENTRY_DEPTH + 3 {
            held.pop(lock);
        }
        assert_eq!(held.len, 0);
    }
}
