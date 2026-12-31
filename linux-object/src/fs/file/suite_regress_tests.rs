//! What a write promises about the disk, and what a punched hole leaves in
//! the page cache: regressions first caught by xfstests in QEMU, kept here
//! so they come back in seconds and not after an hour of a booted suite.
//!
//! Each test names the xfstests case that found it. The tests are written
//! from the behaviour Linux documents (`open(2)`, `fallocate(2)`,
//! `chattr(1)`), not from the suite's code.

use super::*;
use lock::Mutex;
use rcore_fs::vfs::FileSystem;
use rcore_fs_ramfs::RamFS;

/// A file that remembers which of the calls that put a write on the disk
/// it was asked for, in order, over a RAM file that holds the bytes.
struct Spy {
    inner: Arc<dyn INode>,
    calls: Mutex<Vec<&'static str>>,
    /// What `fs_flags` answers (`FS_IOC_GETFLAGS`).
    flags: Option<u32>,
}

impl Spy {
    fn over_ram(flags: Option<u32>) -> (Arc<dyn FileSystem>, Arc<Self>) {
        let fs = RamFS::new();
        let inner = fs.root_inode().create("f", FileType::File, 0o644).unwrap();
        let spy = Arc::new(Self {
            inner,
            calls: Mutex::new(Vec::new()),
            flags,
        });
        (fs, spy)
    }
    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().clone()
    }
}

impl INode for Spy {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
        self.inner.read_at(offset, buf)
    }
    fn write_at(&self, offset: usize, buf: &[u8]) -> rcore_fs::vfs::Result<usize> {
        self.calls.lock().push("write");
        self.inner.write_at(offset, buf)
    }
    fn write_out(&self) -> rcore_fs::vfs::Result<()> {
        self.calls.lock().push("write_out");
        Ok(())
    }
    fn sync_all(&self) -> rcore_fs::vfs::Result<()> {
        self.calls.lock().push("sync_all");
        Ok(())
    }
    fn sync_data(&self) -> rcore_fs::vfs::Result<()> {
        self.calls.lock().push("sync_data");
        Ok(())
    }
    fn fs_flags(&self) -> Option<u32> {
        self.flags
    }
    fn poll(&self) -> rcore_fs::vfs::Result<rcore_fs::vfs::PollStatus> {
        self.inner.poll()
    }
    fn metadata(&self) -> rcore_fs::vfs::Result<rcore_fs::vfs::Metadata> {
        self.inner.metadata()
    }
    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }
}

/// Write `b"data"` at 0 through the one function every write(2) passes,
/// with `flags`, and say what reached the file.
fn write_with(flags: OpenFlags, fs_flags: Option<u32>) -> Vec<&'static str> {
    let (_fs, spy) = Spy::over_ram(fs_flags);
    let inode: Arc<dyn INode> = spy.clone();
    assert_eq!(write_to_inode(&inode, flags, 0, b"data", false).unwrap(), 4);
    spy.calls()
}

/// generic/737: an `O_SYNC` write is on the disk with its metadata when it
/// returns. The flag used to be kept and never acted on, and the file was
/// gone after a shutdown right behind the write.
#[test]
fn an_o_sync_write_syncs_the_file_before_it_returns() {
    let calls = write_with(OpenFlags::WRONLY | OpenFlags::SYNC, None);
    assert_eq!(calls, ["write", "sync_all"]);
}

/// `O_DSYNC` asks for the data (and what is needed to read it back), not
/// for every attribute: `sync_data`, as `fdatasync(2)`.
#[test]
fn an_o_dsync_write_syncs_the_data_before_it_returns() {
    let calls = write_with(OpenFlags::WRONLY | OpenFlags::DSYNC, None);
    assert_eq!(calls, ["write", "sync_data"]);
}

/// A plain write asks nothing of the disk: the syncs above are the flags'
/// doing, not every write's (which would make each one an `fsync`).
#[test]
fn a_plain_write_does_not_sync() {
    let calls = write_with(OpenFlags::WRONLY, None);
    assert_eq!(calls, ["write"]);
}

/// generic/629: a file with `FS_SYNC_FL` (`chattr +S`) is written as if
/// opened `O_SYNC`, whatever the open flags say. Only the open flags were
/// looked at, so a copy into a `+S` file was lost at the power cut after it.
#[test]
fn a_write_to_a_chattr_s_file_is_synchronous() {
    const FS_SYNC_FL: u32 = 0x8;
    let calls = write_with(OpenFlags::WRONLY, Some(FS_SYNC_FL));
    assert_eq!(calls, ["write", "sync_all"]);
    // Another flag (`+A`, no atime) is not `+S`.
    let calls = write_with(OpenFlags::WRONLY, Some(0x80));
    assert_eq!(calls, ["write"]);
}

/// generic/271: an `O_DIRECT` write is on the device when it returns, past
/// any buffer the filesystem keeps of its own (btrfs joins a file's last
/// write with the next), so the disk's `EIO` is the write's. It used to sit
/// in that buffer and succeed over a failing disk.
#[test]
fn an_o_direct_write_leaves_no_filesystem_buffer_behind() {
    let calls = write_with(OpenFlags::WRONLY | OpenFlags::DIRECT, None);
    assert_eq!(calls, ["write", "write_out"]);
}

/// fsx `PUNCH_HOLE` then `READ BAD DATA` (generic/075, 091, 127): a hole
/// punched in a file whose pages are in the page cache reads as zeros
/// through the cache too, and only over the range punched. The blocks went
/// and the cached copy stayed, so a read (or the next writeback) brought
/// the punched bytes back.
#[test]
fn punching_a_hole_zeroes_the_cached_pages_of_the_range() {
    let fs = RamFS::new();
    let file = fs.root_inode().create("f", FileType::File, 0o644).unwrap();
    let len = 3 * PAGE_SIZE;
    file.write_at(0, &alloc::vec![0xa5; len]).unwrap();
    let (vmo, _lock) = store_through_mapping(&file, 0, &alloc::vec![0xa5; len]);
    // From inside the first page to inside the last one.
    let (at, n) = (100, 2 * PAGE_SIZE);
    super::punch_cached(&file, at, n)
        .expect("tmpfs punches holes")
        .unwrap();
    let mut back = alloc::vec![0u8; len];
    vmo.read(0, &mut back).unwrap();
    assert!(back[..at].iter().all(|&b| b == 0xa5), "before the hole");
    assert!(
        back[at..at + n].iter().all(|&b| b == 0),
        "the cache still has the punched bytes"
    );
    assert!(back[at + n..].iter().all(|&b| b == 0xa5), "after the hole");
    // And the file under it agrees.
    let mut disk = alloc::vec![0u8; len];
    file.read_at(0, &mut disk).unwrap();
    assert_eq!(disk, back);
}
