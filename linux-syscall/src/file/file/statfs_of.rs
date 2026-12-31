//! What `statfs(2)` reads off a file or a descriptor: split out of
//! `file.rs` for its size ceiling.

use super::*;

/// `include/uapi/linux/magic.h`: the pseudo filesystems a descriptor with no
/// path is kept on.
pub(super) const PIPEFS_MAGIC: u64 = 0x5049_5045;
pub(super) const SOCKFS_MAGIC: u64 = 0x534F_434B;
pub(super) const ANON_INODE_FS_MAGIC: u64 = 0x0904_1934;
pub(super) const DMA_BUF_MAGIC: u64 = 0x444D_4142;
pub(super) const PID_FS_MAGIC: u64 = 0x5049_4446;

/// The pseudo filesystem a descriptor is on, read from the name Linux gives
/// it (`d_dname`), which each of them makes up: `pipe:[N]` on pipefs,
/// `socket:[N]` on sockfs, `anon_inode:...` on anon_inodefs and `/dmabuf:`
/// on dma-buf's. Anything else has a path, and is on what the path is on.
///
/// The one name that lies is a pidfd's: since 6.9 it is a pidfs file
/// (`fs/pidfs.c`, `init_pseudo(fc, PID_FS_MAGIC)`) that kept
/// `anon_inode:[pidfd]` as its name for compatibility, so it is matched
/// before the anon_inodefs prefix.
pub(super) fn pseudo_fs_of(link_name: &str) -> Option<u64> {
    [
        ("pipe:[", PIPEFS_MAGIC),
        ("socket:[", SOCKFS_MAGIC),
        ("anon_inode:[pidfd]", PID_FS_MAGIC),
        ("anon_inode:", ANON_INODE_FS_MAGIC),
        ("/dmabuf:", DMA_BUF_MAGIC),
    ]
    .iter()
    .find(|(prefix, _)| link_name.starts_with(prefix))
    .map(|&(_, magic)| magic)
}

/// `simple_statfs()`, which is all a pseudo filesystem answers: its magic, a
/// page for the block and fragment sizes, `NAME_MAX`, and nothing counted.
/// Mounted by the kernel with no flags, so `f_flags` is `ST_VALID` alone.
pub(super) fn pseudo_statfs(magic: u64) -> StatFs {
    let info = FsInfo {
        bsize: kernel_hal::PAGE_SIZE,
        frsize: kernel_hal::PAGE_SIZE,
        blocks: 0,
        bfree: 0,
        bavail: 0,
        files: 0,
        ffree: 0,
        namemax: 255,
        ftype: magic,
    };
    StatFs {
        f_flags: linux_object::fs::ST_VALID as isize,
        ..info.into()
    }
}

/// What `statfs(2)` and `fstatfs(2)` say of `inode`, a file at `path`: its
/// filesystem's numbers, and the flags of the mount `path` is on, which the
/// filesystem cannot know (`calculate_f_flags()`).
pub(super) fn statfs_at(inode: &Arc<dyn INode>, path: &str) -> StatFs {
    // `f_fsid`: one number per filesystem, which fanotify reports its
    // events under (`fsid_of`), so the two agree.
    let f_fsid = linux_object::fs::overlayfs::fsid_of(inode).unwrap_or_else(|| {
        inode
            .metadata()
            .map(|m| linux_object::fs::fanotify::fsid_of(m.dev))
            .unwrap_or((0, 0))
    });
    StatFs {
        f_flags: linux_object::fs::statfs_flags_at(path) as isize,
        f_fsid,
        // A FUSE mount's numbers are its server's (`STATFS`).
        ..match linux_object::fs::fuse::statfs(inode) {
            Some(Ok(info)) => info.into(),
            _ => {
                let mut info = inode.fs().info();
                linux_object::fs::ext4_statfs_project(inode, &mut info);
                info.into()
            }
        }
    }
}
