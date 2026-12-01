//! `GEM_FLINK` / `GEM_OPEN`: the global name table of `drm_gem.c`
//! (`dev->object_name_idr`), split out of `drm.rs` for the size ratchet.
//!
//! A flink name is a small integer any authenticated open of the device
//! can turn back into a handle of its own, which is why `drm-uapi.rst`
//! calls the interface insecure and points new clients at PRIME. It is
//! still what every pre-PRIME DRI2 client, the Xorg `modesetting` driver's
//! `drmModeAddFB` path on old servers and `glamor`'s pixmap sharing on a
//! single-GPU X server speak, and both ioctls were ENOTTY here.
//!
//! The rules are `drm_gem_flink_ioctl` / `drm_gem_open_ioctl`, verbatim:
//! FLINK on a handle the caller does not hold is ENOENT, a second FLINK
//! of the same object answers the name it already has, OPEN of an unknown
//! name is ENOENT, and every OPEN mints a NEW handle
//! (`drm_gem_handle_create_tail` `idr_alloc`s one per call), also for a
//! process that holds the object already. Each needs its own `GEM_CLOSE`,
//! and closing one leaves the others standing: the object is freed with
//! its LAST handle ([`object_still_held`]). OPEN used to hand a holder the
//! handle it had, so two users in one process (Mesa and libva, two
//! screens' winsys) each closing "their" handle closed the other's. The
//! name lives
//! exactly as long as the object: `drm_gem_object_handle_free` removes it
//! when the LAST handle goes, so a name is never a reference of its own.
//! Here that is [`prune_gem_names`] on the generic table after `GEM_CLOSE`
//! and at process exit, and for a nouveau object (tracked in `gem_mmap`,
//! not here) the name is dropped when its object is found gone: in the
//! `GEM_CLOSE` arm that freed it, or by the OPEN that misses it.

use super::*;
use zcore_drivers::scheme::gem_mmap;

/// What a flink name stands for.
#[derive(Clone)]
pub(super) enum GemNamed {
    /// A CREATE_DUMB / PRIME-imported object of linux-object's own table,
    /// identified by its backing VMO (every handle over the same frames
    /// shares that `Arc`, see `import_dmabuf_for`).
    Generic {
        vmo: Arc<VmObject>,
        phys_addr: u64,
        size: usize,
    },
    /// A nouveau `GEM_NEW` object, identified by its global handle.
    Driver(u32),
}

impl GemNamed {
    fn is(&self, other: &GemNamed) -> bool {
        match (self, other) {
            (GemNamed::Generic { vmo: a, .. }, GemNamed::Generic { vmo: b, .. }) => {
                Arc::ptr_eq(a, b)
            }
            (GemNamed::Driver(a), GemNamed::Driver(b)) => a == b,
            _ => false,
        }
    }
}

/// `drm_gem_flink_ioctl`: the name of `handle`, minted on the first call
/// and answered again on the next; `None` (ENOENT) for a handle the caller
/// does not hold.
pub fn gem_flink(handle: u32) -> Option<u32> {
    gem_flink_for(handle, current_pid())
}

pub(super) fn gem_flink_for(handle: u32, pid: u64) -> Option<u32> {
    // Decide what the handle is BEFORE taking `DRM_STATE`: `lookup_for`
    // takes `gem_mmap`'s own lock and logs a refusal.
    let driver =
        handle >= gem_mmap::DRIVER_HANDLE_BASE && gem_mmap::lookup_for(handle, pid).is_some();
    let mut state = DRM_STATE.lock();
    let named = if let Some((h, vmo, _)) = state
        .handles
        .iter()
        .find(|(h, _, owner)| h.id == handle && owned_by(*owner, pid))
    {
        GemNamed::Generic {
            vmo: vmo.clone(),
            phys_addr: h.phys_addr,
            size: h.size,
        }
    } else if driver {
        GemNamed::Driver(handle)
    } else {
        return None;
    };
    if let Some((name, _)) = state.names.iter().find(|(_, n)| n.is(&named)) {
        return Some(*name);
    }
    let name = state.next_name;
    state.next_name += 1;
    state.names.push((name, named));
    Some(name)
}

/// Why `GEM_OPEN` made no handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GemOpenRefusal {
    /// A name nobody minted, or whose object is gone: ENOENT.
    NoSuchName,
    /// The handle table is full (`MAX_LIVE_GEMS`) or cannot grow: ENOMEM,
    /// as `drm_gem_handle_create_tail` answers when `idr_alloc` fails.
    NoRoom,
}

/// `drm_gem_open_ioctl`: `(handle, size)` of a new handle of the caller's
/// over the object called `name`; ENOENT ([`GemOpenRefusal::NoSuchName`])
/// for a name nobody minted, or whose object is gone.
pub fn gem_open(name: u32) -> Result<(u32, u64), GemOpenRefusal> {
    gem_open_for(name, current_pid())
}

pub(super) fn gem_open_for(name: u32, pid: u64) -> Result<(u32, u64), GemOpenRefusal> {
    let named = DRM_STATE
        .lock()
        .names
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, named)| named.clone())
        .ok_or(GemOpenRefusal::NoSuchName)?;
    match named {
        GemNamed::Generic {
            vmo,
            phys_addr,
            size,
        } => {
            // Not `import_dmabuf_for`, which answers a holder's existing
            // handle: that is PRIME's rule (`drm_prime_lookup_buf_handle`),
            // and OPEN has none.
            // Every OPEN mints a handle, so a client looping on OPEN of
            // one name grew the table without bound -- the table every
            // GEM call walks, and whose infallible `push` was an
            // `alloc_error` panic when the heap ran out. The same ceiling
            // CREATE_DUMB has (`MAX_LIVE_GEMS`, which counts these handles
            // too), and `try_reserve` for the push.
            let mut state = DRM_STATE.lock();
            if state.handles.len() >= MAX_LIVE_GEMS || state.handles.try_reserve(1).is_err() {
                return Err(GemOpenRefusal::NoRoom);
            }
            let id = state.next_handle_id;
            state.next_handle_id += 1;
            let handle = GemHandle {
                id,
                size,
                phys_addr,
            };
            state.handles.push((handle, vmo, pid));
            Ok((id, size as u64))
        }
        GemNamed::Driver(handle) => {
            // As `GETFB` hands out a nouveau handle (`fb_handle`): the
            // caller's existing reference if it holds one, else a new one.
            let Some((_, size)) = gem_mmap::lookup(handle) else {
                // `nouveau_release_process` freed it behind the name.
                forget_gem_name_of_driver_handle(handle);
                return Err(GemOpenRefusal::NoSuchName);
            };
            // A reference per OPEN, the holder's too: the handle number is
            // global here and cannot be a new one, but each OPEN is still a
            // handle the caller will close, and a holder whose second OPEN
            // took no reference lost the object to the first close.
            gem_mmap::add_ref(handle, pid).ok_or(GemOpenRefusal::NoSuchName)?;
            Ok((handle, size))
        }
    }
}

/// Whether a handle still stands over the generic object `vmo`, once one
/// has been taken out of the table: `drm_gem_object_put` that is not the
/// last. Only the last handle's going frees the object in the driver
/// (`free_buffer`); `GEM_CLOSE` and process exit used to free it with
/// whichever handle went, under every other handle over the same frames
/// (an OPEN of its name, a PRIME import by another process).
pub(super) fn object_still_held(state: &DrmState, vmo: &Arc<VmObject>) -> bool {
    state
        .handles
        .iter()
        .any(|(_, held, _)| Arc::ptr_eq(held, vmo))
}

/// Of the handles a process exit just took out of the table, the ones whose
/// object goes with them: no handle left over it, and each object once.
pub(super) fn objects_to_free(
    state: &DrmState,
    doomed: &[(GemHandle, Arc<VmObject>)],
) -> Vec<GemHandle> {
    let mut out: Vec<GemHandle> = Vec::new();
    for (i, (handle, vmo)) in doomed.iter().enumerate() {
        let earlier = doomed[..i].iter().any(|(_, v)| Arc::ptr_eq(v, vmo));
        if !earlier && !object_still_held(state, vmo) {
            out.push(*handle);
        }
    }
    out
}

/// Drops every name whose generic object no handle refers to any more:
/// `drm_gem_object_handle_free`, run after the handle table shrank.
pub(super) fn prune_gem_names(state: &mut DrmState) {
    let handles = &state.handles;
    state.names.retain(|(_, named)| match named {
        GemNamed::Generic { vmo, .. } => handles.iter().any(|(_, held, _)| Arc::ptr_eq(held, vmo)),
        GemNamed::Driver(_) => true,
    });
}

/// Drops the name of nouveau object `handle`, once the object is gone
/// (`gem_mmap` no longer tracks it). `true` if it had one.
pub fn forget_gem_name_of_driver_handle(handle: u32) -> bool {
    let mut state = DRM_STATE.lock();
    let before = state.names.len();
    state
        .names
        .retain(|(_, named)| !matches!(named, GemNamed::Driver(h) if *h == handle));
    state.names.len() != before
}
