//! The mount flags `statfs(2)` and `fstatfs(2)` report in `f_flags`, as
//! Linux 6.18 reports them (measured there with glibc and musl):
//! `ST_VALID`, `ST_RELATIME` (the default every one of these mounts has),
//! and read-only, nosuid, nodev and noexec from the mount the
//! path is on -- through links, from the working directory, and for a bind
//! remounted read-only apart from its source.
//!
//! Every test has a top directory, a pid and a mount namespace of its own:
//! the initial mount table and the path cache are shared by every process
//! in this binary.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use linux_object::process::{FsInfo, LinuxProcess};
use rcore_fs::vfs::{FileType, INode};
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

const MS_RDONLY: usize = 1;
const MS_NOSUID: usize = 2;
const MS_NODEV: usize = 4;
const MS_NOEXEC: usize = 8;
const MS_REMOUNT: usize = 32;
const MS_BIND: usize = 4096;
const MNT_DETACH: usize = 2;

/// `include/linux/statfs.h`, written out rather than imported: what is
/// asked is whether the kernel's bits are these.
const ST_RDONLY: usize = 0x0001;
const ST_NOSUID: usize = 0x0002;
const ST_NODEV: usize = 0x0004;
const ST_NOEXEC: usize = 0x0008;
const ST_VALID: usize = 0x0020;
/// Every mount here is asked for no access-time mode, which `path_mount()`
/// makes relatime: Linux reports it on all of them (see `atime_tests`).
const ST_RELATIME: usize = 0x1000;

/// A root process whose root holds, under `/<top>`, the directories `n`,
/// `r`, `e` and `b`, each with a file `f` and a directory `d`, and a link
/// `l` -> `/<top>/n`.
fn a_process(pid: KoID, top: &str) -> Arc<Process> {
    let lp = LinuxProcess::new(RamFS::new(), 0);
    let top_dir = lp.root_inode().create(top, FileType::Dir, 0o755).unwrap();
    for name in ["n", "r", "e", "b"] {
        let dir = top_dir.create(name, FileType::Dir, 0o755).unwrap();
        dir.create("f", FileType::File, 0o644).unwrap();
        dir.create("d", FileType::Dir, 0o755).unwrap();
    }
    let link: Arc<dyn INode> = top_dir.create("l", FileType::SymLink, 0o777).unwrap();
    link.write_at(0, format!("/{}/n", top).as_bytes()).unwrap();
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, top, lp).unwrap()
}

/// The type every mount here is made with: one this kernel records and
/// makes nothing for, so the files the process put under each mount point
/// are still there to ask about. A tmpfs is a fresh filesystem now, as in
/// Linux, and would hide them.
const LINE_FSTYPE: &str = "debugfs";

/// Every test here runs in a mount namespace of its own. The initial one's
/// tree is the last root any test in this binary made (`create_root_fs`):
/// when another test made a process between this one's start and its
/// mount, a tmpfs or a bind went on that other tree, or was only a line,
/// and this module's lines were left in the table every other test copies
/// (bubblewrap's test found them under its old root).
fn own_namespace(sys: &Syscall<'_>) {
    const CLONE_NEWNS: usize = 1 << 17;
    sys.sys_unshare(CLONE_NEWNS).unwrap();
}

/// A NUL-terminated copy of `s`.
fn c(s: &str) -> String {
    format!("{}\0", s)
}

fn ptr(s: &Option<String>) -> UserInPtr<u8> {
    UserInPtr::from(s.as_ref().map_or(0, |s| s.as_ptr() as usize))
}

/// A tmpfs on `target` with `flags`.
async fn tmpfs(sys: &Syscall<'_>, target: &str, flags: usize) {
    let (source, target, fstype) = (Some(c("sf")), Some(c(target)), Some(c(LINE_FSTYPE)));
    let got = sys
        .sys_mount(ptr(&source), ptr(&target), ptr(&fstype), flags, ptr(&None))
        .await;
    assert_eq!(got, Ok(0), "the tmpfs on {:?}", target);
}

async fn mount(sys: &Syscall<'_>, source: Option<&str>, target: &str, flags: usize) -> SysResult {
    let (source, target) = (source.map(c), Some(c(target)));
    sys.sys_mount(ptr(&source), ptr(&target), ptr(&None), flags, ptr(&None))
        .await
}

fn umount(sys: &Syscall<'_>, target: &str) {
    let _ = sys.sys_umount2(ptr(&Some(c(target))), MNT_DETACH);
}

/// A `struct statfs` for a call to write, with nothing in it yet.
fn blank() -> StatFs {
    let zero = FsInfo {
        bsize: 0,
        frsize: 0,
        blocks: 0,
        bfree: 0,
        bavail: 0,
        files: 0,
        ffree: 0,
        namemax: 0,
        ftype: 0,
    };
    StatFs {
        f_flags: -1,
        ..zero.into()
    }
}

fn out(st: &mut StatFs) -> UserOutPtr<StatFs> {
    UserOutPtr::from(st as *mut StatFs as usize)
}

/// `statfs(path).f_flags`.
fn flags_at(sys: &Syscall<'_>, path: &str) -> LxResult<usize> {
    let path = Some(c(path));
    let mut st = blank();
    sys.sys_statfs(ptr(&path), out(&mut st))?;
    Ok(st.f_flags as usize)
}

/// `fstatfs(open(path)).f_flags`.
fn flags_of_fd(sys: &Syscall<'_>, path: &str, flags: usize) -> LxResult<usize> {
    let path = Some(c(path));
    let fd = FileDesc::from(sys.sys_openat(FileDesc::CWD, ptr(&path), flags, 0)?);
    let mut st = blank();
    let got = sys.sys_fstatfs(fd, out(&mut st));
    sys.sys_close(fd)?;
    got?;
    Ok(st.f_flags as usize)
}

/// The tree [`a_process`] makes, with `n` mounted nosuid,nodev,noexec, `r`
/// read-only and `e` with none of them.
async fn mounted(sys: &Syscall<'_>, top: &str) {
    tmpfs(
        sys,
        &format!("/{}/n", top),
        MS_NOSUID | MS_NODEV | MS_NOEXEC,
    )
    .await;
    tmpfs(sys, &format!("/{}/r", top), MS_RDONLY).await;
    tmpfs(sys, &format!("/{}/e", top), 0).await;
}

fn unmounted(sys: &Syscall<'_>, top: &str) {
    for name in ["b", "n", "r", "e"] {
        umount(sys, &format!("/{}/{}", top, name));
    }
}

#[test]
fn statfs_of_a_nosuid_nodev_noexec_mount_says_so() {
    let proc = a_process(45_630, "sf_n");
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            own_namespace(sys);
            mounted(sys, "sf_n").await;
            let got = (flags_at(sys, "/sf_n/n/f"), flags_at(sys, "/sf_n/n/d"));
            unmounted(sys, "sf_n");
            got
        })
    });
    let want = Ok(ST_VALID | ST_RELATIME | ST_NOSUID | ST_NODEV | ST_NOEXEC);
    assert_eq!(got.0, want, "a file");
    assert_eq!(got.1, want, "a directory");
}

#[test]
fn statfs_of_a_read_only_mount_has_st_rdonly_and_a_plain_one_none() {
    let proc = a_process(45_631, "sf_r");
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            own_namespace(sys);
            mounted(sys, "sf_r").await;
            let got = (flags_at(sys, "/sf_r/r/f"), flags_at(sys, "/sf_r/e/f"));
            unmounted(sys, "sf_r");
            got
        })
    });
    assert_eq!(
        got.0,
        Ok(ST_VALID | ST_RELATIME | ST_RDONLY),
        "the read-only mount"
    );
    assert_eq!(got.1, Ok(ST_VALID | ST_RELATIME), "the plain mount");
}

#[test]
fn fstatfs_says_what_statfs_says() {
    const O_RDONLY: usize = 0;
    const O_DIRECTORY: usize = 0o200000;
    let proc = a_process(45_632, "sf_fd");
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            own_namespace(sys);
            mounted(sys, "sf_fd").await;
            let got = (
                flags_of_fd(sys, "/sf_fd/n/f", O_RDONLY),
                flags_of_fd(sys, "/sf_fd/r/d", O_DIRECTORY),
            );
            unmounted(sys, "sf_fd");
            got
        })
    });
    assert_eq!(
        got.0,
        Ok(ST_VALID | ST_RELATIME | ST_NOSUID | ST_NODEV | ST_NOEXEC)
    );
    assert_eq!(
        got.1,
        Ok(ST_VALID | ST_RELATIME | ST_RDONLY),
        "a directory on the read-only mount"
    );
}

#[test]
fn a_bind_remounted_read_only_is_st_rdonly_and_its_source_is_not() {
    let proc = a_process(45_633, "sf_b");
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            own_namespace(sys);
            mounted(sys, "sf_b").await;
            let bind = mount(sys, Some("/sf_b/e/d"), "/sf_b/b", MS_BIND).await;
            let remount = mount(sys, None, "/sf_b/b", MS_REMOUNT | MS_BIND | MS_RDONLY).await;
            let got = (flags_at(sys, "/sf_b/b"), flags_at(sys, "/sf_b/e/d"));
            unmounted(sys, "sf_b");
            (bind, remount, got)
        })
    });
    assert_eq!((got.0, got.1), (Ok(0), Ok(0)), "the bind and its remount");
    assert_eq!(got.2 .0, Ok(ST_VALID | ST_RELATIME | ST_RDONLY), "the bind");
    assert_eq!(got.2 .1, Ok(ST_VALID | ST_RELATIME), "its source");
}

#[test]
fn statfs_through_a_link_is_of_the_mount_it_leads_to() {
    let proc = a_process(45_634, "sf_l");
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            own_namespace(sys);
            mounted(sys, "sf_l").await;
            let got = (flags_at(sys, "/sf_l/l/f"), flags_at(sys, "/sf_l/l"));
            unmounted(sys, "sf_l");
            got
        })
    });
    let want = Ok(ST_VALID | ST_RELATIME | ST_NOSUID | ST_NODEV | ST_NOEXEC);
    assert_eq!(got.0, want, "through the link");
    assert_eq!(got.1, want, "the link itself, which statfs follows");
}

#[test]
fn statfs_of_a_relative_path_is_of_the_working_directorys_mount() {
    let proc = a_process(45_635, "sf_rel");
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            own_namespace(sys);
            mounted(sys, "sf_rel").await;
            let dir = Some(c("/sf_rel/r"));
            sys.sys_chdir(ptr(&dir)).unwrap();
            let got = (flags_at(sys, "f"), flags_at(sys, "."));
            sys.sys_chdir(ptr(&Some(c("/")))).unwrap();
            unmounted(sys, "sf_rel");
            got
        })
    });
    assert_eq!(got.0, Ok(ST_VALID | ST_RELATIME | ST_RDONLY), "f");
    assert_eq!(got.1, Ok(ST_VALID | ST_RELATIME | ST_RDONLY), ".");
}

#[test]
fn nosuid_nodev_and_noexec_are_each_their_own_bit() {
    let proc = a_process(45_636, "sf_bit");
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            own_namespace(sys);
            let mut got = [Ok(0); 3];
            for (i, &flag) in [MS_NOSUID, MS_NODEV, MS_NOEXEC].iter().enumerate() {
                tmpfs(sys, "/sf_bit/e", flag).await;
                got[i] = flags_at(sys, "/sf_bit/e/f");
                umount(sys, "/sf_bit/e");
            }
            got
        })
    });
    assert_eq!(
        got,
        [
            Ok(ST_VALID | ST_RELATIME | ST_NOSUID),
            Ok(ST_VALID | ST_RELATIME | ST_NODEV),
            Ok(ST_VALID | ST_RELATIME | ST_NOEXEC)
        ]
    );
}

/// A tmpfs mounted where the kernel keeps none is a filesystem of its own,
/// as in Linux: what the directory held is hidden under it, and what is
/// made in it goes with the `umount`. It was a line in the table over the
/// same directory, so xfstests found its test mount "not a tmpfs" (the
/// root's device and statfs) and its files outlived every unmount.
#[test]
fn a_tmpfs_is_a_new_filesystem_and_its_files_go_with_it() {
    const O_CREAT: usize = 0o100;
    let proc = a_process(45_637, "sf_t");
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            own_namespace(sys);
            let open = |path: &str, flags: usize| {
                let path = Some(c(path));
                sys.sys_openat(FileDesc::CWD, ptr(&path), flags, 0o644)
                    .map(|fd| sys.sys_close(FileDesc::from(fd)))
                    .is_ok()
            };
            let (source, target, fstype) = (Some(c("t")), Some(c("/sf_t/n")), Some(c("tmpfs")));
            let mounted = sys
                .sys_mount(ptr(&source), ptr(&target), ptr(&fstype), 0, ptr(&None))
                .await;
            let hidden = !open("/sf_t/n/f", 0);
            let made = open("/sf_t/n/new", O_CREAT);
            umount(sys, "/sf_t/n");
            (
                mounted,
                hidden,
                made,
                open("/sf_t/n/f", 0),
                open("/sf_t/n/new", 0),
            )
        })
    });
    assert_eq!(got.0, Ok(0));
    assert!(
        got.1,
        "the file under the mount point shows through the tmpfs"
    );
    assert!(got.2, "a file cannot be made in the tmpfs");
    assert!(
        got.3,
        "the file under the mount point is gone after the umount"
    );
    assert!(!got.4, "the tmpfs's file outlived the umount");
}

/// `open(path, flags)`, closed again: only the answer matters.
fn open_answer(sys: &Syscall<'_>, path: &str, flags: usize) -> LxResult<()> {
    let path = Some(c(path));
    let fd = FileDesc::from(sys.sys_openat(FileDesc::CWD, ptr(&path), flags, 0)?);
    sys.sys_close(fd)?;
    Ok(())
}

#[test]
fn a_file_on_a_read_only_mount_does_not_open_for_writing() {
    // `sb_permission`: EROFS at the open, so `touch` says "cannot touch"
    // (xfstests generic/294). The open used to succeed and only the write
    // or the time it set was refused.
    const O_WRONLY: usize = 1;
    const O_RDWR: usize = 2;
    const O_TRUNC: usize = 0o1000;
    let proc = a_process(49_919, "sf_rofile");
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            own_namespace(sys);
            tmpfs(sys, "/sf_rofile/r", MS_RDONLY).await;
            let got = (
                open_answer(sys, "/sf_rofile/r/f", O_WRONLY),
                open_answer(sys, "/sf_rofile/r/f", O_RDWR),
                open_answer(sys, "/sf_rofile/r/f", O_TRUNC),
                open_answer(sys, "/sf_rofile/r/f", 0),
                open_answer(sys, "/sf_rofile/n/f", O_WRONLY),
            );
            umount(sys, "/sf_rofile/r");
            got
        })
    });
    assert_eq!(got.0, Err(LxError::EROFS), "O_WRONLY");
    assert_eq!(got.1, Err(LxError::EROFS), "O_RDWR");
    assert_eq!(got.2, Err(LxError::EROFS), "O_TRUNC");
    assert_eq!(got.3, Ok(()), "for reading it opens");
    assert_eq!(got.4, Ok(()), "off the mount it opens for writing");
}
