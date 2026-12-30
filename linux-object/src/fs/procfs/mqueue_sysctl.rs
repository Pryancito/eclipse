//! `/proc/sys/fs/mqueue`: the POSIX message queue limits
//! ([`crate::ipc::mqueue::limits`]), read and written as Linux's
//! `ipc/mq_sysctl.c` has them. A write out of a file's range is `EINVAL`
//! and changes nothing.

use super::*;
use crate::ipc::{MqLimit, MSGSIZE_DEFAULT, MSGSIZE_MAX, MSG_DEFAULT, MSG_MAX, QUEUES_MAX};

/// The directory's own inode number, then one for each file in
/// [`FILES`] order.
const DIR_INODE: usize = 180;

/// The files, in the order `readdir` lists them on Linux.
const FILES: [(&str, &MqLimit); 5] = [
    ("msg_default", &MSG_DEFAULT),
    ("msg_max", &MSG_MAX),
    ("msgsize_default", &MSGSIZE_DEFAULT),
    ("msgsize_max", &MSGSIZE_MAX),
    ("queues_max", &QUEUES_MAX),
];

fn store(limit: &MqLimit, text: &str) -> Result<()> {
    if limit.set(text) {
        Ok(())
    } else {
        Err(FsError::InvalidParam)
    }
}

macro_rules! knob {
    ($gen:ident, $store:ident, $limit:expr) => {
        fn $gen() -> String {
            alloc::format!("{}\n", $limit.get())
        }
        fn $store(text: &str) -> Result<()> {
            store(&$limit, text)
        }
    };
}
knob!(gen_msg_default, store_msg_default, MSG_DEFAULT);
knob!(gen_msg_max, store_msg_max, MSG_MAX);
knob!(gen_msgsize_default, store_msgsize_default, MSGSIZE_DEFAULT);
knob!(gen_msgsize_max, store_msgsize_max, MSGSIZE_MAX);
knob!(gen_queues_max, store_queues_max, QUEUES_MAX);

/// How one knob is read and written: the pair that `ProcSysWritableINode` takes.
type Knob = (fn() -> String, fn(&str) -> Result<()>);

/// The file at `FILES[i]`.
fn file(i: usize) -> Arc<dyn INode> {
    let (generate, store): Knob = match i {
        0 => (gen_msg_default, store_msg_default),
        1 => (gen_msg_max, store_msg_max),
        2 => (gen_msgsize_default, store_msgsize_default),
        3 => (gen_msgsize_max, store_msgsize_max),
        _ => (gen_queues_max, store_queues_max),
    };
    Arc::new(ProcSysWritableINode {
        inode: DIR_INODE + 1 + i,
        generate,
        store,
    })
}

/// The directory.
pub(super) struct ProcSysFsMqueueDirINode;

impl INode for ProcSysFsMqueueDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(DIR_INODE, 0))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::procfs::proc_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(ProcSysFsMqueueDirINode)),
            ".." => Ok(PROC_SYS_FS_DIR.clone()),
            _ => FILES
                .iter()
                .position(|(n, _)| *n == name)
                .map(file)
                .ok_or(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            _ => FILES
                .get(id - 2)
                .map(|(n, _)| String::from(*n))
                .ok_or(FsError::EntryNotFound),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(name: &str) -> String {
        let f = ProcSysFsMqueueDirINode.find(name).unwrap();
        let mut buf = [0u8; 32];
        let n = f.read_at(0, &mut buf).unwrap();
        String::from(core::str::from_utf8(&buf[..n]).unwrap())
    }

    #[test]
    fn the_mqueue_limits_are_listed_read_and_written_in_range() {
        let names: Vec<String> = (2..7)
            .map(|i| ProcSysFsMqueueDirINode.get_entry(i).unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "msg_default",
                "msg_max",
                "msgsize_default",
                "msgsize_max",
                "queues_max"
            ]
        );
        assert_eq!(read("msgsize_max"), "8192\n");
        let f = ProcSysFsMqueueDirINode.find("msgsize_max").unwrap();
        // Below `MIN_MSGSIZEMAX` and above `HARD_MSGSIZEMAX`: refused, kept.
        assert!(f.write_at(0, b"127\n").is_err());
        assert!(f.write_at(0, b"16777217\n").is_err());
        assert!(f.write_at(0, b"lots\n").is_err());
        assert_eq!(read("msgsize_max"), "8192\n");
        // The value it already has, so that tests running beside this one
        // that read the ceiling see no change.
        assert_eq!(f.write_at(0, b"8192\n").unwrap(), 5);
        assert_eq!(read("msgsize_max"), "8192\n");
    }
}
