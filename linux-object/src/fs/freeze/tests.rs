//! `FIFREEZE` / `FITHAW` (`xfs_freeze`, xfstests' freeze tests): a freeze
//! puts on the disk what the filesystem holds, a second freeze is `EBUSY`,
//! a thaw of a filesystem that is not frozen is `EINVAL`, and a thawed
//! filesystem freezes again. Both were `ENOTTY`, and the tests that need
//! them did not run.

use super::*;
use alloc::sync::Arc;
use core::sync::atomic::AtomicUsize;
use rcore_fs::vfs::{FsInfo, INode};

/// A filesystem that counts its syncs.
#[derive(Default)]
struct Counted(AtomicUsize);

impl FileSystem for Counted {
    fn sync(&self) -> rcore_fs::vfs::Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn root_inode(&self) -> Arc<dyn INode> {
        unimplemented!("not walked")
    }
    fn info(&self) -> FsInfo {
        FsInfo {
            bsize: 4096,
            frsize: 4096,
            blocks: 0,
            bfree: 0,
            bavail: 0,
            files: 0,
            ffree: 0,
            namemax: 255,
            ftype: 0x9123_683e,
        }
    }
}

#[test]
fn a_freeze_syncs_and_holds_until_the_thaw() {
    let counted = Arc::new(Counted::default());
    let fs: Arc<dyn FileSystem> = counted.clone();
    assert!(!is_frozen(&fs));
    freeze(&fs).unwrap();
    assert!(is_frozen(&fs));
    assert_eq!(counted.0.load(Ordering::SeqCst), 1, "frozen unsynced");
    assert_eq!(freeze(&fs), Err(LxError::EBUSY), "frozen twice");
    thaw(&fs).unwrap();
    assert!(!is_frozen(&fs));
    assert_eq!(thaw(&fs), Err(LxError::EINVAL), "thawed twice");
    freeze(&fs).unwrap();
    thaw(&fs).unwrap();
}

/// Another filesystem is not frozen with this one.
#[test]
fn a_freeze_is_of_one_filesystem() {
    let a: Arc<dyn FileSystem> = Arc::new(Counted::default());
    let b: Arc<dyn FileSystem> = Arc::new(Counted::default());
    freeze(&a).unwrap();
    assert!(!is_frozen(&b));
    assert_eq!(thaw(&b), Err(LxError::EINVAL));
    thaw(&a).unwrap();
}
