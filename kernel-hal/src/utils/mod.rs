#[cfg(any(not(feature = "libos"), test))]
use core::cell::UnsafeCell;

pub(crate) mod page_table;
pub(crate) mod pte;
pub(crate) mod resident;

#[cfg(test)]
pub(crate) mod test_frames;

#[cfg(all(kani, feature = "libos"))]
pub(crate) mod kani_pmem;

#[cfg(all(kani, feature = "libos"))]
mod frame_bitmap_kani;
#[cfg(all(kani, feature = "libos"))]
mod page_walk_kani;

#[cfg(all(kani, feature = "libos"))]
#[macro_use]
mod pcp_kani;
#[cfg(all(kani, feature = "libos"))]
mod pcp_kani_full;
#[cfg(all(kani, feature = "libos"))]
mod pcp_kani_refill;
#[cfg(all(kani, feature = "libos"))]
mod pcp_kani_small;

pub(crate) mod init_once;

pub mod deferred_job;
pub mod lazy_init;
pub mod mpsc_queue;

#[cfg(any(not(feature = "libos"), test))]
pub struct PerCpuCell<T>(pub UnsafeCell<T>);

#[cfg(any(not(feature = "libos"), test))]
// #Safety: Only the corresponding cpu will access it.
unsafe impl<T> Sync for PerCpuCell<T> {}

#[cfg(any(not(feature = "libos"), test))]
impl<T> PerCpuCell<T> {
    pub const fn new(t: T) -> Self {
        Self(UnsafeCell::new(t))
    }

    pub fn get(&self) -> &T {
        unsafe { &*self.0.get() }
    }

    #[allow(clippy::mut_from_ref)]
    pub fn get_mut(&self) -> &mut T {
        unsafe { &mut *self.0.get() }
    }
}
