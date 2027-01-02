use super::resident::Resident;
use crate::sync::Mutex;
use crate::{common::vm::*, mem::PhysFrame, MMUFlags, PhysAddr, VirtAddr};
use alloc::vec::Vec;
use core::{fmt::Debug, marker::PhantomData, slice};

pub trait PageTableLevel: Sync + Send {
    const LEVEL: usize;
}

pub struct PageTableLevel3;
pub struct PageTableLevel4;

impl PageTableLevel for PageTableLevel3 {
    const LEVEL: usize = 3;
}

impl PageTableLevel for PageTableLevel4 {
    const LEVEL: usize = 4;
}

pub trait GenericPTE: Debug + Clone + Copy + Sync + Send {
    /// Whether the host CPUs walk tables of this format, so that a change has
    /// to flush the host's TLBs. `false` for a second-stage (guest-physical)
    /// format, whose TLB entries the hypervisor invalidates its own way.
    const HOST_TLB: bool = true;

    /// Returns the physical address mapped by this entry.
    fn addr(&self) -> PhysAddr;
    /// Returns the flags of this entry.
    fn flags(&self) -> MMUFlags;
    /// Returns whether this entry is zero.
    fn is_unused(&self) -> bool;
    /// Returns whether this entry flag indicates present.
    fn is_present(&self) -> bool;
    /// Returns whether this entry maps to a huge frame (or it's a terminal entry).
    fn is_leaf(&self) -> bool;

    /// Whether the hardware has ever recorded a write through this entry, or
    /// `None` when this format cannot answer.
    ///
    /// `None` is the default on purpose. The one reader —
    /// [`PageTableImpl::dirty_depth_from_top`], which bounds the scheduler's
    /// stack poison — treats `None` as "assume every page was written", so a
    /// format that has no such bit, or whose bit means something else, costs
    /// an optimisation and nothing more. `Some(false)` is a *promise* that
    /// nobody wrote this page, and a wrong promise there leaves a previous
    /// coroutine's live return addresses sitting on a recycled stack.
    fn dirty(&self) -> Option<bool> {
        None
    }

    /// Record that a write may have happened through this entry.
    ///
    /// The hardware's own dirty bit cannot be *carried*: when a huge leaf is
    /// split, its 512 children are built from zero, and when flags are
    /// rewritten the entry is rebuilt from its address. Both would turn a page
    /// the CPU had marked written into one that reads clean, which is the one
    /// direction [`PageTableImpl::dirty_depth_from_top`] must never be wrong
    /// in. So the two places that do it say so explicitly.
    ///
    /// A no-op by default, which is sound because a format whose
    /// [`GenericPTE::dirty`] is `None` is never believed in the first place.
    fn set_dirty(&mut self) {}

    /// Forget the write recorded through this entry, when the format keeps
    /// one and this entry can be made to record the next: `false`, and the
    /// entry untouched, otherwise.
    ///
    /// This is half of an operation. An entry cleared here still sits, with
    /// the bit set, in the TLB of every CPU that wrote through it, and such a
    /// CPU writes again without touching the entry: the page would read clean
    /// after being written. The caller invalidates those TLBs before anyone
    /// may write the page ([`PageTableImpl::clear_dirty_range`]'s contract).
    fn clear_dirty(&mut self) -> bool {
        false
    }

    /// Whether the hardware has recorded an access through this entry since
    /// the bit was last cleared, forgetting it: `None` when this format has
    /// no bit the hardware keeps (it is set by software at map time, and a
    /// clear one faults instead of being set).
    ///
    /// No TLB flush follows, as in Linux's `ptep_clear_young`: a CPU that
    /// still holds the entry may go on reading without setting the bit
    /// again, and the page then looks idle when it was not. That only makes
    /// reclaim pick it a little early; the next touch brings it back.
    fn take_accessed(&mut self) -> Option<bool> {
        None
    }

    /// Whether this leaf carries [`MMUFlags::SPECIAL`]: Linux's `pte_special`.
    ///
    /// `false` by default, which is sound because the page table asks the
    /// entry itself both when it counts a page in and when it counts it out: a
    /// format that cannot keep the mark counts every page, a device's included,
    /// and never drifts.
    fn is_special(&self) -> bool {
        false
    }

    /// Put the mark on or take it off. [`GenericPTE::set_flags`] and
    /// [`GenericPTE::set_addr`] must both keep it, the way `set_flags` keeps
    /// the hardware's accessed and dirty bits: an `mprotect` of a device page
    /// rewrites its flags without saying it is one, and a mark lost there
    /// counts out a page that was never counted in.
    fn set_special(&mut self, _special: bool) {}

    /// Set flags for all types of entries.
    fn set_flags(&mut self, flags: MMUFlags, is_huge: bool);
    /// Set physical address for terminal entries.
    fn set_addr(&mut self, paddr: PhysAddr);
    /// Set physical address and flags for intermediate table entries.
    fn set_table(&mut self, paddr: PhysAddr);
    /// Set this entry to zero.
    fn clear(&mut self);
}

pub struct PageTableImpl<L: PageTableLevel, PTE: GenericPTE> {
    /// Root table frame.
    root: PhysFrame,
    /// Intermediate level table frames.
    intrm_tables: Vec<PhysFrame>,
    /// Depth of the open mmu-gather window, and whether a shootdown is owed.
    ///
    /// A counter rather than a flag so nesting cannot have one level close a
    /// window another level still needs. See `GenericPageTable::set_gather`.
    gather: usize,
    gather_pending: bool,
    /// Bytes of ordinary memory mapped, and the most there has been.
    resident: Resident,
    /// Phantom data.
    _phantom: PhantomData<(L, PTE)>,
}

/// Private implementation.
impl<L: PageTableLevel, PTE: GenericPTE> PageTableImpl<L, PTE> {
    pub(crate) unsafe fn from_root(root_paddr: PhysAddr) -> Self {
        Self {
            root: unsafe { PhysFrame::from_paddr(root_paddr) },
            intrm_tables: Vec::new(),
            gather: 0,
            gather_pending: false,
            resident: Resident::default(),
            _phantom: PhantomData,
        }
    }

    fn alloc_intrm_table(&mut self) -> Option<PhysAddr> {
        let frame = PhysFrame::new_zero()?;
        let paddr = frame.paddr();
        self.intrm_tables.push(frame);
        Some(paddr)
    }

    /// The level the root table is at in `page_walk`'s numbering (0 holds
    /// the 4 KiB entries).
    fn top() -> usize {
        L::LEVEL - 1
    }

    /// The entry that decides what `vaddr` maps: the first leaf on the way
    /// down, or the 4 KiB entry. Walked by `page_walk::leaf_slot`, proved
    /// with Verus (`verified/page-walk`).
    fn get_entry_mut(&self, vaddr: VirtAddr) -> PagingResult<(&mut PTE, PageSize)> {
        let (t, i, l, _) = page_walk::leaf_slot(
            &Walk::<PTE, _>::reading(),
            self.table_phys(),
            Self::top(),
            vaddr,
            MAX_LEAF_LEVEL,
        )
        .map_err(paging_error)?;
        Ok((&mut table_of_mut::<PTE>(t)[i], level_size(l)))
    }

    /// The table of 4 KiB entries that holds the one for `vaddr`, read only.
    ///
    /// `AlreadyMapped` when a huge leaf covers the address, so there is no
    /// such table — the same spelling [`next_table_mut`] uses for "something
    /// is mapped here, but it is not a table".
    fn p1_table_of(&self, vaddr: VirtAddr) -> PagingResult<&[PTE]> {
        let t = page_walk::table_for(
            &Walk::<PTE, _>::reading(),
            self.table_phys(),
            Self::top(),
            vaddr,
            0,
        )
        .map_err(paging_error)?;
        Ok(table_of(t))
    }

    /// [`Self::p1_table_of`], to write an entry of it.
    fn p1_table_of_mut(&mut self, vaddr: VirtAddr) -> PagingResult<&mut [PTE]> {
        let t = page_walk::table_for(
            &Walk::<PTE, _>::reading(),
            self.table_phys(),
            Self::top(),
            vaddr,
            0,
        )
        .map_err(paging_error)?;
        Ok(table_of_mut(t))
    }

    /// Replace the huge leaf that describes `vaddr` with a table of
    /// next-smaller leaves covering exactly the same physical range with the
    /// same flags, repeating until `vaddr` is described by a 4 KiB entry.
    /// A no-op when it already is.
    ///
    /// This exists for [`crate::stack_guard`], which has to take a single page
    /// away from a region the kernel mapped with huge pages, and cannot
    /// allocate: it runs inside `Executor::new` with the scheduler's runtime
    /// lock held. So the frames for the new tables come from `alloc`, which
    /// must hand out zeroed frames that are **never freed** — a table reached
    /// from the page-table root outlives any `PageTableImpl` value, and this
    /// method deliberately does not push them onto `intrm_tables` (`self` is
    /// typically a borrowed `from_current()` view whose vector dies at the end
    /// of the statement, which would free a live page table).
    ///
    /// The caller flushes the TLB — every CPU's, for a kernel mapping — before
    /// relying on the finer entries.
    ///
    /// The parent is replaced in one store, with no break-before-make. That
    /// is allowed on x86-64 and riscv64 for a split, which keeps the frames
    /// and the attributes, but **not on aarch64**, where a change of block
    /// size on a live entry needs break-before-make (TLB conflict aborts
    /// otherwise). So no aarch64 caller may use this on a live table: the
    /// one caller, `stack_guard::ensure_4k`, does not (`SPLITS_LIVE_BLOCKS`).
    ///
    /// On a 3-level page table (Sv39) the 1 GiB leaves *are* top-level entries,
    /// and `pt_clone_kernel_space` copies those by value: splitting one after
    /// an address space has been cloned would be invisible to that clone. The
    /// architecture's kernel page table is responsible for not leaving a
    /// top-level leaf anywhere this is used — see the kernel heap window in
    /// `bare::arch::riscv::vm::init_kernel_page_table`.
    pub fn split_huge_page(
        &mut self,
        vaddr: VirtAddr,
        mut alloc: impl FnMut() -> Option<PhysAddr>,
    ) -> PagingResult {
        // 1 GiB -> 2 MiB -> 4 KiB: two steps at most, and each one strictly
        // shrinks the entry, so the bound is a fact rather than a guess.
        for _ in 0..2 {
            let (entry, size) = self.get_entry_mut(vaddr)?;
            let child = match size {
                PageSize::Size4K => return Ok(()),
                PageSize::Size2M => PageSize::Size4K,
                PageSize::Size1G => PageSize::Size2M,
            };
            if entry.is_unused() {
                return Err(PagingError::NotMapped);
            }
            // Aligned down: on x86 a huge leaf keeps its PAT bit in bit 12,
            // inside the address mask, and a write-combining 2 MiB leaf split
            // from `addr()` as read would map every child 4 KiB too far --
            // the last one into the next 2 MiB of someone else's memory.
            // Found by Kani (`utils::pte::kani_proofs`).
            let base = size.align_down(entry.addr());
            let flags = entry.flags();
            // The children are the same memory, so they are the same kind of
            // memory: a device window split stays uncounted, and the bytes
            // resident do not change.
            let special = entry.is_special();
            // Allocated before the parent is touched: running out of frames
            // must leave the mapping exactly as it was.
            let table_paddr = alloc().ok_or(PagingError::NoMemory)?;
            let table = table_of_mut::<PTE>(table_paddr);
            for (i, e) in table.iter_mut().enumerate() {
                // Built from zero rather than copied from the parent: on
                // x86_64 a leaf carries its level in the entry itself (the PS
                // bit, and the PAT bit that moves with it), so only
                // `set_flags` knows how to spell "same flags, one level down".
                e.clear();
                e.set_special(special);
                e.set_addr(base + i * child as usize);
                e.set_flags(flags, child != PageSize::Size4K);
                // Every child is born dirty, whatever the parent said.
                //
                // The children are built from zero and the parent's dirty bit
                // cannot be carried into them, so it has to be put back by
                // hand -- and *sampling* the parent is a lost update: the old
                // leaf stays published until the store below, so a write
                // through it on another CPU can set the parent's D after the
                // sample, and the publish then replaces a now-dirty leaf with
                // clean children. `SPLIT_LOCK` excludes other splitters, not
                // ordinary writes through a live kernel mapping, and a CPU
                // holding a stale huge TLB entry can write across the publish
                // too. So the only answer that cannot be wrong in the
                // dangerous direction is "all of them".
                //
                // It costs nothing where it matters: a split is never undone,
                // and on x86-64 -- the one architecture whose dirty bit
                // `dirty_depth_from_top` believes -- the kernel heap is part
                // of the kernel image and already mapped in 4 KiB pages, so
                // this loop does not run over it at all. Where it does run,
                // the result is "poison the whole region", which is what the
                // scheduler did before any of this existed.
                e.set_dirty();
            }
            // The 512 stores above have to reach memory before the pointer to
            // them does: the frame was zeroed when it was reserved, so another
            // CPU's page-table walker that saw the pointer early would read
            // "not present" for memory that is mapped.
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            // The one store that publishes the split. Until it lands every CPU
            // walks the old leaf, which describes the same memory.
            entry.set_table(table_paddr);
        }
        Ok(())
    }

    /// The table of 4 KiB entries for `vaddr`, made (with the tables above
    /// it) when there is none. `AlreadyMapped` when a huge leaf covers it.
    /// `page_walk::table_for_or_create` proves that making them changes no
    /// translation.
    fn p1_table_or_create<'a>(&mut self, vaddr: VirtAddr) -> PagingResult<&'a mut [PTE]> {
        let root = self.table_phys();
        let mut walk = Walk::<PTE, _>::new(|| self.alloc_intrm_table());
        let t = page_walk::table_for_or_create(&mut walk, root, Self::top(), vaddr, 0)
            .map_err(paging_error)?;
        Ok(table_of_mut(t))
    }

    /// [`map_pages`](GenericPageTable::map_pages), or
    /// [`map_absent`](GenericPageTable::map_absent) with `skip_mapped`.
    fn map_run(
        &mut self,
        pages: &[(VirtAddr, PhysAddr, MMUFlags)],
        skip_mapped: bool,
    ) -> PagingResult {
        let mut table: Option<(VirtAddr, &mut [PTE])> = None;
        let (mut done, mut last) = (0, 0);
        let mut result = Ok(());
        for (i, &(vaddr, paddr, flags)) in pages.iter().enumerate() {
            let base = vaddr & !(PageSize::Size2M as usize - 1);
            let p1 = match &mut table {
                Some((at, p1)) if *at == base => p1,
                _ => match self.p1_table_or_create(vaddr) {
                    Ok(p1) => &mut table.insert((base, p1)).1,
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                },
            };
            let entry = &mut p1[p1_index(vaddr)];
            if !entry.is_unused() {
                if skip_mapped {
                    continue;
                }
                result = Err(PagingError::AlreadyMapped);
                break;
            }
            entry.set_special(flags.contains(MMUFlags::SPECIAL));
            entry.set_addr(PageSize::Size4K.align_down(paddr));
            entry.set_flags(flags, false);
            if !entry.is_special() {
                self.resident.add(PageSize::Size4K as usize);
            }
            done += 1;
            last = i + 1;
        }
        if done > MAP_PAGES_FLUSH_ONE_BY_ONE {
            Self::host_flush(None);
        } else {
            for &(vaddr, _, _) in &pages[..last] {
                Self::host_flush(Some(vaddr));
            }
        }
        result
    }

    /// The level [`Self::walk`] labels this tree's ROOT with. It names levels
    /// from the top of a 4-level tree, because that is how it turns an index
    /// into an address (`i << (12 + (3 - level) * 9)`). A 3-level table's root
    /// is the P3, so it starts one level down.
    fn root_walk_level() -> usize {
        4 - L::LEVEL
    }

    fn walk(
        &self,
        table: &[PTE],
        level: usize,
        start_vaddr: usize,
        limit: usize,
        func: &impl Fn(usize, usize, usize, &PTE),
    ) {
        let mut n = 0;
        for (i, entry) in table.iter().enumerate() {
            let vaddr = start_vaddr + (i << (12 + (3 - level) * 9));
            if entry.is_present() {
                func(level, i, vaddr, entry);
                if level < 3 && !entry.is_leaf() {
                    let table_entry = next_table_mut(entry).unwrap();
                    self.walk(table_entry, level + 1, vaddr, limit, func);
                }
                n += 1;
                if n >= limit {
                    break;
                }
            }
        }
    }

    #[allow(unused)]
    fn dump(&self, limit: usize, print_fn: impl Fn(core::fmt::Arguments)) {
        static LOCK: Mutex<()> = Mutex::new(());
        let _lock = LOCK.lock();

        print_fn(format_args!("Root: {:x?}\n", self.table_phys()));
        self.walk(
            table_of(self.table_phys()),
            // From the root of a 3-level table this used to pass 0, and
            // printed every address 512 GiB apart instead of 1 GiB.
            Self::root_walk_level(),
            0,
            limit,
            &|level: usize, idx: usize, vaddr: usize, entry: &PTE| {
                for _ in 0..level {
                    print_fn(format_args!("  "));
                }
                print_fn(format_args!(
                    "[{} - {:x}], {:08x?}: {:x?}\n",
                    level, idx, vaddr, entry
                ));
            },
        );
    }

    #[cfg(not(target_arch = "x86_64"))]
    pub(crate) unsafe fn activate(&mut self) {
        crate::vm::activate_paging(self.table_phys());
    }
}

/// Public implementation.
impl<L: PageTableLevel, PTE: GenericPTE> PageTableImpl<L, PTE> {
    /// Address-space filter for this table's shootdowns. The rule itself, and
    /// why each half of it exists, lives in
    /// [`crate::common::ipi::aspace_filter`]; here it is only handed this
    /// table's root and whatever the architecture publishes as the kernel's.
    fn aspace_filter(&self, vaddr: Option<VirtAddr>) -> Option<usize> {
        shootdown_filter(vaddr, self.table_phys(), crate::vm::kernel_vmtoken())
    }

    /// This CPU's TLB, for a table the CPU walks itself. A second-stage
    /// (guest) table is never loaded as the host's own (`GenericPTE::HOST_TLB`
    /// is `false` for it): its owner invalidates the guest's TLB instead, and
    /// a host flush would only cost time.
    #[inline]
    fn host_flush(vaddr: Option<VirtAddr>) {
        if PTE::HOST_TLB {
            crate::vm::flush_tlb(vaddr);
        }
    }

    /// The other CPUs' TLBs, under the same rule as [`Self::host_flush`].
    #[inline]
    fn host_remote_flush(&self, vaddr: Option<VirtAddr>) {
        if PTE::HOST_TLB {
            crate::common::ipi::remote_flush_tlb_aspace(vaddr, self.aspace_filter(vaddr));
        }
    }

    pub fn new() -> Self {
        Self::try_new().expect("failed to alloc frame")
    }

    /// [`Self::new`], or `None` when there is no frame for the root.
    ///
    /// A process is born with one: `fork` with every frame taken used to end
    /// on the `expect` above, a kernel panic holding a lock (QEMU 2 GiB, a
    /// fork bomb, 2026-11-23), where Linux answers `fork` with ENOMEM.
    pub fn try_new() -> Option<Self> {
        let root = PhysFrame::new_zero()?;
        Some(Self {
            root,
            intrm_tables: Vec::new(),
            gather: 0,
            gather_pending: false,
            resident: Resident::default(),
            _phantom: PhantomData,
        })
    }

    /// Create a new `PageTable` from current VM token. (e.g. CR3, SATP, ...)
    pub fn from_current() -> Self {
        unsafe { Self::from_root(crate::vm::current_vmtoken()) }
    }

    /// Whether `vaddr` is on a present page, asked without
    /// [`GenericPageTable::query`]'s `trace!`.
    ///
    /// For a crash path deciding whether a read is safe: under `LOG=trace`
    /// the logger writes every query to the graphic console, so a stop screen
    /// that scanned a stack with `query` wrote that console a thousand times
    /// before it could draw. And present, not "has flags": a PROT_NONE leaf
    /// or a stack guard page is a mapping the CPU still faults on.
    pub fn is_present(&self, vaddr: VirtAddr) -> bool {
        matches!(self.get_entry_mut(vaddr), Ok((entry, _)) if entry.is_present())
    }

    /// How many bytes at the **top** of `[base, base + size)` the hardware may
    /// have recorded a write to, or `None` when this table cannot say.
    ///
    /// This is the permission slip for the scheduler's bounded stack poison
    /// (`executor::poison_bound`). A coroutine stack grows down from the top
    /// of its usable region, so what a previous occupant left behind is a run
    /// of pages at the top, and poisoning only those is the difference between
    /// 2 MiB and a few pages of stores on every preemption-mid-poll. What
    /// makes it safe rather than hopeful is that the answer comes from the
    /// hardware's own dirty bit, which is cleared in one place only
    /// ([`Self::clear_dirty_range`], on a region that has just been poisoned
    /// whole and with every TLB flushed behind it): between two of those it
    /// is monotone per frame, so it can only ever over-report, and
    /// over-reporting costs stores.
    ///
    /// The scan runs bottom-up and stops at the **first** dirty page, which is
    /// the deepest one: every page above it is inside the answer anyway, so
    /// whether it is dirty, huge or absent does not change the result. A page
    /// below that cannot answer — no dirty bit on this architecture, a huge
    /// leaf, nothing mapped — makes the whole thing `None`, which the caller
    /// reads as "poison everything", i.e. exactly what it did before this
    /// existed.
    ///
    /// One walk per 2 MiB and then a straight scan of 8-byte entries, rather
    /// than a walk per page: the 512 walks a naive loop would do cost more
    /// than the stores they are there to avoid.
    pub fn dirty_depth_from_top(&self, base: VirtAddr, size: usize) -> Option<usize> {
        const PAGE: usize = PageSize::Size4K as usize;
        const CHUNK: usize = PageSize::Size2M as usize;
        if size == 0 {
            return Some(0);
        }
        // Not page-aligned: the dirty bit is per page and this is not the
        // caller's shape. Refuse rather than round, which would be a promise
        // about bytes outside the pages that were asked about.
        if !base.is_multiple_of(PAGE) || !size.is_multiple_of(PAGE) {
            return None;
        }
        let mut table: Option<(usize, &[PTE])> = None;
        for off in (0..size).step_by(PAGE) {
            let vaddr = base + off;
            let chunk = vaddr & !(CHUNK - 1);
            let t = match table {
                Some((c, t)) if c == chunk => t,
                _ => {
                    let t = self.p1_table_of(vaddr).ok()?;
                    table = Some((chunk, t));
                    t
                }
            };
            let entry = &t[p1_index(vaddr)];
            if !entry.is_present() {
                return None;
            }
            if entry.dirty()? {
                return Some(size - off);
            }
        }
        Some(0)
    }

    /// Forget the writes recorded on the 4 KiB pages of `[base, base +
    /// size)`, and return how many pages now read clean that did not.
    ///
    /// The other half of [`Self::dirty_depth_from_top`]: that one can only
    /// bound the scheduler's stack poison on a region that started clean,
    /// and a region that has just been poisoned whole is one whose pages may
    /// start again -- what they hold is poison, and from here on a recorded
    /// write means somebody put something else there.
    ///
    /// A page that is not an ordinary present 4 KiB entry, or whose format
    /// cannot forget ([`GenericPTE::clear_dirty`]), is left as it was and
    /// keeps reading written: the answer stays an over-estimate.
    ///
    /// **The caller must flush these pages from every CPU's TLB before
    /// anything may write them**, whenever the count is not zero. A TLB entry
    /// that already carries the bit absorbs a write without recording it.
    pub fn clear_dirty_range(&mut self, base: VirtAddr, size: usize) -> usize {
        const PAGE: usize = PageSize::Size4K as usize;
        if !base.is_multiple_of(PAGE) || !size.is_multiple_of(PAGE) {
            return 0;
        }
        let mut cleared = 0;
        for off in (0..size).step_by(PAGE) {
            let vaddr = base + off;
            let Ok(table) = self.p1_table_of_mut(vaddr) else {
                continue;
            };
            let entry = &mut table[p1_index(vaddr)];
            if entry.is_present() && entry.dirty() == Some(true) && entry.clear_dirty() {
                cleared += 1;
            }
        }
        cleared
    }

    /// Record a write on every present 4 KiB page of `[base, base + size)`:
    /// the undo of [`Self::clear_dirty_range`], for a caller whose flush did
    /// not reach every CPU (`stack_guard::mark_clean`). Over-reporting is the
    /// safe direction of [`Self::dirty_depth_from_top`], so every page gets
    /// the bit, not only the ones that had it before.
    ///
    /// A plain read-modify-write of a live entry, which may lose an accessed
    /// bit another CPU's walker sets in between; it cannot lose a dirty bit,
    /// since it sets that one itself.
    pub fn mark_dirty_range(&mut self, base: VirtAddr, size: usize) {
        const PAGE: usize = PageSize::Size4K as usize;
        for off in (0..size).step_by(PAGE) {
            let vaddr = base + off;
            let Ok(table) = self.p1_table_of_mut(vaddr) else {
                continue;
            };
            let entry = &mut table[p1_index(vaddr)];
            if entry.is_present() {
                entry.set_dirty();
            }
        }
    }

    pub fn clone_kernel(&self) -> Self {
        self.try_clone_kernel().expect("failed to alloc frame")
    }

    /// [`Self::clone_kernel`], or `None` when there is no frame for the root.
    pub fn try_clone_kernel(&self) -> Option<Self> {
        let pt = Self::try_new()?;
        crate::vm::pt_clone_kernel_space(pt.table_phys(), self.table_phys());
        Some(pt)
    }
}

impl<L: PageTableLevel, PTE: GenericPTE> Default for PageTableImpl<L, PTE> {
    fn default() -> Self {
        Self::new()
    }
}

impl<L: PageTableLevel, PTE: GenericPTE> GenericPageTable for PageTableImpl<L, PTE> {
    fn table_phys(&self) -> PhysAddr {
        self.root.paddr()
    }

    fn take_accessed(&mut self, vaddr: VirtAddr) -> Option<bool> {
        let table = self.p1_table_of_mut(vaddr).ok()?;
        let entry = &mut table[p1_index(vaddr)];
        if !entry.is_present() {
            return None;
        }
        entry.take_accessed()
    }

    fn map(&mut self, page: Page, paddr: PhysAddr, flags: MMUFlags) -> PagingResult {
        // `page_walk::map` (proved with Verus): the tables made where there
        // are none, the entry filled only if it was unused, and then exactly
        // the addresses of that page map it. The entry is built whole by
        // `Walk::make` and stored once.
        let root = self.table_phys();
        let mut walk = Walk::<PTE, _>::new(|| self.alloc_intrm_table());
        let args = EntryArgs {
            paddr: Some(paddr),
            flags: Some(flags),
        };
        let (_, _, entry) = page_walk::map(
            &mut walk,
            root,
            Self::top(),
            page.vaddr,
            size_level(page.size),
            &args,
        )
        .map_err(paging_error)?;
        // Asked of the entry, not of `flags`: the count out in
        // `unmap_no_shootdown` can only ask the entry, and the two answers
        // have to be the same one.
        if !entry.is_special() {
            self.resident.add(page.size as usize);
        }
        Self::host_flush(Some(page.vaddr));
        trace!(
            "PageTable map: {:x?} -> {:x?}, flags={:?} in {:#x?}",
            page,
            paddr,
            flags,
            self.table_phys()
        );
        Ok(())
    }

    /// One walk per table of 4 KiB entries rather than one per page, and
    /// the local TLB flushed once at the end (the whole of it past
    /// [`MAP_PAGES_FLUSH_ONE_BY_ONE`] pages) rather than once per page: the
    /// same entries, flags and counts as [`map`](Self::map) of each.
    fn map_pages(&mut self, pages: &[(VirtAddr, PhysAddr, MMUFlags)]) -> PagingResult {
        self.map_run(pages, false)
    }

    fn map_absent(&mut self, pages: &[(VirtAddr, PhysAddr, MMUFlags)]) {
        let _ = self.map_run(pages, true);
    }

    fn unmap(&mut self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, PageSize)> {
        let ret = self.unmap_no_shootdown(vaddr)?;
        // Removing a mapping leaves stale TLB entries on the other CPUs that
        // still point at the old frame; once it is freed and reused this
        // corrupts the new owner. Shoot down the entry on every other online
        // CPU. Range operations use `unmap_no_shootdown` in a loop plus one
        // `remote_flush_all` instead — a synchronous shootdown per page is
        // O(pages × ack-wait) and livelocks when a peer can't ack.
        self.host_remote_flush(Some(vaddr));
        Ok(ret)
    }

    /// The distance from `vaddr` to the end of the highest-level entry that is
    /// absent above it (see `GenericPageTable::unmapped_span`): nothing can be
    /// mapped under a table that was never allocated, so a range walk may jump
    /// over all of it at once. This is `pgd_none`/`pud_none`/`pmd_none` in
    /// `mm/memory.c`, and the reason a terabyte of untouched reservation costs
    /// a few hundred entry reads to tear down instead of 268 million.
    ///
    /// Inside a leaf table the answer runs to the next entry in use, the
    /// table's end, or 16 pages, whichever comes first. An entry in use answers one page: the caller is then not
    /// in a hole, and its own per-page work is what has to happen anyway.
    fn unmapped_span(&self, vaddr: VirtAddr) -> usize {
        /// Bytes covered by one entry at each level. Mirrors `p*_index`, which
        /// shifts by 12 + 27 / 12 + 18 / 12 + 9.
        const P4_SPAN: usize = 1 << (12 + 27);
        const P3_SPAN: usize = 1 << (12 + 18);
        const P2_SPAN: usize = 1 << (12 + 9);
        // Distance from `vaddr` to the end of the `span`-sized, `span`-aligned
        // block holding it. Never zero, never past that block.
        let to_block_end = |span: usize| span - (vaddr & (span - 1));

        let p3 = if L::LEVEL == 4 {
            let p4 = table_of_mut::<PTE>(self.table_phys());
            let p4e = &p4[p4_index(vaddr)];
            if p4e.is_leaf() {
                return PageSize::Size4K as usize;
            }
            match next_table_mut::<PTE>(p4e) {
                Ok(t) => t,
                Err(_) => return to_block_end(P4_SPAN),
            }
        } else {
            table_of_mut::<PTE>(self.table_phys())
        };

        let p3e = &p3[p3_index(vaddr)];
        if p3e.is_leaf() {
            return PageSize::Size4K as usize;
        }
        let p2 = match next_table_mut::<PTE>(p3e) {
            Ok(t) => t,
            Err(_) => return to_block_end(P3_SPAN),
        };

        let p2e = &p2[p2_index(vaddr)];
        if p2e.is_leaf() {
            return PageSize::Size4K as usize;
        }
        let p1 = match next_table_mut::<PTE>(p2e) {
            Ok(t) => t,
            Err(_) => return to_block_end(P2_SPAN),
        };
        // The leaf table exists: count the unused entries from `vaddr` on, up
        // to the next used one or the table's end. A 32 KiB munmap of a fresh
        // mapping that was touched once would otherwise walk the three upper
        // levels again for each of its seven empty pages. Capped: the caller
        // clamps to its own range, which is usually a few pages, and scanning
        // hundreds of empty entries for it measured slower than the walks.
        const SCAN_MAX: usize = 16;
        let n = p1[p1_index(vaddr)..]
            .iter()
            .take(SCAN_MAX)
            .take_while(|e| e.is_unused())
            .count();
        if n == 0 {
            return PageSize::Size4K as usize;
        }
        n * PageSize::Size4K as usize - (vaddr & (PageSize::Size4K as usize - 1))
    }

    fn unmap_no_shootdown(&mut self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, PageSize)> {
        // Inside a gather window the paired `remote_flush_all` is swallowed, so
        // record here that one is owed. Recorded before the fallible lookup on
        // purpose: an entry that turns out to be absent owes nothing, but an
        // extra flush costs one IPI and a missed one costs silent corruption.
        self.gather_pending |= self.gather > 0;
        // `page_walk::unmap` (proved with Verus): the entry that maps `vaddr`
        // cleared, and then exactly the addresses under it map nothing.
        let (entry, level) = page_walk::unmap(
            &mut Walk::<PTE, _>::reading(),
            self.table_phys(),
            Self::top(),
            vaddr,
            MAX_LEAF_LEVEL,
        )
        .map_err(paging_error)?;
        let size = level_size(level);
        // Aligned down for the reason `split_huge_page` gives.
        let paddr = size.align_down(entry.addr());
        let counted = !entry.is_special();
        if counted {
            self.resident.sub(size as usize);
        }
        // Gathered range ops pay one local flush when the window closes
        // (`remote_flush_tlb_aspace`); per-page INVLPG here is O(pages).
        if self.gather == 0 {
            Self::host_flush(Some(vaddr));
        }
        trace!("PageTable unmap: {:x?} in {:#x?}", vaddr, self.table_phys());
        Ok((paddr, size))
    }

    fn update(
        &mut self,
        vaddr: VirtAddr,
        paddr: Option<PhysAddr>,
        flags: Option<MMUFlags>,
    ) -> PagingResult<PageSize> {
        let size = self.update_no_shootdown(vaddr, paddr, flags)?;
        // Reducing permissions / repointing a live mapping (e.g. COW write
        // protect) must invalidate the stale entry on the other CPUs too.
        self.host_remote_flush(Some(vaddr));
        Ok(size)
    }

    fn update_no_shootdown(
        &mut self,
        vaddr: VirtAddr,
        paddr: Option<PhysAddr>,
        flags: Option<MMUFlags>,
    ) -> PagingResult<PageSize> {
        // See `unmap_no_shootdown`: inside a gather window this records the
        // shootdown the swallowed `remote_flush_all` would have performed.
        self.gather_pending |= self.gather > 0;
        // Symmetric with `unmap_no_shootdown`/`query`: an update must never
        // resurrect a decommitted leaf. `get_entry_mut` returns a leaf as long
        // as the intermediate P4..P1 tables are present, even if the leaf
        // itself was cleared (e.g. by a prior `unmap`). Without this guard,
        // `update(va, None, Some(RXW))` on such a cleared leaf stamps
        // PRESENT|WRITABLE onto an entry whose addr() is 0, producing a phantom
        // PTE mapping the VA to physical frame 0 — a store then lands in phys 0
        // with no fault and no VMO commit (the demand-paged anon corruption that
        // aborted mimalloc/apk with "corrupted free list entry" / SIGSEGV).
        // Returning NotMapped lets the `.ignore()` at the mprotect/range_change
        // call sites be the true no-op they assume, so the page stays unmapped
        // and re-faults cleanly into `handle_page_fault`.
        //
        // `page_walk::update` (proved with Verus) refuses an unused entry
        // with `NotMapped`, and otherwise changes exactly the addresses under
        // the leaf; the new entry is built whole by `Walk::remake`.
        let args = EntryArgs { paddr, flags };
        let (old, level, _, _, entry) = page_walk::update(
            &mut Walk::<PTE, _>::reading(),
            self.table_phys(),
            Self::top(),
            vaddr,
            MAX_LEAF_LEVEL,
            &args,
        )
        .map_err(paging_error)?;
        let size = level_size(level);
        let counted_before = !old.is_special();
        match (counted_before, !entry.is_special()) {
            (true, false) => self.resident.sub(size as usize),
            (false, true) => self.resident.add(size as usize),
            _ => {}
        }
        if self.gather == 0 {
            Self::host_flush(Some(vaddr));
        }
        trace!(
            "PageTable update: {:x?}, flags={:?} in {:#x?}",
            vaddr,
            flags,
            self.table_phys()
        );
        Ok(size)
    }

    /// One walk to each table of 4 KiB entries the run crosses, and then its
    /// entries read in place. A page whose table cannot be reached (a huge
    /// leaf, or nothing mapped above it) is asked of [`Self::query`], so the
    /// answers are the ones a `query` per page gives.
    fn query_each(
        &self,
        base: VirtAddr,
        pages: usize,
        f: &mut dyn FnMut(PagingResult<(PhysAddr, MMUFlags, PageSize)>) -> bool,
    ) {
        const CHUNK: usize = PageSize::Size2M as usize;
        let mut table: Option<(usize, Option<&[PTE]>)> = None;
        for i in 0..pages {
            let vaddr = base + i * crate::PAGE_SIZE;
            let chunk = vaddr & !(CHUNK - 1);
            let t = match table {
                Some((c, t)) if c == chunk => t,
                _ => {
                    let t = self.p1_table_of(vaddr).ok();
                    table = Some((chunk, t));
                    t
                }
            };
            let answer = match t {
                Some(t) => {
                    let entry = &t[p1_index(vaddr)];
                    if entry.is_unused() {
                        Err(PagingError::NotMapped)
                    } else {
                        Ok((
                            PageSize::Size4K.align_down(entry.addr()),
                            entry.flags(),
                            PageSize::Size4K,
                        ))
                    }
                }
                None => self.query(vaddr),
            };
            if !f(answer) {
                return;
            }
        }
    }

    /// As [`Self::query_each`]: each table of 4 KiB entries walked to once,
    /// each entry remade as `page_walk::update` remakes it (an unused one is
    /// refused, `NotMapped`), and one flush of this CPU's TLB for the run.
    fn update_flags_each(&mut self, base: VirtAddr, pages: usize, flags: MMUFlags) -> PagingResult {
        const CHUNK: usize = PageSize::Size2M as usize;
        if pages == 0 {
            return Ok(());
        }
        let args = EntryArgs {
            paddr: None,
            flags: Some(flags),
        };
        let walk = Walk::<PTE, _>::reading();
        self.gather_pending |= self.gather > 0;
        let mut result = Ok(());
        // Pages the run took out of the resident count, and put in: applied
        // after, the leaf table being borrowed from `self` meanwhile.
        let (mut uncounted, mut counted) = (0usize, 0usize);
        let mut i = 0;
        while i < pages {
            let vaddr = base + i * crate::PAGE_SIZE;
            let in_chunk = (CHUNK - (vaddr & (CHUNK - 1))) / crate::PAGE_SIZE;
            let n = in_chunk.min(pages - i);
            match self.p1_table_of_mut(vaddr) {
                Ok(t) => {
                    let first = p1_index(vaddr);
                    for entry in &mut t[first..first + n] {
                        if entry.is_unused() {
                            result = Err(PagingError::NotMapped);
                            break;
                        }
                        let old = *entry;
                        *entry = page_walk::Tables::remake(&walk, &old, &args, 0);
                        match (!old.is_special(), !entry.is_special()) {
                            (true, false) => uncounted += 1,
                            (false, true) => counted += 1,
                            _ => {}
                        }
                    }
                }
                // A huge leaf or nothing above: page by page, as before.
                Err(_) => {
                    for j in 0..n {
                        let va = vaddr + j * crate::PAGE_SIZE;
                        if let Err(e) = self.update_no_shootdown(va, None, Some(flags)) {
                            result = Err(e);
                            break;
                        }
                    }
                }
            }
            if result.is_err() {
                break;
            }
            i += n;
        }
        self.resident.sub(uncounted * PageSize::Size4K as usize);
        self.resident.add(counted * PageSize::Size4K as usize);
        if self.gather == 0 {
            Self::host_flush(None);
        }
        result
    }

    fn remote_flush_all(&self) {
        if self.gather > 0 {
            // A gather window is open: record the debt and let the caller that
            // opened it pay once. `set_gather` is the only way back out, and it
            // reports what is owed.
            //
            // Interior mutability through `&self` would be needed to record it
            // here, so the flag is set by the `&mut self` paths instead — see
            // `note_gathered_flush`, called from `unmap_no_shootdown` and
            // `update_no_shootdown`, which are the only operations that can
            // leave a stale remote entry inside a window.
            return;
        }
        self.host_remote_flush(None);
    }

    fn remote_flush_page(&self, vaddr: VirtAddr) {
        // Inside a gather window, as `remote_flush_all`: the window pays.
        if self.gather > 0 {
            return;
        }
        self.host_remote_flush(Some(vaddr));
    }

    /// Every table allocated below the root, and they are only freed with
    /// the whole table: an address space that unmapped a range still counts
    /// the tables that held it, where Linux frees them (`free_pgtables`).
    fn table_bytes(&self) -> usize {
        self.intrm_tables.len() * crate::PAGE_SIZE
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

    fn take_user_tables(&mut self) -> Vec<PhysFrame> {
        use alloc::collections::BTreeSet;
        if self.intrm_tables.is_empty() {
            return Vec::new();
        }
        let owned: BTreeSet<PhysAddr> = self.intrm_tables.iter().map(|f| f.paddr()).collect();
        let mut unlinked = BTreeSet::new();
        // Tables reachable from `entry` that are ours, the table itself first.
        // `level` is the entry's own: a level-3 (P1) table holds only leaves.
        fn collect<PTE: GenericPTE>(
            entry: &PTE,
            level: usize,
            owned: &BTreeSet<PhysAddr>,
            out: &mut BTreeSet<PhysAddr>,
        ) -> bool {
            if level >= 3 || entry.is_leaf() || !entry.is_present() {
                return false;
            }
            let table = entry.addr();
            if !owned.contains(&table) {
                return false;
            }
            out.insert(table);
            // Not into a table of pages: no entry there leads to another, and
            // reading all 512 of each was 6 % of starting a program.
            if level < 2 {
                for e in table_of::<PTE>(table) {
                    // Most are empty: not worth a call each.
                    if e.is_present() {
                        collect(e, level + 1, owned, out);
                    }
                }
            }
            true
        }
        let root_level = Self::root_walk_level();
        let root = table_of_mut::<PTE>(self.table_phys());
        // The lower half is the user half on every architecture this crate
        // pages for (x86_64's 0..0x8000_0000_0000, Sv39's lower 256 GiB);
        // `pt_clone_kernel_space` shares the upper one with the kernel.
        for entry in root[..ENTRY_COUNT / 2].iter_mut() {
            if collect(entry, root_level, &owned, &mut unlinked) {
                entry.clear();
            }
        }
        if unlinked.is_empty() {
            return Vec::new();
        }
        let (taken, kept): (Vec<PhysFrame>, Vec<PhysFrame>) =
            core::mem::take(&mut self.intrm_tables)
                .into_iter()
                .partition(|f| unlinked.contains(&f.paddr()));
        self.intrm_tables = kept;
        taken
    }

    fn set_gather(&mut self, on: bool) -> bool {
        if on {
            self.gather += 1;
            false
        } else {
            self.gather = self.gather.saturating_sub(1);
            if self.gather > 0 {
                return false; // an outer window is still open
            }
            core::mem::take(&mut self.gather_pending)
        }
    }

    fn query(&self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, MMUFlags, PageSize)> {
        let (entry, size) = self.get_entry_mut(vaddr)?;
        if entry.is_unused() {
            return Err(PagingError::NotMapped);
        }
        let off = size.page_offset(vaddr);
        // Aligned down for the reason `split_huge_page` gives.
        let ret = (size.align_down(entry.addr()) + off, entry.flags(), size);
        trace!("PageTable query: {:x?} => {:x?}", vaddr, ret);
        Ok(ret)
    }
}

const ENTRY_COUNT: usize = 512;

/// The `aspace` argument of the shootdown for a change at `vaddr` (`None`:
/// the whole table) in the table rooted at `root`.
///
/// [`crate::common::ipi::aspace_filter`] decides by the root, which is right
/// for the user half: only a CPU that has that root loaded can hold its
/// translations. The kernel half is not the root's. Every address space
/// shares it (`pt_clone_kernel_space`), so a table built with `from_current`
/// over whatever root is loaded -- a user process's, in a syscall -- changes
/// a translation every CPU may hold, whichever root that CPU runs. Filtered
/// by the root, the physmap's cache attribute flips of
/// `drivers_dma_mark_uncached` / `drivers_dma_dealloc` reached only the CPUs
/// running the calling process, and the rest kept a WB alias of a page now
/// UC (or a UC alias of a page handed back as WB): the mixed memory types
/// those functions exist to prevent. The kernel half is the one whose top
/// bit is set, on all three architectures.
pub(crate) fn shootdown_filter(
    vaddr: Option<VirtAddr>,
    root: PhysAddr,
    kernel_token: PhysAddr,
) -> Option<usize> {
    if vaddr.is_some_and(|va| (va as isize) < 0) {
        return None;
    }
    crate::common::ipi::aspace_filter(root, kernel_token)
}

const fn p4_index(vaddr: usize) -> usize {
    (vaddr >> (12 + 27)) & (ENTRY_COUNT - 1)
}

const fn p3_index(vaddr: usize) -> usize {
    (vaddr >> (12 + 18)) & (ENTRY_COUNT - 1)
}

/// Up to this many pages [`PageTableImpl::map_pages`] flushes one by one;
/// past it, the whole local TLB once.
const MAP_PAGES_FLUSH_ONE_BY_ONE: usize = 32;

const fn p2_index(vaddr: usize) -> usize {
    (vaddr >> (12 + 9)) & (ENTRY_COUNT - 1)
}

const fn p1_index(vaddr: usize) -> usize {
    (vaddr >> 12) & (ENTRY_COUNT - 1)
}

/// Where the table in frame `paddr` lives: the one place the walker turns a
/// physical address into memory it reads and writes.
///
/// In every kernel build this is `phys_to_virt`, as it always was. Under Kani
/// it is a pointer into the frames of `kani_pmem`, which the verifier can
/// follow; a pointer rebuilt from an integer it cannot, so with
/// `phys_to_virt` no proof about the walker got off the ground.
#[inline(always)]
fn table_ptr<E>(paddr: PhysAddr) -> *mut E {
    #[cfg(all(kani, feature = "libos"))]
    return crate::utils::kani_pmem::frame_ptr(paddr) as *mut E;
    #[cfg(not(all(kani, feature = "libos")))]
    return crate::mem::phys_to_virt(paddr) as *mut E;
}

fn table_of<'a, E>(paddr: PhysAddr) -> &'a [E] {
    unsafe { slice::from_raw_parts(table_ptr::<E>(paddr), ENTRY_COUNT) }
}

fn table_of_mut<'a, E>(paddr: PhysAddr) -> &'a mut [E] {
    unsafe { slice::from_raw_parts_mut(table_ptr::<E>(paddr), ENTRY_COUNT) }
}

fn next_table_mut<'a, E: GenericPTE>(entry: &E) -> PagingResult<&'a mut [E]> {
    // A leaf is a mapped frame, not a table. Reading 512 entries out of it
    // reinterprets whatever the frame holds as page-table entries, and the
    // caller then WRITES one of them -- so a `map` of a 4 KiB page inside an
    // existing 2 MiB or 1 GiB mapping used to scribble a PTE onto the mapped
    // data and install the data frame as a page table. This was a
    // `debug_assert!`, which a release kernel does not compile, so the check
    // that was supposed to catch it was absent exactly where it mattered.
    //
    // `AlreadyMapped` rather than `NotMapped`: something IS mapped over that
    // address, and `map` is the only caller that can act on it.
    // (`page_walk` answers the same for the walks it does.)
    // Checked before `is_present`, because a PROT_NONE huge leaf (`x86` keeps
    // the PS bit and drops PRESENT) is just as much of a mapping.
    if entry.is_leaf() {
        return Err(PagingError::AlreadyMapped);
    }
    if !entry.is_present() {
        return Err(PagingError::NotMapped);
    }
    Ok(table_of_mut(entry.addr()))
}

/// The tables as `page_walk` reads and writes them: the trusted edge of the
/// walk proved with Verus in `verified/page-walk`.
///
/// Every method here makes a promise `page_walk::Tables` states and Verus
/// takes on trust, so each one is a line or two over [`GenericPTE`] (whose
/// encodings Kani checks against the manuals, `utils/pte/kani_proofs.rs`)
/// and the frames under [`table_ptr`]. `alloc` gives a zeroed frame no table
/// uses, which is what [`PhysFrame::new_zero`] and the frame allocator
/// (proved in `utils/frame_bitmap_kani.rs` and `utils/pcp_kani.rs`) promise.
pub(super) struct Walk<PTE, A> {
    alloc: A,
    /// Where frame 0 sits in the kernel's view of physical memory, looked up
    /// once per walk: [`table_ptr`] asks `phys_to_virt`, which goes through
    /// an `InitOnce` on every call, and a walk makes several.
    virt: usize,
    _pte: PhantomData<PTE>,
}

/// A walk that never makes a table: `alloc` is never called by the reading
/// walks, and `unmap`/`update` only write the entry they found.
type Reading<PTE> = Walk<PTE, fn() -> Option<PhysAddr>>;

impl<PTE: GenericPTE> Reading<PTE> {
    pub(super) fn reading() -> Self {
        Walk::new(|| None)
    }
}

impl<PTE: GenericPTE, A: FnMut() -> Option<PhysAddr>> Walk<PTE, A> {
    fn new(alloc: A) -> Self {
        Walk {
            alloc,
            // Unused where `slot` keeps asking `table_ptr` (Kani's frames do
            // not include frame 0).
            #[cfg(not(any(feature = "libos", kani)))]
            virt: crate::mem::phys_to_virt(0),
            #[cfg(any(feature = "libos", kani))]
            virt: 0,
            _pte: PhantomData,
        }
    }

    /// Entry `i` of the table in frame `t`. Bare metal maps all physical
    /// memory at one offset, so this is [`table_ptr`] without the lookup;
    /// `libos` (whose `phys_to_virt` checks the address) and Kani (whose
    /// frames are not at one offset) keep asking it.
    #[inline(always)]
    fn slot(&self, t: PhysAddr, i: usize) -> *mut PTE {
        #[cfg(not(any(feature = "libos", kani)))]
        let table = (self.virt + t) as *mut PTE;
        #[cfg(any(feature = "libos", kani))]
        return &mut table_of_mut::<PTE>(t)[i & (ENTRY_COUNT - 1)];
        #[cfg(not(any(feature = "libos", kani)))]
        unsafe {
            table.add(i & (ENTRY_COUNT - 1))
        }
    }
}

/// What `map` and `update` put in an entry: a frame, flags, or both.
pub(super) struct EntryArgs {
    pub(super) paddr: Option<PhysAddr>,
    pub(super) flags: Option<MMUFlags>,
}

impl<PTE: GenericPTE, A: FnMut() -> Option<PhysAddr>> page_walk::Tables for Walk<PTE, A> {
    type E = PTE;
    type Args = EntryArgs;

    #[inline(always)]
    fn is_leaf(e: &PTE) -> bool {
        e.is_leaf()
    }

    #[inline(always)]
    fn is_present(e: &PTE) -> bool {
        e.is_present()
    }

    #[inline(always)]
    fn is_unused(e: &PTE) -> bool {
        e.is_unused()
    }

    #[inline(always)]
    fn addr(e: &PTE) -> usize {
        e.addr()
    }

    fn alloc(&mut self) -> Option<usize> {
        (self.alloc)()
    }

    fn link(&mut self, t: usize, i: usize, c: usize) {
        unsafe { (*self.slot(t, i)).set_table(c) };
    }

    #[inline(always)]
    fn write(&mut self, t: usize, i: usize, e: PTE) {
        unsafe { *self.slot(t, i) = e };
    }

    /// `map`'s entry: the mark first, then the frame aligned to the page,
    /// then the flags, as `map` has always set them, but on a copy that is
    /// stored whole.
    fn make(&self, old: &PTE, args: &EntryArgs, level: usize) -> PTE {
        let size = level_size(level);
        let mut e = *old;
        if let (Some(paddr), Some(flags)) = (args.paddr, args.flags) {
            e.set_special(flags.contains(MMUFlags::SPECIAL));
            e.set_addr(size.align_down(paddr));
            e.set_flags(flags, size.is_huge());
        }
        e
    }

    /// `update`'s entry: a new frame, new flags, or both; with both it is a
    /// new page in an old slot -- the write fault that replaces the zero
    /// frame with the private copy (`wp_page_copy`) -- so the mark is the new
    /// page's. New flags alone are an `mprotect`, and the page is what it was.
    fn remake(&self, old: &PTE, args: &EntryArgs, level: usize) -> PTE {
        let size = level_size(level);
        let mut e = *old;
        if let Some(paddr) = args.paddr {
            e.set_addr(paddr);
        }
        if let Some(flags) = args.flags {
            e.set_flags(flags, size.is_huge());
            if args.paddr.is_some() {
                e.set_special(flags.contains(MMUFlags::SPECIAL));
            }
        }
        e
    }

    fn cleared(e: &PTE) -> PTE {
        let mut c = *e;
        c.clear();
        c
    }

    #[inline(always)]
    fn read(&self, t: usize, i: usize) -> PTE {
        unsafe { *self.slot(t, i) }
    }
}

/// The highest level the kernel maps a leaf at (1 GiB). A leaf above it is
/// `AlreadyMapped`, as `next_table_mut` has always called it.
const MAX_LEAF_LEVEL: usize = 2;

/// The size of a leaf at `level` (0 holds the 4 KiB entries).
fn level_size(level: usize) -> PageSize {
    match level {
        0 => PageSize::Size4K,
        1 => PageSize::Size2M,
        _ => PageSize::Size1G,
    }
}

/// The level a leaf of `size` sits at.
fn size_level(size: PageSize) -> usize {
    match size {
        PageSize::Size4K => 0,
        PageSize::Size2M => 1,
        PageSize::Size1G => 2,
    }
}

fn paging_error(e: page_walk::WalkError) -> PagingError {
    match e {
        page_walk::WalkError::NotMapped => PagingError::NotMapped,
        page_walk::WalkError::AlreadyMapped => PagingError::AlreadyMapped,
        page_walk::WalkError::NoMemory => PagingError::NoMemory,
    }
}

/// The page-table walker every architecture uses, on the host.
///
/// This module was `#[cfg(not(feature = "libos"))]`, so no `cargo test` has
/// ever compiled it, let alone run it: the code that turns a virtual address
/// into a page-table entry for x86_64, aarch64 and riscv64 alike had zero
/// tests. Nothing here needs hardware -- a page table is a tree of 512-entry
/// arrays in physical memory, and `libos` has physical memory -- so the only
/// thing standing in the way was the `cfg`.
///
/// The entry type below is shaped like [`X86PTE`](../../bare/arch/x86_64/vm.rs):
/// physical address in bits 12..52, a present bit, and a page-size bit that
/// tells a mapped frame from a pointer to the next table. The walker only
/// ever asks a `GenericPTE` those questions, so that is enough to exercise it
/// exactly as the real ones do.
#[cfg(test)]
mod shootdown_filter_tests {
    use super::shootdown_filter;

    const KERNEL: usize = 0x1000;
    const USER: usize = 0x2000;

    #[test]
    /// A kernel-half address is every CPU's, whichever root the table was
    /// walked from: x86_64's physmap, riscv64's Sv39 kernel window, aarch64's
    /// TTBR1 half.
    fn a_kernel_address_is_flushed_everywhere_from_a_user_root() {
        for va in [
            0xffff_8000_0000_1000usize,
            0xffff_ffc0_8000_0000,
            0xffff_0000_4000_0000,
        ] {
            assert_eq!(shootdown_filter(Some(va), USER, KERNEL), None, "{va:#x}");
        }
    }

    #[test]
    /// The user half and a whole-table flush stay filtered by the root, as
    /// before: only a CPU with that root loaded can hold them.
    fn a_user_address_stays_with_its_root() {
        assert_eq!(shootdown_filter(Some(0x40_0000), USER, KERNEL), Some(USER));
        assert_eq!(
            shootdown_filter(Some(0x7fff_ffff_f000), USER, KERNEL),
            Some(USER)
        );
        assert_eq!(shootdown_filter(None, USER, KERNEL), Some(USER));
        assert_eq!(shootdown_filter(None, KERNEL, KERNEL), None);
    }
}

#[cfg(test)]
mod walker_tests {
    use super::*;
    use crate::utils::test_frames;
    use crate::PAGE_SIZE;
    use alloc::vec;
    use alloc::vec::Vec;

    const K: usize = PageSize::Size4K as usize;
    const M: usize = PageSize::Size2M as usize;
    const G: usize = PageSize::Size1G as usize;

    const PRESENT: u64 = 1 << 0;
    /// The page-size bit: set in a P3 or P2 entry that maps a frame instead of
    /// pointing at the next table.
    const PS: u64 = 1 << 7;
    /// The dirty bit, where x86 keeps it.
    const D: u64 = 1 << 6;
    /// Not a hardware bit: it makes an entry *mute*, so one table can hold
    /// both entries that can answer "was this written" and entries that
    /// cannot — which is what riscv64 and aarch64 always answer, and what a
    /// mixed table can never happen to be on a real machine but is the
    /// difference between "poison everything" and "poison nothing".
    const MUTE: u64 = 1 << 5;
    const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;
    /// [`MMUFlags::SPECIAL`], in a bit of its own: the flags parked above the
    /// address are cut to eight bits and would drop it.
    const SPECIAL: u64 = 1 << 9;
    /// The `MMUFlags` the caller asked for, parked above the address so they
    /// survive a round trip. A real entry re-derives them from the hardware
    /// bits; that translation is the architecture's business, not the
    /// walker's.
    const FLAGS_SHIFT: u64 = 52;

    #[derive(Clone, Copy, Debug)]
    #[repr(transparent)]
    struct TestPTE(u64);

    std::thread_local! {
        /// How many entries this thread asked whether they are leaves.
        static ASKED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    }

    impl GenericPTE for TestPTE {
        fn addr(&self) -> PhysAddr {
            (self.0 & ADDR_MASK) as usize
        }
        fn flags(&self) -> MMUFlags {
            MMUFlags::from_bits_truncate(((self.0 >> FLAGS_SHIFT) & 0xff) as usize)
        }
        fn is_unused(&self) -> bool {
            self.0 == 0
        }
        fn is_present(&self) -> bool {
            self.0 & PRESENT != 0
        }
        fn is_leaf(&self) -> bool {
            ASKED.with(|n| n.set(n.get() + 1));
            self.0 & PS != 0
        }
        fn dirty(&self) -> Option<bool> {
            if self.0 & MUTE != 0 {
                None
            } else {
                Some(self.0 & D != 0)
            }
        }
        fn set_dirty(&mut self) {
            self.0 |= D;
        }
        fn clear_dirty(&mut self) -> bool {
            if self.0 & MUTE != 0 {
                return false;
            }
            self.0 &= !D;
            true
        }
        fn is_special(&self) -> bool {
            self.0 & SPECIAL != 0
        }
        fn set_special(&mut self, special: bool) {
            if special {
                self.0 |= SPECIAL;
            } else {
                self.0 &= !SPECIAL;
            }
        }
        fn set_addr(&mut self, paddr: PhysAddr) {
            self.0 = (self.0 & !ADDR_MASK) | (paddr as u64 & ADDR_MASK);
        }
        fn set_flags(&mut self, flags: MMUFlags, is_huge: bool) {
            // Like x86: a mapping with no access at all (PROT_NONE) keeps its
            // address and its page-size bit but is not present.
            let mut bits = self.0 & (ADDR_MASK | SPECIAL);
            if flags.intersects(MMUFlags::READ | MMUFlags::WRITE | MMUFlags::EXECUTE) {
                bits |= PRESENT;
            }
            if is_huge {
                bits |= PS;
            }
            self.0 = bits | ((flags.bits() as u64 & 0xff) << FLAGS_SHIFT);
        }
        fn set_table(&mut self, paddr: PhysAddr) {
            self.0 = (paddr as u64 & ADDR_MASK)
                | PRESENT
                | (((MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER).bits() as u64)
                    << FLAGS_SHIFT);
        }
        fn clear(&mut self) {
            self.0 = 0;
        }
    }

    /// The 4-level tree (x86_64, aarch64).
    type Pt4 = PageTableImpl<PageTableLevel4, TestPTE>;
    /// The 3-level tree (riscv64 Sv39), whose root is the P3.
    type Pt3 = PageTableImpl<PageTableLevel3, TestPTE>;

    fn rw() -> MMUFlags {
        MMUFlags::READ | MMUFlags::WRITE
    }

    fn a_table<L: PageTableLevel>() -> PageTableImpl<L, TestPTE> {
        test_frames::install();
        PageTableImpl::new()
    }

    /// A frame of zeros, 2 MiB aligned, to be the data behind a huge page.
    ///
    /// Zeros because that is what a freshly faulted anonymous page holds, and
    /// it is the case that goes silent: a walker that descends into the frame
    /// reads those zeros as unused page-table entries, so `map` believes the
    /// slot is free and FILLS ONE IN -- eight bytes of page-table entry
    /// written over the process's data, with no error returned.
    ///
    /// 2 MiB aligned because `map` aligns a huge page's frame down to the
    /// page's own size: only then is the address a walker would step into the
    /// frame this hands back.
    fn a_zeroed_2m_frame() -> Vec<PhysFrame> {
        let frames = PhysFrame::new_contiguous(1, 21);
        assert!(!frames.is_empty(), "no frame");
        assert!(PageSize::Size2M.is_aligned(frames[0].paddr()));
        crate::mem::pmem_zero(frames[0].paddr(), PAGE_SIZE);
        frames
    }

    fn is_still_zero(frame: &PhysFrame) -> bool {
        let words = unsafe {
            slice::from_raw_parts(
                crate::mem::phys_to_virt(frame.paddr()) as *const u64,
                PAGE_SIZE / 8,
            )
        };
        words.iter().all(|w| *w == 0)
    }

    // ── the address split ──────────────────────────────────────────────────

    /// The four index functions are the whole translation. A wrong shift does
    /// not fail loudly: it maps the page somewhere else and the caller finds
    /// out when a store lands in the wrong process.
    #[test]
    fn an_address_is_split_into_four_nine_bit_indices_and_an_offset() {
        // Each index is nine bits, at 12, 21, 30 and 39.
        let vaddr = (0x1a << 39) | (0x2b << 30) | (0x3c << 21) | (0x4d << 12) | 0x5e;
        assert_eq!(p4_index(vaddr), 0x1a);
        assert_eq!(p3_index(vaddr), 0x2b);
        assert_eq!(p2_index(vaddr), 0x3c);
        assert_eq!(p1_index(vaddr), 0x4d);

        // Each one takes nine bits and no more: the neighbours above and below
        // must not bleed in.
        assert_eq!(p1_index(usize::MAX), 511);
        assert_eq!(p2_index(usize::MAX), 511);
        assert_eq!(p3_index(usize::MAX), 511);
        assert_eq!(p4_index(usize::MAX), 511);
        assert_eq!(p1_index(K - 1), 0);
        assert_eq!(p2_index(M - 1), 0);
        assert_eq!(p3_index(G - 1), 0);

        // A kernel-half address indexes the top of the P4 -- the sign
        // extension above bit 47 must not change which entry it is. This one
        // is the classic -2 GiB kernel window.
        assert_eq!(p4_index(0xffff_ffff_8000_0000), 511);
        assert_eq!(p3_index(0xffff_ffff_8000_0000), 510);
        assert_eq!(p2_index(0xffff_ffff_8000_0000), 0);
        assert_eq!(p1_index(0xffff_ffff_8000_0000), 0);
        assert_eq!(ENTRY_COUNT * core::mem::size_of::<TestPTE>(), PAGE_SIZE);
    }

    // ── map / query / unmap ────────────────────────────────────────────────

    /// `map_pages` leaves the tree exactly as `map` of each page would:
    /// same frames, flags, sizes and resident count, across leaf tables
    /// (and on both tree depths), with holes and a run that crosses into
    /// the next 2 MiB and the next 1 GiB.
    fn map_pages_is_map_of_each<L: PageTableLevel>() {
        let base = 0x10_0000_0000 + G - 3 * M - 5 * K;
        let mut pages = Vec::new();
        for i in 0..2000usize {
            if i % 7 == 3 || (600..900).contains(&i) {
                continue; // holes: a fork maps only what is committed
            }
            let flags = if i % 5 == 0 { MMUFlags::READ } else { rw() };
            pages.push((base + i * K, 0x4000_0000 + (i * 31 % 997) * K, flags));
        }
        let mut one = a_table::<L>();
        for &(v, p, f) in &pages {
            one.map(Page::new_aligned(v, PageSize::Size4K), p, f)
                .unwrap();
        }
        let mut many = a_table::<L>();
        many.map_pages(&pages).unwrap();
        for i in 0..2000usize {
            let v = base + i * K;
            match (one.query(v), many.query(v)) {
                (Ok(a), Ok(b)) => assert_eq!(a, b, "page {}", i),
                (Err(_), Err(_)) => {}
                (a, b) => panic!("page {}: {:?} vs {:?}", i, a.is_ok(), b.is_ok()),
            }
        }
        assert_eq!(one.resident_bytes(), many.resident_bytes());
        assert_eq!(many.resident_bytes(), pages.len() * K);
    }

    #[test]
    fn mapping_many_pages_at_once_is_mapping_each_on_four_levels() {
        map_pages_is_map_of_each::<PageTableLevel4>();
    }

    #[test]
    fn mapping_many_pages_at_once_is_mapping_each_on_three_levels() {
        map_pages_is_map_of_each::<PageTableLevel3>();
    }

    /// Mapping ahead of need leaves what is mapped as it is and goes on, and
    /// counts only what it mapped.
    #[test]
    fn mapping_the_absent_ones_goes_past_a_page_already_mapped() {
        let mut pt = a_table::<PageTableLevel4>();
        // Across the edge of a table.
        let base = 0x2000_0000_0000 + 2 * M - 2 * K;
        for i in [1, 3] {
            let page = Page::new_aligned(base + i * K, PageSize::Size4K);
            pt.map(page, 0x7000 + i * K, rw()).unwrap();
        }
        let pages: Vec<_> = (0..5)
            .map(|i| (base + i * K, 0x10_000 + i * K, MMUFlags::READ))
            .collect();
        pt.map_absent(&pages);
        for i in 0..5 {
            let (paddr, flags, _) = pt.query(base + i * K).unwrap();
            let was = i == 1 || i == 3;
            assert_eq!(paddr, if was { 0x7000 } else { 0x10_000 } + i * K);
            assert_eq!(flags.contains(MMUFlags::WRITE), was, "page {}", i);
        }
        assert_eq!(pt.resident_bytes(), 5 * K);
    }

    /// A page already mapped stops the run there, as `map` would answer
    /// for it: the ones before stay mapped, the ones after are not touched.
    #[test]
    fn mapping_many_stops_at_a_page_already_mapped() {
        let mut pt = a_table::<PageTableLevel4>();
        let base = 0x2000_0000_0000;
        pt.map(
            Page::new_aligned(base + 2 * K, PageSize::Size4K),
            0x7000,
            rw(),
        )
        .unwrap();
        let pages: Vec<_> = (0..4)
            .map(|i| (base + i * K, 0x10_000 + i * K, rw()))
            .collect();
        assert!(matches!(
            pt.map_pages(&pages),
            Err(PagingError::AlreadyMapped)
        ));
        assert_eq!(pt.query(base).unwrap().0, 0x10_000);
        assert_eq!(pt.query(base + K).unwrap().0, 0x11_000);
        assert_eq!(pt.query(base + 2 * K).unwrap().0, 0x7000, "left as it was");
        assert!(pt.query(base + 3 * K).is_err());
        assert_eq!(pt.resident_bytes(), 3 * K);
    }

    #[test]
    fn a_mapped_page_is_found_again_with_its_frame_its_flags_and_its_size() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x2000_0000_0000 + 7 * K;
        let paddr = 0x9876_5000;
        pt.map(Page::new_aligned(vaddr, PageSize::Size4K), paddr, rw())
            .unwrap();

        let (found, flags, size) = pt.query(vaddr).unwrap();
        assert_eq!(found, paddr);
        assert_eq!(flags, rw());
        assert_eq!(size, PageSize::Size4K);

        // The offset inside the page comes back too: `query` answers for an
        // address, not for a page.
        assert_eq!(pt.query(vaddr + 0x321).unwrap().0, paddr + 0x321);

        // Its neighbours are not mapped by association.
        assert!(matches!(pt.query(vaddr + K), Err(PagingError::NotMapped)));
        assert!(matches!(pt.query(vaddr - K), Err(PagingError::NotMapped)));
    }

    /// The intermediate tables are allocated once and reused. If they were
    /// re-allocated per page, a page table would grow a frame per mapped page
    /// and the old tables would be unreachable -- a leak that only shows up as
    /// "the machine ran out of memory".
    #[test]
    fn the_intermediate_tables_are_built_once_and_then_shared() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x2100_0000_0000;

        let before = test_frames::live_frames();
        pt.map(Page::new_aligned(vaddr, PageSize::Size4K), 0x1000, rw())
            .unwrap();
        // P3, P2 and P1: three tables between the root and the leaf.
        assert_eq!(test_frames::live_frames() - before, 3);

        // Another page in the same 2 MiB region shares all three.
        pt.map(Page::new_aligned(vaddr + K, PageSize::Size4K), 0x2000, rw())
            .unwrap();
        assert_eq!(test_frames::live_frames() - before, 3);

        // A page 2 MiB away needs a new P1 only.
        pt.map(Page::new_aligned(vaddr + M, PageSize::Size4K), 0x3000, rw())
            .unwrap();
        assert_eq!(test_frames::live_frames() - before, 4);

        // And one 1 GiB away needs a P2 and a P1.
        pt.map(Page::new_aligned(vaddr + G, PageSize::Size4K), 0x4000, rw())
            .unwrap();
        assert_eq!(test_frames::live_frames() - before, 6);
    }

    /// Dropping an address space gives its frames back. A page table that
    /// leaked its own tables would burn memory on every `fork`.
    #[test]
    fn dropping_a_page_table_returns_every_frame_it_allocated() {
        test_frames::install();
        let before = test_frames::live_frames();
        {
            let mut pt = Pt4::new();
            for i in 0..4 {
                pt.map(
                    Page::new_aligned(0x2200_0000_0000 + i * G, PageSize::Size4K),
                    0x1000 * (i + 1),
                    rw(),
                )
                .unwrap();
            }
            assert!(test_frames::live_frames() > before);
        }
        assert_eq!(test_frames::live_frames(), before);
    }

    /// An exited process's tables go back at its teardown, not when it is
    /// reaped -- and only once the caller lets go of them, after its
    /// shootdown, so no CPU can still be walking into a recycled frame.
    #[test]
    fn the_user_tables_are_handed_back_and_freed_only_when_dropped() {
        test_frames::install();
        let before = test_frames::live_frames();
        let mut pt = Pt4::new();
        let with_root = test_frames::live_frames();
        for i in 0..4 {
            let va = 0x2200_0000_0000 + i * G;
            pt.map(
                Page::new_aligned(va, PageSize::Size4K),
                0x1000 * (i + 1),
                rw(),
            )
            .unwrap();
            pt.unmap_no_shootdown(va).unwrap();
        }
        let tables = pt.table_bytes() / PAGE_SIZE;
        assert!(tables > 0, "the mappings built no tables");
        assert_eq!(test_frames::live_frames(), with_root + tables);

        let taken = pt.take_user_tables();
        assert_eq!(taken.len(), tables, "every table of the user half");
        assert_eq!(
            pt.table_bytes(),
            0,
            "and the page table no longer counts them"
        );
        assert_eq!(
            test_frames::live_frames(),
            with_root + tables,
            "freed before the caller's shootdown"
        );
        drop(taken);
        assert_eq!(test_frames::live_frames(), with_root);
        assert!(pt.query(0x2200_0000_0000).is_err());
        // Usable again: a later mapping builds fresh tables.
        pt.map(Page::new_aligned(0x1000, PageSize::Size4K), 0x5000, rw())
            .unwrap();
        assert_eq!(pt.query(0x1000).unwrap().0, 0x5000);
        drop(pt);
        assert_eq!(test_frames::live_frames(), before);
    }

    /// The entries of a table of pages lead to no other table: handing the
    /// tables back reads the ones above it, and not the 512 of each.
    #[test]
    fn the_pages_are_not_read_to_hand_the_tables_back() {
        fn asked<L: PageTableLevel>(above: usize) {
            let mut pt = a_table::<L>();
            // Twenty tables of pages, all in one gigabyte.
            for i in 0..20 {
                let page = Page::new_aligned(0x10_0000_0000 + i * 2 * M, PageSize::Size4K);
                pt.map(page, 0x1000 * (i + 1), rw()).unwrap();
            }
            let tables = pt.table_bytes() / PAGE_SIZE;
            assert_eq!(tables, 20 + above);
            let before = ASKED.with(|n| n.get());
            assert_eq!(pt.take_user_tables().len(), tables);
            let asked = ASKED.with(|n| n.get()) - before;
            assert!(asked <= (above + 1) * ENTRY_COUNT, "{} entries", asked);
        }
        asked::<PageTableLevel4>(2);
        asked::<PageTableLevel3>(1);
    }

    /// The upper half belongs to the kernel, and a table the root merely points
    /// at (one this address space did not allocate) is not this one's to free.
    #[test]
    fn the_kernel_half_and_tables_it_does_not_own_are_left_alone() {
        test_frames::install();
        let mut pt = Pt4::new();
        let kernel_va = 0xffff_9000_0000_0000;
        pt.map(Page::new_aligned(kernel_va, PageSize::Size4K), 0x7000, rw())
            .unwrap();
        let kernel_tables = pt.table_bytes();
        assert!(pt.take_user_tables().is_empty());
        assert_eq!(pt.table_bytes(), kernel_tables);
        assert_eq!(pt.query(kernel_va).unwrap().0, 0x7000);
    }

    #[test]
    fn mapping_over_a_live_page_is_refused_and_leaves_it_alone() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x2300_0000_0000;
        pt.map(Page::new_aligned(vaddr, PageSize::Size4K), 0x1000, rw())
            .unwrap();
        assert!(matches!(
            pt.map(
                Page::new_aligned(vaddr, PageSize::Size4K),
                0x2000,
                MMUFlags::READ
            ),
            Err(PagingError::AlreadyMapped)
        ));
        assert_eq!(pt.query(vaddr).unwrap(), (0x1000, rw(), PageSize::Size4K));
    }

    /// `VmPTE` counts the tables below the root: none for an empty space,
    /// three for the first page of a four-level one (one each of P3, P2 and
    /// P1), one more for a page under another P2 entry, and none for a page
    /// beside the first.
    #[test]
    fn the_tables_below_the_root_are_what_vmpte_counts() {
        let mut pt = a_table::<PageTableLevel4>();
        assert_eq!(pt.table_bytes(), 0);
        let vaddr = 0x2400_0000_0000;
        pt.map(Page::new_aligned(vaddr, PageSize::Size4K), 0x1000, rw())
            .unwrap();
        assert_eq!(pt.table_bytes(), 3 * PAGE_SIZE);
        pt.map(
            Page::new_aligned(vaddr + 0x1000, PageSize::Size4K),
            0x2000,
            rw(),
        )
        .unwrap();
        assert_eq!(pt.table_bytes(), 3 * PAGE_SIZE);
        pt.map(
            Page::new_aligned(vaddr + 0x20_0000, PageSize::Size4K),
            0x3000,
            rw(),
        )
        .unwrap();
        assert_eq!(pt.table_bytes(), 4 * PAGE_SIZE);
    }

    /// `unmap` names the frame it released so the caller can free it, and the
    /// page stops resolving. The tables above it stay, which is what makes a
    /// re-fault cheap.
    #[test]
    fn unmapping_releases_the_frame_and_keeps_the_tables() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x2400_0000_0000;
        pt.map(Page::new_aligned(vaddr, PageSize::Size4K), 0x7000, rw())
            .unwrap();

        let after_map = test_frames::live_frames();
        assert_eq!(pt.unmap(vaddr).unwrap(), (0x7000, PageSize::Size4K));
        assert!(matches!(pt.query(vaddr), Err(PagingError::NotMapped)));
        assert_eq!(test_frames::live_frames(), after_map);

        // Unmapping it again finds nothing.
        assert!(matches!(pt.unmap(vaddr), Err(PagingError::NotMapped)));

        // And mapping it back needs no new table.
        pt.map(Page::new_aligned(vaddr, PageSize::Size4K), 0x8000, rw())
            .unwrap();
        assert_eq!(test_frames::live_frames(), after_map);
    }

    /// The phantom-PTE guard, which is the one that corrupted anonymous
    /// memory: `get_entry_mut` hands back a leaf whenever the tables above it
    /// exist, even after `unmap` cleared it. Without the `is_unused` check an
    /// `update` on that address stamps PRESENT|WRITABLE onto an entry whose
    /// address is zero, and the next store lands in physical frame 0 with no
    /// fault and no page ever committed.
    #[test]
    fn updating_an_unmapped_page_never_resurrects_it_onto_frame_zero() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x2500_0000_0000;
        pt.map(Page::new_aligned(vaddr, PageSize::Size4K), 0x9000, rw())
            .unwrap();
        pt.unmap(vaddr).unwrap();

        assert!(matches!(
            pt.update(vaddr, None, Some(MMUFlags::RXW)),
            Err(PagingError::NotMapped)
        ));
        assert!(matches!(pt.query(vaddr), Err(PagingError::NotMapped)));

        // The same for an address whose tables were never built at all, and
        // for one whose leaf was never touched.
        assert!(matches!(
            pt.update(vaddr + G, None, Some(MMUFlags::RXW)),
            Err(PagingError::NotMapped)
        ));
        assert!(matches!(
            pt.update(vaddr + K, None, Some(MMUFlags::RXW)),
            Err(PagingError::NotMapped)
        ));
    }

    /// Copy-on-write write-protects a live page and repoints it at the copy.
    #[test]
    fn update_can_change_the_flags_the_frame_or_both() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x2600_0000_0000;
        pt.map(Page::new_aligned(vaddr, PageSize::Size4K), 0x1_0000, rw())
            .unwrap();

        assert_eq!(
            pt.update(vaddr, None, Some(MMUFlags::READ)).unwrap(),
            PageSize::Size4K
        );
        assert_eq!(
            pt.query(vaddr).unwrap(),
            (0x1_0000, MMUFlags::READ, PageSize::Size4K)
        );

        pt.update(vaddr, Some(0x2_0000), None).unwrap();
        assert_eq!(
            pt.query(vaddr).unwrap(),
            (0x2_0000, MMUFlags::READ, PageSize::Size4K)
        );

        pt.update(vaddr, Some(0x3_0000), Some(rw())).unwrap();
        assert_eq!(pt.query(vaddr).unwrap(), (0x3_0000, rw(), PageSize::Size4K));
    }

    /// A run that crosses two leaf tables, with a hole and a 2 MiB page
    /// after it: the one walk per table answers what a `query` per page
    /// answers, and a flags run changes what an `update` per page changes,
    /// stopping at the first page it cannot.
    #[test]
    fn runs_over_leaf_tables_answer_and_change_what_single_pages_do() {
        let mut pt = a_table::<PageTableLevel4>();
        let two_m = PageSize::Size2M as usize;
        let base = 0x2a00_0000_0000 + two_m - 4 * crate::PAGE_SIZE;
        // 4 pages before the 2 MiB line, 4 after it, then a hole of one
        // page, then a huge page at the next 2 MiB line.
        for i in 0..8 {
            let va = base + i * crate::PAGE_SIZE;
            pt.map(
                Page::new_aligned(va, PageSize::Size4K),
                0x10_0000 + i * 0x1000,
                rw(),
            )
            .unwrap();
        }
        let huge = 0x2a00_0000_0000 + 2 * two_m;
        pt.map(Page::new_aligned(huge, PageSize::Size2M), 0x4000_0000, rw())
            .unwrap();
        let pages = (huge - base) / crate::PAGE_SIZE + 2;
        let mut each = Vec::new();
        pt.query_each(base, pages, &mut |a| {
            each.push(a);
            true
        });
        let single: Vec<_> = (0..pages)
            .map(|i| pt.query(base + i * crate::PAGE_SIZE))
            .collect();
        assert_eq!(each.len(), single.len());
        for (a, b) in each.iter().zip(&single) {
            assert_eq!(format!("{:?}", a), format!("{:?}", b));
        }
        let mut seen = 0;
        pt.query_each(base, pages, &mut |_| {
            seen += 1;
            seen < 3
        });
        assert_eq!(seen, 3, "the walk stops where the caller says");

        pt.update_flags_each(base, 8, MMUFlags::READ).unwrap();
        for i in 0..8 {
            let (pa, flags, size) = pt.query(base + i * crate::PAGE_SIZE).unwrap();
            assert_eq!(
                (pa, flags, size),
                (0x10_0000 + i * 0x1000, MMUFlags::READ, PageSize::Size4K)
            );
        }
        assert!(matches!(
            pt.update_flags_each(base, 9, rw()),
            Err(PagingError::NotMapped)
        ));
        assert_eq!(
            pt.query(base).unwrap().1,
            rw(),
            "the pages before the hole changed"
        );
        assert!(pt.query(base + 8 * crate::PAGE_SIZE).is_err());
    }

    /// PROT_NONE is a mapping with no access, not the absence of a mapping.
    /// It must stay claimed, so the next `map` over it is still refused.
    #[test]
    fn a_page_with_no_access_is_still_a_mapping() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x2700_0000_0000;
        pt.map(
            Page::new_aligned(vaddr, PageSize::Size4K),
            0x1000,
            MMUFlags::empty(),
        )
        .unwrap();
        assert!(matches!(
            pt.map(Page::new_aligned(vaddr, PageSize::Size4K), 0x2000, rw()),
            Err(PagingError::AlreadyMapped)
        ));
        assert_eq!(pt.unmap(vaddr).unwrap().0, 0x1000);
    }

    /// `is_present` answers "would a read fault", which is not "is something
    /// mapped": a page with no access is in the table and still faults.
    #[test]
    fn only_a_page_the_cpu_can_read_is_present() {
        let mut pt = a_table::<PageTableLevel4>();
        let small = 0x2a00_0000_0000;
        let none = small + K;
        let huge = 0x2a00_4000_0000;
        pt.map(Page::new_aligned(small, PageSize::Size4K), 0x1000, rw())
            .unwrap();
        pt.map(
            Page::new_aligned(none, PageSize::Size4K),
            0x2000,
            MMUFlags::empty(),
        )
        .unwrap();
        pt.map(Page::new_aligned(huge, PageSize::Size2M), 4 * M, rw())
            .unwrap();

        assert!(pt.is_present(small) && pt.is_present(small + K - 8));
        assert!(pt.is_present(huge + M - 8));
        assert!(!pt.is_present(huge + M), "the next 2 MiB is not mapped");
        assert!(pt.query(none).is_ok(), "the no-access page is mapped");
        assert!(!pt.is_present(none), "and a read of it still faults");
        // Under a table that exists, and under no table at all.
        assert!(!pt.is_present(small + 2 * K));
        assert!(!pt.is_present(0x2b00_0000_0000));

        pt.unmap(small).unwrap();
        assert!(!pt.is_present(small));
        pt.unmap(none).unwrap();
        pt.unmap(huge).unwrap();
    }

    // ── huge pages ─────────────────────────────────────────────────────────

    #[test]
    fn a_2m_mapping_stops_at_the_p2_and_a_1g_mapping_at_the_p3() {
        let mut pt = a_table::<PageTableLevel4>();

        let two_meg = 0x2800_0000_0000;
        let before = test_frames::live_frames();
        pt.map(Page::new_aligned(two_meg, PageSize::Size2M), 4 * M, rw())
            .unwrap();
        // P3 and P2 only: a huge leaf has no page table under it.
        assert_eq!(test_frames::live_frames() - before, 2);
        assert_eq!(
            pt.query(two_meg + 0x1234).unwrap(),
            (4 * M + 0x1234, rw(), PageSize::Size2M)
        );

        let one_gig = 0x2900_0000_0000;
        let before = test_frames::live_frames();
        pt.map(Page::new_aligned(one_gig, PageSize::Size1G), 8 * G, rw())
            .unwrap();
        // The P3 alone.
        assert_eq!(test_frames::live_frames() - before, 1);
        assert_eq!(
            pt.query(one_gig + M + 0x30).unwrap(),
            (8 * G + M + 0x30, rw(), PageSize::Size1G)
        );

        assert_eq!(pt.unmap(two_meg).unwrap(), (4 * M, PageSize::Size2M));
        assert_eq!(pt.unmap(one_gig).unwrap(), (8 * G, PageSize::Size1G));
    }

    /// A huge page can only describe a frame aligned to its own size -- the
    /// low bits of the entry are not address bits at all. `map` aligns the
    /// physical address down for the caller; the mapping then covers a
    /// different range than a naive reader of the arguments would think, so
    /// it has to be the range `query` reports.
    #[test]
    fn a_huge_mapping_aligns_its_frame_down_to_its_own_size() {
        let mut pt = a_table::<PageTableLevel4>();

        let vaddr = 0x3700_0000_0000;
        pt.map(
            Page::new_aligned(vaddr, PageSize::Size2M),
            6 * M + 5 * K,
            rw(),
        )
        .unwrap();
        assert_eq!(pt.query(vaddr).unwrap().0, 6 * M);
        assert_eq!(pt.unmap(vaddr).unwrap(), (6 * M, PageSize::Size2M));

        let gig = 0x3800_0000_0000;
        pt.map(
            Page::new_aligned(gig, PageSize::Size1G),
            2 * G + 7 * M,
            rw(),
        )
        .unwrap();
        assert_eq!(pt.query(gig).unwrap().0, 2 * G);

        // A 4 KiB page is already as fine as the grid goes, so its frame is
        // only rounded to a page.
        let small = 0x3900_0000_0000;
        pt.map(
            Page::new_aligned(small, PageSize::Size4K),
            0x1234_5678,
            rw(),
        )
        .unwrap();
        assert_eq!(pt.query(small).unwrap().0, 0x1234_5000);
    }

    /// The hole this batch closes. A huge leaf is a mapped frame; walking
    /// into it reads 512 words of somebody's data as page-table entries and
    /// then writes one of them. The check that was supposed to stop it was a
    /// `debug_assert!`, which a release kernel does not compile.
    #[test]
    fn mapping_a_small_page_inside_a_huge_one_never_walks_into_the_data() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x2a00_0000_0000;
        let frames = a_zeroed_2m_frame();

        // A 2 MiB mapping whose frame we can inspect afterwards. The walker
        // only ever reaches it by mistake, so any change to it is the bug.
        pt.map(
            Page::new_aligned(vaddr, PageSize::Size2M),
            frames[0].paddr(),
            rw(),
        )
        .unwrap();

        for offset in [0, K, M - K] {
            let result = pt.map(
                Page::new_aligned(vaddr + offset, PageSize::Size4K),
                0x4000,
                rw(),
            );
            // The frame first: a walker that descended into it has already
            // written a page-table entry over somebody's data, which is the
            // damage, whatever it went on to return.
            assert!(
                is_still_zero(&frames[0]),
                "a 4 KiB map at +{:#x} wrote a page-table entry into the frame the 2 MiB page maps",
                offset
            );
            assert!(
                matches!(result, Err(PagingError::AlreadyMapped)),
                "a 4 KiB map at +{:#x} inside a 2 MiB page was not refused",
                offset
            );
        }

        // The same one level up: a 2 MiB and a 4 KiB map inside a live 1 GiB
        // page. Nothing to paint here -- a 1 GiB-aligned frame does not fit
        // in the mock physical memory -- but the refusal is the same one.
        let gig = 0x2b00_0000_0000;
        pt.map(Page::new_aligned(gig, PageSize::Size1G), 0, rw())
            .unwrap();
        assert!(matches!(
            pt.map(
                Page::new_aligned(gig + 2 * M, PageSize::Size2M),
                0x4000,
                rw()
            ),
            Err(PagingError::AlreadyMapped)
        ));
        assert!(matches!(
            pt.map(Page::new_aligned(gig + K, PageSize::Size4K), 0x4000, rw()),
            Err(PagingError::AlreadyMapped)
        ));

        // The huge mappings are untouched by the refusals.
        assert_eq!(pt.query(vaddr).unwrap().2, PageSize::Size2M);
        assert_eq!(pt.query(gig).unwrap().2, PageSize::Size1G);
    }

    /// A PROT_NONE huge page is not present, so the leaf check has to come
    /// first or the walker reports "nothing mapped here" for a frame that is.
    #[test]
    fn a_huge_page_with_no_access_is_still_in_the_way() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x2c00_0000_0000;
        let frames = a_zeroed_2m_frame();
        pt.map(
            Page::new_aligned(vaddr, PageSize::Size2M),
            frames[0].paddr(),
            MMUFlags::empty(),
        )
        .unwrap();
        let result = pt.map(Page::new_aligned(vaddr, PageSize::Size4K), 0x4000, rw());
        assert!(is_still_zero(&frames[0]), "the walker wrote into the frame");
        assert!(matches!(result, Err(PagingError::AlreadyMapped)));
    }

    // ── splitting ──────────────────────────────────────────────────────────

    /// `split_huge_page` is how `stack_guard` takes one page away from a
    /// region the kernel mapped huge. The replacement has to describe exactly
    /// the same memory with exactly the same permissions, or the split itself
    /// changes what the kernel can reach.
    #[test]
    fn splitting_a_2m_page_describes_the_same_memory_in_4k_entries() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x2d00_0000_0000;
        let base = 16 * M;
        let flags = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
        pt.map(Page::new_aligned(vaddr, PageSize::Size2M), base, flags)
            .unwrap();

        let mut frames = vec![];
        pt.split_huge_page(vaddr + 3 * K, || {
            let f = PhysFrame::new_zero()?;
            let paddr = f.paddr();
            frames.push(f);
            Some(paddr)
        })
        .unwrap();
        assert_eq!(frames.len(), 1, "one table for one level");

        for i in [0usize, 1, 3, 255, 511] {
            assert_eq!(
                pt.query(vaddr + i * K + 0x11).unwrap(),
                (base + i * K + 0x11, flags, PageSize::Size4K),
                "page {} of the split",
                i
            );
        }
        // The children are ordinary pages, not huge leaves. The page-size
        // bit means something different at every level -- in a P1 entry x86
        // uses bit 7 for the PAT, not for PS -- so a child that inherited
        // "huge" would come out of the split with a different cache policy
        // than the page it replaced.
        for i in [0usize, 3, 511] {
            let (entry, size) = pt.get_entry_mut(vaddr + i * K).unwrap();
            assert_eq!(size, PageSize::Size4K);
            assert!(!entry.is_leaf(), "child {} still marked huge", i);
        }
        // Nothing outside the split page moved.
        assert!(matches!(pt.query(vaddr + M), Err(PagingError::NotMapped)));

        // And now a 4 KiB page of it can be taken away on its own -- which is
        // the entire point.
        assert_eq!(
            pt.unmap(vaddr + 3 * K).unwrap(),
            (base + 3 * K, PageSize::Size4K)
        );
        assert_eq!(pt.query(vaddr).unwrap().0, base);
    }

    #[test]
    fn splitting_a_1g_page_walks_it_down_two_levels_and_leaves_the_rest_huge() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x2e00_0000_0000;
        let base = 4 * G;
        pt.map(Page::new_aligned(vaddr, PageSize::Size1G), base, rw())
            .unwrap();

        let mut frames = vec![];
        pt.split_huge_page(vaddr, || {
            let f = PhysFrame::new_zero()?;
            let paddr = f.paddr();
            frames.push(f);
            Some(paddr)
        })
        .unwrap();
        assert_eq!(frames.len(), 2, "a P2 and a P1");

        // The address asked for is now a 4 KiB page ...
        assert_eq!(pt.query(vaddr).unwrap(), (base, rw(), PageSize::Size4K));
        // ... its own 2 MiB neighbourhood is 4 KiB pages ...
        assert_eq!(
            pt.query(vaddr + 511 * K).unwrap(),
            (base + 511 * K, rw(), PageSize::Size4K)
        );
        // ... and the remaining 511 halves of the gigabyte are still 2 MiB
        // leaves, pointing where they always did.
        assert_eq!(
            pt.query(vaddr + 5 * M + 0x40).unwrap(),
            (base + 5 * M + 0x40, rw(), PageSize::Size2M)
        );
        assert_eq!(
            pt.query(vaddr + G - M).unwrap(),
            (base + G - M, rw(), PageSize::Size2M)
        );
    }

    /// Running out of frames mid-split must leave the mapping exactly as it
    /// was: `stack_guard` runs with the scheduler's lock held and cannot
    /// recover from a half-split kernel mapping.
    #[test]
    fn a_split_that_cannot_allocate_leaves_the_huge_page_untouched() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x2f00_0000_0000;
        let base = 32 * M;
        pt.map(Page::new_aligned(vaddr, PageSize::Size2M), base, rw())
            .unwrap();

        assert!(matches!(
            pt.split_huge_page(vaddr, || None),
            Err(PagingError::NoMemory)
        ));
        assert_eq!(pt.query(vaddr).unwrap(), (base, rw(), PageSize::Size2M));

        // The second level failing is the same story: the 1 GiB leaf is gone
        // but the 2 MiB ones that replaced it describe the same gigabyte.
        let gig = 0x3000_0000_0000;
        pt.map(Page::new_aligned(gig, PageSize::Size1G), 8 * G, rw())
            .unwrap();
        let mut frames = vec![];
        let mut budget = 1;
        assert!(matches!(
            pt.split_huge_page(gig, || {
                if budget == 0 {
                    return None;
                }
                budget -= 1;
                let f = PhysFrame::new_zero()?;
                let paddr = f.paddr();
                frames.push(f);
                Some(paddr)
            }),
            Err(PagingError::NoMemory)
        ));
        assert_eq!(
            pt.query(gig + 3 * M + 8).unwrap(),
            (8 * G + 3 * M + 8, rw(), PageSize::Size2M)
        );
    }

    #[test]
    fn splitting_what_is_already_a_small_page_or_nothing_at_all() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x3100_0000_0000;
        pt.map(Page::new_aligned(vaddr, PageSize::Size4K), 0x5000, rw())
            .unwrap();
        // Already 4 KiB: nothing to do, and no frame is consumed saying so.
        pt.split_huge_page(vaddr, || panic!("must not allocate"))
            .unwrap();
        assert_eq!(pt.query(vaddr).unwrap().2, PageSize::Size4K);

        // A hole inside a built-out table is "already split" as well.
        pt.split_huge_page(vaddr + K, || panic!("must not allocate"))
            .unwrap();

        // An address with no tables above it at all has nothing to split.
        assert!(matches!(
            pt.split_huge_page(vaddr + G, || panic!("must not allocate")),
            Err(PagingError::NotMapped)
        ));
    }

    // ── the three-level tree ───────────────────────────────────────────────

    /// Sv39's root IS the P3, so the walker must not look for a P4 above it.
    /// Reading one would walk off the root table into whatever follows it in
    /// physical memory.
    #[test]
    fn a_three_level_tree_maps_its_gigabytes_in_the_root_table() {
        let mut pt = a_table::<PageTableLevel3>();
        let vaddr = 0x20_0000_0000 + 3 * G; // inside Sv39's 512 GiB

        let before = test_frames::live_frames();
        pt.map(Page::new_aligned(vaddr, PageSize::Size1G), 12 * G, rw())
            .unwrap();
        // The root already exists, so a 1 GiB page costs nothing.
        assert_eq!(test_frames::live_frames(), before);
        assert_eq!(
            pt.query(vaddr + 0x777).unwrap(),
            (12 * G + 0x777, rw(), PageSize::Size1G)
        );

        // And a 4 KiB page needs a P2 and a P1, one fewer than on a 4-level
        // tree.
        let small = 0x20_0000_0000 + 9 * G;
        let before = test_frames::live_frames();
        pt.map(Page::new_aligned(small, PageSize::Size4K), 0x6000, rw())
            .unwrap();
        assert_eq!(test_frames::live_frames() - before, 2);
        assert_eq!(pt.query(small).unwrap(), (0x6000, rw(), PageSize::Size4K));
    }

    /// The walker labels levels from the top of a 4-level tree, because that
    /// is how it turns an index into an address. A 3-level root starts one
    /// level down; from the root it named every entry 512 GiB apart.
    #[test]
    fn walking_a_tree_names_the_address_each_entry_covers() {
        use alloc::vec::Vec;
        use core::cell::RefCell;

        fn seen<L: PageTableLevel>(pt: &PageTableImpl<L, TestPTE>) -> Vec<(usize, usize)> {
            let out = RefCell::new(Vec::new());
            pt.walk(
                table_of(pt.table_phys()),
                PageTableImpl::<L, TestPTE>::root_walk_level(),
                0,
                usize::MAX,
                &|level: usize, _idx: usize, vaddr: usize, entry: &TestPTE| {
                    if entry.is_leaf() {
                        out.borrow_mut().push((level, vaddr));
                    }
                },
            );
            out.into_inner()
        }

        let mut four = a_table::<PageTableLevel4>();
        four.map(Page::new_aligned(5 * G, PageSize::Size1G), 0, rw())
            .unwrap();
        four.map(Page::new_aligned(7 * G + 4 * M, PageSize::Size2M), 0, rw())
            .unwrap();
        assert_eq!(seen(&four), vec![(1, 5 * G), (2, 7 * G + 4 * M)]);

        let mut three = a_table::<PageTableLevel3>();
        three
            .map(Page::new_aligned(5 * G, PageSize::Size1G), 0, rw())
            .unwrap();
        three
            .map(Page::new_aligned(7 * G + 4 * M, PageSize::Size2M), 0, rw())
            .unwrap();
        assert_eq!(seen(&three), vec![(1, 5 * G), (2, 7 * G + 4 * M)]);

        // The LAST entry of the root table, which is where the kernel half
        // lives: the top of the address space is index 511 of the top table.
        // A table slice one entry short does not fail -- it simply never
        // names that entry, so a dump of a kernel page table shows no kernel
        // at all, and a walk that frees what it finds would walk past it.
        let mut top = a_table::<PageTableLevel4>();
        let last4 = 511usize << 39;
        top.map(Page::new_aligned(last4, PageSize::Size1G), 0, rw())
            .unwrap();
        assert_eq!(seen(&top), vec![(1, last4)], "the P4's last entry");

        // Same for the 3-level tree, whose root IS the P3 and whose last
        // entry is the last gigabyte of the address space.
        let mut top3 = a_table::<PageTableLevel3>();
        let last3 = 511usize << 30;
        top3.map(Page::new_aligned(last3, PageSize::Size1G), 0, rw())
            .unwrap();
        assert_eq!(seen(&top3), vec![(1, last3)], "the P3's last entry");
    }

    /// The walk stops at the last level, and a 4 KiB entry is the last level.
    ///
    /// A 4 KiB entry maps a frame, and on x86_64 it carries no page-size bit
    /// to say so -- `is_leaf()` is false for it, because that bit means
    /// something else at this level. One level too many and the dump walks
    /// INTO the process's own data, reads 512 words of it as page-table
    /// entries, and names addresses that exist nowhere. The frame below holds
    /// what that looks like: words that read as present entries.
    #[test]
    fn the_walk_stops_at_the_last_level() {
        use core::cell::RefCell;

        let mut pt = a_table::<PageTableLevel4>();
        let frames = PhysFrame::new_contiguous(1, 12);
        assert!(!frames.is_empty(), "no frame");
        let data = frames[0].paddr();
        // SAFETY: the frame is this test's own, reserved just above.
        let words = unsafe {
            slice::from_raw_parts_mut(crate::mem::phys_to_virt(data) as *mut u64, PAGE_SIZE / 8)
        };
        for w in words.iter_mut() {
            *w = PRESENT | 0x1000;
        }

        let vaddr = 0x3600_0000_0000;
        pt.map(Page::new_aligned(vaddr, PageSize::Size4K), data, rw())
            .unwrap();

        let deepest = RefCell::new(0usize);
        pt.walk(
            table_of(pt.table_phys()),
            Pt4::root_walk_level(),
            0,
            usize::MAX,
            &|level: usize, _i: usize, _v: usize, _e: &TestPTE| {
                let mut d = deepest.borrow_mut();
                *d = (*d).max(level);
            },
        );
        assert_eq!(
            deepest.into_inner(),
            3,
            "el recorrido ha bajado por debajo del ultimo nivel"
        );
    }

    /// `dump`'s limit is a limit: the entry that reaches it is the last one
    /// named, not the first one over it.
    ///
    /// It is what keeps a panic-time dump of a full address space from
    /// filling the console with the one thing that was worth reading pushed
    /// off the top.
    #[test]
    fn the_walk_names_as_many_entries_as_it_was_allowed_and_no_more() {
        use core::cell::RefCell;

        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x3700_0000_0000;
        for i in 0..3 {
            pt.map(
                Page::new_aligned(vaddr + i * K, PageSize::Size4K),
                0x1000 * (i + 1),
                rw(),
            )
            .unwrap();
        }

        let count = |limit: usize| {
            let n = RefCell::new(0usize);
            pt.walk(
                table_of(pt.table_phys()),
                Pt4::root_walk_level(),
                0,
                limit,
                &|_l: usize, _i: usize, _v: usize, _e: &TestPTE| {
                    *n.borrow_mut() += 1;
                },
            );
            n.into_inner()
        };

        // One entry at each of the three upper levels, then the leaves.
        assert_eq!(count(usize::MAX), 3 + 3);
        assert_eq!(count(2), 3 + 2);
        assert_eq!(count(1), 3 + 1);
    }

    // ── the gather window ──────────────────────────────────────────────────

    /// `fork` write-protects every mapping one at a time and pays for one
    /// shootdown at the end instead of two per mapping. Losing the debt is
    /// silent corruption: another CPU keeps writing through a stale writable
    /// entry onto a frame the child now shares.
    #[test]
    fn a_gather_window_owes_exactly_one_shootdown_when_it_closes() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x3200_0000_0000;
        for i in 0..4 {
            pt.map(
                Page::new_aligned(vaddr + i * K, PageSize::Size4K),
                0x1000 * (i + 1),
                rw(),
            )
            .unwrap();
        }

        // Outside a window nothing is owed: the operation shot down as it went.
        pt.unmap_no_shootdown(vaddr).unwrap();
        assert!(!pt.set_gather(true));
        assert!(!pt.set_gather(false), "a debt from before the window");

        // Inside one, an unmap and an update each leave a debt, and closing
        // reports it once.
        assert!(!pt.set_gather(true));
        pt.unmap_no_shootdown(vaddr + K).unwrap();
        pt.update_no_shootdown(vaddr + 2 * K, None, Some(MMUFlags::READ))
            .unwrap();
        assert!(pt.set_gather(false));
        // And the debt is cleared by being reported.
        assert!(!pt.set_gather(true));
        assert!(!pt.set_gather(false));

        // Write-protecting a page is the `fork` case, and it owes a shootdown
        // on its own: another CPU can still write through a stale writable
        // entry onto a frame the child now shares.
        assert!(!pt.set_gather(true));
        pt.update_no_shootdown(vaddr + 3 * K, None, Some(MMUFlags::READ))
            .unwrap();
        assert!(pt.set_gather(false));
    }

    /// `update` rewrites an entry's flags in place, and a huge leaf carries
    /// how big it is in the same word as those flags -- the PS bit on x86,
    /// the absent NON_BLOCK on AArch64. Writing them back as though the entry
    /// were a 4 KiB one drops that, and the next walk reads the leaf as a
    /// pointer to the next table: straight into the megabytes of data it
    /// maps. `mprotect` over a huge mapping is exactly this call.
    #[test]
    fn updating_a_huge_page_leaves_it_huge() {
        for (size, vaddr) in [
            (PageSize::Size2M, 0x3600_0000_0000usize),
            (PageSize::Size1G, 0x3640_0000_0000usize),
        ] {
            let mut pt = a_table::<PageTableLevel4>();
            let paddr = 0x4000_0000;
            pt.map(Page::new_aligned(vaddr, size), paddr, rw()).unwrap();
            assert_eq!(
                pt.update(vaddr, None, Some(MMUFlags::READ)).unwrap(),
                size,
                "{:?}: update reported another size",
                size
            );

            let (found, flags, back) = pt.query(vaddr).unwrap();
            assert_eq!(back, size, "{:?} stopped being huge", size);
            assert_eq!(found, paddr, "{:?} moved", size);
            assert_eq!(flags, MMUFlags::READ, "{:?} kept the old flags", size);
            // And it is still in the way of a small mapping inside it, which
            // is the thing a leaf that forgot its size stops being.
            assert!(
                matches!(
                    pt.map(Page::new_aligned(vaddr + K, PageSize::Size4K), 0x9000, rw()),
                    Err(PagingError::AlreadyMapped)
                ),
                "{:?} let a 4 KiB page in on top of it",
                size
            );
        }
    }

    /// Closing a window that was never opened has to be harmless, and
    /// `set_gather` saturates rather than wrapping for exactly that reason: a
    /// depth that goes to `usize::MAX` instead of staying at zero can never
    /// come back down, and the table then skips every local flush and
    /// swallows every shootdown for the rest of its life.
    #[test]
    fn a_close_without_an_open_leaves_the_window_shut() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x3700_0000_0000;
        pt.map(Page::new_aligned(vaddr, PageSize::Size4K), 0x1000, rw())
            .unwrap();

        assert!(!pt.set_gather(false), "a debt out of nowhere");
        assert!(!pt.set_gather(false));

        // And the next real window still opens, records and pays.
        assert!(!pt.set_gather(true));
        pt.unmap_no_shootdown(vaddr).unwrap();
        assert!(pt.set_gather(false), "the table is stuck inside a window");
    }

    /// Nested windows: an inner close must not end a window an outer caller
    /// still needs, or the shootdown happens while the outer one is still
    /// write-protecting pages.
    #[test]
    fn only_the_outermost_close_of_a_nested_window_reports_the_debt() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x3300_0000_0000;
        pt.map(Page::new_aligned(vaddr, PageSize::Size4K), 0x1000, rw())
            .unwrap();

        assert!(!pt.set_gather(true));
        assert!(!pt.set_gather(true));
        pt.unmap_no_shootdown(vaddr).unwrap();
        assert!(!pt.set_gather(false), "the outer window is still open");
        assert!(pt.set_gather(false));
    }

    /// The debt is recorded before the lookup, on purpose: an entry that
    /// turns out to be absent owes nothing, but one extra flush costs an IPI
    /// and a missed one costs silent corruption.
    #[test]
    fn a_window_that_unmapped_nothing_still_pays_once() {
        let mut pt = a_table::<PageTableLevel4>();
        assert!(!pt.set_gather(true));
        assert!(matches!(
            pt.unmap_no_shootdown(0x3400_0000_0000),
            Err(PagingError::NotMapped)
        ));
        assert!(pt.set_gather(false));
    }

    // ── the range helpers, over a real tree ────────────────────────────────

    /// `map_cont` picks a page size per step; `common::vm` tests that choice
    /// against a table that only records it. Here the same range goes into
    /// the real walker, so the sizes it chose have to be sizes the tree can
    /// actually hold.
    #[test]
    fn a_huge_range_lands_as_the_pages_map_cont_chose() {
        let mut pt = a_table::<PageTableLevel4>();
        // 1 GiB-aligned, and long enough for a gigabyte, a couple of 2 MiB
        // pages and a 4 KiB tail.
        let vaddr = 0x3500_0000_0000;
        let len = G + 2 * M + 3 * K;
        pt.map_cont(vaddr, len, vaddr, MMUFlags::HUGE_PAGE | MMUFlags::READ)
            .unwrap();

        assert_eq!(pt.query(vaddr).unwrap().2, PageSize::Size1G);
        assert_eq!(pt.query(vaddr + G).unwrap().2, PageSize::Size2M);
        assert_eq!(pt.query(vaddr + G + M).unwrap().2, PageSize::Size2M);
        assert_eq!(pt.query(vaddr + G + 2 * M).unwrap().2, PageSize::Size4K);
        assert_eq!(pt.query(vaddr + len - K).unwrap().2, PageSize::Size4K);
        assert!(matches!(pt.query(vaddr + len), Err(PagingError::NotMapped)));
        // Identity mapped, so every address answers for itself.
        assert_eq!(
            pt.query(vaddr + G + M + 0x99).unwrap().0,
            vaddr + G + M + 0x99
        );

        pt.unmap_cont(vaddr, len).unwrap();
        for probe in [0, G, G + M, G + 2 * M, len - K] {
            assert!(
                matches!(pt.query(vaddr + probe), Err(PagingError::NotMapped)),
                "+{:#x} survived unmap_cont",
                probe
            );
        }
    }

    // ── skipping the holes at the level they are missing from ─────────────
    //
    // `unmapped_span` is what keeps a range walk over never-touched address
    // space off the 4 KiB grid. Every answer it gives must be a distance that
    // lands exactly on the end of the absent entry's coverage: too long steps
    // over something that IS mapped, too short is only slow.

    /// Nothing mapped at all: the top-level entry is absent, so the span is
    /// the rest of the 512 GiB block -- and from a block-aligned address, the
    /// whole of it.
    #[test]
    fn an_empty_table_skips_a_whole_top_level_entry() {
        const P4: usize = 1 << (12 + 27);
        let pt = a_table::<PageTableLevel4>();
        assert_eq!(pt.unmapped_span(0), P4);
        assert_eq!(pt.unmapped_span(3 * P4), P4);
        // Mid-entry: to the END of that entry, never past it.
        assert_eq!(pt.unmapped_span(3 * P4 + 4 * G), P4 - 4 * G);
    }

    /// With one page mapped, the tables above it exist, so a neighbouring
    /// address is absent at a LOWER level and skips less.
    #[test]
    fn a_mapped_page_shortens_the_skip_around_it() {
        const P3: usize = 1 << (12 + 18);
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x3600_0000_0000;
        pt.map(Page::new_aligned(vaddr, PageSize::Size4K), 0x1000, rw())
            .unwrap();
        // The page's own 2 MiB block has a leaf table: the empty entries after
        // the page are skipped up to the table's end, the page itself is one.
        assert_eq!(pt.unmapped_span(vaddr), K);
        assert_eq!(pt.unmapped_span(vaddr + K), 16 * K);
        assert_eq!(pt.unmapped_span(vaddr + M - 3 * K), 3 * K);
        // The next 2 MiB block has no leaf table: skip to its end.
        assert_eq!(pt.unmapped_span(vaddr + M), M);
        assert_eq!(pt.unmapped_span(vaddr + M + K), M - K);
        // The next 1 GiB block has no level-2 table: skip to ITS end.
        assert_eq!(pt.unmapped_span(vaddr + G), G);
        // A whole different 512 GiB block is still absent at the top.
        assert_eq!(pt.unmapped_span(vaddr + P3 * 512), 1 << (12 + 27));
        // A second page in the same leaf table: the skip stops AT it.
        pt.map(
            Page::new_aligned(vaddr + 4 * K, PageSize::Size4K),
            0x2000,
            rw(),
        )
        .unwrap();
        assert_eq!(pt.unmapped_span(vaddr + K), 3 * K);
        assert_eq!(pt.unmapped_span(vaddr + 4 * K), K);
        assert_eq!(pt.unmapped_span(vaddr + 5 * K), 16 * K);
    }

    /// The span is only an optimisation, so the range walk must come out the
    /// same: a 16 GiB unmap with one page in it removes that page and leaves
    /// the walk on the grid.
    #[test]
    fn unmapping_a_huge_mostly_empty_range_still_removes_what_is_in_it() {
        let mut pt = a_table::<PageTableLevel4>();
        let base = 0x3600_0000_0000;
        let page = base + 9 * G + 7 * M + 3 * K;
        pt.map(Page::new_aligned(page, PageSize::Size4K), 0x5000, rw())
            .unwrap();
        pt.unmap_cont(base, 16 * G).unwrap();
        assert!(matches!(pt.query(page), Err(PagingError::NotMapped)));
    }

    /// `unmap_cont` walks the range in whatever page size it finds, so a hole
    /// in the middle must not stop it or shift it off the page grid.
    #[test]
    fn unmapping_a_range_steps_over_the_holes_in_it() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x3600_0000_0000;
        for i in [0usize, 1, 5, 6] {
            pt.map(
                Page::new_aligned(vaddr + i * K, PageSize::Size4K),
                0x1000 * (i + 1),
                rw(),
            )
            .unwrap();
        }
        pt.unmap_cont(vaddr, 8 * K).unwrap();
        for i in 0..8 {
            assert!(matches!(
                pt.query(vaddr + i * K),
                Err(PagingError::NotMapped)
            ));
        }
    }

    // ── the dirty depth that bounds the scheduler's stack poison ───────────
    //
    // `Executor::new` poisons the usable region of every coroutine stack it
    // builds, 2 MiB of stores, because a frame left there by the previous
    // occupant of a recycled block is the one stack content
    // `classify_parked_frame` accepts as resumable. This is what lets it
    // poison only the pages that were written: an answer that is too small is
    // that frame surviving, so every test below is about the direction of the
    // error.

    /// Map `pages` 4 KiB pages from `base` and hand back the table.
    fn a_mapped_run<L: PageTableLevel>(base: usize, pages: usize) -> PageTableImpl<L, TestPTE> {
        let mut pt = a_table::<L>();
        for i in 0..pages {
            pt.map(
                Page::new_aligned(base + i * K, PageSize::Size4K),
                0x1000_0000 + i * K,
                rw(),
            )
            .unwrap();
        }
        pt
    }

    /// Set raw bits on the entry for `vaddr`, the way the CPU would.
    fn set_bits<L: PageTableLevel>(pt: &PageTableImpl<L, TestPTE>, vaddr: usize, bits: u64) {
        let (entry, size) = pt.get_entry_mut(vaddr).unwrap();
        assert_eq!(size, PageSize::Size4K, "a 4 KiB entry, like the real one");
        entry.0 |= bits;
    }

    const REGION: usize = 0x2e00_0000_0000;

    #[test]
    fn a_region_nobody_wrote_needs_no_poison() {
        let pt = a_mapped_run::<PageTableLevel4>(REGION, 8);
        assert_eq!(pt.dirty_depth_from_top(REGION, 8 * K), Some(0));
    }

    /// The test that separates the right answer from the one that is right by
    /// the same amount in the wrong direction. A stack grows DOWN from the top
    /// of its region, so the answer is counted down from the top: a write at
    /// offset `2 * K` of an eight-page region means six pages have to be
    /// poisoned, not two.
    #[test]
    fn the_depth_is_counted_down_from_the_top() {
        let pt = a_mapped_run::<PageTableLevel4>(REGION, 8);
        set_bits(&pt, REGION + 2 * K, D);
        assert_eq!(pt.dirty_depth_from_top(REGION, 8 * K), Some(6 * K));

        // Only the topmost page written is the cheapest real answer, and the
        // one a bound that measured from the bottom would report as 8 pages.
        let pt = a_mapped_run::<PageTableLevel4>(REGION, 8);
        set_bits(&pt, REGION + 7 * K, D);
        assert_eq!(pt.dirty_depth_from_top(REGION, 8 * K), Some(K));

        // And the bottom page written is the whole region.
        let pt = a_mapped_run::<PageTableLevel4>(REGION, 8);
        set_bits(&pt, REGION, D);
        assert_eq!(pt.dirty_depth_from_top(REGION, 8 * K), Some(8 * K));
    }

    /// Forgetting the writes of a region makes it read clean, and only the
    /// pages that were written count.
    #[test]
    fn a_region_whose_writes_are_forgotten_reads_clean() {
        let mut pt = a_mapped_run::<PageTableLevel4>(REGION, 8);
        for off in [0usize, 3, 7] {
            set_bits(&pt, REGION + off * K, D);
        }
        assert_eq!(pt.dirty_depth_from_top(REGION, 8 * K), Some(8 * K));
        assert_eq!(pt.clear_dirty_range(REGION, 8 * K), 3);
        assert_eq!(pt.dirty_depth_from_top(REGION, 8 * K), Some(0));
        assert_eq!(pt.clear_dirty_range(REGION, 8 * K), 0, "nothing left");
        // A write after it is seen again.
        set_bits(&pt, REGION + 6 * K, D);
        assert_eq!(pt.dirty_depth_from_top(REGION, 8 * K), Some(2 * K));
    }

    /// The undo of forgetting puts the writes back on every page, the ones
    /// that never had them included: more than was there is the safe answer.
    #[test]
    fn writes_put_back_read_written_again() {
        let mut pt = a_mapped_run::<PageTableLevel4>(REGION, 8);
        set_bits(&pt, REGION + 6 * K, D);
        assert_eq!(pt.clear_dirty_range(REGION, 8 * K), 1);
        assert_eq!(pt.dirty_depth_from_top(REGION, 8 * K), Some(0));
        pt.mark_dirty_range(REGION, 8 * K);
        assert_eq!(pt.dirty_depth_from_top(REGION, 8 * K), Some(8 * K));
        assert_eq!(pt.clear_dirty_range(REGION, 8 * K), 8, "every page");
    }

    /// Only the pages asked about are touched.
    #[test]
    fn forgetting_stops_at_the_ends_of_the_region() {
        let mut pt = a_mapped_run::<PageTableLevel4>(REGION, 8);
        for off in 0..8 {
            set_bits(&pt, REGION + off * K, D);
        }
        assert_eq!(pt.clear_dirty_range(REGION + 2 * K, 4 * K), 4);
        assert_eq!(pt.dirty_depth_from_top(REGION + 2 * K, 4 * K), Some(0));
        assert_eq!(pt.dirty_depth_from_top(REGION, 2 * K), Some(2 * K));
        assert_eq!(pt.dirty_depth_from_top(REGION + 6 * K, 2 * K), Some(2 * K));
    }

    /// What cannot be forgotten is left alone and keeps the answer an
    /// over-estimate: an entry that cannot say, a page that is not mapped, a
    /// region that is not whole pages, a huge leaf.
    #[test]
    fn what_cannot_be_forgotten_is_left_as_it_was() {
        let mut pt = a_mapped_run::<PageTableLevel4>(REGION, 8);
        set_bits(&pt, REGION + 1 * K, D | MUTE);
        set_bits(&pt, REGION + 5 * K, D);
        assert_eq!(pt.clear_dirty_range(REGION, 9 * K), 1, "the one that can");
        assert_eq!(pt.dirty_depth_from_top(REGION, 8 * K), None, "the mute one");
        assert_eq!(pt.clear_dirty_range(REGION + 1, 8 * K), 0);
        assert_eq!(pt.clear_dirty_range(REGION, 8 * K - 1), 0);

        let mut pt = a_table::<PageTableLevel4>();
        pt.map(Page::new_aligned(REGION, PageSize::Size2M), 16 * M, rw())
            .unwrap();
        assert_eq!(pt.clear_dirty_range(REGION, 8 * K), 0);
    }

    /// Several written pages: the answer covers the deepest, not the first
    /// one found or the count of them.
    #[test]
    fn the_deepest_written_page_sets_the_depth() {
        let pt = a_mapped_run::<PageTableLevel4>(REGION, 8);
        for off in [1usize, 5, 6] {
            set_bits(&pt, REGION + off * K, D);
        }
        assert_eq!(pt.dirty_depth_from_top(REGION, 8 * K), Some(7 * K));
    }

    /// An entry that cannot say, below the dirt, makes the whole answer
    /// `None` — which the scheduler reads as "poison everything", exactly
    /// what it did before any of this existed.
    #[test]
    fn a_page_that_cannot_answer_refuses_the_whole_region() {
        let pt = a_mapped_run::<PageTableLevel4>(REGION, 8);
        set_bits(&pt, REGION + 4 * K, D);
        set_bits(&pt, REGION + 1 * K, MUTE);
        assert_eq!(pt.dirty_depth_from_top(REGION, 8 * K), None);
    }

    /// Above the dirt it costs nothing: those pages are inside the answer
    /// anyway, so the scan never looks at them.
    #[test]
    fn a_mute_page_above_the_dirt_changes_nothing() {
        let pt = a_mapped_run::<PageTableLevel4>(REGION, 8);
        set_bits(&pt, REGION + 2 * K, D);
        set_bits(&pt, REGION + 5 * K, MUTE);
        assert_eq!(pt.dirty_depth_from_top(REGION, 8 * K), Some(6 * K));
    }

    /// Nothing mapped is not "nothing written": the entry says nothing about
    /// what the page held when it was mapped somewhere else.
    #[test]
    fn an_unmapped_page_refuses() {
        let pt = a_mapped_run::<PageTableLevel4>(REGION, 8);
        assert_eq!(pt.dirty_depth_from_top(REGION, 9 * K), None);
    }

    /// A huge leaf has one dirty bit for 512 pages, so it cannot answer about
    /// any of them. This is the common case on riscv64 and aarch64, where the
    /// kernel heap is a window of a physmap mapped with 2 MiB pages.
    #[test]
    fn a_huge_leaf_over_the_region_refuses() {
        let mut pt = a_table::<PageTableLevel4>();
        pt.map(Page::new_aligned(REGION, PageSize::Size2M), 16 * M, rw())
            .unwrap();
        assert_eq!(pt.dirty_depth_from_top(REGION, 8 * K), None);
    }

    /// And a split leaves every child marked written, whatever the parent
    /// said. Sampling the parent is a lost update -- the old leaf is live
    /// until the publish, so a write through it can set D after the sample --
    /// and the only answer that cannot be wrong in the dangerous direction is
    /// "all of them". Downstream that means "poison the whole region", which
    /// is what the scheduler did before any of this existed.
    #[test]
    fn every_child_of_a_split_is_born_written() {
        let mut frames = vec![];
        let mut split_at = |pt: &mut PageTableImpl<PageTableLevel4, TestPTE>, vaddr: usize| {
            pt.split_huge_page(vaddr, || {
                let f = PhysFrame::new_zero()?;
                let paddr = f.paddr();
                frames.push(f);
                Some(paddr)
            })
            .unwrap();
        };

        // A parent the CPU had marked written.
        let mut pt = a_table::<PageTableLevel4>();
        pt.map(Page::new_aligned(REGION, PageSize::Size2M), 16 * M, rw())
            .unwrap();
        {
            let (entry, size) = pt.get_entry_mut(REGION).unwrap();
            assert_eq!(size, PageSize::Size2M);
            entry.0 |= D;
        }
        split_at(&mut pt, REGION);
        assert_eq!(pt.dirty_depth_from_top(REGION, 8 * K), Some(8 * K));

        // And one it had not: same answer, because the sample it would have
        // been taken from is exactly what races the publish.
        let mut pt = a_table::<PageTableLevel4>();
        pt.map(Page::new_aligned(REGION, PageSize::Size2M), 32 * M, rw())
            .unwrap();
        assert_eq!(pt.get_entry_mut(REGION).unwrap().0 .0 & D, 0, "clean");
        split_at(&mut pt, REGION);
        assert_eq!(
            pt.dirty_depth_from_top(REGION, 8 * K),
            Some(8 * K),
            "a child born clean is a write that raced the split, lost"
        );

        // Every one of the 512, not just the one the split was asked about,
        // and the split still describes the same memory with the same flags.
        for off in [0usize, 1, 42, 511] {
            let (entry, size) = pt.get_entry_mut(REGION + off * K).unwrap();
            assert_eq!(size, PageSize::Size4K);
            assert_eq!(entry.dirty(), Some(true));
            assert_eq!(entry.addr(), 32 * M + off * K);
            assert_eq!(entry.flags(), rw());
        }
    }

    /// The walk resolves one table per 2 MiB rather than one per page, so a
    /// region that straddles a boundary is the case where a cached table
    /// would be used for addresses it does not describe.
    #[test]
    fn the_walk_crosses_a_two_mebibyte_boundary() {
        let base = REGION + 4 * M - 4 * K;
        let pt = a_mapped_run::<PageTableLevel4>(base, 8);
        // The page written is the first one of the SECOND table. With the
        // first table reused for it, its entry would be read at index 0..3 of
        // the wrong table, which this run leaves clean.
        set_bits(&pt, base + 4 * K, D);
        assert_eq!(pt.dirty_depth_from_top(base, 8 * K), Some(4 * K));

        // And the other way round: the deepest page is in the first table.
        let pt = a_mapped_run::<PageTableLevel4>(base, 8);
        set_bits(&pt, base + K, D);
        assert_eq!(pt.dirty_depth_from_top(base, 8 * K), Some(7 * K));
    }

    /// A request that is not whole pages is refused rather than rounded: the
    /// dirty bit is per page, and rounding would be a promise about bytes
    /// outside the pages that were asked about.
    #[test]
    fn a_request_that_is_not_whole_pages_is_refused() {
        let pt = a_mapped_run::<PageTableLevel4>(REGION, 8);
        assert_eq!(pt.dirty_depth_from_top(REGION + 8, 4 * K), None);
        assert_eq!(pt.dirty_depth_from_top(REGION, 4 * K + 8), None);
        assert_eq!(pt.dirty_depth_from_top(REGION, 0), Some(0), "no region");
    }

    /// Sv39's root is the P3, and `dirty_depth_from_top` reaches the leaves
    /// through its own walk rather than `get_entry_mut`: on a 3-level table
    /// that walk starts one level down.
    #[test]
    fn the_three_level_table_answers_too() {
        let base = 0x2a_0000_0000;
        let pt = a_mapped_run::<PageTableLevel3>(base, 8);
        assert_eq!(pt.dirty_depth_from_top(base, 8 * K), Some(0));
        set_bits(&pt, base + 3 * K, D);
        assert_eq!(pt.dirty_depth_from_top(base, 8 * K), Some(5 * K));
    }

    // ── the resident count ─────────────────────────────────────────────────

    /// A frame the tests below call the zero frame or a device's: the table
    /// never reads what is behind a leaf, so any page-aligned number will do.
    const ELSEWHERE: usize = 0x7700_0000;

    fn special(flags: MMUFlags) -> MMUFlags {
        flags | MMUFlags::SPECIAL
    }

    fn counts<L: PageTableLevel>(pt: &PageTableImpl<L, TestPTE>) -> (usize, usize) {
        (pt.resident_bytes(), pt.resident_peak_bytes())
    }

    /// `VmRSS`'s count and `VmHWM`'s mark move with every page that appears
    /// and goes away, by the page's own size, on both shapes of tree.
    fn a_page_counts_in_by_its_size_and_out_again<L: PageTableLevel>(base: usize) {
        let mut pt = a_table::<L>();
        assert_eq!(counts(&pt), (0, 0));
        for i in 0..3 {
            pt.map(
                Page::new_aligned(base + i * K, PageSize::Size4K),
                0x10_0000 + i * K,
                rw(),
            )
            .unwrap();
        }
        let huge = base + 2 * M;
        pt.map(Page::new_aligned(huge, PageSize::Size2M), 4 * M, rw())
            .unwrap();
        assert_eq!(counts(&pt), (3 * K + M, 3 * K + M));

        pt.unmap(base + K).unwrap();
        assert_eq!(counts(&pt), (2 * K + M, 3 * K + M), "the mark stays");
        pt.unmap(huge).unwrap();
        assert_eq!(counts(&pt), (2 * K, 3 * K + M));
        pt.map(Page::new_aligned(base + K, PageSize::Size4K), 0x9000, rw())
            .unwrap();
        assert_eq!(counts(&pt), (3 * K, 3 * K + M), "under the mark again");
    }

    #[test]
    fn a_page_counts_in_by_its_size_and_out_again_on_four_levels() {
        a_page_counts_in_by_its_size_and_out_again::<PageTableLevel4>(0x2e00_0000_0000);
    }

    #[test]
    fn a_page_counts_in_by_its_size_and_out_again_on_three_levels() {
        a_page_counts_in_by_its_size_and_out_again::<PageTableLevel3>(0x2e_0000_0000);
    }

    /// What the table refuses changes nothing: a second map of the same page
    /// is `AlreadyMapped`, a second unmap is `NotMapped`, and neither may count
    /// the page twice.
    #[test]
    fn a_refused_map_or_unmap_counts_nothing() {
        let mut pt = a_table::<PageTableLevel4>();
        let page = Page::new_aligned(0x2e10_0000_0000, PageSize::Size4K);
        pt.map(page, 0x5000, rw()).unwrap();
        assert!(matches!(
            pt.map(page, 0x6000, rw()),
            Err(PagingError::AlreadyMapped)
        ));
        assert_eq!(counts(&pt), (K, K));
        pt.unmap(page.vaddr).unwrap();
        assert!(pt.unmap(page.vaddr).is_err());
        assert!(pt.unmap_no_shootdown(page.vaddr).is_err());
        assert_eq!(counts(&pt), (0, K));
    }

    /// A device window or the zero frame is mapped SPECIAL and never counted,
    /// in or out -- and taking one away must not take away a page beside it
    /// that was counted.
    #[test]
    fn a_special_page_is_never_counted_in_or_out() {
        let mut pt = a_table::<PageTableLevel4>();
        let base = 0x2e20_0000_0000;
        pt.map(Page::new_aligned(base, PageSize::Size4K), 0x5000, rw())
            .unwrap();
        pt.map(
            Page::new_aligned(base + K, PageSize::Size4K),
            ELSEWHERE,
            special(rw()),
        )
        .unwrap();
        pt.map(
            Page::new_aligned(base + 2 * M, PageSize::Size2M),
            8 * M,
            special(rw()),
        )
        .unwrap();
        assert_eq!(counts(&pt), (K, K));
        pt.unmap(base + K).unwrap();
        pt.unmap(base + 2 * M).unwrap();
        assert_eq!(counts(&pt), (K, K), "the counted page is still there");
        pt.unmap(base).unwrap();
        assert_eq!(counts(&pt), (0, K));
    }

    /// An `mprotect` of a device page names its new permissions and nothing
    /// else -- `VmMapping::protect` happens to carry SPECIAL along, but the
    /// count must not depend on it. The page stays what it was, so taking it
    /// away later still counts nothing out.
    #[test]
    fn a_change_of_permissions_keeps_a_page_what_it_was() {
        let mut pt = a_table::<PageTableLevel4>();
        let base = 0x2e30_0000_0000;
        pt.map(Page::new_aligned(base, PageSize::Size4K), 0x5000, rw())
            .unwrap();
        pt.map(
            Page::new_aligned(base + K, PageSize::Size4K),
            ELSEWHERE,
            special(rw()),
        )
        .unwrap();
        for flags in [MMUFlags::READ, MMUFlags::empty(), rw()] {
            pt.update(base + K, None, Some(flags)).unwrap();
            pt.update(base, None, Some(special(flags))).unwrap();
            assert_eq!(counts(&pt), (K, K), "after {:?}", flags);
        }
        // A repoint without flags (the walker's own) keeps it too.
        pt.update(base + K, Some(ELSEWHERE + K), None).unwrap();
        assert_eq!(counts(&pt), (K, K));
        pt.unmap(base + K).unwrap();
        assert_eq!(counts(&pt), (K, K));
        pt.unmap(base).unwrap();
        assert_eq!(counts(&pt), (0, K));
    }

    /// A new frame with new flags is a new page in the old slot: the write
    /// fault that puts a private copy where the zero frame was
    /// (`handle_page_fault`'s `AlreadyMapped` path) makes the page count, and
    /// the way back makes it stop.
    #[test]
    fn a_new_frame_with_new_flags_counts_as_the_new_page() {
        let mut pt = a_table::<PageTableLevel4>();
        let vaddr = 0x2e40_0000_0000;
        pt.map(
            Page::new_aligned(vaddr, PageSize::Size4K),
            ELSEWHERE,
            special(MMUFlags::READ),
        )
        .unwrap();
        assert_eq!(counts(&pt), (0, 0));
        pt.update(vaddr, Some(0x5000), Some(rw())).unwrap();
        assert_eq!(counts(&pt), (K, K));
        pt.update(vaddr, Some(0x6000), Some(rw())).unwrap();
        assert_eq!(counts(&pt), (K, K), "an ordinary page for another");
        pt.update(vaddr, Some(ELSEWHERE), Some(special(MMUFlags::READ)))
            .unwrap();
        assert_eq!(counts(&pt), (0, K));
        pt.unmap(vaddr).unwrap();
        assert_eq!(counts(&pt), (0, K));
    }

    /// `execve` keeps the table and empties it; the mark then starts over
    /// from what is still there, and climbs with the new image.
    #[test]
    fn a_restart_starts_the_mark_over_from_what_is_mapped_now() {
        let mut pt = a_table::<PageTableLevel4>();
        let base = 0x2e50_0000_0000;
        for i in 0..4 {
            pt.map(
                Page::new_aligned(base + i * K, PageSize::Size4K),
                0x5000,
                rw(),
            )
            .unwrap();
        }
        pt.unmap_cont(base + K, 3 * K).unwrap();
        assert_eq!(counts(&pt), (K, 4 * K));
        pt.restart_resident_peak();
        assert_eq!(counts(&pt), (K, K));
        pt.map(Page::new_aligned(base + K, PageSize::Size4K), 0x5000, rw())
            .unwrap();
        assert_eq!(counts(&pt), (2 * K, 2 * K));
    }

    /// A split describes the same memory, so it leaves the count where it was
    /// and hands the parent's kind down: the 512 children of a counted page
    /// count out one by one, and those of a device page count out nothing.
    #[test]
    fn a_split_keeps_the_bytes_and_the_kind_of_memory() {
        for (flags, each) in [(rw(), K), (special(rw()), 0)] {
            let mut pt = a_table::<PageTableLevel4>();
            let vaddr = 0x2e60_0000_0000;
            pt.map(Page::new_aligned(vaddr - K, PageSize::Size4K), 0x5000, rw())
                .unwrap();
            pt.map(Page::new_aligned(vaddr, PageSize::Size2M), 16 * M, flags)
                .unwrap();
            let before = counts(&pt);
            let mut frames = vec![];
            pt.split_huge_page(vaddr, || {
                let f = PhysFrame::new_zero()?;
                let paddr = f.paddr();
                frames.push(f);
                Some(paddr)
            })
            .unwrap();
            assert_eq!(counts(&pt), before, "{:?}: the split", flags);
            pt.unmap(vaddr + 5 * K).unwrap();
            assert_eq!(
                pt.resident_bytes(),
                before.0 - each,
                "{:?}: one child",
                flags
            );
            pt.unmap_cont(vaddr, M).unwrap();
            assert_eq!(pt.resident_bytes(), K, "{:?}: the neighbour is left", flags);
        }
    }
}

// The walker over real x86-64 entries whose huge leaves carry the PAT bit.
#[cfg(all(test, target_arch = "x86_64"))]
#[path = "page_table_pat_tests.rs"]
mod pat_tests;

// Proofs of the walker on the x86-64 entry format: run with
// `cargo kani -p kernel-hal --features libos` (docs/README-kani.md).
#[cfg(all(kani, feature = "libos", target_arch = "x86_64"))]
#[path = "page_table_kani.rs"]
mod kani_proofs;
