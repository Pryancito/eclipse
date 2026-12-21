//! What is proved to be inside the claimed BAR before it is read or
//! written: see [`inside`], [`Xhci::new`] and the extended capability
//! walk.

use super::tests::fake;
use super::*;

#[test]
fn nothing_is_inside_a_window_it_runs_past() {
    assert!(inside(0, 4, 4));
    assert!(inside(0, 0, 0));
    assert!(!inside(1, 4, 4));
    assert!(inside(0x1c, 4, 0x20));
    assert!(!inside(0x1d, 4, 0x20));
    // No wrap: an offset the controller named as rubbish is not read.
    assert!(!inside(usize::MAX, 4, 0x20));
    assert!(!inside(usize::MAX - 2, 4, usize::MAX));
    assert!(!inside(0x20, 4, 0));
}

#[test]
fn each_extended_capability_says_how_much_of_it_is_read() {
    // USB Legacy Support: USBLEGSUP and USBLEGCTLSTS at +4.
    assert_eq!(cap_bytes(CAP_LEGACY), 8);
    // Supported Protocol: its third word at +8, for the port range.
    assert_eq!(cap_bytes(CAP_PROTOCOL), 12);
    // Every other kind: its header and nothing else.
    for id in [0, 3, 4, 5, 6, 7, 0xff] {
        assert_eq!(cap_bytes(id), 4, "{id}");
    }
}

#[test]
fn an_extended_capability_chain_only_ever_runs_forward() {
    // `next` in dwords from the capability itself.
    assert_eq!(next_cap(0x500, 2 << 8 | CAP_PROTOCOL), Some(0x508));
    // Zero ends it, and so there is no offset that goes back to one
    // already read: no chain can loop.
    assert_eq!(next_cap(0x500, CAP_PROTOCOL), None);
    for next in 1..=0xffu32 {
        let at = next_cap(0x500, next << 8).expect("forward");
        assert!(at > 0x500, "next {next} took the walk to {at:#x}");
    }
    // An offset that would wrap is no offset.
    assert_eq!(next_cap(usize::MAX - 3, 0xff << 8), None);
}

/// A BAR of `size` bytes whose capability registers read `caplength`,
/// `hcsparams1`, `hccparams1`, `dboff` and `rtsoff`, with `words` written
/// at the dword offsets they name: what `Xhci::new` makes of it.
fn bar(
    size: usize,
    caplength: u8,
    hcsparams1: u32,
    hccparams1: u32,
    dboff: u32,
    rtsoff: u32,
    words: &[(usize, u32)],
) -> Result<(), String> {
    // Always a whole page of memory behind it, however little of the BAR
    // the test says was claimed: a test that reads outside `size` reads
    // memory it owns and fails on what it read, not with a fault.
    let mut regs = vec![0u32; 0x4000 / 4];
    regs[CAPLENGTH / 4] = caplength as u32;
    regs[HCSPARAMS1 / 4] = hcsparams1;
    regs[HCCPARAMS1 / 4] = hccparams1;
    regs[DBOFF / 4] = dboff;
    regs[RTSOFF / 4] = rtsoff;
    for &(at, w) in words {
        regs[at / 4] = w;
    }
    let mut dma = vec![0u64; (256 * 1024 + 4096) / 8];
    let base = dma.as_mut_ptr().cast::<u8>();
    // SAFETY: inside `dma`, which has a page more than it hands out.
    let ptr = unsafe { base.add(base.align_offset(4096)) };
    let fake_dma = Dma {
        ptr,
        len: 256 * 1024,
        daddr: ptr as u64,
        window: None,
        pmt: 0,
        also: Vec::new(),
        caches: None,
    };
    // SAFETY: `regs` is `size` bytes of memory the test owns and keeps
    // for the whole call, and `fake_dma` names memory it owns too. The
    // controller of memory answers nothing, so `new` fails at the first
    // wait; what these tests read is the error before that.
    let made = unsafe { Xhci::new(regs.as_mut_ptr().cast(), size, &fake_dma, false) };
    let answer = made.map(|_| ());
    drop(regs);
    drop(dma);
    answer
}

/// A BAR big enough for everything, which gets past every window check.
fn whole_bar(size: usize) -> Result<(), String> {
    bar(size, 0x20, 2 << 24 | 8, 0, 0x800, 0x1000, &[])
}

#[test]
fn a_bar_too_small_for_the_capability_registers_is_refused() {
    for size in [0, 4, 0x10, 0x1b] {
        let why = whole_bar(size).unwrap_err();
        assert!(why.contains("the capability registers"), "{size:#x}: {why}");
        assert!(why.contains("the BAR"), "{why}");
    }
    // 0x1c is RTSOFF's last byte: enough.
    assert!(!whole_bar(0x1c)
        .unwrap_err()
        .contains("the capability registers"));
}

#[test]
fn a_caplength_that_puts_the_operational_registers_outside_is_refused() {
    // CAPLENGTH 0xff with two ports wants 0xff + 0x400 + 0x20.
    let why = bar(0x400, 0xff, 2 << 24 | 8, 0, 0x100, 0x200, &[]).unwrap_err();
    assert!(why.contains("the operational registers"), "{why}");
}

#[test]
fn the_port_registers_are_counted_in_before_portsc_is_read() {
    // 32 ports: PORTSC through 0x400 + 0x200. A window that holds the
    // operational registers but not the ports is refused, which is what
    // keeps `portsc(32)` from reading past the end.
    let ports = |size| bar(size, 0x20, 32 << 24 | 8, 0, 0x4000, 0x8000, &[]);
    let why = ports(0x20 + 0x400 + 0x1f0).unwrap_err();
    assert!(why.contains("the operational registers"), "{why}");
    assert!(!ports(0x20 + 0x400 + 0x200)
        .unwrap_err()
        .contains("the operational registers"));
}

#[test]
fn a_dboff_or_an_rtsoff_outside_the_bar_is_refused() {
    let big = 0x3000;
    let why = bar(big, 0x20, 2 << 24 | 8, 0, 0x2ffc, 0x1000, &[]).unwrap_err();
    assert!(why.contains("the doorbells"), "{why}");
    let why = bar(big, 0x20, 2 << 24 | 8, 0, 0x800, 0x2ff0, &[]).unwrap_err();
    assert!(why.contains("the runtime registers"), "{why}");
    // RTSOFF keeps its reserved low five bits off before it is measured,
    // as the controller writes it: 0x1fff names 0x1fe0.
    let why = bar(0x2000, 0x20, 2 << 24 | 8, 0, 0x800, 0x1fff, &[]).unwrap_err();
    assert!(why.contains("the runtime registers"), "{why}");
    assert!(why.contains("at 0x1fe0"), "{why}");
}

#[test]
fn an_extended_capability_past_the_bar_stops_the_chain_instead_of_being_read() {
    // HCCPARAMS1's high half is the first capability, in dwords: 0x2000.
    let at = 0x2000;
    let hcc1 = (at as u32 / 4) << 16;
    // A Supported Protocol whose third word is the last dword of a BAR
    // that ends at `at + 8`: it wants 12 bytes and is not read at all.
    let why = bar(
        at + 8,
        0x20,
        2 << 24 | 8,
        hcc1,
        0x800,
        0x1000,
        &[(at, CAP_PROTOCOL), (at + 8, 3 << 24 | 1 << 8 | 2)],
    )
    .unwrap_err();
    // It got past the chain and died where a controller of memory always
    // does, waiting for the controller to halt.
    assert!(why.contains("never halted"), "{why}");
}

#[test]
fn a_supported_protocol_inside_the_bar_marks_its_usb3_ports() {
    let at = 0x2000;
    let hcc1 = (at as u32 / 4) << 16;
    let walked = bar(
        0x3000,
        0x20,
        4 << 24 | 8,
        hcc1,
        0x800,
        0x1000,
        // Major version 3, ports 3 and 4.
        &[(at, CAP_PROTOCOL), (at + 8, 2 << 8 | 3)],
    );
    // It still cannot start a controller of memory, but the walk ran: the
    // error is the halt, not the window.
    let why = walked.unwrap_err();
    assert!(why.contains("never halted"), "{why}");
}

#[test]
fn a_slot_this_driver_keeps_no_room_for_is_refused() {
    // The slot indexes the DCBAA and the doorbells, both of MAX_SLOTS
    // entries: one out of range would write past them.
    for slot in [0u8, MAX_SLOTS as u8 + 1, 64, 255] {
        let mut f = fake(64 * 1024);
        let at = f.next_command();
        f.answer(at, CC_SUCCESS, slot);
        let why =
            f.x.add_device(1, "1".into(), 0, 0, None, 0, SPEED_FULL)
                .unwrap_err();
        assert!(why.contains(&format!("slot {slot}")), "{slot}: {why}");
        assert!(why.contains("room for"), "{why}");
    }
    // One inside it gets past, and dies further on with no controller to
    // answer the Address Device.
    let mut f = fake(64 * 1024);
    let at = f.next_command();
    f.answer(at, CC_SUCCESS, MAX_SLOTS as u8);
    let why =
        f.x.add_device(1, "1".into(), 0, 0, None, 0, SPEED_FULL)
            .unwrap_err();
    assert!(!why.contains("room for"), "{why}");
}

#[test]
fn the_hub_walk_without_the_lock_asks_the_same_hub_for_the_same_ports() {
    // The driver no longer calls `hub_changed`, which holds the controller
    // through the whole walk: it asks the hub how many ports it has, works
    // out which of them changed, and takes the controller for one port at
    // a time. `hub_changed` worked the same two things out from the same
    // hub, so what must hold is that `hub_ports` answers exactly the count
    // it read, for every hub and for one that is not there.
    for ports in [0u8, 1, 4, 8, ROUTE_PORTS] {
        let mut f = fake(256 * 1024);
        f.device(2);
        let h = f.hub(2, ports);
        assert_eq!(f.x.hub_ports(h), ports);
        assert_eq!(f.x.hub_ports(h + 1), 0, "a hub that is not there");
    }
    // And the ports walked are the ones the hub named, in the order it
    // named them, with bit 0 (the hub itself) never among them.
    for bitmap in [
        vec![0b0000_0110],
        vec![0b0000_0001],
        vec![0b1010_1011],
        vec![0xff],
        vec![0, 0b0000_0011],
        vec![0xff, 0xff],
        vec![],
    ] {
        for ports in [0u8, 1, 4, 8, ROUTE_PORTS] {
            let walked = changed_ports(&bitmap, ports);
            assert!(!walked.contains(&0), "{bitmap:?}: bit 0 is the hub");
            assert!(walked.iter().all(|&p| p >= 1 && p <= ports));
            assert!(
                walked.windows(2).all(|w| w[0] < w[1]),
                "{bitmap:?}: in the order the hub named them"
            );
        }
    }
}

#[test]
fn a_hub_that_is_not_there_has_no_own_changes_to_clear() {
    let mut f = fake(256 * 1024);
    f.device(2);
    let h = f.hub(2, 4);
    let at = f.next_command();
    // One that was never there, and one whose device is gone.
    assert_eq!(f.x.hub_own_look(h + 1), Ok(()));
    f.x.hubs[h] = None;
    assert_eq!(f.x.hub_own_look(h), Ok(()));
    assert_eq!(f.next_command(), at, "no request went out");
}
