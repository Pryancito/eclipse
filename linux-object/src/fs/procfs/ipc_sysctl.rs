//! `/proc/sys/kernel/{shmmax,shmall,shmmni,sem,msgmax,msgmnb,msgmni}`: the
//! System V IPC limits, as `ipc/ipc_sysctl.c` shows them.
//!
//! The `msg*` and `shm*` ones are the limits of the writer's IPC namespace
//! ([`crate::ipc::IpcLimits`]): read there, written there, and enforced by
//! `msgget`, `msgsnd`, `msgctl(IPC_SET)` and `shmget` from there (LTP
//! `msgget03` lowers `msgmni`, `shmget02` `shmmax`). `sem` is read only: its
//! four numbers are the compile-time limits of [`crate::ipc`]. Programs
//! (`ipcs -l`, PostgreSQL's `initdb`, gVisor's `proc_isolated` test) read
//! them to size what they ask for, and a missing file was `ENOENT` for all of
//! them.

use super::*;

/// `SEMMNS`: semaphores machine-wide, `SEMMNI * SEMMSL`.
const SEMMNS: usize = crate::ipc::SEMMNI * crate::ipc::SEMMSL;
/// `SEMOPM`: operations per `semop(2)`.
const SEMOPM: usize = 500;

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

/// A file's name, what reading it gives, and what writing it does (`None`:
/// read only).
type File = (&'static str, fn() -> String, Option<fn(&str) -> Result<()>>);

macro_rules! ns_limit {
    ($get:ident, $set:ident, $name:literal) => {
        fn $get() -> String {
            let ns = crate::ipc::current_ns();
            format!("{}\n", ns.limits.get($name).unwrap_or(0))
        }
        fn $set(text: &str) -> Result<()> {
            crate::ipc::current_ns()
                .limits
                .set($name, text)
                .map_err(|_| FsError::InvalidParam)
        }
    };
}

macro_rules! next_id {
    ($get:ident, $set:ident, $kind:ident) => {
        fn $get() -> String {
            let ns = crate::ipc::current_ns();
            format!("{}\n", ns.limits.next_id(crate::ipc::IpcKind::$kind))
        }
        fn $set(text: &str) -> Result<()> {
            crate::ipc::current_ns()
                .limits
                .set_next_id(crate::ipc::IpcKind::$kind, text)
                .map_err(|_| FsError::InvalidParam)
        }
    };
}

next_id!(msg_next_id, set_msg_next_id, Msg);
next_id!(sem_next_id, set_sem_next_id, Sem);
next_id!(shm_next_id, set_shm_next_id, Shm);
ns_limit!(msgmax, set_msgmax, "msgmax");
ns_limit!(msgmnb, set_msgmnb, "msgmnb");
ns_limit!(msgmni, set_msgmni, "msgmni");
ns_limit!(shmall, set_shmall, "shmall");
ns_limit!(shmmax, set_shmmax, "shmmax");
ns_limit!(shmmni, set_shmmni, "shmmni");

/// The files, in the order Linux lists them under `/proc/sys/kernel`.
pub(super) const FILES: [File; 10] = [
    ("msg_next_id", msg_next_id, Some(set_msg_next_id)),
    ("msgmax", msgmax, Some(set_msgmax)),
    ("msgmnb", msgmnb, Some(set_msgmnb)),
    ("msgmni", msgmni, Some(set_msgmni)),
    ("sem", sem, None),
    ("sem_next_id", sem_next_id, Some(set_sem_next_id)),
    ("shm_next_id", shm_next_id, Some(set_shm_next_id)),
    ("shmall", shmall, Some(set_shmall)),
    ("shmmax", shmmax, Some(set_shmmax)),
    ("shmmni", shmmni, Some(set_shmmni)),
];

/// The first of the inode numbers the files take, one each.
const FIRST_INODE: usize = 300;

/// The file called `name`, if it is one of [`FILES`].
pub(super) fn find(name: &str) -> Option<Arc<dyn INode>> {
    let i = FILES.iter().position(|(n, _, _)| *n == name)?;
    let (_, generate, store) = FILES[i];
    Some(match store {
        Some(store) => Arc::new(ProcSysWritableINode {
            inode: FIRST_INODE + i,
            generate,
            store,
        }),
        None => Arc::new(ProcSysValueINode(ProcSeqINode {
            inode: FIRST_INODE + i,
            generate,
        })),
    })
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
    fn a_written_limit_is_the_namespaces_and_reads_back() {
        // Through the file, with the value it has (other tests read it).
        let f = find("msgmnb").unwrap();
        assert_eq!(f.write_at(0, b"16384\n"), Ok(6));
        assert_eq!(read("msgmnb"), "16384\n");
        assert!(f.write_at(0, b"-1").is_err());
        assert!(find("msgmni").unwrap().write_at(0, b"32769").is_err());
        assert!(find("sem").unwrap().write_at(0, b"1 2 3 4").is_err());
        // And on limits of their own: what is written is what is kept.
        let limits = crate::ipc::IpcLimits::default();
        limits.set("msgmni", "32").unwrap();
        limits.set("shmmax", "8192\n").unwrap();
        assert_eq!((limits.msgmni(), limits.shmmax()), (32, 8192));
        assert!(limits.set("shmmax", "-5").is_err());
        assert!(limits.set("shmmni", "32769").is_err());
    }

    #[test]
    fn a_next_id_is_spent_by_the_creation_it_names() {
        let limits = crate::ipc::IpcLimits::default();
        assert_eq!(limits.next_id(crate::ipc::IpcKind::Shm), -1);
        assert!(limits.set_next_id(crate::ipc::IpcKind::Shm, "-2").is_err());
        limits
            .set_next_id(crate::ipc::IpcKind::Shm, "4242\n")
            .unwrap();
        assert_eq!(limits.take_next_id(crate::ipc::IpcKind::Shm), Some(4242));
        assert_eq!(limits.next_id(crate::ipc::IpcKind::Shm), -1);
        assert_eq!(limits.take_next_id(crate::ipc::IpcKind::Msg), None);
        // The id asked for or the next free one after it, else the
        // counter's next free one.
        let mut counter = 5;
        let taken = |i: usize| i == 5 || i == 7;
        assert_eq!(crate::ipc::pick_id(Some(9), &mut counter, taken), Ok(9));
        assert_eq!(crate::ipc::pick_id(Some(7), &mut counter, taken), Ok(8));
        assert_eq!(crate::ipc::pick_id(None, &mut counter, taken), Ok(6));
        assert_eq!(crate::ipc::pick_id(None, &mut counter, taken), Ok(8));
        assert_eq!(read("msg_next_id"), "-1\n");
    }

    #[test]
    fn an_unknown_name_is_not_a_file() {
        assert!(find("shmmin").is_none());
    }
}
