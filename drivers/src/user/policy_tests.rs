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

/// A kind is matched whole. `virtio-blk`, `virtio-net`, `virtio-input`,
/// `virtio-console` and `virtio-gpu` all begin alike, so a parser that took
/// a prefix would hand `virtio@0` to the first of them -- the boot disk --
/// and the kernel would leave a disk it was never told to leave.
#[test]
fn a_kind_is_matched_whole_and_not_by_its_first_letters() {
    for spec in ["virtio@0", "virtio-@0", "v@0", "e1000@0", "xhc@0", "hd@0"] {
        assert_eq!(parse_spec(spec), None, "{spec} is not a kind");
    }
    // And the whole name still parses, including the ones that are a
    // prefix of no other.
    assert_eq!(parse_spec("virtio-blk@0"), Some((VIRTIO_BLK, 0)));
    assert_eq!(parse_spec("xhci@0"), Some((XHCI, 0)));
}

/// What stands in front of a PCI identity and what the four digits may be.
/// `u32::from_str_radix` takes a leading `+`, so the digits are checked for
/// being hex digits as well as for being four: without that, `+616` is a
/// device number, and the name no longer says what it names.
#[test]
fn a_pci_identity_carries_its_prefix_and_four_plain_hex_digits() {
    assert_eq!(
        parse_pci_spec("14c3-0616@0"),
        None,
        "the pci- prefix is part of the name"
    );
    assert_eq!(parse_pci_spec("xpci-14c3-0616@0"), None);
    for spec in [
        "pci-14c3-+616@0",
        "pci-+4c3-0616@0",
        "pci-14c3--616@0",
        "pci-14c3- 616@0",
    ] {
        assert_eq!(parse_pci_spec(spec), None, "{spec} is four hex digits");
    }
    assert_eq!(parse_pci_spec("pci-14c3-0616@0"), Some((0x14c3_0616, 0)));
}

/// The root device as the command line really hands it over: a value the
/// installer has not finished substituting is not a disk, a stray space
/// around it does not hide the disk, and a path that merely *contains* a
/// kind's name is not a disk of that kind -- `/dev/disk/by-id` is full of
/// names with `nvme` in the middle.
#[test]
fn the_roots_kind_is_read_off_the_device_node_and_nothing_else() {
    // Half-substituted: the installer writes the real partition over its
    // placeholder, and a value still carrying one names no device.
    assert!(root_kinds(Some("/dev/nvme0n1p__ECLIPSE_PARTNUM")).is_empty());
    assert!(root_kinds(Some("/dev/sda__ECLIPSE_PARTNUM")).is_empty());
    // A space around the value is the command line's, not the disk's. The
    // node need not be a path: `ROOT=nvme0n1p2` is as valid as `/dev/...`.
    assert_eq!(root_kinds(Some(" nvme0n1p2 ")), &[NVME]);
    assert_eq!(root_kinds(Some("\tsda1 ")), &[AHCI, XHCI]);
    assert_eq!(root_kinds(Some(" /dev/nvme0n1p2")), &[NVME]);
    // The kind is the start of the node's own name, not something found
    // anywhere in the path.
    assert!(root_kinds(Some("/dev/disk/by-id/wwn-nvme-0x1234")).is_empty());
    assert!(root_kinds(Some("/dev/mynvme0")).is_empty());
    assert!(root_kinds(Some("/nvme/dev/vda1")).is_empty());
}

/// `uconsole=kernel`, `uvgpu=kernel`, `umacb=kernel` and `uxhci=kernel`
/// keep a device with the kernel, and that is the whole of what those
/// options do -- each of these functions is one `if` over one flag, and
/// not one of them had a test. The flags are process-wide and one-way (a
/// boot sets them once, before the buses are probed), so each is put back
/// as it was found.
#[test]
fn a_device_the_boot_keeps_in_the_kernel_is_not_left_to_userspace() {
    let _g = crate::test_globals::LOCK.lock();
    let flags = [
        &CONSOLE_UNASKED,
        &GPU_UNASKED,
        &MACB_UNASKED,
        &GENET_UNASKED,
        &SUNXI_GMAC_UNASKED,
        &XHCI_UNASKED,
        &INPUT_UNASKED,
        &I8042_UNASKED,
    ];
    let before: Vec<bool> = flags.iter().map(|f| f.load(Ordering::Acquire)).collect();

    let cases: [(&str, &dyn Fn(bool), &core::sync::atomic::AtomicBool); 5] = [
        ("uconsole", &|u| leave_console(u), &CONSOLE_UNASKED),
        ("uvgpu", &|u| leave_virtio_gpu(u), &GPU_UNASKED),
        ("umacb", &|u| leave_macb(u), &MACB_UNASKED),
        ("ugenet", &|u| leave_genet(u), &GENET_UNASKED),
        ("ugmac", &|u| leave_sunxi_gmac(u), &SUNXI_GMAC_UNASKED),
    ];
    for (name, leave, flag) in cases {
        flag.store(false, Ordering::Release);
        leave(false);
        assert!(
            !flag.load(Ordering::Acquire),
            "{}=kernel left the device to userspace anyway",
            name
        );
        leave(true);
        assert!(flag.load(Ordering::Acquire), "{} did not leave it", name);
    }

    // The xHCI takes both an option and the boot's own `xhci@N`: either one
    // keeps the controllers with the kernel.
    for (spec, user) in [
        (None, false),
        (Some("xhci@0"), true),
        (Some("xhci@3"), true),
        (Some("virtio-blk@0,xhci@1"), true),
        (Some("xhci@0"), false),
    ] {
        XHCI_UNASKED.store(false, Ordering::Release);
        leave_xhci(spec, user);
        assert!(
            !XHCI_UNASKED.load(Ordering::Acquire),
            "leave_xhci({:?}, {}) left them to userspace",
            spec,
            user
        );
    }
    XHCI_UNASKED.store(false, Ordering::Release);
    leave_xhci(Some("virtio-blk@0"), true);
    assert!(XHCI_UNASKED.load(Ordering::Acquire), "they were not left");

    // The input devices and the i8042 go together, and only with a gateway
    // to claim them through: the kernel has a driver for neither, so
    // leaving them without one would lose the keyboard.
    for flag in [&INPUT_UNASKED, &I8042_UNASKED] {
        flag.store(false, Ordering::Release);
    }
    leave_input(false);
    assert_eq!(
        (
            INPUT_UNASKED.load(Ordering::Acquire),
            I8042_UNASKED.load(Ordering::Acquire)
        ),
        (false, false),
        "no gateway, and the devices were left to nobody"
    );
    leave_input(true);
    assert_eq!(
        (
            INPUT_UNASKED.load(Ordering::Acquire),
            I8042_UNASKED.load(Ordering::Acquire)
        ),
        (true, true),
        "the i8042 goes with the virtio input devices"
    );

    for (flag, was) in flags.iter().zip(before) {
        flag.store(was, Ordering::Release);
    }
}

/// The first virtio disk is the kernel's only where the root is on it and
/// nothing else can mount it: an aarch64 machine with no initrd. Everywhere
/// else every disk is userspace's, so a flag stuck the wrong way either
/// loses the root or hands the kernel a disk it has no driver for.
#[test]
fn only_a_machine_without_an_initrd_keeps_its_boot_disk() {
    let _g = crate::test_globals::LOCK.lock();
    let before = KEEP_BOOT_DISK.load(Ordering::Acquire);
    keep_boot_disk(true);
    assert!(KEEP_BOOT_DISK.load(Ordering::Acquire));
    keep_boot_disk(false);
    assert!(
        !KEEP_BOOT_DISK.load(Ordering::Acquire),
        "the boot disk stayed with the kernel on a machine with an initrd"
    );
    keep_boot_disk(before);
}

/// Init starts a driver for each of four `hda@` (`uhda` to `uhda4`), one of
/// them the GPU's, so three board controllers go unasked and a fourth would
/// have no driver at all -- the kernel leaves it, and nobody serves it.
/// `uhdmi=kernel` keeps the GPU's audio with the kernel, and only the first
/// GPU's is offered: the bus does not reach the others.
#[test]
fn the_board_audio_goes_to_userspace_only_as_far_as_init_serves_it() {
    let _g = crate::test_globals::LOCK.lock();
    let (was_unasked, was_gpu, was_left) = (
        HDA_UNASKED.load(Ordering::Acquire),
        GPU_HDA_UNASKED.load(Ordering::Acquire),
        HDA_LEFT.load(Ordering::Acquire),
    );

    // `uhdmi=kernel`: the board's controllers go, the GPU's does not.
    HDA_UNASKED.store(false, Ordering::Release);
    GPU_HDA_UNASKED.store(false, Ordering::Release);
    leave_first_hda(None, false);
    assert!(HDA_UNASKED.load(Ordering::Acquire));
    assert!(
        !GPU_HDA_UNASKED.load(Ordering::Acquire),
        "uhdmi=kernel sent the GPU's audio to userspace anyway"
    );
    leave_first_hda(None, true);
    assert!(GPU_HDA_UNASKED.load(Ordering::Acquire));

    // A boot that names an `hda@N` means that one: none goes unasked.
    HDA_UNASKED.store(false, Ordering::Release);
    leave_first_hda(Some("hda@1"), true);
    assert!(
        !HDA_UNASKED.load(Ordering::Acquire),
        "the boot named hda@1 and the rest went unasked"
    );

    // The count. Three board controllers, then nothing; the GPU's is one
    // more and only once, whatever the board's count has reached.
    HDA_UNASKED.store(true, Ordering::Release);
    GPU_HDA_UNASKED.store(true, Ordering::Release);
    HDA_LEFT.store(0, Ordering::Release);
    let wiring = || Wiring {
        irq: None,
        vaddr: None,
    };
    let left = |gpu| reserve_hda(gpu, Transport::Pci, 0x1000, 0x1000, wiring);
    // Three, written out: `HDA_UNASKED_MAX` here would move with the
    // mutation and leave the count unmeasured. It is `uhda` to `uhda4`
    // minus the one that is the GPU's.
    assert_eq!(HDA_UNASKED_MAX, 3);
    let board: Vec<bool> = (0..5).map(|_| left(false)).collect();
    assert_eq!(
        board,
        [true, true, true, false, false],
        "init serves three board controllers, no more and no fewer"
    );
    assert!(left(true), "the first GPU's HDMI audio is offered");
    assert!(!left(true), "and only the first");

    HDA_UNASKED.store(was_unasked, Ordering::Release);
    GPU_HDA_UNASKED.store(was_gpu, Ordering::Release);
    HDA_LEFT.store(was_left, Ordering::Release);
}

/// How many controllers of a kind go unasked is how many drivers init
/// starts for them: eight xHCI (`uxhci` to `uxhci8`) and four e1000e, as
/// many as the stack process has stacks for. One more than that is left to
/// userspace with nothing there to take it, and the kernel has stood down
/// -- so the ninth keyboard controller, or the fifth card, is nobody's.
///
/// The count comes off `SEEN`, which no boot ever rewinds, so the test
/// sets it where it needs it and puts it back: the alternative is a test
/// that only measures anything when it happens to run first, which is what
/// `every_disk_and_only_the_wanted_card_are_reserved` settles for.
#[test]
fn a_kind_goes_to_userspace_only_as_many_times_as_init_has_drivers() {
    let _g = crate::test_globals::LOCK.lock();
    let slot = |kind| KINDS.iter().position(|k| *k == kind).unwrap();
    let wiring = || Wiring {
        irq: None,
        vaddr: None,
    };

    // The numbers themselves, not the constants the production code reads
    // them from: a test that says `XHCI_UNASKED_MAX` moves with the
    // mutation and measures nothing. Eight is `uxhci` to `uxhci8` in
    // init's services, four is the stack process's stacks.
    assert_eq!((XHCI_UNASKED_MAX, E1000E_UNASKED_MAX), (8, 4));
    for (kind, max) in [(XHCI, 8usize), (E1000E, 4)] {
        let s = slot(kind);
        let (was_seen, was_xhci, was_e1000e, was_root) = (
            SEEN[s].load(Ordering::Acquire),
            XHCI_UNASKED.load(Ordering::Acquire),
            E1000E_UNASKED.load(Ordering::Acquire),
            ROOT_ON_XHCI.load(Ordering::Acquire),
        );
        SEEN[s].store(0, Ordering::Release);
        XHCI_UNASKED.store(true, Ordering::Release);
        E1000E_UNASKED.store(true, Ordering::Release);
        ROOT_ON_XHCI.store(false, Ordering::Release);

        let left: Vec<bool> = (0..max + 2)
            .map(|_| reserve_pci_if(kind, true, 0x8086_0001, 0x1000, 0x1000, wiring))
            .collect();
        let mut want = alloc::vec![true; max];
        want.extend([false, false]);
        assert_eq!(left, want, "{} goes unasked {} times", kind, max);

        SEEN[s].store(was_seen, Ordering::Release);
        XHCI_UNASKED.store(was_xhci, Ordering::Release);
        E1000E_UNASKED.store(was_e1000e, Ordering::Release);
        ROOT_ON_XHCI.store(was_root, Ordering::Release);
    }
}
