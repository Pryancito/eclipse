use super::{syncobj_fd_args_check, syncobj_fd_missing_handle_errno, syncobj_fd_point, LxError};
use kernel_hal::drivers::scheme::syncobj;

/// libdrm's two shapes go through, and so does the timeline bit (bit 1,
/// alone or with the sync_file one), as `drm_syncobj_handle_to_fd_ioctl`
/// takes it; a pad and an unknown bit are EINVAL. With
/// `drm.syncobj_fd_timeline=off` the timeline bit is EINVAL again.
#[test]
fn only_pad_zero_the_sync_file_bit_and_the_timeline_bit_are_accepted() {
    assert_eq!(syncobj_fd_args_check(0, 0), Ok(()));
    assert_eq!(syncobj_fd_args_check(1, 0), Ok(()));
    assert_eq!(syncobj_fd_args_check(0, 1), Err(LxError::EINVAL));
    assert_eq!(syncobj_fd_args_check(1, 0xdead_beef), Err(LxError::EINVAL));
    // DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_TIMELINE and the import twin: bit 1.
    assert_eq!(syncobj_fd_args_check(1 << 1, 0), Ok(()));
    assert_eq!(syncobj_fd_args_check(0x3, 0), Ok(()));
    for bit in [2, 3, 8, 16, 31] {
        assert_eq!(syncobj_fd_args_check(1 << bit, 0), Err(LxError::EINVAL));
    }
    syncobj::set_fd_timeline_enabled(false);
    let off = (
        syncobj_fd_args_check(1 << 1, 0),
        syncobj_fd_args_check(0x3, 0),
    );
    let off_point = syncobj_fd_point(0, 5);
    syncobj::set_fd_timeline_enabled(true);
    assert_eq!(off, (Err(LxError::EINVAL), Err(LxError::EINVAL)));
    assert_eq!(off_point, Ok(0), "the tail is not looked at");
}

/// `drm_syncobj_handle.point` is read with the timeline bit only; a
/// non-zero one on the whole-syncobj kind is EINVAL, and the sync_file
/// kind without the timeline bit ignores it.
#[test]
fn the_point_is_read_with_the_timeline_bit_and_refused_on_the_opaque_kind() {
    assert_eq!(syncobj_fd_point(0x3, 7), Ok(7));
    assert_eq!(syncobj_fd_point(0x1, 7), Ok(0));
    assert_eq!(syncobj_fd_point(0x2, 7), Err(LxError::EINVAL));
    assert_eq!(syncobj_fd_point(0x0, 7), Err(LxError::EINVAL));
    assert_eq!(syncobj_fd_point(0x2, 0), Ok(0));
}

/// `drm_syncobj_handle_to_fd` says EINVAL, `drm_syncobj_find_fence`
/// (the sync_file export) and the import's destination lookup ENOENT.
#[test]
fn a_missing_handle_is_einval_on_the_opaque_export_and_enoent_elsewhere() {
    assert_eq!(
        syncobj_fd_missing_handle_errno(true, false),
        LxError::EINVAL
    );
    assert_eq!(syncobj_fd_missing_handle_errno(true, true), LxError::ENOENT);
    assert_eq!(
        syncobj_fd_missing_handle_errno(false, true),
        LxError::ENOENT
    );
    assert_eq!(
        syncobj_fd_missing_handle_errno(false, false),
        LxError::ENOENT
    );
}
