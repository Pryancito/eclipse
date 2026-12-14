//! `sched_setaffinity(2)` promises the caller is off a forbidden CPU by the
//! time it returns; [`must_leave_this_cpu`] is the decision.

use super::*;

/// Pinning yourself to the CPU you are already on moves nobody.
#[test]
fn a_mask_that_still_allows_this_cpu_moves_nobody() {
    assert!(!must_leave_this_cpu(true, 0b0001, 0));
    assert!(!must_leave_this_cpu(true, 0b0110, 1));
    assert!(!must_leave_this_cpu(true, 0b0110, 2));
    assert!(!must_leave_this_cpu(true, u64::MAX, 63));
}

/// Pinning yourself away from it is the case the man page names, and the
/// case that used to keep running on a CPU the mask forbids.
#[test]
fn pinning_yourself_off_this_cpu_takes_you_off_it() {
    assert!(must_leave_this_cpu(true, 0b0010, 0));
    assert!(must_leave_this_cpu(true, 0b0110, 0));
    assert!(must_leave_this_cpu(true, 1 << 63, 0));
    assert!(must_leave_this_cpu(true, 0b0001, 1));
}

/// Re-pinning somebody else never yields *here*: it is not this thread's
/// CPU that the mask talks about, and this thread did nothing wrong.
#[test]
fn re_pinning_a_third_party_never_yields_on_this_cpu() {
    assert!(!must_leave_this_cpu(false, 0b0010, 0));
    assert!(!must_leave_this_cpu(false, 0, 0));
    assert!(!must_leave_this_cpu(false, 0b0001, 1));
    // Not even the unrepresentable CPU, which for ourselves does yield.
    assert!(!must_leave_this_cpu(
        false,
        u64::MAX,
        kernel_hal::config::MAX_CORE_NUM
    ));
}

/// A CPU the mask cannot name is not in the mask, so it is one to leave.
/// The range guard must not turn that into "stay".
#[test]
fn a_cpu_no_mask_can_name_is_a_cpu_to_leave() {
    let over = kernel_hal::config::MAX_CORE_NUM;
    assert!(must_leave_this_cpu(true, u64::MAX, over));
    assert!(must_leave_this_cpu(true, u64::MAX, over + 7));
    // And the last representable one is still decided by the mask, not by
    // the guard: an off-by-one in it would show up right here.
    assert!(!must_leave_this_cpu(true, 1 << (over - 1), over - 1));
    assert!(must_leave_this_cpu(true, 1 << (over - 2), over - 1));
}
