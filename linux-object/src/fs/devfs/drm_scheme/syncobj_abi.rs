//! The core DRM sync-object ioctl ABI (`drm.h`): ioctl numbers, the
//! `#[repr(C)]` request structs and their flags, plus the throttled log line
//! for a failed WAIT. Split out of `drm_scheme.rs` (size ceiling, see
//! `xtask/src/tamano.rs`) unchanged; the dispatch arms stay there.

// DRM sync objects (`drm.h`): core, driver-independent -- their nr range
// (0xBF-0xCF) sits ABOVE `DRM_COMMAND_END` (0xA0), unlike driver-private
// ioctls, so unlike e.g. the nouveau-uAPI numbers these are never offset by
// `DRM_COMMAND_BASE`. See `zcore_drivers::scheme::syncobj` for the actual
// state (lives in `drivers` so a driver's own submission path, e.g.
// `NvidiaGpu`'s nouveau-uAPI `EXEC`, can signal one directly).
pub(super) const fn drm_iowr_core(nr: u32, size: usize) -> u32 {
    (3u32 << 30) | (0x64u32 << 8) | (nr & 0xff) | (((size as u32) & 0x3fff) << 16)
}
pub(super) const DRM_IOCTL_SYNCOBJ_CREATE: u32 =
    drm_iowr_core(0xBF, core::mem::size_of::<DrmSyncobjCreate>());
pub(super) const DRM_IOCTL_SYNCOBJ_DESTROY: u32 =
    drm_iowr_core(0xC0, core::mem::size_of::<DrmSyncobjDestroy>());
// 0xC1/0xC2 (HANDLE_TO_FD/FD_TO_HANDLE): NOT dispatched here -- like
// PRIME_HANDLE_TO_FD/FD_TO_HANDLE above, they need process fd table access
// this inode-level `io_control` doesn't have, so `linux-syscall`'s
// `sys_ioctl` intercepts them before they ever reach this match (see
// `sys_drm_syncobj_fd` there, and `linux_object::fs::SyncobjHandle`'s
// module doc for what "export" means given the syncobj table is a single
// global handle space, not per-process).
pub(super) const DRM_IOCTL_SYNCOBJ_WAIT: u32 =
    drm_iowr_core(0xC3, core::mem::size_of::<DrmSyncobjWait>());
pub(super) const DRM_IOCTL_SYNCOBJ_RESET: u32 =
    drm_iowr_core(0xC4, core::mem::size_of::<DrmSyncobjArray>());
pub(super) const DRM_IOCTL_SYNCOBJ_SIGNAL: u32 =
    drm_iowr_core(0xC5, core::mem::size_of::<DrmSyncobjArray>());
pub(super) const DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT: u32 =
    drm_iowr_core(0xCA, core::mem::size_of::<DrmSyncobjTimelineWait>());
pub(super) const DRM_IOCTL_SYNCOBJ_QUERY: u32 =
    drm_iowr_core(0xCB, core::mem::size_of::<DrmSyncobjTimelineArray>());
pub(super) const DRM_IOCTL_SYNCOBJ_TRANSFER: u32 =
    drm_iowr_core(0xCC, core::mem::size_of::<DrmSyncobjTransfer>());
pub(super) const DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL: u32 =
    drm_iowr_core(0xCD, core::mem::size_of::<DrmSyncobjTimelineArray>());
// The 2023 kernel fence-deadline feature APPENDED a `__u64 deadline_nsec` to
// BOTH wait structs (drm_syncobj_wait 32->40, drm_syncobj_timeline_wait 40->48),
// used only when DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE is set. Because the ioctl
// NUMBER encodes the struct size, a newer libdrm (Alpine's 2.4.134, what Mesa
// 26.1.6 links) sends 0xC028_64C3 / 0xC030_64CA, while an older one (QEMU's)
// sends 0xC020_64C3 / 0xC028_64CA. We must accept BOTH sizes: the deadline field
// sits AFTER every field the wait arm reads (handles..first_signaled), so
// parsing the shorter, pre-deadline layout is correct for either -- we just
// never read the optional hint. Pinning to only the 32/40 sizes is exactly what
// silently dropped NVK's `vk_drm_syncobj_get_type` CPU_WAIT probe on real
// hardware (its wait fell through to the driver, so Mesa never set
// VK_SYNC_FEATURE_CPU_WAIT and the first timeline VkSemaphore walked off
// `supported_sync_types` -- the libvulkan_nouveau.so+0x9cc48 NULL deref).
pub(super) const DRM_IOCTL_SYNCOBJ_WAIT_DEADLINE: u32 =
    drm_iowr_core(0xC3, core::mem::size_of::<DrmSyncobjWait>() + 8);
pub(super) const DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT_DEADLINE: u32 =
    drm_iowr_core(0xCA, core::mem::size_of::<DrmSyncobjTimelineWait>() + 8);
// 0xCF (EVENTFD): needs the eventfd from the process fd table, so -- like
// HANDLE_TO_FD/FD_TO_HANDLE above -- it is intercepted in `linux-syscall`'s
// `sys_ioctl` before reaching this match (see `sys_drm_syncobj_eventfd`).

#[repr(C)]
pub(super) struct DrmSyncobjCreate {
    pub(super) handle: u32,
    pub(super) flags: u32,
}
pub(super) const DRM_SYNCOBJ_CREATE_SIGNALED: u32 = 1 << 0;

#[repr(C)]
pub(super) struct DrmSyncobjDestroy {
    pub(super) handle: u32,
    pub(super) pad: u32,
}

// EXACT `drm.h` layout: `struct drm_syncobj_wait` is 32 bytes and has been
// UABI-frozen since 2017. A trailing `deadline_nsec: u64` used to sit here that
// does NOT exist in the real ABI -- it made `size_of` 40, so the ioctl number
// `drm_iowr_core(0xC3, size_of::<..>())` computed 0xC028_64C3 while libdrm sends
// 0xC020_64C3 (size 32). The exact-`u32` match arm therefore NEVER fired for
// Mesa's `drmSyncobjWait`: it fell through to the driver dispatch, hit no
// nouveau NR, and returned ENOSYS -- which NVK collapses into
// VK_ERROR_DEVICE_LOST. That was every GL client (glxgears AND
// eglgears_wayland) dying at its first submit-sync while the EXEC itself
// succeeded. The size guards below now pin these two.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct DrmSyncobjWait {
    pub(super) handles: u64,
    pub(super) timeout_nsec: i64,
    pub(super) count_handles: u32,
    pub(super) flags: u32,
    pub(super) first_signaled: u32,
    #[allow(dead_code)]
    pub(super) pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct DrmSyncobjTimelineWait {
    pub(super) handles: u64,
    pub(super) points: u64,
    pub(super) timeout_nsec: i64,
    pub(super) count_handles: u32,
    pub(super) flags: u32,
    pub(super) first_signaled: u32,
    #[allow(dead_code)]
    pub(super) pad: u32,
}
pub(super) const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL: u32 = 1 << 0;
pub(super) const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT: u32 = 1 << 1;
pub(super) const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE: u32 = 1 << 2;
/// A scheduling hint (`dma_fence_set_deadline`) carried by the 40-byte forms
/// of the wait structs; accepted, as Linux does, and not acted on.
pub(super) const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE: u32 = 1 << 3;
pub(super) const DRM_SYNCOBJ_QUERY_FLAGS_LAST_SUBMITTED: u32 = 1 << 0;

/// Throttled visibility for syncobj WAIT failures: they return to Mesa as
/// bare errnos with no log of their own, which on real hardware left a
/// vkCreateDevice -13 whose console named no failing ioctl at all. One line
/// per distinct (kind, first handle, flavor); identical repeats collapse so
/// a retry loop (libdrm retries EAGAIN) cannot own the UART.
pub(super) fn syncobj_wait_klog(timeline: bool, handles: &[u32], kind: &'static str) {
    use core::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(u64::MAX);
    let first = handles.first().copied().unwrap_or(0);
    let sig = (kind.as_ptr() as u64) ^ ((first as u64) << 1) ^ ((timeline as u64) << 63);
    if LAST.swap(sig, Ordering::Relaxed) != sig {
        // error!, not warn!: the rig boots LOG=error, and a syncobj WAIT
        // failure is exactly the invisible client death this line exists to
        // name (dedup above keeps it storm-proof).
        log::error!(
            "[drm] SYNCOBJ_{}WAIT -> {}: {} handle(s), first={:#x} (identical repeats suppressed)",
            if timeline { "TIMELINE_" } else { "" },
            kind,
            handles.len(),
            first
        );
    }
}

#[repr(C)]
pub(super) struct DrmSyncobjArray {
    pub(super) handles: u64,
    pub(super) count_handles: u32,
    pub(super) pad: u32,
}

#[repr(C)]
pub(super) struct DrmSyncobjTimelineArray {
    pub(super) handles: u64,
    pub(super) points: u64,
    pub(super) count_handles: u32,
    pub(super) flags: u32,
}

// EXACT `drm.h` layout: `struct drm_syncobj_transfer` (32 bytes). Copies the
// fence at `src_handle`@`src_point` onto `dst_handle`@`dst_point`.
#[repr(C)]
pub(super) struct DrmSyncobjTransfer {
    pub(super) src_handle: u32,
    pub(super) dst_handle: u32,
    pub(super) src_point: u64,
    pub(super) dst_point: u64,
    pub(super) flags: u32,
    pub(super) pad: u32,
}
