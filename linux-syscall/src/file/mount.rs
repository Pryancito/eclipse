//! mount(2) and umount2(2)

use super::*;
use alloc::string::String;
use linux_object::fs::{mount_fs, pivot_root, umount_fs, with_resolved_addr, MS_PROPAGATION};
use linux_object::process::CAP_SYS_ADMIN;

/// Whether the caller may touch the mount table at all.
///
/// `fs/namespace.c` puts the question in one function and every mount-table
/// syscall -- `mount`, `umount`, `move_mount`, `pivot_root`, the lot -- opens
/// with it:
///
/// ```c
/// bool may_mount(void)
/// {
///         return ns_capable(current->nsproxy->mnt_ns->user_ns, CAP_SYS_ADMIN);
/// }
/// ```
///
/// Ahead of everything else, so an unprivileged caller cannot even learn from
/// the error code whether a path exists.
fn may_mount(syscall: &Syscall<'_>) -> linux_object::error::LxResult<()> {
    let proc = syscall.linux_process();
    if proc
        .credentials()
        .ns_capable(proc.mnt_ns().user_ns(), CAP_SYS_ADMIN)
    {
        Ok(())
    } else {
        Err(LxError::EPERM)
    }
}

impl Syscall<'_> {
    /// Mount a filesystem.
    ///
    /// `async` for one case: a network mount whose server is named and whose
    /// name nothing local knows. Resolving it is a DNS query, the query
    /// waits, and the synchronous version of that wait spins a CPU — so the
    /// await happens here, where there is an executor, and `mount_fs` stays
    /// synchronous and is handed an address. See
    /// `nfs_host_to_resolve`: every other mount, this one included when the
    /// server is a literal or in `/etc/hosts`, awaits nothing.
    pub async fn sys_mount(
        &self,
        source: UserInPtr<u8>,
        target: UserInPtr<u8>,
        fstype: UserInPtr<u8>,
        flags: usize,
        data: UserInPtr<u8>,
    ) -> SysResult {
        // `copy_mount_string`: a NULL source or type is no string, not a bad
        // address. A remount, a bind, a move and a change of propagation are
        // asked for that way (busybox's `mount --bind` passes no type), and
        // every one of them was `EFAULT`.
        let source = if source.is_null() {
            None
        } else {
            Some(source.as_c_path()?)
        };
        let source = source.as_deref();
        let target = &*target.as_c_path()?;
        let no_type = fstype.is_null();
        let fstype = if no_type {
            alloc::string::String::new()
        } else {
            fstype.as_c_str()?
        };
        let fstype = fstype.as_str();
        let data = if data.is_null() {
            alloc::string::String::new()
        } else {
            data.as_c_str()?
        };
        let data = data.as_str();
        info!(
            "mount: source={:?}, target={:?}, fstype={:?}, flags={:#x}",
            source, target, fstype, flags
        );
        let proc = self.linux_process();
        // `do_mount` looks the target up before anything else is read, and
        // `path_mount` asks `may_mount` only once it has it: an
        // unprivileged `mount` of a target that is not there is `ENOENT`.
        let target = mount_path(proc, target, true)?;
        may_mount(self)?;
        landlock_topology(proc, &target, false)?;
        // `do_new_mount`: `if (!fstype) return -EINVAL;`. A NULL type is no
        // type, which only a request that is not a new mount may leave out;
        // an EMPTY one is a type nobody has, and `parse_fstype` answers it
        // ENODEV as `get_fs_type("")` does. The two used to be the same ""
        // here, and both were EINVAL. A propagation change (`MS_SHARED` and
        // the rest) is not told apart from a new mount in this kernel, and
        // with no type it stays the EINVAL it was.
        // A propagation change names no type either (`do_change_type`).
        if no_type && flags & (MS_REMOUNT | MS_BIND | MS_MOVE | MS_PROPAGATION) == 0 {
            return Err(LxError::EINVAL);
        }
        // What a bind or a move takes is a path too (`do_loopback`,
        // `do_move_mount_old`), and an empty one is no name at all. A device
        // is opened from the caller's directory further in, and its line
        // keeps the name it was given, as Linux keeps `fc->source`.
        let path_source;
        let source = match source {
            Some(name) if flags & MS_REMOUNT == 0 && flags & (MS_BIND | MS_MOVE) != 0 => {
                if name.is_empty() {
                    return Err(LxError::EINVAL);
                }
                // An nsfs file (`/proc/self/ns/net`), whose link names no
                // path to walk to: bound by the name it was reached by.
                let nsfs = name.starts_with("/proc/")
                    && proc
                        .lookup_inode(name)
                        .is_ok_and(|i| linux_object::fs::nsfs_target(&i).is_some());
                path_source = if nsfs {
                    String::from(name)
                } else {
                    mount_path(proc, name, true)?
                };
                // `check_mnt`: a cgroup mount taken off its tree (named
                // through a descriptor still open on it) is nobody's to bind.
                if proc
                    .lookup_inode(name)
                    .is_ok_and(|i| linux_object::fs::cgroupfs::on_detached(&i))
                {
                    return Err(LxError::EINVAL);
                }
                Some(path_source.as_str())
            }
            source => source,
        };
        // Linux has no equivalent because Linux has `mount.nfs(8)`: the
        // helper resolves the name in userspace and the kernel is handed
        // `addr=`. There is no helper here, so the kernel does it, in the
        // one layer that can await.
        //
        // Shared with the `/etc/fstab` path rather than written twice: the
        // two mount their lines from the same option strings, so a
        // difference of opinion about when a name is looked up would mean a
        // line that mounts by hand and not at boot, or the reverse.
        let resolved = with_resolved_addr(fstype, source, data).await?;
        let data = resolved.as_deref().unwrap_or(data);
        mount_fs(proc, source, &target, fstype, flags, data)?;
        linux_object::fs::dcache_invalidate();
        Ok(0)
    }

    /// `pivot_root(2)`: see `linux_object::fs::pivot_root`.
    pub fn sys_pivot_root(&self, new_root: UserInPtr<u8>, put_old: UserInPtr<u8>) -> SysResult {
        // `may_mount` first, then the two lookups (`SYSCALL_DEFINE2(pivot_root)`).
        may_mount(self)?;
        let new_root = &*new_root.as_c_path()?;
        let put_old = &*put_old.as_c_path()?;
        info!("pivot_root: new_root={:?}, put_old={:?}", new_root, put_old);
        let proc = self.linux_process();
        let new_root = mount_path(proc, new_root, true)?;
        let put_old = mount_path(proc, put_old, true)?;
        // `security_sb_pivotroot`, once both are looked up.
        landlock_topology(proc, &new_root, false)?;
        pivot_root(proc, &new_root, &put_old)?;
        Ok(0)
    }

    /// Unmount a filesystem.
    pub fn sys_umount2(&self, target: UserInPtr<u8>, flags: usize) -> SysResult {
        // `ksys_umount`: the word before the path, so an option this kernel
        // does not know is `EINVAL` whether or not the path is there; then
        // `user_path_at`, and only `path_umount` asks `may_mount`.
        check_umount_flags(flags)?;
        let target = &*target.as_c_path()?;
        info!("umount2: target={:?}, flags={:#x}", target, flags);
        let follow = flags & UMOUNT_NOFOLLOW == 0;
        let target = mount_path(self.linux_process(), target, follow)?;
        may_mount(self)?;
        landlock_topology(self.linux_process(), &target, true)?;
        umount_fs(&target, flags)?;
        linux_object::fs::dcache_invalidate();
        Ok(0)
    }
}

/// The path `mount(2)` and `umount2(2)` act on, as `user_path_at` finds it:
/// from the caller's working directory when it is relative, through the
/// symbolic links on the way (and the last one only when `follow`), and
/// named from the root by the directories the walk really entered, which is
/// how the mount table names a mount point (`d_path`).
///
/// Both took the string as it came, from the kernel's root: a relative path
/// was looked up from `/`, a link was not followed, and a `..` stayed in the
/// name. So `mount --bind dir b` run in `/run` looked for `/b`, a bind onto
/// or of a link was `ENOTDIR`, `umount` through one was `EINVAL`, a tmpfs on
/// `c` was listed as `/c`, and a bind onto `c/../b` under that name.
fn mount_path(proc: &LinuxProcess, path: &str, follow: bool) -> LxResult<String> {
    let (_, walked) = proc.lookup_inode_walked(FileDesc::CWD, path, follow)?;
    Ok(walked.path())
}

/// Where `mount(2)` and `umount2(2)` find the paths they are given, and in
/// what order they look at them.
#[cfg(test)]
mod path_tests;

/// What a bind takes from the call that makes it.
#[cfg(test)]
mod bind_tests;

#[cfg(test)]
mod clone_tree_tests;
/// A descriptor of `fsmount(2)` used as a directory.
#[cfg(test)]
mod fsmount_dir_tests;
#[cfg(test)]
mod move_propagation_tests;
/// Mount namespaces and `pivot_root`, by bubblewrap's sequence.
#[cfg(test)]
mod ns_tests;
#[cfg(test)]
mod pidns_tests;
/// Shared, slave, private and unbindable mounts across namespaces.
#[cfg(test)]
mod propagation_tests;
/// `mount_setattr(2)`.
#[cfg(test)]
mod setattr_tests;
#[cfg(test)]
mod userns_tests;
#[cfg(test)]
mod utsipc_tests;

#[cfg(test)]
mod tests {
    //! The privilege gate of the mount table, which had no test of its own.
    //!
    //! `mount(2)` and `umount2(2)` are the two calls that can change what
    //! filesystem a path leads to, and the only thing between them and an
    //! unprivileged program is `may_mount`. Nothing in this file ran: all
    //! three of its functions were at zero coverage, so a gate that answered
    //! `Ok(())` to everyone would have passed the suite.
    //!
    //! What is asked below is not only that the gate refuses, but that it
    //! refuses before the filesystem is looked at. An error from further in
    //! -- EINVAL for a NULL filesystem type, ENODEV for one this kernel has
    //! never heard of -- tells an unprivileged caller something about the
    //! system it was not allowed to ask about. What Linux does judge first is
    //! the target path (`user_path_at`) and `umount2`'s flag word, and so
    //! does this.

    use super::*;
    use crate::on_a_thread::on_a_thread;
    use alloc::boxed::Box;
    use alloc::format;
    use alloc::string::String;
    use alloc::vec;
    use linux_object::process::LinuxProcess;
    use rcore_fs_ramfs::RamFS;
    use zircon_object::task::{Process, ROOT_JOB};

    /// A NUL-terminated copy, which is what the pointer a syscall is handed
    /// actually points at.
    fn c(s: &str) -> String {
        format!("{}\0", s)
    }

    fn at(s: &str) -> UserInPtr<u8> {
        UserInPtr::from(s.as_ptr() as usize)
    }

    /// Root: `has_capability` answers yes to every capability for euid 0.
    fn a_root_process(pid: KoID, name: &str) -> Arc<Process> {
        let lp = LinuxProcess::new(RamFS::new(), 0);
        Process::create_with_fixed_id_ext(&ROOT_JOB, pid, name, lp).unwrap()
    }

    /// The same process with its effective uid off root, which is the only
    /// thing `capable` looks at.
    fn an_unprivileged_process(pid: KoID, name: &str) -> Arc<Process> {
        let lp = LinuxProcess::new(RamFS::new(), 0);
        lp.set_resuid(1000, 1000, 1000).unwrap();
        Process::create_with_fixed_id_ext(&ROOT_JOB, pid, name, lp).unwrap()
    }

    /// An umount option no kernel defines, so `check_umount_flags` refuses
    /// it, ahead of the gate as `ksys_umount` does.
    const AN_UNKNOWN_UMOUNT_FLAG: usize = 0x8000;

    /// The three answers this process gets to three requests that are each
    /// refused somewhere DIFFERENT: a NULL filesystem type (`do_new_mount`'s
    /// `if (!fstype) return -EINVAL;`), one this kernel does not have
    /// (`parse_fstype`, ENODEV) and an umount flag it does not know
    /// (`check_umount_flags`).
    ///
    /// All three go out on the one thread on purpose. `on_a_thread` ends the
    /// thread when its call returns, and with it the process when that was
    /// its only thread, so a second call on the same process would be asking
    /// a corpse.
    fn the_three_requests(proc: &Arc<Process>) -> (SysResult, SysResult, SysResult) {
        let (none, slash) = (c("none"), c("/"));
        let unknown = c("nosuchfs");
        on_a_thread(proc, move |sys| {
            Box::pin(async move {
                // `UserInPtr` is not `Copy`, so the null `data` pointer is
                // built again for each call rather than shared.
                let null_fstype = async_std::task::block_on(sys.sys_mount(
                    at(&none),
                    at(&slash),
                    UserInPtr::from(0),
                    0,
                    UserInPtr::from(0),
                ));
                let unknown_fstype = async_std::task::block_on(sys.sys_mount(
                    at(&none),
                    at(&slash),
                    at(&unknown),
                    0,
                    UserInPtr::from(0),
                ));
                let unknown_flag = sys.sys_umount2(at(&slash), AN_UNKNOWN_UMOUNT_FLAG);
                (null_fstype, unknown_fstype, unknown_flag)
            })
        })
    }

    #[test]
    fn mounting_without_cap_sys_admin_is_eperm() {
        let proc = an_unprivileged_process(45_540, "mount-unprivileged");
        let (none, slash, fstype) = (c("none"), c("/"), c("proc"));
        // `proc` is one of the types `is_virtual_fstype` names, so this
        // request is not refusable on its own account: what is turned away
        // is the caller. And because the gate answers first, nothing is
        // written to the mount table on the way out.
        let got = on_a_thread(&proc, move |sys| {
            Box::pin(async move {
                async_std::task::block_on(sys.sys_mount(
                    at(&none),
                    at(&slash),
                    at(&fstype),
                    0,
                    UserInPtr::from(0),
                ))
            })
        });

        assert_eq!(
            got,
            Err(LxError::EPERM),
            "an unprivileged mount was not refused"
        );
    }

    /// A target no other test names, so looking for it in the mount table --
    /// which every test in this binary shares -- cannot race with anything.
    const A_TARGET_OF_ITS_OWN: &str = "/mount-gate-probe";

    #[test]
    fn a_refused_mount_leaves_no_trace_in_the_mount_table() {
        // The errno alone does not say the mount did not happen. Asking
        // `may_mount` AFTER the work returns EPERM just the same, having
        // mounted the filesystem on the way -- which is the whole of the
        // bug. So this asks what userspace would ask: `/proc/mounts`, where
        // `register_mount` publishes a mount that took place.
        let proc = an_unprivileged_process(45_544, "mount-no-trace");
        let (none, target, fstype) = (c("none"), c(A_TARGET_OF_ITS_OWN), c("proc"));
        let (got, mounts) = on_a_thread(&proc, move |sys| {
            Box::pin(async move {
                // The target is there: `do_mount` looks it up before the
                // gate, so a missing one would be `ENOENT` for anybody.
                let probe = A_TARGET_OF_ITS_OWN.trim_start_matches('/');
                sys.linux_process()
                    .root_inode()
                    .create(probe, rcore_fs::vfs::FileType::Dir, 0o755)
                    .unwrap();
                let got = async_std::task::block_on(sys.sys_mount(
                    at(&none),
                    at(&target),
                    at(&fstype),
                    0,
                    UserInPtr::from(0),
                ));
                let inode = sys.linux_process().lookup_inode("/proc/mounts").unwrap();
                let mut buf = vec![0u8; 8192];
                let read = inode.read_at(0, &mut buf).unwrap();
                buf.truncate(read);
                (got, String::from_utf8_lossy(&buf).into_owned())
            })
        });

        assert_eq!(
            got,
            Err(LxError::EPERM),
            "an unprivileged mount was not refused"
        );
        assert!(
            !mounts.contains(A_TARGET_OF_ITS_OWN),
            "a mount the gate refused was carried out anyway and published \
             in /proc/mounts:\n{}",
            mounts
        );
    }

    #[test]
    fn unmounting_without_cap_sys_admin_is_eperm() {
        let proc = an_unprivileged_process(45_541, "umount-unprivileged");
        let slash = c("/");
        let got = on_a_thread(&proc, move |sys| {
            Box::pin(async move { sys.sys_umount2(at(&slash), 0) })
        });

        assert_eq!(
            got,
            Err(LxError::EPERM),
            "an unprivileged umount2 was not refused"
        );
    }

    #[test]
    fn the_gate_answers_before_the_request_is_looked_at() {
        // The root half is this lot's control as well: a gate stuck at EPERM
        // would fail these three and not the two tests above.
        let (null, unknown, flag) = the_three_requests(&a_root_process(45_542, "mount-as-root"));
        assert_eq!(
            null,
            Err(LxError::EINVAL),
            "root did not reach do_new_mount's NULL type check"
        );
        assert_eq!(
            unknown,
            Err(LxError::ENODEV),
            "root did not reach parse_fstype"
        );
        assert_eq!(
            flag,
            Err(LxError::EINVAL),
            "root did not reach check_umount_flags"
        );

        // The same requests, from a caller that may not mount: the two
        // mounts get the gate's answer, because `path_mount` asks it before
        // the type is parsed. `ksys_umount` judges its flag word before
        // anything else, so that one is `EINVAL` for anybody.
        let (null, unknown, flag) =
            the_three_requests(&an_unprivileged_process(45_543, "mount-as-other"));
        assert_eq!(
            null,
            Err(LxError::EPERM),
            "a NULL fstype answered EINVAL to a caller that may not mount"
        );
        assert_eq!(
            unknown,
            Err(LxError::EPERM),
            "an unknown fstype answered ENODEV to a caller that may not mount"
        );
        assert_eq!(
            flag,
            Err(LxError::EINVAL),
            "umount2 judges its flags before it asks who is calling"
        );
    }

    /// What Linux 6.18 answered to the same calls, each with NULL where a
    /// string goes. Every one was `EFAULT` here, so busybox's `mount --bind`
    /// failed with "Bad address".
    #[test]
    fn a_null_source_or_type_is_no_string_not_a_bad_address() {
        const MS_REMOUNT: usize = 32;
        const MS_BIND: usize = 4096;
        const MS_MOVE: usize = 8192;
        let proc = a_root_process(45_545, "mount-null");
        // The target is looked up first, as `do_mount` does, so it has to be
        // there for the rest of each request to be read.
        proc.linux()
            .root_inode()
            .create("mount-null-probe", rcore_fs::vfs::FileType::Dir, 0o755)
            .unwrap();
        let (target, fstype, source) = (c("/mount-null-probe"), c("tmpfs"), c("/tmp"));
        let (slash, vfat) = (c("/"), c("vfat"));
        let null = || UserInPtr::<u8>::from(0);
        let got = on_a_thread(&proc, move |sys| {
            Box::pin(async move {
                [
                    // `do_loopback` and `do_move_mount_old` want a name.
                    async_std::task::block_on(sys.sys_mount(
                        null(),
                        at(&target),
                        null(),
                        MS_BIND,
                        null(),
                    )),
                    async_std::task::block_on(sys.sys_mount(
                        null(),
                        at(&target),
                        null(),
                        MS_MOVE,
                        null(),
                    )),
                    // A new mount with no type at all.
                    async_std::task::block_on(sys.sys_mount(
                        at(&source),
                        at(&target),
                        null(),
                        0,
                        null(),
                    )),
                    // A remount reads neither; this target is mounted nowhere.
                    async_std::task::block_on(sys.sys_mount(
                        null(),
                        at(&target),
                        null(),
                        MS_REMOUNT,
                        null(),
                    )),
                    // And the type of a bind is not looked at.
                    async_std::task::block_on(sys.sys_mount(
                        at(&source),
                        at(&target),
                        null(),
                        MS_BIND,
                        null(),
                    )),
                    // A pseudo-filesystem with no source, which Linux shows as
                    // `none`.
                    async_std::task::block_on(sys.sys_mount(
                        null(),
                        at(&target),
                        at(&fstype),
                        0,
                        null(),
                    )),
                    // A filesystem on a device with none named: "No source
                    // specified" (`get_tree_bdev`), not a lookup of "".
                    async_std::task::block_on(sys.sys_mount(
                        null(),
                        at(&slash),
                        at(&vfat),
                        0,
                        null(),
                    )),
                ]
            })
        });
        let einval: SysResult = Err(LxError::EINVAL);
        assert_eq!(
            got[..4],
            [einval.clone(), einval.clone(), einval.clone(), einval]
        );
        assert_ne!(got[4], Err(LxError::EFAULT), "a bind with no type");
        assert_eq!(got[5], Ok(0), "a tmpfs with no source");
        assert_eq!(got[6], Err(LxError::EINVAL), "a vfat with no source");
    }
}

/// Landlock's mount-topology hooks, naming `path` (for an unmount, the root
/// of the mount that goes) in the log.
pub(crate) fn landlock_topology(
    proc: &linux_object::process::LinuxProcess,
    path: &str,
    dentry: bool,
) -> LxResult {
    if linux_object::landlock::current().is_none() {
        return Ok(());
    }
    let inode = proc.lookup_inode(path).ok();
    linux_object::landlock::fs::topology_check(Some((path, inode.as_ref(), dentry)))
}
