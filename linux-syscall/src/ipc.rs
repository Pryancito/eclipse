use super::*;
use crate::narrow::ipcbuf;
use alloc::vec::Vec;
use bitflags::*;
use linux_object::process::{CAP_IPC_OWNER, CAP_SYS_RESOURCE};
use linux_object::time::TimeSpec;
use numeric_enum_macro::numeric_enum;
use zircon_object::vm::*;

pub use linux_object::ipc::*;

/// POSIX message queues (`mq_open` and the rest).
mod mq;

/// `shmat(2)` attach flags (`linux/shm.h`).
const SHM_RDONLY: usize = 0o10000;

/// The most an attach may ever be `mprotect`ed to: without `WRITE` for a
/// `SHM_RDONLY` one.
fn shmat_ceiling(shmflg: usize) -> MMUFlags {
    if shmflg & SHM_RDONLY != 0 {
        MMUFlags::RXW - MMUFlags::WRITE
    } else {
        MMUFlags::RXW
    }
}
const SHM_RND: usize = 0o20000;
/// Replace any mapping already at `shmaddr`. Requires a non-NULL address
/// (`do_shmat`); with NULL it is EINVAL, not a silent "anywhere" attach.
const SHM_REMAP: usize = 0o40000;
/// Attach with `PROT_EXEC`. Linux maps without it otherwise; see
/// `shmat_flags_and_place` for why Eclipse does not narrow that yet.
const SHM_EXEC: usize = 0o100000;

/// `SHMLBA`: the boundary `SHM_RND` rounds a requested attach address down to.
/// Every architecture this kernel targets (x86-64, aarch64, riscv64) defines
/// `SHMLBA` as `PAGE_SIZE`; the arches where it is larger (to dodge D-cache
/// aliasing) are ones this kernel does not build for.
const SHMLBA: usize = PAGE_SIZE;

/// The access `semctl(2)` needs for `cmd`, or `None` when the command is not
/// `ipcperms`'s question at all.
///
/// `IPC_SET` and `IPC_RMID` are the two that are not: they ask who may
/// *change* the set, which is `may_control`, and they answer `EPERM`. The
/// rest split the way Linux splits them -- reading a value or the `semid_ds`
/// needs read, writing one needs write -- and answer `EACCES`.
fn semctl_access(cmd: &SemctlCmds) -> Option<u32> {
    match cmd {
        SemctlCmds::IPC_STAT
        | SemctlCmds::SEM_STAT
        | SemctlCmds::GETPID
        | SemctlCmds::GETVAL
        | SemctlCmds::GETALL
        | SemctlCmds::GETNCNT
        | SemctlCmds::GETZCNT => Some(IPC_R),
        SemctlCmds::SETVAL | SemctlCmds::SETALL => Some(IPC_W),
        // `SEM_STAT_ANY` is `SEM_STAT` without the permission check; the
        // table commands have no set to check against.
        SemctlCmds::IPC_RMID
        | SemctlCmds::IPC_SET
        | SemctlCmds::IPC_INFO
        | SemctlCmds::SEM_INFO
        | SemctlCmds::SEM_STAT_ANY => None,
    }
}

/// The access `shmat(2)` needs: read always, write unless the caller asked
/// for `SHM_RDONLY` (`do_shmat`: `S_IRUGO | (shmflg & SHM_RDONLY ? 0 :
/// S_IWUGO)`).
fn shmat_access(shmflg: usize) -> u32 {
    if shmflg & SHM_RDONLY != 0 {
        IPC_R
    } else {
        IPC_R | IPC_W
    }
}

/// Where `shmat` puts the segment.
#[derive(Debug, PartialEq, Eq)]
enum ShmatPlace {
    /// `addr == 0`: let the kernel choose the address.
    Anywhere,
    /// A specific address the caller asked for (already rounded when
    /// `SHM_RND` was set).
    At(VirtAddr),
}

/// An explicit attach address, or `EPERM` when it is under
/// `vm.mmap_min_addr`.
///
/// `shmat` reached `Vmar::map`, which applies no floor, so this was the one
/// mapping call in the Linux personality that could put a page at address 0
/// -- `shmat(id, (void *) 1, SHM_RND)` rounds to 0, and an attach there maps
/// the segment over the null page: the process loses its NULL-dereference
/// protection for good, and every pointer into the segment is a pointer
/// userspace and this kernel's own syscall checks read as NULL. Linux refuses
/// it in `security_mmap_addr`, which `do_shmat` reaches through `MAP_FIXED`,
/// with `EPERM` for a caller without `CAP_SYS_RAWIO`.
fn rounded_attach_addr(addr: VirtAddr) -> Result<VirtAddr, LxError> {
    if addr < crate::vm::MMAP_MIN_ADDR {
        return Err(LxError::EPERM);
    }
    Ok(addr)
}

/// Decide the mapping permissions and placement for one
/// `shmat(id, addr, shmflg)`.
///
/// Pure, so the whole of shmat's flag handling is unit-testable without an
/// address space -- and it needed testing, because the old code answered
/// every attach with one fixed set of flags and ignored `addr` outright.
///
/// `USER` is never optional. `VmMapping::handle_page_fault` requires the
/// page's recorded flags to contain the whole fault mask, and a ring-3 access
/// always faults with `USER` set -- so a mapping recorded without it answers
/// the very first store with `ACCESS_DENIED`, and the process takes
/// `SIGSEGV`. `sys_mmap` has always included it; this path did not, and nobody
/// noticed for as long as the segment `shmat` attached was the wrong one
/// anyway (shm ids were per-process until #1318). The first build where
/// MIT-SHM attached the right segment was the first build where an X client
/// got as far as writing into it:
///
/// ```text
/// unhandled page fault @ 0x11937000(WRITE | USER)
///     [anon+0x0 in map 0x11937000-0x1199b000]: ACCESS_DENIED,
///     proc=glxgears pc=... [libgallium.so+0x7e0859] -> SIGSEGV
/// ```
///
/// `rep stos` zeroing the freshly attached 400 KiB image, from `glxgears`
/// and `eglgears_x11` alike, at the first byte.
///
/// `SHM_RDONLY` is the correctness fix this function exists for: an attach
/// that asks for read-only used to be handed a writable mapping, so a program
/// that attached a segment read-only and then wrote to it succeeded silently
/// where it must take `SIGSEGV`. `EXECUTE` is kept unconditionally, as the old
/// fixed flags had it -- narrowing it to `SHM_EXEC` is a separate change with
/// its own W^X risk (the graphics stack attaches every MIT-SHM image here).
/// `SHM_EXEC` is already read, so that narrowing is dropping `EXECUTE` from
/// the base flags and nothing else.
fn shmat_flags_and_place(shmflg: usize, addr: VirtAddr) -> Result<(MMUFlags, ShmatPlace), LxError> {
    let mut flags = MMUFlags::READ | MMUFlags::EXECUTE | MMUFlags::USER;
    if shmflg & SHM_RDONLY == 0 {
        flags |= MMUFlags::WRITE;
    }
    // `do_shmat`: `PROT_EXEC` only with `SHM_EXEC`. A no-op today, because
    // the base flags above carry `EXECUTE` for every attach; see the note.
    if shmflg & SHM_EXEC != 0 {
        flags |= MMUFlags::EXECUTE;
    }

    let place = if addr == 0 {
        // shmat(2): "If shmaddr is NULL, the system chooses a suitable
        // (unused) page-aligned address." This is the case MIT-SHM uses.
        // SHM_REMAP needs a concrete range to take over; with NULL it is
        // EINVAL (`do_shmat`), not a free placement that ignores the flag.
        if shmflg & SHM_REMAP != 0 {
            return Err(LxError::EINVAL);
        }
        ShmatPlace::Anywhere
    } else if shmflg & SHM_RND != 0 {
        // "the attach occurs at the address rounded down to the nearest
        // multiple of SHMLBA."
        ShmatPlace::At(rounded_attach_addr(addr & !(SHMLBA - 1))?)
    } else if addr.is_multiple_of(SHMLBA) {
        ShmatPlace::At(rounded_attach_addr(addr)?)
    } else {
        // A non-aligned address without SHM_RND is EINVAL -- not, as before,
        // silently mapped somewhere else.
        return Err(LxError::EINVAL);
    };
    Ok((flags, place))
}

/// Syscalls of inter-process communication and System V semaphore Set operation.
///
/// # Menu
///
/// - [`semget`](Self::sys_semget)
/// - [`semop`](Self::sys_semop)
/// - [`semctl`](Self::sys_semctl)
/// - [`shmget`](Self::sys_shmget)
/// - [`shmat`](Self::sys_shmat)
/// - [`shmdt`](Self::sys_shmdt)
/// - [`shmctl`](Self::sys_shmctl)
impl Syscall<'_> {
    /// Get a System V semaphore set identifier
    /// (see [linux man semget(2)](https://www.man7.org/linux/man-pages/man2/semget.2.html)).
    ///
    /// The `sys_semget` system call returns
    /// the System V semaphore set identifier associated with the argument `key`.
    /// It may be used either to obtain the identifier of a previously created semaphore set
    /// (when `flags` is zero and `key` is not zero),
    /// or to create a new set.
    ///
    /// A new set of `nsems` (number of semaphores) semaphores is created if `key` is zero
    /// or if no existing semaphore set is associated with `key` and `IpcGetFlag::CREAT` is specified in `semflg`.
    ///
    /// If `flags` specifies both `IpcGetFlag::CREAT` and `IpcGetFlag::EXCLUSIVE`
    /// and a semaphore set already exists for key, then `sys_semget` fails with [`EEXIST`](LxError::EEXIST).
    /// (This is analogous to the effect of the combination `OpenFlags::CREATE | OpenFlags::EXCLUSIVE` for [`sys_open`](Self::sys_open).)
    ///
    /// Upon creation, the least significant 9 bits of the argument `flags` define
    /// the permissions (for owner, group, and others) for the semaphore set.
    /// These bits have the same format, and the same meaning, as the `mode` argument of [`sys_open`](Self::sys_open)
    /// (though the execute permissions are not meaningful for semaphores,
    /// and write permissions mean permission to alter semaphore values).
    ///
    /// When creating a new semaphore set, `sys_semget` initializes the set's associated data structure,
    /// semid_ds (see [`sys_semctl`](Self::sys_semctl)), as follows:
    ///
    /// - sem_perm.cuid and sem_perm.uid are set to the effective user ID of the calling process.
    /// - sem_perm.cgid and sem_perm.gid are set to the effective group ID of the calling process.
    /// - The least significant 9 bits of sem_perm.mode are set to the least significant 9 bits of `flags`.
    /// - sem_nsems is set to the value of nsems.
    /// - sem_otime is set to 0.
    /// - sem_ctime is set to the current time.
    ///
    /// The argument nsems can be 0 (a don't care) when a semaphore set is not being created.
    /// Otherwise, nsems must be greater than 0 and
    /// less than or equal to the maximum number of semaphores per semaphore set (`SEMMSL`, 32000).
    ///
    /// If the semaphore set already exists, the permissions are verified.
    pub fn sys_semget(&self, key: usize, nsems: usize, flags: usize) -> SysResult {
        info!("semget: key: {} nsems: {} flags: {:#x}", key, nsems, flags);
        let nsems = semget_nsems(nsems)?;
        let proc = self.linux_process();
        let sem_array = SemArray::get_or_create(
            key as u32,
            nsems,
            flags,
            proc.euid(),
            proc.egid(),
            &proc.groups(),
        )?;
        // The id is system-wide and the registry is what keeps the set alive
        // past this process, per sysvipc(7). See `sem_register`.
        let id = linux_object::ipc::sem_register(&sem_array)?;
        self.linux_process().semaphores_add(id, sem_array);
        Ok(id)
    }

    /// System V semaphore operations
    /// (see [linux man semop(2)](https://www.man7.org/linux/man-pages/man2/semop.2.html)).
    ///
    /// `semop` performs operations on selected semaphores in the set indicated by `id`.
    /// An array `[SemBuf; num_ops]` pointed to by `ops` specifies an operation to be performed on a single semaphore.
    /// The declaration of `SemBuf` is like this:
    ///
    /// ```rust
    /// struct SemBuf {
    ///    num: u16,
    ///    op: i16,
    ///    flags: i16,
    /// }
    /// ```
    ///
    /// Flags recognized in `SemBuf::flags` are `SemFlags::IPC_NOWAIT` and `SemFlags::SEM_UNDO`.
    /// If an operation specifies `SEM_UNDO`, it will be automatically undone when the process terminates.
    ///
    /// Each operation is performed on the `SemBuf::num`-th semaphore of the semaphore set,
    /// where the first semaphore of the set is numbered 0.
    /// There are two types of operation, distinguished by the value of `SemBuf::op`.
    ///
    /// - If `op` is +1, see [`acquire`](linux_object::sync::Semaphore::acquire).
    /// - If `op` is -1, see [`release`](linux_object::sync::Semaphore::release).
    pub async fn sys_semop(&self, id: usize, ops: UserInPtr<SemBuf>, num_ops: usize) -> SysResult {
        self.semtimedop(id, ops, num_ops, None).await
    }

    /// `semtimedop(2)`: [`Self::sys_semop`] that waits at most `timeout`
    /// (a relative `struct timespec`, null for no limit) and answers
    /// `EAGAIN` when it runs out. glibc's `semop` is this call with a null
    /// timeout, so every glibc program that uses a SysV semaphore comes here
    /// (Steam's client did, and got `ENOSYS`).
    pub async fn sys_semtimedop(
        &self,
        id: usize,
        ops: UserInPtr<SemBuf>,
        num_ops: usize,
        timeout: UserInPtr<TimeSpec>,
    ) -> SysResult {
        // `ksys_semtimedop` copies the timeout in before anything else.
        let timeout = if timeout.is_null() {
            None
        } else {
            Some(self.get_narrow(&timeout)?)
        };
        self.semtimedop(id, ops, num_ops, timeout).await
    }

    async fn semtimedop(
        &self,
        id: usize,
        ops: UserInPtr<SemBuf>,
        num_ops: usize,
        timeout: Option<TimeSpec>,
    ) -> SysResult {
        info!("semop: id: {}", id);
        // semop(2): EINVAL for an empty array, E2BIG for one over SEMOPM.
        // Checked before reading the pointer, as Linux does.
        let num_ops = semop_count(num_ops)?;
        // The kernel's copy, read once: the call may sleep and plan again,
        // and what it plans from must not be memory the caller can change
        // or unmap meanwhile.
        let ops = ops.read_array(num_ops)?;
        let ops = &ops[..];
        // `do_semtimedop` judges the timeout after copying the operations:
        // a negative or non-normalized one is EINVAL. The wait is measured
        // from here.
        let deadline = match timeout {
            Some(ts) => Some(kernel_hal::timer::deadline_after(ts.try_into_duration()?)),
            None => None,
        };
        // `find_alloc_undo` makes the caller's undo list before it looks
        // for the set, so a `semop` that then fails leaves one too.
        let undo = |op: &SemBuf| sem_flags(op.flags).is_ok_and(|f| f.contains(SemFlags::SEM_UNDO));
        if ops.iter().any(undo) {
            self.linux_process().semaphores_make_undo_list();
        }

        let sem_array = self
            .linux_process()
            .semaphores_get(id)
            .ok_or(LxError::EINVAL)?;
        // `do_semtimedop` finds the highest `sem_num` of the whole array and
        // answers EFBIG before the permission check and before any wait, so
        // a bad index late in the array cannot leave the caller blocked on
        // an earlier operation forever.
        if ops.iter().any(|op| op.num as usize >= sem_array.len()) {
            return Err(LxError::EFBIG);
        }
        // An operation that changes a semaphore needs write; one that only
        // waits for zero needs read (`semop` -> `ipcperms`). Nothing asked
        // before, so naming the id was the whole check.
        let alter = ops.iter().any(|op| op.op != 0);
        let proc = self.linux_process();
        if !sem_array.may_access_cap(
            proc.capable(CAP_IPC_OWNER),
            proc.euid(),
            proc.egid(),
            &proc.groups(),
            if alter { IPC_W } else { IPC_R },
        ) {
            return Err(LxError::EACCES);
        }
        let pid = self.zircon_process().id() as usize;

        loop {
            // Plan and apply under the set-wide lock, so the whole array lands
            // as one unit or not at all -- semop(2)'s central promise, and the
            // one the old op-at-a-time loop broke: it applied each operation as
            // it went, so a `[+1, -2]` that had to block left the `+1` visible
            // to every other process and then waited forever holding it.
            let blocked_on = {
                let _guard = sem_array.semop_guard();
                let snapshot = sem_array.snapshot()?;
                let values = try_collect(snapshot.iter().map(|&(v, _)| v))?;
                let proc = self.linux_process();
                let semadj = |num: u16| proc.semaphores_undo(id, num);
                match plan_semop_with_undo(&values, ops, &semadj)? {
                    SemopPlan::Apply(new_values) => {
                        for (idx, value) in new_values {
                            // Every index came out of `plan_semop`, which
                            // bounds-checked it against this same snapshot.
                            if let Some(sem) = sem_array.get_sem(idx) {
                                sem.set(value);
                                sem.set_pid(pid);
                            }
                        }
                        for &SemBuf { num, op, flags } in ops {
                            // `perform_atomic_semop` records the caller on
                            // every semaphore an operation names, a
                            // wait-for-zero too, whose value does not move
                            // (gVisor `SemCtlGetPid`).
                            if let Some(sem) = sem_array.get_sem(num as usize) {
                                sem.set_pid(pid);
                            }
                            if sem_flags(flags).unwrap().contains(SemFlags::SEM_UNDO) {
                                self.linux_process().semaphores_add_undo(id, num, op);
                            }
                        }
                        // `sem_otime` is the time of the last SUCCESSFUL
                        // operation (`do_smart_update`), and it used to be
                        // stamped before the loop: a `semop` that answered
                        // ERANGE or EAGAIN, or one that blocked for ever,
                        // moved it. `ipcs -s`, and any watchdog that reads it
                        // to tell "this set is in use" from "this set is
                        // wedged", got the wrong answer.
                        sem_array.otime();
                        return Ok(0);
                    }
                    // Nothing was applied. Remember which semaphore is in
                    // the way, at what generation (so the wait below cannot
                    // miss a change that lands in between), and whether the
                    // blocking operation asked not to wait.
                    SemopPlan::WouldBlock { sem_num, op_index } => {
                        let nowait = sem_flags(ops[op_index].flags)
                            .unwrap()
                            .contains(SemFlags::IPC_NOWAIT);
                        (sem_num, snapshot[sem_num].1, nowait, ops[op_index].op == 0)
                    }
                }
            };

            let (sem_num, generation, nowait, for_zero) = blocked_on;
            if nowait {
                // semop(2): with IPC_NOWAIT the call "fails with errno set to
                // EAGAIN" rather than blocking. It used to answer ENOSYS,
                // which is not a "try again later" at all -- a caller probing
                // a semaphore without blocking read it as "this kernel has no
                // semaphores" and gave up for good.
                return Err(LxError::EAGAIN);
            }
            let sem = sem_array.get_sem(sem_num).ok_or(LxError::EFBIG)?;
            // `semncnt`/`semzcnt` count the caller on the semaphore of the
            // operation it is blocked on, for as long as it waits.
            let _waiting = sem.count_waiter(for_zero);
            sem.wait_for_change_until(generation, deadline).await?;
        }
    }

    /// System V semaphore control operations
    /// (see [linux man semctl(2)](https://www.man7.org/linux/man-pages/man2/semctl.2.html)).
    ///
    /// `semctl` performs the control operation specified by cmd
    /// on the System V semaphore set identified by `id`,
    /// or on the `num`-th semaphore of that set
    /// (The semaphores in a set are numbered starting at 0).
    ///
    /// TODO
    pub fn sys_semctl(&self, id: usize, num: usize, cmd: usize, arg: usize) -> SysResult {
        info!(
            "semctl: id: {}, num: {}, cmd: {} arg: {:#x}",
            id, num, cmd, arg
        );
        let cmd = match SemctlCmds::try_from(cmd) {
            Ok(t) => t,
            Err(_) => {
                error!("invalid semctl cmd: {}", cmd);
                return Err(LxError::EINVAL);
            }
        };
        // Before the set is looked up, as Linux does: `ksys_semctl` copies
        // `IPC_SET`'s buffer in (EFAULT), and `semctl_setval` judges the
        // value (ERANGE) before it finds the set.
        let set_ds = match cmd {
            SemctlCmds::IPC_SET => Some(ipcbuf::get_semid_ds(self.narrow_abi(), arg)?),
            _ => None,
        };
        let setval = match cmd {
            SemctlCmds::SETVAL => Some(setval_from_arg(arg)?),
            _ => None,
        };
        // As in `shmctl`: what the first argument names depends on the
        // command, and looking it up as an id first made `semctl(0, 0,
        // SEM_INFO)` EINVAL (busybox `ipcs -s`: "kernel not configured").
        let (id, sem_array) = match semctl_subject(cmd, id) {
            IpcSubject::Table => {
                let (sets, sems) = linux_object::ipc::sem_totals();
                let mut ptr: UserOutPtr<SemInfo> = UserOutPtr::from(arg);
                ptr.write(SemInfo::linux_limits(
                    cmd == SemctlCmds::SEM_INFO,
                    sets,
                    sems,
                ))?;
                return Ok(ipc_info_result(linux_object::ipc::sem_max_index()));
            }
            IpcSubject::Index(idx) => {
                linux_object::ipc::sem_at_index(idx).ok_or(LxError::EINVAL)?
            }
            IpcSubject::Id(id) => (
                id,
                self.linux_process()
                    .semaphores_get(id)
                    .ok_or(LxError::EINVAL)?,
            ),
        };
        // `semctl_setval` checks the semaphore number before the
        // permissions; the other per-semaphore commands ask permission
        // first (`semctl_main`).
        if cmd == SemctlCmds::SETVAL && sem_array.get_sem(num).is_none() {
            return Err(LxError::EINVAL);
        }
        if let Some(want) = semctl_access(&cmd) {
            let proc = self.linux_process();
            if !sem_array.may_access_cap(
                proc.capable(CAP_IPC_OWNER),
                proc.euid(),
                proc.egid(),
                &proc.groups(),
                want,
            ) {
                return Err(LxError::EACCES);
            }
        }
        match cmd {
            SemctlCmds::IPC_RMID => {
                if !sem_array.may_control(self.linux_process().euid()) {
                    return Err(LxError::EPERM);
                }
                sem_array.remove();
                linux_object::ipc::sem_unregister(id);
                self.linux_process().semaphores_remove(id);
                Ok(0)
            }
            SemctlCmds::IPC_SET => {
                // arg is struct semid_ds, at the WIDTH OF THE CALLER: 64
                // bytes to a 32-bit process and 104 here, and not the same
                // fields in smaller words either. See
                // [`crate::narrow::ipcbuf`].
                let ds = set_ds.ok_or(LxError::EFAULT)?;
                // update IpcPerm
                sem_array.set(&ds, self.linux_process().euid())?;
                sem_array.ctime();
                Ok(0)
            }
            SemctlCmds::IPC_STAT | SemctlCmds::SEM_STAT | SemctlCmds::SEM_STAT_ANY => {
                // arg is struct semid_ds, at the caller's width.
                let ds = *sem_array.semid_ds.lock();
                ipcbuf::put_semid_ds(self.narrow_abi(), arg, ds)?;
                Ok(ipc_stat_result(cmd != SemctlCmds::IPC_STAT, id))
            }
            // The two whole-set commands: `arg.array` is `unsigned short[nsems]`.
            // Both fell into the per-semaphore arm below and were EINVAL, so a
            // set could be initialised only one `SETVAL` at a time and never
            // read back at once.
            SemctlCmds::GETALL => {
                let values = {
                    let _atomic = sem_array.semop_guard();
                    getall_values(&sem_array.snapshot()?)?
                };
                let mut ptr: UserOutPtr<u16> = UserOutPtr::from(arg);
                ptr.write_array(&values)?;
                Ok(0)
            }
            SemctlCmds::SETALL => {
                let ptr: UserInPtr<u16> = UserInPtr::from(arg);
                let raw = ptr.read_array(sem_array.len())?;
                // Every value is judged before any is applied: an out-of-range
                // one is ERANGE and the set is untouched.
                let values = setall_values(&raw)?;
                let pid = self.zircon_process().id() as usize;
                {
                    let _atomic = sem_array.semop_guard();
                    for (i, &value) in values.iter().enumerate() {
                        if let Some(sem) = sem_array.get_sem(i) {
                            // `semctl_main`: every process's semadj for
                            // each semaphore set is cleared.
                            sem.set(value);
                            sem.clear_adjustments();
                            sem.set_pid(pid);
                        }
                    }
                }
                sem_array.ctime();
                Ok(0)
            }
            _ => {
                // `num` comes from userspace. This used to index the set
                // directly, so `semctl(id, 9999, GETVAL)` from any process was
                // a kernel panic; semctl(2) says EINVAL. Its sibling `semop`
                // had the check all along — see `SemArray::get_sem`.
                let sem = sem_array.get_sem(num).ok_or(LxError::EINVAL)?;
                match cmd {
                    SemctlCmds::GETPID => Ok(sem.get_pid()),
                    SemctlCmds::GETVAL => Ok(sem.get() as usize),
                    SemctlCmds::GETNCNT => Ok(sem.get_ncnt()),
                    SemctlCmds::GETZCNT => Ok(sem.get_zcnt()),
                    SemctlCmds::SETVAL => {
                        let value = setval.ok_or(LxError::ERANGE)?;
                        // Under the set-wide lock, as `semctl_main` holds
                        // `sem_lock(sma)` for `SETVAL` exactly as for `SETALL`
                        // -- and as `GETALL` and `SETALL` do here. Without it
                        // the write was simply lost: `sys_semop` plans against
                        // a snapshot and then writes ABSOLUTE values under that
                        // lock, so a `SETVAL` landing between another process's
                        // snapshot and its apply is overwritten by a value
                        // computed from the state before it. Userspace saw
                        // `semctl(id, n, SETVAL, 0)` -- the usual "reset the
                        // lock" -- take effect and then revert on its own.
                        let _atomic = sem_array.semop_guard();
                        sem.set(value);
                        // `semctl_setval`: and every process's semadj for it.
                        sem.clear_adjustments();
                        sem.set_pid(self.zircon_process().id() as usize);
                        drop(_atomic);
                        sem_array.ctime();
                        Ok(0)
                    }
                    _ => {
                        warn!("unsupported semctl cmd: {:?}", cmd);
                        Err(LxError::EINVAL)
                    }
                }
            }
        }
    }

    /// Get a System V message queue identifier
    /// (see [linux man msgget(2)](https://www.man7.org/linux/man-pages/man2/msgget.2.html)).
    ///
    /// Queue ids are global and the queue persists until `IPC_RMID`, per
    /// sysvipc(7); `key == 0` is `IPC_PRIVATE`.
    pub fn sys_msgget(&self, key: usize, msgflg: usize) -> SysResult {
        info!("msgget: key={}, flags={:#x}", key, msgflg);
        let proc = self.linux_process();
        msg_get(key as u32, msgflg, proc.euid(), proc.egid(), &proc.groups())
    }

    /// Append a message to a System V queue
    /// (see [linux man msgsnd(2)](https://www.man7.org/linux/man-pages/man2/msgsnd.2.html)).
    ///
    /// `msgp` points at `struct msgbuf { long mtype; char mtext[]; }`. A full
    /// queue blocks the caller (interruptibly) unless `IPC_NOWAIT` asks for
    /// `EAGAIN`; a queue removed mid-wait answers `EIDRM`.
    pub async fn sys_msgsnd(
        &self,
        id: usize,
        msgp: usize,
        msgsz: usize,
        msgflg: usize,
    ) -> SysResult {
        self.msgsnd_at(id, msgp, msgsz, msgflg, self.narrow_abi())
            .await
    }

    /// `msgsnd`, with the width of the `struct msgbuf` header given rather
    /// than asked of the process.
    ///
    /// `struct msgbuf` is `{ long mtype; char mtext[]; }`, so on i386 the
    /// type is FOUR bytes and the payload starts at `msgp + 4`. Read eight,
    /// and `mtype` is the real type with the first four payload bytes above
    /// it --- which for any ordinary small type is a huge positive number
    /// rather than an error --- and every byte of the message is then taken
    /// from four bytes too far along. See [`crate::compat32::ipc`].
    pub(crate) async fn msgsnd_at(
        &self,
        id: usize,
        msgp: usize,
        msgsz: usize,
        msgflg: usize,
        abi32: bool,
    ) -> SysResult {
        info!(
            "msgsnd: id={}, msgp={:#x}, msgsz={}, flags={:#x}, abi32={}",
            id, msgp, msgsz, msgflg, abi32
        );
        // `ksys_msgsnd` reads `mtype` (EFAULT) before `do_msgsnd` judges
        // the size.
        let mtype = read_mtype(msgp, abi32)?;
        if msgsz > linux_object::ipc::current_ns().limits.msgmax() {
            return Err(LxError::EINVAL);
        }
        // msgsnd(2): the type must be strictly positive.
        if mtype < 1 {
            return Err(LxError::EINVAL);
        }
        let data = UserInPtr::<u8>::from(msgp + mtype_len(abi32)).read_array(msgsz)?;
        let queue = msg_queue(id).ok_or(LxError::EINVAL)?;
        let proc = self.linux_process();
        if !queue.may_access_cap(
            proc.capable(CAP_IPC_OWNER),
            proc.euid(),
            proc.egid(),
            &proc.groups(),
            IPC_W,
        ) {
            return Err(LxError::EACCES);
        }
        let sender = self.zircon_process().id() as u32;
        loop {
            // A full queue parks the caller on the queue itself: `try_send`
            // hands back the generation it looked at, and `wait_for_change`
            // returns when a receive makes room, when `IPC_RMID` runs
            // (`EIDRM`) or when a signal arrives (`EINTR`). This used to be a
            // 5 ms sleep-and-look-again.
            let since = match queue.try_send(mtype, &data, sender) {
                Ok(()) => return Ok(0),
                Err(MsgSendError::Removed) => return Err(LxError::EIDRM),
                Err(MsgSendError::NoMemory) => return Err(LxError::ENOMEM),
                Err(MsgSendError::Full(since)) => {
                    if msgflg & IPC_NOWAIT != 0 {
                        return Err(LxError::EAGAIN);
                    }
                    since
                }
            };
            queue.wait_for_change(since).await?;
        }
    }

    /// Take a message from a System V queue
    /// (see [linux man msgrcv(2)](https://www.man7.org/linux/man-pages/man2/msgrcv.2.html)).
    ///
    /// `msgtyp` selects the message (0 = first; >0 = that type, inverted by
    /// `MSG_EXCEPT`; <0 = lowest type ≤ |msgtyp|); `MSG_NOERROR` truncates an
    /// oversized message instead of failing with `E2BIG`. Returns the number
    /// of payload bytes copied.
    #[allow(clippy::too_many_arguments)]
    pub async fn sys_msgrcv(
        &self,
        id: usize,
        msgp: usize,
        msgsz: usize,
        msgtyp: isize,
        msgflg: usize,
    ) -> SysResult {
        self.msgrcv_at(id, msgp, msgsz, msgtyp, msgflg, self.narrow_abi())
            .await
    }

    /// `msgrcv`, with the width of the `struct msgbuf` header given rather
    /// than asked of the process: the same split as [`Self::msgsnd_at`], and
    /// here it is a WRITE, so the wrong width puts four bytes of zero where
    /// the caller's first payload bytes belong.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn msgrcv_at(
        &self,
        id: usize,
        msgp: usize,
        msgsz: usize,
        msgtyp: isize,
        msgflg: usize,
        abi32: bool,
    ) -> SysResult {
        info!(
            "msgrcv: id={}, msgp={:#x}, msgsz={}, msgtyp={}, flags={:#x}, abi32={}",
            id, msgp, msgsz, msgtyp, msgflg, abi32
        );
        // `do_msgrcv`'s order: `msqid < 0 || (long) bufsz < 0` is EINVAL,
        // then `MSG_COPY` (whose `prepare_copy` is ENOSYS without
        // `CONFIG_CHECKPOINT_RESTORE`), and only THEN the lookup and the
        // permission. `MSG_COPY` used to be looked at last, so a queue the
        // caller could not read answered EACCES where Linux says ENOSYS.
        if (id as i32) < 0 {
            return Err(LxError::EINVAL);
        }
        let msgsz = msgrcv_bufsz(msgsz)?;
        let copy = msgrcv_copy_flags(msgflg)?;
        let queue = msg_queue(id).ok_or(LxError::EINVAL)?;
        let proc = self.linux_process();
        if !queue.may_access_cap(
            proc.capable(CAP_IPC_OWNER),
            proc.euid(),
            proc.egid(),
            &proc.groups(),
            IPC_R,
        ) {
            return Err(LxError::EACCES);
        }
        let noerror = msgflg & MSG_NOERROR != 0;
        if copy {
            // `copy_msg` into a buffer of `msgsz`: a longer message is
            // E2BIG, and with MSG_NOERROR EINVAL, as it is never cut.
            return match queue.try_copy(msgtyp, msgsz) {
                Ok((mtype, data)) => {
                    write_mtype(msgp, mtype, abi32)?;
                    UserOutPtr::<u8>::from(msgp + mtype_len(abi32)).write_array(&data)?;
                    Ok(data.len())
                }
                Err(MsgRecvError::Removed) => Err(LxError::EIDRM),
                Err(MsgRecvError::TooBig) if noerror => Err(LxError::EINVAL),
                Err(MsgRecvError::TooBig) => Err(LxError::E2BIG),
                Err(MsgRecvError::NoMsg(_)) => Err(LxError::ENOMSG),
            };
        }
        let receiver = self.zircon_process().id() as u32;
        let except = msgflg & MSG_EXCEPT != 0;
        loop {
            // Same shape as `msgsnd`: park on the queue's own generation
            // until a message lands, instead of a 5 ms sleep-and-look-again.
            let since = match queue.try_recv(msgtyp, msgsz, noerror, except, receiver) {
                Ok((mtype, data)) => {
                    write_mtype(msgp, mtype, abi32)?;
                    UserOutPtr::<u8>::from(msgp + mtype_len(abi32)).write_array(&data)?;
                    return Ok(data.len());
                }
                Err(MsgRecvError::Removed) => return Err(LxError::EIDRM),
                Err(MsgRecvError::TooBig) => return Err(LxError::E2BIG),
                Err(MsgRecvError::NoMsg(since)) => {
                    if msgflg & IPC_NOWAIT != 0 {
                        return Err(LxError::ENOMSG);
                    }
                    since
                }
            };
            queue.wait_for_change(since).await?;
        }
    }

    /// System V message queue control operations
    /// (see [linux man msgctl(2)](https://www.man7.org/linux/man-pages/man2/msgctl.2.html)).
    pub fn sys_msgctl(&self, id: usize, cmd: usize, buf: usize) -> SysResult {
        info!("msgctl: id={}, cmd={}, buf={:#x}", id, cmd, buf);
        match cmd {
            IPC_RMID => msg_remove(id, self.linux_process().euid()).map(|_| 0),
            IPC_SET => {
                // `msg_qbytes` is the one field read back in, and it is at
                // offset 68 to a 32-bit caller against 88 here --- which is
                // also the whole LENGTH of the narrow structure, so reading
                // at the native offset reads past the end of the caller's
                // buffer. Read before the lookup, as `ksys_msgctl` copies it
                // in first (EFAULT before EINVAL).
                let ds = ipcbuf::get_msqid_ds(self.narrow_abi(), buf)?;
                let queue = msg_queue(id).ok_or(LxError::EINVAL)?;
                let proc = self.linux_process();
                queue.set_with(&ds, proc.euid(), proc.capable(CAP_SYS_RESOURCE))?;
                Ok(0)
            }
            IPC_STAT | MSG_STAT | MSG_STAT_ANY => {
                // The two `MSG_STAT`s take an index, not an id, and answer
                // the id (`ipcs -q` walks the table with them); neither
                // existed. `MSG_STAT_ANY` skips the permission check.
                let (id, queue) = match msgctl_subject(cmd, id) {
                    IpcSubject::Index(idx) => {
                        linux_object::ipc::msg_at_index(idx).ok_or(LxError::EINVAL)?
                    }
                    _ => (id, msg_queue(id).ok_or(LxError::EINVAL)?),
                };
                let proc = self.linux_process();
                if cmd != MSG_STAT_ANY
                    && !queue.may_access_cap(
                        proc.capable(CAP_IPC_OWNER),
                        proc.euid(),
                        proc.egid(),
                        &proc.groups(),
                        IPC_R,
                    )
                {
                    return Err(LxError::EACCES);
                }
                ipcbuf::put_msqid_ds(self.narrow_abi(), buf, queue.stat())?;
                Ok(ipc_stat_result(cmd != IPC_STAT, id))
            }
            IPC_INFO | MSG_INFO => {
                let (queues, bytes, messages) = linux_object::ipc::msg_totals();
                UserOutPtr::from(buf).write(MsgInfo::linux_limits(
                    cmd == MSG_INFO,
                    queues,
                    bytes,
                    messages,
                ))?;
                Ok(ipc_info_result(linux_object::ipc::msg_max_index()))
            }
            _ => {
                warn!("msgctl: unsupported cmd {}", cmd);
                Err(LxError::EINVAL)
            }
        }
    }

    /// Allocates a System V shared memory segment
    /// (see [linux man shmget(2)](https://www.man7.org/linux/man-pages/man2/shmget.2.html)).
    ///
    /// `shmget` returns the identifier of the System V shared memory segment
    /// associated with the value of the argument key: an existing segment
    /// for a known key (`EEXIST` under `IPC_CREAT | IPC_EXCL`, `ENOENT`
    /// without `IPC_CREAT`), a new one for `IPC_PRIVATE` or a new key with
    /// `IPC_CREAT`. See `ShmIdentifier::new_shared_guard`.
    pub fn sys_shmget(&self, key: usize, size: usize, shmflg: usize) -> SysResult {
        info!(
            "shmget: key: {}, size: {}, shmflg: {:#x}",
            key, size, shmflg
        );

        let proc = self.linux_process();
        let shared_guard = ShmIdentifier::new_shared_guard(
            key as u32,
            size,
            shmflg,
            self.zircon_process().id() as u32,
            proc.euid(),
            proc.egid(),
            &proc.groups(),
        )?;
        // The id is system-wide: `shmget` hands out a number that names the
        // same segment in every process, because passing it to another
        // program is the whole mechanism. See `shm_register`.
        let id = linux_object::ipc::shm_register(&shared_guard)?;
        self.linux_process().shm_add(id, shared_guard);
        Ok(id)
    }

    /// System V shared memory operations
    /// (see [linux man shmat(2)](https://www.man7.org/linux/man-pages/man2/shmat.2.html)).
    ///
    /// `shmat` attaches the System V shared memory segment identified by `id`
    /// to the address space of the calling process.
    /// The attaching address is specified by `addr`.
    /// If `addr` is zero, the system chooses a suitable page-aligned address to attach the segment.
    pub fn sys_shmat(&self, id: usize, addr: VirtAddr, shmflg: usize) -> SysResult {
        // mmap_lock (LinuxProcess::aspace_lock): shmat maps into the address
        // space — a layout mutation a concurrent fork must not race. Taken
        // before the `inner`-touching shm lookup (global lock order).
        let mm = self.linux_process().aspace_lock();
        let _aspace = mm.lock();
        // Permissions and placement first, so a bad `addr` is rejected before
        // any lookup or mapping: read-only means read-only, a non-aligned
        // address without SHM_RND is EINVAL, and SHM_RND rounds down.
        let (flags, place) = shmat_flags_and_place(shmflg, addr)?;
        // Looked up system-wide, NOT in this process's own map: the id may
        // have been created by another program and passed here -- which is
        // what the X11 shared-memory extension does with every image.
        let guard = linux_object::ipc::shm_lookup(id).ok_or(LxError::EINVAL)?;
        {
            let proc = self.linux_process();
            if !guard.lock().may_access_cap(
                proc.capable(CAP_IPC_OWNER),
                proc.euid(),
                proc.egid(),
                &proc.groups(),
                shmat_access(shmflg),
            ) {
                return Err(LxError::EACCES);
            }
        }
        let proc = self.zircon_process();
        let vmar = proc.vmar();
        let vmo = guard.lock().shared_guard.clone();
        // `do_shmat()` maps through `do_mmap()`, so `RLIMIT_AS` holds here
        // as it does for `mmap`.
        if !self.may_expand_vm(&vmar, vmo.len(), None) {
            info!("shmat: {:#x} more bytes would pass RLIMIT_AS", vmo.len());
            return Err(LxError::ENOMEM);
        }
        info!(
            "shmat: id: {}, place = {:?}, size = {}, flags = {:?}",
            id,
            place,
            vmo.len(),
            flags
        );
        // A requested address is an offset into the process's root vmar, as
        // `sys_mmap` does for MAP_FIXED. `Anywhere` lets the kernel choose,
        // which is the MIT-SHM path and the only one that reached here before.
        // A huge-page segment goes on a huge page (`hugetlb_get_unmapped_area`):
        // anywhere on one, or `EINVAL` at an address off one.
        let huge = linux_object::hugetlb::is_huge(&vmo);
        let hp = linux_object::hugetlb::HPAGE_SIZE;
        let vmar_offset = match place {
            ShmatPlace::Anywhere if huge => Some(
                vmar.free_offset_aligned(vmo.len(), hp, crate::vm::MMAP_MIN_ADDR, self.task_max())
                    .map_err(|_| LxError::ENOMEM)?,
            ),
            ShmatPlace::Anywhere => None,
            ShmatPlace::At(want) if huge && !want.is_multiple_of(hp) => {
                return Err(LxError::EINVAL)
            }
            ShmatPlace::At(want) => Some(want - vmar.addr()),
        };
        // Through `map_ext_min` with `MMAP_MIN_ADDR`, exactly as `sys_mmap`
        // does: `Vmar::map` applies no floor, and the VMAR's first-fit search
        // starts at 0, so the first `shmat(id, NULL, 0)` in a fresh process
        // could be placed AT address 0. That is the MIT-SHM path -- every X
        // client attaches its image with a null `shmaddr` -- and the result is
        // what the floor was added to `mmap` for: userspace holds 0 as a valid
        // pointer, every syscall null-check answers EFAULT, and the null page
        // is mapped for the life of the process.
        // The ceiling, like `mmap`'s: `shmat` is the fourth place a process is
        // handed an address, and a 32-bit one cannot name a segment attached
        // above its address space any more than it can name a mapping there.
        // See `Syscall::task_max`.
        //
        // The attachment is counted BEFORE the map, while the id is checked
        // to still name the segment, as `do_shmat` does `shm_nattch++`
        // before `do_mmap`. Counted after, an `IPC_RMID` racing the map saw
        // nobody attached, destroyed the id, and this attach then succeeded
        // on a segment no id named. See `shm_attach_reserve`.
        linux_object::ipc::shm_attach_reserve(id, &guard)?;
        let addr = match vmar.map_ext_within(
            vmar_offset,
            vmo.clone(),
            0,
            vmo.len(),
            // The ceiling, which `mprotect` cannot pass: a `SHM_RDONLY`
            // attach was checked for read permission only, so it must never
            // become writable (`do_shmat` leaves `VM_MAYWRITE` off).
            shmat_ceiling(shmflg),
            flags,
            false,
            // A huge-page segment is faulted in: its pages count as
            // reserved until touched (`HugePages_Rsvd`).
            !huge,
            false,
            crate::vm::MMAP_MIN_ADDR,
            self.task_max(),
        ) {
            Ok(addr) => addr,
            Err(e) => {
                linux_object::ipc::shm_attach_cancel(id, &guard);
                return Err(e.into());
            }
        };
        // Stamp the attachment on the segment, then record where in the
        // process -- one record per attachment, so a segment attached twice
        // can be detached twice (the old table kept one address per id and
        // lost the first). Neither lock is held while taking the other: the
        // process lock is taken with segments locked under it by `fork` and
        // by the table's drop at `exit`.
        guard.lock().attached(proc.id() as u32);
        self.linux_process().shm_attach(id, guard, addr);
        Ok(addr)
    }

    /// System V shared memory operations
    /// (see [linux man shmdt(2)](https://www.man7.org/linux/man-pages/man2/shmdt.2.html)).
    ///
    /// `shmdt` detaches the shared memory segment located at the address specified by `addr`
    /// from the address space of the calling process.
    /// The to-be-detached segment must be currently attached with `addr`
    /// equal to the value returned by the attaching [`sys_shmat`](Self::sys_shmat) call.
    ///
    /// `shmdt` is `SYSCALL_DEFINE1(shmdt, char __user *, shmaddr)`: the
    /// address is its only argument, in the first register. This handler
    /// used to be declared `(id, addr, shmflg)` after `shmat`'s shape, and
    /// the dispatch fed it `(a0, a1, a2)`, so the address it detached was
    /// whatever the SECOND register held when userspace made a one-argument
    /// call -- glibc's and musl's `shmdt(addr)` set only the first. The real
    /// address sat in `id`, which nothing read. Every `shmdt` from a real
    /// program was therefore `EINVAL` (or, before that errno existed here, a
    /// silent 0), and the segment stayed mapped and counted: `XShmDetach`,
    /// the `shmdt` in `XShmDestroyImage`'s callers, Mesa's DRI software
    /// buffers, every SysV-shm consumer, none of them ever unmapped a byte.
    pub fn sys_shmdt(&self, addr: VirtAddr) -> SysResult {
        // mmap_lock: shmdt unmaps the segment — a layout mutation (see shmat).
        let mm = self.linux_process().aspace_lock();
        let _aspace = mm.lock();
        info!("shmdt: addr = {:#x}", addr);
        let proc = self.linux_process();
        // shmdt(2): an address nothing is attached at is EINVAL. It used to
        // answer 0, which also covered the second attachment of a segment
        // the old table had forgotten.
        let (id, shm_identifier) = proc.shm_detach(addr).ok_or(LxError::EINVAL)?;
        // shmat() mapped the shared VMO into this address space; shmdt() must
        // remove that mapping. Previously it only dropped the tracking entry
        // and decremented nattch, leaving the segment MAPPED after detach:
        // the region stayed writable, its shared frames stayed pinned, and a
        // later MAP_FIXED mmap or re-attach at the same VA collided with the
        // stale mapping in the address space's VMAR. Under GL=1, Mesa's DRI
        // buffers churn shmat/shmdt hard and concurrently, so that stale-
        // mapping / VMAR inconsistency is exactly the kind of state a
        // parallel munmap/teardown then trips over. Unmap first, best-effort
        // (the addr came from our own attach record), then account the
        // detach.
        //
        // But only if the segment is still what is mapped there. `do_shmdt`
        // looks for the segment's own VMA at `addr` (its file, at offset 0);
        // the record here outlives a `munmap` of the attachment, and an
        // unmap of `(addr, segment size)` taken on the record's word alone
        // tore down whatever the program had mapped there since -- its heap,
        // a file, another segment. That is EINVAL, and nothing changes.
        let (segment, size) = {
            let shm = shm_identifier.guard.lock();
            (shm.shared_guard.clone(), shm.shared_guard.len())
        };
        let vmar = self.zircon_process().vmar();
        let still_there = vmar
            .find_mapping(addr)
            .and_then(|mapping| mapping.vmo_and_offset(addr))
            .is_some_and(|(vmo, offset)| Arc::ptr_eq(&vmo, &segment) && offset == 0);
        if !still_there {
            proc.shm_attach(id, shm_identifier.guard, addr);
            return Err(LxError::EINVAL);
        }
        let _ = vmar.unmap(shm_identifier.addr, size);
        shm_identifier
            .guard
            .lock()
            .detach(self.zircon_process().id() as u32);
        // MIT-SHM: Mesa marks the segment IPC_RMID right after its own shmat;
        // when the last attach (often Xwayland's) drops, the id must go away.
        linux_object::ipc::shm_destroy_if_orphaned(id, &shm_identifier.guard);
        Ok(0)
    }

    /// System V shared memory operations
    /// (see [linux man shmctl(2)](https://www.man7.org/linux/man-pages/man2/shmctl.2.html)).
    ///
    /// performs the control operation specified by cmd on the shared memory segment whose identifier is given in id
    pub fn sys_shmctl(&self, id: usize, cmd: usize, buffer: usize) -> SysResult {
        info!("shmctl: id: {}, cmd: {} buffer: {:#x}", id, cmd, buffer);
        let cmd = match ShmctlCmds::try_from(cmd) {
            Ok(t) => t,
            Err(_) => {
                error!("invalid shmctl cmd: {}", cmd);
                return Err(LxError::EINVAL);
            }
        };
        // `ksys_shmctl` copies `IPC_SET`'s buffer in before it looks the id
        // up: an unreadable one is EFAULT even for an id that names nothing.
        let set_ds = match cmd {
            ShmctlCmds::IPC_SET => Some(ipcbuf::get_shmid_ds(self.narrow_abi(), buffer)?),
            _ => None,
        };
        // What the first argument names depends on the command: the two
        // table commands ignore it, the two `SHM_STAT`s take an INDEX, the
        // rest an id. Looking the id up first, for every command, made
        // `shmctl(0, SHM_INFO, ..)` EINVAL whenever there was no segment 0
        // (busybox `ipcs -m`: "kernel not configured for shared memory").
        let (id, guard) = match shmctl_subject(cmd, id) {
            IpcSubject::Table => {
                let max_index = linux_object::ipc::shm_max_index();
                match cmd {
                    ShmctlCmds::IPC_INFO => {
                        // `shminfo64` is a pure run of nine words, so the
                        // word-halving of [`crate::narrow`] serves it as it
                        // stands. `shm_info` next door is not, and does not.
                        let mut buffer: UserOutPtr<ShmInfo64> = buffer.into();
                        crate::narrow::narrow_put(
                            self.narrow_abi(),
                            &mut buffer,
                            ShmInfo64::linux_defaults(),
                        )?;
                    }
                    _ => {
                        let (used_ids, shm_tot, shm_rss) = linux_object::ipc::shm_totals();
                        ipcbuf::put_shm_info(
                            self.narrow_abi(),
                            buffer,
                            ShmInfo {
                                used_ids: used_ids as i32,
                                shm_tot,
                                shm_rss,
                                ..ShmInfo::default()
                            },
                        )?;
                    }
                }
                return Ok(ipc_info_result(max_index));
            }
            IpcSubject::Index(idx) => {
                linux_object::ipc::shm_at_index(idx).ok_or(LxError::EINVAL)?
            }
            // System-wide, like `shmat`: a program may be asked to remove or
            // stat a segment it never created itself.
            IpcSubject::Id(id) => (
                id,
                linux_object::ipc::shm_lookup(id)
                    // One this process still has attached. A segment that
                    // `IPC_RMID` destroyed with nobody attached is gone,
                    // and its id `EINVAL`, though `shmget` left it in the
                    // process's own list (LTP shmctl02).
                    .or_else(|| {
                        self.linux_process()
                            .shm_get(id)
                            .map(|i| i.guard)
                            .filter(|g| g.lock().shmid_ds.lock().nattch > 0)
                    })
                    .ok_or(LxError::EINVAL)?,
            ),
        };
        // The segment's `Mutex` is taken PER COMMAND and never held across
        // anything that can block or take another lock. It used to be taken
        // here, once, for the whole `match`, and that one guard sat over both
        // of the things it must not:
        //
        // * the two global tables (`IPC_RMID`), which `shmget` and
        //   `/proc/sysvipc/shm` lock in the other order -- and these locks spin
        //   with the interrupts off, so an inversion is two CPUs gone for good.
        //   See `shared_mem::unlink_key`.
        // * userspace memory (`IPC_SET`'s read, `IPC_STAT`'s write), which can
        //   fault, and a fault resolved under an interrupts-off spinlock is a
        //   page-fault handler that cannot be told to shoot down a TLB.
        match cmd {
            ShmctlCmds::IPC_RMID => {
                if !guard.lock().may_control(self.linux_process().euid()) {
                    return Err(LxError::EPERM);
                }
                // shmctl(2): `EINVAL` when the id does not name a segment any
                // more (already destroyed). While attaches remain, Linux keeps
                // the id under SHM_DEST so the X server can still `shmat` --
                // Mesa's dri_sw path does shmget/shmat/IPC_RMID before
                // xcb_shm_attach every software frame.
                if !linux_object::ipc::shm_unlink(id, &guard) {
                    return Err(LxError::EINVAL);
                }
                self.linux_process().shm_forget(id);
                Ok(0)
            }
            ShmctlCmds::IPC_SET => {
                // Read from userspace above, BEFORE the lookup and so before
                // locking the segment, at the caller's width: 84 bytes to a
                // 32-bit process, 112 here.
                let set_ds = set_ds.ok_or(LxError::EFAULT)?;
                let shm_guard = guard.lock();
                shm_guard.set(&set_ds, self.linux_process().euid())?;
                shm_guard.ctime();
                Ok(0)
            }
            ShmctlCmds::IPC_STAT | ShmctlCmds::SHM_STAT | ShmctlCmds::SHM_STAT_ANY => {
                // Snapshot under the lock, copy out with it down.
                let shmid_ds = {
                    let shm_guard = guard.lock();
                    let proc = self.linux_process();
                    // `SHM_STAT_ANY` skips the read-permission check.
                    if cmd != ShmctlCmds::SHM_STAT_ANY
                        && !shm_guard.may_access_cap(
                            proc.capable(CAP_IPC_OWNER),
                            proc.euid(),
                            proc.egid(),
                            &proc.groups(),
                            IPC_R,
                        )
                    {
                        return Err(LxError::EACCES);
                    }
                    let ds = *shm_guard.shmid_ds.lock();
                    ds
                };
                ipcbuf::put_shmid_ds(self.narrow_abi(), buffer, shmid_ds)?;
                // The `SHM_STAT`s answer the segment's id: it is how the
                // caller learns it from the index it walked to.
                Ok(ipc_stat_result(cmd != ShmctlCmds::IPC_STAT, id))
            }
            // No swap here, so locking a segment into RAM is already true
            // (same honesty as `mlock`). The commands themselves are real —
            // falling through to `EINVAL` made `shmctl(id, SHM_LOCK, 0)` look
            // like an unknown cmd to anything that probes them (busybox
            // `ipcrm`, postgres startup). Ownership still gates them.
            ShmctlCmds::SHM_LOCK | ShmctlCmds::SHM_UNLOCK => {
                let shm_guard = guard.lock();
                if !shm_guard.may_control(self.linux_process().euid()) {
                    return Err(LxError::EPERM);
                }
                shm_guard.set_locked(cmd == ShmctlCmds::SHM_LOCK);
                Ok(0)
            }
            _ => {
                warn!("unsupported shmctl cmd: {:?}", cmd);
                Err(LxError::EINVAL)
            }
        }
    }
}

/// Largest value a semaphore may be set to (`SEMVMX`, include/uapi/linux/sem.h).
///
/// `semctl(SETVAL)` answers ERANGE above it, and so does a `semop` whose
/// additions would carry a semaphore past it.
const SEMVMX: i32 = 32767;

/// What `semctl(.., SETVAL, arg)` makes of its `arg`.
///
/// `arg` is the `int val` member of `union semun`, and a variadic argument
/// arrives in a whole register: reading all 64 bits of it turns the `-1` a
/// program passes by mistake into 4294967295 and sets the semaphore to it,
/// rather than answering. Linux reads the `int`, and `semctl(2)` says ERANGE
/// for anything outside `[0, SEMVMX]`.
/// `semctl(GETALL)`: the value of every semaphore of the set as the
/// `unsigned short[]` userspace reads. Values never exceed `SEMVMX`, so the
/// narrowing loses nothing; a value below zero cannot exist either, and is
/// clamped rather than wrapped in case it ever does.
fn getall_values(snapshot: &[(isize, u64)]) -> Result<Vec<u16>, LxError> {
    try_collect(
        snapshot
            .iter()
            .map(|&(value, _)| value.clamp(0, SEMVMX as isize) as u16),
    )
}

/// `collect()` of an iterator as long as a semaphore set, `SEMMSL` entries
/// at most, into a `Vec` asked for fallibly: `ENOMEM` and not a panic.
fn try_collect<T>(it: impl ExactSizeIterator<Item = T>) -> Result<Vec<T>, LxError> {
    let mut out = Vec::new();
    out.try_reserve_exact(it.len())
        .map_err(|_| LxError::ENOMEM)?;
    out.extend(it);
    Ok(out)
}

/// `semctl(SETALL)`: the `unsigned short[]` userspace wrote, judged whole
/// before any of it is applied (`semctl_main`: "for (i = 0; i < nsems; i++)
/// if (sem_io[i] > SEMVMX) return -ERANGE", ahead of the assignment loop).
fn setall_values(raw: &[u16]) -> Result<Vec<isize>, LxError> {
    if raw.iter().any(|&v| v as i32 > SEMVMX) {
        return Err(LxError::ERANGE);
    }
    try_collect(raw.iter().map(|&v| v as isize))
}

fn setval_from_arg(arg: usize) -> Result<isize, LxError> {
    let val = arg as u32 as i32;
    if (0..=SEMVMX).contains(&val) {
        Ok(val as isize)
    } else {
        Err(LxError::ERANGE)
    }
}

numeric_enum! {
    #[repr(usize)]
    #[derive(Debug, Eq, PartialEq, Clone, Copy)]
    #[allow(non_camel_case_types)]
    /// for the third argument of semctl(), specified the control operation
    pub enum SemctlCmds {
        /// Immediately remove the semaphore set, awakening all processes blocked
        IPC_RMID = 0,
        /// Write the values of some members of the semid_ds structure pointed to by arg
        IPC_SET = 1,
        /// Copy information from the kernel data structure associated with
        /// semid into the semid_ds structure pointed to by arg.buf.
        IPC_STAT = 2,
        /// Returns a `seminfo` structure with the system's limits; the first
        /// argument is ignored.
        IPC_INFO = 3,
        /// Get the value of sempid
        GETPID = 11,
        /// Get the value of semval
        GETVAL = 12,
        /// Get semval for all semaphores of the set into arg.array
        GETALL = 13,
        /// Get the value of semncnt
        GETNCNT = 14,
        /// Get the value of semzcnt
        GETZCNT = 15,
        /// Set the value of semval to arg.val
        SETVAL = 16,
        /// Set semval for all semaphores of the set using arg.array
        SETALL = 17,
        /// `IPC_STAT` by table INDEX, returning the id.
        SEM_STAT = 18,
        /// `IPC_INFO` with the counts of what exists; the first argument is
        /// ignored.
        SEM_INFO = 19,
        /// `SEM_STAT` without the read-permission check (Linux 4.17).
        SEM_STAT_ANY = 20,
    }
}

/// The three commands every System V object takes, from `<linux/ipc.h>`.
///
/// `semctl` and `shmctl` reach them through [`SemctlCmds`] and [`ShmctlCmds`],
/// which carry their own copy of the same four numbers; these used to be a
/// third copy, declared inside `sys_msgctl`'s body where no test could see
/// them. `IPC_RMID` is the one that costs: a `msgctl` that took it for
/// `IPC_STAT` would destroy the queue the caller only meant to read.
const IPC_RMID: usize = 0;
/// `IPC_SET`: write some members of the `msqid_ds` the caller hands in.
const IPC_SET: usize = 1;
/// `IPC_STAT`: copy the kernel's `msqid_ds` out to the caller.
const IPC_STAT: usize = 2;
/// `IPC_INFO`: the system's limits, with the first argument ignored.
const IPC_INFO: usize = 3;
/// `MSG_STAT`: `IPC_STAT` by table index, returning the id.
const MSG_STAT: usize = 11;
/// `MSG_INFO`: `IPC_INFO` with the counts of what exists.
const MSG_INFO: usize = 12;
/// `MSG_STAT_ANY`: `MSG_STAT` without the permission check (Linux 4.17).
const MSG_STAT_ANY: usize = 13;

/// What the first argument of `semctl(2)` names, by command
/// (`ipc/sem.c`, `ksys_semctl`).
pub(crate) fn semctl_subject(cmd: SemctlCmds, arg: usize) -> IpcSubject {
    match cmd {
        SemctlCmds::IPC_INFO | SemctlCmds::SEM_INFO => IpcSubject::Table,
        SemctlCmds::SEM_STAT | SemctlCmds::SEM_STAT_ANY => IpcSubject::Index(arg),
        _ => IpcSubject::Id(arg),
    }
}

/// What the first argument of `msgctl(2)` names, by command
/// (`ipc/msg.c`, `ksys_msgctl`).
pub(crate) fn msgctl_subject(cmd: usize, arg: usize) -> IpcSubject {
    match cmd {
        IPC_INFO | MSG_INFO => IpcSubject::Table,
        MSG_STAT | MSG_STAT_ANY => IpcSubject::Index(arg),
        _ => IpcSubject::Id(arg),
    }
}

/// `ksys_semget`'s first line: `if (nsems < 0 || nsems > ns->sc_semmsl)
/// return -EINVAL;`. `nsems` is an `int`, read as one, and the bound is the
/// `SEMMSL` that `semctl(IPC_INFO)` reports: 32000, not the 256 this used to
/// enforce while telling `IPC_INFO`'s readers 32000. (Zero passes here: it is
/// a don't-care for a lookup, and `newary` refuses it for a create.)
pub(crate) fn semget_nsems(raw: usize) -> LxResult<usize> {
    let nsems = crate::intarg::int_arg(raw);
    if nsems < 0 || nsems as usize > linux_object::ipc::SEMMSL {
        return Err(LxError::EINVAL);
    }
    Ok(nsems as usize)
}

/// `struct seminfo` for `semctl(IPC_INFO | SEM_INFO)`: ten `int`s.
#[repr(C)]
#[derive(Default, Debug, PartialEq, Eq)]
struct SemInfo {
    semmap: i32,
    semmni: i32,
    semmns: i32,
    semmnu: i32,
    semmsl: i32,
    semopm: i32,
    semume: i32,
    semusz: i32,
    semvmx: i32,
    semaem: i32,
}

impl SemInfo {
    /// `include/uapi/linux/sem.h` defaults, as `semctl_info` fills them.
    /// `IPC_INFO` reports the limits alone; `SEM_INFO` puts the number of
    /// sets in `semusz` and of semaphores in `semaem`.
    ///
    /// The two limits a caller can actually hit come from the crate that
    /// ENFORCES them, never from a copy here. A limit reported but not
    /// enforced is the bug this pair already had once: `IPC_INFO` said 32000
    /// and `semget` refused past 256, so PostgreSQL's sizing -- which reads
    /// the limit and then asks for it -- was told yes and then no. `SEMMSL`
    /// was fixed then; `SEMMNI` stayed a copy, and a mutation run showed why
    /// that matters: renumbered in `linux-object`, the copy kept reporting
    /// the old value and both suites stayed green.
    fn linux_limits(for_sem_info: bool, sets: usize, sems: usize) -> Self {
        const SEMMNI: i32 = linux_object::ipc::SEMMNI as i32;
        const SEMMSL: i32 = linux_object::ipc::SEMMSL as i32;
        let mut info = SemInfo {
            semmap: SEMMNI * SEMMSL,
            semmni: SEMMNI,
            semmns: SEMMNI * SEMMSL,
            semmnu: SEMMNI * SEMMSL,
            semmsl: SEMMSL,
            semopm: SEMOPM as i32,
            // `#define SEMUME SEMOPM`: the undo entries one process may
            // have, which Linux bounds by the operations of one call and
            // not by the semaphores of one set.
            semume: SEMOPM as i32,
            semusz: 20,
            semvmx: SEMVMX,
            semaem: SEMVMX,
        };
        if for_sem_info {
            info.semusz = sets as i32;
            info.semaem = sems as i32;
        }
        info
    }
}

/// `struct msginfo` for `msgctl(IPC_INFO | MSG_INFO)`: seven `int`s and an
/// `unsigned short`, 32 bytes with the padding.
#[repr(C)]
#[derive(Default, Debug, PartialEq, Eq)]
struct MsgInfo {
    msgpool: i32,
    msgmap: i32,
    msgmax: i32,
    msgmnb: i32,
    msgmni: i32,
    msgssz: i32,
    msgtot: i32,
    msgseg: u16,
    /// Tail padding, zeroed rather than copied out from the kernel stack.
    _tail: [u8; 2],
}

impl MsgInfo {
    /// `include/uapi/linux/msg.h` defaults, as `msgctl_info` fills them.
    /// `MSG_INFO` puts the number of queues in `msgpool`, the messages
    /// queued in `msgmap` and their bytes in `msgtot`, each capped at
    /// `INT_MAX` (`msgctl_info`: `msgmap` is `percpu_msg_hdrs`, `msgtot` is
    /// `percpu_msg_bytes`). The two used to be swapped, so `ipcs -u` read
    /// the bytes as "used headers" and the headers as "used space".
    ///
    /// The three limits come from the crate that enforces them, for the
    /// reason [`SemInfo::linux_limits`] gives: `msgmni` bounds `msgget`,
    /// `msgmax` bounds one `msgsnd` and `msgmnb` is the queue's capacity, and
    /// a reader that is told one number and refused at another has no way to
    /// size itself.
    fn linux_limits(for_msg_info: bool, queues: usize, bytes: usize, messages: usize) -> Self {
        // This namespace's, as `kernel.msg*` set them.
        let ns = linux_object::ipc::current_ns();
        let int = |v: usize| v.min(i32::MAX as usize) as i32;
        let (msgmni, msgmax, msgmnb) = (
            int(ns.limits.msgmni()),
            int(ns.limits.msgmax()),
            int(ns.limits.msgmnb()),
        );
        let mut info = MsgInfo {
            msgpool: (msgmni as i64 * msgmnb as i64 / 1024).min(i32::MAX as i64) as i32,
            msgmap: msgmnb,
            msgmax,
            msgmnb,
            msgmni,
            msgssz: 16,
            msgtot: msgmnb,
            msgseg: 0xffff,
            _tail: Default::default(),
        };
        if for_msg_info {
            info.msgpool = queues as i32;
            info.msgmap = messages.min(i32::MAX as usize) as i32;
            info.msgtot = bytes.min(i32::MAX as usize) as i32;
        }
        info
    }
}

/// What `IPC_INFO` and the `*_INFO`s return: the highest index in use, and 0
/// when the table is empty (`if (err < 0) err = 0;`). busybox `ipcs` walks
/// the `*_STAT` from 0 to this number inclusive.
pub(crate) fn ipc_info_result(max_index: Option<usize>) -> usize {
    max_index.unwrap_or(0)
}

/// What a stat command returns: 0 for `IPC_STAT`, and for a stat by index
/// the id of the object found there, which is how the caller learns it.
pub(crate) fn ipc_stat_result(by_index: bool, id: usize) -> usize {
    if by_index {
        id
    } else {
        0
    }
}

numeric_enum! {
    #[repr(usize)]
    #[derive(Debug, Eq, PartialEq, Clone, Copy)]
    #[allow(non_camel_case_types)]
    /// for the third argument of shmctl(), specified the control operation
    pub enum ShmctlCmds {
        /// Mark the segment to be destroyed, actually be destroyed after the last process detaches it
        IPC_RMID = 0,
        /// Write the values of some members of the shmid_ds structure pointed to by arg
        IPC_SET = 1,
        /// Copy information from the kernel data structure associated with
        /// shmid into the shmid_ds structure pointed to by arg.buf.
        IPC_STAT = 2,
        /// Returns a `shminfo` structure with the system's limits; the first
        /// argument is ignored.
        IPC_INFO = 3,
        /// Prevent swapping of the shared memory segment
        SHM_LOCK = 11,
        /// Unlock the segment, allowing it to be swapped out.
        SHM_UNLOCK = 12,
        /// Returns a shmid_ds structure as for IPC_STAT
        SHM_STAT = 13,
        /// Returns a shm_info structure whose fields contain information
        /// about system resources consumed by shared memory.
        SHM_INFO = 14,
        /// `SHM_STAT` without the read-permission check (Linux 4.17).
        SHM_STAT_ANY = 15,
    }
}

/// What the first argument of `shmctl(2)`, `semctl(2)` and `msgctl(2)`
/// names, by command (`ksys_shmctl`, `ksys_semctl`, `ksys_msgctl`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IpcSubject {
    /// `IPC_INFO`, `SHM_INFO`, `SEM_INFO`, `MSG_INFO`: the table as a whole;
    /// the argument is ignored.
    Table,
    /// `SHM_STAT`, `SEM_STAT`, `MSG_STAT` and their `_ANY`s: an INDEX into
    /// the table, not an id.
    Index(usize),
    /// Everything else: an id.
    Id(usize),
}

pub(crate) fn shmctl_subject(cmd: ShmctlCmds, arg: usize) -> IpcSubject {
    match cmd {
        ShmctlCmds::IPC_INFO | ShmctlCmds::SHM_INFO => IpcSubject::Table,
        ShmctlCmds::SHM_STAT | ShmctlCmds::SHM_STAT_ANY => IpcSubject::Index(arg),
        _ => IpcSubject::Id(arg),
    }
}

/// An operation to be performed on a single semaphore
///
/// Ref: <http://man7.org/linux/man-pages/man2/semop.2.html>
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemBuf {
    num: u16,
    op: i16,
    flags: i16,
}

impl SemBuf {
    /// Build one, for tests and for callers that assemble an array by hand.
    pub fn new(num: u16, op: i16, flags: i16) -> Self {
        SemBuf { num, op, flags }
    }
}

/// Decode `sem_flg`. Linux (`ipc/sem.c`) only ever tests `IPC_NOWAIT` and
/// `SEM_UNDO` in it and ignores every other bit, so they are dropped here
/// too rather than refused. Still a `Result` so callers keep one shape.
fn sem_flags(flags: i16) -> Result<SemFlags, LxError> {
    Ok(SemFlags::from_bits_truncate(flags))
}

/// Linux `SEMOPM`: the most operations one `semop(2)` may carry.
const SEMOPM: usize = 500;

/// How many operations one `semop(2)` will carry out, or why it will carry
/// out none.
///
/// Both refusals come before the `sembuf` array is read, as Linux does, and
/// both are boundaries: zero operations is `EINVAL` while one is fine, and
/// `SEMOPM` operations is the largest call that works while one more is
/// `E2BIG`. Written out here because `sys_semop` is an `async` method on
/// `Syscall`, which a unit test has no way to build: with the two guards
/// inside it, moving either boundary by one passed green.
fn semop_count(num_ops: usize) -> Result<usize, LxError> {
    if num_ops == 0 {
        return Err(LxError::EINVAL);
    }
    if num_ops > SEMOPM {
        return Err(LxError::E2BIG);
    }
    Ok(num_ops)
}

/// What a whole `sembuf` array does to a semaphore set, decided in one go.
#[derive(Debug, PartialEq, Eq)]
pub enum SemopPlan {
    /// Every operation can proceed. These are the new values, by index, and
    /// only for the semaphores that actually change.
    Apply(Vec<(usize, isize)>),
    /// The operation cannot proceed yet, so **nothing** is applied: the
    /// caller blocks on `sem_num`, or answers `EAGAIN` when that one
    /// operation carried `IPC_NOWAIT`.
    WouldBlock {
        /// Index of the semaphore standing in the way.
        sem_num: usize,
        /// Index, in the `sops` array, of the operation that cannot proceed.
        /// `IPC_NOWAIT` is per-operation -- semop(2) fails with `EAGAIN` only
        /// when THIS operation set it -- so the blocking op has to be named,
        /// not just the semaphore.
        op_index: usize,
    },
}

/// Decide what one `semop(2)` array does to a set, given the set's current
/// values.
///
/// Pure, and deliberately so: the atomicity rule -- "the operations are
/// performed either as a complete unit, or not at all" -- is not something a
/// loop that applies as it goes can be tested for. Here the whole array is
/// decided before a single value is written.
///
/// The three kinds of operation, from semop(2). This kernel used to implement
/// two of them, as the literal values `+1` and `-1`, and answer `ENOSYS` to
/// everything else:
///
/// * `sem_op > 0` -- add it to the value. Never blocks. A counting semaphore
///   released by more than one, or a barrier posting `n` at once, is an
///   ordinary thing to write and got `ENOSYS`.
/// * `sem_op < 0` -- wait until the value is at least `-sem_op`, then
///   subtract. Taking two units of a resource at once is one operation, and
///   it matters that it is: two `-1`s in a row can deadlock against another
///   process doing the same in the other order, which is the whole reason
///   semop takes an array.
/// * `sem_op == 0` -- **wait for zero**. Not a no-op: it is how a process
///   waits for a resource to be fully released, and it was `ENOSYS` too.
///
/// Operations inside one array are applied in order and see each other's
/// effect, so `[+1, -1]` on a semaphore at 0 succeeds while `[-1, +1]`
/// blocks.
///
/// The syscall asks [`plan_semop_with_undo`]; this is that question for a
/// caller with no undo recorded, which is what the tests and the benches ask.
#[cfg(test)]
pub fn plan_semop(values: &[isize], ops: &[SemBuf]) -> Result<SemopPlan, LxError> {
    plan_semop_with_undo(values, ops, &|_| 0)
}

/// [`plan_semop`] for a caller whose `SEM_UNDO` adjustments so far are
/// `semadj(num)`, which an operation with `SEM_UNDO` must keep in range.
///
/// `perform_atomic_semop_slow` (ipc/sem.c) checks it per operation, after
/// the value's own checks and with the adjustments of the earlier operations
/// of the same array counted in:
///
/// ```c
/// if (sop->sem_flg & SEM_UNDO) {
///         int undo = un->semadj[sop->sem_num] - sem_op;
///         /* Exceeding the undo range is an error. */
///         if (undo < (-SEMAEM - 1) || undo > SEMAEM)
///                 goto out_of_range;
/// ```
///
/// and `out_of_range` is `ERANGE` with nothing applied. The record used to
/// saturate instead, so an operation went through whose undo was lost.
pub fn plan_semop_with_undo(
    values: &[isize],
    ops: &[SemBuf],
    semadj: &dyn Fn(u16) -> i16,
) -> Result<SemopPlan, LxError> {
    /// `SEMAEM` (`include/uapi/linux/sem.h`, `SEMVMX`): the most a semadj
    /// may hold either way, with one more below zero.
    const SEMAEM: isize = 32767;
    // Worked on a copy: the caller's values must not move until every
    // operation has been shown to fit.
    let mut planned = try_collect(values.iter().copied())?;
    // The adjustments as this array leaves them, for the semaphores it
    // names with SEM_UNDO; at most SEMOPM of them.
    let mut adj: Vec<(u16, isize)> = Vec::new();
    // Every index first, as `do_semtimedop` does with its `max`: an earlier
    // operation that must wait would otherwise hide a bad index after it,
    // and the caller would sleep on a call Linux refuses at once.
    if ops.iter().any(|op| op.num as usize >= values.len()) {
        return Err(LxError::EFBIG);
    }
    for (op_index, op) in ops.iter().enumerate() {
        let num = op.num as usize;
        // `num` comes from userspace. semop(2) gives EFBIG for a semaphore
        // number outside the set.
        let value = *planned.get(num).ok_or(LxError::EFBIG)?;
        let new = match op.op {
            0 => {
                if value != 0 {
                    return Ok(SemopPlan::WouldBlock {
                        sem_num: num,
                        op_index,
                    });
                }
                value
            }
            delta if delta > 0 => {
                let new = value.saturating_add(delta as isize);
                if new > SEMVMX as isize {
                    return Err(LxError::ERANGE);
                }
                new
            }
            delta => {
                // `-(i16::MIN)` overflows an i16; widen first.
                let needed = -(delta as isize);
                if value < needed {
                    return Ok(SemopPlan::WouldBlock {
                        sem_num: num,
                        op_index,
                    });
                }
                value - needed
            }
        };
        if op.flags & SemFlags::SEM_UNDO.bits() != 0 {
            let at = match adj.iter().position(|&(n, _)| n == op.num) {
                Some(at) => at,
                None => {
                    adj.push((op.num, semadj(op.num) as isize));
                    adj.len() - 1
                }
            };
            let undo = adj[at].1 - op.op as isize;
            if !(-SEMAEM - 1..=SEMAEM).contains(&undo) {
                return Err(LxError::ERANGE);
            }
            adj[at].1 = undo;
        }
        planned[num] = new;
    }
    // Only what actually moved, so an array of no-ops writes nothing and
    // bumps no generation counter.
    Ok(SemopPlan::Apply(
        planned
            .into_iter()
            .enumerate()
            .filter(|&(i, v)| v != values[i])
            .collect(),
    ))
}

/// `struct shm_info` for `shmctl(SHM_INFO)`: 48 bytes on 64-bit. It used to
/// stop at `shm_swp`, 40, so the last two fields were never written.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct ShmInfo {
    /// currently existing segments
    pub(crate) used_ids: i32,
    /// The alignment hole before `shm_tot`, zeroed rather than left as
    /// whatever the kernel stack held when the struct is copied out.
    pub(crate) _pad: [u8; 4],
    /// Total number of shared memory pages
    pub(crate) shm_tot: usize,
    /// of resident shared memory pages
    pub(crate) shm_rss: usize,
    /// of swapped shared memory pages
    pub(crate) shm_swp: usize,
    /// Unused since Linux 2.4; written as zero.
    pub(crate) swap_attempts: usize,
    /// Unused since Linux 2.4; written as zero.
    pub(crate) swap_successes: usize,
}

static_assertions::const_assert_eq!(48, core::mem::size_of::<ShmInfo>());

/// `struct shminfo64` for `shmctl(IPC_INFO)`: the system's limits.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct ShmInfo64 {
    /// Maximum segment size (`SHMMAX`).
    pub(crate) shmmax: usize,
    /// Minimum segment size (`SHMMIN`).
    pub(crate) shmmin: usize,
    /// Maximum number of segments (`SHMMNI`).
    pub(crate) shmmni: usize,
    /// Maximum segments per process (`SHMSEG`).
    pub(crate) shmseg: usize,
    /// Maximum pages of shared memory system-wide (`SHMALL`).
    pub(crate) shmall: usize,
    /// Padding, zero.
    pub(crate) unused: [usize; 4],
}

impl ShmInfo64 {
    /// `include/uapi/linux/shm.h` defaults: `SHMMAX` and `SHMALL` are
    /// `ULONG_MAX - (1UL << 24)`, `SHMMIN` 1, `SHMMNI` and `SHMSEG` 4096.
    pub(crate) fn linux_defaults() -> Self {
        // This namespace's, as `kernel.shm*` set them.
        let ns = linux_object::ipc::current_ns();
        ShmInfo64 {
            shmmax: ns.limits.shmmax(),
            shmmin: linux_object::ipc::SHMMIN,
            shmmni: ns.limits.shmmni(),
            shmseg: 4096,
            shmall: ns.limits.shmall(),
            unused: [0; 4],
        }
    }
}

bitflags! {
    pub struct SemFlags: i16 {
        /// For SemOP
        const IPC_NOWAIT = 0x800;
        /// it will be automatically undone when the process terminates.
        const SEM_UNDO = 0x1000;
    }
}

/// `IPC_NOWAIT` as msgsnd/msgrcv take it: fail with EAGAIN/ENOMSG instead of
/// blocking.
const IPC_NOWAIT: usize = 0o4000;
/// msgrcv(2) `MSG_NOERROR`: truncate an oversized message instead of E2BIG.
const MSG_NOERROR: usize = 0o10000;
/// msgrcv(2) `MSG_EXCEPT`: with msgtyp > 0, take the first message of a
/// *different* type.
const MSG_EXCEPT: usize = 0o20000;
/// msgrcv(2) `MSG_COPY`: nondestructive peek by ordinal (checkpoint/restore).
const MSG_COPY: usize = 0o40000;

/// Whether `msgflg` asks for a `MSG_COPY`, which must come with
/// `IPC_NOWAIT` and without `MSG_EXCEPT` (`EINVAL`, before the queue is
/// looked up).
fn msgrcv_copy_flags(msgflg: usize) -> Result<bool, LxError> {
    if msgflg & MSG_COPY == 0 {
        return Ok(false);
    }
    if msgflg & IPC_NOWAIT == 0 || msgflg & MSG_EXCEPT != 0 {
        return Err(LxError::EINVAL);
    }
    Ok(true)
}

/// `do_msgrcv`: `(long)bufsz < 0` is `EINVAL`. As `usize`, that is the high
/// bit set (`(size_t)-1`, etc.); without the check those values became an
/// unlimited buffer and every message "fit".
fn msgrcv_bufsz(msgsz: usize) -> Result<usize, LxError> {
    if (msgsz as i64) < 0 {
        return Err(LxError::EINVAL);
    }
    Ok(msgsz)
}

/// The System V IPC syscalls, tested where they can be: the parts that are a
/// decision about a userspace value rather than a walk through process state.
///
/// The bounds check `sys_semctl` was missing lives in
/// `linux_object::ipc::SemArray::get_sem` and is tested there; the `Index`
/// impl it used to go through is gone, so the line cannot be written again.
#[cfg(test)]
mod ipc_tests {
    use super::*;

    #[test]
    fn setval_takes_the_int_and_not_the_register() {
        assert_eq!(setval_from_arg(0), Ok(0));
        assert_eq!(setval_from_arg(1), Ok(1));
        assert_eq!(setval_from_arg(SEMVMX as usize), Ok(SEMVMX as isize));
    }

    #[test]
    fn setval_refuses_a_negative_value() {
        // `semctl(id, 0, SETVAL, -1)`: the register holds 0xffff_ffff_ffff_ffff
        // on a 64-bit caller and 0xffff_ffff sign-extended from the `int` on
        // the wire either way. Both are -1, and neither may become 4294967295.
        assert_eq!(setval_from_arg(usize::MAX), Err(LxError::ERANGE));
        assert_eq!(setval_from_arg(0xffff_ffff), Err(LxError::ERANGE));
        assert_eq!(setval_from_arg(-1i64 as usize), Err(LxError::ERANGE));
        assert_eq!(setval_from_arg(0x8000_0000), Err(LxError::ERANGE));
    }

    #[test]
    fn setval_refuses_a_value_above_semvmx() {
        assert_eq!(setval_from_arg(SEMVMX as usize + 1), Err(LxError::ERANGE));
        assert_eq!(setval_from_arg(70000), Err(LxError::ERANGE));
    }

    /// The bit that cost glxgears its first frame: a `shmat` mapping without
    /// `USER` answers the first user store with `ACCESS_DENIED`.
    #[test]
    fn a_shmat_mapping_is_accessible_from_user_mode() {
        let (flags, _) = shmat_flags_and_place(0, 0).unwrap();
        assert!(
            flags.contains(MMUFlags::USER),
            "a ring-3 store faults with USER set, and the fault handler \
             requires the recorded flags to contain the whole mask"
        );
        assert!(flags.contains(MMUFlags::READ | MMUFlags::WRITE));
    }

    #[test]
    fn setval_ignores_the_high_half_of_the_register() {
        // Whatever a variadic caller left in the top 32 bits is not part of
        // the `int`, so it must neither reach the semaphore nor cause ERANGE.
        assert_eq!(setval_from_arg(0xdead_beef_0000_0005), Ok(5));
    }

    /// The handlers take exactly the arguments Linux defines, so the
    /// dispatch cannot feed one a register the syscall does not have.
    /// `shmdt` is `SYSCALL_DEFINE1(shmdt, shmaddr)`; declared `(id, addr,
    /// shmflg)` after `shmat`, it read the address from the second register,
    /// which a one-argument call never sets, and answered `EINVAL` to every
    /// real `shmdt(addr)` while the segment stayed mapped. A handler with
    /// the wrong arity does not compile against these pins.
    #[test]
    fn shmdt_takes_the_address_alone_and_shmat_takes_its_three() {
        fn pin<'a>(
            shmdt: fn(&Syscall<'a>, VirtAddr) -> SysResult,
            shmat: fn(&Syscall<'a>, usize, VirtAddr, usize) -> SysResult,
        ) -> bool {
            shmdt as usize != 0 && shmat as usize != 0
        }
        // `SYSCALL_DEFINE3(shmat, int, shmid, char __user *, shmaddr, int, shmflg)`.
        assert!(pin(Syscall::sys_shmdt, Syscall::sys_shmat));
    }
}

#[cfg(test)]
mod semop_plan_tests {
    //! `semop(2)` is not "decrement a counter". It is an array of operations
    //! applied **atomically**, in three kinds, and this kernel implemented one
    //! kind (`-1`), one other literal value (`+1`), and answered `ENOSYS` to
    //! everything else -- including `sem_op == 0`, which is how a process
    //! waits for a resource to be fully released.
    //!
    //! Worse than the missing kinds was the missing atomicity: the old loop
    //! applied each operation as it reached it, so an array that had to block
    //! halfway through left its earlier operations visible to every other
    //! process and then waited, holding them. That is a deadlock the caller
    //! cannot see and cannot escape.
    //!
    //! `plan_semop` decides the whole array before a single value is written,
    //! which is the only shape in which "all or nothing" is a testable claim.

    use super::{plan_semop, SemBuf, SemopPlan, SEMVMX};
    use crate::LxError;
    use alloc::vec::Vec;

    fn op(num: u16, delta: i16) -> SemBuf {
        SemBuf::new(num, delta, 0)
    }

    fn applied(values: &[isize], ops: &[SemBuf]) -> Vec<(usize, isize)> {
        match plan_semop(values, ops) {
            Ok(SemopPlan::Apply(changes)) => changes,
            other => panic!("expected Apply, got {:?}", other),
        }
    }

    /// The `(sem_num, op_index)` of the operation that blocks, or a panic if
    /// the array does not block.
    fn blocks(values: &[isize], ops: &[SemBuf]) -> (usize, usize) {
        match plan_semop(values, ops) {
            Ok(SemopPlan::WouldBlock { sem_num, op_index }) => (sem_num, op_index),
            other => panic!("expected WouldBlock, got {:?}", other),
        }
    }

    /// The whole array, or nothing. An operation that has to wait must leave
    /// every earlier operation in the same array unapplied -- semop(2): "the
    /// operations are performed either as a complete unit, or not at all".
    ///
    /// This is the one the old implementation got wrong and the one that
    /// deadlocks: `[+1, -2]` posted the `+1` for everyone to see and then
    /// blocked forever on a unit it had just made available to itself.
    #[test]
    fn an_array_that_blocks_applies_nothing_at_all() {
        assert_eq!(
            blocks(&[0], &[op(0, 1), op(0, -2)]),
            (0, 1),
            "the +1 must not be applied when the -2 cannot proceed"
        );
        // Across different semaphores too: the successful ones do not land.
        assert_eq!(blocks(&[5, 0], &[op(0, -5), op(1, -1)]), (1, 1));
    }

    /// `sem_op > 0` adds that many, not one. A counting semaphore released
    /// by several units at once, or a barrier posting `n`, is ordinary and
    /// used to be `ENOSYS`.
    #[test]
    fn a_positive_op_adds_its_own_value() {
        assert_eq!(applied(&[0], &[op(0, 7)]), alloc::vec![(0, 7)]);
        assert_eq!(applied(&[3], &[op(0, 1)]), alloc::vec![(0, 4)]);
    }

    /// `sem_op < 0` waits for at least that many and takes them in one go.
    /// Taking two units as one operation is not the same as two `-1`s: it is
    /// what stops two processes taking one each and deadlocking.
    #[test]
    fn a_negative_op_needs_the_whole_amount_at_once() {
        assert_eq!(applied(&[5], &[op(0, -3)]), alloc::vec![(0, 2)]);
        assert_eq!(applied(&[3], &[op(0, -3)]), alloc::vec![(0, 0)]);
        assert_eq!(
            blocks(&[2], &[op(0, -3)]),
            (0, 0),
            "two units do not satisfy a request for three"
        );
    }

    /// `sem_op == 0` is **wait for zero**, not a no-op. A process uses it to
    /// wait until a resource nobody holds; answering `ENOSYS` told it the
    /// kernel had no semaphores at all.
    #[test]
    fn a_zero_op_waits_for_the_value_to_be_zero() {
        assert_eq!(applied(&[0], &[op(0, 0)]), alloc::vec![]);
        assert_eq!(
            blocks(&[1], &[op(0, 0)]),
            (0, 0),
            "a value of 1 is not zero, so wait-for-zero waits"
        );
    }

    /// Operations within one array are applied in order and see each other.
    /// That is what makes `[+1, -1]` on an empty semaphore succeed while
    /// `[-1, +1]` -- the same two operations the other way round -- blocks.
    #[test]
    fn operations_in_one_array_see_each_others_effect() {
        assert_eq!(
            applied(&[0], &[op(0, 1), op(0, -1)]),
            alloc::vec![],
            "up then down nets to no change, and must not block"
        );
        assert_eq!(
            blocks(&[0], &[op(0, -1), op(0, 1)]),
            (0, 0),
            "down then up blocks: the unit is not there yet when it is taken"
        );
    }

    /// A semaphore number outside the set is `EFBIG` -- and it is checked on
    /// every operation, not just the first, because one bad index in the
    /// middle of an array is the one a caller will actually write.
    #[test]
    fn a_semaphore_number_past_the_end_is_efbig() {
        assert_eq!(plan_semop(&[0, 0], &[op(2, 1)]), Err(LxError::EFBIG));
        assert_eq!(
            plan_semop(&[0, 0], &[op(0, 1), op(9, 1)]),
            Err(LxError::EFBIG),
            "a bad index after a good one is still EFBIG, and applies nothing"
        );
        assert_eq!(
            plan_semop(&[0, 0], &[op(0, -1), op(9, 1)]),
            Err(LxError::EFBIG),
            "a bad index after an operation that must wait is EFBIG, not a wait"
        );
    }

    /// An addition that would carry a semaphore past `SEMVMX` is `ERANGE`,
    /// and like every other failure it applies nothing.
    #[test]
    fn an_addition_past_semvmx_is_erange_and_changes_nothing() {
        let max = SEMVMX as isize;
        assert_eq!(applied(&[max - 1], &[op(0, 1)]), alloc::vec![(0, max)]);
        assert_eq!(plan_semop(&[max], &[op(0, 1)]), Err(LxError::ERANGE));
        assert_eq!(
            plan_semop(&[0, 0], &[op(0, 5), op(1, i16::MAX)]),
            Ok(SemopPlan::Apply(alloc::vec![
                (0, 5),
                (1, i16::MAX as isize)
            ])),
            "i16::MAX is under SEMVMX by a wide margin and must be allowed"
        );
    }

    /// `i16::MIN` has no positive counterpart in an `i16`, so negating it
    /// inside that width wraps back to itself -- a request for 32768 units
    /// read as a request for *minus* 32768, which every semaphore satisfies.
    /// The value has to be widened before it is negated.
    #[test]
    fn the_most_negative_op_does_not_wrap_into_a_release() {
        assert_eq!(
            blocks(&[0], &[op(0, i16::MIN)]),
            (0, 0),
            "asking for 32768 units of an empty semaphore must wait"
        );
        assert_eq!(
            plan_semop(&[40_000], &[op(0, i16::MIN)]),
            Ok(SemopPlan::Apply(alloc::vec![(0, 40_000 - 32_768)])),
            "and when they are there, it takes exactly that many"
        );
    }

    /// Only what actually moved is written back. An array of no-ops must not
    /// bump a generation counter or set a readiness flag, or every
    /// wait-for-zero in the system wakes for nothing several times a second.
    #[test]
    fn an_array_that_changes_nothing_writes_nothing() {
        assert_eq!(applied(&[0, 4], &[op(0, 0)]), alloc::vec![]);
        assert_eq!(
            applied(&[4, 9], &[op(0, 2), op(0, -2), op(1, 1)]),
            alloc::vec![(1, 10)],
            "only the semaphore whose value ended up different"
        );
    }

    /// Several semaphores in one array, which is what semop is for: an array
    /// is how a process takes two resources without a lock-ordering
    /// deadlock, so all of them moving together is the point.
    /// The blocking operation is named by its index in the array, not just by
    /// its semaphore. `IPC_NOWAIT` is per-operation, so the caller has to know
    /// WHICH operation could not proceed to decide whether to wait: a
    /// `[+1, (-2 NOWAIT)]` fails with EAGAIN while a `[(+1 NOWAIT), -2]` -- the
    /// same two ops with the flag on the other one -- blocks.
    #[test]
    fn the_blocking_operation_is_named_by_its_place_in_the_array() {
        // The first op succeeds, the second blocks: op_index 1.
        assert_eq!(blocks(&[0], &[op(0, 1), op(0, -2)]), (0, 1));
        // Same array, first op blocks: op_index 0.
        assert_eq!(blocks(&[0], &[op(0, -2), op(0, 1)]), (0, 0));

        // The op that carries IPC_NOWAIT is the second one; it is also the one
        // that blocks, so a caller would answer EAGAIN.
        const NOWAIT: i16 = 0x800;
        let (_, blocking) = blocks(&[0], &[op(0, 1), SemBuf::new(0, -2, NOWAIT)]);
        assert_eq!(blocking, 1, "the NOWAIT op is the one that blocks");

        // Flip the flag onto the op that does NOT block: the blocking op has
        // no NOWAIT, so a caller would wait, not fail.
        let (_, blocking) = blocks(&[0], &[SemBuf::new(0, 1, NOWAIT), op(0, -2)]);
        assert_eq!(
            blocking, 1,
            "the op without NOWAIT is still the one that blocks"
        );
    }

    #[test]
    fn a_multi_semaphore_array_lands_together() {
        assert_eq!(
            applied(&[1, 1, 1], &[op(0, -1), op(1, -1), op(2, -1)]),
            alloc::vec![(0, 0), (1, 0), (2, 0)]
        );
        assert_eq!(
            blocks(&[1, 0, 1], &[op(0, -1), op(1, -1), op(2, -1)]),
            (1, 1),
            "one missing unit holds the whole array"
        );
    }
}

#[cfg(test)]
mod ipc_table_command_tests {
    //! The table commands of `semctl` and `msgctl`, which did not exist,
    //! and what their first argument names.

    use super::*;

    #[test]
    fn semctl_and_msgctl_read_their_first_argument_by_command() {
        assert_eq!(semctl_subject(SemctlCmds::SEM_INFO, 0), IpcSubject::Table);
        assert_eq!(semctl_subject(SemctlCmds::IPC_INFO, 9), IpcSubject::Table);
        assert_eq!(
            semctl_subject(SemctlCmds::SEM_STAT, 4),
            IpcSubject::Index(4)
        );
        assert_eq!(
            semctl_subject(SemctlCmds::SEM_STAT_ANY, 4),
            IpcSubject::Index(4)
        );
        for cmd in [SemctlCmds::IPC_STAT, SemctlCmds::GETALL, SemctlCmds::SETVAL] {
            assert_eq!(semctl_subject(cmd, 4), IpcSubject::Id(4), "{:?}", cmd);
        }
        assert_eq!(msgctl_subject(MSG_INFO, 0), IpcSubject::Table);
        assert_eq!(msgctl_subject(IPC_INFO, 9), IpcSubject::Table);
        assert_eq!(msgctl_subject(MSG_STAT, 4), IpcSubject::Index(4));
        assert_eq!(msgctl_subject(MSG_STAT_ANY, 4), IpcSubject::Index(4));
        assert_eq!(msgctl_subject(2, 4), IpcSubject::Id(4));
        assert_eq!(ipc_info_result(None), 0);
        assert_eq!(ipc_info_result(Some(3)), 3);
        assert_eq!(ipc_stat_result(true, 7), 7);
        assert_eq!(ipc_stat_result(false, 7), 0);
    }

    /// `seminfo` is ten `int`s; `SEM_INFO` carries the counts where
    /// `ipcs -s -u` reads them, `IPC_INFO` the limits alone.
    #[test]
    fn seminfo_carries_the_counts_only_for_sem_info() {
        assert_eq!(core::mem::size_of::<SemInfo>(), 40);
        let limits = SemInfo::linux_limits(false, 2, 5);
        assert_eq!((limits.semusz, limits.semaem), (20, SEMVMX));
        assert_eq!(
            (limits.semmni, limits.semmsl, limits.semopm),
            (32000, 32000, 500)
        );
        let counts = SemInfo::linux_limits(true, 2, 5);
        assert_eq!((counts.semusz, counts.semaem), (2, 5));
        assert_eq!(counts.semvmx, SEMVMX);
    }

    /// `msginfo` is 32 bytes; `MSG_INFO` carries queues, messages and bytes
    /// in `msgpool`, `msgmap` and `msgtot` (`msgctl_info`: `msgmap` is
    /// `percpu_msg_hdrs`, `msgtot` is `percpu_msg_bytes`; msgctl(2) says the
    /// same). The bytes and the messages used to be the other way round.
    #[test]
    fn msginfo_carries_the_counts_only_for_msg_info() {
        assert_eq!(core::mem::size_of::<MsgInfo>(), 32);
        let limits = MsgInfo::linux_limits(false, 2, 30, 3);
        assert_eq!(
            (limits.msgmax, limits.msgmnb, limits.msgmni),
            (8192, 16384, 32000)
        );
        assert_eq!(limits.msgpool, 32000 * 16384 / 1024);
        let counts = MsgInfo::linux_limits(true, 2, 30, 3);
        assert_eq!((counts.msgpool, counts.msgmap, counts.msgtot), (2, 3, 30));
        assert_eq!(counts.msgseg, 0xffff);
    }

    /// `msgssz` and `msgseg`, the two fields of `struct msginfo` that
    /// `msgctl_info` does not compute: `ipc/msg.c` writes `MSGSSZ` and
    /// `MSGSEG` into them literally. A reader divides `msgpool` by the
    /// segment size to get the segment count, so the pair has to be the one
    /// Linux reports; nothing named `msgssz`, and halved it the suite stayed
    /// green.
    #[test]
    fn the_segment_fields_of_msginfo_are_the_ones_linux_writes() {
        let limits = MsgInfo::linux_limits(false, 0, 0, 0);
        assert_eq!(limits.msgssz, 16);
        assert_eq!(limits.msgseg, 0xffff);
    }

    /// The three totals of `struct seminfo`. `ipc/sem.c` fills `semmap`,
    /// `semmns` and `semmnu` with `SEMMNS` -- the semaphores the whole system
    /// allows, which Linux defines as `SEMMNI * SEMMSL`. Only `semmsl` and
    /// `semmni` were named, so `semmap` could have been either factor on its
    /// own.
    ///
    /// `semume` is not one of them: `include/uapi/linux/sem.h` has
    /// `#define SEMUME SEMOPM /* max num of undo entries per process */`,
    /// and `semctl_info` writes `SEMUME`. This test used to pin `SEMMSL`
    /// (32000) there.
    #[test]
    fn the_total_fields_of_seminfo_are_semmni_times_semmsl() {
        let limits = SemInfo::linux_limits(false, 0, 0);
        assert_eq!(limits.semmap, 32000 * 32000);
        assert_eq!(limits.semmns, 32000 * 32000);
        assert_eq!(limits.semmnu, 32000 * 32000);
        assert_eq!(limits.semume, 500, "SEMUME is SEMOPM");
        assert_eq!(limits.semume, limits.semopm);
    }
}

#[cfg(test)]
mod semget_nsems_tests {
    //! `semget`'s `nsems`: an `int`, bounded by the `SEMMSL` the kernel
    //! itself reports.

    use super::*;

    #[test]
    fn nsems_is_an_int_bounded_by_the_semmsl_ipc_info_reports() {
        assert_eq!(semget_nsems(0), Ok(0), "a don't-care for a lookup");
        assert_eq!(semget_nsems(1), Ok(1));
        assert_eq!(semget_nsems(256), Ok(256));
        assert_eq!(semget_nsems(257), Ok(257), "the old 256 was not Linux's");
        assert_eq!(semget_nsems(32000), Ok(32000));
        assert_eq!(semget_nsems(32001), Err(LxError::EINVAL));
        // -1, zero- and sign-extended.
        assert_eq!(semget_nsems(0xffff_ffff), Err(LxError::EINVAL));
        assert_eq!(semget_nsems(usize::MAX), Err(LxError::EINVAL));
        // The high half of the register is not the argument.
        assert_eq!(semget_nsems(0x1_0000_0002), Ok(2));
        // And the bound is the one `IPC_INFO` reports, by construction.
        assert_eq!(
            SemInfo::linux_limits(false, 0, 0).semmsl as usize,
            linux_object::ipc::SEMMSL
        );
    }
}

#[cfg(test)]
mod semctl_all_tests {
    //! `GETALL` and `SETALL`, which used to be EINVAL.

    use super::*;

    /// `GETALL` hands out one `unsigned short` per semaphore, in order.
    #[test]
    fn getall_is_one_unsigned_short_per_semaphore_in_order() {
        assert_eq!(
            getall_values(&[(3, 0), (0, 5), (32767, 1)]),
            Ok(vec![3, 0, 32767])
        );
        assert_eq!(getall_values(&[]), Ok(Vec::<u16>::new()));
        // A value that cannot exist is clamped, not wrapped to 65535.
        assert_eq!(getall_values(&[(-1, 0)]), Ok(vec![0]));
    }

    /// `SETALL` refuses the whole array on one value over `SEMVMX`, before
    /// touching any semaphore; anything up to `SEMVMX` goes through.
    #[test]
    fn setall_is_all_or_nothing_at_semvmx() {
        assert_eq!(setall_values(&[0, 1, 32767]), Ok(vec![0, 1, 32767]));
        assert_eq!(setall_values(&[]), Ok(vec![]));
        assert_eq!(setall_values(&[1, 32768, 0]), Err(LxError::ERANGE));
        assert_eq!(setall_values(&[65535]), Err(LxError::ERANGE));
    }
}

#[cfg(test)]
mod shmctl_subject_tests {
    //! What `shmctl`'s first argument means, which used to be "an id" for
    //! every command: `shmctl(0, SHM_INFO, ..)` was EINVAL whenever there
    //! was no segment 0, and busybox `ipcs -m` reported "kernel not
    //! configured for shared memory".

    use super::*;

    /// The two table commands ignore the argument; the two stats take an
    /// index; the rest an id.
    #[test]
    fn the_first_argument_is_an_index_an_id_or_nothing_by_command() {
        assert_eq!(shmctl_subject(ShmctlCmds::SHM_INFO, 0), IpcSubject::Table);
        assert_eq!(shmctl_subject(ShmctlCmds::IPC_INFO, 77), IpcSubject::Table);
        assert_eq!(
            shmctl_subject(ShmctlCmds::SHM_STAT, 3),
            IpcSubject::Index(3)
        );
        assert_eq!(
            shmctl_subject(ShmctlCmds::SHM_STAT_ANY, 3),
            IpcSubject::Index(3)
        );
        for cmd in [
            ShmctlCmds::IPC_STAT,
            ShmctlCmds::IPC_SET,
            ShmctlCmds::IPC_RMID,
            ShmctlCmds::SHM_LOCK,
            ShmctlCmds::SHM_UNLOCK,
        ] {
            assert_eq!(shmctl_subject(cmd, 3), IpcSubject::Id(3), "{:?}", cmd);
        }
    }

    /// `SHM_LOCK` / `SHM_UNLOCK` are real commands (not the `_` EINVAL
    /// bucket). With no swap they are no-ops after the ownership check,
    /// but they must not be reported as unknown.
    #[test]
    fn lock_and_unlock_are_named_id_commands() {
        assert_eq!(shmctl_subject(ShmctlCmds::SHM_LOCK, 1), IpcSubject::Id(1));
        assert_eq!(shmctl_subject(ShmctlCmds::SHM_UNLOCK, 1), IpcSubject::Id(1));
        assert_eq!(ShmctlCmds::try_from(11usize), Ok(ShmctlCmds::SHM_LOCK));
        assert_eq!(ShmctlCmds::try_from(12usize), Ok(ShmctlCmds::SHM_UNLOCK));
        assert!(ShmctlCmds::try_from(99usize).is_err());
    }

    /// `SHM_INFO` returns the highest index, 0 for an empty table; the
    /// `SHM_STAT`s return the id found there; `IPC_STAT` returns 0.
    #[test]
    fn the_return_values_ipcs_walks_by() {
        assert_eq!(ipc_info_result(None), 0);
        assert_eq!(ipc_info_result(Some(0)), 0);
        assert_eq!(ipc_info_result(Some(6)), 6);
    }

    /// The two structs userspace reads, in the 64-bit layout: `shm_info` is
    /// 48 bytes, `shminfo64` is 72, and `IPC_INFO` carries Linux's limits.
    #[test]
    fn the_info_structs_have_the_uapi_size_and_values() {
        assert_eq!(core::mem::size_of::<ShmInfo>(), 48);
        assert_eq!(core::mem::size_of::<ShmInfo64>(), 72);
        let d = ShmInfo64::linux_defaults();
        assert_eq!((d.shmmin, d.shmmni, d.shmseg), (1, 4096, 4096));
        assert_eq!(d.shmmax, usize::MAX - (1 << 24));
        assert_eq!(d.shmall, d.shmmax);
    }
}

#[cfg(test)]
mod shmat_place_tests {
    //! What `shmat(id, addr, shmflg)` does with its flags and address, which
    //! the old code did not do at all: it answered every attach with one fixed
    //! `READ|WRITE|EXECUTE|USER` and passed `None` as the address, so
    //! `SHM_RDONLY` was ignored (a read-only attach came back writable) and a
    //! requested address was ignored (the segment landed wherever the kernel
    //! chose, and the caller was told so only by the return value).

    use super::{
        msgrcv_bufsz, msgrcv_copy_flags, sem_flags, semop_count, shmat_flags_and_place, SemFlags,
        ShmatPlace, IPC_NOWAIT, MSG_COPY, MSG_EXCEPT, MSG_NOERROR, SEMOPM, SHMLBA, SHM_EXEC,
        SHM_RDONLY, SHM_REMAP, SHM_RND,
    };
    use crate::vm::MMAP_MIN_ADDR;
    use crate::LxError;
    use zircon_object::vm::*;

    /// An address well above `vm.mmap_min_addr`, so a test about placement is
    /// not also a test about the floor. `8 * SHMLBA` (32 KiB) used to be the
    /// number here, which is *under* the 64 KiB floor.
    const OK_BASE: usize = MMAP_MIN_ADDR + 8 * SHMLBA;

    /// A read-only attach must come back read-only. This is the correctness --
    /// and security -- fix: a program that attaches `SHM_RDONLY` and then
    /// stores has to take `SIGSEGV`, not scribble over a segment it asked the
    /// kernel to protect.
    #[test]
    fn shm_rdonly_drops_write() {
        let (flags, _) = shmat_flags_and_place(SHM_RDONLY, 0).unwrap();
        assert!(flags.contains(MMUFlags::READ));
        assert!(
            !flags.contains(MMUFlags::WRITE),
            "SHM_RDONLY must not leave the mapping writable"
        );
        // USER is never dropped, whatever else changes (the glxgears #PF).
        assert!(flags.contains(MMUFlags::USER));
        // And EXECUTE stays even here: see the note on the default attach.
        assert!(flags.contains(MMUFlags::EXECUTE));
    }

    /// The default attach is read/write. Nothing about adding the read-only
    /// path may quietly make the ordinary attach read-only.
    ///
    /// **And it is executable**, which is not what Linux does: `do_shmat`
    /// asks for `PROT_EXEC` only when the caller passed `SHM_EXEC`. This
    /// pins what Eclipse does today rather than changing it -- every
    /// attachment here has been executable from the start, the graphics path
    /// runs over `shmat`, and narrowing it is a behaviour change that wants
    /// its own look. Dropping `EXECUTE` used to pass green, so the day
    /// somebody does narrow it, it will be on purpose and it will show here.
    /// `shmat(id, NULL, SHM_EXEC)` and `SHM_EXEC | SHM_RDONLY`: executable
    /// as Linux maps them, and the read-only one still read-only.
    #[test]
    fn shm_exec_attaches_executable() {
        let (flags, _) = shmat_flags_and_place(SHM_EXEC, 0).unwrap();
        assert!(flags.contains(MMUFlags::RXW | MMUFlags::USER));
        let (flags, _) = shmat_flags_and_place(SHM_EXEC | SHM_RDONLY, 0).unwrap();
        assert!(flags.contains(MMUFlags::READ | MMUFlags::EXECUTE));
        assert!(!flags.contains(MMUFlags::WRITE));
    }

    #[test]
    fn a_default_attach_is_read_write_and_executable() {
        let (flags, _) = shmat_flags_and_place(0, 0).unwrap();
        assert!(flags.contains(MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER));
        assert!(
            flags.contains(MMUFlags::EXECUTE),
            "an attachment stopped being executable; Linux would agree, but say so on purpose"
        );
    }

    /// `semop(2)`'s two boundaries, neither of which a unit test could reach
    /// while they lived inside an `async` method of `Syscall`.
    #[test]
    fn semop_takes_between_one_and_semopm_operations() {
        assert_eq!(
            semop_count(0),
            Err(LxError::EINVAL),
            "an empty array is EINVAL"
        );
        assert_eq!(semop_count(1), Ok(1), "one operation is a real call");
        assert_eq!(
            semop_count(SEMOPM),
            Ok(SEMOPM),
            "SEMOPM operations is the largest call that works"
        );
        assert_eq!(
            semop_count(SEMOPM + 1),
            Err(LxError::E2BIG),
            "one past SEMOPM is E2BIG, not a shorter call"
        );
        assert_eq!(semop_count(usize::MAX), Err(LxError::E2BIG));

        // And the limit is the number Linux uses, not whatever the guard
        // happens to compare against.
        assert_eq!(SEMOPM, 500);
    }

    /// `sem_flg` is read for IPC_NOWAIT and SEM_UNDO only; Linux ignores any
    /// other bit, so a stray one neither fails the call nor hides a real one.
    #[test]
    fn sem_flg_keeps_nowait_and_undo_and_ignores_the_rest() {
        assert_eq!(sem_flags(0), Ok(SemFlags::empty()));
        assert_eq!(
            sem_flags(SemFlags::IPC_NOWAIT.bits()),
            Ok(SemFlags::IPC_NOWAIT)
        );
        assert_eq!(sem_flags(SemFlags::SEM_UNDO.bits()), Ok(SemFlags::SEM_UNDO));
        assert_eq!(
            sem_flags((SemFlags::IPC_NOWAIT | SemFlags::SEM_UNDO).bits()),
            Ok(SemFlags::IPC_NOWAIT | SemFlags::SEM_UNDO)
        );
        assert_eq!(sem_flags(0x1), Ok(SemFlags::empty()), "bit 0 is ignored");
        assert_eq!(
            sem_flags(SemFlags::IPC_NOWAIT.bits() | 0x1),
            Ok(SemFlags::IPC_NOWAIT),
            "a stray bit must not hide a valid one"
        );
    }

    /// `MSG_COPY` peeks without consuming, and only with `IPC_NOWAIT` and
    /// without `MSG_EXCEPT`.
    #[test]
    fn msg_copy_is_refused_not_turned_into_a_destructive_recv() {
        assert_eq!(msgrcv_copy_flags(0), Ok(false));
        assert_eq!(msgrcv_copy_flags(MSG_NOERROR | MSG_EXCEPT), Ok(false));
        assert_eq!(
            msgrcv_copy_flags(MSG_COPY),
            Err(LxError::EINVAL),
            "COPY without IPC_NOWAIT"
        );
        assert_eq!(
            msgrcv_copy_flags(MSG_COPY | MSG_EXCEPT | IPC_NOWAIT),
            Err(LxError::EINVAL),
            "COPY|EXCEPT"
        );
        assert_eq!(msgrcv_copy_flags(MSG_COPY | IPC_NOWAIT), Ok(true), "a copy");
    }

    /// `msgrcv(..., (size_t)-1, …)` must be `EINVAL`, not an unlimited buffer.
    #[test]
    fn a_negative_msgrcv_bufsz_is_einval() {
        assert_eq!(msgrcv_bufsz(0), Ok(0));
        assert_eq!(msgrcv_bufsz(8192), Ok(8192));
        assert_eq!(msgrcv_bufsz(1usize << 63), Err(LxError::EINVAL));
        assert_eq!(msgrcv_bufsz(usize::MAX), Err(LxError::EINVAL));
    }

    /// `addr == 0` lets the kernel choose -- the MIT-SHM path, and the only
    /// one the old code ever really took. It must stay `Anywhere` regardless
    /// of the other flags, except `SHM_REMAP`, which needs a concrete range.
    #[test]
    fn a_null_address_is_placed_anywhere() {
        assert_eq!(shmat_flags_and_place(0, 0).unwrap().1, ShmatPlace::Anywhere);
        assert_eq!(
            shmat_flags_and_place(SHM_RND, 0).unwrap().1,
            ShmatPlace::Anywhere,
            "SHM_RND on a null address still means 'anywhere', not 'at 0'"
        );
    }

    /// `SHM_REMAP` with a NULL address is EINVAL (`do_shmat`), not a silent
    /// free placement that pretends the flag was never set.
    #[test]
    fn shm_remap_with_a_null_address_is_einval() {
        assert_eq!(shmat_flags_and_place(SHM_REMAP, 0), Err(LxError::EINVAL));
        assert_eq!(
            shmat_flags_and_place(SHM_REMAP | SHM_RDONLY | SHM_RND, 0),
            Err(LxError::EINVAL),
            "other valid bits must not hide SHM_REMAP|NULL"
        );
    }

    /// A page-aligned address without `SHM_RND` is honoured as given.
    #[test]
    fn an_aligned_address_is_placed_there() {
        let addr = OK_BASE;
        assert_eq!(
            shmat_flags_and_place(0, addr).unwrap().1,
            ShmatPlace::At(addr)
        );
    }

    /// A non-aligned address WITHOUT `SHM_RND` is `EINVAL`. The old code
    /// ignored the address entirely, so this request used to succeed at some
    /// unrelated address -- the opposite of what the caller asked for.
    #[test]
    fn a_misaligned_address_without_rnd_is_einval() {
        let addr = OK_BASE + 1;
        assert_eq!(shmat_flags_and_place(0, addr), Err(LxError::EINVAL));
    }

    /// `SHM_RND` rounds the address DOWN to the nearest `SHMLBA`, and never
    /// up: the segment must not start above where the caller pointed.
    #[test]
    fn shm_rnd_rounds_the_address_down() {
        let below = OK_BASE;
        // Anywhere inside the page rounds back to its base.
        for extra in [1, 17, SHMLBA - 1] {
            assert_eq!(
                shmat_flags_and_place(SHM_RND, below + extra).unwrap().1,
                ShmatPlace::At(below),
                "SHM_RND must round {} down to {}",
                below + extra,
                below
            );
        }
        // An already-aligned address is left where it is.
        assert_eq!(
            shmat_flags_and_place(SHM_RND, below).unwrap().1,
            ShmatPlace::At(below)
        );
    }

    /// The permission flags and the placement are independent: `SHM_RDONLY`
    /// and `SHM_RND` set together must give a read-only mapping AND a
    /// rounded-down address, not one or the other.
    #[test]
    fn rdonly_and_rnd_both_take_effect_together() {
        let (flags, place) = shmat_flags_and_place(SHM_RDONLY | SHM_RND, OK_BASE + 3).unwrap();
        assert!(!flags.contains(MMUFlags::WRITE));
        assert_eq!(place, ShmatPlace::At(OK_BASE));
    }

    /// An attach under `vm.mmap_min_addr` is `EPERM`, and the one that gets
    /// there by rounding is the dangerous one: `shmat(id, (void *) 1,
    /// SHM_RND)` used to round to 0 and map the segment over the null page,
    /// which costs the process its NULL-dereference protection for good.
    #[test]
    fn an_attach_under_the_floor_is_refused_even_after_rounding() {
        for addr in [1, SHMLBA - 1, SHMLBA, MMAP_MIN_ADDR - SHMLBA] {
            assert_eq!(
                shmat_flags_and_place(SHM_RND, addr),
                Err(LxError::EPERM),
                "{addr:#x} rounds under the floor"
            );
        }
        assert_eq!(
            shmat_flags_and_place(0, SHMLBA),
            Err(LxError::EPERM),
            "an aligned address under the floor is refused too"
        );
        // The floor itself is fine, and a null address still means "anywhere"
        // (the kernel picks, above the floor, in `sys_shmat`).
        assert_eq!(
            shmat_flags_and_place(0, MMAP_MIN_ADDR).unwrap().1,
            ShmatPlace::At(MMAP_MIN_ADDR)
        );
        assert_eq!(
            shmat_flags_and_place(SHM_RND, 0).unwrap().1,
            ShmatPlace::Anywhere
        );
    }
}

#[cfg(test)]
mod ipc_access_tests {
    //! Which access each `semctl` command and each `shmat` needs. The two are
    //! the only places where the answer is not simply "read" or "write": the
    //! rest of the IPC syscalls each want one fixed bit, so they ask for it
    //! inline.

    use super::*;

    /// `IPC_SET` and `IPC_RMID` are not `ipcperms`'s question: they ask who
    /// may *change* the set, which is `may_control`, and they answer `EPERM`.
    #[test]
    fn the_two_control_commands_are_not_an_access_question() {
        assert_eq!(semctl_access(&SemctlCmds::IPC_RMID), None);
        assert_eq!(semctl_access(&SemctlCmds::IPC_SET), None);
    }

    /// Reading a value or the `semid_ds` needs read; writing one needs write.
    #[test]
    fn semctl_splits_its_commands_into_readers_and_writers() {
        for cmd in [
            SemctlCmds::IPC_STAT,
            SemctlCmds::GETPID,
            SemctlCmds::GETVAL,
            SemctlCmds::GETALL,
            SemctlCmds::GETNCNT,
            SemctlCmds::GETZCNT,
        ] {
            assert_eq!(semctl_access(&cmd), Some(IPC_R), "{cmd:?}");
        }
        for cmd in [SemctlCmds::SETVAL, SemctlCmds::SETALL] {
            assert_eq!(semctl_access(&cmd), Some(IPC_W), "{cmd:?}");
        }
    }

    /// `do_shmat`: read always, write unless the caller asked for
    /// `SHM_RDONLY`. Attaching a read-only segment read-write is EACCES, and
    /// that is the whole reason the two are not the same request.
    #[test]
    fn a_read_only_attach_asks_for_less_than_a_writable_one() {
        assert_eq!(shmat_access(0), IPC_R | IPC_W);
        assert_eq!(shmat_access(SHM_RDONLY), IPC_R);
        assert!(!shmat_ceiling(SHM_RDONLY).contains(MMUFlags::WRITE));
        assert!(shmat_ceiling(0).contains(MMUFlags::WRITE));
        assert_eq!(shmat_access(SHM_RDONLY | SHM_RND), IPC_R);
        assert_eq!(shmat_access(SHM_RND), IPC_R | IPC_W);
    }
}

#[cfg(test)]
mod benches {
    //! System V IPC: `semop`'s plan, `semctl`'s bulk value transfers,
    //! `shmat`'s placement, and the argument work of `semget`, `msgrcv` and
    //! the three `*ctl` calls.
    //!
    //! `plan_semop` is the row that matters. `semop(2)` is atomic, so the
    //! whole `sembuf` array has to be shown to fit *before* a single
    //! semaphore moves -- which means a copy of the set's values and a walk
    //! of the operations, per call, every call. The families (1 / 16 / 500
    //! operations, and a set of 16 against one of 512) say what each half of
    //! that costs, and they are the numbers a program using a large
    //! semaphore array as a barrier is paying.
    //!
    //! Every row black-boxes its inputs. Two cycles (~0.6 ns) is `b.iter`'s
    //! own loop; a row there with an opaque input is a real compare and
    //! branch, with a constant input it is a call that was folded away.

    use super::*;
    use test::{black_box, Bencher};

    /// A semaphore set of `n` semaphores, each at 1: the shape a barrier or
    /// a resource pool holds.
    fn values(n: usize) -> Vec<isize> {
        alloc::vec![1isize; n]
    }

    /// `n` operations, each taking one unit of a different semaphore, which
    /// is the atomic multi-lock `semop` exists for.
    fn ops(n: usize) -> Vec<SemBuf> {
        (0..n).map(|i| SemBuf::new(i as u16, -1, 0)).collect()
    }

    /// One operation on a set of sixteen: the per-call cost, since the walk
    /// runs once. The copy of the set is in here too, and the pair with the
    /// 512-semaphore row below separates them.
    #[bench]
    fn plan_semop_of_1_op_on_16_semaphores(b: &mut Bencher) {
        let (v, o) = (values(16), ops(1));
        b.iter(|| black_box(plan_semop(black_box(&v), black_box(&o))));
    }

    /// Sixteen operations on the same set: a full barrier pass.
    #[bench]
    fn plan_semop_of_16_ops_on_16_semaphores(b: &mut Bencher) {
        let (v, o) = (values(16), ops(16));
        b.iter(|| black_box(plan_semop(black_box(&v), black_box(&o))));
    }

    /// `SEMOPM` operations, the largest call Linux allows, on a set wide
    /// enough to hold them.
    #[bench]
    fn plan_semop_of_500_ops_on_512_semaphores(b: &mut Bencher) {
        let (v, o) = (values(512), ops(500));
        b.iter(|| black_box(plan_semop(black_box(&v), black_box(&o))));
    }

    /// One operation on a set of 512. Against the one-op-on-sixteen row
    /// this is the copy alone, which is the cost `semop` pays for the set's
    /// *size* rather than for the work asked of it.
    #[bench]
    fn plan_semop_of_1_op_on_512_semaphores(b: &mut Bencher) {
        let (v, o) = (values(512), ops(1));
        b.iter(|| black_box(plan_semop(black_box(&v), black_box(&o))));
    }

    /// An operation that cannot proceed: the plan stops at it and names it,
    /// having moved nothing. This is what every contended `semop` reaches.
    #[bench]
    fn plan_semop_that_would_block(b: &mut Bencher) {
        let v = alloc::vec![0isize; 16];
        let o = ops(16);
        b.iter(|| black_box(plan_semop(black_box(&v), black_box(&o))));
    }

    /// `semctl(GETALL)` over a set of 512, clamped to `SEMVMX` on the way
    /// out.
    #[bench]
    fn semctl_getall_of_512(b: &mut Bencher) {
        let snapshot: Vec<(isize, u64)> = (0..512).map(|i| (i as isize, 0u64)).collect();
        b.iter(|| black_box(getall_values(black_box(&snapshot))));
    }

    /// `semctl(SETALL)` of 512 values, judged whole before any is applied.
    #[bench]
    fn semctl_setall_of_512(b: &mut Bencher) {
        let raw: Vec<u16> = (0..512).map(|i| (i % 100) as u16).collect();
        b.iter(|| black_box(setall_values(black_box(&raw))));
    }

    /// The same with one value out of range, which must refuse the whole
    /// array. The last entry, so the scan runs to the end.
    #[bench]
    fn semctl_setall_of_512_refused(b: &mut Bencher) {
        let mut raw: Vec<u16> = (0..512).map(|i| (i % 100) as u16).collect();
        raw[511] = u16::MAX;
        b.iter(|| black_box(setall_values(black_box(&raw))));
    }

    /// `semctl(SETVAL)`'s single value.
    #[bench]
    fn semctl_setval_arg(b: &mut Bencher) {
        b.iter(|| black_box(setval_from_arg(black_box(7))));
    }

    /// How many operations one `semop` will carry out, checked before the
    /// array is read.
    #[bench]
    fn semop_count_arg(b: &mut Bencher) {
        b.iter(|| black_box(semop_count(black_box(16))));
    }

    /// One `sembuf`'s `sem_flg`, with a bit Linux ignores.
    #[bench]
    fn semop_flags_arg(b: &mut Bencher) {
        b.iter(|| black_box(sem_flags(black_box(0x1000))));
    }

    /// `semget`'s `nsems`.
    #[bench]
    fn semget_nsems_arg(b: &mut Bencher) {
        b.iter(|| black_box(semget_nsems(black_box(16))));
    }

    /// `shmat`'s flags, turned into the mapping's permissions and where it
    /// may go.
    #[bench]
    fn shmat_flags_and_placement(b: &mut Bencher) {
        b.iter(|| black_box(shmat_flags_and_place(black_box(0), black_box(0))));
    }

    /// `shmat(shmid, addr, SHM_RND)`: the arm that rounds the address down.
    #[bench]
    fn shmat_rounded_address(b: &mut Bencher) {
        b.iter(|| black_box(rounded_attach_addr(black_box(0x1000_0fff))));
    }

    /// Which permission `shmat` needs, from its flags.
    #[bench]
    fn shmat_access_mode(b: &mut Bencher) {
        b.iter(|| black_box(shmat_access(black_box(0))));
    }

    /// `msgrcv`'s `msgflg` and `msgsz`.
    #[bench]
    fn msgrcv_args(b: &mut Bencher) {
        b.iter(|| {
            black_box((
                msgrcv_copy_flags(black_box(0)),
                msgrcv_bufsz(black_box(4096)),
            ))
        });
    }

    /// Which object a `semctl` or `msgctl` command names: the set itself, or
    /// one semaphore in it, or a table index.
    #[bench]
    fn ipc_ctl_subject(b: &mut Bencher) {
        b.iter(|| {
            black_box((
                semctl_subject(black_box(SemctlCmds::GETVAL), black_box(3)),
                msgctl_subject(black_box(2), black_box(0)),
            ))
        });
    }
}

#[cfg(test)]
mod command_number_tests {
    //! The numbers `semctl`, `shmctl`, `msgctl`, `semop` and `msgrcv` are
    //! made of, written out here from the headers and compared against
    //! nothing else in the tree.
    //!
    //! Every one of these is a word userspace hands in: the third argument of
    //! `semctl(2)` and `shmctl(2)`, the second of `msgctl(2)`, the flag word
    //! of `semop(2)` and `msgrcv(2)`. Nothing inside this kernel can check
    //! one, because the `match` arm and the number it matches are the same
    //! constant and agree with each other whatever it says. Measured by
    //! mutation over the whole suite, 22 of these 28 numbers could be changed
    //! without a single test noticing.
    //!
    //! `IPC_RMID` is the one that costs. It is the command that *destroys*
    //! the object, and it sits next to `IPC_STAT`, which only reads it. A
    //! number that drifted so that one arrived as the other would have
    //! `ipcs -q` deleting the queues it was asked to list, and nothing would
    //! report an error.
    //!
    //! The four shared commands are written out three times in this file ---
    //! once in each of the two tables and once as the plain constants
    //! `msgctl` uses --- so the second test here is that the three agree.

    use super::*;

    #[test]
    fn the_commands_every_ipc_object_takes_are_the_numbers_linux_ipc_h_gives() {
        assert_eq!(IPC_RMID, 0, "destroys the object");
        assert_eq!(IPC_SET, 1);
        assert_eq!(IPC_STAT, 2);
        assert_eq!(IPC_INFO, 3);
    }

    #[test]
    fn the_three_command_tables_agree_on_the_shared_four() {
        // Nothing in the compiler keeps these in step: they are three
        // separate declarations of one set of ABI numbers, and a `semctl`
        // and a `msgctl` that disagreed about which number means "remove"
        // would be two different kernels to the same libc.
        let rows: &[(&str, usize, SemctlCmds, ShmctlCmds)] = &[
            (
                "IPC_RMID",
                IPC_RMID,
                SemctlCmds::IPC_RMID,
                ShmctlCmds::IPC_RMID,
            ),
            ("IPC_SET", IPC_SET, SemctlCmds::IPC_SET, ShmctlCmds::IPC_SET),
            (
                "IPC_STAT",
                IPC_STAT,
                SemctlCmds::IPC_STAT,
                ShmctlCmds::IPC_STAT,
            ),
            (
                "IPC_INFO",
                IPC_INFO,
                SemctlCmds::IPC_INFO,
                ShmctlCmds::IPC_INFO,
            ),
        ];
        for &(name, plain, sem, shm) in rows {
            assert_eq!(sem as usize, plain, "{} differs in SemctlCmds", name);
            assert_eq!(shm as usize, plain, "{} differs in ShmctlCmds", name);
        }
    }

    #[test]
    fn the_semctl_commands_are_the_numbers_linux_sem_h_gives() {
        // `<linux/sem.h>`, which starts the per-object commands at 11 and
        // leaves 4 to 10 unused. `GETVAL` and `SETVAL` read and write one
        // semaphore's value, so swapping their numbers makes a read into a
        // write of whatever the caller left in `arg`.
        assert_eq!(SemctlCmds::GETPID as usize, 11);
        assert_eq!(SemctlCmds::GETVAL as usize, 12);
        assert_eq!(SemctlCmds::GETALL as usize, 13);
        assert_eq!(SemctlCmds::GETNCNT as usize, 14);
        assert_eq!(SemctlCmds::GETZCNT as usize, 15);
        assert_eq!(SemctlCmds::SETVAL as usize, 16);
        assert_eq!(SemctlCmds::SETALL as usize, 17);
        assert_eq!(SemctlCmds::SEM_STAT as usize, 18);
        assert_eq!(SemctlCmds::SEM_INFO as usize, 19);
        assert_eq!(SemctlCmds::SEM_STAT_ANY as usize, 20);
    }

    #[test]
    fn the_shmctl_commands_are_the_numbers_linux_shm_h_gives() {
        // `<linux/shm.h>` reuses 11 to 15 for its own five, which is why a
        // number copied from the wrong header still looks plausible:
        // `SHM_STAT` is 13 and `GETALL` is 13, and they are different calls.
        assert_eq!(ShmctlCmds::SHM_LOCK as usize, 11);
        assert_eq!(ShmctlCmds::SHM_UNLOCK as usize, 12);
        assert_eq!(ShmctlCmds::SHM_STAT as usize, 13);
        assert_eq!(ShmctlCmds::SHM_INFO as usize, 14);
        assert_eq!(ShmctlCmds::SHM_STAT_ANY as usize, 15);
    }

    #[test]
    fn the_msgctl_commands_are_the_numbers_linux_msg_h_gives() {
        // `<linux/msg.h>`, and `ipcs -q` walks the table with `MSG_STAT`.
        assert_eq!(MSG_STAT, 11);
        assert_eq!(MSG_INFO, 12);
        assert_eq!(MSG_STAT_ANY, 13);
        // And the five `msgctl` takes are five different commands.
        let all = [
            IPC_RMID,
            IPC_SET,
            IPC_STAT,
            IPC_INFO,
            MSG_STAT,
            MSG_INFO,
            MSG_STAT_ANY,
        ];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b, "two msgctl commands share a number");
            }
        }
    }

    #[test]
    fn the_shmat_flags_are_the_octal_numbers_linux_shm_h_gives() {
        // Written in octal, which is how `<linux/shm.h>` writes them.
        // `SHM_RDONLY` is the one with teeth: lost, a read-only attach
        // becomes writable and the caller can corrupt a segment it was only
        // given to read.
        assert_eq!(SHM_RDONLY, 0o10000);
        assert_eq!(SHM_RND, 0o20000);
        assert_eq!(SHM_REMAP, 0o40000);
        // Three consecutive bits, and none of them the 0o100000 the header
        // keeps for `SHM_EXEC`.
        for f in [SHM_RDONLY, SHM_RND, SHM_REMAP] {
            assert_eq!(f.count_ones(), 1);
            assert_ne!(f, 0o100000, "0o100000 is SHM_EXEC");
        }
        assert_eq!(SHM_RND, SHM_RDONLY << 1);
        assert_eq!(SHM_REMAP, SHM_RND << 1);
        assert_eq!(SHM_EXEC, 0o100000);
    }

    #[test]
    fn the_wait_and_receive_flags_are_the_numbers_the_headers_give() {
        // `IPC_NOWAIT` is written twice in this file, once in octal for
        // `msgsnd`/`msgrcv` and once in hex inside `SemFlags` for `semop`,
        // and they are the same bit of the same ABI: `00004000` is `0x800`.
        assert_eq!(IPC_NOWAIT, 0o4000);
        assert_eq!(SemFlags::IPC_NOWAIT.bits(), 0x800);
        assert_eq!(IPC_NOWAIT, SemFlags::IPC_NOWAIT.bits() as usize);
        // `SEM_UNDO` is the one the kernel has to honour on exit: lost, a
        // process that dies holding a semaphore never gives it back and
        // every other waiter blocks forever.
        assert_eq!(SemFlags::SEM_UNDO.bits(), 0x1000);
        // `<linux/msg.h>`'s three, in its own octal.
        assert_eq!(MSG_NOERROR, 0o10000);
        assert_eq!(MSG_EXCEPT, 0o20000);
        assert_eq!(MSG_COPY, 0o40000);
        let recv = [MSG_NOERROR, MSG_EXCEPT, MSG_COPY];
        for (i, a) in recv.iter().enumerate() {
            assert_eq!(a.count_ones(), 1);
            assert_ne!(*a, IPC_NOWAIT, "msgrcv takes IPC_NOWAIT too");
            for b in &recv[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }
}
#[cfg(test)]
mod sembuf_layout_tests {
    //! `struct sembuf` as `semop(2)` reads it from userspace.
    //!
    //! `semop` takes an array of these straight from the caller, so the
    //! offsets are what decides which short is the semaphore number, which
    //! is the operation and which is the flags. Swapping `op` and `flags`
    //! compiles clean and turns every `SEM_UNDO` into an operation of
    //! +0x1000 on the semaphore. Nothing pinned it.
    //!
    //! Against `include/uapi/linux/sem.h`.

    use super::*;
    use core::mem::{align_of, offset_of, size_of};

    #[test]
    fn sembuf_is_the_three_shorts_of_the_sysv_struct_sembuf() {
        assert_eq!(size_of::<SemBuf>(), 6);
        assert_eq!(align_of::<SemBuf>(), 2);
        assert_eq!(offset_of!(SemBuf, num), 0);
        assert_eq!(offset_of!(SemBuf, op), 2);
        assert_eq!(offset_of!(SemBuf, flags), 4);
        assert_eq!(offset_of!(SemBuf, flags) + 2, 6);
    }
}

/// The four `*_INFO` answers, field by field.
///
/// `IPC_INFO`, `SEM_INFO`, `MSG_INFO` and `SHM_INFO` copy these straight into
/// a buffer the caller sized from its own headers, so the order of the fields
/// is the ABI. Every one of them already had its *size* checked -- `ShmInfo`
/// even has a `const_assert_eq!` in production -- and that is not the same
/// thing: swapping two neighbours of the same width keeps the size and the
/// alignment untouched by construction. Twenty-three such swaps left all four
/// sizes exactly as they were, and not one of them was caught.
///
/// What that gets wrong is quiet. `ipcs -u` would report the resident pages as
/// the swapped ones, or the maximum number of semaphores per set as the
/// system-wide maximum: numbers that stay plausible and that nobody can tell
/// are wrong by looking at them.
#[cfg(test)]
mod info_layout_tests {
    use super::*;
    use core::mem::{align_of, offset_of, size_of};

    /// `struct seminfo`, `include/uapi/linux/sem.h`: ten `int` in this order,
    /// which `semctl_info` fills.
    #[test]
    fn struct_seminfo_is_ten_ints_in_the_headers_order() {
        assert_eq!(size_of::<SemInfo>(), 40);
        assert_eq!(align_of::<SemInfo>(), 4);
        assert_eq!(offset_of!(SemInfo, semmap), 0);
        assert_eq!(offset_of!(SemInfo, semmni), 4);
        assert_eq!(offset_of!(SemInfo, semmns), 8);
        assert_eq!(offset_of!(SemInfo, semmnu), 12);
        assert_eq!(offset_of!(SemInfo, semmsl), 16);
        assert_eq!(offset_of!(SemInfo, semopm), 20);
        assert_eq!(offset_of!(SemInfo, semume), 24);
        assert_eq!(offset_of!(SemInfo, semusz), 28);
        assert_eq!(offset_of!(SemInfo, semvmx), 32);
        assert_eq!(offset_of!(SemInfo, semaem), 36);
    }

    /// `struct msginfo`, `include/uapi/linux/msg.h`: seven `int` and then an
    /// `unsigned short`, which is why the record is thirty bytes of fields in
    /// thirty-two bytes of struct.
    #[test]
    fn struct_msginfo_is_seven_ints_and_then_a_short() {
        assert_eq!(size_of::<MsgInfo>(), 32);
        assert_eq!(align_of::<MsgInfo>(), 4);
        assert_eq!(offset_of!(MsgInfo, msgpool), 0);
        assert_eq!(offset_of!(MsgInfo, msgmap), 4);
        assert_eq!(offset_of!(MsgInfo, msgmax), 8);
        assert_eq!(offset_of!(MsgInfo, msgmnb), 12);
        assert_eq!(offset_of!(MsgInfo, msgmni), 16);
        assert_eq!(offset_of!(MsgInfo, msgssz), 20);
        assert_eq!(offset_of!(MsgInfo, msgtot), 24);
        assert_eq!(offset_of!(MsgInfo, msgseg), 28);
        // Two bytes of the thirty-two are the tail padding after the short.
        assert_eq!(offset_of!(MsgInfo, msgseg) + 2, 30);
    }

    /// `struct shm_info`, `include/uapi/linux/shm.h`: an `int` and then five
    /// `__kernel_ulong_t`. The four bytes after `used_ids` are padding C puts
    /// in exactly where Rust does, which is the only reason forty-eight bytes
    /// is the right answer for six fields.
    #[test]
    fn struct_shm_info_is_an_int_then_five_words_past_its_padding() {
        assert_eq!(size_of::<ShmInfo>(), 48);
        assert_eq!(align_of::<ShmInfo>(), 8);
        assert_eq!(offset_of!(ShmInfo, used_ids), 0);
        assert_eq!(offset_of!(ShmInfo, shm_tot), 8);
        assert_eq!(offset_of!(ShmInfo, shm_rss), 16);
        assert_eq!(offset_of!(ShmInfo, shm_swp), 24);
        assert_eq!(offset_of!(ShmInfo, swap_attempts), 32);
        assert_eq!(offset_of!(ShmInfo, swap_successes), 40);
    }

    /// `struct shminfo64`, `include/uapi/linux/shm.h`: five
    /// `__kernel_ulong_t` and then four more the header spells out one by one
    /// as `__unused1..4`, which this struct keeps as one array of the same
    /// width and count.
    #[test]
    fn struct_shminfo64_is_five_words_and_four_unused_ones() {
        assert_eq!(size_of::<ShmInfo64>(), 72);
        assert_eq!(align_of::<ShmInfo64>(), 8);
        assert_eq!(offset_of!(ShmInfo64, shmmax), 0);
        assert_eq!(offset_of!(ShmInfo64, shmmin), 8);
        assert_eq!(offset_of!(ShmInfo64, shmmni), 16);
        assert_eq!(offset_of!(ShmInfo64, shmseg), 24);
        assert_eq!(offset_of!(ShmInfo64, shmall), 32);
        assert_eq!(offset_of!(ShmInfo64, unused), 40);
        assert_eq!(size_of::<[usize; 4]>(), 32);
        assert_eq!(
            size_of::<ShmInfo64>() - offset_of!(ShmInfo64, unused),
            32,
            "the four unused words are the whole tail"
        );
    }
}

/// System V semaphores reached through the syscall: a set made in one
/// process and operated from another, the array that lands whole or not at
/// all, and the park a blocked `semop` goes into.
#[cfg(test)]
mod sem_wiring_tests;

/// `semctl` reached through the syscall: what its first argument names,
/// which of its fourteen commands needs what, and the two stamps a set keeps.
#[cfg(test)]
mod semctl_wiring_tests;

/// System V message queues reached through the syscall: a message sent in
/// one process and taken in another, which message a receiver gets, and the
/// two parks a queue has.
#[cfg(test)]
mod msg_wiring_tests;

/// POSIX message queues reached through the syscalls.
#[cfg(test)]
mod mq_wiring_tests;

/// System V shared memory reached through the syscall: a segment made in one
/// process and read in another, where an attach lands, and what a detach
/// leaves behind.
#[cfg(test)]
mod shm_wiring_tests;

#[cfg(test)]
mod shm_size_edges_tests;

/// How many bytes the `mtype` of a `struct msgbuf` takes, and so where the
/// payload starts: `sizeof(long)` in the CALLER's ABI.
///
/// This is the whole of the `msgbuf` conversion. There is nothing else in the
/// structure: `mtext` is a run of bytes, and `msgsz` counts only those.
pub(crate) fn mtype_len(abi32: bool) -> usize {
    if abi32 {
        core::mem::size_of::<i32>()
    } else {
        core::mem::size_of::<isize>()
    }
}

/// Read a `struct msgbuf`'s `mtype` at the caller's width, sign-extending
/// the narrow one: on i386 it is a `long`, which is signed, and `msgsnd`
/// refuses anything below 1. A type of -1 read as unsigned would be
/// `4294967295` and pass the check.
fn read_mtype(msgp: usize, abi32: bool) -> LxResult<isize> {
    if !abi32 {
        return Ok(UserInPtr::<isize>::from(msgp).read()?);
    }
    Ok(UserInPtr::<i32>::from(msgp).read()? as isize)
}

/// [`read_mtype`] the other way. The value is truncated rather than refused,
/// as a `long` store on i386 is: the queue itself keeps whatever `msgsnd`
/// put in, and a 32-bit process can only ever have put a 32-bit value there.
fn write_mtype(msgp: usize, mtype: isize, abi32: bool) -> LxResult<()> {
    if !abi32 {
        UserOutPtr::<isize>::from(msgp).write(mtype)?;
        return Ok(());
    }
    UserOutPtr::<i32>::from(msgp).write(mtype as i32)?;
    Ok(())
}
