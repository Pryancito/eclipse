//! Small kernel objects packed on whole 4 KiB pages: Linux's slab, in its
//! simplest shape.
//!
//! The buddy heap is one arena that grows in chunks up to a ceiling (RAM/8,
//! between 2 and 8 GiB). Every small block went straight into it, so a
//! burst of small objects (a `VmMapping` is 336 bytes, and a program can
//! make a million of them) left free bytes scattered between live ones
//! when it ended: no block big enough for the next large request, and no
//! grown region whole enough to give back. Linux keeps `kmalloc-512` on
//! pages of their own for that reason.
//!
//! This does the same for the classes 16..=512 bytes. A slab is one 4 KiB
//! page, a block of the buddy itself (see the glue for why not frames); its
//! objects start at offset 0, naturally aligned, and a 64-byte [`Header`]
//! sits at the end of the page. Which objects are free is a bitmap in the
//! header, one bit per object: a free asks its own object's bit, so a
//! second free of the same object is refused whatever else lives on the
//! page, and nothing the page keeps is written into its free objects (an
//! intrusive list trusted the first word of a free object, so a double
//! free, or a write through a stale pointer, put an object on it twice or
//! sent the next allocation to a wild address). A class keeps a list of
//! its partial pages; a full page is on
//! no list (its objects find it by address), and an empty page goes back to
//! the buddy, whole, unless the class keeps it for its next allocations.
//!
//! The per-CPU front cache (`front_cache.rs`) still sits in front: an
//! object freed there is reused without coming here.
//!
//! Which pages are slab pages is a bitmap ([`Owned`]), so that a free can be
//! routed without trusting the page's own bytes, and a pointer into some
//! other page can never be taken for one.
//!
//! The page logic below works on addresses and is tested on the host; the
//! glue (pages, locks, the bitmaps) is in `page_slab_glue.rs`.

use core::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};

/// The page a slab is.
pub const PAGE: usize = 4096;

/// The smallest class: 2^4 = 16 bytes, the front cache's smallest too.
pub const MIN_SHIFT: usize = 4;
/// The largest class: 2^9 = 512 bytes. 1024 would fit only three objects
/// next to the header (a quarter of the page lost); those stay in the buddy.
pub const MAX_SHIFT: usize = 9;
/// Classes 16, 32, 64, 128, 256, 512: the front cache's indices 0..=5.
pub const CLASSES: usize = MAX_SHIFT - MIN_SHIFT + 1;

const MAGIC: u32 = 0x51ab_5eed;

/// Words of the free bitmap: one bit per object of the smallest class.
const FREE_WORDS: usize = 4;

/// At the end of every slab page.
#[repr(C)]
struct Header {
    magic: u32,
    class: u16,
    inuse: u16,
    /// The class's partial list, by page address, `0` at either end.
    next: usize,
    prev: usize,
    /// Bit `k` set: object `k` is free. Written only under the class's
    /// lock; atomics because [`object`] reads it without the lock (a
    /// free checked before the front cache keeps the block).
    free: [AtomicU64; FREE_WORDS],
    _reserved: u64,
}

const HDR: usize = core::mem::size_of::<Header>();
const _: () = assert!(HDR == 64);
const _: () = assert!(per_page(0) <= FREE_WORDS * 64);

/// The size of class `i`.
pub const fn class_size(i: usize) -> usize {
    1 << (i + MIN_SHIFT)
}

/// Objects one page of class `i` holds.
pub const fn per_page(i: usize) -> usize {
    (PAGE - HDR) / class_size(i)
}

/// The class a block of `size` bytes aligned to `align` is served from, or
/// `None` when it is not one of these. The rounding is the buddy's (and the
/// front cache's): a power of two at least the size and the alignment.
pub fn class_of(size: usize, align: usize) -> Option<usize> {
    if size > 1 << MAX_SHIFT || align > 1 << MAX_SHIFT {
        return None;
    }
    let block = size.next_power_of_two().max(align).max(1 << MIN_SHIFT);
    Some(block.trailing_zeros() as usize - MIN_SHIFT)
}

/// What is wrong with a block handed back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The page's header is not a slab header.
    NotSlab,
    /// The page belongs to another class than the free said.
    WrongClass,
    /// Not the start of an object of the page.
    Misaligned,
    /// The object is not out: already free.
    DoubleFree,
}

/// One class: its partial pages, and counts.
pub struct Class {
    partial: usize,
    /// The last page of the partial list: where pages that are nearly
    /// empty go, so that allocations fill the fuller pages first and the
    /// nearly empty ones can drain and go back (see [`Class::free`]).
    tail: usize,
    /// Pages this class holds, full, partial and empty.
    pub pages: usize,
    /// Empty pages kept (at most `keep`).
    empty: usize,
    keep: usize,
}

/// Empty pages a class keeps for its next allocations instead of giving
/// them back (64 KiB a class, 384 KiB in all). With one, every fork took
/// and gave back a run of pages (its objects come and go together), and
/// laid out each page again: fork measured 11 % slower than the buddy.
pub const KEEP_EMPTY: usize = 16;

impl Class {
    pub const fn new() -> Self {
        Self::with_keep(KEEP_EMPTY)
    }

    /// A class that keeps `keep` empty pages.
    pub const fn with_keep(keep: usize) -> Self {
        Class {
            partial: 0,
            tail: 0,
            pages: 0,
            empty: 0,
            keep,
        }
    }

    /// An object of class `i`, from a partial page or from a new one that
    /// `new_page` gives (a zeroed or not page of [`PAGE`] bytes, aligned to
    /// it). `None` when there is no partial page and no new one.
    ///
    /// # Safety
    /// Every page on this class's list is a live slab page of class `i`, and
    /// a page `new_page` returns is owned by the caller from then on.
    pub unsafe fn alloc(
        &mut self,
        i: usize,
        new_page: impl FnOnce() -> Option<usize>,
    ) -> Option<usize> {
        if self.partial == 0 {
            let page = new_page()?;
            debug_assert_eq!(page % PAGE, 0);
            init_page(page, i);
            self.push_front(page);
            self.pages += 1;
            self.empty += 1;
        }
        let page = self.partial;
        let h = header(page);
        // The lowest free object: the page fills from its start.
        let (w, word) = (*h)
            .free
            .iter()
            .enumerate()
            .map(|(w, a)| (w, a.load(Ordering::Relaxed)))
            .find(|&(_, word)| word != 0)?;
        let bit = word.trailing_zeros() as usize;
        (*h).free[w].store(word & !(1 << bit), Ordering::Relaxed);
        if (*h).inuse == 0 {
            self.empty -= 1;
        }
        (*h).inuse += 1;
        if (*h).inuse as usize == per_page(i) {
            self.unlink(page);
        }
        Some(page + (w * 64 + bit) * class_size(i))
    }

    /// Give back `obj`, an object of class `i`. A page that empties beyond
    /// the empty pages kept is taken off the list and handed to
    /// `release`, which owns it from then on.
    ///
    /// # Safety
    /// `obj` is inside a live slab page (its page's bitmap bit is set).
    pub unsafe fn free(
        &mut self,
        i: usize,
        obj: usize,
        release: impl FnOnce(usize),
    ) -> Result<(), Fault> {
        let page = obj & !(PAGE - 1);
        let h = header(page);
        if (*h).magic != MAGIC {
            return Err(Fault::NotSlab);
        }
        if (*h).class as usize != i {
            return Err(Fault::WrongClass);
        }
        let off = obj - page;
        if !off.is_multiple_of(class_size(i)) || off / class_size(i) >= per_page(i) {
            return Err(Fault::Misaligned);
        }
        // This object's own bit, not the page's count: with another
        // object of the page still out, a count says nothing about this
        // one. Refused before anything changes.
        let k = off / class_size(i);
        let (word, bit) = (&(*h).free[k / 64], 1u64 << (k % 64));
        let was = word.load(Ordering::Relaxed);
        if was & bit != 0 || (*h).inuse == 0 {
            return Err(Fault::DoubleFree);
        }
        let was_full = (*h).inuse as usize == per_page(i);
        word.store(was | bit, Ordering::Relaxed);
        (*h).inuse -= 1;
        if was_full {
            self.push_front(page);
        } else if (*h).inuse as usize == per_page(i) / 4 && self.tail != page {
            // Down to a quarter: to the back of the list. A page that new
            // objects keep landing on never empties, and one long-lived
            // object pins its whole page: after a burst of a million
            // mappings went, 72 MiB of pages stayed held for 3.7 MiB of
            // live objects when every page that had room was refilled
            // first.
            self.unlink(page);
            self.push_back(page);
        }
        if (*h).inuse == 0 {
            if self.empty >= self.keep {
                self.unlink(page);
                self.pages -= 1;
                (*h).magic = 0;
                release(page);
            } else {
                self.empty += 1;
            }
        }
        Ok(())
    }

    unsafe fn push_front(&mut self, page: usize) {
        let h = header(page);
        (*h).prev = 0;
        (*h).next = self.partial;
        if self.partial != 0 {
            (*header(self.partial)).prev = page;
        } else {
            self.tail = page;
        }
        self.partial = page;
    }

    unsafe fn push_back(&mut self, page: usize) {
        let h = header(page);
        (*h).next = 0;
        (*h).prev = self.tail;
        if self.tail != 0 {
            (*header(self.tail)).next = page;
        } else {
            self.partial = page;
        }
        self.tail = page;
    }

    unsafe fn unlink(&mut self, page: usize) {
        let h = header(page);
        let (prev, next) = ((*h).prev, (*h).next);
        if prev != 0 {
            (*header(prev)).next = next;
        } else {
            self.partial = next;
        }
        if next != 0 {
            (*header(next)).prev = prev;
        } else {
            self.tail = prev;
        }
        (*h).prev = 0;
        (*h).next = 0;
    }
}

impl Default for Class {
    fn default() -> Self {
        Self::new()
    }
}

fn header(page: usize) -> *mut Header {
    (page + PAGE - HDR) as *mut Header
}

/// Lay out a fresh page of class `i`: every object free. Only the header
/// is written.
unsafe fn init_page(page: usize, i: usize) {
    let n = per_page(i);
    let bits = |w: usize| -> u64 {
        let lo = w * 64;
        match n.saturating_sub(lo) {
            0 => 0,
            k if k >= 64 => u64::MAX,
            k => (1u64 << k) - 1,
        }
    };
    header(page).write(Header {
        magic: MAGIC,
        class: i as u16,
        inuse: 0,
        next: 0,
        prev: 0,
        free: [
            AtomicU64::new(bits(0)),
            AtomicU64::new(bits(1)),
            AtomicU64::new(bits(2)),
            AtomicU64::new(bits(3)),
        ],
        _reserved: 0,
    });
}

/// The class of the slab page holding `addr`, read from its header. Only
/// for a page [`Owned`] says is a slab page.
///
/// # Safety
/// The page is a live slab page.
pub unsafe fn class_of_page(addr: usize) -> Option<usize> {
    let h = header(addr & !(PAGE - 1));
    ((*h).magic == MAGIC).then_some((*h).class as usize)
}

/// What `addr` is on its slab page, for class `i`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Object {
    /// Not the start of an object of class `i`.
    Not,
    /// An object of the page, free in it.
    Free,
    /// An object out of the page: live, or held by the front cache.
    Out,
}

/// What `addr` is: the start of an object of class `i` (the page's header
/// names class `i`, and `addr` is on an object boundary inside the object
/// area, not in the header), and whether that object is out of its page.
/// What a free is checked against before anything reads or writes the
/// block, the front cache included: the bitmap only says the page is a
/// slab page. Read without the class's lock: an object its caller owns
/// does not change state under it, so `Free` is a double free, or a
/// pointer the page never handed out.
///
/// # Safety
/// The page is a live slab page.
pub unsafe fn object(addr: usize, i: usize) -> Object {
    if i >= CLASSES || class_of_page(addr) != Some(i) {
        return Object::Not;
    }
    // Masks, not `%` and `/`: asked on every free and every front-cache
    // pop of a slab object. The same as "a multiple of the size, below
    // `per_page` objects": the sizes are powers of two.
    let size = class_size(i);
    let off = addr & (PAGE - 1);
    if off & (size - 1) != 0 || off + size > PAGE - HDR {
        return Object::Not;
    }
    let k = off >> (i + MIN_SHIFT);
    let h = header(addr & !(PAGE - 1));
    if (*h).free[k / 64].load(Ordering::Relaxed) & (1 << (k % 64)) != 0 {
        Object::Free
    } else {
        Object::Out
    }
}

/// Whether `addr` is an object of class `i` out of its page (see
/// [`object`]).
///
/// # Safety
/// The page is a live slab page.
pub unsafe fn is_object(addr: usize, i: usize) -> bool {
    object(addr, i) == Object::Out
}

/// One bit per page (a frame, or a page of the arena): set while the page
/// is a slab page.
///
/// Its words are installed once at boot ([`Owned::install`]), sized to the
/// machine's RAM: a `static` big enough for the 64 GiB the frame allocator
/// manages was 2 MiB more of `.bss`, and that kernel did not boot.
pub struct Owned {
    words: AtomicPtr<AtomicU64>,
    len: AtomicUsize,
}

impl Owned {
    pub const fn new() -> Self {
        Owned {
            words: AtomicPtr::new(core::ptr::null_mut()),
            len: AtomicUsize::new(0),
        }
    }

    /// Use `words` (all clear) from now on. Once: a second call is ignored.
    pub fn install(&self, words: &'static [AtomicU64]) -> bool {
        if self.len.load(Ordering::Acquire) != 0 || words.is_empty() {
            return false;
        }
        self.words
            .store(words.as_ptr() as *mut AtomicU64, Ordering::Release);
        self.len.store(words.len(), Ordering::Release);
        true
    }

    pub fn installed(&self) -> bool {
        self.len.load(Ordering::Acquire) != 0
    }

    fn word(&self, frame: usize) -> Option<&AtomicU64> {
        let i = frame / 64;
        if i >= self.len.load(Ordering::Acquire) {
            return None;
        }
        // SAFETY: `install` published `len` words at `words` after the
        // pointer, and they live for ever.
        Some(unsafe { &*self.words.load(Ordering::Acquire).add(i) })
    }

    pub fn set(&self, frame: usize) {
        if let Some(w) = self.word(frame) {
            w.fetch_or(1 << (frame % 64), Ordering::Release);
        }
    }

    pub fn clear(&self, frame: usize) {
        if let Some(w) = self.word(frame) {
            w.fetch_and(!(1 << (frame % 64)), Ordering::Release);
        }
    }

    pub fn test(&self, frame: usize) -> bool {
        self.word(frame)
            .is_some_and(|w| w.load(Ordering::Acquire) & (1 << (frame % 64)) != 0)
    }

    /// Frames this bitmap covers.
    #[cfg(test)]
    pub fn frames(&self) -> usize {
        self.len.load(Ordering::Acquire) * 64
    }
}

impl Default for Owned {
    fn default() -> Self {
        Self::new()
    }
}

/// Empty slab pages waiting to go back to the buddy: freed by a CPU that
/// held the buddy's lock at the time (a free from inside the allocator),
/// which cannot take it again. They used to be leaked there, and taken off
/// the slab's figures as if they had gone back: the heap's fill read 4 KiB
/// low for each, for ever. Now they stay counted, and the next CPU to take
/// or give a page off that lock gives them back.
///
/// A stack linked through each page's first word (the page is no slab
/// page's any more: its header's magic is cleared, so no free can take one
/// of its blocks for an object). Pushed from anywhere; emptied whole with
/// one swap, so there is no pop to race with a push.
pub struct Parked {
    head: AtomicUsize,
    count: AtomicUsize,
}

impl Parked {
    pub const fn new() -> Self {
        Parked {
            head: AtomicUsize::new(0),
            count: AtomicUsize::new(0),
        }
    }

    /// Keep `page` until [`Parked::take_all`].
    ///
    /// # Safety
    /// `page` is a page of [`PAGE`] bytes the caller owns, aligned to it,
    /// and gives to this stack.
    pub unsafe fn push(&self, page: usize) {
        self.count.fetch_add(1, Ordering::Relaxed);
        let mut head = self.head.load(Ordering::Relaxed);
        loop {
            (page as *mut usize).write(head);
            match self
                .head
                .compare_exchange_weak(head, page, Ordering::Release, Ordering::Relaxed)
            {
                Ok(_) => return,
                Err(h) => head = h,
            }
        }
    }

    /// Whether a page is waiting: one load, for the paths that check on
    /// every page they take or give.
    pub fn any(&self) -> bool {
        self.head.load(Ordering::Relaxed) != 0
    }

    /// Pages waiting.
    #[allow(dead_code)]
    pub fn count(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }

    /// Every page waiting, each handed to `give`, which owns it from then
    /// on.
    pub fn take_all(&self, mut give: impl FnMut(usize)) {
        let mut page = self.head.swap(0, Ordering::Acquire);
        while page != 0 {
            // SAFETY: `push` wrote the next page's address in the first
            // word of a page it was given, before publishing it.
            let next = unsafe { (page as *const usize).read() };
            self.count.fetch_sub(1, Ordering::Relaxed);
            give(page);
            page = next;
        }
    }
}

impl Default for Parked {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[path = "page_slab_tests.rs"]
mod tests;
