//! `mseal(2)`: a range whose mappings may no longer change.
//!
//! A sealed range keeps its mappings, their size and their protection for
//! the life of the address space (`mm/mseal.c`): `munmap`, `mprotect`,
//! `mremap` from or onto it, a `MAP_FIXED` `mmap` over it, and a discarding
//! `madvise` of read-only anonymous memory in it are `EPERM`. A fork keeps
//! the seal (`VM_SEALED` is a VMA flag) and an `execve` drops it with the
//! old address space.

use super::*;

impl Syscall<'_> {
    /// `mseal(start, len, flags)`: seal every mapping of `[start, start +
    /// len)`. Linux's `do_mseal` in its order: unknown flags, an unaligned
    /// start and a range that wraps are `EINVAL`, an empty one is done, and
    /// a range with a hole in it is `ENOMEM` with nothing sealed.
    pub fn sys_mseal(&self, start: usize, len: usize, flags: usize) -> SysResult {
        let mm = self.linux_process().aspace_lock();
        let _aspace = mm.lock();
        let Some((start, end)) = mseal_args(start, len, flags)? else {
            return Ok(0);
        };
        if mapped_prefix(&self.zircon_process().vmar(), start, end).1 {
            return Err(LxError::ENOMEM);
        }
        self.linux_process()
            .with_mm_attrs(|a| a.sealed.set(start, end, Some(())));
        Ok(0)
    }

    /// `EPERM` when any page of `[addr, addr + len)` is sealed: what
    /// `can_modify_mm` asks before a change of layout or protection.
    pub(crate) fn refuse_sealed(&self, addr: usize, len: usize) -> LxResult<()> {
        let end = addr.saturating_add(len);
        if self
            .linux_process()
            .with_mm_attrs(|a| a.sealed.any_in(addr, end))
        {
            return Err(LxError::EPERM);
        }
        Ok(())
    }

    /// `EPERM` for a discarding `madvise` over sealed read-only anonymous
    /// memory: throwing its pages away is a write the protection forbids
    /// (`can_madvise_modify`, `is_ro_anon`).
    pub(crate) fn refuse_sealed_discard(
        &self,
        addr: usize,
        len: usize,
        advice: usize,
    ) -> LxResult<()> {
        if !MSEAL_DISCARDS.contains(&advice) {
            return Ok(());
        }
        let end = addr.saturating_add(len);
        let sealed = self
            .linux_process()
            .with_mm_attrs(|a| a.sealed.pieces(addr, end));
        let vmar = self.zircon_process().vmar();
        for (from, to, ()) in sealed {
            let mut at = from;
            while at < to {
                let Some(m) = vmar.find_mapping(at) else {
                    at += PAGE_SIZE;
                    continue;
                };
                let Some((vmo, _, _, _)) = m.vmo_span(at) else {
                    at += PAGE_SIZE;
                    continue;
                };
                let anon = !vmo.is_file_backed_or_borrower() && !vmo.is_share_on_fork();
                let writable = m.get_flags(at).is_ok_and(|f| f.contains(MMUFlags::WRITE));
                if anon && !writable {
                    return Err(LxError::EPERM);
                }
                at += PAGE_SIZE;
            }
        }
        Ok(())
    }
}

/// The `madvise` advice that throws pages away, which a seal refuses on
/// read-only anonymous memory: `MADV_DONTNEED`, `MADV_FREE`, `MADV_REMOVE`,
/// `MADV_DONTFORK`, `MADV_WIPEONFORK` and `MADV_DONTNEED_LOCKED`.
const MSEAL_DISCARDS: [usize; 6] = [4, 8, 9, 10, 18, 24];

/// `mseal`'s arguments as `do_mseal` judges them: `Some((start, end))` to
/// seal, `None` for an empty range.
fn mseal_args(start: usize, len: usize, flags: usize) -> LxResult<Option<(usize, usize)>> {
    if flags != 0 || !start.is_multiple_of(PAGE_SIZE) {
        return Err(LxError::EINVAL);
    }
    let rounded = roundup_pages(len);
    if len != 0 && rounded == 0 {
        return Err(LxError::EINVAL);
    }
    let end = start.checked_add(rounded).ok_or(LxError::EINVAL)?;
    Ok((end != start).then_some((start, end)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arguments_are_judged_in_linux_order() {
        assert_eq!(mseal_args(0x1000, 0x1000, 1).err(), Some(LxError::EINVAL));
        assert_eq!(mseal_args(0x1001, 0x1000, 0).err(), Some(LxError::EINVAL));
        assert_eq!(mseal_args(0x1000, 0, 0), Ok(None));
        assert_eq!(mseal_args(0x1000, 1, 0), Ok(Some((0x1000, 0x2000))));
        assert_eq!(
            mseal_args(usize::MAX & !0xfff, 0x2000, 0).err(),
            Some(LxError::EINVAL)
        );
        assert_eq!(
            mseal_args(0x1000, usize::MAX, 0).err(),
            Some(LxError::EINVAL)
        );
    }
}
