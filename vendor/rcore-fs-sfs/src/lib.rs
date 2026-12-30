#![cfg_attr(not(any(test, feature = "std")), no_std)]

extern crate alloc;
#[macro_use]
extern crate log;

use alloc::{
    collections::BTreeMap,
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{
    any::Any,
    fmt::{Debug, Error, Formatter},
};

use bitvec::prelude::*;
use spin::{Mutex, RwLock};

use rcore_fs::{
    dev::Device,
    dirty::Dirty,
    util::*,
    vfs::{self, FileSystem, FsError, INode, MMapArea, Metadata},
};

pub use structs::*;

// The tests build their filesystem on rcore-fs' `Device` impl for
// `Mutex<File>`, which exists only with `std`. A dev-dependency asking for it
// would leak `std` into the kernel's no_std build under the workspace's
// resolver 1, so say what to type instead of failing on a missing impl.
#[cfg(all(test, not(feature = "std")))]
compile_error!(
    "rcore-fs-sfs tests need `--features std`: cargo test -p rcore-fs-sfs --features std"
);
#[cfg(all(test, feature = "std"))]
mod crash_tests;
#[cfg(all(test, feature = "std"))]
mod device_tests;
#[cfg(all(test, feature = "std"))]
mod dot_tests;
#[cfg(all(test, feature = "std"))]
mod full_tests;
#[cfg(all(test, feature = "std"))]
mod space_tests;
mod structs;
#[cfg(all(test, feature = "std"))]
mod tests;

trait DeviceExt: Device {
    fn read_block(&self, id: BlockId, offset: usize, buf: &mut [u8]) -> vfs::Result<()> {
        debug_assert!(offset + buf.len() <= BLKSIZE);
        match self.read_at(id * BLKSIZE + offset, buf) {
            Ok(len) if len == buf.len() => Ok(()),
            // A device that fails or comes back short is an I/O error for
            // whoever asked (EIO), not a kernel panic: a short answer is what
            // a fixed-size image (the initramfs `MemBuf`) gives past its end.
            r => {
                warn!(
                    "sfs: cannot read block {} offset {} from device: {:?}",
                    id, offset, r
                );
                Err(FsError::DeviceError)
            }
        }
    }
    fn write_block(&self, id: BlockId, offset: usize, buf: &[u8]) -> vfs::Result<()> {
        debug_assert!(offset + buf.len() <= BLKSIZE);
        match self.write_at(id * BLKSIZE + offset, buf) {
            Ok(len) if len == buf.len() => Ok(()),
            r => {
                warn!(
                    "sfs: cannot write block {} offset {} to device: {:?}",
                    id, offset, r
                );
                Err(FsError::DeviceError)
            }
        }
    }
    /// Load struct `T` from given block in device
    fn load_struct<T: AsBuf>(&self, id: BlockId) -> vfs::Result<T> {
        let mut s: T = unsafe { uninit_memory() };
        self.read_block(id, 0, s.as_buf_mut())?;
        Ok(s)
    }
}

impl DeviceExt for dyn Device {}

/// INode for SFS
pub struct INodeImpl {
    /// INode number
    id: INodeId,
    /// On-disk INode
    disk_inode: RwLock<Dirty<DiskINode>>,
    /// Reference to SFS, used by almost all operations
    fs: Arc<SimpleFileSystem>,
    /// Char/block device id (major, minor)
    /// e.g. crw-rw-rw- 1 root wheel 3, 2 May 13 16:40 /dev/null
    device_inode_id: usize,
    /// Serializes every change of `blocks`/`size`. `_resize` takes and drops
    /// the `disk_inode` lock several times while it allocates or frees, so two
    /// resizes of the same inode used to interleave: a writer that read
    /// `size` before another writer grew the file then "grew" it to a SMALLER
    /// length, which `_resize` treats as a truncate. That cut off the other
    /// writer's data, and two such truncates racing freed the same blocks
    /// twice (`assertion failed: !free_map[block_id]`).
    resize_lock: Mutex<()>,
    /// Directories only: name -> entry slot, built on the first lookup and
    /// kept up to date by `write_direntry`/`remove_direntry`. A lookup used
    /// to read and compare every entry in turn -- 446 of them for `/bin`,
    /// on every `exec` that searches `PATH`. A hit is checked against the
    /// slot it names, so a stale index costs a rebuild, never a wrong
    /// answer; a miss is trusted, so every write of a slot goes through
    /// here (or drops the index, as `link_inodeimpl` does).
    dir_index: RwLock<Option<BTreeMap<String, usize>>>,
}

impl Debug for INodeImpl {
    fn fmt(&self, f: &mut Formatter) -> Result<(), Error> {
        write!(
            f,
            "INode {{ id: {}, disk: {:?} }}",
            self.id, self.disk_inode
        )
    }
}

fn check_entry_name(name: &str) -> vfs::Result<()> {
    if name.len() >= 256 {
        Err(FsError::NameTooLong)
    } else {
        Ok(())
    }
}

impl INodeImpl {
    /// Map file block id to disk block id
    fn get_disk_block_id(&self, file_block_id: BlockId) -> vfs::Result<BlockId> {
        let disk_inode = self.disk_inode.read();
        match file_block_id {
            id if id >= disk_inode.blocks as BlockId => Err(FsError::InvalidParam),
            id if id < MAX_NBLOCK_DIRECT => Ok(disk_inode.direct[id] as BlockId),
            id if id < MAX_NBLOCK_INDIRECT => {
                let mut disk_block_id: u32 = 0;
                self.fs.device.read_block(
                    disk_inode.indirect as usize,
                    ENTRY_SIZE * (id - NDIRECT),
                    disk_block_id.as_buf_mut(),
                )?;
                Ok(disk_block_id as BlockId)
            }
            id if id < MAX_NBLOCK_DOUBLE_INDIRECT => {
                // double indirect
                let indirect_id = id - MAX_NBLOCK_INDIRECT;
                let mut indirect_block_id: u32 = 0;
                self.fs.device.read_block(
                    disk_inode.db_indirect as usize,
                    ENTRY_SIZE * (indirect_id / BLK_NENTRY),
                    indirect_block_id.as_buf_mut(),
                )?;
                assert!(indirect_block_id > 0);
                let mut disk_block_id: u32 = 0;
                self.fs.device.read_block(
                    indirect_block_id as usize,
                    ENTRY_SIZE * (indirect_id as usize % BLK_NENTRY),
                    disk_block_id.as_buf_mut(),
                )?;
                assert!(disk_block_id > 0);
                Ok(disk_block_id as BlockId)
            }
            _ => unimplemented!("triple indirect blocks is not supported"),
        }
    }
    fn set_disk_block_id(&self, file_block_id: BlockId, disk_block_id: BlockId) -> vfs::Result<()> {
        match file_block_id {
            id if id >= self.disk_inode.read().blocks as BlockId => Err(FsError::InvalidParam),
            id if id < MAX_NBLOCK_DIRECT => {
                self.disk_inode.write().direct[id] = disk_block_id as u32;
                Ok(())
            }
            id if id < MAX_NBLOCK_INDIRECT => {
                let disk_block_id = disk_block_id as u32;
                self.fs.device.write_block(
                    self.disk_inode.read().indirect as usize,
                    ENTRY_SIZE * (id - NDIRECT),
                    disk_block_id.as_buf(),
                )?;
                Ok(())
            }
            id if id < MAX_NBLOCK_DOUBLE_INDIRECT => {
                // double indirect
                let indirect_id = id - MAX_NBLOCK_INDIRECT;
                let mut indirect_block_id: u32 = 0;
                self.fs.device.read_block(
                    self.disk_inode.read().db_indirect as usize,
                    ENTRY_SIZE * (indirect_id / BLK_NENTRY),
                    indirect_block_id.as_buf_mut(),
                )?;
                assert!(indirect_block_id > 0);
                let disk_block_id = disk_block_id as u32;
                self.fs.device.write_block(
                    indirect_block_id as usize,
                    ENTRY_SIZE * (indirect_id as usize % BLK_NENTRY),
                    disk_block_id.as_buf(),
                )?;
                Ok(())
            }
            _ => unimplemented!("triple indirect blocks is not supported"),
        }
    }
    /// Only for Dir
    fn get_file_inode_and_entry_id(&self, name: &str) -> Option<(INodeId, usize)> {
        for _ in 0..2 {
            let slot = {
                let index = self.dir_index.read();
                match index.as_ref() {
                    Some(map) => map.get(name).copied(),
                    None => {
                        drop(index);
                        self.build_dir_index();
                        continue;
                    }
                }
            };
            let slot = slot?;
            if let Ok(entry) = self.read_direntry(slot) {
                if slot < self.disk_inode.read().size as usize / DIRENT_SIZE
                    && entry.name.as_ref() == name
                {
                    return Some((entry.id as INodeId, slot));
                }
            }
            // The index named a slot that holds something else: rebuild.
            *self.dir_index.write() = None;
        }
        self.scan_for_entry(name)
    }
    /// The lookup without the index: every entry, in order.
    fn scan_for_entry(&self, name: &str) -> Option<(INodeId, usize)> {
        (0..self.disk_inode.read().size as usize / DIRENT_SIZE)
            // A slot the device cannot give back ends the scan (the caller
            // sees "not there") instead of panicking.
            .map_while(|i| self.read_direntry(i as usize).ok().map(|e| (e, i)))
            .find(|(entry, _)| entry.name.as_ref() == name)
            .map(|(entry, id)| (entry.id as INodeId, id as usize))
    }
    /// Read the whole directory once and index it. The first slot holding a
    /// name wins, as it does for `scan_for_entry`.
    fn build_dir_index(&self) {
        let mut index = self.dir_index.write();
        if index.is_some() {
            return;
        }
        let size = self.disk_inode.read().size as usize;
        let count = size / DIRENT_SIZE;
        let mut raw = vec![0u8; count * DIRENT_SIZE];
        if self._read_at(0, &mut raw) != Ok(raw.len()) {
            return;
        }
        let mut map = BTreeMap::new();
        for (slot, chunk) in raw.chunks_exact(DIRENT_SIZE).enumerate() {
            let mut entry: DiskEntry = unsafe { uninit_memory() };
            entry.as_buf_mut().copy_from_slice(chunk);
            map.entry(String::from(entry.name.as_ref())).or_insert(slot);
        }
        *index = Some(map);
    }
    fn get_file_inode_id(&self, name: &str) -> Option<INodeId> {
        self.get_file_inode_and_entry_id(name)
            .map(|(inode_id, _)| inode_id)
    }
    /// Init dir content. Insert 2 init entries.
    /// This do not init nlinks, please modify the nlinks in the invoker.
    fn init_direntry(&self, parent: INodeId) -> vfs::Result<()> {
        // Insert entries: '.' '..'
        self._resize(DIRENT_SIZE * 2)?;
        self.write_direntry(
            0,
            &DiskEntry {
                id: self.id as u32,
                name: Str256::from("."),
            },
        )?;
        self.write_direntry(
            1,
            &DiskEntry {
                id: parent as u32,
                name: Str256::from(".."),
            },
        )?;
        Ok(())
    }
    fn read_direntry(&self, id: usize) -> vfs::Result<DiskEntry> {
        let mut direntry: DiskEntry = unsafe { uninit_memory() };
        self._read_at(DIRENT_SIZE * id, direntry.as_buf_mut())?;
        Ok(direntry)
    }
    fn write_direntry(&self, id: usize, direntry: &DiskEntry) -> vfs::Result<()> {
        self.write_direntry_slot(id, direntry, false)
    }
    /// `fresh`: the slot was just added by a resize and holds no name yet
    /// (its bytes may not even be on the device), so there is nothing to
    /// unindex.
    fn write_direntry_slot(&self, id: usize, direntry: &DiskEntry, fresh: bool) -> vfs::Result<()> {
        let mut index = self.dir_index.write();
        if !fresh && index.is_some() && id < self.disk_inode.read().size as usize / DIRENT_SIZE {
            let old = self.read_direntry(id)?;
            let map = index.as_mut().unwrap();
            if map.get(old.name.as_ref()) == Some(&id) {
                map.remove(old.name.as_ref());
            }
        }
        if let Err(e) = self._write_at(DIRENT_SIZE * id, direntry.as_buf()) {
            *index = None;
            return Err(e);
        }
        if let Some(map) = index.as_mut() {
            let slot = map
                .entry(String::from(direntry.name.as_ref()))
                .or_insert(id);
            if *slot > id {
                *slot = id;
            }
        }
        Ok(())
    }
    fn append_direntry(&self, direntry: &DiskEntry) -> vfs::Result<()> {
        let size = self.disk_inode.read().size as usize;
        let dirent_count = size / DIRENT_SIZE;
        self._resize(size + DIRENT_SIZE)?;
        self.write_direntry_slot(dirent_count, direntry, true)?;
        // The size that makes the new slot an entry, after the slot itself.
        self.write_through(&mut self.disk_inode.write());
        Ok(())
    }
    /// remove a direntry in middle of file and insert the last one here, useful for direntry remove
    /// should be only used in unlink
    fn remove_direntry(&self, id: usize) -> vfs::Result<()> {
        let size = self.disk_inode.read().size as usize;
        let dirent_count = size / DIRENT_SIZE;
        debug_assert!(id < dirent_count);
        let last_dirent = self.read_direntry(dirent_count - 1)?;
        self.write_direntry(id, &last_dirent)?;
        let resized = self._resize(size - DIRENT_SIZE);
        if resized.is_ok() {
            // Now, not at the next `sync`: until the smaller size is on the
            // device, the last entry is there twice -- in the hole and in
            // its old slot -- and two entries share one link.
            self.write_through(&mut self.disk_inode.write());
        }
        // The last slot is gone; whatever name the index still points there
        // (only when `id` WAS the last slot) goes with it.
        let mut index = self.dir_index.write();
        if resized.is_err() {
            *index = None;
        } else if let Some(map) = index.as_mut() {
            if map.get(last_dirent.name.as_ref()) == Some(&(dirent_count - 1)) {
                map.remove(last_dirent.name.as_ref());
            }
        }
        resized
    }
    /// Resize content size, no matter what type it is.
    fn _resize(&self, len: usize) -> vfs::Result<()> {
        let _guard = self.resize_lock.lock();
        self._resize_locked(len)
    }
    /// Grow the content to at least `len` bytes; never shrinks. The size is
    /// checked under `resize_lock`, so a concurrent writer that already made
    /// the file longer is not truncated back to this caller's end offset.
    fn _grow_to(&self, len: usize) -> vfs::Result<()> {
        let _guard = self.resize_lock.lock();
        if (self.disk_inode.read().size as usize) < len {
            self._resize_locked(len)?;
        }
        Ok(())
    }
    /// `_resize` body. Caller holds `resize_lock`.
    fn _resize_locked(&self, len: usize) -> vfs::Result<()> {
        if len > MAX_FILE_SIZE {
            return Err(FsError::InvalidParam);
        }
        let blocks = ((len + BLKSIZE - 1) / BLKSIZE) as u32;
        if blocks > MAX_NBLOCK_DOUBLE_INDIRECT as u32 {
            return Err(FsError::InvalidParam);
        }
        use core::cmp::Ordering;
        let old_blocks = self.disk_inode.read().blocks;
        match blocks.cmp(&old_blocks) {
            Ordering::Equal => {
                self.disk_inode.write().size = len as u32;
            }
            Ordering::Greater => {
                // Growing allocates several things -- an indirect block, a
                // double-indirect block, its per-slab tables, and the data
                // blocks -- and any of them can fail with NoDeviceSpace once
                // the image is full. Upstream panicked there. Returning an
                // error instead is only correct if the inode is left EXACTLY
                // as it was: with `blocks` already raised, the slots that got
                // no id read back as 0 (the superblock) or stale entries, and
                // the next read/free of them corrupts the image or trips the
                // free_map assert. So everything allocated is recorded and
                // undone on failure.
                let mut new_indirect = false;
                let mut new_db_indirect = false;
                let mut new_tables: Vec<u32> = Vec::new();
                // Data slots [old_blocks, assigned) hold a real block id.
                let mut assigned = old_blocks;
                let result: vfs::Result<()> = (|| {
                    let mut disk_inode = self.disk_inode.write();
                    disk_inode.blocks = blocks;
                    // allocate indirect block if needed
                    if old_blocks < MAX_NBLOCK_DIRECT as u32 && blocks >= MAX_NBLOCK_DIRECT as u32 {
                        disk_inode.indirect =
                            self.fs.alloc_block().ok_or(FsError::NoDeviceSpace)? as u32;
                        new_indirect = true;
                    }
                    // allocate double indirect block if needed
                    if blocks >= MAX_NBLOCK_INDIRECT as u32 {
                        if disk_inode.db_indirect == 0 {
                            disk_inode.db_indirect =
                                self.fs.alloc_block().ok_or(FsError::NoDeviceSpace)? as u32;
                            new_db_indirect = true;
                        }
                        let indirect_begin = {
                            if (old_blocks as usize) < MAX_NBLOCK_INDIRECT {
                                0
                            } else {
                                (old_blocks as usize - MAX_NBLOCK_INDIRECT) / BLK_NENTRY + 1
                            }
                        };
                        let indirect_end = (blocks as usize - MAX_NBLOCK_INDIRECT) / BLK_NENTRY + 1;
                        for i in indirect_begin..indirect_end {
                            let indirect =
                                self.fs.alloc_block().ok_or(FsError::NoDeviceSpace)? as u32;
                            new_tables.push(indirect);
                            self.fs.device.write_block(
                                disk_inode.db_indirect as usize,
                                ENTRY_SIZE * i,
                                indirect.as_buf(),
                            )?;
                        }
                    }
                    drop(disk_inode);
                    // allocate extra blocks
                    for i in old_blocks..blocks {
                        let disk_block_id = self.fs.alloc_block().ok_or(FsError::NoDeviceSpace)?;
                        if let Err(e) = self.set_disk_block_id(i as usize, disk_block_id) {
                            self.fs.free_block(disk_block_id);
                            return Err(e);
                        }
                        assigned = i + 1;
                    }
                    Ok(())
                })();
                if let Err(e) = result {
                    // Undo, in reverse: data blocks first (their ids are only
                    // reachable while `blocks` is still raised), then the
                    // tables, then the inode fields.
                    for i in old_blocks..assigned {
                        if let Ok(id) = self.get_disk_block_id(i as usize) {
                            self.fs.free_block(id);
                        }
                    }
                    let mut disk_inode = self.disk_inode.write();
                    for t in new_tables {
                        self.fs.free_block(t as usize);
                    }
                    if new_db_indirect {
                        self.fs.free_block(disk_inode.db_indirect as usize);
                        disk_inode.db_indirect = 0;
                    }
                    if new_indirect {
                        self.fs.free_block(disk_inode.indirect as usize);
                        disk_inode.indirect = 0;
                    }
                    disk_inode.blocks = old_blocks;
                    return Err(e);
                }
                // Zero the new tail BEFORE publishing the new size. Once
                // `size` says `len`, a concurrent writer whose end offset is
                // below `len` skips `_grow_to` and writes straight into
                // [old_size, len); zeroing after that wiped its data.
                let old_size = self.disk_inode.read().size as usize;
                let cleaned = self._clean_at(old_size, len);
                self.disk_inode.write().size = len as u32;
                cleaned?;
            }
            Ordering::Less => {
                // free extra blocks
                for i in blocks..old_blocks {
                    let disk_block_id = self.get_disk_block_id(i as usize)?;
                    self.fs.free_block(disk_block_id);
                }
                let mut disk_inode = self.disk_inode.write();
                // free indirect block if needed
                if blocks < MAX_NBLOCK_DIRECT as u32
                    && disk_inode.blocks >= MAX_NBLOCK_DIRECT as u32
                {
                    self.fs.free_block(disk_inode.indirect as usize);
                    disk_inode.indirect = 0;
                }
                // free double indirect block if needed
                if disk_inode.blocks >= MAX_NBLOCK_INDIRECT as u32 {
                    let indirect_begin = {
                        if (blocks as usize) < MAX_NBLOCK_INDIRECT {
                            0
                        } else {
                            (blocks as usize - MAX_NBLOCK_INDIRECT) / BLK_NENTRY + 1
                        }
                    };
                    let indirect_end =
                        (disk_inode.blocks as usize - MAX_NBLOCK_INDIRECT) / BLK_NENTRY + 1;
                    for i in indirect_begin..indirect_end {
                        let mut indirect: u32 = 0;
                        self.fs.device.read_block(
                            disk_inode.db_indirect as usize,
                            ENTRY_SIZE * i,
                            indirect.as_buf_mut(),
                        )?;
                        assert!(indirect > 0);
                        self.fs.free_block(indirect as usize);
                    }
                    if blocks < MAX_NBLOCK_INDIRECT as u32 {
                        assert!(disk_inode.db_indirect > 0);
                        self.fs.free_block(disk_inode.db_indirect as usize);
                        disk_inode.db_indirect = 0;
                    }
                }
                disk_inode.blocks = blocks;
                disk_inode.size = len as u32;
            }
        }
        Ok(())
    }
    // Note: the _\w*_at method always return begin>size?0:begin<end?0:(min(size,end)-begin) when success
    /// Read/Write content, no matter what type it is
    fn _io_at<F>(&self, begin: usize, end: usize, mut f: F) -> vfs::Result<usize>
    where
        F: FnMut(&Arc<dyn Device>, &BlockRange, usize) -> vfs::Result<()>,
    {
        let size = self.disk_inode.read().size as usize;
        let iter = BlockIter {
            begin: size.min(begin),
            end: size.min(end),
            block_size_log2: BLKSIZE_LOG2,
        };

        // For each block
        let mut buf_offset = 0usize;
        for mut range in iter {
            range.block = self.get_disk_block_id(range.block)?;
            f(&self.fs.device, &range, buf_offset)?;
            buf_offset += range.len();
        }
        Ok(buf_offset)
    }
    /// Read content, no matter what type it is
    fn _read_at(&self, offset: usize, buf: &mut [u8]) -> vfs::Result<usize> {
        self._io_at(offset, offset + buf.len(), |device, range, offset| {
            device.read_block(
                range.block,
                range.begin,
                &mut buf[offset..offset + range.len()],
            )
        })
    }
    /// Write content, no matter what type it is
    fn _write_at(&self, offset: usize, buf: &[u8]) -> vfs::Result<usize> {
        self._io_at(offset, offset + buf.len(), |device, range, offset| {
            device.write_block(range.block, range.begin, &buf[offset..offset + range.len()])
        })
    }
    /// Clean content, no matter what type it is
    /// Unlike the other `_*_at`, NOT clamped to `size`: `_resize` zeroes the
    /// grown tail before it publishes the new size. Bounded by `blocks`
    /// instead (`get_disk_block_id` refuses a slot past it).
    fn _clean_at(&self, begin: usize, end: usize) -> vfs::Result<usize> {
        static ZEROS: [u8; BLKSIZE] = [0; BLKSIZE];
        let iter = BlockIter {
            begin,
            end: end.max(begin),
            block_size_log2: BLKSIZE_LOG2,
        };
        let mut cleaned = 0usize;
        for mut range in iter {
            range.block = self.get_disk_block_id(range.block)?;
            self.fs
                .device
                .write_block(range.block, range.begin, &ZEROS[..range.len()])?;
            cleaned += range.len();
        }
        Ok(cleaned)
    }
    /// Link counts are written through, not left for `Drop` or `sync`.
    ///
    /// A directory entry goes to the device the moment it is written, and the
    /// count was the only half of a link that waited in memory: a file
    /// created by a process that kept it open (or a directory the kernel
    /// keeps, like `/var/cache/apk`) sat on disk as the inode `new_inode_*`
    /// wrote, with `nlinks == 0`, under an entry that named it. A boot that
    /// ended without `sync` -- QEMU killed, a hang, power -- left it so, the
    /// next boot loaded the inode, and dropping it freed its blocks while the
    /// entry stayed: the next lookup of that name died in `get_inode`'s
    /// `!free_map[id]`. Callers raise a count before writing the entry that
    /// it counts and lower it after removing one, so a count on the device
    /// can be too high (a leak) but never too low.
    fn nlinks_inc(&self) {
        let mut disk_inode = self.disk_inode.write();
        disk_inode.nlinks += 1;
        self.write_through(&mut disk_inode);
    }
    fn nlinks_dec(&self) {
        let mut disk_inode = self.disk_inode.write();
        assert!(disk_inode.nlinks > 0);
        disk_inode.nlinks -= 1;
        self.write_through(&mut disk_inode);
    }
    /// A directory that was removed while something still holds it. Its `.`
    /// and `..` are still in it, and `..` names a parent that may have been
    /// removed and freed as well, so it lists nothing and its `..` is not
    /// looked up -- `get_inode` on a freed id is a panic.
    fn removed(&self) -> bool {
        self.disk_inode.read().nlinks == 0
    }
    /// An inode loaded through a directory entry that says nothing links to
    /// it: an image written before link counts went to the device at once
    /// (see `nlinks_inc`), by a boot that never synced. Left at zero, its
    /// `Drop` freed it under the entry still naming it, and the next lookup
    /// of that name died in `get_inode`. Count the links it must have.
    ///
    /// Something names it, so a file has at least one; a directory has its
    /// `.`, its entry in the parent, and the `..` of each subdirectory.
    fn repair_nlinks(&self) {
        let (type_, size) = {
            let d = self.disk_inode.read();
            (d.type_, d.size as usize)
        };
        let mut links = 1;
        if type_ == FileType::Dir {
            links = 2;
            for slot in 2..size / DIRENT_SIZE {
                let Ok(entry) = self.read_direntry(slot) else {
                    continue;
                };
                let child = entry.id as usize;
                if child == self.id || child >= self.fs.free_map.read().len() {
                    continue;
                }
                if let Ok(d) = self.fs.device.load_struct::<DiskINode>(child) {
                    if d.type_ == FileType::Dir {
                        links += 1;
                    }
                }
            }
        }
        warn!(
            "sfs: inode {} ({:?}) is named but had no links on disk; repaired to {}",
            self.id, type_, links
        );
        let mut d = self.disk_inode.write();
        d.nlinks = links;
        self.write_through(&mut d);
    }
    /// Write the inode to its block now. A failure leaves it dirty, so the
    /// next `sync_all` tries again.
    fn write_through(&self, disk_inode: &mut Dirty<DiskINode>) {
        if self
            .fs
            .device
            .write_block(self.id, 0, disk_inode.as_buf())
            .is_ok()
        {
            disk_inode.sync();
        }
    }

    pub fn link_inodeimpl(&self, name: &str, other: &Arc<INodeImpl>) -> vfs::Result<()> {
        let _namespace = self.fs.namespace.write();
        check_entry_name(name)?;
        let info = self.metadata()?;
        if info.type_ != vfs::FileType::Dir {
            return Err(FsError::NotDir);
        }
        if info.nlinks == 0 {
            return Err(FsError::DirRemoved);
        }
        if self.get_file_inode_id(name).is_some() {
            return Err(FsError::EntryExist);
        }
        let child = other;
        if !Arc::ptr_eq(&self.fs, &child.fs) {
            return Err(FsError::NotSameFs);
        }
        if child.metadata()?.type_ == vfs::FileType::Dir {
            return Err(FsError::IsDir);
        }
        // Through `append_direntry` like `link`: this grew the directory by
        // a whole block for one entry, which left `size / DIRENT_SIZE`
        // counting fifteen slots of whatever the new block held.
        child.nlinks_inc();
        if let Err(e) = self.append_direntry(&DiskEntry {
            id: child.id as u32,
            name: Str256::from(name),
        }) {
            child.nlinks_dec();
            return Err(e);
        }
        Ok(())
    }
}

impl vfs::INode for INodeImpl {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> vfs::Result<usize> {
        match self.disk_inode.read().type_ {
            FileType::File => self._read_at(offset, buf),
            FileType::SymLink => self._read_at(offset, buf),
            FileType::CharDevice => {
                let device_inodes = self.fs.device_inodes.read();
                let device_inode = device_inodes.get(&self.device_inode_id);
                match device_inode {
                    Some(device) => device.read_at(offset, buf),
                    None => Err(FsError::DeviceError),
                }
            }
            _ => Err(FsError::NotFile),
        }
    }
    fn write_at(&self, offset: usize, buf: &[u8]) -> vfs::Result<usize> {
        let DiskINode { type_, size, .. } = **self.disk_inode.read();
        match type_ {
            FileType::File | FileType::SymLink => {
                let end_offset = offset + buf.len();
                if (size as usize) < end_offset {
                    self._grow_to(end_offset)?;
                }
                self._write_at(offset, buf)
            }
            FileType::CharDevice => {
                let device_inodes = self.fs.device_inodes.write();
                let device_inode = device_inodes.get(&self.device_inode_id);
                match device_inode {
                    Some(device) => device.write_at(offset, buf),
                    None => Err(FsError::DeviceError),
                }
            }
            _ => Err(FsError::NotFile),
        }
    }
    fn poll(&self) -> vfs::Result<vfs::PollStatus> {
        Ok(vfs::PollStatus {
            read: true,
            write: true,
            error: false,
            hangup: false,
        })
    }
    /// the size returned here is logical size(entry num for directory), not the disk space used.
    fn metadata(&self) -> vfs::Result<vfs::Metadata> {
        let disk_inode = self.disk_inode.read();
        let (mode, uid, gid) = disk_inode.owner();
        Ok(vfs::Metadata {
            dev: self.fs.dev,
            inode: self.id,
            size: match disk_inode.type_ {
                FileType::File | FileType::SymLink => disk_inode.size as usize,
                FileType::Dir => disk_inode.size as usize,
                FileType::CharDevice => 0,
                FileType::BlockDevice => 0,
                _ => panic!("Unknown file type"),
            },
            mode: mode as u16,
            type_: vfs::FileType::from(disk_inode.type_),
            blocks: disk_inode.blocks as usize,
            atime: disk_inode.atime,
            mtime: disk_inode.mtime,
            ctime: disk_inode.ctime,
            nlinks: disk_inode.nlinks as usize,
            uid: uid as usize,
            gid: gid as usize,
            blk_size: BLKSIZE,
            rdev: self.device_inode_id,
        })
    }
    fn set_metadata(&self, metadata: &vfs::Metadata) -> vfs::Result<()> {
        let mut disk_inode = self.disk_inode.write();
        disk_inode.atime = metadata.atime;
        disk_inode.mtime = metadata.mtime;
        disk_inode.ctime = metadata.ctime;
        // `chmod`/`chown` used to stop here: the call succeeded and nothing
        // was kept, so every file of the live root stayed 0777 root.
        disk_inode.set_owner(
            metadata.mode as u32,
            metadata.uid as u32,
            metadata.gid as u32,
        );
        Ok(())
    }
    fn sync_all(&self) -> vfs::Result<()> {
        let mut disk_inode = self.disk_inode.write();
        if disk_inode.dirty() {
            self.fs
                .device
                .write_block(self.id, 0, disk_inode.as_buf())?;
            disk_inode.sync();
        }
        Ok(())
    }
    fn sync_data(&self) -> vfs::Result<()> {
        self.sync_all()
    }
    fn resize(&self, len: usize) -> vfs::Result<()> {
        if self.disk_inode.read().type_ != FileType::File
            && self.disk_inode.read().type_ != FileType::SymLink
        {
            return Err(FsError::NotFile);
        }
        self._resize(len)
    }
    fn create2(
        &self,
        name: &str,
        type_: vfs::FileType,
        mode: u32,
        data: usize,
    ) -> vfs::Result<Arc<dyn vfs::INode>> {
        let _namespace = self.fs.namespace.write();
        check_entry_name(name)?;
        let info = self.metadata()?;
        if info.type_ != vfs::FileType::Dir {
            return Err(FsError::NotDir);
        }
        if info.nlinks == 0 {
            return Err(FsError::DirRemoved);
        }

        // Ensure the name is not exist
        if self.get_file_inode_id(name).is_some() {
            return Err(FsError::EntryExist);
        }

        // Create new INode
        let inode = match type_ {
            vfs::FileType::File => self.fs.new_inode_file()?,
            vfs::FileType::SymLink => self.fs.new_inode_symlink()?,
            vfs::FileType::Dir => self.fs.new_inode_dir(self.id)?,
            vfs::FileType::CharDevice => self.fs.new_inode_chardevice(data)?,
            _ => return Err(vfs::FsError::InvalidParam),
        };

        // The mode asked for, owned by root until the caller says otherwise
        // (`set_metadata`, which is how the kernel gives it to its creator).
        inode.disk_inode.write().set_owner(mode, 0, 0);
        // Count the links before the entry exists (see `nlinks_inc`).
        inode.nlinks_inc();
        if type_ == vfs::FileType::Dir {
            inode.nlinks_inc(); //for .
            self.nlinks_inc(); //for ..
        }
        // Write new entry
        if let Err(e) = self.append_direntry(&DiskEntry {
            id: inode.id as u32,
            name: Str256::from(name),
        }) {
            // Nothing names it: back to no links, so its `Drop` frees it.
            inode.disk_inode.write().nlinks = 0;
            if type_ == vfs::FileType::Dir {
                self.nlinks_dec();
            }
            return Err(e);
        }

        Ok(inode)
    }

    fn link(&self, name: &str, other: &Arc<dyn INode>) -> vfs::Result<()> {
        let _namespace = self.fs.namespace.write();
        check_entry_name(name)?;
        let info = self.metadata()?;
        if info.type_ != vfs::FileType::Dir {
            return Err(FsError::NotDir);
        }
        if info.nlinks == 0 {
            return Err(FsError::DirRemoved);
        }
        if self.get_file_inode_id(name).is_some() {
            return Err(FsError::EntryExist);
        }
        let child = other
            .downcast_ref::<INodeImpl>()
            .ok_or(FsError::NotSameFs)?;
        if !Arc::ptr_eq(&self.fs, &child.fs) {
            return Err(FsError::NotSameFs);
        }
        if child.metadata()?.type_ == vfs::FileType::Dir {
            return Err(FsError::IsDir);
        }
        child.nlinks_inc();
        if let Err(e) = self.append_direntry(&DiskEntry {
            id: child.id as u32,
            name: Str256::from(name),
        }) {
            child.nlinks_dec();
            return Err(e);
        }
        Ok(())
    }
    fn unlink(&self, name: &str) -> vfs::Result<()> {
        let _namespace = self.fs.namespace.write();
        let info = self.metadata()?;
        if info.type_ != vfs::FileType::Dir {
            return Err(FsError::NotDir);
        }
        if info.nlinks == 0 {
            return Err(FsError::DirRemoved);
        }
        if name == "." {
            return Err(FsError::IsDir);
        }
        if name == ".." {
            return Err(FsError::IsDir);
        }

        let (inode_id, entry_id) = self
            .get_file_inode_and_entry_id(name)
            .ok_or(FsError::EntryNotFound)?;
        let inode = self.fs.get_inode(inode_id);

        let type_ = inode.disk_inode.read().type_;
        if type_ == FileType::Dir {
            // only . and ..
            if inode.disk_inode.read().size as usize / DIRENT_SIZE > 2 {
                return Err(FsError::DirNotEmpty);
            }
        }
        // The entry goes first, then the links it counted (see `nlinks_inc`).
        self.remove_direntry(entry_id)?;
        inode.nlinks_dec();
        if type_ == FileType::Dir {
            inode.nlinks_dec(); //for .
            self.nlinks_dec(); //for ..
        }

        Ok(())
    }
    fn move_(&self, old_name: &str, target: &Arc<dyn INode>, new_name: &str) -> vfs::Result<()> {
        let _namespace = self.fs.namespace.write();
        check_entry_name(new_name)?;
        if new_name == "." || new_name == ".." {
            return Err(FsError::InvalidParam);
        }
        let info = self.metadata()?;
        if info.type_ != vfs::FileType::Dir {
            return Err(FsError::NotDir);
        }
        if info.nlinks == 0 {
            return Err(FsError::DirRemoved);
        }
        if old_name == "." {
            return Err(FsError::IsDir);
        }
        if old_name == ".." {
            return Err(FsError::IsDir);
        }

        let dest = target
            .downcast_ref::<INodeImpl>()
            .ok_or(FsError::NotSameFs)?;
        let dest_info = dest.metadata()?;
        if !Arc::ptr_eq(&self.fs, &dest.fs) {
            return Err(FsError::NotSameFs);
        }
        if dest_info.type_ != vfs::FileType::Dir {
            return Err(FsError::NotDir);
        }
        if dest_info.nlinks == 0 {
            return Err(FsError::DirRemoved);
        }
        let (inode_id, entry_id) = self
            .get_file_inode_and_entry_id(old_name)
            .ok_or(FsError::EntryNotFound)?;
        let inode = self.fs.get_inode(inode_id);
        let source_type = inode.metadata()?.type_;
        if source_type == vfs::FileType::Dir && info.inode != dest_info.inode {
            let mut ancestor = dest.id;
            for _ in 0..self.fs.super_block.read().blocks {
                if ancestor == inode_id {
                    return Err(FsError::InvalidParam);
                }
                let parent = self.fs.get_inode(ancestor).read_direntry(1)?.id as INodeId;
                if parent == ancestor {
                    break;
                }
                ancestor = parent;
            }
            if ancestor != BLKN_ROOT {
                return Err(FsError::InvalidParam);
            }
        }
        let replaced = dest.get_file_inode_and_entry_id(new_name);
        if replaced.is_some_and(|(id, _)| id == inode_id) {
            return Ok(());
        }
        if let Some((replaced_id, _)) = replaced {
            let replaced_inode = self.fs.get_inode(replaced_id);
            let replaced_type = replaced_inode.metadata()?.type_;
            if (source_type == vfs::FileType::Dir) != (replaced_type == vfs::FileType::Dir) {
                return Err(if source_type == vfs::FileType::Dir {
                    FsError::NotDir
                } else {
                    FsError::IsDir
                });
            }
            if replaced_type == vfs::FileType::Dir
                && replaced_inode.disk_inode.read().size as usize / DIRENT_SIZE > 2
            {
                return Err(FsError::DirNotEmpty);
            }
        }
        let new_entry = DiskEntry {
            id: inode_id as u32,
            name: Str256::from(new_name),
        };
        // A directory changing parents: its ".." will name `dest`, so `dest`
        // counts it before any entry changes, and `self` stops counting it
        // only once it is gone from there (see `nlinks_inc`).
        let reparent = info.inode != dest_info.inode && source_type == vfs::FileType::Dir;
        if reparent {
            dest.nlinks_inc();
        }
        let named = if let Some((_, replaced_entry)) = replaced {
            // Replace the destination entry in place before removing the source:
            // deleting it first can swap the source's entry into its slot.
            dest.write_direntry(replaced_entry, &new_entry)
        } else if info.inode == dest_info.inode {
            // rename: in place modify name
            self.write_direntry(entry_id, &new_entry)
        } else {
            // move
            dest.append_direntry(&new_entry)
        };
        if let Err(e) = named {
            if reparent {
                dest.nlinks_dec();
            }
            return Err(e);
        }
        if let Some((replaced_id, _)) = replaced {
            self.remove_direntry(entry_id)?;
            let replaced_inode = self.fs.get_inode(replaced_id);
            replaced_inode.nlinks_dec();
            if source_type == vfs::FileType::Dir {
                replaced_inode.nlinks_dec(); // "."
                dest.nlinks_dec(); // replaced directory's ".."
            }
        } else if info.inode != dest_info.inode {
            self.remove_direntry(entry_id)?;
        }
        if reparent {
            inode.write_direntry(
                1,
                &DiskEntry {
                    id: dest.id as u32,
                    name: Str256::from(".."),
                },
            )?;
            self.nlinks_dec();
        }
        Ok(())
    }
    fn find(&self, name: &str) -> vfs::Result<Arc<dyn vfs::INode>> {
        let info = self.metadata()?;
        if info.type_ != vfs::FileType::Dir {
            return Err(FsError::NotDir);
        }
        let _namespace = self.fs.namespace.read();
        if name == ".." && self.removed() {
            return Err(FsError::EntryNotFound);
        }
        let inode_id = self.get_file_inode_id(name).ok_or(FsError::EntryNotFound)?;
        Ok(self.fs.get_inode(inode_id))
    }
    fn get_entry(&self, id: usize) -> vfs::Result<String> {
        if self.disk_inode.read().type_ != FileType::Dir {
            return Err(FsError::NotDir);
        }
        if self.removed() || id >= self.disk_inode.read().size as usize / DIRENT_SIZE {
            return Err(FsError::EntryNotFound);
        };
        let entry = self.read_direntry(id)?;
        Ok(String::from(entry.name.as_ref()))
    }

    fn get_entry_with_metadata(&self, id: usize) -> vfs::Result<(Metadata, String)> {
        if self.disk_inode.read().type_ != FileType::Dir {
            return Err(FsError::NotDir);
        }
        let _namespace = self.fs.namespace.read();
        if self.removed() || id >= self.disk_inode.read().size as usize / DIRENT_SIZE {
            return Err(FsError::EntryNotFound);
        };
        let entry = self.read_direntry(id)?;
        Ok((
            self.fs.get_inode(entry.id as usize).metadata()?,
            String::from(entry.name.as_ref()),
        ))
    }

    fn io_control(&self, _cmd: u32, _data: usize) -> vfs::Result<usize> {
        if self.metadata().unwrap().type_ != vfs::FileType::CharDevice {
            return Err(FsError::IOCTLError);
        }
        let device_inodes = self.fs.device_inodes.read();
        let device_inode = device_inodes.get(&self.device_inode_id);
        match device_inode {
            Some(x) => x.io_control(_cmd, _data),
            None => {
                warn!("cannot find corresponding device inode in call_inoctl");
                Err(FsError::IOCTLError)
            }
        }
    }
    fn mmap(&self, _area: MMapArea) -> vfs::Result<()> {
        Err(FsError::NotSupported)
    }
    fn fs(&self) -> Arc<dyn vfs::FileSystem> {
        self.fs.clone()
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

impl Drop for INodeImpl {
    /// Auto sync when drop
    fn drop(&mut self) {
        // A drop cannot report an error, and a device error here is not worth
        // the kernel: say so and go on (the data is as lost either way).
        if let Err(e) = self.sync_all() {
            warn!("sfs: inode {} not synced on drop: {:?}", self.id, e);
        }
        if self.disk_inode.read().nlinks == 0 {
            if let Err(e) = self._resize(0) {
                warn!("sfs: inode {} not freed on drop: {:?}", self.id, e);
            }
            self.disk_inode.write().sync();
            self.fs.free_block(self.id);
        } else if let Some(index) = self.dir_index.write().take() {
            let mut parked = self.fs.parked_dir_indexes.lock();
            if parked.len() >= MAX_PARKED_DIR_INDEXES {
                parked.pop_first();
            }
            parked.insert(self.id, index);
        }
        // Only now is the inode on disk final, so only now may `get_inode`
        // load it again: until this entry goes away it waits (see there).
        let mut inodes = self.fs.inodes.write();
        if let Some(w) = inodes.get(&self.id) {
            if core::ptr::eq(w.as_ptr(), self) {
                inodes.remove(&self.id);
            }
        }
    }
}

/// filesystem for sfs
///
/// ## 内部可变性
/// 为了方便协调外部及INode对SFS的访问，并为日后并行化做准备，
/// 将SFS设置为内部可变，即对外接口全部是&self，struct的全部field用RwLock包起来
/// 这样其内部各field均可独立访问
/// Directory indexes kept for dropped `INodeImpl`s; the oldest inode id goes
/// first past this. A few hundred directories is every directory a typical
/// root has, at a few tens of bytes per name.
const MAX_PARKED_DIR_INDEXES: usize = 256;

pub struct SimpleFileSystem {
    /// on-disk superblock
    super_block: RwLock<Dirty<SuperBlock>>,
    /// blocks in use are mared 0
    free_map: RwLock<Dirty<BitVec<Lsb0, u8>>>,
    /// inode list
    inodes: RwLock<BTreeMap<INodeId, Weak<INodeImpl>>>,
    /// Name indexes of directories whose `INodeImpl` was dropped, by inode.
    /// Nothing keeps a directory's `INodeImpl` alive between two path walks
    /// once the path cache is invalidated, so an index that lived only in
    /// the `INodeImpl` was rebuilt -- the whole directory read and parsed --
    /// on nearly every cold lookup, which cost more than the scan it
    /// replaced. `Drop` parks it here and the next load takes it back; the
    /// two cannot overlap, since `get_inode` waits for a `Drop` in progress.
    parked_dir_indexes: Mutex<BTreeMap<INodeId, BTreeMap<String, usize>>>,
    /// device
    device: Arc<dyn Device>,
    /// What every inode of it reports as `st_dev`: [`vfs::anon_dev`], since
    /// the device under it is a memory buffer or a disk this tree gives no
    /// number of its own.
    dev: usize,
    /// Pointer to self, used by INodes
    self_ptr: Weak<SimpleFileSystem>,
    /// device inode
    device_inodes: RwLock<BTreeMap<usize, Arc<DeviceINode>>>,
    /// Held across every change to a directory's entries, from the lookup
    /// that decides a name is free (or is there) to the change that relies
    /// on it.
    ///
    /// Without it two of them could both look before either changed
    /// anything. Two `mkdir` of one name both found it free and both
    /// appended an entry, so both callers "got" the directory; two `rmdir`
    /// of one directory both found it and both took its links away, and the
    /// second `nlinks_dec` failed its `nlinks > 0` assertion -- a kernel
    /// panic. The boot scripts that run at once and serialize on `mkdir
    /// "$ENVF.lock"` do exactly that, and it is how the riscv64 libc test
    /// job died while init was starting.
    ///
    /// One lock for the whole filesystem rather than one per directory: a
    /// `move_` changes two directories, and a filesystem-wide lock needs no
    /// order to take them in.
    ///
    /// Lookups take it for reading. They used to take nothing, and a lookup
    /// that read a directory entry just before `unlink` removed it then
    /// called `get_inode` on an inode whose last `Arc` was already being
    /// dropped: the `Weak` no longer upgraded, so the inode was loaded again
    /// from disk, and when that second copy dropped it freed the inode's
    /// blocks a second time (`!free_map[block_id]` from `Drop`). A reader
    /// could also see `remove_direntry` half way through moving the last
    /// entry into the hole.
    namespace: RwLock<()>,
}

impl SimpleFileSystem {
    /// Load SFS from device
    pub fn open(device: Arc<dyn Device>) -> vfs::Result<Arc<Self>> {
        let super_block = device.load_struct::<SuperBlock>(BLKN_SUPER)?;
        if !super_block.check() {
            return Err(FsError::WrongFs);
        }
        let mut freemap_disk = vec![0u8; BLKSIZE * super_block.freemap_blocks as usize];
        for i in 0..super_block.freemap_blocks as usize {
            device.read_block(
                BLKN_FREEMAP + i,
                0,
                &mut freemap_disk[i * BLKSIZE..(i + 1) * BLKSIZE],
            )?;
        }

        let mut super_block = super_block;
        let mut free_map = BitVec::from_vec(freemap_disk);
        fence_missing_blocks(&*device, &mut super_block, &mut free_map);

        Ok(SimpleFileSystem {
            super_block: RwLock::new(Dirty::new(super_block)),
            free_map: RwLock::new(Dirty::new(free_map)),
            inodes: RwLock::new(BTreeMap::new()),
            parked_dir_indexes: Mutex::new(BTreeMap::new()),
            device,
            dev: vfs::anon_dev(),
            self_ptr: Weak::default(),
            device_inodes: RwLock::new(BTreeMap::new()),
            namespace: RwLock::new(()),
        }
        .wrap())
    }
    /// Create a new SFS on blank disk
    pub fn create(device: Arc<dyn Device>, space: usize) -> vfs::Result<Arc<Self>> {
        // Round DOWN: a block that only partly fits in `space` is not on the
        // device, and a filesystem that hands it out panicked (now: EIO) on
        // the write that reached it instead of saying ENOSPC.
        let blocks = space / BLKSIZE;
        let freemap_blocks = (space + BLKBITS * BLKSIZE - 1) / BLKBITS / BLKSIZE;
        assert!(blocks >= 16, "space too small");

        let super_block = SuperBlock {
            magic: MAGIC,
            blocks: blocks as u32,
            unused_blocks: (blocks - BLKN_FREEMAP - freemap_blocks) as u32,
            info: Str32::from(DEFAULT_INFO),
            freemap_blocks: freemap_blocks as u32,
        };
        let free_map = {
            let mut bitset = BitVec::with_capacity(freemap_blocks * BLKBITS);
            bitset.extend(core::iter::repeat(false).take(freemap_blocks * BLKBITS));
            for i in (BLKN_FREEMAP + freemap_blocks)..blocks {
                bitset.set(i, true);
            }
            bitset
        };

        let sfs = SimpleFileSystem {
            super_block: RwLock::new(Dirty::new_dirty(super_block)),
            free_map: RwLock::new(Dirty::new_dirty(free_map)),
            inodes: RwLock::new(BTreeMap::new()),
            parked_dir_indexes: Mutex::new(BTreeMap::new()),
            device,
            dev: vfs::anon_dev(),
            self_ptr: Weak::default(),
            device_inodes: RwLock::new(BTreeMap::new()),
            namespace: RwLock::new(()),
        }
        .wrap();

        // Init root INode
        let root = sfs._new_inode(BLKN_ROOT, Dirty::new_dirty(DiskINode::new_dir()));
        root.init_direntry(BLKN_ROOT)?;
        root.nlinks_inc(); //for .
        root.nlinks_inc(); //for ..(root's parent is itself)
        root.sync_all()?;

        Ok(sfs)
    }
    /// Wrap pure SimpleFileSystem with Arc
    /// Used in constructors
    fn wrap(self) -> Arc<Self> {
        // Create an Arc, make a Weak from it, then put it into the struct.
        // It's a little tricky.
        let fs = Arc::new(self);
        let weak = Arc::downgrade(&fs);
        let ptr = Arc::into_raw(fs) as *mut Self;
        unsafe {
            (*ptr).self_ptr = weak;
        }
        unsafe { Arc::from_raw(ptr) }
    }

    /// Persist the one freemap block that covers `block_id`, and the super
    /// block's free-block count with it.
    ///
    /// Write-ahead, and the reason is that SFS is only half a write-back
    /// filesystem: an inode and the directory entry that names it go straight
    /// to the device through `sync_all`, while the bitmap that says the inode's
    /// block is taken stayed in RAM until someone called
    /// [`vfs::FileSystem::sync`] -- which nothing in the kernel's boot path
    /// does. Anything created on an SFS root therefore left the image with a
    /// directory entry pointing at a block the bitmap still called free, and
    /// the next boot to look that name up died in `get_inode`'s
    /// `assert!(!self.free_map.read()[id])`.
    ///
    /// That is what `Linux Other Test Baremetal (aarch64)` was reporting: QEMU
    /// hands aarch64 the live `aarch64.img` as a raw read-write drive, so
    /// `create_root_fs`'s two `mkdir`s for the `/var/cache/apk` mount point
    /// were written back into the image, and every run after the first one
    /// panicked before reaching its test case.
    ///
    /// Ordering the bitmap first leaves the opposite failure on a crash: a
    /// block marked taken that nothing references. That leaks space, which is
    /// recoverable and harmless, where the other way round is corruption.
    ///
    /// The inode itself is the third link in the same chain, and the
    /// `new_inode_*` constructors write it for the same reason: it used to
    /// reach the device only from `INodeImpl::drop`, so an inode the kernel
    /// keeps alive forever -- a mount point, say -- stayed all zeroes on disk
    /// under a directory entry that named it, and the next mount read
    /// `FileType::Invalid` out of it and panicked with "Unknown file type".
    ///
    /// Best effort: a device that refuses the write leaves the filesystem
    /// exactly as before, usable in RAM, and `sync` will try again.
    fn sync_freemap_block(&self, free_map: &BitVec<Lsb0, u8>, block_id: BlockId) {
        let i = block_id / BLKBITS;
        let data = free_map.as_buf();
        let (start, end) = (i * BLKSIZE, (i + 1) * BLKSIZE);
        if end > data.len() {
            return;
        }
        if self
            .device
            .write_at(BLKSIZE * (BLKN_FREEMAP + i), &data[start..end])
            .is_err()
        {
            return;
        }
        let super_block = self.super_block.read();
        let _ = self
            .device
            .write_at(BLKSIZE * BLKN_SUPER, super_block.as_buf());
    }
    /// Allocate a block, return block id
    fn alloc_block(&self) -> Option<usize> {
        let mut free_map = self.free_map.write();
        let id = free_map.alloc();
        if let Some(block_id) = id {
            {
                let mut super_block = self.super_block.write();
                if super_block.unused_blocks == 0 {
                    free_map.set(block_id, true);
                    return None;
                }
                super_block.unused_blocks -= 1; // will not underflow
            }
            self.sync_freemap_block(&free_map, block_id);
            trace!("alloc block {:#x}", block_id);
        } else {
            trace!("SFS out of space: {:?}", self.super_block.read());
            return None;
        }
        id
    }
    /// Free a block
    fn free_block(&self, block_id: usize) {
        let mut free_map = self.free_map.write();
        assert!(!free_map[block_id]);
        free_map.set(block_id, true);
        // Deliberately NOT written through, unlike `alloc_block`. Freeing is
        // the other direction: the bitmap may only say "free" once nothing
        // references the block any more, and this runs while the directory
        // entry that named the inode may still be on the device. Leaving the
        // block marked taken on disk leaks it until the next `sync`, which is
        // the recoverable failure; publishing the free bit early is the
        // corruption `sync_freemap_block` exists to prevent.
        self.super_block.write().unused_blocks += 1;
        trace!("free block {:#x}", block_id);
    }

    pub fn new_device_inode(&self, device_inode_id: usize, device_inode: Arc<DeviceINode>) {
        self.device_inodes
            .write()
            .insert(device_inode_id, device_inode);
    }

    /// Create a new INode struct, then insert it to self.inodes
    /// Private used for load or create INode
    fn _new_inode(&self, id: INodeId, disk_inode: Dirty<DiskINode>) -> Arc<INodeImpl> {
        self.parked_dir_indexes.lock().remove(&id);
        let device_inode_id = disk_inode.device_inode_id;
        let inode = Arc::new(INodeImpl {
            id,
            disk_inode: RwLock::new(disk_inode),
            fs: self.self_ptr.upgrade().unwrap(),
            device_inode_id,
            resize_lock: Mutex::new(()),
            dir_index: RwLock::new(None),
        });
        self.inodes.write().insert(id, Arc::downgrade(&inode));
        inode
    }

    /// Get inode by id. Load if not in memory.
    /// ** Must ensure it's a valid INode **
    fn get_inode(&self, id: INodeId) -> Arc<INodeImpl> {
        assert!(!self.free_map.read()[id]);

        // In the BTreeSet and not weak.
        if let Some(inode) = self.inodes.read().get(&id) {
            if let Some(inode) = inode.upgrade() {
                return inode;
            }
        }
        // An entry that no longer upgrades is an INodeImpl whose `Drop` is
        // still running: it has not yet written its final `disk_inode` (and,
        // if unlinked, not yet freed its blocks). Loading the id from disk in
        // that window gave a second copy with stale metadata -- for a fresh
        // file, an inode block never written at all -- and dropping that copy
        // freed blocks twice. `Drop` removes its own entry when it is done.
        loop {
            {
                let inodes = self.inodes.read();
                match inodes.get(&id) {
                    None => break,
                    Some(w) => {
                        if let Some(inode) = w.upgrade() {
                            return inode;
                        }
                    }
                }
            }
            core::hint::spin_loop();
        }
        // Load if not in set, or is weak ref. Re-check under the write lock:
        // two threads that both missed above used to each load their own
        // INodeImpl for the same id, with separate in-memory `disk_inode`
        // copies. Growing one and syncing the other then pointed the on-disk
        // inode at blocks the free map no longer agreed with.
        let mut inodes = self.inodes.write();
        if let Some(w) = inodes.get(&id) {
            if let Some(inode) = w.upgrade() {
                return inode;
            }
            // Started dying since the wait above: wait again.
            drop(inodes);
            return self.get_inode(id);
        }
        let disk_inode = Dirty::new(self.device.load_struct::<DiskINode>(id).unwrap());
        let device_inode_id = disk_inode.device_inode_id;
        let dir_index = self.parked_dir_indexes.lock().remove(&id);
        let inode = Arc::new(INodeImpl {
            id,
            disk_inode: RwLock::new(disk_inode),
            fs: self.self_ptr.upgrade().unwrap(),
            device_inode_id,
            resize_lock: Mutex::new(()),
            dir_index: RwLock::new(dir_index),
        });
        if inode.disk_inode.read().nlinks == 0 {
            inode.repair_nlinks();
        }
        inodes.insert(id, Arc::downgrade(&inode));
        inode
    }
    /// Create a new INode file
    fn new_inode_file(&self) -> vfs::Result<Arc<INodeImpl>> {
        let id = self.alloc_block().ok_or(FsError::NoDeviceSpace)?;
        let disk_inode = Dirty::new_dirty(DiskINode::new_file());
        let inode = self._new_inode(id, disk_inode);
        inode.sync_all()?;
        Ok(inode)
    }
    /// Create a new INode symlink
    fn new_inode_symlink(&self) -> vfs::Result<Arc<INodeImpl>> {
        let id = self.alloc_block().ok_or(FsError::NoDeviceSpace)?;
        let disk_inode = Dirty::new_dirty(DiskINode::new_symlink());
        let inode = self._new_inode(id, disk_inode);
        inode.sync_all()?;
        Ok(inode)
    }
    /// Create a new INode dir
    fn new_inode_dir(&self, parent: INodeId) -> vfs::Result<Arc<INodeImpl>> {
        let id = self.alloc_block().ok_or(FsError::NoDeviceSpace)?;
        let disk_inode = Dirty::new_dirty(DiskINode::new_dir());
        let inode = self._new_inode(id, disk_inode);
        inode.init_direntry(parent)?;
        inode.sync_all()?;
        Ok(inode)
    }
    /// Create a new INode chardevice
    pub fn new_inode_chardevice(&self, device_inode_id: usize) -> vfs::Result<Arc<INodeImpl>> {
        let id = self.alloc_block().ok_or(FsError::NoDeviceSpace)?;
        let disk_inode = Dirty::new_dirty(DiskINode::new_chardevice(device_inode_id));
        let new_inode = self._new_inode(id, disk_inode);
        new_inode.sync_all()?;
        Ok(new_inode)
    }
}

impl vfs::FileSystem for SimpleFileSystem {
    /// Write back super block if dirty
    fn sync(&self) -> vfs::Result<()> {
        // order is important, see issue #18
        let mut free_map = self.free_map.write();
        let mut super_block = self.super_block.write();
        if super_block.dirty() {
            self.device
                .write_at(BLKSIZE * BLKN_SUPER, super_block.as_buf())?;
            super_block.sync();
        }
        if free_map.dirty() {
            let data = free_map.as_buf();
            for i in 0..super_block.freemap_blocks as usize {
                self.device.write_at(
                    BLKSIZE * (BLKN_FREEMAP + i),
                    &data[i * BLKSIZE..(i + 1) * BLKSIZE],
                )?;
            }
            free_map.sync();
        }
        // Released before the inodes: dropping the last `Arc` of one of
        // them below runs its `Drop`, which frees blocks (`free_map`) and
        // removes its own `inodes` entry -- both would spin forever on a
        // lock this function still held. (Dead entries are no longer swept
        // here: each `Drop` removes its own, and one still listed is a
        // `Drop` in progress that `get_inode` must see.)
        drop(super_block);
        drop(free_map);
        let live: Vec<Arc<INodeImpl>> = self
            .inodes
            .read()
            .values()
            .filter_map(|w| w.upgrade())
            .collect();
        for inode in live.iter() {
            inode.sync_all()?;
        }
        drop(live);
        self.device.sync()?;
        Ok(())
    }

    fn root_inode(&self) -> Arc<dyn vfs::INode> {
        self.get_inode(BLKN_ROOT)
        // let root = self.get_inode(BLKN_ROOT);
        // root.create("dev", vfs::FileType::Dir, 0).expect("fail to create dev"); // what's mode?
        // return root;
    }

    fn info(&self) -> vfs::FsInfo {
        let sb = self.super_block.read();
        vfs::FsInfo {
            bsize: BLKSIZE,
            frsize: BLKSIZE,
            blocks: sb.blocks as usize,
            bfree: sb.unused_blocks as usize,
            bavail: sb.unused_blocks as usize,
            files: sb.blocks as usize,        // inaccurate
            ffree: sb.unused_blocks as usize, // inaccurate
            namemax: MAX_FNAME_LEN,
            ftype: vfs::EXT4_SUPER_MAGIC,
        }
    }
}

impl Drop for SimpleFileSystem {
    /// Auto sync when drop
    fn drop(&mut self) {
        if let Err(e) = self.sync() {
            warn!("sfs: not synced on drop: {:?}", e);
        }
    }
}

/// Take the blocks the super block counts but a fixed-size device does not
/// hold out of reach.
///
/// Images made before `create` rounded down end with a block that hangs off
/// the end of their image, and an initramfs cut short on its way to memory
/// lacks more. A free block there was handed out like any other and the
/// write that reached it failed; marked taken, it is never handed out, so a
/// full root says ENOSPC. Only a device that states its `capacity` is
/// fenced: a host file grows on write, and its end says nothing.
fn fence_missing_blocks(device: &dyn Device, sb: &mut SuperBlock, free_map: &mut BitVec<Lsb0, u8>) {
    let Some(capacity) = device.capacity() else {
        return;
    };
    let on_device = capacity / BLKSIZE;
    let blocks = (sb.blocks as usize).min(free_map.len());
    if on_device >= blocks {
        return;
    }
    let mut fenced = 0u32;
    for id in on_device..blocks {
        if free_map[id] {
            free_map.set(id, false);
            fenced += 1;
        }
    }
    sb.unused_blocks = sb.unused_blocks.saturating_sub(fenced);
    warn!(
        "sfs: device holds {} of the {} blocks the super block counts; {} free ones fenced off",
        on_device, sb.blocks, fenced
    );
}

trait BitsetAlloc {
    fn alloc(&mut self) -> Option<usize>;
}

impl BitsetAlloc for BitVec<Lsb0, u8> {
    fn alloc(&mut self) -> Option<usize> {
        // TODO: more efficient
        let id = (0..self.len()).find(|&i| self[i]);
        if let Some(id) = id {
            self.set(id, false);
        }
        id
    }
}

impl AsBuf for BitVec<Lsb0, u8> {
    fn as_buf(&self) -> &[u8] {
        self.as_raw_slice()
    }
    fn as_buf_mut(&mut self) -> &mut [u8] {
        self.as_mut_raw_slice()
    }
}

impl AsBuf for [u8; BLKSIZE] {}

impl From<FileType> for vfs::FileType {
    fn from(t: FileType) -> Self {
        match t {
            FileType::File => vfs::FileType::File,
            FileType::SymLink => vfs::FileType::SymLink,
            FileType::Dir => vfs::FileType::Dir,
            FileType::CharDevice => vfs::FileType::CharDevice,
            FileType::BlockDevice => vfs::FileType::BlockDevice,
            _ => panic!("unknown file type"),
        }
    }
}
