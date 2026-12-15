//! The bound AF_UNIX names (pathname and abstract) that `connect` and
//! `sendto` find sockets by, and who bound each.
//!
//! There used to be one cap of 1024 names for the whole machine. One user
//! could take all of them, and from then on every `bind` anybody made --
//! the compositor's, D-Bus's, systemd's -- failed. Linux has no such table
//! to fill: a name lives in the filesystem or in the abstract namespace and
//! costs its owner a socket, which `RLIMIT_NOFILE` and the memory cgroup
//! bound. The cap that stands in for those here is per user: an
//! unprivileged uid may hold [`MAX_BOUND_PER_UID`] names, a caller with
//! `CAP_SYS_ADMIN` (and the kernel itself) [`MAX_BOUND_PRIVILEGED`].

use super::UnixSocketState;
use crate::error::{LxError, LxResult};
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use hashbrown::HashMap;
use lazy_static::lazy_static;
use lock::Mutex;

/// Names one unprivileged user may have bound at once.
pub const MAX_BOUND_PER_UID: usize = 1024;

/// Names a `CAP_SYS_ADMIN` caller's user may have bound at once: still a
/// bound on the kernel heap, far past what any system service binds.
pub const MAX_BOUND_PRIVILEGED: usize = 65536;

/// Who binds a name, as the cap counts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BindOwner {
    /// The binder's effective uid: the user the name is counted to.
    pub uid: u32,
    /// `CAP_SYS_ADMIN`: the larger cap.
    pub privileged: bool,
}

impl BindOwner {
    /// A name the kernel registers itself.
    pub const KERNEL: Self = Self {
        uid: 0,
        privileged: true,
    };

    fn cap(&self) -> usize {
        if self.privileged {
            MAX_BOUND_PRIVILEGED
        } else {
            MAX_BOUND_PER_UID
        }
    }
}

struct Bound {
    sock: Weak<UnixSocketState>,
    uid: u32,
    /// The filesystem node `bind` made for the name, `(dev, inode)`.
    node: Option<(usize, usize)>,
}

/// Every bound name, and how many each user holds. The two change together
/// and only through [`Registry::insert`] and [`Registry::remove`].
#[derive(Default)]
pub(super) struct Registry {
    names: HashMap<String, Bound>,
    per_uid: HashMap<u32, usize>,
    /// The size at which the next `insert` sweeps dead names out: twice
    /// what was left after the last sweep, so the sweeps cost O(1) a bind.
    purge_at: usize,
}

/// The smallest table [`Registry::insert`] sweeps.
const PURGE_FLOOR: usize = 64;

lazy_static! {
    /// Taken before any socket's own lock, never after one.
    pub(super) static ref REGISTRY: Mutex<Registry> = Mutex::new(Registry::default());
}

impl Registry {
    /// Bind `path` to `sock` for `owner`: `EADDRINUSE` when a live socket
    /// has it, `ENOMEM` when `owner`'s user holds its cap of names.
    pub(super) fn insert(
        &mut self,
        path: String,
        sock: &Arc<UnixSocketState>,
        owner: BindOwner,
    ) -> LxResult<()> {
        // A dead name never answers (`get` upgrades), so nothing has to be
        // swept before a lookup; a bind sweeps only what is in its way, and
        // the whole table only when it has doubled or a cap is in the way.
        // Every lookup used to walk the whole table, several per `connect`.
        if let Some(bound) = self.names.get(&path) {
            if bound.sock.strong_count() > 0 {
                return Err(LxError::EADDRINUSE);
            }
            self.remove(&path);
        }
        let held = |me: &Self| me.per_uid.get(&owner.uid).copied().unwrap_or(0);
        if held(self) >= owner.cap() {
            // Some of them may be dead and not unbound yet.
            self.purge_dead();
            if held(self) >= owner.cap() {
                return Err(LxError::ENOMEM);
            }
        }
        if self.names.len() >= self.purge_at {
            self.purge_dead();
            self.purge_at = (self.names.len() * 2).max(PURGE_FLOOR);
        }
        self.names.insert(
            path,
            Bound {
                sock: Arc::downgrade(sock),
                uid: owner.uid,
                node: None,
            },
        );
        *self.per_uid.entry(owner.uid).or_insert(0) += 1;
        Ok(())
    }

    /// Unbind `path`, giving its user's place back.
    pub(super) fn remove(&mut self, path: &str) {
        if let Some(bound) = self.names.remove(path) {
            self.release(bound.uid);
        }
    }

    fn release(&mut self, uid: u32) {
        if let Some(n) = self.per_uid.get_mut(&uid) {
            *n -= 1;
            if *n == 0 {
                self.per_uid.remove(&uid);
            }
        }
    }

    /// Forget the names whose sockets are gone. Their `Drop` unbinds them,
    /// so this only finds the ones in the middle of it.
    fn purge_dead(&mut self) {
        let mut freed: alloc::vec::Vec<u32> = alloc::vec::Vec::new();
        self.names.retain(|_, b| {
            let live = b.sock.strong_count() > 0;
            if !live {
                freed.push(b.uid);
            }
            live
        });
        for uid in freed {
            self.release(uid);
        }
    }

    /// The socket bound at `path`, if it is alive. A dead entry stays for
    /// `purge_dead`, and never answers.
    pub(super) fn get(&self, path: &str) -> Option<Arc<UnixSocketState>> {
        self.names.get(path).and_then(|b| b.sock.upgrade())
    }

    /// Record the filesystem node `bind` made for `path`.
    pub(super) fn set_node(&mut self, path: &str, node: Option<(usize, usize)>) {
        if let Some(bound) = self.names.get_mut(path) {
            bound.node = node;
        }
    }

    /// The live socket whose node is `node`, with the name it was bound
    /// by: how a `connect` through another path to the same node (a bind
    /// mount, another mount namespace's view, a hard link) reaches it, as
    /// Linux finds a socket by its inode and not by the name. A walk of
    /// the table, taken only when the name itself is not bound.
    pub(super) fn by_node(&self, node: (usize, usize)) -> Option<(String, Arc<UnixSocketState>)> {
        self.names.iter().find_map(|(path, b)| {
            (b.node == Some(node))
                .then(|| b.sock.upgrade())
                .flatten()
                .map(|sock| (path.clone(), sock))
        })
    }

    /// Whether the socket at `path` is gone (or nothing is bound there).
    pub(super) fn is_dead(&self, path: &str) -> bool {
        self.names
            .get(path)
            .is_none_or(|b| b.sock.strong_count() == 0)
    }

    /// Each live name with its socket's strong count and the socket.
    pub(super) fn live(&self) -> impl Iterator<Item = (&String, usize, Arc<UnixSocketState>)> {
        self.names.iter().filter_map(|(path, b)| {
            b.sock
                .upgrade()
                .map(|sock| (path, b.sock.strong_count(), sock))
        })
    }

    /// How many names the table holds, dead ones included.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.names.len()
    }

    /// How many names `uid` holds.
    #[cfg(test)]
    pub(super) fn held_by(&self, uid: u32) -> usize {
        self.per_uid.get(&uid).copied().unwrap_or(0)
    }
}
