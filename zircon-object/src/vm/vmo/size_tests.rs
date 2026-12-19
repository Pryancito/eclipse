//! What a VMO says about its own size: how far a direct write may reach
//! ([`VmObject::can_write_to`]), where the stream ends
//! ([`VmObject::set_stream_size`]), whether the object may be resized at all
//! ([`VmObject::is_resizable`]), and whether anything mapped on it may ever
//! be written through ([`VmObject::has_writable_mapping`]).
use super::*;
use crate::vm::VmAddressRegion;

/// `can_write_to` is the question `zx_vmo_write` asks BEFORE it looks at the
/// caller's buffer, so it has to be exact at the last byte of the object:
/// a write that ends exactly at the end is inside, one byte further is not.
#[test]
fn a_bounded_object_can_be_written_up_to_its_last_byte_and_no_further() {
    let vmo = VmObject::new_paged(2);
    let len = vmo.len();
    assert_eq!(len, 2 * PAGE_SIZE);
    for end in [0, 1, len - 1, len] {
        assert!(
            vmo.can_write_to(end),
            "{:#x} is inside a {:#x} object",
            end,
            len,
        );
    }
    for end in [len + 1, len + PAGE_SIZE, usize::MAX] {
        assert!(
            !vmo.can_write_to(end),
            "{:#x} leaves a {:#x} object",
            end,
            len,
        );
    }
}

/// And it must agree with `grow_for_write`, which is the same question asked
/// again once the buffer has been checked: the two are documented as one
/// answer, and a `zx_vmo_write` whose range check and whose growth disagree
/// either refuses a write it should serve or serves one it should refuse.
#[test]
fn can_write_to_agrees_with_grow_for_write_on_a_bounded_object() {
    let vmo = VmObject::new_paged(2);
    let len = vmo.len();
    for end in [0, len - 1, len, len + 1, len + PAGE_SIZE] {
        assert_eq!(
            vmo.can_write_to(end),
            vmo.grow_for_write(end).is_ok(),
            "the two answers for {:#x} must be the same",
            end,
        );
    }
    // Nothing was grown: `grow_for_write` only ever grows an unbounded object.
    assert_eq!(vmo.len(), len);
}

/// An unbounded object says yes to everything, because its backing already
/// covers the whole address space. The point is that the bound is not
/// consulted at all -- an `end` far past the backing is still inside.
#[test]
fn an_unbounded_object_can_be_written_anywhere() {
    let vmo = VmObject::new_paged_with_options(false, true, 0).unwrap();
    let len = vmo.len();
    assert!(len > 1 << 40, "an unbounded object is backed to the top");
    for end in [0, PAGE_SIZE, len, len + 1, usize::MAX] {
        assert!(vmo.can_write_to(end), "{:#x} must be writable", end);
    }
}

/// Shrinking the stream has to throw the bytes past the new end away: the
/// range is `ftruncate`'s, and a later `ftruncate` back out must read as
/// zeros rather than as whatever the file held before.
#[test]
fn shrinking_the_stream_zeroes_what_it_cut_off() {
    let vmo = VmObject::new_paged(2);
    vmo.set_stream_size(2 * PAGE_SIZE).unwrap();
    vmo.write(0, &[0xAA; 64]).unwrap();

    vmo.set_stream_size(16).unwrap();
    assert_eq!(vmo.content_size(), 16);

    let mut buf = [0xFFu8; 64];
    vmo.read(0, &mut buf).unwrap();
    assert_eq!(&buf[..16], &[0xAA; 16], "the kept head must survive");
    assert_eq!(
        &buf[16..],
        &[0; 48],
        "the bytes past the new end of stream must be gone",
    );

    // And growing back exposes zeros, not the old bytes.
    vmo.set_stream_size(64).unwrap();
    assert_eq!(vmo.content_size(), 64);
    let mut buf = [0xFFu8; 64];
    vmo.read(0, &mut buf).unwrap();
    assert_eq!(&buf[16..], &[0; 48]);
}

/// A bounded object's stream may end exactly at its last byte and no
/// further, and a refused `set_stream_size` must leave the old end alone --
/// `ftruncate` past the end of a non-resizable object is `EINVAL`, and a
/// caller that saw the error keeps writing to the stream it still has.
#[test]
fn a_bounded_streams_end_stops_at_the_objects_end() {
    let vmo = VmObject::new_paged(2);
    let len = vmo.len();

    vmo.set_stream_size(len).unwrap();
    assert_eq!(vmo.content_size(), len, "exactly at the end is allowed");

    for size in [len + 1, len + PAGE_SIZE, usize::MAX] {
        assert_eq!(
            vmo.set_stream_size(size),
            Err(ZxError::OUT_OF_RANGE),
            "{:#x} is past the end of a {:#x} object",
            size,
            len,
        );
        assert_eq!(vmo.content_size(), len, "a refusal must change nothing");
    }
}

/// An unbounded object is backed to the top of the address space, so there
/// is nowhere above it to grow to: every stream end past the backing has to
/// be refused, because rounding such a length up to a whole page wraps, and
/// a wrapped length handed on would shrink the object instead of growing it.
#[test]
fn an_unbounded_streams_end_cannot_pass_the_top_of_the_address_space() {
    let vmo = VmObject::new_paged_with_options(false, true, 0).unwrap();
    let len = vmo.len();
    assert_eq!(vmo.content_size(), 0);
    vmo.set_stream_size(PAGE_SIZE).unwrap();
    assert_eq!(vmo.content_size(), PAGE_SIZE);

    for size in [len + 1, usize::MAX - 1, usize::MAX] {
        assert_eq!(
            vmo.set_stream_size(size),
            Err(ZxError::OUT_OF_RANGE),
            "{:#x} is past a backing that already ends at {:#x}",
            size,
            len,
        );
        assert_eq!(
            vmo.content_size(),
            PAGE_SIZE,
            "a refused growth must leave the stream where it was",
        );
        assert_eq!(
            vmo.len(),
            len,
            "and must not hand a wrapped length on to the backing",
        );
    }
}

/// `is_resizable` is not a field read for its own sake: it is the same
/// answer `set_len` and `create_child` give, and `ZX_VM_REQUIRE_NON_RESIZABLE`
/// maps on it. All of them must agree, in both directions.
#[test]
fn resizability_is_the_same_answer_everywhere() {
    for resizable in [false, true] {
        let vmo = VmObject::new_paged_with_resizable(resizable, 2);
        assert_eq!(vmo.is_resizable(), resizable);
        assert_eq!(
            vmo.set_len(3 * PAGE_SIZE).is_ok(),
            resizable,
            "only a resizable object may be resized (resizable={})",
            resizable,
        );
        // A resizable object may not be sliced: the slice would name a range
        // its parent can drop from under it.
        assert_eq!(
            vmo.create_slice(0, PAGE_SIZE).err(),
            if resizable {
                Some(ZxError::NOT_SUPPORTED)
            } else {
                None
            },
            "slicing must be refused exactly when resizing is allowed",
        );
    }
}

/// `has_writable_mapping` asks about the mapping's CEILING, not about the
/// flags it carries today: a read-only mapping that an `mprotect` could
/// raise to `WRITE` counts, because by the time it is raised the answer
/// would come too late. That is the distinction `F_SEAL_WRITE` needs.
#[test]
fn a_read_only_mapping_that_could_be_made_writable_counts() {
    let root = VmAddressRegion::new_root();
    let vmo = VmObject::new_paged(1);
    assert!(!vmo.has_writable_mapping(), "nothing is mapped yet");

    // `map` gives every mapping an RXW ceiling, whatever flags it asks for.
    let addr = root
        .map(None, vmo.clone(), 0, PAGE_SIZE, MMUFlags::READ)
        .unwrap();
    assert!(
        vmo.has_writable_mapping(),
        "a read-only mapping with a writable ceiling still counts",
    );

    root.unmap(addr, PAGE_SIZE).unwrap();
    assert!(
        !vmo.has_writable_mapping(),
        "an unmapped mapping is not a live one",
    );
}

/// And a mapping whose ceiling holds no `WRITE` never counts, however it is
/// mapped: `mprotect` can never raise it, so the object can never be written
/// through it.
#[test]
fn a_mapping_that_can_never_be_made_writable_does_not_count() {
    let root = VmAddressRegion::new_root();
    let vmo = VmObject::new_paged(1);
    root.map_ext(
        None,
        vmo.clone(),
        0,
        PAGE_SIZE,
        MMUFlags::READ,
        MMUFlags::READ,
        false,
        true,
        false,
    )
    .unwrap();
    assert!(!vmo.has_writable_mapping());

    // One writable ceiling anywhere is enough, though.
    root.map(None, vmo.clone(), 0, PAGE_SIZE, MMUFlags::READ)
        .unwrap();
    assert!(vmo.has_writable_mapping());
}
