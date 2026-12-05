//! The trusted edge of the Verus-proved walk, proved with Kani.
//!
//! `verified/page-walk` proves the walk (`map`, `unmap`, `update`, making the
//! tables on the way) against the contracts of its `Tables` trait, and takes
//! those contracts on trust. [`Walk`] keeps them for the kernel, in a line or
//! two each over [`GenericPTE`]; here Kani checks each promise about an entry
//! for every 64-bit word it can hold, on all three formats:
//!
//! - an unused entry is neither a leaf nor present (`unused_is_empty`);
//! - `link`'s entry is a present table entry that names exactly its table;
//! - `make` over an unused entry, and `remake` over a leaf, give above level
//!   0 something the walk never goes down through: a leaf, or an entry that
//!   is not present (a `PROT_NONE` huge page is not a leaf everywhere);
//! - `cleared` is unused.
//!
//! `read`, `write` and `alloc` are the frames themselves and the frame
//! allocator (`frame_bitmap_kani.rs`, `pcp_kani.rs`).

use super::page_table::{EntryArgs, GenericPTE, Walk};
use super::pte::aarch64::AARCH64PTE;
use super::pte::riscv64::Rv64PTE;
use super::pte::x86_64::{self, X86PTE};
use crate::{MMUFlags, PhysAddr};
use page_walk::Tables;

type W<P> = Walk<P, fn() -> Option<PhysAddr>>;

/// Any page-aligned frame below `1 << bits`.
fn any_frame(bits: u32) -> usize {
    let f: usize = kani::any();
    kani::assume(f & 0xfff == 0 && f >> bits == 0);
    f
}

fn any_args(bits: u32) -> EntryArgs {
    EntryArgs {
        paddr: if kani::any() {
            Some(any_frame(bits))
        } else {
            None
        },
        flags: if kani::any() {
            Some(MMUFlags::from_bits_truncate(kani::any()))
        } else {
            None
        },
    }
}

fn not_table<P: GenericPTE>(e: &P) -> bool {
    e.is_leaf() || !e.is_present()
}

fn unused_is_empty<P: GenericPTE>(raw: fn(u64) -> P) {
    let e = raw(kani::any());
    if <W<P> as Tables>::is_unused(&e) {
        assert!(
            !e.is_leaf() && !e.is_present(),
            "an unused entry walks somewhere"
        );
    }
}

fn link_names_its_table<P: GenericPTE>(raw: fn(u64) -> P, bits: u32) {
    let c = any_frame(bits);
    let mut e = raw(kani::any());
    e.set_table(c);
    assert!(!e.is_leaf() && e.is_present() && e.addr() == c);
}

fn make_is_never_a_table<P: GenericPTE>(raw: fn(u64) -> P, bits: u32) {
    let old = raw(kani::any());
    kani::assume(old.is_unused());
    let level: usize = kani::any();
    kani::assume(level >= 1 && level <= 2);
    let e = W::<P>::reading().make(&old, &any_args(bits), level);
    assert!(not_table(&e), "map made a table entry");
}

fn remake_is_never_a_table<P: GenericPTE>(raw: fn(u64) -> P, bits: u32) {
    let old = raw(kani::any());
    kani::assume(old.is_leaf());
    let level: usize = kani::any();
    kani::assume(level >= 1 && level <= 2);
    let e = W::<P>::reading().remake(&old, &any_args(bits), level);
    assert!(not_table(&e), "update made a table entry");
}

fn cleared_is_unused<P: GenericPTE>(raw: fn(u64) -> P) {
    let e = raw(kani::any());
    assert!(<W<P> as Tables>::cleared(&e).is_unused());
}

macro_rules! proofs {
    ($arch:ident, $ty:ty, $bits:expr, $setup:expr) => {
        mod $arch {
            use super::*;

            #[kani::proof]
            fn unused_entries_are_empty() {
                $setup;
                unused_is_empty::<$ty>(<$ty>::from_raw);
            }

            #[kani::proof]
            fn a_linked_entry_names_its_table() {
                $setup;
                link_names_its_table::<$ty>(<$ty>::from_raw, $bits);
            }

            #[kani::proof]
            #[kani::unwind(3)]
            fn map_never_makes_a_table_entry() {
                $setup;
                make_is_never_a_table::<$ty>(<$ty>::from_raw, $bits);
            }

            #[kani::proof]
            #[kani::unwind(3)]
            fn update_never_makes_a_table_entry() {
                $setup;
                remake_is_never_a_table::<$ty>(<$ty>::from_raw, $bits);
            }

            #[kani::proof]
            fn a_cleared_entry_is_unused() {
                $setup;
                cleared_is_unused::<$ty>(<$ty>::from_raw);
            }
        }
    };
}

// As in `pte/kani_proofs.rs`: x86-64's `set_flags` reads whether PAT entry 7
// is write-combining, so both ways; the physical bits each format names.
proofs!(x86, X86PTE, 52, x86_64::set_pat_wc_ready(kani::any()));
proofs!(arm, AARCH64PTE, 40, ());
proofs!(rv, Rv64PTE, 56, ());
