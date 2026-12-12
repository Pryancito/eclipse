use super::*;

/// The core tests' `X86LowestNonCanonicalAddr` is `bit_ceil(base + len)`
/// of the root VMAR, and they expect the address just below it to be a
/// legal instruction pointer. A window whose end is not a power of two
/// must not refuse that address.
#[test]
fn the_user_limit_is_the_power_of_two_at_or_past_the_root_vmar_end() {
    let root = VmAddressRegion::new_root();
    let end = root.end_addr();
    let limit = root.user_limit();
    assert!(limit.is_power_of_two());
    assert!(limit >= end);
    assert!(limit / 2 < end);
}
