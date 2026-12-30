//! A guest's virtual PMU: the counters it sees and the rules of their MSRs,
//! as KVM's `intel_pmu_*` / `amd_pmu_*` give them. Pure, so the host's unit
//! tests cover it; the hardware side (loading these into the real counters
//! around a guest's run) is `arch::x86_64::vcpu`'s.
//!
//! The guest gets at most what the host has: Intel architectural perfmon v2
//! (up to 8 general counters and 3 fixed ones, global control and status),
//! or AMD's four legacy counters plus, with PerfCtrExtCore, six core ones.
//! No PEBS, LBR, full-width writes (no PERF_CAPABILITIES) or AMD PerfMonV2.

/// The host PMU a guest's may be cut from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmuCaps {
    /// Architectural perfmon (version 2 or later): `gp` general counters
    /// and `fixed` fixed ones, `width` and `fixed_width` bits wide.
    Intel {
        gp: u8,
        width: u8,
        fixed: u8,
        fixed_width: u8,
        /// CPUID 0xA.EBX: the architectural events the CPU lacks.
        unavailable: u32,
        /// CPUID 0xA.EAX bits 31:24: how many EBX bits mean anything.
        ebx_len: u8,
    },
    /// AMD: 4 legacy counters, or 6 with PerfCtrExtCore; 48 bits wide.
    Amd { core: bool },
}

/// The most of each an Intel guest gets.
pub const INTEL_MAX_GP: u8 = 8;
pub const INTEL_MAX_FIXED: u8 = 3;

impl PmuCaps {
    /// From the host's CPUID: leaf 0xA (`a` = eax, ebx, ecx, edx) on Intel,
    /// 0x8000_0001.ECX on AMD. `None`: nothing a guest can be given
    /// (QEMU's TCG, perfmon v1, a VM without a virtual PMU).
    pub fn from_host(intel: bool, a: [u32; 4], ext1_ecx: u32) -> Option<Self> {
        if intel {
            let version = a[0] & 0xff;
            let gp = ((a[0] >> 8) & 0xff).min(INTEL_MAX_GP as u32) as u8;
            let width = ((a[0] >> 16) & 0xff) as u8;
            if version < 2 || gp == 0 || width < 32 {
                return None;
            }
            Some(Self::Intel {
                gp,
                width,
                fixed: ((a[3] & 0x1f) as u8).min(INTEL_MAX_FIXED),
                fixed_width: ((a[3] >> 5) & 0xff) as u8,
                unavailable: a[1],
                ebx_len: (a[0] >> 24) as u8,
            })
        } else if ext1_ecx & (1 << 23) != 0 {
            // PerfCtrExtCore, as the host's own counters need
            // (`pmu.rs`): the six core counters, the legacy four their
            // aliases. Without it (older parts, a VM or TCG with no
            // virtual PMU) nothing.
            Some(Self::Amd { core: true })
        } else {
            None
        }
    }

    /// CPUID leaf 0xA a guest is offered (Intel; zeros on AMD): version
    /// 2 with this PMU's counters.
    pub fn leaf_a(&self) -> [u32; 4] {
        match *self {
            Self::Intel {
                gp,
                width,
                fixed,
                fixed_width,
                unavailable,
                ebx_len,
            } => [
                2 | (gp as u32) << 8 | (width as u32) << 16 | (ebx_len as u32) << 24,
                unavailable,
                0,
                fixed as u32 | (fixed_width as u32) << 5,
            ],
            Self::Amd { .. } => [0; 4],
        }
    }
}

const SEL_INT: u64 = 1 << 20;
const SEL_EN: u64 = 1 << 22;
/// Intel: bits 63:32 and AnyThread (21, not offered) are reserved.
const INTEL_SEL_RSVD: u64 = 0xffff_ffff_0020_0000;
/// AMD: what KVM's `amd_pmu_refresh` leaves reserved (HostOnly and
/// GuestOnly may be written; the hardware gets GuestOnly whatever they say).
const AMD_SEL_RSVD: u64 = 0xffff_fcf0_0028_0000;

pub const IA32_PMC0: u32 = 0xc1;
pub const IA32_PERFEVTSEL0: u32 = 0x186;
pub const IA32_FIXED_CTR0: u32 = 0x309;
pub const IA32_FIXED_CTR_CTRL: u32 = 0x38d;
pub const IA32_PERF_GLOBAL_STATUS: u32 = 0x38e;
pub const IA32_PERF_GLOBAL_CTRL: u32 = 0x38f;
pub const IA32_PERF_GLOBAL_OVF_CTRL: u32 = 0x390;
pub const AMD_EVNTSEL0: u32 = 0xc001_0000;
pub const AMD_PERFCTR0: u32 = 0xc001_0004;
pub const AMD_PERF_CTL0: u32 = 0xc001_0200;

/// One guest's PMU state: what its MSRs hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestPmu {
    pub caps: PmuCaps,
    /// General counters this guest has (at most the host's).
    pub gp: usize,
    /// Fixed counters (Intel).
    pub fixed: usize,
    pub sel: [u64; 8],
    pub ctr: [u64; 8],
    pub fixed_ctr: [u64; 3],
    pub fixed_ctrl: u64,
    pub global_ctrl: u64,
    pub global_status: u64,
}

impl GuestPmu {
    /// The PMU of a guest whose CPUID gives `leaf_a` (Intel) / has
    /// PerfCtrExtCore (`amd_core`), cut down to the host's `caps`. `None`:
    /// the guest was given no PMU (version 0 / no counters).
    pub fn new(caps: PmuCaps, leaf_a: [u32; 4], amd_core: bool) -> Option<Self> {
        let (gp, fixed) = match caps {
            PmuCaps::Intel { gp, fixed, .. } => {
                if leaf_a[0] & 0xff < 2 {
                    return None;
                }
                let g = (((leaf_a[0] >> 8) & 0xff) as usize).min(gp as usize);
                let f = ((leaf_a[3] & 0x1f) as usize).min(fixed as usize);
                if g == 0 {
                    return None;
                }
                (g, f)
            }
            PmuCaps::Amd { core } => (if core && amd_core { 6 } else { 4 }, 0),
        };
        let mut p = Self {
            caps,
            gp,
            fixed,
            sel: [0; 8],
            ctr: [0; 8],
            fixed_ctr: [0; 3],
            fixed_ctrl: 0,
            global_ctrl: 0,
            global_status: 0,
        };
        // At reset every general counter is enabled globally (SDM 20.2.2).
        p.global_ctrl = p.gp_mask();
        Some(p)
    }

    pub fn intel(&self) -> bool {
        matches!(self.caps, PmuCaps::Intel { .. })
    }

    fn width(&self) -> u32 {
        match self.caps {
            PmuCaps::Intel { width, .. } => width as u32,
            PmuCaps::Amd { .. } => 48,
        }
    }

    fn fixed_width(&self) -> u32 {
        match self.caps {
            PmuCaps::Intel { fixed_width, .. } => fixed_width as u32,
            PmuCaps::Amd { .. } => 48,
        }
    }

    fn gp_mask(&self) -> u64 {
        (1u64 << self.gp) - 1
    }

    /// The GLOBAL_CTRL / GLOBAL_STATUS bits this guest's counters have.
    pub fn global_mask(&self) -> u64 {
        self.gp_mask() | (((1u64 << self.fixed) - 1) << 32)
    }

    fn ctr_mask(&self) -> u64 {
        (1u64 << self.width()) - 1
    }

    fn fixed_mask(&self) -> u64 {
        (1u64 << self.fixed_width()) - 1
    }

    /// Which general counter (event select, counter) an MSR is.
    fn gp_msr(&self, msr: u32) -> Option<(usize, bool)> {
        let n = self.gp as u32;
        if self.intel() {
            if (IA32_PERFEVTSEL0..IA32_PERFEVTSEL0 + n).contains(&msr) {
                return Some(((msr - IA32_PERFEVTSEL0) as usize, true));
            }
            if (IA32_PMC0..IA32_PMC0 + n).contains(&msr) {
                return Some(((msr - IA32_PMC0) as usize, false));
            }
            return None;
        }
        // The legacy four alias the first four core ones.
        if (AMD_EVNTSEL0..AMD_EVNTSEL0 + 4).contains(&msr) {
            return Some(((msr - AMD_EVNTSEL0) as usize, true));
        }
        if (AMD_PERFCTR0..AMD_PERFCTR0 + 4).contains(&msr) {
            return Some(((msr - AMD_PERFCTR0) as usize, false));
        }
        if n == 6 && (AMD_PERF_CTL0..AMD_PERF_CTL0 + 12).contains(&msr) {
            let o = msr - AMD_PERF_CTL0;
            return Some(((o / 2) as usize, o.is_multiple_of(2)));
        }
        None
    }

    /// Whether `msr` is one of this guest's PMU MSRs.
    pub fn has_msr(&self, msr: u32) -> bool {
        self.gp_msr(msr).is_some()
            || (self.intel()
                && ((IA32_FIXED_CTR0..IA32_FIXED_CTR0 + self.fixed as u32).contains(&msr)
                    || (IA32_FIXED_CTR_CTRL..=IA32_PERF_GLOBAL_OVF_CTRL).contains(&msr)))
    }

    /// The guest's RDMSR: `None` is a #GP (also for an MSR not its PMU's:
    /// ask [`Self::has_msr`] first).
    pub fn rdmsr(&self, msr: u32) -> Option<u64> {
        if let Some((i, sel)) = self.gp_msr(msr) {
            return Some(if sel { self.sel[i] } else { self.ctr[i] });
        }
        if !self.intel() {
            return None;
        }
        match msr {
            m if (IA32_FIXED_CTR0..IA32_FIXED_CTR0 + self.fixed as u32).contains(&m) => {
                Some(self.fixed_ctr[(m - IA32_FIXED_CTR0) as usize])
            }
            IA32_FIXED_CTR_CTRL => Some(self.fixed_ctrl),
            IA32_PERF_GLOBAL_STATUS => Some(self.global_status),
            IA32_PERF_GLOBAL_CTRL => Some(self.global_ctrl),
            IA32_PERF_GLOBAL_OVF_CTRL => Some(0),
            _ => None,
        }
    }

    /// The guest's WRMSR: `false` is a #GP.
    pub fn wrmsr(&mut self, msr: u32, v: u64) -> bool {
        if let Some((i, sel)) = self.gp_msr(msr) {
            if sel {
                let rsvd = if self.intel() {
                    INTEL_SEL_RSVD
                } else {
                    AMD_SEL_RSVD
                };
                if v & rsvd != 0 {
                    return false;
                }
                self.sel[i] = v;
            } else if self.intel() {
                // IA32_PMCx: bits 31:0 written, sign-extended (no
                // full-width writes without PERF_CAPABILITIES).
                self.ctr[i] = (v as u32 as i32 as i64 as u64) & self.ctr_mask();
            } else {
                self.ctr[i] = v & self.ctr_mask();
            }
            return true;
        }
        if !self.intel() {
            return false;
        }
        match msr {
            m if (IA32_FIXED_CTR0..IA32_FIXED_CTR0 + self.fixed as u32).contains(&m) => {
                self.fixed_ctr[(m - IA32_FIXED_CTR0) as usize] =
                    (v as u32 as i32 as i64 as u64) & self.fixed_mask();
                true
            }
            IA32_FIXED_CTR_CTRL => {
                // Per fixed counter: OS, USR, PMI (AnyThread not offered).
                let ok: u64 = (0..self.fixed).map(|i| 0xb << (4 * i)).sum();
                if v & !ok != 0 {
                    return false;
                }
                self.fixed_ctrl = v;
                true
            }
            IA32_PERF_GLOBAL_CTRL => {
                if v & !self.global_mask() != 0 {
                    return false;
                }
                self.global_ctrl = v;
                true
            }
            IA32_PERF_GLOBAL_OVF_CTRL => {
                // Clears the status bits written as 1 (and the two
                // condition bits 62, 63).
                let ok = self.global_mask() | (3 << 62);
                if v & !ok != 0 {
                    return false;
                }
                self.global_status &= !v;
                true
            }
            // Read-only.
            _ => false,
        }
    }

    /// RDPMC with this ECX: `None` is a #GP.
    pub fn rdpmc(&self, ecx: u32) -> Option<u64> {
        if self.intel() {
            let fast = ecx & (1 << 31) != 0;
            let idx = (ecx & 0x3fff_ffff) as usize;
            let v = if ecx & (1 << 30) != 0 {
                *self.fixed_ctr.get(idx).filter(|_| idx < self.fixed)?
            } else {
                *self.ctr.get(idx).filter(|_| idx < self.gp)?
            };
            return Some(if fast { v & 0xffff_ffff } else { v });
        }
        let idx = ecx as usize;
        (idx < self.gp).then(|| self.ctr[idx])
    }

    /// Whether any counter can count: then the real counters must hold
    /// this guest's while it runs.
    pub fn active(&self) -> bool {
        if self.intel() {
            let gp =
                (0..self.gp).any(|i| self.global_ctrl & (1 << i) != 0 && self.sel[i] & SEL_EN != 0);
            let fixed = (0..self.fixed).any(|i| {
                self.global_ctrl & (1 << (32 + i)) != 0 && (self.fixed_ctrl >> (4 * i)) & 3 != 0
            });
            gp || fixed
        } else {
            self.sel[..self.gp].iter().any(|s| s & SEL_EN != 0)
        }
    }

    /// After a run: the counters read back from the hardware (`ctr`,
    /// `fixed`) and, on Intel, the overflow bits the hardware set. Records
    /// the values and the overflows; returns whether one of them asks for
    /// a PMI (the guest's LVT performance-counter interrupt).
    pub fn after_run(&mut self, ctr: &[u64; 8], fixed: &[u64; 3], hw_status: u64) -> bool {
        let mut ovf = 0u64;
        for i in 0..self.gp {
            let new = ctr[i] & self.ctr_mask();
            // AMD has no status register: an overflow is a wrap.
            if !self.intel() && self.sel[i] & SEL_EN != 0 && new < self.ctr[i] {
                ovf |= 1 << i;
            }
            self.ctr[i] = new;
        }
        for i in 0..self.fixed {
            self.fixed_ctr[i] = fixed[i] & self.fixed_mask();
        }
        if self.intel() {
            ovf |= hw_status & self.global_mask();
            self.global_status |= ovf;
        }
        let gp_pmi = (0..self.gp).any(|i| ovf & (1 << i) != 0 && self.sel[i] & SEL_INT != 0);
        let fixed_pmi = (0..self.fixed)
            .any(|i| ovf & (1 << (32 + i)) != 0 && (self.fixed_ctrl >> (4 * i)) & 8 != 0);
        gp_pmi || fixed_pmi
    }

    /// The event select the hardware runs this guest's counter `i` with:
    /// AMD's counts in the guest only (GuestOnly, bit 40), so the
    /// hypervisor's own instructions around the run are not counted.
    /// The INT bit never reaches the hardware either: an overflow is seen
    /// after the run (status / wrap) and raised as the guest's PMI there,
    /// never as a PMI to the host.
    pub fn hw_sel(&self, i: usize) -> u64 {
        if self.intel() {
            self.sel[i] & !SEL_INT
        } else {
            (self.sel[i] & !(1 << 41) & !SEL_INT) | (1 << 40)
        }
    }

    /// FIXED_CTR_CTRL as the hardware runs it: without the PMI bits.
    pub fn hw_fixed_ctrl(&self) -> u64 {
        self.fixed_ctrl & !0x888
    }

    /// The general counters that count now (the ones whose hardware
    /// counter must hold this guest's value during a run).
    pub fn counting(&self) -> u8 {
        let mut m = 0u8;
        for i in 0..self.gp {
            let global = !self.intel() || self.global_ctrl & (1 << i) != 0;
            if global && self.sel[i] & SEL_EN != 0 {
                m |= 1 << i;
            }
        }
        m
    }

    /// The hardware MSRs of general counter `i` (event select, counter).
    pub fn hw_msrs(&self, i: usize) -> (u32, u32) {
        match self.caps {
            PmuCaps::Intel { .. } => (IA32_PERFEVTSEL0 + i as u32, IA32_PMC0 + i as u32),
            PmuCaps::Amd { core: true } => (
                AMD_PERF_CTL0 + 2 * i as u32,
                AMD_PERF_CTL0 + 2 * i as u32 + 1,
            ),
            PmuCaps::Amd { core: false } => (AMD_EVNTSEL0 + i as u32, AMD_PERFCTR0 + i as u32),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An i9-10900X's leaf 0xA: v4, 8 counters 48 bits, 3 fixed 48 bits.
    const CASCADE: [u32; 4] = [0x0730_8804, 0, 0, 0x0000_0603];

    fn intel() -> GuestPmu {
        let caps = PmuCaps::from_host(true, CASCADE, 0).unwrap();
        GuestPmu::new(caps, caps.leaf_a(), false).unwrap()
    }

    #[test]
    fn host_caps_and_the_leaf_a_offered() {
        let caps = PmuCaps::from_host(true, CASCADE, 0).unwrap();
        assert_eq!(
            caps,
            PmuCaps::Intel {
                gp: 8,
                width: 48,
                fixed: 3,
                fixed_width: 48,
                unavailable: 0,
                ebx_len: 7
            }
        );
        assert_eq!(caps.leaf_a(), [0x0730_0802, 0, 0, 0x603]);
        // TCG / no PMU / perfmon v1: none.
        assert_eq!(PmuCaps::from_host(true, [0; 4], 0), None);
        assert_eq!(PmuCaps::from_host(true, [0x0730_0401, 0, 0, 0], 0), None);
        assert_eq!(
            PmuCaps::from_host(false, [0; 4], 1 << 23),
            Some(PmuCaps::Amd { core: true })
        );
        // A guest asking for more than the host has gets the host's.
        let p = GuestPmu::new(caps, [0x0730_ff02, 0, 0, 0x1f], false).unwrap();
        assert_eq!((p.gp, p.fixed), (8, 3));
        // Version 0 in the guest's CPUID: no PMU.
        assert!(GuestPmu::new(caps, [0; 4], false).is_none());
    }

    #[test]
    fn intel_msrs_as_kvm() {
        let mut p = intel();
        assert_eq!(p.rdmsr(IA32_PERF_GLOBAL_CTRL), Some(0xff));
        assert!(p.has_msr(0x186 + 7) && !p.has_msr(0x186 + 8));
        assert!(p.wrmsr(0x186, 0x4300c0));
        assert!(!p.wrmsr(0x186, 1 << 21), "AnyThread");
        assert!(!p.wrmsr(0x186, 1 << 32));
        // PMC writes sign-extend bit 31, cut to 48 bits.
        assert!(p.wrmsr(0xc1, 0xffff_fff0));
        assert_eq!(p.rdmsr(0xc1), Some(0xffff_ffff_fff0));
        assert!(p.wrmsr(IA32_FIXED_CTR_CTRL, 0xbbb));
        assert!(!p.wrmsr(IA32_FIXED_CTR_CTRL, 0x4));
        assert!(!p.wrmsr(IA32_FIXED_CTR_CTRL, 0xb000));
        assert!(p.wrmsr(IA32_PERF_GLOBAL_CTRL, 0x7_0000_00ff));
        assert!(!p.wrmsr(IA32_PERF_GLOBAL_CTRL, 1 << 8));
        assert!(!p.wrmsr(IA32_PERF_GLOBAL_STATUS, 0));
        p.global_status = 0x1_0000_0003;
        assert!(p.wrmsr(IA32_PERF_GLOBAL_OVF_CTRL, 1));
        assert_eq!(p.rdmsr(IA32_PERF_GLOBAL_STATUS), Some(0x1_0000_0002));
        assert!(!p.wrmsr(IA32_PERF_GLOBAL_OVF_CTRL, 1 << 40));
    }

    #[test]
    fn rdpmc_and_activity() {
        let mut p = intel();
        assert!(!p.active());
        p.ctr[2] = 0x1_2345_6789;
        p.fixed_ctr[1] = 77;
        assert_eq!(p.rdpmc(2), Some(0x1_2345_6789));
        assert_eq!(p.rdpmc(2 | 1 << 31), Some(0x2345_6789));
        assert_eq!(p.rdpmc(1 | 1 << 30), Some(77));
        assert_eq!(p.rdpmc(8), None);
        assert_eq!(p.rdpmc(3 | 1 << 30), None);
        p.wrmsr(0x186, SEL_EN | 0xc0);
        assert!(p.active());
        p.wrmsr(IA32_PERF_GLOBAL_CTRL, 0);
        assert!(!p.active());
        p.wrmsr(IA32_FIXED_CTR_CTRL, 0x2);
        p.wrmsr(IA32_PERF_GLOBAL_CTRL, 1 << 32);
        assert!(p.active());
    }

    #[test]
    fn overflow_status_and_pmi() {
        let mut p = intel();
        p.wrmsr(0x186, SEL_EN | SEL_INT | 0xc0);
        p.wrmsr(0x187, SEL_EN | 0xc0);
        let mut c = [0u64; 8];
        c[0] = 5;
        // Counter 1 overflowed without INT: status, no PMI.
        assert!(!p.after_run(&c, &[0; 3], 0b10));
        assert_eq!(p.global_status, 0b10);
        assert_eq!(p.ctr[0], 5);
        // Counter 0 with INT: PMI.
        assert!(p.after_run(&c, &[0; 3], 0b1));
        assert_eq!(p.global_status, 0b11);
    }

    #[test]
    fn amd_counters_and_aliases() {
        let caps = PmuCaps::from_host(false, [0; 4], 1 << 23).unwrap();
        let mut p = GuestPmu::new(caps, [0; 4], true).unwrap();
        assert_eq!(p.gp, 6);
        assert!(p.wrmsr(AMD_PERF_CTL0 + 2, SEL_EN | SEL_INT | 0x76));
        assert_eq!(p.rdmsr(AMD_EVNTSEL0 + 1), Some(SEL_EN | SEL_INT | 0x76));
        assert!(!p.wrmsr(AMD_EVNTSEL0, 1 << 19), "reserved");
        assert!(p.wrmsr(AMD_EVNTSEL0, 1 << 41));
        assert_eq!(p.hw_sel(0), 1 << 40, "HostOnly never reaches the hardware");
        assert!(p.wrmsr(AMD_PERFCTR0 + 1, u64::MAX));
        assert_eq!(p.rdpmc(1), Some((1 << 48) - 1));
        assert_eq!(p.rdpmc(6), None);
        assert!(!p.has_msr(IA32_PERF_GLOBAL_CTRL));
        assert_eq!(p.hw_sel(1), SEL_EN | 0x76 | 1 << 40);
        assert_eq!(p.hw_msrs(1), (AMD_PERF_CTL0 + 2, AMD_PERF_CTL0 + 3));
        // A wrap is an overflow; with INT, a PMI.
        let mut c = [0u64; 8];
        c[1] = 3;
        assert!(p.after_run(&c, &[0; 3], 0));
        // Without PerfCtrExtCore in the guest: the legacy four.
        let p4 = GuestPmu::new(caps, [0; 4], false).unwrap();
        assert_eq!(p4.gp, 4);
        assert!(!p4.has_msr(AMD_PERF_CTL0 + 8));
    }
}
