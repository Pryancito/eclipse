//! A DRM file inherited by `fork()` keeps what its creator held through it
//! when the creator exits (`file_inherit`).

use super::*;
use zcore_drivers::scheme::gem_mmap::{self, DecRef};

const PARENT: u64 = 88_401;
const CHILD: u64 = 88_402;

fn fb(id: u32, handle: u32, owner: u64) -> DrmFramebuffer {
    DrmFramebuffer {
        pixel_format: DRM_FORMAT_XRGB8888,
        id,
        driver_fb_id: None,
        gem_handle_id: handle,
        width: 1,
        height: 1,
        pitch: 4,
        phys_addr: 0x40_0000,
        size: 4096,
        layout: ScanoutLayout::Linear,
        owner,
    }
}

fn key(file: &Arc<DrmFileState>) -> usize {
    Arc::as_ptr(file) as usize
}

/// Tests 1-3: nouveau GEM. The parent's exit leaves the child's inherited
/// file its handle and framebuffer; the child's GEM_CLOSE is not NotHolder.
#[test]
fn parent_exit_keeps_an_inherited_files_nouveau_gem_and_fb() {
    let _serialised = super::test_globals::lock();
    let file = DrmFileState::new();
    let h = gem_mmap::DRIVER_HANDLE_BASE + 0xA1;
    gem_mmap::register(h, 0x40_0000, 4096, PARENT);
    file.note_handle(h, PARENT);
    gem_mmap::add_ref(h, super::KMS_FB_HOLDER);
    {
        let mut st = DRM_STATE.lock();
        st.framebuffers.push(fb(9801, h, PARENT));
        st.fb_refs.note_file(9801, key(&file));
    }

    assert_eq!(file_inherit::hand_over(PARENT, &[(file.clone(), CHILD)]), 1);
    release_process(PARENT);
    gem_mmap::release_pid(PARENT);

    assert!(gem_mmap::lookup(h).is_some(), "the child's handle keeps it");
    assert!(gem_mmap::holds(h, CHILD) && !gem_mmap::holds(h, PARENT));
    let kept = get_fb(9801).expect("the inherited fb survives the parent");
    assert_eq!(kept.owner, CHILD, "the child can present and RMFB it");
    assert!(file.holds_handle(h));

    assert_eq!(
        gem_mmap::dec_ref(h, CHILD),
        DecRef::StillReferenced(1),
        "the child's GEM_CLOSE drops a reference it holds, not NotHolder"
    );
    assert!(rmfb_for(9801, CHILD));
    assert!(gem_mmap::lookup(h).is_none(), "the last reference frees it");
}

/// Test 5 (dumb buffers) and 4: the dumb handle and its fb move to the
/// child, and go with the child's exit.
#[test]
fn parent_exit_keeps_an_inherited_files_dumb_buffer() {
    let _serialised = super::test_globals::lock();
    let file = DrmFileState::new();
    let vmo = VmObject::new_paged(1);
    let handle = GemHandle {
        id: 4801,
        size: 4096,
        phys_addr: 0,
    };
    {
        let mut st = DRM_STATE.lock();
        st.handles.push((handle, vmo.clone(), PARENT));
        st.fb_refs.note_dumb(4801, key(&file));
        st.framebuffers.push(fb(9802, 4801, PARENT));
        st.fb_backing.push((9802, vmo.clone()));
        st.fb_refs.note_file(9802, key(&file));
    }
    file_inherit::hand_over(PARENT, &[(file.clone(), CHILD)]);
    release_process(PARENT);
    assert!(get_fb(9802).is_some(), "the child's fb stays");
    assert!(
        DRM_STATE
            .lock()
            .handles
            .iter()
            .any(|(h, _, o)| h.id == 4801 && *o == CHILD),
        "and so does its dumb buffer, now the child's"
    );

    release_process(CHILD);
    assert!(get_fb(9802).is_none());
    assert_eq!(Arc::strong_count(&vmo), 1, "the last holder let go");
}

/// Test 6: a process that shared no file is released in full, as before;
/// and only the inherited file's resources move.
#[test]
fn a_process_with_no_inherited_file_still_releases_everything() {
    let _serialised = super::test_globals::lock();
    let shared = DrmFileState::new();
    let own = DrmFileState::new();
    let h_shared = gem_mmap::DRIVER_HANDLE_BASE + 0xA2;
    let h_own = gem_mmap::DRIVER_HANDLE_BASE + 0xA3;
    gem_mmap::register(h_shared, 0x40_0000, 4096, PARENT);
    gem_mmap::register(h_own, 0x41_0000, 4096, PARENT);
    shared.note_handle(h_shared, PARENT);
    own.note_handle(h_own, PARENT);
    gem_mmap::add_ref(h_own, super::KMS_FB_HOLDER);
    {
        let mut st = DRM_STATE.lock();
        st.framebuffers.push(fb(9803, h_own, PARENT));
        st.fb_refs.note_file(9803, key(&own));
    }
    // Only `shared` is still open in the child.
    file_inherit::hand_over(PARENT, &[(shared.clone(), CHILD)]);
    release_process(PARENT);
    gem_mmap::release_pid(PARENT);

    assert!(get_fb(9803).is_none(), "the parent's own fb went with it");
    assert!(gem_mmap::lookup(h_own).is_none(), "and so did its own GEM");
    assert!(gem_mmap::holds(h_shared, CHILD), "the inherited one moved");
    assert_eq!(gem_mmap::dec_ref(h_shared, CHILD), DecRef::Freed);
}

/// Syncobj tests 1, 4 and 6: a handle the file holds is usable by any
/// process sharing the file (fork, dup), and by no other file; the file's
/// last close gives it back, and only that one.
#[test]
fn a_files_syncobj_is_usable_by_every_process_sharing_it_and_no_other_file() {
    use zcore_drivers::scheme::syncobj;
    let _serialised = super::test_globals::lock();
    let file = DrmFileState::new();
    let other = DrmFileState::new();
    let h = syncobj::try_create_for(PARENT, false).expect("SYNCOBJ_CREATE");
    file.note_syncobj(h, PARENT);

    assert!(
        syncobjs_usable(&file, CHILD, &[h]),
        "the child shares the file"
    );
    assert!(
        !syncobjs_usable(&other, CHILD, &[h]),
        "another file's is ENOENT"
    );
    assert!(syncobj::signal(h), "the child signals it");

    // `dup()`: one more reference on the same open; closing a copy keeps it.
    let dup = file.clone();
    drop(file);
    assert!(
        syncobj::usable_by(PARENT, h),
        "a copy of the open is still up"
    );
    drop(dup);
    assert!(
        !syncobj::usable_by(PARENT, h),
        "the last close gave it back"
    );
    drop(other);
}

/// Syncobj tests 2, 3 and 5: the parent's exit hands the file's references,
/// created and imported, to the child; the child's last close frees them.
#[test]
fn parent_exit_hands_the_files_syncobjs_to_the_child() {
    use zcore_drivers::scheme::syncobj;
    let _serialised = super::test_globals::lock();
    let file = DrmFileState::new();
    let created = syncobj::try_create_for(PARENT, false).expect("SYNCOBJ_CREATE");
    file.note_syncobj(created, PARENT);
    // FD_TO_HANDLE of someone else's syncobj: a reference of the importer's.
    let exporter = 88_499;
    let imported = syncobj::try_create_for(exporter, false).expect("exporter's");
    assert!(syncobj::add_ref_for(PARENT, imported));
    file.note_syncobj(imported, PARENT);

    file_inherit::hand_over(PARENT, &[(file.clone(), CHILD)]);
    syncobj::release_owner(PARENT);

    for h in [created, imported] {
        assert!(syncobj::usable_by(CHILD, h), "the child keeps handle {}", h);
        assert!(syncobjs_usable(&file, CHILD, &[h]));
    }
    assert!(
        file.destroy_syncobj(created, CHILD),
        "the child's DESTROY works"
    );
    assert!(!syncobj::usable_by(CHILD, created));

    drop(file); // the child closes the last copy
    assert!(!syncobj::usable_by(CHILD, imported), "its reference went");
    assert!(
        syncobj::usable_by(exporter, imported),
        "the exporter's own reference is untouched"
    );
    syncobj::release_owner(exporter);
}

/// Every `DrmFileState` is counted while it lives, so the exit hook can
/// tell "no DRM file anywhere" (skip the search of every process's file
/// table) from "some may have been inherited".
#[test]
fn a_drm_file_is_counted_while_it_lives() {
    use core::sync::atomic::Ordering;
    let file = DrmFileState::new();
    assert!(super::file_state::LIVE_FILES.load(Ordering::Relaxed) >= 1);
    let other = DrmFileState::new();
    assert!(super::file_state::LIVE_FILES.load(Ordering::Relaxed) >= 2);
    drop((file, other));
}
