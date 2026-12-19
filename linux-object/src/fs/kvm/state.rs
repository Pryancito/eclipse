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

#[cfg(test)]
mod tests {
    use super::*;

    /// An XSAVE area with a different byte in every legacy field, so a
    /// field that lands in the wrong place is visible. The offsets here are
    /// `struct fxsave`'s, written out rather than taken from the constants
    /// the code under test uses.
    fn an_area() -> Vec<u8> {
        let mut a = alloc::vec![0u8; 4096];
        a[0..2].copy_from_slice(&0x037fu16.to_le_bytes()); // fcw
        a[2..4].copy_from_slice(&0x4321u16.to_le_bytes()); // fsw
        a[4] = 0xab; // ftw (the compressed tag byte)
        a[5] = 0xcd; // reserved: not kvm_fpu's
        a[6..8].copy_from_slice(&0x04d9u16.to_le_bytes()); // last opcode
        a[8..16].copy_from_slice(&0x1111_2222_3333_4444u64.to_le_bytes()); // ip
        a[16..24].copy_from_slice(&0x5555_6666_7777_8888u64.to_le_bytes()); // dp
        a[24..28].copy_from_slice(&0x0000_1f80u32.to_le_bytes()); // mxcsr
                                                                  // The eight 80-bit x87 registers, each in a 16-byte slot.
        for i in 0..8 {
            for b in 0..16 {
                a[32 + 16 * i + b] = 0x10 + i as u8;
            }
        }
        // The sixteen 128-bit SSE registers.
        for i in 0..16 {
            for b in 0..16 {
                a[160 + 16 * i + b] = 0x80 + i as u8;
            }
        }
        // The XSAVE header, which is not FXSAVE's and not kvm_fpu's.
        a[512] = 0b1000_0100;
        a
    }

    #[test]
    fn fpu_from_fxsave_puts_each_field_where_kvm_fpu_has_it() {
        let f = fpu_from_fxsave(&an_area());
        assert_eq!(f.len(), KVM_FPU_SIZE);
        assert_eq!(&f[128..130], &0x037fu16.to_le_bytes()); // fcw
        assert_eq!(&f[130..132], &0x4321u16.to_le_bytes()); // fsw
        assert_eq!(f[132], 0xab); // ftwx
        assert_eq!(f[133], 0); // pad1: the area's reserved byte stays out
        assert_eq!(&f[134..136], &0x04d9u16.to_le_bytes()); // last_opcode
        assert_eq!(&f[136..144], &0x1111_2222_3333_4444u64.to_le_bytes());
        assert_eq!(&f[144..152], &0x5555_6666_7777_8888u64.to_le_bytes());
        assert_eq!(&f[408..412], &0x0000_1f80u32.to_le_bytes()); // mxcsr
        assert_eq!(&f[412..416], &[0, 0, 0, 0]); // pad2
    }

    #[test]
    fn fpu_from_fxsave_keeps_the_x87_registers_eighty_bits_wide() {
        let f = fpu_from_fxsave(&an_area());
        for i in 0..8 {
            // Ten bytes of the register, in its own slot of kvm_fpu.
            assert_eq!(&f[16 * i..16 * i + 10], &[0x10 + i as u8; 10], "st{}", i);
            // The six bytes the x87 register does not use stay zero: they
            // are the area's, not the guest's.
            assert_eq!(&f[16 * i + 10..16 * i + 16], &[0; 6], "st{} tail", i);
        }
        for i in 0..16 {
            assert_eq!(&f[152 + 16 * i..152 + 16 * i + 16], &[0x80 + i as u8; 16]);
        }
    }

    #[test]
    fn fpu_into_fxsave_puts_back_what_fpu_from_fxsave_read() {
        let area = an_area();
        let f = fpu_from_fxsave(&area);
        let mut back = alloc::vec![0u8; 4096];
        fpu_into_fxsave(&f, &mut back, false);
        // Everything kvm_fpu carries is back where FXSAVE wants it.
        assert_eq!(back[0..4], area[0..4]); // fcw, fsw
        assert_eq!(back[4], area[4]); // ftw
        assert_eq!(back[6..24], area[6..24]); // opcode, ip, dp, mxcsr
                                              // The eighty bits of each x87 register; the six bytes of its slot
                                              // that the register does not use are not kvm_fpu's to carry.
        for i in 0..8 {
            assert_eq!(
                back[32 + 16 * i..42 + 16 * i],
                area[32 + 16 * i..42 + 16 * i]
            );
            assert_eq!(&back[42 + 16 * i..48 + 16 * i], &[0; 6]);
        }
        assert_eq!(back[160..416], area[160..416]); // the SSE registers
                                                    // The reserved byte and the XSAVE header are not kvm_fpu's to set.
        assert_eq!(back[5], 0);
        assert_eq!(back[512], 0);
    }

    #[test]
    fn fpu_into_fxsave_marks_x87_and_sse_present_only_for_an_xsave_area() {
        let f = fpu_from_fxsave(&an_area());
        let mut plain = alloc::vec![0u8; 4096];
        plain[512] = 0b1000_0100;
        let mut xsave = plain.clone();
        fpu_into_fxsave(&f, &mut plain, false);
        fpu_into_fxsave(&f, &mut xsave, true);
        // FXSAVE has no XSTATE_BV: nothing is touched there.
        assert_eq!(plain[512], 0b1000_0100);
        // With XSAVE, x87 (bit 0) and SSE (bit 1) are marked present so
        // XRSTOR loads them, and what was already there stays.
        assert_eq!(xsave[512], 0b1000_0111);
    }

    #[test]
    fn xcrs_reports_xcr0_as_the_only_register() {
        let b = xcrs(0x207);
        assert_eq!(b.len(), KVM_XCRS_SIZE);
        assert_eq!(&b[0..4], &1u32.to_le_bytes()); // nr_xcrs
        assert_eq!(&b[4..8], &[0, 0, 0, 0]); // flags
        assert_eq!(&b[8..12], &[0, 0, 0, 0]); // xcrs[0].xcr: XCR0
        assert_eq!(&b[16..24], &0x207u64.to_le_bytes()); // xcrs[0].value
                                                         // What it reports is what `KVM_SET_XCRS` reads back.
        assert_eq!(parse_xcrs(&b).unwrap(), alloc::vec![(0, 0x207)]);
    }

    #[test]
    fn parse_xcrs_reads_every_entry_it_is_given() {
        let mut b = alloc::vec![0u8; KVM_XCRS_SIZE];
        b[0..4].copy_from_slice(&3u32.to_le_bytes());
        for (i, (xcr, value)) in [(0u32, 0x7u64), (1, 0xdead), (4, 0)].iter().enumerate() {
            b[8 + 16 * i..12 + 16 * i].copy_from_slice(&xcr.to_le_bytes());
            b[16 + 16 * i..24 + 16 * i].copy_from_slice(&value.to_le_bytes());
        }
        assert_eq!(
            parse_xcrs(&b).unwrap(),
            alloc::vec![(0, 0x7), (1, 0xdead), (4, 0)]
        );
        // Only the entries it says it has.
        b[0..4].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(parse_xcrs(&b).unwrap(), alloc::vec![(0, 0x7)]);
        b[0..4].copy_from_slice(&0u32.to_le_bytes());
        assert!(parse_xcrs(&b).unwrap().is_empty());
    }

    #[test]
    fn parse_xcrs_refuses_more_entries_than_the_struct_holds() {
        let mut b = alloc::vec![0u8; KVM_XCRS_SIZE];
        b[0..4].copy_from_slice(&17u32.to_le_bytes());
        assert!(parse_xcrs(&b).is_none());
        b[0..4].copy_from_slice(&16u32.to_le_bytes());
        assert_eq!(parse_xcrs(&b).unwrap().len(), 16);
    }

    #[test]
    fn events_reports_a_pending_interrupt_and_its_shadow() {
        let b = events(Some(0x31), 2);
        assert_eq!(b.len(), KVM_EVENTS_SIZE);
        assert_eq!(b[8], 1); // interrupt.injected
        assert_eq!(b[9], 0x31); // interrupt.nr
        assert_eq!(b[10], 0); // interrupt.soft: not a software interrupt
        assert_eq!(b[11], 2); // interrupt.shadow
                              // The flags say the shadow is the one to believe.
        assert_eq!(&b[20..24], &0x4u32.to_le_bytes());
        // No exception and no NMI are reported.
        assert_eq!(&b[0..8], &[0; 8]);
        assert_eq!(&b[12..16], &[0; 4]);
    }

    #[test]
    fn events_with_nothing_pending_reports_no_interrupt() {
        let b = events(None, 0);
        assert_eq!(b[8], 0);
        assert_eq!(b[9], 0);
        let ev = parse_events(&b);
        assert_eq!(ev.interrupt, None);
        assert_eq!(ev.shadow, Some(0));
    }

    #[test]
    fn parse_events_reads_back_what_events_reported() {
        let ev = parse_events(&events(Some(0x40), 1));
        assert_eq!(ev.interrupt, Some(0x40));
        assert_eq!(ev.shadow, Some(1));
    }

    #[test]
    fn parse_events_takes_the_shadow_only_when_the_flags_say_so() {
        let mut b = alloc::vec![0u8; KVM_EVENTS_SIZE];
        b[11] = 3;
        // Without KVM_VCPUEVENT_VALID_SHADOW the field is not user space's
        // to set, whatever is in it.
        assert_eq!(parse_events(&b).shadow, None);
        b[20..24].copy_from_slice(&0x4u32.to_le_bytes());
        assert_eq!(parse_events(&b).shadow, Some(3));
        // Only the two shadow bits (STI, MOV SS) are kept.
        b[11] = 0xff;
        assert_eq!(parse_events(&b).shadow, Some(3));
        // An injected interrupt is read whatever the flags say.
        b[20..24].copy_from_slice(&0u32.to_le_bytes());
        b[8] = 1;
        b[9] = 0x21;
        assert_eq!(parse_events(&b).interrupt, Some(0x21));
    }
}
