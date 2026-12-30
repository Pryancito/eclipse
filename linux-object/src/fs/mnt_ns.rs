//! Mount namespaces (`CLONE_NEWNS`, `unshare(CLONE_NEWNS)`, `pivot_root`).
//!
//! A mount namespace is a tree of mounts and the table that names them. The
//! machine has one at boot, the **initial** one: the tree under
//! [`mount_ops::vfs_root`] and the kernel's own [`MOUNT_TABLE`], which every
//! mount the kernel, init and the served filesystems make goes on. A process
//! that asks for a namespace of its own gets a copy of its parent's: the same
//! filesystems, mounted at the same places, in mounts of its own
//! ([`MountFS::copy_tree_with`]). From then on a mount, an unmount, a remount
//! or a `pivot_root` in it changes its tree and its table and nobody else's,
//! which is what lets bubblewrap (Flatpak, Steam's pressure-vessel) build a
//! root out of bind mounts without the rest of the machine seeing any of it.
//!
//! What is not here yet, and what it means:
//!
//! * Propagation is in [`super::propagation`]: every mount is private until
//!   it is made shared, and a copy of a shared one is its peer.
//! * Filesystems served by a process (FAT, NFS, served btrfs and EclipseFS)
//!   are mounted in the initial namespace only: their mount helper is a
//!   process of its own, in its own namespace. In another one they are
//!   `EPERM`.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use kernel_hal::sync::RwLock;
use lazy_static::lazy_static;
use lock::Mutex;
use rcore_fs::vfs::FileSystem;
use rcore_fs_mountfs::{MNode, TreeCopy};

use super::mount_state::MountState;
use super::{flagged_fs, mount_ops, mountinfo, MountEntry, MOUNT_TABLE};
use crate::error::{LxError, LxResult};
use crate::process::UserNamespace;

/// The inode number `/proc/<pid>/ns/mnt` names the initial namespace by:
/// the one a Linux boot gives it (`4026531841`; the mount namespace has no
/// fixed `PROC_*_INIT_INO`).
pub const INIT_INUM: u64 = 0xF000_0001;

/// The next number a namespace is named by. Linux takes them from the proc
/// inode allocator, which starts above the fixed ones.
static NEXT_INUM: AtomicU64 = AtomicU64::new(0xF000_0100);

/// A mount namespace: see the module.
pub struct MountNamespace {
    inum: u64,
    /// The user namespace it belongs to: whoever holds `CAP_SYS_ADMIN` over
    /// it may mount and unmount in it (`mnt_ns->user_ns`).
    user_ns: Arc<UserNamespace>,
    /// `None` for the initial namespace, whose tree and table are the
    /// kernel's ([`mount_ops::vfs_root`], [`MOUNT_TABLE`]).
    own: Option<Own>,
    /// For an anonymous one ([`Self::anonymous`]): the namespace of whoever
    /// made it, the only one that may copy from it or put it somewhere
    /// (`is_mounted`, `check_mnt` of its `mnt_ns->seq_origin`).
    origin: Option<Weak<MountNamespace>>,
}

/// The tree and table of a namespace that is not the initial one.
struct Own {
    /// The root of its root mount, which `pivot_root` moves.
    root: RwLock<Arc<MNode>>,
    table: Mutex<Vec<MountEntry>>,
}

lazy_static! {
    static ref INITIAL: Arc<MountNamespace> = Arc::new(MountNamespace {
        inum: INIT_INUM,
        user_ns: UserNamespace::initial(),
        own: None,
        origin: None,
    });
    /// Every namespace but the initial one that may still be alive: where a
    /// mount propagates to (see [`super::propagation`]).
    static ref OTHERS: Mutex<Vec<Weak<MountNamespace>>> = Mutex::new(Vec::new());
}

/// Every mount namespace alive, the initial one first.
pub(crate) fn all() -> Vec<Arc<MountNamespace>> {
    let mut out = Vec::new();
    out.push(MountNamespace::initial());
    let mut others = OTHERS.lock();
    others.retain(|w| match w.upgrade() {
        Some(ns) => {
            out.push(ns);
            true
        }
        None => false,
    });
    out
}

impl MountNamespace {
    /// The namespace the machine boots with.
    pub fn initial() -> Arc<Self> {
        INITIAL.clone()
    }

    /// Whether this is the namespace the machine boots with.
    pub fn is_initial(&self) -> bool {
        self.own.is_none()
    }

    /// The user namespace it belongs to.
    pub fn user_ns(&self) -> &Arc<UserNamespace> {
        &self.user_ns
    }

    /// The number `/proc/<pid>/ns/mnt` names it by: two processes in one
    /// namespace read the same link.
    pub fn inum(&self) -> u64 {
        self.inum
    }

    /// The root of its root mount, where its absolute paths start.
    pub(crate) fn root(&self) -> Option<Arc<MNode>> {
        match &self.own {
            None => mount_ops::vfs_root(),
            Some(own) => Some(own.root.read().clone()),
        }
    }

    /// Whether `inode` is its root (`current_chrooted()` asks the
    /// opposite). A root that is not a mount tree's (tests) counts as its.
    pub(crate) fn is_root(&self, inode: &Arc<dyn rcore_fs::vfs::INode>) -> bool {
        let node = (&**inode as &dyn core::any::Any).downcast_ref::<MNode>();
        match (node, self.root()) {
            (Some(node), Some(root)) => node.same_node(&root),
            _ => true,
        }
    }

    /// Make `root` the root of its root mount (`pivot_root`). The initial
    /// namespace's root is the kernel's and is not moved this way.
    pub(crate) fn set_root(&self, root: Arc<MNode>) -> LxResult<()> {
        match &self.own {
            None => Err(LxError::EINVAL),
            Some(own) => {
                *own.root.write() = root;
                Ok(())
            }
        }
    }

    /// The table that names its mounts.
    pub(super) fn table(&self) -> &Mutex<Vec<MountEntry>> {
        match &self.own {
            None => &MOUNT_TABLE,
            Some(own) => &own.table,
        }
    }

    /// An empty namespace of `user_ns` that no process is in and nobody
    /// finds: a directory of nothing for a mount to be made on, and taken
    /// away from again ([`mount_ops::build_detached`]). What `fsmount(2)`
    /// makes lives in one like it (Linux's anonymous namespace) until
    /// `move_mount` puts it somewhere.
    pub(crate) fn anonymous(
        user_ns: Arc<UserNamespace>,
        origin: &Arc<MountNamespace>,
    ) -> Arc<Self> {
        let base = rcore_fs_mountfs::MountFS::new(rcore_fs_ramfs::RamFS::new());
        Arc::new(MountNamespace {
            inum: NEXT_INUM.fetch_add(1, Ordering::Relaxed),
            user_ns,
            own: Some(Own {
                root: RwLock::new(base.mountpoint_root_inode()),
                table: Mutex::new(Vec::new()),
            }),
            origin: Some(Arc::downgrade(origin)),
        })
    }

    /// Whether it is an anonymous one: a tree nobody is in, of a mount
    /// made or copied and not put anywhere yet.
    pub fn is_anonymous(&self) -> bool {
        self.origin.is_some()
    }

    /// The namespace an anonymous one was made from, while it lives.
    pub(crate) fn origin(&self) -> Option<Arc<MountNamespace>> {
        self.origin.as_ref()?.upgrade()
    }

    /// A namespace of its own with a copy of this one's mounts, as
    /// `copy_mnt_ns` makes it, and how a node of this one's tree is found in
    /// the copy ([`TreeCopy::translate`]): the root and working directory of
    /// the process that asked are moved over by it.
    ///
    /// `from` is a node of the tree being copied, the caller's root: the
    /// whole tree it is in is copied, from its root mount down.
    ///
    /// The copy belongs to `user_ns`. Where that is not this one's (a
    /// `clone(CLONE_NEWUSER | CLONE_NEWNS)`), the copy is less privileged
    /// and its mounts are locked as they are (`lock_mnt_tree`): every flag
    /// they have stays, and every one but the root goes only with its
    /// parent.
    pub fn copy(&self, from: &MNode, user_ns: Arc<UserNamespace>) -> LxResult<NsCopy> {
        let mut states: Vec<(Arc<MountState>, Arc<MountState>)> = Vec::new();
        let (top, map) = from
            .vfs()
            .top()
            .copy_tree_with(
                &mut |fs: &Arc<dyn FileSystem>| {
                    super::mount_ops::note_mounted_again(fs);
                    match flagged_fs::copy_with_own_state(fs) {
                        Some((copy, old, new)) => {
                            states.push((old, new));
                            copy
                        }
                        None => fs.clone(),
                    }
                },
            );
        // The namespace's root in the copy; the copy's top where the
        // namespace's root is in another tree than `from` (only a test's
        // processes, each with a tree of its own, are like that).
        let new_root = self
            .root()
            .and_then(|root| map.translate(&root))
            .unwrap_or_else(|| top.mountpoint_root_inode());
        let table = copy_table(&self.table().lock(), &states);
        if !Arc::ptr_eq(&user_ns, &self.user_ns) {
            lock_table(&table);
        }
        let ns = Arc::new(MountNamespace {
            inum: NEXT_INUM.fetch_add(1, Ordering::Relaxed),
            user_ns,
            own: Some(Own {
                root: RwLock::new(new_root),
                table: Mutex::new(table),
            }),
            origin: None,
        });
        OTHERS.lock().push(Arc::downgrade(&ns));
        Ok(NsCopy { ns, map })
    }
}

impl Drop for MountNamespace {
    /// The last process in it is gone (`put_mnt_ns`): its mounts go, and
    /// with them what they held, such as a network namespace bound to a
    /// file in it (`ip netns exec` copies `/run/netns`).
    fn drop(&mut self) {
        if let Some(own) = &self.own {
            own.table.lock().clear();
            own.root.read().vfs().top().dismantle();
        }
    }
}

/// A copy of a namespace that no process is in yet, and how the nodes of the
/// one it was copied from are found in it: what a process moves into
/// ([`crate::process::LinuxProcess::enter_mnt_ns`]). Made before a
/// `clone(CLONE_NEWNS)` forks, so the child is in it before it runs.
pub struct NsCopy {
    pub(crate) ns: Arc<MountNamespace>,
    pub(crate) map: TreeCopy,
}

impl NsCopy {
    /// The copy itself, for a process to join whole
    /// ([`crate::process::LinuxProcess::join_mnt_ns`]).
    pub fn into_namespace(self) -> Arc<MountNamespace> {
        self.ns
    }
}

/// The table of a copied namespace: every line again, with a number of its
/// own (Linux's copies are new mounts, with new ids) and hung from the copy
/// of the mount it hung from, and with the copy's state where the mount was
/// copied with one (`states`, old to new). A line with no mount under it gets
/// a state of its own too, so that a remount of it in one namespace is not
/// one in the other.
fn copy_table(
    old: &[MountEntry],
    states: &[(Arc<MountState>, Arc<MountState>)],
) -> Vec<MountEntry> {
    let ids: Vec<(usize, usize)> = old.iter().map(|m| (m.id, mountinfo::next_id())).collect();
    let new_id = |id: usize| {
        ids.iter()
            .find(|(old, _)| *old == id)
            .map_or(id, |(_, new)| *new)
    };
    old.iter()
        .map(|m| {
            let state = states
                .iter()
                .find(|(from, _)| Arc::ptr_eq(from, &m.state))
                .map(|(_, to)| to.clone())
                .unwrap_or_else(|| Arc::new(m.state.duplicate()));
            MountEntry {
                id: new_id(m.id),
                parent: new_id(m.parent),
                state,
                ..m.clone()
            }
        })
        .collect()
}

/// Lock every mount of a copy into a less privileged namespace, the root
/// mount (every one stacked at `/`) but for `LOCKED`.
fn lock_table(table: &[MountEntry]) {
    for m in table {
        m.state.lock();
    }
    for m in table.iter().filter(|m| m.target == "/") {
        m.state.unlock_mount();
    }
}

/// The namespace of the process making this call, or the initial one where
/// there is none (the kernel's own threads, boot).
pub(crate) fn current() -> Arc<MountNamespace> {
    use crate::process::ProcessExt;
    kernel_hal::thread::get_current_thread()
        .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
        .and_then(|t| t.proc().try_linux().map(|p| p.mnt_ns()))
        .unwrap_or_else(MountNamespace::initial)
}

#[cfg(test)]
mod tests;
