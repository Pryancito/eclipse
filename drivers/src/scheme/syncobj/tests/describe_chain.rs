//! `/proc/stalls` names what a GPU wait waits on ([`describe_chain`]).

use super::*;

/// A wait on an import whose source has nothing in flight: the line says
/// which object should have reached which point, and what that object is.
#[test]
fn a_stalled_import_names_its_source_and_where_the_source_is() {
    let _g = test_lock();
    arm_hooks();
    let up = create(false);
    let dst = create(false);
    assert!(import_snapshot(dst, up, 1));
    let line = describe_chain(dst, 3);
    assert!(
        line.starts_with(&alloc::format!("{:#x}:binary@0", dst)),
        "{}",
        line
    );
    assert!(
        line.contains(&alloc::format!("link(1<-{:#x}>=1 [{:#x}:binary@0", up, up)),
        "{}",
        line
    );
    assert!(!line.contains("fence("), "nothing in flight: {}", line);
}

/// A fence in flight is shown with its point and channel; an unknown handle
/// says so rather than nothing.
#[test]
fn a_fence_in_flight_and_a_gone_handle_are_named() {
    let _g = test_lock();
    arm_hooks();
    let h = create(false);
    let zone = Landing::new();
    assert!(attach_hw_fence(h, 3, zone.va(), 0, 1, 7, false));
    let line = describe_chain(h, 1);
    assert!(line.contains("fence(3@ctx7"), "{}", line);
    assert_eq!(describe_chain(0xdead_0000, 1), "0xdead0000:gone");
}
