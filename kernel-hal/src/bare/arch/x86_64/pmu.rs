//! The core performance counters, programmed to count cache hits and misses
//! for [`crate::cache_stat`] (`/proc/perf/cpu`). Count only: no counter is
//! set to interrupt, and nothing else in the kernel uses them.
//!
//! - **Intel big cores** (Haswell and later, the P-cores of hybrid parts):
//!   `MEM_LOAD_RETIRED` / `MEM_LOAD_UOPS_RETIRED` (event 0xD1) L2_HIT,
//!   L2_MISS, L3_HIT, L3_MISS on the four general counters every thread has
//!   (also with Hyper-Threading on), and the fixed counters for instructions
//!   and core cycles. What `perf stat -e mem_load_retired.l2_hit,...` reads.
//! - **Other Intel parts** with architectural perfmon v2 (E-cores, Atoms,
//!   models not listed here): the architectural LLC reference / LLC miss
//!   events. L3 only; they count prefetches too.
//! - **AMD Zen 1-4** (`PerfCtrExtCore`): `LsDmndFillsFromSys` / `LsRefillsFromSys`
//!   (event 0x43): demand fills from the local L2, from the local CCX's L3,
//!   and from anything further; plus `ExRetInstr` and `LsNotHaltedCyc`.
//!   Written from AMD's documented event tables, not run on AMD hardware yet.
//!
//! Anything else (a VM without a virtual PMU, QEMU's TCG, Zen 5, perfmon v1)
//! programs nothing and reports unavailable. Every MSR touched is gated on
//! the CPUID bit that says it exists.

use crate::cache_stat::{Source, CYCLES, EV, INSTR, L2_HIT, L2_MISS, L3_HIT, L3_MISS};
use crate::config::MAX_CORE_NUM;
use core::arch::x86_64::__cpuid;
use core::sync::atomic::{AtomicU8, Ordering::Relaxed};
use spin::Once;
use x86_64::registers::model_specific::Msr;

const IA32_PERFEVTSEL0: u32 = 0x186;
const IA32_FIXED_CTR_CTRL: u32 = 0x38d;
const IA32_PERF_GLOBAL_CTRL: u32 = 0x38f;
const AMD_PERF_CTL0: u32 = 0xc001_0200;

const SEL_USR: u64 = 1 << 16;
const SEL_OS: u64 = 1 << 17;
const SEL_EN: u64 = 1 << 22;

/// What each CPU programmed: 0 nothing, then one of these.
const K_NONE: u8 = 0;
const K_INTEL_MEM: u8 = 1;
const K_INTEL_LLC: u8 = 2;
const K_AMD: u8 = 3;
static KIND: [AtomicU8; MAX_CORE_NUM] = [const { AtomicU8::new(K_NONE) }; MAX_CORE_NUM];

static INTEL_MEM: Once<Source> = Once::new();
static INTEL_LLC: Once<Source> = Once::new();
static AMD: Source = Source {
    name: "AMD Zen demand fills (event 0x43) + ExRetInstr/LsNotHaltedCyc",
    valid: 0b11_1111,
    access: 0,
    width: [48; EV],
};

/// Intel family-6 models whose 0xD1 event has L2_HIT 0x02, L3_HIT 0x04,
/// L2_MISS 0x10, L3_MISS 0x20 on their big cores: Haswell, Broadwell,
/// Skylake (client/server, incl. Cascade Lake), Kaby/Coffee/Comet Lake,
/// Cannon Lake, Ice Lake, Tiger Lake, Rocket Lake, Sapphire/Emerald/Granite
/// Rapids, Alder/Raptor/Meteor/Arrow/Lunar Lake.
const INTEL_MEM_MODELS: &[u8] = &[
    0x3c, 0x3f, 0x45, 0x46, // Haswell
    0x3d, 0x47, 0x4f, 0x56, // Broadwell
    0x4e, 0x5e, 0x55, // Skylake, Skylake-SP / Cascade Lake / Cooper Lake
    0x8e, 0x9e, 0xa5, 0xa6, // Kaby, Coffee, Comet Lake
    0x66, // Cannon Lake
    0x7d, 0x7e, 0x6a, 0x6c, // Ice Lake
    0x8c, 0x8d, // Tiger Lake
    0xa7, // Rocket Lake
    0x8f, 0xcf, 0xad, 0xae, // Sapphire, Emerald, Granite Rapids
    0x97, 0x9a, 0xb7, 0xba, 0xbf, // Alder, Raptor Lake (P-cores)
    0xaa, 0xac, 0xc5, 0xc6, 0xbd, // Meteor, Arrow, Lunar Lake (P-cores)
];

fn vendor() -> [u32; 3] {
    let r = __cpuid(0);
    [r.ebx, r.edx, r.ecx]
}

fn family_model() -> (u32, u32) {
    let a = __cpuid(1).eax;
    let base_fam = (a >> 8) & 0xf;
    let fam = if base_fam == 0xf {
        base_fam + ((a >> 20) & 0xff)
    } else {
        base_fam
    };
    let model = if base_fam == 6 || base_fam == 0xf {
        ((a >> 4) & 0xf) | ((a >> 16) & 0xf) << 4
    } else {
        (a >> 4) & 0xf
    };
    (fam, model)
}

/// An E-core of a hybrid Intel part (CPUID.07H:EDX[15], then 1AH says Atom).
fn intel_e_core() -> bool {
    if __cpuid(0).eax < 0x1a {
        return false;
    }
    if __cpuid_count(7, 0).edx & (1 << 15) == 0 {
        return false;
    }
    (__cpuid_count(0x1a, 0).eax >> 24) as u8 == 0x20
}

fn __cpuid_count(leaf: u32, sub: u32) -> core::arch::x86_64::CpuidResult {
    core::arch::x86_64::__cpuid_count(leaf, sub)
}

/// Program this CPU's counters, if it has ones we know, and register them.
pub fn init_cpu(cpu: usize) {
    if !crate::cache_stat::enabled() || cpu >= MAX_CORE_NUM {
        return;
    }
    let v = vendor();
    let intel = v == [0x756e_6547, 0x4965_6e69, 0x6c65_746e];
    let amd = v == [0x6874_7541, 0x6974_6e65, 0x444d_4163];
    // SAFETY (all of it): each MSR is written only after CPUID says it is there.
    let kind = if intel {
        unsafe { init_intel() }
    } else if amd {
        unsafe { init_amd() }
    } else {
        K_NONE
    };
    KIND[cpu].store(kind, Relaxed);
    let src: &'static Source = match kind {
        K_INTEL_MEM => INTEL_MEM.get().unwrap(),
        K_INTEL_LLC => INTEL_LLC.get().unwrap(),
        K_AMD => &AMD,
        _ => return,
    };
    let mut raw = [0u64; EV];
    read(&mut raw);
    crate::cache_stat::set_source(cpu, src, &raw);
}

unsafe fn init_intel() -> u8 {
    if __cpuid(0).eax < 0xa {
        return K_NONE;
    }
    let a = __cpuid(0xa);
    let version = a.eax & 0xff;
    let gp = (a.eax >> 8) & 0xff;
    let gp_width = ((a.eax >> 16) & 0xff) as u8;
    let ebx_len = (a.eax >> 24) & 0xff;
    let fixed = a.edx & 0x1f;
    let fixed_width = ((a.edx >> 5) & 0xff) as u8;
    // v2 for the global enable; two fixed counters for instructions and cycles.
    if version < 2 || gp < 2 || fixed < 2 || gp_width == 0 || fixed_width == 0 {
        return K_NONE;
    }
    let (fam, model) = family_model();
    let mem = fam == 6 && gp >= 4 && INTEL_MEM_MODELS.contains(&(model as u8)) && !intel_e_core();
    // Architectural events: EBX bit set = NOT available (within EAX[31:24]).
    let llc_ok = ebx_len >= 5 && a.ebx & (0b11 << 3) == 0;
    let width = |w_gp: u8, w_fx: u8| [w_gp, w_gp, w_gp, w_gp, w_fx, w_fx];
    let (kind, sels): (u8, &[u64]) = if mem {
        INTEL_MEM.call_once(|| Source {
            name: "Intel MEM_LOAD_RETIRED (0xD1) L2/L3 hit+miss + fixed instr/cycles",
            valid: 0b11_1111,
            access: 0,
            width: width(gp_width, fixed_width),
        });
        // L2_HIT, L2_MISS, L3_HIT, L3_MISS, in counter order 0..3.
        (K_INTEL_MEM, &[0x02d1, 0x10d1, 0x04d1, 0x20d1])
    } else if llc_ok {
        INTEL_LLC.call_once(|| Source {
            name: "Intel architectural LLC references/misses (L3 only, prefetches included) + fixed instr/cycles",
            valid: 1 << L3_HIT | 1 << L3_MISS | 1 << INSTR | 1 << CYCLES,
            access: 1 << L3_HIT,
            width: width(gp_width, fixed_width),
        });
        (K_INTEL_LLC, &[0x4f2e, 0x412e])
    } else {
        return K_NONE;
    };
    // Stop everything, program, then start: a counter changing event while
    // running would count a mix.
    Msr::new(IA32_PERF_GLOBAL_CTRL).write(0);
    let mut global = 0u64;
    for (i, &sel) in sels.iter().enumerate() {
        Msr::new(IA32_PERFEVTSEL0 + i as u32).write(sel | SEL_USR | SEL_OS | SEL_EN);
        global |= 1 << i;
    }
    // Fixed counter 0 (instructions) and 1 (core cycles): OS + USR, no PMI.
    let fx = Msr::new(IA32_FIXED_CTR_CTRL).read();
    Msr::new(IA32_FIXED_CTR_CTRL).write((fx & !0xff) | 0x33);
    global |= 0b11 << 32;
    Msr::new(IA32_PERF_GLOBAL_CTRL).write(global);
    kind
}

unsafe fn init_amd() -> u8 {
    if __cpuid(0x8000_0000).eax < 0x8000_0001 {
        return K_NONE;
    }
    // PerfCtrExtCore: the six counters at C001_0200.
    if __cpuid(0x8000_0001).ecx & (1 << 23) == 0 {
        return K_NONE;
    }
    let (fam, _) = family_model();
    // Zen 1-2 (17h), Zen 3-4 (19h). Zen 5 (1Ah) renamed event 0x43's bits.
    if fam != 0x17 && fam != 0x19 {
        return K_NONE;
    }
    // 0x43 umask: bit 0 local L2, bit 1 local CCX (L3 / another L2 in the
    // CCX), the rest further away (other CCX, DRAM, IO, other socket).
    let sels: [u64; 6] = [
        0x01_43, // L2 hit
        0xfe_43, // L2 miss
        0x02_43, // L3 hit
        0xfc_43, // L3 miss
        0x00_c0, // ExRetInstr
        0x00_76, // LsNotHaltedCyc
    ];
    for (i, &sel) in sels.iter().enumerate() {
        Msr::new(AMD_PERF_CTL0 + 2 * i as u32).write(sel | SEL_USR | SEL_OS | SEL_EN);
    }
    // Zen 4's PerfMonV2 adds a global enable that resets to all-on; leave it.
    K_AMD
}

#[inline]
fn rdpmc(ecx: u32) -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: ring 0 may always RDPMC; `ecx` names a counter this CPU has
    // (gated by `init_cpu`, which set `KIND`).
    unsafe {
        core::arch::asm!("rdpmc", in("ecx") ecx, out("eax") lo, out("edx") hi,
            options(nomem, nostack, preserves_flags));
    }
    (hi as u64) << 32 | lo as u64
}

/// Read this CPU's counters raw, in [`crate::cache_stat`]'s order.
pub fn read(out: &mut [u64; EV]) {
    let cpu = crate::cpu::cpu_id() as usize;
    let kind = KIND.get(cpu).map_or(K_NONE, |k| k.load(Relaxed));
    match kind {
        K_INTEL_MEM => {
            out[L2_HIT] = rdpmc(0);
            out[L2_MISS] = rdpmc(1);
            out[L3_HIT] = rdpmc(2);
            out[L3_MISS] = rdpmc(3);
            out[INSTR] = rdpmc(1 << 30);
            out[CYCLES] = rdpmc(1 << 30 | 1);
        }
        K_INTEL_LLC => {
            out[L3_HIT] = rdpmc(0);
            out[L3_MISS] = rdpmc(1);
            out[INSTR] = rdpmc(1 << 30);
            out[CYCLES] = rdpmc(1 << 30 | 1);
        }
        K_AMD => {
            for (i, o) in out.iter_mut().enumerate() {
                *o = rdpmc(i as u32);
            }
        }
        _ => {}
    }
}
