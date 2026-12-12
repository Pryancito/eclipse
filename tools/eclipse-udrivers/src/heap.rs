//! A heap for a driver that keeps the memory it frees.
//!
//! The C library gives a block of a few kilobytes or more back to the
//! kernel the moment it is freed, and asks for it again at the next
//! request: an `mmap`, the faults of the first touch and a `munmap`, with
//! the address space changed under every thread of the process each time.
//! In the kernel the same buffer came from a heap that kept it. A driver
//! that makes one per request (a list's 32 KiB answer, a reply's bytes) paid
//! for that on every request: 480 us for 32 KiB against 1.5 us for 64 bytes,
//! as `udrv-nvidia alloc-check` measured it in QEMU.
//!
//! [`Kept`] is a `GlobalAlloc` over the C library's that keeps what is
//! freed, by size: a block of [`MIN`] to [`MAX`] bytes is rounded up to a
//! power of two and, freed, goes on that size's list for the next one of
//! the size to take. Each list keeps [`keep`] blocks at most, so what a
//! burst leaves behind is bounded; the rest goes back as before. Smaller
//! and bigger blocks are the C library's alone.

use std::alloc::{GlobalAlloc, Layout, System};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The smallest block kept: below it the C library's own lists are fast.
pub const MIN: usize = 1 << MIN_LOG2;
/// The biggest block kept.
pub const MAX: usize = 1 << MAX_LOG2;
const MIN_LOG2: u32 = 8;
const MAX_LOG2: u32 = 20;
const CLASSES: usize = (MAX_LOG2 - MIN_LOG2 + 1) as usize;

/// What a block of a class is aligned to at most: a page. One asked for
/// with more is the C library's.
const ALIGN_MAX: usize = 4096;

/// How many freed blocks of `size` bytes a list keeps: 4 MiB of them, and
/// no fewer than 4 nor more than 256.
pub const fn keep(size: usize) -> usize {
    let n = (4 << 20) / size;
    if n < 4 {
        4
    } else if n > 256 {
        256
    } else {
        n
    }
}

/// The class of a block of `layout`, if it is one that is kept.
fn class_of(layout: Layout) -> Option<usize> {
    let size = layout.size();
    if !(MIN / 2 + 1..=MAX).contains(&size) || layout.align() > ALIGN_MAX {
        return None;
    }
    let log2 = size.next_power_of_two().trailing_zeros().max(MIN_LOG2);
    let class = (log2 - MIN_LOG2) as usize;
    // A class's block is aligned to its size (to a page at most): a smaller
    // block asked for with more alignment than that (256 bytes on a page)
    // would come back misaligned, so it is the C library's.
    if layout.align() > layout_of_class(class).align() {
        return None;
    }
    Some(class)
}

/// The size of the blocks of class `class`.
const fn size_of_class(class: usize) -> usize {
    MIN << class
}

/// How every block of `class` is asked of the C library, whatever asked
/// for it: any of them fits any request of the class.
fn layout_of_class(class: usize) -> Layout {
    let size = size_of_class(class);
    // SAFETY: a power of two no bigger than a page, and a size that is a
    // multiple of it.
    unsafe { Layout::from_size_align_unchecked(size, size.min(ALIGN_MAX)) }
}

/// The freed blocks of one class: each holds the address of the next in
/// its first word.
struct List {
    busy: AtomicBool,
    head: AtomicUsize,
    len: AtomicUsize,
}

impl List {
    const fn new() -> Self {
        Self {
            busy: AtomicBool::new(false),
            head: AtomicUsize::new(0),
            len: AtomicUsize::new(0),
        }
    }

    /// The list is this thread's until `f` returns. What `f` does is a
    /// handful of loads and stores, so another thread waits by looking
    /// again, and gives the CPU away if the holder was put off it.
    fn with<T>(&self, f: impl FnOnce() -> T) -> T {
        let mut looks = 0u32;
        while self
            .busy
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            looks += 1;
            if looks.is_multiple_of(64) {
                std::thread::yield_now();
            } else {
                std::hint::spin_loop();
            }
        }
        let r = f();
        self.busy.store(false, Ordering::Release);
        r
    }

    fn take(&self) -> *mut u8 {
        if self.len.load(Ordering::Relaxed) == 0 {
            return ptr::null_mut();
        }
        self.with(|| {
            let block = self.head.load(Ordering::Relaxed) as *mut u8;
            if !block.is_null() {
                // SAFETY: a block on the list is at least `MIN` bytes, its
                // own, and holds the next one's address since `put`.
                let next = unsafe { (block as *mut usize).read() };
                self.head.store(next, Ordering::Relaxed);
                self.len.fetch_sub(1, Ordering::Relaxed);
            }
            block
        })
    }

    /// Keep `block`, unless the list holds `most` already. Whether it was
    /// kept.
    fn put(&self, block: *mut u8, most: usize) -> bool {
        if self.len.load(Ordering::Relaxed) >= most {
            return false;
        }
        self.with(|| {
            // SAFETY: the block is freed, at least `MIN` bytes and aligned
            // to a word at least: its first word is the list's.
            unsafe { (block as *mut usize).write(self.head.load(Ordering::Relaxed)) };
            self.head.store(block as usize, Ordering::Relaxed);
            self.len.fetch_add(1, Ordering::Relaxed);
        });
        true
    }
}

static LISTS: [List; CLASSES] = [const { List::new() }; CLASSES];

/// The C library's heap, keeping what is freed of [`MIN`] to [`MAX`] bytes.
pub struct Kept;

// SAFETY: a block is the C library's, asked with the layout of its class
// (which fits every request of the class) or with the caller's own; it is
// given to one caller at a time, and goes back with the layout it was
// asked with.
unsafe impl GlobalAlloc for Kept {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let Some(class) = class_of(layout) else {
            return System.alloc(layout);
        };
        let kept = LISTS[class].take();
        if !kept.is_null() {
            return kept;
        }
        System.alloc(layout_of_class(class))
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let Some(class) = class_of(layout) else {
            return System.alloc_zeroed(layout);
        };
        let kept = LISTS[class].take();
        if !kept.is_null() {
            ptr::write_bytes(kept, 0, layout.size());
            return kept;
        }
        System.alloc_zeroed(layout_of_class(class))
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        let Some(class) = class_of(layout) else {
            return System.dealloc(block, layout);
        };
        if !LISTS[class].put(block, keep(size_of_class(class))) {
            System.dealloc(block, layout_of_class(class));
        }
    }

    unsafe fn realloc(&self, block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let Ok(new) = Layout::from_size_align(new_size, layout.align()) else {
            return ptr::null_mut();
        };
        match (class_of(layout), class_of(new)) {
            // The block has the room already.
            (Some(a), Some(b)) if a == b => block,
            (None, None) => System.realloc(block, layout, new_size),
            _ => {
                let to = self.alloc(new);
                if !to.is_null() {
                    ptr::copy_nonoverlapping(block, to, layout.size().min(new_size));
                    self.dealloc(block, layout);
                }
                to
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(size: usize) -> Layout {
        Layout::from_size_align(size, 8).unwrap()
    }

    #[test]
    fn a_size_goes_to_the_power_of_two_that_holds_it_and_the_ends_are_left_out() {
        assert_eq!(class_of(layout(64)), None);
        assert_eq!(class_of(layout(MIN / 2)), None);
        assert_eq!(class_of(layout(MIN / 2 + 1)), Some(0));
        assert_eq!(class_of(layout(MIN)), Some(0));
        assert_eq!(class_of(layout(MIN + 1)), Some(1));
        assert_eq!(class_of(layout(32 << 10)), Some(7));
        assert_eq!(size_of_class(7), 32 << 10);
        assert_eq!(class_of(layout(MAX)), Some(CLASSES - 1));
        assert_eq!(class_of(layout(MAX + 1)), None);
        // More than a page of alignment is not a class's.
        assert_eq!(
            class_of(Layout::from_size_align(8192, 8192).unwrap()),
            None
        );
        assert!(class_of(Layout::from_size_align(8192, 4096).unwrap()).is_some());
        // Nor more than its own size: its blocks are aligned to that only.
        assert_eq!(class_of(Layout::from_size_align(256, 4096).unwrap()), None);
        assert_eq!(class_of(Layout::from_size_align(1000, 2048).unwrap()), None);
        assert!(class_of(Layout::from_size_align(1000, 1024).unwrap()).is_some());
    }

    #[test]
    fn a_small_block_with_a_big_alignment_is_aligned() {
        let l = Layout::from_size_align(300, 4096).unwrap();
        // SAFETY: blocks of this test's, freed with the layout they were
        // asked with.
        unsafe {
            for _ in 0..4 {
                let a = Kept.alloc(l);
                assert!(!a.is_null());
                assert_eq!(a as usize % 4096, 0, "{a:p}");
                Kept.dealloc(a, l);
            }
        }
    }

    #[test]
    fn a_list_keeps_a_bounded_number_of_blocks() {
        assert_eq!(keep(MIN), 256);
        assert_eq!(keep(32 << 10), 128);
        assert_eq!(keep(MAX), 4);
    }

    #[test]
    fn a_freed_block_is_the_next_one_of_its_size_and_comes_back_zeroed() {
        // A class no other test uses, so the list is this test's alone.
        let l = layout(300 << 10);
        // SAFETY: blocks of this test's, used within their size and freed
        // with the layout they were asked with.
        unsafe {
            let a = Kept.alloc_zeroed(l);
            assert!(!a.is_null());
            a.write_bytes(0xa5, l.size());
            Kept.dealloc(a, l);
            let b = Kept.alloc_zeroed(l);
            assert_eq!(a, b, "the block freed is the one given");
            assert!(std::slice::from_raw_parts(b, l.size())
                .iter()
                .all(|&x| x == 0));
            Kept.dealloc(b, l);
        }
    }

    #[test]
    fn growing_within_the_class_keeps_the_block_and_past_it_keeps_the_bytes() {
        let l = layout(70 << 10);
        // SAFETY: as above.
        unsafe {
            let a = Kept.alloc(l);
            a.write_bytes(7, l.size());
            let same = Kept.realloc(a, l, 100 << 10);
            assert_eq!(same, a);
            let l2 = layout(100 << 10);
            let moved = Kept.realloc(same, l2, 200 << 10);
            assert!(!moved.is_null());
            assert!(std::slice::from_raw_parts(moved, 70 << 10)
                .iter()
                .all(|&x| x == 7));
            Kept.dealloc(moved, layout(200 << 10));
        }
    }

    #[test]
    fn what_a_list_has_no_room_for_goes_back_to_the_c_library() {
        let l = layout(MAX);
        let most = keep(MAX);
        // SAFETY: as above.
        unsafe {
            let blocks: Vec<*mut u8> = (0..most + 3).map(|_| Kept.alloc(l)).collect();
            for &b in &blocks {
                Kept.dealloc(b, l);
            }
            assert_eq!(LISTS[CLASSES - 1].len.load(Ordering::Relaxed), most);
        }
    }
}
