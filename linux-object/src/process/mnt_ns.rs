//! Which mount namespace a process is in, and moving it into a copy of one
//! (`unshare(CLONE_NEWNS)`, `clone(CLONE_NEWNS)`).

use super::*;

impl LinuxProcess {
    /// The mount namespace this process is in.
    pub fn mnt_ns(&self) -> Arc<crate::fs::MountNamespace> {
        self.mnt_ns.read().clone()
    }

    /// Whether its paths walk a mount namespace other than the initial one,
    /// where the kernel's fast paths to `/proc`, `/sys` and `/dev` do not lead
    /// to what its own tree has there.
    pub(crate) fn in_own_mnt_ns(&self) -> bool {
        !self.mnt_ns.read().is_initial()
    }

    /// Move into a mount namespace of its own, a copy of the one it is in
    /// (`unshare(CLONE_NEWNS)`).
    pub fn unshare_mnt_ns(&self) -> crate::error::LxResult<()> {
        let copy = self.copy_mnt_ns(self.user_ns())?;
        self.enter_mnt_ns(copy);
        Ok(())
    }

    /// A copy of the mount namespace it is in, for itself or for a child
    /// (`clone(CLONE_NEWNS)`), belonging to the user namespace `user_ns`.
    pub fn copy_mnt_ns(
        &self,
        user_ns: Arc<super::UserNamespace>,
    ) -> crate::error::LxResult<crate::fs::NsCopy> {
        let root = self.root_inode();
        let node = (&*root as &dyn core::any::Any)
            .downcast_ref::<rcore_fs_mountfs::MNode>()
            .ok_or(crate::error::LxError::EINVAL)?;
        self.mnt_ns().copy(node, user_ns)
    }

    /// Move into `copy`, a copy of the namespace it is in (or of its
    /// parent's, for the child of a `clone(CLONE_NEWNS)`): its root and
    /// working directory are the same directories, in the copy.
    pub fn enter_mnt_ns(&self, copy: crate::fs::NsCopy) {
        let crate::fs::NsCopy { ns, map } = copy;
        let moved = |inode: &Arc<dyn INode>| {
            (&**inode as &dyn core::any::Any)
                .downcast_ref::<rcore_fs_mountfs::MNode>()
                .and_then(|node| map.translate(node))
                .map(|node| node as Arc<dyn INode>)
        };
        if let Some(root) = moved(&self.root_inode()) {
            self.set_root_inode(root);
        }
        if let Ok((dir, path)) = self.working_directory() {
            if let Some(dir) = moved(&dir) {
                self.enter_directory(dir, &path);
            }
        }
        *self.mnt_ns.write() = ns;
        crate::fs::dcache_invalidate();
    }

    /// Move into the mount namespace `ns`, another process's
    /// (`setns(CLONE_NEWNS)`): its root and working directory are the
    /// namespace's root.
    pub fn join_mnt_ns(&self, ns: Arc<crate::fs::MountNamespace>) -> crate::error::LxResult<()> {
        let root: Arc<dyn INode> = match ns.root() {
            Some(root) => root,
            // The machine's namespace keeps no root of its own: init's is.
            None => find_task(1)
                .and_then(|p| p.try_linux().map(|lp| lp.root_inode()))
                .ok_or(crate::error::LxError::EINVAL)?,
        };
        self.set_root_inode(root.clone());
        self.enter_directory(root, "/");
        *self.mnt_ns.write() = ns;
        crate::fs::dcache_invalidate();
        Ok(())
    }
}
