use super::*;
use core::mem::{align_of, offset_of, size_of};

/// `ProcessInfo` is what `object_get_info(ZX_INFO_PROCESS)` copies into
/// the caller's buffer, so its sixteen bytes and the order of the three
/// flags are the ABI. Nothing else in the crate pinned them: every read
/// and write goes through a field name, so swapping two adjacent `bool`s
/// compiles cleanly, leaves `size_of` at sixteen, and passes the whole
/// suite while a debugger reads "has it started" out of the byte that
/// says "has it exited".
///
/// Worth spelling out here rather than deriving from today's header:
/// upstream Zircon later folded these three bools into a single `flags`
/// word, so the current `zx_info_process_t` no longer describes what this
/// kernel writes. The layout below is the earlier form, and keeping it is
/// ours alone.
///
/// The reserved tail is five bytes, and the size alone cannot say so:
/// eleven bytes of fields plus anything from one to five bytes of tail all
/// round up to the same sixteen under an alignment of eight. Its exact
/// length is held by the byte test below, whose constructor spells
/// `[0; 5]`, so shrinking the tail stops compiling rather than failing an
/// assert. What the size catches is the element type: a tail of `u16`
/// pushes the whole struct to twenty-four.
#[test]
fn zx_info_process_t_is_two_words() {
    assert_eq!(size_of::<ProcessInfo>(), 16);
    assert_eq!(align_of::<ProcessInfo>(), 8);
    assert_eq!(offset_of!(ProcessInfo, return_code), 0);

    let info = ProcessInfo::default();
    assert_eq!(info.padding1.len(), 5);
    assert!(
        info.padding1.iter().all(|&b| b == 0),
        "the reserved tail is copied to userspace, so Default has to zero it",
    );
}

#[test]
fn the_three_flags_are_started_then_exited_then_debugger_attached() {
    assert_eq!(offset_of!(ProcessInfo, started), 8);
    assert_eq!(offset_of!(ProcessInfo, has_exited), 9);
    assert_eq!(offset_of!(ProcessInfo, debugger_attached), 10);
    assert_eq!(offset_of!(ProcessInfo, padding1), 11);
}

/// The sixteen bytes read back as bytes, which is how a debugger actually
/// reads them: this notices two flags trading places even where their
/// offsets are not read one by one.
#[test]
#[allow(unsafe_code)]
fn the_sixteen_bytes_are_the_fields_that_wrote_them() {
    let info = ProcessInfo {
        return_code: -7,
        started: true,
        has_exited: false,
        debugger_attached: true,
        padding1: [0; 5],
    };
    let bytes: [u8; 16] =
        unsafe { core::ptr::read_unaligned(&info as *const _ as *const [u8; 16]) };
    assert_eq!(&bytes[0..8], &(-7i64).to_le_bytes());
    assert_eq!(&bytes[8..11], &[1, 0, 1]);
    assert_eq!(&bytes[11..16], &[0; 5]);
}
