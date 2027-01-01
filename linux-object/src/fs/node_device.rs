//! A device opened through a node that only names it (`mknod` on a tmpfs or
//! an overlay): the device does the I/O, the node is what the descriptor is.
//!
//! On Linux the open file of such a node keeps the node's inode: `fstat`
//! gives the node's device and number, `/proc/locks` names the lock by them,
//! and `fchmod` or `fsetxattr` change the node. Only reads, writes and the
//! device's own calls go to the driver (`chrdev_open` swaps `f_op`, not the
//! inode).

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::future::Future;
use core::pin::Pin;

use delegate::delegate;
use rcore_fs::vfs::{
    AtimeMode, FileSystem, FileType, INode, ListedEntries, MMapArea, Metadata, PollStatus, Result,
    Timespec, XattrCall, XattrOut,
};

/// The device `dev`, opened through `node`.
pub fn wrap(node: Arc<dyn INode>, dev: Arc<dyn INode>) -> Arc<dyn INode> {
    Arc::new(NodeDevice { node, dev })
}

struct NodeDevice {
    node: Arc<dyn INode>,
    dev: Arc<dyn INode>,
}

impl INode for NodeDevice {
    delegate! {
        to self.dev {
            fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize>;
            fn read_at_atime(&self, offset: usize, buf: &mut [u8], atime: AtimeMode) -> Result<usize>;
            fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize>;
            fn write_at_dense(&self, offset: usize, buf: &[u8]) -> Result<usize>;
            fn write_direct(&self, offset: usize, buf: &[u8]) -> Result<usize>;
            fn poll(&self) -> Result<PollStatus>;
            fn sync_all(&self) -> Result<()>;
            fn sync_data(&self) -> Result<()>;
            fn resize(&self, len: usize) -> Result<()>;
            fn create(&self, name: &str, type_: FileType, mode: u32) -> Result<Arc<dyn INode>>;
            fn create2(&self, name: &str, type_: FileType, mode: u32, data: usize) -> Result<Arc<dyn INode>>;
            fn link(&self, name: &str, other: &Arc<dyn INode>) -> Result<()>;
            fn unlink(&self, name: &str) -> Result<()>;
            fn move_(&self, old_name: &str, target: &Arc<dyn INode>, new_name: &str) -> Result<()>;
            fn preallocate(&self, offset: usize, len: usize) -> Option<Result<()>>;
            fn grow(&self, len: usize) -> Option<Result<()>>;
            fn find_by_ino(&self, ino: usize) -> Option<Result<Arc<dyn INode>>>;
            fn exchange(&self, name: &str, target: &Arc<dyn INode>, target_name: &str) -> Result<()>;
            fn find(&self, name: &str) -> Result<Arc<dyn INode>>;
            fn get_entry(&self, id: usize) -> Result<String>;
            fn get_entry_with_metadata(&self, id: usize) -> Result<(Metadata, String)>;
            fn entries(&self) -> Option<Result<Arc<dyn ListedEntries>>>;
            fn jump(&self) -> Option<Result<(Arc<dyn INode>, String)>>;
            fn follow_denied(&self) -> bool;
            fn mount_token(&self) -> Option<Arc<dyn Any + Send + Sync>>;
            fn seq_text(&self) -> Option<Result<Vec<u8>>>;
            fn io_control(&self, cmd: u32, data: usize) -> Result<usize>;
            fn mmap(&self, area: MMapArea) -> Result<()>;
            fn seek_data_hole(&self, data: bool, offset: usize) -> Option<Option<usize>>;
            fn punch_hole(&self, offset: usize, len: usize) -> Option<Result<()>>;
            fn device_number(&self) -> Option<usize>;
            fn notify_backing(&self) -> Option<Arc<dyn INode>>;
        }
    }

    delegate! {
        to self.node {
            fn metadata(&self) -> Result<Metadata>;
            fn set_metadata(&self, metadata: &Metadata) -> Result<()>;
            fn birth_time(&self) -> Option<Timespec>;
            fn fs_flags(&self) -> Option<u32>;
            fn set_fs_flags(&self, flags: u32) -> Option<Result<()>>;
            fn xattr(&self, call: XattrCall<'_>) -> Option<Result<XattrOut>>;
            fn keeps_xattrs(&self) -> bool;
            fn fs(&self) -> Arc<dyn FileSystem>;
            fn node_identity(&self) -> Option<(usize, usize)>;
        }
    }

    fn async_poll<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<PollStatus>> + Send + Sync + 'a>> {
        self.dev.async_poll()
    }

    /// The device's: whatever asks what an open file is (a terminal, a
    /// sound card) asks the driver.
    fn as_any_ref(&self) -> &dyn Any {
        self.dev.as_any_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcore_fs_ramfs::RamFS;

    #[test]
    fn the_node_is_what_it_is_and_the_device_what_it_does() {
        let a = RamFS::new();
        let b = RamFS::new();
        let node = a
            .root_inode()
            .create("n", FileType::CharDevice, 0o600)
            .unwrap();
        let dev = b.root_inode().create("d", FileType::File, 0o644).unwrap();
        dev.write_at(0, b"hi").unwrap();
        let f = wrap(node.clone(), dev.clone());
        let mut buf = [0u8; 2];
        assert_eq!(f.read_at(0, &mut buf).unwrap(), 2);
        assert_eq!(&buf, b"hi");
        assert_eq!(f.metadata().unwrap().inode, node.metadata().unwrap().inode);
        assert_eq!(f.node_identity(), node.node_identity());
    }
}
