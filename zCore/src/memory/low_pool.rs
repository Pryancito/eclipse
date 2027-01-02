//! Memory kept below 4 GiB for devices that reach no higher: Linux's
//! `ZONE_DMA32`, reduced to what it is for here.
//!
//! Both frame allocators hand out the LOWEST free frames first (the x86_64
//! bitmap's cascade and its first-fit contiguous search both start at index
//! 0), so on a machine with RAM above 4 GiB the memory under the line is the
//! first to fill: page cache, user pages, heap growth. Minutes after boot
//! there is no 512 KiB run left there, and a controller whose DMA must sit
//! below 4 GiB (an xHCI with HCCPARAMS1.AC64 clear, the ASMedia parts that
//! lie about it, a PCnet) cannot start: on real hardware (2027-01-02)
//! `udrv-xhci` for one controller died with "no 512 KiB of contiguous memory
//! below 0x100000000 after 8 tries" until the supervisor gave up on it. The
//! driver's retries could not help: a first-fit search asked again answers
//! the same run, or the next one up.
//!
//! So a small run under the line is taken once at boot, before anything else
//! can fill it, and only allocations that ask for memory below a limit draw
//! from it, after the ordinary allocator has been asked first. The pool is
//! counted as used RAM from the moment it is taken: its frames move between
//! the pool and its users without touching the allocator's counters.
//!
//! No kernel types in here, so the host suite tests the bookkeeping as it is.

/// What is kept: Linux's `ZONE_DMA` size, and sixteen controllers' rings
/// (512 KiB each) or a controller and a dozen USB disks' 1 MiB windows.
pub const POOL_BYTES: usize = 16 << 20;

/// The line the pool sits under.
pub const DMA32_LIMIT: usize = 1 << 32;

const PAGE: usize = 4096;
const FRAMES: usize = POOL_BYTES / PAGE;
const WORDS: usize = FRAMES / 64;

/// A run of `FRAMES` frames from `base`, one bit per frame, set when taken.
pub struct LowPool {
    base: usize,
    /// 0 until [`LowPool::set`]: an empty pool refuses every request.
    frames: usize,
    taken: [u64; WORDS],
}

impl LowPool {
    pub const fn new() -> Self {
        LowPool {
            base: 0,
            frames: 0,
            taken: [0; WORDS],
        }
    }

    /// The run the pool holds: `POOL_BYTES` from `base`, all free. Once.
    pub fn set(&mut self, base: usize) {
        assert_eq!(self.frames, 0, "the low pool is set once");
        assert!(base.is_multiple_of(PAGE));
        self.base = base;
        self.frames = FRAMES;
    }

    /// Whether the pool holds anything.
    pub fn is_set(&self) -> bool {
        self.frames != 0
    }

    /// Whether `paddr` is one of the pool's frames.
    pub fn owns(&self, paddr: usize) -> bool {
        self.frames != 0 && paddr >= self.base && paddr < self.base + self.frames * PAGE
    }

    fn is_taken(&self, i: usize) -> bool {
        self.taken[i / 64] & (1 << (i % 64)) != 0
    }

    fn mark(&mut self, i: usize, taken: bool) {
        if taken {
            self.taken[i / 64] |= 1 << (i % 64);
        } else {
            self.taken[i / 64] &= !(1 << (i % 64));
        }
    }

    /// `count` free frames in a row whose physical address is a multiple of
    /// `2^align_log2` frames and which end at or below `limit`; the first such
    /// run. `None` when there is none, when `count` is 0, or when the pool is
    /// not set.
    pub fn alloc(&mut self, count: usize, align_log2: usize, limit: usize) -> Option<usize> {
        if count == 0 || count > self.frames || align_log2 >= usize::BITS as usize - 12 {
            return None;
        }
        let align = (PAGE << align_log2) as u64;
        let mut i = 0;
        while i + count <= self.frames {
            let at = self.base + i * PAGE;
            if !(at as u64).is_multiple_of(align) {
                i += 1;
                continue;
            }
            // The end, not the start: a run that starts under the line and
            // crosses it is as unreachable in its last page.
            match at.checked_add(count * PAGE) {
                Some(end) if end <= limit => {}
                _ => return None,
            }
            match (i..i + count).find(|&j| self.is_taken(j)) {
                Some(busy) => i = busy + 1,
                None => {
                    (i..i + count).for_each(|j| self.mark(j, true));
                    return Some(at);
                }
            }
        }
        None
    }

    /// Give back one frame. `false` if it is not the pool's; a frame of the
    /// pool that is already free is a double free, and panics like the
    /// allocators' own.
    pub fn free(&mut self, paddr: usize) -> bool {
        if !self.owns(paddr) {
            return false;
        }
        assert!(
            paddr.is_multiple_of(PAGE),
            "low pool: unaligned free {paddr:#x}"
        );
        let i = (paddr - self.base) / PAGE;
        assert!(
            self.is_taken(i),
            "low pool: frame {paddr:#x} is already free"
        );
        self.mark(i, false);
        true
    }

    /// Frames handed out, for the log and the tests.
    pub fn taken(&self) -> usize {
        self.taken.iter().map(|w| w.count_ones() as usize).sum()
    }
}

/// Where the pool sits, readable without its lock: `frame_dealloc` asks
/// [`PoolRange::contains`] of every frame it frees, and only a frame of the
/// pool takes the pool's lock.
pub struct PoolRange {
    base: core::sync::atomic::AtomicUsize,
    end: core::sync::atomic::AtomicUsize,
}

impl PoolRange {
    pub const fn new() -> Self {
        PoolRange {
            base: core::sync::atomic::AtomicUsize::new(0),
            end: core::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Set once, after the pool's run is its own and before any of it is
    /// handed out: the end last, so a reader that sees it sees the base.
    pub fn set(&self, base: usize, end: usize) {
        use core::sync::atomic::Ordering;
        self.base.store(base, Ordering::Relaxed);
        self.end.store(end, Ordering::Release);
    }

    #[inline]
    pub fn contains(&self, paddr: usize) -> bool {
        use core::sync::atomic::Ordering;
        let end = self.end.load(Ordering::Acquire);
        end != 0 && paddr < end && paddr >= self.base.load(Ordering::Relaxed)
    }
}

/// Whether a machine whose free RAM ends at `top` (exclusive) needs the pool:
/// only when some of it lies above the line. Below it, every frame is one a
/// 32-bit device reaches, and setting 16 MiB aside would only waste them.
pub fn wanted(top: usize) -> bool {
    top > DMA32_LIMIT
}

/// Where in free RAM `region` the pool can sit, if anywhere: the highest
/// 2 MiB-aligned base whose whole run is inside the region and under the
/// line. For an allocator that cannot search by address (the buddy), the
/// pool is cut out of its region before the region is handed over.
///
/// x86_64 keeps its pool in the frame bitmap instead (`reserve_low_pool`),
/// so only the generic allocator and the host tests call this.
#[cfg(any(not(target_arch = "x86_64"), test))]
pub fn carve(start: usize, end: usize) -> Option<usize> {
    const ALIGN: usize = 2 << 20;
    let top = end.min(DMA32_LIMIT).checked_sub(POOL_BYTES)?;
    let base = top & !(ALIGN - 1);
    (base >= start && start < end).then_some(base)
}

/// Whether a run of `count` frames from `paddr` ends at or below `limit`.
pub fn fits(paddr: usize, count: usize, limit: usize) -> bool {
    match paddr.checked_add(count * PAGE) {
        Some(end) => end <= limit,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: usize = 0x8000_0000;

    fn pool() -> LowPool {
        let mut p = LowPool::new();
        p.set(BASE);
        p
    }

    #[test]
    fn unset_pool_refuses_and_owns_nothing() {
        let mut p = LowPool::new();
        assert!(!p.is_set());
        assert_eq!(p.alloc(1, 0, DMA32_LIMIT), None);
        assert!(!p.owns(0));
        assert!(!p.free(0x1000));
    }

    #[test]
    fn the_real_request_is_served_below_the_line() {
        // udrv-xhci's first allocation: 512 KiB, page aligned, below 4 GiB.
        let mut p = pool();
        let got = p
            .alloc(128, 0, DMA32_LIMIT)
            .expect("512 KiB from a 16 MiB pool");
        assert!(fits(got, 128, DMA32_LIMIT));
        assert!(p.owns(got) && p.owns(got + 127 * PAGE));
        assert_eq!(p.taken(), 128);
    }

    #[test]
    fn runs_do_not_overlap_and_come_back() {
        let mut p = pool();
        let a = p.alloc(128, 0, DMA32_LIMIT).unwrap();
        let b = p.alloc(256, 0, DMA32_LIMIT).unwrap();
        assert!(b >= a + 128 * PAGE || a >= b + 256 * PAGE);
        for i in 0..128 {
            assert!(p.free(a + i * PAGE));
        }
        // The hole `a` left is found again, first.
        assert_eq!(p.alloc(128, 0, DMA32_LIMIT), Some(a));
    }

    #[test]
    fn full_pool_refuses_until_a_run_is_freed() {
        let mut p = pool();
        let all = p.alloc(FRAMES, 0, DMA32_LIMIT).unwrap();
        assert_eq!(p.alloc(1, 0, DMA32_LIMIT), None);
        assert!(p.free(all + 5 * PAGE));
        assert_eq!(p.alloc(1, 0, DMA32_LIMIT), Some(all + 5 * PAGE));
        assert_eq!(p.alloc(FRAMES + 1, 0, DMA32_LIMIT), None);
        assert_eq!(p.alloc(0, 0, DMA32_LIMIT), None);
    }

    #[test]
    fn alignment_is_honoured() {
        let mut p = pool();
        p.alloc(1, 0, DMA32_LIMIT).unwrap();
        let got = p.alloc(4, 4, DMA32_LIMIT).unwrap();
        assert_eq!(got % (PAGE << 4), 0);
        assert!(got > BASE);
    }

    #[test]
    fn a_limit_below_the_run_is_refused_not_ignored() {
        // A pool that sits above what the caller reaches hands out nothing,
        // rather than memory the device would write the low half of.
        let mut p = LowPool::new();
        p.set(DMA32_LIMIT - POOL_BYTES / 2);
        assert_eq!(p.alloc(FRAMES, 0, DMA32_LIMIT), None);
        let got = p.alloc(1, 0, DMA32_LIMIT).unwrap();
        assert!(fits(got, 1, DMA32_LIMIT));
        let mut q = pool();
        assert_eq!(q.alloc(1, 0, BASE), None);
    }

    #[test]
    #[should_panic(expected = "already free")]
    fn double_free_panics() {
        let mut p = pool();
        let a = p.alloc(1, 0, DMA32_LIMIT).unwrap();
        assert!(p.free(a));
        p.free(a);
    }

    #[test]
    fn foreign_frames_are_not_taken() {
        let mut p = pool();
        assert!(!p.free(BASE - PAGE));
        assert!(!p.free(BASE + POOL_BYTES));
    }

    #[test]
    fn pool_only_on_machines_with_ram_above_the_line() {
        assert!(!wanted(2 << 30));
        assert!(!wanted(DMA32_LIMIT));
        assert!(wanted(DMA32_LIMIT + PAGE));
        assert!(wanted(64 << 30));
    }

    #[test]
    fn range_is_empty_until_set() {
        let r = PoolRange::new();
        assert!(!r.contains(0));
        assert!(!r.contains(BASE));
        r.set(BASE, BASE + POOL_BYTES);
        assert!(r.contains(BASE));
        assert!(r.contains(BASE + POOL_BYTES - 1));
        assert!(!r.contains(BASE + POOL_BYTES));
        assert!(!r.contains(BASE - 1));
    }

    #[test]
    fn carve_takes_the_highest_aligned_run_under_the_line() {
        // RAM from 1 GiB to 8 GiB: right under 4 GiB.
        assert_eq!(carve(1 << 30, 8 << 30), Some(DMA32_LIMIT - POOL_BYTES));
        // A region under the line ending unaligned: rounded down, inside.
        let end = 0x8000_0000 + 0x12_3000;
        let base = carve(0x4000_0000, end).unwrap();
        assert!(base % (2 << 20) == 0 && base + POOL_BYTES <= end);
        // Too small, or all above the line: nothing.
        assert_eq!(carve(0x4000_0000, 0x4000_0000 + POOL_BYTES - 4096), None);
        assert_eq!(carve(DMA32_LIMIT, 8 << 30), None);
        assert_eq!(carve(0x1000, 0x1000), None);
    }

    #[test]
    fn fits_counts_the_last_page() {
        assert!(fits(DMA32_LIMIT - PAGE, 1, DMA32_LIMIT));
        assert!(!fits(DMA32_LIMIT - PAGE, 2, DMA32_LIMIT));
        assert!(!fits(usize::MAX - PAGE + 1, 2, usize::MAX));
    }
}
