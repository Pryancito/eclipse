//! The glue of [`super::page_slab`] in the bare-metal allocator: its pages
//! are frames from the frame allocator, seen through the linear map; a
//! bitmap over frames says which are slab pages; one lock per class.

use super::page_slab::{self, Class, Owned};
use super::{HeldByCurrentCpu, Mutex};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Off until boot turns it on (`main`), once the frame allocator
/// and the linear map are up: an allocation before that took a
/// frame through a linear map that was not there yet. `SLAB=0`
/// leaves it off: every small block from the buddy, as before.
static ON: AtomicBool = AtomicBool::new(false);

static CLASSES: [Mutex<Class>; page_slab::CLASSES] =
    [const { Mutex::new(Class::new()) }; page_slab::CLASSES];

static OWNED: Owned = Owned::new();

/// Slab pages held, all classes.
static PAGES: AtomicUsize = AtomicUsize::new(0);

/// Frees refused as not a block of a slab page (leaked).
pub static REFUSED: AtomicUsize = AtomicUsize::new(0);

/// On only once its bitmap is in: one bit per frame up to the
/// end of RAM, on frames of its own (2 MiB for 64 GiB).
pub fn set_enabled(on: bool) -> bool {
    if on && !OWNED.installed() && !install_bitmap() {
        return false;
    }
    ON.store(on, Ordering::Relaxed);
    true
}

fn install_bitmap() -> bool {
    let end = kernel_hal::mem::free_pmem_regions()
        .iter()
        .map(|r| r.end)
        .max()
        .unwrap_or(0)
        .min(super::MAX_MANAGED_PADDR_EXCLUSIVE);
    let words = (end >> super::PAGE_BITS).div_ceil(64);
    let bytes = words * core::mem::size_of::<u64>();
    let frames = bytes.div_ceil(page_slab::PAGE);
    if words == 0 {
        return false;
    }
    let Some(pa) = super::frame_alloc(frames, 0) else {
        return false;
    };
    let va = kernel_hal::mem::phys_to_virt(pa);
    // SAFETY: `frames` frames just taken, in the linear map, kept
    // for ever; zero is a clear `AtomicU64`.
    let words = unsafe {
        core::ptr::write_bytes(va as *mut u8, 0, frames * page_slab::PAGE);
        core::slice::from_raw_parts(va as *const core::sync::atomic::AtomicU64, words)
    };
    BASE.store(kernel_hal::mem::phys_to_virt(0), Ordering::Relaxed);
    OWNED.install(words)
}

pub fn enabled() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Bytes of slab pages held.
pub fn bytes() -> usize {
    PAGES.load(Ordering::Relaxed) * page_slab::PAGE
}

/// The linear map's offset, kept here when the bitmap goes in:
/// asked on every allocation and free, and the HAL's own is a
/// call through its config.
static BASE: AtomicUsize = AtomicUsize::new(0);

fn frame_of(addr: usize) -> Option<usize> {
    let base = BASE.load(Ordering::Relaxed);
    let pa = addr.checked_sub(base)?;
    (pa < super::MAX_MANAGED_PADDR_EXCLUSIVE).then_some(pa >> super::PAGE_BITS)
}

/// Whether `addr` is inside a slab page. A bit test.
#[inline]
pub fn owns(addr: usize) -> bool {
    // Asked on every free from the first one, before the HAL has
    // its config: the linear map's offset is not readable then,
    // and nothing can be a slab page before the bitmap is in.
    OWNED.installed() && frame_of(addr).is_some_and(|f| OWNED.test(f))
}

/// An object of class `i`, or null: off, the class lock is this
/// CPU's already, or no frame. The caller falls back to the buddy.
pub fn alloc(i: usize) -> *mut u8 {
    if !enabled() || CLASSES[i].held_by_current_cpu() {
        return core::ptr::null_mut();
    }
    // SAFETY (both `alloc`s): the class's pages are its own
    // (`free`), and a new page is a frame just taken, marked a
    // slab page before its first object leaves.
    if let Some(o) = unsafe { CLASSES[i].lock().alloc(i, || None) } {
        return o as *mut u8;
    }
    // No partial page. The frame is taken OFF the class lock: a
    // frame allocator short of frames runs the shrinkers, and
    // what they free may be objects of this very class.
    let Some(pa) = super::frame_alloc(1, 0) else {
        return core::ptr::null_mut();
    };
    let mut fresh = Some(pa);
    let obj = unsafe {
        CLASSES[i].lock().alloc(i, || {
            let pa = fresh.take()?;
            OWNED.set(pa >> super::PAGE_BITS);
            PAGES.fetch_add(1, Ordering::Relaxed);
            Some(kernel_hal::mem::phys_to_virt(pa))
        })
    };
    // Another CPU filled the list in between: the frame goes back.
    if let Some(pa) = fresh {
        super::frame_dealloc(pa);
    }
    obj.map_or(core::ptr::null_mut(), |o| o as *mut u8)
}

/// Give back a block of a slab page. A block that is not an
/// object of its page, or a lock this CPU already holds, leaks
/// it, with a line: a leak is bytes, a wild write into a free
/// list is the machine.
pub fn free(ptr: *mut u8) {
    let addr = ptr as usize;
    // SAFETY: `owns(addr)`, checked by the caller: a live slab
    // page, whose header names its class.
    let Some(i) = (unsafe { page_slab::class_of_page(addr) }) else {
        return refuse(addr, "no slab header");
    };
    if i >= page_slab::CLASSES || CLASSES[i].held_by_current_cpu() {
        return refuse(addr, "class lock held by this CPU");
    }
    let mut gone = None;
    // SAFETY: as above. A page given up is off the class's list
    // when the lock goes, so nothing can take an object of it;
    // its frame goes back off the lock, cleared from the bitmap
    // first.
    let r = unsafe { CLASSES[i].lock().free(i, addr, |page| gone = Some(page)) };
    if let Some(page) = gone {
        let pa = kernel_hal::mem::virt_to_phys(page);
        OWNED.clear(pa >> super::PAGE_BITS);
        PAGES.fetch_sub(1, Ordering::Relaxed);
        super::frame_dealloc(pa);
    }
    if let Err(fault) = r {
        refuse(
            addr,
            match fault {
                page_slab::Fault::NotSlab => "not a slab page",
                page_slab::Fault::WrongClass => "wrong class",
                page_slab::Fault::Misaligned => "not an object start",
                page_slab::Fault::DoubleFree => "double free",
            },
        );
    }
}

fn refuse(addr: usize, why: &str) {
    if REFUSED.fetch_add(1, Ordering::Relaxed) < 8 {
        super::emit(format_args!(
            "\n[slab] free of {:#x} refused ({}): block leaked\n",
            addr, why
        ));
    }
}
