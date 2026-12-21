//! What an open file refuses: the access mode, the seals, the things that
//! cannot be seeked, and the errno each refusal carries.
//!
//! Every `write(2)`, `pwrite(2)` and `writev(2)` of a [`File`] comes down to
//! one `write_to_inode`, and every `ftruncate(2)` to one `set_len`. Both ask
//! whether the descriptor was opened for writing, and the suite never asked
//! either: a kernel that wrote through a read-only descriptor -- and told a
//! caller that did it `EPERM`, which is "you may not", rather than `EBADF`,
//! which is "that is not a writable fd" -- passed it whole. The same for the
//! memfd seals, which are the only thing between a Wayland client and the
//! keymap another client is reading.

use super::REGISTRY_TEST_LOCK;
use super::*;
use async_std::task::block_on;
use rcore_fs::vfs::FileSystem;
use rcore_fs_ramfs::RamFS;

/// A file of `len` zero bytes, opened with `flags`.
///
/// The filesystem comes back with it: an inode holds its `FileSystem` by a
/// `Weak`, and `INode::fs()` unwraps that -- so a helper that let the ramfs
/// drop handed back a file that panicked the moment anything asked which
/// filesystem it was on (`cache_key`, among others).
fn file_with(flags: OpenFlags, len: usize) -> (Arc<dyn FileSystem>, Arc<File>) {
    let fs = RamFS::new();
    let root = fs.root_inode();
    let inode = root.create("f", FileType::File, 0o644).unwrap();
    if len > 0 {
        inode.write_at(0, &alloc::vec![0u8; len]).unwrap();
    }
    (fs, File::new(inode, flags, String::from("/f")))
}

/// A read-only descriptor is not a writable one, and `EBADF` is how Linux
/// says so -- not `EPERM`, which userspace reads as a permission problem and
/// reports as such. Nothing is written either way.
#[test]
fn a_write_through_a_read_only_descriptor_is_ebadf() {
    let _registry = REGISTRY_TEST_LOCK.lock();
    let (_fs_ro, ro) = file_with(OpenFlags::RDONLY, 4);
    assert_eq!(ro.write(b"x"), Err(LxError::EBADF));
    assert_eq!(ro.write_at(0, b"x"), Err(LxError::EBADF));
    let mut buf = [0xffu8; 4];
    assert_eq!(block_on(FileLike::read_at(&*ro, 0, &mut buf)), Ok(4));
    assert_eq!(buf, [0, 0, 0, 0], "and nothing reached the file");

    // Write-only and read-write may both write.
    let (_fs_wo, wo) = file_with(OpenFlags::WRONLY, 0);
    assert_eq!(wo.write(b"x"), Ok(1));
    let (_fs_rw, rw) = file_with(OpenFlags::RDWR, 0);
    assert_eq!(rw.write(b"x"), Ok(1));
}

/// `ftruncate` asks the same question, and answers it the same way.
#[test]
fn a_resize_through_a_read_only_descriptor_is_ebadf() {
    let _registry = REGISTRY_TEST_LOCK.lock();
    let (_fs_ro, ro) = file_with(OpenFlags::RDONLY, 8);
    assert_eq!(ro.set_len(0), Err(LxError::EBADF));
    assert_eq!(
        ro.metadata().unwrap().size,
        8,
        "and the file keeps its size"
    );
    let (_fs_rw, rw) = file_with(OpenFlags::RDWR, 8);
    assert_eq!(rw.set_len(2), Ok(()));
    assert_eq!(rw.metadata().unwrap().size, 2);
}

/// `O_PATH` is a place in the tree, not an open file: it is neither
/// readable nor writable, whatever the access mode says. `O_RDONLY` is 0,
/// so without the question asked first an `O_PATH` open reads as readable.
#[test]
fn an_o_path_descriptor_is_neither_readable_nor_writable() {
    let _registry = REGISTRY_TEST_LOCK.lock();
    let path = OpenFlags::PATH;
    assert!(!path.readable(), "O_PATH|O_RDONLY must not read");
    assert!(!path.writable());
    assert!(!(OpenFlags::PATH | OpenFlags::RDWR).readable());
    assert!(!(OpenFlags::PATH | OpenFlags::RDWR).writable());
    let (_fs_f, f) = file_with(OpenFlags::PATH, 4);
    assert_eq!(f.write(b"x"), Err(LxError::EBADF));
}

/// `F_GETFL` reports the status flags, and `O_CLOEXEC` is not one of them:
/// it seeds the descriptor's own bit (`F_SETFD`) and `build_open_flags`
/// strips it before the flags word is stored. A `F_GETFL == O_RDONLY` test
/// on an `O_CLOEXEC` open is what every library does after `open`.
#[test]
fn the_reported_flags_leave_out_the_ones_that_only_mattered_while_opening() {
    let _registry = REGISTRY_TEST_LOCK.lock();
    let opened = OpenFlags::RDONLY
        | OpenFlags::CLOEXEC
        | OpenFlags::CREATE
        | OpenFlags::EXCLUSIVE
        | OpenFlags::TRUNCATE
        | OpenFlags::NOCTTY
        | OpenFlags::NON_BLOCK;
    assert_eq!(
        opened.status(),
        OpenFlags::RDONLY | OpenFlags::NON_BLOCK,
        "only the status flags survive"
    );
    assert!(!opened.status().close_on_exec());
}

/// An `O_APPEND` write goes to the end whatever the position says, and
/// leaves the position AT the new end: `offset + len`, not `len`. With the
/// length alone, two appends to a file that already had bytes leave the
/// position short, and the next `lseek(SEEK_CUR)` -- which is how a shell
/// reports `>>` progress -- names a byte in the middle.
#[test]
fn an_append_leaves_the_position_at_the_new_end() {
    let _registry = REGISTRY_TEST_LOCK.lock();
    let (_fs_f, f) = file_with(OpenFlags::WRONLY | OpenFlags::APPEND, 4);
    assert_eq!(f.write(b"ab"), Ok(2));
    assert_eq!(
        f.seek(SeekFrom::Current(0)),
        Ok(6),
        "four bytes were already there"
    );
    assert_eq!(f.write(b"cd"), Ok(2));
    assert_eq!(f.seek(SeekFrom::Current(0)), Ok(8));
    assert_eq!(f.metadata().unwrap().size, 8);
}

/// `FIONREAD` of a regular file is `i_size - f_pos` as Linux computes it,
/// which goes NEGATIVE once the position is past the end (a position a
/// plain `lseek` may set). Saturating at zero, or answering the size,
/// reports bytes that are not there.
#[test]
fn the_bytes_left_go_negative_past_the_end_of_the_file() {
    let _registry = REGISTRY_TEST_LOCK.lock();
    let (_fs_f, f) = file_with(OpenFlags::RDWR, 10);
    assert_eq!(f.regular_bytes_left(), Some(10));
    f.seek(SeekFrom::Start(4)).unwrap();
    assert_eq!(f.regular_bytes_left(), Some(6));
    f.seek(SeekFrom::Start(25)).unwrap();
    assert_eq!(
        f.regular_bytes_left(),
        Some(-15),
        "Linux reports the difference, sign and all"
    );
}

/// `FIOQSIZE` is the space the file OCCUPIES (`i_blocks * 512`), not its
/// size: a sparse file occupies less than its size and a ten-byte file on a
/// block filesystem occupies a whole block. And it answers for the three
/// types `do_vfs_ioctl` answers for, a symlink among them.
#[test]
fn the_occupied_size_counts_blocks_and_not_bytes() {
    let _registry = REGISTRY_TEST_LOCK.lock();
    let (_fs_f, f) = file_with(OpenFlags::RDWR, 10);
    let md = f.metadata().unwrap();
    assert_eq!(
        f.quantity_size(),
        Some(md.blocks as i64 * 512),
        "blocks, in the 512-byte units st_blocks uses"
    );

    let fs = RamFS::new();
    let root = fs.root_inode();
    let link = root.create("l", FileType::SymLink, 0o777).unwrap();
    let link = File::new(link, OpenFlags::RDONLY, String::from("/l"));
    assert!(
        link.quantity_size().is_some(),
        "a symlink is one of the three types that answer"
    );
    let dir = File::new(root, OpenFlags::RDONLY, String::from("/"));
    assert!(dir.quantity_size().is_some(), "and so is a directory");
}

/// A seek from the end that would overflow is `EINVAL`, not a wrap: the
/// wrapped result lands near 2^64 and the next read is aimed at an offset
/// the filesystem was never asked about.
#[test]
fn a_seek_from_the_end_that_overflows_is_refused() {
    let _registry = REGISTRY_TEST_LOCK.lock();
    let (_fs_f, f) = file_with(OpenFlags::RDWR, 10);
    assert_eq!(f.seek(SeekFrom::End(i64::MAX)), Err(LxError::EINVAL));
    assert_eq!(
        f.seek(SeekFrom::Current(0)),
        Ok(0),
        "and the position did not move"
    );
    assert_eq!(f.seek(SeekFrom::End(-2)), Ok(8));
}

/// A FIFO node is not seekable either, and it is a node on a filesystem --
/// not the `Pipe` object a `pipe2` gives, which is what the pipe half of
/// the question recognises.
#[test]
fn a_fifo_node_is_not_seekable() {
    let _registry = REGISTRY_TEST_LOCK.lock();
    let fs = RamFS::new();
    let root = fs.root_inode();
    let fifo = root.create("p", FileType::NamedPipe, 0o644).unwrap();
    let f = File::new(fifo, OpenFlags::RDWR, String::from("/p"));
    assert_eq!(f.seek(SeekFrom::Start(0)), Err(LxError::ESPIPE));
    assert_eq!(f.seek(SeekFrom::Current(0)), Err(LxError::ESPIPE));
}

/// The seals of a memfd are enforced at this one chokepoint, and each of
/// them says something different. A write to a `F_SEAL_WRITE` file is
/// `EPERM`; a write PAST THE END of a `F_SEAL_GROW` file is `EPERM` too,
/// while a write inside it still goes through. This is what a Wayland
/// compositor relies on when it reads a client's keymap: the client seals
/// the memfd, and the compositor maps it knowing the bytes cannot change
/// or the file shrink under its mapping.
mod seals {
    use super::*;
    use crate::fs::memfd::{
        memfd_add_seals, new_memfd, F_SEAL_GROW, F_SEAL_WRITE, MFD_ALLOW_SEALING,
    };

    fn sealed_memfd(bytes: &[u8], seals: u32) -> Arc<File> {
        let file = new_memfd("keymap", MFD_ALLOW_SEALING).unwrap();
        if !bytes.is_empty() {
            // Through the inode: a write of the `File` mirrors into the page
            // cache, and a memfd with a writable mapping refuses
            // `F_SEAL_WRITE` with EBUSY (`mapping_deny_writable`).
            file.inode().write_at(0, bytes).unwrap();
        }
        memfd_add_seals(&file.inode(), seals).unwrap();
        file
    }

    #[test]
    fn a_file_sealed_against_writing_refuses_every_write() {
        let file = sealed_memfd(b"xkb_keymap", F_SEAL_WRITE);
        assert_eq!(file.write(b"!"), Err(LxError::EPERM));
        assert_eq!(file.write_at(0, b"!"), Err(LxError::EPERM));
        let mut buf = [0u8; 10];
        assert_eq!(block_on(FileLike::read_at(&*file, 0, &mut buf)), Ok(10));
        assert_eq!(&buf, b"xkb_keymap", "the bytes are the sealed ones");
    }

    #[test]
    fn a_file_sealed_against_growing_refuses_only_the_writes_past_its_end() {
        let file = sealed_memfd(b"abcd", F_SEAL_GROW);
        assert_eq!(
            file.write_at(2, b"XY"),
            Ok(2),
            "inside the file is still writable"
        );
        assert_eq!(
            file.write_at(3, b"XY"),
            Err(LxError::EPERM),
            "one byte past the end is growth"
        );
        assert_eq!(file.metadata().unwrap().size, 4);
    }

    /// A write of nothing grows nothing, so the grow seal has no say in it:
    /// `write(fd, buf, 0)` on a sealed file is `Ok(0)`, as it is on any
    /// other. Asking the seal first makes a zero-length write at the end
    /// `EPERM`, which is an error for a call that does nothing.
    #[test]
    fn a_write_of_nothing_is_not_growth() {
        let file = sealed_memfd(b"abcd", F_SEAL_GROW);
        assert_eq!(file.write_at(4, b""), Ok(0));
        assert_eq!(file.write_at(40, b""), Ok(0));
    }
}

/// A terminal is not seekable either: `tty_fops` has `.llseek = no_llseek`,
/// so Linux answers `ESPIPE`. bash and coreutils ask `lseek(0, 0, SEEK_CUR)`
/// to learn whether stdin can be re-read from an offset, and a terminal that
/// answers `0` has told them it can.
#[test]
fn a_terminal_is_not_seekable() {
    let _registry = REGISTRY_TEST_LOCK.lock();
    let tty = File::new(
        crate::fs::stdio::STDIN.clone(),
        OpenFlags::RDONLY,
        String::from("/dev/tty"),
    );
    assert_eq!(tty.seek(SeekFrom::Current(0)), Err(LxError::ESPIPE));
    assert_eq!(tty.seek(SeekFrom::Start(0)), Err(LxError::ESPIPE));
    assert_eq!(tty.seek(SeekFrom::End(0)), Err(LxError::ESPIPE));
}

/// `FIOQSIZE` counts the 512-byte blocks the file occupies, and a ramfs
/// reports none of them, so the unit needs a file that does: this is an
/// inode that answers like one on a block filesystem.
mod occupied {
    use super::*;
    use core::any::Any;
    use rcore_fs::vfs::{FsError, Metadata, PollStatus};

    /// An inode with `blocks` 512-byte blocks allocated to it.
    struct WithBlocks {
        inner: Arc<dyn INode>,
        blocks: usize,
    }

    impl INode for WithBlocks {
        fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, FsError> {
            self.inner.read_at(offset, buf)
        }
        fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, FsError> {
            self.inner.write_at(offset, buf)
        }
        fn poll(&self) -> Result<PollStatus, FsError> {
            self.inner.poll()
        }
        fn metadata(&self) -> Result<Metadata, FsError> {
            let mut md = self.inner.metadata()?;
            md.blocks = self.blocks;
            Ok(md)
        }
        fn fs(&self) -> Arc<dyn rcore_fs::vfs::FileSystem> {
            self.inner.fs()
        }
        fn as_any_ref(&self) -> &dyn Any {
            self
        }
    }

    /// Eight blocks of a ten-byte file: Linux answers 4096 there, not 10.
    /// The size is the wrong answer in both directions -- a sparse file
    /// occupies less than its size, a small one on a block filesystem more.
    #[test]
    fn the_answer_is_the_blocks_and_not_the_size() {
        let fs = RamFS::new();
        let root = fs.root_inode();
        let plain = root.create("f", FileType::File, 0o644).unwrap();
        plain.write_at(0, b"0123456789").unwrap();
        let inode: Arc<dyn INode> = Arc::new(WithBlocks {
            inner: plain,
            blocks: 8,
        });
        let file = File::new(inode, OpenFlags::RDWR, String::from("/f"));
        assert_eq!(file.metadata().unwrap().size, 10);
        assert_eq!(
            file.quantity_size(),
            Some(4096),
            "eight 512-byte blocks, whatever the size says"
        );
    }
}
