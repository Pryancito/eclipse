//! How many heap requests a piece of code makes, for the tests that hold one
//! to a number: the test binary's allocator, counting per thread.

extern crate std;

use core::cell::Cell;
use std::alloc::{GlobalAlloc, Layout, System};

std::thread_local! {
    static ASKED: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

fn asked() {
    // A thread on its way out has no counter any more, and no test either.
    let _ = ASKED.try_with(|n| n.set(n.get() + 1));
}

// SAFETY: `System`'s, with a count beside it.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        asked();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        asked();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        asked();
        unsafe { System.realloc(at, layout, size) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// The heap requests this thread makes while `f` runs, and its answer.
pub(crate) fn requests<R>(f: impl FnOnce() -> R) -> (usize, R) {
    let before = ASKED.with(Cell::get);
    let answer = f();
    (ASKED.with(Cell::get) - before, answer)
}
