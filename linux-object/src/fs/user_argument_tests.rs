//! The syscall ABI hands every argument over as a raw machine word, so a
//! value that is **signed** in the uAPI arrives here with no sign left:
//! `-1` reads as `0xFFFF_FFFF_FFFF_FFFF`. Linux checks each of these for
//! a negative value and returns `EINVAL` before it touches the file.
//! Letting one through means a `pwrite` at offset 2^64 - 1 or an
//! `ftruncate` to sixteen exabytes, and the filesystem below will try to
//! honour it.

use super::*;

#[test]
fn a_negative_offset_is_refused() {
    // These are the bit patterns userspace gets from passing -1, -2 and
    // LONG_MIN as an `off_t`.
    assert!(user_offset(u64::MAX).is_err());
    assert!(user_offset(u64::MAX - 1).is_err());
    assert!(user_offset(1u64 << 63).is_err());
}

#[test]
fn a_window_that_starts_negative_is_einval_not_eoverflow() {
    // The start is checked first, and with the same errno as everywhere
    // else: `copy_file_range` with a negative offset is a bad argument,
    // not an arithmetic accident.
    assert!(matches!(user_offset_end(u64::MAX, 1), Err(LxError::EINVAL)));
    assert!(matches!(
        user_offset_end(1u64 << 63, 0),
        Err(LxError::EINVAL)
    ));
}

#[test]
fn a_window_whose_length_wraps_it_is_eoverflow() {
    // This is the case `user_offset` alone cannot see: the start is a
    // perfectly legal `off_t` and the *length* is what is hostile. Since
    // the offset is already non-negative here, a sum that wraps a `u64`
    // means a `count` with its top bit set -- the signed-argument hole
    // again, moved from the offset to the length. Linux answers EOVERFLOW,
    // a different errno on purpose: the offset was fine, the window is
    // not.
    assert!(matches!(
        user_offset_end(4096, usize::MAX),
        Err(LxError::EOVERFLOW)
    ));
    assert!(matches!(
        user_offset_end(1, usize::MAX),
        Err(LxError::EOVERFLOW)
    ));
    // Exactly no wrap is still accepted: the boundary is the wrap itself.
    assert_eq!(user_offset_end(1, usize::MAX - 1).unwrap(), u64::MAX);
}

#[test]
fn a_huge_but_finite_window_is_not_refused() {
    // Deliberately NOT stricter than Linux. `copy_file_range(.., &0, ..,
    // &0, SIZE_MAX, 0)` passes `generic_copy_file_checks`' wrap test and
    // has its count shortened to the input's size after it, so a window
    // that ends above `i64::MAX` without wrapping has to be accepted
    // here too. (`sendfile` refuses a count above `SSIZE_MAX` on its own,
    // in `rw_verify_area`; that check is `user_len`, not this one.)
    let start = i64::MAX as u64 - 4096;
    assert!(user_offset_end(start, 1 << 20).is_ok());
    assert!(user_offset_end(i64::MAX as u64, 1).is_ok());
}

#[test]
fn an_ordinary_window_comes_back_as_its_end() {
    assert_eq!(user_offset_end(0, 0).unwrap(), 0);
    assert_eq!(user_offset_end(0, 4096).unwrap(), 4096);
    assert_eq!(user_offset_end(1000, 24).unwrap(), 1024);
}

#[test]
fn the_refusal_is_einval() {
    // `pread` returning the wrong errno sends libc down a different
    // path; EBADF in particular would have a caller close the fd.
    assert!(matches!(user_offset(u64::MAX), Err(LxError::EINVAL)));
    assert!(matches!(user_len(usize::MAX), Err(LxError::EINVAL)));
}

#[test]
fn every_offset_a_file_can_really_have_is_accepted() {
    // The boundary is the sign bit, not some smaller cap: a file offset
    // is allowed all 63 bits.
    assert_eq!(user_offset(0).unwrap(), 0);
    assert_eq!(user_offset(1).unwrap(), 1);
    assert_eq!(
        user_offset(i64::MAX as u64).unwrap(),
        i64::MAX as u64,
        "the largest offset an off_t can name"
    );
    assert!(user_offset((1u64 << 63) - 1).is_ok());
}

#[test]
fn a_negative_length_is_refused() {
    assert!(user_len(usize::MAX).is_err());
    assert!(user_len(1usize << 63).is_err());
}

#[test]
fn a_zero_length_is_not_negative() {
    // `ftruncate(fd, 0)` empties a file and is the single most common
    // call; only `fallocate` treats zero as an error, and it does that
    // itself.
    assert_eq!(user_len(0).unwrap(), 0);
}

#[test]
fn every_length_a_file_can_really_have_is_accepted() {
    assert_eq!(user_len(1).unwrap(), 1);
    assert_eq!(user_len(isize::MAX as usize).unwrap(), isize::MAX as usize);
}

#[test]
fn the_two_checks_draw_the_line_in_the_same_place() {
    // One is for `u64` and the other for `usize`, and on a 64-bit target
    // they must agree, or a `pwrite` and an `ftruncate` would disagree
    // about the same number.
    for shift in 0..64u32 {
        let v = 1u64 << shift;
        assert_eq!(
            user_offset(v).is_ok(),
            user_len(v as usize).is_ok(),
            "1 << {}",
            shift
        );
    }
}

/// `rw_verify_area` for `pread`/`pwrite`: the window must end inside an
/// `loff_t`. gVisor `Pread64Test.Overflow` reads 10 bytes at `LLONG_MAX` of
/// a file that long and wants `EINVAL`; Eclipse read 0 bytes.
#[test]
fn a_positional_window_past_llong_max_is_einval() {
    use super::user_rw_window;
    assert!(matches!(
        user_rw_window(i64::MAX as u64, 10),
        Err(LxError::EINVAL)
    ));
    assert!(matches!(
        user_rw_window(i64::MAX as u64 - 10, 11),
        Err(LxError::EINVAL)
    ));
    assert_eq!(
        user_rw_window(i64::MAX as u64 - 10, 10).ok(),
        Some(i64::MAX as u64 - 10)
    );
    assert_eq!(
        user_rw_window(i64::MAX as u64, 0).ok(),
        Some(i64::MAX as u64)
    );
    assert!(
        matches!(user_rw_window(u64::MAX, 0), Err(LxError::EINVAL)),
        "negative offset"
    );
    assert!(
        matches!(user_rw_window(0, usize::MAX), Err(LxError::EINVAL)),
        "negative count"
    );
    assert_eq!(user_rw_window(4096, 4096).ok(), Some(4096));
}

/// `fstat` of a socket is `S_IFSOCK | 0777` (`sock_alloc`), of a pipe or an
/// anonymous object `0600` (gVisor `SocketTest.Permission`).
#[test]
fn a_socket_inode_is_mode_0777_and_the_other_anonymous_ones_0600() {
    use rcore_fs::vfs::FileType;
    assert_eq!(anon_metadata(FileType::Socket, 1).mode, 0o777);
    assert_eq!(anon_metadata(FileType::NamedPipe, 1).mode, 0o600);
    assert_eq!(anon_metadata(FileType::File, 1).mode, 0o600);
}
