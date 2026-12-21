use super::reset::*;
use super::{STS_HALTED, USBSTS};

#[test]
fn a_controller_that_kept_the_firmwares_state_did_not_reset() {
    let _ = USBSTS;
    // What a reset leaves: no slots enabled, no device context base, and
    // halted (xHCI 1.2 §5.4.1, the default of every operational register).
    assert!(reset_left_defaults(0, 0, STS_HALTED));
    // A slot count is the firmware's: the reset was discarded.
    assert!(!reset_left_defaults(32, 0, STS_HALTED));
    // So is a device context base. Its low six bits are reserved and are
    // not part of the address, so they say nothing either way.
    assert!(!reset_left_defaults(0, 0x3fe0_0000, STS_HALTED));
    assert!(reset_left_defaults(0, 0x3f, STS_HALTED));
    // And a controller still running did not reset, whatever it reads.
    assert!(!reset_left_defaults(0, 0, 0));
}
