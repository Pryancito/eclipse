use crate::arch::timer::set_next_trigger;
use crate::common::vm::GenericPageTable;
use crate::drivers;
use crate::hal_fn::mem::phys_to_virt;
use crate::imp::config::VIRTIO_BASE;
use crate::{CachePolicy, MMUFlags, PhysAddr, VirtAddr, KCONFIG};
use alloc::sync::Arc;
use zcore_drivers::builder::{DevicetreeDriverBuilder, IoMapper};
use zcore_drivers::irq::gic_400;
use zcore_drivers::scheme::IrqScheme;
use zcore_drivers::uart::{BufferedUart, Pl011Uart};
use zcore_drivers::utils::devicetree::{check_fdt_header, FDT_HEADER_SIZE};
use zcore_drivers::virtio::{VirtIOHeader, VirtIoBlk};
use zcore_drivers::Device;

pub fn init_early() {
    // See the x86_64 note: before any probe, so a driver that finds a
    // hot-pluggable device during bring-up has somewhere to publish it.
    drivers::install_hotplug_sink();
    let uart = Pl011Uart::new(phys_to_virt(KCONFIG.uart_base));
    let uart = Arc::new(uart);
    // Before the GIC is built: it reads the policy once, there.
    crate::cmdline::apply_irq_routing(&super::cmdline());
    crate::kstats::install_irq_observer();
    let gic = gic_400::init(
        phys_to_virt(KCONFIG.gic_base + 0x1_0000),
        phys_to_virt(KCONFIG.gic_base),
    );
    gic.irq_enable(30);
    // The console: delivered to every online core under the default
    // `irq_routing=spread`, so one core that stops taking interrupts does not
    // take the serial console with it. Before the enable, so it is never
    // routed anywhere narrower.
    gic.route_to_every_cpu(33);
    gic.irq_enable(33);
    gic.irq_enable(IPI_SGI);
    gic.register_handler(33, Arc::new(handle_uart_irq)).ok();
    gic.register_handler(30, Arc::new(handle_timer_irq)).ok();
    gic.register_handler(IPI_SGI as usize, Arc::new(handle_ipi))
        .ok();
    drivers::add_device(Device::Irq(Arc::new(gic)));
    drivers::add_device(Device::Uart(BufferedUart::new(uart)));
}

pub fn init() {
    // The QEMU virt machine exposes a bank of virtio-mmio transports, and the
    // firmware boot disk is not guaranteed to occupy the first one.  A block
    // device is optional (the Zircon ZBI is linked into the kernel), so do not
    // abort boot when this slot is empty.
    let cmdline = super::cmdline();
    let (udriver, net_by_default) = crate::cmdline::user_devices(&cmdline);
    zcore_drivers::user::set_reservation(udriver, net_by_default);
    // Every virtio disk goes to the driver in userspace but the first when
    // there is no initrd: the root comes from that one, and it is the one
    // disk the kernel still drives.
    zcore_drivers::user::keep_boot_disk(super::init_ram_disk().is_none());
    // The virtio input devices, for their drivers in userspace, which
    // still reach the consoles: the kernel has none.
    zcore_drivers::user::leave_input(crate::cmdline::user_input(&cmdline));
    zcore_drivers::user::leave_console(crate::cmdline::user_console(&cmdline));
    zcore_drivers::user::leave_virtio_gpu(crate::cmdline::user_virtio_gpu(&cmdline));
    zcore_drivers::user::leave_genet(crate::cmdline::user_genet(&cmdline));
    zcore_drivers::user::leave_macb(crate::cmdline::user_macb(&cmdline));
    // The xHCI USB controllers, for udrv-xhci in userspace, which serves
    // their keyboards, pointers, hubs and disks: `uxhci=kernel` keeps them.
    zcore_drivers::user::leave_xhci(udriver, crate::cmdline::user_xhci(&cmdline));
    crate::cmdline::warn_retired(&cmdline);
    let slot0 = unsafe { &mut *(phys_to_virt(VIRTIO_BASE) as *mut VirtIOHeader) };
    if !reserved_for_userspace(slot0, 0) {
        if let Ok(virtio_blk) = VirtIoBlk::new(slot0) {
            drivers::add_device(Device::Block(Arc::new(virtio_blk)));
        }
    }
    // The other transports of the bank are never bound by the kernel; they
    // are only looked at, so that a disk on one of them goes to its driver
    // in userspace (the disk above counts as the first).
    for slot in 1..VIRTIO_SLOTS_MAPPED {
        let header =
            unsafe { &mut *(phys_to_virt(VIRTIO_BASE + slot * VIRTIO_SLOT) as *mut VirtIOHeader) };
        reserved_for_userspace(header, slot);
    }
    let found = probe_devicetree();
    super::vgic::probe(found.gic_virt);
    #[cfg(not(feature = "no-pci"))]
    probe_pci(found);
    #[cfg(feature = "no-pci")]
    let _ = found;
}

/// Where QEMU's `virt` puts its device tree for a firmware boot: the base
/// of RAM.
const QEMU_DTB: usize = 0x4000_0000;

/// What the device tree says of the PCIe bridge and the SMMU, for
/// [`probe_pci`].
#[derive(Default)]
struct Found {
    pci: Option<zcore_drivers::bus::pci::host::PciHost>,
    /// Base, length and phandle.
    smmu: Option<(u64, u64, u32)>,
    /// The GIC's virtualization extensions, for KVM's in-kernel vGIC.
    gic_virt: Option<zcore_drivers::utils::devicetree::GicV2Virt>,
}

/// The phandle of the SMMU in use: the bridge's `iommu-map` names it.
static SMMU_PHANDLE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// The stream id the SMMU sees requester `rid` with, by the bridge's
/// `iommu-map`. `None` for one the map gives to no SMMU, or another one.
#[cfg(not(feature = "no-pci"))]
fn stream_of(rid: u16) -> Option<u32> {
    let (iommu, sid) = zcore_drivers::bus::pci::host()?.stream_for(rid)?;
    (iommu == SMMU_PHANDLE.load(core::sync::atomic::Ordering::Relaxed)).then_some(sid)
}

/// The PCIe bus, when the device tree describes a bridge where this kernel
/// reaches it (QEMU `virt`'s high ECAM window), and the SMMUv3 in front of
/// it, unless `iommu=off`.
#[cfg(not(feature = "no-pci"))]
fn probe_pci(found: Found) {
    use zcore_drivers::bus::pci::{self, PCI_BASE, PCI_CONFIG_SIZE};
    let Some(host) = found.pci else {
        return;
    };
    if host.ecam.0 as usize != PCI_BASE || (host.ecam.1 as usize) < PCI_CONFIG_SIZE {
        warn!(
            "pci: the bridge's window is {:#x}+{:#x}, not the {PCI_BASE:#x}+{PCI_CONFIG_SIZE:#x} this kernel reaches; PCI left alone",
            host.ecam.0, host.ecam.1
        );
        return;
    }
    if IoMapperImpl
        .query_or_map(PCI_BASE, PCI_CONFIG_SIZE)
        .is_none()
    {
        warn!("pci: failed to map the ECAM window at {PCI_BASE:#x}");
        return;
    }
    info!(
        "pci: bridge at {PCI_BASE:#x}, buses {}..={}, {} INTx routes",
        host.buses.0,
        host.buses.1,
        host.intx.len()
    );
    pci::set_host(host);
    // Only what is left to userspace: the kernel drives no PCI function
    // here.
    zcore_drivers::bus::pci_drivers::init_for_userspace();
    match pci::init(Some(Arc::new(IoMapperImpl))) {
        Ok(devices) => {
            devices.into_iter().for_each(drivers::add_device);
            crate::drivers::watch_pci_slots();
        }
        Err(err) => warn!("pci: the scan failed: {err:?}"),
    }
    let Some((base, len, phandle)) = found.smmu else {
        return;
    };
    if crate::cmdline::value(&super::cmdline(), "iommu") == Some("off") {
        crate::klog_info!("iommu: iommu=off: SMMUv3 at {base:#x} left off");
        return;
    }
    let span = crate::common::smmuv3::reg::SPAN;
    if (len as usize) < span {
        warn!("iommu: smmuv3 at {base:#x}: a window of {len:#x} bytes is too small");
        return;
    }
    let Some(regs) = IoMapperImpl.query_or_map(base as usize, span) else {
        warn!("iommu: smmuv3 at {base:#x}: its registers cannot be mapped");
        return;
    };
    SMMU_PHANDLE.store(phandle, core::sync::atomic::Ordering::Relaxed);
    super::smmuv3::init(regs, base as usize, stream_of);
}

/// The stride of QEMU `virt`'s bank of virtio-mmio transports.
const VIRTIO_SLOT: usize = 0x200;
/// The transports reachable through the one page `vm.rs` maps at
/// [`VIRTIO_BASE`]: QEMU puts `virtio-mmio-bus.N` at slot `N`.
const VIRTIO_SLOTS_MAPPED: usize = crate::PAGE_SIZE / VIRTIO_SLOT;
/// QEMU `virt` wires transport `N` to SPI `16 + N`, GIC INTID `48 + N`.
const VIRTIO_FIRST_INTID: usize = 48;

/// Whether the transport at `slot` holds a virtio disk, network card,
/// input device or console that the command line leaves to userspace. Every one seen is counted in its
/// kind, reserved or not.
fn reserved_for_userspace(header: &VirtIOHeader, slot: usize) -> bool {
    use zcore_drivers::virtio::DeviceType;
    if !header.verify() {
        return false;
    }
    let kind = match header.device_type() {
        DeviceType::Block => zcore_drivers::user::VIRTIO_BLK,
        DeviceType::Network => zcore_drivers::user::VIRTIO_NET,
        // An input device: the kernel drives none on this bank either.
        DeviceType::Input => zcore_drivers::user::VIRTIO_INPUT,
        // A console (`virtconsole`): the kernel's only one is the UART.
        DeviceType::Console => zcore_drivers::user::VIRTIO_CONSOLE,
        _ => return false,
    };
    zcore_drivers::user::reserve_if(
        kind,
        true,
        zcore_drivers::user::Transport::VirtioMmio,
        VIRTIO_BASE + slot * VIRTIO_SLOT,
        VIRTIO_SLOT,
        || zcore_drivers::user::Wiring {
            irq: Some(VIRTIO_FIRST_INTID + slot),
            // The page `vm.rs` maps for the whole bank; the kernel resets
            // the device through it when its driver dies.
            vaddr: Some(header as *const VirtIOHeader as usize),
        },
    )
}

struct IoMapperImpl;

impl IoMapper for IoMapperImpl {
    fn query_or_map(&self, paddr: PhysAddr, size: usize) -> Option<VirtAddr> {
        let vaddr = phys_to_virt(paddr);
        let mut pt = super::vm::kernel_page_table().lock();
        if let Ok((paddr_mapped, _, _)) = pt.query(vaddr) {
            if paddr_mapped == paddr {
                return Some(vaddr);
            }
            warn!("IoMapper::query_or_map: not linear mapping: vaddr={vaddr:#x}, paddr={paddr_mapped:#x}");
            return None;
        }
        let size = crate::addr::align_up(size);
        let flags = MMUFlags::READ
            | MMUFlags::WRITE
            | MMUFlags::HUGE_PAGE
            | MMUFlags::DEVICE
            | MMUFlags::from_bits_truncate(CachePolicy::UncachedDevice as usize);
        match pt.map_cont(vaddr, size, paddr, flags) {
            Ok(()) => Some(vaddr),
            Err(err) => {
                warn!(
                    "IoMapper::query_or_map: failed to map {:#x?} => {paddr:#x}: {err:?}",
                    vaddr..vaddr + size
                );
                None
            }
        }
    }
}

/// Maps `len` bytes of ordinary memory at `paddr`, page by page, leaving
/// alone the pages that are mapped already.
///
/// The windows of a device go through [`IoMapperImpl`], which maps a whole
/// range at once as uncached device memory. A device tree blob is neither:
/// it is bytes in RAM, it wants to be readable and cached, and the range it
/// sits in is **partly mapped already** --- the physical frames the kernel
/// got from the memory map are linear-mapped at boot, and a blob the firmware
/// left below the kernel is not among them. `map_cont` over such a range
/// fails on the first page that is already there, so the pages are done one
/// at a time.
fn map_memory(paddr: PhysAddr, len: usize) -> Option<VirtAddr> {
    use crate::PAGE_SIZE;
    let first = crate::addr::align_down(paddr);
    let last = crate::addr::align_up(paddr + len);
    let mut pt = super::vm::kernel_page_table().lock();
    let mut at = first;
    while at < last {
        let vaddr = phys_to_virt(at);
        match pt.query(vaddr) {
            Ok((mapped, _, _)) if mapped == at => {}
            Ok((mapped, _, _)) => {
                warn!("dtb: {vaddr:#x} is mapped to {mapped:#x}, not to {at:#x}");
                return None;
            }
            Err(_) => {
                if let Err(err) = pt.map_cont(vaddr, PAGE_SIZE, at, MMUFlags::READ) {
                    warn!("dtb: failed to map {vaddr:#x} => {at:#x}: {err:?}");
                    return None;
                }
            }
        }
        at += PAGE_SIZE;
    }
    Some(phys_to_virt(paddr))
}

/// Walks a device tree blob, if the command line said where one is, and adds
/// what it finds.
///
/// **Nothing is walked without `dtb=0x…`.** `rayboot` passes no device tree
/// pointer, so without the hatch there is no address to walk and the boot is
/// exactly the one above, on the bases in `KCONFIG`. The one exception reads
/// and walks nothing: under QEMU (`firmware_type`), the tree `virt` leaves
/// at the base of RAM is read for the PCIe bridge and the SMMU only, which
/// [`probe_pci`] uses. That is deliberate --- the hardcoded bases stay the fallback,
/// and a tree that is missing, unreadable or wrong must not cost the machine
/// the console it already has.
///
/// Two kinds of device are **not** taken from the tree even when it describes
/// them: the interrupt controller and the UART. Both are up before there is a
/// tree to read, `init_early` registered them, and a second driver for either
/// would be a second driver for the same silicon. The controller the tree
/// names is handed to the walk instead, which is what `adopt_intc` is for.
///
/// The command line comes from [`super::cmdline`], the owned copy
/// `primary_init_early` took, and NOT from `KCONFIG.cmdline`. That field is a
/// `&'static str` whose bytes live in rayboot's own allocation, low in RAM
/// (`0x785x_xxxx` on the QEMU `virt` machine), reachable only through
/// TTBR0_EL1 --- and `vm::init` sets TTBR0_EL1 to 0 the moment it activates
/// the kernel table, which `boot::primary_init` does BEFORE it calls
/// `arch::primary_init` and therefore before this runs. Reading that slice
/// here was a kernel page fault on the first byte of the command line, on
/// every case of `Linux Other Test Baremetal (aarch64)`:
///
/// ```text
/// ########## jump to kernel ##########
/// [ipi-watch] armed: ...
/// [KERNEL PAGE FAULT] vaddr=0x78525ba7 is a user-half address in a kernel
///                     code slot ... flags=READ rip=0x0
/// ```
///
/// The fault came before the `dtb=` test could fail, so it did not need the
/// hatch to be open: every aarch64 boot died here. See
/// `cmdline::aarch64_boot_cmdline_tests` for the regression guard.
fn probe_devicetree() -> Found {
    let cmdline = super::cmdline();
    let (paddr, walk) = match crate::cmdline::dtb_paddr(&cmdline) {
        Some(paddr) => {
            info!("dtb: the command line puts a device tree blob at {paddr:#x}");
            (paddr, true)
        }
        // QEMU's `virt` leaves the tree it made at the start of RAM for the
        // firmware, and the firmware leaves it there. The header is
        // checked before anything is believed.
        // Only the PCIe bridge and the SMMU are read from that one: the
        // devices the boot always had stay as they were.
        None if super::firmware_type() == "QEMU" => {
            info!("dtb: QEMU: looking for the device tree blob at {QEMU_DTB:#x}");
            (QEMU_DTB, false)
        }
        None => return Found::default(),
    };
    // The header first, and only as much as it says afterwards: `map_memory`
    // is the one thing here that touches the page table, and the blob decides
    // how much of it. Mapping the header alone and handing the address
    // straight to the builder would fault on the first byte past it, because
    // the builder reads `totalsize` and walks all of it.
    let Some(vaddr) = map_memory(paddr, FDT_HEADER_SIZE) else {
        return Found::default();
    };
    // SAFETY: `map_memory` just made these bytes readable.
    let header = unsafe { core::slice::from_raw_parts(vaddr as *const u8, FDT_HEADER_SIZE) };
    let totalsize = match check_fdt_header(header) {
        Ok(totalsize) => totalsize,
        Err(err) => {
            warn!("dtb: {paddr:#x} does not hold a blob this kernel can read: {err:?}");
            return Found::default();
        }
    };
    if map_memory(paddr, totalsize).is_none() {
        return Found::default();
    }
    let tree = zcore_drivers::utils::devicetree::Devicetree::from(vaddr).ok();
    let found = Found {
        pci: tree.as_ref().and_then(|t| t.pci_host()),
        smmu: tree.as_ref().and_then(|t| t.smmuv3()),
        gic_virt: tree.as_ref().and_then(|t| t.gic_v2_virt()),
    };
    // The wall clock, from the board's RTC (QEMU `virt`: a PL031). Read
    // whether or not the tree is walked: a clock is only read, never bound.
    crate::timer::wall_clock_from_dt_rtc(tree.as_ref().and_then(|t| t.rtc()), |paddr, len| {
        IoMapperImpl.query_or_map(paddr, len)
    });
    if !walk {
        return found;
    }
    let gic: Arc<dyn IrqScheme> = match drivers::all_irq().first() {
        Some(gic) => gic.clone(),
        None => {
            warn!("dtb: no interrupt controller is up yet, so the tree cannot be walked");
            return found;
        }
    };
    let builder = match DevicetreeDriverBuilder::new(vaddr, IoMapperImpl) {
        Ok(builder) => builder
            // The Pi 4 writes the first and the `virt` machine of QEMU the
            // second; a kernel that boots on both says both.
            .adopt_intc("arm,gic-400", gic.clone())
            .adopt_intc("arm,cortex-a15-gic", gic),
        Err(err) => {
            warn!("dtb: {vaddr:#x} does not hold a blob this kernel can read: {err:?}");
            return found;
        }
    };
    let devices = match builder.build() {
        Ok(devices) => devices,
        Err(err) => {
            warn!("dtb: the walk failed: {err:?}");
            return found;
        }
    };
    for dev in devices {
        match dev {
            Device::Irq(_) | Device::Uart(_) => {
                info!("dtb: {dev:?} is already up, leaving it alone");
            }
            dev => {
                info!("dtb: adding {dev:?}");
                drivers::add_device(dev);
            }
        }
    }
    found
}

/// The SGI `send_ipi` raises for a TLB shootdown (GICD_SGIR with SGIINTID 0).
const IPI_SGI: u32 = 0;

fn handle_timer_irq() {
    set_next_trigger();
    crate::timer::timer_tick();
}

/// Drain and acknowledge this CPU's TLB-shootdown queue.
///
/// Nothing was registered for this interrupt. `send_ipi` published the request
/// and rang SGI 0, and on the receiving side the GIC dispatched it to no one:
/// the entry stayed queued and no watermark was ever published, so the
/// initiator -- whose wait has no timeout, and whose NMI escalation is
/// x86-only -- spun on it. What made this survive at all is the ticket lock's
/// spin pump, which drains the queue for a CPU that happens to be contending
/// on a lock; a target running user code, or idle, starved. That is the
/// intermittent `[tlb-shootdown] slow ack wait spins=16777216` on this
/// architecture, and why it depends on what the guest was doing.
fn handle_ipi() {
    crate::common::ipi::tlb_shootdown_ack();
}

fn handle_uart_irq() {
    crate::drivers::all_uart().first_unwrap().handle_irq(0);
}
