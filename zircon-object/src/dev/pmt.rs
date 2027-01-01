use {
    super::*,
    crate::object::*,
    crate::vm::*,
    alloc::{
        sync::{Arc, Weak},
        vec,
        vec::Vec,
    },
};

/// Pinned Memory Token.
///
/// It will pin memory on construction and unpin on drop.
pub struct PinnedMemoryToken {
    base: KObjectBase,
    bti: Weak<BusTransactionInitiator>,
    vmo: Arc<VmObject>,
    offset: usize,
    size: usize,
    mapped_addrs: Vec<DevVAddr>,
    /// What the IOMMU granted for this pin, run by run as it answered, and
    /// the IOMMU that granted it: it outlives the initiator, so the grant can
    /// be taken back whenever the token goes. The accesses it was granted
    /// go back with it: a page another pin shares keeps only what that one
    /// asked for.
    grants: Vec<(DevVAddr, usize)>,
    perms: IommuPerms,
    iommu: Arc<Iommu>,
}

impl_kobject!(PinnedMemoryToken);

impl Drop for PinnedMemoryToken {
    fn drop(&mut self) {
        // The device loses the pages before they are unpinned: once unpinned
        // they may be decommitted and handed to someone else, and a device
        // that could still write them would write that someone's memory.
        // This is what makes `zx_pmt_unpin` safe while the device is live.
        let mut confirmed = true;
        for &(addr, len) in &self.grants {
            confirmed &= self.iommu.unmap(addr, len, self.perms);
        }
        if !confirmed {
            // The IOMMU never said the device lost them: they stay pinned,
            // and the object alive, for good. Unpinned, they would be
            // decommitted and handed to somebody the device may still
            // write to.
            error!(
                "iommu: a pin's pages were never confirmed out of the device's reach; \
                 kept pinned for good (off={:#x}, len={:#x})",
                self.offset, self.size,
            );
            core::mem::forget(self.vmo.clone());
            return;
        }
        if self.vmo.is_paged() {
            // Closing a handle has nobody to report to. What used to reach this
            // was a `zx_vmo_op_range` decommit of the pinned range, which the
            // VMO now refuses; a kernel panic is still not how a hole here
            // should be announced, so it goes to the log loudly instead.
            if let Err(err) = self.vmo.unpin(self.offset, self.size) {
                error!(
                    "unpinning a dropped memory token answered {:?} (off={:#x}, len={:#x})",
                    err, self.offset, self.size,
                );
            }
        }
    }
}

impl PinnedMemoryToken {
    /// Create a `PinnedMemoryToken` by `BusTransactionInitiator`.
    pub(crate) fn create(
        bti: &Arc<BusTransactionInitiator>,
        vmo: Arc<VmObject>,
        perms: IommuPerms,
        offset: usize,
        size: usize,
    ) -> ZxResult<Arc<Self>> {
        // A pin starts and ends on a page. `map_into_iommu` does not check
        // that, it *asserts* it -- a size that is not a whole number of the
        // runs of contiguity the IOMMU guarantees -- and an assert in a kernel
        // object reached from a syscall is a kernel panic. The only guard for
        // it lived in `sys_bti_pin`, two crates away, which is where the
        // alignment guard for `zx_vmo_create_contiguous` lived too until an
        // unguarded path turned out to reach the panic. `vmo.pin` answers
        // `BAD_STATE` for an unaligned range whose last page is not committed,
        // which hides this most of the time; a buffer that is already
        // committed walks past it and into the assert.
        if !page_aligned(offset) || !page_aligned(size) {
            return Err(ZxError::INVALID_ARGS);
        }
        if vmo.is_paged() {
            vmo.commit(offset, size)?;
            vmo.pin(offset, size)?;
        }
        // No token exists yet to undo the pin from `Drop`, so a mapping the
        // IOMMU refuses (no permissions, a window it cannot commit) has to
        // give the pages back here. It used to leave them pinned for the
        // life of the object: no decommit or resize ever succeeded again.
        let iommu = bti.iommu();
        let (mapped_addrs, grants) = Self::map_into_iommu(&iommu, vmo.clone(), offset, size, perms)
            .inspect_err(|err| {
                if *err == ZxError::IO {
                    // Taken back but never confirmed out of the device's
                    // reach: kept pinned for good, as a token's are.
                    error!(
                        "iommu: a refused pin was never confirmed out of the device's reach; \
                         kept pinned for good (off={offset:#x}, len={size:#x})"
                    );
                    core::mem::forget(vmo.clone());
                } else if vmo.is_paged() {
                    vmo.unpin(offset, size).ok();
                }
            })?;
        Ok(Arc::new(PinnedMemoryToken {
            base: KObjectBase::new(),
            bti: Arc::downgrade(bti),
            vmo,
            offset,
            size,
            mapped_addrs,
            grants,
            perms,
            iommu,
        }))
    }

    /// Used during initialization to set up the IOMMU state for this PMT:
    /// the addresses to hand on, and the runs granted, to take back when the
    /// token goes. A run the IOMMU refuses takes back the ones before it.
    #[allow(clippy::type_complexity)]
    fn map_into_iommu(
        iommu: &Arc<Iommu>,
        vmo: Arc<VmObject>,
        offset: usize,
        size: usize,
        perms: IommuPerms,
    ) -> ZxResult<(Vec<DevVAddr>, Vec<(DevVAddr, usize)>)> {
        if vmo.is_contiguous() {
            let (vaddr, mapped_len) = iommu.map_contiguous(vmo, offset, size, perms)?;
            Ok((vec![vaddr], vec![(vaddr, mapped_len)]))
        } else {
            assert_eq!(size % iommu.minimum_contiguity(), 0);
            let mut mapped_addrs: Vec<DevVAddr> = Vec::new();
            let mut grants: Vec<(DevVAddr, usize)> = Vec::new();
            let mut remaining = size;
            let mut cur_offset = offset;
            while remaining > 0 {
                let (mut vaddr, mapped_len) =
                    match iommu.map(vmo.clone(), cur_offset, remaining, perms) {
                        Ok(granted) => granted,
                        Err(err) => {
                            let mut confirmed = err != ZxError::IO;
                            for &(addr, len) in &grants {
                                confirmed &= iommu.unmap(addr, len, perms);
                            }
                            // `IO`: some of it may still be in the
                            // device's reach (see `create`).
                            return Err(if confirmed { err } else { ZxError::IO });
                        }
                    };
                grants.push((vaddr, mapped_len));
                assert_eq!(mapped_len % iommu.minimum_contiguity(), 0);
                for _ in 0..mapped_len / iommu.minimum_contiguity() {
                    mapped_addrs.push(vaddr);
                    vaddr += iommu.minimum_contiguity();
                }
                remaining -= mapped_len;
                cur_offset += mapped_len;
            }
            Ok((mapped_addrs, grants))
        }
    }

    /// Encode the mapped addresses.
    pub fn encode_addrs(
        &self,
        compress_results: bool,
        contiguous: bool,
    ) -> ZxResult<Vec<DevVAddr>> {
        let iommu = self.bti.upgrade().unwrap().iommu();
        if compress_results {
            if self.vmo.is_contiguous() {
                let num_addrs = ceil(self.size, iommu.minimum_contiguity());
                let min_contig = iommu.minimum_contiguity();
                let base = self.mapped_addrs[0];
                Ok((0..num_addrs).map(|i| base + min_contig * i).collect())
            } else {
                Ok(self.mapped_addrs.clone())
            }
        } else if contiguous {
            if !self.vmo.is_contiguous() {
                Err(ZxError::INVALID_ARGS)
            } else {
                Ok(vec![self.mapped_addrs[0]])
            }
        } else {
            let min_contig = if self.vmo.is_contiguous() {
                self.size
            } else {
                iommu.minimum_contiguity()
            };
            let num_pages = self.size / PAGE_SIZE;
            let mut encoded_addrs: Vec<DevVAddr> = Vec::new();
            for base in &self.mapped_addrs {
                let mut addr = *base;
                while addr < base + min_contig && encoded_addrs.len() < num_pages {
                    encoded_addrs.push(addr);
                    addr += PAGE_SIZE; // not sure ...
                }
            }
            Ok(encoded_addrs)
        }
    }

    /// Whether `len` bytes from `addr` lie in one contiguous run of this
    /// pin: the whole pin for a contiguous VMO, one run of `min_contig`
    /// bytes otherwise. An empty range is in none.
    pub(super) fn covers(&self, min_contig: usize, addr: DevVAddr, len: usize) -> bool {
        let Some(end) = addr.checked_add(len) else {
            return false;
        };
        let run = if self.vmo.is_contiguous() {
            self.size
        } else {
            min_contig
        };
        len > 0
            && self
                .mapped_addrs
                .iter()
                .any(|&base| addr >= base && end <= base + run)
    }

    /// For a pin of a contiguous VMO that [`Self::covers`] `len` bytes from
    /// `addr`: the VMO, and the offset in it of `addr`.
    pub(super) fn contiguous_at(
        &self,
        min_contig: usize,
        addr: DevVAddr,
        len: usize,
    ) -> Option<(Arc<VmObject>, usize)> {
        if !self.vmo.is_contiguous() || !self.covers(min_contig, addr, len) {
            return None;
        }
        let base = *self.mapped_addrs.first()?;
        Some((self.vmo.clone(), self.offset + (addr - base)))
    }

    /// Unpin pages and revoke device access to them.
    pub fn unpin(&self) {
        if let Some(bti) = self.bti.upgrade() {
            bti.release_pmt(self.base.id);
        }
    }
}

#[cfg(test)]
mod tests {
    //! A pinned memory token is the kernel's promise to a device that a buffer
    //! stays where the IOMMU was told it is, from `zx_bti_pin` until the token
    //! goes. These measure that promise from the token's end.
    use super::*;
    use crate::dev::{BusTransactionInitiator, Iommu, IommuPerms};

    fn pinned_page() -> (Arc<VmObject>, Arc<BusTransactionInitiator>) {
        let vmo = VmObject::new_paged_with_resizable(true, 2);
        vmo.commit(0, 2 * PAGE_SIZE).unwrap();
        let bti = BusTransactionInitiator::create(Iommu::create(), 0);
        (vmo, bti)
    }

    #[test]
    /// The sequence a driver runs: pin a buffer, hand it to the device, let
    /// the token go when the transfer is done. What used to fit in between --
    /// a `zx_vmo_op_range` decommit of the pinned range, which nothing
    /// refused -- gave the frame back to the allocator with the IOMMU still
    /// pointing at it, and then the `unpin` on the way out panicked the kernel
    /// looking for a page that was no longer there.
    fn a_decommit_cannot_pull_the_pages_out_from_under_a_token() {
        let (vmo, bti) = pinned_page();
        let pmt = bti
            .pin(vmo.clone(), 0, PAGE_SIZE, IommuPerms::PERM_READ)
            .unwrap();
        assert_eq!(
            Arc::strong_count(&pmt),
            2,
            "the initiator keeps its own reference to the token",
        );

        assert_eq!(vmo.decommit(0, PAGE_SIZE), Err(ZxError::BAD_STATE));
        // Only a shrink that would take the pinned page away is refused, as
        // in Zircon's `VmCowPages::ResizeLocked`; trimming page 1 is not.
        assert_eq!(vmo.set_len(0), Err(ZxError::BAD_STATE));
        assert_eq!(
            vmo.committed_pages_in_range(0, 1),
            1,
            "the page the device was given is not the page it has",
        );

        // Letting the token go puts the pages back in play, and closing the
        // handle is the quiet half of that.
        pmt.unpin();
        assert_eq!(Arc::strong_count(&pmt), 1, "the initiator let it go");
        drop(pmt);
        vmo.decommit(0, PAGE_SIZE).unwrap();
        assert_eq!(vmo.committed_pages_in_range(0, 1), 0);
        vmo.set_len(PAGE_SIZE).unwrap();
    }

    #[test]
    /// The pin covers the range it was asked for and no more: the page next to
    /// it is free to go while the token is alive, and the one it holds is the
    /// one it was given rather than the first page of the object.
    fn the_pin_ends_where_the_token_says_it_does() {
        let (vmo, bti) = pinned_page();
        let pmt = bti
            .pin(vmo.clone(), PAGE_SIZE, PAGE_SIZE, IommuPerms::PERM_READ)
            .unwrap();
        vmo.decommit(0, PAGE_SIZE).unwrap();
        assert_eq!(vmo.committed_pages_in_range(0, 2), 1);
        assert_eq!(vmo.decommit(PAGE_SIZE, PAGE_SIZE), Err(ZxError::BAD_STATE));

        pmt.unpin();
        drop(pmt);
        vmo.decommit(PAGE_SIZE, PAGE_SIZE).unwrap();
        assert_eq!(vmo.committed_pages_in_range(0, 2), 0);
    }

    #[test]
    /// A pin the IOMMU refuses is no pin at all: `zx_bti_pin` with no
    /// permission bits answers `INVALID_ARGS`, and the pages it had pinned on
    /// the way in are free again. They used to stay pinned with no token to
    /// let them go, so the buffer could never be decommitted or resized.
    fn a_pin_the_iommu_refuses_leaves_nothing_pinned() {
        let (vmo, bti) = pinned_page();
        assert_eq!(
            bti.pin(vmo.clone(), 0, PAGE_SIZE, IommuPerms::empty())
                .err(),
            Some(ZxError::INVALID_ARGS)
        );
        vmo.decommit(0, PAGE_SIZE).unwrap();
        vmo.set_len(PAGE_SIZE).unwrap();
    }

    #[test]
    /// A pin whose addresses will not fit what the caller has room for is no
    /// pin at all. The bug lived in the syscall layer: `zx_bti_pin` pinned
    /// first and counted after, so a caller that got `addrs_count` wrong
    /// answered `INVALID_ARGS` with the pages still pinned and the token in the
    /// initiator's list with no handle to it. The buffer could then never be
    /// decommitted or resized, and the only way out needed a right on the
    /// initiator that a caller holding `MAP` need not have.
    fn a_pin_the_caller_has_no_room_for_leaves_nothing_pinned() {
        let (vmo, bti) = pinned_page();
        for asked in [0usize, 1, 3, 17] {
            assert_eq!(
                bti.pin_and_encode(
                    vmo.clone(),
                    0,
                    2 * PAGE_SIZE,
                    IommuPerms::PERM_READ,
                    false,
                    false,
                    asked,
                )
                .err(),
                Some(ZxError::INVALID_ARGS),
                "room for {} addresses was accepted for a two-page pin",
                asked
            );
            assert_eq!(
                vmo.decommit(0, 2 * PAGE_SIZE),
                Ok(()),
                "the pages of a refused pin are still pinned"
            );
            vmo.commit(0, 2 * PAGE_SIZE).unwrap();
        }
        // The count the pin really needs is served, and then it holds.
        let (pmt, addrs) = bti
            .pin_and_encode(
                vmo.clone(),
                0,
                2 * PAGE_SIZE,
                IommuPerms::PERM_READ,
                false,
                false,
                2,
            )
            .unwrap();
        assert_eq!(addrs.len(), 2);
        assert_eq!(vmo.decommit(0, PAGE_SIZE), Err(ZxError::BAD_STATE));
        pmt.unpin();
        drop(pmt);
        vmo.decommit(0, 2 * PAGE_SIZE).unwrap();
    }

    #[test]
    /// An encoding the options make impossible undoes its pin too: asking for
    /// one contiguous address from a paged object is the caller's error, and
    /// used to be the caller's error with the pages pinned.
    fn an_encoding_the_options_forbid_leaves_nothing_pinned() {
        let (vmo, bti) = pinned_page();
        assert_eq!(
            bti.pin_and_encode(
                vmo.clone(),
                0,
                2 * PAGE_SIZE,
                IommuPerms::PERM_READ,
                false,
                true,
                1,
            )
            .err(),
            Some(ZxError::INVALID_ARGS)
        );
        assert_eq!(
            vmo.decommit(0, 2 * PAGE_SIZE),
            Ok(()),
            "the pages of a refused pin are still pinned"
        );
        vmo.set_len(PAGE_SIZE).unwrap();
    }

    #[test]
    /// Two tokens over the same page hold it until both are gone.
    fn a_page_stays_pinned_until_the_last_token_lets_go() {
        let (vmo, bti) = pinned_page();
        let first = bti
            .pin(vmo.clone(), 0, PAGE_SIZE, IommuPerms::PERM_READ)
            .unwrap();
        let second = bti
            .pin(vmo.clone(), 0, PAGE_SIZE, IommuPerms::PERM_WRITE)
            .unwrap();
        first.unpin();
        drop(first);
        assert_eq!(vmo.decommit(0, PAGE_SIZE), Err(ZxError::BAD_STATE));
        second.unpin();
        drop(second);
        vmo.decommit(0, PAGE_SIZE).unwrap();
    }

    /// A scattered buffer of `n` pages and an initiator to pin it with.
    fn pinned_pages(n: usize) -> (Arc<VmObject>, Arc<BusTransactionInitiator>) {
        let vmo = VmObject::new_paged_with_resizable(true, n);
        vmo.commit(0, n * PAGE_SIZE).unwrap();
        let bti = BusTransactionInitiator::create(Iommu::create(), 0);
        (vmo, bti)
    }

    /// Every address of the pin, in order, as it comes out of
    /// `pin_and_encode`. A token released on the way out so the pages go back
    /// in play.
    fn addrs_of(
        bti: &Arc<BusTransactionInitiator>,
        vmo: &Arc<VmObject>,
        offset: usize,
        size: usize,
        compress: bool,
        contiguous: bool,
        asked: usize,
    ) -> Vec<DevVAddr> {
        let (pmt, addrs) = bti
            .pin_and_encode(
                vmo.clone(),
                offset,
                size,
                IommuPerms::PERM_READ,
                compress,
                contiguous,
                asked,
            )
            .unwrap();
        pmt.unpin();
        addrs
    }

    #[test]
    /// What the device is handed for a scattered buffer is the frame of each
    /// pinned page, in the order the pages come. The walk that collects them
    /// asks the IOMMU for one page at a time and has to move along as it
    /// goes: reading the offset from the request instead of from the cursor
    /// hands over the first page's frame again and again, and the device then
    /// does the whole transfer into one page.
    fn the_addresses_handed_over_are_the_pinned_pages_in_order() {
        let (vmo, bti) = pinned_pages(3);
        let addrs = addrs_of(&bti, &vmo, 0, 3 * PAGE_SIZE, false, false, 3);
        assert_eq!(
            addrs,
            vec![
                vmo.committed_paddr(0).unwrap(),
                vmo.committed_paddr(1).unwrap(),
                vmo.committed_paddr(2).unwrap(),
            ],
        );
        vmo.decommit(0, 3 * PAGE_SIZE).unwrap();
    }

    #[test]
    /// A pin that does not start at the buffer's first page hands over the
    /// page it pinned, not the first one. The pin itself and the addresses
    /// come from two different walks of the same range, and only this says
    /// they agree about where the range starts.
    fn a_pin_at_an_offset_hands_over_the_page_it_pinned() {
        let (vmo, bti) = pinned_pages(3);
        let addrs = addrs_of(&bti, &vmo, PAGE_SIZE, 2 * PAGE_SIZE, false, false, 2);
        assert_eq!(
            addrs,
            vec![
                vmo.committed_paddr(1).unwrap(),
                vmo.committed_paddr(2).unwrap(),
            ],
        );
        vmo.decommit(0, 3 * PAGE_SIZE).unwrap();
    }

    #[test]
    /// A contiguous buffer is one range to the IOMMU: one call, one base
    /// address, and the device addresses are that base walked a page at a
    /// time. The stride is the whole pinned length for a contiguous buffer
    /// and one page for a scattered one, and reading it from the wrong side
    /// of that choice gives a contiguous pin exactly one address -- which
    /// then does not match the count the caller has room for, so the pin is
    /// refused rather than wrong.
    fn a_contiguous_buffer_is_mapped_once_and_walked_from_its_base() {
        let vmo = VmObject::new_contiguous(4, PAGE_SIZE_LOG2).unwrap();
        let bti = BusTransactionInitiator::create(Iommu::create(), 0);
        let walked = addrs_of(&bti, &vmo, PAGE_SIZE, 2 * PAGE_SIZE, false, false, 2);
        // Read after the pin: the pin is what commits the range.
        let base = vmo.committed_paddr(1).unwrap();
        assert_eq!(walked, vec![base, base + PAGE_SIZE]);
        assert_eq!(Some(base + PAGE_SIZE), vmo.committed_paddr(2));
        // And `ZX_BTI_CONTIGUOUS` asks for that base and nothing else.
        assert_eq!(
            addrs_of(&bti, &vmo, PAGE_SIZE, 2 * PAGE_SIZE, false, true, 1),
            vec![base],
        );
    }

    #[test]
    /// `ZX_BTI_COMPRESS` asks for one address per run of guaranteed
    /// contiguity. This IOMMU guarantees a page, so the compressed form is
    /// the same list as the plain one -- and that is the point: a buffer the
    /// device sees as one range still has to be described page by page, or
    /// the caller is handed fewer addresses than it has room for.
    fn a_compressed_encoding_is_one_address_per_run_of_contiguity() {
        let contiguous = VmObject::new_contiguous(4, PAGE_SIZE_LOG2).unwrap();
        let bti = BusTransactionInitiator::create(Iommu::create(), 0);
        let compressed = addrs_of(&bti, &contiguous, 0, 3 * PAGE_SIZE, true, false, 3);
        let base = contiguous.committed_paddr(0).unwrap();
        assert_eq!(
            compressed,
            vec![base, base + PAGE_SIZE, base + 2 * PAGE_SIZE],
        );

        // A scattered buffer is already one address per page, so compressing
        // it hands the list over as it stands.
        let (scattered, bti) = pinned_pages(3);
        let plain = addrs_of(&bti, &scattered, 0, 3 * PAGE_SIZE, false, false, 3);
        assert_eq!(
            addrs_of(&bti, &scattered, 0, 3 * PAGE_SIZE, true, false, 3),
            plain,
        );
        scattered.decommit(0, 3 * PAGE_SIZE).unwrap();
    }

    #[test]
    /// The pin commits the range it is about to pin, and that is the range it
    /// was asked for. `zx_bti_pin` works on a buffer nobody has touched yet --
    /// the pages are demand-allocated by the commit on the way in -- so
    /// committing the wrong range leaves `vmo.pin` looking for a frame that is
    /// not there. Every other test here commits the whole buffer first, which
    /// hides it, and it also hides the commit spilling outside the pin.
    fn a_pin_commits_the_range_it_pins_even_when_nothing_touched_it() {
        let vmo = VmObject::new_paged_with_resizable(true, 3);
        let bti = BusTransactionInitiator::create(Iommu::create(), 0);
        assert_eq!(
            vmo.committed_pages_in_range(0, 3),
            0,
            "nothing is committed yet",
        );

        let (pmt, addrs) = bti
            .pin_and_encode(
                vmo.clone(),
                PAGE_SIZE,
                2 * PAGE_SIZE,
                IommuPerms::PERM_READ,
                false,
                false,
                2,
            )
            .unwrap();
        assert_eq!(
            addrs,
            vec![
                vmo.committed_paddr(1).unwrap(),
                vmo.committed_paddr(2).unwrap(),
            ],
        );
        assert_eq!(
            vmo.committed_pages_in_range(0, 1),
            0,
            "the page outside the pin was left alone",
        );

        pmt.unpin();
        drop(pmt);
        vmo.decommit(PAGE_SIZE, 2 * PAGE_SIZE).unwrap();
    }

    #[test]
    /// A pin has to start and end on a page. `map_into_iommu` does not check
    /// that, it *asserts* it, and an assert in a kernel object reached from a
    /// syscall is a kernel panic. `zx_bti_pin` checks the alignment itself,
    /// two crates away, and `vmo.pin` answers `BAD_STATE` for an unaligned
    /// range whose last page is not committed -- but a buffer that is already
    /// committed, which is every buffer a driver pins twice, walks past both
    /// and into the assert.
    fn a_pin_that_does_not_start_and_end_on_a_page_is_invalid_args() {
        let (vmo, bti) = pinned_page();
        for (offset, size) in [
            (0, PAGE_SIZE + 1),
            (0, PAGE_SIZE - 1),
            (1, PAGE_SIZE),
            (PAGE_SIZE - 1, PAGE_SIZE),
        ] {
            assert_eq!(
                bti.pin(vmo.clone(), offset, size, IommuPerms::PERM_READ)
                    .err(),
                Some(ZxError::INVALID_ARGS),
                "pin(offset={:#x}, size={:#x})",
                offset,
                size,
            );
        }
        // And nothing of a refused pin is left behind.
        vmo.decommit(0, 2 * PAGE_SIZE).unwrap();
        vmo.set_len(PAGE_SIZE).unwrap();
    }

    #[test]
    /// A page can be pinned thirty-one times and no more, and the pin that
    /// does not fit is refused outright rather than half-taken. The count
    /// lives in the frame, so what saturates it is tokens over the same page,
    /// and the error `vmo.pin` answers is the only thing standing between a
    /// saturated count and a token that believes it holds a pin it does not.
    fn the_pin_that_does_not_fit_is_refused_and_leaves_the_count_alone() {
        let (vmo, bti) = pinned_page();
        let mut held = Vec::new();
        for n in 0..31 {
            held.push(
                bti.pin(vmo.clone(), 0, PAGE_SIZE, IommuPerms::PERM_READ)
                    .unwrap_or_else(|err| panic!("pin number {} answered {:?}", n + 1, err)),
            );
        }
        assert_eq!(
            bti.pin(vmo.clone(), 0, PAGE_SIZE, IommuPerms::PERM_READ)
                .err(),
            Some(ZxError::UNAVAILABLE),
        );

        // And the page comes back once the thirty-one that did fit let go,
        // which it would not if the refused one had left a count behind.
        for pmt in held.drain(..) {
            pmt.unpin();
        }
        vmo.decommit(0, PAGE_SIZE).unwrap();
    }
}

/// A pin through an IOMMU that translates: what the device can reach is
/// exactly what is pinned, from the pin until the token goes.
#[cfg(test)]
mod domain_tests {
    use super::*;
    use crate::dev::{BusTransactionInitiator, Iommu, IommuPerms};
    use alloc::collections::BTreeMap;
    use kernel_hal::{iommu::DmaDomain, HalError, HalResult, MMUFlags};
    use lock::Mutex;

    /// A domain that records each page the device may reach, and refuses
    /// maps once `refuse_after` pages are in it.
    #[derive(Default)]
    struct Recorder {
        pages: Mutex<BTreeMap<PhysAddr, MMUFlags>>,
        refuse_after: Option<usize>,
        /// Pages a map was refused at: the grant takes the whole failed
        /// run back, these included, which the hardware passes over.
        refused: Mutex<Vec<PhysAddr>>,
        /// The unit never confirms an invalidation.
        deaf: bool,
    }

    impl DmaDomain for Recorder {
        fn map(&self, paddr: PhysAddr, len: usize, flags: MMUFlags) -> HalResult {
            let mut pages = self.pages.lock();
            for page in (paddr..paddr + len).step_by(PAGE_SIZE) {
                if self.refuse_after.is_some_and(|n| pages.len() >= n) {
                    self.refused
                        .lock()
                        .extend((page..paddr + len).step_by(PAGE_SIZE));
                    return Err(HalError);
                }
                pages.insert(page, flags);
            }
            Ok(())
        }

        fn unmap(&self, paddr: PhysAddr, len: usize) -> bool {
            let mut pages = self.pages.lock();
            for page in (paddr..paddr + len).step_by(PAGE_SIZE) {
                assert!(
                    pages.remove(&page).is_some() || self.refused.lock().contains(&page),
                    "unmap of {:#x}, never mapped",
                    page
                );
            }
            !self.deaf
        }
    }

    fn translated(domain: &Arc<Recorder>) -> Arc<BusTransactionInitiator> {
        BusTransactionInitiator::create(Iommu::with_domain(domain.clone()), 0)
    }

    fn reachable(domain: &Recorder) -> Vec<PhysAddr> {
        domain.pages.lock().keys().copied().collect()
    }

    /// The device reaches the pinned pages and, once the token goes, none.
    #[test]
    fn a_pin_puts_its_pages_in_the_domain_and_the_unpin_takes_them_out() {
        let domain = Arc::new(Recorder::default());
        let bti = translated(&domain);
        let vmo = VmObject::new_paged(3);
        let pmt = bti
            .pin(vmo.clone(), 0, 3 * PAGE_SIZE, IommuPerms::PERM_WRITE)
            .unwrap();
        let addrs = pmt.encode_addrs(false, false).unwrap();
        assert_eq!(reachable(&domain), {
            let mut a = addrs.clone();
            a.sort();
            a
        });
        assert!(bti.iommu().is_translating());
        pmt.unpin();
        drop(pmt);
        assert!(reachable(&domain).is_empty(), "nothing left once unpinned");
        assert_eq!(bti.iommu().granted_pages(), 0);
    }

    /// A contiguous buffer, the kind every Rust driver pins, is one run.
    #[test]
    fn a_contiguous_pin_is_granted_and_taken_back_whole() {
        let domain = Arc::new(Recorder::default());
        let bti = translated(&domain);
        let vmo = VmObject::new_contiguous(4, crate::vm::PAGE_SIZE_LOG2).unwrap();
        let pmt = bti
            .pin(
                vmo,
                0,
                4 * PAGE_SIZE,
                IommuPerms::PERM_READ | IommuPerms::PERM_WRITE,
            )
            .unwrap();
        let base = pmt.encode_addrs(false, true).unwrap()[0];
        assert_eq!(
            reachable(&domain),
            (0..4).map(|i| base + i * PAGE_SIZE).collect::<Vec<_>>()
        );
        assert!(domain
            .pages
            .lock()
            .values()
            .all(|f| *f == MMUFlags::READ | MMUFlags::WRITE));
        pmt.unpin();
        drop(pmt);
        assert!(reachable(&domain).is_empty());
    }

    /// The map is an identity, so two pins of one page are one page in the
    /// domain: the first unpin must leave it to the second.
    #[test]
    fn a_page_pinned_twice_stays_reachable_until_the_second_unpin() {
        let domain = Arc::new(Recorder::default());
        let bti = translated(&domain);
        let vmo = VmObject::new_paged(2);
        let first = bti
            .pin(vmo.clone(), 0, 2 * PAGE_SIZE, IommuPerms::PERM_READ)
            .unwrap();
        let second = bti
            .pin(vmo.clone(), PAGE_SIZE, PAGE_SIZE, IommuPerms::PERM_WRITE)
            .unwrap();
        let shared = second.encode_addrs(false, false).unwrap()[0];
        assert_eq!(
            domain.pages.lock().get(&shared),
            Some(&(MMUFlags::READ | MMUFlags::WRITE)),
            "the second pin widened the page it shares"
        );
        first.unpin();
        drop(first);
        assert_eq!(reachable(&domain), [shared]);
        assert_eq!(
            domain.pages.lock().get(&shared),
            Some(&MMUFlags::WRITE),
            "and only with what the pin left on it asked for: the READ went with the first"
        );
        second.unpin();
        drop(second);
        assert!(reachable(&domain).is_empty());
    }

    /// A domain that cannot take the whole pin leaves nothing of it behind:
    /// no page reachable, none pinned (the buffer can be decommitted).
    #[test]
    fn a_pin_the_domain_refuses_leaves_nothing_mapped_or_pinned() {
        let domain = Arc::new(Recorder {
            refuse_after: Some(2),
            ..Default::default()
        });
        let bti = translated(&domain);
        let vmo = VmObject::new_paged(4);
        assert_eq!(
            bti.pin(vmo.clone(), 0, 4 * PAGE_SIZE, IommuPerms::PERM_WRITE)
                .err(),
            Some(ZxError::NO_RESOURCES)
        );
        assert!(reachable(&domain).is_empty());
        assert_eq!(bti.iommu().granted_pages(), 0);
        vmo.decommit(0, 4 * PAGE_SIZE)
            .expect("nothing is left pinned");
    }

    /// A token whose pages the unit never confirms out of the device's
    /// reach leaves them pinned: given back, they would be somebody else's
    /// memory that the device may still write.
    #[test]
    fn a_pin_the_unit_never_confirms_gone_stays_pinned_for_good() {
        let domain = Arc::new(Recorder {
            deaf: true,
            ..Default::default()
        });
        let bti = translated(&domain);
        let vmo = VmObject::new_paged(2);
        let pmt = bti
            .pin(vmo.clone(), 0, 2 * PAGE_SIZE, IommuPerms::PERM_WRITE)
            .unwrap();
        pmt.unpin();
        drop(pmt);
        assert_eq!(
            vmo.decommit(0, 2 * PAGE_SIZE),
            Err(ZxError::BAD_STATE),
            "the pages went back while the device may still reach them"
        );
        assert_eq!(vmo.committed_pages_in_range(0, 2), 2);
    }

    /// The same for a pin the domain refuses halfway, whose taking back is
    /// never confirmed: it fails, and what it had put in stays pinned.
    #[test]
    fn a_refused_pin_whose_taking_back_is_not_confirmed_stays_pinned() {
        let domain = Arc::new(Recorder {
            refuse_after: Some(1),
            deaf: true,
            ..Default::default()
        });
        let bti = translated(&domain);
        let vmo = VmObject::new_paged(2);
        assert_eq!(
            bti.pin(vmo.clone(), 0, 2 * PAGE_SIZE, IommuPerms::PERM_WRITE)
                .err(),
            Some(ZxError::IO)
        );
        assert_eq!(vmo.decommit(0, 2 * PAGE_SIZE), Err(ZxError::BAD_STATE));
    }

    /// A token whose handle is gone but which the initiator still holds is
    /// quarantined: still pinned, so still reachable, until released.
    #[test]
    fn a_quarantined_pin_stays_reachable_until_the_quarantine_is_released() {
        let domain = Arc::new(Recorder::default());
        let bti = translated(&domain);
        let vmo = VmObject::new_paged(1);
        drop(bti.pin(vmo, 0, PAGE_SIZE, IommuPerms::PERM_WRITE).unwrap());
        assert_eq!(reachable(&domain).len(), 1);
        bti.release_quarantine();
        assert!(reachable(&domain).is_empty());
    }
}
