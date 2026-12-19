//! The glue of [`super::page_slab`] in the bare-metal allocator: its pages
//! are 4 KiB blocks of the buddy heap itself, in the static arena or in a
//! region the heap grew into; two bitmaps (the arena's pages, the frames
//! of the linear map) say which are slab pages; one lock per class.
//!
//! Pages from the buddy, not from the frame allocator: a slab of frames
//! beside a 512 MiB arena left the arena idle while small objects took
//! RAM the processes needed, and the heap's ceiling and its gate on mmap
//! (`kmem::admit_heap`) counted the idle arena as room. A process filling
//! the kernel heap then ran the machine out of frames before the gate
//! said no, and the shell died with it. Inside the buddy the slab is under
//! the same ceiling, growth and gate as every other block.

use super::page_slab::{self, Class, Owned, Parked};
use super::{HeldByCurrentCpu, Mutex};
use core::alloc::Layout;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// Off until boot turns it on (`main`), once the frame allocator
/// and the linear map are up: an allocation before that took a
/// frame through a linear map that was not there yet. `SLAB=0`
/// leaves it off: every small block from the buddy, as before.
static ON: AtomicBool = AtomicBool::new(false);

static CLASSES: [Mutex<Class>; page_slab::CLASSES] =
    [const { Mutex::new(Class::new()) }; page_slab::CLASSES];

/// Slab pages in regions the heap grew into, by frame.
static OWNED: Owned = Owned::new();

/// Slab pages in the static arena, by page of the arena: its pages are
/// in the kernel image's mapping, not the linear map.
static ARENA_OWNED: Owned = Owned::new();
/// One bit more than the arena's pages: an arena not aligned to a page
/// touches one page more.
static ARENA_WORDS: [AtomicU64; super::KERNEL_HEAP_SIZE / page_slab::PAGE / 64 + 1] =
    [const { AtomicU64::new(0) }; super::KERNEL_HEAP_SIZE / page_slab::PAGE / 64 + 1];

/// This CPU is taking a frame for a slab page (see [`alloc`]).
static REFILLING: [AtomicBool; kernel_hal::cpu_topology::PERCPU_SLOTS] =
    [const { AtomicBool::new(false) }; kernel_hal::cpu_topology::PERCPU_SLOTS];

/// Slab pages held, all classes, the parked ones among them: a page is
/// counted until the buddy has it back.
static PAGES: AtomicUsize = AtomicUsize::new(0);

/// Empty pages freed under the heap lock, waiting to go back (see
/// [`Parked`]).
static PARKED: Parked = Parked::new();

/// Bytes of the objects out of their pages, all classes: live ones and
/// the ones the per-CPU front cache holds. Counted here, on the slab's
/// own path (a front-cache miss or overflow), and not on every
/// allocation: a bitmap test and two counters there cost the heap's
/// hottest path 4 % of the kernel's instructions on fork and mmap.
static OUT: AtomicUsize = AtomicUsize::new(0);

/// Frees refused as not a block of a slab page (leaked).
pub static REFUSED: AtomicUsize = AtomicUsize::new(0);

/// On only once its bitmaps are in: one bit per page of the arena
/// (16 KiB, static), one per frame up to the end of RAM, on frames
/// of its own (2 MiB for 64 GiB).
pub fn set_enabled(on: bool) -> bool {
    if on && !OWNED.installed() && !install_bitmap() {
        return false;
    }
    if on {
        ARENA.store(
            super::HEAP_ARENA_START.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        ARENA_OWNED.install(&ARENA_WORDS);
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

/// Bytes of objects out of their pages (see [`OUT`]).
pub fn out_bytes() -> usize {
    OUT.load(Ordering::Relaxed)
}

/// The linear map's offset, kept here when the bitmap goes in:
/// asked on every allocation and free, and the HAL's own is a
/// call through its config.
static BASE: AtomicUsize = AtomicUsize::new(0);

/// The arena's first byte, kept here with [`BASE`].
static ARENA: AtomicUsize = AtomicUsize::new(0);

/// The page of the arena `addr` is in, counted from the page its first
/// byte is in: the arena is an array of words, aligned to 8 and not to a
/// page, so its pages are the machine's, not 4 KiB steps from its start.
/// Counted from its start, one buddy page straddled two bits, and the
/// buddy blocks on the page after a slab page passed for its objects.
fn arena_page_of(addr: usize) -> Option<usize> {
    let start = ARENA.load(Ordering::Relaxed);
    let off = addr.checked_sub(start)?;
    (off < super::KERNEL_HEAP_SIZE)
        .then_some((addr >> super::PAGE_BITS) - (start >> super::PAGE_BITS))
}

/// The bitmap and bit of the page `addr` is in.
fn bit_of(addr: usize) -> Option<(&'static Owned, usize)> {
    match arena_page_of(addr) {
        Some(p) => Some((&ARENA_OWNED, p)),
        None => frame_of(addr).map(|f| (&OWNED, f)),
    }
}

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
    ARENA_OWNED.installed() && bit_of(addr).is_some_and(|(b, i)| b.test(i))
}

fn page_layout() -> Layout {
    // SAFETY: a power of two, aligned to itself.
    unsafe { Layout::from_size_align_unchecked(page_slab::PAGE, page_slab::PAGE) }
}

/// A 4 KiB block of the buddy, or `None`: none free, or this CPU
/// holds the heap lock. Not grown here: a small object the slab
/// cannot place goes to the buddy, whose refusal grows the heap.
fn take_page() -> Option<usize> {
    let heap = &super::HEAP_ALLOCATOR.0;
    if heap.held_by_current_cpu() {
        return None;
    }
    let mut buddy = heap.lock();
    // SAFETY: the heap lock is held, by this call.
    unsafe { give_back_parked(&mut buddy) };
    buddy.alloc(page_layout()).ok().map(|p| p.as_ptr() as usize)
}

/// A slab page back to the buddy. One this CPU cannot give back now
/// (it holds the heap lock: taking it again would wait for ever) is
/// parked, still counted and still marked in the bitmap, and goes back
/// with the next page any CPU takes or gives.
fn give_page(page: usize) {
    let heap = &super::HEAP_ALLOCATOR.0;
    if heap.held_by_current_cpu() {
        // SAFETY: an empty page off every class list, its header's
        // magic cleared by `Class::free`: no free finds an object on
        // it, and nothing else writes it.
        unsafe { PARKED.push(page) };
        return note_parked(page);
    }
    let mut buddy = heap.lock();
    // SAFETY: the heap lock is held, by this call.
    unsafe {
        give_back_parked(&mut buddy);
        give_back(&mut buddy, page);
    }
}

/// `page` off the bitmap, to the buddy, and off the count: only now,
/// with the buddy holding it, is it no longer the slab's memory.
///
/// # Safety
/// `page` is a block `take_page` had from the buddy, of a page's
/// layout, on no class list, and `buddy` is the heap's locked buddy.
unsafe fn give_back(buddy: &mut Buddy, page: usize) {
    if let Some((b, i)) = bit_of(page) {
        b.clear(i);
    }
    buddy.dealloc(NonNull::new_unchecked(page as *mut u8), page_layout());
    PAGES.fetch_sub(1, Ordering::Relaxed);
}

type Buddy = buddy_system_allocator::Heap<{ super::ORDER }>;

/// Every parked page back to the buddy, whose lock this CPU holds.
///
/// # Safety
/// `buddy` is the heap's locked buddy.
unsafe fn give_back_parked(buddy: &mut Buddy) {
    if PARKED.any() {
        PARKED.take_all(|page| give_back(buddy, page));
    }
}

/// Pages parked so far, for the line below.
static PARKED_EVER: AtomicUsize = AtomicUsize::new(0);

fn note_parked(page: usize) {
    if PARKED_EVER.fetch_add(1, Ordering::Relaxed) < 4 {
        super::emit(format_args!(
            "\n[slab] empty page {:#x} parked: heap lock held by this CPU, \
             it goes back with the next page\n",
            page
        ));
    }
}

/// An object of class `i`, or null: off, the class lock is this
/// CPU's already, or no page. The caller falls back to the buddy.
pub fn alloc(i: usize) -> *mut u8 {
    if !enabled() || CLASSES[i].held_by_current_cpu() {
        return core::ptr::null_mut();
    }
    // SAFETY (both `alloc`s): the class's pages are its own
    // (`free`), and a new page is a buddy block just taken, marked
    // a slab page before its first object leaves.
    if let Some(o) = unsafe { CLASSES[i].lock().alloc(i, || None) } {
        OUT.fetch_add(page_slab::class_size(i), Ordering::Relaxed);
        return o as *mut u8;
    }
    // No partial page. The page is taken OFF the class lock, so the
    // class lock is never held while the heap lock is taken, and
    // once per CPU at a time, so nothing under it can come back
    // here for another page. A nested one goes to the buddy.
    let slot = super::percpu_counter::this_slot();
    if REFILLING[slot].swap(true, Ordering::Acquire) {
        return core::ptr::null_mut();
    }
    let got = take_page();
    REFILLING[slot].store(false, Ordering::Release);
    let Some(page) = got else {
        return core::ptr::null_mut();
    };
    let Some((bits, bit)) = bit_of(page).filter(|_| page % page_slab::PAGE == 0) else {
        // Neither the arena nor the linear map, or not a whole
        // page: not one the bitmaps can name, so not one a free
        // could find.
        PAGES.fetch_add(1, Ordering::Relaxed);
        give_page(page);
        return core::ptr::null_mut();
    };
    let mut fresh = Some(page);
    let obj = unsafe {
        CLASSES[i].lock().alloc(i, || {
            let page = fresh.take()?;
            bits.set(bit);
            PAGES.fetch_add(1, Ordering::Relaxed);
            Some(page)
        })
    };
    // Another CPU filled the list in between: the page goes back.
    if let Some(page) = fresh {
        PAGES.fetch_add(1, Ordering::Relaxed);
        give_page(page);
    }
    obj.map_or(core::ptr::null_mut(), |o| {
        OUT.fetch_add(page_slab::class_size(i), Ordering::Relaxed);
        o as *mut u8
    })
}

/// Whether `addr`, inside a slab page, is the start of an object of
/// `size` bytes, a power of two: the buddy's rounding of a block, and
/// the front cache's class. Without [`page_slab::class_of`]'s
/// rounding: asked on every free and every front-cache pop.
pub fn is_object_pow2(addr: usize, size: usize) -> bool {
    let i = (size.trailing_zeros() as usize).wrapping_sub(page_slab::MIN_SHIFT);
    // SAFETY: `owns(addr)`, checked by the caller. A class out of
    // range is refused here.
    i < page_slab::CLASSES && unsafe { page_slab::is_object(addr, i) }
}

/// Why a free of a block of a slab page is refused before anything
/// counts it ([`check_free`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unfreeable {
    /// Not the start of an object of its class.
    NotObject,
    /// Free in its page already.
    Free,
    /// In a front cache already: freed once, not handed out since.
    Cached,
}

/// Whether `addr`, inside a slab page, may be freed as a block of
/// `size` bytes (a power of two, as in [`is_object_pow2`]): an object
/// of its page, out of it, and not held by a front cache. Asked by the
/// heap's free before the front cache or a counter sees the block, so
/// that a second free changes no list and no figure.
///
/// A front cache marks the blocks it holds; a free that finds that
/// cache's lock busy goes to the page without passing its check, and
/// the page counts a cached block as out. The mark is read here so
/// that such a free cannot put the block in its page as well.
pub fn check_free(addr: usize, size: usize) -> Result<(), Unfreeable> {
    let i = (size.trailing_zeros() as usize).wrapping_sub(page_slab::MIN_SHIFT);
    if i >= page_slab::CLASSES {
        return Err(Unfreeable::NotObject);
    }
    // SAFETY: `owns(addr)`, checked by the caller.
    match unsafe { page_slab::object(addr, i) } {
        page_slab::Object::Not => Err(Unfreeable::NotObject),
        page_slab::Object::Free => Err(Unfreeable::Free),
        page_slab::Object::Out => {
            // SAFETY: an object out of its page, of at least 16 bytes,
            // that the caller is freeing: its second word is readable.
            let mark = unsafe {
                core::ptr::read_volatile((addr + core::mem::size_of::<usize>()) as *const usize)
            };
            if mark == super::free_lists::tag_of(addr) {
                Err(Unfreeable::Cached)
            } else {
                Ok(())
            }
        }
    }
}

/// A free [`check_free`] refused: leaked (it is not the caller's to
/// free), with a line.
pub fn refuse_free(addr: usize, why: Unfreeable) {
    refuse(
        addr,
        match why {
            Unfreeable::NotObject => "not an object start",
            Unfreeable::Free => "double free: already free in its page",
            Unfreeable::Cached => "double free: already in a front cache",
        },
    );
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
    // it goes back to the buddy off the lock, cleared from the
    // bitmap first.
    let r = unsafe { CLASSES[i].lock().free(i, addr, |page| gone = Some(page)) };
    if r.is_ok() {
        OUT.fetch_sub(page_slab::class_size(i), Ordering::Relaxed);
    }
    if let Some(page) = gone {
        give_page(page);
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
