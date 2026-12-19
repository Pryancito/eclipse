//! `drm_lease.c`'s bookkeeping: which open leased what to which open, and
//! what each end's close does to it. Out of `drm.rs` for its size ceiling;
//! `drm.rs` re-exports the functions, so nothing else moved.

use super::*;

/// One `drm_master` a `CREATE_LEASE` made: its `lessee_id` in the lessor's
/// `lessee_idr` and its `leases` idr, the object ids it may touch.
///
/// Both ends are open files, named by the address of their
/// [`DrmFileState`] as everything else the DRM core keeps per `drm_file`
/// is. The lessor's open is the `drm_master` the lease was made from: the
/// lessor master in Linux belongs to the file that became master, keeps
/// its lessees across `DROP_MASTER` and `SET_MASTER` by that same file,
/// and a different open that takes the master gets a fresh one with none.
/// The lessee is an open of its own ([`DrmFileState::for_lessee`]), so its
/// last close (after every `dup` and every `fork`ed copy is gone) is what
/// ends the lease, not the death of the process that asked for it.
pub(super) struct DrmLease {
    minor: u32,
    /// The lessor's open; 0 once it closed (`drm_master_release` revoked
    /// the lease then, and the address may name a new open later).
    lessor: usize,
    /// The lessee's own open.
    lessee: usize,
    lessee_id: u32,
    objects: Vec<u32>,
}

/// `drm_lease_create`: a lessee of the master held by the open `lessor` on
/// `minor`, whose own open is `lessee`, holding `objects`, with the lowest
/// `lessee_id` from 1 that no live lessee of that master has
/// (`idr_alloc(&lessor->lessee_idr, .., 1, 0, ..)`: a lessee whose file
/// closed gave its id back).
///
/// `None` when a lessee of this master still holds one of `objects`
/// (`_drm_has_leased`, walked in `drm_lease_create` after the list was
/// validated: EBUSY). A revoked lessee holds nothing, so what it had can be
/// leased again; a lessee whose file closed is gone.
///
/// The lease used to belong to the node, not to the master, and to outlive
/// both ends: the lessee's fd was a second descriptor of the lessor's own
/// open, so its close could not be told from the lessor's, the objects
/// stayed leased for the rest of the boot (EBUSY for every later lease of
/// them), and a successor that took the master saw, and could revoke, the
/// leases of the compositor before it.
pub fn lease_create(minor: u32, lessor: usize, lessee: usize, objects: Vec<u32>) -> Option<u32> {
    let mut state = DRM_STATE.lock();
    let mine = |l: &&DrmLease| l.minor == minor && l.lessor == lessor;
    if state
        .leases
        .iter()
        .filter(mine)
        .any(|l| l.objects.iter().any(|o| objects.contains(o)))
    {
        return None;
    }
    let mut lessee_id = 1;
    while state
        .leases
        .iter()
        .filter(mine)
        .any(|l| l.lessee_id == lessee_id)
    {
        lessee_id += 1;
    }
    state.leases.push(DrmLease {
        minor,
        lessor,
        lessee,
        lessee_id,
        objects,
    });
    Some(lessee_id)
}

/// `drm_mode_list_lessees_ioctl`'s walk: the lessee ids of the master held
/// by the open `lessor` on `minor` whose lease still holds objects
/// (`!idr_is_empty(&lessee->leases)`: an empty lease, and a revoked one,
/// is not listed), in creation order.
pub fn lessees(minor: u32, lessor: usize) -> Vec<u32> {
    DRM_STATE
        .lock()
        .leases
        .iter()
        .filter(|l| l.minor == minor && l.lessor == lessor && !l.objects.is_empty())
        .map(|l| l.lessee_id)
        .collect()
}

/// `drm_mode_revoke_lease_ioctl`: `false` when the master held by `lessor`
/// on `minor` has no lessee `lessee_id` (ENOENT); otherwise the lease loses
/// every object (`_drm_lease_revoke`) and stays until the lessee's file
/// closes, so revoking it again is a no-op. The lessee's open lives on and
/// can still issue ioctls, but names nothing any more: see
/// [`lease_objects_of`].
pub fn lease_revoke(minor: u32, lessor: usize, lessee_id: u32) -> bool {
    let mut state = DRM_STATE.lock();
    match state
        .leases
        .iter_mut()
        .find(|l| l.minor == minor && l.lessor == lessor && l.lessee_id == lessee_id)
    {
        Some(lease) => {
            lease.objects.clear();
            true
        }
        None => false,
    }
}

/// `lessee->leases` of the open `file`: `None` when it is not a lessee
/// (the owner may use every object, `drm_lease_held`), otherwise the ids
/// it holds, empty once revoked or once its lessor closed.
pub fn lease_objects_of(file: usize) -> Option<Vec<u32>> {
    DRM_STATE
        .lock()
        .leases
        .iter()
        .find(|l| l.lessee == file)
        .map(|l| l.objects.clone())
}

/// `_drm_lease_held` for one id: whether the open `file` may name `obj`.
/// Every open that is not a lessee may; a lessee only what its lease holds.
pub fn lease_holds(file: usize, obj: u32) -> bool {
    DRM_STATE
        .lock()
        .leases
        .iter()
        .find(|l| l.lessee == file)
        .map_or(true, |l| l.objects.contains(&obj))
}

/// The lease side of `drm_file_free` for the open `file`, at its last close:
///
/// - as a lessee, its `drm_master` goes (`drm_lease_destroy`): the lease is
///   removed from its lessor, its objects can be leased again and its
///   lessee id is free;
/// - as a lessor, `drm_master_release` revokes every lessee of the master
///   it held (`drm_lease_revoke`). The lessees keep their own opens, which
///   now name nothing; their records go when those opens close.
///
/// Called from [`DrmFileState`]'s `Drop`, which runs when the last `dup`
/// or inherited copy of the open file description goes, never per process.
pub(crate) fn lease_file_closed(file: usize) {
    let mut state = DRM_STATE.lock();
    state.leases.retain(|l| l.lessee != file);
    for lease in state.leases.iter_mut().filter(|l| l.lessor == file) {
        lease.objects.clear();
        lease.lessor = 0;
    }
}

/// Whether the open `file` is a lessee's, revoked or not.
pub(super) fn is_lessee(state: &DrmState, file: usize) -> bool {
    state.leases.iter().any(|l| l.lessee == file)
}

/// Whether the open `file` is a lessee whose lessor is the current master
/// of `minor`: `drm_is_current_master` for a lessee is
/// `drm_lease_owner(fpriv->master) == dev->master`.
pub(super) fn lessee_of_current_master(state: &DrmState, minor: u32, file: usize) -> bool {
    state.leases.iter().any(|l| {
        l.lessee == file
            && l.minor == minor
            && l.lessor != 0
            && state
                .masters
                .iter()
                .any(|&(m, f)| m == minor && f == l.lessor)
    })
}
