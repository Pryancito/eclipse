//! `mmap(MAP_HUGETLB)`: anonymous memory in 2 MiB pages from the hugetlb
//! pool ([`linux_object::hugetlb`]), what `/proc/sys/vm/nr_hugepages` sets
//! aside.
//!
//! Linux's rules (`ksys_mmap_pgoff`, `hugetlb_get_unmapped_area`): only
//! anonymous memory here (no hugetlbfs, so a file is `EINVAL`), a
//! `MAP_HUGE_*` size other than 2 MiB is `EINVAL` (no such `hstate`), the
//! length is rounded up to whole huge pages, a fixed address must be on a
//! huge page (`EINVAL`), and a pool without enough free pages is `ENOMEM`.
//! The base of the mapping is on a huge page and each 2 MiB of it is one
//! physically contiguous page, mapped at once.

use super::*;
use linux_object::hugetlb::{self, HPAGE_SIZE};

/// `len` rounded up to whole huge pages, `None` past the address space.
pub(super) fn huge_len(len: usize) -> Option<usize> {
    len.checked_add(HPAGE_SIZE - 1)
        .map(|l| l & !(HPAGE_SIZE - 1))
}

/// What Linux refuses before it looks at the address space: a file
/// (`EINVAL`: no hugetlbfs), a size this pool does not have (`EINVAL`), a
/// zero length (`EINVAL`), one over the cap (`ENOMEM`), and a fixed address
/// off a huge page (`EINVAL`). The length a mapping covers, otherwise.
pub(super) fn hugetlb_args(addr: usize, len: usize, flags: usize) -> LxResult<usize> {
    if flags & MMAP_ANONYMOUS == 0 || !hugetlb::size_ok(flags) {
        return Err(LxError::EINVAL);
    }
    mmap_len_check(len)?;
    let len = huge_len(len).ok_or(LxError::ENOMEM)?;
    let placement = mmap_placement(MmapFlags::from_bits_truncate(flags));
    if placement != Placement::Hint && !addr.is_multiple_of(HPAGE_SIZE) {
        return Err(LxError::EINVAL);
    }
    Ok(len)
}

/// Where an anonymous mapping of a whole number of huge pages goes when the
/// caller named no address: on a huge page, as Linux places it
/// (`__get_unmapped_area` hands such a request to `thp_get_unmapped_area`
/// since 6.7). Only the address changes; the memory is the same demand-paged
/// anonymous memory. Programs count on it: liburing's `fixed-hugepage`
/// reserves 4 MiB and puts a huge page at its start with `MAP_FIXED`, which
/// a base off a huge page refuses. `None` (the region chooses as before)
/// for a hint, a `MAP_32BIT` request, any other length, or no aligned room.
pub(super) fn pmd_aligned_offset(
    vmar: &VmAddressRegion,
    addr: usize,
    len: usize,
    map_32bit: bool,
    task_max: usize,
) -> Option<usize> {
    if addr != 0 || map_32bit || len == 0 || !len.is_multiple_of(HPAGE_SIZE) {
        return None;
    }
    vmar.free_offset_aligned(len, HPAGE_SIZE, MMAP_MIN_ADDR, task_max)
        .ok()
}

impl Syscall<'_> {
    /// The `MAP_HUGETLB` arm of [`Self::mmap_map`], once the flags common to
    /// every mapping were judged.
    pub(super) async fn mmap_hugetlb(
        &self,
        addr: usize,
        len: usize,
        prot: MmapProt,
        flags: usize,
        shared: bool,
    ) -> SysResult {
        let len = hugetlb_args(addr, len, flags)?;
        let placement = mmap_placement(MmapFlags::from_bits_truncate(flags));
        if !hunter::check_mmap(
            self.zircon_process().id(),
            prot.contains(MmapProt::WRITE),
            prot.contains(MmapProt::EXEC),
        ) {
            return Err(LxError::EACCES);
        }
        let proc = self.zircon_process();
        let pid = proc.id();
        let vmar = proc.vmar();
        let task_max = self.task_max();
        if placement != Placement::Hint
            && addr
                .checked_add(len)
                .is_none_or(|end| end > task_max.min(vmar.end_addr()))
        {
            return Err(LxError::ENOMEM);
        }
        if placement != Placement::Hint
            && addr < MMAP_MIN_ADDR
            && !self
                .linux_process()
                .capable(linux_object::process::CAP_SYS_RAWIO)
        {
            return Err(LxError::EPERM);
        }
        self.wait_for_heap_room(MMAP_HEAP_COST).await;
        let mm = self.linux_process().aspace_lock();
        let _aspace = mm.lock();
        let in_vmar = addr >= vmar.addr()
            && addr
                .checked_add(len)
                .is_some_and(|end| end <= vmar.end_addr());
        if placement == Placement::FixedNoReplace && in_vmar && !vmar.range_is_free(addr, len) {
            return Err(LxError::EEXIST);
        }
        let overwrite = placement == Placement::Fixed;
        if overwrite {
            self.refuse_sealed(addr, len)?;
            hunter::check_munmap(pid, addr, len);
        }
        let replaced = overwrite.then_some((addr, addr.saturating_add(len)));
        self.as_rlimit_allows(&vmar, len, replaced)?;
        if !self.heap_reserve_is_ours() {
            mmap_heap_admit(len)?;
        }
        let pages = hugetlb::take(len / HPAGE_SIZE, shared)?;
        // A hint is taken when it is on a huge page and free; otherwise the
        // region places it, on a huge page.
        let base = match placement {
            Placement::Hint => mmap_offset(placement, addr, len, &vmar, task_max)
                .filter(|off| (vmar.addr() + off).is_multiple_of(HPAGE_SIZE))
                .map(Ok)
                .unwrap_or_else(|| {
                    vmar.free_offset_aligned(len, HPAGE_SIZE, MMAP_MIN_ADDR, task_max)
                })?,
            _ => addr - vmar.addr(),
        };
        for (i, page) in pages.iter().enumerate() {
            let at = vmar.map_ext_within(
                Some(base + i * HPAGE_SIZE),
                page.clone(),
                0,
                HPAGE_SIZE,
                MMUFlags::RXW | MMUFlags::USER,
                prot.to_flags(),
                overwrite,
                true,
                false,
                MMAP_MIN_ADDR,
                task_max,
            );
            if let Err(e) = at {
                error!(
                    "mmap(hugetlb) FAILED: {:?} addr={:#x} len={:#x} piece {}",
                    e, addr, len, i
                );
                if i > 0 && !overwrite {
                    let _ = vmar.unmap(vmar.addr() + base, i * HPAGE_SIZE);
                }
                return Err(e.into());
            }
        }
        let at = vmar.addr() + base;
        hunter::record_mapping(pid, at, len, prot.contains(MmapProt::WRITE));
        Ok(at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAP_PRIVATE: usize = 0x02;

    #[test]
    fn the_length_is_whole_huge_pages() {
        assert_eq!(huge_len(1), Some(HPAGE_SIZE));
        assert_eq!(huge_len(HPAGE_SIZE), Some(HPAGE_SIZE));
        assert_eq!(huge_len(HPAGE_SIZE + 4096), Some(2 * HPAGE_SIZE));
        assert_eq!(huge_len(usize::MAX), None);
    }

    #[test]
    fn linux_refusals() {
        let anon = MAP_PRIVATE | MMAP_ANONYMOUS | MAP_HUGETLB;
        assert_eq!(hugetlb_args(0, 4096, anon), Ok(HPAGE_SIZE));
        assert_eq!(hugetlb_args(0, 4096, anon | MAP_HUGE_2MB), Ok(HPAGE_SIZE));
        // No 1 GiB pool, no hugetlbfs, no empty mapping.
        assert_eq!(
            hugetlb_args(0, 4096, anon | MAP_HUGE_1GB),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            hugetlb_args(0, 4096, MAP_PRIVATE | MAP_HUGETLB),
            Err(LxError::EINVAL)
        );
        assert_eq!(hugetlb_args(0, 0, anon), Err(LxError::EINVAL));
        // A fixed address has to be on a huge page; a hint does not.
        assert_eq!(
            hugetlb_args(0x4000_1000, 4096, anon | MAP_FIXED),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            hugetlb_args(0x4000_0000, 4096, anon | MAP_FIXED),
            Ok(HPAGE_SIZE)
        );
        assert_eq!(hugetlb_args(0x4000_1000, 4096, anon), Ok(HPAGE_SIZE));
    }
}
