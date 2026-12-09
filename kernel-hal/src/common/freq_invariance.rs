//! The arithmetic of x86 frequency invariance (Linux
//! `arch/x86/kernel/cpu/aperfmperf.c`), without the registers: what the
//! `freq_scale` of a tick is from the measured clock, and the maximum ratio
//! it is measured against. The registers are read in
//! `bare/arch/x86_64/freq_invariance.rs`.

use crate::common::pelt::SCHED_CAPACITY_SCALE;

/// `core_set_max_freq_ratio`'s ratios: (base, four-core turbo, or one-core
/// when the part has fewer than four).
pub fn intel_ratios(platform_info: u64, turbo_ratio_limit: u64) -> (u64, u64) {
    let base = (platform_info >> 8) & 0xff;
    let mut turbo = (turbo_ratio_limit >> 24) & 0xff;
    if turbo == 0 {
        turbo = turbo_ratio_limit & 0xff;
    }
    (base, turbo)
}

/// `turbo_freq * 1024 / base_freq`, `None` when either is missing.
pub fn turbo_ratio(base: u64, turbo: u64) -> Option<u64> {
    if base == 0 || turbo == 0 {
        return None;
    }
    let r = turbo * SCHED_CAPACITY_SCALE as u64 / base;
    (r != 0).then_some(r)
}

/// `amd_set_max_freq_ratio`: the midpoint of `highest * 1024 / nominal` and
/// 1024.
pub fn amd_ratio(highest: u64, nominal: u64) -> Option<u64> {
    if highest == 0 || nominal == 0 {
        return None;
    }
    let r = highest * SCHED_CAPACITY_SCALE as u64 / nominal;
    let r = (r + SCHED_CAPACITY_SCALE as u64) >> 1;
    (r != 0).then_some(r)
}

/// `scale_freq_tick`: `cur / (tsc * ratio / 1024) * 1024`, at most 1024;
/// `None` is "went wobbly".
pub fn freq_scale(cur_khz: u64, tsc_khz: u64, max_ratio: u64) -> Option<u32> {
    let den = tsc_khz.checked_mul(max_ratio)?;
    if den == 0 {
        return None;
    }
    let s = ((cur_khz as u128) << 20) / den as u128;
    if s == 0 {
        return None;
    }
    Some(s.min(SCHED_CAPACITY_SCALE as u128) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intel_takes_the_four_core_turbo() {
        // Base 36, turbo 50/50/49/48 (1..4 cores).
        let (b, t) = intel_ratios(36 << 8, 48 << 24 | 49 << 16 | 50 << 8 | 50);
        assert_eq!((b, t), (36, 48));
        assert_eq!(turbo_ratio(b, t), Some(1365));
        // Two cores: no four-core entry.
        assert_eq!(intel_ratios(36 << 8, 50 << 8 | 52), (36, 52));
        assert_eq!(turbo_ratio(0, 48), None);
    }

    #[test]
    fn amd_takes_the_midpoint() {
        // highest 196, nominal 120: 1672, midpoint 1348.
        assert_eq!(amd_ratio(196, 120), Some(1348));
        assert_eq!(amd_ratio(0, 120), None);
    }

    #[test]
    fn the_scale_is_the_clock_over_the_sustained_top() {
        // 3.6 GHz base, ratio 1365 (4.8 GHz): at 4.8 GHz full, at 2.4 half.
        assert_eq!(freq_scale(4_800_000, 3_600_000, 1365), Some(1024));
        assert_eq!(freq_scale(2_400_000, 3_600_000, 1365), Some(512));
        assert_eq!(
            freq_scale(5_000_000, 3_600_000, 1365),
            Some(1024),
            "above: capped"
        );
        assert_eq!(freq_scale(0, 3_600_000, 1365), None);
        assert_eq!(freq_scale(1, 0, 1365), None);
    }
}
