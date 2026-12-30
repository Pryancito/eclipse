//! The `BPF_*` instruction macros of `linux/filter.h`, as functions.

use crate::insn::*;

pub fn ins(code: u8, dst: u8, src: u8, off: i16, imm: i32) -> Insn {
    Insn {
        code,
        dst,
        src,
        off,
        imm,
    }
}
pub fn alu64_reg(op: u8, d: u8, s: u8) -> Insn {
    ins(ALU64 | op | X, d, s, 0, 0)
}
pub fn alu32_reg(op: u8, d: u8, s: u8) -> Insn {
    ins(ALU | op | X, d, s, 0, 0)
}
pub fn alu64_imm(op: u8, d: u8, imm: i32) -> Insn {
    ins(ALU64 | op | K, d, 0, 0, imm)
}
pub fn alu32_imm(op: u8, d: u8, imm: i32) -> Insn {
    ins(ALU | op | K, d, 0, 0, imm)
}
pub fn mov64_reg(d: u8, s: u8) -> Insn {
    alu64_reg(MOV, d, s)
}
pub fn mov64_imm(d: u8, imm: i32) -> Insn {
    alu64_imm(MOV, d, imm)
}
pub fn mov32_imm(d: u8, imm: i32) -> Insn {
    alu32_imm(MOV, d, imm)
}
/// `BPF_LD_IMM64`: two instructions.
pub fn ld_imm64(d: u8, v: u64) -> [Insn; 2] {
    [
        ins(LD | IMM | DW, d, 0, 0, v as u32 as i32),
        ins(0, 0, 0, 0, (v >> 32) as u32 as i32),
    ]
}
/// `BPF_LD_MAP_FD`.
pub fn ld_map_fd(d: u8, fd: i32) -> [Insn; 2] {
    [
        ins(LD | IMM | DW, d, PSEUDO_MAP_FD, 0, fd),
        ins(0, 0, 0, 0, 0),
    ]
}
pub fn st_mem(size: u8, d: u8, off: i16, imm: i32) -> Insn {
    ins(ST | MEM | size, d, 0, off, imm)
}
pub fn stx_mem(size: u8, d: u8, s: u8, off: i16) -> Insn {
    ins(STX | MEM | size, d, s, off, 0)
}
pub fn ldx_mem(size: u8, d: u8, s: u8, off: i16) -> Insn {
    ins(LDX | MEM | size, d, s, off, 0)
}
pub fn jmp_imm(op: u8, d: u8, imm: i32, off: i16) -> Insn {
    ins(JMP | op | K, d, 0, off, imm)
}
pub fn jmp_reg(op: u8, d: u8, s: u8, off: i16) -> Insn {
    ins(JMP | op | X, d, s, off, 0)
}
pub fn ja(off: i16) -> Insn {
    ins(JMP | JA, 0, 0, off, 0)
}
pub fn call(f: i32) -> Insn {
    ins(JMP | CALL, 0, 0, 0, f)
}
pub fn exit() -> Insn {
    ins(JMP | EXIT, 0, 0, 0, 0)
}

/// Concatenate instructions and pairs.
#[macro_export]
macro_rules! prog {
    ($($e:expr),* $(,)?) => {{
        let mut v: alloc::vec::Vec<$crate::insn::Insn> = alloc::vec::Vec::new();
        $( $crate::tests::asm::Push::push_to($e, &mut v); )*
        v
    }};
}

pub trait Push {
    fn push_to(self, v: &mut alloc::vec::Vec<Insn>);
}
impl Push for Insn {
    fn push_to(self, v: &mut alloc::vec::Vec<Insn>) {
        v.push(self)
    }
}
impl Push for [Insn; 2] {
    fn push_to(self, v: &mut alloc::vec::Vec<Insn>) {
        v.extend_from_slice(&self)
    }
}
impl Push for alloc::vec::Vec<Insn> {
    fn push_to(self, v: &mut alloc::vec::Vec<Insn>) {
        v.extend(self)
    }
}

/// `BPF_MAP_ARRAY_STX` of LTP's `bpf_common.h`: `map[idx] = reg`.
pub fn map_array_stx(fd: i32, idx: i32, reg: u8) -> alloc::vec::Vec<Insn> {
    crate::prog![
        ld_map_fd(1, fd),
        mov64_reg(2, FP),
        alu64_imm(ADD, 2, -4),
        st_mem(W, 2, 0, idx),
        call(crate::helpers::MAP_LOOKUP_ELEM),
        jmp_imm(JNE, 0, 0, 1),
        exit(),
        stx_mem(DW, 0, reg, 0),
    ]
}
