use {
    crate::object::*,
    crate::vm::*,
    alloc::{collections::BTreeMap, sync::Arc, vec::Vec},
    bitflags::bitflags,
    kernel_hal::{iommu::DmaDomain, sync::Mutex},
};

/// What a device behind a bus transaction initiator may reach.
///
/// Without a domain this is Zircon's dummy IOMMU: a device address is the
/// physical one and nothing is enforced, which is all a machine with no
/// IOMMU (or a boot with `iommu=off`) can do. With one, every range this
/// maps is written into the device's [`DmaDomain`] first and taken out of it
/// when the pin goes ([`Iommu::unmap`]), and nothing else is in there. The
/// addresses are the same either way: a domain is a sparse identity map.
pub struct Iommu {
    base: KObjectBase,
    domain: Option<Arc<dyn DmaDomain>>,
    /// Each page in the domain: how many grants name it, how many of those
    /// ask for each access, and what the hardware was last told. The map
    /// is an identity, so two pins of one page are one entry in the
    /// hardware: the first unpin must not take the page from under the
    /// second, and must not leave it the accesses only the first asked for.
    granted: Mutex<BTreeMap<PhysAddr, Granted>>,
}

/// One page of a domain as the grants that name it see it.
///
/// A count per access, not a union: a union can only grow, so a READ pin
/// and a WRITE pin of one page left it writable after the WRITE pin had
/// gone, for as long as the READ one lived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Granted {
    grants: usize,
    read: usize,
    write: usize,
    execute: usize,
    /// The accesses the domain holds for the page: what the live grants add
    /// up to, or nothing when a rewrite failed and the page was taken out
    /// to fail closed (the next grant over it puts it back).
    hw: MMUFlags,
}

impl Default for Granted {
    fn default() -> Self {
        Granted {
            grants: 0,
            read: 0,
            write: 0,
            execute: 0,
            hw: MMUFlags::empty(),
        }
    }
}

impl Granted {
    /// The accesses the live grants add up to.
    fn wants(&self) -> MMUFlags {
        let mut flags = MMUFlags::empty();
        if self.read > 0 {
            flags |= MMUFlags::READ;
        }
        if self.write > 0 {
            flags |= MMUFlags::WRITE;
        }
        if self.execute > 0 {
            flags |= MMUFlags::EXECUTE;
        }
        flags
    }

    fn add(&mut self, flags: MMUFlags) {
        self.grants += 1;
        self.read += flags.contains(MMUFlags::READ) as usize;
        self.write += flags.contains(MMUFlags::WRITE) as usize;
        self.execute += flags.contains(MMUFlags::EXECUTE) as usize;
    }

    /// Take one grant of `flags` away; `false` when the page has no such
    /// grant to take (the counts are left as they were).
    fn remove(&mut self, flags: MMUFlags) -> bool {
        let r = flags.contains(MMUFlags::READ) as usize;
        let w = flags.contains(MMUFlags::WRITE) as usize;
        let x = flags.contains(MMUFlags::EXECUTE) as usize;
        if self.grants == 0 || self.read < r || self.write < w || self.execute < x {
            return false;
        }
        self.grants -= 1;
        self.read -= r;
        self.write -= w;
        self.execute -= x;
        true
    }
}

/// Whether `page` is in one of the ranges a domain's firmware keeps mapped
/// ([`DmaDomain::reserved`]): never written by a grant, never taken out.
fn reserved(ranges: &[(PhysAddr, usize)], page: PhysAddr) -> bool {
    ranges
        .iter()
        .any(|&(start, len)| page >= start && page - start < len)
}

/// Consecutive pages that want the same thing done, as one call.
fn runs(pages: impl Iterator<Item = (PhysAddr, MMUFlags)>) -> Vec<(PhysAddr, usize, MMUFlags)> {
    let mut runs: Vec<(PhysAddr, usize, MMUFlags)> = Vec::new();
    for (page, flags) in pages {
        match runs.last_mut() {
            Some((start, len, f)) if *start + *len == page && *f == flags => *len += PAGE_SIZE,
            _ => runs.push((page, PAGE_SIZE, flags)),
        }
    }
    runs
}

/// Give each run its accesses (`set_access`), or take it out when it is
/// to have none. A rewrite that fails takes its pages out too, and marks
/// them so in `granted`: fail closed, the device never keeps more than the
/// live grants give it, at worst less until the next grant over the page.
///
/// `false` when the unit never confirmed that a page taken out (or
/// narrowed) is out of the device's reach: the caller must not give such
/// pages back to the pool.
fn rewrite(
    domain: &dyn DmaDomain,
    granted: &mut BTreeMap<PhysAddr, Granted>,
    todo: Vec<(PhysAddr, usize, MMUFlags)>,
) -> bool {
    let mut confirmed = true;
    for (start, run, flags) in todo {
        if flags.is_empty() {
            confirmed &= domain.unmap(start, run);
            continue;
        }
        let ok = domain.set_access(start, run, flags).is_ok();
        if !ok {
            error!(
                "iommu: could not set {flags:?} on {start:#x}..{:#x}: taken out",
                start + run
            );
            confirmed &= domain.unmap(start, run);
        }
        for page in (start..start + run).step_by(PAGE_SIZE) {
            if let Some(entry) = granted.get_mut(&page) {
                entry.hw = if ok { flags } else { MMUFlags::empty() };
            }
        }
    }
    confirmed
}

impl_kobject!(Iommu);

/// The device's permissions as the page-commit flags they ask for. Both
/// `map` and `map_contiguous` commit through this: a write-fault on a
/// copy-on-write page has to happen before the device is told an address,
/// or the device writes the shared parent's frame.
fn commit_flags(perms: IommuPerms) -> MMUFlags {
    let mut flags = MMUFlags::empty();
    if perms.contains(IommuPerms::PERM_READ) {
        flags |= MMUFlags::READ;
    }
    if perms.contains(IommuPerms::PERM_WRITE) {
        flags |= MMUFlags::WRITE;
    }
    if perms.contains(IommuPerms::PERM_EXECUTE) {
        flags |= MMUFlags::EXECUTE;
    }
    flags
}

/// `[offset, offset + size)` as a range the VMO covers, or `INVALID_ARGS`:
/// an empty range, a window that wraps, or one that leaves the object.
fn check_window(vmo: &VmObject, offset: usize, size: usize) -> ZxResult {
    if size == 0 {
        return Err(ZxError::INVALID_ARGS);
    }
    match offset.checked_add(size) {
        Some(end) if end <= vmo.len() => Ok(()),
        _ => Err(ZxError::INVALID_ARGS),
    }
}

impl Iommu {
    /// Create a new `IOMMU` that enforces nothing: the device stays in
    /// passthrough.
    pub fn create() -> Arc<Self> {
        Arc::new(Iommu {
            base: KObjectBase::new(),
            domain: None,
            granted: Mutex::new(BTreeMap::new()),
        })
    }

    /// An `IOMMU` that grants through `domain`: the device reaches what its
    /// pins map and nothing else.
    pub fn with_domain(domain: Arc<dyn DmaDomain>) -> Arc<Self> {
        Arc::new(Iommu {
            base: KObjectBase::new(),
            domain: Some(domain),
            granted: Mutex::new(BTreeMap::new()),
        })
    }

    /// Whether the hardware enforces what this grants.
    pub fn is_translating(&self) -> bool {
        self.domain.is_some()
    }

    /// Put `len` bytes at device address `addr` in the domain, answering
    /// the address and length the caller asked to hand on.
    ///
    /// All or nothing: a grant that fails leaves every page as it found it,
    /// the new ones out of the domain and the ones other grants hold with
    /// exactly the accesses they had before this call widened them.
    fn grant(&self, addr: DevVAddr, len: usize, perms: IommuPerms) -> ZxResult<(DevVAddr, usize)> {
        let Some(domain) = &self.domain else {
            return Ok((addr, len));
        };
        let flags = commit_flags(perms);
        let held = domain.reserved();
        let mut granted = self.granted.lock();
        // What the hardware has to be told: pages new to the domain, and
        // pages already there that this grant lets the device do more to
        // (or that a failed rewrite took out). Each with what it holds
        // now, `None` for a page no grant names, to put back if this
        // fails. Not a page the firmware keeps mapped: it is there, read
        // and write, already, and no grant is what put it there.
        let mut before: Vec<(PhysAddr, Option<MMUFlags>)> = Vec::new();
        let wanted = (addr..addr + len)
            .step_by(PAGE_SIZE)
            .filter(|&page| !reserved(held, page))
            .filter_map(|page| {
                let (had, want) = match granted.get(&page) {
                    Some(entry) => (Some(entry.hw), entry.wants() | flags),
                    None => (None, flags),
                };
                if had == Some(want) {
                    return None;
                }
                before.push((page, had));
                Some((page, want))
            });
        let wanted = runs(wanted);
        for (i, &(start, run, run_flags)) in wanted.iter().enumerate() {
            if domain.map(start, run, run_flags).is_err() {
                // Put back what this grant changed, and only that, the run
                // that failed included: a backend maps page by page and can
                // run out of table frames halfway, leaving the pages before
                // that in the device's view (or widened) while the caller
                // unpins them. A page new to the domain goes; a page that
                // others hold gets back the accesses it had, so a failed
                // `zx_bti_pin` for WRITE does not leave WRITE on a page
                // somebody pinned READ. Taking out a page the map never
                // reached takes out nothing that was there.
                let end = wanted[i].0 + wanted[i].1;
                let undo = before
                    .iter()
                    .take_while(|&&(page, _)| page < end)
                    .map(|&(page, had)| (page, had.unwrap_or(MMUFlags::empty())));
                let undo = runs(undo);
                if !rewrite(domain.as_ref(), &mut granted, undo) {
                    // The unit may still reach what this half-made grant
                    // put in: the caller keeps the pages pinned for good.
                    return Err(ZxError::IO);
                }
                return Err(ZxError::NO_RESOURCES);
            }
        }
        for page in (addr..addr + len).step_by(PAGE_SIZE) {
            let entry = granted.entry(page).or_default();
            entry.add(flags);
            if !reserved(held, page) {
                entry.hw = entry.wants();
            }
        }
        Ok((addr, len))
    }

    /// Take back what [`map`](Self::map) or
    /// [`map_contiguous`](Self::map_contiguous) granted: `len` bytes at
    /// `addr`, exactly as answered, with the `perms` that were asked for.
    /// When this returns the device can no longer reach the pages no other
    /// grant holds, so they may be unpinned, and can do to the others only
    /// what the grants left on them ask for.
    ///
    /// `false` when the unit never confirmed it: the pages must then stay
    /// pinned for good, never reused while the device may reach them.
    #[must_use]
    pub(super) fn unmap(&self, addr: DevVAddr, len: usize, perms: IommuPerms) -> bool {
        let Some(domain) = &self.domain else {
            return true;
        };
        let flags = commit_flags(perms);
        let held = domain.reserved();
        let mut granted = self.granted.lock();
        let mut todo = Vec::new();
        for page in (addr..addr + len).step_by(PAGE_SIZE) {
            let Some(entry) = granted.get_mut(&page) else {
                warn!("iommu: unmap of {page:#x}, which no grant names");
                continue;
            };
            if !entry.remove(flags) {
                // A grant this page never had: what the others ask for is
                // still what it should hold, so it is narrowed to that.
                warn!("iommu: unmap of {page:#x} for {flags:?}, which no grant of it asked for");
            }
            let firmware = reserved(held, page);
            if entry.grants == 0 {
                granted.remove(&page);
                // The firmware's pages stay in the domain: the grant
                // ending was never what put them there.
                if !firmware {
                    todo.push((page, MMUFlags::empty()));
                }
            } else if !firmware && entry.hw != entry.wants() {
                todo.push((page, entry.wants()));
            }
        }
        rewrite(domain.as_ref(), &mut granted, runs(todo.into_iter()))
    }

    /// How many pages are in the domain now (0 without one).
    pub fn granted_pages(&self) -> usize {
        self.granted.lock().len()
    }

    /// Check if a `bus_txn_id` is valid for this IOMMU.
    pub fn is_valid_bus_txn_id(&self) -> bool {
        true
    }

    /// Returns the number of bytes that Map() can guarantee, upon success, to find
    /// a contiguous address range for.
    pub fn minimum_contiguity(&self) -> usize {
        PAGE_SIZE
    }

    /// The number of bytes in the address space (UINT64_MAX if 2^64).
    pub fn aspace_size(&self) -> usize {
        usize::MAX
    }

    /// Grant a device access to the range of pages given by [offset, offset + size) in `vmo`.
    ///
    /// Answers the device address of the first page and **the mapped length
    /// in bytes**, which for a paged object is one page (the next call maps
    /// the next one) and for a physical window is the whole range.
    pub fn map(
        &self,
        vmo: Arc<VmObject>,
        offset: usize,
        size: usize,
        perms: IommuPerms,
    ) -> ZxResult<(DevVAddr, usize)> {
        if perms == IommuPerms::empty() {
            return Err(ZxError::INVALID_ARGS);
        }
        check_window(&vmo, offset, size)?;
        let p_addr = vmo.commit_page(offset / PAGE_SIZE, commit_flags(perms))?;
        if vmo.is_paged() {
            self.grant(p_addr, PAGE_SIZE, perms)
        } else {
            self.grant(p_addr, pages(size) * PAGE_SIZE, perms)
        }
    }

    /// Same as `map`, but with additional guarantee that this will never return a
    /// partial mapping.  It will either return a single contiguous mapping or
    /// return a failure.
    ///
    /// `commit_page` takes a page index; this used to hand it the byte
    /// offset, so a pin at any offset but zero committed page number
    /// `offset` -- out of range for every object smaller than `offset` pages,
    /// and the wrong page for a bigger one, whose address the device then
    /// used for DMA.
    pub fn map_contiguous(
        &self,
        vmo: Arc<VmObject>,
        offset: usize,
        size: usize,
        perms: IommuPerms,
    ) -> ZxResult<(DevVAddr, usize)> {
        if perms == IommuPerms::empty() {
            return Err(ZxError::INVALID_ARGS);
        }
        check_window(&vmo, offset, size)?;
        let p_addr = vmo.commit_page(offset / PAGE_SIZE, commit_flags(perms))?;
        self.grant(p_addr, pages(size) * PAGE_SIZE, perms)
    }
}

bitflags! {
    /// IOMMU permission flags.
    pub struct IommuPerms: u32 {
        #[allow(clippy::identity_op)]
        /// Read Permission.
        const PERM_READ             = 1 << 0;
        /// Write Permission.
        const PERM_WRITE            = 1 << 1;
        /// Execute Permission.
        const PERM_EXECUTE          = 1 << 2;
    }
}

#[cfg(test)]
mod tests {
    //! What the IOMMU tells a device about a buffer: the address of the page
    //! it asked for, and a length in the unit the caller (`PinnedMemoryToken`)
    //! walks in, bytes.
    use super::*;
    use kernel_hal::{iommu::DmaDomain, mem::PhysFrame};
    use lock::Mutex;

    /// A four-page physical window, its frames held for the body of the test
    /// so the range is genuinely exclusive.
    fn with_window(f: impl FnOnce(Arc<VmObject>, PhysAddr)) {
        let frames = PhysFrame::new_contiguous(4, 0);
        assert_eq!(frames.len(), 4, "could not reserve four contiguous frames");
        let paddr = frames[0].paddr();
        f(VmObject::new_physical(paddr, 4).unwrap(), paddr);
    }

    /// A pin at page two of a contiguous object maps page two. The byte
    /// offset went into `commit_page` as a page index, so this was
    /// `OUT_OF_RANGE` for any object shorter than 8192 pages, and a page
    /// 8192 frames further on for a longer one.
    #[test]
    fn map_contiguous_at_an_offset_maps_that_page_not_page_number_offset() {
        with_window(|vmo, paddr| {
            let iommu = Iommu::create();
            let (addr, len) = iommu
                .map_contiguous(vmo, 2 * PAGE_SIZE, PAGE_SIZE, IommuPerms::PERM_READ)
                .unwrap();
            assert_eq!(addr, paddr + 2 * PAGE_SIZE);
            assert_eq!(len, PAGE_SIZE);
        });
    }

    /// The same on a paged contiguous object: the address is that of its
    /// third page, whatever frame the allocator gave it.
    #[test]
    fn map_contiguous_on_a_paged_contiguous_object_commits_the_page_asked_for() {
        let vmo = VmObject::new_contiguous(4, PAGE_SIZE_LOG2).unwrap();
        let iommu = Iommu::create();
        let (addr, len) = iommu
            .map_contiguous(
                vmo.clone(),
                2 * PAGE_SIZE,
                2 * PAGE_SIZE,
                IommuPerms::PERM_READ,
            )
            .unwrap();
        assert_eq!(Some(addr), vmo.committed_paddr(2));
        assert_eq!(
            len,
            2 * PAGE_SIZE,
            "a contiguous object maps as one range, whatever backs it"
        );
    }

    /// The length comes back in bytes, the unit `map_into_iommu` subtracts
    /// from what remains and asserts a multiple of `minimum_contiguity`. For
    /// a physical window `map` answered a page *count*: two, for two pages.
    #[test]
    fn the_mapped_length_is_in_bytes_for_both_calls() {
        with_window(|vmo, paddr| {
            let iommu = Iommu::create();
            let (addr, len) = iommu
                .map(vmo.clone(), 0, 2 * PAGE_SIZE, IommuPerms::PERM_READ)
                .unwrap();
            assert_eq!((addr, len), (paddr, 2 * PAGE_SIZE));
            let (addr, len) = iommu
                .map_contiguous(vmo, PAGE_SIZE, 2 * PAGE_SIZE + 1, IommuPerms::PERM_WRITE)
                .unwrap();
            assert_eq!(addr, paddr + PAGE_SIZE);
            assert_eq!(len, 3 * PAGE_SIZE, "rounded up to whole pages");
        });
        let paged = VmObject::new_paged(4);
        let (_, len) = Iommu::create()
            .map(paged, 0, 3 * PAGE_SIZE, IommuPerms::PERM_READ)
            .unwrap();
        assert_eq!(len, PAGE_SIZE, "a paged object goes one page per call");
    }

    /// A window that wraps `usize` is refused, not added: `offset + size`
    /// used to overflow, and in release wrapped to a small end that passed
    /// the bound.
    #[test]
    fn a_window_that_wraps_or_leaves_the_object_is_invalid_args() {
        let vmo = VmObject::new_paged(4);
        let iommu = Iommu::create();
        for (offset, size) in [
            (usize::MAX, 2),
            (usize::MAX - PAGE_SIZE + 1, 2 * PAGE_SIZE),
            (3 * PAGE_SIZE, 2 * PAGE_SIZE),
            (0, 0),
        ] {
            assert_eq!(
                iommu
                    .map(vmo.clone(), offset, size, IommuPerms::PERM_READ)
                    .err(),
                Some(ZxError::INVALID_ARGS),
                "map({offset:#x}, {size:#x})"
            );
            assert_eq!(
                iommu
                    .map_contiguous(vmo.clone(), offset, size, IommuPerms::PERM_READ)
                    .err(),
                Some(ZxError::INVALID_ARGS),
                "map_contiguous({offset:#x}, {size:#x})"
            );
        }
    }

    /// The device's write permission reaches the commit as a write fault, so
    /// a copy-on-write child gets its own frame before the device is told
    /// where to write: `map_contiguous` used to commit with no flags at all.
    #[test]
    fn a_writable_pin_of_a_cow_child_gets_the_child_its_own_frame() {
        let parent = VmObject::new_paged(1);
        parent.commit(0, PAGE_SIZE).unwrap();
        // Read before the child exists. `create_child` moves the frames into a
        // hidden parent node and `committed_paddr` then answers `None` on both
        // sides, so an `assert_ne!` against it afterwards compares with `None`
        // and holds whatever address the device was given.
        let forked_from = parent
            .committed_paddr(0)
            .expect("the parent's page is committed");
        let child = parent.create_child(false, 0, PAGE_SIZE).unwrap();
        let iommu = Iommu::create();
        let (addr, _) = iommu
            .map_contiguous(child.clone(), 0, PAGE_SIZE, IommuPerms::PERM_WRITE)
            .unwrap();
        assert_ne!(
            addr, forked_from,
            "the device must not be pointed at the frame the child forked from"
        );
        assert_eq!(Some(addr), child.committed_paddr(0));
    }

    /// Each permission the device asked for reaches the commit as its own
    /// fault flag and no other. `commit_page` is the only thing that breaks a
    /// copy-on-write page and it breaks it on a WRITE fault alone, so a write
    /// permission arriving as a read one is the difference between the device
    /// writing a frame of its own and writing the frame its parent still
    /// shares.
    #[test]
    fn each_permission_asks_the_commit_for_its_own_fault_flag() {
        assert_eq!(commit_flags(IommuPerms::empty()), MMUFlags::empty());
        assert_eq!(commit_flags(IommuPerms::PERM_READ), MMUFlags::READ);
        assert_eq!(commit_flags(IommuPerms::PERM_WRITE), MMUFlags::WRITE);
        assert_eq!(commit_flags(IommuPerms::PERM_EXECUTE), MMUFlags::EXECUTE);
        assert_eq!(
            commit_flags(IommuPerms::PERM_READ | IommuPerms::PERM_EXECUTE),
            MMUFlags::READ | MMUFlags::EXECUTE,
        );
        assert_eq!(
            commit_flags(IommuPerms::all()),
            MMUFlags::READ | MMUFlags::WRITE | MMUFlags::EXECUTE,
        );
    }

    /// A domain like the hardware ones: it maps page by page and can fail
    /// halfway through a run (out of table frames), and taking out a page
    /// it does not have is nothing.
    struct Halfway {
        pages: Mutex<BTreeMap<PhysAddr, MMUFlags>>,
        room: usize,
        /// What the firmware keeps mapped: in `pages` from the start, as
        /// `domain_for` puts an RMRR or a unity range in.
        firmware: Vec<(PhysAddr, usize)>,
    }

    impl DmaDomain for Halfway {
        fn map(&self, paddr: PhysAddr, len: usize, flags: MMUFlags) -> kernel_hal::HalResult {
            let mut pages = self.pages.lock();
            for page in (paddr..paddr + len).step_by(PAGE_SIZE) {
                if pages.len() >= self.room {
                    return Err(kernel_hal::HalError);
                }
                pages.insert(page, flags);
            }
            Ok(())
        }

        fn unmap(&self, paddr: PhysAddr, len: usize) -> bool {
            let mut pages = self.pages.lock();
            for page in (paddr..paddr + len).step_by(PAGE_SIZE) {
                pages.remove(&page);
            }
            true
        }

        fn reserved(&self) -> &[(PhysAddr, usize)] {
            &self.firmware
        }
    }

    fn halfway(room: usize) -> Arc<Halfway> {
        Arc::new(Halfway {
            pages: Mutex::new(BTreeMap::new()),
            room,
            firmware: Vec::new(),
        })
    }

    /// A domain with room for `room` more pages and the firmware's
    /// `(start, len)` mapped, read and write, from the start.
    fn with_firmware(room: usize, start: PhysAddr, len: usize) -> Arc<Halfway> {
        let pages: BTreeMap<_, _> = (start..start + len)
            .step_by(PAGE_SIZE)
            .map(|p| (p, MMUFlags::READ | MMUFlags::WRITE))
            .collect();
        Arc::new(Halfway {
            room: room + pages.len(),
            pages: Mutex::new(pages),
            firmware: alloc::vec![(start, len)],
        })
    }

    /// A grant that fails leaves the firmware's pages in the domain, even
    /// those in the part of the failed run the map never reached: they were
    /// in no grant, and taking out "every page no grant holds" took them.
    #[test]
    fn a_failed_grant_over_a_reserved_page_leaves_it_mapped() {
        with_window(|vmo, paddr| {
            // Page 3 is the firmware's; the map runs out after one page.
            let firmware = paddr + 3 * PAGE_SIZE;
            let domain = with_firmware(1, firmware, PAGE_SIZE);
            let iommu = Iommu::with_domain(domain.clone());
            assert_eq!(
                iommu
                    .map_contiguous(vmo, 0, 4 * PAGE_SIZE, IommuPerms::PERM_READ)
                    .err(),
                Some(ZxError::NO_RESOURCES)
            );
            assert_eq!(
                domain
                    .pages
                    .lock()
                    .iter()
                    .map(|(&p, &f)| (p, f))
                    .collect::<Vec<_>>(),
                [(firmware, MMUFlags::READ | MMUFlags::WRITE)],
                "the firmware's page, as it was, and nothing of the grant"
            );
            assert_eq!(iommu.granted_pages(), 0);
        });
    }

    /// A grant over the firmware's page neither rewrites it (a read-only
    /// grant would have taken its write away) nor takes it out when it
    /// ends.
    #[test]
    fn a_grant_over_a_reserved_page_neither_narrows_nor_removes_it() {
        with_window(|vmo, paddr| {
            let firmware = paddr + PAGE_SIZE;
            let domain = with_firmware(4, firmware, PAGE_SIZE);
            let iommu = Iommu::with_domain(domain.clone());
            let (addr, len) = iommu
                .map_contiguous(vmo, 0, 2 * PAGE_SIZE, IommuPerms::PERM_READ)
                .unwrap();
            assert_eq!(
                domain.pages.lock().get(&firmware),
                Some(&(MMUFlags::READ | MMUFlags::WRITE)),
                "still read and write"
            );
            assert_eq!(domain.pages.lock().get(&paddr), Some(&MMUFlags::READ));
            assert!(iommu.unmap(addr, len, IommuPerms::PERM_READ));
            assert_eq!(
                domain.pages.lock().keys().copied().collect::<Vec<_>>(),
                [firmware],
                "the grant's page went, the firmware's stayed"
            );
            assert_eq!(iommu.granted_pages(), 0);
        });
    }

    /// The page just past a firmware range is not in it. The range is
    /// `(start, len)` in BYTES and the check is `page - start < len`: one
    /// `<=` and the first ordinary page after an RMRR stops being granted at
    /// all, so a device never reaches the buffer it was pinned for.
    #[test]
    fn the_page_after_a_firmware_range_is_an_ordinary_page() {
        with_window(|vmo, paddr| {
            // The firmware keeps the FIRST page of the window; the second is
            // one byte past the range's end.
            let domain = with_firmware(4, paddr, PAGE_SIZE);
            let iommu = Iommu::with_domain(domain.clone());
            let (addr, len) = iommu
                .map_contiguous(vmo, 0, 2 * PAGE_SIZE, IommuPerms::PERM_READ)
                .unwrap();
            assert_eq!(
                domain.pages.lock().get(&(paddr + PAGE_SIZE)),
                Some(&MMUFlags::READ),
                "the page after the firmware range was taken for firmware too",
            );
            assert!(iommu.unmap(addr, len, IommuPerms::PERM_READ));
            assert_eq!(
                domain.pages.lock().keys().copied().collect::<Vec<_>>(),
                [paddr],
                "and it goes when the grant goes, which a firmware page does not",
            );
        });
    }

    /// A grant that asks a page for exactly what it already has does not go
    /// to the domain at all. Asking again is not free: a backend that is out
    /// of room answers the second ask with an error, and the grant that
    /// needed nothing from it fails.
    #[test]
    fn a_page_that_already_has_what_is_asked_is_not_mapped_again() {
        with_window(|vmo, _| {
            // Room for exactly the two pages of the first grant.
            let domain = halfway(2);
            let iommu = Iommu::with_domain(domain.clone());
            let first = iommu
                .map_contiguous(vmo.clone(), 0, 2 * PAGE_SIZE, IommuPerms::PERM_READ)
                .unwrap();
            let second = iommu
                .map_contiguous(vmo, 0, 2 * PAGE_SIZE, IommuPerms::PERM_READ)
                .expect("a grant that needs no change must not need room either");
            assert_eq!(first.1, second.1);
            assert_eq!(iommu.granted_pages(), 2, "the same two pages, twice held");
        });
    }

    /// A run the domain takes only half of leaves none of it reachable:
    /// the grant used to take back the runs before the one that failed and
    /// not the pages of that run already in, which the caller then
    /// unpinned and the device could still reach.
    #[test]
    fn a_run_the_domain_takes_half_of_leaves_nothing_reachable() {
        with_window(|vmo, _| {
            let domain = halfway(2);
            let iommu = Iommu::with_domain(domain.clone());
            assert_eq!(
                iommu
                    .map_contiguous(vmo, 0, 4 * PAGE_SIZE, IommuPerms::PERM_WRITE)
                    .err(),
                Some(ZxError::NO_RESOURCES)
            );
            let left: Vec<_> = domain.pages.lock().keys().copied().collect();
            assert!(left.is_empty(), "left in the device's view: {:x?}", left);
            assert_eq!(iommu.granted_pages(), 0);
        });
    }

    /// A page another grant holds stays when a later grant's run that
    /// shares it fails: only what the failed grant put in goes.
    #[test]
    fn a_failed_run_leaves_the_pages_other_grants_hold() {
        with_window(|vmo, paddr| {
            let domain = halfway(3);
            let iommu = Iommu::with_domain(domain.clone());
            iommu
                .map_contiguous(vmo.clone(), 0, PAGE_SIZE, IommuPerms::PERM_WRITE)
                .unwrap();
            assert_eq!(
                iommu
                    .map_contiguous(vmo, 0, 4 * PAGE_SIZE, IommuPerms::PERM_WRITE)
                    .err(),
                Some(ZxError::NO_RESOURCES)
            );
            assert_eq!(
                domain.pages.lock().keys().copied().collect::<Vec<_>>(),
                [paddr],
                "the first grant's page stays, and only it"
            );
            assert_eq!(iommu.granted_pages(), 1);
        });
    }

    /// A domain whose pages hold exactly the accesses it was last told,
    /// which can be made to refuse maps past `room` pages and to refuse
    /// every rewrite, and which counts the rewrites it took.
    struct Exact {
        pages: Mutex<BTreeMap<PhysAddr, MMUFlags>>,
        room: Mutex<usize>,
        refuse_rewrites: Mutex<bool>,
        rewrites: Mutex<usize>,
    }

    impl DmaDomain for Exact {
        fn map(&self, paddr: PhysAddr, len: usize, flags: MMUFlags) -> kernel_hal::HalResult {
            let mut pages = self.pages.lock();
            for page in (paddr..paddr + len).step_by(PAGE_SIZE) {
                if !pages.contains_key(&page) && pages.len() >= *self.room.lock() {
                    return Err(kernel_hal::HalError);
                }
                pages.insert(page, flags);
            }
            Ok(())
        }

        fn unmap(&self, paddr: PhysAddr, len: usize) -> bool {
            let mut pages = self.pages.lock();
            for page in (paddr..paddr + len).step_by(PAGE_SIZE) {
                pages.remove(&page);
            }
            true
        }

        fn set_access(
            &self,
            paddr: PhysAddr,
            len: usize,
            flags: MMUFlags,
        ) -> kernel_hal::HalResult {
            if *self.refuse_rewrites.lock() {
                // Half done, the worst a backend can leave: the first page
                // rewritten, the rest as they were.
                if let Some(f) = self.pages.lock().get_mut(&paddr) {
                    *f = flags;
                }
                return Err(kernel_hal::HalError);
            }
            *self.rewrites.lock() += 1;
            self.map(paddr, len, flags)
        }
    }

    fn exact(room: usize) -> Arc<Exact> {
        Arc::new(Exact {
            pages: Mutex::new(BTreeMap::new()),
            room: Mutex::new(room),
            refuse_rewrites: Mutex::new(false),
            rewrites: Mutex::new(0),
        })
    }

    impl Exact {
        /// What the device may do to `page`, `None` when it is not in the
        /// domain at all.
        fn at(&self, page: PhysAddr) -> Option<MMUFlags> {
            self.pages.lock().get(&page).copied()
        }

        fn is_empty(&self) -> bool {
            self.pages.lock().is_empty()
        }
    }

    const R: IommuPerms = IommuPerms::PERM_READ;
    const W: IommuPerms = IommuPerms::PERM_WRITE;
    const X: IommuPerms = IommuPerms::PERM_EXECUTE;

    /// MK-01. A READ grant and a WRITE grant of one page, and the WRITE one
    /// ends: the device keeps READ and loses WRITE. The page used to keep
    /// the union for as long as any grant named it, so the device could
    /// still write a buffer only pinned for reading.
    #[test]
    fn the_write_a_finished_grant_gave_goes_with_it() {
        with_window(|vmo, paddr| {
            let domain = exact(8);
            let iommu = Iommu::with_domain(domain.clone());
            let read = iommu.map_contiguous(vmo.clone(), 0, PAGE_SIZE, R).unwrap();
            let write = iommu.map_contiguous(vmo, 0, PAGE_SIZE, W).unwrap();
            assert_eq!(domain.at(paddr), Some(MMUFlags::READ | MMUFlags::WRITE));
            assert!(iommu.unmap(write.0, write.1, W));
            assert_eq!(
                domain.at(paddr),
                Some(MMUFlags::READ),
                "READ stays, WRITE goes"
            );
            assert_eq!(
                *domain.rewrites.lock(),
                1,
                "narrowed in place, with its flush"
            );
            assert!(iommu.unmap(read.0, read.1, R));
            assert!(domain.is_empty());
            assert_eq!(iommu.granted_pages(), 0);
        });
    }

    /// The same the other way round: READ ends, WRITE stays.
    #[test]
    fn the_read_a_finished_grant_gave_goes_with_it() {
        with_window(|vmo, paddr| {
            let domain = exact(8);
            let iommu = Iommu::with_domain(domain.clone());
            let read = iommu.map_contiguous(vmo.clone(), 0, PAGE_SIZE, R).unwrap();
            let write = iommu.map_contiguous(vmo, 0, PAGE_SIZE, W).unwrap();
            assert!(iommu.unmap(read.0, read.1, R));
            assert_eq!(domain.at(paddr), Some(MMUFlags::WRITE));
            assert!(iommu.unmap(write.0, write.1, W));
            assert!(domain.is_empty());
        });
    }

    /// Three grants with three different accesses, taken back in the
    /// reverse order and then in the order they came: at every step the
    /// page holds exactly what the live ones add up to.
    #[test]
    fn three_grants_leave_exactly_what_the_live_ones_ask_for() {
        for reverse in [true, false] {
            with_window(|vmo, paddr| {
                let domain = exact(8);
                let iommu = Iommu::with_domain(domain.clone());
                let all = [R, W, X];
                let grants: Vec<_> = all
                    .iter()
                    .map(|&p| iommu.map_contiguous(vmo.clone(), 0, PAGE_SIZE, p).unwrap())
                    .collect();
                assert_eq!(
                    domain.at(paddr),
                    Some(MMUFlags::all() & commit_flags(IommuPerms::all()))
                );
                let mut live: Vec<usize> = (0..3).collect();
                let order: Vec<usize> = if reverse {
                    alloc::vec![2, 1, 0]
                } else {
                    alloc::vec![0, 1, 2]
                };
                for i in order {
                    assert!(iommu.unmap(grants[i].0, grants[i].1, all[i]));
                    live.retain(|&j| j != i);
                    let want = live
                        .iter()
                        .fold(MMUFlags::empty(), |f, &j| f | commit_flags(all[j]));
                    let got = domain.at(paddr);
                    if live.is_empty() {
                        assert_eq!(got, None, "reverse={reverse}");
                    } else {
                        assert_eq!(got, Some(want), "reverse={reverse}, live={live:?}");
                    }
                }
                assert_eq!(iommu.granted_pages(), 0);
            });
        }
    }

    /// Grants that overlap in part: READ over pages 0-2, WRITE over 1-3.
    /// When WRITE ends, 0-2 are READ and 3 is out; when READ ends, nothing.
    #[test]
    fn overlapping_grants_narrow_only_the_pages_they_share() {
        with_window(|vmo, paddr| {
            let page = |i: usize| paddr + i * PAGE_SIZE;
            let domain = exact(8);
            let iommu = Iommu::with_domain(domain.clone());
            let read = iommu
                .map_contiguous(vmo.clone(), 0, 3 * PAGE_SIZE, R)
                .unwrap();
            let write = iommu
                .map_contiguous(vmo, PAGE_SIZE, 3 * PAGE_SIZE, W)
                .unwrap();
            let rw = MMUFlags::READ | MMUFlags::WRITE;
            assert_eq!(
                (0..4).map(|i| domain.at(page(i))).collect::<Vec<_>>(),
                [
                    Some(MMUFlags::READ),
                    Some(rw),
                    Some(rw),
                    Some(MMUFlags::WRITE)
                ]
            );
            assert!(iommu.unmap(write.0, write.1, W));
            assert_eq!(
                (0..4).map(|i| domain.at(page(i))).collect::<Vec<_>>(),
                [
                    Some(MMUFlags::READ),
                    Some(MMUFlags::READ),
                    Some(MMUFlags::READ),
                    None
                ]
            );
            assert!(iommu.unmap(read.0, read.1, R));
            assert!(domain.is_empty());
        });
    }

    /// MK-02. A WRITE grant over page A (held READ by another grant) and
    /// page B fails at B: A goes back to READ alone, B is not in the
    /// domain, and the READ grant still ends cleanly. The rollback used to
    /// leave A as the failed grant had widened it, READ and WRITE, while
    /// `zx_bti_pin` answered an error.
    #[test]
    fn a_failed_grant_puts_back_the_accesses_it_widened() {
        with_window(|vmo, paddr| {
            let (a, b) = (paddr, paddr + PAGE_SIZE);
            let domain = exact(1);
            let iommu = Iommu::with_domain(domain.clone());
            let read = iommu.map_contiguous(vmo.clone(), 0, PAGE_SIZE, R).unwrap();
            assert_eq!(
                iommu.map_contiguous(vmo.clone(), 0, 2 * PAGE_SIZE, W).err(),
                Some(ZxError::NO_RESOURCES)
            );
            assert_eq!(
                domain.at(a),
                Some(MMUFlags::READ),
                "A as the READ grant left it"
            );
            assert_eq!(domain.at(b), None, "B never reachable");
            assert_eq!(iommu.granted_pages(), 1);
            // The logical state matches: a second try with room succeeds
            // and its end leaves READ alone again.
            *domain.room.lock() = 4;
            let write = iommu.map_contiguous(vmo, 0, 2 * PAGE_SIZE, W).unwrap();
            assert_eq!(domain.at(a), Some(MMUFlags::READ | MMUFlags::WRITE));
            assert!(iommu.unmap(write.0, write.1, W));
            assert_eq!(domain.at(a), Some(MMUFlags::READ));
            assert_eq!(domain.at(b), None);
            assert!(iommu.unmap(read.0, read.1, R));
            assert!(domain.is_empty());
        });
    }

    /// A rollback whose rewrite fails takes the page out rather than leave
    /// it wider than the grants that hold it (fail closed), and the next
    /// grant over it puts it back.
    #[test]
    fn a_rollback_that_cannot_rewrite_takes_the_page_out() {
        with_window(|vmo, paddr| {
            let domain = exact(1);
            let iommu = Iommu::with_domain(domain.clone());
            let read = iommu.map_contiguous(vmo.clone(), 0, PAGE_SIZE, R).unwrap();
            *domain.refuse_rewrites.lock() = true;
            assert!(iommu
                .map_contiguous(vmo.clone(), 0, 2 * PAGE_SIZE, W)
                .is_err());
            assert_eq!(domain.at(paddr), None, "out, not READ and WRITE");
            *domain.refuse_rewrites.lock() = false;
            let again = iommu.map_contiguous(vmo, 0, PAGE_SIZE, R).unwrap();
            assert_eq!(
                domain.at(paddr),
                Some(MMUFlags::READ),
                "back for its grants"
            );
            assert!(iommu.unmap(again.0, again.1, R));
            assert_eq!(domain.at(paddr), Some(MMUFlags::READ));
            assert!(iommu.unmap(read.0, read.1, R));
            assert!(domain.is_empty());
        });
    }

    /// A narrowing that fails takes the page out too: the device loses
    /// READ until the next grant, never keeps the WRITE that ended.
    #[test]
    fn a_narrowing_that_fails_takes_the_page_out() {
        with_window(|vmo, paddr| {
            let domain = exact(8);
            let iommu = Iommu::with_domain(domain.clone());
            let _read = iommu.map_contiguous(vmo.clone(), 0, PAGE_SIZE, R).unwrap();
            let write = iommu.map_contiguous(vmo, 0, PAGE_SIZE, W).unwrap();
            *domain.refuse_rewrites.lock() = true;
            assert!(iommu.unmap(write.0, write.1, W));
            assert_eq!(domain.at(paddr), None);
            assert_eq!(iommu.granted_pages(), 1, "the READ grant still names it");
        });
    }

    /// Two grants of the same access: the first to end changes nothing in
    /// the hardware, no rewrite and no flush.
    #[test]
    fn a_grant_that_ends_under_an_equal_one_rewrites_nothing() {
        with_window(|vmo, paddr| {
            let domain = exact(8);
            let iommu = Iommu::with_domain(domain.clone());
            let first = iommu.map_contiguous(vmo.clone(), 0, PAGE_SIZE, W).unwrap();
            let _second = iommu.map_contiguous(vmo, 0, PAGE_SIZE, W).unwrap();
            assert!(iommu.unmap(first.0, first.1, W));
            assert_eq!(domain.at(paddr), Some(MMUFlags::WRITE));
            assert_eq!(*domain.rewrites.lock(), 0);
        });
    }

    /// The permission bits are the ones `ZX_BTI_PERM_*` names. Nothing links
    /// them to the options word of `zx_bti_pin` but these three numbers:
    /// `BtiOptions::to_iommu_perms` copies the bits over one at a time, in
    /// another crate, by name on both sides.
    #[test]
    fn the_permission_bits_are_the_ones_the_abi_names() {
        assert_eq!(IommuPerms::PERM_READ.bits(), 1 << 0);
        assert_eq!(IommuPerms::PERM_WRITE.bits(), 1 << 1);
        assert_eq!(IommuPerms::PERM_EXECUTE.bits(), 1 << 2);
        assert_eq!(IommuPerms::all().bits(), 0b111);
    }

    /// What this dummy IOMMU says about itself: the unit `map_into_iommu`
    /// walks a scattered pin in, and the two numbers `ZX_INFO_BTI` reports.
    #[test]
    fn the_dummy_iommu_answers_one_page_of_contiguity_and_every_address() {
        let iommu = Iommu::create();
        assert!(iommu.is_valid_bus_txn_id());
        assert_eq!(iommu.minimum_contiguity(), PAGE_SIZE);
        assert_eq!(iommu.aspace_size(), usize::MAX);
    }

    /// A mapping with no permission bits at all is refused by both calls. A
    /// device address the device may neither read nor write is the caller's
    /// mistake, and `zx_bti_pin` lets an options word through with no
    /// permissions in it.
    #[test]
    fn a_map_with_no_permissions_is_invalid_args_from_either_call() {
        let vmo = VmObject::new_paged(1);
        let iommu = Iommu::create();
        assert_eq!(
            iommu
                .map(vmo.clone(), 0, PAGE_SIZE, IommuPerms::empty())
                .err(),
            Some(ZxError::INVALID_ARGS),
        );
        assert_eq!(
            iommu
                .map_contiguous(vmo, 0, PAGE_SIZE, IommuPerms::empty())
                .err(),
            Some(ZxError::INVALID_ARGS),
        );
    }

    /// A window that ends on the object's last byte is inside it.
    /// `check_window` is the only bound either call has, and the comparison
    /// that decides "inside" is the one an off-by-one turns into "the last
    /// page of every buffer cannot be pinned".
    #[test]
    fn a_window_that_ends_on_the_last_byte_is_inside_the_object() {
        let vmo = VmObject::new_paged(4);
        let iommu = Iommu::create();
        assert!(iommu
            .map(vmo.clone(), 3 * PAGE_SIZE, PAGE_SIZE, IommuPerms::PERM_READ)
            .is_ok());
        assert!(iommu
            .map_contiguous(vmo.clone(), 0, 4 * PAGE_SIZE, IommuPerms::PERM_READ)
            .is_ok());
        // And one byte further out is not.
        assert_eq!(
            iommu
                .map(vmo, 3 * PAGE_SIZE, PAGE_SIZE + 1, IommuPerms::PERM_READ)
                .err(),
            Some(ZxError::INVALID_ARGS),
        );
    }

    /// `map` answers the frame of the page the offset falls in, and a length
    /// in bytes rounded up to whole pages. The offset goes into
    /// `commit_page`, which takes a page *index*: handing it the byte offset
    /// answers for a page that far along in page units, which is the bug
    /// `map_contiguous` had.
    #[test]
    fn map_at_an_offset_answers_that_page_and_a_length_in_bytes() {
        let vmo = VmObject::new_paged(4);
        // Committed first, which is what the pin does before it maps anything:
        // a read fault on an untouched page answers a shared zero page that
        // the object does not own, and comparing that with `committed_paddr`
        // compares with `None`.
        vmo.commit(0, 4 * PAGE_SIZE).unwrap();
        let (addr, len) = Iommu::create()
            .map(vmo.clone(), 2 * PAGE_SIZE, PAGE_SIZE, IommuPerms::PERM_READ)
            .unwrap();
        assert_eq!(Some(addr), vmo.committed_paddr(2));
        assert_ne!(
            Some(addr),
            vmo.committed_paddr(0),
            "the page the offset falls in, not the object's first one",
        );
        assert_eq!(len, PAGE_SIZE, "a paged object goes one page per call");

        with_window(|window, paddr| {
            // A physical window is mapped in one go, so its length is the
            // whole request rounded up -- in bytes, not in pages.
            let (addr, len) = Iommu::create()
                .map(window, PAGE_SIZE, PAGE_SIZE + 1, IommuPerms::PERM_READ)
                .unwrap();
            assert_eq!(addr, paddr + PAGE_SIZE);
            assert_eq!(len, 2 * PAGE_SIZE);
        });
    }

    /// A write permission reaches the commit as a write fault and a read
    /// permission does not, and that is the whole difference between the two:
    /// a read fault on an untouched page answers a shared zero page and
    /// commits nothing, so the address the device is handed is not a frame the
    /// object owns -- and the next read fault answers a different one again. A
    /// write fault is what makes the page real. This is why the pin commits
    /// the range before it maps it, and why the permissions have to arrive
    /// here rather than being dropped on the way.
    #[test]
    fn a_writable_mapping_commits_the_page_and_a_read_only_one_does_not() {
        let vmo = VmObject::new_paged(2);
        let read_only = Iommu::create()
            .map(vmo.clone(), 0, PAGE_SIZE, IommuPerms::PERM_READ)
            .unwrap()
            .0;
        assert_eq!(
            vmo.committed_paddr(0),
            None,
            "a read fault left the page untouched",
        );

        let writable = Iommu::create()
            .map(vmo.clone(), 0, PAGE_SIZE, IommuPerms::PERM_WRITE)
            .unwrap()
            .0;
        assert_eq!(Some(writable), vmo.committed_paddr(0));
        assert_ne!(
            read_only, writable,
            "the read-only address was not the frame the object ended up with",
        );

        // `map_contiguous` commits through the same permissions -- it used to
        // pass none at all.
        let other = VmObject::new_paged(2);
        let writable = Iommu::create()
            .map_contiguous(other.clone(), PAGE_SIZE, PAGE_SIZE, IommuPerms::PERM_WRITE)
            .unwrap()
            .0;
        assert_eq!(Some(writable), other.committed_paddr(1));
        assert_eq!(other.committed_paddr(0), None, "and only that page");
    }
}
