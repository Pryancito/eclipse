//! `/proc/sys/fs/fanotify`: the fanotify limits
//! ([`crate::fs::fanotify`]), read and written as Linux's
//! `fs/notify/fanotify/fanotify_user.c` has them. A write of something that
//! is not a number in range is `EINVAL` and changes nothing.

use super::*;
use core::sync::atomic::{AtomicUsize, Ordering};

/// The directory's own inode number, then one for each file in
/// [`FILES`] order.
const DIR_INODE: usize = 200;

/// The files, in the order `readdir` lists them on Linux.
const FILES: [(&str, &AtomicUsize); 3] = [
    ("max_queued_events", &crate::fs::fanotify::MAX_QUEUED_EVENTS),
    ("max_user_groups", &crate::fs::fanotify::MAX_USER_GROUPS),
    ("max_user_marks", &crate::fs::fanotify::MAX_USER_MARKS),
];

/// `proc_dointvec_minmax` with a minimum of 0 and `INT_MAX` above.
fn store(limit: &AtomicUsize, text: &str) -> Result<()> {
    match text.trim().parse::<i64>() {
        Ok(v) if (0..=i32::MAX as i64).contains(&v) => {
            limit.store(v as usize, Ordering::Relaxed);
            Ok(())
        }
        _ => Err(FsError::InvalidParam),
    }
}

macro_rules! knob {
    ($gen:ident, $store:ident, $i:expr) => {
        fn $gen() -> String {
            alloc::format!("{}\n", FILES[$i].1.load(Ordering::Relaxed))
        }
        fn $store(text: &str) -> Result<()> {
            store(FILES[$i].1, text)
        }
    };
}
knob!(gen_queued, store_queued, 0);
knob!(gen_groups, store_groups, 1);
knob!(gen_marks, store_marks, 2);

type Knob = (fn() -> String, fn(&str) -> Result<()>);

fn file(i: usize) -> Arc<dyn INode> {
    let (generate, store): Knob = match i {
        0 => (gen_queued, store_queued),
        1 => (gen_groups, store_groups),
        _ => (gen_marks, store_marks),
    };
    Arc::new(ProcSysWritableINode {
        inode: DIR_INODE + 1 + i,
        generate,
        store,
    })
}

/// `/proc/sys/vm/vfs_cache_pressure`: how hard reclaim goes after the
/// inode and dentry caches (default 100). Kept and read back; this
/// kernel's `drop_caches` drops what it can whatever it says.
static VFS_CACHE_PRESSURE: AtomicUsize = AtomicUsize::new(100);

fn gen_pressure() -> String {
    alloc::format!("{}\n", VFS_CACHE_PRESSURE.load(Ordering::Relaxed))
}

fn store_pressure(text: &str) -> Result<()> {
    store(&VFS_CACHE_PRESSURE, text)
}

/// The `vfs_cache_pressure` file.
pub(super) fn vfs_cache_pressure() -> Arc<dyn INode> {
    Arc::new(ProcSysWritableINode {
        inode: DIR_INODE + 1 + FILES.len(),
        generate: gen_pressure,
        store: store_pressure,
    })
}

/// The directory.
pub(super) struct ProcSysFsFanotifyDirINode;

impl INode for ProcSysFsFanotifyDirINode {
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
            "." => Ok(Arc::new(ProcSysFsFanotifyDirINode)),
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
        let f = ProcSysFsFanotifyDirINode.find(name).unwrap();
        let mut buf = [0u8; 32];
        let n = f.read_at(0, &mut buf).unwrap();
        String::from(core::str::from_utf8(&buf[..n]).unwrap())
    }

    #[test]
    fn the_fanotify_limits_are_listed_read_and_written_in_range() {
        let names: Vec<String> = (2..5)
            .map(|i| ProcSysFsFanotifyDirINode.get_entry(i).unwrap())
            .collect();
        assert_eq!(
            names,
            ["max_queued_events", "max_user_groups", "max_user_marks"]
        );
        assert_eq!(read("max_queued_events"), "16384\n");
        let f = ProcSysFsFanotifyDirINode.find("max_user_groups").unwrap();
        let before = read("max_user_groups");
        assert!(f.write_at(0, b"-1\n").is_err());
        assert_eq!(read("max_user_groups"), before);
        f.write_at(0, b"77\n").unwrap();
        assert_eq!(read("max_user_groups"), "77\n");
        f.write_at(0, before.as_bytes()).unwrap();
    }
}
