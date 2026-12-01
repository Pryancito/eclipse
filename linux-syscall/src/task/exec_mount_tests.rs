//! Which mount answers `noexec` and `nosuid` for what `execve` runs: the one
//! the file was found on (`path_noexec(&file->f_path)`,
//! `mnt_may_suid(file->f_path.mnt)`), for the program and for every
//! interpreter it names.
//!
//! Both questions used to be asked of a second walk of the program's name,
//! link by link, which falls back to the name as written when a step fails;
//! and neither was asked of an interpreter at all.
//!
//! Every test has a top directory and a pid of its own (48_6xx): the mount
//! table and the path cache are shared by every process in this binary.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use linux_object::process::LinuxProcess;
use rcore_fs::vfs::FileType;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

const MS_NOSUID: usize = 2;
const MS_NOEXEC: usize = 8;
const MNT_DETACH: usize = 2;
const AT_EMPTY_PATH: usize = 0x1000;
const O_RDONLY: usize = 0;
const ENOEXEC: isize = -(LxError::ENOEXEC as isize);

/// `e_machine` of this host, which is the machine the preflight asks for.
#[cfg(target_arch = "x86_64")]
const EM_HOST: u16 = 62;
/// See [`EM_HOST`].
#[cfg(target_arch = "aarch64")]
const EM_HOST: u16 = 183;
/// See [`EM_HOST`].
#[cfg(target_arch = "riscv64")]
const EM_HOST: u16 = 243;

/// A smallest static ELF64 for this machine: what the preflight lets through.
fn an_elf() -> Vec<u8> {
    let mut v = alloc::vec![0u8; 64 + 56];
    v[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    v[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    v[18..20].copy_from_slice(&EM_HOST.to_le_bytes());
    v[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
    v[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    v[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
    v[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
    let len = v.len() as u64;
    v[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    v[96..104].copy_from_slice(&len.to_le_bytes()); // p_filesz
    v
}

/// A root process whose root holds `/<top>/p/sub/prog`, a file anybody may
/// execute that is no program, and `/<top>/x`, a directory to mount on.
fn a_process(pid: KoID, top: &str) -> Arc<Process> {
    let lp = LinuxProcess::new(RamFS::new(), 0);
    let top_dir = lp.root_inode().create(top, FileType::Dir, 0o755).unwrap();
    let p = top_dir.create("p", FileType::Dir, 0o755).unwrap();
    let sub = p.create("sub", FileType::Dir, 0o755).unwrap();
    let prog = sub.create("prog", FileType::File, 0o755).unwrap();
    prog.write_at(0, &[0x42; 64]).unwrap();
    top_dir.create("x", FileType::Dir, 0o755).unwrap();
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, top, lp).unwrap()
}

/// A NUL-terminated copy of `s`.
fn c(s: &str) -> String {
    format!("{}\0", s)
}

fn ptr(s: &str) -> UserInPtr<u8> {
    UserInPtr::from(s.as_ptr() as usize)
}

/// A `noexec` tmpfs on `target`, holding `d/<name>` with `bytes` in it.
async fn noexec_tmpfs_with(sys: &Syscall<'_>, target: &str, name: &str, bytes: &[u8]) {
    tmpfs_with(sys, target, MS_NOEXEC, name, bytes).await;
}

/// A tmpfs mounted with `flags` on `target`, holding `d/<name>` with
/// `bytes` in it, set-user-ID root.
async fn tmpfs_with(sys: &Syscall<'_>, target: &str, flags: usize, name: &str, bytes: &[u8]) {
    let (source, target_c, fstype) = (c("xm"), c(target), c("tmpfs"));
    let got = sys
        .sys_mount(
            ptr(&source),
            ptr(&target_c),
            ptr(&fstype),
            flags,
            UserInPtr::from(0),
        )
        .await;
    assert_eq!(got, Ok(0), "the tmpfs on {:?}", target);
    let root = sys.linux_process().lookup_inode(target).unwrap();
    let d = root.create("d", FileType::Dir, 0o755).unwrap();
    let file = d.create(name, FileType::File, 0o755).unwrap();
    file.write_at(0, bytes).unwrap();
    let mut meta = file.metadata().unwrap();
    (meta.mode, meta.uid, meta.gid) = (0o4755, 0, 0);
    file.set_metadata(&meta).unwrap();
}

fn umount(sys: &Syscall<'_>, target: &str) {
    let _ = sys.sys_umount2(ptr(&c(target)), MNT_DETACH);
}

async fn execveat(sys: &Syscall<'_>, dirfd: usize, path: &str, flags: usize) -> isize {
    let mut own = Syscall {
        thread: sys.thread,
        thread_fn: sys.thread_fn,
        syscall_entry: sys.syscall_entry,
    };
    let path = c(path);
    let args = [dirfd, path.as_ptr() as usize, 0, 0, flags, 0];
    own.syscall(Sys::EXECVEAT as u32, args).await
}

/// `execveat(fd, "", AT_EMPTY_PATH)` runs the file the descriptor holds, on
/// the mount it was opened on. The name it was opened by may lead somewhere
/// else by now: here its directory has been moved away and a link into a
/// `noexec` mount, holding a file of the same name, put in its place.
///
/// The second walk of the name followed that link and judged the file by
/// the `noexec` mount -- `EACCES` for a file that is not on it. Run the
/// other way round (a set-user-ID file opened on a `nosuid` mount, its
/// directory then swapped for a link to a plain one) the same walk granted
/// the set-user-ID bit that the file's own mount forbids.
#[test]
fn a_descriptor_is_judged_by_the_mount_it_was_opened_on() {
    let proc = a_process(48_600, "xm_fd");
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            noexec_tmpfs_with(sys, "/xm_fd/x", "prog", &[0x42; 64]).await;
            let fd = sys
                .sys_openat(FileDesc::CWD, ptr(&c("/xm_fd/p/sub/prog")), O_RDONLY, 0)
                .unwrap();
            let moved = sys.sys_renameat(
                FileDesc::CWD,
                ptr(&c("/xm_fd/p/sub")),
                FileDesc::CWD,
                ptr(&c("/xm_fd/p/old")),
            );
            let linked = sys.sys_symlinkat(
                ptr(&c("/xm_fd/x/d")),
                FileDesc::CWD,
                ptr(&c("/xm_fd/p/sub")),
            );
            let got = execveat(sys, fd, "", AT_EMPTY_PATH).await;
            umount(sys, "/xm_fd/x");
            (moved, linked, got)
        })
    });
    assert_eq!((got.0, got.1), (Ok(0), Ok(0)), "the swap itself");
    // Not on a `noexec` mount, so on to the preflight, which finds no program.
    assert_eq!(got.2, ENOEXEC);
}

/// `open_exec` is `do_open_execat`, which refuses a file on a `noexec`
/// mount: a `#!` interpreter there, and a `PT_INTERP` there, are `EACCES`
/// like a program there is. Neither was asked, so `/tmp` mounted `noexec`
/// stopped `/tmp/x` and not `#!/tmp/x`.
#[test]
fn an_interpreter_on_a_noexec_mount_is_eacces() {
    let proc = a_process(48_601, "xm_in");
    let root = proc.linux().root_inode().lookup("xm_in").unwrap();
    for (name, bytes) in [
        ("script", b"#!/xm_in/x/d/ld\n".to_vec()),
        ("dynamic", interp_tests_elf("/xm_in/x/d/ld")),
    ] {
        let file = root.create(name, FileType::File, 0o755).unwrap();
        file.write_at(0, &bytes).unwrap();
    }
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            noexec_tmpfs_with(sys, "/xm_in/x", "ld", &an_elf()).await;
            let lp = sys.linux_process();
            let mut got = Vec::new();
            for name in ["/xm_in/script", "/xm_in/dynamic"] {
                let image = lp.lookup_inode(name).unwrap();
                got.push(execve_preflight(&image, 0, sys.zircon_process()).map(|_| ()));
            }
            umount(sys, "/xm_in/x");
            got
        })
    });
    assert_eq!(got, [Err(LxError::EACCES), Err(LxError::EACCES)]);
}

/// An ELF64 for this machine whose `PT_INTERP` names `interp`.
fn interp_tests_elf(interp: &str) -> Vec<u8> {
    let mut v = alloc::vec![0u8; 64 + 2 * 56];
    v[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    v[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    v[18..20].copy_from_slice(&EM_HOST.to_le_bytes());
    v[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
    v[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    v[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
    v[56..58].copy_from_slice(&2u16.to_le_bytes()); // e_phnum
    let at = 64 + 56;
    let offset = v.len() as u64;
    v.extend_from_slice(interp.as_bytes());
    v.push(0);
    v[at..at + 4].copy_from_slice(&3u32.to_le_bytes()); // PT_INTERP
    v[at + 8..at + 16].copy_from_slice(&offset.to_le_bytes());
    v[at + 32..at + 40].copy_from_slice(&(interp.len() as u64 + 1).to_le_bytes());
    let len = v.len() as u64;
    v[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    v[96..104].copy_from_slice(&len.to_le_bytes()); // p_filesz
    v
}

/// The `nosuid` that counts is that of the program a `#!` chain ends at, on
/// the mount it was found on, and not the script's: the script here is on
/// no `nosuid` mount, and its set-user-ID interpreter is.
#[test]
fn the_nosuid_that_counts_is_the_interpreters() {
    let proc = a_process(48_602, "xm_ns");
    let root = proc.linux().root_inode().lookup("xm_ns").unwrap();
    let script = root.create("script", FileType::File, 0o755).unwrap();
    script.write_at(0, b"#!/xm_ns/x/d/ld\n").unwrap();
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            tmpfs_with(sys, "/xm_ns/x", MS_NOSUID, "ld", &an_elf()).await;
            let lp = sys.linux_process();
            let image = lp.lookup_inode("/xm_ns/script").unwrap();
            let checked = execve_preflight(&image, 0, sys.zircon_process()).unwrap();
            let got = exec_credentials_from(&image.metadata().unwrap(), true, &checked.0)
                .map(|(from, may_suid)| (from.mode & 0o4000, may_suid));
            umount(sys, "/xm_ns/x");
            got
        })
    });
    assert_eq!(got, Ok((0o4000, false)));
}
