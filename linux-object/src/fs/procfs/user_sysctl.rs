//! `/proc/sys/user`: the limits each user namespace sets on its users
//! (`kernel/ucount.c`'s `user_table`), read and written in the namespace
//! of whoever opens them. Only the fanotify ones are here: they are the
//! ones this kernel counts per namespace.

use super::*;

/// The directory's inode number, then its files'.
const DIR_INODE: usize = 210;

/// The files, in `user_table` order.
const FILES: [(&str, bool); 2] = [("max_fanotify_groups", false), ("max_fanotify_marks", true)];

/// The user namespace of the process that reads or writes.
fn current_ns() -> usize {
    current_process()
        .and_then(|p| {
            p.try_linux()
                .map(|lp| crate::fs::fanotify::ns_key(&lp.user_ns()))
        })
        .unwrap_or(0)
}

fn gen_groups() -> String {
    alloc::format!("{}\n", crate::fs::fanotify::ns_limit(current_ns(), false))
}

fn gen_marks() -> String {
    alloc::format!("{}\n", crate::fs::fanotify::ns_limit(current_ns(), true))
}

/// `proc_doulongvec_minmax` from 0 to `INT_MAX`.
fn store(marks: bool, text: &str) -> Result<()> {
    match text.trim().parse::<i64>() {
        Ok(v) if (0..=i32::MAX as i64).contains(&v) => {
            crate::fs::fanotify::set_ns_limit(current_ns(), marks, v as usize);
            Ok(())
        }
        _ => Err(FsError::InvalidParam),
    }
}

fn store_groups(text: &str) -> Result<()> {
    store(false, text)
}

fn store_marks(text: &str) -> Result<()> {
    store(true, text)
}

fn file(i: usize) -> Arc<dyn INode> {
    #[allow(clippy::type_complexity)]
    let (generate, store): (fn() -> String, fn(&str) -> Result<()>) = if i == 0 {
        (gen_groups, store_groups)
    } else {
        (gen_marks, store_marks)
    };
    Arc::new(ProcSysWritableINode {
        inode: DIR_INODE + 1 + i,
        generate,
        store,
    })
}

/// The directory.
pub(super) struct ProcSysUserDirINode;

impl INode for ProcSysUserDirINode {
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
            "." => Ok(Arc::new(ProcSysUserDirINode)),
            ".." => Ok(PROC_SYS_DIR.clone()),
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

    #[test]
    fn the_initial_namespace_shares_the_fanotify_limits() {
        let f = ProcSysUserDirINode.find("max_fanotify_groups").unwrap();
        let mut buf = [0u8; 32];
        let n = f.read_at(0, &mut buf).unwrap();
        let shown: usize = core::str::from_utf8(&buf[..n])
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(shown, crate::fs::fanotify::ns_limit(0, false));
        assert!(f.write_at(0, b"-1\n").is_err());
        assert_eq!(
            ProcSysUserDirINode.get_entry(3).unwrap(),
            "max_fanotify_marks"
        );
    }
}
