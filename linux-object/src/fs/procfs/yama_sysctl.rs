//! `/proc/sys/kernel/yama`: `ptrace_scope`
//! ([`crate::process::ptrace::yama`]). A write out of range, or any write
//! once the scope is 3, is `EINVAL` and changes nothing.

use super::*;
use crate::process::ptrace::yama;

/// The directory's own inode number; `ptrace_scope` is the next.
const DIR_INODE: usize = 190;

fn generate() -> String {
    alloc::format!("{}\n", yama::scope())
}

fn store(text: &str) -> Result<()> {
    if yama::set_scope(text) {
        Ok(())
    } else {
        Err(FsError::InvalidParam)
    }
}

/// The directory.
pub(super) struct ProcSysKernelYamaDirINode;

impl INode for ProcSysKernelYamaDirINode {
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
            "." => Ok(Arc::new(ProcSysKernelYamaDirINode)),
            ".." => Ok(PROC_SYS_KERNEL_DIR.clone()),
            "ptrace_scope" => Ok(Arc::new(ProcSysWritableINode {
                inode: DIR_INODE + 1,
                generate,
                store,
            })),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            2 => Ok("ptrace_scope".into()),
            _ => Err(FsError::EntryNotFound),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ptrace_scope_reads_as_the_scope() {
        let f = ProcSysKernelYamaDirINode.find("ptrace_scope").unwrap();
        let mut buf = [0u8; 8];
        let n = f.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf[..n], alloc::format!("{}\n", yama::scope()).as_bytes());
        assert_eq!(
            ProcSysKernelYamaDirINode.get_entry(2).unwrap(),
            "ptrace_scope"
        );
    }
}
