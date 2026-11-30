//! `mprotect` validates its protection word and `mmap` does not. Both
//! used to truncate, so `mprotect` accepted a protection this kernel
//! cannot give and told the caller it had it.

use super::*;

#[test]
fn the_three_ordinary_protections_come_through() {
    assert_eq!(mprotect_prot(0), Ok(MmapProt::empty()));
    assert_eq!(mprotect_prot(1), Ok(MmapProt::READ));
    assert_eq!(
        mprotect_prot(7),
        Ok(MmapProt::READ | MmapProt::WRITE | MmapProt::EXEC)
    );
}

/// A bit `arch_validate_prot` does not know is `EINVAL`. Truncating
/// turned `PROT_READ | 0x40` into a read-only mapping.
#[test]
fn a_protection_bit_that_does_not_exist_is_refused() {
    for stray in [0x10usize, 0x40, 1 << 30, 1 << 62] {
        assert_eq!(mprotect_prot(stray), Err(LxError::EINVAL), "{:#x}", stray);
        assert_eq!(
            mprotect_prot(stray | 1),
            Err(LxError::EINVAL),
            "{:#x} with PROT_READ",
            stray
        );
    }
}

/// `PROT_SEM` is accepted and does nothing here; the growth bits are
/// accepted one at a time and refused together, which is the check Linux
/// runs before it masks them off.
#[test]
fn the_flags_linux_accepts_but_does_not_act_on_are_accepted() {
    assert_eq!(mprotect_prot(PROT_SEM | 1), Ok(MmapProt::READ));
    assert_eq!(mprotect_prot(PROT_GROWSDOWN | 1), Ok(MmapProt::READ));
    assert_eq!(mprotect_prot(PROT_GROWSUP | 1), Ok(MmapProt::READ));
    assert_eq!(
        mprotect_prot(PROT_GROWSDOWN | PROT_GROWSUP | 1),
        Err(LxError::EINVAL)
    );
}
