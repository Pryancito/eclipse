//! RISC-V instruction lengths, for the trap paths that step over one.
//!
//! Only riscv builds execute this, but it is plain arithmetic on the encoding,
//! so every build compiles it and the host tests it.

/// Length in bytes of the RISC-V instruction whose first (lowest-addressed)
/// halfword is `low`.
///
/// The base-ISA length encoding: low two bits `0b11` is a 32-bit (or longer)
/// instruction, anything else is a 16-bit compressed one. The kernel neither
/// emits nor steps over the reserved 48/64-bit encodings, so a `0b11` halfword
/// is taken as 4 bytes.
pub const fn insn_len(low: u16) -> usize {
    if low & 0b11 == 0b11 {
        4
    } else {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::insn_len;

    /// `ebreak`, 0x0010_0073: its low halfword.
    const EBREAK_LOW: u16 = 0x0073;
    /// `c.ebreak`.
    const C_EBREAK: u16 = 0x9002;

    #[test]
    fn a_full_ebreak_is_four_bytes_and_a_compressed_one_two() {
        assert_eq!(insn_len(EBREAK_LOW), 4);
        assert_eq!(insn_len(C_EBREAK), 2);
    }

    #[test]
    fn the_length_is_the_low_two_bits_and_nothing_else() {
        for q in 0..3u16 {
            assert_eq!(insn_len(0xfffc | q), 2);
            assert_eq!(insn_len(q), 2);
        }
        assert_eq!(insn_len(0x0003), 4);
        assert_eq!(insn_len(0xffff), 4);
    }
}
