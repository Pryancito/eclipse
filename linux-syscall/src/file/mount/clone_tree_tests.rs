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
