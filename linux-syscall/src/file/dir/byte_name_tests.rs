//! Names that are bytes and not UTF-8, through the syscalls a program
//! makes with them.
//!
//! On Linux a pathname is a byte string: only NUL ends it and only `/`
//! separates components. A Latin-1 name out of an old tarball is an
//! ordinary file there, which `tar` makes, `ls` lists and `rm` removes.
//! Here every one of those was `EINVAL`, because the pathname was read as
//! UTF-8. Now it is carried with `kernel_hal::user_path`'s escapes and goes
//! back out as the same bytes: what `getdents64`, `getcwd` and `readlink`
//! hand back is what was handed in.
//!
//! Fixed pids live in 53_1xx here.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::vec::Vec;
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

const O_CREAT: usize = 0o100;
const O_DIRECTORY: usize = 0o200000;

fn a_process(pid: KoID, name: &str) -> Arc<Process> {
    let lp = LinuxProcess::new(RamFS::new(), 0);
    lp.root_inode().create("x", FileType::Dir, 0o755).unwrap();
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, name, lp).unwrap()
}

/// A path as userspace writes one: bytes, NUL-terminated.
fn c(b: &[u8]) -> Vec<u8> {
    let mut v = Vec::from(b);
    v.push(0);
    v
}

fn at(b: &[u8]) -> UserInPtr<u8> {
    UserInPtr::from(b.as_ptr() as usize)
}

/// The names of one `getdents64` answer, as the bytes they are.
fn listed(sys: &Syscall<'_>, dir: &[u8]) -> Vec<Vec<u8>> {
    let dir = c(dir);
    let fd = sys
        .sys_openat(FileDesc::CWD, at(&dir), O_DIRECTORY, 0)
        .unwrap();
    let mut buf = [0u8; 4096];
    let n = sys
        .sys_getdents64(
            FileDesc::from(fd),
            UserOutPtr::from(buf.as_mut_ptr() as usize),
            buf.len(),
        )
        .unwrap();
    let mut names = Vec::new();
    let mut pos = 0;
    while pos < n {
        let reclen = u16::from_ne_bytes([buf[pos + 16], buf[pos + 17]]) as usize;
        let name = &buf[pos + 19..pos + reclen];
        let end = name.iter().position(|&b| b == 0).unwrap();
        names.push(Vec::from(&name[..end]));
        pos += reclen;
    }
    sys.sys_close(FileDesc::from(fd)).unwrap();
    names
}

fn stat_ok(sys: &Syscall<'_>, path: &[u8]) -> LxResult<usize> {
    let path = c(path);
    let mut st = [0u64; 32];
    sys.sys_fstatat(
        FileDesc::CWD,
        at(&path),
        UserOutPtr::from(st.as_mut_ptr() as usize),
        0,
    )
}

#[test]
fn a_latin1_name_is_made_listed_renamed_and_removed_as_its_bytes() {
    let proc = a_process(53_101, "bytes-name");
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let name = c(b"/x/caf\xe9");
            let fd = sys
                .sys_openat(FileDesc::CWD, at(&name), O_CREAT, 0o644)
                .expect("a name that is not UTF-8 can be made");
            sys.sys_close(FileDesc::from(fd)).unwrap();
            let names = listed(sys, b"/x");
            assert!(
                names.iter().any(|n| n == b"caf\xe9"),
                "getdents64 gives the bytes back: {:x?}",
                names
            );
            assert!(stat_ok(sys, b"/x/caf\xe9").is_ok());
            // Another spelling of it is another name.
            assert_eq!(stat_ok(sys, "/x/café".as_bytes()), Err(LxError::ENOENT));

            let to = c(b"/x/\xff\xfe");
            sys.sys_renameat(FileDesc::CWD, at(&name), FileDesc::CWD, at(&to))
                .expect("and renamed");
            let names = listed(sys, b"/x");
            assert!(names.iter().any(|n| n == b"\xff\xfe"), "{:x?}", names);
            assert!(!names.iter().any(|n| n == b"caf\xe9"));

            sys.sys_unlinkat(FileDesc::CWD, at(&to), 0)
                .expect("and removed");
            assert_eq!(stat_ok(sys, b"/x/\xff\xfe"), Err(LxError::ENOENT));
        })
    });
}

#[test]
fn a_name_holding_a_plane_16_escape_is_not_the_byte_it_stands_for() {
    // `U+10FF81` written out as UTF-8 is a real name that a file may have;
    // the byte `0x81` alone is another one. Both must be two files.
    let proc = a_process(53_102, "bytes-plane16");
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let literal = c(b"/x/\xf4\x8f\xbe\x81");
            let lone = c(b"/x/\x81");
            for p in [&literal, &lone] {
                let fd = sys
                    .sys_openat(FileDesc::CWD, at(p), O_CREAT, 0o644)
                    .unwrap();
                sys.sys_close(FileDesc::from(fd)).unwrap();
            }
            let mut names = listed(sys, b"/x");
            names.sort();
            assert_eq!(
                names,
                [&b"."[..], b"..", b"\x81", b"\xf4\x8f\xbe\x81"]
                    .iter()
                    .map(|n| Vec::from(*n))
                    .collect::<Vec<_>>()
            );
        })
    });
}

#[test]
fn getcwd_and_readlink_give_the_bytes_back() {
    let proc = a_process(53_103, "bytes-cwd");
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let dir = c(b"/x/d\xe9j\xe0");
            sys.sys_mkdirat(FileDesc::CWD, at(&dir), 0o755).unwrap();
            sys.sys_chdir(at(&dir)).unwrap();
            let mut buf = [0u8; 64];
            let n = sys
                .sys_getcwd(UserOutPtr::from(buf.as_mut_ptr() as usize), buf.len())
                .unwrap();
            assert_eq!(&buf[..n], b"/x/d\xe9j\xe0\0");

            // A link whose target is bytes reads back as those bytes, and
            // leads where they say.
            let target = c(b"/x/d\xe9j\xe0");
            let link = c(b"/x/l\xff");
            sys.sys_symlinkat(at(&target), FileDesc::CWD, at(&link))
                .unwrap();
            let mut out = [0u8; 64];
            let n = sys
                .sys_readlinkat(
                    FileDesc::CWD,
                    at(&link),
                    UserOutPtr::from(out.as_mut_ptr() as usize),
                    out.len(),
                )
                .unwrap();
            assert_eq!(&out[..n], b"/x/d\xe9j\xe0");
            let through = c(b"/x/l\xff/f\xfc");
            let fd = sys
                .sys_openat(FileDesc::CWD, at(&through), O_CREAT, 0o644)
                .expect("a link with a byte target is followed");
            sys.sys_close(FileDesc::from(fd)).unwrap();
            assert!(listed(sys, b"/x/d\xe9j\xe0").iter().any(|n| n == b"f\xfc"));
        })
    });
}
