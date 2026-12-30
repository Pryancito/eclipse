//! `mount_setattr(2)` by LTP's `mount_setattr02` (propagation) and what
//! `mount_setattr01` asks of the flags, on a tmpfs of a namespace of its own.

use super::path_tests::{a_process, at, bind, c, mount};
use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use rcore_fs::vfs::FileType;

const CLONE_NEWNS: usize = 1 << 17;
const MS_REC: usize = 1 << 14;
const MS_PRIVATE: u64 = 1 << 18;
const MS_SLAVE: u64 = 1 << 19;
const MS_SHARED: u64 = 1 << 20;
const AT_FDCWD: usize = -100isize as usize;
const MOUNT_ATTR_RDONLY: u64 = 0x1;
const MOUNT_ATTR_NOSUID: u64 = 0x2;
const MOUNT_ATTR_NOATIME: u64 = 0x10;
const MOUNT_ATTR__ATIME: u64 = 0x70;
const MOUNT_ATTR_NOSYMFOLLOW: u64 = 0x20_0000;

fn setattr(sys: &Syscall<'_>, path: &str, set: u64, clr: u64, prop: u64) -> SysResult {
    let attr = [set, clr, prop, 0u64];
    setattr_raw(sys, path, &attr, 32)
}

fn setattr_raw(sys: &Syscall<'_>, path: &str, attr: &[u64], size: usize) -> SysResult {
    let p = c(path);
    sys.sys_mount_setattr(
        FileDesc::from(AT_FDCWD),
        at(&Some(p)),
        0,
        UserInPtr::from(attr.as_ptr() as usize),
        size,
    )
}

/// The optional fields and the mount options of the line at `point`.
fn line_at(sys: &Syscall<'_>, point: &str) -> (String, String) {
    let info = linux_object::fs::mountinfo_of(sys.linux_process());
    let line = info
        .lines()
        .filter(|l| l.split(' ').nth(4) == Some(point))
        .last()
        .unwrap_or("")
        .to_string();
    let fields: Vec<&str> = line.split(' ').collect();
    let opts = fields.get(5).copied().unwrap_or("").to_string();
    let rest = fields.get(6..).map(|f| f.join(" ")).unwrap_or_default();
    let optional = rest.split(" - ").next().unwrap_or("").to_string();
    (optional, opts)
}

#[test]
fn mount_setattr_changes_propagation_like_mount_setattr02() {
    let top = "msa_prop";
    let proc = a_process(48_790, top);
    let got = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let t = format!("/{}/run", top);
            let slave = format!("{}/slave", t);
            sys.sys_unshare(CLONE_NEWNS).unwrap();
            mount(sys, None, "/", None, MS_REC | MS_PRIVATE as usize)
                .await
                .unwrap();
            mount(sys, Some("ltp"), &t, Some("tmpfs"), 0).await.unwrap();
            sys.sys_mkdir(at(&Some(c(&slave))), 0o777).unwrap();
            let mut seen = Vec::new();
            seen.push(("nothing", setattr(sys, &t, 0, 0, 0), line_at(sys, &t).0));
            seen.push(("-1", setattr(sys, &t, 0, 0, u64::MAX), line_at(sys, &t).0));
            seen.push((
                "two",
                setattr(sys, &t, 0, 0, MS_SHARED | MS_SLAVE),
                line_at(sys, &t).0,
            ));
            seen.push((
                "shared",
                setattr(sys, &t, 0, 0, MS_SHARED),
                line_at(sys, &t).0,
            ));
            bind(sys, &t, &slave).await.unwrap();
            seen.push(("bind", Ok(0), line_at(sys, &slave).0));
            seen.push((
                "slave",
                setattr(sys, &slave, 0, 0, MS_SLAVE),
                line_at(sys, &slave).0,
            ));
            seen.push((
                "private",
                setattr(sys, &t, 0, 0, MS_PRIVATE),
                line_at(sys, &t).0,
            ));
            seen.push((
                "not a mount",
                setattr(sys, &format!("/{}/src", top), 0, 0, MS_SHARED),
                String::new(),
            ));
            seen
        })
    });
    let r = |i: usize| &got[i];
    assert_eq!(r(0).1, Ok(0));
    assert!(!r(0).2.contains("shared"), "{:?}", r(0));
    assert_eq!(r(1).1, Err(LxError::EINVAL));
    assert_eq!(r(2).1, Err(LxError::EINVAL));
    assert_eq!(r(3).1, Ok(0));
    assert!(r(3).2.contains("shared:"), "{:?}", r(3));
    assert!(
        r(4).2.contains("shared:"),
        "a bind of a shared mount is its peer: {:?}",
        r(4)
    );
    assert_eq!(r(5).1, Ok(0));
    assert!(
        r(5).2.contains("master:") && !r(5).2.contains("shared:"),
        "{:?}",
        r(5)
    );
    assert_eq!(r(6).1, Ok(0));
    assert!(!r(6).2.contains("shared:"), "{:?}", r(6));
    assert_eq!(r(7).1, Err(LxError::EINVAL));
}

#[test]
fn mount_setattr_sets_and_clears_the_mounts_flags() {
    let top = "msa_flags";
    let proc = a_process(48_792, top);
    let got = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let t = format!("/{}/run", top);
            sys.sys_unshare(CLONE_NEWNS).unwrap();
            mount(sys, Some("ltp"), &t, Some("tmpfs"), 0).await.unwrap();
            let dir = sys.linux_process().lookup_inode(&t).unwrap();
            dir.create("d", FileType::Dir, 0o755).unwrap();
            let l = dir.create("l", FileType::SymLink, 0o777).unwrap();
            l.write_at(0, b"d").unwrap();
            let lp = sys.linux_process();
            let mut seen = Vec::new();
            setattr(sys, &t, MOUNT_ATTR_RDONLY | MOUNT_ATTR_NOSUID, 0, 0).unwrap();
            let (_, opts) = line_at(sys, &t);
            let create = lp
                .lookup_inode(&t)
                .and_then(|d| Ok(d.create("f", FileType::File, 0o644)?));
            seen.push((opts, create.is_err()));
            setattr(sys, &t, 0, MOUNT_ATTR_RDONLY, 0).unwrap();
            let (_, opts) = line_at(sys, &t);
            let create = lp
                .lookup_inode(&t)
                .and_then(|d| Ok(d.create("f", FileType::File, 0o644)?));
            seen.push((opts, create.is_err()));
            setattr(sys, &t, MOUNT_ATTR_NOSYMFOLLOW, 0, 0).unwrap();
            let (_, opts) = line_at(sys, &t);
            let walk = lp.lookup_inode(&format!("{}/l/", t)).err();
            let lstat = lp
                .lookup_inode_at(FileDesc::CWD, &format!("{}/l", t), false)
                .is_ok();
            seen.push((opts, walk == Some(LxError::ELOOP) && lstat));
            setattr(sys, &t, MOUNT_ATTR_NOATIME, MOUNT_ATTR__ATIME, 0).unwrap();
            seen.push((line_at(sys, &t).1, true));
            // An atime mode without clearing the old one, a short struct and
            // one with bytes this kernel does not know.
            let bad = (
                setattr(sys, &t, MOUNT_ATTR_NOATIME, 0, 0),
                setattr_raw(sys, &t, &[0, 0], 16),
                setattr_raw(sys, &t, &[MOUNT_ATTR_RDONLY, 0, 0, 0, 1], 40),
            );
            (seen, bad)
        })
    });
    let (seen, bad) = got;
    assert!(
        seen[0].0.starts_with("ro") && seen[0].0.contains("nosuid"),
        "{:?}",
        seen[0]
    );
    assert!(seen[0].1, "read-only refuses a create");
    assert!(
        seen[1].0.starts_with("rw") && seen[1].0.contains("nosuid"),
        "{:?}",
        seen[1]
    );
    assert!(!seen[1].1, "writable again");
    assert!(seen[2].0.contains("nosymfollow"), "{:?}", seen[2]);
    assert!(
        seen[2].1,
        "nosymfollow: a walk through the link is ELOOP, lstat works"
    );
    assert!(
        seen[3].0.contains("noatime") && !seen[3].0.contains("relatime"),
        "{:?}",
        seen[3]
    );
    assert_eq!(bad.0, Err(LxError::EINVAL));
    assert_eq!(bad.1, Err(LxError::EINVAL));
    assert_eq!(bad.2, Err(LxError::E2BIG));
}
