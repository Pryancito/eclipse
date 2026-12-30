//! Flat copy-on-write fork (`flat_cow.rs`): the two sides share a frame
//! until one writes, and never see each other's writes.

use super::*;

/// The frame of `page` and whether it is shared, as `map_committed` sees it.
fn frame_of(vmo: &VmObject, page: usize) -> Option<(PhysAddr, bool)> {
    let mut out = [(0, 0, false); 1];
    let (n, _) = vmo.committed_paddrs(page, page + 1, &mut out);
    (n == 1).then(|| (out[0].1, out[0].2))
}

fn forked(pages: usize) -> (Arc<VmObject>, Arc<VmObject>) {
    let parent = VmObject::new_paged(pages);
    for page in 0..pages {
        parent.test_write(page, 10 + page as u8);
    }
    let child = parent.fork_share().expect("fork");
    (parent, child)
}

#[test]
fn a_fork_shares_every_committed_frame_and_copies_none() {
    let (parent, child) = forked(3);
    for page in 0..3 {
        let (theirs, shared) = frame_of(&parent, page).unwrap();
        assert!(shared, "page {} not shared in the parent", page);
        assert_eq!(
            frame_of(&child, page),
            Some((theirs, true)),
            "page {}",
            page
        );
        assert_eq!(child.test_read(page), 10 + page as u8);
    }
    // Not an owned frame, so `mprotect` never makes it writable in place.
    assert_eq!(parent.committed_paddr(0), None);
}

#[test]
fn neither_side_sees_the_others_writes() {
    let (parent, child) = forked(2);
    parent.test_write(0, 1);
    child.test_write(1, 2);
    assert_eq!((parent.test_read(0), child.test_read(0)), (1, 10));
    assert_eq!((parent.test_read(1), child.test_read(1)), (11, 2));
    // The writer got a frame of its own; the other side keeps the old one,
    // which nobody shares any more.
    let (p0, p0_shared) = frame_of(&parent, 0).unwrap();
    let (c0, c0_shared) = frame_of(&child, 0).unwrap();
    assert_ne!(p0, c0);
    assert!(!p0_shared && !c0_shared);
}

/// The last holder of a shared frame keeps it: a write after the other side
/// is gone copies nothing.
#[test]
fn the_last_holder_writes_into_the_frame_itself() {
    let (parent, child) = forked(1);
    let (before, _) = frame_of(&parent, 0).unwrap();
    drop(child);
    assert_eq!(frame_of(&parent, 0), Some((before, false)));
    parent.test_write(0, 5);
    assert_eq!(frame_of(&parent, 0), Some((before, false)), "copied");
    assert_eq!(parent.test_read(0), 5);
}

/// A fork of a fork shares the same frame three ways, and each side's write
/// is its own.
#[test]
fn a_fork_of_a_fork_shares_three_ways() {
    let (parent, child) = forked(1);
    let grandchild = child.fork_share().expect("second fork");
    let (frame, _) = frame_of(&parent, 0).unwrap();
    assert_eq!(frame_of(&grandchild, 0), Some((frame, true)));
    child.test_write(0, 7);
    assert_eq!(
        (
            parent.test_read(0),
            child.test_read(0),
            grandchild.test_read(0)
        ),
        (10, 7, 10)
    );
    assert_eq!(
        frame_of(&grandchild, 0),
        Some((frame, true)),
        "still the parent's too"
    );
    drop(parent);
    assert_eq!(frame_of(&grandchild, 0), Some((frame, false)));
}

/// A device must not write into the other side's page: a pin copies first.
#[test]
fn a_pin_takes_a_frame_of_its_own() {
    let (parent, child) = forked(1);
    let (shared, _) = frame_of(&parent, 0).unwrap();
    child.pin(0, PAGE_SIZE).unwrap();
    let (pinned, is_shared) = frame_of(&child, 0).unwrap();
    assert!(!is_shared);
    assert_ne!(pinned, shared);
    assert_eq!(child.test_read(0), 10);
    child.unpin(0, PAGE_SIZE).unwrap();
}

/// `zero` and a decommit on one side leave the other side's bytes alone.
#[test]
fn zero_and_decommit_reach_one_side_only() {
    let (parent, child) = forked(2);
    child.zero(0, PAGE_SIZE).unwrap();
    child.decommit(PAGE_SIZE, PAGE_SIZE).unwrap();
    assert_eq!((child.test_read(0), child.test_read(1)), (0, 0));
    assert_eq!((parent.test_read(0), parent.test_read(1)), (10, 11));
}

/// The hidden-node tree moves frames between its nodes as their own: an
/// object that shares frames is not given a child, and a fork of it does not
/// fall into the tree.
#[test]
fn an_object_that_shares_frames_gets_no_tree_child() {
    let (parent, child) = forked(1);
    assert_eq!(
        parent.create_child(false, 0, PAGE_SIZE).err(),
        Some(ZxError::NOT_SUPPORTED)
    );
    assert_eq!(
        child.create_child(false, 0, PAGE_SIZE).err(),
        Some(ZxError::NOT_SUPPORTED)
    );
}

/// What `fork_copy` refuses, a fork that shares refuses too, and the caller
/// copies the whole object instead.
#[test]
fn a_pinned_object_is_not_shared() {
    let vmo = VmObject::new_paged(1);
    vmo.test_write(0, 1);
    vmo.pin(0, PAGE_SIZE).unwrap();
    assert_eq!(vmo.fork_share().err(), Some(ZxError::NOT_SUPPORTED));
    vmo.unpin(0, PAGE_SIZE).unwrap();
}

/// Pages never touched stay uncommitted in the child, demand-zero as in the
/// parent.
#[test]
fn untouched_pages_stay_lazy() {
    let parent = VmObject::new_paged(2);
    parent.test_write(0, 3);
    let child = parent.fork_share().unwrap();
    assert!(frame_of(&child, 1).is_none());
    assert_eq!(child.test_read(1), 0);
}

/// A write that copies hands back this side's share of the old frame instead
/// of letting go of it: the other side cannot free that frame, or write into
/// it in place, while this side's entries for it are still being torn down.
#[test]
fn a_copying_write_keeps_the_old_share_until_the_caller_lets_go() {
    let frame = PhysFrame::new_user().expect("frame");
    let paddr = frame.paddr();
    let shared = frame.try_share().ok().expect("count");
    let theirs = shared.try_clone().expect("count");
    let mut ours = PageFrame::Cow(shared);
    let old = ours.unshare().expect("copy").expect("a copy was made");
    assert_ne!(ours.paddr(), paddr, "the write got a frame of its own");
    assert_eq!(old.paddr(), paddr);
    // Still two holders: the other side's count is not one yet.
    assert_eq!(theirs.count(), 2);
    drop(old);
    assert_eq!(theirs.count(), 1);
    // The last holder keeps its frame: nothing to hand back.
    let mut last = PageFrame::Cow(theirs);
    assert!(last.unshare().expect("no copy").is_none());
    assert_eq!(last.paddr(), paddr);
}

/// `/proc/<pid>/smaps` counts a page shared after a fork by how many
/// objects hold its frame, and a write makes it the writer's alone.
#[test]
fn the_holders_of_a_frame_are_counted_until_a_write_copies_it() {
    let (parent, child) = forked(2);
    assert_eq!(parent.frame_holders(0), 2);
    assert_eq!(child.frame_holders(1), 2);
    child.test_write(0, 99);
    assert_eq!(child.frame_holders(0), 1);
    assert_eq!(parent.frame_holders(0), 1);
    assert_eq!(parent.frame_holders(1), 2);
    assert_eq!(VmObject::new_paged(1).frame_holders(0), 0);
}
