//! `CLONE_FS`: processes that share the root, the working directory and the
//! umask (Linux's `fs_struct`).
//!
//! The three stay in each process, where every path walk reads them without
//! a lock more: they are what the hot paths of this kernel ask (the root on
//! every lookup, the working directory on every relative one). What sharing
//! takes is that a CHANGE reaches every process of the group, and changes
//! are three system calls: `chdir`/`fchdir`, `chroot` and `umask`. Those go
//! through the `*_shared` methods here, which make the change in each member
//! under the group's lock, so two members changing at once leave all of
//! them agreeing on the last one.
//!
//! A member leaves with `unshare(CLONE_FS)`, and with a mount namespace of
//! its own (`unshare(CLONE_NEWNS)` takes `CLONE_FS` with it in Linux too);
//! an ended one drops out at the next change.

use super::*;

/// The processes of one `CLONE_FS` group, this one among them.
type Group = Arc<Mutex<Vec<Weak<Process>>>>;

/// [`LinuxProcess`]'s place in a group, `None` while it has the three to
/// itself.
#[derive(Default)]
/// A bare spin lock: `umask` and every `chdir` look at it, and it only
/// guards an `Arc`.
pub(crate) struct FsPeers(spin::Mutex<Option<Group>>);

impl LinuxProcess {
    /// `clone(CLONE_FS)`: `child` shares `parent`'s root, working directory
    /// and umask from now on. Its own are the copies `fork` gave it, which
    /// are the same.
    pub fn join_fs_of(parent: &Arc<Process>, child: &Arc<Process>) {
        let group = {
            let mut slot = parent.linux().fs_peers.0.lock();
            slot.get_or_insert_with(|| Arc::new(Mutex::new(vec![Arc::downgrade(parent)])))
                .clone()
        };
        group.lock().push(Arc::downgrade(child));
        *child.linux().fs_peers.0.lock() = Some(group);
    }

    /// `unshare(CLONE_FS)`: the three are this process's own again.
    pub fn leave_fs_group(&self) {
        let Some(group) = self.fs_peers.0.lock().take() else {
            return;
        };
        group
            .lock()
            .retain(|w| w.upgrade().is_some_and(|p| !core::ptr::eq(p.linux(), self)));
    }

    /// Whether another live process shares this one's `fs_struct`.
    pub fn shares_fs(&self) -> bool {
        let group = self.fs_peers.0.lock().clone();
        group.is_some_and(|g| {
            g.lock()
                .iter()
                .filter_map(Weak::upgrade)
                .any(|p| !p.has_exited() && !core::ptr::eq(p.linux(), self))
        })
    }

    /// Run `change` on this process and every other member of its group,
    /// under the group's lock.
    fn in_fs_group(&self, change: impl Fn(&LinuxProcess)) {
        let group = self.fs_peers.0.lock().clone();
        let Some(group) = group else {
            change(self);
            return;
        };
        let mut members = group.lock();
        members.retain(|w| w.upgrade().is_some_and(|p| !p.has_exited()));
        let mut me_too = true;
        for member in members.iter().filter_map(Weak::upgrade) {
            let linux = member.linux();
            me_too &= !core::ptr::eq(linux, self);
            change(linux);
        }
        if me_too {
            change(self);
        }
    }

    /// [`Self::enter_directory`] for the whole group: `chdir`, `fchdir`.
    pub fn enter_directory_shared(&self, dir: Arc<dyn INode>, path: &str) {
        self.in_fs_group(|p| p.enter_directory(dir.clone(), path));
    }

    /// `chroot` for the whole group: the new root, and `/` for a member
    /// whose working directory is the call's `path` (or every one, for `.`).
    pub fn set_root_inode_shared(&self, root: Arc<dyn INode>, path: &str) {
        self.in_fs_group(|p| {
            p.set_root_inode(root.clone());
            if path == "." || p.current_working_directory() == path {
                p.change_directory("/");
            }
        });
    }

    /// `umask` for the whole group; answers this process's old mask.
    pub fn set_umask_shared(&self, mask: u16) -> u16 {
        // Alone (the usual case): one lock, as before CLONE_FS.
        if self.fs_peers.0.lock().is_none() {
            return self.set_umask(mask);
        }
        let old = self.umask();
        self.in_fs_group(|p| {
            p.set_umask(mask);
        });
        old
    }
}
