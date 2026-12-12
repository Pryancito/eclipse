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

#[cfg(test)]
mod tests {
    use super::*;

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
