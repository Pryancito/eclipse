//! A virtual CPU on RISC-V (H extension), for `/dev/kvm`: the state of one
//! guest hart and the trips into VS-mode.
//!
//! The kernel runs in HS-mode, so a trip is an `sret` with `hstatus.SPV`
//! set and the next trap to `stvec` is the way back ([`Vcpu::run`]). The
//! guest's own traps (page faults, its `ecall`s from U-mode, breakpoints,
//! illegal instructions) are delegated to it with `hedeleg`; its interrupts
//! are the VS-level ones in `hvip`, which the caller drives
//! ([`Vcpu::set_irq`]). What comes back here: the guest's `ecall` (SBI),
//! guest-page faults (memory to map, or MMIO), WFI, virtual-instruction
//! traps (answered with an illegal-instruction exception to the guest), and
//! host interrupts.
//!
//! The guest's `f` registers are loaded right before the `sret` and saved
//! right after the trap (the kernel is soft-float; a user thread's `f`
//! registers are in its trap frame).
//! Vector registers are not switched: `sstatus.VS` is off while a guest
//! runs, so its vector instructions are illegal and it is never told it has
//! V.
//!
//! The registers are reached through Linux's `KVM_GET_ONE_REG` ids
//! ([`Vcpu::get_one_reg`]), the riscv KVM ABI.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::common::hwvirt::{riscv_decode_access, riscv_htinst_access, RvAccess};
use crate::common::stage2::{GuestTlb, MAX_GUEST_CPUS};
use crate::{MMUFlags, PhysAddr};

/// Why [`Vcpu::run`] came back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// A guest-page fault: memory to map, or MMIO when nothing is mapped
    /// there (then [`Vcpu::mmio`] says what the access was). PC still points
    /// at the instruction.
    Fault { gpa: u64, access: MMUFlags },
    /// `ecall` from VS-mode: an SBI call (a7 extension, a6 function, a0..a5
    /// arguments). PC is already past it.
    Ecall,
    /// WFI. PC is already past it.
    Wfi,
    /// The guest read-modified-wrote an AIA CSR that traps without a guest
    /// interrupt file (only on a hart with Ssaia): `vsireg` (0x151, which
    /// register [`Vcpu::vsiselect`] says) or `vstopei` (0x15c). Its new
    /// value is `(old & !mask) | (value & mask)`; `mask` 0: no write. Answer
    /// with [`Vcpu::complete_csr`] (the old value) or [`Vcpu::fail_csr`].
    Csr { csr: u16, value: u64, mask: u64 },
    /// A host interrupt arrived (and has been taken).
    Interrupt,
    /// Something the kernel does not handle: scause and the guest PC.
    Unhandled { code: u64, info: u64 },
}

/// Why a [`Vcpu`] could not be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VcpuError {
    /// No H extension here, or `kvm=off`.
    Unsupported,
    NoMemory,
}

/// An MMIO access the guest made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mmio {
    pub gpa: u64,
    pub len: u8,
    pub write: bool,
    /// The data of a write.
    pub data: u64,
}

/// The state the switch reads and writes. Ordinary kernel memory: the
/// kernel never leaves HS-mode.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct Ctx {
    /// Guest x0..x31 (x0 unused).
    x: [u64; 32],
    pc: u64,
    /// The HS-level `sstatus` and `hstatus` the guest runs with (SPP, SPV,
    /// SPVP say where `sret` goes), saved again at the trap.
    sstatus: u64,
    hstatus: u64,
    /// The trap: scause, stval, htval, htinst.
    scause: u64,
    stval: u64,
    htval: u64,
    htinst: u64,
    /// The host's registers the switch saves: ra sp gp tp s0..s11.
    host: [u64; 16],
    host_sstatus: u64,
    host_hstatus: u64,
    host_stvec: u64,
    host_sscratch: u64,
    /// Guest f0..f31 and fcsr.
    f: [u64; 32],
    fcsr: u64,
}

const _: () = {
    use core::mem::offset_of;
    assert!(offset_of!(Ctx, pc) == 256);
    assert!(offset_of!(Ctx, sstatus) == 264);
    assert!(offset_of!(Ctx, hstatus) == 272);
    assert!(offset_of!(Ctx, scause) == 280);
    assert!(offset_of!(Ctx, stval) == 288);
    assert!(offset_of!(Ctx, htval) == 296);
    assert!(offset_of!(Ctx, htinst) == 304);
    assert!(offset_of!(Ctx, host) == 312);
    assert!(offset_of!(Ctx, host_sstatus) == 440);
    assert!(offset_of!(Ctx, host_hstatus) == 448);
    assert!(offset_of!(Ctx, host_stvec) == 456);
    assert!(offset_of!(Ctx, host_sscratch) == 464);
    assert!(offset_of!(Ctx, f) == 472);
    assert!(offset_of!(Ctx, fcsr) == 728);
};

/// The VS-level CSRs the guest owns while it runs (and `scounteren` /
/// `senvcfg`, which are not virtualized and are swapped).
#[derive(Debug, Default, Clone, Copy)]
struct VsCsrs {
    vsstatus: u64,
    vsie: u64,
    vstvec: u64,
    vsscratch: u64,
    vsepc: u64,
    vscause: u64,
    vstval: u64,
    vsatp: u64,
    scounteren: u64,
    senvcfg: u64,
    /// With Ssaia: which register `vsireg` reaches.
    vsiselect: u64,
}

/// sstatus bits.
const SSTATUS_SPP: u64 = 1 << 8;
const SSTATUS_SPIE: u64 = 1 << 5;
const SSTATUS_SIE: u64 = 1 << 1;
const SSTATUS_VS: u64 = 3 << 9;
const SSTATUS_FS: u64 = 3 << 13;
/// hstatus bits.
const HSTATUS_SPV: u64 = 1 << 7;
const HSTATUS_SPVP: u64 = 1 << 8;
const HSTATUS_VTW: u64 = 1 << 21;
const HSTATUS_VTSR: u64 = 1 << 22;
const HSTATUS_VTVM: u64 = 1 << 20;
const HSTATUS_HU: u64 = 1 << 9;
const HSTATUS_GVA: u64 = 1 << 6;

/// hvip / hip bits: VS software, timer and external interrupt.
pub const IRQ_VSSIP: u64 = 1 << 2;
pub const IRQ_VSTIP: u64 = 1 << 6;
pub const IRQ_VSEIP: u64 = 1 << 10;

/// The guest's own exceptions: instruction misaligned, illegal instruction,
/// breakpoint, load and store misaligned, ecall from VU, and its page
/// faults.
const HEDELEG: u64 = (1 << 0)
    | (1 << 2)
    | (1 << 3)
    | (1 << 4)
    | (1 << 6)
    | (1 << 8)
    | (1 << 12)
    | (1 << 13)
    | (1 << 15);
/// Its VS-level interrupts.
const HIDELEG: u64 = IRQ_VSSIP | IRQ_VSTIP | IRQ_VSEIP;

/// scause values.
const CAUSE_ILLEGAL: u64 = 2;
const CAUSE_VS_ECALL: u64 = 10;
const CAUSE_FETCH_GUEST_PF: u64 = 20;
const CAUSE_LOAD_GUEST_PF: u64 = 21;
const CAUSE_VIRTUAL_INSN: u64 = 22;
const CAUSE_STORE_GUEST_PF: u64 = 23;
const CAUSE_INTERRUPT: u64 = 1 << 63;

/// `wfi`.
const INSN_WFI: u32 = 0x1050_0073;
/// The S-level AIA CSRs that reach `vsireg` / `vstopei` from VS-mode.
pub const CSR_SIREG: u16 = 0x151;
pub const CSR_STOPEI: u16 = 0x15c;

/// The vCPU each host hart ran last, to know when its VS-stage TLB may hold
/// another vCPU's translations (every guest uses VMID 0).
static LAST_VCPU: [AtomicUsize; MAX_GUEST_CPUS] = [const { AtomicUsize::new(0) }; MAX_GUEST_CPUS];

/// One guest hart. Use it from one thread at a time.
pub struct Vcpu {
    ctx: alloc::boxed::Box<Ctx>,
    vs: VsCsrs,
    /// The VS interrupts the caller raised (`hvip`): external, timer,
    /// software. The guest clears its own software one by writing `sip`.
    hvip: u64,
    /// `htimedelta`: the guest's `time` is the host's plus this.
    timedelta: u64,
    /// The host hart this vCPU ran on last.
    last_cpu: usize,
    kick: Option<Arc<AtomicBool>>,
    /// Which vCPU this is to [`GuestTlb::enter`] (see [`Self::tag`]).
    tag: u64,
    /// The last exit was an MMIO read: where its data goes.
    pending: Option<RvAccess>,
    /// The last exit was [`Exit::Csr`]: its rd and the instruction.
    csr_pending: Option<(u8, u32)>,
    hart_id: u64,
    /// The host's `scounteren` and `senvcfg` during a trip.
    host_scounteren: u64,
    host_senvcfg: u64,
}

impl Vcpu {
    /// Hart `id` of a guest on the G-stage table `root`, in its reset
    /// state (S-mode at PC 0, a0 = hart id).
    pub fn new(_root: PhysAddr, id: u32) -> Result<Self, VcpuError> {
        if !super::virt::available() {
            return Err(VcpuError::Unsupported);
        }
        let ctx = alloc::boxed::Box::new(Ctx {
            x: [0; 32],
            pc: 0,
            sstatus: 0,
            hstatus: 0,
            scause: 0,
            stval: 0,
            htval: 0,
            htinst: 0,
            host: [0; 16],
            host_sstatus: 0,
            host_hstatus: 0,
            host_stvec: 0,
            host_sscratch: 0,
            f: [0; 32],
            fcsr: 0,
        });
        let mut v = Vcpu {
            ctx,
            vs: VsCsrs::default(),
            hvip: 0,
            timedelta: 0,
            last_cpu: usize::MAX,
            kick: None,
            tag: crate::common::stage2::vcpu_tag(),
            pending: None,
            csr_pending: None,
            hart_id: id as u64,
            host_scounteren: 0,
            host_senvcfg: 0,
        };
        v.reset();
        Ok(v)
    }

    /// The reset state: S-mode, PC 0, a0 = hart id, everything else zero.
    pub fn reset(&mut self) {
        let c = &mut *self.ctx;
        c.x = [0; 32];
        c.x[10] = self.hart_id;
        c.pc = 0;
        c.f = [0; 32];
        c.fcsr = 0;
        self.set_mode(true);
        self.vs = VsCsrs::default();
        self.hvip = 0;
        self.pending = None;
        self.csr_pending = None;
    }

    pub fn hart_id(&self) -> u64 {
        self.hart_id
    }

    /// Whether the guest runs in S-mode (`true`) or U-mode.
    pub fn mode_s(&self) -> bool {
        self.ctx.sstatus & SSTATUS_SPP != 0
    }

    /// Put the guest in S-mode (`true`) or U-mode at the next entry.
    pub fn set_mode(&mut self, s: bool) {
        let c = &mut *self.ctx;
        c.sstatus = (c.sstatus & !SSTATUS_SPP) | if s { SSTATUS_SPP } else { 0 };
        c.hstatus = (c.hstatus & !HSTATUS_SPVP) | if s { HSTATUS_SPVP } else { 0 };
    }

    pub fn x(&self, n: usize) -> u64 {
        if n == 0 || n > 31 {
            0
        } else {
            self.ctx.x[n]
        }
    }

    pub fn set_x(&mut self, n: usize, v: u64) {
        if (1..32).contains(&n) {
            self.ctx.x[n] = v;
        }
    }

    pub fn pc(&self) -> u64 {
        self.ctx.pc
    }

    pub fn set_pc(&mut self, pc: u64) {
        self.ctx.pc = pc;
    }

    /// Raise or lower VS interrupts ([`IRQ_VSEIP`], [`IRQ_VSTIP`],
    /// [`IRQ_VSSIP`]) in `mask`.
    pub fn set_irq(&mut self, mask: u64, on: bool) {
        if on {
            self.hvip |= mask & HIDELEG;
        } else {
            self.hvip &= !mask;
        }
    }

    pub fn irqs(&self) -> u64 {
        self.hvip
    }

    /// Whether an interrupt the guest has enabled is pending: what ends
    /// its WFI.
    pub fn interrupt_pending(&self) -> bool {
        // vsie is in S positions (SSIE 1, STIE 5, SEIE 9); hvip in VS ones
        // (one bit higher).
        self.hvip & (self.vs.vsie << 1) != 0
    }

    /// The tag [`GuestTlb::kick_vcpu`] knows this vCPU by.
    pub fn tag(&self) -> u64 {
        self.tag
    }

    /// See `x86_64::vcpu::Vcpu::set_kick`.
    pub fn set_kick(&mut self, flag: Arc<AtomicBool>) {
        self.kick = Some(flag);
    }

    /// The guest's `time`.
    pub fn time(&self) -> u64 {
        riscv::register::time::read64().wrapping_add(self.timedelta)
    }

    /// Make the guest's `time` read `t` now.
    pub fn set_time(&mut self, t: u64) {
        self.timedelta = t.wrapping_sub(riscv::register::time::read64());
    }

    /// Run the guest until something the caller must handle, on the G-stage
    /// table `root`. Interrupts must be on; they are off only around the
    /// entry itself.
    pub fn run(&mut self, root: PhysAddr, tlb: &GuestTlb) -> Exit {
        self.pending = None;
        let hgatp = (8u64 << 60) | (root as u64 >> 12);
        let me = self as *const Self as usize;
        loop {
            let was_on = crate::interrupt::intr_get();
            crate::interrupt::intr_off();
            let cpu = crate::cpu::cpu_id() as usize;
            // No G-stage flush on a vCPU switch: it costs only the VS-stage
            // flush below (`moved`). The tag still names who runs here, for
            // a kick.
            let flush = tlb.enter(cpu, root, self.tag, false);
            let kicked = self.kick.as_ref().is_some_and(|k| k.load(Ordering::SeqCst));
            if kicked || crate::thread::turn_owed_here() {
                tlb.abort(cpu);
                if was_on {
                    crate::interrupt::intr_on();
                }
                return Exit::Interrupt;
            }
            // Another vCPU (of any guest: one VMID for all) ran on this
            // hart since, or this vCPU ran elsewhere: its VS-stage
            // translations here may be old. A flush the guest TLB asked for
            // (`GuestTlb::invalidate`, also how an SBI remote fence reaches
            // every hart of the guest) drops both stages and the
            // instruction cache.
            let moved = LAST_VCPU[cpu].swap(me, Ordering::Relaxed) != me || self.last_cpu != cpu;
            self.last_cpu = cpu;
            unsafe {
                self.load_vs(hgatp);
                if flush {
                    core::arch::asm!(".word 0x62000073"); // hfence.gvma zero, zero
                    core::arch::asm!("fence.i");
                }
                if moved || flush {
                    core::arch::asm!(".word 0x22000073"); // hfence.vvma zero, zero
                }
                switch(&mut self.ctx);
                self.save_vs();
            }
            tlb.exit(cpu);
            if was_on {
                crate::interrupt::intr_on();
            }
            let c = &*self.ctx;
            let cause = c.scause;
            if cause & CAUSE_INTERRUPT != 0 {
                return Exit::Interrupt;
            }
            match cause {
                CAUSE_VS_ECALL => {
                    self.ctx.pc += 4;
                    return Exit::Ecall;
                }
                CAUSE_FETCH_GUEST_PF | CAUSE_LOAD_GUEST_PF | CAUSE_STORE_GUEST_PF => {
                    let gpa = (c.htval << 2) | (c.stval & 3);
                    let access = match cause {
                        CAUSE_FETCH_GUEST_PF => MMUFlags::EXECUTE,
                        CAUSE_LOAD_GUEST_PF => MMUFlags::READ,
                        _ => MMUFlags::READ | MMUFlags::WRITE,
                    };
                    return Exit::Fault { gpa, access };
                }
                CAUSE_VIRTUAL_INSN => {
                    let insn = if c.stval != 0 {
                        c.stval as u32
                    } else {
                        self.read_insn(c.pc).unwrap_or(0)
                    };
                    if insn == INSN_WFI {
                        self.ctx.pc += 4;
                        return Exit::Wfi;
                    }
                    if let Some(exit) = self.aia_csr(insn) {
                        return exit;
                    }
                    // Anything else (stimecmp without Sstc, a hypervisor
                    // instruction...): illegal, as on a hart without it.
                    self.inject(CAUSE_ILLEGAL, insn as u64);
                }
                CAUSE_ILLEGAL => {
                    // Not delegated only when the guest's own vector unit
                    // is involved (sstatus.VS is off): illegal to it too.
                    let tval = c.stval;
                    self.inject(CAUSE_ILLEGAL, tval);
                }
                _ => {
                    return Exit::Unhandled {
                        code: cause,
                        info: c.pc,
                    }
                }
            }
        }
    }

    /// A CSR instruction on `vsireg` or `vstopei` (Ssaia only), as an
    /// [`Exit::Csr`].
    fn aia_csr(&mut self, insn: u32) -> Option<Exit> {
        if !super::virt::has_ssaia() || insn & 0x7f != 0x73 {
            return None;
        }
        let funct3 = (insn >> 12) & 7;
        let csr = (insn >> 20) as u16;
        if !matches!(funct3, 1..=3 | 5..=7) || !matches!(csr, CSR_SIREG | CSR_STOPEI) {
            return None;
        }
        let rd = ((insn >> 7) & 31) as u8;
        let rs1 = ((insn >> 15) & 31) as usize;
        let src = if funct3 >= 5 { rs1 as u64 } else { self.x(rs1) };
        let (value, mask) = match funct3 & 3 {
            1 => (src, u64::MAX),
            2 => (u64::MAX, src),
            _ => (0, src),
        };
        self.csr_pending = Some((rd, insn));
        Some(Exit::Csr { csr, value, mask })
    }

    /// The guest's `vsiselect` (0 without Ssaia).
    pub fn vsiselect(&self) -> u64 {
        self.vs.vsiselect
    }

    /// Finish an [`Exit::Csr`]: `old` to its rd, PC past it.
    pub fn complete_csr(&mut self, old: u64) {
        if let Some((rd, _)) = self.csr_pending.take() {
            self.set_x(rd as usize, old);
            self.ctx.pc += 4;
        }
    }

    /// Refuse an [`Exit::Csr`]: an illegal instruction to the guest, as on
    /// a hart without that register.
    pub fn fail_csr(&mut self) {
        if let Some((_, insn)) = self.csr_pending.take() {
            self.inject(CAUSE_ILLEGAL, insn as u64);
        }
    }

    /// Take an exception into the guest's VS-mode trap handler, as the
    /// hardware would have: `cause` and `tval` at the current PC.
    fn inject(&mut self, cause: u64, tval: u64) {
        let s_mode = self.mode_s();
        let vs = &mut self.vs;
        vs.vscause = cause;
        vs.vstval = tval;
        vs.vsepc = self.ctx.pc;
        // SPP = the mode it came from, SPIE = SIE, SIE = 0.
        let sie = vs.vsstatus & SSTATUS_SIE != 0;
        vs.vsstatus &= !(SSTATUS_SPP | SSTATUS_SPIE | SSTATUS_SIE);
        if s_mode {
            vs.vsstatus |= SSTATUS_SPP;
        }
        if sie {
            vs.vsstatus |= SSTATUS_SPIE;
        }
        self.ctx.pc = vs.vstvec & !3;
        self.set_mode(true);
    }

    /// The MMIO access of the last [`Exit::Fault`]: from `htinst`, or the
    /// instruction read from guest memory. `None` when it is not a plain
    /// integer load or store. A write is complete (PC past it); a read waits
    /// for [`Vcpu::complete_mmio_read`].
    pub fn mmio(&mut self) -> Option<Mmio> {
        let c = &*self.ctx;
        if !matches!(c.scause, CAUSE_LOAD_GUEST_PF | CAUSE_STORE_GUEST_PF) {
            return None;
        }
        let gpa = (c.htval << 2) | (c.stval & 3);
        let a = match riscv_htinst_access(c.htinst) {
            Some(a) => a,
            None => riscv_decode_access(self.read_insn(c.pc)?)?,
        };
        if a.write != (c.scause == CAUSE_STORE_GUEST_PF) {
            return None;
        }
        if a.write {
            let mask = if a.len == 8 {
                u64::MAX
            } else {
                (1u64 << (a.len * 8)) - 1
            };
            let data = self.x(a.reg as usize) & mask;
            self.ctx.pc += a.insn_len as u64;
            Some(Mmio {
                gpa,
                len: a.len,
                write: true,
                data,
            })
        } else {
            self.pending = Some(a);
            Some(Mmio {
                gpa,
                len: a.len,
                write: false,
                data: 0,
            })
        }
    }

    /// The data of the MMIO read [`Vcpu::mmio`] returned.
    pub fn complete_mmio_read(&mut self, value: u64) {
        let Some(a) = self.pending.take() else {
            return;
        };
        let bits = a.len as u32 * 8;
        let mut v = if bits == 64 {
            value
        } else {
            value & ((1u64 << bits) - 1)
        };
        if a.signed && bits < 64 {
            let shift = 64 - bits;
            v = (((v << shift) as i64) >> shift) as u64;
        }
        self.set_x(a.reg as usize, v);
        self.ctx.pc += a.insn_len as u64;
    }

    /// Read the instruction at guest virtual `pc` through the guest's own
    /// translation (`hlvx.hu`), or `None` when that faults.
    fn read_insn(&self, pc: u64) -> Option<u32> {
        let lo = self.read_half(pc)?;
        if lo & 3 != 3 {
            return Some(lo as u32);
        }
        let hi = self.read_half(pc + 2)?;
        Some(lo as u32 | (hi as u32) << 16)
    }

    fn read_half(&self, va: u64) -> Option<u16> {
        let hgatp = self.hgatp_now();
        let val: u64;
        let failed: u64;
        unsafe {
            let sie: usize;
            core::arch::asm!("csrrci {}, sstatus, 2", out(reg) sie);
            core::arch::asm!(
                "csrr {s_stvec}, stvec",
                "csrr {s_hstatus}, hstatus",
                "csrr {s_hgatp}, hgatp",
                "csrr {s_vsatp}, vsatp",
                "csrw hgatp, {hgatp}",
                "csrw vsatp, {vsatp}",
                "li {t}, {spvp}",
                "beqz {s_mode}, 3f",
                "csrs hstatus, {t}",
                "j 4f",
                "3:",
                "csrc hstatus, {t}",
                "4:",
                "la {t}, 1f",
                "csrw stvec, {t}",
                "li {failed}, 0",
                ".word 0x643545f3", // hlvx.hu a1, (a0)
                "j 2f",
                ".balign 4",
                "1:",
                "li {failed}, 1",
                "2:",
                "csrw stvec, {s_stvec}",
                "csrw hstatus, {s_hstatus}",
                "csrw hgatp, {s_hgatp}",
                "csrw vsatp, {s_vsatp}",
                hgatp = in(reg) hgatp,
                vsatp = in(reg) self.vs.vsatp,
                s_mode = in(reg) self.mode_s() as u64,
                spvp = const HSTATUS_SPVP,
                t = out(reg) _,
                s_stvec = out(reg) _,
                s_hstatus = out(reg) _,
                s_hgatp = out(reg) _,
                s_vsatp = out(reg) _,
                failed = out(reg) failed,
                in("a0") va,
                out("a1") val,
            );
            if sie & 2 != 0 {
                core::arch::asm!("csrsi sstatus, 2");
            }
        }
        (failed == 0).then_some(val as u16)
    }

    /// The G-stage root last used (kept in `hgatp` between trips).
    fn hgatp_now(&self) -> u64 {
        let v: u64;
        unsafe { core::arch::asm!("csrr {}, hgatp", out(reg) v) };
        v
    }

    /// The guest's VS CSRs, delegation, counters and interrupts in, before
    /// a trip.
    unsafe fn load_vs(&mut self, hgatp: u64) {
        core::arch::asm!(
            "csrr {a}, scounteren",
            "csrr {b}, senvcfg",
            a = out(reg) self.host_scounteren,
            b = out(reg) self.host_senvcfg,
        );
        if super::virt::has_sstc() {
            // The guest's timer is SBI's (henvcfg.STCE stays clear), so its
            // `vstimecmp` must never fire: as Linux KVM does
            // (`kvm_riscv_vcpu_timer_restore`, next_cycles = -1), park it at
            // the end of time. Left at its reset value 0, a hart that ignores
            // STCE for VSTIP (QEMU 8.2 does) raised the guest's timer
            // interrupt the moment the guest enabled it, so Linux reprogrammed
            // its tick forever and never left `start_kernel`.
            core::arch::asm!("csrw 0x24d, {}", in(reg) u64::MAX); // vstimecmp
        }
        if super::virt::has_ssaia() {
            core::arch::asm!("csrw 0x250, {}", in(reg) self.vs.vsiselect); // vsiselect
                                                                           // With no guest interrupt file (VGEIN 0), `hvip.VSEIP` alone
                                                                           // does not show in the guest's `vstopi`: the external interrupt
                                                                           // is named there through hvictl (IID 9, priority 1 when it is
                                                                           // pending), as Linux's KVM does (`aia_hvictl_value`). Without
                                                                           // it Linux's AIA INTC loop saw nothing to dispatch while VSEIP
                                                                           // kept trapping.
            let hvictl = (9u64 << 16) | ((self.hvip & IRQ_VSEIP != 0) as u64);
            core::arch::asm!("csrw 0x609, {}", in(reg) hvictl); // hvictl
        }
        let v = &self.vs;
        core::arch::asm!(
            // hideleg first: vsie's bits are read-only zero while the
            // matching hideleg bits are clear, so on a hart that had not run
            // a guest yet (or ran the host with hideleg cleared) the guest's
            // interrupt enables were dropped, saved back as zero at the exit
            // and lost for good: Linux riscv64 under `qemu -accel kvm` never
            // took a timer interrupt and hung before its console came up.
            "csrw hideleg, {hideleg}",
            "csrw hgatp, {hgatp}",
            "csrw vsstatus, {vsstatus}",
            "csrw vsie, {vsie}",
            "csrw vstvec, {vstvec}",
            "csrw vsscratch, {vsscratch}",
            "csrw vsepc, {vsepc}",
            "csrw vscause, {vscause}",
            "csrw vstval, {vstval}",
            "csrw vsatp, {vsatp}",
            "csrw hedeleg, {hedeleg}",
            "csrw hvip, {hvip}",
            "csrw hcounteren, {hcounteren}",
            "csrw htimedelta, {delta}",
            "csrw henvcfg, zero",
            "csrw scounteren, {scounteren}",
            "csrw senvcfg, {senvcfg}",
            hgatp = in(reg) hgatp,
            vsstatus = in(reg) v.vsstatus,
            vsie = in(reg) v.vsie,
            vstvec = in(reg) v.vstvec,
            vsscratch = in(reg) v.vsscratch,
            vsepc = in(reg) v.vsepc,
            vscause = in(reg) v.vscause,
            vstval = in(reg) v.vstval,
            vsatp = in(reg) v.vsatp,
            hedeleg = in(reg) HEDELEG,
            hideleg = in(reg) HIDELEG,
            hvip = in(reg) self.hvip,
            // cycle, time, instret.
            hcounteren = in(reg) 7u64,
            delta = in(reg) self.timedelta,
            scounteren = in(reg) v.scounteren,
            senvcfg = in(reg) v.senvcfg,
        );
    }

    /// The guest's VS CSRs out, after a trip; the host's swapped ones back.
    unsafe fn save_vs(&mut self) {
        let v = &mut self.vs;
        let hvip: u64;
        core::arch::asm!(
            "csrr {vsstatus}, vsstatus",
            "csrr {vsie}, vsie",
            "csrr {vstvec}, vstvec",
            "csrr {vsscratch}, vsscratch",
            "csrr {vsepc}, vsepc",
            "csrr {vscause}, vscause",
            "csrr {vstval}, vstval",
            "csrr {vsatp}, vsatp",
            "csrr {hvip}, hvip",
            "csrr {scounteren}, scounteren",
            "csrr {senvcfg}, senvcfg",
            vsstatus = out(reg) v.vsstatus,
            vsie = out(reg) v.vsie,
            vstvec = out(reg) v.vstvec,
            vsscratch = out(reg) v.vsscratch,
            vsepc = out(reg) v.vsepc,
            vscause = out(reg) v.vscause,
            vstval = out(reg) v.vstval,
            vsatp = out(reg) v.vsatp,
            hvip = out(reg) hvip,
            scounteren = out(reg) v.scounteren,
            senvcfg = out(reg) v.senvcfg,
        );
        if super::virt::has_ssaia() {
            core::arch::asm!("csrr {}, 0x250", out(reg) v.vsiselect); // vsiselect
            core::arch::asm!("csrw 0x609, zero"); // hvictl
        }
        // The guest clears (or sets) its own software interrupt through
        // `sip`, which is `hvip.VSSIP`.
        self.hvip = (self.hvip & !IRQ_VSSIP) | (hvip & IRQ_VSSIP);
        core::arch::asm!(
            "csrw hvip, zero",
            "csrw scounteren, {s}",
            "csrw senvcfg, {e}",
            s = in(reg) self.host_scounteren,
            e = in(reg) self.host_senvcfg,
        );
    }

    /// `KVM_GET_ONE_REG`: the value of register `id`, as many bytes as its
    /// size says, or `None` for a register this vCPU does not have.
    pub fn get_one_reg(&self, id: u64) -> Option<Vec<u8>> {
        let size = reg_size(id)?;
        let idx = id & 0xffff;
        let v: u64 = match id & (REG_TYPE_MASK | REG_SUBTYPE_MASK) {
            REG_CONFIG => match idx {
                0 => guest_isa(),
                // zicbom / zicboz block sizes, ids: none.
                1..=5 => 0,
                // satp_mode: Sv39 is what every guest gets offered.
                6 => 8,
                _ => return None,
            },
            REG_CORE => match idx {
                0 => self.ctx.pc,
                1..=31 => self.ctx.x[idx as usize],
                32 => self.mode_s() as u64,
                _ => return None,
            },
            REG_CSR => {
                let v = &self.vs;
                match idx {
                    0 => v.vsstatus,
                    1 => v.vsie,
                    2 => v.vstvec,
                    3 => v.vsscratch,
                    4 => v.vsepc,
                    5 => v.vscause,
                    6 => v.vstval,
                    7 => (self.hvip & HIDELEG) >> 1,
                    8 => v.vsatp,
                    9 => v.scounteren,
                    10 => v.senvcfg,
                    _ => return None,
                }
            }
            REG_TIMER => match idx {
                0 => super::cpu::timebase_hz(),
                1 => self.time(),
                // compare and state: the caller's (the SBI timer lives
                // with the host timer it arms).
                _ => return None,
            },
            REG_FP_F if idx < 32 && size == 4 => self.ctx.f[idx as usize] & 0xffff_ffff,
            REG_FP_D if idx < 32 && size == 8 => self.ctx.f[idx as usize],
            REG_FP_F | REG_FP_D if idx == 32 && size == 4 => self.ctx.fcsr & 0xff,
            REG_ISA_EXT => isa_ext(idx)? as u64,
            _ => return None,
        };
        Some(v.to_le_bytes()[..size].to_vec())
    }

    /// `KVM_SET_ONE_REG`. `false` for a register this vCPU does not have, a
    /// wrong size, or a value a fixed register does not hold.
    pub fn set_one_reg(&mut self, id: u64, bytes: &[u8]) -> bool {
        let Some(size) = reg_size(id) else {
            return false;
        };
        if bytes.len() != size {
            return false;
        }
        let mut b = [0u8; 8];
        b[..size].copy_from_slice(bytes);
        let v = u64::from_le_bytes(b);
        let idx = id & 0xffff;
        match id & (REG_TYPE_MASK | REG_SUBTYPE_MASK) {
            // Fixed: accepted when unchanged.
            REG_CONFIG => return self.get_one_reg(id).is_some_and(|cur| cur == bytes),
            REG_CORE => match idx {
                0 => self.ctx.pc = v,
                1..=31 => self.ctx.x[idx as usize] = v,
                32 => self.set_mode(v != 0),
                _ => return false,
            },
            REG_CSR => {
                let vs = &mut self.vs;
                match idx {
                    0 => vs.vsstatus = v,
                    1 => vs.vsie = v,
                    2 => vs.vstvec = v,
                    3 => vs.vsscratch = v,
                    4 => vs.vsepc = v,
                    5 => vs.vscause = v,
                    6 => vs.vstval = v,
                    7 => self.hvip = (self.hvip & !HIDELEG) | ((v << 1) & HIDELEG),
                    8 => vs.vsatp = v,
                    9 => vs.scounteren = v,
                    10 => vs.senvcfg = v,
                    _ => return false,
                }
            }
            REG_TIMER => match idx {
                0 => return v == super::cpu::timebase_hz(),
                1 => self.set_time(v),
                _ => return false,
            },
            REG_FP_F if idx < 32 && size == 4 => {
                // NaN-boxed, as the hardware keeps a single in a double.
                self.ctx.f[idx as usize] = 0xffff_ffff_0000_0000 | v
            }
            REG_FP_D if idx < 32 && size == 8 => self.ctx.f[idx as usize] = v,
            REG_FP_F | REG_FP_D if idx == 32 && size == 4 => self.ctx.fcsr = v & 0xff,
            REG_ISA_EXT => return isa_ext(idx).is_some_and(|on| on as u64 == v),
            _ => return false,
        }
        true
    }

    /// `KVM_GET_REG_LIST`: every register [`Vcpu::get_one_reg`] answers
    /// (the SBI timer's are the caller's to add).
    pub fn reg_list() -> Vec<u64> {
        let mut l = Vec::new();
        let r = |t: u64, size: u64, i: u64| REG_RISCV | size | t | i;
        for i in 0..7 {
            l.push(r(REG_CONFIG, REG_SIZE_U64, i));
        }
        for i in 0..33 {
            l.push(r(REG_CORE, REG_SIZE_U64, i));
        }
        for i in 0..11 {
            l.push(r(REG_CSR, REG_SIZE_U64, i));
        }
        for i in 0..2 {
            l.push(r(REG_TIMER, REG_SIZE_U64, i));
        }
        for i in 0..32 {
            l.push(r(REG_FP_F, REG_SIZE_U32, i));
        }
        l.push(r(REG_FP_F, REG_SIZE_U32, 32));
        for i in 0..32 {
            l.push(r(REG_FP_D, REG_SIZE_U64, i));
        }
        l.push(r(REG_FP_D, REG_SIZE_U32, 32));
        for i in 0..ISA_EXT_COUNT {
            l.push(r(REG_ISA_EXT, REG_SIZE_U64, i));
        }
        l
    }
}

/// `KVM_REG_RISCV` | size, and the register types.
pub const REG_RISCV: u64 = 0x8000_0000_0000_0000;
pub const REG_SIZE_U32: u64 = 0x0020_0000_0000_0000;
pub const REG_SIZE_U64: u64 = 0x0030_0000_0000_0000;
pub const REG_SIZE_MASK: u64 = 0x00f0_0000_0000_0000;
pub const REG_TYPE_MASK: u64 = 0xff00_0000;
pub const REG_SUBTYPE_MASK: u64 = 0x00ff_0000;
pub const REG_CONFIG: u64 = 1 << 24;
pub const REG_CORE: u64 = 2 << 24;
pub const REG_CSR: u64 = 3 << 24;
pub const REG_TIMER: u64 = 4 << 24;
pub const REG_FP_F: u64 = 5 << 24;
pub const REG_FP_D: u64 = 6 << 24;
pub const REG_ISA_EXT: u64 = 7 << 24;
pub const REG_SBI_EXT: u64 = 8 << 24;

fn reg_size(id: u64) -> Option<usize> {
    if id & 0xff00_0000_0000_0000 != REG_RISCV {
        return None;
    }
    match id & REG_SIZE_MASK {
        REG_SIZE_U32 => Some(4),
        REG_SIZE_U64 => Some(8),
        _ => None,
    }
}

/// The single-letter extensions a guest gets (`riscv,isa` bits, a = bit 0):
/// I M A F D C. Not V (its registers are not switched), not H.
pub fn guest_isa() -> u64 {
    let bit = |c: u8| 1u64 << (c - b'a');
    bit(b'i') | bit(b'm') | bit(b'a') | bit(b'f') | bit(b'd') | bit(b'c')
}

/// `KVM_RISCV_ISA_EXT_*` ids 0..ISA_EXT_COUNT and whether the guest has
/// each: the single letters above, Zicsr, Zifencei, Zihintpause and
/// Zicntr; nothing else (no Sstc: the timer is SBI's; no Svpbmt: henvcfg
/// leaves it off).
pub const ISA_EXT_COUNT: u64 = 23;
pub fn isa_ext(id: u64) -> Option<bool> {
    Some(match id {
        0 | 1 | 2 | 3 | 5 | 6 => true,  // A C D F I M
        4 | 15 => false,                // H, V
        14 => super::virt::has_ssaia(), // Ssaia (emulated IMSIC, no guest files)
        10 | 19 | 20 | 21 => true,      // Zihintpause, Zicntr, Zicsr, Zifencei
        7..=22 => false,
        _ => return None,
    })
}

core::arch::global_asm!(
    "
    .section .text
    .balign 4
    .global eclipse_vs_switch
    // a0 = &mut Ctx. Saves the host's ra sp gp tp s0..s11 and the CSRs the
    // trip changes, enters VS-mode, and comes back through
    // `eclipse_vs_exit` with sscratch = the Ctx.
eclipse_vs_switch:
    sd ra, 312(a0)
    sd sp, 320(a0)
    sd gp, 328(a0)
    sd tp, 336(a0)
    sd s0, 344(a0)
    sd s1, 352(a0)
    sd s2, 360(a0)
    sd s3, 368(a0)
    sd s4, 376(a0)
    sd s5, 384(a0)
    sd s6, 392(a0)
    sd s7, 400(a0)
    sd s8, 408(a0)
    sd s9, 416(a0)
    sd s10, 424(a0)
    sd s11, 432(a0)
    // The guest's f registers (the kernel's own live ones are the caller's
    // to save: the Rust side declares them clobbered).
    .option push
    .option arch, +d
    fld f0, 472(a0)
    fld f1, 480(a0)
    fld f2, 488(a0)
    fld f3, 496(a0)
    fld f4, 504(a0)
    fld f5, 512(a0)
    fld f6, 520(a0)
    fld f7, 528(a0)
    fld f8, 536(a0)
    fld f9, 544(a0)
    fld f10, 552(a0)
    fld f11, 560(a0)
    fld f12, 568(a0)
    fld f13, 576(a0)
    fld f14, 584(a0)
    fld f15, 592(a0)
    fld f16, 600(a0)
    fld f17, 608(a0)
    fld f18, 616(a0)
    fld f19, 624(a0)
    fld f20, 632(a0)
    fld f21, 640(a0)
    fld f22, 648(a0)
    fld f23, 656(a0)
    fld f24, 664(a0)
    fld f25, 672(a0)
    fld f26, 680(a0)
    fld f27, 688(a0)
    fld f28, 696(a0)
    fld f29, 704(a0)
    fld f30, 712(a0)
    fld f31, 720(a0)
    ld t0, 728(a0)
    fscsr t0
    .option pop
    csrr t0, sstatus
    sd t0, 440(a0)
    ld t1, 264(a0)
    csrw sstatus, t1
    csrr t0, hstatus
    sd t0, 448(a0)
    ld t1, 272(a0)
    csrw hstatus, t1
    csrr t0, stvec
    sd t0, 456(a0)
    la t1, eclipse_vs_exit
    csrw stvec, t1
    csrrw t0, sscratch, a0
    sd t0, 464(a0)
    ld t0, 256(a0)
    csrw sepc, t0
    ld ra, 8(a0)
    ld sp, 16(a0)
    ld gp, 24(a0)
    ld tp, 32(a0)
    ld t0, 40(a0)
    ld t1, 48(a0)
    ld t2, 56(a0)
    ld s0, 64(a0)
    ld s1, 72(a0)
    ld a1, 88(a0)
    ld a2, 96(a0)
    ld a3, 104(a0)
    ld a4, 112(a0)
    ld a5, 120(a0)
    ld a6, 128(a0)
    ld a7, 136(a0)
    ld s2, 144(a0)
    ld s3, 152(a0)
    ld s4, 160(a0)
    ld s5, 168(a0)
    ld s6, 176(a0)
    ld s7, 184(a0)
    ld s8, 192(a0)
    ld s9, 200(a0)
    ld s10, 208(a0)
    ld s11, 216(a0)
    ld t3, 224(a0)
    ld t4, 232(a0)
    ld t5, 240(a0)
    ld t6, 248(a0)
    ld a0, 80(a0)
    sret

    .balign 4
eclipse_vs_exit:
    csrrw a0, sscratch, a0
    sd ra, 8(a0)
    sd sp, 16(a0)
    sd gp, 24(a0)
    sd tp, 32(a0)
    sd t0, 40(a0)
    sd t1, 48(a0)
    sd t2, 56(a0)
    sd s0, 64(a0)
    sd s1, 72(a0)
    sd a1, 88(a0)
    sd a2, 96(a0)
    sd a3, 104(a0)
    sd a4, 112(a0)
    sd a5, 120(a0)
    sd a6, 128(a0)
    sd a7, 136(a0)
    sd s2, 144(a0)
    sd s3, 152(a0)
    sd s4, 160(a0)
    sd s5, 168(a0)
    sd s6, 176(a0)
    sd s7, 184(a0)
    sd s8, 192(a0)
    sd s9, 200(a0)
    sd s10, 208(a0)
    sd s11, 216(a0)
    sd t3, 224(a0)
    sd t4, 232(a0)
    sd t5, 240(a0)
    sd t6, 248(a0)
    csrr t0, sscratch
    sd t0, 80(a0)
    csrr t0, sepc
    sd t0, 256(a0)
    csrr t0, sstatus
    sd t0, 264(a0)
    csrr t0, hstatus
    sd t0, 272(a0)
    csrr t0, scause
    sd t0, 280(a0)
    csrr t0, stval
    sd t0, 288(a0)
    csrr t0, htval
    sd t0, 296(a0)
    csrr t0, htinst
    sd t0, 304(a0)
    ld t0, 464(a0)
    csrw sscratch, t0
    ld t0, 456(a0)
    csrw stvec, t0
    ld t0, 448(a0)
    csrw hstatus, t0
    ld t0, 440(a0)
    csrw sstatus, t0
    .option push
    .option arch, +d
    fsd f0, 472(a0)
    fsd f1, 480(a0)
    fsd f2, 488(a0)
    fsd f3, 496(a0)
    fsd f4, 504(a0)
    fsd f5, 512(a0)
    fsd f6, 520(a0)
    fsd f7, 528(a0)
    fsd f8, 536(a0)
    fsd f9, 544(a0)
    fsd f10, 552(a0)
    fsd f11, 560(a0)
    fsd f12, 568(a0)
    fsd f13, 576(a0)
    fsd f14, 584(a0)
    fsd f15, 592(a0)
    fsd f16, 600(a0)
    fsd f17, 608(a0)
    fsd f18, 616(a0)
    fsd f19, 624(a0)
    fsd f20, 632(a0)
    fsd f21, 640(a0)
    fsd f22, 648(a0)
    fsd f23, 656(a0)
    fsd f24, 664(a0)
    fsd f25, 672(a0)
    fsd f26, 680(a0)
    fsd f27, 688(a0)
    fsd f28, 696(a0)
    fsd f29, 704(a0)
    fsd f30, 712(a0)
    fsd f31, 720(a0)
    frcsr t0
    .option pop
    sd t0, 728(a0)
    ld ra, 312(a0)
    ld sp, 320(a0)
    ld gp, 328(a0)
    ld tp, 336(a0)
    ld s0, 344(a0)
    ld s1, 352(a0)
    ld s2, 360(a0)
    ld s3, 368(a0)
    ld s4, 376(a0)
    ld s5, 384(a0)
    ld s6, 392(a0)
    ld s7, 400(a0)
    ld s8, 408(a0)
    ld s9, 416(a0)
    ld s10, 424(a0)
    ld s11, 432(a0)
    ret
    "
);

extern "C" {
    fn eclipse_vs_switch(ctx: *mut Ctx);
}

/// One trip into VS-mode with interrupts off: the entry `sstatus` and
/// `hstatus` are made from the host's (SPV set, VTW so WFI traps, VS off,
/// FS dirty, SIE and SPIE clear), keeping the guest's SPP / SPVP.
unsafe fn switch(c: &mut Ctx) {
    let (hs, hh): (u64, u64);
    core::arch::asm!("csrr {}, sstatus", "csrr {}, hstatus", out(reg) hs, out(reg) hh);
    c.sstatus = (hs & !(SSTATUS_SPP | SSTATUS_SPIE | SSTATUS_SIE | SSTATUS_VS))
        | SSTATUS_FS
        | (c.sstatus & SSTATUS_SPP);
    c.hstatus = (hh & !(HSTATUS_SPVP | HSTATUS_VTSR | HSTATUS_VTVM | HSTATUS_HU | HSTATUS_GVA))
        | HSTATUS_SPV
        | HSTATUS_VTW
        | (c.hstatus & HSTATUS_SPVP);
    core::arch::asm!(
        "call {f}",
        f = sym eclipse_vs_switch,
        in("a0") c as *mut Ctx,
        // The switch saves and restores ra sp gp tp s0..s11 itself. The f
        // registers are the guest's in between: the kernel is soft-float
        // and never holds anything there (a user thread's are in its trap
        // frame).
        clobber_abi("C"),
    );
}

/// The timebase the guest's `time` counts in.
pub fn timebase_hz() -> u64 {
    super::cpu::timebase_hz()
}

/// Whether a guest can be given an in-kernel AIA (an APLIC and IMSICs
/// emulated in software): the harts have Ssaia, so its AIA CSRs trap here.
pub fn aia_available() -> bool {
    available() && super::virt::has_ssaia()
}

/// Whether guests can run here (what `/dev/kvm` exists for).
pub fn available() -> bool {
    super::virt::available()
}
