use super::*;

/// The range check a render node puts in front of every pointer a client
/// hands it, at the one place it can be wrong without any test noticing: an
/// address plus a length that WRAPS.
///
/// `decode_tests` exercises this through `copy_user_slice`, with ordinary
/// addresses and with a null one, and both of those die loudly when the
/// guard goes -- the process segfaults. What neither reaches is the addition
/// itself: with `wrapping_add` in place of `checked_add`, an address near the
/// top of the address space plus a length lands back DOWN at a small number,
/// which is below the user ceiling, so the range is accepted and the copy
/// reads whatever is at the bottom of the address space.
///
/// The ceiling and its edge go with it, because a `<` for a `<=` there costs
/// a client the last byte it is entitled to.
#[test]
fn a_user_range_that_wraps_past_the_top_of_the_address_space_is_refused() {
    const USER_MAX: usize = 0x0000_8000_0000_0000;

    // The wrap: `addr + bytes` cannot be held, so there is no range at all.
    assert!(
        !user_range_ok(usize::MAX - 8, 64),
        "an address plus a length that wraps names no range"
    );
    assert!(!user_range_ok(usize::MAX, 1), "nor does the very last byte");

    // The ceiling, from both sides, so neither the bound nor its strictness
    // can move without this failing.
    assert!(
        user_range_ok(USER_MAX - 1, 1),
        "the last byte of the user half is the client's"
    );
    assert!(
        !user_range_ok(USER_MAX - 1, 2),
        "and the first byte above it is not"
    );
    assert!(!user_range_ok(USER_MAX, 1), "nor the ceiling itself");

    // And the two answers that have nothing to do with the arithmetic.
    assert!(user_range_ok(0, 0), "an empty range needs no address");
    assert!(!user_range_ok(0, 1), "a null pointer is not a range");
}

/// `exec_failure_changed` is what keeps a wedged EXEC from writing the same
/// line to the console on every submission, and nothing measured either half
/// of it.
///
/// It is a `swap`, so it answers AND remembers in one step: a signature that
/// differs from the last one is reported and becomes the last one. Reading
/// instead of swapping never remembers, so the line comes back on every EXEC
/// -- which is the flood the function exists to stop, on a card that is
/// failing thousands of submissions a second. Inverting the comparison is
/// worse the other way: only a REPEAT is reported, so the first failure, the
/// one that says what broke, is the one that stays silent.
#[test]
fn an_exec_failure_is_reported_once_and_the_next_different_one_again() {
    let _g = crate::test_globals::LOCK.lock();

    // Signatures of this test's own, clear of anything else that reports.
    const A: u64 = 0x5151_0001;
    const B: u64 = 0x5151_0002;

    assert!(exec_failure_changed(A), "a failure not seen before is news");
    assert!(
        !exec_failure_changed(A),
        "the same failure again is not: it was remembered, not just read"
    );
    assert!(
        !exec_failure_changed(A),
        "and stays remembered however many times it repeats"
    );
    assert!(exec_failure_changed(B), "a DIFFERENT failure is news again");
    assert!(!exec_failure_changed(B), "and then it is not");
    assert!(
        exec_failure_changed(A),
        "the one before it is news once more: only the last is remembered"
    );
}
