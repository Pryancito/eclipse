//! The drivers that run as processes, and the boot services that run them.
//!
//! A device the kernel leaves alone -- one its command line names
//! (`udriver=<kind>@<N>`), and the first virtio network card without a
//! word, the kernel having no driver for it -- is driven by a program in
//! the image. Each is a boot service -- `unet`, `ublk` -- that
//! `eclipse-init` starts only on a boot that left it a device (the
//! `udriver =` key, against the kernel's `/proc/udrivers`), watches, and
//! starts again when it dies. The kernel keeps what the driver gave it meanwhile: the
//! interface with its addresses and connections, the disk with what is
//! mounted on it.
//!
//! The drivers the system runs are Rust, the binaries of
//! `tools/eclipse-udrivers`: `udrv-virtio-blk` for a virtio disk and
//! `udrv-virtio-net` for a virtio network card. The C programs in
//! `tools/zx-virtio-blk` and `tools/zx-virtio-net` are the tools that check
//! and time a driver; each also carries a driver of its own (`service`),
//! which its tests start to compare against (`bench ... c`) and which no
//! boot service runs: an image whose Rust build failed has no driver for
//! a device left to userspace, and the service's wrapper says so.
//!
//! `eclipse-netstack` (`tools/eclipse-netstack`) is the network stack as a
//! process, and what the `unet` service runs on a machine with a virtio
//! network card: it is the card's driver itself, takes
//! the card's frames instead of the kernel and asks a DHCP server for its
//! address, or has the one the boot gives it (`unetstack=ADDR/PREFIX`).
//! With `unetdriver=process` as well it runs `udrv-virtio-net` for the
//! card, a process of its own. `unetstack=none` is the boot where
//! nothing of the system's takes the card: the kernel does not leave it
//! unasked, and if the boot names it the service only waits, for a driver
//! run by hand. Whose sockets that stack's are is the kernel's to say
//! (`linux_object::net::user_stack::boot`).
//!
//! On a machine with no virtio card the stack's card is the first one the
//! kernel drives itself, lent: the kernel lists it as `kernel-net@0`, the
//! `knet` service is the one that starts, and the same wrapper runs the
//! stack with `card=kernel`, which borrows the card instead of claiming a
//! device.
//!
//! An Intel 82574 card (QEMU's `e1000e`) the boot leaves to userspace
//! (an x86_64 machine with no virtio card does, unless it says
//! `unetcard=kernel`; `udriver=e1000e@0` elsewhere) is the stack's too, and the stack is its driver:
//! the `enet` service starts, and the wrapper runs the stack with
//! `card=e1000e`.

use std::fs;
use std::path::{Path, PathBuf};

use super::mtime::newest_mtime_under;
use super::LinuxRootfs;
use crate::commands::optional_status;
use crate::Arch;
use crate::PROJECT_DIR;
use os_xtask_utils::{CommandExt, Ext};

/// The C tools: the directory under `tools/`, which is also the binary's
/// name.
const TOOLS: [&str; 2] = ["zx-virtio-net", "zx-virtio-blk"];

/// The Rust drivers' package, under `tools/`, and its binaries.
const DRIVERS_PACKAGE: &str = "eclipse-udrivers";
const DRIVERS: [&str; 6] = [
    "udrv-virtio-blk",
    "udrv-virtio-net",
    "udrv-nvme",
    "udrv-ahci",
    "udrv-virtio-console",
    "udrv-virtio-gpu",
];
/// What tests a node in `/dev` that a process serves, from the same
/// package: `udrv-dev-echo check NAME`; and what tests the rest of a PCI
/// function a driver holds (`ECLIPSE_DEVICE_PCI_FN`), `udrv-pci-check VVVV
/// DDDD` on a function the boot leaves to userspace by its identity.
const DEV_TESTS: [&str; 2] = ["udrv-dev-echo", "udrv-pci-check"];
/// The drivers of input devices, from the same package: each serves its
/// device as a node of `/dev/input` (`udriver=virtio-input@N`, and the
/// PC's i8042 with `udriver=i8042@0`: its keyboard and its mouse); and
/// what checks and times such a node, `udrv-evdev-check NODE`.
/// And the driver of an xHCI USB controller (`udriver=xhci@N`), serving the
/// keyboards and pointers on it.
const INPUT_DRIVERS: [&str; 4] = [
    "udrv-virtio-input",
    "udrv-ps2",
    "udrv-xhci",
    "udrv-evdev-check",
];
/// The driver of an Intel HD Audio controller, from the same package,
/// serving it as `/dev/dsp` and ALSA's `/dev/snd` (`udriver=hda@N`); and
/// what plays a tone through such nodes and checks them, `udrv-dsp-check`
/// and `udrv-snd-check`.
const AUDIO_DRIVERS: [&str; 3] = ["udrv-hda", "udrv-dsp-check", "udrv-snd-check"];
/// The NVIDIA driver in a process (`tools/udrv-nvidia`): the kernel's own
/// driver and NVIDIA's RM linked into one binary, which claims every NVIDIA
/// GPU the boot leaves to userspace (`udriver=nvidia@0`, ...) and serves a
/// card per GPU and `/dev/nvidia*` for all of them. x86_64 only, like the
/// RM. What it is built from besides its own sources: the drivers' library,
/// the drivers (the kernel's NVIDIA driver) and the RM's Rust side.
const NVIDIA_PACKAGE: &str = "udrv-nvidia";
const NVIDIA: [&str; 1] = ["udrv-nvidia"];
const NVIDIA_USES: [&str; 3] = [
    "tools/eclipse-udrivers/src",
    "drivers/src",
    "nvidia-rm-sys/src",
];
/// How many virtio input devices get a driver service of their own
/// (`uinput` to `uinput4`): a keyboard, a mouse or tablet, and two more.
/// The kernel has no driver for one: the kernel leaves this many to
/// userspace (`INPUT_UNASKED_MAX` in `drivers/src/user.rs`).
const UINPUT_DEVICES: usize = 4;

/// The network stack that runs as a process: its package, under `tools/`,
/// its binaries -- the stack, and the UDP and TCP echo servers and the TCP
/// client it is measured with -- and what it
/// is built from besides its own sources (the drivers' library and the
/// tree's smoltcp, both by path).
const NETSTACK_PACKAGE: &str = "eclipse-netstack";
const NETSTACK: [&str; 4] = [
    "eclipse-netstack",
    "eclipse-udp-echo",
    "eclipse-tcp-echo",
    "eclipse-tcp-bench",
];
const NETSTACK_USES: [&str; 3] = [
    "tools/eclipse-udrivers/src",
    "smoltcp/src",
    "tools/eclipse-tcp/src",
];

/// A filesystem that runs as a process: its package, under `tools/`, its
/// binaries -- `eclipse-fatfs DEVICE DIR` mounts a FAT volume it serves,
/// and `eclipse-fs-bench` is what a mount is timed with -- and what it is
/// built from besides its own sources.
const FATFS_PACKAGE: &str = "eclipse-fatfs";
const FATFS: [&str; 3] = ["eclipse-fatfs", "eclipse-fs-bench", "eclipse-mountd"];
const FATFS_USES: [&str; 1] = ["tools/eclipse-udrivers/src"];
/// How many virtio disks get a driver service of their own (`ublk`,
/// `ublk2`, ...): the ones the kernel leaves beyond these have none.
/// What runs a disk's driver: `eclipse-udisk KIND N PROGRAM` runs
/// `PROGRAM N 3` for the device `KIND@N`, after the driver of the device of
/// that kind listed before it has served its disks, so that their names
/// are the same on every boot.
///
/// The kernel names a served disk by when it arrives (`/dev/sda` is the
/// first SATA disk any driver hands it), and the drivers of two devices of
/// a kind start side by side. Which `sdX` a disk got was a race: with the
/// boot ESP on one AHCI controller and a data disk on another, `/dev/sdb`
/// was the data disk on one boot and the ESP on the next (measured in QEMU,
/// two `ich9-ahci`: three boots of four). Linux names them in PCI order.
///
/// Each driver writes a byte to its `REPORT_FD` (3) once its disks are the
/// kernel's; this points that at `/run/eclipse-udisk.KIND@N.ready`, and the
/// next one waits for the file to have that byte, ten seconds at most so
/// that a driver that never reports (a device that fails) costs a boot ten
/// seconds and not its disks. `/run` is emptied at every boot, and a driver
/// started again finds the byte of its first start: a disk keeps its node.
/// The device before is the one before in `/proc/udrivers`, not `N - 1`:
/// the kernel may keep one of the kind (the root's NVMe) for itself.
const UDISK_WRAPPER: &str = "#!/bin/sh\n\
# Eclipse OS: the userspace driver of a disk device the kernel left\n\
# alone, in the foreground for eclipse-init, which starts it again if it\n\
# dies (see /etc/eclipse/drivers). The kernel keeps the disks meanwhile,\n\
# with what is mounted on them. Usage: eclipse-udisk KIND N PROGRAM.\n\
kind=$1 n=$2 prog=$3\n\
[ -x \"$prog\" ] || { echo \"eclipse-udisk: $prog is not in this image (its build failed: see the image log)\" >&2; sleep 5; exit 127; }\n\
# The Nth driver serves its disks after the one of the device before it:\n\
# the same names on every boot (see UDISK_WRAPPER in xtask/src/linux/udriver.rs).\n\
ready=/run/eclipse-udisk.$kind@$n.ready\n\
prev=$(sed -n \"s/^$kind@//p\" /proc/udrivers | awk -v n=\"$n\" '$1 == n { print p; exit } { p = $1 }')\n\
if [ -n \"$prev\" ]; then\n\
\x20   i=0\n\
\x20   while [ ! -s \"/run/eclipse-udisk.$kind@$prev.ready\" ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i + 1)); done\n\
fi\n\
exec \"$prog\" \"$n\" 3 3>>\"$ready\"\n";

/// How many numbered virtio disk services (`ublk`..`ublk4`) older images
/// wrote.
const UBLK_DISKS: usize = 4;
/// And NVMe and AHCI controller services (`unvme`, `unvme2`, `uahci`,
/// `uahci2`).
const CONTROLLERS_SERVED: usize = 2;
/// And for xHCI controllers (`uxhci` to `uxhci8`): as many as the kernel
/// leaves unasked (`zcore_drivers::user::XHCI_UNASKED_MAX`).
const XHCI_CONTROLLERS: usize = 8;
/// How many numbered HD Audio services (`uhda` to `uhda4`) older images
/// wrote: removed now that a manifest drives every controller.
const HDA_CONTROLLERS: usize = 4;

/// The btrfs, EclipseFS and ext4 filesystems that run as processes:
/// `eclipse-btrfs DEVICE DIR`, `eclipse-eclipsefs DEVICE DIR` and
/// `eclipse-ext4 DEVICE DIR` mount a volume they serve. They are built from
/// the FAT server's library (the wire and the kept disk) and the tree's
/// btrfs, EclipseFS and ext4 code.
const BTRFS_PACKAGE: &str = "eclipse-btrfs";
const BTRFS: [&str; 3] = ["eclipse-btrfs", "eclipse-eclipsefs", "eclipse-ext4"];
/// `mkfs.eclipsefs` and `fsck.eclipsefs`, built in the same package (a
/// binary's name in Cargo cannot hold a dot): what each is built as and
/// what it is called in the image's `/sbin`, where `mkfs -t eclipsefs`,
/// `fsck -t eclipsefs` and test suites such as xfstests look for them.
pub(super) const ECLIPSEFS_PROGS: [(&str, &str); 2] = [
    ("mkfs-eclipsefs", "mkfs.eclipsefs"),
    ("fsck-eclipsefs", "fsck.eclipsefs"),
];
const BTRFS_USES: [&str; 6] = [
    "tools/eclipse-udrivers/src",
    "tools/eclipse-fatfs/src",
    "vendor/btrfs-rs/src",
    "vendor/eclipsefs-rs/src",
    "vendor/ext4-rs/src",
    "vendor/aes/src",
];

/// The NFS client that runs as a process: `eclipse-nfs HOST:/EXPORT DIR`
/// mounts an NFSv3 export it serves. Built from the FAT server's library
/// (the wire) and the kernel's NFS code (`vendor/nfs3-rs`).
const NFS_PACKAGE: &str = "eclipse-nfs";
const NFS: [&str; 1] = ["eclipse-nfs"];
const NFS_USES: [&str; 4] = [
    "tools/eclipse-udrivers/src",
    "tools/eclipse-fatfs/src",
    "vendor/nfs3-rs/src",
    "vendor/rcore-fs/src",
];

/// The `unet` and `ublk` services and the wrappers they run, and
/// `fs-mounts`, which mounts fstab's FAT, btrfs, EclipseFS and NFS volumes
/// with a server each, on the served disks too.
///
/// `udriver =` keeps each out of every boot where the kernel drives the
/// device itself or the machine has none: the virtio disks and the first
/// virtio network card are left unless the command line says otherwise
/// (every disk but the root of an aarch64 machine with no initrd). Supervised: when a driver dies the kernel resets its device
/// and init starts the next one at once.
///
/// `service` is a driver doing its job and nothing else: it hands the
/// device to the kernel -- as an interface, as a disk -- and serves it
/// until it is killed.
pub(super) fn write_services(localbin: &Path, svc_dir: &Path) {
    // What tells init a device left to userspace came or went (a card
    // plugged into a hot-plug slot): init then starts or stops its driver.
    fs::write(
        svc_dir.join("devwatch.service"),
        b"# Devices plugged in and pulled out after the boot: the kernel's\n\
          # events about the devices it leaves to userspace make init match\n\
          # the drivers of /etc/eclipse/drivers to them again.\n\
          exec = /sbin/eclipse-init --watch-devices\n\
          type = respawn\n",
    )
    .unwrap();
    // The network cards are manifests too (below): the stack process that
    // drives them is the same as before, one per kind of card the boot left
    // or lent, and what it runs is this wrapper.
    fs::write(
        localbin.join("eclipse-unet"),
        b"#!/bin/sh\n\
          # Eclipse OS: what drives the virtio network card, which the\n\
          # kernel leaves alone, in the foreground for eclipse-init, which\n\
          # starts it again if it dies. See tools/eclipse-udrivers.\n\
          # The driver is the Rust one and only that one: the C tool's own\n\
          # driver is for checking and timing, never the system's.\n\
          #\n\
          # eclipse-unet kernel: the stack's card is the first one the kernel\n\
          # drives itself, which it lends when there is no virtio card.\n\
          # No driver runs here then: the kernel's is the card's.\n\
          # eclipse-unet e1000e: the stack's card is the first e1000e, which\n\
          # the boot left to userspace (udriver=e1000e@0); the stack drives it.\n\
          # eclipse-unet pcnet: the same for the first PCnet (udriver=pcnet@0).\n\
          # eclipse-unet genet: the same for a Raspberry Pi 4's GENET (genet@0).\n\
          # eclipse-unet macb: the same for a Raspberry Pi 5's GEM (macb@0).\n\
          # eclipse-unet sunxi-gmac: the same for a D1's GMAC (sunxi-gmac@0).\n\
          [ \"$1\" = kernel ] || [ \"$1\" = e1000e ] || [ \"$1\" = pcnet ] || [ \"$1\" = genet ] || [ \"$1\" = macb ] || [ \"$1\" = sunxi-gmac ] || [ -x /bin/udrv-virtio-net ] || { echo 'eclipse-unet: /bin/udrv-virtio-net is not in this image (its build failed: see the image log)' >&2; sleep 5; exit 127; }\n\
          # The card does not go to the kernel: the network stack that runs\n\
          # as a process takes it and is its driver too. See\n\
          # tools/eclipse-netstack. It asks a DHCP server for its address\n\
          # and gateway (unetstack=dhcp on the kernel command line, or no\n\
          # such word); unetstack=ADDR/PREFIX gives it that address, and\n\
          # unetstack=ADDR/PREFIX,GATEWAY a gateway too.\n\
          # unetstack=kernel kept the kernel's own stack once, and says\n\
          # nothing now: the stack has the card as with no such word.\n\
          # unetstack=none: nothing of the system's takes the card. The\n\
          # kernel leaves it only if udriver=virtio-net@0 says so, and then\n\
          # it is for a driver run by hand: this only waits.\n\
          words=$(tr ': ' '\\n\\n' < /proc/cmdline)\n\
          stack=$(echo \"$words\" | sed -n 's/^unetstack=//p' | head -n 1)\n\
          [ -n \"$stack\" ] && [ \"$stack\" != kernel ] || stack=dhcp\n\
          if [ \"$stack\" = none ]; then\n\
          \x20   while sleep 86400; do :; done\n\
          \x20   exit 0\n\
          fi\n\
          [ -x /bin/eclipse-netstack ] || { echo 'eclipse-unet: /bin/eclipse-netstack is not in this image (its build failed: see the image log)' >&2; sleep 5; exit 127; }\n\
          # unetdriver=process: the driver in a process of its own, which\n\
          # the stack starts and starts again, as it was before the stack\n\
          # drove the card itself. A driver that dies then costs no\n\
          # connection, and every frame a change of process each way.\n\
          case $1:$(echo \"$words\" | sed -n 's/^unetdriver=//p' | head -n 1) in\n\
          \x20   kernel:*) set -- card=kernel ;;\n\
          \x20   e1000e:*) set -- card=e1000e ;;\n\
          \x20   pcnet:*) set -- card=pcnet ;;\n\
          \x20   genet:*) set -- card=genet ;;\n\
          \x20   macb:*) set -- card=macb ;;\n\
          \x20   sunxi-gmac:*) set -- card=sunxi-gmac ;;\n\
          \x20   :process) set -- driver=process ;;\n\
          \x20   *) set -- ;;\n\
          esac\n\
          exec /bin/eclipse-netstack 0 \"$stack\" \"$@\"\n",
    )
    .unwrap();

    // The disks' drivers (virtio-blk, NVMe, AHCI) are manifests too, below;
    // what they run is this wrapper, which keeps a disk's name the same on
    // every boot (see `disk_order_gate`).
    fs::write(localbin.join("eclipse-udisk"), UDISK_WRAPPER).unwrap();

    // The drivers of the devices the boot leaves to userspace: no numbered
    // services, a manifest each (/etc/eclipse/drivers/NAME.driver). Init
    // makes a service for each device of the boot that a manifest takes,
    // named after where it sits (`hda-00:1f.3`, `xhci-00:02.0`), or one for
    // all of them (`instances = one`). See tools/eclipse-init/src/drivers.rs.
    let drivers_dir = svc_dir
        .parent()
        .expect("services live in /etc/eclipse")
        .join("drivers");
    write_driver_manifests(&drivers_dir);
    // What older images wrote for them goes: an incremental image keeps
    // what it had, and init would not start them anyway.
    let numbered = |base: &'static str, count: usize| {
        (1..=count).map(move |n| match n {
            1 => base.to_string(),
            n => format!("{base}{n}"),
        })
    };
    for name in numbered("uhda", HDA_CONTROLLERS)
        .chain(numbered("uxhci", XHCI_CONTROLLERS))
        .chain(numbered("uinput", UINPUT_DEVICES))
        .chain(numbered("ublk", UBLK_DISKS))
        .chain(numbered("unvme", CONTROLLERS_SERVED))
        .chain(numbered("uahci", CONTROLLERS_SERVED))
        .chain(["vconsole", "vgpu", "ups2", "unvidia"].map(String::from))
        .chain(["unet", "knet", "enet", "pnet", "gnet", "mnet", "snet"].map(String::from))
    {
        let _ = fs::remove_file(svc_dir.join(format!("{name}.service")));
    }
    for wrapper in [
        "eclipse-uhda",
        "eclipse-uxhci",
        "eclipse-uinput",
        "eclipse-uconsole",
        "eclipse-uvgpu",
        "eclipse-ups2",
        "eclipse-ublk",
        "eclipse-unvme",
        "eclipse-uahci",
    ] {
        let _ = fs::remove_file(localbin.join(wrapper));
    }

    // The NVIDIA GPUs' one process keeps its wrapper: it saves the driver's
    // log and the kernel's across a black-screen boot.
    fs::write(
        localbin.join("eclipse-unvidia"),
        b"#!/bin/sh\n\
          # Eclipse OS: the userspace driver of the NVIDIA GPUs the kernel\n\
          # left alone (udriver=nvidia@N), in the foreground for eclipse-init,\n\
          # which starts it again if it dies. It claims every one of them.\n\
          # See tools/udrv-nvidia.\n\
          [ -x /bin/udrv-nvidia ] || { echo 'eclipse-unvidia: /bin/udrv-nvidia is not in this image (it is built on x86_64 only; or its build failed: see the image log)' >&2; sleep 5; exit 127; }\n\
          # A console GPU that leaves the monitor black can only be read on\n\
          # the next boot: keep this boot's driver log and kernel log on the\n\
          # disk for ten minutes, once a boot, the previous boot's as .prev.\n\
          if [ ! -e /tmp/unvidia-saver ] && mkdir -p /var/log 2>/dev/null; then\n\
          \x20 : > /tmp/unvidia-saver\n\
          \x20 for f in unvidia dmesg-nvidia; do [ -f /var/log/$f.log ] && mv -f /var/log/$f.log /var/log/$f.prev.log; done\n\
          \x20 ( i=0; while [ $i -lt 60 ]; do sleep 10; cp /tmp/unvidia.log /var/log/unvidia.log; dmesg > /var/log/dmesg-nvidia.log; sync; i=$((i+1)); done ) </dev/null >/dev/null 2>&1 &\n\
          fi\n\
          exec /bin/udrv-nvidia\n",
    )
    .unwrap();

    // Gone: what fstab puts on a disk a process drives is fs-mounts's now
    // (every type it has is one a process serves), which waits for that
    // disk as this did.
    let _ = fs::remove_file(svc_dir.join("ublk-mounts.service"));
    let _ = fs::remove_file(localbin.join("eclipse-ublk-mounts"));

    // The FAT, btrfs, EclipseFS and NFS lines of `/etc/fstab`: each is
    // mounted by a process that serves it, not by the kernel, which leaves
    // those lines when the root filesystem has this service. On every
    // boot, whoever drives the disk; after the userspace disk driver's
    // start for the boots that have one, and the mount helper's.
    let _ = fs::remove_file(svc_dir.join("fat-mounts.service"));
    let _ = fs::remove_file(localbin.join("eclipse-fat-mounts"));
    fs::write(
        svc_dir.join("fs-mounts.service"),
        b"# The FAT, btrfs, EclipseFS and NFS lines of /etc/fstab, each\n\
          # served by a process (ufs=kernel keeps btrfs and EclipseFS\n\
          # for the kernel). See /usr/local/bin/eclipse-fs-mounts.\n\
          exec = /usr/local/bin/eclipse-fs-mounts\n\
          type = oneshot\n\
          after = virtio-blk nvme ahci mountd\n",
    )
    .unwrap();
    fs::write(localbin.join("eclipse-fs-mounts"), FS_MOUNTS).unwrap();

    // The mount helper: the kernel hands it each mount(2) of a filesystem
    // a process serves, which it makes with that server. On every boot, as
    // mount(2) is.
    fs::write(
        svc_dir.join("mountd.service"),
        b"# The mount helper: the kernel asks this process to make each\n\
          # mount(2) of FAT, btrfs, EclipseFS and NFS, which it does with\n\
          # their servers. While it is not running, mount(2) of FAT and\n\
          # NFS is ENODEV and the others are the kernel's. See\n\
          # /usr/local/bin/eclipse-mountd. Out of the OOM killer's reach,\n\
          # with the filesystem servers it starts, as the drivers are.\n\
          exec = /usr/local/bin/eclipse-mountd\n\
          type = respawn\n\
          oom_score_adj = -1000\n",
    )
    .unwrap();
    fs::write(
        localbin.join("eclipse-mountd"),
        b"#!/bin/sh\n\
          # Eclipse OS: the mount helper (tools/eclipse-fatfs), in the\n\
          # foreground for eclipse-init, which starts it again if it dies.\n\
          [ -x /bin/eclipse-mountd ] || { echo 'eclipse-mountd: /bin/eclipse-mountd is not in this image (its build failed: see the image log)' >&2; sleep 5; exit 127; }\n\
          exec /bin/eclipse-mountd\n",
    )
    .unwrap();
}

/// `/usr/local/bin/eclipse-fs-mounts`: every FAT, btrfs, EclipseFS and
/// NFS line of fstab that the kernel's pass left, mounted with a server
/// process.
///
/// The kernel's pass leaves them (`left_to_server`, in the kernel): every
/// FAT and NFS line, as the kernel has no FAT and no NFS client, and the
/// btrfs and EclipseFS ones unless the boot says `ufs=kernel` or the line
/// asks what their served mounts were not measured with (`nosuid`,
/// `noexec`, `nodev`, an option the server does not read). The types are the kernel's spellings.
///
/// A FAT line is mounted with `eclipse-fatfs`. The others go through
/// `mount(2)`, which applies that rule again: it hands them to the mount
/// helper (`eclipse-mountd`) and its servers, and to the kernel's own code
/// for a volume they do not take or a line the kernel keeps. So this takes
/// every such line nothing has mounted -- a line the kernel kept and could
/// not mount yet, its disk served by a process, as well -- and waits for
/// the helper first, three seconds at most, unless the boot keeps btrfs
/// and EclipseFS for the kernel (an NFS line always waits for it: nothing
/// else mounts one). NFS lines come last, each tried three
/// times five seconds apart: the network may still be coming up.
///
/// The placeholder of an image nobody installed (`__ECLIPSE_EFI_DEV___`)
/// at `/boot/efi` is the first partition of the disk `ROOT=` names, as
/// the kernel's pass used to make it. A volume that is not mounted is said
/// and left. The wait for a device is for the disk a userspace driver
/// serves, which comes after init starts; every other disk is there by now
/// or is not coming.
///
/// The mounting is left running and the script ends: init goes on to the
/// next service at once. On one processor a server's start among all the
/// others' took the boot 0.3 s that the kernel's pass, a task beside init,
/// never did; nothing is ordered after these mounts, as nothing could be
/// after the kernel's.
const FS_MOUNTS: &[u8] = b"#!/bin/sh\n\
# Eclipse OS: mount the FAT, btrfs, EclipseFS and NFS lines of\n\
# /etc/fstab, each with a process that serves it. The kernel leaves those\n\
# lines to this service; ufs=kernel on its command line keeps btrfs and\n\
# EclipseFS for the kernel.\n\
fstab=/etc/fstab\n\
[ -r \"$fstab\" ] || exit 0\n\
# (No program is run to read the boot's words or a line's type: on the\n\
# boot with no such line this costs one shell and nothing else.)\n\
# The first partition of ROOT='s disk, for an EFI placeholder.\n\
efi=\n\
kernel=\n\
read -r words < /proc/cmdline\n\
set -f\n\
IFS=': \t'\n\
for word in $words; do\n\
    case \"$word\" in\n\
        ROOT=/dev/*[0-9]) efi=${word#ROOT=} ;;\n\
        ufs=kernel) kernel=1 ;;\n\
        ufs=*) kernel= ;;\n\
    esac\n\
done\n\
unset IFS\n\
set +f\n\
case \"$efi\" in /dev/__ECLIPSE_*) efi= ;; esac\n\
# /dev/sda2 is /dev/sda1, /dev/nvme0n1p2 /dev/nvme0n1p1.\n\
while [ -n \"$efi\" ]; do\n\
    case \"$efi\" in *[0-9]) efi=${efi%?} ;; *) efi=${efi}1; break ;; esac\n\
done\n\
# Only the disk of a userspace driver is waited for (5 s for all the\n\
# lines together): the kernel's disks are there before init.\n\
left=0\n\
while read -r device; do\n\
    case \"$device\" in virtio-blk@*|nvme@*|ahci@*) left=50 ;; esac\n\
done < /proc/udrivers\n\
# The mount helper, once (3 s): it says it is there in /run.\n\
helper=30\n\
mounted() {\n\
    while read -r _ place _; do\n\
        [ \"$place\" = \"$1\" ] && return 0\n\
    done < /proc/mounts\n\
    return 1\n\
}\n\
# The kind of a line's type, in the kernel's spellings, or nothing.\n\
kind_of() {\n\
    case \"$1\" in\n\
        [Vv][Ff][Aa][Tt]|[Ff][Aa][Tt]|[Ff][Aa][Tt]32|[Ff][Aa][Tt]16|[Mm][Ss][Dd][Oo][Ss]) kind=fat ;;\n\
        [Bb][Tt][Rr][Ff][Ss]) kind=block ;;\n\
        [Ee][Cc][Ll][Ii][Pp][Ss][Ee][Ff][Ss]) kind=block ;;\n\
        [Nn][Ff][Ss]|[Nn][Ff][Ss]3) kind=nfs ;;\n\
        *) kind= ;;\n\
    esac\n\
}\n\
wait_helper() {\n\
    [ -z \"$kernel\" ] || [ \"$1\" = always ] || return 0\n\
    while [ ! -e /run/eclipse-mountd ] && [ \"$helper\" -gt 0 ]; do\n\
        sleep 0.1\n\
        helper=$((helper - 1))\n\
    done\n\
}\n\
mounts() {\n\
    while read -r dev at type opts _; do\n\
        case \"$at\" in /?*) ;; *) continue ;; esac\n\
        case \",$opts,\" in *,noauto,*) continue ;; esac\n\
        kind_of \"$type\"\n\
        case \"$kind\" in fat|block) ;; *) continue ;; esac\n\
        case \"$dev\" in\n\
            /dev/*) ;;\n\
            __ECLIPSE_EFI*|/__ECLIPSE_EFI*)\n\
                [ \"$kind\" = fat ] && [ \"$at\" = /boot/efi ] && [ -n \"$efi\" ] || continue\n\
                dev=$efi ;;\n\
            *) continue ;;\n\
        esac\n\
        mounted \"$at\" && continue\n\
        while [ ! -e \"$dev\" ] && [ \"$left\" -gt 0 ]; do\n\
            sleep 0.1\n\
            left=$((left - 1))\n\
        done\n\
        if [ ! -e \"$dev\" ]; then\n\
            echo \"eclipse-fs-mounts: $dev (for $at) is not there\" >&2\n\
            continue\n\
        fi\n\
        [ -d \"$at\" ] || mkdir -p \"$at\"\n\
        if [ \"$kind\" = fat ]; then\n\
            ro=\n\
            case \",$opts,\" in *,ro,*) ro=-r ;; esac\n\
            /bin/eclipse-fatfs $ro \"$dev\" \"$at\" ||\n\
                echo \"eclipse-fs-mounts: no server mounted $dev at $at\" >&2\n\
        else\n\
            wait_helper\n\
            busybox mount -t \"$type\" -o \"${opts:-defaults}\" \"$dev\" \"$at\" ||\n\
                echo \"eclipse-fs-mounts: $dev was not mounted at $at\" >&2\n\
        fi\n\
    done < \"$fstab\"\n\
    while read -r dev at type opts _; do\n\
        case \"$at\" in /?*) ;; *) continue ;; esac\n\
        case \",$opts,\" in *,noauto,*) continue ;; esac\n\
        kind_of \"$type\"\n\
        [ \"$kind\" = nfs ] || continue\n\
        case \"$dev\" in ?*:/*) ;; *) continue ;; esac\n\
        mounted \"$at\" && continue\n\
        [ -d \"$at\" ] || mkdir -p \"$at\"\n\
        wait_helper always\n\
        for try in 1 2 3; do\n\
            busybox mount -t \"$type\" -o \"${opts:-defaults}\" \"$dev\" \"$at\" && break\n\
            [ \"$try\" = 3 ] && echo \"eclipse-fs-mounts: $dev was not mounted at $at\" >&2\n\
            [ \"$try\" = 3 ] || sleep 5\n\
        done\n\
    done < \"$fstab\"\n\
}\n\
# Not waited for: the kernel's pass over fstab, which these lines were\n\
# mounted by, runs beside init too and never held the boot back.\n\
mounts &\n\
exit 0\n";

/// Every program [`LinuxRootfs::install_udrivers`] puts in the image's
/// `/bin`, on any architecture. `install-eclipse --mode upgrade` renews them
/// on an installed root by the start of their names (`REFRESH_PROGRAMS` in
/// `tools/install-eclipse/upgrade.h`), and a test checks each one has such a
/// prefix there.
#[cfg(test)]
pub(super) fn image_programs() -> Vec<&'static str> {
    [
        &TOOLS[..],
        &DRIVERS,
        &DEV_TESTS,
        &INPUT_DRIVERS,
        &AUDIO_DRIVERS,
        &NETSTACK,
        &FATFS,
        &BTRFS,
        &NFS,
        &NVIDIA,
    ]
    .concat()
}

impl LinuxRootfs {
    /// Put the drivers and their tools in the image's `/bin`, built for its
    /// architecture.
    pub(super) fn install_udrivers(&self, musl: &Path, bin: &Path) {
        let put = |built: &Path, name: &str| {
            if built.is_file() {
                let dst = bin.join(name);
                let _ = fs::remove_file(&dst);
                let _ = fs::copy(built, &dst);
            }
        };
        for name in TOOLS {
            put(&self.udriver_tool(musl, name), name);
        }
        let built = self.rust_tools(DRIVERS_PACKAGE, &DRIVERS, &[]);
        for name in DRIVERS {
            put(&built.join(name), name);
        }
        let built = self.rust_tools(DRIVERS_PACKAGE, &DEV_TESTS, &[]);
        for name in DEV_TESTS {
            put(&built.join(name), name);
        }
        let built = self.rust_tools(DRIVERS_PACKAGE, &INPUT_DRIVERS, &[]);
        for name in INPUT_DRIVERS {
            put(&built.join(name), name);
        }
        let built = self.rust_tools(DRIVERS_PACKAGE, &AUDIO_DRIVERS, &[]);
        for name in AUDIO_DRIVERS {
            put(&built.join(name), name);
        }
        let built = self.rust_tools(NETSTACK_PACKAGE, &NETSTACK, &NETSTACK_USES);
        for name in NETSTACK {
            put(&built.join(name), name);
        }
        let built = self.rust_tools(FATFS_PACKAGE, &FATFS, &FATFS_USES);
        for name in FATFS {
            put(&built.join(name), name);
        }
        let btrfs_bins: Vec<&str> = BTRFS
            .iter()
            .copied()
            .chain(ECLIPSEFS_PROGS.iter().map(|(built, _)| *built))
            .collect();
        let built = self.rust_tools(BTRFS_PACKAGE, &btrfs_bins, &BTRFS_USES);
        for name in BTRFS {
            put(&built.join(name), name);
        }
        if let Some(root) = bin.parent() {
            let sbin = root.join("sbin");
            let _ = fs::create_dir_all(&sbin);
            for (built_as, name) in ECLIPSEFS_PROGS {
                let src = built.join(built_as);
                if src.is_file() {
                    let dst = sbin.join(name);
                    let _ = fs::remove_file(&dst);
                    let _ = fs::copy(&src, &dst);
                }
            }
        }
        let built = self.rust_tools(NFS_PACKAGE, &NFS, &NFS_USES);
        for name in NFS {
            put(&built.join(name), name);
        }
        if matches!(self.0, Arch::X86_64) {
            let built = self.rust_tools(NVIDIA_PACKAGE, &NVIDIA, &NVIDIA_USES);
            for name in NVIDIA {
                put(&built.join(name), name);
            }
        }
    }

    /// Build the binaries `bins` of `tools/<package>` (Rust) as static,
    /// non-PIE musl binaries, like `eclipse-init`, and return the directory
    /// they are in. `uses` are the directories, from the top of the tree,
    /// of what the package takes by path. Best-effort: a binary that did
    /// not build is not there, and whatever wanted it says so on the boot
    /// that did.
    fn rust_tools(&self, package: &str, bins: &[&str], uses: &[&str]) -> PathBuf {
        let dir = PROJECT_DIR.join("tools").join(package);
        let triple = self.musl_rust_triple();
        let out = dir.join("target").join(triple).join("release");
        // Rebuild when a source file or the manifest is newer than any of
        // the binaries, or one is missing. The directory is the target's
        // own, so what is in it is never another architecture's.
        let newest = uses
            .iter()
            .map(|used| newest_mtime_under(&PROJECT_DIR.join(used)))
            .chain([
                newest_mtime_under(&dir.join("src")),
                fs::metadata(dir.join("Cargo.toml"))
                    .and_then(|m| m.modified())
                    .ok(),
            ])
            .flatten()
            .max();
        let fresh = |name: &str| {
            let built = fs::metadata(out.join(name)).and_then(|m| m.modified()).ok();
            matches!((built, newest), (Some(b), Some(s)) if b >= s)
        };
        if bins.iter().copied().all(fresh) {
            return out;
        }

        println!("Compiling {package} (Rust, {triple})...");
        let _ = optional_status(
            Ext::new("rustup").arg("target").arg("add").arg(triple),
            "install rustup so the musl target can be added",
        );
        // A build that fails must not leave the last one to be copied in
        // its place.
        for name in bins {
            let _ = fs::remove_file(out.join(name));
        }
        let mut cargo = Ext::new("cargo");
        cargo
            .current_dir(&dir)
            .arg("build")
            .arg("--release")
            .arg("--target")
            .arg(triple);
        // Static non-PIE, plus the cross linker when the host's `cc` cannot
        // link this target: see `cross_build_env`.
        for (k, v) in self.cross_build_env() {
            cargo.env(k, v);
        }
        if !cargo.status().success() {
            println!("Failed to compile {package}");
        }
        out
    }

    /// Compile `tools/<name>/<name>.c`, one of [`TOOLS`].
    fn udriver_tool(&self, musl: &Path, name: &str) -> PathBuf {
        let dir = PROJECT_DIR.join("tools").join(name);
        let executable = dir.join(name);
        let source = dir.join(format!("{name}.c"));
        // Rebuild if missing, if the source is newer, or if the binary there
        // is another architecture's.
        if executable.is_file() && source.is_file() && self.cached_for_target(&executable) {
            let newer = |a: &Path, b: &Path| {
                let at = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
                matches!((at(a), at(b)), (Some(a), Some(b)) if a >= b)
            };
            if newer(&executable, &source) {
                return executable;
            }
        }

        println!("Compiling {name}...");
        let musl = musl.canonicalize().unwrap();
        let cc = musl
            .join("bin")
            .join(format!("{}-linux-musl-gcc", self.0.name()));
        let strip = self.strip(&musl);

        // A build that fails must not leave the last one, for whatever
        // architecture it was, to be copied in its place.
        let _ = fs::remove_file(&executable);
        let status = Ext::new(&cc)
            .current_dir(&dir)
            .arg("-static")
            .arg("-pthread")
            .arg("-O2")
            .arg("-o")
            .arg(&executable)
            .arg(&source)
            .status();
        if !status.success() {
            println!("Failed to compile {name}");
            return executable;
        }

        Ext::new(strip).arg("-s").arg(&executable).status();
        executable
    }
}

/// The manifests of the drivers of devices the kernel leaves to userspace,
/// in `/etc/eclipse/drivers`: what each takes and what runs for it.
pub(super) const DRIVER_MANIFESTS: [(&str, &str); 17] = [
    // The network cards: the stack that runs as a process takes them, a
    // stack per card in one process for every card of its kind, and is
    // their driver too (the kernel's own cards it borrows). One process per
    // kind, as the services were, so `instances = one`; the card it starts
    // with is the first (`eclipse-netstack 0`). See /usr/local/bin/eclipse-unet.
    (
        "virtio-net",
        "# The virtio network card, which the kernel leaves to userspace (it\n\
         # has no driver for it): the network stack that runs as a process, or\n\
         # the card's driver alone (unetdriver=process). See\n\
         # /usr/local/bin/eclipse-unet.\n\
         exec = /usr/local/bin/eclipse-unet\n\
         instances = one\n\
         match = kind virtio-net\n",
    ),
    (
        "kernel-net",
        "# The first network card the kernel drives, lent to the network stack\n\
         # that runs as a process (a machine with no card the stack drives\n\
         # itself). See /usr/local/bin/eclipse-unet.\n\
         exec = /usr/local/bin/eclipse-unet kernel\n\
         instances = one\n\
         match = kind kernel-net\n",
    ),
    (
        "e1000e",
        "# The Intel e1000 and e1000e cards the boot left to userspace\n\
         # (unetcard=kernel keeps them): the network stack that runs as a\n\
         # process, which is their driver too. See /usr/local/bin/eclipse-unet.\n\
         exec = /usr/local/bin/eclipse-unet e1000e\n\
         instances = one\n\
         match = kind e1000e\n",
    ),
    (
        "pcnet",
        "# The AMD PCnet card the boot left to userspace: the network stack\n\
         # that runs as a process, which is its driver too.\n\
         exec = /usr/local/bin/eclipse-unet pcnet\n\
         instances = one\n\
         match = kind pcnet\n",
    ),
    (
        "genet",
        "# The GENET Ethernet of a Raspberry Pi 4 (ugenet=kernel keeps it): the\n\
         # network stack that runs as a process, which is its driver too.\n\
         exec = /usr/local/bin/eclipse-unet genet\n\
         instances = one\n\
         match = kind genet\n",
    ),
    (
        "macb",
        "# The Cadence GEM Ethernet of a Raspberry Pi 5 (umacb=kernel keeps\n\
         # it): the network stack that runs as a process, its driver too.\n\
         exec = /usr/local/bin/eclipse-unet macb\n\
         instances = one\n\
         match = kind macb\n",
    ),
    (
        "sunxi-gmac",
        "# The GMAC Ethernet of an Allwinner D1 (ugmac=kernel keeps it): the\n\
         # network stack that runs as a process, its driver too.\n\
         exec = /usr/local/bin/eclipse-unet sunxi-gmac\n\
         instances = one\n\
         match = kind sunxi-gmac\n",
    ),
    (
        "virtio-blk",
        "# Virtio disks the kernel left to userspace (all of them but an\n\
         # aarch64 root disk). See /usr/local/bin/eclipse-udisk.\n\
         exec = /usr/local/bin/eclipse-udisk {kind} {index} /bin/udrv-virtio-blk\n\
         match = kind virtio-blk\n",
    ),
    (
        "nvme",
        "# NVMe controllers the kernel left to userspace (every one but the\n\
         # root's on an installed machine). See /usr/local/bin/eclipse-udisk.\n\
         exec = /usr/local/bin/eclipse-udisk {kind} {index} /bin/udrv-nvme\n\
         match = kind nvme\n",
    ),
    (
        "ahci",
        "# AHCI controllers the kernel left to userspace, every SATA disk on\n\
         # each. See /usr/local/bin/eclipse-udisk.\n\
         exec = /usr/local/bin/eclipse-udisk {kind} {index} /bin/udrv-ahci\n\
         match = kind ahci\n",
    ),
    (
        "hda",
        "# Intel HD Audio controllers the kernel left to userspace: the\n\
         # board's and the HDMI audio of a GPU, each served as a card of\n\
         # /dev/snd and /dev/dsp. See tools/eclipse-udrivers (udrv-hda).\n\
         exec = /bin/udrv-hda {index}\n\
         match = kind hda\n",
    ),
    (
        "xhci",
        "# xHCI USB controllers the kernel left to userspace (uxhci=kernel\n\
         # keeps them): the keyboards and pointers on each, served as\n\
         # /dev/input/event*, its hubs and its disks. See udrv-xhci.\n\
         exec = /bin/udrv-xhci {index}\n\
         match = kind xhci\n",
    ),
    (
        "virtio-input",
        "# Virtio input devices (the kernel has no driver for them), each\n\
         # served as /dev/input/eventK. See udrv-virtio-input.\n\
         exec = /bin/udrv-virtio-input {index}\n\
         match = kind virtio-input\n",
    ),
    (
        "virtio-console",
        "# The virtio console the kernel left to userspace (uconsole=kernel\n\
         # keeps it), served as /dev/hvc0: the first one only.\n\
         exec = /bin/udrv-virtio-console {index}\n\
         instances = one\n\
         match = kind virtio-console\n",
    ),
    (
        "virtio-gpu",
        "# The virtio GPU the kernel left to userspace (uvgpu=kernel keeps\n\
         # it): it shows the display the kernel lends it. The first only.\n\
         exec = /bin/udrv-virtio-gpu {index}\n\
         instances = one\n\
         match = kind virtio-gpu\n",
    ),
    (
        "ps2",
        "# The PC's i8042 when the kernel left it to userspace: one process\n\
         # for its keyboard and its mouse, two /dev/input/eventK.\n\
         exec = /bin/udrv-ps2\n\
         instances = one\n\
         match = kind i8042\n\
         match = kind i8042-aux\n",
    ),
    (
        "nvidia",
        "# Every NVIDIA GPU the kernel left to userspace (udriver=nvidia@N):\n\
         # one process for all of them, a card per GPU and /dev/nvidia*.\n\
         # See /usr/local/bin/eclipse-unvidia and tools/udrv-nvidia.\n\
         exec = /usr/local/bin/eclipse-unvidia\n\
         instances = one\n\
         log = /tmp/unvidia.log\n\
         match = kind nvidia\n",
    ),
];

fn write_driver_manifests(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    for (name, text) in DRIVER_MANIFESTS {
        fs::write(dir.join(format!("{name}.driver")), text).unwrap();
    }
}
