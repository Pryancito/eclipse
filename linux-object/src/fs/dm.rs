//! Device-mapper: `/dev/mapper/control`, and the mapped devices it makes
//! (`/dev/dm-N`, named `/dev/mapper/<name>`), as Linux's `drivers/md/dm*.c`
//! has them for `dmsetup` and `libdevmapper`.
//!
//! A mapped device is a [`DmDevice`]: a [`BlockScheme`] whose sectors are
//! cut, by its live [`Table`], into stretches that each go to a target
//! (`dm::target`): the same sectors of another disk (`linear`), nothing
//! (`error`, `zero`), a disk that fails on a schedule (`flakey`), a disk
//! whose writes are logged on a second one (`log-writes`). Its nodes are
//! ordinary [`BlockDev`]s, so `mkfs`, `mount` and `read(2)` take it with no
//! code of their own; what is the mapper's is the control node's ioctls
//! ([`control_ioctl`]), the `DM_*` of `linux/dm-ioctl.h`, interface 4.48.
//!
//! # Why in the kernel
//!
//! It is the kernel's own disks stacked on the kernel's own disks: the
//! targets xfstests uses sit on a loop device, which is in the kernel
//! (`fs::loopdev`), or on a served disk, which the kernel already reaches
//! in one hop. A server for the mapper would put two more process hops
//! (kernel to mapper, mapper back to the kernel's disk) on every sector of
//! every mapped device, for a few hundred lines that drive no hardware and
//! are the same on every architecture. A disk that is not mapped does not
//! go through any of this, so it costs the other disks nothing.
//!
//! # What differs from Linux
//!
//! A suspended device is not a queue: Linux holds new I/O until the resume
//! and then sends it through the new table; here a request made while the
//! device is suspended goes through the table that is live, and the new one
//! takes over at the resume. `dmsetup suspend` without `--nolockfs` syncs
//! the filesystems first (the syscall layer does it), as Linux's freeze
//! does, but nothing is frozen after it. The open count is the holders
//! ([`DmUser`], a mount or a table on top), not the open file descriptors,
//! as for loop devices.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::convert::TryInto;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use lazy_static::lazy_static;
use rcore_fs::vfs::{FileType, FsError, INode, Metadata, PollStatus, Result, Timespec};
use rcore_fs_devfs::{DevFS, DevINode};
use spin::{Mutex, RwLock};
use zcore_drivers::scheme::{BlockScheme, IoSnapshot, IoStats, Scheme};
use zcore_drivers::{DeviceError, DeviceResult};

use super::devfs::BlockDev;
use crate::error::{LxError, LxResult};

#[path = "dm/snap.rs"]
pub mod snap;
#[path = "dm/target.rs"]
pub mod target;
#[path = "dm/thin.rs"]
pub mod thin;
#[path = "dm/thin_meta.rs"]
pub mod thin_meta;
use target::{Opener, Target, SECTOR};

/// The block major of the mapped devices. Linux takes a dynamic one, which
/// on a machine with no other dynamic majors in use is 253 or 252; 254 is
/// the virtio disks' here (`blockdev::block_major`).
pub const DM_MAJOR: usize = 253;
/// `MISC_MAJOR`, the char major of `/dev/mapper/control`.
const MISC_MAJOR: usize = 10;
/// `MAPPER_CTRL_MINOR`.
pub const DM_CTRL_MINOR: usize = 236;
/// How many mapped devices there can be: the minors a device number of
/// this kernel holds (`make_rdev` keeps eight bits of minor).
pub const MAX_DEVICES: usize = 256;

/// `DM_VERSION_MAJOR` and the rest: what `dmsetup version` prints as the
/// driver's.
pub const VERSION: [u32; 3] = [4, 48, 0];
/// `DM_IOCTL`, the ioctls' type byte.
const DM_IOCTL: u32 = 0xfd;

pub const DM_VERSION_CMD: u32 = 0;
pub const DM_REMOVE_ALL_CMD: u32 = 1;
pub const DM_LIST_DEVICES_CMD: u32 = 2;
pub const DM_DEV_CREATE_CMD: u32 = 3;
pub const DM_DEV_REMOVE_CMD: u32 = 4;
pub const DM_DEV_RENAME_CMD: u32 = 5;
pub const DM_DEV_SUSPEND_CMD: u32 = 6;
pub const DM_DEV_STATUS_CMD: u32 = 7;
pub const DM_DEV_WAIT_CMD: u32 = 8;
pub const DM_TABLE_LOAD_CMD: u32 = 9;
pub const DM_TABLE_CLEAR_CMD: u32 = 10;
pub const DM_TABLE_DEPS_CMD: u32 = 11;
pub const DM_TABLE_STATUS_CMD: u32 = 12;
pub const DM_LIST_VERSIONS_CMD: u32 = 13;
pub const DM_TARGET_MSG_CMD: u32 = 14;
pub const DM_DEV_SET_GEOMETRY_CMD: u32 = 15;
pub const DM_DEV_ARM_POLL_CMD: u32 = 16;
pub const DM_GET_TARGET_VERSION_CMD: u32 = 17;

pub const DM_READONLY_FLAG: u32 = 1 << 0;
pub const DM_SUSPEND_FLAG: u32 = 1 << 1;
pub const DM_PERSISTENT_DEV_FLAG: u32 = 1 << 3;
pub const DM_STATUS_TABLE_FLAG: u32 = 1 << 4;
pub const DM_ACTIVE_PRESENT_FLAG: u32 = 1 << 5;
pub const DM_INACTIVE_PRESENT_FLAG: u32 = 1 << 6;
pub const DM_BUFFER_FULL_FLAG: u32 = 1 << 8;
pub const DM_SKIP_LOCKFS_FLAG: u32 = 1 << 10;
pub const DM_NOFLUSH_FLAG: u32 = 1 << 11;
pub const DM_QUERY_INACTIVE_TABLE_FLAG: u32 = 1 << 12;
pub const DM_UEVENT_GENERATED_FLAG: u32 = 1 << 13;
pub const DM_UUID_FLAG: u32 = 1 << 14;
pub const DM_SECURE_DATA_FLAG: u32 = 1 << 15;
pub const DM_DATA_OUT_FLAG: u32 = 1 << 16;
pub const DM_DEFERRED_REMOVE: u32 = 1 << 17;

pub const DM_NAME_LIST_FLAG_HAS_UUID: u32 = 1;
pub const DM_NAME_LIST_FLAG_DOESNT_HAVE_UUID: u32 = 2;

/// `DM_NAME_LEN`, `DM_UUID_LEN`, `DM_MAX_TYPE_NAME`.
pub const DM_NAME_LEN: usize = 128;
pub const DM_UUID_LEN: usize = 129;
const DM_MAX_TYPE_NAME: usize = 16;
/// `sizeof(struct dm_ioctl)`, and `offsetof(struct dm_ioctl, data)`, the
/// least a caller passes.
pub const DM_IOCTL_SIZE: usize = 312;
pub const DM_IOCTL_MIN: usize = 305;
/// `sizeof(struct dm_target_spec)`.
pub const SPEC_SIZE: usize = 40;
/// The most a caller may pass: Linux takes up to 1 GiB, which no table
/// needs and the kernel heap should not be asked for.
const MAX_PARAMS: usize = 4 << 20;

/// The `dev` of the ioctls (`huge_encode_dev`), from this kernel's device
/// number.
pub fn encode_dev(rdev: usize) -> u64 {
    let (major, minor) = (rdev_major(rdev) as u64, rdev_minor(rdev) as u64);
    (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12)
}

/// And back.
pub fn decode_dev(dev: u64) -> (usize, usize) {
    let major = ((dev & 0xfff00) >> 8) as usize;
    let minor = ((dev & 0xff) | ((dev >> 12) & 0xfff00)) as usize;
    (major, minor)
}

pub(crate) fn rdev_major(rdev: usize) -> usize {
    (rdev >> 8) & 0xfff
}
pub(crate) fn rdev_minor(rdev: usize) -> usize {
    rdev & 0xff
}

/// One target's place in a table: sectors `start..start + len` of the
/// device.
pub struct Slot {
    pub start: u64,
    pub len: u64,
    pub target: Box<dyn Target>,
}

/// A table: the targets, in order, end to end from sector 0.
pub struct Table {
    pub slots: Vec<Slot>,
    /// Made with `DM_READONLY_FLAG`: the device is read-only while it is
    /// live.
    pub read_only: bool,
}

impl Table {
    /// The device's size in sectors with this table live.
    pub fn sectors(&self) -> u64 {
        self.slots.last().map_or(0, |s| s.start + s.len)
    }

    /// The slot that has `sector`.
    fn find(&self, sector: u64) -> Option<&Slot> {
        let i = self.slots.partition_point(|s| s.start + s.len <= sector);
        self.slots.get(i).filter(|s| s.start <= sector)
    }

    /// The disks the targets sit on, each once.
    pub fn devices(&self) -> Vec<usize> {
        let mut d: Vec<usize> = Vec::new();
        for s in &self.slots {
            for r in s.target.devices() {
                if !d.contains(&r) {
                    d.push(r);
                }
            }
        }
        d
    }

    fn logical_block_size(&self) -> usize {
        self.slots
            .iter()
            .map(|s| s.target.logical_block_size())
            .max()
            .unwrap_or(SECTOR)
    }

    /// A request over sectors `sector..`, cut where the targets end, each
    /// piece to its target with its sector counted from the target's start.
    fn each<F>(&self, sector: u64, len: usize, mut f: F) -> DeviceResult
    where
        F: FnMut(&Slot, u64, core::ops::Range<usize>) -> DeviceResult,
    {
        if !len.is_multiple_of(SECTOR) {
            return Err(DeviceError::InvalidParam);
        }
        let mut done = 0usize;
        while done < len {
            let at = sector + (done / SECTOR) as u64;
            let slot = self.find(at).ok_or(DeviceError::InvalidParam)?;
            let room = ((slot.start + slot.len - at) as usize) * SECTOR;
            let n = room.min(len - done);
            f(slot, at - slot.start, done..done + n)?;
            done += n;
        }
        Ok(())
    }
}

/// The name and uuid a device is known by.
#[derive(Clone)]
struct Ident {
    name: String,
    uuid: Option<String>,
}

/// One mapped device: the disk behind `/dev/dm-N`.
pub struct DmDevice {
    minor: usize,
    node: String,
    ident: Mutex<Ident>,
    live: RwLock<Option<Arc<Table>>>,
    inactive: Mutex<Option<Arc<Table>>>,
    suspended: AtomicBool,
    event_nr: AtomicU32,
    /// Live [`DmUser`]s: the mounts and tables holding the device.
    users: AtomicUsize,
    /// `dmsetup remove --deferred` of a held device: it goes when the last
    /// holder does.
    deferred_remove: AtomicBool,
    stats: IoStats,
}

impl DmDevice {
    fn new(minor: usize, ident: Ident) -> Self {
        Self {
            minor,
            node: format!("dm-{minor}"),
            ident: Mutex::new(ident),
            live: RwLock::new(None),
            inactive: Mutex::new(None),
            suspended: AtomicBool::new(false),
            event_nr: AtomicU32::new(0),
            users: AtomicUsize::new(0),
            deferred_remove: AtomicBool::new(false),
            stats: IoStats::new(),
        }
    }

    pub fn minor(&self) -> usize {
        self.minor
    }
    /// `dm-N`, its name in `/dev` and `/sys/block`.
    pub fn node_name(&self) -> &str {
        &self.node
    }
    pub fn name(&self) -> String {
        self.ident.lock().name.clone()
    }
    pub fn uuid(&self) -> Option<String> {
        self.ident.lock().uuid.clone()
    }
    pub fn suspended(&self) -> bool {
        self.suspended.load(Ordering::Acquire)
    }
    pub fn users(&self) -> usize {
        self.users.load(Ordering::Acquire)
    }
    pub fn rdev(&self) -> usize {
        rcore_fs::vfs::make_rdev(DM_MAJOR, self.minor)
    }
    /// The disks its live table maps onto, by number.
    pub fn lower_rdevs(&self) -> Vec<usize> {
        let Some(t) = self.live_table() else {
            return Vec::new();
        };
        t.slots
            .iter()
            .flat_map(|s| s.target.areas(s.len))
            .map(|(u, _, _)| u.rdev)
            .collect()
    }
    /// The live table, if there is one.
    pub fn live_table(&self) -> Option<Arc<Table>> {
        self.live.read().clone()
    }
    /// Whether writes are refused: a read-only table is live.
    pub fn read_only(&self) -> bool {
        self.live.read().as_ref().is_some_and(|t| t.read_only)
    }

    fn table_or_eio(&self) -> DeviceResult<Arc<Table>> {
        self.live.read().clone().ok_or(DeviceError::IoError)
    }

    fn do_read(&self, block_id: usize, buf: &mut [u8]) -> DeviceResult {
        let table = self.table_or_eio()?;
        let len = buf.len();
        table.each(block_id as u64, len, |slot, s, r| {
            slot.target.read(s, &mut buf[r])
        })
    }

    fn do_write(&self, block_id: usize, buf: &[u8]) -> DeviceResult {
        let table = self.table_or_eio()?;
        if table.read_only {
            return Err(DeviceError::NotSupported);
        }
        table.each(block_id as u64, buf.len(), |slot, s, r| {
            slot.target.write(s, &buf[r])
        })
    }

    fn do_flush(&self) -> DeviceResult {
        match self.live_table() {
            Some(t) => {
                for s in &t.slots {
                    s.target.flush()?;
                }
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// The last [`DmUser`] went: a deferred remove happens now.
    fn last_user_gone(&self) {
        if self.deferred_remove.load(Ordering::Acquire) && self.users() == 0 {
            let _ = remove_device(self.minor, false);
        }
    }
}

impl Scheme for DmDevice {
    fn name(&self) -> &str {
        &self.node
    }
}

impl BlockScheme for DmDevice {
    fn read_block(&self, block_id: usize, buf: &mut [u8]) -> DeviceResult {
        let r = self.do_read(block_id, buf);
        self.stats.note_read(&r, buf.len());
        r
    }
    fn write_block(&self, block_id: usize, buf: &[u8]) -> DeviceResult {
        let r = self.do_write(block_id, buf);
        self.stats.note_write(&r, buf.len());
        r
    }
    fn flush(&self) -> DeviceResult {
        self.do_flush()
    }
    fn block_count(&self) -> usize {
        self.live
            .read()
            .as_ref()
            .map_or(0, |t| t.sectors() as usize)
    }
    fn logical_block_size(&self) -> usize {
        self.live
            .read()
            .as_ref()
            .map_or(SECTOR, |t| t.logical_block_size())
    }
    fn io_stats(&self) -> Option<IoSnapshot> {
        Some(self.stats.snapshot())
    }
}

/// A holder of a mapped device: what a mount, or a table stacked on it,
/// gets from its node. While one is alive the device cannot be removed.
pub struct DmUser(Arc<DmDevice>);

impl DmUser {
    pub fn new(dev: Arc<DmDevice>) -> Self {
        dev.users.fetch_add(1, Ordering::AcqRel);
        Self(dev)
    }
}

impl Drop for DmUser {
    fn drop(&mut self) {
        if self.0.users.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.last_user_gone();
        }
    }
}

impl Scheme for DmUser {
    fn name(&self) -> &str {
        self.0.name_ref()
    }
}

impl DmDevice {
    fn name_ref(&self) -> &str {
        &self.node
    }
}

impl BlockScheme for DmUser {
    fn read_block(&self, block_id: usize, buf: &mut [u8]) -> DeviceResult {
        self.0.read_block(block_id, buf)
    }
    fn write_block(&self, block_id: usize, buf: &[u8]) -> DeviceResult {
        self.0.write_block(block_id, buf)
    }
    fn flush(&self) -> DeviceResult {
        self.0.flush()
    }
    fn block_count(&self) -> usize {
        self.0.block_count()
    }
    fn logical_block_size(&self) -> usize {
        self.0.logical_block_size()
    }
    fn io_stats(&self) -> Option<IoSnapshot> {
        self.0.io_stats()
    }
}

lazy_static! {
    /// Every mapped device, by minor.
    static ref DEVICES: Mutex<Vec<Arc<DmDevice>>> = Mutex::new(Vec::new());
    /// `/dev/mapper`, once made.
    static ref MAPPER_DIR: Mutex<Option<Arc<DevINode>>> = Mutex::new(None);
}

/// Every mapped device, by minor.
pub fn devices() -> Vec<Arc<DmDevice>> {
    DEVICES.lock().clone()
}

/// Whether a table of a mapped device, live or loaded, sits on the disk
/// `rdev`: Linux opens a table's disks exclusively (`bd_prepare_to_claim`),
/// so such a disk cannot be mounted (`EBUSY`, generic/741).
pub fn claimed(rdev: usize) -> bool {
    let on = |t: &Option<Arc<Table>>| t.as_ref().is_some_and(|t| t.devices().contains(&rdev));
    devices()
        .iter()
        .any(|d| on(&d.live.read()) || on(&d.inactive.lock()))
}

/// The device `dm-N` names.
pub fn by_node_name(name: &str) -> Option<Arc<DmDevice>> {
    let minor: usize = name.strip_prefix("dm-")?.parse().ok()?;
    if format!("dm-{minor}") != name {
        return None;
    }
    by_minor(minor)
}

pub fn by_minor(minor: usize) -> Option<Arc<DmDevice>> {
    DEVICES.lock().iter().find(|d| d.minor == minor).cloned()
}

fn by_name(name: &str) -> Option<Arc<DmDevice>> {
    DEVICES
        .lock()
        .iter()
        .find(|d| d.ident.lock().name == name)
        .cloned()
}

fn by_uuid(uuid: &str) -> Option<Arc<DmDevice>> {
    DEVICES
        .lock()
        .iter()
        .find(|d| d.ident.lock().uuid.as_deref() == Some(uuid))
        .cloned()
}

/// `/dev/dm-N` and `/dev/mapper/<name>`, where there is a `/dev` (not in a
/// test binary that has none: the device is still in the list).
fn add_nodes(dev: &Arc<DmDevice>) {
    if let Some(root) = super::DEVFS_ROOT.lock().clone() {
        let _ = root.add(dev.node_name(), Arc::new(BlockDev::new_dm(dev.clone())));
    }
    add_mapper_node(dev, &dev.name());
}

fn add_mapper_node(dev: &Arc<DmDevice>, name: &str) {
    if let Some(dir) = MAPPER_DIR.lock().clone() {
        let _ = dir.add(name, Arc::new(BlockDev::new_dm(dev.clone())));
    }
}

fn remove_mapper_node(name: &str) {
    if let Some(dir) = MAPPER_DIR.lock().clone() {
        let _ = dir.remove(name);
    }
}

fn remove_nodes(dev: &DmDevice) {
    if let Some(root) = super::DEVFS_ROOT.lock().clone() {
        let _ = root.remove(dev.node_name());
    }
    remove_mapper_node(&dev.name());
}

/// `/dev/mapper` and its `control`, as a kernel with device-mapper built in
/// has them.
pub fn init_nodes(root: &DevINode) {
    let dir = match root.add_dir("mapper") {
        Ok(dir) => dir,
        // A test binary's second `/dev`: the first one's is kept.
        Err(_) => return,
    };
    if let Err(e) = dir.add("control", Arc::new(DmControl::new())) {
        warn!("[dm] /dev/mapper/control: {:?}", e);
    }
    *MAPPER_DIR.lock() = Some(dir);
}

/// `check_name`: a name is a single `/dev/mapper` entry.
fn check_name(name: &str) -> LxResult {
    if name.is_empty() || name.contains('/') || name == "control" || name == "." || name == ".." {
        return Err(LxError::EINVAL);
    }
    Ok(())
}

/// `DM_DEV_CREATE`: a device with no table, as `minor` if one is asked.
pub fn create(name: &str, uuid: Option<&str>, minor: Option<usize>) -> LxResult<Arc<DmDevice>> {
    check_name(name)?;
    let dev = {
        let mut list = DEVICES.lock();
        if list.iter().any(|d| {
            let id = d.ident.lock();
            id.name == name || (uuid.is_some() && id.uuid.as_deref() == uuid)
        }) {
            return Err(LxError::EBUSY);
        }
        let minor = match minor {
            Some(m) if m >= MAX_DEVICES => return Err(LxError::EINVAL),
            Some(m) if list.iter().any(|d| d.minor == m) => return Err(LxError::EBUSY),
            Some(m) => m,
            None => (0..MAX_DEVICES)
                .find(|m| !list.iter().any(|d| d.minor == *m))
                .ok_or(LxError::ENXIO)?,
        };
        let dev = Arc::new(DmDevice::new(
            minor,
            Ident {
                name: String::from(name),
                uuid: uuid.map(String::from),
            },
        ));
        let at = list.partition_point(|d| d.minor < minor);
        list.insert(at, dev.clone());
        dev
    };
    add_nodes(&dev);
    Ok(dev)
}

/// `DM_DEV_REMOVE` of device `minor`: `EBUSY` while it is held, unless
/// `deferred`, which marks it to go with its last holder.
pub fn remove_device(minor: usize, deferred: bool) -> LxResult<bool> {
    let mut list = DEVICES.lock();
    let pos = list
        .iter()
        .position(|d| d.minor == minor)
        .ok_or(LxError::ENXIO)?;
    if list[pos].users() > 0 {
        if deferred {
            list[pos].deferred_remove.store(true, Ordering::Release);
            return Ok(false);
        }
        return Err(LxError::EBUSY);
    }
    let dev = list.remove(pos);
    drop(list);
    remove_nodes(&dev);
    // The tables go now, and with them their hold on the disks below.
    let live = dev.live.write().take();
    let inactive = dev.inactive.lock().take();
    drop((live, inactive));
    Ok(true)
}

/// What the syscall layer does for the mapper: find the disks a table
/// names, and sync the filesystems before a suspend that asks for it.
pub trait DmHost {
    /// The block device node `path` names, in the caller's root.
    fn lookup(&self, path: &str) -> LxResult<Arc<dyn INode>>;
    /// `sync(2)`.
    fn sync(&self);
}

/// The disk of a node, held.
fn under_of(inode: &Arc<dyn INode>) -> LxResult<target::Under> {
    let md = inode.metadata().map_err(|_| LxError::ENXIO)?;
    if md.type_ != FileType::BlockDevice {
        return Err(LxError::ENOTBLK);
    }
    let dev = inode
        .as_any_ref()
        .downcast_ref::<BlockDev>()
        .ok_or(LxError::ENXIO)?;
    Ok(target::Under {
        rdev: md.rdev,
        block: dev.block_scheme(),
    })
}

/// A table line's disk: `MAJ:MIN`, or a path.
struct HostOpener<'a> {
    host: &'a dyn DmHost,
    /// The device the table is for, which it cannot sit on.
    this: usize,
}

impl Opener for HostOpener<'_> {
    fn open(&self, spec: &str) -> LxResult<target::Under> {
        let inode = match parse_major_minor(spec) {
            Some((major, minor)) => {
                if major > 0xfff || minor > 0xff {
                    return Err(LxError::ENXIO);
                }
                super::device_of_number(rcore_fs::vfs::make_rdev(major, minor))
                    .ok_or(LxError::ENXIO)?
            }
            None => self.host.lookup(spec)?,
        };
        let under = under_of(&inode)?;
        if under.rdev == self.this {
            return Err(LxError::EINVAL);
        }
        Ok(under)
    }
}

fn parse_major_minor(s: &str) -> Option<(usize, usize)> {
    let (a, b) = s.split_once(':')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// The `struct dm_ioctl` of a call, with the rest of what the caller
/// passed after it.
pub struct Params {
    pub buf: Vec<u8>,
}

fn rd32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn wr32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn rd64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}
fn wr64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// A NUL-terminated string in `b`, or the whole of it.
fn cstr(b: &[u8]) -> &str {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    core::str::from_utf8(&b[..end]).unwrap_or("")
}

fn put_cstr(b: &mut [u8], s: &str) {
    b.fill(0);
    let n = s.len().min(b.len() - 1);
    b[..n].copy_from_slice(&s.as_bytes()[..n]);
}

const O_DATA_SIZE: usize = 12;
const O_DATA_START: usize = 16;
const O_TARGET_COUNT: usize = 20;
const O_OPEN_COUNT: usize = 24;
const O_FLAGS: usize = 28;
const O_EVENT_NR: usize = 32;
const O_DEV: usize = 40;
const O_NAME: usize = 48;
const O_UUID: usize = O_NAME + DM_NAME_LEN;

fn align8(v: usize) -> usize {
    (v + 7) & !7
}

impl Params {
    pub fn data_size(&self) -> usize {
        rd32(&self.buf, O_DATA_SIZE) as usize
    }
    fn set_data_size(&mut self, v: usize) {
        wr32(&mut self.buf, O_DATA_SIZE, v as u32)
    }
    fn data_start(&self) -> usize {
        rd32(&self.buf, O_DATA_START) as usize
    }
    fn flags(&self) -> u32 {
        rd32(&self.buf, O_FLAGS)
    }
    fn set_flags(&mut self, f: u32) {
        wr32(&mut self.buf, O_FLAGS, f)
    }
    fn or_flags(&mut self, f: u32) {
        let v = self.flags() | f;
        self.set_flags(v)
    }
    fn clear_flags(&mut self, f: u32) {
        let v = self.flags() & !f;
        self.set_flags(v)
    }
    fn name(&self) -> String {
        String::from(cstr(&self.buf[O_NAME..O_NAME + DM_NAME_LEN]))
    }
    fn uuid(&self) -> String {
        String::from(cstr(&self.buf[O_UUID..O_UUID + DM_UUID_LEN]))
    }
    fn dev(&self) -> u64 {
        rd64(&self.buf, O_DEV)
    }
    fn target_count(&self) -> u32 {
        rd32(&self.buf, O_TARGET_COUNT)
    }
    /// `get_result_buffer`: where output data goes, and how much room there
    /// is.
    fn result_area(&mut self) -> (usize, usize) {
        let start = align8(DM_IOCTL_SIZE);
        wr32(&mut self.buf, O_DATA_START, start as u32);
        (start, self.buf.len().saturating_sub(start))
    }

    /// `__find_device_hash_cell`: by uuid, else name, else number, and
    /// write both name and uuid back.
    fn find(&mut self) -> LxResult<Arc<DmDevice>> {
        let (name, uuid, dev) = (self.name(), self.uuid(), self.dev());
        let found = if !uuid.is_empty() {
            if !name.is_empty() || dev != 0 {
                return Err(LxError::ENXIO);
            }
            by_uuid(&uuid)
        } else if !name.is_empty() {
            if dev != 0 {
                return Err(LxError::ENXIO);
            }
            by_name(&name)
        } else if dev != 0 {
            let (major, minor) = decode_dev(dev);
            if major == DM_MAJOR {
                by_minor(minor)
            } else {
                None
            }
        } else {
            None
        };
        let d = found.ok_or(LxError::ENXIO)?;
        let id = d.ident.lock().clone();
        put_cstr(&mut self.buf[O_NAME..O_NAME + DM_NAME_LEN], &id.name);
        put_cstr(
            &mut self.buf[O_UUID..O_UUID + DM_UUID_LEN],
            id.uuid.as_deref().unwrap_or(""),
        );
        if d.inactive.lock().is_some() {
            self.or_flags(DM_INACTIVE_PRESENT_FLAG);
        } else {
            self.clear_flags(DM_INACTIVE_PRESENT_FLAG);
        }
        Ok(d)
    }

    /// `__dev_status`.
    fn status_of(&mut self, d: &DmDevice) {
        self.clear_flags(DM_SUSPEND_FLAG | DM_READONLY_FLAG | DM_ACTIVE_PRESENT_FLAG);
        if d.suspended() {
            self.or_flags(DM_SUSPEND_FLAG);
        }
        if d.deferred_remove.load(Ordering::Acquire) {
            self.or_flags(DM_DEFERRED_REMOVE);
        }
        wr64(&mut self.buf, O_DEV, encode_dev(d.rdev()));
        wr32(&mut self.buf, O_OPEN_COUNT, d.users() as u32);
        wr32(
            &mut self.buf,
            O_EVENT_NR,
            d.event_nr.load(Ordering::Acquire),
        );
        wr32(&mut self.buf, O_TARGET_COUNT, 0);
        let inactive_query = self.flags() & DM_QUERY_INACTIVE_TABLE_FLAG != 0;
        if let Some(t) = d.live_table() {
            if !inactive_query {
                if t.read_only {
                    self.or_flags(DM_READONLY_FLAG);
                }
                wr32(&mut self.buf, O_TARGET_COUNT, t.slots.len() as u32);
            }
            self.or_flags(DM_ACTIVE_PRESENT_FLAG);
        }
        if inactive_query {
            if let Some(t) = d.inactive.lock().clone() {
                if t.read_only {
                    self.or_flags(DM_READONLY_FLAG);
                }
                wr32(&mut self.buf, O_TARGET_COUNT, t.slots.len() as u32);
            }
        }
    }

    /// The table a status or deps call is about.
    fn table_of(&self, d: &DmDevice) -> Option<Arc<Table>> {
        match self.flags() & DM_QUERY_INACTIVE_TABLE_FLAG != 0 {
            true => d.inactive.lock().clone(),
            false => d.live_table(),
        }
    }
}

/// The ioctls that take no data past the `struct dm_ioctl`
/// (`IOCTL_FLAGS_NO_PARAMS`).
fn no_params(cmd: u32) -> bool {
    matches!(
        cmd,
        DM_REMOVE_ALL_CMD
            | DM_DEV_CREATE_CMD
            | DM_DEV_REMOVE_CMD
            | DM_DEV_SUSPEND_CMD
            | DM_DEV_STATUS_CMD
            | DM_TABLE_CLEAR_CMD
            | DM_DEV_ARM_POLL_CMD
    )
}

/// The control node's ioctls on a call already copied in: `Ok` is what to
/// copy back (its first `data_size` bytes). `nr` is the command's number.
pub fn handle(nr: u32, p: &mut Params, host: &dyn DmHost) -> LxResult {
    // `validate_params`.
    p.clear_flags(
        DM_BUFFER_FULL_FLAG | DM_UEVENT_GENERATED_FLAG | DM_SECURE_DATA_FLAG | DM_DATA_OUT_FLAG,
    );
    if !matches!(
        nr,
        DM_REMOVE_ALL_CMD | DM_LIST_DEVICES_CMD | DM_LIST_VERSIONS_CMD
    ) {
        if nr == DM_DEV_CREATE_CMD {
            if p.name().is_empty() {
                return Err(LxError::EINVAL);
            }
        } else if !p.name().is_empty() && !p.uuid().is_empty() {
            return Err(LxError::EINVAL);
        }
    }
    let input_size = p.buf.len();
    p.set_data_size(DM_IOCTL_MIN);
    match nr {
        DM_REMOVE_ALL_CMD => {
            let deferred = p.flags() & DM_DEFERRED_REMOVE != 0;
            for d in devices() {
                let _ = remove_device(d.minor, deferred);
            }
            p.set_data_size(0);
            Ok(())
        }
        DM_LIST_DEVICES_CMD => list_devices(p),
        DM_DEV_CREATE_CMD => {
            let minor = match p.flags() & DM_PERSISTENT_DEV_FLAG != 0 {
                true => Some(decode_dev(p.dev()).1),
                false => None,
            };
            let uuid = p.uuid();
            let d = create(
                &p.name(),
                (!uuid.is_empty()).then_some(uuid.as_str()),
                minor,
            )?;
            p.clear_flags(DM_INACTIVE_PRESENT_FLAG);
            p.status_of(&d);
            Ok(())
        }
        DM_DEV_REMOVE_CMD => {
            let d = p.find()?;
            let deferred = p.flags() & DM_DEFERRED_REMOVE != 0;
            let gone = remove_device(d.minor, deferred)?;
            if gone {
                p.clear_flags(DM_DEFERRED_REMOVE);
            }
            Ok(())
        }
        DM_DEV_RENAME_CMD => rename(p, input_size),
        DM_DEV_SUSPEND_CMD => {
            let d = p.find()?;
            if p.flags() & DM_SUSPEND_FLAG != 0 {
                if !d.suspended() {
                    if p.flags() & DM_SKIP_LOCKFS_FLAG == 0 {
                        host.sync();
                    }
                    let _ = d.flush();
                    d.suspended.store(true, Ordering::Release);
                }
            } else {
                resume(&d, p)?;
            }
            p.status_of(&d);
            Ok(())
        }
        DM_DEV_STATUS_CMD => {
            let d = p.find()?;
            p.status_of(&d);
            Ok(())
        }
        DM_DEV_WAIT_CMD | DM_TABLE_STATUS_CMD => {
            // A wait answers at once: no target here makes events.
            let d = p.find()?;
            p.status_of(&d);
            if let Some(t) = p.table_of(&d) {
                retrieve_status(&t, p);
            }
            Ok(())
        }
        DM_TABLE_LOAD_CMD => table_load(p, input_size, host),
        DM_TABLE_CLEAR_CMD => {
            let d = p.find()?;
            let old = d.inactive.lock().take();
            p.clear_flags(DM_INACTIVE_PRESENT_FLAG);
            p.status_of(&d);
            drop(old);
            Ok(())
        }
        DM_TABLE_DEPS_CMD => {
            let d = p.find()?;
            p.status_of(&d);
            if let Some(t) = p.table_of(&d) {
                let devs = t.devices();
                let (start, room) = p.result_area();
                let needed = 8 + 8 * devs.len();
                if room < needed {
                    p.or_flags(DM_BUFFER_FULL_FLAG);
                } else {
                    wr32(&mut p.buf, start, devs.len() as u32);
                    for (i, r) in devs.iter().enumerate() {
                        wr64(&mut p.buf, start + 8 + 8 * i, encode_dev(*r));
                    }
                    p.set_data_size(start + needed);
                }
            }
            Ok(())
        }
        DM_LIST_VERSIONS_CMD => list_versions(p, None),
        DM_GET_TARGET_VERSION_CMD => {
            let name = p.name();
            list_versions(p, Some(&name))
        }
        DM_TARGET_MSG_CMD => target_message(p, input_size),
        DM_DEV_SET_GEOMETRY_CMD => {
            p.find()?;
            let at = p.data_start();
            if at < DM_IOCTL_MIN || at >= input_size {
                return Err(LxError::EINVAL);
            }
            let text = String::from(cstr(&p.buf[at..]));
            let v: Vec<u64> = text
                .split_whitespace()
                .map(|w| w.parse::<u64>())
                .collect::<core::result::Result<_, _>>()
                .map_err(|_| LxError::EINVAL)?;
            if v.len() != 4 || v[0] > 65535 || v[1] > 255 || v[2] > 255 {
                return Err(LxError::EINVAL);
            }
            p.set_data_size(0);
            Ok(())
        }
        DM_DEV_ARM_POLL_CMD => Ok(()),
        _ => Err(LxError::ENOTTY),
    }
}

/// `do_resume`: the inactive table, if any, becomes the live one; the
/// device takes I/O again.
fn resume(d: &Arc<DmDevice>, p: &mut Params) -> LxResult {
    let new = d.inactive.lock().take();
    // `dm_table_resume_targets`: each target of the table going live may
    // refuse first (a pool smaller than its data), and then nothing
    // changes.
    let mut stacked = None;
    let going_live = new.clone().or_else(|| d.live_table());
    if let Some(t) = &going_live {
        if let Err(e) = target::check_table_areas(&t.slots) {
            if let Some(t) = new {
                *d.inactive.lock() = Some(t);
            }
            return Err(e);
        }
        // Held until the table is live (or refused): see `stacking::guard`.
        stacked = Some(super::stacking::guard());
        // A disk under the table that is stacked on this device (dm-1 on
        // dm-0, and dm-0 now going live on dm-1): every request would go
        // round the ring, one call deeper each time, until the kernel
        // stack ran out.
        let ring = t.slots.iter().any(|s| {
            s.target.areas(s.len).iter().any(|(u, _, _)| {
                super::stacking::reaches(u.rdev, d.rdev(), super::stacking::lower_of)
            })
        });
        if ring {
            if let Some(t) = new {
                *d.inactive.lock() = Some(t);
            }
            return Err(LxError::EINVAL);
        }
        for s in &t.slots {
            if let Err(e) = s.target.preresume(d.rdev()) {
                if let Some(t) = new {
                    *d.inactive.lock() = Some(t);
                }
                return Err(e);
            }
        }
    }
    p.clear_flags(DM_INACTIVE_PRESENT_FLAG);
    let old = match new {
        Some(t) => {
            let _ = d.flush();
            d.live.write().replace(t)
        }
        None => None,
    };
    drop(stacked);
    d.suspended.store(false, Ordering::Release);
    // The old table goes after the swap, outside the lock: its targets'
    // ends (a log's last mark) write to their disks.
    drop(old);
    Ok(())
}

fn rename(p: &mut Params, input_size: usize) -> LxResult {
    let change_uuid = p.flags() & DM_UUID_FLAG != 0;
    let at = p.data_start();
    if at < DM_IOCTL_MIN || at >= input_size || !p.buf[at..].contains(&0) {
        return Err(LxError::EINVAL);
    }
    let new = String::from(cstr(&p.buf[at..]));
    let max = if change_uuid {
        DM_UUID_LEN
    } else {
        DM_NAME_LEN
    } - 1;
    if new.is_empty() || new.len() > max {
        return Err(LxError::EINVAL);
    }
    if !change_uuid {
        check_name(&new)?;
    }
    let d = p.find()?;
    {
        let list = DEVICES.lock();
        let taken = list.iter().any(|o| {
            let id = o.ident.lock();
            match change_uuid {
                true => id.uuid.as_deref() == Some(new.as_str()),
                false => id.name == new,
            }
        });
        if taken {
            return Err(LxError::EBUSY);
        }
        let mut id = d.ident.lock();
        if change_uuid {
            // A uuid is set once (`dm_hash_rename`).
            if id.uuid.is_some() {
                return Err(LxError::EINVAL);
            }
            id.uuid = Some(new.clone());
        } else {
            let old = core::mem::replace(&mut id.name, new.clone());
            drop(id);
            drop(list);
            remove_mapper_node(&old);
            add_mapper_node(&d, &new);
        }
    }
    // The new name or uuid, as the call's answer names the device.
    let id = d.ident.lock().clone();
    put_cstr(&mut p.buf[O_NAME..O_NAME + DM_NAME_LEN], &id.name);
    put_cstr(
        &mut p.buf[O_UUID..O_UUID + DM_UUID_LEN],
        id.uuid.as_deref().unwrap_or(""),
    );
    p.status_of(&d);
    Ok(())
}

/// The targets of a `DM_TABLE_LOAD`, read as `populate_table` does: the
/// first spec at `data_start`, each next one `next` bytes after the one
/// before it.
pub fn parse_specs(
    buf: &[u8],
    data_start: usize,
    count: u32,
) -> LxResult<Vec<(u64, u64, String, String)>> {
    if count == 0 {
        return Err(LxError::EINVAL);
    }
    let end = buf.len();
    let mut out = Vec::new();
    let mut at = 0usize;
    let mut next = data_start;
    let mut min = DM_IOCTL_SIZE;
    for i in 0..count {
        if next < min && !(i == 0 && next >= DM_IOCTL_MIN) {
            return Err(LxError::EINVAL);
        }
        if !next.is_multiple_of(8) {
            return Err(LxError::EINVAL);
        }
        let spec = at.checked_add(next).ok_or(LxError::EINVAL)?;
        if spec + SPEC_SIZE >= end {
            return Err(LxError::EINVAL);
        }
        let params = &buf[spec + SPEC_SIZE..];
        let nul = params.iter().position(|&c| c == 0).ok_or(LxError::EINVAL)?;
        let start = rd64(buf, spec);
        let len = rd64(buf, spec + 8);
        let ty = String::from(cstr(&buf[spec + 24..spec + 24 + DM_MAX_TYPE_NAME]));
        let args = String::from(core::str::from_utf8(&params[..nul]).map_err(|_| LxError::EINVAL)?);
        out.push((start, len, ty, args));
        min = SPEC_SIZE + nul + 1;
        next = rd32(buf, spec + 20) as usize;
        at = spec;
    }
    Ok(out)
}

/// `dm_split_args`: words split at white space, a backslash keeping the
/// next character as it is.
pub fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut escaped = false;
    for c in s.chars() {
        if escaped {
            cur.push(c);
            escaped = false;
            in_word = true;
        } else if c == '\\' {
            escaped = true;
            in_word = true;
        } else if c.is_whitespace() {
            if in_word {
                out.push(core::mem::take(&mut cur));
                in_word = false;
            }
        } else {
            cur.push(c);
            in_word = true;
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}

/// A table from its targets: whole, end to end from 0, each known.
pub fn build_table(
    specs: &[(u64, u64, String, String)],
    read_only: bool,
    open: &dyn Opener,
) -> LxResult<Table> {
    let mut slots: Vec<Slot> = Vec::new();
    let mut expect = 0u64;
    for (start, len, ty, args) in specs {
        if *len == 0 || *start != expect {
            return Err(LxError::EINVAL);
        }
        let words = split_args(args);
        let refs: Vec<&str> = words.iter().map(|w| w.as_str()).collect();
        let target = target::make(ty, &refs, *len, open)?;
        slots.push(Slot {
            start: *start,
            len: *len,
            target,
        });
        expect = start.checked_add(*len).ok_or(LxError::EINVAL)?;
    }
    Ok(Table { slots, read_only })
}

fn table_load(p: &mut Params, input_size: usize, host: &dyn DmHost) -> LxResult {
    let d = p.find()?;
    let specs = parse_specs(&p.buf[..input_size], p.data_start(), p.target_count())?;
    let read_only = p.flags() & DM_READONLY_FLAG != 0;
    let opener = HostOpener {
        host,
        this: d.rdev(),
    };
    let table = build_table(&specs, read_only, &opener)?;
    let old = d.inactive.lock().replace(Arc::new(table));
    drop(old);
    p.or_flags(DM_INACTIVE_PRESENT_FLAG);
    p.status_of(&d);
    Ok(())
}

/// `retrieve_status`: a spec per target, its text after it.
fn retrieve_status(t: &Table, p: &mut Params) {
    let as_table = p.flags() & DM_STATUS_TABLE_FLAG != 0;
    let (start, room) = p.result_area();
    let mut out = 0usize;
    let mut used = 0usize;
    for slot in &t.slots {
        let text = slot.target.status(as_table);
        let need = SPEC_SIZE + text.len() + 1;
        if room.saturating_sub(out) <= need {
            p.or_flags(DM_BUFFER_FULL_FLAG);
            break;
        }
        let at = start + out;
        let b = &mut p.buf[at..at + need];
        b.fill(0);
        wr64(b, 0, slot.start);
        wr64(b, 8, slot.len);
        put_cstr(&mut b[24..24 + DM_MAX_TYPE_NAME], slot.target.type_name());
        b[SPEC_SIZE..SPEC_SIZE + text.len()].copy_from_slice(text.as_bytes());
        out += need;
        used = start + out;
        out = align8(out);
        wr32(&mut p.buf, at + 20, out as u32);
    }
    if used > 0 {
        p.set_data_size(used);
    }
    wr32(&mut p.buf, O_TARGET_COUNT, t.slots.len() as u32);
}

/// Whether `name` and `uuid` start with what a `DM_LIST_DEVICES` filters by.
fn listed(d: &DmDevice, pfx_name: &str, pfx_uuid: &str) -> bool {
    let id = d.ident.lock();
    id.name.starts_with(pfx_name) && id.uuid.as_deref().unwrap_or("").starts_with(pfx_uuid)
}

fn list_devices(p: &mut Params) -> LxResult {
    let (pfx_name, pfx_uuid) = (p.name(), p.uuid());
    let with_uuid = p.flags() & DM_UUID_FLAG != 0;
    let devs: Vec<Arc<DmDevice>> = devices()
        .into_iter()
        .filter(|d| listed(d, &pfx_name, &pfx_uuid))
        .collect();
    let mut recs: Vec<Vec<u8>> = Vec::new();
    for d in &devs {
        let id = d.ident.lock().clone();
        let mut r = vec![0u8; align8(12 + id.name.len() + 1)];
        wr64(&mut r, 0, encode_dev(d.rdev()));
        r[12..12 + id.name.len()].copy_from_slice(id.name.as_bytes());
        let mut tail = vec![0u8; 8];
        wr32(&mut tail, 0, d.event_nr.load(Ordering::Acquire));
        let mut uuid_part = Vec::new();
        if with_uuid {
            match &id.uuid {
                Some(u) => {
                    wr32(&mut tail, 4, DM_NAME_LIST_FLAG_HAS_UUID);
                    uuid_part = vec![0u8; align8(u.len() + 1)];
                    uuid_part[..u.len()].copy_from_slice(u.as_bytes());
                }
                None => wr32(&mut tail, 4, DM_NAME_LIST_FLAG_DOESNT_HAVE_UUID),
            }
        }
        r.extend_from_slice(&tail);
        r.extend_from_slice(&uuid_part);
        recs.push(r);
    }
    let needed: usize = recs.iter().map(|r| r.len()).sum();
    let (start, room) = p.result_area();
    if room < needed || room < 8 {
        p.or_flags(DM_BUFFER_FULL_FLAG);
        return Ok(());
    }
    // `dev` 0 at the start says "no devices".
    wr64(&mut p.buf, start, 0);
    let n = recs.len();
    let mut at = start;
    for (i, r) in recs.into_iter().enumerate() {
        let len = r.len();
        p.buf[at..at + len].copy_from_slice(&r);
        if i + 1 < n {
            wr32(&mut p.buf, at + 8, len as u32);
        }
        at += len;
    }
    p.set_data_size(start + needed);
    Ok(())
}

fn list_versions(p: &mut Params, only: Option<&str>) -> LxResult {
    let types: Vec<&(&str, [u32; 3])> = match only {
        Some(n) => {
            let t = target::TYPES
                .iter()
                .find(|t| t.0 == n)
                .ok_or(LxError::EINVAL)?;
            vec![t]
        }
        None => target::TYPES.iter().collect(),
    };
    let needed: usize = types.iter().map(|t| 16 + t.0.len() + 1 + 7).sum();
    let (start, room) = p.result_area();
    if room < needed {
        p.or_flags(DM_BUFFER_FULL_FLAG);
        return Ok(());
    }
    let mut at = start;
    let mut prev: Option<usize> = None;
    for (name, v) in types {
        if let Some(pr) = prev {
            wr32(&mut p.buf, pr, (at - pr) as u32);
        }
        wr32(&mut p.buf, at, 0);
        for (i, x) in v.iter().enumerate() {
            wr32(&mut p.buf, at + 4 + 4 * i, *x);
        }
        let nb = &mut p.buf[at + 16..at + 16 + name.len() + 1];
        nb[..name.len()].copy_from_slice(name.as_bytes());
        nb[name.len()] = 0;
        prev = Some(at);
        at = align8(at + 16 + name.len() + 1);
    }
    p.set_data_size(start + needed);
    Ok(())
}

fn target_message(p: &mut Params, input_size: usize) -> LxResult {
    let d = p.find()?;
    let at = p.data_start();
    if at < DM_IOCTL_MIN || at + 8 >= input_size || !p.buf[at + 8..input_size].contains(&0) {
        return Err(LxError::EINVAL);
    }
    let sector = rd64(&p.buf, at);
    let words = split_args(cstr(&p.buf[at + 8..input_size]));
    if words.is_empty() {
        return Err(LxError::EINVAL);
    }
    let refs: Vec<&str> = words.iter().map(|w| w.as_str()).collect();
    if refs[0].starts_with('@') {
        // `@cancel_deferred_remove`, the one core message there is.
        if refs[0].eq_ignore_ascii_case("@cancel_deferred_remove") && refs.len() == 1 {
            if !d.deferred_remove.swap(false, Ordering::AcqRel) {
                return Err(LxError::ENXIO);
            }
            p.status_of(&d);
            return Ok(());
        }
        return Err(LxError::EINVAL);
    }
    let table = d.live_table().ok_or(LxError::EINVAL)?;
    let slot = table.find(sector).ok_or(LxError::EINVAL)?;
    let answer = slot.target.message(&refs)?;
    p.status_of(&d);
    if let Some(text) = answer {
        p.or_flags(DM_DATA_OUT_FLAG);
        let (start, room) = p.result_area();
        if text.len() + 1 > room {
            p.or_flags(DM_BUFFER_FULL_FLAG);
        } else {
            p.buf[start..start + text.len()].copy_from_slice(text.as_bytes());
            p.buf[start + text.len()] = 0;
            p.set_data_size(start + text.len() + 1);
        }
    }
    Ok(())
}

/// The whole ioctl on `/dev/mapper/control`: `cmd` as the caller gave it,
/// `arg` its `struct dm_ioctl`. `admin` is `CAP_SYS_ADMIN`.
pub fn control_ioctl(cmd: u32, arg: usize, admin: bool, host: &dyn DmHost) -> LxResult<usize> {
    use kernel_hal::user::{UserInPtr, UserOutPtr};
    if !admin {
        return Err(LxError::EACCES);
    }
    if (cmd >> 8) & 0xff != DM_IOCTL {
        return Err(LxError::ENOTTY);
    }
    let nr = cmd & 0xff;
    // `check_version`: the caller's interface, and ours back to it.
    let version: Vec<u32> = UserInPtr::<u32>::from(arg)
        .read_array(3)
        .map_err(|_| LxError::EFAULT)?;
    let ours = VERSION;
    UserOutPtr::<u32>::from(arg)
        .write_array(&ours)
        .map_err(|_| LxError::EFAULT)?;
    if version[0] != VERSION[0] || version[1] > VERSION[1] {
        return Err(LxError::EINVAL);
    }
    if nr == DM_VERSION_CMD {
        return Ok(0);
    }
    if nr > DM_GET_TARGET_VERSION_CMD {
        return Err(LxError::ENOTTY);
    }
    let head: Vec<u8> = UserInPtr::<u8>::from(arg)
        .read_array(DM_IOCTL_MIN)
        .map_err(|_| LxError::EFAULT)?;
    let data_size = rd32(&head, O_DATA_SIZE) as usize;
    if !(DM_IOCTL_MIN..=MAX_PARAMS).contains(&data_size) {
        return Err(LxError::EINVAL);
    }
    let size = if no_params(nr) {
        DM_IOCTL_MIN
    } else {
        data_size
    };
    let mut buf: Vec<u8> = UserInPtr::<u8>::from(arg)
        .read_array(size)
        .map_err(|_| LxError::EFAULT)?;
    buf[..12].copy_from_slice(&head[..12]);
    // The struct is read whole even when the caller passed only its fixed
    // part: past it is padding nobody looks at.
    if buf.len() < DM_IOCTL_SIZE && !no_params(nr) {
        buf.resize(DM_IOCTL_SIZE.max(buf.len()), 0);
    }
    let mut p = Params { buf };
    if no_params(nr) {
        p.set_data_size(DM_IOCTL_MIN);
    }
    handle(nr, &mut p, host)?;
    let out = p.data_size().min(p.buf.len()).min(data_size);
    // The version is the kernel's in what goes back.
    for (i, v) in VERSION.iter().enumerate() {
        wr32(&mut p.buf, 4 * i, *v);
    }
    UserOutPtr::<u8>::from(arg)
        .write_array(&p.buf[..out])
        .map_err(|_| LxError::EFAULT)?;
    Ok(0)
}

/// `/dev/mapper/control`.
pub struct DmControl {
    inode_id: usize,
}

impl DmControl {
    pub fn new() -> Self {
        Self {
            inode_id: DevFS::new_inode_id(),
        }
    }
}

impl Default for DmControl {
    fn default() -> Self {
        Self::new()
    }
}

impl INode for DmControl {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::InvalidParam)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::InvalidParam)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: false,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(Metadata {
            dev: 1,
            inode: self.inode_id,
            size: 0,
            blk_size: 0,
            blocks: 0,
            atime: Timespec { sec: 0, nsec: 0 },
            mtime: Timespec { sec: 0, nsec: 0 },
            ctime: Timespec { sec: 0, nsec: 0 },
            type_: FileType::CharDevice,
            mode: 0o600,
            nlinks: 1,
            uid: 0,
            gid: 0,
            rdev: rcore_fs::vfs::make_rdev(MISC_MAJOR, DM_CTRL_MINOR),
        })
    }
    /// Only through the syscall layer, which has the caller's credentials
    /// and root ([`control_ioctl`]).
    fn io_control(&self, _cmd: u32, _data: usize) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }
}

#[cfg(test)]
#[path = "dm/tests.rs"]
mod tests;
