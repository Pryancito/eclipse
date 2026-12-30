//! A descriptor of `fsmount(2)` used as a directory before `move_mount`
//! puts the mount anywhere, as kselftest's `filesystems/overlayfs` tests
//! make an overlay's layers in a fresh tmpfs, and `FSCONFIG_SET_FD`.

use super::path_tests::{a_process, at, c};
use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use rcore_fs::vfs::FileType;

const CLONE_NEWNS: usize = 1 << 17;
const AT_FDCWD: usize = -100isize as usize;
const O_DIRECTORY: usize = 0o200000;
const FSCONFIG_SET_FD: usize = 5;
const FSCONFIG_CMD_CREATE: usize = 6;
const MOVE_MOUNT_F_EMPTY_PATH: usize = 4;

fn fsmount_of_tmpfs(sys: &Syscall<'_>) -> FileDesc {
    let name = c("tmpfs");
    let ctx = sys.sys_fsopen(at(&Some(name)), 0).unwrap();
    let ctx = FileDesc::from(ctx);
    sys.sys_fsconfig(ctx, FSCONFIG_CMD_CREATE, at(&None), at(&None), 0)
        .unwrap();
    let m = sys.sys_fsmount(ctx, 0, 0).unwrap();
    sys.sys_close(ctx).unwrap();
    FileDesc::from(m)
}

fn path_of(sys: &Syscall<'_>, fd: FileDesc) -> String {
    let file = sys.linux_process().get_file(fd).unwrap();
    linux_object::fs::path_now(file.path())
}

#[test]
fn fsmount_descriptor_is_a_directory_until_it_is_moved() {
    let top = "fsmd";
    let proc = a_process(48_794, top);
    let got = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            sys.sys_unshare(CLONE_NEWNS).unwrap();
            let m = fsmount_of_tmpfs(sys);
            let w = c("w");
            let made = sys.sys_mkdirat(m, at(&Some(w.clone())), 0o755);
            let again = sys.sys_mkdirat(m, at(&Some(w.clone())), 0o755);
            let wfd = FileDesc::from(
                sys.sys_openat(m, at(&Some(w.clone())), O_DIRECTORY, 0)
                    .unwrap(),
            );
            let before = path_of(sys, wfd);
            // A file made from the directory descriptor of the layer.
            let f = c("f");
            let inner = sys.sys_mkdirat(wfd, at(&Some(f)), 0o755);
            let target = format!("/{}/run/b", top);
            let moved = sys.sys_move_mount(
                m,
                at(&Some(c(""))),
                FileDesc::from(AT_FDCWD),
                at(&Some(c(&target))),
                MOVE_MOUNT_F_EMPTY_PATH,
            );
            let seen = sys
                .linux_process()
                .lookup_inode(&format!("{}/w/f", target))
                .map(|i| i.metadata().unwrap().type_);
            let twice = sys.sys_move_mount(
                m,
                at(&Some(c(""))),
                FileDesc::from(AT_FDCWD),
                at(&Some(c(&format!("/{}/run/c", top)))),
                MOVE_MOUNT_F_EMPTY_PATH,
            );
            // The descriptor of the mount goes; the files keep it.
            sys.sys_close(m).unwrap();
            let after = path_of(sys, wfd);
            // Not a layer option of a tmpfs.
            let ctx = FileDesc::from(sys.sys_fsopen(at(&Some(c("tmpfs"))), 0).unwrap());
            let set_fd = sys.sys_fsconfig(
                ctx,
                FSCONFIG_SET_FD,
                at(&Some(c("lowerdir+"))),
                at(&None),
                usize::from(wfd),
            );
            let info = linux_object::fs::mountinfo_of(sys.linux_process());
            let listed: Vec<String> = info
                .lines()
                .filter(|l| l.contains(&target))
                .map(String::from)
                .collect();
            (
                made, again, before, inner, moved, after, seen, twice, set_fd, listed,
            )
        })
    });
    let (made, again, before, inner, moved, after, seen, twice, set_fd, listed) = got;
    assert_eq!(made, Ok(0));
    assert_eq!(again, Err(LxError::EEXIST));
    assert_eq!(
        before, "/w",
        "named from the mount's own root while it is nowhere"
    );
    assert_eq!(inner, Ok(0));
    assert_eq!(moved, Ok(0));
    assert_eq!(after, "/fsmd/run/b/w", "named from where the mount went");
    assert_eq!(seen, Ok(FileType::Dir), "what was made in it is there");
    assert_eq!(twice, Err(LxError::EINVAL), "it went once");
    assert_eq!(set_fd, Err(LxError::EINVAL));
    assert_eq!(listed.len(), 1, "{:?}", listed);
    assert!(listed[0].contains(" - tmpfs "), "{:?}", listed);
}

const OPEN_TREE_CLONE: usize = 1;
const O_PATH: usize = 0o10000000;

#[test]
fn open_tree_clone_names_its_files_from_its_own_root() {
    let top = "otcl";
    let proc = a_process(48_796, top);
    let got = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            sys.sys_unshare(CLONE_NEWNS).unwrap();
            let src = c(&format!("/{}/src", top));
            let t = FileDesc::from(
                sys.sys_open_tree(FileDesc::from(AT_FDCWD), at(&Some(src)), OPEN_TREE_CLONE)
                    .unwrap(),
            );
            let d = FileDesc::from(
                sys.sys_openat(t, at(&Some(c("d"))), O_DIRECTORY | O_PATH, 0)
                    .unwrap(),
            );
            let before = path_of(sys, d);
            // The kernel finds it again by the path it keeps.
            let kept = sys.linux_process().get_file(d).unwrap().path().clone();
            let found = sys
                .linux_process()
                .lookup_inode(&format!("{}/mark", kept))
                .map(|i| i.metadata().unwrap().type_);
            let line =
                linux_object::fs::mount_fd::shown(&format!("lowerdir+={}", kept)).into_owned();
            let target = format!("/{}/run/c", top);
            let moved = sys.sys_move_mount(
                t,
                at(&Some(c(""))),
                FileDesc::from(AT_FDCWD),
                at(&Some(c(&target))),
                MOVE_MOUNT_F_EMPTY_PATH,
            );
            let after = path_of(sys, d);
            (before, found, line, moved, after)
        })
    });
    let (before, found, line, moved, after) = got;
    assert_eq!(before, "/d");
    assert_eq!(found, Ok(FileType::File));
    assert_eq!(line, "lowerdir+=/d");
    assert_eq!(moved, Ok(0));
    assert_eq!(after, "/otcl/run/c/d");
}

#[test]
fn override_creds_is_shown_as_the_bare_flag() {
    let line = linux_object::fs::mount_fd::shown("rw,override_creds=3fffffffff,metacopy=on");
    assert_eq!(line, "rw,override_creds,metacopy=on");
}
