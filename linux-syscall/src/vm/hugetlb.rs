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
//! physically contiguous page; the mapping is one object over all of them
//! (`VmObject::new_runs`), mapped at once.

use super::*;
use linux_object::fs::{hugetlbfs, FileLike};
use linux_object::hugetlb::{self, HPAGE_SIZE};
use rcore_fs::vfs::INode;

/// `len` rounded up to whole huge pages, `None` past the address space.
pub(super) fn huge_len(len: usize) -> Option<usize> {
    len.checked_add(HPAGE_SIZE - 1)
        .map(|l| l & !(HPAGE_SIZE - 1))
}

/// The open file `file_like` when it is a file of a hugetlbfs mount: its
/// mappings are huge pages whatever the flags say (`is_file_hugepages`).
/// A hugetlbfs file to map: the open file, its inode, the offset.
pub(super) type HugeFileMap = (Arc<dyn FileLike>, Arc<dyn INode>, usize);

pub(super) fn huge_file_of(file_like: &Arc<dyn FileLike>) -> Option<Arc<dyn INode>> {
    hugetlbfs::huge_inode(&file_like.downcast_ref::<linux_object::fs::File>()?.inode())
}

/// `mremap` of a huge-page mapping (`mremap_to`/`vma_to_resize` with
/// `is_vm_hugetlb_page`): the address on a huge page and the lengths in
/// whole huge pages, and no growing (`EINVAL`: a reservation cannot be
/// split). Other mappings' lengths pass through.
pub(super) fn mremap_lens(
    vmar: &VmAddressRegion,
    old_addr: usize,
    old_len: usize,
    new_len: usize,
) -> LxResult<(usize, usize)> {
    let huge = vmar
        .find_mapping(old_addr)
        .and_then(|m| m.vmo_and_offset(old_addr))
        .is_some_and(|(vmo, _)| hugetlb::is_huge(&vmo));
    if !huge {
        return Ok((old_len, new_len));
    }
    let old = huge_len(old_len).ok_or(LxError::EINVAL)?;
    let new = huge_len(new_len).ok_or(LxError::EINVAL)?;
    if !old_addr.is_multiple_of(HPAGE_SIZE) || new > old {
        return Err(LxError::EINVAL);
    }
    Ok((old, new))
}

/// What Linux refuses before it looks at the address space: a file
/// (`EINVAL`: no hugetlbfs), a size this pool does not have (`EINVAL`), a
/// zero length (`EINVAL`), one over the cap (`ENOMEM`), and a fixed address
/// off a huge page (`EINVAL`). The length a mapping covers, otherwise.
pub(super) fn hugetlb_args(addr: usize, len: usize, flags: usize, file: bool) -> LxResult<usize> {
    if (flags & MMAP_ANONYMOUS == 0 && !file) || !hugetlb::size_ok(flags) {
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
        file: Option<HugeFileMap>,
    ) -> SysResult {
        let len = hugetlb_args(addr, len, flags, file.is_some())?;
        let want_write = prot.contains(MmapProt::WRITE);
        if let Some((file_like, _, offset)) = &file {
            mmap_file_access(shared, want_write, file_like.flags())?;
            // `hugetlbfs_file_mmap`: the offset is on a huge page.
            if !offset.is_multiple_of(HPAGE_SIZE) {
                return Err(LxError::EINVAL);
            }
        }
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
        // A sealed memfd (`MFD_HUGETLB`): as `seal_check_write` in the file
        // arm of `mmap_map`.
        let memfd_map = match &file {
            Some((_, inode, _)) if shared => {
                Some(linux_object::fs::memfd_shared_map(inode, want_write, true)?)
            }
            _ => None,
        };
        let ceiling = match memfd_map.as_ref().is_some_and(|m| m.write_sealed) {
            true => MMUFlags::READ | MMUFlags::EXECUTE | MMUFlags::USER,
            false => MMUFlags::RXW | MMUFlags::USER,
        };
        let ceiling = match &file {
            Some((file_like, ..)) => shared_file_ceiling(ceiling, shared, file_like.flags()),
            None => ceiling,
        };
        // `MAP_NORESERVE`: no page now, each on its first touch (`SIGBUS`
        // then when the pool has none), as `VM_NORESERVE` on Linux.
        let noreserve = flags & MAP_NORESERVE != 0;
        let vmo = match &file {
            Some((_, inode, offset)) if shared => {
                hugetlbfs::shared_object(inode, *offset, len, want_write, noreserve)?
            }
            Some((_, inode, offset)) => {
                hugetlbfs::private_object(inode, *offset, len, want_write, noreserve)?
            }
            None => {
                // Over a mapping (`MAP_FIXED`), the pages are taken once the
                // old ones went back with it, as `mmap_region` unmaps first:
                // a program that remaps a range again and again needs one
                // mapping's worth. The new mapping replaces the old at once,
                // so another thread never faults in a hole meanwhile.
                let vmo = hugetlb::new_object(len / HPAGE_SIZE, noreserve || overwrite, false)?;
                if shared {
                    vmo.set_share_on_fork();
                }
                vmo
            }
        };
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
        let vmo_fill = vmo.clone();
        vmar.map_ext_within(
            Some(base),
            vmo,
            0,
            len,
            ceiling,
            prot.to_flags(),
            overwrite,
            // Faulted in, not mapped now: a page counts as reserved until
            // its first touch, and a `MAP_NORESERVE` one is only taken then.
            false,
            false,
            MMAP_MIN_ADDR,
            task_max,
        )
        .inspect_err(|e| {
            error!(
                "mmap(hugetlb) FAILED: {:?} addr={:#x} len={:#x}",
                e, addr, len
            );
        })?;
        drop(memfd_map);
        let at = vmar.addr() + base;
        if overwrite && !noreserve && file.is_none() && vmo_fill.fill_runs().is_err() {
            let _ = vmar.unmap(at, len);
            return Err(LxError::ENOMEM);
        }
        hunter::record_mapping(pid, at, len, prot.contains(MmapProt::WRITE));
        Ok(at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hugetlb_args_t(addr: usize, len: usize, flags: usize) -> LxResult<usize> {
        hugetlb_args(addr, len, flags, false)
    }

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
        assert_eq!(hugetlb_args_t(0, 4096, anon), Ok(HPAGE_SIZE));
        assert_eq!(hugetlb_args_t(0, 4096, anon | MAP_HUGE_2MB), Ok(HPAGE_SIZE));
        // No 1 GiB pool, no hugetlbfs, no empty mapping.
        assert_eq!(
            hugetlb_args_t(0, 4096, anon | MAP_HUGE_1GB),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            hugetlb_args_t(0, 4096, MAP_PRIVATE | MAP_HUGETLB),
            Err(LxError::EINVAL)
        );
        assert_eq!(hugetlb_args_t(0, 0, anon), Err(LxError::EINVAL));
        // A fixed address has to be on a huge page; a hint does not.
        assert_eq!(
            hugetlb_args_t(0x4000_1000, 4096, anon | MAP_FIXED),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            hugetlb_args_t(0x4000_0000, 4096, anon | MAP_FIXED),
            Ok(HPAGE_SIZE)
        );
        assert_eq!(hugetlb_args_t(0x4000_1000, 4096, anon), Ok(HPAGE_SIZE));
    }
}

/// `MADV_DONTNEED_LOCKED`.
const MADV_DONTNEED_LOCKED: usize = 24;

/// What `madvise_dontneed_free_valid_vma` makes of a discard over a
/// huge-page mapping (`huge`): only `MADV_DONTNEED` and
/// `MADV_DONTNEED_LOCKED` (`MADV_FREE` is `EINVAL`), a start on a huge page
/// (`EINVAL`), and the end rounded down to one, so that a length that ends
/// inside a huge page leaves that page alone. The length to discard; other
/// mappings and other advice pass through. Pure.
///
/// Accepting an unaligned start threw away the huge page it fell in, bytes
/// before the start included (kselftest `hugetlb-madvise`).
pub(super) fn discard_len(huge: bool, addr: usize, len: usize, advice: usize) -> LxResult<usize> {
    if !huge || !matches!(advice, 4 | 8 | MADV_DONTNEED_LOCKED) {
        return Ok(len);
    }
    if advice == 8 || !addr.is_multiple_of(HPAGE_SIZE) {
        return Err(LxError::EINVAL);
    }
    Ok(len & !(HPAGE_SIZE - 1))
}

/// [`discard_len`] of the mapping at `addr`.
pub(super) fn discard_len_at(
    vmar: &VmAddressRegion,
    addr: usize,
    len: usize,
    advice: usize,
) -> LxResult<usize> {
    let huge = vmar
        .find_mapping(addr)
        .and_then(|m| m.vmo_and_offset(addr))
        .is_some_and(|(vmo, _)| hugetlb::is_huge(&vmo));
    discard_len(huge, addr, len, advice)
}

#[cfg(test)]
mod discard_tests {
    use super::*;

    const DONTNEED: usize = 4;
    const FREE: usize = 8;

    /// kselftest `hugetlb-madvise`: a discard that starts off a huge page
    /// of a huge-page mapping is `EINVAL`, and one whose end falls inside a
    /// huge page stops before it.
    #[test]
    fn a_discard_of_huge_pages_starts_on_one_and_ends_before_a_part() {
        let at = 64 * HPAGE_SIZE;
        assert_eq!(
            discard_len(true, at + 4096, 4 * HPAGE_SIZE - 4096, DONTNEED),
            Err(LxError::EINVAL),
            "an unaligned start was accepted"
        );
        assert_eq!(
            discard_len(true, at, 3 * HPAGE_SIZE + 4096, DONTNEED),
            Ok(3 * HPAGE_SIZE)
        );
        assert_eq!(
            discard_len(true, at, 2 * HPAGE_SIZE, MADV_DONTNEED_LOCKED),
            Ok(2 * HPAGE_SIZE)
        );
        assert_eq!(
            discard_len(true, at, HPAGE_SIZE, FREE),
            Err(LxError::EINVAL),
            "MADV_FREE has no huge-page form"
        );
    }

    /// Small pages, and advice that discards nothing, are not touched.
    #[test]
    fn other_mappings_and_advice_pass_through() {
        assert_eq!(discard_len(false, 4096, 8192 + 1, DONTNEED), Ok(8193));
        assert_eq!(discard_len(false, 4096, 8192, FREE), Ok(8192));
        assert_eq!(discard_len(true, 4096, 8192, 3), Ok(8192));
    }
}
