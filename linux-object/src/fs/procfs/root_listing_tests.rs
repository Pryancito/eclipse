//! A listing of `/proc` resumes by pid, as Linux's does: a process that
//! exits mid-listing no longer shifts the later pids under the listing's
//! index, which skipped one live process per exit.

use super::*;
use crate::fs::file::File;
use crate::fs::OpenFlags;
use crate::process::LinuxProcess;
use alloc::string::ToString;
use rcore_fs_ramfs::RamFS;

fn a_process(pid: u64) -> Arc<Process> {
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "listed", LinuxProcess::new(RamFS::new(), 0))
        .unwrap()
}

#[test]
fn an_exit_mid_listing_does_not_hide_a_later_pid() {
    let (a, b, c) = (a_process(93_101), a_process(93_102), a_process(93_103));
    let dir = File::new(ProcFS.root_inode(), OpenFlags::RDONLY, "/proc".into());
    // Read up to and including `b`.
    loop {
        let (_, name) = dir.read_entry_with_metadata().unwrap();
        if name == b.id().to_string() {
            break;
        }
    }
    a.exit(0);
    let mut rest = Vec::new();
    while let Ok((_, name)) = dir.read_entry_with_metadata() {
        rest.push(name);
    }
    assert!(
        rest.contains(&c.id().to_string()),
        "pid {} skipped: {:?}",
        c.id(),
        rest
    );
    assert!(!rest.contains(&b.id().to_string()), "b listed twice");
    b.exit(0);
    c.exit(0);
}
