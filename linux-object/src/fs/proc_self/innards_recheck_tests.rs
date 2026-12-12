//! `/proc/<pid>/fd`, `fdinfo` and the `cwd`/`root`/`exe` links ask
//! `ptrace_may_access` on every use, not only when they are opened: a
//! descriptor of the directory taken while the target was readable kept
//! listing its descriptors, and reopening the files behind them, after the
//! target exec'd a setuid program (here: became non-dumpable, which is what
//! that exec leaves it).

use super::*;
use crate::fs::OpenFlags;
use crate::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Thread, ROOT_JOB};

fn a_user_process(pid: u64) -> Arc<Process> {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "innards",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    proc.linux().set_resuid(1000, 1000, 1000).unwrap();
    // A change of ids leaves a process non-dumpable; a plain user's is.
    proc.linux().set_dumpable(1);
    proc
}

#[test]
fn an_open_fd_dir_stops_answering_once_the_target_is_no_longer_readable() {
    use crate::thread::ThreadExt;
    let target = a_user_process(7741);
    let caller = a_user_process(7742);
    let inode = target
        .linux()
        .root_inode()
        .create("secret", FileType::File, 0o600)
        .unwrap();
    let fd: i32 = target
        .linux()
        .add_file(File::new(inode, OpenFlags::RDONLY, "/secret".into()))
        .unwrap()
        .into();
    let name = fd.to_string();
    let thread = Thread::create_linux(&caller).unwrap();
    async_std::task::block_on(async {
        kernel_hal::thread::set_current_thread(Some(thread.clone()));

        let dir = ProcSelfFdDir {
            process: target.clone(),
            listing: Default::default(),
        };
        let info = ProcFdInfoDir {
            process: target.clone(),
            listing: Default::default(),
        };
        let root = ProcessLink::new(target.id(), Held::Root, "/");
        assert!((2..10).any(|i| dir.get_entry(i).as_deref() == Ok(name.as_str())));
        assert!(dir.find(&name).is_ok());
        let entry = info.find(&name).unwrap();
        assert!(entry.read_at(0, &mut [0u8; 64]).is_ok());
        assert!(root.jump().unwrap().is_ok());

        target.linux().set_dumpable(0);
        assert_eq!(dir.get_entry(2), Err(FsError::NoPermission));
        assert!(matches!(dir.find(&name), Err(FsError::NoPermission)));
        assert!(dir.get_entry_with_metadata(2).is_err());
        assert!(matches!(info.find(&name), Err(FsError::NoPermission)));
        assert_eq!(entry.read_at(0, &mut [0u8; 64]), Err(FsError::NoPermission));
        assert!(matches!(root.jump(), Some(Err(FsError::NoPermission))));
        // `.` and `..` are still there: they say nothing of the target.
        assert_eq!(dir.get_entry(0).unwrap(), ".");
        assert_eq!(dir.get_entry(1).unwrap(), "..");

        kernel_hal::thread::set_current_thread(None);
    });
    thread.terminate_abandoned();
}
