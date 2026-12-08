//! The x86 instructions a guest touches MMIO with, decoded: enough of
//! `mov` and `movzx`/`movsx` for `/dev/kvm` to turn a second-stage fault on
//! an unmapped page into `KVM_EXIT_MMIO` (see `kvm`), as Linux's KVM
//! instruction emulator does for these.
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
        assert_eq!(decode(&[0x01, 0x08], LONG), None); // add [rax], ecx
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
}
