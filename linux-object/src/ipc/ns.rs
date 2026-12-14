//! IPC namespaces (`CLONE_NEWIPC`): System V message queues, semaphore
//! sets and shared memory, and POSIX message queues, each namespace with
//! tables of its own. A namespace's objects go when it does, as Linux's
//! `free_ipcs` takes them on its last exit.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use lazy_static::lazy_static;

use super::{MsgQueue, PosixMq, SemArray, SemId, ShmGuard, ShmId};
use crate::process::UserNamespace;

/// `/proc/<pid>/ns/ipc` of the machine's namespace (`PROC_IPC_INIT_INO`).
pub const INIT_INUM: u64 = 0xEFFF_FFFF;

static NEXT_INUM: AtomicU64 = AtomicU64::new(0xF400_0000);

/// How many namespaces other than the machine's exist: while none does,
/// every table is the machine's and nobody's namespace is looked up.
static OTHERS: AtomicUsize = AtomicUsize::new(0);

lazy_static! {
    static ref INITIAL: Arc<IpcNamespace> =
        Arc::new(IpcNamespace::new(UserNamespace::initial(), INIT_INUM));
}

/// An IPC namespace: see the module.
pub struct IpcNamespace {
    user_ns: Arc<UserNamespace>,
    inum: u64,
    /// `msgget` ids to queues (strong: a queue lives until `IPC_RMID`).
    pub(super) msg_queues: lock::RwLock<BTreeMap<usize, Arc<MsgQueue>>>,
    /// The next `msgget` id; ids are never handed out twice.
    pub(super) next_msg_id: AtomicUsize,
    /// `shmget` keys to segments.
    pub(super) key2shm:
        kernel_hal::sync::RwLock<BTreeMap<u32, Weak<kernel_hal::sync::Mutex<ShmGuard>>>>,
    /// `shmget` ids to segments.
    pub(super) shmid2shm:
        kernel_hal::sync::RwLock<BTreeMap<ShmId, Arc<kernel_hal::sync::Mutex<ShmGuard>>>>,
    /// The next `shmget` id.
    pub(super) next_shmid: kernel_hal::sync::Mutex<ShmId>,
    /// `semget` keys to sets.
    pub(super) key2sem: kernel_hal::sync::RwLock<BTreeMap<u32, Weak<SemArray>>>,
    /// `semget` ids to sets.
    pub(super) semid2sem: kernel_hal::sync::RwLock<BTreeMap<SemId, Arc<SemArray>>>,
    /// The next `semget` id.
    pub(super) next_semid: kernel_hal::sync::Mutex<SemId>,
    /// POSIX message queue names (`mq_open`).
    pub(super) mq_names: lock::Mutex<BTreeMap<String, Arc<PosixMq>>>,
}

impl core::fmt::Debug for IpcNamespace {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "IpcNamespace({:#x})", self.inum)
    }
}

impl IpcNamespace {
    fn new(user_ns: Arc<UserNamespace>, inum: u64) -> Self {
        Self {
            user_ns,
            inum,
            msg_queues: lock::RwLock::new(BTreeMap::new()),
            next_msg_id: AtomicUsize::new(0),
            key2shm: kernel_hal::sync::RwLock::new(BTreeMap::new()),
            shmid2shm: kernel_hal::sync::RwLock::new(BTreeMap::new()),
            next_shmid: kernel_hal::sync::Mutex::new(1),
            key2sem: kernel_hal::sync::RwLock::new(BTreeMap::new()),
            semid2sem: kernel_hal::sync::RwLock::new(BTreeMap::new()),
            next_semid: kernel_hal::sync::Mutex::new(1),
            mq_names: lock::Mutex::new(BTreeMap::new()),
        }
    }

    /// The machine's.
    pub fn initial() -> Arc<Self> {
        INITIAL.clone()
    }

    /// Whether it is the machine's.
    pub fn is_initial(&self) -> bool {
        self.inum == INIT_INUM
    }

    /// Its number in `/proc/<pid>/ns/ipc`.
    pub fn inum(&self) -> u64 {
        self.inum
    }

    /// The user namespace it belongs to.
    pub fn user_ns(&self) -> &Arc<UserNamespace> {
        &self.user_ns
    }

    /// An empty one, belonging to `user_ns` (`create_ipc_ns`).
    pub fn new_empty(user_ns: Arc<UserNamespace>) -> Arc<Self> {
        OTHERS.fetch_add(1, Ordering::Relaxed);
        Arc::new(Self::new(
            user_ns,
            NEXT_INUM.fetch_add(1, Ordering::Relaxed),
        ))
    }
}

impl Drop for IpcNamespace {
    fn drop(&mut self) {
        if !self.is_initial() {
            OTHERS.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// The IPC namespace of the calling process: the machine's while there is
/// no other, and for a call that is not a process's.
pub(super) fn current() -> Arc<IpcNamespace> {
    if OTHERS.load(Ordering::Relaxed) == 0 {
        return IpcNamespace::initial();
    }
    crate::process::current_nsproxy().map_or_else(IpcNamespace::initial, |n| n.ipc)
}
