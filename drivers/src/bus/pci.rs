use super::PAGE_SIZE;
use crate::builder::IoMapper;
const PCI_COMMAND: u16 = 0x04;
use crate::{Device, DeviceError, DeviceResult};
use alloc::{sync::Arc, vec::Vec};
use pci::*;
const BAR0: u16 = 0x10;
#[allow(dead_code)]
pub(crate) const BAR5_REG: u16 = 0x24;
#[allow(dead_code)]
const PCI_CAP_PTR: u16 = 0x34;
const PCI_INTERRUPT_LINE: u16 = 0x3c;
#[allow(dead_code)]
const PCI_INTERRUPT_PIN: u16 = 0x3d;

#[allow(dead_code)]
const PCI_MSI_CTRL_CAP: u16 = 0x00;
#[allow(dead_code)]
const PCI_MSI_ADDR: u16 = 0x04;
#[allow(dead_code)]
const PCI_MSI_UPPER_ADDR: u16 = 0x08;
#[allow(dead_code)]
const PCI_MSI_DATA_32: u16 = 0x08;
#[allow(dead_code)]
const PCI_MSI_DATA_64: u16 = 0x0C;

#[allow(dead_code)]
const PCI_COMMAND_INTX_DISABLE: u16 = 0x0400;

#[allow(dead_code)]
const PCI_CAP_ID_MSI: u8 = 0x05;
const PCI_MAX_CAP_TRAVERSAL: usize = 64;

#[cfg(all(target_arch = "x86_64", not(feature = "process")))]
pub mod cf8;
pub mod cfgwrite;
pub mod flr;
pub mod host;
pub mod msix;
pub mod slots;
pub mod upstream;

pub struct PortOpsImpl;

/// Read a BAR's physical base address directly from PCI config space.
/// Handles both 32-bit and 64-bit memory BARs without probing (no side effects).
/// `bar_reg` is the config-space byte offset (0x10 for BAR0, 0x14 for BAR1, etc.).
#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub(crate) unsafe fn read_bar_addr<T: PortOps>(
    ops: &T,
    am: CSpaceAccessMethod,
    loc: Location,
    bar_reg: u16,
) -> u64 {
    let lo = am.read32(ops, loc, bar_reg);
    if lo == 0 {
        return 0;
    }
    if (lo & 0x1) != 0 {
        // I/O space BAR: bits 31:2 = port, bits 1:0 = flags
        (lo & !0x3u32) as u64
    } else if (lo & 0x6) == 0x4 {
        // 64-bit memory BAR: combine with the next 32 bits
        let hi = am.read32(ops, loc, bar_reg + 4);
        ((lo & !0xFu32) as u64) | ((hi as u64) << 32)
    } else {
        // 32-bit memory BAR
        (lo & !0xFu32) as u64
    }
}

/// The size a BAR decodes, from the mask it reads back after all-ones.
///
/// The device leaves its writable address bits set and hardwires the rest to
/// zero, so the size is the value of the lowest bit it kept — which is what
/// Linux's `pci_size()` computes, and what makes this correct for a mask that
/// is not one clean run of ones. That case is real: a 64-bit BAR the device
/// restricts to below 4 GiB reads back a zero high half, and
/// `!mask + 1` on the combined value then yields nonsense in the top 32 bits
/// rather than the size. Returns 0 for an unimplemented BAR, whose mask is
/// all zeros.
fn size_from_mask(mask: u64) -> u64 {
    mask.isolate_lowest_one()
}

/// Probe the size of a BAR by writing all-ones and reading back.
/// Handles both 32-bit and 64-bit memory BARs.
/// Temporarily disables Memory/IO decoding (per PCI spec) to avoid bus errors.
/// Returns 0 if the BAR is not implemented or the size cannot be determined.
pub(crate) unsafe fn probe_bar_size<T: PortOps>(
    ops: &T,
    am: CSpaceAccessMethod,
    loc: Location,
    bar_reg: u16,
) -> u64 {
    let orig_cmd = am.read16(ops, loc, PCI_COMMAND);
    // Disable Memory and I/O decoding while probing (PCI spec requirement)
    cfgwrite::cfg_write16(ops, am, loc, PCI_COMMAND, orig_cmd & !0x03u16);

    let orig_lo = am.read32(ops, loc, bar_reg);
    am.write32(ops, loc, bar_reg, 0xFFFF_FFFF);
    let mask_lo = am.read32(ops, loc, bar_reg);
    am.write32(ops, loc, bar_reg, orig_lo);

    let size = if (orig_lo & 0x1) != 0 {
        // I/O space BAR: bits 1:0 are flags.
        size_from_mask((mask_lo & !0x3u32) as u64)
    } else if (orig_lo & 0x6) == 0x4 {
        // 64-bit memory BAR: both halves carry writable address bits, so the
        // size is only known once both are probed. A 2060's BAR1 is one of
        // these; everything QEMU shows this kernel is 32-bit, which is why
        // this arm has never run in a VM.
        let orig_hi = am.read32(ops, loc, bar_reg + 4);
        am.write32(ops, loc, bar_reg + 4, 0xFFFF_FFFF);
        let mask_hi = am.read32(ops, loc, bar_reg + 4);
        am.write32(ops, loc, bar_reg + 4, orig_hi);
        let full_mask = ((mask_hi as u64) << 32) | (mask_lo as u64);
        size_from_mask(full_mask & !0xFu64)
    } else {
        // 32-bit memory BAR: bits 3:0 are flags.
        size_from_mask((mask_lo & !0xFu32) as u64)
    };

    cfgwrite::cfg_write16(ops, am, loc, PCI_COMMAND, orig_cmd);
    size
}

#[cfg(all(target_arch = "x86_64", not(feature = "process")))]
use x86_64::instructions::port::Port;

#[cfg(all(target_arch = "x86_64", not(feature = "process")))]
impl PortOps for PortOpsImpl {
    unsafe fn read8(&self, port: u16) -> u8 {
        unsafe { Port::new(port).read() }
    }
    unsafe fn read16(&self, port: u16) -> u16 {
        unsafe { Port::new(port).read() }
    }
    unsafe fn read32(&self, port: u32) -> u32 {
        unsafe { Port::new(port as u16).read() }
    }
    unsafe fn write8(&self, port: u16, val: u8) {
        unsafe {
            Port::new(port).write(val);
        }
    }
    unsafe fn write16(&self, port: u16, val: u16) {
        unsafe {
            Port::new(port).write(val);
        }
    }
    unsafe fn write32(&self, port: u32, val: u32) {
        unsafe {
            Port::new(port as u16).write(val);
        }
    }
    // Every configuration access, under the one lock every user of the
    // ports takes (`cf8`).
    unsafe fn config_read32(&self, address: u32) -> u32 {
        unsafe { cf8::read32(address) }
    }
    unsafe fn config_write32(&self, address: u32, val: u32) {
        unsafe { cf8::write32(address, val) }
    }
}

// A driver built into a process (`udrv-nvidia`) cannot touch an I/O port:
// every access, the PCI configuration mechanism's 0xCF8/0xCFC among them,
// goes to the process, which answers for the one function it holds.
#[cfg(all(target_arch = "x86_64", feature = "process"))]
extern "C" {
    fn drivers_port_read(port: u32, width: u8) -> u32;
    fn drivers_port_write(port: u32, width: u8, value: u32);
}

#[cfg(all(target_arch = "x86_64", feature = "process"))]
impl PortOps for PortOpsImpl {
    unsafe fn read8(&self, port: u16) -> u8 {
        unsafe { drivers_port_read(port as u32, 1) as u8 }
    }
    unsafe fn read16(&self, port: u16) -> u16 {
        unsafe { drivers_port_read(port as u32, 2) as u16 }
    }
    unsafe fn read32(&self, port: u32) -> u32 {
        unsafe { drivers_port_read(port, 4) }
    }
    unsafe fn write8(&self, port: u16, val: u8) {
        unsafe { drivers_port_write(port as u32, 1, val as u32) }
    }
    unsafe fn write16(&self, port: u16, val: u16) {
        unsafe { drivers_port_write(port as u32, 2, val as u32) }
    }
    unsafe fn write32(&self, port: u32, val: u32) {
        unsafe { drivers_port_write(port, 4, val) }
    }
    // The process keeps its function's BARs itself (`udrv-nvidia`'s
    // `ports`): sizing them never reaches the device, and turning the
    // GPU's decoding off around it would be the only thing that did.
    fn bar_sizing_decode_off(&self) -> bool {
        false
    }
}

#[cfg(target_arch = "x86_64")]
const PCI_BASE: usize = 0; //Fix me

#[cfg(any(target_arch = "mips", target_arch = "riscv64", target_arch = "aarch64"))]
use super::{phys_to_virt, read, write};

#[cfg(all(feature = "board_malta", target_arch = "mips"))]
const PCI_BASE: usize = 0xbbe00000;

/// QEMU `virt` PCIe ECAM configuration space base.
///
/// Public because the config accessors below reach it with a bare
/// `phys_to_virt`, with no mapping of their own, so somebody has to put it in
/// the kernel page table first -- see `kernel_hal`'s riscv64 `drivers::init`.
#[cfg(target_arch = "riscv64")]
pub const PCI_BASE: usize = 0x30000000;
/// The whole ECAM window: 256 buses x 32 devices x 8 functions x 4 KiB.
#[cfg(target_arch = "riscv64")]
pub const PCI_CONFIG_SIZE: usize = 256 * 32 * 8 * 4096;
#[cfg(target_arch = "riscv64")]
#[allow(dead_code)]
const E1000_BASE: usize = 0x40000000;
// riscv64 Qemu

/// aarch64 QEMU `virt` PCIe ECAM configuration space base (its high
/// window). The config accessors reach it with a bare `phys_to_virt`, so
/// the kernel maps it first -- see `kernel_hal`'s aarch64 `drivers::init`,
/// which also checks the device tree puts the bridge here.
#[cfg(target_arch = "aarch64")]
pub const PCI_BASE: usize = 0x40_1000_0000;
/// The whole ECAM window: 256 buses x 32 devices x 8 functions x 4 KiB.
#[cfg(target_arch = "aarch64")]
pub const PCI_CONFIG_SIZE: usize = 256 * 32 * 8 * 4096;

#[cfg(target_arch = "x86_64")]
pub const PCI_ACCESS: CSpaceAccessMethod = CSpaceAccessMethod::IO;
#[cfg(not(target_arch = "x86_64"))]
pub const PCI_ACCESS: CSpaceAccessMethod = CSpaceAccessMethod::MemoryMapped(PCI_BASE as *mut u8);

#[cfg(any(target_arch = "mips", target_arch = "riscv64", target_arch = "aarch64"))]
impl PortOps for PortOpsImpl {
    unsafe fn read8(&self, port: u16) -> u8 {
        read(phys_to_virt(PCI_BASE) + port as usize)
    }
    unsafe fn read16(&self, port: u16) -> u16 {
        read(phys_to_virt(PCI_BASE) + port as usize)
    }
    unsafe fn read32(&self, port: u32) -> u32 {
        read(phys_to_virt(PCI_BASE) + port as usize)
    }
    unsafe fn write8(&self, port: u16, val: u8) {
        write(phys_to_virt(PCI_BASE) + port as usize, val);
    }
    unsafe fn write16(&self, port: u16, val: u16) {
        write(phys_to_virt(PCI_BASE) + port as usize, val);
    }
    unsafe fn write32(&self, port: u32, val: u32) {
        write(phys_to_virt(PCI_BASE) + port as usize, val);
    }
}

/// Where the vectors of the MSIs the bus arms come from: the interrupt
/// controller's own pool (x86's `Apic`), handed over before the scan
/// ([`set_msi_vectors`]).
static MSI_VECTORS: spin::Once<Arc<dyn crate::scheme::IrqScheme>> = spin::Once::new();

/// Take the MSI vectors the bus arms from `irq`'s pool
/// ([`IrqScheme::msi_reserve_vector`](crate::scheme::IrqScheme::msi_reserve_vector)).
/// Before [`init`].
pub fn set_msi_vectors(irq: Arc<dyn crate::scheme::IrqScheme>) {
    MSI_VECTORS.call_once(|| irq);
}

/// With no controller handed over (riscv64; a host test): numbers from a
/// counter, as there always were. 23 and lower are the I/O APIC's lines.
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
static MSI_IRQ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(23);

/// The MSI numbers the bus armed, by function, to be given back when the
/// function goes ([`release_msi`]).
static ARMED: spin::Mutex<Vec<(Location, u32)>> = spin::Mutex::new(Vec::new());

/// The next interrupt number for a message-signalled interrupt, MSI or
/// MSI-X: its vector less 32 on x86. `None` when there is none left, and
/// the function keeps its INTx line.
///
/// It used to be a bare counter from 23, never given back and known to
/// nobody else: `msi_alloc_block` (Zircon's MSI) could hand the same vector
/// to a second device, every hot plug took a fresh one, and past about 184
/// the vectors ran into the local APIC's (timer, IPIs, spurious) and past
/// 255 wrapped into the exception vectors. On x86 they are reserved from
/// the `Apic`'s pool now, and given back when the function goes.
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
fn next_msi_irq() -> Option<u32> {
    use core::sync::atomic::Ordering;
    if let Some(irq) = MSI_VECTORS.get() {
        return match irq.msi_reserve_vector() {
            Ok(vector) if vector >= 32 => Some(vector as u32 - 32),
            Ok(vector) => {
                let _ = irq.msi_release_vector(vector);
                None
            }
            Err(e) => {
                warn!("pci: no MSI vector left ({e:?}); the function keeps INTx");
                None
            }
        };
    }
    // Never into the local APIC's vectors (0xf0 up), nor past 255.
    let mut n = MSI_IRQ.load(Ordering::Relaxed);
    loop {
        let next = n + 1;
        if next + 32 >= 0xf0 {
            return None;
        }
        match MSI_IRQ.compare_exchange_weak(n, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Some(next),
            Err(now) => n = now,
        }
    }
}

/// Note that `loc` has MSI number `irq` armed, for [`release_msi`].
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
fn note_armed(loc: Location, irq: u32) {
    ARMED.lock().push((loc, irq));
}

/// Give back an MSI number [`next_msi_irq`] gave that was not armed after all.
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
fn give_back(irq: u32) {
    if let Some(host) = MSI_VECTORS.get() {
        if let Err(e) = host.msi_release_vector(irq as usize + 32) {
            warn!("pci: MSI vector {} not given back: {e:?}", irq + 32);
        }
    }
}

/// The function at `loc` is gone (a hot-plug card pulled out): the MSI
/// vectors it was armed with go back to the pool, for the next card.
pub fn release_msi(loc: Location) {
    let mine: Vec<u32> = {
        let mut armed = ARMED.lock();
        let mine = armed
            .iter()
            .filter(|(l, _)| *l == loc)
            .map(|&(_, i)| i)
            .collect();
        armed.retain(|(l, _)| *l != loc);
        mine
    };
    for irq in mine {
        give_back(irq);
    }
}

/// Which APIC the messages must be addressed to.
///
/// SDM Vol. 3 §10.11 Message Signalled Interrupts: address bits 19:12 carry
/// the destination APIC id (physical mode). This used to be hardcoded to 0
/// with "0 is (usually) the apic id of the bsp" -- on firmware that gives the
/// BSP any other id, every MSI (xHCI keyboard/mouse, e1000e RX) went to a CPU
/// that may never come up and was silently lost. Route them to the CPU that
/// actually runs the interrupt handlers.
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
fn msi_dest() -> u32 {
    #[cfg(target_arch = "x86_64")]
    return crate::irq::x86::Apic::bsp_apic_id() as u32;
    #[cfg(not(target_arch = "x86_64"))]
    0u32
}

/// The host bridge, where the device tree describes it (aarch64): which
/// line each function's INTx pin raises. Set once, before the scan.
static HOST: spin::Once<host::PciHost> = spin::Once::new();

/// Give the scan the bridge the device tree describes.
pub fn set_host(h: host::PciHost) {
    HOST.call_once(|| h);
}

/// The bridge [`set_host`] gave, if any.
pub fn host() -> Option<&'static host::PciHost> {
    HOST.get()
}

/// On aarch64 a function interrupts through its INTx pin: no message
/// address is known here (the GIC's v2m frame or ITS is not set up), so no
/// MSI is armed. The line the bridge routes the pin to, a level, is the
/// function's interrupt; `None` when the bridge names none.
#[cfg(target_arch = "aarch64")]
unsafe fn enable_intx(loc: Location) -> Option<usize> {
    let (ops, am) = (&PortOpsImpl, PCI_ACCESS);
    // SAFETY: this function's configuration space, through the mapped ECAM.
    unsafe {
        let cmd = am.read16(ops, loc, PCI_COMMAND);
        // Memory space and bus mastering on, INTx not disabled.
        cfgwrite::cfg_write16(
            ops,
            am,
            loc,
            PCI_COMMAND,
            (cmd | 0x6) & !PCI_COMMAND_INTX_DISABLE,
        );
        let pin = am.read8(ops, loc, PCI_INTERRUPT_PIN);
        HOST.get()?
            .intx_for(loc.bus, loc.device, loc.function, pin)
            .map(|e| e.intid as usize)
    }
}

#[cfg(target_arch = "aarch64")]
unsafe fn enable(loc: Location, _paddr: u64, _wanted: bool) -> Option<usize> {
    // SAFETY: the caller's, as below.
    unsafe { enable_intx(loc) }
}

/// `wanted`: whether a driver (the kernel's, or one in a process) will
/// take the function. One nobody takes -- a root port, a host bridge, an
/// SMBus controller -- gets its decoding and bus mastering on as before,
/// but no MSI armed: a vector of the pool is not spent on it, and it is not
/// left free to write messages nobody handles.
#[cfg(not(target_arch = "aarch64"))]
unsafe fn enable(loc: Location, paddr: u64, wanted: bool) -> Option<usize> {
    if !wanted {
        let (ops, am) = (&PortOpsImpl, PCI_ACCESS);
        // SAFETY: this function's command register.
        unsafe {
            let cmd = am.read16(ops, loc, PCI_COMMAND);
            cfgwrite::cfg_write16(ops, am, loc, PCI_COMMAND, cmd | 0x7);
        }
        return None;
    }
    // SAFETY: same call as the body below, against the real config ports.
    let irq = unsafe {
        enable_with(
            &PortOpsImpl,
            PCI_ACCESS,
            loc,
            paddr,
            msi_dest(),
            next_msi_irq,
        )
    };
    if let Some(irq) = irq {
        note_armed(loc, irq as u32);
    }
    irq
}

/// The body of [`enable`], with everything only the machine can answer handed
/// in: the config-space accessor, the APIC id the MSIs must be addressed to,
/// and the source of MSI irq numbers (`None` when it has none left: the
/// function then keeps its INTx line).
///
/// It is split out for the same reason as [`read_bar_addr`] and
/// [`probe_bar_size`] above: `in`/`out` fault outside ring 0, so a fake
/// config space is the only way any of this runs anywhere but on the machine
/// -- and what it programs (the MSI address, the data register, the enable
/// bit, the capability walk) is exactly the part whose failure mode is a
/// device that never delivers an interrupt.
///
/// SAFETY: `ops` must address this device's configuration space.
#[allow(dead_code)]
pub(crate) unsafe fn enable_with<T: PortOps>(
    ops: &T,
    am: CSpaceAccessMethod,
    loc: Location,
    paddr: u64,
    dest: u32,
    mut next_irq: impl FnMut() -> Option<u32>,
) -> Option<usize> {
    unsafe {
        if paddr != 0 {
            // reveal PCI regs by setting paddr
            let bar0_raw = am.read32(ops, loc, BAR0);
            am.write32(ops, loc, BAR0, (paddr & !0xfff) as u32); //Only for 32-bit decoding
            warn!(
                "BAR0 set from {:#x} to {:#x}",
                bar0_raw,
                am.read32(ops, loc, BAR0)
            );
        }

        let orig = am.read16(ops, loc, PCI_COMMAND);
        // Always enable MEM space + Bus Mastering so DMA devices (e.g. AHCI) work
        // regardless of whether MSI is available.
        cfgwrite::cfg_write16(ops, am, loc, PCI_COMMAND, orig | 0x7);

        // find MSI cap
        let mut msi_found = false;
        let mut cap_ptr = am.read8(ops, loc, PCI_CAP_PTR) as u16 & 0xFC;
        let mut assigned_irq = None;
        let mut cap_steps = 0usize;
        let mut prev_cap_ptr = 0u16;
        while cap_ptr > 0 {
            if cap_steps >= PCI_MAX_CAP_TRAVERSAL {
                warn!(
                    "PCI capability chain too long or cyclic at {:?}, aborting traversal",
                    loc
                );
                break;
            }
            if cap_ptr == prev_cap_ptr {
                warn!(
                    "PCI capability chain stuck at {:#x} for {:?}, aborting traversal",
                    cap_ptr, loc
                );
                break;
            }
            if cap_ptr < 0x40 {
                warn!(
                    "PCI capability pointer out of spec ({:#x}) for {:?}, aborting traversal",
                    cap_ptr, loc
                );
                break;
            }

            cap_steps = cap_steps.saturating_add(1);
            let cap_id = am.read8(ops, loc, cap_ptr);
            if cap_id == 0xFF {
                // All ones: the function is gone, or never answered.
                break;
            }
            // One MSI capability is armed; a second (which a function may
            // not have) would take a second vector for nothing.
            let irq = if cap_id == PCI_CAP_ID_MSI && !msi_found {
                next_irq()
            } else {
                None
            };
            if let Some(irq) = irq {
                let orig_ctrl = am.read32(ops, loc, cap_ptr + PCI_MSI_CTRL_CAP);
                assigned_irq = Some(irq as usize);
                // we offset all our irq numbers by 32. With interrupts
                // remapped, the message names the IOMMU's entry for it.
                let rid = crate::irq::remap::rid(loc.bus, loc.device, loc.function);
                let (addr, data) = crate::irq::remap::msi_message(rid, dest, irq + 32);
                am.write32(ops, loc, cap_ptr + PCI_MSI_ADDR, addr as u32);
                if (orig_ctrl >> 16) & (1 << 7) != 0 {
                    // 64bit: the message-address upper dword must be programmed too
                    // (to 0 for the 0xFEE00000 LAPIC window), or the device latches
                    // an undefined high address and MSIs go astray.
                    am.write32(ops, loc, cap_ptr + PCI_MSI_UPPER_ADDR, 0);
                    am.write32(ops, loc, cap_ptr + PCI_MSI_DATA_64, data);
                } else {
                    // 32bit
                    am.write32(ops, loc, cap_ptr + PCI_MSI_DATA_32, data);
                }

                // enable MSI interrupt, assuming 64bit for now
                am.write32(ops, loc, cap_ptr + PCI_MSI_CTRL_CAP, orig_ctrl | 0x10000);
                debug!(
                    "MSI control {:#b}, enabling MSI interrupt {}",
                    orig_ctrl >> 16,
                    irq
                );
                msi_found = true;
            }
            debug!("PCI device has cap id {} at {:#X}", cap_id, cap_ptr);
            prev_cap_ptr = cap_ptr;
            cap_ptr = am.read8(ops, loc, cap_ptr + 1) as u16 & 0xFC;
        }

        if !msi_found {
            // A byte, not the dword: in a type-1 header the upper half of
            // this dword is Bridge Control, read-write (PCI-to-PCI Bridge
            // Architecture 1.2 section 3.2.5.18), and a dword write of the
            // bare line number zeroed it -- VGA Enable, ISA Enable and SERR#
            // Enable gone on every bridge without MSI. Linux writes the line
            // with `pci_write_config_byte` too.
            cfgwrite::cfg_write8(ops, am, loc, PCI_INTERRUPT_LINE, 33);
            // And the INTx line has to be one the function may raise: with
            // Command bit 10 (INTx Disable) set it cannot assert INTx# (PCI
            // Local Bus 3.0 section 6.2.2), and firmware does leave it set.
            // Linux `do_pci_enable_device`: with neither MSI nor MSI-X
            // enabled and an interrupt pin present, clear the bit. The
            // aarch64 `enable_intx` above does the same.
            if am.read8(ops, loc, PCI_INTERRUPT_PIN) != 0 {
                let cmd = am.read16(ops, loc, PCI_COMMAND);
                if cmd & PCI_COMMAND_INTX_DISABLE != 0 {
                    cfgwrite::cfg_write16(
                        ops,
                        am,
                        loc,
                        PCI_COMMAND,
                        cmd & !PCI_COMMAND_INTX_DISABLE,
                    );
                }
            }
            debug!("MSI not found, using PCI interrupt");
        }

        debug!("pci device enable done");

        assigned_irq
    }
}

/// What [`msix::bringup::arm_first_vector`] needs and only the machine can
/// answer: where a BAR is, how big it is, and a mapping of it.
///
/// x86_64 only, and not by accident: the message address this arms is the
/// LAPIC window (`0xfee0_0000` plus the destination apic id), which is an x86
/// address. On riscv64 the message goes to an IMSIC or an APLIC window and on
/// aarch64 to the GIC's ITS, so arming a vector there with this address would
/// write a plausible-looking message that lands nowhere. The two BAR helpers
/// below are x86_64-only for their own reasons, which is what makes this a
/// compile error rather than a quiet wrong address.
#[cfg(target_arch = "x86_64")]
struct MachineBar<'a> {
    loc: Location,
    mapper: &'a Option<Arc<dyn IoMapper>>,
}

#[cfg(target_arch = "x86_64")]
impl msix::bringup::BarInfo for MachineBar<'_> {
    fn addr(&mut self, bar_reg: u16) -> u64 {
        unsafe { read_bar_addr(&PortOpsImpl, PCI_ACCESS, self.loc, bar_reg) }
    }
    fn len(&mut self, bar_reg: u16) -> u64 {
        unsafe { probe_bar_size(&PortOpsImpl, PCI_ACCESS, self.loc, bar_reg) }
    }
    fn map(&mut self, pa: u64, len: usize) -> usize {
        super::resolve_window(self.mapper, pa as usize, len, 0)
    }
}

/// Arms MSI-X on `loc`, behind the `pci.msix` hatch, and returns the irq to
/// use if it worked.
///
/// x86_64 only: see [`MachineBar`]. Elsewhere this is the stub below and the
/// device keeps the MSI it already had.
///
/// `irq` is what [`enable`] already assigned to MSI, if any: the same number
/// is reused so whatever handler the driver registers is the one the device
/// now raises. A device that declares MSI-X and no MSI gets a fresh number.
///
/// Every refusal is a "this device, not now", never a failure: the function
/// keeps the MSI (or the INTx line) it already had, which is exactly what it
/// has today with the hatch shut.
#[cfg(target_arch = "x86_64")]
fn arm_msix(
    loc: Location,
    mapper: &Option<Arc<dyn IoMapper>>,
    irq: Option<usize>,
) -> Option<usize> {
    if !msix::bringup::enabled() {
        return None;
    }
    arm_msix_now(loc, mapper, irq)
}

/// [`arm_msix`] with the hatch ignored: for a device the kernel hands to a
/// userspace driver (`crate::user`), which has no kernel driver for the
/// hatch to protect and gets no interrupt at all otherwise -- QEMU's
/// virtio-blk-pci offers MSI-X and no MSI. Only vector 0 is armed; the
/// table stays in a BAR the driver is not given.
#[cfg(target_arch = "x86_64")]
pub(crate) fn arm_msix_now(
    loc: Location,
    mapper: &Option<Arc<dyn IoMapper>>,
    irq: Option<usize>,
) -> Option<usize> {
    // A number of its own only for a function that had none from MSI, and
    // given back if MSI-X does not take.
    let fresh = irq.is_none();
    let irq = match irq {
        Some(i) => i as u32,
        None => next_msi_irq()?,
    };
    let mut bar = MachineBar { loc, mapper };
    match unsafe {
        msix::bringup::arm_first_vector_sin_escotilla(
            &PortOpsImpl,
            PCI_ACCESS,
            loc,
            msi_dest(),
            irq,
            &mut bar,
        )
    } {
        Ok(armado) => {
            // El releído de la entrada va en el log a propósito: es lo único
            // que dice, sin esperar una interrupción, que la tabla estaba
            // donde la capacidad decía.
            info!(
                "MSI-X armed on {:?}: {} vector(s), table in BAR {} at {:#x}, vector 0 -> irq {}; entry 0 reads back addr={:#x}:{:#x} data={:#x} ctrl={:#x}",
                loc,
                armado.cap.table_size,
                armado.cap.table_bir,
                armado.cap.table_offset,
                irq + 32,
                armado.entrada[1],
                armado.entrada[0],
                armado.entrada[2],
                armado.entrada[3],
            );
            if fresh {
                note_armed(loc, irq);
            }
            Some(irq as usize)
        }
        Err(why) => {
            debug!("MSI-X not armed on {:?}: {:?}", loc, why);
            if fresh {
                give_back(irq);
            }
            None
        }
    }
}

/// The non-x86_64 stub: no message address this code knows how to build, so
/// nothing is armed and nothing is logged.
#[cfg(not(target_arch = "x86_64"))]
fn arm_msix(
    _loc: Location,
    _mapper: &Option<Arc<dyn IoMapper>>,
    _irq: Option<usize>,
) -> Option<usize> {
    None
}

/// The non-x86_64 stub of [`arm_msix_now`].
#[cfg(not(target_arch = "x86_64"))]
pub(crate) fn arm_msix_now(
    _loc: Location,
    _mapper: &Option<Arc<dyn IoMapper>>,
    _irq: Option<usize>,
) -> Option<usize> {
    None
}

pub fn init_driver(dev: &PCIDevice, mapper: &Option<Arc<dyn IoMapper>>) -> DeviceResult<Device> {
    // Whether anybody will take it, and so wants its interrupt.
    let pci_id = (dev.id.vendor_id as u32) << 16 | dev.id.device_id as u32;
    let wanted = crate::user::pci_id_wanted(pci_id)
        || (dev.id.vendor_id == NVIDIA_VENDOR && dev.id.class == CLASS_DISPLAY)
        || super::pci_drivers::any_driver_for(dev);
    // Enable Memory Space and Bus Mastering, and MSI for a function wanted.
    let irq = unsafe { enable(dev.loc, 0, wanted) };
    // And, if the hatch is open, MSI-X instead of the MSI that just got armed.
    let irq = if wanted {
        arm_msix(dev.loc, mapper, irq).or(irq)
    } else {
        irq
    };

    // A function the boot leaves to userspace by its identity
    // (`udriver=pci-VVVV-DDDD@N`): no kernel driver looks at it.
    if reserve_by_id(dev, mapper, irq) {
        return Err(DeviceError::NotSupported);
    }
    // An NVIDIA GPU the boot leaves to its driver as a process
    // (`udriver=nvidia@N`): the kernel's own NVIDIA driver never sees it.
    if reserve_nvidia(dev, mapper, irq) {
        return Err(DeviceError::NotSupported);
    }

    // Try modular PCI drivers (ArceOS style)
    if let Ok(device) = super::pci_drivers::probe_pci_device(dev, mapper, irq) {
        return Ok(device);
    }

    Err(DeviceError::NotSupported)
}

/// [`crate::user::reserve_pci_by_id`] for `dev`: its window is its first
/// memory BAR, its interrupt the MSI [`enable`] armed.
fn reserve_by_id(dev: &PCIDevice, mapper: &Option<Arc<dyn IoMapper>>, irq: Option<usize>) -> bool {
    let pci_id = (dev.id.vendor_id as u32) << 16 | dev.id.device_id as u32;
    if !crate::user::pci_id_wanted(pci_id) {
        return false;
    }
    let place = place_of(dev);
    // The first memory BAR, at the length the scan found for it (the `pci`
    // crate's own is 2 short, and 4 GiB at most).
    let (addr, len) = place
        .bars
        .iter()
        .copied()
        .find(|&(addr, _)| addr != 0)
        .unwrap_or((0, 0));
    crate::user::reserve_pci_by_id(pci_id, Some(place), addr != 0, addr, len, || {
        crate::user::Wiring {
            irq: crate::pci_disks::vector(irq),
            vaddr: mapper.as_ref().and_then(|m| m.query_or_map(addr, len)),
        }
    })
}

/// The length of a memory BAR the `pci` crate decoded. It computes
/// `!(mask + 1)` where the size is `!mask + 1`, so it comes out 2 short (a
/// 16 MiB BAR reads 0xfffffe); a BAR's size is a power of two, and the
/// next one up is the true size. The kernel's own drivers map by pages and
/// never noticed; a driver in a process is told the length
/// (`ECLIPSE_DEVICE_PCI_FN`), so it is told the right one.
fn bar_len(decoded: u32) -> usize {
    if decoded == 0 {
        0
    } else {
        (decoded as usize).next_power_of_two()
    }
}

/// `dev`'s place on the bus and its memory BARs, as a claim hands them on.
///
/// What the boot's scan (or the hot plug that brought the function) recorded
/// when there is a record of this function: the lengths are found once,
/// before any driver runs, and never again under one. Otherwise they are
/// found now ([`place_with`]), which is only ever before the function's
/// driver has it: the scan itself, and a hot plug's bring-up.
fn place_of(dev: &PCIDevice) -> crate::user::PciPlace {
    let id = (dev.id.vendor_id as u32) << 16 | dev.id.device_id as u32;
    if let Some(place) = crate::user::pci_function_at(dev.loc.bus, dev.loc.device, dev.loc.function)
    {
        if place.id == id {
            return place;
        }
    }
    // SAFETY: the configuration space of a function the scan just found,
    // which no driver has yet.
    unsafe { place_with(&PortOpsImpl, PCI_ACCESS, dev) }
}

/// [`place_of`] through any configuration space, sizing the 64-bit BARs.
///
/// The `pci` crate keeps a BAR's length in a `u32` and sizes only its low
/// half, so a 64-bit BAR of 4 GiB or more -- a GPU's VRAM aperture with
/// Resizable BAR, 8 or 16 GiB, or a data-center card's 32 GiB -- came out
/// as exactly 4 GiB, which `OP_BAR`, `OP_BAR_LEN` and the claim's pin
/// checks then handed on. A 64-bit BAR is sized here over both halves,
/// with decoding off ([`probe_bar_size`]); a 32-bit one keeps the crate's
/// length, rounded to the power of two it came 2 short of ([`bar_len`]).
///
/// SAFETY: `ops` must reach `dev`'s configuration space through `am`, and no
/// driver may be using its BARs.
pub(crate) unsafe fn place_with<T: PortOps>(
    ops: &T,
    am: CSpaceAccessMethod,
    dev: &PCIDevice,
) -> crate::user::PciPlace {
    let mut bars = [(0, 0); 6];
    for (i, (slot, bar)) in bars.iter_mut().zip(dev.bars.iter()).enumerate() {
        if let Some(BAR::Memory(addr, len, _, kind)) = bar {
            let len = match kind {
                Type::Bits64 => {
                    let reg = BAR0 + 4 * i as u16;
                    match unsafe { probe_bar_size(ops, am, dev.loc, reg) } {
                        0 => bar_len(*len),
                        size => size as usize,
                    }
                }
                Type::Bits32 => bar_len(*len),
            };
            *slot = (*addr as usize, len);
        }
    }
    crate::user::PciPlace {
        bus: dev.loc.bus,
        device: dev.loc.device,
        function: dev.loc.function,
        bars,
        id: (dev.id.vendor_id as u32) << 16 | dev.id.device_id as u32,
        class: (dev.id.class as u32) << 16 | (dev.id.subclass as u32) << 8 | dev.id.prog_if as u32,
    }
}

/// NVIDIA's PCI vendor and the display controller class.
const NVIDIA_VENDOR: u16 = 0x10de;
const CLASS_DISPLAY: u8 = 0x03;

/// [`crate::user::reserve_pci_fn`] for an NVIDIA GPU: counted among the
/// GPUs whatever the boot asks, and left to userspace when it asks for it
/// (`udriver=nvidia@N`). The window is BAR 0, the GPU's registers.
fn reserve_nvidia(dev: &PCIDevice, mapper: &Option<Arc<dyn IoMapper>>, irq: Option<usize>) -> bool {
    if dev.id.vendor_id != NVIDIA_VENDOR || dev.id.class != CLASS_DISPLAY {
        return false;
    }
    let place = place_of(dev);
    let (addr, len) = place.bars[0];
    let pci_id = (dev.id.vendor_id as u32) << 16 | dev.id.device_id as u32;
    crate::user::reserve_pci_fn(
        crate::user::NVIDIA,
        addr != 0,
        pci_id,
        place,
        addr,
        len,
        || crate::user::Wiring {
            irq: crate::pci_disks::vector(irq),
            vaddr: mapper.as_ref().and_then(|m| m.query_or_map(addr, len)),
        },
    )
}

pub fn detach_driver(_loc: &Location) -> bool {
    false
}

pub fn init(mapper: Option<Arc<dyn IoMapper>>) -> DeviceResult<Vec<Device>> {
    let _mapper_driver = if let Some(m) = mapper.clone() {
        m.query_or_map(PCI_BASE, PAGE_SIZE * 256 * 32 * 8);
        // What maps the kernel's window onto the memory of a device a
        // process drives, when its driver says where a buffer of its is.
        crate::user::window::keep_mapper(&m);
        Some(m)
    } else {
        None
    };

    let mut dev_list = Vec::new();
    let mut bridges = Vec::new();
    let pci_iter = unsafe { scan_bus(&PortOpsImpl, PCI_ACCESS) };
    info!("");
    info!("--------- PCI bus:device:function ---------");
    for dev in pci_iter {
        info!(
            "pci: {}:{}:{} {:04x}:{:04x} ({} {}) irq: {}:{:?}",
            dev.loc.bus,
            dev.loc.device,
            dev.loc.function,
            dev.id.vendor_id,
            dev.id.device_id,
            dev.id.class,
            dev.id.subclass,
            dev.pic_interrupt_line,
            dev.interrupt_pin,
        );
        crate::user::record_pci_function(place_of(&dev));
        // A USB4 or Thunderbolt host: no driver of ours takes it, and until
        // now it went past without a word, which reads exactly like not
        // being there. `klog_info!` and not `info!`: the default maximum
        // level is `Warn`, so an `info!` here would be thrown away on the
        // only machine where the answer matters. See `bus::usb4`.
        if let Some(host) = crate::bus::usb4::host_function(
            dev.id.class,
            dev.id.subclass,
            dev.id.prog_if,
            dev.id.vendor_id,
            dev.id.device_id,
        ) {
            crate::klog_info!(
                "usb4: {:02x}:{:02x}.{} {:04x}:{:04x} is {}; nothing here drives it, {}\n",
                dev.loc.bus,
                dev.loc.device,
                dev.loc.function,
                dev.id.vendor_id,
                dev.id.device_id,
                host.what,
                crate::bus::usb4::what_it_means(host.cm),
            );
        }
        if matches!(dev.kind, DeviceKind::PciBridge(_)) {
            bridges.push(dev.loc);
        }
        let res = init_driver(&dev, &mapper);
        match res {
            Ok(d) => dev_list.push(d),
            // debug!, not warn!: `NotSupported` is the NORMAL outcome for every
            // PCI function without a driver (bridges, SMBus, audio, …), and at
            // LOG=warn each line costs ~10 ms of per-byte UART spin. Real
            // driver failures log at their own probe sites.
            Err(e) => debug!(
                "{:?}, failed to initialize PCI device: {:04x}:{:04x}",
                e, dev.id.vendor_id, dev.id.device_id
            ),
        }
    }
    // One AHCI controller can host several disks but the probe only returns the
    // first as a `Device`; collect the remaining SATA disks it parked (only
    // when the kernel drives AHCI, for the root: `user::keep_root_controllers`).
    for extra in crate::ata::ahci::take_extra_disks() {
        dev_list.push(extra);
    }
    // The bridges that are hot-plug slots, for what is plugged in later.
    slots::find(&bridges, &mapper);
    info!("---------");
    info!("");

    Ok(dev_list)
}

/// The first function whose identity `want` takes, by `(vendor, device)`.
///
/// A walk of the bus that reads the identity dword of each function (and
/// the header type of function 0) and nothing else. `scan_bus` is not one:
/// it sizes every BAR on the way, all ones written into it and the old value
/// back, which the boot's scan does once before any driver runs and which
/// must never happen under a driver using the BAR -- and a probe that asks
/// "is there such a card?" runs while earlier functions' drivers are up.
pub fn find_function(mut want: impl FnMut(u16, u16) -> bool) -> Option<Location> {
    // SAFETY: reads of configuration space, which answer all ones where
    // there is no function.
    unsafe { find_function_with(&PortOpsImpl, PCI_ACCESS, &mut want) }
}

/// [`find_function`] over any configuration space.
///
/// SAFETY: `ops` must reach configuration space through `am`.
pub(crate) unsafe fn find_function_with<T: PortOps>(
    ops: &T,
    am: CSpaceAccessMethod,
    want: &mut dyn FnMut(u16, u16) -> bool,
) -> Option<Location> {
    for bus in 0..=255u8 {
        for device in 0..32u8 {
            for function in 0..8u8 {
                let loc = Location {
                    bus,
                    device,
                    function,
                };
                let id = unsafe { am.read32(ops, loc, 0) };
                if id as u16 == 0xFFFF {
                    if function == 0 {
                        break;
                    }
                    continue;
                }
                if want(id as u16, (id >> 16) as u16) {
                    return Some(loc);
                }
                // A function 0 that is not of several devices ends it.
                if function == 0 && unsafe { am.read8(ops, loc, 0x0E) } & 0x80 == 0 {
                    break;
                }
            }
        }
    }
    None
}

pub fn find_device(vendor: u16, product: u16) -> Option<Location> {
    find_function(|v, d| (v, d) == (vendor, product))
}

#[cfg(all(test, target_arch = "x86_64"))]
mod config_space_tests {
    //! Host tests for what the driver reads out of, and writes into, a
    //! device's configuration space: where a BAR lives, how big it is, and
    //! how the device is told to interrupt.
    //!
    //! `read_bar_addr` is what tells the NVIDIA driver where BAR0 is and the
    //! AHCI driver where BAR5 is — the first thing either does on a real
    //! machine, and a number that is simply handed to us in a VM. QEMU shows
    //! this kernel 32-bit BARs below 4 GiB; a 2060 has a 64-bit prefetchable
    //! BAR1 of 256 MiB. So the 64-bit arm has never once run in a VM, which
    //! is the whole reason for a fake config space.
    //!
    //! The fake models the one thing that makes sizing work: a device leaves
    //! its writable address bits set and hardwires the rest, so writing
    //! all-ones and reading back returns the size mask with the type flags
    //! still in place.
    //!
    //! `enable_with` is the other half, and the reason it was split out of
    //! `enable`. Every number it programs — which APIC the message is
    //! addressed to, the vector inside it, the bit that arms it — has the
    //! same failure mode: a device that is found, claimed, and then never
    //! interrupts. That is a keyboard that types nothing and a card that
    //! receives nothing, and none of it shows up as an error anywhere.

    use super::*;
    use lock::Mutex;

    const CONFIG_ADDRESS: u32 = 0x0CF8;
    const CONFIG_DATA: u32 = 0x0CFC;

    struct FakeConfig {
        /// 256 bytes of configuration space, as 64 dwords.
        space: Mutex<[u32; 64]>,
        /// Which bits of each dword the device lets software change.
        writable: Mutex<[u32; 64]>,
        latched: Mutex<u32>,
        /// The decoding bits of the command register as they stood at every
        /// write into a BAR, or-ed together. A probe has to turn them off
        /// first, and nothing else could tell.
        decoding_on_bar_write: Mutex<u16>,
        /// How many times each dword has been read. A walk that loops does
        /// not return a wrong answer, it returns the right one after reading
        /// the same register over and over, and this is the only way to see
        /// the difference.
        reads: Mutex<[u32; 64]>,
    }

    impl FakeConfig {
        fn new() -> Self {
            let mut writable = [0u32; 64];
            // The command register is writable, which is what the probe
            // toggles to stop the device decoding while its BAR reads back
            // all-ones.
            writable[1] = 0xFFFF_FFFF;
            // Of the last header dword of a type-0 header only the
            // interrupt LINE byte is writable: the pin beside it is
            // read-only, and so are Min_Gnt and Max_Lat. A type-1 header's
            // Bridge Control there is read-write, which a test sets up.
            writable[PCI_INTERRUPT_LINE as usize / 4] = 0x0000_00FF;
            Self {
                space: Mutex::new([0u32; 64]),
                writable: Mutex::new(writable),
                latched: Mutex::new(0),
                decoding_on_bar_write: Mutex::new(0),
                reads: Mutex::new([0u32; 64]),
            }
        }

        /// Install a memory BAR of `size` bytes based at `base`. `flags` are
        /// the hardwired low bits: `0x0` 32-bit, `0x4` 64-bit, `0x8`
        /// prefetchable, `0x1` I/O.
        fn bar(&self, reg: u16, base: u64, size: u64, flags: u32) {
            let i = reg as usize / 4;
            let keep = if flags & 0x1 != 0 { 0x3u64 } else { 0xFu64 };
            let addr_mask = !(size - 1);
            let mut space = self.space.lock();
            let mut writable = self.writable.lock();
            space[i] = ((base & !keep) as u32) | flags;
            writable[i] = (addr_mask & !keep) as u32;
            if flags & 0x6 == 0x4 {
                space[i + 1] = (base >> 32) as u32;
                writable[i + 1] = (addr_mask >> 32) as u32;
            }
        }

        /// A 64-bit BAR the device will not let software place above 4 GiB:
        /// the upper dword is hardwired to zero. Real devices do this, and it
        /// is the case where a size taken as `!mask + 1` comes out nonsense.
        fn bar64_below_4g(&self, reg: u16, base: u64, size: u64) {
            self.bar(reg, base, size, 0x4);
            self.writable.lock()[reg as usize / 4 + 1] = 0;
            self.space.lock()[reg as usize / 4 + 1] = 0;
        }

        fn raw(&self, reg: u16) -> u32 {
            self.space.lock()[reg as usize / 4]
        }

        /// Point the capability list at `first`.
        fn cap_list(&self, first: u8) {
            self.space.lock()[PCI_CAP_PTR as usize / 4] = first as u32;
        }

        /// A capability of a kind this driver steps over, at `at`, chained to
        /// `next` (0 ends the list).
        fn other_cap(&self, at: u16, id: u8, next: u8) {
            self.space.lock()[at as usize / 4] = (id as u32) | ((next as u32) << 8);
        }

        /// An MSI capability at `at`. `ctrl` is Message Control, whose bit 7
        /// says the device can take a 64-bit address and whose bit 0 is the
        /// enable the driver sets. The id and the next pointer are hardwired
        /// as on a device; the three dwords behind Message Control are the
        /// address and the vector, and they are what software fills in.
        fn msi_cap(&self, at: u16, next: u8, ctrl: u16) {
            let i = at as usize / 4;
            let mut space = self.space.lock();
            let mut writable = self.writable.lock();
            space[i] = (PCI_CAP_ID_MSI as u32) | ((next as u32) << 8) | ((ctrl as u32) << 16);
            writable[i] = 0xFFFF_0000;
            for d in 1..4 {
                space[i + d] = 0;
                writable[i + d] = 0xFFFF_FFFF;
            }
        }

        /// How many times `reg`'s dword has been read.
        fn reads_of(&self, reg: u16) -> u32 {
            self.reads.lock()[reg as usize / 4]
        }

        /// The decoding bits seen while a BAR was being written.
        fn decoding_while_probing(&self) -> u16 {
            *self.decoding_on_bar_write.lock()
        }

        /// Leave `val` in a register, the way firmware would.
        fn preset(&self, reg: u16, val: u32) {
            self.space.lock()[reg as usize / 4] = val;
        }

        /// Let software change every bit of `reg`.
        fn all_writable(&self, reg: u16) {
            self.writable.lock()[reg as usize / 4] = 0xFFFF_FFFF;
        }
    }

    impl PortOps for FakeConfig {
        unsafe fn read8(&self, _port: u16) -> u8 {
            unreachable!("config space is reached a dword at a time")
        }
        unsafe fn read16(&self, _port: u16) -> u16 {
            unreachable!("config space is reached a dword at a time")
        }
        unsafe fn read32(&self, port: u32) -> u32 {
            assert_eq!(
                port, CONFIG_DATA,
                "read from a port that is not the data one"
            );
            let off = (*self.latched.lock() & 0xFC) as usize;
            self.reads.lock()[off / 4] += 1;
            self.space.lock()[off / 4]
        }
        unsafe fn write8(&self, _port: u16, _val: u8) {
            unreachable!("config space is reached a dword at a time")
        }
        unsafe fn write16(&self, _port: u16, _val: u16) {
            unreachable!("config space is reached a dword at a time")
        }
        unsafe fn write32(&self, port: u32, val: u32) {
            if port == CONFIG_ADDRESS {
                *self.latched.lock() = val;
                return;
            }
            assert_eq!(
                port, CONFIG_DATA,
                "wrote to a port that is not the data one"
            );
            let off = (*self.latched.lock() & 0xFC) as usize / 4;
            let w = self.writable.lock()[off];
            let mut space = self.space.lock();
            // Dwords 4..10 are the six BARs. A write there is a probe step.
            if (4..10).contains(&off) {
                *self.decoding_on_bar_write.lock() |= (space[1] & 0x3) as u16;
            }
            space[off] = (val & w) | (space[off] & !w);
        }
    }

    const LOC: Location = Location {
        bus: 1,
        device: 0,
        function: 0,
    };
    const IO: CSpaceAccessMethod = CSpaceAccessMethod::IO;
    const BAR1: u16 = 0x14;
    const MIB: u64 = 1 << 20;

    fn addr(c: &FakeConfig, reg: u16) -> u64 {
        unsafe { read_bar_addr(c, IO, LOC, reg) }
    }

    fn size(c: &FakeConfig, reg: u16) -> u64 {
        unsafe { probe_bar_size(c, IO, LOC, reg) }
    }

    #[test]
    fn a_32_bit_memory_bar_gives_its_base_and_its_size() {
        let c = FakeConfig::new();
        c.bar(BAR0, 0xF000_0000, 16 * MIB, 0x0);
        assert_eq!(addr(&c, BAR0), 0xF000_0000);
        assert_eq!(size(&c, BAR0), 16 * MIB);
    }

    #[test]
    fn the_type_flags_are_not_part_of_the_address() {
        let c = FakeConfig::new();
        // Prefetchable 32-bit: bit 3 set. Reading it as part of the address
        // would put the aperture 8 bytes off and every register with it.
        c.bar(BAR0, 0xF000_0000, 16 * MIB, 0x8);
        assert_eq!(c.raw(BAR0) & 0xF, 0x8, "the fake kept the flag bits");
        assert_eq!(addr(&c, BAR0), 0xF000_0000);
        assert_eq!(size(&c, BAR0), 16 * MIB);
    }

    #[test]
    fn a_64_bit_bar_is_read_from_both_halves() {
        let c = FakeConfig::new();
        // What a 2060 presents: a 256 MiB prefetchable BAR1 placed above
        // 4 GiB. Reading only the low half puts the aperture at 0 and every
        // access through it faults.
        c.bar(BAR1, 0x0000_0007_8000_0000, 256 * MIB, 0x4 | 0x8);
        assert_eq!(addr(&c, BAR1), 0x0000_0007_8000_0000);
        assert_eq!(size(&c, BAR1), 256 * MIB);
    }

    #[test]
    fn a_64_bit_bar_whose_low_half_is_all_flags_is_still_found() {
        let c = FakeConfig::new();
        // Base exactly on a 4 GiB boundary: the low dword holds nothing but
        // the type bits, so an "is the low dword zero" shortcut would drop a
        // perfectly good aperture.
        c.bar(BAR1, 0x0000_0001_0000_0000, 256 * MIB, 0x4);
        assert_eq!(addr(&c, BAR1), 0x0000_0001_0000_0000);
        assert_eq!(size(&c, BAR1), 256 * MIB);
    }

    #[test]
    fn a_resizable_bar_larger_than_four_gigabytes_is_sized_from_its_high_half() {
        let c = FakeConfig::new();
        // Resizable BAR: the whole 8 GiB of VRAM exposed through BAR1. Its
        // size mask has no bits at all in the low dword, so treating it as a
        // 32-bit BAR reports an aperture of zero -- and every smaller BAR
        // hides that, because for those the 32-bit arm happens to give the
        // same answer.
        c.bar(BAR1, 0x0000_0010_0000_0000, 8 * 1024 * MIB, 0x4 | 0x8);
        assert_eq!(addr(&c, BAR1), 0x0000_0010_0000_0000);
        assert_eq!(size(&c, BAR1), 8 * 1024 * MIB);
    }

    #[test]
    fn a_64_bit_bar_pinned_below_four_gigabytes_still_reports_its_size() {
        let c = FakeConfig::new();
        // A 64-bit BAR whose upper dword the device hardwires to zero. Its
        // size mask is then not one clean run of ones, and `!mask + 1` over
        // the combined value yields a number with the top 32 bits set —
        // gigabytes of aperture that do not exist. The size is the lowest bit
        // the device kept, which is right either way.
        c.bar64_below_4g(BAR1, 0xE000_0000, 256 * MIB);
        assert_eq!(addr(&c, BAR1), 0xE000_0000);
        assert_eq!(size(&c, BAR1), 256 * MIB);
    }

    #[test]
    fn an_io_bar_gives_its_port_and_its_size() {
        let c = FakeConfig::new();
        // 32 ports at 0xC000, which is what a NIC or an IDE function looks
        // like. The size arithmetic here used to parse as `!(mask + 1)`
        // rather than `!mask + 1`, so every I/O BAR came back two short.
        c.bar(BAR0, 0xC000, 32, 0x1);
        assert_eq!(addr(&c, BAR0), 0xC000);
        assert_eq!(size(&c, BAR0), 32);
        // And a one-port BAR, where being two short would underflow.
        c.bar(BAR0, 0xCF8, 4, 0x1);
        assert_eq!(size(&c, BAR0), 4);
        // An I/O BAR's address is bits 31:2, so bits 3:2 belong to the port
        // number. Masking them off the way a memory BAR is masked moves the
        // device eight ports down, onto whatever answers there.
        assert_eq!(
            addr(&c, BAR0),
            0xCF8,
            "bits 3:2 of an I/O BAR are address, not type flags"
        );
    }

    #[test]
    fn no_type_bit_a_device_reports_is_read_as_part_of_the_address() {
        // Bit 0 says I/O and nothing else does. Bits 2:1 are the memory type
        // — 00 anywhere in 32 bits, 10 anywhere in 64, and 01 the pre-2.2
        // "locate below 1 MiB" window that old devices still report — and
        // bit 3 is prefetchable. Read any of them as address and the base
        // comes back up to eight bytes off; read bit 1 as the I/O flag and a
        // memory window is handed over as a port number.
        for flags in [0x0u32, 0x2, 0x8, 0xA] {
            let c = FakeConfig::new();
            c.bar(BAR0, 0x000C_0000, 128 * 1024, flags);
            // A BAR of its own in the next register. Only type 10 makes the
            // one before it read its high half from here: a 32-bit BAR that
            // did would come back with this address in its top half, which
            // is an aperture at 0xF000_0000_000C_0000 and a driver mapping
            // nothing.
            c.bar(BAR1, 0xF000_0000, 16 * MIB, 0x0);
            assert_eq!(addr(&c, BAR0), 0x000C_0000, "flags {flags:#x}");
            assert_eq!(size(&c, BAR0), 128 * 1024, "flags {flags:#x}");
        }
    }

    #[test]
    fn a_bar_is_never_probed_while_the_device_is_still_decoding() {
        let c = FakeConfig::new();
        c.bar(BAR0, 0xF000_0000, 16 * MIB, 0x0);
        // Memory and I/O decoding on, as a device that firmware already
        // placed comes to us.
        unsafe { IO.write16(&c, LOC, PCI_COMMAND, 0x0007) };
        assert_eq!(size(&c, BAR0), 16 * MIB);
        // All-ones written into a BAR that is still decoding moves the
        // device to the top of the address space for as long as the probe
        // lasts, on top of whatever lives there. The spec says to stop the
        // decoding first; on a real bus the alternative is another device's
        // window, or a machine check.
        assert_eq!(
            c.decoding_while_probing(),
            0,
            "the BAR was rewritten with the device still answering"
        );
        assert_eq!(
            c.raw(PCI_COMMAND) & 0x7,
            0x7,
            "the probe left the device not decoding"
        );
    }

    #[test]
    fn an_unimplemented_bar_is_zero_rather_than_a_guess() {
        let c = FakeConfig::new();
        // Nothing installed: the register reads zero and stays zero however
        // hard it is written, which is how a device says "no BAR here".
        assert_eq!(addr(&c, BAR0), 0);
        assert_eq!(size(&c, BAR0), 0);
    }

    #[test]
    fn probing_leaves_the_device_exactly_as_it_found_it() {
        let c = FakeConfig::new();
        c.bar(BAR1, 0x0000_0007_8000_0000, 256 * MIB, 0x4 | 0x8);
        // Memory and I/O decoding enabled, plus bus master.
        unsafe { IO.write16(&c, LOC, PCI_COMMAND, 0x0007) };
        let before = (c.raw(BAR1), c.raw(BAR1 + 4), c.raw(PCI_COMMAND));

        assert_eq!(size(&c, BAR1), 256 * MIB);

        // The probe writes all-ones into the BAR and turns decoding off to do
        // it. Leaving either behind is not a wrong number, it is a device
        // that answers at the wrong address or not at all — and on the AHCI
        // path, a disk that never comes back.
        assert_eq!(
            (c.raw(BAR1), c.raw(BAR1 + 4), c.raw(PCI_COMMAND)),
            before,
            "the probe did not put the device back"
        );
        assert_eq!(addr(&c, BAR1), 0x0000_0007_8000_0000);
    }

    #[test]
    fn reading_an_address_never_disturbs_the_device() {
        let c = FakeConfig::new();
        c.bar(BAR0, 0xF000_0000, 16 * MIB, 0x0);
        unsafe { IO.write16(&c, LOC, PCI_COMMAND, 0x0007) };
        let before = (c.raw(BAR0), c.raw(PCI_COMMAND));
        // `read_bar_addr` exists precisely so the address can be had without
        // the side effects of a probe: some GPUs hang if BAR0 is written
        // during bring-up.
        for _ in 0..3 {
            assert_eq!(addr(&c, BAR0), 0xF000_0000);
        }
        assert_eq!((c.raw(BAR0), c.raw(PCI_COMMAND)), before);
    }

    #[test]
    fn the_size_of_a_mask_is_the_lowest_bit_the_device_kept() {
        // Every power of two a real BAR can be, and the degenerate mask.
        assert_eq!(size_from_mask(0), 0);
        for shift in 4..48 {
            let size = 1u64 << shift;
            assert_eq!(size_from_mask(!(size - 1)), size);
        }
        // A mask with a gap in it — what a hardwired upper dword produces —
        // still yields the size rather than a number built from the gap.
        assert_eq!(size_from_mask(0x0000_0000_F000_0000), 256 * MIB);
    }

    /// Where the MSI capability sits in these tests. Anything from 0x40 up
    /// is legal; the standard header ends there.
    const MSI: u16 = 0x50;
    /// Message Control bit 7: the device can be given a 64-bit address.
    const MSI_64BIT: u16 = 1 << 7;
    /// Message Control bit 0, as it sits in the capability's first dword.
    const MSI_ENABLE_IN_DWORD: u32 = 0x0001_0000;

    /// `enable_with` against a fake device, with an MSI number source of its
    /// own so the numbers a test sees start at one.
    fn enable_on(c: &FakeConfig, dest: u32) -> Option<usize> {
        let mut n = 0u32;
        unsafe {
            enable_with(c, IO, LOC, 0, dest, || {
                n += 1;
                Some(n)
            })
        }
    }

    #[test]
    fn an_msi_device_is_told_which_cpu_to_interrupt() {
        let c = FakeConfig::new();
        c.cap_list(MSI as u8);
        c.msi_cap(MSI, 0, MSI_64BIT);
        let irq = enable_on(&c, 7).expect("an MSI device gets a number");
        // The destination APIC id rides in bits 19:12 of the message
        // address. It was hardcoded to 0 once, on the reasoning that the BSP
        // is usually APIC 0; where firmware says otherwise, every message
        // went to a core that may never have come up.
        assert_eq!(
            c.raw(MSI + PCI_MSI_ADDR),
            0xfee0_7000,
            "the message is addressed to an APIC that does not run the handlers"
        );
        assert_eq!(
            c.raw(MSI + PCI_MSI_DATA_64) & 0xffff,
            irq as u32 + 32,
            "the vector is the irq number offset by 32"
        );
        assert_ne!(
            c.raw(MSI) & MSI_ENABLE_IN_DWORD,
            0,
            "the capability was programmed and then left disabled"
        );
        // And the legacy fallback did not also run. A device answered by
        // MSI has no business being handed an INTx line as well: the line
        // register is what the INTx path reads back, and a number left
        // there is a second, wrong claim on an interrupt this device will
        // never raise.
        assert_eq!(
            c.raw(PCI_INTERRUPT_LINE) & 0xff,
            0,
            "an MSI device was given a legacy interrupt line too"
        );
    }

    #[test]
    fn a_device_with_no_msi_capability_gets_the_legacy_interrupt_line() {
        let c = FakeConfig::new();
        assert_eq!(enable_on(&c, 7), None, "no capability, no MSI number");
        assert_eq!(
            c.raw(PCI_INTERRUPT_LINE) & 0xff,
            33,
            "a device with no MSI has to be given a line to raise"
        );
    }

    #[test]
    fn memory_space_and_bus_mastering_come_on_even_without_msi() {
        let c = FakeConfig::new();
        // INTX_DISABLE and SERR# enable, as firmware may well leave them,
        // on a function that has an INTx pin (INTA#) and no MSI.
        c.preset(PCI_COMMAND, 0x0000_0500);
        c.preset(PCI_INTERRUPT_LINE, 0x0000_0100);
        let _ = enable_on(&c, 0);
        let cmd = c.raw(PCI_COMMAND);
        assert_eq!(
            cmd & 0x7,
            0x7,
            "a DMA device needs I/O, memory space and bus mastering, MSI or not"
        );
        assert_ne!(
            cmd & 0x0100,
            0,
            "the bits the firmware left in the command register were thrown away"
        );
        // But not INTx Disable. With bit 10 set the function cannot assert
        // INTx# (PCI Local Bus 3.0 section 6.2.2), and with no MSI the INTx
        // line is the only interrupt it has: left set, the device falls back
        // to a line it can never raise, and a NIC or a disk only moves when
        // something polls it. Linux `do_pci_enable_device` clears the bit
        // for exactly this case (no MSI, no MSI-X, an interrupt pin), and the
        // aarch64 `enable_intx` above does the same.
        assert_eq!(
            cmd & 0x0400,
            0,
            "a device with no MSI was left unable to raise its INTx line"
        );
    }

    #[test]
    fn the_line_number_does_not_spill_into_a_bridge_s_control_register() {
        // A type-1 header: the dword at 0x3c is Interrupt Line, Interrupt
        // Pin and then Bridge Control, which is read-write (PCI-to-PCI
        // Bridge Architecture 1.2 section 3.2.5.18). Firmware set VGA Enable
        // (bit 3) and SERR# Enable (bit 1) in it.
        let c = FakeConfig::new();
        c.writable.lock()[PCI_INTERRUPT_LINE as usize / 4] = 0xFFFF_00FF;
        c.preset(PCI_INTERRUPT_LINE, 0x000A_0100);
        assert_eq!(enable_on(&c, 0), None);
        assert_eq!(c.raw(PCI_INTERRUPT_LINE) & 0xff, 33);
        // A dword-wide write of the line number zeroed Bridge Control: the
        // legacy console behind the bridge went dark and its errors went
        // unreported. Linux writes the line a byte at a time
        // (`pci_write_config_byte(dev, PCI_INTERRUPT_LINE, ..)`).
        assert_eq!(
            c.raw(PCI_INTERRUPT_LINE) >> 16,
            0x000A,
            "writing the interrupt line clobbered the bridge's control register"
        );
        assert_eq!(
            (c.raw(PCI_INTERRUPT_LINE) >> 8) & 0xff,
            1,
            "the interrupt pin was rewritten"
        );
    }

    #[test]
    fn the_msi_capability_is_found_behind_the_ones_in_front_of_it() {
        let c = FakeConfig::new();
        c.cap_list(0x40);
        c.other_cap(0x40, 0x01, 0x48); // power management
        c.other_cap(0x48, 0x10, MSI as u8); // PCI Express
        c.msi_cap(MSI, 0, MSI_64BIT);
        assert!(
            enable_on(&c, 0).is_some(),
            "the walk gave up before reaching the MSI capability"
        );
    }

    #[test]
    fn a_capability_that_points_at_itself_does_not_trap_the_probe() {
        let c = FakeConfig::new();
        c.cap_list(MSI as u8);
        c.other_cap(MSI, 0x10, MSI as u8);
        assert_eq!(enable_on(&c, 0), None);
        assert_eq!(
            c.raw(PCI_INTERRUPT_LINE) & 0xff,
            33,
            "the walk got out but the device was left without an interrupt"
        );
        // And it got out at once. Reaching the same capability twice is
        // already the whole list; walking it to the step limit instead is
        // sixty-odd config reads of a register whose answer will not change,
        // on every device on the bus, at every boot.
        assert!(
            c.reads_of(MSI) <= 2,
            "the same capability was read {} times",
            c.reads_of(MSI)
        );
    }

    #[test]
    fn a_ring_of_capabilities_stops_at_the_step_limit() {
        // Two capabilities pointing at each other: never equal to the one
        // before, so the pointer guard never fires and only the step count
        // ends it.
        let c = FakeConfig::new();
        c.cap_list(0x50);
        c.other_cap(0x50, 0x10, 0x60);
        c.other_cap(0x60, 0x11, 0x50);
        assert_eq!(enable_on(&c, 0), None);
        // Each step reads its capability's dword twice, for the id and for
        // the pointer, so the whole walk fits in twice the step limit. The
        // limit is what ends this one: without it the loop does not finish
        // at all.
        assert!(
            c.reads_of(0x50) + c.reads_of(0x60) <= 2 * PCI_MAX_CAP_TRAVERSAL as u32,
            "the walk took {} reads",
            c.reads_of(0x50) + c.reads_of(0x60)
        );
    }

    /// A capability pointer is a dword offset: its low two bits are
    /// reserved and firmware does leave them set. Followed as they are, the
    /// walk reads a dword from the middle of a capability and takes
    /// whatever byte lands where the id should be for one --- so the MSI
    /// capability behind it is never found and the function keeps INTx.
    #[test]
    fn a_capability_pointer_is_followed_dword_aligned() {
        let c = FakeConfig::new();
        // The list head and the pointer to the next one, each with the two
        // reserved bits set.
        c.cap_list(0x40 | 0x3);
        c.other_cap(0x40, 0x01, (MSI as u8) | 0x3);
        c.msi_cap(MSI, 0, MSI_64BIT);
        assert!(
            enable_on(&c, 0).is_some(),
            "the reserved bits of a capability pointer were followed"
        );
    }

    /// A function that has gone --- a hot-plug card pulled out mid-walk ---
    /// answers all ones to every read. The walk has to stop there: 0xFF is
    /// not a capability id, and following 0xFF as the pointer to the next
    /// one walks a dword of a device that is not on the bus.
    #[test]
    fn a_function_that_answers_all_ones_ends_the_walk() {
        let c = FakeConfig::new();
        c.cap_list(0x40);
        c.preset(0x40, 0xFFFF_FFFF);
        assert_eq!(enable_on(&c, 0), None, "a gone function got a vector");
        assert_eq!(
            c.reads_of(0x40),
            1,
            "0xff was taken for a capability and followed as a pointer"
        );
    }

    /// What a claim hands a driver in a process (`ECLIPSE_DEVICE_PCI_FN`):
    /// where each memory BAR is, how long it is, and whose the function is.
    /// A 64-bit BAR is sized here over both halves, because the `pci` crate
    /// keeps a length in a `u32` and a GPU's 8 GiB aperture came out as
    /// exactly 4 GiB; a 32-bit one keeps the crate's length, rounded to the
    /// power of two it came 2 short of.
    #[test]
    fn a_functions_place_says_where_each_bar_is_how_long_and_whose_it_is() {
        let c = FakeConfig::new();
        // A 2060's two: 16 MiB of registers in a 32-bit BAR0, and VRAM in a
        // 64-bit prefetchable BAR1 of 8 GiB placed above 4 GiB.
        c.bar(BAR0, 0xF000_0000, 16 * MIB, 0x0);
        c.bar(BAR1, 0x80_0000_0000, 8 * 1024 * MIB, 0xC);
        let dev = PCIDevice {
            loc: LOC,
            id: Identifier {
                vendor_id: 0x10de,
                device_id: 0x1f06,
                revision_id: 0xa1,
                prog_if: 0x00,
                class: 0x03,
                subclass: 0x00,
            },
            command: Command::empty(),
            status: Status::empty(),
            cache_line_size: 0,
            latency_timer: 0,
            multifunction: true,
            bist_capable: false,
            bars: [
                Some(BAR::Memory(
                    0xF000_0000,
                    16 * MIB as u32 - 2,
                    Prefetchable::No,
                    Type::Bits32,
                )),
                Some(BAR::Memory(
                    0x80_0000_0000,
                    0xFFFF_FFFE,
                    Prefetchable::Yes,
                    Type::Bits64,
                )),
                None,
                None,
                None,
                None,
            ],
            kind: DeviceKind::Unknown,
            pic_interrupt_line: 0,
            interrupt_pin: None,
            cspace_access_method: IO,
            capabilities: None,
        };
        let place = unsafe { place_with(&c, IO, &dev) };
        assert_eq!((place.bus, place.device, place.function), (1, 0, 0));
        assert_eq!(place.bars[0], (0xF000_0000, 16 * MIB as usize));
        assert_eq!(
            place.bars[1],
            (0x80_0000_0000, 8 * 1024 * MIB as usize),
            "a 64-bit BAR is sized over both halves, not clamped to 4 GiB"
        );
        assert_eq!(place.bars[2], (0, 0), "a BAR the function has not");
        assert_eq!(place.id, 0x10de_1f06, "the vendor in the top half");
        assert_eq!(
            place.class, 0x0003_0000,
            "the class in the top half, then the subclass, then prog_if"
        );

        // A 64-bit BAR the probe cannot size --- the device keeps no
        // address bit of it --- falls back to the crate's length, not to
        // nothing: a length of zero is an aperture a driver cannot map.
        let mut blind = dev.clone();
        blind.bars[1] = Some(BAR::Memory(0, 0x00ff_fffe, Prefetchable::No, Type::Bits64));
        let place = unsafe { place_with(&FakeConfig::new(), IO, &blind) };
        assert_eq!(place.bars[1], (0, 16 * MIB as usize));
    }

    #[test]
    fn a_capability_pointer_inside_the_standard_header_is_refused() {
        // 0x00..0x40 is the standard header, so a pointer there is a device
        // (or a bus) answering nonsense. Following it reads the header as if
        // it were a capability list, and what it finds there can look like
        // anything — including, as here, an MSI capability.
        let c = FakeConfig::new();
        c.cap_list(0x38);
        c.msi_cap(0x38, 0, MSI_64BIT);
        assert_eq!(
            enable_on(&c, 0),
            None,
            "the header was walked as a capability list"
        );
    }

    #[test]
    fn a_32_bit_capability_gets_its_vector_where_the_upper_address_would_go() {
        let c = FakeConfig::new();
        c.cap_list(MSI as u8);
        c.msi_cap(MSI, 0, 0);
        let irq = enable_on(&c, 3).expect("an MSI device gets a number");
        assert_eq!(
            c.raw(MSI + PCI_MSI_DATA_32) & 0xffff,
            irq as u32 + 32,
            "a 32-bit capability carries its data one dword earlier"
        );
        assert_eq!(
            c.raw(MSI + PCI_MSI_DATA_64),
            0,
            "a 32-bit capability has no fourth dword to write"
        );
    }

    #[test]
    fn a_64_bit_capability_has_its_upper_address_cleared_before_it_is_armed() {
        let c = FakeConfig::new();
        c.cap_list(MSI as u8);
        c.msi_cap(MSI, 0, MSI_64BIT);
        // Whatever was in the upper dword before us. The LAPIC window is at
        // 0xFEE00000, so the upper half has to be zero; left alone, the
        // device latches an address no CPU is listening at.
        c.preset(MSI + PCI_MSI_UPPER_ADDR, 0xdead_beef);
        let irq = enable_on(&c, 0).expect("an MSI device gets a number");
        assert_eq!(
            c.raw(MSI + PCI_MSI_UPPER_ADDR),
            0,
            "the upper half of the message address was left as we found it"
        );
        assert_eq!(
            c.raw(MSI + PCI_MSI_DATA_64) & 0xffff,
            irq as u32 + 32,
            "a 64-bit capability carries its data one dword later"
        );
    }

    #[test]
    fn each_device_gets_a_vector_of_its_own() {
        // Two devices sharing one number means one card's interrupts arrive
        // as the other's, and the handler that runs is the wrong one.
        let mut n = 0u32;
        let mut next = || {
            n += 1;
            Some(n)
        };
        let a = FakeConfig::new();
        a.cap_list(MSI as u8);
        a.msi_cap(MSI, 0, MSI_64BIT);
        let b = FakeConfig::new();
        b.cap_list(MSI as u8);
        b.msi_cap(MSI, 0, MSI_64BIT);
        let first = unsafe { enable_with(&a, IO, LOC, 0, 0, &mut next) };
        let second = unsafe { enable_with(&b, IO, LOC, 0, 0, &mut next) };
        assert_eq!((first, second), (Some(1), Some(2)));
        assert_ne!(
            a.raw(MSI + PCI_MSI_DATA_64),
            b.raw(MSI + PCI_MSI_DATA_64),
            "two devices were given the same vector"
        );
    }

    #[test]
    fn with_no_vector_left_msi_stays_off_and_the_line_is_used() {
        let c = FakeConfig::new();
        c.cap_list(MSI as u8);
        c.msi_cap(MSI, 0, MSI_64BIT);
        c.preset(PCI_INTERRUPT_LINE, 0x0100);
        let irq = unsafe { enable_with(&c, IO, LOC, 0, 0, || None) };
        assert_eq!(irq, None);
        assert_eq!(
            c.raw(MSI) & MSI_ENABLE_IN_DWORD,
            0,
            "MSI armed with no vector"
        );
        assert_eq!(
            c.raw(PCI_INTERRUPT_LINE) & 0xff,
            33,
            "the INTx line instead"
        );
    }

    #[test]
    fn a_second_msi_capability_takes_no_second_vector() {
        let c = FakeConfig::new();
        c.cap_list(MSI as u8);
        c.msi_cap(MSI, 0x60, MSI_64BIT);
        c.msi_cap(0x60, 0, MSI_64BIT);
        let mut taken = 0;
        let irq = unsafe {
            enable_with(&c, IO, LOC, 0, 0, || {
                taken += 1;
                Some(7)
            })
        };
        assert_eq!((irq, taken), (Some(7), 1));
    }

    #[test]
    fn revealing_the_registers_keeps_only_the_page_aligned_part_of_the_address() {
        let c = FakeConfig::new();
        c.all_writable(BAR0);
        let _ = unsafe { enable_with(&c, IO, LOC, 0xf000_0abc, 0, || Some(1)) };
        assert_eq!(
            c.raw(BAR0),
            0xf000_0000,
            "a BAR holds a base address, and the low bits of one are type flags"
        );
    }

    /// What a claim is told of each BAR's length ([`place_with`]).
    #[test]
    fn a_64_bit_bar_of_4_gib_or_more_keeps_its_length() {
        let c = FakeConfig::new();
        c.preset(0x00, 0x2489_10de);
        c.preset(0x08, 0x0300_00a1);
        c.preset(0x04, 0x0010_0007);
        // BAR0 16 MiB of registers, BAR1 a 16 GiB VRAM aperture (Resizable
        // BAR), BAR3 32 MiB, both 64-bit prefetchable.
        c.bar(0x10, 0xf600_0000, 16 << 20, 0x0);
        c.bar(0x14, 0x40_0000_0000, 16 << 30, 0xc);
        c.bar(0x1c, 0x60_0000_0000, 32 << 20, 0xc);
        let dev = unsafe { probe_function(&c, LOC, IO) }.unwrap();
        let p = unsafe { place_with(&c, IO, &dev) };
        assert_eq!(p.bars[0], (0xf600_0000, 16 << 20));
        assert_eq!(p.bars[1], (0x40_0000_0000, 16 << 30));
        assert_eq!(p.bars[2], (0, 0), "the upper half of BAR 1");
        assert_eq!(p.bars[3], (0x60_0000_0000, 32 << 20));
        // Sized with decoding off, and the BARs and command are as they were.
        assert_eq!(c.decoding_while_probing(), 0);
        assert_eq!(c.raw(0x14), 0x0000_000c);
        assert_eq!(c.raw(0x18), 0x40);
        assert_eq!(c.raw(0x04) & 0xffff, 0x0007);
    }
}

#[cfg(test)]
mod bar_len_tests {
    use super::bar_len;

    #[test]
    fn a_bar_s_length_is_the_power_of_two_the_pci_crate_came_2_short_of() {
        assert_eq!(bar_len(0x00ff_fffe), 16 << 20);
        assert_eq!(bar_len(0x0fff_fffe), 256 << 20);
        assert_eq!(bar_len(0xffe), 0x1000);
        // An exact one stays as it is, and none is none.
        assert_eq!(bar_len(0x1000), 0x1000);
        assert_eq!(bar_len(0), 0);
    }
}

#[cfg(test)]
mod find_function_tests {
    //! [`find_function_with`] against a bus of a few functions, through the
    //! legacy ports: what it finds, and that it never writes anything but
    //! the address latch (a BAR sizing is a write of all ones).
    use super::*;
    use alloc::collections::BTreeMap;
    use core::cell::{Cell, RefCell};

    struct Bus {
        /// `(bus, device, function)` -> (identity dword, header type byte).
        functions: BTreeMap<(u8, u8, u8), (u32, u8)>,
        latched: Cell<u32>,
        data_writes: Cell<usize>,
        reads: RefCell<usize>,
    }

    impl Bus {
        fn new(functions: &[((u8, u8, u8), u32, u8)]) -> Self {
            Self {
                functions: functions.iter().map(|&(l, id, h)| (l, (id, h))).collect(),
                latched: Cell::new(0),
                data_writes: Cell::new(0),
                reads: RefCell::new(0),
            }
        }
    }

    impl PortOps for Bus {
        unsafe fn read8(&self, _: u16) -> u8 {
            unreachable!()
        }
        unsafe fn read16(&self, _: u16) -> u16 {
            unreachable!()
        }
        unsafe fn read32(&self, _port: u32) -> u32 {
            *self.reads.borrow_mut() += 1;
            let a = self.latched.get();
            let at = ((a >> 16) as u8, (a >> 11) as u8 & 0x1f, (a >> 8) as u8 & 7);
            match (self.functions.get(&at), a & 0xfc) {
                (None, _) => !0,
                (Some(&(id, _)), 0) => id,
                (Some(&(_, header)), 0x0c) => (header as u32) << 16,
                (Some(_), _) => 0,
            }
        }
        unsafe fn write8(&self, _: u16, _: u8) {
            unreachable!()
        }
        unsafe fn write16(&self, _: u16, _: u16) {
            unreachable!()
        }
        unsafe fn write32(&self, port: u32, val: u32) {
            if port == 0xCF8 {
                self.latched.set(val);
            } else {
                self.data_writes.set(self.data_writes.get() + 1);
            }
        }
    }

    fn find(bus: &Bus, vendor: u16, device: u16) -> Option<(u8, u8, u8)> {
        let mut want = |v, d| (v, d) == (vendor, device);
        unsafe { find_function_with(bus, CSpaceAccessMethod::IO, &mut want) }
            .map(|l| (l.bus, l.device, l.function))
    }

    #[test]
    fn a_function_is_found_by_its_identity_and_nothing_is_written() {
        let bus = Bus::new(&[
            ((0, 0, 0), 0x2918_8086, 0x00),
            // Several functions, the one wanted on function 2.
            ((0, 3, 0), 0x1000_1af4, 0x80),
            ((0, 3, 2), 0x1041_1af4, 0x00),
            ((2, 0, 0), 0x10d3_8086, 0x00),
        ]);
        assert_eq!(find(&bus, 0x1af4, 0x1041), Some((0, 3, 2)));
        assert_eq!(find(&bus, 0x8086, 0x10d3), Some((2, 0, 0)));
        assert_eq!(find(&bus, 0x10de, 0x1f06), None);
        assert_eq!(
            bus.data_writes.get(),
            0,
            "a walk of identities writes nothing"
        );
    }

    /// A device whose function 0 is not there is not there: the seven
    /// numbers above it are a multifunction device's other functions, and
    /// something answering on one of them with nothing on 0 is a bus
    /// returning line noise. Walking them anyway costs eight reads for
    /// every empty device on all 256 buses, and can hand back a location
    /// no function owns.
    #[test]
    fn a_device_with_no_function_0_is_not_walked_past_it() {
        let bus = Bus::new(&[((0, 7, 1), 0x1041_1af4, 0x00)]);
        assert_eq!(find(&bus, 0x1af4, 0x1041), None);
        let mut seen = Vec::new();
        let mut want = |v: u16, d: u16| {
            seen.push((v, d));
            false
        };
        unsafe { find_function_with(&bus, CSpaceAccessMethod::IO, &mut want) };
        assert!(
            seen.is_empty(),
            "a function was offered without its device: {:?}",
            seen
        );
    }

    #[test]
    fn a_function_0_of_one_function_ends_its_device() {
        // A device that answers on every function number with the same
        // identity (it decodes only the device bits): only function 0 is it.
        let mut functions = Vec::new();
        for f in 0..8 {
            functions.push(((0, 5, f), 0x1234_8086, 0x00));
        }
        let bus = Bus::new(&functions);
        let mut seen = Vec::new();
        let mut want = |v: u16, d: u16| {
            seen.push((v, d));
            false
        };
        unsafe { find_function_with(&bus, CSpaceAccessMethod::IO, &mut want) };
        assert_eq!(seen, [(0x8086, 0x1234)]);
    }
}

#[cfg(test)]
mod msi_pool_tests {
    //! The MSI numbers [`next_msi_irq`] hands out and [`release_msi`] takes
    //! back.
    //!
    //! With no `IrqScheme` installed --- `set_msi_vectors` is the kernel's
    //! own call at bring-up and no test makes it --- the counter is the
    //! pool, and what matters about it is its ceiling: every number is
    //! offset by 32 on the way into a message, so one past 0xef lands among
    //! the local APIC's own vectors, where an MSI arrives as a spurious
    //! interrupt or as an IPI nobody sent.
    use super::*;
    use core::sync::atomic::Ordering;

    fn loc(device: u8) -> Location {
        Location {
            bus: 0,
            device,
            function: 0,
        }
    }

    /// The globals here are the crate's, so both tests hold its test lock
    /// and put back what they found.
    #[test]
    fn msi_numbers_stop_before_the_local_apics_own_vectors() {
        let _serialised = crate::test_globals::LOCK.lock();
        let was = MSI_IRQ.load(Ordering::Relaxed);
        // One short of the last number whose vector is still below 0xf0.
        MSI_IRQ.store(0xf0 - 32 - 2, Ordering::Relaxed);
        assert_eq!(next_msi_irq(), Some(0xf0 - 32 - 1), "0xef is a vector");
        assert_eq!(next_msi_irq(), None, "0xf0 is the local APIC's");
        assert_eq!(next_msi_irq(), None, "and it stays refused");
        MSI_IRQ.store(was, Ordering::Relaxed);
    }

    #[test]
    fn the_numbers_a_function_was_armed_with_come_back_when_it_goes() {
        let _serialised = crate::test_globals::LOCK.lock();
        let kept = core::mem::take(&mut *ARMED.lock());
        note_armed(loc(1), 7);
        note_armed(loc(1), 8);
        note_armed(loc(2), 9);
        release_msi(loc(1));
        assert_eq!(
            *ARMED.lock(),
            [(loc(2), 9)],
            "the function that went is still armed, or the one that stayed is not"
        );
        release_msi(loc(2));
        assert!(ARMED.lock().is_empty());
        // A function nobody armed takes nothing with it.
        release_msi(loc(3));
        assert!(ARMED.lock().is_empty());
        *ARMED.lock() = kept;
    }
}
