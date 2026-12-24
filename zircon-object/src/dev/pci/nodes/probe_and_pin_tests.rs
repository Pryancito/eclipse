//! Two places where a device's own numbering is checked against what it
//! has: which BAR registers a 64-bit window may use, and which interrupt
//! pins a function may claim. Both are answered before anything is read
//! off the chip, and both had a test that stopped one step short of the
//! line -- the BAR walk was only ever given windows well inside the six
//! registers, and the pin walk only ever a pin of 1.

use super::super::harness::ConfigSpace;
use super::*;

/// A function with nothing but a configuration space behind it, plugged
/// in: the same device `allocation_tests` uses, six BARs and all.
fn a_device(cfg: Arc<PciConfig>) -> Arc<PcieDevice> {
    let dev = Arc::new(PcieDevice {
        bus_id: 0,
        dev_id: 2,
        func_id: 0,
        bar_count: 6,
        cfg: Some(cfg),
        _cfg_phys: 0,
        dev_lock: Mutex::default(),
        command_lock: Mutex::default(),
        vendor_id: 0x8086,
        device_id: 0x10d3,
        class_id: 0x02,
        subclass_id: 0x00,
        prog_if: 0x00,
        rev_id: 0x00,
        inner: Default::default(),
    });
    dev.inner.lock().plugged_in = true;
    dev
}

const BAR0: usize = 0x10;

/// A 64-bit window is two registers: the one that names it and the one
/// above it. The highest it can sit is the last PAIR -- there it fits
/// exactly, and the walk must end rather than ask for a seventh register
/// -- and one slot higher there is no register for its high half at all.
#[test]
fn a_64_bit_bar_fits_in_the_last_pair_of_registers_and_not_in_the_last_one() {
    let mut space = ConfigSpace::new();
    space.poke32(BAR0 + 4 * 4, PCI_BAR_MMIO_TYPE_64BIT);
    let dev = a_device(space.config());
    assert_eq!(dev.init_probe_bars(), Ok(()));
    let bar4 = dev.get_bar(4).unwrap();
    assert!(bar4.is_64bit && bar4.is_mmio);
    assert_eq!(
        dev.get_bar(5).map(|b| b.size),
        Some(0),
        "the high half of a 64-bit window is not a window of its own"
    );
    assert!(dev.get_bar(6).is_none());

    // The same window one register higher: refused, and nothing of it
    // recorded -- not even the half that does have a register.
    let mut space = ConfigSpace::new();
    space.poke32(BAR0 + 5 * 4, PCI_BAR_MMIO_TYPE_64BIT);
    let dev = a_device(space.config());
    assert_eq!(dev.init_probe_bars(), Err(ZxError::BAD_STATE));
    assert_eq!(
        dev.get_bar(5).map(|b| b.size),
        Some(0),
        "a window the walk refused was probed and recorded anyway"
    );
}

/// `INTA#` to `INTD#` are the four pins a function can have, numbered
/// from one. Pin four is a pin; pin zero means the function reports no
/// interrupt at all and five is nothing, and both have to be refused
/// BEFORE the one is taken off the number -- which is a subtraction that
/// would otherwise go round the houses.
#[test]
fn only_the_four_interrupt_pins_a_function_can_have_map_to_an_irq() {
    let mut space = ConfigSpace::new();
    let dev = a_device(space.config());
    let bus = PCIeBusDriver::new();
    let root = PciRoot::new(0, PciIrqSwizzleLut::zeroed(), &bus);
    let up: Arc<dyn IPciNode> = root.clone();
    dev.set_upstream(Arc::downgrade(&up));
    let up = Arc::downgrade(&up);
    let pin = |n: u8| dev.map_pin_to_irq_locked(&up, n);

    assert!(pin(4).is_ok(), "INTD# is a pin a function may have");
    assert_eq!(pin(1).is_ok(), pin(4).is_ok());
    assert_eq!(pin(0), Err(ZxError::BAD_STATE), "no pin at all");
    assert_eq!(pin(5), Err(ZxError::BAD_STATE), "there is no fifth pin");
}

/// A bus has room for eight functions on each of its thirty-two device
/// slots and not one more: the index of a function is asked for by
/// number, and a number past the end has an answer (nothing is there)
/// rather than a read past the end of the array that holds them.
#[test]
fn a_function_number_past_the_end_of_the_bus_holds_nothing() {
    let bus = PCIeBusDriver::new();
    let root = PciRoot::new(0, PciIrqSwizzleLut::zeroed(), &bus);
    let up = &root.base_upstream;
    assert!(up.get_downstream(PCI_MAX_FUNCTIONS_PER_BUS - 1).is_none());
    assert!(up.get_downstream(PCI_MAX_FUNCTIONS_PER_BUS).is_none());
    assert!(up.get_downstream(usize::MAX).is_none());
}

/// An empty slot answers every configuration read with ones, so a vendor
/// id of all ones means there is nothing there -- and nothing there is
/// not a device with a header type of `0x7f`.
#[test]
fn a_slot_that_answers_with_all_ones_holds_no_device() {
    let bus = PCIeBusDriver::new();
    let root = PciRoot::new(0, PciIrqSwizzleLut::zeroed(), &bus);
    let mut space = ConfigSpace::new();
    space.poke32(PciReg16::VendorId as usize, 0xffff_ffff);
    space.poke32(PciReg8::HeaderType as usize & !3, 0xffff_ffff);
    let cfg = space.config();
    assert!(root
        .base_upstream
        .scan_device(&cfg, 2, 0, None, &bus)
        .is_none());

    // And it is the vendor id that says so, not the rest: a slot whose
    // other registers read as an ordinary single-function device is
    // still empty while that one is all ones.
    let mut space = ConfigSpace::new();
    space.poke32(PciReg16::VendorId as usize, 0x10d3_ffff);
    let cfg = space.config();
    assert!(root
        .base_upstream
        .scan_device(&cfg, 3, 0, None, &bus)
        .is_none());
}
