//! `open(dir, O_TMPFILE)`: a file with no name, in the filesystem of `dir`,
//! that `linkat(fd, "", ..., AT_EMPTY_PATH)` can name later unless it was
//! opened `O_EXCL` (`vfs_tmpfile`, `I_LINKABLE`). Only a tmpfs makes one
//! here; anywhere else the open is `EOPNOTSUPP`, which glibc and systemd
//! read as "use a named temporary file". Everything answered that before,
//! so xfstests and kselftests that need one did not run (generic/389,
//! mincore's tmpfs and file cases).

use super::*;
use alloc::collections::BTreeMap;
use alloc::sync::Weak;
use core::sync::atomic::{AtomicUsize, Ordering};
use linux_object::fs::OpenFlags;
use lock::Mutex;
use rcore_fs::vfs::{FileType, INode};

/// `__O_TMPFILE`, the bit `O_TMPFILE` adds to `O_DIRECTORY`.
pub(super) const O_TMPFILE_BIT: usize = 0o20000000;

/// The unnamed files that may still be given a name, by `(dev, inode)`.
static LINKABLE: Mutex<Linkable> = Mutex::new(Linkable::new());

/// [`LINKABLE`]: the files by `(dev, inode)`, each held weakly, so that a
/// file closed without a name leaves an entry that is dropped later.
///
/// Those entries go in a sweep, and a sweep at every open walked every
/// file still open: with the 200000 that generic/531 keeps open, opening
/// them all cost a walk of billions of entries. A sweep now comes only
/// once the map has doubled since the last one left it, so what the
/// sweeps walk stays within a few times the number of files opened.
pub(super) struct Linkable {
    files: BTreeMap<(usize, usize), Weak<dyn INode>>,
    /// The size at which the next sweep comes.
    sweep_at: usize,
    /// How many entries the sweeps have looked at, in all.
    swept: usize,
}

/// The size of the first sweep, and the least a sweep leaves to the next.
const FIRST_SWEEP: usize = 64;

impl Linkable {
    pub(super) const fn new() -> Self {
        Self {
            files: BTreeMap::new(),
            sweep_at: FIRST_SWEEP,
            swept: 0,
        }
    }

    /// Keep `inode` as one that may be given a name.
    pub(super) fn insert(&mut self, key: (usize, usize), inode: Weak<dyn INode>) {
        if self.files.len() >= self.sweep_at {
            self.swept += self.files.len();
            self.files.retain(|_, w| w.strong_count() > 0);
            self.sweep_at = (self.files.len() * 2).max(FIRST_SWEEP);
        }
        self.files.insert(key, inode);
    }

    /// Take the file at `key`: whether it was there to be named.
    pub(super) fn take(&mut self, key: &(usize, usize)) -> bool {
        let taken = self.files.remove(key).is_some();
        // The next sweep follows the map down as files are named, or dead
        // entries could pile up to twice the largest it ever was.
        self.sweep_at = self.sweep_at.min((self.files.len() * 2).max(FIRST_SWEEP));
        taken
    }
}

#[cfg(test)]
mod linkable_tests;

/// A different name each time, for the moment the file has one.
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// Whether an open asks for an unnamed file: `EINVAL` when it asks
/// wrongly, as `build_open_flags` refuses `__O_TMPFILE` without
/// `O_DIRECTORY`, with `O_CREAT`, or with no way to write.
pub(super) fn wants_tmpfile(flags: usize) -> LxResult<bool> {
    if flags & O_TMPFILE_BIT == 0 {
        return Ok(false);
    }
    let tmpfile = O_TMPFILE_BIT | OpenFlags::DIRECTORY.bits();
    if flags & (tmpfile | OpenFlags::CREATE.bits()) != tmpfile || flags & 0b11 == 0 {
        return Err(LxError::EINVAL);
    }
    Ok(true)
}

/// May a file with no links be linked: only an `O_TMPFILE` one opened
/// without `O_EXCL`, and only once (`I_LINKABLE` goes with the first link).
pub(super) fn take_linkable(inode: &Arc<dyn INode>) -> bool {
    let Ok(m) = inode.metadata() else {
        return false;
    };
    LINKABLE.lock().take(&(m.dev, m.inode))
}

impl Syscall<'_> {
    /// [`Syscall::sys_openat`] with `O_TMPFILE`: `path` names the directory.
    pub(super) fn open_tmpfile(
        &self,
        dir_fd: FileDesc,
        path: &str,
        flags: usize,
        mode: usize,
    ) -> SysResult {
        let proc = self.linux_process();
        let (dir, walked) = proc.lookup_inode_walked(dir_fd, path, true)?;
        let dir_metadata = dir.metadata()?;
        if dir_metadata.type_ != FileType::Dir {
            return Err(LxError::ENOTDIR);
        }
        // `may_open` of the directory for writing, then `vfs_tmpfile`.
        proc.check_access(&dir_metadata, 0o3, true)?;
        let at = walked.path();
        if linux_object::fs::path_is_read_only(&at) {
            return Err(LxError::EROFS);
        }
        // tmpfs, btrfs, and an overlay, whose upper layer makes it
        // (`ovl_tmpfile`).
        let ftype = dir.fs().info().ftype;
        if ftype != rcore_fs::vfs::TMPFS_MAGIC
            && ftype != rcore_fs::vfs::BTRFS_SUPER_MAGIC
            && ftype != linux_object::fs::overlayfs::OVERLAYFS_SUPER_MAGIC
        {
            return Err(LxError::EOPNOTSUPP);
        }
        let name = alloc::format!(".#tmpfile.{}", NEXT.fetch_add(1, Ordering::Relaxed));
        let create_mode = proc.create_mode(&dir_metadata, super::dir::create_perm(mode));
        let inode = dir.create(&name, FileType::File, create_mode as u32)?;
        proc.initialize_created_metadata(&inode, Some(&dir_metadata), create_mode, false)?;
        dir.unlink(&name)?;
        linux_object::fs::dcache_invalidate_name(&dir, &name);
        let metadata = inode.metadata()?;
        let open =
            OpenFlags::from_bits_truncate(flags & !(O_TMPFILE_BIT | OpenFlags::DIRECTORY.bits()));
        if !open.contains(OpenFlags::EXCLUSIVE) {
            LINKABLE
                .lock()
                .insert((metadata.dev, metadata.inode), Arc::downgrade(&inode));
        }
        // `d_tmpfile` names it `#<ino>`, which `/proc/self/fd` shows.
        let shown = alloc::format!("{}/#{}", at.trim_end_matches('/'), metadata.inode);
        let fd = proc.add_file(File::new(inode, open, shown))?;
        Ok(fd.into())
    }
}
