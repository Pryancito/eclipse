//! `ipcs` walks `/proc/sysvipc/{msg,sem,shm}`; a table that is not there is
//! a mechanism whose objects nobody can list or clean up.
use super::*;

fn read_all(inode: &Arc<dyn INode>) -> String {
    let mut buf = alloc::vec![0u8; 4096];
    let n = inode.read_at(0, &mut buf).unwrap();
    String::from_utf8(buf[..n].to_vec()).unwrap()
}

#[test]
fn the_directory_lists_and_resolves_all_three_tables() {
    let dir = PROC_SYSVIPC_DIR.clone();
    let mut names = alloc::vec::Vec::new();
    let mut i = 0;
    while let Ok(name) = dir.get_entry(i) {
        names.push(name);
        i += 1;
    }
    for table in ["msg", "sem", "shm"] {
        assert!(names.iter().any(|n| n == table), "{} is listed", table);
        let inode = dir
            .find(table)
            .unwrap_or_else(|_| panic!("{} resolves", table));
        let text = read_all(&inode);
        assert!(
            text.starts_with("       key "),
            "{} reads as a kernel table:\n{}",
            table,
            text
        );
    }
    assert!(dir.find("nope").is_err());
}

#[test]
fn each_table_has_its_own_inode() {
    let sem = PROC_SYSVIPC_DIR
        .find("sem")
        .unwrap()
        .metadata()
        .unwrap()
        .inode;
    let shm = PROC_SYSVIPC_DIR
        .find("shm")
        .unwrap()
        .metadata()
        .unwrap()
        .inode;
    let msg = PROC_SYSVIPC_DIR
        .find("msg")
        .unwrap()
        .metadata()
        .unwrap()
        .inode;
    assert!(sem != shm && shm != msg && sem != msg);
    assert!(
        read_all(&PROC_SYSVIPC_DIR.find("sem").unwrap()).contains("semid"),
        "sem is the semaphore table"
    );
    assert!(
        read_all(&PROC_SYSVIPC_DIR.find("shm").unwrap()).contains("shmid"),
        "shm is the shared-memory table"
    );
}
