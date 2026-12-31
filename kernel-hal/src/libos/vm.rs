//! Virtual memory operations.

use alloc::collections::BTreeMap;

use super::mem::{MOCK_PHYS_MEM, PMEM_MAP_VADDR, PMEM_SIZE};
use crate::sync::Mutex;
use crate::utils::resident::Resident;
use crate::{addr::is_aligned, MMUFlags, PhysAddr, VirtAddr, PAGE_SIZE};

lazy_static! {
    /// Every guest page this mock page table has mapped: `vaddr -> (paddr, flags)`.
    ///
    /// The real page tables can be asked what a PTE points at, and
    /// [`VmMapping::protect`] depends on that answer: a page whose frame the
    /// VMO does not OWN -- the one global `ZERO_FRAME` behind demand-zero
    /// memory, or a page-cache frame borrowed by a `MAP_PRIVATE` file mapping
    /// -- has to be unmapped instead of being made writable in place, so the
    /// next store re-faults and copies.
    ///
    /// `query` here used to answer `NotMapped` for every user address, so that
    /// check passed for all of them and an `mprotect(PROT_READ|PROT_WRITE)`
    /// over demand-zero memory turned every page of the range into a WRITABLE
    /// ALIAS OF THE SAME ZERO FRAME. musl's `pthread_create` does exactly that
    /// -- `mmap(PROT_NONE)` for stack + guard + TLS, then `mprotect` the usable
    /// part -- so a new thread's whole 168 KiB allocation was one 4 KiB page
    /// repeated forty-two times: its TLS image, its dtv, its pthread struct and
    /// its stack all sat on top of each other. `functional/tls_local_exec.exe`
    /// read zeros where the main thread read 11, 22 and 33, and every later
    /// demand-zero page in the process came back holding that debris.
    ///
    /// One global table is enough because libos processes all live in the one
    /// host address space, so no two of them can hold the same virtual address.
    static ref MAPPED_PAGES: Mutex<BTreeMap<VirtAddr, (PhysAddr, MMUFlags)>> =
        Mutex::new(BTreeMap::new());
}

hal_fn_impl! {
    impl mod crate::hal_fn::vm {
        fn current_vmtoken() -> PhysAddr { 0 }
        fn activate_paging(_vmtoken: PhysAddr) {}
        fn pin_kernel_vmtoken() {}
        fn activate_kernel_paging() {}

        /// Nothing to invalidate: a guest page here IS a host mapping, and
        /// `mmap`/`mprotect`/`munmap` have already told the host kernel.
        ///
        /// There is no default body for this one, so without an
        /// implementation `crate::vm::flush_tlb` is the macro-generated
        /// `unimplemented!("vm::flush_tlb()")` -- a panic sitting under
        /// `common::ipi::remote_flush_tlb_aspace`, which is architecture
        /// independent and therefore compiled here too.
        fn flush_tlb(_vaddr: Option<VirtAddr>) {
            #[cfg(test)]
            crate::imp::vm::flush_probe::note(_vaddr);
        }
    }
}

/// Test-only record of every invalidation this HAL was asked for, and a
/// one-shot hook run *inside* one.
///
/// `flush_tlb` is a no-op here, so a drain that consumed a shootdown request
/// and serviced it looks exactly like one that consumed it and dropped it on
/// the floor. That is the whole difference between the three architectures'
/// IPI handlers, so the tests in `common::ipi` have to be able to see it.
///
/// The hook is what makes the *ordering* testable: a publish site that reads
/// the queue tail after the flush instead of before it can only be caught by
/// something that commits an entry while the flush is in progress.
#[cfg(test)]
pub(crate) mod flush_probe {
    use alloc::boxed::Box;
    use alloc::vec::Vec;
    use std::sync::Mutex;

    type Hook = Box<dyn FnOnce() + Send + 'static>;

    static LOG: Mutex<Vec<Option<usize>>> = Mutex::new(Vec::new());
    static DURING: Mutex<Option<Hook>> = Mutex::new(None);

    pub(crate) fn note(vaddr: Option<usize>) {
        if let Ok(mut log) = LOG.lock() {
            log.push(vaddr);
        }
        // Take the hook out and drop the guard before running it, so a hook
        // that flushes (or that the flush path re-enters) cannot deadlock.
        let hook = DURING.lock().ok().and_then(|mut g| g.take());
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Forget every flush recorded so far, and disarm any pending hook.
    pub(crate) fn reset() {
        if let Ok(mut log) = LOG.lock() {
            log.clear();
        }
        if let Ok(mut g) = DURING.lock() {
            *g = None;
        }
    }

    /// Run `f` once, inside the next `flush_tlb`.
    pub(crate) fn during_next_flush(f: impl FnOnce() + Send + 'static) {
        if let Ok(mut g) = DURING.lock() {
            *g = Some(Box::new(f));
        }
    }

    /// Every invalidation recorded since the last [`reset`]: `None` is a full
    /// flush, `Some(vaddr)` a single page.
    pub(crate) fn flushes() -> Vec<Option<usize>> {
        LOG.lock().map(|l| l.clone()).unwrap_or_default()
    }

    /// Whether a full flush has been recorded since the last [`reset`].
    pub(crate) fn saw_full_flush() -> bool {
        flushes().iter().any(|f| f.is_none())
    }
}

/// Dummy page table implemented by `mmap`, `munmap`, and `mprotect`.
///
/// The pages live in the one host address space and in [`MAPPED_PAGES`],
/// which every table shares; what is this table's own is the count of what it
/// mapped. That count is best-effort when two tables map the same address: the
/// host keeps one page there, the one mapped second replaces the other's, and
/// the replaced page is counted out of the table that mapped second, which is
/// the only one that knows. A real table refuses that `map` instead. The tests
/// that read the count each use an address of their own.
///
/// The mark [`MMUFlags::SPECIAL`] rides in the flags kept there, and is
/// taken back out of what [`GenericPageTable::query`] answers, as a real
/// entry's `flags()` never reports it.
pub struct PageTable {
    resident: Resident,
}

impl PageTable {
    pub fn new() -> Self {
        Self {
            resident: Resident::default(),
        }
    }

    pub fn from_current() -> Self {
        Self::new()
    }

    pub fn clone_kernel(&self) -> Self {
        Self::new()
    }

    /// The bare kernel's fallible twin; a hosted table needs no frame.
    pub fn try_clone_kernel(&self) -> Option<Self> {
        Some(Self::new())
    }
}

impl Default for PageTable {
    fn default() -> Self {
        Self::new()
    }
}

impl GenericPageTable for PageTable {
    fn table_phys(&self) -> PhysAddr {
        0
    }

    fn map(&mut self, page: Page, paddr: PhysAddr, flags: MMUFlags) -> PagingResult {
        debug_assert!(page.size as usize == PAGE_SIZE);
        debug_assert!(is_aligned(paddr));
        if paddr < PMEM_SIZE {
            if !MOCK_PHYS_MEM.mmap(page.vaddr, PAGE_SIZE, paddr, flags) {
                return Err(PagingError::NoMemory);
            }
            // A host mmap replaces whatever was there, where a real table
            // answers `AlreadyMapped`: count the page it replaced out first,
            // of this table, whichever table mapped it (see the struct's doc).
            let old = MAPPED_PAGES.lock().insert(page.vaddr, (paddr, flags));
            if old.is_some_and(|(_, f)| !f.contains(MMUFlags::SPECIAL)) {
                self.resident.sub(PAGE_SIZE);
            }
            if !flags.contains(MMUFlags::SPECIAL) {
                self.resident.add(PAGE_SIZE);
            }
            Ok(())
        } else {
            Err(PagingError::NoMemory)
        }
    }

    fn unmap(&mut self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, PageSize)> {
        self.unmap_cont(vaddr, PAGE_SIZE)?;
        Ok((0, crate::vm::BASE_PAGE_SIZE))
    }

    fn update(
        &mut self,
        vaddr: VirtAddr,
        _paddr: Option<PhysAddr>,
        flags: Option<MMUFlags>,
    ) -> PagingResult<PageSize> {
        debug_assert!(is_aligned(vaddr));
        if let Some(flags) = flags {
            // A page that was reserved but never faulted in has no host
            // mapping: report it as a not-present PTE, exactly like the bare
            // metal page table does, so `VmMapping::protect`'s `.ignore()`
            // skips it instead of the mock aborting the whole process.
            if !MOCK_PHYS_MEM.mprotect(vaddr as _, PAGE_SIZE, flags) {
                return Err(PagingError::NotMapped);
            }
            // The frame stays the same (`_paddr` is not honoured), so the
            // page stays the kind of memory it was.
            if let Some(entry) = MAPPED_PAGES.lock().get_mut(&vaddr) {
                entry.1 = (flags - MMUFlags::SPECIAL) | (entry.1 & MMUFlags::SPECIAL);
            }
        }
        Ok(crate::vm::BASE_PAGE_SIZE)
    }

    fn query(&self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, MMUFlags, PageSize)> {
        debug_assert!(is_aligned(vaddr));
        if (PMEM_MAP_VADDR..PMEM_MAP_VADDR + PMEM_SIZE).contains(&vaddr) {
            return Ok((
                vaddr - PMEM_MAP_VADDR,
                MMUFlags::READ | MMUFlags::WRITE,
                crate::vm::BASE_PAGE_SIZE,
            ));
        }
        MAPPED_PAGES
            .lock()
            .get(&vaddr)
            .map(|&(paddr, flags)| (paddr, flags - MMUFlags::SPECIAL, crate::vm::BASE_PAGE_SIZE))
            .ok_or(PagingError::NotMapped)
    }

    fn unmap_cont(&mut self, vaddr: VirtAddr, size: usize) -> PagingResult {
        if size == 0 {
            return Ok(());
        }
        debug_assert!(is_aligned(vaddr));
        // Only the pages this mock mapped, on the host as in the table. The
        // host address space is the test binary's own: a host munmap of the
        // whole range of a huge guest mapping took the binary's libraries,
        // heap and thread stacks with it (SIGSEGV in a parallel run). And a
        // walk of every page of the range made a munmap of a sparse
        // terabyte take seconds (the bare-metal walker skips absent
        // subtrees the same way).
        let mut mapped = MAPPED_PAGES.lock();
        let pages: alloc::vec::Vec<VirtAddr> = mapped
            .range(vaddr..vaddr.saturating_add(size))
            .map(|(&page, _)| page)
            .collect();
        let mut run: Option<(VirtAddr, usize)> = None;
        for page in pages {
            if let Some((_, f)) = mapped.remove(&page) {
                if !f.contains(MMUFlags::SPECIAL) {
                    self.resident.sub(PAGE_SIZE);
                }
            }
            run = match run {
                Some((start, len)) if start + len == page => Some((start, len + PAGE_SIZE)),
                Some((start, len)) => {
                    MOCK_PHYS_MEM.munmap(start, len);
                    Some((page, PAGE_SIZE))
                }
                None => Some((page, PAGE_SIZE)),
            };
        }
        if let Some((start, len)) = run {
            MOCK_PHYS_MEM.munmap(start, len);
        }
        Ok(())
    }

    fn resident_bytes(&self) -> usize {
        self.resident.now()
    }

    fn resident_peak_bytes(&self) -> usize {
        self.resident.peak()
    }

    fn restart_resident_peak(&mut self) {
        self.resident.restart_peak();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A valid virtual address base to mmap.
    const VBASE: VirtAddr = 0x0002_0000_0000;

    #[test]
    fn map_unmap() {
        let mut pt = PageTable::new();
        let flags = MMUFlags::READ | MMUFlags::WRITE;
        // map 2 pages to 1 frame
        pt.map(
            Page::new_aligned(VBASE, crate::vm::BASE_PAGE_SIZE),
            PAGE_SIZE,
            flags,
        )
        .unwrap();
        pt.map(
            Page::new_aligned(VBASE + PAGE_SIZE, crate::vm::BASE_PAGE_SIZE),
            PAGE_SIZE,
            flags,
        )
        .unwrap();

        unsafe {
            const MAGIC: usize = 0xdead_beaf;
            (VBASE as *mut usize).write(MAGIC);
            assert_eq!(((VBASE + PAGE_SIZE) as *mut usize).read(), MAGIC);
        }

        pt.unmap(VBASE + PAGE_SIZE).unwrap();
    }

    /// A valid virtual address base to mmap, distinct from `VBASE` because the
    /// mock page table is global to the test binary.
    const VBASE_QUERY: VirtAddr = 0x0002_0100_0000;

    /// `query` has to name the frame a page points at.
    ///
    /// `VmMapping::protect` asks exactly this before raising WRITE on a page:
    /// when the frame in the PTE is not the one the VMO owns at that index --
    /// the shared zero frame behind demand-zero memory, a page-cache frame
    /// borrowed by a MAP_PRIVATE file mapping -- the page must be dropped so
    /// the next store re-faults and copies, not updated in place. This mock
    /// used to answer `NotMapped` for every user address, so that check never
    /// fired: one `mprotect(PROT_READ|PROT_WRITE)` over a demand-zero range
    /// left every page of it a writable alias of the same frame.
    #[test]
    fn query_names_the_frame_and_flags_behind_a_page() {
        let mut pt = PageTable::new();
        let paddr = 4 * PAGE_SIZE;
        pt.map(
            Page::new_aligned(VBASE_QUERY, crate::vm::BASE_PAGE_SIZE),
            paddr,
            MMUFlags::READ,
        )
        .unwrap();

        let (found, flags, _) = pt.query(VBASE_QUERY).unwrap();
        assert_eq!(found, paddr);
        assert_eq!(flags, MMUFlags::READ);

        pt.update(VBASE_QUERY, None, Some(MMUFlags::READ | MMUFlags::WRITE))
            .unwrap();
        assert_eq!(
            pt.query(VBASE_QUERY).unwrap().1,
            MMUFlags::READ | MMUFlags::WRITE
        );

        // A page that was never faulted in has no frame to name, and neither
        // has one that has been unmapped again.
        assert!(matches!(
            pt.query(VBASE_QUERY + PAGE_SIZE),
            Err(PagingError::NotMapped)
        ));
        pt.unmap(VBASE_QUERY).unwrap();
        assert!(matches!(pt.query(VBASE_QUERY), Err(PagingError::NotMapped)));
    }

    /// Distinct again, for the same reason.
    const VBASE_RESIDENT: VirtAddr = 0x0002_0200_0000;

    /// The count libos keeps is the one a real table keeps: each page the
    /// table maps, unless it is SPECIAL, and the most there has been.
    #[test]
    fn the_resident_count_follows_what_this_table_mapped() {
        let mut pt = PageTable::new();
        let page = |i: usize| Page::new_aligned(VBASE_RESIDENT + i * PAGE_SIZE, BASE_PAGE_SIZE);
        let rw = MMUFlags::READ | MMUFlags::WRITE;
        for i in [0, 1, 2, 4] {
            pt.map(page(i), (i + 1) * PAGE_SIZE, rw).unwrap();
        }
        pt.map(page(3), 8 * PAGE_SIZE, rw | MMUFlags::SPECIAL)
            .unwrap();
        assert_eq!(
            pt.resident_bytes(),
            4 * PAGE_SIZE,
            "the special page is out"
        );

        // A host mmap over a mapped page replaces it: one page, not two.
        pt.map(page(0), 5 * PAGE_SIZE, rw).unwrap();
        assert_eq!(pt.resident_bytes(), 4 * PAGE_SIZE);
        // An mprotect leaves a page the kind it was, and `query` answers
        // what a real entry would, without the mark.
        pt.update(page(3).vaddr, None, Some(MMUFlags::READ))
            .unwrap();
        assert_eq!(pt.query(page(3).vaddr).unwrap().1, MMUFlags::READ);

        // Page 4 stays: a special page counted out by mistake would take it.
        pt.unmap_cont(VBASE_RESIDENT, 4 * PAGE_SIZE).unwrap();
        assert_eq!(
            pt.resident_bytes(),
            PAGE_SIZE,
            "the special page counted nothing out"
        );
        pt.unmap(page(4).vaddr).unwrap();
        assert_eq!(pt.resident_bytes(), 0);
        assert_eq!(pt.resident_peak_bytes(), 4 * PAGE_SIZE);
        pt.restart_resident_peak();
        assert_eq!(pt.resident_peak_bytes(), 0);
    }
}
