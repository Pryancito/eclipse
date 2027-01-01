//! `open_tree(OPEN_TREE_CLONE)` makes a copy of the tree nowhere, in a
//! namespace of its own, as kselftest's `mount_setattr` tests ask: the
//! mounts under it come along only with `AT_RECURSIVE`, a copy is put on
//! another copy, and one copy goes somewhere only once.

use super::path_tests::{a_process, at, c, mount};
use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::format;

const CLONE_NEWNS: usize = 1 << 17;
const AT_FDCWD: usize = -100isize as usize;
const AT_EMPTY_PATH: usize = 0x1000;
const AT_RECURSIVE: usize = 0x8000;
const OPEN_TREE_CLONE: usize = 1;
const MOVE_MOUNT_F_EMPTY_PATH: usize = 4;
const MOVE_MOUNT_T_EMPTY_PATH: usize = 0x40;
const O_PATH: usize = 0o10000000;
const O_DIRECTORY: usize = 0o200000;
const O_WRONLY: usize = 1;
const O_CREAT: usize = 0o100;

/// Whether `name` from `fd` is on another filesystem than the descriptor
/// itself: each tmpfs here is one of its own, so a mount is there.
fn mount_root(sys: &Syscall<'_>, fd: FileDesc, name: &str) -> bool {
    let proc = sys.linux_process();
    let dev = |name: &str| {
        proc.lookup_inode_at(fd, name, false)
            .unwrap()
            .metadata()
            .unwrap()
            .dev
    };
    let parent = match name.rfind('/') {
        Some(i) => &name[..i],
        None => ".",
    };
    dev(name) != dev(parent)
}

#[test]
fn a_clone_is_a_tree_of_its_own_nowhere() {
    let top = "cltr";
    let proc = a_process(48_797, top);
    let got = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            sys.sys_unshare(CLONE_NEWNS).unwrap();
            let src = format!("/{}/src", top);
            mount(sys, Some("t"), &src, Some("tmpfs"), 0).await.unwrap();
            sys.sys_mkdirat(
                FileDesc::from(AT_FDCWD),
                at(&Some(c(&format!("{}/d", src)))),
                0o755,
            )
            .unwrap();
            mount(sys, Some("t"), &format!("{}/d", src), Some("tmpfs"), 0)
                .await
                .unwrap();
            let clone = |flags| {
                FileDesc::from(
                    sys.sys_open_tree(FileDesc::from(AT_FDCWD), at(&Some(c(&src))), flags)
                        .unwrap(),
                )
            };
            let alone = clone(OPEN_TREE_CLONE);
            let whole = clone(OPEN_TREE_CLONE | AT_RECURSIVE);
            let alone_d = mount_root(sys, alone, "d");
            let whole_d = mount_root(sys, whole, "d");
            // A mount made later where it came from is not in the copy.
            let e = format!("{}/d/e", src);
            sys.sys_mkdirat(FileDesc::from(AT_FDCWD), at(&Some(c(&e))), 0o755)
                .unwrap();
            mount(sys, Some("t"), &e, Some("tmpfs"), 0).await.unwrap();
            let whole_e = mount_root(sys, whole, "d/e");
            // The copy of the mount alone goes on the root of the other.
            let onto = sys.sys_move_mount(
                alone,
                at(&Some(c(""))),
                whole,
                at(&Some(c(""))),
                MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_T_EMPTY_PATH,
            );
            let again = sys.sys_move_mount(
                alone,
                at(&Some(c(""))),
                whole,
                at(&Some(c(""))),
                MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_T_EMPTY_PATH,
            );
            let b = format!("/{}/run/b", top);
            let placed = sys.sys_move_mount(
                whole,
                at(&Some(c(""))),
                FileDesc::from(AT_FDCWD),
                at(&Some(c(&b))),
                MOVE_MOUNT_F_EMPTY_PATH,
            );
            // The same descriptor a second time is the mount where it went.
            let twice = sys.sys_move_mount(
                whole,
                at(&Some(c(""))),
                FileDesc::from(AT_FDCWD),
                at(&Some(c(&b))),
                MOVE_MOUNT_F_EMPTY_PATH,
            );
            // A copy of a copy is made in the namespace that made it only.
            let sub = sys.sys_open_tree(
                FileDesc::from(AT_FDCWD),
                at(&Some(c(&format!("/{}/run/b", top)))),
                OPEN_TREE_CLONE | AT_RECURSIVE | AT_EMPTY_PATH,
            );
            (
                alone_d,
                whole_d,
                whole_e,
                onto,
                again,
                placed,
                twice,
                sub.is_ok(),
            )
        })
    });
    let (alone_d, whole_d, whole_e, onto, again, placed, twice, sub) = got;
    assert!(!alone_d, "a copy of one mount has nothing mounted in it");
    assert!(whole_d, "AT_RECURSIVE copies the mounts under it");
    assert!(!whole_e, "the copy is private: a later mount is not in it");
    assert_eq!(onto, Ok(0), "a copy goes on the root of another copy");
    assert_eq!(again, Err(LxError::EINVAL), "and only once");
    assert_eq!(placed, Ok(0));
    assert_eq!(
        twice,
        Err(LxError::ELOOP),
        "a mount is not moved onto itself"
    );
    assert!(sub, "what was put somewhere is copied as any mount there");
}

/// generic/633 (`hardlink_crossing_mounts`, `rename_crossing_mounts`): a
/// tree made by `open_tree(OPEN_TREE_CLONE)` is a mount of its own, so a
/// `linkat` or `renameat` from a name under its descriptor to the tree it
/// was cloned from crosses mounts and is `EXDEV`, though both name the
/// same filesystem. Inside the clone, both ends on it, it is a plain link.
/// Both used to go through, linking across two mounts. (The clone's own
/// check and the mount comparison of the two walks each catch it now.)
#[test]
fn link_and_rename_from_a_clone_to_its_source_cross_mounts() {
    let top = "clx";
    let proc = a_process(48_798, top);
    let got = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            sys.sys_unshare(CLONE_NEWNS).unwrap();
            let src = format!("/{}/src", top);
            mount(sys, Some("t"), &src, Some("tmpfs"), 0).await.unwrap();
            sys.sys_mkdirat(
                FileDesc::from(AT_FDCWD),
                at(&Some(c(&format!("{}/d", src)))),
                0o755,
            )
            .unwrap();
            sys.sys_openat(
                FileDesc::from(AT_FDCWD),
                at(&Some(c(&format!("{}/f", src)))),
                O_CREAT | O_WRONLY,
                0o644,
            )
            .unwrap();
            // As the test does: the clone is made from a descriptor of the
            // directory itself (`AT_EMPTY_PATH`), and both descriptors
            // name the same directory of the same filesystem.
            let cwd = FileDesc::from(
                sys.sys_openat(
                    FileDesc::from(AT_FDCWD),
                    at(&Some(c(&src))),
                    O_PATH | O_DIRECTORY,
                    0,
                )
                .unwrap() as i32,
            );
            let clone = FileDesc::from(
                sys.sys_open_tree(cwd, at(&Some(c(""))), OPEN_TREE_CLONE | AT_EMPTY_PATH)
                    .unwrap(),
            );
            let link_out = sys.sys_linkat(clone, at(&Some(c("f"))), cwd, at(&Some(c("g"))), 0);
            let rename_out = sys.sys_renameat(clone, at(&Some(c("d"))), cwd, at(&Some(c("e"))));
            let rename_in = sys.sys_renameat(clone, at(&Some(c("d"))), clone, at(&Some(c("e"))));
            (link_out, rename_out, rename_in)
        })
    });
    let (link_out, rename_out, rename_in) = got;
    assert_eq!(link_out, Err(LxError::EXDEV), "linkat out of the clone");
    assert_eq!(rename_out, Err(LxError::EXDEV), "renameat out of the clone");
    assert_eq!(rename_in, Ok(0), "a rename inside the clone is a rename");
}

/// generic/696: an `O_TMPFILE` opened in a cloned tree is given a name there
/// by `linkat(AT_FDCWD, "/proc/self/fd/N", clone, name, AT_SYMLINK_FOLLOW)`.
/// The magic link is on the mount its file was opened from, which the
/// clone check does not follow, so it must not call the two ends different
/// mounts; an absolute path that is not one is still `EXDEV` against a name
/// under the clone's descriptor.
#[test]
fn a_descriptor_link_into_a_clone_is_not_judged_a_crossing() {
    let top = "clmag";
    let proc = a_process(55_111, top);
    let got = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            sys.sys_unshare(CLONE_NEWNS).unwrap();
            let src = format!("/{}/src", top);
            mount(sys, Some("t"), &src, Some("tmpfs"), 0).await.unwrap();
            let dir = FileDesc::from(
                sys.sys_openat(
                    FileDesc::from(AT_FDCWD),
                    at(&Some(c(&src))),
                    O_PATH | O_DIRECTORY,
                    0,
                )
                .unwrap() as i32,
            );
            let clone = FileDesc::from(
                sys.sys_open_tree(dir, at(&Some(c(""))), OPEN_TREE_CLONE | AT_EMPTY_PATH)
                    .unwrap(),
            );
            let proc = sys.linux_process();
            let cwd = FileDesc::from(AT_FDCWD);
            let judge = |from: &str| {
                crate::file::mount_api::across_clones(proc, (cwd, from), (clone, "name"))
            };
            (
                judge("/proc/self/fd/7"),
                judge("/proc/thread-self/fd/7"),
                judge("/proc/1/fd/12"),
                judge(&format!("{}/f", src)),
                judge("/proc/self/fdinfo/7"),
                judge("/proc/self/fd/"),
            )
        })
    });
    assert_eq!(got.0, Ok(()), "/proc/self/fd/N");
    assert_eq!(got.1, Ok(()), "/proc/thread-self/fd/N");
    assert_eq!(got.2, Ok(()), "/proc/<pid>/fd/N");
    assert_eq!(got.3, Err(LxError::EXDEV), "a plain path out of the clone");
    assert_eq!(got.4, Err(LxError::EXDEV), "fdinfo is no magic link");
    assert_eq!(got.5, Err(LxError::EXDEV), "no descriptor number");
}
