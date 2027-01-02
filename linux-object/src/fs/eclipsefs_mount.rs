//! EclipseFS mount support via the in-tree `eclipsefs` crate.
//!
//! Same shape as `btrfs_mount`: the crate is a `&mut self` filesystem behind
//! one lock, the VFS inodes are `(fs, ino)` pairs, and the block device is the
//! very `DevAdapter` btrfs uses, so both get the same chunking and retries,
//! with EclipseFS's writes held in memory until it syncs and what it reads
//! kept for the next read (`eclipsefs_cache`).
//!
//! Mount options (`-o`): `compress=zlib|lz4|zstd|no` (and `compress-force=`),
//! `subvol=<path>` / `subvolid=<id>` for the subvolume to show as `/`,
//! `degraded` to mount a volume with devices missing, and `device=<dev>` to
//! name a member of a volume, and `commit=<secs>` for how often the open
//! transaction commits (5 by default, as ext4; a kernel task does it, and
//! `fsync` writes the file to the fsync log in between), and `repair` to
//! put right what fsck finds before the filesystem is used (as `btrfs check
//! --repair`; refused read-only, damage it cannot fix is logged and the
//! mount goes on). A volume's other
//! members are also found by
//! scanning every block device the kernel registered, as `btrfs device
//! scan` does. The filesystem ioctls (chattr, reflink, snapshots, quotas,
//! scrub, devices) are in `eclipsefs_ioctl`.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::hash::{BuildHasherDefault, Hasher};

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use eclipsefs::{Compression, EclipseFS, Error as EfsError, FileKind};
use lock::Mutex;
use rcore_fs::vfs::{
    AtimeMode, FileSystem, FileType, FsError, FsInfo, INode, ListedEntries, ListedEntry, Metadata,
    PollStatus, Result, Timespec, XattrCall, XattrOut,
};
// `spin`'s, as `super::yielding` explains: the holder parks with it. Its
// guards are `yielding`'s, which kick the waiters when they go.
use super::yielding::{RwLockReadGuard, RwLockWriteGuard};
use spin::RwLock;
use zcore_drivers::scheme::BlockScheme;

use super::block_mount::{backend_size, device_under_own_cache, MountBackend};
use super::btrfs_mount::DevAdapter;
use super::eclipsefs_cache::BufferCache;
use super::eclipsefs_pending::{Pending, KEEP_MAX, PENDING_LIMIT};
use kernel_hal::user_path::{bytes_to_path, path_to_bytes as on_disk};

fn map_err(e: EfsError) -> FsError {
    match e {
        // An immutable or append-only inode: EPERM, as Linux answers it
        // (as `Unsupported` it reached the caller as ENOSYS).
        eclipsefs::NOT_PERMITTED => FsError::NotPermitted,
        EfsError::Io => FsError::DeviceError,
        EfsError::BadSuperblock => FsError::WrongFs,
        EfsError::Corrupt(msg) => {
            warn!("eclipsefs: corrupt filesystem: {}", msg);
            FsError::DeviceError
        }
        EfsError::Unsupported(msg) => {
            warn!("eclipsefs: unsupported: {}", msg);
            FsError::NotSupported
        }
        EfsError::NotFound => FsError::EntryNotFound,
        EfsError::Exists => FsError::EntryExist,
        EfsError::NotDir => FsError::NotDir,
        EfsError::IsDir => FsError::IsDir,
        EfsError::NotEmpty => FsError::DirNotEmpty,
        EfsError::NoSpace => FsError::NoDeviceSpace,
        EfsError::Invalid => FsError::InvalidParam,
        EfsError::NoKey => FsError::NoKey,
        // `NotSameFs` is the VFS's `EXDEV`, which `no_such_dir_op` passes
        // through: `mv` across subvolumes or encryption policies copies.
        EfsError::CrossDevice => FsError::NotSameFs,
        // `ReadOnly` is the VFS's `EROFS`, on the data path and on
        // directory operations alike.
        EfsError::ReadOnly => FsError::ReadOnly,
        EfsError::Interrupted => FsError::Interrupted,
    }
}

/// `name` as the bytes of a directory entry: at most the format's
/// [`MAX_NAME_LEN`](eclipsefs::format::MAX_NAME_LEN) of them. A longer one
/// is `ENAMETOOLONG`, as ext4 and btrfs answer in lookup and every create;
/// the driver refuses it as invalid, which reached userspace as `EINVAL`
/// (stress-ng's filename stressor probes the longest name by that errno).
fn entry_name(name: &str) -> Result<alloc::borrow::Cow<'_, [u8]>> {
    let bytes = on_disk(name);
    if bytes.len() > eclipsefs::format::MAX_NAME_LEN {
        return Err(FsError::NameTooLong);
    }
    Ok(bytes)
}

fn wall_clock() -> (u64, u32) {
    let now = kernel_hal::timer::wall_clock_now();
    (now.as_secs(), now.subsec_nanos())
}

/// The filesystem's lock: exclusive for everything ([`lock`](Self::lock)),
/// shared for the reads that can run side by side
/// ([`EclipseFS::read_shared`] through [`shared`](Self::shared)).
///
/// Both wait by giving the CPU away ([`super::yielding`]): a holder may be
/// waiting for a disk served from userspace.
///
/// The `RwLock` underneath lets readers in while any reader is inside, so
/// a steady stream of them would keep a writer spinning for ever. A writer
/// that wants in says so first, and while one does, `shared` answers `None`
/// and the reader queues for the exclusive lock behind it instead.
///
/// Writes to regular files are kept outside it, in [`Pending`], and every
/// exclusive holder gets the filesystem with them written in: `lock` and
/// `try_lock` flush them first.
pub(crate) struct FsLock {
    fs: RwLock<EclipseFS>,
    writers: AtomicUsize,
    pub(crate) pending: Pending,
    /// Moves on every time someone gets the filesystem exclusively, before
    /// they can change anything: what [`Stats`] was read under stays good
    /// for as long as this has not moved.
    gen: AtomicU64,
    /// Attributes read through the shared lock, by inode.
    stats: Stats,
}

/// Inode attributes as the tree had them, by inode, each with the
/// [`FsLock::gen`] it was read under.
///
/// A path walk asks for the attributes of every directory on the way, an
/// `open` asks again for the file's, and each was a tree lookup that also
/// queued behind any writer waiting for the lock: on hardware a program that
/// opens thousands of files at start (halloy and its fonts) spent about a
/// millisecond in each `openat` (2026-12-11). An attribute read under the
/// shared lock is the tree's until the next exclusive holder, so it is
/// answered from here while `gen` says nobody has been. What is kept is the
/// tree's: writes kept outside the lock ([`Pending`]) are laid over at every
/// answer, as before.
///
/// Split over a few locks by inode, as [`Live`] is, and dropped whole when
/// a part fills up.
#[derive(Default)]
struct Stats([Mutex<StatsPart>; 16]);

/// By inode, in a hash table: several questions per call are answered from
/// here, and a walk down a tree of a few hundred files was most of each.
type StatsPart =
    hashbrown::HashMap<u64, (u64, eclipsefs::InodeStat), BuildHasherDefault<InoHasher>>;

/// Spreads inode numbers, which come one after another, over the table: a
/// multiplication is enough for a table of at most [`STATS_PART_MAX`].
#[derive(Default)]
struct InoHasher(u64);

impl Hasher for InoHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(b as u64);
        }
    }

    fn write_u64(&mut self, n: u64) {
        // The table takes its slot from the low bits and its tag from the
        // high ones: fold the product so that both depend on all of `n`.
        let p = (self.0 ^ n) as u128 * 0x9E37_79B9_7F4A_7C15;
        self.0 = (p as u64) ^ (p >> 64) as u64;
    }
}

/// Whether [`Stats`] answers: on by default, `EFSSTATS=0` at boot reads
/// every attribute from the tree, as before.
static STATS_ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

/// Turn the attribute cache of EclipseFS mounts on or off (`EFSSTATS=0`).
pub fn set_stat_cache(on: bool) {
    STATS_ON.store(on, Ordering::Relaxed);
}

/// Whether a reader that finds a writer waiting waits for it and then reads
/// shared ([`FsLock::shared`]): on by default, `EFSREADWAIT=0` at boot sends
/// it the exclusive way, as before.
static READ_AFTER_WRITERS: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(true);

/// Turn [`READ_AFTER_WRITERS`] on or off (`EFSREADWAIT=0`).
pub fn set_read_after_writers(on: bool) {
    READ_AFTER_WRITERS.store(on, Ordering::Relaxed);
}

/// Most attributes kept in one part of [`Stats`].
const STATS_PART_MAX: usize = 512;

impl Stats {
    fn part(&self, ino: u64) -> &Mutex<StatsPart> {
        &self.0[(ino ^ (ino >> 4)) as usize % self.0.len()]
    }

    fn get(&self, ino: u64, gen: u64) -> Option<eclipsefs::InodeStat> {
        if !STATS_ON.load(Ordering::Relaxed) {
            return None;
        }
        match self.part(ino).lock().get(&ino) {
            Some((g, st)) if *g == gen => Some(st.clone()),
            _ => None,
        }
    }

    fn keep(&self, gen: u64, st: &eclipsefs::InodeStat) {
        if !STATS_ON.load(Ordering::Relaxed) {
            return;
        }
        let mut part = self.part(st.ino).lock();
        if part.len() >= STATS_PART_MAX && !part.contains_key(&st.ino) {
            part.retain(|_, (g, _)| *g == gen);
            if part.len() >= STATS_PART_MAX {
                part.clear();
            }
        }
        part.insert(st.ino, (gen, st.clone()));
    }
}

impl FsLock {
    fn new(fs: EclipseFS) -> Self {
        Self {
            pending: Pending::new(),
            fs: RwLock::new(fs),
            writers: AtomicUsize::new(0),
            gen: AtomicU64::new(0),
            stats: Stats::default(),
        }
    }

    /// The filesystem, exclusively, with every kept write in it.
    #[track_caller]
    pub(crate) fn lock(&self) -> RwLockWriteGuard<'_, EclipseFS> {
        self.writers.fetch_add(1, Ordering::SeqCst);
        let mut g = super::yielding::write(&self.fs);
        self.gen.fetch_add(1, Ordering::SeqCst);
        self.writers.fetch_sub(1, Ordering::SeqCst);
        self.pending.flush(&mut g);
        g
    }

    /// The filesystem exclusively if nobody has it, else `None`: for the
    /// committer, which must not wait. A holder may be parked inside a read
    /// of a disk served from userspace, whose wait runs the other tasks of
    /// this CPU (`loader/src/linux/block_serve.rs`): a task that spun on
    /// the lock then would keep the CPU from the driver for ever.
    pub(crate) fn try_lock(&self) -> Option<RwLockWriteGuard<'_, EclipseFS>> {
        let mut g = super::yielding::try_write(&self.fs)?;
        self.gen.fetch_add(1, Ordering::SeqCst);
        self.pending.flush(&mut g);
        Some(g)
    }

    /// The filesystem for the committer's tick: [`try_lock`](Self::try_lock),
    /// and after [`COMMIT_MISSES`] ticks in a row that found it busy,
    /// [`lock`](Self::lock). `try_lock` takes no turn among the writers, so
    /// readers that always hold the lock shared between them (a build
    /// reading sources on several CPUs) made every tick miss, and the kept
    /// writes and the open transaction stayed in memory for as long as they
    /// read, whatever `commit=` said. `lock` gives the CPU away while it
    /// waits (`super::yielding`), which a kernel task may do, and holds new
    /// readers back until it is in.
    fn commit_lock(&self, missed: &mut u32) -> Option<RwLockWriteGuard<'_, EclipseFS>> {
        if let Some(g) = self.try_lock() {
            *missed = 0;
            return Some(g);
        }
        *missed += 1;
        if *missed < COMMIT_MISSES {
            return None;
        }
        *missed = 0;
        Some(self.lock())
    }

    /// [`EclipseFS::stat_shared`] of `ino` through `fs`, this lock held
    /// shared: what [`Stats`] keeps, or read from the tree and kept.
    fn stat_shared(&self, fs: &EclipseFS, ino: u64) -> Result<Option<eclipsefs::InodeStat>> {
        // No exclusive holder until `fs` goes: `gen` cannot move meanwhile.
        let gen = self.gen.load(Ordering::SeqCst);
        if let Some(st) = self.stats.get(ino, gen) {
            return Ok(Some(st));
        }
        let st = fs.stat_shared(ino).map_err(map_err)?;
        if let Some(st) = &st {
            self.stats.keep(gen, st);
        }
        Ok(st)
    }

    /// The filesystem shared with other readers.
    ///
    /// With a writer waiting, the reader waits for it and then reads
    /// shared, beside the other readers. It used to take the exclusive lock
    /// instead, and then every reader that came while one thread wrote went
    /// through one at a time, each behind the last (a program opening
    /// thousands of fonts on several threads while anything wrote: ~1 ms an
    /// `openat` on hardware, 2026-12-11). `EFSREADWAIT=0` goes back to that
    /// (`None` here, and the caller's exclusive way).
    #[track_caller]
    pub(crate) fn shared(&self) -> Option<RwLockReadGuard<'_, EclipseFS>> {
        if READ_AFTER_WRITERS.load(Ordering::Relaxed) {
            return Some(super::yielding::read_after_writers(&self.fs, || {
                self.writers.load(Ordering::SeqCst) != 0
            }));
        }
        if self.writers.load(Ordering::SeqCst) != 0 {
            return None;
        }
        Some(super::yielding::read(&self.fs))
    }

    /// The filesystem shared, even with a writer waiting: for a write to be
    /// kept (see [`Pending`]), which holds it for a moment. Sent to the
    /// exclusive way instead, it would wait behind that writer, flush what
    /// every other writer kept and write itself in, so that while one
    /// writer flushed, all the others queued up behind it doing the same.
    #[track_caller]
    fn shared_to_keep(&self) -> RwLockReadGuard<'_, EclipseFS> {
        super::yielding::read(&self.fs)
    }
}

impl Drop for FsLock {
    /// Kept writes go in before the filesystem goes (its own drop commits).
    fn drop(&mut self) {
        let fs = self.fs.get_mut();
        self.pending.flush(fs);
    }
}

/// A directory's entries as `(name, ino, kind)`, in on-disk order. The
/// kind is the directory item's, which is what `getdents` needs for
/// `d_type`: asking each entry's inode for it was a `stat` per name.
type Listing = Arc<Vec<(String, u64, FileKind)>>;

/// A directory's entries for `getdents`: `.`, `..`, then its kept listing.
struct KeptEntries {
    this: u64,
    parent: u64,
    listing: Listing,
}

impl ListedEntries for KeptEntries {
    fn len(&self) -> usize {
        self.listing.len() + 2
    }

    fn get(&self, i: usize) -> Option<ListedEntry> {
        let (name, inode, type_) = match i {
            0 => (String::from("."), self.this, FileType::Dir),
            1 => (String::from(".."), self.parent, FileType::Dir),
            _ => {
                let (name, ino, kind) = self.listing.get(i - 2)?;
                (name.clone(), *ino, vfs_type(*kind))
            }
        };
        Some(ListedEntry {
            inode: inode as usize,
            type_,
            name,
        })
    }
}

pub struct EclipseMountFs {
    pub(crate) inner: FsLock,
    /// Mounted read-only: the ioctls that change anything refuse (EROFS).
    pub(crate) read_only: bool,
    /// What `/` of this mount is: the default subvolume's root directory,
    /// or the one `subvol=`/`subvolid=` named.
    root: u64,
    /// Set once, by `Arc::new_cyclic`: every inode made takes a strong
    /// reference from it, and a lock here was one more that every path
    /// walk on every CPU went through.
    this: Weak<Self>,
    /// Directory listings by inode, so `getdents` over a big directory is not
    /// one full listing per entry. Dropped on any change to that directory.
    dir_cache: Mutex<BTreeMap<u64, Listing>>,
    /// How many `EclipseMountINode`s of each inode are alive: an open file
    /// holds one. The filesystem asks before freeing a file whose last name
    /// goes (`EclipseFS::set_open_check`), and keeps a held one to its last
    /// close, as Linux does. Locked with `inner` held, never the other way
    /// round, so an inode may drop anywhere.
    live: Arc<Live>,
    /// The buffer caches of the mount's devices, for
    /// [`write_back`](Self::write_back).
    caches: Vec<Arc<BufferCache>>,
    /// `st_dev` of every file of this mount: an anonymous device of its
    /// own ([`rcore_fs::vfs::anon_dev`]). Every EclipseFS said 0, so two
    /// mounts of it had files with one `(st_dev, st_ino)`: one file to the
    /// record locks, `flock`, the `O_APPEND` turn, the exec image cache and
    /// `rename`'s loop check.
    dev: usize,
    /// Regular files known to have no set-id bit and no
    /// `security.capability`, so a write has nothing to take off them
    /// (Linux's `S_NOSEC`): without it every write looked both up.
    pub(crate) nosec: Mutex<alloc::collections::BTreeSet<u64>>,
}

/// The count of `EclipseMountINode`s alive per inode, split over a few
/// locks by inode number: every lookup makes one and drops one, and with
/// a single lock the CPUs walking paths side by side queued on it.
#[derive(Default)]
pub(crate) struct Live([Mutex<BTreeMap<u64, usize>>; 16]);

impl Live {
    fn shard(&self, ino: u64) -> &Mutex<BTreeMap<u64, usize>> {
        &self.0[(ino ^ (ino >> 4)) as usize % self.0.len()]
    }

    /// One more alive; whether it is the first.
    fn hold(&self, ino: u64) -> bool {
        let mut live = self.shard(ino).lock();
        let n = live.entry(ino).or_default();
        *n += 1;
        *n == 1
    }

    fn release(&self, ino: u64) {
        let mut live = self.shard(ino).lock();
        if let Some(n) = live.get_mut(&ino) {
            *n -= 1;
            if *n == 0 {
                live.remove(&ino);
            }
        }
    }

    fn held(&self, ino: u64) -> bool {
        self.shard(ino).lock().contains_key(&ino)
    }
}

/// Block devices the kernel found at boot, by name (`sda2`), for the
/// device scan that puts a volume together and for `device=`.
static BLOCK_DEVICES: Mutex<Vec<(String, Arc<dyn BlockScheme>)>> = Mutex::new(Vec::new());

/// Remember a block device for the volume scan (see [`BLOCK_DEVICES`]).
pub(crate) fn register_block_device(name: &str, block: Arc<dyn BlockScheme>) {
    let mut devs = BLOCK_DEVICES.lock();
    devs.retain(|(n, _)| n != name);
    devs.push((String::from(name), block));
}

/// Forget a block device that went away.
///
/// A hot-plugged disk leaves on its own, and the name it had goes back into
/// circulation: leaving its entry here would hand the next disk to carry that
/// name a driver for the one that is gone, and `volume_members` searches only
/// this registry.
pub(crate) fn forget_block_device(name: &str) {
    BLOCK_DEVICES.lock().retain(|(n, _)| n != name);
}

/// The EclipseFS `-o` options this adapter understands.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct EfsOptions {
    /// `compress=`: `Some(None)` is `compress=no`.
    pub compress: Option<Option<Compression>>,
    pub degraded: bool,
    /// `device=` names, basename only (`/dev/sdb1` -> `sdb1`).
    pub devices: Vec<String>,
    pub subvol: Option<String>,
    pub subvolid: Option<u64>,
    /// `commit=`: seconds between commits.
    pub commit: Option<u64>,
    /// `repair`: run the offline repair at mount.
    pub repair: bool,
}

/// Buffered bytes on a device past which a writer writes them out itself
/// once it has let go of the filesystem's lock ([`EclipseMountFs::write_back`]):
/// a quarter of what the cache holds before a write has to do it with the
/// lock held.
const WRITE_BACK_ABOVE: usize = super::eclipsefs_cache::DIRTY_LIMIT / 4;

/// Committer ticks (a second each) in a row that may find the filesystem's
/// lock busy before the committer waits for it (see `FsLock::commit_lock`).
const COMMIT_MISSES: u32 = 5;

/// Seconds between commits when `commit=` does not say (ext4's default).
pub(crate) const DEFAULT_COMMIT_SECS: u64 = 5;

impl EfsOptions {
    /// Read the comma-separated `data` of mount(2). Options of the generic
    /// layer (`ro`, `noatime`, ...) are left to it; an EclipseFS option with
    /// a bad value is an error, as on btrfs.
    pub(crate) fn parse(data: &str) -> Result<Self> {
        let mut o = Self::default();
        for opt in data.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (key, value) = match opt.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (opt, None),
            };
            match (key, value) {
                ("compress" | "compress-force", None) => {
                    o.compress = Some(Some(Compression::Zlib));
                }
                ("compress" | "compress-force", Some(v)) => {
                    // btrfs accepts a level after a colon (`zstd:3`).
                    let algo = v.split(':').next().unwrap_or("");
                    o.compress = Some(match algo {
                        "no" | "none" => None,
                        name => Some(Compression::from_name(name).ok_or(FsError::InvalidParam)?),
                    });
                }
                ("degraded", None) => o.degraded = true,
                ("repair", None) => o.repair = true,
                ("device", Some(v)) if !v.is_empty() => {
                    let name = v.rsplit('/').next().unwrap_or(v);
                    o.devices.push(String::from(name));
                }
                ("subvol", Some(v)) => o.subvol = Some(String::from(v)),
                ("subvolid", Some(v)) => {
                    o.subvolid = Some(v.parse().map_err(|_| FsError::InvalidParam)?);
                }
                ("commit", Some(v)) => {
                    // btrfs: 0 means the default.
                    let secs: u64 = v.parse().map_err(|_| FsError::InvalidParam)?;
                    o.commit = Some(if secs == 0 { DEFAULT_COMMIT_SECS } else { secs });
                }
                ("device" | "subvol" | "subvolid" | "commit" | "repair", _) => {
                    return Err(FsError::InvalidParam)
                }
                _ => {}
            }
        }
        Ok(o)
    }
}

/// The device EclipseFS reads and writes: the mount's disk, behind the
/// block cache and btrfs's chunking and retries, with its writes held in
/// memory until the filesystem syncs and what it reads kept for the next
/// read ([`BufferCache`]).
pub(super) fn adapter(backend: &MountBackend) -> Result<Arc<BufferCache>> {
    let size = backend_size(backend)?;
    let device = device_under_own_cache(backend)?;
    let disk: Arc<dyn eclipsefs::BlockDevice> =
        Arc::new(DevAdapter::for_backend(device, size, backend));
    Ok(Arc::new(BufferCache::new(disk)))
}

/// The other members of the volume `main` belongs to: the `device=` ones
/// first, then every registered block device whose superblock carries the
/// same filesystem uuid, one per device id.
fn volume_members(
    main: &Arc<BufferCache>,
    probe: &eclipsefs::DeviceProbe,
    opts: &EfsOptions,
) -> Vec<Arc<BufferCache>> {
    let registered: Vec<(String, Arc<dyn BlockScheme>)> = BLOCK_DEVICES.lock().clone();
    let named = opts
        .devices
        .iter()
        .filter_map(|want| registered.iter().find(|(n, _)| n == want));
    let rest = registered.iter().filter(|(n, _)| !opts.devices.contains(n));
    let mut ids = alloc::vec![probe.devid];
    let mut devs = alloc::vec![main.clone()];
    for (name, block) in named.chain(rest) {
        if !probe_eclipsefs_superblock(block) {
            continue;
        }
        let Ok(dev) = adapter(&MountBackend::Block(block.clone())) else {
            continue;
        };
        match eclipsefs::probe(&*dev) {
            Ok(p) if p.uuid == probe.uuid && !ids.contains(&p.devid) => {
                warn!(
                    "eclipsefs: device {} of the volume is /dev/{}",
                    p.devid, name
                );
                ids.push(p.devid);
                devs.push(dev);
            }
            _ => {}
        }
    }
    devs
}

impl EclipseMountFs {
    #[cfg(test)]
    pub fn open(backend: &MountBackend, read_only: bool) -> Result<Arc<Self>> {
        Self::open_with(backend, read_only, &EfsOptions::default())
    }

    pub(crate) fn open_with(
        backend: &MountBackend,
        read_only: bool,
        opts: &EfsOptions,
    ) -> Result<Arc<Self>> {
        let size = backend_size(backend)?;
        let adapter = adapter(backend)?;
        warn!(
            "eclipsefs: mounting, device size = {:#x} ({} MiB), read_only={}",
            size,
            size / (1024 * 1024),
            read_only
        );
        let probe = eclipsefs::probe(&*adapter).map_err(map_err)?;
        let mut caches = alloc::vec![adapter.clone()];
        let mut fs = if probe.num_devices > 1 || opts.degraded {
            let members = volume_members(&adapter, &probe, opts);
            caches = members.clone();
            let devs: Vec<Arc<dyn eclipsefs::BlockDevice>> = members
                .into_iter()
                .map(|d| d as Arc<dyn eclipsefs::BlockDevice>)
                .collect();
            warn!(
                "eclipsefs: volume of {} devices, {} found{}",
                probe.num_devices,
                devs.len(),
                if opts.degraded { " (degraded)" } else { "" }
            );
            if devs.len() < probe.num_devices as usize && !opts.degraded {
                warn!("eclipsefs: devices of the volume are missing; mount -o degraded to use it");
                return Err(FsError::InvalidParam);
            }
            if opts.degraded {
                EclipseFS::mount_degraded(devs, read_only)
            } else {
                EclipseFS::mount_devices(devs, read_only)
            }
        } else {
            EclipseFS::mount(adapter, read_only)
        }
        .map_err(map_err)?;
        fs.set_clock(wall_clock);
        // A reflink of many extents stops for a caller being killed.
        fs.set_interrupt(super::btrfs_mount::fatal_signal_pending);
        // Nonces of encrypted inodes.
        fs.set_random(kernel_hal::rand::fill_random);
        if let Some(algo) = opts.compress {
            fs.set_mount_compression(algo).map_err(map_err)?;
        }
        if opts.repair {
            if read_only {
                warn!("eclipsefs: repair needs a read-write mount");
                return Err(FsError::InvalidParam);
            }
            let r = fs.repair().map_err(map_err)?;
            warn!("eclipsefs: repair: {:?}", r);
            if let Some(why) = r.still_damaged {
                warn!("eclipsefs: repair could not fix everything: {}", why);
            }
        }
        let root = mount_root(&mut fs, opts)?;
        let live: Arc<Live> = Arc::default();
        let held = live.clone();
        fs.set_open_check(Some(Arc::new(move |h| held.held(h))));
        if !read_only {
            fs.set_commit_interval(Some(opts.commit.unwrap_or(DEFAULT_COMMIT_SECS)));
            match fs.grow_to_device() {
                Ok(true) => warn!("eclipsefs: filesystem expanded to device size"),
                Ok(false) => {}
                Err(e) => warn!("eclipsefs: grow_to_device failed: {:?}", e),
            }
        }
        let arc = Arc::new_cyclic(|this| Self {
            inner: FsLock::new(fs),
            read_only,
            root,
            this: this.clone(),
            dir_cache: Mutex::new(BTreeMap::new()),
            live,
            caches,
            dev: rcore_fs::vfs::anon_dev(),
            nosec: Mutex::new(alloc::collections::BTreeSet::new()),
        });
        #[cfg(not(test))]
        if !read_only {
            Self::start_committer(Arc::downgrade(&arc));
        }
        Ok(arc)
    }

    /// The kernel task that commits the open transaction every `commit=`
    /// seconds, so that operations do not (and an idle filesystem still
    /// does). It ends with the mount.
    #[cfg(not(test))]
    fn start_committer(fs: Weak<Self>) {
        kernel_hal::thread::spawn(async move {
            let mut missed = 0;
            loop {
                let tick = kernel_hal::timer::timer_now() + core::time::Duration::from_secs(1);
                kernel_hal::thread::sleep_until(tick).await;
                let Some(fs) = fs.upgrade() else { break };
                // What waits goes out first, without the lock: the commit
                // then holds it for its tree nodes only.
                fs.write_back(0);
                // Busy: the next tick commits (see `FsLock::commit_lock`).
                let Some(mut inner) = fs.inner.commit_lock(&mut missed) else {
                    continue;
                };
                if let Err(e) = inner.purge_orphans() {
                    warn!("eclipsefs: freeing closed unlinked files failed: {:?}", e);
                }
                if let Err(e) = inner.commit_if_due() {
                    warn!("eclipsefs: periodic commit failed: {:?}", e);
                }
                // What readers fetched shared since the last tick goes
                // where they read it without a lock.
                inner.adopt_shared();
                // A key removed while files used it: the ones closed since
                // let go of it, and what the kernel still caches of the rest
                // goes with the lock down (a cache holds its file, and the
                // writeback of a dirty page is a filesystem write), so that
                // they can let go of it on the next tick once they close.
                inner.release_closed_keys();
                let users = inner.removed_key_users();
                drop(inner);
                fs.drop_cached(&users);
            }
        });
    }

    /// `st_dev` of the mount's files.
    pub(crate) fn dev(&self) -> usize {
        self.dev
    }

    pub(crate) fn inode(&self, ino: u64) -> Arc<EclipseMountINode> {
        if self.live.hold(ino) {
            self.load_acls(ino);
        }
        Arc::new(EclipseMountINode {
            fs: self.this.upgrade().expect("EclipseMountFs dropped"),
            ino,
        })
    }

    /// The POSIX ACLs of `ino` into the registry the permission checks
    /// read (`super::acl`), as the file comes into use: they are kept on
    /// disk, and a mount had them stored but never enforced. Never called
    /// with `inner` held.
    fn load_acls(&self, ino: u64) {
        for name in [super::acl::ACL_ACCESS, super::acl::ACL_DEFAULT] {
            let shared = self
                .inner
                .shared()
                .and_then(|fs| fs.get_xattr_shared(ino, name).ok().flatten());
            let value = match shared {
                Some(v) => v,
                None => self.inner.lock().get_xattr(ino, name).ok(),
            };
            let acl = value.and_then(|v| super::acl::Acl::parse(&v).ok().flatten());
            // `None` too: a number freed and given again had its old ACLs.
            super::acl::remember(self.dev, ino as usize, name, acl);
        }
    }

    fn listing(&self, dir: u64) -> Result<Listing> {
        if let Some(entries) = self.dir_cache.lock().get(&dir) {
            return Ok(entries.clone());
        }
        // Kept with the lock that read it still held: every change to a
        // directory is made under the exclusive lock and drops its listing
        // after, so a listing kept here is either dropped by that change or
        // read after it. Kept once the lock was let go, one read before a
        // create could land after the create had dropped the old one, and
        // hide the new name until the next change (`ls` missing files).
        // Shared first, as reads are: a listing changes nothing.
        if let Some(fs) = self.inner.shared() {
            if let Some(entries) = fs.readdir_shared(dir).map_err(map_err)? {
                return Ok(self.keep_listing(dir, entries));
            }
        }
        let mut fs = self.inner.lock();
        let entries = fs.readdir(dir).map_err(map_err)?;
        let entries = self.keep_listing(dir, entries);
        drop(fs);
        Ok(entries)
    }

    /// `entries` of `dir` as a [`Listing`], kept for the next `listing`;
    /// called with the lock they were read under still held.
    fn keep_listing(&self, dir: u64, entries: Vec<eclipsefs::DirEntry>) -> Listing {
        // The names as the VFS carries them: one that is not UTF-8 with
        // `user_path`'s escapes, which `on_disk` turns back into its bytes.
        let entries: Listing = Arc::new(
            entries
                .into_iter()
                .map(|e| (bytes_to_path(&e.name_bytes).into_owned(), e.ino, e.kind))
                .collect(),
        );
        self.dir_cache.lock().insert(dir, entries.clone());
        entries
    }

    /// The attributes of `ino`, holding the filesystem shared when that
    /// can answer (see `EclipseFS::stat_shared`).
    fn stat(&self, ino: u64) -> Result<eclipsefs::InodeStat> {
        // Kept attributes, with no lock: good if no exclusive holder came
        // in before the kept writes were laid over them (one that did may
        // have moved those writes into the tree meanwhile).
        let gen = self.inner.gen.load(Ordering::SeqCst);
        if let Some(mut st) = self.inner.stats.get(ino, gen) {
            self.inner.pending.stat_over(&mut st);
            if self.inner.gen.load(Ordering::SeqCst) == gen {
                return Ok(st);
            }
        }
        if let Some(fs) = self.inner.shared() {
            if let Some(mut st) = self.inner.stat_shared(&fs, ino)? {
                // With the lock still held: no flush meanwhile.
                self.inner.pending.stat_over(&mut st);
                return Ok(st);
            }
        }
        self.inner.lock().stat(ino).map_err(map_err)
    }

    /// Keep a write to regular file `ino` outside the lock (see
    /// [`Pending`]); `None` when it has to go the exclusive way: it would
    /// not be allowed as it stands, it is long, or there is no room to keep
    /// it.
    fn write_kept(&self, ino: u64, offset: u64, data: &[u8]) -> Result<Option<usize>> {
        if data.len() >= KEEP_MAX {
            return Ok(None);
        }
        let fs = self.inner.shared_to_keep();
        let Some(size) = fs
            .write_check_shared(ino, offset, data.len() as u64)
            .map_err(map_err)?
        else {
            return Ok(None);
        };
        // With the lock held shared: a truncate cannot come between the
        // size read and the write kept on top of it.
        let room = fs.data_room_bytes();
        if !self
            .inner
            .pending
            .keep(ino, size, offset, data, wall_clock(), room)
        {
            return Ok(None);
        }
        drop(fs);
        if self.inner.pending.bytes() > PENDING_LIMIT {
            // This writer pays for the batch: it goes in now, and out to
            // the disk without the lock.
            drop(self.inner.lock());
            self.write_back(WRITE_BACK_ABOVE);
        }
        Ok(Some(data.len()))
    }

    /// `name` in directory `dir` (`..` is its parent), shared first as
    /// [`stat`](Self::stat): every component of every path walk comes
    /// here, and with the lock taken exclusively they all queued behind
    /// one another and behind any writer.
    fn lookup(&self, dir: u64, name: &str) -> Result<u64> {
        if let Some(fs) = self.inner.shared() {
            let found = match name {
                ".." => fs.parent_shared(dir),
                name => fs.lookup_shared(dir, &*entry_name(name)?),
            };
            if let Some(ino) = found.map_err(map_err)? {
                return Ok(ino);
            }
        }
        let mut fs = self.inner.lock();
        match name {
            ".." => fs.parent(dir),
            name => fs.lookup(dir, &*entry_name(name)?),
        }
        .map_err(map_err)
    }

    /// What the kernel caches of inodes `inos` above the filesystem goes:
    /// their cached paths, and their page caches nothing maps (dirty pages
    /// written back first; an open file reads them again). For a key
    /// that is being removed (`eclipsefs::ioctl::Caller::drop_cached`): the
    /// pages are plaintext, and each cache holds its inode, which the open
    /// check (`live`) would count as a user of the key for ever. Never with
    /// `inner` held: the writeback goes through it.
    pub(crate) fn drop_cached(&self, inos: &[u64]) {
        if inos.is_empty() {
            return;
        }
        let ours = |inode: &Arc<dyn INode>| {
            inode
                .as_any_ref()
                .downcast_ref::<EclipseMountINode>()
                .is_some_and(|e| core::ptr::eq(&*e.fs, self) && inos.contains(&e.ino))
        };
        super::dcache::forget_where(&ours);
        super::file::page_cache_reclaim::forget_where(&ours);
    }

    /// Write the buffered writes of the mount's devices out, if more than
    /// `above` bytes wait on one, **without** the filesystem's lock: called
    /// once a caller has let go of it, so that the disk is waited for by
    /// the writer alone and readers go on meanwhile. What fails here stays
    /// buffered for the commit to write (and report).
    pub(crate) fn write_back(&self, above: usize) {
        for cache in &self.caches {
            if let Err(e) = cache.write_back(above) {
                warn!("eclipsefs: write-back failed, kept for the commit: {:?}", e);
            }
        }
    }

    pub(crate) fn invalidate_all_dirs(&self) {
        self.dir_cache.lock().clear();
    }

    pub(crate) fn invalidate_dir(&self, dir: u64) {
        self.dir_cache.lock().remove(&dir);
    }
}

/// The directory `subvol=`/`subvolid=` name, or the default subvolume's
/// root. `subvol=` is a path from the top subvolume (id 5), as on btrfs.
fn mount_root(fs: &mut EclipseFS, opts: &EfsOptions) -> Result<u64> {
    use eclipsefs::cowfmt::{handle, FIRST_INO, FS_TREE};
    let mut root = match opts.subvolid {
        Some(id) => handle(id, FIRST_INO),
        None if opts.subvol.is_some() => handle(FS_TREE, FIRST_INO),
        None => return Ok(fs.root_ino()),
    };
    if fs.format_version() < 4 {
        return Err(FsError::NotSupported);
    }
    if let Some(path) = &opts.subvol {
        for name in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
            root = fs.lookup(root, &*on_disk(name)).map_err(map_err)?;
        }
    }
    let st = fs.stat(root).map_err(map_err)?;
    if st.kind != FileKind::Dir {
        return Err(FsError::NotDir);
    }
    Ok(root)
}

impl FileSystem for EclipseMountFs {
    /// Reads move access times (relatime by default, `noatime` and
    /// `strictatime` as the mount says).
    fn updates_atime(&self) -> bool {
        true
    }

    fn sync(&self) -> Result<()> {
        // The data first, without the lock: the commit then holds it for
        // its tree nodes only.
        self.write_back(0);
        let mut inner = self.inner.lock();
        inner.purge_orphans().map_err(map_err)?;
        inner.sync().map_err(map_err)
    }

    fn root_inode(&self) -> Arc<dyn INode> {
        self.inode(self.root)
    }

    fn info(&self) -> FsInfo {
        let stat = self.inner.lock().fsinfo();
        let bsize = stat.block_size.max(1);
        let free = stat.total_bytes.saturating_sub(stat.bytes_used) / bsize;
        FsInfo {
            bsize: bsize as usize,
            frsize: bsize as usize,
            blocks: (stat.total_bytes / bsize) as usize,
            bfree: free as usize,
            // Less the blocks kept for the tree, which no file gets
            // (generic/103 reserves what this says, less 512 KiB).
            bavail: (stat.avail_bytes / bsize) as usize,
            files: 0,
            ffree: 0,
            namemax: 255,
            ftype: rcore_fs::vfs::EXT4_SUPER_MAGIC,
        }
    }
}

pub(crate) struct EclipseMountINode {
    pub(crate) fs: Arc<EclipseMountFs>,
    pub(crate) ino: u64,
}

impl Drop for EclipseMountINode {
    /// Gives back what `EclipseMountFs::inode` counted. A file this was the
    /// last holder of after its last name went is freed by the committer or
    /// the next `sync`, not here: this can run with `inner` held.
    fn drop(&mut self) {
        self.fs.live.release(self.ino);
    }
}

fn vfs_type(kind: FileKind) -> FileType {
    match kind {
        FileKind::Regular => FileType::File,
        FileKind::Dir => FileType::Dir,
        FileKind::Symlink => FileType::SymLink,
        FileKind::CharDevice => FileType::CharDevice,
        FileKind::BlockDevice => FileType::BlockDevice,
        FileKind::Fifo => FileType::NamedPipe,
        FileKind::Socket => FileType::Socket,
    }
}

fn efs_kind(type_: FileType) -> FileKind {
    match type_ {
        FileType::File => FileKind::Regular,
        FileType::Dir => FileKind::Dir,
        FileType::SymLink => FileKind::Symlink,
        FileType::CharDevice => FileKind::CharDevice,
        FileType::BlockDevice => FileKind::BlockDevice,
        FileType::NamedPipe => FileKind::Fifo,
        FileType::Socket => FileKind::Socket,
    }
}

fn ts((sec, nsec): (u64, u32)) -> Timespec {
    Timespec {
        sec: sec as i64,
        nsec: nsec as i32,
    }
}

fn stat_to_metadata(st: &eclipsefs::InodeStat, dev: usize) -> Metadata {
    Metadata {
        dev,
        inode: st.ino as usize,
        size: st.size as usize,
        // `st_blksize`, the filesystem's block (the "preferred block size
        // for efficient filesystem I/O", stat(2)); `st_blocks` stays in the
        // 512-byte units stat(2) fixes for it.
        blk_size: eclipsefs::format::BLOCK_SIZE as usize,
        blocks: st.nbytes.div_ceil(512) as usize,
        atime: ts(st.atime),
        mtime: ts(st.mtime),
        ctime: ts(st.ctime),
        type_: vfs_type(st.kind),
        mode: (st.mode & 0o7777) as u16,
        nlinks: st.nlink as usize,
        uid: st.uid as usize,
        gid: st.gid as usize,
        rdev: st.rdev as usize,
    }
}

impl EclipseMountINode {
    fn same_fs<'a>(&self, other: &'a Arc<dyn INode>) -> Result<&'a EclipseMountINode> {
        let other = other
            .downcast_ref::<EclipseMountINode>()
            .ok_or(FsError::NotSameFs)?;
        if !Arc::ptr_eq(&self.fs, &other.fs) {
            return Err(FsError::NotSameFs);
        }
        Ok(other)
    }
}

impl INode for EclipseMountINode {
    /// `page_mkwrite`: a store through a shared mapping is written back
    /// to new blocks, and on a full volume there are none: `SIGBUS`
    /// (generic/173), not a write lost at writeback. Answered `true` when
    /// the volume is busy: the fault may come from a copy made with it held.
    fn may_write_page(&self, offset: usize) -> bool {
        if self.fs.read_only {
            return true;
        }
        let Some(mut fs) = self.fs.inner.try_lock() else {
            return true;
        };
        fs.can_store(self.ino, offset as u64, 4096).unwrap_or(true)
    }

    /// A device node opens the device it names (`chrdev_open`,
    /// generic/184): it opened as the node itself, which no write took.
    fn device_number(&self) -> Option<usize> {
        let st = self.fs.stat(self.ino).ok()?;
        match st.kind {
            FileKind::CharDevice | FileKind::BlockDevice if st.rdev != 0 => Some(st.rdev as usize),
            _ => None,
        }
    }

    /// A read moves the access time by the mount's rule (relatime by
    /// default, generic/003), as Linux's `touch_atime()` does after it.
    fn read_at_atime(&self, offset: usize, buf: &mut [u8], atime: AtimeMode) -> Result<usize> {
        let n = self.read_at(offset, buf)?;
        if atime == AtimeMode::Never || self.fs.read_only {
            return Ok(n);
        }
        let Ok(st) = self.fs.stat(self.ino) else {
            return Ok(n);
        };
        if st.kind != FileKind::Regular {
            return Ok(n);
        }
        let now = wall_clock();
        let moves = match atime {
            AtimeMode::Strict => st.atime != now,
            // `relatime_need_update()`
            _ => {
                st.atime <= st.mtime
                    || st.atime <= st.ctime
                    || now.0.saturating_sub(st.atime.0) >= 24 * 3600
            }
        };
        if moves {
            // A full disk or a frozen file keeps its time: not the reader's
            // error.
            let _ = self.fs.inner.lock().touch_atime(self.ino, now);
        }
        Ok(n)
    }

    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        // Shared first: a regular file whose read needs nothing the
        // exclusive path has (see `EclipseFS::read_shared`).
        if let Some(fs) = self.fs.inner.shared() {
            if let Some(st) = self.fs.inner.stat_shared(&fs, self.ino)? {
                // A symlink's target is file data as well, read the same
                // way: `readlink` of every link on a path walk took the
                // lock exclusively, and moved `gen` for every reader.
                let link = st.kind == FileKind::Symlink
                    && st.size <= eclipsefs::format::MAX_SYMLINK_LEN as u64;
                if st.kind == FileKind::Regular || link {
                    if let Some(n) = fs
                        .read_shared(self.ino, offset as u64, buf)
                        .map_err(map_err)?
                    {
                        // The kept writes over it, the lock still held.
                        return Ok(self.fs.inner.pending.read_over(
                            self.ino,
                            offset as u64,
                            buf,
                            n,
                        ));
                    }
                }
            }
        }
        let mut fs = self.fs.inner.lock();
        let st = fs.stat(self.ino).map_err(map_err)?;
        match st.kind {
            FileKind::Dir => Err(FsError::IsDir),
            FileKind::Symlink => {
                let target = fs.read_link(self.ino).map_err(map_err)?;
                if offset >= target.len() {
                    return Ok(0);
                }
                let n = buf.len().min(target.len() - offset);
                buf[..n].copy_from_slice(&target[offset..offset + n]);
                Ok(n)
            }
            _ => fs.read(self.ino, offset as u64, buf).map_err(map_err),
        }
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        if !buf.is_empty() {
            if let Some(n) = self.fs.write_kept(self.ino, offset as u64, buf)? {
                return Ok(n);
            }
        }
        let mut fs = self.fs.inner.lock();
        let r = match fs.stat(self.ino).map_err(map_err)?.kind {
            FileKind::Dir => Err(FsError::IsDir),
            FileKind::Symlink => fs
                .write_symlink(self.ino, offset as u64, buf)
                .map_err(map_err),
            _ => fs.write(self.ino, offset as u64, buf).map_err(map_err),
        };
        drop(fs);
        // The writer writes its data out itself, with the lock let go.
        self.fs.write_back(WRITE_BACK_ABOVE);
        r
    }

    /// `O_DIRECT`: the data on the disk before the file's extents point
    /// at it, under the lock (kept writes of the file go in first, so none
    /// lands over it later). The disk's error fails the write and the
    /// file keeps what it had there: buffered, the write went through and
    /// the refused blocks were mapped at the next commit (generic/250).
    fn write_direct(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        let mut fs = self.fs.inner.lock();
        if buf.is_empty() || fs.stat(self.ino).map_err(map_err)?.kind != FileKind::Regular {
            drop(fs);
            return self.write_at(offset, buf);
        }
        fs.write_direct(self.ino, offset as u64, buf)
            .map_err(map_err)
    }

    fn poll(&self) -> Result<PollStatus> {
        let st = self.fs.stat(self.ino)?;
        Ok(PollStatus {
            read: true,
            write: st.kind != FileKind::Dir,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(stat_to_metadata(&self.fs.stat(self.ino)?, self.fs.dev))
    }

    fn set_metadata(&self, metadata: &Metadata) -> Result<()> {
        self.fs.nosec.lock().remove(&self.ino);
        let mut fs = self.fs.inner.lock();
        // Only the access time, with the change time as it was: a listing
        // of a directory (`dir_accessed`), which moves no change time.
        // Every call that changes an attribute (`utimensat` too) stamps a
        // new change time first.
        if let Ok(st) = fs.stat(self.ino) {
            let atime = (metadata.atime.sec as u64, metadata.atime.nsec as u32);
            let mtime = (metadata.mtime.sec as u64, metadata.mtime.nsec as u32);
            let ctime = (metadata.ctime.sec as u64, metadata.ctime.nsec as u32);
            if st.atime != atime
                && st.mtime == mtime
                && st.ctime == ctime
                && st.mode & 0o7777 == metadata.mode as u32 & 0o7777
                && st.uid == metadata.uid as u32
                && st.gid == metadata.gid as u32
            {
                return fs.touch_atime(self.ino, atime).map_err(map_err);
            }
        }
        fs.set_attr(
            self.ino,
            Some(metadata.mode as u32),
            Some(metadata.uid as u32),
            Some(metadata.gid as u32),
            Some((metadata.atime.sec as u64, metadata.atime.nsec as u32)),
            Some((metadata.mtime.sec as u64, metadata.mtime.nsec as u32)),
        )
        .map_err(map_err)
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        let ino = match name {
            "." | "" => self.ino,
            name => self.fs.lookup(self.ino, name)?,
        };
        Ok(self.fs.inode(ino))
    }

    /// The name alone: no attributes are read for it (`getdents` asks
    /// for names only, and every one cost a lookup of its inode).
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            // Still there, as `get_entry_with_metadata` finds out.
            0 => self.fs.stat(self.ino).map(|_| String::from(".")),
            1 => self.fs.lookup(self.ino, "..").map(|_| String::from("..")),
            i => {
                let entries = self.fs.listing(self.ino)?;
                let (name, _, _) = entries.get(i - 2).ok_or(FsError::EntryNotFound)?;
                Ok(name.clone())
            }
        }
    }

    fn get_entry_with_metadata(&self, id: usize) -> Result<(Metadata, String)> {
        match id {
            0 => Ok((self.metadata()?, String::from("."))),
            1 => Ok((self.find("..")?.metadata()?, String::from(".."))),
            i => {
                let entries = self.fs.listing(self.ino)?;
                let (name, ino, _) = entries.get(i - 2).ok_or(FsError::EntryNotFound)?;
                Ok((
                    stat_to_metadata(&self.fs.stat(*ino)?, self.fs.dev),
                    name.clone(),
                ))
            }
        }
    }

    /// The listing with no `stat` of any entry: `d_ino` and `d_type` are
    /// in the directory's own items.
    fn entries(&self) -> Option<Result<Arc<dyn ListedEntries>>> {
        Some((|| {
            // The listing the directory cache keeps, shared: a read from 0
            // copies no name; each entry served clones its own.
            let listing = self.fs.listing(self.ino)?;
            let parent = self.fs.lookup(self.ino, "..")?;
            Ok(Arc::new(KeptEntries {
                this: self.ino,
                parent,
                listing,
            }) as Arc<dyn ListedEntries>)
        })())
    }

    fn create2(
        &self,
        name: &str,
        type_: FileType,
        mode: u32,
        data: usize,
    ) -> Result<Arc<dyn INode>> {
        let ino = self
            .fs
            .inner
            .lock()
            .create(
                self.ino,
                &*entry_name(name)?,
                efs_kind(type_),
                mode,
                data as u64,
            )
            .map_err(map_err)?;
        self.fs.invalidate_dir(self.ino);
        Ok(self.fs.inode(ino))
    }

    fn unlink(&self, name: &str) -> Result<()> {
        self.fs
            .inner
            .lock()
            .unlink(self.ino, &*entry_name(name)?)
            .map_err(map_err)?;
        self.fs.invalidate_dir(self.ino);
        Ok(())
    }

    fn link(&self, name: &str, other: &Arc<dyn INode>) -> Result<()> {
        let other = self.same_fs(other)?;
        self.fs
            .inner
            .lock()
            .link(self.ino, &*entry_name(name)?, other.ino)
            .map_err(map_err)?;
        self.fs.invalidate_dir(self.ino);
        Ok(())
    }

    fn move_(&self, old_name: &str, target: &Arc<dyn INode>, new_name: &str) -> Result<()> {
        let target = self.same_fs(target)?;
        self.fs
            .inner
            .lock()
            .rename(
                self.ino,
                &*entry_name(old_name)?,
                target.ino,
                &*entry_name(new_name)?,
            )
            .map_err(map_err)?;
        self.fs.invalidate_dir(self.ino);
        self.fs.invalidate_dir(target.ino);
        Ok(())
    }

    fn resize(&self, len: usize) -> Result<()> {
        self.fs
            .inner
            .lock()
            .truncate(self.ino, len as u64)
            .map_err(map_err)
    }

    /// `fsync`: the file alone through the fsync log when it can, a commit
    /// otherwise (directories, new files, renames...).
    fn sync_all(&self) -> Result<()> {
        // What is buffered goes out first, without the lock (see `sync`).
        self.fs.write_back(0);
        let mut fs = self.fs.inner.lock();
        // What a flush of kept writes could not write, as Linux reports a
        // failed writeback at the next `fsync`.
        if let Some(e) = self.fs.inner.pending.take_error(self.ino) {
            return Err(map_err(e));
        }
        fs.fsync(self.ino).map_err(map_err)
    }

    fn sync_data(&self) -> Result<()> {
        self.sync_all()
    }

    /// The `chattr` flags, for the VFS to act on: an immutable file opens
    /// for reading only, an append-only one for appending only, and
    /// neither is truncated, re-timed or unlinked (`may_open`,
    /// `notify_change`). Without them every open went through and only the
    /// write after it was refused (generic/079).
    fn fs_flags(&self) -> Option<u32> {
        if let Some(fs) = self.fs.inner.shared() {
            if let Ok(Some(f)) = fs.get_flags_shared(self.ino) {
                return Some(f);
            }
        }
        self.fs.inner.lock().get_flags(self.ino).ok()
    }

    /// Whether a write has a set-id bit or `security.capability` to take
    /// off (generic/093): looked up once per file and kept while the answer
    /// is no (`S_NOSEC`); a change of mode or of an attribute forgets it.
    fn privs_to_kill(&self) -> bool {
        if self.fs.nosec.lock().contains(&self.ino) {
            return false;
        }
        let mut fs = self.fs.inner.lock();
        let setid = fs.stat(self.ino).map_or(true, |st| {
            st.mode & 0o6000 != 0 || st.kind != FileKind::Regular
        });
        if setid {
            return true;
        }
        match fs.get_xattr(self.ino, "security.capability") {
            Err(EfsError::NotFound) => {}
            _ => return true,
        }
        drop(fs);
        let mut nosec = self.fs.nosec.lock();
        if nosec.len() >= 4096 {
            nosec.clear();
        }
        nosec.insert(self.ino);
        false
    }

    /// The attributes, for the kernel's own callers (a write taking
    /// `security.capability` off, overlayfs copying up). System calls reach
    /// them through `eclipsefs_xattr`, which also checks who may.
    fn xattr(&self, call: XattrCall<'_>) -> Option<Result<XattrOut>> {
        if matches!(call, XattrCall::Set { .. }) {
            self.fs.nosec.lock().remove(&self.ino);
        }
        if self.fs.read_only && matches!(call, XattrCall::Set { .. } | XattrCall::Remove(_)) {
            return Some(Err(FsError::ReadOnly));
        }
        let mut fs = self.fs.inner.lock();
        Some(match call {
            XattrCall::Get(name) => fs
                .get_xattr(self.ino, name)
                .map(XattrOut::Value)
                .map_err(map_err),
            XattrCall::List => fs.list_xattrs(self.ino).map_err(map_err).map(|names| {
                let mut out = Vec::new();
                for n in names {
                    out.extend_from_slice(n.as_bytes());
                    out.push(0);
                }
                XattrOut::Names(out)
            }),
            XattrCall::Set { name, value, flags } => fs
                .set_xattr(self.ino, name, value, flags)
                .map(|_| XattrOut::Done)
                .map_err(map_err),
            XattrCall::Remove(name) => fs
                .remove_xattr(self.ino, name)
                .map(|_| XattrOut::Done)
                .map_err(map_err),
        })
    }

    /// `FS_IOC_FSSETXATTR` (`xfs_io -c chattr`), which the VFS turns into
    /// these flags; `FS_IOC_SETFLAGS` goes through `eclipsefs_ioctl`.
    fn set_fs_flags(&self, flags: u32) -> Option<Result<()>> {
        if self.fs.read_only {
            return Some(Err(FsError::ReadOnly));
        }
        Some(
            self.fs
                .inner
                .lock()
                .set_flags(self.ino, flags)
                .map_err(map_err),
        )
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        self.fs.clone()
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

/// Whether `inode` is one of a mounted EclipseFS. Its reads hold
/// `EclipseMountFs::inner`, an interrupts-off spinlock (shared when they
/// can), across the device command, which is why `File` queues them first
/// (`disk_read_gate`, with a slot per CPU but one).
pub(super) fn owns(inode: &dyn INode) -> bool {
    inode.downcast_ref::<EclipseMountINode>().is_some()
}

/// Open a mount backend as an EclipseFS filesystem, with the `-o` options
/// in `data` (see the module documentation).
pub fn open_eclipsefs(
    backend: &MountBackend,
    read_only: bool,
    data: &str,
) -> Result<Arc<dyn FileSystem>> {
    let opts = EfsOptions::parse(data)?;
    EclipseMountFs::open_with(backend, read_only, &opts).map(|fs| fs as Arc<dyn FileSystem>)
}

/// Cheap pre-mount probe: does the backing device start with an EclipseFS
/// superblock of a version this kernel reads, that fits on the device? A
/// member of a volume only needs room for its own superblock: the chunk map
/// places the rest.
pub(crate) fn probe_eclipsefs_superblock(block: &Arc<dyn BlockScheme>) -> bool {
    #[repr(align(4096))]
    struct SuperBuf([u8; 4096]);
    let mut sb = SuperBuf([0u8; 4096]);
    for (i, sector) in sb.0.chunks_mut(512).enumerate() {
        if block.read_block(i, sector).is_err() {
            return false;
        }
        if i == 0 && &sector[0..9] != eclipsefs::format::MAGIC {
            return false;
        }
    }
    let device_bytes = block.block_count() as u64 * 512;
    let dev = SuperblockDev {
        block: &sb.0,
        size: device_bytes,
    };
    match eclipsefs::probe(&dev) {
        Ok(p) => p.min_device_bytes > 0 && p.min_device_bytes <= device_bytes,
        Err(_) => false,
    }
}

/// The first block of a device, as a `BlockDevice` for `eclipsefs::probe`.
struct SuperblockDev<'a> {
    block: &'a [u8],
    size: u64,
}

impl eclipsefs::BlockDevice for SuperblockDev<'_> {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> eclipsefs::Result<()> {
        let start = offset as usize;
        let src = self
            .block
            .get(start..start + buf.len())
            .ok_or(EfsError::Io)?;
        buf.copy_from_slice(src);
        Ok(())
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> eclipsefs::Result<()> {
        Err(EfsError::Io)
    }

    fn sync(&self) -> eclipsefs::Result<()> {
        Ok(())
    }

    fn size(&self) -> u64 {
        self.size
    }
}

#[cfg(test)]
pub(crate) mod testdisk {
    //! RAM disks with an EclipseFS on them, for the tests of this adapter
    //! and of `eclipsefs_ioctl`.

    use super::*;
    use alloc::vec;

    pub(crate) struct RamDisk {
        pub(crate) bytes: Mutex<Vec<u8>>,
    }

    impl zcore_drivers::scheme::Scheme for RamDisk {
        fn name(&self) -> &str {
            "ramdisk"
        }
    }

    impl BlockScheme for RamDisk {
        fn read_block(&self, block_id: usize, buf: &mut [u8]) -> zcore_drivers::DeviceResult {
            let d = self.bytes.lock();
            let start = block_id * 512;
            if !buf.len().is_multiple_of(512) || start + buf.len() > d.len() {
                return Err(zcore_drivers::DeviceError::InvalidParam);
            }
            buf.copy_from_slice(&d[start..start + buf.len()]);
            Ok(())
        }
        fn write_block(&self, block_id: usize, buf: &[u8]) -> zcore_drivers::DeviceResult {
            let mut d = self.bytes.lock();
            let start = block_id * 512;
            if !buf.len().is_multiple_of(512) || start + buf.len() > d.len() {
                return Err(zcore_drivers::DeviceError::InvalidParam);
            }
            d[start..start + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&self) -> zcore_drivers::DeviceResult {
            Ok(())
        }
        fn block_count(&self) -> usize {
            self.bytes.lock().len() / 512
        }
    }

    /// `mkfs` straight into the disk's bytes.
    pub(crate) struct Formatter(pub(crate) Arc<RamDisk>);

    impl eclipsefs::BlockDevice for Formatter {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> eclipsefs::Result<()> {
            let d = self.0.bytes.lock();
            let o = offset as usize;
            buf.copy_from_slice(&d[o..o + buf.len()]);
            Ok(())
        }
        fn write_at(&self, offset: u64, buf: &[u8]) -> eclipsefs::Result<()> {
            let mut d = self.0.bytes.lock();
            let o = offset as usize;
            d[o..o + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn sync(&self) -> eclipsefs::Result<()> {
            Ok(())
        }
        fn size(&self) -> u64 {
            self.0.bytes.lock().len() as u64
        }
    }

    pub(crate) fn formatted(bytes: usize) -> Arc<RamDisk> {
        formatted_with(bytes, eclipsefs::mkfs::format)
    }

    pub(crate) fn formatted_with(
        bytes: usize,
        format: fn(
            &dyn eclipsefs::BlockDevice,
            &eclipsefs::mkfs::MkfsOptions,
        ) -> eclipsefs::Result<()>,
    ) -> Arc<RamDisk> {
        let disk = Arc::new(RamDisk {
            bytes: Mutex::new(vec![0u8; bytes]),
        });
        let opts = eclipsefs::mkfs::MkfsOptions {
            label: "ECLIPSE".into(),
            fsid: [9; 16],
            chunk_uuid: [0; 16],
            dev_uuid: [0; 16],
            subvol_uuid: [0; 16],
            now: (1_700_000_000, 0),
        };
        format(&Formatter(disk.clone()), &opts).unwrap();
        disk
    }

    pub(crate) fn blank(bytes: usize) -> Arc<RamDisk> {
        Arc::new(RamDisk {
            bytes: Mutex::new(vec![0u8; bytes]),
        })
    }
}

#[cfg(test)]
#[path = "eclipsefs_mount/cache_tests.rs"]
mod cache_tests;

#[cfg(test)]
#[path = "eclipsefs_mount/direct_tests.rs"]
mod direct_tests;

#[cfg(test)]
mod tests {
    //! The adapter end to end on a RAM disk: format, mount through the same
    //! `MountBackend` the kernel uses, and drive it through `INode`.

    extern crate std;

    use super::testdisk::*;
    use super::*;

    /// The tests that switch [`READ_AFTER_WRITERS`], one at a time: it is
    /// one static for the whole test binary. `cache_tests` switches it too,
    /// under this same lock: with a lock of its own there, one of its tests
    /// turned the wait back on under `a_waiting_writer_is_counted_...`,
    /// whose reader then waited for a writer that waited for it.
    pub(super) static READ_WAIT_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Two mounts are two devices: a file of each with one inode number is
    /// not one file to whatever is keyed by `(st_dev, st_ino)`.
    #[test]
    fn each_mount_is_a_device_of_its_own() {
        let a = EclipseMountFs::open(&MountBackend::Block(formatted(8 << 20)), false).unwrap();
        let b = EclipseMountFs::open(&MountBackend::Block(formatted(8 << 20)), false).unwrap();
        let (a, b) = (
            a.root_inode().metadata().unwrap(),
            b.root_inode().metadata().unwrap(),
        );
        assert_eq!(a.inode, b.inode);
        assert_ne!(a.dev, b.dev);
        assert_ne!(a.dev, 0);
    }

    #[test]
    fn older_v3_images_are_recognised_and_mount() {
        let disk = formatted_with(8 * 1024 * 1024, eclipsefs::mkfs::format_v3);
        let dev: Arc<dyn BlockScheme> = disk.clone();
        assert!(probe_eclipsefs_superblock(&dev));
        {
            let fs = EclipseMountFs::open(&MountBackend::Block(disk.clone()), false).unwrap();
            let f = fs
                .root_inode()
                .create("old", FileType::File, 0o644)
                .unwrap();
            assert_eq!(f.write_at(0, b"v0.3").unwrap(), 4);
            fs.sync().unwrap();
        }
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let mut back = [0u8; 8];
        let n = fs
            .root_inode()
            .find("old")
            .unwrap()
            .read_at(0, &mut back)
            .unwrap();
        assert_eq!(&back[..n], b"v0.3");
    }

    /// ollama's readline history: open `history`, read it, and on every
    /// line write `history.tmp` and rename it over `history`, then read on
    /// to EOF through the fd still open. On Linux that fd is the old file
    /// to its last close; here the rename freed it, and the next read gave
    /// "read /root/.ollama/history: no such file or directory".
    #[test]
    fn a_file_renamed_over_while_open_reads_on_to_its_end() {
        let disk = formatted(16 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let old = b"first line\nsecond line\n";
        root.create("history", FileType::File, 0o600)
            .unwrap()
            .write_at(0, old)
            .unwrap();
        let open = root.find("history").unwrap();
        let mut buf = [0u8; 4096];
        assert_eq!(open.read_at(0, &mut buf).unwrap(), old.len());
        let tmp = root.create("history.tmp", FileType::File, 0o600).unwrap();
        tmp.write_at(0, b"first line\n").unwrap();
        drop(tmp);
        root.move_("history.tmp", &root, "history").unwrap();
        // What bufio asks for next: EOF, not ENOENT.
        assert_eq!(open.read_at(old.len(), &mut buf).unwrap(), 0);
        assert_eq!(open.read_at(0, &mut buf).unwrap(), old.len());
        assert_eq!(&buf[..old.len()], old);
        assert_eq!(open.metadata().unwrap().nlinks, 0);
        let n = root.find("history").unwrap().read_at(0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"first line\n");
        // Closed, the next sync frees it.
        let gone = open.downcast_ref::<EclipseMountINode>().unwrap().ino;
        fs.sync().unwrap();
        assert_eq!(fs.inner.lock().stat(gone).unwrap().nlink, 0, "still open");
        drop(open);
        fs.sync().unwrap();
        assert_eq!(fs.inner.lock().stat(gone).err(), Some(EfsError::NotFound));
        fs.inner.lock().check().unwrap();
    }

    /// The attributes kept between exclusive holders: a second look is
    /// answered from them, and every change shows at once, whether it went
    /// into the tree (chmod, truncate, link, unlink) or was kept outside it
    /// (a short write).
    #[test]
    fn kept_attributes_never_hide_a_change() {
        let disk = formatted(16 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let f = root.create("f", FileType::File, 0o600).unwrap();
        let ino = f.downcast_ref::<EclipseMountINode>().unwrap().ino;
        let first = f.metadata().unwrap();
        let gen = fs.inner.gen.load(Ordering::SeqCst);
        assert!(
            fs.inner.stats.get(ino, gen).is_some(),
            "kept by the first look"
        );
        assert_eq!(f.metadata().unwrap().mode, first.mode);

        let mut m = f.metadata().unwrap();
        m.mode = 0o640;
        f.set_metadata(&m).unwrap();
        assert_eq!(f.metadata().unwrap().mode & 0o777, 0o640);

        f.write_at(0, b"hello").unwrap();
        assert_eq!(f.metadata().unwrap().size, 5, "a kept write");
        f.write_at(5, b" world").unwrap();
        assert_eq!(f.metadata().unwrap().size, 11);

        f.resize(3).unwrap();
        assert_eq!(f.metadata().unwrap().size, 3);

        root.link("g", &f).unwrap();
        assert_eq!(f.metadata().unwrap().nlinks, 2);
        root.unlink("g").unwrap();
        assert_eq!(f.metadata().unwrap().nlinks, 1);

        set_stat_cache(false);
        assert_eq!(f.metadata().unwrap().size, 3, "EFSSTATS=0 reads the tree");
        set_stat_cache(true);
    }

    #[test]
    fn the_probe_recognises_only_eclipsefs() {
        let disk = formatted(8 * 1024 * 1024);
        let dev: Arc<dyn BlockScheme> = disk.clone();
        assert!(probe_eclipsefs_superblock(&dev));
        disk.bytes.lock()[3] = b'X';
        assert!(!probe_eclipsefs_superblock(&dev));
        let blank: Arc<dyn BlockScheme> = Arc::new(RamDisk {
            bytes: Mutex::new(vec![0u8; 1024 * 1024]),
        });
        assert!(!probe_eclipsefs_superblock(&blank));
    }

    #[test]
    fn a_tree_written_through_the_vfs_reads_back_after_remount() {
        let disk = formatted(16 * 1024 * 1024);
        let payload: Vec<u8> = (0..300_000).map(|i| (i % 251) as u8).collect();
        {
            let fs = EclipseMountFs::open(&MountBackend::Block(disk.clone()), false).unwrap();
            let root = fs.root_inode();
            let etc = root.create("etc", FileType::Dir, 0o755).unwrap();
            let f = etc.create("data", FileType::File, 0o644).unwrap();
            let mut off = 0;
            for chunk in payload.chunks(4000) {
                assert_eq!(f.write_at(off, chunk).unwrap(), chunk.len());
                off += chunk.len();
            }
            let l = root.create("lib64", FileType::SymLink, 0o777).unwrap();
            l.write_at(0, b"usr/lib").unwrap();
            etc.move_("data", &root, "moved").unwrap();
            fs.sync().unwrap();
        }
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let names: Vec<String> = (0..4).map(|i| root.get_entry(i).unwrap()).collect();
        assert_eq!(
            names,
            [".", "..", "etc", "lib64"].map(String::from).to_vec()
        );
        assert_eq!(root.get_entry(5).unwrap_err(), FsError::EntryNotFound);
        let f = root.find("moved").unwrap();
        let md = f.metadata().unwrap();
        assert_eq!(md.size, payload.len());
        assert_eq!(md.mode, 0o644);
        let mut back = vec![0u8; payload.len()];
        assert_eq!(f.read_at(0, &mut back).unwrap(), payload.len());
        assert_eq!(back, payload);
        let mut target = [0u8; 16];
        let n = root.find("lib64").unwrap().read_at(0, &mut target).unwrap();
        assert_eq!(&target[..n], b"usr/lib");
        let etc = root.find("etc").unwrap();
        assert_eq!(
            etc.find("..").unwrap().metadata().unwrap().inode,
            root.metadata().unwrap().inode
        );
        assert!(matches!(etc.find("data"), Err(FsError::EntryNotFound)));
        root.unlink("etc").unwrap();
    }

    /// Reads take the lock shared and see what exclusive reads see; while a
    /// writer waits they take it exclusively, behind the writer.
    #[test]
    fn reads_share_the_lock_and_give_way_to_a_waiting_writer() {
        let disk = formatted(16 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let f = root.create("f", FileType::File, 0o644).unwrap();
        let data: Vec<u8> = (0..70_000).map(|i| (i * 7 % 253) as u8).collect();
        assert_eq!(f.write_at(0, &data).unwrap(), data.len());
        let ino = f.downcast_ref::<EclipseMountINode>().unwrap().ino;
        // The write was kept outside the lock; an exclusive holder writes it.
        drop(fs.inner.lock());
        {
            // Two readers at once.
            let a = fs.inner.shared().unwrap();
            let b = fs.inner.shared().unwrap();
            let mut x = vec![0u8; 1000];
            let mut y = vec![0u8; 1000];
            assert_eq!(a.read_shared(ino, 5000, &mut x).unwrap(), Some(1000));
            assert_eq!(b.read_shared(ino, 5000, &mut y).unwrap(), Some(1000));
            assert_eq!((&x[..], &y[..]), (&data[5000..6000], &data[5000..6000]));
        }
        let mut back = vec![0u8; data.len() + 10];
        assert_eq!(f.read_at(0, &mut back).unwrap(), data.len());
        assert_eq!(&back[..data.len()], &data[..]);
        assert_eq!(f.metadata().unwrap().size, data.len());
        // A writer waiting, with `EFSREADWAIT=0`: readers do not get in
        // ahead of it, and go the exclusive way.
        let _alone = READ_WAIT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        set_read_after_writers(false);
        fs.inner.writers.fetch_add(1, Ordering::SeqCst);
        assert!(fs.inner.shared().is_none());
        assert_eq!(f.read_at(100, &mut back[..10]).unwrap(), 10);
        assert_eq!(&back[..10], &data[100..110]);
        fs.inner.writers.fetch_sub(1, Ordering::SeqCst);
        set_read_after_writers(true);
        assert!(fs.inner.shared().is_some());
        // By default a reader waits for a waiting writer and then reads
        // shared: it does not get in while the writer waits or writes.
        {
            let fs2 = fs.clone();
            let held = fs.inner.shared().unwrap();
            let writer = std::thread::spawn(move || {
                let mut g = fs2.inner.lock();
                g.stat(ino).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(50));
                std::time::Instant::now()
            });
            while fs.inner.writers.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            drop(held);
            let reader = fs.inner.shared().unwrap();
            let read_at = std::time::Instant::now();
            let wrote_until = writer.join().unwrap();
            assert!(
                read_at >= wrote_until,
                "a reader got in while the writer had it"
            );
            drop(reader);
        }
        // Directories still read through the exclusive path (symlinks
        // read shared, see `symlink_reads_leave_the_lock_shared`).
        let l = root.create("l", FileType::SymLink, 0o777).unwrap();
        l.write_at(0, b"target").unwrap();
        let mut t = [0u8; 16];
        let n = l.read_at(0, &mut t).unwrap();
        assert_eq!(&t[..n], b"target");
        assert!(matches!(root.read_at(0, &mut t), Err(FsError::IsDir)));
    }

    /// The two tables that translate between the on-disk file kinds and the
    /// VFS ones, walked entry by entry in both directions.
    #[test]
    fn the_file_kind_tables_name_the_same_seven_things_both_ways() {
        // Written out rather than derived from one of the tables, because
        // what matters is the PAIRING: a round trip through both of them
        // also comes back right when the same two entries are swapped in
        // each, and `getdents` would then call a socket a fifo for ever
        // without one test noticing.
        let pairs = [
            (FileKind::Regular, FileType::File),
            (FileKind::Dir, FileType::Dir),
            (FileKind::Symlink, FileType::SymLink),
            (FileKind::CharDevice, FileType::CharDevice),
            (FileKind::BlockDevice, FileType::BlockDevice),
            (FileKind::Fifo, FileType::NamedPipe),
            (FileKind::Socket, FileType::Socket),
        ];
        for &(kind, type_) in pairs.iter() {
            assert_eq!(vfs_type(kind), type_, "{:?}", kind);
            assert_eq!(efs_kind(type_), kind, "{:?}", type_);
        }
    }

    /// Every error the filesystem crate can return, and the `FsError` the
    /// VFS gets for it.
    #[test]
    fn every_error_of_the_crate_keeps_its_meaning_at_the_vfs_boundary() {
        // One line per variant, because a wrong line here is a wrong errno
        // that a program acts on: ENOTDIR where EISDIR belongs sends
        // `mkdir -p` down its "make the parent" path on a file.
        let table = [
            (EfsError::Io, FsError::DeviceError),
            (EfsError::BadSuperblock, FsError::WrongFs),
            (EfsError::Corrupt("tree"), FsError::DeviceError),
            (EfsError::Unsupported("feature"), FsError::NotSupported),
            (eclipsefs::NOT_PERMITTED, FsError::NotPermitted),
            (EfsError::NotFound, FsError::EntryNotFound),
            (EfsError::Exists, FsError::EntryExist),
            (EfsError::NotDir, FsError::NotDir),
            (EfsError::IsDir, FsError::IsDir),
            (EfsError::NotEmpty, FsError::DirNotEmpty),
            (EfsError::NoSpace, FsError::NoDeviceSpace),
            (EfsError::Invalid, FsError::InvalidParam),
            (EfsError::NoKey, FsError::NoKey),
            (EfsError::CrossDevice, FsError::NotSameFs),
            (EfsError::ReadOnly, FsError::ReadOnly),
        ];
        for (from, want) in table {
            assert_eq!(map_err(from), want, "{:?}", from);
        }
    }

    /// The numbers `stat(2)` hands a program about one file.
    #[test]
    fn the_metadata_of_a_file_reads_back_field_by_field() {
        let disk = formatted(8 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let stat_of = |node: &Arc<dyn INode>| {
            let ino = node.downcast_ref::<EclipseMountINode>().unwrap().ino;
            fs.inner.lock().stat(ino).unwrap()
        };

        // A small file lives inside its own inode, so what it takes on disk
        // is its exact length, which is not a whole number of blocks: a
        // count that rounds DOWN says the file occupies nothing at all, and
        // `du` adds up zeros.
        let small = root.create("small", FileType::File, 0o644).unwrap();
        assert_eq!(small.write_at(0, &[1u8; 100]).unwrap(), 100);
        let md = small.metadata().unwrap();
        let st = stat_of(&small);
        assert_eq!(st.nbytes, 100, "a file that small is stored in its inode");
        assert_eq!(md.size, 100);
        assert!(md.blocks >= 1, "100 bytes occupy a block, not none");
        assert_eq!(md.blocks as u64, st.nbytes.div_ceil(512));

        // A big one takes whole filesystem blocks, and that is where the
        // unit the count is in shows. `linux-syscall` hands both numbers to
        // the program as they are (`st_blocks` and `st_blksize` in
        // `file/stat.rs`), and they are two different things: `st_blocks`
        // is in 512-byte units whatever the filesystem (stat(2)), while
        // `st_blksize` is the "preferred block size for efficient
        // filesystem I/O" -- the filesystem's block, 4096 here, as btrfs
        // reports its sectorsize. glibc's stdio sizes its buffers from
        // `st_blksize` (`_IO_file_doallocate`), and so do cp and cat their
        // reads: 512 made every one of them do eight times the syscalls.
        let big = root.create("big", FileType::File, 0o644).unwrap();
        let payload = [2u8; 10_000];
        assert_eq!(big.write_at(0, &payload).unwrap(), payload.len());
        let st = stat_of(&big);
        let md = big.metadata().unwrap();
        assert_eq!(md.size, payload.len(), "the file's length, not its extents");
        assert!(st.nbytes >= payload.len() as u64, "{}", st.nbytes);
        assert_eq!(md.blk_size, 4096, "st_blksize is the filesystem's block");
        assert_eq!(
            md.blocks as u64,
            st.nbytes.div_ceil(512),
            "{} bytes in the 512-byte units POSIX counts st_blocks in",
            st.nbytes,
        );

        // setuid, setgid and the sticky bit sit above the nine permission
        // bits: masking them off is silent, and `ls -l` would show a plain
        // -rwxr-xr-x on a setuid binary.
        let mut md = small.metadata().unwrap();
        md.mode = 0o6755;
        // Two different times, each with its own nanoseconds, so that
        // neither a swap of the two nor a dropped `nsec` reads back equal.
        md.atime = Timespec {
            sec: 1_700_000_111,
            nsec: 222,
        };
        md.mtime = Timespec {
            sec: 1_700_000_333,
            nsec: 444,
        };
        small.set_metadata(&md).unwrap();
        let back = small.metadata().unwrap();
        assert_eq!(back.mode, 0o6755, "{:#o}", back.mode);
        assert_eq!(back.atime, md.atime);
        assert_eq!(back.mtime, md.mtime);
        assert_eq!(back.type_, FileType::File);

        // A hard link is a second name for one inode and the count says so:
        // a fixed 1 would have `rm` of either name free the file.
        assert_eq!(back.nlinks, 1);
        root.link("small2", &small).unwrap();
        assert_eq!(small.metadata().unwrap().nlinks, 2);
    }

    /// What `statfs(2)` says about the mount as a whole.
    #[test]
    fn statfs_counts_blocks_and_takes_its_name_limit_from_the_format() {
        let bytes = 8 * 1024 * 1024;
        let disk = formatted(bytes);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let info = fs.info();
        assert!(info.bsize >= 512, "{}", info.bsize);
        assert_eq!(info.frsize, info.bsize);
        // `blocks` is a count of `bsize` units, so the whole filesystem has
        // to fit on the device it is on. Bytes there tell `df` the disk is
        // `bsize` times bigger than it is.
        assert!(info.blocks > 0);
        assert!(
            info.blocks <= bytes / info.bsize,
            "{} blocks of {} on {} bytes",
            info.blocks,
            info.bsize,
            bytes
        );
        assert!(info.bfree <= info.blocks);
        // What a file may take: the blocks kept for the tree are free, but
        // not available.
        assert!(info.bavail < info.bfree);
        // The longest name is the on-disk format's, not a number of this
        // adapter's own: what `statfs` promises is what `create` honours.
        assert_eq!(info.namemax, eclipsefs::format::MAX_NAME_LEN);
        let root = fs.root_inode();
        let longest = "n".repeat(info.namemax);
        root.create(&longest, FileType::File, 0o644).unwrap();
        let longer = "n".repeat(info.namemax + 1);
        assert_eq!(
            root.create(&longer, FileType::File, 0o644).err(),
            Some(FsError::NameTooLong)
        );
        // ENAMETOOLONG from every call that takes a name, as on ext4 and
        // btrfs, not EINVAL (stress-ng's filename stressor stops at it).
        assert_eq!(root.find(&longer).err(), Some(FsError::NameTooLong));
        assert_eq!(root.unlink(&longer).err(), Some(FsError::NameTooLong));
        let f = root.find(&longest).unwrap();
        assert_eq!(root.link(&longer, &f).err(), Some(FsError::NameTooLong));
        assert_eq!(
            root.move_(&longest, &root, &longer).err(),
            Some(FsError::NameTooLong)
        );
    }

    /// The `-o` string as `mount(8)` hands it over.
    #[test]
    fn the_mount_options_are_read_the_way_they_are_typed() {
        // A user types spaces after the commas, and trimming is what makes
        // " degraded" the option instead of an unknown one. An unknown one
        // is dropped in silence, so the mount would quietly not be degraded.
        let o = EfsOptions::parse(" degraded , compress=lz4 , subvolid=7 ").unwrap();
        assert!(o.degraded, "a spaced option is still the option");
        assert_eq!(o.compress, Some(Some(Compression::Lz4)));
        assert_eq!(o.subvolid, Some(7));
        // `compress=none` is btrfs's own spelling of "no compression", and
        // it is not the same as an algorithm nobody knows, which is an
        // error: taking it for one refuses the mount outright.
        assert_eq!(
            EfsOptions::parse("compress=none").unwrap().compress,
            Some(None)
        );
        assert_eq!(
            EfsOptions::parse("compress=no").unwrap().compress,
            Some(None)
        );
        assert_eq!(
            EfsOptions::parse("compress=nope"),
            Err(FsError::InvalidParam)
        );
        // The level after a colon is btrfs's too: the algorithm is what is
        // in front of it.
        assert_eq!(
            EfsOptions::parse("compress=zstd:3").unwrap().compress,
            Some(Some(Compression::Zstd))
        );
        // `commit=0` means the default, not "never".
        assert_eq!(
            EfsOptions::parse("commit=0").unwrap().commit,
            Some(DEFAULT_COMMIT_SECS)
        );
        // The generic layer's options, and the empty segments a trailing
        // comma leaves, are not ours and not errors either.
        assert_eq!(EfsOptions::parse("").unwrap(), EfsOptions::default());
        assert_eq!(
            EfsOptions::parse("ro,,noatime,").unwrap(),
            EfsOptions::default()
        );
        // `device=` keeps the basename, because that is how the registry
        // names what the kernel found; an empty one is an error.
        assert_eq!(
            EfsOptions::parse("device=/dev/sdb1").unwrap().devices,
            ["sdb1"]
        );
        assert_eq!(EfsOptions::parse("device="), Err(FsError::InvalidParam));
    }

    /// Which directory the mount shows as `/`.
    #[test]
    fn the_subvolume_shown_as_root_is_the_one_the_options_asked_for() {
        // v0.3 has no subvolumes at all, so asking for one is refused and
        // not ignored: a mount that quietly showed the whole filesystem
        // where a subvolume was asked for would hand a container the lot.
        let v3 = formatted_with(8 * 1024 * 1024, eclipsefs::mkfs::format_v3);
        let byid = EfsOptions {
            subvolid: Some(256),
            ..EfsOptions::default()
        };
        assert_eq!(
            EclipseMountFs::open_with(&MountBackend::Block(v3.clone()), false, &byid).err(),
            Some(FsError::NotSupported)
        );
        let bypath = EfsOptions {
            subvol: Some(String::from("@home")),
            ..EfsOptions::default()
        };
        assert_eq!(
            EclipseMountFs::open_with(&MountBackend::Block(v3), false, &bypath).err(),
            Some(FsError::NotSupported)
        );
        // On v0.4 an id no subvolume has is an error too, and not the top of
        // the filesystem: mounting something else than what was asked for is
        // worse than not mounting.
        let disk = formatted(8 * 1024 * 1024);
        let bogus = EfsOptions {
            subvolid: Some(4096),
            ..EfsOptions::default()
        };
        assert!(
            EclipseMountFs::open_with(&MountBackend::Block(disk.clone()), false, &bogus).err()
                == Some(FsError::EntryNotFound)
        );
        // `subvol=` is a path from the top subvolume, so what is walked are
        // its own components: an empty one and a `.` name nothing to look
        // up, and `/./` is the top itself.
        let dot = EfsOptions {
            subvol: Some(String::from("/./")),
            ..EfsOptions::default()
        };
        let fs = EclipseMountFs::open_with(&MountBackend::Block(disk), false, &dot).unwrap();
        let root = fs.root_inode();
        assert_eq!(root.metadata().unwrap().type_, FileType::Dir);
        root.create("here", FileType::Dir, 0o755).unwrap();
        assert_eq!(root.get_entry(2).unwrap(), "here");
    }

    /// A mount that cannot do what it was asked says so.
    #[test]
    fn a_mount_refuses_what_it_cannot_do_instead_of_pretending() {
        let disk = formatted(8 * 1024 * 1024);
        // `repair` writes. On a read-only mount it is refused outright,
        // because a repair that silently did not run leaves the filesystem
        // damaged and the mount looking fine.
        let repair = EfsOptions {
            repair: true,
            ..EfsOptions::default()
        };
        assert_eq!(
            EclipseMountFs::open_with(&MountBackend::Block(disk.clone()), true, &repair).err(),
            Some(FsError::InvalidParam)
        );
        // Read-write it runs, and a filesystem it has nothing to fix mounts.
        EclipseMountFs::open_with(&MountBackend::Block(disk.clone()), false, &repair).unwrap();
        // `degraded` sends the mount down the volume path, and a whole
        // filesystem on one device goes through it fine ...
        let degraded = EfsOptions {
            degraded: true,
            ..EfsOptions::default()
        };
        EclipseMountFs::open_with(&MountBackend::Block(disk), false, &degraded).unwrap();
        // ... but v0.3 has no volumes at all, so that path cannot read it
        // and says so instead of quietly mounting it whole, which is what
        // taking the single-device path would do: `-o degraded` is a user
        // saying a device is missing, and a mount that answers it with the
        // filesystem as if nothing were missing is the answer to another
        // question.
        let v3 = formatted_with(8 * 1024 * 1024, eclipsefs::mkfs::format_v3);
        assert_eq!(
            EclipseMountFs::open_with(&MountBackend::Block(v3), false, &degraded).err(),
            Some(FsError::WrongFs)
        );
    }

    /// One name in the registry is one device.
    #[test]
    fn a_block_device_registered_twice_is_remembered_once() {
        // `volume_members` searches this registry by name, and a name comes
        // back into circulation when a disk is unplugged. Two entries under
        // one name hand the scan the disk that is gone, and forgetting the
        // name takes out only one of them.
        let old = formatted(1024 * 1024);
        let new = formatted(2 * 1024 * 1024);
        assert_ne!(old.block_count(), new.block_count());
        register_block_device("t33disk", old);
        register_block_device("t33disk", new.clone());
        let found: Vec<usize> = BLOCK_DEVICES
            .lock()
            .iter()
            .filter(|(n, _)| n == "t33disk")
            .map(|(_, b)| b.block_count())
            .collect();
        assert_eq!(found, [new.block_count()], "the newest one, once");
        forget_block_device("t33disk");
        assert!(!BLOCK_DEVICES.lock().iter().any(|(n, _)| n == "t33disk"));
    }

    /// A writer says it wants the lock before it waits for it.
    #[test]
    fn a_waiting_writer_is_counted_before_it_blocks_and_not_after() {
        extern crate std;
        let disk = formatted(4 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        // The old way (`EFSREADWAIT=0`), where a reader that finds a writer
        // waiting is told so; by default it waits for it instead (see
        // `reads_share_the_lock_and_give_way_to_a_waiting_writer`).
        let _alone = READ_WAIT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        set_read_after_writers(false);
        struct Back;
        impl Drop for Back {
            fn drop(&mut self) {
                set_read_after_writers(true);
            }
        }
        let _back = Back;
        // Held shared, so the writer below has to wait for it.
        let held = fs.inner.shared().unwrap();
        let writer = fs.clone();
        let t = std::thread::spawn(move || drop(writer.inner.lock()));
        // Counting itself only after the lock is in hand would leave the
        // counter at zero for the whole wait, which is exactly when it is
        // read: readers would keep going in ahead of the writer and it
        // would spin for as long as they kept coming.
        let mut turned_away = false;
        for _ in 0..500 {
            if fs.inner.shared().is_none() {
                turned_away = true;
                break;
            }
            std::thread::sleep(core::time::Duration::from_millis(1));
        }
        assert!(turned_away, "a reader got in while a writer waited");
        drop(held);
        t.join().unwrap();
        assert!(fs.inner.shared().is_some(), "and gives way once it is done");
    }

    /// The listing cache, and the four operations that move a name.
    #[test]
    fn the_directory_cache_is_dropped_by_every_change_of_a_name() {
        // `getdents` over a big directory would otherwise be one full
        // listing per entry, so a listing is kept by inode. Every change to
        // a directory has to drop it, and the hole does not show unless
        // something READ the directory first: a listing nobody asked for
        // yet is not stale. So each step here lists, changes, and lists
        // again.
        let disk = formatted(8 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let from = root.create("from", FileType::Dir, 0o755).unwrap();
        let to = root.create("to", FileType::Dir, 0o755).unwrap();
        let names = |dir: &Arc<dyn INode>| -> Vec<String> {
            let mut out = Vec::new();
            let mut i = 2;
            while let Ok(n) = dir.get_entry(i) {
                out.push(n);
                i += 1;
            }
            out
        };

        // create
        from.create("a", FileType::File, 0o644).unwrap();
        assert_eq!(names(&from), ["a"]);
        let b = from.create("b", FileType::File, 0o644).unwrap();
        assert_eq!(names(&from), ["a", "b"], "a new name shows at once");

        // link
        from.link("c", &b).unwrap();
        assert_eq!(names(&from), ["a", "b", "c"], "a second name as well");

        // unlink
        from.unlink("c").unwrap();
        assert_eq!(names(&from), ["a", "b"], "and a name taken away is gone");

        // move_, which changes TWO directories and has to drop both
        // listings: the one the name left and the one it arrived in.
        assert!(names(&to).is_empty());
        from.move_("b", &to, "moved").unwrap();
        assert_eq!(names(&from), ["a"]);
        assert_eq!(names(&to), ["moved"], "the name arrived where it was sent");
    }

    /// A name that is not UTF-8 goes onto the disk as its bytes, and one
    /// that is on the disk (made by Linux) is listed, found, renamed and
    /// removed through the VFS, which carries it with `user_path` escapes.
    #[test]
    fn a_name_that_is_not_utf8_is_its_bytes_on_the_disk() {
        use kernel_hal::user_path::bytes_to_path;
        let disk = formatted(8 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let made = bytes_to_path(b"caf\xe9").into_owned();
        root.create(&made, FileType::File, 0o644).unwrap();
        let top = fs.inner.lock().root_ino();
        assert!(fs.inner.lock().lookup(top, &b"caf\xe9"[..]).is_ok());
        // One the other way: on the disk first.
        fs.inner
            .lock()
            .create(top, &b"\xff"[..], FileKind::Regular, 0o644, 0)
            .unwrap();
        let theirs = bytes_to_path(b"\xff").into_owned();
        let mut names = Vec::new();
        let mut i = 2;
        while let Ok(n) = root.get_entry(i) {
            names.push(n);
            i += 1;
        }
        names.sort();
        assert_eq!(names, [made.clone(), theirs.clone()]);
        root.find(&theirs).unwrap();
        let to = bytes_to_path(b"\xfe\xf4\x8f\xbe\x81").into_owned();
        root.move_(&theirs, &root, &to).unwrap();
        assert!(fs
            .inner
            .lock()
            .lookup(top, &b"\xfe\xf4\x8f\xbe\x81"[..])
            .is_ok());
        root.unlink(&to).unwrap();
        root.unlink(&made).unwrap();
        assert_eq!(root.get_entry(2).unwrap_err(), FsError::EntryNotFound);
    }

    /// What `poll(2)` says about a file and about a directory.
    #[test]
    fn poll_says_a_file_can_be_written_and_a_directory_cannot() {
        let disk = formatted(4 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let f = root.create("f", FileType::File, 0o644).unwrap();
        let d = root.create("d", FileType::Dir, 0o755).unwrap();
        // Readable always: a read of a file gives its bytes and a read of a
        // directory gives `EISDIR`, but neither of them blocks, and `poll`
        // answers about blocking.
        for node in [&f, &d] {
            assert!(node.poll().unwrap().read, "nothing here blocks a read");
            assert!(!node.poll().unwrap().error);
            assert!(!node.poll().unwrap().hangup);
        }
        assert!(f.poll().unwrap().write);
        assert!(!d.poll().unwrap().write, "a directory is not written to");
        // Which is the same answer `write_at` gives, with the error a
        // program expects for it.
        assert_eq!(f.write_at(0, b"x").unwrap(), 1);
        assert_eq!(d.write_at(0, b"x").err(), Some(FsError::IsDir));
    }

    /// The names a path walk hands to `find`.
    #[test]
    fn an_empty_component_of_a_path_is_the_directory_itself() {
        // A trailing slash and a doubled one leave an empty component, and
        // the VFS passes it down as it came: `/etc/` and `/etc//passwd`
        // resolve on Linux, so an empty name is this directory and not a
        // name to look up, which no directory has.
        let disk = formatted(4 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let etc = root.create("etc", FileType::Dir, 0o755).unwrap();
        let ino = |node: &Arc<dyn INode>| node.metadata().unwrap().inode;
        assert_eq!(ino(&etc.find("").unwrap()), ino(&etc));
        assert_eq!(ino(&etc.find(".").unwrap()), ino(&etc));
        assert_eq!(ino(&etc.find("..").unwrap()), ino(&root));
        assert_eq!(etc.find("nada").err(), Some(FsError::EntryNotFound));
    }

    /// Inodes of another filesystem.
    #[test]
    fn an_inode_of_another_filesystem_is_never_linked_into_this_one() {
        // An inode is a `(filesystem, number)` pair, and the number alone
        // means nothing outside its own mount: a link or a rename that took
        // one from somewhere else would write a number of one filesystem
        // into a directory of another.
        let one =
            EclipseMountFs::open(&MountBackend::Block(formatted(4 * 1024 * 1024)), false).unwrap();
        let two =
            EclipseMountFs::open(&MountBackend::Block(formatted(4 * 1024 * 1024)), false).unwrap();
        let root_one = one.root_inode();
        let root_two = two.root_inode();
        let theirs = root_two.create("theirs", FileType::File, 0o644).unwrap();
        // Two mounts of the same kind: the downcast goes through and what
        // tells them apart is which filesystem they belong to.
        assert_eq!(
            root_one.link("stolen", &theirs).err(),
            Some(FsError::NotSameFs)
        );
        root_one.create("mine", FileType::File, 0o644).unwrap();
        assert_eq!(
            root_one.move_("mine", &root_two, "mine").err(),
            Some(FsError::NotSameFs)
        );
        // And an inode of another kind of filesystem altogether, where the
        // downcast itself fails, is the same answer and not a different
        // one: `mv` reads `EXDEV` as "copy it and unlink the original", and
        // anything else makes it give up instead.
        let ram = rcore_fs_ramfs::RamFS::new();
        let alien = ram
            .root_inode()
            .create("alien", FileType::File, 0o644)
            .unwrap();
        assert_eq!(
            root_one.link("alien", &alien).err(),
            Some(FsError::NotSameFs)
        );
        assert_eq!(
            root_one.move_("mine", &alien, "mine").err(),
            Some(FsError::NotSameFs)
        );
    }

    /// The pre-mount probe, which decides whether this is EclipseFS at all.
    #[test]
    fn the_probe_reads_the_whole_magic_and_measures_the_device_in_sectors() {
        let disk = formatted(8 * 1024 * 1024);
        let dev: Arc<dyn BlockScheme> = disk.clone();
        assert!(probe_eclipsefs_superblock(&dev));
        // The magic is nine bytes and all nine of them are the magic. The
        // comparison here is only a cheap first look: `eclipsefs::probe`,
        // below it, reads the same nine, so what this pins is the answer
        // and not which of the two said no.
        let was = disk.bytes.lock()[8];
        disk.bytes.lock()[8] = was ^ 0xff;
        assert!(!probe_eclipsefs_superblock(&dev), "the ninth byte counts");
        disk.bytes.lock()[8] = was;
        assert!(probe_eclipsefs_superblock(&dev));
        // And the probe asks whether the filesystem FITS on the device it
        // is on, which means turning the device's block count into bytes
        // with the size of a block scheme's block, 512. Eight times too
        // many bytes accepts a filesystem that runs off the end of the
        // disk, and then every read past the end is a device error.
        disk.bytes.lock().truncate(1024 * 1024);
        assert_eq!(dev.block_count(), 2048);
        assert!(
            !probe_eclipsefs_superblock(&dev),
            "a filesystem of 8 MiB does not fit on 1 MiB"
        );
    }

    /// `fdatasync` of a file.
    #[test]
    fn sync_data_writes_the_file_out_the_way_sync_all_does() {
        // EclipseFS has no way to write a file's data without its metadata
        // (an extent is a tree entry), so `fdatasync` is `fsync`, and the
        // contract a program counts on is the same one: once it returns,
        // what was written is on the device, with no `sync` of the whole
        // filesystem and nothing else closing the mount down.
        //
        // So the disk is read the way a power cut leaves it: a copy of its
        // bytes taken while the filesystem is still mounted. Dropping the
        // filesystem, as this test used to before remounting, runs `CowFs`'s
        // `Drop` -- a flush and a commit -- and every remount passed whether
        // or not `sync_data` had done anything.
        let disk = formatted(8 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk.clone()), false).unwrap();
        let f = fs
            .root_inode()
            .create("durable", FileType::File, 0o644)
            .unwrap();
        assert_eq!(f.write_at(0, b"this has to reach the disk").unwrap(), 26);
        f.sync_data().unwrap();
        let crashed = snapshot(&disk);
        {
            let after = EclipseMountFs::open(&MountBackend::Block(crashed), false).unwrap();
            let mut back = [0u8; 32];
            let f = after
                .root_inode()
                .find("durable")
                .expect("a file fdatasync'd before the crash is gone");
            let n = f.read_at(0, &mut back).unwrap();
            assert_eq!(&back[..n], b"this has to reach the disk");
        }
        // And it has to DO it, not just answer `Ok`: a program that gets
        // `Ok` from `fdatasync` believes its bytes are on the device. The
        // filesystem puts them either in the fsync log or in a commit of
        // its own, and one of the two numbers has to move.
        let count = || {
            let fs = fs.inner.lock();
            (fs.generation(), fs.fsync_log_records())
        };
        let before = count();
        assert_eq!(f.write_at(26, b" and so does this").unwrap(), 17);
        f.sync_data().unwrap();
        let after = count();
        assert!(
            after.1 > before.1 || after.0 > before.0,
            "{:?} -> {:?}",
            before,
            after
        );
    }

    /// The copy of a disk's bytes a power cut would leave behind, as a disk
    /// of its own: the mounted filesystem goes on owning the original, so
    /// nothing its `Drop` does can reach this one.
    fn snapshot(disk: &Arc<RamDisk>) -> Arc<RamDisk> {
        Arc::new(RamDisk {
            bytes: Mutex::new(disk.bytes.lock().clone()),
        })
    }

    /// The control for the test above: the same write with no `sync_data`
    /// is NOT on the device yet, so the crash copy there can fail. Were the
    /// data on the device without a sync, the test above would prove
    /// nothing about `sync_data`.
    #[test]
    fn a_write_that_was_never_synced_is_not_on_the_disk_yet() {
        let disk = formatted(8 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk.clone()), false).unwrap();
        let f = fs
            .root_inode()
            .create("volatile", FileType::File, 0o644)
            .unwrap();
        assert_eq!(f.write_at(0, b"this is only in memory").unwrap(), 22);
        let crashed = snapshot(&disk);
        let after = EclipseMountFs::open(&MountBackend::Block(crashed), false).unwrap();
        assert!(
            after.root_inode().find("volatile").err() == Some(FsError::EntryNotFound),
            "the copy the fsync test reads has the file without any sync, so \
             that test cannot tell a sync from none"
        );
        drop(fs);
    }

    /// A writer writes its long runs out itself once it lets go of the
    /// lock, so what waits stays under the mark and the commit is left
    /// with little.
    #[test]
    fn a_writer_writes_its_data_out_without_the_lock() {
        let disk = formatted(64 * 1024 * 1024);
        {
            let fs = EclipseMountFs::open(&MountBackend::Block(disk.clone()), false).unwrap();
            let f = fs
                .root_inode()
                .create("big", FileType::File, 0o644)
                .unwrap();
            let chunk: Vec<u8> = (0..64 * 1024).map(|i| (i % 249) as u8).collect();
            for i in 0..160 {
                f.write_at(i * chunk.len(), &chunk).unwrap();
                assert!(
                    fs.caches[0].dirty_bytes() <= WRITE_BACK_ABOVE,
                    "{} bytes wait after write {}",
                    fs.caches[0].dirty_bytes(),
                    i
                );
            }
            fs.sync().unwrap();
        }
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let f = fs.root_inode().find("big").unwrap();
        let mut back = vec![0u8; 64 * 1024];
        assert_eq!(f.read_at(159 * 64 * 1024, &mut back).unwrap(), back.len());
        assert!(back.iter().enumerate().all(|(i, &b)| b == (i % 249) as u8));
    }

    /// Writes kept outside the lock: what reads and `stat` see before any
    /// exclusive holder writes them in, after, and after a remount, against
    /// a plain model of each file. Several files, two handles on one,
    /// partial pages over written data, holes, truncates (which take the
    /// lock and so write everything in first) and syncs in between.
    #[test]
    fn kept_writes_read_back_the_same_before_and_after_they_go_in() {
        struct Lcg(u64);
        impl Lcg {
            fn below(&mut self, n: u64) -> u64 {
                self.0 = self
                    .0
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (self.0 >> 33) % n
            }
        }
        let disk = formatted(64 * 1024 * 1024);
        let mut models: Vec<Vec<u8>> = vec![Vec::new(); 4];
        let mut rng = Lcg(11);
        for life in 0..3 {
            let fs = EclipseMountFs::open(&MountBackend::Block(disk.clone()), false).unwrap();
            let root = fs.root_inode();
            let files: Vec<Arc<dyn INode>> = (0..4)
                .map(|i| {
                    let name = alloc::format!("f{}", i);
                    root.find(&name)
                        .or_else(|_| root.create(&name, FileType::File, 0o644))
                        .unwrap()
                })
                .collect();
            let again = root.find("f0").unwrap();
            for step in 0..400 {
                let i = rng.below(4) as usize;
                let file = if i == 0 && rng.below(2) == 0 {
                    &again
                } else {
                    &files[i]
                };
                let model = &mut models[i];
                let check = |file: &Arc<dyn INode>, model: &Vec<u8>, what: &str| {
                    assert_eq!(
                        file.metadata().unwrap().size,
                        model.len(),
                        "{} {} size",
                        what,
                        step
                    );
                    let mut back = vec![0xEEu8; model.len() + 100];
                    let n = file.read_at(0, &mut back).unwrap();
                    assert_eq!(n, model.len(), "{} {} read length", what, step);
                    assert!(
                        back[..n] == model[..],
                        "{} {}: life {} file {}",
                        what,
                        step,
                        life,
                        i
                    );
                };
                match rng.below(10) {
                    0 => {
                        let to = rng.below(model.len() as u64 + 9000) as usize;
                        file.resize(to).unwrap();
                        model.resize(to, 0);
                    }
                    1 => {
                        let off = rng.below(model.len() as u64 + 1) as usize;
                        let len = 1 + rng.below(9000) as usize;
                        let mut back = vec![0u8; len];
                        let n = file.read_at(off, &mut back).unwrap();
                        let want = &model[off.min(model.len())..(off + len).min(model.len())];
                        assert_eq!(&back[..n], want, "partial read {} at {}+{}", step, off, len);
                    }
                    2 if rng.below(4) == 0 => fs.sync().unwrap(),
                    _ => {
                        let off = rng.below(model.len() as u64 + 20_000) as usize;
                        let most = if rng.below(8) == 0 { 300_000 } else { 5000 };
                        let len = 1 + rng.below(most) as usize;
                        let data: Vec<u8> = (0..len).map(|_| rng.below(256) as u8).collect();
                        assert_eq!(file.write_at(off, &data).unwrap(), len);
                        if model.len() < off + len {
                            model.resize(off + len, 0);
                        }
                        model[off..off + len].copy_from_slice(&data);
                    }
                }
                if step % 37 == 0 {
                    check(file, model, "kept");
                    drop(fs.inner.lock());
                    check(file, model, "written in");
                }
            }
            for (i, file) in files.iter().enumerate() {
                let mut back = vec![0u8; models[i].len() + 1];
                assert_eq!(
                    file.read_at(0, &mut back).unwrap(),
                    models[i].len(),
                    "end of life {}",
                    life
                );
                assert!(back[..models[i].len()] == models[i][..]);
            }
            fs.sync().unwrap();
        }
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        fs.inner.lock().check().unwrap();
    }

    /// A write to a regular file does not take the lock exclusively: it
    /// goes through while a reader holds it shared (with the exclusive way
    /// it would wait for that reader for ever, in this one thread).
    #[test]
    fn a_write_goes_through_while_the_lock_is_held_shared() {
        let disk = formatted(16 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let f = fs.root_inode().create("f", FileType::File, 0o644).unwrap();
        let held = fs.inner.shared().unwrap();
        for i in 0..64 {
            assert_eq!(f.write_at(i * 4096 + 7, &[i as u8; 4096]).unwrap(), 4096);
        }
        assert_eq!(f.metadata().unwrap().size, 63 * 4096 + 7 + 4096);
        let mut back = [0u8; 4096];
        assert_eq!(f.read_at(5 * 4096 + 7, &mut back).unwrap(), 4096);
        assert_eq!(back, [5u8; 4096]);
        drop(held);
        assert!(fs.inner.pending.bytes() > 0, "the writes were kept");
        drop(fs.inner.lock());
        assert_eq!(
            fs.inner.pending.bytes(),
            0,
            "an exclusive holder writes them in"
        );
        let ino = f.downcast_ref::<EclipseMountINode>().unwrap().ino;
        assert_eq!(
            fs.inner.lock().stat(ino).unwrap().size,
            63 * 4096 + 7 + 4096
        );
    }

    /// generic/079: the VFS refuses opens for writing of an immutable
    /// file and non-append writes of an append-only one by the flags the
    /// inode gives it. EclipseFS kept them (`chattr` worked) but never gave
    /// them, so every such open went through.
    #[test]
    fn chattr_flags_reach_the_vfs() {
        const FS_IMMUTABLE_FL: u32 = 0x10;
        const FS_APPEND_FL: u32 = 0x20;
        let disk = formatted(16 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let a = root.create("a", FileType::File, 0o644).unwrap();
        let b = root.create("b", FileType::File, 0o644).unwrap();
        assert_eq!(a.fs_flags(), Some(0));
        let ino = |n: &Arc<dyn INode>| n.downcast_ref::<EclipseMountINode>().unwrap().ino;
        fs.inner.lock().set_flags(ino(&a), FS_IMMUTABLE_FL).unwrap();
        assert_eq!(a.fs_flags(), Some(FS_IMMUTABLE_FL));
        // Set through the VFS (`FS_IOC_FSSETXATTR`) too, and read back after
        // a commit, from the shared side.
        assert_eq!(b.set_fs_flags(FS_APPEND_FL), Some(Ok(())));
        fs.sync().unwrap();
        assert_eq!(b.fs_flags(), Some(FS_APPEND_FL));
        assert_eq!(root.find("b").unwrap().fs_flags(), Some(FS_APPEND_FL));
        assert_eq!(b.set_fs_flags(0), Some(Ok(())));
        assert_eq!(b.fs_flags(), Some(0));
    }

    /// generic/093: a write to a file takes its `security.capability`
    /// away. The write path asks the inode whether there is anything to
    /// take (`privs_to_kill`) and removes it through `INode::xattr`;
    /// EclipseFS answered neither, so a changed program kept its powers.
    #[test]
    fn a_write_takes_file_capabilities_off() {
        let disk = formatted(16 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let f = root.create("prog", FileType::File, 0o755).unwrap();
        // Nothing to take off a plain file, and the answer is kept.
        assert!(!f.privs_to_kill());
        assert!(fs
            .nosec
            .lock()
            .contains(&f.downcast_ref::<EclipseMountINode>().unwrap().ino));
        let cap = XattrCall::Set {
            name: "security.capability",
            value: &[1, 0, 0, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            flags: 0,
        };
        assert_eq!(f.xattr(cap), Some(Ok(XattrOut::Done)));
        // Setting it forgot the kept answer.
        assert!(f.privs_to_kill());
        crate::fs::file::setid::remove_privs(&f);
        assert_eq!(
            f.xattr(XattrCall::Get("security.capability")),
            Some(Err(FsError::EntryNotFound))
        );
        assert!(!f.privs_to_kill());
        // A set-id bit given by chmod is seen too.
        let mut m = f.metadata().unwrap();
        m.mode |= 0o4000;
        f.set_metadata(&m).unwrap();
        assert!(f.privs_to_kill());
        // Other attributes stay, and list as the VFS wants them.
        let note = XattrCall::Set {
            name: "user.note",
            value: b"x",
            flags: 0,
        };
        assert_eq!(f.xattr(note), Some(Ok(XattrOut::Done)));
        assert_eq!(
            f.xattr(XattrCall::List),
            Some(Ok(XattrOut::Names(b"user.note\0".to_vec())))
        );
    }

    /// generic/099: an ACL kept on an EclipseFS disk is enforced after a
    /// remount. The permission checks read the ACL registry
    /// (`crate::fs::acl`), which only an ACL set since the mount had
    /// reached: a file's stored ACL meant nothing once the disk came back.
    #[test]
    fn a_stored_acl_comes_back_with_the_mount() {
        // `user::rw- user:1000:rwx group::r-- mask::rwx other::r--`.
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (0x01u16, 6u16, u32::MAX),
            (0x02, 7, 1000),
            (0x04, 4, u32::MAX),
            (0x10, 7, u32::MAX),
            (0x20, 4, u32::MAX),
        ] {
            acl.extend_from_slice(&tag.to_le_bytes());
            acl.extend_from_slice(&perm.to_le_bytes());
            acl.extend_from_slice(&id.to_le_bytes());
        }
        let disk = formatted(16 * 1024 * 1024);
        {
            let fs = EclipseMountFs::open(&MountBackend::Block(disk.clone()), false).unwrap();
            let root = fs.root_inode();
            let f = root.create("shared", FileType::File, 0o664).unwrap();
            let d = root.create("inherits", FileType::Dir, 0o775).unwrap();
            let set = |name| XattrCall::Set {
                name,
                value: &acl,
                flags: 0,
            };
            assert_eq!(
                f.xattr(set(super::super::acl::ACL_ACCESS)),
                Some(Ok(XattrOut::Done))
            );
            assert_eq!(
                d.xattr(set(super::super::acl::ACL_DEFAULT)),
                Some(Ok(XattrOut::Done))
            );
            fs.sync().unwrap();
        }
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let f = root.find("shared").unwrap().metadata().unwrap();
        let d = root.find("inherits").unwrap().metadata().unwrap();
        let access = super::super::acl::access_acl(f.dev, f.inode).expect("access ACL lost");
        assert_eq!(access.to_xattr(), acl);
        let default = super::super::acl::default_acl(d.dev, d.inode).expect("default ACL lost");
        assert_eq!(default.to_xattr(), acl);
        assert!(super::super::acl::default_acl(f.dev, f.inode).is_none());
    }

    /// generic/099: `setfacl`/`chacl` on EclipseFS. The ACL names went to
    /// EclipseFS's own attribute call, which stored the bytes as any other
    /// attribute (or refused them), and the VFS never parsed them, kept
    /// the mode in step or told the permission checks: they are the
    /// VFS's to judge, with `INode::xattr` as the store.
    #[test]
    fn acl_names_go_to_the_vfs() {
        use crate::fs::{eclipsefs_xattr, XattrRequest};
        let disk = formatted(16 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let f = fs.root_inode().create("f", FileType::File, 0o644).unwrap();
        for name in [
            super::super::acl::ACL_ACCESS,
            super::super::acl::ACL_DEFAULT,
        ] {
            assert!(eclipsefs_xattr(&f, "/f", XattrRequest::Get(name), 0, true).is_none());
            let set = XattrRequest::Set {
                name,
                value: b"",
                flags: 0,
            };
            assert!(eclipsefs_xattr(&f, "/f", set, 0, true).is_none());
            assert!(eclipsefs_xattr(&f, "/f", XattrRequest::Remove(name), 0, true).is_none());
        }
        // Every other name is still EclipseFS's.
        assert!(eclipsefs_xattr(&f, "/f", XattrRequest::Get("user.x"), 0, true).is_some());
    }

    /// generic/103: `f_bavail` is what a file may still take, so an
    /// `fallocate` of it (less a little) fits. It said every free block,
    /// the ones kept back for the tree included.
    #[test]
    fn statfs_available_space_fits_in_a_file() {
        let disk = formatted(64 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let info = fs.info();
        assert!(info.bavail < info.bfree);
        let f = fs
            .root_inode()
            .create("spc", FileType::File, 0o644)
            .unwrap();
        let ino = f.downcast_ref::<EclipseMountINode>().unwrap().ino;
        let want = (info.bavail * info.bsize - 512 * 1024) as u64;
        fs.inner.lock().fallocate(ino, 0, 0, want).unwrap();
    }

    /// generic/003: a read moves the access time by the mount's rule, and
    /// only it: no change time. EclipseFS kept the time a file was made
    /// with for ever.
    #[test]
    fn a_read_moves_the_access_time_and_nothing_else() {
        use rcore_fs::vfs::AtimeMode;
        let disk = formatted(16 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let f = fs.root_inode().create("f", FileType::File, 0o644).unwrap();
        f.write_at(0, b"aaa\n").unwrap();
        let mut m = f.metadata().unwrap();
        m.atime = Timespec { sec: 1, nsec: 0 };
        m.mtime = Timespec { sec: 1, nsec: 0 };
        f.set_metadata(&m).unwrap();
        let before = f.metadata().unwrap();
        let mut buf = [0u8; 4];
        // `noatime` or `O_NOATIME`: nothing moves.
        f.read_at_atime(0, &mut buf, AtimeMode::Never).unwrap();
        assert_eq!(f.metadata().unwrap().atime, before.atime);
        // relatime: older than the change, so the first read moves it.
        assert_eq!(
            f.read_at_atime(0, &mut buf, AtimeMode::Relatime).unwrap(),
            4
        );
        assert_eq!(&buf, b"aaa\n");
        let after = f.metadata().unwrap();
        assert!(after.atime.sec > 1, "{:?}", after.atime);
        assert_eq!(after.mtime, before.mtime);
        assert_eq!(after.ctime, before.ctime);
        // ... and the next one does not.
        f.read_at_atime(0, &mut buf, AtimeMode::Relatime).unwrap();
        assert_eq!(f.metadata().unwrap().atime, after.atime);
        // strictatime: every read.
        f.read_at_atime(0, &mut buf, AtimeMode::Strict).unwrap();
        let strict = f.metadata().unwrap();
        assert_ne!(strict.atime, after.atime);
        assert_eq!(strict.ctime, before.ctime);
        // A listing of a directory moves its access time the same way
        // (`dir_accessed`: the attributes with a new access time only).
        let d = fs.root_inode().create("d", FileType::Dir, 0o755).unwrap();
        let mut dm = d.metadata().unwrap();
        let dctime = dm.ctime;
        dm.atime = Timespec {
            sec: dm.atime.sec + 5,
            nsec: 0,
        };
        d.set_metadata(&dm).unwrap();
        let back = d.metadata().unwrap();
        assert_eq!(back.atime, dm.atime);
        assert_eq!(back.ctime, dctime);
        // `utimensat` stamps a new change time: that one is kept moving.
        let mut um = f.metadata().unwrap();
        um.atime = Timespec { sec: 7, nsec: 0 };
        um.ctime = Timespec {
            sec: um.ctime.sec + 100,
            nsec: 0,
        };
        f.set_metadata(&um).unwrap();
        assert_ne!(f.metadata().unwrap().ctime, before.ctime);
        assert!(fs.updates_atime());
    }

    /// generic/184: `mknod c 1 3` on EclipseFS is `/dev/null`: the node
    /// says which device it is, and the open goes to that device.
    #[test]
    fn a_device_node_names_its_device() {
        let disk = formatted(16 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let null = root
            .create2("null", FileType::CharDevice, 0o666, (1 << 8) | 3)
            .unwrap();
        assert_eq!(null.device_number(), Some((1 << 8) | 3));
        let blk = root
            .create2("sda", FileType::BlockDevice, 0o660, 8 << 8)
            .unwrap();
        assert_eq!(blk.device_number(), Some(8 << 8));
        let f = root.create("f", FileType::File, 0o644).unwrap();
        assert_eq!(f.device_number(), None);
        let p = root.create("p", FileType::NamedPipe, 0o644).unwrap();
        assert_eq!(p.device_number(), None);
    }

    /// generic/173: a store through a shared mapping on a full volume is
    /// refused when it is made (`page_mkwrite`, `SIGBUS`), where it was
    /// let through and lost when written back.
    #[test]
    fn a_shared_store_on_a_full_volume_is_refused() {
        let disk = formatted(16 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let f = root.create("big", FileType::File, 0o644).unwrap();
        f.write_at(0, &[7u8; 64 * 1024]).unwrap();
        assert!(f.may_write_page(0));
        let spc = root.create("spc", FileType::File, 0o644).unwrap();
        let ino = spc.downcast_ref::<EclipseMountINode>().unwrap().ino;
        let mut at = 0;
        loop {
            let avail = fs.inner.lock().fsinfo().avail_bytes;
            if avail == 0 || fs.inner.lock().fallocate(ino, 0, at, avail).is_err() {
                break;
            }
            at += avail;
            fs.sync().unwrap();
        }
        assert!(!f.may_write_page(0));
        root.unlink("spc").unwrap();
        drop(spc);
        fs.sync().unwrap();
        assert!(f.may_write_page(0));
    }

    /// A disk that fills up: what is kept never outgrows the room there is,
    /// so the write that does not fit is refused itself (`ENOSPC` from the
    /// write, not lost later), and everything before it is on the disk.
    #[test]
    fn a_full_disk_refuses_the_write_not_a_later_flush() {
        let disk = formatted(16 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk.clone()), false).unwrap();
        let f = fs
            .root_inode()
            .create("fill", FileType::File, 0o644)
            .unwrap();
        let chunk = vec![0x5Au8; 64 * 1024];
        let mut written = 0usize;
        let refused = loop {
            match f.write_at(written, &chunk) {
                Ok(n) => written += n,
                Err(e) => break e,
            }
            assert!(written < 64 * 1024 * 1024, "never full");
        };
        assert_eq!(refused, FsError::NoDeviceSpace);
        // The refused write may have written a part before it ran out, as
        // it always could; what came before it is all there.
        let size = f.metadata().unwrap().size;
        assert!(
            size >= written && size < written + chunk.len(),
            "size {} written {}",
            size,
            written
        );
        f.sync_all().unwrap();
        drop(f);
        drop(fs);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let f = fs.root_inode().find("fill").unwrap();
        assert_eq!(f.metadata().unwrap().size, size);
        let mut back = vec![0u8; chunk.len()];
        assert_eq!(
            f.read_at(written - chunk.len(), &mut back).unwrap(),
            chunk.len()
        );
        assert!(back == chunk);
    }

    /// A kept write's mtime is the time of the write, before the flush and
    /// after it: the flush used to stamp its own time, and two files written
    /// in one order then looked modified in the other.
    #[test]
    fn kept_write_mtime_stays_at_flush() {
        let disk = formatted(16 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let a = root.create("a", FileType::File, 0o644).unwrap();
        let b = root.create("b", FileType::File, 0o644).unwrap();
        drop(fs.inner.lock());
        // b written first, then a.
        b.write_at(0, b"bbbb").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        a.write_at(0, b"aaaa").unwrap();
        assert!(fs.inner.pending.bytes() > 0, "kept");
        let ma = a.metadata().unwrap().mtime;
        let mb = b.metadata().unwrap().mtime;
        assert!(
            (mb.sec, mb.nsec) < (ma.sec, ma.nsec),
            "b before a while kept"
        );
        std::thread::sleep(std::time::Duration::from_millis(30));
        drop(fs.inner.lock());
        let ma2 = a.metadata().unwrap().mtime;
        let mb2 = b.metadata().unwrap().mtime;
        std::println!("a {:?} -> {:?}, b {:?} -> {:?}", ma, ma2, mb, mb2);
        assert_eq!(
            (ma.sec, ma.nsec),
            (ma2.sec, ma2.nsec),
            "a's mtime moved at the flush"
        );
        assert_eq!(
            (mb.sec, mb.nsec),
            (mb2.sec, mb2.nsec),
            "b's mtime moved at the flush"
        );
    }

    /// A listing read before a create, kept after the create has dropped
    /// the directory's listing, would hide the new name.
    #[test]
    fn listing_kept_during_a_create_shows_the_new_name() {
        let disk = formatted(32 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let dir = fs.root;
        let stop = Arc::new(core::sync::atomic::AtomicBool::new(false));
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let (fs, stop) = (fs.clone(), stop.clone());
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        fs.invalidate_dir(dir);
                        let _ = fs.listing(dir);
                    }
                })
            })
            .collect();
        let mut missed = 0;
        for k in 0..3000 {
            let name = alloc::format!("f{}", k);
            root.create(&name, FileType::File, 0o644).unwrap();
            let l = fs.listing(dir).unwrap();
            if !l.iter().any(|(n, _, _)| *n == name) {
                missed += 1;
            }
        }
        stop.store(true, Ordering::Relaxed);
        for r in readers {
            r.join().unwrap();
        }
        assert_eq!(missed, 0, "creates whose name the cached listing missed");
    }

    /// Reading a symlink's target holds the lock shared: no exclusive
    /// holder, so the attributes read shared stay good for everyone.
    #[test]
    fn symlink_reads_leave_the_lock_shared() {
        let disk = formatted(16 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let root = fs.root_inode();
        let l = root.create("l", FileType::SymLink, 0o777).unwrap();
        l.write_at(0, b"some/target").unwrap();
        drop(fs.inner.lock());
        let gen = fs.inner.gen.load(Ordering::SeqCst);
        let mut t = [0u8; 32];
        let n = l.read_at(0, &mut t).unwrap();
        assert_eq!(&t[..n], b"some/target");
        let n = l.read_at(5, &mut t).unwrap();
        assert_eq!(&t[..n], b"target");
        assert_eq!(l.read_at(11, &mut t).unwrap(), 0);
        assert_eq!(l.read_at(64, &mut t).unwrap(), 0);
        let n = l.read_at(0, &mut t[..4]).unwrap();
        assert_eq!(&t[..n], b"some");
        assert_eq!(
            fs.inner.gen.load(Ordering::SeqCst),
            gen,
            "took it exclusively"
        );
    }

    /// The committer gets the lock even while readers always hold it
    /// shared: after `COMMIT_MISSES` busy ticks it waits for it.
    #[test]
    fn committer_waits_for_the_lock_after_missed_ticks() {
        let disk = formatted(16 * 1024 * 1024);
        let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let reader = {
            let fs = fs.clone();
            std::thread::spawn(move || {
                let g = fs.inner.shared().unwrap();
                held_tx.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(100));
                drop(g);
            })
        };
        held_rx.recv().unwrap();
        let mut missed = 0;
        for _ in 1..COMMIT_MISSES {
            assert!(fs.inner.commit_lock(&mut missed).is_none(), "busy tick");
        }
        // This one waits for the reader instead of missing again.
        assert!(fs.inner.commit_lock(&mut missed).is_some());
        assert_eq!(missed, 0);
        reader.join().unwrap();
        assert!(fs.inner.commit_lock(&mut missed).is_some());
    }
}

#[cfg(test)]
#[path = "eclipsefs_ext4_bench.rs"]
mod ext4_bench;
