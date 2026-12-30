//! Mount propagation between namespaces, by the sequences of LTP's
//! `mountns01` (shared), `mountns03` (slave) and `mountns04` (unbindable):
//! one process unshares, binds a directory on itself and changes its type,
//! and a second process is in a copy of that namespace.

use super::path_tests::{a_process, at, bind, c, exists, mount, umount};
use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::format;
use alloc::sync::Arc;
use alloc::vec::Vec;
use linux_object::thread::ThreadExt;
use zircon_object::task::{Process, Thread};

const CLONE_NEWNS: usize = 1 << 17;
const MS_REC: usize = 1 << 14;
const MS_UNBINDABLE: usize = 1 << 17;
const MS_PRIVATE: usize = 1 << 18;
const MS_SLAVE: usize = 1 << 19;
const MS_SHARED: usize = 1 << 20;

fn mkdir(sys: &Syscall<'_>, path: &str) -> SysResult {
    sys.sys_mkdir(at(&Some(c(path))), 0o755)
}

fn touch(sys: &Syscall<'_>, path: &str) {
    let (dir, name) = path.rsplit_once('/').unwrap();
    sys.linux_process()
        .lookup_inode(dir)
        .unwrap()
        .create(name, rcore_fs::vfs::FileType::File, 0o644)
        .unwrap();
}

/// The first process (`pid`, tree `/<top>`): in a namespace of its own with
/// `/` private, `a` and `b` made, `b/B` in `b`, `a` bound on itself and given
/// the type `kind`. The second (`pid + 1`) is put in a copy of it, as
/// `clone(CLONE_NEWNS)` would.
fn two_namespaces(pid: u64, top: &'static str, kind: usize) -> Two {
    let first = a_process(pid, top);
    let second = a_process(pid + 1, &format!("{}_2", top));
    // Threads that never run keep both alive between the calls: the
    // first's once it has its namespace (`unshare` wants it alone).
    let keep_second = Thread::create_linux(&second).unwrap();
    let (copy, keep_first) = on_a_thread(&first, move |sys| {
        Box::pin(async move {
            let a = format!("/{}/a", top);
            let b = format!("/{}/b", top);
            sys.sys_unshare(CLONE_NEWNS).unwrap();
            mount(sys, Some("none"), "/", Some("none"), MS_REC | MS_PRIVATE)
                .await
                .unwrap();
            mkdir(sys, &a).unwrap();
            mkdir(sys, &b).unwrap();
            touch(sys, &format!("{}/A", a));
            touch(sys, &format!("{}/B", b));
            bind(sys, &a, &a).await.unwrap();
            mount(sys, Some("none"), &a, Some("none"), kind)
                .await
                .unwrap();
            let lp = sys.linux_process();
            let keep = Thread::create_linux(sys.zircon_process()).unwrap();
            (lp.copy_mnt_ns(lp.user_ns()).unwrap().into_namespace(), keep)
        })
    });
    let leaders = [keep_first, keep_second];
    second.linux().join_mnt_ns(copy).unwrap();
    (first, second, leaders)
}

type Two = (Arc<Process>, Arc<Process>, [Arc<Thread>; 2]);

fn b_seen_in_a(proc: &Arc<Process>, top: &'static str) -> bool {
    on_a_thread(proc, move |sys| {
        Box::pin(async move { exists(sys, &format!("/{}/a/B", top)) })
    })
}

fn bind_b_on_a(proc: &Arc<Process>, top: &'static str) -> SysResult {
    on_a_thread(proc, move |sys| {
        Box::pin(async move { bind(sys, &format!("/{}/b", top), &format!("/{}/a", top)).await })
    })
}

fn umount_a(proc: &Arc<Process>, top: &'static str) -> SysResult {
    on_a_thread(proc, move |sys| {
        Box::pin(async move { umount(sys, &format!("/{}/a", top), 0) })
    })
}

fn mountinfo_at(proc: &Arc<Process>, point: String) -> Vec<String> {
    on_a_thread(proc, move |sys| {
        Box::pin(async move {
            linux_object::fs::mountinfo_of(sys.linux_process())
                .lines()
                .filter(|l| l.split(' ').nth(4) == Some(point.as_str()))
                .map(String::from)
                .collect()
        })
    })
}

/// `mountns01`: a mount on a shared mount is made on its peer in the other
/// namespace, and so is the unmount, both ways.
#[test]
fn a_shared_mount_and_its_copy_see_each_others_mounts() {
    let top = "pg_shared";
    let (first, second, _leaders) = two_namespaces(48_770, top, MS_SHARED);
    assert!(!b_seen_in_a(&second, top));
    bind_b_on_a(&first, top).unwrap();
    assert!(b_seen_in_a(&first, top));
    assert!(b_seen_in_a(&second, top), "the mount reached the peer");
    umount_a(&first, top).unwrap();
    assert!(!b_seen_in_a(&second, top), "the unmount reached the peer");
    assert!(exists_a(&second, top), "the peer itself stays");
    bind_b_on_a(&second, top).unwrap();
    assert!(b_seen_in_a(&first, top), "and back from the copy");
    umount_a(&second, top).unwrap();
    assert!(!b_seen_in_a(&first, top));
    let lines = mountinfo_at(&first, format!("/{}/a", top));
    assert_eq!(lines.len(), 1, "{:?}", lines);
    assert!(lines[0].contains(" shared:"), "{}", lines[0]);
    umount_a(&first, top).unwrap();
}

fn exists_a(proc: &Arc<Process>, top: &'static str) -> bool {
    on_a_thread(proc, move |sys| {
        Box::pin(async move { exists(sys, &format!("/{}/a/A", top)) })
    })
}

/// `mountns03`: a slave receives what is mounted on its master, and what is
/// mounted on it reaches nobody.
#[test]
fn a_slave_receives_and_does_not_send() {
    let top = "pg_slave";
    let (first, second, _leaders) = two_namespaces(48_772, top, MS_SHARED);
    on_a_thread(&second, move |sys| {
        Box::pin(async move {
            mount(
                sys,
                Some("none"),
                &format!("/{}/a", top),
                Some("none"),
                MS_SLAVE,
            )
            .await
        })
    })
    .unwrap();
    bind_b_on_a(&first, top).unwrap();
    assert!(b_seen_in_a(&second, top), "the mount reached the slave");
    umount_a(&first, top).unwrap();
    assert!(!b_seen_in_a(&second, top), "the unmount reached the slave");
    bind_b_on_a(&second, top).unwrap();
    assert!(b_seen_in_a(&second, top));
    assert!(!b_seen_in_a(&first, top), "nothing goes back from a slave");
    assert!(exists_a(&first, top));
    let lines = mountinfo_at(&second, format!("/{}/a", top));
    assert!(lines[0].contains(" master:"), "{:?}", lines);
}

/// A private mount, and its copy, keep their mounts to themselves.
#[test]
fn a_private_mount_and_its_copy_share_nothing() {
    let top = "pg_private";
    let (first, second, _leaders) = two_namespaces(48_774, top, MS_PRIVATE);
    bind_b_on_a(&first, top).unwrap();
    assert!(!b_seen_in_a(&second, top));
    bind_b_on_a(&second, top).unwrap();
    umount_a(&first, top).unwrap();
    assert!(b_seen_in_a(&second, top));
}

/// `mountns04`: an unbindable mount is not bound anywhere.
#[test]
fn an_unbindable_mount_cannot_be_bound() {
    let top = "pg_unbind";
    let (first, _second, _leaders) = two_namespaces(48_776, top, MS_UNBINDABLE);
    let got = on_a_thread(&first, move |sys| {
        Box::pin(async move { bind(sys, &format!("/{}/a", top), &format!("/{}/b", top)).await })
    });
    assert_eq!(got, Err(LxError::EINVAL));
    let lines = mountinfo_at(&first, format!("/{}/a", top));
    assert!(lines[0].contains(" unbindable"), "{:?}", lines);
}

/// Exactly one propagation type a call.
#[test]
fn two_propagation_types_at_once_are_einval() {
    let top = "pg_two";
    let first = a_process(48_778, top);
    let got = on_a_thread(&first, move |sys| {
        Box::pin(async move {
            sys.sys_unshare(CLONE_NEWNS).unwrap();
            mount(sys, Some("none"), "/", Some("none"), MS_SHARED | MS_SLAVE).await
        })
    });
    assert_eq!(got, Err(LxError::EINVAL));
}
