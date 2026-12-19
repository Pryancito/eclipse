use super::*;
use zcore_drivers::scheme::gem_mmap::{self, DecRef};

const CLIENT: u64 = 88_201;

/// Register a nouveau GEM object the way `GEM_NEW` does: one holder, its
/// creator.
fn gem_new(handle: u32, pid: u64) {
    gem_mmap::register(handle, 0x40_0000, 4096, pid);
}

/// The regression, end to end and in the compositor's own order:
/// `ADDFB2`, then `GEM_CLOSE`. The close must NOT be the last reference,
/// because the framebuffer holds one.
#[test]
fn addfb2_then_gem_close_leaves_the_framebuffer_backed() {
    let _serialised = super::test_globals::lock();
    let handle = gem_mmap::DRIVER_HANDLE_BASE + 0x81;
    gem_new(handle, CLIENT);

    let fb_id = create_fb(handle, 1, 1, 4).expect("ADDFB2 over a nouveau GEM object");

    // The client lets go of its handle, exactly as wlroots does the
    // instant ADDFB2 returns. Before the fb took a reference this was the
    // last one: the memory went back to the RM and the fb went with it.
    assert_eq!(
        gem_mmap::dec_ref(handle, CLIENT),
        DecRef::StillReferenced(1),
        "the framebuffer's own reference must outlive the client's handle",
    );
    assert!(
        gem_mmap::lookup(handle).is_some(),
        "the GEM object must still be alive for the fb to scan out",
    );

    // And the framebuffer is still there to be presented -- this is the
    // ENOENT storm, reduced to one assertion.
    assert_ne!(
        present_now_checked(fb_id, 1, None),
        Err(PresentError::NoSuchFb),
        "SETCRTC would have answered ENOENT for the rest of the session",
    );

    // RMFB is what finally releases it, as on Linux.
    assert!(rmfb(fb_id));
    assert!(
        gem_mmap::lookup(handle).is_none(),
        "RMFB dropped the last reference, so the object is freed",
    );
}

/// The reference is the framebuffer's, not the creating process's: it has
/// to survive that process's exit sweep, or a buffer still being scanned
/// out is freed under the compositor.
#[test]
fn the_framebuffers_reference_belongs_to_no_process() {
    let _serialised = super::test_globals::lock();
    let handle = gem_mmap::DRIVER_HANDLE_BASE + 0x82;
    gem_new(handle, CLIENT);
    let fb_id = create_fb(handle, 1, 1, 4).expect("ADDFB2 over a nouveau GEM object");

    // Everything the client held goes; the fb's reference is not the
    // client's to give up.
    gem_mmap::release_pid(CLIENT);
    assert!(
        gem_mmap::lookup(handle).is_some(),
        "a process exit must not free memory a framebuffer still names",
    );

    assert!(rmfb(fb_id));
    assert!(gem_mmap::lookup(handle).is_none());
}

/// Two framebuffers over one buffer take two references, and it takes both
/// `RMFB`s to free it. A compositor really does this -- one fb per
/// modifier/format it tests a buffer with.
#[test]
fn each_framebuffer_takes_its_own_reference() {
    let _serialised = super::test_globals::lock();
    let handle = gem_mmap::DRIVER_HANDLE_BASE + 0x83;
    gem_new(handle, CLIENT);
    let a = create_fb(handle, 1, 1, 4).expect("first ADDFB2");
    let b = create_fb(handle, 1, 1, 4).expect("second ADDFB2");
    assert_ne!(a, b);

    assert_eq!(
        gem_mmap::dec_ref(handle, CLIENT),
        DecRef::StillReferenced(2)
    );
    assert!(rmfb(a));
    assert!(
        gem_mmap::lookup(handle).is_some(),
        "the second framebuffer still names this memory",
    );
    assert!(rmfb(b));
    assert!(gem_mmap::lookup(handle).is_none());
}

/// A dumb buffer is not tracked in `gem_mmap` at all, and must not be
/// touched by any of this: its reference is the `Arc<VmObject>` in
/// `fb_backing`, and `gem_close_keeps_a_framebuffer_and_its_memory_alive`
/// owns that half of the contract.
#[test]
fn a_dumb_buffer_framebuffer_takes_no_gem_reference() {
    let _serialised = super::test_globals::lock();
    let low = 4242; // below DRIVER_HANDLE_BASE: a CREATE_DUMB handle
    assert!(gem_mmap::lookup(low).is_none());
    assert_eq!(
        gem_mmap::lookup_for_and_add_ref(low, CLIENT, super::KMS_FB_HOLDER),
        None,
        "dumb handles are backed by their VMO Arc, not the nouveau table",
    );
    assert!(gem_mmap::lookup(low).is_none());
}


/// A failed ADDFB2 must give back the GEM reference it acquired before
/// validating the dimensions, rather than pinning an unusable object forever.
#[test]
fn rejected_framebuffer_releases_its_temporary_gem_reference() {
    let _serialised = super::test_globals::lock();
    let handle = gem_mmap::DRIVER_HANDLE_BASE + 0x84;
    gem_new(handle, CLIENT);

    assert!(create_fb(handle, 128, 128, 512).is_none());
    assert_eq!(
        gem_mmap::ref_count(handle),
        Some(1),
        "only the creator's reference should remain after ADDFB2 rejects the size",
    );
    assert_eq!(gem_mmap::dec_ref(handle, CLIENT), DecRef::Freed);
}


/// An in-flight present owns a separate GEM reference: RMFB may remove the
/// framebuffer concurrently, but must not free its source until the scanout
/// snapshot is dropped.
#[test]
fn scanout_snapshot_keeps_nouveau_gem_alive_after_rmfb() {
    let _serialised = super::test_globals::lock();
    let handle = gem_mmap::DRIVER_HANDLE_BASE + 0x85;
    gem_new(handle, CLIENT);
    let fb_id = create_fb(handle, 1, 1, 4).expect("ADDFB2 over a nouveau GEM object");

    let (_fb, _vmo, scanout_ref) =
        snapshot_fb_for_present(fb_id).expect("framebuffer snapshot");
    assert!(scanout_ref.is_some());
    assert_eq!(
        gem_mmap::ref_count(handle),
        Some(3),
        "creator, framebuffer, and in-flight scanout must each hold a reference",
    );

    assert!(rmfb(fb_id));
    assert_eq!(
        gem_mmap::ref_count(handle),
        Some(2),
        "RMFB drops only the framebuffer's reference; scanout still reads this GEM",
    );
    assert!(gem_mmap::lookup(handle).is_some());

    drop(scanout_ref);
    assert_eq!(gem_mmap::ref_count(handle), Some(1));
    assert_eq!(gem_mmap::dec_ref(handle, CLIENT), DecRef::Freed);
}

/// If the GEM disappeared unexpectedly while its framebuffer record remains,
/// snapshotting must fail closed instead of returning a raw physical address
/// with no lifetime protection.
#[test]
fn scanout_snapshot_refuses_untracked_nouveau_gem() {
    let _serialised = super::test_globals::lock();
    let handle = gem_mmap::DRIVER_HANDLE_BASE + 0x86;
    gem_new(handle, CLIENT);
    let fb_id = create_fb(handle, 1, 1, 4).expect("ADDFB2 over a nouveau GEM object");

    assert_eq!(gem_mmap::dec_ref(handle, KMS_FB_HOLDER), DecRef::StillReferenced(1));
    // Simulate an out-of-band loss of the framebuffer's table entry by
    // dropping the creator's final reference before the stale FB is retired.
    assert_eq!(gem_mmap::dec_ref(handle, CLIENT), DecRef::Freed);
    assert!(snapshot_fb_for_present(fb_id).is_none());
    assert!(rmfb(fb_id));
}
