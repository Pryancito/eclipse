//! The two syncobj-fd ioctls and the `sync_file` merge, with the UABI structs
//! they decode.
//!
//! `DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD` and `..._FD_TO_HANDLE` are one function in
//! Linux (`drm_syncobj_handle_fd_ioctl`) because the two directions share the
//! flag, the errno table and the `sync_file` special case; keeping them
//! together with `SYNC_IOC_MERGE` is how the frozen prefix of each struct stays
//! next to the only code that reads it.

use super::*;

/// `struct drm_syncobj_handle` (`drm.h`), the argument of both syncobj fd
/// ioctls: `__u32 handle; __u32 flags; __s32 fd; __u32 pad;`.
///
/// These 16 bytes are the frozen prefix. The UABI struct is append-only and
/// newer kernels grew a tail, which is why `Syscall::sys_drm_syncobj_fd`
/// matches on the ioctl nr and type and never on the size it encodes -- and
/// why what has to be written down is that the prefix is these four words in
/// this order. Here rather than inside that method for the reason
/// [`SyncMergeData`] gives.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct DrmSyncobjHandle {
    pub handle: u32,
    pub flags: u32,
    pub fd: i32,
    pub pad: u32,
}

/// `struct drm_syncobj_eventfd` (`drm.h`), the argument of
/// `DRM_IOCTL_SYNCOBJ_EVENTFD`: `__u32 handle; __u32 flags; __u64 point;
/// __s32 fd; __u32 pad;`.
///
/// Here rather than inside `Syscall::sys_drm_syncobj_eventfd` for the reason
/// [`SyncMergeData`] gives.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct DrmSyncobjEventfd {
    pub(super) handle: u32,
    pub(super) flags: u32,
    pub(super) point: u64,
    pub(super) fd: i32,
    pub(super) pad: u32,
}

/// Whether `cmd` is `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` (`Some(true)`) or
/// `DMA_BUF_IOCTL_IMPORT_SYNC_FILE` (`Some(false)`), the two dma-buf ioctls
/// that need the fd table. Exact numbers: both structs are two `u32`s and
/// frozen, so the encoded size cannot move as `drm_syncobj_handle`'s did.
pub(crate) fn dma_buf_sync_file_ioctl(cmd: u32) -> Option<bool> {
    use linux_object::fs::{DMA_BUF_IOCTL_EXPORT_SYNC_FILE, DMA_BUF_IOCTL_IMPORT_SYNC_FILE};
    match cmd {
        DMA_BUF_IOCTL_EXPORT_SYNC_FILE => Some(true),
        DMA_BUF_IOCTL_IMPORT_SYNC_FILE => Some(false),
        _ => None,
    }
}

/// The one flag `SYNCOBJ_HANDLE_TO_FD` and `SYNCOBJ_FD_TO_HANDLE` know:
/// `DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE` and
/// `DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE`, bit 0 on both.
pub(super) const SYNCOBJ_FD_SYNC_FILE: u32 = 1 << 0;

/// `DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_TIMELINE` and
/// `DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_TIMELINE`, bit 1 on both: the sync_file
/// is ONE point of a timeline (`drm_syncobj_handle.point`, past the frozen
/// 16-byte prefix).
pub(super) const SYNCOBJ_FD_TIMELINE: u32 = 1 << 1;

/// What both syncobj fd ioctls refuse before looking at the handle or the
/// fd, as `drm_syncobj_handle_to_fd_ioctl` / `drm_syncobj_fd_to_handle_ioctl`
/// do: a non-zero `pad`, and a flag other than the sync_file bit and the
/// timeline bit. With `drm.syncobj_fd_timeline=off` the timeline bit is
/// EINVAL too, as it was before this tree had timeline sync_files (and as
/// it is on kernels older than the flag).
pub(crate) fn syncobj_fd_args_check(flags: u32, pad: u32) -> Result<(), LxError> {
    if pad != 0 {
        return Err(LxError::EINVAL);
    }
    let valid = if kernel_hal::drivers::scheme::syncobj::fd_timeline_enabled() {
        SYNCOBJ_FD_SYNC_FILE | SYNCOBJ_FD_TIMELINE
    } else {
        SYNCOBJ_FD_SYNC_FILE
    };
    if flags & !valid != 0 {
        return Err(LxError::EINVAL);
    }
    Ok(())
}

/// The point the request names, after [`syncobj_fd_args_check`]: `point`
/// is `drm_syncobj_handle.point` (0 for a caller whose struct ends at the
/// 16-byte prefix, as `drm_ioctl` zero-fills a short one). Linux reads it
/// only with the timeline flag, and refuses a non-zero one on the
/// whole-syncobj kind (`if (args->point) return -EINVAL`). With
/// `drm.syncobj_fd_timeline=off` it is not looked at, as before.
pub(crate) fn syncobj_fd_point(flags: u32, point: u64) -> Result<u64, LxError> {
    if !kernel_hal::drivers::scheme::syncobj::fd_timeline_enabled() {
        return Ok(0);
    }
    if flags & SYNCOBJ_FD_SYNC_FILE == 0 && point != 0 {
        return Err(LxError::EINVAL);
    }
    Ok(if flags & SYNCOBJ_FD_TIMELINE != 0 {
        point
    } else {
        0
    })
}

/// The errno for a `handle` that is not the caller's, which is how Linux's
/// three lookups answer: EINVAL from `drm_syncobj_handle_to_fd` (the
/// whole-syncobj export), ENOENT from `drm_syncobj_find_fence` (the
/// sync_file export, which used to say EINVAL here too) and from
/// `drm_syncobj_import_sync_file_fence` (the import's destination).
pub(crate) fn syncobj_fd_missing_handle_errno(handle_to_fd: bool, sync_file: bool) -> LxError {
    if handle_to_fd && !sync_file {
        LxError::EINVAL
    } else {
        LxError::ENOENT
    }
}

/// `sync_file_ioctl_merge` after the copy from userspace, on the caller's
/// fd table `proc` as process `pid`: `first` is the sync_file the ioctl was
/// issued on, `data.fd2` the other one, and `data.fence` comes back as the
/// new fd, close-on-exec, of a sync_file that is ready once both are.
///
/// Its errors, in its order: `flags` or `pad` set is EINVAL; then
/// `sync_file_fdget(fd2)`, which is empty for an fd that names no file as
/// much as for a file that is not a sync_file (a syncobj fd included), is
/// ENOENT. The first of those used to come back as the fd table's EBADF.
/// The name is cut at 31 bytes and NUL-terminated before it is used and
/// written back, as `data.name[sizeof(data.name) - 1] = '\0'` does.
pub(crate) fn sync_file_merge_op(
    proc: &LinuxProcess,
    pid: KoID,
    first: &linux_object::fs::SyncobjHandle,
    data: &mut SyncMergeData,
) -> LxResult {
    use linux_object::fs::SyncobjHandle;

    if data.flags != 0 || data.pad != 0 {
        return Err(LxError::EINVAL);
    }
    let second = proc
        .get_file_like(FileDesc::from(data.fd2 as usize))
        .map_err(|_| LxError::ENOENT)?;
    let Some(second) = second.downcast_ref::<SyncobjHandle>() else {
        return Err(LxError::ENOENT);
    };
    data.name[31] = 0;
    // ENOTTY on a syncobj fd (it has no ioctl), ENOENT when `fd2` is not
    // a sync_file; the name goes on the new fence for `FILE_INFO`.
    let merged = first.merge(second, &data.name)?;
    let fd = proc.add_file(merged)?;
    // Bounded, LOG=error-visible trace: the first merges of a boot are the
    // GLX client's second round of acquires, the step that used to fail.
    {
        static MERGE_TRACE_BUDGET: core::sync::atomic::AtomicU32 =
            core::sync::atomic::AtomicU32::new(0);
        let n = MERGE_TRACE_BUDGET.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if n < 8 {
            kernel_hal::klog_info!(
                "[drm] SYNC_IOC_MERGE #{} pid={} fd2={} -> fd={}",
                n + 1,
                pid,
                data.fd2,
                i32::from(fd),
            );
        }
    }
    data.fence = i32::from(fd);
    Ok(())
}

/// `SYNCOBJ_HANDLE_TO_FD` / `SYNCOBJ_FD_TO_HANDLE` after the argument check,
/// on the caller's fd table `proc` as process `pid`; `h.fd` (an export) or
/// `h.handle` (an import) comes back filled in.
///
/// The `_SYNC_FILE` variants (same bit on both ioctls) move a single FENCE
/// rather than the syncobj itself: export takes the fence that is current on
/// `handle` and wraps it in an fd; import gives that fence to a DIFFERENT,
/// already-existing syncobj. That is how Mesa hands completed work across a
/// process boundary (a GLX/DRI3 client and the X server exchanging frames),
/// so a GL client under Xwayland exercises this pair on paths a
/// Wayland-native client never touches. A fence here is "syncobj S reached
/// point N", so a sync_file fd is exactly that pair, and
/// `zcore_drivers::scheme::syncobj` resolves it on import (immediately when
/// already satisfied, as a recorded dependency otherwise).
///
/// The errors are the ones `drm_syncobj.c` gives, in its order:
/// - an export of a handle that is not the caller's is EINVAL for the
///   whole syncobj (`drm_syncobj_handle_to_fd`) and ENOENT for its fence
///   (`drm_syncobj_find_fence`);
/// - an import looks at the fd FIRST: one that names no file is EINVAL
///   (`fdget` / `sync_file_get_fence` come back empty; it used to be the
///   fd table's EBADF), and so is a file of the wrong kind, a syncobj fd
///   where a fence is wanted included (`sync_file_get_fence` knows only
///   sync_files; a syncobj fd used to be taken as "whatever its object
///   carries now"), or a sync_file where the object is wanted;
/// - only then the destination handle of an `IMPORT_SYNC_FILE`, ENOENT
///   when it is not the caller's (it used to be looked up first).
#[cfg(test)]
pub(crate) fn drm_syncobj_fd_op(
    proc: &LinuxProcess,
    pid: KoID,
    is_handle_to_fd: bool,
    h: &mut DrmSyncobjHandle,
) -> LxResult {
    drm_syncobj_fd_op_at(proc, pid, is_handle_to_fd, h, 0)
}

/// [`drm_syncobj_fd_op`] with the timeline point the request names
/// ([`syncobj_fd_point`]): a sync_file of that one point on export
/// (`drm_syncobj_find_fence(handle, point)`: EINVAL for a point with no
/// fence, as for a point above 0 on a syncobj that holds no chain), and
/// on import the file's fence added to the destination as a chain node
/// at `point` (`drm_syncobj_add_point`) instead of replacing its fence.
/// Point 0 is the plain kind.
pub(crate) fn drm_syncobj_fd_op_at(
    proc: &LinuxProcess,
    pid: KoID,
    is_handle_to_fd: bool,
    h: &mut DrmSyncobjHandle,
    point: u64,
) -> LxResult {
    use kernel_hal::drivers::scheme::syncobj;
    use linux_object::fs::SyncobjHandle;

    let timeline_point = point;

    let sync_file = h.flags & SYNCOBJ_FD_SYNC_FILE != 0;
    // Bounded, LOG=error-visible trace of the export/import ops NVK issues
    // during physical-device / semaphore init. This is the LAST syncobj path
    // NOT covered by `drm_scheme.rs`'s `trace_syncobj`: HANDLE_TO_FD /
    // FD_TO_HANDLE are intercepted HERE (they need the process fd table),
    // before the inode `io_control` those traces live in. An export->import
    // round-trip is exactly how Mesa auto-detects a syncobj's EXTERNAL-handle
    // features, the one detection step we could never see. `opaque` =
    // OPAQUE_FD whole-syncobj share; `sync_file` = single-fence transfer.
    {
        static SYNCOBJ_FD_TRACE_BUDGET: core::sync::atomic::AtomicU32 =
            core::sync::atomic::AtomicU32::new(0);
        let n = SYNCOBJ_FD_TRACE_BUDGET.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if n < 32 {
            kernel_hal::klog_info!(
                "[drm] SYNCOBJ_{} #{} pid={} handle={} fd={} flags={:#x} ({})",
                if is_handle_to_fd {
                    "HANDLE_TO_FD"
                } else {
                    "FD_TO_HANDLE"
                },
                n + 1,
                pid,
                h.handle,
                h.fd,
                h.flags,
                if sync_file { "sync_file" } else { "opaque" },
            );
        }
    }
    if is_handle_to_fd {
        // `h.handle` is one of the CALLER'S syncobjs (`drm_syncobj_find`):
        // another process's is not there.
        if !syncobj::usable_by(pid, h.handle) {
            let errno = syncobj_fd_missing_handle_errno(true, sync_file);
            warn!(
                "[drm] SYNCOBJ_HANDLE_TO_FD{} {:?}: handle={} is not a live syncobj of pid {}",
                if sync_file { "(EXPORT_SYNC_FILE)" } else { "" },
                errno,
                h.handle,
                pid
            );
            return Err(errno);
        }
        if sync_file {
            // The file gets the FENCE the syncobj carries now, as a syncobj
            // of its own (`export_fence`), never a live reading of the
            // source: a RESET of the source, or its re-arm by the next
            // submit, must not take the fence away from a sync_file already
            // exported (Mesa resets a binary semaphore in the same call that
            // exports its SYNC_FD). The file owns the carrier's one reference
            // and `destroy`s it on close (Drop on SyncobjHandle).
            if point != 0
                && (syncobj::without_fence(&[h.handle], Some(&[point])).is_some()
                    || syncobj::chain_refuses(&[h.handle], &[point]).is_some())
            {
                warn!(
                    "[drm] SYNCOBJ_HANDLE_TO_FD(EXPORT_SYNC_FILE|TIMELINE) EINVAL: handle={} has no fence for point {}",
                    h.handle, point
                );
                return Err(LxError::EINVAL);
            }
            let Some(carrier) = syncobj::export_fence_at(h.handle, point) else {
                warn!(
                    "[drm] SYNCOBJ_HANDLE_TO_FD(EXPORT_SYNC_FILE) ENOENT: handle={} went away",
                    h.handle
                );
                return Err(LxError::ENOENT);
            };
            let new_fd = match proc.add_file(SyncobjHandle::new_sync_file(carrier, 1)) {
                Ok(fd) => fd,
                Err(e) => {
                    let _ = syncobj::destroy(carrier);
                    return Err(e);
                }
            };
            h.fd = i32::from(new_fd);
            return Ok(());
        }
        // Fd holds a syncobj ref so SYNCOBJ_DESTROY cannot free it while
        // the exported fd is still live (Drop on SyncobjHandle dec_refs).
        if !syncobj::add_ref(h.handle) {
            return Err(LxError::EINVAL);
        }
        let new_fd = match proc.add_file(SyncobjHandle::new(h.handle)) {
            Ok(fd) => fd,
            Err(e) => {
                warn!("[drm] SYNCOBJ_HANDLE_TO_FD add_file {:?}", e);
                let _ = syncobj::destroy(h.handle);
                return Err(e);
            }
        };
        h.fd = i32::from(new_fd);
        return Ok(());
    }
    // FD_TO_HANDLE: the fd first. `fdget` (opaque) and `sync_file_get_fence`
    // (import) answer an fd that names nothing with EINVAL, as they do a
    // file of another kind.
    let target = proc
        .get_file_like(FileDesc::from(h.fd as usize))
        .map_err(|_| {
            warn!(
                "[drm] SYNCOBJ_FD_TO_HANDLE EINVAL: fd={} is not in the fd table",
                h.fd
            );
            LxError::EINVAL
        })?;
    let file = target
        .downcast_ref::<SyncobjHandle>()
        .ok_or(LxError::EINVAL)?;
    if sync_file {
        // Only a sync_file carries a fence to import; a syncobj fd is the
        // object, and `sync_file_get_fence` has nothing to give for it.
        let Some(point) = file.sync_file_point else {
            warn!(
                "[drm] SYNCOBJ_FD_TO_HANDLE(IMPORT_SYNC_FILE) EINVAL: fd={} is a syncobj fd, not a sync_file",
                h.fd
            );
            return Err(LxError::EINVAL);
        };
        // The DESTINATION must already exist and be the caller's (Linux does
        // not create one for this variant): `drm_syncobj_find`, ENOENT.
        if !syncobj::usable_by(pid, h.handle) {
            let errno = syncobj_fd_missing_handle_errno(false, true);
            warn!(
                "[drm] SYNCOBJ_FD_TO_HANDLE(IMPORT_SYNC_FILE) {:?}: handle={} is not a live syncobj of pid {}",
                errno, h.handle, pid
            );
            return Err(errno);
        }
        let imported = if timeline_point != 0 {
            syncobj::transfer(h.handle, timeline_point, file.handle, point)
        } else {
            syncobj::import_snapshot(h.handle, file.handle, point)
        };
        if !imported {
            warn!(
                "[drm] SYNCOBJ_FD_TO_HANDLE(IMPORT_SYNC_FILE) EINVAL: dst handle={} or src handle={} not live",
                h.handle, file.handle
            );
            return Err(LxError::EINVAL);
        }
        return Ok(());
    }
    if file.sync_file_point.is_some() {
        // A sync_file fd imported WITHOUT the flag would alias the two
        // objects (the importer would signal the exporter's syncobj)
        // instead of copying one fence. Linux rejects the mismatch
        // (`f_op != &drm_syncobj_file_fops`); so do we, loudly, because
        // silently aliasing them produces fences that appear to signal
        // early, the worst failure to debug from a frame that merely
        // looks wrong.
        warn!(
            "[drm] SYNCOBJ_FD_TO_HANDLE EINVAL: fd={} is a sync_file, not a syncobj \
             (missing IMPORT_SYNC_FILE flag)",
            h.fd
        );
        return Err(LxError::EINVAL);
    }
    // The importer gets a reference of its own (Linux: a new handle in its
    // table), so its later DESTROY frees only that.
    let Some(handle) = file.import_opaque(pid) else {
        warn!(
            "[drm] SYNCOBJ_FD_TO_HANDLE EINVAL: fd={} names syncobj handle={} that no longer exists",
            h.fd, file.handle
        );
        return Err(LxError::EINVAL);
    };
    h.handle = handle;
    Ok(())
}

/// Whether `SYNCOBJ_EVENTFD` by `pid` through `drm_file` may arm a waiter on
/// `handle` (`drm_syncobj_find` in that file's table): what
/// `linux_object::fs::devfs::drm::syncobjs_usable` says for the file, the
/// caller's own handles when no DRM file is known. It asked the caller's pid
/// alone, so a process sharing the file after `fork` got ENOENT for the
/// handles the file holds, while every other syncobj ioctl took them.
pub(super) fn eventfd_handle_usable(
    drm_file: Option<&linux_object::fs::devfs::drm::DrmFileState>,
    pid: u64,
    handle: u32,
) -> bool {
    match drm_file {
        Some(file) => linux_object::fs::devfs::drm::syncobjs_usable(file, pid, &[handle]),
        None => kernel_hal::drivers::scheme::syncobj::usable_by(pid, handle),
    }
}

// Moved out of `file.rs` unchanged (size ceiling, see `xtask/src/tamano.rs`):
// the eventfd arm lives next to `DrmSyncobjEventfd`, the struct it decodes.
impl Syscall<'_> {
    /// `SYNCOBJ_EVENTFD` (`drm.h`, core DRM): signal an eventfd when syncobj
    /// `handle` reaches `point`. Needs the eventfd from the process fd table
    /// (like the FD ioctls above), so it is dispatched here, not in the DRM
    /// inode's `io_control`; the waiter table and delivery live in
    /// [`linux_object::fs::register_syncobj_eventfd`]. This is the wait side of
    /// wlroots' `linux-drm-syncobj-v1` explicit sync. Gated on the same
    /// `nvidia.nouveau_uapi` opt-in as the rest of the syncobj ioctls.
    pub(super) fn sys_drm_syncobj_eventfd(
        &self,
        request: usize,
        arg1: usize,
        drm_file: Option<Arc<linux_object::fs::devfs::drm::DrmFileState>>,
    ) -> Result<Option<usize>, LxError> {
        // NR + type only; the encoded struct size is not part of the match.
        // Both halves of the pair come from the dispatch table `sys_ioctl`
        // already decided with: a second copy written out here would refuse
        // in silence -- `Ok(None)`, which falls through to nouveau dispatch --
        // anything the table had let in. The byte count in that table is the
        // size of `DrmSyncobjEventfd`, which is what this method parses;
        // `drm_ioctl_layout_tests` holds the two together.
        let (eventfd_nr, eventfd_min) = linux_object::fs::devfs::drm_scheme::nr::SYNCOBJ_EVENTFD;
        if !linux_object::fs::devfs::drm_scheme::is_drm_ioctl_nr(
            request as u32,
            eventfd_nr,
            eventfd_min,
        ) {
            return Ok(None);
        }
        if !kernel_hal::drivers::nouveau_uapi_enabled() {
            return Ok(None);
        }

        let ptr = UserInPtr::<DrmSyncobjEventfd>::from(arg1);
        let req = match ptr.read() {
            Ok(r) => r,
            Err(e) => {
                warn!(
                    "[drm] SYNCOBJ_EVENTFD read(args @ {:#x}) EFAULT: {:?}",
                    arg1, e
                );
                return Err(e.into());
            }
        };
        // WAIT_AVAILABLE: fire when EXEC has attached a fence covering `point`,
        // even if the GPU has not written the landing zone yet. Same bit as
        // SYNCOBJ_WAIT; NVK's WAIT_PENDING / explicit-sync path uses it.
        const WAIT_AVAILABLE: u32 = 1 << 2;
        let wait_available = req.flags & WAIT_AVAILABLE != 0;
        // Argument validation first, exactly where `drm_syncobj_eventfd_ioctl`
        // does it: an unknown flag bit or a non-zero pad is EINVAL before the
        // handle is ever looked up. WAIT_AVAILABLE is the only flag core DRM
        // defines for this ioctl.
        if req.flags & !WAIT_AVAILABLE != 0 || req.pad != 0 {
            return Err(LxError::EINVAL);
        }
        // Resolve both preconditions up front so the trace below can report the
        // EXACT reason, then apply them in order.
        // ...and it must be the caller's own (`drm_syncobj_find` in the
        // caller's file): another process's handle is ENOENT.
        // The DRM file's handle table, as every other syncobj ioctl asks
        // since the per-file tables: a handle the file holds for a process
        // sharing it (`fork`, `SCM_RIGHTS`) is the caller's too.
        let live =
            eventfd_handle_usable(drm_file.as_deref(), self.zircon_process().id(), req.handle);
        // The target must be an eventfd: delivery is a `write` of 1, which for
        // any other FileLike would mean something else entirely.
        let proc = self.linux_process();
        let ev = proc.get_file_like(FileDesc::from(req.fd as usize));
        let is_eventfd = ev
            .as_ref()
            .ok()
            .map(|e| e.downcast_ref::<linux_object::fs::EventFd>().is_some())
            .unwrap_or(false);
        let outcome = if !live {
            "ENOENT: handle not a live syncobj"
        } else if ev.is_err() {
            "EBADF: fd not in the process fd table"
        } else if !is_eventfd {
            "EINVAL: fd is not an eventfd"
        } else {
            "OK: waiter armed"
        };
        // Bounded, ERROR-level (always console-visible, same as `einval-hunt`)
        // trace of the first 32 arm attempts. klog_info did not surface on the
        // rig's console; the `einval-hunt` error! line does, so match it.
        // The `einval-hunt` sees SYNCOBJ_EVENTFD fail but not WHY, and this is
        // the compositor's explicit-sync WAIT: wlroots arms one per
        // GPU-client frame to learn when the client's render fence has landed.
        // If it fails, the compositor never waits on that fence and may sample
        // the client's dma-buf MID-RENDER -- block-structured garbage on a GPU
        // client (vkcube) while the compositor's own CPU-blit surfaces stay
        // clean. Bounded because a per-frame console storm has wedged spinlocks
        // before (see the EXEC-failure dedup in nouveau_uapi.rs).
        {
            static ARM_TRACE_BUDGET: core::sync::atomic::AtomicU32 =
                core::sync::atomic::AtomicU32::new(0);
            if ARM_TRACE_BUDGET.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 32 {
                error!(
                    "[drm] SYNCOBJ_EVENTFD pid={} handle={} point={} fd={} live_syncobj={} is_eventfd={} -> {}",
                    self.zircon_process().id(),
                    req.handle,
                    req.point,
                    req.fd,
                    live,
                    is_eventfd,
                    outcome,
                );
            }
        }
        if !live {
            // ENOENT, not EINVAL. `drm_syncobj_eventfd_ioctl` returns `-ENOENT`
            // when `drm_syncobj_find` misses, and wlroots does not just tolerate
            // that errno -- it DEPENDS on it. Its support probe calls this ioctl
            // with a deliberately impossible request, `{handle = 0, flags = 0,
            // point = 0, fd = -1}`, and concludes the kernel implements
            // SYNCOBJ_EVENTFD only if the failure is exactly ENOENT (a kernel
            // without the ioctl answers EINVAL/ENOTTY). Answering EINVAL made
            // us look like that older kernel, so wlroots switched
            // `linux-drm-syncobj-v1` off and every GPU client fell back to
            // implicit sync. The probe is visible in the boot log as the
            // `handle=0 point=0 fd=-1` arm attempt, which is why it is worth
            // saying out loud that a handle of 0 here is not a bug in the
            // caller -- it is the caller asking us a question.
            return Err(LxError::ENOENT);
        }
        let ev = ev?;
        if !is_eventfd {
            return Err(LxError::EINVAL);
        }
        // The waiter holds this Arc, so the eventfd stays alive until delivered.
        linux_object::fs::register_syncobj_eventfd(req.handle, req.point, ev, wait_available);
        Ok(Some(0))
    }
}

/// `SYNC_IOC_MERGE` is `_IOWR('>', 3, struct sync_merge_data)`: type `'>'`
/// (0x3e), nr 3, 48 bytes. Matched on type and nr, like the DRM syncobj fd
/// ioctls: the struct is UABI-frozen, and a size-pinned constant is how this
/// tree has lost ioctls before.
pub(crate) fn is_sync_ioc_merge(cmd: u32) -> bool {
    (cmd >> 8) & 0xff == 0x3e && cmd & 0xff == 3
}

/// `struct sync_merge_data` (`<linux/sync_file.h>`), what `SYNC_IOC_MERGE`
/// reads and writes back: `char name[32]; __s32 fd2; __s32 fence;
/// __u32 flags; __u32 pad;`.
///
/// It lives here, and not inside `Syscall::sys_sync_file_merge` where it was
/// declared, because the order of these fields is the ABI and a struct local
/// to a function body cannot be named by a test. The layout is pinned in
/// `drm_ioctl_layout_tests`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SyncMergeData {
    /// The name Linux gives the merged fence, cut at 31 bytes and
    /// NUL-terminated by `sync_file_merge_op` before it is used and written
    /// back, as `data.name[sizeof(data.name) - 1] = '\0'` does.
    pub name: [u8; 32],
    pub fd2: i32,
    pub fence: i32,
    pub flags: u32,
    pub pad: u32,
}
