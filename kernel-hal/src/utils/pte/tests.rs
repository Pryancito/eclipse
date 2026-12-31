//! What a page-table entry has to do, measured on all three formats.
//!
//! [`super::super::page_table`] never sees a bit. It asks a [`GenericPTE`]
//! six questions and gives it four orders, and every answer that is wrong by
//! one bit is a page mapped somewhere else, a permission granted that was not
//! asked for, or a mapping the walker cannot find again. None of that shows
//! up on the architecture you happen to boot.
//!
//! So the same contract runs against all three here, and then each format is
//! checked bit by bit against its own manual.

use super::aarch64::AARCH64PTE;
use super::riscv64::Rv64PTE;
use super::x86_64::{self, X86PTE};
use crate::sync::Mutex;
use crate::utils::page_table::GenericPTE;
use crate::MMUFlags;

/// `pat_wc_ready` is a process-wide flag, and a test that drives both sides
/// of the branch it guards has to have it to itself: the suite runs with
/// `--test-threads=1` today, which would hide a second test taking it.
pub(crate) static PAT_WC: Mutex<()> = Mutex::new(());

const FRAME: usize = 0x0012_3456_7000;
const OTHER_FRAME: usize = 0x0007_6543_2000;
/// A 2 MiB-aligned frame, the only kind the walker puts under a huge leaf
/// (`map_cont` checks): on x86 bit 12 of a huge leaf is PAT, not address.
const HUGE_FRAME: usize = 0x0012_3440_0000;
/// The last frame of the smallest physical address space of the three:
/// AArch64 is configured for 40 bits (`PA_1TB_BITS`), x86-64 masks 12..52 and
/// RISC-V's PPN reaches bit 56. A mask one bit short is a frame silently
/// mapped somewhere else, and only at addresses nobody tests with.
const HIGH_FRAME: usize = 0x00ff_ffff_f000;

fn rw() -> MMUFlags {
    MMUFlags::READ | MMUFlags::WRITE
}

/// A leaf entry mapping `paddr` with `flags`, built the way
/// `PageTableImpl::map` builds one.
fn a_leaf<P: GenericPTE>(mut entry: P, paddr: usize, flags: MMUFlags, huge: bool) -> P {
    entry.clear();
    entry.set_addr(paddr);
    entry.set_flags(flags, huge);
    entry
}

// ── the contract the walker depends on ─────────────────────────────────────

/// Everything `page_table.rs` assumes, for one format. Called once per
/// architecture below so a failure names the architecture.
fn the_contract<P: GenericPTE>(zeroed: fn() -> P, arch: &str) {
    // A cleared entry is nothing at all: not in use, not present, no
    // permissions, and NOT a leaf. `next_table_mut` refuses to walk through a
    // leaf, so an entry that calls itself one when it is empty turns an
    // ordinary "nothing mapped here" into "something is already mapped here".
    let mut e = zeroed();
    assert!(e.is_unused(), "{}: a cleared entry is in use", arch);
    assert!(!e.is_present(), "{}: a cleared entry is present", arch);
    assert!(
        !e.is_leaf(),
        "{}: a cleared entry calls itself a leaf",
        arch
    );
    assert!(
        e.flags().is_empty(),
        "{}: a cleared entry grants access",
        arch
    );
    assert_eq!(e.addr(), 0, "{}: a cleared entry names a frame", arch);

    // A pointer to the next table: in use, present, and not a leaf -- the
    // walker descends through exactly this.
    e.set_table(FRAME);
    assert!(!e.is_unused(), "{}: a table entry looks empty", arch);
    assert!(e.is_present(), "{}: a table entry is not present", arch);
    assert!(!e.is_leaf(), "{}: a table entry looks like a leaf", arch);
    assert_eq!(e.addr(), FRAME, "{}: a table entry lost its address", arch);

    // A 4 KiB leaf.
    let e = a_leaf(zeroed(), FRAME, rw() | MMUFlags::USER, false);
    assert_eq!(e.addr(), FRAME, "{}: a leaf lost its frame", arch);
    assert!(e.is_present(), "{}: a leaf is not present", arch);
    assert!(!e.is_unused(), "{}: a leaf looks empty", arch);
    assert_eq!(
        e.flags(),
        rw() | MMUFlags::USER,
        "{}: a leaf's permissions did not survive",
        arch
    );

    // `set_addr` REPOINTS an entry; it does not rewrite it. `update(vaddr,
    // Some(paddr), None)` -- repointing a live mapping without touching its
    // permissions -- passes no flags afterwards, so anything `set_addr`
    // drops is gone.
    let mut e = a_leaf(zeroed(), FRAME, rw() | MMUFlags::USER, false);
    e.set_addr(OTHER_FRAME);
    assert_eq!(e.addr(), OTHER_FRAME, "{}: set_addr did not take", arch);
    assert!(e.is_present(), "{}: set_addr dropped the present bit", arch);
    assert_eq!(
        e.flags(),
        rw() | MMUFlags::USER,
        "{}: set_addr dropped the permissions",
        arch
    );

    // And `set_flags` rewrites the permissions without moving the frame,
    // which is what write-protecting a page for copy-on-write does.
    e.set_flags(MMUFlags::READ | MMUFlags::USER, false);
    assert_eq!(e.addr(), OTHER_FRAME, "{}: set_flags moved the frame", arch);
    assert_eq!(
        e.flags(),
        MMUFlags::READ | MMUFlags::USER,
        "{}: set_flags did not take",
        arch
    );

    // `set_flags` REWRITES the non-address bits; it does not add to them.
    // `split_huge_page` fills each of a new table's 512 entries with
    // `set_addr` and `set_flags` alone, so whatever the previous occupant of
    // that word left behind has to be gone by the second call. Uncached,
    // executable and user, then plain cached read-only kernel memory:
    // nothing of the first survives.
    let mut e = a_leaf(
        zeroed(),
        FRAME,
        MMUFlags::READ | MMUFlags::EXECUTE | MMUFlags::USER | MMUFlags::CACHE_1,
        false,
    );
    e.set_flags(MMUFlags::READ, false);
    assert_eq!(
        e.flags(),
        MMUFlags::READ,
        "{}: set_flags added to what was already there",
        arch
    );
    assert_eq!(e.addr(), FRAME, "{}: set_flags moved the frame", arch);

    // `is_leaf` is the walker's only way to tell a mapping from a pointer to
    // the next table, and it asks at the P3 and P2 levels, where a mapping is
    // a 1 GiB or 2 MiB block. (What a 4 KiB entry answers is not part of the
    // contract and each architecture differs -- RISC-V calls every leaf a
    // leaf, x86 reads a bit that means PAT at that level -- so nothing asks.)
    assert!(
        a_leaf(zeroed(), FRAME, rw(), true).is_leaf(),
        "{}: a huge leaf does not say so",
        arch
    );

    // A frame near the top of physical memory, where a mask one bit too
    // narrow starts lying. On a machine with less RAM than that nothing ever
    // reaches these addresses, which is exactly why it would go unnoticed.
    let mut e = a_leaf(zeroed(), HIGH_FRAME, rw(), false);
    assert_eq!(
        e.addr(),
        HIGH_FRAME,
        "{}: a high frame did not survive",
        arch
    );
    e.set_addr(FRAME);
    assert_eq!(e.addr(), FRAME, "{}: could not come back down", arch);
    let mut e = zeroed();
    e.set_table(HIGH_FRAME);
    assert_eq!(
        e.addr(),
        HIGH_FRAME,
        "{}: a high table did not survive",
        arch
    );

    // `is_unused` answers about the SLOT, not about the frame it names.
    // Physical frame 0 is a frame like any other -- the first megabyte is
    // where the BIOS data area and the AP trampoline live -- and an entry
    // that decides by its address alone reports a live mapping of it as a
    // free slot, which is what `next_table_mut` allocates over.
    let e = a_leaf(zeroed(), 0, rw(), false);
    assert!(!e.is_unused(), "{}: a mapping of frame 0 looks free", arch);
    assert!(
        e.is_present(),
        "{}: a mapping of frame 0 is not present",
        arch
    );
    assert_eq!(e.addr(), 0, "{}: a mapping of frame 0 moved", arch);
    assert_eq!(
        e.flags(),
        rw(),
        "{}: a mapping of frame 0 lost its flags",
        arch
    );

    // Clearing gets you back to nothing, which is what `unmap` relies on.
    let mut e = a_leaf(zeroed(), FRAME, rw(), true);
    e.clear();
    assert!(e.is_unused() && !e.is_present() && !e.is_leaf(), "{}", arch);
}

/// The eight combinations of read, write, execute and user that a mapping can
/// ask for have to come back out of the entry unchanged. They are the whole
/// of what a process is allowed to do with a page, and a bit read back the
/// wrong way round is how the kernel's read-only text became
/// non-executable and its heap executable on AArch64 once.
fn permissions_round_trip<P: GenericPTE>(zeroed: fn() -> P, arch: &str) {
    let r = MMUFlags::READ;
    let w = MMUFlags::WRITE;
    let x = MMUFlags::EXECUTE;
    let u = MMUFlags::USER;
    for asked in [
        r,
        r | w,
        r | x,
        r | w | x,
        r | u,
        r | w | u,
        r | x | u,
        r | w | x | u,
    ] {
        for huge in [false, true] {
            let frame = if huge { HUGE_FRAME } else { FRAME };
            let e = a_leaf(zeroed(), frame, asked, huge);
            assert_eq!(
                e.flags(),
                asked,
                "{}: {:?} came back as {:?} (huge={})",
                arch,
                asked,
                e.flags(),
                huge
            );
            assert_eq!(e.addr(), frame, "{}: {:?} moved the frame", arch, asked);
            assert!(e.is_present(), "{}: {:?} is not present", arch, asked);
        }
    }
}

/// A `PROT_NONE` mapping is a page the process owns and may not touch. The
/// entry has to be CLAIMED -- `map` over it must be refused -- and NOT
/// present, so the first access faults.
fn no_access_is_claimed_but_absent<P: GenericPTE>(zeroed: fn() -> P, arch: &str) {
    let e = a_leaf(zeroed(), FRAME, MMUFlags::empty(), false);
    assert!(!e.is_present(), "{}: a no-access page is present", arch);
    assert!(
        e.flags().is_empty(),
        "{}: a no-access page grants access",
        arch
    );
    assert!(!e.is_unused(), "{}: a no-access page looks unmapped", arch);

    // And the same for a page the hardware had already marked written before
    // its permissions were taken away, which is the ordinary case for a
    // coroutine stack's guard band: the heap page under it has been written.
    // `set_flags` carries ACCESSED and DIRTY across a flag rewrite, and those
    // two bits are bookkeeping, not permission -- an entry that keeps them
    // must still read as granting nothing, or `guard_band::took_effect`
    // refuses the band as "still readable after clearing its permissions" and
    // the stack falls back to the soft canary.
    let mut e = a_leaf(zeroed(), FRAME, rw(), false);
    e.set_dirty();
    e.set_flags(MMUFlags::empty(), false);
    assert!(
        !e.is_present(),
        "{}: a no-access page that was written is present",
        arch
    );
    assert!(
        e.flags().is_empty(),
        "{}: a no-access page that was written grants {:?}",
        arch,
        e.flags()
    );
    assert!(
        !e.is_unused(),
        "{}: a no-access page that was written looks unmapped",
        arch
    );
}

#[test]
fn every_format_keeps_the_walkers_contract() {
    the_contract(X86PTE::zeroed, "x86_64");
    the_contract(AARCH64PTE::zeroed, "aarch64");
    the_contract(Rv64PTE::zeroed, "riscv64");
}

#[test]
fn every_format_hands_back_the_permissions_it_was_given() {
    permissions_round_trip(X86PTE::zeroed, "x86_64");
    permissions_round_trip(AARCH64PTE::zeroed, "aarch64");
    permissions_round_trip(Rv64PTE::zeroed, "riscv64");
}

#[test]
fn a_no_access_mapping_is_claimed_but_absent() {
    no_access_is_claimed_but_absent(X86PTE::zeroed, "x86_64");
    no_access_is_claimed_but_absent(AARCH64PTE::zeroed, "aarch64");
    no_access_is_claimed_but_absent(Rv64PTE::zeroed, "riscv64");

    // Except one way, and it is worth writing down rather than leaving to be
    // rediscovered: on RISC-V a leaf descriptor is one with R, W or X set,
    // and a no-access page has none, so `is_leaf()` says no. At the 4 KiB
    // level nothing asks. At the P3 or P2 level it means a no-access 2 MiB or
    // 1 GiB mapping reads as a pointer to a table that is not there, and the
    // walker answers `NotMapped` for a range that IS mapped. Linux spends a
    // software bit (`_PAGE_PROT_NONE`, one of the two RSW bits, also spare
    // here) on exactly this.
    let e = a_leaf(Rv64PTE::zeroed(), FRAME, MMUFlags::empty(), true);
    assert!(!e.is_leaf(), "riscv64 grew a no-access block encoding");
    // The other two do carry it.
    assert!(a_leaf(X86PTE::zeroed(), FRAME, MMUFlags::empty(), true).is_leaf());
    assert!(a_leaf(AARCH64PTE::zeroed(), FRAME, MMUFlags::empty(), true).is_leaf());

    // And a no-access BLOCK is absent exactly as the 4 KiB page is. A huge
    // leaf carries a bit the small one does not -- PS on x86, the cleared
    // NON_BLOCK on AArch64 -- and an entry that calls itself present because
    // *some* bit is set is a 2 MiB hole the first access walks straight
    // into instead of faulting.
    for (arch, present) in [
        (
            "x86_64",
            a_leaf(X86PTE::zeroed(), FRAME, MMUFlags::empty(), true).is_present(),
        ),
        (
            "aarch64",
            a_leaf(AARCH64PTE::zeroed(), FRAME, MMUFlags::empty(), true).is_present(),
        ),
        (
            "riscv64",
            a_leaf(Rv64PTE::zeroed(), FRAME, MMUFlags::empty(), true).is_present(),
        ),
    ] {
        assert!(!present, "{}: a no-access block is present", arch);
    }
    // Including the one PROT_NONE actually reaches: `mmap` asks for no
    // access with USER set, and any non-empty flag set used to stamp
    // PRESENT.
    assert!(!a_leaf(X86PTE::zeroed(), FRAME, MMUFlags::USER, true).is_present());
}

/// An executable mapping with no read permission -- PF_X without PF_R, which
/// is what Fuchsia's userboot ships -- is a mapping, not a hole. The guard
/// that turns "no access at all" into an absent entry has to read all three
/// permissions, and a guard that forgot EXECUTE would unmap the only segment
/// of the first process.
#[test]
fn an_execute_only_mapping_is_still_a_mapping() {
    for (arch, e) in [
        (
            "x86_64",
            a_leaf(X86PTE::zeroed(), FRAME, MMUFlags::EXECUTE, false).is_present(),
        ),
        (
            "aarch64",
            a_leaf(AARCH64PTE::zeroed(), FRAME, MMUFlags::EXECUTE, false).is_present(),
        ),
        (
            "riscv64",
            a_leaf(Rv64PTE::zeroed(), FRAME, MMUFlags::EXECUTE, false).is_present(),
        ),
    ] {
        assert!(e, "{}: an execute-only mapping is absent", arch);
    }

    // What comes back differs, and the difference is the hardware's. x86 and
    // AArch64 have no read-disable bit, so an executable leaf is readable
    // whether or not READ was asked for; RISC-V has one and says X alone.
    assert_eq!(
        a_leaf(X86PTE::zeroed(), FRAME, MMUFlags::EXECUTE, false).flags(),
        MMUFlags::READ | MMUFlags::EXECUTE
    );
    assert_eq!(
        a_leaf(AARCH64PTE::zeroed(), FRAME, MMUFlags::EXECUTE, false).flags(),
        MMUFlags::READ | MMUFlags::EXECUTE
    );
    assert_eq!(
        a_leaf(Rv64PTE::zeroed(), FRAME, MMUFlags::EXECUTE, false).flags(),
        MMUFlags::EXECUTE
    );
}

/// The top of each architecture's physical address range. A mask one bit
/// short maps the frame somewhere else and only ever at addresses nobody has
/// the RAM to reach, so it would ship. The shared contract can only use the
/// narrowest of the three (AArch64's 40 bits); these are the other two.
#[test]
fn every_format_reaches_the_top_of_its_own_range() {
    // x86-64 masks bits 12..52.
    const TOP_X86: usize = 0x000f_ffff_ffff_f000;
    let mut e = a_leaf(X86PTE::zeroed(), TOP_X86, rw(), false);
    assert_eq!(e.addr(), TOP_X86, "x86_64: the top frame did not survive");
    assert_eq!(e.flags(), rw(), "x86_64: the top frame ate the flags");
    e.set_table(TOP_X86);
    assert_eq!(e.addr(), TOP_X86, "x86_64: the top table did not survive");

    // RISC-V's PPN is bits 10..54 of the entry and the frame is shifted
    // right by two, so it reaches bit 56 of the physical address.
    const TOP_RV: usize = 0x00ff_ffff_ffff_f000;
    let mut e = a_leaf(Rv64PTE::zeroed(), TOP_RV, rw(), false);
    assert_eq!(e.addr(), TOP_RV, "riscv64: the top frame did not survive");
    assert_eq!(e.flags(), rw(), "riscv64: the top frame ate the flags");
    e.set_table(TOP_RV);
    assert_eq!(e.addr(), TOP_RV, "riscv64: the top table did not survive");
}

// ── x86-64: Intel SDM vol. 3A, tables 4-15 .. 4-20 ─────────────────────────

const X86_PRESENT: u64 = 1 << 0;
const X86_WRITABLE: u64 = 1 << 1;
const X86_USER: u64 = 1 << 2;
const X86_PWT: u64 = 1 << 3;
const X86_PCD: u64 = 1 << 4;
const X86_PS: u64 = 1 << 7;
const X86_NX: u64 = 1 << 63;

#[test]
fn the_x86_entry_is_the_one_the_cpu_walks() {
    // A user page, read-write, no execute.
    let e = a_leaf(X86PTE::zeroed(), FRAME, rw() | MMUFlags::USER, false);
    assert_eq!(
        e.raw(),
        FRAME as u64 | X86_PRESENT | X86_WRITABLE | X86_USER | X86_NX
    );

    // Executable drops NX; kernel drops the user bit.
    let e = a_leaf(
        X86PTE::zeroed(),
        FRAME,
        MMUFlags::READ | MMUFlags::EXECUTE,
        false,
    );
    assert_eq!(e.raw(), FRAME as u64 | X86_PRESENT);

    // A 2 MiB leaf sets PS, which is what tells the walker to stop.
    let e = a_leaf(X86PTE::zeroed(), HUGE_FRAME, MMUFlags::READ, true);
    assert_eq!(e.raw(), HUGE_FRAME as u64 | X86_PRESENT | X86_PS | X86_NX);

    // No access at all is not present, whatever else was asked for: any
    // non-empty flag used to stamp PRESENT, and x86 then treated the page as
    // readable.
    let e = a_leaf(X86PTE::zeroed(), FRAME, MMUFlags::USER, false);
    assert!(!e.is_present());
    assert_eq!(e.raw() & X86_PRESENT, 0);

    // A table pointer is present, writable and user-accessible; the leaf's
    // own bits are what actually gate the access.
    let mut e = X86PTE::zeroed();
    e.set_table(FRAME);
    assert_eq!(
        e.raw(),
        FRAME as u64 | X86_PRESENT | X86_WRITABLE | X86_USER
    );
    assert_eq!(e.raw() & X86_PS, 0);
}

#[test]
fn an_uncached_x86_mapping_carries_the_cache_bits() {
    let _guard = PAT_WC.lock();
    // CACHE_1 alone is Uncached, CACHE_1|CACHE_2 is WriteCombining; both set
    // PCD|PWT, and the PAT bit is what distinguishes them.
    let uncached = a_leaf(
        X86PTE::zeroed(),
        FRAME,
        MMUFlags::READ | MMUFlags::CACHE_1,
        false,
    );
    assert_eq!(uncached.raw() & (X86_PCD | X86_PWT), X86_PCD | X86_PWT);

    // Before `pat::init_this_cpu` has redefined entry 7, PAT index 7 is still
    // uncached, so plain PCD|PWT (index 3, also uncached) is the honest
    // encoding and the PAT bit must not be emitted.
    x86_64::set_pat_wc_ready(false);
    let wc = a_leaf(
        X86PTE::zeroed(),
        FRAME,
        MMUFlags::READ | MMUFlags::CACHE_1 | MMUFlags::CACHE_2,
        false,
    );
    assert_eq!(wc.raw() & (1 << 7), 0, "the PAT bit before entry 7 is WC");

    // Once it is, a 4 KiB page takes the PAT bit at 7 and a huge leaf at 12,
    // because bit 7 in a 2 MiB or 1 GiB leaf is PS.
    x86_64::set_pat_wc_ready(true);
    let wc = MMUFlags::READ | MMUFlags::CACHE_1 | MMUFlags::CACHE_2;
    assert_eq!(
        a_leaf(X86PTE::zeroed(), FRAME, wc, false).raw() & (1 << 7),
        1 << 7
    );
    assert_eq!(
        a_leaf(X86PTE::zeroed(), FRAME, wc, true).raw() & (1 << 12),
        1 << 12
    );
    x86_64::set_pat_wc_ready(false);

    // Two traps that follow from the PAT bit moving, both unreachable today
    // and both worth naming. `addr()` masks bits 12..52, so on a huge leaf it
    // reports the PAT bit as part of the frame -- a write-combining 2 MiB
    // page answers `base + 0x1000`, which `split_huge_page` would carry into
    // every one of its 512 children. And `is_leaf()` reads bit 7, which in a
    // 4 KiB entry is the PAT bit, so a write-combining small page calls
    // itself huge. Neither happens while x86 asks for no huge mapping
    // (`MMUFlags::HUGE_PAGE` is only used by RISC-V) and while `is_leaf()` is
    // only asked at the P3 and P2 levels. Fixing either needs the entry to
    // know which level it sits at, which `GenericPTE` does not carry.
    x86_64::set_pat_wc_ready(true);
    // A 2 MiB-aligned frame, which is the only kind a 2 MiB leaf can hold,
    // and whose bit 12 is therefore clear.
    const HUGE_FRAME: usize = 0x0012_3440_0000;
    let huge_wc = a_leaf(X86PTE::zeroed(), HUGE_FRAME, wc, true);
    assert_eq!(huge_wc.addr(), HUGE_FRAME + 0x1000, "the PAT trap moved");
    let small_wc = a_leaf(X86PTE::zeroed(), FRAME, wc, false);
    assert!(small_wc.is_leaf(), "the PAT trap moved");
    x86_64::set_pat_wc_ready(false);
}

/// The cache policy is the low two bits of `MMUFlags`, and the only thing
/// that reads them as a number is this file: `CachePolicy` names four of
/// them and `zx_vmo_set_cache_policy` lets userspace choose. Every policy
/// has to land on the encoding the CPU reads, and a policy read one bit
/// short silently becomes Cached -- which is a device register in the cache.
#[test]
fn every_cache_policy_lands_on_the_encoding_the_cpu_reads() {
    let _guard = PAT_WC.lock();
    x86_64::set_pat_wc_ready(false);
    let r = MMUFlags::READ;
    for (name, asked, want) in [
        ("Cached", r, 0),
        ("Uncached", r | MMUFlags::CACHE_1, X86_PCD | X86_PWT),
        ("UncachedDevice", r | MMUFlags::CACHE_2, X86_PCD | X86_PWT),
        (
            "WriteCombining",
            r | MMUFlags::CACHE_1 | MMUFlags::CACHE_2,
            X86_PCD | X86_PWT,
        ),
    ] {
        let e = a_leaf(X86PTE::zeroed(), FRAME, asked, false);
        assert_eq!(
            e.raw() & (X86_PCD | X86_PWT),
            want,
            "{} did not reach the entry",
            name
        );
    }

    // And back. PAT index 3 is the only uncached encoding `PTF` can carry --
    // the bit that tells 3 from 7 is not in `PTF` at all, because its
    // position depends on the level -- so an uncached entry reads back as
    // CACHE_1, never as CACHE_2 or as both.
    let uncached = a_leaf(X86PTE::zeroed(), FRAME, r | MMUFlags::CACHE_1, false);
    assert_eq!(uncached.flags(), r | MMUFlags::CACHE_1);
    let wc = a_leaf(
        X86PTE::zeroed(),
        FRAME,
        r | MMUFlags::CACHE_1 | MMUFlags::CACHE_2,
        false,
    );
    assert_eq!(
        wc.flags(),
        r | MMUFlags::CACHE_1,
        "write-combining read back"
    );
    assert_eq!(
        a_leaf(X86PTE::zeroed(), FRAME, r, false).flags(),
        r,
        "a cached page came back with a cache bit"
    );
}

/// `flags()` and `is_present()` are asked about entries this file did not
/// write: `rboot` builds the first page tables and the kernel walks them
/// afterwards. Out of reset the PAT is `[WB, WT, UC-, UC, ...]` (SDM Vol. 3A
/// table 13-11): index 1, PWT alone, is write-through and cached; index 2,
/// PCD alone, is UC- and index 3, PCD *and* PWT, is UC -- both uncached.
/// Reading index 2 as cached would have `split_huge_page`, which rebuilds the
/// children from `flags()`, map an MMIO range write-back.
#[test]
fn an_entry_this_kernel_did_not_write_is_read_the_way_the_cpu_reads_it() {
    let cache_bits = MMUFlags::CACHE_1 | MMUFlags::CACHE_2;
    let wt = X86PTE::from_raw(FRAME as u64 | X86_PRESENT | X86_PWT);
    assert!(
        !wt.flags().intersects(cache_bits),
        "write-through read back as uncached"
    );
    for (name, raw) in [
        ("UC- (PCD alone)", X86_PRESENT | X86_PCD),
        ("UC (PCD|PWT)", X86_PRESENT | X86_PCD | X86_PWT),
    ] {
        let e = X86PTE::from_raw(FRAME as u64 | raw);
        assert_eq!(e.flags() & cache_bits, MMUFlags::CACHE_1, "{}", name);
    }

    // PRESENT is one bit, not "any bit". An entry with attributes and no
    // PRESENT is a page that faults, and the walker has to see that.
    let absent = X86PTE::from_raw(FRAME as u64 | X86_NX | X86_PCD);
    assert!(
        !absent.is_present(),
        "an absent entry called itself present"
    );
    assert!(!X86PTE::from_raw(X86_PS).is_present());
}

/// `set_addr` takes a physical address and must not let any of it reach the
/// flags. Bit 63 of an x86 entry is NX, so an address one bit too wide would
/// make a repointed mapping non-executable.
#[test]
fn an_address_wider_than_the_mask_cannot_reach_the_flags() {
    let mut e = a_leaf(
        X86PTE::zeroed(),
        FRAME,
        MMUFlags::READ | MMUFlags::EXECUTE,
        false,
    );
    assert_eq!(e.flags(), MMUFlags::READ | MMUFlags::EXECUTE);
    e.set_addr(OTHER_FRAME | 1 << 63);
    assert_eq!(e.addr(), OTHER_FRAME, "the stray bits moved the frame");
    assert_eq!(
        e.flags(),
        MMUFlags::READ | MMUFlags::EXECUTE,
        "an address bit turned into a permission"
    );
    assert_eq!(e.raw(), OTHER_FRAME as u64 | X86_PRESENT);
}

// ── AArch64: ARM ARM, stage 1 VMSAv8-64 block and page descriptors ─────────

const A64_VALID: u64 = 1 << 0;
const A64_NON_BLOCK: u64 = 1 << 1;
const A64_INNER: u64 = 1 << 8;
const A64_SHAREABLE: u64 = 1 << 9;
const A64_AP_EL0: u64 = 1 << 6;
const A64_AP_RO: u64 = 1 << 7;
const A64_AF: u64 = 1 << 10;
const A64_PXN: u64 = 1 << 53;
const A64_UXN: u64 = 1 << 54;
/// Attribute index 1 = Normal memory.
const A64_NORMAL: u64 = 1 << 2;

#[test]
fn the_aarch64_descriptor_is_the_one_the_mmu_walks() {
    let normal = A64_NORMAL | A64_INNER | A64_SHAREABLE | A64_AF;

    // A user page, read-write, no execute: EL0-accessible, and execute-never
    // at both levels.
    let e = a_leaf(AARCH64PTE::zeroed(), FRAME, rw() | MMUFlags::USER, false);
    assert_eq!(
        e.raw(),
        FRAME as u64 | normal | A64_VALID | A64_NON_BLOCK | A64_AP_EL0 | A64_PXN | A64_UXN
    );

    // A 2 MiB block clears NON_BLOCK; that bit is the whole difference
    // between a mapping and a pointer to another table.
    let e = a_leaf(AARCH64PTE::zeroed(), FRAME, rw() | MMUFlags::USER, true);
    assert_eq!(e.raw() & A64_NON_BLOCK, 0);
    assert!(e.is_leaf());

    // A kernel page that is executable: PXN clear, UXN set.
    let e = a_leaf(
        AARCH64PTE::zeroed(),
        FRAME,
        MMUFlags::READ | MMUFlags::EXECUTE,
        false,
    );
    assert_eq!(
        e.raw(),
        FRAME as u64 | normal | A64_VALID | A64_NON_BLOCK | A64_AP_RO | A64_UXN
    );
    // Read back the way the hardware reads it: PXN is Privileged eXecute
    // Never, so a kernel mapping is executable when the bit is ABSENT. This
    // was once read the other way round, which inverted EXECUTE on every
    // kernel mapping -- and `split_huge_page` round-trips flags through
    // exactly this, so the kernel's read-only text came out non-executable
    // and its heap executable.
    assert_eq!(e.flags(), MMUFlags::READ | MMUFlags::EXECUTE);

    // A table pointer: valid, NON_BLOCK, and nothing else. The next-level
    // limit bits stay clear so the leaf decides.
    let mut e = AARCH64PTE::zeroed();
    e.set_table(FRAME);
    assert_eq!(e.raw(), FRAME as u64 | A64_VALID | A64_NON_BLOCK);
}

#[test]
fn an_invalid_aarch64_descriptor_grants_nothing() {
    // Every permission bit here says what is FORBIDDEN on top of an access
    // the descriptor already allows, so none of them means anything until
    // VALID is set. Reading them out of an invalid entry is how `stack_guard`
    // lost its guard bands: a band whose flags it had just cleared still
    // reported WRITE, because AP_RO is absent from an all-zero entry exactly
    // as it is from a writable one.
    let mut e = AARCH64PTE::zeroed();
    assert!(e.flags().is_empty());
    e.set_addr(FRAME);
    assert!(e.flags().is_empty(), "an address alone grants nothing");
    // And attribute index 0 is Device, which a cleared entry has without ever
    // having been a device mapping.
    assert!(!e.flags().contains(MMUFlags::DEVICE));

    // Which is why the entry this kernel writes for a no-access page carries
    // the Normal index and its shareability, rather than being blank below
    // the access flag: index 0 there would be a descriptor that says Device
    // and never was one.
    let e = a_leaf(AARCH64PTE::zeroed(), FRAME, MMUFlags::empty(), false);
    assert_eq!(
        e.raw(),
        FRAME as u64 | A64_NORMAL | A64_INNER | A64_SHAREABLE | A64_AF | A64_NON_BLOCK
    );

    // A real device mapping does take index 0, and says so on the way back.
    let e = a_leaf(
        AARCH64PTE::zeroed(),
        FRAME,
        MMUFlags::READ | MMUFlags::WRITE | MMUFlags::DEVICE,
        false,
    );
    assert_eq!(e.raw() & (A64_NORMAL | A64_INNER | A64_SHAREABLE), 0);
    assert_eq!(
        e.flags(),
        MMUFlags::READ | MMUFlags::WRITE | MMUFlags::DEVICE
    );
}

// ── RISC-V: privileged spec, Sv39/Sv48 page-table entry ────────────────────

const RV_VALID: u64 = 1 << 0;
const RV_READABLE: u64 = 1 << 1;
const RV_WRITABLE: u64 = 1 << 2;
const RV_EXECUTABLE: u64 = 1 << 3;
const RV_USER: u64 = 1 << 4;
const RV_GLOBAL: u64 = 1 << 5;
const RV_ACCESSED: u64 = 1 << 6;
const RV_DIRTY: u64 = 1 << 7;

#[test]
fn the_riscv_entry_is_the_one_the_hardware_walks() {
    // The PPN sits at bits 10..54 and the frame is shifted right by two: the
    // entry is not the address with flags beside it, the way the other two
    // are.
    let e = a_leaf(Rv64PTE::zeroed(), FRAME, rw() | MMUFlags::USER, false);
    assert_eq!(
        e.raw(),
        (FRAME as u64 >> 2)
            | RV_VALID
            | RV_READABLE
            | RV_WRITABLE
            | RV_USER
            | RV_ACCESSED
            | RV_DIRTY
    );
    assert_eq!(e.addr(), FRAME, "the PPN did not shift back");

    // Write implies read: there is no write-only leaf encoding, and W without
    // R is a reserved combination the hardware faults on.
    let e = a_leaf(Rv64PTE::zeroed(), FRAME, MMUFlags::WRITE, false);
    assert_eq!(
        e.raw() & (RV_READABLE | RV_WRITABLE),
        RV_READABLE | RV_WRITABLE
    );

    // A leaf is one with R, W or X; a pointer to the next table has V alone.
    let mut e = Rv64PTE::zeroed();
    e.set_table(FRAME);
    assert_eq!(e.raw(), (FRAME as u64 >> 2) | RV_VALID);
    assert!(!e.is_leaf());
    // And it grants nothing: V alone is the hardware's own encoding for "keep
    // walking", so a reader that took it for a permission would report every
    // inner node of the tree as a readable page.
    assert!(
        e.flags().is_empty(),
        "a table pointer granted {:?}",
        e.flags()
    );
    assert!(a_leaf(Rv64PTE::zeroed(), FRAME, MMUFlags::READ, false).is_leaf());
    assert!(a_leaf(Rv64PTE::zeroed(), FRAME, MMUFlags::EXECUTE, false).is_leaf());

    // Accessed and dirty are set by the kernel because updating them in
    // hardware is optional in the spec; an implementation that does not
    // update them faults instead, and the fault has nowhere to go.
    assert_eq!(
        a_leaf(Rv64PTE::zeroed(), FRAME, MMUFlags::READ, false).raw() & (RV_ACCESSED | RV_DIRTY),
        RV_ACCESSED | RV_DIRTY
    );

    // The global bit is not a permission and cannot travel through
    // `set_flags`; `pt_clone_kernel_space` marks the kernel's top-level
    // entries with it so their translations survive an `satp` switch.
    let mut e = a_leaf(Rv64PTE::zeroed(), FRAME, rw(), false);
    assert_eq!(e.raw() & RV_GLOBAL, 0);
    e.set_global();
    assert_eq!(e.raw() & RV_GLOBAL, RV_GLOBAL);
    assert_eq!(e.addr(), FRAME);
    assert_eq!(e.flags(), rw(), "the global bit is not a permission");
}

/// A no-access page could once panic a debug kernel from userspace: there was
/// a `debug_assert!` in `set_flags` demanding R or X, and `mmap(PROT_NONE)`
/// -- the first thing musl's `pthread_create` does -- has neither.
#[test]
fn a_no_access_riscv_page_does_not_panic_the_kernel() {
    let e = a_leaf(Rv64PTE::zeroed(), FRAME, MMUFlags::empty(), false);
    assert_eq!(e.raw() & RV_VALID, 0);
    assert_eq!(e.addr(), FRAME);
    assert!(e.flags().is_empty());
}

// ── the dirty bit, which bounds the scheduler's stack poison ────────────────
//
// `PageTableImpl::dirty_depth_from_top` turns these answers into "how much of
// a recycled coroutine stack has to be poisoned". A `Some(false)` that should
// have been `Some(true)` or `None` leaves a previous occupant's live return
// addresses on the stack, where `classify_parked_frame` accepts them as a
// resumable frame — so the interesting case of each format is the one where
// it must NOT claim a page is clean.

const X86_ACCESSED: u64 = 1 << 5;
const X86_DIRTY: u64 = 1 << 6;

#[test]
fn the_x86_entry_reports_the_hardware_dirty_bit() {
    // A mapping this kernel just wrote: never written through, so clean.
    let fresh = a_leaf(X86PTE::zeroed(), FRAME, rw(), false);
    assert_eq!(fresh.raw() & X86_DIRTY, 0, "set_flags must not emit D");
    assert_eq!(fresh.dirty(), Some(false));

    // The same entry after the CPU has taken a store through it. Bit 6 is the
    // only difference; A is set alongside it by any access and must not be
    // mistaken for it.
    let written = X86PTE::from_raw(fresh.raw() | X86_DIRTY | X86_ACCESSED);
    assert_eq!(written.dirty(), Some(true));
    let read_only_touch = X86PTE::from_raw(fresh.raw() | X86_ACCESSED);
    assert_eq!(
        read_only_touch.dirty(),
        Some(false),
        "the accessed bit is set by a read; it is not a write"
    );

    // And it is bit 6 and nothing else: every other bit set, D clear.
    let everything_else = X86PTE::from_raw(!X86_DIRTY);
    assert_eq!(everything_else.dirty(), Some(false));
    assert_eq!(X86PTE::from_raw(X86_DIRTY).dirty(), Some(true));
}

#[test]
fn the_x86_entry_tells_an_access_once_and_keeps_everything_else() {
    let fresh = a_leaf(X86PTE::zeroed(), FRAME, rw(), false);
    let mut read = X86PTE::from_raw(fresh.raw() | X86_ACCESSED | X86_DIRTY);
    assert_eq!(read.take_accessed(), Some(true));
    assert_eq!(
        read.raw(),
        fresh.raw() | X86_DIRTY,
        "only bit 5 goes: the frame, the permissions and D stay"
    );
    assert_eq!(
        read.take_accessed(),
        Some(false),
        "an access was told twice"
    );
    // A global entry is the kernel's: it reads touched and keeps its bit.
    const X86_GLOBAL: u64 = 1 << 8;
    let mut global = X86PTE::from_raw(fresh.raw() | X86_GLOBAL);
    assert_eq!(global.take_accessed(), Some(true));
    assert_eq!(global.raw(), fresh.raw() | X86_GLOBAL);
}

#[test]
fn formats_whose_bit_software_keeps_cannot_tell_an_access() {
    // riscv64 and aarch64 entries are made with A (AF) set and a clear one
    // faults: their bit says nothing of use, and they answer None.
    let mut rv = a_leaf(Rv64PTE::zeroed(), FRAME, rw(), false);
    assert_eq!(rv.take_accessed(), None);
}

#[test]
fn the_x86_entry_forgets_a_write_and_nothing_else() {
    let fresh = a_leaf(X86PTE::zeroed(), FRAME, rw(), false);
    let mut written = X86PTE::from_raw(fresh.raw() | X86_DIRTY | X86_ACCESSED);
    assert!(written.clear_dirty());
    assert_eq!(written.dirty(), Some(false));
    assert_eq!(
        written.raw(),
        fresh.raw() | X86_ACCESSED,
        "only bit 6 goes: the frame, the permissions and A stay"
    );
    // And the next write is seen again.
    written.set_dirty();
    assert_eq!(written.dirty(), Some(true));

    // A global entry survives the reload of CR3 that follows a forgetting,
    // so it is not forgotten: it would absorb the next write unrecorded.
    const X86_GLOBAL: u64 = 1 << 8;
    let mut global = X86PTE::from_raw(fresh.raw() | X86_DIRTY | X86_GLOBAL);
    assert!(!global.clear_dirty());
    assert_eq!(global.dirty(), Some(true));
    // Bit 7 is NOT consulted. At the one level this is called from (the 4 KiB
    // table, reached through `p1_table_of_mut`) bit 7 is the PAT bit, not PS,
    // so a write-combining 4 KiB mapping sets it and the level-agnostic
    // `is_leaf()` calls it a huge leaf. Refusing on it left every WC page
    // reading clean for ever (9999efc). A huge leaf never reaches here.
    let mut wc = X86PTE::from_raw(fresh.raw() | X86_DIRTY | X86_PS);
    assert!(wc.clear_dirty());
    assert_eq!(wc.dirty(), Some(false));
    assert_eq!(
        wc.raw(),
        fresh.raw() | X86_PS,
        "only bit 6 goes: the PAT bit stays"
    );
}

/// The two formats that cannot say whether a page was written cannot
/// forget it either.
#[test]
fn the_formats_with_no_dirty_bit_forget_nothing() {
    let mut e = a_leaf(Rv64PTE::zeroed(), FRAME, rw(), false);
    let before = e.raw();
    assert!(!e.clear_dirty());
    assert_eq!(e.raw(), before);
    let mut e = a_leaf(AARCH64PTE::zeroed(), FRAME, rw(), false);
    let before = e.raw();
    assert!(!e.clear_dirty());
    assert_eq!(e.raw(), before);
}

#[test]
fn the_x86_dirty_bit_survives_a_flag_rewrite() {
    // The stack quarantine write-protects the usable region of a coroutine
    // stack when it is freed and restores it when the block is reused, and
    // both halves go through `set_flags`. If that rebuilt the entry without D,
    // the bound would be told a stack still carrying a previous occupant's
    // return addresses was never written -- and `classify_parked_frame`
    // accepts a real frame as resumable.
    let mut e = X86PTE::from_raw(a_leaf(X86PTE::zeroed(), FRAME, rw(), false).raw() | X86_DIRTY);
    assert_eq!(e.dirty(), Some(true));
    e.set_flags(MMUFlags::READ, false);
    assert_eq!(
        e.dirty(),
        Some(true),
        "taking WRITE away is not a clean page"
    );
    assert_eq!(e.flags(), MMUFlags::READ);
    assert_eq!(e.addr(), FRAME);

    // Including all the way down to no access at all, which is how the
    // quarantine and the guard bands take a page away.
    e.set_flags(MMUFlags::empty(), false);
    assert!(!e.is_present());
    assert_eq!(e.dirty(), Some(true));
    e.set_flags(rw(), false);
    assert_eq!(e.dirty(), Some(true), "and it comes back with the page");

    // A clean entry is not made dirty by a rewrite either: the bit is carried,
    // not invented.
    let mut clean = a_leaf(X86PTE::zeroed(), FRAME, rw(), false);
    clean.set_flags(MMUFlags::READ, false);
    assert_eq!(clean.dirty(), Some(false));
}

#[test]
fn a_child_of_a_split_can_be_marked_written() {
    // What `split_huge_page` does to each of the 512 children: build it from
    // zero, give it the parent's address and flags, and then mark it written,
    // because neither of those can carry a bit the hardware maintains -- and
    // sampling the parent instead would be a lost update, since the old leaf
    // stays live until the publish.
    let parent = X86PTE::from_raw(a_leaf(X86PTE::zeroed(), FRAME, rw(), true).raw() | X86_DIRTY);
    assert_eq!(parent.dirty(), Some(true));

    let mut child = X86PTE::zeroed();
    child.clear();
    child.set_addr(FRAME);
    child.set_flags(parent.flags(), false);
    assert_eq!(child.dirty(), Some(false), "a child starts clean");
    child.set_dirty();
    assert_eq!(child.dirty(), Some(true));
    assert_eq!(child.raw() & X86_DIRTY, X86_DIRTY, "bit 6, per the SDM");
    assert_eq!(child.addr(), FRAME);
    assert_eq!(child.flags(), rw(), "and nothing else moved");
    assert_eq!(child.raw() & X86_PS, 0, "a 4 KiB child is not a leaf");

    // Idempotent: marking an entry that already says so changes nothing.
    let before = child.raw();
    child.set_dirty();
    assert_eq!(child.raw(), before);
}

/// The regression that took every coroutine stack's hard guard band away --
/// the dirty bit carried across `set_flags` made a no-access entry non-empty,
/// so `From<PTF>` fell through to `READ` -- and the older one of the same
/// shape underneath it: a no-access huge leaf keeps its page-size bit.
#[test]
fn an_absent_entry_grants_nothing_whatever_else_it_carries() {
    use ::x86_64::structures::paging::page_table::PageTableFlags as PTF;
    // Straight through the conversion, both bits, on their own and together.
    assert!(
        MMUFlags::from(PTF::DIRTY).is_empty(),
        "D is not a permission"
    );
    assert!(MMUFlags::from(PTF::ACCESSED).is_empty(), "nor is A");
    assert!(MMUFlags::from(PTF::ACCESSED | PTF::DIRTY).is_empty());
    assert!(MMUFlags::from(PTF::empty()).is_empty());

    // And they do not disturb the permissions of an entry that has some: a
    // written, writable page is still read-write.
    assert_eq!(
        MMUFlags::from(PTF::PRESENT | PTF::WRITABLE | PTF::NO_EXECUTE | PTF::DIRTY),
        rw(),
        "the hardware bits changed what the entry grants"
    );

    // The band, end to end: a written heap page whose permissions are taken
    // away the way `guard_band::set_band_flags` takes them away, read back the
    // way `took_effect` reads it.
    let mut e = a_leaf(X86PTE::zeroed(), FRAME, rw(), false);
    e.set_dirty();
    e.set_flags(MMUFlags::empty(), false);
    assert_eq!(e.raw() & X86_DIRTY, X86_DIRTY, "D is still there");
    assert_eq!(e.raw() & X86_PRESENT, 0, "and the page is gone");
    assert!(
        !e.flags().contains(MMUFlags::READ),
        "the band is still readable after clearing its permissions"
    );
    assert_eq!(e.addr(), FRAME, "and the frame is still in the entry");

    // And the other bit that is not a permission: the page-size bit. A
    // no-access huge leaf keeps PS -- that is how this kernel spells
    // PROT_NONE over 2 MiB -- and `split_huge_page` copies what `flags()`
    // says into 512 PRESENT children, so reading PS as `READ | EXECUTE`
    // turns a mapping the process may not touch into 512 it may read and
    // execute.
    let mut huge = a_leaf(X86PTE::zeroed(), FRAME, rw(), true);
    assert_eq!(huge.raw() & X86_PS, X86_PS);
    huge.set_flags(MMUFlags::empty(), true);
    assert_eq!(
        huge.raw() & X86_PS,
        X86_PS,
        "still a leaf, so still claimed"
    );
    assert!(huge.is_leaf(), "and `map` over it must still be refused");
    assert!(!huge.is_present());
    assert!(
        huge.flags().is_empty(),
        "a PROT_NONE huge mapping grants {:?}",
        huge.flags()
    );

    // Which is the whole rule: no PRESENT bit, no permissions, whatever else
    // the entry carries.
    for raw in [X86_PS, X86_DIRTY, X86_ACCESSED, X86_WRITABLE, X86_USER, 0] {
        let e = X86PTE::from_raw(FRAME as u64 | raw);
        assert!(
            e.flags().is_empty(),
            "an absent entry with {:#x} granted {:?}",
            raw,
            e.flags()
        );
    }
}

#[test]
fn the_other_two_formats_refuse_to_answer() {
    // Both have a bit that looks like one and is not: RISC-V sets D in
    // software on every mapping (so it means "writable"), and AArch64's AF is
    // set by a read. Claiming either is a write is the unsafe direction, so
    // both say `None` and the scheduler poisons the whole region.
    let rv = a_leaf(Rv64PTE::zeroed(), FRAME, rw(), false);
    assert_eq!(rv.raw() & RV_DIRTY, RV_DIRTY, "the bit is set, and it lies");
    assert_eq!(rv.dirty(), None);

    let a64 = a_leaf(AARCH64PTE::zeroed(), FRAME, rw(), false);
    assert_eq!(a64.raw() & A64_AF, A64_AF, "AF, which a read also sets");
    assert_eq!(a64.dirty(), None);

    // And `set_dirty` is the no-op it is documented to be on both: a format
    // that cannot answer must not be made to look as if it could.
    let mut rv = rv;
    let before = rv.raw();
    rv.set_dirty();
    assert_eq!(rv.raw(), before);
    assert_eq!(rv.dirty(), None);
    let mut a64 = a64;
    let before = a64.raw();
    a64.set_dirty();
    assert_eq!(a64.raw(), before);
    assert_eq!(a64.dirty(), None);
}

// ── the special mark ───────────────────────────────────────────────────────

/// `MMUFlags::SPECIAL` for one format: what the resident count in
/// `page_table.rs` asks of an entry. The page is counted in when the entry
/// is made and out when it is cleared, and both times the entry is asked, so
/// the mark has to come through every rewrite in between unchanged.
fn the_special_mark<P: GenericPTE>(zeroed: fn() -> P, arch: &str) {
    // Put on the way `PageTableImpl::map` puts it: first, on the empty entry.
    let mut e = zeroed();
    e.set_special(true);
    e.set_addr(FRAME);
    e.set_flags(rw(), false);
    assert!(
        e.is_special(),
        "{}: making the entry dropped the mark",
        arch
    );
    let plain = a_leaf(zeroed(), FRAME, rw(), false);
    assert!(!plain.is_special(), "{}: an unmarked leaf is marked", arch);
    assert_eq!(
        (e.addr(), e.flags(), e.is_present(), e.is_leaf()),
        (
            plain.addr(),
            plain.flags(),
            plain.is_present(),
            plain.is_leaf()
        ),
        "{}: the mark shows through the entry",
        arch
    );

    // An `mprotect`, all the way down to no access and back: none of them
    // says SPECIAL, and none of them may take it away.
    for flags in [MMUFlags::READ, MMUFlags::empty(), rw() | MMUFlags::USER] {
        e.set_flags(flags, false);
        assert!(
            e.is_special(),
            "{}: set_flags({:?}) dropped the mark",
            arch,
            flags
        );
    }
    e.set_addr(OTHER_FRAME);
    assert!(e.is_special(), "{}: set_addr dropped the mark", arch);
    assert_eq!(e.addr(), OTHER_FRAME, "{}: the mark moved the frame", arch);

    // Taken off by hand, and gone with the entry.
    e.set_special(false);
    assert!(
        !e.is_special(),
        "{}: set_special(false) kept the mark",
        arch
    );
    assert_eq!(e.addr(), OTHER_FRAME, "{}: unmarking moved the frame", arch);
    e.set_special(true);
    e.clear();
    assert!(e.is_unused(), "{}: a cleared marked entry is in use", arch);
    assert!(!e.is_special(), "{}: clear kept the mark", arch);

    // A huge leaf is marked the same way.
    let mut h = zeroed();
    h.set_special(true);
    h.set_addr(0x4000_0000);
    h.set_flags(rw(), true);
    assert!(
        h.is_special() && h.is_leaf(),
        "{}: a marked huge leaf",
        arch
    );
    h.set_flags(MMUFlags::READ, true);
    assert!(
        h.is_special(),
        "{}: a huge leaf's rewrite dropped the mark",
        arch
    );
}

#[test]
fn every_format_keeps_the_special_mark_until_the_entry_goes() {
    the_special_mark(X86PTE::zeroed, "x86_64");
    the_special_mark(AARCH64PTE::zeroed, "aarch64");
    the_special_mark(Rv64PTE::zeroed, "riscv64");
}

/// The mark has to live in a bit each manual leaves to software: anywhere
/// else it is an attribute the walker reads, and a device page would come out
/// with some permission or memory type nobody asked for.
#[test]
fn the_special_mark_sits_in_a_bit_the_hardware_ignores() {
    fn marked<P: GenericPTE>(zeroed: fn() -> P) -> P {
        let mut e = zeroed();
        e.set_special(true);
        e.set_addr(FRAME);
        e.set_flags(rw(), false);
        e
    }
    // Intel SDM vol. 3, 4.5: bits 9..11 of a PTE are ignored.
    let x86 = a_leaf(X86PTE::zeroed(), FRAME, rw(), false).raw();
    assert_eq!(marked(X86PTE::zeroed).raw() ^ x86, 1 << 9);
    // ARM ARM D8.3: bits 55..58 of a page descriptor are for software use.
    let a64 = a_leaf(AARCH64PTE::zeroed(), FRAME, rw(), false).raw();
    assert_eq!(marked(AARCH64PTE::zeroed).raw() ^ a64, 1 << 55);
    // RISC-V privileged spec, 12.4: the RSW field, bits 8..9.
    let rv = a_leaf(Rv64PTE::zeroed(), FRAME, rw(), false).raw();
    assert_eq!(marked(Rv64PTE::zeroed).raw() ^ rv, 1 << 8);
}

/// `MMUFlags::SPECIAL` handed to `set_flags` is not the mark: only
/// `set_special` puts it on. Otherwise an `mprotect` that happened to carry
/// it, or one that did not, would decide what kind of memory a page is.
#[test]
fn the_special_flag_alone_does_not_mark_an_entry() {
    let with = rw() | MMUFlags::SPECIAL;
    assert!(!a_leaf(X86PTE::zeroed(), FRAME, with, false).is_special());
    assert!(!a_leaf(AARCH64PTE::zeroed(), FRAME, with, false).is_special());
    assert!(!a_leaf(Rv64PTE::zeroed(), FRAME, with, false).is_special());
    assert_eq!(
        a_leaf(X86PTE::zeroed(), FRAME, with, false).raw(),
        a_leaf(X86PTE::zeroed(), FRAME, rw(), false).raw()
    );
}

/// A valid AArch64 descriptor with attribute index 2..7 -- which the MAIR
/// rboot programs leaves at 0x00, Device-nGnRnE -- reads back as device
/// memory. It used to panic ("Invalid memory attribute index"), so reading
/// the flags of a word the kernel had not written took it down. Kani found
/// it (`kani_proofs::arm::set_addr_and_set_flags_touch_only_their_half`).
#[test]
fn an_unknown_aarch64_attribute_index_is_device_memory() {
    for idx in 2u64..8 {
        let e = AARCH64PTE::from_raw((FRAME as u64) | (idx << 2) | 0b11);
        assert!(e.flags().contains(MMUFlags::DEVICE), "attr index {}", idx);
    }
}

/// x86 keeps a huge leaf's PAT bit at bit 12, inside the address mask. A
/// write-combining 2 MiB leaf rewritten as cached must not keep it (it would
/// still select a PAT entry above 3), and the walker must not read it as an
/// address bit. Kani found both
/// (`kani_proofs::x86::set_addr_and_set_flags_touch_only_their_half`).
#[test]
fn an_x86_huge_leaf_drops_its_pat_bit_with_its_cache_policy() {
    let _g = PAT_WC.lock();
    let huge_frame = 0x4000_0000;
    let wc = MMUFlags::from_bits_truncate(rw().bits() | 3);
    x86_64::set_pat_wc_ready(true);
    let mut e = a_leaf(X86PTE::zeroed(), huge_frame, wc, true);
    assert_eq!(e.raw() & (1 << 12), 1 << 12, "WC huge leaf without PAT");
    e.set_flags(rw(), true);
    x86_64::set_pat_wc_ready(false);
    assert_eq!(e.raw() & (1 << 12), 0, "cached huge leaf kept PAT");
    assert_eq!(e.addr(), huge_frame);
}
