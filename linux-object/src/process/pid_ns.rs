//! PID namespaces (`CLONE_NEWPID`, `unshare(CLONE_NEWPID)`).
//!
//! Every process and thread here is named by its kernel object id (KoID),
//! and in the machine's namespace that id is its pid and tid, as it always
//! was. A namespace of its own gives each process and thread made in it, or
//! under it, a second number, counted from 1: the first process is its
//! init. A process sees the numbers of the namespace it is in, and sees
//! nothing of a process outside it (`0`, `ESRCH`); a process in the
//! machine's namespace sees every one by its KoID.
//!
//! Like Linux, a process's own namespace never changes: `unshare` and
//! `setns` move where its *children* go ([`LinuxProcess::pid_ns_for_children`]),
//! and its first child there is that namespace's init.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use lazy_static::lazy_static;
use lock::Mutex;
use zircon_object::object::KoID;

use super::UserNamespace;
use crate::error::{LxError, LxResult};

/// `/proc/<pid>/ns/pid` of the machine's namespace (`PROC_PID_INIT_INO`).
pub const INIT_INUM: u64 = 0xEFFF_FFFC;

/// How deep namespaces may nest (`MAX_PID_NS_LEVEL`).
pub const MAX_LEVEL: u32 = 32;

/// One past the highest number a namespace gives now: `kernel.pid_max`,
/// which `/proc/sys/kernel/pid_max` sets.
pub fn pid_max() -> u32 {
    zircon_object::object::pid_max()
}

static NEXT_INUM: AtomicU64 = AtomicU64::new(0xF200_0000);

lazy_static! {
    static ref INITIAL: Arc<PidNamespace> = Arc::new(PidNamespace {
        parent: None,
        level: 0,
        user_ns: UserNamespace::initial(),
        inum: INIT_INUM,
        table: Mutex::new(Table::default()),
        init: AtomicU64::new(0),
        dying: AtomicBool::new(false),
    });
}

#[derive(Default)]
struct Table {
    by_number: BTreeMap<u32, KoID>,
    by_koid: BTreeMap<KoID, u32>,
    /// Where the search for the next free number starts (`pid_idr`'s
    /// cursor): numbers are handed out going up, and not again soon.
    next: u32,
    /// The last numbers given back, still answered for the KoID that had
    /// them: a `wait` reports the pid of the child it has just reaped, and
    /// the reap is what gave the number back. A KoID comes back from the pid
    /// pool only once the count has gone round it (or `ns_last_pid` is
    /// written), so an old entry answers for its own task the moment after
    /// the reap, which is when it is asked.
    retired: VecDeque<(KoID, u32)>,
}

/// How many given-back numbers a namespace remembers ([`Table::retired`]).
const RETIRED: usize = 64;

/// A PID namespace: see the module.
pub struct PidNamespace {
    parent: Option<Arc<PidNamespace>>,
    level: u32,
    /// The user namespace it belongs to: who may mount its `/proc`.
    user_ns: Arc<UserNamespace>,
    inum: u64,
    table: Mutex<Table>,
    /// The KoID of its init, its first process (`child_reaper`); 0 before.
    init: AtomicU64,
    /// Its init has died: nothing new is made in it (`PIDNS_ADDING` off),
    /// and what is left in it is being killed.
    dying: AtomicBool,
}

impl core::fmt::Debug for PidNamespace {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "PidNamespace({:#x}, level {})", self.inum, self.level)
    }
}

impl PidNamespace {
    /// The machine's namespace.
    pub fn initial() -> Arc<Self> {
        INITIAL.clone()
    }

    pub fn is_initial(&self) -> bool {
        self.parent.is_none()
    }

    pub fn inum(&self) -> u64 {
        self.inum
    }

    pub fn level(&self) -> u32 {
        self.level
    }

    pub fn parent(&self) -> Option<&Arc<PidNamespace>> {
        self.parent.as_ref()
    }

    pub fn user_ns(&self) -> &Arc<UserNamespace> {
        &self.user_ns
    }

    /// A namespace under `parent`, belonging to `user_ns`
    /// (`create_pid_namespace`): `ENOSPC` past [`MAX_LEVEL`].
    pub fn new_child(parent: &Arc<Self>, user_ns: Arc<UserNamespace>) -> LxResult<Arc<Self>> {
        if parent.level >= MAX_LEVEL {
            return Err(LxError::ENOSPC);
        }
        Ok(Arc::new(Self {
            parent: Some(parent.clone()),
            level: parent.level + 1,
            user_ns,
            inum: NEXT_INUM.fetch_add(1, Ordering::Relaxed),
            table: Mutex::new(Table {
                next: 1,
                ..Table::default()
            }),
            init: AtomicU64::new(0),
            dying: AtomicBool::new(false),
        }))
    }

    /// The KoID of its init, if it has had one.
    pub fn init(&self) -> Option<KoID> {
        match self.init.load(Ordering::Relaxed) {
            0 => None,
            koid => Some(koid),
        }
    }

    /// Whether its init has died.
    pub fn is_dying(&self) -> bool {
        self.dying.load(Ordering::Relaxed)
    }

    /// Its init has died (`zap_pid_ns_processes`): nothing new is made in it.
    pub fn mark_dying(&self) {
        self.dying.store(true, Ordering::Relaxed);
    }

    /// Give `koid` a number here and in every namespace above this one but
    /// the machine's (`alloc_pid`). The first process is the init. `ENOMEM`
    /// once its init is dead or past [`pid_max`], as Linux answers a fork
    /// there; nothing is kept from a refused one.
    pub fn attach(self: &Arc<Self>, koid: KoID, is_process: bool) -> LxResult<()> {
        self.attach_at(koid, is_process, &[])
    }

    /// [`Self::attach`] with the numbers `clone3`'s `set_tid` asks for:
    /// `wanted[0]` here, `wanted[1]` in the parent, and so on; a level past
    /// the end gets the next free one. `EEXIST` for a number taken.
    pub fn attach_at(
        self: &Arc<Self>,
        koid: KoID,
        is_process: bool,
        wanted: &[u32],
    ) -> LxResult<()> {
        let mut done: alloc::vec::Vec<&Arc<PidNamespace>> = alloc::vec::Vec::new();
        let mut ns = self;
        let mut level = 0;
        while !ns.is_initial() {
            let got = if ns.is_dying() {
                Err(LxError::ENOMEM)
            } else {
                ns.attach_one(koid, is_process, wanted.get(level).copied())
            };
            level += 1;
            if let Err(e) = got {
                for d in done {
                    d.detach_one(koid, false);
                }
                return Err(e);
            }
            done.push(ns);
            ns = ns.parent.as_ref().expect("not initial");
        }
        Ok(())
    }

    /// Whether `nr` is somebody's here.
    pub fn is_taken(&self, nr: u32) -> bool {
        self.table.lock().by_number.contains_key(&nr)
    }

    fn attach_one(&self, koid: KoID, is_process: bool, wanted: Option<u32>) -> LxResult<u32> {
        let mut t = self.table.lock();
        if let Some(&n) = t.by_koid.get(&koid) {
            return Ok(n);
        }
        if let Some(n) = wanted {
            if t.by_number.contains_key(&n) {
                return Err(LxError::EEXIST);
            }
            t.by_number.insert(n, koid);
            t.by_koid.insert(koid, n);
            drop(t);
            if n == 1 && is_process {
                self.init.store(koid, Ordering::Relaxed);
            }
            return Ok(n);
        }
        let max = pid_max();
        let start = if (1..max).contains(&t.next) {
            t.next
        } else {
            2
        };
        let mut n = start;
        while t.by_number.contains_key(&n) {
            n = if n + 1 >= max { 2 } else { n + 1 };
            if n == start {
                return Err(LxError::ENOMEM);
            }
        }
        t.by_number.insert(n, koid);
        t.by_koid.insert(koid, n);
        t.next = n + 1;
        drop(t);
        if n == 1 && is_process {
            self.init.store(koid, Ordering::Relaxed);
        }
        Ok(n)
    }

    /// The last number handed out here (`idr_get_cursor() - 1`, what
    /// `ns_last_pid` and the fifth field of `/proc/loadavg` say), whether
    /// its task is still alive or not; 0 before the first. In the machine's
    /// namespace, whose numbers are KoIDs, the pid pool's.
    pub fn last_number(&self) -> u32 {
        if self.is_initial() {
            return zircon_object::object::pid_numbers::last() as u32;
        }
        self.table.lock().next.saturating_sub(1)
    }

    /// A write of `ns_last_pid` (`idr_set_cursor(&ns->idr, last + 1)`): the
    /// next number handed out here is the first free one after `last`.
    /// `EINVAL` past `pid_max`, as `proc_dointvec_minmax` answers.
    pub fn set_last_number(&self, last: u32) -> LxResult<()> {
        if last >= pid_max() {
            return Err(LxError::EINVAL);
        }
        if self.is_initial() {
            zircon_object::object::pid_numbers::set_last(KoID::from(last));
        } else {
            self.table.lock().next = last + 1;
        }
        Ok(())
    }

    /// Take `koid`'s numbers back, here and above (`free_pid`).
    pub fn detach(self: &Arc<Self>, koid: KoID) {
        let mut ns = self;
        while !ns.is_initial() {
            ns.detach_one(koid, true);
            ns = ns.parent.as_ref().expect("not initial");
        }
    }

    /// `retire`: remembered for a `wait` ([`Table::retired`]); not for a
    /// number taken back from a task that was never made.
    fn detach_one(&self, koid: KoID, retire: bool) {
        let mut t = self.table.lock();
        if let Some(n) = t.by_koid.remove(&koid) {
            t.by_number.remove(&n);
            if !retire {
                return;
            }
            if t.retired.len() >= RETIRED {
                t.retired.pop_front();
            }
            t.retired.push_back((koid, n));
        }
    }

    /// The number `koid` has here (`pid_nr_ns`), if it is in it.
    pub fn number_of(&self, koid: KoID) -> Option<u32> {
        if self.is_initial() {
            return <u32 as core::convert::TryFrom<KoID>>::try_from(koid).ok();
        }
        let t = self.table.lock();
        t.by_koid.get(&koid).copied().or_else(|| {
            t.retired
                .iter()
                .rev()
                .find(|&&(k, _)| k == koid)
                .map(|&(_, n)| n)
        })
    }

    /// The KoID numbered `nr` here (`find_pid_ns`), if any.
    pub fn koid_of(&self, nr: u32) -> Option<KoID> {
        if self.is_initial() {
            return Some(KoID::from(nr));
        }
        self.table.lock().by_number.get(&nr).copied()
    }

    /// Every KoID with a number here, in the order of their numbers (what
    /// its `/proc` lists).
    pub fn members(&self) -> alloc::vec::Vec<(u32, KoID)> {
        self.table
            .lock()
            .by_number
            .iter()
            .map(|(&n, &k)| (n, k))
            .collect()
    }

    /// Whether this namespace is `other` or above it.
    pub fn is_ancestor_of(self: &Arc<Self>, other: &Arc<Self>) -> bool {
        let mut ns = other;
        loop {
            if Arc::ptr_eq(ns, self) {
                return true;
            }
            match &ns.parent {
                Some(p) if p.level >= self.level => ns = p,
                _ => return false,
            }
        }
    }
}

/// A process's or thread's numbers in its PID namespace, given back when
/// the object that holds them drops: a zombie keeps its pid until it is
/// reaped, as its KoID does.
pub struct PidNumber {
    ns: Arc<PidNamespace>,
    koid: AtomicU64,
}

impl PidNumber {
    /// In `ns`, with no number yet.
    pub fn new(ns: Arc<PidNamespace>) -> Self {
        Self {
            ns,
            koid: AtomicU64::new(0),
        }
    }

    pub fn ns(&self) -> &Arc<PidNamespace> {
        &self.ns
    }

    /// Number `koid` in its namespace and the ones above ([`PidNamespace::attach`]).
    pub fn attach(&self, koid: KoID, is_process: bool) -> LxResult<()> {
        self.attach_at(koid, is_process, &[])
    }

    /// [`Self::attach`] with `set_tid`'s numbers ([`PidNamespace::attach_at`]).
    pub fn attach_at(&self, koid: KoID, is_process: bool, wanted: &[u32]) -> LxResult<()> {
        self.ns.attach_at(koid, is_process, wanted)?;
        self.koid.store(koid, Ordering::Relaxed);
        Ok(())
    }
}

impl PidNumber {
    /// Give the numbers back now (`free_pid` at `release_task()`), not when
    /// the object that holds them drops: a pidfd or an open `/proc/<pid>`
    /// keeps the dead task, not its numbers. Once; the drop then does
    /// nothing, so a KoID given to somebody else in between keeps its own.
    pub fn release_now(&self) {
        let koid = self.koid.swap(0, Ordering::AcqRel);
        if koid != 0 {
            self.ns.detach(koid);
        }
    }
}

impl Drop for PidNumber {
    fn drop(&mut self) {
        self.release_now();
    }
}

#[cfg(test)]
mod tests;
