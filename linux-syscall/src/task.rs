use super::*;
use crate::outparams::hand_out_one;
use core::fmt::Debug;
use core::mem::size_of;

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use bitflags::bitflags;

use kernel_hal::context::{UserContext, UserContextField};
use linux_object::error::LxResult;
use linux_object::fs::Walker;
use linux_object::fs::{FileLike, PidFd};
use linux_object::loader::{interp_lookup_of, ExecChain, LinuxElfLoader};
use linux_object::process::{
    killable_on, prio_target, wait_child_any_interest, wait_child_any_reporting,
    wait_child_interest, wait_child_reporting, Capabilities, Credentials, IdKind, LinuxProcess,
    PrioTarget, SchedFacts, SchedRequest, WaitChildren, WaitInterest, CAP_LAST_CAP, CAP_SETGID,
    RLIMIT_NICE, RLIMIT_RTPRIO,
};
use linux_object::signal::SigInfo;
use linux_object::thread::{CurrentThreadExt, NewTask, RobustList, ThreadExt};
use linux_object::time::RUsage;
use linux_object::time::TimeSpec;
use zircon_object::object::{KernelObject, KoID, Signal};
use zircon_object::task::{
    Thread, MAX_NICE, MAX_RT_PRIO, MIN_NICE, MIN_RT_PRIO, SCHED_BATCH, SCHED_DEADLINE, SCHED_FIFO,
    SCHED_IDLE, SCHED_NORMAL, SCHED_RR,
};
use zircon_object::vm::{USER_ASPACE_BASE, USER_ASPACE_SIZE, USER_STACK_PAGES};

/// What an exec hands the new program, and when that is too much.
mod exec_args;
/// `execveat(2)`, and how both execs find what they run.
mod execveat;
use execveat::exec_target;
pub(crate) use execveat::real_path;
/// `execve`'s `de_thread`: the caller left alone in its process.
mod de_thread;
use de_thread::de_thread;
#[cfg(test)]
use de_thread::kill_siblings;
/// `kcmp(2)`.
mod kcmp;
/// `ptrace(2)`.
mod ptrace;
/// `process_vm_readv(2)` and `process_vm_writev(2)`.
mod process_vm;
/// `struct sched_attr` in and out.
mod sched_attr;
mod sched_task;
use sched_task::SchedTask;
/// The thread a forked child starts with, and the undo when it cannot have one.
mod fork_start;
/// The keep-caps, securebits and ambient `prctl` options.
mod prctl_caps;
/// `seccomp(2)`.
mod seccomp;
/// `unshare(2)` without namespaces.
mod unshare;
use prctl_caps::{PR_CAP_AMBIENT, PR_GET_SECUREBITS, PR_SET_SECUREBITS};
use sched_attr::*;

const P_ALL: i32 = 0;
const P_PID: i32 = 1;
const P_PGID: i32 = 2;
// Linux <linux/wait.h>: P_PIDFD == 3 (this was wrongly 5, so waitid() with a
// pidfd — as glib's g_child_watch_source_new() uses — matched no arm and
// returned EINVAL).
const P_PIDFD: i32 = 3;

/// A `CLONE_PIDFD` pidfd, a fork's or a thread's: what `pidfd_open(2)`
/// gives, close-on-exec and open for reading and writing.
const PIDFD_OPEN_FLAGS: linux_object::fs::OpenFlags =
    linux_object::fs::OpenFlags::CLOEXEC.union(linux_object::fs::OpenFlags::RDWR);

/// Empty `waitid(P_PIDFD)` after the pidfd's `O_NONBLOCK` forced a non-blocking
/// wait: explicit `WNOHANG` stays success-with-no-child; otherwise `EAGAIN`
/// (`kernel_waitid`).
fn pidfd_waitid_empty(caller_nohang: bool) -> Result<(), LxError> {
    if caller_nohang {
        Ok(())
    } else {
        Err(LxError::EAGAIN)
    }
}

/// `prctl(2)`'s option numbers (`<linux/prctl.h>`). Out here rather than
/// inside [`Syscall::sys_prctl`], where the `match` read each of them back
/// through the same name it was written with: a number that drifted would
/// still match itself, every test would stay green, and the only thing that
/// would break is the libc on the other side, which sends the number. A
/// `PR_SET_NAME` that drifted leaves `pthread_setname_np` with no effect, and
/// a `PR_SET_NO_NEW_PRIVS` that drifted leaves a process believing it has
/// closed the door on setuid when it has not. Neither says anything.
const PR_SET_PDEATHSIG: i32 = 1;
/// See [`PR_SET_PDEATHSIG`].
const PR_GET_PDEATHSIG: i32 = 2;
/// See [`PR_SET_PDEATHSIG`].
const PR_GET_DUMPABLE: i32 = 3;
/// Yama: who may trace this process (`PR_SET_PTRACER`).
const PR_SET_PTRACER: i32 = 0x5961_6d61;
/// See [`PR_SET_PDEATHSIG`].
const PR_SET_DUMPABLE: i32 = 4;
/// See [`PR_SET_PDEATHSIG`].
const PR_GET_KEEPCAPS: i32 = 7;
/// See [`PR_SET_PDEATHSIG`].
const PR_SET_KEEPCAPS: i32 = 8;
/// See [`PR_SET_PDEATHSIG`].
const PR_SET_NAME: i32 = 15;
/// See [`PR_SET_PDEATHSIG`].
const PR_GET_NAME: i32 = 16;
/// See [`PR_SET_PDEATHSIG`].
const PR_GET_SECCOMP: i32 = 21;
/// See [`PR_SET_PDEATHSIG`].
const PR_SET_SECCOMP: i32 = 22;
/// See [`PR_SET_PDEATHSIG`].
const PR_CAPBSET_READ: i32 = 23;
/// See [`PR_SET_PDEATHSIG`].
const PR_CAPBSET_DROP: i32 = 24;
/// See [`PR_SET_PDEATHSIG`].
const PR_SET_TIMERSLACK: i32 = 29;
/// See [`PR_SET_PDEATHSIG`].
const PR_GET_TIMERSLACK: i32 = 30;
/// See [`PR_SET_PDEATHSIG`].
const PR_SET_MM: i32 = 35;
/// See [`PR_SET_PDEATHSIG`].
const PR_SET_CHILD_SUBREAPER: i32 = 36;
/// See [`PR_SET_PDEATHSIG`].
const PR_GET_CHILD_SUBREAPER: i32 = 37;
/// See [`PR_SET_PDEATHSIG`].
const PR_SET_NO_NEW_PRIVS: i32 = 38;
/// See [`PR_SET_PDEATHSIG`].
const PR_GET_NO_NEW_PRIVS: i32 = 39;
/// See [`PR_SET_PDEATHSIG`].
const PR_GET_TID_ADDRESS: i32 = 40;
/// See [`PR_SET_PDEATHSIG`].
const PR_SET_THP_DISABLE: i32 = 41;
/// See [`PR_SET_PDEATHSIG`].
const PR_GET_THP_DISABLE: i32 = 42;

/// `PR_SET_MM_MAP`, the checkpoint/restore form that sets every field at
/// once from a `struct prctl_mm_map`.
const PR_SET_MM_MAP: usize = 14;
/// `PR_SET_MM_MAP_SIZE`: the size of that structure.
const PR_SET_MM_MAP_SIZE: usize = 15;
/// `PR_SET_MM_AUXV`, the one other option with a fourth argument.
const PR_SET_MM_AUXV: usize = 12;
/// `sizeof(struct prctl_mm_map)`: thirteen `__u64`s, a `__u64 *`, a
/// `__u32` and a `__u32` padded to eight.
const PRCTL_MM_MAP_SIZE: u32 = 104;

/// What `prctl_set_mm` does once its checks pass.
#[derive(Debug, PartialEq, Eq)]
enum SetMm {
    /// `PR_SET_MM_MAP_SIZE`: write the structure's size.
    MapSize,
}

/// `prctl_set_mm`: the checks in Linux's order. A fifth argument, or a
/// fourth on an option that takes none, is `EINVAL`; the size query needs
/// no privilege; everything else needs `CAP_SYS_RESOURCE` over the machine
/// (`EPERM`, whatever user namespace the caller holds capabilities in).
/// This kernel does not let a process rewrite where its own code, data,
/// stack, arguments or auxiliary vector are, so what a privileged caller
/// asks after that is `EINVAL`, which is what Linux answers for an option
/// or an address it will not take.
fn prctl_set_mm_verdict(opt: usize, a4: usize, a5: usize, capable: bool) -> LxResult<SetMm> {
    if a5 != 0 || (a4 != 0 && !matches!(opt, PR_SET_MM_AUXV | PR_SET_MM_MAP | PR_SET_MM_MAP_SIZE)) {
        return Err(LxError::EINVAL);
    }
    if opt == PR_SET_MM_MAP_SIZE {
        return Ok(SetMm::MapSize);
    }
    if !capable {
        return Err(LxError::EPERM);
    }
    Err(LxError::EINVAL)
}

/// Linux's default timer slack, 50 us (`init_task`'s `timer_slack_ns`), which
/// is what `PR_SET_TIMERSLACK` restores for a non-positive argument and what
/// `PR_GET_TIMERSLACK` reports until somebody sets another.
const TIMERSLACK_DEFAULT_NS: u64 = 50_000;

/// The most `argv` plus `envp` may ever take, whatever `RLIMIT_STACK` says
/// ([`exec_args::arg_limit`]): a quarter of the stack the loader actually
/// maps, the bytes plus one 8-byte table pointer per entry.
///
/// It is a bound, not an ABI number: what matters is that it stays strictly
/// below the stack image the builder lays out --- the `assert!` in there
/// PANICKED THE KERNEL from an ordinary userspace command --- and that it
/// still leaves room for one long argument.
const ARG_MAX: usize = USER_STACK_PAGES * PAGE_SIZE / 4;

/// `SCHED_RESET_ON_FORK`: OR-ed into the policy word by `sched_setscheduler`
/// and reported in it by `sched_getscheduler`; `sched_setattr` takes it as
/// `SCHED_FLAG_RESET_ON_FORK` instead.
const SCHED_RESET_ON_FORK: usize = 0x4000_0000;

/// Linux `struct sched_attr` (the v1 / 56-byte layout) used by
/// `sched_setattr(2)` / `sched_getattr(2)`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SchedAttr {
    /// Size of this structure in bytes.
    pub size: u32,
    /// Scheduling policy (a `SCHED_*` constant).
    pub sched_policy: u32,
    /// Scheduling flags (e.g. `SCHED_FLAG_RESET_ON_FORK`).
    pub sched_flags: u64,
    /// Nice value for the fair policies (-20..=19).
    pub sched_nice: i32,
    /// Static priority for the real-time policies (1..=99).
    pub sched_priority: u32,
    /// `SCHED_DEADLINE` runtime in nanoseconds (unused here).
    pub sched_runtime: u64,
    /// `SCHED_DEADLINE` relative deadline in nanoseconds (unused here).
    pub sched_deadline: u64,
    /// `SCHED_DEADLINE` period in nanoseconds (unused here).
    pub sched_period: u64,
    /// `SCHED_FLAG_UTIL_CLAMP_MIN`'s floor; this kernel has no util clamps.
    pub sched_util_min: u32,
    /// `SCHED_FLAG_UTIL_CLAMP_MAX`'s ceiling.
    pub sched_util_max: u32,
}

/// What a process that failed `execve` AFTER its address space was replaced
/// finishes with: Linux kills it with SIGSEGV (`force_sigsegv` in
/// `flush_old_exec`'s failure path), so its parent sees a death by signal,
/// `WIFSIGNALED` with `WTERMSIG == 11`. This used to be the literal `139`,
/// the number a SHELL prints for that, stored as if the process had called
/// `exit(139)`.
fn exit_code_after_failed_exec() -> i64 {
    linux_object::process::exit_code_killed_by(linux_object::signal::Signal::SIGSEGV as u8)
}

/// What a process that calls `exit(code)` or `exit_group(code)` finishes
/// with: the low byte of `code`, as `do_group_exit((error_code & 0xff) << 8)`.
/// The whole `int` was stored, and a negative one is how this kernel spells
/// a death by signal, so `exit(-1)` reached the parent as killed by SIGHUP.
fn exit_code_of(code: i32) -> i64 {
    i64::from(code & 0xff)
}

/// What `nanosleep(2)` leaves in `rem` when a signal cuts the sleep short:
/// the time that was still to go, so a loop that restarts the sleep on
/// `EINTR` with `rem` picks up where it left off.
fn nanosleep_remaining(deadline: core::time::Duration, now: core::time::Duration) -> TimeSpec {
    TimeSpec::from_duration(deadline.saturating_sub(now))
}

/// Sleep until `deadline` or until a signal is pending (see
/// `interruptible_sleep_until`); on `EINTR` the remaining time goes to
/// `rem`, when the caller gave one. Shared by `nanosleep` and the relative
/// form of `clock_nanosleep`.
pub(crate) async fn sleep_or_eintr(
    thread: &Arc<Thread>,
    deadline: core::time::Duration,
    mut rem: UserOutPtr<TimeSpec>,
    abi32: bool,
) -> LxResult<()> {
    match linux_object::process::interruptible_sleep_until(thread, deadline).await {
        Ok(()) => Ok(()),
        Err(e) => {
            if e == LxError::EINTR {
                // Linux's `restart_block`: if this was a stop and no handler
                // runs before the thread goes on, the loader makes
                // `restart_syscall` instead of the sleep, and that one sleeps
                // to this same end (`Syscall::sys_restart_syscall`).
                thread.lock_linux().restart_sleep = Some(linux_object::thread::SleepRestart {
                    deadline,
                    rem: rem.as_addr(),
                    abi32,
                });
                // `abi32`, and not a `Syscall` to ask, because this is a free
                // helper: the remainder is a `struct timespec` and so half as
                // wide to a 32-bit caller. See [`crate::narrow`].
                crate::narrow::narrow_put_if_not_null(
                    abi32,
                    &mut rem,
                    nanosleep_remaining(deadline, kernel_hal::timer::timer_now()),
                )?;
            }
            Err(e)
        }
    }
}

/// The child's final usage as `wait4(2)` and `waitid(2)` hand it out: what
/// `time(1)` prints. The struct is written in the FULL Linux layout, the
/// fields this kernel does not account for as zero.
fn child_rusage(cpu: linux_object::process::ChildCpu) -> RUsage {
    RUsage::from(cpu)
}

/// The argument of `prctl(PR_SET_KEEPCAPS)`: `kernel/sys.c` takes 0 or 1
/// and nothing else (`if (arg2 > 1) return -EINVAL`), unlike the other
/// boolean options, which read "nonzero". Neither option existed here.
pub(crate) fn keepcaps_arg(a2: usize) -> LxResult<bool> {
    match a2 {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(LxError::EINVAL),
    }
}

/// `cap_prctl_drop`, what `prctl(PR_CAPBSET_DROP, cap)` refuses: a caller
/// without `CAP_SETPCAP` (`EPERM`), asked before the number is even looked
/// at, then a number that is not a capability (`EINVAL`).
///
/// Anyone was answered 0. A sandbox that drops its bounding set as an
/// unprivileged user (a browser's content process, `bwrap` without setuid)
/// believed it had, and a probe of the unprivileged answer read "allowed".
pub(crate) fn capbset_drop_verdict(cap: usize, may_set_pcap: bool) -> LxResult<()> {
    if !may_set_pcap {
        return Err(LxError::EPERM);
    }
    if cap > CAP_LAST_CAP as usize {
        return Err(LxError::EINVAL);
    }
    Ok(())
}

/// `PR_CAPBSET_DROP` on `caps`: [`capbset_drop_verdict`] against the
/// effective set, then `cap` out of the bounding set alone
/// (`cap_prctl_drop`: `cap_lower(new->cap_bset, cap)`). The permitted set
/// keeps it until the next exec, as on Linux 6.18.
pub(crate) fn capbset_drop(caps: &mut Capabilities, cap: usize) -> LxResult<()> {
    capbset_drop_verdict(cap, caps.has(linux_object::process::CAP_SETPCAP))?;
    caps.bounding &= !(1u64 << cap);
    Ok(())
}

/// The slack `prctl(PR_SET_TIMERSLACK, arg2)` stores: `if (arg2 <= 0)
/// current->timer_slack_ns = current->default_timer_slack_ns; else
/// current->timer_slack_ns = arg2;`. Here 0 is the stored spelling of "the
/// default", which `PR_GET_TIMERSLACK` already reports as 50 µs.
///
/// `arg2` is an `unsigned long` (`SYSCALL_DEFINE5(prctl, int, option,
/// unsigned long, arg2, ...)`), so `arg2 <= 0` is `arg2 == 0`: -1 is stored
/// as `ULONG_MAX` and `PR_GET_TIMERSLACK` gives it back, as prctl(2) says
/// ("If arg2 is greater than zero ... set to this value"). This used to read
/// it as a `long` and turn every negative value into the default.
pub(crate) fn timerslack_arg(a2: usize) -> u64 {
    a2 as u64
}

/// The name `prctl(PR_SET_NAME)` stores from the bytes the caller passed:
/// `set_task_comm` copies `TASK_COMM_LEN - 1` bytes at most, to the first
/// NUL, and the kernel keeps them as bytes. `comm` is a `String` here, so
/// a byte that is not UTF-8 becomes `?` rather than a refusal.
///
/// The name used to go through `as_c_str`, which refused any invalid UTF-8
/// with `EINVAL`: a JVM's `pthread_setname_np`, which cuts a thread name to
/// 15 bytes and can cut a multibyte character in half doing so, and any
/// Latin-1 name, failed where Linux stores the bytes.
pub(crate) fn comm_from_user_bytes(bytes: &[u8]) -> alloc::string::String {
    use linux_object::thread::TASK_COMM_LEN;
    let end = bytes
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(bytes.len())
        .min(TASK_COMM_LEN - 1);
    let mut comm = alloc::string::String::with_capacity(end);
    for chunk in bytes[..end].utf8_chunks() {
        comm.push_str(chunk.valid());
        for _ in 0..chunk.invalid().len() {
            comm.push('?');
        }
    }
    comm
}

/// The end of `wait4(2)`: the pid of the child found, with its status and
/// CPU time in the two out-pointers, or 0 with both left alone.
///
/// `kernel_wait4` writes `*wstatus` only `if (ret > 0 && stat_addr)`.
/// `WNOHANG` finding nothing used to write 0 there, so a caller that kept
/// the last status in the variable (a `while (waitpid(-1, &status,
/// WNOHANG) > 0)` loop that reads `status` afterwards is the common shape)
/// had it zeroed by the call that ended the loop. The `rusage`
/// used to be dropped entirely, leaving callers to read whatever stack
/// garbage sat in their buffer.
pub(crate) fn wait4_finish(
    mut wstatus: UserOutPtr<i32>,
    mut rusage: UserOutPtr<RUsage>,
    found: Option<(KoID, i32, linux_object::process::ChildCpu)>,
    abi32: bool,
) -> SysResult {
    let Some((pid, code, cpu)) = found else {
        return Ok(0);
    };
    wstatus.write_if_not_null(code)?;
    // The status is an `int` in both ABIs; the usage is not -- 72 bytes to a
    // 32-bit caller against 144. See [`crate::narrow`].
    crate::narrow::narrow_put_if_not_null(abi32, &mut rusage, child_rusage(cpu))?;
    Ok(pid as usize)
}

/// What `waitid(2)` leaves in its two out-pointers.
pub(crate) struct WaitidReport {
    /// `infop`, always written: the `SIGCHLD` `siginfo_t` of the child
    /// reported, or, when `WNOHANG` found nothing, a `siginfo_t` with
    /// `si_signo` and `si_pid` zero, which is how the caller tells the two
    /// apart (`waitid(2)`, and `sys_waitid` in `kernel/exit.c`, which
    /// writes the six fields whatever `kernel_waitid` found).
    pub info: SigInfo,
    /// `rusage`, written only when a child was reported: `sys_waitid`
    /// copies it out under `if (err > 0)`.
    pub rusage: Option<RUsage>,
}

/// The `waitid(2)` report for what `do_wait` found: the child's pid, real
/// uid, status word and CPU time, or nothing.
pub(crate) fn waitid_report(
    child: Option<(i32, u32, i32, linux_object::process::ChildCpu)>,
) -> WaitidReport {
    match child {
        Some((pid, uid, status, cpu)) => WaitidReport {
            info: SigInfo::child_state_change(pid, uid, status),
            rusage: Some(child_rusage(cpu)),
        },
        None => WaitidReport {
            info: SigInfo::default(),
            rusage: None,
        },
    }
}

fn is_child_process(
    parent: &zircon_object::task::Process,
    child: &zircon_object::task::Process,
) -> bool {
    parent.linux().has_child(child.id())
}

fn comm_from_path(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Proof that `execve` has run out of ways to refuse its caller.
///
/// One of these is built by [`execve_preflight`] -- the LAST check of
/// `sys_execve` that can come back as an ordinary errno -- and demanded by
/// [`de_thread`], the FIRST step of the same syscall that cannot be undone.
/// Since the checks run in sequence, holding one is proof that all of them
/// passed, and `de_thread` moved back above any of them would not compile:
/// there would be nothing to build this from yet.
///
/// It is a type and not a comment because the order was wrong for as long as
/// this function existed and read as correct either way. The two halves are
/// hundreds of lines apart, both are spelled as plain statements, and the
/// cost of getting it backwards is not visible anywhere near the mistake --
/// it is a program that answers `ENOENT` with its thread group already gone.
///
/// It also carries what the checks found, [`ExecChain`]: the interpreters,
/// each looked up and opened for execution as the caller, which are then the
/// only ones the load may run.
#[must_use]
struct ExecPreflight(ExecChain);

/// Refuse, while the caller is still whole, every `execve` of `image` the
/// loader would fail on for a reason in the files themselves: see
/// [`LinuxElfLoader::preflight`].
///
/// `image` is the file being executed, `root_inode` the process's root for
/// resolving an interpreter path, `creds` the caller's, which an interpreter
/// is opened for execution with. Takes no process and no thread on purpose:
/// what it can reach is the whole of what makes it safe to run before
/// [`de_thread`], so the signature is the guarantee and not the comment.
fn execve_preflight(
    image: &Arc<dyn rcore_fs::vfs::INode>,
    syscall_entry: VirtAddr,
    proc: &Arc<Process>,
) -> LxResult<ExecPreflight> {
    LinuxElfLoader {
        syscall_entry,
        stack_pages: USER_STACK_PAGES,
        root_inode: proc.linux().root_inode().clone(),
        // `open_exec` walks as the caller, whose credentials these still are.
        interp_lookup: Some(interp_lookup_of(proc, Walker::Caller)),
        // Preflight reads headers and builds no stack, so there is no aux
        // vector to be right about here -- and there could not be one yet:
        // the set-user-ID transition that decides it has not happened.
        identity: Default::default(),
    }
    .preflight(image, &proc.linux().credentials())
    .map(ExecPreflight)
}

/// The file whose set-user-ID and set-group-ID bits an exec honours, as its
/// metadata, and whether its mount lets them count (`mnt_may_suid`).
///
/// `begin_new_exec` -> `bprm_creds_from_file(bprm)` reads `bprm->file`,
/// which for a script is the interpreter by then (`load_script` swapped it
/// in): Linux ignores the bits of a `#!` script and honours those of the
/// program it ends at, on that program's mount. Here the script's were
/// honoured -- `chmod u+s` on a root-owned script any user could run made
/// every run of it root, whatever its interpreter.
///
/// `image` and `image_may_suid` are those of the file the caller named, the
/// answer when it is no script.
fn exec_credentials_from(
    image: &rcore_fs::vfs::Metadata,
    image_may_suid: bool,
    checked: &ExecChain,
) -> LxResult<(rcore_fs::vfs::Metadata, bool)> {
    match checked.program() {
        Some((program, at)) => Ok((program.metadata()?, !linux_object::fs::path_is_nosuid(at))),
        None => Ok((image.clone(), image_may_suid)),
    }
}

/// The signal the parent is to get when this child exits, out of a legacy
/// `clone` flags word.
///
/// `CSIGNAL` is the low byte of that word (`clone(2)`), and `clone3` carries
/// the same number in its own field with the same meaning -- including `0`,
/// which means send nothing at all. The flags live in the same word as the
/// signal, so this is the only place that separates them.
fn exit_signal_of_clone(flags: usize) -> u8 {
    (flags & 0xff) as u8
}

/// Whose child a new process is: whom its death is told to, and with which
/// signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChildOf {
    /// The caller's, told with this signal (`CSIGNAL`, 0 for none).
    Caller(u8),
    /// The caller's parent's, told with the signal the caller's own death
    /// sends it (`CLONE_PARENT`, see
    /// [`linux_object::process::give_to_callers_parent`]).
    CallersParent,
}

impl ChildOf {
    /// The clone flags `ptrace` tells a fork from a clone by: the exit
    /// signal (`CSIGNAL`).
    fn trace_flags(&self) -> u64 {
        match *self {
            ChildOf::Caller(sig) => sig as u64,
            ChildOf::CallersParent => linux_object::signal::Signal::SIGCHLD as u64,
        }
    }
}

/// The words a fork-like clone writes into the caller's memory: the pidfd's
/// number (`CLONE_PIDFD`) and the child's tid (`CLONE_PARENT_SETTID`).
/// Linux writes both once the child exists and before it runs, in
/// `copy_process` and `kernel_clone`, so a vfork child, which runs in that
/// memory, finds both there.
///
/// It also carries the mount namespace a `CLONE_NEWNS` child goes into,
/// copied before the fork so that the child is in it before it runs.
#[derive(Default)]
struct ParentWords {
    pidfd: Option<UserOutPtr<i32>>,
    parent_tid: Option<UserOutPtr<i32>>,
    mnt_ns: Option<linux_object::fs::NsCopy>,
    /// The user namespace a `CLONE_NEWUSER` child goes into.
    user_ns: Option<Arc<linux_object::process::UserNamespace>>,
    /// The PID namespace a `CLONE_NEWPID` child is the init of.
    pid_ns: Option<Arc<linux_object::process::PidNamespace>>,
    /// The UTS and IPC namespaces of a `CLONE_NEWUTS`/`CLONE_NEWIPC` child.
    nsproxy: Option<linux_object::process::NsProxy>,
}

impl ParentWords {
    /// A pidfd that cannot be handed over makes no child: `copy_process`
    /// reserves its descriptor (`EMFILE`) and writes its number (`EFAULT`)
    /// before the child is anybody's to see. Here both come with the child,
    /// so they are asked about first.
    fn check(&self, proc: &LinuxProcess) -> LxResult<()> {
        if let Some(slot) = &self.pidfd {
            if !proc.can_add_file() {
                return Err(LxError::EMFILE);
            }
            slot.check_writable()?;
        }
        Ok(())
    }
}

/// [`ChildOf`] for a fork-like `clone` of flags word `flags`.
///
/// `copy_process` gives a `CLONE_PARENT` child
/// `current->group_leader->exit_signal`: the signal in the flags word is
/// not used at all.
fn child_of_clone(f: CloneFlags, flags: usize) -> ChildOf {
    if f.contains(CloneFlags::PARENT) {
        ChildOf::CallersParent
    } else {
        ChildOf::Caller(exit_signal_of_clone(flags))
    }
}

/// The `pid` argument of `setpgid`/`getpgid`/`getsid`: `0` means the caller.
///
/// `pid_t` is SIGNED, and `find_task_by_vpid` can only ever fail on a negative
/// one. Read as a `usize` -- which is how these three used to take it -- a
/// negative pid arrived sign-extended, so `getpgid(-1)` asked about pid
/// `0xffff_ffff_ffff_ffff` and `setpgid(-1, 0)` would have made that its own
/// group leader.
fn resolve_pid_arg(caller_pid: KoID, pid: i32) -> LxResult<KoID> {
    match pid {
        0 => Ok(caller_pid),
        p if p > 0 => Ok(p as KoID),
        _ => Err(LxError::ESRCH),
    }
}

/// The two arguments of `setpgid(2)`, resolved: which process, and into which
/// group. `pgid == 0` means "a group of the target's own", and a NEGATIVE
/// pgid is `EINVAL` -- checked first, before the pid is even looked up, as
/// `kernel/sys.c:do_setpgid` does. It is the one thing separating
/// `setpgid(0, -1)` from silently filing the caller under group
/// `0xffff_ffff_ffff_ffff`, where no signal sent to any real group can reach
/// it.
fn setpgid_args(caller_pid: KoID, pid: i32, pgid: i32) -> LxResult<(KoID, KoID)> {
    if pgid < 0 {
        return Err(LxError::EINVAL);
    }
    let target = resolve_pid_arg(caller_pid, pid)?;
    let new_pgid = if pgid == 0 { target } else { pgid as KoID };
    Ok((target, new_pgid))
}

/// `wait4`/`waitid` option bits, spelled as `include/uapi/linux/wait.h` does.
mod wait_opts;

/// What a `wait*` options word asks for.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(crate) struct WaitOptions {
    /// `WNOHANG`.
    pub nohang: bool,
    /// Whether the child's status is consumed (`WNOWAIT` clear).
    pub reap: bool,
    /// Which state changes are reported.
    pub interest: (bool, bool, bool),
    /// Which children are seen at all: `__WCLONE` and `__WALL`.
    pub children: WaitChildren,
}

/// `__WCLONE` and `__WALL`, which `eligible_child` reads before it looks at
/// a child's state: `__WALL` sees every child, and otherwise `__WCLONE` says
/// which of the two kinds (see [`WaitChildren`]). They used to be on the mask
/// and then ignored, so every wait saw every child.
fn wait_children(options: u32) -> WaitChildren {
    if options & wait_opts::WALL != 0 {
        WaitChildren::All
    } else if options & wait_opts::WCLONE != 0 {
        WaitChildren::Clone
    } else {
        WaitChildren::Sigchld
    }
}

/// The options `wait4(2)` was given, or `EINVAL`.
///
/// `kernel_wait4` checks the word against its own mask before it looks at a
/// single child, and that mask is shorter than `waitid`'s by two bits. This
/// used to be `WaitFlags::from_bits_truncate`, which drops what it does not
/// know: `wait4(pid, &st, WNOWAIT, NULL)` reaped the zombie it was asked to
/// leave alone (an extension of this kernel's own, since Linux answers
/// `EINVAL`), and `WEXITED`, which belongs to `waitid`, passed as well.
///
/// The interest is `(exited, stopped, continued)`, and `exited` is always
/// set: `kernel_wait4` ORs `WEXITED` into its own flags whatever the caller
/// asked for.
pub(crate) fn wait4_options(options: u32) -> Result<WaitOptions, LxError> {
    if options & !wait_opts::WAIT4 != 0 {
        return Err(LxError::EINVAL);
    }
    Ok(WaitOptions {
        nohang: options & wait_opts::WNOHANG != 0,
        reap: true,
        interest: (
            true,
            options & wait_opts::WUNTRACED != 0,
            options & wait_opts::WCONTINUED != 0,
        ),
        children: wait_children(options),
    })
}

/// The options `waitid(2)` was given, or `EINVAL`.
///
/// Two checks, in `do_waitid`'s order: a bit outside the mask, then a word
/// that names none of `WEXITED`, `WSTOPPED` and `WCONTINUED` -- a wait for
/// nothing at all, which Linux refuses rather than block on forever.
pub(crate) fn waitid_options(options: u32) -> Result<WaitOptions, LxError> {
    if options & !wait_opts::WAITID != 0 || options & wait_opts::WAITID_REQUIRED == 0 {
        return Err(LxError::EINVAL);
    }
    Ok(WaitOptions {
        nohang: options & wait_opts::WNOHANG != 0,
        reap: options & wait_opts::WNOWAIT == 0,
        interest: (
            options & wait_opts::WEXITED != 0,
            options & wait_opts::WUNTRACED != 0,
            options & wait_opts::WCONTINUED != 0,
        ),
        children: wait_children(options),
    })
}

/// Whether a thread that just changed its affinity has to leave the CPU it
/// is running on before `sched_setaffinity` returns.
///
/// Linux promises that much: "If the thread is not currently running on one
/// of the CPUs in `mask`, then that thread is migrated to one of those
/// CPUs." We can only say it of the *calling* thread, because that is the
/// one whose CPU we know and the only one we can take off it from here; a
/// third party's migration stays with the scheduler's own machinery.
///
/// A `cpu` the mask cannot even name (>= `MAX_CORE_NUM`) is by definition
/// not in the mask, so it counts as a CPU to leave. That is also the safe
/// direction: the worst a needless yield costs is one trip through the
/// queue, while staying on a forbidden CPU is the bug.
fn must_leave_this_cpu(is_self: bool, eff: u64, cpu: usize) -> bool {
    if !is_self {
        return false;
    }
    if cpu >= kernel_hal::config::MAX_CORE_NUM {
        return true;
    }
    eff & (1u64 << cpu) == 0
}

/// Syscalls for process.
///
/// # Menu
///
/// - [`fork`](Self::sys_fork)
/// - [`vfork`](Self::sys_vfork)
/// - [`clone`](Self::sys_clone)
/// - [`wait4`](Self::sys_wait4)
/// - [`execve`](Self::sys_execve)
/// - [`gettid`](Self::sys_gettid)
/// - [`getpid`](Self::sys_getpid)
/// - [`getppid`](Self::sys_getppid)
/// - [`exit`](Self::sys_exit)
/// - [`exit_group`](Self::sys_exit_group)
/// - [`nanosleep`](Self::sys_nanosleep)
/// - [`set_tid_address`](Self::sys_set_tid_address)
impl Syscall<'_> {
    /// `fork` creates a new process by duplicating the calling process
    /// (see [linux man fork(2)](https://www.man7.org/linux/man-pages/man2/fork.2.html)).
    /// The new process is referred to as the child process.
    /// The calling process is referred to as the parent process.
    ///
    /// The child process and the parent process run in separate memory spaces.
    /// At the time of `fork` both memory spaces have the same content.
    /// Memory writes, file mappings ([`Self::sys_mmap`]) and unmappings ([`Self::sys_munmap`])
    /// performed by one of the processes do not affect the other.
    ///
    /// The child process is an exact duplicate of the parent process except for the following points:
    ///
    /// - The child has its own unique process ID, and this PID does not match the ID of any existing process.
    /// - The child's parent process ID is the same as the parent's process ID.
    /// - Process resource utilizations ([`Self::sys_getrusage`]) and CPU time counters ([`Self::sys_times`]) are reset to zero in the child.
    /// - The child does not inherit semaphore adjustments from its parent ([`Self::sys_semop`]).
    /// - The child does not inherit process-associated record locks from its parent ([`Self::sys_fcntl`]).
    ///   (On the other hand, it does inherit [`Self::sys_fcntl`] open file description locks and [`Self::sys_flock`] locks from its parent.)
    ///
    /// Note the following further points:
    ///
    /// - The child process is created with a single thread—the one that called fork().
    ///   The entire virtual address space of the parent is replicated in the child,
    ///   including the states of mutexes and condition variables.
    /// - After a `fork` in a multithreaded program,
    ///   the child can safely call only async-signal-safe functions
    ///   until such time as it calls [`Self::sys_execve`].
    /// - The child inherits copies of the parent's set of open file descriptors.
    ///   Each file descriptor in the child refers to the same open file description (see [`Self::sys_open`])
    ///   as the corresponding file descriptor in the parent.
    ///   This means that the two file descriptors share open file status flags and file offset.
    fn fork_impl(
        &self,
        newsp: usize,
        newtls: usize,
        ctid: ChildTidRequest,
        child_of: ChildOf,
        mut words: ParentWords,
    ) -> LxResult<(Arc<Process>, KoID)> {
        info!("fork: newsp={:#x} newtls={:#x}", newsp, newtls);
        let mut reserved = self.linux_process().reserve_task(NewTask::Process)?;
        words.check(self.linux_process())?;
        let new_proc = self.new_child_process(false, &mut words, &mut reserved)?;
        let path = new_proc.linux().execute_path();
        if !path.is_empty() {
            new_proc.set_name(comm_from_path(&path));
        }
        let tid = self.start_forked_thread(
            &new_proc,
            newsp,
            newtls,
            ctid,
            child_of,
            words,
            &mut reserved,
            child_of.trace_flags(),
        )?;
        info!("fork: {} -> {}", self.zircon_process().id(), new_proc.id());
        Ok((new_proc, tid))
    }

    /// `shares_memory`: `CLONE_VM` came with the `CLONE_VFORK`, as it does
    /// from `vfork(2)` and every libc's `posix_spawn`. The child then runs in
    /// this process's address space until its `execve` gives it one of its
    /// own, and what it writes there before that is what the parent reads:
    /// glibc's `posix_spawn` learns of a failed `exec` that way. Without
    /// `CLONE_VM` it gets a copy, as from `fork`, and the parent still waits.
    async fn vfork_impl(
        &self,
        newsp: usize,
        newtls: usize,
        ctid: ChildTidRequest,
        child_of: ChildOf,
        shares_memory: bool,
        mut words: ParentWords,
    ) -> LxResult<(Arc<Process>, KoID)> {
        info!("vfork: newsp={:#x} newtls={:#x}", newsp, newtls);
        let mut reserved = self.linux_process().reserve_task(NewTask::Process)?;
        words.check(self.linux_process())?;
        // After the checks that allocate nothing; the thread's charge is next.
        self.wait_for_heap_room(linux_object::thread::THREAD_KMEM_COST)
            .await;
        let new_proc = self.new_child_process(shares_memory, &mut words, &mut reserved)?;
        let tid = self.start_forked_thread(
            &new_proc,
            newsp,
            newtls,
            ctid,
            child_of,
            words,
            &mut reserved,
            child_of.trace_flags() | CloneFlags::VFORK.bits() as u64,
        )?;
        drop(reserved);
        // The tracer hears of the child before this thread waits for it.
        let traced = linux_object::process::ptrace::any_traced();
        if traced {
            linux_object::process::ptrace::clone_event_stop(&self.thread.inner()).await;
        }

        let new_proc_obj: Arc<dyn KernelObject> = new_proc.clone();
        info!(
            "vfork: {} -> {}. Waiting for execve SIGNALED",
            self.zircon_process().id(),
            new_proc.id()
        );
        // Until the child execs or ends -- or until this thread is killed.
        // Linux's `wait_for_vfork_done()` is `TASK_KILLABLE`: a signal with a
        // handler waits for the child, but an `exit_group` in another thread,
        // a SIGKILL or a SIGTERM nobody catches ends the wait, and a parent
        // whose child never got as far as `exec` -- a `posix_spawn` whose
        // file action opens a FIFO nobody writes to -- can still be killed.
        // The child goes on by itself, in an address space it keeps mapped
        // for as long as it runs there, and the pid comes back as in Linux;
        // the run loop carries the death out.
        let _ = killable_on(
            &self.thread.inner(),
            new_proc_obj.wait_signal(Signal::USER_SIGNAL_0 | Signal::PROCESS_TERMINATED),
        )
        .await;
        if traced {
            let vpid = self.linux_process().pid_vnr(new_proc.id());
            linux_object::process::ptrace::vfork_done_stop(&self.thread.inner(), vpid as KoID).await;
        }
        Ok((new_proc, tid))
    }

    /// `sys_fork` creates a child process.
    pub fn sys_fork(&self, newsp: usize, newtls: usize) -> SysResult {
        self.fork_impl(
            newsp,
            newtls,
            ChildTidRequest::none(),
            ChildOf::Caller(linux_object::signal::Signal::SIGCHLD as u8),
            ParentWords::default(),
        )
        .map(|(proc, _)| self.linux_process().pid_vnr(proc.id()))
    }

    /// `sys_vfork` creates a child process and blocks the parent until the child terminates or execs.
    pub async fn sys_vfork(&self, newsp: usize, newtls: usize) -> SysResult {
        self.vfork_impl(
            newsp,
            newtls,
            ChildTidRequest::none(),
            ChildOf::Caller(linux_object::signal::Signal::SIGCHLD as u8),
            true,
            ParentWords::default(),
        )
        .await
        .map(|(proc, _)| self.linux_process().pid_vnr(proc.id()))
    }

    /// `sys_clone` create a new thread in the current process.
    /// The new thread's stack pointer will be set to `newsp`,
    /// and thread pointer will be set to `newtls`.
    /// The child TID will be stored at both `parent_tid` and `child_tid`.
    ///
    /// > **NOTE!** This system call is not exactly the same as `clone` in Linux.
    ///
    /// > **NOTE!** This is partially implemented for `musl` only.
    pub async fn sys_clone(
        &self,
        flags: usize,
        newsp: usize,
        parent_tid: UserOutPtr<i32>,
        newtls: usize,
        child_tid: UserOutPtr<i32>,
    ) -> SysResult {
        let flags = legacy_clone_word(flags);
        // Legacy clone reports the pidfd through the parent_tid slot, so the
        // two cannot both be asked for (`kernel_clone`: one word for both).
        let clone_flags = clone_flags_from_word(flags)?;
        if clone_flags.contains(CloneFlags::PIDFD | CloneFlags::PARENT_SETTID) {
            return Err(LxError::EINVAL);
        }
        let pidfd_slot = UserOutPtr::from(parent_tid.as_addr());
        self.clone_with(flags, newsp, parent_tid, pidfd_slot, newtls, child_tid)
            .await
    }

    /// [`Self::sys_clone`] with the pidfd's word apart from `parent_tid`, as
    /// `clone3` gives it.
    async fn clone_with(
        &self,
        flags: usize,
        newsp: usize,
        parent_tid: UserOutPtr<i32>,
        pidfd_slot: UserOutPtr<i32>,
        newtls: usize,
        child_tid: UserOutPtr<i32>,
    ) -> SysResult {
        let clone_flags = clone_flags_from_word(flags)?;
        info!(
            "clone: flags={:#x}, newsp={:#x}, parent_tid={:?}, child_tid={:?}, newtls={:#x}",
            flags, newsp, parent_tid, child_tid, newtls
        );
        // This kernel has no namespaces. `from_bits_truncate` silently DROPPED
        // the CLONE_NEW* bits, so a caller asking for a new mount/user/pid
        // namespace got a plain fork and was told it succeeded -- a lie with
        // consequences, since the whole point of those flags is isolation the
        // child does not actually have.
        //
        // Linux built without namespace support answers EINVAL, and that is
        // both the honest answer and the useful one: bubblewrap turns it into
        //   bwrap: Creating new namespace failed, likely because the kernel
        //          does not support user namespaces.
        // which is the string glycin matches to decide the sandbox is
        // unavailable and run its image loaders directly. It also matches the
        // ENOSYS this kernel returns from `unshare` -- the two entry points to
        // the same feature must not disagree.
        //
        // The mount namespace is here now (`CLONE_NEWNS`, see `mnt_ns`); the
        // rest still are not.
        let refused_ns = clone_namespaces_refused(clone_flags);
        if !refused_ns.is_empty() {
            warn!(
                "clone: rejecting unsupported namespace flags {:#x}",
                refused_ns.bits()
            );
            return Err(LxError::EINVAL);
        }
        // `copy_process`: a namespace of its own and a filesystem context
        // shared with the caller cannot both be.
        if clone_flags.intersects(CloneFlags::NEWNS | CloneFlags::NEWUSER)
            && clone_flags.intersects(CloneFlags::FS | CloneFlags::THREAD)
        {
            return Err(LxError::EINVAL);
        }
        // `copy_process`: a thread is in its process's PID namespace, so it
        // can neither ask for another nor be made once `unshare` sent the
        // children elsewhere.
        // The UTS and IPC namespaces are the process's here, not a thread's;
        // and `copy_process` will not share an undo list across two IPC
        // namespaces.
        if (clone_flags.contains(CloneFlags::THREAD) && clone_flags.intersects(NSPROXY_FLAGS))
            || clone_flags.contains(CloneFlags::NEWIPC | CloneFlags::SYSVSEM)
        {
            return Err(LxError::EINVAL);
        }
        if clone_flags.contains(CloneFlags::THREAD)
            && (clone_flags.contains(CloneFlags::NEWPID)
                || !Arc::ptr_eq(
                    &self.linux_process().pid_ns_for_children(),
                    self.linux_process().pid_ns(),
                ))
        {
            return Err(LxError::EINVAL);
        }
        // A PID namespace's init is as `SIGNAL_UNKILLABLE` as the machine's.
        let me = self.zircon_process().id();
        let ns_init = self.linux_process().pid_ns().init() == Some(me);
        if clone_parent_refused(clone_flags, me)
            || (ns_init && clone_flags.contains(CloneFlags::PARENT))
        {
            return Err(LxError::EINVAL);
        }
        if clone_shares_without_thread(clone_flags) {
            warn!(
                "clone: rejecting unimplemented share flags {:#x}",
                (clone_flags & (UNSUPPORTED_CLONE_SHARE | CloneFlags::VM)).bits()
            );
            return Err(LxError::EINVAL);
        }
        // Linux: CLONE_THREAD requires CLONE_SIGHAND, which requires CLONE_VM.
        if clone_flags.contains(CloneFlags::THREAD)
            && !(clone_flags.contains(CloneFlags::SIGHAND) && clone_flags.contains(CloneFlags::VM))
        {
            return Err(LxError::EINVAL);
        }
        // `copy_thread`: the new thread's FS base is held to `arch_prctl`'s
        // rule. Unchecked, a pointer outside user space was only refused by
        // the CPU, at the child's first `wrmsr` -- in ring 0.
        #[cfg(target_arch = "x86_64")]
        clone_tls_checked(clone_flags, newtls)?;
        // Every check above allocates nothing; the thread's charge is next.
        self.wait_for_heap_room(linux_object::thread::THREAD_KMEM_COST)
            .await;
        // Fork-like clones: if the THREAD bit is not set, the caller wants a
        // new process. This covers SIGCHLD (0x11), VFORK|VM|SIGCHLD (0x4111)
        // and other combinations used by musl/glibc fork/posix_spawn/system().
        if !clone_flags.contains(CloneFlags::THREAD) {
            // The TLS argument is meaningful ONLY with CLONE_SETTLS -- exactly
            // as the thread path below already treats it. Without the gate the
            // child's thread pointer was set from whatever happened to be in
            // the tls register, and callers legitimately leave it undefined:
            // bubblewrap's `raw_clone` is
            //     syscall (__NR_clone, flags, child_stack)
            // and musl's variadic `syscall()` always reads SIX varargs, so the
            // unpassed parent_tid/child_tid/tls come from the register save
            // area. bwrap's child got a thread pointer of 0xffffff9c -- a
            // leftover AT_FDCWD (-100) -- and died on its very first TLS access:
            //     unhandled page fault @ 0xffffff9c(READ|USER) proc=bwrap
            //     pc=0x477225   ->   mov %fs:0x0,%rbx
            // inside musl's __syscall_cp_c, i.e. before any of bwrap's own code
            // could run. parent_tid and child_tid were already gated on their
            // flags for the same reason; tls was the one that was not.
            let tls = if clone_flags.contains(CloneFlags::SETTLS) {
                newtls
            } else {
                0
            };
            // The TID bookkeeping flags are not a thread-only affair: glibc's
            // fork() is
            //     clone(CLONE_CHILD_SETTID | CLONE_CHILD_CLEARTID | SIGCHLD,
            //           0, NULL, &THREAD_SELF->tid, 0)
            // and nothing in the child ever calls gettid() to fix `tid` up --
            // the kernel is expected to have stored it (arch_fork, _Fork.c).
            // Ignored here, the child kept its parent's tid in its TCB, and
            // everything that reads pthread_self()->tid named the wrong
            // task: pthread_setname_np opened another process's
            // /proc/self/task/<tid>/comm, pthread_setaffinity_np and
            // pthread_setschedparam reached for a thread that is not in this
            // process (ESRCH), pthread_getcpuclockid clocked the parent.
            // (musl fixes its own `tid` up with gettid() after the clone,
            // which is why nothing in the base image noticed.)
            let ctid = ChildTidRequest::from_clone(clone_flags, child_tid);
            // CSIGNAL (low 8 bits of the legacy flags word): the signal the
            // parent gets when this child exits, 0 meaning send nothing
            // (clone3). It is handed to the fork so that it is in place
            // BEFORE the child can run: it used to be stored on the way back,
            // after the child was already started, and a child that exited in
            // that window died under the default (`SIGCHLD`) instead of what
            // the caller asked for. A `clone(... | SIGUSR1)` whose child
            // raced it got a `SIGCHLD` its handler was not waiting for and
            // left a zombie nobody reaped; a `clone3` with `exit_signal = 0`
            // got a signal it had explicitly asked not to get -- which also
            // decides, in `child_death_policy`, whether the zombie is left at
            // all. `CLONE_PARENT` names no signal of its own: see `ChildOf`.
            let child_of = child_of_clone(clone_flags, flags);
            // Written once the child exists and before it runs. A pidfd word
            // that cannot be written makes no child; a `parent_tid` that
            // cannot be written costs nothing, as `kernel_clone` does not
            // look at what its `put_user` answers.
            // `copy_creds`: a user namespace of its own first, which any
            // process may make; the child holds every capability in it.
            let proc = self.linux_process();
            let user_ns = if clone_flags.contains(CloneFlags::NEWUSER) {
                Some(proc.new_user_ns()?)
            } else {
                None
            };
            // `copy_namespaces`: a mount namespace of its own needs
            // `CAP_SYS_ADMIN` over the user namespace the child will be in,
            // and is the parent's copied, belonging to that one.
            let mnt_ns = if clone_flags.contains(CloneFlags::NEWNS) {
                let in_ns = user_ns.clone().unwrap_or_else(|| proc.user_ns());
                if user_ns.is_none()
                    && !proc
                        .credentials()
                        .ns_capable(&in_ns, linux_object::process::CAP_SYS_ADMIN)
                {
                    return Err(LxError::EPERM);
                }
                Some(proc.copy_mnt_ns(in_ns)?)
            } else {
                None
            };
            // A PID namespace of its own, under the one its children go to,
            // with the same right (`copy_pid_ns`).
            let pid_ns = if clone_flags.contains(CloneFlags::NEWPID) {
                let in_ns = user_ns.clone().unwrap_or_else(|| proc.user_ns());
                if user_ns.is_none()
                    && !proc
                        .credentials()
                        .ns_capable(&in_ns, linux_object::process::CAP_SYS_ADMIN)
                {
                    return Err(LxError::EPERM);
                }
                Some(linux_object::process::PidNamespace::new_child(
                    &proc.pid_ns_for_children(),
                    in_ns,
                )?)
            } else {
                None
            };
            // `copy_utsname` and `copy_ipcs`, with the same right.
            let nsproxy = if clone_flags.intersects(NSPROXY_FLAGS) {
                let in_ns = user_ns.clone().unwrap_or_else(|| proc.user_ns());
                if user_ns.is_none()
                    && !proc
                        .credentials()
                        .ns_capable(&in_ns, linux_object::process::CAP_SYS_ADMIN)
                {
                    return Err(LxError::EPERM);
                }
                Some(proc.nsproxy().copied(
                    (
                        clone_flags.contains(CloneFlags::NEWUTS),
                        clone_flags.contains(CloneFlags::NEWIPC),
                        clone_flags.contains(CloneFlags::NEWCGROUP),
                    ),
                    &in_ns,
                ))
            } else {
                None
            };
            let words = ParentWords {
                pidfd: clone_flags
                    .contains(CloneFlags::PIDFD)
                    .then_some(pidfd_slot),
                parent_tid: clone_flags
                    .contains(CloneFlags::PARENT_SETTID)
                    .then_some(parent_tid),
                mnt_ns,
                user_ns,
                pid_ns,
                nsproxy,
            };
            let (process, _) = if clone_flags.contains(CloneFlags::VFORK) {
                info!("sys_clone: dispatching to sys_vfork for flags {:#x}", flags);
                let shares_memory = clone_flags.contains(CloneFlags::VM);
                self.vfork_impl(newsp, tls, ctid, child_of, shares_memory, words)
                    .await?
            } else {
                info!("sys_clone: dispatching to sys_fork for flags {:#x}", flags);
                self.fork_impl(newsp, tls, ctid, child_of, words)?
            };
            return Ok(self.linux_process().pid_vnr(process.id()));
        }
        // Thread creation. Accept any CLONE_THREAD combination instead of the
        // two exact musl flag values: glibc's pthread_create passes 0x3d0f00
        // (no CLONE_DETACHED), and falling back to fork() for it silently
        // created a separate process whose "threads" could never synchronize
        // through futexes with the parent.
        // `true`: a thread shares the address space, so it starts with NO
        // alternate signal stack of its own -- two threads pointing their
        // signal frames at the same pages would overwrite each other. The
        // signal mask does come across (pthread_create(3)).
        // A thread is a task like any other to `RLIMIT_NPROC`.
        let mut reserved = self.linux_process().reserve_task(NewTask::Thread)?;
        let inherited = self.thread.lock_linux().new_thread();
        let new_thread =
            Thread::create_linux_reserved(self.zircon_process(), inherited, &mut reserved)?;
        drop(reserved);
        new_thread.inherit_sched(self.thread);
        // Again, now that it is in the process's list: a sibling may have
        // put every thread in a sandbox between the copy above and here.
        self.linux_process().give_seccomp(self.thread, &new_thread);
        let tid = new_thread.id();
        // `copy_creds`: the new thread starts with this thread's own
        // credentials, which may not be the process's (`thread_creds`).
        self.linux_process()
            .thread_inherits_creds(self.thread.id(), tid);
        // Everything from here to `start` can fail, and every one of those
        // failures is on a pointer or a context userspace chose. A thread that
        // was created and never started is a thread nobody ever takes out of
        // the process's list: `Thread::kill` on it finds no coroutine and no
        // waker, so it just goes Dying, `remove_thread` never runs, the list
        // never empties, and `Process::exit` -- which only calls `terminate()`
        // when `threads.is_empty()` -- never releases the address space. The
        // process publishes its exit status, so `wait4` works and `ps` shows
        // nothing, and its whole VMAR stays alive for as long as the machine
        // does. `clone3(CLONE_THREAD | CLONE_VM | CLONE_SIGHAND | CLONE_PIDFD)`
        // with the pidfd's word on an unmapped page is that leak in one
        // unprivileged line, and it loops.
        //
        // `terminate_abandoned` is the hook for exactly this: "this thread
        // will never run, take it out of the list". The fork path above asks
        // about the pidfd's word before it forks, so it has no child to take
        // back; a thread is cheap to make first and take back.
        match self.clone_start(
            &new_thread,
            tid,
            clone_flags,
            newsp,
            newtls,
            parent_tid,
            pidfd_slot,
            child_tid,
        ) {
            Ok(tid) => Ok(tid),
            Err(e) => {
                new_thread.terminate_abandoned();
                Err(e)
            }
        }
    }

    /// The tail of [`Self::sys_clone`]'s thread path: build the new thread's
    /// context, honour the TID bookkeeping flags, and start it.
    ///
    /// Split out so that every `?` in it is a failure the caller can undo --
    /// Give the child the thread pointer its ABI means by `newtls`.
    ///
    /// For a native process that word **is** the thread pointer, and this is
    /// the `set_field` it always was. For a **32-bit** one it is a pointer to
    /// a `struct user_desc`, because i386 keeps its thread pointer in a
    /// segment base and not in an MSR: the sixteen bytes have to be read and
    /// turned into a descriptor in the child's own slots. Writing the word
    /// itself there would give the thread a `%gs` base of whatever address
    /// the descriptor happened to live at.
    ///
    /// Linux draws the same line in the same place: `copy_thread` calls the
    /// architecture's `set_new_tls`, which for a 32-bit task is
    /// `do_set_thread_area`. See [`crate::compat32::tls`].
    fn set_child_thread_pointer(
        &self,
        new_ctx: &mut kernel_hal::context::UserContext,
        newtls: usize,
    ) -> LxResult<()> {
        #[cfg(target_arch = "x86_64")]
        if self.linux_process().abi().is_32bit() {
            return crate::compat32::tls::install_child_compat_tls(new_ctx, newtls);
        }
        new_ctx.set_field(UserContextField::ThreadPointer, newtls);
        Ok(())
    }

    /// The context a new thread starts with: this thread's, with the stack,
    /// the thread pointer and the return value its ABI asks for.
    ///
    /// Its own function so that a test can ask what a thread WOULD start
    /// with without starting one. A started thread runs the caller's context
    /// on the host's executor, which in a test is the test harness itself:
    /// the only honest unit claim about a thread is the context it is handed,
    /// and the end-to-end claim belongs to the probe (`tools/i386-hello`,
    /// step 91, where a 32-bit thread really runs on a stack of its own).
    ///
    /// Everything a thread inherits is in `context_cloned`, and for a 32-bit
    /// process that includes the one bit that decides how it comes back:
    /// `compat32`, which is what `iret` reads to enter compatibility mode.
    /// A thread of a 32-bit process whose context lost it would return to
    /// ring 3 in 64-bit mode and decode its own first instruction as
    /// something else.
    pub(crate) fn thread_start_context(
        &self,
        clone_flags: CloneFlags,
        newsp: usize,
        newtls: usize,
    ) -> LxResult<kernel_hal::context::UserContext> {
        let mut new_ctx = self.thread.context_cloned()?;
        new_ctx.set_field(UserContextField::StackPointer, newsp);
        if clone_flags.contains(CloneFlags::SETTLS) {
            self.set_child_thread_pointer(&mut new_ctx, newtls)?;
        }
        new_ctx.set_field(UserContextField::ReturnValue, 0);
        // A FreeBSD child returns 0 in %rax, 1 in %rdx and a clear carry flag
        // (cpu_fork, sys/amd64/amd64/vm_machdep.c). libc's fork() stub branches
        // on carry, so a stale CF inherited from the parent's context would make
        // the child believe fork() failed. Linux needs only %rax = 0.
        #[cfg(target_arch = "x86_64")]
        if self.linux_process().abi() == linux_object::process::Abi::Freebsd {
            let g = new_ctx.general_mut();
            g.rdx = 1;
            g.rflags &= !1;
        }
        Ok(new_ctx)
    }

    /// see there for what a created-but-never-started thread costs.
    #[allow(clippy::too_many_arguments)]
    fn clone_start(
        &self,
        new_thread: &Arc<Thread>,
        tid: KoID,
        clone_flags: CloneFlags,
        newsp: usize,
        newtls: usize,
        mut parent_tid: UserOutPtr<i32>,
        pidfd_slot: UserOutPtr<i32>,
        mut child_tid: UserOutPtr<i32>,
    ) -> LxResult<usize> {
        let new_ctx = self.thread_start_context(clone_flags, newsp, newtls)?;
        new_thread.with_context(|ctx| *ctx = new_ctx)?;

        info!("clone: {} -> {}", self.thread.id(), tid);
        // `CLONE_PIDFD` with `CLONE_THREAD` (Linux 6.9): a `PIDFD_THREAD`
        // pidfd of the new thread, where a fork's would go. First, as in
        // `copy_process`: a word it cannot be handed over in undoes the
        // clone, and then nothing else has been written.
        let pidfd = if clone_flags.contains(CloneFlags::PIDFD) {
            let pidfd = PidFd::of_thread(
                self.zircon_process().clone(),
                new_thread.clone(),
                PIDFD_OPEN_FLAGS,
            );
            Some(self.hand_out_pidfd(pidfd, pidfd_slot)?)
        } else {
            None
        };
        // Honor the TID bookkeeping flags BEFORE the thread starts running:
        // the child and the parent's pthread library may read these
        // immediately. In particular, ctid must only be written here when
        // CLONE_CHILD_SETTID is set — musl points ctid at its global
        // __thread_list_lock (for the CLONE_CHILD_CLEARTID exit wake), and
        // unconditionally storing the TID there corrupts that lock. A word
        // that cannot be written costs the clone nothing, as on Linux:
        // `kernel_clone` and `schedule_tail` drop what `put_user` answers.
        // The tid as the process sees it: a thread is in its namespace.
        let vtid = self.linux_process().pid_vnr(tid);
        if clone_flags.contains(CloneFlags::PARENT_SETTID) {
            let _ = parent_tid.write_if_not_null(vtid as i32);
        }
        if clone_flags.contains(CloneFlags::CHILD_SETTID) {
            let _ = child_tid.write_if_not_null(vtid as i32);
        }
        if clone_flags.contains(CloneFlags::CHILD_CLEARTID) {
            new_thread.set_tid_address(child_tid);
        }
        // A tracer that follows clones has the new thread from its first
        // instruction.
        if linux_object::process::ptrace::any_traced() {
            linux_object::process::ptrace::on_clone(
                &self.thread.inner(),
                new_thread,
                clone_flags.bits() as u64,
            );
        }
        new_thread.start(self.thread_fn).inspect_err(|_| {
            if let Some(fd) = pidfd {
                let _ = self.linux_process().close_file(fd);
            }
        })?;
        Ok(vtid)
    }

    /// Install a `CLONE_PIDFD` pidfd and write its number to `slot`; taken
    /// back if the caller never gets the number.
    fn hand_out_pidfd(&self, pidfd: Arc<PidFd>, mut slot: UserOutPtr<i32>) -> LxResult<FileDesc> {
        let fd = self.linux_process().add_file(pidfd)?;
        hand_out_one(
            fd,
            |fd| {
                slot.write(fd.into())?;
                Ok(())
            },
            |fd| {
                let _ = self.linux_process().close_file(fd);
            },
        )?;
        Ok(fd)
    }

    /// `clone3` — the extensible successor of `clone`. glibc ≥ 2.34 tries it
    /// FIRST for `fork()`, `pthread_create()` and `posix_spawn()` and only
    /// falls back to legacy `clone` on ENOSYS, so answering it natively keeps
    /// glibc userspace on its primary path (and the log free of
    /// `unknown syscall: CLONE3`).
    ///
    /// Reads `struct clone_args` from `uargs` (`size` bytes, ≥ 64):
    /// flags / pidfd / child_tid / parent_tid / exit_signal / stack /
    /// stack_size / tls, all u64. Differences from legacy `clone` handled
    /// here:
    ///  * flags and the exit signal are separate fields (legacy packs the
    ///    signal into the low byte of flags);
    ///  * `stack` is the LOW address of the child stack and the kernel
    ///    computes the initial SP as `stack + stack_size` (legacy passes the
    ///    top directly);
    ///  * the pidfd (CLONE_PIDFD) has its own output pointer instead of
    ///    sharing `parent_tid`, so the two can both be asked for.
    ///
    /// Everything else is delegated to [`sys_clone`](Self::sys_clone).
    pub async fn sys_clone3(&self, uargs: UserInPtr<u64>, size: usize) -> SysResult {
        let size = clone3_size(size)?;
        // Anything the caller put past version 0 is a field this kernel has
        // never heard of. Dropping it silently handed back a child that was
        // not the one asked for; `copy_struct_from_user` answers E2BIG.
        if size > CLONE_ARGS_SIZE_VER0 {
            let tail = UserInPtr::<u8>::from(uargs.as_addr() + CLONE_ARGS_SIZE_VER0)
                .read_array(size - CLONE_ARGS_SIZE_VER0)?;
            if !extensible_tail_is_empty(&tail) {
                return Err(LxError::E2BIG);
            }
        }
        let words = uargs.read_array(CLONE_ARGS_SIZE_VER0 / 8)?;
        let words = <[u64; 8]>::try_from(words).unwrap();
        let args = clone3_to_clone(words)?;
        info!(
            "clone3: flags={:#x} exit_signal={} stack={:#x} stack_size={:#x}",
            words[0], words[4], words[5], words[6]
        );
        self.clone_with(
            args.flags,
            args.newsp,
            args.parent_tid.into(),
            args.pidfd.into(),
            args.tls,
            args.child_tid.into(),
        )
        .await
    }

    /// `sys_wait4` suspends execution of the calling thread
    /// until a child specified by `pid` argument has changed state
    /// (see [linux man wait4(2)](https://www.man7.org/linux/man-pages/man2/wait4.2.html)).
    /// By default, `sys_wait4` waits only for terminated children,
    /// but this behavior is modifiable via the options argument, as described below.
    ///
    /// The value of `pid` can be:
    ///
    /// - **-1**: meaning wait for any child process.
    /// - **0**: meaning wait for any child process whose process group ID is equal to
    ///   that of the calling process at the time of the call to `sys_wait4`.
    /// - **>0**: meaning wait for the child whose process ID is equal to the value of `pid`.
    ///
    /// The value of options is an OR of zero or more of the following constants:
    ///
    /// - **NOHANG**    = 0x000_0001;
    ///
    ///   TODO
    ///
    /// - **STOPPED**   = 0x000_0002;
    ///
    ///   TODO
    ///
    /// - **EXITED**    = 0x000_0004;
    ///
    ///   TODO
    ///
    /// - **CONTINUED** = 0x000_0008;
    ///
    ///   TODO
    ///
    /// - **NOWAIT**    = 0x100_0000;
    ///
    ///   TODO
    ///
    /// On success, returns the process ID of the child whose state has changed;
    /// if `NOHANG` flag was specified and one or more child(ren) specified by pid exist,
    /// but have not yet changed state, then 0 is returned.
    /// On failure, -1 is returned.
    pub async fn sys_wait4(
        &self,
        pid: i32,
        wstatus: UserOutPtr<i32>,
        options: u32,
        rusage: UserOutPtr<RUsage>,
    ) -> SysResult {
        // Validated before anything else, as `kernel_wait4` does: a bit
        // outside its mask is EINVAL whatever `pid` names.
        let opts = wait4_options(options)?;
        self.wait4_with(pid, wstatus, opts, rusage).await
    }

    /// `wait4(2)` with its options already read: the body of
    /// [`Self::sys_wait4`], and the FreeBSD personality's `wait4`, which
    /// takes `WNOWAIT` where Linux's refuses it (`kern_wait6` accepts the
    /// bit on every wait call) and so arrives here with `reap` clear.
    pub(crate) async fn wait4_with(
        &self,
        pid: i32,
        wstatus: UserOutPtr<i32>,
        opts: WaitOptions,
        rusage: UserOutPtr<RUsage>,
    ) -> SysResult {
        let target = wait4_target(pid)?;
        let WaitOptions {
            nohang,
            reap,
            interest: (exited, stopped, continued),
            children,
        } = opts;
        let interest = WaitInterest {
            exited,
            stopped,
            continued,
            children,
        };
        // Hot path (shells, fork+exec, sysbench worker reaping): keep at debug
        // so a default `LOG=warn` boot doesn't pay a synchronous serial write
        // on every wait.
        debug!(
            "wait4: target={:?}, wstatus={:?}, nohang={} reap={} interest={:?}",
            target, wstatus, nohang, reap, interest,
        );
        let result = match target {
            WaitTarget::AnyChild => {
                wait_child_any_interest(self.zircon_process(), nohang, reap, interest, None).await
            }
            WaitTarget::AnyChildInGroup => {
                let pgid = linux_object::process::get_process_pgid(self.zircon_process().id())
                    .unwrap_or(self.zircon_process().id());
                wait_child_any_interest(self.zircon_process(), nohang, reap, interest, Some(pgid))
                    .await
            }
            WaitTarget::Pgid(pgid) => {
                let pgid = self.vpid(pgid);
                wait_child_any_interest(self.zircon_process(), nohang, reap, interest, Some(pgid))
                    .await
            }
            WaitTarget::Pid(pid) => {
                // A pid it cannot see names none of its children: `ECHILD`.
                let pid = self.vpid(pid);
                wait_child_interest(self.zircon_process(), pid, nohang, reap, interest)
                    .await
                    .map(|(code, cpu)| (pid, code, cpu))
            }
        };
        let found = match result {
            // The pid as the caller sees it, read after the reap: see
            // `PidNamespace`'s retired numbers.
            Ok((pid, code, cpu)) => Some((self.linux_process().pid_vnr(pid) as KoID, code, cpu)),
            // WNOHANG: no child ready yet, which is 0 (waitpid(2)).
            Err(LxError::EAGAIN) if nohang => None,
            Err(e) => return Err(e),
        };
        wait4_finish(wstatus, rusage, found, self.narrow_abi())
    }

    /// Wait for a child state change (`waitid(2)`). Supports `P_PID`, `P_PIDFD`, and `P_ALL`.
    ///
    /// The fifth argument is `struct rusage *`, the child's CPU time, as in
    /// `wait4(2)`; the dispatcher used to stop at the fourth.
    pub async fn sys_waitid(
        &self,
        idtype: i32,
        id: usize,
        mut infop: UserOutPtr<SigInfo>,
        options: u32,
        mut rusage: UserOutPtr<RUsage>,
    ) -> SysResult {
        let WaitOptions {
            nohang,
            reap,
            interest: (exited, stopped, continued),
            children,
        } = waitid_options(options)?;
        let interest = WaitInterest {
            exited,
            stopped,
            continued,
            children,
        };
        let caller = self.zircon_process();

        let res = match idtype {
            P_PID => {
                // `kernel_waitid`: an `id_t` read as a `pid_t`, positive.
                let id = crate::intarg::waitid_id(id, false)?;
                let koid = self.vpid(id as KoID);
                match wait_child_reporting(caller, koid, nohang, reap, interest).await {
                    Ok((code, cpu, uid)) => Ok(Some((koid, code, cpu, uid))),
                    Err(LxError::EAGAIN) if nohang => Ok(None),
                    Err(e) => Err(e),
                }
            }
            P_PIDFD => {
                // `if (upid < 0) return -EINVAL;`, before the descriptor is
                // looked up: -1, and `PIDFD_SELF_THREAD` (-10000), which no
                // `waitid` takes, were `EBADF`.
                let fd = crate::intarg::waitid_id(id, true)?;
                let pidfd = PidFd::from_file_like(self.linux_process().get_file_like(fd.into())?)?;
                let target = pidfd.target();
                // A thread that is not a leader is nobody's child.
                if pidfd.thread().is_some() || !is_child_process(caller, target) {
                    return Err(LxError::ECHILD);
                }
                // `kernel_waitid`: `O_NONBLOCK` on the pidfd forces `WNOHANG`
                // for the wait; an empty result becomes `EAGAIN` only when the
                // caller did not already ask for `WNOHANG`. An early return of
                // `EAGAIN` whenever the child was still running skipped
                // `WSTOPPED`/`WCONTINUED` that were already waitable.
                let wait_nohang = nohang || FileLike::flags(pidfd.as_ref()).non_block();
                match wait_child_reporting(caller, target.id(), wait_nohang, reap, interest).await {
                    Ok((code, cpu, uid)) => Ok(Some((target.id(), code, cpu, uid))),
                    Err(LxError::EAGAIN) => {
                        pidfd_waitid_empty(nohang)?;
                        Ok(None)
                    }
                    Err(e) => Err(e),
                }
            }
            P_ALL => match wait_child_any_reporting(caller, nohang, reap, interest, None).await {
                Ok(found) => Ok(Some(found)),
                Err(LxError::EAGAIN) if nohang => Ok(None),
                Err(e) => Err(e),
            },
            P_PGID => {
                // Zero is the caller's own group; a negative id is EINVAL.
                let id = crate::intarg::waitid_id(id, true)?;
                let pgid = if id == 0 {
                    linux_object::process::get_process_pgid(caller.id()).unwrap_or(caller.id())
                } else {
                    self.vpid(id as KoID)
                };
                match wait_child_any_reporting(caller, nohang, reap, interest, Some(pgid)).await {
                    Ok(found) => Ok(Some(found)),
                    Err(LxError::EAGAIN) if nohang => Ok(None),
                    Err(e) => Err(e),
                }
            }
            _ => return Err(LxError::EINVAL),
        };

        // The WHOLE status word goes into the report: `si_code` and
        // `si_status` are taken out of it together
        // (`child_si_code_and_status`), because which number `si_status`
        // carries depends on which of the three things happened. Shifting it
        // down eight bits here threw that away and left every child reported
        // as `CLD_EXITED`.
        let abi32 = self.narrow_abi();
        // `SYSCALL_DEFINE5(waitid)` fills `infop` after `kernel_waitid`
        // whatever it answered: a failed wait (`ECHILD`, a signal) leaves
        // the caller a zeroed `siginfo_t` too, not the previous call's.
        let res = match res {
            Ok(res) => res,
            Err(e) => {
                let empty = waitid_report(None);
                crate::narrow::siginfo::siginfo_put_if_not_null(abi32, &mut infop, empty.info)?;
                return Err(e);
            }
        };
        // `si_uid` is the uid the wait read off the child it found, not one
        // looked up by pid now: a child just reaped is nobody's any more.
        let lp = self.linux_process();
        let report = waitid_report(
            res.map(|(pid, status, cpu, uid)| (lp.pid_vnr(pid) as i32, uid, status, cpu)),
        );
        // `infop` is written whether or not a child was found: a `WNOHANG`
        // that found nothing leaves `si_pid` zero, and used to leave the
        // caller's struct untouched, with the previous call's child in it.
        //
        // Both out-pointers go out at the CALLER's width, and they are two
        // different kinds of difference. The `siginfo_t` is 128 bytes either
        // way with its union four bytes earlier on i386
        // ([`crate::narrow::siginfo`]); the `struct rusage` really is half the
        // size, 72 bytes against 144 ([`crate::narrow`]), and writing it
        // typed put **72 bytes past the end** of a 32-bit caller's buffer.
        // `wait4` already went through the narrow put, which is what makes
        // the omission here visible: the same structure, out of two calls
        // that answer the same question, by two different routes.
        crate::narrow::siginfo::siginfo_put_if_not_null(abi32, &mut infop, report.info)?;
        if let Some(rusage_of_child) = report.rusage {
            crate::narrow::narrow_put_if_not_null(abi32, &mut rusage, rusage_of_child)?;
        }
        Ok(0)
    }

    /// `sys_execve` executes the program referred to by `path`
    /// (see [linux man execve(2)](https://www.man7.org/linux/man-pages/man2/execve.2.html)).
    /// This causes the program that is currently being run
    /// by the calling process to be replaced with a new program,
    /// with newly initialized stack, heap, and (initialized and uninitialized) data segments.
    ///
    /// `path` argument must be a binary executable file.
    ///
    /// `argv` is an array of argument strings passed to the new program.
    /// By convention, the first of these strings (i.e., `argv[0]`)
    /// should contain the filename associated with the file being executed.
    ///
    /// `envp` is an array of strings, conventionally of the form `key=value`,
    /// which are passed as environment to the new program.
    ///
    /// `argv` and `envp` may be NULL: no environment, and one empty argument
    /// (see [`exec_args`]).
    ///
    /// > **NOTE!** For multi-thread programs,
    /// > A call to any exec function from a process with more than one thread
    /// > shall result in all threads being terminated and the new executable image
    /// > being loaded and executed.
    pub async fn sys_execve(
        &mut self,
        path: UserInPtr<u8>,
        argv: UserInPtr<UserInPtr<u8>>,
        envp: UserInPtr<UserInPtr<u8>>,
    ) -> SysResult {
        self.exec_at(FileDesc::CWD, path, argv, envp, 0).await
    }

    /// `execve`, and `execveat` with its `dirfd` and `flags`.
    async fn exec_at(
        &mut self,
        dirfd: FileDesc,
        path: UserInPtr<u8>,
        argv: UserInPtr<UserInPtr<u8>>,
        envp: UserInPtr<UserInPtr<u8>>,
        flags: usize,
    ) -> SysResult {
        // Stage by stage, for `/proc/perf/kernel` (`exec_stats`).
        use linux_object::loader::exec_stats::{self, Lap, Stage};
        let started = exec_stats::now();
        let mut lap = Lap::start();
        let path_str = path.as_c_path().inspect_err(|&e| {
            error!("execve: path.as_c_path() failed: {:?}", e);
        })?;
        let path_str: &str = &path_str;
        // Normal program launch — keep at debug so shells / fork+exec loops
        // don't pay a synchronous serial write per exec at the default LOG=warn.
        debug!("EXECVE: path={:?}", path_str);
        // Read program file
        let proc = self.linux_process();
        // ROOT-CAUSE FIX for the "intermittent" kernel corruption (see
        // docs/README-crash-repro.md). busybox in standalone-shell mode
        // re-executes its applets via execve("/proc/self/exe"). Storing that
        // LITERAL string as the new image's `execute_path` makes the magic
        // link self-referential: the next lookup of "/proc/self/exe" in that
        // process (an open, a readlink, or — fatally — the execve of the NEXT
        // applet, e.g. busybox `timeout` spawning `sleep`) resolves
        // execute_path == "/proc/self/exe" and recurses in `lookup_inode_at`
        // without bound. The coroutine stack is a guard-page-less heap
        // allocation (currently 2 MiB usable + soft canary), so the runaway
        // recursion silently writes thousands of
        // stack frames DOWNWARD over neighbouring heap allocations — spraying
        // return addresses (0xffffff00...), ASCII "/proc/self/exe" bytes and
        // small values over live pointers. That is the wild-write signature
        // behind the `timeout -s TERM 1 sleep 5` triple fault, the mangled
        // #GP RIPs, the 0x87 MNode vtable and the `cat /proc/self/exe` hang.
        // Fix: canonicalize the magic link NOW — the current execute_path is
        // by construction the real on-disk binary path — so the literal
        // "/proc/self/exe" is never stored.
        // `AT_SYMLINK_NOFOLLOW` asks for the link itself, which is `ELOOP`.
        let path_str = if path_str == "/proc/self/exe"
            && flags & crate::file::AtFlags::SYMLINK_NOFOLLOW.bits() == 0
        {
            let real = proc.execute_path();
            if real.is_empty() {
                return Err(LxError::ENOENT);
            }
            alloc::borrow::Cow::Owned(real)
        } else {
            alloc::borrow::Cow::Borrowed(path_str)
        };
        let path_str: &str = &path_str;
        let target = exec_target(proc, dirfd, path_str, flags)?;
        let inode = &target.inode;
        let absolute = &target.absolute;
        let metadata = inode.metadata()?;
        proc.check_access(&metadata, 0o1, true)?;
        // `do_open_execat`: `if (!S_ISREG(...)) return -EACCES`. Root passes
        // the execute check on any directory, so `execve("/tmp")` from root
        // used to go on to the loader, which killed the caller over it.
        if metadata.type_ != rcore_fs::vfs::FileType::File {
            return Err(LxError::EACCES);
        }
        // Both mount questions are asked of where the walk that found the
        // file ended (`ExecTarget::mount_at`), because both are decided by
        // which mount the file is on -- not of a second walk of its name,
        // which a link swapped in between would send somewhere else.
        // `do_open_execat`: `if (path_noexec(&file->f_path)) return -EACCES;`.
        // Before the `bprm` is built and long before the address space is
        // touched, so a refusal comes back to the caller as an ordinary errno.
        // `/proc` and `/sys` are mounted `noexec` here, and said so in
        // `/proc/mounts` the whole time executing from them worked fine.
        //
        // Asked of the name as written, a name under `/proc` -- the
        // `/proc/self/exe` busybox re-executes for every applet, `fexecve`'s
        // `/proc/self/fd/N` -- would be judged by `/proc`'s mount, and the
        // file it leads to is somewhere else.
        if linux_object::fs::path_is_noexec(&target.mount_at) {
            return Err(LxError::EACCES);
        }
        // `mnt_may_suid(bprm->file->f_path.mnt)`: a set-user-ID bit on a file
        // that lives on a `nosuid` mount grants nothing.
        let may_suid = !linux_object::fs::path_is_nosuid(&target.mount_at);

        // Only now the two arrays: since Linux 6.8 `do_execveat_common`
        // opens the executable (`alloc_bprm` -> `do_open_execat`: the
        // lookup, the exec permission, `S_ISREG`, `noexec`) before it counts
        // or copies a single argument, so a missing file is `ENOENT` and an
        // unexecutable one `EACCES` whatever `argv` holds.
        // Both arrays are read at the CALLING process's pointer width: a
        // 32-bit program's `argv` is four bytes an entry, and reading it at
        // eight does not fail, it invents the arguments. See
        // `Syscall::read_cstring_array`.
        // Counted while copied, not after: see `exec_args::arg_budget`.
        let mut budget = exec_args::arg_budget(self.linux_process(), path_str)?;
        let mut read = |array: UserInPtr<UserInPtr<u8>>, what: &str| {
            self.read_cstring_array(array, &mut budget)
                .inspect_err(|&e| error!("execve: reading {} failed: {:?}", what, e))
        };
        let args = exec_args::argv_or_empty(if argv.is_null() {
            Vec::new()
        } else {
            read(argv, "argv")?
        });
        let envs: Vec<String> = if envp.is_null() {
            Vec::new()
        } else {
            read(envp, "envp")?
        };
        // Bound argv+envp so a huge argument list -- a glob like `rm dir/*`
        // expanding to thousands of paths -- fails with E2BIG instead of
        // overrunning the initial stack image the loader builds. Without this
        // the stack builder's `assert!` tripped and PANICKED THE KERNEL from an
        // ordinary userspace command.
        exec_args::check_exec_args(self.linux_process(), path_str, &args, &envs)
            .inspect_err(|_| warn!("execve: argv+envp too large for {:?} -> E2BIG", path_str))?;
        info!(
            "execve: path: {:?}, args: {:?}, envs: {:?}",
            path_str, args, envs
        );
        // Record every program launch in the dmesg ring (path + argv) so a
        // captured trace shows the exact exec chain — crucially whether the X
        // server (`Xorg`/`X`/`Xorg.wrap`) is ever invoked and with what
        // arguments. `info!`/`debug!` are filtered out at the default WARN
        // level and never reach the ring, so use the unconditional klog path.
        kernel_hal::klog_info!(
            "EXECVE[{}] {:?} argv={}",
            self.zircon_process().id(),
            path_str,
            exec_args::argv_for_log(&args)
        );
        if args[0].is_empty() {
            warn!("execve: argv[0] is empty for path {:?}", path_str);
        }
        // Everything below `vmar.clear()` is past the point of no return: the
        // caller's address space is gone by then, so a failure after it cannot
        // be reported BACK to the caller -- the code that would receive the
        // error is no longer mapped. Check the image, its `#!` chain and its
        // `PT_INTERP` here, while the caller is still whole, so a file that
        // is not a program comes back as ENOEXEC, a missing interpreter as
        // ENOENT, and the shell does what it does with those (runs the file
        // as a script, prints "not found") instead of the process dying on
        // the instruction after the syscall. Linux draws the same line: the
        // `bprm` is fully built before `begin_new_exec` commits.
        lap.lap(Stage::Resolve);
        let past_every_check = execve_preflight(inode, self.syscall_entry, self.zircon_process())?;
        lap.lap(Stage::Preflight);
        // The whole image only now, once the preflight has read its headers
        // and found a program: a file that is not one -- a block device, a
        // multi-gigabyte data file with the execute bit -- is refused before
        // a byte more of it is copied into memory.
        // From the page cache, read as the program touches it, when it can.
        let image = linux_object::loader::ExecImage::of(inode, &target.name)?;
        lap.lap(Stage::Image);
        let vmo = image.vmo.clone();
        // Whose set-user-ID bits count: the program a `#!` chain ends at,
        // never the script. Asked here, while a failure is still an errno.
        let (credentials_from, may_suid) =
            exec_credentials_from(&metadata, may_suid, &past_every_check.0)?;

        // hunter: the exec gate and the integrity appraisal, on the image that
        // is about to be mapped (the same VMO, so a writer racing the check
        // cannot swap the bytes between the two) and while a refusal can still
        // come back to the caller as EACCES. After the preflight, so a file
        // that is not a program is still ENOEXEC -- the shell runs it as a
        // script on that -- and not a hunter refusal.
        //
        // This gate went missing in "cache executable file images across
        // execve", which replaced the block that called it; every runtime exec
        // has passed unchecked since, blacklist included.
        {
            let mut header = [0u8; 64];
            let _ = vmo.read(0, &mut header);
            if !hunter::check_exec_target(&target.name, absolute, &header)
                || !image.appraise(&[target.name.as_str(), absolute.as_str()])
            {
                return Err(LxError::EACCES);
            }
            // Only now, with every gate's yes in hand, is the program learned
            // as trusted. Learning used to be a side effect of the first gate,
            // so a program the appraisal then refused was already trusted.
            hunter::learn_exec(&target.name);
        }
        lap.lap(Stage::Hunter);

        // POSIX/Linux: execve in a multithreaded process kills every other
        // thread in the group before the address space is replaced. Leaving
        // them alive ran the old RIP/stack against the new image. Wait until
        // they are gone: otherwise the loader remaps while a sibling still
        // walks the old page tables.
        //
        // HERE, and not at the top of this function, which is where it used to
        // be -- above the path lookup, the execute-permission check, the
        // `noexec` verdict and the shebang walk. Every one of those four is an
        // ordinary errno this function hands straight back to the caller, and
        // all four used to be answered by a process that had already lost every
        // thread but this one. `execve("/does/not/exist")` from anything
        // threaded -- a JVM, a `tokio` server, a supervisor exec'ing a binary
        // its config names wrongly -- came back ENOENT to a program that was no
        // longer the program that asked. Linux calls `de_thread()` from
        // `begin_new_exec()`, after the `bprm` is built, for this reason; see
        // [`ExecPreflight`], which is what makes the order hold.
        de_thread(
            &self.thread.inner(),
            self.zircon_process(),
            &past_every_check,
        )
        .await?;
        lap.lap(Stage::DeThread);
        // `exec_update_lock`: whoever checked its right to reach into this
        // process before now checked it against the image going away, and
        // the new one may be set-user-ID. From here no such check opens it,
        // and no page copied on the strength of one is still in flight
        // (`process_vm_readv`/`writev`, `pidfd_getfd`; see `ExecGate`).
        proc.exec_gate().begin_exec().await;
        // `exec_mm_release()` -> `futex_exec_release()`: a robust lock this
        // thread holds in memory another process shares outlives the image
        // that took it, and nobody in the new one knows to unlock it. Before
        // `vmar.clear()` below, while the list's addresses still mean
        // something; `reset_for_exec` then finds it already forgotten.
        self.thread.release_robust_locks();

        // `do_close_on_exec` closes through `filp_close`, which drops the
        // process's POSIX record locks on each file it closes, as `close(2)`
        // does (`locks_remove_posix`).
        // Over the files the sweep removes, not a clone of the whole table.
        let pid = self.zircon_process().id();
        proc.remove_cloexec_files_with(|f| {
            linux_object::fs::record_lock::release_on_close(&**f, pid)
        });
        // POSIX: caught signals are reset to their default disposition across
        // exec (SIG_IGN stays). Otherwise the child keeps inherited handler
        // addresses and a delivered signal jumps into stale handler code.
        proc.reset_signal_actions_for_exec();

        // 注意！即将销毁旧应用程序的用户空间，现在将必要的信息拷贝到内核！
        // Notice! About to destroy the user space of the old application, now copy the necessary information into kernel!
        let path_str = target.name.clone();
        // A `vfork` child runs in its parent's address space, and so does the
        // parent while that child has not exec'd: the new image goes into one
        // of this process's own, which leaves the other its program.
        let vmar = self.zircon_process().try_own_address_space()?;
        let (load, privileged) = {
            // mmap_lock across the whole swap: tearing down the old image and
            // loading the new one is one layout mutation — a sibling thread's
            // concurrent fork must never clone the half-empty in-between state
            // (see LinuxProcess::aspace_lock).
            let _aspace = proc.aspace_lock().lock();
            vmar.clear()?;
            // `bprm->secureexec`: whether the image about to run is more
            // privileged than whoever asked for it. It has to be decided
            // HERE, before the stack is built, because the C library reads
            // the answer out of the aux vector on that stack (`AT_SECURE`)
            // and refuses the caller's LD_PRELOAD when it is set. Linux draws
            // the same order: `begin_new_exec()` commits the credentials, and
            // `create_elf_tables()` writes the aux vector afterwards.
            let privileged = proc.apply_exec_metadata(&credentials_from, may_suid);
            let load_from = exec_stats::now();
            let loaded = LinuxElfLoader {
                syscall_entry: self.syscall_entry,
                stack_pages: USER_STACK_PAGES,
                root_inode: proc.root_inode().clone(),
                // The files the preflight found and checked as the caller,
                // and nothing else: not a second lookup, which would find
                // whatever is at that name NOW, asking nobody (see
                // `ExecChain`). An image whose bytes name another
                // interpreter than the preflight saw is refused -- after the
                // point of no return, so the process dies, as on any load
                // failure; never with a file the caller was not checked for.
                interp_lookup: Some(past_every_check.0.lookup()),
                identity: proc.aux_identity(privileged),
            }
            .load_image(&vmar, &image, args.clone(), envs.clone(), path_str)
            .inspect_err(|&e| {
                error!("execve: LinuxElfLoader::load failed: {:?}", e);
            });
            exec_stats::note(Stage::Load, exec_stats::since(load_from));
            (loaded, privileged)
        };
        // Past the point of no return (see the preflight above): `vmar.clear()`
        // has already destroyed the caller's image, so returning this error
        // would resume a process with nothing mapped -- it faults immediately
        // on the return address, which is the "unhandled page fault ...
        // [unmapped] -> SIGSEGV" that followed every failed exec. Linux kills
        // the task with SIGSEGV here rather than returning; do the same, so
        // the parent sees a dead child instead of a live one wandering through
        // an empty address space.
        let (entry, sp, initial_brk, loaded_path, abi, arg_area, layout, auxv, sigreturn) =
            match load {
                Ok(loaded) => loaded,
                Err(e) => {
                    error!(
                        "execve: {:?} failed AFTER the address space was replaced; \
                     killing pid {} (it has no image left to return to)",
                        e,
                        self.zircon_process().id()
                    );
                    self.zircon_process().exit(exit_code_after_failed_exec());
                    return Err(e);
                }
            };
        // The new image may speak a different ABI than the caller (e.g. a Linux
        // shell exec'ing a FreeBSD binary); adopt the freshly-detected one.
        proc.set_abi(abi);
        let (execute_path, comm) = target.identity(proc, loaded_path.clone());
        // `maps` names the image's rows by the same path as `exe`, and the
        // dynamic linker's by its own.
        linux_object::loader::rename_images(&vmar, |name| {
            if name == loaded_path {
                execute_path.clone()
            } else {
                real_path(proc, name)
            }
        });
        proc.set_execute_path(&execute_path);
        proc.set_cmdline(args);
        proc.set_environ(envs);
        proc.set_arg_area(arg_area);
        proc.set_image_layout(Some(layout));
        proc.set_auxv(auxv);
        // The old image's trampoline went with the old address space.
        proc.set_sigreturn_trampoline(sigreturn);
        proc.set_brk(initial_brk);
        // CRUCIAL: reset the heap's *mapped* upper bound too. `execve` replaced
        // the whole address space (`vmar.clear()` above), so the previous image's
        // heap-chunk reservation is gone. Leaving `mapped_brk` stale (e.g.
        // 0x8d1000 from the old image) makes the next `sys_brk` believe the chunk
        // is still "within the reserved mapping" and skip the real `map_at` — so
        // musl writes into an unmapped heap and SIGSEGVs. This is the
        // deterministic `sh` crash in musl mallocng's __malloc_alloc_meta seen
        // when `sh -c gendepends.sh` re-execs into the script.
        proc.set_mapped_brk(initial_brk);
        // The rest of what `execve` forgets, process side -- the attachments
        // to the address space that `vmar.clear()` above destroyed, and the
        // parent-death signal a parent chose for a program that no longer
        // exists. The other two halves ran before the swap
        // (`remove_cloexec_files`, `reset_signal_actions_for_exec`).
        proc.reset_for_exec(privileged);
        // `would_dump`: an image the caller may run and not read -- an
        // execute-only program, or an interpreter of one -- is not to be
        // dumped, or attached to, by the user who could not read it.
        if past_every_check.0.unreadable() {
            proc.set_dumpable(linux_object::process::SUID_DUMP_DISABLE);
        }
        // timer_create(2): POSIX timers are disarmed and deleted by an
        // execve. They fire at a pid, and this pid is a different program
        // now, so one left armed delivers its signal to an image that never
        // asked for it, and so does a signal one left waiting. (`setitimer`
        // timers survive, and are left alone.)
        crate::time::delete_posix_timers_at_exec(self.zircon_process().id());
        self.zircon_process().set_name(&comm);
        self.zircon_process()
            .set_cache_prog(kernel_hal::cache_stat::program_slot(&comm));
        // And thread side: the alternate signal stack, the robust futex list,
        // the `set_tid_address` word and the in-handler state all name the
        // image that `vmar.clear()` just destroyed; and the comm is the new
        // name (`__set_task_comm(me, kbasename(bprm->filename))`), which a
        // script or a link does not share with the file that runs, so the
        // readers' fall-back to the executable's basename would not do.
        // try_lock_linux: PID 1 / init can re-exec (e.g. `exec`ing its real
        // payload) and may carry no LinuxThread ext; there is nothing to
        // forget in that case, so skip quietly instead of unwrap-panicking.
        if let Some(mut lt) = self.thread.try_lock_linux() {
            lt.reset_for_exec();
            lt.comm = comm_from_user_bytes(comm.as_bytes());
        }
        self.thread.forget_backup_contexts();
        // hunter: a new image is now in place — re-apply any default syscall
        // whitelist and reset the anomaly window so a benign-then-malicious
        // exec cannot launder accumulated detection state.
        hunter::task_exec(self.zircon_process().id(), &execute_path);

        self.zircon_process().signal_set(Signal::USER_SIGNAL_0);
        // FreeBSD/amd64 enters with a pointer to argc in %rdi and an 8-mod-16
        // stack (exec_setregs); Linux points %rsp at argc with cleared argument
        // registers.
        #[cfg(target_arch = "x86_64")]
        let (start_sp, arg0) = if abi == linux_object::process::Abi::Freebsd {
            (((sp - 8) & !0xf) + 8, sp)
        } else {
            (sp, 0)
        };
        #[cfg(not(target_arch = "x86_64"))]
        let (start_sp, arg0) = {
            let _ = abi;
            (sp, 0)
        };
        // `de_thread()` makes the exec'ing thread the leader, so the new image
        // starts with `gettid() == getpid()` whichever thread exec'd: winit's
        // `is_main_thread()` asks exactly that, and `tgkill(pid, pid)` has to
        // reach it. Here that is a new thread with the pid as its id, and this
        // one ends; failing that, the image runs on in this thread, as before.
        if self.thread.id() != self.zircon_process().id() {
            match self.thread.successor_as_leader() {
                Ok(leader) => {
                    // A tracer follows the image to the thread it runs in,
                    // which goes by the pid (`de_thread`'s `exchange_tids`).
                    if linux_object::process::ptrace::any_traced() {
                        linux_object::process::ptrace::exec_successor(&self.thread.inner(), &leader);
                    }
                    linux_object::process::ptrace::yama::leader_replaced(
                        self.zircon_process().id(),
                        &self.thread.inner(),
                        &leader,
                    );
                    match leader.start_with(
                        |ctx| {
                            ctx.setup_uspace(entry, start_sp, &[arg0, 0, 0]);
                            #[cfg(target_arch = "x86_64")]
                            ctx.set_compat32(abi.is_32bit());
                        },
                        self.thread_fn,
                    ) {
                        Ok(()) => {
                            self.thread.exit();
                            exec_stats::note(Stage::Total, exec_stats::since(started));
                            return Ok(0);
                        }
                        Err(e) => {
                            warn!("execve: the new leader did not start: {:?}", e);
                            core::mem::swap(
                                &mut *self.thread.lock_linux(),
                                &mut *leader.lock_linux(),
                            );
                            leader.terminate_abandoned();
                        }
                    }
                }
                Err(e) => warn!("execve: no new leader: {:?}", e),
            }
        }
        self.thread.with_context(|ctx| {
            // A fresh context, so a 32-bit image `execve`d over a 64-bit one
            // -- and the other way round -- starts from the right mode rather
            // than inheriting the last one.
            *ctx = UserContext::new();
            ctx.setup_uspace(entry, start_sp, &[arg0, 0, 0]);
            #[cfg(target_arch = "x86_64")]
            ctx.set_compat32(abi.is_32bit());
        })?;
        exec_stats::note(Stage::Total, exec_stats::since(started));
        Ok(0)
    }

    //    pub fn sys_yield(&self) -> SysResult {
    //        thread::yield_now();
    //        Ok(0)
    //    }
    //

    /// `sys_gettid` returns the caller's thread ID (TID)
    /// (see [linux man gettid(2)](https://www.man7.org/linux/man-pages/man2/gettid.2.html)).
    /// In a single-threaded process, the thread ID is equal to the process ID (PID, as returned by [`Self::sys_getpid`]).
    /// In a multithreaded process, all threads have the same PID, but each one has a unique TID.
    pub fn sys_gettid(&self) -> SysResult {
        info!("gettid:");
        let tid = self.thread.id();
        Ok(self.linux_process().pid_vnr(tid))
    }

    /// `sys_getpid` returns the process ID (PID) of the calling process
    /// (see [linux man getpid(2)](https://www.man7.org/linux/man-pages/man2/getpid.2.html)).
    pub fn sys_getpid(&self) -> SysResult {
        info!("getpid:");
        let pid = self.zircon_process().id();
        Ok(self.linux_process().pid_vnr(pid))
    }

    /// `sys_getppid` returns the process ID of the parent of the calling process
    /// (see [linux man getppid(2)](https://www.man7.org/linux/man-pages/man2/getpid.2.html)).
    /// This will be either the ID of the process that created this process using fork(),
    /// or, if that process has already terminated, 0.
    pub fn sys_getppid(&self) -> SysResult {
        info!("getppid:");
        let proc = self.linux_process();
        // A parent outside its namespace (its init's) reads as 0, as on Linux.
        let ppid = proc.parent().map(|p| proc.pid_vnr(p.id())).unwrap_or(0);
        Ok(ppid)
    }

    /// `sys_exit` system call terminates only the calling thread
    /// (see [linux man _exit(2)](https://www.man7.org/linux/man-pages/man2/exit.2.html),
    /// this syscall is same as a raw `_exit` in glibc),
    /// and actions such as reparenting child processes or sending
    /// SIGCHLD to the parent process are performed only if this is the
    /// last thread in the thread group.
    pub fn sys_exit(&mut self, exit_code: i32) -> SysResult {
        info!("exit: code={}", exit_code);
        self.thread.exit_linux(exit_code_of(exit_code) as i32);
        Ok(0)
    }

    /// `sys_exit_group` is equivalent to [`Self::sys_exit`]
    /// except that it terminates not only the calling thread
    /// (see [linux man exit_group(2)](https://www.man7.org/linux/man-pages/man2/exit_group.2.html),
    /// but all threads in the calling process's thread group.
    /// As a result, the entire calling process will exit.
    pub fn sys_exit_group(&mut self, exit_code: i32) -> SysResult {
        info!("exit_group: code={}", exit_code);
        let proc = self.zircon_process();
        // hunter state is released centrally in zircon Process::terminate so it
        // covers every teardown path (signal-kill, exception, _exit), not just
        // exit_group — see zircon-object/src/task/process.rs.
        proc.exit(exit_code_of(exit_code));
        self.thread.exit_linux(exit_code_of(exit_code) as i32);
        Ok(0)
    }

    /// Allows the calling thread to sleep for
    /// an interval specified with nanosecond precision
    /// (see [linux man nanosleep(2)](https://www.man7.org/linux/man-pages/man2/nanosleep.2.html).
    ///
    /// `nanosleep` suspends the execution of the calling thread
    /// until either at least the time specified in `req` has elapsed,
    /// or the delivery of a signal that triggers the invocation of a handler
    /// in the calling thread or that terminates the process.
    ///
    /// To represent a duration, see TimeSpec.
    pub async fn sys_nanosleep(
        &self,
        req: UserInPtr<TimeSpec>,
        rem: UserOutPtr<TimeSpec>,
    ) -> SysResult {
        info!("nanosleep: deadline={:?}", req);
        // A `timespec` out of range is EINVAL, not a sleep of some other
        // length: `tv_nsec` has to be a fraction of a second and `tv_sec`
        // must not be negative.
        let duration = self.get_narrow(&req)?.try_into_duration()?;
        let deadline = kernel_hal::timer::deadline_after(duration);
        // One timer for the whole sleep, and the thread's signal-wake bit
        // beside it: no per-tick rescheduling, and a signal that arrives
        // while the task is dormant ends the sleep then, not at the
        // deadline. This used to be one uninterruptible `sleep_until` with
        // a signal check after it, and `rem` was not even an argument: a
        // daemon in `sleep(60)` saw its SIGTERM a minute late, and a
        // `nanosleep` loop that restarts on EINTR with `rem` restarted from
        // whatever was in the buffer.
        sleep_or_eintr(self.thread, deadline, rem, self.narrow_abi()).await?;
        Ok(0)
    }

    /// `restart_syscall(2)`: what is left of a relative `nanosleep` or
    /// `clock_nanosleep` a job-control stop cut short, made when the process
    /// is continued. The loader rewinds onto it in place of the sleep
    /// (`linux_syscall::restart_number`), as Linux's signal code does with
    /// `__NR_restart_syscall`, so the sleep ends when it was due to: not a
    /// whole request later, and not `EINTR`, which Linux never shows a
    /// program that ran no handler. A call with nothing to go on with is
    /// `EINTR`, as Linux's `do_no_restart_syscall` answers.
    pub async fn sys_restart_syscall(&self) -> SysResult {
        let block = self.thread.lock_linux().restart_sleep.take();
        let Some(block) = block else {
            return Err(LxError::EINTR);
        };
        sleep_or_eintr(self.thread, block.deadline, block.rem.into(), block.abi32).await?;
        Ok(0)
    }

    //    pub fn sys_set_priority(&self, priority: usize) -> SysResult {
    //        let pid = thread::current().id();
    //        thread_manager().set_priority(pid, priority as u8);
    //        Ok(0)
    //    }

    /// Bitmask of CPUs that are currently online (logical ids that reached
    /// `secondary_init`). Prefer HAL's online bitset over `(1<<cpu_count())-1`,
    /// which includes APs that never came up.
    fn online_cpu_mask() -> u64 {
        kernel_hal::cpu_online_mask()
    }

    /// Resolve the thread targeted by a `sched_*affinity` call.
    ///
    /// Per Linux semantics the `pid` argument is a TID. `pid == 0` (handled by
    /// the callers) means the calling thread. Otherwise we search every live
    /// process for a thread whose TID matches; failing that we treat `pid` as a
    /// process id and return its leader thread, so `taskset -p <pid>` works for
    /// single-threaded processes.
    ///
    /// That second look is the one that finds a process which has exited, so
    /// it asks [`find_task`](linux_object::process::find_task) and not the
    /// job: a child `wait4` has collected can still be in its job while its
    /// last thread finishes dying, and in QEMU a third of the `sched_*`,
    /// `getpriority` and `ioprio_get` calls made right after the `waitpid`
    /// found that thread, where Linux answers `ESRCH`. A zombie still has its
    /// thread while it is in the job, and is found, as on Linux; once it has
    /// left, its leader answers with what it left on file, and a pid whose
    /// leader exited before the rest of its group names that leader, not
    /// whichever thread is left ([`SchedTask::of_process`]).
    fn find_task_by_tid(&self, pid: usize) -> Option<SchedTask> {
        let id = pid as KoID;
        for proc in linux_object::process::all_live_processes() {
            if let Ok(obj) = proc.get_child(id) {
                if let Ok(thread) = obj.downcast_arc::<Thread>() {
                    return Some(SchedTask::Thread(thread));
                }
            }
        }
        SchedTask::of_process(linux_object::process::find_task(id)?, id)
    }

    /// `sched_setaffinity` sets the CPU affinity mask of the thread `pid`.
    ///
    /// The mask is masked down to the set of online CPUs; an empty effective
    /// mask is rejected with `EINVAL`. See
    /// [linux man sched_setaffinity(2)](https://www.man7.org/linux/man-pages/man2/sched_setaffinity.2.html).
    ///
    /// A caller that pins *itself* away from the CPU it is running on is taken
    /// off that CPU before the call returns, which is what the man page
    /// promises. Until now it kept running there until it next blocked: the
    /// running task is in no queue, so neither the affinity kick nor the
    /// stranded-task rescue could see it. The yield is what puts it in a queue
    /// where they can.
    pub async fn sys_sched_setaffinity(
        &self,
        pid: usize,
        cpusetsize: usize,
        mask_ptr: UserInPtr<u8>,
    ) -> SysResult {
        info!(
            "sched_setaffinity: pid={} cpusetsize={} mask_ptr={:?}",
            pid, cpusetsize, mask_ptr
        );
        // In Linux's order: the mask is copied in (`get_user_cpu_mask`:
        // `EFAULT`, and a short or empty one is zero-filled, not refused),
        // then the target is found (`ESRCH`) and asked (`EPERM`), and only
        // then is a mask with no usable CPU `EINVAL`.
        // Only the low 64 CPUs are representable (MAX_CORE_NUM == 64).
        let n = cpusetsize.min(8);
        let bytes = if n == 0 {
            Vec::new()
        } else {
            mask_ptr.read_array(n)?
        };
        let mut mask = 0u64;
        for (i, b) in bytes.iter().enumerate() {
            mask |= (*b as u64) << (i * 8);
        }
        let thread = self.sched_target(pid)?;
        // __sched_setaffinity() asks `check_same_owner()` and falls back to
        // CAP_SYS_NICE, which is the same question `setpriority` asks.
        let linux = thread.proc().try_linux().ok_or(LxError::ESRCH)?;
        if !LinuxProcess::may_set_priority_of(
            &self.linux_process().credentials(),
            &linux.credentials(),
        ) {
            return Err(LxError::EPERM);
        }
        let eff = mask & Self::online_cpu_mask();
        if eff == 0 {
            return Err(LxError::EINVAL);
        }
        let is_self = thread.id() == self.thread.id();
        thread.set_affinity(eff).map_err(|_| LxError::EINVAL)?;
        if must_leave_this_cpu(is_self, eff, kernel_hal::cpu::cpu_id() as usize) {
            // Involuntary: the thread did not ask to cede, it is being moved.
            // `yield_now` would file it in the voluntary lane, which drains
            // only once the urgent one is empty.
            kernel_hal::thread::preempt_now().await;
        }
        Ok(0)
    }

    /// `sched_getaffinity` writes the CPU affinity mask of the thread `pid`
    /// into the user buffer and returns the number of bytes written.
    ///
    /// See [linux man sched_getaffinity(2)](https://www.man7.org/linux/man-pages/man2/sched_getaffinity.2.html).
    pub fn sys_sched_getaffinity(
        &self,
        pid: usize,
        cpusetsize: usize,
        mut mask_ptr: UserOutPtr<u8>,
    ) -> SysResult {
        info!(
            "sched_getaffinity: pid={} cpusetsize={} mask_ptr={:?}",
            pid, cpusetsize, mask_ptr
        );
        let cpusetsize = crate::intarg::getaffinity_len(cpusetsize, Self::online_cpu_mask())?;
        let pid = crate::intarg::task_pid(pid)?;
        let mask = if pid == 0 || pid as u64 == self.thread.id() {
            self.thread.affinity()
        } else {
            self.find_task_by_tid(pid).ok_or(LxError::ESRCH)?.affinity()
        } & Self::online_cpu_mask();
        // The kernel cpumask is 8 bytes wide for up to 64 CPUs; copy out at most
        // that many (libc zero-fills any remaining bytes of its cpu_set_t).
        let n = cpusetsize.min(8);
        let bytes = mask.to_le_bytes();
        mask_ptr.write_array(&bytes[..n])?;
        Ok(n)
    }

    /// Resolve the thread targeted by a `sched_*` / `*priority` call.
    ///
    /// `pid == 0` (or the caller's own TID) selects the calling thread; any
    /// other value is looked up with [`find_task_by_tid`](Self::find_task_by_tid),
    /// which also accepts a process id for single-threaded programs. Missing
    /// targets yield `ESRCH`, matching Linux.
    fn sched_target(&self, pid: usize) -> Result<SchedTask, LxError> {
        // A `pid_t`: the low 32 bits of the register. The `sched_*` calls
        // that answer EINVAL for a negative one have already said so through
        // `intarg::sched_pid`; what reaches here negative is a task that
        // `find_task_by_vpid` does not find.
        let pid = crate::intarg::task_pid(pid)?;
        if pid == 0 || pid as u64 == self.thread.id() {
            Ok(SchedTask::Thread(self.thread.inner()))
        } else {
            self.find_task_by_tid(pid).ok_or(LxError::ESRCH)
        }
    }

    /// Validate a `(policy, sched_priority, nice)` triple against Linux's rules
    /// and return the normalised `(policy, rt_priority, nice)` to store.
    ///
    /// Real-time policies require `sched_priority` in `1..=99`; the fair
    /// policies require it to be `0`. A nice value outside `-20..=19` is
    /// `EINVAL`.
    ///
    /// No caller hands one in: `sched_setattr` has brought the caller's nice
    /// into range already, as Linux's `sched_copy_attr` does ("lenient like
    /// existing syscalls": nice 50 is 19 on Linux 6.18, measured), and the
    /// other two callers hand in `thread.sched_nice()`, in range by
    /// construction. The check stays as the guard of the `as i8` below.
    fn sched_validate(policy: u8, sched_priority: i32, nice: i32) -> Result<(u8, u8, i8), LxError> {
        if !(MIN_NICE as i32..=MAX_NICE as i32).contains(&nice) {
            return Err(LxError::EINVAL);
        }
        let nice = nice as i8;
        match policy {
            SCHED_FIFO | SCHED_RR => {
                if !(MIN_RT_PRIO as i32..=MAX_RT_PRIO as i32).contains(&sched_priority) {
                    return Err(LxError::EINVAL);
                }
                Ok((policy, sched_priority as u8, nice))
            }
            SCHED_NORMAL | SCHED_BATCH | SCHED_IDLE => {
                if sched_priority != 0 {
                    return Err(LxError::EINVAL);
                }
                Ok((policy, 0, nice))
            }
            _ => Err(LxError::EINVAL),
        }
    }

    /// `user_check_sched_setscheduler()` for a request whose parameters have
    /// already been through [`Self::sched_validate`], which is the order
    /// Linux uses: `EINVAL` for a request that makes no sense, and only then
    /// `EPERM` for one the caller may not make.
    fn check_sched_permission(
        &self,
        thread: &SchedTask,
        policy: u8,
        nice: i8,
        rt_priority: u8,
        reset_on_fork: bool,
    ) -> LxResult<()> {
        // A target whose process is tearing down has no credentials to judge.
        let linux = thread.proc().try_linux().ok_or(LxError::ESRCH)?;
        let now = SchedFacts {
            policy: thread.sched_policy(),
            nice: thread.sched_nice(),
            rt_priority: thread.sched_rt_priority(),
            rlimit_nice: linux.rlimit(RLIMIT_NICE, None, false)?.cur,
            rlimit_rtprio: linux.rlimit(RLIMIT_RTPRIO, None, false)?.cur,
            reset_on_fork: thread.sched_reset_on_fork(),
        };
        LinuxProcess::may_set_scheduler(
            &self.linux_process().credentials(),
            &linux.credentials(),
            &now,
            &SchedRequest {
                policy,
                nice,
                rt_priority,
                reset_on_fork,
            },
        )
    }

    /// `(min, max)` `sched_priority` for `policy`, or `EINVAL` for an unknown one.
    fn rt_priority_bounds(policy: usize) -> Result<(u8, u8), LxError> {
        if policy == SCHED_FIFO as usize || policy == SCHED_RR as usize {
            Ok((MIN_RT_PRIO, MAX_RT_PRIO))
        } else if policy == SCHED_NORMAL as usize
            || policy == SCHED_BATCH as usize
            || policy == SCHED_IDLE as usize
        {
            Ok((0, 0))
        } else {
            Err(LxError::EINVAL)
        }
    }

    /// `sched_setscheduler` sets both the scheduling policy and (real-time)
    /// priority of thread `pid`. The thread's nice value is preserved.
    ///
    /// See [linux man sched_setscheduler(2)](https://www.man7.org/linux/man-pages/man2/sched_setscheduler.2.html).
    pub fn sys_sched_setscheduler(
        &self,
        pid: usize,
        policy: usize,
        param: UserInPtr<i32>,
    ) -> SysResult {
        // `_sched_setscheduler`'s "legacy SCHED_RESET_ON_FORK hack".
        let reset_on_fork = policy & SCHED_RESET_ON_FORK != 0;
        let base = policy & !SCHED_RESET_ON_FORK;
        if base > u8::MAX as usize {
            return Err(LxError::EINVAL);
        }
        // `do_sched_setscheduler`: `!param || pid < 0` is EINVAL before the
        // parameters are read (EFAULT) and before the pid is looked up.
        let pid = crate::intarg::sched_param_pid(pid, param.is_null())?;
        let sched_priority = param.read()?;
        info!(
            "sched_setscheduler: pid={} policy={} priority={}",
            pid, base, sched_priority
        );
        let thread = self.sched_target(pid)?;
        let (p, rt, nice) =
            Self::sched_validate(base as u8, sched_priority, thread.sched_nice() as i32)?;
        self.check_sched_permission(&thread, p, nice, rt, reset_on_fork)?;
        thread.set_sched(p, nice, rt);
        thread.set_sched_reset_on_fork(reset_on_fork);
        Ok(0)
    }

    /// `sched_getscheduler` returns the scheduling policy of thread `pid`.
    ///
    /// See [linux man sched_getscheduler(2)](https://www.man7.org/linux/man-pages/man2/sched_getscheduler.2.html).
    pub fn sys_sched_getscheduler(&self, pid: usize) -> SysResult {
        let thread = self.sched_target(crate::intarg::sched_pid(pid)?)?;
        let flag = if thread.sched_reset_on_fork() {
            SCHED_RESET_ON_FORK
        } else {
            0
        };
        Ok(thread.sched_policy() as usize | flag)
    }

    /// `sched_setparam` sets the (real-time) priority of thread `pid` without
    /// changing its policy.
    ///
    /// See [linux man sched_setparam(2)](https://www.man7.org/linux/man-pages/man2/sched_setparam.2.html).
    pub fn sys_sched_setparam(&self, pid: usize, param: UserInPtr<i32>) -> SysResult {
        let pid = crate::intarg::sched_param_pid(pid, param.is_null())?;
        let sched_priority = param.read()?;
        let thread = self.sched_target(pid)?;
        let (p, rt, nice) = Self::sched_validate(
            thread.sched_policy(),
            sched_priority,
            thread.sched_nice() as i32,
        )?;
        self.check_sched_permission(&thread, p, nice, rt, thread.sched_reset_on_fork())?;
        thread.set_sched(p, nice, rt);
        Ok(0)
    }

    /// `sched_getparam` writes the (real-time) priority of thread `pid` into the
    /// user-supplied `struct sched_param`.
    ///
    /// See [linux man sched_getparam(2)](https://www.man7.org/linux/man-pages/man2/sched_getparam.2.html).
    pub fn sys_sched_getparam(&self, pid: usize, mut param: UserOutPtr<i32>) -> SysResult {
        let pid = crate::intarg::sched_param_pid(pid, param.is_null())?;
        let thread = self.sched_target(pid)?;
        param.write(thread.sched_rt_priority() as i32)?;
        Ok(0)
    }

    /// `sched_get_priority_max` returns the maximum `sched_priority` usable with
    /// `policy` (99 for FIFO/RR, 0 for the fair policies).
    pub fn sys_sched_get_priority_max(&self, policy: usize) -> SysResult {
        Ok(Self::rt_priority_bounds(policy)?.1 as usize)
    }

    /// `sched_get_priority_min` returns the minimum `sched_priority` usable with
    /// `policy` (1 for FIFO/RR, 0 for the fair policies).
    pub fn sys_sched_get_priority_min(&self, policy: usize) -> SysResult {
        Ok(Self::rt_priority_bounds(policy)?.0 as usize)
    }

    /// `sched_rr_get_interval` writes the round-robin timeslice of thread `pid`
    /// into `interval`. Non-`SCHED_RR` threads report a zero interval.
    ///
    /// See [linux man sched_rr_get_interval(2)](https://www.man7.org/linux/man-pages/man2/sched_rr_get_interval.2.html).
    pub fn sys_sched_rr_get_interval(
        &self,
        pid: usize,
        interval: UserOutPtr<TimeSpec>,
    ) -> SysResult {
        self.sched_rr_get_interval_at(pid, interval, self.narrow_abi())
    }

    /// The core both `sched_rr_get_interval` and
    /// `sched_rr_get_interval_time64` (i386's 423) reach, with the width of
    /// the `timespec` handed in rather than asked of the process. See
    /// [`crate::compat32::time64`].
    pub(crate) fn sched_rr_get_interval_at(
        &self,
        pid: usize,
        mut interval: UserOutPtr<TimeSpec>,
        abi32: bool,
    ) -> SysResult {
        let thread = self.sched_target(crate::intarg::sched_pid(pid)?)?;
        let ts = if thread.sched_policy() == SCHED_RR {
            TimeSpec {
                sec: 0,
                nsec: 100_000_000,
            }
        } else {
            TimeSpec { sec: 0, nsec: 0 }
        };
        crate::narrow::narrow_put(abi32, &mut interval, ts)?;
        Ok(0)
    }

    /// `sched_setattr` sets policy, nice and real-time priority of thread `pid`
    /// from a `struct sched_attr`. `SCHED_DEADLINE` is rejected (`EINVAL`) since
    /// this scheduler has no deadline runqueue.
    ///
    /// See [linux man sched_setattr(2)](https://www.man7.org/linux/man-pages/man2/sched_setattr.2.html).
    pub fn sys_sched_setattr(
        &self,
        pid: usize,
        attr: UserInPtr<SchedAttr>,
        flags: usize,
    ) -> SysResult {
        // `!uattr || pid < 0 || flags` is EINVAL, before the struct is read.
        let pid = crate::intarg::sched_param_pid(pid, attr.is_null())?;
        if flags != 0 {
            return Err(LxError::EINVAL);
        }
        let a = sched_copy_attr(attr.as_addr())?;
        let plan = sched_setattr_plan(a.sched_flags, a.sched_policy)?;
        info!(
            "sched_setattr: pid={} policy={:?} flags={:#x} reset_on_fork={} nice={}",
            pid,
            plan.policy,
            a.sched_flags,
            a.sched_flags & SCHED_FLAG_RESET_ON_FORK != 0,
            a.sched_nice
        );
        let thread = self.sched_target(pid)?;
        sched_flags_known(a.sched_flags)?;
        // `SETPARAM_POLICY`: the thread's own policy and its own
        // `sched_reset_on_fork` stand in for the struct's. The legacy bit in
        // the policy word is no policy (`valid_policy`), and is EINVAL below.
        let (policy, reset_on_fork) = match plan.policy {
            None => (thread.sched_policy() as usize, thread.sched_reset_on_fork()),
            Some(p) => (p as usize, a.sched_flags & SCHED_FLAG_RESET_ON_FORK != 0),
        };
        if policy == SCHED_DEADLINE as usize || policy > u8::MAX as usize {
            return Err(LxError::EINVAL);
        }
        // `get_params`: with KEEP_PARAMS the thread's own priority and nice
        // are what gets validated and permission-checked, not the caller's.
        let (priority, nice) = if plan.keep_params {
            (
                thread.sched_rt_priority() as i32,
                thread.sched_nice() as i32,
            )
        } else {
            (a.sched_priority as i32, a.sched_nice)
        };
        let (p, rt, nice) = Self::sched_validate(policy as u8, priority, nice)?;
        self.check_sched_permission(&thread, p, nice, rt, reset_on_fork)?;
        // `uclamp_validate` of a kernel built without `CONFIG_UCLAMP_TASK`:
        // the last check, once every other one has passed, and nothing
        // changes.
        if a.sched_flags & SCHED_FLAG_UTIL_CLAMP != 0 {
            return Err(LxError::EOPNOTSUPP);
        }
        // `KEEP_PARAMS` keeps the class too. `__sched_setscheduler` stores
        // `sched_reset_on_fork` unconditionally, but runs
        // `__setscheduler_params` -- the function that writes `p->policy` --
        // and `__setscheduler_prio` only
        // `if (!(attr->sched_flags & SCHED_FLAG_KEEP_PARAMS))` (5.13+; in
        // 5.3-5.12 `__setscheduler` returned early on the flag: "If params
        // can't change scheduling class changes aren't allowed either"). The
        // flag is for the uclamp-only update (`SCHED_FLAG_KEEP_ALL`), so
        // `{policy = SCHED_FIFO, flags = KEEP_PARAMS}` answers 0 and the
        // thread stays in its class. The permission check above still ran
        // against the requested policy, as `user_check_sched_setscheduler`
        // does on Linux.
        if !plan.keep_params {
            thread.set_sched(p, nice, rt);
        }
        thread.set_sched_reset_on_fork(reset_on_fork);
        Ok(0)
    }

    /// `sched_getattr` writes thread `pid`'s scheduling attributes into a
    /// caller-supplied `struct sched_attr` of `size` bytes: see
    /// [`sched_attr_out`] for how much of it.
    ///
    /// See [linux man sched_getattr(2)](https://www.man7.org/linux/man-pages/man2/sched_getattr.2.html).
    pub fn sys_sched_getattr(
        &self,
        pid: usize,
        attr: UserOutPtr<SchedAttr>,
        size: usize,
        flags: usize,
    ) -> SysResult {
        // `!uattr || pid < 0 || usize out of range || flags` is EINVAL.
        let pid = crate::intarg::sched_param_pid(pid, attr.is_null())?;
        if flags != 0 {
            return Err(LxError::EINVAL);
        }
        sched_getattr_size(size)?;
        let thread = self.sched_target(pid)?;
        let a = SchedAttr {
            size: 0,
            sched_policy: thread.sched_policy() as u32,
            sched_flags: if thread.sched_reset_on_fork() {
                SCHED_FLAG_RESET_ON_FORK
            } else {
                0
            },
            sched_nice: thread.sched_nice() as i32,
            sched_priority: thread.sched_rt_priority() as u32,
            sched_runtime: 0,
            sched_deadline: 0,
            sched_period: 0,
            sched_util_min: 0,
            sched_util_max: 0,
        };
        UserOutPtr::<u8>::from(attr.as_addr()).write_array(&sched_attr_out(a, size))?;
        Ok(0)
    }

    /// The tasks a `setpriority`/`getpriority` `which`/`who` pair names.
    ///
    /// The `which`/`who` pair is resolved by [`prio_target`]; this only does
    /// the looking up. An empty set is `ESRCH`, which is what Linux's
    /// `error = -ESRCH` before the walk amounts to when the walk visits
    /// nobody.
    pub(crate) fn priority_targets(&self, which: usize, who: usize) -> LxResult<Vec<SchedTask>> {
        let target = prio_target(
            which,
            who,
            self.thread.id(),
            linux_object::process::effective_pgid(self.zircon_process()),
            self.linux_process().uid(),
        )?;
        let targets = match target {
            // find_task_by_vpid(): a pid that names nothing simply leaves the
            // set empty, which is the same ESRCH by another road. sched_target
            // and not find_task_by_tid, so the caller's own id still short-
            // circuits to the running thread instead of being searched for.
            PrioTarget::Thread(tid) => self
                .sched_target(tid as usize)
                .ok()
                .into_iter()
                .collect::<Vec<_>>(),
            // A zombie is in its group and its user's until it is reaped.
            PrioTarget::Group(pgid) => linux_object::process::live_and_zombie_processes()
                .iter()
                .filter(|p| linux_object::process::effective_pgid(p) == pgid)
                .flat_map(SchedTask::all_of)
                .collect(),
            PrioTarget::User(uid) => linux_object::process::live_and_zombie_processes()
                .iter()
                .filter(|p| p.try_linux().map(|lp| lp.uid()) == Some(uid))
                .flat_map(SchedTask::all_of)
                .collect(),
        };
        if targets.is_empty() {
            return Err(LxError::ESRCH);
        }
        Ok(targets)
    }

    /// `set_one_prio()`: the two gates, then the store.
    fn renice_one(&self, caller: &Credentials, thread: &SchedTask, nice: i8) -> LxResult<()> {
        let proc = thread.proc();
        // A task whose process is already tearing down has no credentials to
        // judge, and is gone as far as this call is concerned.
        let linux = proc.try_linux().ok_or(LxError::ESRCH)?;
        LinuxProcess::set_priority_verdict(
            caller,
            &linux.credentials(),
            thread.sched_nice(),
            linux.rlimit(RLIMIT_NICE, None, false)?.cur,
            nice,
        )?;
        thread.set_sched(thread.sched_policy(), nice, thread.sched_rt_priority());
        Ok(())
    }

    /// `setpriority` sets the nice value of every task `which`/`who` names.
    ///
    /// `prio` is clamped to the nice range `-20..=19` before anything else,
    /// as Linux does. Each task is judged on its own
    /// ([`LinuxProcess::set_priority_verdict`]) and the verdicts are folded
    /// together by [`LinuxProcess::fold_priority_verdict`], so a group with
    /// one member out of reach still renices the rest and still reports the
    /// failure.
    ///
    /// See [linux man setpriority(2)](https://www.man7.org/linux/man-pages/man2/setpriority.2.html).
    pub fn sys_setpriority(&self, which: usize, who: usize, prio: i32) -> SysResult {
        let nice = prio.clamp(MIN_NICE as i32, MAX_NICE as i32) as i8;
        info!("setpriority: which={} who={} nice={}", which, who, nice);
        let caller = self.linux_process().credentials();
        let targets = self.priority_targets(which, who)?;
        let mut result: LxResult<()> = Err(LxError::ESRCH);
        for thread in targets {
            let one = self.renice_one(&caller, &thread, nice);
            result = LinuxProcess::fold_priority_verdict(result, one);
        }
        result?;
        Ok(0)
    }

    /// `getpriority` returns the nice value of the most favoured task
    /// `which`/`who` names, encoded as `20 - nice` so the raw syscall return
    /// stays non-negative (glibc converts it back to the nice value).
    ///
    /// "Most favoured" is why it is a maximum: the encoding runs backwards,
    /// so the largest number is the smallest nice.
    ///
    /// See [linux man getpriority(2)](https://www.man7.org/linux/man-pages/man2/getpriority.2.html).
    pub fn sys_getpriority(&self, which: usize, who: usize) -> SysResult {
        let best = self
            .priority_targets(which, who)?
            .iter()
            .map(|t| LinuxProcess::nice_to_rlimit(t.sched_nice()))
            .max()
            .ok_or(LxError::ESRCH)?;
        Ok(best as usize)
    }

    /// `set_tid_address` sets the clear_child_tid value for the calling thread to `tidptr`,
    /// and return the caller's thread ID
    /// (see [linux man set_tid_address(2)](https://www.man7.org/linux/man-pages/man2/set_tid_address.2.html).
    pub fn sys_set_tid_address(&self, tidptr: UserOutPtr<i32>) -> SysResult {
        info!("set_tid_address: {:?}", tidptr);
        self.thread.set_tid_address(tidptr);
        let tid = self.thread.id();
        Ok(self.linux_process().pid_vnr(tid))
    }

    /// `get_robust_list(2)`: where task `pid` keeps the list of robust
    /// mutexes it holds.
    ///
    /// Linux asks `ptrace_may_access(PTRACE_MODE_READ_REALCREDS)` of the
    /// caller first, as `kcmp` does: the head is an address in the target's
    /// thread-local storage. Anybody could read anybody's here, root's
    /// included (Linux 6.18: `EPERM` for another user, `zsched-survey`).
    pub fn sys_get_robust_list(
        &self,
        pid: i32,
        head_ptr: UserOutPtr<UserOutPtr<RobustList>>,
        len_ptr: UserOutPtr<usize>,
    ) -> SysResult {
        let task = self.robust_list_target(pid)?;
        task.get_robust_list(head_ptr, len_ptr)
    }

    /// Whose robust list `get_robust_list(pid, ..)` is asking about, once the
    /// caller has been allowed to ask.
    ///
    /// Shared with the 32-bit entry (see
    /// [`compat32::robust`](crate::compat32)), which differs only in how
    /// wide the two words it writes are: the lookup and the permission check
    /// are the same call's, and a second copy of them is a second place for
    /// the `EPERM` to be forgotten.
    pub(crate) fn robust_list_target(&self, pid: i32) -> LxResult<SchedTask> {
        let task = if pid == 0 {
            SchedTask::Thread(self.thread.inner())
        } else if pid < 0 {
            return Err(LxError::ESRCH);
        } else {
            self.find_task_by_tid(pid as usize).ok_or(LxError::ESRCH)?
        };
        let target = task.proc().try_linux().ok_or(LxError::ESRCH)?;
        if !LinuxProcess::may_attach_to(
            &self.linux_process().credentials(),
            &target.credentials(),
            task.proc().id() == self.zircon_process().id(),
            target.dumpable(),
        ) {
            return Err(LxError::EPERM);
        }
        Ok(task)
    }

    /// Set robust list.
    pub fn sys_set_robust_list(&self, head: UserInPtr<RobustList>, len: usize) -> SysResult {
        if len != size_of::<RobustList>() {
            return Err(LxError::EINVAL);
        }
        self.thread.set_robust_list(head, len);
        Ok(0)
    }

    /// `getuid` returns the real user ID of the calling process.
    pub fn sys_getuid(&self) -> SysResult {
        debug!("getuid");
        let lp = self.linux_process();
        Ok(lp.view_id(IdKind::Uid, lp.uid()) as usize)
    }

    /// `geteuid` returns the effective user ID of the calling process.
    pub fn sys_geteuid(&self) -> SysResult {
        debug!("geteuid");
        let lp = self.linux_process();
        Ok(lp.view_id(IdKind::Uid, lp.euid()) as usize)
    }

    /// `getgid` returns the real group ID of the calling process.
    pub fn sys_getgid(&self) -> SysResult {
        debug!("getgid");
        let lp = self.linux_process();
        Ok(lp.view_id(IdKind::Gid, lp.gid()) as usize)
    }

    /// `getegid` returns the effective group ID of the calling process.
    pub fn sys_getegid(&self) -> SysResult {
        debug!("getegid");
        let lp = self.linux_process();
        Ok(lp.view_id(IdKind::Gid, lp.egid()) as usize)
    }

    /// `umask` updates and returns the previous creation mask.
    pub fn sys_umask(&self, mask: usize) -> SysResult {
        Ok(self.linux_process().set_umask(mask as u16) as usize)
    }

    /// `setuid` changes the calling process user identity.
    pub fn sys_setuid(&self, uid: usize) -> SysResult {
        let lp = self.linux_process();
        lp.set_uid(lp.id_down(IdKind::Uid, crate::intarg::set_id(uid)?)?)?;
        Ok(0)
    }

    /// `setgid` changes the calling process group identity.
    pub fn sys_setgid(&self, gid: usize) -> SysResult {
        let lp = self.linux_process();
        lp.set_gid(lp.id_down(IdKind::Gid, crate::intarg::set_id(gid)?)?)?;
        Ok(0)
    }

    /// `setreuid` changes the real/effective user IDs.
    pub fn sys_setreuid(&self, ruid: usize, euid: usize) -> SysResult {
        let lp = self.linux_process();
        let down = |id: usize| lp.id_down(IdKind::Uid, id as u32);
        lp.set_reuid(down(ruid)?, down(euid)?)?;
        Ok(0)
    }

    /// `setregid` changes the real/effective group IDs.
    pub fn sys_setregid(&self, rgid: usize, egid: usize) -> SysResult {
        let lp = self.linux_process();
        let down = |id: usize| lp.id_down(IdKind::Gid, id as u32);
        lp.set_regid(down(rgid)?, down(egid)?)?;
        Ok(0)
    }

    /// `setresuid` changes the real/effective/saved user IDs.
    pub fn sys_setresuid(&self, ruid: usize, euid: usize, suid: usize) -> SysResult {
        let lp = self.linux_process();
        let down = |id: usize| lp.id_down(IdKind::Uid, id as u32);
        lp.set_resuid(down(ruid)?, down(euid)?, down(suid)?)?;
        Ok(0)
    }

    /// `setresgid` changes the real/effective/saved group IDs.
    pub fn sys_setresgid(&self, rgid: usize, egid: usize, sgid: usize) -> SysResult {
        let lp = self.linux_process();
        let down = |id: usize| lp.id_down(IdKind::Gid, id as u32);
        lp.set_resgid(down(rgid)?, down(egid)?, down(sgid)?)?;
        Ok(0)
    }

    /// `getgroups` returns supplementary group IDs.
    pub fn sys_getgroups(&self, size: usize, mut list: UserOutPtr<u32>) -> SysResult {
        let size = crate::intarg::groups_size(size, false)?;
        let lp = self.linux_process();
        let ns = lp.user_ns();
        let groups: Vec<u32> = lp
            .groups()
            .into_iter()
            .map(|g| ns.up_or_overflow(IdKind::Gid, g))
            .collect();
        if size == 0 {
            return Ok(groups.len());
        }
        if size < groups.len() {
            return Err(LxError::EINVAL);
        }
        list.write_array(groups.as_slice())?;
        Ok(groups.len())
    }

    /// `setgroups` updates supplementary group IDs.
    pub fn sys_setgroups(&self, size: usize, list: UserInPtr<u32>) -> SysResult {
        // Linux: `if (!may_setgroups()) return -EPERM;`, which is
        // `ns_capable(CAP_SETGID)`. Asked through the same predicate
        // `capget` publishes, so a program that reads its own set and a
        // program that just calls get the same answer.
        // and `userns_may_setgroups()`: a namespace whose gid map is
        // written and whose `setgroups` file does not say `deny`.
        let lp = self.linux_process();
        let ns = lp.user_ns();
        if !lp.credentials().own_capable(CAP_SETGID) || !ns.may_setgroups() {
            return Err(LxError::EPERM);
        }
        let size = crate::intarg::groups_size(size, true)?;
        let groups = if size == 0 {
            Vec::new()
        } else {
            list.read_array(size)?
        };
        let groups = crate::intarg::groups_list(groups)?
            .into_iter()
            .map(|g| ns.down(IdKind::Gid, g).ok_or(LxError::EINVAL))
            .collect::<Result<Vec<_>, _>>()?;
        lp.set_groups(groups);
        Ok(0)
    }

    /// `setpgid` sets the PGID of the process specified by pid to pgid.
    /// `pid == 0` targets the caller; `pgid == 0` makes the target its own
    /// group leader. Job-control shells rely on this to put each foreground job
    /// into its own process group so a Ctrl-C reaches the job, not the shell.
    pub fn sys_setpgid(&self, pid: i32, pgid: i32) -> SysResult {
        debug!("setpgid: pid={}, pgid={}", pid, pgid);
        let (target, new_pgid) = setpgid_args(self.zircon_process().id(), pid, pgid)?;
        linux_object::process::set_process_pgid(self.zircon_process(), target, new_pgid)?;
        Ok(0)
    }

    /// `getpgid` returns the PGID of the process specified by pid.
    pub fn sys_getpgid(&self, pid: i32) -> SysResult {
        debug!("getpgid: pid={}", pid);
        let target = resolve_pid_arg(self.zircon_process().id(), pid)?;
        let pgid = linux_object::process::get_process_pgid(target)?;
        Ok(pgid as usize)
    }

    /// `setsid` creates a new session if the calling process is not a process
    /// group leader: the caller becomes leader of a new session and of a new
    /// process group, both ids equal to its pid (see setsid(2)).
    pub fn sys_setsid(&self) -> SysResult {
        let pid = self.zircon_process().id();
        let proc = self.linux_process();
        // POSIX: a process-group leader may not create a new session (its pid
        // already names an existing group). The daemonize idiom fork()s first
        // precisely so the child is not a leader.
        linux_object::process::setsid_verdict(pid, &linux_object::process::live_effective_pgids())?;
        proc.become_session_leader(pid);
        info!("setsid: pid {} starts a new session", pid);
        Ok(pid as usize)
    }

    /// `getsid` returns the session ID of the process specified by pid
    /// (0 = the calling process); see getsid(2).
    pub fn sys_getsid(&self, pid: i32) -> SysResult {
        debug!("getsid: pid={}", pid);
        let target = resolve_pid_arg(self.zircon_process().id(), pid)?;
        let sid = linux_object::process::get_process_sid(target)?;
        Ok(sid as usize)
    }

    /// Operations on a process or thread (see prctl(2) and, for
    /// `PR_SET_NO_NEW_PRIVS`, Documentation/userspace-api/no_new_privs.rst).
    ///
    /// The options below are implemented against real per-process/per-thread
    /// state; anything else is refused with `EINVAL`, exactly like a kernel
    /// that does not know the option. (The previous behaviour — returning 0
    /// for *every* option — silently claimed e.g. seccomp had been engaged
    /// when there was none; see [`seccomp`] for the one there is now.)
    pub fn sys_prctl(&self, option: i32, a2: usize, a3: usize, a4: usize, a5: usize) -> SysResult {
        use linux_object::thread::TASK_COMM_LEN;

        debug!(
            "prctl: option={}, args={:#x},{:#x},{:#x},{:#x}",
            option, a2, a3, a4, a5
        );
        let proc = self.linux_process();
        match option {
            PR_SET_PDEATHSIG => {
                proc.set_pdeathsig(pdeathsig_from_arg(a2)?);
                Ok(0)
            }
            PR_GET_PDEATHSIG => {
                let mut out: UserOutPtr<i32> = a2.into();
                out.write(proc.pdeathsig() as i32)?;
                Ok(0)
            }
            PR_SET_PTRACER => {
                use linux_object::process::ptrace::yama;
                let arg = match a2 {
                    0 | yama::PR_SET_PTRACER_ANY => a2,
                    pid => {
                        let nr = self.vpid(pid as i32 as KoID);
                        if nr == 0 {
                            return Err(LxError::EINVAL);
                        }
                        nr as usize
                    }
                };
                yama::set_ptracer(self.zircon_process().id(), arg)?;
                Ok(0)
            }
            PR_GET_DUMPABLE => Ok(proc.dumpable() as usize),
            PR_SET_DUMPABLE => {
                // prctl(2): since Linux 2.6.13 only SUID_DUMP_DISABLE (0) and
                // SUID_DUMP_USER (1) may be set this way.
                if a2 > 1 {
                    return Err(LxError::EINVAL);
                }
                proc.set_dumpable(a2 as u8);
                Ok(0)
            }
            PR_SET_NAME => {
                // `strncpy_from_user(comm, arg2, sizeof(comm) - 1)`: at most
                // 15 bytes are read, byte by byte, and the copy stops at
                // the first NUL, so a name of 15 bytes with no terminator
                // at the end of a mapping is read without touching what
                // lies past it.
                let name_ptr: UserInPtr<u8> = a2.into();
                let mut bytes = alloc::vec::Vec::with_capacity(TASK_COMM_LEN - 1);
                for i in 0..TASK_COMM_LEN - 1 {
                    let b = name_ptr.add(i).read()?;
                    if b == 0 {
                        break;
                    }
                    bytes.push(b);
                }
                self.thread.lock_linux().comm = comm_from_user_bytes(&bytes);
                Ok(0)
            }
            PR_GET_NAME => {
                let comm = self.thread.lock_linux().comm.clone();
                // Fall back to the executable's basename, mirroring what
                // /proc/<pid>/comm reports for a never-named thread.
                let name = if comm.is_empty() {
                    let path = proc.execute_path();
                    path.rsplit('/').next().unwrap_or_default().to_string()
                } else {
                    comm
                };
                // The buffer is specified to hold at least 16 bytes; write the
                // name NUL-terminated and NUL-padded like the kernel does.
                let mut buf = [0u8; TASK_COMM_LEN];
                let bytes = name.as_bytes();
                let n = bytes.len().min(TASK_COMM_LEN - 1);
                buf[..n].copy_from_slice(&bytes[..n]);
                let mut out: UserOutPtr<u8> = a2.into();
                out.write_array(&buf)?;
                Ok(0)
            }
            // In strict mode this never answers: `prctl` is not one of the
            // four calls.
            PR_GET_SECCOMP => Ok(self.thread.lock_linux().seccomp().mode()),
            PR_SET_SECCOMP => self.prctl_set_seccomp(a2, a3),
            PR_CAPBSET_READ => {
                if a2 > CAP_LAST_CAP as usize {
                    return Err(LxError::EINVAL);
                }
                Ok(proc.capabilities().bounds(a2 as u32) as usize)
            }
            PR_CAPBSET_DROP => {
                proc.change_capabilities(|caps| capbset_drop(caps, a2))?;
                Ok(0)
            }
            PR_SET_TIMERSLACK => {
                let mut linux = self.thread.lock_linux();
                linux.timerslack_ns = match timerslack_arg(a2) {
                    0 => linux.timerslack_default_ns,
                    slack => slack,
                };
                Ok(0)
            }
            PR_GET_TIMERSLACK => {
                let slack = self.thread.lock_linux().timerslack_ns;
                Ok(if slack == 0 {
                    TIMERSLACK_DEFAULT_NS as usize
                } else {
                    slack as usize
                })
            }
            PR_SET_CHILD_SUBREAPER => {
                proc.set_child_subreaper(a2 != 0);
                Ok(0)
            }
            PR_GET_CHILD_SUBREAPER => {
                let mut out: UserOutPtr<i32> = a2.into();
                out.write(proc.is_child_subreaper() as i32)?;
                Ok(0)
            }
            PR_SET_NO_NEW_PRIVS => {
                // prctl(2): arg2 must be 1 (the flag can never be cleared) and
                // the remaining arguments must be zero.
                if a2 != 1 || a3 != 0 || a4 != 0 || a5 != 0 {
                    return Err(LxError::EINVAL);
                }
                proc.set_no_new_privs();
                Ok(0)
            }
            PR_GET_NO_NEW_PRIVS => {
                if a2 != 0 || a3 != 0 || a4 != 0 || a5 != 0 {
                    return Err(LxError::EINVAL);
                }
                Ok(proc.no_new_privs() as usize)
            }
            PR_GET_TID_ADDRESS => {
                let mut out: UserOutPtr<usize> = a2.into();
                out.write(self.thread.lock_linux().tid_address())?;
                Ok(0)
            }
            PR_SET_THP_DISABLE => {
                if a3 != 0 || a4 != 0 || a5 != 0 {
                    return Err(LxError::EINVAL);
                }
                proc.set_thp_disable(a2 != 0);
                Ok(0)
            }
            PR_GET_THP_DISABLE => Ok(proc.thp_disable() as usize),
            PR_SET_KEEPCAPS | PR_GET_KEEPCAPS | PR_GET_SECUREBITS | PR_SET_SECUREBITS
            | PR_CAP_AMBIENT => self.prctl_caps(option, a2, a3, a4, a5),
            PR_SET_MM => {
                let SetMm::MapSize = prctl_set_mm_verdict(
                    a2,
                    a4,
                    a5,
                    proc.capable(linux_object::process::CAP_SYS_RESOURCE),
                )?;
                let mut out: UserOutPtr<u32> = a3.into();
                out.write(PRCTL_MM_MAP_SIZE)?;
                Ok(0)
            }
            _ => {
                debug!("prctl: unknown option {}", option);
                Err(LxError::EINVAL)
            }
        }
    }

    /// `chmod` changes the mode of the file specified by path.
    pub fn sys_chmod(&self, path: UserInPtr<u8>, mode: usize) -> SysResult {
        let path = &*path.as_c_path()?;
        debug!("chmod: path={:?}, mode={:#o}", path, mode);
        let proc = self.linux_process();
        let inode = proc.lookup_inode(path)?;
        let mut metadata = inode.metadata()?;
        proc.chmod_metadata(&mut metadata, mode as u16)?;
        linux_object::fs::set_mode(&inode, &metadata)?;
        Ok(0)
    }

    /// `getresuid` returns the real, effective, and saved user IDs.
    pub fn sys_getresuid(
        &self,
        mut ruid: UserOutPtr<u32>,
        mut euid: UserOutPtr<u32>,
        mut suid: UserOutPtr<u32>,
    ) -> SysResult {
        debug!(
            "getresuid: ruid={:?}, euid={:?}, suid={:?}",
            ruid, euid, suid
        );
        let creds = self.linux_process().credentials();
        ruid.write(creds.user_ns.up_or_overflow(IdKind::Uid, creds.ruid))?;
        euid.write(creds.user_ns.up_or_overflow(IdKind::Uid, creds.euid))?;
        suid.write(creds.user_ns.up_or_overflow(IdKind::Uid, creds.suid))?;
        Ok(0)
    }

    /// `getresgid` returns the real, effective, and saved group IDs.
    pub fn sys_getresgid(
        &self,
        mut rgid: UserOutPtr<u32>,
        mut egid: UserOutPtr<u32>,
        mut sgid: UserOutPtr<u32>,
    ) -> SysResult {
        debug!(
            "getresgid: rgid={:?}, egid={:?}, sgid={:?}",
            rgid, egid, sgid
        );
        let creds = self.linux_process().credentials();
        rgid.write(creds.user_ns.up_or_overflow(IdKind::Gid, creds.rgid))?;
        egid.write(creds.user_ns.up_or_overflow(IdKind::Gid, creds.egid))?;
        sgid.write(creds.user_ns.up_or_overflow(IdKind::Gid, creds.sgid))?;
        Ok(0)
    }

    /// `setfsuid` sets the user ID used for filesystem checks.
    pub fn sys_setfsuid(&self, fsuid: usize) -> SysResult {
        debug!("setfsuid: fsuid={}", fsuid);
        // Truncated to a `uid_t` the way the syscall boundary does, so the
        // `-1` a program writes reaches the rule as the `(uid_t)-1` that
        // `uid_valid()` rejects, whatever the register width.
        let lp = self.linux_process();
        let old = lp.set_fsuid(lp.id_down_or_none(IdKind::Uid, fsuid as u32));
        Ok(lp.view_id(IdKind::Uid, old) as usize)
    }

    /// `setfsgid` sets the group ID used for filesystem checks.
    pub fn sys_setfsgid(&self, fsgid: usize) -> SysResult {
        debug!("setfsgid: fsgid={}", fsgid);
        let lp = self.linux_process();
        let old = lp.set_fsgid(lp.id_down_or_none(IdKind::Gid, fsgid as u32));
        Ok(lp.view_id(IdKind::Gid, old) as usize)
    }
}

/// Validate `prctl(PR_SET_PDEATHSIG, arg2)` and return the byte to latch.
///
/// Not the same rule as `kill(2)`: prctl declares `arg2` as `unsigned long`, so
/// nothing is truncated to `int` first and a number with rubbish in its high
/// half is simply out of range. 0 disarms. `arg2 as u8` latched SIGKILL for
/// `arg2 = 265`, which then fires at the parent's death.
fn pdeathsig_from_arg(arg: usize) -> linux_object::error::LxResult<u8> {
    use linux_object::signal::Signal as LinuxSignal;
    if arg > LinuxSignal::RTMAX {
        return Err(LxError::EINVAL);
    }
    Ok(LinuxSignal::from_syscall_arg(arg)?.map_or(0, |sig| sig as u8))
}

bitflags! {
    pub struct CloneFlags: usize {
        ///
        const CSIGNAL =         0xff;
        /// the calling process and the child process run in the same memory space
        const VM =              1 << 8;
        /// the caller and the child process share the same filesystem information
        const FS =              1 << 9;
        /// the calling process and the child process share the same file descriptor table
        const FILES =           1 << 10;
        /// the calling process and the child process share the same table of signal handlers.
        const SIGHAND =         1 << 11;
        /// return a pidfd referring to the child process
        const PIDFD =           1 << 12;
        /// the calling process is being traced
        const PTRACE =          1 << 13;
        /// the execution of the calling process is suspended until the child releases its virtual memory resources
        const VFORK =           1 << 14;
        /// the parent of the new child will be the same as that of the call‐ing process.
        const PARENT =          1 << 15;
        /// the child is placed in the same thread group as the calling process.
        const THREAD =          1 << 16;
        /// cloned child is started in a new mount namespace
        const NEWNS	=           1 << 17;
        /// the child and the calling process share a single list of System V semaphore adjustment values.
        const SYSVSEM =         1 << 18;
        /// architecture dependent, The TLS (Thread Local Storage) descriptor is set to tls.
        const SETTLS =          1 << 19;
        /// Store the child thread ID at the location in the parent's memory.
        const PARENT_SETTID =   1 << 20;
        /// Clear (zero) the child thread ID
        const CHILD_CLEARTID =  1 << 21;
        /// the parent not to receive a signal when the child terminated
        const DETACHED =        1 << 22;
        /// a tracing process cannot force CLONE_PTRACE on this child process.
        const UNTRACED =        1 << 23;
        /// Store the child thread ID
        const CHILD_SETTID =    1 << 24;
        /// Create the process in a new cgroup namespace.
        const NEWCGROUP =       1 << 25;
        /// create the process in a new UTS namespace
        const NEWUTS =          1 << 26;
        /// create the process in a new IPC namespace.
        const NEWIPC =          1 << 27;
        /// create the process in a new user namespace
        const NEWUSER =         1 << 28;
        /// create the process in a new PID namespace
        const NEWPID =          1 << 29;
        /// create the process in a new net‐work namespace.
        const NEWNET =          1 << 30;
        /// the new process shares an I/O context with the calling process.
        const IO =              1 << 31;
    }
}

/// Decode a legacy `clone`/`clone3` flag word, or `EINVAL` for any bit this
/// kernel does not name (e.g. `CLONE_CLEAR_SIGHAND`). Truncating used to
/// answer success while leaving the requested work undone.
fn clone_flags_from_word(flags: usize) -> Result<CloneFlags, LxError> {
    if flags & !CloneFlags::all().bits() != 0 {
        return Err(LxError::EINVAL);
    }
    Ok(CloneFlags::from_bits_truncate(flags))
}

/// The part of a legacy `clone()` flag word that Linux reads: its low 32
/// bits. `SYSCALL_DEFINE5(clone)` (kernel/fork.c) builds its `kernel_clone_args`
/// from `lower_32_bits(clone_flags)` and never looks at the rest, so the high
/// half is dropped without an error. That matters for a caller that builds
/// the word in a C `int` with `CLONE_IO` (1 << 31) and sign-extends it to
/// `0xffff_ffff_8xxx_xxxx`: it works on Linux and must work here. Only
/// `clone3`, whose flags are a real `u64`, refuses bits it does not know.
fn legacy_clone_word(flags: usize) -> usize {
    flags & 0xffff_ffff
}

/// `prctl(PR_SET_PDEATHSIG)` took its argument as a byte, so any number whose
/// low byte happened to name a signal was latched as that signal.
/// Size of `struct clone_args` version 0 (Linux `CLONE_ARGS_SIZE_VER0`).
pub(crate) const CLONE_ARGS_SIZE_VER0: usize = 64;

use crate::extensible_tail_is_empty;
use kernel_hal::PAGE_SIZE;

/// Size of `struct sched_attr` version 0 (Linux `SCHED_ATTR_SIZE_VER0`), the
/// smallest one `sched_setattr` and `sched_getattr` take.
pub(crate) const SCHED_ATTR_SIZE_VER0: usize = 48;

/// How many bytes of `struct clone_args` `clone3` will read, or the errno
/// Linux answers for that `size`.
pub(crate) fn clone3_size(size: usize) -> LxResult<usize> {
    if size > PAGE_SIZE {
        return Err(LxError::E2BIG);
    }
    if size < CLONE_ARGS_SIZE_VER0 {
        return Err(LxError::EINVAL);
    }
    Ok(size)
}

/// The same question for `sched_setattr`, which answers it differently in two
/// ways, both of them deliberate in `sched_copy_attr`:
///
///  * a `size` of zero means version 0. It is called an "ABI compatibility
///    quirk" in the source and it is load-bearing: the first `sched_setattr`
///    users shipped before the field was defined.
///  * a `size` out of range is **`E2BIG`**, not `EINVAL` -- and
///    `sched_getattr`, one function away, answers `EINVAL` for what looks
///    like the same question. It is not the same question: `setattr` reads
///    the size out of the struct, where it describes what the caller built,
///    and `getattr` takes it as an argument, where it describes the buffer.
pub(crate) fn sched_setattr_size(size: u32) -> LxResult<usize> {
    let size = if size == 0 {
        SCHED_ATTR_SIZE_VER0
    } else {
        size as usize
    };
    if !(SCHED_ATTR_SIZE_VER0..=PAGE_SIZE).contains(&size) {
        return Err(LxError::E2BIG);
    }
    Ok(size)
}

/// `SCHED_FLAG_RESET_ON_FORK`: the fork-reset bit as `sched_attr` carries it.
pub(crate) const SCHED_FLAG_RESET_ON_FORK: u64 = 0x01;
/// `SCHED_FLAG_KEEP_POLICY`: keep the thread's policy, ignore `sched_policy`.
pub(crate) const SCHED_FLAG_KEEP_POLICY: u64 = 0x08;
/// `SCHED_FLAG_KEEP_PARAMS`: keep the thread's priority and nice, ignore
/// `sched_priority` and `sched_nice`, and keep its class with them:
/// `__sched_setscheduler` skips `__setscheduler_params`, which is what writes
/// the policy, under this flag.
pub(crate) const SCHED_FLAG_KEEP_PARAMS: u64 = 0x10;
/// `SCHED_FLAG_ALL`: every flag `sched_setattr` knows (`RESET_ON_FORK`,
/// `RECLAIM`, `DL_OVERRUN`, `KEEP_POLICY`, `KEEP_PARAMS`, `UTIL_CLAMP_MIN`,
/// `UTIL_CLAMP_MAX`). A flag outside it is `EINVAL`, once the task has been
/// found ([`sched_flags_known`]).
pub(crate) const SCHED_FLAG_ALL: u64 = 0x7f;

/// What `sched_setattr` will do to the thread, decided from `sched_flags`
/// and `sched_policy` the way `sys_sched_setattr` and `__sched_setscheduler`
/// decide it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SchedAttrPlan {
    /// The policy to set, or `None` to keep the thread's own
    /// (`SCHED_FLAG_KEEP_POLICY`, `SETPARAM_POLICY`).
    pub policy: Option<u32>,
    /// `SCHED_FLAG_KEEP_PARAMS`: validate and check permission against the
    /// thread's own priority and nice instead of the caller's, and store
    /// neither them nor the policy (only the reset-on-fork bit).
    pub keep_params: bool,
}

/// `sched_setattr`'s reading of `sched_flags`: `SCHED_FLAG_KEEP_POLICY` makes
/// the policy `SETPARAM_POLICY`, which is "the one the thread has"; and
/// `SCHED_FLAG_KEEP_PARAMS` copies the thread's priority and nice over the
/// caller's (`get_params`). A negative
/// `sched_policy` (`(int)attr.sched_policy < 0`) is `EINVAL` before any of
/// that, and before the pid is looked up. A flag outside `SCHED_FLAG_ALL`
/// is not looked at here: Linux finds the task first
/// ([`sched_flags_known`]).
///
/// The flags were never read. `KEEP_POLICY` is how a program changes the
/// nice of a thread without knowing its policy (systemd's `Nice=` on a
/// service that set `SCHED_FIFO` for itself, `chrt`-less renicing in
/// PipeWire's module-rt): with `sched_policy` left at zero, as the manual
/// says it may be, the thread was dropped from `SCHED_FIFO` to
/// `SCHED_OTHER`. And a flag Linux does not know was accepted.
pub(crate) fn sched_setattr_plan(sched_flags: u64, sched_policy: u32) -> LxResult<SchedAttrPlan> {
    if (sched_policy as i32) < 0 {
        return Err(LxError::EINVAL);
    }
    Ok(SchedAttrPlan {
        policy: if sched_flags & SCHED_FLAG_KEEP_POLICY != 0 {
            None
        } else {
            Some(sched_policy)
        },
        keep_params: sched_flags & SCHED_FLAG_KEEP_PARAMS != 0,
    })
}

/// And for `sched_getattr`: `EINVAL`, and no zero quirk. See
/// [`sched_setattr_size`].
pub(crate) fn sched_getattr_size(size: usize) -> LxResult<usize> {
    if !(SCHED_ATTR_SIZE_VER0..=PAGE_SIZE).contains(&size) {
        return Err(LxError::EINVAL);
    }
    Ok(size)
}

/// The legacy-`clone` arguments that a `clone3` `struct clone_args` decodes to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Clone3Args {
    /// Legacy `flags` word: the clone flags with the exit signal in its low byte.
    pub flags: usize,
    /// Initial stack pointer for the child (0 = share the caller's).
    pub newsp: usize,
    /// `parent_tid`, for `CLONE_PARENT_SETTID`.
    pub parent_tid: usize,
    /// The pidfd's word, for `CLONE_PIDFD`.
    pub pidfd: usize,
    /// New TLS base.
    pub tls: usize,
    /// `child_tid` pointer.
    pub child_tid: usize,
}

/// Decodes the eight `u64` of `struct clone_args` into legacy `clone`
/// arguments, or the `errno` Linux answers for that struct.
///
/// What a fork-like clone owes the caller about the child's TID, read off
/// the `CLONE_CHILD_SETTID` and `CLONE_CHILD_CLEARTID` bits: whether the
/// child's tid is stored at `ptr` (in the CHILD, before it runs) and whether
/// that word is zeroed and futex-woken when the child's thread exits.
///
/// Both refer to `ptr` in the child's address space, which for a fork is a
/// copy the parent's `UserOutPtr` cannot reach; see [`publish_child_tid`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChildTidRequest {
    /// The word's address, 0 for none.
    ptr: usize,
    set: bool,
    clear: bool,
}

impl ChildTidRequest {
    /// A plain `fork(2)` / `vfork(2)`: no flags, nothing to do.
    pub(crate) fn none() -> Self {
        Self {
            ptr: 0,
            set: false,
            clear: false,
        }
    }

    /// The request the clone flags make of the `child_tid` argument.
    pub(crate) fn from_clone(flags: CloneFlags, ptr: UserOutPtr<i32>) -> Self {
        Self {
            ptr: ptr.as_addr(),
            set: flags.contains(CloneFlags::CHILD_SETTID),
            clear: flags.contains(CloneFlags::CHILD_CLEARTID),
        }
    }
}

/// Do a [`ChildTidRequest`] for `thread`, the (not yet started) sole thread
/// of a forked child, in that child's own address space.
///
/// `CLONE_CHILD_SETTID`: the tid goes through the child's VMAR, because the
/// parent's `UserOutPtr` writes the parent's copy of the page. Linux does
/// this store from the child itself (`schedule_tail`) and ignores a fault
/// on it, so an unmapped word is logged and skipped rather than failing a
/// fork whose child already exists. `CLONE_CHILD_CLEARTID`: the word is
/// registered exactly as `set_tid_address(2)` would, and thread exit does
/// the zero-and-wake.
pub(crate) fn publish_child_tid(thread: &Arc<Thread>, ctid: ChildTidRequest) {
    if ctid.ptr == 0 {
        return;
    }
    if ctid.set {
        // As the child sees itself: 1 for the init of a new PID namespace.
        let tid = thread
            .proc()
            .try_linux()
            .map_or(thread.id() as usize, |lp| lp.pid_vnr(thread.id()));
        let word = (tid as i32).to_ne_bytes();
        let vaddr = ctid.ptr;
        match thread.proc().vmar().write_memory(vaddr, &word) {
            Ok(n) if n == word.len() => {}
            other => warn!(
                "clone: CLONE_CHILD_SETTID word {:#x} not writable in child {}: {:?}",
                vaddr,
                thread.proc().id(),
                other
            ),
        }
    }
    if ctid.clear {
        thread.set_tid_address(UserOutPtr::from(ctid.ptr));
    }
}

/// Pulled out of [`Syscall::sys_clone3`] because it is the whole of what
/// `clone3` does differently, and because until this batch **none of it ran**:
/// the dispatch table carried `Sys::CLONE3 => Err(LxError::ENOSYS)` above the
/// arm that called the implementation, with `#[allow(unreachable_patterns)]`
/// on the live arm to keep the build quiet under `deny(warnings)`. The stub
/// answered every `clone3`, and the implementation below it was decoration.
///
/// Which mattered, because it carried a way for any process to take the kernel
/// down: the child's stack pointer is `stack + stack_size`, both read straight
/// out of userspace, and a plain `+` on a debug build panics on overflow.
/// `clone3` with `stack = u64::MAX` and `stack_size = 1` was a kernel panic
/// waiting for the day someone deleted the stub.
pub(crate) fn clone3_to_clone(words: [u64; 8]) -> LxResult<Clone3Args> {
    let [flags, pidfd, child_tid, parent_tid, exit_signal, stack, stack_size, tls] = words;
    // The exit signal lives in its own field; flags carrying low-byte bits
    // is invalid here, as is an out-of-range signal number.
    if flags & 0xff != 0 || exit_signal > 64 {
        return Err(LxError::EINVAL);
    }
    // Linux's `clone3_stack_valid`: both zero, or neither.
    if (stack == 0) != (stack_size == 0) {
        return Err(LxError::EINVAL);
    }
    // ... and `access_ok(stack, stack_size)`: the whole range must lie in
    // the user half. A pair that only avoids overflowing `u64` (a stack
    // ending at 2^64 - 1) is still EINVAL on Linux, and taking it would hand
    // the child a stack pointer that faults on its first push.
    let newsp = if stack != 0 {
        let top = USER_ASPACE_BASE + USER_ASPACE_SIZE;
        match stack.checked_add(stack_size) {
            Some(end) if end <= top => end,
            _ => return Err(LxError::EINVAL),
        }
    } else {
        0
    };
    // Unknown flag bits (CLONE_CLEAR_SIGHAND = 1<<32, CLONE_INTO_CGROUP, …)
    // must be EINVAL so callers like glibc/`posix_spawn` fall back and do
    // the work in userspace. `from_bits_truncate` used to drop them and
    // answer success — a silent lie that left signal handlers uncleared.
    // Checked on the `u64` before the `usize` cast so a high bit cannot
    // vanish on a narrow pointer width.
    if flags & !(CloneFlags::all().bits() as u64) != 0 {
        return Err(LxError::EINVAL);
    }
    let clone_flags = CloneFlags::from_bits_truncate(flags as usize);
    // `clone3_args_valid()` (kernel/fork.c):
    //     if ((kargs->flags & (CLONE_THREAD | CLONE_PARENT)) &&
    //         kargs->exit_signal)
    //             return false;
    // A thread never signals anyone when it exits, and a CLONE_PARENT child
    // inherits its parent's exit signal, so naming one is a caller error
    // that clone3 reports -- unlike legacy clone, which drops it silently.
    if clone_flags.intersects(CloneFlags::THREAD | CloneFlags::PARENT) && exit_signal != 0 {
        return Err(LxError::EINVAL);
    }
    // Legacy clone reports the pidfd through the parent_tid slot; clone3
    // gives it a field of its own, so both can be asked for -- only not at
    // one word, where one would land on the other (`kernel_clone`).
    if clone_flags.contains(CloneFlags::PIDFD | CloneFlags::PARENT_SETTID) && pidfd == parent_tid {
        return Err(LxError::EINVAL);
    }
    Ok(Clone3Args {
        flags: flags as usize | exit_signal as usize,
        newsp: newsp as usize,
        parent_tid: parent_tid as usize,
        pidfd: pidfd as usize,
        tls: tls as usize,
        child_tid: child_tid as usize,
    })
}

#[cfg(test)]
mod abi_tests;

#[cfg(test)]
mod exec_order_tests;
#[cfg(test)]
mod exit_code_tests;
#[cfg(test)]
mod exit_signal_tests;
#[cfg(test)]
mod fork_child_tid_tests;
#[cfg(test)]
mod interp_tests;
#[cfg(test)]
mod sched_validate_tests;

#[cfg(test)]
mod exit_release_tests;
#[cfg(test)]
mod pdeathsig_tests;

#[cfg(test)]
mod clone3_tests;

#[cfg(test)]
mod clone_slots_tests;

#[cfg(test)]
mod fork_words_tests;

#[cfg(all(test, target_arch = "x86_64"))]
mod clone_tls_tests;
#[cfg(test)]
mod wait_option_tests;

#[cfg(test)]
mod collected_pid_tests;
#[cfg(test)]
mod nproc_tests;
#[cfg(test)]
mod prctl_arg_tests;

/// The credential syscalls through the syscall. Their argument gates have
/// `id_arg_tests` and their policy lives in `linux-object`; what only this
/// can see is that `setuid(-1)` and `setreuid(-1, ..)` read the same
/// register two different ways, and that `setfsuid` and `umask` hand back
/// the value they replaced.
#[cfg(test)]
mod credential_wiring_tests;

/// The priority and scheduling-policy syscalls through the syscall. What
/// only this can see is `getpriority`'s `20 - nice` encoding and that
/// `SCHED_RESET_ON_FORK` rides inside the policy argument, so both setter
/// and getter have to move it.
#[cfg(test)]
mod priority_wiring_tests;

/// The session and process-group syscalls through the syscall. Their gates
/// are covered on both sides; what only this can see is that the crate
/// asks them, and that a refusal leaves the membership it refused to
/// change where it was.
#[cfg(test)]
mod session_wiring_tests;

/// `set_tid_address` and the two `robust_list` calls through the syscall:
/// the length gate, the thread the pid argument names, and the id a
/// thread is answered with.
#[cfg(test)]
mod robust_list_wiring_tests;

/// `prctl(2)` option by option through the syscall: the eight
/// setter/getter pairs over eight fields, and the default arm that used
/// to answer `Ok(0)` to everything.
#[cfg(test)]
mod prctl_wiring_tests;

/// `sched_setattr` and `sched_getattr` through the syscall: the two
/// errnos the same size question gets, the tail an extensible struct has
/// to leave empty, and the reset-on-fork bit that rides in `sched_flags`
/// here and inside the policy word there.
#[cfg(test)]
mod sched_attr_wiring_tests;

/// `chmod(2)` by path through the syscall: the file the gate is asked
/// about, the acting id it is judged against, the refusal that arrives
/// before the write, and the verdict's own mode reaching the inode.
#[cfg(test)]
mod chmod_wiring_tests;

/// `exit(2)` and `exit_group(2)` through the syscall: which one ends a
/// thread and which a process, where the code a thread named goes when it
/// turns out to be the last one, and the word a join waits on.
#[cfg(test)]
mod exit_wiring_tests;

/// `clone3(2)` through the syscall and through its number: the size judged
/// before the struct is read, the tail an extensible struct has to leave
/// empty, and the eight decoded words reaching `sys_clone` as arguments.
#[cfg(test)]
mod clone3_wiring_tests;

#[cfg(test)]
mod comm_from_path_tests {
    //! `comm` after an `execve`: the last component of the path, which is
    //! what `ps`, `top` and `/proc/<pid>/comm` show. It had no test at all --
    //! turning the `rsplit` into a `split` passed green, and that answers the
    //! **first** component, so every absolute path would have named the
    //! process the empty string.

    use super::comm_from_path;

    #[test]
    fn the_name_is_the_last_component_of_the_path() {
        assert_eq!(comm_from_path("/bin/ls"), "ls");
        assert_eq!(comm_from_path("/usr/lib/firefox/firefox"), "firefox");
        // A bare name is already the name.
        assert_eq!(comm_from_path("ls"), "ls");
        // A relative path is the same question.
        assert_eq!(comm_from_path("./a.out"), "a.out");
        assert_eq!(comm_from_path("../bin/sh"), "sh");
    }

    #[test]
    fn the_odd_shapes_answer_something_rather_than_panicking() {
        // These are paths `execve` would refuse, but this runs on whatever
        // reached it, so none of them may be a panic.
        assert_eq!(comm_from_path(""), "");
        assert_eq!(comm_from_path("/"), "");
        assert_eq!(comm_from_path("/bin/"), "");
    }
}

#[cfg(test)]
mod keepcaps_tests;

#[cfg(test)]
mod wait4_finish_tests {
    //! `wait4(2)`'s out-pointers when `WNOHANG` finds nothing.

    use super::*;
    use linux_object::process::ChildCpu;

    /// Nothing found is 0 and both out-pointers untouched: the status the
    /// caller kept there stays.
    #[test]
    fn nothing_found_leaves_the_status_and_the_rusage_alone() {
        let mut status: i32 = 0x1234;
        let mut rusage = RUsage::default();
        rusage.utime.sec = 9;
        let ws = UserOutPtr::from(&mut status as *mut i32 as usize);
        let ru = UserOutPtr::from(&mut rusage as *mut RUsage as usize);
        assert_eq!(wait4_finish(ws, ru, None, false), Ok(0));
        assert_eq!(status, 0x1234, "the status the caller kept");
        assert_eq!(rusage.utime.sec, 9);
        // Null pointers are fine either way.
        assert_eq!(
            wait4_finish(UserOutPtr::from(0), UserOutPtr::from(0), None, false),
            Ok(0)
        );
    }

    /// A child found is its pid, its status and its CPU time.
    #[test]
    fn a_child_found_is_its_pid_with_status_and_cpu_time_written() {
        let mut status: i32 = 0x1234;
        let mut rusage = RUsage::default();
        let ws = UserOutPtr::from(&mut status as *mut i32 as usize);
        let ru = UserOutPtr::from(&mut rusage as *mut RUsage as usize);
        let cpu = ChildCpu {
            utime_ns: 1_500_000_000,
            stime_ns: 250_000,
            ..Default::default()
        };
        assert_eq!(
            wait4_finish(ws, ru, Some((4242, 7 << 8, cpu)), false),
            Ok(4242)
        );
        assert_eq!(status, 7 << 8);
        assert_eq!((rusage.utime.sec, rusage.utime.usec), (1, 500_000));
        assert_eq!((rusage.stime.sec, rusage.stime.usec), (0, 250));
        // With null pointers the pid still comes back.
        let cpu = ChildCpu {
            utime_ns: 0,
            stime_ns: 0,
            ..Default::default()
        };
        assert_eq!(
            wait4_finish(
                UserOutPtr::from(0),
                UserOutPtr::from(0),
                Some((5, 0, cpu)),
                false
            ),
            Ok(5)
        );
    }
}

#[cfg(test)]
mod waitid_report_tests;

#[cfg(test)]
mod extensible_struct_tests;

#[cfg(test)]
mod sched_attr_flag_tests;

#[cfg(test)]
mod sched_attr_tests;

#[cfg(test)]
mod setpgid_argument_tests;

#[cfg(test)]
mod failed_exec_exit_tests {
    //! A process whose `execve` failed after its address space was gone
    //! finished with the literal `139`: `WIFEXITED` with status 139, the
    //! shell's number, instead of the death by SIGSEGV Linux gives it.

    use super::exit_code_after_failed_exec;
    use linux_object::process::wait_status_exited;

    #[test]
    fn a_failed_exec_is_a_death_by_sigsegv_not_an_exit_139() {
        let status = wait_status_exited(exit_code_after_failed_exec());
        let wifsignaled = (status & 0x7f) != 0 && (status & 0x7f) != 0x7f;
        assert!(wifsignaled, "status {:#x} says WIFEXITED", status);
        assert_eq!(status & 0x7f, 11, "WTERMSIG");
    }
}

#[cfg(test)]
mod nanosleep_rem_tests;

#[cfg(test)]
mod setaffinity_migration_tests;

#[cfg(test)]
mod benches;

#[cfg(test)]
mod sched_attr_layout_tests;

/// The namespace flags this kernel has no implementation for (all but
/// `CLONE_NEWNS`, the mount namespace).
///
/// Linux built without namespace support answers `EINVAL`, and that is both
/// the honest answer and the useful one: bubblewrap turns it into
///
/// ```text
/// bwrap: Creating new namespace failed, likely because the kernel
///        does not support user namespaces.
/// ```
///
/// which is the string glycin matches to decide the sandbox is unavailable
/// and run its image loaders directly. It also matches the `ENOSYS` this
/// kernel answers from `unshare` -- the two entry points to the same feature
/// must not disagree.
const UNSUPPORTED_CLONE_NS: CloneFlags = CloneFlags::NEWNET;

/// The namespaces kept in a process's [`linux_object::process::NsProxy`].
pub(super) const NSPROXY_FLAGS: CloneFlags = CloneFlags::from_bits_truncate(
    CloneFlags::NEWUTS.bits() | CloneFlags::NEWIPC.bits() | CloneFlags::NEWCGROUP.bits(),
);

/// The sharing flags that are only implemented together with `CLONE_THREAD`.
///
/// Accepting them as a plain fork lied about sharing the descriptor table,
/// the filesystem information, the signal handlers and the `SEM_UNDO`
/// list: a child's `semop(.., SEM_UNDO)` was undone when the child exited,
/// where Linux keeps it until the last of the two does. (`CLONE_PARENT` is
/// implemented, see [`ChildOf`].)
const UNSUPPORTED_CLONE_SHARE: CloneFlags = CloneFlags::from_bits_truncate(
    CloneFlags::FILES.bits()
        | CloneFlags::FS.bits()
        | CloneFlags::SIGHAND.bits()
        | CloneFlags::SYSVSEM.bits(),
);

/// Which of `f`'s namespace flags this kernel refuses, if any.
///
/// Both this mask and the one below used to be declared inside `sys_clone`,
/// where no test could reach them: the method needs a live process, and a
/// constant in a method body has no name outside it. A flag dropped from
/// either mask is not a refusal that goes missing but a `clone` that
/// **succeeds** and then lies about what it shared.
fn clone_namespaces_refused(f: CloneFlags) -> CloneFlags {
    f & UNSUPPORTED_CLONE_NS
}

/// Does `f` ask to share state that is only implemented for a thread?
///
/// `CLONE_VM` is the exception that needs the other half of the rule:
/// together with `CLONE_VFORK` it is an ordinary `vfork`, which is
/// implemented, and on its own it is not.
fn clone_shares_without_thread(f: CloneFlags) -> bool {
    !f.contains(CloneFlags::THREAD)
        && (f.intersects(UNSUPPORTED_CLONE_SHARE)
            || (f.contains(CloneFlags::VM) && !f.contains(CloneFlags::VFORK)))
}

/// `CLONE_PARENT` from init: `EINVAL`, as for Linux's `SIGNAL_UNKILLABLE`
/// init. Its sibling would have no parent to be the child of.
fn clone_parent_refused(f: CloneFlags, caller: KoID) -> bool {
    f.contains(CloneFlags::PARENT) && caller == zircon_object::task::INIT_PID
}

/// `copy_thread` on x86_64: a `CLONE_SETTLS` pointer becomes the new
/// thread's FS base, so it answers to `arch_prctl`'s rule
/// ([`crate::misc::user_base_settable`]) and a refusal fails the whole
/// clone. Without the flag the argument is not read at all.
#[cfg(target_arch = "x86_64")]
fn clone_tls_checked(f: CloneFlags, tls: usize) -> LxResult<()> {
    if f.contains(CloneFlags::SETTLS) {
        crate::misc::user_base_settable(tls)?;
    }
    Ok(())
}

/// Which children a `wait4` pid names.
#[derive(Debug, PartialEq, Eq)]
enum WaitTarget {
    AnyChild,
    AnyChildInGroup,
    Pgid(KoID),
    Pid(KoID),
}

/// `kernel_wait4`'s reading of its pid, after the options check.
///
/// "-INT_MIN is not defined", so Linux answers `ESRCH` before it negates.
/// Here it was negated: an overflow panic in a debug kernel, reached by any
/// process calling `waitpid(INT_MIN, ..)`, and in a release one a wrapped
/// group id no child has, so `ECHILD`.
fn wait4_target(pid: i32) -> LxResult<WaitTarget> {
    Ok(match pid {
        i32::MIN => return Err(LxError::ESRCH),
        -1 => WaitTarget::AnyChild,
        0 => WaitTarget::AnyChildInGroup,
        p if p > 0 => WaitTarget::Pid(p as KoID),
        p => WaitTarget::Pgid((-p) as KoID),
    })
}

#[cfg(test)]
mod clone_refusal_tests;

#[cfg(test)]
mod clone_parent_wiring_tests;

#[cfg(test)]
mod wait_family_wiring_tests;

#[cfg(test)]
mod execve_refusal_wiring_tests;

#[cfg(test)]
mod exec_argv32_wiring_tests;

#[cfg(test)]
mod vfork_wiring_tests;

#[cfg(test)]
mod exec_mount_tests;
