//! `fanotify_init(2)`, `fanotify_mark(2)` and the read of a group: what
//! the calls find out about their caller and their path before they hand
//! it to the group (`linux_object::fs::fanotify`).

use super::*;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use linux_object::fs::fanotify::{
    self, marks, Caller, Fanotify, MarkTarget, Owner, Reader, Target,
};
use linux_object::fs::vfs::INode;
use linux_object::fs::{FileWatch, OpenFlags, PidFd, Pipe};
use linux_object::process::{LinuxProcess, UserNamespace, CAP_SYS_ADMIN};

/// `CAP_AUDIT_WRITE`.
const CAP_AUDIT_WRITE: u32 = 29;
/// `PROC_SUPER_MAGIC`: procfs, whose opens permission events would
/// deadlock (`FS_DISALLOW_NOTIFY_PERM`).
const PROC_SUPER_MAGIC: u64 = 0x9fa0;

/// The id a user namespace is counted under.
fn ns_id(ns: &Arc<UserNamespace>) -> usize {
    fanotify::ns_key(ns)
}

/// What `fanotify_init` is told about `proc`.
fn caller_of(proc: &LinuxProcess) -> Caller {
    let user_ns = proc.user_ns();
    let mut chain = Vec::new();
    let mut at = Some(&user_ns);
    while let Some(ns) = at {
        chain.push(ns_id(ns));
        at = ns.parent();
    }
    Caller {
        sys_admin: proc.capable(CAP_SYS_ADMIN),
        audit_write: proc.capable(CAP_AUDIT_WRITE),
        owner: Owner {
            userns: ns_id(&user_ns),
            euid: proc.euid(),
        },
        userns_chain: chain,
        user_ns: user_ns.clone(),
    }
}

/// The reader's process, for the group to open what it reports.
struct ProcReader<'a>(&'a LinuxProcess, u64);

impl Reader for ProcReader<'_> {
    fn open_event_file(&self, target: &Target, flags: OpenFlags) -> LxResult<i32> {
        let meta = target.inode.metadata()?;
        // `dentry_open` -> `mnt_want_write`: a file of a read-only mount
        // is not opened for writing.
        if flags.writable() && linux_object::fs::path_is_read_only(&target.path) {
            return Err(LxError::EROFS);
        }
        let file = File::new(target.inode.clone(), flags, target.path.clone());
        let writes = flags.writable();
        // Counted as open, as the listener's file keeps the inode, but
        // never reported (`FMODE_NONOTIFY`).
        linux_object::fs::inotify::registry::opened(target.key, writes);
        file.set_watch(FileWatch {
            key: target.key,
            parent: None,
            is_dir: meta.type_ == FileType::Dir,
            resolve_parent: false,
            is_reg: meta.type_ == FileType::File,
            writes,
            silent: true,
            exec: false,
            open_pending: false,
        });
        let fd = self.0.add_file(file)?;
        Ok(fd.into())
    }

    fn open_pidfd(&self, pid: &fanotify::event::Pid) -> LxResult<i32> {
        let process = pid.proc.upgrade().ok_or(LxError::ESRCH)?;
        if linux_object::process::find_task(process.id()).is_none() {
            return Err(LxError::ESRCH);
        }
        let pidfd = PidFd::new(process, OpenFlags::RDWR | OpenFlags::CLOEXEC);
        let fd = self.0.add_file(pidfd)?;
        Ok(fd.into())
    }

    fn close(&self, fd: i32) {
        let _ = self.0.close_file(FileDesc::from(fd));
    }

    fn pid_vnr(&self, koid: u64) -> u32 {
        self.0.pid_vnr(koid) as u32
    }

    fn tgid(&self) -> u64 {
        self.1
    }
}

impl Syscall<'_> {
    /// `fanotify_init(flags, event_f_flags)`.
    pub fn sys_fanotify_init(&self, flags: usize, event_f_flags: usize) -> SysResult {
        let proc = self.linux_process();
        let flags = u32::try_from(flags).map_err(|_| LxError::EINVAL)?;
        let event_f_flags = u32::try_from(event_f_flags).map_err(|_| LxError::EINVAL)?;
        let group = Fanotify::new(flags, event_f_flags, &caller_of(proc))?;
        let fd = proc.add_file(group)?;
        Ok(fd.into())
    }

    /// `fanotify_mark(fanotify_fd, flags, mask, dirfd, pathname)`, in
    /// `do_fanotify_mark`'s order.
    pub fn sys_fanotify_mark(
        &self,
        fanotify_fd: FileDesc,
        flags: usize,
        mask: u64,
        dirfd: FileDesc,
        pathname: UserInPtr<u8>,
    ) -> SysResult {
        let flags = u32::try_from(flags).map_err(|_| LxError::EINVAL)?;
        let (mask, umask) = marks::check_args(flags, mask)?;
        let proc = self.linux_process();
        let file = proc.get_file_like(fanotify_fd)?;
        let group = file
            .downcast_arc::<Fanotify>()
            .map_err(|_| LxError::EINVAL)?;
        let creds = proc.credentials();
        let admin = creds.ns_capable(group.user_ns(), CAP_SYS_ADMIN);
        group.check_mark(flags, mask, admin)?;
        if flags & fanotify::FAN_MARK_FLUSH != 0 {
            group.flush(flags);
            return Ok(0);
        }
        let (inode, path, nouser) = self.fanotify_find_path(dirfd, pathname, flags)?;
        let meta = inode.metadata()?;
        // `path_permission(path, MAY_READ)`.
        proc.check_access(&meta, 0o4, true)?;
        let key = linux_object::fs::inotify::registry::key_of(&*inode).ok_or(LxError::EINVAL)?;
        let info = inode.fs().info();
        let fsid = fanotify::fsid_of(meta.dev);
        // Every inode of a filesystem here has its device's number, so its
        // root's fsid is its own (`fanotify_test_fsid`): `inode.fs()` of a
        // mounted directory can be the filesystem it is mounted on.
        let root_fsid = fsid;
        let target = MarkTarget {
            key,
            is_dir: meta.type_ == FileType::Dir,
            is_reg: meta.type_ == FileType::File,
            dev: meta.dev,
            mount: linux_object::fs::mount_id_of(&inode),
            fsid,
            root_fsid,
            handles: !nouser && inode.find_by_ino(meta.inode).is_some(),
            nouser,
            no_perm: info.ftype == PROC_SUPER_MAGIC,
            hsm: false,
            open_for_write: linux_object::fs::inotify::registry::open_for_write(key),
            admin_in_fs_ns: creds.ns_capable(proc.mnt_ns().user_ns(), CAP_SYS_ADMIN),
        };
        let _ = path;
        group.apply_mark(flags, mask, umask, &target)?;
        Ok(0)
    }

    /// `fanotify_find_path`: the object a mark goes on, by `pathname` from
    /// `dirfd`, or `dirfd`'s own file when there is no name; and whether
    /// it is on an internal filesystem (an anonymous pipe).
    fn fanotify_find_path(
        &self,
        dirfd: FileDesc,
        pathname: UserInPtr<u8>,
        flags: u32,
    ) -> LxResult<(Arc<dyn INode>, String, bool)> {
        let proc = self.linux_process();
        let only_dir = flags & fanotify::FAN_MARK_ONLYDIR != 0;
        if pathname.is_null() {
            let file_like = proc.get_file_like(dirfd)?;
            let file = file_like
                .downcast_arc::<File>()
                .map_err(|_| LxError::EINVAL)?;
            let inode = file.inode();
            let meta = inode.metadata()?;
            if only_dir && meta.type_ != FileType::Dir {
                return Err(LxError::ENOTDIR);
            }
            let nouser = inode
                .downcast_ref::<Pipe>()
                .is_some_and(|p| p.fifo_node().is_none());
            return Ok((inode, file.path().clone(), nouser));
        }
        let path = pathname.as_c_path()?;
        let follow = flags & fanotify::FAN_MARK_DONT_FOLLOW == 0;
        let (inode, walked) = proc.lookup_inode_walked(dirfd, &path, follow)?;
        if only_dir && inode.metadata()?.type_ != FileType::Dir {
            return Err(LxError::ENOTDIR);
        }
        Ok((inode, walked.path(), false))
    }

    /// `read(2)`: of a fanotify group, which opens files and pidfds for
    /// its reader, [`Self::fanotify_read`]; of anything else `sys_read`.
    pub async fn sys_read_or_fanotify(
        &self,
        fd: FileDesc,
        base: UserOutPtr<u8>,
        len: usize,
    ) -> SysResult {
        if !fanotify::groups_exist() {
            return self.sys_read(fd, base, len).await;
        }
        let file_like = self.linux_process().get_file_like(fd)?;
        if let Some(group) = file_like.downcast_ref::<Fanotify>() {
            let read: core::pin::Pin<
                alloc::boxed::Box<dyn core::future::Future<Output = SysResult> + Send + '_>,
            > = alloc::boxed::Box::pin(self.fanotify_read(group, base, len));
            return read.await;
        }
        drop(file_like);
        self.sys_read(fd, base, len).await
    }

    /// `fanotify_read` of `group` into `base`.
    pub(crate) async fn fanotify_read(
        &self,
        group: &Fanotify,
        mut base: UserOutPtr<u8>,
        len: usize,
    ) -> SysResult {
        let proc = self.linux_process();
        let len = len.min(1 << 20);
        let mut buf = alloc::vec![0u8; len];
        let reader = ProcReader(proc, self.zircon_process().id());
        let n = group.read_events(&mut buf, &reader).await?;
        base.write_array(&buf[..n])?;
        Ok(n)
    }
}
