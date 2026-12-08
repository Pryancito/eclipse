//! kvmclock: the paravirtual clock a KVM guest reads instead of calibrating
//! its TSC (`MSR_KVM_SYSTEM_TIME_NEW` / `MSR_KVM_WALL_CLOCK_NEW`).
//!
//! Pure layout and arithmetic, as Linux's `pvclock-abi.h`: the guest turns
//! a TSC reading into nanoseconds with
//! `system_time + ((tsc - tsc_timestamp) << shift) * mul >> 32`
//! (a right shift when `shift` is negative).

/// `struct pvclock_vcpu_time_info`.
pub const TIME_INFO_SIZE: usize = 32;
/// `struct pvclock_wall_clock`.
pub const WALL_CLOCK_SIZE: usize = 12;
/// `PVCLOCK_TSC_STABLE_BIT`: every vCPU's clock is the same TSC.
pub const FLAG_TSC_STABLE: u8 = 1 << 0;

/// The `(shift, mul)` that scale a `base_hz` counter to `scaled_hz`
/// (KVM's `kvm_get_time_scale`).
pub fn time_scale(scaled_hz: u64, base_hz: u64) -> (i8, u32) {
    let mut tps64 = base_hz.max(1);
    let mut scaled64 = scaled_hz;
    let mut shift: i32 = 0;
    while tps64 > scaled64.saturating_mul(2) || tps64 & 0xffff_ffff_0000_0000 != 0 {
        tps64 >>= 1;
        shift -= 1;
    }
    let mut tps32 = tps64 as u32;
    while tps32 as u64 <= scaled64 || scaled64 & 0xffff_ffff_0000_0000 != 0 {
        if scaled64 & 0xffff_ffff_0000_0000 != 0 || tps32 & 0x8000_0000 != 0 {
            scaled64 >>= 1;
        } else {
            tps32 <<= 1;
        }
        shift += 1;
    }
    let mul = ((scaled64 as u128) << 32) / tps32 as u128;
    (shift as i8, mul as u32)
}

/// What a guest computes from a time-info record and a TSC reading.
pub fn guest_ns(system_time: u64, tsc_timestamp: u64, shift: i8, mul: u32, tsc: u64) -> u64 {
    let mut delta = tsc.wrapping_sub(tsc_timestamp);
    if shift < 0 {
        delta >>= -shift as u32;
    } else {
        delta <<= shift as u32;
    }
    system_time.wrapping_add(((delta as u128 * mul as u128) >> 32) as u64)
}

/// A `struct pvclock_vcpu_time_info`: at TSC `tsc` the guest's clock reads
/// `system_time` ns. `version` must be even (odd means "being written").
pub fn time_info(
    version: u32,
    tsc: u64,
    system_time: u64,
    tsc_hz: u64,
    flags: u8,
) -> [u8; TIME_INFO_SIZE] {
    let (shift, mul) = time_scale(1_000_000_000, tsc_hz);
    let mut b = [0u8; TIME_INFO_SIZE];
    b[0..4].copy_from_slice(&version.to_le_bytes());
    b[8..16].copy_from_slice(&tsc.to_le_bytes());
    b[16..24].copy_from_slice(&system_time.to_le_bytes());
    b[24..28].copy_from_slice(&mul.to_le_bytes());
    b[28] = shift as u8;
    b[29] = flags;
    b
}

/// A `struct pvclock_wall_clock`: the wall time when the guest's clock
/// read 0.
pub fn wall_clock(version: u32, sec: u32, nsec: u32) -> [u8; WALL_CLOCK_SIZE] {
    let mut b = [0u8; WALL_CLOCK_SIZE];
    b[0..4].copy_from_slice(&version.to_le_bytes());
    b[4..8].copy_from_slice(&sec.to_le_bytes());
    b[8..12].copy_from_slice(&nsec.to_le_bytes());
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::convert::TryInto;

    fn check(hz: u64) {
        let (shift, mul) = time_scale(1_000_000_000, hz);
        // One second of TSC is one second of clock, within 1 ppm.
        let ns = guest_ns(5, 1000, shift, mul, 1000 + hz);
        let err = (ns as i64 - 1_000_000_005).unsigned_abs();
        assert!(err < 1000, "{} Hz: {} ns ({}, {})", hz, ns, shift, mul);
        // And 10 minutes.
        let ns = guest_ns(0, 0, shift, mul, hz * 600);
        let err = (ns as i64 - 600_000_000_000).unsigned_abs();
        assert!(err < 600_000, "{} Hz over 600 s: {}", hz, ns);
    }

    #[test]
    fn scale_matches_common_tsc_rates() {
        for hz in [
            1_000_000_000,
            2_100_000_000,
            2_995_200_000,
            3_600_000_000,
            5_800_000_000,
            400_000_000,
        ] {
            check(hz);
        }
    }

    #[test]
    fn records_have_the_abi_layout() {
        let b = time_info(2, 0x1122, 0x3344, 2_000_000_000, FLAG_TSC_STABLE);
        assert_eq!(u32::from_le_bytes(b[0..4].try_into().unwrap()), 2);
        assert_eq!(u64::from_le_bytes(b[8..16].try_into().unwrap()), 0x1122);
        assert_eq!(u64::from_le_bytes(b[16..24].try_into().unwrap()), 0x3344);
        let (shift, mul) = time_scale(1_000_000_000, 2_000_000_000);
        assert_eq!(u32::from_le_bytes(b[24..28].try_into().unwrap()), mul);
        assert_eq!(b[28] as i8, shift);
        assert_eq!(b[29], FLAG_TSC_STABLE);
        let w = wall_clock(4, 1_700_000_000, 5);
        assert_eq!(
            u32::from_le_bytes(w[4..8].try_into().unwrap()),
            1_700_000_000
        );
    }
}
