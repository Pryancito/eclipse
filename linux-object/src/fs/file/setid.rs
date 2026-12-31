//! `file_remove_privs` and `ATTR_KILL_SUID`/`ATTR_KILL_SGID`: a write or a
//! truncate by someone without `CAP_FSETID` takes the set-user-ID bit off a
//! regular file, and the set-group-ID bit when that one is in force (group
//! execute on) or the writer is not of the file's group.

use alloc::sync::Arc;
use rcore_fs::vfs::{FileType, INode, Metadata};

use crate::error::LxResult;
use crate::process::{LinuxProcess, ProcessExt, CAP_FSETID};

const S_ISUID: u16 = 0o4000;
const S_ISGID: u16 = 0o2000;
const S_IXGRP: u16 = 0o010;

/// `should_remove_suid`: the bits a change of the file's contents by this
/// caller takes away (none for root, a directory or a device).
pub fn kill_bits(type_: FileType, mode: u16, in_group: bool, cap_fsetid: bool) -> u16 {
    if type_ != FileType::File || cap_fsetid {
        return 0;
    }
    let mut kill = mode & S_ISUID;
    // `setattr_should_drop_sgid`.
    if mode & S_ISGID != 0 && (mode & S_IXGRP != 0 || !in_group) {
        kill |= S_ISGID;
    }
    kill
}

/// Take them off `inode` (whose metadata is `meta`) for `proc`.
pub fn remove_privs_of(proc: &LinuxProcess, inode: &Arc<dyn INode>, meta: &Metadata) -> LxResult {
    kill_capability(inode, meta);
    if meta.mode & (S_ISUID | S_ISGID) == 0 {
        return Ok(());
    }
    let kill = kill_bits(
        meta.type_,
        meta.mode,
        proc.in_group(meta.gid as u32),
        proc.capable(CAP_FSETID),
    );
    if kill != 0 {
        let mut m = meta.clone();
        m.mode &= !kill;
        inode.set_metadata(&m)?;
    }
    Ok(())
}

/// `security_inode_killpriv`: a write or a truncate of a regular file
/// takes its file capabilities away, whoever does it and with whatever
/// capabilities (`cap_inode_killpriv` removes the attribute outright), so
/// a changed program never keeps the powers given to the old one
/// (generic/093). A file without the attribute, or on a filesystem without
/// attributes, is left as it is.
fn kill_capability(inode: &Arc<dyn INode>, meta: &Metadata) {
    if meta.type_ == FileType::File {
        let _ = inode.xattr(rcore_fs::vfs::XattrCall::Remove("security.capability"));
    }
}

/// The write path's: only for a filesystem whose metadata is kept here
/// (a tmpfs: one that keeps its own inode flags), so that a write to a
/// served file does not pay a round trip for it.
///
/// A btrfs mount answers `fs_flags` (chattr, fs-verity) but is still left
/// out, as before it did: each write would look its attributes up on disk,
/// and nothing caches Linux's `S_NOSEC` for it yet.
pub(super) fn remove_privs_on_write(inode: &Arc<dyn INode>) {
    if crate::fs::btrfs_verity_target(inode).is_some() || inode.fs_flags().is_none() {
        return;
    }
    remove_privs_by_current(inode);
}

/// `file_remove_privs` of `inode` for the calling thread's process, on any
/// filesystem: what a reflink into a file does before it changes the data
/// (`generic_remap_file_range_prep`, generic/513).
pub fn remove_privs_by_current(inode: &Arc<dyn INode>) {
    let Ok(meta) = inode.metadata() else { return };
    kill_capability(inode, &meta);
    if meta.mode & (S_ISUID | S_ISGID) == 0 {
        return;
    }
    let Some(thread) = kernel_hal::thread::get_current_thread() else {
        return;
    };
    let Ok(thread) = thread.downcast::<zircon_object::task::Thread>() else {
        return;
    };
    let proc = thread.proc().clone();
    let _ = remove_privs_of(proc.linux(), inode, &meta);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_takes_the_set_user_id_bit_and_an_active_set_group_id_bit() {
        let file = FileType::File;
        // generic/193: -rwSr-Sr-- -> -rw-r-Sr--, -rwsr-sr-- -> -rwxr-xr--.
        assert_eq!(kill_bits(file, 0o6644, true, false), S_ISUID);
        assert_eq!(kill_bits(file, 0o6754, true, false), S_ISUID | S_ISGID);
        assert_eq!(kill_bits(file, 0o2644, false, false), S_ISGID);
        assert_eq!(kill_bits(file, 0o6754, true, true), 0);
        assert_eq!(kill_bits(FileType::Dir, 0o6755, true, false), 0);
    }
}
