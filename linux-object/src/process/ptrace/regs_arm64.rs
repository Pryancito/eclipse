//! The registers of an aarch64 tracee as `ptrace(2)` hands them out, by
//! register set (`PTRACE_GETREGSET`): there is no `PTRACE_GETREGS` or
//! `PTRACE_PEEKUSER` on this architecture.
//!
//! Plain layouts, with nothing of the machine in them, so that a host of
//! any architecture can check them.

use core::convert::TryInto;

/// `NT_ARM_TLS`: `tpidr_el0`.
pub const NT_ARM_TLS: usize = 0x401;
/// `NT_ARM_HW_BREAK` and `NT_ARM_HW_WATCH`: the debug registers, which a
/// debugger asks about first. None are lent out.
pub const NT_ARM_HW_BREAK: usize = 0x402;
pub const NT_ARM_HW_WATCH: usize = 0x403;
/// `NT_ARM_SYSTEM_CALL`: the number of the call a tracee stopped in, which
/// a tracer changes (or sets to -1, to skip the call) through this and not
/// through `x8`.
pub const NT_ARM_SYSTEM_CALL: usize = 0x404;

/// `sizeof(struct user_pt_regs)`: `x0`-`x30`, `sp`, `pc`, `pstate`.
pub const REGS_SIZE: usize = 34 * 8;

/// `sizeof(struct user_fpsimd_state)`: `v0`-`v31`, `fpsr`, `fpcr` and
/// two reserved words.
pub const FPREGS_SIZE: usize = 32 * 16 + 16;

/// PSTATE.SS, the software-step bit of `spsr_el1`.
pub const PSTATE_SS: u64 = 1 << 21;

/// The bits of `pstate` a tracer may set: the condition flags and the two
/// a program sets itself (`DIT`, `SSBS`). The mode is EL0t, AArch64, with
/// no exception masked; `valid_native_regs` forces a `pstate` that says
/// anything else back to the flags alone.
const PSTATE_NZCV: u64 = 0xf000_0000;
const PSTATE_USER: u64 = PSTATE_NZCV | (1 << 24) | (1 << 12);

/// `struct user_pt_regs`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UserPtRegs {
    pub regs: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub pstate: u64,
}

impl UserPtRegs {
    pub fn to_bytes(&self) -> [u8; REGS_SIZE] {
        let mut out = [0u8; REGS_SIZE];
        let tail = [self.sp, self.pc, self.pstate];
        let words = self.regs.iter().chain(tail.iter());
        for (chunk, w) in out.as_chunks_mut::<8>().0.iter_mut().zip(words) {
            chunk.copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.len() < REGS_SIZE {
            return None;
        }
        let word = |i: usize| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap());
        let mut regs = [0u64; 31];
        for (i, r) in regs.iter_mut().enumerate() {
            *r = word(i);
        }
        Some(Self {
            regs,
            sp: word(31),
            pc: word(32),
            pstate: word(33),
        })
    }
}

/// The `pstate` a tracee runs with after its tracer wrote `new` over
/// `old`: what `valid_native_regs` leaves of it, and the single-step bit
/// as the kernel had it, since that one is the kernel's to keep.
pub fn tracer_pstate(new: u64, old: u64) -> u64 {
    const MODE: u64 = 0x1f;
    const DAIF: u64 = 0xf << 6;
    let valid = new & (MODE | DAIF) == 0;
    let kept = if valid {
        new & PSTATE_USER
    } else {
        new & PSTATE_NZCV
    };
    kept | (old & PSTATE_SS)
}

/// `struct user_fpsimd_state` from the 128-bit registers (each as its low
/// and its high half), `fpsr` and `fpcr`.
pub fn fpsimd_to_bytes(q: &[u64; 64], fpsr: u32, fpcr: u32) -> [u8; FPREGS_SIZE] {
    let mut out = [0u8; FPREGS_SIZE];
    for (chunk, w) in out[..512].as_chunks_mut::<8>().0.iter_mut().zip(q.iter()) {
        chunk.copy_from_slice(&w.to_le_bytes());
    }
    out[512..516].copy_from_slice(&fpsr.to_le_bytes());
    out[516..520].copy_from_slice(&fpcr.to_le_bytes());
    out
}

/// The registers, `fpsr` and `fpcr` of a `struct user_fpsimd_state`.
pub fn fpsimd_from_bytes(b: &[u8]) -> Option<([u64; 64], u32, u32)> {
    if b.len() < FPREGS_SIZE {
        return None;
    }
    let mut q = [0u64; 64];
    for (w, chunk) in q.iter_mut().zip(b[..512].as_chunks::<8>().0) {
        *w = u64::from_le_bytes(*chunk);
    }
    let fpsr = u32::from_le_bytes(b[512..516].try_into().unwrap());
    let fpcr = u32::from_le_bytes(b[516..520].try_into().unwrap());
    Some((q, fpsr, fpcr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_pt_regs_round_trip_in_linux_order() {
        let mut u = UserPtRegs::default();
        for (i, r) in u.regs.iter_mut().enumerate() {
            *r = i as u64;
        }
        u.sp = 0x7fff_0000;
        u.pc = 0x40_1000;
        u.pstate = 0x6000_0000;
        let b = u.to_bytes();
        assert_eq!(&b[8 * 8..9 * 8], &8u64.to_le_bytes(), "x8 is word 8");
        assert_eq!(&b[31 * 8..32 * 8], &0x7fff_0000u64.to_le_bytes());
        assert_eq!(&b[32 * 8..33 * 8], &0x40_1000u64.to_le_bytes());
        assert_eq!(UserPtRegs::from_bytes(&b), Some(u));
        assert_eq!(UserPtRegs::from_bytes(&b[..REGS_SIZE - 1]), None);
    }

    #[test]
    fn a_tracer_cannot_leave_el0_or_mask_exceptions() {
        // The flags go through.
        assert_eq!(tracer_pstate(0xf000_0000, 0), 0xf000_0000);
        // EL1h, or IRQs masked: only the flags are kept.
        assert_eq!(tracer_pstate(0x6000_0005, 0), 0x6000_0000);
        assert_eq!(tracer_pstate(0x6000_0080, 0), 0x6000_0000);
        // The step bit stays as the kernel had it, either way.
        assert_eq!(tracer_pstate(PSTATE_SS, 0), 0);
        assert_eq!(tracer_pstate(0, PSTATE_SS), PSTATE_SS);
    }

    #[test]
    fn fpsimd_state_is_528_bytes_with_fpsr_then_fpcr() {
        let mut q = [0u64; 64];
        q[0] = 1;
        q[63] = 0xdead;
        let b = fpsimd_to_bytes(&q, 0x10, 0x0300_0000);
        assert_eq!(b.len(), 528);
        assert_eq!(&b[504..512], &0xdeadu64.to_le_bytes());
        assert_eq!(&b[512..516], &0x10u32.to_le_bytes());
        assert_eq!(fpsimd_from_bytes(&b), Some((q, 0x10, 0x0300_0000)));
    }
}
