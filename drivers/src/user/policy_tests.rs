//! Which device userspace gets to claim, and the bounds a claim's driver
//! may reach through: the decision tables of [`super`], each pinned to the
//! numbers and the bytes themselves rather than to the constants the
//! production code reads them from.

use super::*;

/// Configuration space is 256 bytes, reached 1, 2 or 4 bytes at a time and
/// never across the alignment of the access: what a driver in a process
/// asks for comes straight from a syscall, so every bound here is a bound
/// against the process, not a sanity check.
#[test]
fn the_configuration_space_takes_only_aligned_accesses_in_its_first_256_bytes() {
    for (offset, width) in [
        (0, 1),
        (0, 2),
        (0, 4),
        (1, 1),
        (2, 2),
        (0x3c, 4),
        (252, 4),
        (254, 2),
        (255, 1),
    ] {
        assert!(
            in_space(offset, width),
            "{:#x}/{} is an access",
            offset,
            width
        );
    }
    for (offset, width) in [
        // Widths no bus answers.
        (0, 0),
        (0, 3),
        (0, 8),
        (0, 16),
        // Across the access's own alignment.
        (1, 2),
        (2, 4),
        (3, 4),
        (1, 4),
        (253, 4),
        (255, 2),
        // Past the 256 bytes, by one byte and by more.
        (256, 1),
        (256, 4),
        (300, 4),
        (0x1000, 4),
    ] {
        assert!(
            !in_space(offset, width),
            "{:#x}/{} is not one",
            offset,
            width
        );
    }
    // An offset so large that the end of the access wraps round: the
    // addition must not be what decides, or `usize::MAX` reads as an
    // offset inside the first 256 bytes (and panics a kernel built with
    // overflow checks on).
    assert!(!in_space(usize::MAX, 1), "usize::MAX is not in the space");
    assert!(
        !in_space(usize::MAX - 3, 4),
        "an aligned offset at the end of memory is not in the space either"
    );
}

/// The guards of the three configuration-space calls, which answer before
/// anything reaches the bus: an offset outside the space, a device or a
/// function number no bus has, and a register only the kernel writes.
#[test]
fn a_driver_is_refused_before_a_bad_configuration_access_reaches_the_bus() {
    let place = PciPlace {
        bus: 0,
        device: 2,
        function: 0,
        ..PciPlace::default()
    };
    // Reads: refused for want of a legal offset, so no bus is touched.
    assert_eq!(place.config_read(0x100, 4), None);
    assert_eq!(place.config_read(1, 2), None);
    assert_eq!(place.config_read(usize::MAX, 1), None);
    // Reads of another function: 32 devices to a bus, 8 functions to a
    // device, and the offset is checked as well.
    assert_eq!(PciPlace::config_read_at((0, 32, 0), 0x40, 4), None);
    assert_eq!(PciPlace::config_read_at((0, 0, 8), 0x40, 4), None);
    assert_eq!(PciPlace::config_read_at((0, 255, 255), 0x40, 4), None);
    assert_eq!(PciPlace::config_read_at((0, 31, 7), 0x100, 4), None);
    // Writes: the BARs and the identity are the kernel's, and an offset
    // outside the space is nobody's.
    assert_eq!(place.config_write(0x10, 4, 0), Err(ConfigRefused::Kernel));
    assert_eq!(place.config_write(0x00, 4, 0), Err(ConfigRefused::Kernel));
    assert_eq!(place.config_write(0x30, 4, 0), Err(ConfigRefused::Kernel));
    assert_eq!(place.config_write(0x41, 2, 0), Err(ConfigRefused::Range));
    assert_eq!(place.config_write(0x100, 4, 0), Err(ConfigRefused::Range));
    assert_eq!(
        place.config_write(usize::MAX, 1, 0),
        Err(ConfigRefused::Range)
    );
    // A bridge is named by the same two numbers.
    assert_eq!(
        place.bridge_control_write((0, 32, 0), 0),
        Err(ConfigRefused::Range)
    );
    assert_eq!(
        place.bridge_control_write((0, 0, 8), 0),
        Err(ConfigRefused::Range)
    );
}

/// The boot framebuffer is the GPU's only when it lies inside one of its
/// memory BARs: the first byte of a BAR and its last are in, the byte
/// after it is not, and a BAR of no length holds nothing -- a GPU with an
/// empty BAR at 0 would otherwise claim a framebuffer at 0.
#[test]
fn the_boot_framebuffer_lies_inside_a_bar_from_its_first_byte_to_its_last() {
    let gpu = PciPlace {
        bars: [
            (0x8000_0000, 0x0100_0000),
            (0, 0),
            (0xc000_0000, 0x0400_0000),
            (0, 0),
            (0, 0),
            (0, 0),
        ],
        ..PciPlace::default()
    };
    for fb in [
        0x8000_0000,
        0x8000_0004,
        0x80ff_ffff,
        0xc000_0000,
        0xc3ff_ffff,
    ] {
        assert!(bars_hold(Some(&gpu), Some(fb)), "{:#x} is in a BAR", fb);
    }
    for fb in [
        0,
        0x7fff_ffff,
        0x8100_0000,
        0xbfff_ffff,
        0xc400_0000,
        usize::MAX,
    ] {
        assert!(!bars_hold(Some(&gpu), Some(fb)), "{:#x} is in none", fb);
    }
    // Nothing known of either side holds nothing.
    assert!(!bars_hold(Some(&gpu), None));
    assert!(!bars_hold(None, Some(0x8000_0000)));
    assert!(!bars_hold(None, None));
    // A BAR whose length runs off the end of memory does not overflow the
    // bound: the addition saturates, and the last byte it answers for is
    // the one the saturation leaves.
    let end = PciPlace {
        bars: [
            (usize::MAX - 0xfff, 0x1000),
            (0, 0),
            (0, 0),
            (0, 0),
            (0, 0),
            (0, 0),
        ],
        ..PciPlace::default()
    };
    assert!(bars_hold(Some(&end), Some(usize::MAX - 0xfff)));
    assert!(bars_hold(Some(&end), Some(usize::MAX - 1)));
    assert!(!bars_hold(Some(&end), Some(usize::MAX - 0x1000)));
}

/// `CC.SHN` is two bits at 14: a normal shutdown sets exactly one of them
/// and leaves every other bit of the register as the driver had it.
#[test]
fn a_normal_shutdown_sets_the_two_bits_of_cc_shn_and_no_other() {
    // A running controller (`CC.EN`, 4 KiB pages, round robin): only
    // `CC.SHN` changes.
    assert_eq!(nvme_cc_shutdown(0x0046_0001), 0x0046_4001);
    // An abrupt shutdown already asked for becomes a normal one.
    assert_eq!(nvme_cc_shutdown(0x0000_c001), 0x0000_4001);
    assert_eq!(nvme_cc_shutdown(0x0000_8000), 0x0000_4000);
    assert_eq!(nvme_cc_shutdown(0), 0x0000_4000);
    // Nothing but those two bits is touched.
    assert_eq!(nvme_cc_shutdown(u32::MAX), 0xffff_7fff);
}

/// A boot that names a device of a kind means that one: every other device
/// of the kind stays the kernel's, and a kind the boot never named is
/// still left whole.
#[test]
fn a_boot_that_names_a_kind_asks_for_that_device_and_leaves_no_other() {
    assert!(kind_unasked(None, HDA));
    assert!(kind_unasked(Some(""), HDA));
    assert!(kind_unasked(Some("virtio-blk@0"), HDA));
    assert!(kind_unasked(Some("nonsense@0"), HDA));
    assert!(kind_unasked(Some("hda"), HDA), "no index names no device");
    assert!(!kind_unasked(Some("hda@0"), HDA));
    assert!(!kind_unasked(Some("hda@2"), HDA), "any index, not only #0");
    assert!(!kind_unasked(Some("xhci@0,hda@1"), HDA));
    // One kind named says nothing of another.
    assert!(kind_unasked(Some("hda@2"), XHCI));
    assert!(!kind_unasked(Some("xhci@0,hda@1"), XHCI));
    assert!(kind_unasked(Some("hda@0"), VIRTIO_INPUT));
}

/// The root's own kind of controller is the kernel's, and only that kind:
/// a root on an NVMe leaves the SATA and the USB controllers to userspace,
/// and `rootdriver=user` leaves every one of them.
///
/// This test owns `ROOT_ON_NVME`, `ROOT_ON_AHCI` and `ROOT_ON_XHCI`: no
/// other test reads or sets them, and they are set once per boot, so the
/// order inside this one body is the whole order they ever see.
#[test]
fn the_kernel_keeps_the_controllers_of_the_roots_kind_and_no_other_kind() {
    let _g = crate::test_globals::LOCK.lock();
    let kept = || {
        (
            kernel_keeps_for_root(NVME),
            kernel_keeps_for_root(AHCI),
            kernel_keeps_for_root(XHCI),
        )
    };
    // A kind that is no controller of a root is never kept for one.
    assert!(!kernel_keeps_for_root(VIRTIO_BLK));
    assert!(!kernel_keeps_for_root(E1000E));
    // A root on a virtio disk names no controller to keep.
    keep_root_controllers(Some("/dev/vda2"), None);
    assert_eq!(kept(), (false, false, false));
    // `rootdriver=user` keeps nothing, whatever the root is on.
    keep_root_controllers(Some("/dev/nvme0n1p2"), Some("user"));
    keep_root_controllers(Some("/dev/sda1"), Some(" user "));
    assert_eq!(kept(), (false, false, false));
    // A root on an NVMe: that kind alone.
    keep_root_controllers(Some("/dev/nvme0n1p2"), None);
    assert_eq!(kept(), (true, false, false));
    // A root on an `sd` disk may be SATA or USB, so both kinds.
    keep_root_controllers(Some("/dev/sda1"), Some("kernel"));
    assert_eq!(kept(), (true, true, true));
}

/// The boot that leaves the first e1000e to the stack process leaves the
/// first PCnet with it, and whichever of the two the kernel takes back it
/// takes back alone: a machine with both would otherwise lose the card the
/// stack was going to drive.
///
/// This test owns `E1000E_UNASKED` and `PCNET_UNASKED`, and leaves them as
/// it found them (both off, which is what a kernel built for a test has).
#[test]
fn the_first_pcnet_is_left_with_the_first_e1000e_and_taken_back_on_its_own() {
    let _g = crate::test_globals::LOCK.lock();
    keep_first_e1000e();
    keep_first_pcnet();
    assert_eq!(
        (first_e1000e_unasked(), first_pcnet_unasked()),
        (false, false)
    );
    // A boot that names no network card leaves both.
    leave_first_e1000e(Some("virtio-blk@1"));
    assert_eq!(
        (first_e1000e_unasked(), first_pcnet_unasked()),
        (true, true)
    );
    // The kernel taking the e1000e back leaves the PCnet left.
    keep_first_e1000e();
    assert_eq!(
        (first_e1000e_unasked(), first_pcnet_unasked()),
        (false, true)
    );
    keep_first_pcnet();
    assert_eq!(
        (first_e1000e_unasked(), first_pcnet_unasked()),
        (false, false)
    );
    // The other way round.
    leave_first_e1000e(None);
    keep_first_pcnet();
    assert_eq!(
        (first_e1000e_unasked(), first_pcnet_unasked()),
        (true, false)
    );
    keep_first_e1000e();
    // A boot that names a card of its own leaves neither: that card is
    // what it means.
    for spec in [
        "e1000e@1",
        "virtio-net@0",
        "pcnet@0",
        "virtio-blk@0,pcnet@1",
    ] {
        leave_first_e1000e(Some(spec));
        assert_eq!(
            (first_e1000e_unasked(), first_pcnet_unasked()),
            (false, false),
            "{spec}"
        );
    }
}
