//! `/proc/<pid>/pagemap`: one 64-bit word for each virtual page of the
//! process, at the offset that is the page number times 8
//! (`fs/proc/task_mmu.c`, `pagemap_read`).
//!
//! A word holds bit 63 for a page in memory, bit 61 for a page of a file
//! or of shared memory, bit 56 for a page only this mapping has, and, for
//! a caller with `CAP_SYS_ADMIN` only, the page frame number in bits 0-54.
//! A page with no mapping, or not yet faulted in, is 0. Nothing here is
//! ever swapped out, so bit 62 is never set.

use super::*;
use crate::process::{LinuxProcess, ProcessExt, CAP_SYS_ADMIN};
use zircon_object::vm::PAGE_SIZE;

/// The file's slot among the inode numbers of `/proc/<pid>`.
pub(super) const PID_PAGEMAP_SLOT: usize = 47;

/// Bytes of one entry.
const PM_ENTRY_BYTES: usize = 8;
/// The page is in memory.
const PM_PRESENT: u64 = 1 << 63;
/// A page of a file, or of shared anonymous memory.
const PM_FILE: u64 = 1 << 61;
/// Mapped only here.
const PM_MMAP_EXCLUSIVE: u64 = 1 << 56;
/// Bits 0-54: the page frame number.
const PM_PFRAME_MASK: u64 = (1 << 55) - 1;

/// `/proc/<pid>/pagemap`.
pub(super) struct ProcPidPagemapINode {
    pub(super) pid: u64,
}

/// The word for the page at `addr` of `vmar`, with its frame number when
/// `show_pfn`.
fn entry(vmar: &zircon_object::vm::VmAddressRegion, addr: usize, show_pfn: bool) -> u64 {
    let Some(m) = vmar.find_mapping(addr) else {
        return 0;
    };
    let Ok((phys, _, _)) = m.query_vaddr(addr) else {
        return 0;
    };
    let mut word = PM_PRESENT;
    if let Some((vmo, _)) = m.vmo_and_offset(addr) {
        if vmo.is_file_backed() || vmo.is_share_on_fork() {
            word |= PM_FILE;
        } else {
            word |= PM_MMAP_EXCLUSIVE;
        }
    }
    if show_pfn {
        word |= ((phys / PAGE_SIZE) as u64) & PM_PFRAME_MASK;
    }
    word
}

/// Whether the offset and the length are whole entries (`EINVAL` else).
fn whole_entries(offset: usize, len: usize) -> bool {
    offset.is_multiple_of(PM_ENTRY_BYTES) && len.is_multiple_of(PM_ENTRY_BYTES)
}

impl INode for ProcPidPagemapINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        if !whole_entries(offset, buf.len()) {
            return Err(FsError::InvalidParam);
        }
        let Some(target) = crate::process::find_task(self.pid as _) else {
            return Ok(0);
        };
        if matches!(target.status(), zircon_object::task::Status::Exited(_)) {
            return Ok(0);
        }
        let caller = current_process();
        let show_pfn = match caller.as_ref().and_then(|c| c.try_linux()) {
            Some(cl) => cl.credentials().capable(CAP_SYS_ADMIN),
            None => true,
        };
        if let (Some(c), Some(tl)) = (caller.as_ref(), target.try_linux()) {
            if c.id() != target.id() {
                let cl = c.linux();
                if !LinuxProcess::may_read_process_innards(
                    &cl.credentials(),
                    &tl.credentials(),
                    false,
                    tl.dumpable(),
                ) {
                    return Err(FsError::NoPermission);
                }
            }
        }
        let vmar = target.vmar();
        let first = offset / PM_ENTRY_BYTES;
        for (i, chunk) in buf
            .as_chunks_mut::<PM_ENTRY_BYTES>()
            .0
            .iter_mut()
            .enumerate()
        {
            let word = first
                .checked_add(i)
                .and_then(|page| page.checked_mul(PAGE_SIZE))
                .map_or(0, |addr| entry(&vmar, addr, show_pfn));
            *chunk = word.to_le_bytes();
        }
        Ok(buf.len())
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        let proc = crate::process::find_task(self.pid as _).ok_or(FsError::EntryNotFound)?;
        let metadata = file_metadata(pid_inode(self.pid, PID_PAGEMAP_SLOT), 0o400);
        Ok(owner::of(&proc, metadata))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_whole_entries_are_read() {
        assert!(whole_entries(0, 8));
        assert!(whole_entries(16, 64));
        assert!(!whole_entries(4, 8));
        assert!(!whole_entries(8, 7));
    }

    #[test]
    fn an_unmapped_page_is_zero() {
        let vmar = zircon_object::vm::VmAddressRegion::new_root();
        assert_eq!(entry(&vmar, vmar.addr(), true), 0);
    }
}
