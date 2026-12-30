//! What the CPU offers for hardware virtualization (Intel VT-x, AMD-V), as a
//! pure decision over the CPUID words and MSRs the arch code reads.
//!
//! This is the first step of `/dev/kvm`: before the kernel can run a guest it
//! has to know whether the CPU has the extension, whether the firmware left it
//! usable, and whether it carries the two features a QEMU guest cannot do
//! without (nested paging, and on Intel the "unrestricted guest" mode that runs
//! real-mode firmware such as OVMF's reset vector directly). Linux refuses to
//! load `kvm_intel` / `kvm_amd` on the same conditions, and it also clears the
//! `vmx` / `svm` flag from `/proc/cpuinfo` when the firmware locked the
//! extension off. We do the same, so a tool that greps `flags` (QEMU's
//! `kvm-ok`, libvirt) gets the same answer it would get on Linux.
//!
//! Everything here is plain arithmetic over integers so it runs in host unit
//! tests; `bare/arch/x86_64/virt.rs` does the reading.

/// Which extension, and what it lets us do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwVirt {
    /// Intel VT-x, usable: EPT and unrestricted guest present.
    Vmx {
        /// `IA32_VMX_BASIC[30:0]`, written at the head of the VMXON region
        /// and of every VMCS.
        revision: u32,
        /// `IA32_FEATURE_CONTROL` is not locked yet: the kernel has to set
        /// "VMXON outside SMX" and lock it before the first VMXON.
        must_lock_feature_control: bool,
    },
    /// AMD-V (SVM), usable: nested paging present.
    Svm {
        /// Number of address space ids (`CPUID 0x8000_000A EBX`).
        asids: u32,
    },
}

/// Why the CPU cannot run guests. Each one is printed once at boot, so the
/// person who asks "why is there no /dev/kvm" finds the answer in dmesg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoHwVirt {
    /// Neither VMX nor SVM in CPUID (also: running under an emulator or a
    /// hypervisor that hides it).
    Absent,
    /// The firmware locked `IA32_FEATURE_CONTROL` with VMX off
    /// (Intel: "Virtualization Technology" disabled in the BIOS setup).
    VmxLockedOff,
    /// `VM_CR.SVMDIS` set (AMD: "SVM Mode" disabled in the BIOS setup).
    SvmDisabled,
    /// VT-x without the secondary controls, EPT or unrestricted guest.
    VmxNoEpt,
    /// AMD-V without nested paging.
    SvmNoNpt,
    /// `kvm=off` on the kernel command line.
    TurnedOff,
}

impl NoHwVirt {
    /// One line for dmesg, in the words a BIOS setup screen uses.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Absent => "the CPU reports neither VT-x nor AMD-V",
            Self::VmxLockedOff => "VT-x is disabled in the firmware (BIOS setup)",
            Self::SvmDisabled => "SVM (AMD-V) is disabled in the firmware (BIOS setup)",
            Self::VmxNoEpt => "VT-x lacks EPT or unrestricted guest",
            Self::SvmNoNpt => "AMD-V lacks nested paging (NPT)",
            Self::TurnedOff => "kvm=off on the kernel command line",
        }
    }
}

/// `CPUID.1:ECX` bit for VMX.
pub const CPUID1_ECX_VMX: u32 = 1 << 5;
/// `CPUID.8000_0001:ECX` bit for SVM.
pub const CPUID81_ECX_SVM: u32 = 1 << 2;
/// `CPUID.8000_000A:EDX` bit for nested paging.
pub const CPUID8A_EDX_NPT: u32 = 1 << 0;

/// `IA32_FEATURE_CONTROL` (0x3a) bits.
pub mod feature_control {
    /// Lock: no further writes until reset.
    pub const LOCK: u64 = 1 << 0;
    /// VMXON allowed outside SMX (the only mode we use).
    pub const VMX_OUTSIDE_SMX: u64 = 1 << 2;
}

/// `VM_CR` (0xc001_0114) bit: SVM disabled.
pub const VM_CR_SVMDIS: u64 = 1 << 4;

/// Bit 31 of the allowed-1 half of `IA32_VMX_PROCBASED_CTLS`: secondary
/// controls exist.
pub const PROCBASED_SECONDARY: u32 = 1 << 31;
/// Allowed-1 bits of `IA32_VMX_PROCBASED_CTLS2` that we need.
pub const PROCBASED2_EPT: u32 = 1 << 1;
/// Unrestricted guest: real mode and unpaged protected mode run natively.
pub const PROCBASED2_UNRESTRICTED: u32 = 1 << 7;

/// The Intel side. `procbased` and `procbased2` are the **allowed-1** halves
/// (bits 63:32) of the capability MSRs; they are only read when the CPU has
/// VMX, so the caller passes 0 otherwise.
pub fn decide_vmx(
    feature_control: u64,
    vmx_basic: u64,
    procbased_allowed1: u32,
    procbased2_allowed1: u32,
) -> Result<HwVirt, NoHwVirt> {
    let locked = feature_control & feature_control::LOCK != 0;
    if locked && feature_control & feature_control::VMX_OUTSIDE_SMX == 0 {
        return Err(NoHwVirt::VmxLockedOff);
    }
    if procbased_allowed1 & PROCBASED_SECONDARY == 0 {
        return Err(NoHwVirt::VmxNoEpt);
    }
    let need = PROCBASED2_EPT | PROCBASED2_UNRESTRICTED;
    if procbased2_allowed1 & need != need {
        return Err(NoHwVirt::VmxNoEpt);
    }
    Ok(HwVirt::Vmx {
        revision: (vmx_basic & 0x7fff_ffff) as u32,
        must_lock_feature_control: !locked,
    })
}

/// The AMD side.
pub fn decide_svm(vm_cr: u64, svm_ebx: u32, svm_edx: u32) -> Result<HwVirt, NoHwVirt> {
    if vm_cr & VM_CR_SVMDIS != 0 {
        return Err(NoHwVirt::SvmDisabled);
    }
    if svm_edx & CPUID8A_EDX_NPT == 0 {
        return Err(NoHwVirt::SvmNoNpt);
    }
    Ok(HwVirt::Svm { asids: svm_ebx })
}

/// Fold a wanted VMX control word into what its capability MSR allows:
/// bits 31:0 of the MSR are the controls that must be 1, bits 63:32 the
/// ones that may be 1. A wanted control the CPU lacks is dropped.
pub fn vmx_adjust(wanted: u32, cap: u64) -> u32 {
    (wanted | cap as u32) & (cap >> 32) as u32
}

/// `IA32_ARCH_CAPABILITIES` bits a guest is shown from the host's, as
/// Linux's `kvm_get_arch_capabilities`: the "not affected" ones (RDCL_NO 0,
/// SSB_NO 4, MDS_NO 5, PSCHANGE_MC_NO 6, TAA_NO 8, SBDR_SSDP_NO 13,
/// FBSDP_NO 14, PSDP_NO 15, BHI_NO 20, PBRSB_NO 24, GDS_NO 26, RFDS_NO 27,
/// ITS_NO 62), the ones describing what the hardware does (IBRS_ALL 1, RSBA
/// 2, FB_CLEAR 17, RRSBA 19, RFDS_CLEAR 28). Not SKIP_VMENTRY_L1DFLUSH (3,
/// a nested-hypervisor hint), TSX_CTRL_MSR (7) or FB_CLEAR_CTRL (18): the
/// MSRs they announce would #GP.
pub const GUEST_ARCH_CAPABILITIES: u64 = (1 << 0)
    | (1 << 1)
    | (1 << 2)
    | (1 << 4)
    | (1 << 5)
    | (1 << 6)
    | (1 << 8)
    | (1 << 13)
    | (1 << 14)
    | (1 << 15)
    | (1 << 17)
    | (1 << 19)
    | (1 << 20)
    | (1 << 24)
    | (1 << 26)
    | (1 << 27)
    | (1 << 28)
    | (1 << 62);

/// The `/proc/cpuinfo` token, only for an extension the kernel can use.
pub fn cpuinfo_flag(v: &Result<HwVirt, NoHwVirt>) -> Option<&'static str> {
    match v {
        Ok(HwVirt::Vmx { .. }) => Some("vmx"),
        Ok(HwVirt::Svm { .. }) => Some("svm"),
        Err(_) => None,
    }
}

/// A RISC-V guest's load or store, decoded for MMIO emulation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RvAccess {
    /// Bytes: 1, 2, 4 or 8.
    pub len: u8,
    pub write: bool,
    /// The destination (load) or source (store) register, x0..x31.
    pub reg: u8,
    /// A load that sign-extends (LB, LH, LW).
    pub signed: bool,
    /// The instruction's length: 2 (compressed) or 4.
    pub insn_len: u8,
}

/// Decode the integer load or store `insn` (RV64, with the C extension's
/// compressed forms). `None` for anything else (floating-point loads and
/// stores, atomics...), which the kernel does not emulate on MMIO.
pub fn riscv_decode_access(insn: u32) -> Option<RvAccess> {
    if insn & 3 != 3 {
        let c = insn & 0xffff;
        let funct3 = (c >> 13) & 7;
        let rprime = (((c >> 2) & 7) + 8) as u8;
        let acc = |len, write, reg, signed| RvAccess {
            len,
            write,
            reg,
            signed,
            insn_len: 2,
        };
        return match (c & 3, funct3) {
            (0, 2) => Some(acc(4, false, rprime, true)),  // C.LW
            (0, 3) => Some(acc(8, false, rprime, false)), // C.LD
            (0, 6) => Some(acc(4, true, rprime, false)),  // C.SW
            (0, 7) => Some(acc(8, true, rprime, false)),  // C.SD
            (2, 2) | (2, 3) => {
                // C.LWSP, C.LDSP (rd != 0)
                let rd = ((c >> 7) & 0x1f) as u8;
                (rd != 0).then(|| acc(if funct3 == 2 { 4 } else { 8 }, false, rd, funct3 == 2))
            }
            (2, 6) | (2, 7) => Some(acc(
                if funct3 == 6 { 4 } else { 8 },
                true,
                ((c >> 2) & 0x1f) as u8,
                false,
            )), // C.SWSP, C.SDSP
            _ => None,
        };
    }
    let funct3 = (insn >> 12) & 7;
    match insn & 0x7f {
        0x03 => {
            let (len, signed) = match funct3 {
                0 => (1, true),
                1 => (2, true),
                2 => (4, true),
                3 => (8, false),
                4 => (1, false),
                5 => (2, false),
                6 => (4, false),
                _ => return None,
            };
            Some(RvAccess {
                len,
                write: false,
                reg: ((insn >> 7) & 0x1f) as u8,
                signed,
                insn_len: 4,
            })
        }
        0x23 if funct3 <= 3 => Some(RvAccess {
            len: 1 << funct3,
            write: true,
            reg: ((insn >> 20) & 0x1f) as u8,
            signed: false,
            insn_len: 4,
        }),
        _ => None,
    }
}

/// The instruction a guest-page fault describes in `htinst`, as a plain
/// instruction for [`riscv_decode_access`]: a transformed load or store
/// (bit 0 set) has bits 1:0 = 0b01, and bit 1 clear when the original was
/// compressed. `None` when `htinst` says nothing (0) or names an implicit
/// access (a guest page-table walk).
pub fn riscv_htinst_access(htinst: u64) -> Option<RvAccess> {
    if htinst & 1 == 0 {
        return None;
    }
    let compressed = htinst & 2 == 0;
    let mut a = riscv_decode_access((htinst as u32) | 3)?;
    a.insn_len = if compressed { 2 } else { 4 };
    Some(a)
}

/// `IA32_APIC_BASE` bits: BSP, x2APIC mode (EXTD), global enable (EN).
pub const APIC_BASE_BSP: u64 = 1 << 8;
pub const APIC_BASE_EXTD: u64 = 1 << 10;
pub const APIC_BASE_EN: u64 = 1 << 11;

/// Whether the guest's own `wrmsr(IA32_APIC_BASE, new)` over `old` is
/// allowed (`kvm_apic_set_base` for a write not made by the host): no
/// reserved bit (0-7, 9, past `maxphyaddr`, and EXTD without x2APIC in the
/// guest's CPUID), not EXTD without EN, and neither x2APIC to xAPIC nor
/// disabled to x2APIC in one step. Anything else is a #GP. All of it was
/// taken, so a guest probing an x2APIC it was not offered found one, and
/// one that wrote junk moved its APIC page to wherever the junk said.
pub fn apic_base_write_ok(old: u64, new: u64, x2apic: bool, maxphyaddr: u32) -> bool {
    let above = if maxphyaddr >= 64 {
        0
    } else {
        !0u64 << maxphyaddr
    };
    let reserved = above | 0x2ff | if x2apic { 0 } else { APIC_BASE_EXTD };
    if new & reserved != 0 {
        return false;
    }
    let mode = |v: u64| v & (APIC_BASE_EN | APIC_BASE_EXTD);
    let (from, to) = (mode(old), mode(new));
    let x2 = APIC_BASE_EN | APIC_BASE_EXTD;
    if to == APIC_BASE_EXTD {
        return false; // EXTD without EN
    }
    !((from == x2 && to == APIC_BASE_EN) || (from == 0 && to == x2))
}

/// NMI blocking on SVM, which (without vNMI) does not track it: an NMI
/// masks NMIs until the guest's IRET, seen through the IRET intercept, has
/// run. The IRET exit comes before the instruction, so the vCPU steps over
/// it with TF (as Linux's `svm_enable_nmi_window`) and NMIs open at the
/// #DB after it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NmiTrack {
    masked: bool,
    /// Stepping over the IRET: the guest's own TF before it.
    step: Option<bool>,
}

const RFLAGS_TF: u64 = 1 << 8;
const RFLAGS_RF: u64 = 1 << 16;

impl NmiTrack {
    /// An NMI could go in now.
    pub fn blocked(&self) -> bool {
        self.masked
    }

    /// An NMI went in: masked, and the IRET intercept is wanted.
    pub fn injected(&mut self) {
        self.masked = true;
    }

    /// Whether to intercept IRET.
    pub fn wants_iret(&self) -> bool {
        self.masked && self.step.is_none()
    }

    /// Whether to intercept #DB (a step over the IRET in progress).
    pub fn wants_db(&self) -> bool {
        self.step.is_some()
    }

    /// The IRET exit: the guest's RFLAGS to go back in with (TF set to stop
    /// right after the IRET).
    pub fn iret_exit(&mut self, rflags: u64) -> u64 {
        if !self.masked || self.step.is_some() {
            return rflags;
        }
        self.step = Some(rflags & RFLAGS_TF != 0);
        rflags | RFLAGS_TF | RFLAGS_RF
    }

    /// A #DB exit: `Some(rflags)` when it is the end of the step over the
    /// IRET (NMIs open; the #DB is ours, not the guest's), `None` when the
    /// #DB is the guest's own.
    pub fn db_exit(&mut self, rflags: u64) -> Option<u64> {
        let tf = self.step.take()?;
        self.masked = false;
        Some(if tf { rflags } else { rflags & !RFLAGS_TF })
    }

    /// INIT, or user space setting the vCPU's events.
    pub fn reset(&mut self, masked: bool) {
        *self = NmiTrack { masked, step: None };
    }
}

/// The guest's CPUID bits that CR4 bits depend on.
#[derive(Debug, Default, Clone, Copy)]
pub struct Cr4Features {
    pub leaf1_ecx: u32,
    pub leaf7_ebx: u32,
    pub leaf7_ecx: u32,
    pub leaf7_edx: u32,
    pub leaf7_1_eax: u32,
}

/// Whether the guest may move `new` into CR4 (else #GP), as KVM's
/// `kvm_is_valid_cr4` and `kvm_set_cr4` check it: no reserved bit, no bit
/// of a feature its CPUID does not have, PAE and LA57 fixed in long mode,
/// and PCIDE only in long mode with CR3[11:0] zero.
pub fn cr4_write_ok(old: u64, new: u64, f: Cr4Features, long_mode: bool, cr3: u64) -> bool {
    // VME..OSXMMEXCPT (0-10), UMIP, LA57, VMXE, SMXE, FSGSBASE, PCIDE,
    // OSXSAVE, SMEP, SMAP, PKE, CET, PKS, LAM_SUP.
    const KNOWN: u64 = 0x7ff
        | 1 << 11
        | 1 << 12
        | 1 << 13
        | 1 << 14
        | 1 << 16
        | 1 << 17
        | 1 << 18
        | 1 << 20
        | 1 << 21
        | 1 << 22
        | 1 << 23
        | 1 << 24
        | 1 << 28;
    if new & !KNOWN != 0 {
        return false;
    }
    let has = |reg: u32, bit: u32| reg & (1 << bit) != 0;
    let needs: [(u32, bool); 13] = [
        (11, has(f.leaf7_ecx, 2)),                         // UMIP
        (12, has(f.leaf7_ecx, 16)),                        // LA57
        (13, has(f.leaf1_ecx, 5)),                         // VMXE
        (14, has(f.leaf1_ecx, 6)),                         // SMXE
        (16, has(f.leaf7_ebx, 0)),                         // FSGSBASE
        (17, has(f.leaf1_ecx, 17)),                        // PCIDE
        (18, has(f.leaf1_ecx, 26)),                        // OSXSAVE
        (20, has(f.leaf7_ebx, 7)),                         // SMEP
        (21, has(f.leaf7_ebx, 20)),                        // SMAP
        (22, has(f.leaf7_ecx, 3)),                         // PKE
        (23, has(f.leaf7_ecx, 7) || has(f.leaf7_edx, 20)), // CET
        (24, has(f.leaf7_ecx, 31)),                        // PKS
        (28, has(f.leaf7_1_eax, 26)),                      // LAM_SUP
    ];
    if needs.iter().any(|&(bit, ok)| new & (1 << bit) != 0 && !ok) {
        return false;
    }
    if long_mode && (new & (1 << 5) == 0 || (old ^ new) & (1 << 12) != 0) {
        return false;
    }
    // Encender PCIDE (17) pide modo largo y los doce bits bajos de CR3 a cero.
    !(old & (1 << 17) == 0 && new & (1 << 17) != 0 && (!long_mode || cr3 & 0xfff != 0))
}

/// CR4 bits whose change flushes the TLB (`kvm_post_set_cr4`).
pub fn cr4_change_flushes(old: u64, new: u64) -> bool {
    (old ^ new) & (1 << 7 | 1 << 17 | 1 << 20 | 1 << 21 | 1 << 22 | 1 << 5 | 1 << 4) != 0
}

/// After an instruction done here: whether the guest gets a single-step
/// #DB (TF set and not our own step over an NMI handler's IRET), and the
/// DR6 it then reads (BS set).
pub fn single_step_trap(rflags: u64, our_step: bool, dr6: u64) -> Option<u64> {
    (rflags & RFLAGS_TF != 0 && !our_step).then_some(dr6 | 1 << 14)
}

/// A WRMSR of IA32_DEBUGCTL: only LBR, BTF and the four PB bits (0-5)
/// exist; anything else is a #GP (KVM's `DEBUGCTL_RESERVED_BITS`).
pub fn debugctl_ok(value: u64) -> bool {
    value & !0x3f == 0
}

/// A WRMSR of one of the MSRs that hold a linear address (LSTAR, CSTAR,
/// FS_BASE, GS_BASE, KERNEL_GS_BASE): the value must be canonical for the
/// guest's address width (57 bits with LA57 in its CPUID, else 48), or it
/// is a #GP (KVM's `is_noncanonical_msr_address`). Any other MSR passes.
pub fn msr_address_ok(msr: u32, value: u64, la57: bool) -> bool {
    if !matches!(msr, 0xc000_0082 | 0xc000_0083 | 0xc000_0100..=0xc000_0102) {
        return true;
    }
    let bits = if la57 { 57 } else { 48 };
    (((value << (64 - bits)) as i64) >> (64 - bits)) as u64 == value
}

/// A guest's RDMSR (`write` `None`) or WRMSR of a machine-check MSR, as
/// KVM's `get_msr_mce` / `set_msr_mce` allow it: MCG_CAP is read-only,
/// MCG_CTL exists only with MCG_CTL_P (and takes 0 or all ones), a bank
/// past MCG_CAP's count is a #GP, MCi_CTL takes 0 or all ones (bits 10
/// and 0 aside, for old guests), and MCi_STATUS takes only 0 unless an
/// AMD guest set HWCR.McStatusWrEn (bit 18). Any other MSR passes.
pub fn mce_msr_ok(msr: u32, write: Option<u64>, mcg_cap: u64, hwcr: u64, amd: bool) -> bool {
    match msr {
        0x179 => write.is_none(),
        0x17a => true,
        0x17b => mcg_cap & (1 << 8) != 0 && write.map_or(true, |v| v == 0 || v == u64::MAX),
        0x400..=0x47f => {
            let off = msr - 0x400;
            if off / 4 >= (mcg_cap & 0xff) as u32 {
                return false;
            }
            match (off & 3, write) {
                (0, Some(v)) => v == 0 || v | (1 << 10) | 1 == u64::MAX,
                (1, Some(v)) => v == 0 || (amd && hwcr & (1 << 18) != 0),
                _ => true,
            }
        }
        _ => true,
    }
}

/// A guest's RDMSR (`write` `None`) or WRMSR of a speculation-control
/// MSR, as KVM allows it from the guest's CPUID (`leaf7_edx` = CPUID
/// 7.0.EDX, `ext8_ebx` = CPUID 0x80000008.EBX): SPEC_CTRL exists with
/// SPEC_CTRL or AMD's IBRS / STIBP / SSBD and takes only the bits those
/// give; PRED_CMD and FLUSH_CMD are write-only, exist with IBPB and
/// L1D_FLUSH, and take 0 or their one command bit. `None`: not one of
/// these MSRs.
pub fn spec_msr_ok(msr: u32, write: Option<u64>, leaf7_edx: u32, ext8_ebx: u32) -> Option<bool> {
    let spec_ctrl = leaf7_edx & (1 << 26) != 0;
    Some(match msr {
        0x48 => {
            let ibrs = spec_ctrl || ext8_ebx & (1 << 14) != 0;
            let stibp = leaf7_edx & (1 << 27) != 0 || ext8_ebx & (1 << 15) != 0;
            let ssbd = leaf7_edx & (1 << 31) != 0 || ext8_ebx & (1 << 24) != 0;
            if !(spec_ctrl || ibrs || stibp || ssbd) {
                return Some(false);
            }
            let bits = ibrs as u64 | (stibp as u64) << 1 | (ssbd as u64) << 2;
            write.map_or(true, |v| v & !bits == 0)
        }
        0x49 => {
            let ibpb = spec_ctrl || ext8_ebx & (1 << 12) != 0;
            ibpb && matches!(write, Some(0 | 1))
        }
        0x10b => leaf7_edx & (1 << 28) != 0 && matches!(write, Some(0 | 1)),
        _ => return None,
    })
}

/// CPUID.1.EDX as the guest reads it: APIC (bit 9) is clear while
/// IA32_APIC_BASE has the APIC disabled (`kvm_update_cpuid_runtime`).
pub fn cpuid1_edx_for_apic_base(edx: u32, apic_base: u64) -> u32 {
    if apic_base & APIC_BASE_EN == 0 {
        edx & !(1 << 9)
    } else {
        edx
    }
}

/// The x2APIC registers' MSRs: one per xAPIC register, at 0x800 plus its
/// offset over 16.
pub fn x2apic_msr(msr: u32) -> bool {
    (0x800..=0x8ff).contains(&msr)
}

/// `KVM_HC_VAPIC_POLL_IRQ`: a no-op that answers 0.
pub const KVM_HC_VAPIC_POLL_IRQ: u64 = 1;
/// `-KVM_ENOSYS`: what a hypercall nobody implements answers.
pub const KVM_ENOSYS: u64 = (-1000i64) as u64;

/// RAX after the guest's hypercall `nr` (`kvm_emulate_hypercall`): none of
/// the paravirtual services is offered here, so every one but the poll is
/// `-KVM_ENOSYS`.
pub fn hypercall_answer(nr: u64) -> u64 {
    match nr {
        KVM_HC_VAPIC_POLL_IRQ => 0,
        _ => KVM_ENOSYS,
    }
}

/// The counters every x86 CPU has whatever CPUID says, which Linux's KVM
/// answers with no virtual PMU: reads 0, writes are dropped
/// (`kvm_get_msr_common` / `kvm_set_msr_common`): AMD's K7 EVNTSEL0-3 and
/// PERFCTR0-3, Intel's P6 PERFCTR0-1 and EVNTSEL0-1.
pub fn legacy_pmu_msr(msr: u32) -> bool {
    matches!(msr, 0xc001_0000..=0xc001_0007 | 0xc1 | 0xc2 | 0x186 | 0x187)
}

/// Nested SVM: the intercepts L1 asked for in its VMCB (control area
/// words 0-5: CR, DR, exceptions, three of instructions and events).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SvmIntercepts {
    pub cr: u32,
    pub dr: u32,
    pub exc: u32,
    pub misc: [u32; 3],
}

impl SvmIntercepts {
    /// From the first 24 bytes of a VMCB.
    pub fn from_vmcb(ctl: &[u8]) -> Self {
        let w = |o: usize| u32::from_le_bytes([ctl[o], ctl[o + 1], ctl[o + 2], ctl[o + 3]]);
        SvmIntercepts {
            cr: w(0),
            dr: w(4),
            exc: w(8),
            misc: [w(12), w(16), w(20)],
        }
    }

    /// Physical interrupts (INTR).
    pub fn intr(&self) -> bool {
        self.misc[0] & 1 != 0
    }

    pub fn nmi(&self) -> bool {
        self.misc[0] & 2 != 0
    }

    pub fn vmrun(&self) -> bool {
        self.misc[1] & 1 != 0
    }
}

/// A port access (`info1` of an IOIO exit) is in an SVM I/O map: one bit
/// per port, every byte of the access counts.
pub fn svm_iopm_hit(iopm: &[u8], info1: u64) -> bool {
    svm_iopm_hit_at(|i| iopm.get(i).copied(), info1)
}

/// [`svm_iopm_hit`] reading the map's bytes with `byte` (`None`: unreadable,
/// which counts as set).
pub fn svm_iopm_hit_at(mut byte: impl FnMut(usize) -> Option<u8>, info1: u64) -> bool {
    let port = (info1 >> 16) as usize & 0xffff;
    let size = if info1 & 0x10 != 0 {
        1
    } else if info1 & 0x20 != 0 {
        2
    } else {
        4
    };
    (port..port + size).any(|p| byte(p / 8).map_or(true, |b| b & (1 << (p % 8)) != 0))
}

/// An MSR access is in an SVM MSR map: two bits (read, write) per MSR in
/// three ranges; any other MSR always exits.
pub fn svm_msrpm_hit(msrpm: &[u8], msr: u32, write: bool) -> bool {
    svm_msrpm_hit_at(|i| msrpm.get(i).copied(), msr, write)
}

/// [`svm_msrpm_hit`] reading the map's bytes with `byte`.
pub fn svm_msrpm_hit_at(mut byte: impl FnMut(usize) -> Option<u8>, msr: u32, write: bool) -> bool {
    let off = match msr {
        0..=0x1fff => 0,
        0xc000_0000..=0xc000_1fff => 0x800,
        0xc001_0000..=0xc001_1fff => 0x1000,
        _ => return true,
    };
    let bit = 2 * (msr as usize & 0x1fff) + write as usize;
    byte(off + bit / 8).map_or(true, |b| b & (1 << (bit % 8)) != 0)
}

/// Whether exit `code` of L2 goes to L1 (`nested_svm_exit_handled`):
/// physical interrupts and the second-stage faults of L1's own memory are
/// the host's; the rest L1 takes when it intercepts them. `ecx` is the
/// MSR of an MSR exit.
pub fn svm_l1_wants(
    i: &SvmIntercepts,
    code: u64,
    info1: u64,
    ecx: u32,
    iopm: &[u8],
    msrpm: &[u8],
) -> bool {
    let bit = |w: u32, n: u64| w & (1 << n) != 0;
    match code {
        0x00..=0x1f => bit(i.cr, code),
        0x20..=0x3f => bit(i.dr, code - 0x20),
        0x40..=0x5f => bit(i.exc, code - 0x40),
        0x60..=0x63 => false,
        0x7b => bit(i.misc[0], 27) && svm_iopm_hit(iopm, info1),
        0x7c => bit(i.misc[0], 28) && svm_msrpm_hit(msrpm, ecx, info1 & 1 != 0),
        0x64..=0x7f => bit(i.misc[0], code - 0x60),
        0x80..=0x9f => bit(i.misc[1], code - 0x80),
        0xa0..=0xbf => bit(i.misc[2], code - 0xa0),
        0x400 => false,
        _ => true,
    }
}

/// PAE paging's four PDPTEs, as loaded by a MOV to CR3 or a VMRUN into
/// PAE mode without nested paging: a present one with a reserved bit set
/// (1, 2, 5-8, or at or above MAXPHYADDR, NX included) is refused.
pub fn pae_pdptes_ok(pdptes: &[u64; 4], maxphyaddr: u32) -> bool {
    let rsvd = 0x1e6 | !((1u64 << maxphyaddr) - 1);
    pdptes.iter().all(|&e| e & 1 == 0 || e & rsvd == 0)
}

/// An SVM I/O (`len` 0x2001, two pages and a byte) or MSR (0x2000) map at
/// `base` (low 12 bits ignored) lies wholly below MAXPHYADDR.
pub fn svm_map_ok(base: u64, len: u64, maxphyaddr: u32) -> bool {
    (base & !0xfff)
        .checked_add(len)
        .map_or(false, |end| end < (1u64 << maxphyaddr))
}

/// EVENTINJ of a nested VMRUN is one hardware takes: none, or a valid
/// type (0 INTR, 2 NMI, 3 exception below 32 but not 2, 4 software
/// interrupt) with no reserved bits; anything else is VMEXIT_INVALID.
pub fn svm_event_inj_ok(ev: u64) -> bool {
    if ev & (1 << 31) == 0 {
        return true;
    }
    let vector = ev & 0xff;
    // Bits 30:12 are reserved.
    if ev & 0x7fff_f000 != 0 {
        return false;
    }
    match (ev >> 8) & 7 {
        0 | 4 => true,
        2 => true,
        3 => vector < 32 && vector != 2,
        _ => false,
    }
}

/// The guest state of a nested VMRUN that real hardware (and KVM's
/// `__nested_vmcb_check_save`) refuses with VMEXIT_INVALID. `cr4_ok` is
/// CR4 against the guest's CPUID ([`cr4_write_ok`]).
#[allow(clippy::too_many_arguments)]
pub fn svm_vmrun_state_ok(
    efer: u64,
    cr0: u64,
    cr3: u64,
    cr4_ok: bool,
    cr4: u64,
    dr6: u64,
    dr7: u64,
    cs_attrib: u16,
    maxphyaddr: u32,
) -> bool {
    const SVME: u64 = 1 << 12;
    const LME: u64 = 1 << 8;
    // SCE, LME, LMA, NXE, SVME, LMSLE, FFXSR.
    const EFER_OK: u64 = 1 | 1 << 8 | 1 << 10 | 1 << 11 | 1 << 12 | 1 << 13 | 1 << 14;
    const CD: u64 = 1 << 30;
    const NW: u64 = 1 << 29;
    const PG: u64 = 1 << 31;
    if efer & SVME == 0 || efer & !EFER_OK != 0 {
        return false;
    }
    if (cr0 & CD == 0 && cr0 & NW != 0) || cr0 >> 32 != 0 {
        return false;
    }
    if dr6 >> 32 != 0 || dr7 >> 32 != 0 || !cr4_ok {
        return false;
    }
    if efer & LME != 0 && cr0 & PG != 0 {
        let cs_l = cs_attrib & (1 << 9) != 0;
        let cs_d = cs_attrib & (1 << 10) != 0;
        if cr4 & (1 << 5) == 0 || cr0 & 1 == 0 || cr3 >> maxphyaddr != 0 || (cs_l && cs_d) {
            return false;
        }
    }
    true
}

/// What L1's nested page table (AMD NPT, 4 levels) makes of one access of
/// L2's at a guest-physical address: the walk for a shadow table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NptWalk {
    /// L1's guest-physical page (4 KiB) the address falls in.
    pub page: u64,
    /// Every level lets L2 write.
    pub write: bool,
    /// No level forbids executing.
    pub exec: bool,
    /// The leaf's dirty bit is set (after the walk).
    pub dirty: bool,
    /// The entries read, top first: guest-physical address and value
    /// (with the accessed bit, and dirty for a write, set as the walk
    /// sets them).
    pub entries: [(u64, u64); 4],
    pub levels: usize,
}

/// How L1 reads an NPT walk: the access and L1's paging state ("host"
/// for L2).
#[derive(Debug, Clone, Copy)]
pub struct NptAccess {
    pub write: bool,
    pub fetch: bool,
    /// L1's EFER.NXE: the NX bit is reserved without it.
    pub nxe: bool,
    /// L1's CR4.SMEP: a fetch is reported as one with it, as with NXE.
    pub smep: bool,
    /// 1 GiB pages (CPUID PDPE1GB).
    pub gbpages: bool,
    pub maxphyaddr: u32,
}

/// Walk L1's NPT at `ncr3` for `gpa`, reading entries with `read`
/// (`None`: not memory, taken as not present). `Err` is the #NPF error
/// code's low bits for L1 (P, W, U, RSVD, ID; bits 32-33 are the
/// hardware's).
pub fn npt_walk(
    ncr3: u64,
    gpa: u64,
    a: NptAccess,
    mut read: impl FnMut(u64) -> Option<u64>,
) -> Result<NptWalk, u64> {
    const P: u64 = 1;
    const RW: u64 = 2;
    const US: u64 = 4;
    const A: u64 = 1 << 5;
    const D: u64 = 1 << 6;
    const PS: u64 = 1 << 7;
    const NX: u64 = 1 << 63;
    let addr_mask = ((1u64 << 52) - 1) & !0xfff;
    let high = ((1u64 << 52) - 1) & !((1u64 << a.maxphyaddr.min(52)) - 1);
    let nx_rsvd = if a.nxe { 0 } else { NX };
    let fetch_bit = if a.fetch && (a.nxe || a.smep) {
        0x10
    } else {
        0
    };
    let base_err = US | if a.write { RW } else { 0 } | fetch_bit;
    let mut w = NptWalk {
        page: 0,
        write: true,
        exec: true,
        dirty: false,
        entries: [(0, 0); 4],
        levels: 0,
    };
    let mut table = ncr3 & addr_mask;
    let mut user = true;
    for level in (1..=4u32).rev() {
        let shift = 12 + 9 * (level - 1);
        let at = table + ((gpa >> shift) & 0x1ff) * 8;
        let e = read(at).unwrap_or(0);
        w.entries[w.levels] = (at, e);
        w.levels += 1;
        if e & P == 0 {
            return Err(base_err);
        }
        let leaf = level == 1 || (level <= 3 && e & PS != 0);
        let rsvd = high
            | nx_rsvd
            | match (level, leaf) {
                (4, _) => PS | (1 << 8),
                (3, true) if !a.gbpages => PS,
                (3, true) => 0x3fff_e000,
                (3, false) => 1 << 8,
                (2, true) => 0x1f_e000,
                _ => 0,
            };
        if e & rsvd != 0 {
            return Err(base_err | P | 8);
        }
        w.write &= e & RW != 0;
        user &= e & US != 0;
        if a.nxe && e & NX != 0 {
            w.exec = false;
        }
        if leaf {
            let size_mask = (1u64 << shift) - 1;
            w.page = ((e & addr_mask & !size_mask) | (gpa & size_mask)) & !0xfff;
            w.dirty = e & D != 0;
            break;
        }
        table = e & addr_mask;
    }
    if !user || (a.write && !w.write) || (a.fetch && !w.exec) {
        return Err(base_err | P);
    }
    // The walk sets the accessed bits, and dirty on a write.
    for i in 0..w.levels {
        w.entries[i].1 |= A;
    }
    if a.write {
        w.entries[w.levels - 1].1 |= D;
        w.dirty = true;
    }
    Ok(w)
}

/// How an emulated control or debug register access reads to L1's
/// intercepts (kvm-unit-tests "sel cr0 ... emulate").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtlKind {
    Mov,
    Lmsw,
    Clts,
    Smsw,
}

/// The #VMEXIT code an access of L2's to CRn / DRn (`dr`) makes when L1
/// intercepts it, as hardware checks: the CR / DR read and write bits
/// first, then the selective CR0 write (MOV changing bits other than TS
/// and MP; LMSW always, APM 15.9.1). `old_cr0` / `new_cr0`: CR0 around a
/// MOV to CR0.
pub fn svm_ctl_exit(
    l1: &SvmIntercepts,
    dr: bool,
    n: u8,
    write: bool,
    kind: CtlKind,
    old_cr0: u64,
    new_cr0: u64,
) -> Option<u64> {
    let n = n as u32 & 15;
    let bits = if dr { l1.dr } else { l1.cr };
    let bit = if write { 16 + n } else { n };
    if bits & (1 << bit) != 0 {
        let base = if dr { 0x20 } else { 0 };
        return Some(base + bit as u64);
    }
    const SEL_CR0: u32 = 1 << 5;
    if !dr && write && n == 0 && l1.misc[0] & SEL_CR0 != 0 {
        let sel = match kind {
            CtlKind::Lmsw => true,
            CtlKind::Mov => (old_cr0 ^ new_cr0) & !0xa != 0,
            CtlKind::Clts | CtlKind::Smsw => false,
        };
        if sel {
            return Some(0x65);
        }
    }
    None
}

/// A TSC value through an AMD TSC_RATIO (8.32 fixed point).
pub fn scale_tsc(tsc: u64, ratio: u64) -> u64 {
    if ratio == 1 << 32 {
        return tsc;
    }
    ((tsc as u128 * ratio as u128) >> 32) as u64
}

#[cfg(test)]
mod tests {
    #[test]
    fn spec_msrs_follow_cpuid() {
        use super::spec_msr_ok;
        // No feature: every access is a #GP.
        assert_eq!(spec_msr_ok(0x48, None, 0, 0), Some(false));
        assert_eq!(spec_msr_ok(0x48, Some(0), 0, 0), Some(false));
        assert_eq!(spec_msr_ok(0x49, Some(0), 0, 0), Some(false));
        assert_eq!(spec_msr_ok(0x10b, Some(1), 0, 0), Some(false));
        // AMD IBRS + SSBD: SPEC_CTRL bits 0 and 2 only.
        let amd = (1 << 14) | (1 << 24) | (1 << 12);
        assert_eq!(spec_msr_ok(0x48, None, 0, amd), Some(true));
        assert_eq!(spec_msr_ok(0x48, Some(5), 0, amd), Some(true));
        assert_eq!(spec_msr_ok(0x48, Some(2), 0, amd), Some(false));
        // PRED_CMD: write-only, 0 or IBPB.
        assert_eq!(spec_msr_ok(0x49, None, 0, amd), Some(false));
        assert_eq!(spec_msr_ok(0x49, Some(1), 0, amd), Some(true));
        assert_eq!(spec_msr_ok(0x49, Some(2), 0, amd), Some(false));
        // FLUSH_CMD with L1D_FLUSH.
        assert_eq!(spec_msr_ok(0x10b, Some(1), 1 << 28, 0), Some(true));
        assert_eq!(spec_msr_ok(0x10b, Some(4), 1 << 28, 0), Some(false));
        assert_eq!(spec_msr_ok(0x10, None, 0, 0), None);
    }

    #[test]
    fn mce_msrs_as_kvm() {
        use super::mce_msr_ok;
        let cap = 10 | (1 << 8);
        assert!(mce_msr_ok(0x179, None, cap, 0, false));
        assert!(!mce_msr_ok(0x179, Some(0), cap, 0, false));
        assert!(mce_msr_ok(0x17b, Some(u64::MAX), cap, 0, false));
        assert!(!mce_msr_ok(0x17b, Some(5), cap, 0, false));
        assert!(!mce_msr_ok(0x17b, None, 10, 0, false));
        // Bank 9 exists, bank 10 does not.
        assert!(mce_msr_ok(0x400 + 9 * 4 + 2, Some(1), cap, 0, false));
        assert!(!mce_msr_ok(0x400 + 10 * 4, None, cap, 0, false));
        assert!(!mce_msr_ok(0x400 + 10 * 4 + 3, Some(0), cap, 0, false));
        // CTL: 0 or all ones, bits 10 and 0 may be clear.
        assert!(mce_msr_ok(0x400, Some(0), cap, 0, false));
        assert!(mce_msr_ok(0x400, Some(!(1 << 10)), cap, 0, false));
        assert!(!mce_msr_ok(
            0x400,
            Some(0xaaaa_aaaa_aaaa_aaaa),
            cap,
            0,
            false
        ));
        // STATUS: 0 only, unless AMD with HWCR bit 18.
        assert!(!mce_msr_ok(0x401, Some(1), cap, 0, false));
        assert!(!mce_msr_ok(0x401, Some(1), cap, 1 << 18, false));
        assert!(mce_msr_ok(0x401, Some(1), cap, 1 << 18, true));
        assert!(mce_msr_ok(0x401, Some(0), cap, 0, false));
        assert!(mce_msr_ok(0x10, Some(1), 0, 0, false));
    }

    #[test]
    fn msr_address_canonical() {
        use super::msr_address_ok;
        let gs = 0xc000_0101;
        assert!(msr_address_ok(gs, 0x0000_7fff_ffff_f000, false));
        assert!(msr_address_ok(gs, 0xffff_8000_0000_0000, false));
        assert!(!msr_address_ok(gs, 0x0000_8000_0000_0000, false));
        assert!(!msr_address_ok(gs, 0x8000_0000_0000_0000, false));
        assert!(msr_address_ok(gs, 0x0000_8000_0000_0000, true));
        assert!(!msr_address_ok(gs, 0x0100_0000_0000_0000, true));
        for m in [0xc000_0082, 0xc000_0083, 0xc000_0100, 0xc000_0102] {
            assert!(!msr_address_ok(m, 0x8000_0000_0000_0000, false));
        }
        // Not an address MSR: anything goes here.
        assert!(msr_address_ok(0xc000_0081, 0x8000_0000_0000_0000, false));
    }

    #[test]
    fn svm_pdptes_and_maps() {
        assert!(pae_pdptes_ok(
            &[0x1001, 0, 0x2001, 0x3000_0000_0000_0002],
            40
        ));
        assert!(!pae_pdptes_ok(&[0x1001 | (1 << 7), 0, 0, 0], 40));
        assert!(!pae_pdptes_ok(&[0x1001 | (1 << 40), 0, 0, 0], 40));
        assert!(!pae_pdptes_ok(&[0x1001 | (1 << 63), 0, 0, 0], 52));
        let lim = 1u64 << 40;
        assert!(
            !svm_map_ok(lim - 0x2000, 0x2000, 40),
            "MSRPM up to the limit"
        );
        assert!(!svm_map_ok(lim - 0x1000, 0x2000, 40));
        assert!(
            svm_map_ok(lim - 0x3000, 0x2001, 40),
            "IOPM three pages below"
        );
        assert!(svm_map_ok(lim - 0x2002, 0x2001, 40));
        assert!(!svm_map_ok(lim - 0x2000, 0x2001, 40));
        assert!(svm_map_ok(0x41_3fff, 0x2000, 40));
    }

    #[test]
    fn svm_event_inj() {
        use super::svm_event_inj_ok as ok;

        assert!(ok(0));
        assert!(ok(0x8000_0300), "#DE");
        assert!(!ok(0x8000_0302), "exception with vector 2");
        assert!(!ok(0x8000_0320), "exception 32");
        assert!(ok(0x8000_0202), "NMI");
        assert!(!ok(0x8000_0100), "reserved type 1");
        assert!(ok(0x8000_00f1), "interrupt 0xf1");
        assert!(ok(0x8000_0b0e | (4 << 32)), "#PF with error code");
    }

    use super::*;

    #[test]
    fn tsc_ratio_scales() {
        assert_eq!(scale_tsc(1000, 1 << 32), 1000);
        assert_eq!(scale_tsc(1000, 3 << 31), 1500);
        assert_eq!(scale_tsc(1 << 40, 255 << 32), 255 << 40);
        assert_eq!(scale_tsc(u64::MAX, 1 << 31), u64::MAX >> 1);
    }

    #[test]
    fn svm_ctl_exits() {
        let mut l1 = SvmIntercepts {
            cr: 0,
            dr: 0,
            exc: 0,
            misc: [1 << 5, 0, 0],
        };
        // Selective: CD by MOV, MP only by LMSW.
        assert_eq!(
            svm_ctl_exit(&l1, false, 0, true, CtlKind::Mov, 0x11, 0x4000_0011),
            Some(0x65)
        );
        assert_eq!(
            svm_ctl_exit(&l1, false, 0, true, CtlKind::Mov, 0x11, 0x13),
            None
        );
        assert_eq!(
            svm_ctl_exit(&l1, false, 0, true, CtlKind::Lmsw, 0x11, 0x13),
            Some(0x65)
        );
        assert_eq!(
            svm_ctl_exit(&l1, false, 0, true, CtlKind::Clts, 0x19, 0x11),
            None
        );
        // The CR0 write intercept comes first; reads, CR3, DR7.
        l1.cr = (1 << 16) | (1 << 3);
        assert_eq!(
            svm_ctl_exit(&l1, false, 0, true, CtlKind::Mov, 0x11, 0x4000_0011),
            Some(0x10)
        );
        assert_eq!(
            svm_ctl_exit(&l1, false, 3, false, CtlKind::Mov, 0, 0),
            Some(3)
        );
        assert_eq!(svm_ctl_exit(&l1, false, 4, true, CtlKind::Mov, 0, 0), None);
        l1.dr = 1 << 23;
        assert_eq!(
            svm_ctl_exit(&l1, true, 7, true, CtlKind::Mov, 0, 0),
            Some(0x37)
        );
    }

    fn npt_mem() -> alloc::collections::BTreeMap<u64, u64> {
        // ncr3 0x1000: PML4[0] -> 0x2000, PDPT[0] -> 0x3000, PD[0] -> 0x4000,
        // PT[5] -> page 0x9000; PD[1] is a 2 MiB page at 0x40_0000.
        let mut m = alloc::collections::BTreeMap::new();
        m.insert(0x1000, 0x2007);
        m.insert(0x2000, 0x3007);
        m.insert(0x3000, 0x4007);
        m.insert(0x3008, 0x40_0087);
        m.insert(0x4000 + 5 * 8, 0x9007);
        m
    }

    fn npt_acc() -> NptAccess {
        NptAccess {
            write: false,
            fetch: false,
            nxe: true,
            smep: false,
            gbpages: true,
            maxphyaddr: 40,
        }
    }

    #[test]
    fn npt_walk_maps_4k_and_2m() {
        let m = npt_mem();
        let w = npt_walk(0x1000, 0x5123, npt_acc(), |a| m.get(&a).copied()).unwrap();
        assert_eq!(w.page, 0x9000);
        assert!(w.write && w.exec && !w.dirty);
        assert_eq!(w.levels, 4);
        assert_eq!(w.entries[3], (0x4028, 0x9027));
        let w = npt_walk(0x1000, 0x23_4567, npt_acc(), |a| m.get(&a).copied()).unwrap();
        assert_eq!(w.page, 0x43_4000);
        assert_eq!(w.levels, 3);
        let wr = NptAccess {
            write: true,
            ..npt_acc()
        };
        let w = npt_walk(0x1000, 0x5000, wr, |a| m.get(&a).copied()).unwrap();
        assert!(w.dirty);
        assert_eq!(w.entries[3].1, 0x9067);
    }

    #[test]
    fn npt_walk_faults_as_kvm_unit_tests_expect() {
        let mut m = npt_mem();
        // Not present: U only (npt_np 0x100000004).
        assert_eq!(
            npt_walk(0x1000, 0x6000, npt_acc(), |a| m.get(&a).copied()),
            Err(4)
        );
        // User bit clear: P|U (npt_us 0x100000005).
        m.insert(0x4028, 0x9003);
        assert_eq!(
            npt_walk(0x1000, 0x5000, npt_acc(), |a| m.get(&a).copied()),
            Err(5)
        );
        // Read-only, written: P|W|U (npt_rw 0x100000007).
        m.insert(0x4028, 0x9005);
        let wr = NptAccess {
            write: true,
            ..npt_acc()
        };
        assert_eq!(npt_walk(0x1000, 0x5000, wr, |a| m.get(&a).copied()), Err(7));
        // NX, fetched: P|U|ID (npt_nx 0x100000015).
        m.insert(0x4028, 0x9007 | 1 << 63);
        let fx = NptAccess {
            fetch: true,
            ..npt_acc()
        };
        assert_eq!(
            npt_walk(0x1000, 0x5000, fx, |a| m.get(&a).copied()),
            Err(0x15)
        );
        // NX without EFER.NXE is reserved; no ID without NXE or SMEP.
        let fx0 = NptAccess { nxe: false, ..fx };
        assert_eq!(
            npt_walk(0x1000, 0x5000, fx0, |a| m.get(&a).copied()),
            Err(0xd)
        );
        let fx1 = NptAccess { smep: true, ..fx0 };
        assert_eq!(
            npt_walk(0x1000, 0x5000, fx1, |a| m.get(&a).copied()),
            Err(0x1d)
        );
        // Bits above MAXPHYADDR, PML4E bit 8, 2 MiB bits 20:13, 1 GiB
        // without PDPE1GB.
        m.insert(0x4028, 0x9007 | 1 << 45);
        assert_eq!(
            npt_walk(0x1000, 0x5000, npt_acc(), |a| m.get(&a).copied()),
            Err(0xd)
        );
        m.insert(0x1000, 0x2107);
        assert_eq!(
            npt_walk(0x1000, 0x5000, npt_acc(), |a| m.get(&a).copied()),
            Err(0xd)
        );
        m.insert(0x1000, 0x2007);
        m.insert(0x3008, 0x40_2087);
        assert_eq!(
            npt_walk(0x1000, 0x20_0000, npt_acc(), |a| m.get(&a).copied()),
            Err(0xd)
        );
        m.insert(0x2000, 0x87);
        let nogb = NptAccess {
            gbpages: false,
            ..npt_acc()
        };
        assert_eq!(
            npt_walk(0x1000, 0x5000, nogb, |a| m.get(&a).copied()),
            Err(0xd)
        );
        assert_eq!(
            npt_walk(0x1000, 0x5000, npt_acc(), |a| m.get(&a).copied()).map(|w| w.page),
            Ok(0x5000)
        );
    }

    #[test]
    fn svm_maps_and_intercepts_decide_what_l1_takes() {
        let mut msrpm = alloc::vec![0u8; 8192];
        let mut iopm = alloc::vec![0u8; 12288];
        // MSR 0x10 write, 0xc0000080 read; port 0x80.
        msrpm[(2 * 0x10 + 1) / 8] |= 1 << ((2 * 0x10 + 1) % 8);
        msrpm[0x800 + (2 * 0x80) / 8] |= 1 << ((2 * 0x80) % 8);
        iopm[0x80 / 8] |= 1 << (0x80 % 8);
        assert!(svm_msrpm_hit(&msrpm, 0x10, true));
        assert!(!svm_msrpm_hit(&msrpm, 0x10, false));
        assert!(svm_msrpm_hit(&msrpm, 0xc000_0080, false));
        assert!(
            svm_msrpm_hit(&msrpm, 0x4000_0000, false),
            "outside the ranges"
        );
        let byte = |port: u64| port << 16 | 0x10;
        assert!(svm_iopm_hit(&iopm, byte(0x80)));
        assert!(!svm_iopm_hit(&iopm, byte(0x81)));
        // A 4-byte access from 0x7e covers 0x80.
        assert!(svm_iopm_hit(&iopm, 0x7e << 16 | 0x40));
        let mut i = SvmIntercepts::default();
        assert!(
            !svm_l1_wants(&i, 0x7c, 1, 0x10, &iopm, &msrpm),
            "MSR intercept off"
        );
        i.misc[0] = 1 << 28 | 1 << 27 | 1 << 18;
        assert!(svm_l1_wants(&i, 0x7c, 1, 0x10, &iopm, &msrpm));
        assert!(svm_l1_wants(&i, 0x7b, byte(0x80), 0, &iopm, &msrpm));
        assert!(svm_l1_wants(&i, 0x72, 0, 0, &iopm, &msrpm), "CPUID");
        assert!(
            !svm_l1_wants(&i, 0x78, 0, 0, &iopm, &msrpm),
            "HLT not asked"
        );
        // Physical interrupts and NPFs stay the host's.
        i.misc[0] |= 1;
        assert!(!svm_l1_wants(&i, 0x60, 0, 0, &iopm, &msrpm));
        assert!(!svm_l1_wants(&i, 0x400, 0, 0, &iopm, &msrpm));
        i.misc[1] = 1 << 1;
        assert!(svm_l1_wants(&i, 0x81, 0, 0, &iopm, &msrpm), "VMMCALL");
        i.exc = 1 << 14;
        assert!(svm_l1_wants(&i, 0x4e, 0, 0, &iopm, &msrpm), "#PF");
        assert!(!svm_l1_wants(&i, 0x46, 0, 0, &iopm, &msrpm), "#UD");
        let ctl = [
            1u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0,
        ];
        let f = SvmIntercepts::from_vmcb(&ctl);
        assert!(f.intr() && f.vmrun() && f.cr == 1);
    }

    #[test]
    fn svm_vmrun_state_checks_match_the_hardware() {
        let efer = 1 << 12 | 1 << 8 | 1 << 10;
        let cr0 = 0x8000_0011;
        let ok = |efer, cr0, cr3, cr4, dr6, dr7, cs| {
            svm_vmrun_state_ok(efer, cr0, cr3, true, cr4, dr6, dr7, cs, 48)
        };
        assert!(ok(efer, cr0, 0x1000, 0x20, 0xffff_0ff0, 0x400, 0x29b));
        assert!(
            !ok(efer & !(1 << 12), cr0, 0x1000, 0x20, 0, 0x400, 0x29b),
            "SVME"
        );
        assert!(
            !ok(efer | 1 << 2, cr0, 0x1000, 0x20, 0, 0x400, 0x29b),
            "EFER reserved"
        );
        assert!(
            !ok(efer, cr0 | 1 << 29, 0x1000, 0x20, 0, 0x400, 0x29b),
            "NW without CD"
        );
        assert!(
            ok(efer, cr0 | 3 << 29, 0x1000, 0x20, 0, 0x400, 0x29b),
            "CD and NW"
        );
        assert!(!ok(efer, cr0 | 1 << 32, 0x1000, 0x20, 0, 0x400, 0x29b));
        assert!(!ok(efer, cr0, 0x1000, 0x20, 1 << 32, 0x400, 0x29b), "DR6");
        assert!(!ok(efer, cr0, 0x1000, 0x20, 0, 1 << 40, 0x29b), "DR7");
        assert!(
            !ok(efer, cr0, 0x1000, 0, 0, 0x400, 0x29b),
            "long mode without PAE"
        );
        assert!(
            !ok(efer, cr0, 1 << 60, 0x20, 0, 0x400, 0x29b),
            "CR3 above MAXPHYADDR"
        );
        assert!(
            !ok(efer, cr0, 0x1000, 0x20, 0, 0x400, 0x69b),
            "CS.L and CS.D"
        );
        // Outside long mode those do not count.
        assert!(ok(1 << 12, 0x11, 1 << 60, 0, 0, 0x400, 0x69b));
        assert!(!svm_vmrun_state_ok(
            efer, cr0, 0x1000, false, 0x20, 0, 0x400, 0x29b, 48
        ));
    }

    #[test]
    fn an_nmi_stays_masked_until_the_step_over_its_iret() {
        let mut t = NmiTrack::default();
        assert!(!t.blocked() && !t.wants_iret() && !t.wants_db());
        t.injected();
        assert!(t.blocked() && t.wants_iret());
        // The IRET exit: still masked, stepping with TF.
        let f = t.iret_exit(0x46);
        assert_eq!(f & (1 << 8), 1 << 8);
        assert!(t.blocked() && !t.wants_iret() && t.wants_db());
        // A second IRET exit while stepping changes nothing.
        assert_eq!(t.iret_exit(0x46), 0x46);
        // The #DB after it: open, and the guest's TF back as it was.
        assert_eq!(t.db_exit(0x146), Some(0x46));
        assert!(!t.blocked() && !t.wants_db());
        // A #DB of the guest's own is not ours.
        assert_eq!(t.db_exit(0x146), None);
    }

    #[test]
    fn a_guest_stepping_through_its_nmi_handler_keeps_its_tf() {
        let mut t = NmiTrack::default();
        t.injected();
        let f = t.iret_exit(0x146);
        assert_eq!(t.db_exit(f), Some(f));
        t.injected();
        t.reset(false);
        assert!(!t.blocked());
    }

    #[test]
    fn cr4_writes_are_checked_against_the_guest_cpuid() {
        let none = Cr4Features::default();
        let pcid = Cr4Features {
            leaf1_ecx: 1 << 17,
            ..Default::default()
        };
        let pae = 1 << 5;
        // Reserved bits (idt_test writes all ones).
        assert!(!cr4_write_ok(0x20, 0xffff_ffff, none, true, 0));
        assert!(!cr4_write_ok(0x20, 0x20 | 1 << 15, none, true, 0));
        // A feature the guest lacks.
        assert!(
            !cr4_write_ok(pae, pae | 1 << 17, none, true, 0),
            "PCIDE without PCID"
        );
        assert!(cr4_write_ok(pae, pae | 1 << 17, pcid, true, 0));
        assert!(
            !cr4_write_ok(pae, pae | 1 << 17, pcid, true, 1),
            "PCIDE with CR3[11:0]"
        );
        assert!(
            !cr4_write_ok(0, 1 << 17, pcid, false, 0),
            "PCIDE outside long mode"
        );
        assert!(
            !cr4_write_ok(pae, pae | 1 << 28, none, true, 0),
            "LAM_SUP without LAM"
        );
        // Long mode keeps PAE and LA57.
        assert!(!cr4_write_ok(pae, 0, none, true, 0));
        assert!(cr4_write_ok(pae, 0, none, false, 0));
        let la57 = Cr4Features {
            leaf7_ecx: 1 << 16,
            ..Default::default()
        };
        assert!(!cr4_write_ok(pae, pae | 1 << 12, la57, true, 0));
        assert!(cr4_write_ok(0, 1 << 12, la57, false, 0));
        // The ordinary bits.
        assert!(cr4_write_ok(pae, pae | 0x6c0 | 1 << 7, none, true, 0));
        assert!(cr4_change_flushes(pae, pae | 1 << 7));
        assert!(!cr4_change_flushes(pae, pae | 1 << 9));
    }

    #[test]
    fn an_emulated_instruction_traps_a_single_stepping_guest() {
        assert_eq!(
            single_step_trap(0x146, false, 0xffff_0ff0),
            Some(0xffff_4ff0)
        );
        assert_eq!(single_step_trap(0x46, false, 0xffff_0ff0), None);
        assert_eq!(
            single_step_trap(0x146, true, 0xffff_0ff0),
            None,
            "our IRET step"
        );
    }

    #[test]
    fn debugctl_takes_only_its_six_bits() {
        assert!(debugctl_ok(0) && debugctl_ok(2) && debugctl_ok(0x3f));
        assert!(!debugctl_ok(0x40) && !debugctl_ok(1 << 63));
    }

    #[test]
    fn cpuid_apic_bit_follows_the_apic_base_enable() {
        let edx = 0x078b_fbff;
        assert_eq!(cpuid1_edx_for_apic_base(edx, 0xfee0_0900), edx);
        assert_eq!(cpuid1_edx_for_apic_base(edx, 0xfee0_0100), edx & !(1 << 9));
    }

    #[test]
    fn the_x2apic_msr_window_is_0x800_to_0x8ff() {
        assert!(x2apic_msr(0x800) && x2apic_msr(0x830) && x2apic_msr(0x8ff));
        assert!(!x2apic_msr(0x7ff) && !x2apic_msr(0x900) && !x2apic_msr(0x1b));
    }

    #[test]
    fn apic_base_writes_are_checked_as_kvm_checks_them() {
        let base = 0xfee0_0000 | APIC_BASE_BSP;
        let xapic = base | APIC_BASE_EN;
        // Disable, re-enable: fine.
        assert!(apic_base_write_ok(xapic, base, false, 39));
        assert!(apic_base_write_ok(base, xapic, false, 39));
        // x2APIC not offered: EXTD is reserved (kvm-unit-tests apic
        // "enable unsupported x2apic").
        assert!(!apic_base_write_ok(
            xapic,
            xapic | APIC_BASE_EXTD,
            false,
            39
        ));
        assert!(apic_base_write_ok(xapic, xapic | APIC_BASE_EXTD, true, 39));
        // Offered, but not from x2APIC back to xAPIC, nor disabled to x2APIC.
        assert!(!apic_base_write_ok(xapic | APIC_BASE_EXTD, xapic, true, 39));
        assert!(!apic_base_write_ok(base, xapic | APIC_BASE_EXTD, true, 39));
        // EXTD alone; reserved low bits; an address past MAXPHYADDR.
        assert!(!apic_base_write_ok(base, base | APIC_BASE_EXTD, true, 39));
        assert!(!apic_base_write_ok(xapic, xapic | 1, false, 39));
        assert!(!apic_base_write_ok(xapic, xapic | (1 << 9), false, 39));
        assert!(!apic_base_write_ok(xapic, xapic | (1 << 39), false, 39));
        assert!(apic_base_write_ok(xapic, xapic | (1 << 38), false, 39));
    }

    #[test]
    fn a_hypercall_nobody_serves_is_kvm_enosys() {
        assert_eq!(hypercall_answer(0), (-1000i64) as u64);
        assert_eq!(hypercall_answer(5), KVM_ENOSYS, "KVM_HC_KICK_CPU");
        assert_eq!(hypercall_answer(KVM_HC_VAPIC_POLL_IRQ), 0);
    }

    #[test]
    fn the_legacy_pmu_counters_are_answered_without_a_pmu() {
        // kvm-unit-tests' start-up zeroes them in every test.
        for m in [
            0xc001_0000,
            0xc001_0004,
            0xc001_0007,
            0xc1,
            0xc2,
            0x186,
            0x187,
        ] {
            assert!(legacy_pmu_msr(m), "{:#x}", m);
        }
        // PERFCTR_CORE's six (not offered) and the next AMD MSR are not.
        for m in [0xc001_0008, 0xc001_0200, 0xc001_0201, 0xc3, 0x188] {
            assert!(!legacy_pmu_msr(m), "{:#x}", m);
        }
    }

    #[test]
    fn guest_arch_capabilities_of_a_cascade_lake() {
        // A Xeon Gold 6230 (Cascade Lake): RDCL_NO IBRS_ALL
        // SKIP_VMENTRY_L1DFLUSH MDS_NO PSCHANGE_MC_NO TSX_CTRL_MSR TAA_NO.
        let host = 0x1eb;
        assert_eq!(host & GUEST_ARCH_CAPABILITIES, 0x163);
        assert_eq!(GUEST_ARCH_CAPABILITIES & (1 << 3 | 1 << 7 | 1 << 18), 0);
    }

    const BASIC: u64 = 0x00da_0400_0000_0004; // revision 4, as QEMU/KVM reports
    const CTLS2: u32 = PROCBASED2_EPT | PROCBASED2_UNRESTRICTED | (1 << 0);

    #[test]
    fn unlocked_feature_control_is_usable_and_must_be_locked_by_us() {
        let v = decide_vmx(0, BASIC, PROCBASED_SECONDARY, CTLS2);
        assert_eq!(
            v,
            Ok(HwVirt::Vmx {
                revision: 4,
                must_lock_feature_control: true
            })
        );
    }

    #[test]
    fn firmware_locked_with_vmx_on_is_usable_as_is() {
        let fc = feature_control::LOCK | feature_control::VMX_OUTSIDE_SMX;
        let v = decide_vmx(fc, BASIC, PROCBASED_SECONDARY, CTLS2);
        assert_eq!(
            v,
            Ok(HwVirt::Vmx {
                revision: 4,
                must_lock_feature_control: false
            })
        );
    }

    #[test]
    fn firmware_locked_with_vmx_off_is_reported_as_the_bios_setting() {
        let v = decide_vmx(feature_control::LOCK, BASIC, PROCBASED_SECONDARY, CTLS2);
        assert_eq!(v, Err(NoHwVirt::VmxLockedOff));
        assert_eq!(cpuinfo_flag(&v), None);
        assert!(v.unwrap_err().reason().contains("BIOS"));
    }

    #[test]
    fn vmx_without_ept_or_unrestricted_guest_is_refused() {
        assert_eq!(
            decide_vmx(0, BASIC, 0, CTLS2),
            Err(NoHwVirt::VmxNoEpt),
            "no secondary controls"
        );
        assert_eq!(
            decide_vmx(0, BASIC, PROCBASED_SECONDARY, PROCBASED2_EPT),
            Err(NoHwVirt::VmxNoEpt),
            "EPT without unrestricted guest"
        );
        assert_eq!(
            decide_vmx(0, BASIC, PROCBASED_SECONDARY, PROCBASED2_UNRESTRICTED),
            Err(NoHwVirt::VmxNoEpt),
            "unrestricted guest without EPT"
        );
    }

    #[test]
    fn revision_drops_bit_31() {
        let basic = (1u64 << 31) | 0x12;
        match decide_vmx(0, basic, PROCBASED_SECONDARY, CTLS2) {
            Ok(HwVirt::Vmx { revision, .. }) => assert_eq!(revision, 0x12),
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn svm_needs_npt_and_firmware_permission() {
        assert_eq!(
            decide_svm(0, 0x8000, CPUID8A_EDX_NPT),
            Ok(HwVirt::Svm { asids: 0x8000 })
        );
        assert_eq!(
            decide_svm(VM_CR_SVMDIS, 0x8000, CPUID8A_EDX_NPT),
            Err(NoHwVirt::SvmDisabled)
        );
        assert_eq!(decide_svm(0, 0x8000, 0), Err(NoHwVirt::SvmNoNpt));
    }

    #[test]
    fn adjust_forces_required_and_drops_forbidden_bits() {
        // must-be-1 = 0x16, may-be-1 = 0xff: 0x100 is dropped, 0x16 forced.
        let cap = (0xffu64 << 32) | 0x16;
        assert_eq!(vmx_adjust(0x101, cap), 0x17);
    }

    #[test]
    fn cpuinfo_flag_names_match_linux() {
        assert_eq!(
            cpuinfo_flag(&decide_svm(0, 1, CPUID8A_EDX_NPT)),
            Some("svm")
        );
        assert_eq!(
            cpuinfo_flag(&decide_vmx(0, BASIC, PROCBASED_SECONDARY, CTLS2)),
            Some("vmx")
        );
        assert_eq!(cpuinfo_flag(&Err(NoHwVirt::Absent)), None);
    }
    #[test]
    fn riscv_loads_and_stores() {
        // lw a1, 0(a0)
        let a = riscv_decode_access(0x0005_2583).unwrap();
        assert_eq!(
            (a.len, a.write, a.reg, a.signed, a.insn_len),
            (4, false, 11, true, 4)
        );
        // sd a1, 8(a0)
        let a = riscv_decode_access(0x00b5_3423).unwrap();
        assert_eq!((a.len, a.write, a.reg, a.insn_len), (8, true, 11, 4));
        // lbu a2, 0(a0)
        let a = riscv_decode_access(0x0005_4603).unwrap();
        assert_eq!((a.len, a.signed, a.reg), (1, false, 12));
        // c.lw a1, 0(a0) = 0x410c; c.sw a1, 0(a0) = 0xc10c
        let a = riscv_decode_access(0x410c).unwrap();
        assert_eq!((a.len, a.write, a.reg, a.insn_len), (4, false, 11, 2));
        let a = riscv_decode_access(0xc10c).unwrap();
        assert_eq!((a.len, a.write, a.reg, a.insn_len), (4, true, 11, 2));
        // fld, amoadd: not emulated
        assert_eq!(riscv_decode_access(0x0005_3587), None);
        assert_eq!(riscv_decode_access(0x00b5_202f), None);
        // htinst of the compressed c.sw: transformed to sw with bit 1 clear.
        let t = (0xc10c_u64 & 0) | 0x00b5_2021;
        let a = riscv_htinst_access(t).unwrap();
        assert_eq!((a.len, a.write, a.reg, a.insn_len), (4, true, 11, 2));
        assert_eq!(riscv_htinst_access(0x3000), None);
    }
}

/// A test guest an architecture provides for the memory self-test
/// (`zircon_object::hypervisor::selftest`): code that loads the 32-bit word
/// at `data_gpa` into its result register and stops (HLT, ECALL, HVC).
#[derive(Debug, Clone, Copy)]
pub struct TestGuest {
    pub code: &'static [u8],
    pub code_gpa: usize,
    pub data_gpa: usize,
    /// Another page the guest needs, and its first bytes (x86: the guest's
    /// own page directory).
    pub aux: Option<(usize, &'static [u8])>,
}
