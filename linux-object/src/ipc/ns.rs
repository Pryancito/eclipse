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
    /// Its limits, `kernel.{msg,shm}*` (`/proc/sys/kernel`).
    pub limits: IpcLimits,
}

/// The System V limits of one IPC namespace, which `ipc/ipc_sysctl.c` keeps
/// in `struct ipc_namespace` and `/proc/sys/kernel/{msgmax,msgmnb,msgmni,
/// shmmax,shmall,shmmni}` set for the namespace of whoever writes. A new
/// namespace starts from Linux's defaults, not from its parent's values.
#[derive(Debug)]
pub struct IpcLimits {
    msgmax: AtomicUsize,
    msgmnb: AtomicUsize,
    msgmni: AtomicUsize,
    shmmax: AtomicUsize,
    shmall: AtomicUsize,
    shmmni: AtomicUsize,
    /// `kernel.{msg,sem,shm}_next_id`: the id the next object of that kind
    /// gets, `-1` for the next free one (`ipc_idr_alloc`, for checkpoint
    /// and restore). Spent by the creation it names.
    next_ids: [core::sync::atomic::AtomicI64; 3],
}

/// The three kinds of System V object, as [`IpcLimits::take_next_id`]
/// names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcKind {
    /// Message queues (`msgget`).
    Msg = 0,
    /// Semaphore sets (`semget`).
    Sem = 1,
    /// Shared memory segments (`shmget`).
    Shm = 2,
}

impl IpcKind {
    /// Its `/proc/sys/kernel` file.
    pub fn next_id_file(self) -> &'static str {
        ["msg_next_id", "sem_next_id", "shm_next_id"][self as usize]
    }
}

/// An id for a new object of a kind: from the one `next_id` asked for, or
/// else from `counter`, the first one up that `taken` does not hold. Asked
/// for an id that is in use, Linux's `ipc_idr_alloc` takes the next free
/// slot after it (`idr_alloc(idx, 0)`), and so does this.
pub fn pick_id(
    next_id: Option<usize>,
    counter: &mut usize,
    taken: impl Fn(usize) -> bool,
) -> crate::error::LxResult<usize> {
    if let Some(mut want) = next_id {
        while taken(want) {
            want += 1;
        }
        return Ok(want);
    }
    while taken(*counter) {
        *counter += 1;
    }
    let id = *counter;
    *counter += 1;
    Ok(id)
}

/// `IPCMNI`: the most ids of one kind, the ceiling of `msgmni` and
/// `shmmni`.
pub const IPCMNI: usize = 32768;

/// The limits by name, in the order `/proc/sys/kernel` lists them.
pub const LIMIT_NAMES: [&str; 6] = ["msgmax", "msgmnb", "msgmni", "shmall", "shmmax", "shmmni"];

impl Default for IpcLimits {
    fn default() -> Self {
        let limits = Self::empty();
        for slot in &limits.next_ids {
            slot.store(-1, Ordering::Relaxed);
        }
        limits
    }
}

impl IpcLimits {
    fn empty() -> Self {
        Self {
            msgmax: AtomicUsize::new(super::MSGMAX),
            msgmnb: AtomicUsize::new(super::MSGMNB),
            msgmni: AtomicUsize::new(super::MSGMNI),
            shmmax: AtomicUsize::new(super::SHMMAX),
            shmall: AtomicUsize::new(super::SHMMAX),
            shmmni: AtomicUsize::new(super::SHMMNI),
            next_ids: Default::default(),
        }
    }
}

impl IpcLimits {
    fn slot(&self, name: &str) -> Option<&AtomicUsize> {
        Some(match name {
            "msgmax" => &self.msgmax,
            "msgmnb" => &self.msgmnb,
            "msgmni" => &self.msgmni,
            "shmmax" => &self.shmmax,
            "shmall" => &self.shmall,
            "shmmni" => &self.shmmni,
            _ => return None,
        })
    }

    /// The limit called `name` (one of [`LIMIT_NAMES`]).
    pub fn get(&self, name: &str) -> Option<usize> {
        self.slot(name).map(|a| a.load(Ordering::Relaxed))
    }

    /// Write the limit called `name` as `proc_ipc_dointvec_minmax` and
    /// `proc_doulongvec_minmax` take it: the `int` ones (`msg*`, `shmmni`)
    /// from 0 to `INT_MAX`, `msgmni` and `shmmni` at most [`IPCMNI`]; the
    /// `unsigned long` ones (`shmmax`, `shmall`) any number that is not
    /// negative. `EINVAL` otherwise.
    pub fn set(&self, name: &str, text: &str) -> crate::error::LxResult<()> {
        use crate::error::LxError;
        let slot = self.slot(name).ok_or(LxError::EINVAL)?;
        let value = match name {
            "shmmax" | "shmall" => {
                let word = text.trim();
                if word.starts_with('-') {
                    return Err(LxError::EINVAL);
                }
                word.parse::<u64>().map_err(|_| LxError::EINVAL)? as usize
            }
            "msgmni" | "shmmni" => crate::sysctl::parse_int_in(text, 0, IPCMNI as i64)? as usize,
            _ => crate::sysctl::parse_int_in(text, 0, crate::sysctl::INT_MAX)? as usize,
        };
        slot.store(value, Ordering::Relaxed);
        Ok(())
    }

    /// `msg_ctlmax`: the largest message.
    pub fn msgmax(&self) -> usize {
        self.msgmax.load(Ordering::Relaxed)
    }
    /// `msg_ctlmnb`: a new queue's bytes, and the most `IPC_SET` may give
    /// without `CAP_SYS_RESOURCE`.
    pub fn msgmnb(&self) -> usize {
        self.msgmnb.load(Ordering::Relaxed)
    }
    /// `msg_ctlmni`: how many queues.
    pub fn msgmni(&self) -> usize {
        self.msgmni.load(Ordering::Relaxed)
    }
    /// `shm_ctlmax`: the largest segment.
    pub fn shmmax(&self) -> usize {
        self.shmmax.load(Ordering::Relaxed)
    }
    /// `shm_ctlall`: pages of segments in all.
    pub fn shmall(&self) -> usize {
        self.shmall.load(Ordering::Relaxed)
    }
    /// `shm_ctlmni`: how many segments.
    pub fn shmmni(&self) -> usize {
        self.shmmni.load(Ordering::Relaxed)
    }

    /// `kernel.<kind>_next_id`.
    pub fn next_id(&self, kind: IpcKind) -> i64 {
        self.next_ids[kind as usize].load(Ordering::Relaxed)
    }

    /// Write `kernel.<kind>_next_id`: -1 to `INT_MAX` (`EINVAL` else).
    pub fn set_next_id(&self, kind: IpcKind, text: &str) -> crate::error::LxResult<()> {
        let v = crate::sysctl::parse_int_in(text, -1, crate::sysctl::INT_MAX)?;
        self.next_ids[kind as usize].store(v, Ordering::Relaxed);
        Ok(())
    }

    /// The id the next object of `kind` is to get, if one was asked for;
    /// the file reads -1 again from here on.
    pub fn take_next_id(&self, kind: IpcKind) -> Option<usize> {
        let v = self.next_ids[kind as usize].swap(-1, Ordering::Relaxed);
        (v >= 0).then_some(v as usize)
    }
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
            limits: IpcLimits::default(),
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
pub fn current() -> Arc<IpcNamespace> {
    if OTHERS.load(Ordering::Relaxed) == 0 {
        return IpcNamespace::initial();
    }
    crate::process::current_nsproxy().map_or_else(IpcNamespace::initial, |n| n.ipc)
}
