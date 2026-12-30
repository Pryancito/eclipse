//! The `ioctl(2)` requests Landlock has a say in: `hook_file_ioctl`'s
//! check of a device opened without `IOCTL_DEV`, and `FIGETBSZ`, one of
//! the requests every file answers, which it lets through.

use super::*;

/// `FIGETBSZ`: `_IO(0x00, 2)`.
pub(super) const FIGETBSZ: usize = 2;

/// `is_masked_device_ioctl`: the requests `do_vfs_ioctl` answers for every
/// file, which Landlock lets through on a device opened without
/// `IOCTL_DEV`.
fn unmasked(request: u32) -> bool {
    matches!(
        request,
        0x5451 // FIOCLEX
            | 0x5450 // FIONCLEX
            | 0x5421 // FIONBIO
            | 0x5452 // FIOASYNC
            | 0x5460 // FIOQSIZE
            | 0xC004_5877 // FIFREEZE
            | 0xC004_5878 // FITHAW
            | 0xC020_660B // FS_IOC_FIEMAP
            | 2 // FIGETBSZ
            | 0x4004_9409 // FICLONE
            | 0x4020_940D // FICLONERANGE
            | 0xC018_9436 // FIDEDUPERANGE
            | 0x8011_1500 // FS_IOC_GETFSUUID
            | 0x8081_1501 // FS_IOC_GETFSSYSFSPATH
    )
}

/// `hook_file_ioctl`: a device opened without `IOCTL_DEV` answers only the
/// requests every file answers at the VFS layer (`EACCES`, logged against
/// whoever opened it).
pub(super) fn check(file_like: &Arc<dyn FileLike>, request: u32) -> LxResult<()> {
    let Some(file) = file_like.downcast_ref::<File>() else {
        return Ok(());
    };
    let ioctl_dev = linux_object::landlock::access_fs::IOCTL_DEV;
    if file.landlock_allowed() & ioctl_dev == 0
        && !unmasked(request)
        && file
            .inode()
            .metadata()
            .is_ok_and(|m| matches!(m.type_, FileType::CharDevice | FileType::BlockDevice))
        && !file.landlock_optional(ioctl_dev, Some(request))
    {
        return Err(LxError::EACCES);
    }
    Ok(())
}

/// `FIGETBSZ`: the block size of the filesystem the file is on, as an
/// `int`; what is on no filesystem (a pipe, a socket) is on one of a page.
pub(super) fn figetbsz(file_like: &Arc<dyn FileLike>, arg: usize) -> SysResult {
    let size = file_like
        .downcast_ref::<File>()
        .and_then(|f| f.inode().metadata().ok())
        .map_or(4096, |m| if m.blk_size == 0 { 4096 } else { m.blk_size });
    let mut out: UserOutPtr<i32> = arg.into();
    out.write(size.min(i32::MAX as usize) as i32)?;
    Ok(0)
}
