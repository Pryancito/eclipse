//! A virtual CPU on aarch64, for `/dev/kvm`: the state of one guest CPU
//! and the trips into it through the EL2 world switch ([`super::virt`]).
//!
//! What the guest does that the kernel answers itself stays here: the ID
//! registers (trapped with HCR_EL2.TID3 and shown with what the kernel
//! cannot run for a guest hidden: SVE, SME, pointer authentication, the
//! PMU, MTE, nested virtualization...), the debug and PMU registers and the
//! physical timer (read as zero, writes ignored), WFE, and set/way cache
//! maintenance. What the caller must answer comes back as an [`Exit`]:
//! stage-2 faults (memory or MMIO), HVC/SMC (PSCI), WFI and host
//! interrupts.
//!
//! The registers are reached through Linux's `KVM_GET_ONE_REG` ids
//! ([`Vcpu::get_one_reg`]), the arm64 KVM ABI.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

pub use super::vgic;
use super::virt::{self, sys, Ctx, CtxFrame, FpState};
use crate::common::stage2::GuestTlb;
use crate::{MMUFlags, PhysAddr};

/// Why [`Vcpu::run`] came back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// A stage-2 fault: memory to map, or MMIO when nothing is mapped there
    /// (then [`Vcpu::mmio`] says what the access was). PC still points at
    /// the instruction.
    Fault { gpa: u64, access: MMUFlags },
    /// HVC (or a trapped SMC) with this immediate: an SMCCC call (PSCI) in
    /// x0..x7. PC is already past it.
    Hypercall { imm: u16, smc: bool },
    /// WFI. PC is already past it.
    Wfi,
    /// A host interrupt arrived (and has been taken).
    Interrupt,
    /// Something the kernel does not handle: ESR_EL2 and the guest PC
    /// (`code` = [`UNHANDLED_SERROR`] for an SError).
    Unhandled { code: u64, info: u64 },
}

/// [`Exit::Unhandled`] code of an SError taken while the guest ran.
pub const UNHANDLED_SERROR: u64 = u64::MAX;

/// Why a [`Vcpu`] could not be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VcpuError {
    /// No EL2 here, or `kvm=off`.
    Unsupported,
    NoMemory,
}

/// An MMIO access the guest made, decoded from the syndrome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mmio {
    pub gpa: u64,
    pub len: u8,
    pub write: bool,
    /// The data of a write.
    pub data: u64,
}

/// The register a read lands in, kept until user space supplies the data.
#[derive(Debug, Clone, Copy)]
struct PendingRead {
    rt: u8,
    len: u8,
    sign: bool,
    sf: bool,
}

/// ESR_EL2 exception classes.
const EC_UNKNOWN: u64 = 0x00;
const EC_WFX: u64 = 0x01;
const EC_HVC64: u64 = 0x16;
const EC_SMC64: u64 = 0x17;
const EC_SYS64: u64 = 0x18;
const EC_IABT_LOW: u64 = 0x20;
const EC_DABT_LOW: u64 = 0x24;

/// One guest CPU. Use it from one thread at a time.
pub struct Vcpu {
    frame: CtxFrame,
    /// What the kernel answers for trapped system registers that are not
    /// ID registers: the last value written (read as zero before).
    emul: BTreeMap<u32, u64>,
    /// The virtual IRQ and FIQ lines (`KVM_IRQ_LINE`, type CPU).
    irq: bool,
    fiq: bool,
    /// See `x86_64::vcpu::Vcpu::set_kick`.
    kick: Option<Arc<AtomicBool>>,
    /// The last exit was an MMIO read: where its data goes.
    pending: Option<PendingRead>,
    /// The guest's 32-bit SPSRs (abt, und, irq, fiq): kept for user space.
    spsr32: [u64; 4],
    /// Which vCPU this is to [`GuestTlb::enter`]: a CPU that ran another
    /// one of the guest last flushes first.
    tag: u64,
    /// The virtual CPU interface, once the guest has an in-kernel GIC
    /// ([`Vcpu::enable_vgic`]): swapped into GICH around every trip.
    vgic: Option<alloc::boxed::Box<vgic::VgicCpu>>,
}

/// A system register's encoding in `KVM_REG_ARM64_SYSREG` form:
/// op0 << 14 | op1 << 11 | CRn << 7 | CRm << 3 | op2.
pub const fn sysreg(op0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    (op0 << 14) | (op1 << 11) | (crn << 7) | (crm << 3) | op2
}

/// The swapped system registers of [`sys`] and their encodings.
const SWAPPED: [(u32, usize); 19] = [
    (sysreg(3, 0, 1, 0, 0), sys::SCTLR),
    (sysreg(3, 0, 2, 0, 0), sys::TTBR0),
    (sysreg(3, 0, 2, 0, 1), sys::TTBR1),
    (sysreg(3, 0, 2, 0, 2), sys::TCR),
    (sysreg(3, 0, 10, 2, 0), sys::MAIR),
    (sysreg(3, 0, 10, 3, 0), sys::AMAIR),
    (sysreg(3, 0, 12, 0, 0), sys::VBAR),
    (sysreg(3, 0, 13, 0, 1), sys::CONTEXTIDR),
    (sysreg(3, 0, 1, 0, 2), sys::CPACR),
    (sysreg(3, 0, 5, 2, 0), sys::ESR),
    (sysreg(3, 0, 6, 0, 0), sys::FAR),
    (sysreg(3, 0, 5, 1, 0), sys::AFSR0),
    (sysreg(3, 0, 5, 1, 1), sys::AFSR1),
    (sysreg(3, 0, 7, 4, 0), sys::PAR),
    (sysreg(3, 3, 13, 0, 2), sys::TPIDR_EL0),
    (sysreg(3, 3, 13, 0, 3), sys::TPIDRRO_EL0),
    (sysreg(3, 0, 13, 0, 4), sys::TPIDR_EL1),
    (sysreg(3, 0, 14, 1, 0), sys::CNTKCTL),
    (sysreg(3, 2, 0, 0, 0), sys::CSSELR),
];

/// MPIDR_EL1, read only (from the vCPU id).
pub const REG_MPIDR: u32 = sysreg(3, 0, 0, 0, 5);
/// MIDR_EL1, read only.
pub const REG_MIDR: u32 = sysreg(3, 0, 0, 0, 0);
/// ACTLR_EL1 (trapped, kept).
const REG_ACTLR: u32 = sysreg(3, 0, 1, 0, 1);
/// MDSCR_EL1 (trapped with the debug registers, kept).
const REG_MDSCR: u32 = sysreg(2, 0, 0, 2, 2);
/// OSLSR_EL1: the OS lock is implemented (OSLM = 0b10) and unlocked.
const REG_OSLSR: u32 = sysreg(2, 0, 1, 1, 4);
/// KVM's names for the virtual timer's registers. CNT and CVAL are
/// swapped against the architectural encodings, in KVM's ABI itself.
pub const REG_TIMER_CTL: u32 = sysreg(3, 3, 14, 3, 1);
pub const REG_TIMER_CNT: u32 = sysreg(3, 3, 14, 3, 2);
pub const REG_TIMER_CVAL: u32 = sysreg(3, 3, 14, 0, 2);

/// `KVM_REG_ARM64` | size, and the coprocessor groups.
pub const REG_ARM64: u64 = 0x6000_0000_0000_0000;
pub const REG_SIZE_U32: u64 = 0x0020_0000_0000_0000;
pub const REG_SIZE_U64: u64 = 0x0030_0000_0000_0000;
pub const REG_SIZE_U128: u64 = 0x0040_0000_0000_0000;
pub const REG_SIZE_MASK: u64 = 0x00f0_0000_0000_0000;
pub const REG_CORE: u64 = 0x0010 << 16;
pub const REG_SYSREG: u64 = 0x0013 << 16;
pub const REG_FW: u64 = 0x0014 << 16;
const REG_GROUP_MASK: u64 = 0xffff << 16;

/// `KVM_REG_ARM_PSCI_VERSION`'s value: PSCI 1.0.
pub const PSCI_VERSION: u64 = 0x1_0000;

/// The `kvm_regs` core-register offsets (in 32-bit words).
mod core_off {
    pub const SP: u64 = 62;
    pub const PC: u64 = 64;
    pub const PSTATE: u64 = 66;
    pub const SP_EL1: u64 = 68;
    pub const ELR_EL1: u64 = 70;
    pub const SPSR: u64 = 72; // five of them, two words each
    pub const VREGS: u64 = 84; // 32 of them, four words each
    pub const FPSR: u64 = 212;
    pub const FPCR: u64 = 213;
}

impl Vcpu {
    /// A guest CPU for vCPU number `id`, in its reset state, on the stage-2
    /// table whose root is `root`.
    pub fn new(root: PhysAddr, id: u32) -> Result<Self, VcpuError> {
        if !virt::available() {
            return Err(VcpuError::Unsupported);
        }
        let mut c = Ctx::zeroed();
        c.hcr = virt::HCR_GUEST;
        c.vtcr = virt::vtcr();
        c.vttbr = (1u64 << 48) | root as u64; // VMID 1
        c.mdcr = virt::MDCR_GUEST;
        c.vpidr = virt::midr();
        c.vmpidr = mpidr_of(id);
        let frame = CtxFrame::new(c).ok_or(VcpuError::NoMemory)?;
        let mut v = Vcpu {
            frame,
            emul: BTreeMap::new(),
            irq: false,
            fiq: false,
            kick: None,
            pending: None,
            spsr32: [0; 4],
            tag: crate::common::stage2::vcpu_tag(),
            vgic: None,
        };
        v.reset();
        Ok(v)
    }

    fn ctx(&self) -> &Ctx {
        unsafe { &*self.frame.ctx() }
    }

    fn ctx_mut(&mut self) -> &mut Ctx {
        unsafe { &mut *self.frame.ctx() }
    }

    fn fp(&self) -> &FpState {
        unsafe { &*self.frame.fp() }
    }

    fn fp_mut(&mut self) -> &mut FpState {
        unsafe { &mut *self.frame.fp() }
    }

    /// `KVM_ARM_VCPU_INIT`: the architectural reset state (EL1h, every
    /// exception masked, MMU off, PC 0).
    pub fn reset(&mut self) {
        let c = self.ctx_mut();
        c.x = [0; 31];
        c.sp_el0 = 0;
        c.pc = 0;
        c.pstate = virt::PSTATE_RESET;
        c.sp_el1 = 0;
        c.elr_el1 = 0;
        c.spsr_el1 = 0;
        c.sys = [0; virt::SYS_REGS];
        c.sys[sys::SCTLR] = virt::SCTLR_RESET;
        *self.fp_mut() = FpState::default();
        self.emul.clear();
        self.emul.insert(REG_OSLSR, 0b1000);
        self.irq = false;
        self.fiq = false;
        self.pending = None;
        self.spsr32 = [0; 4];
    }

    /// General register `n` (31 is the zero register).
    pub fn x(&self, n: usize) -> u64 {
        if n < 31 {
            self.ctx().x[n]
        } else {
            0
        }
    }

    pub fn set_x(&mut self, n: usize, v: u64) {
        if n < 31 {
            self.ctx_mut().x[n] = v;
        }
    }

    pub fn pc(&self) -> u64 {
        self.ctx().pc
    }

    pub fn set_pc(&mut self, pc: u64) {
        self.ctx_mut().pc = pc;
    }

    pub fn mpidr(&self) -> u64 {
        self.ctx().vmpidr
    }

    /// Drive the guest's IRQ and FIQ inputs (HCR_EL2.VI / VF).
    pub fn set_lines(&mut self, irq: bool, fiq: bool) {
        self.irq = irq;
        self.fiq = fiq;
    }

    pub fn lines(&self) -> (bool, bool) {
        (self.irq, self.fiq)
    }

    /// Give this vCPU the virtual CPU interface of an in-kernel GIC (see
    /// [`vgic`]): from now on its interrupts come through the list
    /// registers, not the IRQ / FIQ lines. `false` without the GIC's
    /// virtualization extensions.
    pub fn enable_vgic(&mut self) -> bool {
        if !vgic::available() {
            return false;
        }
        if self.vgic.is_none() {
            self.vgic = Some(alloc::boxed::Box::default());
        }
        true
    }

    /// The virtual CPU interface, as the last trip left it.
    pub fn vgic(&self) -> Option<&vgic::VgicCpu> {
        self.vgic.as_deref()
    }

    /// The virtual CPU interface, to fill before the next trip.
    pub fn vgic_mut(&mut self) -> Option<&mut vgic::VgicCpu> {
        self.vgic.as_deref_mut()
    }

    /// The tag [`GuestTlb::kick_vcpu`] knows this vCPU by.
    pub fn tag(&self) -> u64 {
        self.tag
    }

    /// See `x86_64::vcpu::Vcpu::set_kick`.
    pub fn set_kick(&mut self, flag: Arc<AtomicBool>) {
        self.kick = Some(flag);
    }

    /// The virtual timer: (CNTV_CTL, CNTV_CVAL, CNTVOFF).
    pub fn vtimer(&self) -> (u64, u64, u64) {
        let c = self.ctx();
        (c.sys[sys::CNTV_CTL], c.sys[sys::CNTV_CVAL], c.cntvoff)
    }

    /// The virtual counter offset (CNTVOFF_EL2). Linux keeps it VM-wide:
    /// writing `KVM_REG_ARM_TIMER_CNT` on one vCPU moves every vCPU's.
    pub fn cntvoff(&self) -> u64 {
        self.ctx().cntvoff
    }

    /// Set the virtual counter offset (see [`Self::cntvoff`]).
    pub fn set_cntvoff(&mut self, off: u64) {
        self.ctx_mut().cntvoff = off;
    }

    /// Whether the virtual timer's output is high: enabled, not masked,
    /// and its compare value reached.
    pub fn vtimer_level(&self) -> bool {
        let (ctl, cval, off) = self.vtimer();
        ctl & 1 != 0 && ctl & 2 == 0 && counter().wrapping_sub(off) >= cval
    }

    /// Run the guest until something the caller must handle. Interrupts
    /// must be on; they are off only around the entry itself.
    pub fn run(&mut self, root: PhysAddr, tlb: &GuestTlb) -> Exit {
        self.pending = None;
        loop {
            let mut hcr = virt::HCR_GUEST;
            if self.irq {
                hcr |= virt::HCR_VI;
            }
            if self.fiq {
                hcr |= virt::HCR_VF;
            }
            self.ctx_mut().hcr = hcr;
            let was_on = crate::interrupt::intr_get();
            crate::interrupt::intr_off();
            let cpu = crate::cpu::cpu_id() as usize;
            let flush = tlb.enter(cpu, root, self.tag, true);
            let kicked = self.kick.as_ref().is_some_and(|k| k.load(Ordering::SeqCst));
            if kicked || crate::thread::turn_owed_here() {
                tlb.abort(cpu);
                if was_on {
                    crate::interrupt::intr_on();
                }
                return Exit::Interrupt;
            }
            // SAFETY: interrupts are off from here to the save.
            if let Some(g) = &self.vgic {
                unsafe { g.load() };
            }
            unsafe { self.frame.enter(flush) };
            if let Some(g) = &mut self.vgic {
                unsafe { g.save() };
            }
            tlb.exit(cpu);
            if was_on {
                crate::interrupt::intr_on();
            }
            // Interrupts are on again: a host interrupt that ended the trip
            // has been taken by now.
            let (kind, esr) = (self.ctx().kind, self.ctx().esr);
            match kind {
                0 => {}
                1 | 2 => return Exit::Interrupt,
                _ => {
                    return Exit::Unhandled {
                        code: UNHANDLED_SERROR,
                        info: self.pc(),
                    }
                }
            }
            match (esr >> 26) & 0x3f {
                EC_HVC64 => {
                    return Exit::Hypercall {
                        imm: esr as u16,
                        smc: false,
                    }
                }
                EC_SMC64 => {
                    // A trapped SMC comes back pointing at itself.
                    self.skip();
                    return Exit::Hypercall {
                        imm: esr as u16,
                        smc: true,
                    };
                }
                EC_WFX => {
                    self.skip();
                    // WFE (and WFET): nothing to wait for here.
                    if esr & 1 == 0 {
                        return Exit::Wfi;
                    }
                }
                EC_SYS64 => self.sysreg_trap(esr),
                EC_IABT_LOW | EC_DABT_LOW => {
                    let dfsc = esr & 0x3f;
                    // Translation, access-flag and permission faults at any
                    // level: memory the caller maps, or MMIO.
                    if !(0x04..=0x0f).contains(&dfsc) {
                        return Exit::Unhandled {
                            code: esr,
                            info: self.pc(),
                        };
                    }
                    let c = self.ctx();
                    let gpa = (((c.hpfar >> 4) & 0xff_ffff_ffff) << 12) | (c.far & 0xfff);
                    let access = if (esr >> 26) & 0x3f == EC_IABT_LOW {
                        MMUFlags::EXECUTE
                    } else if esr & (1 << 6) != 0 {
                        MMUFlags::READ | MMUFlags::WRITE
                    } else {
                        MMUFlags::READ
                    };
                    return Exit::Fault { gpa, access };
                }
                // SVE, SME, pointer authentication, anything else the guest
                // was not shown: an undefined instruction, as on hardware
                // without it.
                _ => self.inject_undef(),
            }
        }
    }

    /// Step past the instruction that trapped.
    fn skip(&mut self) {
        self.ctx_mut().pc += 4;
    }

    /// The MMIO access of the last [`Exit::Fault`], from its syndrome;
    /// `None` when the syndrome does not describe it (ISV clear: a load or
    /// store pair, a register writeback...), which the kernel does not
    /// emulate. A write is complete (PC past it); a read waits for
    /// [`Vcpu::complete_mmio_read`].
    pub fn mmio(&mut self) -> Option<Mmio> {
        let c = self.ctx();
        let esr = c.esr;
        if (esr >> 26) & 0x3f != EC_DABT_LOW || esr & (1 << 24) == 0 || esr & (1 << 7) != 0 {
            return None;
        }
        let gpa = (((c.hpfar >> 4) & 0xff_ffff_ffff) << 12) | (c.far & 0xfff);
        let len = 1u8 << ((esr >> 22) & 3);
        let rt = ((esr >> 16) & 0x1f) as u8;
        let write = esr & (1 << 6) != 0;
        if write {
            let mask = if len == 8 {
                u64::MAX
            } else {
                (1u64 << (len * 8)) - 1
            };
            let data = self.x(rt as usize) & mask;
            self.skip();
            Some(Mmio {
                gpa,
                len,
                write,
                data,
            })
        } else {
            self.pending = Some(PendingRead {
                rt,
                len,
                sign: esr & (1 << 21) != 0,
                sf: esr & (1 << 15) != 0,
            });
            Some(Mmio {
                gpa,
                len,
                write,
                data: 0,
            })
        }
    }

    /// The data of the MMIO read [`Vcpu::mmio`] returned: into its register,
    /// and PC past the instruction.
    pub fn complete_mmio_read(&mut self, value: u64) {
        let Some(p) = self.pending.take() else {
            return;
        };
        let bits = p.len as u32 * 8;
        let mut v = if bits == 64 {
            value
        } else {
            value & ((1u64 << bits) - 1)
        };
        if p.sign && bits < 64 {
            let shift = 64 - bits;
            v = (((v << shift) as i64) >> shift) as u64;
        }
        if !p.sf {
            v &= 0xffff_ffff;
        }
        self.set_x(p.rt as usize, v);
        self.skip();
    }

    /// A trapped MSR / MRS / SYS (EC 0x18).
    fn sysreg_trap(&mut self, esr: u64) {
        let iss = esr & 0x1ff_ffff;
        let read = iss & 1 != 0;
        let rt = ((iss >> 5) & 0x1f) as usize;
        let op0 = ((iss >> 20) & 3) as u32;
        let op2 = ((iss >> 17) & 7) as u32;
        let op1 = ((iss >> 14) & 7) as u32;
        let crn = ((iss >> 10) & 0xf) as u32;
        let crm = ((iss >> 1) & 0xf) as u32;
        let enc = sysreg(op0, op1, crn, crm, op2);
        if read {
            let v = if is_id_reg(enc) {
                id_reg(crm, op2)
            } else {
                self.emul.get(&enc).copied().unwrap_or(0)
            };
            self.set_x(rt, v);
        } else if op0 != 1 && !is_id_reg(enc) {
            // Writes are kept (MDSCR, OSLAR...) and do nothing else; the
            // set/way cache operations (op0 = 1) do nothing at all: the
            // guest's memory is kept coherent by the kernel.
            let v = self.x(rt);
            self.emul.insert(enc, v);
        }
        self.skip();
    }

    /// An undefined-instruction exception to the guest's EL1, at the
    /// instruction that trapped.
    fn inject_undef(&mut self) {
        let c = self.ctx_mut();
        let from_el0 = c.pstate & 0xf == 0;
        let offset = if from_el0 { 0x400 } else { 0x200 };
        c.sys[sys::ESR] = (EC_UNKNOWN << 26) | (1 << 25);
        c.elr_el1 = c.pc;
        c.spsr_el1 = c.pstate;
        c.pstate = virt::PSTATE_RESET;
        c.pc = c.sys[sys::VBAR] + offset;
    }

    /// `KVM_GET_ONE_REG`: the value of register `id`, as many bytes as its
    /// size says, or `None` for a register this vCPU does not have.
    pub fn get_one_reg(&self, id: u64) -> Option<Vec<u8>> {
        let size = reg_size(id)?;
        let v: u128 = match id & REG_GROUP_MASK {
            REG_CORE => self.get_core(id & 0xffff, size)?,
            REG_SYSREG => self.get_sysreg((id & 0xffff) as u32)? as u128,
            REG_FW if id & 0xffff == 0 => PSCI_VERSION as u128,
            _ => return None,
        };
        Some(v.to_le_bytes()[..size].to_vec())
    }

    /// `KVM_SET_ONE_REG`. `false` for a register this vCPU does not have,
    /// a wrong size, or a value a read-only register does not hold.
    pub fn set_one_reg(&mut self, id: u64, bytes: &[u8]) -> bool {
        let Some(size) = reg_size(id) else {
            return false;
        };
        if bytes.len() != size {
            return false;
        }
        let mut b = [0u8; 16];
        b[..size].copy_from_slice(bytes);
        let v = u128::from_le_bytes(b);
        match id & REG_GROUP_MASK {
            REG_CORE => self.set_core(id & 0xffff, size, v),
            REG_SYSREG => self.set_sysreg((id & 0xffff) as u32, v as u64),
            // The PSCI version is fixed.
            REG_FW if id & 0xffff == 0 => v as u64 == PSCI_VERSION,
            _ => false,
        }
    }

    fn get_core(&self, off: u64, size: usize) -> Option<u128> {
        let c = self.ctx();
        let v = match off {
            o if o < core_off::SP && o % 2 == 0 && size == 8 => c.x[(o / 2) as usize] as u128,
            core_off::SP if size == 8 => c.sp_el0 as u128,
            core_off::PC if size == 8 => c.pc as u128,
            core_off::PSTATE if size == 8 => c.pstate as u128,
            core_off::SP_EL1 if size == 8 => c.sp_el1 as u128,
            core_off::ELR_EL1 if size == 8 => c.elr_el1 as u128,
            core_off::SPSR if size == 8 => c.spsr_el1 as u128,
            o if (core_off::SPSR + 2..core_off::SPSR + 10).contains(&o)
                && o % 2 == 0
                && size == 8 =>
            {
                self.spsr32[((o - core_off::SPSR) / 2 - 1) as usize] as u128
            }
            o if (core_off::VREGS..core_off::FPSR).contains(&o) && o % 4 == 0 && size == 16 => {
                self.fp().v[((o - core_off::VREGS) / 4) as usize]
            }
            core_off::FPSR if size == 4 => self.fp().fpsr as u32 as u128,
            core_off::FPCR if size == 4 => self.fp().fpcr as u32 as u128,
            _ => return None,
        };
        Some(v)
    }

    fn set_core(&mut self, off: u64, size: usize, v: u128) -> bool {
        let w = v as u64;
        match off {
            o if o < core_off::SP && o % 2 == 0 && size == 8 => {
                self.ctx_mut().x[(o / 2) as usize] = w
            }
            core_off::SP if size == 8 => self.ctx_mut().sp_el0 = w,
            core_off::PC if size == 8 => self.ctx_mut().pc = w,
            core_off::PSTATE if size == 8 => {
                // AArch64 EL0t, EL1t or EL1h only: no AArch32 guest, no EL2.
                if !matches!(w & 0x1f, 0b00000 | 0b00100 | 0b00101) {
                    return false;
                }
                self.ctx_mut().pstate = w
            }
            core_off::SP_EL1 if size == 8 => self.ctx_mut().sp_el1 = w,
            core_off::ELR_EL1 if size == 8 => self.ctx_mut().elr_el1 = w,
            core_off::SPSR if size == 8 => self.ctx_mut().spsr_el1 = w,
            o if (core_off::SPSR + 2..core_off::SPSR + 10).contains(&o)
                && o % 2 == 0
                && size == 8 =>
            {
                self.spsr32[((o - core_off::SPSR) / 2 - 1) as usize] = w
            }
            o if (core_off::VREGS..core_off::FPSR).contains(&o) && o % 4 == 0 && size == 16 => {
                self.fp_mut().v[((o - core_off::VREGS) / 4) as usize] = v
            }
            core_off::FPSR if size == 4 => self.fp_mut().fpsr = w & 0xffff_ffff,
            core_off::FPCR if size == 4 => self.fp_mut().fpcr = w & 0xffff_ffff,
            _ => return false,
        }
        true
    }

    fn get_sysreg(&self, enc: u32) -> Option<u64> {
        if let Some(&(_, i)) = SWAPPED.iter().find(|(e, _)| *e == enc) {
            return Some(self.ctx().sys[i]);
        }
        Some(match enc {
            REG_MPIDR => self.ctx().vmpidr,
            REG_MIDR => self.ctx().vpidr,
            REG_TIMER_CTL => self.ctx().sys[sys::CNTV_CTL],
            REG_TIMER_CVAL => self.ctx().sys[sys::CNTV_CVAL],
            REG_TIMER_CNT => counter().wrapping_sub(self.ctx().cntvoff),
            e if is_id_reg(e) => id_reg((e >> 3) & 0xf, e & 7),
            REG_ACTLR | REG_MDSCR | REG_OSLSR => self.emul.get(&enc).copied().unwrap_or(0),
            _ => return None,
        })
    }

    fn set_sysreg(&mut self, enc: u32, v: u64) -> bool {
        if let Some(&(_, i)) = SWAPPED.iter().find(|(e, _)| *e == enc) {
            self.ctx_mut().sys[i] = v;
            return true;
        }
        match enc {
            REG_TIMER_CTL => self.ctx_mut().sys[sys::CNTV_CTL] = v & 3,
            REG_TIMER_CVAL => self.ctx_mut().sys[sys::CNTV_CVAL] = v,
            // The guest's counter reads `v` now: CNTVOFF = physical - v.
            REG_TIMER_CNT => self.ctx_mut().cntvoff = counter().wrapping_sub(v),
            // MPIDR: user space may give the vCPU another affinity.
            REG_MPIDR => self.ctx_mut().vmpidr = (v & 0xff_00ff_ffff) | (1 << 31),
            REG_ACTLR | REG_MDSCR | REG_OSLSR => {
                self.emul.insert(enc, v);
            }
            // Read only: writing the value they hold is accepted (QEMU
            // writes back every register it read).
            REG_MIDR => return v == self.ctx().vpidr,
            e if is_id_reg(e) => return v == id_reg((e >> 3) & 0xf, e & 7),
            _ => return false,
        }
        true
    }

    /// `KVM_GET_REG_LIST`: every register [`Vcpu::get_one_reg`] answers.
    pub fn reg_list() -> Vec<u64> {
        let mut l = Vec::new();
        let core = |off: u64, size: u64| REG_ARM64 | size | REG_CORE | off;
        for n in 0..31 {
            l.push(core(n * 2, REG_SIZE_U64));
        }
        for off in [
            core_off::SP,
            core_off::PC,
            core_off::PSTATE,
            core_off::SP_EL1,
            core_off::ELR_EL1,
        ] {
            l.push(core(off, REG_SIZE_U64));
        }
        for i in 0..5 {
            l.push(core(core_off::SPSR + i * 2, REG_SIZE_U64));
        }
        for n in 0..32 {
            l.push(core(core_off::VREGS + n * 4, REG_SIZE_U128));
        }
        l.push(core(core_off::FPSR, REG_SIZE_U32));
        l.push(core(core_off::FPCR, REG_SIZE_U32));
        let sysr = |e: u32| REG_ARM64 | REG_SIZE_U64 | REG_SYSREG | e as u64;
        let mut encs: Vec<u32> = SWAPPED.iter().map(|(e, _)| *e).collect();
        encs.extend([
            REG_MPIDR,
            REG_MIDR,
            REG_ACTLR,
            REG_MDSCR,
            REG_OSLSR,
            REG_TIMER_CTL,
            REG_TIMER_CNT,
            REG_TIMER_CVAL,
        ]);
        for crm in 1..8 {
            for op2 in 0..8 {
                encs.push(sysreg(3, 0, 0, crm, op2));
            }
        }
        encs.sort_unstable();
        l.extend(encs.into_iter().map(sysr));
        l.push(REG_ARM64 | REG_SIZE_U64 | REG_FW);
        l
    }
}

/// The byte size an id names.
fn reg_size(id: u64) -> Option<usize> {
    if id & 0xff00_0000_0000_0000 != REG_ARM64 {
        return None;
    }
    match id & REG_SIZE_MASK {
        REG_SIZE_U32 => Some(4),
        REG_SIZE_U64 => Some(8),
        REG_SIZE_U128 => Some(16),
        _ => None,
    }
}

/// The MPIDR_EL1 a vCPU gets, as Linux's KVM gives it: Aff0 = the low four
/// bits of the id (16 CPUs per cluster, what GICv3's SGIs can address),
/// Aff1 and Aff2 the rest.
pub const fn mpidr_of(id: u32) -> u64 {
    let id = id as u64;
    (1 << 31) | (id & 0xf) | (((id >> 4) & 0xff) << 8) | (((id >> 12) & 0xff) << 16)
}

/// The physical counter (CNTVCT_EL0 with the host's CNTVOFF of zero).
pub fn counter() -> u64 {
    let v: u64;
    unsafe { core::arch::asm!("isb", "mrs {}, cntvct_el0", out(reg) v) };
    v
}

/// CNTFRQ_EL0.
pub fn counter_hz() -> u64 {
    let v: u64;
    unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) v) };
    v
}

/// The ID registers HCR_EL2.TID3 traps: op0 3, op1 0, CRn 0, CRm 1..7.
fn is_id_reg(enc: u32) -> bool {
    enc >> 7 == sysreg(3, 0, 0, 0, 0) >> 7 && (1..8).contains(&((enc >> 3) & 0xf))
}

/// Read the host's ID register (3, 0, 0, `crm`, `op2`).
fn host_id_reg(crm: u32, op2: u32) -> u64 {
    macro_rules! id {
        ($($crm:literal $op2:literal),*) => {
            match (crm, op2) {
                $(($crm, $op2) => {
                    let v: u64;
                    unsafe {
                        core::arch::asm!(
                            concat!("mrs {}, S3_0_C0_C", $crm, "_", $op2),
                            out(reg) v
                        )
                    };
                    v
                })*
                _ => 0,
            }
        };
    }
    id!(1 0, 1 1, 1 2, 1 3, 1 4, 1 5, 1 6, 1 7,
        2 0, 2 1, 2 2, 2 3, 2 4, 2 5, 2 6, 2 7,
        3 0, 3 1, 3 2, 3 3, 3 4, 3 5, 3 6, 3 7,
        4 0, 4 1, 4 2, 4 3, 4 4, 4 5, 4 6, 4 7,
        5 0, 5 1, 5 2, 5 3, 5 4, 5 5, 5 6, 5 7,
        6 0, 6 1, 6 2, 6 3, 6 4, 6 5, 6 6, 6 7,
        7 0, 7 1, 7 2, 7 3, 7 4, 7 5, 7 6, 7 7)
}

/// What the guest sees of ID register (3, 0, 0, `crm`, `op2`): the host's,
/// without what a guest cannot have here. See [`sanitize_id`].
pub fn id_reg(crm: u32, op2: u32) -> u64 {
    sanitize_id(crm, op2, host_id_reg(crm, op2))
}

/// Clear the fields of ID register (3, 0, 0, `crm`, `op2`) that name
/// something this kernel does not switch or emulate for a guest, so a
/// guest never turns it on: the GIC system registers (the guest's GIC is
/// user space's, by MMIO), RAS, SVE, EL2, AMU, MPAM, SME, MTE, the PMU and
/// trace, pointer authentication, LOR, VHE, nested virtualization, FWB,
/// WFxT, and the AArch64 registers of features not listed (zeroed).
pub const fn sanitize_id(crm: u32, op2: u32, v: u64) -> u64 {
    const fn clear(v: u64, fields: &[u32]) -> u64 {
        let mut v = v;
        let mut i = 0;
        while i < fields.len() {
            v &= !(0xf << fields[i]);
            i += 1;
        }
        v
    }
    match (crm, op2) {
        // AArch32 ID registers: as they are.
        (1..=3, _) => v,
        // ID_AA64PFR0: GIC 24, RAS 28, SVE 32, SEL2 36, MPAM 40, AMU 44,
        // and EL2 (8) reads as "not implemented".
        (4, 0) => clear(v, &[8, 24, 28, 32, 36, 40, 44]),
        // ID_AA64PFR1: BT and SSBS only.
        (4, 1) => v & 0xff,
        // ID_AA64ZFR0 (SVE), ID_AA64SMFR0 (SME) and the rest of CRm 4.
        (4, _) => 0,
        // ID_AA64DFR0: DebugVer, BRPs, WRPs, CTX_CMPs, DoubleLock kept;
        // PMU, trace, statistical profiling and BRBE gone.
        (5, 0) => v & (0xf | (0xf << 12) | (0xf << 20) | (0xf << 28) | (0xf << 36)),
        (5, _) => 0,
        // ID_AA64ISAR0: TME (24) gone.
        (6, 0) => clear(v, &[24]),
        // ID_AA64ISAR1: APA 4, API 8, GPA 24, GPI 28, LS64 60 gone.
        (6, 1) => clear(v, &[4, 8, 24, 28, 60]),
        // ID_AA64ISAR2: WFxT 0, GPA3 8, APA3 12 gone.
        (6, 2) => clear(v, &[0, 8, 12]),
        (6, _) => 0,
        // ID_AA64MMFR0: as it is.
        (7, 0) => v,
        // ID_AA64MMFR1: VH 8, LO 16, TWED 32, HCX 40 gone.
        (7, 1) => clear(v, &[8, 16, 32, 40]),
        // ID_AA64MMFR2: NV 24, FWB 40 gone.
        (7, 2) => clear(v, &[24, 40]),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mpidr_like_linux() {
        assert_eq!(mpidr_of(0), 0x8000_0000);
        assert_eq!(mpidr_of(17), 0x8000_0101);
    }

    #[test]
    fn id_fields_hidden() {
        // SVE (32..36) and EL2 (8..12) gone, EL0/EL1/FP kept.
        assert_eq!(sanitize_id(4, 0, 0x1_0000_2222), 0x2022);
        // Pointer authentication gone, JSCVT (12) kept.
        assert_eq!(sanitize_id(6, 1, 0x1110), 0x1000);
        assert_eq!(sanitize_id(4, 4, u64::MAX), 0);
    }
}

/// Whether guests can run here (what `/dev/kvm` exists for).
pub fn available() -> bool {
    super::virt::available()
}
