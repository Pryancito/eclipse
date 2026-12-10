//! The Armv8 PMU (PMUv3), programmed to count cache lookups and refills for
//! [`crate::cache_stat`] (`/proc/perf/cpu`). Count only: no overflow
//! interrupt is enabled.
//!
//! Common architectural events: `L2D_CACHE` (0x16) / `L2D_CACHE_REFILL`
//! (0x17), `L3D_CACHE` (0x2B) / `L3D_CACHE_REFILL` (0x2A), `INST_RETIRED`
//! (0x08), and the cycle counter. Each is used only if `PMCEID0/1_EL0` say
//! this core implements it (QEMU's TCG, for one, implements none of the cache
//! ones), so a core without them reports what it has, or nothing.

use crate::cache_stat::{Source, CYCLES, EV, INSTR, L2_HIT, L2_MISS, L3_HIT, L3_MISS};
use crate::config::MAX_CORE_NUM;
use core::arch::asm;
use core::sync::atomic::{AtomicU8, Ordering::Relaxed};
use spin::Once;

/// Event counter used for each count, in [`crate::cache_stat`]'s order
/// (cycles live in `PMCCNTR_EL0`).
const EVENTS: [(usize, u16); 5] = [
    (L2_HIT, 0x16),
    (L2_MISS, 0x17),
    (L3_HIT, 0x2b),
    (L3_MISS, 0x2a),
    (INSTR, 0x08),
];

/// Which counts each CPU programmed (a [`Source::valid`] mask); 0 = none.
static VALID: [AtomicU8; MAX_CORE_NUM] = [const { AtomicU8::new(0) }; MAX_CORE_NUM];
/// One source per distinct mask (big.LITTLE cores may differ).
static SOURCES: [Once<Source>; 64] = [const { Once::new() }; 64];

macro_rules! mrs {
    ($r:literal) => {{
        let v: u64;
        unsafe { asm!(concat!("mrs {}, ", $r), out(reg) v, options(nomem, nostack, preserves_flags)) };
        v
    }};
}
macro_rules! msr {
    ($r:literal, $v:expr) => {{
        let v: u64 = $v;
        unsafe { asm!(concat!("msr ", $r, ", {}"), in(reg) v, options(nostack, preserves_flags)) };
    }};
}

fn implemented(ceid0: u64, ceid1: u64, ev: u16) -> bool {
    match ev {
        0x00..=0x1f => ceid0 & (1 << ev) != 0,
        0x20..=0x3f => ceid1 & (1 << (ev - 0x20)) != 0,
        _ => false,
    }
}

fn write_type(n: usize, ev: u64) {
    // Filter bits 0: count EL0 and EL1.
    match n {
        0 => msr!("pmevtyper0_el0", ev),
        1 => msr!("pmevtyper1_el0", ev),
        2 => msr!("pmevtyper2_el0", ev),
        3 => msr!("pmevtyper3_el0", ev),
        4 => msr!("pmevtyper4_el0", ev),
        _ => {}
    }
}

fn read_counter(n: usize) -> u64 {
    match n {
        0 => mrs!("pmevcntr0_el0"),
        1 => mrs!("pmevcntr1_el0"),
        2 => mrs!("pmevcntr2_el0"),
        3 => mrs!("pmevcntr3_el0"),
        4 => mrs!("pmevcntr4_el0"),
        _ => 0,
    }
}

pub fn init_cpu(cpu: usize) {
    if !crate::cache_stat::enabled() || cpu >= MAX_CORE_NUM {
        return;
    }
    // ID_AA64DFR0_EL1.PMUVer: 0 none, 0xF IMPLEMENTATION DEFINED (not PMUv3).
    let pmuver = (mrs!("id_aa64dfr0_el1") >> 8) & 0xf;
    if pmuver == 0 || pmuver == 0xf {
        return;
    }
    let pmcr = mrs!("pmcr_el0");
    let n = ((pmcr >> 11) & 0x1f) as usize;
    let ceid0 = mrs!("pmceid0_el0");
    let ceid1 = mrs!("pmceid1_el0");
    let mut valid = 1u8 << CYCLES;
    let mut enable = 1u64 << 31; // cycle counter
    for (i, &(slot, ev)) in EVENTS.iter().enumerate() {
        if i < n && implemented(ceid0, ceid1, ev) {
            write_type(i, ev as u64);
            enable |= 1 << i;
            valid |= 1 << slot;
        }
    }
    // A hit/miss pair only means something whole.
    for (a, b) in [(L2_HIT, L2_MISS), (L3_HIT, L3_MISS)] {
        if valid & (1 << a) == 0 || valid & (1 << b) == 0 {
            valid &= !(1 << a | 1 << b);
        }
    }
    if valid & !(1 << CYCLES | 1 << INSTR) == 0 {
        // No cache event on this core: leave the PMU alone.
        return;
    }
    msr!("pmcntenclr_el0", 0xffff_ffff);
    // E (enable) | LC (64-bit cycle counter); no reset, the readers subtract.
    msr!("pmcr_el0", (pmcr & !0xff) | 1 | 1 << 6);
    msr!("pmcntenset_el0", enable);
    unsafe { asm!("isb", options(nostack, preserves_flags)) };
    VALID[cpu].store(valid, Relaxed);
    let src: &'static Source = SOURCES[(valid & 0x3f) as usize].call_once(|| Source {
        name: "Arm PMUv3 L2D_CACHE/_REFILL, L3D_CACHE/_REFILL, INST_RETIRED, cycles",
        valid,
        access: 1 << L2_HIT | 1 << L3_HIT,
        width: [32, 32, 32, 32, 32, 64],
    });
    let mut raw = [0u64; EV];
    read(&mut raw);
    crate::cache_stat::set_source(cpu, src, &raw);
}

pub fn read(out: &mut [u64; EV]) {
    let cpu = crate::cpu::cpu_id() as usize;
    let valid = VALID.get(cpu).map_or(0, |v| v.load(Relaxed));
    if valid == 0 {
        return;
    }
    for (i, &(slot, _)) in EVENTS.iter().enumerate() {
        if valid & (1 << slot) != 0 {
            out[slot] = read_counter(i);
        }
    }
    out[CYCLES] = mrs!("pmccntr_el0");
}
