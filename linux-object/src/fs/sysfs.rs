//! Minimal sysfs implementation for Linux userland compatibility.

use alloc::{string::String, sync::Arc, vec::Vec};
use core::any::Any;

use kernel_hal::drivers;
use kernel_hal::net::get_net_device;
use lazy_static::lazy_static;
use lock::Mutex;
use rcore_fs::vfs::{
    FileSystem, FileType, FsError, FsInfo, INode, Metadata, PollStatus, Result, Timespec, Walked,
};

use crate::fs::pseudo::Pseudo as BasePseudo;

/// Distinct anonymous `dev_t` (`0:2`) for `/sys`.
///
/// The root filesystem reported `dev = 0` and `inode = 1`, and one on
/// EclipseFS still does. When `/sys` (`SysRootINode`) also reported `dev = 0, inode = 1`,
/// systemd 261's `chaseat()` and `dir_fd_is_root()` (used by Ubuntu 26.10's
/// `libudev.so.1`) compared `/sys` against `/` via `statx_inode_same()` and
/// `statx_mount_same()` and concluded `/sys` WAS `/`. Giving sysfs its own
/// anonymous device number separates both `(st_dev, st_ino)` and `stx_mnt_id`.
/// It is kept apart from the ones [`rcore_fs::vfs::anon_dev`] hands out.
const SYSFS_DEV: usize = rcore_fs::vfs::SYSFS_DEV;

struct Pseudo(BasePseudo, usize);

impl Pseudo {
    fn new(s: &str, type_: FileType) -> Self {
        Self(BasePseudo::new(s, type_), 0)
    }

    fn new_bytes(content: Vec<u8>, type_: FileType) -> Self {
        Self(BasePseudo::new_bytes(content, type_), 0)
    }

    /// This node, numbered `ino`: one found again by a later lookup is the
    /// same node (what a Landlock rule on it is tied to).
    fn numbered(self, ino: usize) -> Self {
        Self(self.0, ino)
    }
}

impl INode for Pseudo {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        self.0.read_at(offset, buf)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        self.0.write_at(offset, buf)
    }

    fn poll(&self) -> Result<PollStatus> {
        self.0.poll()
    }

    fn metadata(&self) -> Result<Metadata> {
        let mut md = self.0.metadata()?;
        md.dev = SYSFS_DEV;
        md.inode = self.1;
        Ok(md)
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
}

lazy_static::lazy_static! {
    static ref SYS_FS: Arc<SysFS> = Arc::new(SysFS);
}

/// The one sysfs object its nodes answer for `fs()` (see `procfs::proc_fs`).
pub fn sys_fs() -> Arc<dyn FileSystem> {
    SYS_FS.clone()
}

pub struct SysFS;

impl SysFS {
    pub fn new() -> Self {
        Self
    }
}

impl FileSystem for SysFS {
    fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn root_inode(&self) -> Arc<dyn INode> {
        SYS_ROOT.clone()
    }

    fn info(&self) -> FsInfo {
        FsInfo {
            bsize: 4096,
            frsize: 4096,
            blocks: 0,
            bfree: 0,
            bavail: 0,
            files: 0,
            ffree: 0,
            namemax: 255,
            ftype: rcore_fs::vfs::SYSFS_MAGIC,
        }
    }
}

/// Inode numbers for the tree.
///
/// Every directory needs one of its own. They used to be literals spaced ten
/// apart, with the per-device ones written `40 + index` and `100 + index` --
/// spacing that holds until a machine has enough of the thing being counted,
/// and then silently stops: the eleventh PCI function is `/sys/devices/system`
/// again, and the first disk is `/sys/class/thermal`. Moebius's machine has
/// more than eleven functions, so that collision is not hypothetical. Here the
/// growing ranges are disjoint by construction instead of by arithmetic.
mod ino {
    pub const ROOT: usize = 1;
    pub const CLASS: usize = 2;
    pub const CLASS_DRM: usize = 3;
    pub const CLASS_INPUT: usize = 4;
    pub const CLASS_NET: usize = 5;
    pub const CLASS_POWER_SUPPLY: usize = 6;
    pub const CLASS_THERMAL: usize = 7;
    pub const THERMAL_ZONE: usize = 8;
    pub const THERMAL_COOLING: usize = 9;
    pub const BLOCK: usize = 10;
    pub const CLASS_BLOCK: usize = 23;
    pub const BUS: usize = 11;
    pub const BUS_PCI: usize = 12;
    pub const BUS_PCI_DEVICES: usize = 13;
    pub const DEVICES: usize = 14;
    pub const DEVICES_PCI_BUS: usize = 15;
    pub const DEVICES_SYSTEM: usize = 16;
    pub const SYSTEM_NODE: usize = 17;
    pub const SYSTEM_NODE0: usize = 18;
    pub const SYSTEM_CPU: usize = 19;
    pub const DEV: usize = 20;
    pub const DEV_CHAR: usize = 21;
    pub const POWER: usize = 22;
    pub const FIRMWARE: usize = 24;
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    pub const FIRMWARE_EFI: usize = 25;
    pub const MODULE: usize = 26;
    pub const KERNEL: usize = 30;
    pub const KERNEL_NOTES: usize = 31;
    /// `/sys/bus/event_source`, then its `devices`, `uprobe` and `format`.
    pub const BUS_EVENT_SOURCE: usize = 32;
    /// `/sys/fs`, its `fuse`, `fs/btrfs`, `fs/btrfs/features` and its
    /// `verity`.
    pub const FS: usize = 36;
    pub const FS_FUSE: usize = 37;
    pub const FS_BTRFS: usize = 38;
    pub const FS_BTRFS_FEATURES: usize = 39;
    pub const FS_BTRFS_VERITY: usize = 40;

    /// Plus the device's index on the bus.
    pub const PCI_DEV: usize = 0x1000;
    /// Plus the disk's index.
    pub const BLOCK_DEV: usize = 0x2000;
    /// Plus the CPU's number.
    pub const CPU: usize = 0x3000;
    /// Plus the node's minor, which is unique across every GPU.
    pub const DRM_NODE: usize = 0x4000;
    /// Plus the owning device's index on the bus.
    pub const DRM_DIR: usize = 0x5000;
    /// Plus the event device's number.
    pub const INPUT_EVENT: usize = 0x6000;
    /// Plus the interface's index.
    pub const NET_IFACE: usize = 0x7000;
    /// The compute-only alias device, which has no index on the bus: its
    /// [`super::COMPUTE_ALIAS_INDEX`] is `usize::MAX`, a sentinel, so adding it
    /// to `PCI_DEV` or `DRM_DIR` overflows -- a panic in a build with overflow
    /// checks and a wrap to an arbitrary number in the kernel's, which is not
    /// the unique inode the sum was there to produce. One number each instead.
    pub const PCI_DEV_COMPUTE_ALIAS: usize = 0x8000;
    /// The `drm` directory of that same alias device.
    pub const DRM_DIR_COMPUTE_ALIAS: usize = 0x8001;
    /// Plus twice the module's index (its `parameters/` is one more).
    pub const MODULE_DIR: usize = 0x9000;
    /// Plus the disk's index: `/sys/block/<disk>/device`, the directory
    /// Linux hangs the disk's own identity off.
    pub const BLOCK_DEV_DEVICE: usize = 0xa000;
    pub const BUS_USB: usize = 27;
    pub const BUS_USB_DEVICES: usize = 28;
    /// Plus `bus * 0x100`, plus the device's place on that bus and one (the
    /// root hub is the bus's first). A bus holds at most
    /// [`super::usb::MAX_DEVICES`] = 127 devices and there are at most
    /// [`super::usb::MAX_BUSES`] = 64 buses, so the slices neither overlap
    /// each other nor reach past this range into the next.
    pub const USB_DEV: usize = 0x10000;
    /// Plus three times the loop device's index (`/sys/block/loopN`, its
    /// `queue/` and its `loop/`), for up to `loopdev::MAX_DEVICES`.
    pub const LOOP_DEV: usize = 0x20000;
    pub const DEV_BLOCK: usize = 29;
    /// Plus four times the mapped device's minor (`/sys/block/dm-N`, its
    /// `queue/`, `dm/`, `holders/`), for up to `dm::MAX_DEVICES`; past
    /// `LOOP_DEV + 3 * loopdev::MAX_DEVICES`.
    pub const DM_DEV: usize = 0x24000;
}

/// `/sys/block/dm-N`.
mod dm;
/// `/sys/block/loopN`.
mod loopdev;

/// `/sys/fs`.
mod fs_dir;

/// `/sys/bus/event_source`, the `uprobe` PMU.
mod event_source;

/// `/sys/module`, the `nvidia.*` boot parameters as Linux publishes them.
mod module;
#[cfg(target_arch = "x86_64")]
pub(crate) use module::uvm_migrate;

/// `/sys/bus/usb/devices`, the USB devices a controller found.
pub mod usb;

/// Where an interface sits in the list `/sys/class/net` shows, which is all
/// the identity it has: the node carries the name, not a number.
fn net_iface_index(name: &str) -> usize {
    list_net_ifnames()
        .iter()
        .position(|n| n == name)
        .unwrap_or(0)
}

/// The `id`-th name of a directory whose own contents are `names`.
///
/// A listing opens with `.` and `..`. Linux does it, and so does every other
/// filesystem this kernel mounts: `rcore-fs-ramfs` and `rcore-fs-devfs` both
/// answer those two at 0 and 1 and their own contents from 2. `getdents` here
/// goes straight through `get_entry` and synthesises nothing, so the
/// twenty-nine directories of this tree -- every one of which numbered from
/// its first real name -- returned neither. Both have always been reachable
/// by name, since every `find` below answers them; they were only invisible
/// to a listing, which is the harder half to notice.
fn nth_entry<S: AsRef<str>>(id: usize, names: &[S]) -> Result<String> {
    match id {
        0 => Ok(String::from(".")),
        1 => Ok(String::from("..")),
        i => names
            .get(i - 2)
            .map(|n| String::from(n.as_ref()))
            .ok_or(FsError::EntryNotFound),
    }
}

fn dir_metadata(inode: usize) -> Metadata {
    Metadata {
        dev: SYSFS_DEV,
        inode,
        size: 0,
        blk_size: 0,
        blocks: 0,
        atime: Timespec { sec: 0, nsec: 0 },
        mtime: Timespec { sec: 0, nsec: 0 },
        ctime: Timespec { sec: 0, nsec: 0 },
        type_: FileType::Dir,
        // `kernfs` makes a sysfs directory `S_IRWXU | S_IRUGO | S_IXUGO`.
        mode: 0o755,
        nlinks: 2,
        uid: 0,
        gid: 0,
        rdev: 0,
    }
}

/// The letters Linux gives the `index`-th disk of a family: `a`..`z`, then
/// `aa`..`az`, `ba`.. -- `sd_format_disk_name()` in `drivers/scsi/sd.c`.
///
/// It is bijective base-26, not ordinary base-26, so it never runs out and
/// never repeats. This used to be `b'a' + index % 26`, which wrapped: the
/// twenty-seventh disk was `sda` again, and since `block_index_by_name`
/// answers with the FIRST name that matches, everything addressed to it --
/// `/sys/block/sda/size`, a partition table, a mount -- landed on disk zero.
/// Twenty-seven disks is a lot for a desk and nothing for the kind of box
/// that gets an HBA.
fn list_block_devices() -> Vec<String> {
    // El nombre lo decide `devfs::blockdev`, no esta función: era la otra copia
    // de la misma cuenta, y las dos habían dejado de coincidir a partir de 26
    // discos (`/dev` volvía a `sda`, aquí seguía a `aa`).
    //
    // Y compartir la fórmula no basta, porque lo que se le da de comer es
    // distinto: aquí la posición en `all_block()`, que se compacta cuando un
    // disco se desenchufa, y en `/dev` un nombre que se queda quieto mientras
    // el disco esté. Con discos A, B y C puestos, quitando B y enchufando D,
    // esta función decía que C era `sdb` cuando `/dev/sdb` era D. Quien casa
    // los metadatos de `/sys/block` con un nodo de `/dev` --`lsblk`, un
    // instalador, una regla de udev-- se llevaba el disco equivocado. Así que
    // el nombre se pregunta por identidad a quien lo asignó, y la fórmula
    // queda sólo para un disco que nadie apuntó.
    let blocks = drivers::all_block().as_vec();
    let mut names = Vec::new();
    for (i, block) in blocks.iter().enumerate() {
        if let Some(name) = crate::fs::devfs::blockhotplug::recorded_name(block) {
            names.push(name);
            continue;
        }
        let before: Vec<&str> = blocks[..i].iter().map(|b| b.name()).collect();
        names.push(crate::fs::devfs::blockdev::disk_node_name(
            &before,
            block.name(),
        ));
    }
    names
}

fn block_index_by_name(name: &str) -> Option<usize> {
    list_block_devices().iter().position(|n| n.as_str() == name)
}

/// Whether the disk at `index` is one a person plugs in and takes out: a
/// USB disk or stick, whether the kernel's own xHCI driver found it
/// (`usbdisk-N`) or a process serves it (`usbdisk-served`, the default
/// since `udrv-xhci`).
///
/// This file read `0` for every disk for its whole life, with a `Pseudo`
/// holding the constant. The kernel has always known the answer --
/// `boot_disk_order` names the disks by it -- so the one place that tells
/// it to userspace was the one place that got it wrong, and everything that
/// asks sysfs instead of guessing at a name was told that the machine has
/// no removable disk: `lsblk -o RM`, an installer picking a target, and the
/// `--all` of an image writer, which has no other way to tell the stick it
/// may erase from the disk it must not.
fn block_removable(index: usize) -> Option<bool> {
    drivers::all_block()
        .as_vec()
        .get(index)
        .map(|b| crate::fs::devfs::blockdev::is_removable_disk(b.name()))
}

fn block_size_sectors(index: usize) -> Option<usize> {
    drivers::all_block()
        .as_vec()
        .get(index)
        .map(|b| b.block_count())
}

/// `/sys/devices/system/node/node0/cpulist`: the CPUs of the node as a
/// range, which is how `cpulist_parse` reads one. A machine with one CPU
/// says `0` rather than `0-0`, as Linux's `%*pbl` prints a single bit.
fn cpulist_text(cpu_count: usize) -> String {
    if cpu_count <= 1 {
        String::from("0\n")
    } else {
        format!("0-{}\n", cpu_count - 1)
    }
}

/// `/sys/devices/system/node/node0/cpumap`: the same set as a mask, the way
/// `%*pb` prints one -- groups of 32 bits, eight hex digits each, HIGHEST
/// group first and commas between, so CPU 0 is the lowest bit of the LAST
/// group. A reader (`hwloc`, `numactl`, a runtime sizing its thread pool)
/// splits on the commas and counts from the right.
fn cpumap_text(cpu_count: usize) -> String {
    let mut cpumap = String::new();
    let num_groups = cpu_count.div_ceil(32);
    for g in (0..num_groups).rev() {
        let mut group_val = 0u32;
        for i in 0..32 {
            let cpu_idx = g * 32 + i;
            if cpu_idx < cpu_count {
                group_val |= 1 << i;
            }
        }
        if !cpumap.is_empty() {
            cpumap.push(',');
        }
        cpumap.push_str(&format!("{:08x}", group_val));
    }
    cpumap.push('\n');
    cpumap
}

struct SysRootINode;

impl SysRootINode {
    fn entries() -> [&'static str; 10] {
        [
            "class", "block", "bus", "dev", "devices", "power", "firmware", "kernel", "module",
            "fs",
        ]
    }
}

impl INode for SysRootINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::ROOT))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." | ".." => Ok(SYS_ROOT.clone()),
            "class" => Ok(Arc::new(SysClassINode)),
            "block" => Ok(Arc::new(SysBlockDirINode)),
            "bus" => Ok(Arc::new(SysBusDirINode)),
            "dev" => Ok(Arc::new(SysDevDirINode)),
            "devices" => Ok(Arc::new(SysDevicesDirINode)),
            "power" => Ok(Arc::new(SysPowerDirINode)),
            "firmware" => Ok(Arc::new(SysFirmwareDirINode)),
            "kernel" => Ok(Arc::new(SysKernelDirINode)),
            "module" => Ok(Arc::new(module::ModuleDirINode(module::ModuleDir::Root))),
            "fs" => Ok(Arc::new(fs_dir::SysFsDir::Fs)),
            _ => Err(FsError::EntryNotFound),
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &Self::entries())
    }
}

/// `/sys/fs/btrfs` (`/sys/fs` itself is [`fs_dir::SysFsDir`]): what btrfs
/// says of itself. Only `features/verity` (`BTRFS_FEAT_ATTR_COMPAT_RO(verity, VERITY)`), whose
/// presence is how a program learns that this kernel's btrfs has fs-verity.
#[derive(Clone, Copy)]
enum SysFsDirINode {
    Btrfs,
    BtrfsFeatures,
}

impl SysFsDirINode {
    fn names(self) -> &'static [&'static str] {
        match self {
            SysFsDirINode::Btrfs => &["features"],
            SysFsDirINode::BtrfsFeatures => &["verity"],
        }
    }

    fn ino(self) -> usize {
        match self {
            SysFsDirINode::Btrfs => ino::FS_BTRFS,
            SysFsDirINode::BtrfsFeatures => ino::FS_BTRFS_FEATURES,
        }
    }
}

impl INode for SysFsDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(self.ino()))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        use SysFsDirINode::*;
        match (*self, name) {
            (_, ".") => Ok(Arc::new(*self)),
            (Btrfs, "..") => Ok(Arc::new(fs_dir::SysFsDir::Fs)),
            (BtrfsFeatures, "..") => Ok(Arc::new(Btrfs)),
            (Btrfs, "features") => Ok(Arc::new(BtrfsFeatures)),
            // Linux's feature files read "0": the kernel can, the volume
            // need not.
            (BtrfsFeatures, "verity") => Ok(Arc::new(
                Pseudo::new("0\n", FileType::File).numbered(ino::FS_BTRFS_VERITY),
            )),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, self.names())
    }
}

/// `/sys/kernel`: what the kernel says of itself. Only `notes`, the ELF
/// notes of the running image (none here: an empty file, as a kernel built
/// without any would have), which tools and tests open to find a sysfs file
/// that every kernel has.
struct SysKernelDirINode;

impl INode for SysKernelDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::KERNEL))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysKernelDirINode)),
            ".." => Ok(SYS_ROOT.clone()),
            "notes" => Ok(Arc::new(
                Pseudo::new_bytes(Vec::new(), FileType::File).numbered(ino::KERNEL_NOTES),
            )),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &["notes"])
    }
}

/// `/sys/firmware`: how the machine was booted.
///
/// Every installer on earth asks this directory one question -- "is there an
/// `efi/` in here?" -- and partitions the disk accordingly. Eclipse had no
/// `/sys/firmware` at all, so the answer was always "no", and
/// `install-eclipse` recommended an MBR/BIOS layout on a machine that had
/// just been booted by UEFI and can only ever be booted by UEFI. The disk it
/// wrote had no BIOS boot code to run (rboot is a `BootX64.efi`, there is no
/// BIOS loader anywhere in this tree), so the firmware offered no way to boot
/// it.
struct SysFirmwareDirINode;

impl SysFirmwareDirINode {
    /// Both loaders in this tree are UEFI applications -- rboot
    /// (`BootX64.efi`) on x86_64 and the prebuilt rayboot
    /// (`bootaa64.efi`, staged by `cargo image` and run under
    /// `QEMU_EFI.fd`) on aarch64 -- so on either architecture a running
    /// kernel was booted by UEFI and `efi/` is always here. riscv64 is
    /// booted by QEMU itself (`-kernel` + `-initrd`) with no firmware in
    /// the middle, and gets an empty `/sys/firmware`, which is the truthful
    /// answer rather than a guess.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    const ENTRIES: &'static [&'static str] = &["efi"];
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    const ENTRIES: &'static [&'static str] = &[];
}

impl INode for SysFirmwareDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::FIRMWARE))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysFirmwareDirINode)),
            ".." => Ok(SYS_ROOT.clone()),
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            "efi" => Ok(Arc::new(SysFirmwareEfiDirINode)),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, Self::ENTRIES)
    }
}

/// `/sys/firmware/efi`: booted by UEFI.
///
/// Linux puts the firmware's tables and the variable store under here. What
/// is worth exposing is what callers actually read: the directory's own
/// existence, and `fw_platform_size`, which says whether the firmware is the
/// 64-bit or the 32-bit flavour (both loaders are 64-bit UEFI
/// applications, so it is always 64). `efivars/` is deliberately absent: an empty variable
/// store would read as "UEFI with no boot entries", which is worse than not
/// offering it.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
struct SysFirmwareEfiDirINode;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
impl SysFirmwareEfiDirINode {
    fn entries() -> [&'static str; 1] {
        ["fw_platform_size"]
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
impl INode for SysFirmwareEfiDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::FIRMWARE_EFI))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysFirmwareEfiDirINode)),
            ".." => Ok(Arc::new(SysFirmwareDirINode)),
            "fw_platform_size" => Ok(Arc::new(Pseudo::new("64\n", FileType::File))),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &Self::entries())
    }
}

struct SysClassINode;

impl SysClassINode {
    fn entries() -> [&'static str; 6] {
        ["block", "drm", "input", "net", "power_supply", "thermal"]
    }
}

impl INode for SysClassINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::CLASS))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysClassINode)),
            ".." => Ok(Arc::new(SysRootINode)),
            "block" => Ok(Arc::new(SysClassBlockDirINode)),
            "drm" => Ok(Arc::new(SysClassDrmDirINode)),
            "input" => Ok(Arc::new(SysClassInputDirINode)),
            "net" => Ok(Arc::new(SysClassNetDirINode)),
            "power_supply" => Ok(Arc::new(SysClassPowerSupplyDirINode)),
            "thermal" => Ok(Arc::new(SysClassThermalDirINode)),
            _ => Err(FsError::EntryNotFound),
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &Self::entries())
    }
}

struct SysBlockDirINode;

impl INode for SysBlockDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::BLOCK))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysBlockDirINode)),
            ".." => Ok(Arc::new(SysRootINode)),
            _ => {
                if let Some(index) = block_index_by_name(name) {
                    Ok(Arc::new(SysBlockDevINode { index }))
                } else if let Some(dir) = loopdev::find(name).or_else(|| dm::find(name)) {
                    Ok(dir)
                } else {
                    Err(FsError::EntryNotFound)
                }
            }
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &block_and_loop_names())
    }
}

struct SysBlockDevINode {
    index: usize,
}

impl SysBlockDevINode {
    fn entries() -> [&'static str; 3] {
        ["size", "removable", "device"]
    }
}

/// `/sys/block/<disk>/device`, where Linux hangs what the disk says it is:
/// `vendor` and `model`, as the device itself spells them. In Linux it is a
/// symlink into `/sys/devices/...`, which is a tree this kernel does not
/// build for disks; it is a real directory here, with the two files
/// everything actually reads.
///
/// **A name, never an identity**: two sticks of the same model answer the
/// same thing. What it is for is the line a person reads before erasing one
/// (`lsblk -o VENDOR,MODEL`, the window of the image writer), where `sdb`
/// and `sdc` do not answer "which one is mine" and `SanDisk Ultra` does.
struct SysBlockDeviceINode {
    index: usize,
}

impl SysBlockDeviceINode {
    fn entries() -> [&'static str; 2] {
        ["vendor", "model"]
    }
}

impl INode for SysBlockDeviceINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::BLOCK_DEV_DEVICE + self.index))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysBlockDeviceINode { index: self.index })),
            ".." => Ok(Arc::new(SysBlockDevINode { index: self.index })),
            // A disk whose driver does not ask the device, or one that does
            // not say: the file is there and empty, as it is in Linux for a
            // disk with no vendor string, and not missing. A missing file
            // and an empty one mean different things to whoever reads it.
            "vendor" | "model" => {
                let what = block_maker_model(self.index).ok_or(FsError::EntryNotFound)?;
                let text = if name == "vendor" { what.0 } else { what.1 };
                Ok(Arc::new(Pseudo::new(&format!("{text}\n"), FileType::File)))
            }
            _ => Err(FsError::EntryNotFound),
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &Self::entries())
    }
}

/// What the disk says it is, from the driver that drives it; `("", "")` for
/// a disk that says nothing, and `None` when there is no such disk.
fn block_maker_model(index: usize) -> Option<(String, String)> {
    drivers::all_block()
        .as_vec()
        .get(index)
        .map(|b| b.maker_model().unwrap_or_default())
}

impl INode for SysBlockDevINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::BLOCK_DEV + self.index))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysBlockDevINode { index: self.index })),
            ".." => Ok(Arc::new(SysBlockDirINode)),
            "size" => {
                let sectors = block_size_sectors(self.index).ok_or(FsError::EntryNotFound)?;
                Ok(Arc::new(Pseudo::new(
                    &format!("{}\n", sectors),
                    FileType::File,
                )))
            }
            "removable" => {
                let removable = block_removable(self.index).ok_or(FsError::EntryNotFound)?;
                Ok(Arc::new(Pseudo::new(
                    if removable { "1\n" } else { "0\n" },
                    FileType::File,
                )))
            }
            "device" => {
                // Only for a disk that is there: the directory of a disk
                // that is not would answer its own two files happily.
                block_removable(self.index).ok_or(FsError::EntryNotFound)?;
                Ok(Arc::new(SysBlockDeviceINode { index: self.index }))
            }
            _ => Err(FsError::EntryNotFound),
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &Self::entries())
    }
}

/// `/sys/class/block`, which is not `/sys/block` again.
///
/// Both exist in Linux and both list the disks, but they are two directories:
/// the names under `class/` are symlinks to the canonical ones, exactly as
/// `/sys/class/drm/card0` is a symlink here already. Mounting one directory at
/// both places instead gave `/sys/class/block` the inode of `/sys/block` and,
/// worse, its `..` -- so walking up from a disk found under `class/` landed in
/// `/sys`, skipping `/sys/class`. That walk is how libudev names a device's
/// subsystem.
struct SysClassBlockDirINode;

impl INode for SysClassBlockDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::CLASS_BLOCK))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysClassBlockDirINode)),
            ".." => Ok(Arc::new(SysClassINode)),
            _ => {
                if block_index_by_name(name).is_some()
                    || loopdev::find(name).is_some()
                    || dm::find(name).is_some()
                {
                    Ok(Arc::new(Pseudo::new(
                        &format!("../../block/{}", name),
                        FileType::SymLink,
                    )))
                } else {
                    Err(FsError::EntryNotFound)
                }
            }
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &block_and_loop_names())
    }
}

/// What `/sys/block` lists: the disks, then the loop devices.
fn block_and_loop_names() -> Vec<String> {
    let mut names = list_block_devices();
    names.extend(loopdev::names());
    names.extend(dm::names());
    names
}

struct SysBusDirINode;

impl INode for SysBusDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::BUS))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysBusDirINode)),
            ".." => Ok(Arc::new(SysRootINode)),
            "pci" => Ok(Arc::new(SysBusPciDirINode)),
            "usb" => Ok(Arc::new(usb::SysBusUsbDirINode)),
            "event_source" => Ok(Arc::new(event_source::Node(event_source::Dir::Bus))),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &["pci", "usb", "event_source"])
    }
}

struct SysBusPciDirINode;

impl INode for SysBusPciDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::BUS_PCI))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysBusPciDirINode)),
            ".." => Ok(Arc::new(SysBusDirINode)),
            "devices" => Ok(Arc::new(SysPciDevicesDirINode)),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &["devices"])
    }
}

struct SysDevicesDirINode;

impl INode for SysDevicesDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::DEVICES))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysDevicesDirINode)),
            ".." => Ok(Arc::new(SysRootINode)),
            "pci0000:00" => Ok(Arc::new(SysDevicesPciBusDirINode)),
            "system" => Ok(Arc::new(SysDevicesSystemDirINode)),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &["pci0000:00", "system"])
    }
}

struct SysDevicesSystemDirINode;

impl INode for SysDevicesSystemDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::DEVICES_SYSTEM))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysDevicesSystemDirINode)),
            ".." => Ok(Arc::new(SysDevicesDirINode)),
            "node" => Ok(Arc::new(SysDevicesSystemNodeDirINode)),
            "cpu" => Ok(Arc::new(SysDevicesSystemCpuDirINode)),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &["node", "cpu"])
    }
}

struct SysDevicesSystemNodeDirINode;

impl INode for SysDevicesSystemNodeDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::SYSTEM_NODE))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysDevicesSystemNodeDirINode)),
            ".." => Ok(Arc::new(SysDevicesSystemDirINode)),
            "node0" => Ok(Arc::new(SysDevicesSystemNode0DirINode)),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &["node0"])
    }
}

struct SysDevicesSystemNode0DirINode;

impl SysDevicesSystemNode0DirINode {
    fn entries() -> [&'static str; 2] {
        ["cpulist", "cpumap"]
    }
}

impl INode for SysDevicesSystemNode0DirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::SYSTEM_NODE0))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysDevicesSystemNode0DirINode)),
            ".." => Ok(Arc::new(SysDevicesSystemNodeDirINode)),
            "cpulist" => {
                let cpulist = cpulist_text(kernel_hal::cpu::cpu_count() as usize);
                Ok(Arc::new(Pseudo::new(&cpulist, FileType::File)))
            }
            "cpumap" => {
                let cpumap = cpumap_text(kernel_hal::cpu::cpu_count() as usize);
                Ok(Arc::new(Pseudo::new(&cpumap, FileType::File)))
            }
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &Self::entries())
    }
}

struct SysDevicesPciBusDirINode;

impl INode for SysDevicesPciBusDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::DEVICES_PCI_BUS))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        log::trace!("SysDevicesPciBusDirINode::find name={}", name);
        if name == "." {
            return Ok(Arc::new(SysDevicesPciBusDirINode));
        }
        if name == ".." {
            return Ok(Arc::new(SysDevicesDirINode));
        }
        let devices = get_pci_devices();
        if let Some((idx, _dev)) = devices.iter().enumerate().find(|(_, d)| d.name == name) {
            log::trace!("SysDevicesPciBusDirINode::find name={} -> found", name);
            pci_dev_inode(idx)
        } else if name == COMPUTE_ALIAS_BDF && compute_alias_needed() {
            pci_dev_inode(COMPUTE_ALIAS_INDEX)
        } else {
            log::trace!(
                "SysDevicesPciBusDirINode::find name={} -> EntryNotFound",
                name
            );
            Err(FsError::EntryNotFound)
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &pci_device_names())
    }
}

struct SysPciDevicesDirINode;

impl INode for SysPciDevicesDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::BUS_PCI_DEVICES))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        log::trace!("SysPciDevicesDirINode::find name={}", name);
        if name == "." {
            return Ok(Arc::new(SysPciDevicesDirINode));
        }
        if name == ".." {
            return Ok(Arc::new(SysBusPciDirINode));
        }
        let devices = get_pci_devices();
        if let Some(dev) = devices.iter().find(|d| d.name == name) {
            let target = format!("../../../devices/pci0000:00/{}", dev.name);
            log::trace!(
                "SysPciDevicesDirINode::find name={} -> target={}",
                name,
                target
            );
            Ok(Arc::new(Pseudo::new(&target, FileType::SymLink)))
        } else if name == COMPUTE_ALIAS_BDF && compute_alias_needed() {
            Ok(Arc::new(Pseudo::new(
                &format!("../../../devices/pci0000:00/{}", COMPUTE_ALIAS_BDF),
                FileType::SymLink,
            )))
        } else {
            log::trace!("SysPciDevicesDirINode::find name={} -> EntryNotFound", name);
            Err(FsError::EntryNotFound)
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &pci_device_names())
    }
}

struct SysPciDevDirINode {
    index: usize,
    name: String,
    vendor: String,
    device: String,
    class: String,
}

impl SysPciDevDirINode {
    fn ids(&self) -> PciIds {
        PciIds::parse(&self.vendor, &self.device, &self.class)
    }
}

impl INode for SysPciDevDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(if self.index == COMPUTE_ALIAS_INDEX {
            ino::PCI_DEV_COMPUTE_ALIAS
        } else {
            ino::PCI_DEV + self.index
        }))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        log::trace!(
            "SysPciDevDirINode::find name={} self.name={}",
            name,
            self.name
        );
        match name {
            "." => Ok(Arc::new(SysPciDevDirINode {
                index: self.index,
                name: self.name.clone(),
                vendor: self.vendor.clone(),
                device: self.device.clone(),
                class: self.class.clone(),
            })),
            ".." => Ok(Arc::new(SysDevicesPciBusDirINode)),
            "vendor" => Ok(Arc::new(Pseudo::new(
                &format!("{}\n", self.vendor),
                FileType::File,
            ))),
            "device" => Ok(Arc::new(Pseudo::new(
                &format!("{}\n", self.device),
                FileType::File,
            ))),
            "class" => Ok(Arc::new(Pseudo::new(
                &format!("{}\n", self.class),
                FileType::File,
            ))),
            "uevent" => Ok(Arc::new(Pseudo::new(
                &self.ids().uevent(&self.name),
                FileType::File,
            ))),
            "config" => {
                let ids = self.ids();
                let mut cfg = [0u8; 256];

                cfg[0..2].copy_from_slice(&(ids.vendor as u16).to_le_bytes());
                cfg[2..4].copy_from_slice(&(ids.device as u16).to_le_bytes());

                cfg[9] = ids.prog_if();
                cfg[10] = ids.subclass();
                cfg[11] = ids.base_class();

                Ok(Arc::new(Pseudo::new_bytes(cfg.to_vec(), FileType::File)))
            }
            "modalias" => Ok(Arc::new(Pseudo::new(
                &self.ids().modalias(),
                FileType::File,
            ))),
            // libdrm's drmParseSubsystemType() readlink()s `<dev>/subsystem`
            // and takes the basename ("pci") to classify the bus; without it
            // drmGetDevice2() can't determine the device type.
            "subsystem" => Ok(Arc::new(Pseudo::new("../../../bus/pci", FileType::SymLink))),
            "revision" => Ok(Arc::new(Pseudo::new("0x00\n", FileType::File))),
            "subsystem_vendor" => Ok(Arc::new(Pseudo::new("0x0000\n", FileType::File))),
            "subsystem_device" => Ok(Arc::new(Pseudo::new("0x0000\n", FileType::File))),
            // `<dev>/drm/` lists this device's DRM nodes. Only the PCI
            // device that actually backs a DRM node exposes the directory —
            // advertising card0 on every PCI function (host bridge, console
            // GPU, ...) makes libdrm merge the wrong render node.
            "drm" if !drm_nodes_for_pci_index(self.index).is_empty() => {
                Ok(Arc::new(SysDrmDeviceDrmDirINode {
                    pci_index: self.index,
                }))
            }
            // `usb<N>`: the root hub of a bus this function's driver
            // announced, and under it every device on that bus. Linux hangs
            // them here, and `/sys/bus/usb/devices` is symlinks into it.
            _ => match usb::root_hub_dir(&self.name, name) {
                Some(hub) => Ok(hub),
                None => Err(FsError::EntryNotFound),
            },
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        let mut entries: Vec<&str> = vec![
            "vendor",
            "device",
            "class",
            "config",
            "uevent",
            "modalias",
            "subsystem",
            "revision",
            "subsystem_vendor",
            "subsystem_device",
        ];
        if !drm_nodes_for_pci_index(self.index).is_empty() {
            entries.push("drm");
        }
        let hubs = usb::hubs_of(&self.name);
        let mut names: Vec<String> = entries.iter().map(|e| String::from(*e)).collect();
        names.extend(hubs);
        nth_entry(id, &names)
    }
}

#[derive(Clone)]
struct PciDevInfo {
    name: String,
    vendor: String,
    device: String,
    class: String,
}

/// What `/sys/bus/pci/devices` and `/sys/devices/pci0000:00` list: every
/// device on the bus, plus the synthetic function that names a second GPU as
/// a compute device when one is needed.
fn pci_device_names() -> Vec<String> {
    let mut names: Vec<String> = get_pci_devices().iter().map(|d| d.name.clone()).collect();
    if compute_alias_needed() {
        names.push(String::from(COMPUTE_ALIAS_BDF));
    }
    names
}

/// The three numbers a PCI device is identified by, decoded once.
///
/// They reach this tree as the `0x`-prefixed strings `pci_dev_info` wrote,
/// and three different places used to pick them apart again: `config` and
/// `modalias` parsed them, `uevent` trimmed the prefix off and published the
/// text as it stood. So the same decision was written three times and the odd
/// one out disagreed with the others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PciIds {
    vendor: u32,
    device: u32,
    class: u32,
}

impl PciIds {
    fn parse(vendor: &str, device: &str, class: &str) -> Self {
        fn hex(s: &str) -> u32 {
            u32::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(0)
        }
        PciIds {
            vendor: hex(vendor),
            device: hex(device),
            class: hex(class),
        }
    }

    fn base_class(&self) -> u8 {
        (self.class >> 16) as u8
    }

    fn subclass(&self) -> u8 {
        (self.class >> 8) as u8
    }

    fn prog_if(&self) -> u8 {
        self.class as u8
    }

    /// What Linux's `modalias_show()` writes, **in upper case**.
    ///
    /// `file2alias` builds every `pci:v...` pattern in `modules.alias` with
    /// `%02X`, and `kmod` matches the two with `fnmatch`, which respects case.
    /// So a lower-case modalias matched nothing for any device whose ids carry
    /// a hex letter -- `10de` (NVIDIA) and `8086` are the two on this desk, and
    /// the first of them is all letters.
    fn modalias(&self) -> String {
        format!(
            "pci:v{:08X}d{:08X}sv{:08X}sd{:08X}bc{:02X}sc{:02X}i{:02X}\n",
            self.vendor,
            self.device,
            0,
            0,
            self.base_class(),
            self.subclass(),
            self.prog_if()
        )
    }

    /// What Linux's `pci_uevent()` adds to the environment, same case and same
    /// widths -- `%04X`, so a class of `0x030000` prints as five digits, not
    /// six. The `MODALIAS=` line was missing altogether, and it is the one
    /// systemd-udevd's `kmod` builtin reads; the `modalias` file beside it is
    /// for a human with `cat`.
    fn uevent(&self, slot: &str) -> String {
        format!(
            "PCI_CLASS={:04X}\nPCI_ID={:04X}:{:04X}\nPCI_SUBSYS_ID={:04X}:{:04X}\nPCI_SLOT_NAME={}\nMODALIAS={}",
            self.class,
            self.vendor,
            self.device,
            0,
            0,
            slot,
            self.modalias()
        )
    }
}

/// The driver that serves `/dev/dri/card0`'s ioctls, which is the card
/// `/sys/class/drm/card0` has to describe.
///
/// The node table's head, or the primary driver when there is no table -- the
/// pre-table rule the whole DRM core keeps, and the shape a framebuffer-only
/// box is in. Asking by minor rather than for "the primary" is the point: the
/// two were the same card until `card0` became the card the panel goes through
/// (see `devfs::drm::build_gpu_nodes`), and nothing here should have to know
/// which.
fn card0_driver() -> Option<Arc<dyn zcore_drivers::scheme::DrmScheme>> {
    crate::fs::devfs::drm::driver_for_minor(0).or_else(crate::fs::devfs::drm::get_primary_driver)
}

fn display_pci_index() -> Option<usize> {
    let devs = get_pci_devices();
    // With the nouveau uAPI enabled there is a real NVIDIA GPU the driver bound
    // to, and the DRM node (card0/renderD128) MUST back onto that GPU: its
    // sysfs `device` symlink, `vendor`, `config` etc. are what libdrm reads to
    // identify the device. The plain "first display-class device" scan below is
    // wrong on any board that also carries an integrated GPU — the iGPU usually
    // enumerates first, so sysfs would report the iGPU's 0x8086/0x1002 vendor
    // for our render node. NVK filters candidate DRM devices by PCI vendor
    // 0x10de *before* opening them (it never reaches nouveau_ws_device_new, so
    // not one nouveau ioctl is issued); a non-NVIDIA vendor there makes NVK skip
    // the node entirely and vkEnumeratePhysicalDevices returns 0 GPUs. Prefer
    // the NVIDIA display-class device so the render node advertises the RTX.
    // The node's identity must describe the SAME GPU that serves its ioctls.
    // On a multi-GPU box those can disagree: this function used to pick the
    // first display-class device in PCI scan order. libdrm feeds NVK the sysfs
    // side (bus info from uevent's PCI_SLOT_NAME, ids from `config`) while
    // every GETPARAM/NVIF answer comes from the driver side, so a mismatch
    // reports one card's PCI id with another card's VRAM size and topology.
    // (Mesa does assert the two device_ids agree, but Alpine builds with
    // `-Db_ndebug=true`, so that check is compiled out and the inconsistency
    // is silent.)
    //
    // So the card is asked for by MINOR: `card0_driver()` is whoever serves
    // minor 0, which is the node table's head and only the primary driver on a
    // box with no table. It used to ask `get_primary_driver()` directly, and
    // that was the same card right up until `card0` stopped being the primary
    // -- after which sysfs would have reported the headless card's PCI id for
    // the node the compositor opens, which is the silent mismatch this comment
    // is about.
    //
    // Match on the BDF NUMBERS, never on the driver's display name: names
    // render the bus in DECIMAL ("nvidia-gpu-101:0.0") while sysfs paths use
    // HEX ("0000:65:00.0").
    if let Some((_dom, bus, dev, func)) = card0_driver().and_then(|d| d.pci_bdf()) {
        let want = alloc::format!("0000:{:02x}:{:02x}.{:x}", bus, dev, func);
        if let Some(idx) = devs.iter().position(|d| d.name == want) {
            return Some(idx);
        }
        log::warn!(
            "[drm] the driver serving card0 reports PCI {} but the sysfs PCI scan has no such \
             device -- falling back to scan order",
            want
        );
    }
    if zcore_drivers::display::nouveau_uapi_enabled() {
        if let Some(idx) = devs
            .iter()
            .position(|d| d.class.starts_with("0x03") && d.vendor == "0x10de")
        {
            return Some(idx);
        }
    }
    devs.iter()
        .position(|d| d.class.starts_with("0x03"))
        .or_else(|| (!devs.is_empty()).then_some(0))
}

/// Whether `/sys/class/drm/card0` should be exposed, and which PCI device (if
/// any) backs it. card0 exists whenever `/dev/dri/card0` does — i.e. there is a
/// real PCI GPU, a registered framebuffer display (UEFI GOP has no PCI GPU
/// node), or a DRM driver. The PCI index is best-effort, used only for the
/// `device`/`modalias` attributes.
fn drm_card0_pci_index() -> Option<usize> {
    if let Some(idx) = display_pci_index() {
        return Some(idx);
    }
    let have_fb =
        drivers::all_display().first().is_some() || !drivers::all_drm().as_vec().is_empty();
    have_fb.then_some(0)
}

fn pci_index_for_bdf(bus: u8, dev: u8, func: u8) -> Option<usize> {
    let want = alloc::format!("0000:{:02x}:{:02x}.{:x}", bus, dev, func);
    get_pci_devices().iter().position(|d| d.name == want)
}

/// Sentinel PCI sysfs index for the compute-only DRM nodes when they would
/// otherwise share the compute GPU's BDF with card0/renderD128.
///
/// libdrm's `drmGetDevices2` merges every `/dev/dri/card*` + `renderD*` with
/// the same PCI businfo into one `drmDevice`, last node of each type wins.
/// card1/renderD129 are named `eclipse-compute` so Mesa/NVK skip them; if they
/// share the compute GPU's BDF with card0, that last-wins pass replaces
/// renderD128 (nouveau) with renderD129 and wlroots GLES2 dies with
/// `Failed to get DRM device: No such device` / `Failed to create GBM device`.
/// A distinct fake BDF keeps the pairs as two drmDevices. NVK filters the
/// alias by vendor `0x0000`.
///
/// This used to end "do not point card0 at the console GPU", which 26-oct
/// reversed: `card0` is now exactly the console GPU, because with no udevd the
/// session opens that node by name and so it has to be one that can scan out
/// (`devfs::drm::get_display_driver`). The alias is unaffected either way --
/// it exists for a node that would SHARE card0's PCI device, and two real
/// cards never do.
///
/// The alias is NOT a display controller. libdrm only needs its `config`
/// (vendor/device/revision) and the `subsystem` link; it never reads the PCI
/// class. But userspace GPU inventories do: `fastfetch`, `lspci`-style tools
/// and anything walking `/sys/bus/pci/devices` count every base-class `0x03`
/// entry as a GPU, and with the alias advertised as `0x038000` a 2-GPU board
/// showed a third "Unknown Device 0000". Base class `0x12` ("Processing
/// accelerators") describes a compute-only node honestly and is skipped by
/// every GPU enumerator.
const COMPUTE_ALIAS_INDEX: usize = usize::MAX;
const COMPUTE_ALIAS_BDF: &str = "0000:ee:00.0";
const COMPUTE_ALIAS_CLASS: &str = "0x120000";

/// Whether the fake PCI device has to appear in `/sys/bus/pci/devices`.
///
/// Derived from the node table rather than recomputed: it must be true
/// exactly when some node's `device` symlink points at the alias, or that
/// symlink dangles and libdrm fails to identify the node. Asking
/// [`drm_nodes_for_pci_index`] is the same question the symlinks answer.
fn compute_alias_needed() -> bool {
    !drm_nodes_for_pci_index(COMPUTE_ALIAS_INDEX).is_empty()
}

fn pci_bdf_name(index: usize) -> Option<String> {
    if index == COMPUTE_ALIAS_INDEX {
        return Some(COMPUTE_ALIAS_BDF.into());
    }
    get_pci_devices().get(index).map(|d| d.name.clone())
}

fn pci_dev_inode(index: usize) -> Result<Arc<dyn INode>> {
    if index == COMPUTE_ALIAS_INDEX {
        return Ok(Arc::new(SysPciDevDirINode {
            index: COMPUTE_ALIAS_INDEX,
            name: COMPUTE_ALIAS_BDF.into(),
            vendor: "0x0000".into(),
            device: "0x0000".into(),
            class: COMPUTE_ALIAS_CLASS.into(),
        }));
    }
    let devices = get_pci_devices();
    let dev = devices.get(index).ok_or(FsError::EntryNotFound)?;
    Ok(Arc::new(SysPciDevDirINode {
        index,
        name: dev.name.clone(),
        vendor: dev.vendor.clone(),
        device: dev.device.clone(),
        class: dev.class.clone(),
    }))
}

/// Parse a DRM node name back into its minor: `card{n}` -> n, `renderD{n}`
/// -> n. Anything else is not a DRM node.
///
/// Accepts a name only if it is the one [`crate::fs::devfs::drm::node_name`]
/// would produce for that minor, so a lookup of `card007` or `renderD0129`
/// does not silently resolve to a node that is not spelled that way anywhere
/// else in the tree.
fn drm_minor_from_name(name: &str) -> Option<u32> {
    let digits = name
        .strip_prefix("renderD")
        .or_else(|| name.strip_prefix("card"))?;
    let minor = digits.parse::<u32>().ok()?;
    (crate::fs::devfs::drm::node_name(minor) == name).then_some(minor)
}

/// The sysfs PCI index that backs a DRM node, or `None` when that minor has
/// no node.
///
/// `card0`/`renderD128` keep their own resolution ([`drm_card0_pci_index`],
/// which prefers the BDF of the driver serving minor 0 ([`card0_driver`]) and
/// falls back to the display-class scan), because that is the node whose
/// identity NVK filters on. Every other
/// node resolves through the `/dev/dri` table, so a node's sysfs identity and
/// the GPU serving its ioctls can no longer name different cards.
fn drm_node_pci_index(minor: u32) -> Option<usize> {
    if minor == 0 || minor == crate::fs::devfs::drm::RENDER_MINOR_BASE {
        return drm_card0_pci_index();
    }
    let driver = crate::fs::devfs::drm::driver_for_minor(minor)?;
    let (_, bus, dev, func) = driver.pci_bdf()?;
    let idx = pci_index_for_bdf(bus, dev, func)?;
    // Only a node that would share card0's PCI device needs the alias; the
    // GPUs at index 2 and up are distinct cards with distinct BDFs, so they
    // keep their real one and libdrm sees them as separate devices already.
    if drm_card0_pci_index() == Some(idx) {
        Some(COMPUTE_ALIAS_INDEX)
    } else {
        Some(idx)
    }
}

/// The bus id `GET_UNIQUE` reports for a DRM node once `SET_VERSION` has
/// set it: `pci:DDDD:BB:SS.F` of the PCI device the node's sysfs `device`
/// symlink names (`drm_pci_set_busid`), so the two agree, which is what
/// Xorg's platform bus relies on (`platform_find_pci_info` parses this
/// string to find the node's `pci_device`, and a node it cannot parse is
/// never the primary GPU). `None` for a minor with no node.
pub(crate) fn drm_node_busid(minor: u32) -> Option<String> {
    let name = pci_bdf_name(drm_node_pci_index(minor)?)?;
    Some(alloc::format!("pci:{}", name))
}

/// The DRM node minors whose sysfs identity lives under this PCI device, in
/// `card` then `renderD` order per GPU.
///
/// This replaces a fixed `Primary` / `ComputeOnly` role: with N cards a PCI
/// device is simply whichever node pairs resolve onto it.
///
/// Enumerated from [`drm_class_entries`], NOT from the `/dev/dri` GPU table.
/// The table is built from the registered DRM drivers, and `card0` exists
/// without one: a UEFI GOP framebuffer has a display but no DRM driver and no
/// PCI GPU node, which is the ordinary QEMU case and the software-KMS path
/// labwc drives. Reading the table here made `/sys/devices/pci.../drm`
/// disappear on exactly those machines, which dangles the
/// `/sys/class/drm/card0` symlink, so `drmGetDevices2` identifies no device
/// and the compositor finds no card to open -- a desktop that never appears.
/// [`drm_class_entries`] already treats `card0`/`renderD128` as existing
/// whenever [`drm_card0_pci_index`] resolves, which is the pre-table rule.
fn drm_nodes_for_pci_index(pci_index: usize) -> Vec<u32> {
    drm_class_entries()
        .into_iter()
        .filter(|m| drm_node_pci_index(*m) == Some(pci_index))
        .collect()
}

/// The DRM minors that have a sysfs node, in listing order: `card0`,
/// `renderD128`, then each further GPU's `card{n}` and `renderD{128+n}`.
///
/// `/sys/class/drm` and `/sys/dev/char` both enumerate from this, so the two
/// listings cannot go out of step, and neither can drift from `/dev/dri`.
/// `card0` and `renderD128` are listed whenever [`drm_card0_pci_index`]
/// resolves, with no GPU table involved: `/dev/dri/card0` is created on the
/// same condition (a display OR a DRM driver), so a framebuffer-only machine
/// has the node and must have its sysfs identity too.
fn drm_class_entries() -> Vec<u32> {
    if drm_card0_pci_index().is_none() {
        return Vec::new();
    }
    let mut out = vec![0, crate::fs::devfs::drm::RENDER_MINOR_BASE];
    for node in crate::fs::devfs::drm::gpu_nodes().iter().skip(1) {
        if drm_node_pci_index(node.card_minor()).is_some() {
            out.push(node.card_minor());
            out.push(node.render_minor());
        }
    }
    out
}

/// The sysfs inode for a DRM node, as a symlink into `/sys/devices` when the
/// PCI device has a BDF name (what libudev insists on) and as the node
/// directory itself otherwise.
fn drm_node_inode(minor: u32) -> Result<Arc<dyn INode>> {
    let idx = drm_node_pci_index(minor).ok_or(FsError::EntryNotFound)?;
    match pci_bdf_name(idx) {
        Some(bdf) => Ok(drm_devices_symlink(
            &crate::fs::devfs::drm::node_name(minor),
            &bdf,
        )),
        None => Ok(Arc::new(SysDrmNodeINode::new(idx, minor))),
    }
}

/// Linux: `/sys/class/drm/card0` and `/sys/dev/char/226:0` are symlinks into
/// `/sys/devices/pci.../drm/card0`. libudev's `udev_device_new_from_devnum`
/// rejects a syspath that is not under `/sys/devices` (`ENODEV`) — the exact
/// wlroots `Failed to get DRM device: No such device` on GLES2/EGL.
fn drm_devices_symlink(devname: &str, bdf: &str) -> Arc<dyn INode> {
    Arc::new(Pseudo::new(
        &format!("../../devices/pci0000:00/{}/drm/{}", bdf, devname),
        FileType::SymLink,
    ))
}

/// One-shot boot diagnostic, only meaningful with the nouveau uAPI enabled:
/// dump the PCI inventory and which device the DRM render node backs onto.
/// On real hardware this is the fastest way to catch the render node pointing
/// at the wrong GPU (e.g. an integrated GPU winning the display-class scan),
/// which makes NVK's PCI-vendor filter skip our node before any nouveau ioctl.
/// Logged at `warn` so it survives the default boot log level.
pub(crate) fn log_drm_pci_backing() {
    let devs = get_pci_devices();
    // klog_info!, not log::warn!: real-hardware builds default to LOG=error,
    // which drops warn -- and this whole diagnostic is only reachable on the
    // opt-in nouveau experiment anyway, so make it survive the quiet level the
    // same way the "graphics: drm[N]" inventory line does.
    for (i, d) in devs.iter().enumerate() {
        kernel_hal::klog_info!(
            "[drm-probe] PCI[{}] {} vendor={} class={}",
            i,
            d.name,
            d.vendor,
            d.class
        );
    }
    // Print the ioctl target next to the sysfs identity: on a multi-GPU box
    // these must name the SAME card, and that is exactly what a single boot
    // log can now confirm.
    match card0_driver() {
        Some(d) => kernel_hal::klog_info!(
            "[drm-probe] ioctl target (the driver serving card0) = {:?} pci_bdf={:x?} \
             console_gpu={}",
            d.name(),
            d.pci_bdf(),
            d.is_console_gpu()
        ),
        None => kernel_hal::klog_info!("[drm-probe] no DRM driver serving card0"),
    }
    let idx = drm_card0_pci_index();
    match idx.and_then(|i| devs.get(i)) {
        Some(d) => kernel_hal::klog_info!(
            "[drm-probe] render node backed by PCI[{:?}] {} vendor={} (NVK requires vendor=0x10de)",
            idx,
            d.name,
            d.vendor
        ),
        None => {
            kernel_hal::klog_info!("[drm-probe] render node has NO PCI backing (idx={:?})", idx)
        }
    }
    // One line per compute-only node pair: which sysfs PCI device backs it,
    // and whether that is the fake BDF that keeps libdrm from merging it into
    // card0's device. With three or more cards there is more than one pair, so
    // this enumerates rather than describing "the" compute node.
    for node in crate::fs::devfs::drm::gpu_nodes().iter().skip(1) {
        let Some(idx) = drm_node_pci_index(node.card_minor()) else {
            kernel_hal::klog_info!(
                "[drm-probe] {} / {} have NO sysfs PCI backing -- libdrm cannot identify them",
                crate::fs::devfs::drm::node_name(node.card_minor()),
                crate::fs::devfs::drm::node_name(node.render_minor()),
            );
            continue;
        };
        kernel_hal::klog_info!(
            "[drm-probe] compute-only nodes {} / {} sysfs PCI index={:?} bdf={} (alias={} so they do not merge with card0)",
            crate::fs::devfs::drm::node_name(node.card_minor()),
            crate::fs::devfs::drm::node_name(node.render_minor()),
            idx,
            pci_bdf_name(idx).unwrap_or_else(|| "<none>".into()),
            idx == COMPUTE_ALIAS_INDEX
        );
    }
    // Actively resolve the EXACT sysfs chain libdrm's drmGetDevices2 walks, so
    // one boot tells us whether it resolves at runtime and what it reports --
    // no userspace probe needed. A dangling `device` symlink (the PCI scan
    // missed the GPU) or a vendor != 0x10de is what makes NVK skip the node
    // before it issues a single ioctl.
    fn read_small(n: &Arc<dyn INode>) -> String {
        let mut b = [0u8; 64];
        match n.read_at(0, &mut b) {
            Ok(l) => String::from_utf8_lossy(&b[..l]).trim().into(),
            Err(_) => "<read-err>".into(),
        }
    }
    match SYS_ROOT.lookup_follow("dev/char/226:128/device", 40) {
        Ok(pcidir) => {
            let vendor = pcidir
                .find("vendor")
                .map(|n| read_small(&n))
                .unwrap_or_else(|_| "<no-vendor>".into());
            let subsystem = pcidir
                .find("subsystem")
                .map(|n| read_small(&n))
                .unwrap_or_else(|_| "<no-subsystem>".into());
            kernel_hal::klog_info!(
                "[drm-probe] sysfs chain resolves: renderD128/device -> vendor={} subsystem={} (libdrm CAN identify the node; needs vendor=0x10de + subsystem .../bus/pci)",
                vendor,
                subsystem
            );
        }
        Err(e) => kernel_hal::klog_info!(
            "[drm-probe] sysfs chain BROKEN: /sys/dev/char/226:128/device does not resolve ({:?}) -- libdrm cannot read vendor/subsystem, so NVK skips the node",
            e
        ),
    }
}

fn list_net_ifnames() -> Vec<String> {
    let ifaces = get_net_device();
    if ifaces.is_empty() {
        vec!["lo".into()]
    } else {
        ifaces.iter().map(|i| i.get_ifname()).collect()
    }
}

struct SysClassDrmDirINode;

impl INode for SysClassDrmDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::CLASS_DRM))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysClassDrmDirINode)),
            ".." => Ok(Arc::new(SysClassINode)),
            _ => drm_node_inode(drm_minor_from_name(name).ok_or(FsError::EntryNotFound)?),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        if drm_card0_pci_index().is_none() {
            return nth_entry(id, &[] as &[&str]);
        }
        // card0, renderD128, then each further GPU's pair -- the same order
        // and the same set as `/dev/dri`, because both read one table.
        let names: Vec<String> = drm_class_entries()
            .iter()
            .map(|m| crate::fs::devfs::drm::node_name(*m))
            .collect();
        nth_entry(id, &names)
    }
}

/// A DRM device node in sysfs: a primary node `card{n}` or a render node
/// `renderD{128+n}`. Both of a GPU's nodes share its backing PCI device.
struct SysDrmNodeINode {
    pci_index: usize,
    minor: u32,
}

impl SysDrmNodeINode {
    fn new(pci_index: usize, minor: u32) -> Self {
        Self { pci_index, minor }
    }
    /// `dri/<devname>`, derived from the minor rather than carried alongside
    /// it: a name and a minor stored separately are two things that can
    /// disagree, and `uevent`'s DEVNAME is exactly where that would be
    /// invisible.
    fn devname(&self) -> String {
        crate::fs::devfs::drm::node_name(self.minor)
    }
    fn entries() -> [&'static str; 4] {
        ["dev", "uevent", "device", "subsystem"]
    }
}

impl INode for SysDrmNodeINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::DRM_NODE + self.minor as usize))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysDrmNodeINode::new(self.pci_index, self.minor))),
            // Canonical node lives at /sys/devices/pci0000:00/<BDF>/drm/<name>.
            // Parent walks (libdrm/udev) must see the BDF-named PCI directory.
            ".." => Ok(Arc::new(SysDrmDeviceDrmDirINode {
                pci_index: self.pci_index,
            })),
            // libdrm/libudev read `dev` (major:minor) and `uevent`
            // (DEVNAME/MAJOR/MINOR). DRM major is 226.
            "dev" => Ok(Arc::new(Pseudo::new(
                &format!("226:{}\n", self.minor),
                FileType::File,
            ))),
            "uevent" => Ok(Arc::new(Pseudo::new(
                &format!(
                    "MAJOR=226\nMINOR={}\nDEVNAME=dri/{}\n",
                    self.minor,
                    self.devname()
                ),
                FileType::File,
            ))),
            // From .../pci0000:00/<BDF>/drm/card0, five `..` reach /sys.
            "subsystem" => Ok(Arc::new(Pseudo::new(
                "../../../../../class/drm",
                FileType::SymLink,
            ))),
            // `<card>/device` must resolve (via realpath) to a PCI-BDF-named
            // directory so libdrm's drmGetDevice2() can parse the bus info —
            // otherwise Mesa/wlroots fail with "failed to retrieve device
            // information" / "Failed to get DRM device".
            "device" => {
                let bdf = pci_bdf_name(self.pci_index).ok_or(FsError::EntryNotFound)?;
                Ok(Arc::new(Pseudo::new(
                    &format!("../../../{}", bdf),
                    FileType::SymLink,
                )))
            }
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &Self::entries())
    }
}

/// `<pci-dev>/drm/` — lists this device's DRM nodes. libdrm's
/// `drmGetRenderDeviceNameFromFd()` scans it for the `renderD*` entry.
/// Primary (card0/renderD128) and compute-only (card1/renderD129) never
/// share this directory: if they did, libdrm would last-wins the render
/// node onto eclipse-compute and GBM/EGL would fail.
struct SysDrmDeviceDrmDirINode {
    pci_index: usize,
}

impl INode for SysDrmDeviceDrmDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(if self.pci_index == COMPUTE_ALIAS_INDEX {
            ino::DRM_DIR_COMPUTE_ALIAS
        } else {
            ino::DRM_DIR + self.pci_index
        }))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysDrmDeviceDrmDirINode {
                pci_index: self.pci_index,
            })),
            ".." => pci_dev_inode(self.pci_index),
            _ => {
                let minor = drm_minor_from_name(name).ok_or(FsError::EntryNotFound)?;
                if drm_node_pci_index(minor) != Some(self.pci_index) {
                    return Err(FsError::EntryNotFound);
                }
                Ok(Arc::new(SysDrmNodeINode::new(self.pci_index, minor)))
            }
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        let names: Vec<String> = drm_nodes_for_pci_index(self.pci_index)
            .iter()
            .map(|m| crate::fs::devfs::drm::node_name(*m))
            .collect();
        nth_entry(id, &names)
    }
}

// ---------------------------------------------------------------------------
// `/sys/dev/char/<major>:<minor>` — the reverse map from a device number to its
// sysfs node. libdrm's drmGetDeviceNameFromFd2() fstat()s the card fd and reads
// `/sys/dev/char/226:0/uevent` for DEVNAME; without this it fails with ENOENT
// ("drmGetDeviceNameFromFd2() failed: No such file or directory") and wlroots
// cannot create the DRM backend. We map the relevant device numbers onto the
// existing class nodes (which already carry uevent/dev/subsystem).
// ---------------------------------------------------------------------------

struct SysDevDirINode;

impl INode for SysDevDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::DEV))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysDevDirINode)),
            ".." => Ok(Arc::new(SysRootINode)),
            "char" => Ok(Arc::new(SysDevCharDirINode)),
            "block" => Ok(Arc::new(loopdev::SysDevBlockDir)),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &["block", "char"])
    }
}

struct SysDevCharDirINode;

impl INode for SysDevCharDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::DEV_CHAR))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        if name == "." {
            return Ok(Arc::new(SysDevCharDirINode));
        }
        if name == ".." {
            return Ok(Arc::new(SysDevDirINode));
        }
        // DRM nodes: Linux makes these *symlinks* into
        // `/sys/devices/pci.../drm/<name>` so realpath() lands under
        // `/sys/devices` (libudev requires that; a directory here yields
        // ENODEV from drmGetDevice2). A compute node that would otherwise
        // share card0's PCI device gets a distinct alias BDF instead, so
        // libdrm does not merge the two pairs into one device.
        //
        // Every DRM minor with a node resolves here, not just the four that
        // used to be spelled out, so a third GPU's `226:2` / `226:130` is
        // reachable the same way.
        if let Some(minor) = name
            .strip_prefix("226:")
            .and_then(|m| m.parse::<u32>().ok())
        {
            if drm_node_pci_index(minor).is_some() {
                return drm_node_inode(minor);
            }
        }
        // evdev: 13:<64+N> -> a *symlink* to /sys/class/input/eventN.
        //
        // libinput's evdev_device_have_same_syspath() builds a udev device from
        // the opened fd's device number (reading this `/sys/dev/char/13:N`
        // path) and compares its canonical syspath to the syspath of the
        // enumerated device (`/sys/class/input/eventN`). If they differ it
        // closes the fd with no ioctl and rejects the device. Returning the
        // SysInputEventINode directory here gave the canonical path
        // `/sys/dev/char/13:N`, which never equals `/sys/class/input/eventN`,
        // so every input device was rejected. A symlink makes realpath() of
        // both resolve to the same `/sys/class/input/eventN`.
        if let Some(rest) = name.strip_prefix("13:") {
            if let Ok(minor) = rest.parse::<usize>() {
                if minor >= EVDEV_EVENT_MINOR_BASE {
                    let id = minor - EVDEV_EVENT_MINOR_BASE;
                    if input_event_ids().contains(&id) {
                        return Ok(Arc::new(Pseudo::new(
                            &format!("../../class/input/event{}", id),
                            FileType::SymLink,
                        )));
                    }
                }
            }
        }
        Err(FsError::EntryNotFound)
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        // Every DRM node first, in the same order `/sys/class/drm` lists them
        // (226:0, 226:128, then each further GPU's pair), then evdev 13:64..
        let mut names: Vec<String> = drm_class_entries()
            .iter()
            .map(|minor| format!("226:{}", minor))
            .collect();
        for ev in input_event_ids() {
            names.push(format!("13:{}", EVDEV_EVENT_MINOR_BASE + ev));
        }
        nth_entry(id, &names)
    }
}

// ---------------------------------------------------------------------------
// `/sys/class/input` — make evdev nodes discoverable by libinput's udev
// backend (used by wlroots/labwc). Linux's evdev nodes are major 13, with the
// event devices at minor 64+. libinput's udev backend ignores a device unless
// it carries the `ID_INPUT*` properties that udevd's `input_id` builtin would
// normally add; we synthesize those into the `uevent` file (libudev exposes
// uevent keys as device properties), so input works without a running udevd.
// ---------------------------------------------------------------------------

const EVDEV_MAJOR: usize = 13;
const EVDEV_EVENT_MINOR_BASE: usize = 64;

/// Number of input event devices (one `eventN` per registered input device),
/// matching the `/dev/input/eventN` numbering in `create_root_fs`.
fn input_event_count() -> usize {
    drivers::all_input().as_vec().len()
}

/// The `N` of every `/dev/input/eventN` there is: the kernel's own input
/// devices, `0..`[`input_event_count`], then those processes serve.
fn input_event_ids() -> Vec<usize> {
    let mut ids: Vec<usize> = (0..input_event_count()).collect();
    for id in crate::fs::devfs::served::input::ids() {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

/// `ID_INPUT*` udev properties for input device `id`, derived from its evdev
/// capability bitmaps (the same classification udev's `input_id` performs).
fn input_id_props(id: usize) -> String {
    use kernel_hal::drivers::prelude::CapabilityType;
    let devs = drivers::all_input().as_vec();
    let Some(dev) = devs.get(id) else {
        // One a process serves, when it is.
        return match crate::fs::devfs::served::input::caps(id) {
            Some(caps) => input_class_props(&|c| caps.has_key(c), &|c| caps.has_rel(c), &|c| {
                caps.has_abs(c)
            }),
            None => String::from("ID_INPUT=1\n"),
        };
    };
    let key = dev.capability(CapabilityType::Key);
    let rel = dev.capability(CapabilityType::RelAxis);
    let abs = dev.capability(CapabilityType::AbsAxis);
    input_class_props(&|c| key.contains(c), &|c| rel.contains(c), &|c| {
        abs.contains(c)
    })
}

/// The `ID_INPUT*` properties of a device whose evdev bitmaps say which
/// keys (`key`), relative axes (`rel`) and absolute axes (`abs`) it has.
pub(crate) fn input_class_props(
    key: &dyn Fn(u16) -> bool,
    rel: &dyn Fn(u16) -> bool,
    abs: &dyn Fn(u16) -> bool,
) -> String {
    // Linux input-event-codes: REL_X=0 REL_Y=1; BTN_LEFT=0x110 BTN_TOUCH=0x14a;
    // KEY_ESC=1; ABS_X/Y=0/1. Keep in sync with the synthetic /run/udev/data
    // writer in `create_root_fs` — libudev reads both uevent props and the db.
    let has_rel_xy = rel(0) && rel(1);
    let has_abs_xy = abs(0) && abs(1);
    let has_btn_left = key(0x110);
    let has_tool_pen = key(0x140); // BTN_TOOL_PEN
    let is_keyboard = key(1); // KEY_ESC (do not also require KEY_SPACE)
    let is_touch = has_abs_xy && key(0x14a) && !has_tool_pen;
    // QEMU's `usb-tablet` is an *absolute mouse* (ABS_X/Y + BTN_LEFT, no stylus).
    // Real tablets advertise BTN_TOOL_PEN (0x140); only those get ID_INPUT_TABLET.
    let is_tablet = has_abs_xy && has_tool_pen;
    let is_mouse = has_rel_xy || (has_btn_left && has_abs_xy && !is_tablet && !is_touch);

    let mut s = String::from("ID_INPUT=1\nID_SEAT=seat0\n");
    if is_keyboard {
        s.push_str("ID_INPUT_KEYBOARD=1\nID_INPUT_KEY=1\n");
    }
    if is_tablet {
        s.push_str("ID_INPUT_TABLET=1\n");
    }
    if is_mouse {
        s.push_str("ID_INPUT_MOUSE=1\n");
    }
    if is_touch {
        s.push_str("ID_INPUT_TOUCHSCREEN=1\n");
    }
    // Any key at all makes a key device, whatever else the device is: udev's
    // `input_id` `test_key()` sets `ID_INPUT_KEY` for a key below `BTN_MISC`
    // or in `KEY_OK..BTN_TRIGGER_HAPPY`, independently of the other tags.
    // libinput ignores a device with no `ID_INPUT_*` capability, so without
    // this the Power Button, the lid and sleep buttons and a keyboard's
    // Consumer Control interface (volume and media keys) did nothing. The
    // fallback this replaces tested `KEY_ESC` again, which `is_keyboard` had
    // already claimed, so it could never fire.
    if !is_keyboard && has_any_key(key) {
        s.push_str("ID_INPUT_KEY=1\n");
    }
    s
}

/// systemd `udev-builtin-input_id.c` `test_key()`: any key code below
/// `BTN_MISC` (0x100), or from `KEY_OK` (0x160) to below `BTN_TRIGGER_HAPPY`
/// (0x2c0). The buttons in between are a mouse's or a joystick's, not keys.
fn has_any_key(key: &dyn Fn(u16) -> bool) -> bool {
    (1..0x100).any(key) || (0x160..0x2c0).any(key)
}

struct SysClassInputDirINode;

impl INode for SysClassInputDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::CLASS_INPUT))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysClassInputDirINode)),
            ".." => Ok(Arc::new(SysClassINode)),
            _ => {
                if let Some(id) = name
                    .strip_prefix("event")
                    .and_then(|n| n.parse::<usize>().ok())
                {
                    if input_event_ids().contains(&id) {
                        return Ok(Arc::new(SysInputEventINode { id }));
                    }
                }
                Err(FsError::EntryNotFound)
            }
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        let names: Vec<String> = input_event_ids()
            .into_iter()
            .map(|i| format!("event{}", i))
            .collect();
        nth_entry(id, &names)
    }
}

struct SysInputEventINode {
    id: usize,
}

impl SysInputEventINode {
    fn entries() -> [&'static str; 3] {
        ["dev", "uevent", "subsystem"]
    }
}

impl INode for SysInputEventINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::INPUT_EVENT + self.id))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        let minor = EVDEV_EVENT_MINOR_BASE + self.id;
        match name {
            "." => Ok(Arc::new(SysInputEventINode { id: self.id })),
            ".." => Ok(Arc::new(SysClassInputDirINode)),
            "dev" => Ok(Arc::new(Pseudo::new(
                &format!("{}:{}\n", EVDEV_MAJOR, minor),
                FileType::File,
            ))),
            "uevent" => {
                let content = format!(
                    "MAJOR={}\nMINOR={}\nDEVNAME=input/event{}\n{}",
                    EVDEV_MAJOR,
                    minor,
                    self.id,
                    input_id_props(self.id),
                );
                Ok(Arc::new(Pseudo::new(&content, FileType::File)))
            }
            "subsystem" => Ok(Arc::new(Pseudo::new(
                "../../../class/input",
                FileType::SymLink,
            ))),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &Self::entries())
    }
}

struct SysClassNetDirINode;

impl INode for SysClassNetDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::CLASS_NET))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysClassNetDirINode)),
            ".." => Ok(Arc::new(SysClassINode)),
            name => {
                if list_net_ifnames().iter().any(|n| n.as_str() == name) {
                    Ok(Arc::new(SysNetIfaceINode { name: name.into() }))
                } else {
                    Err(FsError::EntryNotFound)
                }
            }
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &list_net_ifnames())
    }
}

/// Which of the two link files [`NetLinkAttrINode`] is.
#[derive(Clone, Copy)]
enum NetLinkAttr {
    Operstate,
    Carrier,
}

/// `/sys/class/net/<if>/operstate` and `.../carrier`, answered when they are
/// READ and not when they are looked up.
///
/// A [`Pseudo`] freezes its text at `find` time, so a program that opens one
/// of these once and polls it --- which is exactly how a cable is watched ---
/// would read the same answer for ever. `ThermalAttrINode` above is the same
/// shape for the same reason.
struct NetLinkAttrINode {
    name: String,
    attr: NetLinkAttr,
}

impl NetLinkAttrINode {
    fn value(&self) -> String {
        // The loopback has no carrier of its own: Linux reports `unknown` for
        // its `operstate` and 1 for its `carrier`.
        let loopback = self.name == "lo" || self.name == "loopback";
        let carrier = loopback || net_iface_carrier(&self.name);
        let text = match (self.attr, loopback, carrier) {
            (NetLinkAttr::Carrier, _, true) => "1",
            (NetLinkAttr::Carrier, _, false) => "0",
            (NetLinkAttr::Operstate, true, _) => "unknown",
            (NetLinkAttr::Operstate, false, true) => "up",
            (NetLinkAttr::Operstate, false, false) => "down",
        };
        alloc::format!("{text}\n")
    }
}

impl INode for NetLinkAttrINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let content = self.value();
        let bytes = content.as_bytes();
        if offset >= bytes.len() {
            return Ok(0);
        }
        let len = (bytes.len() - offset).min(buf.len());
        buf[..len].copy_from_slice(&bytes[offset..offset + len]);
        Ok(len)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(Metadata {
            dev: SYSFS_DEV,
            inode: 0,
            size: self.value().len(),
            blk_size: 0,
            blocks: 0,
            atime: Timespec { sec: 0, nsec: 0 },
            mtime: Timespec { sec: 0, nsec: 0 },
            ctime: Timespec { sec: 0, nsec: 0 },
            type_: FileType::File,
            mode: 0o444,
            nlinks: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
        })
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
}

/// Whether `name` has carrier, as its driver reports it.
///
/// `operstate` and `carrier` used to be the fixed strings `up` and `1` for
/// every interface that was not the loopback, so a NIC with no cable in it
/// read exactly like a working one: lunarnet's panel said "conectada" and
/// `ifconfig` said `RUNNING` whatever the PHY thought. An interface that is
/// not in the list keeps the old answer, so a name sysfs knows and the netdev
/// registry does not is not reported as unplugged.
fn net_iface_carrier(name: &str) -> bool {
    get_net_device()
        .iter()
        .find(|i| i.ifname() == name)
        .is_none_or(|i| i.link_carrier_up())
}

struct SysNetIfaceINode {
    name: String,
}

impl SysNetIfaceINode {
    fn entries() -> [&'static str; 7] {
        [
            "address",
            "operstate",
            "carrier",
            "mtu",
            "type",
            "ifindex",
            "flags",
        ]
    }
}

/// `mtu`, `type`, `ifindex` and `flags` of the card `name`, as
/// `net-sysfs.c` prints them (`flags` is `dev->flags`, in hex: no
/// `IFF_RUNNING`, which is `dev_get_flags`'s), and as `SIOCGIFMTU`,
/// `SIOCGIFHWADDR` and `SIOCGIFINDEX` say them. `None` for a card the
/// machine has not.
fn net_iface_number(name: &str, attr: &str) -> Option<String> {
    use crate::net::{ARPHRD_ETHER, ARPHRD_LOOPBACK};
    let cards = get_net_device();
    let (i, card) = cards.iter().enumerate().find(|(_, c)| c.ifname() == name)?;
    let lo = card.is_loopback();
    Some(match attr {
        "mtu" => format!("{}\n", card.get_mtu()),
        "type" => format!(
            "{}\n",
            if lo {
                ARPHRD_LOOPBACK
            } else if card.hw_type() != ARPHRD_ETHER {
                card.hw_type()
            } else {
                ARPHRD_ETHER
            }
        ),
        "ifindex" => format!("{}\n", i + 1),
        "flags" => format!("{:#x}\n", crate::net::iface_flags(&**card, false)),
        _ => return None,
    })
}

impl INode for SysNetIfaceINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::NET_IFACE + net_iface_index(&self.name)))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysNetIfaceINode {
                name: self.name.clone(),
            })),
            ".." => Ok(Arc::new(SysClassNetDirINode)),
            "operstate" => Ok(Arc::new(NetLinkAttrINode {
                name: self.name.clone(),
                attr: NetLinkAttr::Operstate,
            })),
            "carrier" => Ok(Arc::new(NetLinkAttrINode {
                name: self.name.clone(),
                attr: NetLinkAttr::Carrier,
            })),
            "address" => {
                let mac = get_net_device()
                    .iter()
                    .find(|i| i.ifname() == self.name)
                    .map(|i| i.get_mac())
                    .unwrap_or_default();
                let bytes = mac.as_bytes();
                let content = format!(
                    "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}\n",
                    bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]
                );
                Ok(Arc::new(Pseudo::new(&content, FileType::File)))
            }
            "mtu" | "type" | "ifindex" | "flags" => net_iface_number(&self.name, name)
                .map(|v| Arc::new(Pseudo::new(&v, FileType::File)) as Arc<dyn INode>)
                .ok_or(FsError::EntryNotFound),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        // The four numbers are the card's: a name sysfs lists that the
        // registry has not (see `net_iface_carrier`) lists only the rest.
        let all = Self::entries();
        let there = if net_iface_number(&self.name, "mtu").is_some() {
            &all[..]
        } else {
            &all[..3]
        };
        nth_entry(id, there)
    }
}

struct SysClassPowerSupplyDirINode;

impl INode for SysClassPowerSupplyDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::CLASS_POWER_SUPPLY))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysClassPowerSupplyDirINode)),
            // Not itself. Every one of its twenty-eight siblings answers its
            // parent here, and a `..` that is the directory again is a loop:
            // anything walking up from a power supply -- which is what
            // upower does to find the device a battery belongs to -- never
            // leaves `/sys/class/power_supply`.
            ".." => Ok(Arc::new(SysClassINode)),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &[] as &[&str])
    }
}

// ---------------------------------------------------------------------------
// `/sys/class/thermal` — minimal thermal zone + cooling device interface.
//
// Models a single CPU package thermal zone (`thermal_zone0`, type
// "x86_pkg_temp") with two user-configurable trip points, plus one cooling
// device (`cooling_device0`, type "Processor"). This mirrors the ABI described
// in Documentation/driver-api/thermal/{sysfs-api,x86_pkg_temperature_thermal}.rst
// so userspace thermal tooling can probe and configure trip points / policy.
// ---------------------------------------------------------------------------

/// Static zone type reported by `thermal_zone0/type`.
const THERMAL_ZONE_TYPE: &str = "x86_pkg_temp";

/// Current CPU temperature in milli-degrees Celsius: the real digital thermal
/// sensor when the hardware exposes it (bare metal Intel), else the static
/// placeholder so VMs / unsupported parts still present a plausible value.
pub(crate) fn current_temp_mc() -> i32 {
    kernel_hal::cpu::cpu_temperature_mc().unwrap_or_else(|| THERMAL.lock().temp_mc)
}
/// Trip-point types: a passive (throttling) trip and a critical (shutdown) trip.
const THERMAL_TRIP_TYPES: [&str; 2] = ["passive", "critical"];
/// Maximum cooling-device state advertised by `cooling_device0/max_state`.
const COOLING_MAX_STATE: u32 = 10;

/// Mutable state shared by all (stateless) thermal sysfs INodes. `find()` mints
/// fresh INodes on every lookup, so the configurable values must live here for
/// writes to persist across reopen.
struct ThermalState {
    /// Current package temperature, in milli-degrees Celsius.
    temp_mc: i32,
    /// Active governor policy (`thermal_zone0/policy`).
    policy: String,
    /// Trip-point temperatures in milli-degrees Celsius; 0 disables the trip.
    trip_temp: [i32; 2],
    /// Current cooling-device state (`cooling_device0/cur_state`).
    cooling_cur: u32,
}

lazy_static! {
    static ref THERMAL: Mutex<ThermalState> = Mutex::new(ThermalState {
        temp_mc: 45000,
        policy: String::from("step_wise"),
        trip_temp: [0, 0],
        cooling_cur: 0,
    });
}

/// One writable thermal attribute. Read renders the current value; write parses
/// and stores it in [`THERMAL`].
#[derive(Clone, Copy)]
enum ThermalAttr {
    Policy,
    Trip0,
    Trip1,
    CoolingCur,
}

struct ThermalAttrINode {
    attr: ThermalAttr,
}

impl ThermalAttrINode {
    fn value(&self) -> String {
        let t = THERMAL.lock();
        match self.attr {
            ThermalAttr::Policy => format!("{}\n", t.policy),
            ThermalAttr::Trip0 => format!("{}\n", t.trip_temp[0]),
            ThermalAttr::Trip1 => format!("{}\n", t.trip_temp[1]),
            ThermalAttr::CoolingCur => format!("{}\n", t.cooling_cur),
        }
    }
}

impl INode for ThermalAttrINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let content = self.value();
        let bytes = content.as_bytes();
        if offset >= bytes.len() {
            return Ok(0);
        }
        let len = (bytes.len() - offset).min(buf.len());
        buf[..len].copy_from_slice(&bytes[offset..offset + len]);
        Ok(len)
    }

    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        let s = core::str::from_utf8(buf)
            .map_err(|_| FsError::InvalidParam)?
            .trim();
        let mut t = THERMAL.lock();
        match self.attr {
            ThermalAttr::Policy => t.policy = String::from(s),
            ThermalAttr::Trip0 => t.trip_temp[0] = s.parse().map_err(|_| FsError::InvalidParam)?,
            ThermalAttr::Trip1 => t.trip_temp[1] = s.parse().map_err(|_| FsError::InvalidParam)?,
            ThermalAttr::CoolingCur => {
                let v: u32 = s.parse().map_err(|_| FsError::InvalidParam)?;
                t.cooling_cur = v.min(COOLING_MAX_STATE);
            }
        }
        // Report the whole buffer consumed so the writer doesn't loop.
        Ok(buf.len())
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: true,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(Metadata {
            dev: SYSFS_DEV,
            inode: 0,
            size: self.value().len(),
            blk_size: 0,
            blocks: 0,
            atime: Timespec { sec: 0, nsec: 0 },
            mtime: Timespec { sec: 0, nsec: 0 },
            ctime: Timespec { sec: 0, nsec: 0 },
            type_: FileType::File,
            mode: 0o644,
            nlinks: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
        })
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
}

/// Read-only static file helper for thermal attributes.
fn thermal_ro(content: &str) -> Arc<dyn INode> {
    Arc::new(Pseudo::new(content, FileType::File))
}

struct SysClassThermalDirINode;

impl SysClassThermalDirINode {
    fn entries() -> [&'static str; 2] {
        ["thermal_zone0", "cooling_device0"]
    }
}

impl INode for SysClassThermalDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::CLASS_THERMAL))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysClassThermalDirINode)),
            ".." => Ok(Arc::new(SysClassINode)),
            "thermal_zone0" => Ok(Arc::new(SysThermalZoneDirINode)),
            "cooling_device0" => Ok(Arc::new(SysThermalCoolingDirINode)),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &Self::entries())
    }
}

struct SysThermalZoneDirINode;

impl SysThermalZoneDirINode {
    fn entries() -> [&'static str; 10] {
        [
            "type",
            "temp",
            "policy",
            "available_policies",
            "mode",
            "trip_point_0_temp",
            "trip_point_0_type",
            "trip_point_1_temp",
            "trip_point_1_type",
            "uevent",
        ]
    }
}

impl INode for SysThermalZoneDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::THERMAL_ZONE))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysThermalZoneDirINode)),
            ".." => Ok(Arc::new(SysClassThermalDirINode)),
            "type" => Ok(thermal_ro(&format!("{}\n", THERMAL_ZONE_TYPE))),
            "temp" => Ok(thermal_ro(&format!("{}\n", current_temp_mc()))),
            "policy" => Ok(Arc::new(ThermalAttrINode {
                attr: ThermalAttr::Policy,
            })),
            "available_policies" => Ok(thermal_ro("step_wise user_space\n")),
            "mode" => Ok(thermal_ro("enabled\n")),
            "trip_point_0_temp" => Ok(Arc::new(ThermalAttrINode {
                attr: ThermalAttr::Trip0,
            })),
            "trip_point_0_type" => Ok(thermal_ro(&format!("{}\n", THERMAL_TRIP_TYPES[0]))),
            "trip_point_1_temp" => Ok(Arc::new(ThermalAttrINode {
                attr: ThermalAttr::Trip1,
            })),
            "trip_point_1_type" => Ok(thermal_ro(&format!("{}\n", THERMAL_TRIP_TYPES[1]))),
            "uevent" => Ok(thermal_ro("")),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &Self::entries())
    }
}

struct SysThermalCoolingDirINode;

impl SysThermalCoolingDirINode {
    fn entries() -> [&'static str; 4] {
        ["type", "max_state", "cur_state", "uevent"]
    }
}

impl INode for SysThermalCoolingDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::THERMAL_COOLING))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysThermalCoolingDirINode)),
            ".." => Ok(Arc::new(SysClassThermalDirINode)),
            "type" => Ok(thermal_ro("Processor\n")),
            "max_state" => Ok(thermal_ro(&format!("{}\n", COOLING_MAX_STATE))),
            "cur_state" => Ok(Arc::new(ThermalAttrINode {
                attr: ThermalAttr::CoolingCur,
            })),
            "uevent" => Ok(thermal_ro("")),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &Self::entries())
    }
}

// ---------------------------------------------------------------------------
// System power management: `/sys/power` (system sleep) and
// `/sys/devices/system/cpu` (CPU hotplug).
//
// These mirror the userspace ABI described in
// Documentation/{driver-api/pm,power} and the suspend/CPU-hotplug docs: a
// thermal/power manager writes "mem"/"disk" to /sys/power/state and toggles
// CPUs via /sys/devices/system/cpu/cpuN/online. eclipse does not actually
// enter ACPI sleep states or park CPUs, so writes are validated and recorded
// (a compatibility shim) rather than driving real hardware transitions.
// ---------------------------------------------------------------------------

/// System sleep states advertised by `/sys/power/state`: none. Eclipse
/// enters no sleep state, and Linux lists only the states `state_store`
/// can enter (`pm_states[]` that `valid_state` allows, `disk` only with
/// hibernation), so a power manager that reads the list sees it cannot
/// suspend instead of being told "mem" worked while nothing slept.
const POWER_STATES: &str = "";

/// Mutable PM state shared by the (stateless) sysfs INodes.
struct PmState {
    /// Per-CPU online bitmask (bit N set ⇒ CPU N online). Boot CPU stays online.
    cpu_online: u64,
    /// Hibernation mode reported by `/sys/power/disk`.
    disk_mode: String,
}

lazy_static! {
    static ref PM: Mutex<PmState> = Mutex::new(PmState {
        cpu_online: u64::MAX,
        disk_mode: String::from("platform"),
    });
}

/// The currently-online CPUs as a list (e.g. "0-1,3").
fn online_cpu_list(count: usize) -> String {
    cpu_list_text(PM.lock().cpu_online, count)
}

/// A CPU mask the way Linux's `%*pbl` prints it (`bitmap_print_to_pagebuf`
/// with `list`): runs of two or more CPUs as `first-last`, the rest alone,
/// comma separated. `0-3` and not `0,1,2,3`, which glibc's
/// `sysconf(_SC_NPROCESSORS_ONLN)` and libnuma parse as ranges.
fn cpu_list_text(mask: u64, count: usize) -> String {
    let on = |i: usize| i < count.min(64) && mask & (1u64 << i) != 0;
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < count.min(64) {
        if !on(i) {
            i += 1;
            continue;
        }
        let first = i;
        while on(i + 1) {
            i += 1;
        }
        parts.push(if i > first {
            format!("{}-{}", first, i)
        } else {
            format!("{}", first)
        });
        i += 1;
    }
    format!("{}\n", parts.join(","))
}

/// `0` or `0-(count-1)` range string used by present/possible CPU masks.
fn cpu_range(count: usize) -> String {
    if count <= 1 {
        String::from("0\n")
    } else {
        format!("0-{}\n", count - 1)
    }
}

/// A writable power-management sysfs attribute.
#[derive(Clone, Copy)]
enum PmAttr {
    /// `/sys/power/state`.
    PowerState,
    /// `/sys/power/disk`.
    PowerDisk,
    /// `/sys/devices/system/cpu/cpuN/online` for the given CPU index.
    CpuOnline(usize),
}

struct PmAttrINode {
    attr: PmAttr,
}

impl PmAttrINode {
    fn value(&self) -> String {
        match self.attr {
            PmAttr::PowerState => format!("{}\n", POWER_STATES),
            PmAttr::PowerDisk => format!("{}\n", PM.lock().disk_mode),
            PmAttr::CpuOnline(i) => {
                let online = PM.lock().cpu_online & (1u64 << (i.min(63))) != 0;
                format!("{}\n", if online { 1 } else { 0 })
            }
        }
    }
}

impl INode for PmAttrINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let content = self.value();
        let bytes = content.as_bytes();
        if offset >= bytes.len() {
            return Ok(0);
        }
        let len = (bytes.len() - offset).min(buf.len());
        buf[..len].copy_from_slice(&bytes[offset..offset + len]);
        Ok(len)
    }

    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        let s = core::str::from_utf8(buf)
            .map_err(|_| FsError::InvalidParam)?
            .trim();
        match self.attr {
            PmAttr::PowerState => {
                // `state_store`: a state not listed is EINVAL, and none is.
                if !POWER_STATES.split_whitespace().any(|st| st == s) {
                    warn!(
                        "/sys/power/state: '{}' requested (no sleep state is supported)",
                        s
                    );
                    return Err(FsError::InvalidParam);
                }
            }
            PmAttr::PowerDisk => match s {
                "platform" | "shutdown" | "reboot" | "suspend" => {
                    PM.lock().disk_mode = String::from(s)
                }
                _ => return Err(FsError::InvalidParam),
            },
            PmAttr::CpuOnline(i) => {
                let on: u32 = s.parse().map_err(|_| FsError::InvalidParam)?;
                if i == 0 && on == 0 {
                    // The boot CPU cannot be taken offline.
                    return Err(FsError::NotSupported);
                }
                if i >= 64 {
                    return Err(FsError::InvalidParam);
                }
                let mut pm = PM.lock();
                if on != 0 {
                    pm.cpu_online |= 1u64 << i;
                } else {
                    pm.cpu_online &= !(1u64 << i);
                }
            }
        }
        Ok(buf.len())
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: true,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(Metadata {
            dev: SYSFS_DEV,
            inode: 0,
            size: self.value().len(),
            blk_size: 0,
            blocks: 0,
            atime: Timespec { sec: 0, nsec: 0 },
            mtime: Timespec { sec: 0, nsec: 0 },
            ctime: Timespec { sec: 0, nsec: 0 },
            type_: FileType::File,
            mode: 0o644,
            nlinks: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
        })
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
}

struct SysPowerDirINode;

impl SysPowerDirINode {
    fn entries() -> [&'static str; 3] {
        ["state", "disk", "wakeup_count"]
    }
}

impl INode for SysPowerDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::POWER))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysPowerDirINode)),
            ".." => Ok(SYS_ROOT.clone()),
            "state" => Ok(Arc::new(PmAttrINode {
                attr: PmAttr::PowerState,
            })),
            "disk" => Ok(Arc::new(PmAttrINode {
                attr: PmAttr::PowerDisk,
            })),
            "wakeup_count" => Ok(Arc::new(Pseudo::new("0\n", FileType::File))),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &Self::entries())
    }
}

struct SysDevicesSystemCpuDirINode;

impl INode for SysDevicesSystemCpuDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::SYSTEM_CPU))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        let count = kernel_hal::cpu::cpu_count() as usize;
        match name {
            "." => Ok(Arc::new(SysDevicesSystemCpuDirINode)),
            ".." => Ok(Arc::new(SysDevicesSystemDirINode)),
            "online" => Ok(Arc::new(Pseudo::new(
                &online_cpu_list(count),
                FileType::File,
            ))),
            "present" | "possible" => Ok(Arc::new(Pseudo::new(&cpu_range(count), FileType::File))),
            // `NR_CPUS - 1`: the most CPUs this kernel was built for, not
            // the ones there are.
            "kernel_max" => Ok(Arc::new(Pseudo::new(
                &format!("{}\n", kernel_hal::config::MAX_CORE_NUM - 1),
                FileType::File,
            ))),
            _ => {
                // cpuN directories.
                if let Some(idx) = name
                    .strip_prefix("cpu")
                    .and_then(|n| n.parse::<usize>().ok())
                {
                    if idx < count {
                        return Ok(Arc::new(SysCpuNDirINode { cpu: idx }));
                    }
                }
                Err(FsError::EntryNotFound)
            }
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        // Aggregate files first, then one entry per CPU.
        let mut names: Vec<String> = ["online", "present", "possible", "kernel_max"]
            .iter()
            .map(|s| String::from(*s))
            .collect();
        for cpu in 0..kernel_hal::cpu::cpu_count() as usize {
            names.push(format!("cpu{}", cpu));
        }
        nth_entry(id, &names)
    }
}

struct SysCpuNDirINode {
    cpu: usize,
}

impl INode for SysCpuNDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::CPU + self.cpu))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysCpuNDirINode { cpu: self.cpu })),
            ".." => Ok(Arc::new(SysDevicesSystemCpuDirINode)),
            "online" if self.has_online() => Ok(Arc::new(PmAttrINode {
                attr: PmAttr::CpuOnline(self.cpu),
            })),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        let names: &[&str] = if self.has_online() { &["online"] } else { &[] };
        nth_entry(id, names)
    }
}

impl SysCpuNDirINode {
    /// Whether this CPU has an `online` file. `register_cpu` creates it only
    /// when `device_supports_offline`, which is `!offline_disabled`, which is
    /// `arch_cpu_is_hotpluggable(cpu)`: on x86 that is `cpu > 0` since 6.5
    /// dropped `BOOTPARAM_HOTPLUG_CPU0`, so x86's cpu0 has none. It used to
    /// be listed for every CPU, "uniform and simple", where a tool that
    /// tells a hotpluggable CPU by the file's presence saw the boot CPU as
    /// one it may take down.
    fn has_online(&self) -> bool {
        !(cfg!(target_arch = "x86_64") && self.cpu == 0)
    }
}

/// PCI device list for `/sys`: the functions the kernel's bus scan recorded
/// at the boot (and hot plug since), never a scan of its own.
///
/// It used to be one: `pci::scan_bus`, run lazily on the first `/sys/bus/pci`
/// lookup of any process. That scan *sizes* every BAR of every function --
/// all ones written into the BAR and the old value back, with memory decoding
/// still on -- and by then the NVMe, xHCI and GPU drivers are running: for
/// the moment in between a BAR sits at the top of the address space, where a
/// doorbell write of the driver's goes astray, and a 32-bit BAR of 32 MiB or
/// more covers the 0xFEE00000 MSI window. The boot's scan already has every
/// function's identity and class (`zcore_drivers::user::record_pci_function`),
/// so this is a copy of that record -- a small `Vec` clone, as cheap as the
/// scan-once cache that preceded it (libdrm resolves these paths dozens of
/// times while enumerating the GPU).
#[cfg(not(test))]
fn get_pci_devices() -> Vec<PciDevInfo> {
    #[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
    {
        zcore_drivers::user::pci_functions()
            .iter()
            .map(pci_dev_info)
            .collect()
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "riscv64")))]
    {
        Vec::new()
    }
}

/// `/sys`'s strings for a function the bus recorded.
#[cfg_attr(
    not(any(target_arch = "x86_64", target_arch = "riscv64", test)),
    allow(dead_code)
)]
fn pci_dev_info(p: &zcore_drivers::user::PciPlace) -> PciDevInfo {
    PciDevInfo {
        name: format!("0000:{:02x}:{:02x}.{:x}", p.bus, p.device, p.function),
        vendor: format!("{:#06x}", p.id >> 16),
        device: format!("{:#06x}", p.id & 0xffff),
        class: format!("{:#08x}", p.class),
    }
}

#[cfg(test)]
fn get_pci_devices() -> Vec<PciDevInfo> {
    test_bus::table()
}

/// The PCI bus the tests build `/sys` over, in place of the configuration
/// ports.
#[cfg(test)]
pub(crate) mod test_bus {
    extern crate std;

    use super::PciDevInfo;
    use alloc::{string::String, vec, vec::Vec};

    /// The table is process-wide and cargo runs a crate's tests in threads, so
    /// every test that seeds a bus takes this first.
    static LOCK: self::std::sync::Mutex<()> = self::std::sync::Mutex::new(());
    static TABLE: self::std::sync::Mutex<Option<Vec<PciDevInfo>>> =
        self::std::sync::Mutex::new(None);

    /// Take the bus, seeded with `devs`, and hold it until the guard goes.
    ///
    /// A test that panics while holding the lock poisons it; that is not a
    /// failure for the tests that follow, so step over the poison.
    pub(super) fn with(devs: Vec<PciDevInfo>) -> Bus {
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        *TABLE.lock().unwrap_or_else(|e| e.into_inner()) = Some(devs);
        Bus { _guard: guard }
    }

    /// [`with`] [`a_real_machine`], for a test elsewhere in the crate that
    /// needs a node with a PCI identity (the bus type stays this module's).
    pub(crate) fn real_machine() -> Bus {
        with(a_real_machine())
    }

    pub(crate) struct Bus {
        _guard: self::std::sync::MutexGuard<'static, ()>,
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            *TABLE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    pub(super) fn table() -> Vec<PciDevInfo> {
        TABLE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_default()
    }

    /// The function at `name` (`0000:BB:DD.F`), as the kernel's bus record
    /// would have it and `/sys` turns it into strings.
    pub(super) fn dev(name: &str, vendor: u16, device: u16, class: u32) -> PciDevInfo {
        let hex = |r: core::ops::Range<usize>| u8::from_str_radix(&name[r], 16).unwrap();
        let info = super::pci_dev_info(&zcore_drivers::user::PciPlace {
            bus: hex(5..7),
            device: hex(8..10),
            function: hex(11..12),
            id: (vendor as u32) << 16 | device as u32,
            class,
            ..Default::default()
        });
        assert_eq!(info.name, name);
        info
    }

    /// Moebius's machine: a host bridge, an NVMe disk, and the two RTX 2060
    /// SUPERs, each with its HDMI audio function.
    pub(super) fn a_real_machine() -> Vec<PciDevInfo> {
        vec![
            dev("0000:00:00.0", 0x8086, 0x3e30, 0x060000),
            dev("0000:01:00.0", 0x144d, 0xa808, 0x010802),
            dev("0000:02:00.0", 0x10de, 0x1f06, 0x030000),
            dev("0000:02:00.1", 0x10de, 0x10f9, 0x040300),
            dev("0000:03:00.0", 0x10de, 0x1f06, 0x030000),
            dev("0000:03:00.1", 0x10de, 0x10f9, 0x040300),
        ]
    }

    /// A disk with nothing behind it, so that `/sys/block` has something in
    /// it at all: with no driver registered both it and `/sys/class/block`
    /// are empty, which is every machine the CI runs on.
    struct FakeDisk {
        name: String,
        sectors: usize,
        /// What it says it is, as a driver that asked the device would.
        what: Option<(String, String)>,
    }

    impl zcore_drivers::scheme::Scheme for FakeDisk {
        fn name(&self) -> &str {
            &self.name
        }
    }

    impl zcore_drivers::scheme::BlockScheme for FakeDisk {
        fn read_block(&self, _id: usize, _buf: &mut [u8]) -> zcore_drivers::DeviceResult {
            Ok(())
        }
        fn write_block(&self, _id: usize, _buf: &[u8]) -> zcore_drivers::DeviceResult {
            Ok(())
        }
        fn flush(&self) -> zcore_drivers::DeviceResult {
            Ok(())
        }
        fn block_count(&self) -> usize {
            self.sectors
        }
        fn maker_model(&self) -> Option<(String, String)> {
            self.what.clone()
        }
    }

    /// The disks a test plugs in, unplugged again when it ends.
    ///
    /// `DeviceList` is append-only on bare metal and `add_device_hosted`'s
    /// partner only exists under `libos`, which is how these tests build.
    pub(super) struct Disks {
        devs: Vec<zcore_drivers::Device>,
    }

    impl Drop for Disks {
        fn drop(&mut self) {
            for dev in self.devs.drain(..) {
                kernel_hal::drivers::remove_device_hosted(&dev);
            }
        }
    }

    /// Plug in one disk per driver name given, each `sectors` sectors long.
    ///
    /// The names are the DRIVER's (`nvme0`, `virtio-blk`, `ahci0`), not the
    /// ones `/sys/block` shows -- turning one into the other is what
    /// `list_block_devices` is for and what the test is measuring.
    ///
    /// The bus guard is asked for and dropped, rather than described in a
    /// comment, because the device list is process-wide the same way the PCI
    /// table is: a test that plugs a disk in without holding the lock puts it
    /// in front of whatever another test is walking. That is exactly the shape
    /// of flaky suite this kernel has shipped five of, and `--test-threads=1`
    /// in the CI hides every one of them.
    pub(super) fn disks(bus: &Bus, names: &[&str], sectors: usize) -> Disks {
        named_disks(
            bus,
            &names.iter().map(|n| (*n, None)).collect::<Vec<_>>(),
            sectors,
        )
    }

    /// [`disks`], with what each one says it is (`vendor`, `model`) when it
    /// says anything.
    pub(super) fn named_disks(
        _bus: &Bus,
        names: &[(&str, Option<(&str, &str)>)],
        sectors: usize,
    ) -> Disks {
        let mut devs = Vec::new();
        for (name, what) in names {
            let disk = alloc::sync::Arc::new(FakeDisk {
                name: String::from(*name),
                sectors,
                what: what.map(|(v, m)| (String::from(v), String::from(m))),
            });
            let dev = zcore_drivers::Device::Block(disk);
            kernel_hal::drivers::add_device_hosted(dev.clone());
            devs.push(dev);
        }
        Disks { devs }
    }
}

/// Resolve an absolute `/sys/...` path without walking the ext2 backing store.
pub(crate) fn lookup_path(
    path: &str,
    follow_times: usize,
    walked: Option<&mut Walked>,
) -> Result<Arc<dyn INode>> {
    let path = path.trim_end_matches('/');
    if path == "/sys" {
        return Ok(SYS_ROOT.clone());
    }
    let rest = path.strip_prefix("/sys/").ok_or(FsError::EntryNotFound)?;
    if rest.is_empty() {
        return Ok(SYS_ROOT.clone());
    }
    SYS_ROOT.lookup_walked(rest, follow_times, walked)
}

lazy_static! {
    static ref SYS_ROOT: Arc<dyn INode> = Arc::new(SysRootINode);
}

/// Node-name parsing. `/sys/class/drm`, `/sys/dev/char` and each PCI device's
/// `drm/` directory all resolve a lookup through this, so a name it accepts
/// that `/dev/dri` never emits is a path that exists in one tree and not the
/// other.
#[cfg(test)]
mod card0_identity_tests;

#[cfg(test)]
mod drm_name_tests {
    use super::*;

    #[test]
    fn card_and_render_names_round_trip() {
        for minor in [0u32, 1, 2, 63, 128, 129, 130, 191] {
            let name = crate::fs::devfs::drm::node_name(minor);
            assert_eq!(
                drm_minor_from_name(&name),
                Some(minor),
                "{name} did not round-trip"
            );
        }
    }

    #[test]
    fn a_name_the_tree_never_emits_is_rejected() {
        // Non-canonical spellings of a real minor: these would otherwise
        // resolve to a node that is listed under a different name.
        assert_eq!(drm_minor_from_name("card007"), None);
        assert_eq!(drm_minor_from_name("renderD0129"), None);
        // A render minor spelled as a card and vice versa.
        assert_eq!(drm_minor_from_name("card128"), None);
        assert_eq!(drm_minor_from_name("renderD1"), None);
        // Not DRM nodes at all.
        assert_eq!(drm_minor_from_name("card"), None);
        assert_eq!(drm_minor_from_name("cardX"), None);
        assert_eq!(drm_minor_from_name("controlD64"), None);
        assert_eq!(drm_minor_from_name(""), None);
        assert_eq!(drm_minor_from_name("."), None);
        assert_eq!(drm_minor_from_name(".."), None);
    }

    #[test]
    fn an_out_of_range_minor_does_not_overflow() {
        // u32::MAX parses; it must simply not be a node, not panic.
        assert_eq!(drm_minor_from_name("card4294967296"), None);
        assert_eq!(
            drm_minor_from_name("renderD4294967295"),
            Some(u32::MAX),
            "it parses as a render minor; whether a node exists is the table's call"
        );
        assert!(drm_node_pci_index(u32::MAX).is_none());
    }
}

#[cfg(test)]
mod compute_alias_inode_tests {
    //! The compute-only alias device has no index on the bus, so its index is
    //! the sentinel `usize::MAX`. Adding a sentinel to an inode base is an
    //! overflow, and it was done twice.

    use super::*;

    fn alias_dir() -> SysPciDevDirINode {
        SysPciDevDirINode {
            index: COMPUTE_ALIAS_INDEX,
            name: COMPUTE_ALIAS_BDF.into(),
            vendor: "0x0000".into(),
            device: "0x0000".into(),
            class: COMPUTE_ALIAS_CLASS.into(),
        }
    }

    /// `ino::PCI_DEV + usize::MAX` panics in a build with overflow checks --
    /// this test is one -- and wraps to an arbitrary number in the kernel's,
    /// which is not the unique inode the sum exists to produce. A plain
    /// `ls -l /sys/bus/pci/devices/` is enough to ask for it.
    #[test]
    fn the_alias_device_has_an_inode_that_does_not_overflow() {
        let m = alias_dir().metadata().unwrap();
        assert_eq!(m.inode, ino::PCI_DEV_COMPUTE_ALIAS);
        assert_eq!(m.type_, FileType::Dir);
    }

    /// And so does its `drm` directory.
    #[test]
    fn the_alias_drm_directory_has_one_too() {
        let drm = SysDrmDeviceDrmDirINode {
            pci_index: COMPUTE_ALIAS_INDEX,
        };
        assert_eq!(drm.metadata().unwrap().inode, ino::DRM_DIR_COMPUTE_ALIAS);
    }

    /// Neither number may be one a real device on the bus could reach, which is
    /// the whole point of giving the alias its own.
    #[test]
    fn the_alias_numbers_are_outside_every_real_devices_range() {
        for index in [0usize, 1, 7, 255] {
            assert_ne!(ino::PCI_DEV + index, ino::PCI_DEV_COMPUTE_ALIAS);
            assert_ne!(ino::DRM_DIR + index, ino::DRM_DIR_COMPUTE_ALIAS);
        }
        assert_ne!(ino::PCI_DEV_COMPUTE_ALIAS, ino::DRM_DIR_COMPUTE_ALIAS);
    }
}

#[cfg(test)]
mod net_carrier_tests {
    use super::*;
    use alloc::string::ToString;

    fn read(node: &Arc<dyn INode>) -> String {
        let mut buf = [0u8; 16];
        let n = node.read_at(0, &mut buf).unwrap();
        String::from_utf8_lossy(&buf[..n]).to_string()
    }

    fn iface(name: &str) -> SysNetIfaceINode {
        SysNetIfaceINode {
            name: name.to_string(),
        }
    }

    /// With no netdev registered --- every host test --- the answer is the one
    /// these files always gave. An interface sysfs knows and the registry does
    /// not must not read as unplugged: that would put every desktop that lists
    /// interfaces into "sin cable" for a bookkeeping gap.
    #[test]
    fn an_interface_the_registry_does_not_know_still_reads_as_up() {
        assert!(net_iface_carrier("eth0"));
        assert_eq!(read(&iface("eth0").find("operstate").unwrap()), "up\n");
        assert_eq!(read(&iface("eth0").find("carrier").unwrap()), "1\n");
    }

    /// The two link files have to be answered when they are READ: a program
    /// that opens `carrier` once and polls it is exactly how a cable is
    /// watched, and a `Pseudo` would hand it the value frozen at `find` time
    /// for ever.
    #[test]
    fn the_link_files_are_answered_at_read_time_and_not_at_lookup() {
        for attr in ["carrier", "operstate"] {
            let node = iface("eth0").find(attr).unwrap();
            assert!(
                node.as_any_ref()
                    .downcast_ref::<NetLinkAttrINode>()
                    .is_some(),
                "{} is a frozen snapshot again",
                attr
            );
            // Read-only, like Linux: a write must not look like it took.
            assert!(node.write_at(0, b"0\n").is_err());
            // And its size agrees with what a read gives, or `cat` truncates.
            assert_eq!(node.metadata().unwrap().size, read(&node).len());
        }
    }

    /// The loopback has no carrier of its own. Linux reports `unknown` for its
    /// `operstate` and 1 for its `carrier`, and both names the kernel has used
    /// for it answer the same.
    #[test]
    fn the_loopback_answers_unknown_under_either_name() {
        for name in ["lo", "loopback"] {
            assert_eq!(read(&iface(name).find("operstate").unwrap()), "unknown\n");
            assert_eq!(read(&iface(name).find("carrier").unwrap()), "1\n");
        }
    }
}

#[cfg(test)]
mod tree_tests;

#[cfg(test)]
mod linux_shape_tests;

#[cfg(test)]
mod attr_tests;

#[cfg(test)]
mod input_tests;

#[cfg(test)]
mod node_tests;
#[cfg(test)]
mod usb_tests;

#[cfg(test)]
mod cpu_list_tests {
    use super::cpu_list_text;

    /// `%*pbl`: consecutive CPUs are a range, a gap starts a new entry.
    #[test]
    fn a_cpu_mask_is_printed_as_linux_prints_a_cpu_list() {
        assert_eq!(cpu_list_text(0b1, 1), "0\n");
        assert_eq!(cpu_list_text(0b1111, 4), "0-3\n");
        assert_eq!(cpu_list_text(0b1011, 4), "0-1,3\n");
        assert_eq!(cpu_list_text(0b0101, 4), "0,2\n");
        assert_eq!(
            cpu_list_text(0b1111, 2),
            "0-1\n",
            "past the count is not a CPU"
        );
        assert_eq!(cpu_list_text(0, 4), "\n");
    }
}
