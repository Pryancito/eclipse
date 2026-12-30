//! hugetlbfs: a filesystem whose files are huge pages from the hugetlb pool
//! ([`crate::hugetlb`]), as Linux's `fs/hugetlbfs/inode.c`.
//!
//! A file is a row of 2 MiB pages, each present or a hole. A `MAP_SHARED`
//! mapping maps the file's own pages (made for the range on `mmap`, so a
//! short pool is `ENOMEM` then, not a `SIGBUS` later); a `MAP_PRIVATE` one
//! maps fresh pages holding a copy. `read(2)` reads them, `write(2)` is
//! `EINVAL` as on Linux, `fallocate(2)` makes pages and punches them out,
//! and `ftruncate(2)` drops the pages past the new end. The mount takes
//! Linux's options: `pagesize=` (only 2M), `size=` (a cap in bytes or `%`
//! of the pool), `nr_inodes=`, `mode=`, `uid=`, `gid=`.
//!
//! SysV `SHM_HUGETLB` and `memfd_create(MFD_HUGETLB)` are files of an
//! internal mount, as on Linux.

use alloc::{
    collections::BTreeMap,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::any::Any;
use core::sync::atomic::{AtomicUsize, Ordering};

use lock::Mutex;
use rcore_fs::vfs::{
    FileSystem, FileType, FsError, FsInfo, INode, Metadata, PollStatus, Result, Timespec,
};
use zircon_object::vm::{RunSource, VmObject, PAGE_SIZE};

use crate::error::{LxError, LxResult};
use crate::hugetlb::{self, HPAGE_SIZE};

/// `HUGETLBFS_MAGIC`, what `statfs(2)` says of the mount.
pub const HUGETLBFS_MAGIC: u64 = 0x958458f6;

/// An anonymous block device number for the mounts (`get_anon_bdev`).
const HUGETLBFS_DEV: usize = 0x2f;

fn now() -> Timespec {
    let now = kernel_hal::timer::wall_clock_now();
    Timespec {
        sec: now.as_secs() as i64,
        nsec: now.subsec_nanos() as i32,
    }
}

/// One mount.
pub struct HugeFs {
    root: Mutex<Option<Arc<HugeDir>>>,
    self_ref: Weak<HugeFs>,
    next_ino: AtomicUsize,
    /// `size=`: the most huge pages the mount's files may hold.
    max_pages: Option<usize>,
    used_pages: AtomicUsize,
    /// `nr_inodes=`.
    max_inodes: Option<usize>,
    inodes: AtomicUsize,
}

/// The options of a mount, as `hugetlbfs_parse_param` takes them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Options {
    pub max_pages: Option<usize>,
    pub max_inodes: Option<usize>,
    pub mode: Option<u16>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}

/// A size with an optional `k`/`m`/`g` suffix (`memparse`).
fn memparse(s: &str) -> Option<usize> {
    let (num, mul) = match s.as_bytes().last()? {
        b'k' | b'K' => (&s[..s.len() - 1], 1usize << 10),
        b'm' | b'M' => (&s[..s.len() - 1], 1 << 20),
        b'g' | b'G' => (&s[..s.len() - 1], 1 << 30),
        _ => (s, 1),
    };
    num.parse::<usize>().ok()?.checked_mul(mul)
}

impl Options {
    /// The comma-separated mount data. An unknown page size or a malformed
    /// value is `EINVAL`; options this filesystem does not know are left to
    /// the generic mount code, as Linux does with the ones it shares.
    pub fn parse(data: &str) -> LxResult<Self> {
        let mut o = Options::default();
        for opt in data.split(',').filter(|s| !s.is_empty()) {
            let (key, val) = opt.split_once('=').unwrap_or((opt, ""));
            match key {
                "pagesize" => {
                    if memparse(val) != Some(HPAGE_SIZE) {
                        return Err(LxError::EINVAL);
                    }
                }
                "size" => {
                    let bytes = if let Some(pct) = val.strip_suffix('%') {
                        let pct: usize = pct.parse().map_err(|_| LxError::EINVAL)?;
                        hugetlb::nr_hugepages() * HPAGE_SIZE * pct / 100
                    } else {
                        memparse(val).ok_or(LxError::EINVAL)?
                    };
                    o.max_pages = Some(bytes / HPAGE_SIZE);
                }
                "min_size" => {
                    memparse(val.trim_end_matches('%')).ok_or(LxError::EINVAL)?;
                }
                "nr_inodes" => o.max_inodes = Some(memparse(val).ok_or(LxError::EINVAL)?),
                "mode" => {
                    o.mode =
                        Some(u16::from_str_radix(val, 8).map_err(|_| LxError::EINVAL)? & 0o7777)
                }
                "uid" => o.uid = Some(val.parse().map_err(|_| LxError::EINVAL)?),
                "gid" => o.gid = Some(val.parse().map_err(|_| LxError::EINVAL)?),
                _ => {}
            }
        }
        Ok(o)
    }
}

impl HugeFs {
    /// A new, empty mount; its root is `owner`'s unless the options say.
    pub fn new(opts: &Options, owner: (u32, u32)) -> Arc<Self> {
        let fs = Arc::new_cyclic(|me: &Weak<HugeFs>| HugeFs {
            root: Mutex::new(None),
            self_ref: me.clone(),
            next_ino: AtomicUsize::new(2),
            max_pages: opts.max_pages,
            used_pages: AtomicUsize::new(0),
            max_inodes: opts.max_inodes,
            inodes: AtomicUsize::new(1),
        });
        let mut meta = fs.meta(1, FileType::Dir, opts.mode.unwrap_or(0o755));
        meta.uid = opts.uid.unwrap_or(owner.0) as usize;
        meta.gid = opts.gid.unwrap_or(owner.1) as usize;
        meta.nlinks = 2;
        let root = Arc::new_cyclic(|me: &Weak<HugeDir>| HugeDir {
            fs: fs.self_ref.clone(),
            me: me.clone(),
            parent: Mutex::new(None),
            entries: Mutex::new(BTreeMap::new()),
            meta: Mutex::new(meta),
        });
        *fs.root.lock() = Some(root);
        fs
    }

    fn meta(&self, inode: usize, type_: FileType, mode: u16) -> Metadata {
        let t = now();
        Metadata {
            dev: HUGETLBFS_DEV,
            inode,
            size: 0,
            blk_size: HPAGE_SIZE,
            blocks: 0,
            atime: t,
            mtime: t,
            ctime: t,
            type_,
            mode,
            nlinks: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
        }
    }

    fn new_inode(&self) -> Result<usize> {
        if let Some(max) = self.max_inodes {
            if self.inodes.fetch_add(1, Ordering::Relaxed) >= max {
                self.inodes.fetch_sub(1, Ordering::Relaxed);
                return Err(FsError::NoDeviceSpace);
            }
        } else {
            self.inodes.fetch_add(1, Ordering::Relaxed);
        }
        Ok(self.next_ino.fetch_add(1, Ordering::Relaxed))
    }

    /// `n` pages for this mount's files, under its `size=`.
    /// Count `n` pages against `size=`: `ENOMEM` past it.
    fn charge(&self, n: usize) -> LxResult<()> {
        if let Some(max) = self.max_pages {
            let used = self.used_pages.fetch_add(n, Ordering::Relaxed);
            if used + n > max {
                self.used_pages.fetch_sub(n, Ordering::Relaxed);
                return Err(LxError::ENOMEM);
            }
        }
        Ok(())
    }

    fn take(&self, n: usize) -> LxResult<Vec<Arc<VmObject>>> {
        self.charge(n)?;
        hugetlb::take(n).inspect_err(|_| self.give_back(n))
    }

    fn give_back(&self, n: usize) {
        if self.max_pages.is_some() {
            self.used_pages.fetch_sub(n, Ordering::Relaxed);
        }
    }

    fn arc(&self) -> Arc<dyn FileSystem> {
        self.self_ref.upgrade().expect("hugetlbfs gone")
    }
}

impl FileSystem for HugeFs {
    fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn root_inode(&self) -> Arc<dyn INode> {
        self.root.lock().clone().expect("hugetlbfs root")
    }

    fn info(&self) -> FsInfo {
        let (blocks, free) = match self.max_pages {
            Some(max) => (
                max,
                max.saturating_sub(self.used_pages.load(Ordering::Relaxed)),
            ),
            None => (0, 0),
        };
        let (files, ffree) = match self.max_inodes {
            Some(max) => (max, max.saturating_sub(self.inodes.load(Ordering::Relaxed))),
            None => (0, 0),
        };
        FsInfo {
            bsize: HPAGE_SIZE,
            frsize: HPAGE_SIZE,
            blocks,
            bfree: free,
            bavail: free,
            files,
            ffree,
            namemax: 255,
            ftype: HUGETLBFS_MAGIC,
        }
    }

    fn as_any_ref(&self) -> Option<&dyn Any> {
        Some(self)
    }
}

/// A directory.
pub struct HugeDir {
    fs: Weak<HugeFs>,
    me: Weak<HugeDir>,
    parent: Mutex<Option<Weak<HugeDir>>>,
    entries: Mutex<BTreeMap<String, Arc<dyn INode>>>,
    meta: Mutex<Metadata>,
}

/// A file: its pages and its length.
pub struct HugeFile {
    fs: Weak<HugeFs>,
    pages: Mutex<Vec<Option<Arc<VmObject>>>>,
    meta: Mutex<Metadata>,
    /// The objects mapped over this file, with the file page each starts
    /// at: a truncation takes the pages past the new end from them.
    maps: Mutex<Vec<(Weak<VmObject>, usize)>>,
    /// Held by whoever makes or drops the file's pages (the `inode_lock`
    /// of `hugetlbfs_fallocate`, its punch and its truncate), so a hole
    /// one of them sees is not filled by another meanwhile. Not held while
    /// the mappings are told (that waits for other CPUs): [`Self::dropping`]
    /// says a drop is on its way to the pool.
    changing: Mutex<()>,
    /// Drops whose pages are still leaving the file's mappings: a fill the
    /// pool cannot serve meanwhile waits for them (see [`Self::fill_waiting`]).
    dropping: AtomicUsize,
}

fn dir_poll() -> Result<PollStatus> {
    Ok(PollStatus {
        read: true,
        write: true,
        error: false,
        hangup: false,
    })
}

impl HugeDir {
    fn hfs(&self) -> Result<Arc<HugeFs>> {
        self.fs.upgrade().ok_or(FsError::DirRemoved)
    }
    fn touch(&self) {
        let mut m = self.meta.lock();
        let t = now();
        m.mtime = t;
        m.ctime = t;
    }
}

impl INode for HugeDir {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn poll(&self) -> Result<PollStatus> {
        dir_poll()
    }
    fn metadata(&self) -> Result<Metadata> {
        let mut m = self.meta.lock().clone();
        m.size = self.entries.lock().len();
        Ok(m)
    }
    fn set_metadata(&self, metadata: &Metadata) -> Result<()> {
        let mut m = self.meta.lock();
        m.mode = metadata.mode;
        m.uid = metadata.uid;
        m.gid = metadata.gid;
        m.atime = metadata.atime;
        m.mtime = metadata.mtime;
        m.ctime = metadata.ctime;
        Ok(())
    }
    fn create2(
        &self,
        name: &str,
        type_: FileType,
        mode: u32,
        _data: usize,
    ) -> Result<Arc<dyn INode>> {
        let fs = self.hfs()?;
        if self.entries.lock().contains_key(name) {
            return Err(FsError::EntryExist);
        }
        let ino = fs.new_inode()?;
        let mut meta = fs.meta(ino, type_, (mode & 0o7777) as u16);
        let node: Arc<dyn INode> = match type_ {
            FileType::File => Arc::new(HugeFile {
                fs: self.fs.clone(),
                pages: Mutex::new(Vec::new()),
                meta: Mutex::new(meta),
                maps: Mutex::new(Vec::new()),
                changing: Mutex::new(()),
                dropping: AtomicUsize::new(0),
            }),
            FileType::Dir => {
                meta.nlinks = 2;
                let me = self.me.clone();
                Arc::new_cyclic(|w: &Weak<HugeDir>| HugeDir {
                    fs: self.fs.clone(),
                    me: w.clone(),
                    parent: Mutex::new(Some(me)),
                    entries: Mutex::new(BTreeMap::new()),
                    meta: Mutex::new(meta),
                })
            }
            _ => {
                fs.inodes.fetch_sub(1, Ordering::Relaxed);
                return Err(FsError::NotSupported);
            }
        };
        let mut entries = self.entries.lock();
        if entries.contains_key(name) {
            return Err(FsError::EntryExist);
        }
        entries.insert(name.to_string(), node.clone());
        drop(entries);
        self.touch();
        Ok(node)
    }
    fn link(&self, name: &str, other: &Arc<dyn INode>) -> Result<()> {
        let file = other.downcast_ref::<HugeFile>().ok_or(FsError::NotSameFs)?;
        let mut entries = self.entries.lock();
        if entries.contains_key(name) {
            return Err(FsError::EntryExist);
        }
        entries.insert(name.to_string(), other.clone());
        file.meta.lock().nlinks += 1;
        drop(entries);
        self.touch();
        Ok(())
    }
    fn unlink(&self, name: &str) -> Result<()> {
        if name == "." || name == ".." {
            return Err(FsError::DirNotEmpty);
        }
        let mut entries = self.entries.lock();
        let node = entries.get(name).ok_or(FsError::EntryNotFound)?.clone();
        if let Some(dir) = node.downcast_ref::<HugeDir>() {
            if !dir.entries.lock().is_empty() {
                return Err(FsError::DirNotEmpty);
            }
        }
        entries.remove(name);
        drop(entries);
        if let Some(file) = node.downcast_ref::<HugeFile>() {
            file.meta.lock().nlinks -= 1;
        }
        if let Ok(fs) = self.hfs() {
            fs.inodes.fetch_sub(1, Ordering::Relaxed);
        }
        self.touch();
        Ok(())
    }
    fn move_(&self, old_name: &str, target: &Arc<dyn INode>, new_name: &str) -> Result<()> {
        let to = target.downcast_ref::<HugeDir>().ok_or(FsError::NotSameFs)?;
        let node = self
            .entries
            .lock()
            .get(old_name)
            .cloned()
            .ok_or(FsError::EntryNotFound)?;
        if let Some(existing) = to.entries.lock().get(new_name) {
            if let Some(dir) = existing.downcast_ref::<HugeDir>() {
                if !dir.entries.lock().is_empty() {
                    return Err(FsError::DirNotEmpty);
                }
            }
        }
        self.entries.lock().remove(old_name);
        if let Some(dir) = node.downcast_ref::<HugeDir>() {
            *dir.parent.lock() = Some(to.me.clone());
        }
        to.entries.lock().insert(new_name.to_string(), node);
        self.touch();
        to.touch();
        Ok(())
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => self
                .me
                .upgrade()
                .map(|d| d as Arc<dyn INode>)
                .ok_or(FsError::DirRemoved),
            ".." => match self.parent.lock().as_ref().and_then(|p| p.upgrade()) {
                Some(p) => Ok(p),
                None => self
                    .me
                    .upgrade()
                    .map(|d| d as Arc<dyn INode>)
                    .ok_or(FsError::DirRemoved),
            },
            _ => self
                .entries
                .lock()
                .get(name)
                .cloned()
                .ok_or(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(String::from(".")),
            1 => Ok(String::from("..")),
            i => self
                .entries
                .lock()
                .keys()
                .nth(i - 2)
                .cloned()
                .ok_or(FsError::EntryNotFound),
        }
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        self.fs.upgrade().expect("hugetlbfs gone").arc()
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

impl HugeFile {
    fn hfs(&self) -> LxResult<Arc<HugeFs>> {
        self.fs.upgrade().ok_or(LxError::ENOENT)
    }

    /// Pages `[first, end)` present, made from the pool where they are
    /// holes. `ENOMEM` (and nothing made) when the pool is short.
    fn fill(&self, first: usize, end: usize) -> LxResult<()> {
        let _changing = self.changing.lock();
        self.fill_held(first, end)
    }

    /// [`Self::fill`] with [`Self::changing`] held by the caller.
    fn fill_held(&self, first: usize, end: usize) -> LxResult<()> {
        let fs = self.hfs()?;
        let missing = {
            let pages = self.pages.lock();
            (first..end)
                .filter(|&i| pages.get(i).is_none_or(|p| p.is_none()))
                .count()
        };
        let mut made = fs.take(missing)?;
        let mut pages = self.pages.lock();
        if pages.len() < end {
            pages.resize(end, None);
        }
        for i in first..end {
            if pages[i].is_none() {
                match made.pop() {
                    Some(p) => pages[i] = Some(p),
                    // Another caller filled the rest meanwhile.
                    None => break,
                }
            }
        }
        // What another caller made unnecessary goes back.
        fs.give_back(made.len());
        Ok(())
    }

    /// [`Self::drop_pages`] with the file's pages held still.
    fn changing_drop(&self, first: usize, end: usize) {
        let _changing = self.changing.lock();
        self.drop_pages(first, end);
    }

    /// [`Self::fill`], again for a moment when the pool is short: a page
    /// this file just let go of can still be held by a fault that was
    /// reading it out of a mapping as it left; that fault lets go as soon
    /// as it is done. Waits with no lock held.
    fn fill_settling(&self, first: usize, end: usize) -> LxResult<()> {
        let until = kernel_hal::timer::timer_now() + core::time::Duration::from_millis(200);
        loop {
            match self.fill(first, end) {
                Err(LxError::ENOMEM) if kernel_hal::timer::timer_now() < until => {
                    core::hint::spin_loop()
                }
                r => return r,
            }
        }
    }

    /// [`Self::fill`] (with `fill`) for a caller that may wait (an
    /// `mmap`), then `then` with the pages still held, so no drop comes in
    /// between: when the pool is short while pages of this file are still
    /// on their way back to it (a punch or a truncation telling the
    /// mappings), wait for them and try again, as `hugetlbfs_file_mmap`
    /// waits on the inode lock.
    fn fill_then<R>(
        &self,
        first: usize,
        end: usize,
        fill: bool,
        then: impl FnOnce() -> LxResult<R>,
    ) -> LxResult<R> {
        loop {
            let changing = self.changing.lock();
            match if fill {
                self.fill_held(first, end)
            } else {
                Ok(())
            } {
                Err(LxError::ENOMEM) if self.dropping.load(Ordering::Acquire) != 0 => {
                    drop(changing);
                    while self.dropping.load(Ordering::Acquire) != 0 {
                        core::hint::spin_loop();
                    }
                }
                Err(e) => return Err(e),
                Ok(()) => return then(),
            }
        }
    }

    fn drop_pages(&self, first: usize, end: usize) {
        let dropped: Vec<_> = {
            let mut pages = self.pages.lock();
            let end = end.min(pages.len());
            (first.min(end)..end)
                .filter_map(|i| pages[i].take())
                .collect()
        };
        if let Ok(fs) = self.hfs() {
            fs.give_back(dropped.len());
        }
    }

    /// Take file pages `[first, end)` out of every mapping of the file
    /// (`hugetlb_vmdelete_list`), so a later use asks the file again.
    fn unmap_pages(&self, first: usize, end: usize) {
        let maps: Vec<_> = {
            let mut maps = self.maps.lock();
            maps.retain(|(m, _)| m.strong_count() != 0);
            maps.iter()
                .filter_map(|(m, at)| Some((m.upgrade()?, *at)))
                .collect()
        };
        let per = HPAGE_SIZE / PAGE_SIZE;
        for (vmo, at) in maps {
            // The object's page `k` is file page `at + k`.
            let from = first.saturating_sub(at);
            let to = end.saturating_sub(at);
            if from < to {
                vmo.forget_range(from * per, (to - from).saturating_mul(per));
            }
        }
    }

    /// Note `vmo`, mapped over the file from page `first` on.
    fn note_map(&self, vmo: &Arc<VmObject>, first: usize) {
        let mut maps = self.maps.lock();
        maps.retain(|(m, _)| m.strong_count() != 0);
        maps.push((Arc::downgrade(vmo), first));
    }

    /// Whether file page `i` is inside the file.
    fn inside(&self, i: usize) -> bool {
        i * HPAGE_SIZE < self.meta.lock().size
    }

    fn update_blocks(&self) {
        let n = self.pages.lock().iter().filter(|p| p.is_some()).count();
        self.meta.lock().blocks = n * HPAGE_SIZE / 512;
    }
}

/// The huge pages `[offset, offset + len)` covers. The offset must be on
/// one (`EINVAL`, `hugetlbfs_file_mmap`).
fn page_range(offset: usize, len: usize) -> LxResult<(usize, usize)> {
    if !offset.is_multiple_of(HPAGE_SIZE) {
        return Err(LxError::EINVAL);
    }
    let end = offset
        .checked_add(len)
        .and_then(|e| e.checked_add(HPAGE_SIZE - 1))
        .ok_or(LxError::ENOMEM)?
        / HPAGE_SIZE;
    Ok((offset / HPAGE_SIZE, end))
}

impl INode for HugeFile {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let size = self.meta.lock().size;
        if offset >= size {
            return Ok(0);
        }
        let n = buf.len().min(size - offset);
        let pages = self.pages.lock();
        let mut done = 0;
        while done < n {
            let at = offset + done;
            let in_page = at % HPAGE_SIZE;
            let k = (HPAGE_SIZE - in_page).min(n - done);
            match pages.get(at / HPAGE_SIZE) {
                Some(Some(p)) => p
                    .read(in_page, &mut buf[done..done + k])
                    .map_err(|_| FsError::DeviceError)?,
                _ => buf[done..done + k].fill(0),
            }
            done += k;
        }
        drop(pages);
        self.meta.lock().atime = now();
        Ok(n)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        // hugetlbfs has no `write_iter`: `write(2)` is `EINVAL`.
        Err(FsError::InvalidParam)
    }
    fn poll(&self) -> Result<PollStatus> {
        dir_poll()
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(self.meta.lock().clone())
    }
    fn set_metadata(&self, metadata: &Metadata) -> Result<()> {
        let mut m = self.meta.lock();
        m.mode = metadata.mode;
        m.uid = metadata.uid;
        m.gid = metadata.gid;
        m.atime = metadata.atime;
        m.mtime = metadata.mtime;
        m.ctime = metadata.ctime;
        Ok(())
    }
    fn resize(&self, len: usize) -> Result<()> {
        // `hugetlbfs_setattr`: only to a whole number of huge pages.
        if !len.is_multiple_of(HPAGE_SIZE) {
            return Err(FsError::InvalidParam);
        }
        let keep = len.div_ceil(HPAGE_SIZE);
        let shrinks = len < self.meta.lock().size;
        if shrinks {
            // The size first: a use of a mapping past it finds no page
            // (`SIGBUS`) instead of making one.
            self.meta.lock().size = len;
        }
        self.dropping.fetch_add(1, Ordering::AcqRel);
        self.changing_drop(keep, usize::MAX);
        if shrinks {
            self.unmap_pages(keep, usize::MAX);
        }
        self.dropping.fetch_sub(1, Ordering::AcqRel);
        {
            let mut m = self.meta.lock();
            m.size = len;
            let t = now();
            m.mtime = t;
            m.ctime = t;
        }
        self.update_blocks();
        Ok(())
    }
    /// `fallocate` past the end: the size is the end asked for, whole
    /// pages or not (`hugetlbfs_fallocate`'s `i_size_write`).
    fn grow(&self, len: usize) -> Option<Result<()>> {
        let mut m = self.meta.lock();
        if len > m.size {
            m.size = len;
            let t = now();
            m.mtime = t;
            m.ctime = t;
        }
        Some(Ok(()))
    }
    fn preallocate(&self, offset: usize, len: usize) -> Option<Result<()>> {
        let first = offset / HPAGE_SIZE;
        let end = offset.checked_add(len)?.div_ceil(HPAGE_SIZE);
        let r = self
            .fill_settling(first, end)
            .map_err(|_| FsError::NoDeviceSpace);
        // Allocated, not reserved: `hugetlbfs_fallocate` faults them in.
        let pages: Vec<_> = {
            let pages = self.pages.lock();
            pages[first.min(pages.len())..end.min(pages.len())]
                .iter()
                .flatten()
                .cloned()
                .collect()
        };
        pages.iter().for_each(hugetlb::touched);
        self.update_blocks();
        Some(r)
    }
    fn punch_hole(&self, offset: usize, len: usize) -> Option<Result<()>> {
        let end = offset.saturating_add(len);
        // Whole pages go; the parts of pages at either edge read as zeros.
        let first = offset.div_ceil(HPAGE_SIZE);
        let last = end / HPAGE_SIZE;
        let zero = |from: usize, to: usize| {
            if from >= to {
                return;
            }
            if let Some(Some(p)) = self.pages.lock().get(from / HPAGE_SIZE) {
                let _ = p.zero(from % HPAGE_SIZE, to - from);
            }
        };
        if first > last {
            zero(offset, end);
        } else {
            zero(offset, (first * HPAGE_SIZE).min(end));
            zero((last * HPAGE_SIZE).max(offset), end);
            self.dropping.fetch_add(1, Ordering::AcqRel);
            self.changing_drop(first, last);
            self.unmap_pages(first, last);
            self.dropping.fetch_sub(1, Ordering::AcqRel);
        }
        self.update_blocks();
        Some(Ok(()))
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        self.fs.upgrade().expect("hugetlbfs gone").arc()
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

impl Drop for HugeFile {
    fn drop(&mut self) {
        let n = self.pages.get_mut().iter().filter(|p| p.is_some()).count();
        if let Some(fs) = self.fs.upgrade() {
            fs.give_back(n);
        }
    }
}

/// The hugetlbfs file behind `inode`, if it is one.
pub fn huge_file(inode: &Arc<dyn INode>) -> Option<&HugeFile> {
    inode.downcast_ref::<HugeFile>()
}

/// The hugetlbfs file a path lookup's inode stands for, under the mount
/// layers (`MNode`, a flagged mount's wrapper) a lookup hands back.
pub fn huge_inode(inode: &Arc<dyn INode>) -> Option<Arc<dyn INode>> {
    let mut cur = inode.clone();
    for _ in 0..4 {
        if cur.downcast_ref::<HugeFile>().is_some() {
            return Some(cur);
        }
        cur = match cur.downcast_ref::<rcore_fs_mountfs::MNode>() {
            Some(m) => m.backing_inode(),
            None => super::flagged_fs::inner_inode(&cur)?,
        };
    }
    None
}

/// A shared mapping's pages that were not there when it was made
/// (`MAP_NORESERVE`): the file's, made on first use.
struct SharedSource {
    inode: Arc<dyn INode>,
    first: usize,
}

impl RunSource for SharedSource {
    fn fill(&self, i: usize) -> Option<Arc<VmObject>> {
        let f = huge_file(&self.inode)?;
        let at = self.first + i;
        if !f.inside(at) {
            return None;
        }
        f.fill(at, at + 1).ok()?;
        let page = f.pages.lock().get(at)?.clone();
        f.update_blocks();
        page
    }
    fn touched(&self, run: &Arc<VmObject>) {
        hugetlb::touched(run)
    }
}

/// A private mapping's pages: fresh ones, charged to the mount's `size=`
/// for the mapping's life (`hugepage_subpool_get_pages` at mmap), holding a
/// copy of the file's page where there is one.
struct PrivateSource {
    inode: Arc<dyn INode>,
    first: usize,
    charged: usize,
}

impl PrivateSource {
    fn copy_in(&self, i: usize, page: &Arc<VmObject>) {
        let Some(f) = huge_file(&self.inode) else {
            return;
        };
        if let Some(Some(src)) = f.pages.lock().get(self.first + i) {
            if let (Some(from), Some(to)) = (src.committed_paddr(0), page.committed_paddr(0)) {
                kernel_hal::mem::pmem_copy(to, from, HPAGE_SIZE);
            }
        }
    }
}

impl RunSource for PrivateSource {
    fn fill(&self, i: usize) -> Option<Arc<VmObject>> {
        if !huge_file(&self.inode)?.inside(self.first + i) {
            return None;
        }
        let page = hugetlb::take(1).ok()?.pop()?;
        self.copy_in(i, &page);
        Some(page)
    }
    fn touched(&self, run: &Arc<VmObject>) {
        hugetlb::touched(run)
    }
}

impl Drop for PrivateSource {
    fn drop(&mut self) {
        if let Some(Ok(fs)) = huge_file(&self.inode).map(|f| f.hfs()) {
            fs.give_back(self.charged);
        }
    }
}

/// The file `inode`'s own pages over `[offset, offset + len)` (huge-page
/// aligned), what a `MAP_SHARED` mapping maps: made now where missing, or
/// with `noreserve` on first use. A writable one extends the file to its
/// end, as `hugetlbfs_file_mmap`.
pub fn shared_object(
    inode: &Arc<dyn INode>,
    offset: usize,
    len: usize,
    write: bool,
    noreserve: bool,
) -> LxResult<Arc<VmObject>> {
    let f = huge_file(inode).ok_or(LxError::EINVAL)?;
    let (first, end) = page_range(offset, len)?;
    if write {
        let mut m = f.meta.lock();
        m.size = m.size.max(offset + len);
    }
    // The pages are read and the mapping noted with no drop in between: a
    // punch either finds this mapping to take its page from, or comes
    // before and leaves a hole here.
    let vmo = f.fill_then(first, end, !noreserve, || {
        let runs = {
            let pages = f.pages.lock();
            (first..end)
                .map(|i| pages.get(i).cloned().flatten())
                .collect::<Vec<_>>()
        };
        let source = Arc::new(SharedSource {
            inode: inode.clone(),
            first,
        });
        let vmo = hugetlb::object_with(runs, source)?;
        vmo.set_share_on_fork();
        f.note_map(&vmo, first);
        Ok(vmo)
    })?;
    f.update_blocks();
    Ok(vmo)
}

/// What a `MAP_PRIVATE` mapping of `inode` over `[offset, offset + len)`
/// maps: its own pages (it never writes the file's), each a copy of the
/// file's, taken now or with `noreserve` on first use. A writable one
/// extends the file to its end all the same (`hugetlbfs_file_mmap`).
pub fn private_object(
    inode: &Arc<dyn INode>,
    offset: usize,
    len: usize,
    write: bool,
    noreserve: bool,
) -> LxResult<Arc<VmObject>> {
    let f = huge_file(inode).ok_or(LxError::EINVAL)?;
    let (first, end) = page_range(offset, len)?;
    if write {
        let mut m = f.meta.lock();
        m.size = m.size.max(offset + len);
    }
    let fs = f.hfs()?;
    let n = end - first;
    // The mount's `size=` is charged for the whole mapping either way.
    let pages = if noreserve {
        fs.charge(n)?;
        alloc::vec![None; n]
    } else {
        fs.take(n)?.into_iter().map(Some).collect()
    };
    let source = PrivateSource {
        inode: inode.clone(),
        first,
        charged: n,
    };
    for (i, page) in pages.iter().enumerate() {
        if let Some(page) = page {
            source.copy_in(i, page);
        }
    }
    let vmo = hugetlb::object_with(pages, Arc::new(source))?;
    f.note_map(&vmo, first);
    Ok(vmo)
}

lazy_static::lazy_static! {
    /// The internal mount `SHM_HUGETLB` segments and `MFD_HUGETLB` memfds
    /// are files of (`hugetlbfs_vfsmount`).
    static ref INTERNAL: Arc<HugeFs> = HugeFs::new(&Options::default(), (0, 0));
}

/// A new unnamed file of the internal mount, for `MFD_HUGETLB`.
pub fn internal_file() -> LxResult<Arc<dyn INode>> {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let root = INTERNAL.root_inode();
    let name = alloc::format!(".h{}", SEQ.fetch_add(1, Ordering::Relaxed));
    let node = root.create(&name, FileType::File, 0o600)?;
    root.unlink(&name)?;
    Ok(node)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options() {
        let o = Options::parse("pagesize=2M,size=8m,nr_inodes=3,mode=1770,uid=5").unwrap();
        assert_eq!(o.max_pages, Some(4));
        assert_eq!(o.max_inodes, Some(3));
        assert_eq!(o.mode, Some(0o1770));
        assert_eq!(o.uid, Some(5));
        assert_eq!(Options::parse("pagesize=1G"), Err(LxError::EINVAL));
        assert_eq!(Options::parse("size=lots"), Err(LxError::EINVAL));
        assert!(Options::parse("").is_ok());
    }

    #[test]
    fn tree_and_limits() {
        let fs = HugeFs::new(&Options::parse("nr_inodes=3").unwrap(), (1, 2));
        let root = fs.root_inode();
        assert_eq!(root.metadata().unwrap().uid, 1);
        let d = root.create("d", FileType::Dir, 0o755).unwrap();
        let f = d.create("f", FileType::File, 0o644).unwrap();
        assert!(root.create("x", FileType::File, 0o644).is_err());
        assert_eq!(d.find("..").unwrap().metadata().unwrap().inode, 1);
        assert!(root.unlink("d").is_err());
        assert_eq!(f.write_at(0, b"x").err(), Some(FsError::InvalidParam));
        f.resize(3 * HPAGE_SIZE).unwrap();
        let mut b = [1u8; 4];
        assert_eq!(f.read_at(HPAGE_SIZE, &mut b).unwrap(), 4);
        assert_eq!(b, [0; 4]);
        d.unlink("f").unwrap();
        root.unlink("d").unwrap();
        assert!(root.create("x", FileType::File, 0o644).is_ok());
        assert_eq!(fs.info().ftype, HUGETLBFS_MAGIC);
        assert_eq!(fs.info().bsize, HPAGE_SIZE);
    }

    #[test]
    fn page_ranges() {
        assert_eq!(page_range(0, 1), Ok((0, 1)));
        assert_eq!(page_range(HPAGE_SIZE, 2 * HPAGE_SIZE), Ok((1, 3)));
        assert_eq!(page_range(4096, 1), Err(LxError::EINVAL));
    }
}
