//! Devices the kernel leaves to a userspace driver.
//!
//! `udriver=e1000e@N` on the command line keeps the kernel's hands off the
//! `N`th e1000e it finds (counting from 0, in probe order): it is not
//! initialised, not registered, and its window and interrupt line are
//! recorded here instead. `udriver=virtio-net@N` does the same for a virtio
//! network card, which the kernel has no driver for at all: without the
//! reservation it is simply not looked at. Several devices
//! are named with commas: `udriver=virtio-blk@1,virtio-net@0`. A process can then claim
//! it and drive it from userspace (`eclipse_device_claim` in the loader's
//! Zircon gateway). One process at a time: the device goes back when its
//! driver dies, reset, and the next process to ask gets it.
//!
//! The count is per kind and runs across every bus the kernel probes, so
//! `virtio-blk@1` is "the second virtio disk" whatever the transport. The
//! kernel takes every device it has a driver for unless the command line
//! says otherwise, as it always has. A virtio network card is one it has
//! none for, so the first of them is left to userspace without a word
//! ([`wanted`]): there it is the card of the network stack that runs as a
//! process, where otherwise it would be nobody's.
//!
//! Every disk goes to userspace, named or not: the kernel has no driver for
//! an NVMe or an AHCI controller ([`crate::pci_disks`]), and drives one
//! virtio disk only, the root of an aarch64 machine with no initrd
//! ([`keep_boot_disk`]). Everywhere else the root comes from the initrd. And the first three HD Audio controllers that
//! are not a GPU's, and the HDMI audio of the GPU driving the monitor, go
//! unasked ([`leave_first_hda`]), on every boot with a gateway; the first
//! eight xHCI controllers too ([`leave_xhci`]). And
//! the first four virtio input devices and the PC's i8042 ([`leave_input`]),
//! whose events reach the consoles and `/sys` from their drivers too: the
//! kernel has no driver for either.
//!
//! Any other PCI function is named by its identity instead of a kind:
//! `udriver=pci-14c3-0616@0` keeps the kernel's hands off the first function
//! whose vendor is `14c3` and device `0616` (four hex digits each, counting
//! per identity in probe order), whether or not the kernel has a driver for
//! it ([`reserve_pci_by_id`]). It is how a driver installed later reaches a
//! device none of the kinds above covers. The kernel knows no way to stop
//! such a device, so when its driver dies it stays out of use until the
//! next boot ([`UserDevice::reset`]).

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use spin::{Mutex, Once};

pub mod window;

/// A virtio block device.
pub const VIRTIO_BLK: &str = "virtio-blk";
/// A virtio network card.
pub const VIRTIO_NET: &str = "virtio-net";
/// An Intel e1000e network card (QEMU's 82574, an 82583, a PCH part such
/// as an I219): the first four are userspace's on x86_64
/// ([`E1000E_UNASKED_MAX`]) unless the boot says `unetcard=kernel`, the
/// others only if `udriver=e1000e@N` asks.
pub const E1000E: &str = "e1000e";
/// An NVMe controller, always left to userspace: the kernel has no
/// driver for it.
pub const NVME: &str = "nvme";
/// An AHCI (SATA) controller, with every disk on its ports, always left
/// to userspace: the kernel has no driver for it.
pub const AHCI: &str = "ahci";
/// A virtio input device (keyboard, mouse, tablet), always left to
/// userspace: the kernel has no driver for it. Its driver in userspace
/// serves it as `/dev/input/event*`.
pub const VIRTIO_INPUT: &str = "virtio-input";
/// The keyboard port of the PC's i8042 (PS/2) controller, always left to
/// userspace with the rest of the controller, this and [`I8042_AUX`], to
/// one driver there: the kernel has no driver for it.
pub const I8042: &str = "i8042";
/// The aux (mouse) port of the same controller: its own interrupt line,
/// the same two I/O ports.
pub const I8042_AUX: &str = "i8042-aux";
/// An Intel HD Audio controller, with every codec behind it, which the
/// kernel drives itself unless `udriver=hda@N` asks for it: its driver in
/// userspace serves it as `/dev/dsp`.
pub const HDA: &str = "hda";
/// An xHCI USB controller, with every device on its ports: the first eight
/// are userspace's unless the boot says `uxhci=kernel` ([`leave_xhci`]), or
/// names `udriver=xhci@N` itself. Its driver in userspace serves the
/// keyboards and pointers on it as `/dev/input/eventN`, its disks as `sdX`.
pub const XHCI: &str = "xhci";
/// A PCI function named by its identity, `pci-VVVV-DDDD@N`: see
/// [`parse_pci_spec`]. Not one of [`KINDS`]: it is counted per identity.
pub const PCI: &str = "pci";
/// An NVIDIA GPU (vendor `10de`, a display controller), which the kernel
/// drives itself unless `udriver=nvidia@N` asks for it: its driver in
/// userspace (`tools/udrv-nvidia`) is the kernel's own, linked into a
/// process, and reaches every memory BAR and the configuration space
/// ([`UserDevice::pci`]).
pub const NVIDIA: &str = "nvidia";
/// An AMD PCnet network card (QEMU's `pcnet`, VirtualBox's default): the
/// first one is userspace's on x86_64, as the first e1000e is, when the
/// machine has neither a virtio card nor an e1000e for the stack process
/// and the boot does not say `unetcard=kernel`; the others only if
/// `udriver=pcnet@N` asks. Its window is its memory BAR (BAR 1).
pub const PCNET: &str = "pcnet";
/// A virtio console (QEMU `virtconsole`, on the virtio-mmio bank of the
/// `virt` machines): userspace's unless the boot says `uconsole=kernel`
/// ([`leave_console`]). Its driver there serves it as `/dev/hvc0`.
pub const VIRTIO_CONSOLE: &str = "virtio-console";
/// A virtio GPU (QEMU `virtio-gpu-device`, on the virtio-mmio bank of the
/// riscv64 `virt` machine): userspace's unless the boot says `uvgpu=kernel`
/// ([`leave_virtio_gpu`]). Its driver there scans out a framebuffer the
/// kernel lends it, which is the kernel's display.
pub const VIRTIO_GPU: &str = "virtio-gpu";
/// Broadcom's GENET v5, the Ethernet of the Raspberry Pi 4 (devicetree
/// `brcm,bcm2711-genet-v5`): userspace's unless the boot says
/// `ugenet=kernel` ([`leave_genet`]). The network stack that runs as a
/// process drives it (`card=genet`). Its window is the node's `reg`
/// ([`Transport::Mmio`]), what the devicetree says of it beside in
/// [`genet_facts`].
pub const GENET: &str = "genet";
/// A Cadence GEM (devicetree `cdns,macb`), the Ethernet in the Raspberry Pi
/// 5's RP1: userspace's unless the boot says `umacb=kernel`
/// ([`leave_macb`]). The network stack that runs as a process drives it
/// (`card=macb`); what the tree says of it is in [`macb_facts`].
pub const MACB: &str = "macb";
/// The GMAC of an Allwinner D1 (devicetree `allwinner,sunxi-gmac`), with
/// its RTL8211F PHY: userspace's unless the boot says `ugmac=kernel`
/// ([`leave_sunxi_gmac`]). The kernel puts the board's pins, clocks and PHY
/// reset in order before it leaves it ([`reserve_sunxi_gmac`]); the network
/// stack that runs as a process drives the MAC (`card=sunxi-gmac`).
pub const SUNXI_GMAC: &str = "sunxi-gmac";
/// The kinds that can be reserved.
const KINDS: [&str; 17] = [
    VIRTIO_BLK,
    VIRTIO_NET,
    E1000E,
    NVME,
    AHCI,
    VIRTIO_INPUT,
    I8042,
    I8042_AUX,
    HDA,
    XHCI,
    NVIDIA,
    PCNET,
    VIRTIO_CONSOLE,
    VIRTIO_GPU,
    GENET,
    MACB,
    SUNXI_GMAC,
];

/// How the device is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// Legacy virtio over MMIO (spec 1.1 §4.2): the whole register window.
    VirtioMmio,
    /// Modern virtio over PCI (spec 1.1 §4.1): the window is the memory
    /// BAR holding all four structures, at these offsets in it.
    VirtioPci {
        /// `VIRTIO_PCI_CAP_COMMON_CFG`.
        common: u32,
        /// `VIRTIO_PCI_CAP_NOTIFY_CFG`.
        notify: u32,
        /// `VIRTIO_PCI_CAP_ISR_CFG`.
        isr: u32,
        /// `VIRTIO_PCI_CAP_DEVICE_CFG`.
        device: u32,
        /// `notify_off_multiplier`.
        notify_multiplier: u32,
    },
    /// A PCI function that is not virtio: the window is its first memory
    /// BAR, the registers as its datasheet lays them out.
    Pci,
    /// I/O ports, x86's: the window is `size` ports from port `paddr`, which
    /// the kernel reads and writes for the driver ([`UserDevice::port_in`]),
    /// a process having no way of its own. No memory goes with it.
    Ports,
    /// A devicetree device that is not virtio: the window is its `reg`, the
    /// registers as its datasheet lays them out. `facts` are what the tree
    /// says of it that its driver cannot read anywhere else, two words in
    /// the kind's own layout ([`genet_facts`]); the claim hands them over.
    Mmio { facts: [u64; 2] },
}

/// A device reserved for userspace.
#[derive(Debug)]
pub struct UserDevice {
    /// The kind, as the command line names it.
    pub kind: &'static str,
    /// Its place among the devices of its kind (the `N` of `kind@N`).
    pub index: usize,
    /// How its registers are laid out.
    pub transport: Transport,
    /// Physical address of its register window.
    pub paddr: usize,
    /// Size of that window, in bytes.
    pub size: usize,
    /// Its interrupt, as the number its controller's `IrqScheme` takes,
    /// when known: the line on a GIC or PLIC, the vector of an MSI on x86.
    pub irq: Option<usize>,
    /// Where the kernel itself reaches that window, when the bus that found
    /// the device mapped it. Only [`reset`](Self::reset) goes through it.
    pub vaddr: Option<usize>,
    /// A PCI function's identity, `vendor << 16 | device`, for a driver
    /// that drives more than one part (the e1000e's); 0 when not known or
    /// not asked for. The claim hands it over ([`reserve_pci_if`]).
    pub pci_id: u32,
    /// Where a PCI function is and every memory BAR it has, for a driver
    /// that reaches more of it than one window ([`PciPlace`]): set for
    /// [`NVIDIA`] and the functions named by identity, `None` otherwise.
    pub pci: Option<PciPlace>,
    claimed: AtomicBool,
    /// Pulled out with its card ([`gone_at`]): no claim is given and no
    /// reset is done, since another card may have its addresses by then.
    gone: AtomicBool,
}

/// A PCI function's place on the bus and its memory BARs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PciPlace {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
    /// Each BAR by its number: the physical address and length of a memory
    /// BAR, `(0, 0)` for an I/O BAR, the upper half of a 64-bit one, or
    /// none.
    pub bars: [(usize, usize); 6],
    /// Its identity, `vendor << 16 | device`, as the bus read it; 0 when
    /// not known.
    pub id: u32,
    /// Its class code, `class << 16 | subclass << 8 | prog_if`.
    pub class: u32,
}

/// Whether `width` bytes at `offset` are an access the configuration space
/// takes: 1, 2 or 4 bytes, aligned to them, in its first 256 bytes.
///
/// The offset comes from a driver in a process, straight off a syscall, so
/// the end of the access is not added up: `offset + width` wraps round for
/// an offset near the end of memory, and `usize::MAX` then reads as an
/// offset inside the space (and panics a kernel built with overflow checks
/// on). `256 - width` never underflows, `width` being 1, 2 or 4.
fn in_space(offset: usize, width: usize) -> bool {
    matches!(width, 1 | 2 | 4) && offset.is_multiple_of(width) && offset <= 256 - width
}

/// Why a write to a function's configuration space was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigRefused {
    /// Outside the space, or not aligned to its width.
    Range,
    /// A register only the kernel sets: the identity, the BARs, the
    /// expansion ROM, the bus numbers. Moving a BAR would point the
    /// device at memory the driver was never given.
    Kernel,
    /// There is no configuration space to reach on this machine.
    NotHere,
}

/// One access to configuration space at a time, of those the kernel makes
/// for the drivers that are processes: a read-modify-write of a driver's,
/// or a bridge reset with its restore, is several accesses that another
/// driver's must not fall between. Each single address-and-data pair is
/// kept whole for the whole kernel by `crate::bus::pci::cf8`, which every
/// access here also goes through.
#[cfg(target_arch = "x86_64")]
static CONFIG_ACCESS: lock::Mutex<()> = lock::Mutex::new(());

/// How long a bus a driver asked to reset stays in reset: what the
/// kernel's NVIDIA driver held it (PCI asks for 1 ms).
#[cfg(target_arch = "x86_64")]
const RESET_HOLD_US: u64 = 5_000;

/// Wait that long, with no lock held.
#[cfg(target_arch = "x86_64")]
fn reset_hold() {
    // SAFETY: the kernel's clock.
    let now = || unsafe { crate::bus::drivers_timer_now_as_micros() };
    let start = now();
    while now().wrapping_sub(start) < RESET_HOLD_US {
        core::hint::spin_loop();
    }
}

impl PciPlace {
    /// Whether the driver may write `width` bytes at `offset`: the command
    /// and status registers, the cache line, the latency and interrupt
    /// fields, and everything from the capabilities on (power management,
    /// MSI, PCI Express), as Linux's `pci_user_write_config_*` lets a
    /// driver; never the identity, the BARs or the ROM.
    pub fn may_write(offset: usize, width: usize) -> Result<(), ConfigRefused> {
        if !in_space(offset, width) {
            return Err(ConfigRefused::Range);
        }
        let end = offset + width;
        let kernels = [
            (0x00, 0x04),
            (0x08, 0x0c),
            (0x0e, 0x0f),
            (0x10, 0x34),
            (0x34, 0x3c),
        ];
        if kernels.iter().any(|&(a, b)| offset < b && a < end) {
            return Err(ConfigRefused::Kernel);
        }
        Ok(())
    }

    fn loc(&self) -> pci::Location {
        pci::Location {
            bus: self.bus,
            device: self.device,
            function: self.function,
        }
    }

    /// `width` bytes (1, 2 or 4) of the configuration space at `offset`,
    /// which must be aligned to them. `None` outside the 256 bytes every
    /// machine here reaches, or on a machine with no PCI.
    pub fn config_read(&self, offset: usize, width: usize) -> Option<u32> {
        Self::config_read_at((self.bus, self.device, self.function), offset, width)
    }

    /// [`Self::config_read`] of the function at `(bus, device, function)`,
    /// any function of the machine, for a driver that holds one of them: a
    /// slot with nothing in it reads all ones, as on the bus. The kernel's
    /// NVIDIA driver reads its GPU's root port and the bridges on the way
    /// (`crate::bus::pci::upstream`), and the RM the chipset; a driver in a
    /// process saw none of them. Reading configuration space changes
    /// nothing, so it is not kept to the function held; writing is
    /// ([`Self::config_write`], [`Self::bridge_control_write`]).
    pub fn config_read_at(
        (bus, device, function): (u8, u8, u8),
        offset: usize,
        width: usize,
    ) -> Option<u32> {
        if !in_space(offset, width) || device >= 32 || function >= 8 {
            return None;
        }
        #[cfg(target_arch = "x86_64")]
        {
            use crate::bus::pci::{PortOpsImpl, PCI_ACCESS};
            let loc = pci::Location {
                bus,
                device,
                function,
            };
            let _one = CONFIG_ACCESS.lock();
            // SAFETY: a read of configuration space, which answers all
            // ones where there is no function.
            let word = unsafe { PCI_ACCESS.read32(&PortOpsImpl, loc, (offset & !3) as u16) };
            let shift = (offset & 3) * 8;
            let mask = if width == 4 {
                u32::MAX
            } else {
                (1 << (width * 8)) - 1
            };
            Some((word >> shift) & mask)
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = bus;
            None
        }
    }

    /// Write Bridge Control of the bridge at `bridge` for this function's
    /// driver: VGA Enable, and Secondary Bus Reset on a bridge that leads
    /// only to this function's device; every other bit stays. The reset
    /// is a pulse: held 5 ms and taken off before this returns
    /// (`crate::bus::pci::upstream::bridge_control_pulsed`). What the
    /// register holds afterwards.
    pub fn bridge_control_write(
        &self,
        (bus, device, function): (u8, u8, u8),
        value: u16,
    ) -> Result<u16, ConfigRefused> {
        if device >= 32 || function >= 8 {
            return Err(ConfigRefused::Range);
        }
        #[cfg(target_arch = "x86_64")]
        {
            use crate::bus::pci::{upstream, PortOpsImpl, PCI_ACCESS};
            let bridge = pci::Location {
                bus,
                device,
                function,
            };
            // SAFETY: configuration space; what is written is decided by
            // `upstream::bridge_control_write`.
            unsafe {
                upstream::bridge_control_pulsed(
                    &PortOpsImpl,
                    PCI_ACCESS,
                    bridge,
                    self.loc(),
                    value,
                    || CONFIG_ACCESS.lock(),
                    reset_hold,
                )
            }
            .map_err(|_| ConfigRefused::Kernel)
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = (self.loc(), bus, value);
            Err(ConfigRefused::NotHere)
        }
    }

    /// Write this function's memory BARs again, as the kernel recorded
    /// them: what its driver asks for after the bus reset it asked for
    /// (`crate::bus::pci::upstream::restore_bars`).
    pub fn restore_bars(&self) -> Result<(), ConfigRefused> {
        #[cfg(target_arch = "x86_64")]
        {
            use crate::bus::pci::{upstream, PortOpsImpl, PCI_ACCESS};
            let bars = self.bars.map(|(paddr, _)| paddr);
            let _one = CONFIG_ACCESS.lock();
            // SAFETY: the BARs of this function, to the values the bus scan
            // found in them.
            unsafe { upstream::restore_bars(&PortOpsImpl, PCI_ACCESS, self.loc(), &bars) };
            Ok(())
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = self.loc();
            Err(ConfigRefused::NotHere)
        }
    }

    /// Write `width` bytes of `value` at `offset`, when [`Self::may_write`]
    /// lets a driver.
    pub fn config_write(
        &self,
        offset: usize,
        width: usize,
        value: u32,
    ) -> Result<(), ConfigRefused> {
        Self::may_write(offset, width)?;
        #[cfg(target_arch = "x86_64")]
        {
            use crate::bus::pci::{PortOpsImpl, PCI_ACCESS};
            let at = (offset & !3) as u16;
            let shift = (offset & 3) * 8;
            let mask = if width == 4 {
                u32::MAX
            } else {
                ((1u32 << (width * 8)) - 1) << shift
            };
            let _one = CONFIG_ACCESS.lock();
            // SAFETY: a read-modify-write of the dword holding registers
            // [`Self::may_write`] let through. The status register's bits
            // are cleared by writing ones, so a byte or a word written next
            // to it writes zeros there, which leaves them as they are.
            unsafe {
                let old = PCI_ACCESS.read32(&PortOpsImpl, self.loc(), at);
                let old = if at == 0x04 && width < 4 {
                    old & 0x0000_ffff
                } else {
                    old
                };
                let new = (old & !mask) | ((value << shift) & mask);
                PCI_ACCESS.write32(&PortOpsImpl, self.loc(), at, new);
            }
            Ok(())
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = (self.loc(), value);
            Err(ConfigRefused::NotHere)
        }
    }
}

/// The command register, and its bus master and INTx disable bits; the
/// status register's "has a capability list" bit, as a bit of the dword at
/// [`PCI_COMMAND`]; the capability pointer; MSI's and MSI-X's capability
/// ids and, in the dword at the capability, their enable bits (MSI-X's
/// function mask too).
const PCI_COMMAND: u16 = 0x04;
const PCI_COMMAND_MASTER: u32 = 1 << 2;
const PCI_COMMAND_INTX_DISABLE: u32 = 1 << 10;
const PCI_STATUS_CAP_LIST: u32 = 1 << (16 + 4);
const PCI_CAPABILITY_LIST: u16 = 0x34;
const PCI_CAP_ID_MSI: u32 = 0x05;
const PCI_CAP_ID_MSIX: u32 = 0x11;
const PCI_MSI_ENABLE: u32 = 1 << 16;
const PCI_MSIX_ENABLE: u32 = 1 << 31;
const PCI_MSIX_MASKALL: u32 = 1 << 30;

/// Take a PCI function off the bus as far as its configuration space can:
/// bus mastering off (no DMA, and no MSI, which is a memory write), INTx
/// disabled, MSI and MSI-X off (MSI-X with every vector masked as well).
/// What a function its driver left running is put through when it could
/// not be reset: whatever it was told to read or write, it no longer can.
/// Its BARs and the rest stay as they were. `read32` and `write32` reach
/// the dword at an offset. Whether bus mastering reads back off; `false`
/// for a function that is gone (all ones), which nothing is written to.
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
pub(crate) fn quiesce_function(
    read32: impl Fn(u16) -> u32,
    mut write32: impl FnMut(u16, u32),
) -> bool {
    let cmd = read32(PCI_COMMAND);
    if cmd == u32::MAX {
        return false;
    }
    // The status half is written zero: its bits are cleared by writing
    // ones, and none is meant to be.
    write32(
        PCI_COMMAND,
        (cmd & 0xffff & !PCI_COMMAND_MASTER) | PCI_COMMAND_INTX_DISABLE,
    );
    if cmd & PCI_STATUS_CAP_LIST != 0 {
        let mut at = (read32(PCI_CAPABILITY_LIST) & 0xfc) as u16;
        // Bounded: a list that loops (a broken or dying function) is
        // walked no further than the 48 capabilities 256 bytes hold.
        for _ in 0..48 {
            if at < 0x40 {
                break;
            }
            let dw = read32(at);
            if dw == u32::MAX {
                break;
            }
            // The id and the next pointer, in the low half, are read-only:
            // the dword is written back with only the enable bits changed.
            match dw & 0xff {
                PCI_CAP_ID_MSI => write32(at, dw & !PCI_MSI_ENABLE),
                PCI_CAP_ID_MSIX => write32(at, (dw & !PCI_MSIX_ENABLE) | PCI_MSIX_MASKALL),
                _ => {}
            }
            at = ((dw >> 8) & 0xfc) as u16;
        }
    }
    read32(PCI_COMMAND) & PCI_COMMAND_MASTER == 0
}

/// What a bus knows of a device it hands over beyond its window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Wiring {
    /// See [`UserDevice::irq`].
    pub irq: Option<usize>,
    /// See [`UserDevice::vaddr`].
    pub vaddr: Option<usize>,
}

/// `Status` in a virtio-mmio window (spec 1.1 §4.2.2), legacy or not.
const MMIO_STATUS: usize = 0x70;
/// `device_status` in the common configuration structure of virtio over
/// PCI (spec 1.1 §4.1.4.3).
const PCI_DEVICE_STATUS: usize = 0x14;
/// How many times the status is read back after a reset before the device
/// is given up on. The spec asks the driver to wait for the zero (§4.1.4.3.2);
/// QEMU answers it on the first read.
const RESET_READS: usize = 1000;
/// An e1000e's registers (82574 datasheet §10.2): `CTRL`, `RCTL`, `TCTL`
/// and `IMC`, by byte offset, and the bit of `CTRL` that resets the MAC.
const E1000E_CTRL: usize = 0x0000;
const E1000E_IMC: usize = 0x00d8;
const E1000E_RCTL: usize = 0x0100;
const E1000E_TCTL: usize = 0x0400;
const E1000E_CTRL_RST: u32 = 1 << 26;
/// How far into its window the registers above go.
const E1000E_RESET_SPAN: usize = E1000E_TCTL + 4;
/// How long an e1000e is left alone after its reset is asked for, and how
/// long it has, from then, to say it is done: microseconds.
const E1000E_RESET_SETTLE_US: u64 = 20_000;
const E1000E_RESET_WAIT_US: u64 = 1_000_000;
/// A PCnet's ports in its memory window, 16-bit mode: data, address and
/// reset; `CSR0` reads `STOP` alone after a reset.
const PCNET_RDP: usize = 0x10;
const PCNET_RAP: usize = 0x12;
const PCNET_RESET: usize = 0x14;
const PCNET_CSR0_STOP: u16 = 1 << 2;
const PCNET_RESET_SPAN: usize = PCNET_RESET + 2;
/// An NVMe controller's registers (NVMe 1.4 §3.1): `CC` and `CSTS`, by
/// byte offset, and the bit of each that enables it and says it is ready.
const NVME_CC: usize = 0x14;
const NVME_CSTS: usize = 0x1c;
const NVME_CC_EN: u32 = 1;
const NVME_CSTS_RDY: u32 = 1;
/// `CSTS.CFS`: the controller says it has failed, and a shutdown asked of
/// it may never end (§3.1.6): the reset is what is left.
const NVME_CSTS_CFS: u32 = 1 << 1;
/// `CC.SHN` (§3.1.5), and its "normal shutdown"; `CSTS.SHST` (§3.1.6),
/// and its "shutdown processing complete".
const NVME_CC_SHN: u32 = 3 << 14;
const NVME_CC_SHN_NORMAL: u32 = 1 << 14;
const NVME_CSTS_SHST: u32 = 3 << 2;
const NVME_CSTS_SHST_DONE: u32 = 2 << 2;
/// How many times `CSTS` is read back for the shutdown to be done. A real
/// SSD takes from milliseconds to about a second; the wait is best effort,
/// and bounded: it runs when a driver dies and on the way to a reboot.
const NVME_SHUTDOWN_READS: usize = 4_000_000;
/// How many times `CSTS` is read back after `CC.EN` is cleared. A real
/// controller may take up to `CAP.TO` half-seconds; QEMU's is done at once.
const NVME_RESET_READS: usize = 1_000_000;
/// The i8042's two ports: data at `0x60`, status and commands at `0x64`,
/// and the bit of the status that says the controller has not yet taken
/// the last byte written to it.
pub const I8042_PORT: usize = 0x60;
pub const I8042_SPAN: usize = 5;
const I8042_STATUS: usize = 4;
const I8042_INPUT_FULL: u32 = 1 << 1;
/// The ISA lines of its two ports.
pub const I8042_KBD_IRQ: usize = 1;
pub const I8042_AUX_IRQ: usize = 12;
/// An AHCI controller's global control register (AHCI 1.3.1 §3.1.2) and
/// its HBA reset bit, which the controller clears when it is done.
const AHCI_GHC: usize = 0x04;
const AHCI_GHC_HR: u32 = 1;
/// An HDA controller's capabilities, the run bytes of its two command
/// rings, its stream descriptors (0x20 bytes each, control byte first) and
/// its global control register with the controller reset bit, which reads
/// 0 once the controller is in reset (HDA 1.0a §3.3).
const HDA_GCAP: usize = 0x00;
const HDA_GCTL: usize = 0x08;
const HDA_GCTL_CRST: u32 = 1;
const HDA_CORBCTL: usize = 0x4c;
const HDA_RIRBCTL: usize = 0x5c;
const HDA_SD_BASE: usize = 0x80;
const HDA_SD_LEN: usize = 0x20;
/// An xHCI controller's capability length (the operational registers
/// follow), its command register with the run/stop and reset bits, and its
/// status register, whose halted bit is set once the controller has
/// stopped (xHCI 1.2 §5.4.1, §5.4.2).
const XHCI_CAPLENGTH: usize = 0x00;
const XHCI_USBCMD: usize = 0x00;
const XHCI_USBSTS: usize = 0x04;
const XHCI_CMD_RUN: u32 = 1;
const XHCI_CMD_RESET: u32 = 1 << 1;
const XHCI_CMD_INTE: u32 = 1 << 2;
const XHCI_STS_HALTED: u32 = 1;

/// A GENET's registers (as `net::genet` has them): the control words of its
/// receive and transmit DMA and their enable bit, the UMAC's command word
/// and its two enable bits, and the two interrupt blocks with their mask
/// and clear words.
const GENET_RDMA_CTRL: usize = 0x2000 + 256 * 12 + 0x40 * 17 + 0x04;
const GENET_TDMA_CTRL: usize = 0x4000 + 256 * 12 + 0x40 * 17 + 0x04;
const GENET_DMA_EN: u32 = 1;
const GENET_UMAC_CMD: usize = 0x0808;
const GENET_CMD_RX_TX: u32 = 0b11;
const GENET_INTRL2_0: usize = 0x0200;
const GENET_INTRL2_1: usize = 0x0240;
const GENET_INTRL2_CLEAR: usize = 0x08;
const GENET_INTRL2_MASK_SET: usize = 0x10;
const GENET_RESET_SPAN: usize = GENET_TDMA_CTRL + 4;

/// What the devicetree says of a GENET, as its claim hands it over: the
/// first word its address (`mac`, the six bytes from the most significant
/// down, in bits 0 to 47) with bit 48 set when there is one; the second its
/// PHY's address on the MDIO bus (bits 0 to 7, `0xff` when the tree names
/// none and the driver is to look), and bit 8 set when the board, not the
/// MAC, puts in the RGMII delay (`phy-mode` `rgmii` or `rgmii-rxid`).
pub fn genet_facts(mac: Option<[u8; 6]>, phy: Option<u8>, id_mode_dis: bool) -> [u64; 2] {
    let mac = mac.map_or(0, |m| {
        m.iter().fold(0u64, |w, b| w << 8 | *b as u64) | 1 << 48
    });
    let phy = phy.map_or(0xff, |p| p as u64) | (id_mode_dis as u64) << 8;
    [mac, phy]
}

/// A GEM's network control register and its receive and transmit enable
/// bits, and its interrupt disable register (as `net::macb` has them).
const MACB_NCR: usize = 0x000;
const MACB_NCR_RE_TE: u32 = 0b1100;
const MACB_IDR: usize = 0x02C;
const MACB_RESET_SPAN: usize = MACB_IDR + 4;

/// What the devicetree says of a GEM, as its claim hands it over: the first
/// word its address, as in [`genet_facts`]; the second its `pclk` in hertz
/// (`clock-frequency`), which sets the MDIO clock's divisor.
pub fn macb_facts(mac: Option<[u8; 6]>, pclk_hz: u32) -> [u64; 2] {
    [genet_facts(mac, None, false)[0], pclk_hz as u64]
}

/// Whether the GEM goes unasked: see [`leave_macb`].
static MACB_UNASKED: AtomicBool = AtomicBool::new(false);

/// Leave the first GEM to the network stack that runs as a process, which
/// drives it, unless the boot says `umacb=kernel` (`user` false). Before
/// the buses are probed.
pub fn leave_macb(user: bool) {
    if user {
        info!("udriver: the first GEM (macb) is for userspace");
        MACB_UNASKED.store(true, Ordering::Release);
    }
}

/// A bus found a GEM: count it, and answer whether it is left to
/// userspace, in which case the caller must not touch it.
pub fn reserve_macb(paddr: usize, size: usize, facts: [u64; 2], wiring: Wiring) -> bool {
    reserve_if(MACB, true, Transport::Mmio { facts }, paddr, size, || {
        wiring
    })
}

/// A D1 GMAC's transmit and receive control registers, their enable bits
/// (`CTL0`: the MAC; `CTL1`: the DMA) and its interrupt enable register
/// (as `net::realtek::rtl8211f` has them).
const GMAC_INT_EN: usize = 0x0C;
const GMAC_TX_CTL0: usize = 0x10;
const GMAC_TX_CTL1: usize = 0x14;
const GMAC_RX_CTL0: usize = 0x24;
const GMAC_RX_CTL1: usize = 0x28;
const GMAC_CTL0_EN: u32 = 1 << 31;
const GMAC_CTL1_DMA_EN: u32 = 1 << 30;
const GMAC_RESET_SPAN: usize = GMAC_RX_CTL1 + 4;

/// What the kernel knows of a D1 GMAC, as its claim hands it over: its
/// address, in the first word as in [`genet_facts`]. The second is zero.
pub fn sunxi_gmac_facts(mac: [u8; 6]) -> [u64; 2] {
    [genet_facts(Some(mac), None, false)[0], 0]
}

/// Whether the D1's GMAC goes unasked: see [`leave_sunxi_gmac`].
static SUNXI_GMAC_UNASKED: AtomicBool = AtomicBool::new(false);

/// Leave the D1's GMAC to the network stack that runs as a process, which
/// drives it, unless the boot says `ugmac=kernel` (`user` false). Before
/// the buses are probed.
pub fn leave_sunxi_gmac(user: bool) {
    if user {
        info!("udriver: the GMAC (sunxi-gmac) is for userspace");
        SUNXI_GMAC_UNASKED.store(true, Ordering::Release);
    }
}

/// A bus found a D1 GMAC: count it, and answer whether it is left to
/// userspace, in which case the caller must not drive it. `board_up` puts
/// what is around the MAC in order (pins, clocks, the PHY's reset), which
/// a process has no window on; it runs only when the GMAC is left.
pub fn reserve_sunxi_gmac(
    paddr: usize,
    size: usize,
    facts: [u64; 2],
    wiring: Wiring,
    board_up: impl FnOnce(),
) -> bool {
    let left = reserve_if(
        SUNXI_GMAC,
        true,
        Transport::Mmio { facts },
        paddr,
        size,
        || wiring,
    );
    if left {
        board_up();
    }
    left
}

/// Whether the GENET goes unasked: see [`leave_genet`].
static GENET_UNASKED: AtomicBool = AtomicBool::new(false);

/// Leave the first GENET to the network stack that runs as a process,
/// which drives it, unless the boot says `ugenet=kernel` (`user` false),
/// where the kernel's driver keeps it and lends it to the stack. Before the
/// buses are probed.
pub fn leave_genet(user: bool) {
    if user {
        info!("udriver: the first GENET is for userspace");
        GENET_UNASKED.store(true, Ordering::Release);
    }
}

/// A bus found a GENET: count it, and answer whether it is left to
/// userspace, in which case the caller must not touch it.
pub fn reserve_genet(paddr: usize, size: usize, facts: [u64; 2], wiring: Wiring) -> bool {
    reserve_if(GENET, true, Transport::Mmio { facts }, paddr, size, || {
        wiring
    })
}

/// Every PCI function the bus found, with its memory BARs: what tells the
/// IOMMU which requester a reserved device is, whichever bus driver
/// reserved it (most record only a window, not where the function sits).
static PCI_FUNCTIONS: Mutex<Vec<PciPlace>> = Mutex::new(Vec::new());

/// The bus found `place`. Called for every function, before any driver
/// looks at it.
pub fn record_pci_function(place: PciPlace) {
    let mut all = PCI_FUNCTIONS.lock();
    if !all.contains(&place) {
        all.push(place);
    }
}

/// Every PCI function the bus found at the boot, and hot plug since, in
/// bus order: what `/sys/bus/pci` lists. A copy of the record and not a
/// scan of the bus: scanning sizes every BAR (all ones written into it and
/// back), which the boot does once, before any driver runs, and which must
/// not happen again under a driver that is using the BAR.
pub fn pci_functions() -> Vec<PciPlace> {
    let mut all = PCI_FUNCTIONS.lock().clone();
    all.sort_by_key(|p| (p.bus, p.device, p.function));
    all
}

/// The function the bus recorded at `bus:device.function`, if any.
pub fn pci_function_at(bus: u8, device: u8, function: u8) -> Option<PciPlace> {
    PCI_FUNCTIONS
        .lock()
        .iter()
        .copied()
        .find(|p| (p.bus, p.device, p.function) == (bus, device, function))
}

/// What is told of a device left to userspace that comes or goes after the
/// boot: the action (`add`, `remove`) and its line of `/proc/udevices`
/// ([`described`]). The Linux side makes a uevent of it, which is how init
/// learns to start or stop the device's driver.
pub type OnChange = fn(&str, &str);

static ON_CHANGE: Mutex<Option<OnChange>> = Mutex::new(None);

/// Say every change to `f` from now on.
pub fn set_on_change(f: OnChange) {
    *ON_CHANGE.lock() = Some(f);
}

fn changed(action: &str, dev: &UserDevice) {
    let Some(f) = *ON_CHANGE.lock() else {
        return;
    };
    let functions = PCI_FUNCTIONS.lock().clone();
    f(action, &describe(dev, &functions));
}

/// Told of each device [`gone_at`] takes from the list while it may still
/// be claimed, before the interrupts of its function go back to be the next
/// card's: whoever handed the device to a driver lets go of its line there.
pub type OnGone = fn(&UserDevice);

static ON_GONE: Mutex<Option<OnGone>> = Mutex::new(None);

/// Tell `f` of every device pulled out from now on.
pub fn set_on_gone(f: OnGone) {
    *ON_GONE.lock() = Some(f);
}

/// The PCI function at `bus:device.function` was pulled out: every device
/// left to userspace that is it (or has its window in one of its BARs) is
/// taken from the list, and can be claimed or reset no more. Their names,
/// as `/proc/udrivers` gave them.
pub fn gone_at(bus: u8, device: u8, function: u8) -> Vec<alloc::string::String> {
    let functions = PCI_FUNCTIONS.lock().clone();
    let here = |d: &UserDevice| {
        let place = d.pci.or_else(|| match d.transport {
            Transport::Pci | Transport::VirtioPci { .. } => function_with_bar(&functions, d.paddr),
            _ => None,
        });
        place.is_some_and(|p| (p.bus, p.device, p.function) == (bus, device, function))
    };
    let mut gone = Vec::new();
    RESERVED.lock().retain(|d| {
        if here(d) {
            d.gone.store(true, Ordering::Release);
            gone.push(d.clone());
            false
        } else {
            true
        }
    });
    let names = gone
        .iter()
        .map(|d| spec_name(d.kind, d.pci_id, d.index))
        .collect();
    for d in &gone {
        changed("remove", d);
    }
    let on_gone = *ON_GONE.lock();
    if let Some(f) = on_gone {
        for d in &gone {
            f(d);
        }
    }
    PCI_FUNCTIONS
        .lock()
        .retain(|p| (p.bus, p.device, p.function) != (bus, device, function));
    names
}

/// The buses on which the scan found a function, each once, in order.
pub fn pci_buses() -> Vec<u8> {
    let mut buses: Vec<u8> = PCI_FUNCTIONS.lock().iter().map(|p| p.bus).collect();
    buses.sort_unstable();
    buses.dedup();
    buses
}

/// The function among `functions` with a memory BAR holding `paddr`.
fn function_with_bar(functions: &[PciPlace], paddr: usize) -> Option<PciPlace> {
    functions.iter().copied().find(|place| {
        place
            .bars
            .iter()
            .any(|&(base, len)| len > 0 && paddr >= base && paddr - base < len)
    })
}

impl UserDevice {
    /// Where the device sits on the PCI bus, for the IOMMU: the place its
    /// claim carries, or else the function whose BAR holds its window.
    /// `None` for a device that is not PCI (virtio-mmio, the i8042), which
    /// no IOMMU here covers.
    pub fn pci_place(&self) -> Option<PciPlace> {
        if let Some(place) = self.pci {
            return Some(place);
        }
        match self.transport {
            Transport::Pci | Transport::VirtioPci { .. } => {
                function_with_bar(&PCI_FUNCTIONS.lock(), self.paddr)
            }
            Transport::VirtioMmio | Transport::Ports | Transport::Mmio { .. } => None,
        }
    }

    /// Take the device. Only one caller gets `true` until it is
    /// [released](Self::release): the device has one driver at a time.
    pub fn claim(&self) -> bool {
        if self.gone.load(Ordering::Acquire) {
            return false;
        }
        !self.claimed.swap(true, Ordering::AcqRel)
    }

    /// Whether a driver has taken it.
    pub fn is_claimed(&self) -> bool {
        self.claimed.load(Ordering::Acquire)
    }

    /// Tell an NVMe controller that runs that the power is about to go
    /// (`CC.SHN` = normal), and wait, bounded, for it to say it has put
    /// away what it kept in memory (`CSTS.SHST` = complete). After it the
    /// controller takes no more commands until it is reset. Whether it
    /// said so; `false` too for a controller that is not running (there is
    /// nothing to put away), is gone (it reads all ones), or is not NVMe.
    pub fn nvme_shutdown(&self) -> bool {
        let Some(vaddr) = self.vaddr else {
            return false;
        };
        if self.transport != Transport::Pci || self.kind != NVME || self.size < NVME_CSTS + 4 {
            return false;
        }
        let reg = |off: usize| (vaddr + off) as *mut u32;
        // SAFETY: `vaddr` is the bus's mapping of the `size` bytes of the
        // window, and both registers are inside it.
        unsafe {
            let cc = reg(NVME_CC).read_volatile();
            let csts = reg(NVME_CSTS).read_volatile();
            // A failed controller is not asked: it would only spend the whole
            // bounded wait below -- millions of reads of a register, seconds
            // on a real bus -- while the next driver's claim runs out of
            // patience and the disk's requests wait for a driver.
            if cc == u32::MAX
                || cc & NVME_CC_EN == 0
                || csts & NVME_CSTS_RDY == 0
                || csts & NVME_CSTS_CFS != 0
            {
                return false;
            }
            reg(NVME_CC).write_volatile(nvme_cc_shutdown(cc));
            (0..NVME_SHUTDOWN_READS)
                .any(|_| reg(NVME_CSTS).read_volatile() & NVME_CSTS_SHST == NVME_CSTS_SHST_DONE)
        }
    }

    /// Whether this is the GPU whose memory BAR holds the boot (UEFI)
    /// framebuffer: the one the screen shows, reset or not.
    pub fn holds_boot_framebuffer(&self) -> bool {
        #[cfg(target_arch = "x86_64")]
        let fb = crate::display::boot_fb_info().map(|(phys, ..)| phys as usize);
        #[cfg(not(target_arch = "x86_64"))]
        let fb: Option<usize> = None;
        self.kind == NVIDIA && bars_hold(self.pci.as_ref(), fb)
    }

    /// Reset an NVIDIA GPU left to userspace (PCIe FLR) before a warm
    /// reboot: its process may have brought its GSP-RM up, and a warm reset
    /// leaves that running, with WPR2 locked, for the firmware's POST to
    /// stall on. The kernel resets the GPUs its own driver brought up
    /// (`quiesce_for_reboot`); it cannot know whether a process did, and a
    /// reset of one it did not is only a GPU the POST starts from cold, as
    /// it would anyway. `false` for any other device, or a GPU that cannot.
    pub fn gpu_reset_for_reboot(&self) -> bool {
        let Some(place) = self.pci.filter(|_| self.kind == NVIDIA) else {
            return false;
        };
        #[cfg(target_arch = "x86_64")]
        {
            use crate::bus::pci::{PortOpsImpl, PCI_ACCESS};
            let loc = pci::Location {
                bus: place.bus,
                device: place.device,
                function: place.function,
            };
            // SAFETY: the configuration space of a function the bus found;
            // the machine resets right after, so nothing uses it again.
            unsafe {
                crate::bus::pci::flr::flr(&PortOpsImpl, PCI_ACCESS, loc, || {
                    crate::bus::drivers_timer_now_as_micros()
                })
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = place;
            false
        }
    }

    /// Stop the device: write zero to its status register, which is how a
    /// virtio device is reset (spec 1.1 §2.1.1), and wait for it to read
    /// back zero. From then on it touches none of the memory its queues
    /// named and raises no interrupt, until a driver sets it up again.
    ///
    /// An e1000e is stopped as its own driver stops it: every interrupt
    /// masked, receive and transmit off, then a MAC reset (`CTRL.RST`),
    /// which the card clears when it is done. Its rings are forgotten with
    /// it: the next driver programs them again.
    ///
    /// `false` when it cannot be done -- the kernel has no mapping of the
    /// window, the window is too short to hold the register, or the device
    /// never answered zero -- and then the device must be taken to be
    /// running still.
    pub fn reset(&self) -> bool {
        if self.gone.load(Ordering::Acquire) {
            return true;
        }
        if self.transport == Transport::Ports {
            return self.reset_ports();
        }
        let Some(vaddr) = self.vaddr else {
            return false;
        };
        match self.transport {
            Transport::VirtioMmio => {
                if self.size < MMIO_STATUS + 4 {
                    return false;
                }
                let status = (vaddr + MMIO_STATUS) as *mut u32;
                // SAFETY: `vaddr` is the bus's mapping of the `size` bytes
                // of the window, and the register is inside it.
                unsafe { status.write_volatile(0) };
                (0..RESET_READS).any(|_| unsafe { status.read_volatile() } == 0)
            }
            Transport::VirtioPci { common, .. } => {
                let at = common as usize + PCI_DEVICE_STATUS;
                if self.size <= at {
                    return false;
                }
                let status = (vaddr + at) as *mut u8;
                // SAFETY: as above; `common` was checked against the BAR
                // when the device was recorded.
                unsafe { status.write_volatile(0) };
                (0..RESET_READS).any(|_| unsafe { status.read_volatile() } == 0)
            }
            Transport::Pci if self.kind == E1000E => {
                if self.size < E1000E_RESET_SPAN {
                    return false;
                }
                let reg = |off: usize| (vaddr + off) as *mut u32;
                // SAFETY: as above; every register is inside the window.
                unsafe {
                    reg(E1000E_IMC).write_volatile(u32::MAX);
                    reg(E1000E_RCTL).write_volatile(0);
                    reg(E1000E_TCTL).write_volatile(0);
                    let ctrl = reg(E1000E_CTRL).read_volatile();
                    reg(E1000E_CTRL).write_volatile(ctrl | E1000E_CTRL_RST);
                }
                // Not read at once: a PCH part (an I219) is not to be
                // touched for a while after its reset (Linux waits 20 ms
                // before a read, which "hangs the hardware" sooner), and
                // takes milliseconds to clear the bit, where a thousand
                // reads in a row are one. Taken for not done, the card
                // would be kept from every driver until the next boot.
                // SAFETY: the kernel's clock.
                let now = || unsafe { crate::bus::drivers_timer_now_as_micros() };
                let start = now();
                while now().wrapping_sub(start) < E1000E_RESET_SETTLE_US {
                    core::hint::spin_loop();
                }
                let done = loop {
                    // SAFETY: as above.
                    if unsafe { reg(E1000E_CTRL).read_volatile() } & E1000E_CTRL_RST == 0 {
                        break true;
                    }
                    if now().wrapping_sub(start) >= E1000E_RESET_WAIT_US {
                        break false;
                    }
                    core::hint::spin_loop();
                };
                // The reset unmasks nothing, but leaves whatever the card
                // had raised: masked again, for the next driver to start
                // from silence.
                // SAFETY: as above.
                unsafe { reg(E1000E_IMC).write_volatile(u32::MAX) };
                done
            }
            Transport::Pci if self.kind == PCNET => {
                if self.size < PCNET_RESET_SPAN {
                    return false;
                }
                let reg = |off: usize| (vaddr + off) as *mut u16;
                // SAFETY: as above. A read of the reset port is the reset
                // (16-bit mode, which its driver keeps): the chip comes back
                // stopped, touching none of the memory its rings named.
                unsafe {
                    let _ = reg(PCNET_RESET).read_volatile();
                    reg(PCNET_RAP).write_volatile(0);
                }
                // SAFETY: as above.
                (0..RESET_READS)
                    .any(|_| unsafe { reg(PCNET_RDP).read_volatile() } == PCNET_CSR0_STOP)
            }
            Transport::Pci if self.kind == NVME => {
                if self.size < NVME_CSTS + 4 {
                    return false;
                }
                let reg = |off: usize| (vaddr + off) as *mut u32;
                // SAFETY: as above; both registers are inside the window.
                // Clearing `CC.EN` is the controller reset (§7.6.2): every
                // queue is gone and nothing more is read or written of the
                // memory they named.
                //
                // Before it, the orderly shutdown (§7.6.2 too): a
                // controller reset with no shutdown notice is, to the SSD,
                // the power lost. One with no DRAM keeps its mapping
                // tables then by scanning at the next start, and counts an
                // unsafe shutdown.
                self.nvme_shutdown();
                unsafe {
                    let cc = reg(NVME_CC).read_volatile();
                    reg(NVME_CC).write_volatile(cc & !(NVME_CC_EN | NVME_CC_SHN));
                }
                (0..NVME_RESET_READS)
                    .any(|_| unsafe { reg(NVME_CSTS).read_volatile() } & NVME_CSTS_RDY == 0)
            }
            Transport::Pci if self.kind == AHCI => {
                if self.size < AHCI_GHC + 4 {
                    return false;
                }
                let ghc = (vaddr + AHCI_GHC) as *mut u32;
                // SAFETY: as above. The HBA reset (§10.4.3) stops every port
                // and forgets their command lists: nothing more is read or
                // written of the memory they named.
                unsafe { ghc.write_volatile(ghc.read_volatile() | AHCI_GHC_HR) };
                (0..NVME_RESET_READS).any(|_| unsafe { ghc.read_volatile() } & AHCI_GHC_HR == 0)
            }
            Transport::Pci if self.kind == HDA => {
                if self.size < HDA_RIRBCTL + 1 {
                    return false;
                }
                // SAFETY: as above; every register written is inside the
                // window, which holds the stream descriptors GCAP counts.
                // Every DMA engine is stopped first, as the spec asks
                // before a reset: the rings and each stream, which then
                // read or write nothing more of the memory they named.
                unsafe {
                    let gcap = ((vaddr + HDA_GCAP) as *const u16).read_volatile() as usize;
                    let streams = ((gcap >> 12) & 0xf) + ((gcap >> 8) & 0xf) + ((gcap >> 3) & 0x1f);
                    ((vaddr + HDA_CORBCTL) as *mut u8).write_volatile(0);
                    ((vaddr + HDA_RIRBCTL) as *mut u8).write_volatile(0);
                    for n in 0..streams {
                        let ctl = HDA_SD_BASE + n * HDA_SD_LEN;
                        if ctl < self.size {
                            ((vaddr + ctl) as *mut u8).write_volatile(0);
                        }
                    }
                    let gctl = (vaddr + HDA_GCTL) as *mut u32;
                    gctl.write_volatile(gctl.read_volatile() & !HDA_GCTL_CRST);
                }
                let gctl = (vaddr + HDA_GCTL) as *const u32;
                // SAFETY: as above.
                (0..NVME_RESET_READS).any(|_| unsafe { gctl.read_volatile() } & HDA_GCTL_CRST == 0)
            }
            Transport::Pci if self.kind == XHCI => {
                // SAFETY: as above; the capability length is the first
                // byte of the window.
                let op = vaddr
                    + unsafe { ((vaddr + XHCI_CAPLENGTH) as *const u8).read_volatile() } as usize;
                if op + XHCI_USBSTS + 4 > vaddr + self.size {
                    return false;
                }
                let cmd = (op + XHCI_USBCMD) as *mut u32;
                let sts = (op + XHCI_USBSTS) as *const u32;
                // SAFETY: both registers are inside the window. Stopped,
                // the controller walks no ring and writes no event; then
                // it is reset, which forgets every ring and context the
                // driver gave it. The next driver waits for the reset to
                // end, as it would after a firmware's.
                unsafe {
                    cmd.write_volatile(cmd.read_volatile() & !(XHCI_CMD_RUN | XHCI_CMD_INTE));
                }
                // A controller that is gone (surprise-removed, or fallen off
                // the bus) reads all ones, halted bit included: that is no
                // controller that stopped, and it is not taken for one.
                let halted = (0..NVME_RESET_READS).any(|_| {
                    let s = unsafe { sts.read_volatile() };
                    s != u32::MAX && s & XHCI_STS_HALTED != 0
                });
                if halted {
                    // SAFETY: as above.
                    unsafe { cmd.write_volatile(XHCI_CMD_RESET) };
                }
                halted
            }
            // An NVIDIA GPU whose process died: a function level reset,
            // as before a warm reboot, so the next udrv-nvidia brings its
            // GSP-RM up from cold. Not the GPU that shows the boot
            // framebuffer: a reset would take the picture with it, and
            // nothing brings it back ([`holds_boot_framebuffer`]).
            Transport::Pci if self.kind == NVIDIA => {
                !self.holds_boot_framebuffer() && self.gpu_reset_for_reboot()
            }
            // A PCI function of a kind this does not know how to stop,
            // and one named by its identity (`pci-VVVV-DDDD@N`): it stays
            // out of use, with what it was given, until the next boot.
            Transport::Pci => false,
            Transport::Ports => self.reset_ports(),
            Transport::Mmio { .. } if self.kind == GENET => {
                if self.size < GENET_RESET_SPAN {
                    return false;
                }
                let reg = |off: usize| (vaddr + off) as *mut u32;
                // SAFETY: `vaddr` is the bus's mapping of the `size` bytes
                // of the window, and every register is inside it. The DMA
                // stops first, the MAC then, the interrupts last: nothing
                // the dead driver gave the MAC is read or written after.
                unsafe {
                    for ctrl in [GENET_RDMA_CTRL, GENET_TDMA_CTRL] {
                        let v = reg(ctrl).read_volatile();
                        reg(ctrl).write_volatile(v & !GENET_DMA_EN);
                    }
                    let cmd = reg(GENET_UMAC_CMD).read_volatile();
                    reg(GENET_UMAC_CMD).write_volatile(cmd & !GENET_CMD_RX_TX);
                    for block in [GENET_INTRL2_0, GENET_INTRL2_1] {
                        reg(block + GENET_INTRL2_MASK_SET).write_volatile(u32::MAX);
                        reg(block + GENET_INTRL2_CLEAR).write_volatile(u32::MAX);
                    }
                }
                true
            }
            Transport::Mmio { .. } if self.kind == MACB => {
                if self.size < MACB_RESET_SPAN {
                    return false;
                }
                let reg = |off: usize| (vaddr + off) as *mut u32;
                // SAFETY: as above. Receiving and sending stop, which stops
                // the DMA of both rings, and no interrupt is left enabled.
                unsafe {
                    let ncr = reg(MACB_NCR).read_volatile();
                    reg(MACB_NCR).write_volatile(ncr & !MACB_NCR_RE_TE);
                    reg(MACB_IDR).write_volatile(u32::MAX);
                }
                true
            }
            Transport::Mmio { .. } if self.kind == SUNXI_GMAC => {
                if self.size < GMAC_RESET_SPAN {
                    return false;
                }
                let reg = |off: usize| (vaddr + off) as *mut u32;
                // SAFETY: as above. The DMA of both rings stops first, the
                // MAC then, and no interrupt is left enabled.
                unsafe {
                    for (ctl, bit) in [
                        (GMAC_TX_CTL1, GMAC_CTL1_DMA_EN),
                        (GMAC_RX_CTL1, GMAC_CTL1_DMA_EN),
                        (GMAC_TX_CTL0, GMAC_CTL0_EN),
                        (GMAC_RX_CTL0, GMAC_CTL0_EN),
                    ] {
                        let v = reg(ctl).read_volatile();
                        reg(ctl).write_volatile(v & !bit);
                    }
                    reg(GMAC_INT_EN).write_volatile(0);
                }
                true
            }
            Transport::Mmio { .. } => false,
        }
    }

    /// Stop a device reached by I/O ports. An i8042 port is disabled
    /// (`0xAD` for the keyboard, `0xA7` for the aux port): it sends no more
    /// bytes and raises no more interrupts until a driver enables it again.
    fn reset_ports(&self) -> bool {
        if ![I8042, I8042_AUX].contains(&self.kind) || self.size < I8042_SPAN {
            return false;
        }
        let disable = if self.kind == I8042 { 0xad } else { 0xa7 };
        let ready = (0..RESET_READS).any(|_| {
            self.port_in(I8042_STATUS, 1)
                .is_some_and(|s| s & I8042_INPUT_FULL == 0)
        });
        ready && self.port_out(I8042_STATUS, 1, disable)
    }

    /// Read `width` bytes (1, 2 or 4) at port `offset` of the device's
    /// window. `None` when that is not inside it, the device is not reached
    /// by ports, or this machine has none.
    pub fn port_in(&self, offset: usize, width: usize) -> Option<u32> {
        let port = self.port(offset, width)?;
        #[cfg(target_arch = "x86_64")]
        {
            use x86_64::instructions::port::Port;
            // SAFETY: a port of the device's own window, which the kernel
            // left to whoever drives it.
            Some(unsafe {
                match width {
                    1 => Port::<u8>::new(port).read() as u32,
                    2 => Port::<u16>::new(port).read() as u32,
                    _ => Port::<u32>::new(port).read(),
                }
            })
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = port;
            None
        }
    }

    /// Write `width` bytes of `value` at port `offset`, as
    /// [`port_in`](Self::port_in) reads. Whether it was done.
    pub fn port_out(&self, offset: usize, width: usize, value: u32) -> bool {
        let Some(port) = self.port(offset, width) else {
            return false;
        };
        #[cfg(target_arch = "x86_64")]
        {
            use x86_64::instructions::port::Port;
            // SAFETY: as `port_in`.
            unsafe {
                match width {
                    1 => Port::<u8>::new(port).write(value as u8),
                    2 => Port::<u16>::new(port).write(value as u16),
                    _ => Port::<u32>::new(port).write(value),
                }
            }
            true
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = (port, value);
            false
        }
    }

    /// The port `offset` names, when `width` bytes there are the device's.
    fn port(&self, offset: usize, width: usize) -> Option<u16> {
        let inside = self.transport == Transport::Ports
            && matches!(width, 1 | 2 | 4)
            && offset
                .checked_add(width)
                .is_some_and(|end| end <= self.size);
        let port = self.paddr.checked_add(offset)?;
        (inside && port + width <= 0x1_0000).then_some(port as u16)
    }

    /// Stop a PCI function that could not be [reset](Self::reset) from
    /// reaching memory or raising interrupts, through its configuration
    /// space: bus mastering off, INTx, MSI and MSI-X disabled
    /// ([`quiesce_function`]). A device that stays out of use after its
    /// driver died keeps what it was given pinned, but whatever it still
    /// does with it then stops at the bus. Whether bus mastering is off;
    /// `false` for a device that is not PCI, or on a machine where the
    /// kernel does not reach configuration space here.
    pub fn quiesce_pci(&self) -> bool {
        let Some(place) = self.pci_place() else {
            return false;
        };
        #[cfg(target_arch = "x86_64")]
        {
            use crate::bus::pci::{PortOpsImpl, PCI_ACCESS};
            let loc = place.loc();
            let _one = CONFIG_ACCESS.lock();
            // SAFETY: the configuration space of the function this device
            // is, which nobody drives any more; what is written is decided
            // by `quiesce_function`.
            quiesce_function(
                |at| unsafe { PCI_ACCESS.read32(&PortOpsImpl, loc, at) },
                |at, v| unsafe { PCI_ACCESS.write32(&PortOpsImpl, loc, at, v) },
            )
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = place.loc();
            false
        }
    }

    /// Hand the device back: the next [`claim`](Self::claim) gets it. For
    /// whoever took it, once it is [reset](Self::reset) and nothing of the
    /// last driver's is left on it.
    pub fn release(&self) {
        self.claimed.store(false, Ordering::Release);
    }
}

/// Whether one of the memory BARs of `place` holds the address `fb`.
fn bars_hold(place: Option<&PciPlace>, fb: Option<usize>) -> bool {
    let (Some(place), Some(fb)) = (place, fb) else {
        return false;
    };
    place
        .bars
        .iter()
        .any(|&(base, len)| len != 0 && (base..base.saturating_add(len)).contains(&fb))
}

/// What the command line asked for: each a `(kind, index)`.
static WANTED: Once<Vec<(&'static str, usize)>> = Once::new();
/// The PCI functions the command line names by identity: each a
/// `(vendor << 16 | device, index)`.
static WANTED_PCI: Once<Vec<(u32, usize)>> = Once::new();
/// Functions of each identity in [`WANTED_PCI`] seen so far, reserved or not.
static SEEN_PCI: Mutex<Vec<(u32, usize)>> = Mutex::new(Vec::new());
/// Devices of each of [`KINDS`] seen so far, reserved or not.
static SEEN: [AtomicUsize; KINDS.len()] = [const { AtomicUsize::new(0) }; KINDS.len()];
static RESERVED: Mutex<Vec<Arc<UserDevice>>> = Mutex::new(Vec::new());
/// Whether the first e1000e is left to userspace without the boot naming
/// it: see [`leave_first_e1000e`].
static E1000E_UNASKED: AtomicBool = AtomicBool::new(false);

/// Whether a boot whose `udriver=` value is `spec` leaves the first e1000e
/// to userspace unasked, on a machine where that is done: it does unless
/// the boot names a network card itself, which is then the one it means.
pub fn e1000e_unasked(spec: Option<&str>) -> bool {
    !parse_specs(spec.unwrap_or(""))
        .iter()
        .any(|(kind, _)| [VIRTIO_NET, E1000E, PCNET].contains(kind))
}

/// Leave the first e1000e to userspace without a word, for the network
/// stack that runs as a process to drive, as the first virtio network
/// card is left: `spec` is the boot's `udriver=` value
/// ([`e1000e_unasked`]). The kernel has a driver for this card, so whoever
/// finds it can still keep it ([`keep_first_e1000e`]). Before the buses
/// are probed.
pub fn leave_first_e1000e(spec: Option<&str>) {
    if e1000e_unasked(spec) {
        info!(
            "udriver: e1000e #0 to #3, if their userspace driver takes them and there is no virtio card, are for userspace"
        );
        E1000E_UNASKED.store(true, Ordering::Release);
        PCNET_UNASKED.store(true, Ordering::Release);
    }
}

/// How many e1000e's go to userspace unasked with the first: the stack
/// process drives every one it finds left (`eclipse-netstack`, `card=e1000e`),
/// as many as it has stacks for, and the kernel the rest. A card the
/// userspace driver does not take, or a virtio card on the machine, keeps
/// them all in the kernel from there on ([`keep_first_e1000e`]).
pub const E1000E_UNASKED_MAX: usize = 4;

/// Whether the first PCnet is left to userspace without the boot naming
/// it: set with the e1000e's ([`leave_first_e1000e`]).
static PCNET_UNASKED: AtomicBool = AtomicBool::new(false);

/// Whether the first PCnet would be left to userspace unasked.
pub fn first_pcnet_unasked() -> bool {
    PCNET_UNASKED.load(Ordering::Acquire)
}

/// The kernel keeps the first PCnet after all: the machine has another
/// card for the stack process (a virtio card, or an e1000e it takes).
pub fn keep_first_pcnet() {
    PCNET_UNASKED.store(false, Ordering::Release);
}

/// Whether the first e1000e would be left to userspace unasked.
pub fn first_e1000e_unasked() -> bool {
    E1000E_UNASKED.load(Ordering::Acquire)
}

/// The kernel keeps the first e1000e after all, unless the boot named it:
/// it is a part the userspace driver does not take, or the machine has a
/// virtio card for the stack process.
pub fn keep_first_e1000e() {
    E1000E_UNASKED.store(false, Ordering::Release);
}

/// Whether the first virtio disk is the kernel's: the disk an aarch64
/// machine with no initrd mounts its root from ([`keep_boot_disk`]).
static KEEP_BOOT_DISK: AtomicBool = AtomicBool::new(false);

/// Keep the first virtio disk for the kernel's own driver, the one disk it
/// still drives: on a machine with no initrd (QEMU `virt` on aarch64, whose
/// bootloader has no way to hand one over) the root is on it, and it is
/// mounted before any driver in userspace can run. Before the buses are
/// probed. Every other virtio disk goes to userspace, as on every other
/// machine.
pub fn keep_boot_disk(boot_disk: bool) {
    KEEP_BOOT_DISK.store(boot_disk, Ordering::Release);
}

/// Whether the kernel's own NVMe driver takes the NVMe controllers: the
/// root of an installed system is on one ([`keep_root_controllers`]).
static ROOT_ON_NVME: AtomicBool = AtomicBool::new(false);
/// The same for the AHCI controllers (a root on a SATA disk).
static ROOT_ON_AHCI: AtomicBool = AtomicBool::new(false);
/// The same for the xHCI controllers (an `sd` root may be a USB disk).
static ROOT_ON_XHCI: AtomicBool = AtomicBool::new(false);

/// The kinds whose controllers the kernel keeps for the root device `root`
/// (`ROOT=` on the command line, `/dev/nvme0n1p2`): NVMe for an `nvme`
/// node, AHCI and xHCI for an `sd` one (a SATA disk or a USB one), nothing
/// for any other or for the installer's placeholder.
pub fn root_kinds(root: Option<&str>) -> &'static [&'static str] {
    let Some(root) = root.map(str::trim).filter(|r| !r.contains("__ECLIPSE_")) else {
        return &[];
    };
    let name = root.rsplit('/').next().unwrap_or(root);
    if name.starts_with("nvme") {
        &[NVME]
    } else if name.starts_with("sd") {
        &[AHCI, XHCI]
    } else {
        &[]
    }
}

/// Keep the controllers of the root's kind for the kernel's own driver
/// ([`root_kinds`]). The kernel mounts the root before any process runs,
/// so a root on a disk served from userspace is not there when it looks.
/// Init can hand it over later, but that served root hung on a real NVMe
/// machine (every program from the root waited for ever), so the kernel's
/// driver stays the default. Every controller of that kind stays the kernel's, not only
/// the root's, so the disks keep the names the installer wrote (`nvme0`).
/// Before the buses are probed.
///
/// `rootdriver=user` (`driver`) keeps nothing: the root is then served from
/// userspace and mounted late (`linux-object/src/fs/late_root.rs`).
pub fn keep_root_controllers(root: Option<&str>, driver: Option<&str>) {
    if driver.map(str::trim) == Some("user") {
        info!("udriver: rootdriver=user: the root's controllers are left to userspace");
        return;
    }
    for kind in root_kinds(root) {
        info!(
            "udriver: the root is on {}: the kernel drives those controllers",
            kind
        );
        match *kind {
            NVME => ROOT_ON_NVME.store(true, Ordering::Release),
            AHCI => ROOT_ON_AHCI.store(true, Ordering::Release),
            XHCI => ROOT_ON_XHCI.store(true, Ordering::Release),
            _ => {}
        }
    }
}

/// Whether the kernel drives the controllers of `kind` for the root
/// ([`keep_root_controllers`]).
pub fn kernel_keeps_for_root(kind: &str) -> bool {
    match kind {
        NVME => ROOT_ON_NVME.load(Ordering::Acquire),
        AHCI => ROOT_ON_AHCI.load(Ordering::Acquire),
        XHCI => ROOT_ON_XHCI.load(Ordering::Acquire),
        _ => false,
    }
}

/// Whether a boot whose `udriver=` value is `spec` leaves every device of
/// `kind` to userspace unasked: it does unless it names one of them, and
/// then that one is what it means.
fn kind_unasked(spec: Option<&str>, kind: &str) -> bool {
    !parse_specs(spec.unwrap_or(""))
        .iter()
        .any(|(k, _)| *k == kind)
}

/// Whether the HD Audio controllers that are not a GPU's are left to
/// userspace without the boot naming them: see [`leave_first_hda`].
static HDA_UNASKED: AtomicBool = AtomicBool::new(false);
/// How many of those went so far.
static HDA_LEFT: AtomicUsize = AtomicUsize::new(0);
/// How many board controllers go unasked: init has a service for each of
/// four `hda@` (`uhda` to `uhda4`), one of them for the GPU's.
pub const HDA_UNASKED_MAX: usize = 3;
/// The same for the first GPU's HDMI/DP audio function.
static GPU_HDA_UNASKED: AtomicBool = AtomicBool::new(false);

/// Leave the HD Audio controllers that are not on a GPU (the first
/// [`HDA_UNASKED_MAX`]) to their driver in userspace, which serves each as
/// a card of `/dev/snd`, unless the boot names an `hda@N` itself; and with
/// `hdmi`, the HDMI/DP audio function of the first GPU too (the one
/// driving the monitor: the bus does not offer the others), to the same
/// driver, which asks the GPU's driver to send its audio to the display
/// (`ECLIPSE_HDMI_KICK`). Init starts a driver for each of the first four
/// `hda@` of `/proc/udrivers`.
/// `uhdmi=kernel` keeps the GPU's with the kernel. Before the buses are
/// probed.
pub fn leave_first_hda(spec: Option<&str>, hdmi: bool) {
    if kind_unasked(spec, HDA) {
        info!("udriver: the HD Audio controllers are for userspace");
        HDA_UNASKED.store(true, Ordering::Release);
        if hdmi {
            info!("udriver: the first GPU's HDMI audio is for userspace");
            GPU_HDA_UNASKED.store(true, Ordering::Release);
        }
    }
}

/// An HD Audio controller was found (`gpu`: the HDMI function of a GPU):
/// whether it is left to userspace, as [`reserve_if`] says, or unasked as
/// the first that is not a GPU's or the first GPU's ([`leave_first_hda`]).
pub fn reserve_hda(
    gpu: bool,
    transport: Transport,
    paddr: usize,
    size: usize,
    wiring: impl FnOnce() -> Wiring,
) -> bool {
    let unasked = if gpu {
        GPU_HDA_UNASKED.swap(false, Ordering::AcqRel)
    } else {
        HDA_UNASKED.load(Ordering::Acquire)
            && HDA_LEFT.fetch_add(1, Ordering::AcqRel) < HDA_UNASKED_MAX
    };
    reserve_with(HDA, true, unasked, transport, 0, None, paddr, size, wiring)
}

/// Whether the virtio input devices are left to userspace without the
/// boot naming them: see [`leave_input`].
static INPUT_UNASKED: AtomicBool = AtomicBool::new(false);
/// The same for the i8042.
static I8042_UNASKED: AtomicBool = AtomicBool::new(false);
/// How many virtio input devices go unasked: init has a service for each
/// of the first four (`uinput` to `uinput4`), and a fifth would have no
/// driver. The kernel has none either: a fifth is nobody's.
const INPUT_UNASKED_MAX: usize = 4;

/// Leave the first four virtio input devices and the PC's i8042, keyboard
/// and mouse, to their drivers in userspace (with `gateway`: the gateway
/// they claim them through is open), whether the boot names them or not.
/// The kernel has no driver for either. Their events still reach the
/// consoles, and libinput finds them in `/sys`, as a kernel device's
/// (`linux_object::fs::devfs::served::input`). Before the buses are probed.
pub fn leave_input(gateway: bool) {
    if gateway {
        info!("udriver: the virtio input devices and the i8042 are for userspace");
        INPUT_UNASKED.store(true, Ordering::Release);
        I8042_UNASKED.store(true, Ordering::Release);
    } else {
        warn!("udriver: zircon.gateway=0: no driver claims a virtio input device or the i8042, and the kernel has none");
    }
}

/// Whether the virtio consoles are left to userspace without the boot
/// naming them: see [`leave_console`].
static CONSOLE_UNASKED: AtomicBool = AtomicBool::new(false);
/// How many: one service serves the first ([`VIRTIO_CONSOLE`]); a machine
/// has one.
const CONSOLE_UNASKED_MAX: usize = 1;

/// Leave the first virtio console to `udrv-virtio-console` in userspace,
/// which serves it as `/dev/hvc0`, unless the boot says `uconsole=kernel`
/// (`user` false), where the kernel's driver takes it as one more serial
/// line. The kernel's console is its first serial line, which a virtio
/// console never is on the machines that have one. Before the buses are
/// probed.
pub fn leave_console(user: bool) {
    if user {
        info!("udriver: the first virtio console is for userspace");
        CONSOLE_UNASKED.store(true, Ordering::Release);
    }
}

/// Whether the virtio GPUs are left to userspace without the boot naming
/// them: see [`leave_virtio_gpu`].
static GPU_UNASKED: AtomicBool = AtomicBool::new(false);
/// How many: the first, the display; one service drives it.
const GPU_UNASKED_MAX: usize = 1;

/// Leave the first virtio GPU to `udrv-virtio-gpu` in userspace, which
/// scans out the framebuffer the kernel lends it as its display, unless
/// the boot says `uvgpu=kernel` (`user` false), where the kernel's driver
/// keeps it. Before the buses are probed.
pub fn leave_virtio_gpu(user: bool) {
    if user {
        info!("udriver: the first virtio GPU is for userspace");
        GPU_UNASKED.store(true, Ordering::Release);
    }
}

/// A bus found a virtio GPU: count it, and answer whether it is left to
/// userspace, in which case the caller must not touch it.
pub fn reserve_virtio_gpu(transport: Transport, paddr: usize, size: usize, wiring: Wiring) -> bool {
    reserve_if(VIRTIO_GPU, true, transport, paddr, size, || wiring)
}

/// A bus found a virtio console: count it, and answer whether it is left
/// to userspace, in which case the caller must not touch it.
pub fn reserve_virtio_console(
    transport: Transport,
    paddr: usize,
    size: usize,
    wiring: Wiring,
) -> bool {
    reserve_if(VIRTIO_CONSOLE, true, transport, paddr, size, || wiring)
}

/// Whether the xHCI controllers are left to userspace without the boot
/// naming them: see [`leave_xhci`].
static XHCI_UNASKED: AtomicBool = AtomicBool::new(false);
/// How many xHCI controllers go unasked: init has a service for each of the
/// first eight (`uxhci` to `uxhci8`). A ninth stays the kernel's, whose
/// driver would otherwise be nobody's.
pub const XHCI_UNASKED_MAX: usize = 8;

/// Leave the first eight xHCI controllers, with every device on their ports
/// (keyboards, pointers, disks, hubs), to `udrv-xhci` in userspace, which
/// serves their keyboards and pointers as `/dev/input/event*` and their
/// disks as `sdX`, unless the boot names an `xhci@N` itself (`spec`): then
/// that one is what it means. Not with `user` false (`uxhci=kernel`, or no
/// gateway to claim them through). A root on a USB disk keeps them with the
/// kernel ([`keep_root_controllers`]). Before the buses are probed.
pub fn leave_xhci(spec: Option<&str>, user: bool) {
    if user && kind_unasked(spec, XHCI) {
        info!("udriver: the xHCI USB controllers are for userspace");
        XHCI_UNASKED.store(true, Ordering::Release);
    }
}

/// Parse one item of a `udriver=` value: `virtio-blk@N`, `virtio-net@N`,
/// `e1000e@N`, `nvme@N`, `ahci@N`, `virtio-input@N`, `i8042@0`, `hda@N` or
/// `xhci@N`.
/// Anything else reserves nothing (and says so). Not `kind:N`: the command
/// line is split on `:`.
pub fn parse_spec(spec: &str) -> Option<(&'static str, usize)> {
    let (kind, index) = spec.split_once('@')?;
    let kind = KINDS.iter().find(|k| **k == kind)?;
    let index = index.parse().ok()?;
    Some((kind, index))
}

/// Parse an item that names a PCI function by its identity:
/// `pci-VVVV-DDDD@N`, the vendor and device as four hex digits each (as
/// `lspci -n` prints them), `N` its place among the functions with that
/// identity. `(vendor << 16 | device, N)`.
pub fn parse_pci_spec(spec: &str) -> Option<(u32, usize)> {
    let (name, index) = spec.split_once('@')?;
    let ids = name.strip_prefix("pci-")?;
    let (vendor, device) = ids.split_once('-')?;
    let hex = |s: &str| {
        (s.len() == 4 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| u16::from_str_radix(s, 16).ok())
            .flatten()
    };
    let id = (hex(vendor)? as u32) << 16 | hex(device)? as u32;
    Some((id, index.parse().ok()?))
}

/// Every [`parse_pci_spec`] item of a whole `udriver=` value.
pub fn parse_pci_specs(spec: &str) -> Vec<(u32, usize)> {
    spec.split(',').filter_map(parse_pci_spec).collect()
}

/// How [`reserved`] and `/proc/udrivers` name a device: `kind@N`, or
/// `pci-VVVV-DDDD@N` for one named by its identity.
pub fn spec_name(kind: &str, pci_id: u32, index: usize) -> alloc::string::String {
    if kind == PCI {
        alloc::format!("pci-{:04x}-{:04x}@{index}", pci_id >> 16, pci_id & 0xffff)
    } else {
        alloc::format!("{kind}@{index}")
    }
}

/// Parse a whole `udriver=` value: items separated by commas. The ones
/// that name nothing reservable are left out.
pub fn parse_specs(spec: &str) -> Vec<(&'static str, usize)> {
    spec.split(',').filter_map(parse_spec).collect()
}

/// What a boot leaves to userspace: the devices its `udriver=` value
/// names and, with `net_by_default`, the first virtio network card when
/// that value names no network card at all. Each with whether the command
/// line named it.
pub fn wanted(spec: Option<&str>, net_by_default: bool) -> Vec<((&'static str, usize), bool)> {
    let mut wanted: Vec<_> = parse_specs(spec.unwrap_or(""))
        .into_iter()
        .map(|device| (device, true))
        .collect();
    if net_by_default && !wanted.iter().any(|((kind, _), _)| *kind == VIRTIO_NET) {
        wanted.push(((VIRTIO_NET, 0), false));
    }
    wanted
}

/// Set the reservation from the command line's `udriver=` value, before
/// the buses are probed: see [`wanted`]. Only the first call counts.
pub fn set_reservation(spec: Option<&str>, net_by_default: bool) {
    WANTED_PCI.call_once(|| {
        let ids = parse_pci_specs(spec.unwrap_or(""));
        for (id, index) in &ids {
            info!(
                "udriver: reserving {} for userspace",
                spec_name(PCI, *id, *index)
            );
        }
        ids
    });
    WANTED.call_once(|| {
        for item in spec.unwrap_or("").split(',').filter(|s| !s.is_empty()) {
            if parse_spec(item).is_none() && parse_pci_spec(item).is_none() {
                warn!("udriver={item}: not a device this kernel can reserve");
            }
        }
        wanted(spec, net_by_default)
            .into_iter()
            .map(|((kind, index), named)| {
                if named {
                    info!("udriver: reserving {kind} #{index} for userspace");
                } else {
                    info!("udriver: {kind} #{index}, if there is one, is for userspace: the kernel has no driver for it");
                }
                (kind, index)
            })
            .collect()
    });
}

/// A bus found a virtio block device: count it, and answer whether it is
/// the one to leave alone. When it is, it is recorded and the caller must
/// not touch it -- not even to reset it.
pub fn reserve_virtio_blk(transport: Transport, paddr: usize, size: usize, wiring: Wiring) -> bool {
    reserve_if(VIRTIO_BLK, true, transport, paddr, size, || wiring)
}

/// A bus found a virtio network card: count it, and answer whether it is
/// one to hand to userspace. The kernel drives none of them either way.
pub fn reserve_virtio_net(transport: Transport, paddr: usize, size: usize, wiring: Wiring) -> bool {
    reserve_if(VIRTIO_NET, true, transport, paddr, size, || wiring)
}

/// A bus found a virtio input device: count it, and answer whether it is
/// the one to leave alone. When it is, the caller must not touch it: the
/// kernel's own driver would reset it and take its events.
pub fn reserve_virtio_input(
    transport: Transport,
    paddr: usize,
    size: usize,
    wiring: Wiring,
) -> bool {
    reserve_if(VIRTIO_INPUT, true, transport, paddr, size, || wiring)
}

/// The PC found an i8042: whether the boot leaves it to userspace
/// (`udriver=i8042@0`). When it does both its ports are recorded, the
/// keyboard as [`I8042`] and the mouse as [`I8042_AUX`], each with its
/// line, and the caller must not touch the controller.
pub fn reserve_i8042() -> bool {
    if !I8042_UNASKED.load(Ordering::Acquire)
        && !WANTED
            .get()
            .is_some_and(|w| w.contains(&(I8042, 0)) || w.contains(&(I8042_AUX, 0)))
    {
        return false;
    }
    for (kind, irq) in [(I8042, I8042_KBD_IRQ), (I8042_AUX, I8042_AUX_IRQ)] {
        info!("udriver: {kind} #0 at port {I8042_PORT:#x} (irq {irq}) left to userspace");
        RESERVED.lock().push(Arc::new(UserDevice {
            kind,
            index: 0,
            transport: Transport::Ports,
            paddr: I8042_PORT,
            size: I8042_SPAN,
            irq: Some(irq),
            vaddr: None,
            pci_id: 0,
            pci: None,
            claimed: AtomicBool::new(false),
            gone: AtomicBool::new(false),
        }));
    }
    true
}

/// [`reserve_virtio_blk`] for a disk that may not be fit to hand over
/// (`usable` false: a PCI disk without a modern transport). It is counted
/// all the same, so the index of every later disk stays put, and the
/// kernel keeps it. `wiring` is asked only for the disk that is handed
/// over, so a bus can set up the interrupt of that one disk and no other.
pub fn reserve_virtio_blk_if(
    usable: bool,
    transport: Transport,
    paddr: usize,
    size: usize,
    wiring: impl FnOnce() -> Wiring,
) -> bool {
    reserve_if(VIRTIO_BLK, usable, transport, paddr, size, wiring)
}

/// The one counter-and-record behind every `reserve_*`: `kind` is one of
/// [`KINDS`].
pub fn reserve_if(
    kind: &'static str,
    usable: bool,
    transport: Transport,
    paddr: usize,
    size: usize,
    wiring: impl FnOnce() -> Wiring,
) -> bool {
    reserve_with(kind, usable, false, transport, 0, None, paddr, size, wiring)
}

/// [`reserve_if`] for a PCI function whose driver needs to know which part
/// it is: `pci_id` is `vendor << 16 | device`, handed to it with the claim
/// ([`UserDevice::pci_id`]).
pub fn reserve_pci_if(
    kind: &'static str,
    usable: bool,
    pci_id: u32,
    paddr: usize,
    size: usize,
    wiring: impl FnOnce() -> Wiring,
) -> bool {
    reserve_with(
        kind,
        usable,
        false,
        Transport::Pci,
        pci_id,
        None,
        paddr,
        size,
        wiring,
    )
}

/// [`reserve_pci_if`] for a function whose driver reaches all of it: its
/// place on the bus and every memory BAR go with the claim
/// ([`UserDevice::pci`]). The window is still the first memory BAR.
#[allow(clippy::too_many_arguments)]
pub fn reserve_pci_fn(
    kind: &'static str,
    usable: bool,
    pci_id: u32,
    place: PciPlace,
    paddr: usize,
    size: usize,
    wiring: impl FnOnce() -> Wiring,
) -> bool {
    reserve_with(
        kind,
        usable,
        false,
        Transport::Pci,
        pci_id,
        Some(place),
        paddr,
        size,
        wiring,
    )
}

/// [`reserve_if`], where `unasked` also leaves the device to userspace.
#[allow(clippy::too_many_arguments)]
fn reserve_with(
    kind: &'static str,
    usable: bool,
    unasked: bool,
    transport: Transport,
    pci_id: u32,
    pci: Option<PciPlace>,
    paddr: usize,
    size: usize,
    wiring: impl FnOnce() -> Wiring,
) -> bool {
    let Some(slot) = KINDS.iter().position(|k| *k == kind) else {
        return false;
    };
    let index = SEEN[slot].fetch_add(1, Ordering::AcqRel);
    let wanted = unasked
        || WANTED.get().is_some_and(|w| w.contains(&(kind, index)))
        // The first e1000e's, for the stack process, which drives them all
        // ([`E1000E_UNASKED_MAX`]).
        || (kind == E1000E && index < E1000E_UNASKED_MAX && first_e1000e_unasked())
        || (kind == PCNET && index == 0 && first_pcnet_unasked())
        || (kind == VIRTIO_CONSOLE
            && index < CONSOLE_UNASKED_MAX
            && CONSOLE_UNASKED.load(Ordering::Acquire))
        || (kind == VIRTIO_GPU && index < GPU_UNASKED_MAX && GPU_UNASKED.load(Ordering::Acquire))
        || (kind == GENET && index == 0 && GENET_UNASKED.load(Ordering::Acquire))
        || (kind == MACB && index == 0 && MACB_UNASKED.load(Ordering::Acquire))
        || (kind == SUNXI_GMAC && index == 0 && SUNXI_GMAC_UNASKED.load(Ordering::Acquire))
        // The kernel has no disk driver but for the boot disk of an aarch64
        // machine with no initrd ([`keep_boot_disk`]): a virtio disk, an
        // NVMe or an AHCI controller (`crate::pci_disks`) is userspace's or
        // nobody's.
        || (kind == VIRTIO_BLK && !(index == 0 && KEEP_BOOT_DISK.load(Ordering::Acquire)))
        // NVMe and AHCI as well, unless the root is on one of that kind and
        // the kernel's own driver takes it ([`keep_root_controllers`]).
        || (kind == NVME && !kernel_keeps_for_root(NVME))
        || (kind == AHCI && !kernel_keeps_for_root(AHCI))
        || (kind == VIRTIO_INPUT
            && index < INPUT_UNASKED_MAX
            && INPUT_UNASKED.load(Ordering::Acquire))
        // The first xHCI controllers ([`leave_xhci`]), unless the root is
        // on a disk one of them may have.
        || (kind == XHCI
            && index < XHCI_UNASKED_MAX
            && XHCI_UNASKED.load(Ordering::Acquire)
            && !kernel_keeps_for_root(XHCI));
    if !wanted {
        return false;
    }
    if !usable {
        warn!("udriver: {kind} #{index} has no transport a userspace driver can use; the kernel keeps it");
        return false;
    }
    let Wiring { irq, vaddr } = wiring();
    info!("udriver: {kind} #{index} at {paddr:#x} (+{size:#x}, irq {irq:?}) left to userspace");
    if let Some(place) = &pci {
        window::reach(&place.bars);
    }
    if vaddr.is_none() {
        warn!("udriver: {kind} #{index} is not mapped in the kernel: it cannot be reset, so it will have one driver and no second");
    }
    let dev = Arc::new(UserDevice {
        kind,
        index,
        transport,
        paddr,
        size,
        irq,
        vaddr,
        pci_id,
        pci,
        claimed: AtomicBool::new(false),
        gone: AtomicBool::new(false),
    });
    RESERVED.lock().push(dev.clone());
    changed("add", &dev);
    true
}

/// Whether the command line names any PCI function with this identity
/// (`vendor << 16 | device`): only those are counted.
pub fn pci_id_wanted(pci_id: u32) -> bool {
    WANTED_PCI
        .get()
        .is_some_and(|w| w.iter().any(|(id, _)| *id == pci_id))
}

/// The index the next function with identity `pci_id` takes, counted.
fn next_pci_index(pci_id: u32) -> usize {
    let mut seen = SEEN_PCI.lock();
    match seen.iter_mut().find(|(id, _)| *id == pci_id) {
        Some((_, n)) => {
            *n += 1;
            *n - 1
        }
        None => {
            seen.push((pci_id, 1));
            0
        }
    }
}

/// A bus found a PCI function with identity `pci_id` (`vendor << 16 |
/// device`), before any kernel driver looks at it: whether the boot leaves
/// it to userspace by that identity (`udriver=pci-VVVV-DDDD@N`). When it
/// does, its window (`paddr`, `size`: its first memory BAR) is recorded
/// and no kernel driver may touch it. `usable` false (no memory BAR) keeps
/// it counted and the kernel's.
pub fn reserve_pci_by_id(
    pci_id: u32,
    pci: Option<PciPlace>,
    usable: bool,
    paddr: usize,
    size: usize,
    wiring: impl FnOnce() -> Wiring,
) -> bool {
    if !pci_id_wanted(pci_id) {
        return false;
    }
    let index = next_pci_index(pci_id);
    let name = spec_name(PCI, pci_id, index);
    if !WANTED_PCI
        .get()
        .is_some_and(|w| w.contains(&(pci_id, index)))
    {
        return false;
    }
    if !usable {
        warn!("udriver: {name} has no memory BAR a userspace driver can use; the kernel keeps it");
        return false;
    }
    let Wiring { irq, vaddr } = wiring();
    info!("udriver: {name} at {paddr:#x} (+{size:#x}, irq {irq:?}) left to userspace");
    if let Some(place) = &pci {
        window::reach(&place.bars);
    }
    RESERVED.lock().push(Arc::new(UserDevice {
        kind: PCI,
        index,
        transport: Transport::Pci,
        paddr,
        size,
        irq,
        vaddr,
        pci_id,
        pci,
        claimed: AtomicBool::new(false),
        gone: AtomicBool::new(false),
    }));
    true
}

/// `cc` with a normal shutdown asked for, and nothing else changed.
fn nvme_cc_shutdown(cc: u32) -> u32 {
    cc & !NVME_CC_SHN | NVME_CC_SHN_NORMAL
}

/// The machine is about to reboot or power off: every NVMe controller left
/// to userspace is shut down in order ([`UserDevice::nvme_shutdown`]),
/// whether a driver has it or not, as the kernel's own NVMe driver does
/// with its disks. How many said they were done.
///
/// Called with whatever was to be written already flushed. A list someone
/// holds the lock of is left alone: this runs where nothing may wait.
pub fn shutdown_for_reboot() -> usize {
    // The list is copied and let go: a shutdown may take a second, which
    // is no time to keep a lock others spin on.
    let Some(reserved) = RESERVED.try_lock().map(|r| r.clone()) else {
        return 0;
    };
    reserved.iter().filter(|d| d.nvme_shutdown()).count()
}

/// Reset the NVIDIA GPUs left to userspace before a warm reboot
/// ([`UserDevice::gpu_reset_for_reboot`]). How many were.
pub fn reset_gpus_for_reboot() -> usize {
    let Some(reserved) = RESERVED.try_lock().map(|r| r.clone()) else {
        return 0;
    };
    reserved.iter().filter(|d| d.gpu_reset_for_reboot()).count()
}

/// The NVIDIA GPUs left to userspace (`udriver=nvidia@N`), and how many
/// of them show the boot framebuffer: what the kernel's own driver would
/// have counted as its cards and its console cards.
pub fn nvidia_left() -> (usize, usize) {
    let Some(reserved) = RESERVED.try_lock().map(|r| r.clone()) else {
        return (0, 0);
    };
    let gpus = reserved.iter().filter(|d| d.kind == NVIDIA);
    let scanning = gpus.clone().filter(|d| d.holds_boot_framebuffer()).count();
    (gpus.count(), scanning)
}

/// The devices left to userspace, as `udriver=` would name each
/// (`virtio-net@0`, `pci-14c3-0616@0`), in the order the buses found them.
pub fn reserved() -> Vec<alloc::string::String> {
    RESERVED
        .lock()
        .iter()
        .map(|d| spec_name(d.kind, d.pci_id, d.index))
        .collect()
}

/// The PCI function reserved by its identity (`pci-VVVV-DDDD@N`).
pub fn find_pci(pci_id: u32, index: usize) -> Option<Arc<UserDevice>> {
    RESERVED
        .lock()
        .iter()
        .find(|d| d.kind == PCI && d.pci_id == pci_id && d.index == index)
        .cloned()
}

/// The devices left to userspace as `/proc/udevices` lists them: one to a
/// line, its name as `/proc/udrivers` gives it (`hda@1`), a tab, where it
/// is (`pci:0000:01:00.1`, `mmio:0xa003e00`, `ports:0x60`, `-` when the
/// kernel does not know), and for a PCI function a tab and
/// `id=VVVV:DDDD class=CCSSPP`. Where it is does not change from one boot
/// to the next as the number of a kind can, and the identity and the
/// class are what a driver is matched to it by.
pub fn described() -> Vec<alloc::string::String> {
    let functions = PCI_FUNCTIONS.lock().clone();
    RESERVED
        .lock()
        .iter()
        .map(|d| describe(d, &functions))
        .collect()
}

/// One line of [`described`], with the bus's functions at hand: a place a
/// claim carries may have no identity (the gateway's tests make one), and
/// the bus's own record of the function then gives it.
fn describe(d: &UserDevice, functions: &[PciPlace]) -> alloc::string::String {
    let name = spec_name(d.kind, d.pci_id, d.index);
    let place = d.pci.or_else(|| match d.transport {
        Transport::Pci | Transport::VirtioPci { .. } => function_with_bar(functions, d.paddr),
        _ => None,
    });
    match (place, d.transport) {
        (Some(p), _) => {
            let known = functions
                .iter()
                .find(|f| (f.bus, f.device, f.function) == (p.bus, p.device, p.function));
            let id = if p.id != 0 {
                p.id
            } else {
                known.map_or(d.pci_id, |f| f.id)
            };
            let class = if p.class != 0 {
                p.class
            } else {
                known.map_or(0, |f| f.class)
            };
            alloc::format!(
                "{name}\tpci:0000:{:02x}:{:02x}.{:x}\tid={:04x}:{:04x} class={:06x}",
                p.bus,
                p.device,
                p.function,
                id >> 16,
                id & 0xffff,
                class
            )
        }
        (None, Transport::Ports) => alloc::format!("{name}\tports:{:#x}", d.paddr),
        (None, Transport::VirtioMmio | Transport::Mmio { .. }) => {
            alloc::format!("{name}\tmmio:{:#x}", d.paddr)
        }
        (None, _) => alloc::format!("{name}\t-"),
    }
}

/// The reserved device of `kind` with this index, if there is one.
pub fn find(kind: &str, index: usize) -> Option<Arc<UserDevice>> {
    RESERVED
        .lock()
        .iter()
        .find(|d| d.kind == kind && d.index == index)
        .cloned()
}

#[cfg(test)]
mod tests {

    /// A reserved device is found on the bus by its window: the IOMMU gives
    /// a domain by requester, and a window in the wrong function's BAR
    /// would put one device's pins in another's domain.
    #[test]
    fn a_window_names_the_function_whose_bar_holds_it() {
        use super::{function_with_bar, PciPlace};
        let place = |device, bars: [(usize, usize); 6]| PciPlace {
            bus: 0,
            device,
            function: 0,
            bars,
            ..PciPlace::default()
        };
        let nic = place(
            2,
            [
                (0xfebc_0000, 0x2_0000),
                (0, 0),
                (0, 0),
                (0, 0),
                (0, 0),
                (0, 0),
            ],
        );
        let nvme = place(
            4,
            [
                (0, 0),
                (0, 0),
                (0, 0),
                (0, 0),
                (0xfe00_0000, 0x4000),
                (0, 0),
            ],
        );
        let all = [nic, nvme];
        assert_eq!(function_with_bar(&all, 0xfebc_0000), Some(nic));
        assert_eq!(function_with_bar(&all, 0xfebd_fff0), Some(nic));
        assert_eq!(
            function_with_bar(&all, 0xfebe_0000),
            None,
            "one past the BAR"
        );
        assert_eq!(function_with_bar(&all, 0xfe00_1000), Some(nvme));
        assert_eq!(
            function_with_bar(&all, 0),
            None,
            "an empty BAR holds nothing"
        );
    }

    #[test]
    fn a_driver_writes_the_command_register_and_the_capabilities_never_the_bars() {
        use super::{ConfigRefused, PciPlace};
        for (offset, width) in [
            (0x04, 2),
            (0x04, 4),
            (0x0c, 1),
            (0x0d, 1),
            (0x3c, 1),
            (0x3d, 1),
            (0x40, 4),
            (0x68, 2),
            (0xfc, 4),
        ] {
            assert_eq!(
                PciPlace::may_write(offset, width),
                Ok(()),
                "{offset:#x}/{width}"
            );
        }
        for (offset, width) in [
            (0x00, 2),
            (0x02, 2),
            (0x08, 4),
            (0x0e, 1),
            (0x10, 4),
            (0x24, 4),
            (0x30, 4),
            (0x34, 1),
            (0x18, 1),
        ] {
            assert_eq!(
                PciPlace::may_write(offset, width),
                Err(ConfigRefused::Kernel),
                "{offset:#x}/{width}"
            );
        }
        for (offset, width) in [
            (0x41, 2),
            (0x42, 4),
            (0x100, 4),
            (0xfe, 4),
            (0x40, 3),
            (0x40, 8),
        ] {
            assert_eq!(
                PciPlace::may_write(offset, width),
                Err(ConfigRefused::Range),
                "{offset:#x}/{width}"
            );
        }
    }
    use super::*;

    #[test]
    fn the_root_keeps_the_controllers_of_its_kind() {
        assert_eq!(root_kinds(Some("/dev/nvme0n1p2")), &[NVME]);
        assert_eq!(root_kinds(Some("/dev/nvme1n1p3")), &[NVME]);
        assert_eq!(root_kinds(Some("/dev/sda2")), &[AHCI, XHCI]);
        assert!(root_kinds(Some("/dev/vda")).is_empty());
        assert!(root_kinds(Some("/dev/__ECLIPSE_CMDROOTDEV")).is_empty());
        assert!(root_kinds(Some("__ECLIPSE_CMDROOTDEV")).is_empty());
        assert!(root_kinds(None).is_empty());
    }

    #[test]
    fn the_spec_names_a_kind_and_an_index() {
        assert_eq!(parse_spec("virtio-blk@1"), Some((VIRTIO_BLK, 1)));
        assert_eq!(parse_spec("virtio-blk@0"), Some((VIRTIO_BLK, 0)));
        assert_eq!(parse_spec("virtio-blk"), None);
        assert_eq!(parse_spec("virtio-blk@x"), None);
        assert_eq!(parse_spec("virtio-net@0"), Some((VIRTIO_NET, 0)));
        assert_eq!(parse_spec("e1000e@0"), Some((E1000E, 0)));
        assert_eq!(parse_spec("nvme@1"), Some((NVME, 1)));
        assert_eq!(parse_spec("ahci@1"), Some((AHCI, 1)));
        assert_eq!(parse_spec("hda@0"), Some((HDA, 0)));
        assert_eq!(parse_spec("xhci@0"), Some((XHCI, 0)));
        assert_eq!(parse_spec("virtio-input@0"), Some((VIRTIO_INPUT, 0)));
        assert_eq!(parse_spec("i8042@0"), Some((I8042, 0)));
        assert_eq!(parse_spec("virtio-gpu@0"), Some((VIRTIO_GPU, 0)));
        assert_eq!(parse_spec("genet@0"), Some((GENET, 0)));
        assert_eq!(parse_spec("macb@0"), Some((MACB, 0)));
        assert_eq!(parse_spec("sunxi-gmac@0"), Some((SUNXI_GMAC, 0)));
        assert_eq!(parse_spec("virtio-sound@0"), None);
        assert_eq!(parse_spec(""), None);
    }

    #[test]
    fn the_first_e1000e_goes_unasked_unless_the_boot_names_a_card() {
        assert!(e1000e_unasked(None));
        assert!(e1000e_unasked(Some("")));
        assert!(e1000e_unasked(Some("virtio-blk@1")));
        assert!(!e1000e_unasked(Some("virtio-net@0")));
        assert!(!e1000e_unasked(Some("virtio-blk@1,e1000e@1")));
        assert!(!e1000e_unasked(Some("e1000e@0")));
    }

    #[test]
    fn a_pci_function_is_named_by_its_identity() {
        assert_eq!(parse_pci_spec("pci-14c3-0616@0"), Some((0x14c3_0616, 0)));
        assert_eq!(parse_pci_spec("pci-8086-7AA3@2"), Some((0x8086_7aa3, 2)));
        assert_eq!(parse_pci_spec("pci-14c3-616@0"), None, "four digits");
        assert_eq!(parse_pci_spec("pci-14c3-0616"), None);
        assert_eq!(parse_pci_spec("pci-14c3-06x6@0"), None);
        assert_eq!(parse_pci_spec("pci-14c30616@0"), None);
        assert_eq!(parse_pci_spec("e1000e@0"), None);
        assert_eq!(parse_spec("pci-14c3-0616@0"), None, "not a kind");
        assert_eq!(
            parse_pci_specs("hda@0,pci-14c3-0616@0,pci-8086-7aa3@1"),
            [(0x14c3_0616, 0), (0x8086_7aa3, 1)]
        );
        assert_eq!(spec_name(PCI, 0x14c3_0616, 0), "pci-14c3-0616@0");
        assert_eq!(spec_name(HDA, 0, 1), "hda@1");
    }

    #[test]
    fn several_devices_are_named_with_commas() {
        assert_eq!(
            parse_specs("virtio-blk@1,virtio-net@0"),
            [(VIRTIO_BLK, 1), (VIRTIO_NET, 0)]
        );
        assert_eq!(parse_specs("virtio-blk@1"), [(VIRTIO_BLK, 1)]);
        assert_eq!(parse_specs("nonsense,virtio-net@2"), [(VIRTIO_NET, 2)]);
        assert!(parse_specs("").is_empty());
    }

    /// A device whose window is `window`, a stand-in for its registers.
    fn device(transport: Transport, window: &mut [u8]) -> UserDevice {
        UserDevice {
            kind: VIRTIO_NET,
            index: 0,
            transport,
            paddr: 0x1000,
            size: window.len(),
            irq: None,
            vaddr: Some(window.as_mut_ptr() as usize),
            pci_id: 0,
            pci: None,
            claimed: AtomicBool::new(false),
            gone: AtomicBool::new(false),
        }
    }

    /// `/proc/udevices`: a PCI function says where it sits and what it is,
    /// read off the bus's record when its claim carries no place; a
    /// devicetree window and an i8042 say their address.
    #[test]
    fn a_device_is_described_by_where_it_sits_and_what_it_is() {
        let mut regs = [0u8; 16];
        let mut hda = device(Transport::Pci, &mut regs);
        hda.kind = HDA;
        hda.index = 1;
        hda.paddr = 0xfe08_0000;
        let mut bars = [(0, 0); 6];
        bars[0] = (0xfe08_0000, 0x4000);
        let on_bus = PciPlace {
            bus: 1,
            device: 0,
            function: 1,
            bars,
            id: 0x10de_10f9,
            class: 0x04_03_00,
        };
        assert_eq!(
            describe(&hda, &[on_bus]),
            "hda@1\tpci:0000:01:00.1\tid=10de:10f9 class=040300"
        );
        // A place the claim carries wins, and the bus fills in what it lacks.
        hda.pci = Some(PciPlace {
            id: 0,
            class: 0,
            ..on_bus
        });
        assert_eq!(
            describe(&hda, &[on_bus]),
            "hda@1\tpci:0000:01:00.1\tid=10de:10f9 class=040300"
        );
        // Nowhere on the bus: said so, not made up.
        hda.pci = None;
        assert_eq!(describe(&hda, &[]), "hda@1\t-");

        let mut gmac = device(Transport::Mmio { facts: [0, 0] }, &mut regs);
        gmac.kind = GENET;
        gmac.paddr = 0xfd58_0000;
        assert_eq!(describe(&gmac, &[on_bus]), "genet@0\tmmio:0xfd580000");
        let mut kbd = device(Transport::Ports, &mut regs);
        kbd.kind = I8042;
        kbd.paddr = I8042_PORT;
        assert_eq!(describe(&kbd, &[]), "i8042@0\tports:0x60");
    }

    #[test]
    fn a_genets_facts_carry_its_address_its_phy_and_its_delay() {
        let mac = [0xdc, 0xa6, 0x32, 0x01, 0x02, 0x03];
        assert_eq!(
            genet_facts(Some(mac), Some(1), true),
            [0x1_dca6_3201_0203, 0x101]
        );
        // No address and no PHY: the driver reads the one and looks for the
        // other.
        assert_eq!(genet_facts(None, None, false), [0, 0xff]);
    }

    #[test]
    fn a_gems_facts_carry_its_address_and_its_clock() {
        let mac = [0x2c, 0xcf, 0x67, 0x01, 0x02, 0x03];
        assert_eq!(
            macb_facts(Some(mac), 200_000_000),
            [0x1_2ccf_6701_0203, 200_000_000]
        );
        assert_eq!(macb_facts(None, 0), [0, 0]);
    }

    #[test]
    fn a_dead_gem_stops_receiving_and_sending_and_raises_nothing() {
        let mut window = [0u8; 0x100];
        window[MACB_NCR] = 0b1110;
        let dev = UserDevice {
            kind: MACB,
            ..device(Transport::Mmio { facts: [0; 2] }, &mut window)
        };
        assert!(dev.reset());
        assert_eq!(window[MACB_NCR], 0b0010);
        assert_eq!(&window[MACB_IDR..MACB_IDR + 4], &[0xff; 4]);
    }

    #[test]
    fn a_d1_gmacs_facts_carry_its_address() {
        let mac = [0x3a, 0xc5, 0x31, 0xd5, 0xde, 0x88];
        assert_eq!(sunxi_gmac_facts(mac), [0x1_3ac5_31d5_de88, 0]);
    }

    #[test]
    fn a_dead_d1_gmacs_dma_and_mac_stop_and_raise_nothing() {
        let mut window = alloc::vec![0u32; 0x100 / 4];
        let word = |w: &[u32], off: usize| w[off / 4];
        window[GMAC_INT_EN / 4] = 0x0000_0110;
        window[GMAC_TX_CTL0 / 4] = 0xC000_0000;
        window[GMAC_TX_CTL1 / 4] = 0x4000_0706;
        window[GMAC_RX_CTL0 / 4] = 0xA000_0000;
        window[GMAC_RX_CTL1 / 4] = 0x4000_003E;
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(window.as_mut_ptr() as *mut u8, window.len() * 4)
        };
        let dev = UserDevice {
            kind: SUNXI_GMAC,
            ..device(Transport::Mmio { facts: [0; 2] }, bytes)
        };
        assert!(dev.reset());
        assert_eq!(word(&window, GMAC_TX_CTL0), 0x4000_0000);
        assert_eq!(word(&window, GMAC_TX_CTL1), 0x0000_0706);
        assert_eq!(word(&window, GMAC_RX_CTL0), 0x2000_0000);
        assert_eq!(word(&window, GMAC_RX_CTL1), 0x0000_003E);
        assert_eq!(word(&window, GMAC_INT_EN), 0);
    }

    #[test]
    fn a_dead_genets_dma_and_mac_stop_and_its_interrupts_are_masked() {
        let mut window = alloc::vec![0u32; 0x1_0000 / 4];
        let word = |w: &[u32], off: usize| w[off / 4];
        window[GENET_RDMA_CTRL / 4] = 0x0002_0001;
        window[GENET_TDMA_CTRL / 4] = 0x0002_0001;
        window[GENET_UMAC_CMD / 4] = 0x0000_2003;
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(window.as_mut_ptr() as *mut u8, window.len() * 4)
        };
        let dev = UserDevice {
            kind: GENET,
            ..device(Transport::Mmio { facts: [0; 2] }, bytes)
        };
        assert!(dev.reset());
        assert_eq!(word(&window, GENET_RDMA_CTRL), 0x0002_0000);
        assert_eq!(word(&window, GENET_TDMA_CTRL), 0x0002_0000);
        assert_eq!(word(&window, GENET_UMAC_CMD), 0x0000_2000);
        for block in [GENET_INTRL2_0, GENET_INTRL2_1] {
            assert_eq!(word(&window, block + GENET_INTRL2_MASK_SET), u32::MAX);
        }
        // A window too short for the registers is not written.
        let mut short = [0u8; 0x100];
        let dev = UserDevice {
            kind: GENET,
            ..device(Transport::Mmio { facts: [0; 2] }, &mut short)
        };
        assert!(!dev.reset());
    }

    #[test]
    fn a_device_has_one_driver_at_a_time() {
        let dev = device(Transport::VirtioMmio, &mut [0; 0x200]);
        assert!(!dev.is_claimed());
        assert!(dev.claim());
        assert!(!dev.claim());
        assert!(dev.is_claimed());
        dev.release();
        assert!(!dev.is_claimed());
        assert!(
            dev.claim(),
            "a released device is there for the next driver"
        );
        assert!(!dev.claim());
    }

    #[test]
    fn a_reset_zeroes_the_status_of_an_mmio_device() {
        // Aligned like the registers are: the status is read as a `u32`.
        let mut window = [0u32; 0x80];
        window[MMIO_STATUS / 4] = 0xf; // ACKNOWLEDGE | DRIVER | DRIVER_OK | FEATURES_OK
        window[MMIO_STATUS / 4 + 1] = 0x55;
        let bytes =
            unsafe { core::slice::from_raw_parts_mut(window.as_mut_ptr() as *mut u8, 0x200) };
        assert!(device(Transport::VirtioMmio, bytes).reset());
        assert_eq!(window[MMIO_STATUS / 4], 0);
        assert_eq!(window[MMIO_STATUS / 4 + 1], 0x55, "only the status");
    }

    #[test]
    fn a_reset_zeroes_the_status_byte_of_a_pci_device() {
        let transport = Transport::VirtioPci {
            common: 0x100,
            notify: 0x300,
            isr: 0x200,
            device: 0x400,
            notify_multiplier: 4,
        };
        let mut window = [0xffu8; 0x500];
        assert!(device(transport, &mut window).reset());
        let at = 0x100 + PCI_DEVICE_STATUS;
        assert_eq!(window[at], 0);
        assert_eq!((window[at - 1], window[at + 1]), (0xff, 0xff), "one byte");
    }

    #[test]
    fn an_e1000e_is_reset_with_its_interrupts_masked_and_its_queues_off() {
        let mut window = [0u32; E1000E_RESET_SPAN / 4];
        window[E1000E_RCTL / 4] = 0x0400_8002; // EN | BAM | SECRC
        window[E1000E_TCTL / 4] = 0x0103_f0fa;
        window[E1000E_CTRL / 4] = 0x0000_0040; // SLU
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(window.as_mut_ptr() as *mut u8, E1000E_RESET_SPAN)
        };
        let card = UserDevice {
            kind: E1000E,
            ..device(Transport::Pci, bytes)
        };
        // A window of plain memory keeps the bit set: the card is the one
        // that clears it, so the reset is not taken to have happened --
        // after the second it has, not after a thousand reads.
        use crate::utils::dma_provider::test_clock;
        test_clock::set(0);
        test_clock::set_auto_advance(1);
        assert!(!card.reset());
        let waited = test_clock::now();
        test_clock::set_auto_advance(0);
        assert!(waited >= E1000E_RESET_WAIT_US, "{} us", waited);
        assert_eq!(window[E1000E_IMC / 4], u32::MAX);
        assert_eq!((window[E1000E_RCTL / 4], window[E1000E_TCTL / 4]), (0, 0));
        assert_eq!(window[E1000E_CTRL / 4], 0x40 | E1000E_CTRL_RST);
    }

    #[test]
    fn an_xhci_controller_is_stopped_then_reset() {
        let mut words = [0u32; 0x20];
        // SAFETY: the words' bytes, aligned as the registers are.
        let window =
            unsafe { core::slice::from_raw_parts_mut(words.as_mut_ptr() as *mut u8, 0x80) };
        window[XHCI_CAPLENGTH] = 0x20;
        let op = 0x20;
        window[op..op + 4].copy_from_slice(&(XHCI_CMD_RUN | XHCI_CMD_INTE | 0x100).to_le_bytes());
        window[op + 4..op + 8].copy_from_slice(&XHCI_STS_HALTED.to_le_bytes());
        let ctrl = UserDevice {
            kind: XHCI,
            ..device(Transport::Pci, window)
        };
        assert!(ctrl.reset());
        assert_eq!(window[op..op + 4], XHCI_CMD_RESET.to_le_bytes());
        // One that never halts is not taken for stopped.
        window[op + 4] = 0;
        assert!(!ctrl.reset());
        // Nor one that is gone: its status reads all ones, halted bit
        // and all, and it is not told to reset either.
        window[op..op + 4].copy_from_slice(&XHCI_CMD_RUN.to_le_bytes());
        window[op + 4..op + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(!ctrl.reset());
        assert_eq!(window[op..op + 4], 0u32.to_le_bytes(), "stopped, not reset");
    }

    /// A configuration space of 256 bytes, as dwords.
    struct Config(core::cell::RefCell<[u32; 64]>);

    impl Config {
        fn read(&self, at: u16) -> u32 {
            self.0.borrow()[at as usize / 4]
        }
        fn write(&self, at: u16, v: u32) {
            self.0.borrow_mut()[at as usize / 4] = v;
        }
    }

    /// A function that could not be reset is taken off the bus: no bus
    /// mastering, INTx disabled, MSI and MSI-X off, and nothing else moved
    /// -- its status bits (cleared by writing ones) included.
    #[test]
    fn a_function_that_could_not_be_reset_is_taken_off_the_bus() {
        let cfg = Config(core::cell::RefCell::new([0; 64]));
        // Memory and bus master on; status: capability list, and a master
        // abort recorded (bit 13), which must survive.
        cfg.write(PCI_COMMAND, 1 << (16 + 13) | PCI_STATUS_CAP_LIST | 0b110);
        cfg.write(PCI_CAPABILITY_LIST, 0x50);
        // Power management at 0x50, then MSI at 0x60 (enabled, four
        // vectors), then MSI-X at 0x70 (enabled), the end.
        cfg.write(0x50, 0x6000 | 0x01);
        cfg.write(0x60, (1 << 16 | 2 << 20) | 0x7000 | PCI_CAP_ID_MSI);
        cfg.write(0x70, (PCI_MSIX_ENABLE | 0x1f << 16) | PCI_CAP_ID_MSIX);
        assert!(quiesce_function(|a| cfg.read(a), |a, v| cfg.write(a, v)));
        assert_eq!(cfg.read(PCI_COMMAND), 0b010 | PCI_COMMAND_INTX_DISABLE);
        assert_eq!(cfg.read(0x50), 0x6001, "not MSI: left alone");
        assert_eq!(cfg.read(0x60), 2 << 20 | 0x7000 | PCI_CAP_ID_MSI);
        assert_eq!(
            cfg.read(0x70),
            PCI_MSIX_MASKALL | 0x1f << 16 | PCI_CAP_ID_MSIX
        );
    }

    /// A function that is gone reads all ones and is written nothing; a
    /// capability list that loops is walked a bounded number of times.
    #[test]
    fn a_gone_function_is_left_and_a_looping_list_ends() {
        let gone = Config(core::cell::RefCell::new([u32::MAX; 64]));
        assert!(!quiesce_function(|a| gone.read(a), |a, v| gone.write(a, v)));
        assert!(gone.0.borrow().iter().all(|&w| w == u32::MAX));

        let looped = Config(core::cell::RefCell::new([0; 64]));
        looped.write(PCI_COMMAND, PCI_STATUS_CAP_LIST | PCI_COMMAND_MASTER);
        looped.write(PCI_CAPABILITY_LIST, 0x40);
        looped.write(0x40, 0x4000 | PCI_CAP_ID_MSI | PCI_MSI_ENABLE);
        let writes = core::cell::Cell::new(0);
        assert!(quiesce_function(
            |a| looped.read(a),
            |a, v| {
                writes.set(writes.get() + 1);
                looped.write(a, v)
            }
        ));
        assert!(writes.get() <= 1 + 48);
        assert_eq!(looped.read(0x40) & PCI_MSI_ENABLE, 0);
    }

    #[test]
    fn an_hda_controller_stops_its_rings_and_streams_then_goes_into_reset() {
        let mut words = [0u32; 0x40];
        // SAFETY: the words' bytes, aligned as the registers are.
        let window =
            unsafe { core::slice::from_raw_parts_mut(words.as_mut_ptr() as *mut u8, 0x100) };
        // One output stream, one input, no bidirectional.
        window[HDA_GCAP..HDA_GCAP + 2].copy_from_slice(&0x1100u16.to_le_bytes());
        window[HDA_GCTL] = 0x01;
        window[HDA_CORBCTL] = 0x02;
        window[HDA_RIRBCTL] = 0x03;
        window[HDA_SD_BASE] = 0x02;
        window[HDA_SD_BASE + HDA_SD_LEN] = 0x02;
        window[HDA_SD_BASE + 2] = 0x40; // the stream tag: not the run byte
        let ctrl = UserDevice {
            kind: HDA,
            ..device(Transport::Pci, window)
        };
        assert!(ctrl.reset());
        assert_eq!(window[HDA_GCTL], 0);
        assert_eq!((window[HDA_CORBCTL], window[HDA_RIRBCTL]), (0, 0));
        assert_eq!(
            (window[HDA_SD_BASE], window[HDA_SD_BASE + HDA_SD_LEN]),
            (0, 0)
        );
        assert_eq!(window[HDA_SD_BASE + 2], 0x40);
    }

    #[test]
    fn an_nvme_controller_is_reset_by_clearing_its_enable_bit() {
        let mut window = [0u32; 0x40 / 4];
        window[NVME_CC / 4] = 0x0046_0001; // IOSQES, IOCQES, EN
        window[NVME_CSTS / 4] = 0; // plain memory: "ready" already clear
        let bytes =
            unsafe { core::slice::from_raw_parts_mut(window.as_mut_ptr() as *mut u8, 0x40) };
        let ctrl = UserDevice {
            kind: NVME,
            ..device(Transport::Pci, bytes)
        };
        assert!(ctrl.reset());
        assert_eq!(window[NVME_CC / 4], 0x0046_0000, "only EN");
        // A window too short for CSTS is not touched.
        let mut short = [0xffu8; NVME_CSTS];
        let ctrl = UserDevice {
            kind: NVME,
            ..device(Transport::Pci, &mut short)
        };
        assert!(!ctrl.reset());
        assert!(short.iter().all(|b| *b == 0xff));
    }

    #[test]
    fn a_running_nvme_controller_is_shut_down_in_order_before_its_reset() {
        assert_eq!(nvme_cc_shutdown(0x0046_0001), 0x0046_4001);
        assert_eq!(nvme_cc_shutdown(0x0046_8001), 0x0046_4001, "not abrupt");
        let nvme = |cc: u32, csts: u32| {
            let window: &'static mut [u32] =
                alloc::boxed::Box::leak(alloc::boxed::Box::new([0u32; 0x40 / 4]));
            window[NVME_CC / 4] = cc;
            window[NVME_CSTS / 4] = csts;
            let p = window.as_mut_ptr();
            let bytes = unsafe { core::slice::from_raw_parts_mut(p as *mut u8, 0x40) };
            let ctrl = UserDevice {
                kind: NVME,
                ..device(Transport::Pci, bytes)
            };
            (ctrl, move |off: usize| unsafe { p.add(off / 4).read() })
        };
        // Running, and (plain memory) already saying the shutdown is done.
        let (ctrl, reg) = nvme(0x0046_0001, NVME_CSTS_RDY | NVME_CSTS_SHST_DONE);
        assert!(ctrl.nvme_shutdown());
        assert_eq!(reg(NVME_CC), 0x0046_4001, "SHN = normal, still enabled");
        // The reset after it leaves neither bit.
        ctrl.reset();
        assert_eq!(reg(NVME_CC), 0x0046_0000);
        // Not enabled, not ready, failed, or gone: nothing to shut down (or
        // nothing that would), nothing written.
        for (cc, csts) in [
            (0x0046_0000, NVME_CSTS_RDY),
            (0x0046_0001, 0),
            (0x0046_0001, NVME_CSTS_RDY | NVME_CSTS_CFS),
            (u32::MAX, u32::MAX),
        ] {
            let (ctrl, reg) = nvme(cc, csts);
            assert!(!ctrl.nvme_shutdown());
            assert_eq!(reg(NVME_CC), cc);
        }
        // Another kind of device is not touched.
        let (ctrl, reg) = nvme(0x0046_0001, NVME_CSTS_RDY | NVME_CSTS_SHST_DONE);
        let ctrl = UserDevice { kind: AHCI, ..ctrl };
        assert!(!ctrl.nvme_shutdown());
        assert_eq!(reg(NVME_CC), 0x0046_0001);
    }

    #[test]
    fn the_boot_framebuffer_is_found_in_the_gpu_bar_that_holds_it() {
        let mut place = PciPlace::default();
        place.bars[0] = (0xde00_0000, 0x100_0000);
        // A GeForce BAR1 is 64-bit: BAR 2 is its upper half.
        place.bars[1] = (0xc000_0000, 0x1000_0000);
        assert!(bars_hold(Some(&place), Some(0xc000_0000)));
        assert!(bars_hold(Some(&place), Some(0xc0ff_f000)));
        assert!(!bars_hold(Some(&place), Some(0xd000_0000)), "past BAR1");
        assert!(!bars_hold(Some(&place), Some(0x8000_0000)), "another GPU's");
        assert!(!bars_hold(Some(&place), None), "no framebuffer");
        assert!(!bars_hold(None, Some(0xc000_0000)), "no PCI place");
    }

    #[test]
    fn an_ahci_controller_is_reset_with_its_hba_reset_bit() {
        let mut window = [0u32; 0x10 / 4];
        window[AHCI_GHC / 4] = 0x8000_0002; // AE, IE
        let bytes =
            unsafe { core::slice::from_raw_parts_mut(window.as_mut_ptr() as *mut u8, 0x10) };
        let hba = UserDevice {
            kind: AHCI,
            ..device(Transport::Pci, bytes)
        };
        // Plain memory keeps the bit: the reset is not taken as done.
        assert!(!hba.reset());
        assert_eq!(window[AHCI_GHC / 4], 0x8000_0003);
    }

    #[test]
    fn a_pci_function_of_another_kind_is_not_reset() {
        let mut window = [0xffu8; E1000E_RESET_SPAN];
        assert!(!device(Transport::Pci, &mut window).reset());
        assert!(window.iter().all(|b| *b == 0xff));
        let mut short = [0xffu8; E1000E_TCTL];
        let card = UserDevice {
            kind: E1000E,
            ..device(Transport::Pci, &mut short)
        };
        assert!(!card.reset());
        assert!(short.iter().all(|b| *b == 0xff));
    }

    #[test]
    fn a_device_on_ports_is_reached_only_inside_its_window() {
        let ports = UserDevice {
            kind: I8042,
            index: 0,
            transport: Transport::Ports,
            paddr: I8042_PORT,
            size: I8042_SPAN,
            irq: Some(I8042_KBD_IRQ),
            vaddr: None,
            pci_id: 0,
            pci: None,
            claimed: AtomicBool::new(false),
            gone: AtomicBool::new(false),
        };
        assert_eq!(ports.port(0, 1), Some(0x60));
        assert_eq!(ports.port(4, 1), Some(0x64));
        assert_eq!(ports.port(5, 1), None, "past the window");
        assert_eq!(ports.port(4, 2), None, "runs past it");
        assert_eq!(ports.port(0, 3), None, "no such width");
        assert_eq!(ports.port(usize::MAX, 1), None);
        let mut window = [0u8; 8];
        let memory = device(Transport::VirtioMmio, &mut window);
        assert_eq!(memory.port(0, 1), None, "memory is not ports");
        // A kind of ports this does not know how to stop.
        let other = UserDevice {
            kind: NVME,
            ..ports
        };
        assert!(!other.reset());
    }

    #[test]
    fn a_device_that_cannot_be_reached_is_not_reset() {
        let mut window = [0u8; 0x200];
        let unmapped = UserDevice {
            vaddr: None,
            ..device(Transport::VirtioMmio, &mut window)
        };
        assert!(!unmapped.reset());
        // A window that ends before the register: nothing is written.
        let mut short = [0xffu8; MMIO_STATUS];
        assert!(!device(Transport::VirtioMmio, &mut short).reset());
        assert!(short.iter().all(|b| *b == 0xff));
        let transport = Transport::VirtioPci {
            common: 0x1f0,
            notify: 0,
            isr: 0,
            device: 0,
            notify_multiplier: 0,
        };
        assert!(!device(transport, &mut window).reset());
    }

    #[test]
    fn the_first_network_card_is_left_to_userspace_without_a_word() {
        // Nothing said: the card, and it was not named.
        assert_eq!(wanted(None, true), [((VIRTIO_NET, 0), false)]);
        assert_eq!(wanted(Some(""), true), [((VIRTIO_NET, 0), false)]);
        // A disk named: the disk, and the card as well.
        assert_eq!(
            wanted(Some("virtio-blk@1"), true),
            [((VIRTIO_BLK, 1), true), ((VIRTIO_NET, 0), false)]
        );
        // A card named, the first or another: that one and no other.
        assert_eq!(
            wanted(Some("virtio-net@0"), true),
            [((VIRTIO_NET, 0), true)]
        );
        assert_eq!(
            wanted(Some("virtio-net@1,virtio-blk@0"), true),
            [((VIRTIO_NET, 1), true), ((VIRTIO_BLK, 0), true)]
        );
        // A boot that wants no card left by itself has what it names.
        assert_eq!(wanted(None, false), []);
        assert_eq!(
            wanted(Some("virtio-blk@1"), false),
            [((VIRTIO_BLK, 1), true)]
        );
        assert_eq!(
            wanted(Some("virtio-net@0"), false),
            [((VIRTIO_NET, 0), true)]
        );
        // An item that names no device changes nothing.
        assert_eq!(wanted(Some("floppy@0"), true), [((VIRTIO_NET, 0), false)]);
    }

    // The global state is set once per process, so one test walks it.
    #[test]
    fn every_disk_and_only_the_wanted_card_are_reserved() {
        set_reservation(Some("virtio-net@0"), true);
        let base = SEEN[0].load(Ordering::Acquire) + SEEN[1].load(Ordering::Acquire);
        // Other tests may not count devices, so the index is absolute only
        // when this test starts from zero.
        if base != 0 {
            return;
        }
        let wired = |irq| Wiring {
            irq: Some(irq),
            vaddr: None,
        };
        // Every disk, named or not: the kernel has no disk driver.
        for (n, paddr) in [0x1000, 0x2000, 0x3000].iter().copied().enumerate() {
            assert!(reserve_virtio_blk(
                Transport::VirtioMmio,
                paddr,
                0x200,
                wired(n + 1)
            ));
        }
        let dev = find(VIRTIO_BLK, 1).unwrap();
        assert_eq!((dev.paddr, dev.size, dev.irq), (0x2000, 0x200, Some(2)));
        assert!(find(VIRTIO_BLK, 0).is_some());
        assert!(find(VIRTIO_BLK, 2).is_some());
        assert!(find(VIRTIO_BLK, 3).is_none());
        // Each kind counts its own devices: the first card is #0 whatever
        // number of disks came before it.
        assert!(reserve_virtio_net(
            Transport::VirtioMmio,
            0x4000,
            0x200,
            wired(4)
        ));
        assert!(!reserve_virtio_net(
            Transport::VirtioMmio,
            0x5000,
            0x200,
            wired(5)
        ));
        let card = find(VIRTIO_NET, 0).unwrap();
        assert_eq!((card.paddr, card.irq), (0x4000, Some(4)));
        assert!(find(VIRTIO_NET, 1).is_none());
    }
}

#[cfg(test)]
mod policy_tests;
