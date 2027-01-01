//! [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM): handing a device
//! the kernel left alone to the process that will drive it, and taking it
//! back when that process is gone.
//!
//! A driver that dies leaves its device running: queues set up, pointing at
//! memory the process pinned for it, an interrupt line with a handler. So
//! the kernel keeps hold of that memory past the process, resets the device
//! (the one thing it ever does to it), and only then lets the memory and the
//! line go and the device be claimed again. That is what lets whoever
//! started the driver simply start it again.

use super::{
    CLAIM_WORDS, ECLIPSE_DEVICE_VIRTIO_BLK, ECLIPSE_DEVICE_VIRTIO_NET,
    ECLIPSE_TRANSPORT_VIRTIO_MMIO, ECLIPSE_TRANSPORT_VIRTIO_PCI,
};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::time::Duration;
use kernel_hal::drivers::scheme::IrqScheme;
use kernel_hal::drivers::user::{self, Transport};
use kernel_hal::{CachePolicy, PAGE_SIZE};
use zircon_object::dev::{BusTransactionInitiator, Interrupt, Iommu, IrqLine};
use zircon_object::object::{Handle, HandleValue, KernelObject, KoID, Rights, Signal};
use zircon_object::task::Process;
use zircon_object::vm::VmObject;
use zircon_object::{ZxError, ZxResult};

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) kind: an Intel
/// e1000e network card (an 82574/82583 or a PCH part: 82579, I217 to
/// I219), left to userspace by `udriver=e1000e@N`; word 4 says which.
pub const ECLIPSE_DEVICE_E1000E: usize = 3;

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) kind: an NVMe
/// controller, left to userspace by `udriver=nvme@N`. Its transport is
/// [`ECLIPSE_TRANSPORT_PCI`]: the window is BAR 0, the controller's
/// registers and doorbells.
pub const ECLIPSE_DEVICE_NVME: usize = 4;

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) kind: an AHCI
/// controller, left to userspace by `udriver=ahci@N`. Its transport is
/// [`ECLIPSE_TRANSPORT_PCI`]: the window is BAR 5 (ABAR), the HBA's
/// registers and each port's.
pub const ECLIPSE_DEVICE_AHCI: usize = 5;
/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) kind: a virtio
/// input device, left to userspace by `udriver=virtio-input@N`.
pub const ECLIPSE_DEVICE_VIRTIO_INPUT: usize = 6;

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) kinds: the
/// keyboard and the aux port of the PC's i8042, left to userspace by
/// `udriver=i8042@0`. Their transport is [`ECLIPSE_TRANSPORT_PORTS`]; each
/// has its own line, and one driver holds both.
pub const ECLIPSE_DEVICE_I8042: usize = 7;
pub const ECLIPSE_DEVICE_I8042_AUX: usize = 8;

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) kind: an Intel HD
/// Audio controller, left to userspace by `udriver=hda@N`. Its window is
/// its memory BAR ([`ECLIPSE_TRANSPORT_PCI`]).
pub const ECLIPSE_DEVICE_HDA: usize = 9;

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) kind: an xHCI USB
/// controller, left to userspace by `udriver=xhci@N`. Its window is its
/// memory BAR ([`ECLIPSE_TRANSPORT_PCI`]).
pub const ECLIPSE_DEVICE_XHCI: usize = 10;

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) kind: a PCI
/// function left to userspace by its identity, `udriver=pci-VVVV-DDDD@N`.
/// Argument 3 is that identity, `vendor << 16 | device`, and the index
/// counts the functions that have it. Its window is its first memory BAR
/// ([`ECLIPSE_TRANSPORT_PCI`]). The kernel knows no way to stop it, so once
/// its driver is gone it stays out of use until the next boot.
pub const ECLIPSE_DEVICE_PCI: usize = 11;

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) kind: an NVIDIA
/// GPU, left to userspace by `udriver=nvidia@N`. Its window is BAR 0, the
/// GPU's registers ([`ECLIPSE_TRANSPORT_PCI`], word 4 its identity); its
/// other BARs and its configuration space are reached through
/// `ECLIPSE_DEVICE_PCI_FN`.
pub const ECLIPSE_DEVICE_NVIDIA: usize = 12;

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) kind: an AMD
/// PCnet network card, its first left to userspace unasked as the first
/// e1000e is. Its window is BAR 1, the memory one, the same registers as
/// its I/O BAR ([`ECLIPSE_TRANSPORT_PCI`], word 4 its identity); its line
/// is its slot's INTx.
pub const ECLIPSE_DEVICE_PCNET: usize = 13;

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) kind: a virtio
/// console, left to userspace unless the boot says `uconsole=kernel`.
pub const ECLIPSE_DEVICE_VIRTIO_CONSOLE: usize = 14;

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) kind: a virtio
/// GPU, left to userspace unless the boot says `uvgpu=kernel`.
pub const ECLIPSE_DEVICE_VIRTIO_GPU: usize = 15;

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) kind: a GENET v5
/// (the Raspberry Pi 4's Ethernet), left to userspace unless the boot says
/// `ugenet=kernel`. Its transport is [`ECLIPSE_TRANSPORT_MMIO`], and words
/// 4 and 5 are `zcore_drivers::user::genet_facts`.
pub const ECLIPSE_DEVICE_GENET: usize = 16;

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) kind: a Cadence GEM
/// (`cdns,macb`, the Raspberry Pi 5's Ethernet), left to userspace unless
/// the boot says `umacb=kernel`. Its transport is [`ECLIPSE_TRANSPORT_MMIO`],
/// and words 4 and 5 are `zcore_drivers::user::macb_facts`.
pub const ECLIPSE_DEVICE_MACB: usize = 17;

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) kind: the GMAC of an
/// Allwinner D1 (`allwinner,sunxi-gmac`), left to userspace unless the boot
/// says `ugmac=kernel`, its board put in order by the kernel. Its transport
/// is [`ECLIPSE_TRANSPORT_MMIO`], and words 4 and 5 are
/// `zcore_drivers::user::sunxi_gmac_facts`.
pub const ECLIPSE_DEVICE_SUNXI_GMAC: usize = 18;

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) transport: a
/// devicetree device that is not virtio. The window is its `reg`, the
/// registers as its datasheet lays them out; words 4 and 5 are what the
/// tree says of it, in its kind's layout, word 6 is zero, and its line is
/// a level.
pub const ECLIPSE_TRANSPORT_MMIO: u64 = 5;

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) transport: I/O
/// ports. The window is `size` ports from port `offset` (words 2 and 3),
/// which the driver reaches through `ECLIPSE_DEVICE_PORT`; there is no
/// register VMO (word 0 low is 0), and the line is an edge.
pub const ECLIPSE_TRANSPORT_PORTS: u64 = 4;

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM) transport: a PCI
/// function that is not virtio. The window is its first memory BAR, with
/// the registers as its datasheet lays them out; word 4 is the function's
/// `vendor << 16 | device` when the bus recorded it (an e1000e's), else 0,
/// words 5 and 6 are zero, and its line is an MSI on x86_64 and a level
/// elsewhere.
pub const ECLIPSE_TRANSPORT_PCI: u64 = 3;

/// The controllers a reserved device's interrupt can be on, by the name
/// each one gives itself: the PLIC before anything else on riscv64, where
/// the per-hart local controllers are in the same list and do not take
/// device lines.
const CONTROLLERS: [&str; 3] = ["riscv-plic", "ARM Generic Interrupt Controller", "x86-apic"];

/// One line of an interrupt controller, as an [`Interrupt`] drives it.
struct ControllerLine {
    controller: Arc<dyn IrqScheme>,
    irq: usize,
}

impl IrqLine for ControllerLine {
    fn mask(&self) {
        let _ = self.controller.mask(self.irq);
    }

    fn unmask(&self) {
        let _ = self.controller.unmask(self.irq);
    }

    fn register_handler(&self, handler: Box<dyn Fn() + Send + Sync>) -> ZxResult {
        self.controller
            .register_handler(self.irq, Arc::from(handler))
            .map_err(|_| ZxError::ALREADY_BOUND)
    }

    fn unregister_handler(&self) -> ZxResult {
        self.controller
            .unregister(self.irq)
            .map_err(|_| ZxError::NOT_FOUND)
    }
}

/// The device's interrupt as an object, when there is one to make: a line
/// the kernel knows, on a controller it has. Not having one is not an
/// error -- the driver can poll, as it did before -- so it is only logged.
///
/// Closing its handle does not tear it down: the handler it registers holds
/// it. [`Held::take_back`] does, when the driver is gone.
fn device_interrupt(device: &user::UserDevice) -> Option<Arc<Interrupt>> {
    let irq = device.irq?;
    let all = kernel_hal::drivers::all_irq();
    let controller = CONTROLLERS.iter().find_map(|name| all.find(name))?;
    if !controller.is_valid_irq(irq) {
        warn!("udriver: irq {irq} is not one {} takes", controller.name());
        return None;
    }
    // virtio-mmio raises a level that stays up until the driver acks it in
    // the device; an MSI is a message, and there is nothing to hold down.
    // A PCI function's line is an MSI on x86_64 and its INTx elsewhere,
    // which is a level too; on x86_64 a number under 32 is no MSI vector
    // but the legacy line of a card that has none (an 8254x e1000).
    let level = match device.transport {
        Transport::VirtioMmio => true,
        Transport::VirtioPci { .. } => false,
        Transport::Pci => !cfg!(target_arch = "x86_64") || irq < 32,
        // An ISA line, which the i8042 pulses.
        Transport::Ports => false,
        // A devicetree device's SPI, held until the device is answered.
        Transport::Mmio { .. } => true,
    };
    // A legacy PCI line is shared and held low until its card is answered:
    // the I/O APIC entry must say so before the handler is in, as the
    // kernel's own INTx cards have it, or it stays an edge that fires once.
    if cfg!(target_arch = "x86_64") && matches!(device.transport, Transport::Pci) && irq < 32 {
        use kernel_hal::drivers::prelude::{IrqPolarity, IrqTriggerMode};
        if let Err(e) = controller.configure(irq, IrqTriggerMode::Level, IrqPolarity::ActiveLow) {
            warn!("udriver: irq {irq} could not be made a level: {e:?}");
        }
    }
    let line = Box::new(ControllerLine { controller, irq });
    match Interrupt::new_line(line, level) {
        Ok(interrupt) => Some(interrupt),
        Err(e) => {
            warn!("udriver: irq {irq} could not be taken: {e:?}");
            None
        }
    }
}

/// What the device will reach through its initiator: a domain of its own
/// when an IOMMU is in use and covers it, so it sees only what its driver
/// pins; otherwise passthrough, every byte, as on a machine without one.
fn dma_view(device: &user::UserDevice) -> Arc<Iommu> {
    watch_faults();
    let domain = device.pci_place().and_then(|place| {
        kernel_hal::iommu::domain_for(kernel_hal::iommu::PciRequester {
            segment: 0,
            bus: place.bus,
            device: place.device,
            function: place.function,
        })
    });
    match domain {
        Some(domain) => {
            limit_interrupts(device, domain.as_ref());
            Iommu::with_domain(domain)
        }
        None => {
            if kernel_hal::iommu::unit().is_some() {
                let (kind, index) = (device.kind, device.index);
                warn!("udriver: {kind} #{index} has no IOMMU domain; its DMA reaches all memory");
            }
            Iommu::create()
        }
    }
}

/// Let the device raise only the interrupt the kernel gave it: on x86_64
/// its `irq` is the vector its MSI carries (`bus::pci`, `pci_disks::vector`).
/// Any other message its driver might program it with is dropped, where the
/// unit can do that per device.
fn limit_interrupts(device: &user::UserDevice, domain: &dyn kernel_hal::iommu::DmaDomain) {
    let vectors: Vec<u8> = if cfg!(target_arch = "x86_64") && device.transport != Transport::Ports {
        device
            .irq
            .filter(|&v| (0x20..=0xff).contains(&v))
            .map(|v| v as u8)
            .into_iter()
            .collect()
    } else {
        Vec::new()
    };
    if domain.limit_interrupts(&vectors) {
        let (kind, index) = (device.kind, device.index);
        info!("udriver: {kind} #{index} may raise only vector(s) {vectors:x?}");
    }
}

/// How often the IOMMU's fault records are read: it raises no interrupt.
const FAULT_POLL: Duration = Duration::from_millis(250);

/// Start reading the IOMMU's fault records into the log, once, when there
/// is an IOMMU and a device is first claimed.
fn watch_faults() {
    static STARTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    let Some(unit) = kernel_hal::iommu::unit() else {
        return;
    };
    if STARTED.swap(true, core::sync::atomic::Ordering::AcqRel) {
        return;
    }
    kernel_hal::thread::spawn(async move {
        loop {
            unit.poll_faults();
            kernel_hal::thread::sleep_until(kernel_hal::timer::timer_now() + FAULT_POLL).await;
        }
    });
}

/// How long a dead driver's threads are given to be gone before its device
/// is reset regardless, and how often that is looked at.
const THREADS_GRACE: Duration = Duration::from_millis(500);
const THREADS_STEP: Duration = Duration::from_millis(1);

/// Which process has which device: `(process, kind, index)`, from the claim
/// until the device is taken back.
/// Who holds what: the holder, the device's kind and index, and its PCI
/// identity (what tells apart two `pci` functions of the same index).
///
/// The holder is known by its birth ([`Process::birth`]), not its pid: a
/// pid goes back to the pool when its process is reaped, which may be
/// before its devices are taken back (the reset waits for its threads),
/// and the next process given that number would pass for their holder --
/// and map what the dead driver pinned, or its device's BARs.
static HOLDERS: lock::Mutex<Vec<(u64, &'static str, usize, u32)>> = lock::Mutex::new(Vec::new());

/// Each holder's bus transaction initiator: what it pinned through it is
/// its own memory, which it may name to the kernel ([`owns_memory`]).
/// By the holder's birth, as [`HOLDERS`].
static PINS: lock::Mutex<Vec<(u64, alloc::sync::Weak<BusTransactionInitiator>)>> =
    lock::Mutex::new(Vec::new());

/// Each claimed device's interrupt, by its device, from the claim until
/// the device is taken back: what [`device_gone`] lets go of.
static LINES: lock::Mutex<Vec<(Arc<user::UserDevice>, Arc<Interrupt>)>> =
    lock::Mutex::new(Vec::new());

/// A claimed device whose card was pulled out (`user::gone_at`): its
/// interrupt is destroyed now, not when its driver exits. The function's
/// vectors go back to the pool right after, for the next card, and a
/// handler left registered on one would take the next card's interrupts,
/// or be unregistered from under it when this driver finally exits.
fn device_gone(device: &user::UserDevice) {
    let lines: Vec<_> = LINES
        .lock()
        .iter()
        .filter(|(d, _)| core::ptr::eq(Arc::as_ptr(d), device))
        .map(|(_, irq)| irq.clone())
        .collect();
    for irq in lines {
        let _ = irq.destroy();
        let (kind, index) = (device.kind, device.index);
        info!("udriver: {kind} #{index} pulled out while claimed; its interrupt let go");
    }
}

/// Whether `proc` holds an HD Audio controller (`udrv-hda`).
pub(super) fn holds_hda(proc: &Arc<Process>) -> bool {
    let id = proc.birth();
    HOLDERS
        .lock()
        .iter()
        .any(|&(holder, k, _, _)| holder == id && k == user::HDA)
}

/// The indices of the devices of `kind` that `proc` holds, in the order
/// it claimed them.
pub(super) fn held_indices(proc: &Arc<Process>, kind: &str) -> Vec<usize> {
    let id = proc.birth();
    HOLDERS
        .lock()
        .iter()
        .filter(|&&(holder, k, _, _)| holder == id && k == kind)
        .map(|&(_, _, index, _)| index)
        .collect()
}

/// Whether `proc` holds a GPU: a device of kind `nvidia`, or a PCI
/// function by identity (what `udrv-nvidia check` claims).
pub(super) fn holds_gpu(proc: &Arc<Process>) -> bool {
    let id = proc.birth();
    HOLDERS
        .lock()
        .iter()
        .any(|&(holder, k, _, _)| holder == id && (k == user::NVIDIA || k == user::PCI))
}

/// Whose `len` bytes of physical memory at `phys` are, as far as `proc`
/// may say: `Some(false)` for memory it pinned through a device it holds,
/// `Some(true)` for one of that device's memory BARs (device memory, to be
/// mapped write-combining), `None` for memory that is not its own.
pub(super) fn owns_memory(proc: &Arc<Process>, phys: u64, len: u64) -> Option<bool> {
    let id = proc.birth();
    let end = phys.checked_add(len)?;
    let pins: Vec<_> = PINS
        .lock()
        .iter()
        .filter(|(holder, _)| *holder == id)
        .filter_map(|(_, bti)| bti.upgrade())
        .collect();
    if pins
        .iter()
        .any(|bti| bti.pins_cover(phys as usize, len as usize))
    {
        return Some(false);
    }
    let held: Vec<_> = HOLDERS
        .lock()
        .iter()
        .filter(|(holder, ..)| *holder == id)
        .map(|&(_, kind, index, pci_id)| (kind, index, pci_id))
        .collect();
    let in_a_bar = held.into_iter().any(|(kind, index, pci_id)| {
        let device = if kind == user::PCI {
            user::find_pci(pci_id, index)
        } else {
            user::find(kind, index)
        };
        device.and_then(|d| d.pci).is_some_and(|place| {
            place.bars.iter().any(|&(base, size)| {
                size > 0 && phys >= base as u64 && end <= base as u64 + size as u64
            })
        })
    });
    in_a_bar.then_some(true)
}

/// `len` bytes of memory `proc` pinned at `phys`, through a device it
/// holds, as a VMO of their own: a slice of the contiguous VMO the pin is
/// of, which keeps the pages for as long as it lives, whatever the driver
/// unpins or frees meanwhile. `None` for memory it did not pin, or did not
/// pin in one contiguous VMO.
#[cfg(target_arch = "x86_64")]
pub(super) fn pinned_slice(proc: &Arc<Process>, phys: u64, len: usize) -> Option<Arc<VmObject>> {
    let (vmo, offset) = pinned_vmo(proc, phys, len)?;
    vmo.create_slice(offset, len).ok()
}

/// The contiguous VMO `proc` pinned `len` bytes at `phys` in, through a
/// device it holds, and where in it they start. Holding it keeps those
/// pages from going back to the pool, whatever the driver unpins, unmaps
/// or closes meanwhile (`gem_serve`). `None` for memory it did not pin, or
/// did not pin in one contiguous VMO.
pub(super) fn pinned_vmo(
    proc: &Arc<Process>,
    phys: u64,
    len: usize,
) -> Option<(Arc<VmObject>, usize)> {
    let id = proc.birth();
    let pins: Vec<_> = PINS
        .lock()
        .iter()
        .filter(|(holder, _)| *holder == id)
        .filter_map(|(_, bti)| bti.upgrade())
        .collect();
    let phys = <usize as core::convert::TryFrom<u64>>::try_from(phys).ok()?;
    pins.iter().find_map(|bti| bti.pinned_vmo(phys, len))
}

/// Pages the kernel pinned, as runs of `(object, offset, length)` whose
/// pages are at `phys` in order, made reachable to every device `proc`
/// holds: each run pinned through each of their initiators, which is the
/// IOMMU's grant. What [`GpuLoan::give_back`] takes back; a driver that
/// dies first leaves them in its initiators, quarantined until its devices
/// are reset. `None` for a process that holds no device, or a grant at
/// another address than the page's own (the device would reach other
/// memory than the RM was told).
#[cfg(target_arch = "x86_64")]
pub(super) fn lend_to_devices(
    proc: &Arc<Process>,
    runs: &[(Arc<VmObject>, usize, usize)],
    phys: &[u64],
    writable: bool,
) -> Option<GpuLoan> {
    use zircon_object::dev::IommuPerms;
    let id = proc.birth();
    let btis: Vec<_> = PINS
        .lock()
        .iter()
        .filter(|(holder, _)| *holder == id)
        .filter_map(|(_, bti)| bti.upgrade())
        .collect();
    if btis.is_empty() {
        return None;
    }
    let mut perms = IommuPerms::PERM_READ;
    if writable {
        perms |= IommuPerms::PERM_WRITE;
    }
    let mut loan = GpuLoan(Vec::new());
    let mut grant = |bti: &Arc<BusTransactionInitiator>| -> Option<()> {
        let mut at = 0usize;
        for (vmo, offset, len) in runs {
            let pmt = bti.pin(vmo.clone(), *offset, *len, perms).ok()?;
            let addrs = pmt.encode_addrs(false, false);
            loan.0.push(pmt);
            let pages = len / PAGE_SIZE;
            let expected = phys.get(at..at.checked_add(pages)?)?;
            let same = addrs.is_ok_and(|addrs| {
                addrs.len() == pages && addrs.iter().zip(expected).all(|(&a, &p)| a as u64 == p)
            });
            if !same {
                warn!("udriver: pages lent to a device were granted at other addresses");
                return None;
            }
            at += pages;
        }
        (at == phys.len()).then_some(())
    };
    if btis.iter().all(|bti| grant(bti).is_some()) {
        Some(loan)
    } else {
        loan.give_back_now();
        None
    }
}

/// What [`lend_to_devices`] pinned. Dropped without being given back (its
/// driver is gone), the pins stay in their initiators.
#[cfg(target_arch = "x86_64")]
pub(super) struct GpuLoan(Vec<Arc<zircon_object::dev::PinnedMemoryToken>>);

#[cfg(target_arch = "x86_64")]
impl GpuLoan {
    /// The devices lose the pages, and the pins go.
    pub(super) fn give_back_now(&mut self) {
        for pmt in self.0.drain(..) {
            pmt.unpin();
        }
    }
}

/// The device of `kind` that `proc` holds, by its place among the reserved
/// ones of that kind. What a driver serves to the kernel is known by this:
/// the next driver of the same device is the same disk's.
pub(super) fn held_by(proc: &Arc<Process>, kind: &str) -> Option<usize> {
    let id = proc.birth();
    let holders = HOLDERS.lock();
    holders
        .iter()
        .find(|(holder, k, _, _)| *holder == id && *k == kind)
        .map(|(_, _, index, _)| *index)
}

/// The device `index` of `kind` that `proc` holds, of identity `pci_id` for
/// a function named by its identity ([`ECLIPSE_DEVICE_PCI`]).
pub(super) fn held_device(
    proc: &Arc<Process>,
    kind: &str,
    index: usize,
    pci_id: u32,
) -> Option<Arc<user::UserDevice>> {
    let id = proc.birth();
    let held = HOLDERS.lock().iter().any(|&(holder, k, i, p)| {
        holder == id && k == kind && i == index && (kind != user::PCI || p == pci_id)
    });
    if !held {
        return None;
    }
    if kind == user::PCI {
        user::find_pci(pci_id, index)
    } else {
        user::find(kind, index)
    }
}

/// The claim kind of [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM)'s
/// number.
pub(super) fn kind_of(number: usize) -> Option<&'static str> {
    Some(match number {
        ECLIPSE_DEVICE_VIRTIO_BLK => user::VIRTIO_BLK,
        ECLIPSE_DEVICE_VIRTIO_NET => user::VIRTIO_NET,
        ECLIPSE_DEVICE_E1000E => user::E1000E,
        ECLIPSE_DEVICE_NVME => user::NVME,
        ECLIPSE_DEVICE_AHCI => user::AHCI,
        ECLIPSE_DEVICE_VIRTIO_INPUT => user::VIRTIO_INPUT,
        ECLIPSE_DEVICE_I8042 => user::I8042,
        ECLIPSE_DEVICE_I8042_AUX => user::I8042_AUX,
        ECLIPSE_DEVICE_HDA => user::HDA,
        ECLIPSE_DEVICE_XHCI => user::XHCI,
        ECLIPSE_DEVICE_PCI => user::PCI,
        ECLIPSE_DEVICE_NVIDIA => user::NVIDIA,
        ECLIPSE_DEVICE_PCNET => user::PCNET,
        ECLIPSE_DEVICE_VIRTIO_CONSOLE => user::VIRTIO_CONSOLE,
        ECLIPSE_DEVICE_VIRTIO_GPU => user::VIRTIO_GPU,
        ECLIPSE_DEVICE_GENET => user::GENET,
        ECLIPSE_DEVICE_MACB => user::MACB,
        ECLIPSE_DEVICE_SUNXI_GMAC => user::SUNXI_GMAC,
        _ => return None,
    })
}

/// What a driver was given of its device, kept by the kernel as well so it
/// outlasts the driver.
struct Held {
    /// The process it was handed to: its pid, what the servers it may
    /// have named fences, displays and GEM objects to know it by...
    holder: KoID,
    /// ...and its birth, what [`HOLDERS`] and [`PINS`] know it by.
    birth: u64,
    device: Arc<user::UserDevice>,
    /// Through this the driver pinned what the device reads and writes; the
    /// pins live as long as it does.
    bti: Arc<BusTransactionInitiator>,
    interrupt: Option<Arc<Interrupt>>,
    /// Whether the device reaches memory only through an IOMMU domain of
    /// its own, which shuts once what was pinned in it is let go.
    isolated: bool,
}

impl Held {
    /// The line, so a device nobody answers for cannot interrupt, and so a
    /// driver thread asleep on it wakes up to find it is dead. A driver
    /// that destroyed it itself is no trouble.
    fn silence(&self) {
        if let Some(interrupt) = &self.interrupt {
            if let Err(e) = interrupt.destroy() {
                let (kind, index) = (self.device.kind, self.device.index);
                debug!("udriver: {kind} #{index}: its interrupt was already gone ({e:?})");
            }
        }
    }

    /// A device that could not be reset, and stays out of use with what
    /// its driver pinned: if it is a PCI function, it is taken off the bus
    /// (bus mastering, INTx, MSI and MSI-X off), so whatever it was still
    /// doing stops there rather than going on into memory or interrupts.
    fn quiesce(&self) {
        let (kind, index) = (self.device.kind, self.device.index);
        // Not the GPU the boot screen is on: what the screen shows may be
        // read from memory, and the picture would go with its bus
        // mastering. It is left as it was, as before.
        if self.device.pci_place().is_none() || self.device.holds_boot_framebuffer() {
            return;
        }
        // Under libos the "devices" are the tests' stand-ins and the I/O
        // ports are not the process's: an `in`/`out` there is a SIGSEGV.
        if cfg!(feature = "libos") {
            return;
        }
        if self.device.quiesce_pci() {
            info!("udriver: {kind} #{index}: bus mastering and interrupts turned off");
        } else {
            warn!("udriver: {kind} #{index}: bus mastering could not be turned off");
        }
    }

    /// Whether this is the GPU the boot screen is on, kept behind an IOMMU
    /// domain of its own: it is given out again without a reset, which
    /// would take the picture with it.
    fn shows_boot_screen(&self) -> bool {
        self.isolated && self.device.holds_boot_framebuffer()
    }

    /// The driver is gone: stop the device and make it claimable again.
    fn take_back(self) {
        let (kind, index) = (self.device.kind, self.device.index);
        let pci_id = self.device.pci_id;
        HOLDERS
            .lock()
            .retain(|held| *held != (self.birth, kind, index, pci_id));
        PINS.lock().retain(|(holder, bti)| {
            *holder != self.birth || bti.upgrade().is_some_and(|b| !Arc::ptr_eq(&b, &self.bti))
        });
        if let Some(interrupt) = &self.interrupt {
            LINES.lock().retain(|(_, irq)| !Arc::ptr_eq(irq, interrupt));
        }
        self.silence();
        // Its fences can never land: their waiters are let go, and the
        // kernel stops reading their landing zones, before those are
        // anyone else's.
        let fences = super::syncobj_serve::driver_gone(self.holder);
        if fences > 0 {
            info!("udriver: {kind} #{index}: {fences} fences of its driver abandoned");
        }
        // The kernel's display, if its driver held it: the flush stops
        // firing its interrupt, and the display is free for the next one,
        // before this device can be claimed by it (`release` below).
        if kind == user::VIRTIO_GPU {
            super::display_lend::driver_gone(self.holder, index);
        }
        // GEM objects it named are in memory it pinned, and a client may
        // still have one mapped: the pins stay, for good, so that memory
        // is never anyone else's while a mapping of it lives.
        if super::gem_serve::driver_gone(self.holder) {
            warn!("udriver: {kind} #{index}: its driver named GEM objects; what it pinned stays pinned");
            // The GPU the screen shows is not reset (see below); what it
            // can reach through its IOMMU domain is only what stays pinned.
            if self.device.reset() || self.shows_boot_screen() {
                self.device.release();
            } else {
                self.quiesce();
            }
            core::mem::forget(self.bti);
            return;
        }
        let reset = self.device.reset();
        if !reset && self.shows_boot_screen() {
            // The GPU the screen shows is not reset, or the picture would
            // go with it. Its DMA ends when the IOMMU domain shuts, as the
            // pins are let go; its next driver starts from what is on it.
            drop(self.bti);
            self.device.release();
            info!(
                "udriver: {kind} #{index} lost its driver; not reset (it shows the boot screen), its DMA cut by the IOMMU, free to be claimed again"
            );
            return;
        }
        if !reset {
            // It may still be writing to what it was given, so that stays
            // pinned for good, and nobody else gets a device in that state.
            warn!("udriver: {kind} #{index} lost its driver and could not be reset; it stays out of use");
            self.quiesce();
            core::mem::forget(self.bti);
            return;
        }
        // Reset: it names no memory any more. Dropping the initiator drops
        // the pins the dead process left in it.
        drop(self.bti);
        self.device.release();
        info!("udriver: {kind} #{index} lost its driver; reset, and free to be claimed again");
    }

    /// Take the device back when `proc` terminates.
    fn until_gone(self, proc: &Arc<Process>) {
        let proc = proc.clone();
        kernel_hal::thread::spawn(async move {
            let object: Arc<dyn KernelObject> = proc.clone();
            object.wait_signal(Signal::PROCESS_TERMINATED).await;
            // A Linux process is terminated when its exit status is on
            // file, and its threads may still be on their way out: one that
            // was running can touch the registers until it next enters the
            // kernel. So the reset waits for them, but not for ever -- a
            // thread asleep in the kernel touches nothing.
            self.silence();
            let deadline = kernel_hal::timer::timer_now() + THREADS_GRACE;
            while proc.thread_count() != 0 && kernel_hal::timer::timer_now() < deadline {
                kernel_hal::thread::sleep_until(kernel_hal::timer::timer_now() + THREADS_STEP)
                    .await;
            }
            self.take_back();
        });
    }
}

/// [`ECLIPSE_DEVICE_CLAIM`](super::ECLIPSE_DEVICE_CLAIM).
pub(super) fn claim_device(proc: &Arc<Process>, args: &[usize; 6]) -> ZxResult {
    let kind = kind_of(args[0]).ok_or(ZxError::INVALID_ARGS)?;
    let mut out = kernel_hal::user::UserOutPtr::<u64>::from(args[2]);
    // Look before taking anything: a bad pointer must not cost the device.
    out.write_array(&[0; CLAIM_WORDS])
        .map_err(|_| ZxError::INVALID_ARGS)?;
    let device = if kind == user::PCI {
        let pci_id = <u32 as core::convert::TryFrom<usize>>::try_from(args[3])
            .map_err(|_| ZxError::INVALID_ARGS)?;
        user::find_pci(pci_id, args[1])
    } else {
        user::find(kind, args[1])
    }
    .ok_or(ZxError::NOT_FOUND)?;
    let base = device.paddr & !(PAGE_SIZE - 1);
    let end = device
        .paddr
        .checked_add(device.size)
        .and_then(|end| end.checked_add(PAGE_SIZE - 1))
        .ok_or(ZxError::OUT_OF_RANGE)?
        & !(PAGE_SIZE - 1);
    if !device.claim() {
        return Err(ZxError::ALREADY_BOUND);
    }
    // A device on I/O ports has no memory to hand out: its window is
    // ports, which the kernel reads and writes for it.
    let ports = device.transport == Transport::Ports;
    let regs = if ports {
        None
    } else {
        let regs = VmObject::new_physical(base, (end - base) / PAGE_SIZE)?;
        regs.set_cache_policy(CachePolicy::UncachedDevice)?;
        Some(regs)
    };
    let view = dma_view(&device);
    let isolated = view.is_translating();
    if isolated && device.kind == user::NVIDIA {
        linux_object::fs::devfs::served::card::note_dma_isolated();
    }
    let held = Held {
        holder: proc.id(),
        birth: proc.birth(),
        bti: BusTransactionInitiator::create(view, 0),
        interrupt: device_interrupt(&device),
        device: device.clone(),
        isolated,
    };
    // A claimant that has exited takes no handle (`BAD_STATE`): nobody will
    // drive the device, so it goes back for the next to ask. Any handle put
    // in before the exit went out with the table `exit` took.
    let installed = (|| -> ZxResult<_> {
        let regs: HandleValue = match regs {
            Some(regs) => proc.add_handle(Handle::new(regs, Rights::DEFAULT_VMO))?,
            None => 0,
        };
        let bti = proc.add_handle(Handle::new(held.bti.clone(), Rights::DEFAULT_BTI))?;
        let interrupt: Option<HandleValue> = held
            .interrupt
            .clone()
            .map(|irq| proc.add_handle(Handle::new(irq, Rights::DEFAULT_INTERRUPT)))
            .transpose()?;
        Ok((regs, bti, interrupt))
    })();
    let (regs, bti, interrupt) = match installed {
        Ok(values) => values,
        Err(e) => {
            held.take_back();
            return Err(e);
        }
    };
    let pair = |lo: u32, hi: u32| lo as u64 | (hi as u64) << 32;
    let (transport, extra) = match device.transport {
        Transport::VirtioMmio => (ECLIPSE_TRANSPORT_VIRTIO_MMIO, [0; 3]),
        Transport::VirtioPci {
            common,
            notify,
            isr,
            device,
            notify_multiplier,
        } => (
            ECLIPSE_TRANSPORT_VIRTIO_PCI,
            [
                pair(common, notify),
                pair(isr, device),
                notify_multiplier as u64,
            ],
        ),
        Transport::Pci => (ECLIPSE_TRANSPORT_PCI, [device.pci_id as u64, 0, 0]),
        Transport::Ports => (ECLIPSE_TRANSPORT_PORTS, [0; 3]),
        Transport::Mmio { facts } => (ECLIPSE_TRANSPORT_MMIO, [facts[0], facts[1], 0]),
    };
    let irq = device.irq.map_or(u32::MAX, |irq| irq as u32);
    let words: [u64; CLAIM_WORDS] = [
        pair(regs, bti),
        transport | (irq as u64) << 32,
        if ports {
            device.paddr as u64
        } else {
            (device.paddr - base) as u64
        },
        device.size as u64,
        extra[0],
        extra[1],
        extra[2],
        interrupt.unwrap_or(0) as u64,
    ];
    if out.write_array(&words).is_err() {
        if regs != 0 {
            let _ = proc.remove_handle(regs);
        }
        let _ = proc.remove_handle(bti);
        if let Some(interrupt) = interrupt {
            let _ = proc.remove_handle(interrupt);
        }
        // Nobody drives it after all: it is there for the next to ask.
        held.take_back();
        return Err(ZxError::INVALID_ARGS);
    }
    HOLDERS
        .lock()
        .push((held.birth, device.kind, device.index, device.pci_id));
    PINS.lock().push((held.birth, Arc::downgrade(&held.bti)));
    if let Some(interrupt) = &held.interrupt {
        static HOOKED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
        if !HOOKED.swap(true, core::sync::atomic::Ordering::AcqRel) {
            user::set_on_gone(device_gone);
        }
        LINES.lock().push((device.clone(), interrupt.clone()));
    }
    held.until_gone(proc);
    Ok(())
}
