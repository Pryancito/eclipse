//! The tests of `fs/mod.rs` itself: path splitting, what may be polled,
//! and reading a file as a VMO.
//!
//! They came out of a `#[cfg(test)] mod tests { ... }` in `fs/mod.rs`, with
//! not a line of production touched: that file reached the 4000-line ceiling
//! of `xtask tamano`.

use super::split_path;

/// `file_can_poll`: a regular file or a directory has no poll operation
/// unless it is a procfs or sysfs node; anything else polls.
#[test]
fn only_plain_files_and_directories_outside_proc_and_sys_cannot_be_epolled() {
    use super::{File, FileLike, OpenFlags};
    use alloc::string::String;
    use alloc::sync::Arc;
    use rcore_fs::vfs::{FileType, FsError, INode, Metadata, PollStatus, Timespec};

    struct Typed(FileType);
    impl INode for Typed {
        fn read_at(&self, _: usize, _: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
            Err(FsError::NotSupported)
        }
        fn write_at(&self, _: usize, buf: &[u8]) -> rcore_fs::vfs::Result<usize> {
            Ok(buf.len())
        }
        fn poll(&self) -> rcore_fs::vfs::Result<PollStatus> {
            Err(FsError::NotSupported)
        }
        fn metadata(&self) -> rcore_fs::vfs::Result<Metadata> {
            Ok(Metadata {
                dev: 1,
                inode: 9,
                size: 0,
                blk_size: 4096,
                blocks: 0,
                atime: Timespec { sec: 0, nsec: 0 },
                mtime: Timespec { sec: 0, nsec: 0 },
                ctime: Timespec { sec: 0, nsec: 0 },
                type_: self.0,
                mode: 0o644,
                nlinks: 1,
                uid: 0,
                gid: 0,
                rdev: 0,
            })
        }
        fn as_any_ref(&self) -> &dyn core::any::Any {
            self
        }
    }
    let open = |type_: FileType, path: &str| {
        File::new(
            Arc::new(Typed(type_)),
            OpenFlags::RDONLY,
            String::from(path),
        )
    };
    assert!(!open(FileType::File, "/var/log/messages").can_epoll());
    assert!(!open(FileType::Dir, "/etc").can_epoll());
    assert!(open(FileType::NamedPipe, "/run/ctl.fifo").can_epoll());
    assert!(open(FileType::CharDevice, "/dev/input/event0").can_epoll());
    assert!(open(FileType::Socket, "/run/x.sock").can_epoll());
    assert!(open(FileType::File, "/proc/self/mounts").can_epoll());
    assert!(open(FileType::File, "/sys/class/drm/card0/status").can_epoll());
    assert!(open(FileType::Dir, "/sys/class/drm").can_epoll());
}

/// Only terminals are terminals: the poll/select slow tick keys on this,
/// and a device node (ALSA pcm/timer, DRM, input) classified as one put
/// PulseAudio's sink thread on a 100 ms re-scan.
#[test]
fn only_terminal_inodes_are_terminals() {
    use super::{File, FileLike, OpenFlags};
    use alloc::string::String;
    use alloc::sync::Arc;
    use rcore_fs::vfs::{FileType, FsError, INode, Metadata, PollStatus, Timespec};

    struct Plain;
    impl INode for Plain {
        fn read_at(&self, _: usize, _: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
            Err(FsError::NotSupported)
        }
        fn write_at(&self, _: usize, buf: &[u8]) -> rcore_fs::vfs::Result<usize> {
            Ok(buf.len())
        }
        fn poll(&self) -> rcore_fs::vfs::Result<PollStatus> {
            Err(FsError::NotSupported)
        }
        fn metadata(&self) -> rcore_fs::vfs::Result<Metadata> {
            Ok(Metadata {
                dev: 1,
                inode: 7,
                size: 0,
                blk_size: 4096,
                blocks: 0,
                atime: Timespec { sec: 0, nsec: 0 },
                mtime: Timespec { sec: 0, nsec: 0 },
                ctime: Timespec { sec: 0, nsec: 0 },
                type_: FileType::CharDevice,
                mode: 0o666,
                nlinks: 1,
                uid: 0,
                gid: 0,
                rdev: 0,
            })
        }
        fn as_any_ref(&self) -> &dyn core::any::Any {
            self
        }
    }

    let dev = File::new(
        Arc::new(Plain),
        OpenFlags::RDWR,
        String::from("/dev/snd/timer"),
    );
    assert!(dev.is_char_device());
    assert!(dev.can_epoll(), "a device node polls");
    assert!(
        !dev.is_terminal(),
        "a char device is not a terminal by itself"
    );
    let ptmx = File::new(
        Arc::new(super::pty::PtmxINode),
        OpenFlags::RDWR,
        String::from("/dev/ptmx"),
    );
    assert!(!ptmx.is_terminal(), "the cloning node is not a pty end");
    let tty = File::new(
        super::stdio::STDOUT.clone(),
        OpenFlags::WRONLY,
        String::from("/dev/tty1"),
    );
    assert!(tty.is_terminal());
    let vt = File::new(
        super::stdio::current_vt_tty(),
        OpenFlags::RDWR,
        String::from("/dev/console"),
    );
    assert!(vt.is_terminal());
}

/// `write(2)` to a terminal took the kernel down: the page-cache lookup
/// keyed the inode by `fs()`, whose default was `unimplemented!()`; then
/// `write(2)` to `/dev/null` did the same, because `rcore-fs-devfs`
/// overrides `fs()` with its own `unimplemented!()`. Inodes that are not
/// regular files must be looked up -- and never found -- without `fs()`
/// being called at all.
#[test]
fn cache_lookups_survive_an_inode_without_a_filesystem() {
    use alloc::sync::Arc;
    use rcore_fs::vfs::{FileSystem, FileType, FsError, INode, Metadata, PollStatus, Timespec};

    struct Tty;
    impl INode for Tty {
        fn fs(&self) -> Arc<dyn FileSystem> {
            unimplemented!("a device node's fs() must never be asked")
        }
        fn read_at(&self, _: usize, _: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
            Err(FsError::NotSupported)
        }
        fn write_at(&self, _: usize, buf: &[u8]) -> rcore_fs::vfs::Result<usize> {
            Ok(buf.len())
        }
        fn poll(&self) -> rcore_fs::vfs::Result<PollStatus> {
            Err(FsError::NotSupported)
        }
        fn metadata(&self) -> rcore_fs::vfs::Result<Metadata> {
            Ok(Metadata {
                dev: 1,
                inode: 5,
                size: 0,
                blk_size: 4096,
                blocks: 0,
                atime: Timespec { sec: 0, nsec: 0 },
                mtime: Timespec { sec: 0, nsec: 0 },
                ctime: Timespec { sec: 0, nsec: 0 },
                type_: FileType::CharDevice,
                mode: 0o620,
                nlinks: 1,
                uid: 0,
                gid: 0,
                rdev: 0,
            })
        }
        fn as_any_ref(&self) -> &dyn core::any::Any {
            self
        }
    }

    let tty: Arc<dyn INode> = Arc::new(Tty);
    let mut buf = [0u8; 16];
    super::file::cache_overlay_read(&*tty, 0, &mut buf);
    super::file::cache_overlay_write(&tty, 0, b"hello, world");
    super::file::cache_truncate(&tty, 0);
    assert_eq!(buf, [0u8; 16]);
}

/// The page cache IS the file: what a `MAP_SHARED` mapping stores,
/// `read(2)` returns; what `write(2)` stores, mappings see; the cache
/// grows with the file and forgets what truncate removed. These are the
/// `firefox-probe` "mapping coherence" checks that all failed in the guest.
#[async_std::test]
async fn page_cache_is_the_file() {
    use super::{new_memfd, FileLike};
    use alloc::sync::Arc;
    let f = new_memfd("coherence", 0).unwrap();
    f.set_len(3 * 4096).unwrap();
    let (vmo, off) = f.get_vmo_shared(0, 3 * 4096).unwrap();
    assert_eq!(off, 0);
    // A store through the mapping is what pread must return.
    vmo.write(100, &[0x5a]).unwrap();
    let mut b = [0u8; 1];
    assert_eq!(f.read_at(100, &mut b).await.unwrap(), 1);
    assert_eq!(b[0], 0x5a, "pread must see a mapping store");
    // Page 1 not yet faulted: the write goes to the inode and the first
    // fault fills from it.
    f.write_at(4096, &[0x77]).unwrap();
    let mut c = [0u8; 1];
    vmo.read(4096, &mut c).unwrap();
    assert_eq!(c[0], 0x77);
    // Now the page is committed: pwrite must land in it.
    f.write_at(4096, &[0x78]).unwrap();
    vmo.read(4096, &mut c).unwrap();
    assert_eq!(
        c[0], 0x78,
        "a mapping must see a pwrite into a faulted page"
    );
    // Growth keeps ONE cache: a longer mapping extends it.
    f.set_len(64 * 4096).unwrap();
    let (vmo2, _) = f.get_vmo_shared(0, 64 * 4096).unwrap();
    assert!(
        Arc::ptr_eq(&vmo, &vmo2),
        "a longer mapping must extend the cache, not snapshot it"
    );
    assert!(vmo2.len() >= 64 * 4096);
    vmo2.read(100, &mut b).unwrap();
    assert_eq!(b[0], 0x5a);
    vmo2.write(40 * 4096, &[0x99]).unwrap();
    assert_eq!(f.read_at(40 * 4096, &mut b).await.unwrap(), 1);
    assert_eq!(b[0], 0x99, "pread must see a store into the grown tail");
    // Truncate forgets cached pages; nothing comes back after a regrow.
    f.set_len(0).unwrap();
    assert_eq!(vmo.committed_pages_in_range(0, 64), 0);
    f.set_len(4096).unwrap();
    vmo.read(100, &mut b).unwrap();
    assert_eq!(b[0], 0, "nothing comes back from before the truncate");
}

/// `mmap`'s offset is a raw machine word from userspace, and it arrives
/// here in bytes, where the page cache adds it to the mapping length.
///
/// `mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, 0xFFFFFFFFFFFFF000)` is
/// page-aligned, so the one check this path had let it through, and
/// `offset + len` wrapped to zero: a kernel panic in debug, and in release
/// a cache that claimed to cover a window it does not.
///
/// The syscall layer rejects that offset now, but `get_vmo_shared` is a
/// trait method, so the invariant it owes its caller is asserted here:
/// whatever it returns, `off + len` must fit inside the VMO, because
/// `sys_mmap` computes `vmo.len() - off` from it.
#[async_std::test]
async fn a_mapping_offset_that_wraps_is_refused_not_wrapped() {
    use super::{new_memfd, FileLike};
    const PAGE: usize = 4096;
    let f = new_memfd("hostile-offset", 0).unwrap();
    f.set_len(4 * PAGE as u64).unwrap();
    // Make the cache exist first: the wrap used to be *worse* on this arm,
    // where a registered cache is returned for a window it cannot cover.
    let (_warm, _) = f.get_vmo_shared(0, PAGE).unwrap();

    for offset in [
        usize::MAX - PAGE + 1,     // sum wraps to exactly 0
        usize::MAX - 2 * PAGE + 1, // sum wraps to PAGE
        usize::MAX / PAGE * PAGE,  // the highest page-aligned offset there is
    ] {
        assert_eq!(offset % PAGE, 0, "the offsets under test are aligned");
        if let Ok((vmo, off)) = f.get_vmo_shared(offset, PAGE) {
            assert!(
                off.checked_add(PAGE).is_some_and(|end| end <= vmo.len()),
                "get_vmo_shared({:#x}) returned off={:#x} for a vmo of {:#x}: \
                 sys_mmap computes vmo.len() - off and would underflow",
                offset,
                off,
                vmo.len()
            );
        }
    }
}

/// A read fault on a shared object commits a real page (so a later write
/// through another mapping is seen); a private one still gets the global
/// zero frame.
#[test]
fn shared_object_read_fault_commits_a_page() {
    use kernel_hal::MMUFlags;
    use zircon_object::vm::VmObject;
    let private = VmObject::new_paged(2);
    let p = private.commit_page(0, MMUFlags::READ).unwrap();
    assert_eq!(p, kernel_hal::mem::ZERO_FRAME.paddr());
    assert!(private.committed_paddr(0).is_none());
    let shared = VmObject::new_paged(2);
    shared.set_share_on_fork();
    let q = shared.commit_page(0, MMUFlags::READ).unwrap();
    assert_ne!(q, kernel_hal::mem::ZERO_FRAME.paddr());
    assert_eq!(shared.committed_paddr(0), Some(q));
}

#[test]
fn split_paths() {
    assert_eq!(split_path("file"), (".", "file"));
    assert_eq!(split_path("dir/file"), ("dir", "file"));
    assert_eq!(split_path("/file"), ("/", "file"));
    assert_eq!(split_path("dir/file/"), ("dir", "file"));
    assert_eq!(split_path("/"), (".", ""));
}

/// Regression: `read_as_vmo` must hand back the file's bytes. It used to
/// call `VmObject::set_content_size` after copying the file in, and that
/// now zero-fills the range between the old (0) and the new content size,
/// wiping every ELF image the kernel loaded (boot stuck at the logo with
/// no shell or init). Spans several pages plus a partial tail page so both
/// the whole-page and partial-page zeroing paths would show a regression.
/// The executable cache is keyed by `(dev, ino, size, mtime)`. A
/// rewrite of the same length with the `mtime` put back by `utimensat`
/// left the key as it was, and the next `execve` loaded the old bytes --
/// a script's old `#!` line among them. Every way a file's bytes change
/// through an open file (`write`, `ftruncate`) forgets what was cached.
#[test]
fn a_rewritten_file_is_not_served_from_the_exec_cache() {
    use super::{File, FileLike, INodeExt, OpenFlags};
    use rcore_fs::vfs::{FileSystem, FileType};
    use rcore_fs_ramfs::RamFS;

    let fs = RamFS::new();
    let inode = fs
        .root_inode()
        .create("prog", FileType::File, 0o755)
        .unwrap();
    inode.write_at(0, b"#!/bin/sh\n").unwrap();
    let bytes_of = |inode: &alloc::sync::Arc<dyn rcore_fs::vfs::INode>| {
        let vmo = inode.read_as_vmo_cached().unwrap();
        let mut back = alloc::vec![0u8; vmo.content_size()];
        vmo.read(0, &mut back).unwrap();
        back
    };
    assert_eq!(bytes_of(&inode), b"#!/bin/sh\n");
    let before = inode.metadata().unwrap();
    let put_mtime_back = || {
        let mut m = inode.metadata().unwrap();
        m.mtime = before.mtime;
        inode.set_metadata(&m).unwrap();
    };

    let file = File::new(inode.clone(), OpenFlags::WRONLY, "/prog".into());
    file.write_at(0, b"#!/sec/et\n").unwrap();
    put_mtime_back();
    assert_eq!(inode.metadata().unwrap().size, before.size);
    assert_eq!(bytes_of(&inode), b"#!/sec/et\n");

    // `ftruncate` down and back up: the same size, all zeros.
    file.set_len(0).unwrap();
    file.set_len(before.size as u64).unwrap();
    put_mtime_back();
    assert_eq!(bytes_of(&inode), alloc::vec![0u8; before.size]);
}

#[test]
fn read_as_vmo_keeps_file_bytes() {
    use super::INodeExt;
    use rcore_fs::vfs::{FileSystem, FileType};
    use rcore_fs_ramfs::RamFS;

    let fs = RamFS::new();
    let file = fs
        .root_inode()
        .create("elf", FileType::File, 0o644)
        .unwrap();
    let data: alloc::vec::Vec<u8> = (0..(3 * 4096 + 123)).map(|i| (i % 251) as u8 + 1).collect();
    file.write_at(0, &data).unwrap();
    assert_eq!(file.metadata().unwrap().size, data.len());

    let vmo = file.read_as_vmo().unwrap();
    assert_eq!(vmo.content_size(), data.len());
    let mut back = alloc::vec![0u8; data.len()];
    vmo.read(0, &mut back).unwrap();
    assert!(back == data, "read_as_vmo returned different bytes");
}

/// The image `execve` copies is the file as `read(2)` sees it, page
/// cache included. `lld` writes its output through a `MAP_SHARED`
/// mapping of a file it `ftruncate`d: until that is written back the
/// program is in the cache and the inode still holds zeros, and an exec
/// copied the zeros. Compiling Eclipse inside Eclipse failed on that,
/// the shell running the freshly linked `xtask` as a script.
#[test]
fn read_as_vmo_sees_stores_through_a_mapping() {
    use super::INodeExt;
    use rcore_fs::vfs::{FileSystem, FileType};
    use rcore_fs_ramfs::RamFS;

    let fs = RamFS::new();
    let file = fs
        .root_inode()
        .create("linked", FileType::File, 0o755)
        .unwrap();
    file.resize(2 * 4096 + 100).unwrap();
    let (_mapping, _lock) = super::store_through_mapping(&file, 4096 - 2, b"\x7fELF");
    let mut inode_bytes = [0u8; 4];
    file.read_at(4096 - 2, &mut inode_bytes).unwrap();
    assert_eq!(inode_bytes, [0; 4], "the store reached the inode itself");

    let vmo = file.read_as_vmo().unwrap();
    let mut back = [0u8; 4];
    vmo.read(4096 - 2, &mut back).unwrap();
    assert_eq!(&back, b"\x7fELF", "exec copied the inode, not the file");
}

/// Mid-file EOF must fail the exec image read, not hand back a VMO whose
/// unread tail is demand-zero. That shape let smoke tests pass the ELF
/// header while busybox ash's `varinit_data` stayed NULL → SIGSEGV @ 0x0.
#[test]
fn read_as_vmo_rejects_mid_file_eof() {
    use super::INodeExt;
    use alloc::{string::String, sync::Arc};
    use rcore_fs::vfs::*;
    use rcore_fs_ramfs::RamFS;

    /// Reports a large size but only serves the first `cap` bytes.
    struct ShortFile {
        inner: Arc<dyn INode>,
        cap: usize,
        size: usize,
    }

    impl INode for ShortFile {
        fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
            if offset >= self.cap {
                return Ok(0);
            }
            let n = (self.cap - offset).min(buf.len());
            self.inner.read_at(offset, &mut buf[..n])
        }
        fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
            self.inner.write_at(offset, buf)
        }
        fn poll(&self) -> Result<PollStatus> {
            self.inner.poll()
        }
        fn metadata(&self) -> Result<Metadata> {
            let mut m = self.inner.metadata()?;
            m.size = self.size;
            Ok(m)
        }
        fn set_metadata(&self, metadata: &Metadata) -> Result<()> {
            self.inner.set_metadata(metadata)
        }
        fn sync_all(&self) -> Result<()> {
            self.inner.sync_all()
        }
        fn sync_data(&self) -> Result<()> {
            self.inner.sync_data()
        }
        fn resize(&self, len: usize) -> Result<()> {
            self.inner.resize(len)
        }
        fn create(&self, name: &str, type_: FileType, mode: u32) -> Result<Arc<dyn INode>> {
            self.inner.create(name, type_, mode)
        }
        fn create2(
            &self,
            name: &str,
            type_: FileType,
            mode: u32,
            data: usize,
        ) -> Result<Arc<dyn INode>> {
            self.inner.create2(name, type_, mode, data)
        }
        fn link(&self, name: &str, other: &Arc<dyn INode>) -> Result<()> {
            self.inner.link(name, other)
        }
        fn unlink(&self, name: &str) -> Result<()> {
            self.inner.unlink(name)
        }
        fn move_(&self, old: &str, target: &Arc<dyn INode>, new: &str) -> Result<()> {
            self.inner.move_(old, target, new)
        }
        fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
            self.inner.find(name)
        }
        fn get_entry(&self, id: usize) -> Result<String> {
            self.inner.get_entry(id)
        }
        fn io_control(&self, cmd: u32, data: usize) -> Result<usize> {
            self.inner.io_control(cmd, data)
        }
        fn mmap(&self, area: MMapArea) -> Result<()> {
            self.inner.mmap(area)
        }
        fn fs(&self) -> Arc<dyn FileSystem> {
            self.inner.fs()
        }
        fn as_any_ref(&self) -> &dyn core::any::Any {
            self.inner.as_any_ref()
        }
    }

    let fs = RamFS::new();
    let inner = fs
        .root_inode()
        .create("short", FileType::File, 0o644)
        .unwrap();
    let payload = alloc::vec![0xABu8; 8000];
    inner.write_at(0, &payload).unwrap();
    let short: Arc<dyn INode> = Arc::new(ShortFile {
        inner,
        cap: 8000,
        size: 40_000, // claims more than `cap` can deliver
    });
    assert!(
        short.read_as_vmo().is_err(),
        "a mid-file EOF must not yield a half-zero exec image"
    );
}

/// generic/354: a file written through a shared mapping, unmapped, closed
/// and unlinked gives its blocks back at the unlink, not at the next `mmap`
/// of anything (the cache and the inode keep each other alive until then).
#[test]
fn unlinking_an_unmapped_file_releases_its_cache() {
    use alloc::sync::Arc;
    use rcore_fs::vfs::{FileSystem, FileType};
    use rcore_fs_ramfs::RamFS;

    let fs = RamFS::new();
    let root = fs.root_inode();
    let file = root.create("big", FileType::File, 0o644).unwrap();
    file.resize(16 * 4096).unwrap();
    let (mapping, _lock) = super::store_through_mapping(&file, 0, &[0x5a; 4096]);
    drop(mapping);
    let gone = Arc::downgrade(&file);
    root.unlink("big").unwrap();
    super::release_removed_cache(file);
    assert!(
        gone.upgrade().is_none(),
        "the unlinked inode outlived its unlink"
    );
}

/// fsx `-e` (generic/363): a store through a shared mapping past the end
/// of the file is gone once the file grows over it.
#[test]
fn growing_a_file_zeroes_what_its_mapping_stored_past_the_end() {
    use rcore_fs::vfs::{FileSystem, FileType};
    use rcore_fs_ramfs::RamFS;

    let fs = RamFS::new();
    let file = fs.root_inode().create("f", FileType::File, 0o644).unwrap();
    file.resize(100).unwrap();
    let (vmo, _lock) = super::store_through_mapping(&file, 200, b"junk");
    super::resize_cached(&file, 300).unwrap();
    let mut back = [1u8; 4];
    vmo.read(200, &mut back).unwrap();
    assert_eq!(back, [0; 4], "the bytes stored past the end came back");
}

/// A clone past the end grows the file under the cache (generic/363): what
/// a shared mapping stored past the old end reads as zeros afterwards.
#[test]
fn a_file_grown_under_its_cache_zeroes_what_its_mapping_stored_past_the_end() {
    use rcore_fs::vfs::{FileSystem, FileType};
    use rcore_fs_ramfs::RamFS;

    let fs = RamFS::new();
    let file = fs.root_inode().create("f", FileType::File, 0o644).unwrap();
    file.resize(100).unwrap();
    let (vmo, _lock) = super::store_through_mapping(&file, 200, b"junk");
    // As btrfs's remap does: the inode grows, not through the cache.
    file.resize(0x3000).unwrap();
    crate::fs::file::cache_grew(&file, 100);
    let mut back = [1u8; 4];
    vmo.read(200, &mut back).unwrap();
    assert_eq!(back, [0; 4], "the bytes stored past the end came back");
    // Not grown since: nothing more is touched.
    vmo.write(300, b"ok").unwrap();
    crate::fs::file::cache_grew(&file, 0x3000);
    let mut kept = [0u8; 2];
    vmo.read(300, &mut kept).unwrap();
    assert_eq!(&kept, b"ok");
}

/// `read_as_vec` keeps what the reads gave and nothing else. A file that
/// says it is 10 bytes long but answers 4 and then 3 bytes a read (a served
/// filesystem, or one cut down since its size was asked) is 7 bytes, not
/// 10 of which 3 are whatever the heap held: zeros under QEMU and the test
/// harness, a former allocation's bytes on a real machine, and `/etc/fstab`
/// is read this way at boot.
#[test]
fn read_as_vec_keeps_only_the_bytes_a_short_read_gave() {
    use super::INodeExt;
    use rcore_fs::vfs::{FileType, FsError, INode, Metadata, PollStatus, Timespec};

    struct Short;
    impl INode for Short {
        fn read_at(&self, offset: usize, buf: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
            let data = b"abcdefg";
            let n = buf.len().min(4).min(data.len().saturating_sub(offset));
            buf[..n].copy_from_slice(&data[offset..offset + n]);
            Ok(n)
        }
        fn write_at(&self, _: usize, _: &[u8]) -> rcore_fs::vfs::Result<usize> {
            Err(FsError::NotSupported)
        }
        fn poll(&self) -> rcore_fs::vfs::Result<PollStatus> {
            Err(FsError::NotSupported)
        }
        fn metadata(&self) -> rcore_fs::vfs::Result<Metadata> {
            let t = Timespec { sec: 0, nsec: 0 };
            Ok(Metadata {
                dev: 1,
                inode: 9,
                size: 10,
                blk_size: 4096,
                blocks: 0,
                atime: t,
                mtime: t,
                ctime: t,
                type_: FileType::File,
                mode: 0o644,
                nlinks: 1,
                uid: 0,
                gid: 0,
                rdev: 0,
            })
        }
        fn as_any_ref(&self) -> &dyn core::any::Any {
            self
        }
    }
    let inode: &dyn INode = &Short;
    assert_eq!(inode.read_as_vec().unwrap(), b"abcdefg");
}
