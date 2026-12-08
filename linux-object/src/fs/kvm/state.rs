//! The byte layouts of the vCPU state ioctls (`struct kvm_fpu`,
//! `struct kvm_xcrs`, `struct kvm_vcpu_events`) and their conversion from
//! and to what the kernel keeps: an XSAVE area (FXSAVE format in its first
//! 512 bytes), XCR0, a pending interrupt and the interrupt shadow.

use alloc::vec::Vec;
use core::convert::TryInto;

/// `sizeof(struct kvm_fpu)`.
pub const KVM_FPU_SIZE: usize = 416;
/// `sizeof(struct kvm_xcrs)`: nr_xcrs, flags, 16 x {xcr, reserved, value},
/// 16 x u64 padding.
pub const KVM_XCRS_SIZE: usize = 392;
/// `sizeof(struct kvm_vcpu_events)`.
pub const KVM_EVENTS_SIZE: usize = 64;

// struct kvm_fpu: fpr[8][16], fcw, fsw, ftwx, pad1, last_opcode, last_ip,
// last_dp, xmm[16][16], mxcsr, pad2.
const F_FPR: usize = 0;
const F_FCW: usize = 128;
const F_FSW: usize = 130;
const F_FTWX: usize = 132;
const F_FOP: usize = 134;
const F_IP: usize = 136;
const F_DP: usize = 144;
const F_XMM: usize = 152;
const F_MXCSR: usize = 408;

// FXSAVE layout.
const X_FCW: usize = 0;
const X_FSW: usize = 2;
const X_FTW: usize = 4;
const X_FOP: usize = 6;
const X_IP: usize = 8;
const X_DP: usize = 16;
const X_MXCSR: usize = 24;
const X_ST: usize = 32;
const X_XMM: usize = 160;
/// XSAVE header: XSTATE_BV.
const X_XSTATE_BV: usize = 512;

pub fn fpu_from_fxsave(area: &[u8]) -> Vec<u8> {
    let mut f = alloc::vec![0u8; KVM_FPU_SIZE];
    for i in 0..8 {
        f[F_FPR + 16 * i..F_FPR + 16 * i + 10]
            .copy_from_slice(&area[X_ST + 16 * i..X_ST + 16 * i + 10]);
    }
    f[F_FCW..F_FCW + 2].copy_from_slice(&area[X_FCW..X_FCW + 2]);
    f[F_FSW..F_FSW + 2].copy_from_slice(&area[X_FSW..X_FSW + 2]);
    f[F_FTWX] = area[X_FTW];
    f[F_FOP..F_FOP + 2].copy_from_slice(&area[X_FOP..X_FOP + 2]);
    f[F_IP..F_IP + 8].copy_from_slice(&area[X_IP..X_IP + 8]);
    f[F_DP..F_DP + 8].copy_from_slice(&area[X_DP..X_DP + 8]);
    f[F_XMM..F_XMM + 256].copy_from_slice(&area[X_XMM..X_XMM + 256]);
    f[F_MXCSR..F_MXCSR + 4].copy_from_slice(&area[X_MXCSR..X_MXCSR + 4]);
    f
}

/// Put `struct kvm_fpu` into the legacy half of `area`; with XSAVE, mark
/// x87 and SSE as present in XSTATE_BV so XRSTOR loads them.
pub fn fpu_into_fxsave(f: &[u8], area: &mut [u8], xsave: bool) {
    for i in 0..8 {
        area[X_ST + 16 * i..X_ST + 16 * i + 10]
            .copy_from_slice(&f[F_FPR + 16 * i..F_FPR + 16 * i + 10]);
    }
    area[X_FCW..X_FCW + 2].copy_from_slice(&f[F_FCW..F_FCW + 2]);
    area[X_FSW..X_FSW + 2].copy_from_slice(&f[F_FSW..F_FSW + 2]);
    area[X_FTW] = f[F_FTWX];
    area[X_FOP..X_FOP + 2].copy_from_slice(&f[F_FOP..F_FOP + 2]);
    area[X_IP..X_IP + 8].copy_from_slice(&f[F_IP..F_IP + 8]);
    area[X_DP..X_DP + 8].copy_from_slice(&f[F_DP..F_DP + 8]);
    area[X_XMM..X_XMM + 256].copy_from_slice(&f[F_XMM..F_XMM + 256]);
    area[X_MXCSR..X_MXCSR + 4].copy_from_slice(&f[F_MXCSR..F_MXCSR + 4]);
    if xsave {
        area[X_XSTATE_BV] |= 0b11;
    }
}

pub fn xcrs(xcr0: u64) -> Vec<u8> {
    let mut b = alloc::vec![0u8; KVM_XCRS_SIZE];
    b[0..4].copy_from_slice(&1u32.to_le_bytes());
    // xcrs[0] = { xcr 0, reserved, value }
    b[16..24].copy_from_slice(&xcr0.to_le_bytes());
    b
}

/// The (xcr, value) pairs of a `struct kvm_xcrs`, or `None` for more than
/// the 16 it can hold.
pub fn parse_xcrs(b: &[u8]) -> Option<Vec<(u32, u64)>> {
    let n = u32::from_le_bytes(b[0..4].try_into().ok()?) as usize;
    if n > 16 {
        return None;
    }
    Some(
        (0..n)
            .map(|i| {
                let e = 8 + 16 * i;
                (
                    u32::from_le_bytes(b[e..e + 4].try_into().unwrap()),
                    u64::from_le_bytes(b[e + 8..e + 16].try_into().unwrap()),
                )
            })
            .collect(),
    )
}

// struct kvm_vcpu_events: exception (8), interrupt {injected, nr, soft,
// shadow}, nmi (4), sipi_vector, flags, ...
const E_INTR_INJECTED: usize = 8;
const E_INTR_NR: usize = 9;
const E_INTR_SHADOW: usize = 11;
const E_FLAGS: usize = 20;
/// `KVM_VCPUEVENT_VALID_SHADOW`.
const VALID_SHADOW: u32 = 0x4;

pub fn events(pending_irq: Option<u8>, shadow: u8) -> Vec<u8> {
    let mut b = alloc::vec![0u8; KVM_EVENTS_SIZE];
    if let Some(v) = pending_irq {
        b[E_INTR_INJECTED] = 1;
        b[E_INTR_NR] = v;
    }
    b[E_INTR_SHADOW] = shadow;
    b[E_FLAGS..E_FLAGS + 4].copy_from_slice(&VALID_SHADOW.to_le_bytes());
    b
}

/// What `KVM_SET_VCPU_EVENTS` changes here (exceptions and NMIs that user
/// space says are pending are not kept yet).
pub struct Events {
    pub interrupt: Option<u8>,
    pub shadow: Option<u8>,
}

pub fn parse_events(b: &[u8]) -> Events {
    let flags = u32::from_le_bytes(b[E_FLAGS..E_FLAGS + 4].try_into().unwrap());
    Events {
        interrupt: (b[E_INTR_INJECTED] != 0).then_some(b[E_INTR_NR]),
        shadow: (flags & VALID_SHADOW != 0).then_some(b[E_INTR_SHADOW] & 3),
    }
}
