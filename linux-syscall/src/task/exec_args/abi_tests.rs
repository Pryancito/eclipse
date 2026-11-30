//! The length of one argument, written out instead of derived from the
//! constant it pins.
//!
//! `one_string_may_take_32_pages_with_its_nul` builds its argument out of
//! [`MAX_ARG_STRLEN`], so it holds for whatever that constant says: with the
//! limit at 31 pages that test still passes while `execve` refuses an
//! argument Linux takes, and a program that builds a long one -- a shell
//! expanding a glob, `xargs` filling a command line -- meets an `E2BIG` it
//! has no reason to expect. The value here is Linux's own, so a typo in the
//! constant shows up as a failure rather than as a program that will not
//! start.

use super::*;

/// Linux's `MAX_ARG_STRLEN`, `32 * PAGE_SIZE` with a 4 KiB page
/// (`include/uapi/linux/binfmts.h`), the NUL included. It is what
/// `xargs --show-limits` reports as the longest argument.
const LINUX_MAX_ARG_STRLEN: usize = 131_072;

#[test]
fn one_argument_is_as_long_as_linux_takes_and_not_a_byte_longer() {
    assert_eq!(PAGE_SIZE, 4096, "Linux's number assumes a 4 KiB page");
    assert_eq!(MAX_ARG_STRLEN, LINUX_MAX_ARG_STRLEN);

    // And through the check, which is where a program meets it: the longest
    // argument is one byte short of the limit, because its NUL counts.
    let limit = arg_limit(RLIM_INFINITY);
    let longest = String::from_utf8(vec![b'a'; LINUX_MAX_ARG_STRLEN - 1]).unwrap();
    let one_too_long = String::from_utf8(vec![b'a'; LINUX_MAX_ARG_STRLEN]).unwrap();
    assert_eq!(
        check_arg_sizes("/bin/sh", &[longest], &[], limit, 8),
        Ok(()),
        "{} bytes and its NUL are {} pages exactly",
        LINUX_MAX_ARG_STRLEN - 1,
        LINUX_MAX_ARG_STRLEN / PAGE_SIZE
    );
    assert_eq!(
        check_arg_sizes("/bin/sh", &[one_too_long], &[], limit, 8),
        Err(LxError::E2BIG)
    );
}

/// What one pointer of the new program's table costs the limit.
///
/// Linux counts the KERNEL's `sizeof(void *)`: `bprm_stack_limits`
/// (`fs/exec.c`) runs in `do_execveat_common` before any binfmt has looked
/// at the image, with `ptr_size = (max(argc, 1) + envc) * sizeof(void *)`,
/// so eight on a 64-bit kernel whatever ABI the caller or the new program
/// speaks. Counting four for a 32-bit process took argument lists that
/// Linux refuses with `E2BIG`.
#[test]
fn a_pointer_of_the_table_costs_the_kernels_pointer_for_every_abi() {
    use linux_object::process::Abi;
    assert_eq!(pointer_size(Abi::Linux32), size_of::<usize>());
    assert_eq!(pointer_size(Abi::Linux), size_of::<usize>());

    // Four one-byte arguments are 2 + 4 * 2 = 10 bytes of strings with
    // their NULs, and the table is 32 bytes at eight a pointer: past 30
    // for either ABI.
    let args: Vec<String> = (0..4).map(|_| String::from("a")).collect();
    for abi in [Abi::Linux32, Abi::Linux] {
        assert_eq!(
            check_arg_sizes("f", &args, &[], 30, pointer_size(abi)),
            Err(LxError::E2BIG),
            "{:?}",
            abi
        );
    }
}

/// `limit <= ptr_size` is `E2BIG` before a string is copied: a table that
/// takes the whole limit leaves no room even for the strings' NULs.
#[test]
fn a_table_that_fills_the_limit_is_e2big() {
    let args: Vec<String> = (0..4).map(|_| String::new()).collect();
    // 4 pointers = 32 bytes; the strings are 2 + 4 = 6 more.
    assert_eq!(check_arg_sizes("f", &args, &[], 38, 8), Ok(()));
    assert_eq!(check_arg_sizes("f", &args, &[], 37, 8), Err(LxError::E2BIG));
    assert_eq!(check_arg_sizes("f", &args, &[], 32, 8), Err(LxError::E2BIG));
}
