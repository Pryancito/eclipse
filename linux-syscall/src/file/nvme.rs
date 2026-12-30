//! The NVMe passthrough ioctls (`NVME_IOCTL_*`) and the zone ioctls of a
//! zoned disk (`BLKREPORTZONE`, `BLKRESETZONE`...): they wait for the disk's
//! driver, so they are answered here, asleep, before the synchronous
//! `io_control` of the node.

use super::*;
use alloc::vec::Vec;
use core::convert::TryInto;
use kernel_hal::drivers::scheme::BlockScheme;
use linux_object::fs::devfs::nvme as dev;
use linux_object::fs::devfs::BlockDev;

/// `BLK_ZONE_REP_CAPACITY`: the zones' `capacity` is filled in.
const BLK_ZONE_REP_CAPACITY: u32 = 1 << 0;

impl Syscall<'_> {
    /// `request` on `file_like`, when it is one of these on a node they are
    /// for; `None` for the rest of `ioctl` to answer.
    pub(super) async fn nvme_ioctl(
        &self,
        file_like: &Arc<dyn FileLike>,
        request: u32,
        arg: usize,
    ) -> Option<SysResult> {
        match request {
            dev::NVME_IOCTL_ID
            | dev::NVME_IOCTL_ADMIN_CMD
            | dev::NVME_IOCTL_IO_CMD
            | dev::NVME_IOCTL_ADMIN64_CMD
            | dev::NVME_IOCTL_IO64_CMD
            | dev::NVME_IOCTL_IO64_CMD_VEC => {
                let file = file_like.downcast_ref::<File>()?;
                let block = dev::nvme_disk(&file.inode())?;
                Some(self.nvme_user_cmd(file, &block, request, arg).await)
            }
            dev::BLKREPORTZONE
            | dev::BLKRESETZONE
            | dev::BLKOPENZONE
            | dev::BLKCLOSEZONE
            | dev::BLKFINISHZONE
            | dev::BLKGETZONESZ
            | dev::BLKGETNRZONES => {
                let file = file_like.downcast_ref::<File>()?;
                let inode = file.inode();
                let node = inode.downcast_ref::<BlockDev>()?;
                Some(zone_ioctl(file, node, request, arg).await)
            }
            _ => None,
        }
    }

    /// `nvme_user_cmd` and `nvme_user_cmd64`: the command at `arg`, its
    /// status the call's answer (0, or the positive NVMe status) and its
    /// result written back into the structure.
    async fn nvme_user_cmd(
        &self,
        file: &File,
        block: &Arc<dyn BlockScheme>,
        request: u32,
        arg: usize,
    ) -> SysResult {
        let nsid = block.nvme_nsid().ok_or(LxError::ENOTTY)?;
        if request == dev::NVME_IOCTL_ID {
            return Ok(nsid as usize);
        }
        let wide = matches!(
            request,
            dev::NVME_IOCTL_ADMIN64_CMD | dev::NVME_IOCTL_IO64_CMD | dev::NVME_IOCTL_IO64_CMD_VEC
        );
        let admin = matches!(
            request,
            dev::NVME_IOCTL_ADMIN_CMD | dev::NVME_IOCTL_ADMIN64_CMD
        );
        let vectored = request == dev::NVME_IOCTL_IO64_CMD_VEC;
        let size = if wide { 80 } else { 72 };
        let raw = UserInPtr::<u8>::from(arg).read_array(size)?;
        let cmd = dev::UserCmd::parse(&raw);
        let segs = dev::segments(cmd.addr, cmd.data_len, vectored)?;
        let who = dev::Asker {
            sys_admin: self
                .linux_process()
                .capable(linux_object::process::CAP_SYS_ADMIN),
            writable: file.flags().writable(),
        };
        let a = dev::run(block, admin, &cmd, &segs, who).await?;
        if wide {
            UserOutPtr::<u64>::from(arg + 72).write(a.result)?;
        } else {
            UserOutPtr::<u32>::from(arg + 68).write(a.result as u32)?;
        }
        Ok(a.status as usize)
    }
}

/// The zone ioctls (`blkdev_report_zones_ioctl`, `blkdev_zone_mgmt_ioctl`):
/// on a disk with no zones the sizes are 0 and the rest `ENOTTY`.
async fn zone_ioctl(file: &File, node: &BlockDev, request: u32, arg: usize) -> SysResult {
    let block = node.block().clone();
    let g = dev::zone_geometry(&block).await;
    match request {
        dev::BLKGETZONESZ => {
            let v = g.map_or(0, |g| g.zone_sectors.min(u32::MAX as u64) as u32);
            UserOutPtr::<u32>::from(arg).write(v)?;
            return Ok(0);
        }
        dev::BLKGETNRZONES => {
            UserOutPtr::<u32>::from(arg).write(g.map_or(0, |g| g.nr_zones))?;
            return Ok(0);
        }
        _ => {}
    }
    let g = g.ok_or(LxError::ENOTTY)?;
    if request == dev::BLKREPORTZONE {
        let head = UserInPtr::<u8>::from(arg).read_array(16)?;
        let sector = u64::from_le_bytes(head[0..8].try_into().unwrap());
        let want = u32::from_le_bytes(head[8..12].try_into().unwrap());
        if want == 0 {
            return Err(LxError::EINVAL);
        }
        let zones = if sector >= block.block_count() as u64 {
            Vec::new()
        } else {
            let max = want.min(g.nr_zones) as usize;
            dev::report_zones(&block, &g, sector, max).await?
        };
        let mut out = Vec::with_capacity(zones.len() * 64);
        for z in &zones {
            out.extend_from_slice(&z.to_bytes());
        }
        UserOutPtr::<u8>::from(arg + 16).write_array(&out)?;
        let mut tail = [0u8; 8];
        tail[0..4].copy_from_slice(&(zones.len() as u32).to_le_bytes());
        tail[4..8].copy_from_slice(&BLK_ZONE_REP_CAPACITY.to_le_bytes());
        UserOutPtr::<u8>::from(arg + 8).write_array(&tail)?;
        return Ok(0);
    }
    if !file.flags().writable() {
        return Err(LxError::EBADF);
    }
    if node.read_only() {
        return Err(LxError::EPERM);
    }
    let range = UserInPtr::<u8>::from(arg).read_array(16)?;
    let sector = u64::from_le_bytes(range[0..8].try_into().unwrap());
    let nr = u64::from_le_bytes(range[8..16].try_into().unwrap());
    let action = match request {
        dev::BLKRESETZONE => dev::ZoneAction::Reset,
        dev::BLKOPENZONE => dev::ZoneAction::Open,
        dev::BLKCLOSEZONE => dev::ZoneAction::Close,
        _ => dev::ZoneAction::Finish,
    };
    dev::zone_range(&block, &g, action, sector, nr).await?;
    Ok(0)
}
