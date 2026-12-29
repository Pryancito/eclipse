//! Access times as a mount decides them, the way Linux 6.18 does.
//!
//! `path_mount()` makes every mount `relatime` unless it was asked for
//! `MS_NOATIME` or `MS_STRICTATIME`; `statfs(2)` says which in `f_flags`
//! (`flags_by_mnt()`: `ST_NOATIME` 0x400, `ST_NODIRATIME` 0x800,
//! `ST_RELATIME` 0x1000); and `touch_atime()` -> `atime_needs_update()` moves
//! nothing on a `noatime` mount or through an `O_NOATIME` descriptor, and
//! everything on a `strictatime` one.
//!
//! The mounts are lines over the process's own ramfs, as in
//! `statfs_flags_tests`: the file under them is the same ramfs file either
//! way, so what moves its atime or not is the mount and the descriptor alone.
//! Every test has a top directory and a pid of its own: the mount table and
//! the path cache are shared by every process in this binary.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use linux_object::process::{FsInfo, LinuxProcess};
use rcore_fs::vfs::{FileType, INode, Timespec};
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

/// `include/uapi/linux/mount.h` and `include/linux/statfs.h`, written out:
/// what is asked is whether the kernel's numbers are these.
const MS_REMOUNT: usize = 32;
const MS_NOATIME: usize = 1024;
const MS_NODIRATIME: usize = 2048;
const MS_STRICTATIME: usize = 1 << 24;
const MNT_DETACH: usize = 2;
const ST_VALID: usize = 0x0020;
const ST_NOATIME: usize = 0x0400;
const ST_NODIRATIME: usize = 0x0800;
const ST_RELATIME: usize = 0x1000;
/// `O_NOATIME` on x86-64 and aarch64.
const O_NOATIME: usize = 0o1000000;
const O_RDONLY: usize = 0;

/// A root process whose root holds `/<top>/<name>/f`, holding "hi", for each
/// of `names`.
fn a_process(pid: KoID, top: &str, names: &[&str]) -> (Arc<Process>, Arc<dyn INode>) {
    let lp = LinuxProcess::new(RamFS::new(), 0);
    let top_dir = lp.root_inode().create(top, FileType::Dir, 0o755).unwrap();
    for name in names {
        let dir = top_dir.create(name, FileType::Dir, 0o755).unwrap();
        let f = dir.create("f", FileType::File, 0o644).unwrap();
        f.write_at(0, b"hi").unwrap();
    }
    let proc = Process::create_with_fixed_id_ext(&ROOT_JOB, pid, top, lp).unwrap();
    (proc, top_dir)
}

/// The type every mount here is made with: one this kernel records and
/// makes nothing for, so the files the process put under each mount point
/// are still there to ask about. A tmpfs is a fresh filesystem now, as in
/// Linux, and would hide them.
const LINE_FSTYPE: &str = "debugfs";

/// A NUL-terminated copy of `s`.
fn c(s: &str) -> String {
    format!("{}\0", s)
}

fn ptr(s: &Option<String>) -> UserInPtr<u8> {
    UserInPtr::from(s.as_ref().map_or(0, |s| s.as_ptr() as usize))
}

/// `mount -t tmpfs -o <data> sf <target>` with `flags`.
async fn tmpfs(sys: &Syscall<'_>, target: &str, flags: usize, data: Option<&str>) -> SysResult {
    let (source, target, fstype) = (Some(c("sf")), Some(c(target)), Some(c(LINE_FSTYPE)));
    let data = data.map(c);
    sys.sys_mount(ptr(&source), ptr(&target), ptr(&fstype), flags, ptr(&data))
        .await
}

fn umount(sys: &Syscall<'_>, target: &str) {
    let _ = sys.sys_umount2(ptr(&Some(c(target))), MNT_DETACH);
}

/// `statfs(path).f_flags`.
fn flags_at(sys: &Syscall<'_>, path: &str) -> LxResult<usize> {
    let path = Some(c(path));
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
    let mut st = StatFs {
        f_flags: -1,
        ..zero.into()
    };
    sys.sys_statfs(
        ptr(&path),
        UserOutPtr::from(&mut st as *mut StatFs as usize),
    )?;
    Ok(st.f_flags as usize)
}

fn at(sec: i64) -> Timespec {
    Timespec { sec, nsec: 0 }
}

/// Give `f` these access and modification times, and the change time of its
/// modification.
fn set_times(f: &Arc<dyn INode>, atime: i64, mtime: i64) {
    let mut m = f.metadata().unwrap();
    m.atime = at(atime);
    m.mtime = at(mtime);
    m.ctime = at(mtime);
    f.set_metadata(&m).unwrap();
}

/// Open `path` with `flags`, `read(2)` it once, close it.
async fn read_once(sys: &Syscall<'_>, path: &str, flags: usize) {
    let p = Some(c(path));
    let fd = FileDesc::from(sys.sys_openat(FileDesc::CWD, ptr(&p), flags, 0).unwrap());
    let mut buf = [0u8; 2];
    let got = sys
        .sys_read(fd, UserOutPtr::from(buf.as_mut_ptr() as usize), 2)
        .await;
    sys.sys_close(fd).unwrap();
    assert_eq!(got, Ok(2), "the read of {}", path);
}

fn atime_of(top: &Arc<dyn INode>, name: &str) -> i64 {
    let f = top.find(name).unwrap().find("f").unwrap();
    f.metadata().unwrap().atime.sec
}

fn file(top: &Arc<dyn INode>, name: &str) -> Arc<dyn INode> {
    top.find(name).unwrap().find("f").unwrap()
}

#[test]
fn a_plain_mount_is_relatime_and_statfs_says_so() {
    // `path_mount()`: "Default to relatime unless overriden". A program that
    // asks `statvfs` whether access times are kept lazily (`ST_RELATIME`)
    // was told nothing, on a mount that did exactly that.
    let (proc, _top) = a_process(41_100, "at_p", &["p"]);
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            tmpfs(sys, "/at_p/p", 0, None).await.unwrap();
            let got = flags_at(sys, "/at_p/p/f");
            umount(sys, "/at_p/p");
            got
        })
    });
    assert_eq!(got, Ok(ST_VALID | ST_RELATIME));
}

#[test]
fn ms_noatime_and_ms_nodiratime_reach_statfs() {
    // util-linux sends `-o noatime` as the bit, not the word: the bit was
    // dropped on the floor and the mount said nothing at all.
    let (proc, _top) = a_process(41_101, "at_n", &["n", "d", "s", "w"]);
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            tmpfs(sys, "/at_n/n", MS_NOATIME, None).await.unwrap();
            tmpfs(sys, "/at_n/d", MS_NODIRATIME, None).await.unwrap();
            tmpfs(sys, "/at_n/s", MS_STRICTATIME, None).await.unwrap();
            tmpfs(sys, "/at_n/w", 0, Some("noatime")).await.unwrap();
            let got = [
                flags_at(sys, "/at_n/n/f"),
                flags_at(sys, "/at_n/d/f"),
                flags_at(sys, "/at_n/s/f"),
                flags_at(sys, "/at_n/w/f"),
            ];
            for name in ["n", "d", "s", "w"] {
                umount(sys, &format!("/at_n/{}", name));
            }
            got
        })
    });
    assert_eq!(got[0], Ok(ST_VALID | ST_NOATIME), "noatime");
    // `MNT_NODIRATIME` is a flag of its own, on top of the relatime default.
    assert_eq!(
        got[1],
        Ok(ST_VALID | ST_NODIRATIME | ST_RELATIME),
        "nodiratime"
    );
    // `MS_STRICTATIME` clears both: no atime bit at all.
    assert_eq!(got[2], Ok(ST_VALID), "strictatime");
    assert_eq!(got[3], Ok(ST_VALID | ST_NOATIME), "-o noatime as a word");
}

#[test]
fn a_remount_moves_the_atime_mode() {
    // `do_remount()` sets the attributes from the flags it was given: a
    // remount with MS_NOATIME makes it noatime, and one without it turns the
    // mount back to the relatime default.
    let (proc, _top) = a_process(41_102, "at_r", &["r"]);
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            tmpfs(sys, "/at_r/r", 0, None).await.unwrap();
            let before = flags_at(sys, "/at_r/r/f");
            tmpfs(sys, "/at_r/r", MS_REMOUNT | MS_NOATIME, None)
                .await
                .unwrap();
            let noatime = flags_at(sys, "/at_r/r/f");
            tmpfs(sys, "/at_r/r", MS_REMOUNT, None).await.unwrap();
            let after = flags_at(sys, "/at_r/r/f");
            umount(sys, "/at_r/r");
            (before, noatime, after)
        })
    });
    assert_eq!(got.0, Ok(ST_VALID | ST_RELATIME));
    assert_eq!(got.1, Ok(ST_VALID | ST_NOATIME), "remount,noatime");
    assert_eq!(got.2, Ok(ST_VALID | ST_RELATIME), "remount without it");
}

#[test]
fn a_read_on_a_relatime_mount_moves_an_atime_older_than_the_mtime() {
    // The control for the two below: the same file, the same read, on a
    // plain mount. `relatime_need_update()`: atime <= mtime, so it moves.
    let (proc, top) = a_process(41_103, "at_c", &["p"]);
    set_times(&file(&top, "p"), 5, 100);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            tmpfs(sys, "/at_c/p", 0, None).await.unwrap();
            read_once(sys, "/at_c/p/f", O_RDONLY).await;
            umount(sys, "/at_c/p");
        })
    });
    assert_ne!(atime_of(&top, "p"), 5, "relatime moved nothing");
}

#[test]
fn a_read_on_a_noatime_mount_leaves_the_atime_alone() {
    // `atime_needs_update()`: `if (mnt->mnt_flags & MNT_NOATIME) return
    // false;`. The mount said nothing and the read moved it anyway.
    let (proc, top) = a_process(41_104, "at_q", &["n"]);
    set_times(&file(&top, "n"), 5, 100);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            tmpfs(sys, "/at_q/n", MS_NOATIME, None).await.unwrap();
            read_once(sys, "/at_q/n/f", O_RDONLY).await;
            umount(sys, "/at_q/n");
        })
    });
    assert_eq!(atime_of(&top, "n"), 5, "a noatime mount moved the atime");
}

#[test]
fn a_read_through_an_o_noatime_descriptor_leaves_the_atime_alone() {
    // `if (inode->i_flags & S_NOATIME) ... ` and, before it in
    // `touch_atime()`'s caller, `if (!(file->f_flags & O_NOATIME))`: the
    // flag backup programs open with so that a backup does not look like a
    // read. It was accepted, checked for ownership and then ignored.
    let (proc, top) = a_process(41_105, "at_o", &["p"]);
    set_times(&file(&top, "p"), 5, 100);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            tmpfs(sys, "/at_o/p", 0, None).await.unwrap();
            read_once(sys, "/at_o/p/f", O_RDONLY | O_NOATIME).await;
            umount(sys, "/at_o/p");
        })
    });
    assert_eq!(atime_of(&top, "p"), 5, "O_NOATIME moved the atime");
}

#[test]
fn a_read_on_a_strictatime_mount_moves_even_a_recent_atime() {
    // An atime later than everything, the clock included: relatime has no
    // reason to move it, and strictatime moves it on every read.
    const FUTURE: i64 = 4_000_000_000;
    let (proc, top) = a_process(41_106, "at_s", &["s", "p"]);
    set_times(&file(&top, "s"), FUTURE, 100);
    set_times(&file(&top, "p"), FUTURE, 100);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            tmpfs(sys, "/at_s/s", MS_STRICTATIME, None).await.unwrap();
            tmpfs(sys, "/at_s/p", 0, None).await.unwrap();
            read_once(sys, "/at_s/s/f", O_RDONLY).await;
            read_once(sys, "/at_s/p/f", O_RDONLY).await;
            umount(sys, "/at_s/s");
            umount(sys, "/at_s/p");
        })
    });
    assert_eq!(atime_of(&top, "p"), FUTURE, "relatime moved a recent atime");
    assert_ne!(atime_of(&top, "s"), FUTURE, "strictatime did not move it");
}
