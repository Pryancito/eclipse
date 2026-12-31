//! `fs.protected_symlinks`, `fs.protected_hardlinks`, `fs.protected_fifos`
//! and `fs.protected_regular` (`fs/namei.c`): what a user may follow, link
//! or open with `O_CREAT` in a sticky directory others may write to, such
//! as `/tmp`, where another user may have planted the name (generic/597,
//! generic/598).
//!
//! They start as this kernel behaved before they were there: hard links
//! protected (as systemd's defaults have them), the other three off (the
//! kernel's defaults).

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU8, Ordering};
use rcore_fs::vfs::{FileType, FollowCheck, FsError, Metadata};

use crate::error::{LxError, LxResult};

/// `fs.protected_symlinks`: 0 or 1.
pub static SYMLINKS: AtomicU8 = AtomicU8::new(0);
/// `fs.protected_hardlinks`: 0 or 1.
pub static HARDLINKS: AtomicU8 = AtomicU8::new(1);
/// `fs.protected_fifos`: 0, 1 or 2.
pub static FIFOS: AtomicU8 = AtomicU8::new(0);
/// `fs.protected_regular`: 0, 1 or 2.
pub static REGULAR: AtomicU8 = AtomicU8::new(0);

const S_ISVTX: u16 = 0o1000;

/// `may_follow_link` for a walker acting as `fsuid`, when the sysctl asks
/// for it: a link in a sticky directory everybody may write to is followed
/// only by its owner, or when the directory's owner owns the link too.
pub fn follow_check(fsuid: u32) -> Option<FollowCheck> {
    if SYMLINKS.load(Ordering::Relaxed) == 0 {
        return None;
    }
    Some(Arc::new(move |dir: &Metadata, link: &Metadata| {
        if link.uid as u32 == fsuid || dir.uid == link.uid {
            Ok(())
        } else {
            Err(FsError::NoPermission)
        }
    }))
}

/// Whether `may_linkat` asks for a safe source at all.
pub fn hardlinks_protected() -> bool {
    HARDLINKS.load(Ordering::Relaxed) != 0
}

/// `may_create_in_sticky`: an `O_CREAT` open of `file`, which is already
/// in the sticky directory `dir`, by `fsuid`.
pub fn may_open_in_sticky(dir: &Metadata, file: &Metadata, fsuid: u32) -> LxResult<()> {
    let level = match file.type_ {
        FileType::File => REGULAR.load(Ordering::Relaxed),
        FileType::NamedPipe => FIFOS.load(Ordering::Relaxed),
        _ => return Ok(()),
    };
    if level == 0 || dir.mode & S_ISVTX == 0 || file.uid == dir.uid || file.uid as u32 == fsuid {
        return Ok(());
    }
    if dir.mode & 0o002 != 0 || (level >= 2 && dir.mode & 0o020 != 0) {
        return Err(LxError::EACCES);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(type_: FileType, mode: u16, uid: usize) -> Metadata {
        let t = rcore_fs::vfs::Timespec { sec: 0, nsec: 0 };
        Metadata {
            dev: 0,
            inode: 0,
            size: 0,
            blk_size: 0,
            blocks: 0,
            atime: t,
            mtime: t,
            ctime: t,
            type_,
            mode,
            nlinks: 1,
            uid,
            gid: 0,
            rdev: 0,
        }
    }

    #[test]
    fn another_users_file_in_a_world_writable_sticky_dir_is_refused_by_level() {
        let dir = meta(FileType::Dir, 0o1777, 1000);
        let file = meta(FileType::File, 0o666, 1001);
        let group_dir = meta(FileType::Dir, 0o1770, 1000);
        REGULAR.store(0, Ordering::Relaxed);
        assert!(may_open_in_sticky(&dir, &file, 1002).is_ok());
        REGULAR.store(1, Ordering::Relaxed);
        assert_eq!(may_open_in_sticky(&dir, &file, 1002), Err(LxError::EACCES));
        assert!(may_open_in_sticky(&group_dir, &file, 1002).is_ok());
        assert!(may_open_in_sticky(&dir, &file, 1001).is_ok());
        REGULAR.store(2, Ordering::Relaxed);
        assert_eq!(
            may_open_in_sticky(&group_dir, &file, 1002),
            Err(LxError::EACCES)
        );
        REGULAR.store(0, Ordering::Relaxed);
    }

    #[test]
    fn a_planted_link_is_followed_only_by_its_owner() {
        SYMLINKS.store(1, Ordering::Relaxed);
        let check = follow_check(1002).unwrap();
        let dir = meta(FileType::Dir, 0o1777, 1000);
        assert!(check(&dir, &meta(FileType::SymLink, 0o777, 1001)).is_err());
        assert!(check(&dir, &meta(FileType::SymLink, 0o777, 1000)).is_ok());
        assert!(follow_check(1001).unwrap()(&dir, &meta(FileType::SymLink, 0o777, 1001)).is_ok());
        SYMLINKS.store(0, Ordering::Relaxed);
        assert!(follow_check(1002).is_none());
    }
}
