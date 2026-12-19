//! The `argv`/`envp` of a **32-bit** process: arrays of FOUR-byte pointers.
//!
//! [`UserPtr::read_cstring_array32`] had no test at all, and it is the one
//! path whose failure mode is not an error but a wrong answer. Reading a
//! narrow array at the native width does not fault: it pairs the halves, so
//! entry 0 comes out as `argv[0] | argv[1] << 32` --- an address nothing in
//! the array named --- and the four-byte `NULL` that ends a two-entry array
//! is read as the high half of entry 1 rather than as the terminator. What
//! `execve` then hands the new program is whatever happens to be at an
//! address the caller never wrote.
//!
//! Everything a narrow pointer can name lives below 4 GiB, which the host
//! heap does not, so these tests map pages at fixed low addresses
//! ([`low_pages`]). The addresses are each test's own, and the low 4 GiB is
//! free in a `libos` build: the mock physical memory sits at
//! `libos::PMEM_MAP_VADDR` (32 GiB).

use super::*;
use crate::utils::test_frames::{allow_user_access, install, refuse_user_access};
use nix::libc;

/// `n` pages mapped at `base`, zeroed, readable and writable. `base` must be
/// page-aligned and the whole range below 4 GiB, so a `u32` can name it.
///
/// `MAP_FIXED_NOREPLACE`: the mapping must be at that address --- the point
/// of it is that a narrow pointer can hold it --- and must not displace
/// anything another thread of this test binary is using.
fn low_pages(base: usize, n: usize) -> usize {
    assert_eq!(base % PAGE_SIZE, 0);
    assert!(
        base + n * PAGE_SIZE <= u32::MAX as usize,
        "a narrow pointer cannot name this"
    );
    // SAFETY: an anonymous private mapping, at an address nothing else in the
    // low 4 GiB of this process uses, and `MAP_FIXED_NOREPLACE` fails rather
    // than replacing a mapping if that turns out to be wrong.
    let got = unsafe {
        libc::mmap(
            base as *mut libc::c_void,
            n * PAGE_SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED_NOREPLACE,
            -1,
            0,
        )
    };
    assert_eq!(got as usize, base, "could not map {:#x}", base);
    base
}

/// `bytes` written at `at`; the 32-bit address of them.
fn put(at: usize, bytes: &[u8]) -> u32 {
    // SAFETY: `at` is inside a mapping this test made.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
    at as u32
}

/// `entries` written at `at` as a narrow pointer array.
fn put_array(at: usize, entries: &[u32]) {
    for (i, &e) in entries.iter().enumerate() {
        // SAFETY: `at` is 4-aligned and inside a mapping this test made,
        // with room for `entries`.
        unsafe { ((at + 4 * i) as *mut u32).write(e) };
    }
}

fn narrow_at(addr: usize) -> UserInPtr<UserInPtr<u8>> {
    UserInPtr::<UserInPtr<u8>>::from(addr)
}

/// The stride is four bytes and the terminator is a four-byte `NULL`.
///
/// Proved by what is *not* returned: a third string whose pointer sits after
/// the terminator. At a stride of four the walk stops at entry 2 and never
/// sees it; at the native stride the terminator is the high half of entry 1
/// and the walk runs on.
#[test]
fn a_narrow_argv_is_read_as_four_byte_entries_up_to_the_four_byte_null() {
    install();
    let page = low_pages(0x3000_0000, 1);
    let uno = put(page, b"uno\0");
    let dos = put(page + 16, b"dos\0");
    let after = put(page + 32, b"after-the-terminator\0");
    // [uno, dos, NULL, after]
    put_array(page + 2048, &[uno, dos, 0, after]);
    assert_eq!(
        narrow_at(page + 2048).read_cstring_array32().unwrap(),
        alloc::vec![String::from("uno"), String::from("dos"),],
        "the stride is not four bytes, or the terminator was not seen"
    );
    // And the array's bytes really do pair into something else at the native
    // width: entry 0 read as eight bytes is an address the array never named.
    // Read through a mapped word, never dereferenced: on the machine the
    // native read of this array is a copy from wherever that lands.
    let paired = UserInPtr::<u64>::from(page + 2048).read().unwrap();
    assert_eq!(paired, uno as u64 | ((dos as u64) << 32));
    assert_ne!(paired, uno as u64);
    assert_ne!(paired, dos as u64);
}

/// An empty `argv` is the terminator and nothing else.
#[test]
fn a_narrow_argv_of_only_the_terminator_is_empty() {
    install();
    let page = low_pages(0x3001_0000, 1);
    put_array(page, &[0]);
    assert!(narrow_at(page).read_cstring_array32().unwrap().is_empty());
}

/// Each pointer is zero-extended, as `compat_ptr`: a 32-bit address with its
/// top bit set is an address in the third gigabyte, not a negative offset
/// from the top of the address space. Sign-extending it would name
/// `0xffff_ffff_8xxx_xxxx`, which is in the kernel half on the machine and
/// nowhere at all here.
///
/// Run with the user-half bound applied on this thread
/// ([`set_strict_user_half`]), which `libos` otherwise lifts. That is what
/// turns a sign-extended pointer into `EFAULT` rather than into a read of
/// `0xffff_ffff_a000_0000` --- and a read of nothing, in a `libos` build, is
/// a SIGSEGV that takes the whole test binary down instead of failing.
#[test]
fn a_narrow_pointer_with_its_top_bit_set_names_the_third_gigabyte() {
    install();
    let page = low_pages(0xa000_0000, 1);
    let name = put(page, b"high\0");
    assert!(
        name & 0x8000_0000 != 0,
        "the top bit is not set: {:#x}",
        name
    );
    put_array(page + 2048, &[name, 0]);
    set_strict_user_half(true);
    let got = narrow_at(page + 2048).read_cstring_array32();
    set_strict_user_half(false);
    assert_eq!(got.unwrap(), alloc::vec![String::from("high")]);
}

/// A narrow entry costs the four bytes of the pointer it is, not the eight of
/// a native one: the budget is what `execve` answers `E2BIG` from, and
/// charging twice for every entry would refuse argument lists Linux takes.
#[test]
fn each_narrow_entry_costs_four_bytes_of_the_budget() {
    install();
    let page = low_pages(0x3002_0000, 1);
    let a = put(page, b"ab\0");
    let b = put(page + 16, b"cdef\0");
    put_array(page + 2048, &[a, b, 0]);
    let mut budget = ArgBudget {
        max_str: usize::MAX,
        left: 1000,
    };
    let got = narrow_at(page + 2048)
        .read_cstring_array32_within(&mut budget)
        .unwrap();
    assert_eq!(got, alloc::vec![String::from("ab"), String::from("cdef")]);
    // "ab" + NUL + 4, "cdef" + NUL + 4.
    assert_eq!(budget.left, 1000 - (3 + 4) - (5 + 4));
}

/// The budget stops the walk **before** it copies the string that would not
/// fit: the whole reason the limit is inside the walk is that checking it
/// afterwards let a thousand pointers to one 4 MiB string ask the heap for
/// 4 GiB first.
#[test]
fn a_narrow_walk_that_runs_out_of_budget_is_e2big_with_nothing_past_it() {
    install();
    let page = low_pages(0x3003_0000, 1);
    let a = put(page, b"aaaa\0");
    let b = put(page + 16, b"bbbb\0");
    put_array(page + 2048, &[a, b, 0]);
    // Room for the first (5 + 4 = 9) and not the second.
    let mut budget = ArgBudget {
        max_str: usize::MAX,
        left: 9,
    };
    assert_eq!(
        narrow_at(page + 2048).read_cstring_array32_within(&mut budget),
        Err(Error::TooBig)
    );
    assert_eq!(budget.left, 0, "the refused string took something");
    // The same list fits with one byte more.
    let mut budget = ArgBudget {
        max_str: usize::MAX,
        left: 18,
    };
    assert_eq!(
        narrow_at(page + 2048)
            .read_cstring_array32_within(&mut budget)
            .map(|v| v.len()),
        Ok(2)
    );
}

/// `MAX_ARG_STRLEN`: one string longer than the limit is `E2BIG` however much
/// room is left, and it is the string *with* its NUL that is measured.
#[test]
fn a_narrow_string_past_max_str_is_e2big() {
    install();
    let page = low_pages(0x3004_0000, 1);
    let a = put(page, b"abcd\0");
    put_array(page + 2048, &[a, 0]);
    let too_small = ArgBudget {
        max_str: 4,
        left: usize::MAX,
    };
    let mut budget = too_small;
    assert_eq!(
        narrow_at(page + 2048).read_cstring_array32_within(&mut budget),
        Err(Error::TooBig)
    );
    assert_eq!(budget, too_small, "a refused string took something");
    // Five is the four bytes and the NUL: exactly enough.
    let mut budget = ArgBudget {
        max_str: 5,
        left: usize::MAX,
    };
    assert_eq!(
        narrow_at(page + 2048)
            .read_cstring_array32_within(&mut budget)
            .unwrap(),
        alloc::vec![String::from("abcd")]
    );
}

/// A narrow array with no terminator before the end of its mapping: each page
/// of the array is checked as the walk reaches it, exactly as in the native
/// version. Without that the walk reads on into whatever comes next.
///
/// A page of 4-byte entries holds 1024 of them, so the boundary is crossed by
/// entry 1024 and by nothing before it.
#[test]
fn a_narrow_array_that_runs_into_a_page_it_may_not_read_is_refused() {
    install();
    // Four pages: one for the string, two for the array, and one of zeroes
    // past its end. The guard page is there so that a walk which does NOT
    // check at the boundary ends on a terminator instead of reading nothing
    // at all --- an unmapped read in a `libos` build is a SIGSEGV that takes
    // the whole test binary down, and a regression here must be a named
    // failure.
    let page = low_pages(0x3005_0000, 4);
    let name = put(page, b"n\0");
    let array = page + PAGE_SIZE;
    let per_page = PAGE_SIZE / 4;
    put_array(array, &alloc::vec![name; 2 * per_page]);
    refuse_user_access(array + PAGE_SIZE, PAGE_SIZE, MMUFlags::READ);
    assert_eq!(
        narrow_at(array).read_cstring_array32(),
        Err(Error::InvalidPointer),
        "the walk read the page it may not"
    );
    // A terminator on the last entry of the first page ends it before that
    // page, and the same walk succeeds.
    put_array(array + 4 * (per_page - 1), &[0]);
    assert_eq!(
        narrow_at(array).read_cstring_array32().map(|v| v.len()),
        Ok(per_page - 1)
    );
    allow_user_access(array + PAGE_SIZE, PAGE_SIZE, MMUFlags::READ);
}

/// A narrow array must still be 4-aligned, and `NULL` is still refused before
/// anything walks it.
#[test]
fn a_misaligned_or_null_narrow_array_is_refused_before_it_is_read() {
    install();
    let page = low_pages(0x3008_0000, 1);
    put_array(page + 2048, &[0]);
    assert_eq!(
        narrow_at(page + 2049).read_cstring_array32(),
        Err(Error::InvalidPointer),
        "an array one byte off a word boundary was walked"
    );
    assert_eq!(
        narrow_at(0).read_cstring_array32(),
        Err(Error::InvalidPointer)
    );
}

/// [`UserPtr::starts_a_page`], the predicate both unbounded scans use to
/// decide when to ask the address space again. It must answer for the first
/// element whatever its address, because nothing has been checked yet, and
/// then only where a new page begins: `true` everywhere is a check per
/// element (the scans would still be correct, only slow), and `false` for the
/// first is a scan that never checks anything at all.
#[test]
fn an_element_starts_a_page_when_it_is_the_first_or_sits_on_a_boundary() {
    let mid = UserInPtr::<u8>::from(0x1000 + 7);
    assert!(mid.starts_a_page(0), "the first element is never skipped");
    assert!(!mid.starts_a_page(1));
    assert!(!mid.starts_a_page(4095));
    let boundary = UserInPtr::<u8>::from(0x2000);
    assert!(boundary.starts_a_page(0));
    assert!(boundary.starts_a_page(9), "a new page was not checked");
    // The address decides, not the type: a `u32` entry lands on a boundary
    // every 1024 entries and the index it carries is the entry's.
    let entry = UserInPtr::<u32>::from(0x3000);
    assert!(entry.starts_a_page(1024));
    assert!(!UserInPtr::<u32>::from(0x3000 + 4).starts_a_page(1025));
}
