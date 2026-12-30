//! What `KVM_GET_SUPPORTED_CPUID` may offer a guest, from the host's CPUID:
//! only the features this kernel's VT-x / AMD-V core really virtualizes, as
//! Linux's `kvm_set_cpu_caps()` does with its own lists.
//!
//! A bit the host has but the kernel does not virtualize must not be
//! offered: QEMU's `-cpu host` turns on every offered bit, and then either
//! the guest finds an MSR that #GPs or QEMU itself sees that the rest of the
//! feature is missing. Intel PT is the case that showed it: CPUID.7.EBX[25]
//! was offered without leaf 0x14, so QEMU printed "host doesn't support
//! requested feature: CPUID[eax=07h,ecx=00h].EBX.intel-pt [bit 25]" once per
//! vCPU. Linux offers Intel PT only with `kvm_intel.pt_mode=1`; its default
//! (`pt_mode=0`, PT for the host only) does not, and neither does this.
//!
//! Pure functions, so the host's unit tests cover them.

const fn bits(list: &[u32]) -> u32 {
    let mut m = 0;
    let mut i = 0;
    while i < list.len() {
        m |= 1 << list[i];
        i += 1;
    }
    m
}

/// CPUID.1.ECX: none of what needs an MSR or a mode the kernel does not
/// emulate: DTES64 (2), DS-CPL (4), VMX (5), SMX (6), EST (7), TM2 (8),
/// xTPR (14), PDCM (15, PERF_CAPABILITIES), MONITOR (3), TSC-deadline
/// (24); OSXSAVE (27) follows the guest's CR4 at the CPUID exit. x2APIC (21)
/// stays: the in-kernel local APIC answers its MSRs (KVM offers it always,
/// whatever the host has).
pub const LEAF1_ECX_DROP: u32 = bits(&[2, 3, 4, 5, 6, 7, 8, 14, 15, 24, 27]);
/// CPUID.1.ECX: HYPERVISOR (31) and x2APIC (21), always on.
pub const LEAF1_ECX_SET: u32 = (1 << 31) | (1 << 21);
/// CPUID.1.EDX: no PSN (18), DS (21), ACPI thermal MSRs (22), TM (29),
/// PBE (31), as in Linux.
pub const LEAF1_EDX_DROP: u32 = bits(&[18, 21, 22, 29, 31]);

/// CPUID.7.0.EBX offered (Linux's list): FSGSBASE, TSC_ADJUST, BMI1, HLE,
/// AVX2, FDP_EXCPTN_ONLY, SMEP, BMI2, ERMS, INVPCID, RTM, ZERO_FCS_FDS,
/// AVX512F, AVX512DQ, RDSEED, ADX, SMAP, AVX512IFMA, CLFLUSHOPT, CLWB,
/// AVX512PF, AVX512ER, AVX512CD, SHA, AVX512BW, AVX512VL. Not SGX (2),
/// PQM (12), MPX (14), PQE (15) or Intel PT (25).
pub const LEAF7_EBX_KEEP: u32 = bits(&[
    0, 1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 16, 17, 18, 19, 20, 21, 23, 24, 26, 27, 28, 29, 30, 31,
]);
/// CPUID.7.0.ECX offered: AVX512VBMI, UMIP, PKU, AVX512_VBMI2, GFNI, VAES,
/// VPCLMULQDQ, AVX512_VNNI, AVX512_BITALG, AVX512_VPOPCNTDQ, LA57, RDPID,
/// CLDEMOTE, MOVDIRI, MOVDIR64B. Not WAITPKG (5: UMWAIT is #UD without its
/// VMX control), CET (7), TME (13), Key Locker (23), bus-lock detect (24),
/// ENQCMD (29), SGX_LC (30), PKS (31). OSPKE (4) follows the guest's CR4.
pub const LEAF7_ECX_KEEP: u32 = bits(&[1, 2, 3, 6, 8, 9, 10, 11, 12, 14, 16, 22, 25, 27, 28]);
/// CPUID.7.0.EDX offered: AVX512_4VNNIW, AVX512_4FMAPS, FSRM,
/// AVX512_VP2INTERSECT, MD_CLEAR, RTM_ALWAYS_ABORT, SERIALIZE, TSXLDTRK,
/// SPEC_CTRL (IBRS/IBPB), STIBP, ARCH_CAPABILITIES, SSBD. Not AMX (22, 24,
/// 25: needs XFD), L1D_FLUSH (28) or CORE_CAPABILITIES (30): their MSRs
/// would #GP.
pub const LEAF7_EDX_KEEP: u32 = bits(&[2, 3, 4, 8, 10, 11, 14, 16, 26, 27, 29, 31]);
/// CPUID.7.1.EAX offered: AVX_VNNI (4), AVX512_BF16 (5).
pub const LEAF7_1_EAX_KEEP: u32 = bits(&[4, 5]);

/// CPUID.8000_0001.ECX offered (Linux's list): LAHF_LM, CMP_LEGACY,
/// CR8_LEGACY, ABM, SSE4A, MISALIGNSSE, 3DNOWPREFETCH, OSVW, XOP, FMA4,
/// TBM, TOPOEXT, SVM (2: nested guests, emulated VMRUN). Not IBS (10), SKINIT (12),
/// WDT (13), LWP (15), or PERFCTR_CORE (23): with no virtual PMU its
/// six counters (`MSR_F15H_PERF_CTL0`...) #GP, and kvm-unit-tests' own
/// start-up wrote them in every test before running any.
pub const LEAF8000_0001_ECX_KEEP: u32 = bits(&[0, 1, 2, 4, 5, 6, 7, 8, 9, 11, 16, 21, 22]);

/// XSAVE components (XCR0 bits) a guest may turn on: x87, SSE, AVX, the
/// three AVX-512 ones and PKRU. Not MPX (3, 4: its CPUID bit is not
/// offered) or AMX (17, 18).
pub const XCR0_KEEP: u64 = 0b1110_0111 | (1 << 9);

/// Mask one host CPUID entry (`regs` = eax, ebx, ecx, edx) to what a guest
/// may be offered. `false`: drop the entry.
pub fn mask_supported(leaf: u32, sub: u32, regs: &mut [u32; 4]) -> bool {
    match (leaf, sub) {
        (1, _) => {
            regs[2] = (regs[2] & !LEAF1_ECX_DROP) | LEAF1_ECX_SET;
            regs[3] &= !LEAF1_EDX_DROP;
        }
        (7, 0) => {
            // Sub-leaves 0 and 1 only.
            regs[0] = regs[0].min(1);
            // TSC_ADJUST is the kernel's (an offset per vCPU), whatever the
            // host has, as in Linux.
            regs[1] = (regs[1] & LEAF7_EBX_KEEP) | (1 << 1);
            regs[2] &= LEAF7_ECX_KEEP;
            regs[3] &= LEAF7_EDX_KEEP;
        }
        (7, 1) => *regs = [regs[0] & LEAF7_1_EAX_KEEP, 0, 0, 0],
        (7, _) => return false,
        // No virtual PMU: its counters are not saved or switched.
        (0xa, _) => *regs = [0; 4],
        (0xd, 0) => {
            regs[0] &= XCR0_KEEP as u32;
            regs[3] &= (XCR0_KEEP >> 32) as u32;
        }
        (0xd, 1) => {
            // No IA32_XSS: no supervisor components (Intel PT's state,
            // CET...) for XSAVES. XSAVEOPT/XSAVEC/XGETBV1/XSAVES stay.
            regs[2] = 0;
            regs[3] = 0;
        }
        (0xd, n) => {
            // A component nobody can turn on, or one that describes
            // nothing.
            if n >= 64 || XCR0_KEEP & (1u64 << n) == 0 || regs[0] == 0 {
                return false;
            }
        }
        (0x8000_0001, _) => regs[2] &= LEAF8000_0001_ECX_KEEP,
        // SVM for a nested guest: revision 1, 8 ASIDs, NRIP_SAVE (3) when
        // the host has it, nested paging (0, L2 on a shadow of L1's table),
        // TSC_RATIO (4), PAUSE filter (10), vGIF (16) and vNMI (25), done
        // for L2 by us; the PAUSE filter threshold (12) the host's. No LBR,
        // VMCB clean bits, AVIC...
        (0x8000_000a, _) => {
            let ours = 1 << 4 | 1 << 10 | 1 << 16 | 1 << 25;
            *regs = [1, 8, 0, (regs[3] & (1 << 12 | 1 << 3 | 1)) | ours]
        }
        // AMD's PMU v2 (`PerfMonV2`): no virtual PMU either.
        (0x8000_0022, _) => *regs = [0; 4],
        _ => {}
    }
    true
}

/// With the virtual PMU (a host that has a PMU, `kernel_hal::vpmu`): its
/// counters in leaf 0xA (Intel) or PERFCTR_CORE (AMD, 0x8000_0001.ECX
/// bit 23), on top of [`mask_supported`]. No PerfMonV2 (0x8000_0022) and
/// no PDCM / IA32_PERF_CAPABILITIES: version 2 counters, legacy writes.
pub fn offer_pmu(leaf: u32, regs: &mut [u32; 4], caps: &kernel_hal::vpmu::PmuCaps) {
    use kernel_hal::vpmu::PmuCaps;
    match (leaf, caps) {
        (0xa, PmuCaps::Intel { .. }) => *regs = caps.leaf_a(),
        (0x8000_0001, PmuCaps::Amd { core: true }) => regs[2] |= 1 << 23,
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The host leaf 7 of an i9-10900X (Cascade Lake-X), which offered
    /// Intel PT.
    #[test]
    fn cascade_lake_leaf7_has_no_intel_pt() {
        let mut r = [0, 0xd39f_fffb, 0x0000_0818, 0xbc00_0400];
        assert!(mask_supported(7, 0, &mut r));
        assert_eq!(r[1] & (1 << 25), 0, "Intel PT");
        assert_eq!(r[1] & (1 << 12 | 1 << 15), 0, "RDT");
        // AVX-512F, AVX2, BMI1/2, SMAP, SMEP, CLWB stay.
        for b in [16, 5, 3, 8, 20, 7, 24] {
            assert_ne!(r[1] & (1 << b), 0, "bit {}", b);
        }
        // PKU and AVX512_VNNI stay, OSPKE goes (it follows the guest's CR4).
        assert_ne!(r[2] & (1 << 3), 0);
        assert_ne!(r[2] & (1 << 11), 0);
        assert_eq!(r[2] & (1 << 4), 0);
        // MD_CLEAR, SPEC_CTRL, STIBP, ARCH_CAPABILITIES, SSBD stay, L1D_FLUSH
        // goes.
        assert_eq!(r[3], 0xac00_0400);
    }

    #[test]
    fn leaf7_subleaves() {
        let mut r = [2, 1, 1, 1];
        assert!(mask_supported(7, 0, &mut r));
        assert_eq!(r[0], 1);
        let mut r = [!0, !0, !0, !0];
        assert!(mask_supported(7, 1, &mut r));
        assert_eq!(r, [0x30, 0, 0, 0]);
        assert!(!mask_supported(7, 2, &mut [1, 1, 1, 1]));
    }

    #[test]
    fn leaf1() {
        let mut r = [0, 0, 0x7ffe_fbff, 0xbfeb_fbff];
        assert!(mask_supported(1, 0, &mut r));
        for b in [2, 3, 4, 5, 6, 7, 8, 14, 15, 24, 27] {
            assert_eq!(r[2] & (1 << b), 0, "ecx bit {}", b);
        }
        assert_ne!(r[2] & (1 << 31), 0);
        assert_ne!(r[2] & (1 << 21), 0, "x2APIC, served by the in-kernel APIC");
        assert_ne!(r[2] & (1 << 26), 0, "XSAVE");
        assert_ne!(r[2] & (1 << 28), 0, "AVX");
        assert_eq!(r[3] & (1 << 21 | 1 << 22 | 1 << 29 | 1 << 31), 0);
        assert_ne!(r[3] & (1 << 25 | 1 << 26), 0, "SSE");
        let mut r = [0, 0, 0, 0];
        assert!(mask_supported(1, 0, &mut r));
        assert_ne!(r[2] & (1 << 21), 0, "even on a host without it");
    }

    #[test]
    fn xsave_leaves() {
        // XCR0 x87 SSE AVX MPX(2) AVX-512(3) PKRU AMX.
        let mut r = [0x6_02ff, 0x0a88, 0x2b00, 0];
        assert!(mask_supported(0xd, 0, &mut r));
        assert_eq!(r[0], 0x2e7);
        let mut r = [0xf, 0x0a88, 0x100, 0];
        assert!(mask_supported(0xd, 1, &mut r));
        assert_eq!(r, [0xf, 0x0a88, 0, 0]);
        assert!(mask_supported(0xd, 2, &mut [256, 576, 0, 0]));
        assert!(!mask_supported(0xd, 3, &mut [64, 960, 0, 0]), "MPX");
        assert!(!mask_supported(0xd, 8, &mut [128, 0, 1, 0]), "Intel PT");
        assert!(mask_supported(0xd, 9, &mut [8, 2688, 0, 0]), "PKRU");
        assert!(!mask_supported(0xd, 17, &mut [64, 2752, 2, 0]), "AMX");
        assert!(!mask_supported(0xd, 5, &mut [0, 0, 0, 0]));
    }

    #[test]
    fn svm_and_pmu() {
        let mut r = [0, 0, !0, 0];
        assert!(mask_supported(0x8000_0001, 0, &mut r));
        assert_ne!(r[2] & 4, 0, "SVM, nested");
        let mut r = [!0; 4];
        assert!(mask_supported(0x8000_000a, 0, &mut r));
        assert_eq!(
            r,
            [1, 8, 0, 0x201_1419],
            "NPT, NRIPS, TSC_RATIO, PAUSE filter, vGIF, vNMI"
        );
        let mut r = [!0; 4];
        assert!(mask_supported(0xa, 0, &mut r));
        assert_eq!(r, [0; 4]);
        // AMD: no PERFCTR_CORE and no PerfMonV2 either.
        let mut r = [0, 0, !0, 0];
        assert!(mask_supported(0x8000_0001, 0, &mut r));
        assert_eq!(r[2] & (1 << 23), 0);
        assert_ne!(r[2] & (1 << 0), 0, "LAHF_LM stays");
        let mut r = [!0; 4];
        assert!(mask_supported(0x8000_0022, 0, &mut r));
        assert_eq!(r, [0; 4]);
    }

    #[test]
    fn the_pmu_is_offered_only_from_a_hosts_pmu() {
        use kernel_hal::vpmu::PmuCaps;
        // Intel perfmon v4, 8 counters of 48 bits, 3 fixed ones.
        let host_a = [0x0830_0804 | 4, 0, 0, 0x0603 | (48 << 5)];
        let intel = PmuCaps::from_host(true, host_a, 0).unwrap();
        let mut r = [!0; 4];
        assert!(mask_supported(0xa, 0, &mut r));
        offer_pmu(0xa, &mut r, &intel);
        assert_eq!(r[0] & 0xff, 2, "version 2");
        assert_eq!((r[0] >> 8) & 0xff, 8, "8 counters");
        assert_eq!((r[0] >> 16) & 0xff, 48, "48 bits");
        assert_eq!(r[3] & 0x1f, 3, "3 fixed counters");
        // Without a host PMU (TCG, perfmon v1): none.
        assert!(PmuCaps::from_host(true, [0; 4], 0).is_none());
        assert!(PmuCaps::from_host(true, [1 | 4 << 8 | 48 << 16, 0, 0, 0], 0).is_none());
        // AMD: PERFCTR_CORE back only when the host has it.
        let amd = PmuCaps::from_host(false, [0; 4], 1 << 23).unwrap();
        let mut r = [0, 0, !0, 0];
        assert!(mask_supported(0x8000_0001, 0, &mut r));
        offer_pmu(0x8000_0001, &mut r, &amd);
        assert_ne!(r[2] & (1 << 23), 0);
        assert!(
            PmuCaps::from_host(false, [0; 4], 0).is_none(),
            "no PerfCtrExtCore"
        );
        // Leaf 0xA stays empty on AMD.
        let mut r = [!0; 4];
        assert!(mask_supported(0xa, 0, &mut r));
        offer_pmu(0xa, &mut r, &amd);
        assert_eq!(r, [0; 4]);
    }
}
