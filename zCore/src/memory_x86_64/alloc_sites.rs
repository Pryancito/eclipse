//! Who holds the SMALL blocks.
//!
//! `BIG_TRACK` names the call site of every live block >= 2 MiB, and that is
//! the half of the heap a size-class histogram could already explain. The
//! half it cannot is the one that actually ends the machine: a report off
//! hardware read `<=1024B x 132437` (129 MiB) and `<=512B x 83637` (40 MiB) --
//! two hundred thousand live blocks of a uniform size, which is a leak or a
//! cache with no ceiling, and the report said only how many, never who.
//!
//! A call-chain walk per allocation is out of the question on this path. So
//! nothing here runs until the heap holds an eighth of the most it may ever
//! reach (`memory_x86_64::sites_arm_at`), and from then on one allocation in
//! `1 << SAMPLE_SHIFT` records its chain. Not from the first pressure level:
//! that is a share of the heap's size NOW, and the heap grows ahead of it, so
//! on a 64 GiB machine it was first crossed at the ceiling -- the report off
//! that machine named ~4 MiB of holders in a 7 GiB heap, the blocks taken in
//! the last seconds, because everything older was never sampled. The
//! sampled block's pointer goes in a direct-mapped table so that its *free*
//! can find the site again: what this prints is LIVE blocks per site, not
//! allocations, and that distinction is the whole point -- a cache that
//! allocates a million blocks and frees them is not what is holding the heap.
//!
//! Every count here is a sample scaled by `1 << SAMPLE_SHIFT` and is reported
//! as such. Under a race on one direct-mapped slot a sample can be dropped,
//! which loses a block from a site's count; the arithmetic is deliberately
//! saturating so the error is always an UNDER-count. A diagnostic that
//! over-reports sends the hunt somewhere there is nothing to find.

use core::sync::atomic::{AtomicUsize, Ordering};

/// Distinct call sites held at once. Beyond this a site is counted in
/// `missed` rather than silently dropped: a report that quietly omits the
/// leaker is worse than one that says it ran out of room.
pub const SITES: usize = 24;
/// Return addresses kept per site. Four is one screen line symbolised and
/// enough to tell two callers of the same `Vec::push` apart.
pub const FRAMES: usize = 4;
/// One allocation in 1024 is sampled. At the 132k live blocks that
/// prompted this, that is ~130 tracked blocks per leaking site: plenty to
/// name it, and a thousandth of the cost of tracking them all.
pub const SAMPLE_SHIFT: u32 = 10;
/// Sampled blocks tracked at once, direct-mapped by pointer. A power of
/// two: [`slot_of`] takes the top bits of a multiply.
/// The heap this was written for held 132 k live blocks; the one in the
/// 2026-12-21 capture holds 3.7 M, so 1 in 1024 of them is ~3600 live
/// samples. In 4096 slots that is a table 88 % full, where almost every
/// record evicts a live sample and the counts come out several times
/// under -- enough to lose the ranking, which is the one thing this is
/// for. 16 Ki slots put the same heap at 22 % and cost 384 KiB of `.bss`,
/// which is nothing beside the gigabyte being accounted for.
pub const SAMPLES: usize = 16 * 1024;
const _: () = assert!(SAMPLES.is_power_of_two());

/// `site_of` while one CPU is changing a slot. Not a value `record` can
/// leave behind: a site index plus one is at most `SITES`.
const BUSY: usize = usize::MAX;

pub struct Site {
    /// Hash of the call chain; 0 marks a free slot.
    key: AtomicUsize,
    live: AtomicUsize,
    bytes: AtomicUsize,
    frames: [AtomicUsize; FRAMES],
}

impl Site {
    const fn new() -> Self {
        Site {
            key: AtomicUsize::new(0),
            live: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
            frames: [const { AtomicUsize::new(0) }; FRAMES],
        }
    }
}

/// One row of [`Table::rows`]: live sampled blocks, their bytes, and the
/// call chain that asked for them.
pub type Row = (usize, usize, [usize; FRAMES]);

pub struct Table {
    sites: [Site; SITES],
    /// The sampled block at this slot, or 0.
    ptr: [AtomicUsize; SAMPLES],
    /// Its site index plus one; 0 means the slot is empty, and
    /// [`BUSY`] means another CPU is mid-change (see [`Table::seize`]).
    site_of: [AtomicUsize; SAMPLES],
    /// Its size, so a free can subtract exactly what the alloc added.
    size_of: [AtomicUsize; SAMPLES],
    /// Samples dropped for want of a site slot.
    missed: AtomicUsize,
    /// One sample counter per CPU slot ([`SEQ_SLOTS`]), a cache line each:
    /// the table is armed long before the heap is in trouble (see
    /// `memory_x86_64::sites_arm_at`), so this is paid by every small
    /// allocation for the rest of the boot, and one counter shared by every
    /// CPU would bounce its line between them on each one.
    seq: [Seq; SEQ_SLOTS],
}

/// Sample counters: one per CPU slot, wrapping past this many CPUs.
pub const SEQ_SLOTS: usize = 64;

#[repr(align(64))]
struct Seq(AtomicUsize);

impl Table {
    pub const fn new() -> Self {
        Table {
            sites: [const { Site::new() }; SITES],
            ptr: [const { AtomicUsize::new(0) }; SAMPLES],
            site_of: [const { AtomicUsize::new(0) }; SAMPLES],
            size_of: [const { AtomicUsize::new(0) }; SAMPLES],
            missed: AtomicUsize::new(0),
            seq: [const { Seq(AtomicUsize::new(0)) }; SEQ_SLOTS],
        }
    }

    /// One allocation in `1 << SAMPLE_SHIFT`. The counter is the only
    /// thing the alloc path pays once the table is armed.
    #[inline]
    #[cfg(test)]
    pub fn sampled(&self) -> bool {
        self.sampled_on(0)
    }

    /// [`sampled`](Self::sampled), counted on CPU slot `slot`'s own counter.
    /// Still one allocation in `1 << SAMPLE_SHIFT` overall: each counter
    /// samples one in that many of the allocations made on its slot.
    #[inline]
    pub fn sampled_on(&self, slot: usize) -> bool {
        // The LAST of every `1 << SAMPLE_SHIFT`, not the first: with the
        // first, every slot's very first allocation was a sample, so a burst
        // spread over many CPUs sampled far more than the rate the report
        // scales by.
        const MASK: usize = (1 << SAMPLE_SHIFT) - 1;
        self.seq[slot % SEQ_SLOTS].0.fetch_add(1, Ordering::Relaxed) & MASK == MASK
    }

    /// Whether `ptr` is one of the sampled blocks. One load and a compare:
    /// this is what the free path pays.
    #[inline]
    pub fn tracks(&self, ptr: usize) -> bool {
        ptr != 0 && self.ptr[slot_of(ptr)].load(Ordering::Relaxed) == ptr
    }

    /// Charge `ptr` (`size` bytes, allocated from `frames`) to its site.
    pub fn record(&self, ptr: usize, size: usize, frames: [usize; FRAMES]) {
        if ptr == 0 {
            return;
        }
        let Some(si) = self.claim(key_of(&frames), &frames) else {
            self.missed.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let s = slot_of(ptr);
        let Some(prev) = self.seize(s) else {
            self.missed.fetch_add(1, Ordering::Relaxed);
            return;
        };
        // Under the slot's own lock. Without it two allocations landing
        // on one slot both found it empty, both charged their site, and
        // only the last pointer stayed findable -- so the other charge
        // could never be released and the row grew for ever. A slot's
        // contents (pointer, site, size) change together or not at all.
        self.ptr[s].store(0, Ordering::Relaxed);
        if prev != 0 {
            // Whatever was here loses its tracking, so give its site the
            // block back: an untracked free can no longer find it.
            self.give_back(prev, self.size_of[s].load(Ordering::Relaxed));
        }
        self.size_of[s].store(size, Ordering::Relaxed);
        self.sites[si].live.fetch_add(1, Ordering::Relaxed);
        self.sites[si].bytes.fetch_add(size, Ordering::Relaxed);
        // Published before the slot is let go, so a free that sees the
        // pointer sees a slot whose site and size are already written.
        self.ptr[s].store(ptr, Ordering::Release);
        self.release(s, si + 1);
    }

    /// Undo the charge for `ptr`, if it was one of the sampled blocks.
    /// Returns whether anything was found.
    pub fn forget(&self, ptr: usize) -> bool {
        if ptr == 0 {
            return false;
        }
        let s = slot_of(ptr);
        if self.ptr[s].load(Ordering::Acquire) != ptr {
            return false;
        }
        let Some(prev) = self.seize(s) else {
            return false;
        };
        // Asked AGAIN under the lock: between the load above and the
        // lock a `record` can have replaced this slot, and subtracting
        // then charges the free of one block to the site of another.
        if prev == 0 || self.ptr[s].load(Ordering::Relaxed) != ptr {
            self.release(s, prev);
            return false;
        }
        self.ptr[s].store(0, Ordering::Relaxed);
        let size = self.size_of[s].load(Ordering::Relaxed);
        self.release(s, 0);
        self.give_back(prev, size);
        true
    }

    /// Take slot `s` for this CPU, returning what it held. `None` means
    /// another CPU holds it: the sample is dropped rather than waited
    /// for -- this runs inside `alloc`, where there is nothing to wait
    /// with, and a dropped sample is an under-count, which is the error
    /// this table is allowed to make.
    fn seize(&self, s: usize) -> Option<usize> {
        match self.site_of[s].swap(BUSY, Ordering::AcqRel) {
            BUSY => None,
            prev => Some(prev),
        }
    }

    /// Let slot `s` go, leaving `val` in it (0 for empty).
    fn release(&self, s: usize, val: usize) {
        self.site_of[s].store(val, Ordering::Release);
    }

    /// Give one block of `size` back to the site `prev - 1` names.
    fn give_back(&self, prev: usize, size: usize) {
        let site = &self.sites[prev - 1];
        sub(&site.live, 1);
        sub(&site.bytes, size);
    }

    /// The slot holding `key`, claiming a free one if it is new.
    ///
    /// A full table is NOT the end of it. The sites that fill this first
    /// are the busy ones, and busy is not the same as holding: on an idle
    /// boot the table filled with churn in seconds and then counted every
    /// later sample as missed, which is exactly how a leak that starts
    /// ten minutes in would be locked out of its own report. So a site
    /// with nothing live left is not a site any more, and its slot goes
    /// to whoever turns up next. The scan for one only runs when the
    /// table is full, which is already the cold path.
    fn claim(&self, key: usize, frames: &[usize; FRAMES]) -> Option<usize> {
        let mut dead = None;
        for (i, site) in self.sites.iter().enumerate() {
            let cur = site.key.load(Ordering::Relaxed);
            if cur == key {
                return Some(i);
            }
            if cur != 0 {
                if dead.is_none() && site.live.load(Ordering::Relaxed) == 0 {
                    dead = Some((i, cur));
                }
                continue;
            }
            match site
                .key
                .compare_exchange(0, key, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => return Some(self.adopt(i, frames)),
                Err(racer) if racer == key => return Some(i),
                Err(_) => continue,
            }
        }
        // Take the dead slot, but only if it is still the same dead site:
        // anything else and this sample is better lost than charged to
        // whoever claimed it in between.
        let (i, was) = dead?;
        let site = &self.sites[i];
        if site.live.load(Ordering::Relaxed) != 0 {
            return None;
        }
        site.key
            .compare_exchange(was, key, Ordering::AcqRel, Ordering::Relaxed)
            .ok()
            .map(|_| self.adopt(i, frames))
    }

    /// Start slot `i` on `frames` from zero.
    fn adopt(&self, i: usize, frames: &[usize; FRAMES]) -> usize {
        let site = &self.sites[i];
        site.bytes.store(0, Ordering::Relaxed);
        for (slot, f) in site.frames.iter().zip(frames) {
            slot.store(*f, Ordering::Relaxed);
        }
        i
    }

    /// Live sampled blocks per site, heaviest first, and the samples that
    /// found no slot. Allocates nothing: this runs from the pressure
    /// report, inside `alloc`.
    pub fn rows(&self) -> ([Row; SITES], usize) {
        let mut out = [(0usize, 0usize, [0usize; FRAMES]); SITES];
        for (o, site) in out.iter_mut().zip(self.sites.iter()) {
            if site.key.load(Ordering::Relaxed) == 0 {
                continue;
            }
            o.0 = site.live.load(Ordering::Relaxed);
            o.1 = site.bytes.load(Ordering::Relaxed);
            for (f, slot) in o.2.iter_mut().zip(site.frames.iter()) {
                *f = slot.load(Ordering::Relaxed);
            }
        }
        out.sort_unstable_by_key(|r| core::cmp::Reverse(r.1));
        (out, self.missed.load(Ordering::Relaxed))
    }
}

/// Saturating, because a dropped sample must cost a site a block rather
/// than wrap its counter to `usize::MAX` and put a nonsense row at the
/// top of the report.
fn sub(v: &AtomicUsize, by: usize) {
    let _ = v.try_update(Ordering::Relaxed, Ordering::Relaxed, |x| {
        Some(x.saturating_sub(by))
    });
}

/// Which direct-mapped slot tracks `ptr`.
///
/// Taking the low bits of the address would be worst exactly where this
/// table is pointed: the buddy hands out power-of-two blocks at their own
/// alignment, so with `(ptr >> 4) % SAMPLES` the 1 KiB class could reach
/// 64 of the 4096 slots and anything 64 KiB-aligned reached ONE. The
/// table would evict itself long before it was full. Fibonacci hashing
/// instead: multiply and take the top bits, so every bit of the address
/// reaches the index.
///
/// Two rounds, not one. A single multiply leaves the input's own stride
/// in the product, and the top bits of an arithmetic sequence are an
/// arithmetic sequence too: with 16 Ki slots, 64 KiB-aligned blocks
/// reached 43 % of them and 1 MiB-aligned ones 45 %, against the 63 %
/// a random index gives. The xor-shift between the two multiplies folds
/// the high bits down and every alignment comes out at that 63 %.
pub fn slot_of(ptr: usize) -> usize {
    const GOLDEN: usize = 0x9e37_79b9_7f4a_7c15;
    let h = ptr.wrapping_mul(GOLDEN);
    let h = (h ^ (h >> 29)).wrapping_mul(GOLDEN);
    h >> (usize::BITS - SAMPLES.trailing_zeros())
}

/// FNV-1a over the chain, never 0 (0 means "free slot").
pub fn key_of(frames: &[usize; FRAMES]) -> usize {
    let mut h: usize = 0xcbf2_9ce4_8422_2325;
    for f in frames {
        h ^= *f;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h | 1
}
