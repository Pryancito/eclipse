//! Linux Inter-Process Communication
#![deny(missing_docs)]
mod mqueue;
mod ns;
pub use self::ns::{current as current_ns, pick_id, IpcKind, IpcLimits, IpcNamespace, LIMIT_NAMES};
mod msgqueue;
mod semary;
#[cfg(test)]
pub(crate) use self::semary::test_globals as sem_test_globals;
mod shared_mem;

pub use self::mqueue::*;
pub use self::msgqueue::*;
pub use self::semary::*;
pub use self::shared_mem::*;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use bitflags::*;
use kernel_hal::sync::Mutex;

/// Semaphore table in a process
#[derive(Default)]
pub struct SemProc {
    /// Semaphore arrays
    arrays: BTreeMap<SemId, Arc<SemArray>>,
    /// The `SEM_UNDO` list, which `clone(CLONE_SYSVSEM)` shares between
    /// processes (`struct sem_undo_list`): it is replayed when the last of
    /// them lets go of it, as `exit_sem` does when the count drops to 0.
    undo: Arc<UndoList>,
}

/// A `SEM_UNDO` list, shared by every process `clone(CLONE_SYSVSEM)` made
/// from the one that has it. Dropping the last reference replays it.
#[derive(Default)]
pub struct UndoList {
    inner: Mutex<UndoRecords>,
}

#[derive(Default)]
struct UndoRecords {
    /// Undo operations when process terminates, each with the semaphore's
    /// adjustment epoch it was recorded in: a record from an older epoch
    /// was cleared by a `SETVAL` or `SETALL` (see
    /// [`Semaphore::clear_adjustments`](crate::sync::Semaphore::clear_adjustments))
    /// and counts as 0. Each holds its set, as a process sharing the list
    /// need not know every set another one recorded against.
    undos: BTreeMap<(SemId, SemNum), (SemOp, u64, Arc<SemArray>)>,
    /// Whether the list has been made, which Linux does at the first `semop`
    /// with `SEM_UNDO` and keeps until it exits, whatever becomes of the
    /// records in it. Only `kcmp(KCMP_SYSVSEM)` can tell.
    made: bool,
}

/// A process's own view of the System V shared memory it is using: the
/// segments it knows by id, and where each `shmat` put one.
///
/// An attachment is a mapping in the address space, so it lives and dies
/// with the address space: `exit` and `execve` tear every one of them down,
/// and `fork` copies every one of them into the child. Linux accounts each
/// of those on the segment (`shm_close` and `shm_open` in ipc/shm.c move
/// `shm_nattch`), and this table is what does it here: dropping it is the
/// detach of everything attached, and [`inherited`](Self::inherited) is the
/// attach of the copy. The count used to move only on an explicit `shmat`
/// or `shmdt`, so a process that died or exec'd with a segment attached
/// left `shm_nattch` one too high for ever -- and `ipcs -m`, or a program
/// that reads `shm_nattch` to decide whether a segment is still in use
/// (PostgreSQL's postmaster does exactly that to tell a stale segment from
/// a live one), saw phantom users.
///
/// One entry per attachment, not per segment: a segment may be attached
/// more than once (shmat(2) allows it, and a program mapping the same
/// buffer at two addresses does it), and a table keyed by id kept only the
/// last address, so `shmdt` of the first found nothing, unmapped nothing
/// and answered 0.
#[derive(Default)]
pub struct ShmProc {
    /// The segments this process has named through `shmget` or `shmat`,
    /// attached or not.
    segments: BTreeMap<ShmId, Arc<Mutex<ShmGuard>>>,
    /// Where each attachment is mapped, by the address `shmat` returned.
    attached: BTreeMap<usize, ShmId>,
}

bitflags! {
    /// ipc get bit flags
    struct IpcGetFlag: usize {
        const CREAT = 1 << 9;
        const EXCLUSIVE = 1 << 10;
        const NO_WAIT = 1 << 11;
    }
}

/// structure specifies the access permissions on the semaphore set
///
/// struct ipc_perm
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct IpcPerm {
    /// Key supplied to semget(2)
    pub key: u32,
    /// Effective UID of owner
    pub uid: u32,
    /// Effective GID of owner
    pub gid: u32,
    /// Effective UID of creator
    pub cuid: u32,
    /// Effective GID of creator
    pub cgid: u32,
    /// Permissions
    pub mode: u32,
    /// Sequence number
    pub __seq: u32,
    /// The alignment hole before `__pad1`, zeroed rather than copied out
    /// from the kernel stack inside every `*id_ds`.
    pub __pad0: u32,
    /// pad1
    pub __pad1: usize,
    /// pad2
    pub __pad2: usize,
}

impl IpcPerm {
    /// Whether `euid` may change this object: `IPC_SET` and `IPC_RMID`, which
    /// Linux allows only to the owner, the creator or a privileged caller and
    /// answers with `EPERM` otherwise (`ipcctl_obtain_check`, `ipc/util.c`).
    ///
    /// Nothing here asked. `msgctl`, `semctl` and `shmctl` each read a
    /// `*_ds` out of userspace and copied its `uid`, `gid` and `mode` straight
    /// into the object, so any process that could name the id took the queue,
    /// the segment or the semaphore set over. These three fields were written
    /// and then only ever read back out by `IPC_STAT` and `/proc/sysvipc` --
    /// never to decide anything -- and there is no `EACCES` anywhere in this
    /// module.
    pub fn may_control(&self, euid: u32) -> bool {
        euid == 0 || euid == self.uid || euid == self.cuid
    }

    /// The `r`/`w` bits a caller is asking for, out of the mode word it
    /// passed to `shmget`/`msgget`/`semget` or the access it needs.
    ///
    /// `ipcperms` folds owner, group and other down onto one another
    /// (`(flag >> 6) | (flag >> 3) | flag`) before comparing, because the
    /// caller does not know yet which of the three classes it will land in:
    /// asking for `0640` is asking to read and write, whoever you turn out to
    /// be.
    pub fn requested_mode(flags: usize) -> u32 {
        (((flags >> 6) | (flags >> 3) | flags) & 0o7) as u32
    }

    /// Whether `euid`/`egid` may use this object for `want` (`IPC_R`, `IPC_W`
    /// or both), the way `ipcperms` (`ipc/util.c`) decides it.
    ///
    /// This is the check that was missing everywhere. [`may_control`] answers
    /// who may *change* an object, and since the tanda that added it the
    /// owner and creator ids have been recorded truthfully -- but nothing
    /// asked them who may *use* one. A segment created `0600` could be
    /// attached, read and written by any process that could name its id,
    /// because knowing the id was the whole check: `shmat`, `msgsnd`,
    /// `msgrcv`, `semop` and every `IPC_STAT` went straight through, and so
    /// did a `shmget`/`msgget`/`semget` that resolved an existing key.
    ///
    /// The classes do not fall through: landing in "owner" and being refused
    /// there does **not** then try "group" or "other", which is why a mode
    /// like `0066` refuses its own owner. Linux is deliberate about that, and
    /// so is every other `mode`-based check in Unix.
    ///
    /// euid 0 passes, standing in for `CAP_IPC_OWNER`: see
    /// [`may_access_cap`](Self::may_access_cap) for the real question.
    pub fn may_access(&self, euid: u32, egid: u32, groups: &[u32], want: u32) -> bool {
        self.may_access_cap(euid == 0, euid, egid, groups, want)
    }

    /// [`may_access`](Self::may_access), with whether the caller holds
    /// `CAP_IPC_OWNER` said rather than guessed from `euid`: a root that
    /// dropped it is held to the mode like anybody else (gVisor
    /// `SemaphoreTest.SemIpcSet`), and an ordinary user who was given it
    /// passes.
    pub fn may_access_cap(
        &self,
        ipc_owner: bool,
        euid: u32,
        egid: u32,
        groups: &[u32],
        want: u32,
    ) -> bool {
        if ipc_owner {
            return true;
        }
        // `in_group_p`, and not `egid ==`: a caller is in a group if that
        // group is the one it acts as **or** is on its supplementary list.
        // Asking only about `egid` put everyone who holds the group by
        // membership into the `other` class, and the group bits of an IPC
        // object are normally wider than its other bits -- a `0660` segment
        // or queue shared through a group (the ordinary way to share one) was
        // `EACCES` for every member whose primary group was something else,
        // which is every member on a normal system. The same question is
        // answered this way for files by `acts_as_group` in `process.rs`.
        let in_group = |g: u32| egid == g || groups.contains(&g);
        let granted = if euid == self.cuid || euid == self.uid {
            self.mode >> 6
        } else if in_group(self.cgid) || in_group(self.gid) {
            self.mode >> 3
        } else {
            self.mode
        };
        want & !granted & 0o7 == 0
    }
}

/// Read access, as `ipcperms` counts it (`S_IRUGO` folded onto one class).
pub const IPC_R: u32 = 0o4;
/// Write access. `semop` needs it for any operation that alters a semaphore,
/// `msgsnd` always, `shmat` unless the caller asked for `SHM_RDONLY`.
pub const IPC_W: u32 = 0o2;

/// Semaphore set identifier. System-wide, like [`ShmId`]: `semget(2)`'s id
/// means the same set in every process. See [`semary::sem_register`].
pub type SemId = usize;
/// Shared memory identifier. System-wide: `shmget(2)`'s id means the same
/// segment in every process, which is how two programs with no common
/// ancestor share memory. See [`shared_mem::shm_register`].
pub type ShmId = usize;

/// Semaphore number (in an array)
type SemNum = u16;

/// Semaphore operation value
type SemOp = i16;

impl SemProc {
    /// Record that this process is using the set `id` names.
    ///
    /// The id comes from [`semary::sem_register`] and is the same number in
    /// every process; this table is what THIS process has used, so its
    /// `SEM_UNDO` records have a set to replay against at exit. It used to
    /// hand out its own ids, indices from 0 into this very map, so the same
    /// number named a different set in every process.
    pub fn add(&mut self, id: SemId, array: Arc<SemArray>) {
        self.arrays.insert(id, array);
    }

    /// Remove an `array` by ID
    ///
    /// The undo records for that set go with it. They used to stay behind, and
    /// then the exit-time replay in `Drop` looked up an id that was no longer
    /// in `arrays` — an index into a `BTreeMap` that is not there, i.e. a
    /// kernel panic that any process could arrange with `semop(.., SEM_UNDO)`
    /// followed by `semctl(.., IPC_RMID)` and `exit`.
    pub fn remove(&mut self, id: SemId) {
        self.arrays.remove(&id);
        self.undo
            .inner
            .lock()
            .undos
            .retain(|&(undo_id, _), _| undo_id != id);
    }

    /// Get an semaphore set by `id`
    pub fn get(&self, id: SemId) -> Option<Arc<SemArray>> {
        self.arrays.get(&id).cloned()
    }

    /// Does this process owe any SEM_UNDO adjustment?
    ///
    /// A `fork(2)` child must owe none: a plain fork does not share SEM_UNDO
    /// state, only `CLONE_SYSVSEM` does. The sets themselves do come along.
    pub fn owes_no_undo(&self) -> bool {
        self.undo.inner.lock().undos.is_empty()
    }

    /// The table of a `clone(CLONE_SYSVSEM)` child: the sets, and the same
    /// `SEM_UNDO` list, which now goes back only when both have let go.
    pub fn shared(&self) -> Self {
        SemProc {
            arrays: self.arrays.clone(),
            undo: self.undo.clone(),
        }
    }

    /// Take `other`'s `SEM_UNDO` list as this process's own, giving back the
    /// one it had, which the caller drops outside the process lock.
    pub fn join_undo_list(&mut self, other: &SemProc) -> Arc<UndoList> {
        core::mem::replace(&mut self.undo, other.undo.clone())
    }

    /// Who has this `SEM_UNDO` list, for `kcmp(KCMP_SYSVSEM)`: the same
    /// number for every process sharing it, `None` while it is not made.
    pub fn undo_list_id(&self) -> Option<usize> {
        self.has_undo_list()
            .then_some(Arc::as_ptr(&self.undo) as usize)
    }

    /// Make the `SEM_UNDO` list, as `find_alloc_undo` does before it looks
    /// for the set: a `semop` with `SEM_UNDO` that then fails makes it too.
    pub fn make_undo_list(&mut self) {
        self.undo.inner.lock().made = true;
    }

    /// Whether [`make_undo_list`](Self::make_undo_list) has been called.
    pub fn has_undo_list(&self) -> bool {
        self.undo.inner.lock().made
    }

    /// The adjustment recorded so far for semaphore `num` of set `id`
    /// (`semadj`), 0 when there is none.
    pub fn undo(&self, id: SemId, num: SemNum) -> SemOp {
        self.undo.inner.lock().undo(id, num)
    }

    /// Add an undo operation
    ///
    /// The record is the adjustment that will put the semaphore back where it
    /// was, so it is the *negation* of the operation and it accumulates across
    /// calls. `semop` refuses with `ERANGE` an operation whose adjustment
    /// would leave the `i16` (`perform_atomic_semop_slow`), so it never asks
    /// for one; the subtraction still saturates, because a caller that did
    /// would otherwise be an arithmetic overflow panic in a debug kernel.
    ///
    /// A record cleared by a `SETVAL` or `SETALL` since it was made starts
    /// again from 0, in the semaphore's current epoch. Called under the
    /// set's `semop_guard`, as `semctl` bumps the epoch under it, so the two
    /// cannot cross.
    pub fn add_undo(&mut self, id: SemId, num: SemNum, op: SemOp) {
        let Some(array) = self.arrays.get(&id).cloned() else {
            return;
        };
        let mut list = self.undo.inner.lock();
        let new_val = list.undo(id, num).saturating_sub(op);
        let epoch = array.get_sem(num as usize).map_or(0, |s| s.adj_epoch());
        list.undos.insert((id, num), (new_val, epoch, array));
    }
}

impl UndoRecords {
    /// See [`SemProc::undo`].
    fn undo(&self, id: SemId, num: SemNum) -> SemOp {
        match self.undos.get(&(id, num)) {
            Some((adj, epoch, array))
                if array.get_sem(num as usize).map(|s| s.adj_epoch()) == Some(*epoch) =>
            {
                *adj
            }
            _ => 0,
        }
    }
}

/// Fork the semaphore table. Clear undo info.
impl Clone for SemProc {
    fn clone(&self) -> Self {
        SemProc {
            arrays: self.arrays.clone(),
            undo: Arc::default(),
        }
    }
}

/// `SEMVMX` (`include/uapi/linux/sem.h`), the most a semaphore holds.
const SEMVMX: isize = 32767;

/// Auto perform semaphores undo on drop
///
/// This runs while a process is being torn down, which is the worst possible
/// place to panic, and it used to have three ways to do it: indexing `arrays`
/// with an id whose set had been removed, indexing the set with a semaphore
/// number it no longer has, and an `unimplemented!()` for every undo value but
/// `1` and `0` — so a single `semop(+1, SEM_UNDO)` (value `-1`) or two waits in
/// a row (value `2`) took the kernel down on `exit`. `SEM_UNDO` is the normal,
/// careful way to use a System V semaphore, so the programs that hit this were
/// the well-behaved ones.
///
/// What semop(2) actually asks for is that the accumulated adjustment be added
/// to `semval`, whatever its sign, which is what happens now.
///
/// Lock order: the replay takes each set's `semop_guard`, and `sys_semop`
/// holds that guard while it takes the process lock to record an undo
/// (`semaphores_add_undo`). So a `SemProc` is never dropped under the process
/// lock: `exit` and `unshare(CLONE_SYSVSEM)` take it out and drop it after.
/// The exit paths used to drop it in place (`inner.semaphores =
/// Default::default()`), which was the reverse order.
///
/// It is the list's last reference that replays it: a process that shares
/// it with another (`clone(CLONE_SYSVSEM)`) leaves its adjustments to the
/// one still running, as `exit_sem` returns while `refcnt` is not 0.
impl Drop for UndoList {
    fn drop(&mut self) {
        let records = core::mem::take(&mut self.inner.get_mut().undos);
        for ((id, num), (adj, epoch, sem_array)) in records {
            debug!("semundo: id: {}, num: {}, adj: {}", id, num, adj);
            let Some(sem) = sem_array.get_sem(num as usize) else {
                continue;
            };
            // Under the set-wide lock, as `exit_sem` replays the whole undo
            // list under `sem_lock_and_putref(sma)`. Without it the adjustment
            // was lost the same way a `SETVAL` was: `sys_semop` plans against
            // a snapshot and writes absolute values, so an undo applied
            // between the two vanishes -- and a vanished undo is a semaphore
            // held for ever by a process that no longer exists, which is the
            // exact failure `SEM_UNDO` is for.
            let _atomic = sem_array.semop_guard();
            // Cleared by a `SETVAL` or `SETALL` since it was recorded.
            if sem.adj_epoch() != epoch {
                continue;
            }
            // `exit_sem`: the result is clamped to `[0, SEMVMX]`. A `SETVAL`
            // that lowered the semaphore after this process's `semop` left
            // it negative here before.
            sem.undo(adj as isize, SEMVMX);
        }
    }
}

impl ShmProc {
    /// Record that this process is using the segment `id` names.
    ///
    /// The id comes from [`shared_mem::shm_register`] and is the same number
    /// in every process; this map is only what THIS process knows. A segment
    /// it no longer has attached is forgotten at its `IPC_RMID` or its last
    /// `shmdt` here, so a removed segment is gone (`EINVAL`) and its memory
    /// with it, as on Linux.
    pub fn add(&mut self, id: ShmId, shared_guard: Arc<Mutex<ShmGuard>>) {
        self.segments.entry(id).or_insert(shared_guard);
    }

    /// The segment `id` names for this process, with the address of one of
    /// its attachments (0 when it is not attached).
    pub fn get(&self, id: ShmId) -> Option<ShmIdentifier> {
        let guard = self.segments.get(&id)?.clone();
        let addr = self
            .attached
            .iter()
            .find(|(_, &i)| i == id)
            .map(|(&addr, _)| addr)
            .unwrap_or(0);
        Some(ShmIdentifier { addr, guard })
    }

    /// Record an attachment of `id` at `addr`, what `shmat` just mapped.
    ///
    /// The accounting on the segment (`nattch`, `atime`, `lpid`) is the
    /// caller's, through [`ShmGuard::attach`]; this only remembers where.
    pub fn attach(&mut self, id: ShmId, shared_guard: Arc<Mutex<ShmGuard>>, addr: usize) {
        self.segments.insert(id, shared_guard);
        self.attached.insert(addr, id);
    }

    /// Record a segment and, when `shm_id.addr` is not 0, an attachment of it
    /// there. The older spelling of [`attach`](Self::attach).
    pub fn set(&mut self, id: ShmId, shm_id: ShmIdentifier) {
        if shm_id.addr != 0 {
            self.attach(id, shm_id.guard, shm_id.addr);
        } else {
            self.segments.insert(id, shm_id.guard);
        }
    }

    /// The segment attached at `addr`, if any: what `shmdt(addr)` asks.
    pub fn get_id(&self, addr: usize) -> Option<ShmId> {
        self.attached.get(&addr).copied()
    }

    /// Forget the attachment at `addr` -- that one only: the same segment
    /// attached elsewhere stays attached there, and the segment itself stays
    /// known. Returns `(id, what was attached)`, or `None` when nothing was,
    /// which shmdt(2) answers with `EINVAL`. The id is what
    /// [`shm_destroy_if_orphaned`] needs after the caller's
    /// [`ShmGuard::detach`].
    ///
    /// The accounting on the segment is the caller's, through
    /// [`ShmGuard::detach`], because it carries the pid.
    pub fn detach(&mut self, addr: usize) -> Option<(ShmId, ShmIdentifier)> {
        let id = self.attached.remove(&addr)?;
        let guard = self.segments.get(&id)?.clone();
        self.forget_if_unattached(id);
        Some((id, ShmIdentifier { addr, guard }))
    }

    /// Forget segment `id` unless it is still attached here.
    pub fn forget_if_unattached(&mut self, id: ShmId) {
        if !self.attached.values().any(|&i| i == id) {
            self.segments.remove(&id);
        }
    }

    /// Forget the segment `id` and every attachment of it, without
    /// accounting anything on the segment.
    pub fn pop(&mut self, id: ShmId) {
        self.segments.remove(&id);
        self.attached.retain(|_, i| *i != id);
    }

    /// How many attachments this process holds.
    pub fn attachment_count(&self) -> usize {
        self.attached.len()
    }

    /// The table a `fork` gives the child: the same segments at the same
    /// addresses, because the address space was copied with them mapped,
    /// and each attachment counted once more on its segment (`shm_open`).
    pub fn inherited(&self) -> Self {
        for id in self.attached.values() {
            if let Some(guard) = self.segments.get(id) {
                guard.lock().account_attach();
            }
        }
        ShmProc {
            segments: self.segments.clone(),
            attached: self.attached.clone(),
        }
    }
}

impl Drop for ShmProc {
    /// The address space that held these attachments is gone (`exit`,
    /// `execve`): each of them is a detach on its segment (`shm_close`).
    /// A segment only known, never attached, is not. A [`SHM_DEST`] segment
    /// whose last user was this process is destroyed here too.
    fn drop(&mut self) {
        for id in self.attached.values() {
            if let Some(guard) = self.segments.get(id) {
                guard.lock().account_detach();
                shm_destroy_if_orphaned(*id, guard);
            }
        }
    }
}

/// System V shared memory attachments are mappings, and Linux counts them
/// as the address space does: `shm_nattch` goes up on `shmat` and on the
/// copy a `fork` makes, and down on `shmdt`, on `exit` and on `execve`.
/// Here it moved only on the two explicit calls, so every process that died
/// or exec'd while attached left the count one too high for ever. And a
/// segment attached twice was recorded once, under its id, at the last
/// address only.
#[cfg(test)]
mod shm_proc_tests {
    use super::*;
    use zircon_object::vm::VmObject;

    extern crate std;

    const PID: u32 = 42;
    const ID: ShmId = 9;
    const HERE: usize = 0x7f00_0000;
    const THERE: usize = 0x7f10_0000;

    fn a_segment() -> Arc<Mutex<ShmGuard>> {
        Arc::new(Mutex::new(ShmGuard {
            shared_guard: VmObject::new_paged(1),
            shmid_ds: Mutex::new(Default::default()),
        }))
    }

    fn nattch(guard: &Arc<Mutex<ShmGuard>>) -> usize {
        guard.lock().shmid_ds.lock().nattch
    }

    /// `shmat`, as `sys_shmat` does it: account on the segment, record in
    /// the process.
    fn shmat(proc: &mut ShmProc, guard: &Arc<Mutex<ShmGuard>>, addr: usize) {
        guard.lock().attach(PID);
        proc.attach(ID, guard.clone(), addr);
    }

    /// The process dies with the segment attached: the segment must see the
    /// detach, or it counts a user that no longer exists.
    #[test]
    fn dropping_the_table_detaches_everything_it_had_attached() {
        let guard = a_segment();
        let mut proc = ShmProc::default();
        shmat(&mut proc, &guard, HERE);
        shmat(&mut proc, &guard, THERE);
        assert_eq!(nattch(&guard), 2);
        drop(proc);
        assert_eq!(nattch(&guard), 0, "exit must detach every attachment");
        assert_ne!(
            guard.lock().shmid_ds.lock().dtime,
            0,
            "and it is a detach, with its time"
        );
    }

    /// A segment the process only named (`shmget`) is not attached, so its
    /// death detaches nothing from it.
    #[test]
    fn a_segment_only_known_is_not_detached_at_exit() {
        let guard = a_segment();
        let mut proc = ShmProc::default();
        proc.add(ID, guard.clone());
        // Somebody else is attached; that is who the count belongs to.
        guard.lock().attach(PID + 1);
        drop(proc);
        assert_eq!(nattch(&guard), 1, "a known segment is not an attached one");
    }

    /// `fork` copies the mapping, so the child is one more user of the
    /// segment, and its own death is one fewer.
    #[test]
    fn a_fork_attaches_the_child_and_its_exit_detaches_it() {
        let guard = a_segment();
        let mut parent = ShmProc::default();
        shmat(&mut parent, &guard, HERE);
        let child = parent.inherited();
        assert_eq!(nattch(&guard), 2, "the child holds the mapping too");
        assert_eq!(child.get_id(HERE), Some(ID));
        drop(child);
        assert_eq!(nattch(&guard), 1, "the child's exit is a detach");
        drop(parent);
        assert_eq!(nattch(&guard), 0);
    }

    /// shmat(2) allows attaching the same segment more than once. Recorded
    /// once, under the id, `shmdt` of the first address found nothing and
    /// unmapped nothing.
    #[test]
    fn a_segment_attached_twice_is_recorded_at_both_addresses() {
        let guard = a_segment();
        let mut proc = ShmProc::default();
        shmat(&mut proc, &guard, HERE);
        shmat(&mut proc, &guard, THERE);
        assert_eq!(proc.get_id(HERE), Some(ID));
        assert_eq!(proc.get_id(THERE), Some(ID));
        assert_eq!(proc.attachment_count(), 2);

        // Detaching one leaves the other attached, and the segment known.
        let (gone_id, gone) = proc.detach(HERE).expect("HERE was attached");
        assert_eq!(gone_id, ID);
        assert_eq!(gone.addr, HERE);
        assert!(Arc::ptr_eq(&gone.guard, &guard));
        assert_eq!(proc.get_id(HERE), None);
        assert_eq!(proc.get_id(THERE), Some(ID), "the other attachment stays");
        assert!(proc.get(ID).is_some(), "and the segment is still known");
        assert_eq!(proc.attachment_count(), 1);
    }

    /// `shmdt(addr)` of an address nothing is attached at is `EINVAL`: the
    /// table has nothing to give back.
    #[test]
    fn detaching_an_address_nothing_is_attached_at_finds_nothing() {
        let guard = a_segment();
        let mut proc = ShmProc::default();
        shmat(&mut proc, &guard, HERE);
        assert!(proc.detach(THERE).is_none());
        assert!(proc.detach(HERE + 0x1000).is_none(), "not even inside it");
        assert_eq!(proc.attachment_count(), 1, "and nothing was forgotten");
    }

    /// The explicit `shmdt` accounts through the caller (it carries the
    /// pid); once detached, the table's own drop must not count it again.
    #[test]
    fn an_explicit_detach_is_not_counted_twice_at_exit() {
        let guard = a_segment();
        let mut proc = ShmProc::default();
        shmat(&mut proc, &guard, HERE);
        proc.detach(HERE).expect("attached");
        guard.lock().detach(PID);
        assert_eq!(nattch(&guard), 0);
        // Somebody else attaches; our exit must leave them alone.
        guard.lock().attach(PID + 1);
        drop(proc);
        assert_eq!(nattch(&guard), 1);
    }
}

/// `SemProc` is a process's own view of the System V semaphores it is using,
/// and its `Drop` is the `SEM_UNDO` replay: the adjustments a dying process
/// promised to put back so a semaphore it was holding does not stay held for
/// ever.
///
/// It ran during process teardown and had three ways to panic there, all of
/// them reachable by an ordinary process:
///
/// - indexing `arrays` with an id whose set had been removed by
///   `semctl(.., IPC_RMID)` — the undo record stayed behind;
/// - `unimplemented!()` for every accumulated value but `1` and `0`, so a
///   single `semop(+1, SEM_UNDO)` (value `-1`), or two waits in a row (value
///   `2`), took the machine down on `exit`;
/// - an `i16` overflow in the accumulator, 32768 syscalls away.
///
/// `SEM_UNDO` is the careful way to use a System V semaphore — it is what
/// keeps a crash from wedging the set — so the programs that tripped this were
/// the well-written ones.
#[cfg(test)]
mod sem_proc_tests {
    use super::*;
    use crate::ipc::semary::test_globals::lock as test_lock;

    /// `IPC_CREAT`, as userspace spells it.
    const CREAT: usize = 0o1000;

    /// A private set of `n` semaphores, all starting at zero.
    fn set(n: usize) -> Arc<SemArray> {
        SemArray::get_or_create(0, n, CREAT | 0o666, 0, 0, &[]).unwrap()
    }

    #[test]
    fn exiting_after_ipc_rmid_does_not_take_the_kernel_with_it() {
        let _guard = test_lock();
        // semop(.., SEM_UNDO); semctl(.., IPC_RMID); exit. Three ordinary
        // syscalls, and the third one used to panic inside `Drop`.
        let mut proc = SemProc::default();
        let id = 7;
        proc.add(id, set(1));
        proc.add_undo(id, 0, -1);
        proc.remove(id);
        drop(proc);
    }

    #[test]
    fn removing_a_set_drops_its_undo_records_and_leaves_the_others() {
        let _guard = test_lock();
        let mut proc = SemProc::default();
        let (a, b) = (7, 8);
        proc.add(a, set(1));
        proc.add(b, set(1));
        proc.add_undo(a, 0, -1);
        proc.add_undo(b, 0, -1);
        proc.remove(a);
        let list = proc.undo.inner.lock();
        assert_eq!(list.undos.len(), 1);
        assert!(list.undos.contains_key(&(b, 0)));
    }

    #[test]
    fn an_undo_of_a_wait_gives_the_resource_back() {
        let _guard = test_lock();
        // semop(-1) takes one; the undo puts it back.
        let array = set(1);
        let mut proc = SemProc::default();
        let id = 7;
        proc.add(id, array.clone());
        array.get_sem(0).unwrap().set(3);
        proc.add_undo(id, 0, -1);
        drop(proc);
        assert_eq!(array.get_sem(0).unwrap().get(), 4);
    }

    #[test]
    fn an_undo_of_a_post_takes_the_resource_away_instead_of_panicking() {
        let _guard = test_lock();
        // This is the one `unimplemented!()` caught: op = +1 records an undo
        // of -1, which is not 1 and not 0.
        let array = set(1);
        let mut proc = SemProc::default();
        let id = 7;
        proc.add(id, array.clone());
        array.get_sem(0).unwrap().set(3);
        proc.add_undo(id, 0, 1);
        drop(proc);
        assert_eq!(array.get_sem(0).unwrap().get(), 2);
    }

    #[test]
    fn setval_cancels_every_process_undo() {
        let _guard = test_lock();
        // `semctl_setval` zeroes the semadj of every process with an undo on
        // the set. A holder that took the lock with SEM_UNDO, a reset to 1
        // by somebody else, and the holder's exit made the mutex 2.
        let array = set(1);
        let (mut a, mut b) = (SemProc::default(), SemProc::default());
        let id = 7;
        a.add(id, array.clone());
        b.add(id, array.clone());
        let sem = array.get_sem(0).unwrap();
        a.add_undo(id, 0, -1);
        b.add_undo(id, 0, 1);
        sem.clear_adjustments();
        sem.set(1);
        assert_eq!(a.undo(id, 0), 0);
        assert_eq!(b.undo(id, 0), 0);
        drop(a);
        drop(b);
        assert_eq!(sem.get(), 1);
    }

    #[test]
    fn setall_cancels_undo_on_every_semaphore() {
        let _guard = test_lock();
        let array = set(3);
        let mut proc = SemProc::default();
        let id = 7;
        proc.add(id, array.clone());
        for num in 0..3 {
            proc.add_undo(id, num, -1);
        }
        for num in 0..3 {
            let sem = array.get_sem(num as usize).unwrap();
            sem.clear_adjustments();
            sem.set(1);
        }
        drop(proc);
        for num in 0..3 {
            assert_eq!(array.get_sem(num).unwrap().get(), 1);
        }
    }

    #[test]
    fn undo_recorded_after_setval_still_applies() {
        let _guard = test_lock();
        let array = set(1);
        let mut proc = SemProc::default();
        let id = 7;
        proc.add(id, array.clone());
        let sem = array.get_sem(0).unwrap();
        proc.add_undo(id, 0, -1);
        proc.add_undo(id, 0, -1);
        sem.clear_adjustments();
        sem.set(5);
        // Counts from zero, not from the 2 the reset cleared.
        proc.add_undo(id, 0, 1);
        assert_eq!(proc.undo(id, 0), -1);
        drop(proc);
        assert_eq!(sem.get(), 4);
    }

    #[test]
    fn undo_records_accumulate_across_operations() {
        let _guard = test_lock();
        // Two waits in a row record 2, which was the other `unimplemented!()`.
        let array = set(1);
        let mut proc = SemProc::default();
        let id = 7;
        proc.add(id, array.clone());
        proc.add_undo(id, 0, -1);
        proc.add_undo(id, 0, -1);
        proc.add_undo(id, 0, -1);
        assert_eq!(proc.undo(id, 0), 3);
        drop(proc);
        assert_eq!(array.get_sem(0).unwrap().get(), 3);
    }

    #[test]
    fn a_wait_and_a_post_cancel_out_and_nothing_is_undone() {
        let _guard = test_lock();
        let array = set(1);
        let mut proc = SemProc::default();
        let id = 7;
        proc.add(id, array.clone());
        array.get_sem(0).unwrap().set(5);
        proc.add_undo(id, 0, -1);
        proc.add_undo(id, 0, 1);
        assert_eq!(proc.undo(id, 0), 0);
        drop(proc);
        assert_eq!(array.get_sem(0).unwrap().get(), 5);
    }

    #[test]
    fn each_semaphore_of_a_set_keeps_its_own_undo() {
        let _guard = test_lock();
        let array = set(3);
        let mut proc = SemProc::default();
        let id = 7;
        proc.add(id, array.clone());
        proc.add_undo(id, 0, -1);
        proc.add_undo(id, 2, -2);
        drop(proc);
        assert_eq!(array.get_sem(0).unwrap().get(), 1);
        assert_eq!(array.get_sem(1).unwrap().get(), 0);
        assert_eq!(array.get_sem(2).unwrap().get(), 2);
    }

    #[test]
    fn undo_accumulation_never_overflows_even_when_asked_past_its_range() {
        let _guard = test_lock();
        // The accumulator is an i16. `semop` refuses with ERANGE an
        // operation that would take it past either end, as Linux's
        // `perform_atomic_semop_slow` does (see `linux-syscall`'s
        // an_undo_that_would_leave_its_range_is_erange_and_nothing_is_applied),
        // so this is only the record's own guard against a caller that did
        // not ask: a subtraction overflow panic in a debug kernel. It is not
        // what a process is told, and the undo it stands for is not kept.
        let mut proc = SemProc::default();
        let id = 7;
        proc.add(id, set(1));
        for _ in 0..40_000 {
            proc.add_undo(id, 0, 1);
        }
        assert_eq!(proc.undo(id, 0), i16::MIN);
        // And the same from the other end.
        proc.add_undo(id, 0, i16::MIN);
        proc.add_undo(id, 0, i16::MIN);
        assert_eq!(proc.undo(id, 0), i16::MAX);
    }

    #[test]
    fn an_undo_naming_a_semaphore_the_set_does_not_have_is_skipped() {
        let _guard = test_lock();
        // Nothing reaches `add_undo` today without `semop` having bounds-
        // checked the number first, but `Drop` must not be the place that
        // finds out otherwise.
        let mut proc = SemProc::default();
        let id = 7;
        proc.add(id, set(1));
        proc.add_undo(id, 9, -1);
        drop(proc);
    }

    #[test]
    fn an_undo_naming_a_set_this_process_never_had_is_skipped() {
        let _guard = test_lock();
        let mut proc = SemProc::default();
        proc.add_undo(77, 0, -1);
        drop(proc);
    }

    /// `clone(CLONE_SYSVSEM)` without `CLONE_THREAD`, as xfstests'
    /// `t_ofd_locks` does: both processes record into one list, and it goes
    /// back once, when the last of them lets go (`exit_sem`).
    #[test]
    fn a_shared_undo_list_goes_back_when_the_last_one_lets_go() {
        let _guard = test_lock();
        let array = set(1);
        let mut parent = SemProc::default();
        let id = 7;
        parent.add(id, array.clone());
        parent.make_undo_list();
        let mut child = parent.shared();
        assert_eq!(child.undo_list_id(), parent.undo_list_id());
        assert!(child.undo_list_id().is_some());
        array.get_sem(0).unwrap().set(5);
        parent.add_undo(id, 0, -1);
        child.add_undo(id, 0, -2);
        assert_eq!(parent.undo(id, 0), 3, "one semadj for both");
        drop(parent);
        assert_eq!(array.get_sem(0).unwrap().get(), 5, "the child still has it");
        drop(child);
        assert_eq!(
            array.get_sem(0).unwrap().get(),
            8,
            "undone once, by the last"
        );
    }

    /// A child that joins after it was made: the list it had is given back
    /// and the one it joins is not replayed by that.
    #[test]
    fn joining_an_undo_list_gives_back_the_one_it_had() {
        let _guard = test_lock();
        let array = set(1);
        let mut parent = SemProc::default();
        let id = 7;
        parent.add(id, array.clone());
        array.get_sem(0).unwrap().set(2);
        parent.add_undo(id, 0, -1);
        let mut child = parent.clone();
        assert_ne!(
            Arc::as_ptr(&child.undo),
            Arc::as_ptr(&parent.undo),
            "a plain fork has a list of its own"
        );
        let own = child.join_undo_list(&parent);
        drop(own);
        assert_eq!(array.get_sem(0).unwrap().get(), 2);
        assert_eq!(child.undo(id, 0), 1);
        drop(parent);
        drop(child);
        assert_eq!(array.get_sem(0).unwrap().get(), 3);
    }

    /// A set the other process never looked up is still undone: the record
    /// holds its set.
    #[test]
    fn a_shared_record_on_a_set_only_one_side_knows_still_goes_back() {
        let _guard = test_lock();
        let parent = SemProc::default();
        let mut child = parent.shared();
        let array = set(1);
        let id = 9;
        child.add(id, array.clone());
        child.add_undo(id, 0, -1);
        drop(child);
        assert_eq!(array.get_sem(0).unwrap().get(), 0);
        assert_eq!(parent.undo(id, 0), 1);
        drop(parent);
        assert_eq!(array.get_sem(0).unwrap().get(), 1);
    }

    #[test]
    fn fork_shares_the_sets_but_inherits_no_undo_records() {
        let _guard = test_lock();
        // semop(2): "the child does not inherit its parent's semadj values".
        // Otherwise both halves of a fork undo the same operation.
        let array = set(1);
        let mut parent = SemProc::default();
        let id = 7;
        parent.add(id, array.clone());
        parent.add_undo(id, 0, -1);
        let child = parent.clone();
        assert!(child.owes_no_undo());
        assert!(Arc::ptr_eq(&child.get(id).unwrap(), &array));
        drop(child);
        assert_eq!(
            array.get_sem(0).unwrap().get(),
            0,
            "the child undid nothing"
        );
        drop(parent);
        assert_eq!(array.get_sem(0).unwrap().get(), 1, "the parent undid once");
    }

    #[test]
    fn the_table_records_sets_under_the_id_it_is_given() {
        let _guard = test_lock();
        // The id is the system-wide one `sem_register` handed out, not a
        // number of this table's own choosing: two processes recording the
        // same set do it under the same number.
        let array = set(1);
        let mut a = SemProc::default();
        let mut b = SemProc::default();
        a.add(4242, array.clone());
        b.add(4242, array.clone());
        assert!(Arc::ptr_eq(&a.get(4242).unwrap(), &array));
        assert!(Arc::ptr_eq(&b.get(4242).unwrap(), &array));
        assert!(a.get(0).is_none(), "nothing was ever numbered from 0");
        a.remove(4242);
        assert!(a.get(4242).is_none());
        assert!(b.get(4242).is_some(), "each table is its own process's");
    }
}

/// Who may *use* a System V object, as opposed to who may change it.
///
/// The tanda that added [`IpcPerm::may_control`] made the owner and creator
/// ids truthful, and its own note ended "there is no `EACCES` anywhere in
/// this module". This is that `EACCES`: `ipcperms` (`ipc/util.c`), which
/// every access path in Linux goes through and none went through here.
#[cfg(test)]
mod ipc_access_tests {
    use super::*;

    const OWNER: u32 = 1000;
    const OWNER_GROUP: u32 = 50;
    const STRANGER: u32 = 1001;
    const STRANGER_GROUP: u32 = 51;

    /// A segment/queue/set created by `OWNER`:`OWNER_GROUP` with `mode`.
    fn perm(mode: u32) -> IpcPerm {
        IpcPerm {
            key: 1,
            uid: OWNER,
            gid: OWNER_GROUP,
            cuid: OWNER,
            cgid: OWNER_GROUP,
            mode,
            ..IpcPerm::default()
        }
    }

    /// The three classes, each answering for itself.
    #[test]
    fn the_owner_the_group_and_everyone_else_are_three_separate_classes() {
        let p = perm(0o640);
        assert!(p.may_access(OWNER, OWNER_GROUP, &[], IPC_R | IPC_W));
        // The group may read and not write...
        assert!(p.may_access(STRANGER, OWNER_GROUP, &[], IPC_R));
        assert!(!p.may_access(STRANGER, OWNER_GROUP, &[], IPC_W));
        // ...and everyone else neither.
        assert!(!p.may_access(STRANGER, STRANGER_GROUP, &[], IPC_R));
        assert!(!p.may_access(STRANGER, STRANGER_GROUP, &[], IPC_W));
    }

    /// `want` is three bits, and the mask that says so is the one thing in
    /// `ipcperms` nothing in tree exercises: every caller hands over `IPC_R`,
    /// `IPC_W` or a `requested_mode` that is already masked. A wider word
    /// asks for the same three permissions and no more, rather than being
    /// refused over bits that name nothing -- which is what a `mode`-shaped
    /// word (`0o644`, say) reaching here would be.
    #[test]
    fn only_the_bottom_three_bits_of_a_request_are_read() {
        let p = perm(0o604);
        assert!(p.may_access(STRANGER, STRANGER_GROUP, &[], IPC_R));
        assert!(
            p.may_access(STRANGER, STRANGER_GROUP, &[], IPC_R | 0o770),
            "los bits de las otras clases no piden nada aqui"
        );
        // And the three that do name something still decide.
        assert!(!p.may_access(STRANGER, STRANGER_GROUP, &[], IPC_W | 0o770));
    }

    /// A supplementary membership is membership, which is what `in_group_p`
    /// means and what `egid ==` did not. This is the ordinary way an IPC
    /// object is shared: `0660` on a group, and every member of it whose
    /// primary group is something else -- which on a normal system is every
    /// member -- fell into the `other` class and got `EACCES`.
    #[test]
    fn a_group_held_by_membership_counts_like_the_one_you_act_as() {
        let p = perm(0o660);
        // Acting as the group: the case that always worked.
        assert!(p.may_access(STRANGER, OWNER_GROUP, &[], IPC_R | IPC_W));
        // Acting as something else, but a member: the case that did not.
        assert!(p.may_access(STRANGER, STRANGER_GROUP, &[OWNER_GROUP], IPC_R | IPC_W));
        // Members of other groups are still nobody, list or no list.
        assert!(!p.may_access(STRANGER, STRANGER_GROUP, &[77, 78], IPC_R));
        // And the list does not widen a mode that grants the group nothing.
        assert!(!perm(0o600).may_access(STRANGER, STRANGER_GROUP, &[OWNER_GROUP], IPC_R));
    }

    /// The creator's group counts too, and separately from the owner's:
    /// `ipcperms` asks `in_group_p(cgid) || in_group_p(gid)`, so an
    /// `IPC_SET` that changed `gid` does not take the creator's group away.
    #[test]
    fn the_creators_group_is_asked_the_same_way() {
        let mut p = perm(0o660);
        p.gid = STRANGER_GROUP + 1; // an `IPC_SET` moved the owning group
                                    // `cgid` is still OWNER_GROUP, and holding it by membership is enough.
        assert!(p.may_access(STRANGER, STRANGER_GROUP, &[OWNER_GROUP], IPC_R | IPC_W));
        // As is holding the new one.
        assert!(p.may_access(STRANGER, STRANGER_GROUP, &[p.gid], IPC_R | IPC_W));
    }

    /// This is the hole: a `0600` object could be attached, read and written
    /// by anyone who could name its id, because naming it *was* the check.
    #[test]
    fn a_private_object_is_closed_to_everyone_but_its_owner() {
        let p = perm(0o600);
        assert!(p.may_access(OWNER, OWNER_GROUP, &[], IPC_R | IPC_W));
        assert!(!p.may_access(STRANGER, OWNER_GROUP, &[], IPC_R));
        assert!(!p.may_access(STRANGER, STRANGER_GROUP, &[], IPC_R));
    }

    /// The classes do not fall through: being refused as the owner does not
    /// then try "group" or "other", so `0066` refuses its own owner. Linux is
    /// deliberate about that, and so is every other mode check in Unix.
    #[test]
    fn a_class_that_refuses_does_not_fall_through_to_the_next() {
        let p = perm(0o066);
        assert!(!p.may_access(OWNER, OWNER_GROUP, &[], IPC_R));
        assert!(!p.may_access(OWNER, OWNER_GROUP, &[], IPC_W));
        // ...while a stranger in the group, and even one outside it, may.
        assert!(p.may_access(STRANGER, OWNER_GROUP, &[], IPC_R | IPC_W));
        assert!(p.may_access(STRANGER, STRANGER_GROUP, &[], IPC_R | IPC_W));
    }

    /// `ipcperms` tries the creator's ids as well as the current owner's, so
    /// an `IPC_SET` that hands the object to somebody else does not lock the
    /// creator out of it.
    #[test]
    fn the_creator_is_tried_as_well_as_the_owner() {
        let mut p = perm(0o600);
        p.uid = STRANGER;
        p.gid = STRANGER_GROUP;
        assert!(p.may_access(STRANGER, STRANGER_GROUP, &[], IPC_R | IPC_W));
        assert!(
            p.may_access(OWNER, 0, &[], IPC_R | IPC_W),
            "still the creator"
        );
        // The same for the group class.
        let mut g = perm(0o060);
        g.gid = STRANGER_GROUP;
        assert!(g.may_access(STRANGER, STRANGER_GROUP, &[], IPC_R | IPC_W));
        assert!(g.may_access(STRANGER, OWNER_GROUP, &[], IPC_R | IPC_W));
    }

    /// euid 0 stands in for `CAP_IPC_OWNER`.
    #[test]
    fn root_passes_whatever_the_mode_says() {
        assert!(perm(0).may_access(0, 0, &[], IPC_R | IPC_W));
        assert!(perm(0o600).may_access(0, 999, &[], IPC_R | IPC_W));
    }

    /// A mode word with nothing in it grants nothing -- but asking for
    /// nothing is still granted, which is what a bare `shmget(key, 0, 0)`
    /// existence probe does.
    #[test]
    fn asking_for_nothing_is_granted_and_a_zero_mode_grants_nothing() {
        let p = perm(0);
        assert!(p.may_access(STRANGER, STRANGER_GROUP, &[], 0));
        assert!(!p.may_access(STRANGER, STRANGER_GROUP, &[], IPC_R));
        assert!(!p.may_access(OWNER, OWNER_GROUP, &[], IPC_R));
    }

    /// The caller does not know which class it will land in, so the mode word
    /// it passes to `*get` is folded onto one before it is compared.
    #[test]
    fn requested_mode_folds_the_three_classes_onto_one() {
        assert_eq!(IpcPerm::requested_mode(0), 0);
        assert_eq!(IpcPerm::requested_mode(0o400), IPC_R);
        assert_eq!(IpcPerm::requested_mode(0o040), IPC_R);
        assert_eq!(IpcPerm::requested_mode(0o004), IPC_R);
        assert_eq!(IpcPerm::requested_mode(0o200), IPC_W);
        assert_eq!(IpcPerm::requested_mode(0o640), IPC_R | IPC_W);
        assert_eq!(IpcPerm::requested_mode(0o666), IPC_R | IPC_W);
        // `IPC_CREAT`/`IPC_EXCL` ride in the same word and are not access.
        assert_eq!(IpcPerm::requested_mode(0o3000), 0);
        assert_eq!(IpcPerm::requested_mode(0o1600), IPC_R | IPC_W);
    }

    /// The two bits this kernel distinguishes.
    #[test]
    fn read_and_write_are_the_bits_ipcperms_compares() {
        assert_eq!(IPC_R, 0o4);
        assert_eq!(IPC_W, 0o2);
        let read_only = perm(0o400);
        assert!(read_only.may_access(OWNER, OWNER_GROUP, &[], IPC_R));
        assert!(!read_only.may_access(OWNER, OWNER_GROUP, &[], IPC_W));
        assert!(!read_only.may_access(OWNER, OWNER_GROUP, &[], IPC_R | IPC_W));
    }
}

/// The wire layout of [`IpcPerm`], which is Linux's `struct ipc64_perm` and
/// the first 48 bytes of the three `*_ds` structs that `IPC_STAT` copies out.
///
/// Nothing pinned this. Every field is read and written by name, so swapping
/// two adjacent `u32`s -- `uid` for `gid`, `cuid` for `cgid` -- compiles
/// cleanly, passes every behaviour test in this crate, and quietly answers a
/// different question to `ipcs` and to every libc. Numbers from
/// `include/uapi/asm-generic/ipcbuf.h`.
#[cfg(test)]
mod ipc_perm_layout_tests {
    use super::IpcPerm;
    use core::mem::{align_of, offset_of, size_of};

    #[test]
    fn ipc64_perm_is_forty_eight_bytes_aligned_to_eight() {
        assert_eq!(size_of::<IpcPerm>(), 48);
        assert_eq!(align_of::<IpcPerm>(), 8);
    }

    #[test]
    fn the_key_and_the_four_credentials_come_before_the_mode() {
        assert_eq!(offset_of!(IpcPerm, key), 0);
        assert_eq!(offset_of!(IpcPerm, uid), 4);
        assert_eq!(offset_of!(IpcPerm, gid), 8);
        assert_eq!(offset_of!(IpcPerm, cuid), 12);
        assert_eq!(offset_of!(IpcPerm, cgid), 16);
        assert_eq!(offset_of!(IpcPerm, mode), 20);
    }

    #[test]
    fn the_sequence_number_covers_both_of_linuxs_shorts() {
        // `ipc64_perm` carries `unsigned short seq; unsigned short __pad2;`
        // at 24 and 26, and its `__pad1` is empty on x86_64 because
        // `__kernel_mode_t` is already four bytes wide. A little-endian `u32`
        // at 24 is those two: a sequence number below 65536 lands in bytes 24
        // and 25 and zeroes 26 and 27, which is what a zero `__pad2` is. The
        // two words after it are `__unused1` and `__unused2`.
        assert_eq!(offset_of!(IpcPerm, __seq), 24);
        assert_eq!(offset_of!(IpcPerm, __pad1), 32);
        assert_eq!(offset_of!(IpcPerm, __pad2), 40);
    }
}
