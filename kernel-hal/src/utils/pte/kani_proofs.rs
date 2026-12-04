//! What a page-table entry has to do, proved for every input on all three
//! formats.
//!
//! [`super::tests`] checks the walker's contract on a handful of frames and
//! the eight permission sets a test author thought of. Here Kani checks it
//! for **every** frame the format can address, **every** combination of the
//! nine [`MMUFlags`] bits, huge or not, and **every** 64-bit word an earlier
//! occupant of the entry may have left behind -- the case `split_huge_page`
//! and a recycled table frame both reach, and no unit test can enumerate.
//!
//! A failure here is a counterexample: concrete bits for which a mapping
//! points at the wrong frame or grants a permission nobody asked for.

use super::aarch64::AARCH64PTE;
use super::riscv64::Rv64PTE;
use super::x86_64::{self, X86PTE};
use crate::utils::page_table::GenericPTE;
use crate::MMUFlags;

const PAGE_MASK: usize = 0xfff;
const HUGE_MASK: usize = 0x1f_ffff;

/// The four bits that decide what a process may do with a page.
fn access() -> MMUFlags {
    MMUFlags::READ | MMUFlags::WRITE | MMUFlags::EXECUTE | MMUFlags::USER
}

/// Any page-aligned frame below `1 << phys_bits`.
fn any_frame(phys_bits: u32) -> usize {
    let f: usize = kani::any();
    kani::assume(f & PAGE_MASK == 0);
    kani::assume(f >> phys_bits == 0);
    f
}

/// Any value of the nine flag bits, the cache policy included.
fn any_flags() -> MMUFlags {
    MMUFlags::from_bits_truncate(kani::any())
}

/// A leaf built the way `PageTableImpl::map` builds one, over whatever word
/// `start` holds.
fn leaf<P: GenericPTE>(mut e: P, paddr: usize, flags: MMUFlags, huge: bool) -> P {
    e.set_addr(paddr);
    e.set_flags(flags, huge);
    e
}

/// A cleared entry is nothing at all, and an intermediate entry is a present
/// non-leaf that names its table.
fn empty_and_table<P: GenericPTE>(raw: fn(u64) -> P, phys_bits: u32) {
    let mut e = raw(kani::any());
    e.clear();
    assert!(e.is_unused());
    assert!(!e.is_present());
    assert!(!e.is_leaf());
    assert!(e.flags().is_empty());
    assert_eq!(e.addr(), 0);

    let table = any_frame(phys_bits);
    let mut e = raw(kani::any());
    e.set_table(table);
    assert!(!e.is_unused());
    assert!(e.is_present());
    assert!(!e.is_leaf());
    assert_eq!(e.addr(), table);
}

/// Every word an entry can hold reads back as a page-aligned frame inside
/// the format's physical address space: no bit pattern -- rboot's tables,
/// a torn write, a recycled frame -- makes the walker follow an unaligned or
/// out-of-range address.
fn addr_always_in_range<P: GenericPTE>(raw: fn(u64) -> P, phys_bits: u32) {
    let a = raw(kani::any()).addr();
    assert_eq!(a & PAGE_MASK, 0);
    assert_eq!(a >> phys_bits, 0);
}

/// A leaf written over ANY earlier word maps exactly the frame it was given,
/// never grants an access bit it was not asked for, grants exactly the bits
/// asked for whenever the page is readable, is absent when no access was
/// asked for, and reads back the same as one written over a cleared word.
fn leaf_contract<P: GenericPTE>(raw: fn(u64) -> P, phys_bits: u32) {
    let frame = any_frame(phys_bits);
    let asked = any_flags();
    let huge: bool = kani::any();
    // The walker only builds a huge leaf on a 2 MiB-aligned frame.
    kani::assume(!huge || frame & HUGE_MASK == 0);
    let old: u64 = kani::any();

    let e = leaf(raw(old), frame, asked, huge);
    let clean = leaf(raw(0), frame, asked, huge);

    // What the walker reads back as the frame: a huge leaf's address aligned
    // down to its size (x86 keeps the PAT bit at bit 12 of a huge leaf).
    let mapped = if huge {
        e.addr() & !HUGE_MASK
    } else {
        e.addr()
    };
    assert_eq!(mapped, frame, "the leaf maps another frame");
    let got = e.flags() & access();
    // None of the three formats can say "write but not read" or (bar
    // AArch64 user pages) "execute but not read", so asking for W or X may
    // add R. Nothing else may ever be added: not W, not X, not USER.
    let implied = if asked.intersects(MMUFlags::WRITE | MMUFlags::EXECUTE) {
        MMUFlags::READ
    } else {
        MMUFlags::empty()
    };
    assert!(
        ((asked & access()) | implied).contains(got),
        "the leaf grants a permission that was not asked for"
    );
    if asked.contains(MMUFlags::READ) {
        assert_eq!(got, asked & access(), "the leaf lost a permission");
    }
    if !asked.intersects(MMUFlags::RXW) {
        assert!(!e.is_present(), "a no-access leaf is present");
    } else {
        // Checked on its own, not only against `clean` below: an encoder
        // that dropped VALID or PS would make both equally unusable.
        assert!(e.is_present(), "an accessible leaf is not present");
        if huge {
            assert!(e.is_leaf(), "an accessible huge leaf is not a leaf");
        }
    }
    // Nothing of the earlier occupant survives into what the walker reads,
    // except the SPECIAL mark, which `set_flags` carries on purpose.
    assert_eq!(
        e.flags() - MMUFlags::SPECIAL,
        clean.flags() - MMUFlags::SPECIAL,
        "an earlier occupant's bits leak into the new leaf"
    );
    assert_eq!(e.is_present(), clean.is_present());
    assert_eq!(e.is_leaf(), clean.is_leaf());
}

/// `set_addr` repoints a live entry without touching what it allows, and
/// `set_flags` rewrites what it allows without moving it: `update(vaddr,
/// Some(paddr), None)` and `protect` rely on one each.
fn repoint_and_protect<P: GenericPTE>(raw: fn(u64) -> P, phys_bits: u32) {
    let mut e = raw(kani::any());
    let before = e.flags();
    let special = e.is_special();
    let present = e.is_present();
    let to = any_frame(phys_bits);
    e.set_addr(to);
    assert_eq!(e.addr(), to);
    assert_eq!(e.flags(), before, "set_addr changed the permissions");
    assert_eq!(e.is_special(), special, "set_addr lost the SPECIAL mark");
    assert_eq!(e.is_present(), present, "set_addr changed presence");

    let mut e = raw(kani::any());
    let at = e.addr();
    let special = e.is_special();
    let huge: bool = kani::any();
    e.set_flags(any_flags(), huge);
    // A huge leaf's frame as the walker reads it: aligned down to 2 MiB.
    let frame = |a: usize| if huge { a & !HUGE_MASK } else { a };
    assert_eq!(frame(e.addr()), frame(at), "set_flags moved the frame");
    assert_eq!(e.is_special(), special, "set_flags lost the SPECIAL mark");
}

/// Physical address bits each format can name: x86-64 masks 12..52, AArch64
/// is configured for 40 (`PA_1TB_BITS`), RISC-V's PPN reaches bit 56.
const X86_BITS: u32 = 52;
const ARM_BITS: u32 = 40;
const RV_BITS: u32 = 56;

macro_rules! proofs {
    ($arch:ident, $ty:ty, $bits:expr, $setup:expr) => {
        mod $arch {
            use super::*;

            #[kani::proof]
            fn empty_and_table_entries() {
                $setup;
                empty_and_table::<$ty>(<$ty>::from_raw, $bits);
            }

            #[kani::proof]
            fn address_always_aligned_and_in_range() {
                $setup;
                addr_always_in_range::<$ty>(<$ty>::from_raw, $bits);
            }

            #[kani::proof]
            #[kani::unwind(3)]
            fn leaf_maps_its_frame_with_the_asked_permissions() {
                $setup;
                leaf_contract::<$ty>(<$ty>::from_raw, $bits);
            }

            #[kani::proof]
            #[kani::unwind(3)]
            fn set_addr_and_set_flags_touch_only_their_half() {
                $setup;
                repoint_and_protect::<$ty>(<$ty>::from_raw, $bits);
            }
        }
    };
}

// x86-64's `set_flags` reads whether PAT entry 7 is write-combining: prove
// both ways.
proofs!(x86, X86PTE, X86_BITS, x86_64::set_pat_wc_ready(kani::any()));
proofs!(arm, AARCH64PTE, ARM_BITS, ());
proofs!(rv, Rv64PTE, RV_BITS, ());
