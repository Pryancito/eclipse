//! Where anonymous pages go when memory runs short: the swap store.
//!
//! A page of a plain anonymous object (`VmObject::swap_out`) leaves its
//! frame and is kept by the store under a slot number; the object holds a
//! [`SwapEntry`] in its place, and the next touch of the page loads it into
//! a new frame and lets the slot go. The store is whatever was installed
//! with [`set_store`]: compressed memory (zram) or a swap area on disk. With
//! none installed no page ever leaves.
//!
//! A store keeps its own lock, a leaf one: it is called with the family lock
//! of the object held, interrupts off, and never calls back into the VM.

use {
    crate::ZxResult,
    alloc::sync::Arc,
    core::sync::atomic::{AtomicU64, AtomicUsize, Ordering},
    kernel_hal::PhysAddr,
    lock::Mutex,
};

/// Somewhere to keep pages out of memory.
pub trait SwapStore: Send + Sync {
    /// Keep a copy of the page at `src`. Its slot, or `None` when the store
    /// is full (or the page is not worth keeping there): the page stays.
    fn store(&self, src: PhysAddr) -> Option<u64>;

    /// Write the page kept in `slot` to `dst`. An error is a page lost (a
    /// read error of the area, a corrupt compressed page): the touch that
    /// wanted it gets `IO` (`SIGBUS`), and the slot is still let go of.
    fn load(&self, slot: u64, dst: PhysAddr) -> ZxResult;

    /// `slot` is no longer wanted.
    fn free(&self, slot: u64);
}

static STORE: Mutex<Option<Arc<dyn SwapStore>>> = Mutex::new(None);

/// Pages out in swap right now, across every object.
static SWAPPED: AtomicUsize = AtomicUsize::new(0);
/// Pages moved out and brought back since boot (`pswpout`, `pswpin`).
static OUTS: AtomicU64 = AtomicU64::new(0);
static INS: AtomicU64 = AtomicU64::new(0);

/// Install the store pages go to from now on (`None`: no page leaves any
/// more). What the old one keeps stays there: each [`SwapEntry`] holds its
/// own store, and the pages come back from it as they are touched. The old
/// store, for the caller to bring them back (`swapoff`).
pub fn set_store(store: Option<Arc<dyn SwapStore>>) -> Option<Arc<dyn SwapStore>> {
    core::mem::replace(&mut *STORE.lock(), store)
}

/// The store pages go to now.
pub fn store() -> Option<Arc<dyn SwapStore>> {
    STORE.lock().clone()
}

/// Pages out in swap right now.
pub fn swapped_pages() -> usize {
    SWAPPED.load(Ordering::Relaxed)
}

/// Pages moved out to swap and brought back since boot.
pub fn swap_counts() -> (u64, u64) {
    (OUTS.load(Ordering::Relaxed), INS.load(Ordering::Relaxed))
}

/// A page out in swap: its store and its slot there, let go of on drop.
pub(crate) struct SwapEntry {
    store: Arc<dyn SwapStore>,
    slot: u64,
}

impl SwapEntry {
    /// The page at `src` out to `store`: `None` when it keeps it nowhere.
    pub(crate) fn store(store: &Arc<dyn SwapStore>, src: PhysAddr) -> Option<Self> {
        let slot = store.store(src)?;
        SWAPPED.fetch_add(1, Ordering::Relaxed);
        OUTS.fetch_add(1, Ordering::Relaxed);
        Some(SwapEntry {
            store: store.clone(),
            slot,
        })
    }

    /// The page back, written to `dst`. The slot stays until `self` goes:
    /// a page that could not be read is still out, and every touch of it
    /// fails again rather than finding zeros.
    pub(crate) fn load(&self, dst: PhysAddr) -> ZxResult {
        self.store.load(self.slot, dst)?;
        INS.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for SwapEntry {
    fn drop(&mut self) {
        self.store.free(self.slot);
        SWAPPED.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A store that keeps each page as it is, in a frame of its own: no memory
/// saved, but every path of a page in and out runs. For tests.
#[cfg(test)]
pub(crate) mod ram {
    use super::*;
    use alloc::collections::BTreeMap;
    use kernel_hal::{mem::PhysFrame, PAGE_SIZE};

    #[derive(Default)]
    pub(crate) struct RamStore {
        inner: Mutex<RamInner>,
    }

    #[derive(Default)]
    struct RamInner {
        pages: BTreeMap<u64, PhysFrame>,
        next: u64,
        /// Slots it takes before it is full.
        room: Option<usize>,
        /// Loads that fail, for the error path.
        broken: bool,
        loads: usize,
    }

    impl RamStore {
        pub(crate) fn with_room(room: usize) -> Self {
            let store = Self::default();
            store.inner.lock().room = Some(room);
            store
        }
        pub(crate) fn kept(&self) -> usize {
            self.inner.lock().pages.len()
        }
        pub(crate) fn loads(&self) -> usize {
            self.inner.lock().loads
        }
        pub(crate) fn break_loads(&self) {
            self.inner.lock().broken = true;
        }
    }

    impl SwapStore for RamStore {
        fn store(&self, src: PhysAddr) -> Option<u64> {
            let mut inner = self.inner.lock();
            if inner.room.is_some_and(|room| inner.pages.len() >= room) {
                return None;
            }
            let frame = PhysFrame::new_user()?;
            kernel_hal::mem::pmem_copy(frame.paddr(), src, PAGE_SIZE);
            let slot = inner.next;
            inner.next += 1;
            inner.pages.insert(slot, frame);
            Some(slot)
        }
        fn load(&self, slot: u64, dst: PhysAddr) -> ZxResult {
            let mut inner = self.inner.lock();
            inner.loads += 1;
            if inner.broken {
                return Err(crate::ZxError::IO);
            }
            let frame = inner.pages.get(&slot).expect("a slot loaded twice");
            kernel_hal::mem::pmem_copy(dst, frame.paddr(), PAGE_SIZE);
            Ok(())
        }
        fn free(&self, slot: u64) {
            assert!(
                self.inner.lock().pages.remove(&slot).is_some(),
                "a slot freed twice"
            );
        }
    }
}
