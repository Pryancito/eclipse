//! The x86 instructions a guest touches MMIO with, decoded: enough of
//! `mov` and `movzx`/`movsx` for `/dev/kvm` to turn a second-stage fault on
//! an unmapped page into `KVM_EXIT_MMIO` (see `kvm`), as Linux's KVM
//! instruction emulator does for these.
//!
//! Also the ALU forms that only read memory: `add/or/and/sub/xor/cmp reg,
//! [mem]`, `cmp [mem], reg` and `test [mem], reg` (a guest masking an APIC
//! register with `and ecx, [rax]`, say), whose result and flags
//! [`alu`] computes. And the read-modify-write forms on memory:
//! `add/or/and/sub/xor [mem], reg|imm`, `cmp [mem], imm` and
//! `test [mem], imm` (`and dword [apic_lvt], 0xfffeffff` to unmask an
//! APIC interrupt): [`Op::Rmw`], read first, then written back.
//!
//! Pure: bytes and CPU mode in, what the instruction does and its length
//! out. Anything else (read-modify-write, string moves, SSE) is `None`, and
//! the vCPU reports an emulation failure instead of guessing.

/// The guest's code mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    /// 64-bit code (EFER.LMA and CS.L).
    pub long: bool,
    /// CS.D: 32-bit default operand and address size (ignored in 64-bit
    /// code).
    pub db: bool,
}

/// A register operand: 0-15 = RAX..R15 (at the operand's size); 16-19 =
/// AH, CH, DH, BH.
pub type RegId = u8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extend {
    /// The destination keeps its other bits (8/16-bit writes) or has its
    /// upper half cleared (32-bit writes in 64-bit code), as a `mov` does.
    None,
    Zero,
    Sign,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// Write `size` bytes to memory from a register or an immediate.
    Store { size: u8, src: Src },
    /// Read `size` bytes from memory into register `dst`, which is
    /// `dst_size` bytes wide.
    Load {
        size: u8,
        dst: RegId,
        dst_size: u8,
        extend: Extend,
    },
    /// Read `size` bytes from memory and combine them with register `reg`
    /// (`mem_first`: memory is the left operand, as `cmp [mem], reg`).
    Alu {
        size: u8,
        reg: RegId,
        kind: AluKind,
        mem_first: bool,
    },
    /// Read `size` bytes from memory, combine them (left operand) with
    /// `src`, and write the result back unless `kind` keeps only flags.
    Rmw { size: u8, kind: AluKind, src: Src },
}

/// An ALU operation that reads its memory operand only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AluKind {
    Add,
    Or,
    And,
    Sub,
    Xor,
    /// `sub` that keeps only the flags.
    Cmp,
    /// `and` that keeps only the flags.
    Test,
}

impl AluKind {
    /// The result goes back into the register.
    pub fn writes(self) -> bool {
        !matches!(self, AluKind::Cmp | AluKind::Test)
    }
}

/// The arithmetic flags an ALU operation sets: CF PF AF ZF SF OF.
pub const ALU_FLAGS: u64 = 0x8d5;

/// `a OP b` at `size` bytes: the result and the arithmetic flags (the
/// other bits of the returned flags are zero).
pub fn alu(kind: AluKind, a: u64, b: u64, size: u8) -> (u64, u64) {
    let bits = 8 * size as u32;
    let mask = if bits >= 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    let sign = 1u64 << (bits - 1);
    let (a, b) = (a & mask, b & mask);
    let (r, cf, of) = match kind {
        AluKind::Add => {
            let r = a.wrapping_add(b) & mask;
            (r, r < a, (!(a ^ b) & (a ^ r) & sign) != 0)
        }
        AluKind::Sub | AluKind::Cmp => {
            let r = a.wrapping_sub(b) & mask;
            (r, a < b, ((a ^ b) & (a ^ r) & sign) != 0)
        }
        AluKind::Or => (a | b, false, false),
        AluKind::And | AluKind::Test => (a & b, false, false),
        AluKind::Xor => (a ^ b, false, false),
    };
    let mut f = 0u64;
    if cf {
        f |= 1;
    }
    if (r as u8).count_ones().is_multiple_of(2) {
        f |= 1 << 2;
    }
    if matches!(kind, AluKind::Add | AluKind::Sub | AluKind::Cmp) && (a ^ b ^ r) & 0x10 != 0 {
        f |= 1 << 4;
    }
    if r == 0 {
        f |= 1 << 6;
    }
    if r & sign != 0 {
        f |= 1 << 7;
    }
    if of {
        f |= 1 << 11;
    }
    (r, f)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Src {
    Reg(RegId),
    Imm(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    pub op: Op,
    pub len: u8,
}

/// Decode the instruction at the start of `bytes` (up to 15 of them).
pub fn decode(bytes: &[u8], mode: Mode) -> Option<Insn> {
    let mut i = 0;
    let mut opsize16 = false;
    let mut addr_toggle = false;
    // Prefixes.
    loop {
        match *bytes.get(i)? {
            0x66 => opsize16 = true,
            0x67 => addr_toggle = true,
            0xf0 | 0xf2 | 0xf3 | 0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 => {}
            _ => break,
        }
        i += 1;
        if i >= 15 {
            return None;
        }
    }
    let mut rex = 0u8;
    if mode.long && (0x40..=0x4f).contains(bytes.get(i)?) {
        rex = bytes[i];
        i += 1;
    }
    let rex_w = rex & 8 != 0;
    let osz: u8 = if mode.long {
        if rex_w {
            8
        } else if opsize16 {
            2
        } else {
            4
        }
    } else if mode.db != opsize16 {
        4
    } else {
        2
    };
    let asz: u8 = if mode.long {
        if addr_toggle {
            4
        } else {
            8
        }
    } else if mode.db != addr_toggle {
        4
    } else {
        2
    };
    // A byte register: without REX, 4-7 are AH CH DH BH.
    let byte_reg = |n: u8| -> RegId {
        if rex == 0 && (4..8).contains(&n) {
            16 + (n - 4)
        } else {
            n
        }
    };

    let op = *bytes.get(i)?;
    i += 1;
    let insn = |op: Op, len: usize| -> Option<Insn> {
        if len > 15 || len > bytes.len() {
            return None;
        }
        Some(Insn { op, len: len as u8 })
    };
    match op {
        0x88 | 0x89 | 0x8a | 0x8b | 0xc6 | 0xc7 => {
            let (reg, after) = modrm(bytes, i, asz)?;
            let reg = reg | ((rex & 4) << 1);
            let size = if op & 1 == 0 { 1 } else { osz };
            match op {
                0x88 | 0x89 => insn(
                    Op::Store {
                        size,
                        src: Src::Reg(if size == 1 { byte_reg(reg) } else { reg }),
                    },
                    after,
                ),
                0x8a | 0x8b => insn(
                    Op::Load {
                        size,
                        dst: if size == 1 { byte_reg(reg) } else { reg },
                        dst_size: size,
                        extend: Extend::None,
                    },
                    after,
                ),
                _ => {
                    // C6 /0 ib, C7 /0 iw/id (sign-extended to 64 bits).
                    if reg & 7 != 0 {
                        return None;
                    }
                    let n = if size == 8 { 4 } else { size as usize };
                    let imm = read_le(bytes, after, n)?;
                    let imm = if size == 8 {
                        imm as u32 as i32 as i64 as u64
                    } else {
                        imm
                    };
                    insn(
                        Op::Store {
                            size,
                            src: Src::Imm(imm),
                        },
                        after + n,
                    )
                }
            }
        }
        0xa0..=0xa3 => {
            // mov al/eAX <-> moffs: the address is an immediate of the
            // address size.
            let size = if op & 1 == 0 { 1 } else { osz };
            let len = i + asz as usize;
            if op < 0xa2 {
                insn(
                    Op::Load {
                        size,
                        dst: 0,
                        dst_size: size,
                        extend: Extend::None,
                    },
                    len,
                )
            } else {
                insn(
                    Op::Store {
                        size,
                        src: Src::Reg(0),
                    },
                    len,
                )
            }
        }
        // add/or/and/sub/xor/cmp reg, r/m; cmp r/m, reg; test r/m, reg.
        0x02 | 0x03 | 0x0a | 0x0b | 0x22 | 0x23 | 0x2a | 0x2b | 0x32 | 0x33 | 0x3a | 0x3b
        | 0x38 | 0x39 | 0x84 | 0x85 => {
            let (reg, after) = modrm(bytes, i, asz)?;
            let reg = reg | ((rex & 4) << 1);
            let size = if op & 1 == 0 { 1 } else { osz };
            let (kind, mem_first) = match op & !1 {
                0x02 => (AluKind::Add, false),
                0x0a => (AluKind::Or, false),
                0x22 => (AluKind::And, false),
                0x2a => (AluKind::Sub, false),
                0x32 => (AluKind::Xor, false),
                0x3a => (AluKind::Cmp, false),
                0x38 => (AluKind::Cmp, true),
                _ => (AluKind::Test, true),
            };
            insn(
                Op::Alu {
                    size,
                    reg: if size == 1 { byte_reg(reg) } else { reg },
                    kind,
                    mem_first,
                },
                after,
            )
        }
        // add/or/and/sub/xor [mem], reg.
        0x00 | 0x01 | 0x08 | 0x09 | 0x20 | 0x21 | 0x28 | 0x29 | 0x30 | 0x31 => {
            let (reg, after) = modrm(bytes, i, asz)?;
            let reg = reg | ((rex & 4) << 1);
            let size = if op & 1 == 0 { 1 } else { osz };
            let kind = match op & !1 {
                0x00 => AluKind::Add,
                0x08 => AluKind::Or,
                0x20 => AluKind::And,
                0x28 => AluKind::Sub,
                _ => AluKind::Xor,
            };
            insn(
                Op::Rmw {
                    size,
                    kind,
                    src: Src::Reg(if size == 1 { byte_reg(reg) } else { reg }),
                },
                after,
            )
        }
        // Group 1: add/or/and/sub/xor/cmp [mem], imm (no adc/sbb), and
        // test [mem], imm.
        0x80 | 0x81 | 0x83 | 0xf6 | 0xf7 => {
            let (sub, after) = modrm(bytes, i, asz)?;
            let size = if op & 1 == 0 && op != 0x83 { 1 } else { osz };
            let kind = match (op, sub) {
                (0xf6 | 0xf7, 0) => AluKind::Test,
                (0xf6 | 0xf7, _) => return None,
                (_, 0) => AluKind::Add,
                (_, 1) => AluKind::Or,
                (_, 4) => AluKind::And,
                (_, 5) => AluKind::Sub,
                (_, 6) => AluKind::Xor,
                (_, 7) => AluKind::Cmp,
                _ => return None,
            };
            // An imm8 (sign-extended for 83), else imm16/imm32 (imm32
            // sign-extended at 8 bytes).
            let n = if op == 0x83 || size == 1 {
                1
            } else if size == 8 {
                4
            } else {
                size as usize
            };
            let imm = read_le(bytes, after, n)?;
            let imm = match n {
                1 => imm as u8 as i8 as i64 as u64,
                2 => imm as u16 as i16 as i64 as u64,
                _ => imm as u32 as i32 as i64 as u64,
            };
            insn(
                Op::Rmw {
                    size,
                    kind,
                    src: Src::Imm(imm),
                },
                after + n,
            )
        }
        0x0f => {
            let op2 = *bytes.get(i)?;
            i += 1;
            let (size, extend) = match op2 {
                0xb6 => (1, Extend::Zero),
                0xb7 => (2, Extend::Zero),
                0xbe => (1, Extend::Sign),
                0xbf => (2, Extend::Sign),
                _ => return None,
            };
            let (reg, after) = modrm(bytes, i, asz)?;
            insn(
                Op::Load {
                    size,
                    dst: reg | ((rex & 4) << 1),
                    dst_size: osz,
                    extend,
                },
                after,
            )
        }
        _ => None,
    }
}

/// The ModRM at `i` of a memory operand: its reg field (0-7) and where the
/// instruction goes on after the displacement. `None` for a register
/// operand (no memory access to emulate).
fn modrm(bytes: &[u8], i: usize, asz: u8) -> Option<(u8, usize)> {
    let m = *bytes.get(i)?;
    let (md, reg, rm) = (m >> 6, (m >> 3) & 7, m & 7);
    if md == 3 {
        return None;
    }
    let mut j = i + 1;
    if asz == 2 {
        j += match (md, rm) {
            (0, 6) => 2,
            (0, _) => 0,
            (1, _) => 1,
            _ => 2,
        };
    } else {
        let mut base = rm;
        if rm == 4 {
            base = *bytes.get(j)? & 7;
            j += 1;
        }
        j += match md {
            0 if rm == 5 || (rm == 4 && base == 5) => 4,
            0 => 0,
            1 => 1,
            _ => 4,
        };
    }
    Some((reg, j))
}

fn read_le(bytes: &[u8], at: usize, n: usize) -> Option<u64> {
    let b = bytes.get(at..at + n)?;
    let mut v = 0u64;
    for (k, &x) in b.iter().enumerate() {
        v |= (x as u64) << (8 * k);
    }
    Some(v)
}

/// The value register `r` holds at `size` bytes, from the 16 GPRs.
pub fn read_reg(gprs: &[u64; 16], r: RegId, size: u8) -> u64 {
    if r >= 16 {
        return (gprs[(r - 16) as usize] >> 8) & 0xff;
    }
    let v = gprs[r as usize];
    match size {
        1 => v & 0xff,
        2 => v & 0xffff,
        4 => v & 0xffff_ffff,
        _ => v,
    }
}

/// Write the `size`-byte `data` a [`Op::Load`] read into its register.
pub fn write_load(
    gprs: &mut [u64; 16],
    dst: RegId,
    dst_size: u8,
    size: u8,
    extend: Extend,
    data: u64,
) {
    let bits = 8 * size as u32;
    let data = if bits < 64 {
        data & ((1u64 << bits) - 1)
    } else {
        data
    };
    let value = match extend {
        Extend::Sign if bits < 64 => {
            let shift = 64 - bits;
            (((data << shift) as i64) >> shift) as u64
        }
        _ => data,
    };
    if dst >= 16 {
        let r = &mut gprs[(dst - 16) as usize];
        *r = (*r & !0xff00) | ((value & 0xff) << 8);
        return;
    }
    let r = &mut gprs[dst as usize];
    *r = match dst_size {
        1 => (*r & !0xff) | (value & 0xff),
        2 => (*r & !0xffff) | (value & 0xffff),
        // A 32-bit write clears the upper half.
        4 => value & 0xffff_ffff,
        _ => value,
    };
}

/// `mov %reg, %cr4` (`0f 22 /r`, register form, reg field 4): the
/// general register it reads (0 = RAX ... 15 = R15) and the instruction's
/// length. `None` for anything else (another control register too).
pub fn mov_to_cr4(bytes: &[u8], mode: Mode) -> Option<(usize, usize)> {
    let mut i = 0;
    let mut rex = 0u8;
    while i < bytes.len() && i < 14 {
        match bytes[i] {
            0x66 | 0x67 | 0xf2 | 0xf3 | 0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 => {
                rex = 0;
                i += 1;
            }
            b @ 0x40..=0x4f if mode.long => {
                rex = b;
                i += 1;
            }
            _ => break,
        }
    }
    if bytes.get(i..i + 2)? != [0x0f, 0x22] {
        return None;
    }
    let modrm = *bytes.get(i + 2)?;
    let reg = ((modrm >> 3) & 7) | if rex & 4 != 0 { 8 } else { 0 };
    if reg != 4 {
        return None;
    }
    let rm = (modrm & 7) as usize | if rex & 1 != 0 { 8 } else { 0 };
    Some((rm, i + 3))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Mode = Mode {
        long: true,
        db: false,
    };
    const PROT32: Mode = Mode {
        long: false,
        db: true,
    };
    const REAL: Mode = Mode {
        long: false,
        db: false,
    };

    #[test]
    fn and_reg_from_mmio() {
        // and ecx, [rax] (the guest's `23 08` at an APIC LVT register)
        let i = decode(&[0x23, 0x08, 0x44, 0x09], LONG).unwrap();
        assert_eq!(i.len, 2);
        assert_eq!(
            i.op,
            Op::Alu {
                size: 4,
                reg: 1,
                kind: AluKind::And,
                mem_first: false
            }
        );
        // or r9, [rdx+8]; cmp [rax], al; test [rbx], ecx
        let i = decode(&[0x4c, 0x0b, 0x4a, 0x08], LONG).unwrap();
        assert_eq!(
            (i.len, i.op),
            (
                4,
                Op::Alu {
                    size: 8,
                    reg: 9,
                    kind: AluKind::Or,
                    mem_first: false
                }
            )
        );
        let i = decode(&[0x38, 0x00], LONG).unwrap();
        assert_eq!(
            i.op,
            Op::Alu {
                size: 1,
                reg: 0,
                kind: AluKind::Cmp,
                mem_first: true
            }
        );
        let i = decode(&[0x85, 0x0b], LONG).unwrap();
        assert_eq!(
            i.op,
            Op::Alu {
                size: 4,
                reg: 1,
                kind: AluKind::Test,
                mem_first: true
            }
        );
        // A register operand is no memory access.
        assert_eq!(decode(&[0x23, 0xc8], LONG), None);
    }

    #[test]
    fn read_modify_write_forms() {
        // and dword [rax], 0xfffeffff (the guest's `81 20 ff ff fe ff`)
        let i = decode(&[0x81, 0x20, 0xff, 0xff, 0xfe, 0xff, 0x83], LONG).unwrap();
        assert_eq!(i.len, 6);
        assert_eq!(
            i.op,
            Op::Rmw {
                size: 4,
                kind: AluKind::And,
                src: Src::Imm(0xffff_ffff_fffe_ffff)
            }
        );
        // or dword [rax+0x10], 0x10 (83 /1 ib, sign-extended)
        let i = decode(&[0x83, 0x48, 0x10, 0x10], LONG).unwrap();
        assert_eq!(
            (i.len, i.op),
            (
                4,
                Op::Rmw {
                    size: 4,
                    kind: AluKind::Or,
                    src: Src::Imm(0x10)
                }
            )
        );
        // or byte [rax], 0x80; test byte [rax], 1; or [rdi], ecx
        let i = decode(&[0x80, 0x08, 0x80], LONG).unwrap();
        assert_eq!(
            i.op,
            Op::Rmw {
                size: 1,
                kind: AluKind::Or,
                src: Src::Imm(0xffff_ffff_ffff_ff80)
            }
        );
        let i = decode(&[0xf6, 0x00, 0x01], LONG).unwrap();
        assert_eq!(
            (i.len, i.op),
            (
                3,
                Op::Rmw {
                    size: 1,
                    kind: AluKind::Test,
                    src: Src::Imm(1)
                }
            )
        );
        let i = decode(&[0x09, 0x0f], LONG).unwrap();
        assert_eq!(
            i.op,
            Op::Rmw {
                size: 4,
                kind: AluKind::Or,
                src: Src::Reg(1)
            }
        );
        // 16-bit: and word [bx], 0x1234 in real mode.
        let i = decode(&[0x81, 0x27, 0x34, 0x12], REAL).unwrap();
        assert_eq!(
            (i.len, i.op),
            (
                4,
                Op::Rmw {
                    size: 2,
                    kind: AluKind::And,
                    src: Src::Imm(0x1234)
                }
            )
        );
        // adc / sbb / not are not emulated.
        assert_eq!(decode(&[0x81, 0x10, 1, 0, 0, 0], LONG), None);
        assert_eq!(decode(&[0xf7, 0x10], LONG), None);
    }

    #[test]
    fn alu_results_and_flags() {
        const CF: u64 = 1;
        const ZF: u64 = 1 << 6;
        const SF: u64 = 1 << 7;
        const OF: u64 = 1 << 11;
        const PF: u64 = 1 << 2;
        const AF: u64 = 1 << 4;
        assert_eq!(
            alu(AluKind::And, 0xffff_ff00, 0x0001_00ef, 4),
            (0x0001_0000, PF)
        );
        assert_eq!(alu(AluKind::Xor, 5, 5, 4), (0, ZF | PF));
        assert_eq!(alu(AluKind::Cmp, 1, 2, 4).1, CF | SF | PF | AF);
        assert_eq!(alu(AluKind::Add, 0x7f, 1, 1), (0x80, SF | OF | AF));
        assert_eq!(alu(AluKind::Add, 0xff, 1, 1), (0, CF | ZF | PF | AF));
        assert_eq!(
            alu(AluKind::Sub, 0x8000_0000, 1, 4),
            (0x7fff_ffff, OF | AF | PF)
        );
        assert_eq!(
            alu(AluKind::Or, 0, 0x8000_0000_0000_0000, 8),
            (1 << 63, SF | PF)
        );
        assert!(!AluKind::Test.writes() && AluKind::Or.writes());
    }

    #[test]
    fn mov_store_32_in_long_mode() {
        // mov [rax], ecx
        let i = decode(&[0x89, 0x08], LONG).unwrap();
        assert_eq!(
            i,
            Insn {
                op: Op::Store {
                    size: 4,
                    src: Src::Reg(1)
                },
                len: 2
            }
        );
    }

    #[test]
    fn rex_w_and_rex_r_widen_and_extend_the_register() {
        // mov [rdi+0x10], r9  (4c 89 4f 10)
        let i = decode(&[0x4c, 0x89, 0x4f, 0x10], LONG).unwrap();
        assert_eq!(
            i.op,
            Op::Store {
                size: 8,
                src: Src::Reg(9)
            }
        );
        assert_eq!(i.len, 4);
    }

    #[test]
    fn load_with_sib_and_disp32() {
        // mov eax, [rbx+rcx*4+0x12345678]  (8b 84 8b 78 56 34 12)
        let i = decode(&[0x8b, 0x84, 0x8b, 0x78, 0x56, 0x34, 0x12], LONG).unwrap();
        assert_eq!(i.len, 7);
        assert_eq!(
            i.op,
            Op::Load {
                size: 4,
                dst: 0,
                dst_size: 4,
                extend: Extend::None
            }
        );
    }

    #[test]
    fn rip_relative_has_a_disp32() {
        // mov eax, [rip+0x100]  (8b 05 00 01 00 00)
        assert_eq!(decode(&[0x8b, 0x05, 0, 1, 0, 0], LONG).unwrap().len, 6);
    }

    #[test]
    fn sib_with_no_base_has_a_disp32() {
        // mov [rax*2+0x1000], edx  (89 14 45 00 10 00 00)
        assert_eq!(
            decode(&[0x89, 0x14, 0x45, 0, 0x10, 0, 0], LONG)
                .unwrap()
                .len,
            7
        );
    }

    #[test]
    fn imm_store_sign_extends_to_64() {
        // mov qword [rax], -1  (48 c7 00 ff ff ff ff)
        let i = decode(&[0x48, 0xc7, 0x00, 0xff, 0xff, 0xff, 0xff], LONG).unwrap();
        assert_eq!(
            i.op,
            Op::Store {
                size: 8,
                src: Src::Imm(u64::MAX)
            }
        );
        assert_eq!(i.len, 7);
    }

    #[test]
    fn operand_size_prefix_makes_16_bit() {
        // mov word [eax], 0x1234  (66 c7 00 34 12) in 32-bit code
        let i = decode(&[0x66, 0xc7, 0x00, 0x34, 0x12], PROT32).unwrap();
        assert_eq!(
            i.op,
            Op::Store {
                size: 2,
                src: Src::Imm(0x1234)
            }
        );
        assert_eq!(i.len, 5);
    }

    #[test]
    fn real_mode_uses_16_bit_addressing() {
        // mov [bp+si+0x10], al  (88 42 10) and mov ax, [0x1234] (8b 06 34 12)
        assert_eq!(decode(&[0x88, 0x42, 0x10], REAL).unwrap().len, 3);
        let i = decode(&[0x8b, 0x06, 0x34, 0x12], REAL).unwrap();
        assert_eq!(i.len, 4);
        assert_eq!(
            i.op,
            Op::Load {
                size: 2,
                dst: 0,
                dst_size: 2,
                extend: Extend::None
            }
        );
    }

    #[test]
    fn byte_registers_4_to_7_are_high_bytes_without_rex() {
        // mov [rax], ah  (88 20); with a REX, it is SPL (40 88 20).
        assert_eq!(
            decode(&[0x88, 0x20], LONG).unwrap().op,
            Op::Store {
                size: 1,
                src: Src::Reg(16)
            }
        );
        assert_eq!(
            decode(&[0x40, 0x88, 0x20], LONG).unwrap().op,
            Op::Store {
                size: 1,
                src: Src::Reg(4)
            }
        );
    }

    #[test]
    fn moffs_takes_the_address_size() {
        // mov eax, [moffs32] in 32-bit code: a1 + 4 bytes.
        assert_eq!(decode(&[0xa1, 0, 0, 0xc0, 0xfe], PROT32).unwrap().len, 5);
        // mov [moffs64], al in 64-bit code: a2 + 8 bytes.
        assert_eq!(
            decode(&[0xa2, 0, 0, 0, 0, 0, 0, 0, 0], LONG).unwrap().len,
            9
        );
    }

    #[test]
    fn movzx_and_movsx() {
        // movzx eax, byte [rbx]  (0f b6 03)
        assert_eq!(
            decode(&[0x0f, 0xb6, 0x03], LONG).unwrap(),
            Insn {
                op: Op::Load {
                    size: 1,
                    dst: 0,
                    dst_size: 4,
                    extend: Extend::Zero
                },
                len: 3
            }
        );
        // movsx rcx, word [rax]  (48 0f bf 08)
        assert_eq!(
            decode(&[0x48, 0x0f, 0xbf, 0x08], LONG).unwrap().op,
            Op::Load {
                size: 2,
                dst: 1,
                dst_size: 8,
                extend: Extend::Sign
            }
        );
    }

    #[test]
    fn register_operands_and_unknown_opcodes_are_refused() {
        assert_eq!(decode(&[0x89, 0xc8], LONG), None); // mov eax, ecx
        assert_eq!(decode(&[0x11, 0x08], LONG), None); // adc [rax], ecx
        assert_eq!(decode(&[0xc7, 0x08, 0, 0, 0, 0], LONG), None); // C7 /1
        assert_eq!(decode(&[0x89], LONG), None); // truncated
    }

    #[test]
    fn loads_write_registers_like_the_cpu() {
        let mut g = [u64::MAX; 16];
        write_load(&mut g, 0, 4, 4, Extend::None, 0x1234_5678);
        assert_eq!(g[0], 0x1234_5678);
        write_load(&mut g, 1, 2, 2, Extend::None, 0xabcd);
        assert_eq!(g[1], 0xffff_ffff_ffff_abcd);
        write_load(&mut g, 16, 1, 1, Extend::None, 0x12); // AH
        assert_eq!(g[0], 0x1234_1278);
        write_load(&mut g, 2, 8, 1, Extend::Sign, 0x80);
        assert_eq!(g[2], 0xffff_ffff_ffff_ff80);
        write_load(&mut g, 3, 4, 2, Extend::Zero, 0x8000);
        assert_eq!(g[3], 0x8000);
        assert_eq!(read_reg(&g, 16, 1), 0x12);
        assert_eq!(read_reg(&g, 1, 2), 0xabcd);
    }

    #[test]
    fn mov_to_cr4_names_its_source_register() {
        let long = Mode {
            long: true,
            db: false,
        };
        let prot = Mode {
            long: false,
            db: true,
        };
        assert_eq!(mov_to_cr4(&[0x0f, 0x22, 0xe0], long), Some((0, 3)), "rax");
        assert_eq!(mov_to_cr4(&[0x0f, 0x22, 0xe7], long), Some((7, 3)), "rdi");
        assert_eq!(
            mov_to_cr4(&[0x41, 0x0f, 0x22, 0xe0], long),
            Some((8, 4)),
            "r8"
        );
        assert_eq!(mov_to_cr4(&[0x0f, 0x22, 0xd8], long), None, "cr3");
        assert_eq!(mov_to_cr4(&[0x44, 0x0f, 0x22, 0xe0], long), None, "cr12");
        // Outside long mode 0x41 is `inc ecx`, not a REX.
        assert_eq!(mov_to_cr4(&[0x41, 0x0f, 0x22, 0xe0], prot), None);
        assert_eq!(mov_to_cr4(&[0x0f, 0x22, 0xe1], prot), Some((1, 3)));
    }
}
