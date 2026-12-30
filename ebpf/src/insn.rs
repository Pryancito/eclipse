//! The instruction set: `struct bpf_insn` and the opcode fields.

/// One `struct bpf_insn`: 8 bytes, `code`, the two register nibbles, a
/// signed 16-bit offset and a signed 32-bit immediate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Insn {
    pub code: u8,
    pub dst: u8,
    pub src: u8,
    pub off: i16,
    pub imm: i32,
}

impl Insn {
    /// The size of one instruction in user memory.
    pub const SIZE: usize = 8;

    /// Decode one instruction from its 8 bytes (little or big endian as the
    /// machine is: the register nibbles follow the bitfield layout of
    /// `struct bpf_insn`, `dst_reg:4` then `src_reg:4`).
    pub fn from_bytes(b: &[u8; 8]) -> Insn {
        #[cfg(target_endian = "little")]
        let (dst, src) = (b[1] & 0xf, b[1] >> 4);
        #[cfg(target_endian = "big")]
        let (dst, src) = (b[1] >> 4, b[1] & 0xf);
        Insn {
            code: b[0],
            dst,
            src,
            off: i16::from_ne_bytes([b[2], b[3]]),
            imm: i32::from_ne_bytes([b[4], b[5], b[6], b[7]]),
        }
    }

    /// The 8 bytes of this instruction, as [`Insn::from_bytes`] reads them.
    pub fn to_bytes(&self) -> [u8; 8] {
        #[cfg(target_endian = "little")]
        let regs = (self.dst & 0xf) | (self.src << 4);
        #[cfg(target_endian = "big")]
        let regs = (self.dst << 4) | (self.src & 0xf);
        let off = self.off.to_ne_bytes();
        let imm = self.imm.to_ne_bytes();
        [
            self.code, regs, off[0], off[1], imm[0], imm[1], imm[2], imm[3],
        ]
    }

    pub fn class(&self) -> u8 {
        self.code & 0x07
    }
    /// `BPF_OP` of an ALU or jump instruction.
    pub fn op(&self) -> u8 {
        self.code & 0xf0
    }
    /// `BPF_SRC`: [`X`] (register) or [`K`] (immediate).
    pub fn src_x(&self) -> bool {
        self.code & 0x08 != 0
    }
    /// `BPF_MODE` of a load or store.
    pub fn mode(&self) -> u8 {
        self.code & 0xe0
    }
    /// `BPF_SIZE` of a load or store, in bytes.
    pub fn size_bytes(&self) -> usize {
        match self.code & 0x18 {
            W => 4,
            H => 2,
            B => 1,
            _ => 8,
        }
    }
    /// `BPF_LD | BPF_IMM | BPF_DW`: the first half of a 64-bit immediate.
    pub fn is_ld_imm64(&self) -> bool {
        self.code == LD | IMM | DW
    }
}

// Classes.
pub const LD: u8 = 0x00;
pub const LDX: u8 = 0x01;
pub const ST: u8 = 0x02;
pub const STX: u8 = 0x03;
pub const ALU: u8 = 0x04;
pub const JMP: u8 = 0x05;
pub const JMP32: u8 = 0x06;
pub const ALU64: u8 = 0x07;

// Sizes.
pub const W: u8 = 0x00;
pub const H: u8 = 0x08;
pub const B: u8 = 0x10;
pub const DW: u8 = 0x18;

// Modes.
pub const IMM: u8 = 0x00;
pub const ABS: u8 = 0x20;
pub const IND: u8 = 0x40;
pub const MEM: u8 = 0x60;
pub const MEMSX: u8 = 0x80;
pub const ATOMIC: u8 = 0xc0;

// Sources.
pub const K: u8 = 0x00;
pub const X: u8 = 0x08;

// ALU operations.
pub const ADD: u8 = 0x00;
pub const SUB: u8 = 0x10;
pub const MUL: u8 = 0x20;
pub const DIV: u8 = 0x30;
pub const OR: u8 = 0x40;
pub const AND: u8 = 0x50;
pub const LSH: u8 = 0x60;
pub const RSH: u8 = 0x70;
pub const NEG: u8 = 0x80;
pub const MOD: u8 = 0x90;
pub const XOR: u8 = 0xa0;
pub const MOV: u8 = 0xb0;
pub const ARSH: u8 = 0xc0;
pub const END: u8 = 0xd0;

// Jump operations.
pub const JA: u8 = 0x00;
pub const JEQ: u8 = 0x10;
pub const JGT: u8 = 0x20;
pub const JGE: u8 = 0x30;
pub const JSET: u8 = 0x40;
pub const JNE: u8 = 0x50;
pub const JSGT: u8 = 0x60;
pub const JSGE: u8 = 0x70;
pub const CALL: u8 = 0x80;
pub const EXIT: u8 = 0x90;
pub const JLT: u8 = 0xa0;
pub const JLE: u8 = 0xb0;
pub const JSLT: u8 = 0xc0;
pub const JSLE: u8 = 0xd0;

// Atomic operations (the `imm` of `BPF_STX | BPF_ATOMIC`).
pub const FETCH: i32 = 0x01;
pub const XCHG: i32 = 0xe0 | FETCH;
pub const CMPXCHG: i32 = 0xf0 | FETCH;

/// `src_reg` of `BPF_LD | BPF_IMM | BPF_DW`: the immediate is a map fd.
pub const PSEUDO_MAP_FD: u8 = 1;
/// ... a map fd, and the second half's `imm` an offset into its value.
pub const PSEUDO_MAP_VALUE: u8 = 2;
/// `src_reg` of `BPF_CALL`: a bpf-to-bpf call (refused here).
pub const PSEUDO_CALL: u8 = 1;

/// r10, the read-only frame pointer.
pub const FP: u8 = 10;
/// The registers: r0 to r10.
pub const NREGS: usize = 11;
/// The bytes of stack a program has below r10 (`MAX_BPF_STACK`).
pub const STACK_SIZE: usize = 512;

/// Decode a program from its bytes. `None` when `bytes` is not a whole
/// number of instructions.
pub fn decode(bytes: &[u8]) -> Option<alloc::vec::Vec<Insn>> {
    if !bytes.len().is_multiple_of(Insn::SIZE) {
        return None;
    }
    let mut out = alloc::vec::Vec::new();
    out.try_reserve_exact(bytes.len() / Insn::SIZE).ok()?;
    for b in bytes.as_chunks::<{ Insn::SIZE }>().0 {
        out.push(Insn::from_bytes(b));
    }
    Some(out)
}

/// Short mnemonics for the verifier log.
pub fn describe(insn: &Insn) -> alloc::string::String {
    use alloc::format;
    let c = insn.class();
    let src = if insn.src_x() {
        format!("r{}", insn.src)
    } else {
        format!("{}", insn.imm)
    };
    match c {
        ALU | ALU64 => {
            let w = if c == ALU64 { "r" } else { "w" };
            let name = match insn.op() {
                ADD => "+=",
                SUB => "-=",
                MUL => "*=",
                DIV => "/=",
                OR => "|=",
                AND => "&=",
                LSH => "<<=",
                RSH => ">>=",
                NEG => return format!("{w}{} = -{w}{}", insn.dst, insn.dst),
                MOD => "%=",
                XOR => "^=",
                MOV => "=",
                ARSH => "s>>=",
                END => return format!("{w}{} = bswap{} {w}{}", insn.dst, insn.imm, insn.dst),
                _ => "?=",
            };
            format!("{w}{} {name} {src}", insn.dst)
        }
        JMP | JMP32 => match insn.op() {
            CALL => format!("call {}", insn.imm),
            EXIT => "exit".into(),
            JA => format!("goto {:+}", insn.off),
            op => {
                let name = match op {
                    JEQ => "==",
                    JGT => ">",
                    JGE => ">=",
                    JSET => "&",
                    JNE => "!=",
                    JSGT => "s>",
                    JSGE => "s>=",
                    JLT => "<",
                    JLE => "<=",
                    JSLT => "s<",
                    JSLE => "s<=",
                    _ => "?",
                };
                let w = if c == JMP { "r" } else { "w" };
                format!("if {w}{} {name} {src} goto {:+}", insn.dst, insn.off)
            }
        },
        LDX => format!(
            "r{} = *(u{} *)(r{} {:+})",
            insn.dst,
            insn.size_bytes() * 8,
            insn.src,
            insn.off
        ),
        ST => format!(
            "*(u{} *)(r{} {:+}) = {}",
            insn.size_bytes() * 8,
            insn.dst,
            insn.off,
            insn.imm
        ),
        STX => format!(
            "*(u{} *)(r{} {:+}) = r{}",
            insn.size_bytes() * 8,
            insn.dst,
            insn.off,
            insn.src
        ),
        _ => format!(
            "(code {:#04x}) r{} r{} {} {}",
            insn.code, insn.dst, insn.src, insn.off, insn.imm
        ),
    }
}
