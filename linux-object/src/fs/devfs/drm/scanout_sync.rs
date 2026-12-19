//! What a scanout, `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` and `GEM_CPU_PREP`
//! wait for: the buffer's reservation (`dma_resv`) as Linux reads it, from
//! the drivers' rings and the fences userspace imported. Split out of
//! `drm.rs` for the size ceiling.

use super::*;

/// The render fences a legacy present on `fb_id` has to wait for, each as
/// `(fence landing-zone kernel VA, payload)`. Empty when there is nothing to
/// wait for: the switch is off, the fb is unknown, no driver is registered, or
/// no driver has work in flight that could be writing that buffer.
///
/// EVERY registered driver is asked, not just the primary. On a two-GPU box the
/// GPU that draws need not be the GPU that scans out -- that is exactly the
/// split this kernel runs, where the console GPU owns the panel and the compute
/// GPU renders (see the CE/P2P present path) -- so asking only the primary
/// would ask the one card that did not touch the pixels. A driver that does not
/// recognise the buffer's handle and has no channel for its owner answers
/// `None`.
///
/// Per driver, the ring of the buffer's allocator and -- as Linux, where
/// `drm_gem_plane_helper_prepare_fb` waits for the `DMA_RESV_USAGE_WRITE`
/// fences and nouveau's `EXEC` adds its fence as WRITE to every external
/// object mapped in the VM -- the ring of every process that maps it
/// ([`queued_fences`]): a buffer one process allocated and another renders
/// into (an X client drawing into a pixmap Xwayland allocated) used to be
/// scanned out without waiting for the process that wrote it.
/// `drm.scanout_fence=owner` waits for the allocator's ring alone again
/// ([`set_scanout_fence_mappers`]).
pub fn scanout_render_fence(fb_id: u32) -> Vec<(usize, u32)> {
    if !flip_fence_enabled() {
        return Vec::new();
    }
    // One lock acquisition for both, and the guard is dropped before any driver
    // call: `render_fence_for_scanout` takes the driver's own locks and may
    // append a probe to a GPU ring.
    let (fb, drivers) = {
        let state = DRM_STATE.lock();
        let Some(fb) = state.framebuffers.iter().find(|f| f.id == fb_id).copied() else {
            return Vec::new();
        };
        (fb, state.drivers.clone())
    };
    let mappers = scanout_fence_mappers();
    let mut out: Vec<(usize, u32)> = Vec::new();
    for d in drivers.iter() {
        out.extend(d.render_fence_for_scanout(fb.gem_handle_id, fb.owner));
        if mappers {
            out.extend(
                d.queued_fences(fb.gem_handle_id)
                    .into_iter()
                    .map(|f| (f.fence_va, f.payload)),
            );
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Whether a scanout waits for the ring of every process that maps the
/// buffer, not just its allocator's: see [`scanout_render_fence`]. ON by
/// default, as Linux; `drm.scanout_fence=owner` turns it off.
static SCANOUT_FENCE_MAPPERS: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(true);

/// Set for this boot from `drm.scanout_fence=` (zCore's cmdline).
pub fn set_scanout_fence_mappers(on: bool) {
    SCANOUT_FENCE_MAPPERS.store(on, Ordering::Relaxed);
}

pub fn scanout_fence_mappers() -> bool {
    SCANOUT_FENCE_MAPPERS.load(Ordering::Relaxed)
}

/// The GPU fences a blocking `GEM_CPU_PREP` on `gem_handle` would park on,
/// each as `(fence landing-zone kernel VA, payload)`, for the async pre-wait
/// in [`super::drm_scheme::DrmDev::cpu_prep_sleep`].
///
/// EVERY registered driver is asked, for the same reason
/// [`scanout_render_fence`] asks them all: on a two-GPU box the buffer's work
/// need not be on the primary. A driver that does not know the handle answers
/// with nothing.
///
/// Not gated on `flip_fence_enabled`: that hatch turns off a wait this kernel
/// added to the present path, whereas `GEM_CPU_PREP` has always blocked --
/// this only moves where it blocks.
pub fn cpu_prep_fences(gem_handle: u32, owner_pid: u64) -> Vec<(usize, u32)> {
    // The guard is dropped before any driver call: `cpu_prep_fences` takes the
    // driver's own locks and may append a probe to a GPU ring.
    let drivers = DRM_STATE.lock().drivers.clone();
    drivers
        .iter()
        .flat_map(|d| d.cpu_prep_fences(gem_handle, owner_pid))
        .collect()
}

/// The GPU work still queued on `gem_handle`, from every registered driver
/// (`DrmScheme::queued_fences`, the same fan-out as
/// [`scanout_render_fence`] and for the same two-GPU reason): what
/// `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` puts in the `sync_file` beside the
/// fences userspace imported. A dumb buffer, or a handle no driver knows,
/// has none.
pub fn queued_fences(gem_handle: u32) -> Vec<zcore_drivers::scheme::syncobj::HwFence> {
    let drivers = DRM_STATE.lock().drivers.clone();
    drivers
        .iter()
        .flat_map(|d| d.queued_fences(gem_handle))
        .collect()
}

/// The processes whose rings a wait on `gem_handle` probes, from every
/// registered driver (`DrmScheme::job_pids`): the buffer's mappers, and its
/// allocator too when `allocator`. Their jobs still held in the DRM core's
/// `EXEC` queue are on no ring yet, and the wait takes their fences as well
/// (`exec_sched::job_fences_of`). Sorted, once each.
pub fn job_pids(gem_handle: u32, allocator: bool) -> Vec<u64> {
    let drivers = DRM_STATE.lock().drivers.clone();
    let mut pids: Vec<u64> = drivers
        .iter()
        .flat_map(|d| d.job_pids(gem_handle, allocator))
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// [`job_pids`] for a scanout of `fb_id`: the buffer's allocator, whose
/// ring [`scanout_render_fence`] probes, and its mappers. Empty for an
/// unknown framebuffer, or with `drm.flip_fence` off (the same hatch as
/// the probe's).
pub fn scanout_job_pids(fb_id: u32) -> Vec<u64> {
    if !flip_fence_enabled() {
        return Vec::new();
    }
    let handle = DRM_STATE
        .lock()
        .framebuffers
        .iter()
        .find(|f| f.id == fb_id)
        .map(|f| f.gem_handle_id);
    handle.map_or_else(Vec::new, |h| job_pids(h, true))
}

/// The fences userspace imported onto the buffer behind `fb_id`
/// (`DMA_BUF_IOCTL_IMPORT_SYNC_FILE`) that a scanout of it has to wait for:
/// the writes, as `drm_gem_plane_helper_prepare_fb` takes
/// `dma_resv_get_singleton(resv, DMA_RESV_USAGE_WRITE)`. Each as `(syncobj,
/// point)`; empty for an unknown framebuffer or a buffer nobody fenced.
/// Not behind [`flip_fence_enabled`]: that hatch is about the driver's own
/// ring probes, and these are fences a client asked for by name.
pub fn scanout_resv_fences(fb_id: u32) -> Vec<(u32, u64)> {
    let phys = DRM_STATE
        .lock()
        .framebuffers
        .iter()
        .find(|f| f.id == fb_id)
        .map(|f| f.phys_addr);
    match phys {
        Some(phys) => zcore_drivers::scheme::resv::fences(phys, false),
        None => Vec::new(),
    }
}

/// Whether an atomic commit's plane that carries no `IN_FENCE_FD` waits for
/// the framebuffer's write fences before it is scanned out, as
/// `drm_gem_plane_helper_prepare_fb` makes it wait (the same wait as a
/// legacy present, `DrmDev::scanout_implicit_wait`). ON by default, as
/// Linux; `drm.atomic_implicit_sync=off` scans such a plane out at once
/// again, as before. Only reachable with `drm.atomic`, which is opt-in.
static ATOMIC_IMPLICIT_SYNC: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(true);

/// Set for this boot from `drm.atomic_implicit_sync=` (zCore's cmdline).
pub fn set_atomic_implicit_sync_enabled(on: bool) {
    ATOMIC_IMPLICIT_SYNC.store(on, Ordering::Relaxed);
}

pub fn atomic_implicit_sync_enabled() -> bool {
    ATOMIC_IMPLICIT_SYNC.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests;
