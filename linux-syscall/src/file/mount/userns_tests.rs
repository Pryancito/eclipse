//! User namespaces, by what bubblewrap does when an ordinary user runs it:
//! `unshare(CLONE_NEWUSER | CLONE_NEWNS)`, `deny` to `setgroups`, its own
//! uid and gid mapped to 0, then the mounts and `pivot_root` of a sandbox.
//! And what a user namespace does not give: power over the machine, or over
//! the mounts the machine handed it.

use super::path_tests::{a_process, at, bind, c, exists, mount, umount, MNT_DETACH};
use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::format;
use alloc::vec::Vec;
use linux_object::process::{IdKind, OVERFLOW_ID};

const CLONE_NEWNS: usize = 1 << 17;
const CLONE_NEWUSER: usize = 1 << 28;
const MS_REC: usize = 1 << 14;
const MS_SLAVE: usize = 1 << 19;
const MS_RDONLY: usize = 1;
const MS_REMOUNT: usize = 32;

fn mkdir(sys: &Syscall<'_>, path: &str) -> SysResult {
    sys.sys_mkdir(at(&Some(c(path))), 0o755)
}

/// What bubblewrap writes to `/proc/self/{setgroups,uid_map,gid_map}`, with
/// the checks the files make ([`linux_object::fs`]'s `id_map`).
fn map_self_to_root(sys: &Syscall<'_>) -> Result<(), LxError> {
    let lp = sys.linux_process();
    let ns = lp.user_ns();
    let creds = lp.credentials();
    let admin = creds.ns_capable(&ns, CAP_SYS_ADMIN);
    ns.write_setgroups("deny\n")?;
    let parent = ns.parent().cloned().ok_or(LxError::EPERM)?;
    let setuid = creds.ns_capable(&parent, linux_object::process::CAP_SETUID);
    ns.write_map(
        IdKind::Uid,
        "0 1000 1\n",
        &creds.user_ns,
        (creds.euid, creds.egid),
        setuid,
        admin,
    )?;
    ns.write_map(
        IdKind::Gid,
        "0 1000 1\n",
        &creds.user_ns,
        (creds.euid, creds.egid),
        setuid,
        admin,
    )
}

#[test]
fn an_ordinary_user_builds_bubblewraps_sandbox_and_is_root_only_inside_it() {
    let top = "uns_bw";
    let proc = a_process(45_711, top);
    let (steps, ids, caps) = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let mut steps: Vec<(&'static str, SysResult)> = Vec::new();
            let base = format!("/{}/tmp", top);
            steps.push(("mkdir base", mkdir(sys, &base)));
            let lp = sys.linux_process();
            lp.set_resgid(1000, 1000, 1000).unwrap();
            lp.set_resuid(1000, 1000, 1000).unwrap();
            steps.push((
                "plain unshare NEWNS refused",
                match sys.sys_unshare(CLONE_NEWNS) {
                    Err(LxError::EPERM) => Ok(0),
                    other => Err(other.err().unwrap_or(LxError::EEXIST)),
                },
            ));
            steps.push(("unshare", sys.sys_unshare(CLONE_NEWUSER | CLONE_NEWNS)));
            let before_map = sys.sys_getuid();
            steps.push(("maps", map_self_to_root(sys).map(|_| 0)));
            let ids = (before_map, sys.sys_getuid(), sys.sys_getegid());
            steps.push((
                "slave /",
                mount(sys, None, "/", None, MS_SLAVE | MS_REC).await,
            ));
            steps.push((
                "tmpfs",
                mount(sys, Some("tmpfs"), &base, Some("tmpfs"), 0).await,
            ));
            steps.push((
                "proc refused",
                match mount(sys, Some("proc"), &base, Some("proc"), 0).await {
                    Err(LxError::EPERM) => Ok(0),
                    other => Err(other.err().unwrap_or(LxError::EEXIST)),
                },
            ));
            steps.push(("chdir base", sys.sys_chdir(at(&Some(c(&base))))));
            steps.push(("mkdir newroot", mkdir(sys, "newroot")));
            steps.push((
                "bind newroot",
                mount(sys, Some("newroot"), "newroot", None, MS_BIND | MS_REC).await,
            ));
            steps.push(("mkdir oldroot", mkdir(sys, "oldroot")));
            steps.push((
                "pivot",
                sys.sys_pivot_root(at(&Some(c(&base))), at(&Some(c("oldroot")))),
            ));
            steps.push(("mkdir /newroot/src", mkdir(sys, "/newroot/src")));
            steps.push((
                "bind src",
                bind(sys, &format!("/oldroot/{}/src", top), "/newroot/src").await,
            ));
            steps.push(("src there", Ok(exists(sys, "/newroot/src/d/mark") as usize)));
            let creds = sys.linux_process().credentials();
            let caps = (
                creds.capable(CAP_SYS_ADMIN),
                creds.ns_capable(&creds.user_ns, CAP_SYS_ADMIN),
                // A file the machine's root owns is nobody's here.
                sys.linux_process()
                    .lookup_inode("/oldroot")
                    .and_then(|i| Ok(i.metadata()?))
                    .map(|mut m| {
                        sys.linux_process().view_metadata(&mut m);
                        m.uid as u32
                    }),
            );
            (steps, ids, caps)
        })
    });
    for (what, got) in &steps {
        assert!(got.is_ok(), "{}: {:?}", what, got);
    }
    assert_eq!(
        ids.0,
        Ok(OVERFLOW_ID as usize),
        "no map yet: the overflow id"
    );
    assert_eq!(ids.1, Ok(0), "uid 1000 is root inside");
    assert_eq!(ids.2, Ok(0), "gid 1000 is root inside");
    assert!(!caps.0, "no capability over the machine");
    assert!(caps.1, "every capability over its own namespace");
    assert_eq!(caps.2, Ok(OVERFLOW_ID));
}

/// What the machine mounted read-only stays read-only in a sandbox, and a
/// mount the sandbox was handed goes only with its parent.
#[test]
fn a_less_privileged_copy_cannot_undo_the_mounts_it_was_handed() {
    let top = "uns_lock";
    let proc = a_process(45_712, top);
    let got = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let ro = format!("/{}/run/b", top);
            let mut steps: Vec<(&'static str, SysResult)> = Vec::new();
            // Root, in a mount namespace of its own: a read-only tmpfs.
            steps.push(("root unshare", sys.sys_unshare(CLONE_NEWNS)));
            steps.push((
                "ro tmpfs",
                mount(sys, Some("tmpfs"), &ro, Some("tmpfs"), MS_RDONLY).await,
            ));
            let lp = sys.linux_process();
            lp.set_resgid(1000, 1000, 1000).unwrap();
            lp.set_resuid(1000, 1000, 1000).unwrap();
            steps.push(("unshare", sys.sys_unshare(CLONE_NEWUSER | CLONE_NEWNS)));
            let refused = (
                mount(sys, Some("none"), &ro, None, MS_REMOUNT | MS_BIND).await,
                umount(sys, &ro, MNT_DETACH),
                mount(
                    sys,
                    Some(&format!("/{}/run", top)),
                    &format!("/{}/src", top),
                    None,
                    MS_BIND,
                )
                .await,
            );
            steps.push((
                "rbind",
                mount(
                    sys,
                    Some(&format!("/{}/run", top)),
                    &format!("/{}/src", top),
                    None,
                    MS_BIND | MS_REC,
                )
                .await,
            ));
            steps.push((
                "remount ro again",
                mount(
                    sys,
                    Some("none"),
                    &ro,
                    None,
                    MS_REMOUNT | MS_BIND | MS_RDONLY,
                )
                .await,
            ));
            (steps, refused)
        })
    });
    let (steps, refused) = got;
    for (what, got) in &steps {
        assert!(got.is_ok(), "{}: {:?}", what, got);
    }
    assert_eq!(refused.0, Err(LxError::EPERM), "a remount read-write");
    assert_eq!(
        refused.1,
        Err(LxError::EINVAL),
        "an unmount of a locked mount"
    );
    assert_eq!(
        refused.2,
        Err(LxError::EINVAL),
        "a bind without its locked submount"
    );
}

/// A map is the owner's to write once, and only for its own id.
#[test]
fn an_ordinary_user_maps_only_its_own_id() {
    let proc = a_process(45_713, "uns_map");
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let lp = sys.linux_process();
            lp.set_resgid(1000, 1000, 1000).unwrap();
            lp.set_resuid(1000, 1000, 1000).unwrap();
            sys.sys_unshare(CLONE_NEWUSER).unwrap();
            let ns = lp.user_ns();
            let creds = lp.credentials();
            let ids = (creds.euid, creds.egid);
            (
                ns.write_map(IdKind::Uid, "0 0 1", &creds.user_ns, ids, false, true),
                ns.write_map(IdKind::Gid, "0 1000 1", &creds.user_ns, ids, false, true),
                sys.sys_setgroups(0, UserInPtr::from(0)),
            )
        })
    });
    assert_eq!(got.0, Err(LxError::EPERM), "someone else's uid");
    assert_eq!(
        got.1,
        Err(LxError::EPERM),
        "its gid before setgroups says deny"
    );
    assert_eq!(got.2, Err(LxError::EPERM), "setgroups with no gid map");
}

/// Chromium's sandbox: an ordinary user makes a user namespace, maps itself
/// to 0, and chroots, which `CAP_SYS_CHROOT` in that namespace allows; then
/// `/proc` is out of its reach. Out of the namespace, the same user is
/// refused.
#[test]
fn an_ordinary_user_chroots_inside_its_own_user_namespace() {
    let top = "uns_chroot";
    let proc = a_process(45_733, top);
    let steps = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let jail = format!("/{}/jail", top);
            let mut steps: Vec<(&'static str, SysResult)> = Vec::new();
            steps.push(("mkdir", mkdir(sys, &jail)));
            let lp = sys.linux_process();
            lp.set_resgid(1000, 1000, 1000).unwrap();
            lp.set_resuid(1000, 1000, 1000).unwrap();
            let path = c(&jail);
            steps.push((
                "refused outside",
                match sys.sys_chroot(at(&Some(path.clone()))) {
                    Err(LxError::EPERM) => Ok(0),
                    other => Err(other.err().unwrap_or(LxError::EEXIST)),
                },
            ));
            steps.push(("unshare", sys.sys_unshare(CLONE_NEWUSER)));
            steps.push(("maps", map_self_to_root(sys).map(|_| 0)));
            steps.push((
                "/proc is there before",
                lp.lookup_inode("/proc/self/fdinfo").map(|_| 0),
            ));
            steps.push(("chroot inside", sys.sys_chroot(at(&Some(path)))));
            // What Chromium checks next: the jail has no `/proc`, and no
            // shortcut to the kernel's own reaches it.
            for gone in [
                "/proc",
                "/proc/self/exe",
                "/proc/self/fd",
                "/sys",
                "/dev/null",
            ] {
                steps.push((
                    gone,
                    match lp.lookup_inode(gone) {
                        Err(LxError::ENOENT) => Ok(0),
                        other => Err(other.err().unwrap_or(LxError::EEXIST)),
                    },
                ));
            }
            steps.push((
                "/ is the jail",
                match lp.lookup_inode(&jail) {
                    Err(LxError::ENOENT) => Ok(0),
                    other => Err(other.err().unwrap_or(LxError::EEXIST)),
                },
            ));
            steps
        })
    });
    for (what, r) in steps {
        assert_eq!(r, Ok(0), "{}", what);
    }
}
