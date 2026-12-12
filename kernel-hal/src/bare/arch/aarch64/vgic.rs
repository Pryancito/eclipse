//! The GICv2 virtualization extensions, for KVM's in-kernel vGIC.
//!
//! As Linux's `vgic-v2` does: the guest's CPU interface is the GIC's own
//! virtual CPU interface (GICV), mapped where the guest looks for its GICC,
//! so it acknowledges and ends interrupts without leaving; what it is given
//! goes in through the list registers of the hypervisor control interface
//! (GICH), which hold one vCPU's state while it runs and are swapped with
//! [`VgicCpu`] around every trip. The distributor is the caller's to emulate
//! (`linux-object`'s `vgic`), from the stage-2 faults on its page.
//!
//! GICH is plain MMIO: the EL1 kernel reads and writes it with interrupts
//! off around the `hvc` of the trip, and `GICH_HCR.En` is set only while a
//! guest runs, so the maintenance interrupt is quiet in the host.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::common::vm::GenericPageTable;
use crate::mem::phys_to_virt;
use crate::{MMUFlags, PhysAddr};
use zcore_drivers::utils::devicetree::GicV2Virt;

/// GICH register offsets.
const GICH_HCR: usize = 0x000;
const GICH_VTR: usize = 0x004;
const GICH_VMCR: usize = 0x008;
const GICH_APR: usize = 0x0f0;
const GICH_LR0: usize = 0x100;

/// `GICH_HCR`: the virtual CPU interface on.
pub const HCR_EN: u32 = 1 << 0;
/// `GICH_HCR.UIE`: a maintenance interrupt while at most one list register
/// is valid, so the caller can refill them (more pending than fit).
pub const HCR_UIE: u32 = 1 << 1;

/// The most list registers a GICv2 has.
pub const MAX_LR: usize = 64;

/// List register fields (`GICH_LRn`).
pub const LR_VIRTUAL_ID: u32 = 0x3ff;
pub const LR_CPUID_SHIFT: u32 = 10;
/// A maintenance interrupt when the guest ends it (software interrupts only).
pub const LR_EOI: u32 = 1 << 19;
pub const LR_PRIORITY_SHIFT: u32 = 23;
pub const LR_STATE_SHIFT: u32 = 28;
pub const LR_PENDING: u32 = 1 << 28;
pub const LR_ACTIVE: u32 = 1 << 29;
pub const LR_GROUP1: u32 = 1 << 30;

struct Hw {
    gich: usize,
    gicv: PhysAddr,
    nr_lr: usize,
    maint: u32,
}

static HW: spin::Once<Hw> = spin::Once::new();

/// The CPUs that enabled the maintenance interrupt (a PPI: banked per CPU).
static MAINT_ON: AtomicU64 = AtomicU64::new(0);

/// Map GICH and read how many list registers there are. Called once, from
/// the device-tree probe, with what the GIC node said.
pub(super) fn probe(found: Option<GicV2Virt>) {
    let Some(v) = found else {
        return;
    };
    if !super::virt::available() {
        return;
    }
    let (gich, len) = (v.gich.0 as usize, (v.gich.1 as usize).clamp(0x1000, 0x2000));
    let vaddr = phys_to_virt(gich);
    {
        let mut pt = super::vm::kernel_page_table().lock();
        if pt.query(vaddr).is_err()
            && pt
                .map_cont(
                    vaddr,
                    len,
                    gich,
                    MMUFlags::READ | MMUFlags::WRITE | MMUFlags::DEVICE,
                )
                .is_err()
        {
            warn!("[kvm] vgic: cannot map GICH at {gich:#x}");
            return;
        }
    }
    // SAFETY: just mapped, and GICH_VTR is read-only.
    let vtr = unsafe { core::ptr::read_volatile((vaddr + GICH_VTR) as *const u32) };
    let nr_lr = ((vtr & 0x3f) as usize + 1).min(MAX_LR);
    if let Some(gic) = crate::drivers::all_irq().first() {
        let _ = gic.register_handler(v.maint_intid as usize, alloc::sync::Arc::new(|| {}));
    }
    info!(
        "[kvm] vgic: GICv2 virtualization: GICH {gich:#x}, GICV {:#x}, {nr_lr} list registers, maintenance {}",
        v.gicv.0, v.maint_intid
    );
    HW.call_once(|| Hw {
        gich: vaddr,
        gicv: v.gicv.0 as PhysAddr,
        nr_lr,
        maint: v.maint_intid,
    });
}

/// Whether guests can have an in-kernel GIC: the host GIC has the
/// virtualization extensions and EL2 is the kernel's.
pub fn available() -> bool {
    HW.get().is_some()
}

/// The physical address of the virtual CPU interface (8 KiB), to map at the
/// guest's GICC.
pub fn gicv_base() -> Option<PhysAddr> {
    HW.get().map(|h| h.gicv)
}

/// How many list registers there are.
pub fn nr_lr() -> usize {
    HW.get().map_or(0, |h| h.nr_lr)
}

/// One vCPU's virtual CPU interface while it is out of the guest.
#[derive(Debug, Clone)]
pub struct VgicCpu {
    /// `GICH_HCR` for the next trip ([`HCR_EN`] and [`HCR_UIE`]).
    pub hcr: u32,
    /// `GICH_VMCR`: the guest's GICC_CTLR, PMR and BPR as GICV keeps them.
    pub vmcr: u32,
    /// `GICH_APR`: the active priorities.
    pub apr: u32,
    /// The list registers, the first [`nr_lr`] of them used.
    pub lr: [u32; MAX_LR],
}

impl Default for VgicCpu {
    fn default() -> Self {
        Self {
            hcr: HCR_EN,
            vmcr: 0,
            apr: 0,
            lr: [0; MAX_LR],
        }
    }
}

impl VgicCpu {
    /// Into GICH, before the trip (interrupts off, on the CPU of the trip).
    ///
    /// # Safety
    /// Interrupts must be off until the matching [`save`](Self::save).
    pub(super) unsafe fn load(&self) {
        let Some(hw) = HW.get() else {
            return;
        };
        let cpu = crate::cpu::cpu_id() as usize;
        if cpu < 64 && MAINT_ON.load(Ordering::Relaxed) & (1 << cpu) == 0 {
            MAINT_ON.fetch_or(1 << cpu, Ordering::Relaxed);
            // GICD_ISENABLER0 is banked: this CPU's PPIs.
            let isen = phys_to_virt(crate::KCONFIG.gic_base) + 0x100;
            core::ptr::write_volatile(isen as *mut u32, 1 << hw.maint);
        }
        let w = |off: usize, v: u32| core::ptr::write_volatile((hw.gich + off) as *mut u32, v);
        w(GICH_VMCR, self.vmcr);
        w(GICH_APR, self.apr);
        for (i, &lr) in self.lr[..hw.nr_lr].iter().enumerate() {
            w(GICH_LR0 + 4 * i, lr);
        }
        w(GICH_HCR, self.hcr);
    }

    /// Out of GICH, after the trip, and the interface off again.
    ///
    /// # Safety
    /// As for [`load`](Self::load).
    pub(super) unsafe fn save(&mut self) {
        let Some(hw) = HW.get() else {
            return;
        };
        let r = |off: usize| core::ptr::read_volatile((hw.gich + off) as *const u32);
        self.vmcr = r(GICH_VMCR);
        self.apr = r(GICH_APR);
        for (i, lr) in self.lr[..hw.nr_lr].iter_mut().enumerate() {
            *lr = r(GICH_LR0 + 4 * i);
        }
        core::ptr::write_volatile((hw.gich + GICH_HCR) as *mut u32, 0);
    }
}
