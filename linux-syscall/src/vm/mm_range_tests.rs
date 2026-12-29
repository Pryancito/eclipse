//! The same hostile `(addr, len)` asked of every memory syscall that takes
//! one. The errnos differ between them -- that is the man pages, not an
//! accident -- but "success over a range I never looked at" is not among
//! them anywhere.

use super::{
    brk_target, madvise_args, mincore_args, mlock_args, mprotect_args, mremap_args, msync_args,
    munmap_args, roundup_pages, USER_ASPACE_END,
};
use alloc::vec::Vec;
use linux_object::error::LxError;

const PAGE: usize = 4096;
const MS_ASYNC: usize = 1;
const MS_INVALIDATE: usize = 2;
const MS_SYNC: usize = 4;
const MADV_NORMAL: usize = 0;
const MADV_DONTNEED: usize = 4;

/// The lengths that used to arrive looking like an empty range, plus the
/// one whose round-up is clean and whose addition is not, plus one that
/// survives both and is still bigger than the address space.
const HOSTILE: [usize; 4] = [usize::MAX, usize::MAX - 4094, usize::MAX - 4095, 1 << 63];

/// Every taker of a `(addr, len)` pair, by name, so a syscall left out of
/// the rule shows up as a name rather than as a line number.
fn answers(addr: usize, len: usize) -> Vec<(&'static str, Result<(), LxError>)> {
    vec![
        ("munmap", munmap_args(addr, len).map(|_| ())),
        ("mprotect", mprotect_args(addr, len).map(|_| ())),
        ("msync", msync_args(addr, len, MS_SYNC).map(|_| ())),
        ("mincore", mincore_args(addr, len).map(|_| ())),
        (
            "madvise",
            madvise_args(addr, len, MADV_DONTNEED).map(|_| ()),
        ),
        ("mlock", mlock_args(addr, len).map(|_| ())),
        ("mremap", mremap_args(addr, len, len, false).map(|_| ())),
    ]
}

#[test]
fn no_memory_syscall_takes_a_length_that_names_the_whole_address_space() {
    for len in HOSTILE {
        for (name, answer) in answers(0x1000, len) {
            // msync and mlock round with a wrapping add, as Linux does,
            // and a length within a page of `SIZE_MAX` rounds to nothing:
            // success, on Linux too. See the test below.
            let wraps_to_nothing = len.wrapping_add(PAGE - 1) & !(PAGE - 1) == 0;
            if matches!(name, "msync" | "mlock") && wraps_to_nothing {
                assert_eq!(answer, Ok(()), "{} len={:#x}", name, len);
                continue;
            }
            assert!(answer.is_err(), "{} accepted len={:#x}", name, len);
        }
    }
}

#[test]
fn msync_and_mlock_round_the_length_with_linuxs_wrapping_add() {
    // `mm/msync.c`: `len = (len + ~PAGE_MASK) & PAGE_MASK;` and an empty
    // range is 0. `mm/mlock.c` the same, and an end below the start is
    // EINVAL (`apply_vma_lock_flags`).
    assert_eq!(msync_args(0x1000, usize::MAX, MS_SYNC), Ok(None));
    assert_eq!(mlock_args(0x1000, usize::MAX), Ok(None));
    assert_eq!(
        msync_args(0x1000, usize::MAX - 4095, MS_SYNC),
        Err(LxError::ENOMEM)
    );
    assert_eq!(mlock_args(0x1000, usize::MAX - 4095), Err(LxError::EINVAL));
    // An unaligned address with no length still covers its page.
    assert_eq!(mlock_args(0x1001, 0), Ok(Some((0x1000, 0x2000))));
}

#[test]
fn madvise_past_the_address_space_is_a_hole_and_a_wrap_is_einval() {
    // `do_madvise`: a length whose round-up wraps, or an end below the
    // start, is EINVAL; a range that merely runs past the top finds a
    // hole in the VMA walk, which is ENOMEM.
    assert_eq!(
        madvise_args(0x1000, usize::MAX, MADV_DONTNEED),
        Err(LxError::EINVAL)
    );
    assert_eq!(
        madvise_args(0x1000, usize::MAX - 4095, MADV_DONTNEED),
        Err(LxError::EINVAL)
    );
    assert_eq!(
        madvise_args(0x1000, 1 << 63, MADV_DONTNEED),
        Err(LxError::ENOMEM)
    );
}

#[test]
fn each_one_refuses_it_the_way_its_own_man_page_does() {
    let len = usize::MAX;
    assert_eq!(munmap_args(0x1000, len), Err(LxError::EINVAL));
    assert_eq!(mprotect_args(0x1000, len), Err(LxError::ENOMEM));
    assert_eq!(msync_args(0x1000, len, MS_SYNC), Ok(None));
    assert_eq!(mincore_args(0x1000, len), Err(LxError::ENOMEM));
    assert_eq!(
        madvise_args(0x1000, len, MADV_DONTNEED),
        Err(LxError::EINVAL)
    );
    assert_eq!(mlock_args(0x1000, len), Ok(None));
    assert_eq!(mlock_args(0x1000, 1 << 63), Err(LxError::ENOMEM));
    assert_eq!(mremap_args(0x1000, len, PAGE, false), Err(LxError::EINVAL));
    // `usize::MAX` rounds to nothing, which `!PAGE_ALIGN(new_len)` refuses
    // whether or not a destination was named.
    assert_eq!(mremap_args(0x1000, PAGE, len, false), Err(LxError::EINVAL));
    assert_eq!(mremap_args(0x1000, PAGE, len, true), Err(LxError::EINVAL));
}

#[test]
fn an_empty_range_is_a_bad_argument_only_to_the_two_that_must_move_something() {
    assert_eq!(munmap_args(0x1000, 0), Err(LxError::EINVAL));
    assert_eq!(mremap_args(0x1000, 0, PAGE, false), Err(LxError::EINVAL));
    assert_eq!(mremap_args(0x1000, PAGE, 0, false), Err(LxError::EINVAL));
    // The rest answer an honest zero. `mprotect` in particular: Linux
    // returns before it looks at a single VMA, and the VMAR below refuses
    // a zero-length protect, so this is the difference between 0 and a
    // logged incomplete transition -- or a hard EINVAL under W^X enforce.
    assert_eq!(mprotect_args(0x1000, 0), Ok(None));
    assert_eq!(msync_args(0x1000, 0, MS_SYNC), Ok(None));
    assert_eq!(mincore_args(0x1000, 0), Ok(0));
    assert_eq!(madvise_args(0x1000, 0, MADV_DONTNEED), Ok(None));
    assert_eq!(mlock_args(0x1000, 0), Ok(None));
}

#[test]
fn an_unaligned_address_is_einval_everywhere_but_mlock() {
    for (name, answer) in answers(0x1001, PAGE) {
        if name == "mlock" {
            // mlock(2) rounds the address DOWN instead of refusing it.
            assert!(answer.is_ok(), "mlock refused an unaligned address");
            continue;
        }
        assert_eq!(
            answer,
            Err(LxError::EINVAL),
            "{} on an unaligned address",
            name
        );
    }
}

#[test]
fn an_address_aligned_to_less_than_a_page_is_still_unaligned() {
    // The check is `addr % PAGE_SIZE`, and every case above hands over an
    // ODD address -- so a check that had decayed to "is it even" would pass
    // the lot. Half a page is what a caller gets from an 8- or 2048-byte
    // alignment and hands straight to `mprotect`.
    for (name, answer) in answers(0x1000 + PAGE / 2, PAGE) {
        if name == "mlock" {
            // mlock(2) rounds the address DOWN instead of refusing it.
            assert!(answer.is_ok(), "mlock refused an unaligned address");
            continue;
        }
        assert_eq!(
            answer,
            Err(LxError::EINVAL),
            "{} on an address aligned to half a page",
            name
        );
    }
}

#[test]
fn mremaps_new_length_is_not_measured_from_the_old_address() {
    // `may_move` places the new mapping wherever it likes, so the new
    // length is bounded against the address space as a whole. Anchored at
    // `old_addr` instead, a grow of a mapping near the top of the space is
    // refused for a room problem that moving it is there to solve.
    let old = USER_ASPACE_END - PAGE;
    assert_eq!(
        mremap_args(old, PAGE, 16 * PAGE, false),
        Ok((PAGE, 16 * PAGE))
    );
}

#[test]
fn mlock_rounds_the_address_down_and_stretches_the_length_over_it() {
    // `mlock(0x1001, PAGE)` covers two pages on Linux, not one:
    // `len = PAGE_ALIGN(len + offset_in_page(start))`.
    assert_eq!(mlock_args(0x1001, PAGE), Ok(Some((0x1000, 0x3000))));
    assert_eq!(mlock_args(0x1000, PAGE), Ok(Some((0x1000, 0x2000))));
    assert_eq!(mlock_args(0x1fff, 1), Ok(Some((0x1000, 0x2000))));
}

#[test]
fn mlock_bounds_the_sum_and_not_only_the_length() {
    // The old order rounded AFTER the addition -- `checked_add(len).map(
    // roundup_pages)` -- so a sum of `usize::MAX` gave an end of zero,
    // which is below every start: the walk that proves the range is mapped
    // ran zero times and `mlock` reported the whole space locked.
    let addr = 0x1000;
    assert_eq!(roundup_pages(addr + (usize::MAX - addr)), 0);
    // On Linux that end wraps below the start, which is EINVAL.
    assert_eq!(mlock_args(addr, usize::MAX - addr), Err(LxError::EINVAL));
}

#[test]
fn the_last_page_of_the_address_space_is_still_usable() {
    let top = USER_ASPACE_END - PAGE;
    assert_eq!(munmap_args(top, PAGE), Ok(PAGE));
    assert_eq!(mprotect_args(top, PAGE), Ok(Some(PAGE)));
    assert_eq!(msync_args(top, PAGE, MS_SYNC), Ok(Some(PAGE)));
    assert_eq!(mincore_args(top, PAGE), Ok(1));
    assert_eq!(madvise_args(top, PAGE, MADV_DONTNEED), Ok(Some(PAGE)));
    assert_eq!(mlock_args(top, PAGE), Ok(Some((top, USER_ASPACE_END))));
    assert_eq!(mremap_args(top, PAGE, PAGE, false), Ok((PAGE, PAGE)));
}

#[test]
fn mincore_counts_pages_and_not_bytes() {
    assert_eq!(mincore_args(0x1000, 1), Ok(1));
    assert_eq!(mincore_args(0x1000, PAGE), Ok(1));
    assert_eq!(mincore_args(0x1000, PAGE + 1), Ok(2));
}

#[test]
fn msync_keeps_the_flag_rules_it_already_had() {
    assert_eq!(msync_args(0x1000, PAGE, 8), Err(LxError::EINVAL));
    assert_eq!(
        msync_args(0x1000, PAGE, MS_SYNC | MS_ASYNC),
        Err(LxError::EINVAL)
    );
    assert_eq!(msync_args(0x1000, PAGE, 0), Ok(Some(PAGE)));
    assert_eq!(msync_args(0x1000, PAGE, MS_INVALIDATE), Ok(Some(PAGE)));
}

#[test]
fn madvise_keeps_rejecting_advice_it_does_not_know() {
    assert_eq!(madvise_args(0x1000, PAGE, 7), Err(LxError::EINVAL));
    assert_eq!(madvise_args(0x1000, PAGE, MADV_NORMAL), Ok(Some(PAGE)));
}

#[test]
fn brk_keeps_the_old_break_for_one_it_cannot_reach() {
    let heap = 0x40_0000;
    // The whole of it in one line: `roundup_pages(usize::MAX)` is 0, zero
    // is below the current break, so the shrink branch took `brk(-1)` and
    // moved the program's heap end to address 0 -- under its own text.
    assert_eq!(roundup_pages(usize::MAX), 0);
    assert_eq!(brk_target(usize::MAX, heap), None);
    assert_eq!(brk_target(USER_ASPACE_END + 1, heap), None);
    assert_eq!(brk_target(heap - 1, heap), None);
}

#[test]
fn brk_rounds_a_break_it_can_reach_up_to_a_page() {
    let heap = 0x40_0000;
    assert_eq!(brk_target(heap, heap), Some(heap));
    assert_eq!(brk_target(heap + 1, heap), Some(heap + PAGE));
    assert_eq!(brk_target(USER_ASPACE_END, heap), Some(USER_ASPACE_END));
}
