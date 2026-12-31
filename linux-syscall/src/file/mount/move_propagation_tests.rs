//! `mount --move` and propagation, by the sequence of xfstests'
//! `generic/589`: a shared tmpfs with a bind of it on itself (two peers,
//! one covering the other), and a bind of another shared mount moved onto
//! it. The moved mount is copied onto the covered peer too, and what is
//! mounted on it later reaches that copy; a mount on a shared one is not
//! moved again, and an unbindable one does not go onto a shared one.

use super::path_tests::{a_process, at, bind, c, mount, roots_at, umount};
use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::format;

const CLONE_NEWNS: usize = 1 << 17;
const MS_MOVE: usize = 0x2000;
const MS_REC: usize = 1 << 14;
const MS_UNBINDABLE: usize = 1 << 17;
const MS_PRIVATE: usize = 1 << 18;
const MS_SHARED: usize = 1 << 20;

fn mkdir(sys: &Syscall<'_>, path: &str) {
    sys.sys_mkdir(at(&Some(c(path))), 0o755).unwrap();
}

#[test]
fn a_move_onto_a_shared_mount_is_copied_onto_its_peers() {
    let top = "mvpr";
    let proc = a_process(48_799, top);
    let got = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let kind = |path: &'static str, flags| async move {
                mount(sys, Some("none"), path, Some("none"), flags).await
            };
            sys.sys_unshare(CLONE_NEWNS).unwrap();
            kind("/", MS_REC | MS_PRIVATE).await.unwrap();
            let dst = format!("/{}/run/b", top);
            let a = format!("/{}/src/d", top);
            let b = format!("/{}/run/c", top);
            // The destination: a shared tmpfs and a bind of it on itself.
            mount(sys, Some("t"), &dst, Some("tmpfs"), 0).await.unwrap();
            mount(sys, Some("none"), &dst, Some("none"), MS_SHARED)
                .await
                .unwrap();
            bind(sys, &dst, &dst).await.unwrap();
            let c_ = format!("{}/c", dst);
            let e_ = format!("{}/e", dst);
            mkdir(sys, &c_);
            mkdir(sys, &e_);
            // The source: a shared tmpfs and its peer, a bind of it.
            mount(sys, Some("t"), &a, Some("tmpfs"), 0).await.unwrap();
            mkdir(sys, &format!("{}/dir", a));
            mount(sys, Some("none"), &a, Some("none"), MS_SHARED)
                .await
                .unwrap();
            bind(sys, &a, &b).await.unwrap();
            let moved = mount(sys, Some(&b), &c_, None, MS_MOVE).await;
            let at_c = roots_at(sys, &c_).len();
            // A mount on the source's peer reaches both copies of the move.
            let a_dir = format!("{}/dir", a);
            mount(sys, Some("t"), &a_dir, Some("tmpfs"), 0)
                .await
                .unwrap();
            let at_c_dir = roots_at(sys, &format!("{}/dir", c_)).len();
            umount(sys, &a_dir, 0).unwrap();
            let after_umount = roots_at(sys, &format!("{}/dir", c_)).len();
            // On a shared mount: not moved again.
            let again = mount(sys, Some(&c_), &e_, None, MS_MOVE).await;
            // An unbindable mount does not go onto a shared one.
            let un = format!("/{}/src", top);
            bind(sys, &un, &b).await.unwrap();
            mount(sys, Some("none"), &b, Some("none"), MS_UNBINDABLE)
                .await
                .unwrap();
            let unbindable = mount(sys, Some(&b), &e_, None, MS_MOVE).await;
            (moved, at_c, at_c_dir, after_umount, again, unbindable)
        })
    });
    let (moved, at_c, at_c_dir, after_umount, again, unbindable) = got;
    assert_eq!(moved, Ok(0));
    assert_eq!(at_c, 2, "the move is copied onto the covered peer");
    assert_eq!(at_c_dir, 2, "a mount on the source's peer reaches both");
    assert_eq!(after_umount, 0, "and its unmount takes both copies");
    assert_eq!(again, Err(LxError::EINVAL), "a mount on a shared one stays");
    assert_eq!(unbindable, Err(LxError::EINVAL));
}
