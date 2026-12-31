//! Where zram keeps compressed pages: whole frames cut into objects of one
//! size each, a size class every [`STEP`] bytes, so a page that compresses
//! to 900 bytes takes 1024 and four of them share a frame. A page that
//! compresses to more than [`MAX_PACKED`] is kept as it is, a frame of its
//! own (Linux's "huge" page). A frame goes back to the allocator once its
//! last object goes: the pool is as large as what it holds, rounded up to
//! a frame per class.
//!
//! Linux's `zsmalloc` also lets an object straddle two frames and moves
//! objects to empty frames out (compaction); this does neither, and wastes
//! up to a class step per object instead.

use alloc::vec::Vec;
use kernel_hal::mem::PhysFrame;

pub(super) const PAGE: usize = 4096;
/// Bytes between two size classes.
const STEP: usize = 128;
/// The largest packed object: a page that compresses to more than this is
/// kept whole.
pub(super) const MAX_PACKED: usize = 3072;
/// Classes of packed objects, then one of whole pages.
const PACKED: usize = MAX_PACKED / STEP;
const CLASSES: usize = PACKED + 1;

/// Where an object is: its class, frame and place there, and its length.
/// Bits 63..48 the length, 47..40 the class, 39..8 the frame, 7..0 the
/// object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Handle(u64);

impl Handle {
    fn new(class: usize, frame: usize, obj: usize, len: usize) -> Self {
        Handle((len as u64) << 48 | (class as u64) << 40 | (frame as u64) << 8 | obj as u64)
    }
    pub(super) fn len(self) -> usize {
        (self.0 >> 48) as usize
    }
    /// Whether this object is a page kept as it was.
    pub(super) fn is_whole(self) -> bool {
        self.class() == PACKED
    }
    fn class(self) -> usize {
        (self.0 >> 40 & 0xff) as usize
    }
    fn frame(self) -> usize {
        (self.0 >> 8 & 0xffff_ffff) as usize
    }
    fn obj(self) -> usize {
        (self.0 & 0xff) as usize
    }
    pub(super) fn raw(self) -> u64 {
        self.0
    }
    pub(super) fn from_raw(raw: u64) -> Self {
        Handle(raw)
    }
}

fn size_of(class: usize) -> usize {
    if class == PACKED {
        PAGE
    } else {
        (class + 1) * STEP
    }
}

/// The `used` bits of a frame of `class` with every object taken.
fn full_mask(class: usize) -> u32 {
    let per = PAGE / size_of(class);
    if per == 32 {
        u32::MAX
    } else {
        (1u32 << per) - 1
    }
}

fn class_of(len: usize) -> usize {
    if len > MAX_PACKED {
        PACKED
    } else {
        len.max(1).div_ceil(STEP) - 1
    }
}

struct Slab {
    frame: PhysFrame,
    /// Objects in use, a bit each (at most 32: 4096 / 128).
    used: u32,
}

#[derive(Default)]
struct Class {
    slabs: Vec<Option<Slab>>,
    /// Places in `slabs` with no frame, for the next one.
    empty: Vec<usize>,
    /// Frames that may have room: checked when taken.
    room: Vec<usize>,
}

/// The pool.
pub(super) struct Pool {
    classes: Vec<Class>,
    frames: usize,
}

impl Pool {
    pub(super) fn new() -> Self {
        Pool {
            classes: (0..CLASSES).map(|_| Class::default()).collect(),
            frames: 0,
        }
    }

    /// Frames the pool holds.
    pub(super) fn frames(&self) -> usize {
        self.frames
    }

    /// Keep `data` (at most a page). `None` when there is no frame for it,
    /// or no heap for the pool's own lists. `reclaim` for a page reclaim
    /// moves out: its frame may come from what the allocator keeps for the
    /// kernel, as the pages it frees are what refills that (Linux's
    /// `PF_MEMALLOC`); a write to the disk takes a frame as userspace does.
    pub(super) fn put(&mut self, data: &[u8], reclaim: bool) -> Option<Handle> {
        debug_assert!(data.len() <= PAGE);
        let class_idx = class_of(data.len());
        let size = size_of(class_idx);
        let full = full_mask(class_idx);
        let class = &mut self.classes[class_idx];
        let at = loop {
            match class.room.last().copied() {
                Some(at) if class.slabs[at].as_ref().is_some_and(|s| s.used != full) => break at,
                Some(_) => {
                    class.room.pop();
                }
                None => {
                    class.room.try_reserve(1).ok()?;
                    let frame = if reclaim {
                        PhysFrame::new()?
                    } else {
                        PhysFrame::new_user()?
                    };
                    let slab = Some(Slab { frame, used: 0 });
                    let at = match class.empty.pop() {
                        Some(at) => {
                            class.slabs[at] = slab;
                            at
                        }
                        None => {
                            class.slabs.try_reserve(1).ok()?;
                            class.slabs.push(slab);
                            class.slabs.len() - 1
                        }
                    };
                    self.frames += 1;
                    class.room.push(at);
                    break at;
                }
            }
        };
        let slab = class.slabs[at].as_mut().unwrap();
        let obj = (!slab.used).trailing_zeros() as usize;
        slab.used |= 1 << obj;
        kernel_hal::mem::pmem_write(slab.frame.paddr() + obj * size, data);
        Some(Handle::new(class_idx, at, obj, data.len()))
    }

    /// The bytes of `h` into `out`, which holds at least its length.
    pub(super) fn get(&self, h: Handle, out: &mut [u8]) {
        let slab = self.classes[h.class()].slabs[h.frame()]
            .as_ref()
            .expect("zram: a handle to a frame let go of");
        let size = size_of(h.class());
        kernel_hal::mem::pmem_read(slab.frame.paddr() + h.obj() * size, &mut out[..h.len()]);
    }

    /// `h` is not wanted any more.
    pub(super) fn drop_handle(&mut self, h: Handle) {
        let class = &mut self.classes[h.class()];
        let slot = &mut class.slabs[h.frame()];
        let slab = slot.as_mut().expect("zram: an object let go of twice");
        debug_assert!(
            slab.used & 1 << h.obj() != 0,
            "zram: an object let go of twice"
        );
        let was_full = slab.used == full_mask(h.class());
        slab.used &= !(1 << h.obj());
        if slab.used == 0 {
            *slot = None;
            self.frames -= 1;
            // Pushed into room already reserved for it: `empty` never holds
            // more than `slabs` has places.
            if class.empty.try_reserve(1).is_ok() {
                class.empty.push(h.frame());
            }
        } else if was_full && class.room.try_reserve(1).is_ok() {
            class.room.push(h.frame());
        }
    }
}
