//! The hugetlb pool: 2 MiB pages, each one physically contiguous and 2 MiB
//! aligned, set aside by `/proc/sys/vm/nr_hugepages` and handed out by
//! `mmap(MAP_HUGETLB)` (Linux `mm/hugetlb.c`, one `hstate`).
//!
//! Every huge page is a contiguous [`VmObject`] the pool owns. A mapping
//! holds a clone of it, so a page is free exactly when the pool's reference
//! is the only one left: no list has to be told when a mapping, a fork's
//! shared copy or an io_uring pin lets go, and nothing returns a page to the
//! frame allocator while anyone can still reach it.
//!
//! What Linux counts and this pool reports in `/proc/meminfo`:
//! `HugePages_Total` (pages the pool holds), `HugePages_Free` (not mapped by
//! anyone), `HugePages_Surp` (held over `nr_hugepages`: made under
//! `nr_overcommit_hugepages`, or still mapped after `nr_hugepages` was
//! lowered; each goes back to the allocator once it is free) and
//! `HugePages_Rsvd`. A mapping takes its pages when it is made, but one it
//! has not used yet (no fault, pin or kernel access through it, see
//! [`touched`]) counts as Linux counts a reserved page: in `Rsvd` and still
//! in `Free`. `fallocate` uses its pages at once.
//!
//! Ordinary anonymous memory does not go through here and is not changed by
//! it.

use alloc::{sync::Arc, vec::Vec};
use lock::Mutex;
use zircon_object::object::KernelObject;
use zircon_object::vm::{RunSource, VmObject, PAGE_SIZE};

use crate::error::{LxError, LxResult};

/// log2 of the one huge page size (2 MiB on x86_64, aarch64 with 4 KiB
/// granules and riscv64 Sv39/48 alike).
pub const HPAGE_SHIFT: usize = 21;
/// Bytes in a huge page.
pub const HPAGE_SIZE: usize = 1 << HPAGE_SHIFT;
/// Small pages in a huge page.
const HPAGE_PAGES: usize = HPAGE_SIZE / PAGE_SIZE;

struct Pool {
    pages: Vec<Arc<VmObject>>,
    /// Per page of `pages`: used since it was last handed out.
    used: Vec<bool>,
    /// `nr_hugepages`: how many the pool keeps when they are free.
    persistent: usize,
    /// `nr_overcommit_hugepages`: how many more a mapping may make on demand.
    overcommit: usize,
}

static POOL: Mutex<Pool> = Mutex::new(Pool {
    pages: Vec::new(),
    used: Vec::new(),
    persistent: 0,
    overcommit: 0,
});

fn is_free(page: &Arc<VmObject>) -> bool {
    Arc::strong_count(page) == 1
}

impl Pool {
    fn free(&self) -> usize {
        self.pages
            .iter()
            .zip(&self.used)
            .filter(|(p, u)| is_free(p) || !**u)
            .count()
    }

    /// Handed out and not used yet.
    fn reserved(&self) -> usize {
        self.pages
            .iter()
            .zip(&self.used)
            .filter(|(p, u)| !is_free(p) && !**u)
            .count()
    }

    fn push(&mut self, page: Arc<VmObject>, used: bool) {
        self.pages.push(page);
        self.used.push(used);
    }

    fn surplus(&self) -> usize {
        self.pages.len().saturating_sub(self.persistent)
    }

    /// Give free pages over `nr_hugepages` back. Returns what to drop, so
    /// the frames go back with no pool lock held.
    fn trim(&mut self) -> Vec<Arc<VmObject>> {
        let mut out = Vec::new();
        let mut i = 0;
        while self.pages.len() > self.persistent && i < self.pages.len() {
            if is_free(&self.pages[i]) {
                out.push(self.pages.swap_remove(i));
                self.used.swap_remove(i);
            } else {
                i += 1;
            }
        }
        out
    }
}

/// One fresh huge page, zeroed.
fn new_page() -> Option<Arc<VmObject>> {
    let vmo = VmObject::new_contiguous(HPAGE_PAGES, HPAGE_SHIFT).ok()?;
    vmo.set_name("[hugetlb page]");
    Some(vmo)
}

/// What `/proc/meminfo` says about the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counters {
    pub total: usize,
    pub free: usize,
    pub rsvd: usize,
    pub surp: usize,
}

/// The pool's counters now.
pub fn counters() -> Counters {
    let (c, drop) = {
        let mut pool = POOL.lock();
        let drop = pool.trim();
        (
            Counters {
                total: pool.pages.len(),
                free: pool.free(),
                rsvd: pool.reserved(),
                surp: pool.surplus(),
            },
            drop,
        )
    };
    drop_pages(drop);
    c
}

fn drop_pages(pages: Vec<Arc<VmObject>>) {
    drop(pages)
}

/// `nr_hugepages` as read: the persistent pool size.
pub fn nr_hugepages() -> usize {
    POOL.lock().persistent
}

/// `nr_overcommit_hugepages` as read.
pub fn nr_overcommit_hugepages() -> usize {
    POOL.lock().overcommit
}

/// Set `nr_overcommit_hugepages`.
pub fn set_nr_overcommit_hugepages(n: usize) {
    POOL.lock().overcommit = n;
}

/// The most a write can ask for: no more huge pages than the machine has
/// RAM for (Linux clamps the same way, by failing allocations).
fn max_pages() -> usize {
    match kernel_hal::mem::memory_usage().1 {
        // The host build does not count its frames.
        0 => usize::MAX,
        total => total / HPAGE_SIZE,
    }
}

/// A write of `nr_hugepages`: grow the pool to `n` pages, as many as the
/// allocator can find contiguous room for (`nr_hugepages` then reads what
/// was reached, as on Linux), or shrink it, giving back free pages; a page
/// still mapped stays as surplus until it is let go of.
pub fn set_nr_hugepages(n: usize) {
    let n = n.min(max_pages());
    // Pages already held (surplus ones included) count towards a raised
    // target first (`set_max_huge_pages`).
    let need = {
        let mut pool = POOL.lock();
        pool.persistent = n;
        n.saturating_sub(pool.pages.len())
    };
    let mut made = Vec::new();
    for _ in 0..need {
        match new_page() {
            Some(p) => made.push(p),
            None => break,
        }
    }
    let drop = {
        let mut pool = POOL.lock();
        for p in made {
            pool.push(p, false);
        }
        if pool.pages.len() < pool.persistent {
            pool.persistent = pool.pages.len();
        }
        pool.trim()
    };
    drop_pages(drop);
}

/// `n` huge pages for a new mapping, each zeroed and held by the caller
/// until its mapping is gone. `ENOMEM` when the pool (and what
/// `nr_overcommit_hugepages` still lets it make) has fewer than `n` free.
pub fn take(n: usize) -> LxResult<Vec<Arc<VmObject>>> {
    if n == 0 {
        return Ok(Vec::new());
    }
    let (mut got, need) = {
        let mut pool = POOL.lock();
        let mut got = Vec::new();
        got.try_reserve_exact(n).map_err(|_| LxError::ENOMEM)?;
        let pool = &mut *pool;
        for (p, u) in pool.pages.iter().zip(pool.used.iter_mut()) {
            if got.len() == n {
                break;
            }
            if is_free(p) {
                got.push(p.clone());
                *u = false;
            }
        }
        let need = n - got.len();
        let room = (pool.persistent + pool.overcommit).saturating_sub(pool.pages.len());
        if need > room {
            return Err(LxError::ENOMEM);
        }
        (got, need)
    };
    // A page that was mapped before holds what its last user left.
    for p in got.iter() {
        if let Some(pa) = p.committed_paddr(0) {
            kernel_hal::mem::pmem_zero(pa, HPAGE_SIZE);
        }
    }
    let mut made = Vec::new();
    for _ in 0..need {
        match new_page() {
            Some(p) => made.push(p),
            None => return Err(LxError::ENOMEM),
        }
    }
    if !made.is_empty() {
        let mut pool = POOL.lock();
        // Another taker may have used the room in the meantime.
        let room = (pool.persistent + pool.overcommit).saturating_sub(pool.pages.len());
        if made.len() > room {
            return Err(LxError::ENOMEM);
        }
        for p in made.iter() {
            pool.push(p.clone(), false);
        }
    }
    got.extend(made);
    Ok(got)
}

/// Pages of an object of the pool's: a missing one (`MAP_NORESERVE`) is
/// taken from the pool on its first use, and none left there is `SIGBUS`
/// for the use, as on Linux.
/// A SysV segment (`keep`) holds its pages with nothing attached; a
/// mapping's pages go back as soon as no part of it shows them.
pub struct PoolSource {
    pub keep: bool,
}

impl RunSource for PoolSource {
    fn fill(&self, _i: usize) -> Option<Arc<VmObject>> {
        take(1).ok()?.pop()
    }
    fn touched(&self, run: &Arc<VmObject>) {
        touched(run)
    }
    fn keeps_unseen(&self) -> bool {
        self.keep
    }
}

/// One object over `pages` (from [`take`], `None` for one to come from
/// `source` on its first use), what a mapping or a segment of them maps:
/// its pages hold the huge pages for as long as it lives.
pub fn object_with(
    pages: Vec<Option<Arc<VmObject>>>,
    source: Arc<dyn RunSource>,
) -> LxResult<Arc<VmObject>> {
    let vmo = VmObject::new_runs(pages, HPAGE_PAGES, Some(source)).map_err(|_| LxError::ENOMEM)?;
    vmo.set_name(HUGE_NAME);
    Ok(vmo)
}

/// [`object_with`] over pages all there, from the pool, for a mapping.
pub fn object_of(pages: Vec<Arc<VmObject>>) -> LxResult<Arc<VmObject>> {
    object_with(
        pages.into_iter().map(Some).collect(),
        Arc::new(PoolSource { keep: false }),
    )
}

/// The first use of `page` since [`take`] handed it out: it stops counting
/// as reserved.
pub fn touched(page: &Arc<VmObject>) {
    let mut pool = POOL.lock();
    let pool = &mut *pool;
    if let Some(i) = pool.pages.iter().position(|p| Arc::ptr_eq(p, page)) {
        pool.used[i] = true;
    }
}

/// What `/proc/<pid>/maps` names an anonymous huge-page mapping on Linux,
/// and how [`is_huge`] knows one.
const HUGE_NAME: &str = "/anon_hugepage (deleted)";

/// Whether `vmo` is one [`object_of`] made: a mapping of it goes on a huge
/// page.
pub fn is_huge(vmo: &VmObject) -> bool {
    vmo.name() == HUGE_NAME
}

/// [`take`] `n` pages as one object; with `noreserve`, none now, each one
/// on its first use. A SysV segment's (`segment`) keeps its pages while
/// nothing maps them.
pub fn new_object(n: usize, noreserve: bool, segment: bool) -> LxResult<Arc<VmObject>> {
    let pages = if noreserve {
        let mut none = Vec::new();
        none.try_reserve_exact(n).map_err(|_| LxError::ENOMEM)?;
        none.resize(n, None);
        none
    } else {
        take(n)?.into_iter().map(Some).collect()
    };
    object_with(pages, Arc::new(PoolSource { keep: segment }))
}

/// Whether `flags`' `MAP_HUGE_*` size field (bits 26..32) names a size this
/// pool has: 0 (the default size) or log2 2 MiB. `MFD_HUGE_*` and
/// `SHM_HUGE_*` use the same encoding at the same bits.
pub fn size_ok(flags: usize) -> bool {
    matches!((flags >> 26) & 0x3f, 0 | HPAGE_SHIFT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn huge_size_field() {
        assert!(size_ok(0));
        assert!(size_ok(21 << 26));
        assert!(!size_ok(30 << 26));
        assert!(!size_ok(16 << 26));
    }

    /// One test, since the pool is the machine's.
    #[test]
    fn pool_counts_and_gives_back() {
        set_nr_hugepages(2);
        assert_eq!(nr_hugepages(), 2);
        let c = counters();
        assert_eq!((c.total, c.free, c.surp), (2, 2, 0));
        // A page taken is reserved until it is used, then not free;
        // written, the next taker sees zeros.
        let one = new_object(1, false, false).unwrap();
        assert_eq!(one.len(), HPAGE_SIZE);
        let c = counters();
        assert_eq!((c.free, c.rsvd), (2, 1));
        one.write(HPAGE_SIZE - 8, &[7u8; 8]).unwrap();
        let c = counters();
        assert_eq!((c.free, c.rsvd), (1, 0));
        // More than the pool holds, with no overcommit: nothing is taken.
        assert_eq!(take(2).err(), Some(LxError::ENOMEM));
        assert_eq!(counters().free, 1);
        drop(one);
        assert_eq!(counters().free, 2);
        let both = new_object(2, false, false).unwrap();
        let mut b = [1u8; 16];
        both.read(HPAGE_SIZE - 8, &mut b).unwrap();
        assert_eq!(b, [0u8; 16]);
        // Lowered while in use: the pages stay, as surplus, until let go.
        set_nr_hugepages(0);
        let c = counters();
        assert_eq!((nr_hugepages(), c.total, c.surp), (0, 2, 2));
        drop(both);
        assert_eq!(counters().total, 0);
        // Overcommit makes pages on demand and gives them back after.
        set_nr_overcommit_hugepages(1);
        let made = new_object(1, false, false).unwrap();
        assert_eq!(counters().surp, 1);
        drop(made);
        assert_eq!(counters().total, 0);
        set_nr_overcommit_hugepages(0);
    }
}
