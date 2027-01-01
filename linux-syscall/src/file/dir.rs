//! Directory operations
//!
//! - getcwd
//! - chdir
//! - mkdir(at)
//! - rmdir(at)
//! - getdents64
//! - link(at)
//! - unlink(at)
//! - rename(at)
//! - readlink(at)

use super::*;
use alloc::string::String;
use bitflags::bitflags;
use kernel_hal::user::UserOutPtr;
use linux_object::error::LxResult;
use linux_object::fs::vfs::{FileType, INode, Metadata, Walked};
use linux_object::fs::File;

/// `getcwd(2)`, from the path down: the raw syscall returns the LENGTH of
/// the string it wrote, NUL included (`fs/d_path.c`), and `ERANGE` when
/// `len` cannot hold it. It used to return the buffer's address, which is
/// what the glibc wrapper hands back to C, not what the kernel does: Go's
/// `syscall.Getwd` checks the number against the buffer and gave `EINVAL`.
///
/// The path goes out as the bytes it stands for (`path_to_bytes`): a
/// directory with a name that is not UTF-8 is carried in the kernel with
/// `user_path`'s escapes, and its length and its bytes are the original's.
pub(crate) fn getcwd_into(cwd: &str, mut buf: UserOutPtr<u8>, len: usize) -> SysResult {
    let cwd = kernel_hal::user_path::path_to_bytes(cwd);
    let with_nul = cwd.len() + 1;
    if with_nul > len {
        return Err(LxError::ERANGE);
    }
    let mut out = alloc::vec::Vec::new();
    out.try_reserve_exact(with_nul)
        .map_err(|_| LxError::ENOMEM)?;
    out.extend_from_slice(&cwd);
    out.push(0);
    buf.write_array(&out)?;
    Ok(with_nul)
}

/// Where `chdir` and `fchdir` leave a process.
mod cwd;

/// `getdents64`, `linkat`, `renameat` and `renameat2` through the syscall:
/// that a second name is the same inode, the order each one judges its
/// arguments in, and that the directory-into-itself trap closes before the
/// filesystem is asked.
/// A name `/proc` does not have cannot be made there: `ENOENT`, before any
/// permission or read-only mount. Proc's lookups (`proc_root_lookup`,
/// `proc_pid_lookup`, `proc_lookup_de`) answer a miss with `-ENOENT` rather
/// than a negative dentry, so `filename_create` and `lookup_open` stop at
/// the lookup and never reach `may_create` or `mnt_want_write`.
pub(crate) fn missing_in_proc(dir: &Arc<dyn INode>) -> LxResult<()> {
    match dir.fs().info().ftype == rcore_fs::vfs::PROC_SUPER_MAGIC {
        true => Err(LxError::ENOENT),
        false => Ok(()),
    }
}

/// `truncate(2)`'s write permission: `do_sys_truncate` asks
/// `mnt_want_write` before the mode bits, so a file on a read-only mount is
/// `EROFS` even to a caller its mode refuses.
pub(super) fn may_write_file(
    proc: &linux_object::process::LinuxProcess,
    meta: &rcore_fs::vfs::Metadata,
    walked: &rcore_fs::vfs::Walked,
) -> LxResult<()> {
    proc.check_access(meta, 0o2, true)
        .map_err(|e| read_only_first(e, || walked.path()))
}

/// `mnt_want_write`, which the calls that change a directory ask right after
/// the walk to its parent: on a read-only mount they are `EROFS` before
/// the lookup of the name (`ENOENT`) and before the permission checks
/// (`EACCES`, `EPERM`). Asked only once one of those has failed, so a call
/// that succeeds pays nothing for it.
pub(super) fn read_only_first(e: LxError, dir_path: impl FnOnce() -> String) -> LxError {
    if matches!(e, LxError::ENOENT | LxError::EACCES | LxError::EPERM)
        && linux_object::fs::path_is_read_only(&dir_path())
    {
        LxError::EROFS
    } else {
        e
    }
}

#[cfg(test)]
mod wiring_tests;

/// The refusals the bodies answer on their own account: the device-node
/// capability, the order a taken name is judged in, a trailing slash that
/// is not part of a name, and a rename that would cross a file with a
/// directory.
#[cfg(test)]
mod refusal_tests;

/// Names that are bytes and not UTF-8, made, listed, renamed and removed,
/// and `getcwd` and `readlink` giving the same bytes back.
#[cfg(test)]
mod byte_name_tests;

#[cfg(test)]
mod name_max_tests;

#[cfg(test)]
mod symlink_mode_tests;

impl Syscall<'_> {
    /// return a null-terminated string containing an absolute pathname
    /// that is the current working directory of the calling process.
    /// - `buf` – pointer to buffer to receive path
    /// - `len` – size of buf
    pub fn sys_getcwd(&self, buf: UserOutPtr<u8>, len: usize) -> SysResult {
        info!("getcwd: buf={:?}, len={:#x}", buf, len);
        let proc = self.linux_process();
        // `if (!d_unlinked(pwd.dentry)) ... else error = -ENOENT;`
        // Outside the root (a `chroot` it did not follow into) it is
        // `(unreachable)/...`, as in Linux.
        let cwd = proc.working_directory_for_getcwd().ok_or(LxError::ENOENT)?;
        getcwd_into(&cwd, buf, len)
    }

    /// Change the current directory.
    /// - `path` – pointer to string with name of path
    pub fn sys_chdir(&self, path: UserInPtr<u8>) -> SysResult {
        let path = &*path.as_c_path()?;
        info!("chdir: path={:?}", path);

        let proc = self.linux_process();
        let inode = proc.lookup_inode(path)?;
        let info = inode.metadata()?;
        if info.type_ != FileType::Dir {
            return Err(LxError::ENOTDIR);
        }
        let verdict = proc.check_access_of(&inode, &info, 0o1, true);
        linux_object::fs::fd_permission(verdict, &inode, self.zircon_process())?;
        proc.enter_directory_shared(inode, &cwd::physical_dir(proc, path));
        Ok(0)
    }

    /// Change the root directory.
    /// - `path` – pointer to string with name of path
    pub fn sys_chroot(&self, path: UserInPtr<u8>) -> SysResult {
        let path = &*path.as_c_path()?;
        info!("chroot: path={:?}", path);

        let proc = self.linux_process();
        // `ns_capable(current_user_ns(), CAP_SYS_CHROOT)` (fs/open.c): the
        // capability in the caller's OWN user namespace. Chromium's sandbox
        // chroots into an emptied /proc/self/fdinfo/ from inside the user
        // namespace it just made; the initial namespace's capability
        // refused it, and the zygote died on that `Check failed`.
        if !proc
            .credentials()
            .own_capable(linux_object::process::CAP_SYS_CHROOT)
        {
            return Err(LxError::EPERM);
        }

        let inode = proc.lookup_inode(path)?;
        let info = inode.metadata()?;
        if info.type_ != FileType::Dir {
            return Err(LxError::ENOTDIR);
        }
        let verdict = proc.check_access_of(&inode, &info, 0o1, true);
        linux_object::fs::fd_permission(verdict, &inode, self.zircon_process())?;

        proc.set_root_inode_shared(inode, path);
        linux_object::fs::dcache_invalidate();
        Ok(0)
    }

    /// Make a directory.
    /// - path – pointer to string with directory name
    /// - mode – file system permissions mode
    pub fn sys_mkdir(&self, path: UserInPtr<u8>, mode: usize) -> SysResult {
        self.sys_mkdirat(FileDesc::CWD, path, mode)
    }

    /// create directory relative to directory file descriptor
    pub fn sys_mkdirat(&self, dirfd: FileDesc, path: UserInPtr<u8>, mode: usize) -> SysResult {
        let path = &*path.as_c_path()?;
        // TODO: check pathname
        info!(
            "mkdirat: dirfd={:?}, path={:?}, mode={:#o}",
            dirfd, path, mode
        );

        let (dir_path, last) = last_component(path)?;
        let file_name = last.to_mkdir()?;
        let proc = self.linux_process();
        let (inode, walked) = proc.lookup_parent_walked(dirfd, dir_path)?;
        let dir_metadata = inode.metadata()?;
        // Existence BEFORE write permission, as Linux does (`filename_create`
        // answers EEXIST from the lookup, before `may_create` ever looks at the
        // parent's mode). The reverse order made an unprivileged `mkdir` of a
        // directory that already exists under a root-owned parent fail with
        // EACCES instead of EEXIST — and PulseAudio's `pa_make_secure_dir`
        // (`mkdir(); if (errno != EEXIST) fail`) therefore aborted the
        // system-mode daemon after it dropped to user `pulse`: `Failed to
        // create secure directory (/var/lib/pulse): Permission denied`, in a
        // respawn loop, on real hardware.
        if inode.find(file_name).is_ok() {
            return Err(LxError::EEXIST);
        }
        missing_in_proc(&inode)?;
        // `security_path_mkdir`, between `filename_create` and `vfs_mkdir`.
        landlock_in_dir(
            proc,
            &walked,
            &inode,
            linux_object::landlock::access_fs::MAKE_DIR,
        )?;
        proc.check_access(&dir_metadata, 0o3, true)
            .map_err(|e| read_only_first(e, || walked.path()))?;
        let create_mode = proc.create_mode(&dir_metadata, mkdir_perm(mode));
        let created = inode
            .create(file_name, FileType::Dir, create_mode as u32)
            .map_err(no_such_dir_op)?;
        // The name is there from here on, whatever happens next: a remembered
        // miss of it goes now, not only once the rest succeeds.
        linux_object::fs::dcache_invalidate_name(&inode, file_name);
        undo_create_on_err(
            &inode,
            file_name,
            proc.initialize_created_metadata(&created, Some(&dir_metadata), create_mode, true),
        )?;
        Ok(0)
    }

    /// create a special or ordinary file (see mknod(2)).
    pub fn sys_mknod(&self, path: UserInPtr<u8>, mode: usize, dev: usize) -> SysResult {
        self.sys_mknodat(FileDesc::CWD, path, mode, dev)
    }

    /// create a special or ordinary file relative to a directory fd.
    pub fn sys_mknodat(
        &self,
        dirfd: FileDesc,
        path: UserInPtr<u8>,
        mode: usize,
        dev: usize,
    ) -> SysResult {
        let path = &*path.as_c_path()?;
        info!(
            "mknodat: dirfd={:?}, path={:?}, mode={:#o}, dev={:#x}",
            dirfd, path, mode, dev
        );
        let file_type = mknod_file_type(mode)?;
        let (dir_path, last) = last_component(path)?;
        let file_name = last.to_create(has_trailing_slash(path))?;
        let proc = self.linux_process();
        let (inode, walked) = proc.lookup_parent_walked(dirfd, dir_path)?;
        let dir_metadata = inode.metadata()?;
        // The name is looked up BEFORE the parent's mode, as `filename_create`
        // does it: Linux answers `EEXIST` from the lookup and only then asks
        // `may_create` about the parent. See `sys_mkdirat`, where the reverse
        // order cost a whole desktop its sound daemon.
        if inode.find(file_name).is_ok() {
            return Err(LxError::EEXIST);
        }
        missing_in_proc(&inode)?;
        // `security_path_mknod`: a whiteout (character 0:0) is `MAKE_REG`.
        let whiteout_node = file_type == FileType::CharDevice && dev == 0;
        landlock_in_dir(
            proc,
            &walked,
            &inode,
            if whiteout_node {
                linux_object::landlock::access_fs::MAKE_REG
            } else {
                linux_object::landlock::fs::make_access(file_type)
            },
        )?;
        proc.check_access_of(&inode, &dir_metadata, 0o3, true)
            .map_err(|e| read_only_first(e, || walked.path()))?;
        // `may_create`'s `fsuidgid_has_mapping`, before `CAP_MKNOD`.
        if linux_object::fs::idmap::idmap_of(&inode).is_some_and(|m| !m.maps_caller()) {
            return Err(LxError::EOVERFLOW);
        }
        // `vfs_mknod`: a character or block device node needs `CAP_MKNOD`,
        // asked after `may_create`. A character node of device 0 is a
        // whiteout (overlayfs), which anybody may make.
        let whiteout = file_type == FileType::CharDevice && dev == 0;
        if matches!(file_type, FileType::CharDevice | FileType::BlockDevice)
            && !whiteout
            && !proc.capable(linux_object::process::CAP_MKNOD)
        {
            return Err(LxError::EPERM);
        }
        let create_mode = proc.create_mode(&dir_metadata, create_perm(mode));
        let rdev = if matches!(file_type, FileType::CharDevice | FileType::BlockDevice) {
            dev
        } else {
            0
        };
        let created = inode
            .create2(file_name, file_type, create_mode as u32, rdev)
            .map_err(no_such_dir_op)?;
        // As in `sys_mkdirat`: the name exists now, even if what follows fails.
        linux_object::fs::dcache_invalidate_name(&inode, file_name);
        undo_create_on_err(
            &inode,
            file_name,
            proc.initialize_created_metadata(&created, Some(&dir_metadata), create_mode, false),
        )?;
        Ok(0)
    }

    /// Remove a directory.
    /// - path – pointer to string with directory name
    ///
    /// `rmdir(2)` only exists on x86_64; everywhere else libc reaches this
    /// through `unlinkat(AT_FDCWD, path, AT_REMOVEDIR)`, so the two must not be
    /// separate implementations that can drift apart.
    pub fn sys_rmdir(&self, path: UserInPtr<u8>) -> SysResult {
        self.sys_unlinkat(FileDesc::CWD, path, AT_REMOVEDIR)
    }

    /// get directory entries
    /// TODO: get ino from dirent
    /// - fd – file describe
    pub fn sys_getdents64(&self, fd: FileDesc, buf: UserOutPtr<u8>, buf_size: usize) -> SysResult {
        info!(
            "getdents64: fd={:?}, ptr={:?}, buf_size={}",
            fd, buf, buf_size
        );
        self.getdents_as(fd, buf, buf_size, false)
    }

    /// `getdents`, the x86_64 call before `getdents64`: the same entries in
    /// `struct linux_dirent`, with `d_type` in the record's last byte. It
    /// was `ENOSYS`, so a program built for it listed nothing (gVisor
    /// `GetdentsTest/0`).
    #[cfg(target_arch = "x86_64")]
    pub fn sys_getdents(&self, fd: FileDesc, buf: UserOutPtr<u8>, buf_size: usize) -> SysResult {
        info!(
            "getdents: fd={:?}, ptr={:?}, buf_size={}",
            fd, buf, buf_size
        );
        self.getdents_as(fd, buf, buf_size, true)
    }

    fn getdents_as(
        &self,
        fd: FileDesc,
        mut buf: UserOutPtr<u8>,
        buf_size: usize,
        legacy: bool,
    ) -> SysResult {
        let proc = self.linux_process();
        let file = proc.get_file_or(fd, LxError::ENOTDIR)?;
        let info = file.metadata()?;
        if info.type_ != FileType::Dir {
            return Err(LxError::ENOTDIR);
        }
        // `iterate_dir`: a directory that has been removed lists nothing, not
        // even `.` and `..`, and says `ENOENT` (`IS_DEADDIR`).
        if info.nlinks == 0 {
            return Err(LxError::ENOENT);
        }
        let cap_size = buf_size.min(256 * 1024);
        let mut writer = DirentBufWriter::new(cap_size);
        writer.legacy = legacy;
        writer.reserve()?;
        let mut file = file;
        collect_dirents(&mut file, |next, meta, name| {
            writer.try_write(
                meta.inode as u64,
                next,
                DirentType::from(meta.type_).bits(),
                name,
            )
        })?;
        buf.write_array(writer.as_slice())?;
        file.dir_accessed();
        Ok(writer.written_size)
    }

    /// creates a new link (also known as a hard link) to an existing file.
    pub fn sys_link(&self, oldpath: UserInPtr<u8>, newpath: UserInPtr<u8>) -> SysResult {
        self.sys_linkat(FileDesc::CWD, oldpath, FileDesc::CWD, newpath, 0)
    }

    /// create file link relative to directory file descriptors
    /// If the pathname given in oldpath is relative,
    /// then it is interpreted relative to the directory referred to by the file descriptor olddirfd
    pub fn sys_linkat(
        &self,
        olddirfd: FileDesc,
        oldpath: UserInPtr<u8>,
        newdirfd: FileDesc,
        newpath: UserInPtr<u8>,
        flags: usize,
    ) -> SysResult {
        // Flags first, as Linux does: a bad flag word is EINVAL whatever the
        // paths are.
        let flags = at_flags(flags, LINKAT_FLAGS)?;
        let oldpath = &*oldpath.as_c_path()?;
        let newpath = &*newpath.as_c_path()?;
        info!(
            "linkat: olddirfd={:?}, oldpath={:?}, newdirfd={:?}, newpath={:?}, flags={:?}",
            olddirfd, oldpath, newdirfd, newpath, flags
        );

        let proc = self.linux_process();
        let (new_dir_path, new_last) = last_component(newpath)?;
        let trailing_slash = has_trailing_slash(newpath);
        let new_file_name = new_last.to_mkdir()?;
        let follow = flags.contains(AtFlags::SYMLINK_FOLLOW);
        // `AT_EMPTY_PATH`: the file `olddirfd` is open on (`LOOKUP_EMPTY`).
        // Linux asks that the descriptor's opening credentials be the
        // caller's, or `CAP_DAC_READ_SEARCH`; a descriptor here carries no
        // credentials of its own, so what a process holds it may link.
        // Without the flag an empty path is `ENOENT`, from the lookup.
        let inode = if flags.contains(AtFlags::EMPTY_PATH) && oldpath.is_empty() {
            inode_of_dirfd(proc, olddirfd)?
        } else {
            proc.lookup_inode_at(olddirfd, oldpath, follow)?
        };
        let (new_dir_inode, new_dir_walked) = proc.lookup_parent_walked(newdirfd, new_dir_path)?;
        let new_dir_metadata = new_dir_inode.metadata()?;
        // `do_linkat`: the new name is looked up (`filename_create`, EEXIST)
        // before the parent's mode and before `may_linkat` and `vfs_link`
        // decide whether THIS file may be linked at all: a directory never,
        // another user's file only when it is a safe source
        // (`protected_hardlinks`). See `check_link`.
        if new_dir_inode.find(new_file_name).is_ok() {
            return Err(LxError::EEXIST);
        }
        // `filename_create`: a trailing slash on a new name is `ENOENT`, then
        // `mnt_want_write` is `EROFS`; and `do_linkat` refuses another mount
        // (`EXDEV`) before `may_create` looks at the directory's mode.
        if trailing_slash {
            return Err(LxError::ENOENT);
        }
        missing_in_proc(&new_dir_inode)?;
        if linux_object::fs::path_is_read_only(&new_dir_walked.path()) {
            return Err(LxError::EROFS);
        }
        let (from_mnt, to_mnt) = (
            linux_object::fs::mount_id_of(&inode),
            linux_object::fs::mount_id_of(&new_dir_inode),
        );
        if from_mnt != 0 && to_mnt != 0 && from_mnt != to_mnt {
            return Err(LxError::EXDEV);
        }
        super::mount_api::across_clones(proc, (olddirfd, oldpath), (newdirfd, newpath))?;
        let metadata = inode.metadata()?;
        // `may_linkat` (protected hard links, `EPERM`) runs before
        // `vfs_link`'s `may_create` (`EACCES` on the new parent), and
        // `vfs_link` refuses a directory (`EPERM`) only after that. A
        // directory is asked here as what `may_linkat` sees in it: something
        // that is not a regular file, fine only for its owner.
        let mut as_linkat = metadata.clone();
        if as_linkat.type_ == FileType::Dir {
            as_linkat.type_ = FileType::SymLink;
        }
        proc.check_link(&as_linkat)?;
        // `security_path_link`: Landlock's refer rules.
        if linux_object::landlock::current().is_some() {
            let old_dir = parent_of_walk(
                proc,
                olddirfd,
                oldpath,
                flags.contains(AtFlags::EMPTY_PATH) && oldpath.is_empty(),
            );
            linux_object::landlock::fs::refer_check(
                &proc.root_inode(),
                (&old_dir, None),
                &inode,
                (&new_dir_walked.path(), Some(&new_dir_inode)),
                None,
                false,
                false,
                false,
            )?;
        }
        proc.check_access(&new_dir_metadata, 0o3, true)?;
        proc.check_link(&metadata)?;
        // `vfs_link`: a file with no name left stays without one, unless it
        // is an `O_TMPFILE` that may still be named (`I_LINKABLE`).
        if metadata.type_ != FileType::Dir
            && metadata.nlinks == 0
            && !super::tmpfile::take_linkable(&inode)
        {
            return Err(LxError::ENOENT);
        }
        new_dir_inode
            .link(new_file_name, &inode)
            .map_err(no_such_dir_op)?;
        linux_object::fs::dcache_invalidate_name(&new_dir_inode, new_file_name);
        Ok(0)
    }

    /// delete name/possibly file it refers to
    /// If that name was the last link to a file and no processes have the file open, the file is deleted.
    /// If the name was the last link to a file but any processes still have the file open,
    /// the file will remain in existence until the last file descriptor referring to it is closed.
    pub fn sys_unlink(&self, path: UserInPtr<u8>) -> SysResult {
        self.sys_unlinkat(FileDesc::CWD, path, 0)
    }

    /// remove directory entry relative to directory file descriptor
    /// The unlinkat() system call operates in exactly the same way as either unlink or rmdir.
    pub fn sys_unlinkat(&self, dirfd: FileDesc, path: UserInPtr<u8>, flags: usize) -> SysResult {
        let path = &*path.as_c_path()?;
        self.unlinkat_path(dirfd, path, flags)
    }

    /// [`sys_unlinkat`](Self::sys_unlinkat) of a path already in the kernel.
    pub(crate) fn unlinkat_path(&self, dirfd: FileDesc, path: &str, flags: usize) -> SysResult {
        let remove_dir = unlinkat_removes_a_directory(flags)?;
        info!(
            "unlinkat: dirfd={:?}, path={:?}, remove_dir={}",
            dirfd, path, remove_dir
        );

        let proc = self.linux_process();
        let (dir_path, last) = last_component(path)?;
        // `filename_parentat` walks to the parent before the last name's
        // kind is judged: `file/.` is `ENOTDIR` (the walk), not `EISDIR`.
        let parent = proc.lookup_parent_walked(dirfd, dir_path);
        if let Ok((dir, _)) = &parent {
            if !matches!(last, LastComponent::Root) && dir.metadata()?.type_ != FileType::Dir {
                return Err(LxError::ENOTDIR);
            }
        }
        let file_name = if remove_dir {
            last.to_rmdir()?
        } else {
            last.to_unlink()?
        };
        let (dir_inode, dir_walked) = parent?;
        let dir_metadata = dir_inode.metadata()?;
        // The name first, the parent's mode after: `do_unlinkat` resolves it
        // with search permission alone and answers `ENOENT` from the lookup,
        // and `may_delete`'s write check comes later. `rm -f dir/absent` in a
        // directory the caller may not write said "Permission denied" where it
        // has to say "No such file or directory", so every script with the
        // usual "already gone, fine" branch on `ENOENT` took the error branch.
        let file_inode = dir_inode
            .find(file_name)
            .map_err(|e| read_only_first(e.into(), || dir_walked.path()))?;
        let file_metadata = file_inode.metadata()?;
        let is_dir = file_metadata.type_ == FileType::Dir;
        // `unlink("f/")` is `do_unlinkat`'s `slashes:`, before `vfs_unlink`.
        if !remove_dir && !is_dir && has_trailing_slash(path) {
            return Err(LxError::ENOTDIR);
        }
        // `may_delete`: write permission, then the sticky bit, and only then
        // the type (`EISDIR`/`ENOTDIR`): a stranger in `/tmp` is told `EPERM`
        // whatever the name is.
        // `security_path_unlink` / `security_path_rmdir`, before `may_delete`.
        landlock_in_dir(
            proc,
            &dir_walked,
            &dir_inode,
            if remove_dir {
                linux_object::landlock::access_fs::REMOVE_DIR
            } else {
                linux_object::landlock::access_fs::REMOVE_FILE
            },
        )?;
        proc.check_access(&dir_metadata, 0o3, true)
            .map_err(|e| read_only_first(e, || dir_walked.path()))?;
        proc.check_sticky(&dir_metadata, &file_metadata)
            .map_err(|e| read_only_first(e, || dir_walked.path()))?;
        unlinkat_type_check(remove_dir, is_dir, has_trailing_slash(path))?;
        if !remove_dir {
            self.hunter_allows_unlink(&dir_walked, file_name)?;
        }
        let removal = super::inotify_hooks::Removal::of(&dir_inode, file_name);
        dir_inode.unlink(file_name).map_err(no_such_dir_op)?;
        linux_object::fs::dcache_invalidate_name(&dir_inode, file_name);
        if let Some(removal) = removal {
            removal.done(file_name);
        }
        if file_metadata.type_ == FileType::File && file_metadata.nlinks <= 1 {
            linux_object::fs::release_removed_cache(file_inode);
        }
        Ok(0)
    }

    /// change name/location of file
    pub fn sys_rename(&self, oldpath: UserInPtr<u8>, newpath: UserInPtr<u8>) -> SysResult {
        self.sys_renameat(FileDesc::CWD, oldpath, FileDesc::CWD, newpath)
    }

    /// rename file relative to directory file descriptors
    pub fn sys_renameat(
        &self,
        olddirfd: FileDesc,
        oldpath: UserInPtr<u8>,
        newdirfd: FileDesc,
        newpath: UserInPtr<u8>,
    ) -> SysResult {
        self.sys_renameat2(olddirfd, oldpath, newdirfd, newpath, 0)
    }

    /// rename with a `flags` argument (see renameat2(2)).
    ///
    /// `RENAME_NOREPLACE` is honoured: the rename fails with `EEXIST` instead
    /// of clobbering an existing target — what coreutils `mv -n` and atomic
    /// create-then-publish patterns rely on. `RENAME_EXCHANGE` / `WHITEOUT`
    /// answer `EINVAL`, the documented reply of a filesystem without support,
    /// so callers take their fallback path.
    pub fn sys_renameat2(
        &self,
        olddirfd: FileDesc,
        oldpath: UserInPtr<u8>,
        newdirfd: FileDesc,
        newpath: UserInPtr<u8>,
        flags: usize,
    ) -> SysResult {
        let oldpath = &*oldpath.as_c_path()?;
        let newpath = &*newpath.as_c_path()?;
        info!(
            "renameat2: olddirfd={:?}, oldpath={:?}, newdirfd={:?}, newpath={:?}, flags={:#x}",
            olddirfd, oldpath, newdirfd, newpath, flags
        );
        check_rename_flags(flags)?;

        let proc = self.linux_process();
        // A whiteout needs no `CAP_MKNOD` since Linux 5.8 ("vfs: allow
        // unprivileged whiteout creation"): it is a 0:0 node nobody can
        // open as a device.
        let (old_dir_path, old_last) = last_component(oldpath)?;
        let (new_dir_path, new_last) = last_component(newpath)?;
        let old_file_name = old_last.to_rename()?;
        let new_file_name = new_last.to_rename()?;
        // The parents are intermediate components: a symlink among them is
        // followed, as everywhere else (`mv x /tmp/link-to-dir/y`).
        let (old_dir_inode, old_dir_walked) = proc.lookup_parent_walked(olddirfd, old_dir_path)?;
        let (new_dir_inode, new_dir_walked) = proc.lookup_parent_walked(newdirfd, new_dir_path)?;
        // `do_renameat2`: `if (old_path.mnt != new_path.mnt) goto exit2;`
        // (`EXDEV`), right after the two parents: a bind of the same
        // filesystem is another mount.
        let (from_mnt, to_mnt) = (
            linux_object::fs::mount_id_of(&old_dir_inode),
            linux_object::fs::mount_id_of(&new_dir_inode),
        );
        if from_mnt != 0 && to_mnt != 0 && from_mnt != to_mnt {
            return Err(LxError::EXDEV);
        }
        super::mount_api::across_clones(proc, (olddirfd, oldpath), (newdirfd, newpath))?;
        let old_dir_metadata = old_dir_inode.metadata()?;
        let new_dir_metadata = new_dir_inode.metadata()?;
        // The source name first: `do_renameat2` resolves both sides before
        // `may_delete`/`may_create` look at either parent, so a source that is
        // not there is `ENOENT` and not `EACCES`.
        let old_inode = old_dir_inode.find(old_file_name)?;
        // Then the target's: in `/proc` a name that is not there is
        // `ENOENT` from that lookup, and RENAME_NOREPLACE's `EEXIST`, the
        // slash rules and the ancestor trap all come before `vfs_rename`
        // asks about either parent's mode (`may_delete`, `may_create`).
        // An error a FUSE server answers that lookup with is the rename's,
        // before Landlock or the modes are asked about (`lookup_one_qstr_excl`).
        let new_inode = match new_dir_inode.find(new_file_name) {
            Ok(inode) => Some(inode),
            Err(FsError::EntryNotFound) => None,
            Err(e) if linux_object::fs::fuse::is_fuse_inode(&new_dir_inode) => return Err(e.into()),
            Err(_) => None,
        };
        if new_inode.is_none() {
            missing_in_proc(&new_dir_inode)?;
            // The filesystem's lookup refuses a name past `NAME_MAX`
            // (`simple_lookup`, `ext4_lookup`): `ENAMETOOLONG`, where a move
            // to it used to succeed (gVisor `RenameTest.FileNameTooLong`).
            if new_file_name.len() > NAME_MAX {
                return Err(LxError::ENAMETOOLONG);
            }
        }
        if flags & RENAME_NOREPLACE != 0 && new_inode.is_some() {
            return Err(LxError::EEXIST);
        }
        let old_metadata = old_inode.metadata()?;
        if flags & RENAME_EXCHANGE != 0 {
            let Some(new_inode) = new_inode else {
                return Err(LxError::ENOENT);
            };
            return self.rename_exchange(
                (
                    &old_dir_inode,
                    &old_dir_metadata,
                    &old_dir_walked,
                    old_file_name,
                    &old_metadata,
                ),
                (
                    &new_dir_inode,
                    &new_dir_metadata,
                    &new_dir_walked,
                    new_file_name,
                    &new_inode.metadata()?,
                ),
            );
        }
        if flags & RENAME_WHITEOUT != 0
            && !matches!(
                old_dir_inode.fs().info().ftype,
                rcore_fs::vfs::TMPFS_MAGIC | rcore_fs::vfs::BTRFS_SUPER_MAGIC
            )
        {
            // Only a filesystem that can hold a whiteout takes one.
            return Err(LxError::EINVAL);
        }
        rename_slash_check(
            old_metadata.type_ == FileType::Dir,
            has_trailing_slash(oldpath),
            has_trailing_slash(newpath),
        )?;
        // `do_renameat2`: "source should not be an ancestor of target" is
        // EINVAL before any permission is asked (`lock_rename`'s trap).
        if old_metadata.type_ == FileType::Dir && is_same_or_below(&new_dir_inode, &old_metadata)? {
            return Err(LxError::EINVAL);
        }
        // And "target should not be an ancestor of source": `ENOTEMPTY`,
        // the other half of the same trap, also before Landlock asks.
        if let Some(new_inode) = new_inode.as_ref() {
            let new_meta = new_inode.metadata()?;
            if new_meta.type_ == FileType::Dir && is_same_or_below(&old_dir_inode, &new_meta)? {
                return Err(LxError::ENOTEMPTY);
            }
        }
        // `security_path_rename`: Landlock's refer rules, before
        // `vfs_rename` looks at whether anything moves at all.
        if linux_object::landlock::current().is_some() {
            linux_object::landlock::fs::refer_check(
                &proc.root_inode(),
                (&old_dir_walked.path(), Some(&old_dir_inode)),
                &old_inode,
                (&new_dir_walked.path(), Some(&new_dir_inode)),
                new_dir_inode.find(new_file_name).ok().as_ref(),
                true,
                false,
                flags & RENAME_WHITEOUT != 0,
            )?;
        }
        let new_metadata = new_inode.map(|i| i.metadata()).transpose()?;
        // `vfs_rename`: "if (source == target) return 0;" -- a rename onto
        // the name's own inode (itself, or another link to it) does nothing
        // and asks no permission (gVisor `LinkAndRenameMissing`).
        if new_metadata
            .as_ref()
            .is_some_and(|m| (m.dev, m.inode) == (old_metadata.dev, old_metadata.inode))
        {
            return Ok(0);
        }
        proc.check_access(&old_dir_metadata, 0o3, true)
            .map_err(|e| read_only_first(e, || old_dir_walked.path()))?;
        proc.check_access(&new_dir_metadata, 0o3, true)
            .map_err(|e| read_only_first(e, || new_dir_walked.path()))?;
        proc.check_rename(
            &old_dir_metadata,
            &old_metadata,
            &new_dir_metadata,
            new_metadata.as_ref(),
        )?;
        self.hunter_allows_rename(
            &old_dir_walked,
            old_file_name,
            &new_dir_walked,
            new_file_name,
        )?;
        let replaced = super::inotify_hooks::Removal::of(&new_dir_inode, new_file_name);
        old_dir_inode
            .move_(old_file_name, &new_dir_inode, new_file_name)
            .map_err(no_such_dir_op)?;
        if flags & RENAME_WHITEOUT != 0 {
            // The whiteout: a character device 0:0 where the source was.
            let w = old_dir_inode.create2(old_file_name, FileType::CharDevice, 0, 0)?;
            proc.initialize_created_metadata(&w, Some(&old_dir_metadata), 0, false)?;
        }
        linux_object::fs::dcache_invalidate_name(&old_dir_inode, old_file_name);
        linux_object::fs::dcache_invalidate_name(&new_dir_inode, new_file_name);
        super::inotify_hooks::moved(
            &old_dir_inode,
            old_file_name,
            &new_dir_inode,
            new_file_name,
            replaced,
        );
        Ok(0)
    }

    /// `renameat2(RENAME_EXCHANGE)`: the two names trade what they name.
    /// Both sides are asked what a rename asks of a source (`may_delete`
    /// and the sticky rule, and write permission on a directory that
    /// changes parent), since each one leaves its directory.
    #[allow(clippy::type_complexity)]
    fn rename_exchange(
        &self,
        old: (&Arc<dyn INode>, &Metadata, &Walked, &str, &Metadata),
        new: (&Arc<dyn INode>, &Metadata, &Walked, &str, &Metadata),
    ) -> SysResult {
        let (old_dir, old_dir_meta, old_walked, old_name, old_meta) = old;
        let (new_dir, new_dir_meta, new_walked, new_name, new_meta) = new;
        let same = (old_meta.dev, old_meta.inode) == (new_meta.dev, new_meta.inode);
        // Neither may become its own descendant.
        if !same && old_meta.type_ == FileType::Dir && is_same_or_below(new_dir, old_meta)? {
            return Err(LxError::EINVAL);
        }
        if !same && new_meta.type_ == FileType::Dir && is_same_or_below(old_dir, new_meta)? {
            return Err(LxError::EINVAL);
        }
        let proc = self.linux_process();
        // `security_path_rename` comes before `vfs_rename`'s "nothing moves".
        if linux_object::landlock::current().is_some() {
            let old_inode = old_dir.find(old_name)?;
            let new_inode = new_dir.find(new_name)?;
            linux_object::landlock::fs::refer_check(
                &proc.root_inode(),
                (&old_walked.path(), Some(old_dir)),
                &old_inode,
                (&new_walked.path(), Some(new_dir)),
                Some(&new_inode),
                true,
                true,
                false,
            )?;
        }
        if same {
            return Ok(0);
        }
        proc.check_access(old_dir_meta, 0o3, true)?;
        proc.check_access(new_dir_meta, 0o3, true)?;
        proc.check_rename(old_dir_meta, old_meta, new_dir_meta, None)?;
        proc.check_rename(new_dir_meta, new_meta, old_dir_meta, None)?;
        self.hunter_allows_rename(old_walked, old_name, new_walked, new_name)?;
        self.hunter_allows_rename(new_walked, new_name, old_walked, old_name)?;
        old_dir
            .exchange(old_name, new_dir, new_name)
            .map_err(|e| match e {
                FsError::NotSupported => LxError::EINVAL,
                e => no_such_dir_op(e),
            })?;
        linux_object::fs::dcache_invalidate_name(old_dir, old_name);
        linux_object::fs::dcache_invalidate_name(new_dir, new_name);
        Ok(0)
    }

    /// read value of symbolic link
    pub fn sys_readlink(&self, path: UserInPtr<u8>, base: UserOutPtr<u8>, len: usize) -> SysResult {
        self.sys_readlinkat(FileDesc::CWD, path, base, len)
    }

    /// read value of symbolic link relative to directory file descriptor
    /// readlink() places the contents of the symbolic link path in the buffer base, which has size len
    /// TODO: recursive link resolution and loop detection
    pub fn sys_readlinkat(
        &self,
        dirfd: FileDesc,
        path: UserInPtr<u8>,
        mut base: UserOutPtr<u8>,
        len: usize,
    ) -> SysResult {
        // `do_readlinkat`: `bufsiz <= 0` is EINVAL before the path is read.
        let len = crate::intarg::readlink_bufsiz(len)?;
        let path = &*path.as_c_path()?;
        info!(
            "readlinkat: dirfd={:?}, path={:?}, base={:?}, len={}",
            dirfd, path, base, len
        );

        let proc = self.linux_process();
        // `do_readlinkat` always looks up with `LOOKUP_EMPTY`: an empty path
        // is the file `dirfd` is open on, which is how a link opened with
        // `O_PATH | O_NOFOLLOW` is read (2.6.39+). Anything but a link there
        // is `ENOENT` (`empty ? -ENOENT : -EINVAL`). Steam's pressure-vessel
        // resolves every path in its container this way, and took
        // `/lib64 -> usr/lib64` for a file that was not a directory.
        if path.is_empty() {
            let inode = inode_of_dirfd(proc, dirfd)?;
            if inode.metadata()?.type_ != FileType::SymLink {
                return Err(LxError::ENOENT);
            }
            let mut buf = crate::try_zeroed_buf(len.min(4096))?;
            let n = inode.read_at(0, &mut buf)?;
            base.write_array(&buf[..n])?;
            return Ok(n);
        }
        // A trailing slash resolves the link (`LOOKUP_FOLLOW`) to what must
        // be a directory: `ENOTDIR` or `ENOENT` from the lookup, else
        // `EINVAL`, a directory not being a symlink. Splitting the name off
        // used to read the link `l` for `readlink("l/")`.
        if has_trailing_slash(path) {
            proc.lookup_inode_at(dirfd, path, false)?;
            return Err(LxError::EINVAL);
        }
        // readlink(2) follows the links on the way to the last component and
        // not the last one, which is what a lookup that does not follow does.
        // Asking for the whole path is also what reaches the magic links that
        // `lookup_inode_at` special-cases on the full path string
        // (`/proc/self/exe`, `/proc/self/fd/N`, ...): Firefox reads
        // `/proc/self/exe` to find its install dir. Until the walk followed
        // the links on the way, this fell back to looking the parent up with
        // follow and the name in it, for libdrm's
        // `readlink("/sys/dev/char/226:0/device/subsystem")`.
        let inode = proc.lookup_inode_at(dirfd, path, false)?;
        if inode.metadata()?.type_ != FileType::SymLink {
            return Err(LxError::EINVAL);
        }
        // TODO: recursive link resolution and loop detection
        let cap_len = len.min(4096);
        let mut buf = crate::try_zeroed_buf(cap_len)?;
        let len = inode.read_at(0, &mut buf)?;
        base.write_array(&buf[..len])?;
        Ok(len)
    }

    /// Change the current directory to the one specified by the file descriptor.
    pub fn sys_fchdir(&self, fd: FileDesc) -> SysResult {
        info!("fchdir: fd={:?}", fd);

        let proc = self.linux_process();
        let file = proc.get_file_or(fd, LxError::ENOTDIR)?;
        let info = file.metadata()?;
        if info.type_ != FileType::Dir {
            return Err(LxError::ENOTDIR);
        }
        let verdict = proc.check_access(&info, 0o1, true);
        linux_object::fs::fd_permission(verdict, &file.inode(), self.zircon_process())?;
        // The directory the descriptor holds, even one that has been removed
        // since, which its path no longer leads to.
        proc.enter_directory_shared(file.inode(), &cwd::physical_dir(proc, file.path()));
        Ok(0)
    }

    /// create a symbolic link relative to directory file descriptor
    pub fn sys_symlinkat(
        &self,
        target: UserInPtr<u8>,
        newdirfd: FileDesc,
        linkpath: UserInPtr<u8>,
    ) -> SysResult {
        let target = &*target.as_c_path()?;
        let linkpath = &*linkpath.as_c_path()?;
        info!(
            "symlinkat: target={:?}, newdirfd={:?}, linkpath={:?}",
            target, newdirfd, linkpath
        );

        // `do_symlinkat`: an empty target is `ENOENT` (`getname` again),
        // before the link's own name is looked at.
        if target.is_empty() {
            return Err(LxError::ENOENT);
        }
        // `getname` copies at most PATH_MAX bytes, NUL included: a longer
        // target is `ENAMETOOLONG` (pjdfstest symlink/03).
        if target.len() >= 4096 {
            return Err(LxError::ENAMETOOLONG);
        }
        let (dir_path, last) = last_component(linkpath)?;
        let file_name = last.to_create(has_trailing_slash(linkpath))?;
        let proc = self.linux_process();
        let (inode, walked) = proc.lookup_parent_walked(newdirfd, dir_path)?;
        let dir_metadata = inode.metadata()?;
        // The name is looked up BEFORE the parent's mode, as `filename_create`
        // does it: Linux answers `EEXIST` from the lookup and only then asks
        // `may_create` about the parent. See `sys_mkdirat`, where the reverse
        // order cost a whole desktop its sound daemon.
        if inode.find(file_name).is_ok() {
            return Err(LxError::EEXIST);
        }
        missing_in_proc(&inode)?;
        landlock_in_dir(
            proc,
            &walked,
            &inode,
            linux_object::landlock::access_fs::MAKE_SYM,
        )?;
        proc.check_access(&dir_metadata, 0o3, true)
            .map_err(|e| read_only_first(e, || walked.path()))?;
        // A FUSE server makes a link with its target in one request.
        if let Some(r) = linux_object::fs::fuse::symlink(
            &inode,
            file_name,
            &alloc::string::String::from_utf8_lossy(&kernel_hal::user_path::path_to_bytes(target)),
        ) {
            r?;
            linux_object::fs::dcache_invalidate_name(&inode, file_name);
            return Ok(0);
        }
        // A symlink's mode is always 0777: `vfs_symlink` asks for
        // `S_IALLUGO` and no umask is applied (btrfs/007: a received symlink
        // came out 0755 under `umask 022`, unlike its source).
        let mode = 0o777;
        let symlink_inode = inode
            .create(file_name, FileType::SymLink, mode as u32)
            .map_err(no_such_dir_op)?;
        // As in `sys_mkdirat`: the name exists now, even if what follows fails.
        linux_object::fs::dcache_invalidate_name(&inode, file_name);
        // The owner (whose quota may be full: `EDQUOT`) and then the target
        // (`EDQUOT`, `ENOSPC`): either failing fails the whole `symlink`, as
        // on Linux, and no empty link is left behind (generic/233). The
        // target is kept as the bytes the caller gave (`page_symlink`), not
        // as the escapes it was carried in: `readlink` hands back exactly
        // what is stored.
        let made = proc
            .initialize_created_metadata(&symlink_inode, Some(&dir_metadata), mode, false)
            .and_then(|()| {
                symlink_inode
                    .write_at(0, &kernel_hal::user_path::path_to_bytes(target))
                    .map_err(LxError::from)
            });
        undo_create_on_err(&inode, file_name, made.map(|_| ()))?;
        Ok(0)
    }

    /// create a symbolic link
    pub fn sys_symlink(&self, target: UserInPtr<u8>, linkpath: UserInPtr<u8>) -> SysResult {
        self.sys_symlinkat(target, FileDesc::CWD, linkpath)
    }
}

/// A directory position that can be read one entry at a time and, when the
/// entry just read turns out not to fit, told to hand it back.
///
/// `getdents64` and FreeBSD's `getdirentries` both read an entry *before*
/// they know whether its record fits in what is left of the caller's buffer.
/// Both used to drop the one that did not: consumed from the directory
/// position, written nowhere, absent from every later call. A listing that
/// took more than one buffer lost one name per buffer, and glibc's `readdir`
/// asks in 32 KiB pieces, so any directory past a few hundred entries came
/// out short in `ls`, `find`, `rm -r` and everything built on them.
pub(crate) trait DirEntries {
    /// The next entry, or `None` at the end of the directory.
    fn next_entry(&mut self) -> LxResult<Option<(Metadata, String)>>;
    /// Hand back the entry `next_entry` just returned.
    fn unread_entry(&mut self);
    /// The position an `lseek` takes to resume right after the entry
    /// `next_entry` just returned: the entry's `d_off`.
    fn position(&self) -> u64;
}

impl DirEntries for Arc<File> {
    fn next_entry(&mut self) -> LxResult<Option<(Metadata, String)>> {
        match self.read_entry_with_metadata() {
            Ok(entry) => Ok(Some(entry)),
            Err(LxError::ENOENT) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn unread_entry(&mut self) {
        File::unread_entry(self);
    }

    fn position(&self) -> u64 {
        self.dir_position()
    }
}

/// Feed directory entries to `push` until it refuses one or the directory
/// ends. `push` gets the position that follows the entry (its `d_off`: what
/// `lseek` takes to resume after it, and what glibc's `telldir` reports),
/// and returns whether the entry fitted; the one it refuses is handed back
/// to `src`, so the next call starts with it.
///
/// Returns how many entries were pushed. Refusing the very first one is
/// `EINVAL`, as Linux answers a buffer too small to hold a single record
/// (`filldir64`: `if (reclen > buf->count) return -EINVAL`): the caller
/// would otherwise take an empty answer for the end of the directory.
pub(crate) fn collect_dirents(
    src: &mut impl DirEntries,
    mut push: impl FnMut(u64, &Metadata, &str) -> bool,
) -> LxResult<usize> {
    let mut pushed = 0;
    loop {
        match src.next_entry() {
            Ok(Some((meta, name))) => {
                if !push(src.position(), &meta, &name) {
                    src.unread_entry();
                    if pushed == 0 {
                        return Err(LxError::EINVAL);
                    }
                    break;
                }
                pushed += 1;
            }
            Ok(None) => break,
            // An error AFTER something was read is not this call's answer.
            // `next_entry` has already moved the directory position past the
            // entries handed over, so propagating here dropped every one of
            // them: `ls` and `find` silently missed a run of names whenever
            // one entry's metadata would not resolve. `getdents64` does the
            // opposite -- `lastdirent = buf.current_dir; if (lastdirent) ...
            // error = count - buf.count;` -- so the names go out now and the
            // error surfaces on the next call, which starts at the entry that
            // failed.
            Err(e) => {
                if pushed == 0 {
                    return Err(e);
                }
                break;
            }
        }
    }
    Ok(pushed)
}

#[cfg(test)]
mod getcwd_tests {
    //! What the raw `getcwd` hands back in `rax`: a length, not an address.

    use super::*;

    fn call(cwd: &str, len: usize) -> (SysResult, [u8; 16]) {
        let mut buf = [0xaau8; 16];
        let r = getcwd_into(cwd, UserOutPtr::from(buf.as_mut_ptr() as usize), len);
        (r, buf)
    }

    /// The length of the string with its NUL, as `sys_getcwd` returns it.
    /// Go's `syscall.Getwd` refuses anything else; glibc kept the number in
    /// an `int`.
    #[test]
    fn returns_the_length_with_the_nul_not_the_address() {
        let (r, buf) = call("/tmp", 16);
        assert_eq!(r, Ok(5));
        assert_eq!(&buf[..5], b"/tmp\0");
        assert_eq!(buf[5], 0xaa, "nothing past the NUL");
        let (r, buf) = call("/", 16);
        assert_eq!(r, Ok(2));
        assert_eq!(&buf[..2], b"/\0");
    }

    /// A buffer exactly the string's length has no room for the NUL and
    /// is `ERANGE`, untouched; one byte more fits.
    #[test]
    fn a_buffer_without_room_for_the_nul_is_erange() {
        let (r, buf) = call("/tmp", 4);
        assert_eq!(r, Err(LxError::ERANGE));
        assert!(buf.iter().all(|&b| b == 0xaa), "nothing was written");
        assert_eq!(call("/tmp", 5).0, Ok(5));
        assert_eq!(call("/tmp", 0).0, Err(LxError::ERANGE));
    }
}

#[cfg(test)]
mod dirent_collection_tests {
    use super::*;
    use alloc::vec::Vec;
    use core::convert::TryInto;
    use linux_object::fs::vfs::Timespec;

    /// A directory that hands out the names it was given, once each, and
    /// remembers its position like a `File` does.
    struct Names {
        names: Vec<&'static str>,
        pos: usize,
    }

    fn entry(ino: usize) -> Metadata {
        Metadata {
            dev: 0,
            inode: ino,
            size: 0,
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
        }
    }

    impl DirEntries for Names {
        fn next_entry(&mut self) -> LxResult<Option<(Metadata, String)>> {
            let name = match self.names.get(self.pos) {
                Some(n) => *n,
                None => return Ok(None),
            };
            self.pos += 1;
            Ok(Some((entry(self.pos), String::from(name))))
        }

        fn unread_entry(&mut self) {
            self.pos -= 1;
        }

        fn position(&self) -> u64 {
            self.pos as u64
        }
    }

    /// Collect with room for `room` entries per call.
    fn call(src: &mut Names, room: usize) -> LxResult<Vec<String>> {
        let mut got = Vec::new();
        collect_dirents(src, |_, _, name| {
            if got.len() == room {
                return false;
            }
            got.push(String::from(name));
            true
        })?;
        Ok(got)
    }

    #[test]
    fn an_entry_that_does_not_fit_comes_out_on_the_next_call() {
        let mut dir = Names {
            names: vec!["a", "b", "c", "d", "e"],
            pos: 0,
        };
        // Two per call: the third entry is read, refused, and must not be lost.
        assert_eq!(call(&mut dir, 2).unwrap(), ["a", "b"]);
        assert_eq!(call(&mut dir, 2).unwrap(), ["c", "d"]);
        assert_eq!(call(&mut dir, 2).unwrap(), ["e"]);
        // The end of the directory is an empty answer, not an error.
        assert_eq!(call(&mut dir, 2).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn the_count_is_what_was_pushed() {
        let mut dir = Names {
            names: vec!["a", "b", "c"],
            pos: 0,
        };
        let mut seen = 0;
        let n = collect_dirents(&mut dir, |_, _, _| {
            seen += 1;
            seen <= 2
        })
        .unwrap();
        assert_eq!(n, 2);
        assert_eq!(dir.pos, 2, "the refused entry is back in the directory");
    }

    /// `d_off` is where `lseek` resumes after the entry, so it is the
    /// position *after* it, and it climbs with the listing. It was 0 for
    /// every entry, which made `seekdir(telldir())` a `rewinddir`.
    #[test]
    fn each_entry_carries_the_position_that_follows_it() {
        let mut dir = Names {
            names: vec!["a", "b", "c"],
            pos: 0,
        };
        let mut offs = Vec::new();
        collect_dirents(&mut dir, |next, _, _| {
            offs.push(next);
            true
        })
        .unwrap();
        assert_eq!(offs, [1, 2, 3]);
        // Read back from where the second entry said to resume: the third.
        dir.pos = offs[1] as usize;
        assert_eq!(call(&mut dir, 8).unwrap(), ["c"]);
    }

    #[test]
    fn the_writer_puts_the_offset_it_was_given_in_d_off() {
        let buf = [0u8; 64];
        let mut w = DirentBufWriter::new(buf.len());
        assert!(w.try_write(7, 0x1234, DirentType::REG.bits(), "hi"));
        let b = w.as_slice();
        assert_eq!(u64::from_le_bytes(b[0..8].try_into().unwrap()), 7);
        // `d_off` is the second field of `linux_dirent64`.
        assert_eq!(u64::from_le_bytes(b[8..16].try_into().unwrap()), 0x1234);
    }

    #[test]
    fn a_buffer_too_small_for_one_entry_is_einval_and_keeps_the_entry() {
        let mut dir = Names {
            names: vec!["a", "b"],
            pos: 0,
        };
        assert_eq!(call(&mut dir, 0), Err(LxError::EINVAL));
        // Nothing was consumed: a bigger buffer starts where it should.
        assert_eq!(call(&mut dir, 8).unwrap(), ["a", "b"]);
    }

    #[test]
    fn an_error_from_the_directory_comes_through() {
        struct Broken;
        impl DirEntries for Broken {
            fn next_entry(&mut self) -> LxResult<Option<(Metadata, String)>> {
                Err(LxError::EIO)
            }
            fn unread_entry(&mut self) {}
            fn position(&self) -> u64 {
                0
            }
        }
        assert_eq!(
            collect_dirents(&mut Broken, |_, _, _| true),
            Err(LxError::EIO)
        );
    }

    /// An error that arrives after an entry was handed over is the next
    /// call's answer, not this one's.
    ///
    /// `getdents64` does the same (`lastdirent = buf.current_dir; if
    /// (lastdirent) ... error = count - buf.count;`), and the reason is that
    /// `next_entry` has already moved the directory position past the names
    /// it gave out: answering with the error throws those names away and
    /// nothing can ask for them again, so `ls` and `find` silently miss a
    /// run of entries whenever one of them will not resolve. The test above
    /// covers the other half, where the very first entry fails and the error
    /// is all there is to say.
    #[test]
    fn an_error_after_an_entry_waits_for_the_next_call() {
        struct TwoThenBroken {
            pos: usize,
        }
        impl DirEntries for TwoThenBroken {
            fn next_entry(&mut self) -> LxResult<Option<(Metadata, String)>> {
                if self.pos >= 2 {
                    return Err(LxError::EIO);
                }
                self.pos += 1;
                Ok(Some((entry(self.pos), String::from("name"))))
            }
            fn unread_entry(&mut self) {
                self.pos -= 1;
            }
            fn position(&self) -> u64 {
                self.pos as u64
            }
        }

        let mut dir = TwoThenBroken { pos: 0 };
        let mut names = Vec::new();
        assert_eq!(
            collect_dirents(&mut dir, |_, _, name| {
                names.push(String::from(name));
                true
            }),
            Ok(2),
            "the two entries that were read are the answer"
        );
        assert_eq!(names.len(), 2);
        // Nothing is pushed this time, so now the error is all there is.
        assert_eq!(collect_dirents(&mut dir, |_, _, _| true), Err(LxError::EIO));
    }
}

#[allow(dead_code)]
// `C` for the field order the uapi fixes, `packed` for the size: `repr(C)`
// alone aligns the struct to 8 and pads it to 24, which is what the note
// this replaces was about, but `packed` takes the alignment to 1 and the
// size back to the 19 bytes of `struct linux_dirent64`'s header. `repr(Rust)`
// gave the same 19 bytes here and promises nothing about the order they come
// in -- and the order is the ABI, since `getdents64` is the one place these
// bytes leave the kernel.
#[repr(C, packed)]
pub struct LinuxDirent64 {
    /// Inode number
    ino: u64,
    /// Offset to next structure
    offset: u64,
    /// Size of this dirent
    reclen: u16,
    /// File type
    type_: u8,
    /// Filename (null-terminated)
    name: [u8; 0],
}

/// directory entry buffer writer: the records of one answer, up to `limit`
/// bytes in all.
///
/// The records are appended to a buffer that is not zeroed beforehand: only
/// what is written is, record by record, padding included. The buffer was
/// zeroed whole, up to 256 KiB of stores per `getdents64` that hands back a
/// few names.
struct DirentBufWriter {
    buf: alloc::vec::Vec<u8>,
    limit: usize,
    written_size: usize,
    /// `struct linux_dirent` records, for the legacy `getdents`.
    legacy: bool,
}

impl DirentBufWriter {
    /// create a buffer writer
    fn new(limit: usize) -> Self {
        DirentBufWriter {
            buf: alloc::vec::Vec::new(),
            limit,
            written_size: 0,
            legacy: false,
        }
    }

    /// Room for `limit` bytes, asked for fallibly: the size is the caller's
    /// (see `try_zeroed_buf`), and no record written later reallocates.
    fn reserve(&mut self) -> LxResult<()> {
        self.buf
            .try_reserve_exact(self.limit)
            .map_err(|_| LxError::ENOMEM)
    }

    /// write data; `offset` is the entry's `d_off`, the directory position
    /// that follows it.
    ///
    /// The name is written as the bytes it stands for: one that is not UTF-8
    /// is carried in the kernel with `user_path`'s escapes, and `d_name` is
    /// the original bytes, as Linux's `filldir64` copies them. The record is
    /// the fields of [`LinuxDirent64`] in order, then the name, its NUL and
    /// zeros up to the 8-byte boundary.
    fn try_write(&mut self, inode: u64, offset: u64, type_: u8, name: &str) -> bool {
        let name = kernel_hal::user_path::path_to_bytes(name);
        if self.legacy {
            return self.try_write_legacy(inode, offset, type_, &name);
        }
        let len = core::mem::size_of::<LinuxDirent64>() + name.len() + 1;
        let len = len.div_ceil(8) * 8; // align up
        if self.limit - self.written_size < len {
            return false;
        }
        let start = self.buf.len();
        self.buf.extend_from_slice(&inode.to_ne_bytes());
        self.buf.extend_from_slice(&offset.to_ne_bytes());
        self.buf.extend_from_slice(&(len as u16).to_ne_bytes());
        self.buf.push(type_);
        self.buf.extend_from_slice(&name);
        self.buf.resize(start + len, 0);
        self.written_size += len;
        true
    }

    /// A `struct linux_dirent` (`filldir`): `d_ino`, `d_off`, `d_reclen`,
    /// the name and its NUL from byte 18, zeros, and `d_type` in the last
    /// byte of the record, which is a multiple of 8 long.
    fn try_write_legacy(&mut self, inode: u64, offset: u64, type_: u8, name: &[u8]) -> bool {
        const NAME_AT: usize = 8 + 8 + 2;
        let len = (NAME_AT + name.len() + 2).div_ceil(8) * 8;
        if self.limit - self.written_size < len {
            return false;
        }
        let start = self.buf.len();
        self.buf.extend_from_slice(&inode.to_ne_bytes());
        self.buf.extend_from_slice(&offset.to_ne_bytes());
        self.buf.extend_from_slice(&(len as u16).to_ne_bytes());
        self.buf.extend_from_slice(name);
        self.buf.resize(start + len, 0);
        self.buf[start + len - 1] = type_;
        self.written_size += len;
        true
    }

    /// to slice
    fn as_slice(&self) -> &[u8] {
        &self.buf[..self.written_size]
    }
}

bitflags! {
    pub struct DirentType: u8 {
        const UNKNOWN  = 0;
        /// FIFO (named pipe)
        const FIFO = 1;
        /// Character device
        const CHR  = 2;
        /// Directory
        const DIR  = 4;
        /// Block device
        const BLK = 6;
        /// Regular file
        const REG = 8;
        /// Symbolic link
        const LNK = 10;
        /// UNIX domain socket
        const SOCK  = 12;
        /// ???
        const WHT = 14;
    }
}

impl From<FileType> for DirentType {
    fn from(type_: FileType) -> Self {
        match type_ {
            FileType::File => Self::REG,
            FileType::Dir => Self::DIR,
            FileType::SymLink => Self::LNK,
            FileType::CharDevice => Self::CHR,
            FileType::BlockDevice => Self::BLK,
            FileType::Socket => Self::SOCK,
            FileType::NamedPipe => Self::FIFO,
        }
    }
}

bitflags! {
    pub struct AtFlags: usize {
        const EMPTY_PATH = 0x1000;
        const SYMLINK_NOFOLLOW = 0x100;
        const EACCESS = 0x200;
        const SYMLINK_FOLLOW = 0x400;
    }
}

/// `AT_NO_AUTOMOUNT`: do not trigger an automount traversing the path.
///
/// There is nothing to automount here, but coreutils' `stat` and `ls` put it
/// on every `statx` they make, so a kernel that refuses it refuses them.
pub(crate) const AT_NO_AUTOMOUNT: usize = 0x800;

/// `AT_STATX_SYNC_TYPE`: the two bits `statx(2)` uses to ask for a forced
/// (`AT_STATX_FORCE_SYNC`, 0x2000) or a skipped (`AT_STATX_DONT_SYNC`,
/// 0x4000) sync. Nothing here syncs to answer a stat, which is what a local
/// filesystem does, so they are accepted and ignored -- but they are accepted.
pub(crate) const AT_STATX_SYNC_TYPE: usize = 0x6000;

/// The `AT_*` bits a syscall accepts, checked against the **raw** flag word.
///
/// Every `AT_*` caller in this tree reached for `AtFlags::from_bits_truncate`,
/// which drops in silence every bit it does not know: the kernel nodding at
/// something userspace said and it did not understand. Two ways that bites.
///
/// The bit that means something to another syscall gets through. `AtFlags`
/// holds `AT_EACCESS` (0x200), which is `faccessat`'s, so
/// `fstatat(fd, path, buf, AT_EACCESS)` was a perfectly good stat here and is
/// `EINVAL` on Linux -- the same collision that already cost `unlinkat` its
/// `AT_REMOVEDIR` (see [`AT_REMOVEDIR`]).
///
/// And the bit `AtFlags` cannot even name is dropped *correctly* by accident,
/// so the allowed set has to be raw bits: `AT_NO_AUTOMOUNT` and the `statx`
/// sync bits are ones Linux accepts and this kernel has nothing to do about,
/// and refusing them would break the callers that send them.
pub(crate) fn at_flags(flags: usize, allowed: usize) -> Result<AtFlags, LxError> {
    if flags & !allowed != 0 {
        return Err(LxError::EINVAL);
    }
    Ok(AtFlags::from_bits_truncate(flags))
}

/// What `fstatat(2)` accepts: `vfs_fstatat` hands its flags to the same
/// `vfs_statx` as `statx(2)`, whose test lets the sync-type bits through.
pub(crate) const FSTATAT_FLAGS: usize = AtFlags::SYMLINK_NOFOLLOW.bits()
    | AT_NO_AUTOMOUNT
    | AtFlags::EMPTY_PATH.bits()
    | AT_STATX_SYNC_TYPE;

/// What `statx(2)` accepts: `fstatat`'s set. Only `do_statx` refuses the
/// two sync-type bits together, which `fstatat` never asks about.
pub(crate) const STATX_FLAGS: usize = FSTATAT_FLAGS;

/// What `linkat(2)` accepts (`do_linkat`, `fs/namei.c`).
pub(crate) const LINKAT_FLAGS: usize = AtFlags::SYMLINK_FOLLOW.bits() | AtFlags::EMPTY_PATH.bits();

/// What `fchownat(2)` accepts (`do_fchownat`, `fs/open.c`).
pub(crate) const FCHOWNAT_FLAGS: usize =
    AtFlags::SYMLINK_NOFOLLOW.bits() | AtFlags::EMPTY_PATH.bits();

/// What `faccessat2(2)` accepts (`do_faccessat`, `fs/open.c`: `if (flags &
/// ~(AT_EACCESS | AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH)) return -EINVAL;`).
/// `AT_EMPTY_PATH` has been legal since Linux 5.8; without it here,
/// `faccessat2(fd, "", mode, AT_EMPTY_PATH)` was `EINVAL` before the inode
/// of `fd` was ever looked at.
pub(crate) const FACCESSAT_FLAGS: usize =
    AtFlags::EACCESS.bits() | AtFlags::SYMLINK_NOFOLLOW.bits() | AtFlags::EMPTY_PATH.bits();

/// What `fchmodat2(2)` accepts (`do_fchmodat`, `fs/open.c`), which is what
/// the FreeBSD `fchmodat` translation hands `sys_fchmodat`; the Linux
/// `fchmodat` number carries no flags at all.
pub(crate) const FCHMODAT_FLAGS: usize =
    AtFlags::SYMLINK_NOFOLLOW.bits() | AtFlags::EMPTY_PATH.bits();

/// What `utimensat(2)` accepts when given a path (`do_utimes_path`,
/// `fs/utimes.c`: `flags & ~(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH)`).
/// `AT_EMPTY_PATH` has been legal since Linux 5.8; the hand-rolled check
/// only admitted `0` or exactly `AT_SYMLINK_NOFOLLOW`, so
/// `utimensat(fd, "", times, AT_EMPTY_PATH)` was `EINVAL`.
pub(crate) const UTIMENSAT_FLAGS: usize =
    AtFlags::SYMLINK_NOFOLLOW.bits() | AtFlags::EMPTY_PATH.bits();

/// Permission bits `mknod(2)` and `open(O_CREAT)` may be asked for:
/// `S_IALLUGO`, all twelve. That is the mask `vfs_mknod` hands
/// `vfs_prepare_mode` and the one `build_open_flags` applies, and unlike
/// `mkdir`'s it leaves the two set-id bits in.
///
/// **Admitting a bit is not keeping it.** `vfs_prepare_mode` runs
/// `mode_strip_sgid` before any mask, which drops `S_ISGID` from a
/// non-directory that asks for `S_IXGRP` as well when its creator does not
/// act as the group the file lands in. That condition belongs with the rest
/// of the ownership rules, and lives in `initialize_created_metadata`; here
/// there is only the mask.
///
/// Type bits in the argument (`S_IFDIR` / `S_IFREG` from a caller that
/// reused `st_mode`) must not land in the inode's mode.
///
/// `mkdir(2)` may be asked for fewer: see [`mkdir_perm`].
pub(crate) fn create_perm(mode: usize) -> u16 {
    (mode & 0o7777) as u16
}

/// The kind of node a `mknodat` mode names.
///
/// `S_IFMT` and the six type codes are `<sys/stat.h>`, and they used to live
/// inside `sys_mknodat`, where **no test could reach them**: the method needs
/// a live process, and a constant declared in a method body has no name
/// outside it. What they decide is which kind of node ends up on the disk for
/// the major and minor the caller named, so a mask one bit short is not a
/// refusal but a character device where a block device was asked for.
///
/// A mode with no type bits at all is a regular file: that is what POSIX says
/// `mknod` does, and what `mknod path 0` from a shell relies on.
///
/// Directories are the one type `mknod` refuses. They go through `mkdir`,
/// which is the only path that links `.` and `..`, so a directory made here
/// would be unreachable from inside itself.
pub(crate) fn mknod_file_type(mode: usize) -> LxResult<FileType> {
    const S_IFMT: usize = 0o170000;
    Ok(match mode & S_IFMT {
        0o010000 => FileType::NamedPipe,   // S_IFIFO
        0o020000 => FileType::CharDevice,  // S_IFCHR
        0o060000 => FileType::BlockDevice, // S_IFBLK
        0o140000 => FileType::Socket,      // S_IFSOCK
        0o100000 | 0 => FileType::File,    // S_IFREG / unspecified
        // `may_mknod`: a directory is `EPERM` (it goes through `mkdir`),
        // any other type `EINVAL`.
        0o040000 => return Err(LxError::EPERM),
        _ => return Err(LxError::EINVAL),
    })
}

/// Permission bits `mkdir(2)` keeps: `S_IRWXUGO|S_ISVTX`, which is
/// `0o1777` -- the nine of `rwx` and the sticky bit, and **not** the two
/// set-id bits.
///
/// `vfs_mkdir` asks for that mask by name
/// (`vfs_prepare_mode(idmap, dir, mode, S_IRWXUGO | S_ISVTX, 0)`), while
/// `vfs_mknod` and `vfs_create` ask for `S_IALLUGO`; this used the second
/// mask for all three. So `mkdir(path, 0o2775)` made a **set-group-ID
/// directory**, where Linux makes an ordinary `0o775` one.
///
/// That is not a cosmetic difference: the set-group-ID bit on a directory is
/// what makes everything created inside it take the directory's group
/// instead of the creator's, for as deep as the tree goes. And
/// `mkdir(path, st.st_mode)` is an ordinary thing for an archiver or an
/// installer to write (`tar`, `cpio`, `rsync -p`, `install -d`), so a mode
/// that came off a stat of a set-group-ID directory used to reproduce that
/// bit on a fresh tree silently. `mkdir -m 2775` goes through `mkdir()` and
/// then `chmod()` for exactly this reason: the set-id bits cannot arrive
/// through `mkdir`.
///
/// Inheriting the bit from the parent is a different rule and stays as it
/// was: `initialize_created_metadata` puts `S_ISGID` on a new directory
/// whose parent has it, which is `inode_init_owner`'s job and not this
/// mask's.
pub(crate) fn mkdir_perm(mode: usize) -> u16 {
    (mode & 0o1777) as u16
}

/// The errno of a directory whose file system has no such operation: `/proc`,
/// `/sys`, `/dev/pts`. `vfs_mkdir`, `vfs_mknod`, `vfs_symlink`, `vfs_link`,
/// `vfs_unlink`, `vfs_rmdir` and `vfs_rename` all answer `EPERM` when the
/// inode has no method for it, not the `ENOSYS` of a missing system call.
pub(crate) fn no_such_dir_op(e: rcore_fs::vfs::FsError) -> LxError {
    match e {
        rcore_fs::vfs::FsError::NotSupported => LxError::EPERM,
        e => e.into(),
    }
}

/// The file `dirfd` is open on, for a syscall given `AT_EMPTY_PATH` and an
/// empty path (`LOOKUP_EMPTY`): `AT_FDCWD` names the working directory.
pub(crate) fn inode_of_dirfd(
    proc: &linux_object::process::LinuxProcess,
    dirfd: FileDesc,
) -> LxResult<Arc<dyn INode>> {
    if dirfd == FileDesc::CWD {
        // The working directory itself, which no name is looked up in.
        proc.lookup_inode_at_by(FileDesc::CWD, ".", true, Walker::Kernel)
    } else {
        Ok(proc.get_file(dirfd)?.inode())
    }
}

/// What the last component of a path names, as `fs/namei.c` classifies it
/// (`LAST_NORM`, `LAST_ROOT`, `LAST_DOT`, `LAST_DOTDOT`).
///
/// `split_path` alone handed every caller `(".", "")` for the empty path
/// and for `/` alike, and no caller looked at the name it got back:
/// `mkdir("")`, `mkdir("/")`, `open("/", O_CREAT)`, `mknod("/")` and
/// `symlink(t, "/")` each created an entry whose name is the empty string in
/// the current directory -- the ramfs takes any name that is not `.` or
/// `..` -- listed by `getdents` as "" and reachable by no path, and
/// `unlink("/")` removed it again. Linux never gets there: an empty path is
/// `ENOENT` before any lookup (`getname`), and a last component that is the
/// root, `.` or `..` is refused by each syscall with its own errno.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LastComponent<'a> {
    /// An ordinary name under its parent.
    Name(&'a str),
    /// The path was `/` (or only slashes).
    Root,
    /// The path ends in `.`.
    Dot,
    /// The path ends in `..`.
    DotDot,
}

/// The parent's path and the last component of `path`, or `ENOENT` for the
/// empty path.
pub(crate) fn last_component(path: &str) -> LxResult<(&str, LastComponent<'_>)> {
    if path.is_empty() {
        return Err(LxError::ENOENT);
    }
    let (dir_path, name) = split_path(path);
    let last = match name {
        "" => LastComponent::Root,
        "." => LastComponent::Dot,
        ".." => LastComponent::DotDot,
        name => LastComponent::Name(name),
    };
    Ok((dir_path, last))
}

/// `nd->last.name[nd->last.len]`: the path ends in a slash, which in Linux
/// is a promise that the last component is a directory. `split_path` trims
/// the slash and every caller forgot it was there: `unlink("f/")` deleted the
/// file `f`, `rename("f/", "g")` moved it, `symlink(t, "l/")` and
/// `mknod("p/")` created `l` and `p`, and `open("new/", O_CREAT)` created
/// `new` -- every one of them an error on Linux, because a name with a slash
/// after it can only ever be a directory.
pub(crate) fn has_trailing_slash(path: &str) -> bool {
    path.ends_with('/')
}

impl<'a> LastComponent<'a> {
    /// `filename_create` for `mkdir`: the root, `.` and `..` exist already,
    /// `EEXIST`; a trailing slash is fine, a directory is what is being made.
    pub(crate) fn to_mkdir(self) -> LxResult<&'a str> {
        match self {
            LastComponent::Name(name) => Ok(name),
            _ => Err(LxError::EEXIST),
        }
    }

    /// `filename_create` for everything else that makes a name (`mknod`,
    /// `symlink`, `link`'s new name): as `mkdir`, and a trailing slash is
    /// `ENOENT` (`if (unlikely(!is_dir && last.name[last.len])) return
    /// -ENOENT`), since what it promises cannot be made by this call.
    pub(crate) fn to_create(self, trailing_slash: bool) -> LxResult<&'a str> {
        let name = self.to_mkdir()?;
        if trailing_slash {
            return Err(LxError::ENOENT);
        }
        Ok(name)
    }

    /// `do_open` with `O_CREAT`: the root, `.` and `..` are directories,
    /// `EISDIR`, whatever else was asked; so is a trailing slash
    /// (`open_last_lookups`: `if (unlikely(nd->last.name[nd->last.len]))
    /// return ERR_PTR(-EISDIR)`), whether or not the name exists.
    pub(crate) fn to_open_create(self, trailing_slash: bool) -> LxResult<&'a str> {
        match self {
            LastComponent::Name(name) if !trailing_slash => Ok(name),
            _ => Err(LxError::EISDIR),
        }
    }

    /// `do_unlinkat`: anything but a plain name is `EISDIR`.
    pub(crate) fn to_unlink(self) -> LxResult<&'a str> {
        match self {
            LastComponent::Name(name) => Ok(name),
            _ => Err(LxError::EISDIR),
        }
    }

    /// `do_rmdir`: the root is `EBUSY`, `.` is `EINVAL`, `..` is
    /// `ENOTEMPTY`.
    pub(crate) fn to_rmdir(self) -> LxResult<&'a str> {
        match self {
            LastComponent::Name(name) => Ok(name),
            LastComponent::Root => Err(LxError::EBUSY),
            LastComponent::Dot => Err(LxError::EINVAL),
            LastComponent::DotDot => Err(LxError::ENOTEMPTY),
        }
    }

    /// `do_renameat2`: either side that is not a plain name is `EBUSY`.
    pub(crate) fn to_rename(self) -> LxResult<&'a str> {
        match self {
            LastComponent::Name(name) => Ok(name),
            _ => Err(LxError::EBUSY),
        }
    }
}

/// `unlinkat(2)`'s `AT_REMOVEDIR`, which turns it into `rmdir`.
///
/// It is not in `AtFlags` and must not be: Linux gives it the same value as
/// `AT_EACCESS` (0x200), because the two belong to different syscalls. Folded
/// into one bitflags type they become the same flag, and `unlinkat` reads a
/// request to remove a directory as `faccessat`'s "use the effective uid".
pub(crate) const AT_REMOVEDIR: usize = 0x200;

/// Which of the two syscalls hiding behind `unlinkat(2)` the caller asked for.
///
/// ```c
/// if ((flag & ~AT_REMOVEDIR) != 0) return -EINVAL;
/// if (flag & AT_REMOVEDIR) return do_rmdir(dfd, ...);
/// return do_unlinkat(dfd, ...);
/// ```
///
/// This flag used to be parsed into `AtFlags` and then ignored, so every
/// `unlinkat(fd, path, AT_REMOVEDIR)` hit the `unlink` half and answered
/// EISDIR. `rmdir(2)` is only wired up on x86_64, so on aarch64 and riscv64 —
/// where libc has nothing else to call — no directory could be removed at all.
fn unlinkat_removes_a_directory(flags: usize) -> linux_object::error::LxResult<bool> {
    if flags & !AT_REMOVEDIR != 0 {
        return Err(LxError::EINVAL);
    }
    Ok(flags & AT_REMOVEDIR != 0)
}

/// The two halves of `unlinkat(2)` disagree about directories on purpose:
/// `unlink` refuses one, `rmdir` demands one.
///
/// Split from the syscall because the lookup around it needs a live process
/// and this does not, and because getting it backwards is silent: it deletes
/// the wrong kind of thing, or refuses the right one.
fn unlinkat_type_check(
    remove_dir: bool,
    is_dir: bool,
    trailing_slash: bool,
) -> linux_object::error::LxResult<()> {
    match (remove_dir, is_dir) {
        // `rmdir` on something that is not a directory.
        (true, false) => Err(LxError::ENOTDIR),
        // `unlink` on a directory.
        (false, true) => Err(LxError::EISDIR),
        // `unlink("f/")`: `do_unlinkat`'s `slashes:` label, `ENOTDIR` for
        // anything that is not a directory. It used to delete `f`.
        (false, false) if trailing_slash => Err(LxError::ENOTDIR),
        _ => Ok(()),
    }
}

/// `do_renameat2`: a trailing slash on either name is a promise that the
/// source is a directory, `ENOTDIR` when it is not (`if (!d_is_dir(old_dentry))
/// { error = -ENOTDIR; if (old_last.name[old_last.len]) goto exit5; if
/// (new_last.name[new_last.len]) goto exit5; }`).
fn rename_slash_check(
    old_is_dir: bool,
    old_trailing_slash: bool,
    new_trailing_slash: bool,
) -> linux_object::error::LxResult<()> {
    if !old_is_dir && (old_trailing_slash || new_trailing_slash) {
        return Err(LxError::ENOTDIR);
    }
    Ok(())
}

/// renameat2(2) `RENAME_NOREPLACE`: don't overwrite an existing target.
const RENAME_NOREPLACE: usize = 1 << 0;
/// `NAME_MAX`: the longest name one directory entry holds.
const NAME_MAX: usize = 255;

/// renameat2(2) `RENAME_EXCHANGE`: atomically swap source and target.
const RENAME_EXCHANGE: usize = 1 << 1;
/// renameat2(2) `RENAME_WHITEOUT`: leave a whiteout behind (overlayfs).
const RENAME_WHITEOUT: usize = 1 << 2;

/// Whether `dir` is `ancestor` itself or lies anywhere below it: the walk up
/// `..` from `dir` meets an inode with `ancestor`'s (dev, inode) before it
/// reaches a directory that is its own parent (the root of that filesystem).
///
/// `rename("a", "a/b/c")` used to reach the filesystem as an ordinary move.
/// One that links the entry before unlinking it (ramfs) would then leave `a`
/// reachable only from inside itself: a cycle no path from `/` enters, every
/// file under it lost, and every inode in it kept alive by its own
/// reference. Linux refuses this in `do_renameat2` with `EINVAL`, before the
/// filesystem is asked.
///
/// A mount point's `..` stays inside the mounted filesystem, so a directory
/// below a mount is not seen as below the mount point's parent; a rename
/// across filesystems fails with `EXDEV` anyway.
pub(crate) fn is_same_or_below(dir: &Arc<dyn INode>, ancestor: &Metadata) -> LxResult<bool> {
    let mut here = dir.clone();
    // Bounded, so a filesystem whose `..` never reaches a fixed point (a
    // broken parent pointer) cannot spin this walk forever.
    for _ in 0..4096 {
        let meta = here.metadata()?;
        if meta.dev == ancestor.dev && meta.inode == ancestor.inode {
            return Ok(true);
        }
        let up = here.find("..")?;
        let up_meta = up.metadata()?;
        if up_meta.dev == meta.dev && up_meta.inode == meta.inode {
            return Ok(false);
        }
        here = up;
    }
    Err(LxError::ELOOP)
}

#[cfg(test)]
mod rename_trap_tests {
    use super::*;
    use rcore_fs::vfs::FileSystem;
    use rcore_fs_ramfs::RamFS;

    fn a_tree() -> (
        Arc<dyn INode>,
        Arc<dyn INode>,
        Arc<dyn INode>,
        Arc<dyn INode>,
    ) {
        let root = RamFS::new().root_inode();
        let a = root.create("a", FileType::Dir, 0o755).unwrap();
        let b = a.create("b", FileType::Dir, 0o755).unwrap();
        let other = root.create("other", FileType::Dir, 0o755).unwrap();
        (root, a, b, other)
    }

    #[test]
    fn a_directory_is_below_itself_and_below_its_ancestors() {
        let (root, a, b, _) = a_tree();
        let a_meta = a.metadata().unwrap();
        // `mv a a/x`: the target's parent IS the source.
        assert_eq!(is_same_or_below(&a, &a_meta), Ok(true));
        // `mv a a/b/x`: the target's parent is two levels inside the source.
        assert_eq!(is_same_or_below(&b, &a_meta), Ok(true));
        // Everything is below the root.
        assert_eq!(is_same_or_below(&b, &root.metadata().unwrap()), Ok(true));
    }

    #[test]
    fn a_sibling_and_a_parent_are_not_below() {
        let (root, a, b, other) = a_tree();
        let a_meta = a.metadata().unwrap();
        // `mv a other/x`: a sibling subtree.
        assert_eq!(is_same_or_below(&other, &a_meta), Ok(false));
        // `mv a /x`: the root is above `a`, not below it.
        assert_eq!(is_same_or_below(&root, &a_meta), Ok(false));
        // `mv a/b /x` seen from `b`: the root is not below `b` either.
        assert_eq!(is_same_or_below(&root, &b.metadata().unwrap()), Ok(false));
    }

    #[test]
    fn the_walk_stops_at_the_root_whose_parent_is_itself() {
        // Reaching the root without meeting the ancestor answers `false`
        // rather than walking `..` of the root forever.
        //
        // The root and `a` are held for the length of the test: a ramfs child
        // points at its parent with a `Weak`, and the only strong reference to
        // `a` is the root's `children` map, so dropping these two handles
        // leaves `b` with a `..` that no longer resolves and the walk answers
        // `ENOENT` before it ever reaches the root.
        let (_root, _a, b, other) = a_tree();
        assert_eq!(is_same_or_below(&b, &other.metadata().unwrap()), Ok(false));
    }

    /// A parent pointer that goes nowhere: `..` is always one more rung and
    /// never the rung itself.
    ///
    /// This is the filesystem the walk's bound exists for, and it is built
    /// without depth on purpose: a real 4096-deep tree of ramfs directories
    /// overflows the stack when it is dropped.
    struct Ladder {
        rung: usize,
        meta: Metadata,
    }

    impl INode for Ladder {
        fn read_at(&self, _: usize, _: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
            Err(rcore_fs::vfs::FsError::NotSupported)
        }
        fn write_at(&self, _: usize, _: &[u8]) -> rcore_fs::vfs::Result<usize> {
            Err(rcore_fs::vfs::FsError::NotSupported)
        }
        fn poll(&self) -> rcore_fs::vfs::Result<rcore_fs::vfs::PollStatus> {
            Err(rcore_fs::vfs::FsError::NotSupported)
        }
        fn metadata(&self) -> rcore_fs::vfs::Result<Metadata> {
            let mut meta = self.meta.clone();
            meta.inode = self.rung;
            Ok(meta)
        }
        fn find(&self, _name: &str) -> rcore_fs::vfs::Result<Arc<dyn INode>> {
            Ok(Arc::new(Ladder {
                rung: self.rung + 1,
                meta: self.meta.clone(),
            }))
        }
        fn as_any_ref(&self) -> &dyn core::any::Any {
            self
        }
    }

    /// The walk is bounded, and reaching the bound answers `ELOOP` and not
    /// `false`.
    ///
    /// `false` is the answer that lets the rename through, so a bound that
    /// gave up quietly would allow exactly the cycle this check exists to
    /// refuse -- and only on the filesystem that is already broken, which is
    /// the one nobody tries by hand.
    #[test]
    fn a_walk_that_never_reaches_a_fixed_point_is_eloop_and_not_a_no() {
        let (root, a, _, _) = a_tree();
        let ladder: Arc<dyn INode> = Arc::new(Ladder {
            rung: 1,
            meta: root.metadata().unwrap(),
        });
        // Rung 0 is nowhere on the ladder, which starts at 1 and climbs.
        let mut nowhere = root.metadata().unwrap();
        nowhere.inode = 0;
        assert_eq!(
            is_same_or_below(&ladder, &nowhere),
            Err(LxError::ELOOP),
            "the bound has to be an error, not a no"
        );
        // The same ladder still answers when the ancestor is on it, which is
        // also what proves the walk climbs rather than standing still.
        let mut rung_three = root.metadata().unwrap();
        rung_three.inode = 3;
        assert_eq!(is_same_or_below(&ladder, &rung_three), Ok(true));
        // A real tree, for contrast, reaches its own root and says no.
        assert_eq!(is_same_or_below(&root, &a.metadata().unwrap()), Ok(false));
    }

    /// A filesystem's own root: `..` is itself, which is where the walk of
    /// any mounted filesystem stops.
    struct Mounted {
        meta: Metadata,
    }

    impl INode for Mounted {
        fn read_at(&self, _: usize, _: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
            Err(rcore_fs::vfs::FsError::NotSupported)
        }
        fn write_at(&self, _: usize, _: &[u8]) -> rcore_fs::vfs::Result<usize> {
            Err(rcore_fs::vfs::FsError::NotSupported)
        }
        fn poll(&self) -> rcore_fs::vfs::Result<rcore_fs::vfs::PollStatus> {
            Err(rcore_fs::vfs::FsError::NotSupported)
        }
        fn metadata(&self) -> rcore_fs::vfs::Result<Metadata> {
            Ok(self.meta.clone())
        }
        fn find(&self, _name: &str) -> rcore_fs::vfs::Result<Arc<dyn INode>> {
            Ok(Arc::new(Mounted {
                meta: self.meta.clone(),
            }))
        }
        fn as_any_ref(&self) -> &dyn core::any::Any {
            self
        }
    }

    /// A directory is a device and an inode number, not an inode number.
    ///
    /// Inode numbers repeat across filesystems -- every root is numbered
    /// from the same low end -- so the number alone makes two unrelated
    /// directories look like one, and `true` here is the answer that refuses
    /// the rename with `EINVAL`. The walk compares both halves; the tests
    /// above never notice, because every inode of every ramfs reports
    /// `dev: 0` and this one needs two devices.
    #[test]
    fn an_equal_inode_number_on_another_device_is_not_the_same_directory() {
        let (root, _, _, _) = a_tree();
        let mut here = root.metadata().unwrap();
        here.dev = 7;
        here.inode = 42;
        let dir: Arc<dyn INode> = Arc::new(Mounted { meta: here.clone() });
        // The same directory, both halves agreeing.
        assert_eq!(is_same_or_below(&dir, &here), Ok(true));
        // The same number, another filesystem: a different directory, and
        // the walk reaches the root whose `..` is itself and says no.
        let mut elsewhere = here.clone();
        elsewhere.dev = 9;
        assert_eq!(is_same_or_below(&dir, &elsewhere), Ok(false));
        // And the other way round, in case only one side is read.
        let other: Arc<dyn INode> = Arc::new(Mounted { meta: elsewhere });
        assert_eq!(is_same_or_below(&other, &here), Ok(false));
    }
}

/// Validate a renameat2 `flags` argument (renameat2(2)). Pure, so the flag
/// matrix is unit-testable: unknown bits and the documented mutually-exclusive
/// combinations are `EINVAL`; `EXCHANGE`/`WHITEOUT` also answer `EINVAL`
/// because no filesystem here implements them — the reply Linux gives on such
/// filesystems, which callers already handle with a fallback.
fn check_rename_flags(flags: usize) -> SysResult {
    if flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE | RENAME_WHITEOUT) != 0 {
        return Err(LxError::EINVAL);
    }
    if flags & RENAME_EXCHANGE != 0 && flags & (RENAME_NOREPLACE | RENAME_WHITEOUT) != 0 {
        return Err(LxError::EINVAL);
    }
    Ok(0)
}

#[cfg(test)]
mod rename_flag_tests {
    use super::*;

    #[test]
    fn every_flag_alone_and_whiteout_with_noreplace_are_accepted() {
        for flags in [
            0,
            RENAME_NOREPLACE,
            RENAME_EXCHANGE,
            RENAME_WHITEOUT,
            RENAME_WHITEOUT | RENAME_NOREPLACE,
        ] {
            assert_eq!(check_rename_flags(flags), Ok(0), "{flags:#x}");
        }
    }

    #[test]
    fn invalid_combinations_are_einval() {
        for flags in [
            RENAME_EXCHANGE | RENAME_NOREPLACE,
            RENAME_EXCHANGE | RENAME_WHITEOUT,
            1 << 3,
            usize::MAX,
        ] {
            assert_eq!(
                check_rename_flags(flags),
                Err(LxError::EINVAL),
                "{flags:#x}"
            );
        }
    }

    /// The numbers are `renameat2(2)`'s own, and userspace passes them by
    /// number.
    ///
    /// Everything above is written in terms of the constants, so it holds
    /// for any three distinct bits at all: `RENAME_WHITEOUT` moved onto
    /// `RENAME_EXCHANGE`'s bit left the module green, because every answer
    /// here is `EINVAL` either way. The numbers are the ABI, and the day one
    /// of these is implemented the right one has to be.
    #[test]
    fn the_rename_flags_are_the_numbers_the_uapi_gives() {
        // `include/uapi/linux/fs.h`.
        assert_eq!(RENAME_NOREPLACE, 1);
        assert_eq!(RENAME_EXCHANGE, 2);
        assert_eq!(RENAME_WHITEOUT, 4);
        // Which is also what makes `1 << 3` above an unknown bit.
        assert_eq!(RENAME_NOREPLACE | RENAME_EXCHANGE | RENAME_WHITEOUT, 0b111);
    }
}

/// `unlinkat(2)` is two syscalls behind one number, and the flag that chooses
/// between them was parsed into `AtFlags` and then never read.
///
/// Every `unlinkat(fd, path, AT_REMOVEDIR)` therefore took the `unlink` half
/// and answered EISDIR. On x86_64 that stayed hidden because libc has
/// `rmdir(2)` to call instead; on aarch64 and riscv64 there is no such syscall,
/// so no directory could be removed at all — not by `rm -r`, not by a package
/// manager cleaning up, not by anything.
///
/// What these tests do **not** cover: the flag word `sys_rmdir` hands to
/// `sys_unlinkat`. Changing it to 0 leaves every test here green, because
/// calling either syscall needs a live process and a filesystem and neither
/// can be built from the host. The contract below is pinned; the one call site
/// that depends on it is not, so read it before changing it.
#[cfg(test)]
mod unlinkat_flag_tests {
    use super::*;

    #[test]
    fn no_flags_is_the_unlink_half() {
        assert_eq!(unlinkat_removes_a_directory(0), Ok(false));
    }

    #[test]
    fn at_removedir_is_the_rmdir_half() {
        assert_eq!(unlinkat_removes_a_directory(AT_REMOVEDIR), Ok(true));
    }

    #[test]
    fn at_removedir_is_the_number_linux_uses() {
        // `include/uapi/linux/fcntl.h`: `#define AT_REMOVEDIR 0x200`. Getting
        // this wrong does not fail loudly — it silently picks the other half.
        assert_eq!(AT_REMOVEDIR, 0x200);
    }

    #[test]
    fn it_is_deliberately_not_in_at_flags() {
        // Linux gives AT_REMOVEDIR and AT_EACCESS the same value, because they
        // belong to different syscalls. `AtFlags` holds AT_EACCESS, so folding
        // AT_REMOVEDIR in would make the two indistinguishable and put this
        // bug straight back.
        assert_eq!(AT_REMOVEDIR, AtFlags::EACCESS.bits());
        assert!(AtFlags::from_bits(AT_REMOVEDIR).is_some());
    }

    #[test]
    fn rmdir_takes_directories_and_unlink_takes_everything_else() {
        assert_eq!(unlinkat_type_check(true, true, false), Ok(()));
        assert_eq!(unlinkat_type_check(false, false, false), Ok(()));
    }

    #[test]
    fn each_half_refuses_the_other_halfs_target_with_its_own_errno() {
        // `rmdir("file")` is ENOTDIR and `unlink("dir")` is EISDIR, and
        // userspace tells the two apart: `rm` retries as a directory on
        // EISDIR and gives up on ENOTDIR.
        assert_eq!(
            unlinkat_type_check(true, false, false),
            Err(LxError::ENOTDIR)
        );
        assert_eq!(
            unlinkat_type_check(false, true, false),
            Err(LxError::EISDIR)
        );
    }

    /// `unlink("f/")`: the slash promises a directory, and `f` is not one,
    /// so `ENOTDIR` -- it used to delete `f`. `rmdir("d/")` is the normal
    /// spelling and `unlink("d/")` is still `EISDIR`.
    #[test]
    fn a_trailing_slash_on_unlink_is_enotdir_for_anything_but_a_directory() {
        assert_eq!(
            unlinkat_type_check(false, false, true),
            Err(LxError::ENOTDIR)
        );
        assert_eq!(unlinkat_type_check(false, true, true), Err(LxError::EISDIR));
        assert_eq!(unlinkat_type_check(true, true, true), Ok(()));
        assert_eq!(
            unlinkat_type_check(true, false, true),
            Err(LxError::ENOTDIR)
        );
    }

    #[test]
    fn the_two_syscalls_line_up_end_to_end() {
        // `rmdir(2)` only exists on x86_64, so `rmdir(path)` and
        // `unlinkat(AT_FDCWD, path, AT_REMOVEDIR)` must be one implementation.
        // This walks the flag word the way `sys_rmdir` hands it over.
        let remove_dir = unlinkat_removes_a_directory(AT_REMOVEDIR).unwrap();
        assert!(remove_dir);
        assert_eq!(unlinkat_type_check(remove_dir, true, false), Ok(()));
        assert_eq!(
            unlinkat_type_check(remove_dir, false, false),
            Err(LxError::ENOTDIR)
        );
        // And plain `unlink(path)`, which hands over 0.
        let remove_dir = unlinkat_removes_a_directory(0).unwrap();
        assert!(!remove_dir);
        assert_eq!(unlinkat_type_check(remove_dir, false, false), Ok(()));
        assert_eq!(
            unlinkat_type_check(remove_dir, true, false),
            Err(LxError::EISDIR)
        );
    }

    #[test]
    fn any_other_flag_is_einval() {
        // `if ((flag & ~AT_REMOVEDIR) != 0) return -EINVAL;`. Parsed as
        // `AtFlags` these were dropped in silence, so `unlinkat` accepted
        // flags it does not implement and reported success.
        for bad in [
            AtFlags::SYMLINK_NOFOLLOW.bits(),
            AtFlags::EMPTY_PATH.bits(),
            AtFlags::SYMLINK_FOLLOW.bits(),
            AT_REMOVEDIR | AtFlags::EMPTY_PATH.bits(),
            usize::MAX,
        ] {
            assert_eq!(
                unlinkat_removes_a_directory(bad),
                Err(LxError::EINVAL),
                "flag {:#x}",
                bad
            );
        }
    }
}

/// Which `AT_*` bits each syscall will take.
///
/// `AtFlags::from_bits_truncate` drops what it does not know, so every one of
/// these syscalls used to accept any flag word at all and act on whichever
/// bits it happened to recognise. Two shapes of that, and the tests below
/// pin both: a bit that means something to a *different* syscall got through,
/// and a bit Linux accepts is one `AtFlags` cannot even name, so the check
/// cannot be `from_bits` either.
#[cfg(test)]
mod at_flags_tests {
    use super::*;

    /// `fs/stat.c`, `fs/namei.c`, `include/uapi/linux/fcntl.h`.
    #[test]
    fn the_allowed_sets_are_the_numbers_linux_uses() {
        assert_eq!(AtFlags::SYMLINK_NOFOLLOW.bits(), 0x100);
        assert_eq!(AtFlags::EACCESS.bits(), 0x200);
        assert_eq!(AtFlags::SYMLINK_FOLLOW.bits(), 0x400);
        assert_eq!(AT_NO_AUTOMOUNT, 0x800);
        assert_eq!(AtFlags::EMPTY_PATH.bits(), 0x1000);
        assert_eq!(AT_STATX_SYNC_TYPE, 0x6000);
        assert_eq!(FSTATAT_FLAGS, 0x100 | 0x800 | 0x1000 | 0x6000);
        assert_eq!(STATX_FLAGS, 0x100 | 0x800 | 0x1000 | 0x6000);
        assert_eq!(LINKAT_FLAGS, 0x400 | 0x1000);
    }

    /// `AT_EACCESS` is `faccessat`'s and `AT_REMOVEDIR` is `unlinkat`'s, and
    /// Linux gives them the same bit because they belong to different
    /// syscalls. `fstatat` has no business with either, and used to take both.
    #[test]
    fn fstatat_refuses_the_bit_that_belongs_to_another_syscall() {
        assert_eq!(AtFlags::EACCESS.bits(), AT_REMOVEDIR);
        assert_eq!(
            at_flags(AtFlags::EACCESS.bits(), FSTATAT_FLAGS).err(),
            Some(LxError::EINVAL)
        );
        assert_eq!(
            at_flags(AtFlags::SYMLINK_FOLLOW.bits(), FSTATAT_FLAGS).err(),
            Some(LxError::EINVAL),
            "AT_SYMLINK_FOLLOW is linkat's"
        );
    }

    /// The other shape, and the reason the check is on raw bits: coreutils'
    /// `stat` and `ls` send `AT_NO_AUTOMOUNT` on every call, and `AtFlags`
    /// has no name for it. A check written as `from_bits(...).ok_or(EINVAL)`
    /// would have refused `ls`.
    #[test]
    fn fstatat_accepts_at_no_automount_which_at_flags_cannot_name() {
        assert!(AtFlags::from_bits(AT_NO_AUTOMOUNT).is_none());
        assert_eq!(
            at_flags(AT_NO_AUTOMOUNT, FSTATAT_FLAGS),
            Ok(AtFlags::empty())
        );
    }

    /// `vfs_statx` lets the sync bits through for both calls; `statx`'s
    /// refusal of the two together is `do_statx`'s, tested by the syscall.
    #[test]
    fn statx_and_fstatat_both_take_the_sync_bits() {
        for bit in [0x2000, 0x4000, AT_STATX_SYNC_TYPE] {
            assert_eq!(at_flags(bit, STATX_FLAGS), Ok(AtFlags::empty()), "{bit:#x}");
            assert_eq!(
                at_flags(bit, FSTATAT_FLAGS),
                Ok(AtFlags::empty()),
                "{bit:#x}"
            );
        }
    }

    #[test]
    fn linkat_takes_symlink_follow_and_refuses_symlink_nofollow() {
        assert_eq!(
            at_flags(AtFlags::SYMLINK_FOLLOW.bits(), LINKAT_FLAGS),
            Ok(AtFlags::SYMLINK_FOLLOW)
        );
        assert_eq!(
            at_flags(AtFlags::SYMLINK_NOFOLLOW.bits(), LINKAT_FLAGS).err(),
            Some(LxError::EINVAL)
        );
    }

    #[test]
    fn a_bit_no_syscall_knows_is_einval_everywhere() {
        for allowed in [
            FSTATAT_FLAGS,
            STATX_FLAGS,
            LINKAT_FLAGS,
            FCHOWNAT_FLAGS,
            FACCESSAT_FLAGS,
            FCHMODAT_FLAGS,
            UTIMENSAT_FLAGS,
        ] {
            assert_eq!(at_flags(0, allowed), Ok(AtFlags::empty()));
            for bit in 0..usize::BITS as usize {
                let flag = 1usize << bit;
                if allowed & flag != 0 {
                    continue;
                }
                assert_eq!(
                    at_flags(flag, allowed).err(),
                    Some(LxError::EINVAL),
                    "{flag:#x} slipped past {allowed:#x}"
                );
            }
        }
    }

    /// What survives the check still has to arrive parsed, or the syscall
    /// stops following symlinks and stops honouring AT_EMPTY_PATH.
    #[test]
    fn the_bits_that_are_allowed_still_reach_the_caller() {
        let flags = AtFlags::SYMLINK_NOFOLLOW.bits() | AtFlags::EMPTY_PATH.bits();
        let parsed = at_flags(flags | AT_NO_AUTOMOUNT, FSTATAT_FLAGS).unwrap();
        assert!(parsed.contains(AtFlags::SYMLINK_NOFOLLOW));
        assert!(parsed.contains(AtFlags::EMPTY_PATH));
        assert!(!parsed.contains(AtFlags::SYMLINK_FOLLOW));
    }

    /// `faccessat2` has accepted `AT_EMPTY_PATH` since Linux 5.8; the mask
    /// used to omit it, so the flag never reached `sys_faccessat`.
    #[test]
    fn faccessat_accepts_at_empty_path() {
        let flags =
            AtFlags::EACCESS.bits() | AtFlags::SYMLINK_NOFOLLOW.bits() | AtFlags::EMPTY_PATH.bits();
        let parsed = at_flags(flags, FACCESSAT_FLAGS).unwrap();
        assert!(parsed.contains(AtFlags::EACCESS));
        assert!(parsed.contains(AtFlags::SYMLINK_NOFOLLOW));
        assert!(parsed.contains(AtFlags::EMPTY_PATH));
        assert_eq!(
            at_flags(AtFlags::SYMLINK_FOLLOW.bits(), FACCESSAT_FLAGS).err(),
            Some(LxError::EINVAL)
        );
    }

    /// `utimensat` has accepted `AT_EMPTY_PATH` since Linux 5.8; the
    /// hand-rolled check only admitted `0` or exactly `NOFOLLOW`.
    #[test]
    fn utimensat_accepts_at_empty_path() {
        let flags = AtFlags::SYMLINK_NOFOLLOW.bits() | AtFlags::EMPTY_PATH.bits();
        let parsed = at_flags(flags, UTIMENSAT_FLAGS).unwrap();
        assert!(parsed.contains(AtFlags::SYMLINK_NOFOLLOW));
        assert!(parsed.contains(AtFlags::EMPTY_PATH));
        assert_eq!(
            at_flags(AtFlags::EACCESS.bits(), UTIMENSAT_FLAGS).err(),
            Some(LxError::EINVAL)
        );
    }

    /// The sweep above is one-sided: it checks that every bit *outside* a
    /// mask is refused, and for `fchownat` and `fchmodat` nothing checked
    /// that the bits inside one are taken. A mask that quietly lost a bit of
    /// its own left every test here green while the syscall refused a flag
    /// Linux accepts -- which is how `faccessat` and `utimensat` came to
    /// answer `EINVAL` to `AT_EMPTY_PATH` in the first place.
    #[test]
    fn every_mask_accepts_each_bit_it_names() {
        for (name, allowed) in [
            ("fstatat", FSTATAT_FLAGS),
            ("statx", STATX_FLAGS),
            ("linkat", LINKAT_FLAGS),
            ("fchownat", FCHOWNAT_FLAGS),
            ("faccessat", FACCESSAT_FLAGS),
            ("fchmodat", FCHMODAT_FLAGS),
            ("utimensat", UTIMENSAT_FLAGS),
        ] {
            assert_ne!(allowed, 0, "{name} allows nothing at all");
            for bit in 0..usize::BITS as usize {
                let flag = 1usize << bit;
                if allowed & flag == 0 {
                    continue;
                }
                assert_eq!(
                    at_flags(flag, allowed).err(),
                    None,
                    "{name} refused {flag:#x}, which it allows"
                );
            }
            // And the whole set at once, which is what a caller that sends
            // everything it is allowed to send looks like.
            assert!(
                at_flags(allowed, allowed).is_ok(),
                "{} refused its own set {:#x}",
                name,
                allowed
            );
        }
    }

    /// The four masks the test above leaves unpinned, by number: each is what
    /// its own kernel function compares against, so a bit added to or taken
    /// out of one is a change in what that syscall accepts and not an
    /// internal detail.
    #[test]
    fn the_remaining_masks_are_the_numbers_linux_uses() {
        // `do_fchownat` (`fs/open.c`): `AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH`.
        assert_eq!(FCHOWNAT_FLAGS, 0x100 | 0x1000);
        // `do_faccessat` (`fs/open.c`), which also takes `AT_EACCESS`.
        assert_eq!(FACCESSAT_FLAGS, 0x100 | 0x200 | 0x1000);
        // `do_fchmodat` (`fs/open.c`), `fchmodat2(2)`'s set.
        assert_eq!(FCHMODAT_FLAGS, 0x100 | 0x1000);
        // `do_utimes_path` (`fs/utimes.c`).
        assert_eq!(UTIMENSAT_FLAGS, 0x100 | 0x1000);
    }

    /// `fchownat` and `fchmodat` take `AT_SYMLINK_NOFOLLOW`, which is the
    /// whole of `lchown(2)` and of `fchmodat(.., AT_SYMLINK_NOFOLLOW)`, and
    /// they must still refuse `linkat`'s opposite bit.
    #[test]
    fn fchownat_and_fchmodat_take_symlink_nofollow_and_not_its_opposite() {
        for (name, allowed) in [("fchownat", FCHOWNAT_FLAGS), ("fchmodat", FCHMODAT_FLAGS)] {
            let parsed = at_flags(AtFlags::SYMLINK_NOFOLLOW.bits(), allowed)
                .unwrap_or_else(|err| panic!("{} answered {:?}", name, err));
            assert!(parsed.contains(AtFlags::SYMLINK_NOFOLLOW), "{}", name);
            let parsed = at_flags(AtFlags::EMPTY_PATH.bits(), allowed).unwrap();
            assert!(parsed.contains(AtFlags::EMPTY_PATH), "{}", name);
            assert_eq!(
                at_flags(AtFlags::SYMLINK_FOLLOW.bits(), allowed).err(),
                Some(LxError::EINVAL),
                "{name} took linkat's bit"
            );
        }
    }
}

#[cfg(test)]
mod mkdir_perm_tests {
    use super::{create_perm, mkdir_perm};

    /// `mknod(2)` and `open(O_CREAT)` keep all twelve permission bits
    /// (`S_IALLUGO`). A caller that passes `0o100644` / `0o40755` (with type
    /// bits) must not leave them in the mode.
    #[test]
    fn type_bits_are_stripped_before_umask() {
        assert_eq!(create_perm(0o755), 0o755);
        assert_eq!(create_perm(0o40755), 0o755);
        assert_eq!(create_perm(0o100644), 0o644);
        assert_eq!(create_perm(0o1777), 0o1777);
        assert_eq!(create_perm(0o41777), 0o1777);
        assert_eq!(create_perm(usize::MAX), 0o7777);
    }

    /// `mknod` and `open(O_CREAT)` are the two whose mask admits a set-id
    /// bit, which is all this function decides. Whether the bit survives is
    /// a separate question with its own condition and its own tests:
    /// `mode_strip_sgid` takes `S_ISGID` off a group-executable file whose
    /// creator is not in its group, in `initialize_created_metadata`.
    #[test]
    fn the_mask_admits_the_set_id_bits_of_a_file_that_is_created_with_them() {
        assert_eq!(create_perm(0o4755), 0o4755);
        assert_eq!(create_perm(0o2755), 0o2755);
        assert_eq!(create_perm(0o6755), 0o6755);
        assert_eq!(create_perm(0o100_4755), 0o4755);
    }

    /// `mkdir` is the one that may not: `vfs_mkdir` masks with
    /// `S_IRWXUGO|S_ISVTX`, so the two set-id bits never arrive through it.
    /// They used to, and a set-group-ID directory changes the group of
    /// everything created under it.
    #[test]
    fn mkdir_drops_the_set_id_bits_and_keeps_the_sticky_one() {
        assert_eq!(mkdir_perm(0o2775), 0o775, "set-group-ID");
        assert_eq!(mkdir_perm(0o4755), 0o755, "set-user-ID");
        assert_eq!(mkdir_perm(0o6755), 0o755, "both");
        // The sticky bit is in the mask Linux names, and `/tmp` is made with
        // it: `mkdir -m 1777`.
        assert_eq!(mkdir_perm(0o1777), 0o1777);
        assert_eq!(
            mkdir_perm(0o3777),
            0o1777,
            "sticky survives, set-gid does not"
        );
        assert_eq!(mkdir_perm(usize::MAX), 0o1777);
    }

    /// The type bits go the same way for both, since `mkdir(path, st.st_mode)`
    /// off a stat is where the set-id bits came from in the first place.
    #[test]
    fn mkdir_strips_the_type_bits_too() {
        assert_eq!(mkdir_perm(0o755), 0o755);
        assert_eq!(mkdir_perm(0o40755), 0o755);
        // `st_mode` of a set-group-ID directory, straight from a stat.
        assert_eq!(mkdir_perm(0o42775), 0o775);
    }

    /// The two masks differ in exactly the two set-id bits and nowhere else:
    /// a `mkdir` that lost the sticky bit or a `mknod` that gained a strip
    /// would both be a regression, and they are each other's reference.
    #[test]
    fn the_two_masks_differ_only_in_the_set_id_bits() {
        for mode in 0..0o10000usize {
            let both = create_perm(mode) & 0o1777;
            assert_eq!(mkdir_perm(mode), both, "{mode:#o}");
        }
        assert_eq!(create_perm(0o7777) & !mkdir_perm(0o7777), 0o6000);
    }
}

/// The last component of a path, the one every creating and removing
/// syscall acts on by name.
#[cfg(test)]
mod last_component_tests {
    use super::*;
    use rcore_fs::vfs::FileSystem;
    use rcore_fs_ramfs::RamFS;

    fn last(path: &str) -> LastComponent<'_> {
        last_component(path).unwrap().1
    }

    #[test]
    fn the_empty_path_is_enoent_before_anything_is_split() {
        assert_eq!(last_component("").err(), Some(LxError::ENOENT));
    }

    #[test]
    fn the_root_and_the_dots_are_told_apart_from_a_name() {
        for root in ["/", "//", "///"] {
            assert_eq!(last(root), LastComponent::Root, "{root:?}");
        }
        for dot in [".", "./", "a/.", "/a/./"] {
            assert_eq!(last(dot), LastComponent::Dot, "{dot:?}");
        }
        for dotdot in ["..", "../", "a/..", "/.."] {
            assert_eq!(last(dotdot), LastComponent::DotDot, "{dotdot:?}");
        }
        // A name that merely starts with a dot is a name.
        assert_eq!(last(".hidden"), LastComponent::Name(".hidden"));
        assert_eq!(last("a/..."), LastComponent::Name("..."));
    }

    #[test]
    fn a_name_keeps_its_parent() {
        assert_eq!(last_component("a"), Ok((".", LastComponent::Name("a"))));
        assert_eq!(last_component("a/"), Ok((".", LastComponent::Name("a"))));
        assert_eq!(last_component("/a"), Ok(("/", LastComponent::Name("a"))));
        assert_eq!(
            last_component("/x/y/a"),
            Ok(("/x/y", LastComponent::Name("a")))
        );
    }

    #[test]
    fn each_syscall_refuses_what_is_not_a_name_with_its_own_errno() {
        for special in [
            LastComponent::Root,
            LastComponent::Dot,
            LastComponent::DotDot,
        ] {
            // `filename_create`: `EEXIST`, they are all there already.
            assert_eq!(special.to_mkdir(), Err(LxError::EEXIST), "{special:?}");
            assert_eq!(
                special.to_create(false),
                Err(LxError::EEXIST),
                "{special:?}"
            );
            // `do_open`: a directory, `EISDIR`.
            assert_eq!(
                special.to_open_create(false),
                Err(LxError::EISDIR),
                "{special:?}"
            );
            // `do_unlinkat`: `EISDIR`.
            assert_eq!(special.to_unlink(), Err(LxError::EISDIR), "{special:?}");
            // `do_renameat2`: `EBUSY`.
            assert_eq!(special.to_rename(), Err(LxError::EBUSY), "{special:?}");
        }
        // `do_rmdir` tells the three apart.
        assert_eq!(LastComponent::Root.to_rmdir(), Err(LxError::EBUSY));
        assert_eq!(LastComponent::Dot.to_rmdir(), Err(LxError::EINVAL));
        assert_eq!(LastComponent::DotDot.to_rmdir(), Err(LxError::ENOTEMPTY));
        // A name passes through everywhere.
        let name = LastComponent::Name("a");
        assert_eq!(name.to_mkdir(), Ok("a"));
        assert_eq!(name.to_create(false), Ok("a"));
        assert_eq!(name.to_open_create(false), Ok("a"));
        assert_eq!(name.to_unlink(), Ok("a"));
        assert_eq!(name.to_rmdir(), Ok("a"));
        assert_eq!(name.to_rename(), Ok("a"));
    }

    /// Why the guard has to be here: the filesystem takes the empty name.
    /// `mkdir("/")` reached it as `create("")` in the working directory.
    #[test]
    fn the_filesystem_would_take_an_empty_name_so_nothing_may_hand_it_one() {
        let root = RamFS::new().root_inode();
        let (dir_path, name) = split_path("/");
        assert_eq!((dir_path, name), (".", ""));
        root.create(name, FileType::File, 0o644).unwrap();
        assert!(root.list().unwrap().iter().any(|n| n.is_empty()));
        // The classified path never gets that far.
        assert_eq!(
            last_component("/").and_then(|(_, l)| l.to_mkdir()),
            Err(LxError::EEXIST)
        );
    }

    #[test]
    fn a_trailing_slash_is_seen_on_the_whole_path_not_on_the_split_name() {
        // `split_path` trims it, so it has to be asked of the path itself.
        assert!(has_trailing_slash("a/"));
        assert!(has_trailing_slash("/x/a//"));
        assert!(!has_trailing_slash("a"));
        assert!(!has_trailing_slash("/x/a"));
        assert_eq!(last("a/"), LastComponent::Name("a"));
    }

    /// The slash promises a directory: `mkdir` makes one, nothing else does.
    #[test]
    fn only_mkdir_may_be_asked_for_a_name_with_a_slash_after_it() {
        let name = LastComponent::Name("a");
        assert_eq!(name.to_mkdir(), Ok("a"));
        // `mknod("p/")`, `symlink(t, "l/")`, `link(f, "n/")`: `ENOENT`.
        assert_eq!(name.to_create(true), Err(LxError::ENOENT));
        // `open("new/", O_CREAT)`: `EISDIR`, whether or not `new` exists.
        assert_eq!(name.to_open_create(true), Err(LxError::EISDIR));
        // The specials keep their own errno ahead of the slash's.
        assert_eq!(LastComponent::Root.to_create(true), Err(LxError::EEXIST));
        assert_eq!(
            LastComponent::Dot.to_open_create(true),
            Err(LxError::EISDIR)
        );
    }

    /// `rename("f/", "g")` and `rename("f", "g/")` moved the file `f`.
    #[test]
    fn a_slash_on_either_side_of_a_rename_needs_a_directory_source() {
        assert_eq!(
            rename_slash_check(false, true, false),
            Err(LxError::ENOTDIR)
        );
        assert_eq!(
            rename_slash_check(false, false, true),
            Err(LxError::ENOTDIR)
        );
        assert_eq!(rename_slash_check(false, false, false), Ok(()));
        // A directory may be spelled with the slash on both sides.
        assert_eq!(rename_slash_check(true, true, true), Ok(()));
        assert_eq!(rename_slash_check(true, false, true), Ok(()));
    }
}

#[cfg(test)]
mod benches {
    //! `getdents64` from the inside, and the path and flag work the whole
    //! `*at` family shares.
    //!
    //! The `getdents64` rows are the syscall minus its two user copies: a
    //! real ramfs directory read one entry at a time through the same
    //! `DirEntries` implementation the handler uses, with every entry
    //! encoded into a `struct linux_dirent64` by the same writer. 8 and 256
    //! entries are a family: the slope says what a name costs, and the gap
    //! to it says what the call costs.
    //!
    //! Every row black-boxes its inputs. The flag and path rows are a
    //! handful of instructions each, so a figure near a nanosecond there is
    //! the real instruction count -- but only because the input is opaque;
    //! sub-nanosecond *with a constant input* means the call was folded away
    //! and nothing ran.

    use super::*;
    use rcore_fs::vfs::FileSystem;
    use rcore_fs_ramfs::RamFS;
    use test::{black_box, Bencher};

    /// A ramfs directory holding `n` files named like a package's: long
    /// enough that the name, not the record header, is most of the entry.
    fn dir_of(n: usize) -> Arc<File> {
        let fs = RamFS::new();
        let root = fs.root_inode();
        let dir = root.create("d", FileType::Dir, 0o755).unwrap();
        for i in 0..n {
            dir.create(
                &format!("libsomething-{:04}.so.1", i),
                FileType::File,
                0o644,
            )
            .unwrap();
        }
        // The inode holds only a `Weak` to its filesystem and the reads
        // upgrade it; keep the ramfs alive.
        core::mem::forget(fs);
        File::new(dir, OpenFlags::RDONLY, String::from("/d"))
    }

    /// Rewinding alone: `seek(Start(0))` on the same directory handle, with
    /// no entry read and no record encoded. The three `getdents64_*` rows
    /// below each rewind inside their timed loop, because a `getdents64`
    /// that resumed where the last one stopped would read a shrinking tail
    /// and measure a different call every iteration. So this row is their
    /// baseline: subtract it before reading a per-name cost out of them.
    /// `File::seek` takes the file's lock and asks the inode for its
    /// metadata, so it is not free.
    #[bench]
    fn getdents64_rewind_only(b: &mut Bencher) {
        let file = dir_of(8);
        b.iter(|| black_box(file.seek(black_box(SeekFrom::Start(0))).unwrap()));
    }

    /// The same rewind over a 256-entry directory, in case the metadata
    /// lookup behind it depends on the directory's size: if this row and the
    /// one above agree, one baseline covers the whole family.
    #[bench]
    fn getdents64_rewind_only_of_256(b: &mut Bencher) {
        let file = dir_of(256);
        b.iter(|| black_box(file.seek(black_box(SeekFrom::Start(0))).unwrap()));
    }

    /// One `getdents64` over a small directory, buffer big enough for all of
    /// it: read every entry, encode every record. The rewind at the top of
    /// the loop IS in this figure; `getdents64_rewind_only` is what to
    /// subtract for the call's own cost.
    #[bench]
    fn getdents64_of_8_entries(b: &mut Bencher) {
        let file = dir_of(8);
        let kbuf = alloc::vec![0u8; 4096];
        b.iter(|| {
            file.seek(SeekFrom::Start(0)).unwrap();
            let mut writer = DirentBufWriter::new(black_box(kbuf.len()));
            let mut src = file.clone();
            let n = collect_dirents(&mut src, |next, meta, name| {
                writer.try_write(
                    meta.inode as u64,
                    next,
                    DirentType::from(meta.type_).bits(),
                    name,
                )
            });
            black_box((n, writer.as_slice().len()))
        });
    }

    /// The same call over 256 entries, which is one glibc `readdir` buffer's
    /// worth of a real `/usr/lib`. Includes the rewind, as above.
    #[bench]
    fn getdents64_of_256_entries(b: &mut Bencher) {
        let file = dir_of(256);
        let kbuf = alloc::vec![0u8; 64 * 1024];
        b.iter(|| {
            file.seek(SeekFrom::Start(0)).unwrap();
            let mut writer = DirentBufWriter::new(black_box(kbuf.len()));
            let mut src = file.clone();
            let n = collect_dirents(&mut src, |next, meta, name| {
                writer.try_write(
                    meta.inode as u64,
                    next,
                    DirentType::from(meta.type_).bits(),
                    name,
                )
            });
            black_box((n, writer.as_slice().len()))
        });
    }

    /// 256 entries into a buffer that holds about half of them: the loop
    /// stops on a refused record and hands it back, which is the path every
    /// multi-call listing takes. It must cost no more than the entries it
    /// did encode. Includes the rewind, as above.
    #[bench]
    fn getdents64_of_256_into_a_short_buffer(b: &mut Bencher) {
        let file = dir_of(256);
        let kbuf = alloc::vec![0u8; 6 * 1024];
        b.iter(|| {
            file.seek(SeekFrom::Start(0)).unwrap();
            let mut writer = DirentBufWriter::new(black_box(kbuf.len()));
            let mut src = file.clone();
            let n = collect_dirents(&mut src, |next, meta, name| {
                writer.try_write(
                    meta.inode as u64,
                    next,
                    DirentType::from(meta.type_).bits(),
                    name,
                )
            });
            black_box((n, writer.as_slice().len()))
        });
    }

    /// One record, encoded: the per-name half of the rows above.
    #[bench]
    fn dirent_record_write(b: &mut Bencher) {
        let kbuf = alloc::vec![0u8; 4096];
        b.iter(|| {
            let mut writer = DirentBufWriter::new(black_box(kbuf.len()));
            black_box(writer.try_write(
                black_box(1234),
                black_box(1),
                black_box(DirentType::REG.bits()),
                black_box("libsomething-0001.so.1"),
            ))
        });
    }

    /// The file type of an entry, mapped onto `d_type`.
    #[bench]
    fn dirent_type_from_file_type(b: &mut Bencher) {
        b.iter(|| black_box(DirentType::from(black_box(FileType::File))));
    }

    /// The `flags` word of every `*at` syscall, checked against the set that
    /// call accepts.
    #[bench]
    fn at_flags_check(b: &mut Bencher) {
        b.iter(|| {
            black_box(at_flags(
                black_box(AtFlags::SYMLINK_NOFOLLOW.bits()),
                black_box(FSTATAT_FLAGS),
            ))
        });
    }

    /// The `mode` of `open(O_CREAT)`, `mkdir` and `mknod`, masked down to
    /// permission bits.
    #[bench]
    fn create_perm_mask(b: &mut Bencher) {
        b.iter(|| black_box(create_perm(black_box(0o100_644))));
    }

    /// Splitting a path into its directory and its last component, which
    /// every `unlink`, `rename`, `mkdir`, `symlink` and `mknod` does once.
    #[bench]
    fn last_component_of_a_short_path(b: &mut Bencher) {
        b.iter(|| black_box(last_component(black_box("/tmp/f"))));
    }

    /// The same on a path of the depth a build system uses. `split_path`
    /// scans from the end, so the two should not differ much -- and a row
    /// that says otherwise is a scan from the front.
    #[bench]
    fn last_component_of_a_deep_path(b: &mut Bencher) {
        b.iter(|| {
            black_box(last_component(black_box(
                "/usr/lib/gcc/x86_64-linux-gnu/13/include/stddef.h",
            )))
        });
    }

    /// The trailing-slash promise, tested on the same deep path.
    #[bench]
    fn trailing_slash_check(b: &mut Bencher) {
        b.iter(|| {
            black_box(has_trailing_slash(black_box(
                "/usr/lib/gcc/x86_64-linux-gnu/13/include/stddef.h",
            )))
        });
    }
}

#[cfg(test)]
mod dirent_record_tests {
    //! The bytes `getdents64` leaves in the caller's buffer.
    //!
    //! `collect_dirents` is tested above with a `push` that only counts
    //! names, so nothing covered the one thing between it and userspace:
    //! `DirentBufWriter::try_write` lays out a packed header and a name
    //! through raw pointers, and glibc's `readdir` walks the answer by
    //! `d_reclen` alone. A byte wrong in that field and every entry after the
    //! first is read out of the middle of its predecessor.

    use super::*;
    use alloc::vec::Vec;

    /// `struct linux_dirent64`'s header: `d_ino` 8 + `d_off` 8 +
    /// `d_reclen` 2 + `d_type` 1, with no padding before `d_name`.
    const HDR: usize = 19;

    /// One record as userspace reads it back.
    #[derive(Debug, PartialEq, Eq)]
    struct Record {
        ino: u64,
        off: u64,
        reclen: u16,
        type_: u8,
        name: String,
    }

    /// Walk a `getdents64` answer the way glibc does: by `d_reclen`, with no
    /// knowledge of where the previous name ended.
    fn records(buf: &[u8]) -> Vec<Record> {
        let mut out = Vec::new();
        let mut at = 0;
        while at + HDR <= buf.len() {
            let u64_at = |o: usize| {
                let mut b = [0u8; 8];
                b.copy_from_slice(&buf[at + o..at + o + 8]);
                u64::from_ne_bytes(b)
            };
            let reclen = u16::from_ne_bytes([buf[at + 16], buf[at + 17]]);
            assert!(
                reclen as usize >= HDR + 1,
                "d_reclen {} is too short",
                reclen
            );
            assert!(
                at + reclen as usize <= buf.len(),
                "d_reclen runs off the end"
            );
            let name_bytes = &buf[at + HDR..at + reclen as usize];
            let nul = name_bytes
                .iter()
                .position(|&b| b == 0)
                .expect("d_name is NUL-terminated");
            out.push(Record {
                ino: u64_at(0),
                off: u64_at(8),
                reclen,
                type_: buf[at + 18],
                name: String::from(core::str::from_utf8(&name_bytes[..nul]).unwrap()),
            });
            at += reclen as usize;
        }
        out
    }

    /// The record length, computed the other way round from the writer's
    /// own `div_ceil`, so a test that agreed with a wrong formula would not
    /// hold.
    fn aligned_up(n: usize) -> usize {
        n.next_multiple_of(8)
    }

    #[test]
    fn the_record_is_the_layout_glibc_walks() {
        let buf = [0u8; 64];
        let mut w = DirentBufWriter::new(buf.len());
        assert!(w.try_write(0x1234_5678_9abc_def0, 0x11, DirentType::REG.bits(), "hola"));
        let want = aligned_up(HDR + "hola".len() + 1);
        assert_eq!(w.as_slice().len(), want, "the answer is one whole record");
        assert_eq!(
            records(w.as_slice()),
            [Record {
                ino: 0x1234_5678_9abc_def0,
                off: 0x11,
                reclen: want as u16,
                type_: 8,
                name: String::from("hola"),
            }]
        );
    }

    /// The legacy `getdents` record, `struct linux_dirent`: the name from
    /// byte 18, and `d_type` in the record's LAST byte (gVisor
    /// `GetdentsTest/0`; it was `ENOSYS`).
    #[test]
    fn a_legacy_record_has_its_type_in_the_last_byte() {
        use core::convert::TryInto;
        let mut w = DirentBufWriter::new(96);
        w.legacy = true;
        assert!(w.try_write(7, 0x22, DirentType::DIR.bits(), "abcdef"));
        // 18 + 6 + NUL + d_type = 26, up to 32.
        let buf = w.as_slice();
        assert_eq!(buf.len(), 32);
        assert_eq!(u64::from_ne_bytes(buf[0..8].try_into().unwrap()), 7);
        assert_eq!(u64::from_ne_bytes(buf[8..16].try_into().unwrap()), 0x22);
        assert_eq!(u16::from_ne_bytes([buf[16], buf[17]]), 32);
        assert_eq!(&buf[18..25], b"abcdef\0");
        assert_eq!(buf[31], DirentType::DIR.bits());
        // 18 + 36 + 2 = 56; then 24 more is past 96, and nothing is written.
        assert!(w.try_write(8, 0x33, 0, "abcdefghijklmnopqrstuvwxyz0123456789"));
        assert!(!w.try_write(9, 0x44, 0, "x"));
        assert_eq!(w.as_slice().len(), 32 + 56);
    }

    #[test]
    fn each_field_is_itself_and_not_its_neighbour() {
        // `d_ino` and `d_off` are both `u64` and next to each other, so a
        // swap between them is invisible to anything that only counts bytes.
        let buf = [0u8; 64];
        let mut w = DirentBufWriter::new(buf.len());
        assert!(w.try_write(7, 9, DirentType::DIR.bits(), "d"));
        let got = records(w.as_slice());
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].ino, got[0].off), (7, 9));
        assert_eq!(
            got[0].type_, 4,
            "d_type is the DT_ number, not the bitflag index"
        );
    }

    #[test]
    fn every_record_starts_on_an_eight_byte_boundary() {
        // `d_reclen` is rounded up to 8 because userspace reads `d_ino` and
        // `d_off` straight out of the buffer as `u64`s.
        let names = ["a", "bb", "ccc", "dddddddddddd", "e"];
        let buf = [0u8; 256];
        let mut w = DirentBufWriter::new(buf.len());
        for (i, name) in names.iter().enumerate() {
            assert!(
                w.try_write(i as u64 + 1, i as u64 + 1, DirentType::REG.bits(), name),
                "{} did not fit",
                name
            );
        }
        let got = records(w.as_slice());
        assert_eq!(got.len(), names.len());
        let mut at = 0;
        for (r, name) in got.iter().zip(names) {
            assert_eq!(at % 8, 0, "{name} starts at {at}");
            assert_eq!(r.name, name);
            assert_eq!(r.reclen as usize, aligned_up(HDR + name.len() + 1));
            at += r.reclen as usize;
        }
        assert_eq!(at, w.as_slice().len(), "no gap and no overshoot");
    }

    #[test]
    fn a_record_that_does_not_fit_is_refused_and_nothing_is_written() {
        // `getdents64` hands the refused entry back to the directory and
        // answers with what fitted, so a writer that wrote part of a record
        // anyway would put a torn header in front of the next call's data.
        let want = aligned_up(HDR + "name".len() + 1);
        let buf = vec![0u8; want - 1];
        let empty = {
            let mut w = DirentBufWriter::new(buf.len());
            assert!(!w.try_write(1, 1, DirentType::REG.bits(), "name"));
            w.as_slice().is_empty()
        };
        assert!(empty);
        assert!(buf.iter().all(|&b| b == 0), "the buffer was touched anyway");
    }

    #[test]
    fn a_buffer_that_holds_the_record_exactly_takes_it() {
        // The boundary the comparison sits on: room for the record and not
        // one byte more is enough.
        let want = aligned_up(HDR + "name".len() + 1);
        let buf = vec![0u8; want];
        let mut w = DirentBufWriter::new(buf.len());
        assert!(w.try_write(1, 2, DirentType::LNK.bits(), "name"));
        assert_eq!(w.as_slice().len(), want);
        // And the next one has nowhere to go.
        assert!(!w.try_write(3, 4, DirentType::REG.bits(), "x"));
        assert_eq!(w.as_slice().len(), want, "the refusal changed nothing");
    }

    #[test]
    fn the_name_is_followed_by_its_nul_and_the_padding_is_not_read() {
        // A name whose record needs padding: the NUL goes right after the
        // name, and what follows it inside the record is never part of it.
        let buf = [0xffu8; 64];
        let mut w = DirentBufWriter::new(buf.len());
        assert!(w.try_write(1, 1, DirentType::CHR.bits(), "ab"));
        let used: Vec<u8> = w.as_slice().to_vec();
        assert_eq!(&used[HDR..HDR + 2], b"ab");
        assert_eq!(used[HDR + 2], 0, "the NUL is where the name ends");
        // The padding is whatever the buffer held; the parse must not need it.
        assert_eq!(records(&used)[0].name, "ab");
    }

    /// The numbers are the uapi's `DT_*`, and `getdents64` is the only place
    /// they ever leave the kernel: a wrong one makes `ls` colour a file as a
    /// device, and `find -type` miss it.
    #[test]
    fn the_dirent_types_are_the_dt_numbers_linux_uses() {
        assert_eq!(DirentType::UNKNOWN.bits(), 0);
        for (type_, dt) in [
            (FileType::NamedPipe, 1u8),
            (FileType::CharDevice, 2),
            (FileType::Dir, 4),
            (FileType::BlockDevice, 6),
            (FileType::File, 8),
            (FileType::SymLink, 10),
            (FileType::Socket, 12),
        ] {
            assert_eq!(DirentType::from(type_).bits(), dt, "{type_:?}");
        }
    }

    /// The NUL has a byte of its own, and only one name length in eight
    /// shows it.
    ///
    /// `d_reclen` is `19 + name.len() + 1` rounded up to eight, so dropping
    /// the NUL's byte from that sum changes nothing for seven lengths out of
    /// eight: the rounding hands the byte straight back. It shows when
    /// `19 + name.len()` is already a multiple of eight -- five characters,
    /// or thirteen, or twenty-one -- and there the record comes out eight
    /// bytes short while the NUL still goes to `19 + 5`, one byte past the
    /// record that was just sized. The name is then unterminated inside its
    /// own record, which is the one thing glibc's `readdir` leans on after
    /// `d_reclen`. Every name in the tests above is one of the other seven
    /// lengths, so this one is here on purpose.
    #[test]
    fn the_nul_has_a_byte_of_its_own() {
        let name = "cinco";
        assert_eq!(
            (HDR + name.len()) % 8,
            0,
            "the length has to be one the rounding does not hide"
        );
        assert_eq!(
            aligned_up(HDR + name.len()) + 8,
            aligned_up(HDR + name.len() + 1),
            "and there the NUL's byte is worth a whole eight"
        );
        let buf = [0xffu8; 64];
        let mut w = DirentBufWriter::new(buf.len());
        assert!(w.try_write(5, 6, DirentType::REG.bits(), name));
        let used: Vec<u8> = w.as_slice().to_vec();
        assert_eq!(used.len(), aligned_up(HDR + name.len() + 1));
        assert_eq!(used[HDR + name.len()], 0, "the NUL is inside the record");
        let got = records(&used);
        assert_eq!(got[0].reclen as usize, used.len());
        assert_eq!(got[0].name, name);
    }
}

#[cfg(test)]
mod mknod_file_type_tests {
    use super::*;

    /// The five type codes `mknod` accepts, written out from `<sys/stat.h>`.
    ///
    /// The type a `mknod` records is what every later `open` of that path
    /// dispatches on, and getting it wrong is not a failure anyone sees: the
    /// node appears, with the major and minor the caller asked for, answering
    /// as the wrong kind of thing. A character device where a block device was
    /// asked for reads one byte at a time from something that only answers in
    /// sectors.
    #[test]
    fn every_type_code_of_sys_stat_names_its_own_kind() {
        assert_eq!(
            mknod_file_type(0o010000),
            Ok(FileType::NamedPipe),
            "S_IFIFO"
        );
        assert_eq!(
            mknod_file_type(0o020000),
            Ok(FileType::CharDevice),
            "S_IFCHR"
        );
        assert_eq!(
            mknod_file_type(0o060000),
            Ok(FileType::BlockDevice),
            "S_IFBLK"
        );
        assert_eq!(mknod_file_type(0o100000), Ok(FileType::File), "S_IFREG");
        assert_eq!(mknod_file_type(0o140000), Ok(FileType::Socket), "S_IFSOCK");
    }

    /// A mode with no type bits at all is a regular file.
    ///
    /// That is what POSIX says `mknod` does, and what `mknod path 0` from a
    /// shell relies on: `mknod(2)`'s "zero file type is equivalent to
    /// `S_IFREG`". Without the arm, the most ordinary call of all -- make me a
    /// file -- is the one that answers `EINVAL`.
    #[test]
    fn a_mode_with_no_type_bits_is_a_regular_file() {
        assert_eq!(mknod_file_type(0), Ok(FileType::File));
        assert_eq!(mknod_file_type(0o644), Ok(FileType::File));
        assert_eq!(mknod_file_type(0o7777), Ok(FileType::File));
    }

    /// The type lives in the top four bits of the field, not the bottom three.
    ///
    /// `S_IFMT` is `0o170000`, four bits wide. A mask one bit short keeps
    /// `S_IFIFO`, `S_IFCHR` and `S_IFBLK` working -- they fit in three bits --
    /// and quietly turns `S_IFSOCK` into a refusal and `S_IFLNK` into a
    /// character device. Those two are the only calls that can tell.
    #[test]
    fn the_type_field_is_four_bits_wide_and_the_high_one_counts() {
        // `S_IFSOCK`, the one accepted code with the high bit set.
        assert_eq!(mknod_file_type(0o140000), Ok(FileType::Socket));
        // `S_IFLNK`, which must be refused and whose low three bits are
        // `S_IFCHR`'s.
        assert_eq!(mknod_file_type(0o120000), Err(LxError::EINVAL));
    }

    /// A directory is the one type `mknod` refuses with `EPERM`
    /// (`may_mknod`); a code that is no type at all is `EINVAL`.
    ///
    /// Directories go through `mkdir`, which is the only path that links `.`
    /// and `..`, so a directory made here would be a directory nothing could
    /// walk out of.
    #[test]
    fn a_directory_has_to_go_through_mkdir() {
        assert_eq!(mknod_file_type(0o040000), Err(LxError::EPERM), "S_IFDIR");
        assert_eq!(mknod_file_type(0o040755), Err(LxError::EPERM));
        // And the mask itself is not a type.
        assert_eq!(mknod_file_type(0o170000), Err(LxError::EINVAL));
    }

    /// The permission bits never reach the type decision.
    ///
    /// Every real `mknod` passes them in the same word, so a decision that
    /// looked at the whole `mode` would answer `EINVAL` for every call that
    /// asks for anything other than mode 0.
    #[test]
    fn the_permission_bits_do_not_reach_the_type() {
        assert_eq!(mknod_file_type(0o020644), Ok(FileType::CharDevice));
        assert_eq!(mknod_file_type(0o010777), Ok(FileType::NamedPipe));
        assert_eq!(mknod_file_type(0o060660), Ok(FileType::BlockDevice));
        assert_eq!(mknod_file_type(0o140600), Ok(FileType::Socket));
        assert_eq!(mknod_file_type(0o100644), Ok(FileType::File));
        // The set-id and sticky bits are permission bits too.
        assert_eq!(mknod_file_type(0o027777), Ok(FileType::CharDevice));
    }
}
#[cfg(test)]
mod no_such_op_tests;
#[cfg(test)]
mod proc_create_tests;

/// Landlock's check of an access that makes or removes a name in the
/// directory `walked` ended at (`current_check_access_path`).
///
/// `dir` is that directory: what the walk starts from when its name no
/// longer leads to it.
pub(crate) fn landlock_in_dir(
    proc: &LinuxProcess,
    walked: &Walked,
    dir: &Arc<dyn INode>,
    request: u32,
) -> LxResult {
    if linux_object::landlock::current().is_none() {
        return Ok(());
    }
    linux_object::landlock::fs::path_check(&proc.root_inode(), &walked.path(), Some(dir), request)
}

/// The directory a `linkat` source is named in, as a path from the root:
/// the parent of what `path` names from `dirfd`, or of the file the
/// descriptor is open on.
fn parent_of_walk(proc: &LinuxProcess, dirfd: FileDesc, path: &str, by_fd: bool) -> String {
    let full = if by_fd {
        proc.get_file(dirfd)
            .map(|f| f.path().clone())
            .unwrap_or_default()
    } else {
        let (dir, _) = linux_object::fs::split_path(path);
        let dir = if dir.is_empty() { "." } else { dir };
        match proc.lookup_parent_walked(dirfd, dir) {
            Ok((_, w)) => return w.path(),
            Err(_) => String::new(),
        }
    };
    let (dir, _) = linux_object::fs::split_path(&full);
    String::from(if dir.is_empty() { "/" } else { dir })
}

/// A name just made whose owner could not be set (the new owner's quota is
/// full: `EDQUOT`) or whose content could not be written goes again: on
/// Linux the inode is charged to its owner as it is made, and a create that
/// fails leaves nothing behind (generic/233 found empty symlinks).
pub(crate) fn undo_create_on_err(
    dir: &alloc::sync::Arc<dyn rcore_fs::vfs::INode>,
    name: &str,
    r: LxResult<()>,
) -> LxResult<()> {
    if r.is_err() {
        let _ = dir.unlink(name);
        linux_object::fs::dcache_invalidate_name(dir, name);
    }
    r
}

#[cfg(test)]
mod undo_create_tests {
    use super::*;
    use rcore_fs::vfs::{FileSystem, FileType};
    use rcore_fs_ramfs::RamFS;

    /// A create whose owner could not be set (`EDQUOT`) leaves no name;
    /// one that went through keeps it.
    #[test]
    fn a_failed_create_leaves_nothing_behind() {
        let root = RamFS::new().root_inode();
        root.create("kept", FileType::File, 0o644).unwrap();
        assert_eq!(undo_create_on_err(&root, "kept", Ok(())), Ok(()));
        assert!(root.find("kept").is_ok());
        root.create("link", FileType::SymLink, 0o777).unwrap();
        root.create("dir", FileType::Dir, 0o755).unwrap();
        for name in ["link", "dir"] {
            assert_eq!(
                undo_create_on_err(&root, name, Err(LxError::EDQUOT)),
                Err(LxError::EDQUOT)
            );
            assert!(root.find(name).is_err(), "{} is still there", name);
        }
    }
}
