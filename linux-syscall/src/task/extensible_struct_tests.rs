//! The `size` a caller puts beside an extensible struct says which
//! version of it they built. Three syscalls here take one, and until this
//! batch none of them read it for anything but a lower bound -- so the
//! fields past what this kernel knows were dropped in silence and the
//! call reported success.

use super::*;

/// The two version-0 sizes, and the fact that the `sched_attr` this
/// kernel defines is version 1 -- which is what makes "everything past
/// `SCHED_ATTR_SIZE_VER1`" the right thing to demand be zero.
#[test]
fn the_two_version_zero_sizes_are_the_uapi_ones() {
    assert_eq!(CLONE_ARGS_SIZE_VER0, 64);
    assert_eq!(SCHED_ATTR_SIZE_VER0, 48);
    assert_eq!(SCHED_ATTR_SIZE_VER1, 56);
    assert_eq!(size_of::<SchedAttr>(), SCHED_ATTR_SIZE_VER1);
    assert_eq!(CLONE_ARGS_SIZE_VER0 % 8, 0, "read back as eight u64");
}

/// A caller that sets a field this kernel has never heard of is asking
/// for a feature it will not get.
#[test]
fn a_tail_this_kernel_does_not_know_must_be_all_zero() {
    assert!(extensible_tail_is_empty(&[]));
    assert!(extensible_tail_is_empty(&[0; 64]));
    // Wherever the byte is.
    assert!(!extensible_tail_is_empty(&[1]));
    assert!(!extensible_tail_is_empty(&[1, 0, 0, 0]));
    assert!(!extensible_tail_is_empty(&[0, 0, 0, 1]));
    let mut middle = [0u8; 32];
    middle[17] = 0x80;
    assert!(!extensible_tail_is_empty(&middle));
}

/// `clone3`: too small is EINVAL, too big is E2BIG. The two are different
/// answers because they are different mistakes -- one is a struct that
/// cannot be a `clone_args` at all, the other a size no struct has.
#[test]
fn clone3_bounds_its_struct_at_both_ends() {
    assert_eq!(clone3_size(0), Err(LxError::EINVAL));
    assert_eq!(clone3_size(CLONE_ARGS_SIZE_VER0 - 1), Err(LxError::EINVAL));
    assert_eq!(clone3_size(CLONE_ARGS_SIZE_VER0), Ok(CLONE_ARGS_SIZE_VER0));
    assert_eq!(
        clone3_size(88),
        Ok(88),
        "a newer version is read and vetted"
    );
    assert_eq!(clone3_size(PAGE_SIZE), Ok(PAGE_SIZE));
    assert_eq!(clone3_size(PAGE_SIZE + 1), Err(LxError::E2BIG));
    assert_eq!(clone3_size(usize::MAX), Err(LxError::E2BIG));
}

/// `sched_setattr`'s ABI compatibility quirk: a zero `size` means version
/// 0, because the first users of the syscall shipped before the field was
/// defined.
#[test]
fn a_sched_attr_with_no_size_at_all_is_version_zero() {
    assert_eq!(sched_setattr_size(0), Ok(SCHED_ATTR_SIZE_VER0));
    // ...and that is the only value below the minimum that is accepted.
    assert_eq!(sched_setattr_size(1), Err(LxError::E2BIG));
    assert_eq!(
        sched_setattr_size(SCHED_ATTR_SIZE_VER0 as u32 - 1),
        Err(LxError::E2BIG)
    );
}

/// The asymmetry, pinned: `sched_setattr` answers E2BIG and
/// `sched_getattr` EINVAL for what looks like the same question. It is
/// not the same question -- `setattr` reads the size out of the struct,
/// where it describes what the caller built; `getattr` takes it as an
/// argument, where it describes the buffer.
#[test]
fn the_two_halves_of_sched_attr_refuse_a_bad_size_differently() {
    assert_eq!(sched_setattr_size(4), Err(LxError::E2BIG));
    assert_eq!(sched_getattr_size(4), Err(LxError::EINVAL));
    assert_eq!(sched_setattr_size(u32::MAX), Err(LxError::E2BIG));
    assert_eq!(sched_getattr_size(usize::MAX), Err(LxError::EINVAL));
    // And the zero quirk is `setattr`'s alone: a getattr buffer of zero
    // bytes is a buffer of zero bytes.
    assert_eq!(sched_setattr_size(0), Ok(SCHED_ATTR_SIZE_VER0));
    assert_eq!(sched_getattr_size(0), Err(LxError::EINVAL));
}

/// Both accept everything from version 0 up to a page.
#[test]
fn a_sched_attr_may_be_anything_from_version_zero_up_to_a_page() {
    for size in [SCHED_ATTR_SIZE_VER0, 56, 64, PAGE_SIZE] {
        assert_eq!(sched_setattr_size(size as u32), Ok(size), "{size}");
        assert_eq!(sched_getattr_size(size), Ok(size), "{size}");
    }
    assert_eq!(
        sched_setattr_size(PAGE_SIZE as u32 + 1),
        Err(LxError::E2BIG)
    );
    assert_eq!(sched_getattr_size(PAGE_SIZE + 1), Err(LxError::EINVAL));
}

/// A page is the bound because that is what Linux uses, and because it is
/// what keeps a caller from naming a copy the kernel then has to make.
#[test]
fn a_page_is_the_bound_for_every_one_of_them() {
    assert!(clone3_size(PAGE_SIZE).is_ok());
    assert!(sched_setattr_size(PAGE_SIZE as u32).is_ok());
    assert!(sched_getattr_size(PAGE_SIZE).is_ok());
    assert!(clone3_size(PAGE_SIZE + 1).is_err());
    assert!(sched_setattr_size(PAGE_SIZE as u32 + 1).is_err());
    assert!(sched_getattr_size(PAGE_SIZE + 1).is_err());
}
