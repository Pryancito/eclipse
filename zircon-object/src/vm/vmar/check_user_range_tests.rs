//! [`VmAddressRegion::check_user_range`]: the question every system call that
//! takes a pointer asks before it touches the bytes. It had no test in this
//! crate at all, and four mutants of it lived: the flags it reads for the
//! pages AFTER the first, the two guards that tell a kernel mapping from a
//! user one and a refused access from a missing page, and where the walk
//! stops.
//!
//! Unlike [`range_allows`](VmAddressRegion::range_allows), which answers
//! yes/no, this one answers WHICH refusal, and the two are not the same
//! answer to a caller: `NOT_FOUND` is `EFAULT` and `ACCESS_DENIED` is the
//! refusal a program sees as `SIGSEGV`.
//!
//! In a file of its own because `vmar.rs` sits at its size ceiling.
use super::*;

const RW: MMUFlags = MMUFlags::from_bits_truncate(
    MMUFlags::READ.bits() | MMUFlags::WRITE.bits() | MMUFlags::USER.bits(),
);
const RO: MMUFlags = MMUFlags::from_bits_truncate(MMUFlags::READ.bits() | MMUFlags::USER.bits());

/// A root VMAR with one mapping of `flags`, `pages` long, at its base.
fn a_mapping(flags: MMUFlags, pages: usize) -> (Arc<VmAddressRegion>, VirtAddr) {
    let vmar = VmAddressRegion::new_root();
    let vmo = VmObject::new_paged(pages);
    vmar.map_at(0, vmo, 0, pages * PAGE_SIZE, flags).unwrap();
    let base = vmar.addr();
    (vmar, base)
}

/// The walk asks each PAGE of the range for its own flags, not the first
/// page's over and over. A range that starts in a writable page and runs into
/// one an `mprotect` made read-only must be refused: the kernel has no fixup
/// for the fault it would take halfway through the copy, so a `write(2)` from
/// such a range halted the machine.
///
/// The address is deliberately not page-aligned, which is the case that tells
/// the two ends of `page.max(addr)` apart: for the first page the question is
/// about `addr`, and from the second on it is about the page.
#[test]
fn a_range_that_runs_into_a_page_with_less_access_is_refused() {
    let (vmar, base) = a_mapping(RW, 3);
    let page = |n: usize| base + n * PAGE_SIZE;
    vmar.protect(page(1), PAGE_SIZE, RO).unwrap();

    assert_eq!(
        vmar.check_user_range(page(0) + 8, 2 * PAGE_SIZE, MMUFlags::WRITE),
        Err(ZxError::ACCESS_DENIED),
        "a write that reaches a read-only page was allowed",
    );
    // Reading the same range is fine, so what was refused is the access and
    // not the range.
    assert_eq!(
        vmar.check_user_range(page(0) + 8, 2 * PAGE_SIZE, MMUFlags::READ),
        Ok(()),
    );
    // And the writable page on its own still takes a write.
    assert_eq!(
        vmar.check_user_range(page(0) + 8, PAGE_SIZE - 8, MMUFlags::WRITE),
        Ok(()),
    );
}

/// A mapping without `USER` is the kernel's own, and a user pointer into it
/// is no pointer: `NOT_FOUND`, which the caller turns into `EFAULT`. A
/// program that could name kernel memory in a system call would have the
/// kernel read and write it on its behalf.
#[test]
fn a_mapping_that_is_not_the_users_is_not_found() {
    let (vmar, base) = a_mapping(MMUFlags::READ | MMUFlags::WRITE, 1);
    assert_eq!(
        vmar.check_user_range(base, 8, MMUFlags::READ),
        Err(ZxError::NOT_FOUND),
        "a kernel mapping answered a user range",
    );
    // The same mapping with `USER` does answer, so the refusal is that flag.
    let (users, at) = a_mapping(RW, 1);
    assert_eq!(users.check_user_range(at, 8, MMUFlags::READ), Ok(()));
}

/// And a page the user does own but may not write is `ACCESS_DENIED`, not
/// `NOT_FOUND`: two different refusals from two different guards, which is
/// what keeps either from standing in for the other.
#[test]
fn a_write_to_a_read_only_range_is_denied_and_not_missing() {
    let (vmar, base) = a_mapping(RO, 2);
    assert_eq!(
        vmar.check_user_range(base, 2 * PAGE_SIZE, MMUFlags::READ),
        Ok(())
    );
    assert_eq!(
        vmar.check_user_range(base, 2 * PAGE_SIZE, MMUFlags::WRITE),
        Err(ZxError::ACCESS_DENIED),
    );
    // Past the mapping it is missing instead, so the two answers are told
    // apart by what is wrong and not by the call.
    assert_eq!(
        vmar.check_user_range(base, 3 * PAGE_SIZE, MMUFlags::READ),
        Err(ZxError::NOT_FOUND),
    );
}

/// The walk stops on the page the range's LAST BYTE is in. One page further
/// and a range that ends on its mapping's last byte -- which is every range
/// that reaches the end of a buffer -- asks about the unmapped page after it
/// and comes back `NOT_FOUND`.
#[test]
fn a_range_that_ends_on_the_last_byte_of_its_mapping_is_whole() {
    let (vmar, base) = a_mapping(RW, 2);
    for len in [
        2 * PAGE_SIZE,
        2 * PAGE_SIZE - 1,
        PAGE_SIZE + 1,
        PAGE_SIZE,
        1,
    ] {
        assert_eq!(
            vmar.check_user_range(base, len, MMUFlags::READ),
            Ok(()),
            "{:#x} bytes from the start of a two-page mapping",
            len,
        );
    }
    // One byte more is one byte too many.
    assert_eq!(
        vmar.check_user_range(base, 2 * PAGE_SIZE + 1, MMUFlags::READ),
        Err(ZxError::NOT_FOUND),
    );
    // A zero-length range names no byte at all and is allowed, whatever it
    // points at: Linux checks nothing for a zero-length copy either.
    assert_eq!(vmar.check_user_range(0, 0, MMUFlags::WRITE), Ok(()));
}
