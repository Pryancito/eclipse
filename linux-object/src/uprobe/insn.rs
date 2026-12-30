//! The x86_64 instruction a uprobe replaces with `int3`, analysed: how long
//! it is, and how the thread that hit the probe goes on as if the
//! instruction had run where it was (`arch_uprobe_analyze_insn`).
//!
//! Pure: up to 15 bytes in, a [`Plan`] or a refusal out. Three ways on:
//!
//! - [`Plan::Skip`]: a `nop` or `endbr64`, which does nothing; the thread
//!   goes on after it.
//! - [`Plan::Jmp`], [`Plan::Call`], [`Plan::Jcc`]: a relative branch, made
//!   by the kernel (`branch_emulate_op`), because its target is relative to
//!   where it is and it cannot run anywhere else.
//! - [`Plan::Xol`]: everything else runs "out of line", copied into a slot
//!   of the process's `[uprobes]` page and followed there by a jump back to
//!   the instruction after the probe. A RIP-relative memory operand has its
//!   displacement moved by the distance to the slot ([`Plan::Xol`]'s
//!   `rip_disp`), which is why the slot page lies within 2 GiB of the code.
//!
//! What it refuses (`-ENOTSUPP` in Linux) is what cannot run out of line or
//! must not be probed: `int3`/`int n`/`int1`, far transfers, `iret`, port
//! I/O, `hlt`/`cli`/`sti`, the system instructions of the `0f` map, `loop`
//! and `jrcxz` (relative, and not emulated here), and the encodings that do
//! not exist in 64-bit mode.

use core::convert::{TryFrom, TryInto};

/// How a thread that hit a probe on this instruction goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// The instruction does nothing: on at `addr + len`.
    Skip,
    /// `jmp rel`: on at `addr + len + rel`.
    Jmp(i64),
    /// `call rel32`: `addr + len` pushed, on at `addr + len + rel`.
    Call(i64),
    /// `jcc rel`, condition `cc` (the low nibble of the opcode).
    Jcc(u8, i64),
    /// Run a copy in a slot. `rip_disp` is the offset, inside the
    /// instruction, of a RIP-relative `disp32` the copy has to have moved.
    Xol {
        /// Where the `disp32` of a RIP-relative operand is.
        rip_disp: Option<usize>,
    },
}

/// An analysed instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    /// Its length in bytes, prefixes included.
    pub len: usize,
    /// How a thread goes on past it.
    pub plan: Plan,
}

/// Why an instruction cannot carry a probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The bytes end before the instruction does.
    Short,
    /// Not an instruction in 64-bit mode.
    Invalid,
    /// An instruction a probe may not sit on (see the module).
    Unsupported,
}

/// The longest x86 instruction.
pub const MAX_LEN: usize = 15;

/// One-byte opcodes that take a ModRM byte (64-bit mode).
fn one_byte_has_modrm(op: u8) -> bool {
    match op {
        0x00..=0x3f => op & 0x07 < 4,
        0x63 | 0x69 | 0x6b => true,
        0x80..=0x8f => true,
        0xc0 | 0xc1 | 0xc6 | 0xc7 => true,
        0xd0..=0xd3 | 0xd8..=0xdf => true,
        0xf6 | 0xf7 | 0xfe | 0xff => true,
        _ => false,
    }
}

/// One-byte opcodes not valid in 64-bit mode, or not to be probed.
fn one_byte_refused(op: u8) -> Option<Refusal> {
    match op {
        0x06 | 0x07 | 0x0e | 0x16 | 0x17 | 0x1e | 0x1f | 0x27 | 0x2f | 0x37 | 0x3f | 0x60
        | 0x61 | 0x82 | 0x9a | 0xce | 0xd4 | 0xd5 | 0xd6 | 0xea => Some(Refusal::Invalid),
        // ins/outs, in/out, far ret, int3, int n, iret, int1, hlt, cli, sti,
        // loop/loopz/loopnz/jrcxz.
        0x6c..=0x6f
        | 0xe0..=0xe7
        | 0xec..=0xef
        | 0xca
        | 0xcb
        | 0xcc
        | 0xcd
        | 0xcf
        | 0xf1
        | 0xf4
        | 0xfa
        | 0xfb => Some(Refusal::Unsupported),
        _ => None,
    }
}

/// Bytes of immediate after the ModRM/SIB/displacement of a one-byte
/// opcode. `opsize16` is a `66` prefix, `rex_w` a REX.W, `addr32` a `67`.
fn one_byte_imm(op: u8, reg: u8, opsize16: bool, rex_w: bool, addr32: bool) -> usize {
    let z = if opsize16 { 2 } else { 4 };
    match op {
        0x04 | 0x0c | 0x14 | 0x1c | 0x24 | 0x2c | 0x34 | 0x3c => 1,
        0x05 | 0x0d | 0x15 | 0x1d | 0x25 | 0x2d | 0x35 | 0x3d => z,
        0x68 | 0x69 | 0x81 | 0xa9 | 0xc7 | 0xe8 | 0xe9 => z,
        0x6a
        | 0x6b
        | 0x70..=0x7f
        | 0x80
        | 0x83
        | 0xa8
        | 0xb0..=0xb7
        | 0xc0
        | 0xc1
        | 0xc6
        | 0xcd
        | 0xe0..=0xe7
        | 0xeb => 1,
        0xa0..=0xa3 => {
            if addr32 {
                4
            } else {
                8
            }
        }
        0xb8..=0xbf => {
            if rex_w {
                8
            } else {
                z
            }
        }
        0xc2 | 0xca => 2,
        0xc8 => 3,
        0xf6 if reg < 2 => 1,
        0xf7 if reg < 2 => z,
        _ => 0,
    }
}

/// `0f xx` opcodes with no ModRM byte.
fn two_byte_no_modrm(op: u8) -> bool {
    matches!(
        op,
        0x05..=0x09 | 0x0b | 0x0e | 0x30..=0x37 | 0x77 | 0x80..=0x8f | 0xa0..=0xa2 | 0xa8..=0xaa
            | 0xc8..=0xcf
    )
}

/// `0f xx` opcodes refused.
fn two_byte_refused(op: u8) -> Option<Refusal> {
    match op {
        0x04 | 0x0a | 0x0c | 0x0f | 0x24..=0x27 | 0x36 | 0x39 | 0x3b..=0x3f | 0x7a | 0x7b => {
            Some(Refusal::Invalid)
        }
        // Segment/descriptor-table and system instructions, invd, wbinvd,
        // ud2, msr access, sysenter/sysexit/sysret, getsec, vmread/vmwrite,
        // rsm, ud1, ud0.
        0x00
        | 0x01
        | 0x06..=0x09
        | 0x0b
        | 0x30
        | 0x32
        | 0x34
        | 0x35
        | 0x37
        | 0x78
        | 0x79
        | 0xaa
        | 0xb9
        | 0xff => Some(Refusal::Unsupported),
        _ => None,
    }
}

/// `0f xx` opcodes with an `imm8`.
fn two_byte_imm8(op: u8) -> bool {
    matches!(op, 0x70..=0x73 | 0xa4 | 0xac | 0xba | 0xc2 | 0xc4..=0xc6)
}

/// The length of a ModRM, its SIB and its displacement at `b[0]`, and the
/// offset (from the ModRM) of a RIP-relative `disp32`.
fn modrm_len(b: &[u8]) -> Result<(usize, Option<usize>), Refusal> {
    let modrm = *b.first().ok_or(Refusal::Short)?;
    let (md, rm) = (modrm >> 6, modrm & 7);
    if md == 3 {
        return Ok((1, None));
    }
    let mut len = 1;
    let mut rip = None;
    let disp = if rm == 4 {
        let sib = *b.get(1).ok_or(Refusal::Short)?;
        len += 1;
        match md {
            0 if sib & 7 == 5 => 4,
            0 => 0,
            1 => 1,
            _ => 4,
        }
    } else {
        match md {
            0 if rm == 5 => {
                rip = Some(1);
                4
            }
            0 => 0,
            1 => 1,
            _ => 4,
        }
    };
    Ok((len + disp, rip))
}

/// Analyse the instruction at the start of `b`.
pub fn analyze(b: &[u8]) -> Result<Insn, Refusal> {
    let b = &b[..b.len().min(MAX_LEN)];
    let mut i = 0;
    let (mut opsize16, mut addr32, mut rep) = (false, false, false);
    // Legacy prefixes, then at most one REX right before the opcode.
    loop {
        match *b.get(i).ok_or(Refusal::Short)? {
            0x66 => opsize16 = true,
            0x67 => addr32 = true,
            0xf3 => rep = true,
            0xf0 | 0xf2 | 0x2e | 0x36 | 0x3e | 0x26 | 0x64 | 0x65 => {}
            _ => break,
        }
        i += 1;
    }
    let mut rex = 0u8;
    if let Some(&r @ 0x40..=0x4f) = b.get(i) {
        rex = r;
        i += 1;
    }
    let rex_w = rex & 8 != 0;
    let op = *b.get(i).ok_or(Refusal::Short)?;
    i += 1;
    let done = |len: usize, plan: Plan| -> Result<Insn, Refusal> {
        if len > b.len() {
            return Err(if len > MAX_LEN {
                Refusal::Invalid
            } else {
                Refusal::Short
            });
        }
        Ok(Insn { len, plan })
    };
    let rel = |at: usize, n: usize| -> Result<i64, Refusal> {
        let s = b.get(at..at + n).ok_or(Refusal::Short)?;
        Ok(match n {
            1 => s[0] as i8 as i64,
            _ => i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as i64,
        })
    };
    match op {
        0xc4 | 0xc5 | 0x62 => return vex(b, i - 1, rex != 0),
        0x8f if b.get(i).is_some_and(|m| m & 0x1f >= 8) => return Err(Refusal::Unsupported),
        0x0f => return two_byte(b, i, opsize16, rep, rex),
        _ => {}
    }
    if let Some(r) = one_byte_refused(op) {
        return Err(r);
    }
    // Near relative branches: emulated. A `66` would make them 16-bit,
    // which AMD honours and Intel ignores: refused rather than guessed.
    match op {
        0xe8 | 0xe9 | 0xeb | 0x70..=0x7f if opsize16 => return Err(Refusal::Unsupported),
        0xe8 => return done(i + 4, Plan::Call(rel(i, 4)?)),
        0xe9 => return done(i + 4, Plan::Jmp(rel(i, 4)?)),
        0xeb => return done(i + 1, Plan::Jmp(rel(i, 1)?)),
        0x70..=0x7f => return done(i + 1, Plan::Jcc(op & 0xf, rel(i, 1)?)),
        // `nop` (not `xchg r8, rax`, which is `90` with REX.B) and `pause`.
        0x90 if rex & 1 == 0 => return done(i, Plan::Skip),
        _ => {}
    }
    let mut len = i;
    let mut rip = None;
    let mut reg = 0;
    if one_byte_has_modrm(op) {
        let m = *b.get(i).ok_or(Refusal::Short)?;
        reg = (m >> 3) & 7;
        // `call far`/`jmp far` through memory.
        if op == 0xff && (reg == 3 || reg == 5) {
            return Err(Refusal::Unsupported);
        }
        let (n, r) = modrm_len(&b[i..])?;
        rip = r.map(|r| i + r);
        len += n;
    }
    len += one_byte_imm(op, reg, opsize16, rex_w, addr32);
    done(len, Plan::Xol { rip_disp: rip })
}

/// A `0f` opcode at `b[i]`.
fn two_byte(b: &[u8], i: usize, opsize16: bool, rep: bool, rex: u8) -> Result<Insn, Refusal> {
    let op = *b.get(i).ok_or(Refusal::Short)?;
    let i = i + 1;
    let fits = |len: usize, plan: Plan| -> Result<Insn, Refusal> {
        if len > b.len() {
            return Err(Refusal::Short);
        }
        Ok(Insn { len, plan })
    };
    match op {
        0x38 | 0x3a => {
            // Three-byte maps: always a ModRM, and an imm8 in `0f 3a`.
            let _op3 = *b.get(i).ok_or(Refusal::Short)?;
            let (n, r) = modrm_len(b.get(i + 1..).ok_or(Refusal::Short)?)?;
            let imm = usize::from(op == 0x3a);
            return fits(
                i + 1 + n + imm,
                Plan::Xol {
                    rip_disp: r.map(|r| i + 1 + r),
                },
            );
        }
        0x80..=0x8f if opsize16 => return Err(Refusal::Unsupported),
        0x80..=0x8f => {
            let s = b.get(i..i + 4).ok_or(Refusal::Short)?;
            let r = i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as i64;
            return fits(i + 4, Plan::Jcc(op & 0xf, r));
        }
        // `endbr64`/`endbr32` (`f3 0f 1e fa/fb`).
        0x1e if rep && matches!(b.get(i), Some(0xfa | 0xfb)) => return fits(i + 1, Plan::Skip),
        _ => {}
    }
    if let Some(r) = two_byte_refused(op) {
        return Err(r);
    }
    let mut len = i;
    let mut rip = None;
    if !two_byte_no_modrm(op) {
        let (n, r) = modrm_len(b.get(i..).ok_or(Refusal::Short)?)?;
        rip = r.map(|r| i + r);
        len += n;
    }
    if two_byte_imm8(op) {
        len += 1;
    }
    // `nopl` (`0f 1f /0`) does nothing, with or without a memory operand.
    let plan = if op == 0x1f && rex & 0x8 == 0 && b.get(i).is_some_and(|m| (m >> 3) & 7 == 0) {
        Plan::Skip
    } else {
        Plan::Xol { rip_disp: rip }
    };
    fits(len, plan)
}

/// A VEX (`c4`/`c5`) or EVEX (`62`) instruction whose escape is at `b[at]`.
fn vex(b: &[u8], at: usize, had_rex: bool) -> Result<Insn, Refusal> {
    // A REX (or a `66`/`f2`/`f3`, which the escape encodes itself) before a
    // VEX is `#UD`.
    if had_rex || b[..at].iter().any(|&p| matches!(p, 0x66 | 0xf2 | 0xf3)) {
        return Err(Refusal::Invalid);
    }
    let (map, op_at) = match b[at] {
        0xc5 => (1, at + 2),
        0xc4 => (*b.get(at + 1).ok_or(Refusal::Short)? & 0x1f, at + 3),
        _ => (*b.get(at + 1).ok_or(Refusal::Short)? & 0x07, at + 4),
    };
    let op = *b.get(op_at).ok_or(Refusal::Short)?;
    let i = op_at + 1;
    // `vzeroupper`/`vzeroall` is the one VEX instruction with no ModRM.
    if map == 1 && op == 0x77 {
        return if i <= b.len() {
            Ok(Insn {
                len: i,
                plan: Plan::Xol { rip_disp: None },
            })
        } else {
            Err(Refusal::Short)
        };
    }
    if !matches!(map, 1..=3 | 5 | 6) {
        return Err(Refusal::Invalid);
    }
    let (n, r) = modrm_len(b.get(i..).ok_or(Refusal::Short)?)?;
    let imm = usize::from(map == 3 || (map == 1 && two_byte_imm8(op)));
    let len = i + n + imm;
    if len > b.len() {
        return Err(Refusal::Short);
    }
    Ok(Insn {
        len,
        plan: Plan::Xol {
            rip_disp: r.map(|r| i + r),
        },
    })
}

/// Whether `jcc` condition `cc` holds for `rflags`.
pub fn condition(cc: u8, rflags: u64) -> bool {
    let f = |bit: u32| rflags & (1 << bit) != 0;
    let (cf, pf, zf, sf, of) = (f(0), f(2), f(6), f(7), f(11));
    let holds = match cc >> 1 {
        0 => of,
        1 => cf,
        2 => zf,
        3 => cf || zf,
        4 => sf,
        5 => pf,
        6 => sf != of,
        _ => zf || sf != of,
    };
    holds != (cc & 1 != 0)
}

/// Size of one out-of-line slot: the copy (at most 15 bytes), then
/// `jmp *0(%rip)` and the 8-byte address it jumps to.
pub const SLOT: usize = 32;

/// The bytes of the slot at `slot` for the instruction `insn` (`bytes`) at
/// `addr`: the copy, its RIP-relative displacement moved by the distance
/// between the two, then the jump back to `addr + len`. `None` when the
/// moved displacement does not fit in 32 bits.
pub fn slot_bytes(bytes: &[u8], insn: Insn, addr: usize, slot: usize) -> Option<[u8; SLOT]> {
    let mut out = [0xccu8; SLOT];
    let len = insn.len;
    out[..len].copy_from_slice(&bytes[..len]);
    if let Plan::Xol { rip_disp: Some(at) } = insn.plan {
        let old = i32::from_le_bytes(out[at..at + 4].try_into().ok()?) as i64;
        let moved = old + addr as i64 - slot as i64;
        let new = i32::try_from(moved).ok()?;
        out[at..at + 4].copy_from_slice(&new.to_le_bytes());
    }
    out[len..len + 6].copy_from_slice(&[0xff, 0x25, 0, 0, 0, 0]);
    out[len + 6..len + 14].copy_from_slice(&((addr + len) as u64).to_le_bytes());
    Some(out)
}
