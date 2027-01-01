//! Loop devices: `/dev/loop-control` and `/dev/loopN`, a regular file (or a
//! block device) seen as a disk, as Linux's `drivers/block/loop.c` does.
//!
//! A loop device is a [`LoopBlock`]: a [`BlockScheme`] whose sectors are the
//! bytes of its backing file, from `lo_offset` and up to `lo_sizelimit`.
//! Its node in `/dev` is an ordinary [`BlockDev`], so everything that takes a
//! disk -- `read(2)`/`write(2)` on the node, the `BLK*` ioctls, `mount(2)` of
//! any filesystem the kernel or a server reads, `mkfs` -- takes a loop device
//! with no code of its own. What is the loop's own are its ioctls
//! ([`LOOP_SET_FD`] and the rest, [`ioctl`]) and `/dev/loop-control`'s
//! ([`LoopControl`]).
//!
//! The backing file is read and written as `pread(2)`/`pwrite(2)` would,
//! page cache included (`file::backing_read`, `file::backing_write`): a
//! program that writes the image file and then reads the device, or the
//! other way round, sees the same bytes, as it does on Linux, where loop
//! goes through the backing file's page cache too.
//!
//! It is in the kernel and not in a server because there is nothing to
//! drive: it is a few lines over the kernel's own VFS, every architecture
//! has it the same, and a server would add a process hop between two halves
//! of the kernel for each sector.
//!
//! # Who holds a loop device
//!
//! Linux counts the openers of the disk, and `LOOP_CLR_FD` on a device that
//! someone else holds -- a mount -- only sets `LO_FLAGS_AUTOCLEAR`: the
//! device lets go of its file when the last one lets go of it. Here a mount
//! takes the disk with [`BlockDev::block_scheme`], which for a loop device
//! hands out a [`LoopUser`]: the count is the number of those alive, and the
//! last one to drop detaches an autoclear device. An open file descriptor of
//! the node is not counted, so the `losetup -d` of a device nobody has
//! mounted detaches it at once, which is what it does on Linux too when the
//! only opener is `losetup` itself.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::convert::TryInto;
use core::sync::atomic::{AtomicUsize, Ordering};

use lazy_static::lazy_static;
use rcore_fs::vfs::{FileType, FsError, INode, Metadata, PollStatus, Result, Timespec};
use rcore_fs_devfs::DevFS;
use spin::Mutex;
use zcore_drivers::scheme::{BlockScheme, IoSnapshot, IoStats, Scheme};
use zcore_drivers::{DeviceError, DeviceResult};

use super::devfs::BlockDev;
use crate::error::{LxError, LxResult};

/// `LOOP_MAJOR`.
pub const LOOP_MAJOR: usize = 7;
/// `MISC_MAJOR`, the char major of `/dev/loop-control`.
const MISC_MAJOR: usize = 10;
/// `LOOP_CTRL_MINOR`.
const LOOP_CTRL_MINOR: usize = 237;

/// The devices made at boot, as `CONFIG_BLK_DEV_LOOP_MIN_COUNT` does.
pub const BOOT_DEVICES: usize = 8;
/// How many loop devices there can be. Linux takes up to `1 << MINORBITS`;
/// the cap here keeps a runaway `LOOP_CTL_ADD` loop from eating the heap.
pub const MAX_DEVICES: usize = 4096;

pub const LOOP_SET_FD: u32 = 0x4C00;
pub const LOOP_CLR_FD: u32 = 0x4C01;
pub const LOOP_SET_STATUS: u32 = 0x4C02;
pub const LOOP_GET_STATUS: u32 = 0x4C03;
pub const LOOP_SET_STATUS64: u32 = 0x4C04;
pub const LOOP_GET_STATUS64: u32 = 0x4C05;
pub const LOOP_CHANGE_FD: u32 = 0x4C06;
pub const LOOP_SET_CAPACITY: u32 = 0x4C07;
pub const LOOP_SET_DIRECT_IO: u32 = 0x4C08;
pub const LOOP_SET_BLOCK_SIZE: u32 = 0x4C09;
pub const LOOP_CONFIGURE: u32 = 0x4C0A;
pub const LOOP_CTL_ADD: u32 = 0x4C80;
pub const LOOP_CTL_REMOVE: u32 = 0x4C81;
pub const LOOP_CTL_GET_FREE: u32 = 0x4C82;

pub const LO_FLAGS_READ_ONLY: u32 = 1;
pub const LO_FLAGS_AUTOCLEAR: u32 = 4;
pub const LO_FLAGS_PARTSCAN: u32 = 8;
pub const LO_FLAGS_DIRECT_IO: u32 = 16;

/// What `LOOP_SET_STATUS{,64}` may turn on (`LOOP_SET_STATUS_SETTABLE_FLAGS`).
const STATUS_SETTABLE: u32 = LO_FLAGS_AUTOCLEAR | LO_FLAGS_PARTSCAN;
/// And off (`LOOP_SET_STATUS_CLEARABLE_FLAGS`).
const STATUS_CLEARABLE: u32 = LO_FLAGS_AUTOCLEAR;
/// What `LOOP_CONFIGURE` takes (`LOOP_CONFIGURE_SETTABLE_FLAGS`).
const CONFIGURE_SETTABLE: u32 =
    LO_FLAGS_READ_ONLY | LO_FLAGS_AUTOCLEAR | LO_FLAGS_PARTSCAN | LO_FLAGS_DIRECT_IO;

/// `LO_NAME_SIZE`.
pub const LO_NAME_SIZE: usize = 64;
/// `LO_KEY_SIZE`.
pub const LO_KEY_SIZE: usize = 32;
/// `sizeof(struct loop_info64)`.
pub const LOOP_INFO64_SIZE: usize = 232;
/// `sizeof(struct loop_config)`: `fd`, `block_size`, the info and eight
/// reserved `u64`.
pub const LOOP_CONFIG_SIZE: usize = 8 + LOOP_INFO64_SIZE + 64;

const SECTOR: usize = 512;

/// `struct loop_info64`, field by field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopInfo64 {
    pub device: u64,
    pub inode: u64,
    pub rdevice: u64,
    pub offset: u64,
    pub sizelimit: u64,
    pub number: u32,
    pub encrypt_type: u32,
    pub encrypt_key_size: u32,
    pub flags: u32,
    pub file_name: [u8; LO_NAME_SIZE],
    pub crypt_name: [u8; LO_NAME_SIZE],
    pub encrypt_key: [u8; LO_KEY_SIZE],
    pub init: [u64; 2],
}

impl Default for LoopInfo64 {
    fn default() -> Self {
        Self {
            device: 0,
            inode: 0,
            rdevice: 0,
            offset: 0,
            sizelimit: 0,
            number: 0,
            encrypt_type: 0,
            encrypt_key_size: 0,
            flags: 0,
            file_name: [0; LO_NAME_SIZE],
            crypt_name: [0; LO_NAME_SIZE],
            encrypt_key: [0; LO_KEY_SIZE],
            init: [0; 2],
        }
    }
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}
fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

impl LoopInfo64 {
    pub fn from_bytes(b: &[u8]) -> Self {
        let mut info = Self {
            device: le64(b, 0),
            inode: le64(b, 8),
            rdevice: le64(b, 16),
            offset: le64(b, 24),
            sizelimit: le64(b, 32),
            number: le32(b, 40),
            encrypt_type: le32(b, 44),
            encrypt_key_size: le32(b, 48),
            flags: le32(b, 52),
            init: [le64(b, 216), le64(b, 224)],
            ..Self::default()
        };
        info.file_name.copy_from_slice(&b[56..120]);
        info.crypt_name.copy_from_slice(&b[120..184]);
        info.encrypt_key.copy_from_slice(&b[184..216]);
        info
    }

    pub fn to_bytes(&self) -> [u8; LOOP_INFO64_SIZE] {
        let mut b = [0u8; LOOP_INFO64_SIZE];
        b[0..8].copy_from_slice(&self.device.to_le_bytes());
        b[8..16].copy_from_slice(&self.inode.to_le_bytes());
        b[16..24].copy_from_slice(&self.rdevice.to_le_bytes());
        b[24..32].copy_from_slice(&self.offset.to_le_bytes());
        b[32..40].copy_from_slice(&self.sizelimit.to_le_bytes());
        b[40..44].copy_from_slice(&self.number.to_le_bytes());
        b[44..48].copy_from_slice(&self.encrypt_type.to_le_bytes());
        b[48..52].copy_from_slice(&self.encrypt_key_size.to_le_bytes());
        b[52..56].copy_from_slice(&self.flags.to_le_bytes());
        b[56..120].copy_from_slice(&self.file_name);
        b[120..184].copy_from_slice(&self.crypt_name);
        b[184..216].copy_from_slice(&self.encrypt_key);
        b[216..224].copy_from_slice(&self.init[0].to_le_bytes());
        b[224..232].copy_from_slice(&self.init[1].to_le_bytes());
        b
    }
}

/// The old `struct loop_info` of `LOOP_{SET,GET}_STATUS`, whose
/// `__kernel_old_dev_t` is an `unsigned long` on x86_64 and an
/// `unsigned int` on the asm-generic architectures (aarch64, riscv64).
pub mod old_info {
    #[cfg(target_arch = "x86_64")]
    mod layout {
        pub const SIZE: usize = 168;
        pub const NUMBER: usize = 0;
        pub const DEVICE: usize = 8;
        pub const DEV_BYTES: usize = 8;
        pub const INODE: usize = 16;
        pub const RDEVICE: usize = 24;
        pub const OFFSET: usize = 32;
        pub const ENCRYPT_TYPE: usize = 36;
        pub const KEY_SIZE: usize = 40;
        pub const FLAGS: usize = 44;
        pub const NAME: usize = 48;
        pub const KEY: usize = 112;
        pub const INIT: usize = 144;
    }
    #[cfg(not(target_arch = "x86_64"))]
    mod layout {
        pub const SIZE: usize = 160;
        pub const NUMBER: usize = 0;
        pub const DEVICE: usize = 4;
        pub const DEV_BYTES: usize = 4;
        pub const INODE: usize = 8;
        pub const RDEVICE: usize = 16;
        pub const OFFSET: usize = 20;
        pub const ENCRYPT_TYPE: usize = 24;
        pub const KEY_SIZE: usize = 28;
        pub const FLAGS: usize = 32;
        pub const NAME: usize = 36;
        pub const KEY: usize = 100;
        pub const INIT: usize = 136;
    }
    pub use layout::SIZE;
    use layout::*;

    use super::{le32, le64, LoopInfo64, LO_KEY_SIZE, LO_NAME_SIZE};

    fn dev(b: &[u8], at: usize) -> u64 {
        if DEV_BYTES == 8 {
            le64(b, at)
        } else {
            le32(b, at) as u64
        }
    }
    fn put_dev(b: &mut [u8], at: usize, v: u64) {
        if DEV_BYTES == 8 {
            b[at..at + 8].copy_from_slice(&v.to_le_bytes());
        } else {
            b[at..at + 4].copy_from_slice(&(v as u32).to_le_bytes());
        }
    }

    /// The old structure, as the new one (`loop_info64_from_old`).
    pub fn from_bytes(b: &[u8]) -> LoopInfo64 {
        let mut info = LoopInfo64 {
            number: le32(b, NUMBER),
            device: dev(b, DEVICE),
            inode: le64(b, INODE),
            rdevice: dev(b, RDEVICE),
            // An `int`: a negative one is a huge offset, as in Linux.
            offset: le32(b, OFFSET) as i32 as i64 as u64,
            encrypt_type: le32(b, ENCRYPT_TYPE),
            encrypt_key_size: le32(b, KEY_SIZE),
            flags: le32(b, FLAGS),
            init: [le64(b, INIT), le64(b, INIT + 8)],
            ..LoopInfo64::default()
        };
        info.file_name
            .copy_from_slice(&b[NAME..NAME + LO_NAME_SIZE]);
        // `loop_info64_from_old` puts the name in both.
        info.crypt_name
            .copy_from_slice(&b[NAME..NAME + LO_NAME_SIZE]);
        info.encrypt_key.copy_from_slice(&b[KEY..KEY + LO_KEY_SIZE]);
        info
    }

    /// The new structure as the old one, or `EOVERFLOW` when a value does
    /// not fit (`loop_info64_to_old`).
    pub fn to_bytes(info: &LoopInfo64) -> Option<[u8; SIZE]> {
        let narrow = |v: u64| DEV_BYTES == 4 && v > u32::MAX as u64;
        if narrow(info.device) || narrow(info.rdevice) || info.offset > i32::MAX as u64 {
            return None;
        }
        let mut b = [0u8; SIZE];
        b[NUMBER..NUMBER + 4].copy_from_slice(&info.number.to_le_bytes());
        put_dev(&mut b, DEVICE, info.device);
        b[INODE..INODE + 8].copy_from_slice(&info.inode.to_le_bytes());
        put_dev(&mut b, RDEVICE, info.rdevice);
        b[OFFSET..OFFSET + 4].copy_from_slice(&(info.offset as u32).to_le_bytes());
        b[ENCRYPT_TYPE..ENCRYPT_TYPE + 4].copy_from_slice(&info.encrypt_type.to_le_bytes());
        b[KEY_SIZE..KEY_SIZE + 4].copy_from_slice(&info.encrypt_key_size.to_le_bytes());
        b[FLAGS..FLAGS + 4].copy_from_slice(&info.flags.to_le_bytes());
        b[NAME..NAME + LO_NAME_SIZE].copy_from_slice(&info.file_name);
        b[KEY..KEY + LO_KEY_SIZE].copy_from_slice(&info.encrypt_key);
        b[INIT..INIT + 8].copy_from_slice(&info.init[0].to_le_bytes());
        b[INIT + 8..INIT + 16].copy_from_slice(&info.init[1].to_le_bytes());
        Some(b)
    }
}

/// The file a loop device is bound to, as the binding ioctl was given it.
#[derive(Clone)]
pub struct BackingFile {
    pub inode: Arc<dyn INode>,
    /// Its path, what `/sys/block/loopN/loop/backing_file` reads.
    pub path: String,
    /// Whether the fd it came from was open for writing. One that was not
    /// makes the device read-only, as does a node opened only for reading.
    pub writable: bool,
}

/// A bound device's state.
#[derive(Clone)]
struct Bound {
    file: BackingFile,
    offset: u64,
    sizelimit: u64,
    flags: u32,
    /// Its size in 512-byte sectors, as last measured: at binding,
    /// `LOOP_SET_STATUS{,64}` and `LOOP_SET_CAPACITY`, as in Linux, which
    /// does not follow a backing file that grows or shrinks on its own.
    sectors: usize,
    file_name: [u8; LO_NAME_SIZE],
    crypt_name: [u8; LO_NAME_SIZE],
    init: [u64; 2],
    /// `device`, `inode` and `rdevice` of the backing file.
    dev: u64,
    ino: u64,
    rdev: u64,
}

/// One loop device: the disk behind `/dev/loopN`.
pub struct LoopBlock {
    index: usize,
    name: String,
    state: Mutex<Option<Bound>>,
    /// The logical block size: 512 until `LOOP_SET_BLOCK_SIZE` or
    /// `LOOP_CONFIGURE` says otherwise.
    block_size: AtomicUsize,
    /// Live [`LoopUser`]s: the mounts and the rest of the kernel holding
    /// the disk.
    users: AtomicUsize,
    /// Open descriptions of the node (`disk_openers`): the last close of an
    /// autoclear device detaches it, as `lo_release` does.
    openers: AtomicUsize,
    stats: IoStats,
}

/// The loop device `inode` is the node of, if it is one.
fn loop_of(inode: &dyn INode) -> Option<Arc<LoopBlock>> {
    inode
        .as_any_ref()
        .downcast_ref::<BlockDev>()
        .and_then(|d| d.loop_device())
}

/// An open of a loop node ([`File::new`](super::File::new)).
pub fn opened(inode: &dyn INode) {
    if let Some(dev) = loop_of(inode) {
        dev.openers.fetch_add(1, Ordering::AcqRel);
    }
}

/// The last close of an open of a loop node: `lo_release`, which detaches
/// an autoclear device nobody else has open or mounted (LTP
/// sys_block_loop01).
pub fn closed(inode: &dyn INode) {
    if let Some(dev) = loop_of(inode) {
        if dev.openers.fetch_sub(1, Ordering::AcqRel) == 1 {
            dev.last_user_gone();
        }
    }
}

fn to_device_error(e: FsError) -> DeviceError {
    match e {
        FsError::InvalidParam => DeviceError::InvalidParam,
        FsError::NoMemory => DeviceError::NoResources,
        _ => DeviceError::IoError,
    }
}

/// The size of the device from a backing file of `file_size` bytes: what is
/// past `offset`, cut at `sizelimit` when one is set, in whole sectors
/// (`get_size` in `loop.c`).
fn size_in_sectors(file_size: u64, offset: u64, sizelimit: u64) -> usize {
    let mut bytes = file_size.saturating_sub(offset);
    if sizelimit != 0 && sizelimit < bytes {
        bytes = sizelimit;
    }
    (bytes / SECTOR as u64) as usize
}

/// The size in bytes of what `inode` holds: a regular file's length, a
/// block device's capacity.
fn backing_size(inode: &Arc<dyn INode>) -> Result<u64> {
    let md = inode.metadata()?;
    Ok(md.size as u64)
}

impl LoopBlock {
    fn new(index: usize) -> Self {
        Self {
            index,
            name: alloc::format!("loop{index}"),
            state: Mutex::new(None),
            block_size: AtomicUsize::new(SECTOR),
            users: AtomicUsize::new(0),
            openers: AtomicUsize::new(0),
            stats: IoStats::new(),
        }
    }

    pub fn index(&self) -> usize {
        self.index
    }

    pub fn node_name(&self) -> &str {
        &self.name
    }

    pub fn is_bound(&self) -> bool {
        self.state.lock().is_some()
    }

    pub fn read_only(&self) -> bool {
        self.state
            .lock()
            .as_ref()
            .is_some_and(|b| b.flags & LO_FLAGS_READ_ONLY != 0)
    }

    /// Discard `len` bytes from byte `start` of the device, a range its
    /// node has checked: a hole punched in the backing file
    /// (`lo_fallocate` with `FALLOC_FL_PUNCH_HOLE`), its cached pages
    /// with it. A backing file that cannot punch has no discard
    /// (EOPNOTSUPP).
    pub fn discard(&self, start: u64, len: u64) -> LxResult {
        let b = self.snapshot().ok_or(LxError::ENXIO)?;
        let at = b.offset.checked_add(start).ok_or(LxError::EINVAL)?;
        super::file::writeback::punch_cached(&b.file.inode, at as usize, len as usize)
            .unwrap_or(Err(LxError::EOPNOTSUPP))
    }

    /// The backing file's path, for `/sys/block/loopN/loop/backing_file`.
    pub fn backing_path(&self) -> Option<String> {
        self.state.lock().as_ref().map(|b| b.file.path.clone())
    }

    /// `offset`, `sizelimit` and `flags` of a bound device.
    pub fn geometry(&self) -> Option<(u64, u64, u32)> {
        self.state
            .lock()
            .as_ref()
            .map(|b| (b.offset, b.sizelimit, b.flags))
    }

    pub fn users(&self) -> usize {
        self.users.load(Ordering::Acquire)
    }

    fn snapshot(&self) -> Option<Bound> {
        self.state.lock().clone()
    }

    /// `LOOP_SET_FD` and the binding half of `LOOP_CONFIGURE`.
    pub fn bind(
        &self,
        file: BackingFile,
        node_writable: bool,
        config: Option<(&LoopInfo64, u32)>,
    ) -> LxResult {
        let md = file.inode.metadata()?;
        if !matches!(md.type_, FileType::File | FileType::BlockDevice) {
            return Err(LxError::EINVAL);
        }
        // A loop device on itself, or on a loop device that is on it.
        // Held until the file is bound: see `stacking::guard`.
        let _stacked = super::stacking::guard();
        if self.reaches_self(&file.inode) {
            return Err(LxError::EINVAL);
        }
        let mut flags = 0;
        let mut block_size = SECTOR;
        let mut info = LoopInfo64::default();
        if let Some((given, bs)) = config {
            if given.flags & !CONFIGURE_SETTABLE != 0 {
                return Err(LxError::EINVAL);
            }
            check_info(given)?;
            if bs != 0 {
                block_size = valid_block_size(bs as u64)?;
            }
            flags = given.flags;
            info = given.clone();
        }
        if !file.writable || !node_writable {
            flags |= LO_FLAGS_READ_ONLY;
        }
        let mut st = self.state.lock();
        if st.is_some() {
            return Err(LxError::EBUSY);
        }
        let sectors = size_in_sectors(md.size as u64, info.offset, info.sizelimit);
        *st = Some(Bound {
            dev: md.dev as u64,
            ino: md.inode as u64,
            rdev: md.rdev as u64,
            file,
            offset: info.offset,
            sizelimit: info.sizelimit,
            flags,
            sectors,
            file_name: info.file_name,
            crypt_name: info.crypt_name,
            init: info.init,
        });
        self.block_size.store(block_size, Ordering::Release);
        drop(st);
        self.changed();
        Ok(())
    }

    /// The `change` uevent of the disk, which `loop_configure` and
    /// `__loop_clr_fd` send (`kobject_uevent(.., KOBJ_CHANGE)`): udev, and
    /// LTP uevent01, learn the device got or lost its file from it.
    fn changed(&self) {
        let devpath = alloc::format!("/devices/virtual/block/loop{}", self.index);
        let minor = alloc::format!("{}", self.index);
        let devname = alloc::format!("/dev/loop{}", self.index);
        crate::net::uevent::broadcast(&crate::net::uevent::Uevent {
            action: "change",
            devpath: &devpath,
            props: &[
                ("SUBSYSTEM", "block"),
                ("MAJOR", "7"),
                ("MINOR", &minor),
                ("DEVNAME", &devname),
                ("DEVTYPE", "disk"),
            ],
        });
    }

    /// The disk it is bound to, by number, when its file is a disk.
    pub fn backing_disk(&self) -> Option<usize> {
        super::stacking::disk_number(&self.snapshot()?.file.inode)
    }

    /// `/dev/loopN`'s number.
    fn rdev(&self) -> usize {
        rcore_fs::vfs::make_rdev(LOOP_MAJOR, self.index)
    }

    /// Whether the backing `inode` is this device, directly or through
    /// other loop devices or mapped ones (a table on this device).
    fn reaches_self(&self, inode: &Arc<dyn INode>) -> bool {
        if let Some(r) = super::stacking::disk_number(inode) {
            if super::stacking::reaches(r, self.rdev(), super::stacking::lower_of) {
                return true;
            }
        }
        let mut cur = inode.clone();
        for _ in 0..MAX_DEVICES {
            let Some(next) = cur
                .as_any_ref()
                .downcast_ref::<BlockDev>()
                .and_then(|d| d.loop_device())
            else {
                return false;
            };
            if next.index == self.index {
                return true;
            }
            match next.snapshot() {
                Some(b) => cur = b.file.inode,
                None => return false,
            }
        }
        true
    }

    /// `LOOP_CLR_FD`: let go of the file, or mark the device to let go of
    /// it when its last user does.
    pub fn clear(&self) -> LxResult {
        let mut st = self.state.lock();
        let Some(b) = st.as_mut() else {
            return Err(LxError::ENXIO);
        };
        if self.users.load(Ordering::Acquire) > 0 {
            b.flags |= LO_FLAGS_AUTOCLEAR;
            return Ok(());
        }
        let file = st.take().map(|b| b.file);
        drop(st);
        self.block_size.store(SECTOR, Ordering::Release);
        // The data is on the file once the device lets go, as `__loop_clr_fd`
        // flushes it.
        if let Some(f) = file {
            let _ = f.inode.sync_all();
        }
        self.changed();
        Ok(())
    }

    /// `LOOP_SET_STATUS{,64}`.
    pub fn set_status(&self, info: &LoopInfo64) -> LxResult {
        check_info(info)?;
        let mut st = self.state.lock();
        let b = st.as_mut().ok_or(LxError::ENXIO)?;
        let size = backing_size(&b.file.inode)?;
        // `loop_set_status`: what may be set comes from the caller, the rest
        // stays, and what may not be cleared stays on if it was.
        let prev = b.flags;
        b.flags =
            (info.flags & STATUS_SETTABLE) | (prev & !STATUS_SETTABLE) | (prev & !STATUS_CLEARABLE);
        b.offset = info.offset;
        b.sizelimit = info.sizelimit;
        b.sectors = size_in_sectors(size, b.offset, b.sizelimit);
        b.file_name = info.file_name;
        b.crypt_name = info.crypt_name;
        b.init = info.init;
        Ok(())
    }

    /// `LOOP_GET_STATUS{,64}`.
    pub fn status(&self) -> LxResult<LoopInfo64> {
        let st = self.state.lock();
        let b = st.as_ref().ok_or(LxError::ENXIO)?;
        Ok(LoopInfo64 {
            device: b.dev,
            inode: b.ino,
            rdevice: b.rdev,
            offset: b.offset,
            sizelimit: b.sizelimit,
            number: self.index as u32,
            encrypt_type: 0,
            encrypt_key_size: 0,
            flags: b.flags,
            file_name: b.file_name,
            crypt_name: b.crypt_name,
            encrypt_key: [0; LO_KEY_SIZE],
            init: b.init,
        })
    }

    /// `LOOP_SET_CAPACITY`: measure the backing file again.
    pub fn set_capacity(&self) -> LxResult {
        let mut st = self.state.lock();
        let b = st.as_mut().ok_or(LxError::ENXIO)?;
        let size = backing_size(&b.file.inode)?;
        b.sectors = size_in_sectors(size, b.offset, b.sizelimit);
        Ok(())
    }

    /// `LOOP_SET_DIRECT_IO`. The device reads its file through the page
    /// cache either way (see the module), so what changes is the flag a
    /// `LOOP_GET_STATUS64` reports -- and the refusal Linux gives a device
    /// whose offset the logical block does not divide.
    pub fn set_direct_io(&self, on: bool) -> LxResult {
        let bs = self.block_size.load(Ordering::Acquire) as u64;
        let mut st = self.state.lock();
        let b = st.as_mut().ok_or(LxError::ENXIO)?;
        if on {
            if b.offset % bs != 0 {
                return Err(LxError::EINVAL);
            }
            b.flags |= LO_FLAGS_DIRECT_IO;
        } else {
            b.flags &= !LO_FLAGS_DIRECT_IO;
        }
        Ok(())
    }

    /// `LOOP_SET_BLOCK_SIZE`.
    pub fn set_block_size(&self, bs: u64) -> LxResult {
        let bs = valid_block_size(bs)?;
        let st = self.state.lock();
        if st.is_none() {
            return Err(LxError::ENXIO);
        }
        self.block_size.store(bs, Ordering::Release);
        Ok(())
    }

    /// `LOOP_CHANGE_FD`: a read-only device moves to another file of the
    /// same size (what a live CD swaps its image with).
    pub fn change_fd(&self, file: BackingFile) -> LxResult {
        let md = file.inode.metadata()?;
        if !matches!(md.type_, FileType::File | FileType::BlockDevice) {
            return Err(LxError::EINVAL);
        }
        // Held until the file is bound: see `stacking::guard`.
        let _stacked = super::stacking::guard();
        if self.reaches_self(&file.inode) {
            return Err(LxError::EINVAL);
        }
        let mut st = self.state.lock();
        let b = st.as_mut().ok_or(LxError::ENXIO)?;
        if b.flags & LO_FLAGS_READ_ONLY == 0 {
            return Err(LxError::EINVAL);
        }
        let old = backing_size(&b.file.inode)?;
        if old != md.size as u64 {
            return Err(LxError::EINVAL);
        }
        b.dev = md.dev as u64;
        b.ino = md.inode as u64;
        b.rdev = md.rdev as u64;
        b.file = file;
        Ok(())
    }

    /// The byte of the backing file that `sector` starts at, when `len`
    /// bytes from there are on the device.
    fn locate(b: &Bound, block_id: usize, len: usize) -> DeviceResult<usize> {
        let nsec = len / SECTOR;
        if len == 0
            || !len.is_multiple_of(SECTOR)
            || block_id.checked_add(nsec).is_none_or(|e| e > b.sectors)
        {
            return Err(DeviceError::InvalidParam);
        }
        let at = (b.offset as usize)
            .checked_add(block_id * SECTOR)
            .ok_or(DeviceError::InvalidParam)?;
        Ok(at)
    }

    fn do_read(&self, block_id: usize, buf: &mut [u8]) -> DeviceResult {
        let b = self.snapshot().ok_or(DeviceError::IoError)?;
        let at = Self::locate(&b, block_id, buf.len())?;
        let mut done = 0;
        while done < buf.len() {
            let n = super::file::backing_read(&b.file.inode, at + done, &mut buf[done..])
                .map_err(to_device_error)?;
            if n == 0 {
                // Past the end of a file that shrank since it was measured,
                // or a hole: zeros, as a read of a sparse file gives.
                buf[done..].fill(0);
                break;
            }
            done += n;
        }
        Ok(())
    }

    fn do_write(&self, block_id: usize, buf: &[u8]) -> DeviceResult {
        let b = self.snapshot().ok_or(DeviceError::IoError)?;
        if b.flags & LO_FLAGS_READ_ONLY != 0 {
            return Err(DeviceError::NotSupported);
        }
        let at = Self::locate(&b, block_id, buf.len())?;
        let mut done = 0;
        while done < buf.len() {
            let n = super::file::backing_write(&b.file.inode, at + done, &buf[done..])
                .map_err(to_device_error)?;
            if n == 0 {
                return Err(DeviceError::IoError);
            }
            done += n;
        }
        Ok(())
    }

    fn do_flush(&self) -> DeviceResult {
        match self.snapshot() {
            Some(b) => b.file.inode.sync_all().map_err(to_device_error),
            None => Ok(()),
        }
    }

    fn sectors(&self) -> usize {
        self.state.lock().as_ref().map_or(0, |b| b.sectors)
    }

    /// The last [`LoopUser`] went away: an autoclear device lets go.
    fn last_user_gone(&self) {
        let autoclear = self
            .state
            .lock()
            .as_ref()
            .is_some_and(|b| b.flags & LO_FLAGS_AUTOCLEAR != 0);
        if autoclear
            && self.users.load(Ordering::Acquire) == 0
            && self.openers.load(Ordering::Acquire) == 0
        {
            let _ = self.clear();
        }
    }
}

fn valid_block_size(bs: u64) -> LxResult<usize> {
    // `blk_validate_block_size`: a power of two from 512 to a page.
    if !(SECTOR as u64..=4096).contains(&bs) || !bs.is_power_of_two() {
        return Err(LxError::EINVAL);
    }
    Ok(bs as usize)
}

/// What `loop_set_status` refuses in any `loop_info64`.
fn check_info(info: &LoopInfo64) -> LxResult {
    // Encryption went with cryptoloop (Linux 5.19): only "none" is left.
    if info.encrypt_type != 0 || info.encrypt_key_size as usize > LO_KEY_SIZE {
        return Err(LxError::EINVAL);
    }
    // Values a `loff_t` cannot hold (`loop_set_status_from_info`).
    if info.offset > i64::MAX as u64 || info.sizelimit > i64::MAX as u64 {
        return Err(LxError::EOVERFLOW);
    }
    Ok(())
}

impl Scheme for LoopBlock {
    fn name(&self) -> &str {
        &self.name
    }
}

impl BlockScheme for LoopBlock {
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
        self.sectors()
    }
    fn logical_block_size(&self) -> usize {
        self.block_size.load(Ordering::Acquire)
    }
    fn io_stats(&self) -> Option<IoSnapshot> {
        Some(self.stats.snapshot())
    }
}

/// A holder of a loop device: what a mount gets from the node. While one is
/// alive `LOOP_CLR_FD` only marks the device autoclear, and the last one to
/// go detaches a device so marked (see the module).
pub struct LoopUser(Arc<LoopBlock>);

impl LoopUser {
    pub fn new(dev: Arc<LoopBlock>) -> Self {
        dev.users.fetch_add(1, Ordering::AcqRel);
        Self(dev)
    }
}

impl Drop for LoopUser {
    fn drop(&mut self) {
        if self.0.users.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.last_user_gone();
        }
    }
}

impl Scheme for LoopUser {
    fn name(&self) -> &str {
        self.0.name()
    }
}

impl BlockScheme for LoopUser {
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
    /// Every loop device, by index.
    static ref DEVICES: Mutex<Vec<Arc<LoopBlock>>> = Mutex::new(Vec::new());
}

/// Every loop device there is, by index.
pub fn devices() -> Vec<Arc<LoopBlock>> {
    DEVICES.lock().clone()
}

/// The loop device `/sys/block/<name>` or `/dev/<name>` names.
pub fn by_name(name: &str) -> Option<Arc<LoopBlock>> {
    let index: usize = name.strip_prefix("loop")?.parse().ok()?;
    if alloc::format!("loop{index}") != name {
        return None;
    }
    DEVICES.lock().iter().find(|d| d.index == index).cloned()
}

/// Its node in `/dev`, where there is one (not in a test binary that has
/// no `/dev`, where the device is still in the list).
fn add_node(dev: &Arc<LoopBlock>) {
    if let Some(root) = super::DEVFS_ROOT.lock().clone() {
        let node = Arc::new(BlockDev::new_loop(dev.clone()));
        match root.add(dev.node_name(), node) {
            Ok(()) | Err(FsError::EntryExist) => {}
            Err(e) => warn!("[loop] /dev/{}: {:?}", dev.node_name(), e),
        }
    }
}

fn remove_node(dev: &LoopBlock) {
    if let Some(root) = super::DEVFS_ROOT.lock().clone() {
        let _ = root.remove(dev.node_name());
    }
}

/// Make device `index`, or `EEXIST` if it is there.
pub fn add(index: usize) -> LxResult<Arc<LoopBlock>> {
    if index >= MAX_DEVICES {
        return Err(LxError::EINVAL);
    }
    let dev = {
        let mut list = DEVICES.lock();
        if list.iter().any(|d| d.index == index) {
            return Err(LxError::EEXIST);
        }
        let dev = Arc::new(LoopBlock::new(index));
        let at = list.partition_point(|d| d.index < index);
        list.insert(at, dev.clone());
        dev
    };
    add_node(&dev);
    Ok(dev)
}

/// `LOOP_CTL_ADD` with a negative index: the lowest one not taken.
fn add_any() -> LxResult<Arc<LoopBlock>> {
    let index = {
        let list = DEVICES.lock();
        let mut i = 0;
        for d in list.iter() {
            if d.index != i {
                break;
            }
            i += 1;
        }
        i
    };
    add(index)
}

/// `LOOP_CTL_REMOVE`.
pub fn remove(index: usize) -> LxResult {
    let mut list = DEVICES.lock();
    let pos = list
        .iter()
        .position(|d| d.index == index)
        .ok_or(LxError::ENODEV)?;
    let dev = &list[pos];
    if dev.is_bound() || dev.users() > 0 {
        return Err(LxError::EBUSY);
    }
    let dev = list.remove(pos);
    drop(list);
    remove_node(&dev);
    Ok(())
}

/// `LOOP_CTL_GET_FREE`: the first device bound to nothing, made if there
/// is none.
pub fn get_free() -> LxResult<usize> {
    let free = DEVICES.lock().iter().find(|d| !d.is_bound()).cloned();
    match free {
        Some(d) => Ok(d.index),
        None => add_any().map(|d| d.index),
    }
}

/// The boot's loop devices and `/dev/loop-control`, as a kernel with the
/// loop driver built in has them.
pub fn init_nodes(root: &rcore_fs_devfs::DevINode) {
    match root.add("loop-control", Arc::new(LoopControl::new())) {
        Ok(()) | Err(FsError::EntryExist) => {}
        Err(e) => warn!("[loop] /dev/loop-control: {:?}", e),
    }
    for i in 0..BOOT_DEVICES {
        match add(i) {
            Ok(_) => {}
            // Made already (a test binary's second `/dev`): its node too.
            Err(LxError::EEXIST) => {
                if let Some(d) = by_name(&alloc::format!("loop{i}")) {
                    let _ = root.add(d.node_name(), Arc::new(BlockDev::new_loop(d.clone())));
                }
            }
            Err(e) => warn!("[loop] loop{}: {:?}", i, e),
        }
    }
}

/// `/dev/loop-control`.
pub struct LoopControl {
    inode_id: usize,
}

impl LoopControl {
    pub fn new() -> Self {
        Self {
            inode_id: DevFS::new_inode_id(),
        }
    }
}

impl Default for LoopControl {
    fn default() -> Self {
        Self::new()
    }
}

/// The `/dev/loop-control` ioctls.
pub fn control_ioctl(cmd: u32, arg: usize) -> LxResult<usize> {
    match cmd {
        LOOP_CTL_GET_FREE => get_free(),
        LOOP_CTL_ADD => {
            // An `int`: a negative one asks for any free index.
            let want = arg as i64 as i32;
            if want < 0 {
                add_any().map(|d| d.index)
            } else {
                add(want as usize).map(|d| d.index)
            }
        }
        LOOP_CTL_REMOVE => {
            let want = arg as i64 as i32;
            if want < 0 {
                return Err(LxError::EINVAL);
            }
            remove(want as usize).map(|()| want as usize)
        }
        _ => Err(LxError::ENOTTY),
    }
}

impl INode for LoopControl {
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
            mode: 0o660,
            nlinks: 1,
            uid: 0,
            gid: 0,
            rdev: rcore_fs::vfs::make_rdev(MISC_MAJOR, LOOP_CTRL_MINOR),
        })
    }
    fn io_control(&self, cmd: u32, data: usize) -> Result<usize> {
        control_ioctl(cmd, data).map_err(lx_to_fs)
    }
    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }
}

/// The few errnos the control ioctls give, for the `INode` path (the
/// syscall layer calls [`control_ioctl`] directly and keeps them exact).
fn lx_to_fs(e: LxError) -> FsError {
    match e {
        LxError::EEXIST => FsError::EntryExist,
        LxError::EBUSY => FsError::Busy,
        LxError::ENODEV => FsError::NoDevice,
        LxError::ENXIO => FsError::NoSuchDeviceOrAddress,
        LxError::ENOTTY => FsError::NotSupported,
        _ => FsError::InvalidParam,
    }
}

/// How a device ioctl names a file by descriptor: what the syscall layer,
/// which has the fd table, finds behind it.
pub trait FdLookup {
    fn backing(&self, fd: u32) -> LxResult<BackingFile>;
}

/// The ioctls of `/dev/loopN`. `node_writable` is whether the node's own fd
/// was opened for writing; `fds` finds the backing file of `LOOP_SET_FD`,
/// `LOOP_CONFIGURE` and `LOOP_CHANGE_FD`. `None` is "not a loop ioctl": the
/// node's block ioctls answer it.
pub fn device_ioctl(
    dev: &Arc<LoopBlock>,
    node_writable: bool,
    cmd: u32,
    arg: usize,
    fds: &dyn FdLookup,
) -> Option<LxResult<usize>> {
    use kernel_hal::user::{UserInPtr, UserOutPtr};
    let read = |len: usize| -> LxResult<Vec<u8>> {
        UserInPtr::<u8>::from(arg)
            .read_array(len)
            .map_err(|_| LxError::EFAULT)
    };
    let write = |bytes: &[u8]| -> LxResult<usize> {
        UserOutPtr::<u8>::from(arg)
            .write_array(bytes)
            .map(|()| 0)
            .map_err(|_| LxError::EFAULT)
    };
    Some(match cmd {
        LOOP_SET_FD => fds
            .backing(arg as u32)
            .and_then(|f| dev.bind(f, node_writable, None))
            .map(|()| 0),
        LOOP_CONFIGURE => (|| {
            let b = read(LOOP_CONFIG_SIZE)?;
            let fd = le32(&b, 0);
            let bs = le32(&b, 4);
            let info = LoopInfo64::from_bytes(&b[8..8 + LOOP_INFO64_SIZE]);
            // `reserved` must be zero, for what a later kernel may put there.
            if b[8 + LOOP_INFO64_SIZE..].iter().any(|&x| x != 0) {
                return Err(LxError::EINVAL);
            }
            let file = fds.backing(fd)?;
            dev.bind(file, node_writable, Some((&info, bs))).map(|()| 0)
        })(),
        LOOP_CHANGE_FD => fds
            .backing(arg as u32)
            .and_then(|f| dev.change_fd(f))
            .map(|()| 0),
        LOOP_CLR_FD => dev.clear().map(|()| 0),
        LOOP_SET_STATUS64 => read(LOOP_INFO64_SIZE)
            .and_then(|b| dev.set_status(&LoopInfo64::from_bytes(&b)))
            .map(|()| 0),
        LOOP_GET_STATUS64 => {
            if arg == 0 {
                return Some(Err(LxError::EINVAL));
            }
            dev.status().and_then(|i| write(&i.to_bytes()))
        }
        LOOP_SET_STATUS => read(old_info::SIZE)
            .and_then(|b| dev.set_status(&old_info::from_bytes(&b)))
            .map(|()| 0),
        LOOP_GET_STATUS => {
            if arg == 0 {
                return Some(Err(LxError::EINVAL));
            }
            dev.status().and_then(|i| match old_info::to_bytes(&i) {
                Some(b) => write(&b),
                None => Err(LxError::EOVERFLOW),
            })
        }
        LOOP_SET_CAPACITY => dev.set_capacity().map(|()| 0),
        LOOP_SET_DIRECT_IO => dev.set_direct_io(arg != 0).map(|()| 0),
        LOOP_SET_BLOCK_SIZE => dev.set_block_size(arg as u64).map(|()| 0),
        _ => return None,
    })
}

#[cfg(test)]
#[path = "loopdev/tests.rs"]
mod tests;
