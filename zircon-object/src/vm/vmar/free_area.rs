//! Bottom-up placement of a mapping with no address: the first hole that
//! fits, found from where the last search left off.
//!
//! The search used to start at the floor every time it could not place a
//! mapping above the highest one, and in a Linux address space it never can:
//! the stack sits at the top. So every `mmap` walked every mapping below the
//! hole it ended in. In QEMU one `mmap` cost 1 ms at 5 000 mappings and 25 ms
//! at 40 000 (0.6 us per mapping, 300 000 instructions a search), a loop of
//! them was quadratic, and a heap filler of 65 000 mappings took minutes to
//! fill.
//!
//! [`FreeHint`] is Linux's `free_area_cache` and `cached_hole_size` from
//! before the maple tree: where the last search placed its mapping, and the
//! largest hole it walked past below that. A search for more than that hole
//! starts where the last one ended: nothing below fits it. A smaller one
//! starts from the floor, as before. Any unmap moves the start down to the
//! hole it opens, so freed space is found again.

use super::*;

/// Where a bottom-up search may start, and why it may.
///
/// Holds this invariant: every hole that lies wholly in `[floor, from)` is at
/// most `hole_below` bytes. `from == 0` holds nothing, and every search then
/// starts at its floor.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct FreeHint {
    floor: VirtAddr,
    from: VirtAddr,
    hole_below: usize,
}

impl FreeHint {
    /// Where a search for `len` bytes above `floor` may start: `from`, when
    /// the invariant covers `floor` and rules out every hole below `from`.
    fn start(&self, floor: VirtAddr, len: usize) -> VirtAddr {
        if self.from != 0 && self.floor <= floor && len > self.hole_below {
            floor.max(self.from)
        } else {
            floor
        }
    }
}

/// A hole opens at `addr` (an unmap, a sub-region destroyed): searches must
/// find it again. Holes below it are unchanged, so the invariant holds if the
/// start goes down to where the new hole BEGINS, which is below `addr` when
/// the space just under it was already free: the freed range joins that hole.
/// Going down only to `addr` left the start inside the joined hole, the next
/// search measured only its upper part, and the hint then claimed a hole
/// smaller than the one there: first-fit skipped it for good, and a search
/// that only it could satisfy answered `NO_MEMORY` with the room free.
///
/// Called before the range is emptied, so a mapping or sub-region that
/// reaches `addr` from below is one the unmap cuts at `addr` (or refuses).
pub(super) fn hole_at(inner: &VmarInner, addr: VirtAddr) {
    let mut hint = inner.free_hint.get();
    if addr >= hint.from {
        return;
    }
    // The end of the highest occupied range below `addr`, capped at `addr`;
    // 0 (the hint then holds nothing) when nothing is below.
    let below = |end: VirtAddr| end.min(addr);
    let mapping = inner
        .mappings
        .range(..addr)
        .next_back()
        .map_or(0, |(_, m)| below(m.end_addr()));
    let child = inner
        .children
        .iter()
        .filter(|ch| ch.addr() < addr)
        .map(|ch| below(ch.end_addr()))
        .max()
        .unwrap_or(0);
    hint.from = mapping.max(child);
    inner.free_hint.set(hint);
}

impl VmAddressRegion {
    /// Find a free area with `len`, at or above `min_offset` (the caller's
    /// floor — see `determine_offset`'s `MMAP_MIN_ADDR`; pass 0 for no floor).
    ///
    /// * Fast path — because mappings never overlap, the entry with the greatest
    ///   start also has the greatest end, so the slot just past it is free of
    ///   every mapping. That is where an upward-growing workload (Mesa maps
    ///   thousands of anonymous regions) belongs, and the tree hands back its
    ///   last entry in O(log n) with no walk of the packed low space. Only a
    ///   child sub-VMAR can sit above the top mapping, so that is all this has to
    ///   exclude.
    /// * Fallback — the top is full or a child blocks it: first-fit from
    ///   [`FreeHint::start`], jumping the cursor past each occupied range (a
    ///   straddling mapping, a blocking child, or the next mapping starting
    ///   inside the window) in address order until a `len`-sized hole opens.
    pub(super) fn find_free_area(
        &self,
        inner: &VmarInner,
        min_offset: usize,
        len: usize,
        align: usize,
        max_offset: usize,
    ) -> Option<usize> {
        // TODO: randomize
        debug_assert!(check_aligned(min_offset, align));
        debug_assert!(page_aligned(len));
        let base = self.addr;
        // `max_offset` is the mirror of `min_offset`: a CEILING the whole
        // range has to fit under, which the Linux mmap path uses to keep a
        // 32-bit process's mappings inside the address space it can
        // address. Clamped to this region, so a caller that does not care
        // passes `self.size` (or anything larger) and nothing changes.
        let limit = base + max_offset.min(self.size);
        let floor = base + min_offset;

        // Fast path: just above the highest mapping OR child region (or the
        // floor, if higher). The children count: a thread stack is a child
        // VMAR with a mapping inside, so after a few hundred threads the top
        // mapping of THIS region sits far below the top child, and a
        // candidate taken from the mappings alone collided every time. The
        // fallback below then jumps past the children one at a time, each
        // jump a scan of all of them, so one allocation cost O(children^2):
        // `RseqTest.ManyConcurrent` (2048 stacks) spent its whole timeout in
        // here at 100% CPU.
        let top_mapping = inner
            .mappings
            .values()
            .next_back()
            .map(|m| m.end_addr())
            .unwrap_or(base);
        let top_child = inner
            .children
            .iter()
            .map(|ch| ch.end_addr())
            .max()
            .unwrap_or(base);
        let cand = floor
            .max(top_mapping)
            .max(top_child)
            .next_multiple_of(align);
        if cand.checked_add(len).is_some_and(|e| e <= limit)
            && stack_gap::hit(inner, cand, cand + len).is_none()
            && !inner
                .children
                .iter()
                .any(|ch| ch.addr() < cand + len && ch.end_addr() > cand)
        {
            debug_assert!(self.test_map(inner, cand - base, len, align));
            return Some(cand - base);
        }

        // Fallback: first-fit. Each iteration advances the cursor strictly
        // past one occupied range and re-probes, so it terminates.
        let hint = inner.free_hint.get();
        let start = hint.start(floor, len).next_multiple_of(align);
        let mut from_hint = start != floor;
        // The largest hole walked past. Counted only when the cursor moves a
        // page at a time: an aligned jump skips the padding up to the
        // alignment without seeing it, and the hint must not then claim it.
        let counted = align <= PAGE_SIZE;
        let walk = |mut cursor: VirtAddr| -> (Option<VirtAddr>, usize) {
            let mut passed = 0;
            let found = loop {
                match cursor.checked_add(len) {
                    Some(e) if e <= limit => {}
                    _ => break None,
                }
                // A mapping straddling the cursor (starts at/before it, ends after).
                if let Some((_, m)) = inner.mappings.range(..=cursor).next_back() {
                    if m.end_addr() > cursor {
                        cursor = m.end_addr().next_multiple_of(align);
                        continue;
                    }
                }
                // A child overlapping [cursor, cursor+len): jump past the farthest.
                // Every hole the jump skips lies in `[cursor, last)`, where
                // `last` is the start of the highest blocking child (siblings do
                // not overlap, so it is also the one that ends at `end`): holes
                // between two children, or between a mapping and a child, count
                // too, or the hint would claim less than was passed.
                let blocking = inner
                    .children
                    .iter()
                    .filter(|ch| ch.addr() < cursor + len && ch.end_addr() > cursor);
                if let Some((last, end)) = blocking.fold(None, |acc, ch| match acc {
                    None => Some((ch.addr(), ch.end_addr())),
                    Some((a, e)) => Some((ch.addr().max(a), ch.end_addr().max(e))),
                }) {
                    passed = passed.max(last.saturating_sub(cursor));
                    cursor = end.next_multiple_of(align);
                    continue;
                }
                // The gap under the stack: never handed out.
                if let Some((gap, end)) = stack_gap::hit(inner, cursor, cursor + len) {
                    passed = passed.max(gap.saturating_sub(cursor));
                    cursor = end.next_multiple_of(align);
                    continue;
                }
                // A mapping starting inside the window: the hole is too small.
                if let Some((_, m)) = inner.mappings.range(cursor..cursor + len).next() {
                    passed = passed.max(m.addr() - cursor);
                    cursor = m.end_addr().next_multiple_of(align);
                    continue;
                }
                // Clear of mappings and children.
                debug_assert!(self.test_map(inner, cursor - base, len, align));
                break Some(cursor);
            };
            (found, passed)
        };
        let (mut found, mut passed) = walk(start);
        // A search the hint started that finds nothing is tried once more
        // from the floor: a hint gone stale costs a slower search, never a
        // `NO_MEMORY` with a hole free below it.
        if found.is_none() && from_hint {
            (found, passed) = walk(floor.next_multiple_of(align));
            from_hint = false;
        }
        if counted {
            if let Some(at) = found {
                let (floor, below) = if from_hint {
                    (hint.floor, hint.hole_below)
                } else {
                    (floor, 0)
                };
                inner.free_hint.set(FreeHint {
                    floor,
                    from: at + len,
                    hole_below: below.max(passed),
                });
            }
        }
        found.map(|at| at - base)
    }
}

#[cfg(test)]
#[path = "free_area_tests.rs"]
mod free_area_tests;
