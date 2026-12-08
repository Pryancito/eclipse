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

/// The `/proc/cpuinfo` token, only for an extension the kernel can use.
pub fn cpuinfo_flag(v: &Result<HwVirt, NoHwVirt>) -> Option<&'static str> {
    match v {
        Ok(HwVirt::Vmx { .. }) => Some("vmx"),
        Ok(HwVirt::Svm { .. }) => Some("svm"),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
