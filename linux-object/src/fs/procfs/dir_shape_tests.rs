//! What a directory of `/proc` looks like to a walker: its entries and its
//! link count. Both were wrong in ways only a tool notices.

use super::*;

fn names(dir: &Arc<dyn INode>) -> alloc::vec::Vec<String> {
    let mut out = alloc::vec::Vec::new();
    let mut i = 0;
    while let Ok(name) = dir.get_entry(i) {
        out.push(name);
        i += 1;
    }
    out
}

/// `/proc/net` was the one directory whose listing had no `.` and no `..`,
/// so `ls -a` showed neither although `find()` resolved both.
#[test]
fn proc_net_lists_dot_and_dotdot_like_every_other_directory() {
    let dir = PROC_NET_DIR.clone();
    let names = names(&dir);
    assert_eq!(names.first().map(|s| s.as_str()), Some("."));
    assert_eq!(names.get(1).map(|s| s.as_str()), Some(".."));
    // And the tables are still all there, after the two.
    for table in [
        "dev", "route", "arp", "if_inet6", "tcp", "udp", "unix", "tcp6", "udp6", "netstat", "snmp",
    ] {
        assert!(names.iter().any(|n| n == table), "{} is listed", table);
    }
    assert_eq!(names.len(), 13);
}

/// Every listed name resolves, which is the property that makes a listing
/// walkable: `fts(3)` looks up what `readdir` handed it.
#[test]
fn every_name_proc_net_lists_resolves() {
    let dir = PROC_NET_DIR.clone();
    for name in names(&dir) {
        assert!(dir.find(&name).is_ok(), "{} resolves", name);
    }
}

/// A live directory reports at least two links. Zero reads as removed, and
/// `fts(3)` subtracts 2 from it to decide how far to descend.
#[test]
fn no_proc_directory_claims_to_have_no_links() {
    let dirs: alloc::vec::Vec<(&str, Arc<dyn INode>)> = alloc::vec![
        ("/proc", PROC_ROOT.clone()),
        ("/proc/net", PROC_NET_DIR.clone()),
        ("/proc/sysvipc", PROC_SYSVIPC_DIR.clone()),
        ("/proc/sys", PROC_SYS_DIR.clone()),
        ("/proc/perf", PROC_PERF_DIR.clone()),
    ];
    for (path, dir) in dirs {
        let m = dir.metadata().unwrap();
        assert_eq!(m.type_, FileType::Dir, "{} is a directory", path);
        assert!(m.nlinks >= 2, "{} has {} links", path, m.nlinks);
    }
}

/// And a directory that holds directories says so: `/proc/sys` has
/// `kernel`, `vm`, `fs`, `net` and `user` under it, so 2 + 5.
/// `0o555`, not `0o755`: nothing creates a file in `/proc`, and the write
/// bit is what makes `cp -r`, `rsync` and `rm -r` try before being told
/// no by the directory itself.
#[test]
fn a_proc_directory_is_read_only_to_everyone_root_included() {
    let m = dir_metadata(7, 3);
    assert_eq!(m.mode, 0o555);
    assert_eq!(m.type_, FileType::Dir);
    assert_eq!(m.nlinks, 5);
    assert_eq!((m.uid, m.gid), (0, 0));
}

#[test]
fn a_directory_counts_its_subdirectories_in_its_links() {
    assert_eq!(PROC_SYS_DIR.metadata().unwrap().nlinks, 7);
    assert_eq!(
        PROC_SYS_DIR
            .find("kernel")
            .unwrap()
            .metadata()
            .unwrap()
            .nlinks,
        4,
        "/proc/sys/kernel holds random and seccomp"
    );
    assert_eq!(
        PROC_SYS_DIR.find("vm").unwrap().metadata().unwrap().nlinks,
        2,
        "/proc/sys/vm holds only files"
    );
}
