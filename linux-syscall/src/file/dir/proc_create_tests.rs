//! gVisor `ProcTest.Create`: a name `/proc` does not have cannot be made
//! there, and the answer is `ENOENT` -- the lookup's -- not the `EPERM`,
//! `EACCES` or `EROFS` of a filesystem that refuses to create.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::vec::Vec;
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

fn c(path: &str) -> alloc::string::String {
    alloc::format!("{}\0", path)
}

#[test]
fn making_a_missing_name_in_proc_is_enoent_and_an_existing_one_eexist() {
    let lp = LinuxProcess::new(RamFS::new(), 0);
    let proc = Process::create_with_fixed_id_ext(&ROOT_JOB, 49_871, "proc-create", lp).unwrap();
    let answers: Vec<SysResult> = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let at = |p: &alloc::string::String| UserInPtr::<u8>::from(p.as_ptr() as usize);
            let missing = c("/proc/nonexistent-create");
            let missing_sys = c("/proc/sys/nonexistent-create");
            let target = c("target");
            let version = c("/proc/version");
            let status = c("/proc/self/status");
            const O_CREAT: usize = 0o100;
            alloc::vec![
                sys.sys_mkdirat(FileDesc::CWD, at(&missing), 0o700),
                sys.sys_mkdirat(FileDesc::CWD, at(&missing_sys), 0o700),
                sys.sys_symlinkat(at(&target), FileDesc::CWD, at(&missing)),
                sys.sys_mknodat(FileDesc::CWD, at(&missing), 0o010600, 0),
                sys.sys_openat(FileDesc::CWD, at(&missing), O_CREAT, 0o600),
                sys.sys_mkdirat(FileDesc::CWD, at(&version), 0o700),
                // `link` looks the new name up first too (LinkDestinationLookup).
                sys.sys_linkat(FileDesc::CWD, at(&version), FileDesc::CWD, at(&missing), 0),
                // A rename onto itself does nothing, and asks nothing.
                sys.sys_renameat2(FileDesc::CWD, at(&status), FileDesc::CWD, at(&status), 0),
            ]
        })
    });
    let enoent = Err(LxError::ENOENT);
    assert_eq!(answers[..5], [enoent, enoent, enoent, enoent, enoent]);
    assert_eq!(answers[5], Err(LxError::EEXIST));
    assert_eq!(answers[6], enoent);
    assert_eq!(answers[7], Ok(0));
}
