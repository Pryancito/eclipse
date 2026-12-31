//! File status
//!
//! - stat
//! - lstat
//! - fstat(at)

use super::*;
use crate::file::dir::AT_STATX_SYNC_TYPE;
use linux_object::fs::vfs::{FileType, INode, Metadata};

/// `STATX__RESERVED`: the mask bit kept for a future `struct statx`
/// extension, `EINVAL` to ask for.
const STATX__RESERVED: u32 = 0x8000_0000;

/// `getname_maybe_null`: the name of a `stat` call, where `AT_EMPTY_PATH`
/// lets a NULL pointer stand for the empty name (Linux 6.11+). Without the
/// flag a NULL name is a bad address like any other.
fn name_maybe_null(
    name: &UserInPtr<u8>,
    raw_flags: usize,
) -> LxResult<alloc::borrow::Cow<'static, str>> {
    if name.is_null() && raw_flags & AtFlags::EMPTY_PATH.bits() != 0 {
        return Ok(alloc::borrow::Cow::Borrowed(""));
    }
    Ok(name.as_c_path()?)
}

impl Syscall<'_> {
    /// Works exactly like the stat syscall, but if the file in question is a symbolic link,
    /// information on the link is returned rather than its target.
    /// - `path` – full path to file
    /// - `stat_ptr` – pointer to stat buffer
    pub fn sys_lstat(&self, path: UserInPtr<u8>, stat_ptr: UserOutPtr<Stat>) -> SysResult {
        self.sys_fstatat(
            FileDesc::CWD,
            path,
            stat_ptr,
            AtFlags::SYMLINK_NOFOLLOW.bits(),
        )
    }

    /// Works exactly like the stat syscall except a file descriptor (fd) is provided instead of a path.
    /// - `fd` – file descriptor
    /// - `stat_ptr` – pointer to stat buffer
    pub fn sys_fstat(&self, fd: FileDesc, mut stat_ptr: UserOutPtr<Stat>) -> SysResult {
        info!("fstat: fd={:?}, stat_ptr={:?}", fd, stat_ptr);

        // Every descriptor can be stat'ed, not just the ones backed by an
        // inode: `get_file_like` covers sockets (S_IFSOCK) and the anonymous
        // objects (eventfd, epoll, timerfd...) too. Restricting this to
        // regular files made `fstat` on a socket fail -- and musl implements
        // `fstat` as `fstatat(fd, "", AT_EMPTY_PATH)`, so it failed for every
        // caller, Firefox's IPC channel checks among them.
        let proc = self.linux_process();
        let file_like = proc.get_file_like(fd)?;
        linux_object::fs::fuse::refresh_file(&file_like)?;
        let mut meta = file_like.metadata()?;
        proc.view_metadata(&mut meta);
        stat_ptr.write(meta.into())?;
        Ok(0)
    }

    /// get file status relative to a directory file descriptor
    pub fn sys_fstatat(
        &self,
        dirfd: FileDesc,
        path: UserInPtr<u8>,
        mut stat_ptr: UserOutPtr<Stat>,
        flags: usize,
    ) -> SysResult {
        let mut stat = self.stat_metadata(dirfd, path, flags)?;
        self.linux_process().view_metadata(&mut stat);
        stat_ptr.write(stat.into())?;
        Ok(0)
    }

    /// The lookup half of the whole `stat` family: everything up to the point
    /// where the answer has to be laid out for one particular ABI.
    ///
    /// This is Linux's `vfs_fstatat`, split off for the reason Linux splits
    /// it: the 32-bit `stat64` family asks exactly this question and then
    /// writes a different structure (`cp_new_stat` against `cp_new_stat64`).
    /// Sharing the lookup is not tidiness. The `AT_EMPTY_PATH` arm below is a
    /// correctness fix that took a Firefox bug to find, and a second copy of
    /// this function would be a second place for it to be missing.
    pub(crate) fn stat_metadata(
        &self,
        dirfd: FileDesc,
        path: UserInPtr<u8>,
        flags: usize,
    ) -> Result<Metadata, LxError> {
        // `getname_maybe_null` reads the name before `vfs_statx` looks at
        // the flags, and under `AT_EMPTY_PATH` a NULL name is the empty one
        // (Linux 6.11+).
        let path = name_maybe_null(&path, flags)?;
        let path: &str = &path;
        let flags = at_flags(flags, FSTATAT_FLAGS)?;
        info!(
            "fstatat: dirfd={:?}, path={:?}, flags={:?}",
            dirfd, path, flags
        );

        let follow = !flags.contains(AtFlags::SYMLINK_NOFOLLOW);
        let proc = self.linux_process();
        // AT_EMPTY_PATH with an empty path names `dirfd` itself. This is not a
        // corner case: musl implements `fstat(fd, ...)` exactly this way, so
        // without it `fstat` fails on every descriptor that is not a regular
        // file — sockets included, which is what Firefox stats on the handles
        // it receives over its IPC channels.
        if flags.contains(AtFlags::EMPTY_PATH) && path.is_empty() {
            if dirfd == FileDesc::CWD {
                let inode = proc.working_directory()?.0;
                linux_object::fs::fuse::refresh(&inode)?;
                Ok(inode.metadata()?)
            } else {
                let file_like = proc.get_file_like(dirfd)?;
                linux_object::fs::fuse::refresh_file(&file_like)?;
                file_like.metadata()
            }
        } else {
            let inode = proc.lookup_inode_at(dirfd, path, follow)?;
            linux_object::fs::flush_before_stat(&inode);
            linux_object::fs::fuse::refresh(&inode)?;
            Ok(inode.metadata()?)
        }
    }

    /// Returns information about a file in a structure named stat.
    /// - `path` – pointer to the name of the file
    /// - `stat_ptr` –  pointer to the structure to receive file information
    pub fn sys_stat(&self, path: UserInPtr<u8>, stat_ptr: UserOutPtr<Stat>) -> SysResult {
        self.sys_fstatat(FileDesc::CWD, path, stat_ptr, 0)
    }

    /// statx system call
    pub fn sys_statx(
        &self,
        dirfd: FileDesc,
        pathname: UserInPtr<u8>,
        flags: usize,
        mask: u32,
        mut statxbuf: UserOutPtr<Statx>,
    ) -> SysResult {
        // `SYSCALL_DEFINE5(statx)` reads the name, then `do_statx` refuses
        // a reserved mask bit and both sync types at once, and then
        // `vfs_statx` the flags.
        let path = name_maybe_null(&pathname, flags)?;
        let path: &str = &path;
        if mask & STATX__RESERVED != 0 || flags & AT_STATX_SYNC_TYPE == AT_STATX_SYNC_TYPE {
            return Err(LxError::EINVAL);
        }
        // `AT_STATX_DONT_SYNC`: a FUSE file's attributes as the kernel has
        // them, without asking the server again.
        let dont_sync = flags & 0x4000 != 0;
        let refresh = |inode: &Arc<dyn INode>| {
            if dont_sync {
                Ok(())
            } else {
                linux_object::fs::fuse::refresh(inode)
            }
        };
        let flags = at_flags(flags, STATX_FLAGS)?;
        let follow = !flags.contains(AtFlags::SYMLINK_NOFOLLOW);
        let proc = self.linux_process();
        let (meta, inode) = if flags.contains(AtFlags::EMPTY_PATH) && path.is_empty() {
            if dirfd == FileDesc::CWD {
                let inode = proc.working_directory()?.0;
                refresh(&inode)?;
                (inode.metadata()?, Some(inode))
            } else {
                // AT_EMPTY_PATH names the descriptor itself, whatever kind it
                // is — this is the path musl's `fstat` takes.
                let file_like = proc.get_file_like(dirfd)?;
                let inode = file_like
                    .clone()
                    .downcast_arc::<linux_object::fs::File>()
                    .ok()
                    .map(|f| f.inode());
                if let Some(inode) = &inode {
                    refresh(inode)?;
                }
                (file_like.metadata()?, inode)
            }
        } else {
            let inode = proc.lookup_inode_at(dirfd, path, follow)?;
            linux_object::fs::flush_before_stat(&inode);
            refresh(&inode)?;
            (inode.metadata()?, Some(inode))
        };
        let mut meta = meta;
        proc.view_metadata(&mut meta);
        let mut x: Statx = meta.into();
        if let Some(unit) = inode
            .as_ref()
            .and_then(linux_object::fs::eclipsefs_atomic_write_unit)
        {
            x.set_atomic_write_unit(unit);
        }
        // `shmem_getattr`: the chattr flags a tmpfs keeps, in the
        // `STATX_ATTR_*` bits that share their values (immutable 0x10,
        // append 0x20, nodump 0x40).
        // A birth time where the filesystem keeps one (a tmpfs).
        if let Some(t) = inode.as_ref().and_then(|i| i.birth_time()) {
            x.stx_btime.tv_sec = t.sec;
            x.stx_btime.tv_nsec = t.nsec as u32;
            x.stx_mask |= 0x800; // STATX_BTIME
        }
        // `STATX_ATTR_VERITY` too, on a filesystem that has verity.
        if let Some(fl) = inode.as_ref().and_then(|i| i.fs_flags()) {
            let verity = linux_object::fs::FS_VERITY_FL;
            // And compressed (`FS_COMPR_FL`, 0x4, `chattr +c`; generic/424).
            x.stx_attributes |= (fl & (0x74 | verity)) as u64;
            x.stx_attributes_mask |= 0x74;
            if inode
                .as_ref()
                .is_some_and(|i| linux_object::fs::verity_target(i).is_some())
            {
                x.stx_attributes_mask |= verity as u64;
            }
        }
        // `STATX_ATTR_MOUNT_ROOT`: whether this is the root of the mount
        // the walk ended in.
        x.stx_attributes_mask |= STATX_ATTR_MOUNT_ROOT;
        let ino = x.stx_ino as usize;
        if inode
            .as_ref()
            .is_some_and(|i| linux_object::fs::is_mount_root(i, ino))
        {
            x.stx_attributes |= STATX_ATTR_MOUNT_ROOT;
        }
        // `struct statx` is the same 256 bytes in both ABIs --- it was
        // designed that way --- but on i386 a `long long` is aligned to 4,
        // so a 32-bit program's `struct statx *` is 4-aligned and the typed
        // write would answer EFAULT for a pointer Linux accepts. See
        // [`crate::narrow`].
        crate::narrow::wide_put_unaligned(self.narrow_abi(), &mut statxbuf, x)?;
        Ok(0)
    }
}

/// `STATX_ATTR_MOUNT_ROOT`.
const STATX_ATTR_MOUNT_ROOT: u64 = 0x2000;

/// `struct timespec` as `struct stat` carries it.
///
/// `tv_sec` is a **signed** `long` in the kernel ABI, and this used to be
/// `linux_object::time::TimeSpec`, whose `sec` is a `usize`. Same sixteen
/// bytes, opposite reading of the top bit: a timestamp before 1970 -- which a
/// filesystem stores signed, and which arrives here signed -- came out of
/// `stat` as roughly 584 billion years in the future. `statx`, in this same
/// file, always had it right (`stx_atime.tv_sec` is an `i64`), which is how
/// the two answers to the same question came to disagree.
#[cfg(not(target_arch = "mips"))]
#[repr(C)]
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub struct TimeSpec {
    /// seconds, signed: times before the epoch are negative
    pub sec: i64,
    /// nanoseconds
    pub nsec: i64,
}

#[cfg(not(target_arch = "mips"))]
impl From<linux_object::fs::vfs::Timespec> for TimeSpec {
    fn from(t: linux_object::fs::vfs::Timespec) -> Self {
        TimeSpec {
            sec: t.sec,
            nsec: i64::from(t.nsec),
        }
    }
}

#[cfg(target_arch = "mips")]
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub struct TimeSpec {
    pub sec: i32,
    pub nsec: i32,
}

#[cfg(target_arch = "mips")]
impl From<linux_object::fs::vfs::TimeSpec> for TimeSpec {
    fn from(t: TimeSpec) -> Self {
        TimeSpec {
            sec: t.sec as _,
            nsec: t.nsec as _,
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[repr(C)]
#[derive(Debug)]
pub struct Stat {
    /// ID of device containing file
    dev: u64,
    /// inode number
    ino: u64,
    /// number of hard links
    nlink: u64,

    /// file type and mode
    mode: StatMode,
    /// user ID of owner
    uid: u32,
    /// group ID of owner
    gid: u32,
    /// padding
    _pad0: u32,
    /// device ID (if special file)
    rdev: u64,
    /// total size, in bytes
    size: u64,
    /// blocksize for filesystem I/O
    blksize: u64,
    /// number of 512B blocks allocated
    blocks: u64,

    /// last access time
    atime: TimeSpec,
    /// last modification time
    mtime: TimeSpec,
    /// last status change time
    ctime: TimeSpec,
}

#[cfg(target_arch = "mips")]
#[repr(C)]
#[derive(Debug)]
pub struct Stat {
    /// ID of device containing file
    dev: u64,
    /// padding
    _pad0: u64,
    /// inode number
    ino: u64,
    /// file type and mode
    mode: StatMode,
    /// number of hard links
    nlink: u32,

    /// user ID of owner
    uid: u32,
    /// group ID of owner
    gid: u32,
    /// device ID (if special file)
    rdev: u64,
    /// padding
    _pad1: u64,
    /// total size, in bytes
    size: u64,

    /// last access time
    atime: TimeSpec,
    /// last modification time
    mtime: TimeSpec,
    /// last status change time
    ctime: TimeSpec,

    /// blocksize for filesystem I/O
    blksize: u32,
    /// padding
    _pad2: u32,
    /// number of 512B blocks allocated
    blocks: u64,
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "mips")))]
#[repr(C)]
#[derive(Debug)]
pub struct Stat {
    /// ID of device containing file
    dev: u64,
    /// inode number
    ino: u64,
    /// file type and mode
    mode: StatMode,
    /// number of hard links
    nlink: u32,

    /// user ID of owner
    uid: u32,
    /// group ID of owner
    gid: u32,
    /// device ID (if special file)
    rdev: u64,
    /// padding
    _pad0: u64,
    /// total size, in bytes
    size: u64,
    /// blocksize for filesystem I/O
    blksize: u32,
    /// padding
    _pad1: u32,
    /// number of 512B blocks allocated
    blocks: u64,

    /// last access time
    atime: TimeSpec,
    /// last modification time
    mtime: TimeSpec,
    /// last status change time
    ctime: TimeSpec,
}

impl From<Metadata> for Stat {
    fn from(info: Metadata) -> Self {
        Stat {
            dev: info.dev as _,
            ino: info.inode as _,
            mode: StatMode::from_type_mode(info.type_, info.mode as _),
            nlink: info.nlinks as _,
            uid: info.uid as _,
            gid: info.gid as _,
            rdev: info.rdev as _,
            size: info.size as _,
            blksize: info.blk_size as _,
            blocks: info.blocks as _,
            atime: info.atime.into(),
            mtime: info.mtime.into(),
            ctime: info.ctime.into(),
            _pad0: 0,
            #[cfg(not(target_arch = "x86_64"))]
            _pad1: 0,
            #[cfg(target_arch = "mips")]
            _pad2: 0,
        }
    }
}

bitflags! {
    pub struct StatMode: u32 {
        /// Type
        const TYPE_MASK = 0o170_000;
        /// FIFO
        const FIFO  = 0o010_000;
        /// character device
        const CHAR  = 0o020_000;
        /// directory
        const DIR   = 0o040_000;
        /// block device
        const BLOCK = 0o060_000;
        /// ordinary regular file
        const FILE  = 0o100_000;
        /// symbolic link
        const LINK  = 0o120_000;
        /// socket
        const SOCKET = 0o140_000;

        /// Set-user-ID on execution.
        const SET_UID = 0o4_000;
        /// Set-group-ID on execution.
        const SET_GID = 0o2_000;
        /// Restricted deletion flag (`S_ISVTX`), the sticky bit.
        const STICKY = 0o1_000;

        /// Read, write, execute/search by owner.
        const OWNER_MASK = 0o700;
        /// Read permission, owner.
        const OWNER_READ = 0o400;
        /// Write permission, owner.
        const OWNER_WRITE = 0o200;
        /// Execute/search permission, owner.
        const OWNER_EXEC = 0o100;

        /// Read, write, execute/search by group.
        const GROUP_MASK = 0o70;
        /// Read permission, group.
        const GROUP_READ = 0o40;
        /// Write permission, group.
        const GROUP_WRITE = 0o20;
        /// Execute/search permission, group.
        const GROUP_EXEC = 0o10;

        /// Read, write, execute/search by others.
        const OTHER_MASK = 0o7;
        /// Read permission, others.
        const OTHER_READ = 0o4;
        /// Write permission, others.
        const OTHER_WRITE = 0o2;
        /// Execute/search permission, others.
        const OTHER_EXEC = 0o1;
    }
}

impl StatMode {
    /// Every permission bit `st_mode` can carry: the twelve of `0o7777`.
    ///
    /// `S_ISVTX` (0o1000), the sticky bit, had no flag in this type at all,
    /// and `from_bits_truncate` drops what it does not know -- so the sticky
    /// bit **vanished from every stat in the system**. `/tmp` in mode 1777
    /// read back as 777, on the way out of a filesystem that stores the bit
    /// faithfully and a `chmod` that writes it. That is what `ls -ld` shows
    /// and what a program checks before it will use a shared directory.
    pub const PERMISSION_MASK: u32 = 0o7777;

    /// `st_mode`: the file type from `type_` and the permission bits from
    /// `mode`, which is the only place either may come from.
    ///
    /// The mask is not decoration. `Metadata::mode` is a `u16`, wide enough
    /// to hold `S_IFMT` bits, and a filesystem that leaves them in there --
    /// several store `st_mode` whole -- would otherwise have them read as a
    /// **type** and ORed into the answer, so one inode could come back as two
    /// kinds of file at once.
    pub(crate) fn from_type_mode(type_: FileType, mode: u16) -> Self {
        let type_ = match type_ {
            FileType::File => StatMode::FILE,
            FileType::Dir => StatMode::DIR,
            FileType::SymLink => StatMode::LINK,
            FileType::CharDevice => StatMode::CHAR,
            FileType::BlockDevice => StatMode::BLOCK,
            FileType::Socket => StatMode::SOCKET,
            FileType::NamedPipe => StatMode::FIFO,
        };
        let mode = StatMode::from_bits_truncate(u32::from(mode) & Self::PERMISSION_MASK);
        type_ | mode
    }
}

const STATX_BASIC_STATS: u32 = 0x07ff;
/// `stx_mnt_id` (`__spare2[0]`) is valid.
const STATX_MNT_ID: u32 = 0x0000_1000;
/// `stx_mnt_id` (`__spare2[0]`) is the 64-bit unique mount ID.
const STATX_MNT_ID_UNIQUE: u32 = 0x0000_4000;
/// `stx_atomic_write_unit_min`/`_max`/`_segments_max` are valid.
const STATX_WRITE_ATOMIC: u32 = 0x0001_0000;
/// The file can take `RWF_ATOMIC` writes.
const STATX_ATTR_WRITE_ATOMIC: u64 = 0x0040_0000;

/// timestamp structure for statx
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct StatxTimestamp {
    /// seconds
    pub tv_sec: i64,
    /// nanoseconds
    pub tv_nsec: u32,
    /// reserved
    pub __reserved: i32,
}

/// statx structure
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct Statx {
    /// mask
    pub stx_mask: u32,
    /// block size
    pub stx_blksize: u32,
    /// attributes
    pub stx_attributes: u64,
    /// hard links
    pub stx_nlink: u32,
    /// owner uid
    pub stx_uid: u32,
    /// owner gid
    pub stx_gid: u32,
    /// mode
    pub stx_mode: u16,
    /// spare
    pub __spare0: [u16; 1],
    /// inode number
    pub stx_ino: u64,
    /// file size
    pub stx_size: u64,
    /// number of blocks
    pub stx_blocks: u64,
    /// attributes mask
    pub stx_attributes_mask: u64,
    /// access time
    pub stx_atime: StatxTimestamp,
    /// birth time
    pub stx_btime: StatxTimestamp,
    /// change time
    pub stx_ctime: StatxTimestamp,
    /// modification time
    pub stx_mtime: StatxTimestamp,
    /// rdev major
    pub stx_rdev_major: u32,
    /// rdev minor
    pub stx_rdev_minor: u32,
    /// dev major
    pub stx_dev_major: u32,
    /// dev minor
    pub stx_dev_minor: u32,
    /// spare2
    pub __spare2: [u64; 14],
}

impl Statx {
    /// The file takes `RWF_ATOMIC` writes of `min..=max` bytes, in one
    /// segment. The fields sit in what this struct keeps as `__spare2`:
    /// after `stx_mnt_id` (8 bytes), `stx_dio_mem_align` and
    /// `stx_dio_offset_align` (4 each) and `stx_subvol` (8) come
    /// `stx_atomic_write_unit_min`, `_max` and `_segments_max` (4 each).
    pub fn set_atomic_write_unit(&mut self, (min, max): (u32, u32)) {
        self.stx_mask |= STATX_WRITE_ATOMIC;
        self.stx_attributes |= STATX_ATTR_WRITE_ATOMIC;
        self.stx_attributes_mask |= STATX_ATTR_WRITE_ATOMIC;
        self.__spare2[3] = min as u64 | (max as u64) << 32;
        self.__spare2[4] = (self.__spare2[4] & !0xffff_ffff) | 1;
    }
}

/// A packed device number taken apart as glibc's `major()` and `minor()` do,
/// so `statx` says what `stat` does: an anonymous device can have a minor
/// past 255 ([`rcore_fs::vfs::anon_dev`]), which goes above the major.
fn split_dev(dev: usize) -> (u32, u32) {
    let dev = dev as u64;
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    (major as u32, minor as u32)
}

impl From<Metadata> for Statx {
    fn from(info: Metadata) -> Self {
        let (dev_major, dev_minor) = split_dev(info.dev);
        let (rdev_major, rdev_minor) = split_dev(info.rdev);
        let mut spare2 = [0; 14];
        // `__spare2[0]` (offset 0x90) is `stx_mnt_id` (`include/uapi/linux/stat.h`).
        // systemd 261+ (`libudev.so.1` on Ubuntu 26.10) calls `xstatx_full()` from
        // `chaseat()` and `dir_fd_is_root()` with `XSTATX_MNT_ID_BEST` /
        // `STATX_MNT_ID`, and fails with `-EUNATCH` ("statx() did not return either
        // STATX_MNT_ID or STATX_MNT_ID_UNIQUE.") if neither bit is set in `stx_mask`,
        // preventing `libinput` from discovering any mouse or keyboard in `/sys`.
        spare2[0] = (info.dev as u64).wrapping_add(1);

        Statx {
            stx_mask: STATX_BASIC_STATS | STATX_MNT_ID | STATX_MNT_ID_UNIQUE,
            stx_blksize: info.blk_size as u32,
            stx_attributes: 0,
            stx_nlink: info.nlinks as u32,
            stx_uid: info.uid as u32,
            stx_gid: info.gid as u32,
            stx_mode: StatMode::from_type_mode(info.type_, info.mode as _).bits() as u16,
            __spare0: [0; 1],
            stx_ino: info.inode as u64,
            stx_size: info.size as u64,
            stx_blocks: info.blocks as u64,
            stx_attributes_mask: 0,
            stx_atime: StatxTimestamp {
                tv_sec: info.atime.sec,
                tv_nsec: info.atime.nsec as u32,
                __reserved: 0,
            },
            stx_btime: StatxTimestamp {
                tv_sec: info.ctime.sec,
                tv_nsec: info.ctime.nsec as u32,
                __reserved: 0,
            },
            stx_ctime: StatxTimestamp {
                tv_sec: info.ctime.sec,
                tv_nsec: info.ctime.nsec as u32,
                __reserved: 0,
            },
            stx_mtime: StatxTimestamp {
                tv_sec: info.mtime.sec,
                tv_nsec: info.mtime.nsec as u32,
                __reserved: 0,
            },
            stx_rdev_major: rdev_major,
            stx_rdev_minor: rdev_minor,
            stx_dev_major: dev_major,
            stx_dev_minor: dev_minor,
            __spare2: spare2,
        }
    }
}

#[cfg(test)]
mod nofollow_tests;

#[cfg(test)]
mod pipe_tests;

#[cfg(test)]
mod fd_link_tests;

#[cfg(test)]
mod dev_tests;
#[cfg(test)]
mod devpts_tests;
#[cfg(test)]
mod empty_path_tests;
#[cfg(test)]
mod attr_tests;
#[cfg(test)]
mod fdinfo_tests;
#[cfg(test)]
mod magic_link_tests;
#[cfg(test)]
mod opened_path_tests;
#[cfg(test)]
mod proc_link_stat_tests;
#[cfg(test)]
mod proc_owner_tests;
#[cfg(test)]
mod search_tests;

#[cfg(all(test, target_arch = "x86_64"))]
mod abi_tests {
    use super::*;
    use core::mem::{align_of, offset_of, size_of};

    #[test]
    fn the_atomic_write_unit_lands_where_linux_reads_it() {
        let t = StatxTimestamp {
            tv_sec: 0,
            tv_nsec: 0,
            __reserved: 0,
        };
        let mut x = Statx {
            stx_mask: 0,
            stx_blksize: 0,
            stx_attributes: 0,
            stx_nlink: 0,
            stx_uid: 0,
            stx_gid: 0,
            stx_mode: 0,
            __spare0: [0; 1],
            stx_ino: 0,
            stx_size: 0,
            stx_blocks: 0,
            stx_attributes_mask: 0,
            stx_atime: t,
            stx_btime: t,
            stx_ctime: t,
            stx_mtime: t,
            stx_rdev_major: 0,
            stx_rdev_minor: 0,
            stx_dev_major: 0,
            stx_dev_minor: 0,
            __spare2: [0; 14],
        };
        x.set_atomic_write_unit((4096, 1 << 20));
        // `__spare2[i]` is the little-endian u64 at 0x90 + 8 * i.
        let u32_at = |o: usize| {
            let w = x.__spare2[(o - 0x90) / 8];
            (w >> (8 * ((o - 0x90) % 8))) as u32
        };
        // stx_atomic_write_unit_min, _max, _segments_max (include/uapi/linux/stat.h).
        assert_eq!(
            (u32_at(0xa8), u32_at(0xac), u32_at(0xb0)),
            (4096, 1 << 20, 1)
        );
        assert_eq!(x.stx_mask & 0x0001_0000, 0x0001_0000);
        assert_eq!(x.stx_attributes & 0x0040_0000, 0x0040_0000);
        // `stx_attributes` is only readable through `stx_attributes_mask`:
        // a bit the mask does not carry is one the filesystem said nothing
        // about, so a program reading this the way the uapi tells it to
        // ignores `STATX_ATTR_WRITE_ATOMIC` unless it is in both.
        assert_eq!(x.stx_attributes_mask & 0x0040_0000, 0x0040_0000);
        assert_eq!(offset_of!(Statx, __spare2), 0x90);
        assert_eq!(size_of::<Statx>(), 0x100);
    }

    #[test]
    fn stat_layout_is_stable() {
        // Lock layout: userspace musl binaries depend on this size/alignment.
        assert_eq!(size_of::<Stat>(), 120);
        assert_eq!(align_of::<Stat>(), 8);
    }

    /// `struct stat`, field by field, as x86_64 Linux fixes it.
    ///
    /// The size and the alignment above are not the layout: `repr(Rust)` is
    /// free to order the fields as it likes and happens to give these same
    /// 120 bytes and the same alignment of 8, so dropping `repr(C)` from the
    /// struct left this module green. The order **is** the ABI -- musl reads
    /// `st_mode` at offset 24 and nothing tells it otherwise -- so it is
    /// pinned here offset by offset, against
    /// `arch/x86/include/uapi/asm/stat.h`.
    #[test]
    fn stat_is_the_x86_64_struct_stat_field_by_field() {
        assert_eq!(offset_of!(Stat, dev), 0);
        assert_eq!(offset_of!(Stat, ino), 8);
        assert_eq!(offset_of!(Stat, nlink), 16);
        assert_eq!(offset_of!(Stat, mode), 24);
        assert_eq!(offset_of!(Stat, uid), 28);
        assert_eq!(offset_of!(Stat, gid), 32);
        assert_eq!(offset_of!(Stat, _pad0), 36);
        assert_eq!(offset_of!(Stat, rdev), 40);
        assert_eq!(offset_of!(Stat, size), 48);
        assert_eq!(offset_of!(Stat, blksize), 56);
        assert_eq!(offset_of!(Stat, blocks), 64);
        assert_eq!(offset_of!(Stat, atime), 72);
        assert_eq!(offset_of!(Stat, mtime), 88);
        assert_eq!(offset_of!(Stat, ctime), 104);
        // Which accounts for every one of the 120 bytes: the last field is
        // sixteen long and ends exactly at the end of the struct.
        assert_eq!(offset_of!(Stat, ctime) + size_of::<TimeSpec>(), 120);
    }

    /// `struct timespec` as `struct stat` carries it: two signed longs and
    /// nothing else.
    #[test]
    fn the_timespec_of_struct_stat_is_two_signed_longs() {
        assert_eq!(size_of::<TimeSpec>(), 16);
        assert_eq!(align_of::<TimeSpec>(), 8);
        assert_eq!(offset_of!(TimeSpec, sec), 0);
        assert_eq!(offset_of!(TimeSpec, nsec), 8);
    }

    /// `struct statx` is 256 bytes with a fixed place for each field, and
    /// **nothing here pinned any of it**: not the size, not the order.
    ///
    /// It is the one of the two that a modern glibc reaches for (`stat()` is
    /// `statx()` underneath on several arches), the spare area at the end is
    /// where the fields added after this kernel live -- `stx_mnt_id` at 144,
    /// `stx_dio_mem_align` at 152 -- and userspace sizes its own buffer at
    /// 256 and reads each field straight out of it. Against
    /// `include/uapi/linux/stat.h`.
    #[test]
    fn statx_is_the_uapi_struct_statx_field_by_field() {
        assert_eq!(size_of::<Statx>(), 256);
        assert_eq!(align_of::<Statx>(), 8);
        assert_eq!(offset_of!(Statx, stx_mask), 0);
        assert_eq!(offset_of!(Statx, stx_blksize), 4);
        assert_eq!(offset_of!(Statx, stx_attributes), 8);
        assert_eq!(offset_of!(Statx, stx_nlink), 16);
        assert_eq!(offset_of!(Statx, stx_uid), 20);
        assert_eq!(offset_of!(Statx, stx_gid), 24);
        assert_eq!(offset_of!(Statx, stx_mode), 28);
        assert_eq!(offset_of!(Statx, __spare0), 30);
        assert_eq!(offset_of!(Statx, stx_ino), 32);
        assert_eq!(offset_of!(Statx, stx_size), 40);
        assert_eq!(offset_of!(Statx, stx_blocks), 48);
        assert_eq!(offset_of!(Statx, stx_attributes_mask), 56);
        // The four timestamps are in the uapi's order, which is not the
        // alphabet's and not `struct stat`'s: atime, btime, ctime, mtime.
        assert_eq!(offset_of!(Statx, stx_atime), 64);
        assert_eq!(offset_of!(Statx, stx_btime), 80);
        assert_eq!(offset_of!(Statx, stx_ctime), 96);
        assert_eq!(offset_of!(Statx, stx_mtime), 112);
        assert_eq!(offset_of!(Statx, stx_rdev_major), 128);
        assert_eq!(offset_of!(Statx, stx_rdev_minor), 132);
        assert_eq!(offset_of!(Statx, stx_dev_major), 136);
        assert_eq!(offset_of!(Statx, stx_dev_minor), 140);
        assert_eq!(offset_of!(Statx, __spare2), 144);
        // And the spare area is what fills the struct out to 256, so every
        // byte of it is accounted for.
        assert_eq!(offset_of!(Statx, __spare2) + 14 * 8, 256);
    }

    /// `struct statx_timestamp`: a signed second, an unsigned nanosecond and
    /// a reserved word, sixteen bytes in all.
    #[test]
    fn the_statx_timestamp_is_the_uapi_timestamp() {
        assert_eq!(size_of::<StatxTimestamp>(), 16);
        assert_eq!(align_of::<StatxTimestamp>(), 8);
        assert_eq!(offset_of!(StatxTimestamp, tv_sec), 0);
        assert_eq!(offset_of!(StatxTimestamp, tv_nsec), 8);
        assert_eq!(offset_of!(StatxTimestamp, __reserved), 12);
    }
}

/// What `st_mode` carries out of an inode, and what it must not.
///
/// `StatMode` is a `bitflags` set and the conversion ran `from_bits_truncate`
/// over the filesystem's `mode` -- which drops, in silence, every bit the set
/// does not name. It did not name `S_ISVTX`.
#[cfg(test)]
mod mode_tests {
    use super::*;
    use alloc::vec::Vec;

    /// The one that is visible from a shell. A sticky directory is how every
    /// shared temp directory on the system says "you may only delete your
    /// own", and it was read back as an ordinary world-writable directory.
    #[test]
    fn the_sticky_bit_survives_a_stat() {
        let mode = StatMode::from_type_mode(FileType::Dir, 0o1777);
        assert!(mode.contains(StatMode::STICKY));
        assert_eq!(mode.bits(), 0o41777, "/tmp reads as {:o}", mode.bits());
    }

    /// The test that would have caught it by construction: `st_mode`'s low
    /// twelve bits are all permission bits, so all twelve have to be named or
    /// `from_bits_truncate` eats one.
    #[test]
    fn every_permission_bit_of_0o7777_is_named() {
        let named = StatMode::SET_UID
            | StatMode::SET_GID
            | StatMode::STICKY
            | StatMode::OWNER_MASK
            | StatMode::GROUP_MASK
            | StatMode::OTHER_MASK;
        assert_eq!(named.bits(), StatMode::PERMISSION_MASK);
        // And the round trip that the conversion actually makes.
        for bit in 0..12 {
            let m = 1u16 << bit;
            assert_eq!(
                StatMode::from_type_mode(FileType::File, m).bits() & 0o7777,
                u32::from(m),
                "bit {} of the mode was dropped",
                bit
            );
        }
    }

    #[test]
    fn setuid_and_setgid_survive() {
        let mode = StatMode::from_type_mode(FileType::File, 0o6755);
        assert!(mode.contains(StatMode::SET_UID));
        assert!(mode.contains(StatMode::SET_GID));
        assert_eq!(mode.bits(), 0o106755);
    }

    /// One `S_IFMT` value each, and no two alike: userspace switches on this.
    #[test]
    fn every_file_type_gets_its_own_s_ifmt() {
        let types = [
            (FileType::File, 0o100_000),
            (FileType::Dir, 0o40_000),
            (FileType::SymLink, 0o120_000),
            (FileType::CharDevice, 0o20_000),
            (FileType::BlockDevice, 0o60_000),
            (FileType::Socket, 0o140_000),
            (FileType::NamedPipe, 0o10_000),
        ];
        let mut seen = Vec::new();
        for (type_, ifmt) in types {
            let mode = StatMode::from_type_mode(type_, 0o644);
            assert_eq!(
                (mode & StatMode::TYPE_MASK).bits(),
                ifmt,
                "{:?} reported {:o}",
                type_,
                mode.bits()
            );
            assert_eq!(mode.bits() & 0o7777, 0o644, "{:?} lost its mode", type_);
            assert!(!seen.contains(&ifmt), "{:?} shares its S_IFMT", type_);
            seen.push(ifmt);
        }
    }

    /// The invariant that makes `type_ | mode` and `type_ ^ mode` the same
    /// answer.
    ///
    /// The conversion ends in an `or`, and putting an `xor` there passes
    /// green: the two halves can never light the same bit, so the two
    /// operators agree on every input. That is not a coincidence to leave
    /// unwritten -- the mask confines `mode` to `0o7777` and every `S_IFMT`
    /// value sits above it -- because the day either half reaches into the
    /// other's ground the two stop agreeing, and an inode comes back with a
    /// permission bit cancelling part of its own type.
    #[test]
    fn the_type_bits_and_the_permission_bits_never_share_ground() {
        assert_eq!(
            StatMode::TYPE_MASK.bits() & StatMode::PERMISSION_MASK,
            0,
            "S_IFMT and the permission bits now overlap"
        );
        let types = [
            ("S_IFREG", StatMode::FILE),
            ("S_IFDIR", StatMode::DIR),
            ("S_IFLNK", StatMode::LINK),
            ("S_IFCHR", StatMode::CHAR),
            ("S_IFBLK", StatMode::BLOCK),
            ("S_IFSOCK", StatMode::SOCKET),
            ("S_IFIFO", StatMode::FIFO),
        ];
        for (name, type_) in types {
            assert_eq!(
                type_.bits() & StatMode::PERMISSION_MASK,
                0,
                "{} reaches into the permission bits",
                name
            );
            assert_eq!(
                type_.bits() & StatMode::TYPE_MASK.bits(),
                type_.bits(),
                "{} is not inside S_IFMT",
                name
            );
        }
    }

    /// `Metadata::mode` is a `u16`, wide enough for the `S_IFMT` bits, and
    /// filesystems that store `st_mode` whole do leave them in it. Without
    /// the mask those are read as a type and ORed in, so one inode comes back
    /// as two kinds of file: `S_IFREG | S_IFDIR` is neither.
    #[test]
    fn the_type_never_comes_from_the_mode() {
        let mode = StatMode::from_type_mode(FileType::File, 0o40_755);
        assert_eq!((mode & StatMode::TYPE_MASK).bits(), 0o100_000);
        assert_eq!(mode.bits(), 0o100_755);
        // And the mode a filesystem stores whole still yields its own type.
        let dir = StatMode::from_type_mode(FileType::Dir, 0o40_755 & 0o7777);
        assert_eq!(dir.bits(), 0o40_755);
    }

    /// The permission bits are the uapi's numbers, one by one.
    ///
    /// Everything above goes through the masks (`OWNER_MASK`, `GROUP_MASK`,
    /// `OTHER_MASK`) or through `PERMISSION_MASK`, and `from_bits_truncate`
    /// keeps a bit that any flag of the set names -- so `OWNER_READ` moved
    /// from `0o400` to `0o200`, or `OTHER_EXEC` from `0o1` to `0o2`, left
    /// this module green: the mask that covers them still named the bit. The
    /// numbers are `S_IRUSR` and the rest, and a caller reading the set by
    /// name gets whatever these say.
    #[test]
    fn every_permission_bit_is_the_number_the_uapi_gives() {
        // `include/uapi/linux/stat.h`.
        assert_eq!(StatMode::SET_UID.bits(), 0o4000);
        assert_eq!(StatMode::SET_GID.bits(), 0o2000);
        assert_eq!(StatMode::STICKY.bits(), 0o1000);
        assert_eq!(StatMode::OWNER_READ.bits(), 0o400);
        assert_eq!(StatMode::OWNER_WRITE.bits(), 0o200);
        assert_eq!(StatMode::OWNER_EXEC.bits(), 0o100);
        assert_eq!(StatMode::GROUP_READ.bits(), 0o40);
        assert_eq!(StatMode::GROUP_WRITE.bits(), 0o20);
        assert_eq!(StatMode::GROUP_EXEC.bits(), 0o10);
        assert_eq!(StatMode::OTHER_READ.bits(), 0o4);
        assert_eq!(StatMode::OTHER_WRITE.bits(), 0o2);
        assert_eq!(StatMode::OTHER_EXEC.bits(), 0o1);
        // And each mask is the three of its own class, which is what makes
        // the three of them cover `0o777`.
        assert_eq!(StatMode::OWNER_MASK.bits(), 0o700);
        assert_eq!(StatMode::GROUP_MASK.bits(), 0o70);
        assert_eq!(StatMode::OTHER_MASK.bits(), 0o7);
        assert_eq!(StatMode::PERMISSION_MASK, 0o7777);
        assert_eq!(StatMode::TYPE_MASK.bits(), 0o170_000);
    }
}

/// The two ways an inode reaches userspace -- `struct stat` and
/// `struct statx` -- are two `From<Metadata>` impls, written apart. These pin
/// what each carries and, where both carry it, that they agree.
#[cfg(test)]
mod stat_conversion_tests {
    use super::*;
    use linux_object::fs::vfs::Timespec;

    const DEV: usize = (0x5 << 8) | 0x2b;
    const RDEV: usize = (0x1 << 8) | 0x3; // /dev/null

    fn meta() -> Metadata {
        Metadata {
            dev: DEV,
            inode: 0x2bad,
            size: 4097,
            blk_size: 512,
            blocks: 9,
            atime: Timespec { sec: 111, nsec: 1 },
            mtime: Timespec { sec: 222, nsec: 2 },
            ctime: Timespec { sec: 333, nsec: 3 },
            type_: FileType::File,
            mode: 0o644,
            nlinks: 3,
            uid: 1000,
            gid: 1001,
            rdev: RDEV,
        }
    }

    #[test]
    fn stat_carries_every_field_of_the_metadata() {
        let m = meta();
        let s: Stat = m.clone().into();
        assert_eq!(s.dev, DEV as _);
        assert_eq!(s.ino, 0x2bad);
        assert_eq!(s.nlink, 3);
        assert_eq!(s.mode.bits(), 0o100_644);
        assert_eq!(s.uid, 1000);
        assert_eq!(s.gid, 1001);
        assert_eq!(s.rdev, RDEV as _);
        assert_eq!(s.size, 4097);
        assert_eq!(s.blksize, 512);
        assert_eq!(s.blocks, 9);
        assert_eq!(s.atime.sec, 111);
        assert_eq!(s.mtime.sec, 222);
        assert_eq!(s.ctime.sec, 333);
        assert_eq!(s.atime.nsec, 1);
        assert_eq!(s.mtime.nsec, 2);
        assert_eq!(s.ctime.nsec, 3);
    }

    #[test]
    fn stat_and_statx_agree_on_every_field_they_share() {
        let m = meta();
        let s: Stat = m.clone().into();
        let x: Statx = m.into();
        assert_eq!(u64::from(s.mode.bits()), u64::from(x.stx_mode));
        assert_eq!(s.nlink as u64, u64::from(x.stx_nlink));
        assert_eq!(u64::from(s.uid), u64::from(x.stx_uid));
        assert_eq!(u64::from(s.gid), u64::from(x.stx_gid));
        assert_eq!(s.ino as u64, x.stx_ino);
        assert_eq!(s.size as u64, x.stx_size);
        assert_eq!(s.blocks as u64, x.stx_blocks);
        assert_eq!(s.blksize as u64, u64::from(x.stx_blksize));
        assert_eq!(s.atime.sec, x.stx_atime.tv_sec);
        assert_eq!(s.mtime.sec, x.stx_mtime.tv_sec);
        assert_eq!(s.ctime.sec, x.stx_ctime.tv_sec);
        assert_eq!(s.atime.nsec as u32, x.stx_atime.tv_nsec);
    }

    /// `Metadata` packs a device as `(major << 8) | minor` and `statx` is the
    /// one caller that takes it apart again, so the two have to mean the same
    /// thing by it.
    #[test]
    fn statx_splits_dev_and_rdev_the_way_the_metadata_packs_them() {
        let x: Statx = meta().into();
        assert_eq!(x.stx_dev_major, 0x5);
        assert_eq!(x.stx_dev_minor, 0x2b);
        assert_eq!(x.stx_rdev_major, 0x1);
        assert_eq!(x.stx_rdev_minor, 0x3);
        assert_eq!(
            (u64::from(x.stx_dev_major) << 8) | u64::from(x.stx_dev_minor),
            DEV as u64
        );
    }

    /// `stx_mask` is the kernel saying which fields it filled. `stx_btime`
    /// holds a copy of `ctime` because nothing here records a birth time, so
    /// the mask must not claim it -- a caller that trusts a made-up birth
    /// time is worse off than one that knows there is none.
    #[test]
    fn statx_reports_the_basic_stats_and_no_birth_time() {
        const STATX_BTIME: u32 = 0x800;
        let x: Statx = meta().into();
        assert_eq!(
            x.stx_mask,
            STATX_BASIC_STATS | STATX_MNT_ID | STATX_MNT_ID_UNIQUE
        );
        assert_eq!(x.stx_mask & STATX_BTIME, 0);
        assert_eq!(x.stx_attributes, 0);
        assert_eq!(x.stx_attributes_mask, 0);
    }

    /// systemd 261+ (`libudev.so.1`) calls `xstatx_full` inside `chaseat()` and
    /// `dir_fd_is_root()` and rejects any `statx` buffer whose `stx_mask` lacks
    /// `STATX_MNT_ID` / `STATX_MNT_ID_UNIQUE` with `-EUNATCH` (-49). Two filesystems
    /// with distinct `Metadata::dev` values must also produce distinct `stx_mnt_id`
    /// (`__spare2[0]`) so `statx_mount_same()` distinguishes `/sys` from `/`.
    #[test]
    fn statx_reports_mnt_id_for_systemd_chaseat() {
        let root_x: Statx = Metadata { dev: 0, ..meta() }.into();
        let sys_x: Statx = Metadata { dev: 2, ..meta() }.into();
        assert_ne!(root_x.stx_mask & STATX_MNT_ID, 0);
        assert_ne!(root_x.stx_mask & STATX_MNT_ID_UNIQUE, 0);
        assert!(root_x.__spare2[0] > 0);
        assert_ne!(root_x.__spare2[0], sys_x.__spare2[0]);
    }

    /// `stat`'s `tv_sec` used to be a `usize`, so this came back as
    /// 18446744073709550616 and `ls -l` printed a year in the hundreds of
    /// billions. `statx` in the same file always answered -1000.
    #[test]
    fn a_timestamp_before_the_epoch_stays_negative_in_both_buffers() {
        let m = Metadata {
            atime: Timespec {
                sec: -1000,
                nsec: 7,
            },
            ..meta()
        };
        let s: Stat = m.clone().into();
        let x: Statx = m.into();
        assert_eq!(s.atime.sec, -1000);
        assert_eq!(s.atime.nsec, 7);
        assert_eq!(x.stx_atime.tv_sec, -1000);
        assert_eq!(s.atime.sec, x.stx_atime.tv_sec);
    }

    #[test]
    fn the_sticky_bit_reaches_both_buffers() {
        let m = Metadata {
            type_: FileType::Dir,
            mode: 0o1777,
            ..meta()
        };
        let s: Stat = m.clone().into();
        let x: Statx = m.into();
        assert_eq!(s.mode.bits(), 0o41777);
        assert_eq!(x.stx_mode, 0o41777);
    }

    /// Every byte the kernel promises as zero is zero.
    ///
    /// `struct stat`'s `__pad0` and `struct statx`'s `__spare0` and
    /// `__spare2` are not decoration: Linux zeroes the whole buffer before it
    /// fills it (`cp_new_stat`, `cp_statx`), and the spare area is where the
    /// fields added after this kernel live. A userspace newer than this one
    /// reads `stx_mnt_id` out of the first eight bytes of `__spare2` and
    /// `stx_dio_mem_align` out of the next four, so anything left in there
    /// comes back as a real answer to a question this kernel cannot answer.
    /// Nothing here looked at those bytes at all.
    #[test]
    fn the_reserved_bytes_are_zero_in_both_buffers() {
        let m = meta();
        let s: Stat = m.clone().into();
        let x: Statx = m.into();
        assert_eq!(s._pad0, 0);
        assert_eq!(x.__spare0, [0; 1]);
        // `__spare2[0]` is `stx_mnt_id`; the remaining 13 words (`stx_dio_mem_align`,
        // `stx_dio_offset_align`, `stx_subvol` and the rest of the tail) are zero.
        assert_eq!(x.__spare2[0], (DEV as u64) + 1);
        assert_eq!(x.__spare2[1..], [0u64; 13]);
        // The reserved word of each timestamp, too.
        for (name, t) in [
            ("atime", x.stx_atime),
            ("btime", x.stx_btime),
            ("ctime", x.stx_ctime),
            ("mtime", x.stx_mtime),
        ] {
            assert_eq!(t.__reserved, 0, "{} left its reserved word set", name);
        }
    }

    /// The mask `statx` reports is the uapi's number, not whatever this file
    /// says it is.
    ///
    /// The test above compares `x.stx_mask` with `STATX_BASIC_STATS`, so it
    /// holds for any value at all: `0x07ff` changed to `0x03ff` -- which
    /// drops `STATX_BLOCKS`, so `stx_blocks` is filled and then disclaimed --
    /// left the module green. The mask is how a caller decides which fields
    /// it may read, so the number is the ABI.
    #[test]
    fn the_basic_stats_mask_is_the_eleven_bits_the_uapi_names() {
        assert_eq!(STATX_BASIC_STATS, 0x07ff);
        // `include/uapi/linux/stat.h`, in order: TYPE, MODE, NLINK, UID, GID,
        // ATIME, MTIME, CTIME, INO, SIZE, BLOCKS.
        let named = 0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40 | 0x80 | 0x100 | 0x200 | 0x400;
        assert_eq!(STATX_BASIC_STATS, named);
        // Every field the mask claims is one this kernel fills, which is the
        // promise the number makes.
        let x: Statx = meta().into();
        assert_eq!(x.stx_blocks, 9, "STATX_BLOCKS is claimed");
        assert_eq!(x.stx_size, 4097, "STATX_SIZE is claimed");
        assert_eq!(u64::from(x.stx_nlink), 3, "STATX_NLINK is claimed");
    }

    /// A device whose major needs more than eight bits and whose minor needs
    /// more than four.
    ///
    /// `statx` splits the packed `(major << 8) | minor` with `>> 8 & 0xfff`
    /// and `& 0xff`, and the test above uses major `0x5` with minor `0x2b`
    /// and rdev major `0x1` with minor `0x3` -- small enough that narrowing
    /// either mask changes nothing. Both masks are exercised here to their
    /// own width, so a mask that loses a nibble shows up.
    ///
    /// A minor above `0xff` is packed above the major, as glibc's `makedev`
    /// packs it, and an anonymous device can have one.
    #[test]
    fn a_wide_major_and_a_wide_minor_survive_the_split() {
        let m = Metadata {
            dev: (0x123 << 8) | 0x5a,
            rdev: (0xabc << 8) | 0xde,
            ..meta()
        };
        let x: Statx = m.into();
        assert_eq!(x.stx_dev_major, 0x123, "the major lost its top nibble");
        assert_eq!(x.stx_dev_minor, 0x5a);
        assert_eq!(x.stx_rdev_major, 0xabc);
        assert_eq!(x.stx_rdev_minor, 0xde, "the minor lost its top nibble");
        let wide = Metadata {
            // Minor 0x12345: 0x45 at the bottom, 0x123 above the major.
            dev: 0x1230_0045,
            ..meta()
        };
        let x: Statx = wide.into();
        assert_eq!((x.stx_dev_major, x.stx_dev_minor), (0, 0x12345));
        let wide = Metadata {
            // Major 0x1234: 0x234 above the low minor, 0x1000 shifted up 32.
            dev: 0x1000_0002_3456,
            ..meta()
        };
        let x: Statx = wide.into();
        assert_eq!((x.stx_dev_major, x.stx_dev_minor), (0x1234, 0x56));
    }

    /// `stx_btime` carries a copy of `ctime`, and that is a decision, not an
    /// accident.
    ///
    /// Nothing records a birth time here, so the field is filled with the
    /// nearest thing and `stx_mask` does not claim it (the test above pins
    /// that half). A caller that checks the mask -- `stat -c %w` does -- sees
    /// no birth time and prints `-`; one that reads the field anyway gets a
    /// plausible number rather than whatever was in its buffer. Changing
    /// which timestamp it copies was invisible: no test read the field.
    #[test]
    fn the_birth_time_is_a_copy_of_the_change_time() {
        let m = meta();
        let x: Statx = m.clone().into();
        assert_eq!(x.stx_btime.tv_sec, m.ctime.sec);
        assert_eq!(x.stx_btime.tv_nsec, m.ctime.nsec as u32);
        assert_eq!(x.stx_btime.tv_sec, x.stx_ctime.tv_sec);
    }
}

#[cfg(test)]
mod benches {
    //! What `fstat`, `lstat`, `fstatat` and `statx` spend once the inode is
    //! in hand: turning a `Metadata` into the `struct stat` the uAPI
    //! declares. The lookup is `vfs.rs`'s and is benched in
    //! `linux-object/benches/vfs.rs`; this is the part that belongs to the
    //! syscall.
    //!
    //! Every row black-boxes its *inputs* as well as its result. With the
    //! input a constant the compiler folds the whole conversion into the
    //! literal struct and the row reports loop overhead -- a figure under a
    //! nanosecond here is the signature of that mistake, not of speed.
    //!
    //! `Metadata` is `Clone`, not `Copy`, and `From` consumes it, so each
    //! row pays one clone. `metadata_clone` is that clone on its own, to be
    //! subtracted.

    use super::*;
    use linux_object::fs::vfs::Timespec;
    use test::{black_box, Bencher};

    fn meta(type_: FileType) -> Metadata {
        Metadata {
            dev: 0x0801,
            inode: 1234567,
            size: 8192,
            blk_size: 4096,
            blocks: 16,
            atime: Timespec {
                sec: 1_700_000_000,
                nsec: 123_456_789,
            },
            mtime: Timespec {
                sec: 1_700_000_001,
                nsec: 987_654_321,
            },
            ctime: Timespec {
                sec: 1_700_000_002,
                nsec: 1,
            },
            type_,
            mode: 0o644,
            nlinks: 1,
            uid: 1000,
            gid: 1000,
            rdev: 0,
        }
    }

    /// The clone every conversion row below pays on top of its own work.
    #[bench]
    fn metadata_clone(b: &mut Bencher) {
        let m = meta(FileType::File);
        b.iter(|| black_box(black_box(&m).clone()));
    }

    /// `fstat`/`lstat`/`fstatat` on a regular file.
    #[bench]
    fn stat_from_metadata_file(b: &mut Bencher) {
        let m = meta(FileType::File);
        b.iter(|| black_box(Stat::from(black_box(&m).clone())));
    }

    /// The same for a directory: a different `st_mode` arm, same cost --
    /// which is the point of having both, since `from_type_mode` matches on
    /// the type.
    #[bench]
    fn stat_from_metadata_dir(b: &mut Bencher) {
        let m = meta(FileType::Dir);
        b.iter(|| black_box(Stat::from(black_box(&m).clone())));
    }

    /// A character device: the arm that also carries `st_rdev`.
    #[bench]
    fn stat_from_metadata_chardev(b: &mut Bencher) {
        let mut m = meta(FileType::CharDevice);
        m.rdev = 0x0103;
        b.iter(|| black_box(Stat::from(black_box(&m).clone())));
    }

    /// `statx`: a far bigger struct, with the device numbers split into
    /// major and minor and a `stx_btime` the others do not carry.
    #[bench]
    fn statx_from_metadata(b: &mut Bencher) {
        let m = meta(FileType::File);
        b.iter(|| black_box(Statx::from(black_box(&m).clone())));
    }

    /// The `st_mode` of the pair: the type match plus the permission bits,
    /// with no struct around it.
    #[bench]
    fn stat_mode_from_type_mode(b: &mut Bencher) {
        b.iter(|| {
            black_box(StatMode::from_type_mode(
                black_box(FileType::File),
                black_box(0o644),
            ))
        });
    }

    /// One timestamp. `struct stat` carries three of them.
    #[bench]
    fn timespec_from_vfs_timespec(b: &mut Bencher) {
        let t = Timespec {
            sec: 1_700_000_000,
            nsec: 123_456_789,
        };
        b.iter(|| black_box(TimeSpec::from(black_box(t))));
    }
}
