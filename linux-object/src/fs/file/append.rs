//! `O_APPEND` across open file descriptions.
//!
//! An appending `write(2)` reads the file's size and writes there. The
//! per-`File` lock (or, for a file served from userspace, the per-`File`
//! write turn) keeps two writers of ONE open file apart, but two processes
//! that each opened the same log with `O_APPEND` have two `File`s: both read
//! the same size, and the second write lands over the first. Linux holds the
//! inode lock across both steps (`generic_file_write_iter`); here the size
//! read and the write are made under a lock of the file's own, looked up by
//! its `(device, inode)` in a small table: two files that share a slot only
//! take turns at appending.
//!
//! Only appending writes to regular files take it; every other write is as
//! it was.

use crate::fs::yielding::YieldingMutex;
use crate::sync::{TurnGate, TurnGuard};
use rcore_fs::vfs::{FileType, INode, Metadata};

/// How many files can be appended to at once without waiting for another.
const SLOTS: usize = 64;

/// For the files whose write is made under the open file's lock: the lock
/// taken with it. Held across the write, which on a filesystem of a disk
/// served from userspace waits for its driver giving the CPU away: so a
/// lock that wait takes along, and that another appender waits for giving
/// the CPU away too (`crate::fs::yielding`).
static LOCKS: [YieldingMutex<()>; SLOTS] = [const { YieldingMutex::new(()) }; SLOTS];

/// For the files served from userspace, whose write waits for the server
/// with no lock held: the turn taken, asleep, with the write's own (see
/// `File::served_write_turn`).
static GATES: [TurnGate; SLOTS] = [const { TurnGate::new() }; SLOTS];

/// The slot of the file `md` describes, `None` when it is not a regular file
/// (a terminal, a pipe or `/dev/null` opened `O_APPEND` has no size to race
/// for).
fn slot(md: &Metadata) -> Option<usize> {
    if md.type_ != FileType::File {
        return None;
    }
    let key = (md.dev as u64)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(md.inode as u64)
        .wrapping_mul(0xBF58_476D_1CE4_E5B9);
    Some((key >> 32) as usize % SLOTS)
}

/// The lock the appending writes to a file take, if any: made of what does
/// not change while the file lives (its type, device and number), so an open
/// file asks for it once.
#[derive(Clone, Copy)]
pub(super) struct Place(Option<usize>);

/// Run `write` with the attributes of `inode` as they are when no other
/// appending write to it is under way, and none starts until `write`
/// returns. `place` keeps the file's [`Place`] from one write to the next.
pub(super) fn locked<T>(
    inode: &dyn INode,
    place: &mut Option<Place>,
    write: impl FnOnce(Option<Metadata>) -> T,
) -> T {
    let known = match *place {
        Some(known) => known,
        None => {
            let Ok(md) = inode.metadata() else {
                return write(None);
            };
            let asked = Place(slot(&md));
            *place = Some(asked);
            if asked.0.is_none() {
                return write(Some(md));
            }
            asked
        }
    };
    let _held = known.0.map(|slot| LOCKS[slot].lock());
    // Under the lock: an appender before this one may have grown it.
    write(inode.metadata().ok())
}

/// The turn an appending write to `inode`, served from userspace, waits for:
/// held for the whole `write(2)`, which reads the size and writes there.
pub(super) async fn turn(inode: &dyn INode) -> Option<TurnGuard<'static>> {
    let slot = slot(&inode.metadata().ok()?)?;
    Some(GATES[slot].turn().await)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use crate::fs::{File, FileLike, OpenFlags};
    use alloc::string::String;
    use alloc::sync::Arc;
    use alloc::vec::Vec;
    use rcore_fs::vfs::{FileSystem, FileType, FsError, INode, Metadata, PollStatus};
    use rcore_fs_ramfs::RamFS;

    /// A ramfs file whose writes take a while: what a disk's do.
    struct Slow(Arc<dyn INode>);

    impl INode for Slow {
        fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, FsError> {
            self.0.read_at(offset, buf)
        }
        fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, FsError> {
            std::thread::sleep(std::time::Duration::from_micros(200));
            self.0.write_at(offset, buf)
        }
        fn poll(&self) -> Result<PollStatus, FsError> {
            self.0.poll()
        }
        fn metadata(&self) -> Result<Metadata, FsError> {
            self.0.metadata()
        }
        fn as_any_ref(&self) -> &dyn core::any::Any {
            self
        }
    }

    /// A ramfs file that counts how often its attributes are asked for.
    struct Asked(Arc<dyn INode>, std::sync::atomic::AtomicUsize);

    impl INode for Asked {
        fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, FsError> {
            self.0.read_at(offset, buf)
        }
        fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, FsError> {
            self.0.write_at(offset, buf)
        }
        fn poll(&self) -> Result<PollStatus, FsError> {
            self.0.poll()
        }
        fn metadata(&self) -> Result<Metadata, FsError> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.0.metadata()
        }
        fn as_any_ref(&self) -> &dyn core::any::Any {
            self
        }
    }

    /// A log is appended to a line at a time, and each line asked the
    /// filesystem for the file's attributes six times over: what an append
    /// needs of them is one answer, taken under the append lock.
    #[test]
    fn an_append_asks_for_the_attributes_once() {
        let ramfs = RamFS::new();
        let log = Arc::new(Asked(
            ramfs
                .root_inode()
                .create("log", FileType::File, 0o644)
                .unwrap(),
            Default::default(),
        ));
        let file = File::new(
            log.clone(),
            OpenFlags::WRONLY | OpenFlags::APPEND,
            String::from("/log"),
        );
        assert_eq!(file.write(b"first "), Ok(6));
        let asked = || log.1.load(std::sync::atomic::Ordering::Relaxed);
        let before = asked();
        assert_eq!(file.write(b"second"), Ok(6));
        assert_eq!(asked() - before, 1, "questions in one append");
        assert_eq!(file.write_at(0, b" third"), Ok(6), "pwrite appends too");
        let mut all = [0u8; 32];
        let n = log.0.read_at(0, &mut all).unwrap();
        assert_eq!(&all[..n], b"first second third");
    }

    /// Two processes, each with the log open `O_APPEND` on its own: every
    /// record lands whole, after the others, and none over another.
    #[test]
    fn two_open_files_appending_to_one_log_lose_nothing() {
        let ramfs = RamFS::new();
        let log: Arc<dyn INode> = Arc::new(Slow(
            ramfs
                .root_inode()
                .create("log", FileType::File, 0o644)
                .unwrap(),
        ));
        let writers: Vec<_> = [b'a', b'b']
            .iter()
            .map(|&byte| {
                let file = File::new(
                    log.clone(),
                    OpenFlags::WRONLY | OpenFlags::APPEND,
                    String::from("/log"),
                );
                std::thread::spawn(move || {
                    for _ in 0..100 {
                        assert_eq!(FileLike::write(&*file, &[byte; 7]), Ok(7));
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let mut bytes = alloc::vec![0u8; 2 * 100 * 7 + 1];
        let n = log.read_at(0, &mut bytes).unwrap();
        assert_eq!(n, 2 * 100 * 7);
        assert_eq!(bytes[..n].iter().filter(|b| **b == b'a').count(), 700);
        for record in bytes[..n].chunks(7) {
            assert!(record.iter().all(|b| *b == record[0]));
        }
    }

    /// `pwrite` on an `O_APPEND` file appends, as Linux does whatever the
    /// offset (xfstests generic/130), and leaves the file offset alone.
    #[test]
    fn a_pwrite_on_an_append_file_goes_at_the_end() {
        let ramfs = RamFS::new();
        let inode = ramfs
            .root_inode()
            .create("f", FileType::File, 0o644)
            .unwrap();
        inode.write_at(0, b"append to me\n").unwrap();
        let file = File::new(
            inode.clone(),
            OpenFlags::RDWR | OpenFlags::APPEND,
            String::from("/f"),
        );
        assert_eq!(FileLike::write_at(&*file, 0, b"aaaaaaaaaa"), Ok(10));
        let mut bytes = [0u8; 32];
        let n = inode.read_at(0, &mut bytes).unwrap();
        assert_eq!(&bytes[..n], b"append to me\naaaaaaaaaa");
        assert_eq!(
            file.seek(crate::fs::SeekFrom::Current(0)),
            Ok(0),
            "pwrite moved the offset"
        );
    }
}
