//! `/proc/sys/fs/quota`: the disk quota statistics (`fs/quota/dquot.c`'s
//! `fs_dqstats_table`). Quota tools take the directory being there as the
//! kernel having quota (`/proc/sys/fs/quota`, quota-tools' `kern_qfmt_supp`,
//! xfstests' `_require_quota`). Eclipse keeps no dquot cache, so the counts
//! are 0, and `warnings` (netlink warnings, 1 on Linux) is said as on.

use super::*;

const DIR_INODE: usize = 230;

const NAMES: [&str; 9] = [
    "lookups",
    "drops",
    "reads",
    "writes",
    "cache_hits",
    "allocated_dquots",
    "free_dquots",
    "syncs",
    "warnings",
];

fn zero() -> String {
    String::from("0\n")
}

fn one() -> String {
    String::from("1\n")
}

fn read_only(_: &str) -> Result<()> {
    Err(FsError::NotPermitted)
}

/// The directory.
pub(super) struct ProcSysFsQuotaDirINode;

impl INode for ProcSysFsQuotaDirINode {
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
            "." => Ok(Arc::new(ProcSysFsQuotaDirINode)),
            ".." => Ok(PROC_SYS_FS_DIR.clone()),
            _ => {
                let i = NAMES
                    .iter()
                    .position(|n| *n == name)
                    .ok_or(FsError::EntryNotFound)?;
                Ok(Arc::new(ProcSysWritableINode {
                    inode: DIR_INODE + 1 + i,
                    generate: if name == "warnings" { one } else { zero },
                    store: read_only,
                }))
            }
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            n => NAMES
                .get(n - 2)
                .map(|s| String::from(*s))
                .ok_or(FsError::EntryNotFound),
        }
    }
}
