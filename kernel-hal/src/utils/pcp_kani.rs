//! zCore's per-CPU frame lists (`zCore/src/memory_x86_64/pcp.rs`), proved
//! with Kani.
//!
//! The lists sit between every single-frame allocation and the bitmap
//! (`frame_bitmap_kani.rs` proves the bitmap). A frame lives in exactly one
//! place: free in the bitmap, parked in a list, or held by whoever it was
//! handed to. A list that lost one leaks RAM until reboot; one that kept a
//! frame it also gave back hands it to two owners.
//!
//! The file is compiled here as it is, unchanged (`#[path]`), three times, each
//! time with what it takes from zCore supplied around it: the bitmap, the
//! lock, the counter of parked bytes and `note_frames_level`. The bitmap is
//! smaller than zCore's `BitAlloc16M`: the lists only call `alloc` and
//! `dealloc` on it, which the bitmap proofs cover. `cpu_id` is stubbed to one
//! CPU, since the lists of different CPUs share no state but the bitmap.
//!
//! - `pcp_kani_small::any_steps_keep_every_frame_in_one_place`: 16 frames, any of
//!   them free, then any 2 operations: `alloc`, `free` of any frame
//!   the caller holds (and to the bitmap itself when `free` says no, as
//!   `frame_dealloc` does), or `drain_all`. This covers a refill that finds
//!   the bitmap empty or short of a batch, and every order of two of the
//!   three.
//! - `pcp_kani_refill::a_refill_takes_a_whole_batch`: 48 frames, any of them
//!   free and the lists empty, then any one operation: an `alloc` here
//!   refills from a bitmap that may hold a whole batch (32) or more, and
//!   parks all but the one it hands out.
//! - `pcp_kani_full::a_full_list_gives_a_batch_back`: 256 frames, a list filled to
//!   its `CAPACITY` by `free`, then one more `free`, which
//!   gives a batch back to the bitmap first, then any free frames and any
//!   one operation as above. 16 frames cannot fill a list of 128.
//!
//! Each checks every frame `alloc` hands out is not held already, and at
//! the end drains every list and checks that every frame is exactly once
//! either held or free in the bitmap, and that the parked-bytes counter was
//! exactly what the drain moved.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicUsize, Ordering};

pub(super) const PAGE_BITS: usize = 12;

/// zCore's lock, as the lists use it: `lock` and `try_lock`. One thread, so
/// never contended; the state still says whether it is held, so a lock
/// taken twice fails the proof.
pub struct Mutex<T> {
    state: AtomicUsize,
    data: UnsafeCell<T>,
}

// Not 0: Kani 0.68 can make a mutable static whose bytes equal a constant
// elsewhere the same object (docs/README-kani.md).
const FREE: usize = 0x6b61_6e69_10c0_0000;
const HELD: usize = FREE + 1;

unsafe impl<T: Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    pub const fn new(t: T) -> Self {
        Mutex {
            state: AtomicUsize::new(FREE),
            data: UnsafeCell::new(t),
        }
    }
    pub fn try_lock(&self) -> Option<Guard<'_, T>> {
        (self.state.swap(HELD, Ordering::Acquire) == FREE).then(|| Guard(self))
    }
    pub fn lock(&self) -> Guard<'_, T> {
        self.try_lock().expect("a lock this thread already holds")
    }
}

pub struct Guard<'a, T>(&'a Mutex<T>);

impl<T> Deref for Guard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.0.data.get() }
    }
}
impl<T> DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.0.data.get() }
    }
}
impl<T> Drop for Guard<'_, T> {
    fn drop(&mut self) {
        self.0.state.store(FREE, Ordering::Release);
    }
}

/// zCore's `PerCpuCounter`, as the lists use it.
pub struct Counter(pub(super) AtomicUsize);

pub(super) const COUNT_FROM: usize = 0x6b61_6e69_c0c0_0000;

/// One CPU: see the module comment.
pub(super) fn one_cpu() -> u8 {
    0
}

impl Counter {
    pub fn add(&self, delta: usize) {
        self.0.fetch_add(delta, Ordering::Relaxed);
    }
    pub fn sub(&self, delta: usize) {
        let before = self.0.fetch_sub(delta, Ordering::Relaxed);
        assert!(before - COUNT_FROM >= delta, "parked bytes went negative");
    }
    pub fn get(&self) -> usize {
        self.0.load(Ordering::Relaxed) - COUNT_FROM
    }
}

/// Everything in one world but `mod pcp` itself; see `pcp_kani_small.rs`.
macro_rules! pcp_world {
    ($bitmap:ty, $n:expr, $fill:expr, $steps:expr, $harness:ident, $unwind:expr) => {
        use super::pcp_kani::{Counter, Mutex, COUNT_FROM, PAGE_BITS};
        use bitmap_allocator::BitAlloc;
        use core::sync::atomic::AtomicUsize;

        const N: usize = $n;

        static FRAMES_CACHED: Counter = Counter(AtomicUsize::new(COUNT_FROM));
        static FRAME_ALLOCATOR: Mutex<$bitmap> = Mutex::new(<$bitmap>::DEFAULT);

        fn note_frames_level() {}

        // `mod pcp` comes from the file that uses this macro: a `#[path]`
        // inside a macro resolves under a directory that does not exist.

        /// `f(i)` for every frame, in loops of 16 (see
        /// `frame_bitmap_kani.rs`).
        fn each(mut f: impl FnMut(usize)) {
            for hi in 0..N / 16 {
                for lo in 0..16 {
                    f(hi * 16 + lo);
                }
            }
        }

        #[kani::proof]
        #[kani::stub(crate::cpu::cpu_id, crate::utils::pcp_kani::one_cpu)]
        #[kani::unwind($unwind)]
        fn $harness() {
            let mut held = [true; N];
            if $fill {
                // A full list of frames the caller held, then one more
                // free: the list gives a batch back to make room.
                each(|i| {
                    if i <= pcp::CAPACITY {
                        assert!(pcp::free(i), "a list with room refused a frame");
                        held[i] = false;
                    }
                });
            }
            // Any of the frames still held is free in the bitmap.
            each(|i| {
                if held[i] && kani::any() {
                    held[i] = false;
                    FRAME_ALLOCATOR.lock().dealloc(i);
                }
            });
            for _ in 0..$steps {
                match kani::any::<u8>() % 3 {
                    0 => {
                        if let Some(f) = pcp::alloc() {
                            assert!(f < N && !held[f], "handed out a frame that was not free");
                            held[f] = true;
                        }
                    }
                    1 => {
                        let f: usize = kani::any();
                        kani::assume(f < N && held[f]);
                        held[f] = false;
                        if !pcp::free(f) {
                            FRAME_ALLOCATOR.lock().dealloc(f);
                        }
                    }
                    _ => {
                        pcp::drain_all();
                    }
                }
            }
            // Every frame exactly once held or free, once drained.
            let parked = FRAMES_CACHED.get();
            let moved = pcp::drain_all();
            assert_eq!(parked, moved << PAGE_BITS, "the counter lost track");
            assert_eq!(FRAMES_CACHED.get(), 0);
            let ba = FRAME_ALLOCATOR.lock();
            each(|i| assert!(held[i] != ba.test(i), "a frame lost or owned twice"));
        }
    };
}
