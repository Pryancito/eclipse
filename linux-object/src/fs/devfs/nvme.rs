//! NVMe commands passed through to a namespace, and zoned namespaces.
//!
//! A disk whose driver passes NVMe commands through
//! ([`BlockScheme::nvme_nsid`]) gets, beside its `nvmeXnY`, a character
//! node `ngXnY` ([`NvmeGeneric`]): what `NVME_URING_CMD_IO` goes to, and
//! the node `nvme-cli` and fio's `io_uring_cmd` engine open. Both nodes take
//! the passthrough ioctls (`NVME_IOCTL_ID`, `NVME_IOCTL_ADMIN_CMD`,
//! `NVME_IOCTL_IO_CMD` and their 64-bit forms): [`run`] is what they and
//! the ring share.
//!
//! A zoned namespace (NVMe ZNS: its command set is 2) has its zones told
//! and managed through those same commands: [`zone_geometry`] asks the
//! namespace, the zone ioctls (`BLKREPORTZONE`, `BLKRESETZONE`...) and
//! `BLOCK_URING_CMD_ZONE_RESET_ALL` send Zone Management commands.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use core::convert::TryInto;

use kernel_hal::user::{UserInPtr, UserOutPtr};
use rcore_fs::vfs::{make_rdev, FileType, FsError, INode, Metadata, PollStatus, Result, Timespec};
use rcore_fs_devfs::DevFS;
use zcore_drivers::scheme::{BlockScheme, NvmeAnswer, NvmeCommand};
use zcore_drivers::DeviceError;

use crate::error::{LxError, LxResult};

/// The major of the `ngXnY` nodes. Linux takes one at boot
/// (`alloc_chrdev_region`, from 511 down to 234): the first it hands out.
pub const NG_MAJOR: usize = 242;

/// `NVME_IOCTL_ID`, `_IO('N', 0x40)`: the namespace of the node.
pub const NVME_IOCTL_ID: u32 = 0x4e40;
/// `NVME_IOCTL_ADMIN_CMD`, `_IOWR('N', 0x41, struct nvme_admin_cmd)`.
pub const NVME_IOCTL_ADMIN_CMD: u32 = 0xc048_4e41;
/// `NVME_IOCTL_IO_CMD`, `_IOWR('N', 0x43, struct nvme_passthru_cmd)`.
pub const NVME_IOCTL_IO_CMD: u32 = 0xc048_4e43;
/// `NVME_IOCTL_ADMIN64_CMD`, `_IOWR('N', 0x47, struct nvme_passthru_cmd64)`.
pub const NVME_IOCTL_ADMIN64_CMD: u32 = 0xc050_4e47;
/// `NVME_IOCTL_IO64_CMD`, `_IOWR('N', 0x48, struct nvme_passthru_cmd64)`.
pub const NVME_IOCTL_IO64_CMD: u32 = 0xc050_4e48;
/// `NVME_IOCTL_IO64_CMD_VEC`: `addr` is an iovec array, `data_len` its count.
pub const NVME_IOCTL_IO64_CMD_VEC: u32 = 0xc050_4e49;

/// `NVME_URING_CMD_IO`, `_IOWR('N', 0x80, struct nvme_uring_cmd)`.
pub const NVME_URING_CMD_IO: u32 = 0xc048_4e80;
/// `NVME_URING_CMD_IO_VEC`.
pub const NVME_URING_CMD_IO_VEC: u32 = 0xc048_4e81;
/// `NVME_URING_CMD_ADMIN`.
pub const NVME_URING_CMD_ADMIN: u32 = 0xc048_4e82;
/// `NVME_URING_CMD_ADMIN_VEC`.
pub const NVME_URING_CMD_ADMIN_VEC: u32 = 0xc048_4e83;

/// `BLKREPORTZONE`, `_IOWR(0x12, 130, struct blk_zone_report)`.
pub const BLKREPORTZONE: u32 = 0xc010_1282;
/// `BLKRESETZONE`, `_IOW(0x12, 131, struct blk_zone_range)`.
pub const BLKRESETZONE: u32 = 0x4010_1283;
/// `BLKGETZONESZ`, `_IOR(0x12, 132, __u32)`.
pub const BLKGETZONESZ: u32 = 0x8004_1284;
/// `BLKGETNRZONES`, `_IOR(0x12, 133, __u32)`.
pub const BLKGETNRZONES: u32 = 0x8004_1285;
/// `BLKOPENZONE`, `_IOW(0x12, 134, struct blk_zone_range)`.
pub const BLKOPENZONE: u32 = 0x4010_1286;
/// `BLKCLOSEZONE`.
pub const BLKCLOSEZONE: u32 = 0x4010_1287;
/// `BLKFINISHZONE`.
pub const BLKFINISHZONE: u32 = 0x4010_1288;

/// The `ngXnY` of the disk node `nvmeXnY`.
pub fn ng_name(disk: &str) -> Option<String> {
    let rest = disk.strip_prefix("nvme")?;
    let (ctrl, ns) = rest.split_once('n')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (digits(ctrl) && digits(ns)).then(|| alloc::format!("ng{ctrl}n{ns}"))
}

/// Make `/dev/ngXnY` beside the disk node `disk` (an `nvmeXnY`), when its
/// driver passes NVMe commands through; `instance` is its minor.
pub fn add_generic_node(
    root: &Arc<rcore_fs_devfs::DevINode>,
    disk: &str,
    block: &Arc<dyn BlockScheme>,
    instance: usize,
) {
    if block.nvme_nsid().is_none() {
        return;
    }
    let Some(ng) = ng_name(disk) else {
        return;
    };
    match root.add(&ng, Arc::new(NvmeGeneric::new(block.clone(), instance))) {
        Ok(()) => info!("[nvme] /dev/{ng} for /dev/{disk}"),
        Err(e) => warn!("[nvme] /dev/{ng}: {e:?}"),
    }
}

/// `/dev/ngXnY`: the namespace as a character device, for the commands
/// passed through to it. It reads and writes nothing (`EINVAL`, as Linux's
/// has no `read`): its ioctls and `IORING_OP_URING_CMD` are all it does.
pub struct NvmeGeneric {
    block: Arc<dyn BlockScheme>,
    inode_id: usize,
    minor: usize,
}

impl NvmeGeneric {
    pub fn new(block: Arc<dyn BlockScheme>, minor: usize) -> Self {
        Self {
            block,
            inode_id: DevFS::new_inode_id(),
            minor,
        }
    }

    pub fn block(&self) -> &Arc<dyn BlockScheme> {
        &self.block
    }
}

impl INode for NvmeGeneric {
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
            rdev: make_rdev(NG_MAJOR, self.minor),
        })
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

/// The disk behind a node that takes NVMe commands: an `ngXnY`, or the
/// whole-disk `nvmeXnY` of a namespace whose driver passes them through.
pub fn nvme_disk(inode: &Arc<dyn INode>) -> Option<Arc<dyn BlockScheme>> {
    if let Some(ng) = inode.downcast_ref::<NvmeGeneric>() {
        return Some(ng.block.clone());
    }
    let dev = inode.downcast_ref::<super::BlockDev>()?;
    let block = dev.block().clone();
    block.nvme_nsid()?;
    Some(block)
}

/// A command as a program writes it (`struct nvme_passthru_cmd`, the
/// `64` one and `struct nvme_uring_cmd` share these first 72 bytes but for
/// the last word).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UserCmd {
    pub opcode: u8,
    pub flags: u8,
    pub nsid: u32,
    pub cdw2: u32,
    pub cdw3: u32,
    pub metadata: u64,
    pub addr: u64,
    pub metadata_len: u32,
    pub data_len: u32,
    pub cdw10_15: [u32; 6],
    pub timeout_ms: u32,
}

impl UserCmd {
    /// From the bytes of the structure (at least 68).
    pub fn parse(b: &[u8]) -> Self {
        let u32_at = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
        let u64_at = |at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
        Self {
            opcode: b[0],
            flags: b[1],
            nsid: u32_at(4),
            cdw2: u32_at(8),
            cdw3: u32_at(12),
            metadata: u64_at(16),
            addr: u64_at(24),
            metadata_len: u32_at(32),
            data_len: u32_at(36),
            cdw10_15: core::array::from_fn(|i| u32_at(40 + 4 * i)),
            timeout_ms: u32_at(64),
        }
    }

    /// The submission entry the driver is handed.
    pub fn command(&self, admin: bool) -> NvmeCommand {
        let mut dw = [0u32; 16];
        dw[0] = self.opcode as u32;
        dw[1] = self.nsid;
        dw[2] = self.cdw2;
        dw[3] = self.cdw3;
        dw[10..16].copy_from_slice(&self.cdw10_15);
        NvmeCommand { admin, dw }
    }
}

/// Who asks, for [`allowed`]: whether it has `CAP_SYS_ADMIN`, and whether
/// its descriptor was opened for writing.
#[derive(Clone, Copy, Debug)]
pub struct Asker {
    pub sys_admin: bool,
    pub writable: bool,
}

/// `nvme_cmd_allowed`: anything for `CAP_SYS_ADMIN`; for anybody else,
/// on a namespace, the Identify commands that say how to form I/O commands
/// and the I/O commands whose effects are known, those that write only on
/// a descriptor open for writing. Never a vendor-specific or fabrics one.
pub fn allowed(admin: bool, cmd: &UserCmd, who: Asker) -> bool {
    if who.sys_admin {
        return true;
    }
    if cmd.opcode >= 0x80 || cmd.opcode == 0x7f {
        return false;
    }
    if admin {
        // Identify: namespace, controller, I/O command set specific
        // namespace and controller, independent namespace.
        return cmd.opcode == 0x06
            && matches!(cmd.cdw10_15[0] & 0xff, 0x00 | 0x01 | 0x05 | 0x06 | 0x08);
    }
    // Flush, write, read, compare, write zeroes, dataset management,
    // verify, zone management send and receive, zone append.
    let (known, writes) = match cmd.opcode {
        0x02 | 0x05 | 0x0c | 0x7a => (true, false),
        0x00 | 0x01 | 0x08 | 0x09 | 0x79 | 0x7d => (true, true),
        _ => (false, false),
    };
    known && (!writes || who.writable)
}

/// Where a command's data is in the caller's memory: one buffer, or the
/// segments of an iovec array.
pub fn segments(addr: u64, data_len: u32, vectored: bool) -> LxResult<Vec<(usize, usize)>> {
    if !vectored {
        if data_len == 0 {
            return Ok(Vec::new());
        }
        if addr == 0 {
            return Err(LxError::EFAULT);
        }
        return Ok(vec![(addr as usize, data_len as usize)]);
    }
    if data_len as usize > 1024 {
        return Err(LxError::EINVAL);
    }
    let iovs = UserInPtr::<[u64; 2]>::from(addr as usize).read_array(data_len as usize)?;
    Ok(iovs
        .into_iter()
        .filter(|v| v[1] != 0)
        .map(|v| (v[0] as usize, v[1] as usize))
        .collect())
}

fn device_error(e: DeviceError) -> LxError {
    match e {
        DeviceError::InvalidParam => LxError::EINVAL,
        DeviceError::NotSupported => LxError::EOPNOTSUPP,
        _ => LxError::EIO,
    }
}

/// Pass `cmd` through to the namespace of `block`, for a program whose
/// data is at `segs`: checked as `nvme_user_cmd` checks it (no flags, no
/// metadata on a namespace that has none, an I/O command for this
/// namespace only), the data copied in for a command that writes and back
/// out for one that reads. The controller's answer, its status included.
pub async fn run(
    block: &Arc<dyn BlockScheme>,
    admin: bool,
    cmd: &UserCmd,
    segs: &[(usize, usize)],
    who: Asker,
) -> LxResult<NvmeAnswer> {
    let nsid = block.nvme_nsid().ok_or(LxError::ENOTTY)?;
    if cmd.flags != 0 {
        return Err(LxError::EINVAL);
    }
    if !admin && cmd.nsid != nsid {
        return Err(LxError::EINVAL);
    }
    if cmd.metadata_len != 0 {
        return Err(LxError::EINVAL);
    }
    if !allowed(admin, cmd, who) {
        return Err(LxError::EACCES);
    }
    let total = segs
        .iter()
        .try_fold(0usize, |t, s| t.checked_add(s.1))
        .ok_or(LxError::EINVAL)?;
    if total > block.nvme_max_data() {
        return Err(LxError::EINVAL);
    }
    let c = cmd.command(admin);
    let mut buf = vec![0u8; total];
    if c.data_out() {
        let mut at = 0;
        for &(addr, len) in segs {
            let got = UserInPtr::<u8>::from(addr).read_array(len)?;
            buf[at..at + len].copy_from_slice(&got);
            at += len;
        }
    }
    let answer = block
        .nvme_passthru(c, &mut buf)
        .ok_or(LxError::ENOTTY)?
        .await
        .map_err(device_error)?;
    if c.data_in() {
        let mut at = 0;
        for &(addr, len) in segs {
            UserOutPtr::<u8>::from(addr).write_array(&buf[at..at + len])?;
            at += len;
        }
    }
    Ok(answer)
}

/// One command of the kernel's own to the namespace, with `data` as its
/// buffer: its answer, a status other than success an `EIO`.
async fn own(block: &Arc<dyn BlockScheme>, cmd: NvmeCommand, data: &mut [u8]) -> LxResult<u64> {
    let a = block
        .nvme_passthru(cmd, data)
        .ok_or(LxError::EOPNOTSUPP)?
        .await
        .map_err(device_error)?;
    if a.status != 0 {
        return Err(LxError::EIO);
    }
    Ok(a.result)
}

/// What a zoned namespace's zones are, in 512-byte sectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZoneGeom {
    pub zone_sectors: u64,
    pub nr_zones: u32,
    /// log2 of the namespace's block, for the LBAs of its commands.
    pub lba_shift: u32,
    pub nsid: u32,
}

impl ZoneGeom {
    fn lba(&self, sector: u64) -> u64 {
        sector >> (self.lba_shift - 9)
    }

    fn sector(&self, lba: u64) -> u64 {
        lba << (self.lba_shift - 9)
    }
}

/// From the two Identify answers: the namespace's (`id_ns`, CNS 0) and
/// its zoned command set's (`id_zns`, CNS 5 with CSI 2). `None` for zones
/// this kernel cannot use: no size, or blocks under 512 bytes.
pub fn parse_geometry(nsid: u32, id_ns: &[u8], id_zns: &[u8]) -> Option<ZoneGeom> {
    let nsze = u64::from_le_bytes(id_ns[0..8].try_into().unwrap());
    let flbas = id_ns[26];
    let format = ((flbas & 0xf) | ((flbas >> 5) & 0x3) << 4) as usize;
    if format >= 16 {
        return None;
    }
    let lba_shift = id_ns[128 + 4 * format + 2] as u32;
    let at = 2816 + 16 * format;
    let zsze = u64::from_le_bytes(id_zns[at..at + 8].try_into().unwrap());
    if !(9..32).contains(&lba_shift) || zsze == 0 {
        return None;
    }
    let nr_zones = nsze.div_ceil(zsze).min(u32::MAX as u64) as u32;
    Some(ZoneGeom {
        zone_sectors: zsze << (lba_shift - 9),
        nr_zones,
        lba_shift,
        nsid,
    })
}

/// The zones of `block`, if it is a zoned NVMe namespace: asked of the
/// namespace each time, as two Identify commands.
pub async fn zone_geometry(block: &Arc<dyn BlockScheme>) -> Option<ZoneGeom> {
    let nsid = block.nvme_nsid()?;
    let identify = |cns: u32, csi: u32| NvmeCommand {
        admin: true,
        dw: {
            let mut dw = [0u32; 16];
            dw[0] = 0x06;
            dw[1] = nsid;
            dw[10] = cns;
            dw[11] = csi << 24;
            dw
        },
    };
    let mut zns = vec![0u8; 4096];
    // Not zoned: the controller has no such Identify for this namespace.
    own(block, identify(0x05, 2), &mut zns).await.ok()?;
    let mut ns = vec![0u8; 4096];
    own(block, identify(0x00, 0), &mut ns).await.ok()?;
    parse_geometry(nsid, &ns, &zns)
}

/// Zone Send Actions (NVMe ZNS §3.4.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoneAction {
    Close = 1,
    Finish = 2,
    Open = 3,
    Reset = 4,
}

/// `action` on the zone at `sector`, or on every zone with `all`.
pub async fn zone_send(
    block: &Arc<dyn BlockScheme>,
    g: &ZoneGeom,
    action: ZoneAction,
    sector: u64,
    all: bool,
) -> LxResult<()> {
    let lba = g.lba(sector);
    let mut dw = [0u32; 16];
    dw[0] = 0x79;
    dw[1] = g.nsid;
    dw[10] = lba as u32;
    dw[11] = (lba >> 32) as u32;
    dw[13] = action as u32 | (all as u32) << 8;
    own(block, NvmeCommand { admin: false, dw }, &mut []).await?;
    Ok(())
}

/// `action` on the zones of `[sector, sector + nr_sectors)`
/// (`blkdev_zone_mgmt`): whole zones, inside the disk; a reset of all of
/// them is one reset of every zone.
pub async fn zone_range(
    block: &Arc<dyn BlockScheme>,
    g: &ZoneGeom,
    action: ZoneAction,
    sector: u64,
    nr_sectors: u64,
) -> LxResult<()> {
    let capacity = block.block_count() as u64;
    let end = sector.checked_add(nr_sectors).ok_or(LxError::EINVAL)?;
    if nr_sectors == 0 || end > capacity {
        return Err(LxError::EINVAL);
    }
    if !sector.is_multiple_of(g.zone_sectors)
        || (!nr_sectors.is_multiple_of(g.zone_sectors) && end != capacity)
    {
        return Err(LxError::EINVAL);
    }
    if action == ZoneAction::Reset && sector == 0 && end == capacity {
        return zone_send(block, g, action, 0, true).await;
    }
    let mut at = sector;
    while at < end {
        zone_send(block, g, action, at, false).await?;
        at += g.zone_sectors;
    }
    Ok(())
}

/// One zone as `BLKREPORTZONE` tells it (`struct blk_zone`, 64 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlkZone {
    pub start: u64,
    pub len: u64,
    pub wp: u64,
    pub type_: u8,
    pub cond: u8,
    pub capacity: u64,
}

impl BlkZone {
    pub fn to_bytes(&self) -> [u8; 64] {
        let mut b = [0u8; 64];
        b[0..8].copy_from_slice(&self.start.to_le_bytes());
        b[8..16].copy_from_slice(&self.len.to_le_bytes());
        b[16..24].copy_from_slice(&self.wp.to_le_bytes());
        b[24] = self.type_;
        b[25] = self.cond;
        b[32..40].copy_from_slice(&self.capacity.to_le_bytes());
        b
    }
}

/// The zone descriptors of a Zone Management Receive answer (`report`: a
/// 64-byte header, then 64 bytes a zone), at most `max` of them
/// (`nvme_zone_parse_entry`).
pub fn parse_report(g: &ZoneGeom, report: &[u8], max: usize) -> Vec<BlkZone> {
    let told = u64::from_le_bytes(report[0..8].try_into().unwrap()) as usize;
    let fit = (report.len() / 64).saturating_sub(1);
    (0..told.min(fit).min(max))
        .map(|i| {
            let d = &report[64 + 64 * i..128 + 64 * i];
            let q = |at: usize| u64::from_le_bytes(d[at..at + 8].try_into().unwrap());
            BlkZone {
                start: g.sector(q(16)),
                len: g.zone_sectors,
                wp: g.sector(q(24)),
                type_: d[0] & 0xf,
                cond: d[1] >> 4,
                capacity: g.sector(q(8)),
            }
        })
        .collect()
}

/// Up to `max` zones from the one holding `sector`.
pub async fn report_zones(
    block: &Arc<dyn BlockScheme>,
    g: &ZoneGeom,
    sector: u64,
    max: usize,
) -> LxResult<Vec<BlkZone>> {
    let mut zones = Vec::new();
    let capacity = block.block_count() as u64;
    let mut at = sector - sector % g.zone_sectors;
    // A page of descriptors at a time: 63 of them.
    let mut buf = vec![0u8; 4096];
    while zones.len() < max && at < capacity {
        let lba = g.lba(at);
        let mut dw = [0u32; 16];
        dw[0] = 0x7a;
        dw[1] = g.nsid;
        dw[10] = lba as u32;
        dw[11] = (lba >> 32) as u32;
        dw[12] = (buf.len() / 4 - 1) as u32;
        // Report zones, all of them, partial: the count is what fits.
        dw[13] = 1 << 16;
        buf.fill(0);
        own(block, NvmeCommand { admin: false, dw }, &mut buf).await?;
        let got = parse_report(g, &buf, max - zones.len());
        let Some(last) = got.last() else {
            break;
        };
        at = last.start + g.zone_sectors;
        zones.extend(got);
    }
    Ok(zones)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_character_node_of_a_namespace_is_its_ng() {
        assert_eq!(ng_name("nvme0n1").as_deref(), Some("ng0n1"));
        assert_eq!(ng_name("nvme12n3").as_deref(), Some("ng12n3"));
        assert_eq!(ng_name("nvme0n1p1"), None, "a partition has none");
        assert_eq!(ng_name("sda"), None);
        assert_eq!(ng_name("nvmen1"), None);
    }

    #[test]
    fn the_ioctl_numbers_are_linuxs() {
        // _IOWR('N', nr, size): dir 3 << 30, size << 16, 'N' << 8, nr.
        let iowr = |nr: u32, size: u32| 3 << 30 | size << 16 | 0x4e << 8 | nr;
        assert_eq!(NVME_IOCTL_ADMIN_CMD, iowr(0x41, 72));
        assert_eq!(NVME_IOCTL_IO_CMD, iowr(0x43, 72));
        assert_eq!(NVME_IOCTL_IO64_CMD, iowr(0x48, 80));
        assert_eq!(NVME_URING_CMD_IO, iowr(0x80, 72));
        assert_eq!(NVME_URING_CMD_ADMIN_VEC, iowr(0x83, 72));
        let io = |dir: u32, nr: u32, size: u32| dir << 30 | size << 16 | 0x12 << 8 | nr;
        assert_eq!(BLKREPORTZONE, io(3, 130, 16));
        assert_eq!(BLKRESETZONE, io(1, 131, 16));
        assert_eq!(BLKGETZONESZ, io(2, 132, 4));
        assert_eq!(BLKFINISHZONE, io(1, 136, 16));
    }

    fn cmd(opcode: u8, cns: u32) -> UserCmd {
        let mut c = UserCmd {
            opcode,
            ..UserCmd::default()
        };
        c.cdw10_15[0] = cns;
        c
    }

    #[test]
    fn a_program_without_sys_admin_identifies_and_reads_but_writes_only_open_for_writing() {
        let ro = Asker {
            sys_admin: false,
            writable: false,
        };
        let rw = Asker {
            writable: true,
            ..ro
        };
        assert!(allowed(true, &cmd(0x06, 0), ro), "identify namespace");
        assert!(!allowed(true, &cmd(0x06, 0x02), ro), "the namespace list");
        assert!(!allowed(true, &cmd(0x80, 0), rw), "format NVM");
        assert!(allowed(false, &cmd(0x02, 0), ro), "read");
        assert!(!allowed(false, &cmd(0x01, 0), ro), "write, read-only");
        assert!(allowed(false, &cmd(0x01, 0), rw));
        assert!(!allowed(false, &cmd(0x99, 0), rw), "vendor specific");
        let root = Asker {
            sys_admin: true,
            writable: false,
        };
        assert!(allowed(true, &cmd(0x80, 0), root));
    }

    #[test]
    fn a_command_is_read_as_the_structure_lays_it_out() {
        let mut b = [0u8; 80];
        b[0] = 0x02;
        b[4..8].copy_from_slice(&1u32.to_le_bytes());
        b[24..32].copy_from_slice(&0x7000u64.to_le_bytes());
        b[36..40].copy_from_slice(&8192u32.to_le_bytes());
        b[40..44].copy_from_slice(&16u32.to_le_bytes());
        b[48..52].copy_from_slice(&15u32.to_le_bytes());
        let c = UserCmd::parse(&b);
        assert_eq!((c.opcode, c.nsid, c.addr, c.data_len), (2, 1, 0x7000, 8192));
        let n = c.command(false);
        assert_eq!((n.dw[0], n.dw[1], n.dw[10], n.dw[12]), (2, 1, 16, 15));
        assert!(n.data_in() && !n.data_out());
    }

    fn identify_pair(nsze: u64, ds: u8, zsze: u64) -> (Vec<u8>, Vec<u8>) {
        let mut ns = vec![0u8; 4096];
        ns[0..8].copy_from_slice(&nsze.to_le_bytes());
        ns[26] = 1; // format 1
        ns[128 + 4 + 2] = ds;
        let mut zns = vec![0u8; 4096];
        zns[2816 + 16..2816 + 24].copy_from_slice(&zsze.to_le_bytes());
        (ns, zns)
    }

    #[test]
    fn the_zones_are_in_sectors_whatever_the_block() {
        let (ns, zns) = identify_pair(1 << 20, 12, 1 << 14);
        let g = parse_geometry(1, &ns, &zns).unwrap();
        assert_eq!(g.zone_sectors, (1 << 14) * 8);
        assert_eq!(g.nr_zones, 64);
        assert_eq!(g.lba(g.zone_sectors), 1 << 14);
        let (ns, zns) = identify_pair(1000, 9, 300);
        let g = parse_geometry(1, &ns, &zns).unwrap();
        assert_eq!(
            (g.zone_sectors, g.nr_zones),
            (300, 4),
            "a short last zone counts"
        );
        let (ns, zns) = identify_pair(1000, 9, 0);
        assert_eq!(parse_geometry(1, &ns, &zns), None);
    }

    #[test]
    fn a_report_turns_into_zones_and_stops_at_what_it_said() {
        let g = ZoneGeom {
            zone_sectors: 64,
            nr_zones: 4,
            lba_shift: 12,
            nsid: 1,
        };
        let mut r = vec![0u8; 64 * 4];
        r[0..8].copy_from_slice(&2u64.to_le_bytes());
        for i in 0..3usize {
            let d = &mut r[64 + 64 * i..128 + 64 * i];
            d[0] = 2;
            d[1] = 0x10 * (i as u8 + 1);
            d[8..16].copy_from_slice(&8u64.to_le_bytes());
            d[16..24].copy_from_slice(&(8 * i as u64).to_le_bytes());
            d[24..32].copy_from_slice(&(8 * i as u64 + 1).to_le_bytes());
        }
        let z = parse_report(&g, &r, 10);
        assert_eq!(z.len(), 2, "the header said two");
        assert_eq!(
            z[1],
            BlkZone {
                start: 64,
                len: 64,
                wp: 72,
                type_: 2,
                cond: 2,
                capacity: 64
            }
        );
        assert_eq!(parse_report(&g, &r, 1).len(), 1);
        assert_eq!(z[0].to_bytes()[25], 1);
    }
}
