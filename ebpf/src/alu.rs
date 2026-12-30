//! What an ALU instruction does to concrete values.
//!
//! One function for the interpreter and for the verifier: when both inputs
//! of an operation are known the verifier folds them with [`alu64`] /
//! [`alu32`], so what it believes a register holds is, bit for bit, what the
//! run will put there. Linux had CVEs from the two disagreeing (division by
//! zero, 32-bit truncation: LTP `bpf_prog05`); here they cannot.

use crate::insn::*;

/// `op` of class `BPF_ALU64` on `dst` and `src`. `off` is the instruction's
/// offset: 1 makes `DIV`/`MOD` signed, 8/16/32 make `MOV` sign-extend.
/// `END` takes its width in `src` (the instruction's `imm`).
pub fn alu64(op: u8, off: i16, dst: u64, src: u64) -> u64 {
    match op {
        ADD => dst.wrapping_add(src),
        SUB => dst.wrapping_sub(src),
        MUL => dst.wrapping_mul(src),
        DIV if off == 1 => {
            if src == 0 {
                0
            } else {
                (dst as i64).wrapping_div(src as i64) as u64
            }
        }
        DIV => dst.checked_div(src).unwrap_or(0),
        MOD if off == 1 => {
            if src == 0 {
                dst
            } else {
                (dst as i64).wrapping_rem(src as i64) as u64
            }
        }
        MOD => {
            if src == 0 {
                dst
            } else {
                dst % src
            }
        }
        OR => dst | src,
        AND => dst & src,
        XOR => dst ^ src,
        LSH => dst << (src & 63),
        RSH => dst >> (src & 63),
        ARSH => ((dst as i64) >> (src & 63)) as u64,
        NEG => (dst as i64).wrapping_neg() as u64,
        MOV => match off {
            8 => src as i8 as i64 as u64,
            16 => src as i16 as i64 as u64,
            32 => src as i32 as i64 as u64,
            _ => src,
        },
        // `BPF_ALU64 | BPF_END`: an unconditional byte swap of the low
        // `src` bits.
        END => bswap(dst, src as u32),
        _ => 0,
    }
}

/// `op` of class `BPF_ALU` on the low 32 bits; the answer is zero-extended,
/// as every 32-bit operation's is. `END` here is `BPF_TO_LE`/`BPF_TO_BE`,
/// chosen by `to_be`.
pub fn alu32(op: u8, off: i16, dst: u64, src: u64, to_be: bool) -> u64 {
    let d = dst as u32;
    let s = src as u32;
    let r: u32 = match op {
        ADD => d.wrapping_add(s),
        SUB => d.wrapping_sub(s),
        MUL => d.wrapping_mul(s),
        DIV if off == 1 => {
            if s == 0 {
                0
            } else {
                (d as i32).wrapping_div(s as i32) as u32
            }
        }
        DIV => d.checked_div(s).unwrap_or(0),
        MOD if off == 1 => {
            if s == 0 {
                d
            } else {
                (d as i32).wrapping_rem(s as i32) as u32
            }
        }
        MOD => {
            if s == 0 {
                d
            } else {
                d % s
            }
        }
        OR => d | s,
        AND => d & s,
        XOR => d ^ s,
        LSH => d << (s & 31),
        RSH => d >> (s & 31),
        ARSH => ((d as i32) >> (s & 31)) as u32,
        NEG => (d as i32).wrapping_neg() as u32,
        MOV => match off {
            8 => s as i8 as i32 as u32,
            16 => s as i16 as i32 as u32,
            _ => s,
        },
        END => return endian(dst, src as u32, to_be),
        _ => 0,
    };
    r as u64
}

/// Swap the bytes of the low `width` bits of `v` (16, 32 or 64), clearing
/// the rest.
pub fn bswap(v: u64, width: u32) -> u64 {
    match width {
        16 => (v as u16).swap_bytes() as u64,
        32 => (v as u32).swap_bytes() as u64,
        _ => v.swap_bytes(),
    }
}

/// `BPF_TO_LE` / `BPF_TO_BE` of the low `width` bits.
pub fn endian(v: u64, width: u32, to_be: bool) -> u64 {
    let swap = to_be == cfg!(target_endian = "little");
    if swap {
        bswap(v, width)
    } else {
        match width {
            16 => v as u16 as u64,
            32 => v as u32 as u64,
            _ => v,
        }
    }
}

/// Whether a conditional jump `op` is taken for `dst` against `src`, 64-bit
/// (`wide`) or on the low 32 bits.
pub fn jump_taken(op: u8, dst: u64, src: u64, wide: bool) -> bool {
    let (ud, us, sd, ss) = if wide {
        (dst, src, dst as i64, src as i64)
    } else {
        (
            dst as u32 as u64,
            src as u32 as u64,
            dst as i32 as i64,
            src as i32 as i64,
        )
    };
    match op {
        JEQ => ud == us,
        JNE => ud != us,
        JGT => ud > us,
        JGE => ud >= us,
        JLT => ud < us,
        JLE => ud <= us,
        JSGT => sd > ss,
        JSGE => sd >= ss,
        JSLT => sd < ss,
        JSLE => sd <= ss,
        JSET => ud & us != 0,
        _ => false,
    }
}
