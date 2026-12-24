//! What a VMO refuses, and what it says about itself: the four reasons a
//! child SLICE is turned away, where a stream write may start, and the
//! questions whose answer is a list of reasons (`is_shared_object`,
//! `is_file_backed_or_borrower`).
//!
//! Every assertion here answers a mutant the suite let live. The slice path
//! had no test of its own at all: its callers always pass a whole object,
//! where every bound it checks is the same number.
use super::*;

/// A slice is refused for each reason on its own, and each reason has its own
/// answer: a size that cannot be rounded up is `OUT_OF_RANGE`, an offset that
/// is not a page boundary or a window that reaches past the parent is
/// `INVALID_ARGS`, a resizable parent is `NOT_SUPPORTED` and a parent whose
/// pages are not cached is `BAD_STATE`. A caller that cannot tell them apart
/// cannot tell "ask for less" from "never ask again".
#[test]
fn a_slice_is_refused_for_each_reason_on_its_own() {
    let vmo = VmObject::new_paged(2);
    // Rounding this up to whole pages wraps the address space.
    assert_eq!(
        vmo.create_slice(0, usize::MAX).err(),
        Some(ZxError::OUT_OF_RANGE),
        "a size that wraps when it is rounded up"
    );
    assert_eq!(
        vmo.create_slice(0x100, PAGE_SIZE).err(),
        Some(ZxError::INVALID_ARGS),
        "an offset that is not a page boundary"
    );
    assert_eq!(
        vmo.create_slice(3 * PAGE_SIZE, PAGE_SIZE).err(),
        Some(ZxError::INVALID_ARGS),
        "an offset past the end of the parent"
    );
    assert_eq!(
        vmo.create_slice(PAGE_SIZE, 2 * PAGE_SIZE).err(),
        Some(ZxError::INVALID_ARGS),
        "a window that begins inside the parent and ends past it"
    );
    // The two windows that fit exactly: the whole object, and its last page.
    assert!(
        vmo.create_slice(0, 2 * PAGE_SIZE).is_ok(),
        "the whole parent"
    );
    assert!(
        vmo.create_slice(PAGE_SIZE, PAGE_SIZE).is_ok(),
        "the last page of the parent"
    );
    // A parent that may still be resized cannot have a slice of it.
    let growable = VmObject::new_paged_with_resizable(true, 2);
    assert_eq!(
        growable.create_slice(0, PAGE_SIZE).err(),
        Some(ZxError::NOT_SUPPORTED)
    );
    // Nor one whose pages are no longer cached.
    let uncached = VmObject::new_paged(2);
    uncached.set_cache_policy(CachePolicy::Uncached).unwrap();
    assert_eq!(
        uncached.create_slice(0, PAGE_SIZE).err(),
        Some(ZxError::BAD_STATE)
    );
}

/// A stream write starts INSIDE the object: an offset at the very end has no
/// byte to write, and answering it with a write of zero bytes tells a `write`
/// loop it is making progress when it never will.
#[test]
fn a_stream_write_that_starts_at_the_end_of_the_object_is_out_of_range() {
    let vmo = VmObject::new_paged(1);
    let len = vmo.len();
    assert_eq!(
        vmo.write_stream(Some(len), &[1, 2, 3]).err(),
        Some(ZxError::OUT_OF_RANGE),
        "a write that starts where the object ends"
    );
    // The last byte of the object is still inside it, and takes one byte.
    assert_eq!(
        vmo.write_stream(Some(len - 1), &[1, 2, 3]),
        Ok((len - 1, 1))
    );
    assert_eq!(vmo.content_size(), len);
}

/// Growing a resizable object takes its content size with it while the
/// content ended where the object did; a content size that stays behind makes
/// the new space unreadable through a stream.
#[test]
fn growing_an_object_whose_content_filled_it_takes_the_content_size_along() {
    let vmo = VmObject::new_paged_with_resizable(true, 1);
    // The content fills the object, as a file of exactly one page does.
    vmo.set_stream_size(PAGE_SIZE).unwrap();
    assert_eq!(vmo.content_size(), PAGE_SIZE);
    vmo.set_len(2 * PAGE_SIZE).unwrap();
    assert_eq!(
        vmo.content_size(),
        2 * PAGE_SIZE,
        "the content ended where the object did, so it grew with it"
    );
    // Shrinking cuts the content size down to what is left.
    vmo.set_len(PAGE_SIZE).unwrap();
    assert_eq!(vmo.content_size(), PAGE_SIZE);
}

/// The committed pages of a range, many at a time: the walk stops when the
/// caller's buffer is full AND when the range ends, and says where to go on
/// from. Stopping on only one of the two either overruns the buffer or loses
/// the pages past it.
#[test]
fn asking_for_committed_pages_fills_the_buffer_and_says_where_to_go_on() {
    let vmo = VmObject::new_paged(4);
    for page in 0..4 {
        vmo.test_write(page, page as u8 + 1);
    }
    let mut out = [(0usize, 0usize, false); 2];
    let (n, next) = vmo.committed_paddrs(0, 4, &mut out);
    assert_eq!(n, 2, "the buffer holds two and the walk stopped there");
    assert_eq!(next, 2, "and it said to go on from the page after them");
    let (n, next) = vmo.committed_paddrs(next, 4, &mut out);
    assert_eq!((n, next), (2, 4), "the rest of the range, and then the end");
}

/// Two questions whose answer is a LIST of reasons: any one of them is enough.
/// A slice answers `is_shared_object` because it was marked shared on fork,
/// even though the object underneath says nothing about sharing, and a
/// contiguous object answers it because it is contiguous, with no mark at all.
#[test]
fn whether_others_can_see_an_object_is_answered_by_any_reason_on_its_own() {
    let vmo = VmObject::new_paged(2);
    let slice = vmo.create_slice(0, PAGE_SIZE).expect("slice");
    assert!(!slice.is_shared_object(), "nothing shared about it yet");
    slice.set_share_on_fork();
    assert!(
        slice.is_shared_object(),
        "marked shared on fork, which is reason enough on its own"
    );
    let contiguous = VmObject::new_contiguous(1, 12).expect("contiguous");
    assert!(
        contiguous.is_shared_object(),
        "contiguous memory is reason enough on its own"
    );
}

/// An object made with a stream size in bytes: the backing is that many bytes
/// rounded up to whole pages, so a size that is already whole pages asks for
/// exactly its own backing. Turning that away refuses every page-aligned
/// `memfd` there is.
#[test]
fn an_object_whose_size_is_already_whole_pages_gets_exactly_that_backing() {
    for size in [0, 1, PAGE_SIZE - 1, PAGE_SIZE, 2 * PAGE_SIZE] {
        let vmo = VmObject::new_paged_with_options(false, false, size)
            .unwrap_or_else(|e| panic!("a {:#x}-byte object was refused: {:?}", size, e));
        assert_eq!(vmo.content_size(), size);
        assert_eq!(vmo.len(), roundup_pages(size), "backing is whole pages");
    }
    // A size that cannot be rounded up at all is the only refusal.
    assert_eq!(
        VmObject::new_paged_with_options(false, false, usize::MAX).err(),
        Some(ZxError::OUT_OF_RANGE)
    );
}

/// A cache policy may not be set while a CHILD of this object can still read
/// its pages -- a slice is such a child, and it keeps its own view of how the
/// pages are cached.
#[test]
fn a_cache_policy_is_refused_while_a_slice_of_the_object_is_alive() {
    let vmo = VmObject::new_paged(2);
    let slice = vmo.create_slice(0, PAGE_SIZE).expect("slice");
    assert_eq!(
        vmo.set_cache_policy(CachePolicy::Uncached).err(),
        Some(ZxError::BAD_STATE),
        "a child can see the pages"
    );
    drop(slice);
    assert_eq!(vmo.set_cache_policy(CachePolicy::Uncached), Ok(()));
}

/// The runs of a range that no window covers. A window that the clamp cuts
/// down to NOTHING is not a window: counting it splits the run it sits in
/// into two, and the caller then reads the same bytes in two goes.
#[test]
fn a_window_clamped_to_nothing_does_not_split_the_run_it_sits_in() {
    // A window wholly below the range, one wholly above it, and one that
    // touches the range at a single page boundary: none of them covers a byte
    // of [4, 10).
    assert_eq!(
        unseen_runs(4, 10, &[(0, 2), (12, 16), (7, 7), (10, 12)]),
        vec![(4, 10)],
        "the range came back in pieces"
    );
    // And a window that really does cover part of it leaves the rest.
    assert_eq!(unseen_runs(4, 10, &[(6, 8)]), vec![(4, 6), (8, 10)]);
}
