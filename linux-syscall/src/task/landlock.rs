//! `landlock_create_ruleset(2)`, `landlock_add_rule(2)` and
//! `landlock_restrict_self(2)` (`security/landlock/syscalls.c`). What a
//! domain then refuses is [`linux_object::landlock`]'s.

use super::*;
use core::convert::TryInto;
use linux_object::fs::File;
use linux_object::landlock::{
    self as ll, access_fs, access_net, permission, scope, Domain, LogConfig, Masks, Ruleset,
    Subject,
};
use linux_object::process::CAP_SYS_ADMIN;

/// `sizeof(struct landlock_ruleset_attr)`.
const RULESET_ATTR_SIZE: usize = 56;
/// `offsetofend(struct landlock_ruleset_attr, handled_access_fs)`.
const RULESET_ATTR_MIN: usize = 8;
/// `PAGE_SIZE`, the most `copy_min_struct_from_user` reads.
const PAGE_SIZE: usize = 4096;

impl Syscall<'_> {
    /// `landlock_create_ruleset(attr, size, flags)`.
    pub fn sys_landlock_create_ruleset(&self, attr: usize, size: usize, flags: usize) -> SysResult {
        let flags = flags as u32;
        if flags != 0 {
            if attr != 0 || size != 0 {
                return Err(LxError::EINVAL);
            }
            return match flags {
                ll::CREATE_RULESET_VERSION => Ok(ll::ABI_VERSION),
                ll::CREATE_RULESET_ERRATA => Ok(ll::ERRATA),
                _ => Err(LxError::EINVAL),
            };
        }
        // `copy_min_struct_from_user`.
        if attr == 0 {
            return Err(LxError::EFAULT);
        }
        if size < RULESET_ATTR_MIN {
            return Err(LxError::EINVAL);
        }
        if size > PAGE_SIZE {
            return Err(LxError::E2BIG);
        }
        let mut raw = [0u8; RULESET_ATTR_SIZE];
        let known = size.min(RULESET_ATTR_SIZE);
        let got = UserInPtr::<u8>::from(attr).read_array(known)?;
        raw[..known].copy_from_slice(&got);
        if size > RULESET_ATTR_SIZE {
            let tail = UserInPtr::<u8>::from(attr + RULESET_ATTR_SIZE)
                .read_array(size - RULESET_ATTR_SIZE)?;
            if !crate::extensible_tail_is_empty(&tail) {
                return Err(LxError::E2BIG);
            }
        }
        let word = |i: usize| u64::from_ne_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap());
        let (fs, net, scoped) = (word(0), word(1), word(2));
        let (quiet_fs, quiet_net, quiet_scoped) = (word(3), word(4), word(5));
        let perm = word(6);
        if fs & !(access_fs::MASK as u64) != 0
            || net & !(access_net::MASK as u64) != 0
            || scoped & !(scope::MASK as u64) != 0
        {
            return Err(LxError::EINVAL);
        }
        if quiet_fs & !fs != 0 || quiet_net & !net != 0 || quiet_scoped & !scoped != 0 {
            return Err(LxError::EINVAL);
        }
        if perm & !(permission::MASK as u64) != 0 {
            return Err(LxError::EINVAL);
        }
        let ruleset = Ruleset::new(
            Masks {
                fs: fs as u32,
                net: net as u32,
                scope: scoped as u32,
                perm: perm as u32,
            },
            Masks {
                fs: quiet_fs as u32,
                net: quiet_net as u32,
                scope: quiet_scoped as u32,
                perm: 0,
            },
        )?;
        let fd = self.linux_process().add_file_cloexec(ruleset, true)?;
        Ok(fd.into())
    }

    /// The ruleset behind `fd` (`get_ruleset_from_fd`).
    fn landlock_ruleset(&self, fd: usize) -> LxResult<Arc<Ruleset>> {
        let file = self
            .linux_process()
            .get_file_like(FileDesc::from(fd as i32))
            .map_err(|_| LxError::EBADF)?;
        // `fdget` does not see an `O_PATH` descriptor.
        if file.flags().is_path() {
            return Err(LxError::EBADF);
        }
        file.downcast_arc::<Ruleset>().map_err(|_| LxError::EBADFD)
    }

    /// `landlock_add_rule(ruleset_fd, rule_type, rule_attr, flags)`.
    pub fn sys_landlock_add_rule(
        &self,
        ruleset_fd: usize,
        rule_type: usize,
        rule_attr: usize,
        flags: usize,
    ) -> SysResult {
        let flags = flags as u32;
        if flags != 0 && flags != ll::ADD_RULE_QUIET {
            return Err(LxError::EINVAL);
        }
        let ruleset = self.landlock_ruleset(ruleset_fd)?;
        match rule_type as u32 {
            ll::RULE_PATH_BENEATH => self.landlock_rule_path(&ruleset, rule_attr, flags),
            ll::RULE_NET_PORT => self.landlock_rule_port(&ruleset, rule_attr, flags),
            ll::RULE_NAMESPACE => {
                if flags != 0 {
                    return Err(LxError::EINVAL);
                }
                let [perms, allowed, quiet] =
                    UserInPtr::<[u64; 3]>::from(rule_attr).read_unaligned()?;
                Self::landlock_perm_rule(
                    &ruleset,
                    perms,
                    allowed,
                    quiet,
                    permission::NAMESPACE_USE,
                )?;
                ruleset.add_ns_rule(allowed, quiet);
                Ok(0)
            }
            ll::RULE_CAPABILITY => {
                if flags != 0 {
                    return Err(LxError::EINVAL);
                }
                let [perms, allowed, quiet] =
                    UserInPtr::<[u64; 3]>::from(rule_attr).read_unaligned()?;
                Self::landlock_perm_rule(
                    &ruleset,
                    perms,
                    allowed,
                    quiet,
                    permission::CAPABILITY_USE,
                )?;
                ruleset.add_cap_rule(allowed, quiet);
                Ok(0)
            }
            _ => Err(LxError::EINVAL),
        }
    }

    /// The checks a namespace or capability rule shares.
    fn landlock_perm_rule(
        ruleset: &Ruleset,
        perms: u64,
        allowed: u64,
        quiet: u64,
        which: u32,
    ) -> LxResult {
        if perms == 0 {
            return Err(LxError::ENOMSG);
        }
        if perms != which as u64 {
            return Err(LxError::EINVAL);
        }
        if ruleset.handled().perm & which == 0 {
            return Err(LxError::EINVAL);
        }
        if allowed == 0 && quiet == 0 {
            return Err(LxError::ENOMSG);
        }
        Ok(())
    }

    /// `add_rule_path_beneath`.
    fn landlock_rule_path(&self, ruleset: &Ruleset, rule_attr: usize, flags: u32) -> SysResult {
        // `struct landlock_path_beneath_attr` is packed: 8 + 4 bytes.
        let raw = UserInPtr::<[u8; 12]>::from(rule_attr).read_unaligned()?;
        let allowed = u64::from_ne_bytes(raw[..8].try_into().unwrap());
        let parent_fd = i32::from_ne_bytes(raw[8..].try_into().unwrap());
        if flags == 0 && allowed == 0 {
            return Err(LxError::ENOMSG);
        }
        let mask = ruleset.handled().fs as u64;
        if allowed & !mask != 0 {
            return Err(LxError::EINVAL);
        }
        if flags & ll::ADD_RULE_QUIET != 0 && ruleset.quiet().fs == 0 {
            return Err(LxError::EINVAL);
        }
        // `get_path_from_fd`: an `O_PATH` descriptor is fine; a ruleset, a
        // pipe or a socket is not a path anyone can mount.
        let file = self
            .linux_process()
            .get_file_like(FileDesc::from(parent_fd))
            .map_err(|_| LxError::EBADF)?;
        let file = file.downcast_arc::<File>().map_err(|_| LxError::EBADFD)?;
        let inode = file.inode();
        // A device node of devfs is of no file system here, but it is a
        // node of `/dev` all the same (`/dev/zero`).
        let type_ = inode.metadata()?.type_;
        let device = matches!(
            type_,
            rcore_fs::vfs::FileType::CharDevice | rcore_fs::vfs::FileType::BlockDevice
        );
        if rcore_fs::vfs::is_no_fs(&inode.fs()) && !device {
            return Err(LxError::EBADFD);
        }
        let is_dir = type_ == rcore_fs::vfs::FileType::Dir;
        ruleset.add_fs_rule(
            inode,
            is_dir,
            allowed as u32,
            flags & ll::ADD_RULE_QUIET != 0,
        )?;
        Ok(0)
    }

    /// `add_rule_net_port`.
    fn landlock_rule_port(&self, ruleset: &Ruleset, rule_attr: usize, flags: u32) -> SysResult {
        let [allowed, port] = UserInPtr::<[u64; 2]>::from(rule_attr).read_unaligned()?;
        if flags == 0 && allowed == 0 {
            return Err(LxError::ENOMSG);
        }
        let mask = ruleset.handled().net as u64;
        if allowed & !mask != 0 {
            return Err(LxError::EINVAL);
        }
        if flags & ll::ADD_RULE_QUIET != 0 && ruleset.quiet().net == 0 {
            return Err(LxError::EINVAL);
        }
        if port > u16::MAX as u64 {
            return Err(LxError::EINVAL);
        }
        ruleset.add_net_rule(port as u16, allowed as u32, flags & ll::ADD_RULE_QUIET != 0)?;
        Ok(0)
    }

    /// `landlock_restrict_self(ruleset_fd, flags)`.
    pub async fn sys_landlock_restrict_self(&self, ruleset_fd: usize, flags: usize) -> SysResult {
        let flags = flags as u32;
        let ruleset_fd = ruleset_fd as i32;
        if flags & !ll::MASK_RESTRICT_SELF != 0 {
            return Err(LxError::EINVAL);
        }
        let proc = self.linux_process();
        if flags & ll::RESTRICT_SELF_NO_NEW_PRIVS == 0
            && !proc.no_new_privs()
            && !proc.capable(CAP_SYS_ADMIN)
        {
            return Err(LxError::EPERM);
        }
        let log_same_exec = flags & ll::RESTRICT_SELF_LOG_SAME_EXEC_OFF == 0;
        let log_new_exec = flags & ll::RESTRICT_SELF_LOG_NEW_EXEC_ON != 0;
        let log_subdomains = flags & ll::RESTRICT_SELF_LOG_SUBDOMAINS_OFF == 0;
        let only_log = ruleset_fd == -1
            && flags & !ll::RESTRICT_SELF_TSYNC == ll::RESTRICT_SELF_LOG_SUBDOMAINS_OFF;
        let ruleset = if only_log {
            None
        } else {
            Some(self.landlock_ruleset(ruleset_fd as u32 as usize)?)
        };

        if flags & ll::RESTRICT_SELF_TSYNC != 0 {
            // The task work TSYNC queues on a sibling runs when the sibling
            // next leaves the kernel, and one asleep in `vfork` does not
            // until its child execs or ends: the caller waits for it, with
            // nothing held that a reader of the process would need.
            loop {
                let waits = proc.vfork_waits_of_others(self.thread.id());
                if waits.is_empty() {
                    break;
                }
                for (child, signals) in waits {
                    linux_object::process::killable_on(
                        &self.thread.inner(),
                        child.wait_signal(signals),
                    )
                    .await
                    .ok_or(LxError::EINTR)?;
                }
            }
        }
        let _sync = proc.seccomp_sync();
        let mut new: Subject = self.thread.lock_linux().landlock().clone();
        let prev_log_subdomains = !new.log_subdomains_off;
        new.log_subdomains_off = !prev_log_subdomains || !log_subdomains;
        if let Some(ruleset) = &ruleset {
            let log = LogConfig {
                same_exec: log_same_exec,
                new_exec: log_new_exec,
                disabled: (!log_same_exec && !log_new_exec) || !prev_log_subdomains,
            };
            let domain = Domain::with(new.domain.as_deref(), ruleset, log)?;
            let layer = domain.layers.len() - 1;
            new.domain = Some(Arc::new(domain));
            new.domain_exec |= 1 << layer;
        }
        if flags & ll::RESTRICT_SELF_TSYNC != 0 {
            let mut threads = self.zircon_process().threads();
            threads.retain(|t| t.id() != self.thread.id());
            // `restrict_one_thread`: each sibling gets `no_new_privs` when
            // the caller has it or asks for it.
            let nnp = proc.no_new_privs() || flags & ll::RESTRICT_SELF_NO_NEW_PRIVS != 0;
            if !threads.is_empty() && nnp {
                proc.tsync_no_new_privs();
            }
            for t in &threads {
                if let Some(mut t) = t.try_lock_linux() {
                    t.set_landlock(new.clone());
                }
            }
        }
        if flags & ll::RESTRICT_SELF_NO_NEW_PRIVS != 0 {
            proc.set_no_new_privs();
        }
        self.thread.lock_linux().set_landlock(new);
        Ok(0)
    }
}
