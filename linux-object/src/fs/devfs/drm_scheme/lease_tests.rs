//! `drm_lease.c`: who may lease, what a lease may hold, and the lessee
//! list the lessor sees.

use super::gl_client_sequence_tests::Client;
use super::*;
use crate::fs::devfs::kms_emu;
use alloc::vec::Vec;

fn request(ids: &[u32], flags: u32) -> DrmModeCreateLease {
    DrmModeCreateLease {
        object_ids: if ids.is_empty() {
            0
        } else {
            ids.as_ptr() as u64
        },
        object_count: ids.len() as u32,
        flags,
        lessee_id: 0,
        fd: -1,
    }
}
/// `CREATE_LEASE` as the syscall layer issues it: the lessee id, and the
/// lessee's own open, which stays in `held` as an fd that is kept open.
fn create(held: &mut Vec<Arc<dyn INode>>, c: &Client, ids: &[u32], flags: u32) -> Result<u32> {
    let (id, open) = lease(c, ids, flags)?;
    held.push(open);
    Ok(id)
}
/// `CREATE_LEASE` handing the lessee's open back to the caller.
fn lease(c: &Client, ids: &[u32], flags: u32) -> Result<(u32, Arc<dyn INode>)> {
    let mut req = request(ids, flags);
    let open = c.create_lease(&mut req)?;
    assert_eq!(req.fd, -1, "the fd is the syscall layer's to install");
    Ok((req.lessee_id, open))
}
fn get_lease(c: &Client) -> Result<(u32, Vec<u32>)> {
    let mut out = [u32::MAX; 8];
    let mut req = DrmModeGetLease {
        count_objects: out.len() as u32,
        pad: 0,
        objects_ptr: out.as_mut_ptr() as u64,
    };
    c.ioctl(DRM_IOCTL_MODE_GET_LEASE, &mut req)?;
    let n = (req.count_objects as usize).min(out.len());
    let mut ids = out[..n].to_vec();
    ids.sort_unstable();
    Ok((req.count_objects, ids))
}
fn get_crtc(c: &Client, crtc_id: u32) -> Result<usize> {
    let mut req: DrmModeGetCrtc = unsafe { core::mem::zeroed() };
    req.crtc_id = crtc_id;
    c.ioctl(DRM_IOCTL_MODE_GETCRTC, &mut req)
}
fn resources(c: &Client) -> (Vec<u32>, Vec<u32>) {
    let mut crtcs = [u32::MAX; 4];
    let mut conns = [u32::MAX; 4];
    let mut res: DrmModeCardRes = unsafe { core::mem::zeroed() };
    res.crtc_id_ptr = crtcs.as_mut_ptr() as u64;
    res.count_crtcs = 4;
    res.connector_id_ptr = conns.as_mut_ptr() as u64;
    res.count_connectors = 4;
    c.ioctl(DRM_IOCTL_MODE_GETRESOURCES, &mut res)
        .expect("GETRESOURCES");
    (
        crtcs[..res.count_crtcs.min(4) as usize].to_vec(),
        conns[..res.count_connectors.min(4) as usize].to_vec(),
    )
}
fn get_encoder(c: &Client) -> DrmModeGetEncoder {
    let mut req: DrmModeGetEncoder = unsafe { core::mem::zeroed() };
    req.encoder_id = drm::SYNTH_ENCODER_ID;
    c.ioctl(DRM_IOCTL_MODE_GETENCODER, &mut req)
        .expect("GETENCODER");
    req
}
fn set_master(c: &Client) -> Result<usize> {
    c.ioctl(DRM_IOCTL_SET_MASTER, &mut 0u8)
}
fn drop_master(c: &Client) -> Result<usize> {
    c.ioctl(DRM_IOCTL_DROP_MASTER, &mut 0u8)
}
fn list(c: &Client, room: u32, pad: u32) -> Result<(u32, alloc::vec::Vec<u32>)> {
    let mut out = [u32::MAX; 4];
    let mut req = DrmModeListLessees {
        count_lessees: room,
        pad,
        lessees_ptr: out.as_mut_ptr() as u64,
    };
    c.ioctl(DRM_IOCTL_MODE_LIST_LESSEES, &mut req)?;
    let written = out
        .iter()
        .take_while(|&&id| id != u32::MAX)
        .copied()
        .collect();
    Ok((req.count_lessees, written))
}
fn revoke(c: &Client, lessee_id: u32) -> Result<usize> {
    let mut id = lessee_id;
    c.ioctl(DRM_IOCTL_MODE_REVOKE_LEASE, &mut id)
}

/// `drm_mode_create_lease_ioctl` / `drm_mode_list_lessees_ioctl` /
/// `drm_mode_revoke_lease_ioctl` over the synthetic CRTC, connector and
/// primary plane. All three are `DRM_MASTER` (EACCES). A lease is
/// refused for a flag that is not the fd's (EINVAL), an object list
/// that cannot be read (EFAULT), an id that names nothing (ENOENT) or
/// an encoder (EINVAL), a set without a CRTC and a connector, or
/// without a plane once the lessor has universal planes (EINVAL), and
/// an id that lands in the set twice, which is what naming the primary
/// plane beside its CRTC does without universal planes (ENOSPC). Lessee
/// ids are the lowest free from 1; an object a live lessee of this
/// master still holds is EBUSY (`drm_lease_create`), once the list has
/// been looked up and validated, and a revoked lessee holds nothing, so
/// its objects can be leased again. `LIST_LESSEES` refuses `pad`, lists
/// only the lessees still holding objects, as many as fit, and answers
/// the total; `REVOKE_LEASE` empties a lessee (ENOENT for none) and
/// keeps it. Every caller, master or not, got an unrestricted fd as
/// lessee 1 for any request at all; `LIST_LESSEES` was a constant zero
/// and `REVOKE_LEASE` an unknown number; and the same CRTC went to as
/// many lessees as asked for it.
#[test]
fn a_lease_holds_what_drm_lease_lets_it_and_the_lessor_lists_and_revokes_it() {
    let _screen = kms_emu::attach(64, 16);
    // Every lessee's open stays open for the whole test.
    let mut held = Vec::new();
    // A node of its own, so the lessee ids start at 1 here.
    let master = Client::open(79);
    let client = Client::open(79);
    let (crtc, conn, plane) = (
        drm::SYNTH_CRTC_ID,
        drm::SYNTH_CONNECTOR_ID,
        drm::SYNTH_PLANE_ID,
    );
    let einval = Err(FsError::InvalidParam);
    let eacces = Err(FsError::NoPermission);
    let enospc = Err(FsError::NoDeviceSpace);

    assert_eq!(
        create(&mut held, &client, &[crtc, conn], 0),
        eacces,
        "not the master"
    );
    assert_eq!(list(&client, 4, 0), Err(FsError::NoPermission));
    assert_eq!(revoke(&client, 1), Err(FsError::NoPermission));

    assert_eq!(
        create(&mut held, &master, &[crtc, conn], 1),
        einval,
        "not an fd flag"
    );
    assert_eq!(
        create(
            &mut held,
            &master,
            &[crtc, conn],
            O_CLOEXEC | O_NONBLOCK | 0x10000
        ),
        einval
    );
    let mut unreadable = DrmModeCreateLease {
        object_ids: 0,
        object_count: 1,
        flags: 0,
        lessee_id: 0,
        fd: -1,
    };
    assert_eq!(
        master.create_lease(&mut unreadable).map(|_| ()),
        Err(FsError::BadAddress),
        "a count without a list: memdup_array_user faults"
    );
    assert_eq!(
        create(&mut held, &master, &[crtc, 4242], 0),
        Err(FsError::EntryNotFound),
        "no such object"
    );
    assert_eq!(
        create(&mut held, &master, &[crtc, conn, drm::SYNTH_ENCODER_ID], 0),
        einval,
        "an encoder cannot be leased"
    );
    assert_eq!(
        create(&mut held, &master, &[crtc], 0),
        einval,
        "no connector"
    );
    assert_eq!(
        create(&mut held, &master, &[conn, plane], 0),
        einval,
        "no CRTC"
    );
    assert_eq!(
        create(&mut held, &master, &[crtc, conn, crtc], 0),
        enospc,
        "an id twice"
    );
    assert_eq!(
        create(&mut held, &master, &[crtc, conn, plane], 0),
        enospc,
        "the CRTC brings its primary plane, so naming it too collides"
    );
    assert_eq!(
        list(&master, 4, 0),
        Ok((0, alloc::vec![])),
        "none of those made a lease"
    );

    // Leases are per master (per node here): the same CRTC leased on
    // another node is not this one's business.
    let other = Client::open(83);
    assert!(
        create(&mut held, &other, &[crtc, conn], 0).is_ok(),
        "the other node's master leases its own view of the CRTC"
    );

    assert_eq!(
        create(&mut held, &master, &[], O_CLOEXEC | O_NONBLOCK),
        Ok(1),
        "an empty lease, with the fd's own flags"
    );
    assert_eq!(create(&mut held, &master, &[crtc, conn], 0), Ok(2));
    assert_eq!(list(&master, 4, 1), Err(FsError::InvalidParam), "pad");
    assert_eq!(
        list(&master, 4, 0),
        Ok((1, alloc::vec![2])),
        "the empty lease holds nothing and is not listed"
    );
    assert_eq!(
        list(&master, 0, 0),
        Ok((1, alloc::vec![])),
        "the total, with no room to list it in"
    );
    let mut nowhere = DrmModeListLessees {
        count_lessees: 4,
        pad: 0,
        lessees_ptr: 0,
    };
    assert_eq!(
        master.ioctl(DRM_IOCTL_MODE_LIST_LESSEES, &mut nowhere),
        Err(FsError::BadAddress),
        "room but no list: put_user faults"
    );
    assert_eq!(nowhere.count_lessees, 4, "and the count is not written");

    let mut cap: [u64; 2] = [DRM_CLIENT_CAP_UNIVERSAL_PLANES, 1];
    master
        .ioctl(DRM_IOCTL_SET_CLIENT_CAP, &mut cap)
        .expect("UNIVERSAL_PLANES");
    assert_eq!(
        create(&mut held, &master, &[crtc, conn], 0),
        einval,
        "with universal planes the lease needs a plane: validated before the busy check"
    );
    // `drm_lease_create`: what lessee 2 still holds cannot be leased
    // again, after the list has been looked up and validated.
    let ebusy = Err(FsError::Busy);
    assert_eq!(
        create(&mut held, &master, &[crtc, conn, plane], 0),
        ebusy,
        "lessee 2 still holds the CRTC and the connector"
    );
    assert_eq!(
        create(&mut held, &master, &[plane, conn, crtc, 4242], 0),
        Err(FsError::EntryNotFound),
        "the list is looked up before the busy check"
    );
    assert_eq!(
        list(&master, 4, 0),
        Ok((1, alloc::vec![2])),
        "a refused lease is not recorded"
    );

    assert_eq!(
        revoke(&master, 42),
        Err(FsError::EntryNotFound),
        "no such lessee"
    );
    assert_eq!(revoke(&master, 2), Ok(0));
    assert_eq!(
        list(&master, 4, 0),
        Ok((0, alloc::vec![])),
        "revoked: empty, so not listed"
    );
    assert_eq!(
        create(&mut held, &master, &[crtc, conn, plane], 0),
        Ok(3),
        "named, not brought along; revoked, the objects are free again"
    );
    assert_eq!(list(&master, 4, 0), Ok((1, alloc::vec![3])));
    assert_eq!(list(&master, 0, 0), Ok((1, alloc::vec![])), "no room");
    assert_eq!(revoke(&master, 2), Ok(0), "the lessee is still there");
    assert_eq!(revoke(&master, 1), Ok(0), "so is the empty one");
    assert_eq!(
        create(&mut held, &master, &[plane, conn, crtc], 0),
        ebusy,
        "lessee 3 holds them now, in whatever order they are named"
    );
    assert_eq!(revoke(&master, 3), Ok(0));
    assert_eq!(
        create(&mut held, &master, &[crtc, conn, plane], 0),
        Ok(4),
        "ids are not reused while the lessees live"
    );
}

/// The lessee's open is the lease: its last close (`drm_file_free` ->
/// `drm_lease_destroy`) takes the lease out of its lessor, gives the
/// objects back and frees the lessee id, while the lessor's open stays
/// as it was. The lease used to outlive its fd for the rest of the boot,
/// so the CRTC stayed EBUSY for every later lease of it.
#[test]
fn closing_the_lessee_gives_its_objects_back_and_leaves_the_lessor_alone() {
    let _screen = kms_emu::attach(64, 16);
    let master = Client::open(88);
    let (crtc, conn) = (drm::SYNTH_CRTC_ID, drm::SYNTH_CONNECTOR_ID);

    let (id, lessee) = lease(&master, &[crtc, conn], 0).expect("a lease");
    assert_eq!(id, 1);
    assert_eq!(list(&master, 4, 0), Ok((1, alloc::vec![1])));
    assert_eq!(
        lease(&master, &[crtc, conn], 0).map(|_| ()),
        Err(FsError::Busy),
        "held while the lessee's open lives"
    );

    drop(lessee);
    assert_eq!(list(&master, 4, 0), Ok((0, alloc::vec![])), "gone");
    assert_eq!(
        revoke(&master, 1),
        Err(FsError::EntryNotFound),
        "not even an empty lessee is left"
    );
    // The lessor is untouched: still the master, still leasing.
    assert!(drm::is_master(
        88,
        Arc::as_ptr(master.file_state()) as usize
    ));
    let (again, _lessee) = lease(&master, &[crtc, conn], 0).expect("free again");
    assert_eq!(again, 1, "and the id the closed lessee had is free again");
}

/// `drm_master_release` of the lessor's open revokes its lessees
/// (`drm_lease_revoke`): their opens live on, name nothing, and are no
/// master any more; the next master leases the same objects. The lessee's
/// own close then removes what is left of it.
#[test]
fn closing_the_lessor_revokes_its_lessees_without_closing_them() {
    let _screen = kms_emu::attach(64, 16);
    let master = Client::open(89);
    let (crtc, conn) = (drm::SYNTH_CRTC_ID, drm::SYNTH_CONNECTOR_ID);
    let (_, open) = lease(&master, &[crtc, conn], 0).expect("a lease");
    let lessee = Client::of(&open);
    let lessee_file = Arc::as_ptr(lessee.file_state()) as usize;
    assert_eq!(get_crtc(&lessee, crtc), Ok(0), "its CRTC, while leased");

    drop(master);
    assert_eq!(
        drm::lease_objects_of(lessee_file),
        Some(alloc::vec![]),
        "revoked, and still a lessee"
    );
    assert_eq!(get_crtc(&lessee, crtc), Err(FsError::EntryNotFound));
    assert!(!drm::is_master(89, lessee_file), "its lessor is gone");
    assert_eq!(
        get_lease(&lessee),
        Err(FsError::NoPermission),
        "GET_LEASE is DRM_MASTER"
    );

    let successor = Client::open(89);
    assert!(drm::is_master(
        89,
        Arc::as_ptr(successor.file_state()) as usize
    ));
    assert_eq!(list(&successor, 4, 0), Ok((0, alloc::vec![])));
    let (id, _next) = lease(&successor, &[crtc, conn], 0).expect("free for the next master");
    assert_eq!(id, 1, "a fresh master numbers its own lessees");

    drop(lessee);
    drop(open);
    assert_eq!(
        drm::lease_objects_of(lessee_file),
        None,
        "gone with its open"
    );
}

/// `REVOKE_LEASE` empties the lease and keeps the lessee's open: it can
/// still issue ioctls, but none of the objects it held is there for it
/// (`_drm_lease_held`), in lookups, in `GETRESOURCES` and in `GET_LEASE`.
/// Revoking is not closing: the record stays until the open goes.
#[test]
fn a_revoked_lessee_keeps_its_open_but_can_no_longer_name_its_objects() {
    let _screen = kms_emu::attach(64, 16);
    let master = Client::open(90);
    let (crtc, conn) = (drm::SYNTH_CRTC_ID, drm::SYNTH_CONNECTOR_ID);
    let (id, open) = lease(&master, &[crtc, conn], 0).expect("a lease");
    let lessee = Client::of(&open);

    assert!(
        drm::is_master(90, Arc::as_ptr(lessee.file_state()) as usize),
        "a lessee is master while its lessor is"
    );
    assert_eq!(get_crtc(&lessee, crtc), Ok(0));
    assert_eq!(resources(&lessee), (alloc::vec![crtc], alloc::vec![conn]));
    assert_eq!(get_encoder(&lessee).possible_crtcs, 1, "its CRTC");
    // The CRTC brings its primary plane along (no universal planes).
    let mut want = alloc::vec![crtc, conn, drm::SYNTH_PLANE_ID];
    want.sort_unstable();
    assert_eq!(get_lease(&lessee), Ok((3, want)));
    assert_eq!(
        lease(&lessee, &[crtc, conn], 0).map(|_| ()),
        Err(FsError::InvalidParam),
        "no sub-leases"
    );
    assert_eq!(
        set_master(&lessee),
        Ok(0),
        "the current master already (its lessor is)"
    );
    assert_eq!(drop_master(&lessee), Err(FsError::InvalidParam));

    assert_eq!(revoke(&master, id), Ok(0));
    assert_eq!(get_crtc(&lessee, crtc), Err(FsError::EntryNotFound));
    assert_eq!(resources(&lessee), (alloc::vec![], alloc::vec![]));
    assert_eq!(get_lease(&lessee), Ok((0, alloc::vec![])));
    // The encoder is no lease object, so the lookup still answers, but the
    // CRTC it is on and the ones it can reach are no longer the lessee's.
    let enc = get_encoder(&lessee);
    assert_eq!(
        (enc.crtc_id, enc.possible_crtcs),
        (0, 0),
        "no CRTC through the encoder"
    );
    assert_eq!(
        get_encoder(&master).possible_crtcs,
        1,
        "the lessor's mask is whole"
    );
    assert_eq!(get_crtc(&master, crtc), Ok(0), "the lessor still sees it");
    assert_eq!(revoke(&master, id), Ok(0), "revoked, not closed");

    drop(lessee);
    drop(open);
    assert_eq!(revoke(&master, id), Err(FsError::EntryNotFound), "closed");
}

/// A lessor master belongs to the open that became master: a different
/// open taking the master after `DROP_MASTER` gets one with no lessees
/// (`drm_new_set_master`), may lease the same objects, and cannot list or
/// revoke the other's; the first open taking the master back finds its
/// own lessees again. The list was per node, so a successor inherited and
/// could revoke the compositor's leases.
#[test]
fn a_new_master_does_not_inherit_the_leases_of_the_one_before() {
    let _screen = kms_emu::attach(64, 16);
    let first = Client::open(91);
    let second = Client::open(91);
    let (crtc, conn) = (drm::SYNTH_CRTC_ID, drm::SYNTH_CONNECTOR_ID);
    let (id, first_lessee) = lease(&first, &[crtc, conn], 0).expect("a lease");

    assert_eq!(drop_master(&first), Ok(0));
    assert_eq!(set_master(&second), Ok(0));
    assert_eq!(
        list(&second, 4, 0),
        Ok((0, alloc::vec![])),
        "none inherited"
    );
    assert_eq!(revoke(&second, id), Err(FsError::EntryNotFound));
    let lessee = Client::of(&first_lessee);
    assert!(
        !drm::is_master(91, Arc::as_ptr(lessee.file_state()) as usize),
        "a lessee is master only while its own lessor is"
    );
    let (_, _second_lessee) =
        lease(&second, &[crtc, conn], 0).expect("another master's lessee is no conflict");

    assert_eq!(drop_master(&second), Ok(0));
    assert_eq!(set_master(&first), Ok(0));
    assert_eq!(
        list(&first, 4, 0),
        Ok((1, alloc::vec![id])),
        "its own again"
    );
    assert_eq!(set_master(&lessee), Ok(0), "its lessor is the master again");
}

/// The lease follows the open file description, not a descriptor and not
/// a process: a `dup` of the lessee's fd, or the copy a `fork`ed child
/// inherits, is the same open (one `Arc` of it here), and the lease stays
/// until the last of them closes. A parent that exits after the fork takes
/// only its own copies with it; the child, which also inherited the
/// lessor's fd, keeps both the lessor and the lease.
#[test]
fn the_lease_lasts_until_the_last_dup_or_inherited_copy_of_the_lessee_closes() {
    let _screen = kms_emu::attach(64, 16);
    let lessor: Arc<dyn INode> = Arc::new(DrmDev::new(92).open_client_dev());
    let master = Client::of(&lessor);
    let (crtc, conn) = (drm::SYNTH_CRTC_ID, drm::SYNTH_CONNECTOR_ID);
    let (id, lessee) = lease(&master, &[crtc, conn], 0).expect("a lease");
    drop(master);

    // `dup(lessee_fd)`, then the first fd closes.
    let dup = lessee.clone();
    drop(lessee);
    assert_eq!(list(&Client::of(&lessor), 4, 0), Ok((1, alloc::vec![id])));

    // `fork()`: the child inherits both fds; the parent exits.
    let child_lessor = lessor.clone();
    let child_lessee = dup.clone();
    drop(dup);
    drop(lessor);
    let child = Client::of(&child_lessor);
    assert_eq!(
        list(&child, 4, 0),
        Ok((1, alloc::vec![id])),
        "the child keeps the lease while it keeps the fd"
    );
    assert_eq!(get_crtc(&Client::of(&child_lessee), crtc), Ok(0));

    drop(child_lessee);
    assert_eq!(
        list(&child, 4, 0),
        Ok((0, alloc::vec![])),
        "the last copy closed"
    );
}

/// Making the lessee's open and recording the lease are one step: an fd
/// the syscall layer cannot install drops the open it was given, and the
/// lease goes with it; a refused lease (EBUSY) records nothing and leaves
/// no open behind. `lease_drop` used to undo the first by hand.
#[test]
fn a_lessee_whose_fd_cannot_be_installed_leaves_no_lease_behind() {
    let _screen = kms_emu::attach(64, 16);
    let master = Client::open(93);
    let (crtc, conn) = (drm::SYNTH_CRTC_ID, drm::SYNTH_CONNECTOR_ID);

    let (id, open) = lease(&master, &[crtc, conn], 0).expect("a lease");
    let file = {
        let c = Client::of(&open);
        Arc::as_ptr(c.file_state()) as usize
    };
    // `get_unused_fd_flags` / `add_file` failing: the open is dropped.
    drop(open);
    assert_eq!(drm::lease_objects_of(file), None);
    assert_eq!(list(&master, 4, 0), Ok((0, alloc::vec![])));
    assert_eq!(revoke(&master, id), Err(FsError::EntryNotFound));

    let (_, kept) = lease(&master, &[crtc, conn], 0).expect("the objects are free");
    assert_eq!(
        lease(&master, &[crtc, conn], 0).map(|_| ()),
        Err(FsError::Busy)
    );
    assert_eq!(
        list(&master, 4, 0),
        Ok((1, alloc::vec![1])),
        "only the kept one"
    );
    drop(kept);
}
