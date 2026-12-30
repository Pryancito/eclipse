//! `/proc/sys/kernel/{shmmax,shmall,shmmni,sem,msgmax,msgmnb,msgmni}`: the
//! System V IPC limits, as `ipc/ipc_sysctl.c` shows them.
//!
//! They are read here, not set: the limits this kernel enforces are the
//! compile-time ones of [`crate::ipc`], which are Linux's defaults, so what
//! these files say is what `shmget`/`semget`/`msgget` will do. Programs
//! (`ipcs -l`, PostgreSQL's `initdb`, gVisor's `proc_isolated` test) read
//! them to size what they ask for, and a missing file was `ENOENT` for all of
//! them.

use super::*;

/// `SHMALL` (`include/uapi/linux/shm.h`): pages of shared memory machine-wide,
/// `ULONG_MAX - (1UL << 24)`, the same as `SHMMAX`.
const SHMALL: usize = usize::MAX - (1 << 24);
/// `SEMMNS`: semaphores machine-wide, `SEMMNI * SEMMSL`.
const SEMMNS: usize = crate::ipc::SEMMNI * crate::ipc::SEMMSL;
/// `SEMOPM`: operations per `semop(2)`.
const SEMOPM: usize = 500;

fn shmmax() -> String {
    format!("{}\n", crate::ipc::SHMMAX)
}
fn shmall() -> String {
    format!("{}\n", SHMALL)
}
fn shmmni() -> String {
    format!("{}\n", crate::ipc::SHMMNI)
}
/// One line, tab-separated, in `SEMMSL SEMMNS SEMOPM SEMMNI` order.
fn sem() -> String {
    format!(
        "{}\t{}\t{}\t{}\n",
        crate::ipc::SEMMSL,
        SEMMNS,
        SEMOPM,
        crate::ipc::SEMMNI
    )
}
fn msgmax() -> String {
    format!("{}\n", crate::ipc::MSGMAX)
}
fn msgmnb() -> String {
    format!("{}\n", crate::ipc::MSGMNB)
}
fn msgmni() -> String {
    format!("{}\n", crate::ipc::MSGMNI)
}

/// A file's name and what reading it gives.
type File = (&'static str, fn() -> String);

/// The files, in the order Linux lists them under `/proc/sys/kernel`.
pub(super) const FILES: [File; 7] = [
    ("msgmax", msgmax),
    ("msgmnb", msgmnb),
    ("msgmni", msgmni),
    ("sem", sem),
    ("shmall", shmall),
    ("shmmax", shmmax),
    ("shmmni", shmmni),
];

/// The first of the inode numbers the files take, one each.
const FIRST_INODE: usize = 300;

/// The file called `name`, if it is one of [`FILES`].
pub(super) fn find(name: &str) -> Option<Arc<dyn INode>> {
    let i = FILES.iter().position(|(n, _)| *n == name)?;
    Some(Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: FIRST_INODE + i,
        generate: FILES[i].1,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(name: &str) -> String {
        let f = find(name).unwrap();
        let mut buf = [0u8; 96];
        let n = f.read_at(0, &mut buf).unwrap();
        String::from(core::str::from_utf8(&buf[..n]).unwrap())
    }

    #[test]
    fn the_limits_read_as_linux_defaults() {
        // `include/uapi/linux/{shm,sem,msg}.h` on a 64-bit machine.
        assert_eq!(read("shmmax"), "18446744073692774399\n");
        assert_eq!(read("shmall"), "18446744073692774399\n");
        assert_eq!(read("shmmni"), "4096\n");
        assert_eq!(read("sem"), "32000\t1024000000\t500\t32000\n");
        assert_eq!(read("msgmax"), "8192\n");
        assert_eq!(read("msgmnb"), "16384\n");
        assert_eq!(read("msgmni"), "32000\n");
    }

    #[test]
    fn an_unknown_name_is_not_a_file() {
        assert!(find("shmmin").is_none());
    }
}
