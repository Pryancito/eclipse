//! `MAP_GROWSDOWN`: a mapping that grows down to a fault below it, as a
//! stack does (`expand_downwards` in `mm/mmap.c`).
//!
//! The range is remembered in [`super::vm_attrs::MmAttrs::grows_down`]. A
//! fault on a page with no mapping, under such a range and with nothing in
//! between, maps the pages from the faulting one up to the range as more of
//! the same anonymous memory and the fault is taken again. It is refused,
//! and the fault stays a `SIGSEGV`, when another mapping ends less than
//! `stack_guard_gap` below the new bottom, or the range would pass
//! `RLIMIT_STACK`.

use super::*;
use zircon_object::vm::{round_down_pages, VmObject, PAGE_SIZE, STACK_GUARD_GAP};

/// Grow the `MAP_GROWSDOWN` mapping above `addr` down to it. `true` once
/// the page at `addr` is mapped.
pub fn grow_down_to(proc: &Arc<Process>, addr: usize) -> bool {
    let Some(lp) = proc.try_linux() else {
        return false;
    };
    let mm = lp.aspace_lock();
    let _aspace = mm.lock();
    let vmar = proc.vmar();
    let page = round_down_pages(addr);
    // The lowest growing range above the page.
    let Some((bottom, top)) = lp.with_mm_attrs(|a| {
        a.grows_down
            .pieces(page, usize::MAX)
            .into_iter()
            .map(|(s, e, ())| (s, e))
            .find(|&(s, _)| s > page)
    }) else {
        return false;
    };
    let len = bottom - page;
    // Nothing between the page and the range, nor in the gap under it.
    if !vmar.range_is_free(page, len) {
        return false;
    }
    let gap_start = page.saturating_sub(STACK_GUARD_GAP).max(vmar.addr());
    if gap_start < page && !vmar.range_is_free(gap_start, page - gap_start) {
        return false;
    }
    let limit = lp
        .rlimit(RLIMIT_STACK, None, false)
        .map_or(u64::MAX, |l| l.cur);
    if (top - page) as u64 > limit {
        return false;
    }
    let Some(m) = vmar.find_mapping(bottom) else {
        return false;
    };
    let (Some((_, _, _, ceiling)), Ok(flags)) = (m.vmo_span(bottom), m.get_flags(bottom)) else {
        return false;
    };
    let vmo = VmObject::new_paged(len / PAGE_SIZE);
    vmo.set_anon_private();
    if vmar
        .map_ext(
            Some(page - vmar.addr()),
            vmo,
            0,
            len,
            ceiling,
            flags,
            false,
            false,
            false,
        )
        .is_err()
    {
        return false;
    }
    lp.with_mm_attrs(|a| a.grows_down.set(page, bottom, Some(())));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcore_fs_ramfs::RamFS;
    use zircon_object::vm::MMUFlags;

    fn growing(id: u64) -> (Arc<Process>, usize) {
        let proc = Process::create_with_fixed_id_ext(
            &crate::process::ROOT_JOB,
            id,
            "grows_down",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let at = proc
            .vmar()
            .map_ext(
                Some(0x3_7800_0000),
                VmObject::new_paged(2),
                0,
                2 * PAGE_SIZE,
                MMUFlags::RXW | MMUFlags::USER,
                MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
                false,
                false,
                false,
            )
            .unwrap();
        proc.linux()
            .with_mm_attrs(|a| a.grows_down.set(at, at + 2 * PAGE_SIZE, Some(())));
        (proc, at)
    }

    /// A fault three pages under the bottom maps those pages, writable as
    /// the rest, and the range now starts there.
    #[test]
    fn a_fault_below_grows_the_mapping_down_to_it() {
        let (proc, at) = growing(9_100_201);
        let fault = at - 3 * PAGE_SIZE + 8;
        assert!(grow_down_to(&proc, fault));
        let vmar = proc.vmar();
        assert!(vmar
            .handle_page_fault(fault, MMUFlags::WRITE | MMUFlags::USER)
            .is_ok());
        assert_eq!(
            proc.linux()
                .with_mm_attrs(|a| a.grows_down.pieces(0, usize::MAX)),
            alloc::vec![(at - 3 * PAGE_SIZE, at + 2 * PAGE_SIZE, ())]
        );
    }

    /// A mapping that would end up inside `stack_guard_gap` of the new
    /// bottom stops the growth: the fault stays a `SIGSEGV`.
    #[test]
    fn a_mapping_in_the_guard_gap_stops_it() {
        let (proc, at) = growing(9_100_202);
        let low = at - 16 * PAGE_SIZE;
        proc.vmar()
            .map_ext(
                Some(low - proc.vmar().addr()),
                VmObject::new_paged(1),
                0,
                PAGE_SIZE,
                MMUFlags::RXW | MMUFlags::USER,
                MMUFlags::READ | MMUFlags::USER,
                false,
                false,
                false,
            )
            .unwrap();
        assert!(!grow_down_to(&proc, at - PAGE_SIZE));
        // Nor does a fault under a range that does not grow.
        assert!(!grow_down_to(&proc, low - PAGE_SIZE));
    }
}
