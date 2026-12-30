//! The registers of a riscv64 tracee as `ptrace(2)` hands them out, by
//! register set (`PTRACE_GETREGSET`).
//!
//! Plain layouts, with nothing of the machine in them, so that a host of
//! any architecture can check them.

use core::convert::TryInto;

/// `sizeof(struct user_regs_struct)`: `pc`, then `x1`-`x31`.
pub const REGS_SIZE: usize = 32 * 8;

/// `sizeof(struct __riscv_d_ext_state)`: `f0`-`f31` and `fcsr`, padded.
pub const FPREGS_SIZE: usize = 33 * 8;

/// `struct user_regs_struct`: word 0 is `pc`, word `i` is `x<i>`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UserRegs(pub [u64; 32]);

impl UserRegs {
    pub fn to_bytes(&self) -> [u8; REGS_SIZE] {
        let mut out = [0u8; REGS_SIZE];
        for (chunk, w) in out.as_chunks_mut::<8>().0.iter_mut().zip(self.0.iter()) {
            chunk.copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.len() < REGS_SIZE {
            return None;
        }
        let mut w = [0u64; 32];
        for (r, chunk) in w.iter_mut().zip(b.as_chunks::<8>().0) {
            *r = u64::from_le_bytes(*chunk);
        }
        Some(Self(w))
    }
}

/// `struct __riscv_d_ext_state` from `f0`-`f31` and `fcsr`.
pub fn fp_to_bytes(f: &[u64; 32], fcsr: u32) -> [u8; FPREGS_SIZE] {
    let mut out = [0u8; FPREGS_SIZE];
    for (chunk, w) in out[..256].as_chunks_mut::<8>().0.iter_mut().zip(f.iter()) {
        chunk.copy_from_slice(&w.to_le_bytes());
    }
    out[256..260].copy_from_slice(&fcsr.to_le_bytes());
    out
}

/// `f0`-`f31` and `fcsr` of a `struct __riscv_d_ext_state`.
pub fn fp_from_bytes(b: &[u8]) -> Option<([u64; 32], u32)> {
    if b.len() < 260 {
        return None;
    }
    let mut f = [0u64; 32];
    for (w, chunk) in f.iter_mut().zip(b[..256].as_chunks::<8>().0) {
        *w = u64::from_le_bytes(*chunk);
    }
    Some((f, u32::from_le_bytes(b[256..260].try_into().unwrap())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_regs_round_trip_with_pc_first() {
        let mut u = UserRegs::default();
        for (i, r) in u.0.iter_mut().enumerate() {
            *r = 100 + i as u64;
        }
        let b = u.to_bytes();
        assert_eq!(&b[..8], &100u64.to_le_bytes(), "pc is word 0");
        assert_eq!(&b[10 * 8..11 * 8], &110u64.to_le_bytes(), "a0 is x10");
        assert_eq!(UserRegs::from_bytes(&b), Some(u));
        assert_eq!(UserRegs::from_bytes(&b[..8]), None);
    }

    #[test]
    fn fp_state_is_264_bytes_with_fcsr_last() {
        let mut f = [0u64; 32];
        f[31] = 7;
        let b = fp_to_bytes(&f, 0xe0);
        assert_eq!(b.len(), 264);
        assert_eq!(&b[248..256], &7u64.to_le_bytes());
        assert_eq!(&b[256..260], &0xe0u32.to_le_bytes());
        assert_eq!(fp_from_bytes(&b), Some((f, 0xe0)));
    }
}
