//! What the overlay keeps on its upper layer across mounts: origins,
//! impure directories, its uuid, and the index of hard links.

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
    Rig {
        lower: root.create("lower", FileType::Dir, 0o755).unwrap(),
        upper: root.create("upper", FileType::Dir, 0o755).unwrap(),
        work: root.create("work", FileType::Dir, 0o755).unwrap(),
        _base: base,
    }
}

fn mount_with(r: &Rig, data: &str) -> core::result::Result<Arc<OvlFs>, LayerError> {
    let mut o = parse(&alloc::format!("lowerdir=/l,upperdir=/u,workdir=/w{data}")).unwrap();
    o.lowers.truncate(1);
    OvlFs::new(
        Layers {
            upper: Some(r.upper.clone()),
            work: Some(r.work.clone()),
            lowers: alloc::vec![r.lower.clone()],
            data: alloc::vec::Vec::new(),
        },
        &o,
        (0, 0),
    )
}

fn mount(r: &Rig, data: &str) -> Arc<OvlFs> {
    mount_with(r, data).unwrap()
}

fn ino(dir: &Arc<dyn INode>, name: &str) -> usize {
    dir.find(name).unwrap().metadata().unwrap().inode
}

#[test]
fn origin_marks_keep_numbers_across_a_remount() {
    let r = rig();
    let lower_ino = r
        .lower
        .create("f", FileType::File, 0o644)
        .unwrap()
        .metadata()
        .unwrap()
        .inode;
    let ovl = mount(&r, "");
    let f = ovl.root_inode().find("f").unwrap();
    f.write_at(0, b"x").unwrap_or(0);
    crate::fs::overlayfs::copy_up_for_write(&f).unwrap();
    assert_eq!(f.metadata().unwrap().inode, lower_ino);
    // The upper copy says where it came from, and its directory that it
    // holds such an entry.
    assert!(ovl.origin_mark(&r.upper.find("f").unwrap()).is_some());
    assert!(ovl.get_mark(&r.upper, "impure").is_some());
    drop(f);
    drop(ovl);
    let again = mount(&r, "");
    assert_eq!(ino(&again.root_inode(), "f"), lower_ino);
    // The listing says the same number as `stat`.
    let e = again.root_inode().entries().unwrap().unwrap();
    let listed = (0..e.len())
        .filter_map(|i| e.get(i))
        .find(|e| e.name == "f")
        .unwrap();
    assert_eq!(listed.inode, lower_ino);
}

#[test]
fn an_impure_directory_with_no_origins_left_is_pure_again() {
    let r = rig();
    r.lower.create("f", FileType::File, 0o644).unwrap();
    let ovl = mount(&r, "");
    let root = ovl.root_inode();
    crate::fs::overlayfs::copy_up_for_write(&root.find("f").unwrap()).unwrap();
    assert!(ovl.get_mark(&r.upper, "impure").is_some());
    r.lower.unlink("f").unwrap();
    root.unlink("f").unwrap();
    root.entries().unwrap().unwrap();
    assert!(ovl.get_mark(&r.upper, "impure").is_none());
}

#[test]
fn a_new_overlay_keeps_its_own_uuid_and_a_used_one_stays_without() {
    let r = rig();
    let a = mount(&r, "");
    let first = a.uuid.unwrap();
    drop(a);
    assert_eq!(mount(&r, "").uuid, Some(first));
    assert_eq!(mount(&r, ",uuid=null").uuid, None);
    let r = rig();
    r.lower.create("d", FileType::Dir, 0o755).unwrap();
    r.upper.create("d", FileType::Dir, 0o755).unwrap();
    let used = mount(&r, ",uuid=null");
    used.root_inode().find("d").unwrap();
    drop(used);
    assert_eq!(mount(&r, "").uuid, None);
    assert!(mount(&r, ",uuid=on").uuid.is_some());
}

#[test]
fn indexed_hard_links_are_one_upper_object() {
    let r = rig();
    let a = r.lower.create("a", FileType::File, 0o644).unwrap();
    a.write_at(0, b"one").unwrap();
    r.lower.link("b", &a).unwrap();
    let ovl = mount(&r, ",index=on");
    let root = ovl.root_inode();
    let oa = root.find("a").unwrap();
    crate::fs::overlayfs::copy_up_for_write(&oa).unwrap();
    oa.write_at(0, b"two").unwrap();
    // The other name, not copied up, sees the same data and number, and
    // both count two links.
    let ob = root.find("b").unwrap();
    let mut buf = [0u8; 3];
    ob.read_at(0, &mut buf).unwrap();
    assert_eq!(&buf, b"two");
    let (ma, mb) = (oa.metadata().unwrap(), ob.metadata().unwrap());
    assert_eq!((ma.inode, ma.nlinks), (mb.inode, 2));
    assert_eq!(mb.nlinks, 2);
    // Removing a name the upper layer has not got counts one link less.
    root.unlink("b").unwrap();
    assert_eq!(root.find("a").unwrap().metadata().unwrap().nlinks, 1);
    drop((oa, ob, root));
    drop(ovl);
    // Over a remount too.
    let again = mount(&r, ",index=on");
    assert_eq!(
        again
            .root_inode()
            .find("a")
            .unwrap()
            .metadata()
            .unwrap()
            .nlinks,
        1
    );
}

#[test]
fn index_mounts_refuse_other_layers_and_shared_directories() {
    let r = rig();
    let first = mount(&r, ",index=on");
    assert_eq!(mount_with(&r, ",index=on").err(), Some(LayerError::Busy));
    drop(first);
    assert!(mount_with(&r, ",index=on").is_ok());
    // The upper root was made over this lower root: another one is stale.
    let other = r
        ._base
        .root_inode()
        .create("other", FileType::Dir, 0o755)
        .unwrap();
    let o = parse("lowerdir=/l,upperdir=/u,workdir=/w,index=on").unwrap();
    let stale = OvlFs::new(
        Layers {
            upper: Some(r.upper.clone()),
            work: Some(r.work.clone()),
            lowers: alloc::vec![other],
            data: alloc::vec::Vec::new(),
        },
        &o,
        (0, 0),
    );
    assert_eq!(stale.err(), Some(LayerError::Stale));
}

#[test]
fn with_an_index_whiteouts_are_links_to_one() {
    let r = rig();
    for n in ["x", "y"] {
        r.lower.create(n, FileType::File, 0o644).unwrap();
    }
    let ovl = mount(&r, ",index=on");
    let root = ovl.root_inode();
    root.unlink("x").unwrap();
    root.unlink("y").unwrap();
    assert_eq!(r.upper.find("x").unwrap().metadata().unwrap().nlinks, 3);
    assert!(names_without_dots(&root).is_empty());
}

fn names_without_dots(dir: &Arc<dyn INode>) -> Vec<String> {
    let e = dir.entries().unwrap().unwrap();
    (0..e.len())
        .filter_map(|i| e.get(i))
        .map(|e| e.name)
        .filter(|n| n != "." && n != "..")
        .collect()
}

#[test]
fn a_renamed_merged_directory_takes_its_lower_contents_along() {
    let r = rig();
    let d = r.lower.create("d", FileType::Dir, 0o755).unwrap();
    d.create("f", FileType::File, 0o644).unwrap();
    r.lower.create("sub", FileType::Dir, 0o755).unwrap();
    // Without redirects it stays where it is.
    let plain = mount(&r, "");
    let root = plain.root_inode();
    assert_eq!(root.move_("d", &root, "e").err(), Some(FsError::NotSameFs));
    drop(root);
    drop(plain);
    let ovl = mount(&r, ",redirect_dir=on");
    let root = ovl.root_inode();
    root.move_("d", &root, "e").unwrap();
    assert_eq!(names_without_dots(&root.find("e").unwrap()), ["f"]);
    assert!(root.find("d").is_err());
    // Into another directory: the redirect is a path from the roots.
    let sub = root.find("sub").unwrap();
    root.move_("e", &sub, "g").unwrap();
    assert_eq!(names_without_dots(&sub.find("g").unwrap()), ["f"]);
    drop((root, sub));
    drop(ovl);
    let again = mount(&r, ",redirect_dir=on");
    let root = again.root_inode();
    assert_eq!(
        names_without_dots(&root.find("sub").unwrap().find("g").unwrap()),
        ["f"]
    );
    assert!(root.find("d").is_err() && root.find("e").is_err());
    drop(root);
    // `nofollow` does not look where a redirect says.
    let nf = mount(&r, ",redirect_dir=nofollow");
    assert!(
        names_without_dots(&nf.root_inode().find("sub").unwrap().find("g").unwrap()).is_empty()
    );
}

#[test]
fn indexed_links_follow_lower_links_made_while_mounted() {
    // overlay/034.
    let r = rig();
    let z = r.lower.create("0", FileType::File, 0o644).unwrap();
    r.lower.link("1", &z).unwrap();
    let ovl = mount(&r, ",index=on");
    let root = ovl.root_inode();
    crate::fs::overlayfs::copy_up_for_write(&root.find("0").unwrap()).unwrap();
    r.lower.link("2", &z).unwrap();
    r.lower.link("3", &z).unwrap();
    root.unlink("2").unwrap();
    root.unlink("3").unwrap();
    let zero = root.find("0").unwrap();
    root.link("4", &zero).unwrap();
    for n in ["0", "1", "4"] {
        root.unlink(n).unwrap();
    }
    assert!(names_without_dots(&root).is_empty());
}

#[test]
fn the_last_name_of_an_indexed_link_leaves_a_whiteout_in_the_index() {
    let r = rig();
    let z = r.lower.create("0", FileType::File, 0o644).unwrap();
    r.lower.link("1", &z).unwrap();
    let ovl = mount(&r, ",index=on");
    let root = ovl.root_inode();
    crate::fs::overlayfs::copy_up_for_write(&root.find("0").unwrap()).unwrap();
    root.unlink("0").unwrap();
    root.unlink("1").unwrap();
    let ix = r.work.find("index").unwrap();
    for n in names_without_dots(&ix) {
        assert!(
            is_whiteout(&ix.find(&n).unwrap().metadata().unwrap()),
            "{}",
            n
        );
    }
}

#[test]
fn upper_hard_links_outside_the_index_keep_their_own_number() {
    // overlay/042.
    let r = rig();
    let lower_ino = r
        .lower
        .create("0", FileType::File, 0o644)
        .unwrap()
        .metadata()
        .unwrap()
        .inode;
    {
        let ovl = mount(&r, "");
        let root = ovl.root_inode();
        let zero = root.find("0").unwrap();
        root.link("1", &zero).unwrap();
        // Its origin has one link: its number stays the origin's.
        let (a, b) = (ino(&root, "0"), ino(&root, "1"));
        assert_eq!((a, b), (lower_ino, lower_ino));
    }
    // The lower file gains links: the copy is not the one they name.
    let l0 = r.lower.find("0").unwrap();
    r.lower.link("2", &l0).unwrap();
    let ovl = mount(&r, "");
    let root = ovl.root_inode();
    let (a, b) = (ino(&root, "0"), ino(&root, "1"));
    assert_eq!(a, b);
    assert_ne!(a, lower_ino);
    assert_eq!(ino(&root, "2"), lower_ino);
}

fn lower_file(r: &Rig, name: &str, data: &[u8]) {
    let f = r.lower.create(name, FileType::File, 0o644).unwrap();
    f.write_at(0, data).unwrap();
}

fn read_all(inode: &Arc<dyn INode>) -> Vec<u8> {
    let mut buf = alloc::vec![0u8; inode.metadata().unwrap().size];
    let n = inode.read_at(0, &mut buf).unwrap();
    buf.truncate(n);
    buf
}

fn chmod(inode: &Arc<dyn INode>, mode: u16) {
    let mut m = inode.metadata().unwrap();
    m.mode = mode;
    inode.set_metadata(&m).unwrap();
}

const META: &str = ",redirect_dir=on,index=on,metacopy=on";

#[test]
fn a_metadata_change_copies_up_no_data_until_the_data_changes() {
    let r = rig();
    lower_file(&r, "f", b"lower data");
    let ovl = mount(&r, META);
    let f = ovl.root_inode().find("f").unwrap();
    chmod(&f, 0o400);
    let u = r.upper.find("f").unwrap();
    assert!(ovl.get_mark(&u, "metacopy").is_some());
    assert_eq!(u.metadata().unwrap().size, 10);
    assert_eq!(read_all(&u), alloc::vec![0u8; 10]);
    assert_eq!(read_all(&f), b"lower data");
    assert_eq!(f.metadata().unwrap().mode & 0o777, 0o400);
    drop((f, u, ovl));
    // A remount finds the data again.
    let again = mount(&r, META);
    let f = again.root_inode().find("f").unwrap();
    assert_eq!(read_all(&f), b"lower data");
    assert_eq!(
        f.metadata().unwrap().blocks,
        r.lower.find("f").unwrap().metadata().unwrap().blocks
    );
    // Opening it to write copies the data up.
    crate::fs::overlayfs::copy_up_for_write(&f).unwrap();
    let u = r.upper.find("f").unwrap();
    assert!(again.get_mark(&u, "metacopy").is_none());
    assert_eq!(read_all(&u), b"lower data");
    f.write_at(0, b"L").unwrap();
    assert_eq!(read_all(&f), b"Lower data");
    assert_eq!(read_all(&r.lower.find("f").unwrap()), b"lower data");
}

#[test]
fn a_renamed_or_linked_metacopy_file_says_where_its_data_is() {
    let r = rig();
    lower_file(&r, "f", b"data");
    r.upper.create("d", FileType::Dir, 0o755).unwrap();
    let ovl = mount(&r, META);
    let root = ovl.root_inode();
    root.move_("f", &root, "g").unwrap();
    let g = r.upper.find("g").unwrap();
    assert!(ovl.get_mark(&g, "metacopy").is_some());
    assert_eq!(ovl.get_mark(&g, "redirect").unwrap(), b"f");
    let d = root.find("d").unwrap();
    d.link("h", &root.find("g").unwrap()).unwrap();
    assert_eq!(ovl.get_mark(&g, "redirect").unwrap(), b"/f");
    drop((g, d, root, ovl));
    let again = mount(&r, META);
    let root = again.root_inode();
    assert_eq!(read_all(&root.find("g").unwrap()), b"data");
    assert_eq!(
        read_all(&root.find("d").unwrap().find("h").unwrap()),
        b"data"
    );
    assert!(root.find("f").is_err());
}

#[test]
fn a_lower_metacopy_file_shows_the_data_below_it() {
    let r = rig();
    lower_file(&r, "f", b"bottom");
    // The middle layer: an overlay's upper layer over `lower`.
    let mid = r
        ._base
        .root_inode()
        .create("mid", FileType::Dir, 0o755)
        .unwrap();
    let work2 = r
        ._base
        .root_inode()
        .create("work2", FileType::Dir, 0o755)
        .unwrap();
    {
        let o = parse(&alloc::format!("lowerdir=/l,upperdir=/u,workdir=/w{META}")).unwrap();
        let ovl = OvlFs::new(
            Layers {
                upper: Some(mid.clone()),
                work: Some(work2),
                lowers: alloc::vec![r.lower.clone()],
                data: alloc::vec::Vec::new(),
            },
            &o,
            (0, 0),
        )
        .unwrap();
        chmod(&ovl.root_inode().find("f").unwrap(), 0o400);
    }
    let mut o = parse(&alloc::format!(
        "lowerdir=/m:/l,upperdir=/u,workdir=/w{META}"
    ))
    .unwrap();
    o.lowers.truncate(2);
    let ovl = OvlFs::new(
        Layers {
            upper: Some(r.upper.clone()),
            work: Some(r.work.clone()),
            lowers: alloc::vec![mid, r.lower.clone()],
            data: alloc::vec::Vec::new(),
        },
        &o,
        (0, 0),
    )
    .unwrap();
    let f = ovl.root_inode().find("f").unwrap();
    assert_eq!(read_all(&f), b"bottom");
    chmod(&f, 0o600);
    assert!(ovl
        .get_mark(&r.upper.find("f").unwrap(), "metacopy")
        .is_some());
    assert_eq!(read_all(&f), b"bottom");
    f.write_at(0, b"B").unwrap();
    assert_eq!(read_all(&r.upper.find("f").unwrap()), b"Bottom");
}

/// overlay/033: the links the overlay counts as its names of a lower hard
/// link go, come and are covered, warm (names held) or cold.
fn hard_link_counts(warm: bool) {
    let r = rig();
    let f = r.lower.create("0", FileType::File, 0o644).unwrap();
    for n in ["1", "2", "3"] {
        r.lower.link(n, &f).unwrap();
    }
    let ovl = mount(&r, ",index=on");
    let root = ovl.root_inode();
    let mut held = Vec::new();
    let mut counts = |names: &[&str], want: usize| {
        for n in names {
            let i = root.find(n).unwrap();
            assert_eq!(i.metadata().unwrap().nlinks, want, "{} warm={}", n, warm);
            if warm {
                held.push(i);
            }
        }
    };
    counts(&["0", "1", "2", "3"], 4);
    root.unlink("0").unwrap();
    counts(&["1", "2", "3"], 3);
    root.link("4", &root.find("3").unwrap()).unwrap();
    counts(&["1", "2", "3", "4"], 4);
    root.link("5", &root.find("4").unwrap()).unwrap();
    counts(&["1", "2", "3", "4", "5"], 5);
    root.create("new", FileType::File, 0o644).unwrap();
    root.move_("new", &root, "1").unwrap();
    counts(&["2", "3", "4", "5"], 4);
    root.unlink("5").unwrap();
    counts(&["2", "3", "4"], 3);
    root.create("new", FileType::File, 0o644).unwrap();
    root.move_("new", &root, "4").unwrap();
    counts(&["2", "3"], 2);
    root.unlink("3").unwrap();
    counts(&["2"], 1);
    root.unlink("2").unwrap();
    // Only whiteouts are left in the index.
    let index = r.work.find("index").unwrap();
    let e = index.entries().unwrap().unwrap();
    for i in 0..e.len() {
        let e = e.get(i).unwrap();
        if e.name == "." || e.name == ".." {
            continue;
        }
        let m = index.find(&e.name).unwrap().metadata().unwrap();
        assert_eq!(m.type_, FileType::CharDevice, "{}", e.name);
    }
}

#[test]
fn the_overlay_counts_the_links_of_a_lower_hard_link_warm() {
    hard_link_counts(true);
}

#[test]
fn the_overlay_counts_the_links_of_a_lower_hard_link_cold() {
    hard_link_counts(false);
}

/// overlay/057: a redirect in a lower layer is followed, and moving the
/// directory again in the upper layer keeps its lower contents.
#[test]
fn a_redirect_in_a_lower_layer_is_followed() {
    let r = rig();
    let origin = r.lower.create("origin", FileType::Dir, 0o755).unwrap();
    origin.create("foo", FileType::File, 0o644).unwrap();
    let base = r._base.root_inode();
    let mid = base.create("mid", FileType::Dir, 0o755).unwrap();
    let work2 = base.create("work2", FileType::Dir, 0o755).unwrap();
    let opts = |s: &str| {
        let mut o = parse(&alloc::format!(
            "{s},upperdir=/u,workdir=/w,redirect_dir=on"
        ))
        .unwrap();
        o.lowers.clear();
        o
    };
    {
        let ovl = OvlFs::new(
            Layers {
                upper: Some(mid.clone()),
                work: Some(work2),
                lowers: alloc::vec![r.lower.clone()],
                data: alloc::vec::Vec::new(),
            },
            &opts("lowerdir=/l"),
            (0, 0),
        )
        .unwrap();
        let root = ovl.root_inode();
        let pure = root.create("pure", FileType::Dir, 0o755).unwrap();
        root.move_("origin", &pure, "redirect").unwrap();
    }
    let mount2 = || {
        OvlFs::new(
            Layers {
                upper: Some(r.upper.clone()),
                work: Some(r.work.clone()),
                lowers: alloc::vec![mid.clone(), r.lower.clone()],
                data: alloc::vec::Vec::new(),
            },
            &opts("lowerdir=/m:/l"),
            (0, 0),
        )
        .unwrap()
    };
    let names = |d: &Arc<dyn INode>| {
        let e = d.entries().unwrap().unwrap();
        (0..e.len())
            .filter_map(|i| e.get(i))
            .map(|e| e.name.clone())
            .filter(|n| n != "." && n != "..")
            .collect::<Vec<_>>()
    };
    {
        let ovl = mount2();
        let root = ovl.root_inode();
        let pure = root.find("pure").unwrap();
        assert_eq!(names(&pure.find("redirect").unwrap()), ["foo"]);
        pure.move_("redirect", &root, "redirect").unwrap();
        assert_eq!(names(&root.find("redirect").unwrap()), ["foo"]);
    }
    let ovl = mount2();
    assert_eq!(names(&ovl.root_inode().find("redirect").unwrap()), ["foo"]);
}

/// overlay/065: a layer in another one is `ELOOP`; with `index=on`, one in
/// another overlay's upper directory is `EBUSY`; a layer root reached by a
/// lookup is `ELOOP`.
#[test]
fn overlapping_layers_are_refused() {
    let r = rig();
    let inner = r.upper.create("inner", FileType::Dir, 0o755).unwrap();
    let try_mount = |lowers: Vec<Arc<dyn INode>>, data: &str| {
        let mut o = parse(&alloc::format!("lowerdir=/l,upperdir=/u,workdir=/w{data}")).unwrap();
        o.lowers.truncate(1);
        OvlFs::new(
            Layers {
                upper: Some(r.upper.clone()),
                work: Some(r.work.clone()),
                lowers,
                data: alloc::vec::Vec::new(),
            },
            &o,
            (0, 0),
        )
        .map(|_| ())
    };
    assert_eq!(
        try_mount(alloc::vec![r.upper.clone()], ""),
        Err(LayerError::Loop)
    );
    assert_eq!(
        try_mount(alloc::vec![inner.clone()], ""),
        Err(LayerError::Loop)
    );
    assert_eq!(
        try_mount(alloc::vec![r.lower.clone(), r.lower.clone()], ""),
        Err(LayerError::Loop)
    );
    let base = r._base.root_inode();
    let (u2, w2) = (
        base.create("u2", FileType::Dir, 0o755).unwrap(),
        base.create("w2", FileType::Dir, 0o755).unwrap(),
    );
    let ovl = mount(&r, "");
    let second = |index: &str| {
        let o = parse(&alloc::format!("lowerdir=/l,upperdir=/u,workdir=/w{index}")).unwrap();
        OvlFs::new(
            Layers {
                upper: Some(u2.clone()),
                work: Some(w2.clone()),
                lowers: alloc::vec![inner.clone()],
                data: alloc::vec::Vec::new(),
            },
            &o,
            (0, 0),
        )
        .map(|_| ())
    };
    assert_eq!(second(",index=on"), Err(LayerError::Busy));
    assert_eq!(second(",index=off"), Ok(()));
    // The upper root moved under the lower layer.
    base.move_("upper", &r.lower, "upper").unwrap();
    assert!(matches!(
        ovl.root_inode().find("upper").map(|_| ()),
        Err(FsError::SymLoop)
    ));
}

/// overlay/084: in a directory whose `opaque` mark is `x`, an empty file
/// marked `whiteout` hides its name, below and in the listing.
#[test]
fn marked_empty_files_are_whiteouts_where_their_directory_says_so() {
    let r = rig();
    for n in ["regular", "hidden"] {
        r.lower.create(n, FileType::File, 0o644).unwrap();
    }
    let top = r
        ._base
        .root_inode()
        .create("top", FileType::Dir, 0o755)
        .unwrap();
    let h = top.create("hidden", FileType::File, 0o644).unwrap();
    let set = |i: &Arc<dyn INode>, n: &str, v: &[u8]| {
        i.xattr(XattrCall::Set {
            name: n,
            value: v,
            flags: 0,
        })
        .unwrap()
        .unwrap();
    };
    set(&top, "trusted.overlay.opaque", b"x");
    set(&h, "trusted.overlay.whiteout", b"y");
    let mut o = parse("lowerdir=/t:/l").unwrap();
    o.lowers.clear();
    let ovl = OvlFs::new(
        Layers {
            upper: None,
            work: None,
            lowers: alloc::vec![top.clone(), r.lower.clone()],
            data: alloc::vec::Vec::new(),
        },
        &o,
        (0, 0),
    )
    .unwrap();
    let root = ovl.root_inode();
    assert!(root.find("hidden").is_err());
    assert!(root.find("regular").is_ok());
    let e = root.entries().unwrap().unwrap();
    let names: Vec<_> = (0..e.len())
        .filter_map(|i| e.get(i))
        .map(|e| e.name.clone())
        .collect();
    assert!(!names.iter().any(|n| n == "hidden"), "{:?}", names);
}

/// overlay/050: with `nfs_export=on`, an object is found again by its
/// number once nothing holds it, and not once it is gone.
#[test]
fn exported_objects_are_found_by_number() {
    let r = rig();
    let d = r.lower.create("d", FileType::Dir, 0o755).unwrap();
    d.create("f", FileType::File, 0o644).unwrap();
    let ovl = mount(&r, ",nfs_export=on");
    let root = ovl.root_inode();
    let (f_ino, d_ino) = {
        let d = root.find("d").unwrap();
        let f = d.find("f").unwrap();
        (f.metadata().unwrap().inode, d.metadata().unwrap().inode)
    };
    let f = root.find_by_ino(f_ino).unwrap().unwrap();
    assert_eq!(f.metadata().unwrap().inode, f_ino);
    f.write_at(0, b"x").unwrap();
    drop(f);
    assert_eq!(
        root.find_by_ino(d_ino)
            .unwrap()
            .unwrap()
            .metadata()
            .unwrap()
            .inode,
        d_ino
    );
    root.find("d").unwrap().unlink("f").unwrap();
    assert!(matches!(
        root.find_by_ino(f_ino).unwrap().map(|_| ()),
        Err(FsError::EntryNotFound)
    ));
    // Without it, no handles.
    let plain = mount(&rig(), "");
    assert!(plain.root_inode().find_by_ino(1).is_none());
}

#[test]
fn a_handle_of_a_lower_directory_copies_up_its_connectable_ancestor() {
    let r = rig();
    let lm = r.lower.create("merged", FileType::Dir, 0o755).unwrap();
    let ld = lm.create("dir", FileType::Dir, 0o755).unwrap();
    ld.create("subdir", FileType::Dir, 0o755).unwrap();
    let lp = lm.create("parent", FileType::Dir, 0o755).unwrap();
    lp.create("child", FileType::Dir, 0o755).unwrap();
    let um = r.upper.create("merged", FileType::Dir, 0o755).unwrap();
    let ovl = mount(&r, ",index=on,nfs_export=on");
    let m = ovl.root_inode().find("merged").unwrap();
    let dir = m.find("dir").unwrap();
    super::before_handle(&dir).unwrap();
    assert!(um.find("dir").is_ok(), "merged/dir is copied up");
    let sub = dir.find("subdir").unwrap();
    super::before_handle(&sub).unwrap();
    assert!(
        um.find("dir").unwrap().find("subdir").is_err(),
        "its parent is indexed"
    );
    let child = m.find("parent").unwrap().find("child").unwrap();
    super::before_handle(&child).unwrap();
    let up = um.find("parent").expect("merged/parent is copied up");
    assert!(up.find("child").is_err());
    // A removed file that is still open is found by its number.
    let f = m.create("f", FileType::File, 0o644).unwrap();
    let n = f.metadata().unwrap().inode;
    m.unlink("f").unwrap();
    assert!(ovl.root_inode().find_by_ino(n).unwrap().is_ok());
    drop(f);
}

#[test]
fn a_redirect_on_the_way_of_an_absolute_one_is_followed() {
    // The layers after a rotation: the middle one moved a/dir104 into
    // a/empty104, the bottom one has what it holds.
    let base = RamFS::new();
    let root = base.root_inode();
    let mid = root.create("mid", FileType::Dir, 0o755).unwrap();
    let low = root.create("low", FileType::Dir, 0o755).unwrap();
    let upper = root.create("u", FileType::Dir, 0o755).unwrap();
    let work = root.create("w", FileType::Dir, 0o755).unwrap();
    let la = low.create("a", FileType::Dir, 0o755).unwrap();
    la.create("empty104", FileType::Dir, 0o755).unwrap();
    let pop = la
        .create("dir104", FileType::Dir, 0o755)
        .unwrap()
        .create("pop", FileType::Dir, 0o755)
        .unwrap();
    pop.create("b", FileType::File, 0o644).unwrap();
    let ma = mid.create("a", FileType::Dir, 0o755).unwrap();
    let moved = ma
        .create("empty104", FileType::Dir, 0o755)
        .unwrap()
        .create("dir104", FileType::Dir, 0o755)
        .unwrap();
    let mut o = parse("lowerdir=/m:/l,upperdir=/u,workdir=/w,redirect_dir=on").unwrap();
    o.lowers.truncate(2);
    let ovl = OvlFs::new(
        Layers {
            upper: Some(upper.clone()),
            work: Some(work),
            lowers: alloc::vec![mid.clone(), low.clone()],
            data: alloc::vec::Vec::new(),
        },
        &o,
        (0, 0),
    )
    .unwrap();
    ovl.set_mark(&moved, "redirect", b"/a/dir104").unwrap();
    // a whiteout for the old name is in the middle layer too
    let r = ovl.root_inode();
    let e = r.find("a").unwrap().find("empty104").unwrap();
    let d = e.find("dir104").unwrap();
    assert!(d.find("pop").unwrap().find("b").is_ok());
    d.move_("pop", &e, "pop").unwrap();
    assert!(e.find("pop").unwrap().find("b").is_ok());
    drop((r, e, d));
    drop_kept();
    let again = OvlFs::new(
        Layers {
            upper: Some(upper),
            work: Some(root.find("w").unwrap()),
            lowers: alloc::vec![mid, low],
            data: alloc::vec::Vec::new(),
        },
        &o,
        (0, 0),
    )
    .unwrap();
    let up = again
        .upper
        .clone()
        .unwrap()
        .find("a")
        .unwrap()
        .find("empty104")
        .unwrap()
        .find("pop")
        .unwrap();
    let mark = again
        .get_mark(&up, "redirect")
        .map(|v| String::from_utf8(v).unwrap());
    let e = again
        .root_inode()
        .find("a")
        .unwrap()
        .find("empty104")
        .unwrap();
    assert!(
        e.find("pop").unwrap().find("b").is_ok(),
        "after a remount too: {:?}",
        mark
    );
}

#[test]
fn a_handle_of_a_directory_under_a_redirected_lower_one_copies_it_up() {
    // xfstests overlay/055: the middle layer's `merged` says its contents
    // are at `origin` in the bottom one.
    let base = RamFS::new();
    let root = base.root_inode();
    let mid = root.create("mid", FileType::Dir, 0o755).unwrap();
    let low = root.create("low", FileType::Dir, 0o755).unwrap();
    let upper = root.create("u", FileType::Dir, 0o755).unwrap();
    let work = root.create("w", FileType::Dir, 0o755).unwrap();
    let origin = low.create("origin", FileType::Dir, 0o755).unwrap();
    let dir = origin.create("dir", FileType::Dir, 0o755).unwrap();
    dir.create("subdir", FileType::Dir, 0o755).unwrap();
    let parent = origin.create("parent", FileType::Dir, 0o755).unwrap();
    parent.create("child", FileType::Dir, 0o755).unwrap();
    let merged = mid.create("merged", FileType::Dir, 0o755).unwrap();
    let mut o =
        parse("lowerdir=/m:/l,upperdir=/u,workdir=/w,redirect_dir=on,index=on,nfs_export=on")
            .unwrap();
    o.lowers.truncate(2);
    let ovl = OvlFs::new(
        Layers {
            upper: Some(upper.clone()),
            work: Some(work),
            lowers: alloc::vec![mid, low],
            data: alloc::vec::Vec::new(),
        },
        &o,
        (0, 0),
    )
    .unwrap();
    ovl.set_mark(&merged, "redirect", b"origin").unwrap();
    let m = ovl.root_inode().find("merged").unwrap();
    let d = m.find("dir").unwrap();
    super::before_handle(&d).unwrap();
    let ud = upper.find("merged").and_then(|u| u.find("dir"));
    assert!(ud.is_ok(), "merged/dir is copied up");
    super::before_handle(&d.find("subdir").unwrap()).unwrap();
    assert!(ud.unwrap().find("subdir").is_err(), "its parent is indexed");
    let c = m.find("parent").unwrap().find("child").unwrap();
    super::before_handle(&c).unwrap();
    let up = upper.find("merged").unwrap().find("parent");
    assert!(up
        .expect("merged/parent is copied up")
        .find("child")
        .is_err());
}
