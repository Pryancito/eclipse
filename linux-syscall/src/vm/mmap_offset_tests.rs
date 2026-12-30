//! `mmap`'s sixth argument is a raw machine word that userspace chooses,
//! and this kernel carries it in bytes into the page cache, where it is
//! added to the mapping length. An offset that is not page-aligned, or one
//! whose sum with the length does not fit, has to be refused at the door:
//! below this point the addition either panics the kernel or wraps, and the
//! wrap is the worse of the two -- it makes a window the cache does not
//! cover look like one it does.

use super::validate_mmap_offset;
use linux_object::error::LxError;

const PAGE: usize = 4096;

#[test]
fn a_page_aligned_offset_is_accepted_and_comes_back_unchanged() {
    for off in [0u64, 4096, 8192, 1 << 20, 1 << 32] {
        assert_eq!(
            validate_mmap_offset(off, PAGE, false).unwrap(),
            off as usize,
            "offset {:#x} should be accepted verbatim",
            off
        );
    }
}

#[test]
fn an_unaligned_offset_is_einval() {
    // Linux checks this before it looks at anything else:
    // `if (off & ~PAGE_MASK) return -EINVAL;`.
    // 2048 and 6144 are in the list on purpose: they are aligned to half
    // a page, so a check written against the wrong constant still passes
    // every other case here.
    for off in [1u64, 511, 2048, 4095, 4097, 6144, 8191, u64::MAX] {
        assert_eq!(
            validate_mmap_offset(off, PAGE, false),
            Err(LxError::EINVAL),
            "offset {:#x} is not page-aligned and must be EINVAL",
            off
        );
    }
}

#[test]
fn an_unaligned_offset_is_einval_for_an_anonymous_mapping_too() {
    // The man page says `fd` and `offset` are ignored with MAP_ANONYMOUS,
    // and they are -- but Linux still rejects an unaligned one, because the
    // check is in the syscall entry, above the flag. Nothing that runs on
    // Linux can trip over this.
    assert_eq!(validate_mmap_offset(4097, PAGE, true), Err(LxError::EINVAL));
}

#[test]
fn the_offset_that_wrapped_the_page_cache_is_eoverflow() {
    // The reachable one:
    //   mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, 0xFFFFFFFFFFFFF000)
    // Page-aligned, so the only check that existed let it through, and
    // `offset + len` in `inode_cache_vmo` wraps to exactly 0.
    let offset = u64::MAX - PAGE as u64 + 1;
    assert_eq!(offset % PAGE as u64, 0, "the offset under test is aligned");
    assert_eq!(
        (offset as usize).wrapping_add(PAGE),
        0,
        "this is the offset whose sum wraps to zero"
    );
    assert_eq!(
        validate_mmap_offset(offset, PAGE, false),
        Err(LxError::EOVERFLOW)
    );
}

#[test]
fn the_largest_sum_that_still_fits_is_accepted() {
    // The boundary is exact: `offset + len == usize::MAX + 1` overflows,
    // `offset + len == usize::MAX` does not -- but `usize::MAX` is not
    // page-aligned, so the last acceptable offset for a one-page mapping is
    // two pages below the wrap.
    let last_ok = (usize::MAX - 2 * PAGE + 1) as u64;
    assert_eq!(last_ok % PAGE as u64, 0);
    assert!(validate_mmap_offset(last_ok, PAGE, false).is_ok());
    assert_eq!(
        validate_mmap_offset(last_ok + PAGE as u64, PAGE, false),
        Err(LxError::EOVERFLOW),
        "one page further and the sum no longer fits"
    );
}

#[test]
fn the_overflow_depends_on_the_length_not_just_the_offset() {
    // The same offset is fine for a small mapping and not for a big one:
    // the check is about the window, not about how large the offset looks.
    // Sixteen pages below the wrap, so the window may be fifteen pages
    // long but not sixteen.
    let offset = (usize::MAX - 16 * PAGE + 1) as u64;
    assert_eq!(offset % PAGE as u64, 0);
    assert!(validate_mmap_offset(offset, PAGE, false).is_ok());
    assert!(validate_mmap_offset(offset, 15 * PAGE, false).is_ok());
    assert_eq!(
        validate_mmap_offset(offset, 16 * PAGE, false),
        Err(LxError::EOVERFLOW)
    );
}

#[test]
fn an_anonymous_mapping_keeps_an_offset_linux_would_keep() {
    // Linux's overflow check is in page units, so a huge *aligned* offset
    // survives it; with MAP_ANONYMOUS the offset is then ignored outright
    // and nothing ever adds it to anything. Rejecting it here would fail a
    // call Linux accepts, so the overflow rule is the file-backed path's
    // alone.
    let offset = u64::MAX - PAGE as u64 + 1;
    assert_eq!(
        validate_mmap_offset(offset, PAGE, true).unwrap(),
        offset as usize
    );
}

#[test]
fn the_file_backed_length_never_underflows() {
    use super::file_map_len;
    // The ordinary case: the VMO covers the whole window.
    assert_eq!(file_map_len(2 * PAGE, 8 * PAGE, 0), 2 * PAGE);
    assert_eq!(file_map_len(2 * PAGE, 8 * PAGE, 6 * PAGE), 2 * PAGE);
    // Mapping partly past the end of the file: only the head is backed.
    assert_eq!(file_map_len(4 * PAGE, 8 * PAGE, 6 * PAGE), 2 * PAGE);
    // The offset sits exactly at, or beyond, the end of the VMO. A plain
    // subtraction underflows here; the answer has to be "nothing".
    assert_eq!(file_map_len(PAGE, 8 * PAGE, 8 * PAGE), 0);
    assert_eq!(file_map_len(PAGE, 8 * PAGE, 9 * PAGE), 0);
    assert_eq!(file_map_len(PAGE, 0, usize::MAX), 0);
}

#[test]
fn a_zero_offset_is_always_fine() {
    // What every anonymous mapping and almost every file mapping passes.
    assert_eq!(validate_mmap_offset(0, 0, false).unwrap(), 0);
    assert_eq!(validate_mmap_offset(0, usize::MAX, false).unwrap(), 0);
    assert_eq!(validate_mmap_offset(0, PAGE, true).unwrap(), 0);
}

/// gVisor's `MapLastPositivePage`, `MapFirstNegativePage` and
/// `MapSecondToLastNegativePage`: a window of a regular file that ends past
/// `LLONG_MAX` is `EOVERFLOW`, though its sum does not wrap; a character
/// device keeps the whole unsigned range.
#[test]
fn a_regular_file_ends_at_llong_max() {
    use rcore_fs::vfs::FileType;
    let last = (i64::MAX as usize) & !(PAGE - 1);
    let first_negative = i64::MIN as u64 as usize;
    let second_to_last_negative = (-(2 * PAGE as i64)) as u64 as usize;
    for offset in [last, first_negative, second_to_last_negative] {
        assert_eq!(
            super::file_mmap_ok(FileType::File, offset, PAGE),
            Err(LxError::EOVERFLOW),
            "{offset:#x}"
        );
        assert_eq!(
            super::file_mmap_ok(FileType::CharDevice, offset, PAGE),
            Ok(())
        );
    }
    assert_eq!(
        super::file_mmap_ok(FileType::File, last - PAGE, PAGE),
        Ok(())
    );
}
