//! Linux `mremap(2)` over a VMAR: [`VmAddressRegion::remap_within`].
//!
//! Linux answers `mremap` per VMA, and its VMAs are MERGED: two adjacent
//! private anonymous ranges with the same protection are one VMA, whether they
//! came from two `mmap`s or from one `mremap` that grew a mapping in place.
//! This kernel keeps them as separate [`VmMapping`]s, and growing in place is
//! precisely what makes a second one (the anonymous tail). So the old range of
//! an `mremap` is allowed to cover a run of such mappings -- what Linux would
//! see as one VMA -- and not just one. Asking for a single mapping made the
//! second `mremap` of any `realloc`-grown buffer fail: grow 4 to 16 pages in
//! place, then shrink it back or grow it again, and the call was `EFAULT`
//! (Redox fixed the same family of bugs in its `mremap`: 5ccd2414, af36ae12).
//!
//! A shrink is the other half: Linux unmaps the dropped part across whatever
//! VMAs it crosses and asks only that what is KEPT be inside one.
//!
//! In a file of its own because `vmar.rs` sits at its size ceiling.
use super::*;

/// Whether Linux would hold `a` and `b`, `b` starting where `a` ends, in one
/// VMA: both private anonymous memory, with the same ceiling and the same
/// protection where they meet.
fn merges_with(a: &VmMapping, b: &VmMapping) -> bool {
    if !a.vmo.is_anon_private() || !b.vmo.is_anon_private() || a.permissions != b.permissions {
        return false;
    }
    let a_last = a.inner.lock().flags.last().copied();
    a_last.is_some() && a_last == b.inner.lock().flags.first().copied()
}

impl VmAddressRegion {
    /// The mappings that cover `[addr, end)` as Linux's one VMA would: the
    /// one containing `addr`, then each that starts where the last ended and
    /// [`merges_with`] it. `NOT_FOUND` (Linux's `EFAULT`) when they stop
    /// short of `end`.
    fn remap_run(
        inner: &VmarInner,
        addr: VirtAddr,
        end: VirtAddr,
    ) -> ZxResult<Vec<Arc<VmMapping>>> {
        let first = Self::mapping_containing(inner, addr).ok_or(ZxError::NOT_FOUND)?;
        let mut run = Vec::new();
        run.try_reserve(1).map_err(|_| ZxError::NO_MEMORY)?;
        let mut reached = first.end_addr();
        run.push(first);
        while reached < end {
            let next = inner
                .mappings
                .get(&reached)
                .cloned()
                .ok_or(ZxError::NOT_FOUND)?;
            if !merges_with(run.last().unwrap(), &next) {
                return Err(ZxError::NOT_FOUND);
            }
            reached = next.end_addr();
            run.try_reserve(1).map_err(|_| ZxError::NO_MEMORY)?;
            run.push(next);
        }
        Ok(run)
    }

    /// [`remap`](Self::remap) with the same ceiling
    /// [`map_ext_within`](Self::map_ext_within) takes, for the same reason: a
    /// `mremap` that MAY MOVE picks a new address exactly the way `mmap`
    /// does, so without the ceiling it is the second way a 32-bit process
    /// ends up holding an address it cannot name. The floor (`min_offset`,
    /// `mmap_min_addr`) likewise: without it a move could land at 0.
    #[allow(clippy::too_many_arguments)]
    pub fn remap_within(
        &self,
        old_addr: VirtAddr,
        old_len: usize,
        new_len: usize,
        may_move: bool,
        fixed: Option<VirtAddr>,
        min_offset: usize,
        max_offset: usize,
    ) -> ZxResult<VirtAddr> {
        if !page_aligned(old_addr)
            || !page_aligned(old_len)
            || !page_aligned(new_len)
            || old_len == 0
            || new_len == 0
        {
            return Err(ZxError::INVALID_ARGS);
        }
        let old_end = old_addr.checked_add(old_len).ok_or(ZxError::INVALID_ARGS)?;
        if let Some(new_addr) = fixed {
            // MREMAP_FIXED: target must be aligned and must not overlap the old
            // range (Linux returns EINVAL for both).
            let new_end = new_addr.checked_add(new_len).ok_or(ZxError::INVALID_ARGS)?;
            if !page_aligned(new_addr) || new_addr < self.addr || new_end > self.end_addr() {
                return Err(ZxError::INVALID_ARGS);
            }
            // And under the caller's ceiling, with `ENOMEM` rather than
            // `EINVAL`: see [`map_ext_within`](Self::map_ext_within). The
            // in-region test above has already passed, so this is the case of
            // a target that exists but is out of the caller's reach.
            if new_end > self.addr + max_offset.min(self.size) {
                return Err(ZxError::NO_MEMORY);
            }
            if new_addr < old_end && old_addr < new_end {
                return Err(ZxError::INVALID_ARGS);
            }
        }

        let mut guard = self.inner.lock();
        let inner = guard.as_mut().ok_or(ZxError::BAD_STATE)?;

        let shrink = fixed.is_none() && new_len <= old_len;
        // A shrink keeps `[old_addr, old_addr + new_len)` and only that has
        // to be one VMA; the rest is unmapped whatever it crosses.
        let run = Self::remap_run(
            inner,
            old_addr,
            if shrink { old_addr + new_len } else { old_end },
        )?;
        if shrink {
            if new_len < old_len {
                self.unmap_inner_why(
                    old_addr + new_len,
                    old_len - new_len,
                    inner,
                    "mremap_shrink",
                )?;
            }
            return Ok(old_addr);
        }

        // `vma_to_resize`: what is kept of the old range has to be one VMA,
        // and Linux splits a VMA where its protection changes -- this kernel
        // keeps such pages in one mapping, with flags per page. A range
        // across an `mprotect` boundary is `EFAULT` (`NOT_FOUND` here).
        let keep_end = old_addr + old_len.min(new_len);
        let mut uniform: Option<MMUFlags> = None;
        for mapping in &run {
            let m = mapping.inner.lock();
            let start = old_addr.max(m.addr);
            let end = keep_end.min(m.end_addr());
            if start >= end {
                continue;
            }
            let first = (start - m.addr) / PAGE_SIZE;
            for (_, _, flags) in m.flags.slice(first..first + pages(end - start)).runs() {
                if *uniform.get_or_insert(flags) != flags {
                    uniform = None;
                    break;
                }
            }
            if uniform.is_none() {
                break;
            }
        }
        if uniform.is_none() {
            drop(run);
            // `mremap_to` as the kernels before 6.17 do it, the ones whose
            // version this kernel gives: the target, and the part of the
            // old range a shrink drops, are unmapped before the range is
            // found to cross a VMA, and stay unmapped.
            if let Some(new_addr) = fixed {
                self.unmap_inner_why(new_addr, new_len, inner, "mremap_fixed_target")?;
                if new_len < old_len {
                    self.unmap_inner_why(
                        old_addr + new_len,
                        old_len - new_len,
                        inner,
                        "mremap_shrink",
                    )?;
                }
            }
            return Err(ZxError::NOT_FOUND);
        }

        // Each mapping's share of the old range: its piece's start, length,
        // offset into its object and per-page flags (protection state an
        // earlier mprotect applied to a sub-range survives the move).
        let mut pieces = Vec::new();
        pieces
            .try_reserve(run.len())
            .map_err(|_| ZxError::NO_MEMORY)?;
        for mapping in &run {
            let m = mapping.inner.lock();
            let start = old_addr.max(m.addr);
            let len = old_end.min(m.end_addr()) - start;
            let first = (start - m.addr) / PAGE_SIZE;
            let flags = m.flags.slice(first..first + pages(len));
            pieces.push((start, len, m.vmo_offset + (start - m.addr), flags));
        }
        let last = run.last().unwrap();
        let (last_start, _, last_vmo_off, ref last_flags) = *pieces.last().unwrap();
        let tail_flag = *last_flags.last().unwrap();
        let permissions = last.permissions;

        // How much of the new length the objects can back: every piece but
        // the last whole, and the last as far as its object reaches from the
        // piece onward. For anonymous mappings the object ends with the
        // mapping (nothing past the old range); a shared file object may
        // extend further, in which case the grown part keeps showing file
        // content like Linux does. Saturating: a mapping may reach past its
        // object's end (and an object may shrink under one), and then the
        // object backs none of it.
        let lead = last_start - old_addr;
        let backed = (lead + last.vmo.len().saturating_sub(last_vmo_off)).min(new_len);

        if fixed.is_none() {
            // Grow in place when the old range is the tail of its mapping and
            // the address space right after it is free.
            let delta = new_len - old_len;
            // The ceiling bounds the growth as well. Growing in place is the
            // third way a mapping ends up above what the caller can address:
            // a mapping that ends just under the ceiling would otherwise be
            // stretched straight through it without any address being chosen.
            // Linux bounds this the same way, in `vma_to_resize`.
            let in_place_ok = old_end == last.end_addr()
                && old_end + delta <= self.end_addr()
                && old_end + delta <= self.addr + max_offset.min(self.size)
                && self.test_map(inner, old_end - self.addr, delta, PAGE_SIZE);
            if in_place_ok {
                if backed < new_len {
                    inner.vm_size.room_for(1)?;
                    // Anonymous tail, demand-paged: zero on first touch.
                    let ends = last_vmo_off + (backed - lead) == last.vmo.len();
                    let tail_vmo = discard::tail_like(&last.vmo, ends, pages(delta));
                    let tail = VmMapping::new(
                        old_end,
                        delta,
                        tail_vmo,
                        0,
                        permissions,
                        tail_flag,
                        self.page_table.clone(),
                    );
                    inner.insert_mapping(tail);
                } else {
                    // The object already covers the extension: stretch the mapping.
                    {
                        let mut m = last.inner.lock();
                        m.size += delta;
                        m.flags.extend_repeat(tail_flag, pages(delta));
                    }
                    // The mapping stayed in the map, so neither `insert_mapping`
                    // nor `remove_mapping` saw this growth: account for it here.
                    inner.note_grown(delta);
                }
                return Ok(old_addr);
            }

            if !may_move {
                return Err(ZxError::NO_MEMORY);
            }
        }

        // Move: reserve the target range, re-map each piece's object window
        // there, add an anonymous tail for growth past the last object, then
        // drop the old range. Room for all of them first, as `mremap` asks
        // `map_count` for 3 per VMA.
        inner.vm_size.room_for(pieces.len() + 2)?;
        let target_offset = match fixed {
            Some(new_addr) => {
                // MREMAP_FIXED unmaps whatever occupied the target, like MAP_FIXED.
                self.unmap_inner_why(new_addr, new_len, inner, "mremap_fixed_target")?;
                let offset = new_addr
                    .checked_sub(self.addr)
                    .ok_or(ZxError::INVALID_ARGS)?;
                if !self.test_map(inner, offset, new_len, PAGE_SIZE) {
                    return Err(ZxError::NO_MEMORY);
                }
                offset
            }
            None => {
                self.determine_offset(inner, None, new_len, PAGE_SIZE, min_offset, max_offset)?
            }
        };
        let new_addr = self.addr + target_offset;

        let count = pieces.len();
        for (i, ((start, len, vmo_off, flags), mapping)) in
            pieces.into_iter().zip(run.iter()).enumerate()
        {
            let at = start - old_addr;
            if at >= new_len {
                break;
            }
            // A FIXED shrink moves FEWER pages than the old range had; the
            // last piece moves as far as its object backs (file growth).
            let window = if i + 1 == count {
                backed - at
            } else {
                len.min(new_len - at)
            };
            // An empty window is no mapping: inserted, the tail below would
            // replace it under the same key and the map count keep both.
            if window == 0 {
                continue;
            }
            let moved = VmMapping::new(
                new_addr + at,
                window,
                mapping.vmo.clone(),
                vmo_off,
                mapping.permissions,
                tail_flag,
                self.page_table.clone(),
            );
            {
                // Preserve the per-page protection state of the moved window;
                // pages the object backs beyond the old window (file growth)
                // take the tail's. The vector is first cut down to the window
                // before padding it out.
                let mut m = moved.inner.lock();
                let window_pages = pages(window);
                let extra = window_pages.saturating_sub(flags.len());
                m.flags = flags;
                m.flags.truncate(window_pages);
                m.flags.extend_repeat(tail_flag, extra);
            }
            // Install PTEs for the frames that already exist so the caller's
            // immediately-following accesses (memcpy into a realloc'd buffer)
            // do not pay one page fault each; untouched pages keep
            // demand-faulting exactly like they did at the old address. Same
            // approach as the fork path.
            moved.map_committed()?;
            inner.insert_mapping(moved);
        }
        if backed < new_len {
            let ends = last_vmo_off + (backed - lead) == last.vmo.len();
            let tail_vmo = discard::tail_like(&last.vmo, ends, pages(new_len - backed));
            let tail = VmMapping::new(
                new_addr + backed,
                new_len - backed,
                tail_vmo,
                0,
                permissions,
                tail_flag,
                self.page_table.clone(),
            );
            inner.insert_mapping(tail);
        }
        self.unmap_inner_why(old_addr, old_len, inner, "mremap_move_old")?;
        Ok(new_addr)
    }
}

#[cfg(test)]
#[path = "remap_run_tests.rs"]
mod tests;
