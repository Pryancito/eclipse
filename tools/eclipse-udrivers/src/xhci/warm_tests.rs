//! The Warm Port Reset of a USB 3 root port: see [`super::warm`].

use super::tests::{fake, FAKE_OP};
use super::warm::{after_warm, dead, link_state, warm_reset_needed, PORT_CAS, WARM_TRIES};
use super::*;

/// A USB 3 port with power whose link gave up training.
const INACTIVE: u32 = PORT_CCS | PORT_PP | 6 << 5;

/// Set the fake's one port up as a USB 3 port reading `sc`, with `tries`
/// warm resets already spent on it.
fn port(f: &mut super::tests::Fake, sc: u32, tries: u8) {
    f.x.ports = 1;
    f.x.usb3 = vec![false, true];
    f.x.warm = vec![0, tries];
    f.x.regs.w32(FAKE_OP + PORTSC, sc);
}

#[test]
fn a_links_state_is_the_four_bits_above_the_enable() {
    for pls in 0..16 {
        assert_eq!(link_state(PORT_CCS | PORT_PED | pls << 5), pls);
    }
    // Nothing above them reaches it: the speed sits right on top.
    assert_eq!(link_state(0xf << 10), 0);
}

#[test]
fn only_a_usb_three_port_with_power_is_ever_warm_reset() {
    // The very same PORTSC on a USB 2 port asks for nothing: a USB 2 port
    // has no warm reset at all.
    assert_eq!(warm_reset_needed(INACTIVE, false), None);
    assert!(warm_reset_needed(INACTIVE, true).is_some());
    // And a port with no power cannot be reset, so it is not asked to be.
    assert_eq!(warm_reset_needed(INACTIVE & !PORT_PP, true), None);
    // Which port is which comes from the controller's Supported Protocol
    // capability, read once at the start: the same PORTSC on the same
    // port is a dead link or nothing at all by that alone.
    let mut f = fake(4096);
    port(&mut f, INACTIVE, 0);
    assert!(f.x.port_dead(1));
    f.x.usb3 = vec![false, false];
    assert!(!f.x.port_dead(1), "a USB 2 port, whatever its PORTSC reads");
    assert_eq!(f.x.warm_reset(1), Ok(false));
    assert_eq!(f.x.regs.r32(FAKE_OP + PORTSC), INACTIVE, "untouched");
}

#[test]
fn a_link_that_gave_up_training_asks_for_a_warm_reset_and_a_live_one_does_not() {
    assert!(dead(INACTIVE, true), "Inactive");
    // U0, U1, U2, U3, RxDetect, Polling, Recovery, Resume: all of them
    // either work or are on their way to working.
    for pls in [0, 1, 2, 3, 5, 7, 8, 15] {
        let sc = PORT_CCS | PORT_PED | PORT_PP | pls << 5;
        assert!(!dead(sc, true), "link {pls} asks for nothing");
    }
}

#[test]
fn a_cold_attach_asks_for_a_warm_reset_though_its_port_reads_empty() {
    // The state a cold boot with the cable already in leaves: CAS is set,
    // the link is only looking (RxDetect), and CCS reads NO DEVICE. This
    // is the case that no connection change will ever come for, so a
    // decision that waited on CCS or CSC would leave it dead for good.
    let sc = PORT_PP | PORT_CAS | 5 << 5;
    assert_eq!(sc & PORT_CCS, 0, "the port reads empty");
    assert!(dead(sc, true));
    assert!(warm_reset_needed(sc, true).is_some_and(|why| why.contains("cold attach")));
}

#[test]
fn a_dead_link_is_let_go_of_and_taken_again_whatever_else_the_port_reads() {
    use PortAction::*;
    // A device driven on a link that dies: no connection change comes, so
    // without this it sat there with a node that never reported again.
    assert_eq!(port_action(true, true, false, true), Reattach);
    // A cold attach: no device read, nothing driven, no change.
    assert_eq!(port_action(false, false, false, true), Attach);
    assert_eq!(port_action(true, false, false, true), Attach);
    // Unplugged and dead at once: it is let go of either way.
    assert_eq!(port_action(false, true, false, true), Reattach);
    // And a live port is decided exactly as it was before.
    assert_eq!(port_action(true, true, false, false), Nothing);
    assert_eq!(port_action(true, false, false, false), Nothing);
    assert_eq!(port_action(false, true, false, false), Detach);
}

#[test]
fn a_port_whose_warm_resets_are_spent_is_left_alone() {
    let mut f = fake(4096);
    port(&mut f, INACTIVE, WARM_TRIES);
    assert_eq!(f.x.warm_reset(1), Ok(false), "no reset is asked for");
    assert_eq!(
        f.x.regs.r32(FAKE_OP + PORTSC),
        INACTIVE,
        "and nothing at all is written to the port"
    );
    assert_eq!(f.x.warm[1], WARM_TRIES, "the count stands");
}

#[test]
fn a_port_just_warm_reset_has_what_the_reset_raised_acknowledged() {
    // The reset raises both its own change and the link's, and the one
    // that says it is over is among them: left standing, the next look at
    // that port reads a reset nobody asked for as having just finished.
    let back = PORT_CCS | PORT_PED | PORT_PP | PORT_PRC | 1 << 19 | PORT_CSC;
    let (ack, said) = after_warm(back);
    assert_eq!(ack, PORT_PRC | 1 << 19 | PORT_CSC);
    assert_eq!(ack & !PORT_CHANGES, 0, "and nothing else is written");
    assert_eq!(said, "its link is back up");
    // A link that is still Inactive says what its PORTSC reads, which is
    // the only thing there is to go on afterwards.
    let (ack, said) = after_warm(INACTIVE | PORT_PRC);
    assert_eq!(ack, PORT_PRC);
    assert!(said.contains("link 6"), "{said}");
    // And one that came up with nothing on it is neither.
    let (_, said) = after_warm(PORT_PP | PORT_PRC | 5 << 5);
    assert!(said.contains("nothing is on it"), "{said}");
}

#[test]
fn a_port_that_is_healthy_again_forgets_what_the_last_device_cost() {
    let mut f = fake(4096);
    // A device plugged in where the last one's link would not train: it
    // gets its own tries, or one bad cable would leave the socket dead
    // until the driver was restarted.
    port(&mut f, PORT_CCS | PORT_PED | PORT_PP, WARM_TRIES);
    assert_eq!(f.x.warm_reset(1), Ok(false));
    assert_eq!(f.x.warm[1], 0, "the count starts over");
}

#[test]
fn an_inactive_link_is_warm_reset_when_the_port_is_taken_and_the_try_is_counted() {
    let mut f = fake(4096);
    port(&mut f, INACTIVE, 0);
    // Through `attach`, because that is the only thing that resets a root
    // port: a USB 3 port is otherwise never reset at all, so the warm
    // reset not being asked for there is the whole bug. Nothing answers
    // the reset here, so the wait runs out; what matters is that the
    // reset was asked for at all, and counted.
    let e = f.x.attach(1).expect_err("nothing answered it");
    assert!(e.contains("warm reset the port"), "{e}");
    let wrote = f.x.regs.r32(FAKE_OP + PORTSC);
    assert_eq!(wrote & 1 << 31, 1 << 31, "the warm reset bit is written");
    assert_eq!(wrote & PORT_CHANGES, 0, "no change bit is written back");
    assert_eq!(f.x.warm[1], 1, "and the try is counted");
}

#[test]
fn a_port_with_a_dead_link_has_nothing_taken_on_it() {
    let mut f = fake(4096);
    // Its tries are spent, so the link stays Inactive: nothing can be
    // driven there, and saying so costs one read of PORTSC. Without that,
    // every change of the port spent a second waiting for an enable that
    // a dead link never gives, with every other device on the controller
    // waiting behind it.
    port(&mut f, INACTIVE, WARM_TRIES);
    assert_eq!(f.x.attach(1), Ok(Vec::new()));
    assert_eq!(
        f.x.regs.r32(FAKE_OP + PORTSC),
        INACTIVE,
        "the port is not reset, so it raises no change and goes quiet"
    );
}

#[test]
fn a_superspeed_hubs_port_with_a_dead_link_is_given_the_warm_reset() {
    use super::warm::{hub_link_state, hub_port_reset_feature, hub_reset_over, HUB_PORT_BH_RESET};
    // A SuperSpeed hub's port, a device on it, its link Inactive: the hot
    // reset is the one a port in that state refuses, so it is the warm one
    // it is given. Without this the device behind the hub was in exactly
    // the state a root port's was, and four tries later left alone.
    let inactive = 1 | 6 << 5;
    assert_eq!(hub_link_state(inactive), 6);
    // 28 is the feature selector USB 3.2 gives PORT_BH_PORT_RESET, and it
    // has to be a different one from the hot reset's 4 or the hub does the
    // same thing it always did.
    assert_eq!(HUB_PORT_BH_RESET, 28);
    assert_ne!(HUB_PORT_BH_RESET, super::HUB_PORT_RESET);
    assert_eq!(hub_port_reset_feature(inactive, true), HUB_PORT_BH_RESET);
    // The same bits on a USB 2 hub are the port's speed and its power, so
    // they are not read as a link state at all.
    assert_eq!(
        hub_port_reset_feature(inactive, false),
        super::HUB_PORT_RESET
    );
    // And a SuperSpeed port whose link is anywhere else takes the hot one.
    for pls in [0, 1, 2, 3, 5, 7, 8, 15] {
        let status = 1 | pls << 5;
        assert_eq!(
            hub_port_reset_feature(status, true),
            super::HUB_PORT_RESET,
            "link {pls}"
        );
    }
    // A hot reset is over on C_PORT_RESET; a warm one on either, because a
    // hub may raise C_BH_PORT_RESET alone and then nothing would ever say
    // the reset had finished.
    assert!(hub_reset_over(1 << 4, false));
    assert!(!hub_reset_over(1 << 5, false), "not a hot reset's change");
    assert!(hub_reset_over(1 << 5, true));
    assert!(hub_reset_over(1 << 4, true));
    assert!(!hub_reset_over(1, true), "a connection change is neither");
}
