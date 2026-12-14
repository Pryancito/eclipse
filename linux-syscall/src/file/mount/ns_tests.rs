//! Mount namespaces, by the sequence bubblewrap runs (bubblewrap.c, from
//! `unshare` to the second `pivot_root`): what a process in a namespace of
//! its own mounts is its own, and the root it pivots into is the one it
//! built.

use super::path_tests::{a_process, at, bind, c, exists, mount, umount, MNT_DETACH};
use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::format;
use alloc::vec::Vec;

const CLONE_NEWNS: usize = 1 << 17;
const MS_REC: usize = 1 << 14;
const MS_SLAVE: usize = 1 << 19;
const MS_PRIVATE: usize = 1 << 18;
const MS_RDONLY: usize = 1;
const MS_REMOUNT: usize = 32;
const O_RDONLY_DIRECTORY: usize = 0o200000;

fn chdir(sys: &Syscall<'_>, path: &str) -> SysResult {
    sys.sys_chdir(at(&Some(c(path))))
}

fn mkdir(sys: &Syscall<'_>, path: &str) -> SysResult {
    sys.sys_mkdir(at(&Some(c(path))), 0o755)
}

fn pivot(sys: &Syscall<'_>, new_root: &str, put_old: &str) -> SysResult {
    sys.sys_pivot_root(at(&Some(c(new_root))), at(&Some(c(put_old))))
}

fn mountinfo_points(sys: &Syscall<'_>) -> Vec<String> {
    linux_object::fs::mountinfo_of(sys.linux_process())
        .lines()
        .filter_map(|l| l.split(' ').nth(4).map(String::from))
        .collect()
}

/// bubblewrap's setup, as root, with `/<top>` standing in for the machine:
/// `unshare(CLONE_NEWNS)`, `/` made slave, a tmpfs on the base directory,
/// `newroot` bound on itself, `pivot_root(base, "oldroot")`, a bind of a
/// directory of the old root and of a file into `newroot`, a read-only
/// remount, the old root unmounted, `pivot_root(".", ".")` and the old root
/// taken off with `umount2(".", MNT_DETACH)`.
#[test]
fn bubblewraps_two_pivots_leave_the_root_it_built_and_nothing_outside() {
    let top = "ns_bw";
    let proc = a_process(45_701, top);
    let outsider = a_process(45_702, "ns_bw_out");
    let (steps, after, mounts) = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let mut steps: Vec<(&'static str, SysResult)> = Vec::new();
            let base = format!("/{}/tmp", top);
            steps.push(("mkdir base", mkdir(sys, &base)));
            steps.push(("unshare", sys.sys_unshare(CLONE_NEWNS)));
            steps.push((
                "slave /",
                mount(sys, None, "/", None, MS_SLAVE | MS_REC).await,
            ));
            steps.push((
                "tmpfs",
                mount(sys, Some("tmpfs"), &base, Some("tmpfs"), 0).await,
            ));
            steps.push(("chdir base", chdir(sys, &base)));
            steps.push(("mkdir newroot", mkdir(sys, "newroot")));
            steps.push((
                "bind newroot",
                mount(sys, Some("newroot"), "newroot", None, MS_BIND | MS_REC).await,
            ));
            steps.push(("mkdir oldroot", mkdir(sys, "oldroot")));
            steps.push(("pivot 1", pivot(sys, &base, "oldroot")));
            steps.push(("chdir /", chdir(sys, "/")));
            // setup_newroot: `--ro-bind /<top>/src /src`, `--dev-bind` of a
            // file.
            steps.push(("mkdir /newroot/src", mkdir(sys, "/newroot/src")));
            steps.push((
                "bind src",
                bind(sys, &format!("/oldroot/{}/src", top), "/newroot/src").await,
            ));
            steps.push((
                "ro src",
                mount(
                    sys,
                    Some("none"),
                    "/newroot/src",
                    None,
                    MS_BIND | MS_REMOUNT | MS_RDONLY,
                )
                .await,
            ));
            let file = sys
                .linux_process()
                .lookup_inode("/newroot")
                .and_then(|d| Ok(d.create("null", rcore_fs::vfs::FileType::File, 0o644)?));
            steps.push(("touch null", file.map(|_| 0)));
            steps.push((
                "bind file",
                bind(
                    sys,
                    &format!("/oldroot/{}/src/d/mark", top),
                    "/newroot/null",
                )
                .await,
            ));
            steps.push((
                "private oldroot",
                mount(sys, Some("oldroot"), "oldroot", None, MS_REC | MS_PRIVATE).await,
            ));
            steps.push(("umount oldroot", umount(sys, "oldroot", MNT_DETACH)));
            let oldrootfd = sys.sys_openat(FileDesc::CWD, at(&Some(c("/"))), O_RDONLY_DIRECTORY, 0);
            steps.push(("open /", oldrootfd));
            steps.push(("chdir /newroot", chdir(sys, "/newroot")));
            steps.push(("pivot 2", pivot(sys, ".", ".")));
            if let Ok(fd) = oldrootfd {
                steps.push(("fchdir", sys.sys_fchdir(FileDesc::from(fd))));
            }
            steps.push(("umount .", umount(sys, ".", MNT_DETACH)));
            steps.push(("chdir / 2", chdir(sys, "/")));
            let after = (
                exists(sys, "/src/d/mark"),
                exists(sys, "/null"),
                exists(sys, &format!("/{}", top)),
                exists(sys, "/oldroot"),
                exists(sys, "/newroot"),
                sys.linux_process()
                    .lookup_inode("/src")
                    .and_then(|d| Ok(d.create("w", rcore_fs::vfs::FileType::File, 0o644)?))
                    .is_err(),
            );
            (steps, after, mountinfo_points(sys))
        })
    });
    for (what, got) in &steps {
        assert!(got.is_ok(), "{}: {:?}", what, got);
    }
    let (mark, null, machine, oldroot, newroot, src_ro) = after;
    assert!(mark, "the bound directory is in the new root");
    assert!(null, "the bound file is in the new root");
    assert!(!machine, "the machine's tree is gone from the new root");
    assert!(!oldroot, "the first root's oldroot is gone");
    assert!(!newroot, "newroot is the root now, not a directory in it");
    assert!(src_ro, "--ro-bind wrote");
    assert_eq!(mounts.first().map(String::as_str), Some("/"));
    assert!(mounts.iter().any(|m| m == "/src"), "{:?}", mounts);
    assert!(
        !mounts.iter().any(|m| m.contains("oldroot")),
        "{:?}",
        mounts
    );
    // Nothing of it was mounted for anybody else.
    let seen = on_a_thread(&outsider, move |sys| {
        Box::pin(async move {
            let base = format!("/{}/tmp/newroot", top);
            (exists(sys, &base), mountinfo_points(sys))
        })
    });
    assert!(!seen.0);
    assert!(!seen.1.iter().any(|m| m.contains("ns_bw")), "{:?}", seen.1);
}

/// `unshare(CLONE_NEWNS)` is root's: `CAP_SYS_ADMIN`, as on Linux without a
/// user namespace of one's own.
#[test]
fn a_mount_namespace_of_ones_own_needs_cap_sys_admin() {
    let proc = a_process(45_703, "ns_cap");
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            sys.linux_process().set_resuid(1000, 1000, 1000).unwrap();
            sys.sys_unshare(CLONE_NEWNS)
        })
    });
    assert_eq!(got, Err(LxError::EPERM));
}

/// `pivot_root` in the machine's own namespace is refused: its root is the
/// kernel's.
#[test]
fn pivot_root_without_a_namespace_of_ones_own_is_einval() {
    let proc = a_process(45_704, "ns_init");
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            mkdir(sys, "/ns_init/run/b/old").unwrap();
            pivot(sys, "/ns_init/run/b", "/ns_init/run/b/old")
        })
    });
    assert_eq!(got, Err(LxError::EINVAL));
}
