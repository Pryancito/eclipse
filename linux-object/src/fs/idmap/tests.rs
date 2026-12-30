//! Idmapped mounts: the two directions of the mapping, a mount that shows
//! the ids through it, and what may be idmapped.

use super::*;
use crate::fs::flagged_fs::wrap_fs;
use crate::fs::mount_state::MountState;
use rcore_fs::vfs::FileType;
use rcore_fs_ramfs::RamFS;

/// A namespace under the machine's whose ids `first..first+count` are the
/// kernel ids `lower..`, both maps.
fn ns(first: u32, lower: u32, count: u32) -> Arc<UserNamespace> {
    let init = UserNamespace::initial();
    let ns = UserNamespace::new_child(&init, 0, 0).unwrap();
    let line = alloc::format!("{} {} {}\n", first, lower, count);
    for kind in [IdKind::Uid, IdKind::Gid] {
        ns.write_map(kind, &line, &init, (0, 0), true, true)
            .unwrap();
    }
    ns
}

fn idmap(first: u32, lower: u32, count: u32) -> Arc<MntIdmap> {
    Arc::new(MntIdmap {
        map: ns(first, lower, count),
        fs: UserNamespace::initial(),
    })
}

#[test]
fn a_file_id_is_shown_through_the_map_and_stored_back() {
    // `get_userns_fd(10000, 0, 10000)`: what the filesystem has as 10005
    // the mount shows as 5, and the other way.
    let m = idmap(10000, 0, 10000);
    assert_eq!(m.to_vfs(IdKind::Uid, 10005), Some(5));
    assert_eq!(m.from_vfs(IdKind::Uid, 5), Some(10005));
    // `get_userns_fd(0, 10000, 10000)`: the filesystem's 0 shows as 10000.
    let m = idmap(0, 10000, 10000);
    assert_eq!(m.to_vfs(IdKind::Gid, 0), Some(10000));
    assert_eq!(m.from_vfs(IdKind::Gid, 10000), Some(0));
}

#[test]
fn an_id_the_map_leaves_out_shows_as_overflow_and_cannot_be_stored() {
    let m = idmap(0, 10000, 10000);
    assert_eq!(m.shown(IdKind::Uid, 20000), INVALID_VFS_ID);
    assert_eq!(m.from_vfs(IdKind::Uid, 5), None);
    let now = Metadata {
        uid: 20000,
        gid: 0,
        ..blank()
    };
    // A change of something else leaves the unmapped owner alone...
    let wanted = m.show(now.clone());
    assert_eq!(m.store(&wanted, &now), Ok((20000, 0)));
    // ...an owner it cannot store is EOVERFLOW.
    let mut wanted = wanted;
    wanted.uid = 5;
    assert_eq!(m.store(&wanted, &now), Err(FsError::ValueOverflow));
}

fn blank() -> Metadata {
    let fs = RamFS::new();
    fs.root_inode().metadata().unwrap()
}

#[test]
fn a_mount_shows_and_stores_its_files_ids_through_its_map() {
    let state = Arc::new(MountState::from_options(0, ""));
    let fs = wrap_fs(RamFS::new(), state.clone());
    let root = fs.root_inode();
    let f = root.create("f", FileType::File, 0o644).unwrap();
    let mut md = f.metadata().unwrap();
    md.uid = 10005;
    md.gid = 10007;
    f.set_metadata(&md).unwrap();

    state.set_idmap(idmap(10000, 0, 10000));
    assert!(state.is_idmapped());
    let shown = f.metadata().unwrap();
    assert_eq!((shown.uid, shown.gid), (5, 7));
    assert_eq!(root.find("f").unwrap().metadata().unwrap().uid, 5);

    // A chown through the mount to 9 is 10009 on the filesystem.
    let mut md = shown;
    md.uid = 9;
    f.set_metadata(&md).unwrap();
    assert_eq!(f.metadata().unwrap().uid, 9);
    md.uid = 20000;
    assert_eq!(f.set_metadata(&md), Err(FsError::ValueOverflow));
}

#[test]
fn a_copy_of_an_idmapped_mount_is_idmapped_the_same_way() {
    let state = MountState::from_options(0, "");
    state.set_idmap(idmap(10000, 0, 10000));
    let copy = state.duplicate();
    assert!(copy.is_idmapped());
    assert!(copy.idmap().unwrap().same_as(&state.idmap().unwrap()));
}

#[test]
fn the_mount_line_says_idmapped() {
    assert_eq!(
        with_idmapped_word("rw,relatime".into(), true),
        "rw,relatime,idmapped"
    );
    assert_eq!(
        with_idmapped_word("rw,idmapped".into(), true),
        "rw,idmapped"
    );
    assert_eq!(with_idmapped_word("rw".into(), false), "rw");
}

#[test]
fn what_may_be_idmapped() {
    let fs: Arc<dyn FileSystem> = RamFS::new();
    let yes = |_: &Arc<UserNamespace>| true;
    let no = |_: &Arc<UserNamespace>| false;
    // The initial namespace is no idmapping.
    assert_eq!(
        prepare(UserNamespace::initial(), &fs, "tmpfs", false, &yes).err(),
        Some(LxError::EPERM)
    );
    let m = ns(0, 10000, 10000);
    assert!(prepare(m.clone(), &fs, "tmpfs", false, &yes).is_ok());
    // Once only, on a type that allows it, by someone who holds the
    // namespace.
    assert_eq!(
        prepare(m.clone(), &fs, "tmpfs", true, &yes).err(),
        Some(LxError::EPERM)
    );
    assert_eq!(
        prepare(m.clone(), &fs, "ramfs", false, &yes).err(),
        Some(LxError::EINVAL)
    );
    assert_eq!(
        prepare(m.clone(), &fs, "tmpfs", false, &no).err(),
        Some(LxError::EPERM)
    );
    // The filesystem's own namespace is no idmapping either.
    note_owner(&fs, &m);
    assert_eq!(
        prepare(m.clone(), &fs, "tmpfs", false, &yes).err(),
        Some(LxError::EINVAL)
    );
}
