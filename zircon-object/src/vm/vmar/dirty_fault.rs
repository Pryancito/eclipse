//! The write fault on a page of a file's page cache that a writeback made
//! read-only (`vmo/paged/dirty.rs`): the page is there, mapped, and only
//! lacks `WRITE`. It is marked and its entry made writable in place, as
//! Linux's `wp_page_reuse` does for a shared page after `page_mkwrite`,
//! without the object's lookup and commit of the ordinary path: that path
//! cost a writer that stores into the same pages between its `msync`s a
//! whole fault per page per round (9 100 instructions against 4 for the
//! store itself, x86_64 under QEMU).
use super::*;

/// Whether `map`'s eager pass marks each writable page of a cache and maps
/// it writable, instead of mapping a clean one read-only for its first
/// store to fault and mark it. libos has no fault path, so there it marks;
/// a test can ask for the bare-metal rule ([`BARE_EAGER_MAP`]) and check
/// what real machines run, which no libos test reached before.
pub(super) fn eager_map_marks() -> bool {
    #[cfg(test)]
    if BARE_EAGER_MAP.with(|b| b.get()) {
        return false;
    }
    cfg!(feature = "libos")
}

#[cfg(test)]
std::thread_local! {
    /// This test thread's `map` follows the bare-metal rule.
    pub(super) static BARE_EAGER_MAP: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
}

impl VmMapping {
    /// `true` when the write fault at `vaddr` (page-aligned) was such a
    /// fault and is resolved; `false` for anything else, which the ordinary
    /// path decides. Its checks are those of that path, in its order: the
    /// mapping still covers the page with flags that grant `WRITE`, no
    /// decommit freed frames of the object meanwhile, and the page is
    /// marked before its entry is writable, under the mapping's lock.
    pub(super) fn clean_write_fault(&self, vaddr: VirtAddr) -> bool {
        if !self.vmo.tracks_dirty() {
            return false;
        }
        let decommit = self.vmo.decommit_snapshot();
        let (page, recorded) = {
            let inner = self.inner.lock();
            if inner.size == 0 || vaddr < inner.addr || vaddr >= inner.end_addr() {
                return false;
            }
            let idx = (vaddr - inner.addr) / PAGE_SIZE;
            let Some(&recorded) = inner.flags.get(idx) else {
                return false;
            };
            (
                (vaddr - inner.addr + inner.vmo_offset) / PAGE_SIZE,
                recorded,
            )
        };
        // A store the file cannot give room to is `SIGBUS`: the ordinary
        // path says so. Asked with no lock held, as there.
        if self.vmo.fault_write_refused(page) {
            return false;
        }
        let mut flags = recorded;
        if self.permissions.contains(MMUFlags::USER) {
            flags.insert(MMUFlags::USER);
        }
        let flags = fault_grants(flags);
        if !flags.contains(MMUFlags::WRITE) {
            return false;
        }
        let inner = self.inner.lock();
        if inner.size == 0
            || vaddr < inner.addr
            || vaddr >= inner.end_addr()
            || (vaddr - inner.addr + inner.vmo_offset) / PAGE_SIZE != page
            || inner.flags[(vaddr - inner.addr) / PAGE_SIZE] != recorded
        {
            return false;
        }
        let mut pg_table = self.page_table.lock();
        let Ok((paddr, now, PageSize::Size4K)) = pg_table.query(vaddr) else {
            return false;
        };
        if now.contains(MMUFlags::WRITE) || !self.vmo.decommit_seq_intact(decommit) {
            return false;
        }
        self.vmo.mark_dirty(page, page + 1);
        pg_table
            .update(vaddr, None, Some(leaf_flags(paddr, flags)))
            .is_ok()
    }
}
