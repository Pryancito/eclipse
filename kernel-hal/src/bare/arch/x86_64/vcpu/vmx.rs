//! Intel VT-x half of [`super::Vcpu`].
//!
//! A vCPU's thread may move between CPUs, and a VMCS may be current on one
//! CPU only. The simplest correct scheme is used: every trip into the guest
//! loads the VMCS (`VMPTRLD`), writes the host state and the guest state,
//! `VMLAUNCH`es, reads the guest state back and `VMCLEAR`s, so between trips
//! the guest's state lives in [`State`] and the VMCS is current nowhere.
//! (Keeping it loaded while the thread stays on one CPU is phase 5.)
//!
//! What VT-x does not switch is switched here: CR2, and the syscall MSRs
//! (STAR, LSTAR, CSTAR, SFMASK, KernelGsBase). EFER and PAT go through the
//! VMCS's load/save controls.
//!
//! CR0 and CR4: the guest owns every bit but the ones VMX operation forces
//! (CR0.NE, CR4.VMXE...); those are masked, so the guest reads the value it
//! wrote (the read shadow) and a write that changes one of them exits and is
//! emulated. Paging, PAE and long mode switch in the guest with no exit
//! (unrestricted guest + EPT; the CPU saves EFER.LMA on exit).

use super::super::virt::{
    self, vmcs, vmread, vmwrite, IA32_VMX_BASIC, IA32_VMX_CR0_FIXED0, IA32_VMX_CR0_FIXED1,
    IA32_VMX_CR4_FIXED0, IA32_VMX_CR4_FIXED1, IA32_VMX_ENTRY_CTLS, IA32_VMX_EPT_VPID_CAP,
    IA32_VMX_EXIT_CTLS, IA32_VMX_PINBASED_CTLS, IA32_VMX_PROCBASED_CTLS, IA32_VMX_PROCBASED_CTLS2,
    IA32_VMX_TRUE_ENTRY_CTLS, IA32_VMX_TRUE_EXIT_CTLS, IA32_VMX_TRUE_PINBASED_CTLS,
    IA32_VMX_TRUE_PROCBASED_CTLS, VMX_FAIL_FLAGS,
};
use super::*;
use crate::common::hwvirt;

// Guest-state fields not in `virt::vmcs`.
const GUEST_SEL: u64 = 0x0800; // + 2 * segment: ES CS SS DS FS GS LDTR TR
const GUEST_LIMIT: u64 = 0x4800;
const GUEST_AR: u64 = 0x4814;
const GUEST_BASE: u64 = 0x6806;
const GUEST_DEBUGCTL: u64 = 0x2802;
const GUEST_PAT: u64 = 0x2804;
const GUEST_PDPTE0: u64 = 0x280a; // + 2 * n
const HOST_PAT: u64 = 0x2c00;
const ENTRY_EXCEPTION_ERRCODE: u64 = 0x4018;
const ENTRY_INSTR_LEN: u64 = 0x401a;
const EXIT_INTR_INFO: u64 = 0x4404;
const EXIT_INTR_ERROR: u64 = 0x4406;
const IDT_VECTORING_INFO: u64 = 0x4408;
const IDT_VECTORING_ERRCODE: u64 = 0x440a;
const EXIT_INSTR_LEN: u64 = 0x440c;
const EXIT_INSTR_INFO: u64 = 0x440e;

// Controls not in `virt::vmcs`.
const PROC_IRQ_WINDOW: u32 = 1 << 2;
const PROC_TSC_OFFSET: u32 = 1 << 3;
const TSC_OFFSET_FIELD: u64 = 0x2010;
const PROC_CR3_LOAD: u32 = 1 << 15;
const PROC_CR3_STORE: u32 = 1 << 16;
/// MOV to/from CR8 exit. Without them (and with no TPR shadow) the guest's
/// CR8 is the host's own APIC TPR: a guest raising it masked the host's
/// timer and IPIs on that CPU.
const PROC_CR8_LOAD: u32 = 1 << 19;
const PROC_CR8_STORE: u32 = 1 << 20;
const PROC_MWAIT: u32 = 1 << 10;
/// RDPMC exits: the virtual PMU answers it (or #GP), never the host's
/// counters.
const PROC_RDPMC: u32 = 1 << 11;
const PROC_MONITOR: u32 = 1 << 29;
const PROC_UNCOND_IO: u32 = 1 << 24;
const PROC2_RDTSCP: u32 = 1 << 3;
const PROC2_INVPCID: u32 = 1 << 12;
const PROC2_XSAVES: u32 = 1 << 20;
const EXIT_SAVE_PAT: u32 = 1 << 18;
const EXIT_LOAD_PAT: u32 = 1 << 19;
const ENTRY_IA32E: u32 = 1 << 9;
const ENTRY_LOAD_PAT: u32 = 1 << 14;
/// Exit saves the guest's DR7 and IA32_DEBUGCTL into the VMCS, and entry
/// loads them from it. Without these two the guest ran on whatever DR7 the
/// host had left in the CPU, with the host's DR0-DR3 (the spine-slot
/// watchpoints), and its own writes to DR7 were lost at the next exit: a
/// guest Eclipse got `#DB`s for addresses it never armed and panicked.
const EXIT_SAVE_DEBUG: u32 = 1 << 2;
const ENTRY_LOAD_DEBUG: u32 = 1 << 2;

// Exit reasons.
const EXIT_EXCEPTION_NMI: u32 = 0;
const EXIT_EXT_INTR: u32 = 1;
const EXIT_TRIPLE_FAULT: u32 = 2;
const EXIT_IRQ_WINDOW: u32 = 7;
const EXIT_CPUID: u32 = 10;
const EXIT_RDPMC: u32 = 15;
const EXIT_GETSEC: u32 = 11;
const EXIT_HLT: u32 = 12;
const EXIT_INVD: u32 = 13;
const EXIT_VMCALL: u32 = 18;
const EXIT_VMCLEAR: u32 = 19;
const EXIT_VMXON: u32 = 27;
const EXIT_CR_ACCESS: u32 = 28;
const EXIT_IO: u32 = 30;
const EXIT_RDMSR: u32 = 31;
const EXIT_WRMSR: u32 = 32;
const EXIT_MWAIT: u32 = 36;
const EXIT_MONITOR: u32 = 39;
const EXIT_EPT_VIOLATION: u32 = 48;
const EXIT_INVEPT: u32 = 50;
const EXIT_INVVPID: u32 = 53;
const EXIT_XSETBV: u32 = 55;

/// [`Exit::Unhandled`] codes for failures of the VMX instructions
/// themselves (above any exit reason): `info` is the VM-instruction error.
pub const FAIL_VMPTRLD: u64 = 0x1_0000;
pub const FAIL_VMWRITE: u64 = 0x1_0001;
pub const FAIL_VMLAUNCH: u64 = 0x1_0002;

const CR0_PE: u64 = 1 << 0;
const CR0_PG: u64 = 1 << 31;
const CR4_VMXE: u64 = 1 << 13;
const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;

/// The guest's state between trips.
#[derive(Clone)]
struct State {
    /// ES CS SS DS FS GS LDTR TR, the VMCS's order.
    segs: [Segment; 8],
    gdt: DTable,
    idt: DTable,
    /// CR0 and CR4 as the guest sees them.
    cr0: u64,
    cr4: u64,
    cr2: u64,
    cr3: u64,
    cr8: u64,
    efer: u64,
    dr7: u64,
    debugctl: u64,
    pat: u64,
    sysenter: [u64; 3],
    interruptibility: u64,
    activity: u64,
    pending_dbg: u64,
    pdpte: [u64; 4],
    star: u64,
    lstar: u64,
    cstar: u64,
    sfmask: u64,
    kernel_gs_base: u64,
}

/// The controls this CPU allows, worked out once per vCPU.
#[derive(Clone, Copy)]
struct Controls {
    pin: u32,
    proc1: u32,
    proc2: u32,
    exit: u32,
    entry: u32,
    eptp: u64,
    invept_type: u64,
    cr0_fixed: (u64, u64),
    cr4_fixed: (u64, u64),
    /// IA32_VMX_BASIC bit 54: INS/OUTS exits say their address size and
    /// segment.
    insn_info: bool,
}

impl Controls {
    fn new(root: PhysAddr) -> Result<Self, VcpuError> {
        let true_ctls = rdmsr(IA32_VMX_BASIC) & (1 << 55) != 0;
        let cap = |plain: u32, tru: u32| rdmsr(if true_ctls { tru } else { plain });
        let pin = hwvirt::vmx_adjust(
            vmcs::PIN_EXT_INTR | vmcs::PIN_NMI,
            cap(IA32_VMX_PINBASED_CTLS, IA32_VMX_TRUE_PINBASED_CTLS),
        );
        let proc1 = hwvirt::vmx_adjust(
            vmcs::PROC_HLT
                | PROC_TSC_OFFSET
                | PROC_UNCOND_IO
                | PROC_MWAIT
                | PROC_RDPMC
                | PROC_MONITOR
                | PROC_CR8_LOAD
                | PROC_CR8_STORE
                | vmcs::PROC_SECONDARY,
            cap(IA32_VMX_PROCBASED_CTLS, IA32_VMX_TRUE_PROCBASED_CTLS),
        );
        let proc2 = hwvirt::vmx_adjust(
            vmcs::PROC2_EPT
                | vmcs::PROC2_UNRESTRICTED
                | PROC2_RDTSCP
                | PROC2_INVPCID
                | PROC2_XSAVES,
            rdmsr(IA32_VMX_PROCBASED_CTLS2),
        );
        let exit = hwvirt::vmx_adjust(
            vmcs::EXIT_HOST_64
                | EXIT_SAVE_DEBUG
                | vmcs::EXIT_SAVE_EFER
                | vmcs::EXIT_LOAD_EFER
                | EXIT_SAVE_PAT
                | EXIT_LOAD_PAT,
            cap(IA32_VMX_EXIT_CTLS, IA32_VMX_TRUE_EXIT_CTLS),
        );
        let entry = hwvirt::vmx_adjust(
            vmcs::ENTRY_LOAD_EFER | ENTRY_LOAD_PAT | ENTRY_LOAD_DEBUG,
            cap(IA32_VMX_ENTRY_CTLS, IA32_VMX_TRUE_ENTRY_CTLS),
        ) & !ENTRY_IA32E;
        // A real-mode reset vector and a guest-owned EFER need these.
        let needed2 = vmcs::PROC2_EPT | vmcs::PROC2_UNRESTRICTED;
        let cr8_exits = PROC_CR8_LOAD | PROC_CR8_STORE;
        if proc1 & vmcs::PROC_SECONDARY == 0
            || proc1 & cr8_exits != cr8_exits
            || proc2 & needed2 != needed2
            || exit & vmcs::EXIT_LOAD_EFER == 0
            || exit & vmcs::EXIT_SAVE_EFER == 0
            || entry & vmcs::ENTRY_LOAD_EFER == 0
            || exit & EXIT_SAVE_DEBUG == 0
            || entry & ENTRY_LOAD_DEBUG == 0
        {
            warn!(
                "[kvm] vcpu: VT-x lacks a control it needs: pin {:#x} proc {:#x} \
                 proc2 {:#x} exit {:#x} entry {:#x}",
                pin, proc1, proc2, exit, entry
            );
            return Err(VcpuError::Unsupported);
        }
        let ept_cap = rdmsr(IA32_VMX_EPT_VPID_CAP);
        let mt: u64 = if ept_cap & (1 << 14) != 0 { 6 } else { 0 };
        Ok(Controls {
            pin,
            proc1,
            proc2,
            exit,
            entry,
            eptp: root as u64 | mt | (3 << 3),
            invept_type: if ept_cap & (1 << 25) != 0 { 1 } else { 2 },
            cr0_fixed: (rdmsr(IA32_VMX_CR0_FIXED0), rdmsr(IA32_VMX_CR0_FIXED1)),
            cr4_fixed: (rdmsr(IA32_VMX_CR4_FIXED0), rdmsr(IA32_VMX_CR4_FIXED1)),
            insn_info: rdmsr(IA32_VMX_BASIC) & (1 << 54) != 0,
        })
    }

    /// CR0 bits VMX forces (on or off). PE and PG are free: unrestricted
    /// guest.
    fn cr0_mask(&self) -> u64 {
        let (f0, f1) = self.cr0_fixed;
        ((f0 & !(CR0_PE | CR0_PG)) | !f1) & 0xffff_ffff
    }

    fn cr4_mask(&self) -> u64 {
        let (f0, f1) = self.cr4_fixed;
        f0 | (!f1 & 0xffff_ffff)
    }

    fn real_cr0(&self, guest: u64) -> u64 {
        let (f0, f1) = self.cr0_fixed;
        (guest | (f0 & !(CR0_PE | CR0_PG))) & f1
    }

    fn real_cr4(&self, guest: u64) -> u64 {
        let (f0, f1) = self.cr4_fixed;
        (guest | f0) & f1
    }
}

pub(super) struct Vmx {
    vmcs: PhysFrame,
    ctl: Controls,
    st: State,
    pub(super) rsp: u64,
    pub(super) rip: u64,
    pub(super) rflags: u64,
    /// The length of the instruction that caused the last exit.
    exit_len: u64,
    /// An event to deliver on the next entry: (interruption info, error
    /// code, instruction length).
    pub(super) event: Option<(u32, u32, u32)>,
    /// Exit as soon as the guest can take an interrupt.
    pub(super) irq_window: bool,
    /// TSC_OFFSET (with "use TSC offsetting").
    tsc_offset: u64,
}

extern "C" {
    /// Load the guest GPRs from `gprs`, `VMLAUNCH`, and on the exit store
    /// them back. Returns 0 after a VM exit, 1 when VMLAUNCH itself failed.
    fn eclipse_vmx_run(gprs: *mut Gprs) -> u64;
}

// HOST_RSP and HOST_RIP are written here, so the exit lands on label 1 with
// this exact stack: [rsp] = the Gprs pointer.
core::arch::global_asm!(
    "
    .global eclipse_vmx_run
eclipse_vmx_run:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    push rdi
    mov rax, 0x6c14
    vmwrite rax, rsp
    lea rcx, [rip + 1f]
    mov rax, 0x6c16
    vmwrite rax, rcx
    mov rax, [rdi + 112]
    mov rbx, [rdi + 0]
    mov rcx, [rdi + 8]
    mov rdx, [rdi + 16]
    mov rsi, [rdi + 24]
    mov rbp, [rdi + 40]
    mov r8,  [rdi + 48]
    mov r9,  [rdi + 56]
    mov r10, [rdi + 64]
    mov r11, [rdi + 72]
    mov r12, [rdi + 80]
    mov r13, [rdi + 88]
    mov r14, [rdi + 96]
    mov r15, [rdi + 104]
    mov rdi, [rdi + 32]
    vmlaunch
    pop rdi
    mov eax, 1
    jmp 2f
1:
    push rdi
    mov rdi, [rsp + 8]
    mov [rdi + 112], rax
    mov [rdi + 0], rbx
    mov [rdi + 8], rcx
    mov [rdi + 16], rdx
    mov [rdi + 24], rsi
    mov [rdi + 40], rbp
    mov [rdi + 48], r8
    mov [rdi + 56], r9
    mov [rdi + 64], r10
    mov [rdi + 72], r11
    mov [rdi + 80], r12
    mov [rdi + 88], r13
    mov [rdi + 96], r14
    mov [rdi + 104], r15
    pop rax
    mov [rdi + 32], rax
    pop rdi
    xor eax, eax
2:
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret
"
);

unsafe fn vmptr(op: &str, pa: u64) -> bool {
    let p: u64 = pa;
    let flags: u64;
    match op {
        "vmptrld" => core::arch::asm!(
            "vmptrld [{p}]", "pushfq", "pop {fl}",
            p = in(reg) &p, fl = lateout(reg) flags,
        ),
        _ => core::arch::asm!(
            "vmclear [{p}]", "pushfq", "pop {fl}",
            p = in(reg) &p, fl = lateout(reg) flags,
        ),
    }
    flags & VMX_FAIL_FLAGS == 0
}

impl Vmx {
    pub(super) fn new(root: PhysAddr, revision: u32) -> Result<Self, VcpuError> {
        let ctl = Controls::new(root)?;
        let vmcs = PhysFrame::new_zero().ok_or(VcpuError::NoMemory)?;
        unsafe {
            (phys_to_virt(vmcs.paddr()) as *mut u32).write_volatile(revision);
            // Launch state "clear"; VMCLEAR needs VMX on on this CPU, which
            // `Vcpu::new` just made sure of.
            let ok = x86_64::instructions::interrupts::without_interrupts(|| {
                vmptr("vmclear", vmcs.paddr() as u64)
            });
            if !ok {
                warn!("[kvm] vcpu: VMCLEAR of a new VMCS failed");
                return Err(VcpuError::Unsupported);
            }
        }
        Ok(Vmx {
            vmcs,
            ctl,
            st: State {
                segs: [Segment::default(); 8],
                gdt: DTable::default(),
                idt: DTable::default(),
                cr0: 0,
                cr4: 0,
                cr2: 0,
                cr3: 0,
                cr8: 0,
                efer: 0,
                dr7: 0x400,
                debugctl: 0,
                pat: 0x0007_0406_0007_0406,
                sysenter: [0; 3],
                interruptibility: 0,
                activity: 0,
                pending_dbg: 0,
                pdpte: [0; 4],
                star: 0,
                lstar: 0,
                cstar: 0,
                sfmask: 0,
                kernel_gs_base: 0,
            },
            rsp: 0,
            rip: 0,
            rflags: 2,
            exit_len: 0,
            event: None,
            irq_window: false,
            tsc_offset: 0,
        })
    }

    pub(super) fn cr8(&self) -> u64 {
        self.st.cr8
    }

    pub(super) fn set_cr8(&mut self, v: u64) {
        self.st.cr8 = v & 0xf;
    }

    pub(super) fn get_sregs(&self) -> Sregs {
        let s = &self.st;
        Sregs {
            es: s.segs[0],
            cs: s.segs[1],
            ss: s.segs[2],
            ds: s.segs[3],
            fs: s.segs[4],
            gs: s.segs[5],
            ldt: s.segs[6],
            tr: s.segs[7],
            gdt: s.gdt,
            idt: s.idt,
            cr0: s.cr0,
            cr2: s.cr2,
            cr3: s.cr3,
            cr4: s.cr4,
            cr8: s.cr8,
            efer: s.efer,
            ..Sregs::default()
        }
    }

    pub(super) fn set_sregs(&mut self, r: &Sregs) {
        let s = &mut self.st;
        s.segs = [r.es, r.cs, r.ss, r.ds, r.fs, r.gs, r.ldt, r.tr];
        s.gdt = r.gdt;
        s.idt = r.idt;
        s.cr0 = r.cr0;
        s.cr2 = r.cr2;
        s.cr3 = r.cr3;
        s.cr4 = r.cr4;
        s.cr8 = r.cr8;
        s.efer = r.efer;
        // PAE paging outside long mode: the PDPTEs come from the VMCS, not
        // from memory, on entry. Set by user space only while the guest
        // has paging off in practice (QEMU's reset); a guest that turns
        // PAE paging on itself has the CPU load them.
        s.pdpte = [0; 4];
    }

    pub(super) fn get_msr(&self, msr: u32) -> Option<u64> {
        let s = &self.st;
        Some(match msr {
            MSR_EFER => s.efer,
            MSR_STAR => s.star,
            MSR_LSTAR => s.lstar,
            MSR_CSTAR => s.cstar,
            MSR_SFMASK => s.sfmask,
            MSR_KERNEL_GS_BASE => s.kernel_gs_base,
            MSR_SYSENTER_CS => s.sysenter[0],
            MSR_SYSENTER_ESP => s.sysenter[1],
            MSR_SYSENTER_EIP => s.sysenter[2],
            MSR_FS_BASE => s.segs[4].base,
            MSR_GS_BASE => s.segs[5].base,
            MSR_PAT => s.pat,
            MSR_DEBUGCTL => s.debugctl,
            _ => return None,
        })
    }

    pub(super) fn set_msr(&mut self, msr: u32, v: u64) -> bool {
        let s = &mut self.st;
        match msr {
            MSR_EFER => {
                // LMA follows LME while paging is on, as a WRMSR would
                // leave it (a guest may not change LME with paging on).
                s.efer = v & !EFER_LMA | (s.efer & EFER_LMA);
                if s.cr0 & CR0_PG == 0 {
                    s.efer &= !EFER_LMA;
                }
            }
            MSR_STAR => s.star = v,
            MSR_LSTAR => s.lstar = v,
            MSR_CSTAR => s.cstar = v,
            MSR_SFMASK => s.sfmask = v,
            MSR_KERNEL_GS_BASE => s.kernel_gs_base = v,
            MSR_SYSENTER_CS => s.sysenter[0] = v,
            MSR_SYSENTER_ESP => s.sysenter[1] = v,
            MSR_SYSENTER_EIP => s.sysenter[2] = v,
            MSR_FS_BASE => s.segs[4].base = v,
            MSR_GS_BASE => s.segs[5].base = v,
            MSR_PAT => s.pat = v,
            // Only the bits a guest may use without LBR/BTS support.
            MSR_DEBUGCTL => s.debugctl = v & 0x3,
            _ => return false,
        }
        true
    }

    /// Move RIP past the instruction of the last exit (and out of any
    /// STI / MOV SS shadow, as executing it would).
    pub(super) fn skip(&mut self) {
        self.rip = self.rip.wrapping_add(self.exit_len);
        self.st.interruptibility &= !0x3;
    }

    pub(super) fn event_pending(&self) -> bool {
        self.event.is_some()
    }

    pub(super) fn inject_irq(&mut self, vector: u8) {
        self.event = Some((vector as u32 | (1 << 31), 0, 0));
    }

    /// The guest is still in an NMI handler (VM entry refuses another).
    pub(super) fn nmi_blocked(&self) -> bool {
        self.st.interruptibility & 8 != 0
    }

    pub(super) fn inject_nmi(&mut self) {
        self.event = Some((2 | (2 << 8) | (1 << 31), 0, 0));
    }

    pub(super) fn shadow(&self) -> u8 {
        (self.st.interruptibility & 3) as u8
    }

    pub(super) fn set_tsc_offset(&mut self, off: u64) {
        self.tsc_offset = off;
    }

    pub(super) fn set_shadow(&mut self, shadow: u8) {
        self.st.interruptibility = (self.st.interruptibility & !3) | (shadow as u64 & 3);
    }

    pub(super) fn inject_exception(&mut self, vector: u8, error: Option<u32>) {
        let mut info = vector as u32 | (3 << 8) | (1 << 31);
        // No error code in real mode.
        let error = error.filter(|_| self.st.cr0 & CR0_PE != 0);
        if error.is_some() {
            info |= 1 << 11;
        }
        self.event = Some((info, error.unwrap_or(0), 0));
    }

    unsafe fn write_guest(&mut self) -> Result<(), u64> {
        let c = &self.ctl;
        let s = &self.st;
        let entry = if s.efer & EFER_LMA != 0 {
            c.entry | ENTRY_IA32E
        } else {
            c.entry
        };
        let (info, err, len) = self.event.take().unwrap_or((0, 0, 0));
        for (f, v) in [
            (vmcs::PIN_CONTROLS, c.pin as u64),
            (
                vmcs::PROC_CONTROLS,
                (c.proc1 | if self.irq_window { PROC_IRQ_WINDOW } else { 0 }) as u64,
            ),
            (vmcs::PROC_CONTROLS2, c.proc2 as u64),
            (vmcs::EXIT_CONTROLS, c.exit as u64),
            (vmcs::ENTRY_CONTROLS, entry as u64),
            (
                vmcs::EXCEPTION_BITMAP,
                (if super::super::virt::force_emulation_prefix() {
                    1 << 6
                } else {
                    0
                }) | if super::super::virt::vmware_backdoor() {
                    1 << 13
                } else {
                    0
                },
            ),
            (vmcs::CR3_TARGET_COUNT, 0),
            (TSC_OFFSET_FIELD, self.tsc_offset),
            (vmcs::EXIT_MSR_STORE_COUNT, 0),
            (vmcs::EXIT_MSR_LOAD_COUNT, 0),
            (vmcs::ENTRY_MSR_LOAD_COUNT, 0),
            (vmcs::ENTRY_INTR_INFO, info as u64),
            (ENTRY_EXCEPTION_ERRCODE, err as u64),
            (ENTRY_INSTR_LEN, len as u64),
            (vmcs::CR0_MASK, c.cr0_mask()),
            (vmcs::CR4_MASK, c.cr4_mask()),
            (vmcs::CR0_SHADOW, s.cr0),
            (vmcs::CR4_SHADOW, s.cr4),
            (vmcs::EPT_POINTER, c.eptp),
            (vmcs::LINK_POINTER, u64::MAX),
            (HOST_PAT, rdmsr(MSR_PAT)),
            (vmcs::GUEST_CR0, c.real_cr0(s.cr0)),
            (vmcs::GUEST_CR3, s.cr3),
            (vmcs::GUEST_CR4, c.real_cr4(s.cr4)),
            (vmcs::GUEST_EFER, s.efer),
            (GUEST_PAT, s.pat),
            (GUEST_DEBUGCTL, s.debugctl),
            (vmcs::GUEST_DR7, s.dr7),
            (vmcs::GUEST_RSP, self.rsp),
            (vmcs::GUEST_RIP, self.rip),
            (vmcs::GUEST_RFLAGS, self.rflags | 2),
            (vmcs::GUEST_PENDING_DBG, s.pending_dbg),
            (vmcs::GUEST_INTERRUPTIBILITY, s.interruptibility),
            (vmcs::GUEST_ACTIVITY, s.activity),
            (vmcs::GUEST_SYSENTER_CS, s.sysenter[0]),
            (vmcs::GUEST_SYSENTER_ESP, s.sysenter[1]),
            (vmcs::GUEST_SYSENTER_EIP, s.sysenter[2]),
            (vmcs::GUEST_GDTR_BASE, s.gdt.base),
            (vmcs::GUEST_GDTR_LIMIT, s.gdt.limit as u64),
            (vmcs::GUEST_IDTR_BASE, s.idt.base),
            (vmcs::GUEST_IDTR_LIMIT, s.idt.limit as u64),
        ] {
            vmwrite(f, v)?;
        }
        for (i, seg) in s.segs.iter().enumerate() {
            let i = i as u64 * 2;
            let ar = if seg.unusable != 0 || seg.present == 0 {
                1 << 16
            } else {
                seg.ar() as u64
            };
            vmwrite(GUEST_SEL + i, seg.selector as u64)?;
            vmwrite(GUEST_LIMIT + i, seg.limit as u64)?;
            vmwrite(GUEST_AR + i, ar)?;
            vmwrite(GUEST_BASE + i, seg.base)?;
        }
        for (i, &p) in s.pdpte.iter().enumerate() {
            vmwrite(GUEST_PDPTE0 + 2 * i as u64, p)?;
        }
        Ok(())
    }

    /// The guest's DR7 (in the VMCS while it runs).
    pub(super) fn dr7(&self) -> u64 {
        self.st.dr7
    }

    pub(super) fn set_dr7(&mut self, dr7: u64) {
        self.st.dr7 = dr7;
    }

    unsafe fn read_guest(&mut self) {
        let c = self.ctl;
        let s = &mut self.st;
        let visible = |real: u64, shadow: u64, mask: u64| (real & !mask) | (shadow & mask);
        s.cr0 = visible(vmread(vmcs::GUEST_CR0), s.cr0, c.cr0_mask());
        s.cr4 = visible(vmread(vmcs::GUEST_CR4), s.cr4, c.cr4_mask());
        s.cr3 = vmread(vmcs::GUEST_CR3);
        s.efer = vmread(vmcs::GUEST_EFER);
        s.pat = vmread(GUEST_PAT);
        s.debugctl = vmread(GUEST_DEBUGCTL);
        s.dr7 = vmread(vmcs::GUEST_DR7);
        s.pending_dbg = vmread(vmcs::GUEST_PENDING_DBG);
        s.interruptibility = vmread(vmcs::GUEST_INTERRUPTIBILITY);
        s.activity = vmread(vmcs::GUEST_ACTIVITY);
        s.sysenter = [
            vmread(vmcs::GUEST_SYSENTER_CS),
            vmread(vmcs::GUEST_SYSENTER_ESP),
            vmread(vmcs::GUEST_SYSENTER_EIP),
        ];
        s.gdt.base = vmread(vmcs::GUEST_GDTR_BASE);
        s.gdt.limit = vmread(vmcs::GUEST_GDTR_LIMIT) as u16;
        s.idt.base = vmread(vmcs::GUEST_IDTR_BASE);
        s.idt.limit = vmread(vmcs::GUEST_IDTR_LIMIT) as u16;
        for (i, seg) in s.segs.iter_mut().enumerate() {
            let i = i as u64 * 2;
            let ar = vmread(GUEST_AR + i) as u32;
            let mut x = Segment::from_ar(
                vmread(GUEST_BASE + i),
                vmread(GUEST_LIMIT + i) as u32,
                vmread(GUEST_SEL + i) as u16,
                ar & 0xffff,
            );
            if ar & (1 << 16) != 0 {
                x.unusable = 1;
                x.present = 0;
            }
            *seg = x;
        }
        let pae_paging = s.cr0 & CR0_PG != 0 && s.cr4 & (1 << 5) != 0 && s.efer & EFER_LMA == 0;
        if pae_paging {
            for (i, p) in s.pdpte.iter_mut().enumerate() {
                *p = vmread(GUEST_PDPTE0 + 2 * i as u64);
            }
        }
        self.rsp = vmread(vmcs::GUEST_RSP);
        self.rip = vmread(vmcs::GUEST_RIP);
        self.rflags = vmread(vmcs::GUEST_RFLAGS);
        self.exit_len = vmread(EXIT_INSTR_LEN);
        // An event the exit interrupted (an exception whose delivery hit
        // an EPT fault, say) is delivered again on the next entry.
        let idt = vmread(IDT_VECTORING_INFO) as u32;
        if idt & (1 << 31) != 0 {
            self.event = Some((
                idt & !(1 << 12),
                vmread(IDT_VECTORING_ERRCODE) as u32,
                self.exit_len as u32,
            ));
        }
    }

    /// The syscall MSRs: (host values) after putting the guest's in.
    unsafe fn swap_in_msrs(&self) -> [u64; 5] {
        let s = &self.st;
        let mut host = [0; 5];
        for (i, &(msr, v)) in [
            (MSR_STAR, s.star),
            (MSR_LSTAR, s.lstar),
            (MSR_CSTAR, s.cstar),
            (MSR_SFMASK, s.sfmask),
            (MSR_KERNEL_GS_BASE, s.kernel_gs_base),
        ]
        .iter()
        .enumerate()
        {
            host[i] = rdmsr(msr);
            wrmsr(msr, v);
        }
        host
    }

    unsafe fn swap_out_msrs(&mut self, host: [u64; 5]) {
        let msrs = [
            MSR_STAR,
            MSR_LSTAR,
            MSR_CSTAR,
            MSR_SFMASK,
            MSR_KERNEL_GS_BASE,
        ];
        let mut guest = [0; 5];
        for (i, &m) in msrs.iter().enumerate() {
            guest[i] = rdmsr(m);
            wrmsr(m, host[i]);
        }
        let s = &mut self.st;
        s.star = guest[0];
        s.lstar = guest[1];
        s.cstar = guest[2];
        s.sfmask = guest[3];
        s.kernel_gs_base = guest[4];
    }

    /// One trip into the guest. Interrupts are off (the caller's).
    pub(super) fn enter(&mut self, gprs: &mut Gprs, flush: bool) -> Raw {
        let pa = self.vmcs.paddr() as u64;
        unsafe {
            if !vmptr("vmptrld", pa) {
                return Raw::Done(Exit::Unhandled {
                    code: FAIL_VMPTRLD,
                    info: 0,
                });
            }
            if flush {
                let desc: [u64; 2] = [self.ctl.eptp, 0];
                core::arch::asm!(
                    "invept {t}, [{d}]",
                    t = in(reg) self.ctl.invept_type,
                    d = in(reg) &desc,
                );
            }
            let r = self.trip(gprs);
            vmptr("vmclear", pa);
            r
        }
    }

    unsafe fn trip(&mut self, gprs: &mut Gprs) -> Raw {
        let host = match virt::vmx_write_host() {
            Ok(h) => h,
            Err(f) => {
                return Raw::Done(Exit::Unhandled {
                    code: FAIL_VMWRITE,
                    info: f,
                })
            }
        };
        let saved_event = self.event;
        if let Err(f) = self.write_guest() {
            return Raw::Done(Exit::Unhandled {
                code: FAIL_VMWRITE,
                info: f,
            });
        }
        let host_msrs = self.swap_in_msrs();
        let host_cr2: u64;
        core::arch::asm!("mov {}, cr2", out(reg) host_cr2, options(nomem, nostack));
        core::arch::asm!("mov cr2, {}", in(reg) self.st.cr2, options(nomem, nostack));
        let failed = eclipse_vmx_run(gprs);
        let guest_cr2: u64;
        core::arch::asm!("mov {}, cr2", out(reg) guest_cr2, options(nomem, nostack));
        core::arch::asm!("mov cr2, {}", in(reg) host_cr2, options(nomem, nostack));
        self.swap_out_msrs(host_msrs);
        virt::vmx_restore_host(&host);
        if failed != 0 {
            self.event = saved_event;
            return Raw::Done(Exit::Unhandled {
                code: FAIL_VMLAUNCH,
                info: vmread(vmcs::VM_INSTRUCTION_ERROR),
            });
        }
        self.st.cr2 = guest_cr2;
        self.read_guest();
        self.decode(gprs)
    }

    unsafe fn decode(&mut self, gprs: &mut Gprs) -> Raw {
        let reason = vmread(vmcs::EXIT_REASON);
        let qual = vmread(vmcs::EXIT_QUALIFICATION);
        if reason & (1 << 31) != 0 {
            // The entry failed on the guest state (33) or MSR loading (34).
            return Raw::Done(Exit::Unhandled {
                code: reason,
                info: qual,
            });
        }
        match reason as u32 & 0xffff {
            EXIT_EXT_INTR => Raw::Done(Exit::Interrupt),
            EXIT_IRQ_WINDOW => Raw::Window,
            EXIT_EXCEPTION_NMI => {
                let info = vmread(EXIT_INTR_INFO) as u32;
                if (info >> 8) & 7 == 2 {
                    // A host NMI: hand it to the host's own handler.
                    core::arch::asm!("int 2");
                    Raw::Done(Exit::Interrupt)
                } else if info & 0xff == 6 {
                    Raw::Done(Exit::Ud)
                } else if info & 0xff == 13 {
                    Raw::Done(Exit::Gp {
                        error: vmread(EXIT_INTR_ERROR) as u32,
                    })
                } else {
                    Raw::Done(Exit::Unhandled {
                        code: reason,
                        info: info as u64,
                    })
                }
            }
            EXIT_TRIPLE_FAULT => Raw::Done(Exit::Shutdown),
            EXIT_CPUID => Raw::Cpuid,
            EXIT_RDPMC => Raw::Rdpmc,
            EXIT_HLT => {
                self.skip();
                Raw::Done(Exit::Hlt)
            }
            EXIT_INVD => {
                self.skip();
                Raw::Again
            }
            EXIT_RDMSR => Raw::Rdmsr,
            EXIT_WRMSR => Raw::Wrmsr,
            EXIT_XSETBV => Raw::Xsetbv,
            EXIT_VMCALL => Raw::Hypercall,
            EXIT_GETSEC
            | EXIT_VMCLEAR..=EXIT_VMXON
            | EXIT_MWAIT
            | EXIT_MONITOR
            | EXIT_INVEPT
            | EXIT_INVVPID => Raw::Ud,
            EXIT_IO => {
                let size = match qual & 7 {
                    0 => 1,
                    1 => 2,
                    _ => 4,
                };
                let out = qual & (1 << 3) == 0;
                if qual & (1 << 4) != 0 {
                    // INS / OUTS: the caller moves the data.
                    let (addr_size, seg) = if self.ctl.insn_info {
                        let info = vmread(EXIT_INSTR_INFO);
                        let a = match (info >> 7) & 7 {
                            0 => 2,
                            1 => 4,
                            _ => 8,
                        };
                        (a, ((info >> 15) & 7) as u8)
                    } else {
                        let cs = &self.st.segs[1];
                        let a = if self.st.efer & EFER_LMA != 0 && cs.l != 0 {
                            8
                        } else if cs.db != 0 {
                            4
                        } else {
                            2
                        };
                        (a, 3)
                    };
                    return Raw::Done(Exit::StringIo {
                        port: (qual >> 16) as u16,
                        size,
                        out,
                        rep: qual & (1 << 5) != 0,
                        addr_size,
                        seg,
                        len: self.exit_len as u8,
                    });
                }
                let value = (gprs.rax & 0xffff_ffff) as u32;
                self.skip();
                Raw::Done(Exit::Io {
                    port: (qual >> 16) as u16,
                    size,
                    out,
                    value,
                })
            }
            EXIT_EPT_VIOLATION => {
                let access = if qual & 2 != 0 {
                    MMUFlags::READ | MMUFlags::WRITE
                } else if qual & 4 != 0 {
                    MMUFlags::EXECUTE
                } else {
                    MMUFlags::READ
                };
                Raw::Done(Exit::Fault {
                    gpa: vmread(vmcs::GUEST_PHYS_ADDR),
                    access,
                })
            }
            EXIT_CR_ACCESS => self.cr_access(gprs, qual, reason),
            _ => Raw::Done(Exit::Unhandled {
                code: reason,
                info: qual,
            }),
        }
    }

    /// MOV to/from a control register, CLTS, LMSW: only the forced bits of
    /// CR0/CR4, every CR8 access (the guest's TPR lives in `st.cr8`), and
    /// CR3 on CPUs that cannot stop CR3 exits come here.
    fn cr_access(&mut self, gprs: &mut Gprs, qual: u64, reason: u64) -> Raw {
        let cr = qual & 0xf;
        let kind = (qual >> 4) & 3;
        let reg = ((qual >> 8) & 0xf) as usize;
        match kind {
            0 => {
                // MOV to CR.
                let v = self.gpr(gprs, reg);
                let ok = match cr {
                    0 => self.write_cr0(v),
                    3 => {
                        self.st.cr3 = v;
                        true
                    }
                    4 => self.write_cr4(v),
                    8 => {
                        self.st.cr8 = v & 0xf;
                        true
                    }
                    _ => false,
                };
                if ok {
                    self.skip();
                } else {
                    self.inject_exception(13, Some(0));
                }
                Raw::Again
            }
            1 => {
                // MOV from CR.
                let v = match cr {
                    3 => self.st.cr3,
                    8 => self.st.cr8,
                    _ => {
                        return Raw::Done(Exit::Unhandled {
                            code: reason,
                            info: qual,
                        })
                    }
                };
                self.set_gpr(gprs, reg, v);
                self.skip();
                Raw::Again
            }
            2 => {
                // CLTS.
                self.st.cr0 &= !(1 << 3);
                self.skip();
                Raw::Again
            }
            _ => {
                // LMSW: the low 4 bits of CR0; PE can be set, not cleared.
                let src = (qual >> 16) & 0xf;
                let v = (self.st.cr0 & !0xe) | (src & 0xf) | (self.st.cr0 & CR0_PE);
                if self.write_cr0(v) {
                    self.skip();
                } else {
                    self.inject_exception(13, Some(0));
                }
                Raw::Again
            }
        }
    }

    fn write_cr0(&mut self, v: u64) -> bool {
        // Reserved bits, PG without PE, NW without CD.
        if v >> 32 != 0
            || (v & CR0_PG != 0 && v & CR0_PE == 0)
            || (v & (1 << 29) != 0 && v & (1 << 30) == 0)
        {
            return false;
        }
        let s = &mut self.st;
        let paging_on = s.cr0 & CR0_PG == 0 && v & CR0_PG != 0;
        let paging_off = s.cr0 & CR0_PG != 0 && v & CR0_PG == 0;
        if paging_on && s.efer & EFER_LME != 0 {
            if s.cr4 & (1 << 5) == 0 {
                return false;
            }
            s.efer |= EFER_LMA;
        }
        if paging_off {
            s.efer &= !EFER_LMA;
        }
        s.cr0 = v;
        true
    }

    fn write_cr4(&mut self, v: u64) -> bool {
        // No nested VMX for guests; bits this CPU lacks are reserved.
        if v & CR4_VMXE != 0 || self.ctl.real_cr4(v) != v | self.ctl.cr4_fixed.0 {
            return false;
        }
        self.st.cr4 = v;
        true
    }

    fn gpr(&self, g: &Gprs, n: usize) -> u64 {
        match n {
            0 => g.rax,
            1 => g.rcx,
            2 => g.rdx,
            3 => g.rbx,
            4 => self.rsp,
            5 => g.rbp,
            6 => g.rsi,
            7 => g.rdi,
            8 => g.r8,
            9 => g.r9,
            10 => g.r10,
            11 => g.r11,
            12 => g.r12,
            13 => g.r13,
            14 => g.r14,
            _ => g.r15,
        }
    }

    fn set_gpr(&mut self, g: &mut Gprs, n: usize, v: u64) {
        match n {
            0 => g.rax = v,
            1 => g.rcx = v,
            2 => g.rdx = v,
            3 => g.rbx = v,
            4 => self.rsp = v,
            5 => g.rbp = v,
            6 => g.rsi = v,
            7 => g.rdi = v,
            8 => g.r8 = v,
            9 => g.r9 = v,
            10 => g.r10 = v,
            11 => g.r11 = v,
            12 => g.r12 = v,
            13 => g.r13 = v,
            14 => g.r14 = v,
            _ => g.r15 = v,
        }
    }
}

unsafe fn wrmsr(msr: u32, v: u64) {
    x86_64::registers::model_specific::Msr::new(msr).write(v);
}

#[allow(dead_code)]
const _UNUSED: u32 = PROC_CR3_LOAD | PROC_CR3_STORE;
