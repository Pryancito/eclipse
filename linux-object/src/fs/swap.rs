//! Swap areas: what `swapon(2)` makes of a file or a disk, `/proc/swaps`,
//! and what being one forbids.
//!
//! An area is checked as Linux checks it before it takes one (the
//! `SWAPSPACE2` header at the end of the first page, a version 1 header
//! with room after it, the bad-page list, a file with no hole and no
//! extent it shares with another file), and from then on the file or disk
//! is kept still: a write, a truncate, a `fallocate`, a reflink or dedupe
//! of it, a `copy_file_range` into it and a new writable shared mapping are
//! `ETXTBSY`, a store through a writable shared mapping made before is
//! `SIGBUS`, its unlink is `EPERM`, and a disk that is swap does not mount
//! (`EBUSY`), as a mounted one does not become swap.
//!
//! Pages go out only to a zram device (`super::zram`): an area on one is
//! the swap store reclaim writes to, and counts. An area on a file or any
//! other disk is taken and kept, and nothing is written to it yet: it
//! shows in `/proc/swaps` with 0 used, and `/proc/meminfo` and `sysinfo(2)`
//! leave it out ([`counted_kb`]), since a program that read `SwapFree` as
//! room it can fill (an OOM daemon, a JVM sizing its heap, `free -t`) would
//! be counting memory that is not there.
//!
//! What a file is made of is asked of the filesystem that keeps its
//! extents: btrfs (a `NOCOW` file, `chattr +C`, nothing compressed, inline
//! or shared) and ext4. Any other filesystem (tmpfs, EclipseFS, FAT, NFS,
//! overlay) has no swap file, `EINVAL`, as tmpfs on Linux.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::{AtomicUsize, Ordering};

use lock::Mutex;
#[cfg(test)]
use rcore_fs::vfs::FileSystem;
use rcore_fs::vfs::{FileType, INode, Metadata};

use crate::error::{LxError, LxResult};

/// The page an area is counted in, and the size of its header.
pub const PAGE: usize = 4096;
/// `SWAP_FLAG_PREFER`: the low 15 bits are the area's priority.
pub const SWAP_FLAG_PREFER: usize = 0x8000;
const SWAP_FLAG_PRIO_MASK: usize = 0x7fff;
/// `SWAP_FLAG_DISCARD` and its two refinements.
pub const SWAP_FLAG_DISCARD: usize = 0x10000;
/// Every flag `swapon(2)` knows (`SWAP_FLAGS_VALID`).
pub const SWAP_FLAGS_VALID: usize =
    SWAP_FLAG_PRIO_MASK | SWAP_FLAG_PREFER | 0x10000 | 0x20000 | 0x40000;
/// How many areas there can be at once. Linux takes the top bits of a
/// swap entry for migration (3), poisoned pages (1) and PTE markers (1)
/// out of 32 types: 27, what LTP's `tst_max_swapfiles` counts too without
/// device-private memory. One more is `EPERM`.
pub const MAX_SWAPFILES: usize = 27;
/// Where the `SWAPSPACE2` magic ends: the end of the first page.
const MAGIC: &[u8; 10] = b"SWAPSPACE2";
/// Offset of `struct swap_header_v1_2` in the first page (past the boot
/// block it leaves alone).
const INFO: usize = 1024;
/// Offset of the bad-page list: version, last_page, nr_badpages, a UUID and
/// a volume name (16 bytes each), and 117 words of padding.
const BADPAGES: usize = INFO + 4 + 4 + 4 + 16 + 16 + 117 * 4;
/// `MAX_SWAP_BADPAGES`: as many as fit in the rest of the page.
const MAX_BADPAGES: usize = (PAGE - BADPAGES) / 4;
/// `FS_NOCOW_FL`: a btrfs file written in place, the only kind it swaps on.
const FS_NOCOW_FL: u32 = 0x0080_0000;

/// What an area is, by the identity of what is under it: a disk by its
/// name, a file by its device and inode number (the same for every mount
/// and every open of it).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Key {
    Disk(String),
    File { dev: usize, ino: usize },
}

impl Key {
    /// The key of `inode`, a regular file or a disk: `None` for anything
    /// else, which can be no area.
    pub fn of(inode: &dyn INode) -> Option<Self> {
        if let Some(dev) = inode.downcast_ref::<super::devfs::BlockDev>() {
            return Some(Key::Disk(String::from(dev.disk_name())));
        }
        Self::of_metadata(&inode.metadata().ok()?)
    }

    /// The key of a regular file from its metadata.
    pub fn of_metadata(md: &Metadata) -> Option<Self> {
        (md.type_ == FileType::File).then_some(Key::File {
            dev: md.dev,
            ino: md.inode,
        })
    }
}

/// One area.
struct Area {
    key: Key,
    /// The path it was taken by, as `/proc/swaps` shows it.
    path: String,
    /// Held while it is swap: what the area is on stays.
    _inode: Option<Arc<dyn INode>>,
    partition: bool,
    /// Usable pages: the header's, less the header page and the bad ones.
    pages: usize,
    prio: i32,
    /// `false` while `swapon` is still checking it: a write is refused
    /// already, `/proc/swaps` does not show it yet.
    ready: bool,
    /// Where pages of this area go: a zram device's, or a disk's.
    store: Option<Arc<dyn AreaStore>>,
}

struct Areas {
    list: Vec<Area>,
    /// The priority the last area taken without one got
    /// (`least_priority`): the next one gets one less.
    least: i32,
}

static AREAS: Mutex<Areas> = Mutex::new(Areas {
    list: Vec::new(),
    least: -1,
});
/// How many areas are claimed: the write path asks nothing more while it is
/// 0, which it is on almost every machine.
static CLAIMED: AtomicUsize = AtomicUsize::new(0);

/// Whether anything is swap now: what lets every check below cost one load
/// on a machine with no swap.
#[inline]
pub fn any() -> bool {
    CLAIMED.load(Ordering::Acquire) != 0
}

fn holds(key: &Key) -> bool {
    AREAS.lock().list.iter().any(|a| a.key == *key)
}

/// Whether `inode` is (or is being made) a swap area.
pub fn is_swap(inode: &dyn INode) -> bool {
    any() && Key::of(inode).is_some_and(|k| holds(&k))
}

/// Whether the regular file `md` describes is a swap area: what `unlink`
/// and `rename` refuse with `EPERM` (`may_delete`'s `IS_SWAPFILE`).
pub fn is_swap_file(md: &Metadata) -> bool {
    any() && Key::of_metadata(md).is_some_and(|k| holds(&k))
}

/// Whether the disk named `disk` is a swap area: a mount of it is `EBUSY`.
pub fn is_swap_disk(disk: &str) -> bool {
    any() && holds(&Key::Disk(String::from(disk)))
}

/// `IS_SWAPFILE` for a change of the file's bytes or size (a write, a
/// truncate, a `fallocate`, a reflink or dedupe, a writable shared
/// mapping): `ETXTBSY` while it is swap.
#[inline]
pub fn deny_change(inode: &dyn INode) -> LxResult<()> {
    if is_swap(inode) {
        Err(LxError::ETXTBSY)
    } else {
        Ok(())
    }
}

/// The header of an area, as read from its first page.
#[derive(Debug, PartialEq, Eq)]
pub struct Header {
    /// `last_page`: the last page the area may use.
    pub last_page: usize,
    /// The bad pages, each one between 1 and `last_page`.
    pub bad: Vec<usize>,
}

/// `read_swap_header`: the first page of an area, checked. Any fault is
/// `EINVAL`: no magic (or the old `SWAP-SPACE` one), a version that is not
/// 1 in either byte order, no page past the header, too many bad pages or
/// one out of range.
pub fn parse_header(page: &[u8]) -> LxResult<Header> {
    if page.len() < PAGE || &page[PAGE - MAGIC.len()..PAGE] != MAGIC {
        return Err(LxError::EINVAL);
    }
    let word = |at: usize| u32::from_ne_bytes([page[at], page[at + 1], page[at + 2], page[at + 3]]);
    // A header written on a machine of the other byte order says so in its
    // version: every word is read swapped.
    let swapped = match word(INFO) {
        1 => false,
        v if v.swap_bytes() == 1 => true,
        _ => return Err(LxError::EINVAL),
    };
    let get = |at: usize| {
        let w = word(at);
        (if swapped { w.swap_bytes() } else { w }) as usize
    };
    let last_page = get(INFO + 4);
    let nr_bad = get(INFO + 8);
    if last_page == 0 || nr_bad > MAX_BADPAGES {
        return Err(LxError::EINVAL);
    }
    let mut bad = Vec::new();
    bad.try_reserve_exact(nr_bad).map_err(|_| LxError::ENOMEM)?;
    for i in 0..nr_bad {
        let page_nr = get(BADPAGES + 4 * i);
        if page_nr == 0 || page_nr > last_page {
            return Err(LxError::EINVAL);
        }
        bad.push(page_nr);
    }
    bad.sort_unstable();
    bad.dedup();
    Ok(Header { last_page, bad })
}

/// The pages an area with `header` gives, on something `size` bytes long:
/// the header's pages less the header page itself and the bad ones.
/// `EINVAL` when the area is shorter than its header says ("swap area
/// shorter than signature indicates") or no good page is left ("empty
/// swap-file").
pub fn usable_pages(header: &Header, size: usize) -> LxResult<usize> {
    let max = header.last_page + 1;
    if size / PAGE < max {
        return Err(LxError::EINVAL);
    }
    let good = max - 1 - header.bad.len();
    if good == 0 {
        return Err(LxError::EINVAL);
    }
    Ok(good)
}

/// Whether the extents `(logical, length, kind)` cover `[0, end)` with no
/// gap, and none of them is of a kind an area cannot be on.
pub fn extents_cover(mut extents: Vec<(u64, u64, bool)>, end: u64) -> bool {
    extents.sort_unstable_by_key(|e| e.0);
    let mut at = 0u64;
    for (logical, length, ok) in extents {
        if at >= end {
            break;
        }
        if logical > at || !ok {
            return false;
        }
        at = at.max(logical.saturating_add(length));
    }
    at >= end
}

/// `swap_activate`: whether the regular file `inode`, `size` bytes long,
/// can be an area. Its bytes are on the disk once this is asked (the cache
/// was flushed and the filesystem's buffer with it).
fn file_can_swap(inode: &Arc<dyn INode>, size: u64) -> LxResult<()> {
    if let Some(node) = super::btrfs_mount::btrfs_inode_of(inode) {
        // `btrfs_swap_activate`: written in place, never compressed, inline
        // or shared, and no hole. Preallocated room is fine.
        if inode.fs_flags().is_none_or(|f| f & FS_NOCOW_FL == 0) {
            return Err(LxError::EINVAL);
        }
        let (extents, pending) = node.mapped_extents(0, size, true)?;
        if pending.is_some() {
            return Err(LxError::EINVAL);
        }
        let kinds = extents
            .iter()
            .map(|e| (e.logical, e.length, !(e.inline || e.compressed || e.shared)))
            .collect();
        return if extents_cover(kinds, size) {
            Ok(())
        } else {
            Err(LxError::EINVAL)
        };
    }
    if let Some(found) = super::ext4_mount::ext4_extents(inode, 0, size) {
        let kinds = found?
            .into_iter()
            .map(|(l, _, n, _)| (l, n, true))
            .collect();
        return if extents_cover(kinds, size) {
            Ok(())
        } else {
            Err(LxError::EINVAL)
        };
    }
    Err(LxError::EINVAL)
}

/// A claim on an area being checked: let go (and the area with it) unless
/// it is [`commit`](Claim::commit)ted.
struct Claim {
    key: Key,
    done: bool,
}

impl Claim {
    fn take(key: Key, path: String, inode: Arc<dyn INode>, partition: bool) -> LxResult<Self> {
        let mut areas = AREAS.lock();
        if areas.list.iter().any(|a| a.key == key) {
            return Err(LxError::EBUSY);
        }
        if areas.list.len() >= MAX_SWAPFILES {
            return Err(LxError::EPERM);
        }
        areas.list.try_reserve(1).map_err(|_| LxError::ENOMEM)?;
        areas.list.push(Area {
            key: key.clone(),
            path,
            _inode: Some(inode),
            partition,
            pages: 0,
            prio: 0,
            ready: false,
            store: None,
        });
        CLAIMED.fetch_add(1, Ordering::AcqRel);
        Ok(Claim { key, done: false })
    }

    fn commit(mut self, pages: usize, flags: usize, store: Option<Arc<dyn AreaStore>>) {
        let mut areas = AREAS.lock();
        let prio = if flags & SWAP_FLAG_PREFER != 0 {
            (flags & SWAP_FLAG_PRIO_MASK) as i32
        } else {
            areas.least -= 1;
            areas.least
        };
        if let Some(a) = areas.list.iter_mut().find(|a| a.key == self.key) {
            a.pages = pages;
            a.prio = prio;
            a.ready = true;
            // The first area that can take pages is where they go.
            if let Some(store) = &store {
                if zircon_object::vm::swap::store().is_none() {
                    zircon_object::vm::swap::set_store(Some(store.clone()));
                }
            }
            a.store = store;
        }
        self.done = true;
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let gone = {
            let mut areas = AREAS.lock();
            let at = areas.list.iter().position(|a| a.key == self.key);
            at.map(|i| areas.list.remove(i))
        };
        if gone.is_some() {
            CLAIMED.fetch_sub(1, Ordering::AcqRel);
        }
        // The inode it held goes here, with no lock held.
        drop(gone);
    }
}

/// `swapon(2)` of `inode`, reached by `path`, once the caller and the flags
/// passed: the area is checked and taken. `EINVAL` for something that
/// is neither a regular file nor a disk, or one that is no area; `EBUSY`
/// for one that is swap already or a mounted disk; `EPERM` past
/// [`MAX_SWAPFILES`]; `EROFS` for a file on a read-only mount.
pub fn activate(inode: Arc<dyn INode>, path: String, flags: usize) -> LxResult<()> {
    let md = inode.metadata()?;
    let partition = match md.type_ {
        FileType::File => false,
        FileType::BlockDevice => true,
        _ => return Err(LxError::EINVAL),
    };
    let key = Key::of(&*inode).ok_or(LxError::EINVAL)?;
    if partition {
        // `claim_swapfile`: the disk is opened exclusively, which a mount
        // of it holds.
        if let Key::Disk(name) = &key {
            if super::mount_ops::disk_is_mounted(name) {
                return Err(LxError::EBUSY);
            }
        }
    } else if super::path_is_read_only(&path) {
        // The open for writing `swapon` makes.
        return Err(LxError::EROFS);
    }
    // From here every change to it is refused (`ETXTBSY`): what is checked
    // below is what stays.
    let claim = Claim::take(key, path, inode.clone(), partition)?;
    let size = md.size;
    // What was stored through a shared mapping goes to the file first, and
    // a further store through one faults (and is `SIGBUS`).
    if size > 0 {
        super::file::cache_flush(&inode, 0, size);
    }
    if let Some(vmo) = super::file::cache_vmo_of(&inode) {
        vmo.remove_write_all();
    }
    if size < PAGE {
        return Err(LxError::EINVAL);
    }
    let mut page = alloc::vec![0u8; PAGE];
    let mut done = 0;
    while done < PAGE {
        match inode.read_at(done, &mut page[done..])? {
            0 => return Err(LxError::EINVAL),
            n => done += n,
        }
    }
    let header = parse_header(&page)?;
    let pages = usable_pages(&header, size)?;
    if !partition {
        file_can_swap(&inode, size as u64)?;
    }
    let store: Option<Arc<dyn AreaStore>> = match &claim.key {
        Key::Disk(name) => match super::zram::by_name(name) {
            Some(dev) => Some(Arc::new(super::zram::ZramSwap::new(
                dev,
                header.last_page,
                &header.bad,
            )?)),
            None => disk_store(&inode, &header, size / PAGE)?,
        },
        Key::File { .. } => file_store(&inode, &header, size)?,
    };
    claim.commit(pages, flags, store);
    Ok(())
}

/// `swapoff(2)` of `inode`: `EINVAL` when it is no area (or one `swapon`
/// is still checking). The pages out in it come back first (`try_to_unuse`):
/// `ENOMEM` when there is no room for them, and the area stays.
pub fn deactivate(inode: &dyn INode) -> LxResult<()> {
    let key = Key::of(inode).ok_or(LxError::EINVAL)?;
    let store = AREAS
        .lock()
        .list
        .iter()
        .find(|a| a.key == key && a.ready)
        .ok_or(LxError::EINVAL)?
        .store
        .clone();
    if let Some(store) = store {
        bring_back(&store)?;
    }
    let gone = {
        let mut areas = AREAS.lock();
        let i = areas
            .list
            .iter()
            .position(|a| a.key == key && a.ready)
            .ok_or(LxError::EINVAL)?;
        let area = areas.list.remove(i);
        // `_swap_info_get` / `del_from_avail_list`: the areas that came
        // after one with a priority of its own move up one, so the next
        // area taken without a priority gets the one this left.
        if area.prio < 0 {
            for a in areas
                .list
                .iter_mut()
                .filter(|a| a.ready && a.prio < area.prio)
            {
                a.prio += 1;
            }
            areas.least += 1;
        }
        area
    };
    CLAIMED.fetch_sub(1, Ordering::AcqRel);
    drop(gone);
    Ok(())
}

/// `/proc/swaps`: one line per area, the path padded to 40 columns, its
/// kind, its size and use in KiB and its priority.
pub fn proc_swaps() -> String {
    let mut s = String::from("Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n");
    for a in AREAS.lock().list.iter().filter(|a| a.ready) {
        let path = escape(&a.path);
        let kb = a.pages * (PAGE / 1024);
        let used = a.store.as_ref().map_or(0, |s| s.usage().1) * (PAGE / 1024);
        let pad = 40usize.saturating_sub(path.chars().count()).max(1);
        let _ = write!(s, "{}{:pad$}", path, "", pad = pad);
        let _ = writeln!(
            s,
            "{}\t{}\t{}{}\t{}{}",
            if a.partition { "partition" } else { "file\t" },
            kb,
            if kb < 10_000_000 { "\t" } else { "" },
            used,
            if used < 10_000_000 { "\t" } else { "" },
            a.prio
        );
    }
    s
}

/// `seq_file_path`'s escape of a path for one field of a line: a space, a
/// tab, a newline and a backslash become octal escapes.
fn escape(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            ' ' | '\t' | '\n' | '\\' => {
                let _ = write!(out, "\\{:03o}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// What an area's pages go to, and how many of its slots are taken.
pub trait AreaStore: zircon_object::vm::swap::SwapStore {
    /// Slots of the area, and how many are taken.
    fn usage(&self) -> (usize, usize);
}

impl AreaStore for super::zram::ZramSwap {
    fn usage(&self) -> (usize, usize) {
        super::zram::ZramSwap::usage(self)
    }
}

impl AreaStore for super::swap_disk::DiskSwap {
    fn usage(&self) -> (usize, usize) {
        super::swap_disk::DiskSwap::usage(self)
    }
}

/// The store of an area on the disk of `inode` (a block device, not a
/// zram one), of `pages` pages; its writer is running.
fn disk_store(
    inode: &Arc<dyn INode>,
    header: &Header,
    pages: usize,
) -> LxResult<Option<Arc<dyn AreaStore>>> {
    let Some(dev) = inode.as_any_ref().downcast_ref::<super::devfs::BlockDev>() else {
        return Ok(None);
    };
    let ram = kernel_hal::mem::memory_usage().1;
    let store = Arc::new(super::swap_disk::DiskSwap::new(
        dev.block_scheme(),
        header.last_page,
        &header.bad,
        pages,
        super::swap_disk::front_limit(ram),
    )?);
    store.start();
    Ok(Some(store))
}

/// The store of an area in the file `inode`, of `size` bytes: its pages
/// are written to the disk under its filesystem, where its extents are
/// (`swap_activate` / `iomap_swapfile_activate`). What its page cache still
/// holds goes to the disk first, or a late write-back would land on a page
/// out. `None` when its filesystem is not on a disk of its own (on a
/// file): the area is taken, and takes no pages.
fn file_store(
    inode: &Arc<dyn INode>,
    header: &Header,
    size: usize,
) -> LxResult<Option<Arc<dyn AreaStore>>> {
    super::file::flush_for_swap(inode)?;
    let found = if let Some(node) = super::btrfs_mount::btrfs_inode_of(inode) {
        node.swap_extents(size as u64)?
    } else if let Some(disk) = super::ext4_mount::ext4_disk(inode) {
        match disk {
            Some(disk) => {
                let extents = super::ext4_mount::ext4_extents(inode, 0, size as u64)
                    .ok_or(LxError::EINVAL)??;
                let extents = extents.into_iter().map(|(l, p, n, _)| (l, p, n)).collect();
                Some((disk, extents))
            }
            None => None,
        }
    } else {
        None
    };
    let Some((disk, extents)) = found else {
        return Ok(None);
    };
    let ram = kernel_hal::mem::memory_usage().1;
    let store = Arc::new(super::swap_disk::DiskSwap::in_file(
        disk,
        header.last_page,
        &header.bad,
        size / PAGE,
        super::swap_disk::front_limit(ram),
        super::swap_disk::runs_of(&extents),
    )?);
    store.start();
    Ok(Some(store))
}

/// Every page out in `store` back in memory, with no page going to it
/// meanwhile; `ENOMEM` (and the store taking pages again) when some could
/// not come back.
fn bring_back(store: &Arc<dyn AreaStore>) -> LxResult<()> {
    use zircon_object::vm::swap;
    let ours = |s: &Arc<dyn swap::SwapStore>| {
        core::ptr::eq(Arc::as_ptr(s) as *const u8, Arc::as_ptr(store) as *const u8)
    };
    let installed = swap::store().is_some_and(|s| ours(&s));
    if installed {
        swap::set_store(None);
    }
    crate::swap_reclaim::bring_back_all();
    if store.usage().1 != 0 {
        if installed {
            swap::set_store(Some(store.clone()));
        }
        return Err(LxError::ENOMEM);
    }
    // Another area that takes pages is where they go now.
    if installed {
        let next = AREAS
            .lock()
            .list
            .iter()
            .filter_map(|a| a.store.clone().filter(|_| a.ready))
            .find(|s| !Arc::ptr_eq(s, store));
        if let Some(next) = next {
            swap::set_store(Some(next));
        }
    }
    Ok(())
}

/// Pages of every area that takes them, and how many of those are taken.
fn store_pages() -> (usize, usize) {
    AREAS
        .lock()
        .list
        .iter()
        .filter(|a| a.ready)
        .filter_map(|a| a.store.as_ref())
        .map(|s| s.usage())
        .fold((0, 0), |(t, u), (st, su)| (t + st, u + su))
}

/// Swap as `/proc/meminfo` and `sysinfo(2)` count it, `(total, free)` in
/// KiB: the areas pages can go to (see the module).
pub fn counted_kb() -> (usize, usize) {
    let (total, used) = store_pages();
    let kb = PAGE / 1024;
    (total * kb, (total - used) * kb)
}

#[cfg(test)]
pub(crate) mod tests;
