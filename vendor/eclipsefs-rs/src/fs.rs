//! The mounted filesystem: [`EclipseFS`] picks the driver for the image's
//! format version and forwards every call to it.
//!
//! The method set is the one the kernel's mount adapter and `xtask` call on
//! `btrfs::Btrfs`, with the same argument and error conventions: inode
//! numbers are `u64`, writes are POSIX-style partial on a full device, and
//! every mutating call is applied as a whole or not at all after a crash.
//!
//! - v0.4 ([`cow`](crate::cow), what [`mkfs::format`](crate::mkfs::format)
//!   creates): copy-on-write B+ trees, file data never overwritten in place.
//! - v0.3 ([`v3`](crate::v3)): in-place updates under a metadata journal,
//!   kept so existing images still mount.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::compress::Compression;
use crate::cow::{CowFs, OpenCheck, SendStats};
use crate::cow::{EncryptionPolicy, KeyStatus};
use crate::device::BlockDevice;
use crate::format::{FileKind, BLOCK_SIZE, MAGIC};
use crate::v3::EclipseFsV3;
use crate::volume::{ChunkKind, Profile, Tier};
use crate::{Error, Result};

/// Operations grouped into one transaction at most (unless `sync` or the
/// journal's size commits earlier).
pub const COMMIT_OPS: u32 = 64;

/// Directory entry returned by [`EclipseFS::readdir`].
#[derive(Debug, Clone)]
pub struct DirEntry {
    pub ino: u64,
    /// The name as text, for showing it: [`name_bytes`](Self::name_bytes)
    /// when that is UTF-8, else a lossy copy that names no file.
    pub name: String,
    /// The name as it is on the disk. On Linux a name is bytes (anything but
    /// `/` and NUL), and this is the one to look the entry up by.
    pub name_bytes: Vec<u8>,
    pub kind: FileKind,
}

impl DirEntry {
    /// The entry named `name_bytes`.
    pub fn new(ino: u64, name_bytes: Vec<u8>, kind: FileKind) -> Self {
        let name = String::from_utf8_lossy(&name_bytes).into_owned();
        DirEntry {
            ino,
            name,
            name_bytes,
            kind,
        }
    }
}

/// A name for the v0.3 format, whose `&str` API takes only UTF-8: a name
/// that is not is no file of it (`NotFound` to look up, `Invalid` to make).
fn v3_name(name: &[u8], or: Error) -> Result<&str> {
    core::str::from_utf8(name).map_err(|_| or)
}

/// Inode attributes.
#[derive(Debug, Clone)]
pub struct InodeStat {
    pub ino: u64,
    pub kind: FileKind,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub nbytes: u64,
    pub rdev: u64,
    pub atime: (u64, u32),
    pub mtime: (u64, u32),
    pub ctime: (u64, u32),
}

/// How much a file's data takes on disk (see [`EclipseFS::compsize`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompSize {
    pub disk_bytes: u64,
    pub uncompressed_bytes: u64,
    /// Pieces of compressed extents the file maps.
    pub compressed_extents: u64,
}

/// One mapped piece of a file (see [`EclipseFS::fiemap`]), as
/// `FS_IOC_FIEMAP` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMapping {
    /// Byte offset in the file.
    pub logical: u64,
    /// Byte address on the filesystem's (logical) disk space; 0 for inline
    /// data, which lives in the tree.
    pub physical: u64,
    pub length: u64,
    /// `FIEMAP_EXTENT_*` bits.
    pub flags: u32,
}

/// `FIEMAP_EXTENT_LAST`: the last piece of the file.
pub const FIEMAP_EXTENT_LAST: u32 = 0x1;
/// `FIEMAP_EXTENT_ENCODED`: compressed on disk.
pub const FIEMAP_EXTENT_ENCODED: u32 = 0x8;
/// `FIEMAP_EXTENT_NOT_ALIGNED`: not block aligned (inline data).
pub const FIEMAP_EXTENT_NOT_ALIGNED: u32 = 0x100;
/// `FIEMAP_EXTENT_DATA_INLINE`: stored with the metadata.
pub const FIEMAP_EXTENT_DATA_INLINE: u32 = 0x200;
/// `FIEMAP_EXTENT_UNWRITTEN`: preallocated, reads as zeros.
pub const FIEMAP_EXTENT_UNWRITTEN: u32 = 0x800;
/// `FIEMAP_EXTENT_SHARED`: shared with a snapshot or a reflink.
pub const FIEMAP_EXTENT_SHARED: u32 = 0x2000;

/// One device of the filesystem (see [`EclipseFS::devices`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceInfo {
    pub devid: u32,
    pub size_bytes: u64,
    /// Bytes chunks take on it.
    pub allocated_bytes: u64,
    /// False when mounted degraded without it.
    pub present: bool,
    /// Fast or slow, for tiered placement.
    pub tier: Tier,
}

/// One chunk of the logical space (see [`EclipseFS::chunks`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkInfo {
    /// First logical byte.
    pub logical: u64,
    pub kind: ChunkKind,
    pub profile: Profile,
    pub size_bytes: u64,
    pub used_bytes: u64,
    /// Where each stripe starts: device and byte offset.
    pub stripes: Vec<(u32, u64)>,
}

/// What [`EclipseFS::balance`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BalanceReport {
    /// Chunks copied to a new place (and profile).
    pub relocated: u64,
    /// Empty chunks given back to the devices.
    pub freed: u64,
}

/// One subvolume's quota group (see [`EclipseFS::qgroup_show`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QgroupInfo {
    /// Subvolume id.
    pub id: u64,
    /// File bytes its files hold (what the limit applies to).
    pub referenced: u64,
    /// Most `referenced` may grow to.
    pub limit: Option<u64>,
    /// Data bytes on disk its files point at.
    pub disk_referenced: u64,
    /// Of those, the ones no other subvolume points at.
    pub exclusive: u64,
}

/// statfs-style numbers.
#[derive(Debug, Clone, Copy)]
pub struct FsStat {
    pub block_size: u64,
    pub total_bytes: u64,
    pub bytes_used: u64,
    /// What file data may still take (`statfs`'s `f_bavail`): the free
    /// space less the blocks kept back for the tree.
    pub avail_bytes: u64,
}

/// What [`EclipseFS::check`] verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckReport {
    pub inodes: u64,
    pub directories: u64,
    /// Blocks in use, all accounted for.
    pub blocks_used: u64,
}

/// What [`EclipseFS::scrub`] read and what failed verification.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScrubReport {
    /// Tree nodes read (each once, however many trees share it).
    pub tree_nodes: u64,
    /// File data blocks read.
    pub data_blocks: u64,
    /// Nodes whose checksum, header or place in the tree is wrong.
    pub bad_tree_nodes: Vec<u64>,
    /// Data blocks whose contents do not match their checksum.
    pub bad_data_blocks: Vec<u64>,
    /// Bad copies rewritten from a good one (volumes with DUP or RAID).
    pub repaired: u64,
}

impl ScrubReport {
    pub fn is_clean(&self) -> bool {
        self.bad_tree_nodes.is_empty() && self.bad_data_blocks.is_empty()
    }
}

/// What [`EclipseFS::repair`] found and changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepairReport {
    /// The scrub repair starts with: bad copies rewritten from good ones,
    /// and what has no good copy left.
    pub scrub: ScrubReport,
    /// Reference count ranges that were wrong (or missing, or extra).
    pub refcounts_fixed: u64,
    /// Blocks marked free while in use, or in use while nothing holds them.
    pub bitmap_blocks_fixed: u64,
    /// Items deleted: of inodes that do not exist, that do not decode, or
    /// file extents that overlap, sit on metadata or belong to a special
    /// file.
    pub items_removed: u64,
    /// Directory entries dropped (naming a missing inode, a second name of
    /// a directory, a duplicate name).
    pub entries_removed: u64,
    /// `DIR_ITEM`, `INODE_REF` and `DIR_INDEX` items rewritten to agree.
    pub entries_fixed: u64,
    /// Inodes (and subvolume counters) whose link count, parent, size or
    /// byte count was corrected.
    pub inodes_fixed: u64,
    /// Inodes linked into `lost+found` (no name left, or cut off by a
    /// directory cycle).
    pub lost_found: u64,
    /// Data checksums dropped (no extent references the block) and
    /// computed (a block that needs one had none).
    pub csums_dropped: u64,
    pub csums_added: u64,
    /// Problems repair could not fix (orphans of an encrypted root, a
    /// subvolume without its root directory).
    pub unrepaired: u64,
    /// What [`EclipseFS::check`] still reports after the repair (`None`:
    /// the filesystem is consistent).
    pub still_damaged: Option<&'static str>,
}

impl RepairReport {
    /// Whether the repair changed anything.
    pub fn changed(&self) -> bool {
        self.scrub.repaired
            + self.refcounts_fixed
            + self.bitmap_blocks_fixed
            + self.items_removed
            + self.entries_removed
            + self.entries_fixed
            + self.inodes_fixed
            + self.lost_found
            + self.csums_dropped
            + self.csums_added
            > 0
    }

    /// Consistent after the repair, with every block readable.
    pub fn is_clean(&self) -> bool {
        self.still_damaged.is_none() && self.unrepaired == 0 && self.scrub.is_clean()
    }
}

/// One subvolume or snapshot, from [`EclipseFS::list_subvolumes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubvolInfo {
    pub id: u64,
    /// Handle of its root directory.
    pub root: u64,
    /// Subvolume holding the entry that names it (0 for the top one).
    pub parent: u64,
    /// Handle of the directory holding that entry (0 for the top one).
    pub dir: u64,
    pub name: String,
    pub read_only: bool,
    /// Subvolume it is a snapshot of (0 if none).
    pub snapshot_of: u64,
    /// Generation the snapshot was taken at.
    pub snapshot_gen: u64,
    pub created: (u64, u32),
    pub uuid: [u8; 16],
    /// UUID of the subvolume it is a snapshot of (zero if none).
    pub parent_uuid: [u8; 16],
    /// UUID of the subvolume a `receive` made it from (zero if none).
    pub received_uuid: [u8; 16],
}

/// What the superblock at the start of a device says, read without
/// mounting (what `blkid` and `btrfs device scan` look at).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceProbe {
    /// Full on-disk format version (`0x0004_0000` for v0.4).
    pub version: u32,
    pub uuid: [u8; 16],
    pub label: String,
    /// This device's id in its volume (1 on a filesystem of one device).
    pub devid: u32,
    /// Devices the volume is made of.
    pub num_devices: u32,
    /// Generation of the last commit this device saw.
    pub generation: u64,
    /// Bytes of the filesystem this one device must hold: all of it on a
    /// single device, only its own superblock in a volume (whose chunks
    /// the chunk map places).
    pub min_device_bytes: u64,
}

/// Read the superblock of `dev` (see [`DeviceProbe`]). `BadSuperblock` if
/// it holds no EclipseFS, `Unsupported` for a format this crate cannot
/// mount, `Corrupt` if the checksum is wrong.
pub fn probe(dev: &dyn BlockDevice) -> Result<DeviceProbe> {
    if dev.size() < BLOCK_SIZE {
        return Err(Error::BadSuperblock);
    }
    let mut buf = vec![0u8; BLOCK_SIZE as usize];
    dev.read_at(0, &mut buf)?;
    if &buf[0..9] != MAGIC {
        return Err(Error::BadSuperblock);
    }
    let version = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
    let label = |l: &[u8]| {
        let end = l.iter().position(|&c| c == 0).unwrap_or(l.len());
        String::from_utf8_lossy(&l[..end]).into_owned()
    };
    match version >> 16 {
        3 => {
            let sb = crate::format::Superblock::decode(&buf)?;
            Ok(DeviceProbe {
                version: sb.version,
                uuid: sb.uuid,
                label: label(&sb.label),
                devid: 1,
                num_devices: 1,
                generation: sb.generation,
                min_device_bytes: sb.total_blocks * BLOCK_SIZE,
            })
        }
        4 => {
            let sb = crate::cowfmt::SuperV4::decode(&buf)?;
            let (devid, num_devices, min) = match &sb.vol {
                Some(v) => (v.devid, v.num_devices, BLOCK_SIZE),
                None => (1, 1, sb.total_blocks * BLOCK_SIZE),
            };
            Ok(DeviceProbe {
                version,
                uuid: sb.uuid,
                label: label(&sb.label),
                devid,
                num_devices,
                generation: sb.generation,
                min_device_bytes: min,
            })
        }
        _ => Err(Error::Unsupported("EclipseFS format version")),
    }
}

// One per mounted filesystem: the size difference does not matter.
#[allow(clippy::large_enum_variant)]
enum Driver {
    V3(EclipseFsV3),
    V4(CowFs),
}

/// A mounted EclipseFS filesystem.
pub struct EclipseFS {
    driver: Driver,
}

/// A call on either driver; on v0.4 under [`CowFs::guard`], so that a call
/// failing half way through a change aborts the transaction.
macro_rules! dispatch {
    ($self:ident, $fs:ident => $e:expr) => {
        match &mut $self.driver {
            Driver::V3($fs) => $e,
            Driver::V4($fs) => $fs.guard(|$fs| $e),
        }
    };
}

macro_rules! dispatch_ref {
    ($self:ident, $fs:ident => $e:expr) => {
        match &$self.driver {
            Driver::V3($fs) => $e,
            Driver::V4($fs) => $e,
        }
    };
}

impl EclipseFS {
    /// Mount the filesystem on `dev`, replaying the journal first.
    pub fn mount(dev: Arc<dyn BlockDevice>, read_only: bool) -> Result<Self> {
        if dev.size() < BLOCK_SIZE {
            return Err(Error::BadSuperblock);
        }
        let mut buf = vec![0u8; BLOCK_SIZE as usize];
        dev.read_at(0, &mut buf)?;
        if &buf[0..9] != MAGIC {
            return Err(Error::BadSuperblock);
        }
        let version = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        let driver = match version >> 16 {
            3 => Driver::V3(EclipseFsV3::mount(dev, read_only)?),
            4 => Driver::V4(CowFs::mount(dev, read_only)?),
            _ => return Err(Error::Unsupported("EclipseFS format version")),
        };
        Ok(Self { driver })
    }

    /// Mount a filesystem made of several devices (given in any order),
    /// as `mount -o device=...` does for btrfs. A single device works too.
    pub fn mount_devices(devs: Vec<Arc<dyn BlockDevice>>, read_only: bool) -> Result<Self> {
        Self::mount_volume(devs, read_only, false)
    }

    /// [`mount_devices`](Self::mount_devices) with devices missing
    /// (`-o degraded`): works while every block keeps a copy on the
    /// devices given. Writes go to the copies that are there; new chunks
    /// stay off the missing devices.
    pub fn mount_degraded(devs: Vec<Arc<dyn BlockDevice>>, read_only: bool) -> Result<Self> {
        Self::mount_volume(devs, read_only, true)
    }

    fn mount_volume(
        devs: Vec<Arc<dyn BlockDevice>>,
        read_only: bool,
        degraded: bool,
    ) -> Result<Self> {
        if devs.len() == 1 && !degraded {
            return Self::mount(devs[0].clone(), read_only);
        }
        let mut buf = vec![0u8; BLOCK_SIZE as usize];
        for d in &devs {
            d.read_at(0, &mut buf)?;
            let version = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
            if &buf[0..9] != MAGIC || version >> 16 != 4 {
                return Err(Error::BadSuperblock);
            }
        }
        Ok(Self {
            driver: Driver::V4(CowFs::mount_devices(devs, read_only, degraded)?),
        })
    }

    /// Generation of the last committed transaction (btrfs `transid`).
    pub fn generation(&self) -> u64 {
        match &self.driver {
            Driver::V3(f) => f.generation(),
            Driver::V4(f) => f.generation(),
        }
    }

    /// Major format version of the mounted image (3 or 4).
    pub fn format_version(&self) -> u32 {
        match self.driver {
            Driver::V3(_) => 3,
            Driver::V4(_) => 4,
        }
    }

    /// Forget clean cached metadata (v0.4; nothing on v0.3), so the next
    /// reads come from the device.
    pub fn drop_caches(&mut self) {
        if let Driver::V4(fs) = &mut self.driver {
            fs.drop_caches();
        }
    }

    /// Clock used for timestamps (seconds, nanoseconds since the epoch).
    /// What says the caller is being killed: a long reflink stops between
    /// batches of extents with [`Error::Interrupted`] once it answers true.
    /// v0.3 has no reflinks.
    pub fn set_interrupt(&mut self, interrupt: fn() -> bool) {
        if let Driver::V4(fs) = &mut self.driver {
            fs.set_interrupt(interrupt);
        }
    }

    pub fn set_clock(&mut self, clock: fn() -> (u64, u32)) {
        match &mut self.driver {
            Driver::V3(fs) => fs.set_clock(clock),
            Driver::V4(fs) => fs.set_clock(clock),
        }
    }

    pub fn label(&self) -> String {
        dispatch_ref!(self, fs => fs.label())
    }

    pub fn uuid(&self) -> [u8; 16] {
        dispatch_ref!(self, fs => fs.uuid())
    }

    pub fn nodesize(&self) -> usize {
        BLOCK_SIZE as usize
    }

    pub fn sectorsize(&self) -> usize {
        BLOCK_SIZE as usize
    }

    pub fn root_ino(&self) -> u64 {
        dispatch_ref!(self, fs => fs.root_ino())
    }

    pub fn fsinfo(&self) -> FsStat {
        dispatch_ref!(self, fs => fs.fsinfo())
    }

    /// Commit everything and flush the device.
    pub fn sync(&mut self) -> Result<()> {
        dispatch!(self, fs => fs.sync())
    }

    /// Make file `ino` durable (`fsync`/`fdatasync`). On v0.4 a regular
    /// file whose changes since the last commit are writes, truncates and
    /// attribute changes gets one record in the fsync log and one device
    /// flush; anything else commits, as [`sync`](Self::sync) does.
    pub fn fsync(&mut self, ino: u64) -> Result<()> {
        match &mut self.driver {
            Driver::V3(fs) => fs.sync(),
            Driver::V4(fs) => fs.guard(|fs| fs.fsync(ino)),
        }
    }

    /// Commit every `secs` seconds of the clock instead of every
    /// [`COMMIT_OPS`] operations (v0.4; `None` restores the default). The
    /// caller runs [`commit_if_due`](Self::commit_if_due) from a timer.
    pub fn set_commit_interval(&mut self, secs: Option<u64>) {
        if let Driver::V4(fs) = &mut self.driver {
            fs.set_commit_interval(secs);
        }
    }

    /// Who has which files open (v0.4; see [`OpenCheck`]): a file whose
    /// last name goes while it is open stays readable and writable until
    /// [`purge_orphans`](Self::purge_orphans) finds it closed. v0.3 frees
    /// it at once.
    pub fn set_open_check(&mut self, f: Option<OpenCheck>) {
        if let Driver::V4(fs) = &mut self.driver {
            fs.set_open_check(f);
        }
    }

    /// Free the files left without a name while open that are now closed;
    /// returns how many.
    pub fn purge_orphans(&mut self) -> Result<usize> {
        match &mut self.driver {
            Driver::V3(_) => Ok(0),
            Driver::V4(fs) => fs.guard(|fs| fs.purge_orphans()),
        }
    }

    /// Commit if the commit interval has passed (and anything changed).
    pub fn commit_if_due(&mut self) -> Result<bool> {
        match &mut self.driver {
            Driver::V3(fs) => fs.sync().map(|_| false),
            Driver::V4(fs) => fs.guard(|fs| fs.commit_if_due()),
        }
    }

    /// Whether [`write_atomic`](Self::write_atomic) works on `ino` (v0.4
    /// regular files that are not no-COW).
    pub fn atomic_write_supported(&mut self, ino: u64) -> Result<bool> {
        match &mut self.driver {
            Driver::V3(_) => Ok(false),
            Driver::V4(fs) => fs.atomic_write_supported(ino),
        }
    }

    /// [`Self::atomic_write_supported`] through `&self`, for a holder of
    /// the shared lock: `None` when it cannot be told that way.
    pub fn atomic_write_supported_shared(&self, ino: u64) -> Result<Option<bool>> {
        match &self.driver {
            Driver::V3(_) => Ok(Some(false)),
            Driver::V4(fs) => fs.atomic_write_supported_shared(ino),
        }
    }

    /// `RWF_ATOMIC`: write all of `data` or nothing, untorn by a crash (at
    /// most [`ATOMIC_WRITE_MAX`](crate::cow::ATOMIC_WRITE_MAX) bytes).
    pub fn write_atomic(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize> {
        self.v4(|fs| fs.write_atomic(ino, offset, data))
    }

    /// fsync log records written since mount (0 on v0.3).
    pub fn fsync_log_records(&self) -> u64 {
        match &self.driver {
            Driver::V3(_) => 0,
            Driver::V4(fs) => fs.log_records(),
        }
    }

    /// Grow the filesystem to the device's current size. `Ok(true)` if it grew.
    pub fn grow_to_device(&mut self) -> Result<bool> {
        dispatch!(self, fs => fs.grow_to_device())
    }

    pub fn stat(&mut self, ino: u64) -> Result<InodeStat> {
        dispatch!(self, fs => fs.stat(ino))
    }

    pub fn set_attr(
        &mut self,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        atime: Option<(u64, u32)>,
        mtime: Option<(u64, u32)>,
    ) -> Result<()> {
        dispatch!(self, fs => fs.set_attr(ino, mode, uid, gid, atime, mtime))
    }

    /// Whether a later write of `len` bytes at `offset` of `ino` will find
    /// room (`page_mkwrite`). A v0.3 image writes in place: always.
    pub fn can_store(&mut self, ino: u64, offset: u64, len: u64) -> Result<bool> {
        match &mut self.driver {
            Driver::V3(_) => Ok(true),
            Driver::V4(fs) => match fs.guard(|fs| fs.can_store(ino, offset, len)) {
                Ok(false) if self.reclaim_space() => self.v4(|fs| fs.can_store(ino, offset, len)),
                r => r,
            },
        }
    }

    /// A read moved the access time of `ino` to `t`: no change time with
    /// it. A v0.3 image keeps the times it has.
    pub fn touch_atime(&mut self, ino: u64, t: (u64, u32)) -> Result<()> {
        self.v4(|fs| fs.touch_atime(ino, t))
    }

    pub fn lookup(&mut self, dir: u64, name: &(impl AsRef<[u8]> + ?Sized)) -> Result<u64> {
        let name = name.as_ref();
        match &mut self.driver {
            Driver::V3(fs) => fs.lookup(dir, v3_name(name, Error::NotFound)?),
            Driver::V4(fs) => fs.lookup(dir, name),
        }
    }

    /// Entries of `dir` in creation order, without `.` and `..`.
    pub fn readdir(&mut self, dir: u64) -> Result<Vec<DirEntry>> {
        dispatch!(self, fs => fs.readdir(dir))
    }

    pub fn create(
        &mut self,
        dir: u64,
        name: &(impl AsRef<[u8]> + ?Sized),
        kind: FileKind,
        mode: u32,
        rdev: u64,
    ) -> Result<u64> {
        let name = name.as_ref();
        match &mut self.driver {
            Driver::V3(fs) => fs.create(dir, v3_name(name, Error::Invalid)?, kind, mode, rdev),
            Driver::V4(fs) => fs.guard(|fs| fs.create(dir, name, kind, mode, rdev)),
        }
    }

    pub fn symlink(
        &mut self,
        dir: u64,
        name: &(impl AsRef<[u8]> + ?Sized),
        target: &[u8],
    ) -> Result<u64> {
        let name = name.as_ref();
        match &mut self.driver {
            Driver::V3(fs) => fs.symlink(dir, v3_name(name, Error::Invalid)?, target),
            Driver::V4(fs) => fs.guard(|fs| fs.symlink(dir, name, target)),
        }
    }

    pub fn write_symlink(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize> {
        dispatch!(self, fs => fs.write_symlink(ino, offset, data))
    }

    pub fn read_link(&mut self, ino: u64) -> Result<Vec<u8>> {
        dispatch!(self, fs => fs.read_link(ino))
    }

    /// Parent directory of directory `ino`.
    pub fn parent(&mut self, ino: u64) -> Result<u64> {
        dispatch!(self, fs => fs.parent(ino))
    }

    pub fn link(&mut self, dir: u64, name: &(impl AsRef<[u8]> + ?Sized), ino: u64) -> Result<()> {
        let name = name.as_ref();
        match &mut self.driver {
            Driver::V3(fs) => fs.link(dir, v3_name(name, Error::Invalid)?, ino),
            Driver::V4(fs) => fs.guard(|fs| fs.link(dir, name, ino)),
        }
    }

    pub fn unlink(&mut self, dir: u64, name: &(impl AsRef<[u8]> + ?Sized)) -> Result<()> {
        let name = name.as_ref();
        match &mut self.driver {
            Driver::V3(fs) => fs.unlink(dir, v3_name(name, Error::NotFound)?),
            Driver::V4(fs) => fs.guard(|fs| fs.unlink(dir, name)),
        }
    }

    pub fn rename(
        &mut self,
        old_dir: u64,
        old_name: &(impl AsRef<[u8]> + ?Sized),
        new_dir: u64,
        new_name: &(impl AsRef<[u8]> + ?Sized),
    ) -> Result<()> {
        let (old_name, new_name) = (old_name.as_ref(), new_name.as_ref());
        match &mut self.driver {
            Driver::V3(fs) => fs.rename(
                old_dir,
                v3_name(old_name, Error::NotFound)?,
                new_dir,
                v3_name(new_name, Error::Invalid)?,
            ),
            Driver::V4(fs) => fs.guard(|fs| fs.rename(old_dir, old_name, new_dir, new_name)),
        }
    }

    pub fn read(&mut self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize> {
        dispatch!(self, fs => fs.read(ino, offset, buf))
    }

    /// [`read`](Self::read) through `&self`, so that readers holding the
    /// filesystem shared run side by side. `Ok(None)`: this read needs the
    /// exclusive path (v0.3, compressed extents, a block that fails its
    /// checksum and wants repair; see `cow::shared`).
    pub fn read_shared(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<Option<usize>> {
        match &self.driver {
            Driver::V3(_) => Ok(None),
            Driver::V4(fs) => fs.read_shared(ino, offset, buf),
        }
    }

    /// [`stat`](Self::stat) through `&self`; `Ok(None)` as for
    /// [`read_shared`](Self::read_shared).
    pub fn stat_shared(&self, ino: u64) -> Result<Option<InodeStat>> {
        match &self.driver {
            Driver::V3(_) => Ok(None),
            Driver::V4(fs) => fs.stat_shared(ino),
        }
    }

    /// Move what the shared calls read into the cache they read without a
    /// lock. For a holder of the exclusive lock now and then (the periodic
    /// commit): until then, readers on several CPUs share a lock and slow
    /// one another down.
    pub fn adopt_shared(&mut self) {
        if let Driver::V4(fs) = &mut self.driver {
            fs.adopt_shared();
        }
    }

    /// The size of regular file `ino` when a write of `len` bytes at
    /// `offset` would pass the checks [`write`](Self::write) makes up front,
    /// through `&self`; `Ok(None)` when it might not, or on v0.3. See
    /// `CowFs::write_check_shared`.
    pub fn write_check_shared(&self, ino: u64, offset: u64, len: u64) -> Result<Option<u64>> {
        match &self.driver {
            Driver::V3(_) => Ok(None),
            Driver::V4(fs) => fs.write_check_shared(ino, offset, len),
        }
    }

    /// Bytes file data may take now, the metadata reserve left out (0 on
    /// v0.3, where no write is kept: see `write_check_shared`).
    pub fn data_room_bytes(&self) -> u64 {
        match &self.driver {
            Driver::V3(_) => 0,
            Driver::V4(fs) => fs.data_room_bytes(),
        }
    }

    /// [`lookup`](Self::lookup) through `&self`; `Ok(None)` sends the
    /// caller to the exclusive call (v0.3, an encrypted directory, a
    /// subvolume not loaded yet).
    pub fn lookup_shared(
        &self,
        dir: u64,
        name: &(impl AsRef<[u8]> + ?Sized),
    ) -> Result<Option<u64>> {
        match &self.driver {
            Driver::V3(_) => Ok(None),
            Driver::V4(fs) => fs.lookup_shared(dir, name.as_ref()),
        }
    }

    /// [`readdir`](Self::readdir) through `&self`; `Ok(None)` as for
    /// [`lookup_shared`](Self::lookup_shared).
    pub fn readdir_shared(&self, dir: u64) -> Result<Option<Vec<DirEntry>>> {
        match &self.driver {
            Driver::V3(_) => Ok(None),
            Driver::V4(fs) => fs.readdir_shared(dir),
        }
    }

    /// [`parent`](Self::parent) through `&self`; `Ok(None)` for the root
    /// of a subvolume, and as for [`lookup_shared`](Self::lookup_shared).
    pub fn parent_shared(&self, ino: u64) -> Result<Option<u64>> {
        match &self.driver {
            Driver::V3(_) => Ok(None),
            Driver::V4(fs) => fs.parent_shared(ino),
        }
    }

    pub fn write(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize> {
        let r = dispatch!(self, fs => fs.write(ino, offset, data));
        self.rest_after_reclaim(
            r,
            offset,
            data,
            |fs, off, d| dispatch!(fs, fs => fs.write(ino, off, d)),
        )
    }

    /// Space that files removed while open, or removed since the last
    /// commit, still hold, given back now (v0.4): the closed ones among
    /// the first are freed and the transaction commits. Whether anything
    /// may have come free. A write or `fallocate` that finds the disk full
    /// asks this before it says so: the space of a file removed a moment
    /// ago is the caller's (generic/371).
    fn reclaim_space(&mut self) -> bool {
        match &mut self.driver {
            Driver::V3(_) => false,
            Driver::V4(fs) => fs.guard(|fs| fs.reclaim_space()).unwrap_or(false),
        }
    }

    /// A write `r` of `data` at `offset` that ran out of space: once more,
    /// for what it did not write, if [`reclaim_space`](Self::reclaim_space)
    /// found some.
    fn rest_after_reclaim(
        &mut self,
        r: Result<usize>,
        offset: u64,
        data: &[u8],
        again: impl FnOnce(&mut Self, u64, &[u8]) -> Result<usize>,
    ) -> Result<usize> {
        let done = match r {
            Err(Error::NoSpace) => 0,
            Ok(n) if n < data.len() => n,
            r => return r,
        };
        if !self.reclaim_space() {
            return r;
        }
        match again(self, offset + done as u64, &data[done..]) {
            Ok(n) => Ok(done + n),
            Err(_) if done > 0 => Ok(done),
            Err(e) => Err(e),
        }
    }

    /// [`write`](Self::write) for `O_DIRECT`: on the device when it
    /// returns, and a block the device refuses leaves the file as it was
    /// there. v0.3 writes through its own device as for any write.
    pub fn write_direct(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize> {
        let direct = |fs: &mut Self, off: u64, d: &[u8]| match &mut fs.driver {
            Driver::V3(fs) => fs.write(ino, off, d),
            Driver::V4(fs) => fs.write_direct(ino, off, d),
        };
        let r = direct(self, offset, data);
        self.rest_after_reclaim(r, offset, data, direct)
    }

    /// [`write`](Self::write), with `at` as the file's modification and
    /// change time instead of now: for a write taken at `at` and handed
    /// over later (see [`write_check_shared`](Self::write_check_shared)).
    /// v0.3 keeps no such writes, and stamps now.
    pub fn write_at_time(
        &mut self,
        ino: u64,
        offset: u64,
        data: &[u8],
        at: (u64, u32),
    ) -> Result<usize> {
        let timed = |fs: &mut Self, off: u64, d: &[u8]| match &mut fs.driver {
            Driver::V3(fs) => fs.write(ino, off, d),
            Driver::V4(fs) => fs.write_at_time(ino, off, d, at),
        };
        let r = timed(self, offset, data);
        self.rest_after_reclaim(r, offset, data, timed)
    }

    /// Every run `(offset, data)` of `runs` written whole, in order: the
    /// same as calling [`write_at_time`](Self::write_at_time) (or
    /// [`write`](Self::write) without `at`) until each is done, but the
    /// inode is read and stored once, not once a run.
    pub fn write_many(
        &mut self,
        ino: u64,
        runs: &[(u64, &[u8])],
        at: Option<(u64, u32)>,
    ) -> Result<()> {
        match &mut self.driver {
            Driver::V3(fs) => {
                for &(offset, data) in runs {
                    let mut done = 0;
                    while done < data.len() {
                        done += fs.write(ino, offset + done as u64, &data[done..])?;
                    }
                }
                Ok(())
            }
            Driver::V4(fs) => fs.write_many(ino, runs, at),
        }
    }

    pub fn truncate(&mut self, ino: u64, new_size: u64) -> Result<()> {
        dispatch!(self, fs => fs.truncate(ino, new_size))
    }

    /// Full consistency check (fsck without repair); commits first on a
    /// writable mount.
    pub fn check(&mut self) -> Result<CheckReport> {
        dispatch!(self, fs => fs.check())
    }

    fn cow(&mut self) -> Result<&mut CowFs> {
        match &mut self.driver {
            Driver::V3(_) => Err(Error::Unsupported("needs format v0.4")),
            Driver::V4(fs) => Ok(fs),
        }
    }

    /// A v0.4-only call, under [`CowFs::guard`].
    fn v4<T>(&mut self, f: impl FnOnce(&mut CowFs) -> Result<T>) -> Result<T> {
        self.cow()?.guard(f)
    }

    /// New empty subvolume named `name` in `dir`; returns its root
    /// directory (btrfs `subvolume create`).
    pub fn create_subvolume(
        &mut self,
        dir: u64,
        name: &(impl AsRef<[u8]> + ?Sized),
    ) -> Result<u64> {
        self.v4(|fs| fs.create_subvolume(dir, name))
    }

    /// Snapshot of the subvolume whose root directory is `src`, named `name`
    /// in `dir`; returns its root directory. It shares every block with the
    /// source until either changes. Subvolumes nested in the source are not
    /// part of it (as on btrfs).
    pub fn snapshot(
        &mut self,
        src: u64,
        dir: u64,
        name: &(impl AsRef<[u8]> + ?Sized),
        read_only: bool,
    ) -> Result<u64> {
        self.v4(|fs| fs.snapshot(src, dir, name, read_only))
    }

    /// Delete the subvolume named `name` in `dir`, whatever it holds (but
    /// not while other subvolumes are nested in it).
    pub fn delete_subvolume(&mut self, dir: u64, name: &(impl AsRef<[u8]> + ?Sized)) -> Result<()> {
        self.v4(|fs| fs.delete_subvolume(dir, name))
    }

    /// Id of the subvolume inode `ino` lives in (5 for the top one).
    pub fn subvolume_of(&self, ino: u64) -> u64 {
        crate::cowfmt::split(ino).0
    }

    pub fn list_subvolumes(&mut self) -> Result<Vec<SubvolInfo>> {
        self.v4(|fs| fs.list_subvolumes())
    }

    /// Make subvolume `id` read-only or writable again.
    pub fn set_subvolume_read_only(&mut self, id: u64, read_only: bool) -> Result<()> {
        self.v4(|fs| fs.set_subvolume_read_only(id, read_only))
    }

    /// Subvolume mounted as `/` from the next mount on.
    pub fn set_default_subvolume(&mut self, id: u64) -> Result<()> {
        self.v4(|fs| fs.set_default_subvolume(id))
    }

    /// Make `dst` share the blocks of `src` (reflink, `FICLONERANGE`).
    /// Offsets are block-aligned; `len` is too unless the range ends at the
    /// end of `src` (0 means up to there). Works across subvolumes. Returns
    /// the bytes cloned.
    pub fn clone_range(
        &mut self,
        src: u64,
        src_off: u64,
        dst: u64,
        dst_off: u64,
        len: u64,
    ) -> Result<u64> {
        self.v4(|fs| fs.clone_range(src, src_off, dst, dst_off, len))
    }

    /// `FIDEDUPERANGE`: if the two ranges hold the same bytes, make `dst`
    /// share the blocks of `src`. Returns the bytes deduplicated (0 if
    /// they differ), at most 16 MiB per call.
    pub fn dedupe_range(
        &mut self,
        src: u64,
        src_off: u64,
        dst: u64,
        dst_off: u64,
        len: u64,
    ) -> Result<u64> {
        self.v4(|fs| fs.dedupe_range(src, src_off, dst, dst_off, len))
    }

    /// Value of extended attribute `name` (`user.`, `trusted.`, `security.`
    /// or `system.` namespace; POSIX ACLs are `system.posix_acl_*`).
    pub fn get_xattr(&mut self, ino: u64, name: &str) -> Result<Vec<u8>> {
        self.v4(|fs| fs.get_xattr(ino, name))
    }

    /// Names of every extended attribute of `ino`, sorted.
    pub fn list_xattrs(&mut self, ino: u64) -> Result<Vec<String>> {
        self.v4(|fs| fs.list_xattrs(ino))
    }

    /// Set an extended attribute; `flags` is `XATTR_CREATE`, `XATTR_REPLACE`
    /// or 0, as in setxattr(2).
    pub fn set_xattr(&mut self, ino: u64, name: &str, value: &[u8], flags: u32) -> Result<()> {
        self.v4(|fs| fs.set_xattr(ino, name, value, flags))
    }

    pub fn remove_xattr(&mut self, ino: u64, name: &str) -> Result<()> {
        self.v4(|fs| fs.remove_xattr(ino, name))
    }

    /// Inode flags (`FS_IOC_GETFLAGS`, Linux `FS_*_FL` values).
    pub fn get_flags(&mut self, ino: u64) -> Result<u32> {
        self.v4(|fs| fs.get_flags(ino))
    }

    /// [`get_flags`](Self::get_flags) through `&self`; `Ok(None)` as for
    /// [`read_shared`](Self::read_shared).
    pub fn get_flags_shared(&self, ino: u64) -> Result<Option<u32>> {
        match &self.driver {
            Driver::V3(_) => Ok(None),
            Driver::V4(fs) => fs.get_flags_shared(ino),
        }
    }

    /// [`get_xattr`](Self::get_xattr) through `&self`: `Some(None)` when
    /// there is no such attribute (a v0.3 image keeps none), `None` to ask
    /// again exclusively.
    pub fn get_xattr_shared(&self, ino: u64, name: &str) -> Result<Option<Option<Vec<u8>>>> {
        match &self.driver {
            Driver::V3(_) => Ok(Some(None)),
            Driver::V4(fs) => fs.get_xattr_shared(ino, name),
        }
    }

    /// `FS_IOC_SETFLAGS` (chattr): immutable, append-only, no-COW, ...
    pub fn set_flags(&mut self, ino: u64, flags: u32) -> Result<()> {
        self.v4(|fs| fs.set_flags(ino, flags))
    }

    /// fallocate(2): reserve blocks (`0` or `FALLOC_FL_KEEP_SIZE`), punch a
    /// hole (`PUNCH_HOLE | KEEP_SIZE`) or zero a range (`ZERO_RANGE`).
    pub fn fallocate(&mut self, ino: u64, mode: u32, offset: u64, len: u64) -> Result<()> {
        match self.v4(|fs| fs.fallocate(ino, mode, offset, len)) {
            Err(Error::NoSpace) if self.reclaim_space() => {
                self.v4(|fs| fs.fallocate(ino, mode, offset, len))
            }
            r => r,
        }
    }

    /// `compress=` mount option: compress new data of every file (not the
    /// no-COW or no-compression ones) with `algo`. Not stored on disk.
    pub fn set_mount_compression(&mut self, algo: Option<Compression>) -> Result<()> {
        self.cow()?.set_mount_compression(algo);
        Ok(())
    }

    /// Compression property of `ino` (`btrfs property get ... compression`).
    pub fn compression(&mut self, ino: u64) -> Result<Option<Compression>> {
        self.v4(|fs| fs.compression(ino))
    }

    /// Compress new data of `ino` with `algo` (or stop); a directory passes
    /// it on to files created in it.
    pub fn set_compression(&mut self, ino: u64, algo: Option<Compression>) -> Result<()> {
        self.v4(|fs| fs.set_compression(ino, algo))
    }

    /// The pieces of file `ino` that overlap bytes `start..start+len`, in
    /// file order (`FS_IOC_FIEMAP`, `filefrag`). Holes are left out;
    /// preallocated space is reported as unwritten.
    pub fn fiemap(&mut self, ino: u64, start: u64, len: u64) -> Result<Vec<FileMapping>> {
        self.v4(|fs| fs.fiemap(ino, start, len))
    }

    /// `lseek(SEEK_DATA)`: the first offset at or after `off` that holds
    /// data, or `None` when only holes (or preallocated space) follow.
    pub fn seek_data(&mut self, ino: u64, off: u64) -> Result<Option<u64>> {
        self.v4(|fs| fs.seek_data(ino, off))
    }

    /// `lseek(SEEK_HOLE)`: the first offset at or after `off` in a hole;
    /// the end of the file counts as one. `None` when `off` is past the end.
    pub fn seek_hole(&mut self, ino: u64, off: u64) -> Result<Option<u64>> {
        self.v4(|fs| fs.seek_hole(ino, off))
    }

    /// `btrfs filesystem defragment` of file bytes `start..start+len`:
    /// fragmented runs of extents shorter than `threshold` bytes (0 for
    /// the 32 MiB default) move to one contiguous run each; with
    /// `compress`, the data is rewritten compressed that way. Rewritten
    /// data is no longer shared with snapshots or clones. Returns the
    /// bytes rewritten.
    pub fn defrag(
        &mut self,
        ino: u64,
        start: u64,
        len: u64,
        threshold: u64,
        compress: Option<Compression>,
    ) -> Result<u64> {
        self.v4(|fs| fs.defrag(ino, start, len, threshold, compress))
    }

    /// Disk and file bytes of a file's data (as `compsize` reports).
    pub fn compsize(&mut self, ino: u64) -> Result<CompSize> {
        self.v4(|fs| fs.compsize(ino))
    }

    /// Source of random bytes for encryption nonces (the kernel's RNG).
    /// Without one, no encrypted inode can be created.
    pub fn set_random(&mut self, random: fn(&mut [u8])) {
        if let Driver::V4(fs) = &mut self.driver {
            fs.set_random(random);
        }
    }

    /// Add an encryption master key (16 to 64 bytes) for this mount;
    /// returns its identifier (`FS_IOC_ADD_ENCRYPTION_KEY`).
    pub fn add_encryption_key(&mut self, key: &[u8]) -> Result<[u8; 16]> {
        self.v4(|fs| fs.add_encryption_key(key))
    }

    /// Remove a master key (`FS_IOC_REMOVE_ENCRYPTION_KEY`): the keys of the
    /// files not open go with it, open ones keep theirs to their last
    /// close. Whether any do (`FILES_BUSY`).
    pub fn remove_encryption_key(&mut self, id: &[u8; 16]) -> Result<bool> {
        self.v4(|fs| fs.remove_encryption_key(id))
    }

    /// Whether master key `id` has been added.
    pub fn encryption_key_present(&mut self, id: &[u8; 16]) -> Result<bool> {
        Ok(self.cow()?.encryption_key_present(id))
    }

    /// Where master key `id` stands (`FS_IOC_GET_ENCRYPTION_KEY_STATUS`).
    pub fn encryption_key_status(&mut self, id: &[u8; 16]) -> Result<KeyStatus> {
        Ok(self.cow()?.encryption_key_status(id))
    }

    /// Let go of the keys of removed masters that closed files held;
    /// whether a removed master is still in use. For whoever mounted, after
    /// files close (see [`CowFs::release_closed_keys`]).
    pub fn release_closed_keys(&mut self) -> bool {
        match &mut self.driver {
            Driver::V3(_) => false,
            Driver::V4(fs) => fs.release_closed_keys(),
        }
    }

    /// The handles of the inodes holding keys derived from master `id`.
    pub fn encryption_key_users(&mut self, id: &[u8; 16]) -> Vec<u64> {
        match &mut self.driver {
            Driver::V3(_) => Vec::new(),
            Driver::V4(fs) => fs.encryption_key_users(id),
        }
    }

    /// The handles of the inodes still holding keys of removed masters.
    pub fn removed_key_users(&mut self) -> Vec<u64> {
        match &mut self.driver {
            Driver::V3(_) => Vec::new(),
            Driver::V4(fs) => fs.removed_key_users(),
        }
    }

    /// Encrypt empty directory `dir` with `policy`, whose key must have
    /// been added (`FS_IOC_SET_ENCRYPTION_POLICY`). What is created under
    /// it inherits the policy.
    pub fn set_encryption_policy(&mut self, dir: u64, policy: &EncryptionPolicy) -> Result<()> {
        self.v4(|fs| fs.set_encryption_policy(dir, policy))
    }

    /// The policy of `ino`, if it is encrypted
    /// (`FS_IOC_GET_ENCRYPTION_POLICY_EX`).
    pub fn encryption_policy(&mut self, ino: u64) -> Result<Option<EncryptionPolicy>> {
        match &mut self.driver {
            Driver::V3(_) => Ok(None),
            Driver::V4(fs) => fs.encryption_policy(ino),
        }
    }

    /// The nonce of encrypted inode `ino` (`FS_IOC_GET_ENCRYPTION_NONCE`).
    pub fn encryption_nonce(&mut self, ino: u64) -> Result<[u8; 16]> {
        self.v4(|fs| fs.encryption_nonce(ino))
    }

    /// `btrfs filesystem resize [devid:]size|max`: device `devid` (1 on
    /// a filesystem that is not a volume) becomes `size` bytes, or all of
    /// the device for `None`. Shrinking moves whatever is past the new end
    /// below it first (`NoSpace` if it does not fit). A size given stays
    /// over remounts; `None` lets mounting grow with the device again.
    /// Returns the new size in bytes.
    pub fn resize(&mut self, devid: u32, size: Option<u64>) -> Result<u64> {
        self.v4(|fs| fs.resize(devid, size))
    }

    /// `btrfs device add`: one more device; new chunks may use it at
    /// once, [`balance`](Self::balance) moves old ones. Returns its id.
    /// A filesystem on one device becomes a volume (nothing moves).
    pub fn add_device(&mut self, dev: Arc<dyn BlockDevice>) -> Result<u32> {
        self.v4(|fs| fs.add_device(dev))
    }

    /// `btrfs device remove`: move every chunk off device `devid` (which
    /// may be missing) and drop it; its superblock is wiped.
    pub fn remove_device(&mut self, devid: u32) -> Result<()> {
        self.v4(|fs| fs.remove_device(devid))
    }

    /// `btrfs replace`: `new` takes the place of device `devid` (which may
    /// be missing). Returns the new device's id.
    pub fn replace_device(&mut self, devid: u32, new: Arc<dyn BlockDevice>) -> Result<u32> {
        self.v4(|fs| fs.replace_device(devid, new))
    }

    /// `btrfs balance` (with `-dconvert`/`-mconvert` when given): rewrite
    /// every chunk with the data and metadata profiles, giving empty
    /// chunks back and spreading the rest over every device.
    pub fn balance(
        &mut self,
        data: Option<Profile>,
        meta: Option<Profile>,
    ) -> Result<BalanceReport> {
        self.v4(|fs| fs.balance(data, meta))
    }

    /// Mark device `devid` fast (SSD) or slow (HDD), or neither. With both
    /// kinds present, metadata and new data go to fast devices first.
    pub fn set_device_tier(&mut self, devid: u32, tier: Tier) -> Result<()> {
        self.v4(|fs| fs.set_device_tier(devid, tier))
    }

    /// The tier of device `devid` ([`Tier::Any`] when it has none).
    pub fn device_tier(&self, devid: u32) -> Tier {
        match &self.driver {
            Driver::V4(c) => c.device_tier(devid),
            Driver::V3(_) => Tier::Any,
        }
    }

    /// `btrfs device add` with a tier for the new device.
    pub fn add_device_tier(&mut self, dev: Arc<dyn BlockDevice>, tier: Tier) -> Result<u32> {
        let id = self.add_device(dev)?;
        if tier != Tier::Any {
            self.set_device_tier(id, tier)?;
        }
        Ok(id)
    }

    /// Move full data chunks from fast to slow devices and metadata chunks
    /// to fast ones (every data chunk on a fast device with `all`).
    pub fn tier_migrate(&mut self, all: bool) -> Result<BalanceReport> {
        self.v4(|fs| fs.tier_migrate(all))
    }

    /// Profiles of new data and metadata chunks.
    pub fn profiles(&self) -> (Profile, Profile) {
        match &self.driver {
            Driver::V4(c) => c.profiles(),
            Driver::V3(_) => (Profile::Single, Profile::Single),
        }
    }

    /// The size of device `devid` itself, in bytes: the most
    /// [`resize`](Self::resize) can make it. `None` when there is no such
    /// device (or it is missing), and on a v3 filesystem, which has none.
    pub fn device_bytes(&self, devid: u32) -> Option<u64> {
        match &self.driver {
            Driver::V4(c) => c.device_bytes(devid),
            Driver::V3(_) => None,
        }
    }

    /// `btrfs device usage`: every device of the filesystem.
    pub fn devices(&self) -> Vec<DeviceInfo> {
        match &self.driver {
            Driver::V4(c) => c.devices(),
            Driver::V3(_) => Vec::new(),
        }
    }

    /// Every chunk: logical range, kind, profile, use and stripes.
    pub fn chunks(&self) -> Vec<ChunkInfo> {
        match &self.driver {
            Driver::V4(c) => c.chunks(),
            Driver::V3(_) => Vec::new(),
        }
    }

    /// Whether quotas are on.
    pub fn quota_enabled(&self) -> bool {
        match &self.driver {
            Driver::V4(c) => c.quota_enabled(),
            Driver::V3(_) => false,
        }
    }

    /// `btrfs quota enable`: count the file bytes of every subvolume from
    /// now on, so limits can apply.
    pub fn quota_enable(&mut self) -> Result<()> {
        self.v4(|fs| fs.quota_enable())
    }

    /// `btrfs quota disable`: stop counting; limits stop applying.
    pub fn quota_disable(&mut self) -> Result<()> {
        self.v4(|fs| fs.quota_disable())
    }

    /// `btrfs quota rescan`: recount every subvolume.
    pub fn quota_rescan(&mut self) -> Result<()> {
        self.v4(|fs| fs.quota_rescan())
    }

    /// `btrfs qgroup limit`: most file bytes subvolume `id` may hold
    /// (`None`: no limit). Writes past it fail with `NoSpace` (EDQUOT).
    pub fn set_qgroup_limit(&mut self, id: u64, limit: Option<u64>) -> Result<()> {
        self.v4(|fs| fs.set_qgroup_limit(id, limit))
    }

    /// `btrfs qgroup show`: every subvolume's counter, limit and disk use.
    pub fn qgroup_show(&mut self) -> Result<Vec<QgroupInfo>> {
        self.v4(|fs| fs.qgroup_show())
    }

    /// btrfs send: write the read-only snapshot whose root directory is
    /// `snap` to `out` as a stream, in full or (with `parent`, an older
    /// read-only snapshot) as the changes since `parent`. Reflinks inside
    /// the snapshot are sent as clones.
    pub fn send(
        &mut self,
        snap: u64,
        parent: Option<u64>,
        out: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<SendStats> {
        self.v4(|fs| fs.send(snap, parent, out))
    }

    /// btrfs receive: make a read-only subvolume in `dir` from a stream
    /// [`send`](Self::send) wrote, read with `input` (which fills the
    /// buffer it is given). An incremental stream needs its parent
    /// received before. Nothing is left behind if the stream is cut or
    /// damaged. Returns the new subvolume's root directory.
    pub fn receive(
        &mut self,
        dir: u64,
        input: &mut dyn FnMut(&mut [u8]) -> Result<()>,
    ) -> Result<u64> {
        self.v4(|fs| fs.receive(dir, input))
    }

    /// Read every tree node and data block from the device and verify its
    /// checksum (btrfs scrub). On a writable mount of a volume with DUP or
    /// RAID copies, a bad copy is rewritten from a good one (counted in
    /// [`ScrubReport::repaired`]); a block with no good copy is reported.
    /// Commits first on a writable mount. Needs format v0.4.
    pub fn scrub(&mut self) -> Result<ScrubReport> {
        match &mut self.driver {
            Driver::V3(_) => Err(Error::Unsupported("scrub needs format v0.4")),
            Driver::V4(fs) => fs.scrub(),
        }
    }

    /// Repair what [`check`](Self::check) finds (`btrfs check --repair`,
    /// `xfs_repair`), keeping every file it still can: scrub (copies from
    /// mirrors), reference counts and bitmaps rebuilt from the trees, items
    /// of missing inodes and bad entries dropped, name indexes rebuilt,
    /// orphans linked into `lost+found` as `#<inode>`, counters recomputed,
    /// stale checksums dropped and missing ones computed. Needs a writable
    /// mount of format v0.4; changes go through normal commits, so a crash
    /// leaves a consistent filesystem (run it again to finish).
    pub fn repair(&mut self) -> Result<RepairReport> {
        match &mut self.driver {
            Driver::V3(_) => Err(Error::Unsupported("repair needs format v0.4")),
            Driver::V4(fs) => fs.repair(),
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::mkfs;
    use crate::testdisk::{clock, formatted, opts, Ram, MIB};

    fn mounted(mib: usize) -> (Arc<Ram>, EclipseFS) {
        let d = formatted(mib);
        let mut fs = EclipseFS::mount(d.clone(), false).unwrap();
        fs.set_clock(clock);
        (d, fs)
    }

    // -- probe -------------------------------------------------------------

    /// `blkid` runs on every disk the machine has: anything that is not
    /// EclipseFS has to say so, not panic or claim it.
    #[test]
    fn probe_rejects_what_is_not_eclipsefs() {
        assert_eq!(probe(&*Ram::new(100)), Err(Error::BadSuperblock));
        assert_eq!(probe(&*Ram::new(MIB)), Err(Error::BadSuperblock));
        let d = Ram::new(MIB);
        d.write_at(0, b"ECLIPSEF_").unwrap();
        assert_eq!(probe(&*d), Err(Error::BadSuperblock));
    }

    /// A newer major version is someone else's format to read.
    #[test]
    fn probe_refuses_unknown_versions() {
        let d = formatted(8);
        d.write_at(12, &0x0009_0000u32.to_le_bytes()).unwrap();
        assert!(matches!(probe(&*d), Err(Error::Unsupported(_))));
        assert!(matches!(
            EclipseFS::mount(d, false),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn probe_reads_a_fresh_v4_superblock() {
        let d = formatted(8);
        let p = probe(&*d).unwrap();
        assert_eq!(p.version, crate::ECLIPSEFS_VERSION);
        assert_eq!(p.uuid, opts().fsid);
        assert_eq!(p.label, "unit");
        assert_eq!((p.devid, p.num_devices), (1, 1));
        assert_eq!(p.min_device_bytes, 8 * MIB as u64);
    }

    /// What only v0.4 has answers "nothing" on a v0.3 image, so the kernel
    /// can call it without asking which format it mounted.
    #[test]
    fn a_v3_image_answers_the_v4_only_calls_with_nothing() {
        let d = Ram::new(8 * MIB);
        mkfs::format_v3(&*d, &opts()).unwrap();
        let mut fs = EclipseFS::mount(d, false).unwrap();
        let root = fs.root_ino();
        let f = fs.create(root, "f", FileKind::Regular, 0o644, 0).unwrap();
        fs.set_open_check(Some(Arc::new(|_| true)));
        fs.set_commit_interval(Some(5));
        // An unlinked file is freed at once: nothing waits for its close.
        fs.unlink(root, "f").unwrap();
        assert_eq!(fs.stat(f).err(), Some(Error::NotFound));
        assert_eq!(fs.purge_orphans(), Ok(0));
        assert_eq!(fs.lookup_shared(root, "f"), Ok(None));
        assert_eq!(fs.readdir_shared(root).map(|d| d.is_none()), Ok(true));
        assert_eq!(fs.parent_shared(root), Ok(None));
        assert_eq!(fs.write_check_shared(root, 0, 1), Ok(None));
        assert_eq!(fs.data_room_bytes(), 0);
        assert!(!fs.release_closed_keys());
        assert!(fs.encryption_key_users(&[1; 16]).is_empty());
        assert!(fs.removed_key_users().is_empty());
        assert_eq!(fs.profiles(), (Profile::Single, Profile::Single));
        assert_eq!(fs.device_bytes(1), None);
        assert!(fs.devices().is_empty());
    }

    #[test]
    fn probe_reads_a_v3_superblock() {
        let d = Ram::new(8 * MIB);
        mkfs::format_v3(&*d, &opts()).unwrap();
        let p = probe(&*d).unwrap();
        assert_eq!(p.version >> 16, 3);
        assert_eq!(p.label, "unit");
        assert_eq!(p.generation, 1);
    }

    /// The generation `probe` shows is the last commit's: `btrfs device
    /// scan` picks the newest copy of a volume by it.
    #[test]
    fn probe_follows_the_generation() {
        let (d, mut fs) = mounted(8);
        let before = probe(&*d).unwrap().generation;
        let f = fs
            .create(fs.root_ino(), "f", FileKind::Regular, 0o644, 0)
            .unwrap();
        fs.write(f, 0, b"x").unwrap();
        fs.sync().unwrap();
        assert_eq!(probe(&*d).unwrap().generation, fs.generation());
        assert!(fs.generation() > before);
    }

    /// A damaged superblock is `Corrupt`, so the mount tells corruption
    /// apart from an empty disk.
    #[test]
    fn probe_checks_the_superblock_checksum() {
        let d = formatted(8);
        d.poke(40, 0x10);
        assert!(matches!(probe(&*d), Err(Error::Corrupt(_))));
    }

    // -- mount -------------------------------------------------------------

    #[test]
    fn mount_picks_the_driver_from_the_superblock() {
        let (_, fs) = mounted(8);
        assert_eq!(fs.format_version(), 4);
        let d = Ram::new(8 * MIB);
        mkfs::format_v3(&*d, &opts()).unwrap();
        assert_eq!(EclipseFS::mount(d, false).unwrap().format_version(), 3);
    }

    #[test]
    fn mount_rejects_a_blank_disk() {
        assert!(matches!(
            EclipseFS::mount(Ram::new(8 * MIB), false),
            Err(Error::BadSuperblock)
        ));
        assert!(matches!(
            EclipseFS::mount(Ram::new(10), false),
            Err(Error::BadSuperblock)
        ));
    }

    /// One device given to `mount_devices` is a plain mount, so the kernel
    /// can always go through the volume path.
    #[test]
    fn mount_devices_with_one_device_is_a_plain_mount() {
        let d = formatted(8);
        let fs = EclipseFS::mount_devices(vec![d as Arc<dyn BlockDevice>], true).unwrap();
        assert_eq!(fs.format_version(), 4);
    }

    #[test]
    fn mount_devices_rejects_a_stranger_in_the_set() {
        let a = formatted(8);
        let b = Ram::new(8 * MIB);
        let r = EclipseFS::mount_devices(vec![a as Arc<dyn BlockDevice>, b], false);
        assert!(matches!(r, Err(Error::BadSuperblock)));
    }

    #[test]
    fn a_fresh_filesystem_reports_what_mkfs_gave_it() {
        let (_, mut fs) = mounted(16);
        assert_eq!(fs.label(), "unit");
        assert_eq!(fs.uuid(), opts().fsid);
        assert_eq!(fs.sectorsize(), BLOCK_SIZE as usize);
        let st = fs.fsinfo();
        assert_eq!(st.block_size, BLOCK_SIZE);
        assert_eq!(st.total_bytes, 16 * MIB as u64);
        assert!(st.bytes_used > 0 && st.bytes_used < st.total_bytes);
        let root = fs.root_ino();
        assert_eq!(fs.stat(root).unwrap().kind, FileKind::Dir);
        assert!(fs
            .readdir(root)
            .unwrap()
            .iter()
            .all(|e| e.name == "." || e.name == ".."));
        fs.check().unwrap();
    }

    /// A read-only mount changes nothing on the disk, whatever is asked of
    /// it.
    #[test]
    fn a_read_only_mount_refuses_every_change() {
        let d = formatted(8);
        let before = d.peek(0, 8 * MIB);
        let mut fs = EclipseFS::mount(d.clone(), true).unwrap();
        let root = fs.root_ino();
        assert_eq!(
            fs.create(root, "x", FileKind::Regular, 0o644, 0).err(),
            Some(Error::ReadOnly)
        );
        assert_eq!(fs.symlink(root, "l", b"/").err(), Some(Error::ReadOnly));
        assert_eq!(
            fs.set_xattr(root, "user.a", b"1", 0).err(),
            Some(Error::ReadOnly)
        );
        fs.sync().unwrap();
        drop(fs);
        assert!(d.peek(0, 8 * MIB) == before);
    }

    /// Bytes used follow the data: a written file takes space, and deleting
    /// it gives the space back once committed.
    #[test]
    fn bytes_used_follow_the_data() {
        let (_, mut fs) = mounted(32);
        fs.sync().unwrap();
        let empty = fs.fsinfo().bytes_used;
        let f = fs
            .create(fs.root_ino(), "big", FileKind::Regular, 0o644, 0)
            .unwrap();
        fs.write(f, 0, &vec![0x5A; 4 * MIB]).unwrap();
        fs.sync().unwrap();
        let full = fs.fsinfo().bytes_used;
        assert!(full >= empty + 4 * MIB as u64, "{} -> {}", empty, full);
        fs.unlink(fs.root_ino(), "big").unwrap();
        fs.sync().unwrap();
        assert!(fs.fsinfo().bytes_used < empty + MIB as u64);
    }

    /// The shared read path answers either nothing (ask again exclusively)
    /// or exactly what the exclusive one does.
    #[test]
    fn shared_reads_agree_with_exclusive_ones() {
        let (_, mut fs) = mounted(16);
        let f = fs
            .create(fs.root_ino(), "f", FileKind::Regular, 0o644, 0)
            .unwrap();
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        fs.write(f, 0, &data).unwrap();
        fs.sync().unwrap();
        for (off, len) in [
            (0u64, 4096usize),
            (4095, 3),
            (100_000, 50_000),
            (299_990, 100),
        ] {
            let mut a = vec![0u8; len];
            let mut b = vec![0u8; len];
            let n = fs.read(f, off, &mut a).unwrap();
            if let Some(m) = fs.read_shared(f, off, &mut b).unwrap() {
                assert_eq!(n, m);
                assert_eq!(a[..n], b[..m]);
            }
        }
        if let Some(st) = fs.stat_shared(f).unwrap() {
            assert_eq!(st.size, data.len() as u64);
        }
    }

    #[test]
    fn scrub_of_a_clean_filesystem_is_clean() {
        let (_, mut fs) = mounted(16);
        let f = fs
            .create(fs.root_ino(), "f", FileKind::Regular, 0o644, 0)
            .unwrap();
        fs.write(f, 0, &vec![1u8; 200_000]).unwrap();
        let r = fs.scrub().unwrap();
        assert!(r.is_clean());
        assert!(r.tree_nodes > 0 && r.data_blocks >= 49);
        let r = fs.repair().unwrap();
        assert!(r.is_clean() && !r.changed(), "{:?}", r);
    }

    #[test]
    fn scrub_and_repair_need_v4() {
        let d = Ram::new(8 * MIB);
        mkfs::format_v3(&*d, &opts()).unwrap();
        let mut fs = EclipseFS::mount(d, false).unwrap();
        assert!(matches!(fs.scrub(), Err(Error::Unsupported(_))));
    }

    // -- reports -----------------------------------------------------------

    #[test]
    fn a_scrub_report_is_clean_only_without_bad_blocks() {
        let mut r = ScrubReport::default();
        assert!(r.is_clean());
        r.repaired = 3;
        assert!(r.is_clean(), "a repaired copy is not damage");
        r.bad_data_blocks.push(9);
        assert!(!r.is_clean());
        r.bad_data_blocks.clear();
        r.bad_tree_nodes.push(1);
        assert!(!r.is_clean());
    }

    /// Every counter of the repair report has to count as a change: one left
    /// out and `mount -o repair` says "nothing to do" after doing something.
    #[test]
    fn every_repair_counter_is_a_change() {
        assert!(!RepairReport::default().changed());
        let setters: [fn(&mut RepairReport); 10] = [
            |r| r.scrub.repaired = 1,
            |r| r.refcounts_fixed = 1,
            |r| r.bitmap_blocks_fixed = 1,
            |r| r.items_removed = 1,
            |r| r.entries_removed = 1,
            |r| r.entries_fixed = 1,
            |r| r.inodes_fixed = 1,
            |r| r.lost_found = 1,
            |r| r.csums_dropped = 1,
            |r| r.csums_added = 1,
        ];
        for (i, set) in setters.iter().enumerate() {
            let mut r = RepairReport::default();
            set(&mut r);
            assert!(r.changed(), "counter {} is not a change", i);
        }
    }

    #[test]
    fn a_repair_is_clean_only_with_nothing_left() {
        let mut r = RepairReport::default();
        assert!(r.is_clean());
        r.unrepaired = 1;
        assert!(!r.is_clean());
        r.unrepaired = 0;
        r.still_damaged = Some("refcount");
        assert!(!r.is_clean());
        r.still_damaged = None;
        r.scrub.bad_tree_nodes.push(4);
        assert!(!r.is_clean());
    }

    /// The v0.4-only calls answer on a v0.3 mount too, with what "nothing of
    /// that here" means for each, rather than failing the caller.
    #[test]
    fn v4_only_calls_degrade_gracefully_on_v3() {
        let d = Ram::new(16 * MIB);
        mkfs::format_v3(&*d, &opts()).unwrap();
        let mut fs = EclipseFS::mount(d, false).unwrap();
        fs.set_clock(clock);
        let root = fs.root_ino();
        let f = fs.create(root, "f", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(f, 0, b"v3").unwrap();
        let g = fs.generation();
        fs.fsync(f).unwrap();
        assert!(fs.generation() >= g);
        fs.set_commit_interval(Some(5));
        assert_eq!(fs.commit_if_due(), Ok(false));
        assert_eq!(fs.atomic_write_supported(f), Ok(false));
        assert_eq!(fs.fsync_log_records(), 0);
        let mut buf = [0u8; 2];
        assert_eq!(fs.read_shared(f, 0, &mut buf), Ok(None));
        assert!(fs.stat_shared(f).unwrap().is_none());
        assert_eq!(fs.encryption_policy(f), Ok(None));
        assert_eq!(fs.device_tier(1), Tier::Any);
        assert_eq!(fs.profiles(), (Profile::Single, Profile::Single));
        assert!(fs.devices().is_empty());
        assert!(fs.chunks().is_empty());
        assert_eq!(fs.nodesize(), BLOCK_SIZE as usize);
    }

    #[test]
    fn the_commit_interval_reaches_the_v4_driver() {
        let (_, mut fs) = mounted(8);
        fs.set_commit_interval(Some(30));
        let f = fs
            .create(fs.root_ino(), "f", FileKind::Regular, 0o644, 0)
            .unwrap();
        fs.write(f, 0, b"x").unwrap();
        // The clock does not move: not due yet.
        assert_eq!(fs.commit_if_due(), Ok(false));
        fs.set_commit_interval(None);
        assert_eq!(fs.fsync_log_records(), 0);
    }

    /// A device added without a tier stays untiered.
    #[test]
    fn adding_an_untiered_device() {
        let (_, mut fs) = mounted(64);
        let id = fs.add_device_tier(Ram::new(64 * MIB), Tier::Any).unwrap();
        assert_eq!(fs.device_tier(id), Tier::Any);
    }
}
