//! The overlay over ramfs layers, without a mount: lookups, whiteouts,
//! copy-up, renames and numbers, as `Documentation/filesystems/
//! overlayfs.rst` describes them.

use super::*;
use rcore_fs_ramfs::RamFS;

struct Rig {
    _base: Arc<dyn FileSystem>,
    lower: Arc<dyn INode>,
    upper: Arc<dyn INode>,
    work: Arc<dyn INode>,
}

fn rig() -> Rig {
    let base = RamFS::new();
    let root = base.root_inode();
    let lower = root.create("lower", FileType::Dir, 0o755).unwrap();
    let upper = root.create("upper", FileType::Dir, 0o755).unwrap();
    let work = root.create("work", FileType::Dir, 0o755).unwrap();
    Rig {
        _base: base,
        lower,
        upper,
        work,
    }
}

fn mount(r: &Rig) -> Arc<OvlFs> {
    OvlFs::new(
        Layers {
            upper: Some(r.upper.clone()),
            work: Some(r.work.clone()),
            lowers: alloc::vec![r.lower.clone()],
        },
        &OvlOptions::default(),
        (0, 0),
    )
    .unwrap()
}

fn file(dir: &Arc<dyn INode>, name: &str, data: &[u8]) -> Arc<dyn INode> {
    let f = dir.create(name, FileType::File, 0o644).unwrap();
    f.write_at(0, data).unwrap();
    f
}

fn read(inode: &Arc<dyn INode>) -> Vec<u8> {
    let mut buf = alloc::vec![0u8; inode.metadata().unwrap().size];
    let n = inode.read_at(0, &mut buf).unwrap();
    buf.truncate(n);
    buf
}

fn names(dir: &Arc<dyn INode>) -> Vec<String> {
    let e = dir.entries().unwrap().unwrap();
    let mut v: Vec<String> = (0..e.len())
        .filter_map(|i| e.get(i))
        .map(|e| e.name)
        .filter(|n| n != "." && n != "..")
        .collect();
    v.sort();
    v
}

#[test]
fn the_upper_file_hides_the_lower_one_of_its_name() {
    let r = rig();
    file(&r.upper, "f", b"upper");
    file(&r.lower, "f", b"lower");
    file(&r.lower, "only", b"low");
    let ovl = mount(&r);
    let root = ovl.root_inode();
    assert_eq!(read(&root.find("f").unwrap()), b"upper");
    assert_eq!(read(&root.find("only").unwrap()), b"low");
    assert_eq!(names(&root), ["f", "only"]);
}

#[test]
fn a_directory_in_both_layers_shows_what_each_holds() {
    let r = rig();
    let ud = r.upper.create("d", FileType::Dir, 0o755).unwrap();
    let ld = r.lower.create("d", FileType::Dir, 0o755).unwrap();
    file(&ud, "a", b"");
    file(&ld, "b", b"");
    let ovl = mount(&r);
    let d = ovl.root_inode().find("d").unwrap();
    assert_eq!(names(&d), ["a", "b"]);
    assert_eq!(
        d.metadata().unwrap().nlinks,
        1,
        "a merged directory counts one link"
    );
}

#[test]
fn writing_a_lower_file_copies_it_up_and_leaves_the_lower_one_alone() {
    let r = rig();
    let ld = r.lower.create("d", FileType::Dir, 0o750).unwrap();
    file(&ld, "f", b"hello");
    let ovl = mount(&r);
    let f = ovl.root_inode().find("d").unwrap().find("f").unwrap();
    let before = f.metadata().unwrap();
    f.write_at(0, b"J").unwrap();
    assert_eq!(read(&f), b"Jello");
    let uf = r.upper.find("d").unwrap().find("f").unwrap();
    assert_eq!(read(&uf), b"Jello");
    assert_eq!(read(&ld.find("f").unwrap()), b"hello");
    assert_eq!(r.upper.find("d").unwrap().metadata().unwrap().mode, 0o750);
    let after = f.metadata().unwrap();
    assert_eq!((before.dev, before.inode), (after.dev, after.inode));
    assert!(
        names(&r.work.find("work").unwrap()).is_empty(),
        "no scratch file is left"
    );
}

#[test]
fn copy_up_keeps_holes_and_the_length() {
    let r = rig();
    let f = r.lower.create("sparse", FileType::File, 0o644).unwrap();
    f.resize(6 * 4096).unwrap();
    f.write_at(4096, b"L").unwrap();
    let ovl = mount(&r);
    let o = ovl.root_inode().find("sparse").unwrap();
    super::copy_up_for_write(&o).unwrap();
    let u = r.upper.find("sparse").unwrap();
    assert_eq!(u.metadata().unwrap().size, 6 * 4096);
    let mut b = [0u8; 1];
    u.read_at(4096, &mut b).unwrap();
    assert_eq!(&b, b"L");
}

#[test]
fn removing_a_lower_name_leaves_a_whiteout_and_a_new_one_takes_its_place() {
    let r = rig();
    file(&r.lower, "f", b"lower");
    r.lower.create("d", FileType::Dir, 0o755).unwrap();
    let ovl = mount(&r);
    let root = ovl.root_inode();
    let old = root.find("f").unwrap().metadata().unwrap();
    root.unlink("f").unwrap();
    assert_eq!(root.find("f").err(), Some(FsError::EntryNotFound));
    assert!(is_whiteout(&r.upper.find("f").unwrap().metadata().unwrap()));
    assert!(r.lower.find("f").is_ok());
    let new = root.create("f", FileType::File, 0o644).unwrap();
    let m = new.metadata().unwrap();
    assert!(
        (m.dev, m.inode) != (old.dev, old.inode),
        "a new file is a new inode"
    );
    root.unlink("d").unwrap();
    root.create("d", FileType::Dir, 0o755).unwrap();
    assert!(
        ovl.is_opaque(&r.upper.find("d").unwrap()),
        "made over a whiteout: opaque"
    );
    assert!(names(&root).contains(&String::from("d")));
}

#[test]
fn an_upper_only_name_goes_without_a_whiteout() {
    let r = rig();
    let ovl = mount(&r);
    let root = ovl.root_inode();
    root.create("f", FileType::File, 0o644).unwrap();
    root.unlink("f").unwrap();
    assert_eq!(r.upper.find("f").err(), Some(FsError::EntryNotFound));
}

#[test]
fn a_directory_with_lower_names_left_is_not_empty() {
    let r = rig();
    let ld = r.lower.create("d", FileType::Dir, 0o755).unwrap();
    file(&ld, "f", b"");
    let ovl = mount(&r);
    let root = ovl.root_inode();
    assert_eq!(root.unlink("d").err(), Some(FsError::DirNotEmpty));
    root.find("d").unwrap().unlink("f").unwrap();
    root.unlink("d").unwrap();
    assert!(root.find("d").is_err());
    let d = root.create("d", FileType::Dir, 0o755).unwrap();
    assert_eq!(
        d.find("f").err(),
        Some(FsError::EntryNotFound),
        "the lower one stays hidden"
    );
}

#[test]
fn renaming_a_lower_file_moves_its_copy_and_whites_out_the_old_name() {
    let r = rig();
    file(&r.lower, "src", b"data");
    let ovl = mount(&r);
    let root = ovl.root_inode();
    root.move_("src", &root, "dst").unwrap();
    assert_eq!(read(&root.find("dst").unwrap()), b"data");
    assert!(root.find("src").is_err());
    assert!(is_whiteout(
        &r.upper.find("src").unwrap().metadata().unwrap()
    ));
    assert!(r.lower.find("src").is_ok());
    // And back again, over the whiteout.
    root.move_("dst", &root, "src").unwrap();
    assert_eq!(read(&root.find("src").unwrap()), b"data");
}

#[test]
fn a_directory_with_lower_contents_is_not_renamed() {
    let r = rig();
    r.lower.create("d", FileType::Dir, 0o755).unwrap();
    let ovl = mount(&r);
    let root = ovl.root_inode();
    assert_eq!(root.move_("d", &root, "e").err(), Some(FsError::NotSameFs));
    root.create("u", FileType::Dir, 0o755).unwrap();
    root.move_("u", &root, "v").unwrap();
}

#[test]
fn a_directory_renamed_onto_a_lower_name_is_opaque() {
    let r = rig();
    let ld = r.lower.create("dst", FileType::Dir, 0o755).unwrap();
    file(&ld, "old", b"");
    let ovl = mount(&r);
    let root = ovl.root_inode();
    let src = root.create("src", FileType::Dir, 0o755).unwrap();
    src.create("new", FileType::File, 0o644).unwrap();
    assert_eq!(
        root.move_("src", &root, "dst").err(),
        Some(FsError::DirNotEmpty)
    );
    root.find("dst").unwrap().unlink("old").unwrap();
    root.move_("src", &root, "dst").unwrap();
    assert_eq!(names(&root.find("dst").unwrap()), ["new"]);
}

#[test]
fn type_clashes_are_refused_before_anything_moves() {
    let r = rig();
    r.lower.create("dir", FileType::Dir, 0o755).unwrap();
    file(&r.lower, "file", b"");
    let ovl = mount(&r);
    let root = ovl.root_inode();
    root.create("f", FileType::File, 0o644).unwrap();
    root.create("d", FileType::Dir, 0o755).unwrap();
    assert_eq!(root.move_("f", &root, "dir").err(), Some(FsError::IsDir));
    assert_eq!(root.move_("d", &root, "file").err(), Some(FsError::NotDir));
}

#[test]
fn the_overlays_own_attributes_are_neither_shown_nor_set_through_it() {
    let r = rig();
    let ovl = mount(&r);
    let root = ovl.root_inode();
    let f = root.create("f", FileType::File, 0o644).unwrap();
    f.xattr(XattrCall::Set {
        name: "user.a",
        value: b"1",
        flags: 0,
    })
    .unwrap()
    .unwrap();
    r.upper
        .find("f")
        .unwrap()
        .xattr(XattrCall::Set {
            name: "trusted.overlay.x",
            value: b"y",
            flags: 0,
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        f.xattr(XattrCall::List).unwrap().unwrap(),
        XattrOut::Names(b"user.a\0".to_vec())
    );
    assert_eq!(
        f.xattr(XattrCall::Get("trusted.overlay.x")).unwrap().err(),
        Some(FsError::OpNotSupported)
    );
}

#[test]
fn removing_an_attribute_a_lower_file_lacks_copies_nothing_up() {
    let r = rig();
    file(&r.lower, "f", b"");
    let ovl = mount(&r);
    let f = ovl.root_inode().find("f").unwrap();
    assert_eq!(
        f.xattr(XattrCall::Remove("user.nope")).unwrap().err(),
        Some(FsError::EntryNotFound)
    );
    assert!(r.upper.find("f").is_err());
}

#[test]
fn without_an_upper_layer_nothing_changes() {
    let r = rig();
    let other = r.work.clone();
    file(&r.lower, "f", b"x");
    let ovl = OvlFs::new(
        Layers {
            upper: None,
            work: None,
            lowers: alloc::vec![r.lower.clone(), other],
        },
        &OvlOptions::default(),
        (0, 0),
    )
    .unwrap();
    let root = ovl.root_inode();
    let f = root.find("f").unwrap();
    assert_eq!(f.write_at(0, b"y").err(), Some(FsError::ReadOnly));
    assert_eq!(root.unlink("f").err(), Some(FsError::ReadOnly));
}

#[test]
fn layers_that_cannot_make_an_overlay_are_refused() {
    let r = rig();
    let one = |upper: Option<Arc<dyn INode>>, work: Option<Arc<dyn INode>>, lowers| {
        OvlFs::new(
            Layers {
                upper,
                work,
                lowers,
            },
            &OvlOptions::default(),
            (0, 0),
        )
        .err()
    };
    assert_eq!(
        one(None, None, alloc::vec![r.lower.clone()]),
        Some(LayerError::Invalid)
    );
    assert_eq!(
        one(Some(r.upper.clone()), None, alloc::vec![r.lower.clone()]),
        Some(LayerError::Invalid)
    );
    let inside = r.upper.create("w", FileType::Dir, 0o755).unwrap();
    assert_eq!(
        one(
            Some(r.upper.clone()),
            Some(inside),
            alloc::vec![r.lower.clone()]
        ),
        Some(LayerError::Invalid)
    );
    let f = file(&r.lower, "f", b"");
    assert_eq!(
        one(Some(r.upper.clone()), Some(r.work.clone()), alloc::vec![f]),
        Some(LayerError::NotDir)
    );
}

#[test]
fn overlays_stack_two_deep_and_no_deeper_and_never_as_upper() {
    let r = rig();
    let inner = mount(&r);
    let base = RamFS::new();
    let l2 = base
        .root_inode()
        .create("l2", FileType::Dir, 0o755)
        .unwrap();
    let l3 = base
        .root_inode()
        .create("l3", FileType::Dir, 0o755)
        .unwrap();
    let mk = |lowers: Vec<Arc<dyn INode>>| {
        OvlFs::new(
            Layers {
                upper: None,
                work: None,
                lowers,
            },
            &OvlOptions::default(),
            (0, 0),
        )
    };
    let middle = mk(alloc::vec![inner.root_inode(), l2.clone()]).unwrap();
    assert_eq!(
        mk(alloc::vec![middle.root_inode(), l3.clone()]).err(),
        Some(LayerError::Invalid)
    );
    let up = OvlFs::new(
        Layers {
            upper: Some(inner.root_inode()),
            work: Some(l3),
            lowers: alloc::vec![l2],
        },
        &OvlOptions::default(),
        (0, 0),
    );
    assert_eq!(up.err(), Some(LayerError::Invalid));
}

#[test]
fn options_are_read_as_overlayfs_reads_them() {
    let o = parse("lowerdir=/a\\:b:/c,upperdir=/u,workdir=/w,userxattr").unwrap();
    assert_eq!(o.lowers, ["/a:b", "/c"]);
    assert_eq!(o.upper.as_deref(), Some("/u"));
    assert!(o.userxattr);
    assert_eq!(parse("lowerdir=,upperdir=/u,workdir=/w"), None);
    assert_eq!(parse("lowerdir=/l,upperdir=,workdir=/w"), None);
    assert_eq!(parse("upperdir=/u,workdir=/w"), None);
    assert_eq!(parse("lowerdir=/l,bogus"), None);
    assert_eq!(
        parse("lowerdir+=/a,lowerdir+=/b").unwrap().lowers,
        ["/a", "/b"]
    );
    // What `set_layers_via_fds` hands over through the mount API.
    let o = parse(
        "workdir=/w,upperdir=/u,lowerdir+=/l1,lowerdir+=/l2,datadir+=/d1,metacopy=on,override_creds",
    )
    .unwrap();
    assert_eq!(
        (o.lowers.len(), o.data.as_slice()),
        (2, &["/d1".into()][..])
    );
    assert!(parse("lowerdir=/l,nooverride_creds").is_some());
    assert_eq!(
        parse("lowerdir=/l,override_creds=8000000")
            .unwrap()
            .creds_caps,
        Some(1 << 27)
    );
    assert_eq!(parse("lowerdir=/l,override_creds=zz"), None);
    // `::` starts the data-only layers, one after each `::`.
    let o = parse("lowerdir=/a:/b::/d1::/d2").unwrap();
    assert_eq!(
        (o.lowers.as_slice(), o.data.as_slice()),
        (
            &["/a".into(), "/b".into()][..],
            &["/d1".into(), "/d2".into()][..]
        )
    );
    for bad in [
        "lowerdir=::/d",
        "lowerdir=/a::",
        "lowerdir=/a:::/d",
        "lowerdir=/a::/d1:/d2",
    ] {
        assert_eq!(parse(bad), None, "{bad}");
    }
    let mut many = String::from("lowerdir=/l");
    for _ in 0..500 {
        many.push_str(",datadir+=/d");
    }
    assert_eq!(parse(&many), None);
}

#[test]
fn a_directory_keeps_its_number_through_copy_up() {
    let r = rig();
    r.lower.create("sub", FileType::Dir, 0o755).unwrap();
    let ovl = mount(&r);
    let d = ovl.root_inode().find("sub").unwrap();
    let before = d.metadata().unwrap();
    let mut m = before.clone();
    m.mode = 0o777;
    d.set_metadata(&m).unwrap();
    let after = ovl.root_inode().find("sub").unwrap().metadata().unwrap();
    assert_eq!((before.dev, before.inode), (after.dev, after.inode));
    assert_eq!(after.mode, 0o777);
}

#[test]
fn a_copied_up_object_keeps_its_number_once_looked_up_again() {
    let r = rig();
    r.lower.create("sub", FileType::Dir, 0o755).unwrap();
    file(&r.lower, "f", b"lower");
    let ovl = mount(&r);
    let numbers = |name: &str| {
        let m = ovl.root_inode().find(name).unwrap().metadata().unwrap();
        (m.dev, m.inode)
    };
    let (dir, f) = (numbers("sub"), numbers("f"));
    {
        // Each change through a node that is dropped right after.
        let d = ovl.root_inode().find("sub").unwrap();
        let mut m = d.metadata().unwrap();
        m.mode = 0o700;
        d.set_metadata(&m).unwrap();
        ovl.root_inode()
            .find("f")
            .unwrap()
            .write_at(0, b"x")
            .unwrap();
    }
    assert!(r.upper.find("sub").is_ok() && r.upper.find("f").is_ok());
    assert_eq!(numbers("sub"), dir);
    assert_eq!(numbers("f"), f);
}

#[test]
fn device_nodes_need_the_overlays_own_mknod_right() {
    let r = rig();
    let ovl = mount(&r);
    let root = ovl.root_inode();
    root.create2("null", FileType::CharDevice, 0o644, 0x103)
        .unwrap();
    ovl.set_may_mknod(false);
    assert_eq!(
        root.create2("zero", FileType::CharDevice, 0o644, 0x105)
            .err(),
        Some(FsError::NotPermitted)
    );
    assert!(r.upper.find("zero").is_err());
    root.create("file", FileType::File, 0o644).unwrap();
}
