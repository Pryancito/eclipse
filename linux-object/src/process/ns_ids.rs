//! A process's ids as its user namespace sees them, and the ids it names in
//! a call as the kernel's (`from_kuid_munged`, `make_kuid`). Every id a
//! process holds is a kernel id ([`UserNamespace`]); the calls that show one
//! or take one translate here.

use super::*;

impl LinuxProcess {
    /// The user namespace it is in.
    pub fn user_ns(&self) -> Arc<UserNamespace> {
        self.inner.lock().credentials.user_ns.clone()
    }

    /// The kernel id `kid` as it sees it: the overflow id when its
    /// namespace does not map it.
    pub fn view_id(&self, kind: IdKind, kid: u32) -> u32 {
        if !self.in_own_user_ns() {
            return kid;
        }
        self.inner
            .lock()
            .credentials
            .user_ns
            .up_or_overflow(kind, kid)
    }

    /// The kernel id it names by `id`, `(uid_t)-1` passing through as "leave
    /// it". `EINVAL` when its namespace does not map `id`.
    pub fn id_down(&self, kind: IdKind, id: u32) -> LxResult<u32> {
        if id == NO_ID || !self.in_own_user_ns() {
            return Ok(id);
        }
        let creds = &self.inner.lock().credentials;
        creds.user_ns.down(kind, id).ok_or(LxError::EINVAL)
    }

    /// [`Self::id_down`] where an id the namespace does not map is
    /// `(uid_t)-1`, which `setfsuid` answers with the old id.
    pub fn id_down_or_none(&self, kind: IdKind, id: u32) -> u32 {
        self.id_down(kind, id).unwrap_or(NO_ID)
    }

    /// The id kernel id `kid` is in its user namespace (the overflow id
    /// when it has none there).
    pub fn id_up(&self, kind: IdKind, kid: u32) -> u32 {
        if !self.in_own_user_ns() {
            return kid;
        }
        self.inner
            .lock()
            .credentials
            .user_ns
            .up_or_overflow(kind, kid)
    }

    /// Whether it is in a user namespace other than the initial one.
    pub fn in_own_user_ns(&self) -> bool {
        self.own_user_ns.load(Ordering::Relaxed)
    }

    /// The owner and group of `meta` as it sees them (`stat`, `statx`).
    pub fn view_metadata(&self, meta: &mut rcore_fs::vfs::Metadata) {
        if !self.in_own_user_ns() {
            // An id an idmapped mount does not map shows as the overflow id.
            let invalid = crate::fs::idmap::INVALID_VFS_ID as usize;
            let overflow = super::OVERFLOW_ID as usize;
            if meta.uid == invalid {
                meta.uid = overflow;
            }
            if meta.gid == invalid {
                meta.gid = overflow;
            }
            return;
        }
        let ns = self.user_ns();
        meta.uid = ns.up_or_overflow(IdKind::Uid, meta.uid as u32) as usize;
        meta.gid = ns.up_or_overflow(IdKind::Gid, meta.gid as u32) as usize;
    }

    /// Move into the user namespace `ns` with the capability sets a new
    /// namespace gives its first process (`set_cred_user_ns`): every one
    /// permitted, effective and in the bounding set, none inheritable.
    /// Its ids stay the kernel ids they were.
    pub fn enter_user_ns(&self, ns: Arc<UserNamespace>) {
        let mut inner = self.lock_creds_mut();
        let c = &mut inner.credentials;
        c.caps = Capabilities {
            effective: CAP_FULL_SET,
            permitted: CAP_FULL_SET,
            inheritable: 0,
            bounding: CAP_FULL_SET,
            ambient: 0,
        };
        self.own_user_ns.store(!ns.is_initial(), Ordering::Relaxed);
        c.user_ns = ns;
        // `set_cred_user_ns`: `cred->securebits = SECUREBITS_DEFAULT`, so
        // KEEP_CAPS too.
        inner.keep_caps = false;
        inner.securebits = 0;
    }

    /// A user namespace under its own, owned by its effective ids
    /// (`create_user_ns`). `EPERM` for a process whose root is not its mount
    /// namespace's (one in a `chroot` could otherwise climb out of it with
    /// the capabilities it gets).
    pub fn new_user_ns(&self) -> LxResult<Arc<UserNamespace>> {
        if self.chrooted() {
            return Err(LxError::EPERM);
        }
        let c = &self.inner.lock().credentials;
        UserNamespace::new_child(&c.user_ns, c.euid, c.egid)
    }

    /// `current_chrooted()`: whether its root is not its mount namespace's.
    /// In the initial namespace the root is init's, which a root found late
    /// in the boot (`late_root`) moves with every process on the old one.
    pub(crate) fn chrooted(&self) -> bool {
        let root = self.root_inode();
        let ns = self.mnt_ns();
        if !ns.is_initial() {
            return !ns.is_root(&root);
        }
        let Some(init) = find_task(1).and_then(|p| p.try_linux().map(|lp| lp.root_inode())) else {
            // No init (the host tests): a root that is not the root of its
            // file system's tree is one a `chroot` made.
            let top = root.fs().root_inode();
            return match (root.metadata(), top.metadata()) {
                (Ok(a), Ok(b)) => a.inode != b.inode || a.dev != b.dev,
                _ => false,
            };
        };
        fn node(i: &Arc<dyn INode>) -> Option<&rcore_fs_mountfs::MNode> {
            (&**i as &dyn core::any::Any).downcast_ref::<rcore_fs_mountfs::MNode>()
        }
        match (node(&root), node(&init)) {
            (Some(a), Some(b)) => !a.same_node(b),
            _ => !Arc::ptr_eq(&root, &init),
        }
    }

    /// The PID namespace it is in.
    pub fn pid_ns(&self) -> &Arc<PidNamespace> {
        self.pid.ns()
    }

    /// The PID namespace its next children go into.
    pub fn pid_ns_for_children(&self) -> Arc<PidNamespace> {
        self.pid_ns_for_children
            .read()
            .clone()
            .unwrap_or_else(|| self.pid_ns().clone())
    }

    /// Send its next children into `ns`, one at or under its own
    /// (`setns(CLONE_NEWPID)`); `EINVAL` for any other.
    pub fn set_pid_ns_for_children(&self, ns: Arc<PidNamespace>) -> LxResult<()> {
        if !self.pid_ns().is_ancestor_of(&ns) {
            return Err(LxError::EINVAL);
        }
        let own = Arc::ptr_eq(&ns, self.pid_ns());
        *self.pid_ns_for_children.write() = (!own).then_some(ns);
        Ok(())
    }

    /// Send its next children into a new PID namespace under its own
    /// (`unshare(CLONE_NEWPID)`), belonging to its user namespace. `EINVAL`
    /// once it has done so (Linux allows only one, until it has a child).
    pub fn unshare_pid_ns(&self) -> LxResult<()> {
        let mut next = self.pid_ns_for_children.write();
        if next.is_some() {
            return Err(LxError::EINVAL);
        }
        *next = Some(PidNamespace::new_child(self.pid_ns(), self.user_ns())?);
        Ok(())
    }

    /// The number the process or thread `koid` has as this process sees it
    /// (`task_pid_vnr`): `0` for one outside its namespace.
    pub fn pid_vnr(&self, koid: KoID) -> usize {
        let ns = self.pid_ns();
        if ns.is_initial() {
            return koid as usize;
        }
        ns.number_of(koid).unwrap_or(0) as usize
    }

    /// The process or thread this process names `nr` (`find_vpid`).
    pub fn find_vpid(&self, nr: u32) -> Option<KoID> {
        self.pid_ns().koid_of(nr)
    }
}
