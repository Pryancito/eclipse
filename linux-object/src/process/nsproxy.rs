//! The UTS, IPC and cgroup namespaces a process is in (the rest of Linux's
//! `nsproxy`: the mount, PID and user namespaces have places of their own).
//!
//! A cgroup namespace is its number here; its root and owner are kept by
//! [`crate::cgroup::ns`].

use super::*;
use crate::ipc::IpcNamespace;
use crate::uname::UtsNamespace;

/// A process's UTS and IPC namespaces.
#[derive(Clone, Debug)]
pub struct NsProxy {
    pub uts: Arc<UtsNamespace>,
    pub ipc: Arc<IpcNamespace>,
    /// `/proc/<pid>/ns/cgroup`.
    pub cgroup: u64,
    /// `/proc/<pid>/ns/net`: where its sockets are.
    pub net: Arc<crate::net::netns::NetNamespace>,
    /// `/proc/<pid>/ns/time`: where its monotonic and boot clocks are read
    /// ([`TimeNamespace`]).
    pub time: Arc<TimeNamespace>,
    /// `/proc/<pid>/ns/time_for_children`: the one its children are made
    /// in, which `unshare(CLONE_NEWTIME)` changes and not its own, and whose
    /// offsets `/proc/<pid>/timens_offsets` sets.
    pub time_for_children: Arc<TimeNamespace>,
}

use super::time_ns::TimeNamespace;

/// `/proc/<pid>/ns/cgroup` of the machine's (`CGROUP_NS_INIT_INO`).
pub const CGROUP_INIT_INUM: u64 = 0xEFFF_FFFB;

static NEXT_CGROUP_INUM: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0xF500_0000);

impl NsProxy {
    /// The machine's.
    pub fn initial() -> Self {
        Self {
            uts: UtsNamespace::initial(),
            ipc: IpcNamespace::initial(),
            cgroup: CGROUP_INIT_INUM,
            net: crate::net::netns::NetNamespace::initial(),
            time: TimeNamespace::initial(),
            time_for_children: TimeNamespace::initial(),
        }
    }

    /// This set with a new time namespace for its children, owned by
    /// `user_ns` and starting from the offsets of the one for its children
    /// now (`copy_time_ns`): `unshare` and `clone3` with `CLONE_NEWTIME`.
    pub fn with_new_time_for_children(&self, user_ns: &Arc<UserNamespace>) -> Self {
        Self {
            time_for_children: TimeNamespace::new_from(&self.time_for_children, user_ns.clone()),
            ..self.clone()
        }
    }

    /// What a child made from this set is in (`copy_namespaces`,
    /// `timens_on_fork`): the time namespace for children becomes its own,
    /// whose offsets are then set for good. Not for a child that shares
    /// the parent's memory (`CLONE_VM`): its vDSO is the parent's, so it
    /// stays where the parent is.
    pub fn forked(&self, shares_memory: bool) -> Self {
        if shares_memory || Arc::ptr_eq(&self.time, &self.time_for_children) {
            return self.clone();
        }
        self.time_for_children.freeze();
        Self {
            time: self.time_for_children.clone(),
            ..self.clone()
        }
    }

    /// Whether this set reads the machine's monotonic and boot clocks.
    pub fn time_is_initial(&self) -> bool {
        self.time.is_initial()
    }

    /// This set, with a copy of its UTS namespace (`new_uts`), an empty
    /// IPC namespace (`new_ipc`) and a new cgroup namespace (`new_cgroup`)
    /// where asked, belonging to `user_ns` (`create_new_namespaces`).
    pub fn copied(
        &self,
        (new_uts, new_ipc, new_cgroup, new_net): (bool, bool, bool, bool),
        user_ns: &Arc<UserNamespace>,
    ) -> Self {
        Self {
            net: if new_net {
                crate::net::netns::NetNamespace::new(user_ns.clone())
            } else {
                self.net.clone()
            },
            cgroup: if new_cgroup {
                let inum = NEXT_CGROUP_INUM.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                crate::cgroup::ns::register(inum, user_ns);
                inum
            } else {
                self.cgroup
            },
            uts: if new_uts {
                self.uts.copy(user_ns.clone())
            } else {
                self.uts.clone()
            },
            ipc: if new_ipc {
                IpcNamespace::new_empty(user_ns.clone())
            } else {
                self.ipc.clone()
            },
            time: self.time.clone(),
            time_for_children: self.time_for_children.clone(),
        }
    }
}

impl LinuxProcess {
    /// Its UTS and IPC namespaces.
    pub fn nsproxy(&self) -> NsProxy {
        self.nsproxy.read().clone()
    }

    /// Where it is in the cgroup hierarchy.
    pub fn cgroup_link(&self) -> &crate::cgroup::Link {
        &self.cgroup
    }

    /// Move it into `ns` (`switch_task_namespaces`).
    pub fn set_nsproxy(&self, ns: NsProxy) {
        *self.nsproxy.write() = ns;
    }
}

/// The namespaces of the process making this call, if a process is.
pub fn current_nsproxy() -> Option<NsProxy> {
    let thread = kernel_hal::thread::get_current_thread()?
        .downcast::<Thread>()
        .ok()?;
    thread_nsproxy(&thread)
}

/// The namespaces `thread` is in: its own, if it unshared them alone, or
/// its process's.
pub fn thread_nsproxy(thread: &Thread) -> Option<NsProxy> {
    use crate::thread::ThreadExt;
    if let Some(ns) = thread.try_lock_linux().and_then(|t| t.nsproxy.clone()) {
        return Some(ns);
    }
    Some(thread.proc().try_linux()?.nsproxy())
}
