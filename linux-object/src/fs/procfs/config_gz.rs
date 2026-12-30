//! `/proc/config.gz`: the kernel configuration, gzip-compressed, as Linux
//! has it with `CONFIG_IKCONFIG_PROC`. What it says is `crate::kconfig`'s.
//! In its own file for the size ratchet.

use super::*;

/// `/proc/config.gz`: read-only, its size the compressed one, as
/// `ikconfig_read_current` gives it.
pub(super) struct ProcConfigGzINode;

/// Its inode number among the fixed ones of `/proc`.
const INODE: usize = 192;

impl INode for ProcConfigGzINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        slice_read_at(&crate::kconfig::gz(), offset, buf)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::DeviceError)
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
        let mut m = file_metadata(INODE, 0o444);
        m.size = crate::kconfig::gz().len();
        Ok(m)
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::procfs::proc_fs()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_reads_whole_at_any_offset_and_says_its_size() {
        let gz = crate::kconfig::gz();
        let node = PROC_ROOT.find("config.gz").unwrap();
        assert_eq!(node.metadata().unwrap().size, gz.len());
        let mut buf = alloc::vec![0u8; gz.len() + 10];
        assert_eq!(node.read_at(0, &mut buf).unwrap(), gz.len());
        assert_eq!(&buf[..gz.len()], &gz[..]);
        assert_eq!(node.read_at(3, &mut buf[..4]).unwrap(), 4);
        assert_eq!(&buf[..4], &gz[3..7]);
        assert_eq!(node.read_at(gz.len(), &mut buf).unwrap(), 0);
        assert!(node.write_at(0, b"x").is_err());
    }
}
