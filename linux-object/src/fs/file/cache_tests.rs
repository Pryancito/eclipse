//! The page cache of a file: which files get one, what names it, how it
//! grows and what a truncate leaves in it.
//!
//! The cache IS the file's bytes for every `MAP_SHARED` mapper (there is no
//! writeback on `msync`), so each of these decisions is one a reader can see.
//! A key that names a file by the wrong number hands one file's pages to
//! another; a truncate that leaves the tail of the last page as it was hands
//! a reader bytes the file no longer has, which is exactly the hole `ftruncate`
//! is supposed to punch.

use super::*;
use rcore_fs::vfs::FileSystem;
use rcore_fs_ramfs::RamFS;

/// A regular file of `len` bytes, with its filesystem (an inode holds that
/// by a `Weak`).
fn a_file(len: usize) -> (Arc<dyn FileSystem>, Arc<dyn INode>) {
    let fs = RamFS::new();
    let root = fs.root_inode();
    let inode = root.create("f", FileType::File, 0o644).unwrap();
    if len > 0 {
        inode.write_at(0, &alloc::vec![0u8; len]).unwrap();
    }
    (fs, inode)
}

/// A cache of `pages` pages with no source behind it, filled with `0xff` so
/// that anything the truncate fails to clear is visible.
fn a_cache(pages_count: usize) -> Arc<VmObject> {
    let vmo = VmObject::new_paged(pages_count);
    let ones = alloc::vec![0xffu8; pages_count * PAGE_SIZE];
    vmo.write(0, &ones).unwrap();
    vmo
}

/// A truncate has to zero the TAIL of the last page it keeps. Those bytes
/// are past the end of the file now, and the next write that grows the file
/// again -- or a mapping of the last page, which userspace may read to the
/// page boundary -- would otherwise read what used to be there.
#[test]
fn a_truncate_zeroes_the_tail_of_the_last_page_it_keeps() {
    let vmo = a_cache(2);
    truncate_cache_vmo(&vmo, PAGE_SIZE + 10);
    let mut buf = [0u8; 32];
    vmo.read(PAGE_SIZE + 4, &mut buf).unwrap();
    assert_eq!(&buf[..6], &[0xff; 6], "the bytes the file still has");
    assert_eq!(
        &buf[6..],
        &[0u8; 26],
        "and nothing past its new end survives"
    );
}

/// A truncate to a page boundary has no tail to zero, and must not write
/// one: with the page count rounded DOWN instead of up, a truncate to
/// exactly one page would decommit the page the file still has.
#[test]
fn a_truncate_to_a_page_boundary_keeps_the_pages_the_file_still_has() {
    let vmo = a_cache(3);
    truncate_cache_vmo(&vmo, PAGE_SIZE);
    let mut buf = [0u8; 8];
    vmo.read(PAGE_SIZE - 8, &mut buf).unwrap();
    assert_eq!(&buf, &[0xff; 8], "the last byte of the file is still there");
    assert!(
        vmo.committed_paddr(1).is_none(),
        "and the pages past it are gone"
    );
}

/// Growing the cache answers whether it reached the length asked for, and
/// `false` means the caller reads the file without a cache rather than
/// through one too short: a cache that says `true` while short is a
/// `vmo.read` past its end, which the read reports as EIO.
#[test]
fn growing_the_cache_answers_whether_it_got_there() {
    let fixed = VmObject::new_paged(1);
    assert!(grow_cache_vmo(&fixed, PAGE_SIZE), "already long enough");
    assert!(
        !grow_cache_vmo(&fixed, 4 * PAGE_SIZE),
        "a cache that cannot be resized did not get there, and says so"
    );

    let growable = VmObject::new_paged_with_resizable(true, 1);
    assert!(
        grow_cache_vmo(&growable, 4 * PAGE_SIZE),
        "and this one does"
    );
    assert!(growable.len() >= 4 * PAGE_SIZE);
    assert!(
        grow_cache_vmo(&growable, 2 * PAGE_SIZE),
        "a shorter target is already met"
    );
    assert!(
        growable.len() >= 4 * PAGE_SIZE,
        "and nothing shrinks the cache on the way"
    );
}

/// The cache of a file is named by its filesystem and its inode number, so
/// every opener of the same file finds the same pages -- the wl_shm
/// contract. Two files of one filesystem are two caches; the same file
/// looked up twice is one.
#[test]
fn a_cache_is_named_by_its_filesystem_and_inode_number() {
    let fs = RamFS::new();
    let root = fs.root_inode();
    let one = root.create("one", FileType::File, 0o644).unwrap();
    let two = root.create("two", FileType::File, 0o644).unwrap();
    assert_ne!(cache_key(&one), cache_key(&two), "two files, two caches");
    let one_again = root.find("one").unwrap();
    assert_eq!(
        cache_key(&one),
        cache_key(&one_again),
        "the same file, however it was opened, is one cache"
    );
    assert_eq!(cache_key(&one).1, one.metadata().unwrap().inode);
}

/// Anything that is not a regular file is keyed by the address of the inode
/// object itself, and the second half of such a key is `usize::MAX` -- a
/// value no inode number takes, so a pointer key can never collide with the
/// `(fs, ino)` key of a file that happens to live at that address.
#[test]
fn what_is_not_a_regular_file_is_keyed_by_its_own_address() {
    let fs = RamFS::new();
    let root = fs.root_inode();
    let key = cache_key(&root);
    assert_eq!(
        key.1,
        usize::MAX,
        "a directory is keyed by pointer, not by number"
    );
    assert_eq!(key.0, Arc::as_ptr(&root) as *const () as usize);
}

/// `/proc` and `/sys` write their files out when they are read, so their
/// contents are made at read time and a page cache of them would serve the
/// bytes of a past read. Nothing else is made that way -- a file on a real
/// filesystem is cached.
#[test]
fn only_the_files_written_out_when_read_are_the_made_ones() {
    let (_fs, file) = a_file(16);
    assert!(
        !made_when_read(&file),
        "a file on a disk filesystem is read, not made"
    );
    let fs = RamFS::new();
    let dir = fs.root_inode();
    assert!(!made_when_read(&dir), "and a directory is not made either");
}

/// A filler reads only as far as the window it was made for and only what
/// the file has: the page fault that asks for 16 pages at the end of a
/// 100-byte file must not be told the file has 16 pages of bytes.
#[test]
fn a_filler_offers_what_the_file_has_inside_its_own_window() {
    use zircon_object::vm::FrameFiller;
    let (_fs, inode) = a_file(10 * PAGE_SIZE);

    let whole = FileFrameFiller::new(inode.clone(), 0, 2 * PAGE_SIZE);
    assert_eq!(
        whole.source_len(),
        2 * PAGE_SIZE,
        "the window bounds it, not the file's size"
    );

    let past_the_end = FileFrameFiller::new(inode.clone(), 12 * PAGE_SIZE, PAGE_SIZE);
    assert_eq!(
        past_the_end.source_len(),
        0,
        "a window past the end of the file holds nothing"
    );

    let tail = FileFrameFiller::new(inode, 10 * PAGE_SIZE - 10, PAGE_SIZE);
    assert_eq!(
        tail.source_len(),
        10,
        "and the last window is the remainder"
    );

    // Asked past what it has, it fills nothing and leaves the buffer alone.
    let mut buf = [0x5au8; 8];
    tail.fill_range(10, &mut buf);
    assert_eq!(&buf, &[0x5a; 8], "nothing was read past the end");
}

/// An inode number of zero is "this filesystem does not number its files",
/// and such a file cannot be keyed by its number: every one of them would
/// land on the same key and so on the same cache, which is one file's pages
/// read as another's. They are keyed by the address of the inode instead.
#[test]
fn a_file_with_no_inode_number_is_not_keyed_by_that_number() {
    use core::any::Any;
    use rcore_fs::vfs::{FsError, Metadata, PollStatus};

    struct Unnumbered(Arc<dyn INode>);
    impl INode for Unnumbered {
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
            let mut md = self.0.metadata()?;
            md.inode = 0;
            Ok(md)
        }
        fn fs(&self) -> Arc<dyn FileSystem> {
            self.0.fs()
        }
        fn as_any_ref(&self) -> &dyn Any {
            self
        }
    }

    let fs = RamFS::new();
    let root = fs.root_inode();
    let one: Arc<dyn INode> =
        Arc::new(Unnumbered(root.create("a", FileType::File, 0o644).unwrap()));
    let two: Arc<dyn INode> =
        Arc::new(Unnumbered(root.create("b", FileType::File, 0o644).unwrap()));
    assert_eq!(one.metadata().unwrap().inode, 0);
    assert_ne!(
        cache_key(&one),
        cache_key(&two),
        "two unnumbered files are not one cache"
    );
    assert_eq!(cache_key(&one).1, usize::MAX, "they are keyed by pointer");
}

/// A truncate changes the file's bytes, so an executable image cached from
/// the old ones is not this file any more. The `execve` cache is keyed by
/// `(dev, ino, size, mtime)`, and a cut that put the size back where it was
/// -- a build that rewrites a binary in place, `install -s`, a log rotated
/// by truncation -- left all four as they were, so the next `execve` ran
/// the bytes the file used to hold.
#[test]
fn a_truncate_forgets_the_executable_image_cached_from_the_old_bytes() {
    let (_fs, inode) = a_file(4 * PAGE_SIZE);
    let md = inode.metadata().unwrap();
    let key = (md.dev, md.inode, 4 * PAGE_SIZE, md.mtime.sec, md.mtime.nsec);
    {
        let mut cache = crate::fs::ELF_VMO_CACHE.lock();
        cache.fifo.push(key);
        cache.map.insert(key, VmObject::new_paged(4));
        cache.bytes += key.2;
    }
    assert!(
        crate::fs::ELF_VMO_CACHE.lock().get(&key).is_some(),
        "the image is cached"
    );

    cache_truncate(&inode, PAGE_SIZE);

    assert!(
        crate::fs::ELF_VMO_CACHE.lock().get(&key).is_none(),
        "and a truncate of the file throws it away"
    );
}

/// A file made longer by a write or a resize has a cache as long: what
/// `mremap` grows a `MAP_SHARED` mapping over is the file's, not an
/// anonymous tail whose stores never reach it (LTP `mremap01`: the last
/// byte of the grown part read back as 0 after `msync`).
#[test]
fn a_file_made_longer_has_a_cache_as_long() {
    let (_fs, inode) = a_file(PAGE_SIZE);
    let vmo = inode_cache_vmo(&inode, "/f", PAGE_SIZE, 0, PAGE_SIZE, Share::Writable).unwrap();
    assert_eq!(vmo.len(), PAGE_SIZE);
    inode.write_at(2 * PAGE_SIZE - 1, &[0xff]).unwrap();
    cache_overlay_write(&inode, 2 * PAGE_SIZE - 1, &[0xff]);
    assert!(vmo.len() >= 2 * PAGE_SIZE, "a write past the end");
    let mut last = [0u8; 1];
    vmo.read(2 * PAGE_SIZE - 1, &mut last).unwrap();
    assert_eq!(last, [0xff], "and the cache holds the file's byte there");
    writeback::resize_cached(&inode, 5 * PAGE_SIZE - 10).unwrap();
    assert!(vmo.len() >= 5 * PAGE_SIZE, "a resize up");
    cache_forget(&inode);
}
