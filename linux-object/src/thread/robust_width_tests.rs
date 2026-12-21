//! How wide the words of a robust list are, and the two ways a list says
//! "nothing here".
//!
//! The width is not this kernel's: it is the width of the thread that WROTE
//! the list, and the only thing that says it is the length
//! `set_robust_list` was given. Both calls take the size of their own head
//! and refuse anything else, so the number is a two-valued answer with a
//! third case -- the thread that never registered one -- and all three are
//! read at every thread exit in the system.

use super::*;
use alloc::collections::BTreeMap;

/// The two lengths, written out. A test phrased in terms of
/// [`ROBUST_LIST32_SIZE`] and `size_of::<RobustList>()` measures neither:
/// it agrees with any pair of numbers those happen to hold, and the pair is
/// uAPI -- `set_robust_list(head, 12)` is what an i386 program makes and
/// `set_robust_list(head, 24)` what a native one makes, each refused by the
/// other call.
#[test]
fn the_two_lengths_a_registered_list_can_have_are_twelve_and_twenty_four() {
    assert_eq!(ROBUST_LIST32_SIZE, 12, "three 4-byte fields");
    assert_eq!(
        core::mem::size_of::<RobustList>(),
        24,
        "three 8-byte fields"
    );
    assert_eq!(robust_word_bytes(12), Some(4), "a 32-bit thread's list");
    assert_eq!(robust_word_bytes(24), Some(8), "a native thread's list");
}

/// Any other length can only be the never-registered zero, and a list it
/// named would be walked at the wrong stride: the head's second field read
/// as the first, and an offset sign-extended at a width nobody wrote.
#[test]
fn no_other_length_names_a_list_at_all() {
    for len in [0, 1, 4, 8, 11, 13, 16, 23, 25, 48, usize::MAX] {
        assert_eq!(
            robust_word_bytes(len),
            None,
            "a list registered with {len} bytes is one no `set_robust_list` accepted"
        );
    }
}

/// A list whose first entry is zero is one that was never linked up, and
/// the walk must stop before it -- even when the head records a PENDING
/// entry, which is the only case that tells the two guards apart: with
/// nothing pending, the zero entry is also the pending entry and is skipped
/// for that reason instead.
#[test]
fn a_list_never_linked_up_still_hands_over_its_pending_entry() {
    const HEAD: usize = 0x7100_0000;
    const W: usize = core::mem::size_of::<usize>();
    const PENDING: usize = HEAD + 0x2000;
    let mem = BTreeMap::from([
        (HEAD, 0usize),
        (HEAD + W, (-16isize) as usize),
        (HEAD + 2 * W, PENDING),
    ]);
    let held = walk_robust_list(HEAD, W, |addr| mem.get(&addr).copied());
    assert_eq!(
        held,
        alloc::vec![RobustFutex {
            addr: PENDING - 16,
            pi: false
        }],
        "the entry being added is handled, and address zero is not an entry"
    );
}
