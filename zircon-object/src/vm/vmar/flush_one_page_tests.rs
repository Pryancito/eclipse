//! The flush a range change owes: one page alone, or the whole TLB.

use super::*;

/// The one page of a copy-on-write fault is flushed alone. It was a full
/// flush, a `CR3` reload that empties the whole TLB, for every write fault
/// after a `FORKCOW=flat` fork.
#[test]
fn one_changed_entry_owes_a_flush_of_that_page_alone() {
    let mut changed = Changed::default();
    assert_eq!(changed, Changed::None, "nothing changed owes nothing");
    changed.note(0x7000);
    assert_eq!(changed, Changed::One(0x7000));
    changed.note(0x8000);
    assert_eq!(changed, Changed::Many, "two entries are a full flush");
    changed.note(0x9000);
    assert_eq!(changed, Changed::Many);
}
