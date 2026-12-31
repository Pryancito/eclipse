//! `eclipsefs-fuse`: mount an EclipseFS image or block device on Linux
//! through FUSE.
//!
//! It exists so EclipseFS can be benchmarked against the filesystems of the
//! Linux kernel (ext4, xfs, btrfs) with the same tool (fio) and through the
//! same VFS: `scripts/eclipsefs-linux-bench.sh` uses it. It is the same
//! driver the Eclipse kernel uses (`linux-object/src/fs/eclipsefs_mount.rs`),
//! with the same commit points: unmount and a timer every `--commit`
//! seconds (5, as ext4) commit the transaction, and `fsync` writes the file
//! to the fsync log (or commits, when the log cannot carry its changes).
//!
//! ```text
//! eclipsefs-fuse [--mkfs] [--commit SECS] [--readahead KIB] [--no-writeback-cache] DEVICE MOUNTPOINT
//! ```
//!
//! DEVICE can be an image file or a block device (`/dev/loopN`), opened
//! with `pread`/`pwrite` and no cache of its own.
//!
//! A cold sequential read goes as fast as ext4 behind FUSE because of two
//! things together: the kernel reads [`--readahead`](READAHEAD_KIB) ahead of
//! the program (instead of FUSE's 128 KiB), and those requests are answered
//! by several [reader threads](READERS) at once. Either one alone does not
//! help: a larger window answered one request at a time waits for the
//! device just as long, and four threads with a 128 KiB window have nothing
//! to do side by side.

use eclipsefs::{BlockDevice, EclipseFS, Error, FileKind, InodeStat};
use fuser::{
    FileAttr, FileType, Filesystem, KernelConfig, MountOption, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request, TimeOrNow,
};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
// A name is bytes, on Linux and on the disk alike: a Latin-1 name is made,
// found and listed as the bytes it is, not refused for not being UTF-8.
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The kernel may cache attributes and names this long. Only this process
/// changes the filesystem, so every change goes through the kernel and its
/// caches stay right; ext4 has no such timeout at all.
const TTL: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Device: pread/pwrite on a file or block device
// ---------------------------------------------------------------------------

struct Device {
    file: File,
    size: u64,
}

impl Device {
    fn open(path: &Path) -> std::io::Result<Self> {
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        // `metadata().len()` is 0 for a block device; seeking to the end is
        // right for both.
        let size = file.seek(SeekFrom::End(0))?;
        Ok(Self { file, size })
    }
}

impl BlockDevice for Device {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> eclipsefs::Result<()> {
        self.file.read_exact_at(buf, offset).map_err(|_| Error::Io)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> eclipsefs::Result<()> {
        self.file.write_all_at(buf, offset).map_err(|_| Error::Io)
    }
    fn sync(&self) -> eclipsefs::Result<()> {
        self.file.sync_data().map_err(|_| Error::Io)
    }
    fn size(&self) -> u64 {
        self.size
    }
}

fn now() -> (u64, u32) {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (d.as_secs(), d.subsec_nanos())
}

// ---------------------------------------------------------------------------
// Translation between EclipseFS and FUSE
// ---------------------------------------------------------------------------

/// A name longer than EclipseFS keeps (`MAX_NAME_LEN`, 255 bytes as
/// Linux's `NAME_MAX`) is `ENAMETOOLONG`, as on ext4, not the `EINVAL` (or,
/// looking it up, the `ENOENT`) of a name the filesystem refuses.
fn too_long(names: &[&OsStr]) -> bool {
    names
        .iter()
        .any(|n| n.as_bytes().len() > eclipsefs::format::MAX_NAME_LEN)
}

fn errno(e: Error) -> i32 {
    match e {
        Error::Io | Error::Corrupt(_) => libc::EIO,
        Error::BadSuperblock => libc::EINVAL,
        Error::Unsupported(_) => libc::EOPNOTSUPP,
        Error::NotFound => libc::ENOENT,
        Error::Exists => libc::EEXIST,
        Error::NotDir => libc::ENOTDIR,
        Error::IsDir => libc::EISDIR,
        Error::NotEmpty => libc::ENOTEMPTY,
        Error::NoSpace => libc::ENOSPC,
        Error::Invalid => libc::EINVAL,
        Error::NoKey => libc::ENOKEY,
        Error::CrossDevice => libc::EXDEV,
        Error::ReadOnly => libc::EROFS,
        Error::Interrupted => libc::EINTR,
    }
}

fn file_type(kind: FileKind) -> FileType {
    match kind {
        FileKind::Regular => FileType::RegularFile,
        FileKind::Dir => FileType::Directory,
        FileKind::Symlink => FileType::Symlink,
        FileKind::CharDevice => FileType::CharDevice,
        FileKind::BlockDevice => FileType::BlockDevice,
        FileKind::Fifo => FileType::NamedPipe,
        FileKind::Socket => FileType::Socket,
    }
}

fn time((secs, nsecs): (u64, u32)) -> SystemTime {
    UNIX_EPOCH + Duration::new(secs, nsecs)
}

fn to_time(t: TimeOrNow) -> (u64, u32) {
    match t {
        TimeOrNow::Now => now(),
        TimeOrNow::SpecificTime(t) => {
            let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
            (d.as_secs(), d.subsec_nanos())
        }
    }
}

struct Fuse {
    fs: Arc<RwLock<EclipseFS>>,
    root: u64,
    writeback_cache: bool,
    /// Inodes unlinked while the kernel still knows them (until `forget`),
    /// with their last attributes. EclipseFS frees an inode with its last
    /// link, but the kernel may still flush timestamps of it (GNU tar
    /// replaces its placeholders this way); ext4 would keep it as an orphan.
    gone: HashMap<u64, FileAttr>,
    /// Where the large reads go, see [`READERS`].
    readers: mpsc::Sender<ReadJob>,
}

// ---------------------------------------------------------------------------
// Reads: several at once
// ---------------------------------------------------------------------------

/// A read request, answered by whichever reader thread takes it.
type ReadJob = Box<dyn FnOnce() + Send>;

/// Threads that answer the large reads.
///
/// A cold sequential read reaches the driver as the kernel's readahead:
/// several requests of 256 KiB in flight at once (up to `max_background`,
/// 16). Answered in turn by the one thread that reads `/dev/fuse`, each one
/// waited for the device alone (the `pread` is 87% of the time a request
/// takes). Answered by these threads, holding the filesystem shared
/// ([`EclipseFS::read_shared`]), they wait together, as they do under ext4
/// behind bindfs (whose libfuse is multithreaded). With the
/// [readahead window](READAHEAD_KIB), 1 GiB cold, median of 5: 944 MiB/s
/// before, 1806 after, ext4-fuse 2048.
const READERS: usize = 4;

/// Reads smaller than this are answered on the spot. They are what a
/// program asks for itself, one at a time (a database, `fio --rw=randread`):
/// nothing else is in flight to overlap with, and handing one to a reader
/// thread only adds the wake-up. Measured on 4 KiB random reads, cold: about
/// 7000 IOPS on the spot, about 5500 through a thread.
const PARALLEL_READ: u32 = 128 << 10;

/// Read `ino` holding the filesystem shared when EclipseFS can serve the
/// read that way, so that reads run at once; exclusively when it cannot
/// (compressed or not yet unlocked files, a block to repair).
fn read_file(
    fs: &RwLock<EclipseFS>,
    ino: u64,
    offset: u64,
    buf: &mut [u8],
) -> eclipsefs::Result<usize> {
    if let Some(n) = fs.read().unwrap().read_shared(ino, offset, buf)? {
        return Ok(n);
    }
    fs.write().unwrap().read(ino, offset, buf)
}

/// Start [`READERS`] threads, which end when the sender is dropped.
fn spawn_readers() -> mpsc::Sender<ReadJob> {
    let (tx, rx) = mpsc::channel::<ReadJob>();
    let rx = Arc::new(Mutex::new(rx));
    for _ in 0..READERS {
        let rx = rx.clone();
        std::thread::spawn(move || loop {
            // The guard goes before the job runs, so the next idle thread
            // can take the next request meanwhile.
            let job = rx.lock().unwrap().recv();
            match job {
                Ok(job) => job(),
                Err(_) => break,
            }
        });
    }
    tx
}

/// FUSE calls the root inode 1; EclipseFS has its own number for it.
///
/// The swap is safe in both directions only because **no inode EclipseFS can
/// hand out is 1**: the lowest it allocates is `cowfmt::FIRST_INO` (256, the
/// root directory of every subvolume) and `cow.rs` refuses a handle below it,
/// while the classic format numbers its root 1 and the swap is then the
/// identity. If anything ever lowered `FIRST_INO` to 1, a file of subvolume 5
/// would reach the kernel wearing `FUSE_ROOT_ID` and every operation on it
/// would be redirected to the root directory. `to_fs_ino` and `to_fuse_ino`
/// are a bijection on what the filesystem can produce, and `mapping_tests`
/// holds that premise rather than the conclusion alone.
fn to_fs_ino(root: u64, fuse_ino: u64) -> u64 {
    if fuse_ino == fuser::FUSE_ROOT_ID {
        root
    } else {
        fuse_ino
    }
}

/// The inverse of [`to_fs_ino`].
fn to_fuse_ino(root: u64, ino: u64) -> u64 {
    if ino == root {
        fuser::FUSE_ROOT_ID
    } else {
        ino
    }
}

/// The attributes FUSE gets for an inode.
///
/// `perm` is masked because `FileAttr::perm` is twelve bits and `st.mode`
/// carries the file type above them: unmasked, a directory's `S_IFDIR` would
/// land in the permission bits. `blocks` is in **512-byte** units whatever
/// `blksize` says, which is what `stat(2)` specifies and what `du` divides by.
/// `crtime` has no EclipseFS field behind it and reports `ctime`, which is the
/// closest thing on disk; only macOS asks for it.
fn attr_of(root: u64, st: &InodeStat) -> FileAttr {
    FileAttr {
        ino: to_fuse_ino(root, st.ino),
        size: st.size,
        blocks: st.nbytes.div_ceil(512),
        atime: time(st.atime),
        mtime: time(st.mtime),
        ctime: time(st.ctime),
        crtime: time(st.ctime),
        kind: file_type(st.kind),
        perm: (st.mode & 0o7777) as u16,
        nlink: st.nlink,
        uid: st.uid,
        gid: st.gid,
        rdev: st.rdev as u32,
        blksize: 4096,
        flags: 0,
    }
}

impl Fuse {
    fn ino(&self, fuse_ino: u64) -> u64 {
        to_fs_ino(self.root, fuse_ino)
    }

    fn fuse_ino(&self, ino: u64) -> u64 {
        to_fuse_ino(self.root, ino)
    }

    fn attr(&self, st: &InodeStat) -> FileAttr {
        attr_of(self.root, st)
    }

    fn stat(&self, fs: &mut EclipseFS, ino: u64) -> Result<FileAttr, i32> {
        fs.stat(ino).map(|st| self.attr(&st)).map_err(errno)
    }

    /// Create `name` in `parent` owned by the caller, and return its
    /// attributes.
    fn make(
        &self,
        req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        kind: FileKind,
        mode: u32,
        rdev: u64,
    ) -> Result<FileAttr, i32> {
        if too_long(&[name]) {
            return Err(libc::ENAMETOOLONG);
        }
        let name = name.as_bytes();
        let mut fs = self.fs.write().unwrap();
        let ino = fs
            .create(self.ino(parent), name, kind, mode & 0o7777, rdev)
            .map_err(errno)?;
        fs.set_attr(ino, None, Some(req.uid()), Some(req.gid()), None, None)
            .map_err(errno)?;
        self.stat(&mut fs, ino)
    }
}

impl Filesystem for Fuse {
    fn init(&mut self, _req: &Request<'_>, config: &mut KernelConfig) -> Result<(), i32> {
        // Same request sizes a block filesystem sees from the page cache.
        let _ = config.set_max_write(1 << 20);
        let _ = config.set_max_readahead(1 << 20);
        if self.writeback_cache {
            // Buffered writes stay in the page cache and reach the driver
            // in large pieces, as with ext4/xfs/btrfs.
            let _ = config.add_capabilities(fuser::consts::FUSE_WRITEBACK_CACHE);
        }
        Ok(())
    }

    fn destroy(&mut self) {
        if let Err(e) = self.fs.write().unwrap().sync() {
            eprintln!("eclipsefs-fuse: final commit failed: {:?}", e);
        }
    }

    fn lookup(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        if too_long(&[name]) {
            return reply.error(libc::ENAMETOOLONG);
        }
        let name = name.as_bytes();
        let mut fs = self.fs.write().unwrap();
        match fs
            .lookup(self.ino(parent), name)
            .map_err(errno)
            .and_then(|ino| self.stat(&mut fs, ino))
        {
            Ok(attr) => reply.entry(&TTL, &attr, 0),
            Err(e) => reply.error(e),
        }
    }

    fn forget(&mut self, _req: &Request<'_>, ino: u64, _nlookup: u64) {
        self.gone.remove(&ino);
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        let mut fs = self.fs.write().unwrap();
        match self.stat(&mut fs, self.ino(ino)) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(libc::ENOENT) if self.gone.contains_key(&ino) => reply.attr(&TTL, &self.gone[&ino]),
            Err(e) => reply.error(e),
        }
    }

    fn setattr(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        if let Some(attr) = self.gone.get_mut(&ino) {
            // Only the kernel's view of it is left.
            if let Some(m) = mode {
                attr.perm = (m & 0o7777) as u16;
            }
            if let Some(t) = mtime {
                attr.mtime = time(to_time(t));
            }
            if let Some(t) = atime {
                attr.atime = time(to_time(t));
            }
            return reply.attr(&TTL, attr);
        }
        let ino = self.ino(ino);
        let mut fs = self.fs.write().unwrap();
        let r = (|| {
            if let Some(size) = size {
                fs.truncate(ino, size)?;
            }
            if mode.is_some()
                || uid.is_some()
                || gid.is_some()
                || atime.is_some()
                || mtime.is_some()
            {
                fs.set_attr(
                    ino,
                    mode.map(|m| m & 0o7777),
                    uid,
                    gid,
                    atime.map(to_time),
                    mtime.map(to_time),
                )?;
            }
            Ok(())
        })()
        .map_err(errno)
        .and_then(|()| self.stat(&mut fs, ino));
        match r {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e),
        }
    }

    fn readlink(&mut self, _req: &Request<'_>, ino: u64, reply: ReplyData) {
        match self.fs.write().unwrap().read_link(self.ino(ino)) {
            Ok(target) => reply.data(&target),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn mknod(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
        reply: ReplyEntry,
    ) {
        let kind = FileKind::from_mode(mode);
        match self.make(req, parent, name, kind, mode & !umask, rdev as u64) {
            Ok(attr) => reply.entry(&TTL, &attr, 0),
            Err(e) => reply.error(e),
        }
    }

    fn mkdir(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        match self.make(req, parent, name, FileKind::Dir, mode & !umask, 0) {
            Ok(attr) => reply.entry(&TTL, &attr, 0),
            Err(e) => reply.error(e),
        }
    }

    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        if too_long(&[name]) {
            return reply.error(libc::ENAMETOOLONG);
        }
        let name = name.as_bytes();
        let dir = self.ino(parent);
        let mut fs = self.fs.write().unwrap();
        let before = fs.lookup(dir, name).and_then(|ino| fs.stat(ino));
        match fs.unlink(dir, name) {
            Ok(()) => {
                if let Ok(st) = before {
                    if st.nlink <= 1 || st.kind == FileKind::Dir {
                        let mut attr = self.attr(&st);
                        attr.nlink = 0;
                        self.gone.insert(attr.ino, attr);
                    }
                }
                reply.ok()
            }
            Err(e) => reply.error(errno(e)),
        }
    }

    fn rmdir(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        // EclipseFS removes empty directories with `unlink`, as the kernel
        // adapter does.
        self.unlink(req, parent, name, reply)
    }

    fn symlink(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        link_name: &OsStr,
        target: &Path,
        reply: ReplyEntry,
    ) {
        if too_long(&[link_name]) {
            return reply.error(libc::ENAMETOOLONG);
        }
        let name = link_name.as_bytes();
        let mut fs = self.fs.write().unwrap();
        let r = fs
            .symlink(self.ino(parent), name, target.as_os_str().as_bytes())
            .and_then(|ino| {
                fs.set_attr(ino, None, Some(req.uid()), Some(req.gid()), None, None)?;
                Ok(ino)
            })
            .map_err(errno)
            .and_then(|ino| self.stat(&mut fs, ino));
        match r {
            Ok(attr) => reply.entry(&TTL, &attr, 0),
            Err(e) => reply.error(e),
        }
    }

    fn rename(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        if flags != 0 {
            return reply.error(libc::EINVAL);
        }
        if too_long(&[name, newname]) {
            return reply.error(libc::ENAMETOOLONG);
        }
        let (name, newname) = (name.as_bytes(), newname.as_bytes());
        let (from, to) = (self.ino(parent), self.ino(newparent));
        match self.fs.write().unwrap().rename(from, name, to, newname) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn link(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        newparent: u64,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        if too_long(&[newname]) {
            return reply.error(libc::ENAMETOOLONG);
        }
        let newname = newname.as_bytes();
        let ino = self.ino(ino);
        let mut fs = self.fs.write().unwrap();
        let r = fs
            .link(self.ino(newparent), newname, ino)
            .map_err(errno)
            .and_then(|()| self.stat(&mut fs, ino));
        match r {
            Ok(attr) => reply.entry(&TTL, &attr, 0),
            Err(e) => reply.error(e),
        }
    }

    fn open(&mut self, _req: &Request<'_>, _ino: u64, _flags: i32, reply: ReplyOpen) {
        // Keep the page cache across opens, as a kernel filesystem does.
        reply.opened(0, fuser::consts::FOPEN_KEEP_CACHE);
    }

    fn read(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        let (fs, ino) = (self.fs.clone(), self.ino(ino));
        let job: ReadJob = Box::new(move || {
            let mut buf = vec![0u8; size as usize];
            match read_file(&fs, ino, offset as u64, &mut buf) {
                Ok(n) => reply.data(&buf[..n]),
                Err(e) => reply.error(errno(e)),
            }
        });
        if size < PARALLEL_READ {
            return job();
        }
        // A send fails only when no reader is left (they all panicked); the
        // request is then answered here.
        if let Err(mpsc::SendError(job)) = self.readers.send(job) {
            job();
        }
    }

    fn write(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        match self
            .fs
            .write()
            .unwrap()
            .write(self.ino(ino), offset as u64, data)
        {
            Ok(n) => reply.written(n as u32),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn flush(&mut self, _req: &Request<'_>, _ino: u64, _fh: u64, _lock: u64, reply: ReplyEmpty) {
        // close() does not commit on ext4/xfs/btrfs either.
        reply.ok();
    }

    fn fsync(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let ino = self.ino(ino);
        match self.fs.write().unwrap().fsync(ino) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn fsyncdir(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        fh: u64,
        datasync: bool,
        reply: ReplyEmpty,
    ) {
        self.fsync(req, ino, fh, datasync, reply)
    }

    fn readdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let dir = self.ino(ino);
        let mut fs = self.fs.write().unwrap();
        let entries = match fs.readdir(dir) {
            Ok(entries) => entries,
            Err(e) => return reply.error(errno(e)),
        };
        let parent = fs.parent(dir).unwrap_or(dir);
        let dots = [
            (dir, FileType::Directory, OsString::from(".")),
            (parent, FileType::Directory, OsString::from("..")),
        ];
        let all = dots.into_iter().chain(
            entries
                .into_iter()
                .filter(|e| e.name_bytes != b"." && e.name_bytes != b"..")
                .map(|e| (e.ino, file_type(e.kind), OsString::from_vec(e.name_bytes))),
        );
        for (i, (ino, kind, name)) in all.enumerate().skip(offset as usize) {
            if reply.add(self.fuse_ino(ino), i as i64 + 1, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn statfs(&mut self, _req: &Request<'_>, _ino: u64, reply: ReplyStatfs) {
        let st = self.fs.write().unwrap().fsinfo();
        let bs = st.block_size.max(1);
        let blocks = st.total_bytes / bs;
        let free = st.total_bytes.saturating_sub(st.bytes_used) / bs;
        reply.statfs(
            blocks,
            free,
            st.avail_bytes / bs,
            0,
            0,
            bs as u32,
            255,
            bs as u32,
        );
    }

    fn create(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        match self.make(req, parent, name, FileKind::Regular, mode & !umask, 0) {
            Ok(attr) => reply.created(&TTL, &attr, 0, 0, fuser::consts::FOPEN_KEEP_CACHE),
            Err(e) => reply.error(e),
        }
    }

    fn fallocate(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        length: i64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        match self.fs.write().unwrap().fallocate(
            self.ino(ino),
            mode as u32,
            offset as u64,
            length as u64,
        ) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(e)),
        }
    }
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Readahead
// ---------------------------------------------------------------------------

/// How far ahead of a sequential reader the kernel reads, in KiB.
///
/// FUSE starts every mount at 128 KiB (and `max_readahead` in `init` can
/// only lower it). A program reading 1 MiB at a time then has nothing in
/// flight beyond its own request, and each request waits for the device on
/// its own; ext4 on the same loop device reads 2.5 MiB ahead (the device's
/// `read_ahead_kb`). The window has to be larger than what programs ask for
/// at once (1 MiB: at 1024 the gain is none). Measured on 1 GiB, cold, with
/// the reader threads: about 1000 MiB/s at 128 KiB or 1 MiB, about 2000 at
/// 2 or 4 MiB (ext4-fuse: 2069), 1650 at 8 MiB; random 4 KiB reads stay
/// where they were (7000-7500 IOPS), as the kernel grows the window only
/// for a sequential reader.
const READAHEAD_KIB: u64 = 2048;

/// Where the kernel keeps the readahead window of the filesystem on `dev`:
/// FUSE names a mount's backing device after the anonymous device number
/// it gets (`stat -c %d` of the mountpoint).
fn readahead_knob(dev: u64) -> std::path::PathBuf {
    format!(
        "/sys/class/bdi/{}:{}/read_ahead_kb",
        libc::major(dev),
        libc::minor(dev)
    )
    .into()
}

/// Set the readahead window of the mount at `mountpoint` once it is up.
///
/// It runs beside the session, which `mount2` starts: until the mount is
/// there, `mountpoint` is still the directory it covers (device `under`);
/// and a `stat` of the new root waits for FUSE's `INIT` to be answered, the
/// reply that would otherwise put the window back to 128 KiB.
fn set_readahead(mountpoint: &Path, under: u64, kib: u64) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    for _ in 0..1000 {
        let dev = std::fs::metadata(mountpoint)?.dev();
        if dev != under {
            return std::fs::write(readahead_knob(dev), format!("{}\n", kib));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "the mount did not appear",
    ))
}

fn usage() -> ! {
    eprintln!(
        "usage: eclipsefs-fuse [--mkfs] [--commit SECS] [--readahead KIB] [--no-writeback-cache] DEVICE MOUNTPOINT"
    );
    std::process::exit(2);
}

fn main() {
    let mut mkfs = false;
    let mut commit = 5u64;
    let mut writeback_cache = true;
    let mut readahead = READAHEAD_KIB;
    let mut paths = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--mkfs" => mkfs = true,
            "--no-writeback-cache" => writeback_cache = false,
            "--commit" => {
                commit = args
                    .next()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_else(|| usage())
            }
            "--readahead" => {
                readahead = args
                    .next()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_else(|| usage())
            }
            _ if a.starts_with('-') => usage(),
            _ => paths.push(a),
        }
    }
    let [device, mountpoint] = <[String; 2]>::try_from(paths).unwrap_or_else(|_| usage());

    let dev: Arc<dyn BlockDevice> =
        Arc::new(Device::open(Path::new(&device)).unwrap_or_else(|e| {
            eprintln!("eclipsefs-fuse: {}: {}", device, e);
            std::process::exit(1);
        }));
    if mkfs {
        let mut id = [0u8; 16];
        let (s, n) = now();
        id[..8].copy_from_slice(&s.to_le_bytes());
        id[8..12].copy_from_slice(&n.to_le_bytes());
        id[12..].copy_from_slice(&std::process::id().to_le_bytes());
        let uuid = |k: u8| {
            let mut u = id;
            u[15] ^= k;
            u
        };
        eclipsefs::mkfs::format(
            &dev,
            &eclipsefs::mkfs::MkfsOptions {
                label: "eclipsefs".into(),
                fsid: uuid(1),
                chunk_uuid: uuid(2),
                dev_uuid: uuid(3),
                subvol_uuid: uuid(4),
                now: now(),
            },
        )
        .unwrap_or_else(|e| {
            eprintln!("eclipsefs-fuse: mkfs: {:?}", e);
            std::process::exit(1);
        });
    }

    let mut fs = EclipseFS::mount(dev, false).unwrap_or_else(|e| {
        eprintln!("eclipsefs-fuse: mount {}: {:?}", device, e);
        std::process::exit(1);
    });
    fs.set_clock(now);
    if commit > 0 {
        // Operations no longer commit every few dozen calls: the timer
        // below does.
        fs.set_commit_interval(Some(commit));
    }
    let root = fs.root_ino();
    let fs = Arc::new(RwLock::new(fs));

    if commit > 0 {
        let fs = Arc::downgrade(&fs);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            let Some(fs) = fs.upgrade() else { break };
            let r = fs.write().unwrap().commit_if_due();
            if let Err(e) = r {
                eprintln!("eclipsefs-fuse: periodic commit failed: {:?}", e);
            }
        });
    }

    let options = [
        MountOption::FSName(device.clone()),
        MountOption::Subtype("eclipsefs".into()),
        MountOption::AllowOther,
        MountOption::DefaultPermissions,
        MountOption::RW,
    ];
    let fuse = Fuse {
        fs,
        root,
        writeback_cache,
        gone: HashMap::new(),
        readers: spawn_readers(),
    };
    if readahead > 0 {
        use std::os::unix::fs::MetadataExt;
        // The directory's own device, taken before the mount can cover it.
        let under = std::fs::metadata(&mountpoint).map_or(0, |m| m.dev());
        let mountpoint = mountpoint.clone();
        std::thread::spawn(move || {
            if let Err(e) = set_readahead(Path::new(&mountpoint), under, readahead) {
                eprintln!("eclipsefs-fuse: readahead left at the kernel's: {}", e);
            }
        });
    }
    if let Err(e) = fuser::mount2(fuse, &mountpoint, &options) {
        eprintln!("eclipsefs-fuse: {}: {}", mountpoint, e);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests;
