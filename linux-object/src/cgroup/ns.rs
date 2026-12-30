//! Cgroup namespaces: a number (`/proc/<pid>/ns/cgroup`) with a root in the
//! hierarchy and an owning user namespace. Paths in `/proc/<pid>/cgroup`,
//! `/proc/<pid>/mountinfo` and the root a `cgroup2` mount shows are taken
//! from the root of the namespace of whoever looks.

use super::{root, Cgroup};
use crate::process::{current_nsproxy, UserNamespace, CGROUP_INIT_INUM};
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use lock::Mutex;

struct Ns {
    root: Arc<Cgroup>,
    owner: Arc<UserNamespace>,
}

static TABLE: Mutex<BTreeMap<u64, Ns>> = Mutex::new(BTreeMap::new());

/// A new namespace numbered `inum`, owned by `owner`, rooted where the
/// caller is now (`copy_cgroup_ns`).
pub fn register(inum: u64, owner: &Arc<UserNamespace>) {
    let at = super::current_process()
        .and_then(|p| {
            use crate::process::ProcessExt;
            Some(p.try_linux()?.cgroup_link().cgroup())
        })
        .unwrap_or_else(root);
    TABLE.lock().insert(
        inum,
        Ns {
            root: at,
            owner: owner.clone(),
        },
    );
}

/// The root of namespace `inum`.
pub fn root_of(inum: u64) -> Arc<Cgroup> {
    if inum == CGROUP_INIT_INUM {
        return root();
    }
    TABLE
        .lock()
        .get(&inum)
        .map(|n| n.root.clone())
        .unwrap_or_else(root)
}

/// The user namespace owning namespace `inum`.
pub fn owner_of(inum: u64) -> Arc<UserNamespace> {
    if inum == CGROUP_INIT_INUM {
        return UserNamespace::initial();
    }
    TABLE
        .lock()
        .get(&inum)
        .map(|n| n.owner.clone())
        .unwrap_or_else(UserNamespace::initial)
}

/// The namespace of the caller (the initial one for a kernel thread).
pub fn current_inum() -> u64 {
    current_nsproxy().map_or(CGROUP_INIT_INUM, |n| n.cgroup)
}

/// The root of the caller's namespace.
pub fn current_root() -> Arc<Cgroup> {
    root_of(current_inum())
}
