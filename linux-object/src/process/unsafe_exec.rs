//! An `execve` somebody else can reach into while it runs: Linux's
//! `bprm->unsafe` (`check_unsafe_exec`, `cap_bprm_creds_from_file`).
//!
//! A set-user-ID image gives its process ids the caller does not have.
//! When a tracer that lacks `CAP_SYS_PTRACE` is attached
//! (`LSM_UNSAFE_PTRACE`), or another process shares the caller's root and
//! working directory (`LSM_UNSAFE_SHARE`), the new image would run as root
//! with a stranger holding it by the registers (`PTRACE_SETREGS` asks no
//! dumpability) or by the paths it opens. Linux then runs the image with
//! the ids and capabilities the caller already had:
//!
//! ```c
//! if ((id_changed || __cap_gained(permitted, new, old)) &&
//!     ((bprm->unsafe & ~LSM_UNSAFE_PTRACE) ||
//!      !ptracer_capable(current, new->user_ns))) {
//!         if (!ns_capable(new->user_ns, CAP_SETUID) ||
//!             (bprm->unsafe & LSM_UNSAFE_NO_NEW_PRIVS)) {
//!                 new->euid = new->uid;
//!                 new->egid = new->gid;
//!         }
//!         new->cap_permitted = cap_intersect(new->cap_permitted,
//!                                            old->cap_permitted);
//! }
//! ```
//!
//! Before this, nothing asked: any user could `PTRACE_TRACEME`, exec a
//! set-user-ID root program and set its registers at the exec stop.

use super::*;

impl LinuxProcess {
    /// [`Self::apply_exec_metadata`] for an exec that is `unsafe_exec`
    /// (see the module): the set-id bits and root's capabilities are
    /// honoured only as far as the caller already had them.
    pub fn apply_exec_metadata_guarded(
        &self,
        metadata: &Metadata,
        may_suid: bool,
        unsafe_exec: bool,
    ) -> bool {
        self.lock_creds_mut().apply_exec_ids_guarded(
            metadata.mode,
            metadata.uid as u32,
            metadata.gid as u32,
            may_suid,
            unsafe_exec,
        )
    }
}

impl LinuxProcessInner {
    /// `apply_exec_ids`, then the downgrade of the module when
    /// `unsafe_exec`. Returns `bprm->secureexec`, which the downgrade does
    /// not clear: Linux decides it on the ids the image asked for.
    pub(super) fn apply_exec_ids_guarded(
        &mut self,
        mode: u16,
        uid: u32,
        gid: u32,
        may_suid: bool,
        unsafe_exec: bool,
    ) -> bool {
        let old = self.credentials.clone();
        // `ns_capable(new->user_ns, CAP_SETUID)` is asked of the caller's
        // credentials (`current_cred()`), the ones before the exec.
        let may_setuid = old.own_capable(CAP_SETUID);
        let secure = self.apply_exec_ids(mode, uid, gid, may_suid);
        if !unsafe_exec {
            return secure;
        }
        let c = &self.credentials;
        let kept_group = c.egid == old.egid || old.groups.contains(&c.egid);
        let id_changed = c.euid != old.euid || !kept_group;
        let gained = c.caps.permitted & !old.caps.permitted != 0;
        if !(id_changed || gained) {
            return secure;
        }
        if !may_setuid || self.no_new_privs {
            self.credentials.euid = self.credentials.ruid;
            self.credentials.egid = self.credentials.rgid;
            self.follow_effective_ids();
            self.credentials.suid = self.credentials.euid;
            self.credentials.sgid = self.credentials.egid;
        }
        let caps = &mut self.credentials.caps;
        caps.permitted &= old.caps.permitted;
        caps.ambient &= caps.permitted;
        caps.effective &= caps.permitted;
        secure
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: u32 = 1000;

    fn user() -> LinuxProcessInner {
        let mut inner = LinuxProcessInner::default();
        let c = &mut inner.credentials;
        c.ruid = USER;
        c.set_euid(USER);
        c.suid = USER;
        c.rgid = USER;
        c.set_egid(USER);
        c.sgid = USER;
        c.groups = vec![USER].into();
        c.caps.permitted = 0;
        c.caps.effective = 0;
        inner
    }

    #[test]
    fn a_traced_user_running_a_set_user_id_root_program_stays_the_user() {
        let mut inner = user();
        assert!(inner.apply_exec_ids_guarded(0o4755, ROOT_UID, ROOT_UID, true, true));
        let c = &inner.credentials;
        assert_eq!([c.ruid, c.euid, c.suid, c.fsuid], [USER; 4]);
        assert_eq!(c.caps.permitted, 0);
        assert_eq!(c.caps.effective, 0);
    }

    #[test]
    fn a_set_group_id_program_gives_no_group_when_unsafe() {
        let mut inner = user();
        inner.apply_exec_ids_guarded(0o2755, ROOT_UID, 42, true, true);
        let c = &inner.credentials;
        assert_eq!([c.rgid, c.egid, c.sgid, c.fsgid], [USER; 4]);
    }

    #[test]
    fn an_untraced_user_still_becomes_root() {
        let mut inner = user();
        assert!(inner.apply_exec_ids_guarded(0o4755, ROOT_UID, ROOT_UID, true, false));
        assert_eq!(inner.credentials.euid, ROOT_UID);
        assert_ne!(inner.credentials.caps.effective, 0);
    }

    #[test]
    fn root_that_dropped_capabilities_gets_none_back_when_unsafe() {
        let mut inner = LinuxProcessInner::default();
        inner.credentials.caps.permitted = 1u64 << CAP_SETUID;
        inner.credentials.caps.effective = 1u64 << CAP_SETUID;
        inner.apply_exec_ids_guarded(0o755, ROOT_UID, ROOT_UID, true, true);
        let c = &inner.credentials;
        assert_eq!(c.euid, ROOT_UID);
        assert_eq!(c.caps.permitted, 1u64 << CAP_SETUID);
        assert_eq!(c.caps.effective, 1u64 << CAP_SETUID);
    }
}
