//! The distributor of KVM's in-kernel GICv2 (`KVM_DEV_TYPE_ARM_VGIC_V2`),
//! as Linux's `vgic` keeps it: every interrupt's enable, pending, active,
//! priority, target and trigger, the guest's MMIO accesses to its page, and
//! the hand-over to a vCPU's list registers.
//!
//! Before a trip [`Dist::fill`] puts what that vCPU should see (what it has
//! active, then what is pending for it, best priority first) in its list
//! registers, and takes the pending state it handed over out of the
//! distributor; after the trip [`Dist::sync`] puts back what the guest did
//! not take and records what it left active. So the distributor holds the
//! whole state whenever no trip is under way, which is all the device
//! attributes and the MMIO emulation look at.
//!
//! Pure: no hardware here (`kernel_hal::vcpu::vgic` swaps the list
//! registers), so the host tests drive it.

use alloc::vec::Vec;

/// SGIs and PPIs: banked per CPU.
pub const NR_PRIVATE: u32 = 32;
/// GICv2 addresses at most 8 CPUs.
pub const MAX_CPUS: usize = 8;
/// The priority bits kept (5, as Linux's `VGIC_PRI_BITS`).
const PRIORITY_MASK: u8 = 0xf8;
/// `GICD_IIDR`: ARM as implementer, KVM's product id, revision 3.
pub const IIDR: u32 = 0x4b00_343b;

/// List register fields (GICv2 `GICH_LRn`).
pub mod lr {
    pub const VIRTUAL_ID: u32 = 0x3ff;
    pub const CPUID_SHIFT: u32 = 10;
    pub const EOI: u32 = 1 << 19;
    pub const PRIORITY_SHIFT: u32 = 23;
    pub const PENDING: u32 = 1 << 28;
    pub const ACTIVE: u32 = 1 << 29;
    pub const GROUP1: u32 = 1 << 30;
}

/// Distributor register offsets.
mod reg {
    pub const CTLR: u32 = 0x000;
    pub const TYPER: u32 = 0x004;
    pub const IIDR: u32 = 0x008;
    pub const IGROUPR: u32 = 0x080;
    pub const ISENABLER: u32 = 0x100;
    pub const ICENABLER: u32 = 0x180;
    pub const ISPENDR: u32 = 0x200;
    pub const ICPENDR: u32 = 0x280;
    pub const ISACTIVER: u32 = 0x300;
    pub const ICACTIVER: u32 = 0x380;
    pub const IPRIORITYR: u32 = 0x400;
    pub const ITARGETSR: u32 = 0x800;
    pub const ICFGR: u32 = 0xc00;
    pub const SGIR: u32 = 0xf00;
    pub const CPENDSGIR: u32 = 0xf10;
    pub const SPENDSGIR: u32 = 0xf20;
    pub const ICPIDR2: u32 = 0xfe8;
}

#[derive(Debug, Clone, Copy, Default)]
struct Irq {
    enabled: bool,
    /// Pending as a latch: an edge, `GICD_ISPENDR`, or a level handed over
    /// that the guest has not taken yet.
    latch: bool,
    /// The input line (`KVM_IRQ_LINE`, the timer).
    level: bool,
    active: bool,
    /// Edge-triggered (`GICD_ICFGR`); level otherwise.
    edge: bool,
    group1: bool,
    priority: u8,
    /// `GICD_ITARGETSR` (SPIs).
    targets: u8,
}

impl Irq {
    fn pending(&self) -> bool {
        self.latch || (!self.edge && self.level)
    }
}

/// What one list register was filled with, for [`Dist::sync`].
#[derive(Debug, Clone, Copy)]
struct InLr {
    intid: u32,
    /// The sending CPU of an SGI.
    src: u8,
    /// It went in pending from the latch (or an SGI source): put back if the
    /// guest did not take it.
    latched: bool,
}

/// One VM's GICv2 distributor.
pub struct Dist {
    nr_irqs: u32,
    nr_cpus: usize,
    ctlr: u32,
    private: Vec<[Irq; NR_PRIVATE as usize]>,
    spi: Vec<Irq>,
    /// Pending SGIs of each target CPU: a bit per sending CPU.
    sgi_src: Vec<[u8; 16]>,
    /// The sender of each SGI a CPU has active.
    sgi_active_src: Vec<[u8; 16]>,
    in_lr: Vec<Vec<InLr>>,
}

/// Every CPU, as a kick mask.
pub const ALL: u64 = u64::MAX;

impl Dist {
    /// `nr_irqs` interrupt ids (a multiple of 32, 64 to 1024) for `nr_cpus`
    /// CPUs (1 to 8), in their reset state: SGIs enabled and
    /// edge-triggered, everything else off and level-triggered.
    pub fn new(nr_irqs: u32, nr_cpus: usize) -> Self {
        let nr_cpus = nr_cpus.clamp(1, MAX_CPUS);
        let mut private = [Irq::default(); NR_PRIVATE as usize];
        for irq in private.iter_mut().take(16) {
            irq.enabled = true;
            irq.edge = true;
        }
        Dist {
            nr_irqs,
            nr_cpus,
            ctlr: 0,
            private: alloc::vec![private; nr_cpus],
            spi: alloc::vec![Irq::default(); (nr_irqs - NR_PRIVATE) as usize],
            sgi_src: alloc::vec![[0; 16]; nr_cpus],
            sgi_active_src: alloc::vec![[0; 16]; nr_cpus],
            in_lr: alloc::vec![Vec::new(); nr_cpus],
        }
    }

    pub fn nr_irqs(&self) -> u32 {
        self.nr_irqs
    }

    pub fn nr_cpus(&self) -> usize {
        self.nr_cpus
    }

    fn irq(&self, cpu: usize, intid: u32) -> Option<&Irq> {
        if intid < NR_PRIVATE {
            self.private.get(cpu)?.get(intid as usize)
        } else {
            self.spi.get((intid - NR_PRIVATE) as usize)
        }
    }

    fn irq_mut(&mut self, cpu: usize, intid: u32) -> Option<&mut Irq> {
        if intid < NR_PRIVATE {
            self.private.get_mut(cpu)?.get_mut(intid as usize)
        } else {
            self.spi.get_mut((intid - NR_PRIVATE) as usize)
        }
    }

    /// The CPU an SPI goes to: the lowest one of its targets (Linux's
    /// `vgic_target_oracle` for GICv2).
    fn spi_target(&self, irq: &Irq) -> Option<usize> {
        let t = irq.targets & ((1u16 << self.nr_cpus) - 1) as u8;
        (t != 0).then(|| t.trailing_zeros() as usize)
    }

    /// The input line of `intid` (of `cpu` for a PPI) goes to `level`.
    /// Returns the CPUs to kick.
    pub fn set_line(&mut self, cpu: usize, intid: u32, level: bool) -> u64 {
        if intid < 16 || intid >= self.nr_irqs || cpu >= self.nr_cpus {
            return 0;
        }
        let Some(irq) = self.irq_mut(cpu, intid) else {
            return 0;
        };
        let rising = level && !irq.level;
        irq.level = level;
        if irq.edge && rising {
            irq.latch = true;
        }
        let irq = *irq;
        if !rising && !(level && !irq.edge) {
            return 0;
        }
        let to = if intid < NR_PRIVATE {
            Some(cpu)
        } else {
            self.spi_target(&irq)
        };
        to.map_or(0, |c| 1 << c)
    }

    /// Whether `cpu` has something it would take now with priority mask
    /// `pmr` (`GICC_PMR`): what ends its WFI.
    pub fn deliverable(&self, cpu: usize, pmr: u8) -> bool {
        if self.ctlr & 1 == 0 || cpu >= self.nr_cpus {
            return false;
        }
        let ok = |irq: &Irq| irq.enabled && !irq.active && irq.priority < pmr;
        let private = &self.private[cpu];
        (0..16).any(|i| self.sgi_src[cpu][i] != 0 && ok(&private[i]))
            || private[16..].iter().any(|i| i.pending() && ok(i))
            || self
                .spi
                .iter()
                .any(|i| i.pending() && ok(i) && self.spi_target(i) == Some(cpu))
    }

    /// Fill `lrs` (as many as there are list registers) for a trip of
    /// `cpu`. Returns whether more was pending than fit (the caller asks for
    /// a maintenance interrupt to come back for the rest).
    pub fn fill(&mut self, cpu: usize, lrs: &mut [u32]) -> bool {
        lrs.iter_mut().for_each(|l| *l = 0);
        if cpu >= self.nr_cpus {
            return false;
        }
        self.in_lr[cpu].clear();
        let on = self.ctlr & 1 != 0;
        // (active first, priority, intid), the list register, what it was.
        let mut cand: Vec<((bool, u8, u32), u32, InLr)> = Vec::new();
        let word = |intid: u32, src: u8, irq: &Irq, pending: bool, active: bool| {
            let mut v = intid | ((src as u32 & 7) << lr::CPUID_SHIFT);
            v |= ((irq.priority >> 3) as u32) << lr::PRIORITY_SHIFT;
            if pending {
                v |= lr::PENDING;
                // A level interrupt the guest ends while its line is still
                // up must be seen again: ask to hear of the end.
                if !irq.edge {
                    v |= lr::EOI;
                }
            }
            if active {
                v |= lr::ACTIVE;
            }
            if irq.group1 {
                v |= lr::GROUP1;
            }
            v
        };
        for sgi in 0..16u32 {
            let irq = self.private[cpu][sgi as usize];
            let mut sources = self.sgi_src[cpu][sgi as usize];
            if irq.active {
                let src = self.sgi_active_src[cpu][sgi as usize];
                let pend = sources & (1 << src) != 0 && irq.enabled && on;
                if pend {
                    sources &= !(1 << src);
                }
                let rec = InLr {
                    intid: sgi,
                    src,
                    latched: pend,
                };
                cand.push((
                    (false, irq.priority, sgi),
                    word(sgi, src, &irq, pend, true),
                    rec,
                ));
            }
            if irq.enabled && on {
                while sources != 0 {
                    let src = sources.trailing_zeros() as u8;
                    sources &= sources - 1;
                    let rec = InLr {
                        intid: sgi,
                        src,
                        latched: true,
                    };
                    cand.push((
                        (true, irq.priority, sgi),
                        word(sgi, src, &irq, true, false),
                        rec,
                    ));
                }
            }
        }
        let mut push = |intid: u32, irq: &Irq| {
            let pend = irq.pending() && irq.enabled && on;
            if !(irq.active || pend) {
                return;
            }
            let rec = InLr {
                intid,
                src: 0,
                latched: pend && irq.latch,
            };
            cand.push((
                (!irq.active, irq.priority, intid),
                word(intid, 0, irq, pend, irq.active),
                rec,
            ));
        };
        for intid in 16..NR_PRIVATE {
            push(intid, &self.private[cpu][intid as usize]);
        }
        for (i, irq) in self.spi.iter().enumerate() {
            if self.spi_target(irq) == Some(cpu) {
                push(NR_PRIVATE + i as u32, irq);
            }
        }
        cand.sort_by_key(|c| c.0);
        let overflow = cand.len() > lrs.len();
        for (slot, (_, v, rec)) in lrs.iter_mut().zip(cand) {
            *slot = v;
            // Handed over: the list register holds the pending state now.
            if rec.intid < 16 {
                if v & lr::PENDING != 0 {
                    self.sgi_src[cpu][rec.intid as usize] &= !(1 << rec.src);
                }
            } else if rec.latched {
                if let Some(irq) = self.irq_mut(cpu, rec.intid) {
                    irq.latch = false;
                }
            }
            self.in_lr[cpu].push(rec);
        }
        overflow
    }

    /// Take back the list registers of `cpu` after its trip: what is still
    /// pending there goes back to the distributor, and what the guest has
    /// active stays active.
    pub fn sync(&mut self, cpu: usize, lrs: &[u32]) {
        if cpu >= self.nr_cpus {
            return;
        }
        let recs = core::mem::take(&mut self.in_lr[cpu]);
        for rec in &recs {
            if let Some(irq) = self.irq_mut(cpu, rec.intid) {
                irq.active = false;
            }
        }
        for (rec, &v) in recs.iter().zip(lrs) {
            let (pending, active) = (v & lr::PENDING != 0, v & lr::ACTIVE != 0);
            if rec.intid < 16 {
                let i = rec.intid as usize;
                if pending {
                    self.sgi_src[cpu][i] |= 1 << rec.src;
                }
                if active {
                    self.private[cpu][i].active = true;
                    self.sgi_active_src[cpu][i] = rec.src;
                }
                continue;
            }
            if let Some(irq) = self.irq_mut(cpu, rec.intid) {
                if pending && rec.latched {
                    irq.latch = true;
                }
                if active {
                    irq.active = true;
                }
            }
        }
    }

    /// A guest (or user space, with `cpu` the CPU it names) reads `len`
    /// bytes (1, 2 or 4) at offset `off` of the distributor.
    pub fn read(&self, cpu: usize, off: u32, len: u32) -> u32 {
        let word = self.read_word(cpu.min(self.nr_cpus - 1), off & !3);
        let shift = (off & 3) * 8;
        let mask = if len >= 4 {
            u32::MAX
        } else {
            (1 << (len * 8)) - 1
        };
        (word >> shift) & mask
    }

    fn read_word(&self, cpu: usize, off: u32) -> u32 {
        let bits = |base: u32, f: &dyn Fn(u32, &Irq) -> bool| {
            let first = (off - base) * 8;
            (0..32).fold(0u32, |acc, i| {
                let intid = first + i;
                match self.irq(cpu, intid) {
                    Some(irq) if intid < self.nr_irqs && f(intid, irq) => acc | 1 << i,
                    _ => acc,
                }
            })
        };
        let bytes = |base: u32, f: &dyn Fn(u32, &Irq) -> u8| {
            let first = off - base;
            (0..4).fold(0u32, |acc, i| {
                let intid = first + i;
                match self.irq(cpu, intid) {
                    Some(irq) if intid < self.nr_irqs => acc | (f(intid, irq) as u32) << (8 * i),
                    _ => acc,
                }
            })
        };
        let n = self.nr_irqs / 8;
        match off {
            reg::CTLR => self.ctlr,
            reg::TYPER => (self.nr_irqs / 32 - 1) | ((self.nr_cpus as u32 - 1) << 5),
            reg::IIDR => IIDR,
            o if (reg::IGROUPR..reg::IGROUPR + n).contains(&o) => {
                bits(reg::IGROUPR, &|_, i| i.group1)
            }
            o if (reg::ISENABLER..reg::ISENABLER + n).contains(&o) => {
                bits(reg::ISENABLER, &|_, i| i.enabled)
            }
            o if (reg::ICENABLER..reg::ICENABLER + n).contains(&o) => {
                bits(reg::ICENABLER, &|_, i| i.enabled)
            }
            o if (reg::ISPENDR..reg::ISPENDR + n).contains(&o) => {
                bits(reg::ISPENDR, &|id, i| self.pending_now(cpu, id, i))
            }
            o if (reg::ICPENDR..reg::ICPENDR + n).contains(&o) => {
                bits(reg::ICPENDR, &|id, i| self.pending_now(cpu, id, i))
            }
            o if (reg::ISACTIVER..reg::ISACTIVER + n).contains(&o) => {
                bits(reg::ISACTIVER, &|_, i| i.active)
            }
            o if (reg::ICACTIVER..reg::ICACTIVER + n).contains(&o) => {
                bits(reg::ICACTIVER, &|_, i| i.active)
            }
            o if (reg::IPRIORITYR..reg::IPRIORITYR + self.nr_irqs).contains(&o) => {
                bytes(reg::IPRIORITYR, &|_, i| i.priority)
            }
            o if (reg::ITARGETSR..reg::ITARGETSR + self.nr_irqs).contains(&o) => {
                bytes(reg::ITARGETSR, &|id, i| {
                    if id < NR_PRIVATE {
                        1 << cpu
                    } else {
                        i.targets
                    }
                })
            }
            o if (reg::ICFGR..reg::ICFGR + self.nr_irqs / 4).contains(&o) => {
                let first = (o - reg::ICFGR) * 4;
                (0..16).fold(0u32, |acc, i| match self.irq(cpu, first + i) {
                    Some(irq) if irq.edge && first + i < self.nr_irqs => acc | 2 << (2 * i),
                    _ => acc,
                })
            }
            o if (reg::CPENDSGIR..reg::CPENDSGIR + 16).contains(&o)
                || (reg::SPENDSGIR..reg::SPENDSGIR + 16).contains(&o) =>
            {
                let first = (o & 0xf) as usize;
                (0..4).fold(0u32, |acc, i| {
                    acc | (self.sgi_src[cpu][first + i] as u32) << (8 * i)
                })
            }
            reg::ICPIDR2 => 0x2 << 4,
            _ => 0,
        }
    }

    fn pending_now(&self, cpu: usize, intid: u32, irq: &Irq) -> bool {
        if intid < 16 {
            self.sgi_src[cpu][intid as usize] != 0
        } else {
            irq.pending()
        }
    }

    /// A write of `len` bytes (1, 2 or 4) of `val` at offset `off`, from
    /// CPU `cpu`. Returns the CPUs to kick.
    pub fn write(&mut self, cpu: usize, off: u32, len: u32, val: u32) -> u64 {
        let cpu = cpu.min(self.nr_cpus - 1);
        let shift = (off & 3) * 8;
        let mask = if len >= 4 {
            u32::MAX
        } else {
            ((1 << (len * 8)) - 1) << shift
        };
        let val = (val << shift) & mask;
        let off = off & !3;
        let n = self.nr_irqs / 8;
        let mut each_bit = |base: u32, f: &mut dyn FnMut(&mut Irq, u32, bool)| {
            let first = (off - base) * 8;
            for i in 0..32 {
                if mask & (1 << i) == 0 || first + i >= self.nr_irqs {
                    continue;
                }
                if let Some(irq) = self.irq_mut(cpu, first + i) {
                    f(irq, first + i, val & (1 << i) != 0);
                }
            }
        };
        match off {
            reg::CTLR => {
                self.ctlr = val & 1;
                ALL
            }
            o if (reg::IGROUPR..reg::IGROUPR + n).contains(&o) => {
                each_bit(reg::IGROUPR, &mut |irq, _, b| irq.group1 = b);
                ALL
            }
            o if (reg::ISENABLER..reg::ISENABLER + n).contains(&o) => {
                each_bit(reg::ISENABLER, &mut |irq, _, b| irq.enabled |= b);
                ALL
            }
            o if (reg::ICENABLER..reg::ICENABLER + n).contains(&o) => {
                each_bit(reg::ICENABLER, &mut |irq, id, b| {
                    // SGIs cannot be turned off (Linux: RAO/WI on GICv2).
                    if b && id >= 16 {
                        irq.enabled = false;
                    }
                });
                0
            }
            o if (reg::ISPENDR..reg::ISPENDR + n).contains(&o) => {
                each_bit(reg::ISPENDR, &mut |irq, id, b| {
                    if b && id >= 16 {
                        irq.latch = true;
                    }
                });
                ALL
            }
            o if (reg::ICPENDR..reg::ICPENDR + n).contains(&o) => {
                each_bit(reg::ICPENDR, &mut |irq, id, b| {
                    if b && id >= 16 {
                        irq.latch = false;
                    }
                });
                0
            }
            o if (reg::ISACTIVER..reg::ISACTIVER + n).contains(&o) => {
                each_bit(reg::ISACTIVER, &mut |irq, _, b| irq.active |= b);
                ALL
            }
            o if (reg::ICACTIVER..reg::ICACTIVER + n).contains(&o) => {
                each_bit(reg::ICACTIVER, &mut |irq, _, b| {
                    if b {
                        irq.active = false;
                    }
                });
                ALL
            }
            o if (reg::IPRIORITYR..reg::IPRIORITYR + self.nr_irqs).contains(&o) => {
                for i in 0..4 {
                    if mask & (0xff << (8 * i)) != 0 {
                        if let Some(irq) = self.irq_mut(cpu, o - reg::IPRIORITYR + i) {
                            irq.priority = (val >> (8 * i)) as u8 & PRIORITY_MASK;
                        }
                    }
                }
                ALL
            }
            o if (reg::ITARGETSR + NR_PRIVATE..reg::ITARGETSR + self.nr_irqs).contains(&o) => {
                for i in 0..4 {
                    if mask & (0xff << (8 * i)) != 0 {
                        if let Some(irq) = self.irq_mut(cpu, o - reg::ITARGETSR + i) {
                            irq.targets = (val >> (8 * i)) as u8;
                        }
                    }
                }
                ALL
            }
            o if (reg::ICFGR + NR_PRIVATE / 4..reg::ICFGR + self.nr_irqs / 4).contains(&o) => {
                let first = (o - reg::ICFGR) * 4;
                for i in 0..16 {
                    if mask & (3 << (2 * i)) != 0 {
                        if let Some(irq) = self.irq_mut(cpu, first + i) {
                            irq.edge = val & (2 << (2 * i)) != 0;
                        }
                    }
                }
                0
            }
            reg::SGIR => self.sgir(cpu, val),
            o if (reg::CPENDSGIR..reg::CPENDSGIR + 16).contains(&o) => {
                let first = (o & 0xf) as usize;
                for i in 0..4 {
                    self.sgi_src[cpu][first + i] &= !((val >> (8 * i)) as u8);
                }
                0
            }
            o if (reg::SPENDSGIR..reg::SPENDSGIR + 16).contains(&o) => {
                let first = (o & 0xf) as usize;
                for i in 0..4 {
                    self.sgi_src[cpu][first + i] |= (val >> (8 * i)) as u8;
                }
                1 << cpu
            }
            _ => 0,
        }
    }

    /// `GICD_SGIR` from `cpu`: SGI `val[3:0]` to the CPUs the filter
    /// (`val[25:24]`) and the target list (`val[23:16]`) name.
    fn sgir(&mut self, cpu: usize, val: u32) -> u64 {
        let all = ((1u16 << self.nr_cpus) - 1) as u8;
        let targets = match (val >> 24) & 3 {
            0 => (val >> 16) as u8 & all,
            1 => all & !(1 << cpu),
            2 => 1 << cpu,
            _ => 0,
        };
        let sgi = (val & 0xf) as usize;
        for t in 0..self.nr_cpus {
            if targets & (1 << t) != 0 {
                self.sgi_src[t][sgi] |= 1 << cpu;
            }
        }
        targets as u64
    }
}

/// `GICC_CTLR`, `GICC_PMR`, `GICC_BPR` and `GICC_ABPR` of a vCPU (the
/// `KVM_DEV_ARM_VGIC_GRP_CPU_REGS` attribute at those offsets) from
/// `GICH_VMCR`, as Linux's `vgic_v2_get_vmcr`.
pub fn cpu_reg_from_vmcr(vmcr: u32, off: u32) -> Option<u32> {
    Some(match off {
        0x00 => (vmcr & 0x1f) | (vmcr & (1 << 9)),
        0x04 => (vmcr >> 27) << 3,
        0x08 => (vmcr >> 21) & 7,
        0x1c => (vmcr >> 18) & 7,
        _ => return None,
    })
}

/// The other way: `vmcr` with the register at `off` set to `val`.
pub fn vmcr_with_cpu_reg(vmcr: u32, off: u32, val: u32) -> Option<u32> {
    Some(match off {
        0x00 => (vmcr & !(0x1f | 1 << 9)) | (val & 0x1f) | (val & (1 << 9)),
        0x04 => (vmcr & !(0x1f << 27)) | ((val >> 3) & 0x1f) << 27,
        0x08 => (vmcr & !(7 << 21)) | (val & 7) << 21,
        0x1c => (vmcr & !(7 << 18)) | (val & 7) << 18,
        _ => return None,
    })
}

/// The guest's priority mask (`GICC_PMR`) from `GICH_VMCR`.
pub fn pmr_of_vmcr(vmcr: u32) -> u8 {
    ((vmcr >> 27) << 3) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn up(d: &mut Dist) {
        d.write(0, reg::CTLR, 4, 1);
    }

    #[test]
    fn typer_and_iidr_say_what_qemu_checks() {
        let d = Dist::new(288, 2);
        assert_eq!(d.read(0, reg::TYPER, 4), 8 | 1 << 5);
        assert_eq!(d.read(0, reg::IIDR, 4), IIDR);
    }

    #[test]
    fn a_level_spi_goes_to_its_target_and_comes_back_while_its_line_is_up() {
        let mut d = Dist::new(64, 2);
        up(&mut d);
        d.write(0, reg::ISENABLER + 4, 4, 1 << 1); // SPI 33
        d.write(0, reg::ITARGETSR + 33, 1, 2); // CPU 1
        d.write(0, reg::IPRIORITYR + 33, 1, 0xa7);
        assert_eq!(d.set_line(0, 33, true), 2, "kicks CPU 1");
        let mut lrs = [0u32; 4];
        assert!(!d.fill(0, &mut lrs));
        assert_eq!(lrs[0], 0, "not CPU 0's");
        assert!(!d.fill(1, &mut lrs));
        assert_eq!(
            lrs[0],
            33 | lr::PENDING | lr::EOI | (0xa0 >> 3) << lr::PRIORITY_SHIFT
        );
        // The guest acknowledges it: active in the list register.
        lrs[0] = (lrs[0] & !lr::PENDING) | lr::ACTIVE;
        d.sync(1, &lrs);
        assert_eq!(d.read(0, reg::ISACTIVER + 4, 4), 1 << 1);
        d.fill(1, &mut lrs);
        assert_eq!(
            lrs[0] & (lr::PENDING | lr::ACTIVE),
            lr::PENDING | lr::ACTIVE
        );
        // Ended, line still up: pending again on the next trip.
        lrs[0] = 0;
        d.sync(1, &lrs);
        d.fill(1, &mut lrs);
        assert_eq!(lrs[0] & (lr::PENDING | lr::ACTIVE), lr::PENDING);
        // Line down before the guest took it: nothing next time.
        d.sync(1, &lrs);
        d.set_line(0, 33, false);
        d.fill(1, &mut lrs);
        assert_eq!(lrs[0], 0);
    }

    #[test]
    fn an_edge_not_taken_is_put_back_and_one_taken_is_gone() {
        let mut d = Dist::new(64, 1);
        up(&mut d);
        d.write(0, reg::ISENABLER + 4, 4, 1 << 8); // SPI 40
        d.write(0, reg::ITARGETSR + 40, 1, 1);
        d.write(0, reg::ICFGR + 40 / 16 * 4, 4, 2 << (2 * (40 % 16)));
        d.set_line(0, 40, true);
        d.set_line(0, 40, false);
        let mut lrs = [0u32; 4];
        d.fill(0, &mut lrs);
        assert_eq!(lrs[0] & 0x3ff, 40);
        assert_eq!(lrs[0] & lr::EOI, 0, "an edge needs no end notice");
        assert_eq!(d.read(0, reg::ISPENDR + 4, 4), 0, "handed over");
        d.sync(0, &lrs);
        assert_eq!(d.read(0, reg::ISPENDR + 4, 4), 1 << 8, "back: not taken");
        d.fill(0, &mut lrs);
        lrs[0] = 0;
        d.sync(0, &lrs);
        assert_eq!(d.read(0, reg::ISPENDR + 4, 4), 0);
    }

    #[test]
    fn sgis_carry_their_sender_and_the_filter_picks_the_targets() {
        let mut d = Dist::new(64, 3);
        up(&mut d);
        assert_eq!(d.write(1, reg::SGIR, 4, 1 << 24 | 5), 0b101, "all but me");
        let mut lrs = [0u32; 4];
        d.fill(2, &mut lrs);
        assert_eq!(lrs[0] & 0x3ff, 5);
        assert_eq!((lrs[0] >> lr::CPUID_SHIFT) & 7, 1);
        d.fill(1, &mut lrs);
        assert_eq!(lrs[0], 0);
        assert_eq!(d.write(0, reg::SGIR, 4, 2 << 24 | 3), 1, "me only");
        assert_eq!(d.write(0, reg::SGIR, 4, 0b110 << 16 | 3), 0b110);
    }

    #[test]
    fn more_pending_than_list_registers_overflows_best_priority_first() {
        let mut d = Dist::new(64, 1);
        up(&mut d);
        d.write(0, reg::ISENABLER + 4, 4, 0xff);
        for (i, p) in [0x80u32, 0x10, 0x40].iter().enumerate() {
            d.write(0, reg::ITARGETSR + 32 + i as u32, 1, 1);
            d.write(0, reg::IPRIORITYR + 32 + i as u32, 1, *p);
            d.set_line(0, 32 + i as u32, true);
        }
        let mut lrs = [0u32; 2];
        assert!(d.fill(0, &mut lrs));
        assert_eq!((lrs[0] & 0x3ff, lrs[1] & 0x3ff), (33, 34));
    }

    #[test]
    fn wfi_ends_only_on_something_enabled_and_unmasked() {
        let mut d = Dist::new(64, 1);
        d.set_line(0, 27, true);
        assert!(!d.deliverable(0, 0xff), "distributor off");
        up(&mut d);
        assert!(!d.deliverable(0, 0xff), "PPI 27 not enabled");
        d.write(0, reg::ISENABLER, 4, 1 << 27);
        assert!(d.deliverable(0, 0xff));
        assert!(!d.deliverable(0, 0), "masked by GICC_PMR");
    }

    #[test]
    fn priorities_keep_five_bits_and_private_targets_read_as_the_cpu() {
        let mut d = Dist::new(64, 2);
        d.write(1, reg::IPRIORITYR + 32, 4, 0xffff_ffff);
        assert_eq!(d.read(1, reg::IPRIORITYR + 32, 4), 0xf8f8_f8f8);
        assert_eq!(d.read(1, reg::ITARGETSR, 4), 0x0202_0202);
        assert_eq!(d.read(1, reg::ITARGETSR + 1, 1), 2);
    }

    #[test]
    fn vmcr_round_trips_the_cpu_interface_registers() {
        let mut v = 0;
        v = vmcr_with_cpu_reg(v, 0x00, 1).unwrap();
        v = vmcr_with_cpu_reg(v, 0x04, 0xf0).unwrap();
        v = vmcr_with_cpu_reg(v, 0x08, 2).unwrap();
        v = vmcr_with_cpu_reg(v, 0x1c, 3).unwrap();
        assert_eq!(cpu_reg_from_vmcr(v, 0x00), Some(1));
        assert_eq!(cpu_reg_from_vmcr(v, 0x04), Some(0xf0));
        assert_eq!(cpu_reg_from_vmcr(v, 0x08), Some(2));
        assert_eq!(cpu_reg_from_vmcr(v, 0x1c), Some(3));
        assert_eq!(pmr_of_vmcr(v), 0xf0);
    }
}
