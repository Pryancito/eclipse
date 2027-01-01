//! Which pages of a file's page cache were stored into since they were last
//! written back (Linux's `PG_dirty` with its write-protect on clean).
//!
//! Only the page cache of a file (`VmObject::new_paged_cache`) keeps the set.
//! A page of it is mapped writable only once it is in the set: a read fault
//! maps it read-only, and the first store through any mapping faults, and
//! the fault marks the page before it installs the writable entry, under
//! the mapping's lock (`VmMapping::handle_page_fault`). A writeback takes the
//! set ([`VMObjectPaged::take_dirty`]): it empties it first and then takes
//! `WRITE` away from every mapping of those pages, each under that mapping's
//! lock, and only then reads them. A store that lands after it read a page
//! went through a new fault, which marked the page again.
//!
//! Every way a writable entry of such a page comes to be marks it, or leaves
//! the entry read-only for the next store to fault:
//!
//! * a write fault marks it (above); a read fault and fault-around map
//!   read-only;
//! * a store by the kernel into the object (`VmObject::write`: `ptrace`,
//!   `/proc/<pid>/mem`) marks the pages after it wrote them;
//!   `VmObject::write_mirror` is for the copies of what `write(2)` already
//!   gave the file, which change nothing the file does not hold;
//! * `mprotect` raising `WRITE`, a fork child's and an `mremap`'s entries
//!   (`map_committed`) and the half an `munmap` splits off
//!   (`VmMapping::cut`) are read-only for a page of such a cache;
//! * what reaches the frames without a page table (a pin for a device or
//!   `io_uring`, a shared futex word the kernel writes in place, a clone of
//!   the object) stops the tracking for good ([`DirtyPages::stop`]): every
//!   writeback then compares every page with its file again, as before.
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use lock::Mutex;

/// Whether new page caches keep the set (boot word `DIRTYPAGES=0` turns it
/// off: every writeback compares every page with its file, as before). Off
/// in libos, which has no page faults to mark a page on: a store into a page
/// made read-only there is the host's `SIGSEGV`. On in this crate's tests.
static ENABLED: AtomicBool = AtomicBool::new(!cfg!(feature = "libos") || cfg!(test));

/// Turn the set of stored pages of new page caches on or off (`DIRTYPAGES`).
/// In libos only for a test that drives its faults itself.
pub fn set_dirty_pages(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// Whether new page caches keep the set of their stored pages.
pub fn dirty_pages_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// See the module. A leaf lock: nothing is taken inside it, so the fault
/// path takes it under the mapping's lock.
#[derive(Default)]
pub(super) struct DirtyPages {
    /// Lock-free answer to "does this object keep the set?".
    on: AtomicBool,
    /// One bit a page; `None` once tracking stopped (or never started).
    bits: Mutex<Option<Vec<u64>>>,
    /// A writeback leaves the set as it is and `WRITE` where it is
    /// ([`DirtyPages::keep`]).
    kept: AtomicBool,
}

impl DirtyPages {
    /// Keep the set from now on: only for an object nobody stored into yet.
    pub(super) fn start(&self) {
        if !dirty_pages_enabled() {
            return;
        }
        *self.bits.lock() = Some(Vec::new());
        self.on.store(true, Ordering::Release);
    }

    /// Writebacks of this object write the marked pages and leave them
    /// marked, and writable: a file in memory (tmpfs), whose writeback is
    /// a copy cheaper than the write fault that taking `WRITE` away would
    /// cost each page stored into again (see [`take`](Self::take)).
    pub(super) fn keep(&self) {
        self.kept.store(true, Ordering::Release);
    }

    /// Whether the set is kept. `false` is also the answer once stopped.
    pub(super) fn on(&self) -> bool {
        self.on.load(Ordering::Acquire)
    }

    /// No set any more: every page may differ from the file.
    pub(super) fn stop(&self) {
        if self.on() {
            self.on.store(false, Ordering::Release);
            *self.bits.lock() = None;
        }
    }

    /// Pages `[first, end)` were stored into (or are about to be mapped
    /// writable). A set that cannot grow stops instead: the writeback then
    /// compares all, which loses nothing.
    pub(super) fn mark(&self, first: usize, end: usize) {
        if !self.on() || first >= end {
            return;
        }
        let mut guard = self.bits.lock();
        let Some(bits) = guard.as_mut() else {
            return;
        };
        let words = end.div_ceil(64);
        if bits.len() < words {
            if bits.try_reserve(words - bits.len()).is_err() {
                *guard = None;
                self.on.store(false, Ordering::Release);
                return;
            }
            bits.resize(words, 0);
        }
        for page in first..end {
            bits[page / 64] |= 1 << (page % 64);
        }
    }

    /// Whether `page` is in the set (`true` too when the set is not kept:
    /// then any page may be written, as before).
    pub(super) fn is_dirty(&self, page: usize) -> bool {
        if !self.on() {
            return true;
        }
        match self.bits.lock().as_ref() {
            Some(bits) => bits
                .get(page / 64)
                .is_some_and(|w| w & (1 << (page % 64)) != 0),
            None => true,
        }
    }

    /// Empty the set into runs `(first, count)` of pages below `limit`;
    /// `None` when it is not kept. The pages at or past `limit` (past the
    /// end of the file: nothing of them is written) stay in the set: their
    /// entries keep `WRITE`, and a file grown over them later must still
    /// see what is stored there then.
    ///
    /// With `leave` (or an object told to [`keep`](Self::keep) it), the set
    /// stays as it is: the runs are what a writeback that takes no `WRITE`
    /// away writes (`msync`, which programs call between their stores, and
    /// whose next store would then fault on every page; it wrote every
    /// committed page before there was a set). The second value says
    /// whether the set was emptied.
    pub(super) fn take(&self, limit: usize, leave: bool) -> Option<(Vec<(usize, usize)>, bool)> {
        if !self.on() {
            return None;
        }
        let leave = leave || self.kept.load(Ordering::Acquire);
        // Taken out under the lock, walked with it down: the runs vector
        // grows and the lock stays short.
        let bits = {
            let mut guard = self.bits.lock();
            let bits = guard.as_mut()?;
            core::mem::take(bits)
        };
        let mut runs: Vec<(usize, usize)> = Vec::new();
        for (w, &word) in bits.iter().enumerate() {
            let mut word = word;
            while word != 0 {
                let bit = word.trailing_zeros() as usize;
                word &= word - 1;
                let page = w * 64 + bit;
                if page >= limit {
                    break;
                }
                match runs.last_mut() {
                    Some((first, count)) if *first + *count == page => *count += 1,
                    _ => {
                        if runs.try_reserve(1).is_err() {
                            // Put everything back and let the caller compare.
                            self.restore(&bits);
                            return None;
                        }
                        runs.push((page, 1));
                    }
                }
            }
        }
        if leave {
            self.restore(&bits);
            return Some((runs, false));
        }
        // What lies at or past `limit` goes back.
        let first_word = limit / 64;
        if first_word < bits.len() {
            let mut rest = alloc::vec::Vec::new();
            if rest.try_reserve(bits.len()).is_err() {
                self.restore(&bits);
                return None;
            }
            rest.resize(bits.len(), 0u64);
            rest[first_word] = bits[first_word] & !((1u64 << (limit % 64)) - 1);
            rest[first_word + 1..].copy_from_slice(&bits[first_word + 1..]);
            if rest.iter().any(|w| *w != 0) {
                self.restore(&rest);
            }
        }
        Some((runs, true))
    }

    /// Put `old` back into the set (a `take` that could not finish).
    fn restore(&self, old: &[u64]) {
        let mut guard = self.bits.lock();
        if let Some(bits) = guard.as_mut() {
            if bits.len() < old.len() && bits.try_reserve(old.len() - bits.len()).is_err() {
                *guard = None;
                self.on.store(false, Ordering::Release);
                return;
            }
            if bits.len() < old.len() {
                bits.resize(old.len(), 0);
            }
            for (w, o) in bits.iter_mut().zip(old) {
                *w |= *o;
            }
        }
    }
}
