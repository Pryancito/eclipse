//! A virtual CPU on x86_64: the state of one guest CPU and the world switch
//! into it, for `/dev/kvm` (phase 3 of "Plan: KVM en Eclipse OS").
//!
//! The register layouts are Linux's KVM ABI (`struct kvm_regs`,
//! `struct kvm_sregs`, `struct kvm_segment`), so the `/dev/kvm` ioctls copy
//! them as they are.
//!
//! What a guest does that the kernel answers itself -- CPUID, the MSRs, XSETBV
//! -- is handled inside [`Vcpu::run`]. What user space (QEMU) must answer --
//! port I/O, HLT, a second-stage fault -- comes back as an [`Exit`]. A host
//! interrupt comes back as [`Exit::Interrupt`] once it has been taken, so the
//! caller can reschedule and look for signals.
//!
//! Guest FPU: the user thread's registers were saved on its way into the
//! kernel and the kernel uses none, so the guest's area is loaded right
//! before entry and saved right after, and the CPU is told its registers no
//! longer match any thread's area (`trapframe::fp_registers_clobbered`).
//!
//! AMD (SVM): the VMCB holds most of the state; VMSAVE/VMLOAD switch the
//! segment state VMRUN leaves alone (FS/GS/TR/LDTR, KernelGsBase, the syscall
//! MSRs). Intel (VMX): see [`vmx`].

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::convert::TryInto;

use super::virt::{enable_this_cpu, rdmsr, support};
use crate::common::hwvirt::HwVirt;
use crate::common::stage2::GuestTlb;
use crate::mem::{phys_to_virt, PhysFrame};
use crate::{MMUFlags, PhysAddr};

/// `struct kvm_regs`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Regs {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
}

/// `struct kvm_segment`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub base: u64,
    pub limit: u32,
    pub selector: u16,
    pub type_: u8,
    pub present: u8,
    pub dpl: u8,
    pub db: u8,
    pub s: u8,
    pub l: u8,
    pub g: u8,
    pub avl: u8,
    pub unusable: u8,
    pub padding: u8,
}

impl Segment {
    /// The access-rights word both VMX (bits 0..15 of the AR field, with
    /// "unusable" at 16) and SVM (packed into 12 bits) are made from.
    fn ar(&self) -> u32 {
        (self.type_ as u32 & 0xf)
            | (self.s as u32 & 1) << 4
            | (self.dpl as u32 & 3) << 5
            | (self.present as u32 & 1) << 7
            | (self.avl as u32 & 1) << 12
            | (self.l as u32 & 1) << 13
            | (self.db as u32 & 1) << 14
            | (self.g as u32 & 1) << 15
    }

    fn from_ar(base: u64, limit: u32, selector: u16, ar: u32) -> Self {
        let present = (ar >> 7) & 1;
        Segment {
            base,
            limit,
            selector,
            type_: (ar & 0xf) as u8,
            s: ((ar >> 4) & 1) as u8,
            dpl: ((ar >> 5) & 3) as u8,
            present: present as u8,
            avl: ((ar >> 12) & 1) as u8,
            l: ((ar >> 13) & 1) as u8,
            db: ((ar >> 14) & 1) as u8,
            g: ((ar >> 15) & 1) as u8,
            unusable: (present == 0) as u8,
            padding: 0,
        }
    }
}

/// `struct kvm_dtable`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct DTable {
    pub base: u64,
    pub limit: u16,
    pub padding: [u16; 3],
}

/// `struct kvm_sregs`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Sregs {
    pub cs: Segment,
    pub ds: Segment,
    pub es: Segment,
    pub fs: Segment,
    pub gs: Segment,
    pub ss: Segment,
    pub tr: Segment,
    pub ldt: Segment,
    pub gdt: DTable,
    pub idt: DTable,
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub cr8: u64,
    pub efer: u64,
    pub apic_base: u64,
    pub interrupt_bitmap: [u64; 4],
}

/// `struct kvm_cpuid_entry2`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct CpuidEntry {
    pub function: u32,
    pub index: u32,
    pub flags: u32,
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
    pub padding: [u32; 3],
}

/// `KVM_CPUID_FLAG_SIGNIFCANT_INDEX`: the entry is for one `index` (ECX).
pub const CPUID_FLAG_SIGNIFICANT_INDEX: u32 = 1;

/// Why [`Vcpu::run`] came back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// `in` or `out` of `size` bytes on `port` (not a string instruction).
    /// For `out`, `value` is the data; for `in`, user space supplies it and
    /// [`Vcpu::complete_in`] puts it in the guest's RAX. RIP is already past
    /// the instruction.
    Io {
        port: u16,
        size: u8,
        out: bool,
        value: u32,
    },
    /// INS / OUTS (with or without REP): the caller emulates it -- moves
    /// the data between guest memory and user space, updates RSI/RDI/RCX
    /// and RIP (`len` is the instruction's length). RIP still points at it.
    StringIo {
        port: u16,
        size: u8,
        out: bool,
        rep: bool,
        /// Address size in bytes: 2, 4 or 8.
        addr_size: u8,
        /// The segment of the source of OUTS (0 ES, 1 CS, 2 SS, 3 DS, 4 FS,
        /// 5 GS); INS always writes through ES.
        seg: u8,
        len: u8,
    },
    /// HLT. RIP is already past it.
    Hlt,
    /// The guest can take an interrupt now, and user space asked to be told
    /// ([`Vcpu::set_window_request`]).
    InterruptWindow,
    /// A second-stage fault: memory to map (the caller asks the guest's
    /// VMAR) or, when nothing is mapped there, MMIO.
    Fault { gpa: u64, access: MMUFlags },
    /// A host interrupt arrived (and has been taken): go back in when ready.
    Interrupt,
    /// The guest triple-faulted.
    Shutdown,
    /// The guest wrote a KVM paravirtual clock MSR ([`pv_clock_msr`]):
    /// the value is stored (and RIP past the WRMSR), the caller fills the
    /// guest memory it names.
    ClockMsr { msr: u32, value: u64 },
    /// RDMSR (`write` none) or WRMSR of an x2APIC register (0x800-0x8ff):
    /// the caller's local APIC answers, then [`Vcpu::finish_msr_read`],
    /// [`Vcpu::finish_msr_write`] or [`Vcpu::fail_msr`]. RIP is still at
    /// the instruction.
    X2apicMsr { msr: u32, write: Option<u64> },
    /// `mov to CR4` (AMD-V, where CR4 writes are intercepted to check them
    /// against the guest's CPUID): the caller decodes the instruction at
    /// RIP and calls [`Vcpu::write_cr4`].
    Cr4Write,
    /// A #GP (error code `error`), intercepted only with
    /// `kvm.enable_vmware_backdoor`; RDPMC on AMD-V too. The caller looks
    /// for a backdoor access at RIP (still at the instruction), or gives
    /// the guest its #GP.
    Gp { error: u32 },
    /// A #UD, intercepted only with `kvm.force_emulation_prefix`: the
    /// caller looks for the prefix at RIP (still at the instruction) and
    /// emulates, or gives the guest its #UD ([`Vcpu::queue_exception`]).
    Ud,
    /// RDMSR (`write` none) or WRMSR of a Hyper-V MSR (0x40000000 -
    /// 0x400000ff): answered as [`Exit::X2apicMsr`] is. RIP is still at
    /// the instruction.
    HvMsr { msr: u32, write: Option<u64> },
    /// VMCALL / VMMCALL while Hyper-V hypercalls are on
    /// ([`Vcpu::set_hv_hypercalls`]): the caller does it and puts the
    /// result in RAX (EDX:EAX outside long mode). RIP is past it.
    HvHypercall,
    /// VMRUN by a guest using SVM (EFER.SVME): the caller reads the VMCB
    /// at RAX and calls [`Vcpu::nested_vmrun`]. RIP is at the instruction.
    Vmrun,
    /// VMLOAD or VMSAVE (`save`) by a guest using SVM: the caller moves
    /// the VMCB at RAX ([`Vcpu::vmload`], [`Vcpu::vmsave`]). RIP is at the
    /// instruction.
    VmLoadSave { save: bool },
    /// STGI: what GIF held back may go in now (the caller looks again
    /// before the next entry).
    GifSet,
    /// L2 exited for something L1 intercepts: the caller does the #VMEXIT
    /// ([`Vcpu::nested_vmexit`]).
    NestedExit,
    /// L2 faulted on the shadow of L1's nested page table (`info1` the
    /// hardware's #NPF error code, `gpa` L2's address): the caller walks
    /// L1's table, then fills the shadow ([`Vcpu::nested_set_ncr3`] for a
    /// new one) or reflects the #NPF ([`Vcpu::nested_npf_exit`]).
    NestedNpf { gpa: u64, info1: u64 },
    /// L2's port (`io`) or MSR access exited, and L1 intercepts some: the
    /// caller reads L1's map at guest-physical `map` and does the #VMEXIT
    /// when it says so, or else [`Vcpu::nested_pass`].
    NestedMap {
        map: u64,
        io: bool,
        info1: u64,
        msr: u32,
    },
    /// The hardware refused the entry, or the guest did something not
    /// handled yet: the vendor's exit code and one more word.
    Unhandled { code: u64, info: u64 },
}

/// [`Exit::Unhandled`] code: VT-x / AMD-V could not be switched on on the
/// CPU the thread moved to.
pub const UNHANDLED_ENABLE: u64 = u64::MAX;

/// Why a [`Vcpu`] could not be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VcpuError {
    /// No VT-x / AMD-V here, or `kvm=off`, or it could not be switched on.
    Unsupported,
    NoMemory,
}

/// Guest registers the hardware does not keep for us, in the order the
/// world-switch assembly loads and saves them: rbx rcx rdx rsi rdi rbp r8-r15
/// (and, for VMX only, rax at the end: SVM keeps RAX in the VMCB).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct Gprs {
    rbx: u64,
    rcx: u64,
    rdx: u64,
    rsi: u64,
    rdi: u64,
    rbp: u64,
    r8: u64,
    r9: u64,
    r10: u64,
    r11: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
    rax: u64,
}

const MSR_EFER: u32 = 0xc000_0080;
const MSR_STAR: u32 = 0xc000_0081;
const MSR_LSTAR: u32 = 0xc000_0082;
const MSR_CSTAR: u32 = 0xc000_0083;
const MSR_SFMASK: u32 = 0xc000_0084;
const MSR_FS_BASE: u32 = 0xc000_0100;
const MSR_GS_BASE: u32 = 0xc000_0101;
const MSR_KERNEL_GS_BASE: u32 = 0xc000_0102;
const MSR_SYSENTER_CS: u32 = 0x174;
const MSR_SYSENTER_ESP: u32 = 0x175;
const MSR_SYSENTER_EIP: u32 = 0x176;
const MSR_PAT: u32 = 0x277;
const MSR_TSC: u32 = 0x10;
const MSR_TSC_ADJUST: u32 = 0x3b;
const MSR_APIC_BASE: u32 = 0x1b;
const MSR_MCG_CAP: u32 = 0x179;
const MSR_DEBUGCTL: u32 = 0x1d9;
const MSR_TSC_AUX: u32 = 0xc000_0103;
/// AMD TSC_RATIO: L1's TSC scale for L2 (8.32 fixed point), 1.0 at reset.
const MSR_TSC_RATIO: u32 = 0xc000_0104;
const TSC_RATIO_ONE: u64 = 1 << 32;
const MSR_ARCH_CAPABILITIES: u32 = 0x10a;

/// What a guest reads from `IA32_ARCH_CAPABILITIES` until user space sets
/// it: the host's, masked as KVM does. 0 on a host without the MSR, whose
/// CPUID.7.0:EDX[29] is not offered either (`mask_supported` keeps only
/// host bits). With 0 a Linux guest on a CPU that has it (Cascade Lake...)
/// believes it lacks enhanced IBRS and picks legacy IBRS: a SPEC_CTRL write,
/// so a VM exit, on every kernel entry and exit.
fn guest_arch_capabilities() -> u64 {
    static CAPS: spin::Once<u64> = spin::Once::new();
    *CAPS.call_once(|| {
        let edx = core::arch::x86_64::__cpuid_count(7, 0).edx;
        if core::arch::x86_64::__cpuid(0).eax >= 7 && edx & (1 << 29) != 0 {
            rdmsr(MSR_ARCH_CAPABILITIES) & crate::common::hwvirt::GUEST_ARCH_CAPABILITIES
        } else {
            0
        }
    })
}

/// The host's `IA32_TSC_AUX` on this CPU (what `cpu::init_tsc_aux` wrote
/// there for `getcpu`), or `None` on a CPU without RDTSCP. Neither VT-x
/// (RDTSCP/RDPID enabled) nor AMD-V (RDTSCP not intercepted) switches the
/// MSR, so the guest's value is loaded around each trip by hand.
fn host_tsc_aux() -> Option<u64> {
    static RDTSCP: spin::Once<bool> = spin::Once::new();
    RDTSCP
        .call_once(super::cpu::rdtscp_supported)
        .then(|| crate::getcpu::tsc_aux_word(crate::cpu::cpu_id() as u32, 0).unwrap_or(0) as u64)
}

/// MSRs a guest may keep a value in without the kernel knowing what they
/// do: MTRRs, MISC_ENABLE, TSC_AUX, and the few a Linux guest writes at boot.
/// Anything else is #GP, as KVM does without `ignore_msrs`.
fn storable_msr(msr: u32) -> bool {
    matches!(
        msr,
        0xfe // MTRRcap
        | 0x1a0 // MISC_ENABLE
        | 0x200
            ..=0x2ff // MTRRs
        | 0x8b // BIOS_SIGN_ID (microcode)
        | 0x3a // FEATURE_CONTROL
        | 0xc000_0103 // TSC_AUX
        | 0x48 // SPEC_CTRL
        | 0x49 // PRED_CMD (write-only: what reads back is never seen)
        | 0x10b // FLUSH_CMD (likewise)
        | 0x10a // ARCH_CAPABILITIES
        | 0xc001_0015 // AMD HWCR
        | 0xc001_1029 // AMD DE_CFG
        | 0x3b // TSC_ADJUST
        | 0x11 | 0x12 // KVM's old wall clock / system time
        | 0x4b56_4d00..=0x4b56_4d07 // KVM paravirtual MSRs
        | 0x179..=0x17b // MCG_CAP, MCG_STATUS, MCG_CTL
        | 0x400..=0x47f // machine-check banks
        | 0xc001_0140 | 0xc001_0141 // AMD OSVW_ID_LENGTH, OSVW_STATUS
        | 0x1d9 // DEBUGCTL: kept, not acted on (no LBR virtualization)
        | 0xc001_0114 // AMD VM_CR (0: SVM not locked)
        | 0xc001_0117 // AMD VM_HSAVE_PA: kept (L1's state lives in the VMCB here)
    )
}

/// KVM's paravirtual clock MSRs: the new and old wall clock and system
/// time (`MSR_KVM_WALL_CLOCK_NEW` 0x4b564d00, `MSR_KVM_SYSTEM_TIME_NEW`
/// 0x4b564d01, and 0x11 / 0x12): a write ends in [`Exit::ClockMsr`].
///
/// Also `MSR_KVM_ASYNC_PF_EN` (0x4b564d02): its "wake up all" event is the
/// caller's to send.
pub fn pv_clock_msr(msr: u32) -> bool {
    matches!(msr, 0x11 | 0x12 | 0x4b56_4d00 | 0x4b56_4d01 | 0x4b56_4d02)
}

/// The Hyper-V MSR range: the caller's ([`Exit::HvMsr`]).
pub fn hv_msr(msr: u32) -> bool {
    (0x4000_0000..=0x4000_00ff).contains(&msr)
}

/// One guest CPU. Use it from one thread at a time.
pub struct Vcpu {
    hw: Hw,
    /// Which vCPU this is to [`GuestTlb::enter`]: a CPU that ran another
    /// one of the guest last flushes first.
    tag: u64,
    gprs: Gprs,
    /// The guest's XSAVE (or FXSAVE) area.
    fpu: PhysFrame,
    /// The guest's XCR0 (1 = x87 only, its reset value).
    xcr0: u64,
    cpuid: Vec<CpuidEntry>,
    msrs: BTreeMap<u32, u64>,
    /// The last exit was an `in` of this many bytes, still to be completed.
    pending_in: Option<u8>,
    /// An external interrupt user space raised (`KVM_INTERRUPT`), delivered
    /// as soon as the guest can take it.
    pending_irq: Option<u8>,
    /// User space wants [`Exit::InterruptWindow`] when the guest can take one.
    want_window: bool,
    /// Set by whoever gave this vCPU something to do (an interrupt for its
    /// in-kernel APIC): checked after the CPU has said it is entering the
    /// guest ([`GuestTlb::enter`]), so either the entry sees it, or the
    /// sender sees the CPU as running and kicks it out with an IPI
    /// ([`GuestTlb::kick_vcpu`]).
    kick: Option<alloc::sync::Arc<core::sync::atomic::AtomicBool>>,
    /// The guest's DR0-DR3 and DR6: see [`dr_enter`].
    dr: GuestDr,
    /// The guest's TSC minus the host's (wrapping).
    tsc_offset: u64,
    /// IA32_TSC_ADJUST.
    tsc_adjust: u64,
    /// What VMRUN checks against the guest's CPUID, worked out once per
    /// `KVM_SET_CPUID2`: CR4 features, MAXPHYADDR, absent instructions.
    nested_caps: Option<(crate::common::hwvirt::Cr4Features, u32, [u32; 2])>,
    /// VMCALL / VMMCALL are Hyper-V hypercalls ([`Exit::HvHypercall`]).
    hv_hypercalls: bool,
    /// The guest's PMU, when the host has one and the guest's CPUID asks
    /// for it ([`vpmu_caps`]).
    pmu: Option<crate::common::vpmu::GuestPmu>,
    /// A counter of the guest's overflowed with its interrupt bit: the
    /// caller raises the guest's LVT performance-counter interrupt.
    pmi: bool,
}

enum Hw {
    Svm(svm::Svm),
    Vmx(alloc::boxed::Box<vmx::Vmx>),
}

impl Vcpu {
    /// A guest CPU in the state x86 resets to (real mode at F000:FFF0), on
    /// the second-stage table whose root is `root`.
    pub fn new(root: PhysAddr) -> Result<Self, VcpuError> {
        let v =
            x86_64::instructions::interrupts::without_interrupts(enable_this_cpu).map_err(|e| {
                warn!(
                    "[kvm] vcpu: cannot switch VT-x / AMD-V on on cpu {}: {:?}",
                    crate::cpu::cpu_id(),
                    e
                );
                VcpuError::Unsupported
            })?;
        let fpu = PhysFrame::new_zero().ok_or(VcpuError::NoMemory)?;
        // MXCSR's reset value; the rest of the area is the initial state
        // (XSTATE_BV = 0).
        unsafe {
            ((phys_to_virt(fpu.paddr()) + 24) as *mut u32).write(0x1f80);
            // FCW's reset value, which XRSTOR's init state also gives.
            (phys_to_virt(fpu.paddr()) as *mut u16).write(0x37f);
        }
        let hw = match v {
            HwVirt::Svm { .. } => Hw::Svm(svm::Svm::new(root)?),
            HwVirt::Vmx { revision, .. } => {
                Hw::Vmx(alloc::boxed::Box::new(vmx::Vmx::new(root, revision)?))
            }
        };
        let mut vcpu = Vcpu {
            hw,
            gprs: Gprs::default(),
            fpu,
            xcr0: 1,
            cpuid: Vec::new(),
            msrs: BTreeMap::new(),
            pending_in: None,
            tag: crate::common::stage2::vcpu_tag(),
            pending_irq: None,
            want_window: false,
            kick: None,
            hv_hypercalls: false,
            pmu: None,
            pmi: false,
            dr: GuestDr::RESET,
            tsc_offset: 0,
            tsc_adjust: 0,
            nested_caps: None,
        };
        vcpu.msrs
            .insert(MSR_APIC_BASE, 0xfee0_0000 | (1 << 11) | (1 << 8));
        vcpu.msrs.insert(MSR_PAT, 0x0007_0406_0007_0406);
        vcpu.set_sregs(&reset_sregs());
        let mut regs = Regs {
            rip: 0xfff0,
            rflags: 2,
            ..Regs::default()
        };
        // EDX at reset: family/model/stepping.
        regs.rdx = 0x600;
        vcpu.set_regs(&regs);
        Ok(vcpu)
    }

    pub fn get_regs(&self) -> Regs {
        let g = &self.gprs;
        let (rax, rsp, rip, rflags) = match &self.hw {
            Hw::Svm(s) => (
                s.r64(svm::RAX),
                s.r64(svm::RSP),
                s.r64(svm::RIP),
                s.r64(svm::RFLAGS),
            ),
            Hw::Vmx(v) => (g.rax, v.rsp, v.rip, v.rflags),
        };
        Regs {
            rax,
            rbx: g.rbx,
            rcx: g.rcx,
            rdx: g.rdx,
            rsi: g.rsi,
            rdi: g.rdi,
            rsp,
            rbp: g.rbp,
            r8: g.r8,
            r9: g.r9,
            r10: g.r10,
            r11: g.r11,
            r12: g.r12,
            r13: g.r13,
            r14: g.r14,
            r15: g.r15,
            rip,
            rflags,
        }
    }

    pub fn set_regs(&mut self, r: &Regs) {
        self.gprs = Gprs {
            rbx: r.rbx,
            rcx: r.rcx,
            rdx: r.rdx,
            rsi: r.rsi,
            rdi: r.rdi,
            rbp: r.rbp,
            r8: r.r8,
            r9: r.r9,
            r10: r.r10,
            r11: r.r11,
            r12: r.r12,
            r13: r.r13,
            r14: r.r14,
            r15: r.r15,
            rax: r.rax,
        };
        // RFLAGS bit 1 is always set.
        let rflags = r.rflags | 2;
        match &mut self.hw {
            Hw::Svm(s) => {
                s.w64(svm::RAX, r.rax);
                s.w64(svm::RSP, r.rsp);
                s.w64(svm::RIP, r.rip);
                s.w64(svm::RFLAGS, rflags);
            }
            Hw::Vmx(v) => {
                v.rsp = r.rsp;
                v.rip = r.rip;
                v.rflags = rflags;
            }
        }
        self.pending_in = None;
    }

    /// The guest's CR8, its task priority as the CPU keeps it: an in-kernel
    /// local APIC mirrors it in its TPR (KVM's `sync_cr8_to_lapic`).
    pub fn cr8(&self) -> u64 {
        match &self.hw {
            Hw::Svm(s) => s.cr8(),
            Hw::Vmx(v) => v.cr8(),
        }
    }

    /// Set the guest's CR8 (`sync_lapic_to_cr8`, before an entry).
    pub fn set_cr8(&mut self, v: u64) {
        match &mut self.hw {
            Hw::Svm(s) => s.set_cr8(v),
            Hw::Vmx(x) => x.set_cr8(v),
        }
    }

    pub fn get_sregs(&self) -> Sregs {
        let mut s = match &self.hw {
            Hw::Svm(s) => s.get_sregs(),
            Hw::Vmx(v) => v.get_sregs(),
        };
        s.apic_base = self.msrs.get(&MSR_APIC_BASE).copied().unwrap_or(0);
        s
    }

    pub fn set_sregs(&mut self, s: &Sregs) {
        match &mut self.hw {
            Hw::Svm(x) => x.set_sregs(s),
            Hw::Vmx(x) => x.set_sregs(s),
        }
        self.msrs.insert(MSR_APIC_BASE, s.apic_base);
    }

    /// `KVM_SET_CPUID2`: what CPUID answers in this guest.
    pub fn set_cpuid(&mut self, entries: &[CpuidEntry]) {
        self.cpuid = entries.to_vec();
        self.nested_caps = None;
        // A PMU as the new CPUID gives it, cut to the host's: counters
        // start from zero (QEMU sets CPUID before the first run).
        self.pmu = vpmu_caps().and_then(|caps| {
            let a = self.cpuid_answer(0xa, 0);
            let core = self.cpuid_answer(0x8000_0001, 0).2 & (1 << 23) != 0;
            crate::common::vpmu::GuestPmu::new(caps, [a.0, a.1, a.2, a.3], core)
        });
    }

    /// A counter overflowed with its interrupt bit since the last call:
    /// raise the guest's LVT performance-counter interrupt.
    pub fn take_pmi(&mut self) -> bool {
        core::mem::take(&mut self.pmi)
    }

    /// What `KVM_SET_CPUID2` last set.
    pub fn cpuid(&self) -> &[CpuidEntry] {
        &self.cpuid
    }

    /// An MSR as the guest would read it, or `None` when it has none.
    pub fn get_msr(&self, msr: u32) -> Option<u64> {
        match &self.hw {
            Hw::Svm(s) => s.get_msr(msr),
            Hw::Vmx(v) => v.get_msr(msr),
        }
        .or_else(|| match msr {
            // L2's TSC in L2 (L1's ratio and offset for it on top); a
            // write sets L1's.
            MSR_TSC => Some(match &self.hw {
                Hw::Svm(s) => crate::common::hwvirt::scale_tsc(self.guest_tsc(), s.l2_tsc_ratio())
                    .wrapping_add(s.l2_tsc_offset()),
                Hw::Vmx(_) => self.guest_tsc(),
            }),
            MSR_TSC_RATIO => Some(TSC_RATIO_ONE),
            MSR_TSC_ADJUST => Some(self.tsc_adjust),
            m if self.pmu.as_ref().is_some_and(|p| p.has_msr(m)) => {
                self.pmu.as_ref().and_then(|p| p.rdmsr(m))
            }
            _ => self.msrs.get(&msr).copied(),
        })
        .or_else(|| match msr {
            MSR_ARCH_CAPABILITIES => Some(guest_arch_capabilities()),
            m if crate::common::hwvirt::legacy_pmu_msr(m) => Some(0),
            _ => storable_msr(msr).then_some(0),
        })
    }

    /// The guest's TSC now.
    pub fn guest_tsc(&self) -> u64 {
        unsafe { core::arch::x86_64::_rdtsc() }.wrapping_add(self.tsc_offset)
    }

    /// The guest's TSC minus the host's.
    pub fn tsc_offset(&self) -> u64 {
        self.tsc_offset
    }

    /// Make the guest's TSC the host's plus `off`; IA32_TSC_ADJUST stays
    /// (a write from user space, `KVM_SET_MSRS`).
    pub fn set_tsc_offset(&mut self, off: u64) {
        self.tsc_offset = off;
        match &mut self.hw {
            Hw::Svm(s) => s.set_tsc_offset(off),
            Hw::Vmx(v) => v.set_tsc_offset(off),
        }
    }

    /// An MSR write from user space (`KVM_SET_MSRS`): as [`Self::set_msr`]
    /// but IA32_TSC and IA32_TSC_ADJUST only set their value, as KVM does
    /// for host-initiated writes.
    pub fn set_msr_from_host(&mut self, msr: u32, value: u64) -> bool {
        // User space (migration, reset) sets the overflow status, which a
        // guest may only clear.
        if msr == crate::common::vpmu::IA32_PERF_GLOBAL_STATUS {
            if let Some(p) = self.pmu.as_mut().filter(|p| p.has_msr(msr)) {
                if value & !(p.global_mask() | 3 << 62) != 0 {
                    return false;
                }
                p.global_status = value;
                return true;
            }
        }
        match msr {
            MSR_TSC => {
                self.set_tsc_offset(value.wrapping_sub(unsafe { core::arch::x86_64::_rdtsc() }));
                true
            }
            MSR_TSC_ADJUST => {
                self.tsc_adjust = value;
                true
            }
            _ => self.set_msr(msr, value),
        }
    }

    /// The guest's RDMSR / WRMSR of a machine-check or speculation-control
    /// MSR is allowed (the rest always are here): [`hwvirt::mce_msr_ok`](crate::common::hwvirt::mce_msr_ok)
    /// with this guest's MCG_CAP, HWCR and CPU vendor, and
    /// [`hwvirt::spec_msr_ok`](crate::common::hwvirt::spec_msr_ok) with its CPUID.
    fn mce_ok(&self, msr: u32, write: Option<u64>) -> bool {
        if matches!(msr, 0x48 | 0x49 | 0x10b) {
            let edx = self.cpuid_answer(7, 0).3;
            let ebx = self.cpuid_answer(0x8000_0008, 0).1;
            return crate::common::hwvirt::spec_msr_ok(msr, write, edx, ebx).unwrap_or(true);
        }
        if !matches!(msr, 0x179..=0x17b | 0x400..=0x47f) {
            return true;
        }
        let cap = self.msrs.get(&MSR_MCG_CAP).copied().unwrap_or(0);
        let hwcr = self.msrs.get(&0xc001_0015).copied().unwrap_or(0);
        let amd = self.cpuid_answer(0, 0).1 == 0x6874_7541; // "Auth"
        crate::common::hwvirt::mce_msr_ok(msr, write, cap, hwcr, amd)
    }

    /// Set an MSR as the guest's `wrmsr` would: `false` when the guest may
    /// not (a #GP for the guest).
    pub fn set_msr(&mut self, msr: u32, value: u64) -> bool {
        // An address MSR takes only a canonical value: a #GP, never a
        // value that would fail the next entry or fault the host's own
        // WRMSR of it (VT-x swaps KERNEL_GS_BASE by hand).
        let la57 = self.cpuid_answer(7, 0).2 & (1 << 16) != 0;
        if !crate::common::hwvirt::msr_address_ok(msr, value, la57) {
            return false;
        }
        let done = match &mut self.hw {
            Hw::Svm(s) => s.set_msr(msr, value),
            Hw::Vmx(v) => v.set_msr(msr, value),
        };
        if done {
            return true;
        }
        match msr {
            // A write by the guest moves IA32_TSC_ADJUST by as much (SDM
            // 17.17.3; KVM's `kvm_set_msr_common`).
            MSR_TSC => {
                let off = value.wrapping_sub(unsafe { core::arch::x86_64::_rdtsc() });
                self.tsc_adjust = self
                    .tsc_adjust
                    .wrapping_add(off.wrapping_sub(self.tsc_offset));
                self.set_tsc_offset(off);
                true
            }
            MSR_TSC_ADJUST => {
                let delta = value.wrapping_sub(self.tsc_adjust);
                self.set_tsc_offset(self.tsc_offset.wrapping_add(delta));
                self.tsc_adjust = value;
                true
            }
            m if self.pmu.as_ref().is_some_and(|p| p.has_msr(m)) => {
                self.pmu.as_mut().is_some_and(|p| p.wrmsr(m, value))
            }
            0x1d9 if !crate::common::hwvirt::debugctl_ok(value) => false,
            // Bits 63:40 reserved.
            MSR_TSC_RATIO if value >> 40 != 0 => false,
            MSR_TSC_RATIO => {
                self.msrs.insert(msr, value);
                true
            }
            MSR_APIC_BASE => {
                self.msrs.insert(msr, value);
                true
            }
            m if storable_msr(m) => {
                self.msrs.insert(m, value);
                true
            }
            m if crate::common::hwvirt::legacy_pmu_msr(m) => true,
            _ => false,
        }
    }

    /// Answer the RDMSR of an [`Exit::X2apicMsr`] with `value`.
    pub fn finish_msr_read(&mut self, value: u64) {
        self.set_reg(Reg::Rax, value & 0xffff_ffff);
        self.gprs.rdx = value >> 32;
        self.skip(2);
    }

    /// The WRMSR of an [`Exit::X2apicMsr`] was taken.
    pub fn finish_msr_write(&mut self) {
        self.skip(2);
    }

    /// L2 (a nested guest) runs now (AMD-V).
    pub fn in_l2(&self) -> bool {
        matches!(&self.hw, Hw::Svm(s) if s.in_l2())
    }

    /// L2 runs and L1 intercepts INTR: L1's interrupts wait for (or make)
    /// the #VMEXIT, and never go into L2.
    pub fn nested_holds_intr(&self) -> bool {
        matches!(&self.hw, Hw::Svm(s) if s.l1_holds_intr())
    }

    /// The guest-physical address of the VMCB of the L2 that runs.
    pub fn nested_gpa(&self) -> Option<u64> {
        match &self.hw {
            Hw::Svm(s) if s.in_l2() => s.nested_gpa(),
            _ => None,
        }
    }

    /// AMD-V: the guest's CPL and whether it runs 64-bit code (EFER.LMA
    /// and CS.L), read straight from the VMCB.
    pub fn svm_efer_cr4(&self) -> (u64, u64) {
        match &self.hw {
            Hw::Svm(s) => (s.r64(svm::EFER), s.r64(svm::CR4)),
            _ => (0, 0),
        }
    }

    /// AMD-V: the guest's EFER and CR4, read straight from the VMCB.
    #[doc(hidden)]
    pub fn svm_cpl_long(&self) -> Option<(u8, bool)> {
        match &self.hw {
            Hw::Svm(s) => {
                let cpl = (s.r64(svm::CPL & !7) >> ((svm::CPL & 7) * 8)) as u8 & 3;
                let cs_attr = (s.r64(svm::CS) >> 16) as u16;
                let lma = s.r64(svm::EFER) & (1 << 10) != 0;
                Some((cpl, lma && cs_attr & (1 << 9) != 0))
            }
            Hw::Vmx(_) => None,
        }
    }

    /// Step over an instruction done by the caller (VMRUN, VMLOAD...).
    pub fn skip_insn(&mut self, len: u64) {
        self.skip(len);
    }

    /// Finish an [`Exit::VmLoadSave`]: VMLOAD from `page`.
    pub fn vmload(&mut self, page: &[u8]) {
        if let Hw::Svm(s) = &mut self.hw {
            s.vmload(page);
        }
    }

    /// Finish an [`Exit::VmLoadSave`]: VMSAVE into `page`.
    pub fn vmsave(&self, page: &mut [u8]) {
        if let Hw::Svm(s) = &self.hw {
            s.vmsave(page);
        }
    }

    /// Finish an [`Exit::Vmrun`]: enter L2 as `v12` (L1's VMCB at `gpa`)
    /// says; `pdptes`: the four at L2's CR3 when it starts in PAE paging. `false`: a state hardware refuses
    /// (the caller writes VMEXIT_INVALID into it); RIP is then still at the
    /// VMRUN.
    pub fn nested_vmrun(
        &mut self,
        v12: &[u8],
        gpa: u64,
        pdptes: Option<[u64; 4]>,
        npt_root: Option<PhysAddr>,
    ) -> bool {
        use crate::common::hwvirt::cr4_write_ok;
        let (f, maxphy, absent) = match self.nested_caps {
            Some(c) => c,
            None => {
                let c = self.nested_caps_now();
                self.nested_caps = Some(c);
                c
            }
        };
        let cr4 = u64::from_le_bytes(v12[0x548..0x550].try_into().unwrap());
        let cr4_ok = cr4_write_ok(cr4, cr4, f, false, 0);
        let next = self.get_regs().rip + 3;
        let ratio = self
            .msrs
            .get(&MSR_TSC_RATIO)
            .copied()
            .unwrap_or(TSC_RATIO_ONE);
        match &mut self.hw {
            // L2's vGIF is ours, with or without the host's.
            Hw::Svm(s) => s.nested_enter(
                v12, gpa, next, cr4_ok, maxphy, absent, pdptes, npt_root, true, ratio,
            ),
            Hw::Vmx(_) => false,
        }
    }

    /// An [`Exit::NestedMap`] L1's map lets through: the exit is the
    /// host's own, as without L1 (`None`: done here, run again).
    pub fn nested_pass(&mut self) -> Option<Exit> {
        let ecx = self.gprs.rcx as u32;
        let raw = match &mut self.hw {
            Hw::Svm(s) => {
                s.skip_l1 = true;
                let raw = s.decode(ecx);
                s.skip_l1 = false;
                raw
            }
            Hw::Vmx(_) => return None,
        };
        self.finish(raw)
    }

    fn nested_caps_now(&self) -> (crate::common::hwvirt::Cr4Features, u32, [u32; 2]) {
        let (_, _, leaf1_ecx, _) = self.cpuid_answer(1, 0);
        let (_, leaf7_ebx, leaf7_ecx, leaf7_edx) = self.cpuid_answer(7, 0);
        let (leaf7_1_eax, _, _, _) = self.cpuid_answer(7, 1);
        let f = crate::common::hwvirt::Cr4Features {
            leaf1_ecx,
            leaf7_ebx,
            leaf7_ecx,
            leaf7_edx,
            leaf7_1_eax,
        };
        let maxphy = match self.cpuid_answer(0x8000_0008, 0).0 & 0xff {
            0 => 36,
            n => n,
        };
        // Instructions the guest's CPUID lacks: RDTSCP, SKINIT, XSETBV
        // (XSAVE), RDPRU, INVPCID.
        let (_, _, e1_ecx, e1_edx) = self.cpuid_answer(0x8000_0001, 0);
        let (_, e8_ebx, _, _) = self.cpuid_answer(0x8000_0008, 0);
        let mut absent = [0u32; 2];
        if e1_edx & (1 << 27) == 0 {
            absent[0] |= 1 << 7;
        }
        if e1_ecx & (1 << 12) == 0 {
            absent[0] |= 1 << 6;
        }
        if leaf1_ecx & (1 << 26) == 0 {
            absent[0] |= 1 << 13;
        }
        if e8_ebx & (1 << 4) == 0 {
            absent[0] |= 1 << 14;
        }
        if leaf7_ebx & (1 << 10) == 0 {
            absent[1] |= 1 << 2;
        }
        (f, maxphy, absent)
    }

    /// #VMEXIT to L1: L2's state and exit into `v12` (L1's VMCB, read
    /// from [`Self::nested_gpa`], for the caller to write back).
    pub fn nested_vmexit(&mut self, v12: &mut [u8]) {
        if let Hw::Svm(s) = &mut self.hw {
            s.nested_leave(v12);
        }
    }

    /// Before an entry into L2: an interrupt (or NMI) for L1 that L1
    /// intercepts ends L2 instead; make its exit (the caller then does
    /// [`Self::nested_vmexit`]). Whether it did.
    /// What L1's NPT walks need of the guest's CPUID: nested paging
    /// offered (0x8000_000A EDX bit 0), 1 GiB pages, MAXPHYADDR.
    pub fn guest_npt_caps(&self) -> (bool, bool, u32) {
        let (_, _, e1_ecx, e1_edx) = self.cpuid_answer(0x8000_0001, 0);
        let npt = e1_ecx & (1 << 2) != 0 && self.cpuid_answer(0x8000_000a, 0).3 & 1 != 0;
        let maxphy = match self.cpuid_answer(0x8000_0008, 0).0 & 0xff {
            0 => 36,
            n => n,
        };
        (npt, e1_edx & (1 << 26) != 0, maxphy)
    }

    /// L2 runs now, on L1's nested page table (through a shadow).
    pub fn nested_npt(&self) -> bool {
        match &self.hw {
            Hw::Svm(s) => s.in_l2() && s.nested.as_ref().is_some_and(|n| n.npt),
            _ => false,
        }
    }

    /// L2 runs on L1's nested page table through the shadow at `root`
    /// (a new one: the old is gone).
    pub fn nested_set_ncr3(&mut self, root: PhysAddr) {
        if let Hw::Svm(s) = &mut self.hw {
            if let Some(d) = s.page02() {
                d[svm::N_CR3..svm::N_CR3 + 8].copy_from_slice(&(root as u64).to_le_bytes());
            }
        }
    }

    /// An emulated access of L2's to a control or debug register that L1
    /// intercepts: the #VMEXIT code (the caller then makes the exit with
    /// [`Self::nested_exit_with`]).
    pub fn nested_ctl_exit(
        &self,
        dr: bool,
        n: u8,
        write: bool,
        kind: crate::common::hwvirt::CtlKind,
        old_cr0: u64,
        new_cr0: u64,
    ) -> Option<u64> {
        match &self.hw {
            Hw::Svm(s) if s.in_l2() => {
                let l1 = &s.nested.as_ref()?.l1;
                crate::common::hwvirt::svm_ctl_exit(l1, dr, n, write, kind, old_cr0, new_cr0)
            }
            _ => None,
        }
    }

    /// Make L2's exit one with `code` and its two words, for the caller's
    /// #VMEXIT.
    pub fn nested_exit_with(&mut self, code: u64, info1: u64, info2: u64) {
        if let Hw::Svm(s) = &mut self.hw {
            s.nested_set_exit(code, info1, info2);
        }
    }

    /// Reflect an #NPF of L2's to L1 (error code `info1`, L2's `gpa`):
    /// the caller then does the #VMEXIT.
    pub fn nested_npf_exit(&mut self, info1: u64, gpa: u64) {
        if let Hw::Svm(s) = &mut self.hw {
            s.nested_set_exit(0x400, info1, gpa);
        }
    }

    pub fn nested_event_exit(&mut self, intr: bool, nmi: bool) -> bool {
        let Hw::Svm(s) = &mut self.hw else {
            return false;
        };
        let code = if nmi && s.l1_nmi_exit() {
            0x61
        } else if intr && s.l1_intr_exit() {
            0x60
        } else {
            return false;
        };
        s.nested_set_exit(code, 0, 0);
        true
    }

    /// VMCALL / VMMCALL go to the caller as [`Exit::HvHypercall`] (the
    /// guest set a Hyper-V guest OS id) or are KVM's own.
    pub fn set_hv_hypercalls(&mut self, on: bool) {
        self.hv_hypercalls = on;
    }

    /// The hypercall instruction of this CPU's vendor: VMMCALL on AMD-V,
    /// VMCALL on VT-x (what KVM writes in a Hyper-V hypercall page).
    pub fn hypercall_insn(&self) -> [u8; 3] {
        match &self.hw {
            Hw::Svm(_) => [0x0f, 0x01, 0xd9],
            Hw::Vmx(_) => [0x0f, 0x01, 0xc1],
        }
    }

    /// The x2APIC access of an [`Exit::X2apicMsr`] is refused: a #GP.
    pub fn fail_msr(&mut self) {
        self.inject_gp();
    }

    /// The data of the `in` the last [`Exit::Io`] asked for.
    pub fn complete_in(&mut self, value: u32) {
        if let Some(size) = self.pending_in.take() {
            let mask: u64 = match size {
                1 => 0xff,
                2 => 0xffff,
                _ => 0xffff_ffff,
            };
            let rax = self.get_regs().rax;
            // A 32-bit write zeroes the upper half, as the CPU does.
            let new = if size == 4 {
                value as u64
            } else {
                (rax & !mask) | (value as u64 & mask)
            };
            match &mut self.hw {
                Hw::Svm(s) => s.w64(svm::RAX, new),
                Hw::Vmx(_) => self.gprs.rax = new,
            }
        }
    }

    /// Run the guest until something the caller must handle. Interrupts
    /// must be on; they are off only around the entry itself.
    pub fn run(&mut self, root: PhysAddr, tlb: &GuestTlb) -> Exit {
        self.pending_in = None;
        loop {
            if let Some(v) = self.pending_irq {
                if self.can_inject() {
                    self.hw_inject_irq(v);
                    self.pending_irq = None;
                }
            }
            // GIF clear (CLGI): nothing gets in until STGI, which exits;
            // a window exit now would come back before every instruction.
            let wanted = self.pending_irq.is_some() || self.want_window;
            let window = wanted && self.intr_gate();
            if let Hw::Svm(s) = &mut self.hw {
                s.want_gif(wanted && !s.gif());
            }
            match &mut self.hw {
                Hw::Svm(s) => s.set_irq_window(window),
                Hw::Vmx(v) => v.irq_window = window,
            }
            let raw = x86_64::instructions::interrupts::without_interrupts(|| {
                // The thread may have moved to a CPU that has not used
                // VT-x / AMD-V yet.
                if enable_this_cpu().is_err() {
                    return Raw::Done(Exit::Unhandled {
                        code: UNHANDLED_ENABLE,
                        info: 0,
                    });
                }
                let cpu = crate::cpu::cpu_id() as usize;
                // AMD-V tags the guest's translations with ASID 1 for every
                // vCPU: another vCPU's are flushed on a switch. VT-x runs
                // without VPIDs, so every entry and exit already drops them.
                let switch = matches!(self.hw, Hw::Svm(_));
                let flush = tlb.enter(cpu, root, self.tag, switch);
                // Not going in after all: someone gave this vCPU something
                // to look at, or a woken task waits for this CPU (a
                // reschedule IPI taken while the vCPU was in the host, in
                // `step` or a stage-2 fault, is otherwise forgotten, and the
                // woken thread waits for the next tick that happens to land
                // in the guest), or a thread parked on this CPU was given
                // its answer and waits for its turn (`turn_owed_here`).
                // `abort`, not `exit`: the flush `enter` asked for has not
                // been done.
                let kicked = self
                    .kick
                    .as_ref()
                    .is_some_and(|k| k.load(core::sync::atomic::Ordering::SeqCst));
                if kicked || crate::thread::turn_owed_here() {
                    tlb.abort(cpu);
                    return Raw::Done(Exit::Interrupt);
                }
                let fpu = phys_to_virt(self.fpu.paddr()) as *mut u8;
                let host_xcr0 = unsafe { fpu_enter(fpu, self.xcr0) };
                // The guest's TSC_AUX for its RDTSCP/RDPID; interrupts are
                // off, so no host code sees it before it is put back.
                let tsc_aux = host_tsc_aux().and_then(|host| {
                    // Bits 63:32 are reserved: a WRMSR with them #GPs.
                    let guest = self.msrs.get(&MSR_TSC_AUX).copied().unwrap_or(0) as u32 as u64;
                    (guest != host).then(|| {
                        unsafe {
                            x86_64::registers::model_specific::Msr::new(MSR_TSC_AUX).write(guest)
                        };
                        host
                    })
                });
                // VT-x keeps the guest's DR6 nowhere: it lives in the CPU.
                let own_dr6 = matches!(self.hw, Hw::Vmx(_));
                unsafe { dr_enter(&self.dr, own_dr6) };
                // The guest's counters in the real ones while it runs, the
                // host's put back after (KVM's mediated PMU).
                let pmu_host = self
                    .pmu
                    .as_ref()
                    .filter(|p| p.active())
                    .map(|p| unsafe { pmu_enter(p) });
                let r = match &mut self.hw {
                    Hw::Svm(s) => s.enter(&mut self.gprs, flush),
                    Hw::Vmx(v) => v.enter(&mut self.gprs, flush),
                };
                if let (Some(host), Some(p)) = (pmu_host, self.pmu.as_mut()) {
                    if unsafe { pmu_exit(p, &host) } {
                        self.pmi = true;
                    }
                }
                unsafe { dr_exit(&mut self.dr, own_dr6) };
                if let Some(host) = tsc_aux {
                    unsafe { x86_64::registers::model_specific::Msr::new(MSR_TSC_AUX).write(host) };
                }
                unsafe { fpu_exit(fpu, host_xcr0) };
                tlb.exit(cpu);
                r
            });
            // Interrupts are on again: a host interrupt that ended the trip
            // has been taken by now.
            if let Some(exit) = self.finish(raw) {
                return exit;
            }
        }
    }

    /// What one exit (`raw`) comes to: an exit for the caller, or `None`
    /// when it was handled here and the guest goes on.
    fn finish(&mut self, raw: Raw) -> Option<Exit> {
        match raw {
            Raw::Done(exit) => {
                if let Exit::Io {
                    out: false, size, ..
                } = exit
                {
                    self.pending_in = Some(size);
                }
                return Some(exit);
            }
            Raw::Cpuid => {
                let (leaf, sub) = (self.reg(Reg::Rax) as u32, self.gprs.rcx as u32);
                let (a, b, c, d) = self.cpuid_dynamic(leaf, sub);
                self.set_reg(Reg::Rax, a as u64);
                self.gprs.rbx = b as u64;
                self.gprs.rcx = c as u64;
                self.gprs.rdx = d as u64;
                self.skip(2);
            }
            Raw::Rdpmc => {
                let ecx = self.gprs.rcx as u32;
                // VMware's pseudo-counters are the backdoor's.
                if super::virt::vmware_backdoor() && (0x10000..=0x10002).contains(&ecx) {
                    return Some(Exit::Gp { error: 0 });
                }
                let cr4 = self.get_sregs().cr4;
                // CPL 0, or CR4.PCE (KVM's `kvm_pmu_rdpmc` check).
                let cpl = self.get_sregs().cs.selector & 3;
                let v = if cpl != 0 && cr4 & (1 << 8) == 0 {
                    None
                } else {
                    self.pmu.as_ref().and_then(|p| p.rdpmc(ecx))
                };
                match v {
                    Some(v) => {
                        self.set_reg(Reg::Rax, v & 0xffff_ffff);
                        self.gprs.rdx = v >> 32;
                        self.skip(2);
                    }
                    None => self.inject_gp(),
                }
            }
            Raw::Tsc { aux } => {
                let v = self.get_msr(MSR_TSC).unwrap_or(0);
                self.set_reg(Reg::Rax, v & 0xffff_ffff);
                self.gprs.rdx = v >> 32;
                if aux {
                    self.gprs.rcx = self.get_msr(MSR_TSC_AUX).unwrap_or(0) & 0xffff_ffff;
                }
                self.skip(if aux { 3 } else { 2 });
            }
            Raw::Rdmsr => {
                let msr = self.gprs.rcx as u32;
                if crate::common::hwvirt::x2apic_msr(msr) {
                    return Some(Exit::X2apicMsr { msr, write: None });
                }
                if hv_msr(msr) {
                    return Some(Exit::HvMsr { msr, write: None });
                }
                let v = if self.mce_ok(msr, None) {
                    self.get_msr(msr)
                } else {
                    None
                };
                match v {
                    Some(v) => {
                        self.set_reg(Reg::Rax, v & 0xffff_ffff);
                        self.gprs.rdx = v >> 32;
                        self.skip(2);
                    }
                    None => self.inject_gp(),
                }
            }
            Raw::Wrmsr => {
                let msr = self.gprs.rcx as u32;
                let v = (self.gprs.rdx << 32) | (self.reg(Reg::Rax) & 0xffff_ffff);
                if crate::common::hwvirt::x2apic_msr(msr) {
                    return Some(Exit::X2apicMsr {
                        msr,
                        write: Some(v),
                    });
                }
                if hv_msr(msr) {
                    return Some(Exit::HvMsr {
                        msr,
                        write: Some(v),
                    });
                }
                let allowed = self.mce_ok(msr, Some(v))
                    && (msr != MSR_APIC_BASE || {
                        let old = self.msrs.get(&MSR_APIC_BASE).copied().unwrap_or(0);
                        let x2apic = self.cpuid_answer(1, 0).2 & (1 << 21) != 0;
                        let maxphy = match self.cpuid_answer(0x8000_0008, 0).0 & 0xff {
                            0 => 36,
                            n => n,
                        };
                        crate::common::hwvirt::apic_base_write_ok(old, v, x2apic, maxphy)
                    });
                if allowed && self.set_msr(msr, v) {
                    self.skip(2);
                    if pv_clock_msr(msr) {
                        return Some(Exit::ClockMsr { msr, value: v });
                    }
                    // The caller's APIC follows the base before the next
                    // entry: a disable and re-enable back to back would
                    // otherwise look like no change (the xAPIC ID must go
                    // back to the vCPU's: kvm-unit-tests apic_id).
                    if msr == MSR_APIC_BASE {
                        return Some(Exit::Interrupt);
                    }
                } else {
                    self.inject_gp();
                }
            }
            // XSETBV with CR4.OSXSAVE clear is a #UD, which comes before
            // the intercept on hardware but not under every nested
            // hypervisor (kvm-unit-tests xsave, QEMU TCG).
            Raw::Xsetbv if self.get_sregs().cr4 & (1 << 18) == 0 => self.inject(6, None),
            Raw::Xsetbv => {
                let v = (self.gprs.rdx << 32) | (self.reg(Reg::Rax) & 0xffff_ffff);
                let host = host_xcr0();
                // XCR0[0] must stay set, AVX needs SSE, and only what
                // the host has may be turned on.
                // Nor what the guest's CPUID does not offer (leaf 0xd),
                // as in Linux (`guest_supported_xcr0`).
                let (lo, _, _, hi) = self.cpuid_answer(0xd, 0);
                let offered = (hi as u64) << 32 | lo as u64 | 1;
                if self.gprs.rcx as u32 == 0
                    && v & 1 != 0
                    && v & !host == 0
                    && v & !offered == 0
                    && (v & 4 == 0 || v & 2 != 0)
                {
                    self.xcr0 = v;
                    self.skip(3);
                } else {
                    self.inject_gp();
                }
            }
            Raw::Ud => self.inject(6, None),
            Raw::Hypercall if self.hv_hypercalls => {
                self.skip(3);
                return Some(Exit::HvHypercall);
            }
            Raw::Hypercall => {
                // `kvm_emulate_hypercall`: the answer in RAX, past the
                // three-byte instruction. It was a #UD, which a guest
                // probing for KVM (kvm-unit-tests' vmexit vmcall, a
                // Linux guest's `kvm_para_available` users) died of.
                let nr = self.reg(Reg::Rax);
                self.set_reg(Reg::Rax, crate::common::hwvirt::hypercall_answer(nr));
                self.skip(3);
            }
            Raw::Window => {
                if self.pending_irq.is_none() && self.want_window {
                    return Some(Exit::InterruptWindow);
                }
            }
            Raw::Again => {}
        }
        None
    }

    /// `KVM_INTERRUPT`: raise external interrupt `vector`; it is delivered
    /// once the guest has IF set and no interrupt shadow. `false` when one
    /// is already waiting.
    pub fn queue_interrupt(&mut self, vector: u8) -> bool {
        if self.pending_irq.is_some() {
            return false;
        }
        self.pending_irq = Some(vector);
        true
    }

    /// The flag that stops an entry: see the field `kick`.
    /// The guest's debug registers: DR0-DR3 and DR6, and DR7.
    pub fn debug_regs(&self) -> (GuestDr, u64) {
        match &self.hw {
            Hw::Svm(s) => (
                GuestDr {
                    db: self.dr.db,
                    dr6: s.r64(svm::DR6),
                },
                s.r64(svm::DR7),
            ),
            Hw::Vmx(v) => (self.dr, v.dr7()),
        }
    }

    /// Set what [`Vcpu::debug_regs`] reads (`KVM_SET_DEBUGREGS`).
    pub fn set_debug_regs(&mut self, dr: GuestDr, dr7: u64) {
        self.dr = dr;
        match &mut self.hw {
            Hw::Svm(s) => {
                s.w64(svm::DR6, dr.dr6);
                s.w64(svm::DR7, dr7);
            }
            Hw::Vmx(v) => v.set_dr7(dr7),
        }
    }

    /// The tag [`GuestTlb::kick_vcpu`] knows this vCPU by.
    pub fn tag(&self) -> u64 {
        self.tag
    }

    pub fn set_kick(&mut self, flag: alloc::sync::Arc<core::sync::atomic::AtomicBool>) {
        self.kick = Some(flag);
    }

    /// Inject an NMI on the next entry: `false` when another event is
    /// already waiting to go in, NMIs are masked (until the IRET of the
    /// last one) or an interrupt shadow is on: try again after it.
    pub fn inject_nmi(&mut self) -> bool {
        let pending = match &self.hw {
            Hw::Svm(s) => s.event_pending(),
            Hw::Vmx(v) => v.event_pending(),
        };
        let blocked = match &self.hw {
            Hw::Svm(s) => s.nmi_blocked(),
            Hw::Vmx(v) => v.nmi_blocked(),
        };
        // Any interrupt shadow (STI or MOV SS) holds an NMI back too, as
        // KVM's `svm_nmi_blocked` / `vmx_nmi_blocked`.
        if pending || blocked || self.interrupt_shadow() != 0 || !self.gif() {
            return false;
        }
        match &mut self.hw {
            Hw::Svm(s) => s.inject_nmi(),
            Hw::Vmx(v) => v.inject_nmi(),
        }
        true
    }

    /// `kvm_run.request_interrupt_window`.
    pub fn set_window_request(&mut self, on: bool) {
        self.want_window = on;
    }

    /// `kvm_run.ready_for_interrupt_injection`: `KVM_INTERRUPT` would be
    /// delivered on the next entry.
    pub fn ready_for_interrupt(&self) -> bool {
        self.pending_irq.is_none() && self.can_inject()
    }

    /// The interrupt raised by [`queue_interrupt`](Self::queue_interrupt)
    /// and not delivered yet (`kvm_vcpu_events.interrupt`).
    pub fn pending_interrupt(&self) -> Option<u8> {
        self.pending_irq
    }

    /// Finish an [`Exit::Cr4Write`]: move `value` into CR4 and step over
    /// the `len`-byte instruction, or #GP when the guest may not.
    pub fn write_cr4(&mut self, value: u64, len: u64) {
        use crate::common::hwvirt::{cr4_change_flushes, cr4_write_ok, Cr4Features};
        let (_, _, leaf1_ecx, _) = self.cpuid_answer(1, 0);
        let (_, leaf7_ebx, leaf7_ecx, leaf7_edx) = self.cpuid_answer(7, 0);
        let (leaf7_1_eax, _, _, _) = self.cpuid_answer(7, 1);
        let f = Cr4Features {
            leaf1_ecx,
            leaf7_ebx,
            leaf7_ecx,
            leaf7_edx,
            leaf7_1_eax,
        };
        let mut sr = self.get_sregs();
        let long = sr.efer & (1 << 10) != 0;
        if !cr4_write_ok(sr.cr4, value, f, long, sr.cr3) {
            self.inject_gp();
            return;
        }
        let flush = cr4_change_flushes(sr.cr4, value);
        sr.cr4 = value;
        self.set_sregs(&sr);
        if let Hw::Svm(s) = &mut self.hw {
            if flush {
                s.flush_next();
            }
        }
        self.skip(len);
    }

    /// NMIs are masked: one went in and its IRET has not run yet.
    pub fn nmi_masked(&self) -> bool {
        match &self.hw {
            Hw::Svm(s) => s.nmi_blocked(),
            Hw::Vmx(v) => v.nmi_blocked(),
        }
    }

    /// Open (INIT) or close NMIs. VT-x keeps the state in the guest's
    /// interruptibility, which INIT already resets.
    pub fn set_nmi_masked(&mut self, masked: bool) {
        if let Hw::Svm(s) = &mut self.hw {
            s.set_nmi_masked(masked);
        }
    }

    /// STI / MOV SS shadow: bit 0 and bit 1, as `KVM_X86_SHADOW_INT_*`.
    pub fn interrupt_shadow(&self) -> u8 {
        match &self.hw {
            Hw::Svm(s) => s.shadow(),
            Hw::Vmx(v) => v.shadow(),
        }
    }

    pub fn set_interrupt_shadow(&mut self, shadow: u8) {
        match &mut self.hw {
            Hw::Svm(s) => s.set_shadow(shadow),
            Hw::Vmx(v) => v.set_shadow(shadow),
        }
    }

    /// The guest's XSAVE area (standard format, 4 KiB): `KVM_GET/SET_XSAVE`
    /// and, from its legacy half, `KVM_GET/SET_FPU`.
    pub fn fpu_area(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(phys_to_virt(self.fpu.paddr()) as *const u8, 4096) }
    }

    /// Replace the guest's XSAVE area (`KVM_SET_XSAVE`, and `KVM_SET_FPU`
    /// through it), only if XRSTOR would take it: an MXCSR with reserved
    /// bits, a component this kernel does not save, the compacted format or
    /// a non-zero reserved header would #GP in the kernel on the next entry.
    pub fn set_fpu_area(&mut self, area: &[u8]) -> bool {
        if area.len() < 4096 {
            return false;
        }
        let u32_at = |o: usize| u32::from_le_bytes(area[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(area[o..o + 8].try_into().unwrap());
        if u32_at(24) & !mxcsr_mask() != 0 {
            return false;
        }
        if self.xsave_mask() != 0
            && (u64_at(512) & !self.xsave_mask() != 0
                || u64_at(520) != 0
                || area[528..576].iter().any(|&b| b != 0))
        {
            return false;
        }
        let dst = unsafe {
            core::slice::from_raw_parts_mut(phys_to_virt(self.fpu.paddr()) as *mut u8, 4096)
        };
        dst.copy_from_slice(&area[..4096]);
        true
    }

    /// The guest's XSAVE area, to change in place (the instruction
    /// emulator's SSE and MMX moves). The caller keeps XSTATE_BV right.
    pub fn fpu_area_mut(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(phys_to_virt(self.fpu.paddr()) as *mut u8, 4096) }
    }

    /// INIT: no event is left to go in (an interrupt queued, or one whose
    /// delivery an exit cut short, would otherwise be delivered through the
    /// real-mode IVT at the SIPI vector), no interrupt shadow, GIF set, and
    /// an L2 that ran is gone (L1 restarts from scratch).
    pub fn init_events(&mut self) {
        self.pending_irq = None;
        self.pending_in = None;
        self.want_window = false;
        match &mut self.hw {
            Hw::Svm(s) => s.init_events(),
            Hw::Vmx(v) => v.event = None,
        }
    }

    /// An exception for the guest on the next entry (one the instruction
    /// emulator raised).
    pub fn queue_exception(&mut self, vector: u8, error: Option<u32>) {
        self.inject(vector, error)
    }

    /// The single-step #DB after an instruction emulated here: DR6.BS set
    /// (`kvm_vcpu_do_singlestep`).
    pub fn single_step_trap(&mut self) {
        let (mut d, dr7) = self.debug_regs();
        d.dr6 |= 1 << 14;
        self.set_debug_regs(d, dr7);
        self.inject(1, None)
    }

    /// The guest's own translations went stale (an INVLPG emulated here):
    /// drop them before the next entry. VT-x runs without VPIDs, where
    /// every entry already does.
    pub fn flush_guest_tlb(&mut self) {
        if let Hw::Svm(s) = &mut self.hw {
            s.flush_next();
        }
    }

    /// The XSAVE components the area holds (what XSTATE_BV may name).
    pub fn xsave_mask(&self) -> u64 {
        trapframe::xsave_components() as u64
    }

    pub fn xcr0(&self) -> u64 {
        self.xcr0
    }

    /// `KVM_SET_XCRS`: as XSETBV would allow it.
    pub fn set_xcr0(&mut self, v: u64) -> bool {
        let host = host_xcr0();
        if v & 1 != 0 && v & !host == 0 && (v & 4 == 0 || v & 2 != 0) {
            self.xcr0 = v;
            true
        } else {
            false
        }
    }

    fn rflags(&self) -> u64 {
        match &self.hw {
            Hw::Svm(s) => s.r64(svm::RFLAGS),
            Hw::Vmx(v) => v.rflags,
        }
    }

    fn can_inject(&self) -> bool {
        let pending = match &self.hw {
            Hw::Svm(s) => s.event_pending(),
            Hw::Vmx(v) => v.event_pending(),
        };
        let iflag = match &self.hw {
            Hw::Svm(s) => s.l1_if_masks(),
            Hw::Vmx(_) => None,
        }
        .unwrap_or(self.rflags() & (1 << 9) != 0);
        iflag && self.interrupt_shadow() == 0 && !pending && self.gif()
    }

    /// The IF that lets interrupts in: the guest's, or L1's in L2 with
    /// V_INTR_MASKING.
    pub fn intr_if(&self) -> bool {
        match &self.hw {
            Hw::Svm(s) => s.l1_if_masks(),
            Hw::Vmx(_) => None,
        }
        .unwrap_or(self.rflags() & (1 << 9) != 0)
    }

    /// Whether an interrupt could ever get in now, not counting a shadow
    /// or an event already on its way: GIF, and in L2 with V_INTR_MASKING
    /// L1's IF (L2's own does not count then).
    fn intr_gate(&self) -> bool {
        self.gif()
            && match &self.hw {
                Hw::Svm(s) => s.l1_if_masks().unwrap_or(true),
                Hw::Vmx(_) => true,
            }
    }

    /// The global interrupt flag (always set without SVM in the guest).
    fn gif(&self) -> bool {
        match &self.hw {
            Hw::Svm(s) => s.gif(),
            Hw::Vmx(_) => true,
        }
    }

    fn hw_inject_irq(&mut self, vector: u8) {
        match &mut self.hw {
            Hw::Svm(s) => s.inject_irq(vector),
            Hw::Vmx(v) => v.inject_irq(vector),
        }
    }

    fn reg(&self, r: Reg) -> u64 {
        match (r, &self.hw) {
            (Reg::Rax, Hw::Svm(s)) => s.r64(svm::RAX),
            (Reg::Rax, Hw::Vmx(_)) => self.gprs.rax,
        }
    }

    fn set_reg(&mut self, r: Reg, v: u64) {
        match (r, &mut self.hw) {
            (Reg::Rax, Hw::Svm(s)) => s.w64(svm::RAX, v),
            (Reg::Rax, Hw::Vmx(_)) => self.gprs.rax = v,
        }
    }

    /// Move RIP past an instruction of `len` bytes the kernel emulated. A
    /// guest single-stepping (TF) gets the #DB the instruction would have
    /// raised, DR6.BS set (`kvm_vcpu_do_singlestep`).
    fn skip(&mut self, len: u64) {
        match &mut self.hw {
            Hw::Svm(s) => s.skip(len),
            Hw::Vmx(v) => {
                v.skip();
                let rflags = self.get_regs().rflags;
                if let Some(dr6) =
                    crate::common::hwvirt::single_step_trap(rflags, false, self.dr.dr6)
                {
                    self.dr.dr6 = dr6;
                    self.inject(1, None);
                }
            }
        }
    }

    /// An exception waits to go in on the next entry (a HLT that raised one
    /// does not halt).
    pub fn exception_pending(&self) -> bool {
        match &self.hw {
            Hw::Svm(s) => s.event_pending(),
            Hw::Vmx(v) => v.event_pending(),
        }
    }

    fn inject_gp(&mut self) {
        self.inject(13, Some(0))
    }

    fn inject(&mut self, vector: u8, error: Option<u32>) {
        match &mut self.hw {
            Hw::Svm(s) => s.inject_exception(vector, error),
            Hw::Vmx(v) => v.inject_exception(vector, error),
        }
    }

    /// What the guest's CPUID instruction reads: [`Self::cpuid_answer`] with
    /// the bits that follow the guest's state, as Linux's
    /// `kvm_update_cpuid_runtime()` does: OSXSAVE (1.ECX[27]) and OSPKE
    /// (7.0.ECX[4]) mirror CR4.OSXSAVE / CR4.PKE, and 0xd.0.EBX is the XSAVE
    /// area size for the guest's XCR0.
    fn cpuid_dynamic(&self, leaf: u32, sub: u32) -> (u32, u32, u32, u32) {
        let (a, mut b, mut c, mut d) = self.cpuid_answer(leaf, sub);
        match (leaf, sub) {
            (1, _) => {
                let on = self.get_sregs().cr4 & (1 << 18) != 0;
                c = (c & !(1 << 27)) | if on { 1 << 27 } else { 0 };
                // APIC (EDX[9]) is gone while IA32_APIC_BASE disables it.
                if let Some(base) = self.get_msr(MSR_APIC_BASE) {
                    d = crate::common::hwvirt::cpuid1_edx_for_apic_base(d, base);
                }
            }
            (7, 0) if c & (1 << 3) != 0 => {
                let on = self.get_sregs().cr4 & (1 << 22) != 0;
                c = (c & !(1 << 4)) | if on { 1 << 4 } else { 0 };
            }
            (0xd, 0) if a != 0 => {
                // The legacy area and the header, then each component on.
                let mut size = 512 + 64;
                for n in 2..64u32 {
                    if self.xcr0 & (1 << n) != 0 {
                        let (sz, off, _, _) = self.cpuid_answer(0xd, n);
                        size = size.max(off + sz);
                    }
                }
                b = size;
            }
            _ => {}
        }
        (a, b, c, d)
    }

    /// CPUID from the table user space set; leaves it has no entry for read
    /// as the highest basic leaf it has, as on real CPUs, or all zeros.
    fn cpuid_answer(&self, leaf: u32, sub: u32) -> (u32, u32, u32, u32) {
        let find = |leaf: u32| {
            self.cpuid.iter().find(|e| {
                e.function == leaf
                    && (e.flags & CPUID_FLAG_SIGNIFICANT_INDEX == 0 || e.index == sub)
            })
        };
        let e = find(leaf).or_else(|| {
            let max = if leaf >= 0x8000_0000 {
                return None;
            } else {
                find(0).map(|e| e.eax)?
            };
            if leaf > max {
                find(max)
            } else {
                None
            }
        });
        e.map_or((0, 0, 0, 0), |e| (e.eax, e.ebx, e.ecx, e.edx))
    }
}

#[derive(Clone, Copy)]
enum Reg {
    Rax,
}

/// What one trip into the guest came back with, before [`Vcpu::run`]
/// handles what it can.
enum Raw {
    Done(Exit),
    Cpuid,
    Rdmsr,
    Wrmsr,
    Xsetbv,
    /// RDTSC / RDTSCP (`aux`) of L2's on a scaled TSC (L1's TSC_RATIO).
    Tsc {
        aux: bool,
    },
    /// An instruction the guest may not run here (MONITOR, VMRUN...): #UD.
    Ud,
    /// VMCALL / VMMCALL: a KVM hypercall, number in RAX.
    Hypercall,
    /// The guest opened its interrupt window.
    Window,
    /// RDPMC: the virtual PMU's counter, or #GP.
    Rdpmc,
    /// Nothing to do: go back in (an exception injected, an NPF retried).
    Again,
}

/// The x86 reset state of the segment and control registers (SDM vol. 3,
/// 10.1.1).
fn reset_sregs() -> Sregs {
    let data = Segment {
        limit: 0xffff,
        type_: 3,
        present: 1,
        s: 1,
        ..Segment::default()
    };
    Sregs {
        cs: Segment {
            base: 0xffff_0000,
            selector: 0xf000,
            type_: 0xb,
            ..data
        },
        ds: data,
        es: data,
        fs: data,
        gs: data,
        ss: data,
        tr: Segment {
            limit: 0xffff,
            type_: 0xb,
            present: 1,
            ..Segment::default()
        },
        ldt: Segment {
            limit: 0xffff,
            type_: 2,
            present: 1,
            ..Segment::default()
        },
        gdt: DTable {
            limit: 0xffff,
            ..DTable::default()
        },
        idt: DTable {
            limit: 0xffff,
            ..DTable::default()
        },
        cr0: 0x6000_0010,
        apic_base: 0xfee0_0000 | (1 << 11) | (1 << 8),
        ..Sregs::default()
    }
}

/// The MXCSR bits this CPU has (FXSAVE's MXCSR_MASK; 0xffbf when it says
/// 0, as the SDM says to assume).
pub fn mxcsr_mask() -> u32 {
    static MASK: spin::Once<u32> = spin::Once::new();
    *MASK.call_once(|| {
        #[repr(C, align(16))]
        struct Area([u8; 512]);
        let mut a = Area([0; 512]);
        unsafe { core::arch::asm!("fxsave [{}]", in(reg) a.0.as_mut_ptr(), options(nostack)) };
        match u32::from_le_bytes(a.0[28..32].try_into().unwrap()) {
            0 => 0xffbf,
            m => m,
        }
    })
}

fn host_xcr0() -> u64 {
    let m = trapframe::xsave_components() as u64;
    if m == 0 {
        0
    } else {
        unsafe { core::arch::x86_64::_xgetbv(0) }
    }
}

/// Load the guest's FPU area (and XCR0) before entry; returns the host's
/// XCR0 for [`fpu_exit`].
unsafe fn fpu_enter(area: *mut u8, guest_xcr0: u64) -> u64 {
    let mask = trapframe::xsave_components();
    if mask == 0 {
        core::arch::asm!("fxrstor [{}]", in(reg) area, options(nostack));
        return 0;
    }
    let host = core::arch::x86_64::_xgetbv(0);
    // Restore with the host's XCR0 (a superset of the guest's), then switch.
    core::arch::asm!("xrstor [{}]", in(reg) area, in("eax") mask, in("edx") 0u32, options(nostack));
    if guest_xcr0 != host {
        core::arch::x86_64::_xsetbv(0, guest_xcr0);
    }
    host
}

/// Save the guest's FPU area, put the host's XCR0 back, and tell the CPU its
/// FPU registers are nobody's any more.
unsafe fn fpu_exit(area: *mut u8, host_xcr0: u64) {
    let mask = trapframe::xsave_components();
    if mask == 0 {
        core::arch::asm!("fxsave [{}]", in(reg) area, options(nostack));
    } else {
        let guest = core::arch::x86_64::_xgetbv(0);
        if guest != host_xcr0 {
            core::arch::x86_64::_xsetbv(0, host_xcr0);
        }
        core::arch::asm!("xsave [{}]", in(reg) area, in("eax") mask, in("edx") 0u32, options(nostack));
    }
    trapframe::fp_registers_clobbered();
}

/// The guest's debug registers that neither the VMCS nor the VMCB holds:
/// DR0-DR3 always, and DR6 on VT-x (AMD-V keeps DR6 and DR7 in the VMCB,
/// VT-x keeps DR7 in the VMCS).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestDr {
    pub db: [u64; 4],
    pub dr6: u64,
}

impl GuestDr {
    /// DR0-DR3 zero, DR6 at its reset value.
    pub const RESET: GuestDr = GuestDr {
        db: [0; 4],
        dr6: DR6_RESET,
    };
}

/// DR6 with no breakpoint, single-step or task-switch bit set.
const DR6_RESET: u64 = 0xffff_0ff0;
/// DR7's L0-G3 enable bits.
const DR7_ENABLES: u64 = 0xff;

unsafe fn read_dr(i: usize) -> u64 {
    let v: u64;
    match i {
        0 => core::arch::asm!("mov {}, dr0", out(reg) v, options(nomem, nostack, preserves_flags)),
        1 => core::arch::asm!("mov {}, dr1", out(reg) v, options(nomem, nostack, preserves_flags)),
        2 => core::arch::asm!("mov {}, dr2", out(reg) v, options(nomem, nostack, preserves_flags)),
        3 => core::arch::asm!("mov {}, dr3", out(reg) v, options(nomem, nostack, preserves_flags)),
        6 => core::arch::asm!("mov {}, dr6", out(reg) v, options(nomem, nostack, preserves_flags)),
        _ => core::arch::asm!("mov {}, dr7", out(reg) v, options(nomem, nostack, preserves_flags)),
    }
    v
}

unsafe fn write_dr(i: usize, v: u64) {
    match i {
        0 => core::arch::asm!("mov dr0, {}", in(reg) v, options(nomem, nostack, preserves_flags)),
        1 => core::arch::asm!("mov dr1, {}", in(reg) v, options(nomem, nostack, preserves_flags)),
        2 => core::arch::asm!("mov dr2, {}", in(reg) v, options(nomem, nostack, preserves_flags)),
        3 => core::arch::asm!("mov dr3, {}", in(reg) v, options(nomem, nostack, preserves_flags)),
        6 => core::arch::asm!("mov dr6, {}", in(reg) v, options(nomem, nostack, preserves_flags)),
        _ => core::arch::asm!("mov dr7, {}", in(reg) v, options(nomem, nostack, preserves_flags)),
    }
}

/// Put the guest's DR0-DR3 (and, on VT-x, DR6) in the CPU right before the
/// entry. Interrupts must be off.
///
/// The CPU has one set of debug registers, and neither VT-x nor AMD-V
/// switches DR0-DR3: the guest ran with the host's, which this kernel keeps
/// loaded with its executors' spine slots, and whatever the guest wrote
/// there was left for the host to trap on. A guest Eclipse armed its own
/// spine slots, took `#DB`s for addresses it never armed, reported four
/// "smashes" of slots that still held the right value, stopped its timer
/// callbacks, and then panicked on a `#DB` it could not place. The host is
/// just as exposed: a guest controls what the host's watchpoints match.
///
/// The host's watchpoints go off first (DR7), so that no host instruction
/// between here and the entry can match a guest address; the timer tick
/// arms them again ([`crate::watchpoint::forget_this_cpu`]). A register
/// that already holds the guest's value is not written: a write to a debug
/// register serialises the CPU, and in the common case (a guest that set
/// nothing, a CPU that entered it last) none is needed.
/// The PMU a guest may be given on this host ([`crate::common::vpmu`]):
/// `None` without one (QEMU's TCG, a VM without a virtual PMU, Intel
/// perfmon v1). Worked out once.
pub fn vpmu_caps() -> Option<crate::common::vpmu::PmuCaps> {
    static CAPS: spin::Once<Option<crate::common::vpmu::PmuCaps>> = spin::Once::new();
    *CAPS.call_once(|| {
        use core::arch::x86_64::__cpuid;
        let v = __cpuid(0);
        let intel = (v.ebx, v.edx, v.ecx) == (0x756e_6547, 0x4965_6e69, 0x6c65_746e);
        let amd = (v.ebx, v.edx, v.ecx) == (0x6874_7541, 0x6974_6e65, 0x444d_4163);
        if !intel && !amd {
            return None;
        }
        let a = if intel && v.eax >= 0xa {
            let r = __cpuid(0xa);
            [r.eax, r.ebx, r.ecx, r.edx]
        } else {
            [0; 4]
        };
        let ext1 = __cpuid(0x8000_0001).ecx;
        crate::common::vpmu::PmuCaps::from_host(intel, a, ext1)
    })
}

/// Intel's full-width counter writes (IA32_PERF_CAPABILITIES.FW_WRITE,
/// with PDCM): the IA32_A_PMCx aliases take all the counter's bits.
fn pmc_full_width() -> bool {
    static FW: spin::Once<bool> = spin::Once::new();
    *FW.call_once(|| {
        let pdcm = core::arch::x86_64::__cpuid(1).ecx & (1 << 15) != 0;
        pdcm && unsafe { x86_64::registers::model_specific::Msr::new(0x345).read() } & (1 << 13)
            != 0
    })
}

/// AMD's PerfMonV2 global control (0xc000_0301), when the host has it.
fn amd_perf_global() -> bool {
    static V2: spin::Once<bool> = spin::Once::new();
    *V2.call_once(|| {
        let max = core::arch::x86_64::__cpuid(0x8000_0000).eax;
        max >= 0x8000_0022 && core::arch::x86_64::__cpuid(0x8000_0022).eax & 1 != 0
    })
}

/// The host's PMU state that [`pmu_enter`] set aside.
struct HostPmu {
    counting: u8,
    sel: [u64; 8],
    ctr: [u64; 8],
    fixed_ctrl: u64,
    fixed_ctr: [u64; 3],
    global: u64,
}

/// Load the guest's counting counters into the real ones (interrupts
/// off, right before the entry); the host's are kept to put back. Only
/// what counts is switched: a guest counter that is off keeps its value
/// in `p`, and the host's counter in that slot keeps going (Intel: paused
/// by GLOBAL_CTRL while the guest runs).
unsafe fn pmu_enter(p: &crate::common::vpmu::GuestPmu) -> HostPmu {
    use crate::common::vpmu::*;
    use x86_64::registers::model_specific::Msr;
    let counting = p.counting();
    let mut h = HostPmu {
        counting,
        sel: [0; 8],
        ctr: [0; 8],
        fixed_ctrl: 0,
        fixed_ctr: [0; 3],
        global: 0,
    };
    if p.intel() {
        h.global = Msr::new(IA32_PERF_GLOBAL_CTRL).read();
        Msr::new(IA32_PERF_GLOBAL_CTRL).write(0);
    } else if amd_perf_global() {
        h.global = Msr::new(0xc000_0301).read();
    }
    let ctr_alias = if p.intel() && pmc_full_width() {
        0x4c1 - IA32_PMC0
    } else {
        0
    };
    for i in 0..p.gp {
        if counting & (1 << i) == 0 {
            continue;
        }
        let (sel, ctr) = p.hw_msrs(i);
        h.sel[i] = Msr::new(sel).read();
        h.ctr[i] = Msr::new(ctr).read();
        Msr::new(sel).write(0);
        Msr::new(ctr + ctr_alias).write(p.ctr[i]);
        Msr::new(sel).write(p.hw_sel(i));
    }
    if p.intel() {
        if p.fixed > 0 {
            h.fixed_ctrl = Msr::new(IA32_FIXED_CTR_CTRL).read();
            for i in 0..p.fixed {
                h.fixed_ctr[i] = Msr::new(IA32_FIXED_CTR0 + i as u32).read();
                Msr::new(IA32_FIXED_CTR0 + i as u32).write(p.fixed_ctr[i]);
            }
            Msr::new(IA32_FIXED_CTR_CTRL).write(p.hw_fixed_ctrl());
        }
        // Last: from here the guest's counters count (also the few
        // instructions to the entry, which KVM's mediated PMU avoids with
        // the VMCS's PERF_GLOBAL_CTRL load).
        let fixed_bits = p.global_ctrl & (((1u64 << p.fixed) - 1) << 32);
        // An overflow the host's counter left in these slots is not the
        // guest's.
        let stale = Msr::new(IA32_PERF_GLOBAL_STATUS).read() & (counting as u64 | fixed_bits);
        if stale != 0 {
            Msr::new(IA32_PERF_GLOBAL_OVF_CTRL).write(stale);
        }
        Msr::new(IA32_PERF_GLOBAL_CTRL).write(counting as u64 | fixed_bits);
    } else if amd_perf_global() {
        Msr::new(0xc000_0301).write(h.global | counting as u64);
    }
    h
}

/// After the run (interrupts still off): the guest's counts back into `p`,
/// the host's PMU as it was. `true`: a PMI for the guest.
unsafe fn pmu_exit(p: &mut crate::common::vpmu::GuestPmu, h: &HostPmu) -> bool {
    use crate::common::vpmu::*;
    use x86_64::registers::model_specific::Msr;
    let mut ctr = p.ctr;
    let mut fixed = p.fixed_ctr;
    let mut status = 0;
    if p.intel() {
        Msr::new(IA32_PERF_GLOBAL_CTRL).write(0);
        status = Msr::new(IA32_PERF_GLOBAL_STATUS).read();
    }
    let ctr_alias = if p.intel() && pmc_full_width() {
        0x4c1 - IA32_PMC0
    } else {
        0
    };
    for i in 0..p.gp {
        if h.counting & (1 << i) == 0 {
            continue;
        }
        let (sel, c) = p.hw_msrs(i);
        Msr::new(sel).write(0);
        ctr[i] = Msr::new(c).read();
        Msr::new(c + ctr_alias).write(h.ctr[i]);
        Msr::new(sel).write(h.sel[i]);
    }
    if p.intel() {
        if p.fixed > 0 {
            Msr::new(IA32_FIXED_CTR_CTRL).write(0);
            for i in 0..p.fixed {
                fixed[i] = Msr::new(IA32_FIXED_CTR0 + i as u32).read();
                Msr::new(IA32_FIXED_CTR0 + i as u32).write(h.fixed_ctr[i]);
            }
            Msr::new(IA32_FIXED_CTR_CTRL).write(h.fixed_ctrl);
        }
        // The guest's overflows are its own: cleared for the host.
        let guest_bits = status & p.global_mask();
        if guest_bits != 0 {
            Msr::new(IA32_PERF_GLOBAL_OVF_CTRL).write(guest_bits);
        }
        Msr::new(IA32_PERF_GLOBAL_CTRL).write(h.global);
        // Only the counters the guest ran can have overflowed for it.
        let ran = h.counting as u64 | (p.global_ctrl & (((1u64 << p.fixed) - 1) << 32));
        status &= ran;
    } else if amd_perf_global() {
        Msr::new(0xc000_0301).write(h.global);
    }
    // A counter that did not run keeps its value (`after_run` reads them
    // all back).
    p.after_run(&ctr, &fixed, status)
}

unsafe fn dr_enter(g: &GuestDr, own_dr6: bool) {
    let mut touched = false;
    if read_dr(7) & DR7_ENABLES != 0 {
        write_dr(7, 0x400);
        touched = true;
    }
    for (i, &v) in g.db.iter().enumerate() {
        if read_dr(i) != v {
            write_dr(i, v);
            touched = true;
        }
    }
    if touched {
        crate::watchpoint::forget_this_cpu();
    }
    if own_dr6 && read_dr(6) != g.dr6 {
        write_dr(6, g.dr6);
    }
}

/// Keep what the guest left in DR0-DR3 (and DR6 on VT-x), and leave the CPU
/// safe for the host: no breakpoint enabled (VT-x already sets DR7 to 0x400
/// on exit; AMD-V is made to match) and no stale match bit in DR6, which
/// the host's `#DB` handler would otherwise pin on its own watchpoints.
unsafe fn dr_exit(g: &mut GuestDr, own_dr6: bool) {
    for (i, v) in g.db.iter_mut().enumerate() {
        *v = read_dr(i);
    }
    let dr6 = read_dr(6);
    if own_dr6 {
        g.dr6 = dr6;
    }
    if read_dr(7) & DR7_ENABLES != 0 {
        write_dr(7, 0x400);
    }
    if dr6 != DR6_RESET {
        write_dr(6, DR6_RESET);
    }
}

/// Contiguous frames, all bits set: the I/O and MSR permission maps every
/// guest shares, which make every port and every MSR exit.
fn all_ones(frames: usize) -> Option<Vec<PhysFrame>> {
    let f = PhysFrame::new_contiguous(frames, 0);
    if f.len() != frames {
        return None;
    }
    unsafe {
        core::ptr::write_bytes(phys_to_virt(f[0].paddr()) as *mut u8, 0xff, frames * 4096);
    }
    Some(f)
}

/// Whether this machine can run vCPUs (VT-x or AMD-V, not `kvm=off`).
pub fn available() -> bool {
    support().is_ok()
}

// ---------------------------------------------------------------- AMD SVM

mod svm {
    use super::*;

    // Control area.
    const INTERCEPT_CR: usize = 0x000;
    const INTERCEPT_EXCEPTIONS: usize = 0x008;
    const INTERCEPT_MISC1: usize = 0x00c;
    const INTERCEPT_MISC2: usize = 0x010;
    const IOPM_BASE: usize = 0x040;
    const MSRPM_BASE: usize = 0x048;
    const TSC_OFFSET: usize = 0x050;
    const GUEST_ASID: usize = 0x058;
    const TLB_CONTROL: usize = 0x05c;
    const V_INTR: usize = 0x060;
    const EXITCODE: usize = 0x070;
    const EXITINFO1: usize = 0x078;
    const EXITINFO2: usize = 0x080;
    const NP_ENABLE: usize = 0x090;
    const EVENTINJ: usize = 0x0a8;
    pub(super) const N_CR3: usize = 0x0b0;
    const NRIP: usize = 0x0c8;
    // Save area.
    const ES: usize = 0x400;
    pub(super) const CS: usize = 0x410;
    const SS: usize = 0x420;
    const DS: usize = 0x430;
    const FS: usize = 0x440;
    const GS: usize = 0x450;
    const GDTR: usize = 0x460;
    const LDTR: usize = 0x470;
    const IDTR: usize = 0x480;
    const TR: usize = 0x490;
    pub(super) const CPL: usize = 0x4cb;
    pub(super) const EFER: usize = 0x4d0;
    pub(super) const CR4: usize = 0x548;
    const CR3: usize = 0x550;
    const CR0: usize = 0x558;
    pub(super) const DR7: usize = 0x560;
    pub(super) const DR6: usize = 0x568;
    pub(super) const RFLAGS: usize = 0x570;
    pub(super) const RIP: usize = 0x578;
    pub(super) const RSP: usize = 0x5d8;
    pub(super) const RAX: usize = 0x5f8;
    const STAR: usize = 0x600;
    const LSTAR: usize = 0x608;
    const CSTAR: usize = 0x610;
    const SFMASK: usize = 0x618;
    const KERNEL_GS_BASE: usize = 0x620;
    const SYSENTER_CS: usize = 0x628;
    const SYSENTER_ESP: usize = 0x630;
    const SYSENTER_EIP: usize = 0x638;
    const CR2: usize = 0x640;
    const G_PAT: usize = 0x668;

    const MISC1_INTR: u32 = 1 << 0;
    const MISC1_NMI: u32 = 1 << 1;
    const MISC1_SMI: u32 = 1 << 2;
    const MISC1_INIT: u32 = 1 << 3;
    const MISC1_VINTR: u32 = 1 << 4;
    const INT_STATE: usize = 0x068;
    const EXITINTINFO: usize = 0x088;
    const EXIT_VINTR: u64 = 0x64;
    const MISC1_RDPMC: u32 = 1 << 15;
    const MISC1_CPUID: u32 = 1 << 18;
    const MISC1_IRET: u32 = 1 << 20;
    const MISC1_HLT: u32 = 1 << 24;
    const MISC1_IOIO: u32 = 1 << 27;
    const MISC1_MSR: u32 = 1 << 28;
    const MISC1_SHUTDOWN: u32 = 1 << 31;
    /// VMRUN VMMCALL VMLOAD VMSAVE STGI CLGI SKINIT, MONITOR MWAIT, XSETBV.
    const MISC2: u32 = 0x7f | (1 << 10) | (1 << 11) | (1 << 13);
    /// V_INTR (int_ctl) bits of vGIF: V_GIF, V_GIF_ENABLE.
    const VGIF: u32 = 1 << 9;
    const VGIF_ENABLE: u32 = 1 << 25;
    /// V_INTR bits of vNMI: pending, blocking, enable.
    const VNMI_PENDING: u32 = 1 << 11;
    const VNMI_BLOCKING: u32 = 1 << 12;
    const VNMI_ENABLE: u32 = 1 << 26;
    /// LBR virtualization and (bit 1) virtual VMLOAD/VMSAVE.
    const VIRT_EXT: usize = 0xb8;

    const EXIT_INTR: u64 = 0x60;
    const EXIT_NMI: u64 = 0x61;
    const EXIT_SMI: u64 = 0x62;
    const EXIT_INIT: u64 = 0x63;
    const EXIT_WRITE_CR4: u64 = 0x14;
    const EXIT_EXCP_DB: u64 = 0x41;
    const EXIT_EXCP_UD: u64 = 0x46;
    const EXIT_RDPMC: u64 = 0x6f;
    const EXIT_CPUID: u64 = 0x72;
    const EXIT_IRET: u64 = 0x74;
    const EXIT_HLT: u64 = 0x78;
    const EXIT_IOIO: u64 = 0x7b;
    const EXIT_MSR: u64 = 0x7c;
    const EXIT_SHUTDOWN: u64 = 0x7f;
    const EXIT_VMRUN: u64 = 0x80;
    const EXIT_VMMCALL: u64 = 0x81;
    const EXIT_VMLOAD: u64 = 0x82;
    const EXIT_VMSAVE: u64 = 0x83;
    const EXIT_STGI: u64 = 0x84;
    const EXIT_CLGI: u64 = 0x85;
    const EXIT_SKINIT: u64 = 0x86;
    const EXIT_MONITOR: u64 = 0x8a;
    const EXIT_MWAIT: u64 = 0x8b;
    const EXIT_XSETBV: u64 = 0x8d;
    const EXIT_NPF: u64 = 0x400;

    const EFER_SVME: u64 = 1 << 12;

    /// The maps every SVM guest shares: 12 KiB of I/O bits, 8 KiB of MSR bits.
    static MAPS: spin::Once<Option<(Vec<PhysFrame>, Vec<PhysFrame>)>> = spin::Once::new();

    pub(super) struct Svm {
        vmcb: PhysFrame,
        /// VMSAVE of the host's hidden segment state, put back after the trip.
        host: PhysFrame,
        iopm: PhysAddr,
        msrpm: PhysAddr,
        nmi: crate::common::hwvirt::NmiTrack,
        /// Flush the guest's TLB on the next entry (an emulated CR4 write).
        flush: bool,
        /// The guest's own EFER.SVME (the VMCB's is always set).
        svme: bool,
        /// The global interrupt flag (CLGI / STGI) of a guest using SVM,
        /// without vGIF.
        gif: bool,
        /// The host's vGIF: the guest's GIF is VMCB01's V_GIF, and STGI /
        /// CLGI run without an exit.
        vgif: bool,
        /// The host's virtual VMLOAD/VMSAVE: L1's run without an exit, on
        /// addresses through the nested page tables.
        vls: bool,
        /// Nested SVM: the VMCB L2 runs on, and what L1 asked for.
        pub(super) nested: Option<Nested>,
        /// L2 runs: `nested`'s VMCB is the current one.
        l2: bool,
        /// The interrupt window asked for in L2's VMCB is the host's.
        own_window: bool,
        /// Decode L2's exit as the host's own (L1's map said no).
        pub(super) skip_l1: bool,
    }

    /// A nested guest (L2) of the guest (L1).
    pub(super) struct Nested {
        vmcb02: PhysFrame,
        /// Guest-physical address of L1's VMCB for it.
        pub(super) gpa: u64,
        pub(super) l1: crate::common::hwvirt::SvmIntercepts,
        /// Guest-physical addresses of L1's I/O and MSR maps (read at
        /// each exit that needs them: L2 may change them while it runs).
        iopm: u64,
        msrpm: u64,
        /// L1's TSC offset for L2.
        tsc_offset: u64,
        /// L1's TSC_RATIO for L2 (8.32 fixed point): not 1.0, L2's RDTSC
        /// and RDTSCP exit, to be scaled here (no TSC scaling under us).
        tsc_ratio: u64,
        /// L1's PAUSE filter count, and PAUSEs left before the exit (on a
        /// host without the filter).
        pause_filter: u16,
        pause_left: u16,
        /// L1's V_INTR_MASKING: its own IF (at VMRUN) masks its interrupts.
        vintr_masking: bool,
        /// Intercepts (words 4 and 5) of instructions the guest's CPUID
        /// does not offer: they are #UD in L2, whatever L1 asked for.
        absent: [u32; 2],
        /// L1 gave L2 a virtual interrupt (V_IRQ): VMCB02's V_IRQ is L1's.
        l1_virq: bool,
        /// L2 runs on L1's nested page table (through a shadow).
        pub(super) npt: bool,
        /// L1 turned on vGIF for L2: L2's STGI / CLGI (that L1 does not
        /// intercept) set and clear V_GIF in VMCB02 (bit 9 of V_INTR,
        /// handed back at #VMEXIT).
        vgif: bool,
        /// L1 turned on vNMI for L2: V_NMI_PENDING / V_NMI_BLOCKING in
        /// VMCB02 are ours to act on (an NMI in, blocking until L2's IRET).
        vnmi: bool,
    }

    /// The host's PAUSE filter (CPUID 0x8000000A EDX bit 10).
    fn host_pause_filter() -> bool {
        core::arch::x86_64::__cpuid(0x8000_000a).edx & (1 << 10) != 0
    }

    extern "C" {
        fn eclipse_svm_run(gprs: *mut Gprs, vmcb: u64, host: u64);
    }

    // rdi = &mut Gprs, rsi = VMCB, rdx = host save area. Interrupts and GIF
    // are the caller's: called between CLGI and STGI.
    core::arch::global_asm!(
        "
        .global eclipse_svm_run
    eclipse_svm_run:
        push rbp
        push rbx
        push r12
        push r13
        push r14
        push r15
        push rdi
        push rdx
        push rsi
        mov rax, rdx
        vmsave rax
        mov rax, rsi
        vmload rax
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
        vmrun rax
        mov rax, [rsp + 16]
        mov [rax + 0], rbx
        mov [rax + 8], rcx
        mov [rax + 16], rdx
        mov [rax + 24], rsi
        mov [rax + 32], rdi
        mov [rax + 40], rbp
        mov [rax + 48], r8
        mov [rax + 56], r9
        mov [rax + 64], r10
        mov [rax + 72], r11
        mov [rax + 80], r12
        mov [rax + 88], r13
        mov [rax + 96], r14
        mov [rax + 104], r15
        mov rax, [rsp]
        vmsave rax
        mov rax, [rsp + 8]
        vmload rax
        add rsp, 24
        pop r15
        pop r14
        pop r13
        pop r12
        pop rbx
        pop rbp
        ret
    "
    );

    /// CPUID 8000_000A EDX bit 7: the exit information carries the segment
    /// of string I/O (and instruction bytes).
    fn decode_assists() -> bool {
        core::arch::x86_64::__cpuid(0x8000_000a).edx & (1 << 7) != 0
    }

    fn seg_attrib(s: &Segment) -> u16 {
        let ar = s.ar();
        let present = if s.unusable != 0 { 0 } else { ar & 0x80 };
        ((ar & 0x7f) | present | ((ar >> 4) & 0xf00)) as u16
    }

    impl Svm {
        pub(super) fn new(root: PhysAddr) -> Result<Self, VcpuError> {
            let maps = MAPS.call_once(|| Some((all_ones(3)?, all_ones(2)?)));
            let (iopm, msrpm) = match maps {
                Some((io, msr)) => (io[0].paddr(), msr[0].paddr()),
                None => return Err(VcpuError::NoMemory),
            };
            let s = Svm {
                vmcb: PhysFrame::new_zero().ok_or(VcpuError::NoMemory)?,
                host: PhysFrame::new_zero().ok_or(VcpuError::NoMemory)?,
                iopm,
                msrpm,
                nmi: Default::default(),
                flush: false,
                svme: false,
                gif: true,
                vgif: core::arch::x86_64::__cpuid(0x8000_000a).edx & (1 << 16) != 0,
                vls: core::arch::x86_64::__cpuid(0x8000_000a).edx & (1 << 15) != 0,
                nested: None,
                l2: false,
                skip_l1: false,
                own_window: false,
            };
            // CR4 writes exit, to be checked against the guest's CPUID.
            s.w32(INTERCEPT_CR, 1 << (16 + 4));
            s.w32(
                INTERCEPT_MISC1,
                MISC1_INTR
                    | MISC1_NMI
                    | MISC1_SMI
                    | MISC1_INIT
                    | MISC1_CPUID
                    | MISC1_RDPMC
                    | MISC1_HLT
                    | MISC1_IOIO
                    | MISC1_MSR
                    | MISC1_SHUTDOWN,
            );
            s.w32(INTERCEPT_MISC2, MISC2);
            // #MC goes to the host; #UD comes here for the force-emulation
            // prefix.
            let ud = if super::super::virt::force_emulation_prefix() {
                1 << 6
            } else {
                0
            };
            let gp = if super::super::virt::vmware_backdoor() {
                1 << 13
            } else {
                0
            };
            s.w32(INTERCEPT_EXCEPTIONS, (1 << 18) | ud | gp);
            s.w64(IOPM_BASE, s.iopm as u64);
            s.w64(MSRPM_BASE, s.msrpm as u64);
            s.w32(GUEST_ASID, 1);
            // V_INTR_MASKING: the guest's IF masks only virtual interrupts;
            // the host's own arrive, and exit, whatever the guest does.
            s.w64(V_INTR, 1 << 24);
            s.w64(NP_ENABLE, 1);
            s.w64(N_CR3, root as u64);
            s.w64(G_PAT, 0x0007_0406_0007_0406);
            s.w64(DR6, 0xffff_0ff0);
            s.w64(DR7, 0x400);
            s.w64(EFER, EFER_SVME);
            Ok(s)
        }

        /// The current VMCB (L2's while it runs).
        fn base(&self) -> usize {
            phys_to_virt(self.paddr())
        }
        fn paddr(&self) -> PhysAddr {
            match (&self.nested, self.l2) {
                (Some(n), true) => n.vmcb02.paddr(),
                _ => self.vmcb.paddr(),
            }
        }
        /// L1's VMCB, whoever runs.
        fn base01(&self) -> usize {
            phys_to_virt(self.vmcb.paddr())
        }
        pub(super) fn r64(&self, off: usize) -> u64 {
            unsafe { ((self.base() + off) as *const u64).read_volatile() }
        }
        pub(super) fn w64(&self, off: usize, v: u64) {
            unsafe { ((self.base() + off) as *mut u64).write_volatile(v) }
        }
        fn w32(&self, off: usize, v: u32) {
            unsafe { ((self.base() + off) as *mut u32).write_volatile(v) }
        }

        fn get_seg(&self, off: usize) -> Segment {
            let b = self.base() + off;
            unsafe {
                let sel = (b as *const u16).read_volatile();
                let attrib = ((b + 2) as *const u16).read_volatile() as u32;
                let limit = ((b + 4) as *const u32).read_volatile();
                let base = ((b + 8) as *const u64).read_volatile();
                let ar = (attrib & 0xff) | ((attrib & 0xf00) << 4);
                Segment::from_ar(base, limit, sel, ar)
            }
        }

        fn set_seg(&self, off: usize, s: &Segment) {
            let b = self.base() + off;
            unsafe {
                (b as *mut u16).write_volatile(s.selector);
                ((b + 2) as *mut u16).write_volatile(seg_attrib(s));
                ((b + 4) as *mut u32).write_volatile(s.limit);
                ((b + 8) as *mut u64).write_volatile(s.base);
            }
        }

        fn get_dt(&self, off: usize) -> DTable {
            DTable {
                limit: self.get_seg(off).limit as u16,
                base: self.get_seg(off).base,
                padding: [0; 3],
            }
        }

        fn set_dt(&self, off: usize, d: &DTable) {
            let b = self.base() + off;
            unsafe {
                ((b + 4) as *mut u32).write_volatile(d.limit as u32);
                ((b + 8) as *mut u64).write_volatile(d.base);
            }
        }

        /// The guest's CR8 (`V_TPR`).
        pub(super) fn cr8(&self) -> u64 {
            unsafe { ((self.base01() + V_INTR) as *const u64).read_volatile() & 0xf }
        }

        pub(super) fn set_cr8(&mut self, v: u64) {
            let p = (self.base01() + V_INTR) as *mut u64;
            unsafe { p.write_volatile((p.read_volatile() & !0xf) | (v & 0xf)) };
        }

        /// The EFER the guest sees.
        fn efer(&self) -> u64 {
            let e = self.r64(EFER);
            if self.l2 || self.svme {
                e
            } else {
                e & !EFER_SVME
            }
        }

        fn set_efer(&mut self, v: u64) {
            if !self.l2 {
                let on = v & EFER_SVME != 0;
                if on != self.svme && self.vgif {
                    // GIF in VMCB01 (V_GIF_ENABLE, V_GIF set); STGI and CLGI
                    // stay intercepted without SVME, for their #UD.
                    let b = self.base01();
                    let ic = unsafe { ((b + V_INTR) as *const u32).read_volatile() };
                    let ic = if on {
                        ic | VGIF_ENABLE | VGIF
                    } else {
                        ic & !VGIF_ENABLE
                    };
                    unsafe { ((b + V_INTR) as *mut u32).write_volatile(ic) };
                    self.stgi_exit(!on);
                    self.clgi_exit(!on);
                }
                if on != self.svme && self.vls {
                    let b = self.base01();
                    let v = unsafe { ((b + VIRT_EXT) as *const u64).read_volatile() };
                    let v = if on { v | 2 } else { v & !2 };
                    unsafe { ((b + VIRT_EXT) as *mut u64).write_volatile(v) };
                    self.misc2_bit(1 << 2 | 1 << 3, !on);
                }
                self.svme = on;
            }
            self.w64(EFER, v | EFER_SVME);
        }

        fn misc2_bit(&mut self, bit: u32, on: bool) {
            let b = self.base01();
            let m = unsafe { ((b + INTERCEPT_MISC2) as *const u32).read_volatile() };
            let m = if on { m | bit } else { m & !bit };
            unsafe { ((b + INTERCEPT_MISC2) as *mut u32).write_volatile(m) };
        }

        fn stgi_exit(&mut self, on: bool) {
            self.misc2_bit(1 << 4, on);
        }

        fn clgi_exit(&mut self, on: bool) {
            self.misc2_bit(1 << 5, on);
        }

        /// L1's GIF (always set while L2 runs).
        pub(super) fn gif(&self) -> bool {
            if self.l2 {
                return true;
            }
            if self.vgif && self.svme {
                return rd32(self.page01(), V_INTR) & VGIF != 0;
            }
            self.gif
        }

        pub(super) fn set_gif(&mut self, on: bool) {
            self.gif = on;
            if self.vgif && self.svme {
                let b = self.base01();
                let ic = unsafe { ((b + V_INTR) as *const u32).read_volatile() };
                let ic = if on { ic | VGIF } else { ic & !VGIF };
                unsafe { ((b + V_INTR) as *mut u32).write_volatile(ic) };
            }
        }

        /// Something waits for GIF: STGI exits (with vGIF it would not).
        pub(super) fn want_gif(&mut self, want: bool) {
            if self.vgif && self.svme && !self.l2 {
                self.stgi_exit(want);
            }
        }

        pub(super) fn get_sregs(&self) -> Sregs {
            Sregs {
                cs: self.get_seg(CS),
                ds: self.get_seg(DS),
                es: self.get_seg(ES),
                fs: self.get_seg(FS),
                gs: self.get_seg(GS),
                ss: self.get_seg(SS),
                tr: self.get_seg(TR),
                ldt: self.get_seg(LDTR),
                gdt: self.get_dt(GDTR),
                idt: self.get_dt(IDTR),
                cr0: self.r64(CR0),
                cr2: self.r64(CR2),
                cr3: self.r64(CR3),
                cr4: self.r64(CR4),
                cr8: self.r64(V_INTR) & 0xf,
                efer: self.efer(),
                ..Sregs::default()
            }
        }

        pub(super) fn set_sregs(&mut self, s: &Sregs) {
            self.set_seg(CS, &s.cs);
            self.set_seg(DS, &s.ds);
            self.set_seg(ES, &s.es);
            self.set_seg(FS, &s.fs);
            self.set_seg(GS, &s.gs);
            self.set_seg(SS, &s.ss);
            self.set_seg(TR, &s.tr);
            self.set_seg(LDTR, &s.ldt);
            self.set_dt(GDTR, &s.gdt);
            self.set_dt(IDTR, &s.idt);
            // CPL is SS.DPL (0 in real mode, where DPL means nothing).
            let cpl = if s.cr0 & 1 == 0 { 0 } else { s.ss.dpl };
            unsafe { ((self.base() + CPL) as *mut u8).write_volatile(cpl) };
            self.w64(CR0, s.cr0);
            self.w64(CR2, s.cr2);
            self.w64(CR3, s.cr3);
            self.w64(CR4, s.cr4);
            self.w64(V_INTR, (self.r64(V_INTR) & !0xf) | (s.cr8 & 0xf));
            self.set_efer(s.efer);
        }

        pub(super) fn get_msr(&self, msr: u32) -> Option<u64> {
            Some(match msr {
                MSR_EFER => self.efer(),
                MSR_STAR => self.r64(STAR),
                MSR_LSTAR => self.r64(LSTAR),
                MSR_CSTAR => self.r64(CSTAR),
                MSR_SFMASK => self.r64(SFMASK),
                MSR_KERNEL_GS_BASE => self.r64(KERNEL_GS_BASE),
                MSR_SYSENTER_CS => self.r64(SYSENTER_CS),
                MSR_SYSENTER_ESP => self.r64(SYSENTER_ESP),
                MSR_SYSENTER_EIP => self.r64(SYSENTER_EIP),
                MSR_FS_BASE => self.get_seg(FS).base,
                MSR_GS_BASE => self.get_seg(GS).base,
                MSR_PAT => self.r64(G_PAT),
                _ => return None,
            })
        }

        pub(super) fn set_msr(&mut self, msr: u32, v: u64) -> bool {
            let off = match msr {
                MSR_EFER => {
                    self.set_efer(v);
                    return true;
                }
                MSR_STAR => STAR,
                MSR_LSTAR => LSTAR,
                MSR_CSTAR => CSTAR,
                MSR_SFMASK => SFMASK,
                MSR_KERNEL_GS_BASE => KERNEL_GS_BASE,
                MSR_SYSENTER_CS => SYSENTER_CS,
                MSR_SYSENTER_ESP => SYSENTER_ESP,
                MSR_SYSENTER_EIP => SYSENTER_EIP,
                MSR_FS_BASE => FS + 8,
                MSR_GS_BASE => GS + 8,
                MSR_PAT => G_PAT,
                _ => return false,
            };
            self.w64(off, v);
            true
        }

        /// Move RIP past an emulated instruction, and out of the STI /
        /// MOV SS shadow it may have been in, as executing it would.
        pub(super) fn skip(&mut self, len: u64) {
            let nrip = self.r64(NRIP);
            let rip = if nrip != 0 { nrip } else { self.r64(RIP) + len };
            self.skip_to(rip);
        }

        /// RIP to `rip`, past an instruction done here.
        fn skip_to(&mut self, rip: u64) {
            self.w64(RIP, rip);
            self.set_shadow(0);
            // A guest single-stepping (TF) gets the #DB the instruction
            // would have raised, DR6.BS set (`kvm_vcpu_do_singlestep`);
            // not our own step over an NMI handler's IRET.
            let trap = crate::common::hwvirt::single_step_trap(
                self.r64(RFLAGS),
                self.nmi.wants_db(),
                self.r64(DR6),
            );
            if let Some(dr6) = trap {
                self.w64(DR6, dr6);
                self.inject_exception(1, None);
            }
        }

        pub(super) fn event_pending(&self) -> bool {
            self.r64(EVENTINJ) & (1 << 31) != 0
        }

        pub(super) fn inject_irq(&mut self, vector: u8) {
            self.w64(EVENTINJ, vector as u64 | (1 << 31));
        }

        pub(super) fn inject_nmi(&mut self) {
            self.w64(EVENTINJ, 2 | (2 << 8) | (1 << 31));
            self.nmi.injected();
            self.sync_nmi_intercepts();
        }

        pub(super) fn flush_next(&mut self) {
            self.flush = true;
        }

        /// An L2 PAUSE that L1 intercepts with a PAUSE filter, on a host
        /// without one: counted, and let through (`true`) until the count
        /// runs out. (L1's threshold needs the hardware's: a gap of a few
        /// cycles cannot be told from the cost of our own exit.)
        fn pause_filtered(&mut self) -> bool {
            let Some(n) = self.nested.as_mut() else {
                return false;
            };
            if host_pause_filter() || n.l1.misc[0] & (1 << 23) == 0 || n.pause_filter == 0 {
                return false;
            }
            n.pause_left = n.pause_left.saturating_sub(1);
            if n.pause_left != 0 {
                return true;
            }
            n.pause_left = n.pause_filter;
            false
        }

        /// See [`super::Vcpu::init_events`].
        pub(super) fn init_events(&mut self) {
            if self.l2 {
                self.l2 = false;
                self.own_window = false;
            }
            self.nested = None;
            self.w64(EVENTINJ, 0);
            self.w64(INT_STATE, 0);
            self.set_gif(true);
            self.flush = true;
        }

        /// L1's TSC_RATIO for the L2 that runs (1.0 otherwise).
        pub(super) fn l2_tsc_ratio(&self) -> u64 {
            match (&self.nested, self.l2) {
                (Some(n), true) => n.tsc_ratio,
                _ => super::TSC_RATIO_ONE,
            }
        }

        pub(super) fn l2_tsc_offset(&self) -> u64 {
            match (&self.nested, self.l2) {
                (Some(n), true) => n.tsc_offset,
                _ => 0,
            }
        }

        pub(super) fn set_tsc_offset(&mut self, off: u64) {
            unsafe { ((self.base01() + TSC_OFFSET) as *mut u64).write_volatile(off) };
            if let (Some(n), true) = (&self.nested, self.l2) {
                let v = off.wrapping_add(n.tsc_offset);
                self.w64(TSC_OFFSET, v);
            }
        }

        /// NMIs are masked: one went in and its IRET has not run yet.
        pub(super) fn nmi_blocked(&self) -> bool {
            self.nmi.blocked()
        }

        /// INIT or KVM_SET_VCPU_EVENTS.
        pub(super) fn set_nmi_masked(&mut self, masked: bool) {
            self.nmi.reset(masked);
            self.sync_nmi_intercepts();
        }

        fn sync_nmi_intercepts(&mut self) {
            let misc = unsafe { ((self.base() + INTERCEPT_MISC1) as *const u32).read_volatile() };
            let misc = if self.nmi.wants_iret() {
                misc | MISC1_IRET
            } else {
                misc & !MISC1_IRET
            };
            self.w32(INTERCEPT_MISC1, misc);
            let exc =
                unsafe { ((self.base() + INTERCEPT_EXCEPTIONS) as *const u32).read_volatile() };
            let exc = if self.nmi.wants_db() {
                exc | 2
            } else {
                exc & !2
            };
            self.w32(INTERCEPT_EXCEPTIONS, exc);
        }

        /// V_IRQ with the VINTR intercept: the guest exits as soon as it
        /// could take an interrupt.
        pub(super) fn set_irq_window(&mut self, on: bool) {
            const BITS: u64 = (1 << 8) | (0xf << 16) | (1 << 20);
            // In L2: the window is ours only while L1 has no virtual
            // interrupt of its own waiting there (then L2 exits to L1 soon
            // enough), and L1's VINTR intercept stays.
            let (l1_virq, l1_vintr) = match (&self.nested, self.l2) {
                (Some(n), true) => (n.l1_virq, n.l1.misc[0] & MISC1_VINTR != 0),
                _ => (false, false),
            };
            if l1_virq {
                return;
            }
            if self.l2 {
                self.own_window = on;
            }
            let v = self.r64(V_INTR);
            let misc = unsafe { ((self.base() + INTERCEPT_MISC1) as *const u32).read_volatile() };
            if on {
                self.w64(V_INTR, v | BITS);
                self.w32(INTERCEPT_MISC1, misc | MISC1_VINTR);
            } else {
                self.w64(V_INTR, v & !BITS);
                if !l1_vintr {
                    self.w32(INTERCEPT_MISC1, misc & !MISC1_VINTR);
                }
            }
        }

        pub(super) fn shadow(&self) -> u8 {
            (self.r64(INT_STATE) & 1) as u8
        }

        pub(super) fn set_shadow(&mut self, shadow: u8) {
            let v = self.r64(INT_STATE) & !1;
            self.w64(INT_STATE, v | (shadow != 0) as u64);
        }

        pub(super) fn inject_exception(&mut self, vector: u8, error: Option<u32>) {
            let mut ev = vector as u64 | (3 << 8) | (1 << 31);
            if let Some(e) = error {
                ev |= (1 << 11) | ((e as u64) << 32);
            }
            self.w64(EVENTINJ, ev);
        }

        pub(super) fn enter(&mut self, gprs: &mut Gprs, flush: bool) -> Raw {
            let flush = flush || core::mem::take(&mut self.flush) || self.l2;
            unsafe { ((self.base() + TLB_CONTROL) as *mut u8).write_volatile(flush as u8) };
            self.w64(NRIP, 0);
            unsafe {
                // With V_INTR_MASKING the host's interrupts reach (and end)
                // the guest only if the host's IF was set at VMRUN: with it
                // clear, a guest that never exits held its CPU for ever, deaf
                // to ticks, kicks and shootdowns (a `jmp $` guest hung the
                // whole machine once there were as many as CPUs). GIF=0 still
                // keeps them off around VMRUN; they are taken once `stgi` and
                // the caller's `without_interrupts` end. Linux's
                // `__svm_vcpu_run` does the same.
                core::arch::asm!("clgi", "sti");
                eclipse_svm_run(gprs, self.paddr() as u64, self.host.paddr() as u64);
                core::arch::asm!("cli", "stgi");
            }
            let ecx = gprs.rcx as u32;
            self.decode(ecx)
        }

        pub(super) fn decode(&mut self, ecx: u32) -> Raw {
            let code = self.r64(EXITCODE);
            let info1 = self.r64(EXITINFO1);
            let info2 = self.r64(EXITINFO2);
            let own = code == EXIT_VINTR && self.own_window;
            // L1's PAUSE filter for L2 (done here: none under us).
            if code == 0x77 && self.l2 && !self.skip_l1 && !own && self.pause_filtered() {
                self.skip(2);
                return Raw::Again;
            }
            if let (Some(n), true, false, false) = (&self.nested, self.l2, self.skip_l1, own) {
                // L1's maps are in its memory: the caller looks.
                match code {
                    0x7b if n.l1.misc[0] & (1 << 27) != 0 => {
                        return Raw::Done(Exit::NestedMap {
                            map: n.iopm,
                            io: true,
                            info1,
                            msr: ecx,
                        })
                    }
                    0x7c if n.l1.misc[0] & (1 << 28) != 0 => {
                        return Raw::Done(Exit::NestedMap {
                            map: n.msrpm,
                            io: false,
                            info1,
                            msr: ecx,
                        })
                    }
                    _ => {}
                }
                if crate::common::hwvirt::svm_l1_wants(&n.l1, code, info1, ecx, &[], &[]) {
                    return Raw::Done(Exit::NestedExit);
                }
                let absent = match code {
                    0x80..=0x9f => n.absent[0] & (1 << (code - 0x80)) != 0,
                    0xa0..=0xbf => n.absent[1] & (1 << (code - 0xa0)) != 0,
                    _ => false,
                };
                let ud_to_l1 = n.l1.exc & (1 << 6) != 0;
                if absent {
                    // #UD in L2: to L1 if it intercepts #UD.
                    if ud_to_l1 {
                        self.w64(EXITCODE, 0x46);
                        self.w64(EXITINFO1, 0);
                        self.w64(EXITINFO2, 0);
                        self.w64(EXITINTINFO, 0);
                        return Raw::Done(Exit::NestedExit);
                    }
                    self.inject_exception(6, None);
                    return Raw::Again;
                }
            }
            // An event whose delivery the exit interrupted is delivered
            // again on the next entry (same layout as EVENTINJ).
            let interrupted = self.r64(EXITINTINFO);
            if interrupted & (1 << 31) != 0 {
                self.w64(EVENTINJ, interrupted);
            }
            match code {
                EXIT_VINTR => Raw::Window,
                EXIT_WRITE_CR4 => Raw::Done(Exit::Cr4Write),
                // VMware's pseudo-counters (0x10000-0x10002) are the
                // backdoor's; the rest the virtual PMU's (a #GP without
                // one, as KVM's `kvm_emulate_rdpmc`).
                EXIT_RDPMC
                    if super::super::virt::vmware_backdoor()
                        && (0x10000..=0x10002).contains(&ecx) =>
                {
                    Raw::Done(Exit::Gp { error: 0 })
                }
                EXIT_RDPMC => Raw::Rdpmc,
                // L2's IRET ends the blocking of L1's virtual NMI for it.
                EXIT_IRET if self.l2 && self.nested.as_ref().is_some_and(|n| n.vnmi) => {
                    let ic = self.r64(V_INTR) & !(VNMI_BLOCKING as u64);
                    self.w64(V_INTR, ic);
                    let wants = self
                        .nested
                        .as_ref()
                        .is_some_and(|n| n.l1.misc[0] & MISC1_IRET != 0);
                    if !wants && !self.nmi.wants_iret() {
                        let misc = unsafe {
                            ((self.base() + INTERCEPT_MISC1) as *const u32).read_volatile()
                        };
                        self.w32(INTERCEPT_MISC1, misc & !MISC1_IRET);
                    }
                    Raw::Again
                }
                EXIT_IRET => {
                    let f = self.nmi.iret_exit(self.r64(RFLAGS));
                    self.w64(RFLAGS, f);
                    self.sync_nmi_intercepts();
                    Raw::Again
                }
                EXIT_EXCP_DB => {
                    match self.nmi.db_exit(self.r64(RFLAGS)) {
                        Some(f) => {
                            self.w64(RFLAGS, f);
                            // The step's BS is not the guest's to see.
                            let dr6 = self.r64(DR6);
                            self.w64(DR6, dr6 & !(1 << 14));
                        }
                        // The guest's own #DB: deliver it.
                        None => self.inject_exception(1, None),
                    }
                    self.sync_nmi_intercepts();
                    // An NMI may be waiting for exactly this.
                    Raw::Done(Exit::Interrupt)
                }
                EXIT_EXCP_UD => Raw::Done(Exit::Ud),
                // A #GP of L1's (L2's go back to it, below the caller).
                0x4d => Raw::Done(Exit::Gp {
                    error: info1 as u32,
                }),
                EXIT_INTR | EXIT_NMI | EXIT_SMI | EXIT_INIT => Raw::Done(Exit::Interrupt),
                EXIT_CPUID => Raw::Cpuid,
                EXIT_MSR if info1 == 0 => Raw::Rdmsr,
                EXIT_MSR => Raw::Wrmsr,
                EXIT_XSETBV => Raw::Xsetbv,
                EXIT_HLT => {
                    self.skip(1);
                    Raw::Done(Exit::Hlt)
                }
                EXIT_IOIO => {
                    let port = (info1 >> 16) as u16;
                    let size = ((info1 >> 4) & 7) as u8;
                    let size = match size {
                        1 => 1,
                        2 => 2,
                        _ => 4,
                    };
                    let out = info1 & 1 == 0;
                    if info1 & (1 << 2) != 0 {
                        // INS / OUTS: the caller moves the data. Segment
                        // bits are there with decode assists; DS otherwise.
                        let addr_size = match (info1 >> 7) & 7 {
                            1 => 2,
                            2 => 4,
                            _ => 8,
                        };
                        let seg = if decode_assists() {
                            ((info1 >> 10) & 7) as u8
                        } else {
                            3
                        };
                        return Raw::Done(Exit::StringIo {
                            port,
                            size,
                            out,
                            rep: info1 & (1 << 3) != 0,
                            addr_size,
                            seg,
                            len: info2.wrapping_sub(self.r64(RIP)) as u8,
                        });
                    }
                    let value = (self.r64(RAX) & 0xffff_ffff) as u32;
                    self.skip_to(info2);
                    Raw::Done(Exit::Io {
                        port,
                        size,
                        out,
                        value,
                    })
                }
                EXIT_NPF if self.l2 && self.nested.as_ref().is_some_and(|n| n.npt) => {
                    Raw::Done(Exit::NestedNpf { gpa: info2, info1 })
                }
                EXIT_NPF => {
                    let access = if info1 & 2 != 0 {
                        MMUFlags::READ | MMUFlags::WRITE
                    } else if info1 & 16 != 0 {
                        MMUFlags::EXECUTE
                    } else {
                        MMUFlags::READ
                    };
                    Raw::Done(Exit::Fault { gpa: info2, access })
                }
                EXIT_SHUTDOWN => Raw::Done(Exit::Shutdown),
                // L2's, on L1's scaled TSC (L1 does not intercept them).
                0x6e if self.l2 => Raw::Tsc { aux: false },
                0x87 if self.l2 => Raw::Tsc { aux: true },
                EXIT_VMMCALL => Raw::Hypercall,
                // SVM for the guest (nested): its own EFER.SVME on, from
                // L1 (an L2's are L1's to intercept, or undefined here).
                EXIT_VMRUN if self.svme && !self.l2 => Raw::Done(Exit::Vmrun),
                // In L2 (L1 lets it through) on L2's own VMCB, as KVM.
                EXIT_VMLOAD | EXIT_VMSAVE if self.svme => Raw::Done(Exit::VmLoadSave {
                    save: code == EXIT_VMSAVE,
                }),
                EXIT_STGI | EXIT_CLGI if self.svme && !self.l2 => {
                    self.set_gif(code == EXIT_STGI);
                    self.skip(3);
                    // An interrupt held back by GIF may go in now; after
                    // CLGI nothing changes.
                    if self.gif {
                        Raw::Done(Exit::GifSet)
                    } else {
                        Raw::Again
                    }
                }
                // L2's own, with L1's vGIF for it: its V_GIF.
                EXIT_STGI | EXIT_CLGI
                    if self.l2 && self.nested.as_ref().is_some_and(|n| n.vgif) =>
                {
                    let ic = self.r64(V_INTR);
                    let ic = if code == EXIT_STGI {
                        ic | VGIF as u64
                    } else {
                        ic & !(VGIF as u64)
                    };
                    self.w64(V_INTR, ic);
                    self.skip(3);
                    Raw::Again
                }
                EXIT_VMRUN | EXIT_VMLOAD | EXIT_VMSAVE | EXIT_STGI | EXIT_CLGI | EXIT_SKINIT
                | EXIT_MONITOR | EXIT_MWAIT => Raw::Ud,
                _ => Raw::Done(Exit::Unhandled { code, info: info1 }),
            }
        }
    }

    /// The VMCB fields VMLOAD and VMSAVE move: FS, GS, LDTR and TR with
    /// their hidden parts, and STAR, LSTAR, CSTAR, SFMASK, KERNEL_GS_BASE,
    /// SYSENTER_CS/ESP/EIP.
    const LOADSAVE: [(usize, usize); 4] = [(FS, 0x20), (LDTR, 0x10), (TR, 0x10), (STAR, 0x40)];
    /// The guest state VMRUN loads from L1's VMCB and #VMEXIT gives back:
    /// ES, CS, SS, DS, GDTR, IDTR, and the single registers.
    const SEGS12: [usize; 6] = [ES, CS, SS, DS, GDTR, IDTR];
    const REGS12: [usize; 10] = [CR4, CR3, CR0, DR7, DR6, RFLAGS, RIP, RSP, RAX, CR2];

    fn rd64(p: &[u8], o: usize) -> u64 {
        let mut b = [0u8; 8];
        b.copy_from_slice(&p[o..o + 8]);
        u64::from_le_bytes(b)
    }

    fn rd32(p: &[u8], o: usize) -> u32 {
        rd64(p, o) as u32
    }

    impl Svm {
        #[allow(clippy::mut_from_ref)]
        fn page01(&self) -> &mut [u8] {
            unsafe { core::slice::from_raw_parts_mut(self.base01() as *mut u8, 4096) }
        }

        /// The VMCB in use (L2's while it runs).
        #[allow(clippy::mut_from_ref)]
        fn page_now(&self) -> &mut [u8] {
            unsafe { core::slice::from_raw_parts_mut(self.base() as *mut u8, 4096) }
        }

        #[allow(clippy::mut_from_ref)]
        pub(super) fn page02(&self) -> Option<&mut [u8]> {
            self.nested.as_ref().map(|n| unsafe {
                core::slice::from_raw_parts_mut(phys_to_virt(n.vmcb02.paddr()) as *mut u8, 4096)
            })
        }

        pub(super) fn in_l2(&self) -> bool {
            self.l2
        }

        pub(super) fn nested_gpa(&self) -> Option<u64> {
            self.nested.as_ref().map(|n| n.gpa)
        }

        /// VMLOAD from L1's `page`.
        pub(super) fn vmload(&mut self, page: &[u8]) {
            let d = self.page_now();
            for (o, l) in LOADSAVE {
                d[o..o + l].copy_from_slice(&page[o..o + l]);
            }
        }

        /// VMSAVE into L1's `page`.
        pub(super) fn vmsave(&self, page: &mut [u8]) {
            let s = self.page_now();
            for (o, l) in LOADSAVE {
                page[o..o + l].copy_from_slice(&s[o..o + l]);
            }
        }

        /// L1's interrupt would end L2 now: L1 intercepts INTR and its own
        /// IF (at VMRUN, with V_INTR_MASKING) lets it in.
        pub(super) fn l1_intr_exit(&self) -> bool {
            match (&self.nested, self.l2) {
                (Some(n), true) if n.l1.intr() => {
                    let rflags = if n.vintr_masking {
                        rd64(self.page01(), RFLAGS)
                    } else {
                        self.r64(RFLAGS)
                    };
                    rflags & (1 << 9) != 0
                }
                _ => false,
            }
        }

        /// In L2 with V_INTR_MASKING: L1's IF (at its VMRUN), which alone
        /// lets L1's interrupts in.
        pub(super) fn l1_if_masks(&self) -> Option<bool> {
            match (&self.nested, self.l2) {
                (Some(n), true) if n.vintr_masking => {
                    Some(rd64(self.page01(), RFLAGS) & (1 << 9) != 0)
                }
                _ => None,
            }
        }

        pub(super) fn l1_holds_intr(&self) -> bool {
            self.l2 && self.nested.as_ref().is_some_and(|n| n.l1.intr())
        }

        pub(super) fn l1_nmi_exit(&self) -> bool {
            matches!((&self.nested, self.l2), (Some(n), true) if n.l1.nmi())
        }

        /// Make L2's exit look like `code` (an interrupt for L1 that L1
        /// intercepts): an event still to go into L2 is reported as
        /// interrupted.
        pub(super) fn nested_set_exit(&mut self, code: u64, info1: u64, info2: u64) {
            self.w64(EXITCODE, code);
            self.w64(EXITINFO1, info1);
            self.w64(EXITINFO2, info2);
            let ev = self.r64(EVENTINJ);
            self.w64(EXITINTINFO, if ev & (1 << 31) != 0 { ev } else { 0 });
            self.w64(EVENTINJ, 0);
        }

        /// VMRUN of `v12` (L1's VMCB at `gpa`): build L2's VMCB and run it
        /// from the next entry. `false` when the state is one hardware
        /// refuses (VMEXIT_INVALID for L1), or no memory.
        #[allow(clippy::too_many_arguments)]
        pub(super) fn nested_enter(
            &mut self,
            v12: &[u8],
            gpa: u64,
            next_rip: u64,
            cr4_ok: bool,
            maxphyaddr: u32,
            absent: [u32; 2],
            pdptes: Option<[u64; 4]>,
            npt: Option<PhysAddr>,
            vgif_ok: bool,
            tsc_ratio: u64,
        ) -> bool {
            use crate::common::hwvirt::{svm_vmrun_state_ok, SvmIntercepts};
            let mut l1 = SvmIntercepts::from_vmcb(v12);
            if !l1.vmrun()
                || rd32(v12, GUEST_ASID) == 0
                || !crate::common::hwvirt::svm_event_inj_ok(rd64(v12, EVENTINJ))
                || (l1.misc[0] & (1 << 28) != 0
                    && !crate::common::hwvirt::svm_map_ok(
                        rd64(v12, MSRPM_BASE),
                        0x2000,
                        maxphyaddr,
                    ))
                || (l1.misc[0] & (1 << 27) != 0
                    && !crate::common::hwvirt::svm_map_ok(rd64(v12, IOPM_BASE), 0x2001, maxphyaddr))
                || pdptes.is_some_and(|p| !crate::common::hwvirt::pae_pdptes_ok(&p, maxphyaddr))
            {
                return false;
            }
            let cs_attrib = rd32(v12, CS + 2) as u16;
            if !svm_vmrun_state_ok(
                rd64(v12, EFER),
                rd64(v12, CR0),
                rd64(v12, CR3),
                cr4_ok,
                rd64(v12, CR4),
                rd64(v12, DR6),
                rd64(v12, DR7),
                cs_attrib,
                maxphyaddr,
            ) {
                return false;
            }
            // vNMI without intercepting real NMIs is refused (APM 15.21.10).
            let vnmi = rd32(v12, V_INTR) & VNMI_ENABLE != 0;
            if vnmi && l1.misc[0] & 2 == 0 {
                return false;
            }
            // VMRUN itself stays (L1 must have asked for it).
            let absent = [absent[0] & !1, absent[1]];
            l1.misc[1] &= !absent[0];
            l1.misc[2] &= !absent[1];
            let frame = match self.nested.take() {
                Some(n) => n.vmcb02,
                None => match PhysFrame::new_zero() {
                    Some(f) => f,
                    None => return false,
                },
            };
            self.nested = Some(Nested {
                vmcb02: frame,
                gpa,
                l1,
                iopm: rd64(v12, IOPM_BASE) & !0xfff,
                msrpm: rd64(v12, MSRPM_BASE) & !0xfff,
                tsc_offset: rd64(v12, TSC_OFFSET),
                tsc_ratio,
                pause_filter: (rd32(v12, 0x3c) >> 16) as u16,
                pause_left: (rd32(v12, 0x3c) >> 16) as u16,
                vintr_masking: rd32(v12, V_INTR) & (1 << 24) != 0,
                absent,
                l1_virq: rd32(v12, V_INTR) & (1 << 8) != 0,
                npt: npt.is_some(),
                vgif: vgif_ok && rd32(v12, V_INTR) & VGIF_ENABLE != 0,
                vnmi,
            });
            let s = self.page01();
            let d = self.page02().unwrap();
            d.fill(0);
            let put64 =
                |d: &mut [u8], o: usize, v: u64| d[o..o + 8].copy_from_slice(&v.to_le_bytes());
            let put32 =
                |d: &mut [u8], o: usize, v: u32| d[o..o + 4].copy_from_slice(&v.to_le_bytes());
            // Control: L1's intercepts and ours.
            put32(d, INTERCEPT_CR, l1.cr | rd32(s, INTERCEPT_CR));
            put32(d, INTERCEPT_CR + 4, l1.dr);
            put32(
                d,
                INTERCEPT_EXCEPTIONS,
                l1.exc | (rd32(s, INTERCEPT_EXCEPTIONS) & !2),
            );
            put32(
                d,
                INTERCEPT_MISC1,
                l1.misc[0] | (rd32(s, INTERCEPT_MISC1) & !(MISC1_VINTR | MISC1_IRET)),
            );
            put32(d, INTERCEPT_MISC2, l1.misc[1] | MISC2 | absent[0]);
            // L1's PAUSE filter count and threshold, on a host with them.
            if host_pause_filter() {
                put32(d, 0x3c, rd32(v12, 0x3c));
            }
            // A scaled TSC for L2: its RDTSC and RDTSCP come here.
            if tsc_ratio != super::TSC_RATIO_ONE {
                let m1 = rd32(d, INTERCEPT_MISC1);
                put32(d, INTERCEPT_MISC1, m1 | 1 << 14);
                let m2 = rd32(d, INTERCEPT_MISC2);
                put32(d, INTERCEPT_MISC2, m2 | 1 << 7);
            }
            put32(d, INTERCEPT_MISC2 + 4, l1.misc[2] | absent[1]);
            put64(d, IOPM_BASE, self.iopm as u64);
            put64(d, MSRPM_BASE, self.msrpm as u64);
            put64(
                d,
                TSC_OFFSET,
                rd64(s, TSC_OFFSET).wrapping_add(rd64(v12, TSC_OFFSET)),
            );
            put32(d, GUEST_ASID, 2);
            // V_TPR, V_IRQ, V_INTR_PRIO, V_IGN_TPR, V_INTR_MASKING (always:
            // the host's interrupts must end L2), and V_INTR_VECTOR.
            let mut ic = rd32(v12, V_INTR) & (0xff | 1 << 8 | 0xf << 16 | 1 << 20);
            if vgif_ok && rd32(v12, V_INTR) & VGIF_ENABLE != 0 {
                ic |= rd32(v12, V_INTR) & VGIF;
            }
            // A virtual NMI L1 left pending goes in now, unless blocked
            // (or another event goes in): blocked then until L2's IRET.
            let mut vnmi_in = false;
            if vnmi {
                ic |= rd32(v12, V_INTR) & (VNMI_PENDING | VNMI_BLOCKING);
                if ic & VNMI_PENDING != 0
                    && ic & VNMI_BLOCKING == 0
                    && rd64(v12, EVENTINJ) & (1 << 31) == 0
                {
                    ic = (ic & !VNMI_PENDING) | VNMI_BLOCKING;
                    vnmi_in = true;
                }
            }
            put64(
                d,
                V_INTR,
                (rd32(v12, V_INTR + 4) as u64) << 32 | (ic | 1 << 24) as u64,
            );
            put64(d, INT_STATE, rd64(v12, INT_STATE) & 1);
            put64(d, EVENTINJ, rd64(v12, EVENTINJ));
            if vnmi_in {
                put64(d, EVENTINJ, 2 | (2 << 8) | (1 << 31));
            }
            if vnmi && ic & VNMI_BLOCKING != 0 {
                let m = rd32(d, INTERCEPT_MISC1);
                put32(d, INTERCEPT_MISC1, m | MISC1_IRET);
            }
            put64(d, NP_ENABLE, 1);
            put64(d, N_CR3, npt.map_or(rd64(s, N_CR3), |r| r as u64));
            // Save area: L2's from L1's VMCB, what VMLOAD loaded from L1's.
            for o in SEGS12 {
                d[o..o + 16].copy_from_slice(&v12[o..o + 16]);
            }
            for (o, l) in LOADSAVE {
                d[o..o + l].copy_from_slice(&s[o..o + l]);
            }
            for o in REGS12 {
                put64(d, o, rd64(v12, o));
            }
            d[CPL] = v12[CPL];
            put64(d, EFER, rd64(v12, EFER) | EFER_SVME);
            put64(
                d,
                G_PAT,
                if npt.is_some() {
                    rd64(v12, G_PAT)
                } else {
                    rd64(s, G_PAT)
                },
            );
            put64(d, 0x670, rd64(s, 0x670));
            // L1 goes on after its VMRUN when L2 exits.
            put64(s, RIP, next_rip);
            self.own_window = false;
            self.l2 = true;
            self.gif = true;
            true
        }

        /// #VMEXIT from L2 to L1: L2's state and the exit into `v12`,
        /// then L1 runs again from after its VMRUN, GIF clear.
        pub(super) fn nested_leave(&mut self, v12: &mut [u8]) {
            let Some(d) = self.page02() else {
                return;
            };
            let s = self.page01();
            for o in SEGS12 {
                v12[o..o + 16].copy_from_slice(&d[o..o + 16]);
            }
            for o in REGS12 {
                v12[o..o + 8].copy_from_slice(&d[o..o + 8]);
            }
            v12[CPL] = d[CPL];
            v12[EFER..EFER + 8].copy_from_slice(&d[EFER..EFER + 8]);
            // V_TPR and V_IRQ back; L1's other bits stay.
            v12[V_INTR] = d[V_INTR];
            if !self.own_window {
                v12[V_INTR + 1] = (v12[V_INTR + 1] & !1) | (d[V_INTR + 1] & 1);
            }
            if self.nested.as_ref().is_some_and(|n| n.vgif) {
                v12[V_INTR + 1] = (v12[V_INTR + 1] & !2) | (d[V_INTR + 1] & 2);
            }
            // V_NMI_PENDING and V_NMI_BLOCKING (bits 11, 12).
            if self.nested.as_ref().is_some_and(|n| n.vnmi) {
                v12[V_INTR + 1] = (v12[V_INTR + 1] & !0x18) | (d[V_INTR + 1] & 0x18);
            }
            v12[INT_STATE..INT_STATE + 8].copy_from_slice(&d[INT_STATE..INT_STATE + 8]);
            // EXITCODE, EXITINFO1, EXITINFO2, EXITINTINFO.
            v12[EXITCODE..EXITCODE + 32].copy_from_slice(&d[EXITCODE..EXITCODE + 32]);
            v12[NRIP..NRIP + 8].copy_from_slice(&d[NRIP..NRIP + 8]);
            v12[EVENTINJ..EVENTINJ + 8].copy_from_slice(&[0; 8]);
            // What L2 left in FS, GS, TR, LDTR and the syscall MSRs is
            // the CPU's now: L1's (it reads them with VMSAVE).
            for (o, l) in LOADSAVE {
                s[o..o + l].copy_from_slice(&d[o..o + l]);
            }
            s[DR7..DR7 + 8].copy_from_slice(&0x400u64.to_le_bytes());
            s[CPL] = 0;
            s[EVENTINJ..EVENTINJ + 8].copy_from_slice(&[0; 8]);
            s[INT_STATE..INT_STATE + 8].copy_from_slice(&[0; 8]);
            self.l2 = false;
            self.own_window = false;
            self.set_gif(false);
            self.flush = true;
            // VMRUN finishes now, on L1's side: a single-step trap of L1
            // (TF at its VMRUN) comes after it, at the next instruction.
            let trap =
                crate::common::hwvirt::single_step_trap(self.r64(RFLAGS), false, self.r64(DR6));
            if let Some(dr6) = trap {
                self.w64(DR6, dr6);
                self.inject_exception(1, None);
            }
        }
    }

    #[allow(dead_code)]
    fn _sizes() {
        let _ = SS;
    }
}

// ---------------------------------------------------------------- Intel VMX

pub(crate) mod vmx;
