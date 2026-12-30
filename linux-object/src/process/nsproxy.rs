//! The UTS, IPC and cgroup namespaces a process is in (the rest of Linux's
//! `nsproxy`: the mount, PID and user namespaces have places of their own).
//!
//! A cgroup namespace is only its number here: there is no cgroup
//! hierarchy for it to put a root in. bubblewrap's `--unshare-all` asks for
//! one wherever `/proc/self/ns/cgroup` exists.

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
}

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
        }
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
                NEXT_CGROUP_INUM.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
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
        }
    }
}

impl LinuxProcess {
    /// Its UTS and IPC namespaces.
    pub fn nsproxy(&self) -> NsProxy {
        self.nsproxy.read().clone()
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
    Some(thread_nsproxy(&thread)?)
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
